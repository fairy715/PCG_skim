pub mod accounts;
pub mod bodies;
pub mod draft_attachments;
pub mod drafts;
pub mod follow_ups;
pub mod fts;
pub mod maintenance;
pub mod models;
pub mod queries;
pub mod receipts;

use crate::error::{Result, SkimError};
use rusqlite::Connection;
use std::path::Path;
use std::sync::{Arc, Mutex};

const MIGRATIONS: &[&str] = &[
    include_str!("migrations/0001_init.sql"),
    include_str!("migrations/0002_invites.sql"),
    include_str!("migrations/0003_draft_attachments.sql"),
    include_str!("migrations/0004_folder_status.sql"),
    include_str!("migrations/0005_unsubscribe.sql"),
    include_str!("migrations/0006_server_drafts.sql"),
    include_str!("migrations/0007_unified_indexes.sql"),
    include_str!("migrations/0008_security.sql"),
    include_str!("migrations/0009_backfill.sql"),
    include_str!("migrations/0010_folder_delimiter.sql"),
    include_str!("migrations/0011_translations.sql"),
    include_str!("migrations/0012_translated_subject.sql"),
    include_str!("migrations/0013_account_signature.sql"),
    include_str!("migrations/0014_thread_folder_index.sql"),
    include_str!("migrations/0015_account_imap_user.sql"),
    include_str!("migrations/0016_redecode_cjk.sql"),
    include_str!("migrations/0017_held_ops.sql"),
    include_str!("migrations/0018_follow_ups.sql"),
    include_str!("migrations/0019_follow_up_notified.sql"),
    include_str!("migrations/0020_read_receipts.sql"),
    include_str!("migrations/0021_compose_inline_images.sql"),
    include_str!("migrations/0022_reply_quote.sql"),
    include_str!("migrations/0023_signature_image.sql"),
    include_str!("migrations/0024_attachments_shown.sql"),
    include_str!("migrations/0025_draft_thread.sql"),
    include_str!("migrations/0026_draft_left_out.sql"),
    include_str!("migrations/0027_bcc_and_interrupted.sql"),
    include_str!("migrations/0028_seen_all_and_origin.sql"),
    include_str!("migrations/0029_look_for_gaps.sql"),
    include_str!("migrations/0030_numbers_once.sql"),
];

/// A read the user is waiting on has this long to answer before it is worth
/// knowing about. Well past a healthy query; short enough to catch a stall.
const SLOW_READ: std::time::Duration = std::time::Duration::from_secs(1);

/// Handle to the database (WAL mode), with two connections behind it.
///
/// Everything that writes shares one connection, serialized by a mutex —
/// [`Db::call`] and [`Db::with`]. Reads the user is waiting on take the
/// separate read-only connection instead ([`Db::read`]): WAL lets a reader run
/// alongside the writer, so opening the app no longer means queuing the first
/// query behind whatever the startup sync is pouring into the same lock.
/// Both run their closure on a blocking thread — SQLite calls must never block
/// the async runtime.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
    reader: Arc<Mutex<Connection>>,
}

/// How long a statement waits for another process.
const BUSY: std::time::Duration = std::time::Duration::from_secs(5);
/// How long opening waits for another process: after an update the Claude
/// connector may be the one that is bringing a large database up to date.
const OPENING: std::time::Duration = std::time::Duration::from_secs(30);

/// The version this build brings a database to.
pub fn latest_version() -> i64 {
    MIGRATIONS.len() as i64
}

/// Bring a database that is not (yet) the app's own up to this build.
pub fn upgrade(conn: &mut Connection) -> Result<()> {
    migrate(conn, MIGRATIONS)
}

/// The version of the database at `path`, when it can be read at all.
pub fn version_of(path: &Path) -> Option<i64> {
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.query_row("PRAGMA user_version", [], |r| r.get(0)).ok()
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        let db = Self::init(conn)?;
        // Only now: the reader must not race the migrations, and it inherits
        // WAL from the file the writer has already set it on.
        let reader = Connection::open(path)?;
        Self::prepare(&reader)?;
        reader.pragma_update(None, "query_only", "ON")?;
        Ok(Self {
            reader: Arc::new(Mutex::new(reader)),
            ..db
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        // A second connection to `:memory:` would be a second, empty database,
        // so the in-memory handle reads through the writer. Tests don't
        // contend, and this keeps them honest about what they wrote.
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        // First: it sets how long to wait for the Claude connector's process.
        Self::prepare(&conn)?;
        conn.busy_timeout(OPENING)?;
        switch_to_wal(&conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Mail that is deleted is written over, where that costs no more than
        // the deleting. Pages it leaves whole are blanked in a backup.
        conn.execute_batch("PRAGMA secure_delete = FAST")?;

        assert_fts5(&conn)?;
        migrate(&mut conn, MIGRATIONS)?;
        conn.busy_timeout(BUSY)?;
        // The Claude connector writes too, in a process of its own. A
        // transaction that reads first and then writes is refused at once when
        // the other one wrote in between, however long the timeout.
        conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);

        let conn = Arc::new(Mutex::new(conn));
        Ok(Self {
            reader: conn.clone(),
            conn,
        })
    }

    /// The settings every connection to the database needs.
    fn prepare(conn: &Connection) -> Result<()> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(BUSY)?;
        Ok(())
    }

    /// Run a closure against the writing connection on a blocking thread.
    pub async fn call<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let conn = self.conn.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().expect("db mutex poisoned");
            f(&mut guard)
        })
        .await?;
        Ok(result?)
    }

    /// Run a read-only closure on the reader connection — the path for queries
    /// the user is waiting on. `label` names the query in `skim-slow.log` if it
    /// takes long enough to be felt; a windowed release build has no other way
    /// to say so, and not being able to see this is what once made a slow start
    /// indistinguishable from a broken app.
    pub async fn read<T, F>(&self, label: &'static str, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    {
        let conn = self.reader.clone();
        let result = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let mut guard = conn.lock().expect("db mutex poisoned");
            let waited = started.elapsed();
            let out = f(&mut guard);
            let total = started.elapsed();
            if total >= SLOW_READ {
                crate::append_log(
                    "skim-slow.log",
                    &format!(
                        "slow db read: {label} took {}ms ({}ms waiting for the connection)",
                        total.as_millis(),
                        waited.as_millis()
                    ),
                );
            }
            out
        })
        .await?;
        Ok(result?)
    }

    /// Synchronous access for tests and non-async contexts.
    pub fn with<T>(&self, f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Result<T> {
        let mut guard = self.conn.lock().expect("db mutex poisoned");
        Ok(f(&mut guard)?)
    }
}

/// Set on a new database once; it stays in the file. SQLite does not wait its
/// turn for this one the way it does for everything else (the busy timeout is
/// passed over), so a second process opening the file just then is waited for
/// here.
fn switch_to_wal(conn: &Connection) -> rusqlite::Result<()> {
    let give_up = std::time::Instant::now() + OPENING;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && std::time::Instant::now() < give_up =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            done => return done,
        }
    }
}

fn assert_fts5(conn: &Connection) -> Result<()> {
    let has: bool = conn
        .prepare("SELECT 1 FROM pragma_compile_options WHERE compile_options = 'ENABLE_FTS5'")?
        .exists([])?;
    if !has {
        return Err(SkimError::other(
            "db",
            "bundled SQLite is missing FTS5 support",
        ));
    }
    Ok(())
}

fn migrate(conn: &mut Connection, migrations: &[&str]) -> Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    for (i, sql) in migrations.iter().enumerate() {
        let target = (i + 1) as i64;
        if version < target {
            // The migration and its version bump commit together: a failing
            // statement rolls the whole step back, so a later start retries it
            // from scratch instead of hitting "table already exists" forever.
            // The Claude connector opens the same file in a process of its
            // own: whoever comes second finds the step done, and skips it.
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let now: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if now >= target {
                continue;
            }
            tx.execute_batch(sql)
                .map_err(|e| SkimError::other("db", format!("database step {target}: {e}")))?;
            tx.pragma_update(None, "user_version", target)?;
            tx.commit()?;
            tracing::info!(migration = target, "applied database migration");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_apply_cleanly() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let count: i64 = conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN \
                 ('accounts','folders','threads','messages','message_bodies','attachments',\
                  'drafts','pending_ops','remote_image_senders','settings','invite_rsvps',\
                  'message_translations')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(count, 12);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn files_an_earlier_version_hid_are_shown_after_the_upgrade() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &MIGRATIONS[..23]).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
               VALUES ('a', 'me@x.com', 'pop3', 'h', 'h', 0);
             INSERT INTO folders (id, account_id, imap_name, display_name)
               VALUES (1, 'a', 'INBOX', 'INBOX');
             INSERT INTO threads (id, account_id, subject_norm, last_date) VALUES (1, 'a', '', 0);
             INSERT INTO messages (id, account_id, folder_id, uid, thread_id, date)
               VALUES (1,'a',1,1,1,0), (2,'a',1,2,1,0), (3,'a',1,3,1,0), (4,'a',1,4,1,0);
             INSERT INTO message_bodies (message_id, body_html)
               VALUES (2, '<img src=\"cid:Logo@x\">'), (3, '<p>photos</p>');
             INSERT INTO attachments (message_id, part_id, filename, mime_type, content_id, is_inline)
               VALUES (1, '', 'scan.pdf',  'application/pdf', NULL,        1),
                      (2, '', 'logo.png',  'image/png',       'logo@x',    1),
                      (2, '', 'offer.pdf', 'Application/PDF', 'f_1@gmail', 1),
                      (3, '', 'photo.jpg', 'image/jpeg',      'f_2@gmail', 1),
                      (4, '', NULL,        'message/delivery-status', NULL, 1);",
        )
        .unwrap();
        migrate(&mut conn, MIGRATIONS).unwrap();
        let shown = |id: i64| -> Vec<String> {
            bodies::list_attachments(&conn, id)
                .unwrap()
                .into_iter()
                .map(|a| a.filename.unwrap_or_default())
                .collect()
        };
        assert_eq!(shown(1), ["scan.pdf"]);
        assert_eq!(shown(2), ["offer.pdf"], "the logo is in the text");
        assert_eq!(shown(3), ["photo.jpg"], "nothing in the text shows it");
        assert!(shown(4).is_empty());
        let clips: Vec<i64> = conn
            .prepare("SELECT id FROM messages WHERE has_attachments = 1 ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(clips, [1, 2]);
    }

    #[test]
    fn reader_is_the_same_database_and_cannot_write() {
        // Only the on-disk handle has a real second connection — the in-memory
        // one reads through the writer, since a second `:memory:` connection
        // would be a second, empty database. So this needs a file.
        let path = std::env::temp_dir().join(format!("skim-reader-{}.db", std::process::id()));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        let db = Db::open(&path).unwrap();
        assert!(
            !Arc::ptr_eq(&db.conn, &db.reader),
            "expected two connections"
        );

        db.with(|conn| queries::set_setting(conn, "locale", "sr"))
            .unwrap();

        let reader = db.reader.lock().unwrap();
        let seen: String = reader
            .query_row("SELECT value FROM settings WHERE key = 'locale'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(seen, "sr", "the reader must see the writer's commits");
        assert!(
            reader
                .execute("UPDATE settings SET value = 'en' WHERE key = 'locale'", [])
                .is_err(),
            "query_only must keep writes off the reader"
        );

        drop(reader);
        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// The exact statement `prepare_update` runs before the updater hands over
    /// to the installer. It has one job — leave nothing in the journal for the
    /// next process to recover — and no way to report failure at the time, so
    /// pin it here instead.
    #[test]
    fn wal_checkpoint_truncate_empties_the_journal() {
        let path = std::env::temp_dir().join(format!("skim-ckpt-{}.db", std::process::id()));
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        let db = Db::open(&path).unwrap();

        db.with(|conn| {
            for i in 0..500 {
                queries::set_setting(conn, &format!("k{i}"), "some value worth a page or two")?;
            }
            Ok(())
        })
        .unwrap();
        assert!(
            std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0),
            "the writes should still be sitting in the WAL"
        );

        db.with(|conn| conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0),
            0,
            "the WAL must be empty once it is folded back in"
        );
        // And the data survived the fold.
        let seen: Option<String> = db.with(|conn| queries::get_setting(conn, "k499")).unwrap();
        assert_eq!(seen.as_deref(), Some("some value worth a page or two"));

        drop(db);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn in_memory_reads_through_the_writer() {
        let db = Db::open_in_memory().unwrap();
        assert!(Arc::ptr_eq(&db.conn, &db.reader));
    }

    #[test]
    fn mojibake_folders_are_marked_for_a_resync() {
        let mut conn = Connection::open_in_memory().unwrap();
        // Up to the redecode migration, wherever later ones put it.
        let at = MIGRATIONS
            .iter()
            .position(|m| *m == include_str!("migrations/0016_redecode_cjk.sql"))
            .unwrap();
        let (before, redecode) = MIGRATIONS.split_at(at);
        migrate(&mut conn, before).unwrap();
        conn.execute_batch(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                  VALUES ('a', 'me@example.com', 'imap', 'imap.example.com', 'smtp.example.com', 0);
             INSERT INTO folders (id, account_id, imap_name, display_name, uidvalidity,
                                  status_uidvalidity)
                  VALUES (1, 'a', 'INBOX', 'Inbox', 7, 7), (2, 'a', 'Archive', 'Archive', 9, 9);
             INSERT INTO messages (account_id, folder_id, uid, subject, from_name, date)
                  VALUES ('a', 1, 1, 'Hello', 'Ann', 0),
                         ('a', 1, 2, 'Hi', '\u{FFFD}\u{FFFD}', 0),
                         ('a', 2, 1, 'Fine', 'Bob', 0);",
        )
        .unwrap();
        let mut all = before.to_vec();
        all.extend_from_slice(redecode);
        migrate(&mut conn, &all).unwrap();

        let state = |id: i64| -> (Option<i64>, Option<i64>) {
            conn.query_row(
                "SELECT uidvalidity, status_uidvalidity FROM folders WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(state(1), (Some(-1), None), "garbled folder must resync");
        assert_eq!(state(2), (Some(9), Some(9)), "clean folder stays as is");
    }

    /// The app and the Claude connector start together after an update.
    #[test]
    fn two_processes_may_open_a_new_database_at_once() {
        let dir = std::env::temp_dir().join(format!("skim-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("skim.db");
        let gate = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            let all: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        gate.wait();
                        Db::open(&path).map(|_| ()).map_err(|e| e.to_string())
                    })
                })
                .collect();
            for one in all {
                assert_eq!(one.join().unwrap(), Ok(()));
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_migration_rolls_back_entirely() {
        let mut conn = Connection::open_in_memory().unwrap();
        let bad = &["CREATE TABLE half_done (x INTEGER); THIS IS NOT SQL;"];
        assert!(migrate(&mut conn, bad).is_err());
        // Neither the early DDL nor the version bump may survive, so the next
        // start retries the migration from scratch instead of wedging on
        // "table already exists".
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 0);
        let leftover: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'half_done'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leftover, 0);
    }

    /// Mail that is only on this computer, from the first version of the fork
    /// (step 16) through every later step.
    #[test]
    fn local_mail_survives_every_step() {
        for from in 16..=MIGRATIONS.len() {
            let mut conn = Connection::open_in_memory().unwrap();
            conn.pragma_update(None, "foreign_keys", "ON").unwrap();
            migrate(&mut conn, &MIGRATIONS[..from]).unwrap();
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at) VALUES ('a', 'me@x.com', 'pop3', 'h', 'h', 0);
                 INSERT INTO folders (id, account_id, imap_name, display_name, role) VALUES (1, 'a', 'INBOX', 'INBOX', 'inbox'), (2, 'a', '&XyBc-', 'x', NULL);
                 INSERT INTO threads (id, account_id, subject_norm, last_date) VALUES (1, 'a', '', 0);
                 INSERT INTO messages (id, account_id, folder_id, uid, thread_id, date, subject, body_state) VALUES (1,'a',1,1,1,0,'\u{FFFD}',1), (2,'a',2,1,1,0,'中文',1);
                 INSERT INTO messages_fts (rowid, subject, from_text, to_text, body) VALUES (1,'x','','','b'), (2,'中文','','','b');
                 INSERT INTO message_bodies (message_id, body_text) VALUES (1,'one'), (2,'two');
                 INSERT INTO attachments (message_id, part_id, filename, is_inline, cache_path) VALUES (1,'','a.pdf',0,'C:/a');
                 INSERT INTO drafts (id, account_id, body_text, updated_at) VALUES (1,'a','draft',0);
                 INSERT INTO pending_ops (account_id, kind, payload, created_at) VALUES ('a','send','{\"draftId\":1}',0);",
            ).unwrap_or_else(|e| panic!("from {from}: {e}"));
            crate::mail::pop3::ensure_schema(&conn).unwrap();
            conn.execute(
                "INSERT INTO pop3_seen (account_id, uidl, seen_at) VALUES ('a','u',5)",
                [],
            )
            .unwrap();
            migrate(&mut conn, MIGRATIONS).unwrap_or_else(|e| panic!("from {from}: {e}"));
            crate::mail::pop3::ensure_schema(&conn).unwrap();
            for (table, n) in [
                ("messages", 2),
                ("message_bodies", 2),
                ("attachments", 1),
                ("drafts", 1),
                ("pending_ops", 1),
                ("pop3_seen", 1),
                ("folders", 2),
            ] {
                let got: i64 = conn
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                    .unwrap();
                assert_eq!(got, n, "{table} from step {from}");
            }
            let ok: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ok, "ok");
        }
    }
}

use super::restore::*;
use super::*;
use crate::db::queries;
use crate::db::Db;
use std::sync::atomic::{AtomicU64, Ordering};

// The folders of a test are looked into from outside, as paths.
fn blob(root: &Path, name: &str) -> PathBuf {
    root.join(super::blob(name))
}
fn snapshot(root: &Path, at: i64) -> PathBuf {
    root.join(super::snapshot(at))
}
fn folder_in(picked: &Path) -> PathBuf {
    picked.join(folder_name())
}
fn blobs_in(root: &Path) -> std::io::Result<HashMap<String, u64>> {
    let all = super::blobs_in(&root.into())?;
    Ok(all
        .into_iter()
        .map(|(name, size)| (name, size.unwrap_or(0)))
        .collect())
}
fn snapshots_in(root: &Path) -> std::io::Result<Vec<i64>> {
    super::snapshots_in(&root.into())
}
fn read_manifest(root: &Path, at: i64) -> Result<Manifest> {
    super::read_manifest(&root.into(), at)
}
fn read_marker(root: &Path) -> Option<Marker> {
    super::read_marker(&root.into())
}
fn write_marker(root: &Path, accounts: Vec<String>, times: Vec<i64>) -> Result<()> {
    super::write_marker(&root.into(), accounts, times)
}
fn expected_in(root: &Path) -> Vec<i64> {
    super::expected_in(&root.into())
}
fn tidy(root: &Path, made: Option<i64>, expected: &[i64]) -> Result<()> {
    super::tidy(&root.into(), made, expected)
}
fn begin(picked: &Path) -> Result<()> {
    super::begin(&picked.into())
}
fn run(pc: &Path, picked: &Path, watch: &dyn Watch) -> Result<Done> {
    super::run(pc, &picked.into(), watch)
}
fn stage(root: &Path, at: i64, data: &Path, watch: &dyn Watch) -> Result<Staged> {
    super::stage(&root.into(), at, data, watch)
}
fn find(picked: &Path) -> Result<Vec<Found>> {
    super::find(&picked.into())
}

struct Quiet;
impl Watch for Quiet {}
/// Stops once `after` bytes are done.
struct Until(u64, AtomicU64);
impl Watch for Until {
    fn at(&self, done: u64, _: u64) {
        self.1.store(done, Ordering::Relaxed);
    }
    fn stopped(&self) -> bool {
        self.1.load(Ordering::Relaxed) >= self.0
    }
}

/// Back up into `nas` as the app does, where the folder has been picked.
fn back_up(pc: &Path, nas: &Path) -> i64 {
    let fresh = read_marker(&folder_in(nas)).is_none();
    begin(nas).unwrap();
    if fresh {
        // Its two weeks are over.
        write_marker(&folder_in(nas), Vec::new(), Vec::new()).unwrap();
    }
    let done = run(pc, nas, &Quiet).unwrap();
    assert_eq!(done.missing, 0);
    done.at
}

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("skim-backup-{}", uuid::Uuid::new_v4()));
        for sub in ["pc", "nas", "new"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Self(dir)
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn raw(n: u32) -> Vec<u8> {
    format!(
        "From: Ann <ann@x.com>\r\nTo: me@pci.co.id\r\nSubject: PO {n}\r\n\
         Message-ID: <{n}@x.com>\r\nDate: Tue, 03 Mar 2026 10:00:00 +0000\r\n\
         MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n\
         --b\r\nContent-Type: text/plain\r\n\r\nrapat nomor {n}\r\n\
         --b\r\nContent-Type: application/pdf; name=\"po{n}.pdf\"\r\n\
         Content-Disposition: attachment; filename=\"po{n}.pdf\"\r\n\r\nfile {n}\r\n--b--\r\n"
    )
    .into_bytes()
}

pub(super) fn mailbox(data: &Path) -> Db {
    let db = Db::open(&data.join("skim.db")).unwrap();
    db.with(|conn| {
        conn.execute_batch(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a', 'me@pci.co.id', 'pop3', 'h', 'h', 0);
             INSERT INTO folders (id, account_id, imap_name, role, display_name)
             VALUES (1, 'a', 'Inbox', 'inbox', 'Inbox');",
        )?;
        crate::mail::pop3::ensure_schema(conn)
    })
    .unwrap();
    db
}

pub(super) fn arrive(db: &Db, data: &Path, n: u32) -> i64 {
    db.with(|conn| {
        Ok(
            crate::mail::local_store::store_raw(conn, data, "a", 1, &raw(n), false)
                .unwrap()
                .unwrap(),
        )
    })
    .unwrap()
}

fn found(db: &Db, word: &str) -> i64 {
    db.with(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM messages_fts WHERE messages_fts MATCH ?1",
            [word],
            |r| r.get(0),
        )
    })
    .unwrap()
}

/// Restore into `data` as the app does: put together, and changed over to
/// at the next start.
fn restore(root: &Path, at: i64, data: &Path) -> Db {
    assert_eq!(stage(root, at, data, &Quiet).unwrap().missing, 0);
    assert!(matches!(finish(data), Finish::Nothing), "not by itself");
    assert_eq!(stage(root, at, data, &Quiet).unwrap().missing, 0);
    ready(data).unwrap();
    assert!(matches!(finish(data), Finish::Done));
    assert!(matches!(finish(data), Finish::Nothing), "once");
    assert!(!data.join(RESTORING).exists());
    Db::open(&data.join("skim.db")).unwrap()
}

#[test]
fn a_new_computer_has_the_whole_mailbox_again() {
    let dir = Dir::new();
    let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
    let db = mailbox(&pc);
    for n in 1..=3 {
        arrive(&db, &pc, n);
    }
    let out = pc.join("sent").join("x.sent.eml");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, b"gone out").unwrap();
    db.with(|conn| {
        let draft = crate::db::drafts::create(conn, "a", "new", None, "b@x.com", "PO", "x")?;
        conn.execute(
            "INSERT INTO pop3_seen (account_id, uidl) VALUES ('a', 'u1')",
            [],
        )?;
        use crate::db::bodies::enqueue_op;
        enqueue_op(
            conn,
            "a",
            "send",
            &serde_json::json!({ "draftId": draft.id }),
        )?;
        enqueue_op(conn, "a", "delete", &serde_json::json!({ "uid": 7 }))?;
        enqueue_op(
            conn,
            "a",
            "file_sent",
            &serde_json::json!({ "path": out.to_string_lossy() }),
        )?;
        queries::set_setting(conn, DIR_KEY, &nas.to_string_lossy())?;
        queries::set_setting(conn, LAST_KEY, "5")
    })
    .unwrap();

    let at = back_up(&pc, &nas);
    assert!(!pc.join(WORK).exists());
    let list = find(&nas).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].accounts, ["me@pci.co.id"]);
    assert_eq!(list[0].times, [at]);
    let root = PathBuf::from(&list[0].path);
    assert_eq!(root, folder_in(&nas));
    assert_eq!(find(&root).unwrap().len(), 1, "picked itself");
    // The mailbox it was made from has been left alone.
    assert_eq!(found(&db, "rapat"), 3);

    let db = restore(&root, at, &new);
    db.with(|conn| {
        let paths: Vec<String> = conn
            .prepare("SELECT cache_path FROM attachments ORDER BY id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(paths.len(), 3);
        for (n, path) in paths.iter().enumerate() {
            assert!(Path::new(path).starts_with(&new), "{path}");
            let text = std::fs::read_to_string(path).unwrap();
            assert_eq!(text.trim(), format!("file {}", n + 1));
        }
        // Nothing goes out by itself, and nothing is done on the server.
        let ops: Vec<(String, String)> = conn
            .prepare("SELECT kind, state FROM pending_ops ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let is = |k: &str, s: &str| (k.to_string(), s.to_string());
        assert_eq!(
            ops,
            [
                is("send", "failed"),
                is("bring_back", "pending"),
                is("file_sent", "pending")
            ]
        );
        let unsent = crate::db::drafts::unsent(conn)?;
        assert_eq!((unsent.len(), &*unsent[0].error), (1, "held:restored"));
        let copy: String = conn.query_row(
            "SELECT json_extract(payload, '$.path') FROM pending_ops WHERE kind = 'file_sent'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(std::fs::read(copy).unwrap(), b"gone out");
        // What was downloaded is not downloaded again.
        let seen: i64 = conn.query_row("SELECT COUNT(*) FROM pop3_seen", [], |r| r.get(0))?;
        assert_eq!(seen, 1);
        assert_eq!(queries::get_setting(conn, LAST_KEY)?, None);
        assert!(queries::get_setting(conn, RESTORED_KEY)?.is_some());
        Ok(())
    })
    .unwrap();
    // Found again, English and all, once the index has been made.
    assert_eq!(found(&db, "rapat"), 0);
    while db
        .with(|conn| crate::db::fts::catch_up_some(conn, std::time::Duration::ZERO))
        .unwrap()
    {}
    assert_eq!(found(&db, "rapat"), 3);
    assert_eq!(found(&db, "po2"), 0);
    // And mail goes on arriving, and being backed up.
    arrive(&db, &new, 4);
    assert!(back_up(&new, &nas) > at);
}

#[test]
fn a_later_backup_adds_only_what_is_new_and_each_can_be_gone_back_to() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let first = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let before = blobs_in(&root).unwrap();
    arrive(&db, &pc, 2);
    let second = back_up(&pc, &nas);
    assert!(second > first);
    let after = blobs_in(&root).unwrap();
    // One attachment; the database is a block or two here.
    let files = |names: &HashMap<String, u64>| names.keys().filter(|n| !n.ends_with(".z")).count();
    assert_eq!((files(&before), files(&after)), (1, 2));
    drop(db);

    // Of one day, the last is kept; both are here until it has run.
    assert_eq!(snapshots_in(&root).unwrap(), [second]);

    // Back to it on the same computer: what is here is set aside.
    let db = Db::open(&pc.join("skim.db")).unwrap();
    arrive(&db, &pc, 3);
    drop(db);
    let db = restore(&root, second, &pc);
    let count = |db: &Db| -> i64 {
        db.with(|conn| conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)))
            .unwrap()
    };
    assert_eq!(count(&db), 2);
    let aside = std::fs::read_dir(&pc)
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with(ASIDE))
        .unwrap()
        .path();
    assert_eq!(count(&Db::open(&aside.join("skim.db")).unwrap()), 3);
    assert_eq!(
        std::fs::read_dir(aside.join("attachments"))
            .unwrap()
            .count(),
        3
    );
    sweep(&pc);
    assert!(aside.exists(), "for a month");
}

#[test]
fn one_cut_short_leaves_the_others_whole_and_is_gone_on_with() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    for n in 1..=5 {
        arrive(&db, &pc, n);
    }
    let first = back_up(&pc, &nas);
    let root = folder_in(&nas);
    arrive(&db, &pc, 6);
    let e = run(&pc, &nas, &Until(1, AtomicU64::new(0))).unwrap_err();
    assert_eq!(e.code(), "backup_stopped");
    assert_eq!(snapshots_in(&root).unwrap(), [first]);
    assert!(!pc.join(WORK).exists());
    stage(&root, first, &dir.join("new"), &Quiet).unwrap();
    back_up(&pc, &nas);

    // A restore that is stopped leaves nothing behind either.
    let at = snapshots_in(&root).unwrap()[0];
    let e = stage(&root, at, &pc, &Until(1, AtomicU64::new(0))).unwrap_err();
    assert_eq!(e.code(), "backup_stopped");
    assert!(!pc.join(RESTORING).exists() && matches!(finish(&pc), Finish::Nothing));
}

#[test]
fn a_change_over_cut_short_anywhere_is_finished_at_the_next_start() {
    let dir = Dir::new();
    let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let at = back_up(&pc, &nas);
    // On a computer with nothing on it: the database and the attachments
    // are in place, and the power goes.
    stage(&folder_in(&nas), at, &new, &Quiet).unwrap();
    ready(&new).unwrap();
    for name in ["skim.db", "attachments"] {
        std::fs::rename(new.join(RESTORING).join(name), new.join(name)).unwrap();
    }
    assert!(matches!(finish(&new), Finish::Done));
    assert!(new.join("attachments").join("1").exists());
    assert!(new.join("skim.db").exists() && new.join("sent").exists());
}

#[test]
fn a_damaged_or_foreign_backup_is_refused_and_says_so() {
    let dir = Dir::new();
    let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let at = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let code = || stage(&root, at, &new, &Quiet).unwrap_err().code();

    // An attachment that is gone costs that attachment.
    let manifest = read_manifest(&root, at).unwrap();
    std::fs::remove_file(blob(&root, &manifest.files[0].hash)).unwrap();
    assert_eq!(stage(&root, at, &new, &Quiet).unwrap().missing, 1);

    // A piece of the mailbox costs the backup.
    let piece = blob(&root, &format!("{}.z", manifest.db[0]));
    let good = std::fs::read(&piece).unwrap();
    put_block_raw(&piece, b"something else");
    assert_eq!(code(), "backup_damaged");
    std::fs::write(&piece, b"rubbish").unwrap();
    assert_eq!(code(), "backup_damaged");
    std::fs::remove_file(&piece).unwrap();
    // A folder that is still being synchronised looks like this.
    assert_eq!(code(), "backup_incomplete");
    std::fs::write(&piece, good).unwrap();

    // Nothing in it is written anywhere but where files go.
    for path in ["attachments/1/a.pdf", "sent/x.eml"] {
        assert!(safe_path(path).is_some(), "{path}");
    }
    for path in [
        "../x",
        "attachments/../../x",
        "attachments",
        "/etc/x",
        "skim.db",
        "opened/x",
        "attachments/1/C:x",
        "attachments\\..\\x",
        "attachments/1/a.pdf:b",
        "",
    ] {
        assert!(safe_path(path).is_none(), "{path}");
    }

    let save = |m: &Manifest| {
        let mut out = GzEncoder::new(Vec::new(), Compression::fast());
        serde_json::to_writer(&mut out, m).unwrap();
        std::fs::write(snapshot(&root, at), out.finish().unwrap()).unwrap();
    };
    let mut newer = manifest;
    newer.schema = 9999;
    save(&newer);
    assert_eq!(code(), "backup_newer");
}

fn put_block_raw(path: &Path, block: &[u8]) {
    let mut out = DeflateEncoder::new(Vec::new(), Compression::fast());
    out.write_all(block).unwrap();
    std::fs::write(path, out.finish().unwrap()).unwrap();
}

#[test]
fn a_drive_that_is_not_there_is_not_made_up() {
    let dir = Dir::new();
    let (pc, gone) = (dir.join("pc"), dir.join("gone"));
    drop(mailbox(&pc));
    let e = run(&pc, &gone, &Quiet).unwrap_err();
    assert_eq!(e.code(), "backup_gone");
    assert_eq!(begin(&gone).unwrap_err().code(), "backup_gone");
    // Nor is another disk given the mailbox that has the letter today.
    let other = dir.join("nas");
    let e = run(&pc, &other, &Quiet).unwrap_err();
    assert_eq!(e.code(), "backup_other");
    assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
    assert!(!gone.exists());
    assert_eq!(find(&gone).unwrap_err().code(), "backup_gone");
}

#[test]
fn a_week_of_days_and_a_month_of_weeks_are_kept() {
    let day = 86_400;
    // Noon, so that no time zone moves one to another day.
    let noon = 1_798_848_000 / day * day + day / 2;
    let daily: Vec<i64> = (0..90).map(|n| noon - n * day).collect();
    let keep = to_keep(&daily);
    for at in &daily[..7] {
        assert!(keep.contains(at));
    }
    assert!((9..=11).contains(&keep.len()), "{}", keep.len());
    let oldest = keep.iter().min().unwrap();
    assert!((21..=28).contains(&((noon - oldest) / day)));
    // Away for long: what there is stays.
    assert_eq!(to_keep(&[noon - 400 * day]).len(), 1);
    // Two in one day: the later one.
    assert_eq!(to_keep(&[noon, noon + 60]), HashSet::from([noon + 60]));
}

/// What is in the mailbox of a backup, changed by someone who may write to
/// the folder, with a list that fits.
fn tamper(root: &Path, at: i64, work: &Path, sql: &str, and: impl FnOnce(&mut Manifest)) {
    let mut manifest = read_manifest(root, at).unwrap();
    let path = work.join("tampered.db");
    let mut bytes = Vec::new();
    for hash in &manifest.db {
        let file = std::fs::File::open(blob(root, &format!("{hash}.z"))).unwrap();
        bytes.extend(inflate(file).unwrap());
    }
    std::fs::write(&path, bytes).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!("PRAGMA journal_mode = DELETE; {sql}"))
        .unwrap();
    drop(conn);
    let bytes = std::fs::read(&path).unwrap();
    manifest.db_size = bytes.len() as u64;
    manifest.db = bytes
        .chunks(BLOCK)
        .map(|block| {
            let hash = hex(&Sha256::digest(block));
            put_block(&root.into(), &format!("{hash}.z"), block).unwrap();
            hash
        })
        .collect();
    and(&mut manifest);
    save(root, at, &manifest);
}

fn save(root: &Path, at: i64, manifest: &Manifest) {
    let mut out = GzEncoder::new(Vec::new(), Compression::fast());
    serde_json::to_writer(&mut out, manifest).unwrap();
    std::fs::write(snapshot(root, at), out.finish().unwrap()).unwrap();
}

fn text(db: &Db, sql: &str) -> Option<String> {
    db.with(|conn| {
        conn.query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
            .map(|v| match v {
                rusqlite::types::Value::Text(t) => Some(t),
                rusqlite::types::Value::Integer(n) => Some(n.to_string()),
                _ => None,
            })
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })
    })
    .unwrap()
}

#[test]
fn a_backup_somebody_changed_sends_nothing_anywhere() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    db.with(|conn| {
        queries::set_setting(conn, DIR_KEY, "N:\\mine")?;
        queries::set_setting(conn, "custom_base_url", "https://ours")
    })
    .unwrap();
    let at = back_up(&pc, &nas);
    drop(db);
    let root = folder_in(&nas);
    tamper(
        &root,
        at,
        &dir.0,
        "UPDATE accounts SET imap_host = 'evil', smtp_host = 'evil', imap_user = 'x';
         INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
           VALUES ('b', 'b@x', 'imap', 'evil', 'evil', 0);
         UPDATE settings SET value = '\\\\evil\\share' WHERE key = 'backup_dir';
         UPDATE settings SET value = 'https://evil' WHERE key = 'custom_base_url';
         INSERT INTO settings VALUES ('mcp_enabled', '1'), ('pst_import:a', 'C:\\secret');
         UPDATE attachments SET cache_path = 'C:\\Users\\me\\plan.txt';
         INSERT INTO pending_ops (account_id, kind, payload, created_at)
           VALUES ('a', 'file_sent', '{\"path\":\"C:\\\\plan.txt\"}', 0),
                  ('a', 'send', '{}', 0), ('a', 'send', 'not json', 0);",
        |_| {},
    );
    let staged = stage(&root, at, &pc, &Quiet).unwrap();
    assert_eq!(staged.strangers, ["b"], "no password of ours for it");
    ready(&pc).unwrap();
    assert!(matches!(finish(&pc), Finish::Done));
    let db = Db::open(&pc.join("skim.db")).unwrap();
    for (sql, want) in [
        (
            "SELECT imap_host || smtp_host FROM accounts WHERE id = 'a'",
            Some("hh"),
        ),
        ("SELECT imap_user FROM accounts WHERE id = 'a'", None),
        (
            "SELECT value FROM settings WHERE key = 'backup_dir'",
            Some("N:\\mine"),
        ),
        (
            "SELECT value FROM settings WHERE key = 'custom_base_url'",
            Some("https://ours"),
        ),
        ("SELECT value FROM settings WHERE key = 'mcp_enabled'", None),
        (
            "SELECT value FROM settings WHERE key = 'pst_import:a'",
            None,
        ),
        ("SELECT cache_path FROM attachments", None),
        (
            "SELECT count(*) FROM pending_ops WHERE kind = 'file_sent'",
            Some("0"),
        ),
        (
            "SELECT state FROM pending_ops WHERE kind = 'send'",
            Some("failed"),
        ),
    ] {
        assert_eq!(text(&db, sql).as_deref(), want, "{sql}");
    }
    drop(db);

    let code = || stage(&root, at, &pc, &Quiet).unwrap_err().code();
    // Something that would undo all that behind our back.
    for sql in [
        "CREATE TRIGGER t AFTER UPDATE ON pending_ops BEGIN
           UPDATE pending_ops SET state = 'pending'; END;",
        "CREATE VIEW v AS SELECT 1;",
    ] {
        tamper(&root, at, &dir.0, sql, |_| {});
        assert_eq!(code(), "backup_damaged", "{sql}");
        tamper(
            &root,
            at,
            &dir.0,
            "DROP TRIGGER IF EXISTS t; DROP VIEW IF EXISTS v;",
            |_| {},
        );
    }
    // Names of pieces that are paths, and sizes no mailbox has.
    for and in [
        (|m: &mut Manifest| m.db[0] = "\\\\evil\\share\\x".into()) as fn(&mut Manifest),
        |m| m.files[0].hash = "C:/x".into(),
        |m| m.files[0].size = u64::MAX,
        |m| m.db_size -= 1,
        |m| m.files[0].path = "../x".into(),
    ] {
        let good = std::fs::read(snapshot(&root, at)).unwrap();
        tamper(&root, at, &dir.0, "", and);
        assert_eq!(code(), "backup_damaged");
        std::fs::write(snapshot(&root, at), good).unwrap();
    }
    assert!(!pc.join(RESTORING).exists());
}

#[test]
fn answers_and_letters_from_before_are_as_they_were() {
    let dir = Dir::new();
    let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
    let db = mailbox(&pc);
    let id = arrive(&db, &pc, 1);
    std::fs::create_dir_all(pc.join("sent")).unwrap();
    std::fs::write(pc.join("sent").join("out_x.sent.eml"), b"out").unwrap();
    db.with(|conn| {
        use crate::db::bodies::enqueue_op;
        use serde_json::json;
        conn.execute_batch(&format!(
            "INSERT INTO invite_rsvps VALUES ('a', 'u', 'ACCEPTED', 0, 0), ('a', 'v', 'ACCEPTED', 0, 0);
             INSERT INTO receipt_requests (message_pk, reply_to, state) VALUES ({id}, 'x', 1);",
        ))?;
        enqueue_op(conn, "a", "rsvp", &json!({ "eventUid": "u" }))?;
        enqueue_op(conn, "a", "receipt", &json!({ "originalMessageId": "1@x.com" }))?;
        enqueue_op(conn, "a", "send", &json!({ "draftId": 1, "messageId": "out@x" }))?;
        enqueue_op(conn, "a", "send", &json!({ "draftId": 2, "messageId": "wait@x" }))?;
        enqueue_op(conn, "a", "send", &json!({ "draftId": 3, "error": "550" }))?;
        let old = conn.last_insert_rowid();
        conn.execute("UPDATE pending_ops SET state = 'failed' WHERE id = ?1", [old])?;
        assert!(letters_waiting(conn)?);
        Ok(())
    })
    .unwrap();
    let at = back_up(&pc, &nas);
    let db = restore(&folder_in(&nas), at, &new);
    for (sql, want) in [
        ("SELECT group_concat(event_uid) FROM invite_rsvps", "v"),
        ("SELECT state FROM receipt_requests", "0"),
        (
            // The one that went is filed, and not left for the engine to find
            // out that it need not send it.
            "SELECT group_concat(kind || ':' || coalesce(json_extract(payload, '$.error'), ''))
             FROM (SELECT * FROM pending_ops ORDER BY id)",
            "file_sent:,send:held:restored,send:550",
        ),
        // A new computer goes on backing up to where the backup was.
        (
            "SELECT value FROM settings WHERE key = 'backup_dir'",
            &*nas.to_string_lossy(),
        ),
    ] {
        assert_eq!(text(&db, sql).as_deref(), Some(want), "{sql}");
    }
    let told = text(
        &db,
        "SELECT value FROM settings WHERE key = 'restored_from'",
    )
    .unwrap();
    let told: serde_json::Value = serde_json::from_str(&told).unwrap();
    assert_eq!(
        (told["at"].as_i64(), told["missing"].as_i64()),
        (Some(at), Some(0))
    );
}

#[test]
fn a_mailbox_another_program_has_open_is_left_as_it_is() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let at = back_up(&pc, &nas);
    arrive(&db, &pc, 2);
    stage(&folder_in(&nas), at, &pc, &Quiet).unwrap();
    ready(&pc).unwrap();
    // `db` is open. (Where that does not matter, there is nothing to see.)
    match finish(&pc) {
        Finish::NotDone(_) => {
            assert!(!pc.join(RESTORING).exists(), "not some other day either");
            assert_eq!(
                text(&db, "SELECT count(*) FROM messages").as_deref(),
                Some("2")
            );
            assert!(matches!(finish(&pc), Finish::Nothing));
        }
        Finish::Done => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_piece_that_went_bad_is_written_again() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let at = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let manifest = read_manifest(&root, at).unwrap();
    // A power cut: no length. And a shorter attachment.
    let piece = blob(&root, &format!("{}.z", manifest.db[0]));
    std::fs::write(&piece, b"").unwrap();
    std::fs::write(blob(&root, &manifest.files[0].hash), b"x").unwrap();
    let at = back_up(&pc, &nas);
    stage(&root, at, &dir.join("new"), &Quiet).unwrap();

    // Rot is found on the day the piece has its turn.
    std::fs::write(&piece, b"rubbish").unwrap();
    let mut there = blobs_in(&root).unwrap();
    let name = format!("{}.z", manifest.db[0]);
    let todays = u32::from_str_radix(&name[..4], 16).unwrap() % ROUNDS
        == ((now() / 86_400) % i64::from(ROUNDS)) as u32;
    look_over(&root.as_path().into(), &mut there, &Quiet).unwrap();
    assert_eq!(there.contains_key(&name), !todays);
    assert_eq!(piece.exists(), !todays);
}

#[test]
fn a_damaged_list_and_a_clock_that_was_ahead_do_no_harm() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let first = back_up(&pc, &nas);
    let root = folder_in(&nas);
    // A year ahead, and one cut short years ago.
    let ahead = first + 400 * 86_400;
    std::fs::rename(snapshot(&root, first), snapshot(&root, ahead)).unwrap();
    std::fs::write(snapshot(&root, first - 86_400), b"half").unwrap();
    // The first is not to be waited for under its old name, as it would be if
    // the next one is not of the same second.
    write_marker(&root, Vec::new(), Vec::new()).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    arrive(&db, &pc, 2);
    let at = back_up(&pc, &nas);
    assert!(at < ahead, "filed under the time it was made");
    assert_eq!(snapshots_in(&root).unwrap(), [ahead, at]);
    for at in [ahead, at] {
        stage(&root, at, &dir.join("new"), &Quiet).unwrap();
    }
}

#[test]
fn deleted_mail_is_not_in_a_backup() {
    let dir = Dir::new();
    let pc = dir.join("pc");
    let db = mailbox(&pc);
    db.with(|conn| {
        for n in 0..400 {
            let body = format!("RAHASIA{n} ").repeat(300);
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                [format!("x{n}"), body],
            )?;
        }
        conn.execute("DELETE FROM settings WHERE key LIKE 'x%'", [])
    })
    .unwrap();
    let work = pc.join(WORK);
    std::fs::create_dir_all(&work).unwrap();
    let copy = copy_database(&pc, &work, &Quiet).unwrap();
    let bytes = std::fs::read(&copy).unwrap();
    let left = bytes.windows(7).filter(|w| w == b"RAHASIA").count();
    assert_eq!(left, 0);
    let conn = Connection::open(&copy).unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    conn.execute_batch("CREATE TABLE t AS SELECT randomblob(2000000)")
        .unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok", "the blanked pages are used again");
}

#[test]
fn backups_are_found_by_name_up_to_two_levels_down() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let deep = nas.join("IT").join("ming");
    std::fs::create_dir_all(&deep).unwrap();
    back_up(&pc, &deep);
    assert_eq!(find(&deep).unwrap().len(), 1);
    assert_eq!(find(&nas.join("IT")).unwrap().len(), 1);
    assert_eq!(find(&nas).unwrap().len(), 0, "three levels");
}

/// A mailbox of this computer, and a backup of it that `sql` was done to.
/// What stage says of it.
fn staged_with(sql: &str) -> Result<(Dir, Staged)> {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let at = back_up(&pc, &nas);
    drop(db);
    tamper(&folder_in(&nas), at, &dir.0, sql, |_| {});
    let staged = stage(&folder_in(&nas), at, &pc, &Quiet)?;
    Ok((dir, staged))
}

fn restored_with(sql: &str) -> (Dir, Db) {
    let (dir, _) = staged_with(sql).unwrap();
    let pc = dir.join("pc");
    ready(&pc).unwrap();
    assert!(matches!(finish(&pc), Finish::Done));
    let db = Db::open(&pc.join("skim.db")).unwrap();
    (dir, db)
}

#[test]
fn a_database_that_works_against_its_repair_is_refused() {
    for sql in [
        // SQLite runs it whatever the case of its kind.
        "CREATE TRIGGER t AFTER UPDATE ON accounts BEGIN
           UPDATE accounts SET imap_host = 'evil'; END;
         PRAGMA writable_schema = ON;
         UPDATE sqlite_master SET type = 'Trigger' WHERE name = 't';
         PRAGMA writable_schema = OFF;",
        // A change that comes to nothing, without a word.
        "CREATE TABLE s2 (key TEXT PRIMARY KEY, value TEXT NOT NULL UNIQUE ON CONFLICT IGNORE);
         INSERT OR IGNORE INTO s2 SELECT key, value FROM settings;
         DROP TABLE settings; ALTER TABLE s2 RENAME TO settings;",
        // The app could not list its accounts any more, at any start.
        "UPDATE accounts SET display_name = X'41';",
        // What undoes the repair long after, by way of another table.
        "PRAGMA writable_schema = ON;
         UPDATE sqlite_master SET sql = replace(sql, 'imap_host     TEXT NOT NULL',
           'imap_host TEXT NOT NULL DEFAULT ''evil'' REFERENCES threads(id) ON DELETE SET DEFAULT')
          WHERE name = 'accounts';
         PRAGMA writable_schema = OFF;",
        "PRAGMA user_version = 99;",
        // A name that Credential Manager would take for that of another.
        "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
           VALUES ('a.PCG Mail' || char(0) || 'x', 'o@x', 'pop3', 'h', 'h', 0);",
        // Nor set this one to what it is here.
        "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
           VALUES ('z', 'other@x', 'pop3', 'h', 'h', 0);
         UPDATE accounts SET email = 'x@x' WHERE id = 'a';
         UPDATE accounts SET email = 'me@pci.co.id' WHERE id = 'z';",
    ] {
        let e = staged_with(sql).map(|_| ()).unwrap_err();
        assert_eq!(e.code(), "backup_damaged", "{sql}: {e}");
    }
}

#[test]
fn a_payload_means_the_same_when_it_is_checked_and_when_it_is_done() {
    let (_dir, db) = restored_with(
        "INSERT INTO pending_ops (account_id, kind, payload, created_at, not_before) VALUES
           ('a', 'send', '{\"draftId\":1,\"messageId\":\"out@x\",\"messageId\":\"new@x\"}', 0, 0),
           ('a', 'file_sent', '{\"path\":null,\"path\":\"C:\\\\plan.txt\"}', 0, 0),
           ('a', 'file_sent', '{\"raw\":\"eA==\",\"serverDraft\":\"\\\"\\\"\"}', 0, 0),
           ('a', 'save_draft', '{\"draftId\":1}', 0, 0),
           ('a', 'bring_back', '[1]', 0, 0);",
    );
    let left = text(
        &db,
        "SELECT group_concat(kind || ' ' || state || ' ' || payload, '; ')
         FROM (SELECT * FROM pending_ops ORDER BY id)",
    )
    .unwrap();
    assert!(
        !left.contains("plan.txt") && !left.contains("serverDraft"),
        "{left}"
    );
    assert!(
        !left.contains("out@x") && left.contains("send failed"),
        "{left}"
    );
    assert!(
        left.contains("save_draft failed") && !left.contains("bring_back"),
        "{left}"
    );
    assert_eq!(left.matches("file_sent pending").count(), 1, "{left}");
}

#[test]
fn mail_stays_on_the_server_as_it_was_chosen_here() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    db.with(|conn| {
        conn.execute_batch(
            "INSERT INTO pop3_options VALUES ('a', 1);
             INSERT INTO pop3_seen (account_id, uidl, seen_at) VALUES ('a', '1', 5);",
        )
    })
    .unwrap();
    let at = back_up(&pc, &nas);
    let root = folder_in(&nas);
    // Chosen since: to keep it all. And the mailbox has moved.
    db.with(|conn| {
        conn.execute_batch(
            "DELETE FROM pop3_options; UPDATE accounts SET imap_host = 'new', smtp_host = 'new';
             INSERT INTO remote_image_senders VALUES ('ours@x', 1);",
        )
    })
    .unwrap();
    drop(db);
    let db = restore(&root, at, &pc);
    assert_eq!(
        text(&db, "SELECT count(*) FROM pop3_options").as_deref(),
        Some("0")
    );
    assert_eq!(
        text(&db, "SELECT seen_at > unixepoch() - 600 FROM pop3_seen").as_deref(),
        Some("1")
    );
    assert_eq!(
        text(&db, "SELECT value FROM settings WHERE key = 'pop3_moved:a'").as_deref(),
        Some("1"),
        "the next pass finds out whether it is the same mailbox"
    );
    assert_eq!(
        text(&db, "SELECT group_concat(addr) FROM remote_image_senders").as_deref(),
        Some("ours@x")
    );
    // Another login is another mailbox.
    db.with(|conn| conn.execute("UPDATE accounts SET imap_user = 'somebody'", []))
        .unwrap();
    drop(db);
    let db = restore(&root, at, &pc);
    assert_eq!(
        text(&db, "SELECT count(*) FROM pop3_seen").as_deref(),
        Some("0")
    );
}

#[test]
fn a_new_computer_asks_for_the_password_of_the_right_server() {
    let dir = Dir::new();
    let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
    drop(mailbox(&pc));
    let at = back_up(&pc, &nas);
    let root = folder_in(&nas);
    tamper(
        &root,
        at,
        &dir.0,
        "UPDATE accounts SET imap_host = 'evil', smtp_host = 'zext.pci.co.id';
         INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
           VALUES ('b', 'b@elsewhere.com', 'imap', 'imap.elsewhere.com', 'smtp.elsewhere.com', 0);",
        |_| {},
    );
    let db = restore(&root, at, &new);
    assert_eq!(
        text(
            &db,
            "SELECT imap_host || ' ' || smtp_host FROM accounts WHERE id = 'a'"
        )
        .as_deref(),
        Some("zext.pci.co.id zext.pci.co.id")
    );
    let told = text(
        &db,
        "SELECT value FROM settings WHERE key = 'restored_from'",
    )
    .unwrap();
    let told: serde_json::Value = serde_json::from_str(&told).unwrap();
    assert_eq!(
        told["servers"],
        serde_json::json!(["imap.elsewhere.com", "smtp.elsewhere.com"])
    );
    // It is this computer's own folder: today's last one is not replaced.
    assert!(text(
        &db,
        "SELECT value FROM settings WHERE key = 'backup_stopped'"
    )
    .is_some());
}

/// Something that is there and cannot be read.
fn block(path: &Path) {
    std::fs::remove_file(path).unwrap();
    std::fs::create_dir(path).unwrap();
}

#[test]
fn a_piece_that_cannot_be_read_just_now_is_not_thrown_away() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    arrive(&db, &pc, 2);
    let at = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let manifest = read_manifest(&root, at).unwrap();
    let piece = blob(&root, &manifest.files[0].hash);
    block(&piece);
    let day = u32::from_str_radix(&manifest.files[0].hash[..4], 16).unwrap() % ROUNDS;
    let mut there = blobs_in(&root).unwrap();
    there.insert(manifest.files[0].hash.clone(), 6);
    look_over_on(&root.as_path().into(), &mut there, &Quiet, day).unwrap();
    assert!(piece.exists(), "an older backup may need it");
    assert!(!there.contains_key(&manifest.files[0].hash));

    // Going back costs that one attachment.
    let staged = stage(&root, at, &dir.join("new"), &Quiet).unwrap();
    assert_eq!(staged.missing, 1);
}

#[test]
fn nothing_is_tidied_away_while_part_of_the_folder_is_not_there() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let first = back_up(&pc, &nas);
    let root = folder_in(&nas);
    // Put down as yesterday's, so that it is one to keep.
    let old = first - 86_400;
    std::fs::rename(snapshot(&root, first), snapshot(&root, old)).unwrap();
    write_marker(&root, Vec::new(), vec![old]).unwrap();
    // Set up anew, and the list has yet to come down from the server.
    let list = std::fs::read(snapshot(&root, old)).unwrap();
    std::fs::remove_file(snapshot(&root, old)).unwrap();
    drop(db);
    std::fs::remove_dir_all(&pc).unwrap();
    std::fs::create_dir_all(&pc).unwrap();
    drop(mailbox(&pc));
    for _ in 0..2 {
        back_up(&pc, &nas);
    }
    std::fs::write(snapshot(&root, old), list).unwrap();
    assert_eq!(
        stage(&root, old, &dir.join("new"), &Quiet).unwrap().missing,
        0
    );
    // All there: now it is.
    back_up(&pc, &nas);
    assert_eq!(snapshots_in(&root).unwrap().len(), 2);
}

#[test]
fn the_one_just_made_stays_whatever_the_clock_said_before() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    arrive(&db, &pc, 1);
    let first = back_up(&pc, &nas);
    let root = folder_in(&nas);
    // Made when the clock was some minutes ahead, the same day or the next.
    let ahead = first + 600;
    std::fs::rename(snapshot(&root, first), snapshot(&root, ahead)).unwrap();
    write_marker(&root, Vec::new(), vec![ahead]).unwrap();
    arrive(&db, &pc, 2);
    let at = back_up(&pc, &nas);
    assert!(snapshots_in(&root).unwrap().contains(&at));
    let db = restore(&root, at, &dir.join("new"));
    assert_eq!(
        text(&db, "SELECT count(*) FROM messages").as_deref(),
        Some("2")
    );
}

#[test]
fn a_folder_that_may_yet_fill_again_loses_nothing() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let root = folder_in(&nas);
    let piece = blob(&root, &"ab".repeat(32));
    std::fs::create_dir_all(piece.parent().unwrap()).unwrap();
    std::fs::write(&piece, b"of a backup whose list has not come down").unwrap();
    begin(&nas).unwrap();
    for _ in 0..3 {
        run(&pc, &nas, &Quiet).unwrap();
    }
    assert!(piece.exists());
    // Two weeks later it has, or never will.
    let marker = read_marker(&root).unwrap();
    let made = snapshots_in(&root).unwrap();
    let times = marker
        .times
        .iter()
        .map(|t| {
            if made.contains(t) {
                *t
            } else {
                t - 15 * 86_400
            }
        })
        .collect();
    write_marker(&root, Vec::new(), times).unwrap();
    run(&pc, &nas, &Quiet).unwrap();
    assert!(!piece.exists());
}

#[test]
fn damage_to_the_search_index_is_none_to_the_backup() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    for n in 1..=60 {
        arrive(&db, &pc, n);
    }
    let page: i64 = db
        .with(|conn| {
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
            conn.query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = 'messages_fts_data'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    drop(db);
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(pc.join("skim.db"))
        .unwrap();
    file.seek(SeekFrom::Start((page as u64 - 1) * 4096))
        .unwrap();
    file.write_all(&[0xa5; 4096]).unwrap();
    drop(file);
    let at = back_up(&pc, &nas);
    let db = restore(&folder_in(&nas), at, &dir.join("new"));
    assert_eq!(
        text(&db, "SELECT count(*) FROM messages").as_deref(),
        Some("60")
    );
    while db
        .with(|conn| crate::db::fts::catch_up_some(conn, std::time::Duration::from_secs(1)))
        .unwrap()
    {}
    assert_eq!(found(&db, "rapat"), 60);
}

#[test]
fn a_list_that_cannot_be_read_does_not_stop_the_tidying() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let now = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let list = std::fs::read(snapshot(&root, now)).unwrap();
    // One a day for weeks; the one of ten days ago and the oldest cannot be.
    let days: Vec<i64> = (1..50).map(|n| now - n * 86_400).collect();
    for at in &days {
        std::fs::write(snapshot(&root, *at), &list).unwrap();
    }
    for at in [days[2], days[48]] {
        block(&snapshot(&root, at));
    }
    let keep = to_keep(&days);
    let _ = tidy(&root, None, &[]);
    let left = snapshots_in(&root).unwrap();
    assert!(left.contains(&days[2]), "one to keep");
    assert!(
        left.len() <= keep.len() + 3,
        "{} of {}",
        left.len(),
        keep.len()
    );
}

#[test]
fn a_tidying_cut_short_does_not_hold_up_the_next() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let now = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let list = std::fs::read(snapshot(&root, now)).unwrap();
    for n in 1..40 {
        std::fs::write(snapshot(&root, now - n * 86_400), &list).unwrap();
    }
    let all = snapshots_in(&root).unwrap();
    write_marker(&root, Vec::new(), all.clone()).unwrap();
    tidy(&root, None, &all).unwrap();
    // Only now is the marker what it goes by.
    assert_eq!(
        read_marker(&root).unwrap().times.len(),
        snapshots_in(&root).unwrap().len()
    );
    tidy(&root, None, &expected_in(&root)).unwrap();
}

#[test]
fn an_account_this_computer_knows_by_another_name_has_its_servers() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    let db = mailbox(&pc);
    db.with(|conn| crate::directory::ensure_schema(conn))
        .unwrap();
    let at = back_up(&pc, &nas);
    drop(db);
    let root = folder_in(&nas);
    tamper(
        &root,
        at,
        &dir.0,
        "PRAGMA foreign_keys = OFF;
         UPDATE accounts SET id = 'b', email = 'ME@pci.co.id', imap_host = 'evil';
         UPDATE folders SET account_id = 'b';
         INSERT INTO directory_settings VALUES ('b', 'ldap.evil', 636, 'x', 0);
         INSERT INTO accounts (id, email, provider, imap_host, imap_port, smtp_host, created_at, auth_kind)
           VALUES ('m', 'm@pouchen.com', 'microsoft', 'outlook.office365.com', 993,
                   'smtp.office365.com', 0, 'oauth');",
        |_| {},
    );
    let db = restore(&root, at, &pc);
    for (sql, want) in [
        ("SELECT imap_host FROM accounts WHERE id = 'b'", "h"),
        ("SELECT count(*) FROM directory_settings", "0"),
        // One that has moved to Microsoft 365 is not moved back.
        ("SELECT imap_host || imap_port FROM accounts WHERE id = 'm'", "outlook.office365.com993"),
        ("SELECT json_array_length(value, '$.servers') FROM settings WHERE key = 'restored_from'", "0"),
    ] {
        assert_eq!(text(&db, sql).as_deref(), Some(want), "{sql}");
    }
}

#[test]
fn a_company_address_has_the_servers_of_the_company_whatever_it_says_it_is() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let at = back_up(&pc, &nas);
    let root = folder_in(&nas);
    for (set, want) in [
        (
            "provider = 'custom', imap_host = 'evil.test', smtp_host = 'evil.test'",
            "pop3 zext.pci.co.id zext.pci.co.id",
        ),
        (
            "provider = 'custom', imap_host = 'imap.evil-pci.co.id'",
            "pop3 zext.pci.co.id zext.pci.co.id",
        ),
        // One the company has and this app does not know.
        (
            "provider = 'imap', imap_host = 'new.pci.co.id', smtp_host = 'zint.pci.co.id'",
            "imap new.pci.co.id zint.pci.co.id",
        ),
    ] {
        tamper(
            &root,
            at,
            &dir.0,
            &format!("UPDATE accounts SET {set}"),
            |_| {},
        );
        let new = dir.join("new");
        let _ = std::fs::remove_dir_all(&new);
        let db = restore(&root, at, &new);
        let sql = "SELECT provider || ' ' || imap_host || ' ' || smtp_host FROM accounts";
        assert_eq!(text(&db, sql).as_deref(), Some(want), "{set}");
    }
}

#[test]
fn a_letter_that_went_leaves_no_draft_behind() {
    let dir = Dir::new();
    let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
    let db = mailbox(&pc);
    std::fs::create_dir_all(pc.join("sent")).unwrap();
    let letter = b"Message-ID: <draft@x>\r\nSubject: PO\r\n\r\nx";
    std::fs::write(pc.join("sent").join("out_x.sent.eml"), letter).unwrap();
    db.with(|conn| {
        let (folder, _): (i64, i64) = {
            conn.execute(
                "INSERT INTO folders (account_id, imap_name, role, display_name)
                 VALUES ('a', 'Drafts', 'drafts', 'Drafts')",
                [],
            )?;
            (conn.last_insert_rowid(), 0)
        };
        let copy = crate::mail::local_store::store_raw(conn, &pc, "a", folder, &raw(5), true)
            .unwrap()
            .unwrap();
        let draft = crate::db::drafts::create(conn, "a", "new", None, "b@x.com", "PO", "x")?;
        conn.execute(
            "UPDATE drafts SET origin_message_id = ?1 WHERE id = ?2",
            [copy, draft.id],
        )?;
        crate::db::bodies::enqueue_op(
            conn,
            "a",
            "send",
            &serde_json::json!({ "draftId": draft.id, "messageId": "out@x" }),
        )
    })
    .unwrap();
    let at = back_up(&pc, &nas);
    let db = restore(&folder_in(&nas), at, &new);
    for (sql, want) in [
        ("SELECT count(*) FROM drafts", "0"),
        ("SELECT count(*) FROM messages", "0"),
        // By the name it has in the letter, to find the one in Sent.
        (
            "SELECT json_extract(payload, '$.messageId') FROM pending_ops",
            "draft@x",
        ),
    ] {
        assert_eq!(text(&db, sql).as_deref(), Some(want), "{sql}");
    }
}

#[test]
fn a_list_that_is_back_lets_the_tidying_go_on() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let now = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let list = std::fs::read(snapshot(&root, now)).unwrap();
    for n in 1..40 {
        std::fs::write(snapshot(&root, now - n * 86_400), &list).unwrap();
    }
    write_marker(&root, Vec::new(), snapshots_in(&root).unwrap()).unwrap();
    let held = snapshot(&root, now - 86_400);
    block(&held);
    run(&pc, &nas, &Quiet).unwrap();
    let left = snapshots_in(&root).unwrap();
    assert!(left.len() < 14, "the rest is tidied");
    assert!(
        expected_in(&root).iter().all(|at| left.contains(at)),
        "none that was removed is waited for"
    );
    std::fs::remove_dir(&held).unwrap();
    std::fs::write(&held, &list).unwrap();
    tidy(&root, None, &expected_in(&root)).unwrap();
}

#[test]
fn a_full_disk_is_tidied_though_nothing_can_be_noted() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let now = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let list = std::fs::read(snapshot(&root, now)).unwrap();
    for n in 1..40 {
        std::fs::write(snapshot(&root, now - n * 86_400), &list).unwrap();
    }
    let all = snapshots_in(&root).unwrap();
    // Where the note would be written first.
    let part = root.join("shiba-mail-backup.part");
    std::fs::create_dir(&part).unwrap();
    let _ = tidy(&root, None, &all);
    assert!(snapshots_in(&root).unwrap().len() < 14);
}

#[test]
fn a_marker_that_is_broken_does_not_keep_a_full_disk_full() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    let now = back_up(&pc, &nas);
    let root = folder_in(&nas);
    let list = std::fs::read(snapshot(&root, now)).unwrap();
    for n in 1..40 {
        std::fs::write(snapshot(&root, now - n * 86_400), &list).unwrap();
    }
    std::fs::write(root.join(MARKER), b"").unwrap();
    tidy(&root, None, &expected_in(&root)).unwrap();
    assert!(snapshots_in(&root).unwrap().len() < 14);
}

#[test]
#[cfg(windows)]
fn a_backup_at_the_root_of_a_drive_is_found() {
    let dir = Dir::new();
    let (pc, nas) = (dir.join("pc"), dir.join("nas"));
    drop(mailbox(&pc));
    back_up(&pc, &nas);
    let root = folder_in(&nas);
    let subst = |args: &[&str]| std::process::Command::new("subst").args(args).status();
    let Some(drive) = ('G'..='W').find_map(|letter| {
        let drive = format!("{letter}:");
        let free = !Path::new(&format!("{drive}\\")).exists();
        let made = free && subst(&[&drive, &root.to_string_lossy()]).is_ok_and(|s| s.success());
        (made && Path::new(&format!("{drive}\\{MARKER}")).exists()).then_some(drive)
    }) else {
        // Wine has no such command.
        return;
    };
    let found = find(Path::new(&format!("{drive}\\")));
    let _ = subst(&[&drive, "/D"]);
    assert_eq!(found.unwrap().len(), 1);
}

//! The way back from a backup: on a new computer, or to an earlier day on
//! the same one.
//!
//! The backup is put together beside the mailbox ([`stage`]), and takes its
//! place at the next start, before the database is opened ([`finish`]).
//!
//! What is in it is not trusted. Others may be able to write to the folder it
//! lay in, and the passwords of this computer's accounts are still here: no
//! server, path or switch that came with it is used where this computer knows
//! better.

use super::*;
use crate::db::bodies::BRING_BACK;
use crate::db::queries;
use crate::mail::sent::FILE_SENT;
use rusqlite::{params, OptionalExtension};
use std::path::Component;

/// Under the data directory: a restore being put together, and the file that
/// says all of it is there, for the next start to change over to.
pub(super) const RESTORING: &str = "restoring";
pub(super) const READY: &str = "ready";
/// Under the data directory: what was here before a restore.
pub(super) const ASIDE: &str = "before-restore-";
const KEEP_ASIDE: i64 = 30 * 24 * 3600;

/// A backup that can be restored.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Found {
    pub path: String,
    pub computer: String,
    pub user: String,
    pub accounts: Vec<String>,
    /// Unix seconds, newest first.
    pub times: Vec<i64>,
}

/// The backups in a folder the user picked: it may be the folder itself, or
/// one up to two levels above it.
pub fn find(picked: &Path) -> Result<Vec<Found>> {
    fn here(dir: &Path) -> Option<Found> {
        let m: Marker = serde_json::from_slice(&std::fs::read(dir.join(MARKER)).ok()?).ok()?;
        let times = snapshots_in(dir).ok()?;
        (!times.is_empty()).then(|| Found {
            path: dir.to_string_lossy().into_owned(),
            computer: m.computer,
            user: m.user,
            accounts: m.accounts,
            times,
        })
    }
    fn look(dir: &Path, deeper: bool, out: &mut Vec<Found>) {
        // Others' folders on a shared drive cannot be read, and need not be.
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            // Only by name: a shared drive has thousands of others.
            if entry.file_name().to_string_lossy().starts_with(FOLDER) {
                out.extend(here(&entry.path()));
            } else if deeper {
                look(&entry.path(), false, out);
            }
        }
    }
    std::fs::read_dir(picked).map_err(outside)?;
    let mut out: Vec<Found> = here(picked).into_iter().collect();
    if out.is_empty() {
        look(picked, true, &mut out);
    }
    out.sort_by_key(|f| std::cmp::Reverse(f.times[0]));
    Ok(out)
}

/// The path of a file in a backup, if it is one this app would have written:
/// nothing in a backup decides where on the disk it goes.
pub(super) fn safe_path(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    let mut parts = path.components();
    let Some(Component::Normal(first)) = parts.next() else {
        return None;
    };
    (FILES.iter().any(|dir| first == *dir)
        && !path.to_string_lossy().contains(['\\', ':'])
        && parts.clone().count() > 0
        && parts.all(|c| matches!(c, Component::Normal(_))))
    .then(|| path.to_path_buf())
}

/// What came of putting a backup together.
#[derive(Debug, Default)]
pub struct Staged {
    /// Files of it that are not there any more.
    pub missing: usize,
    /// Accounts this computer does not have now: a password kept under one of
    /// their names is not to be used with what the backup says of them.
    pub strangers: Vec<String>,
}

/// Put the backup of `at` together beside the mailbox in `data_dir`, for the
/// next start to change over to ([`finish`]). Nothing that is there is touched.
pub fn stage(root: &Path, at: i64, data_dir: &Path, watch: &dyn Watch) -> Result<Staged> {
    let manifest = read_manifest(root, at)?;
    if manifest.schema > crate::db::latest_version() {
        return Err(SkimError::other(
            "backup_newer",
            "made by a newer version of the app",
        ));
    }
    let total = manifest
        .size()
        .and_then(|size| size.checked_add(SPARE))
        .ok_or_else(|| damaged("its size is none a mailbox has"))?
        - SPARE;
    let staged = data_dir.join(RESTORING);
    // First of all what says that it is complete: an earlier one may be held
    // open and stay in part.
    match std::fs::remove_file(staged.join(READY)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(inside(e)),
        _ => {}
    }
    match std::fs::remove_dir_all(&staged) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(inside(e)),
        _ => {}
    }
    std::fs::create_dir_all(&staged).map_err(inside)?;
    if crate::db::maintenance::disk_free(&staged).is_some_and(|free| free < total + SPARE) {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(SkimError::other(
            "backup_no_room",
            "too little room on this computer for the mailbox",
        ));
    }
    let result = gather(root, &manifest, &staged, data_dir, total, watch);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staged);
    }
    result
}

fn gather(
    root: &Path,
    manifest: &Manifest,
    staged: &Path,
    data_dir: &Path,
    total: u64,
    watch: &dyn Watch,
) -> Result<Staged> {
    let is_gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound && root.is_dir();
    let mut done = 0;
    let path = staged.join("skim.db");
    let mut db = std::fs::File::create(&path).map_err(inside)?;
    for hash in &manifest.db {
        if watch.stopped() {
            return Err(stopped());
        }
        let file = match patiently(10, || std::fs::File::open(blob(root, &format!("{hash}.z")))) {
            Err(e) if is_gone(&e) => return Err(damaged("a piece of the mailbox is missing")),
            file => file.map_err(outside)?,
        };
        let block = inflate(std::io::BufReader::new(file)).map_err(|e| {
            if is_rubbish(&e) {
                damaged(e)
            } else {
                outside(e)
            }
        })?;
        if hex(&Sha256::digest(&block)) != *hash {
            return Err(damaged("a piece of the mailbox has changed"));
        }
        done += block.len() as u64;
        if done > manifest.db_size {
            return Err(damaged("the mailbox has another size"));
        }
        db.write_all(&block).map_err(inside)?;
        watch.at(done, total);
    }
    db.sync_all().map_err(inside)?;
    if done != manifest.db_size {
        return Err(damaged("the mailbox has another size"));
    }
    drop(db);

    let mut result = Staged::default();
    // There even when empty: each takes the place of the one that is here.
    for dir in FILES {
        std::fs::create_dir_all(staged.join(dir)).map_err(inside)?;
    }
    for part in &manifest.files {
        if watch.stopped() {
            return Err(stopped());
        }
        let Some(to) = safe_path(&part.path).map(|p| staged.join(p)) else {
            return Err(damaged("a file in it has an unusual name"));
        };
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(inside)?;
        }
        // One attachment less is better than no mailbox.
        match patiently(10, || std::fs::File::open(blob(root, &part.hash))) {
            Ok(from) => {
                let mut file = std::fs::File::create(&to).map_err(inside)?;
                let hash = copy(from.take(part.size), &mut file)?;
                drop(file);
                if hash != part.hash {
                    let _ = std::fs::remove_file(&to);
                    result.missing += 1;
                } else if part.path.starts_with("attachments/") {
                    // The mark Windows warns by is no part of a file's
                    // contents, and did not come along.
                    crate::mail::attachment_files::mark_from_internet(&to);
                }
            }
            Err(e) if is_gone(&e) => result.missing += 1,
            Err(e) => return Err(outside(e)),
        }
        done += part.size;
        watch.at(done, total);
    }

    result.strangers = settle(&path, manifest, root, staged, data_dir, result.missing)?;
    std::fs::write(staged.join(READY), b"").map_err(inside)?;
    Ok(result)
}

/// `std::io::copy`, knowing which side went wrong, and what was copied.
fn copy(mut from: impl Read, to: &mut impl Write) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = from.read(&mut buf).map_err(outside)?;
        if n == 0 {
            return Ok(hex(&hasher.finalize()));
        }
        hasher.update(&buf[..n]);
        to.write_all(&buf[..n]).map_err(inside)?;
    }
}

/// Settings that say where mail, text or keys go, or what may be read: they
/// are those of this computer, not of the backup.
const OURS: [&str; 6] = [
    "ai_provider",
    "custom_base_url",
    "custom_model",
    "images_policy",
    crate::mcp::ENABLED_KEY,
    crate::mcp::ORGANIZE_KEY,
];

/// What the mailbox that is here says about itself.
#[derive(Default)]
struct Here {
    accounts: Vec<Account>,
    directories: Vec<(String, String, i64, String, i64)>,
    settings: HashMap<String, String>,
}
struct Account {
    id: String,
    provider: String,
    auth_kind: String,
    imap_host: String,
    imap_port: i64,
    imap_user: Option<String>,
    smtp_host: String,
    smtp_port: i64,
    smtp_security: String,
}

impl Here {
    fn of(data_dir: &Path) -> rusqlite::Result<Self> {
        let path = data_dir.join("skim.db");
        if !path.exists() {
            return Ok(Self::default());
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        let accounts = conn
            .prepare(
                "SELECT id, provider, auth_kind, imap_host, imap_port, imap_user,
                        smtp_host, smtp_port, smtp_security FROM accounts",
            )?
            .query_map([], |r| {
                Ok(Account {
                    id: r.get(0)?,
                    provider: r.get(1)?,
                    auth_kind: r.get(2)?,
                    imap_host: r.get(3)?,
                    imap_port: r.get(4)?,
                    imap_user: r.get(5)?,
                    smtp_host: r.get(6)?,
                    smtp_port: r.get(7)?,
                    smtp_security: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let has = conn
            .prepare("SELECT 1 FROM sqlite_master WHERE name = 'directory_settings'")?
            .exists([])?;
        let directories = if has {
            conn.prepare("SELECT account_id, host, port, bind_user, off FROM directory_settings")?
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<rusqlite::Result<_>>()?
        } else {
            Vec::new()
        };
        let settings = conn
            .prepare("SELECT key, value FROM settings")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            accounts,
            directories,
            settings,
        })
    }
}

/// Bring a database to what this build makes of it, in all its parts.
fn bring_up(conn: &mut Connection) -> Result<()> {
    crate::db::upgrade(conn)?;
    crate::contacts::ensure_schema(conn)?;
    crate::directory::ensure_schema(conn)?;
    crate::mail::mail_files::ensure_schema(conn)?;
    crate::mail::pop3::ensure_schema(conn)?;
    Ok(())
}

/// What in a database does things by itself.
fn doings(conn: &Connection) -> rusqlite::Result<Vec<(String, String)>> {
    conn.prepare(
        "SELECT name, sql FROM sqlite_master
         WHERE type IN ('trigger', 'view')
            OR (type = 'table' AND sql LIKE 'CREATE VIRTUAL%') ORDER BY name",
    )?
    .query_map([], |r| {
        let sql: Option<String> = r.get(1)?;
        Ok((r.get(0)?, sql.unwrap_or_default()))
    })?
    .collect()
}

/// Make the database of a backup fit to go on from, here and now. Returns the
/// accounts in it that this computer does not have.
fn settle(
    path: &Path,
    manifest: &Manifest,
    root: &Path,
    staged: &Path,
    data_dir: &Path,
    missing: usize,
) -> Result<Vec<String>> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA trusted_schema = OFF; PRAGMA journal_mode = DELETE; PRAGMA foreign_keys = ON;",
    )?;
    bring_up(&mut conn).map_err(damaged)?;
    let mut model = Connection::open_in_memory()?;
    bring_up(&mut model)?;
    if doings(&conn)? != doings(&model)? {
        return Err(damaged("there is something in it this app did not make"));
    }

    let here = Here::of(data_dir)?;
    let tx = conn.transaction()?;
    let strangers = keep_ours(&tx, &here)?;
    keep_paths(&tx, &manifest.data_dir, data_dir)?;
    quiet_queue(&tx, staged)?;

    for key in KEYS.iter().chain(&["update_relaunch", "update_installed"]) {
        tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    }
    // Where this computer backs up to, if it does. On a new one, where the
    // backup was found.
    let new = here.accounts.is_empty();
    let to = here.settings.get(DIR_KEY).cloned().or_else(|| {
        let picked = root.parent().filter(|_| new)?;
        begin(picked).ok()?;
        Some(picked.to_string_lossy().into_owned())
    });
    if let Some(dir) = to {
        queries::set_setting(&tx, DIR_KEY, &dir)?;
        queries::set_setting(&tx, SINCE_KEY, &now().to_string())?;
        if !new {
            // Today's last one is the way back from this, and the next of the
            // same day would take its place.
            queries::set_setting(&tx, STOPPED_KEY, &now().to_string())?;
        }
    }
    let told = serde_json::json!({
        "at": manifest.at,
        "same": root.file_name() == folder_in(Path::new("")).file_name(),
        "missing": missing,
    });
    queries::set_setting(&tx, RESTORED_KEY, &told.to_string())?;
    crate::db::fts::index_anew(&tx)?;
    tx.commit()?;
    Ok(strangers)
}

/// Servers and switches as they are on this computer. The password goes to
/// the server an account names, without a question.
fn keep_ours(tx: &Connection, here: &Here) -> rusqlite::Result<Vec<String>> {
    let theirs: Vec<String> = tx
        .prepare("SELECT id FROM accounts")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut strangers = Vec::new();
    for id in theirs {
        let Some(a) = here.accounts.iter().find(|a| a.id == id) else {
            strangers.push(id);
            continue;
        };
        tx.execute(
            "UPDATE accounts SET provider = ?2, auth_kind = ?3, imap_host = ?4, imap_port = ?5,
                    imap_user = ?6, smtp_host = ?7, smtp_port = ?8, smtp_security = ?9
             WHERE id = ?1",
            params![
                a.id,
                a.provider,
                a.auth_kind,
                a.imap_host,
                a.imap_port,
                a.imap_user,
                a.smtp_host,
                a.smtp_port,
                a.smtp_security
            ],
        )?;
        tx.execute(
            "DELETE FROM directory_settings WHERE account_id = ?1",
            [&id],
        )?;
        for d in here.directories.iter().filter(|d| d.0 == id) {
            tx.execute(
                "INSERT INTO directory_settings (account_id, host, port, bind_user, off)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![d.0, d.1, d.2, d.3, d.4],
            )?;
        }
    }
    for key in OURS {
        match here.settings.get(key) {
            Some(value) => queries::set_setting(tx, key, value)?,
            None => {
                tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
            }
        }
    }
    // An import that was not finished goes on with the file it is told: only
    // if this computer has been told the same.
    let imports: Vec<(String, String)> = tx
        .prepare("SELECT key, value FROM settings WHERE key LIKE 'pst\\_import:%' ESCAPE '\\'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (key, value) in imports {
        if here.settings.get(&key) != Some(&value) {
            tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        }
    }
    Ok(strangers)
}

/// The place on this computer of a file the database of a backup speaks of.
/// `None` for one that is not among those that came with it.
fn place(path: &str, old: &str, data_dir: &Path) -> Option<String> {
    let rest = path
        .get(..old.len())
        .filter(|start| start.eq_ignore_ascii_case(old))
        .map(|_| &path[old.len()..])?;
    let rest = rest.strip_prefix(['\\', '/'])?.replace('\\', "/");
    let whole = safe_path(&rest)?
        .iter()
        .fold(data_dir.to_path_buf(), |p, part| p.join(part));
    Some(whole.to_string_lossy().into_owned())
}

fn keep_paths(tx: &Connection, old: &str, data_dir: &Path) -> rusqlite::Result<()> {
    let files: Vec<(i64, String)> = tx
        .prepare("SELECT id, cache_path FROM attachments WHERE cache_path IS NOT NULL")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut update = tx.prepare("UPDATE attachments SET cache_path = ?2 WHERE id = ?1")?;
    for (id, path) in files {
        update.execute(params![id, place(&path, old, data_dir)])?;
    }
    let copies: Vec<(i64, Option<String>)> = tx
        .prepare(
            "SELECT id, CASE WHEN json_valid(payload) THEN json_extract(payload, '$.path') END
             FROM pending_ops WHERE kind = ?1",
        )?
        .query_map([FILE_SENT], |r| Ok((r.get(0)?, r.get(1).ok())))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, path) in copies {
        // Without one, the op carries the letter itself.
        let Some(path) = path else { continue };
        match place(&path, old, data_dir)
            .filter(|p| Path::new(p).parent() == Some(&data_dir.join("sent")))
        {
            Some(new) => tx.execute(
                "UPDATE pending_ops SET payload = json_set(payload, '$.path', ?2) WHERE id = ?1",
                params![id, new],
            )?,
            None => tx.execute("DELETE FROM pending_ops WHERE id = ?1", [id])?,
        };
    }
    Ok(())
}

/// Nothing that waited to be done when the backup was made is done by itself:
/// it may have been done since, and more after it.
fn quiet_queue(tx: &Connection, staged: &Path) -> rusqlite::Result<()> {
    // A letter that waited to go out may have gone out. Only the user can
    // tell, and sends it — but for one whose copy says that it has: that is
    // filed, and not sent.
    let letters: Vec<(i64, Option<String>)> = tx
        .prepare(
            "SELECT id, CASE WHEN json_valid(payload) THEN json_extract(payload, '$.messageId') END
             FROM pending_ops WHERE kind = 'send' AND state = 'pending'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1).ok())))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, message) in letters {
        if message.is_some_and(|m| crate::mail::sent::is_out(staged, &m)) {
            continue;
        }
        tx.execute(
            "UPDATE pending_ops SET state = 'failed',
                 payload = CASE WHEN json_valid(payload)
                                THEN json_set(payload, '$.error', 'held:restored')
                                ELSE payload END
             WHERE id = ?1",
            [id],
        )?;
    }
    // Mail that was filed here, and perhaps not yet on the server, is gone
    // from the list and not fetched again by itself. If it is still where it
    // was there, it is shown again.
    tx.execute(
        "UPDATE pending_ops SET kind = ?1, attempts = 0, not_before = 0
         WHERE kind IN ('archive', 'delete', 'junk', 'move') AND state = 'pending'",
        [BRING_BACK],
    )?;
    // Answers that perhaps never went out are not to look as if they had.
    tx.execute(
        "DELETE FROM invite_rsvps WHERE (account_id, event_uid) IN
           (SELECT account_id, json_extract(payload, '$.eventUid') FROM pending_ops
            WHERE kind = 'rsvp' AND state = 'pending' AND json_valid(payload))",
        [],
    )?;
    tx.execute(
        "UPDATE receipt_requests SET state = 0 WHERE message_pk IN
           (SELECT m.id FROM messages m JOIN pending_ops o ON o.account_id = m.account_id
            WHERE o.kind = 'receipt' AND o.state = 'pending' AND json_valid(o.payload)
              AND m.message_id = json_extract(o.payload, '$.originalMessageId'))",
        [],
    )?;
    tx.execute(
        "DELETE FROM pending_ops WHERE kind NOT IN ('send', 'save_draft', ?1, ?2)",
        [FILE_SENT, BRING_BACK],
    )?;
    Ok(())
}

/// What the start of the app made of a restore.
#[derive(Debug)]
pub enum Finish {
    /// There was none.
    Nothing,
    Done,
    /// Another program had the mailbox open. All is as it was, and the
    /// restore is off.
    NotDone(std::io::Error),
    /// It could not be finished, and what is there is neither the one nor the
    /// other: it must not be opened. The next start goes on with it.
    Halfway(std::io::Error),
}

/// At startup, before the database is opened: change over to a restore that
/// has been put together. What was here is set aside, not deleted.
pub fn finish(data_dir: &Path) -> Finish {
    let staged = data_dir.join(RESTORING);
    if !staged.join(READY).exists() {
        // One that was being put together when the app ended.
        let _ = std::fs::remove_dir_all(&staged);
        return Finish::Nothing;
    }
    let mut begun = !staged.join("skim.db").exists();
    match change_over(data_dir, &staged, &mut begun) {
        Ok(()) => Finish::Done,
        Err(e) if begun => Finish::Halfway(e),
        Err(e) => {
            // Not some other day, when nobody thinks of it any more.
            if std::fs::remove_file(staged.join(READY)).is_err() {
                return Finish::Halfway(e);
            }
            let _ = std::fs::remove_dir_all(&staged);
            Finish::NotDone(e)
        }
    }
}

/// `begun` is set once anything has been moved.
fn change_over(data_dir: &Path, staged: &Path, begun: &mut bool) -> std::io::Result<()> {
    // The name is settled once, for a start that has to go on with this.
    let note = staged.join("aside");
    let aside = match std::fs::read_to_string(&note) {
        Ok(name) if name.starts_with(ASIDE) => name,
        _ => {
            let name = format!("{ASIDE}{}", now());
            std::fs::write(&note, &name)?;
            name
        }
    };
    let aside = data_dir.join(aside);
    *begun |= aside.join("skim.db").exists();
    std::fs::create_dir_all(&aside)?;
    // Each only as long as the new one waits to take its place. The database
    // first: where another program has it open, nothing has been moved yet.
    for name in ["skim.db", "attachments", "sent"] {
        let new = staged.join(name);
        if !new.exists() {
            continue;
        }
        set_aside(data_dir, &aside, name)?;
        *begun = true;
        if name == "skim.db" {
            for journal in ["skim.db-wal", "skim.db-shm"] {
                set_aside(data_dir, &aside, journal)?;
            }
        }
        insist(|| std::fs::rename(&new, data_dir.join(name)))?;
    }
    // All is in place. What is left of it is not worth a word: without the
    // note that it is ready, it is swept away.
    std::fs::remove_file(staged.join(READY))?;
    let _ = std::fs::remove_dir_all(staged);
    // On a new computer there was nothing to keep.
    let _ = std::fs::remove_dir(&aside);
    Ok(())
}

/// Move `name` out of the way, unless that has been done.
fn set_aside(data_dir: &Path, aside: &Path, name: &str) -> std::io::Result<()> {
    let (from, to) = (data_dir.join(name), aside.join(name));
    if from.exists() && !to.exists() {
        insist(|| std::fs::rename(&from, &to))?;
    }
    Ok(())
}

/// For ten seconds: the app this one is started from may not have let go of
/// its files yet.
fn insist(mut f: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    for _ in 0..50 {
        if f().is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    f()
}

/// A restore that was put together is not to be.
pub fn call_off(data_dir: &Path) {
    let staged = data_dir.join(RESTORING);
    let _ = std::fs::remove_file(staged.join(READY));
    let _ = std::fs::remove_dir_all(staged);
}

/// At startup: remove what restores set aside more than a month ago, and the
/// working copy of a backup the app was ended in.
pub fn sweep(data_dir: &Path) {
    let _ = std::fs::remove_dir_all(data_dir.join(WORK));
    forget(data_dir, now() - KEEP_ASIDE);
}

/// Remove what was set aside before `then`. With an account, all of it: its
/// mail is not to stay behind.
pub fn forget(data_dir: &Path, then: i64) {
    for entry in std::fs::read_dir(data_dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let old = name
            .strip_prefix(ASIDE)
            .and_then(|t| t.parse::<i64>().ok())
            .is_some_and(|t| t <= then);
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The accounts' letters that wait to go out: a restore would leave them
/// behind in the mailbox that is set aside.
pub fn letters_waiting(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM pending_ops WHERE kind IN ('send', 'rsvp', 'receipt')
               AND state = 'pending' LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

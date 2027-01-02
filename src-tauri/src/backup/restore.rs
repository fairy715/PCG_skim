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
use crate::db::models::Account;
use crate::db::{accounts, queries};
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
    /// Not for the window, which has no business with what is in it.
    #[serde(skip)]
    pub place: Place,
}

/// The backups in a folder the user picked: it may be the folder itself, or
/// one up to two levels above it.
pub fn find(picked: &Place) -> Result<Vec<Found>> {
    fn here(dir: &Place) -> Option<Found> {
        let m = read_marker(dir).or_else(|| {
            let name = dir.name()?;
            // Without it the backups are as good. The name says whose.
            let (computer, user) = name.strip_prefix(FOLDER)?.split_once('_')?;
            Some(Marker {
                format: FORMAT,
                computer: computer.to_string(),
                user: user.to_string(),
                accounts: Vec::new(),
                times: Vec::new(),
            })
        })?;
        let times = snapshots_in(dir).ok()?;
        (!times.is_empty()).then(|| Found {
            path: dir.shown(),
            computer: m.computer,
            user: m.user,
            accounts: m.accounts,
            times,
            place: dir.clone(),
        })
    }
    fn look(dir: &Place, deeper: bool, out: &mut Vec<Found>) {
        // Others' folders on a shared drive cannot be read, and need not be.
        for item in dir.list("").into_iter().flatten().filter(|item| item.dir) {
            // Only by name: a shared drive has thousands of others.
            if item.name.starts_with(FOLDER) {
                out.extend(here(&dir.below(&item.name)));
            } else if deeper {
                look(&dir.below(&item.name), false, out);
            }
        }
    }
    picked.reach().map_err(outside)?;
    let mut out: Vec<Found> = here(picked).into_iter().collect();
    if out.is_empty() {
        // On a server the address is one that was given, and looking about costs
        // a question a folder.
        look(picked, matches!(picked, Place::Folder(_)), &mut out);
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
    /// This computer, a new one, backs up to where this came from from now on.
    pub goes_on: bool,
}

/// Put the backup of `at` together beside the mailbox in `data_dir`, for the
/// next start to change over to ([`ready`], [`finish`]). Nothing that is there
/// is touched.
pub fn stage(root: &Place, at: i64, data_dir: &Path, watch: &dyn Watch) -> Result<Staged> {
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
    // Known at once, and not after half an hour.
    let there = blobs_in(root).map_err(outside)?;
    if manifest
        .db
        .iter()
        .any(|h| !there.contains_key(&format!("{h}.z")))
    {
        return Err(incomplete());
    }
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

fn incomplete() -> SkimError {
    SkimError::other("backup_incomplete", "a piece of the mailbox is not there")
}

fn gather(
    root: &Place,
    manifest: &Manifest,
    staged: &Path,
    data_dir: &Path,
    total: u64,
    watch: &dyn Watch,
) -> Result<Staged> {
    let is_gone =
        |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound && root.has("").is_ok();
    let mut done = 0;
    let path = staged.join("skim.db");
    let mut db = std::fs::File::create(&path).map_err(inside)?;
    for hash in &manifest.db {
        if watch.stopped() {
            return Err(stopped());
        }
        let file = match root.open(&blob(&format!("{hash}.z"))) {
            // Not the same as damaged: a folder that is kept in step with a
            // server may have yet to get it.
            Err(e) if is_gone(&e) => return Err(incomplete()),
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
        // One attachment less is better than no mailbox: one that is not
        // there, cannot be read, or that a virus scanner takes away.
        let whole = match root.open(&blob(&part.hash)) {
            Ok(from) => copy(from.take(part.size), &to)?,
            Err(_) => None,
        };
        if whole.as_ref() == Some(&part.hash) {
            if part.path.starts_with("attachments/") {
                // The mark Windows warns by is no part of a file's contents,
                // and did not come along.
                crate::mail::attachment_files::mark_from_internet(&to);
            }
        } else if let Err(e) = root.has(SNAPSHOTS) {
            // It is not this one file.
            return Err(outside(e));
        } else {
            let _ = std::fs::remove_file(&to);
            result.missing += 1;
        }
        done += part.size;
        watch.at(done, total);
    }

    (result.strangers, result.goes_on) =
        settle(&path, manifest, root, staged, data_dir, result.missing)?;
    Ok(result)
}

/// Write what is read from `from` to a file of its own, and say what it was.
/// `None` where either would not go; an error only for want of room.
fn copy(mut from: impl Read, to: &Path) -> Result<Option<String>> {
    let full = |e: std::io::Error| {
        if crate::mail::sent::is_full(&e) {
            Err(inside(e))
        } else {
            Ok(None)
        }
    };
    let mut file = match std::fs::File::create(to) {
        Ok(file) => file,
        Err(e) => return full(e),
    };
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let Ok(n) = from.read(&mut buf) else {
            return Ok(None);
        };
        if n == 0 {
            return Ok(Some(hex(&hasher.finalize())));
        }
        hasher.update(&buf[..n]);
        if let Err(e) = file.write_all(&buf[..n]) {
            return full(e);
        }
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
    settings: HashMap<String, String>,
    directories: Vec<(String, String, i64, String, i64)>,
    keep_days: Vec<(String, i64)>,
    image_senders: Vec<(String, i64)>,
}

impl Here {
    fn of(data_dir: &Path) -> rusqlite::Result<Self> {
        let path = data_dir.join("skim.db");
        if !path.exists() {
            return Ok(Self::default());
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        let has = |table: &str| {
            conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
                .exists([table])
        };
        let mut here = Self {
            accounts: accounts::list(&conn)?,
            settings: conn
                .prepare(
                    "SELECT key, value FROM settings
                     WHERE typeof(key) = 'text' AND typeof(value) = 'text'",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?,
            image_senders: conn
                .prepare("SELECT addr, allowed_at FROM remote_image_senders")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?,
            ..Self::default()
        };
        // These come with the first account that needs them.
        if has("directory_settings")? {
            here.directories = conn
                .prepare("SELECT account_id, host, port, bind_user, off FROM directory_settings")?
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
        }
        if has("pop3_options")? {
            here.keep_days = conn
                .prepare("SELECT account_id, keep_days FROM pop3_options")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
        }
        Ok(here)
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

/// Everything in a database that is not a plain table or index: what does
/// things by itself. SQLite is not particular about how the kind is written,
/// so whatever is not written as the app writes it counts as well.
fn doings(conn: &Connection) -> rusqlite::Result<Vec<(String, String, String)>> {
    let all: Vec<(String, String, String)> = conn
        .prepare("SELECT type, name, COALESCE(sql, '') FROM sqlite_master ORDER BY name, type")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(all
        .into_iter()
        .filter(|(kind, _, sql)| {
            let sql = sql.to_ascii_lowercase();
            let plain = kind == "table" || kind == "index";
            // `ON CONFLICT IGNORE` in a table lets a change come to nothing
            // without a word. None of the app's has it.
            !plain || sql.contains("virtual") || sql.contains("conflict")
        })
        .map(|(kind, name, sql)| (kind, name, words(&sql)))
        .collect())
}

/// What the tables themselves do when something else changes, and how those
/// are defined that say where mail and passwords go: a foreign key can set a
/// server back long after it was put right.
fn rules(conn: &Connection, model: &Connection) -> rusqlite::Result<Vec<String>> {
    let tables: Vec<String> = model
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut rules = Vec::new();
    for table in &tables {
        let keys: Vec<String> = conn
            .prepare(
                "SELECT \"table\" || ' ' || \"from\" || ' ' || coalesce(\"to\", '') || ' '
                        || on_update || ' ' || on_delete
                 FROM pragma_foreign_key_list(?1) ORDER BY 1",
            )?
            .query_map([table], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        rules.push(format!("{table}: {}", keys.join("; ")));
    }
    // Those made outside of the numbered steps are not written the same way in
    // a new database and in one that has grown: what counts is what they are.
    for table in ["directory_settings", "pop3_options"] {
        let columns: Vec<String> = conn
            .prepare(
                "SELECT name || ' ' || upper(type) || ' ' || \"notnull\" || ' '
                        || coalesce(dflt_value, '') || ' ' || pk || ' ' || hidden
                 FROM pragma_table_xinfo(?1) ORDER BY name",
            )?
            .query_map([table], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        rules.push(format!("{table}: {}", columns.join("; ")));
    }
    for table in ["accounts", "settings", "pending_ops"] {
        let sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .optional()?;
        rules.push(words(&sql.unwrap_or_default()));
    }
    Ok(rules)
}

/// A definition without the way its lines happen to end and be set in.
fn words(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Make the database of a backup fit to go on from, here and now. Returns the
/// accounts in it that this computer does not have, and whether the next
/// backups go to where it came from.
fn settle(
    path: &Path,
    manifest: &Manifest,
    root: &Place,
    staged: &Path,
    data_dir: &Path,
    missing: usize,
) -> Result<(Vec<String>, bool)> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA trusted_schema = OFF; PRAGMA journal_mode = DELETE; PRAGMA foreign_keys = ON;",
    )?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != manifest.schema {
        return Err(damaged("its version is not what the list says"));
    }
    bring_up(&mut conn).map_err(damaged)?;
    let mut model = Connection::open_in_memory()?;
    bring_up(&mut model)?;
    if doings(&conn)? != doings(&model)? || rules(&conn, &model)? != rules(&model, &model)? {
        return Err(damaged("there is something in it this app did not make"));
    }

    let here = Here::of(data_dir)?;
    let tx = conn.transaction()?;
    tx.execute(
        "DELETE FROM settings WHERE typeof(key) <> 'text' OR typeof(value) <> 'text'",
        [],
    )?;
    let strangers = keep_ours(&tx, &here).map_err(damaged)?;
    plain_payloads(&tx).map_err(damaged)?;
    keep_paths(&tx, &manifest.data_dir, data_dir).map_err(damaged)?;
    quiet_queue(&tx, staged, data_dir).map_err(damaged)?;

    for key in KEYS.iter().chain(&["update_relaunch", "update_installed"]) {
        tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    }
    // Where this computer backs up to, if it does. On a new one, where the
    // backup was found.
    let new = here.accounts.is_empty();
    let same = root.name() == Some(folder_name());
    let set_up = here.settings.contains_key(DIR_KEY);
    let to = match here.settings.get(DIR_KEY) {
        Some(dir) => Some((dir.clone(), here.settings.get(USER_KEY).cloned())),
        None => root
            .parent()
            .filter(|picked| new && begin(picked).is_ok())
            .map(|picked| (picked.shown(), picked.user().map(str::to_string))),
    };
    let goes_on = to.is_some() && !set_up;
    if let Some((dir, user)) = to {
        queries::set_setting(&tx, DIR_KEY, &dir)?;
        if let Some(user) = user {
            queries::set_setting(&tx, USER_KEY, &user)?;
        }
        queries::set_setting(&tx, SINCE_KEY, &now().to_string())?;
        if !new || same {
            // Today's last one is the way back from this, and the next of the
            // same day would take its place.
            queries::set_setting(&tx, STOPPED_KEY, &now().to_string())?;
            if let Some(last) = here.settings.get(LAST_KEY) {
                queries::set_setting(&tx, LAST_KEY, last)?;
            }
        }
    }
    let told = serde_json::json!({
        "at": manifest.at,
        "same": same,
        "missing": missing,
        "servers": unknown_servers(&tx, &strangers, &here)?,
    });
    queries::set_setting(&tx, RESTORED_KEY, &told.to_string())?;
    crate::db::fts::index_anew(&tx)?;
    // It reads as it has to for the app to start with it.
    check(&tx, &here).map_err(damaged)?;
    tx.commit()?;
    Ok((strangers, goes_on))
}

/// Whether a server is one of those of an address's company, or at least in
/// its own domain, where only the company can put one.
fn is_of(email: &str, host: &str) -> bool {
    let domain = email.rsplit('@').next().unwrap_or_default();
    crate::company::is_mail_server(email, host)
        || (!domain.is_empty()
            && host
                .to_ascii_lowercase()
                .ends_with(&format!(".{}", domain.to_ascii_lowercase())))
}

/// Servers and switches as they are on this computer. The password goes to
/// the server an account names, without a question.
fn keep_ours(tx: &Connection, here: &Here) -> rusqlite::Result<Vec<String>> {
    let mut strangers = Vec::new();
    for theirs in accounts::list(tx)? {
        let id = &theirs.id;
        // It becomes the name a password is kept under. One the app did not
        // make could come to mean that of another account.
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(rusqlite::Error::InvalidParameterName(id.clone()));
        }
        let Some(ours) = here.accounts.iter().find(|a| a.id == *id) else {
            // Its directory is asked with the same password, at the first
            // address that is typed.
            tx.execute("DELETE FROM directory_settings WHERE account_id = ?1", [id])?;
            // The same address, added again: the servers are known here.
            let again = here.accounts.iter().find(|a| {
                a.email.eq_ignore_ascii_case(&theirs.email) && a.provider == theirs.provider
            });
            if let Some(ours) = again {
                let mut ours = ours.clone();
                ours.id = id.clone();
                tx.execute(
                    "UPDATE accounts SET auth_kind = ?2 WHERE id = ?1",
                    params![id, ours.auth_kind],
                )?;
                accounts::update_servers(tx, &ours)?;
                strangers.push(id.clone());
                continue;
            }
            // A token, which needs no typing, goes to those it is for alone.
            if theirs.auth_kind == "oauth"
                && ![&theirs.imap_host, &theirs.smtp_host].iter().all(|h| {
                    [".gmail.com", ".office365.com", ".outlook.com"]
                        .iter()
                        .any(|of| h.to_ascii_lowercase().ends_with(of))
                })
            {
                return Err(rusqlite::Error::InvalidParameterName(theirs.imap_host));
            }
            // A company address has the company's servers, whatever it says.
            // (Not one that has moved to Microsoft 365, which has no password.)
            let known =
                crate::company::mail_preset(&theirs.email).filter(|_| theirs.auth_kind != "oauth");
            if let Some(known) = known {
                if ![&theirs.imap_host, &theirs.smtp_host]
                    .iter()
                    .all(|host| is_of(&theirs.email, host))
                {
                    tx.execute(
                        "UPDATE accounts SET provider = ?2, imap_host = ?3, imap_port = ?4,
                                smtp_host = ?5, smtp_port = ?6, smtp_security = ?7 WHERE id = ?1",
                        params![
                            id,
                            known.provider,
                            known.imap_host,
                            known.imap_port,
                            known.smtp_host,
                            known.smtp_port,
                            known.smtp_security
                        ],
                    )?;
                }
            }
            strangers.push(id.clone());
            continue;
        };
        tx.execute(
            "UPDATE accounts SET email = ?2, provider = ?3, auth_kind = ?4 WHERE id = ?1",
            params![id, ours.email, ours.provider, ours.auth_kind],
        )?;
        // With what goes along with a move to another server.
        accounts::update_servers(tx, ours)?;
        tx.execute("DELETE FROM directory_settings WHERE account_id = ?1", [id])?;
        for d in here.directories.iter().filter(|d| d.0 == *id) {
            tx.execute(
                "INSERT INTO directory_settings (account_id, host, port, bind_user, off)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![d.0, d.1, d.2, d.3, d.4],
            )?;
        }
        // How long mail stays on the server is what was chosen last.
        tx.execute("DELETE FROM pop3_options WHERE account_id = ?1", [id])?;
        for (_, days) in here.keep_days.iter().filter(|d| d.0 == *id) {
            tx.execute(
                "INSERT INTO pop3_options (account_id, keep_days) VALUES (?1, ?2)",
                params![id, days],
            )?;
        }
    }
    // And is counted from now: nothing goes from the server because of an old
    // date in the backup.
    tx.execute("UPDATE pop3_seen SET seen_at = unixepoch()", [])?;
    tx.execute("DELETE FROM remote_image_senders", [])?;
    for (addr, at) in &here.image_senders {
        tx.execute(
            "INSERT OR REPLACE INTO remote_image_senders (addr, allowed_at) VALUES (?1, ?2)",
            params![addr, at],
        )?;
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

/// The servers of accounts this computer does not know, and nobody can tell
/// for right: to be shown before a password is typed.
fn unknown_servers(
    tx: &Connection,
    strangers: &[String],
    here: &Here,
) -> rusqlite::Result<Vec<String>> {
    let mut servers: Vec<String> = accounts::list(tx)?
        .into_iter()
        .filter(|a| strangers.contains(&a.id) && a.provider != crate::mail::local_store::ARCHIVE)
        .filter(|a| a.auth_kind != "oauth")
        .filter(|a| {
            !here.accounts.iter().any(|ours| {
                ours.email.eq_ignore_ascii_case(&a.email)
                    && (&ours.imap_host, &ours.smtp_host) == (&a.imap_host, &a.smtp_host)
            })
        })
        .filter(|a| {
            ![&a.imap_host, &a.smtp_host]
                .iter()
                .all(|host| crate::company::is_mail_server(&a.email, host))
        })
        .flat_map(|a| [a.imap_host, a.smtp_host])
        .filter(|host| !host.is_empty())
        .collect();
    servers.sort();
    servers.dedup();
    Ok(servers)
}

/// That what was written is there, and that the app can read what it reads
/// first at every start.
fn check(tx: &Connection, here: &Here) -> Result<()> {
    let wrong = || SkimError::other("backup_damaged", "a change to it did not take");
    let now = accounts::list(tx)?;
    for ours in &here.accounts {
        let same = |a: &&Account| {
            (
                &a.email,
                &a.provider,
                &a.auth_kind,
                &a.imap_host,
                a.imap_port,
            ) == (
                &ours.email,
                &ours.provider,
                &ours.auth_kind,
                &ours.imap_host,
                ours.imap_port,
            ) && (&a.imap_user, &a.smtp_host, a.smtp_port, &a.smtp_security)
                == (
                    &ours.imap_user,
                    &ours.smtp_host,
                    ours.smtp_port,
                    &ours.smtp_security,
                )
        };
        if now.iter().filter(|a| a.id == ours.id).any(|a| !same(&a)) {
            return Err(wrong());
        }
    }
    for account in &now {
        queries::list_folders(tx, &account.id)?;
    }
    for key in OURS {
        if queries::get_setting(tx, key)?.as_ref() != here.settings.get(key) {
            return Err(wrong());
        }
    }
    let waiting: i64 = tx.query_row(
        "SELECT COUNT(*) FROM pending_ops WHERE state = 'pending' AND kind NOT IN (?1, ?2)",
        [FILE_SENT, BRING_BACK],
        |r| r.get(0),
    )?;
    if waiting > 0 {
        return Err(wrong());
    }
    crate::db::drafts::unsent(tx)?;
    Ok(())
}

/// Every payload written anew as this app reads it. Of a name that is there
/// twice, the database takes the first and the app the last: what is looked
/// at here must be what is done later.
fn plain_payloads(tx: &Connection) -> rusqlite::Result<()> {
    let ops: Vec<(i64, String)> = tx
        .prepare("SELECT id, payload FROM pending_ops")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, payload) in ops {
        let plain = serde_json::from_str::<serde_json::Value>(&payload)
            .ok()
            .filter(serde_json::Value::is_object);
        match plain {
            Some(plain) => tx.execute(
                "UPDATE pending_ops SET payload = ?2 WHERE id = ?1",
                params![id, plain.to_string()],
            )?,
            None => tx.execute("DELETE FROM pending_ops WHERE id = ?1", [id])?,
        };
    }
    Ok(())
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
        .prepare("SELECT id, json_extract(payload, '$.path') FROM pending_ops WHERE kind = ?1")?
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
fn quiet_queue(tx: &Connection, staged: &Path, data_dir: &Path) -> rusqlite::Result<()> {
    // A letter that waited to go out may have gone out. Only the user can
    // tell, and sends it — but for one whose copy says that it has: that is
    // filed, and not sent. A draft that waited to be saved may have been
    // written on since: saved now, it would take the place of the later one.
    let letters: Vec<(i64, Option<String>)> = tx
        .prepare(
            "SELECT id, CASE kind WHEN 'send' THEN json_extract(payload, '$.messageId') END
             FROM pending_ops WHERE kind IN ('send', 'save_draft') AND state = 'pending'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1).ok())))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, message) in letters {
        let copy = message
            .as_deref()
            .and_then(|m| crate::mail::sent::copy_that_went(staged, m));
        if let (Some(message), Some(copy)) = (message, copy) {
            // All that is left to do is to file it. It is not left to send,
            // for the engine to find that out: what it goes by may be gone.
            let path = data_dir
                .join("sent")
                .join(copy.file_name().unwrap_or_default());
            // One that was a draft on the server went out under its name.
            let message = std::fs::read(&copy)
                .ok()
                .and_then(|raw| crate::db::follow_ups::message_id_of(&raw))
                .unwrap_or(message);
            let payload =
                serde_json::json!({ "path": path.to_string_lossy(), "messageId": message });
            let draft: Option<i64> = tx.query_row(
                "SELECT json_extract(payload, '$.draftId') FROM pending_ops WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?;
            if let Some(draft) = draft {
                // And the copy of it among the drafts, which looks unsent.
                if let Some((pk, _)) = crate::mail::local_store::take_draft_copy(tx, draft)? {
                    let files = staged.join("attachments").join(pk.to_string());
                    let _ = std::fs::remove_dir_all(files);
                }
                tx.execute("DELETE FROM drafts WHERE id = ?1", [draft])?;
            }
            tx.execute(
                "UPDATE pending_ops SET kind = ?2, payload = ?3, attempts = 0, not_before = 0
                 WHERE id = ?1",
                params![id, FILE_SENT, payload.to_string()],
            )?;
            continue;
        }
        tx.execute(
            "UPDATE pending_ops SET state = 'failed',
                 payload = json_set(payload, '$.error', 'held:restored')
             WHERE id = ?1",
            [id],
        )?;
    }
    // A draft that was to be saved, and the one on the server by the same
    // name, may be two by now: saved again, it is added and replaces nothing.
    tx.execute(
        "UPDATE drafts SET imap_message_id = NULL, origin_message_id = NULL
         WHERE account_id IN (SELECT id FROM accounts WHERE provider <> ?1)
           AND id IN (SELECT json_extract(payload, '$.draftId') FROM pending_ops
                      WHERE kind = 'save_draft')",
        [crate::mail::local_store::POP3],
    )?;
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
            WHERE kind = 'rsvp' AND state = 'pending')",
        [],
    )?;
    tx.execute(
        "UPDATE receipt_requests SET state = 0 WHERE message_pk IN
           (SELECT m.id FROM messages m JOIN pending_ops o ON o.account_id = m.account_id
            WHERE o.kind = 'receipt' AND o.state = 'pending'
              AND m.message_id = json_extract(o.payload, '$.originalMessageId'))",
        [],
    )?;
    // The draft a letter was sent from may stay on the server: nothing is
    // deleted there on the word of a backup.
    tx.execute(
        "UPDATE pending_ops SET payload = json_remove(payload, '$.serverDraft') WHERE kind = ?1",
        [FILE_SENT],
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

/// The next start is to change over to what has been put together. The last
/// thing before it: until then, whatever happens, nothing will.
pub fn ready(data_dir: &Path) -> Result<()> {
    std::fs::write(data_dir.join(RESTORING).join(READY), b"").map_err(inside)
}

/// A restore that was put together is not to be.
pub fn call_off(data_dir: &Path) {
    let _ = std::fs::remove_dir_all(data_dir.join(RESTORING));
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

/// Whether letters wait to go out: a restore would leave them behind in the
/// mailbox that is set aside. What the user cannot see, and do nothing about,
/// counts only while it is on its way: an answer, a copy for Sent.
pub fn letters_waiting(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM pending_ops WHERE state = 'pending' AND (kind = 'send'
               OR (kind IN ('rsvp', 'receipt', 'file_sent') AND created_at > unixepoch() - 600))
             LIMIT 1",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

//! Automatic backup of the whole mailbox to a folder the user picks, and the
//! way back, on this computer or a new one (fork addition — see
//! pcg/備份設計.md).
//!
//! A POP3 server keeps mail for two weeks; what is older is on this disk and
//! nowhere else. The folder is any the user can write to: a network drive, a
//! second disk, a stick.
//!
//! What is there:
//!
//! ```text
//! ShibaMail_<computer>_<user>\
//!   shiba-mail-backup.json   whose it is, for the list to restore from
//!   snapshots\<unix time>.json.gz   one per backup: what it is made of
//!   blobs\<ab>\<sha-256>[.z]   the pieces, each once, shared by all of them
//! ```
//!
//! The pieces are the attachment files and the database cut into blocks, each
//! under the hash of what is in it. A day's backup writes those that are not
//! there yet and then its list, last: one cut short leaves the earlier ones as
//! they were, and the next goes on from what is already there.
//!
//! Passwords are not in it: they are in Windows Credential Manager, and the
//! copy lies on a disk others may have access to. Neither is the search index,
//! the half of the database that changes all over with every message; it is
//! made again after a restore.

use crate::db::queries;
use crate::error::{Result, SkimError};
use chrono::{Datelike, TimeZone};
use flate2::read::{DeflateDecoder, GzDecoder};
use flate2::write::{DeflateEncoder, GzEncoder};
use flate2::Compression;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// A block of the database. Small enough that a day of mail touches a small
/// part of them, large enough that a mailbox is not a hundred thousand files.
const BLOCK: usize = 256 * 1024;
/// Room to leave on a disk beside what is written to it.
const SPARE: u64 = 200 * 1024 * 1024;
const FORMAT: u32 = 1;

const MARKER: &str = "shiba-mail-backup.json";
const SNAPSHOTS: &str = "snapshots";
const BLOBS: &str = "blobs";
const ENDING: &str = ".json.gz";

/// Under the data directory: the copy of the database a backup is made from.
const WORK: &str = "backup-work";
/// Under the data directory: a restore being put together, and the file that
/// says all of it is there, for the next start to change over to.
const RESTORING: &str = "restoring";
const READY: &str = "ready";
/// Under the data directory: what was here before a restore.
const ASIDE: &str = "before-restore-";
const KEEP_ASIDE: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

/// The directories of files the database speaks of.
const FILES: [&str; 2] = ["attachments", "sent"];

/// Settings that are about the backup itself.
pub const DIR_KEY: &str = "backup_dir";
pub const SINCE_KEY: &str = "backup_since";
pub const LAST_KEY: &str = "backup_last";
pub const ERROR_KEY: &str = "backup_error";
pub const TRIED_KEY: &str = "backup_tried";
/// Of which moment the mailbox is, until the user has been told.
pub const RESTORED_KEY: &str = "restored_from";

/// How far a backup or a restore is, and whether it is to go on.
pub trait Watch: Sync {
    fn at(&self, _done: u64, _total: u64) {}
    fn stopped(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    format: u32,
    computer: String,
    user: String,
    accounts: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FilePart {
    /// Under the data directory, with `/`.
    path: String,
    size: u64,
    modified: i64,
    hash: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    format: u32,
    app: String,
    /// The version of the database, which an older app cannot read.
    schema: i64,
    at: i64,
    messages: i64,
    /// Where all this was, for the paths the database holds.
    data_dir: String,
    db_size: u64,
    db: Vec<String>,
    files: Vec<FilePart>,
}

impl Manifest {
    fn size(&self) -> u64 {
        self.db_size + self.files.iter().map(|f| f.size).sum::<u64>()
    }
}

/// What went wrong with the backup folder, as the code the screen has words
/// for.
fn outside(e: std::io::Error) -> SkimError {
    use std::io::ErrorKind as K;
    let code = match e.kind() {
        _ if crate::mail::sent::is_full(&e) => "backup_full",
        K::PermissionDenied | K::ReadOnlyFilesystem => "backup_denied",
        K::NotFound
        | K::NotADirectory
        | K::HostUnreachable
        | K::NetworkUnreachable
        | K::NetworkDown
        | K::NotConnected
        | K::TimedOut => "backup_gone",
        // What Windows says of a network drive that is not there.
        _ if matches!(
            e.raw_os_error(),
            Some(21 | 53 | 55 | 59 | 64 | 67 | 121 | 1167 | 1203 | 1222 | 1231)
        ) =>
        {
            "backup_gone"
        }
        _ => "backup_io",
    };
    SkimError::other(code, e.to_string())
}

/// The same for this computer's own disk.
fn inside(e: std::io::Error) -> SkimError {
    if crate::mail::sent::is_full(&e) {
        SkimError::other("backup_no_room", e.to_string())
    } else {
        e.into()
    }
}

fn stopped() -> SkimError {
    SkimError::other("backup_stopped", "stopped")
}

fn damaged(what: impl std::fmt::Display) -> SkimError {
    SkimError::other("backup_damaged", format!("the backup is damaged: {what}"))
}

fn hex(hash: &[u8]) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_of(mut from: impl Read) -> std::io::Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut size = 0;
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            return Ok((hex(&hasher.finalize()), size));
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The name of a backup's own folder: a computer and a user, so that a shared
/// folder holds many, and two computers never write to the same one.
fn folder_name() -> String {
    let of = |key: &str| std::env::var(key).unwrap_or_default();
    let safe = |s: String| -> String {
        s.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    };
    format!(
        "ShibaMail_{}_{}",
        safe(of("COMPUTERNAME")),
        safe(of("USERNAME"))
    )
}

/// The folder this computer backs up to, under the one the user picked.
pub fn folder_in(picked: &Path) -> PathBuf {
    picked.join(folder_name())
}

fn blob(root: &Path, name: &str) -> PathBuf {
    root.join(BLOBS)
        .join(name.get(..2).unwrap_or("00"))
        .join(name)
}

/// The names of the pieces that are there.
fn blobs_in(root: &Path) -> std::io::Result<HashSet<String>> {
    let mut names = HashSet::new();
    let top = match std::fs::read_dir(root.join(BLOBS)) {
        Ok(top) => top,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        Err(e) => return Err(e),
    };
    for dir in top {
        let dir = dir?;
        if dir.file_type()?.is_dir() {
            for file in std::fs::read_dir(dir.path())? {
                names.insert(file?.file_name().to_string_lossy().into_owned());
            }
        }
    }
    Ok(names)
}

/// Write one piece: under another name first, read back and compared, and
/// only then under its own. A piece with the right name is a whole one.
fn put(
    root: &Path,
    name: &str,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    check: impl FnOnce(std::fs::File) -> std::io::Result<bool>,
) -> Result<()> {
    let path = blob(root, name);
    let dir = path.parent().expect("a piece is in a directory");
    std::fs::create_dir_all(dir).map_err(outside)?;
    let part = root
        .join(BLOBS)
        .join(format!("{}.part", uuid::Uuid::new_v4().simple()));
    let written = (|| {
        let mut file = std::fs::File::create(&part)?;
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        if !check(std::fs::File::open(&part)?)? {
            return Err(std::io::Error::other("what was written reads back wrong"));
        }
        std::fs::rename(&part, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written.map_err(outside)
}

fn inflate(from: impl Read) -> std::io::Result<Vec<u8>> {
    let mut block = Vec::with_capacity(BLOCK);
    DeflateDecoder::new(from)
        .take(BLOCK as u64 + 1)
        .read_to_end(&mut block)?;
    Ok(block)
}

fn put_block(root: &Path, name: &str, block: &[u8]) -> Result<()> {
    put(
        root,
        name,
        |file| {
            let mut out = DeflateEncoder::new(Vec::new(), Compression::fast());
            out.write_all(block)?;
            file.write_all(&out.finish()?)
        },
        |file| Ok(inflate(std::io::BufReader::new(file))? == block),
    )
}

/// The backups in a folder, newest first.
fn snapshots_in(root: &Path) -> std::io::Result<Vec<i64>> {
    let mut times = Vec::new();
    match std::fs::read_dir(root.join(SNAPSHOTS)) {
        Ok(dir) => {
            for file in dir {
                let name = file?.file_name().to_string_lossy().into_owned();
                times.extend(
                    name.strip_suffix(ENDING)
                        .and_then(|t| t.parse::<i64>().ok()),
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    times.sort_unstable_by(|a, b| b.cmp(a));
    Ok(times)
}

fn snapshot(root: &Path, at: i64) -> PathBuf {
    root.join(SNAPSHOTS).join(format!("{at}{ENDING}"))
}

fn read_manifest(root: &Path, at: i64) -> Result<Manifest> {
    let file = std::fs::File::open(snapshot(root, at)).map_err(outside)?;
    let manifest: Manifest =
        serde_json::from_reader(std::io::BufReader::new(GzDecoder::new(file))).map_err(damaged)?;
    if manifest.format != FORMAT {
        return Err(SkimError::other(
            "backup_newer",
            "made by a newer version of the app",
        ));
    }
    Ok(manifest)
}

/// Which of the backups to keep: the last of each of the seven newest days
/// that have one, and of this week and each of the four newest before it.
fn to_keep(times: &[i64]) -> HashSet<i64> {
    let mut times = times.to_vec();
    times.sort_unstable_by(|a, b| b.cmp(a));
    let (mut days, mut weeks) = (HashSet::new(), HashSet::new());
    times
        .into_iter()
        .filter(|at| {
            let Some(day) = chrono::Local.timestamp_opt(*at, 0).earliest() else {
                return false;
            };
            let week = day.iso_week();
            let daily = days.insert(day.date_naive()) && days.len() <= 7;
            let weekly = weeks.insert((week.year(), week.week())) && weeks.len() <= 5;
            daily || weekly
        })
        .collect()
}

/// Remove the backups that are not to be kept, and the pieces none of the
/// others is made of.
fn tidy(root: &Path) -> Result<()> {
    let times = snapshots_in(root).map_err(outside)?;
    let keep = to_keep(&times);
    for at in times.iter().filter(|at| !keep.contains(at)) {
        std::fs::remove_file(snapshot(root, *at)).map_err(outside)?;
    }
    let mut used = HashSet::new();
    for at in &keep {
        // One that cannot be read may need any of them.
        let manifest = read_manifest(root, *at)?;
        used.extend(manifest.db.into_iter().map(|h| format!("{h}.z")));
        used.extend(manifest.files.into_iter().map(|f| f.hash));
    }
    for name in blobs_in(root).map_err(outside)? {
        if !used.contains(&name) {
            let _ = std::fs::remove_file(blob(root, &name));
        }
    }
    // What one that was cut short left half-written.
    for file in std::fs::read_dir(root.join(BLOBS)).map_err(outside)? {
        let path = file.map_err(outside)?.path();
        if path.extension().is_some_and(|e| e == "part") {
            let _ = std::fs::remove_file(path);
        }
    }
    Ok(())
}

/// A copy of the database as it is this moment, without its search index. The
/// app goes on reading and writing meanwhile.
fn copy_database(data_dir: &Path, work: &Path) -> Result<PathBuf> {
    let from =
        Connection::open_with_flags(data_dir.join("skim.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    from.busy_timeout(std::time::Duration::from_secs(30))?;
    let (size, _) = crate::db::maintenance::sizes(&from)?;
    if crate::db::maintenance::disk_free(work).is_some_and(|free| free < size + SPARE) {
        return Err(SkimError::other(
            "backup_no_room",
            "too little room on this computer for a copy of the mailbox",
        ));
    }
    let path = work.join("skim.db");
    let mut to = Connection::open(&path)?;
    to.execute_batch("PRAGMA synchronous = OFF")?;
    // All in one go: a write in between would have it begin again.
    rusqlite::backup::Backup::new(&from, &mut to)?.run_to_completion(
        i32::MAX,
        std::time::Duration::from_millis(50),
        None,
    )?;
    // A damaged mailbox must not push out the good ones.
    let check: String = to.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(SkimError::other(
            "backup_mailbox",
            format!("the mailbox itself is damaged: {check}"),
        ));
    }
    // What is deleted is written over with zeros, which are the same every day.
    to.execute_batch(
        "PRAGMA journal_mode = OFF; PRAGMA secure_delete = ON;
         INSERT INTO messages_fts(messages_fts) VALUES('delete-all');",
    )?;
    Ok(path)
}

/// Removes the working copy however the backup ends.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn modified(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// Every file under `dir`, by its path under the data directory.
fn files_under(data_dir: &Path, dir: &str, out: &mut Vec<(String, u64, i64)>) {
    let Ok(entries) = std::fs::read_dir(data_dir.join(dir)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Not a file but a note on one (a mark of where it came from), which
        // some systems list beside it.
        if name.contains(':') {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let path = format!("{dir}/{name}");
        if meta.is_dir() {
            files_under(data_dir, &path, out);
        } else if meta.is_file() {
            out.push((path, meta.len(), modified(&meta)));
        }
    }
}

/// Back up the mailbox in `data_dir` into the folder the user picked. Returns
/// the time it is filed under.
pub fn run(data_dir: &Path, picked: &Path, watch: &dyn Watch) -> Result<i64> {
    // Only the folder of its own is ever made: should the drive not be there,
    // another one must not take its place.
    if !picked.is_dir() {
        return Err(match std::fs::metadata(picked) {
            Err(e) => outside(e),
            Ok(_) => SkimError::other("backup_gone", "not a folder"),
        });
    }
    let root = folder_in(picked);
    std::fs::create_dir_all(root.join(SNAPSHOTS)).map_err(outside)?;
    std::fs::create_dir_all(root.join(BLOBS)).map_err(outside)?;

    let work = Scratch(data_dir.join(WORK));
    let _ = std::fs::remove_dir_all(&work.0);
    std::fs::create_dir_all(&work.0).map_err(inside)?;
    let copy = copy_database(data_dir, &work.0)?;
    let (schema, messages, accounts) = {
        let conn = Connection::open(&copy)?;
        let accounts = conn
            .prepare("SELECT email FROM accounts ORDER BY created_at")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        (
            conn.query_row("PRAGMA user_version", [], |r| r.get(0))?,
            conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?,
            accounts,
        )
    };
    let mut files = Vec::new();
    for dir in FILES {
        files_under(data_dir, dir, &mut files);
    }

    let db_size = std::fs::metadata(&copy).map_err(inside)?.len();
    let total = db_size + files.iter().map(|f| f.1).sum::<u64>();
    let mut done = 0u64;
    let mut there = blobs_in(&root).map_err(outside)?;
    // A file that has not changed since is not read again.
    let times = snapshots_in(&root).map_err(outside)?;
    let known: HashMap<String, FilePart> = times
        .first()
        .and_then(|at| read_manifest(&root, *at).ok())
        .map(|m| m.files.into_iter().map(|f| (f.path.clone(), f)).collect())
        .unwrap_or_default();

    let mut blocks = Vec::with_capacity((db_size as usize).div_ceil(BLOCK));
    let mut from = std::fs::File::open(&copy).map_err(inside)?;
    loop {
        let mut block = Vec::with_capacity(BLOCK);
        (&mut from)
            .take(BLOCK as u64)
            .read_to_end(&mut block)
            .map_err(inside)?;
        if block.is_empty() {
            break;
        }
        if watch.stopped() {
            return Err(stopped());
        }
        let hash = hex(&Sha256::digest(&block));
        let name = format!("{hash}.z");
        if !there.contains(&name) {
            put_block(&root, &name, &block)?;
            there.insert(name);
        }
        blocks.push(hash);
        done += block.len() as u64;
        watch.at(done, total);
    }
    drop(from);

    let mut parts = Vec::with_capacity(files.len());
    for (path, size, modified) in files {
        if watch.stopped() {
            return Err(stopped());
        }
        done += size;
        let same = known
            .get(&path)
            .filter(|k| k.size == size && k.modified == modified && there.contains(&k.hash));
        let hash = match same {
            Some(k) => k.hash.clone(),
            None => {
                let whole = data_dir.join(&path);
                // Deleted meanwhile, or held by a virus scanner: the rest is
                // worth having all the same.
                let Ok((hash, _)) = std::fs::File::open(&whole).and_then(hash_of) else {
                    continue;
                };
                if !there.contains(&hash) {
                    let Ok(mut from) = std::fs::File::open(&whole) else {
                        continue;
                    };
                    put(
                        &root,
                        &hash,
                        |file| std::io::copy(&mut from, file).map(|_| ()),
                        |file| Ok(hash_of(file)?.0 == hash),
                    )?;
                    there.insert(hash.clone());
                }
                hash
            }
        };
        parts.push(FilePart {
            path,
            size,
            modified,
            hash,
        });
        watch.at(done, total);
    }

    // Whose it is, and then the list that makes it a backup.
    let marker = Marker {
        format: FORMAT,
        computer: std::env::var("COMPUTERNAME").unwrap_or_default(),
        user: std::env::var("USERNAME").unwrap_or_default(),
        accounts,
    };
    let write = |path: PathBuf, bytes: &[u8]| -> Result<()> {
        let part = path.with_extension("part");
        let mut file = std::fs::File::create(&part).map_err(outside)?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(outside)?;
        drop(file);
        std::fs::rename(&part, &path).map_err(outside)
    };
    write(
        root.join(MARKER),
        &serde_json::to_vec_pretty(&marker).unwrap_or_default(),
    )?;
    let at = now().max(times.first().map_or(0, |t| t + 1));
    let manifest = Manifest {
        format: FORMAT,
        app: env!("CARGO_PKG_VERSION").into(),
        schema,
        at,
        messages,
        data_dir: data_dir.to_string_lossy().into_owned(),
        db_size,
        db: blocks,
        files: parts,
    };
    let mut packed = GzEncoder::new(Vec::new(), Compression::default());
    serde_json::to_writer(&mut packed, &manifest).map_err(|e| SkimError::Io(e.into()))?;
    write(snapshot(&root, at), &packed.finish()?)?;
    if let Err(e) = tidy(&root) {
        crate::append_log(
            "skim-backup.log",
            &format!("cannot remove old backups: {e}"),
        );
    }
    Ok(at)
}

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
    fn look(dir: &Path, depth: u8, out: &mut Vec<Found>) {
        if let Ok(text) = std::fs::read(dir.join(MARKER)) {
            let times = snapshots_in(dir).unwrap_or_default();
            if let (Ok(m), false) = (serde_json::from_slice::<Marker>(&text), times.is_empty()) {
                out.push(Found {
                    path: dir.to_string_lossy().into_owned(),
                    computer: m.computer,
                    user: m.user,
                    accounts: m.accounts,
                    times,
                });
            }
            return;
        }
        if depth == 0 {
            return;
        }
        // Others' folders on a shared drive cannot be read, and need not be.
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                look(&entry.path(), depth - 1, out);
            }
        }
    }
    std::fs::read_dir(picked).map_err(outside)?;
    let mut out = Vec::new();
    look(picked, 2, &mut out);
    out.sort_by_key(|f| std::cmp::Reverse(f.times[0]));
    Ok(out)
}

/// The path of a file in a backup, if it is one this app would have written:
/// nothing in a backup decides where on the disk it goes.
fn safe_path(path: &str) -> Option<PathBuf> {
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

/// Put the backup of `at` together beside the mailbox in `data_dir`, for the
/// next start to change over to ([`finish`]). Nothing that is there is touched.
/// Returns how many files of it are missing.
pub fn stage(root: &Path, at: i64, data_dir: &Path, watch: &dyn Watch) -> Result<usize> {
    let manifest = read_manifest(root, at)?;
    if manifest.schema > crate::db::latest_version() {
        return Err(SkimError::other(
            "backup_newer",
            "made by a newer version of the app",
        ));
    }
    let staged = data_dir.join(RESTORING);
    let _ = std::fs::remove_dir_all(&staged);
    std::fs::create_dir_all(&staged).map_err(inside)?;
    let total = manifest.size();
    if crate::db::maintenance::disk_free(&staged).is_some_and(|free| free < total + SPARE) {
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
) -> Result<usize> {
    let mut done = 0;
    let path = staged.join("skim.db");
    let mut db = std::fs::File::create(&path).map_err(inside)?;
    for hash in &manifest.db {
        if watch.stopped() {
            return Err(stopped());
        }
        let file = match std::fs::File::open(blob(root, &format!("{hash}.z"))) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && root.is_dir() => {
                return Err(damaged("a piece of the mailbox is missing"))
            }
            file => file.map_err(outside)?,
        };
        let block = inflate(std::io::BufReader::new(file)).map_err(|e| {
            // The drive went away, or what is on it is not what was written.
            if matches!(
                e.kind(),
                std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::UnexpectedEof
            ) {
                damaged(e)
            } else {
                outside(e)
            }
        })?;
        if hex(&Sha256::digest(&block)) != *hash {
            return Err(damaged("a piece of the mailbox has changed"));
        }
        db.write_all(&block).map_err(inside)?;
        done += block.len() as u64;
        watch.at(done, total);
    }
    db.sync_all().map_err(inside)?;
    if db.metadata().map_err(inside)?.len() != manifest.db_size {
        return Err(damaged("the mailbox has another size"));
    }
    drop(db);

    let mut missing = 0;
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
        match std::fs::File::open(blob(root, &part.hash)) {
            Ok(mut from) => {
                let mut file = std::fs::File::create(&to).map_err(inside)?;
                copy(&mut from, &mut file)?;
                drop(file);
                let (hash, _) = std::fs::File::open(&to).and_then(hash_of).map_err(inside)?;
                if hash != part.hash {
                    let _ = std::fs::remove_file(&to);
                    missing += 1;
                } else if part.path.starts_with("attachments/") {
                    // The mark Windows warns by is no part of a file's
                    // contents, and did not come along.
                    crate::mail::attachment_files::mark_from_internet(&to);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && root.is_dir() => missing += 1,
            Err(e) => return Err(outside(e)),
        }
        done += part.size;
        watch.at(done, total);
    }

    settle(&path, manifest, data_dir)?;
    std::fs::write(staged.join(READY), b"").map_err(inside)?;
    Ok(missing)
}

/// `std::io::copy`, knowing which side went wrong.
fn copy(from: &mut impl Read, to: &mut impl Write) -> Result<()> {
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = from.read(&mut buf).map_err(outside)?;
        if n == 0 {
            return Ok(());
        }
        to.write_all(&buf[..n]).map_err(inside)?;
    }
}

/// Make the database of a backup fit to go on from, here and now.
fn settle(path: &Path, manifest: &Manifest, data_dir: &Path) -> Result<()> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA foreign_keys = ON;")?;
    let tx = conn.transaction()?;
    // The files are where this computer's user has them.
    let (old, new) = (&manifest.data_dir, data_dir.to_string_lossy());
    tx.execute(
        "UPDATE attachments SET cache_path = ?2 || substr(cache_path, length(?1) + 1)
         WHERE lower(substr(cache_path, 1, length(?1))) = lower(?1)",
        params![old, new],
    )?;
    tx.execute(
        "UPDATE pending_ops SET payload = json_set(payload, '$.path',
             ?2 || substr(json_extract(payload, '$.path'), length(?1) + 1))
         WHERE json_valid(payload)
           AND lower(substr(json_extract(payload, '$.path'), 1, length(?1))) = lower(?1)",
        params![old, new],
    )?;
    // What was to be done on the server then may have been done since, and
    // undone: the server's own state is fetched instead. Letters that waited
    // to go out may have gone out: only the user can tell, and sends them.
    tx.execute(
        "DELETE FROM pending_ops
         WHERE kind NOT IN ('send', 'save_draft', 'file_sent', 'bring_back')",
        [],
    )?;
    tx.execute(
        "UPDATE pending_ops SET state = 'failed',
             payload = json_set(payload, '$.error', 'held:restored')
         WHERE kind = 'send' AND json_valid(payload)",
        [],
    )?;
    for key in [
        LAST_KEY,
        ERROR_KEY,
        TRIED_KEY,
        "update_relaunch",
        "update_installed",
    ] {
        tx.execute("DELETE FROM settings WHERE key = ?1", [key])?;
    }
    queries::set_setting(&tx, SINCE_KEY, &now().to_string())?;
    queries::set_setting(&tx, RESTORED_KEY, &manifest.at.to_string())?;
    crate::db::fts::index_anew(&tx)?;
    tx.commit()?;
    Ok(())
}

/// At startup, before the database is opened: change over to a restore that
/// has been put together. What was here is set aside, not deleted. Returns
/// whether there was one. Cut short, it goes on where it was.
pub fn finish(data_dir: &Path) -> std::io::Result<bool> {
    let staged = data_dir.join(RESTORING);
    if !staged.join(READY).exists() {
        // One that was being put together when the app ended.
        let _ = std::fs::remove_dir_all(&staged);
        return Ok(false);
    }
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
    std::fs::create_dir_all(&aside)?;
    // Each only as long as the new one waits to take its place. The database
    // first: where another program has it open, nothing has been moved yet.
    for name in ["skim.db", "attachments", "sent"] {
        let new = staged.join(name);
        if !new.exists() {
            continue;
        }
        set_aside(data_dir, &aside, name)?;
        if name == "skim.db" {
            for journal in ["skim.db-wal", "skim.db-shm"] {
                set_aside(data_dir, &aside, journal)?;
            }
        }
        patiently(|| std::fs::rename(&new, data_dir.join(name)))?;
    }
    std::fs::remove_dir_all(&staged)?;
    Ok(true)
}

/// Move `name` out of the way, unless that has been done.
fn set_aside(data_dir: &Path, aside: &Path, name: &str) -> std::io::Result<()> {
    let (from, to) = (data_dir.join(name), aside.join(name));
    if from.exists() && !to.exists() {
        patiently(|| std::fs::rename(&from, &to))?;
    }
    Ok(())
}

/// The app this one is started from may not have let go of its files yet.
fn patiently(mut f: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        match f() {
            Err(_) if tries < 50 => tries += 1,
            done => return done,
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Remove what restores set aside more than a month ago.
pub fn sweep(data_dir: &Path) {
    for entry in std::fs::read_dir(data_dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let old = name
            .strip_prefix(ASIDE)
            .and_then(|t| t.parse::<i64>().ok())
            .is_some_and(|t| now() - t > KEEP_ASIDE.as_secs() as i64);
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Whether two folders are on one disk, in two partitions or the same: if it
/// breaks, both are gone. `None` when that cannot be told.
#[cfg(windows)]
pub fn same_disk(a: &Path, b: &Path) -> Option<bool> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::Ioctl::{IOCTL_STORAGE_GET_DEVICE_NUMBER, STORAGE_DEVICE_NUMBER};
    use windows::Win32::System::IO::DeviceIoControl;

    let disk = |path: &Path| -> Option<(u32, u32)> {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return None;
        };
        let std::path::Prefix::Disk(letter) = prefix.kind() else {
            return None;
        };
        let volume = HSTRING::from(format!("\\\\.\\{}:", letter as char));
        let mut number = STORAGE_DEVICE_NUMBER::default();
        // SAFETY: no access is asked for, only the device's own number, into a
        // place of the right size; the handle is closed again.
        unsafe {
            let handle = CreateFileW(
                &volume,
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .ok()?;
            let asked = DeviceIoControl(
                handle,
                IOCTL_STORAGE_GET_DEVICE_NUMBER,
                None,
                0,
                Some((&raw mut number).cast()),
                std::mem::size_of::<STORAGE_DEVICE_NUMBER>() as u32,
                None,
                None,
            );
            let _ = CloseHandle(handle);
            asked.ok()?;
        }
        Some((number.DeviceType, number.DeviceNumber))
    };
    Some(disk(a)? == disk(b)?)
}

#[cfg(not(windows))]
pub fn same_disk(_a: &Path, _b: &Path) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use std::sync::atomic::{AtomicU64, Ordering};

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

    fn mailbox(data: &Path) -> Db {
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

    fn arrive(db: &Db, data: &Path, n: u32) -> i64 {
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
        assert_eq!(stage(root, at, data, &Quiet).unwrap(), 0);
        assert!(finish(data).unwrap());
        assert!(!finish(data).unwrap(), "once");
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

        let at = run(&pc, &nas, &Quiet).unwrap();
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
            assert_eq!(ops, [is("send", "failed"), is("file_sent", "pending")]);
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
        assert!(run(&new, &nas, &Quiet).unwrap() > at);
    }

    #[test]
    fn a_later_backup_adds_only_what_is_new_and_each_can_be_gone_back_to() {
        let dir = Dir::new();
        let (pc, nas) = (dir.join("pc"), dir.join("nas"));
        let db = mailbox(&pc);
        arrive(&db, &pc, 1);
        let first = run(&pc, &nas, &Quiet).unwrap();
        let root = folder_in(&nas);
        let before = blobs_in(&root).unwrap();
        arrive(&db, &pc, 2);
        let second = run(&pc, &nas, &Quiet).unwrap();
        assert!(second > first);
        let after = blobs_in(&root).unwrap();
        // One attachment; the database is a block or two here.
        let files = |names: &HashSet<String>| names.iter().filter(|n| !n.ends_with(".z")).count();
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
        let first = run(&pc, &nas, &Quiet).unwrap();
        let root = folder_in(&nas);
        arrive(&db, &pc, 6);
        let e = run(&pc, &nas, &Until(1, AtomicU64::new(0))).unwrap_err();
        assert_eq!(e.code(), "backup_stopped");
        assert_eq!(snapshots_in(&root).unwrap(), [first]);
        assert!(!pc.join(WORK).exists());
        stage(&root, first, &dir.join("new"), &Quiet).unwrap();
        run(&pc, &nas, &Quiet).unwrap();

        // A restore that is stopped leaves nothing behind either.
        let at = snapshots_in(&root).unwrap()[0];
        let e = stage(&root, at, &pc, &Until(1, AtomicU64::new(0))).unwrap_err();
        assert_eq!(e.code(), "backup_stopped");
        assert!(!pc.join(RESTORING).exists() && !finish(&pc).unwrap());
    }

    #[test]
    fn a_change_over_cut_short_anywhere_is_finished_at_the_next_start() {
        let dir = Dir::new();
        let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
        let db = mailbox(&pc);
        arrive(&db, &pc, 1);
        let at = run(&pc, &nas, &Quiet).unwrap();
        // On a computer with nothing on it: the database and the attachments
        // are in place, and the power goes.
        stage(&folder_in(&nas), at, &new, &Quiet).unwrap();
        for name in ["skim.db", "attachments"] {
            std::fs::rename(new.join(RESTORING).join(name), new.join(name)).unwrap();
        }
        assert!(finish(&new).unwrap());
        assert!(new.join("attachments").join("1").exists());
        assert!(new.join("skim.db").exists() && new.join("sent").exists());
    }

    #[test]
    fn a_damaged_or_foreign_backup_is_refused_and_says_so() {
        let dir = Dir::new();
        let (pc, nas, new) = (dir.join("pc"), dir.join("nas"), dir.join("new"));
        let db = mailbox(&pc);
        arrive(&db, &pc, 1);
        let at = run(&pc, &nas, &Quiet).unwrap();
        let root = folder_in(&nas);
        let code = || stage(&root, at, &new, &Quiet).unwrap_err().code();

        // An attachment that is gone costs that attachment.
        let manifest = read_manifest(&root, at).unwrap();
        std::fs::remove_file(blob(&root, &manifest.files[0].hash)).unwrap();
        assert_eq!(stage(&root, at, &new, &Quiet).unwrap(), 1);

        // A piece of the mailbox costs the backup.
        let piece = blob(&root, &format!("{}.z", manifest.db[0]));
        let good = std::fs::read(&piece).unwrap();
        put_block_raw(&piece, b"something else");
        assert_eq!(code(), "backup_damaged");
        std::fs::write(&piece, b"rubbish").unwrap();
        assert_eq!(code(), "backup_damaged");
        std::fs::remove_file(&piece).unwrap();
        assert_eq!(code(), "backup_damaged");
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
}

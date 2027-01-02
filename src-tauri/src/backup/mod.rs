//! Automatic backup of the whole mailbox to a folder the user picks, and the
//! way back, on this computer or a new one (fork addition — see
//! pcg/備份設計.md).
//!
//! A POP3 server keeps mail for two weeks; what is older is on this disk and
//! nowhere else. The folder is any the user can write to: a network drive, a
//! second disk, a stick; or one on a NAS, over WebDAV ([`place`]).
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

#[cfg(test)]
mod dav_tests;
mod place;
mod restore;
#[cfg(test)]
mod tests;

pub use place::{address, is_dav, Dav, Place};
pub use restore::{
    call_off, find, finish, forget, letters_waiting, ready, stage, sweep, Finish, Found, Staged,
};

use crate::error::{Result, SkimError};
use chrono::{Datelike, TimeZone};
use flate2::read::{DeflateDecoder, GzDecoder};
use flate2::write::{DeflateEncoder, GzEncoder};
use flate2::Compression;
use place::Source;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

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
/// What the folder of one computer's backups is called, before its name.
const FOLDER: &str = "ShibaMail_";
/// The longest list of pieces that is read: a million files.
const MAX_MANIFEST: u64 = 256 * 1024 * 1024;
/// Every piece is read back once in this many days, a share of them a day: a
/// disk forgets, and a piece that went bad would be in every later backup.
const ROUNDS: u32 = 30;

/// The directories of files the database speaks of.
const FILES: [&str; 2] = ["attachments", "sent"];

/// Settings that are about the backup itself.
pub const DIR_KEY: &str = "backup_dir";
/// Who signs in, where that is a NAS. The password is in Credential Manager.
pub const USER_KEY: &str = "backup_user";
/// The name of that password there.
pub const PASSWORD: &str = "backup-nas";
pub const SINCE_KEY: &str = "backup_since";
pub const LAST_KEY: &str = "backup_last";
pub const ERROR_KEY: &str = "backup_error";
pub const TRIED_KEY: &str = "backup_tried";
/// When the user stopped one, or went back to an earlier one: the next is not
/// begun by itself for a while.
pub const STOPPED_KEY: &str = "backup_stopped";
/// How many files the last one could not read.
pub const MISSING_KEY: &str = "backup_missing";
pub const KEYS: [&str; 8] = [
    DIR_KEY,
    USER_KEY,
    SINCE_KEY,
    LAST_KEY,
    ERROR_KEY,
    TRIED_KEY,
    STOPPED_KEY,
    MISSING_KEY,
];
/// What a restore did, as JSON, until the user has been told.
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
    /// The backups there were after the last one. Should one be missing, the
    /// folder is not all here (yet): a sync client may be at it.
    #[serde(default)]
    times: Vec<i64>,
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
    /// `None` for numbers no mailbox has.
    fn size(&self) -> Option<u64> {
        self.files
            .iter()
            .try_fold(self.db_size, |sum, f| sum.checked_add(f.size))
    }
}

/// What a backup came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Done {
    pub at: i64,
    /// Files that could not be read, and were in no earlier backup either.
    pub missing: usize,
}

/// What went wrong with the backup folder, as the code the screen has words
/// for.
fn outside(e: std::io::Error) -> SkimError {
    use std::io::ErrorKind as K;
    if let Some(answer) = place::refusal(&e) {
        return SkimError::other(answer.code, e.to_string());
    }
    let code = match e.kind() {
        _ if crate::mail::sent::is_full(&e) => "backup_full",
        K::PermissionDenied | K::ReadOnlyFilesystem => "backup_denied",
        // A password that has expired, guests turned away, no right to write.
        _ if matches!(
            e.raw_os_error(),
            Some(65 | 86 | 1219 | 1272 | 1326 | 1327 | 1330 | 1331 | 1907 | 1909)
        ) =>
        {
            "backup_denied"
        }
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
            Some(
                21 | 51
                    | 53
                    | 54
                    | 55
                    | 59
                    | 64
                    | 67
                    | 121
                    | 433
                    | 1006
                    | 1117
                    | 1167
                    | 1201
                    | 1203
                    | 1222
                    | 1231
                    | 1236
            )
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
pub fn folder_name() -> String {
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
        "{FOLDER}{}_{}",
        safe(of("COMPUTERNAME")),
        safe(of("USERNAME"))
    )
}

/// The folder this computer backs up to, under the one the user picked.
pub fn folder_in(picked: &Place) -> Place {
    picked.below(&folder_name())
}

fn blob(name: &str) -> String {
    format!("{BLOBS}/{}/{name}", name.get(..2).unwrap_or("00"))
}

/// The names of the pieces that are there, and how long each is, as far as
/// that is known.
fn blobs_in(root: &Place) -> std::io::Result<HashMap<String, Option<u64>>> {
    let mut names = HashMap::new();
    let top = match root.list(BLOBS) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(names),
        top => top?,
    };
    // Not what a server keeps there for itself.
    let ours = |name: &str| name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit());
    for dir in top.iter().filter(|item| item.dir && ours(&item.name)) {
        let inside = root.list(&format!("{BLOBS}/{}", dir.name))?;
        names.extend(inside.into_iter().map(|item| (item.name, item.size)));
    }
    Ok(names)
}

/// Whether an error is that of a file another program has open just now: a
/// virus scanner, or what keeps the folder in step with a server.
fn is_held(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

/// Try again for a while what fails because of that.
fn patiently<T>(tries: u32, mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..tries {
        match f() {
            Err(e) if is_held(&e) => {}
            done => return done,
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    f()
}

/// Whether the destination would not have this one file: a virus scanner
/// there found something in it, or took it away at once.
fn is_refused(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(2 | 5 | 225 | 226)) || place::refusal(e).is_some_and(|r| r.one)
}

/// Write one piece, whole or not at all: see [`Place::put`].
fn put(
    root: &Place,
    name: &str,
    from: Source,
    check: impl FnOnce(Box<dyn Read>) -> std::io::Result<bool>,
) -> std::io::Result<()> {
    let part = format!("{BLOBS}/{}.part", uuid::Uuid::new_v4().simple());
    root.put(&blob(name), &part, from, check)
}

fn inflate(from: impl Read) -> std::io::Result<Vec<u8>> {
    let mut block = Vec::with_capacity(BLOCK);
    DeflateDecoder::new(from)
        .take(BLOCK as u64 + 1)
        .read_to_end(&mut block)?;
    Ok(block)
}

fn put_block(root: &Place, name: &str, block: &[u8]) -> std::io::Result<()> {
    let mut out = DeflateEncoder::new(Vec::new(), Compression::fast());
    out.write_all(block)?;
    put(root, name, Source::Bytes(&out.finish()?), |file| {
        Ok(inflate(std::io::BufReader::new(file))? == block)
    })
}

/// The backups in a folder, newest first.
fn snapshots_in(root: &Place) -> std::io::Result<Vec<i64>> {
    let all = match root.list(SNAPSHOTS) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        all => all?,
    };
    let mut times: Vec<i64> = all
        .iter()
        .filter_map(|item| item.name.strip_suffix(ENDING)?.parse().ok())
        .collect();
    times.sort_unstable_by(|a, b| b.cmp(a));
    Ok(times)
}

fn snapshot(at: i64) -> String {
    format!("{SNAPSHOTS}/{at}{ENDING}")
}

fn read_manifest(root: &Place, at: i64) -> Result<Manifest> {
    let file = root.open(&snapshot(at)).map_err(outside)?;
    let text = std::io::BufReader::new(GzDecoder::new(file).take(MAX_MANIFEST));
    let manifest: Manifest = serde_json::from_reader(text).map_err(|e| {
        // The drive went away, or what is on it is not what was written.
        match e.io_error_kind() {
            Some(std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData)
            | Some(std::io::ErrorKind::UnexpectedEof)
            | None => damaged(e),
            Some(_) => outside(e.into()),
        }
    })?;
    if manifest.format != FORMAT {
        return Err(SkimError::other(
            "backup_newer",
            "made by a newer version of the app",
        ));
    }
    // They become names of files.
    let is_hash = |h: &String| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    if !manifest.db.iter().all(is_hash) || !manifest.files.iter().all(|f| is_hash(&f.hash)) {
        return Err(damaged("a piece in it has an unusual name"));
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

/// Later than this is no time a backup was made at, but a clock that was
/// wrong.
fn latest_time() -> i64 {
    now() + 24 * 3600
}

/// Remove the backups that are not to be kept, and the pieces none of the
/// others is made of. Nothing is removed before all that is kept has been
/// read, nor while some of `expected` are not there. The one just `made`
/// stays, whatever the clock says of it.
fn tidy(root: &Place, made: Option<i64>, expected: &[i64]) -> Result<()> {
    // It says what should be there.
    marker_is_known(root)?;
    let times = snapshots_in(root).map_err(outside)?;
    // A listing that came back empty is a line that broke, not a folder
    // without backups.
    let all_here = expected.iter().chain(&made).all(|at| times.contains(at));
    if !all_here || times.is_empty() {
        return Err(SkimError::other(
            "backup_incomplete",
            "some of the backups are not in the folder (yet)",
        ));
    }
    let (times, ahead): (Vec<i64>, Vec<i64>) =
        times.into_iter().partition(|at| *at <= latest_time());
    let (mut readable, mut unread, mut gone) = (Vec::new(), Vec::new(), Vec::new());
    let mut used = HashMap::new();
    for at in times.iter().chain(&ahead) {
        match read_manifest(root, *at) {
            Ok(m) => {
                let db = m.db.into_iter().map(|h| format!("{h}.z"));
                let pieces: Vec<String> = db.chain(m.files.into_iter().map(|f| f.hash)).collect();
                used.insert(*at, pieces);
                readable.push(*at);
            }
            // It can never be gone back to, and is not to stand in the place
            // of one that can.
            Err(e) if e.code() == "backup_damaged" && is_damaged(root, *at) => gone.push(*at),
            // A disk that fails at this one file says what it says of a drive
            // that is gone.
            Err(e) if root.has(MARKER).is_err() => return Err(e),
            Err(_) => unread.push(*at),
        }
    }
    if made.is_some_and(|at| !readable.contains(&at)) {
        return Err(damaged("the one just made cannot be read"));
    }
    let in_time = |all: &[i64]| -> Vec<i64> {
        all.iter()
            .copied()
            .filter(|at| times.contains(at))
            .collect()
    };
    let mut keep = to_keep(&in_time(&readable));
    // Made while the clock was ahead: only for as long as there is little else.
    if keep.len() < 7 {
        keep.extend(&ahead);
    }
    // One that cannot be read now is kept for as long as it would be.
    let all: Vec<i64> = readable.iter().chain(&unread).copied().collect();
    keep.extend(to_keep(&in_time(&all)));
    keep.extend(made);
    gone.extend(all.iter().filter(|at| !keep.contains(at)));
    // First what is to be there from now on: cut short after this, the next
    // one does not wait for those that were removed.
    let accounts = read_marker(root).map(|m| m.accounts).unwrap_or_default();
    let left: Vec<i64> = all
        .iter()
        .filter(|at| !gone.contains(at))
        .copied()
        .collect();
    let noted = write_marker(root, accounts.clone(), left.clone());
    // (On a full disk it has to wait until there is room.)
    if made.is_some() {
        noted
            .as_ref()
            .map_err(|e| SkimError::other(e.code(), e.to_string()))?;
    }
    let mut stuck = None;
    for at in gone {
        used.remove(&at);
        if let Err(e) = patiently(10, || root.remove(&snapshot(at))) {
            stuck = Some(outside(e));
        }
    }
    if noted.is_err() {
        write_marker(root, accounts, left)?;
    }
    // What a list that is still there is made of stays with it.
    if let Some(e) = stuck {
        return Err(e);
    }
    // And what it is made of is not known.
    if unread.iter().any(|at| keep.contains(at)) {
        return Err(SkimError::other("backup_io", "a list cannot be read"));
    }
    let used: HashSet<String> = used.into_values().flat_map(|v: Vec<String>| v).collect();
    for name in blobs_in(root).map_err(outside)?.into_keys() {
        if !used.contains(&name) {
            let _ = root.remove(&blob(&name));
        }
    }
    sweep_parts(root);
    Ok(())
}

/// That what the marker says is known. One that is broken says nothing, and is
/// written anew; but one that did not come, or something in its place, does not
/// mean that nothing is missing.
fn marker_is_known(root: &Place) -> Result<()> {
    let mut text = Vec::new();
    match root.open(MARKER) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        file => file.and_then(|mut file| file.read_to_end(&mut text)),
    }
    .map_err(outside)?;
    if serde_json::from_slice::<Marker>(&text).is_ok() {
        return Ok(());
    }
    let all = root.list("").map_err(outside)?;
    let size = all
        .iter()
        .find(|item| item.name == MARKER)
        .and_then(|m| m.size);
    if matches!(root, Place::Folder(_)) || size == Some(text.len() as u64) {
        return Ok(());
    }
    Err(SkimError::other("backup_io", "the marker cannot be read"))
}

/// Whether a list that did not read is what lies there, and not what
/// something on the way said in its place: as long as it is said to be, and
/// the same again.
fn is_damaged(root: &Place, at: i64) -> bool {
    let read_wrong = || read_manifest(root, at).is_err_and(|e| e.code() == "backup_damaged");
    // A disk gives what lies there, or an error. (What its listing says of a
    // length may be from before.)
    if matches!(root, Place::Folder(_)) {
        return read_wrong();
    }
    let name = format!("{at}{ENDING}");
    let size = root
        .list(SNAPSHOTS)
        .ok()
        .and_then(|all| all.into_iter().find(|item| item.name == name)?.size);
    let read = || hash_of(root.open(&snapshot(at))?);
    size.is_some() && read().ok().is_some_and(|(_, long)| Some(long) == size) && read_wrong()
}

/// Whether a piece is what its name says. An error when that cannot be told:
/// what came is not as long as what is there, or not the same twice.
fn is_good(root: &Place, name: &str, size: u64) -> std::io::Result<bool> {
    let hash = name.strip_suffix(".z").unwrap_or(name);
    let read = || -> std::io::Result<(bool, String, u64)> {
        let mut file = root.open(&blob(name))?;
        if !name.ends_with(".z") {
            let (is, long) = hash_of(file)?;
            return Ok((is == hash, is, long));
        }
        let mut packed = Vec::new();
        file.by_ref()
            .take(4 * BLOCK as u64)
            .read_to_end(&mut packed)?;
        let good = inflate(&packed[..]).is_ok_and(|block| hex(&Sha256::digest(block)) == hash);
        Ok((good, hex(&Sha256::digest(&packed)), packed.len() as u64))
    };
    let (good, what, long) = read()?;
    if good {
        return Ok(true);
    }
    let (again, same, _) = read()?;
    let cut = matches!(root, Place::Dav(_)) && long != size;
    if again || same != what || cut {
        return Err(std::io::Error::other("it does not read the same way"));
    }
    Ok(false)
}

/// Remove what a backup that was cut short left half-written.
fn sweep_parts(root: &Place) {
    for item in root.list(BLOBS).into_iter().flatten() {
        if item.name.ends_with(".part") {
            let _ = root.remove(&format!("{BLOBS}/{}", item.name));
        }
    }
}

/// Read back today's share of the pieces, and take those that are not what
/// their name says out of `there`, and away: they are written again if the
/// mailbox still has them.
fn look_over(root: &Place, there: &mut HashMap<String, u64>, watch: &dyn Watch) -> Result<()> {
    let day = (now() / 86_400).rem_euclid(i64::from(ROUNDS)) as u32;
    look_over_on(root, there, watch, day)
}

fn look_over_on(
    root: &Place,
    there: &mut HashMap<String, u64>,
    watch: &dyn Watch,
    day: u32,
) -> Result<()> {
    let (mut bad, mut unread) = (Vec::new(), Vec::new());
    for (name, size) in there.iter() {
        let hash = name.strip_suffix(".z").unwrap_or(name);
        let todays =
            u32::from_str_radix(hash.get(..4).unwrap_or(""), 16).is_ok_and(|n| n % ROUNDS == day);
        // One of no length is what a power cut leaves of a file.
        if !todays && !(*size == 0 && name.ends_with(".z")) {
            continue;
        }
        if watch.stopped() {
            return Err(stopped());
        }
        let good = is_good(root, name, *size);
        match good {
            Ok(true) => {}
            Ok(false) => bad.push(name.clone()),
            // Not to be read now: held by a scanner, or kept on a server that
            // cannot be reached. It may be as good as ever, and an older
            // backup may need it: it stays, and is written again if this one
            // does. But not because the drive is gone.
            Err(_) if root.has(MARKER).is_ok() => unread.push(name.clone()),
            Err(e) => return Err(outside(e)),
        }
    }
    if !bad.is_empty() {
        crate::append_log(
            "skim-backup.log",
            &format!("{} pieces had gone bad, written again", bad.len()),
        );
    }
    if !unread.is_empty() {
        crate::append_log(
            "skim-backup.log",
            &format!("{} pieces could not be read back", unread.len()),
        );
    }
    for name in bad {
        let _ = root.remove(&blob(&name));
        there.remove(&name);
    }
    for name in unread {
        there.remove(&name);
    }
    Ok(())
}

/// Whether what was read is no compressed piece at all.
fn is_rubbish(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{InvalidData, InvalidInput, UnexpectedEof};
    matches!(e.kind(), InvalidInput | InvalidData | UnexpectedEof)
}

/// A copy of the database as it is this moment, without its search index. The
/// app goes on reading and writing meanwhile.
fn copy_database(data_dir: &Path, work: &Path, watch: &dyn Watch) -> Result<PathBuf> {
    let go_on = || {
        if watch.stopped() {
            Err(stopped())
        } else {
            Ok(())
        }
    };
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
    rusqlite::backup::Backup::new(&from, &mut to)?
        .run_to_completion(i32::MAX, std::time::Duration::from_millis(50), None)
        .map_err(mailbox)?;
    go_on()?;
    // What is deleted is written over with zeros, which are the same every day.
    to.execute_batch("PRAGMA journal_mode = OFF; PRAGMA secure_delete = ON;")
        .map_err(mailbox)?;
    if to
        .execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('delete-all');")
        .is_err()
    {
        // Damage to the index alone is none to the mail.
        leave_out_index(&to).map_err(mailbox)?;
    }
    go_on()?;
    // A damaged mailbox must not push out the good ones.
    let check: String = to
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .map_err(mailbox)?;
    if check != "ok" {
        return Err(SkimError::other(
            "backup_mailbox",
            format!("the mailbox itself is damaged: {check}"),
        ));
    }
    drop(to);
    go_on()?;
    blank_free_pages(&path).map_err(inside)?;
    Ok(path)
}

/// What the database says of itself when it is the one that is damaged, not
/// the folder the backup goes to.
fn mailbox(e: rusqlite::Error) -> SkimError {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    match e.sqlite_error_code() {
        Some(DatabaseCorrupt | NotADatabase) => SkimError::other("backup_mailbox", e.to_string()),
        _ => e.into(),
    }
}

/// Take a search index that cannot even be emptied out of the working copy,
/// without looking into it, and put an empty one in its place.
fn leave_out_index(conn: &Connection) -> rusqlite::Result<()> {
    let sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE name = 'messages_fts'",
        [],
        |r| r.get(0),
    )?;
    conn.execute_batch(&format!(
        "PRAGMA writable_schema = ON;
         DELETE FROM sqlite_master
           WHERE name = 'messages_fts' OR name LIKE 'messages_fts\\_%' ESCAPE '\\';
         PRAGMA writable_schema = RESET;
         VACUUM;
         {sql};"
    ))
}

/// Write zeros over the pages that are in use no more. Mail the user deleted
/// is in them until new mail needs the room, and has no business in a backup.
/// (They are a list: a page that names others, and the next such page. Those
/// named hold nothing SQLite goes by.)
fn blank_free_pages(path: &Path) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let mut head = [0u8; 40];
    file.read_exact(&mut head)?;
    let page = match u16::from_be_bytes([head[16], head[17]]) {
        1 => 65_536,
        size => usize::from(size),
    };
    let pages = file.metadata()?.len() / page.max(1) as u64;
    let number = |at: &[u8]| u32::from_be_bytes([at[0], at[1], at[2], at[3]]);
    let mut trunk = number(&head[32..]);
    let (zeros, mut buf) = (vec![0u8; page], vec![0u8; page]);
    let place = |n: u32| SeekFrom::Start(u64::from(n - 1) * page as u64);
    let mut left = pages;
    while trunk != 0 && u64::from(trunk) <= pages && left > 0 {
        left -= 1;
        file.seek(place(trunk))?;
        file.read_exact(&mut buf)?;
        let count = (number(&buf[4..]) as usize).min(page / 4 - 2);
        for leaf in buf[8..8 + count * 4].as_chunks::<4>().0 {
            let leaf = u32::from_be_bytes(*leaf);
            if leaf > 1 && u64::from(leaf) <= pages {
                file.seek(place(leaf))?;
                file.write_all(&zeros)?;
            }
        }
        // The page with the list is such a page too, but for the list.
        file.seek(place(trunk))?;
        file.write_all(&buf[..8 + count * 4])?;
        file.write_all(&zeros[8 + count * 4..])?;
        trunk = number(&buf);
    }
    Ok(())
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

/// Every file under `dir`, by its path under the data directory. A directory
/// that is there and cannot be read ends the backup: one without the
/// attachments must not pass for a good one.
fn files_under(
    data_dir: &Path,
    dir: &str,
    out: &mut Vec<(String, u64, i64)>,
    unread: &mut Vec<String>,
) -> std::io::Result<()> {
    let gone = |e: &std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
    let entries = match patiently(10, || std::fs::read_dir(data_dir.join(dir))) {
        Err(e) if gone(&e) => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // Not a file but a note on one (a mark of where it came from), which
        // some systems list beside it.
        if name.contains(':') {
            continue;
        }
        let meta = match entry.metadata() {
            Err(e) if gone(&e) => continue,
            meta => meta?,
        };
        let path = format!("{dir}/{name}");
        if meta.is_dir() {
            // One message's folder is not worth all the others.
            if files_under(data_dir, &path, out, unread).is_err() {
                unread.push(format!("{path}/"));
            }
        } else if meta.is_file() {
            out.push((path, meta.len(), modified(&meta)));
        }
    }
    Ok(())
}

/// Write a small file, all of it or none.
fn write_whole(root: &Place, name: &str, bytes: &[u8]) -> Result<()> {
    let part = format!("{name}.part");
    root.put(name, &part, Source::Bytes(bytes), |mut file| {
        let mut back = Vec::new();
        file.read_to_end(&mut back)?;
        Ok(back == bytes)
    })
    .map_err(outside)
}

fn read_marker(root: &Place) -> Option<Marker> {
    let file = root.open(MARKER).ok()?;
    serde_json::from_reader(std::io::BufReader::new(file)).ok()
}

fn write_marker(root: &Place, accounts: Vec<String>, times: Vec<i64>) -> Result<()> {
    let marker = Marker {
        times,
        format: FORMAT,
        computer: std::env::var("COMPUTERNAME").unwrap_or_default(),
        user: std::env::var("USERNAME").unwrap_or_default(),
        accounts,
    };
    let text = serde_json::to_vec_pretty(&marker).unwrap_or_default();
    write_whole(root, MARKER, &text)
}

/// The backups that should be in the folder. One that never turns up is waited
/// for two months.
fn expected_in(root: &Place) -> Vec<i64> {
    read_marker(root)
        .map(|m| m.times)
        .unwrap_or_default()
        .into_iter()
        .filter(|t| *t > now() - WAITED_FOR && *t <= latest_time())
        .collect()
}

const WAITED_FOR: i64 = 60 * 86_400;

/// Make this computer's own folder in the one the user picked. This is the
/// only time it is made: a drive letter may stand for another disk tomorrow,
/// and somebody else's stick must not be given the mailbox.
pub fn begin(picked: &Place) -> Result<()> {
    picked.reach().map_err(outside)?;
    let root = folder_in(picked);
    root.make_dir(SNAPSHOTS).map_err(outside)?;
    root.make_dir(BLOBS).map_err(outside)?;
    if let Err(e) = root.has(MARKER) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(outside(e));
        }
        // It may be new, or one that a sync client has yet to fill again: for
        // two weeks nothing is removed from it, as if one were missing.
        write_marker(&root, Vec::new(), vec![now() - WAITED_FOR + 14 * 86_400])?;
    }
    Ok(())
}

/// Back up the mailbox in `data_dir` into the folder the user picked, where
/// [`begin`] has been.
pub fn run(data_dir: &Path, picked: &Place, watch: &dyn Watch) -> Result<Done> {
    let root = folder_in(picked);
    let marked = match root.has(MARKER) {
        // A server may lose it where a disk would not, and it cannot be that of
        // another computer: it has an address, and not a letter.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && matches!(root, Place::Dav(_))
                && root.has(SNAPSHOTS).is_ok() =>
        {
            begin(picked)?;
            root.has(MARKER)
        }
        marked => marked,
    };
    if let Err(e) = marked {
        // The place is there, and the folder is not.
        return Err(
            if e.kind() == std::io::ErrorKind::NotFound && picked.reach().is_ok() {
                SkimError::other("backup_other", "this computer's backups are not there")
            } else {
                outside(e)
            },
        );
    }
    let result = fill(data_dir, &root, watch);
    if result.as_ref().is_err_and(|e| e.code() == "backup_full") {
        // What today's would have been is of no use, and there may be older
        // ones to go.
        let expected = expected_in(&root);
        if tidy(&root, None, &expected).is_err() {
            sweep_parts(&root);
        }
    }
    result
}

/// That `more` bytes can be written, and the disk is not the fuller for it
/// than anyone working on it can do with.
fn room_for(root: &Place, more: u64) -> Result<()> {
    match root.room() {
        Some(free) if free < more.saturating_add(SPARE) => {
            Err(SkimError::other("backup_full", "the disk is nearly full"))
        }
        _ => Ok(()),
    }
}

fn fill(data_dir: &Path, root: &Place, watch: &dyn Watch) -> Result<Done> {
    room_for(root, 0)?;
    root.make_dir(SNAPSHOTS).map_err(outside)?;
    root.make_dir(BLOBS).map_err(outside)?;
    let work = Scratch(data_dir.join(WORK));
    let _ = std::fs::remove_dir_all(&work.0);
    std::fs::create_dir_all(&work.0).map_err(inside)?;
    let copy = copy_database(data_dir, &work.0, watch)?;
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
    let (mut files, mut unread) = (Vec::new(), Vec::new());
    for dir in FILES {
        files_under(data_dir, dir, &mut files, &mut unread).map_err(inside)?;
    }

    let db_size = std::fs::metadata(&copy).map_err(inside)?.len();
    let total = db_size + files.iter().map(|f| f.1).sum::<u64>();
    let mut done = 0u64;
    watch.at(0, total);
    // One whose length is not known is written again, and not relied on.
    let mut there: HashMap<String, u64> = blobs_in(root)
        .map_err(outside)?
        .into_iter()
        .filter_map(|(name, size)| Some((name, size?)))
        .collect();
    look_over(root, &mut there, watch)?;
    // A file that has not changed since is not read again.
    let times = snapshots_in(root).map_err(outside)?;
    let known: HashMap<String, FilePart> = times
        .iter()
        .find_map(|at| read_manifest(root, *at).ok())
        .map(|m| m.files.into_iter().map(|f| (f.path.clone(), f)).collect())
        .unwrap_or_default();

    // Not to begin what the disk has no room for: it would be full, and then
    // empty again, every day. (Of the database, packed, about a third. Less
    // what one that was cut short has put there.)
    let new: u64 = files
        .iter()
        .filter(|(path, size, _)| known.get(path).is_none_or(|k| k.size != *size))
        .map(|f| f.1)
        .sum();
    let listed: HashSet<&str> = known.values().map(|k| &*k.hash).collect();
    let mut begun: HashMap<&str, u64> = there
        .iter()
        .filter(|(name, _)| !listed.contains(name.as_str()) && !name.ends_with(".z"))
        .map(|(name, size)| (name.as_str(), *size))
        .collect();
    // Those of older backups are no beginning of this one.
    for at in times.iter().skip(1) {
        if new == 0 || begun.is_empty() {
            break;
        }
        for part in read_manifest(root, *at)
            .map(|m| m.files)
            .unwrap_or_default()
        {
            begun.remove(part.hash.as_str());
        }
    }
    let begun: u64 = begun.values().sum();
    let packed: u64 = there
        .iter()
        .filter(|(name, _)| name.ends_with(".z"))
        .map(|(_, size)| size)
        .sum();
    let database = if times.is_empty() {
        (db_size / 3).saturating_sub(packed)
    } else {
        0
    };
    room_for(root, new.saturating_sub(begun) + database)?;

    // The files first: the number of a message that is deleted for good goes
    // to another one, whose file would be taken for its.
    let mut missing = 0;
    let mut parts = Vec::with_capacity(files.len());
    // Of a folder that cannot be read, what the last backup had of it.
    for dir in &unread {
        let before = known
            .values()
            .filter(|k| k.path.starts_with(dir) && there.get(&k.hash) == Some(&k.size))
            .filter(|k| !files.iter().any(|f| f.0 == k.path));
        let had = parts.len();
        parts.extend(before.map(|k| FilePart {
            path: k.path.clone(),
            size: k.size,
            modified: k.modified,
            hash: k.hash.clone(),
        }));
        missing += usize::from(parts.len() == had);
    }
    for (path, size, modified) in files {
        if watch.stopped() {
            return Err(stopped());
        }
        done += size;
        let before = known
            .get(&path)
            .filter(|k| there.get(&k.hash) == Some(&k.size));
        let part = match before {
            Some(k) if k.size == size && k.modified == modified => Some((k.hash.clone(), size)),
            _ => match put_file(&data_dir.join(&path), root, &mut there)? {
                Put::There(hash, size) => Some((hash, size)),
                Put::Gone => continue,
                Put::Not => None,
            },
        };
        match (part, before) {
            (Some((hash, size)), _) => parts.push(FilePart {
                path,
                size,
                modified,
                hash,
            }),
            // Not to be read today. What it was last time is better than
            // nothing, and is not to be thrown away for it.
            (None, Some(k)) => parts.push(FilePart {
                path,
                size: k.size,
                modified: k.modified,
                hash: k.hash.clone(),
            }),
            (None, None) => missing += 1,
        }
        watch.at(done, total);
    }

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
        if let Entry::Vacant(place) = there.entry(name) {
            // Others write to the disk as well.
            if blocks.len() % 64 == 0 {
                room_for(root, 0)?;
            }
            put_block(root, place.key(), &block).map_err(outside)?;
            place.insert(1);
        }
        blocks.push(hash);
        done += block.len() as u64;
        watch.at(done, total);
    }
    drop(from);

    // Whose it is, and then the list that makes it a backup.
    let mut at = now();
    while times.contains(&at) {
        at += 1;
    }
    let expected = expected_in(root);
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
    write_whole(root, &snapshot(at), &packed.finish()?)?;
    // Read back like every piece, before any earlier one goes.
    let back = read_manifest(root, at)?;
    if back.db != manifest.db || back.files.len() != manifest.files.len() {
        return Err(SkimError::other("backup_io", "the list reads back wrong"));
    }
    if missing > 0 {
        crate::append_log(
            "skim-backup.log",
            &format!("backed up without {missing} files that cannot be read"),
        );
    }
    let left = match tidy(root, Some(at), &expected) {
        Ok(()) => snapshots_in(root).map_err(outside)?,
        Err(e) => {
            crate::append_log(
                "skim-backup.log",
                &format!("cannot remove old backups: {e}"),
            );
            // As it has left them: it may have removed some already.
            let mut times = expected_in(root);
            if !times.contains(&at) {
                times.push(at);
            }
            times
        }
    };
    write_marker(root, accounts, left)?;
    Ok(Done { at, missing })
}

enum Put {
    /// Its hash, and how long it was when it was read: it may have been
    /// written still when it was listed.
    There(String, u64),
    /// Deleted meanwhile.
    Gone,
    /// It cannot be read, or the destination will not have it.
    Not,
}

/// Put an attachment among the pieces, unless it is there. One that will not
/// go is no reason for the rest not to.
fn put_file(path: &Path, root: &Place, there: &mut HashMap<String, u64>) -> Result<Put> {
    let read = patiently(10, || std::fs::File::open(path)).and_then(hash_of);
    let (hash, size) = match read {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Put::Gone),
        Err(_) => return Ok(Put::Not),
    };
    if there.get(&hash) != Some(&size) {
        room_for(root, size)?;
        let Ok(mut from) = std::fs::File::open(path) else {
            return Ok(Put::Not);
        };
        let written = put(root, &hash, Source::File(&mut from), |file| {
            Ok(hash_of(file)?.0 == hash)
        });
        match written {
            Ok(()) => {
                there.insert(hash.clone(), size);
            }
            Err(e) if is_refused(&e) && root.has(MARKER).is_ok() => {
                crate::append_log("skim-backup.log", &format!("a file was refused: {e}"));
                return Ok(Put::Not);
            }
            Err(e) => return Err(outside(e)),
        }
    }
    Ok(Put::There(hash, size))
}

/// Whether two folders are on one disk, in two partitions or the same: if it
/// breaks, both are gone. `None` when that cannot be told.
#[cfg(windows)]
pub fn same_disk(a: &Path, b: &Path) -> Option<bool> {
    use std::path::Component;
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

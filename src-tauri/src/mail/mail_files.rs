//! EML and MBOX import.
//!
//! Fork addition. Brings in mail kept as plain RFC 822 files by other clients:
//!
//! - `.eml` — one message per file. Windows Live Mail keeps its whole store
//!   this way, a folder per mail folder.
//! - mbox — many messages in one file, each starting with a `From ` line.
//!   Thunderbird keeps one per mail folder (a file with no extension, beside
//!   an `.msf` index, subfolders in a `<name>.sbd` directory); exports usually
//!   end in `.mbox`.
//!
//! The source is either one file or a folder, walked for both kinds. Folder
//! structure becomes the archive's folders, and every message goes through
//! [`local_store::store_raw`] — the same path POP3 uses. Running, progress,
//! cancelling and resuming are shared with the PST import
//! ([`pst_import::launch`]), which hands non-PST sources to [`run_with`].
//!
//! Files are only read, never changed.

use crate::db::Db;
use crate::error::{Result, SkimError};
use crate::mail::local_store;
use crate::mail::pst_import::{ensure_folder, note, role_for, Phase, Progress};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Largest message imported; bigger ones are counted as failed. Same bound
/// as a POP3 download.
const MAX_MESSAGE_BYTES: usize = 150 * 1024 * 1024;
/// Files looked at when walking a folder, and how deep it goes. A mail store
/// is nowhere near either; picking the whole drive by mistake stops here.
const MAX_FILES: usize = 500_000;
const MAX_DEPTH: usize = 32;
/// Lines are read in pieces of at most this, so a file with no line breaks
/// cannot make one read take all memory.
const MAX_CHUNK: u64 = 64 * 1024;
/// Write failures in a row that mean the disk, not the message.
const MAX_IO_FAILURES: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Eml,
    Mbox,
}

/// One file to import and the archive folder it goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    folder: Vec<String>,
    path: PathBuf,
    /// Path relative to the source, `/`-separated: the resume key.
    rel: String,
    kind: Kind,
}

/// A PST starts with this; anything else is for this module. Outlook keeps the
/// one it has open to itself: that one goes by its name, and then says why it
/// cannot be read.
pub fn is_pst(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    if !path.is_file() {
        return false;
    }
    match std::fs::File::open(path) {
        Ok(mut f) => f.read_exact(&mut magic).is_ok() && &magic == b"!BDN",
        Err(_) => path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("pst")),
    }
}

/// What may stand before the first letter: a byte order mark, empty lines, and
/// the zeros a crash leaves.
fn without_lead(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let blank = |b: &u8| matches!(b, 0 | b'\r' | b'\n' | b' ' | b'\t');
    &bytes[bytes.iter().take_while(|b| blank(b)).count()..]
}

/// Whether it is an mbox. One that cannot be opened may well be: it is taken
/// for one, and then named among those that were not read. `sure` asks for the
/// date as well, which no other text has there.
fn starts_with_from(path: &Path, sure: bool) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return !sure;
    };
    let mut head = Vec::new();
    if file.take(4096).read_to_end(&mut head).is_err() {
        return !sure;
    }
    let head = without_lead(&head);
    let line = head.split(|&b| b == b'\n').next().unwrap_or_default();
    line.starts_with(b"From ") && (!sure || has_envelope_date(line))
}

/// What a file is, by its name and, for names that say nothing, its start.
fn classify(path: &Path) -> Option<Kind> {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase());
    match ext.as_deref() {
        Some("eml") => Some(Kind::Eml),
        // Thunderbird's folder index.
        Some("msf") => None,
        // Outlook's are imported one by one.
        Some("pst" | "ost") => None,
        // Its other bookkeeping, or a folder somebody named "Price.txt".
        Some("dat" | "json" | "sqlite" | "html" | "js" | "txt") => {
            starts_with_from(path, true).then_some(Kind::Mbox)
        }
        _ => starts_with_from(path, false).then_some(Kind::Mbox),
    }
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What the folder in an mbox file is called. Thunderbird's files are named
/// after the folder and nothing else, so only the extension exports use comes
/// off: "Reports.2019" and "Reports.2020" are two folders.
fn mbox_folder(path: &Path) -> String {
    let name = name_of(path);
    match name.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && (ext.eq_ignore_ascii_case("mbox") || ext.eq_ignore_ascii_case("mbx")) =>
        {
            stem.to_string()
        }
        _ => name,
    }
}

/// A file that was not read, or not to its end.
fn skip(skipped: &mut Vec<String>, rel: &str, e: &impl std::fmt::Display) {
    note(&format!("{rel} was not read to the end: {e}"));
    skipped.push(rel.to_string());
}

/// Everything importable under `root`, in a stable order. `None` when
/// cancelled.
fn collect(
    root: &Path,
    cancel: &AtomicBool,
    skipped: &mut Vec<String>,
) -> Result<Option<Vec<Item>>> {
    if !root.exists() {
        return Err(SkimError::other(
            IMPORT_ERROR,
            "the file or folder is not there",
        ));
    }
    if root.is_file() {
        // In use, perhaps: an error, so that it is tried again later. Of a
        // folder's files, one that cannot be opened is passed over and named.
        std::fs::File::open(root)?;
        let kind = classify(root).ok_or_else(not_mail)?;
        let folder = match kind {
            Kind::Eml => "Inbox".to_string(),
            Kind::Mbox => mbox_folder(root),
        };
        return Ok(Some(vec![Item {
            folder: vec![folder],
            path: root.to_path_buf(),
            rel: name_of(root),
            kind,
        }]));
    }

    let root_name = name_of(root);
    let mut items = Vec::new();
    let mut seen = 0usize;
    // (directory, its folder path, its relative path)
    let mut stack = vec![(root.to_path_buf(), Vec::<String>::new(), String::new())];
    while let Some((dir, folder, rel)) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                skip(skipped, &format!("{rel}/"), &e);
                continue;
            }
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        // Pushed in reverse so subfolders are walked in name order.
        let mut subdirs = Vec::new();
        for entry in entries {
            seen += 1;
            if seen > MAX_FILES {
                return Err(SkimError::other(
                    IMPORT_ERROR,
                    "this folder holds too many files to be a mail store",
                ));
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            // "._x" is what a Mac keeps about "x".
            if kind.is_symlink() || name.starts_with("._") {
                continue;
            }
            let path = entry.path();
            let rel_here = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if kind.is_dir() {
                if folder.len() + 1 >= MAX_DEPTH {
                    continue;
                }
                // Thunderbird keeps the subfolders of "Inbox" in "Inbox.sbd".
                let shown = name.strip_suffix(".sbd").unwrap_or(&name).to_string();
                let mut sub = folder.clone();
                sub.push(shown);
                subdirs.push((path, sub, rel_here));
            } else if kind.is_file() {
                match classify(&path) {
                    Some(Kind::Eml) => items.push(Item {
                        folder: if folder.is_empty() {
                            vec![root_name.clone()]
                        } else {
                            folder.clone()
                        },
                        path,
                        rel: rel_here,
                        kind: Kind::Eml,
                    }),
                    Some(Kind::Mbox) => {
                        let mut f = folder.clone();
                        f.push(mbox_folder(&path));
                        items.push(Item {
                            folder: f,
                            path,
                            rel: rel_here,
                            kind: Kind::Mbox,
                        });
                    }
                    // Mail that is there and not taken is said.
                    None if is_pst(&path) => {
                        note(&format!(
                            "{rel_here} is an Outlook file: import it by itself"
                        ));
                        skipped.push(rel_here);
                    }
                    None => {}
                }
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    if items.is_empty() {
        return Err(not_mail());
    }
    Ok(Some(items))
}

/// Error code of a source that cannot be imported — the PST import's, which
/// this shares a button and an error path with.
const IMPORT_ERROR: &str = "pst";

fn not_mail() -> SkimError {
    SkimError::other(
        IMPORT_ERROR,
        "no mail found here (.pst, .mbox or .eml, or a Thunderbird or Windows Live Mail folder)",
    )
}

// ---- reading mbox -----------------------------------------------------------

/// One message read from an mbox: where it starts, and its bytes — or `None`
/// when it was larger than [`MAX_MESSAGE_BYTES`] and skipped.
type MboxMessage = (u64, Option<Vec<u8>>);

/// Streams the messages of an mbox file, one at a time.
///
/// A message starts at a `From ` line that opens the file, carries the
/// envelope date, or stands between an empty line and a header field. Body lines that began with `From ` were written as
/// `>From ` (and `>From ` as `>>From `, in the mboxrd variant); one `>` is
/// taken off again. The empty line before the next `From ` belongs to the
/// separator, not to the message.
struct Mbox<R> {
    reader: Lines<R>,
    offset: u64,
    /// The message being read: its start and its bytes so far (`None` once
    /// it is too large).
    current: Option<(u64, Option<Vec<u8>>)>,
    at_line_start: bool,
    prev_blank: bool,
    chunk: Vec<u8>,
    /// Only find where messages start; their bytes are not kept.
    counting: bool,
    /// The first separator has the envelope date, so the others have it too.
    dated: bool,
}

impl<R: BufRead> Mbox<R> {
    fn new(reader: R) -> Self {
        Mbox {
            reader: Lines::new(reader),
            offset: 0,
            current: None,
            at_line_start: true,
            prev_blank: true,
            chunk: Vec::new(),
            counting: false,
            dated: false,
        }
    }

    fn finish(current: (u64, Option<Vec<u8>>)) -> MboxMessage {
        let (start, bytes) = current;
        let bytes = bytes.map(|mut b| {
            if b.ends_with(b"\r\n\r\n") {
                b.truncate(b.len() - 2);
            } else if b.ends_with(b"\n\n") {
                b.truncate(b.len() - 1);
            }
            b
        });
        (start, bytes)
    }

    fn next_message(&mut self) -> std::io::Result<Option<MboxMessage>> {
        loop {
            self.chunk.clear();
            let start = self.offset;
            let n = self.reader.read(&mut self.chunk)?;
            if n == 0 {
                return Ok(self.current.take().map(Self::finish));
            }
            self.offset += n as u64;
            let line_start = self.at_line_start;
            let line_end = self.chunk.ends_with(b"\n");
            self.at_line_start = line_end;

            // Nothing but blanks so far.
            let lead = self.current.is_none() && line_start;
            let line = match lead {
                true => without_lead(&self.chunk),
                false => &self.chunk,
            };
            let separator = line_start
                && line.starts_with(b"From ")
                && (lead
                    || has_envelope_date(line)
                    || (self.prev_blank && {
                        // "From Monday the new prices apply:" and an address
                        // below it look like the start of a letter as well.
                        let next = self.reader.peek()?;
                        is_header_line(next) && (!self.dated || is_mail_header(next))
                    }));
            if separator && self.current.is_none() {
                self.dated = has_envelope_date(line);
            }
            if line_start {
                self.prev_blank = line_end && (self.chunk == b"\n" || self.chunk == b"\r\n");
            } else {
                self.prev_blank = false;
            }
            if separator {
                let previous = self.current.replace((start, Some(Vec::new())));
                if let Some(done) = previous {
                    return Ok(Some(Self::finish(done)));
                }
                continue;
            }
            let Some((_, Some(bytes))) = self.current.as_mut() else {
                // Text before the first message, or the rest of one that is
                // being skipped for its size.
                continue;
            };
            let mut piece: &[u8] = &self.chunk;
            if line_start && piece.starts_with(b">") {
                let quoted = piece.iter().position(|&b| b != b'>').unwrap_or(piece.len());
                if piece[quoted..].starts_with(b"From ") {
                    piece = &piece[1..];
                }
            }
            if self.counting {
                continue;
            }
            if bytes.len() + piece.len() > MAX_MESSAGE_BYTES {
                self.current.as_mut().expect("checked above").1 = None;
            } else {
                bytes.extend_from_slice(piece);
            }
        }
    }
}

/// Lines of a file, in pieces of at most [`MAX_CHUNK`], with a look at the
/// next one.
struct Lines<R> {
    reader: R,
    /// The next piece, when it has been looked at already.
    ahead: Option<Vec<u8>>,
}

impl<R: BufRead> Lines<R> {
    fn new(reader: R) -> Self {
        Lines {
            reader,
            ahead: None,
        }
    }

    /// Replaces `chunk` with the next piece; 0 at the end.
    fn read(&mut self, chunk: &mut Vec<u8>) -> std::io::Result<usize> {
        chunk.clear();
        if let Some(ahead) = self.ahead.take() {
            *chunk = ahead;
            return Ok(chunk.len());
        }
        (&mut self.reader).take(MAX_CHUNK).read_until(b'\n', chunk)
    }

    fn peek(&mut self) -> std::io::Result<&[u8]> {
        if self.ahead.is_none() {
            let mut next = Vec::new();
            self.read(&mut next)?;
            self.ahead = Some(next);
        }
        Ok(self.ahead.as_deref().unwrap_or_default())
    }
}

/// `Name: value`, as the first line of a message is. Some programs write mail
/// without quoting `From ` in the text, and "From here on we …" after an empty
/// line used to cut such a message in two.
fn is_header_line(line: &[u8]) -> bool {
    line.iter()
        .position(|&b| b == b':')
        .is_some_and(|colon| colon > 0 && line[..colon].iter().all(u8::is_ascii_graphic))
}

/// One of the fields that letters start with.
fn is_mail_header(line: &[u8]) -> bool {
    let name = line.split(|&b| b == b':').next().unwrap_or_default();
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    name.starts_with("x-")
        || name.starts_with("content-")
        || matches!(
            name.as_str(),
            "return-path"
                | "received"
                | "delivered-to"
                | "message-id"
                | "date"
                | "from"
                | "to"
                | "cc"
                | "subject"
                | "sender"
                | "reply-to"
                | "mime-version"
                | "status"
                | "dkim-signature"
                | "authentication-results"
        )
}

/// The envelope date of a `From ` line (`From - Mon Jan  1 00:00:00 2024`),
/// which running text does not have.
fn has_envelope_date(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(b"From ") else {
        return false;
    };
    let Some(space) = rest.iter().position(|&b| b == b' ') else {
        return false;
    };
    let date = rest[space..].trim_ascii_start();
    let one_of = |word: &[u8], of: &[u8]| of.chunks(3).any(|w| w.eq_ignore_ascii_case(word));
    date.len() >= 20
        && one_of(&date[..3], b"MonTueWedThuFriSatSun")
        && date[3] == b' '
        && one_of(&date[4..7], b"JanFebMarAprMayJunJulAugSepOctNovDec")
        && date[7] == b' '
        && date.contains(&b':')
}

/// Messages in an mbox file, for the progress total.
fn count_mbox(path: &Path, cancel: &AtomicBool) -> u64 {
    let Ok(file) = std::fs::File::open(path) else {
        return 0;
    };
    let mut mbox = Mbox::new(BufReader::with_capacity(256 * 1024, file));
    mbox.counting = true;
    let mut count = 0u64;
    while !cancel.load(Ordering::Relaxed) {
        match mbox.next_message() {
            Ok(Some(_)) => count += 1,
            Ok(None) | Err(_) => break,
        }
    }
    count
}

// ---- one message -------------------------------------------------------------

/// What the client that wrote the file knew about a message.
#[derive(Debug, Default, PartialEq, Eq)]
struct State {
    read: bool,
    starred: bool,
    /// Thunderbird leaves deleted mail in the file until the folder is
    /// compacted.
    deleted: bool,
}

/// Mail that says nothing about itself counts as read: this is an archive.
///
/// The client's own lines stand above those the message arrived with. The
/// sender can write the same names below, and a message must not be able to
/// keep itself out of the import.
fn state_of(raw: &[u8]) -> State {
    let head = String::from_utf8_lossy(crate::db::follow_ups::headers_of(raw));
    let (mut mozilla, mut status, mut flagged) = (None, None, false);
    for line in head.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("Received") {
            break;
        } else if name.eq_ignore_ascii_case("X-Mozilla-Status") {
            mozilla = mozilla.or(u32::from_str_radix(value, 16).ok());
        } else if name.eq_ignore_ascii_case("Status") {
            status = status.or(Some(value.contains('R')));
        } else if name.eq_ignore_ascii_case("X-Status") {
            flagged |= value.contains('F');
        }
    }
    match mozilla {
        Some(flags) => State {
            read: flags & 0x0001 != 0,
            starred: flags & 0x0004 != 0,
            deleted: flags & 0x0008 != 0,
        },
        None => State {
            read: status.unwrap_or(true),
            starred: flagged,
            deleted: false,
        },
    }
}

/// What a letter without an id is known by: what it says, without the lines
/// mail programs change about it.
fn print_of(raw: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let head = crate::db::follow_ups::headers_of(raw).len();
    for line in raw[..head].split_inclusive(|&b| b == b'\n') {
        let name = line.split(|&b| b == b':').next().unwrap_or_default();
        let name = name.to_ascii_lowercase();
        if !name.starts_with(b"x-mozilla-") && name != b"status" && name != b"x-status" {
            hash.update(line);
        }
    }
    hash.update(&raw[head..]);
    let hash = hash.finalize();
    hash[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// An `.eml` saved again in Notepad starts with a byte order mark, which hid
/// its first header line, or is in UTF-16, which hid all of it.
fn without_bom(raw: Vec<u8>) -> Vec<u8> {
    match encoding_rs::Encoding::for_bom(&raw) {
        Some((encoding, _)) => encoding.decode(&raw).0.into_owned().into_bytes(),
        None => raw,
    }
}

// ---- the import --------------------------------------------------------------

pub fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    crate::mail::pst_import::ensure_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mail_file_imported (
           account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
           item       TEXT NOT NULL,
           PRIMARY KEY (account_id, item)
         ) WITHOUT ROWID;",
    )
}

/// The identity of a source: where it is. A moved folder imports as a new
/// archive; the same one picked again continues the old.
pub fn identify(path: &Path) -> Result<String> {
    let never = AtomicBool::new(false);
    collect(path, &never, &mut Vec::new())?;
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok(format!("files:{}", canonical.to_string_lossy()))
}

struct Importer<'a> {
    db: &'a Db,
    data_dir: &'a Path,
    account_id: &'a str,
    already: HashSet<String>,
    folders: HashMap<Vec<String>, i64>,
    io_failures: u32,
}

impl Importer<'_> {
    /// Whether this file was imported before messages were noted by their id.
    fn noted_by_place(&self, item: &Item) -> bool {
        let file = format!("{}#", item.rel);
        self.already.iter().any(|key| {
            key.strip_prefix(&file)
                .is_some_and(|place| place.bytes().all(|b| b.is_ascii_digit()))
        })
    }

    /// Whether the message `id` is here, wherever the user has put it since.
    /// One without an id is known by its size.
    fn has(&self, id: &Option<String>, size: usize) -> Result<bool> {
        let account = self.account_id;
        self.db.with(|conn| {
            conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM messages
                                WHERE account_id = ?1 AND message_id IS ?2 AND size = ?3)",
                rusqlite::params![account, id, size as i64],
                |r| r.get(0),
            )
        })
    }

    /// Store one message. `Err` only when the disk keeps failing.
    fn store(
        &mut self,
        item: &Item,
        key: String,
        raw: &[u8],
        progress: &mut Progress,
    ) -> Result<()> {
        let state = state_of(raw);
        // Only a folder file keeps what was deleted from it.
        if state.deleted && item.kind != Kind::Eml {
            return Ok(());
        }
        let account_id = self.account_id;
        let data_dir = self.data_dir;
        let cached = self.folders.get(&item.folder).copied();
        let stored = self.db.with(|conn| {
            let folder = match cached {
                Some(id) => id,
                None => ensure_folder(conn, account_id, &item.folder)?,
            };
            let outcome =
                local_store::store_raw(conn, data_dir, account_id, folder, raw, state.read);
            if let Ok(message) = &outcome {
                if let (Some(id), true) = (message, state.starred) {
                    crate::db::bodies::set_flag_local(conn, &[*id], "flagged", true)?;
                }
                // Only once the message is safely in: an interruption costs
                // one duplicate at worst, never a lost message.
                conn.execute(
                    "INSERT OR IGNORE INTO mail_file_imported (account_id, item) VALUES (?1, ?2)",
                    rusqlite::params![account_id, key],
                )?;
            }
            Ok((folder, outcome))
        })?;
        self.folders.insert(item.folder.clone(), stored.0);
        match stored.1 {
            Ok(_) => {
                progress.imported += 1;
                self.io_failures = 0;
            }
            Err(e) => {
                note(&format!(
                    "a message of {} could not be stored: {e}",
                    item.rel
                ));
                progress.failed += 1;
                if matches!(e, SkimError::Io(_)) {
                    self.io_failures += 1;
                    if self.io_failures >= MAX_IO_FAILURES {
                        return Err(e);
                    }
                }
            }
        }
        Ok(())
    }
}

/// What a letter of `item` is noted as once it is in.
fn key_of(item: &Item, id: &Option<String>, raw: &[u8]) -> String {
    match id {
        Some(id) => format!("{}#{id}#{}", item.rel, raw.len()),
        None => format!("{}#={}", item.rel, print_of(raw)),
    }
}

/// Import the mail at `path` (a file or a folder) into an archive account.
/// Synchronous and long-running, like [`crate::mail::pst_import::run`].
pub fn run_with(
    db: &Db,
    data_dir: &Path,
    account_id: &str,
    path: &Path,
    cancel: &AtomicBool,
    report_every: u64,
    mut report: impl FnMut(&Progress),
) -> Result<Progress> {
    let mut progress = Progress {
        account_id: account_id.to_string(),
        phase: Phase::Running,
        total: 0,
        done: 0,
        imported: 0,
        failed: 0,
        contacts: 0,
        message: None,
        skipped: Vec::new(),
    };
    let cancelled = |mut progress: Progress, report: &mut dyn FnMut(&Progress)| {
        progress.phase = Phase::Cancelled;
        report(&progress);
        Ok(progress)
    };
    let Some(items) = collect(path, cancel, &mut progress.skipped)? else {
        return cancelled(progress, &mut report);
    };
    for item in &items {
        progress.total += match item.kind {
            Kind::Eml => 1,
            Kind::Mbox => count_mbox(&item.path, cancel),
        };
    }
    if cancel.load(Ordering::Relaxed) {
        return cancelled(progress, &mut report);
    }

    let already = db.with(|conn| {
        ensure_schema(conn)?;
        conn.execute(
            "UPDATE accounts SET folder_delimiter = '/' WHERE id = ?1",
            rusqlite::params![account_id],
        )?;
        // The special folders first, so a file's own "Sent" takes the role
        // rather than sitting beside an empty standard one.
        for item in items.iter().filter(|i| role_for(&i.folder).is_some()) {
            ensure_folder(conn, account_id, &item.folder)?;
        }
        local_store::ensure_folders(conn, account_id)?;
        let mut stmt = conn.prepare("SELECT item FROM mail_file_imported WHERE account_id = ?1")?;
        let seen = stmt
            .query_map(rusqlite::params![account_id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        Ok(seen)
    })?;
    report(&progress);

    let mut importer = Importer {
        db,
        data_dir,
        account_id,
        already,
        folders: HashMap::new(),
        io_failures: 0,
    };
    let tick = |progress: &mut Progress, report: &mut dyn FnMut(&Progress)| {
        if progress.done > 0 && progress.done.is_multiple_of(report_every) {
            report(progress);
        }
        progress.done += 1;
    };

    'items: for item in &items {
        match item.kind {
            Kind::Eml => {
                if cancel.load(Ordering::Relaxed) {
                    progress.phase = Phase::Cancelled;
                    break 'items;
                }
                tick(&mut progress, &mut report);
                let too_big = std::fs::metadata(&item.path)
                    .map(|m| m.len() > MAX_MESSAGE_BYTES as u64)
                    .unwrap_or(false);
                let raw = match (too_big, std::fs::read(&item.path)) {
                    (false, Ok(raw)) => without_bom(raw),
                    (_, Err(e)) => {
                        note(&format!("{} could not be read: {e}", item.rel));
                        progress.failed += 1;
                        continue;
                    }
                    (true, _) => {
                        note(&format!("{} is too large", item.rel));
                        progress.failed += 1;
                        continue;
                    }
                };
                // Webmail saves every letter as "message.eml". Up to 1.0.77 they
                // were known by that name alone.
                let id = crate::db::follow_ups::message_id_of(&raw);
                let key = key_of(item, &id, &raw);
                if importer.already.contains(&key)
                    || (importer.already.contains(&item.rel) && importer.has(&id, raw.len())?)
                {
                    continue;
                }
                importer.store(item, key, &raw, &mut progress)?;
            }
            Kind::Mbox => {
                let file = match std::fs::File::open(&item.path) {
                    Ok(f) => f,
                    Err(e) => {
                        skip(&mut progress.skipped, &item.rel, &e);
                        continue;
                    }
                };
                let mut mbox = Mbox::new(BufReader::with_capacity(256 * 1024, file));
                let by_place = importer.noted_by_place(item);
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        progress.phase = Phase::Cancelled;
                        break 'items;
                    }
                    let (start, raw) = match mbox.next_message() {
                        Ok(Some(m)) => m,
                        Ok(None) => break,
                        Err(e) => {
                            skip(&mut progress.skipped, &item.rel, &e);
                            break;
                        }
                    };
                    tick(&mut progress, &mut report);
                    let Some(raw) = raw else {
                        note(&format!("{} message at {start} is too large", item.rel));
                        progress.failed += 1;
                        continue;
                    };
                    let id = crate::db::follow_ups::message_id_of(&raw);
                    // Thunderbird closes the gaps deleted mail leaves in the
                    // file, and then every message stands somewhere else.
                    let key = key_of(item, &id, &raw);
                    // By now another message may stand in that place.
                    if importer.already.contains(&key)
                        || (by_place && importer.has(&id, raw.len())?)
                    {
                        continue;
                    }
                    importer.store(item, key, &raw, &mut progress)?;
                }
            }
        }
    }

    if progress.phase == Phase::Running {
        progress.phase = Phase::Done;
        progress.done = progress.total.max(progress.done);
    }
    report(&progress);
    Ok(progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(data: &[u8]) -> Vec<MboxMessage> {
        let mut mbox = Mbox::new(std::io::Cursor::new(data.to_vec()));
        let mut out = Vec::new();
        while let Some(m) = mbox.next_message().unwrap() {
            out.push(m);
        }
        out
    }

    /// As Outlook does with the file it has open.
    #[cfg(windows)]
    #[test]
    fn a_file_in_use_is_an_error_and_not_an_empty_import() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("skim-in-use-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("other.eml"), b"Subject: x\n\ny").unwrap();
        for name in ["mail.pst", "mail.mbox"] {
            let path = dir.join(name);
            std::fs::write(&path, b"From a@x\n").unwrap();
            let mut alone = std::fs::OpenOptions::new();
            let open = alone.read(true).share_mode(0).open(&path).unwrap();
            assert!(crate::mail::pst_import::identify(&path).is_err(), "{name}");
            // One of many is named, and the others are read.
            let mut skipped = Vec::new();
            let items = collect(&dir, &AtomicBool::new(false), &mut skipped);
            let found = items.unwrap().unwrap().len();
            assert_eq!(found, 1 + usize::from(name == "mail.mbox"));
            drop(open);
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mbox_splits_on_from_lines_and_unquotes() {
        let data = b"From a@x Mon Jan  1 00:00:00 2024\nSubject: one\n\nbody\n>From here\n>>From there\n\nFrom b@x Tue Jan  2 00:00:00 2024\nSubject: two\n\nsecond\n";
        let got = messages(data);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, 0);
        assert_eq!(
            got[0].1.as_deref().unwrap(),
            b"Subject: one\n\nbody\nFrom here\n>From there\n"
        );
        assert_eq!(got[1].1.as_deref().unwrap(), b"Subject: two\n\nsecond\n");
        assert_eq!(count_mbox_bytes(data), 2);
    }

    #[test]
    fn from_inside_a_paragraph_is_not_a_separator() {
        let data = b"From a@x\r\nSubject: s\r\n\r\nline\r\nFrom me, with love\r\n";
        let got = messages(data);
        assert_eq!(got.len(), 1);
        assert!(got[0]
            .1
            .as_deref()
            .unwrap()
            .ends_with(b"From me, with love\r\n"));
    }

    #[test]
    fn an_envelope_line_without_a_blank_line_before_it_still_splits() {
        let data = b"From - Mon Jan  1 00:00:00 2024\nSubject: a\n\nbody\nFrom - Tue Jan  2 10:00:00 2024\nSubject: b\n\nnext\n";
        let got = messages(data);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].1.as_deref().unwrap(), b"Subject: a\n\nbody\n");
        assert_eq!(count_mbox_bytes(data), 2);
    }

    #[test]
    fn a_line_longer_than_a_chunk_does_not_start_a_message() {
        let mut data = b"From a@x\nSubject: s\n\n".to_vec();
        data.extend(std::iter::repeat_n(b'a', MAX_CHUNK as usize + 10));
        data.extend_from_slice(b"From not a separator\n");
        let got = messages(&data);
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn mozilla_status_says_read_and_deleted() {
        let state = |raw: &[u8]| {
            let s = state_of(raw);
            (s.read, s.starred, s.deleted)
        };
        for (raw, expected) in [
            (
                "X-Mozilla-Status: 0001\nSubject: a\n\nb",
                (true, false, false),
            ),
            ("X-Mozilla-Status: 0000\n\nb", (false, false, false)),
            ("X-Mozilla-Status: 0009\n\nb", (true, false, true)),
            ("X-Mozilla-Status: 0005\n\nb", (true, true, false)),
            ("Status: O\n\nb", (false, false, false)),
            // As this app exports a starred message.
            ("Status: RO\nX-Status: F\n\nb", (true, true, false)),
            ("Subject: none\n\nb", (true, false, false)),
            // Thunderbird's line counts, not one the sender put below.
            (
                "X-Mozilla-Status: 0001\nX-Mozilla-Status: 0008\n\nb",
                (true, false, false),
            ),
            (
                "Received: from x\nX-Mozilla-Status: 0008\n\nb",
                (true, false, false),
            ),
        ] {
            assert_eq!(state(raw.as_bytes()), expected, "{raw}");
        }
        // The text is the sender's, whatever its lines end with.
        let text = "Subject: a\n\nX-Mozilla-Status: 0008\r\n\r\nb";
        assert_eq!(state(text.as_bytes()), (true, false, false));
    }

    #[test]
    fn a_sentence_that_starts_with_from_does_not_cut_a_message() {
        let data = b"From ann@x Mon Jan  1 00:00:00 2024\nSubject: one\n\nHello,\n\n\
            From here on we ship by sea.\nBye\n\nFrom 10:30 to 11:00 we meet.\n\n\
            From bob\nSubject: two\n\nx\n";
        let got = messages(data);
        assert_eq!(got.len(), 2);
        assert_eq!(count_mbox_bytes(data), 2);
    }

    #[test]
    fn a_file_saved_again_in_notepad_keeps_its_headers() {
        let plain = "Subject: 報價\r\n\r\nhi";
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(plain.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(without_bom(utf16), plain.as_bytes());
        assert_eq!(
            without_bom([b"\xEF\xBB\xBF", plain.as_bytes()].concat()),
            plain.as_bytes()
        );
        assert_eq!(without_bom(b"\xB3\xF8 x".to_vec()), b"\xB3\xF8 x");
    }

    fn count_mbox_bytes(data: &[u8]) -> u64 {
        let dir = tempdir();
        let path = dir.join("box");
        std::fs::write(&path, data).unwrap();
        count_mbox(&path, &AtomicBool::new(false))
    }

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skim-mailfiles-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_an_exports_extension_comes_off_a_folder_name() {
        for (file, folder) in [
            ("Reports.2019", "Reports.2019"),
            ("example.com", "example.com"),
            ("Inbox", "Inbox"),
            ("Inbox.mbox", "Inbox"),
            ("Old mail.MBX", "Old mail"),
            (".mbox", ".mbox"),
        ] {
            assert_eq!(mbox_folder(Path::new(file)), folder);
        }
    }

    #[test]
    fn a_thunderbird_folder_and_a_live_mail_folder_are_walked() {
        let root = tempdir();
        // Thunderbird: Inbox + its index, Inbox.sbd/Work, Sent.
        std::fs::write(root.join("Inbox"), b"From a\nSubject: x\n\nb\n").unwrap();
        std::fs::write(root.join("Inbox.msf"), b"// index").unwrap();
        std::fs::create_dir(root.join("Inbox.sbd")).unwrap();
        std::fs::write(root.join("Inbox.sbd").join("Work"), b"From a\n\nb\n").unwrap();
        std::fs::write(root.join("Sent"), b"From a\n\nb\n").unwrap();
        // Live Mail: a folder of .eml files.
        std::fs::create_dir(root.join("Deleted items")).unwrap();
        std::fs::write(root.join("Deleted items").join("1.eml"), b"Subject: y\n\nz").unwrap();
        std::fs::write(root.join("notes.txt"), b"From not mail").unwrap();

        let items = collect(&root, &AtomicBool::new(false), &mut Vec::new())
            .unwrap()
            .unwrap();
        let got: Vec<(Vec<String>, Kind)> =
            items.iter().map(|i| (i.folder.clone(), i.kind)).collect();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            got,
            vec![
                (s(&["Inbox"]), Kind::Mbox),
                (s(&["Sent"]), Kind::Mbox),
                (s(&["Deleted items"]), Kind::Eml),
                (s(&["Inbox", "Work"]), Kind::Mbox),
            ]
        );
        assert!(!is_pst(&root.join("Inbox")));
        assert!(collect(
            &root.join("notes.txt"),
            &AtomicBool::new(false),
            &mut Vec::new()
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_import_stores_once_and_resumes_without_duplicates() {
        let root = tempdir();
        let data_dir = tempdir();
        std::fs::write(
            root.join("export.mbox"),
            b"From a\nMessage-ID: <1@x>\nSubject: one\nX-Mozilla-Status: 0000\n\nbody\n\nFrom b\nMessage-ID: <2@x>\nSubject: gone\nX-Mozilla-Status: 0009\n\nbody\n",
        )
        .unwrap();
        std::fs::write(
            root.join("old.eml"),
            b"\xEF\xBB\xBFStatus: RO\nX-Status: F\nMessage-ID: <3@x>\nSubject: three\n\nbody",
        )
        .unwrap();
        let db = Db::open_in_memory().unwrap();
        let account_id = db
            .with(|conn| {
                let account = crate::db::models::Account {
                    id: "arch".into(),
                    email: "export".into(),
                    imap_user: Some("files:x".into()),
                    display_name: None,
                    provider: local_store::ARCHIVE.into(),
                    imap_host: "export".into(),
                    imap_port: 0,
                    smtp_host: String::new(),
                    smtp_port: 0,
                    smtp_security: "none".into(),
                    auth_kind: "none".into(),
                    signature: None,
                };
                crate::db::accounts::insert(conn, &account)?;
                Ok(account.id)
            })
            .unwrap();
        let never = AtomicBool::new(false);
        let first = run_with(&db, &data_dir, &account_id, &root, &never, 1, |_| {}).unwrap();
        assert_eq!(first.phase, Phase::Done);
        assert_eq!(first.total, 3);
        // The deleted Thunderbird message is left out.
        assert_eq!(first.imported, 2);
        let again = run_with(&db, &data_dir, &account_id, &root, &never, 1, |_| {}).unwrap();
        assert_eq!(again.imported, 0);
        let (count, unread): (i64, i64) = db
            .with(|conn| {
                conn.query_row(
                    "SELECT COUNT(*), SUM(is_read = 0) FROM messages WHERE account_id = ?1",
                    rusqlite::params![account_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .unwrap();
        assert_eq!((count, unread), (2, 1));
        let starred: String = db
            .with(|conn| {
                conn.query_row(
                    "SELECT m.subject FROM messages m JOIN threads t ON t.id = m.thread_id
                     WHERE m.is_starred = 1 AND t.starred = 1",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(starred, "three");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn a_folder_thunderbird_compacted_is_not_imported_twice() {
        let root = tempdir();
        let data_dir = tempdir();
        let letter = |id: &str| {
            format!(
                "From - Mon Jan  1 00:00:00 2024\nMessage-ID: <{id}@x>\nSubject: {id}\n\nbody\n\n"
            )
        };
        let path = root.join("Inbox");
        let write = |ids: &[&str]| {
            std::fs::write(&path, ids.iter().map(|id| letter(id)).collect::<String>()).unwrap();
        };
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('arch', 'x', 'local', 'x', '', 0)",
                [],
            )
        })
        .unwrap();
        let never = AtomicBool::new(false);
        let run = || {
            run_with(&db, &data_dir, "arch", &root, &never, 1, |_| {})
                .unwrap()
                .imported
        };
        write(&["one", "two", "six"]);
        assert_eq!(run(), 3);
        // The first is gone, and "two" now stands where it stood.
        write(&["two", "six", "ten"]);
        assert_eq!(run(), 1);
        // One the user has deleted here stays deleted.
        db.with(|conn| conn.execute("DELETE FROM messages WHERE subject = 'six'", []))
            .unwrap();
        assert_eq!(run(), 0);
        // An import from before messages were noted by their id.
        db.with(|conn| {
            conn.execute_batch(
                "DELETE FROM mail_file_imported;
                 INSERT INTO mail_file_imported VALUES ('arch', 'Inbox#0');",
            )
        })
        .unwrap();
        write(&["one", "two", "ten", "new"]);
        assert_eq!(run(), 1, "only the new one");
        // Now a new letter stands where one from back then stood.
        write(&["top", "two"]);
        assert_eq!(run(), 1, "it is not the one that was there");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}

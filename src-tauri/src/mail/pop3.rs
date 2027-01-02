//! POP3 account engine.
//!
//! Fork addition. Presents the same [`SyncHandle`] as the IMAP engine in
//! `sync.rs`, so the rest of the app (commands, state, UI) does not know the
//! difference — but behind it there is no folder sync, no flag reconciliation
//! and no IDLE. A pass logs in, asks which messages the maildrop holds, downloads
//! the ones not seen before into the local inbox ([`local_store::store_raw`]),
//! and logs out.
//!
//! Receive-only by design: nothing is written back to the POP3 server. Read
//! state, archive, delete and folders live in the local database alone. The
//! one thing the server is ever told to do is drop mail already safely stored
//! here, once it has been kept there for the days the user chose (or at once,
//! when they chose not to keep it). Sending goes out over SMTP like any other account, and the
//! sent copy is filed in the local Sent folder.

use crate::db::models::Account;
use crate::db::{accounts as db_accounts, bodies, Db};
use crate::error::{Result, SkimError};
use crate::mail::sign_in::{self, Way};
use crate::mail::sync::{SyncCommand, SyncHandle};
use crate::mail::{imap_client, local_store, pop3_client, sent, smtp};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;

/// No IDLE in POP3, so this poll is the only way new mail is noticed.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(180);
/// Messages downloaded per pass. A first sync of a deep maildrop runs as many
/// short passes rather than one long one, so sending, stopping and the UI are
/// never stuck behind it; the next pass starts as soon as this one ends.
const BATCH: usize = 50;

/// Create the table that remembers which maildrop entries were downloaded.
/// Kept out of the numbered migrations on purpose: those belong to upstream,
/// and a fork-owned number would collide with its next one.
pub fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    local_store::ensure_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pop3_seen (
           account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
           uidl       TEXT NOT NULL,
           PRIMARY KEY (account_id, uidl)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS pop3_failed (
           account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
           uidl       TEXT NOT NULL,
           tries      INTEGER NOT NULL,
           since      INTEGER,
           PRIMARY KEY (account_id, uidl)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS pop3_options (
           account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
           keep_days  INTEGER NOT NULL
         );",
    )?;
    let has_since = conn
        .prepare("SELECT 1 FROM pragma_table_info('pop3_failed') WHERE name = 'since'")?
        .exists([])?;
    if !has_since {
        conn.execute_batch("ALTER TABLE pop3_failed ADD COLUMN since INTEGER")?;
    }
    // When each entry was downloaded, so the server copy can be removed after
    // the days the user chose. Entries from before this column existed count
    // from now: an upgrade never deletes anything on the spot.
    let has_seen_at = conn
        .prepare("SELECT 1 FROM pragma_table_info('pop3_seen') WHERE name = 'seen_at'")?
        .exists([])?;
    if !has_seen_at {
        conn.execute_batch(&format!(
            "ALTER TABLE pop3_seen ADD COLUMN seen_at INTEGER NOT NULL DEFAULT {}",
            now_unix()
        ))?;
    }
    // An entry is also remembered when its message was given up on (see
    // `note_failure`), so that it is not fetched for ever. That one was never
    // stored here: the server's copy is the only one, and must stay. The same
    // goes for a message stored without one of its files. Entries
    // from before this column existed count as downloaded, as they did then.
    let has_given_up = conn
        .prepare("SELECT 1 FROM pragma_table_info('pop3_seen') WHERE name = 'given_up'")?
        .exists([])?;
    if !has_given_up {
        conn.execute_batch("ALTER TABLE pop3_seen ADD COLUMN given_up INTEGER NOT NULL DEFAULT 0")?;
    }
    // Where the message went, to look at its files once more before the
    // server's copy goes. Not known of entries from before this column.
    let has_message = conn
        .prepare("SELECT 1 FROM pragma_table_info('pop3_seen') WHERE name = 'message'")?
        .exists([])?;
    if !has_message {
        conn.execute_batch("ALTER TABLE pop3_seen ADD COLUMN message INTEGER")?;
    }
    // Set on an entry given up on until the inbox says so (see
    // `not_received_notice`). Those from before this column existed are not
    // brought up again.
    let has_notice = conn
        .prepare("SELECT 1 FROM pragma_table_info('pop3_seen') WHERE name = 'notice_due'")?
        .exists([])?;
    if !has_notice {
        conn.execute_batch(
            "ALTER TABLE pop3_seen ADD COLUMN notice_due INTEGER NOT NULL DEFAULT 0",
        )?;
    }
    // Since when the server has not listed it.
    let has_missing = conn
        .prepare("SELECT 1 FROM pragma_table_info('pop3_seen') WHERE name = 'missing_since'")?
        .exists([])?;
    if !has_missing {
        conn.execute_batch("ALTER TABLE pop3_seen ADD COLUMN missing_since INTEGER")?;
    }
    Ok(())
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// How many days a downloaded message stays on the server; `None` keeps it
/// there for good, which is also what an account never set up for this gets.
pub fn keep_days(conn: &rusqlite::Connection, account_id: &str) -> rusqlite::Result<Option<u32>> {
    use rusqlite::OptionalExtension;
    ensure_schema(conn)?;
    conn.query_row(
        "SELECT keep_days FROM pop3_options WHERE account_id = ?1",
        rusqlite::params![account_id],
        |r| r.get(0),
    )
    .optional()
}

/// Set (or with `None` clear) how long downloaded mail stays on the server.
pub fn set_keep_days(
    conn: &rusqlite::Connection,
    account_id: &str,
    days: Option<u32>,
) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    match days {
        Some(d) => conn.execute(
            "INSERT INTO pop3_options (account_id, keep_days) VALUES (?1, ?2)
             ON CONFLICT(account_id) DO UPDATE SET keep_days = excluded.keep_days",
            rusqlite::params![account_id, d],
        )?,
        None => conn.execute(
            "DELETE FROM pop3_options WHERE account_id = ?1",
            rusqlite::params![account_id],
        )?,
    };
    Ok(())
}

/// What a message's failures may add up to before it is given up on. One
/// message that cannot be stored (an antivirus refusing its attachment) or
/// downloaded (too large) must not be fetched again every few minutes for
/// ever: three such failures are enough.
const GIVE_UP_AT: i64 = 30;
const FAILURE: i64 = 10;
/// A connection that broke during a message is mostly the line's fault — but
/// one that breaks there every time is that message's. Ten of those.
const DROPPED: i64 = 3;

/// The server will not hand it over. That costs next to nothing to ask again,
/// and its disk may be away for an hour: for this long it is not the message.
const REFUSED: i64 = 1;
const PATIENCE: i64 = 6 * 3600;

/// What an error during a message counts for.
fn weight(error: &SkimError) -> i64 {
    match error.code() {
        "network" | "pop3_garbled" => DROPPED,
        "pop3_refused" => REFUSED,
        _ => FAILURE,
    }
}

/// Add one more failure of `weight` for `uidl`. True when that was its last chance:
/// it is then remembered as given up on, so later passes neither fetch it
/// again nor ever remove it from the server — it was not stored here — and the
/// next one says so in the inbox.
fn note_failure(
    conn: &rusqlite::Connection,
    account_id: &str,
    uidl: &str,
    weight: i64,
) -> rusqlite::Result<bool> {
    let (tries, since): (i64, i64) = conn.query_row(
        "INSERT INTO pop3_failed (account_id, uidl, tries, since) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(account_id, uidl) DO UPDATE
            SET tries = tries + excluded.tries, since = COALESCE(since, excluded.since)
         RETURNING tries, since",
        rusqlite::params![account_id, uidl, weight, now_unix()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if tries < GIVE_UP_AT || (weight == REFUSED && now_unix() - since < PATIENCE) {
        return Ok(false);
    }
    conn.execute(
        "INSERT OR IGNORE INTO pop3_seen (account_id, uidl, seen_at, given_up, notice_due)
         VALUES (?1, ?2, ?3, 1, 1)",
        rusqlite::params![account_id, uidl, now_unix()],
    )?;
    conn.execute(
        "DELETE FROM pop3_failed WHERE account_id = ?1 AND uidl = ?2",
        rusqlite::params![account_id, uidl],
    )?;
    Ok(true)
}

/// The words that stand in for a message that could not be downloaded: what
/// goes before its subject, and what the letter says.
fn not_received_words(locale: &str) -> (&'static str, &'static str) {
    match locale {
        "zh-TW" => (
            "[沒收下來]",
            "這封信試了好幾次都沒能收下來，可能是檔案太大、連線中途斷掉，或被防毒軟體擋住。\r\n\r\n\
             這裡沒有刪除伺服器上的原信，請到網頁信箱查看。\r\n\r\n\
             （這段說明是信箱程式寫的，不是寄件人寫的。）\r\n",
        ),
        "zh" => (
            "[未能收取]",
            "这封邮件试了好几次都没能收取，可能是文件太大、连接中途断开，或被杀毒软件拦截。\r\n\r\n\
             这里没有删除服务器上的原邮件，请到网页邮箱查看。\r\n\r\n\
             （这段说明由邮件程序写入，不是发件人写的。）\r\n",
        ),
        "id" => (
            "[Gagal diterima]",
            "Email ini tidak berhasil diunduh setelah beberapa kali dicoba. Mungkin ukurannya \
             terlalu besar, koneksi terputus, atau diblokir antivirus.\r\n\r\n\
             Email aslinya tidak dihapus dari server. Silakan buka lewat webmail.\r\n\r\n\
             (Keterangan ini ditulis oleh program email, bukan oleh pengirim.)\r\n",
        ),
        "vi" => (
            "[Không nhận được]",
            "Đã thử nhiều lần nhưng không tải được thư này. Có thể thư quá lớn, kết nối bị ngắt giữa \
             chừng, hoặc bị phần mềm diệt virus chặn.\r\n\r\n\
             Thư gốc vẫn còn trên máy chủ, chưa bị xóa. Vui lòng mở bằng webmail.\r\n\r\n\
             (Ghi chú này do chương trình thư viết, không phải người gửi.)\r\n",
        ),
        _ => (
            "[Not received]",
            "This message could not be downloaded after several tries. It may be too large, the \
             connection may have kept breaking, or an antivirus program may have blocked it.\r\n\r\n\
             The original was not deleted from the server. Please open it in webmail.\r\n\r\n\
             (This note was written by the mail program, not by the sender.)\r\n",
        ),
    }
}

/// A letter for the inbox in place of one that was given up on. Without it
/// nobody would know there was a message at all. From the real headers it
/// takes only who, when and about what: the rest (a receipt request, an
/// unsubscribe link, the Message-ID a real copy would come with) is not ours
/// to repeat.
fn not_received_notice(headers: Option<&[u8]>, own_address: &str, locale: &str) -> Vec<u8> {
    use base64::Engine as _;
    let base64 = |text: &str| base64::engine::general_purpose::STANDARD.encode(text);
    let (prefix, words) = not_received_words(locale);
    let mut out = Vec::new();
    let mut subject: &[u8] = b"";
    let mut has_sender = false;
    let headers = headers.unwrap_or_default();
    let mut at = 0;
    while at < headers.len() {
        // One field, with the lines it is folded over.
        let mut end = at;
        loop {
            end = headers[end..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(headers.len(), |n| end + n + 1);
            if !matches!(headers.get(end), Some(b' ' | b'\t')) {
                break;
            }
        }
        let field = headers[at..end].trim_ascii_end();
        at = end;
        let Some(colon) = field.iter().position(|b| *b == b':') else {
            // The blank line: the headers are over.
            break;
        };
        match field[..colon].to_ascii_lowercase().as_slice() {
            b"subject" => subject = field[colon + 1..].trim_ascii(),
            name @ (b"from" | b"to" | b"cc" | b"date") => {
                has_sender |= name == b"from";
                out.extend_from_slice(field);
                out.extend_from_slice(b"\r\n");
            }
            _ => {}
        }
    }
    if !has_sender {
        out.extend_from_slice(
            format!("From: {} <{own_address}>\r\n", crate::brand::NAME).as_bytes(),
        );
    }
    out.extend_from_slice(format!("Subject: =?utf-8?B?{}?= ", base64(prefix)).as_bytes());
    out.extend_from_slice(subject);
    out.extend_from_slice(
        b"\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\
          Content-Transfer-Encoding: base64\r\n\r\n",
    );
    out.extend_from_slice(base64(words).as_bytes());
    out.extend_from_slice(b"\r\n");
    out
}

/// Which maildrop entries to download now, newest first, and whether more are
/// left for a later pass. `seen` holds the unique ids already downloaded,
/// `failed` what the failures of others add up to: those come last, the least
/// tried first, so that a message which breaks off the pass every time breaks
/// it off after everything else has arrived.
fn plan_batch(
    listing: &[pop3_client::Listing],
    seen: &HashSet<String>,
    failed: &HashMap<String, i64>,
    batch: usize,
) -> (Vec<pop3_client::Listing>, bool) {
    let mut fresh: Vec<pop3_client::Listing> = listing
        .iter()
        .filter(|l| !seen.contains(&l.uidl))
        .cloned()
        .collect();
    // Higher message numbers arrived later; the user wants those first.
    fresh.sort_by_key(|l| {
        (
            failed.get(&l.uidl).copied().unwrap_or(0),
            std::cmp::Reverse(l.number),
        )
    });
    let more = fresh.len() > batch;
    fresh.truncate(batch);
    (fresh, more)
}

/// Ids we remember that the server no longer lists. Forgetting them keeps the
/// table from growing forever on a server that expires old mail.
fn stale_ids(listing: &[pop3_client::Listing], seen: &HashSet<String>) -> Vec<String> {
    let on_server: HashSet<&str> = listing.iter().map(|l| l.uidl.as_str()).collect();
    seen.iter()
        .filter(|id| !on_server.contains(id.as_str()))
        .cloned()
        .collect()
}

/// An id of a server that just counts, and may count again from where it was:
/// the next message can have that of one that is gone.
fn may_be_used_again(uidl: &str) -> bool {
    uidl.len() < 12
}

/// How long an id is remembered that is no longer listed: a server that is
/// being repaired lists nothing for a while, and then everything again.
const MISSING_FOR: i64 = 86_400;

/// Forget the ids that are gone for good: `stale` ones, not in this `listing`.
fn forget_stale(
    tx: &rusqlite::Connection,
    account_id: &str,
    listing: &[pop3_client::Listing],
    stale: &[String],
) -> rusqlite::Result<()> {
    let now = now_unix();
    let back: Vec<String> = tx
        .prepare("SELECT uidl FROM pop3_seen WHERE account_id = ?1 AND missing_since IS NOT NULL")?
        .query_map([account_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in back.iter().filter(|id| !stale.contains(id)) {
        tx.execute(
            "UPDATE pop3_seen SET missing_since = NULL WHERE account_id = ?1 AND uidl = ?2",
            [account_id, id],
        )?;
    }
    for id in stale {
        if may_be_used_again(id) && !listing.is_empty() {
            tx.execute(
                "DELETE FROM pop3_seen WHERE account_id = ?1 AND uidl = ?2",
                [account_id, id],
            )?;
            continue;
        }
        tx.execute(
            "UPDATE pop3_seen SET missing_since = ?3
             WHERE account_id = ?1 AND uidl = ?2 AND missing_since IS NULL",
            rusqlite::params![account_id, id, now],
        )?;
    }
    tx.execute(
        "DELETE FROM pop3_seen WHERE account_id = ?1 AND missing_since <= ?2",
        rusqlite::params![account_id, now - MISSING_FOR],
    )?;
    Ok(())
}

/// How a file that was written here fares.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kept {
    Whole,
    /// Somebody has it open; a virus scanner may still be looking at it.
    InUse,
    Gone,
}

/// The same of a message: the worst of its files.
fn files_of(conn: &rusqlite::Connection, message: i64) -> rusqlite::Result<Kept> {
    let paths: Vec<String> = conn
        .prepare_cached(
            "SELECT cache_path FROM attachments
             WHERE message_id = ?1 AND cache_path IS NOT NULL",
        )?
        .query_map([message], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let of = |path: &String| match std::fs::File::open(path) {
        Ok(_) => Kept::Whole,
        Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) && cfg!(windows) => Kept::InUse,
        Err(_) => Kept::Gone,
    };
    Ok(paths.iter().map(of).max().unwrap_or(Kept::Whole))
}

/// The server's copy of this one stays for good, whatever the user chose.
fn keep_on_server(
    conn: &rusqlite::Connection,
    account_id: &str,
    uidl: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE pop3_seen SET given_up = 1 WHERE account_id = ?1 AND uidl = ?2",
        rusqlite::params![account_id, uidl],
    )?;
    Ok(())
}

/// Message numbers to remove from the server this pass: ones downloaded long
/// enough ago (`expired`) whose files are still here. A scanner may have taken
/// one since; the server's copy is the only whole one then.
async fn expired_numbers(
    db: &Db,
    account_id: &str,
    listing: &[pop3_client::Listing],
    expired: &HashSet<String>,
) -> Vec<u32> {
    let due: Vec<(u32, String)> = listing
        .iter()
        .filter(|l| expired.contains(&l.uidl))
        .map(|l| (l.number, l.uidl.clone()))
        .collect();
    if due.is_empty() {
        return Vec::new();
    }
    let account_id = account_id.to_string();
    db.call(move |conn| {
        let mut numbers = Vec::new();
        for (number, uidl) in due {
            let message: Option<i64> = conn.query_row(
                "SELECT message FROM pop3_seen WHERE account_id = ?1 AND uidl = ?2",
                rusqlite::params![account_id, uidl],
                |r| r.get(0),
            )?;
            match message.map_or(Ok(Kept::Whole), |id| files_of(conn, id))? {
                Kept::Whole => numbers.push(number),
                Kept::InUse => {}
                Kept::Gone => keep_on_server(conn, &account_id, &uidl)?,
            }
        }
        Ok(numbers)
    })
    .await
    .unwrap_or_default()
}

struct Engine {
    app: AppHandle,
    db: Db,
    account: Account,
    data_dir: PathBuf,
    /// Access token and its expiry, for a Microsoft 365 mailbox signed in
    /// with OAuth; the password accounts never fill it.
    oauth_token: Option<(String, i64)>,
    /// The account is being taken over by another engine, or is gone.
    stopping: Arc<AtomicBool>,
    /// A letter waits to go out: see `SyncHandle::hurry`.
    hurry: Arc<AtomicBool>,
}

/// Outcome of one download pass.
#[derive(Debug)]
pub struct Pass {
    /// The local inbox the mail went to.
    pub inbox: i64,
    /// Newly stored messages.
    pub stored: Vec<i64>,
    /// The maildrop still holds mail this pass did not get to.
    pub more: bool,
    /// The first full download had already happened before this pass, so
    /// what it stored is new mail rather than history.
    pub initial_done: bool,
    /// Messages removed from the server because their kept days were up.
    pub removed: usize,
    /// Messages dealt with: stored, or recognised as being here already.
    pub done: usize,
}

/// A pass that failed part-way. What it stored before the failure is kept.
#[derive(Debug)]
pub struct PartialPass {
    pub inbox: i64,
    pub stored: Vec<i64>,
    pub initial_done: bool,
    pub error: SkimError,
}

impl From<SkimError> for PartialPass {
    fn from(error: SkimError) -> Self {
        PartialPass {
            inbox: 0,
            stored: Vec::new(),
            initial_done: false,
            error,
        }
    }
}

/// Count a failure for one maildrop entry; see [`note_failure`].
async fn give_up_later(db: &Db, account_id: &str, uidl: &str, weight: i64) {
    let (account_id, uidl) = (account_id.to_string(), uidl.to_string());
    let outcome = db
        .call(move |conn| note_failure(conn, &account_id, &uidl, weight))
        .await;
    match outcome {
        Ok(true) => tracing::warn!("giving up on a POP3 message"),
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, "cannot record a POP3 failure"),
    }
}

/// A failure to store that says nothing about the message.
fn is_about_the_computer(e: &SkimError) -> bool {
    use rusqlite::ErrorCode::{ConstraintViolation, TooBig};
    match e {
        SkimError::Io(_) => true,
        // A full disk, a file that is held, one that is damaged.
        SkimError::Db(e) => e
            .sqlite_error_code()
            .is_some_and(|code| !matches!(code, ConstraintViolation | TooBig)),
        _ => false,
    }
}

/// Of messages just stored, `(number on the server, row)`, the numbers of
/// those that would survive a power cut now. Only these may be removed from
/// the server at once: Windows and the database both write to the disk later.
/// The others go with a later pass, as does all of `old` — mail stored a good
/// while ago — when the database itself cannot be brought to the disk.
async fn on_disk(db: &Db, old: Vec<u32>, fetched: Vec<(u32, i64)>) -> Vec<u32> {
    if old.is_empty() && fetched.is_empty() {
        return Vec::new();
    }
    db.call(move |conn| {
        let mut files = conn.prepare(
            "SELECT cache_path FROM attachments
             WHERE message_id = ?1 AND cache_path IS NOT NULL",
        )?;
        let mut safe = old;
        for (number, pk) in fetched {
            let paths: Vec<String> = files
                .query_map([pk], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let flushed = paths.iter().all(|path| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .and_then(|f| f.sync_all())
                    .is_ok()
            });
            if flushed {
                safe.push(number);
            }
        }
        // Flushes the log; the first column says whether something was in the way.
        let busy: bool = conn.query_row("PRAGMA wal_checkpoint(FULL)", [], |r| r.get(0))?;
        Ok(if busy { Vec::new() } else { safe })
    })
    .await
    .unwrap_or_default()
}

/// A virus scanner mostly lets a file be written and takes it away a moment
/// later. Of messages just stored, those with a file that is not there any
/// more: their originals stay on the server for good, whatever the user chose.
async fn keep_what_was_taken(
    db: &Db,
    account_id: &str,
    uidls: HashMap<i64, String>,
) -> HashSet<i64> {
    if uidls.is_empty() {
        return HashSet::new();
    }
    let account_id = account_id.to_string();
    let taken = db
        .call(move |conn| {
            let mut taken = HashSet::new();
            for (pk, uidl) in uidls {
                if files_of(conn, pk)? == Kept::Gone {
                    keep_on_server(conn, &account_id, &uidl)?;
                    taken.insert(pk);
                }
            }
            Ok(taken)
        })
        .await;
    taken.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "cannot look after the files of new mail");
        HashSet::new()
    })
}

/// What a pass needs to know before it starts.
struct LocalState {
    /// The local inbox the mail goes to.
    inbox: i64,
    /// The first full download is done.
    initial_done: bool,
    /// Maildrop ids not to fetch: downloaded, or given up on.
    seen: HashSet<String>,
    /// Of the downloaded ones, those kept on the server for as long as the
    /// user asked. Never one that was given up on: it is not stored here.
    expired: HashSet<String>,
    /// The user keeps nothing on the server: what this pass downloads goes too.
    keep_none: bool,
    /// What the failures of entries still being tried add up to.
    failed: HashMap<String, i64>,
    /// Entries given up on that the inbox does not mention yet.
    notices: HashSet<String>,
    locale: String,
    /// The server has a new address: see [`same_maildrop`].
    moved: bool,
}

/// Set while an account has a new server address that was not listed yet.
pub(crate) fn moved_key(account_id: &str) -> String {
    format!("pop3_moved:{account_id}")
}

/// Forget what was downloaded from the maildrop and what could not be.
pub(crate) fn forget_maildrop(
    conn: &rusqlite::Connection,
    account_id: &str,
) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    for table in ["pop3_seen", "pop3_failed"] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE account_id = ?1"),
            [account_id],
        )?;
    }
    Ok(())
}

/// Whether a maildrop behind a new address is the one these ids are from. A
/// long id with letters in it is one of a kind, so one in common will do. Of
/// plain numbers it takes half the mail, and short ids prove nothing: some
/// servers just count, and then any two maildrops share them.
fn same_maildrop(listing: &[pop3_client::Listing], seen: &HashSet<String>) -> bool {
    let known = || {
        listing
            .iter()
            .filter(|entry| entry.uidl.len() >= 12 && seen.contains(&entry.uidl))
    };
    known().any(|entry| entry.uidl.bytes().any(|b| b.is_ascii_alphabetic()))
        || known().count() * 2 >= listing.len()
}

/// Where the account's mail goes locally, whether its first full download is
/// done, the maildrop ids it already has, and which of them are due to go.
async fn local_state(db: &Db, account_id: &str) -> Result<LocalState> {
    let account_id = account_id.to_string();
    db.call(move |conn| {
        ensure_schema(conn)?;
        local_store::ensure_folders(conn, &account_id)?;
        let (inbox, done): (i64, bool) = conn.query_row(
            "SELECT id, backfill_done FROM folders
             WHERE account_id = ?1 AND role = 'inbox' ORDER BY id LIMIT 1",
            rusqlite::params![account_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut stmt =
            conn.prepare("SELECT uidl, seen_at, given_up FROM pop3_seen WHERE account_id = ?1")?;
        let rows = stmt
            .query_map(rusqlite::params![account_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let failed = conn
            .prepare("SELECT uidl, tries FROM pop3_failed WHERE account_id = ?1")?
            .query_map(rusqlite::params![account_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let notices = conn
            .prepare("SELECT uidl FROM pop3_seen WHERE account_id = ?1 AND notice_due")?
            .query_map(rusqlite::params![account_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let days = keep_days(conn, &account_id)?;
        // What the last pass could not vouch for (see [`on_disk`]) is given
        // ten minutes to get there by itself.
        let cutoff = days.map(|d| now_unix() - (i64::from(d) * 86_400).max(600));
        let expired = rows
            .iter()
            .filter(|(_, at, given_up)| !given_up && cutoff.is_some_and(|c| *at <= c))
            .map(|(uidl, _, _)| uidl.clone())
            .collect();
        let seen = rows.into_iter().map(|(uidl, _, _)| uidl).collect();
        Ok(LocalState {
            inbox,
            initial_done: done,
            seen,
            expired,
            keep_none: days == Some(0),
            failed,
            notices,
            locale: crate::db::queries::get_setting(conn, "locale")?.unwrap_or_default(),
            moved: crate::db::queries::get_setting(conn, &moved_key(&account_id))?.is_some(),
        })
    })
    .await
}

/// One download pass: log in, list the maildrop, fetch up to `batch` messages
/// not seen before into the local inbox, log out. Independent of the app
/// window, so it can run against a real server in a test. `progress` gets
/// `(inbox, done, total)` after each message, and says whether to go on.
pub async fn download_pass(
    db: &Db,
    data_dir: &std::path::Path,
    account: &Account,
    credentials: &imap_client::Credentials,
    batch: usize,
    progress: impl FnMut(i64, usize, usize) -> bool,
) -> std::result::Result<Pass, PartialPass> {
    let state = local_state(db, &account.id).await?;
    let session = pop3_client::login_with(
        &account.imap_host,
        account.imap_port,
        account.login_user(),
        credentials,
    )
    .await?;
    signed_in_pass(db, data_dir, account, session, state, batch, progress).await
}

/// The pass itself, on a session that is signed in.
async fn signed_in_pass<S: pop3_client::Stream>(
    db: &Db,
    data_dir: &std::path::Path,
    account: &Account,
    mut session: pop3_client::Pop3<S>,
    state: LocalState,
    batch: usize,
    mut progress: impl FnMut(i64, usize, usize) -> bool,
) -> std::result::Result<Pass, PartialPass> {
    let LocalState {
        inbox,
        initial_done,
        mut seen,
        mut expired,
        keep_none,
        mut failed,
        mut notices,
        locale,
        moved,
    } = state;
    let partial = |stored: Vec<i64>, error| PartialPass {
        inbox,
        stored,
        initial_done,
        error,
    };
    let listing = match session.uidl().await {
        Ok(listing) => listing,
        Err(e) => {
            session.quit().await;
            return Err(partial(Vec::new(), e));
        }
    };
    if moved && !listing.is_empty() {
        let same = same_maildrop(&listing, &seen);
        let id = account.id.clone();
        let settled = db
            .call(move |conn| {
                if !same {
                    forget_maildrop(conn, &id)?;
                }
                conn.execute("DELETE FROM settings WHERE key = ?1", [moved_key(&id)])
                    .map(|_| ())
            })
            .await;
        if let Err(e) = settled {
            session.quit().await;
            return Err(partial(Vec::new(), e));
        }
        if !same {
            (seen, expired, notices) = Default::default();
            failed = Default::default();
        }
    }
    let (todo, more) = plan_batch(&listing, &seen, &failed, batch);
    let stale = stale_ids(&listing, &seen);
    let total = todo.len();

    let mut stored = Vec::new();
    // Message numbers this pass stored safely here.
    let mut fetched = Vec::new();
    let mut uidls: HashMap<i64, String> = HashMap::new();
    let mut dealt_with = 0;
    let mut failure = None;
    let mut refused = false;
    for (done, entry) in todo.into_iter().enumerate() {
        let raw = match session.retr(entry.number).await {
            Ok(raw) => raw,
            // A plain no: the connection is fine, and so may the others be.
            Err(e) if e.code() == "pop3_refused" => {
                tracing::warn!(error = %e, "POP3 server would not hand a message over");
                give_up_later(db, &account.id, &entry.uidl, REFUSED).await;
                refused = true;
                continue;
            }
            Err(e) => {
                // The connection is gone or out of step, so the pass ends
                // here; the next one tries this message last. Not when the
                // server hung up over the one it refused before: then this one
                // is not to blame, and goes first.
                if !(refused && weight(&e) == DROPPED) {
                    give_up_later(db, &account.id, &entry.uidl, weight(&e)).await;
                }
                failure = Some(e);
                break;
            }
        };
        let account_id = account.id.clone();
        let data_dir = data_dir.to_path_buf();
        let uidl = entry.uidl.clone();
        let outcome = db
            .call(move |conn| {
                // The server may have numbered its mail anew (a move to another
                // machine): what is here already is not new for that.
                let pk = match local_store::same_message(conn, &account_id, &raw)? {
                    Some(pk) => Ok((pk, false)),
                    None => {
                        local_store::store_raw(conn, &data_dir, &account_id, inbox, &raw, false)
                            .and_then(|pk| pk.ok_or_else(|| SkimError::other("db", "not stored")))
                            .map(|pk| (pk, true))
                    }
                };
                let (pk, new) = match pk {
                    Ok(stored) => stored,
                    Err(e) => return Ok(Err(e)),
                };
                // The server forgets them with the message, and where a
                // message came from cannot be told without.
                crate::db::bodies::keep_headers(conn, pk, &raw)?;
                // Recorded only once the message is safely stored: a crash
                // in between costs one duplicate, never a lost message.
                // The server's copy stays for good when a file is missing here.
                let incomplete = crate::db::bodies::has_unwritten_files(conn, pk)?;
                conn.execute(
                    "INSERT OR IGNORE INTO pop3_seen
                            (account_id, uidl, seen_at, given_up, message)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![account_id, uidl, now_unix(), incomplete, pk],
                )?;
                conn.execute(
                    "DELETE FROM pop3_failed WHERE account_id = ?1 AND uidl = ?2",
                    rusqlite::params![account_id, uidl],
                )?;
                Ok(Ok((pk, new, incomplete)))
            })
            .await;
        match outcome {
            Ok(Ok((pk, new, incomplete))) => {
                dealt_with += 1;
                if new {
                    stored.push(pk);
                }
                if !incomplete {
                    fetched.push((entry.number, pk));
                    uidls.insert(pk, entry.uidl.clone());
                }
            }
            // The disk is full, or the database cannot be written: nothing the
            // message can help, and no other would fare better.
            Ok(Err(e)) if is_about_the_computer(&e) => {
                failure = Some(e);
                break;
            }
            // This message would not store; the next one may. Keep going.
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot store a POP3 message");
                give_up_later(db, &account.id, &entry.uidl, FAILURE).await;
                failure = Some(e);
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
        if !progress(inbox, done + 1, total) {
            // Leave the rest, and the server's mail, to whoever comes next.
            session.quit().await;
            return Ok(Pass {
                inbox,
                stored,
                more: true,
                initial_done,
                removed: 0,
                done: dealt_with,
            });
        }
    }
    // Say in the inbox what was given up on. Whatever the server answers,
    // each is mentioned once; an error only ends the use of this connection.
    let mut in_step = failure.is_none();
    for entry in listing.iter().filter(|l| notices.contains(&l.uidl)) {
        if !in_step {
            break;
        }
        let headers = session.top(entry.number).await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "cannot read the headers of a POP3 message");
            in_step = false;
            None
        });
        let notice = not_received_notice(headers.as_deref(), &account.email, &locale);
        let (account_id, uidl) = (account.id.clone(), entry.uidl.clone());
        let data_dir = data_dir.to_path_buf();
        let outcome = db
            .call(move |conn| {
                let pk = match local_store::store_raw(
                    conn,
                    &data_dir,
                    &account_id,
                    inbox,
                    &notice,
                    false,
                ) {
                    Ok(pk) => pk,
                    Err(e) => return Ok(Err(e)),
                };
                conn.execute(
                    "UPDATE pop3_seen SET notice_due = 0 WHERE account_id = ?1 AND uidl = ?2",
                    rusqlite::params![account_id, uidl],
                )?;
                Ok(Ok(pk))
            })
            .await;
        match outcome {
            Ok(Ok(pk)) => stored.extend(pk),
            Ok(Err(e)) | Err(e) => {
                tracing::warn!(error = %e, "cannot note a message that was not received")
            }
        }
    }
    let gone = keep_what_was_taken(db, &account.id, uidls).await;
    fetched.retain(|(_, pk)| !gone.contains(pk));
    // Mail kept on the server for the days the user chose goes now. Only
    // after a clean pass: after a failure the connection may be out of step.
    // The server removes it at QUIT, and the next pass forgets its id as stale.
    let mut removed = Vec::new();
    if in_step {
        if !keep_none {
            fetched.clear();
        }
        let old = expired_numbers(db, &account.id, &listing, &expired).await;
        for number in on_disk(db, old, fetched).await {
            if let Err(e) = session.dele(number).await {
                tracing::warn!(error = %e, "POP3 server refused to delete a message");
                break;
            }
            removed.push(number);
        }
    }
    let done = session.quit().await;
    if let Some(e) = failure {
        return Err(partial(stored, e));
    }

    // The next message may come under one of these, before the server is seen
    // without it. (A longer one is not used twice, and some servers keep what
    // they said they removed.)
    let free: Vec<String> = listing
        .iter()
        .filter(|l| done && removed.contains(&l.number) && may_be_used_again(&l.uidl))
        .map(|l| l.uidl.clone())
        .collect();
    let removed = removed.len();
    let account_id = account.id.clone();
    let finished = !more;
    let cleanup = db
        .call(move |conn| {
            let tx = conn.transaction()?;
            forget_stale(&tx, &account_id, &listing, &stale)?;
            for id in &free {
                tx.execute(
                    "DELETE FROM pop3_seen WHERE account_id = ?1 AND uidl = ?2",
                    [&account_id, id],
                )?;
            }
            if finished {
                tx.execute(
                    "UPDATE folders SET backfill_done = 1 WHERE id = ?1",
                    rusqlite::params![inbox],
                )?;
            }
            tx.commit()
        })
        .await;
    if let Err(e) = cleanup {
        return Err(partial(stored, e));
    }
    Ok(Pass {
        inbox,
        stored,
        more,
        initial_done,
        removed,
        done: dealt_with,
    })
}

/// Done once the engine is told to stop.
async fn raised(stopping: &std::sync::atomic::AtomicBool) {
    while !stopping.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

impl Engine {
    fn emit_status(&self, state: &str, error: Option<&SkimError>) {
        let _ = self.app.emit(
            "sync:status",
            json!({
                "accountId": self.account.id,
                "state": state,
                "message": error.map(ToString::to_string),
                "reason": error.map(sign_in::reason),
            }),
        );
    }

    async fn refresh_account(&mut self) {
        let id = self.account.id.clone();
        if let Ok(Some(fresh)) = self.db.call(move |conn| db_accounts::get(conn, &id)).await {
            self.account = fresh;
        }
    }

    /// The stored password, or for an OAuth account a fresh access token.
    async fn credentials(&mut self) -> Result<imap_client::Credentials> {
        use crate::mail::sync::{resolve_credentials, still_ours};
        let creds = resolve_credentials(&self.account, &mut self.oauth_token).await?;
        still_ours(&self.stopping, creds)
    }

    async fn download(&mut self) -> Result<Pass> {
        sign_in::may_try(&self.account.id, Way::In)?;
        let credentials = match self.credentials().await {
            Err(e) if e.code() == "oauth_expired" => {
                return sign_in::noted(&self.account.id, Way::In, Err(e));
            }
            other => other?,
        };
        let app = self.app.clone();
        let stopping = self.stopping.clone();
        let hurry = self.hurry.clone();
        let pass = download_pass(
            &self.db,
            &self.data_dir,
            &self.account,
            &credentials,
            BATCH,
            |inbox, done, total| {
                let _ = app.emit(
                    "sync:progress",
                    json!({ "folderId": inbox, "done": done, "total": total }),
                );
                // A letter to send goes between two messages, and the rest of
                // the download after it.
                !stopping.load(Ordering::Relaxed) && !hurry.load(Ordering::Relaxed)
            },
        )
        .await;
        // What was stored is real and should show up now, even when the pass
        // then failed part-way.
        let (inbox, stored, initial_done) = match &pass {
            Ok(p) => (p.inbox, p.stored.as_slice(), p.initial_done),
            Err(partial) => (
                partial.inbox,
                partial.stored.as_slice(),
                partial.initial_done,
            ),
        };
        if !stored.is_empty() {
            let _ = self.app.emit("mail:updated", json!({ "folderId": inbox }));
        }
        // Mail that was already in the maildrop when the account was added is
        // history, not news: only arrivals after the first full download toast.
        if initial_done && !stored.is_empty() {
            let _ = self.app.emit("mail:new", json!({ "count": stored.len() }));
            crate::notify::notify_new_mail(&self.app, &self.db, stored).await;
        }
        let pass = pass.map_err(|partial| partial.error);
        sign_in::noted(&self.account.id, Way::In, pass)
    }

    /// One pass. Returns whether another should follow straight away.
    async fn run_sync(&mut self) -> bool {
        let _turn = crate::mail::turn(&self.account.id).await;
        if self.stopping.load(Ordering::Relaxed) {
            return false;
        }
        self.emit_status("syncing", None);
        // The server may be a slow one, and be just what the user is changing.
        let stopping = self.stopping.clone();
        let pass = tokio::select! {
            pass = self.download() => Some(pass),
            () = raised(&stopping) => None,
        };
        let Some(pass) = pass else {
            let _ = self.app.emit("mail:updated", json!({}));
            return false;
        };
        let again = match pass {
            Ok(pass) => {
                self.emit_status("idle", None);
                // `done` guards against spinning on a maildrop whose entries
                // can never be stored: no progress, no immediate retry.
                pass.more && pass.done > 0
            }
            Err(e) => {
                tracing::warn!(error = %e, "POP3 sync failed");
                self.emit_status("error", Some(&e));
                crate::notify::notify_signed_out(&self.app, &self.db, &self.account).await;
                false
            }
        };
        crate::badge::refresh(&self.app).await;
        again
    }

    // ---- offline op queue ----------------------------------------------

    async fn drain_ops(&mut self) {
        let _turn = crate::mail::turn(&self.account.id).await;
        self.hurry.store(false, Ordering::SeqCst);
        // The server mail goes out through could not be reached: whatever
        // needs it waits for the next drain, and only that.
        let mut held_up = false;
        // The same for what is about the mailbox: it keeps its order, so none
        // of it may pass one that failed.
        let mut stuck = false;
        while !self.stopping.load(Ordering::Relaxed) {
            let account_id = self.account.id.clone();
            let next = match self
                .db
                .call(move |conn| bodies::next_op(conn, &account_id, held_up, stuck))
                .await
            {
                Ok(v) => v,
                Err(_) => break,
            };
            let Some((op_id, kind, payload, attempts)) = next else {
                break;
            };
            self.refresh_account().await;

            let parsed: serde_json::Value = match serde_json::from_str(&payload) {
                Ok(v) => v,
                Err(_) => {
                    if self
                        .finish_op(op_id, Err("unreadable".into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            let outgoing = bodies::is_outgoing(&kind);
            if outgoing && sign_in::may_try(&self.account.id, Way::Out).is_err() {
                held_up = true;
                continue;
            }
            let mut done = self.execute_op(&kind, &parsed).await;
            if outgoing {
                done = sign_in::noted(&self.account.id, Way::Out, done);
            }
            match done {
                Ok(()) => {
                    // Still in the queue, it would come up again without end.
                    if self.finish_op(op_id, Ok(())).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(op = %kind, error = %e, "op failed");
                    held_up |= outgoing && bodies::is_about_the_server(e.code());
                    if outgoing {
                        let e = SkimError::other(e.code(), e.to_string());
                        let _ = self
                            .db
                            .call(move |conn| bodies::note_held_up(conn, op_id, &e))
                            .await;
                        let _ = self.app.emit("drafts:updated", json!({}));
                    }
                    let Some(allowed) = bodies::allowed_failures(&kind, e.code()) else {
                        // Transient — leave it queued and retry on the next drain.
                        stuck |= !outgoing;
                        if e.code() == sent::SETTLING && !self.settle_later(op_id, &parsed).await {
                            break;
                        }
                        continue;
                    };
                    if attempts + 1 >= allowed {
                        let given_up = self.finish_op(op_id, Err(bodies::last_words(&e)));
                        if given_up.await.is_err() {
                            break;
                        }
                        crate::append_log(
                            "skim-ops.log",
                            &format!("{kind} given up on ({}): {e}", e.code()),
                        );
                        let _ = self.app.emit(
                            "ops:failed",
                            json!({
                            "kind": kind,
                            "message": e.to_string(),
                            "subject": parsed["subject"],
                            }),
                        );
                    } else {
                        let counted = self
                            .db
                            .call(move |conn| bodies::count_failure(conn, op_id))
                            .await;
                        // Uncounted, it would be tried again without end.
                        if counted.is_err() {
                            break;
                        }
                        // A copy to file waits by itself, and out of the way.
                        stuck |= !outgoing && kind != sent::FILE_SENT;
                    }
                }
            }
        }
    }

    /// A letter is out, and could not be settled: in a minute, so that those
    /// behind it get their turn. An answer to an invitation from before 1.0.73
    /// cannot be told from a new one; going out once is enough. Returns whether
    /// that is written down: without it, it would come up again at once.
    async fn settle_later(&self, op_id: i64, payload: &serde_json::Value) -> bool {
        if payload["messageId"].is_null() {
            return self.finish_op(op_id, Ok(())).await.is_ok();
        }
        self.db
            .call(move |conn| bodies::count_failure(conn, op_id))
            .await
            .is_ok()
    }

    /// Take an op off the queue, or with `Err` give up on it for good.
    async fn finish_op(&self, op_id: i64, outcome: std::result::Result<(), String>) -> Result<()> {
        self.db
            .call(move |conn| match outcome {
                Ok(()) => conn
                    .execute(
                        "DELETE FROM pending_ops WHERE id = ?1",
                        rusqlite::params![op_id],
                    )
                    .map(|_| ()),
                Err(error) => crate::db::bodies::fail_op(conn, op_id, &error),
            })
            .await
    }

    async fn execute_op(&mut self, kind: &str, payload: &serde_json::Value) -> Result<()> {
        match kind {
            "send" => self.execute_send(payload).await,
            "save_draft" => self.execute_save_draft(payload).await,
            sent::FILE_SENT => self.execute_file_sent(payload).await,
            "rsvp" => self.execute_rsvp(payload).await,
            "unsubscribe" => self.execute_unsubscribe(payload).await,
            // Fork: a read receipt the user agreed to. Not filed under Sent:
            // it is a notice, not a letter.
            "receipt" => match smtp::read_receipt_from_payload(&self.account, payload)? {
                Some(raw) => self.smtp_send(&raw).await,
                None => Ok(()),
            },
            // Everything else is an instruction for a server-side mailbox —
            // flags, folders. POP3 has none: the command layer
            // has already applied the change locally, and that is all of it.
            _ => Ok(()),
        }
    }

    async fn smtp_send(&mut self, raw: &[u8]) -> Result<()> {
        let creds = self.credentials().await?;
        smtp::send(&self.account, &creds, raw).await
    }

    /// The server took a message: see [`sent`].
    async fn went_out(
        &self,
        raw: Vec<u8>,
        copy: Option<std::path::PathBuf>,
        draft: Option<crate::db::drafts::Draft>,
    ) -> Result<()> {
        let account_id = self.account.id.clone();
        let data_dir = self.data_dir.clone();
        let left = self
            .db
            .call(move |conn| {
                let left = match &draft {
                    Some(draft) => local_store::remove_draft_copy(conn, &data_dir, draft.id)?,
                    None => None,
                };
                sent::went_out(
                    conn,
                    &account_id,
                    &raw,
                    copy.as_deref(),
                    false,
                    draft.as_ref(),
                    None,
                )?;
                Ok(left)
            })
            .await
            .map_err(|e| SkimError::other(sent::SETTLING, e.to_string()))?;
        if let Some(folder) = left {
            let _ = self.app.emit("mail:updated", json!({ "folderId": folder }));
        }
        Ok(())
    }

    /// Put the copy of a sent message in the local Sent folder.
    async fn execute_file_sent(&self, payload: &serde_json::Value) -> Result<()> {
        let Some(copy) = sent::copy_of(payload)? else {
            return Ok(());
        };
        let account_id = self.account.id.clone();
        let data_dir = self.data_dir.clone();
        let folder = self
            .db
            .call(move |conn| {
                local_store::ensure_folders(conn, &account_id)?;
                let Some(folder) = local_store::folder_by_role(conn, &account_id, "sent")? else {
                    return Ok(Ok(None));
                };
                let stored =
                    local_store::store_raw(conn, &data_dir, &account_id, folder, &copy.raw, true);
                let stored = match stored {
                    Ok(pk) => pk,
                    Err(e) => return Ok(Err(e)),
                };
                // A file a virus scanner will not have: what was sent stays
                // in the `sent` folder for as long as [`sent::sweep`] lets it.
                if stored.is_some_and(|pk| bodies::has_unwritten_files(conn, pk).unwrap_or(true)) {
                    crate::append_log("skim-ops.log", "a sent file could not be written");
                } else {
                    copy.filed();
                }
                Ok(Ok(Some(folder)))
            })
            .await??;
        if let Some(folder) = folder {
            let _ = self.app.emit("mail:updated", json!({ "folderId": folder }));
        }
        Ok(())
    }

    async fn execute_send(&mut self, payload: &serde_json::Value) -> Result<()> {
        let Some(draft_id) = payload["draftId"].as_i64() else {
            return Ok(());
        };
        let draft = self
            .db
            .call(move |conn| crate::db::drafts::get(conn, draft_id))
            .await?;
        let Some(draft) = draft else {
            return Ok(()); // already sent or discarded
        };
        let (mut refs, attachments, inline) = self.parts(&draft).await?;
        // Fork: "ask for a read receipt", ticked on this draft.
        refs.receipt = self
            .db
            .call(move |conn| crate::db::receipts::draft_receipt(conn, draft_id))
            .await
            .unwrap_or(false);
        let raw = smtp::build_message(
            &self.account,
            &draft,
            &refs,
            &attachments,
            &inline,
            payload["messageId"].as_str(),
            false,
        )?;
        let (dir, id) = (self.data_dir.clone(), payload["messageId"].as_str());
        let copy = sent::once(&dir, &raw, id, self.smtp_send(&raw)).await?;
        self.went_out(raw, copy, Some(draft)).await?;
        let _ = self.app.emit("drafts:updated", json!({}));
        let _ = self.app.emit("mail:sent", json!({ "draftId": draft_id }));
        Ok(())
    }

    /// What a draft is sent or put away with besides its own text: its place
    /// in the conversation, the original it quotes, its files and its images.
    #[allow(clippy::type_complexity)]
    async fn parts(
        &self,
        draft: &crate::db::drafts::Draft,
    ) -> Result<(
        smtp::OutgoingRefs,
        Vec<(String, String, Vec<u8>)>,
        Vec<crate::db::draft_attachments::InlineImage>,
    )> {
        let mut refs = self.outgoing_refs(draft.id).await?;
        let draft_id = draft.id;
        // Fork: the original this reply or forward quotes with its formatting.
        refs.quote = self
            .db
            .call(move |conn| crate::db::drafts::quote(conn, draft_id))
            .await?;
        let attachments = self
            .db
            .call(move |conn| crate::db::draft_attachments::load_for_send(conn, draft_id))
            .await?;
        let inline = self
            .db
            .call(move |conn| crate::db::draft_attachments::load_inline(conn, draft_id))
            .await?;
        Ok((refs, attachments, inline))
    }

    /// Put a saved draft in the local Drafts folder, where it can be opened
    /// again. POP3 has no such folder on the server, so this one is all.
    async fn execute_save_draft(&mut self, payload: &serde_json::Value) -> Result<()> {
        let Some(draft_id) = payload["draftId"].as_i64() else {
            return Ok(());
        };
        let (draft, message_id) = self
            .db
            .call(move |conn| {
                let coords = crate::db::drafts::origin_coords(conn, draft_id)?;
                Ok((
                    crate::db::drafts::get(conn, draft_id)?,
                    coords.and_then(|(_, id)| id),
                ))
            })
            .await?;
        let Some(draft) = draft else {
            return Ok(()); // sent or discarded meanwhile
        };
        let (refs, attachments, inline) = self.parts(&draft).await?;
        let raw = smtp::build_message(
            &self.account,
            &draft,
            &refs,
            &attachments,
            &inline,
            message_id.as_deref(),
            true,
        )?;
        let data_dir = self.data_dir.clone();
        let folder = self
            .db
            .call(move |conn| Ok(local_store::save_draft(conn, &data_dir, &draft, &raw)))
            .await??;
        let _ = self.app.emit("folders:updated", json!({}));
        let _ = self.app.emit("mail:updated", json!({ "folderId": folder }));
        Ok(())
    }

    /// In-Reply-To/References for an outgoing reply, from its local parent.
    async fn outgoing_refs(&self, draft_id: i64) -> Result<smtp::OutgoingRefs> {
        let (in_reply_to, references) = self
            .db
            .call(move |conn| crate::db::drafts::thread_headers(conn, draft_id))
            .await?;
        Ok(smtp::OutgoingRefs {
            in_reply_to,
            references,
            ..Default::default()
        })
    }

    async fn execute_rsvp(&mut self, payload: &serde_json::Value) -> Result<()> {
        let to = payload["to"].as_str().unwrap_or_default();
        let subject = payload["subject"].as_str().unwrap_or_default();
        let text_body = payload["textBody"].as_str().unwrap_or_default();
        let ics = payload["ics"].as_str().unwrap_or_default();
        if to.is_empty() || ics.is_empty() {
            return Ok(());
        }
        let id = payload["messageId"].as_str();
        let raw = smtp::build_calendar_reply(&self.account, to, subject, text_body, ics, id)?;
        let dir = self.data_dir.clone();
        let copy = sent::once(&dir, &raw, id, self.smtp_send(&raw)).await?;
        self.went_out(raw, copy, None).await
    }

    async fn execute_unsubscribe(&mut self, payload: &serde_json::Value) -> Result<()> {
        match payload["method"].as_str() {
            Some("post") => {
                let url = payload["url"].as_str().unwrap_or_default();
                if url.is_empty() {
                    return Ok(());
                }
                // Same SSRF boundary as the IMAP engine: the URL comes from the
                // sender, so https only, public addresses only, pinned.
                let (target, addrs) = crate::net::vet_public_url(url, true, "unsubscribe").await?;
                let host = target.host_str().unwrap_or_default().to_string();
                let client = crate::net::http_builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(std::time::Duration::from_secs(30))
                    .resolve_to_addrs(&host, &addrs)
                    .build()
                    .map_err(|e| SkimError::other("unsubscribe", e.to_string()))?;
                let resp = client
                    .post(target)
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body("List-Unsubscribe=One-Click")
                    .send()
                    .await
                    .map_err(|e| SkimError::other("unsubscribe", e.to_string()))?;
                if !resp.status().is_success() {
                    return Err(SkimError::other(
                        "unsubscribe",
                        format!("list server returned {}", resp.status()),
                    ));
                }
                Ok(())
            }
            Some("mail") => {
                let to = payload["to"].as_str().unwrap_or_default();
                let subject = payload["subject"].as_str().unwrap_or("unsubscribe");
                if to.is_empty() {
                    return Ok(());
                }
                let raw = smtp::build_unsubscribe_mail(&self.account, to, subject)?;
                self.smtp_send(&raw).await
            }
            _ => Ok(()),
        }
    }
}

/// Start the engine for a POP3 account. Mirrors `sync::spawn`.
pub fn spawn(app: AppHandle, db: Db, account: Account, data_dir: PathBuf) -> SyncHandle {
    let (tx, mut rx) = mpsc::unbounded_channel::<SyncCommand>();
    let (fetch_tx, mut fetch_rx) = mpsc::unbounded_channel::<SyncCommand>();
    let handle = SyncHandle {
        tx: tx.clone(),
        fetch_tx,
        stopping: Default::default(),
        hurry: Default::default(),
    };
    let stopping = handle.stopping.clone();
    let hurry = handle.hurry.clone();

    // Bodies are stored with the message at download time, so there is never
    // anything to fetch on a click — just answer, so the caller doesn't wait.
    tauri::async_runtime::spawn(async move {
        while let Some(cmd) = fetch_rx.recv().await {
            match cmd {
                SyncCommand::Stop => break,
                SyncCommand::FetchBody { respond, .. } => {
                    let _ = respond.send(Ok(()));
                }
                _ => {}
            }
        }
    });

    tauri::async_runtime::spawn(async move {
        let mut engine = Engine {
            app,
            db,
            account,
            data_dir,
            oauth_token: None,
            stopping,
            hurry,
        };
        // Folders first, so a brand-new account has a sidebar before (and even
        // without) its first successful login.
        let account_id = engine.account.id.clone();
        let data_dir = engine.data_dir.clone();
        let _ = engine
            .db
            .call(move |conn| {
                ensure_schema(conn)?;
                local_store::ensure_folders(conn, &account_id)?;
                local_store::remove_ghosts(conn, &data_dir, &account_id)
            })
            .await;
        let _ = engine.app.emit("folders:updated", json!({}));

        let mut poll = tokio::time::interval(POLL_INTERVAL);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let sync = tokio::select! {
                cmd = rx.recv() => match cmd {
                    None | Some(SyncCommand::Stop) => break,
                    Some(SyncCommand::SyncAll) | Some(SyncCommand::SyncInbox) => true,
                    Some(SyncCommand::RunOps) => {
                        engine.drain_ops().await;
                        false
                    }
                    Some(_) => false,
                },
                _ = poll.tick() => true,
            };
            if sync {
                engine.drain_ops().await;
                if engine.run_sync().await {
                    // More of the first download is waiting. Queued behind
                    // whatever else arrived meanwhile, so a send or a stop
                    // is handled between two batches.
                    let _ = tx.send(SyncCommand::SyncAll);
                }
                // Fork: a reply may just have come in — only then say that a
                // reminder is still unanswered.
                crate::notify::notify_due_follow_ups(&engine.app, &engine.db).await;
            }
        }
    });

    handle
}

#[cfg(test)]
mod tests {
    use super::*;
    use pop3_client::Listing;

    fn listing(entries: &[(u32, &str)]) -> Vec<Listing> {
        entries
            .iter()
            .map(|(number, uidl)| Listing {
                number: *number,
                uidl: (*uidl).to_string(),
            })
            .collect()
    }

    fn seen(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn only_unseen_mail_is_downloaded() {
        let (batch, more) = plan_batch(
            &listing(&[(1, "a"), (2, "b"), (3, "c")]),
            &seen(&["a", "b"]),
            &HashMap::new(),
            10,
        );
        assert_eq!(batch, listing(&[(3, "c")]));
        assert!(!more);
    }

    #[test]
    fn the_newest_mail_comes_first() {
        let (batch, _) = plan_batch(
            &listing(&[(1, "a"), (2, "b"), (3, "c")]),
            &seen(&[]),
            &HashMap::new(),
            10,
        );
        let order: Vec<u32> = batch.iter().map(|l| l.number).collect();
        assert_eq!(order, [3, 2, 1]);
    }

    #[test]
    fn a_deep_maildrop_is_taken_a_batch_at_a_time() {
        let (batch, more) = plan_batch(
            &listing(&[(1, "a"), (2, "b"), (3, "c")]),
            &seen(&[]),
            &HashMap::new(),
            2,
        );
        assert_eq!(batch.len(), 2);
        assert!(more, "the rest waits for the next pass");
        assert_eq!(batch[0].number, 3);
    }

    #[test]
    fn nothing_new_means_nothing_to_do() {
        let (batch, more) = plan_batch(&listing(&[(1, "a")]), &seen(&["a"]), &HashMap::new(), 10);
        assert!(batch.is_empty());
        assert!(!more);
    }

    #[test]
    fn ids_the_server_dropped_are_forgotten() {
        let mut stale = stale_ids(&listing(&[(1, "b")]), &seen(&["a", "b", "c"]));
        stale.sort();
        assert_eq!(stale, ["a", "c"]);
    }

    #[test]
    fn a_message_that_keeps_failing_is_given_up_after_three_passes() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            ensure_schema(conn)?;
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            assert!(!note_failure(conn, "acc", "bad", FAILURE)?);
            assert!(!note_failure(conn, "acc", "bad", FAILURE)?);
            assert!(note_failure(conn, "acc", "bad", FAILURE)?);
            for _ in 0..9 {
                assert!(!note_failure(conn, "acc", "dropped", DROPPED)?);
            }
            assert!(note_failure(conn, "acc", "dropped", DROPPED)?);
            // A server that says no may be in trouble itself, for hours.
            for _ in 0..100 {
                assert!(!note_failure(conn, "acc", "refused", REFUSED)?);
            }
            conn.execute("UPDATE pop3_failed SET since = since - ?1", [PATIENCE])?;
            assert!(note_failure(conn, "acc", "refused", REFUSED)?);
            let seen: i64 = conn.query_row(
                "SELECT count(*) FROM pop3_seen WHERE uidl = 'bad'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(seen, 1);
            let pending: i64 =
                conn.query_row("SELECT count(*) FROM pop3_failed", [], |r| r.get(0))?;
            assert_eq!(pending, 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn mail_that_failed_before_comes_last() {
        let failed = HashMap::from([("d".to_string(), DROPPED * 2), ("c".to_string(), DROPPED)]);
        let maildrop = listing(&[(1, "a"), (2, "b"), (3, "c"), (4, "d")]);
        let (batch, _) = plan_batch(&maildrop, &seen(&[]), &failed, 10);
        assert_eq!(batch, listing(&[(2, "b"), (1, "a"), (3, "c"), (4, "d")]));
    }

    /// What the pretend server does with one message.
    #[derive(Clone, Copy, PartialEq)]
    enum Drop {
        Fine,
        HangsUp,
        /// Hangs up, and does not know TOP.
        HangsUpNoTop,
        /// Says no, and goes on.
        Refused,
        /// Says no, and hangs up.
        RefusedForGood,
    }

    /// A signed-in session on a maildrop. The ids are the message subjects;
    /// `deleted` collects what the server was told to remove.
    fn session(
        maildrop: &[(&'static str, Drop)],
        deleted: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> pop3_client::Pop3<tokio::io::DuplexStream> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (maildrop, deleted) = (maildrop.to_vec(), deleted.clone());
        tokio::spawn(async move {
            let mut io = BufReader::new(server);
            let mut line = String::new();
            while matches!(io.read_line(&mut line).await, Ok(n) if n > 0) {
                let words: Vec<String> = line.split_whitespace().map(String::from).collect();
                line.clear();
                let entry = words
                    .get(1)
                    .and_then(|n| n.parse::<usize>().ok())
                    .map(|n| maildrop[n - 1]);
                let headers = |id: &str| {
                    format!(
                        "From: Kiya <kiya@example.com>\r\nDate: Mon, 7 Dec 2026 09:00:00 +0700\r\n\
                         Message-ID: <{id}@example.com>\r\nSubject: {id}\r\n\
                         Disposition-Notification-To: kiya@example.com\r\n\r\n"
                    )
                };
                let reply = match (words[0].as_str(), entry) {
                    ("UIDL", _) => {
                        let list: String = maildrop
                            .iter()
                            .enumerate()
                            .map(|(i, (id, _))| format!("{} {id}\r\n", i + 1))
                            .collect();
                        format!("+OK\r\n{list}.\r\n")
                    }
                    ("RETR", Some((id, Drop::Fine))) => {
                        format!("+OK\r\n{}Hello\r\n.\r\n", headers(id))
                    }
                    ("RETR", Some((_, Drop::Refused))) => "-ERR infected\r\n".into(),
                    ("RETR", Some((_, Drop::RefusedForGood))) => {
                        let _ = io.write_all(b"-ERR infected\r\n").await;
                        return;
                    }
                    ("RETR", Some((id, _))) => {
                        let _ = io
                            .write_all(format!("+OK\r\n{}", headers(id)).as_bytes())
                            .await;
                        return;
                    }
                    ("TOP", Some((_, Drop::HangsUpNoTop))) => "-ERR what?\r\n".into(),
                    ("TOP", Some((id, _))) => format!("+OK\r\n{}.\r\n", headers(id)),
                    ("DELE", Some((id, _))) => {
                        deleted.lock().unwrap().push(id.to_string());
                        "+OK\r\n".into()
                    }
                    _ => "+OK\r\n".into(),
                };
                if io.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
            }
        });
        pop3_client::Pop3::new(client)
    }

    fn mailbox() -> (Db, Account) {
        let db = Db::open_in_memory().unwrap();
        let account = db
            .with(|conn| {
                ensure_schema(conn)?;
                conn.execute(
                    "INSERT INTO accounts (id, email, provider, imap_host, imap_port, smtp_host, created_at)
                     VALUES ('acc', 'me@example.com', 'pop3', 'pop.example.com', 995, 'smtp.example.com', 0)",
                    [],
                )?;
                db_accounts::get(conn, "acc")
            })
            .unwrap()
            .unwrap();
        (db, account)
    }

    #[tokio::test]
    async fn mail_numbered_anew_is_not_downloaded_twice() {
        let (db, account) = mailbox();
        let dir = std::env::temp_dir().join(format!("skim-renumber-{}", std::process::id()));
        let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let maildrop = [
            ("one", Drop::Fine),
            ("two", Drop::Fine),
            ("three", Drop::Fine),
        ];
        let run = |stop_after: usize| {
            let (db, dir, account) = (db.clone(), dir.clone(), account.clone());
            let session = session(&maildrop, &deleted);
            async move {
                let state = local_state(&db, "acc").await.unwrap();
                signed_in_pass(&db, &dir, &account, session, state, 50, |_, done, _| {
                    done < stop_after
                })
                .await
                .unwrap()
            }
        };
        // Told to stop after the first: it stops there, and says there is more.
        let pass = run(1).await;
        assert_eq!((pass.stored.len(), pass.more), (1, true));
        let pass = run(99).await;
        assert_eq!((pass.stored.len(), pass.more), (2, false));

        // Another address, and ids too short to tell by whether the mailbox is
        // the same: they are forgotten, and the mail is known by itself.
        let renamed = Account {
            imap_host: "mail.example.com".into(),
            ..account.clone()
        };
        db.with(|conn| db_accounts::update_servers(conn, &renamed))
            .unwrap();
        assert!(local_state(&db, "acc").await.unwrap().moved);
        let pass = run(99).await;
        assert!(pass.stored.is_empty(), "all of it is here");
        assert_eq!(pass.done, 3, "which is progress");
        assert!(!local_state(&db, "acc").await.unwrap().moved);
        let state = local_state(&db, "acc").await.unwrap();
        assert_eq!(state.seen.len(), 3);
        // Saving the same settings forgets nothing.
        db.with(|conn| db_accounts::update_servers(conn, &renamed))
            .unwrap();
        assert_eq!(local_state(&db, "acc").await.unwrap().seen.len(), 3);
        assert!(deleted.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_new_address_does_not_bring_deleted_mail_back() {
        let (db, account) = mailbox();
        let dir = std::env::temp_dir().join(format!("skim-moved-{}", uuid::Uuid::new_v4()));
        let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let ids = ["0000000165a1f2c3", "0000000265a1f2c3", "0000000365a1f2c3"];
        let run = |ids: [&'static str; 3]| {
            let (db, dir, account) = (db.clone(), dir.clone(), account.clone());
            let session = session(&ids.map(|id| (id, Drop::Fine)), &deleted);
            async move {
                let state = local_state(&db, "acc").await.unwrap();
                signed_in_pass(&db, &dir, &account, session, state, 50, |_, _, _| true)
                    .await
                    .unwrap()
                    .stored
                    .len()
            }
        };
        let change = |port: u16, host: &str, user: &str| {
            let to = Account {
                imap_host: host.into(),
                imap_port: port,
                imap_user: Some(user.into()),
                ..account.clone()
            };
            db.with(|conn| db_accounts::update_servers(conn, &to))
                .unwrap();
        };
        assert_eq!(run(ids).await, 3);
        db.with(|conn| conn.execute("DELETE FROM messages", []))
            .unwrap();
        for (port, host, user) in [
            (110, "pop.example.com", "me@example.com"),
            (995, "mail.example.com", "me@example.com"),
            (995, "mail.example.com", "me"),
        ] {
            change(port, host, user);
            assert_eq!(run(ids).await, 0, "{host}:{port} {user}");
        }
        // Most of what it lists is new, and only one is known.
        change(995, "pop2.example.com", "me");
        assert_eq!(
            run([ids[0], "0000000465a1f2c3", "0000000565a1f2c3"]).await,
            2
        );
        // Another mailbox there, and another person's.
        change(995, "other.example.com", "me");
        let others = ["00000001700000aa", "00000002700000aa", "00000003700000aa"];
        assert_eq!(run(others).await, 3);
        change(995, "other.example.com", "ann");
        assert!(local_state(&db, "acc").await.unwrap().seen.is_empty());
        assert!(deleted.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_disk_is_not_the_messages_fault() {
        let sqlite = |code| {
            SkimError::Db(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        assert!(is_about_the_computer(&sqlite(rusqlite::ffi::SQLITE_FULL)));
        assert!(is_about_the_computer(&sqlite(rusqlite::ffi::SQLITE_BUSY)));
        assert!(is_about_the_computer(
            &std::io::Error::other("no space").into()
        ));
        assert!(!is_about_the_computer(&sqlite(
            rusqlite::ffi::SQLITE_TOOBIG
        )));
        assert!(!is_about_the_computer(&SkimError::other("mail", "odd")));
    }

    #[tokio::test]
    async fn one_engine_has_an_account_at_a_time() {
        let first = crate::mail::turn("turn-test").await;
        let _other = crate::mail::turn("turn-test-2").await;
        let wait = std::time::Duration::from_millis(50);
        let second = tokio::time::timeout(wait, crate::mail::turn("turn-test"));
        assert!(second.await.is_err(), "it waits");
        drop(first);
        let _second = crate::mail::turn("turn-test").await;
    }

    #[tokio::test]
    async fn a_message_that_breaks_every_pass_blocks_nothing_and_is_mentioned() {
        let db = Db::open_in_memory().unwrap();
        let account = db
            .with(|conn| {
                ensure_schema(conn)?;
                conn.execute(
                    "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                     VALUES ('acc', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                    [],
                )?;
                conn.execute("INSERT INTO settings (key, value) VALUES ('locale', 'zh-TW')", [])?;
                set_keep_days(conn, "acc", Some(0))?;
                db_accounts::get(conn, "acc")
            })
            .unwrap()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("skim-pop3-{}", std::process::id()));
        let deleted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        // Newest last; the newest two break the connection.
        let maildrop = [
            ("old", Drop::Fine),
            ("new", Drop::Fine),
            ("big", Drop::HangsUp),
            ("bigger", Drop::HangsUpNoTop),
        ];
        let subjects = |db: &Db| -> Vec<String> {
            db.with(|conn| {
                conn.prepare("SELECT subject FROM messages ORDER BY id")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .unwrap()
        };
        let mut passes = 0;
        loop {
            passes += 1;
            assert!(passes < 40, "never settles");
            let state = local_state(&db, "acc").await.unwrap();
            let session = session(&maildrop, &deleted);
            let pass =
                signed_in_pass(&db, &dir, &account, session, state, 50, |_, _, _| true).await;
            if passes == 3 {
                assert_eq!(subjects(&db), ["new", "old"], "the rest is here at once");
            }
            match pass {
                Err(partial) => assert_eq!(partial.error.code(), "network"),
                Ok(pass) => {
                    assert_eq!(pass.stored.len(), 2, "both notices count as new mail");
                    break;
                }
            }
        }
        assert_eq!(passes, 2 * GIVE_UP_AT / DROPPED + 1);
        let mut all = subjects(&db);
        all.sort();
        assert_eq!(all, ["[沒收下來]", "[沒收下來] big", "new", "old"]);
        db.with(|conn| {
            let (from, message_id, body): (String, Option<String>, String) = conn.query_row(
                "SELECT m.from_addr, m.message_id, b.body_text FROM messages m
                 JOIN message_bodies b ON b.message_id = m.id WHERE m.subject LIKE '% big'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(from, "kiya@example.com");
            assert_eq!(message_id, None);
            assert!(body.contains("網頁信箱"), "{body}");
            let from: String = conn.query_row(
                "SELECT from_addr FROM messages WHERE subject = '[沒收下來]'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(from, "me@example.com");
            Ok(())
        })
        .unwrap();

        // What those passes could not see safely to the disk stays a while.
        let state = local_state(&db, "acc").await.unwrap();
        assert!(state.expired.is_empty());
        db.with(|conn| conn.execute("UPDATE pop3_seen SET seen_at = seen_at - 600", []))
            .unwrap();
        // Nothing more to say, and "don't keep" never touches either.
        deleted.lock().unwrap().clear();
        let state = local_state(&db, "acc").await.unwrap();
        let session = session(&maildrop, &deleted);
        let pass = signed_in_pass(&db, &dir, &account, session, state, 50, |_, _, _| true)
            .await
            .unwrap();
        assert!(pass.stored.is_empty());
        let mut gone = deleted.lock().unwrap().clone();
        gone.sort();
        assert_eq!(gone, ["new", "old"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn what_a_virus_scanner_takes_away_stays_on_the_server() {
        let (db, _) = mailbox();
        let dir = std::env::temp_dir().join(format!("skim-taken-{}", uuid::Uuid::new_v4()));
        let raw =
            b"From: a@x.com\r\nSubject: File\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
            Content-Disposition: attachment\r\n\r\nA\r\n";
        let pks = db
            .with(|conn| {
                ensure_schema(conn)?;
                local_store::ensure_folders(conn, "acc")?;
                let inbox = local_store::folder_by_role(conn, "acc", "inbox")?.unwrap();
                for uidl in ["whole", "robbed"] {
                    conn.execute(
                        "INSERT INTO pop3_seen (account_id, uidl, seen_at) VALUES ('acc', ?1, 0)",
                        [uidl],
                    )?;
                }
                set_keep_days(conn, "acc", Some(7))?;
                let mut store = || local_store::store_raw(conn, &dir, "acc", inbox, raw, false);
                Ok([store().unwrap().unwrap(), store().unwrap().unwrap()])
            })
            .unwrap();
        std::fs::remove_dir_all(dir.join("attachments").join(pks[1].to_string())).unwrap();
        let uidls = HashMap::from([(pks[0], "whole".into()), (pks[1], "robbed".into())]);
        let taken = keep_what_was_taken(&db, "acc", uidls).await;
        assert_eq!(taken, HashSet::from([pks[1]]));
        // Long past its days, and still not to be removed there.
        let expired = local_state(&db, "acc").await.unwrap().expired;
        assert_eq!(expired, HashSet::from(["whole".to_string()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_message_given_up_on_is_never_removed_from_the_server() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            ensure_schema(conn)?;
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            local_store::ensure_folders(conn, "acc")?;
            // One message downloaded, one that failed three passes in a row.
            conn.execute(
                "INSERT INTO pop3_seen (account_id, uidl, seen_at) VALUES ('acc', 'stored', ?1)",
                rusqlite::params![now_unix()],
            )?;
            while !note_failure(conn, "acc", "lost", FAILURE)? {}
            Ok(())
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let maildrop = listing(&[(1, "stored"), (2, "lost")]);
        let due = |db: &Db| {
            let state = rt.block_on(local_state(db, "acc")).unwrap();
            // Either way it is not fetched again.
            assert!(plan_batch(&maildrop, &state.seen, &HashMap::new(), 10)
                .0
                .is_empty());
            rt.block_on(expired_numbers(db, "acc", &maildrop, &state.expired))
        };
        // "Don't keep": what is stored here goes once it had the time to get to
        // the disk, the other stays.
        db.with(|conn| set_keep_days(conn, "acc", Some(0))).unwrap();
        assert!(due(&db).is_empty());
        db.with(|conn| conn.execute("UPDATE pop3_seen SET seen_at = seen_at - 600", []))
            .unwrap();
        assert_eq!(due(&db), [1]);
        // Kept for 14 days, and a month has gone by: still only the stored one.
        db.with(|conn| {
            set_keep_days(conn, "acc", Some(14))?;
            conn.execute("UPDATE pop3_seen SET seen_at = seen_at - 30 * 86400", [])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(due(&db), [1]);
    }

    #[tokio::test]
    async fn only_mail_past_its_kept_days_and_whole_leaves_the_server() {
        let (db, _) = mailbox();
        let here = std::env::temp_dir().join(format!("skim-due-{}", uuid::Uuid::new_v4()));
        std::fs::write(&here, b"x").unwrap();
        let (file, gone) = (
            here.to_string_lossy().into_owned(),
            here.with_extension("gone").to_string_lossy().into_owned(),
        );
        db.with(move |conn| {
            local_store::ensure_folders(conn, "acc")?;
            for (id, uidl, path) in [(1, "old", file), (2, "robbed", gone)] {
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_id, uid, date)
                     SELECT ?1, 'acc', id, ?1, 0 FROM folders WHERE role = 'inbox'",
                    [id],
                )?;
                conn.execute(
                    "INSERT INTO attachments (message_id, part_id, filename, cache_path)
                     VALUES (?1, '1', 'f', ?2)",
                    rusqlite::params![id, path],
                )?;
                conn.execute(
                    "INSERT INTO pop3_seen (account_id, uidl, seen_at, message)
                     VALUES ('acc', ?2, 0, ?1)",
                    rusqlite::params![id, uidl],
                )?;
            }
            // From before the message was written down.
            conn.execute_batch(
                "INSERT INTO pop3_seen (account_id, uidl, seen_at) VALUES ('acc', 'older', 0)",
            )
        })
        .unwrap();
        let maildrop = listing(&[(1, "old"), (2, "robbed"), (3, "fresh"), (4, "older")]);
        let expired = seen(&["old", "robbed", "older"]);
        let numbers = expired_numbers(&db, "acc", &maildrop, &expired).await;
        assert_eq!(numbers, [1, 4]);
        // The one a scanner took a file of is not asked about again.
        let state = local_state(&db, "acc").await.unwrap();
        assert!(state.seen.contains("robbed"));
        db.with(|conn| set_keep_days(conn, "acc", Some(0))).unwrap();
        let state = local_state(&db, "acc").await.unwrap();
        assert!(state.expired.contains("old") && !state.expired.contains("robbed"));
        assert!(expired_numbers(&db, "acc", &maildrop, &seen(&[]))
            .await
            .is_empty());
        let _ = std::fs::remove_file(here);
    }

    #[tokio::test]
    async fn nor_is_another_blamed_for_it() {
        for refused_first in [true, false] {
            let (db, account) = mailbox();
            let dir = std::env::temp_dir().join(format!("skim-blame-{}", uuid::Uuid::new_v4()));
            let mut maildrop = [("infected", Drop::RefusedForGood), ("fine", Drop::Fine)];
            if !refused_first {
                maildrop.reverse();
            }
            let mut stored = 0;
            for _ in 0..2 {
                let session = session(&maildrop, &Default::default());
                let state = local_state(&db, "acc").await.unwrap();
                let pass =
                    signed_in_pass(&db, &dir, &account, session, state, 50, |_, _, _| true).await;
                stored += match pass {
                    Ok(pass) => pass.stored.len(),
                    Err(partial) => partial.stored.len(),
                };
                let failed = local_state(&db, "acc").await.unwrap().failed;
                assert!(!failed.contains_key("fine"), "{failed:?}");
            }
            assert_eq!(stored, 1);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_message_the_server_refuses_holds_nothing_else_up() {
        let (db, account) = mailbox();
        let dir = std::env::temp_dir().join(format!("skim-refused-{}", uuid::Uuid::new_v4()));
        db.with(|conn| {
            set_keep_days(conn, "acc", Some(14))?;
            conn.execute_batch(
                "INSERT INTO pop3_seen (account_id, uidl, seen_at) VALUES ('acc', 'done', 0)",
            )
        })
        .unwrap();
        let deleted = Default::default();
        let maildrop = [
            ("infected", Drop::Refused),
            ("infected-too", Drop::Refused),
            ("fine", Drop::Fine),
            ("done", Drop::Fine),
        ];
        let session = session(&maildrop, &deleted);
        let state = local_state(&db, "acc").await.unwrap();
        let pass = signed_in_pass(&db, &dir, &account, session, state, 50, |_, _, _| true)
            .await
            .unwrap();
        assert_eq!((pass.stored.len(), pass.done, pass.more), (1, 1, false));
        // What is due on the server still goes.
        assert_eq!(*deleted.lock().unwrap(), ["done"]);
        // Kept with it, for the server forgets them.
        let stored = pass.stored[0];
        let headers = db.with(|conn| bodies::headers(conn, stored)).unwrap();
        assert!(headers.unwrap().contains("Subject: fine"));
        let state = local_state(&db, "acc").await.unwrap();
        assert!(state.initial_done);
        assert_eq!(state.failed.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn kept_days_decide_which_downloads_are_due() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            ensure_schema(conn)?;
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            local_store::ensure_folders(conn, "acc")?;
            let day = 86_400;
            for (uidl, age) in [("old", 20 * day), ("week", 7 * day), ("today", 0)] {
                conn.execute(
                    "INSERT INTO pop3_seen (account_id, uidl, seen_at) VALUES ('acc', ?1, ?2)",
                    rusqlite::params![uidl, now_unix() - age],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let due = |db: &Db| {
            let mut v: Vec<String> = rt
                .block_on(local_state(db, "acc"))
                .unwrap()
                .expired
                .into_iter()
                .collect();
            v.sort();
            v
        };
        // Never set: everything stays, as before this setting existed.
        assert!(due(&db).is_empty());
        db.with(|conn| set_keep_days(conn, "acc", Some(14)))
            .unwrap();
        assert_eq!(db.with(|conn| keep_days(conn, "acc")).unwrap(), Some(14));
        assert_eq!(due(&db), ["old"]);
        db.with(|conn| set_keep_days(conn, "acc", Some(7))).unwrap();
        assert_eq!(due(&db), ["old", "week"]);
        db.with(|conn| set_keep_days(conn, "acc", None)).unwrap();
        assert!(due(&db).is_empty());
    }

    #[test]
    fn an_upgrade_counts_old_downloads_from_now() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            // The table as it was before seen_at.
            conn.execute_batch(
                "CREATE TABLE pop3_seen (
                   account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
                   uidl       TEXT NOT NULL,
                   PRIMARY KEY (account_id, uidl)
                 ) WITHOUT ROWID;",
            )?;
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            conn.execute("INSERT INTO pop3_seen (account_id, uidl) VALUES ('acc', 'x')", [])?;
            ensure_schema(conn)?;
            let (at, given_up): (i64, bool) =
                conn.query_row("SELECT seen_at, given_up FROM pop3_seen", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            assert!(now_unix() - at < 60, "counted from the upgrade, not from 1970");
            assert!(!given_up, "what was there before counts as downloaded");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn the_seen_table_goes_with_its_account() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            ensure_schema(conn)?;
            ensure_schema(conn)?; // idempotent
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            conn.execute(
                "INSERT INTO pop3_seen (account_id, uidl) VALUES ('acc', 'x')",
                [],
            )?;
            db_accounts::delete(conn, "acc")?;
            let left: i64 = conn.query_row("SELECT count(*) FROM pop3_seen", [], |r| r.get(0))?;
            assert_eq!(left, 0);
            Ok(())
        })
        .unwrap();
    }

    /// RFC 1939 lets a server use an id again once its message is gone, and
    /// some just count (see `same_maildrop`).
    #[tokio::test]
    async fn an_id_used_again_is_new_mail() {
        let (db, account) = mailbox();
        let dir = std::env::temp_dir().join(format!("skim-reuse-{}", uuid::Uuid::new_v4()));
        let deleted = Default::default();
        db.with(|conn| set_keep_days(conn, "acc", Some(14)))
            .unwrap();
        let run = |drop: &[(&'static str, Drop)]| {
            let (db, dir, account) = (db.clone(), dir.clone(), account.clone());
            let session = session(drop, &deleted);
            async move {
                let state = local_state(&db, "acc").await.unwrap();
                signed_in_pass(&db, &dir, &account, session, state, 50, |_, _, _| true)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(run(&[("1", Drop::Fine)]).await.stored.len(), 1);
        db.with(|c| c.execute("UPDATE pop3_seen SET seen_at = seen_at - 15 * 86400", []))
            .unwrap();
        assert_eq!(run(&[("1", Drop::Fine)]).await.removed, 1);
        // Gone from the server. Another message comes within three minutes, and
        // is given the same id.
        deleted.lock().unwrap().clear();
        let pass = run(&[("1", Drop::Fine)]).await;
        println!(
            "second message with id 1: stored {}, removed from the server {}",
            pass.stored.len(),
            pass.removed
        );
        assert_eq!(
            pass.removed, 0,
            "deleted on the server without ever being downloaded"
        );
    }

    /// A damaged search index fails every message alike.
    #[tokio::test]
    async fn a_damaged_database_is_not_the_messages_fault() {
        let (db, account) = mailbox();
        let dir = std::env::temp_dir().join(format!("skim-corrupt-{}", uuid::Uuid::new_v4()));
        let deleted = Default::default();
        db.with(|conn| {
            set_keep_days(conn, "acc", Some(0))?;
            conn.execute("DELETE FROM messages_fts_data", [])
                .map(|_| ())
        })
        .unwrap();
        let drop = [("one", Drop::Fine), ("two", Drop::Fine)];
        for n in 0..3 {
            let state = local_state(&db, "acc").await.unwrap();
            let pass = signed_in_pass(
                &db,
                &dir,
                &account,
                session(&drop, &deleted),
                state,
                50,
                |_, _, _| true,
            )
            .await;
            if let Err(p) = &pass {
                println!("pass {n}: {} ({})", p.error, p.error.code());
            }
        }
        let given_up: i64 = db
            .with(|c| {
                c.query_row("SELECT count(*) FROM pop3_seen WHERE given_up", [], |r| {
                    r.get(0)
                })
            })
            .unwrap();
        println!(
            "given up on: {given_up}; deleted on server: {:?}",
            deleted.lock().unwrap()
        );
        assert_eq!(given_up, 0);
    }

    /// The listing of a server whose store is away for a moment.
    #[tokio::test]
    async fn an_empty_listing_does_not_bring_deleted_mail_back() {
        let (db, account) = mailbox();
        let dir = std::env::temp_dir().join(format!("skim-empty-{}", uuid::Uuid::new_v4()));
        let deleted = Default::default();
        let run = |drop: &[(&'static str, Drop)]| {
            let (db, dir, account) = (db.clone(), dir.clone(), account.clone());
            let session = session(drop, &deleted);
            async move {
                let state = local_state(&db, "acc").await.unwrap();
                signed_in_pass(&db, &dir, &account, session, state, 50, |_, _, _| true)
                    .await
                    .unwrap()
            }
        };
        let all = [
            ("0000000165a1f2c3", Drop::Fine),
            ("0000000265a1f2c3", Drop::Fine),
        ];
        assert_eq!(run(&all).await.stored.len(), 2);
        db.with(|c| c.execute("DELETE FROM messages", [])).unwrap(); // thrown away here for good
        run(&[]).await;
        let back = run(&all).await.stored.len();
        println!("came back: {back}");
        assert_eq!(back, 0);
    }
}

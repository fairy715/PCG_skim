//! Local-only mailboxes.
//!
//! Fork addition. Upstream Skim assumes every account is an IMAP mailbox: the
//! local database is a cache, and archive/delete/move drop the cached row and
//! wait for the server to show it again in its new folder. An account that has
//! no server-side folders (POP3 today, imported archives later) can't work that
//! way — the local database *is* the mailbox. This module is that other path:
//!
//! - folders are created locally ([`ensure_folders`]),
//! - a raw RFC 822 message is written straight into the database, headers and
//!   body in one go ([`store_raw`]),
//! - archive/delete/junk/move relocate the row instead of dropping it
//!   ([`intercept`], called from `commands::mail::queue_op`).
//!
//! Everything downstream — reading pane, search, threading, AI — reads the same
//! tables as for IMAP and needs no changes.

use crate::db::{bodies, queries, Db};
use crate::error::Result;
use crate::mail::{attachment_files, parse, threading};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Account `provider` values whose mail lives only in the local database.
pub const POP3: &str = "pop3";
/// An archive with no server at all — mail imported from a file (PST).
pub const ARCHIVE: &str = "local";

/// The account that writes for this one: itself, or for an archive, which
/// cannot send, the oldest that can. An archive stands for itself only while
/// there is none.
pub fn writes_as(conn: &Connection, account_id: &str) -> rusqlite::Result<String> {
    let found = conn
        .query_row(
            "SELECT id FROM accounts
             WHERE provider <> ?2
               AND EXISTS (SELECT 1 FROM accounts WHERE id = ?1 AND provider = ?2)
             ORDER BY created_at, id LIMIT 1",
            params![account_id, ARCHIVE],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.unwrap_or_else(|| account_id.to_string()))
}

pub fn is_local_provider(provider: &str) -> bool {
    provider == POP3 || provider == ARCHIVE
}

/// Schema that local mailboxes need on top of upstream's. Created on demand
/// rather than through a numbered migration, so upstream's next migration
/// number stays free.
///
/// Both indexes exist for bulk loads. Upstream's schema is sized for an IMAP
/// cache — a few hundred messages a folder — and two of the lookups made for
/// every stored message walk far more than they need once there are a hundred
/// thousand, which made a large import quadratic:
///
/// - `queries::recompute_folder_unread` counts a folder's unread mail by
///   walking the whole folder. Indexing only the unread rows makes the count
///   cost what it counts.
/// - `threading::subject_fallback` looks for a thread with the same subject
///   by walking every thread of the account. Indexing the subject makes it a
///   lookup.
pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_pcg_messages_folder_unread
           ON messages(folder_id) WHERE is_read = 0;
         CREATE INDEX IF NOT EXISTS idx_pcg_threads_subject
           ON threads(account_id, subject_norm, last_date);",
    )
}

/// The fixed folder set of a local mailbox: `(name, role, sort order)`. The
/// name doubles as `imap_name`, which for a local account is just a stable key.
const FOLDERS: &[(&str, &str, i64)] = &[
    ("INBOX", "inbox", 0),
    ("Sent", "sent", 1),
    ("Archive", "archive", 2),
    ("Junk", "junk", 3),
    ("Trash", "trash", 4),
];

/// Create the standard folders of a local account if they are missing. Keyed
/// on the role, not the name: an imported archive brings its own "Deleted
/// Items" or "寄件備份", and must not end up with a second trash next to it.
pub fn ensure_folders(conn: &Connection, account_id: &str) -> rusqlite::Result<()> {
    for (name, role, sort_order) in FOLDERS {
        conn.execute(
            "INSERT OR IGNORE INTO folders (account_id, imap_name, role, display_name, sort_order)
             SELECT ?1, ?2, ?3, ?2, ?4
             WHERE NOT EXISTS (SELECT 1 FROM folders WHERE account_id = ?1 AND role = ?3)",
            params![account_id, name, role, sort_order],
        )?;
    }
    Ok(())
}

/// Sort position of a folder with the given role, matching [`ensure_folders`].
pub fn role_sort_order(role: Option<&str>) -> i64 {
    role.and_then(|r| FOLDERS.iter().find(|(_, role, _)| *role == r))
        .map_or(100, |(_, _, order)| *order)
}

/// This account's folder with the given role.
pub fn folder_by_role(
    conn: &Connection,
    account_id: &str,
    role: &str,
) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT id FROM folders WHERE account_id = ?1 AND role = ?2 ORDER BY id LIMIT 1",
        params![account_id, role],
        |r| r.get(0),
    )
    .optional()
}

/// The next free `uid` in a folder. Local folders have no server numbering, so
/// the uid is only there to satisfy `UNIQUE(folder_id, uid)`.
fn next_uid(conn: &Connection, folder_id: i64) -> rusqlite::Result<u32> {
    conn.query_row(
        "SELECT COALESCE(MAX(uid), 0) + 1 FROM messages WHERE folder_id = ?1",
        params![folder_id],
        |r| r.get(0),
    )
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Write one raw message into a local folder — header row, threading, body,
/// attachments and search index — and return its `messages.id`.
///
/// An attachment file that cannot be written (an antivirus refusing it) is
/// listed without its contents and the message kept. Anything else that fails after the row is
/// in — the attachment folder, the body — removes the row again, so a retry
/// does not leave a bodiless duplicate behind.
pub fn store_raw(
    conn: &mut Connection,
    data_dir: &Path,
    account_id: &str,
    folder_id: i64,
    raw: &[u8],
    is_read: bool,
) -> Result<Option<i64>> {
    let size = u32::try_from(raw.len()).ok();
    let msg = parse::parse_headers(
        account_id, folder_id, 0, raw, None, size, is_read, false, false,
    );
    let stored = store_message(conn, data_dir, msg, parse::parse_body(raw))?;
    if let Some(message_pk) = stored {
        // Fork: is it a read receipt, or does it ask for one? Losing that is
        // no reason to lose the message.
        let facts = parse::receipt_facts(raw);
        if let Err(e) = crate::db::receipts::record(conn, message_pk, &facts) {
            tracing::warn!(message_pk, error = %e, "cannot note the read receipt");
        }
    }
    Ok(stored)
}

/// The message `raw` is, if this account has it already. Not one the user
/// wrote — a letter to oneself is both sent and received.
///
/// The same Message-ID and length only make it likely: both are the sender's
/// to choose, and somebody else who got a message could send a changed copy
/// ahead of it. So what is stored has to be the same too, files and all.
pub fn same_message(
    conn: &Connection,
    account_id: &str,
    raw: &[u8],
) -> rusqlite::Result<Option<i64>> {
    let Some(id) = crate::db::follow_ups::message_id_of(raw) else {
        return Ok(None);
    };
    let likely: Vec<i64> = conn
        .prepare_cached(
            "SELECT m.id FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE m.account_id = ?1 AND m.message_id = ?2 AND m.size = ?3
               AND COALESCE(f.role, '') NOT IN ('sent', 'drafts') AND m.body_state <> 0
             LIMIT 5",
        )?
        .query_map(params![account_id, id, raw.len() as i64], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if likely.is_empty() {
        return Ok(None);
    }
    let head = parse::parse_headers(account_id, 0, 0, raw, None, None, false, false, false);
    let body = parse::parse_body(raw);
    for pk in likely {
        if is_stored_as(conn, pk, &head, &body)? {
            return Ok(Some(pk));
        }
    }
    Ok(None)
}

fn is_stored_as(
    conn: &Connection,
    pk: i64,
    head: &crate::db::models::NewMessage,
    body: &parse::ParsedBody,
) -> rusqlite::Result<bool> {
    // Everything that says who it is from, whom it is for and where an answer
    // goes. (A message without a date is stored with that of its arrival.)
    let same: bool = conn.query_row(
        "SELECT from_addr IS ?2 AND subject IS ?3 AND from_name IS ?4 AND reply_to_addr IS ?5
                AND to_addrs IS ?6 AND cc_addrs IS ?7 AND (?8 <= 0 OR date = ?8)
                AND list_unsubscribe IS ?9
         FROM messages WHERE id = ?1",
        params![
            pk,
            head.from_addr,
            head.subject,
            head.from_name,
            head.reply_to_addr,
            queries::addresses_to_json(&head.to_addrs),
            queries::addresses_to_json(&head.cc_addrs),
            head.date,
            head.list_unsubscribe,
        ],
        |r| r.get(0),
    )?;
    let stored = bodies::get_body(conn, pk)?.unwrap_or_default();
    if !same || stored != (body.html.clone(), body.text.clone()) {
        return Ok(false);
    }
    let files: Vec<(Option<String>, Option<String>)> = conn
        .prepare_cached(
            "SELECT filename, cache_path FROM attachments WHERE message_id = ?1 ORDER BY id",
        )?
        .query_map([pk], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(files.len() == body.attachments.len()
        && files
            .iter()
            .zip(&body.attachments)
            .all(|((name, path), file)| {
                *name == file.filename
                    && path
                        .as_deref()
                        .and_then(|path| std::fs::read(path).ok())
                        .is_some_and(|data| data == file.data)
            }))
}

/// Remove what is left of messages the app was closed on while it stored them:
/// a row without its text, which nothing would ever fill. The message itself
/// was not marked as downloaded, and comes again whole.
pub fn remove_ghosts(
    conn: &mut Connection,
    data_dir: &Path,
    account_id: &str,
) -> rusqlite::Result<()> {
    let ghosts: Vec<i64> = conn
        .prepare("SELECT id FROM messages WHERE account_id = ?1 AND body_state = 0")?
        .query_map([account_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if ghosts.is_empty() {
        return Ok(());
    }
    bodies::remove_messages_local(conn, &ghosts)?;
    for id in ghosts {
        let _ = std::fs::remove_dir_all(data_dir.join("attachments").join(id.to_string()));
    }
    Ok(())
}

/// Write one already-parsed message into a local folder. `msg.account_id` and
/// `msg.folder_id` say where; its `uid` is assigned here. This is the entry
/// point for sources that are not RFC 822 to begin with (a PST import builds
/// the two halves straight from MAPI properties).
pub fn store_message(
    conn: &mut Connection,
    data_dir: &Path,
    mut msg: crate::db::models::NewMessage,
    parsed: parse::ParsedBody,
) -> Result<Option<i64>> {
    let folder_id = msg.folder_id;
    if msg.date <= 0 {
        // No usable date: arrival time is the best remaining answer.
        msg.date = now_unix();
    }
    // The Claude connector may take a number first, moving mail in here.
    let mut inserted = None;
    for _ in 0..5 {
        msg.uid = next_uid(conn, folder_id)?;
        inserted = queries::insert_message(conn, &msg)?;
        if inserted.is_some() {
            break;
        }
    }
    let Some((message_pk, thread)) = inserted else {
        return Ok(None);
    };
    let dir = data_dir.join("attachments").join(message_pk.to_string());
    match write_body(conn, &dir, message_pk, &parsed, attachment_files::write) {
        Ok(()) => Ok(Some(message_pk)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            let undo = (|| -> rusqlite::Result<()> {
                let tx = conn.transaction()?;
                tx.execute(
                    "DELETE FROM messages_fts WHERE rowid = ?1",
                    params![message_pk],
                )?;
                tx.execute("DELETE FROM messages WHERE id = ?1", params![message_pk])?;
                threading::recompute_thread(&tx, thread)?;
                queries::recompute_folder_unread(&tx, folder_id)?;
                tx.commit()
            })();
            if let Err(undo) = undo {
                tracing::warn!(message_pk, error = %undo, "cannot remove a half-stored message");
            }
            Err(e)
        }
    }
}

/// Put a draft (`raw`, as it would be sent) in the account's local Drafts
/// folder, creating the folder the first time. Saved again, it stays the same
/// message, so a list showing it does not lose its place. Returns the folder.
pub fn save_draft(
    conn: &mut Connection,
    data_dir: &Path,
    draft: &crate::db::drafts::Draft,
    raw: &[u8],
) -> Result<i64> {
    conn.execute(
        "INSERT OR IGNORE INTO folders (account_id, imap_name, role, display_name, sort_order)
         SELECT ?1, 'Drafts', 'drafts', 'Drafts', 1
         WHERE NOT EXISTS (SELECT 1 FROM folders WHERE account_id = ?1 AND role = 'drafts')",
        params![draft.account_id],
    )?;
    let folder = folder_by_role(conn, &draft.account_id, "drafts")?
        .ok_or_else(|| crate::error::SkimError::other("mail", "no Drafts folder"))?;
    let Some(copy) = draft_copy(conn, draft.id)? else {
        if let Some(pk) = store_raw(conn, data_dir, &draft.account_id, folder, raw, true)? {
            // Ids are used again: no other draft may still point at this one.
            conn.execute(
                "UPDATE drafts SET origin_message_id = CASE WHEN id = ?1 THEN ?2 END
                 WHERE id = ?1 OR origin_message_id = ?2",
                params![draft.id, pk],
            )?;
        }
        return Ok(folder);
    };
    let size = u32::try_from(raw.len()).ok();
    let msg = parse::parse_headers(
        &draft.account_id,
        folder,
        0,
        raw,
        None,
        size,
        true,
        false,
        false,
    );
    conn.execute(
        "UPDATE messages SET subject = ?2, to_addrs = ?3, cc_addrs = ?4, date = ?5, size = ?6,
                             bcc_addrs = ?7, snippet = '' WHERE id = ?1",
        params![
            copy.0,
            msg.subject,
            queries::addresses_to_json(&msg.to_addrs),
            queries::addresses_to_json(&msg.cc_addrs),
            msg.date,
            msg.size,
            queries::addresses_to_json(&msg.bcc_addrs)
        ],
    )?;
    let dir = data_dir.join("attachments").join(copy.0.to_string());
    write_body(
        conn,
        &dir,
        copy.0,
        &parse::parse_body(raw),
        attachment_files::write,
    )?;
    Ok(folder)
}

/// The message a draft is kept as in its account's local Drafts folder, and
/// that folder: `(message, folder)`. `None` once it was moved out of there.
fn draft_copy(conn: &Connection, draft_id: i64) -> rusqlite::Result<Option<(i64, i64)>> {
    conn.query_row(
        "SELECT m.id, f.id FROM drafts d
         JOIN messages m ON m.id = d.origin_message_id
         JOIN folders f ON f.id = m.folder_id AND f.role = 'drafts'
         WHERE d.id = ?1 AND f.account_id = d.account_id",
        params![draft_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// A draft went out: take its copy out of the local Drafts folder. Returns
/// the folder when there was one.
pub fn remove_draft_copy(
    conn: &mut Connection,
    data_dir: &Path,
    draft_id: i64,
) -> rusqlite::Result<Option<i64>> {
    let tx = conn.transaction()?;
    let taken = take_draft_copy(&tx, draft_id)?;
    tx.commit()?;
    Ok(taken.map(|(message, folder)| {
        let _ = std::fs::remove_dir_all(data_dir.join("attachments").join(message.to_string()));
        folder
    }))
}

/// The part of [`remove_draft_copy`] in the database: which message it was, and
/// in which folder.
pub fn take_draft_copy(tx: &Connection, draft_id: i64) -> rusqlite::Result<Option<(i64, i64)>> {
    let Some((message, folder)) = draft_copy(tx, draft_id)? else {
        return Ok(None);
    };
    take_message(tx, message)?;
    Ok(Some((message, folder)))
}

/// Take one message out of the database, in a transaction there is already.
pub fn take_message(tx: &Connection, message: i64) -> rusqlite::Result<()> {
    let (thread, folder): (Option<i64>, i64) = tx.query_row(
        "SELECT thread_id, folder_id FROM messages WHERE id = ?1",
        params![message],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    tx.execute(
        "DELETE FROM messages_fts WHERE rowid = ?1",
        params![message],
    )?;
    tx.execute("DELETE FROM messages WHERE id = ?1", params![message])?;
    if let Some(thread) = thread {
        threading::recompute_thread(tx, thread)?;
    }
    queries::recompute_folder_unread(tx, folder)
}

/// The body and attachment half of [`store_message`].
fn write_body(
    conn: &mut Connection,
    dir: &Path,
    message_pk: i64,
    parsed: &parse::ParsedBody,
    write: impl Fn(&Path, &[u8]) -> std::io::Result<()>,
) -> Result<()> {
    let _ = std::fs::remove_dir_all(dir);
    if !parsed.attachments.is_empty() {
        std::fs::create_dir_all(dir)?;
    }
    let mut stored = Vec::with_capacity(parsed.attachments.len());
    for (i, a) in parsed.attachments.iter().enumerate() {
        let safe_name =
            attachment_files::safe_file_name(a.filename.as_deref().unwrap_or("attachment"));
        let path = dir.join(format!("{i}_{safe_name}"));
        // One file that won't write — an antivirus quarantining it, most
        // often — costs that file, not the message: refusing the whole
        // message would, after a few retries, leave it on the server unseen.
        // It is still listed, so that its absence can be seen and asked about.
        // A full disk is no fault of the file's: once there is room again, the
        // message can be had whole.
        let written = match write(&path, &a.data) {
            Ok(()) => true,
            Err(e) if crate::mail::sent::is_full(&e) => return Err(e.into()),
            Err(e) => {
                tracing::warn!(message_pk, error = %e, "cannot write an attachment");
                false
            }
        };
        stored.push(bodies::StoredAttachment {
            filename: a.filename.clone(),
            mime_type: a.mime_type.clone(),
            size: a.size,
            content_id: a.content_id.clone(),
            is_inline: a.is_inline,
            cache_path: written.then(|| path.to_string_lossy().into_owned()),
        });
    }
    bodies::set_body(
        conn,
        message_pk,
        parsed.html.as_deref(),
        parsed.text.as_deref(),
        &parsed.snippet,
        &stored,
    )?;
    Ok(())
}

/// Where a local mutation sends its messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    Role(&'static str),
    Folder(i64),
}

/// Relocate messages of local accounts. Messages already sitting in the trash
/// that are deleted again are removed for good, attachments included.
/// Returns the attachment directories (message ids) that are now orphaned.
fn relocate(
    conn: &mut Connection,
    message_ids: &[i64],
    dest: Destination,
) -> rusqlite::Result<Vec<i64>> {
    let tx = conn.transaction()?;
    let mut threads = HashSet::new();
    let mut folders = HashSet::new();
    let mut purged = Vec::new();
    for id in message_ids {
        let row: Option<(String, i64, Option<i64>)> = tx
            .query_row(
                "SELECT account_id, folder_id, thread_id FROM messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((account_id, source, thread_id)) = row else {
            continue;
        };
        let target = match dest {
            Destination::Folder(folder_id) => {
                // The destination must belong to the same account.
                let owned: bool = tx
                    .prepare_cached("SELECT 1 FROM folders WHERE id = ?1 AND account_id = ?2")?
                    .exists(params![folder_id, account_id])?;
                if !owned {
                    continue;
                }
                folder_id
            }
            Destination::Role(role) => {
                ensure_folders(&tx, &account_id)?;
                match folder_by_role(&tx, &account_id, role)? {
                    Some(folder_id) => folder_id,
                    None => continue,
                }
            }
        };
        if target == source {
            if dest == Destination::Role("trash") {
                // Deleting from the trash is the permanent delete.
                tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
                tx.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
                purged.push(*id);
            } else {
                continue;
            }
        } else {
            let uid = next_uid(&tx, target)?;
            tx.execute(
                "UPDATE messages SET folder_id = ?2, uid = ?3 WHERE id = ?1",
                params![id, target, uid],
            )?;
            folders.insert(target);
        }
        folders.insert(source);
        threads.extend(thread_id);
    }
    for thread_id in threads {
        threading::recompute_thread(&tx, thread_id)?;
    }
    for folder_id in folders {
        queries::recompute_folder_unread(&tx, folder_id)?;
    }
    tx.commit()?;
    Ok(purged)
}

/// What the files of an account that was removed are put under, until they are
/// deleted.
const LEFTOVERS: &str = "removed-";

/// Remove an account with the files of its mail. They only move aside while
/// the database is held (the numbers of the messages are free from then on),
/// and go after that; [`sweep_leftovers`] sees to those of an app that ended.
pub fn delete_account(
    conn: &mut Connection,
    data_dir: &Path,
    account_id: &str,
) -> rusqlite::Result<()> {
    let messages: Vec<i64> = conn
        .prepare(
            "SELECT DISTINCT a.message_id FROM attachments a
             JOIN messages m ON m.id = a.message_id WHERE m.account_id = ?1",
        )?
        .query_map([account_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    crate::db::accounts::delete(conn, account_id)?;
    let files = data_dir.join("attachments");
    let aside = files.join(format!("{LEFTOVERS}{}", uuid::Uuid::new_v4().simple()));
    if !messages.is_empty() && std::fs::create_dir_all(&aside).is_ok() {
        for id in messages {
            let id = id.to_string();
            let _ = std::fs::rename(files.join(&id), aside.join(&id));
        }
    }
    Ok(())
}

/// Delete the files of accounts that are gone.
pub fn sweep_leftovers(data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(data_dir.join("attachments")) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(LEFTOVERS) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Put the files of messages that are not here any more with the
/// [`LEFTOVERS`]: those filed or deleted on an IMAP account, where the copy on
/// the server is the one that counts. To be done at the start, before anything
/// is stored: a number that is free is given out again.
pub fn put_aside_files_of_none(conn: &Connection, data_dir: &Path) -> rusqlite::Result<()> {
    let here: HashSet<i64> = conn
        .prepare("SELECT id FROM messages")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let files = data_dir.join("attachments");
    let Ok(entries) = std::fs::read_dir(&files) else {
        return Ok(());
    };
    let orphans: Vec<_> = entries
        .flatten()
        .filter(|entry| {
            let id = entry.file_name().to_string_lossy().parse::<i64>();
            id.is_ok_and(|id| !here.contains(&id))
        })
        .collect();
    // A database without any mail is a new one, or not the right one.
    let aside = files.join(format!("{LEFTOVERS}{}", uuid::Uuid::new_v4().simple()));
    if here.is_empty() || orphans.is_empty() || std::fs::create_dir_all(&aside).is_err() {
        return Ok(());
    }
    for entry in orphans {
        let _ = std::fs::rename(entry.path(), aside.join(entry.file_name()));
    }
    Ok(())
}

/// Split message ids into those owned by local accounts and the rest.
fn partition(conn: &Connection, message_ids: &[i64]) -> rusqlite::Result<(Vec<i64>, Vec<i64>)> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.provider FROM messages m JOIN accounts a ON a.id = m.account_id
         WHERE m.id = ?1",
    )?;
    let (mut local, mut remote) = (Vec::new(), Vec::new());
    for id in message_ids {
        let provider: Option<String> = stmt.query_row(params![id], |r| r.get(0)).optional()?;
        match provider {
            Some(p) if is_local_provider(&p) => local.push(*id),
            _ => remote.push(*id),
        }
    }
    Ok((local, remote))
}

/// Put messages back into the folders they were in: `(message, folder)`. One
/// whose folder is gone stays where it is. Returns whether any was.
pub fn put_back(conn: &mut Connection, moved: &[(i64, i64)]) -> rusqlite::Result<bool> {
    let mut by_folder: HashMap<i64, Vec<i64>> = HashMap::new();
    for (message, folder) in moved {
        by_folder.entry(*folder).or_default().push(*message);
    }
    for (folder, messages) in by_folder {
        relocate(conn, &messages, Destination::Folder(folder))?;
    }
    Ok(!moved.is_empty())
}

/// The hook in front of the IMAP op queue. For the mutations that move mail
/// (`archive`, `delete`, `junk`, `move`), messages belonging to local accounts
/// are relocated here and now; the ids that still need the IMAP path — every
/// id, for any other kind or when no local account is involved — are returned.
pub async fn intercept(
    db: &Db,
    data_dir: &Path,
    message_ids: Vec<i64>,
    kind: &str,
    extra: &serde_json::Value,
) -> Result<Vec<i64>> {
    let dest = match kind {
        "archive" => Destination::Role("archive"),
        "delete" => Destination::Role("trash"),
        "junk" => Destination::Role("junk"),
        "move" => match extra["destFolderId"].as_i64() {
            Some(folder_id) => Destination::Folder(folder_id),
            None => return Ok(message_ids),
        },
        _ => return Ok(message_ids),
    };
    let files = data_dir.join("attachments");
    let remote = db
        .call(move |conn| {
            let (local, remote) = partition(conn, &message_ids)?;
            let purged = if local.is_empty() {
                Vec::new()
            } else {
                relocate(conn, &local, dest)?
            };
            // Before anything else is stored: the numbers are free again.
            for id in purged {
                let _ = std::fs::remove_dir_all(files.join(id.to_string()));
            }
            Ok(remote)
        })
        .await?;
    Ok(remote)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAW: &[u8] = b"From: Ann <ann@example.com>\r\nTo: me@example.com\r\n\
Subject: Hello there\r\nMessage-ID: <one@example.com>\r\n\
Date: Tue, 03 Mar 2026 10:00:00 +0000\r\n\r\nFirst line of the body.\r\n";

    fn db_with_account(provider: &str) -> Db {
        let db = Db::open_in_memory().unwrap();
        let provider = provider.to_string();
        db.with(move |conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc', 'me@example.com', ?1, 'pop.example.com', 'smtp.example.com', 0)",
                params![provider],
            )?;
            ensure_folders(conn, "acc")
        })
        .unwrap();
        db
    }

    #[test]
    fn a_message_is_known_again_and_a_half_stored_one_is_cleared_away() {
        let db = db_with_account("pop3");
        let dir = std::env::temp_dir().join(format!("skim-ghost-{}", std::process::id()));
        let whole = store(&db, &dir, folder(&db, "inbox"));
        db.with(|conn| {
            assert_eq!(same_message(conn, "acc", RAW)?, Some(whole));
            assert_eq!(same_message(conn, "other", RAW)?, None);
            // Somebody else's copy of it, with a word or a file changed.
            let text = String::from_utf8_lossy(RAW).into_owned();
            for (was, now) in [("First line", "Fixed line"), ("FAKE_FROM", "")] {
                let (was, now) = if was == "FAKE_FROM" {
                    let from = text.lines().find(|l| l.starts_with("From:")).unwrap();
                    (from.to_string(), from.replace('a', "e"))
                } else {
                    (was.to_string(), now.to_string())
                };
                let fake = text.replacen(&was, &now, 1);
                assert!(fake != text && fake.len() == text.len(), "{was}");
                assert_eq!(same_message(conn, "acc", fake.as_bytes())?, None, "{was}");
            }
            let longer = [RAW, b"With a footer the list put on.\r\n"].concat();
            assert_eq!(same_message(conn, "acc", &longer)?, None);
            assert_eq!(same_message(conn, "acc", b"Subject: no id\r\n\r\nx")?, None);
            // The app was closed before the text was written.
            conn.execute("UPDATE messages SET body_state = 0", [])?;
            assert_eq!(
                same_message(conn, "acc", RAW)?,
                None,
                "it has to come again"
            );
            remove_ghosts(conn, &dir, "other")?;
            assert_eq!(count(conn), 1);
            remove_ghosts(conn, &dir, "acc")?;
            assert_eq!(count(conn), 0);
            Ok(())
        })
        .unwrap();
        // A letter to oneself is sent and received.
        store(&db, &dir, folder(&db, "sent"));
        db.with(|conn| {
            assert_eq!(same_message(conn, "acc", RAW)?, None);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn count(conn: &Connection) -> i64 {
        conn.query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn storing_mail_notes_what_it_says_about_read_receipts() {
        let db = db_with_account("pop3");
        let (inbox, sent) = (folder(&db, "inbox"), folder(&db, "sent"));
        let dir = temp_dir("receipts");
        let now = chrono::Utc::now().to_rfc2822();
        // Mail of ours that asked for a receipt, as the engine files it in Sent.
        let ours = crate::mail::smtp::build_message(
            &account(),
            &crate::db::drafts::Draft {
                written: false,
                id: 1,
                account_id: "acc".into(),
                reply_to_message_id: None,
                mode: "new".into(),
                to: "kiya@asics.com".into(),
                cc: String::new(),
                bcc: String::new(),
                subject: "Jadwal".into(),
                body: "Halo".into(),
                body_html: None,
                origin_message_id: None,
                quote: None,
            },
            &crate::mail::smtp::OutgoingRefs {
                receipt: true,
                ..Default::default()
            },
            &[],
            &[],
            Some("po-1@example.com"),
            false,
        )
        .unwrap();
        // The receipt Kiya's side sends back, built the way this app builds one.
        let mut kiya = account();
        kiya.email = "kiya@asics.com".into();
        let receipt = crate::mail::smtp::build_read_receipt(
            &kiya,
            "me@example.com",
            "Jadwal",
            "po-1@example.com",
            "en",
        )
        .unwrap();
        // And mail from someone asking us.
        let asking = format!(
            "From: yesi@asics.com\r\nTo: me@example.com\r\nDate: {now}\r\n\
             Message-ID: <q-1@asics.com>\r\nDisposition-Notification-To: <yesi@asics.com>\r\n\
             Subject: Cek\r\n\r\nHalo\r\n"
        );
        db.with(|conn| {
            let ours = store_raw(conn, &dir, "acc", sent, &ours, true)
                .unwrap()
                .expect("stored");
            let view = |conn: &Connection, pk| crate::db::receipts::view(conn, pk);
            assert!(view(conn, ours)?.is_empty(), "nobody has read it yet");

            let mdn = store_raw(conn, &dir, "acc", inbox, &receipt, false)
                .unwrap()
                .expect("stored");
            let read_by = view(conn, ours)?.read_by;
            assert_eq!(read_by.len(), 1);
            assert_eq!(read_by[0].reader, "kiya@asics.com");
            assert!(!view(conn, mdn)?.asked);

            let asked = store_raw(conn, &dir, "acc", inbox, asking.as_bytes(), false)
                .unwrap()
                .expect("stored");
            assert!(view(conn, asked)?.asked);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn account() -> crate::db::models::Account {
        crate::db::models::Account {
            id: "acc".into(),
            email: "me@example.com".into(),
            imap_user: None,
            display_name: None,
            provider: "pop3".into(),
            imap_host: "pop.example.com".into(),
            imap_port: 995,
            smtp_host: "smtp.example.com".into(),
            smtp_port: 587,
            smtp_security: "tls".into(),
            auth_kind: "password".into(),
            signature: None,
        }
    }

    #[test]
    fn a_message_whose_attachment_cannot_be_written_leaves_nothing_behind() {
        let db = db_with_account("pop3");
        let inbox = folder(&db, "inbox");
        // `attachments` is a file, so its directory cannot be created.
        let dir = std::env::temp_dir().join(format!("skim-ls-undo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("attachments"), b"in the way").unwrap();
        let raw = b"From: a@example.com\r\nSubject: s\r\nMIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
--b\r\nContent-Type: text/plain\r\n\r\nHi\r\n\
--b\r\nContent-Type: text/csv; name=\"a.csv\"\r\n\
Content-Disposition: attachment; filename=\"a.csv\"\r\n\r\na,b\r\n--b--\r\n";
        let failed = db
            .with(|conn| Ok(store_raw(conn, &dir, "acc", inbox, raw, false).is_err()))
            .unwrap();
        assert!(failed);
        let rows: i64 = db
            .with(|conn| conn.query_row("SELECT count(*) FROM messages", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(rows, 0);
        assert_eq!(unread(&db, inbox), 0);
        // And once the way is clear, the same message stores once.
        std::fs::remove_file(dir.join("attachments")).unwrap();
        let stored = db
            .with(|conn| Ok(store_raw(conn, &dir, "acc", inbox, raw, false).unwrap()))
            .unwrap();
        assert!(stored.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn folder(db: &Db, role: &'static str) -> i64 {
        db.with(|conn| folder_by_role(conn, "acc", role))
            .unwrap()
            .unwrap()
    }

    fn store(db: &Db, dir: &Path, folder_id: i64) -> i64 {
        let mut pk = None;
        db.with(|conn| {
            pk = store_raw(conn, dir, "acc", folder_id, RAW, false).unwrap();
            Ok(())
        })
        .unwrap();
        pk.unwrap()
    }

    fn folder_of(db: &Db, pk: i64) -> Option<i64> {
        db.with(|conn| {
            conn.query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                params![pk],
                |r| r.get(0),
            )
            .optional()
        })
        .unwrap()
    }

    fn unread(db: &Db, folder_id: i64) -> i64 {
        db.with(|conn| {
            conn.query_row(
                "SELECT unread_count FROM folders WHERE id = ?1",
                params![folder_id],
                |r| r.get(0),
            )
        })
        .unwrap()
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("skim-local-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plan(db: &Db, sql: &'static str) -> String {
        db.with(|conn| {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows.join("\n"))
        })
        .unwrap()
    }

    /// The two per-message lookups that made a large import quadratic must
    /// stay index seeks. The SQL is the shape used by
    /// `queries::recompute_folder_unread` and `threading::subject_fallback`.
    #[test]
    fn bulk_load_lookups_use_their_indexes() {
        let db = db_with_account(POP3);
        db.with(|conn| ensure_schema(conn)).unwrap();
        let unread = plan(
            &db,
            "SELECT count(*) FROM messages WHERE folder_id = 1 AND is_read = 0",
        );
        assert!(
            unread.contains("idx_pcg_messages_folder_unread"),
            "{unread}"
        );
        let subject = plan(
            &db,
            "SELECT id FROM threads
             WHERE account_id = 'acc' AND subject_norm = 'x' AND abs(last_date - 5) <= 9
             ORDER BY last_date DESC LIMIT 8",
        );
        assert!(subject.contains("idx_pcg_threads_subject"), "{subject}");
    }

    #[test]
    fn folders_are_created_once() {
        let db = db_with_account(POP3);
        db.with(|conn| ensure_folders(conn, "acc")).unwrap();
        let count: i64 = db
            .with(|conn| conn.query_row("SELECT count(*) FROM folders", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(count, FOLDERS.len() as i64);
    }

    #[test]
    fn a_stored_message_is_readable_and_searchable() {
        let db = db_with_account(POP3);
        let dir = temp_dir("store");
        let inbox = folder(&db, "inbox");
        let pk = store(&db, &dir, inbox);

        let (subject, from, state, date): (String, String, i64, i64) = db
            .with(|conn| {
                conn.query_row(
                    "SELECT subject, from_addr, body_state, date FROM messages WHERE id = ?1",
                    params![pk],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
            })
            .unwrap();
        assert_eq!(subject, "Hello there");
        assert_eq!(from, "ann@example.com");
        assert_eq!(state, 1, "the body is stored with the message");
        assert!(date > 0);

        let (_html, text) = db
            .with(|conn| bodies::get_body(conn, pk))
            .unwrap()
            .expect("body row");
        assert!(text.unwrap_or_default().contains("First line"));

        let hits: i64 = db
            .with(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'body'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(hits, 1);
        assert_eq!(unread(&db, inbox), 1);
    }

    #[test]
    fn each_stored_message_gets_its_own_uid() {
        let db = db_with_account(POP3);
        let dir = temp_dir("uid");
        let inbox = folder(&db, "inbox");
        let a = store(&db, &dir, inbox);
        let b = store(&db, &dir, inbox);
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn archive_moves_the_message_instead_of_dropping_it() {
        let db = db_with_account(POP3);
        let dir = temp_dir("archive");
        let inbox = folder(&db, "inbox");
        let pk = store(&db, &dir, inbox);

        let left = intercept(&db, &dir, vec![pk], "archive", &serde_json::json!({}))
            .await
            .unwrap();
        assert!(left.is_empty(), "nothing is left for the IMAP queue");
        assert_eq!(folder_of(&db, pk), Some(folder(&db, "archive")));
        assert_eq!(unread(&db, inbox), 0);
        assert_eq!(unread(&db, folder(&db, "archive")), 1);
    }

    #[tokio::test]
    async fn delete_goes_to_trash_and_a_second_delete_is_permanent() {
        let db = db_with_account(POP3);
        let dir = temp_dir("delete");
        let pk = store(&db, &dir, folder(&db, "inbox"));
        let attachments = dir.join("attachments").join(pk.to_string());
        std::fs::create_dir_all(&attachments).unwrap();

        intercept(&db, &dir, vec![pk], "delete", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(folder_of(&db, pk), Some(folder(&db, "trash")));
        assert!(attachments.exists());

        intercept(&db, &dir, vec![pk], "delete", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(folder_of(&db, pk), None);
        assert!(!attachments.exists(), "its attachments go with it");
        let threads: i64 = db
            .with(|conn| conn.query_row("SELECT count(*) FROM threads", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(threads, 0);
    }

    #[tokio::test]
    async fn move_lands_in_the_chosen_folder() {
        let db = db_with_account(POP3);
        let dir = temp_dir("move");
        let pk = store(&db, &dir, folder(&db, "inbox"));
        let dest: i64 = db
            .with(|conn| {
                conn.execute(
                    "INSERT INTO folders (account_id, imap_name, display_name, sort_order)
                     VALUES ('acc', 'Projects', 'Projects', 100)",
                    [],
                )?;
                Ok(conn.last_insert_rowid())
            })
            .unwrap();
        let extra = serde_json::json!({ "destFolderId": dest });
        let left = intercept(&db, &dir, vec![pk], "move", &extra)
            .await
            .unwrap();
        assert!(left.is_empty());
        assert_eq!(folder_of(&db, pk), Some(dest));
    }

    #[tokio::test]
    async fn imap_accounts_and_flag_changes_pass_through_untouched() {
        let db = db_with_account("custom");
        let dir = temp_dir("imap");
        let inbox = folder(&db, "inbox");
        let pk = store(&db, &dir, inbox);

        let left = intercept(&db, &dir, vec![pk], "archive", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(left, vec![pk], "an IMAP message still goes to the op queue");
        assert_eq!(folder_of(&db, pk), Some(inbox));

        let db = db_with_account(POP3);
        let pk = store(&db, &dir, folder(&db, "inbox"));
        let left = intercept(&db, &dir, vec![pk], "set_flag", &serde_json::json!({}))
            .await
            .unwrap();
        assert_eq!(left, vec![pk], "flags keep their existing local path");
    }

    /// A draft written on a POP3 account, put away the way the engine does.
    fn put_away(db: &Db, dir: &Path, id: i64) -> i64 {
        let dir = dir.to_path_buf();
        db.with(move |conn| {
            let draft = crate::db::drafts::get(conn, id)?.unwrap();
            let files = crate::db::draft_attachments::load_for_send(conn, id)?;
            let raw = crate::mail::smtp::build_message(
                &account(),
                &draft,
                &Default::default(),
                &files,
                &[],
                Some("draft-1@example.com"),
                true,
            )
            .unwrap();
            Ok(save_draft(conn, &dir, &draft, &raw).unwrap())
        })
        .unwrap()
    }

    #[test]
    fn a_saved_draft_is_one_message_in_drafts_until_it_is_sent() {
        let db = db_with_account("pop3");
        let dir = temp_dir("drafts");
        let id = db
            .with(|conn| {
                let mut d =
                    crate::db::drafts::create(conn, "acc", "new", None, "", "Offer", "First")?;
                // Half an address: still being written.
                d.to = "ann@example.com, bo".into();
                d.bcc = "boss@example.com".into();
                crate::db::drafts::update(conn, &d)?;
                crate::db::draft_attachments::add(conn, d.id, "a.pdf", "application/pdf", b"PDF")?;
                Ok(d.id)
            })
            .unwrap();
        let drafts = put_away(&db, &dir, id);
        let rows = |db: &Db| -> Vec<(i64, String, String, i64)> {
            db.with(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT m.id, m.subject, m.snippet,
                            (SELECT count(*) FROM attachments a WHERE a.message_id = m.id)
                     FROM messages m WHERE m.folder_id = ?1",
                )?;
                let rows = stmt
                    .query_map([drafts], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?
                    .collect();
                rows
            })
            .unwrap()
        };
        let first = rows(&db);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1, "Offer");
        assert!(first[0].2.contains("First"));
        assert_eq!(first[0].3, 1);

        // Opened from the folder it is the same draft, blind copies and all.
        let opened = db
            .with(|conn| crate::db::drafts::find_by_origin(conn, first[0].0))
            .unwrap()
            .expect("the message leads back to the draft");
        assert_eq!(opened.id, id);
        assert_eq!(opened.bcc, "boss@example.com");
        // So does the message itself, for whoever reads it.
        let shown = db
            .with(|conn| {
                let thread: i64 = conn.query_row(
                    "SELECT thread_id FROM messages WHERE id = ?1",
                    [first[0].0],
                    |r| r.get(0),
                )?;
                crate::db::bodies::get_thread(conn, thread, Default::default())
            })
            .unwrap()
            .unwrap();
        assert_eq!(shown.messages[0].bcc[0].addr, "boss@example.com");
        assert_eq!(opened.to, "ann@example.com, bo");

        // Saved again: the same message, with what it says now.
        db.with(|conn| {
            let mut d = opened;
            d.subject = "Better offer".into();
            d.body = "Second".into();
            crate::db::drafts::update(conn, &d)
        })
        .unwrap();
        assert_eq!(put_away(&db, &dir, id), drafts, "one Drafts folder");
        let second = rows(&db);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].0, first[0].0);
        assert_eq!(second[0].1, "Better offer");
        assert!(second[0].2.contains("Second"));
        assert_eq!(second[0].3, 1);
        let hits: i64 = db
            .with(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'better'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(hits, 1);

        // Sent: the copy goes, its files with it.
        let files = dir.join("attachments").join(first[0].0.to_string());
        assert!(files.exists());
        let d = dir.clone();
        let left = db
            .with(move |conn| remove_draft_copy(conn, &d, id))
            .unwrap();
        assert_eq!(left, Some(drafts));
        assert!(rows(&db).is_empty());
        assert!(!files.exists());
        let d = dir.clone();
        assert_eq!(
            db.with(move |conn| remove_draft_copy(conn, &d, id))
                .unwrap(),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn deleting_a_conversation_leaves_what_was_deleted_before_it() {
        use crate::commands::mail::queue_op_in_db;
        let db = db_with_account("pop3");
        let dir = temp_dir("conversation");
        let old = store(&db, &dir, folder(&db, "trash"));
        let new = store(&db, &dir, folder(&db, "inbox"));
        let trash = folder(&db, "trash");
        let delete = |ids: Vec<i64>| {
            let (db, dir) = (db.clone(), dir.clone());
            async move {
                let local = bodies::remove_messages_local;
                queue_op_in_db(&db, &dir, ids, "delete", serde_json::json!({}), local)
                    .await
                    .unwrap()
            }
        };
        delete(vec![old, new]).await;
        assert_eq!(folder_of(&db, old), Some(trash), "not destroyed");
        assert_eq!(folder_of(&db, new), Some(trash));
        // All of it is in the trash: now it is meant.
        delete(vec![old, new]).await;
        assert_eq!((folder_of(&db, old), folder_of(&db, new)), (None, None));
        // Thrown away, and had back.
        let inbox = folder(&db, "inbox");
        let [a, b] = [
            store(&db, &dir, inbox),
            store(&db, &dir, folder(&db, "archive")),
        ];
        let was = [(a, inbox), (b, folder(&db, "archive"))];
        delete(vec![a, b]).await;
        assert_eq!(folder_of(&db, a), Some(trash));
        assert!(db.with(|conn| put_back(conn, &was)).unwrap());
        assert_eq!(
            [folder_of(&db, a), folder_of(&db, b)],
            was.map(|(_, f)| Some(f))
        );
        assert_eq!(unread(&db, inbox), 1);
        // A letter that waits to go out, thrown away in Drafts: it stays here.
        let draft = db
            .with(|conn| crate::db::drafts::create(conn, "acc", "new", None, "a@x.com", "", ""))
            .unwrap()
            .id;
        put_away(&db, &dir, draft);
        let saved = db
            .with(|conn| {
                let payload = serde_json::json!({ "draftId": draft });
                bodies::enqueue_op(conn, "acc", "send", &payload)?;
                let saved = draft_copy(conn, draft)?.unwrap().0;
                assert!(crate::db::drafts::is_going_out(conn, saved)?);
                Ok(saved)
            })
            .unwrap();
        delete(vec![saved]).await;
        let left: i64 = db
            .with(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM pending_ops WHERE kind = 'send'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(left, 0);
        assert_eq!(folder_of(&db, saved), Some(trash));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_files_of_an_account_go_with_it() {
        let db = db_with_account("pop3");
        let dir = temp_dir("leftovers");
        let inbox = folder(&db, "inbox");
        let raw =
            b"From: a@x.com\r\nSubject: File\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
            Content-Disposition: attachment\r\n\r\nA\r\n";
        db.with(|conn| {
            let pk = store_raw(conn, &dir, "acc", inbox, raw, false)
                .unwrap()
                .unwrap();
            let files = dir.join("attachments");
            assert!(files.join(pk.to_string()).exists());
            delete_account(conn, &dir, "acc")?;
            assert!(!files.join(pk.to_string()).exists());
            assert_eq!(std::fs::read_dir(&files).unwrap().count(), 1, "moved aside");
            sweep_leftovers(&dir);
            assert_eq!(std::fs::read_dir(&files).unwrap().count(), 0);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_draft_moved_to_the_trash_is_put_back_in_drafts_when_saved_again() {
        let db = db_with_account("pop3");
        let dir = temp_dir("drafts-trash");
        let id = db
            .with(|conn| crate::db::drafts::create(conn, "acc", "new", None, "", "Offer", "x"))
            .unwrap()
            .id;
        let drafts = put_away(&db, &dir, id);
        let copy = |db: &Db| {
            db.with(move |conn| draft_copy(conn, id))
                .unwrap()
                .map(|(pk, _)| pk)
        };
        let first = copy(&db).unwrap();
        db.with(move |conn| relocate(conn, &[first], Destination::Role("trash")))
            .unwrap();
        assert_eq!(copy(&db), None);
        assert_eq!(put_away(&db, &dir, id), drafts);
        assert!(copy(&db).is_some_and(|pk| pk != first));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_would_not_write_is_listed_and_known_to_be_missing() {
        let db = db_with_account("pop3");
        let inbox = folder(&db, "inbox");
        let dir = temp_dir("unwritten");
        db.with(|conn| {
            let raw = b"From: a@x.com\r\nSubject: Two files\r\nMIME-Version: 1.0\r\n\
                Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
                --b\r\nContent-Type: text/plain\r\n\r\nHere\r\n\
                --b\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\r\nA\r\n\
                --b\r\nContent-Type: application/pdf; name=\"b.pdf\"\r\n\r\nB\r\n--b--\r\n";
            let pk = store_raw(conn, &dir, "acc", inbox, raw, false)
                .unwrap()
                .unwrap();
            assert!(!bodies::has_unwritten_files(conn, pk)?);

            // The same message with an antivirus taking the second file.
            let files = dir.join("attachments").join(pk.to_string());
            write_body(conn, &files, pk, &parse::parse_body(raw), |path, data| {
                if path.to_string_lossy().ends_with("b.pdf") {
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                attachment_files::write(path, data)
            })
            .unwrap();
            assert!(bodies::has_unwritten_files(conn, pk)?);
            let listed = bodies::list_attachments(conn, pk)?;
            let names: Vec<_> = listed.iter().map(|a| a.filename.as_deref()).collect();
            assert_eq!(names, [Some("a.pdf"), Some("b.pdf")], "both are seen");
            let path = |i: usize| bodies::get_attachment(conn, listed[i].id).unwrap().unwrap();
            assert!(Path::new(&path(0).cache_path.unwrap()).exists());
            assert_eq!(path(1).cache_path, None, "and one known to be missing");
            // A full disk is not the message's fault: it is to come again.
            let full = write_body(conn, &files, pk, &parse::parse_body(raw), |_, _| {
                Err(std::io::ErrorKind::StorageFull.into())
            });
            assert!(full.is_err());
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_changed_file_makes_another_message() {
        let db = db_with_account("pop3");
        let dir = temp_dir("samefile");
        let letter = |data: &str| {
            format!(
                "From: a@x.com\r\nMessage-ID: <f@x>\r\nSubject: Bank\r\nMIME-Version: 1.0\r\n\
                 Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\n\r\nSee file\r\n--b\r\n\
                 Content-Type: application/pdf; name=\"a.pdf\"\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{data}\r\n--b--\r\n"
            )
        };
        let inbox = folder(&db, "inbox");
        db.with(|conn| {
            let real = letter("JVBERi0xLjQK");
            let stored = store_raw(conn, &dir, "acc", inbox, real.as_bytes(), false).unwrap();
            assert_eq!(same_message(conn, "acc", real.as_bytes())?, stored);
            // The sender's other headers count as well, where an answer goes
            // above all.
            let plain = real.replacen("See file", "See", 1);
            let fake = plain.replacen("Subject: Bank", "Reply-To: x@y\r\nSubject: Bank", 1);
            let stored = store_raw(conn, &dir, "acc", inbox, plain.as_bytes(), false).unwrap();
            conn.execute("UPDATE messages SET size = ?1", [fake.len() as i64])?;
            let padded = plain.replacen("MIME", "X-Padding: 12\r\nMIME", 1);
            assert_eq!(padded.len(), fake.len());
            assert_eq!(same_message(conn, "acc", padded.as_bytes())?, stored);
            assert_eq!(same_message(conn, "acc", fake.as_bytes())?, None);
            let fake = letter("JVBERi0xLjUK");
            assert_eq!(same_message(conn, "acc", fake.as_bytes())?, None);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

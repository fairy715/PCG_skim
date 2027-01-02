//! Message bodies, attachments, and local (optimistic) mutations.

use super::models::{Address, AttachmentMeta, MessageMeta, ThreadDetail};
use super::queries::{self, addresses_from_json};
use crate::error::SkimError;
use crate::mail::threading;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

pub struct StoredAttachment {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
    /// `None`: the file could not be written, and is only listed.
    pub cache_path: Option<String>,
}

/// Persist a fetched body: html/text, snippet, attachment rows, FTS body.
///
/// `body_state` lands on 1 when there is something to read and 2 when the
/// message parsed to nothing. The distinction is what keeps a bad parse from
/// latching: [`body_state`] reports a legacy 1-with-no-body as "not fetched", so
/// it is tried once more, while a 2 is a settled answer and never refetched.
pub fn set_body(
    conn: &mut Connection,
    message_pk: i64,
    html: Option<&str>,
    text: Option<&str>,
    snippet: &str,
    attachments: &[StoredAttachment],
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO message_bodies (message_id, body_html, body_text)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(message_id) DO UPDATE SET body_html = excluded.body_html,
                                               body_text = excluded.body_text",
        params![message_pk, html, text],
    )?;
    let has_body = html.is_some_and(|h| !h.is_empty()) || text.is_some_and(|t| !t.is_empty());
    tx.execute(
        "UPDATE messages SET body_state = ?4, has_attachments = ?2,
                             snippet = CASE WHEN snippet IS NULL OR snippet = '' THEN ?3 ELSE snippet END
         WHERE id = ?1",
        params![
            message_pk,
            attachments.iter().any(|a| !a.is_inline),
            snippet,
            if has_body { 1 } else { 2 }
        ],
    )?;
    tx.execute(
        "DELETE FROM attachments WHERE message_id = ?1",
        params![message_pk],
    )?;
    for a in attachments {
        tx.execute(
            "INSERT INTO attachments (message_id, part_id, filename, mime_type, size, content_id, is_inline, cache_path)
             VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message_pk,
                a.filename,
                a.mime_type,
                a.size,
                a.content_id,
                a.is_inline,
                a.cache_path
            ],
        )?;
    }
    if let Some(text) = text {
        queries::fts_index_body(&tx, message_pk, text)?;
    }
    // Refresh the owning thread's snippet.
    let thread_id: Option<i64> = tx
        .query_row(
            "SELECT thread_id FROM messages WHERE id = ?1",
            params![message_pk],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(tid) = thread_id {
        threading::recompute_thread(&tx, tid)?;
    }
    tx.commit()
}

/// The most of a message's headers that is kept: beyond that they are not
/// what anybody would look at.
const MAX_HEADERS: usize = 64 * 1024;

/// Keep the headers of a message as they came, for whoever has to find out
/// where it came from or what held it up.
pub fn keep_headers(conn: &Connection, message_pk: i64, raw: &[u8]) -> rusqlite::Result<()> {
    let end = raw
        .windows(2)
        .enumerate()
        .find(|(i, two)| two == b"\n\n" || (*two == b"\n\r" && raw.get(i + 2) == Some(&b'\n')))
        .map_or(raw.len(), |(i, _)| i + 1);
    let headers = String::from_utf8_lossy(&raw[..end.min(MAX_HEADERS)]);
    conn.execute(
        "INSERT INTO message_bodies (message_id, headers_raw) VALUES (?1, ?2)
         ON CONFLICT(message_id) DO UPDATE SET headers_raw = excluded.headers_raw",
        params![message_pk, headers],
    )?;
    Ok(())
}

/// The same back; `None` for mail from before they were kept, and for mail
/// that was imported.
pub fn headers(conn: &Connection, message_pk: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT headers_raw FROM message_bodies WHERE message_id = ?1",
        [message_pk],
        |r| r.get(0),
    )
    .optional()
    .map(Option::flatten)
}

/// Optimistically mirror an edited server draft onto its local message row so
/// the list and a reopen show the new content before the write-back to the IMAP
/// Drafts folder lands. Overwrites subject/snippet/body (drafts are plain text,
/// so the HTML body is cleared) and keeps FTS + the thread snippet coherent.
pub fn patch_local_draft(
    conn: &mut Connection,
    message_id: i64,
    subject: &str,
    body: &str,
    // To, Cc and Bcc, as far as they are addresses yet.
    recipients: [&[Address]; 3],
) -> rusqlite::Result<()> {
    let snippet: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let snippet: String = snippet.chars().take(200).collect();
    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE messages SET subject = ?2, snippet = ?3, to_addrs = ?4, cc_addrs = ?5,
                             bcc_addrs = ?6 WHERE id = ?1",
        params![
            message_id,
            subject,
            snippet,
            queries::addresses_to_json(recipients[0]),
            queries::addresses_to_json(recipients[1]),
            queries::addresses_to_json(recipients[2])
        ],
    )?;
    tx.execute(
        "INSERT INTO message_bodies (message_id, body_html, body_text)
         VALUES (?1, NULL, ?2)
         ON CONFLICT(message_id) DO UPDATE SET body_html = NULL, body_text = excluded.body_text",
        params![message_id, body],
    )?;
    queries::fts_index_body(&tx, message_id, body)?;
    let thread_id: Option<i64> = tx
        .query_row(
            "SELECT thread_id FROM messages WHERE id = ?1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(tid) = thread_id {
        threading::recompute_thread(&tx, tid)?;
    }
    tx.commit()
}

pub fn get_body(
    conn: &Connection,
    message_pk: i64,
) -> rusqlite::Result<Option<(Option<String>, Option<String>)>> {
    conn.query_row(
        "SELECT body_html, body_text FROM message_bodies WHERE message_id = ?1",
        params![message_pk],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// A cached AI translation of a body, in the same `(html, text)` shape the
/// render path already understands — so it can stand in for the original and go
/// through exactly the same sanitize and image-policy pipeline.
pub struct Translation {
    pub html: Option<String>,
    pub text: Option<String>,
    /// Translated subject line, shown as the pane's heading.
    pub subject: Option<String>,
    /// Part of the message is still in its original language: either it outran
    /// one request's budget, or the reply came back short of the segments it was
    /// asked for.
    pub truncated: bool,
}

pub fn get_translation(
    conn: &Connection,
    message_pk: i64,
    lang: &str,
) -> rusqlite::Result<Option<Translation>> {
    conn.query_row(
        "SELECT body_html, body_text, subject, truncated FROM message_translations
         WHERE message_id = ?1 AND lang = ?2",
        params![message_pk, lang],
        |r| {
            Ok(Translation {
                html: r.get(0)?,
                text: r.get(1)?,
                subject: r.get(2)?,
                truncated: r.get::<_, i64>(3)? != 0,
            })
        },
    )
    .optional()
}

pub fn set_translation(
    conn: &Connection,
    message_pk: i64,
    lang: &str,
    translation: &Translation,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO message_translations (message_id, lang, body_html, body_text, subject,
                                           truncated, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, unixepoch())
         ON CONFLICT(message_id, lang) DO UPDATE SET body_html = excluded.body_html,
                                                     body_text = excluded.body_text,
                                                     subject   = excluded.subject,
                                                     truncated = excluded.truncated,
                                                     created_at = excluded.created_at",
        params![
            message_pk,
            lang,
            translation.html,
            translation.text,
            translation.subject,
            translation.truncated as i64
        ],
    )?;
    Ok(())
}

/// 0 = no body cached, 1 = cached, 2 = fetched and there was nothing to show.
///
/// Rows written before [`set_body`] learned to tell 1 from 2 can claim a body
/// they do not have — a parse that came out empty used to be indistinguishable
/// from a real one, and nothing ever fetched them again. Report those as 0 so
/// they get one more chance; a genuine 2 stays put.
pub fn body_state(conn: &Connection, message_pk: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT CASE
                  WHEN m.body_state = 1
                   AND coalesce(length(b.body_html), 0) = 0
                   AND coalesce(length(b.body_text), 0) = 0
                  THEN 0 ELSE m.body_state END
           FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
          WHERE m.id = ?1",
        params![message_pk],
        |r| r.get(0),
    )
    .optional()
}

/// The files a message came with, as SQL over `attachments`: all but the
/// pictures its text shows. Mail stored by an earlier version may call a file
/// a picture that nothing in the text refers to.
const LISTED: &str = "message_id = ?1 AND (is_inline = 0 OR (
         COALESCE(content_id, '') <> '' AND NOT EXISTS (
             SELECT 1 FROM message_bodies b WHERE b.message_id = ?1
              AND (instr(lower(b.body_html), 'cid:' || lower(content_id)) > 0
                   OR instr(lower(b.body_html),
                            'cid:' || lower(replace(content_id, '@', '%40'))) > 0))))";

/// The id below which [`file_pictures_some`] has yet to look; 0 when done.
const PICTURES_KEY: &str = "pictures_filed_below";

/// Go through mail stored by earlier versions, newest first, for at most
/// `budget`: a picture the text does not show is a file, and a file without a
/// name gets one. Only then do the paperclip, the filter and the search know
/// of it. Returns whether there is more.
pub fn file_pictures_some(
    conn: &mut Connection,
    budget: std::time::Duration,
) -> rusqlite::Result<bool> {
    let started = std::time::Instant::now();
    let below = super::queries::get_setting(conn, PICTURES_KEY)?.and_then(|v| v.parse().ok());
    let mut next: i64 = below.unwrap_or(i64::MAX);
    if next == 0 {
        return Ok(false);
    }
    let tx = conn.transaction()?;
    while next > 0 && started.elapsed() < budget {
        next = tx
            .prepare_cached(
                "SELECT COALESCE(MAX(a.message_id), 0) FROM attachments a
                 WHERE a.message_id < ?1
                   AND (a.is_inline = 1 OR COALESCE(a.filename, '') = '')",
            )?
            .query_row([next], |r| r.get(0))?;
        let filed = tx
            .prepare_cached(&format!(
                "UPDATE attachments SET is_inline = 0
                 WHERE is_inline = 1 AND {LISTED}
                   AND EXISTS (SELECT 1 FROM message_bodies b WHERE b.message_id = ?1)"
            ))?
            .execute([next])?;
        if filed > 0 {
            tx.prepare_cached("UPDATE messages SET has_attachments = 1 WHERE id = ?1")?
                .execute([next])?;
        }
        let nameless: Vec<(i64, Option<String>)> = tx
            .prepare_cached(
                "SELECT id, mime_type FROM attachments
                 WHERE message_id = ?1 AND is_inline = 0 AND COALESCE(filename, '') = ''",
            )?
            .query_map([next], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, mime) in nameless {
            if let Some(name) = crate::mail::parse::name_for(mime.as_deref()) {
                tx.execute(
                    "UPDATE attachments SET filename = ?2 WHERE id = ?1",
                    params![id, name],
                )?;
            }
        }
    }
    super::queries::set_setting(&tx, PICTURES_KEY, &next.to_string())?;
    tx.commit()?;
    Ok(next > 0)
}

pub fn list_attachments(
    conn: &Connection,
    message_pk: i64,
) -> rusqlite::Result<Vec<AttachmentMeta>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT id, message_id, filename, mime_type, size, is_inline
         FROM attachments WHERE {LISTED} ORDER BY id"
    ))?;
    let rows = stmt
        .query_map(params![message_pk], |r| {
            Ok(AttachmentMeta {
                id: r.get(0)?,
                message_id: r.get(1)?,
                filename: r.get(2)?,
                mime_type: r.get(3)?,
                size: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                is_inline: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A non-inline attachment with its on-disk cache path — enough for the AI
/// layer to read the bytes and extract/attach content.
pub struct AttachmentContent {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: i64,
    pub cache_path: Option<String>,
}

/// Real (non-inline) attachments of a message, with cache paths. Inline `cid:`
/// parts (email logos etc.) are excluded — same filter as `list_attachments`.
pub fn list_attachment_files(
    conn: &Connection,
    message_pk: i64,
) -> rusqlite::Result<Vec<AttachmentContent>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT filename, mime_type, size, cache_path
         FROM attachments WHERE {LISTED} ORDER BY id"
    ))?;
    let rows = stmt
        .query_map(params![message_pk], |r| {
            Ok(AttachmentContent {
                filename: r.get(0)?,
                mime_type: r.get(1)?,
                size: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                cache_path: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Whether a file of this message could not be written when it was stored.
pub fn has_unwritten_files(conn: &Connection, message_pk: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM attachments WHERE message_id = ?1 AND cache_path IS NULL")?
        .exists(params![message_pk])
}

pub struct AttachmentFile {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub cache_path: Option<String>,
}

pub fn get_attachment(conn: &Connection, id: i64) -> rusqlite::Result<Option<AttachmentFile>> {
    conn.query_row(
        "SELECT filename, mime_type, cache_path FROM attachments WHERE id = ?1",
        params![id],
        |r| {
            Ok(AttachmentFile {
                filename: r.get(0)?,
                mime_type: r.get(1)?,
                cache_path: r.get(2)?,
            })
        },
    )
    .optional()
}

pub fn get_attachment_by_cid(
    conn: &Connection,
    message_pk: i64,
    content_id: &str,
) -> rusqlite::Result<Option<AttachmentFile>> {
    conn.query_row(
        // Content ids are compared without regard to case: the address the
        // reading pane asks by is lower-cased on its way through the cleaner,
        // while Outlook writes its ids with capitals (`…@01DC7310.8A2B3C40`).
        "SELECT filename, mime_type, cache_path FROM attachments
         WHERE message_id = ?1 AND content_id = ?2 COLLATE NOCASE",
        params![message_pk, content_id],
        |r| {
            Ok(AttachmentFile {
                filename: r.get(0)?,
                mime_type: r.get(1)?,
                cache_path: r.get(2)?,
            })
        },
    )
    .optional()
}

/// The parts of a message that carry a content id — the ones its HTML may
/// show as `cid:` pictures: the id as the message wrote it, and where the
/// part is cached.
pub fn list_cid_files(
    conn: &Connection,
    message_pk: i64,
) -> rusqlite::Result<Vec<(String, Option<String>)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT content_id, cache_path FROM attachments
         WHERE message_id = ?1 AND content_id IS NOT NULL ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![message_pk], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The address an answer goes to: the one the sender asked for in `Reply-To`,
/// or else the one the message came from. A `Reply-To` that is no address, or
/// is the user's own (a scanner set up to say so), is passed over.
pub fn answer_to(from: Option<&str>, reply_to: Option<&str>, own: &str) -> Option<String> {
    let asked = reply_to.map(str::trim).filter(|a| {
        a.split_once('@')
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty())
            && !a.contains(|c: char| c.is_whitespace() || "<>,;".contains(c))
            && !a.eq_ignore_ascii_case(own)
    });
    asked.or(from).map(str::to_string)
}

/// Who a reply is addressed to. To mail of one's own — asking again, adding
/// something — that is whoever it went to, not oneself.
pub fn answer_goes_to(
    from: Option<&str>,
    reply_to: Option<&str>,
    own: &str,
    sent_to: &[Address],
) -> Vec<String> {
    let answer = answer_to(from, reply_to, own);
    if answer
        .as_deref()
        .is_some_and(|a| a.eq_ignore_ascii_case(own))
    {
        let others: Vec<String> = sent_to
            .iter()
            .filter(|a| !a.addr.eq_ignore_ascii_case(own))
            .map(|a| a.addr.clone())
            .collect();
        if !others.is_empty() {
            return others;
        }
    }
    answer.into_iter().collect()
}

fn row_to_meta(r: &rusqlite::Row) -> rusqlite::Result<MessageMeta> {
    let to_json: Option<String> = r.get(6)?;
    let cc_json: Option<String> = r.get(7)?;
    let list_unsubscribe: Option<String> = r.get(14)?;
    let from_addr = r.get::<_, Option<String>>(5)?.unwrap_or_default();
    let reply_to: Option<String> = r.get(17)?;
    let own: Option<String> = r.get(18)?;
    let reply_to = answer_to(
        Some(&from_addr),
        reply_to.as_deref(),
        &own.unwrap_or_default(),
    )
    .filter(|a| !a.eq_ignore_ascii_case(&from_addr));
    Ok(MessageMeta {
        id: r.get(0)?,
        folder_id: r.get(1)?,
        thread_id: r.get(2)?,
        subject: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        from: Address {
            name: r.get(4)?,
            addr: from_addr,
        },
        reply_to,
        to: addresses_from_json(to_json.as_deref()),
        cc: addresses_from_json(cc_json.as_deref()),
        bcc: addresses_from_json(r.get::<_, Option<String>>(19)?.as_deref()),
        date: r.get(8)?,
        snippet: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
        is_read: r.get(10)?,
        is_starred: r.get(11)?,
        has_attachments: r.get(12)?,
        body_state: r.get(13)?,
        can_unsubscribe: list_unsubscribe.is_some(),
    })
}

/// Of several copies of one message, which one is shown.
#[derive(Debug, Default, Clone, Copy)]
pub struct Wanted {
    /// The one that was clicked.
    pub message: Option<i64>,
    /// Or else the one in the folder that is open.
    pub folder: Option<i64>,
}

/// All messages of a thread, oldest first. Of a message that is there several
/// times (under each label of Gmail, or sent and received) one is shown. It
/// takes more than one Message-ID to be the same message: there are machines
/// that write the same one on everything, and anyone can write another's.
pub fn get_thread(
    conn: &Connection,
    thread_id: i64,
    wanted: Wanted,
) -> rusqlite::Result<Option<ThreadDetail>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, folder_id, thread_id, subject, from_name, from_addr, to_addrs, cc_addrs,
                date, snippet, is_read, is_starred, has_attachments, body_state,
                list_unsubscribe, list_unsubscribe_one_click, message_id, reply_to_addr,
                (SELECT email FROM accounts WHERE accounts.id = messages.account_id), bcc_addrs
         FROM messages WHERE thread_id = ?1 ORDER BY date, id",
    )?;
    let mut seen: HashMap<_, usize> = HashMap::new();
    let mut messages: Vec<MessageMeta> = Vec::new();
    // An unread one that is not shown would stay unread for good.
    let rank = |m: &MessageMeta| {
        (
            Some(m.id) == wanted.message,
            Some(m.folder_id) == wanted.folder,
            !m.is_read,
        )
    };
    let rows = stmt.query_map(params![thread_id], |r| {
        let meta = row_to_meta(r)?;
        let msgid: Option<String> = r.get(16)?;
        Ok((meta, msgid))
    })?;
    for row in rows {
        let (meta, msgid) = row?;
        let Some(msgid) = msgid else {
            messages.push(meta);
            continue;
        };
        let key = (
            msgid,
            meta.from.addr.to_lowercase(),
            meta.subject.clone(),
            meta.date,
        );
        match seen.entry(key) {
            Entry::Vacant(place) => {
                place.insert(messages.len());
                messages.push(meta);
            }
            Entry::Occupied(twin) => {
                let shown = &mut messages[*twin.get()];
                if rank(&meta) > rank(shown) {
                    *shown = meta;
                }
            }
        }
    }
    if messages.is_empty() {
        return Ok(None);
    }
    let subject = messages
        .last()
        .map(|m| m.subject.clone())
        .unwrap_or_default();
    Ok(Some(ThreadDetail {
        id: thread_id,
        subject,
        messages,
    }))
}

/// Message ids → their (folder, account, imap uid) coordinates, grouped per
/// folder. Resolved at enqueue time because the local rows may disappear
/// right after (archive/delete are optimistic).
pub struct FolderUids {
    pub account_id: String,
    pub folder_id: i64,
    pub imap_name: String,
    pub uids: Vec<u32>,
    /// What the uids are good for: see `Engine::execute_op`.
    pub uidvalidity: Option<i64>,
}

pub fn resolve_uids(conn: &Connection, message_ids: &[i64]) -> rusqlite::Result<Vec<FolderUids>> {
    let mut by_folder: HashMap<i64, FolderUids> = HashMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT m.folder_id, m.account_id, f.imap_name, m.uid, f.uidvalidity
         FROM messages m JOIN folders f ON f.id = m.folder_id
         WHERE m.id = ?1",
    )?;
    for id in message_ids {
        let row: Option<(i64, String, String, u32, Option<i64>)> = stmt
            .query_row(params![id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        if let Some((folder_id, account_id, imap_name, uid, uidvalidity)) = row {
            by_folder
                .entry(folder_id)
                .or_insert_with(|| FolderUids {
                    account_id,
                    folder_id,
                    imap_name,
                    uids: Vec::new(),
                    uidvalidity,
                })
                .uids
                .push(uid);
        }
    }
    Ok(by_folder.into_values().collect())
}

/// Optimistic flag change. Returns affected thread + folder ids.
pub fn set_flag_local(
    conn: &mut Connection,
    message_ids: &[i64],
    flag: &str, // 'seen' | 'flagged'
    on: bool,
) -> rusqlite::Result<()> {
    let column = match flag {
        "seen" => "is_read",
        _ => "is_starred",
    };
    let tx = conn.transaction()?;
    let mut threads = HashSet::new();
    let mut folders = HashSet::new();
    for id in message_ids {
        tx.execute(
            &format!("UPDATE messages SET {column} = ?2 WHERE id = ?1"),
            params![id, on],
        )?;
        let row: Option<(Option<i64>, i64)> = tx
            .query_row(
                "SELECT thread_id, folder_id FROM messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((tid, fid)) = row {
            if let Some(tid) = tid {
                threads.insert(tid);
            }
            folders.insert(fid);
        }
    }
    for tid in threads {
        threading::recompute_thread(&tx, tid)?;
    }
    for fid in folders {
        queries::recompute_folder_unread(&tx, fid)?;
    }
    tx.commit()
}

/// Optimistic removal (archive/delete). Deletes local rows and cleans FTS;
/// the server catches up via the ops queue.
pub fn remove_messages_local(conn: &mut Connection, message_ids: &[i64]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    let mut threads = HashSet::new();
    let mut folders = HashSet::new();
    for id in message_ids {
        let row: Option<(Option<i64>, i64)> = tx
            .query_row(
                "SELECT thread_id, folder_id FROM messages WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((tid, fid)) = row else { continue };
        tx.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![id])?;
        tx.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
        if let Some(tid) = tid {
            threads.insert(tid);
        }
        folders.insert(fid);
    }
    for tid in threads {
        threading::recompute_thread(&tx, tid)?;
    }
    for fid in folders {
        queries::recompute_folder_unread(&tx, fid)?;
    }
    tx.commit()
}

/// Cache path of the calendar part of a message, if any. Prefers the true
/// `text/calendar` MIME part over `.ics` file attachments from odd senders.
pub fn find_calendar_part(conn: &Connection, message_pk: i64) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT cache_path FROM attachments
         WHERE message_id = ?1
           AND (mime_type LIKE 'text/calendar%' OR mime_type = 'application/ics'
                OR filename LIKE '%.ics')
         ORDER BY (mime_type LIKE 'text/calendar%') DESC LIMIT 1",
        params![message_pk],
        |r| r.get(0),
    )
    .optional()
}

/// The user's stored RSVP ('ACCEPTED' | 'DECLINED' | 'TENTATIVE') for an event.
pub fn get_rsvp(
    conn: &Connection,
    account_id: &str,
    event_uid: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT partstat FROM invite_rsvps WHERE account_id = ?1 AND event_uid = ?2",
        params![account_id, event_uid],
        |r| r.get(0),
    )
    .optional()
}

pub fn upsert_rsvp(
    conn: &Connection,
    account_id: &str,
    event_uid: &str,
    partstat: &str,
    sequence: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO invite_rsvps (account_id, event_uid, partstat, sequence, responded_at)
         VALUES (?1, ?2, ?3, ?4, unixepoch())
         ON CONFLICT(account_id, event_uid) DO UPDATE SET
           partstat = excluded.partstat, sequence = excluded.sequence,
           responded_at = excluded.responded_at",
        params![account_id, event_uid, partstat, sequence],
    )?;
    Ok(())
}

/// Drop a stored RSVP answer — used to undo an optimistic response whose
/// reply email failed to send after all retries.
pub fn delete_rsvp(conn: &Connection, account_id: &str, event_uid: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM invite_rsvps WHERE account_id = ?1 AND event_uid = ?2",
        params![account_id, event_uid],
    )?;
    Ok(())
}

/// Queue an op the engine leaves alone for `hold_secs` (fork addition), so it
/// can still be taken back: [`take_back`] does so until then. Returns
/// the op's id.
pub fn enqueue_held_op(
    conn: &Connection,
    account_id: &str,
    kind: &str,
    payload: &serde_json::Value,
    hold_secs: i64,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO pending_ops (account_id, kind, payload, created_at, not_before)
         VALUES (?1, ?2, ?3, unixepoch(), unixepoch() + ?4)",
        params![account_id, kind, payload.to_string(), hold_secs],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Take back a letter that has not come due. The engine only starts an op
/// whose hold has run out, and this only takes one whose hold has not, so the
/// two can never both have it. One that was tried and waits for its next turn
/// is not for this: it may be out (see [`stop_waiting`]). The op stays, as one that was not sent: until
/// its draft is sent or thrown away, the letter must not go with its window.
/// Returns the op's payload when it was still held, `None` when it is already
/// the engine's (or gone).
pub fn take_back(conn: &Connection, op_id: i64) -> rusqlite::Result<Option<serde_json::Value>> {
    let payload: Option<String> = conn
        .query_row(
            "UPDATE pending_ops SET state = 'failed',
                    payload = json_set(payload, '$.error', 'undone')
             WHERE id = ?1 AND kind = 'send' AND state = 'pending'
               AND attempts = 0 AND not_before > unixepoch() AND json_valid(payload)
               AND json_extract(payload, '$.maybeOut') IS NULL
             RETURNING payload",
            [op_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(payload.and_then(|p| serde_json::from_str(&p).ok()))
}

/// Take back an op that files mail on the server, which has not come due: the
/// mail is where it was, and is shown again with the next word from there.
/// False when it is too late.
pub fn undo_filing(conn: &mut Connection, op_id: i64) -> rusqlite::Result<bool> {
    let tx = conn.transaction()?;
    let brought = tx.execute(
        &format!(
            "INSERT INTO pending_ops (account_id, kind, payload, created_at, not_before)
             SELECT account_id, ?2, payload, unixepoch(), 0 FROM pending_ops
              WHERE id = ?1 AND state = 'pending' AND kind IN {FILING}
                AND not_before > unixepoch()"
        ),
        params![op_id, BRING_BACK],
    )?;
    if brought > 0 {
        tx.execute("DELETE FROM pending_ops WHERE id = ?1", [op_id])?;
    }
    tx.commit()?;
    Ok(brought > 0)
}

/// Ops that go out through the SMTP server. The rest of the queue is about
/// the mailbox itself and has no reason to wait behind one of these.
const OUTGOING: &str = "('send', 'rsvp', 'unsubscribe', 'receipt')";

/// Ops that take mail out of a folder. Held for a moment, so that they can be
/// taken back, and nothing about the mailbox passes one: a folder deleted
/// right after its mail was moved out is not to go before the mail has. But
/// for what is about single messages by their number: having another one back,
/// and having read the next.
const FILING: &str = "('archive', 'delete', 'junk', 'move')";

pub fn is_outgoing(kind: &str) -> bool {
    OUTGOING.contains(&format!("'{kind}'"))
}

/// An op due now: `(id, kind, payload, attempts)`, oldest first. With
/// `held_up`, the server mail goes out through cannot be reached, and ops that
/// need it are passed over; with `stuck`, all the others are.
pub fn next_op(
    conn: &Connection,
    account_id: &str,
    held_up: bool,
    stuck: bool,
) -> rusqlite::Result<Option<(i64, String, String, i64)>> {
    conn.prepare_cached(&format!(
        "SELECT id, kind, payload, attempts FROM pending_ops AS op
         WHERE account_id = ?1 AND state = 'pending' AND not_before <= unixepoch()
           AND CASE WHEN kind IN {OUTGOING} THEN NOT ?2 ELSE NOT ?3
                    AND (op.kind IN ('set_flag', '{BRING_BACK}')
                         OR NOT EXISTS (SELECT 1 FROM pending_ops held
                                    WHERE held.account_id = ?1 AND held.state = 'pending'
                                      AND held.id < op.id AND held.kind IN {FILING}
                                      AND held.not_before > unixepoch())) END
         ORDER BY id LIMIT 1"
    ))?
    .query_row(params![account_id, held_up, stuck], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
    .optional()
}

/// The op that fetches mail again which could not be moved.
pub const BRING_BACK: &str = "bring_back";

/// How often an op may fail with this error before it is given up on. `None`
/// for one that says nothing about the op: there is no connection, or the
/// account cannot sign in. Given up on, mail archived or written before the
/// user got to typing the new password would be lost to it.
pub fn allowed_failures(kind: &str, code: &str) -> Option<i64> {
    match code {
        "network" | "tls" | "oauth" => None,
        "auth" | "oauth_expired" | "basic_auth_disabled" | "imap_disabled" => None,
        // The letter is out. Given up on, it would be offered as not sent.
        crate::mail::sent::SETTLING => None,
        // Nothing but making room helps, and only the user can do that.
        "disk_full" => Some(1),
        // The server may have taken the message before the line broke, so
        // each further try may be one more copy for everybody in it.
        "send_interrupted" => Some(3),
        // "Not now" (greylisting, a full mailbox): with a minute or more
        // between two tries, this is most of an hour.
        "send_later" => Some(20),
        // The server will not have the folder; it says the same every time.
        "no_folder" => Some(1),
        // The only record of a letter that went out: most of four hours.
        // And mail that is on the server and no longer shown here.
        _ if matches!(kind, crate::mail::sent::FILE_SENT | BRING_BACK) => Some(20),
        _ => Some(5),
    }
}

/// Whether an outgoing op failed over the server or the account, so that the
/// others would fail the same way — and a wrong password tried once for each
/// letter in the queue is how an account gets locked.
pub fn is_about_the_server(code: &str) -> bool {
    (allowed_failures("send", code).is_none() && code != crate::mail::sent::SETTLING)
        || code == "send_sign_in"
}

/// What to keep of the error an op is given up on with. `held:` and a reason
/// is one the composer has words of its own for.
pub fn last_words(e: &SkimError) -> String {
    match e.code() {
        "disk_full" => "held:disk_full".into(),
        "send_sign_in" => "held:sign_in".into(),
        _ => e.to_string(),
    }
}

/// Letters that have been trying to go out for longer than anyone would
/// expect, and still are — or for any time at all, when waiting is no use.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct Waiting {
    pub count: i64,
    /// The first of them, as [`stop_waiting`] takes it.
    pub op: Option<i64>,
    /// What holds them up, when it is something other than the connection:
    /// `certificate` or `sign_in`. Neither goes away by waiting.
    pub reason: Option<String>,
}

pub fn waiting_sends(conn: &Connection) -> rusqlite::Result<Waiting> {
    // One reason at a time, with the letters it is true of.
    let found = conn
        .query_row(
            "SELECT count(*), min(id), json_extract(payload, '$.heldBy') AS reason
             FROM pending_ops
             WHERE kind = 'send' AND state = 'pending' AND json_valid(payload)
               AND (json_extract(payload, '$.heldBy') IS NOT NULL
                    OR created_at <= unixepoch() - 600)
             GROUP BY reason ORDER BY reason IS NULL, min(id) LIMIT 1",
            [],
            |r| {
                Ok(Waiting {
                    count: r.get(0)?,
                    op: r.get(1)?,
                    reason: r.get(2)?,
                })
            },
        )
        .optional()?;
    Ok(found.unwrap_or_default())
}

/// An answer to an invitation takes the place of an earlier one that has not
/// gone out yet: overtaken by it, the earlier would have the last word.
pub fn forget_rsvp(conn: &Connection, account_id: &str, event_uid: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM pending_ops
         WHERE account_id = ?1 AND kind = 'rsvp' AND state = 'pending' AND json_valid(payload)
           AND json_extract(payload, '$.eventUid') = ?2",
        [account_id, event_uid],
    )
    .map(|_| ())
}

/// How many letters have not gone out yet and will, by themselves.
pub fn letters_to_send(conn: &Connection) -> rusqlite::Result<usize> {
    conn.query_row(
        "SELECT count(*) FROM pending_ops WHERE kind = 'send' AND state = 'pending'",
        [],
        |r| r.get(0),
    )
}

/// Stop trying to send a letter and offer it as one that was not sent. Only
/// while the engine is not at it: see `commands::compose::stop_waiting`.
/// Returns its draft.
pub fn stop_waiting(conn: &Connection, op_id: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "UPDATE pending_ops
         SET state = 'failed',
             payload = json_set(payload, '$.error',
                                CASE WHEN json_extract(payload, '$.maybeOut')
                                     THEN 'held:interrupted'
                                     ELSE COALESCE('held:' || json_extract(payload, '$.heldBy'), '')
                                END)
         WHERE id = ?1 AND kind = 'send' AND state = 'pending' AND json_valid(payload)
         RETURNING json_extract(payload, '$.draftId')",
        [op_id],
        |r| r.get(0),
    )
    .optional()
}

/// Note why an op that will be tried again did not get through this time.
pub fn note_held_up(conn: &Connection, op_id: i64, e: &SkimError) -> rusqlite::Result<()> {
    let by = match e.code() {
        "auth" | "oauth_expired" | "basic_auth_disabled" | "send_sign_in" => Some("sign_in"),
        _ if e.to_string().to_ascii_lowercase().contains("certificate") => Some("certificate"),
        _ => None,
    };
    conn.execute(
        "UPDATE pending_ops SET payload = json_set(payload, '$.heldBy', ?2)
         WHERE id = ?1 AND json_valid(payload)
           AND json_extract(payload, '$.heldBy') IS NOT ?2",
        params![op_id, by],
    )?;
    // The server may have it all the same, and that stays so whatever the next
    // tries run into: whoever takes the letter back has to know.
    if e.code() == "send_interrupted" {
        conn.execute(
            "UPDATE pending_ops SET payload = json_set(payload, '$.maybeOut', 1)
             WHERE id = ?1 AND json_valid(payload)",
            params![op_id],
        )?;
    }
    Ok(())
}

/// Count a failure of an op. An outgoing one is then left alone for a minute,
/// so that what is queued behind it gets its turn, and a copy for the Sent
/// folder for longer each time. The others keep their place: "read" and
/// "unread" for one message must not swap.
pub fn count_failure(conn: &Connection, op_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "UPDATE pending_ops SET attempts = attempts + 1,
               not_before = CASE WHEN kind IN {OUTGOING} THEN unixepoch() + 60
                                 WHEN kind IN ('file_sent', 'bring_back')
                                 THEN unixepoch() + 60 * (attempts + 1)
                                 ELSE not_before END
             WHERE id = ?1"
        ),
        params![op_id],
    )?;
    Ok(())
}

/// Give up on moving some mail, and see to it that it is shown again: both or
/// neither, whatever becomes of the connection or the app.
pub fn fail_move(conn: &mut Connection, op_id: i64, error: &str) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO pending_ops (account_id, kind, payload, created_at, not_before)
         SELECT account_id, ?2, payload, unixepoch(), 0 FROM pending_ops WHERE id = ?1",
        params![op_id, BRING_BACK],
    )?;
    fail_op(&tx, op_id, error)?;
    tx.commit()
}

/// Give up on an op for good, keeping what it failed with.
pub fn fail_op(conn: &Connection, op_id: i64, error: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE pending_ops
         SET state = 'failed',
             payload = CASE WHEN json_valid(payload)
                            THEN json_set(payload, '$.error',
                                          CASE WHEN json_extract(payload, '$.maybeOut')
                                               THEN 'held:interrupted' ELSE ?2 END)
                            ELSE payload END
         WHERE id = ?1",
        params![op_id, error],
    )?;
    Ok(())
}

pub fn enqueue_op(
    conn: &Connection,
    account_id: &str,
    kind: &str,
    payload: &serde_json::Value,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO pending_ops (account_id, kind, payload, created_at)
         VALUES (?1, ?2, ?3, unixepoch())",
        params![account_id, kind, payload.to_string()],
    )?;
    Ok(())
}

#[cfg(test)]
mod translation_tests {
    use super::*;
    use crate::db::Db;

    fn seed_message(conn: &Connection) -> i64 {
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count,
                                  sort_order)
             VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0)",
            [],
        )
        .unwrap();
        let folder: i64 = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO messages (account_id, folder_id, uid, date, is_read, is_starred,
                                   has_attachments, body_state)
             VALUES ('a1', ?1, 1, 0, 0, 0, 0, 1)",
            params![folder],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn round_trips_and_overwrites() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let id = seed_message(conn);
            set_translation(
                conn,
                id,
                "ru",
                &Translation {
                    html: Some("<p>Привет</p>".into()),
                    text: None,
                    subject: Some("Тема".into()),
                    truncated: true,
                },
            )?;

            let got = get_translation(conn, id, "ru")?.expect("cached");
            assert_eq!(got.html.as_deref(), Some("<p>Привет</p>"));
            assert_eq!(got.subject.as_deref(), Some("Тема"));
            assert!(got.truncated);
            assert!(get_translation(conn, id, "de")?.is_none());

            // Re-translating replaces rather than failing on the primary key.
            set_translation(
                conn,
                id,
                "ru",
                &Translation {
                    html: Some("<p>Здравствуйте</p>".into()),
                    text: None,
                    subject: None,
                    truncated: false,
                },
            )?;
            let got = get_translation(conn, id, "ru")?.expect("cached");
            assert_eq!(got.html.as_deref(), Some("<p>Здравствуйте</p>"));
            assert_eq!(got.subject, None);
            assert!(!got.truncated);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn goes_away_with_the_message() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let id = seed_message(conn);
            set_translation(
                conn,
                id,
                "ru",
                &Translation {
                    html: None,
                    text: Some("Привет".into()),
                    subject: None,
                    truncated: false,
                },
            )?;
            conn.execute("DELETE FROM messages WHERE id = ?1", params![id])?;
            assert!(get_translation(conn, id, "ru")?.is_none());
            Ok(())
        })
        .unwrap();
    }
}

#[cfg(test)]
mod answer_to_tests {
    use super::answer_to;

    #[test]
    fn an_answer_goes_where_the_sender_asked() {
        let to = |reply_to| answer_to(Some("erp@pci.co.id"), reply_to, "me@pci.co.id");
        assert_eq!(to(Some("ann@pci.co.id")).as_deref(), Some("ann@pci.co.id"));
        assert_eq!(
            to(Some(" ann@pci.co.id ")).as_deref(),
            Some("ann@pci.co.id")
        );
        for useless in [
            None,
            Some(""),
            Some("nobody"),
            Some("@pci.co.id"),
            Some("a@x.com, b@y.com"),
            Some("ME@pci.co.id"),
        ] {
            assert_eq!(to(useless).as_deref(), Some("erp@pci.co.id"), "{useless:?}");
        }
        assert_eq!(answer_to(None, None, "me@pci.co.id"), None);
    }
}

#[cfg(test)]
mod held_op_tests {
    use super::*;
    use crate::db::Db;

    fn account(conn: &Connection) {
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
            [],
        )
        .unwrap();
    }

    /// What the engine would pick next, by the query it uses.
    fn due(conn: &Connection) -> Option<i64> {
        use rusqlite::OptionalExtension;
        conn.query_row(
            "SELECT id FROM pending_ops
             WHERE account_id = 'a1' AND state = 'pending' AND not_before <= unixepoch()
             ORDER BY id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
    }

    #[test]
    fn a_held_send_waits_and_can_be_taken_back() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            account(conn);
            let held =
                enqueue_held_op(conn, "a1", "send", &serde_json::json!({ "draftId": 7 }), 10)?;
            // The engine passes it over, but not the ops queued after it.
            assert_eq!(due(conn), None);
            enqueue_op(conn, "a1", "star", &serde_json::json!({}))?;
            assert!(due(conn).is_some_and(|id| id != held));
            // Only the kind it was queued as can take it back.
            let payload = take_back(conn, held)?.expect("still held");
            assert_eq!(payload["draftId"], 7);
            assert_eq!(take_back(conn, held)?, None, "only once");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_letter_that_cannot_go_out_does_not_hold_up_the_rest() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            account(conn);
            let nothing = serde_json::json!({});
            for kind in ["send", "archive", "receipt", "send", "delete"] {
                enqueue_op(conn, "a1", kind, &nothing)?;
            }
            let kinds = |conn: &Connection, held_up: bool| -> Vec<String> {
                let tx = conn.unchecked_transaction().unwrap();
                let mut out = Vec::new();
                while let Some((id, kind, _, _)) = next_op(&tx, "a1", held_up, false).unwrap() {
                    tx.execute("DELETE FROM pending_ops WHERE id = ?1", [id])
                        .unwrap();
                    out.push(kind);
                }
                tx.rollback().unwrap();
                out
            };
            assert_eq!(
                kinds(conn, false),
                ["send", "archive", "receipt", "send", "delete"]
            );
            assert_eq!(kinds(conn, true), ["archive", "delete"]);

            // One that failed steps aside for the next and keeps its count.
            let first = next_op(conn, "a1", false, false)?.unwrap().0;
            count_failure(conn, first)?;
            assert_eq!(kinds(conn, false), ["archive", "receipt", "send", "delete"]);
            conn.execute("UPDATE pending_ops SET not_before = 0", [])?;
            assert_eq!(next_op(conn, "a1", false, false)?.unwrap().3, 1);
            // While the mailbox cannot be reached, letters do not wait for it.
            let letter = next_op(conn, "a1", false, true)?.unwrap();
            assert!(is_outgoing(&letter.1), "{}", letter.1);
            assert!(next_op(conn, "a1", true, true)?.is_none());
            // What changes the mailbox keeps its place.
            let archive = next_op(conn, "a1", true, false)?.unwrap();
            count_failure(conn, archive.0)?;
            let again = next_op(conn, "a1", true, false)?.unwrap();
            assert_eq!((again.0, again.3), (archive.0, 1));
            Ok(())
        })
        .unwrap();
        for kind in ["send", "rsvp", "unsubscribe", "receipt"] {
            assert!(is_outgoing(kind));
        }
        for kind in ["save_draft", "archive", "move", "seen"] {
            assert!(!is_outgoing(kind));
        }
        for code in ["network", "auth", "oauth_expired", "imap_disabled"] {
            assert_eq!(allowed_failures("send", code), None, "{code}");
        }
        assert_eq!(allowed_failures("send", "send_interrupted"), Some(3));
        assert_eq!(allowed_failures("send", "send"), Some(5));
        assert_eq!(allowed_failures("file_sent", "no_folder"), Some(1));
        assert_eq!(allowed_failures("file_sent", "db"), Some(20));
        assert_eq!(allowed_failures("send", "settling"), None);
        assert_eq!(allowed_failures("send", "disk_full"), Some(1));
        // The next letter is only spared what it would run into as well.
        for (code, all) in [
            ("network", true),
            ("oauth", true),
            ("send_sign_in", true),
            ("send", false),
            ("settling", false),
            ("send_later", false),
            ("send_interrupted", false),
        ] {
            assert_eq!(is_about_the_server(code), all, "{code}");
        }
    }

    #[test]
    fn a_letter_still_waiting_after_ten_minutes_is_counted() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            account(conn);
            for kind in ["send", "receipt", "send"] {
                enqueue_op(conn, "a1", kind, &serde_json::json!({}))?;
            }
            assert_eq!(waiting_sends(conn)?.count, 0);
            conn.execute("UPDATE pending_ops SET created_at = created_at - 601", [])?;
            assert_eq!(waiting_sends(conn)?.count, 2);
            let op = next_op(conn, "a1", false, false)?.unwrap().0;
            // What does not go away by waiting is named.
            for (code, text, reason) in [
                (
                    "network",
                    "invalid peer certificate: UnknownIssuer",
                    Some("certificate"),
                ),
                ("auth", "no", Some("sign_in")),
                ("network", "timed out", None),
            ] {
                note_held_up(conn, op, &SkimError::other(code, text))?;
                let waiting = waiting_sends(conn)?;
                assert_eq!(waiting.reason.as_deref(), reason);
                let n = if reason.is_some() { 1 } else { 2 };
                assert_eq!((waiting.count, waiting.op), (n, Some(op)), "{reason:?}");
            }
            fail_op(conn, op, "550")?;
            assert_eq!(
                waiting_sends(conn)?.count,
                1,
                "that one is reported as not sent"
            );
            // One that waiting is no use to is said at once, and can be had back.
            let payload = serde_json::json!({ "draftId": 7 });
            let new = enqueue_held_op(conn, "a1", "send", &payload, 0)?;
            note_held_up(conn, new, &SkimError::other("send_sign_in", "535"))?;
            assert_eq!(waiting_sends(conn)?.op, Some(new));
            assert_eq!(stop_waiting(conn, new)?, Some(7));
            assert_eq!(stop_waiting(conn, new)?, None, "no longer waiting");
            let error: String = conn.query_row(
                "SELECT json_extract(payload, '$.error') FROM pending_ops WHERE id = ?1",
                [new],
                |r| r.get(0),
            )?;
            assert_eq!(error, "held:sign_in");
            // It may have arrived, whatever went wrong since.
            let maybe = enqueue_held_op(conn, "a1", "send", &payload, 0)?;
            note_held_up(conn, maybe, &SkimError::other("send_interrupted", "reset"))?;
            note_held_up(conn, maybe, &SkimError::other("auth", "no"))?;
            stop_waiting(conn, maybe)?;
            let error: String = conn.query_row(
                "SELECT json_extract(payload, '$.error') FROM pending_ops WHERE id = ?1",
                [maybe],
                |r| r.get(0),
            )?;
            assert_eq!(error, "held:interrupted");
            let maybe = enqueue_held_op(conn, "a1", "send", &payload, 0)?;
            note_held_up(conn, maybe, &SkimError::other("send_interrupted", "reset"))?;
            fail_op(conn, maybe, "550 no")?;
            let error: String = conn.query_row(
                "SELECT json_extract(payload, '$.error') FROM pending_ops WHERE id = ?1",
                [maybe],
                |r| r.get(0),
            )?;
            assert_eq!(
                error, "held:interrupted",
                "the last answer is not the whole story"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn mail_that_could_not_be_moved_is_asked_for_again() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            account(conn);
            let payload = serde_json::json!({ "imapName": "INBOX", "folderId": 1, "uids": [4, 5] });
            enqueue_op(conn, "a1", "delete", &payload)?;
            let op = next_op(conn, "a1", false, false)?.unwrap().0;
            fail_move(conn, op, "NO")?;
            let (again, kind, payload, _) = next_op(conn, "a1", false, false)?.unwrap();
            assert_eq!(kind, BRING_BACK);
            assert!(payload.contains("[4,5]"), "{payload}");
            // It waits its turn when that does not work either.
            count_failure(conn, again)?;
            assert!(next_op(conn, "a1", false, false)?.is_none());
            assert_eq!(allowed_failures(BRING_BACK, "imap"), Some(20));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn headers_are_kept_as_they_came() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            account(conn);
            conn.execute_batch(
                "INSERT INTO folders (id, account_id, imap_name, display_name) VALUES (1, 'a1', 'I', 'I');
                 INSERT INTO messages (id, account_id, folder_id, uid, date) VALUES (1, 'a1', 1, 1, 0);",
            )?;
            set_body(conn, 1, None, Some("text"), "", &[])?;
            assert_eq!(headers(conn, 1)?, None);
            for (raw, kept) in [
                ("Received: a\r\n\tb\r\nSubject: x\r\n\r\nbody\r\n\r\nmore", "Received: a\r\n\tb\r\nSubject: x\r\n"),
                ("Subject: x\n\nbody", "Subject: x\n"),
                ("Subject: no body", "Subject: no body"),
            ] {
                keep_headers(conn, 1, raw.as_bytes())?;
                assert_eq!(headers(conn, 1)?.as_deref(), Some(kept));
            }
            keep_headers(conn, 1, &vec![b'x'; 2 * MAX_HEADERS])?;
            assert_eq!(headers(conn, 1)?.unwrap().len(), MAX_HEADERS);
            assert_eq!(headers(conn, 2)?, None);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn filed_mail_is_taken_back_until_its_hold_is_over() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            account(conn);
            let mail = serde_json::json!({ "folderId": 1, "uids": [4] });
            let held = enqueue_held_op(conn, "a1", "move", &mail, 60)?;
            enqueue_op(conn, "a1", "delete_folder", &serde_json::json!({}))?;
            enqueue_op(conn, "a1", "send", &serde_json::json!({}))?;
            // The folder waits for its mail to be out; a letter does not.
            let (sent, kind, ..) = next_op(conn, "a1", false, false)?.unwrap();
            assert_eq!(kind, "send");
            conn.execute("DELETE FROM pending_ops WHERE id = ?1", [sent])?;
            assert!(next_op(conn, "a1", false, false)?.is_none());
            // Taken back, it is fetched again, and nothing is left to wait for.
            assert!(undo_filing(conn, held)?);
            assert!(!undo_filing(conn, held)?, "once");
            let (_, kind, ..) = next_op(conn, "a1", false, false)?.unwrap();
            assert_eq!(kind, "delete_folder");
            conn.execute("DELETE FROM pending_ops WHERE kind = 'delete_folder'", [])?;
            let (_, kind, payload, _) = next_op(conn, "a1", false, false)?.unwrap();
            assert_eq!(kind, BRING_BACK);
            assert!(payload.contains("[4]"), "{payload}");
            // While another is held, a folder waits; "read" and mail that is
            // had back do not.
            conn.execute("DELETE FROM pending_ops", [])?;
            enqueue_held_op(conn, "a1", "delete", &mail, 60)?;
            let second = enqueue_held_op(conn, "a1", "delete", &mail, 60)?;
            enqueue_op(conn, "a1", "rename_folder", &serde_json::json!({}))?;
            assert!(next_op(conn, "a1", false, false)?.is_none());
            enqueue_op(conn, "a1", "set_flag", &serde_json::json!({}))?;
            let (read, kind, ..) = next_op(conn, "a1", false, false)?.unwrap();
            assert_eq!(kind, "set_flag");
            conn.execute("DELETE FROM pending_ops WHERE id = ?1", [read])?;
            assert!(undo_filing(conn, second)?);
            assert_eq!(next_op(conn, "a1", false, false)?.unwrap().1, BRING_BACK);
            // Come due, it is the engine's.
            let due = enqueue_held_op(conn, "a1", "archive", &mail, 0)?;
            assert!(!undo_filing(conn, due)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_send_whose_hold_ran_out_is_the_engines() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            account(conn);
            let op = enqueue_held_op(conn, "a1", "send", &serde_json::json!({ "draftId": 7 }), 0)?;
            assert_eq!(due(conn), Some(op));
            assert_eq!(take_back(conn, op)?, None);
            assert_eq!(due(conn), Some(op), "still queued for the engine");
            // Tried, and waiting for its next turn: it may be out already, and
            // is not simply "undone".
            note_held_up(conn, op, &SkimError::other("send_interrupted", "x"))?;
            count_failure(conn, op)?;
            assert_eq!(due(conn), None);
            assert_eq!(take_back(conn, op)?, None);
            assert_eq!(stop_waiting(conn, op)?, Some(7));
            let payload: String =
                conn.query_row("SELECT payload FROM pending_ops", [], |r| r.get(0))?;
            assert!(payload.contains("held:interrupted"), "{payload}");
            Ok(())
        })
        .unwrap();
    }
}

#[cfg(test)]
mod cid_tests {
    use super::*;
    use crate::db::Db;

    /// The whole way an inline picture is asked for: the cleaner writes the
    /// address, the protocol handler reads it back, the row is looked up.
    #[test]
    fn a_picture_is_found_whatever_case_its_id_was_written_in() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0);
                 INSERT INTO folders (id, account_id, imap_name, role, display_name, unread_count,
                                      sort_order)
                 VALUES (1, 'a1', 'INBOX', 'inbox', 'Inbox', 0, 0);
                 INSERT INTO messages (id, account_id, folder_id, uid, date, is_read, is_starred,
                                       has_attachments, body_state)
                 VALUES (7, 'a1', 1, 1, 0, 0, 0, 1, 1);
                 INSERT INTO attachments (message_id, part_id, filename, mime_type, size,
                                          content_id, is_inline, cache_path)
                 VALUES (7, '2', 'image001.png', 'image/png', 3,
                         'image001.png@01DC7310.8A2B3C40', 1, '/cache/image001.png');",
            )?;
            // As Outlook writes it: capitals in the id.
            let shown = crate::mail::sanitize::sanitize_email_html(
                r#"<p><img src="cid:image001.png@01DC7310.8A2B3C40"></p>"#,
                7,
                false,
            )
            .html;
            let address = shown
                .split("http://skim-cid.localhost/")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .expect("an address for the picture");
            let Some(crate::CidTarget::Message(message, content_id)) = crate::cid_target(address)
            else {
                panic!("not a message's picture: {address}");
            };
            let found = get_attachment_by_cid(conn, message, &content_id)?;
            assert_eq!(
                found.and_then(|f| f.cache_path).as_deref(),
                Some("/cache/image001.png"),
                "asked for as {content_id}"
            );
            // Another message's picture is still not this one's.
            assert!(get_attachment_by_cid(conn, 8, &content_id)?.is_none());
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
    }
}

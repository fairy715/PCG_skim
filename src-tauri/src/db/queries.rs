use super::fts::spaced;
use super::models::{Address, Folder, NewMessage, ThreadRow};
use crate::mail::threading;
use rusqlite::{params, Connection, OptionalExtension};

pub fn addresses_to_json(addrs: &[Address]) -> String {
    serde_json::to_string(addrs).unwrap_or_else(|_| "[]".into())
}

pub fn addresses_from_json(json: Option<&str>) -> Vec<Address> {
    json.and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default()
}

/// Insert (or skip, when the UID is already known) a message's headers,
/// resolve its thread, and index it in FTS. Returns `(message_id, thread_id)`
/// or `None` when the row already existed.
pub fn insert_message(
    conn: &mut Connection,
    msg: &NewMessage,
) -> rusqlite::Result<Option<(i64, i64)>> {
    let tx = conn.transaction()?;

    let exists: bool = tx
        .prepare_cached("SELECT 1 FROM messages WHERE folder_id = ?1 AND uid = ?2")?
        .exists(params![msg.folder_id, msg.uid])?;
    if exists {
        tx.commit()?;
        return Ok(None);
    }

    let thread_id = threading::resolve_thread(&tx, msg)?;

    let message_id_norm = msg
        .message_id
        .as_deref()
        .and_then(threading::normalize_msgid);
    let refs: Vec<String> = msg
        .references
        .iter()
        .filter_map(|r| threading::normalize_msgid(r))
        .chain(
            msg.in_reply_to
                .as_deref()
                .and_then(threading::normalize_msgid),
        )
        .collect();

    tx.prepare_cached(
        "INSERT INTO messages (id, account_id, folder_id, uid, thread_id, message_id, in_reply_to,
                               references_ids, subject, from_name, from_addr, to_addrs, cc_addrs,
                               date, snippet, size, is_read, is_starred, has_attachments, body_state,
                               list_unsubscribe, list_unsubscribe_one_click,
                               reply_to_addr, auth_spf, auth_dkim, auth_dmarc, bcc_addrs)
         VALUES ((SELECT max(number, (SELECT coalesce(max(id), 0) FROM messages)) + 1
                  FROM last_numbers WHERE kind = 'message'),
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 0,
                 ?19, ?20, ?21, ?22, ?23, ?24, ?25)",
    )?
    .execute(params![
        msg.account_id,
        msg.folder_id,
        msg.uid,
        thread_id,
        message_id_norm,
        msg.in_reply_to.as_deref().and_then(threading::normalize_msgid),
        serde_json::to_string(&refs).unwrap_or_else(|_| "[]".into()),
        msg.subject,
        msg.from_name,
        msg.from_addr,
        addresses_to_json(&msg.to_addrs),
        addresses_to_json(&msg.cc_addrs),
        msg.date,
        msg.snippet,
        msg.size,
        msg.is_read,
        msg.is_starred,
        msg.has_attachments,
        msg.list_unsubscribe,
        msg.list_unsubscribe_one_click,
        msg.reply_to_addr,
        msg.auth_spf,
        msg.auth_dkim,
        msg.auth_dmarc,
        (!msg.bcc_addrs.is_empty()).then(|| addresses_to_json(&msg.bcc_addrs)),
    ])?;
    let message_pk = tx.last_insert_rowid();

    {
        let mut stmt =
            tx.prepare_cached("INSERT INTO message_refs (message_id, ref) VALUES (?1, ?2)")?;
        for r in &refs {
            stmt.execute(params![message_pk, r])?;
        }
    }

    threading::recompute_thread(&tx, thread_id)?;
    fts_index_headers(&tx, message_pk, msg)?;
    recompute_folder_unread(&tx, msg.folder_id)?;

    tx.commit()?;
    Ok(Some((message_pk, thread_id)))
}

fn fts_index_headers(conn: &Connection, message_pk: i64, msg: &NewMessage) -> rusqlite::Result<()> {
    let from_text = format!(
        "{} {}",
        msg.from_name.as_deref().unwrap_or(""),
        msg.from_addr.as_deref().unwrap_or("")
    );
    let to_text = msg
        .to_addrs
        .iter()
        .chain(msg.cc_addrs.iter())
        .map(|a| format!("{} {}", a.name.as_deref().unwrap_or(""), a.addr))
        .collect::<Vec<_>>()
        .join(" ");
    conn.prepare_cached(
        "INSERT INTO messages_fts (rowid, subject, from_text, to_text, body)
         VALUES (?1, ?2, ?3, ?4, '')",
    )?
    .execute(params![
        message_pk,
        spaced(msg.subject.as_deref().unwrap_or("")),
        spaced(from_text.trim()),
        spaced(&to_text),
    ])?;
    Ok(())
}

type FtsHeaderRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Re-index a message in FTS including its (plain-text) body.
pub fn fts_index_body(conn: &Connection, message_pk: i64, body_text: &str) -> rusqlite::Result<()> {
    let row: Option<FtsHeaderRow> = conn
        .query_row(
            "SELECT subject, from_name, from_addr, to_addrs, cc_addrs FROM messages WHERE id = ?1",
            params![message_pk],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((subject, from_name, from_addr, to_json, cc_json)) = row else {
        return Ok(());
    };
    let from_text = format!(
        "{} {}",
        from_name.as_deref().unwrap_or(""),
        from_addr.as_deref().unwrap_or("")
    );
    let mut to_addrs = addresses_from_json(to_json.as_deref());
    to_addrs.extend(addresses_from_json(cc_json.as_deref()));
    let to_text = to_addrs
        .iter()
        .map(|a| format!("{} {}", a.name.as_deref().unwrap_or(""), a.addr))
        .collect::<Vec<_>>()
        .join(" ");

    conn.execute(
        "DELETE FROM messages_fts WHERE rowid = ?1",
        params![message_pk],
    )?;
    conn.prepare_cached(
        "INSERT INTO messages_fts (rowid, subject, from_text, to_text, body)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        message_pk,
        spaced(subject.as_deref().unwrap_or("")),
        spaced(from_text.trim()),
        spaced(&to_text),
        spaced(body_text),
    ])?;
    Ok(())
}

pub fn recompute_folder_unread(conn: &Connection, folder_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE folders SET unread_count =
            (SELECT count(*) FROM messages WHERE folder_id = ?1 AND is_read = 0)
         WHERE id = ?1",
        params![folder_id],
    )?;
    Ok(())
}

/// Unread across every inbox (all accounts) — the number shown on the taskbar
/// and tray badge. Spam/promo/other folders are deliberately excluded so they
/// don't inflate the count.
pub fn total_inbox_unread(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(SUM(unread_count), 0) FROM folders WHERE role = 'inbox'",
        [],
        |r| r.get(0),
    )
}

/// Inbox unread per account — shown next to each account in the switcher.
pub fn inbox_unread_by_account(conn: &Connection) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, COALESCE(SUM(unread_count), 0)
         FROM folders WHERE role = 'inbox' GROUP BY account_id",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn list_folders(conn: &Connection, account_id: &str) -> rusqlite::Result<Vec<Folder>> {
    let mut stmt = conn.prepare_cached(
        "SELECT f.id, f.account_id, f.imap_name, f.role, f.display_name,
                f.unread_count, f.sort_order, a.folder_delimiter
         FROM folders f LEFT JOIN accounts a ON a.id = f.account_id
         WHERE f.account_id = ?1 ORDER BY f.sort_order, f.display_name",
    )?;
    let rows = stmt
        .query_map(params![account_id], |r| {
            Ok(Folder {
                id: r.get(0)?,
                account_id: r.get(1)?,
                imap_name: r.get(2)?,
                role: r.get(3)?,
                display_name: r.get(4)?,
                unread_count: r.get(5)?,
                sort_order: r.get(6)?,
                delimiter: r.get(7)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// How a folder's list is ordered (fork addition): newest first (the
/// default), oldest first, or by sender, A to Z with each sender's newest on
/// top.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListSort {
    #[default]
    Newest,
    Oldest,
    Sender,
}

/// Who a row shows as the sender, the way `ThreadRow::from_name` reads.
const SENDER_KEY: &str = "COALESCE(NULLIF(m.from_name, ''), m.from_addr) COLLATE NOCASE";

impl ListSort {
    /// `ORDER BY` for a list of threads.
    fn threads(self) -> String {
        match self {
            ListSort::Newest => "t.last_date DESC".into(),
            ListSort::Oldest => "t.last_date ASC, t.id ASC".into(),
            ListSort::Sender => format!("{SENDER_KEY}, t.last_date DESC, t.id DESC"),
        }
    }

    /// `ORDER BY` for a list of single messages.
    fn messages(self) -> String {
        match self {
            ListSort::Newest => "m.date DESC, m.id DESC".into(),
            ListSort::Oldest => "m.date ASC, m.id ASC".into(),
            ListSort::Sender => format!("{SENDER_KEY}, m.date DESC, m.id DESC"),
        }
    }
}

/// What a folder's list is narrowed to (fork addition): everything (the
/// default), or only what is unread, carries a file, or is starred. For a
/// conversation, "any message of it in this folder" — the same thing its row
/// shows with a dot, a paperclip or a star.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ListFilter {
    #[default]
    All,
    Unread,
    Attachments,
    Starred,
}

impl ListFilter {
    /// `AND …` for a list of threads; `folders` is how the query says "a
    /// message `m3` is in this list's folder(s)".
    fn threads(self, folders: &str) -> String {
        let any = |what: &str| {
            format!(
                "AND EXISTS (SELECT 1 FROM messages m3
                             WHERE m3.thread_id = t.id AND {folders} AND {what})"
            )
        };
        match self {
            ListFilter::All => String::new(),
            ListFilter::Unread => any("m3.is_read = 0"),
            ListFilter::Attachments => any("m3.has_attachments != 0"),
            ListFilter::Starred => "AND t.starred != 0".into(),
        }
    }

    /// `AND …` for a list of single messages.
    fn messages(self) -> &'static str {
        match self {
            ListFilter::All => "",
            ListFilter::Unread => "AND m.is_read = 0",
            ListFilter::Attachments => "AND m.has_attachments != 0",
            ListFilter::Starred => "AND m.is_starred != 0",
        }
    }
}

/// A conversation's paperclip: any message of it in the list's folder(s)
/// carries a file — not just the newest one, which is all the row is shaped
/// by. Seeks `idx_messages_thread_folder`, like the unread dot beside it.
fn thread_has_attachments(folders: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM messages m3
                 WHERE m3.thread_id = t.id AND {folders} AND m3.has_attachments != 0)"
    )
}

/// The grouped folder list. Its `m2` subquery runs once per message in the
/// folder, so it must seek `idx_messages_thread_folder` — see migration 0014
/// and `list_threads_seeks_the_thread_index`.
fn list_threads_sql(sort: ListSort, filter: ListFilter) -> String {
    const FOLDER: &str = "m3.folder_id = ?1";
    format!(
        "SELECT t.id,
        m.from_name, m.from_addr, m.subject, m.snippet, t.last_date,
        (NOT EXISTS (SELECT 1 FROM messages m3
                     WHERE m3.thread_id = t.id AND m3.folder_id = ?1
                       AND m3.is_read = 0)),
        t.starred,
        {paperclip}, t.message_count, t.account_id
 FROM threads t
 JOIN messages m ON m.thread_id = t.id
 WHERE m.folder_id = ?1
   AND m.date = (SELECT max(m2.date) FROM messages m2
                 WHERE m2.thread_id = t.id AND m2.folder_id = ?1)
   {only}
 GROUP BY t.id
 ORDER BY {order}
 LIMIT ?2 OFFSET ?3",
        paperclip = thread_has_attachments(FOLDER),
        only = filter.threads(FOLDER),
        order = sort.threads()
    )
}

/// Threads visible in a folder, newest first, shaped by each thread's latest
/// message in that folder.
pub fn list_threads(
    conn: &Connection,
    folder_id: i64,
    offset: i64,
    limit: i64,
    sort: ListSort,
    filter: ListFilter,
) -> rusqlite::Result<Vec<ThreadRow>> {
    let mut stmt = conn.prepare_cached(&list_threads_sql(sort, filter))?;
    let rows = stmt
        .query_map(params![folder_id, limit, offset], |r| {
            let from_name: Option<String> = r.get(1)?;
            let from_addr: Option<String> = r.get(2)?;
            Ok(ThreadRow {
                id: r.get(0)?,
                message_id: None,
                account_id: r.get(10)?,
                from_name: from_name
                    .filter(|s| !s.is_empty())
                    .or_else(|| from_addr.clone())
                    .unwrap_or_default(),
                from_addr: from_addr.unwrap_or_default(),
                subject: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                snippet: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                date: r.get(5)?,
                is_read: r.get(6)?,
                is_starred: r.get(7)?,
                has_attachments: r.get::<_, i64>(8)? != 0,
                message_count: r.get(9)?,
                participants: Vec::new(),
                is_copy: false,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    named(conn, rows, folder_id, true)
}

/// Whom the letters in a Sent or Drafts folder are to. All of them are from
/// the user, and naming the user on every row says nothing. `folders` is a
/// condition on `folder_id`, with `who` for its parameter.
fn fill_recipients(
    conn: &Connection,
    mut rows: Vec<ThreadRow>,
    folders: &str,
    who: &dyn rusqlite::ToSql,
) -> rusqlite::Result<Vec<ThreadRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT to_addrs, cc_addrs, bcc_addrs FROM messages
         WHERE thread_id = ?2 AND (?3 IS NULL OR id = ?3) AND {folders}
         ORDER BY date DESC, id DESC LIMIT 1"
    ))?;
    for row in &mut rows {
        let lists = stmt
            .query_row(params![who, row.id, row.message_id], |r| {
                Ok([r.get(0)?, r.get(1)?, r.get(2)?])
            })
            .optional()?;
        let lists: [Option<String>; 3] = lists.unwrap_or_default();
        let to = lists
            .iter()
            .map(|list| addresses_from_json(list.as_deref()))
            .find(|list| !list.is_empty())
            .unwrap_or_default();
        // A draft to nobody yet keeps what it has.
        if !to.is_empty() {
            row.participants = to
                .into_iter()
                .take(MAX_PARTICIPANTS)
                .map(|a| a.name.filter(|n| !n.trim().is_empty()).unwrap_or(a.addr))
                .collect();
        }
    }
    Ok(rows)
}

/// Tell the rows of mail that went to somebody else, with the user in the
/// copies. Takes what [`fill_recipients`] takes.
fn mark_copies(
    conn: &Connection,
    rows: &mut [ThreadRow],
    folders: &str,
    who: &dyn rusqlite::ToSql,
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT m.to_addrs, m.cc_addrs, a.email FROM messages m
         JOIN accounts a ON a.id = m.account_id
         WHERE m.thread_id = ?2 AND (?3 IS NULL OR m.id = ?3) AND m.{folders}
         ORDER BY m.date DESC, m.id DESC LIMIT 1"
    ))?;
    for row in rows {
        let found = stmt
            .query_row(params![who, row.id, row.message_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((to, cc, own)): Option<(Option<String>, Option<String>, String)> = found else {
            continue;
        };
        let names = |list: Option<String>| {
            addresses_from_json(list.as_deref())
                .iter()
                .any(|a| a.addr.eq_ignore_ascii_case(&own))
        };
        row.is_copy = names(cc) && !names(to);
    }
    Ok(())
}

fn is_written_here(role: Option<&str>) -> bool {
    matches!(role, Some("sent" | "drafts"))
}

/// The same for the list of one folder, whatever it is.
fn named(
    conn: &Connection,
    mut rows: Vec<ThreadRow>,
    folder_id: i64,
    grouped: bool,
) -> rusqlite::Result<Vec<ThreadRow>> {
    let role: Option<String> = conn
        .query_row("SELECT role FROM folders WHERE id = ?1", [folder_id], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    if is_written_here(role.as_deref()) {
        return fill_recipients(conn, rows, "folder_id = ?1", &folder_id);
    }
    mark_copies(conn, &mut rows, "folder_id = ?1", &folder_id)?;
    if grouped {
        fill_participants(conn, rows)
    } else {
        Ok(rows)
    }
}

/// And for a folder across all mailboxes.
fn named_unified(
    conn: &Connection,
    mut rows: Vec<ThreadRow>,
    role: Option<&str>,
    grouped: bool,
) -> rusqlite::Result<Vec<ThreadRow>> {
    if is_written_here(role) {
        let folders = "folder_id IN (SELECT id FROM folders WHERE role = ?1)";
        return fill_recipients(conn, rows, folders, &role);
    }
    if role.is_some() {
        let folders = "folder_id IN (SELECT id FROM folders WHERE role = ?1)";
        mark_copies(conn, &mut rows, folders, &role)?;
    }
    if grouped {
        fill_participants(conn, rows)
    } else {
        Ok(rows)
    }
}

/// Fork: name everyone who wrote in each multi-message conversation, newest
/// first, once each — the row then reads "Lukman; kiya; Yesi" the way
/// Outlook's conversation view does. Few enough to name: a long thread stops
/// at the first several.
const MAX_PARTICIPANTS: usize = 6;

fn fill_participants(
    conn: &Connection,
    mut rows: Vec<ThreadRow>,
) -> rusqlite::Result<Vec<ThreadRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT COALESCE(NULLIF(trim(from_name), ''), from_addr)
         FROM messages WHERE thread_id = ?1
         ORDER BY date DESC, id DESC",
    )?;
    for row in rows.iter_mut().filter(|r| r.message_count > 1) {
        let mut names: Vec<String> = Vec::new();
        let found = stmt.query_map([row.id], |r| r.get::<_, Option<String>>(0))?;
        for name in found {
            let Some(name) = name? else { continue };
            if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                names.push(name);
                if names.len() == MAX_PARTICIPANTS {
                    break;
                }
            }
        }
        // One person writing to themselves is not a conversation of several.
        if names.len() > 1 {
            row.participants = names;
        }
    }
    Ok(rows)
}

/// Individual messages in a folder, newest first — the flat (ungrouped) view.
/// One row per message; no thread aggregation. Each row keeps `id = thread_id`
/// (so open/patch/archive still work by thread) and carries `message_id` for
/// the specific message to open.
pub fn list_messages(
    conn: &Connection,
    folder_id: i64,
    offset: i64,
    limit: i64,
    sort: ListSort,
    filter: ListFilter,
) -> rusqlite::Result<Vec<ThreadRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT m.thread_id, m.id,
                m.from_name, m.from_addr, m.subject, m.snippet, m.date,
                m.is_read, m.is_starred, m.has_attachments, m.account_id
         FROM messages m
         WHERE m.folder_id = ?1 {}
         ORDER BY {}
         LIMIT ?2 OFFSET ?3",
        filter.messages(),
        sort.messages()
    ))?;
    let rows = stmt
        .query_map(params![folder_id, limit, offset], |r| {
            let from_name: Option<String> = r.get(2)?;
            let from_addr: Option<String> = r.get(3)?;
            Ok(ThreadRow {
                id: r.get(0)?,
                message_id: Some(r.get(1)?),
                account_id: r.get(10)?,
                from_name: from_name
                    .filter(|s| !s.is_empty())
                    .or_else(|| from_addr.clone())
                    .unwrap_or_default(),
                from_addr: from_addr.unwrap_or_default(),
                subject: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                snippet: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                date: r.get(6)?,
                is_read: r.get(7)?,
                is_starred: r.get(8)?,
                has_attachments: r.get::<_, i64>(9)? != 0,
                message_count: 1,
                participants: Vec::new(),
                is_copy: false,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    named(conn, rows, folder_id, false)
}

/// The folders every mailbox has, by the number their view across all of them
/// goes by: -1 for the first, and so on.
const VIRTUAL_ROLES: [&str; 8] = [
    "inbox", "starred", "sent", "drafts", "archive", "trash", "junk", "all",
];

/// What the view across all mailboxes with this number shows.
pub fn virtual_folder_role(id: i64) -> Option<&'static str> {
    let at = usize::try_from(id.checked_neg()? - 1).ok()?;
    VIRTUAL_ROLES.get(at).copied()
}

/// Stable synthetic id for a virtual (cross-account) folder. Negative so it can
/// never collide with a real `folders.id`; deterministic so the frontend's
/// selection survives refreshes. Known roles get fixed small ids, user labels
/// (and any future role) hash their lowercased name.
pub fn virtual_folder_id(role: Option<&str>, display_name: &str) -> i64 {
    match VIRTUAL_ROLES.iter().position(|r| role == Some(*r)) {
        Some(at) => -1 - at as i64,
        None => {
            let key = match role {
                Some(r) => format!("r:{r}"),
                None => format!("l:{}", display_name.to_lowercase()),
            };
            // FNV-1a, folded to 31 bits — plenty for a handful of labels.
            let mut hash: u32 = 0x811c_9dc5;
            for b in key.as_bytes() {
                hash ^= u32::from(*b);
                hash = hash.wrapping_mul(0x0100_0193);
            }
            -(1000 + i64::from(hash & 0x7fff_ffff))
        }
    }
}

/// One logical folder set spanning every account: role-counterparts merge into
/// a single virtual folder (unread summed), user labels merge by name
/// (ASCII case-insensitive). Virtual folders carry synthetic negative ids and
/// `account_id = "*"`.
pub fn list_unified_folders(conn: &Connection) -> rusqlite::Result<Vec<Folder>> {
    let mut stmt = conn.prepare_cached(
        "SELECT f.role, MIN(f.display_name), COALESCE(SUM(f.unread_count), 0),
                MIN(f.sort_order), MIN(a.folder_delimiter)
         FROM folders f LEFT JOIN accounts a ON a.id = f.account_id
         GROUP BY COALESCE('r:' || f.role, 'l:' || lower(f.display_name))
         ORDER BY MIN(f.sort_order), MIN(f.display_name)",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let role: Option<String> = r.get(0)?;
            let display_name: String = r.get(1)?;
            Ok(Folder {
                id: virtual_folder_id(role.as_deref(), &display_name),
                account_id: "*".into(),
                imap_name: String::new(),
                role,
                display_name,
                unread_count: r.get(2)?,
                sort_order: r.get(3)?,
                delimiter: r.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The `WHERE` half shared by the unified list queries: all real folders that
/// make up one virtual folder — by role, or by label name when `role` is None.
const UNIFIED_SEL: &str = "SELECT id FROM folders
     WHERE (?1 IS NOT NULL AND role = ?1)
        OR (?1 IS NULL AND role IS NULL AND display_name = ?2 COLLATE NOCASE)";

/// Threads visible in a virtual folder (all accounts), newest first. Threads
/// never span accounts, so this interleaves per-account threads by date.
pub fn list_unified_threads(
    conn: &Connection,
    role: Option<&str>,
    label: Option<&str>,
    offset: i64,
    limit: i64,
    sort: ListSort,
    filter: ListFilter,
) -> rusqlite::Result<Vec<ThreadRow>> {
    const FOLDERS: &str = "m3.folder_id IN (SELECT id FROM sel)";
    let sql = format!(
        "WITH sel(id) AS ({UNIFIED_SEL})
         SELECT t.id,
                m.from_name, m.from_addr, m.subject, m.snippet, t.last_date,
                (NOT EXISTS (SELECT 1 FROM messages m3
                             WHERE m3.thread_id = t.id
                               AND m3.folder_id IN (SELECT id FROM sel)
                               AND m3.is_read = 0)),
                t.starred,
                {paperclip}, t.message_count, t.account_id
         FROM threads t
         JOIN messages m ON m.thread_id = t.id
         WHERE m.folder_id IN (SELECT id FROM sel)
           AND m.date = (SELECT max(m2.date) FROM messages m2
                         WHERE m2.thread_id = t.id
                           AND m2.folder_id IN (SELECT id FROM sel))
           {only}
         GROUP BY t.id
         ORDER BY {order}
         LIMIT ?3 OFFSET ?4",
        paperclip = thread_has_attachments(FOLDERS),
        only = filter.threads(FOLDERS),
        order = sort.threads()
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt
        .query_map(params![role, label, limit, offset], |r| {
            let from_name: Option<String> = r.get(1)?;
            let from_addr: Option<String> = r.get(2)?;
            Ok(ThreadRow {
                id: r.get(0)?,
                message_id: None,
                account_id: r.get(10)?,
                from_name: from_name
                    .filter(|s| !s.is_empty())
                    .or_else(|| from_addr.clone())
                    .unwrap_or_default(),
                from_addr: from_addr.unwrap_or_default(),
                subject: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                snippet: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                date: r.get(5)?,
                is_read: r.get(6)?,
                is_starred: r.get(7)?,
                has_attachments: r.get::<_, i64>(8)? != 0,
                message_count: r.get(9)?,
                participants: Vec::new(),
                is_copy: false,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    named_unified(conn, rows, role, true)
}

/// Individual messages in a virtual folder (all accounts), newest first — the
/// flat (ungrouped) unified view.
pub fn list_unified_messages(
    conn: &Connection,
    role: Option<&str>,
    label: Option<&str>,
    offset: i64,
    limit: i64,
    sort: ListSort,
    filter: ListFilter,
) -> rusqlite::Result<Vec<ThreadRow>> {
    let sql = format!(
        "WITH sel(id) AS ({UNIFIED_SEL})
         SELECT m.thread_id, m.id,
                m.from_name, m.from_addr, m.subject, m.snippet, m.date,
                m.is_read, m.is_starred, m.has_attachments, m.account_id
         FROM messages m
         WHERE m.folder_id IN (SELECT id FROM sel) {only}
         ORDER BY {order}
         LIMIT ?3 OFFSET ?4",
        only = filter.messages(),
        order = sort.messages()
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt
        .query_map(params![role, label, limit, offset], |r| {
            let from_name: Option<String> = r.get(2)?;
            let from_addr: Option<String> = r.get(3)?;
            Ok(ThreadRow {
                id: r.get(0)?,
                message_id: Some(r.get(1)?),
                account_id: r.get(10)?,
                from_name: from_name
                    .filter(|s| !s.is_empty())
                    .or_else(|| from_addr.clone())
                    .unwrap_or_default(),
                from_addr: from_addr.unwrap_or_default(),
                subject: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                snippet: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                date: r.get(6)?,
                is_read: r.get(7)?,
                is_starred: r.get(8)?,
                has_attachments: r.get::<_, i64>(9)? != 0,
                message_count: 1,
                participants: Vec::new(),
                is_copy: false,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    named_unified(conn, rows, role, false)
}

pub fn get_setting(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get(0),
    )
    .optional()
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    /// Two accounts, each with an inbox; a case-variant "Receipts" label pair
    /// and a label only the second account has.
    fn seed(conn: &Connection) -> rusqlite::Result<()> {
        for (id, email) in [("a1", "work@example.com"), ("a2", "nikita@example.com")] {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES (?1, ?2, 'custom', 'imap.example.com', 'smtp.example.com', 0)",
                params![id, email],
            )?;
        }
        for (account, imap_name, role, name, sort) in [
            ("a1", "INBOX", Some("inbox"), "Inbox", 0),
            ("a2", "INBOX", Some("inbox"), "Inbox", 0),
            ("a1", "Receipts", None, "Receipts", 50),
            ("a2", "receipts", None, "receipts", 50),
            ("a2", "Solo", None, "Solo", 50),
        ] {
            conn.execute(
                "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5)",
                params![account, imap_name, role, name, sort],
            )?;
        }
        Ok(())
    }

    fn folder_id(conn: &Connection, account: &str, imap_name: &str) -> i64 {
        conn.query_row(
            "SELECT id FROM folders WHERE account_id = ?1 AND imap_name = ?2",
            params![account, imap_name],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn add_message(
        conn: &mut Connection,
        account: &str,
        folder: i64,
        uid: u32,
        subject: &str,
        date: i64,
        read: bool,
    ) {
        insert_message(
            conn,
            &NewMessage {
                account_id: account.into(),
                folder_id: folder,
                uid,
                message_id: Some(format!("<{account}-{uid}@example.com>")),
                subject: Some(subject.into()),
                from_addr: Some("sender@example.com".into()),
                date,
                is_read: read,
                ..Default::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn a_folder_lists_newest_oldest_or_by_sender() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            let inbox = folder_id(conn, "a1", "INBOX");
            for (uid, name, addr, date) in [
                (1, "bob", "bob@x.test", 100),
                (2, "", "carol@x.test", 300),
                (3, "Alice", "alice@x.test", 200),
                (4, "Bob", "bob@x.test", 400),
            ] {
                insert_message(
                    conn,
                    &NewMessage {
                        account_id: "a1".into(),
                        folder_id: inbox,
                        uid,
                        message_id: Some(format!("<s{uid}@x.test>")),
                        subject: Some(format!("m{uid}")),
                        from_name: Some(name.into()),
                        from_addr: Some(addr.into()),
                        date,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let subjects = |rows: Vec<ThreadRow>| -> Vec<String> {
                rows.into_iter().map(|r| r.subject).collect()
            };
            let order =
                |sort| list_messages(conn, inbox, 0, 10, sort, ListFilter::All).map(subjects);
            assert_eq!(order(ListSort::Newest)?, ["m4", "m2", "m3", "m1"]);
            assert_eq!(order(ListSort::Oldest)?, ["m1", "m3", "m2", "m4"]);
            // By the name shown, case aside (an empty name shows the address);
            // one sender's newest first.
            assert_eq!(order(ListSort::Sender)?, ["m3", "m4", "m1", "m2"]);
            // Paging keeps the order.
            let page = list_messages(conn, inbox, 2, 2, ListSort::Sender, ListFilter::All)
                .map(subjects)?;
            assert_eq!(page, ["m1", "m2"]);
            let threads =
                |sort| list_threads(conn, inbox, 0, 10, sort, ListFilter::All).map(subjects);
            assert_eq!(threads(ListSort::Newest)?.len(), 4);
            assert_eq!(
                threads(ListSort::Oldest)?.first().map(String::as_str),
                Some("m1")
            );
            assert_eq!(
                threads(ListSort::Sender)?.first().map(String::as_str),
                Some("m3")
            );
            let unified = list_unified_messages(
                conn,
                Some("inbox"),
                None,
                0,
                10,
                ListSort::Oldest,
                ListFilter::All,
            )
            .map(subjects)?;
            assert_eq!(unified, ["m1", "m3", "m2", "m4"]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_folder_can_be_narrowed_to_unread_files_or_stars() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            let inbox = folder_id(conn, "a1", "INBOX");
            // "PO": the file came first, a read reply after it. "Jadwal": read,
            // then an unread reply. "Lunch": read, nothing on it. "Star": starred.
            for (uid, subject, reply_to, date, read, starred, file) in [
                (1, "PO", None, 100, true, false, true),
                (2, "Re: PO", Some(1), 200, true, false, false),
                (3, "Jadwal", None, 300, true, false, false),
                (4, "Re: Jadwal", Some(3), 400, false, false, false),
                (5, "Lunch", None, 500, true, false, false),
                (6, "Star", None, 600, true, true, false),
            ] {
                insert_message(
                    conn,
                    &NewMessage {
                        account_id: "a1".into(),
                        folder_id: inbox,
                        uid,
                        message_id: Some(format!("<f{uid}@x.test>")),
                        in_reply_to: reply_to.map(|u: u32| format!("<f{u}@x.test>")),
                        references: reply_to
                            .map(|u| format!("<f{u}@x.test>"))
                            .into_iter()
                            .collect(),
                        subject: Some(subject.into()),
                        from_addr: Some("sender@x.test".into()),
                        date,
                        is_read: read,
                        is_starred: starred,
                        has_attachments: file,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            let subjects = |rows: Vec<ThreadRow>| -> Vec<String> {
                rows.into_iter().map(|r| r.subject).collect()
            };
            let threads =
                |filter| list_threads(conn, inbox, 0, 10, ListSort::Newest, filter).map(subjects);
            assert_eq!(
                threads(ListFilter::All)?,
                ["Star", "Lunch", "Re: Jadwal", "Re: PO"]
            );
            assert_eq!(threads(ListFilter::Unread)?, ["Re: Jadwal"]);
            // The file is on the first message, not the newest: still found,
            // and the row carries the paperclip that says why it is here.
            assert_eq!(threads(ListFilter::Attachments)?, ["Re: PO"]);
            assert_eq!(threads(ListFilter::Starred)?, ["Star"]);
            let all = list_threads(conn, inbox, 0, 10, ListSort::Newest, ListFilter::All)?;
            assert_eq!(
                all.iter().map(|r| r.has_attachments).collect::<Vec<_>>(),
                [false, false, false, true]
            );

            let messages =
                |filter| list_messages(conn, inbox, 0, 10, ListSort::Newest, filter).map(subjects);
            assert_eq!(messages(ListFilter::Unread)?, ["Re: Jadwal"]);
            assert_eq!(messages(ListFilter::Attachments)?, ["PO"]);
            assert_eq!(messages(ListFilter::Starred)?, ["Star"]);
            assert_eq!(messages(ListFilter::All)?.len(), 6);

            // The all-accounts view narrows the same way, and pages within it.
            let unified = |filter| {
                list_unified_threads(conn, Some("inbox"), None, 0, 10, ListSort::Oldest, filter)
                    .map(subjects)
            };
            assert_eq!(unified(ListFilter::Unread)?, ["Re: Jadwal"]);
            assert_eq!(unified(ListFilter::Attachments)?, ["Re: PO"]);
            assert_eq!(unified(ListFilter::Starred)?, ["Star"]);
            let flat = list_unified_messages(
                conn,
                Some("inbox"),
                None,
                0,
                10,
                ListSort::Newest,
                ListFilter::Attachments,
            )
            .map(subjects)?;
            assert_eq!(flat, ["PO"]);
            assert!(
                list_threads(conn, inbox, 1, 10, ListSort::Newest, ListFilter::Unread)?.is_empty(),
                "the offset counts within what is shown"
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_conversation_row_names_everyone_newest_first() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            let inbox = folder_id(conn, "a1", "INBOX");
            // One conversation: Lukman starts, kiya and Yesi reply, Lukman again.
            for (uid, name, addr, date) in [
                (1, "Lukman Sifaudin", "lukman@pci.co.id", 100),
                (2, "kiya", "kiya@pouchen.com", 200),
                (3, "", "yesi@asics.com", 300),
                (4, "LUKMAN SIFAUDIN", "lukman@pci.co.id", 400),
            ] {
                insert_message(
                    conn,
                    &NewMessage {
                        account_id: "a1".into(),
                        folder_id: inbox,
                        uid,
                        message_id: Some(format!("<c{uid}@x.test>")),
                        in_reply_to: (uid > 1).then(|| format!("<c{}@x.test>", uid - 1)),
                        references: (1..uid).map(|u| format!("<c{u}@x.test>")).collect(),
                        subject: Some(if uid == 1 {
                            "Internet".into()
                        } else {
                            "Re: Internet".into()
                        }),
                        from_name: Some(name.into()),
                        from_addr: Some(addr.into()),
                        date,
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            // And a one-off, which names no one beyond its sender.
            add_message(conn, "a1", inbox, 9, "Lunch", 50, true);
            let rows = list_threads(conn, inbox, 0, 10, ListSort::Newest, ListFilter::All)?;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].message_count, 4);
            assert_eq!(
                rows[0].participants,
                ["LUKMAN SIFAUDIN", "yesi@asics.com", "kiya"],
                "newest first, once each, the address when there is no name"
            );
            assert!(rows[1].participants.is_empty());
            let unified = list_unified_threads(
                conn,
                Some("inbox"),
                None,
                0,
                10,
                ListSort::Newest,
                ListFilter::All,
            )?;
            assert_eq!(unified[0].participants.len(), 3);
            // The flat list is one message per row: no one else to name.
            assert!(
                list_messages(conn, inbox, 0, 10, ListSort::Newest, ListFilter::All)?
                    .iter()
                    .all(|r| r.participants.is_empty())
            );
            Ok(())
        })
        .unwrap();
    }

    /// The `m2` subquery runs once per message in the folder. Planned over the
    /// folder index it walked the whole folder each time — quadratic, over a
    /// minute for a 15k-message inbox. Checked on the bundled SQLite, which is
    /// the planner that ships.
    #[test]
    fn list_threads_seeks_the_thread_index() {
        let db = Db::open_in_memory().unwrap();
        let plan: Vec<String> = db
            .with(|conn| {
                conn.prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    list_threads_sql(ListSort::Newest, ListFilter::All)
                ))?
                .query_map(params![1, 100, 0], |r| r.get::<_, String>(3))?
                .collect()
            })
            .unwrap();
        let m2 = plan
            .iter()
            .find(|step| step.contains(" m2 "))
            .unwrap_or_else(|| panic!("no step for m2 in {plan:#?}"));
        assert!(
            m2.contains("idx_messages_thread_folder"),
            "m2 must seek the thread index, got: {m2}"
        );
    }

    #[test]
    fn sent_mail_is_listed_by_whom_it_went_to() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@x.com', 'custom', 'i', 's', 0);
                 INSERT INTO folders (id, account_id, imap_name, role, display_name)
                 VALUES (1, 'a', 'INBOX', 'inbox', 'Inbox'), (2, 'a', 'Sent', 'sent', 'Sent'),
                        (3, 'a', 'Drafts', 'drafts', 'Drafts');",
            )?;
            let who = |name: Option<&str>, addr: &str| Address {
                name: name.map(Into::into),
                addr: addr.into(),
            };
            let mut add = |folder_id, uid, date, to: Vec<Address>, cc: Vec<Address>, re: &str| {
                let message = NewMessage {
                    account_id: "a".into(),
                    folder_id,
                    uid,
                    message_id: Some(format!("<{uid}@x.com>")),
                    in_reply_to: (!re.is_empty()).then(|| re.to_string()),
                    references: (!re.is_empty())
                        .then(|| re.to_string())
                        .into_iter()
                        .collect(),
                    subject: Some(format!("PO {}", if uid == 3 || uid == 4 { 1 } else { uid })),
                    from_name: Some("Me".into()),
                    from_addr: Some("me@x.com".into()),
                    to_addrs: to,
                    cc_addrs: cc,
                    date,
                    ..Default::default()
                };
                insert_message(conn, &message).unwrap().unwrap()
            };
            add(
                2,
                1,
                10,
                vec![who(Some("Kiya"), "kiya@x.com"), who(None, "b@x.com")],
                vec![],
                "",
            );
            add(2, 2, 20, vec![], vec![who(Some(" "), "c@x.com")], "");
            // Another letter in the first conversation, to somebody else, and
            // an answer in the inbox.
            add(
                2,
                3,
                30,
                vec![who(Some("Hans"), "hans@x.com")],
                vec![],
                "<1@x.com>",
            );
            add(1, 4, 40, vec![who(None, "me@x.com")], vec![], "<1@x.com>");
            add(3, 5, 50, vec![], vec![], "");
            let (sort, all) = (ListSort::Newest, ListFilter::All);
            let names = |rows: Vec<ThreadRow>| -> Vec<String> {
                rows.iter().map(|r| r.participants.join("; ")).collect()
            };
            assert_eq!(
                names(list_messages(conn, 2, 0, 9, sort, all)?),
                ["Hans", "c@x.com", "Kiya; b@x.com"]
            );
            assert_eq!(
                names(list_threads(conn, 2, 0, 9, sort, all)?),
                ["Hans", "c@x.com"]
            );
            let unified = list_unified_messages(conn, Some("sent"), None, 0, 9, sort, all)?;
            assert_eq!(names(unified), ["Hans", "c@x.com", "Kiya; b@x.com"]);
            let unified = list_unified_threads(conn, Some("sent"), None, 0, 9, sort, all)?;
            assert_eq!(names(unified), ["Hans", "c@x.com"]);
            // To oneself, as a copy, and to a group one may be in.
            let copies = |to: &str, cc: &str| {
                let list = |addr: &str| format!(r#"[{{"name":null,"addr":"{addr}"}}]"#);
                conn.execute(
                    "UPDATE messages SET to_addrs = ?1, cc_addrs = ?2 WHERE folder_id = 1",
                    [list(to), list(cc)],
                )
                .unwrap();
                let grouped = list_threads(conn, 1, 0, 9, sort, all).unwrap()[0].is_copy;
                assert_eq!(
                    list_messages(conn, 1, 0, 9, sort, all).unwrap()[0].is_copy,
                    grouped
                );
                let role = Some("inbox");
                let unified = list_unified_threads(conn, role, None, 0, 9, sort, all).unwrap();
                assert_eq!(unified[0].is_copy, grouped);
                grouped
            };
            assert!(copies("boss@x.com", "Me@x.com"));
            assert!(!copies("me@x.com", "me@x.com"));
            assert!(!copies("all-staff@x.com", "boss@x.com"));
            // To nobody yet, and mail that came in: as ever.
            assert_eq!(names(list_messages(conn, 3, 0, 9, sort, all)?), [""]);
            assert_eq!(names(list_messages(conn, 1, 0, 9, sort, all)?), [""]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_view_across_mailboxes_says_what_it_shows() {
        for role in VIRTUAL_ROLES {
            let id = virtual_folder_id(Some(role), "x");
            assert_eq!(virtual_folder_role(id), Some(role));
        }
        assert_eq!(virtual_folder_id(Some("trash"), ""), -6);
        for id in [0, 5, -9, i64::MIN, virtual_folder_id(None, "Orders")] {
            assert_eq!(virtual_folder_role(id), None);
        }
    }

    #[test]
    fn unified_folders_merge_roles_and_labels() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            conn.execute_batch(
                "UPDATE folders SET unread_count = 2 WHERE account_id = 'a1' AND role = 'inbox';
                 UPDATE folders SET unread_count = 3 WHERE account_id = 'a2' AND role = 'inbox';",
            )?;
            let folders = list_unified_folders(conn)?;

            // One inbox row summing both accounts, at the fixed virtual id.
            let inboxes: Vec<_> = folders
                .iter()
                .filter(|f| f.role.as_deref() == Some("inbox"))
                .collect();
            assert_eq!(inboxes.len(), 1);
            assert_eq!(inboxes[0].id, -1);
            assert_eq!(inboxes[0].account_id, "*");
            assert_eq!(inboxes[0].unread_count, 5);

            // "Receipts"/"receipts" merge case-insensitively; "Solo" survives.
            let labels: Vec<_> = folders.iter().filter(|f| f.role.is_none()).collect();
            assert_eq!(labels.len(), 2);
            assert!(labels
                .iter()
                .any(|f| f.display_name.eq_ignore_ascii_case("receipts")));
            assert!(labels.iter().any(|f| f.display_name == "Solo"));
            // Virtual label ids are stable, deterministic, and out of the
            // fixed-role range.
            assert_eq!(
                virtual_folder_id(None, "Receipts"),
                virtual_folder_id(None, "receipts")
            );
            assert!(labels.iter().all(|f| f.id <= -1000));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn unified_messages_sort_globally_and_paginate() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            Ok(())
        })
        .unwrap();
        db.with(|conn| {
            let inbox1 = folder_id(conn, "a1", "INBOX");
            let inbox2 = folder_id(conn, "a2", "INBOX");
            // Interleave dates across the two inboxes.
            add_message(conn, "a1", inbox1, 1, "one", 100, true);
            add_message(conn, "a2", inbox2, 1, "two", 200, false);
            add_message(conn, "a1", inbox1, 2, "three", 300, false);
            add_message(conn, "a2", inbox2, 2, "four", 400, true);

            let rows = list_unified_messages(
                conn,
                Some("inbox"),
                None,
                0,
                10,
                ListSort::Newest,
                ListFilter::All,
            )?;
            assert_eq!(
                rows.iter().map(|r| r.subject.as_str()).collect::<Vec<_>>(),
                ["four", "three", "two", "one"]
            );
            assert_eq!(
                rows.iter()
                    .map(|r| r.account_id.as_str())
                    .collect::<Vec<_>>(),
                ["a2", "a1", "a2", "a1"]
            );

            // Offset pagination continues the same global order.
            let page2 = list_unified_messages(
                conn,
                Some("inbox"),
                None,
                2,
                2,
                ListSort::Newest,
                ListFilter::All,
            )?;
            assert_eq!(
                page2.iter().map(|r| r.subject.as_str()).collect::<Vec<_>>(),
                ["two", "one"]
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn unified_threads_interleave_accounts() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            Ok(())
        })
        .unwrap();
        db.with(|conn| {
            let inbox1 = folder_id(conn, "a1", "INBOX");
            let inbox2 = folder_id(conn, "a2", "INBOX");
            add_message(conn, "a1", inbox1, 1, "Alpha", 100, false);
            add_message(conn, "a2", inbox2, 1, "Gamma", 200, false);
            add_message(conn, "a1", inbox1, 2, "Beta", 300, true);

            let rows = list_unified_threads(
                conn,
                Some("inbox"),
                None,
                0,
                10,
                ListSort::Newest,
                ListFilter::All,
            )?;
            assert_eq!(
                rows.iter().map(|r| r.subject.as_str()).collect::<Vec<_>>(),
                ["Beta", "Gamma", "Alpha"]
            );
            assert_eq!(
                rows.iter()
                    .map(|r| r.account_id.as_str())
                    .collect::<Vec<_>>(),
                ["a1", "a2", "a1"]
            );
            assert_eq!(
                rows.iter().map(|r| r.is_read).collect::<Vec<_>>(),
                [true, false, false]
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn unified_label_selector_matches_case_insensitively() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            Ok(())
        })
        .unwrap();
        db.with(|conn| {
            let rec1 = folder_id(conn, "a1", "Receipts");
            let rec2 = folder_id(conn, "a2", "receipts");
            let solo = folder_id(conn, "a2", "Solo");
            add_message(conn, "a1", rec1, 1, "r-one", 100, false);
            add_message(conn, "a2", rec2, 1, "r-two", 200, false);
            add_message(conn, "a2", solo, 1, "s-one", 300, false);

            // The case-variant labels merge into one virtual folder…
            let receipts = list_unified_messages(
                conn,
                None,
                Some("Receipts"),
                0,
                10,
                ListSort::Newest,
                ListFilter::All,
            )?;
            assert_eq!(
                receipts
                    .iter()
                    .map(|r| r.subject.as_str())
                    .collect::<Vec<_>>(),
                ["r-two", "r-one"]
            );
            // …while a single-account label lists only its owner's mail.
            let solo_rows = list_unified_messages(
                conn,
                None,
                Some("Solo"),
                0,
                10,
                ListSort::Newest,
                ListFilter::All,
            )?;
            assert_eq!(solo_rows.len(), 1);
            assert_eq!(solo_rows[0].subject, "s-one");
            assert_eq!(solo_rows[0].account_id, "a2");
            Ok(())
        })
        .unwrap();
    }
}

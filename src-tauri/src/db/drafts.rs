use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    pub id: i64,
    pub account_id: String,
    pub reply_to_message_id: Option<i64>,
    pub mode: String, // 'new' | 'reply' | 'reply_all' | 'forward'
    /// Recipient fields are the raw comma-separated strings the user typed;
    /// they are parsed into addresses only at send time.
    pub to: String,
    pub cc: String,
    pub bcc: String,
    pub subject: String,
    pub body: String,
    /// The body as HTML, present only while it holds something plain text
    /// cannot say (an image in the text, referred to as `cid:<content id>`).
    /// `None` is a plain draft: stored and sent as a single `text/plain`,
    /// exactly as before this field existed. `body` stays the plain-text
    /// version either way.
    #[serde(default)]
    pub body_html: Option<String>,
    /// The local `messages.id` this draft mirrors, when it was opened from the
    /// IMAP Drafts folder; `None` for ordinary local-only drafts. Set once at
    /// creation and never overwritten by `update`.
    pub origin_message_id: Option<i64>,
    /// Set on a reply or forward that quotes its original with the
    /// formatting it came in (see [`Quote`]); `None` on every other draft.
    /// Told to the composer and never taken back from it: whatever a save
    /// sends in this place is ignored.
    #[serde(default, skip_deserializing)]
    pub quote: Option<QuoteState>,
    /// It came with its text, from the Claude connector: closed as it is, it
    /// is a letter and not an empty one. Told to the composer only.
    #[serde(default, skip_deserializing)]
    pub written: bool,
}

/// What the composer is told about a draft's quoted original: that there is
/// one, whether it goes out with the message, and the line that stands above
/// it. The original itself is not here — it can be a megabyte, and a draft
/// travels to the composer and back on every keystroke.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuoteState {
    /// `false` once the user chose to send without the original.
    pub on: bool,
    /// "On <date>, <sender> wrote:".
    pub head: String,
}

/// The original a reply or forward quotes, kept with its formatting and
/// apart from the body the user types (fork addition).
///
/// Made once, when the draft is created, from the message as it then was,
/// and written by nothing but the backend: no command takes any of it from
/// the composer, and [`update`] leaves it alone.
#[derive(Debug, Clone, PartialEq)]
pub struct Quote {
    /// The original's HTML, cleaned by the rules mail is read under (see
    /// `sanitize::quote_html`); an image in it is `cid:` + the content id of
    /// an image staged on this draft.
    pub html: String,
    /// The same original as the `> ` text a reply always quoted it as, the
    /// "On … wrote:" line and the blank line before it included.
    pub text: String,
    /// "On <date>, <sender> wrote:".
    pub head: String,
    /// `false` once the user chose to send without the original.
    pub on: bool,
}

fn row_to_draft(r: &rusqlite::Row) -> rusqlite::Result<Draft> {
    Ok(Draft {
        id: r.get(0)?,
        account_id: r.get(1)?,
        reply_to_message_id: r.get(2)?,
        mode: r.get(3)?,
        to: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        cc: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        bcc: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        subject: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        body: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
        origin_message_id: r.get(9)?,
        body_html: r.get(10)?,
        quote: if r.get::<_, bool>(11)? {
            Some(QuoteState {
                on: r.get(12)?,
                head: r.get::<_, Option<String>>(13)?.unwrap_or_default(),
            })
        } else {
            None
        },
        written: r.get(14)?,
    })
}

const COLS: &str = "id, account_id, reply_to_message_id, mode, to_addrs, cc_addrs, bcc_addrs, \
     subject, body_text, origin_message_id, body_html, \
     quote_html IS NOT NULL, quote_on, quote_head, edited IS NULL";

pub fn create(
    conn: &Connection,
    account_id: &str,
    mode: &str,
    reply_to: Option<i64>,
    to: &str,
    subject: &str,
    body: &str,
) -> rusqlite::Result<Draft> {
    forget_stale_ops(conn)?;
    conn.execute(
        "INSERT INTO drafts (account_id, reply_to_message_id, mode, to_addrs, cc_addrs, bcc_addrs,
                             subject, body_text, updated_at, edited)
         VALUES (?1, ?2, ?3, ?4, '', '', ?5, ?6, unixepoch(), 0)",
        params![account_id, reply_to, mode, to, subject, body],
    )?;
    let id = conn.last_insert_rowid();
    if let Some(parent) = reply_to {
        conn.execute(
            "UPDATE drafts SET thread_refs =
               (SELECT json_object('inReplyTo', message_id,
                                   'references', json(COALESCE(references_ids, '[]')))
                  FROM messages WHERE id = ?2 AND message_id IS NOT NULL)
             WHERE id = ?1",
            params![id, parent],
        )?;
    }
    get(conn, id).map(|d| d.expect("just inserted"))
}

/// The copies a new draft is to go to, as part of making it.
pub fn set_cc(conn: &Connection, draft_id: i64, cc: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE drafts SET cc_addrs = ?1 WHERE id = ?2",
        params![cc, draft_id],
    )?;
    Ok(())
}

/// Create a local draft that mirrors a message in the IMAP Drafts folder.
/// Unlike [`create`], it carries the full recipient set plus the link back to
/// the server copy (`origin_message_id` + the stable `imap_message_id`).
#[allow(clippy::too_many_arguments)]
pub fn create_server_draft(
    conn: &Connection,
    account_id: &str,
    mode: &str,
    reply_to: Option<i64>,
    to: &str,
    cc: &str,
    bcc: &str,
    subject: &str,
    body: &str,
    origin_message_id: i64,
    imap_message_id: &str,
) -> rusqlite::Result<Draft> {
    forget_stale_ops(conn)?;
    conn.execute(
        "INSERT INTO drafts (account_id, reply_to_message_id, mode, to_addrs, cc_addrs, bcc_addrs,
                             subject, body_text, origin_message_id, imap_message_id, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, unixepoch())",
        params![
            account_id,
            reply_to,
            mode,
            to,
            cc,
            bcc,
            subject,
            body,
            origin_message_id,
            imap_message_id
        ],
    )?;
    let id = conn.last_insert_rowid();
    // It says itself what it answers, whether that message is here or not.
    conn.execute(
        "UPDATE drafts SET thread_refs =
           (SELECT json_object('inReplyTo', in_reply_to,
                               'references', json(COALESCE(references_ids, '[]')))
              FROM messages WHERE id = ?2 AND in_reply_to IS NOT NULL)
         WHERE id = ?1",
        params![id, origin_message_id],
    )?;
    get(conn, id).map(|d| d.expect("just inserted"))
}

/// `In-Reply-To` and `References` for a draft when it goes out, as they go in
/// the header. Written down when it was started: the message it answers may
/// have been archived since.
pub fn thread_headers(
    conn: &Connection,
    draft_id: i64,
) -> rusqlite::Result<(Option<String>, Vec<String>)> {
    let saved: Option<String> = conn
        .query_row(
            "SELECT thread_refs FROM drafts WHERE id = ?1",
            params![draft_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let saved: serde_json::Value = saved
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let bracketed = |v: &serde_json::Value| {
        let id = v.as_str()?.trim_matches(['<', '>', ' ']);
        (!id.is_empty()).then(|| format!("<{id}>"))
    };
    let Some(answers) = bracketed(&saved["inReplyTo"]) else {
        return Ok((None, Vec::new()));
    };
    let mut references: Vec<String> = saved["references"]
        .as_array()
        .map(|ids| ids.iter().filter_map(bracketed).collect())
        .unwrap_or_default();
    // Last of all, and once.
    references.retain(|id| *id != answers);
    references.push(answers.clone());
    Ok((Some(answers), references))
}

/// The local message that is the saved copy of a draft, as the database knows
/// it now — not as the composer was told when it opened: a save may have
/// replaced it, and its row id may be another message's by now. Only in
/// Drafts: sent from another computer, it is a letter with the same id.
pub fn live_copy(conn: &Connection, draft_id: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT m.id FROM drafts d
         JOIN messages m ON m.account_id = d.account_id
                        AND ((m.id = d.origin_message_id AND m.message_id IS NULL)
                             OR m.message_id = d.imap_message_id COLLATE NOCASE)
         JOIN folders f ON f.id = m.folder_id AND f.role = 'drafts'
         WHERE d.id = ?1 ORDER BY m.id = d.origin_message_id DESC, m.id DESC LIMIT 1",
        params![draft_id],
        |r| r.get(0),
    )
    .optional()
}

/// The draft (if any) currently linked to a given local `messages.id`.
pub fn find_by_origin(
    conn: &Connection,
    origin_message_id: i64,
) -> rusqlite::Result<Option<Draft>> {
    conn.query_row(
        &format!("SELECT {COLS} FROM drafts WHERE origin_message_id = ?1"),
        params![origin_message_id],
        row_to_draft,
    )
    .optional()
}

/// The draft (if any) mirroring the server copy with this stable Message-ID.
/// Used to dedup across resyncs, where `origin_message_id` may point at a row
/// that reconciliation has since replaced.
pub fn find_by_imap_message_id(
    conn: &Connection,
    imap_message_id: &str,
) -> rusqlite::Result<Option<Draft>> {
    conn.query_row(
        &format!("SELECT {COLS} FROM drafts WHERE imap_message_id = ?1"),
        params![imap_message_id],
        row_to_draft,
    )
    .optional()
}

/// Re-point a draft at the live local message that now represents its server
/// copy (after a resync swapped the underlying row).
pub fn relink_origin(
    conn: &Connection,
    draft_id: i64,
    origin_message_id: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE drafts SET origin_message_id = ?2 WHERE id = ?1",
        params![draft_id, origin_message_id],
    )?;
    Ok(())
}

/// Ensure the draft carries a stable Message-ID for its server copy, minting the
/// given `candidate` only when none is set yet. Returns the effective value.
/// Lets a local-only draft become addressable in the IMAP Drafts folder without
/// disturbing a server-backed draft that already has one.
pub fn ensure_imap_message_id(
    conn: &Connection,
    draft_id: i64,
    candidate: &str,
) -> rusqlite::Result<String> {
    conn.execute(
        "UPDATE drafts SET imap_message_id = ?2 WHERE id = ?1 AND imap_message_id IS NULL",
        params![draft_id, candidate],
    )?;
    conn.query_row(
        "SELECT imap_message_id FROM drafts WHERE id = ?1",
        params![draft_id],
        |r| r.get(0),
    )
}

/// The server-copy coordinates of a draft: `(origin_message_id, imap_message_id)`.
/// Both `None`/absent for ordinary local drafts.
pub fn origin_coords(
    conn: &Connection,
    draft_id: i64,
) -> rusqlite::Result<Option<(Option<i64>, Option<String>)>> {
    conn.query_row(
        "SELECT origin_message_id, imap_message_id FROM drafts WHERE id = ?1",
        params![draft_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

pub fn get(conn: &Connection, id: i64) -> rusqlite::Result<Option<Draft>> {
    conn.query_row(
        &format!("SELECT {COLS} FROM drafts WHERE id = ?1"),
        params![id],
        row_to_draft,
    )
    .optional()
}

pub fn update(conn: &Connection, draft: &Draft) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE drafts SET to_addrs = ?2, cc_addrs = ?3, bcc_addrs = ?4, subject = ?5,
                           body_text = ?6, body_html = ?7, updated_at = unixepoch()
         WHERE id = ?1",
        params![
            draft.id,
            draft.to,
            draft.cc,
            draft.bcc,
            draft.subject,
            draft.body,
            // An empty string is the same "no formatting" as NULL.
            draft.body_html.as_deref().filter(|h| !h.trim().is_empty())
        ],
    )?;
    Ok(())
}

/// Give a draft the original it quotes. Called once, where a reply or
/// forward is created.
pub fn set_quote(
    conn: &Connection,
    draft_id: i64,
    html: &str,
    text: &str,
    head: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE drafts SET quote_html = ?2, quote_text = ?3, quote_head = ?4, quote_on = 1
         WHERE id = ?1",
        params![draft_id, html, text, head],
    )?;
    Ok(())
}

/// The original a draft quotes with its formatting, if it has one.
pub fn quote(conn: &Connection, draft_id: i64) -> rusqlite::Result<Option<Quote>> {
    conn.query_row(
        "SELECT quote_html, quote_text, quote_head, quote_on FROM drafts
         WHERE id = ?1 AND quote_html IS NOT NULL",
        params![draft_id],
        |r| {
            Ok(Quote {
                html: r.get(0)?,
                text: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                head: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                on: r.get(3)?,
            })
        },
    )
    .optional()
}

/// What a forward could not take along from the message it forwards.
#[derive(Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LeftOut {
    /// The message itself: it was never downloaded, so its text is missing,
    /// and which files it has is not known.
    pub original: bool,
    /// Files that are over the size limit or no longer on this computer.
    pub files: Vec<String>,
}

/// Note what a forward could not take along.
pub fn set_left_out(conn: &Connection, draft_id: i64, what: &LeftOut) -> rusqlite::Result<()> {
    let json = serde_json::to_string(what).unwrap_or_default();
    conn.execute(
        "UPDATE drafts SET left_out = ?2 WHERE id = ?1",
        params![draft_id, json],
    )?;
    Ok(())
}

pub fn left_out(conn: &Connection, draft_id: i64) -> rusqlite::Result<Option<LeftOut>> {
    let json: Option<String> = conn
        .query_row(
            "SELECT left_out FROM drafts WHERE id = ?1",
            [draft_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(json.and_then(|j| serde_json::from_str(&j).ok()))
}

/// Send the draft with its quoted original, or without it. The original
/// stays on the draft either way, so the choice can be taken back.
pub fn set_quote_on(conn: &Connection, draft_id: i64, on: bool) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE drafts SET quote_on = ?2, updated_at = unixepoch()
         WHERE id = ?1 AND quote_html IS NOT NULL",
        params![draft_id, on],
    )?;
    Ok(())
}

/// Turn the quoted original into the `> ` text a reply always carried, at
/// the end of the body, where it can be edited — and drop the formatted one
/// for good. `as_html` is the same text as the HTML body writes text; it is
/// added to that body where the draft has one.
///
/// Returns the text that was added, or `None` when the draft quotes nothing.
/// The move is one statement, so the original is never in neither place.
pub fn quote_to_text(
    conn: &Connection,
    draft_id: i64,
    as_html: impl FnOnce(&str) -> String,
) -> rusqlite::Result<Option<String>> {
    let Some(quote) = quote(conn, draft_id)? else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE drafts SET body_text = COALESCE(body_text, '') || ?2,
                           body_html = body_html || ?3,
                           quote_html = NULL, quote_text = NULL, quote_head = NULL, quote_on = 1,
                           updated_at = unixepoch()
         WHERE id = ?1",
        params![draft_id, quote.text, as_html(&quote.text)],
    )?;
    // The original's images came onto the draft for the formatted quote
    // alone, and nothing can show them again.
    conn.execute(
        "DELETE FROM draft_attachments
         WHERE draft_id = ?1 AND content_id IS NOT NULL
           AND instr(?2, 'cid:' || content_id) > 0
           AND instr(COALESCE((SELECT body_html FROM drafts WHERE id = ?1), ''),
                     'cid:' || content_id) = 0",
        params![draft_id, quote.html],
    )?;
    Ok(Some(quote.text))
}

/// Remove a draft, and with it whatever is still queued for it: a send that
/// failed, or one waiting for the network. Ids are used again, so an op left
/// behind would one day send somebody else's half-written letter.
pub fn delete(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!("DELETE FROM pending_ops WHERE {OP_DRAFT} = ?1"),
        params![id],
    )?;
    conn.execute("DELETE FROM drafts WHERE id = ?1", params![id])?;
    Ok(())
}

/// The draft a queued op is about, as SQL; NULL for every other op.
const OP_DRAFT: &str = "CASE WHEN kind IN ('send', 'save_draft') AND json_valid(payload) \
                             THEN json_extract(payload, '$.draftId') END";

/// Drop the ops of drafts that are gone, before a new draft can take over an
/// id one of them names. [`delete`] leaves none; earlier versions did.
fn forget_stale_ops(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "DELETE FROM pending_ops
             WHERE {OP_DRAFT} IS NOT NULL AND {OP_DRAFT} NOT IN (SELECT id FROM drafts)"
        ),
        [],
    )?;
    Ok(())
}

/// A letter that was given up on after several tries: it is not in Sent, and
/// nobody got it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unsent {
    pub draft_id: i64,
    pub subject: String,
    /// What the last try failed with; empty for one from an earlier version.
    pub error: String,
    /// Not a failure to send: the app ended while it was being written, or
    /// (then there is an `error`) it could not be put in Drafts.
    pub interrupted: bool,
    /// It is open in a window right now.
    pub open: bool,
}

/// A draft nobody has seen since its window went: it is in no Drafts folder
/// and not on its way out. (Closing the window drops such a draft; saving it
/// gives it a Message-ID.)
const LEFT_OPEN: &str = "origin_message_id IS NULL AND imap_message_id IS NULL
     AND NOT EXISTS (SELECT 1 FROM pending_ops o WHERE o.kind = 'send' AND";

/// The user has changed this draft.
pub fn set_edited(conn: &Connection, draft_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE drafts SET edited = 1 WHERE id = ?1 AND edited IS NOT 2",
        [draft_id],
    )?;
    Ok(())
}

/// At startup, before any window can hold a draft: those still here were open
/// when the app ended. What was written is kept for the user to go on with;
/// a draft nothing was written in only takes up room. (A week's grace: one
/// the Claude connector has just made is untouched as well.)
pub fn note_interrupted(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "UPDATE drafts SET edited = 2
             WHERE edited = 1 AND {LEFT_OPEN} {OP_DRAFT} = drafts.id)"
        ),
        [],
    )?;
    conn.execute(
        &format!(
            "DELETE FROM drafts WHERE edited = 0 AND updated_at < unixepoch() - 7 * 86400
               AND {LEFT_OPEN} {OP_DRAFT} = drafts.id)"
        ),
        [],
    )?;
    Ok(())
}

/// Every letter that could not be sent and still can be, oldest first, and
/// after them those that were cut short.
pub fn unsent(conn: &Connection) -> rusqlite::Result<Vec<Unsent>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT * FROM (
           SELECT d.id, COALESCE(d.subject, ''),
                  COALESCE(json_extract(o.payload, '$.error'), ''), 0 AS cut, MAX(o.id) AS nth
           FROM pending_ops o JOIN drafts d ON d.id = {OP_DRAFT}
           WHERE o.kind = 'send' AND o.state = 'failed'
           GROUP BY d.id)
         UNION ALL
         SELECT id, COALESCE(subject, ''), '', 1, id FROM drafts
           WHERE edited = 2 AND {LEFT_OPEN} {OP_DRAFT} = drafts.id)
         UNION ALL
         SELECT * FROM (
           SELECT d.id, COALESCE(d.subject, ''),
                  COALESCE(json_extract(o.payload, '$.error'), '-'), 1, d.id
           FROM pending_ops o JOIN drafts d ON d.id = {OP_DRAFT}
           WHERE o.kind = 'save_draft'
             -- Or the server cannot be had, and it is in no folder meanwhile.
             AND (o.state = 'failed' OR o.created_at <= unixepoch() - 30)
             AND NOT EXISTS (SELECT 1 FROM messages m
                             JOIN folders f ON f.id = m.folder_id AND f.role = 'drafts'
                             WHERE m.account_id = d.account_id
                               AND m.message_id = d.imap_message_id)
             AND NOT EXISTS (SELECT 1 FROM pending_ops n
                             WHERE n.kind IN ('send', 'save_draft') AND n.state = 'pending'
                               AND n.id <> o.id AND json_valid(n.payload)
                               AND json_extract(n.payload, '$.draftId') = d.id)
           GROUP BY d.id)
         ORDER BY 4, 5"
    ))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Unsent {
                draft_id: r.get(0)?,
                subject: r.get(1)?,
                error: r.get(2)?,
                interrupted: r.get(3)?,
                open: false,
            })
        })?
        .collect();
    rows
}

/// The op that is to send this draft, if it is queued.
pub fn waiting_send(conn: &Connection, draft_id: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        &format!(
            "SELECT id FROM pending_ops
             WHERE kind = 'send' AND state = 'pending' AND {OP_DRAFT} = ?1 LIMIT 1"
        ),
        [draft_id],
        |r| r.get(0),
    )
    .optional()
}

/// The draft a message in the Drafts folder is the saved copy of.
const DRAFT_OF: &str = "SELECT d.id FROM messages m
     JOIN folders f ON f.id = m.folder_id AND f.role = 'drafts'
     JOIN drafts d ON d.account_id = m.account_id
                  AND (d.origin_message_id = m.id
                       OR d.imap_message_id = m.message_id COLLATE NOCASE)
     WHERE m.id = ?1";

/// Whether a message is the saved copy of a letter that waits to go out.
pub fn is_going_out(conn: &Connection, message_id: i64) -> rusqlite::Result<bool> {
    for draft in conn
        .prepare_cached(DRAFT_OF)?
        .query_map([message_id], |r| r.get(0))?
    {
        if waiting_send(conn, draft?)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// These messages are being deleted: those that are saved drafts are not to go
/// out any more either.
pub fn do_not_send(conn: &Connection, message_ids: &[i64]) -> rusqlite::Result<()> {
    let mut drafts = conn.prepare(DRAFT_OF)?;
    for id in message_ids {
        for draft in drafts.query_map([id], |r| r.get::<_, i64>(0))? {
            conn.execute(
                &format!("DELETE FROM pending_ops WHERE kind = 'send' AND {OP_DRAFT} = ?1"),
                [draft?],
            )?;
        }
    }
    Ok(())
}

/// How many of an account's letters stand in no folder: those [`unsent`]
/// lists, and those on their way out.
pub fn in_no_folder(conn: &Connection, account_id: &str) -> rusqlite::Result<usize> {
    let mut letters: std::collections::HashSet<i64> =
        unsent(conn)?.into_iter().map(|u| u.draft_id).collect();
    let waiting = format!(
        "SELECT {OP_DRAFT} FROM pending_ops WHERE kind = 'send' AND {OP_DRAFT} IS NOT NULL"
    );
    for id in conn.prepare(&waiting)?.query_map([], |r| r.get(0))? {
        letters.insert(id?);
    }
    let mut own = conn.prepare("SELECT 1 FROM drafts WHERE id = ?1 AND account_id = ?2")?;
    let mut count = 0;
    for id in letters {
        count += usize::from(own.exists(params![id, account_id])?);
    }
    Ok(count)
}

/// A draft is being sent or saved again: its earlier failures no longer count.
pub fn forget_failed(conn: &Connection, draft_id: i64, kind: &str) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "DELETE FROM pending_ops
             WHERE kind = ?2 AND state = 'failed' AND {OP_DRAFT} = ?1"
        ),
        params![draft_id, kind],
    )?;
    Ok(())
}

/// The letter was taken back by the user, and is now saved as a draft.
pub fn forget_undone(conn: &Connection, draft_id: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "DELETE FROM pending_ops
             WHERE kind = 'send' AND state = 'failed' AND {OP_DRAFT} = ?1
               AND json_extract(payload, '$.error') = 'undone'"
        ),
        [draft_id],
    )?;
    Ok(())
}

pub fn list(conn: &Connection, account_id: &str) -> rusqlite::Result<Vec<Draft>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {COLS} FROM drafts WHERE account_id = ?1 ORDER BY updated_at DESC"
    ))?;
    let rows = stmt
        .query_map(params![account_id], row_to_draft)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use crate::db::{bodies, Db};

    #[test]
    fn a_letter_that_came_with_its_text_says_so() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@pci.co.id', 'custom', 'h', 'h', 0);",
            )?;
            let draft = super::create(conn, "a", "new", None, "b@x.com", "PO", "Dear B")?;
            assert!(!draft.written);
            conn.execute("UPDATE drafts SET edited = NULL", [])?;
            let draft = super::get(conn, draft.id)?.unwrap();
            assert!(draft.written);
            // The user goes on with it: theirs from then on.
            super::set_edited(conn, draft.id)?;
            assert!(!super::get(conn, draft.id)?.unwrap().written);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_letter_the_app_ended_on_is_offered_again() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@pci.co.id', 'custom', 'h', 'h', 0);",
            )?;
            let new = |conn: &rusqlite::Connection, subject: &str| {
                super::create(conn, "a", "new", None, "", subject, "").map(|d| d.id)
            };
            let written = new(conn, "written")?;
            let (saved, queued) = (new(conn, "saved")?, new(conn, "queued")?);
            for id in [written, saved, queued] {
                super::set_edited(conn, id)?;
            }
            conn.execute(
                "UPDATE drafts SET imap_message_id = 's@x' WHERE id = ?1",
                [saved],
            )?;
            bodies::enqueue_op(conn, "a", "send", &serde_json::json!({ "draftId": queued }))?;
            let (blank, old_blank) = (new(conn, "blank")?, new(conn, "old blank")?);
            conn.execute(
                "UPDATE drafts SET updated_at = updated_at - 8 * 86400 WHERE id = ?1",
                [old_blank],
            )?;
            // Its window is open: nothing to offer.
            assert!(super::unsent(conn)?.is_empty());

            super::note_interrupted(conn)?;
            let offered = super::unsent(conn)?;
            assert_eq!(offered.len(), 1, "{offered:?}");
            assert_eq!(offered[0].subject, "written");
            assert!(offered[0].interrupted);
            assert!(super::get(conn, blank)?.is_some());
            assert!(super::get(conn, old_blank)?.is_none(), "only took up room");

            // Gone on with, it stays on offer until it is sent, and one that
            // could not be sent comes before it.
            super::set_edited(conn, written)?;
            assert_eq!(super::unsent(conn)?.len(), 1);
            let op = bodies::next_op(conn, "a", false, false)?.unwrap().0;
            bodies::fail_op(conn, op, "550 no")?;
            let subjects: Vec<_> = super::unsent(conn)?
                .into_iter()
                .map(|u| u.subject)
                .collect();
            assert_eq!(subjects, ["queued", "written"]);
            bodies::enqueue_op(
                conn,
                "a",
                "send",
                &serde_json::json!({ "draftId": written }),
            )?;
            assert_eq!(super::unsent(conn)?.len(), 1);

            // Saved, and the server would not have it: it is in no folder.
            bodies::enqueue_op(
                conn,
                "a",
                "save_draft",
                &serde_json::json!({ "draftId": saved }),
            )?;
            let op: i64 = conn.query_row("SELECT max(id) FROM pending_ops", [], |r| r.get(0))?;
            bodies::fail_op(conn, op, "NO quota")?;
            let offered = super::unsent(conn)?;
            let one = offered.iter().find(|u| u.draft_id == saved).unwrap();
            assert_eq!((one.error.as_str(), one.interrupted), ("NO quota", true));
            // Saved once more, that no longer counts.
            super::note_interrupted(conn)?;
            assert!(super::unsent(conn)?.iter().any(|u| u.draft_id == saved));
            super::forget_failed(conn, saved, "save_draft")?;
            assert!(super::unsent(conn)?.iter().all(|u| u.draft_id != saved));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_reply_keeps_its_place_when_the_original_goes() {
        use crate::db::models::NewMessage;
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@pci.co.id', 'custom', 'h', 'h', 0);
                 INSERT INTO folders (id, account_id, imap_name, display_name)
                 VALUES (1, 'a', 'INBOX', 'Inbox'), (2, 'a', 'Drafts', 'Drafts');",
            )?;
            let add = |conn: &mut rusqlite::Connection,
                       uid: u32,
                       folder: i64,
                       id: &str,
                       answers: Option<&str>| {
                let msg = NewMessage {
                    account_id: "a".into(),
                    folder_id: folder,
                    uid,
                    message_id: Some(format!("<{id}>")),
                    in_reply_to: answers.map(|a| format!("<{a}>")),
                    subject: Some(id.into()),
                    ..Default::default()
                };
                crate::db::queries::insert_message(conn, &msg)
                    .unwrap()
                    .unwrap()
                    .0
            };
            let original = add(conn, 1, 1, "two@x.com", Some("one@x.com"));
            let draft = super::create(conn, "a", "reply", Some(original), "x@x.com", "Re", "")?;
            let headers = (
                Some("<two@x.com>".to_string()),
                vec!["<one@x.com>".to_string(), "<two@x.com>".to_string()],
            );
            assert_eq!(super::thread_headers(conn, draft.id)?, headers);

            // Archived while the reply is held; the next message gets its row.
            crate::db::bodies::remove_messages_local(conn, &[original])?;
            let next = add(conn, 2, 1, "newsletter@shop.com", None);
            assert_eq!(next, original);
            assert_eq!(super::thread_headers(conn, draft.id)?, headers);
            let draft = super::get(conn, draft.id)?.unwrap();
            assert_eq!(draft.reply_to_message_id, None, "not the newsletter");

            // One opened from the Drafts folder says itself what it answers.
            let saved = add(conn, 3, 2, "d@skim.local", Some("elsewhere@x.com"));
            let draft = super::create_server_draft(
                conn,
                "a",
                "new",
                None,
                "",
                "",
                "",
                "",
                "",
                saved,
                "d@skim.local",
            )?;
            assert_eq!(
                super::thread_headers(conn, draft.id)?,
                (
                    Some("<elsewhere@x.com>".into()),
                    vec!["<elsewhere@x.com>".into()]
                )
            );
            let plain = super::create(conn, "a", "new", None, "", "", "")?;
            assert_eq!(super::thread_headers(conn, plain.id)?, (None, vec![]));

            // A save replaced the copy, and its row is another message's now.
            assert_eq!(super::live_copy(conn, draft.id)?, None, "not in Drafts");
            conn.execute("UPDATE folders SET role = 'drafts'", [])?;
            assert_eq!(super::live_copy(conn, draft.id)?, Some(saved));
            crate::db::bodies::remove_messages_local(conn, &[saved])?;
            let other = add(conn, 4, 1, "other@x.com", None);
            assert_eq!(other, saved);
            assert_eq!(super::live_copy(conn, draft.id)?, None);
            let again = add(conn, 5, 2, "d@skim.local", None);
            assert_eq!(super::live_copy(conn, draft.id)?, Some(again));
            // Deleted there while it waits to go out, it does not go out.
            for (id, goes) in [(other, true), (again, false)] {
                let payload = serde_json::json!({ "draftId": draft.id });
                crate::db::bodies::enqueue_op(conn, "a", "send", &payload)?;
                super::do_not_send(conn, &[id])?;
                assert_eq!(super::waiting_send(conn, draft.id)?.is_some(), goes);
            }
            assert_eq!(super::live_copy(conn, plain.id)?, None);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_letter_that_could_not_be_sent_can_be_found_until_it_is_dealt_with() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc1', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            let send = |id: i64| serde_json::json!({ "draftId": id });
            let failed = super::create(conn, "acc1", "new", None, "a@x.com", "Price", "hi")?;
            let waiting = super::create(conn, "acc1", "new", None, "b@x.com", "Other", "hi")?;
            let op = bodies::enqueue_held_op(conn, "acc1", "send", &send(failed.id), 0)?;
            bodies::enqueue_held_op(conn, "acc1", "send", &send(waiting.id), 0)?;
            assert!(super::unsent(conn)?.is_empty(), "queued is not failed");

            bodies::fail_op(conn, op, "550 no such \"user\"")?;
            let unsent = super::unsent(conn)?;
            assert_eq!(unsent.len(), 1);
            assert_eq!(unsent[0].draft_id, failed.id);
            assert_eq!(unsent[0].subject, "Price");
            assert_eq!(unsent[0].error, "550 no such \"user\"");

            // Sent again: no longer unsent, until that fails too.
            super::forget_failed(conn, failed.id, "send")?;
            assert!(super::unsent(conn)?.is_empty());
            let again = bodies::enqueue_held_op(conn, "acc1", "send", &send(failed.id), 0)?;
            bodies::fail_op(conn, again, "timeout")?;
            assert_eq!(super::unsent(conn)?[0].error, "timeout");

            // Thrown away: gone, and the other letter's op is not touched.
            super::delete(conn, failed.id)?;
            assert!(super::unsent(conn)?.is_empty());
            let ops: i64 =
                conn.query_row("SELECT count(*) FROM pending_ops", [], |r| r.get(0))?;
            assert_eq!(ops, 1);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_new_draft_never_inherits_the_send_of_one_that_is_gone() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc1', 'me@example.com', 'pop3', 'pop.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            let old = super::create(conn, "acc1", "new", None, "a@x.com", "Old", "hi")?;
            let payload = serde_json::json!({ "draftId": old.id });
            bodies::enqueue_held_op(conn, "acc1", "send", &payload, 0)?;
            bodies::enqueue_op(conn, "acc1", "seen", &serde_json::json!({ "draftId": old.id }))?;
            // As an earlier version left it: the draft gone, its op not.
            conn.execute("DELETE FROM drafts", [])?;
            let new = super::create(conn, "acc1", "new", None, "", "", "")?;
            assert_eq!(new.id, old.id, "the id is used again");
            let kinds: String =
                conn.query_row("SELECT group_concat(kind) FROM pending_ops", [], |r| r.get(0))?;
            assert_eq!(kinds, "seen", "only the send went");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn the_html_body_is_kept_and_a_plain_draft_has_none() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            // Every way a draft comes to exist starts it plain.
            let mut d = super::create(conn, "acc1", "new", None, "", "", "hello")?;
            assert_eq!(d.body_html, None);
            let server = super::create_server_draft(
                conn, "acc1", "new", None, "", "", "", "s", "b", 7, "x@host",
            )?;
            assert_eq!(server.body_html, None);

            // Typing changes the text and nothing else.
            d.body = "hello there".into();
            super::update(conn, &d)?;
            let plain = super::get(conn, d.id)?.unwrap();
            assert_eq!((plain.body.as_str(), plain.body_html), ("hello there", None));

            // An image in the text: both versions are stored, and read back
            // by every query that returns a draft.
            d.body_html = Some("hello there<br><img src=\"cid:a@skim.local\" alt=\"\">".into());
            super::update(conn, &d)?;
            let rich = super::get(conn, d.id)?.unwrap();
            assert_eq!(rich.body, "hello there");
            assert_eq!(rich.body_html, d.body_html);
            assert_eq!(super::list(conn, "acc1")?[0].body_html, d.body_html);

            // The image is deleted again: the draft is plain once more.
            for gone in [None, Some(String::new()), Some("  ".into())] {
                d.body_html = gone;
                super::update(conn, &d)?;
                assert_eq!(super::get(conn, d.id)?.unwrap().body_html, None);
                d.body_html = Some("x".into());
                super::update(conn, &d)?;
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn server_draft_roundtrips_and_dedups() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
                [],
            )?;

            let d = super::create_server_draft(
                conn, "acc1", "new", None, "you@example.com", "", "", "Re: hi", "body",
                42, "abc@host",
            )?;
            assert_eq!(d.origin_message_id, Some(42));
            assert_eq!(d.to, "you@example.com");

            // Reopen dedups by the origin message id and by the stable Message-ID.
            assert_eq!(super::find_by_origin(conn, 42)?.unwrap().id, d.id);
            assert_eq!(super::find_by_imap_message_id(conn, "abc@host")?.unwrap().id, d.id);

            // update() must not clobber the server-copy link.
            let mut edited = d.clone();
            edited.subject = "changed".into();
            super::update(conn, &edited)?;
            let (origin, mid) = super::origin_coords(conn, d.id)?.unwrap();
            assert_eq!(origin, Some(42));
            assert_eq!(mid.as_deref(), Some("abc@host"));
            assert_eq!(super::get(conn, d.id)?.unwrap().subject, "changed");

            // relink after a resync swaps the underlying row.
            super::relink_origin(conn, d.id, 99)?;
            assert!(super::find_by_origin(conn, 42)?.is_none());
            assert_eq!(super::find_by_origin(conn, 99)?.unwrap().id, d.id);
            Ok(())
        })
        .unwrap();
    }

    fn db_with_account() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('acc1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
                [],
            )
        })
        .unwrap();
        db
    }

    const HEAD: &str = "On 2026-12-23 09:14, Kiya <kiya@asics.com> wrote:";
    const QUOTED: &str = "\n\nOn 2026-12-23 09:14, Kiya <kiya@asics.com> wrote:\n> a < b\n> c\n";

    #[test]
    fn a_quote_is_kept_apart_from_the_body_and_a_save_never_touches_it() {
        let db = db_with_account();
        db.with(|conn| {
            // Every way a draft comes to exist starts it without one.
            let plain = super::create(conn, "acc1", "new", None, "", "", "hello")?;
            assert_eq!(plain.quote, None);
            assert_eq!(super::quote(conn, plain.id)?, None);
            let server = super::create_server_draft(
                conn, "acc1", "new", None, "", "", "", "s", "b", 7, "x@host",
            )?;
            assert_eq!(server.quote, None);

            let mut d = super::create(
                conn,
                "acc1",
                "reply",
                Some(3),
                "kiya@asics.com",
                "Re: x",
                "\n\n-- \nAlex",
            )?;
            super::set_quote(conn, d.id, "<p>a &lt; b</p><p>c</p>", QUOTED, HEAD)?;
            let stored = super::Quote {
                html: "<p>a &lt; b</p><p>c</p>".into(),
                text: QUOTED.into(),
                head: HEAD.into(),
                on: true,
            };
            assert_eq!(super::quote(conn, d.id)?, Some(stored.clone()));
            // What the composer is told: that it is there, on, and its head
            // line — by every query that returns a draft.
            let told = super::QuoteState {
                on: true,
                head: HEAD.into(),
            };
            assert_eq!(super::get(conn, d.id)?.unwrap().quote, Some(told.clone()));
            let listed = super::list(conn, "acc1")?;
            assert_eq!(listed.len(), 3);
            assert_eq!(
                listed.iter().find(|l| l.id == d.id).unwrap().quote,
                Some(told.clone())
            );
            assert_eq!(super::get(conn, d.id)?.unwrap().body, "\n\n-- \nAlex");

            // Autosave: the draft as the composer first got it (no quote in
            // it at all), then as it holds it, then with the field altered.
            for claimed in [
                None,
                Some(told.clone()),
                Some(super::QuoteState {
                    on: false,
                    head: "<script>".into(),
                }),
            ] {
                d.body = format!("typed {claimed:?}\n\n-- \nAlex");
                d.body_html = Some("typed<br><img src=\"cid:a@skim.local\">".into());
                d.quote = claimed;
                super::update(conn, &d)?;
                assert_eq!(super::quote(conn, d.id)?, Some(stored.clone()));
                let back = super::get(conn, d.id)?.unwrap();
                assert_eq!(back.quote, Some(told.clone()));
                assert_eq!(back.body, d.body);
            }

            // "Don't include original", and back: only the switch moves.
            super::set_quote_on(conn, d.id, false)?;
            assert_eq!(
                super::quote(conn, d.id)?,
                Some(super::Quote {
                    on: false,
                    ..stored.clone()
                })
            );
            assert_eq!(
                super::get(conn, d.id)?.unwrap().quote,
                Some(super::QuoteState {
                    on: false,
                    head: HEAD.into()
                })
            );
            super::update(conn, &d)?;
            assert!(
                !super::quote(conn, d.id)?.unwrap().on,
                "a save does not switch it back on"
            );
            super::set_quote_on(conn, d.id, true)?;
            assert_eq!(super::quote(conn, d.id)?, Some(stored));
            // On a draft that quotes nothing the switch is a no-op.
            super::set_quote_on(conn, plain.id, false)?;
            assert_eq!(super::get(conn, plain.id)?.unwrap().quote, None);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn the_composer_is_told_of_a_quote_and_cannot_tell_one_back() {
        let told = super::Draft {
            written: false,
            id: 1,
            account_id: "acc1".into(),
            reply_to_message_id: Some(3),
            mode: "reply".into(),
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            subject: String::new(),
            body: String::new(),
            body_html: None,
            origin_message_id: None,
            quote: Some(super::QuoteState {
                on: true,
                head: HEAD.into(),
            }),
        };
        let json = serde_json::to_value(&told).unwrap();
        assert_eq!(
            json["quote"],
            serde_json::json!({ "on": true, "head": HEAD })
        );
        // Only those two: no HTML, no text of the original.
        assert_eq!(json["quote"].as_object().unwrap().len(), 2);

        // Whatever comes back in that place — the same, HTML, nonsense — is
        // dropped before it is a draft.
        for sent in [
            json.clone(),
            serde_json::json!({ "id": 1, "accountId": "acc1", "replyToMessageId": null, "mode": "new",
                "to": "", "cc": "", "bcc": "", "subject": "", "body": "", "bodyHtml": null,
                "originMessageId": null,
                "quote": { "on": true, "head": "x", "html": "<script>alert(1)</script>" },
                "quoteHtml": "<script>alert(1)</script>", "quote_html": "<script>" }),
            serde_json::json!({ "id": 1, "accountId": "acc1", "replyToMessageId": null, "mode": "new",
                "to": "", "cc": "", "bcc": "", "subject": "", "body": "", "originMessageId": null,
                "quote": 42 }),
            serde_json::json!({ "id": 1, "accountId": "acc1", "replyToMessageId": null, "mode": "new",
                "to": "", "cc": "", "bcc": "", "subject": "", "body": "", "originMessageId": null }),
        ] {
            let draft: super::Draft = serde_json::from_value(sent).unwrap();
            assert_eq!(draft.quote, None);
        }
    }

    #[test]
    fn a_quote_made_into_text_ends_the_body_and_is_gone_for_good() {
        let db = db_with_account();
        db.with(|conn| {
            let as_html = |text: &str| text.replace('<', "&lt;").replace('\n', "<br>");
            // A plain body.
            let d = super::create(
                conn,
                "acc1",
                "reply",
                Some(3),
                "",
                "",
                "Noted.\n\n-- \nAlex",
            )?;
            super::set_quote(conn, d.id, "<p>a &lt; b</p>", QUOTED, HEAD)?;
            assert_eq!(
                super::quote_to_text(conn, d.id, as_html)?.as_deref(),
                Some(QUOTED)
            );
            let after = super::get(conn, d.id)?.unwrap();
            assert_eq!(after.body, format!("Noted.\n\n-- \nAlex{QUOTED}"));
            assert_eq!(after.body_html, None, "a plain body stays plain");
            assert_eq!(after.quote, None);
            assert_eq!(super::quote(conn, d.id)?, None);
            // Asked again there is nothing to add, and nothing is.
            assert_eq!(super::quote_to_text(conn, d.id, as_html)?, None);
            assert_eq!(super::get(conn, d.id)?.unwrap().body, after.body);

            // A body with an image: the text goes into both versions; the
            // quote's own image leaves the draft, the body's stays.
            let mut d = super::create(conn, "acc1", "reply", Some(3), "", "", "see:")?;
            d.body_html = Some("see:<img src=\"cid:mine@skim.local\" alt=\"\">".into());
            super::update(conn, &d)?;
            for cid in ["mine@skim.local", "logo@skim.local", "unshown@skim.local"] {
                crate::db::draft_attachments::add_inline(
                    conn,
                    d.id,
                    "i.png",
                    "image/png",
                    cid,
                    b"png",
                )?;
            }
            crate::db::draft_attachments::add(conn, d.id, "po.pdf", "application/pdf", b"%PDF")?;
            super::set_quote(
                conn,
                d.id,
                "<p>x</p><img src=\"cid:logo@skim.local\">",
                QUOTED,
                HEAD,
            )?;
            super::set_quote_on(conn, d.id, false)?;
            assert_eq!(
                super::quote_to_text(conn, d.id, as_html)?.as_deref(),
                Some(QUOTED)
            );
            let after = super::get(conn, d.id)?.unwrap();
            assert_eq!(after.body, format!("see:{QUOTED}"));
            assert_eq!(
                after.body_html.as_deref(),
                Some(
                    "see:<img src=\"cid:mine@skim.local\" alt=\"\"><br><br>\
                     On 2026-12-23 09:14, Kiya &lt;kiya@asics.com> wrote:<br>> a &lt; b<br>> c<br>"
                )
            );
            assert_eq!(after.quote, None);
            assert_eq!(
                crate::db::draft_attachments::inline_ids(conn, d.id)?,
                vec![
                    "mine@skim.local".to_string(),
                    "unshown@skim.local".to_string()
                ]
            );
            assert_eq!(crate::db::draft_attachments::list(conn, d.id)?.len(), 1);
            // A quote given to the draft afterwards starts switched on.
            super::set_quote(conn, d.id, "<p>y</p>", QUOTED, HEAD)?;
            assert!(super::quote(conn, d.id)?.unwrap().on);
            Ok(())
        })
        .unwrap();
    }
}

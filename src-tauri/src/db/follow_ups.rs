//! "Remind me if there's no reply" (fork addition), after eM Client's Watch
//! for Reply: a sent message the user is waiting on comes back to them when
//! nobody has answered it in the days they chose.
//!
//! An answer is recognised the way threading recognises one: the reply names
//! our Message-ID in its In-Reply-To or References, which every mail client
//! the plant uses does. So a reply arriving is noticed with no bookkeeping on
//! the receive path. It does not end the reminder: "received, will look into
//! it" is an answer too. Only the user says that the matter is done.

use crate::mail::threading::normalize_msgid;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

/// The longest wait a reminder may be set for.
pub const MAX_DAYS: i64 = 30;

/// Ask for a reminder on a draft (`Some(days)`), or take it back (`None`).
pub fn set_draft_reminder(
    conn: &Connection,
    draft_id: i64,
    days: Option<i64>,
) -> rusqlite::Result<()> {
    match days {
        Some(d) => conn.execute(
            "INSERT INTO draft_reminders (draft_id, days) VALUES (?1, ?2)
             ON CONFLICT(draft_id) DO UPDATE SET days = excluded.days",
            params![draft_id, d.clamp(1, MAX_DAYS)],
        )?,
        None => conn.execute(
            "DELETE FROM draft_reminders WHERE draft_id = ?1",
            params![draft_id],
        )?,
    };
    Ok(())
}

pub fn draft_reminder(conn: &Connection, draft_id: i64) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "SELECT days FROM draft_reminders WHERE draft_id = ?1",
        params![draft_id],
        |r| r.get(0),
    )
    .optional()
}

/// The header block of a message: up to the first empty line, however its
/// lines end, and never more than a server lets through.
pub fn headers_of(raw: &[u8]) -> &[u8] {
    let raw = &raw[..raw.len().min(256 * 1024)];
    let end = raw
        .iter()
        .enumerate()
        .position(|(i, b)| *b == b'\n' && matches!(raw[i + 1..], [b'\n', ..] | [b'\r', b'\n', ..]));
    &raw[..end.map_or(raw.len(), |end| end + 1)]
}

/// The Message-ID of a built message, bare, from its header block.
pub fn message_id_of(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(headers_of(raw));
    let mut lines = text.split("\r\n").flat_map(|l| l.split('\n'));
    let mut found: Option<String> = None;
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
        if let Some(open) = found.as_mut() {
            // A folded header continues on the next line.
            if line.starts_with([' ', '\t']) {
                open.push_str(line.trim());
                continue;
            }
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("message-id") {
            found = Some(value.trim().to_string());
        }
    }
    found.and_then(|v| normalize_msgid(&v))
}

/// The draft just went out: if it asked for a reminder, start waiting.
/// Called after the server accepted the message, never before.
pub fn record_sent(
    conn: &Connection,
    account_id: &str,
    draft_id: i64,
    raw: &[u8],
    subject: &str,
    recipients: &str,
) -> rusqlite::Result<()> {
    let Some(days) = draft_reminder(conn, draft_id)? else {
        return Ok(());
    };
    conn.execute(
        "DELETE FROM draft_reminders WHERE draft_id = ?1",
        params![draft_id],
    )?;
    let Some(message_id) = message_id_of(raw) else {
        return Ok(());
    };
    conn.execute(
        "INSERT INTO follow_ups (account_id, message_id, subject, recipients, sent_at, due_at)
         VALUES (?1, ?2, ?3, ?4, unixepoch(), unixepoch() + ?5 * 86400)",
        params![account_id, message_id, subject, recipients, days],
    )?;
    Ok(())
}

/// One message the user is following: past its day, or answered meanwhile.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FollowUp {
    pub id: i64,
    pub account_id: String,
    pub subject: String,
    pub recipients: String,
    pub sent_at: i64,
    /// Somebody wrote back.
    pub answered: bool,
    /// What to open: the latest answer, else the sent copy, as `(folder,
    /// thread, message)`. `None` until the Sent copy has been synced.
    pub folder_id: Option<i64>,
    pub thread_id: Option<i64>,
    pub message_id: Option<i64>,
}

/// Whether the headers are those of something a machine sent back, as [`due`]
/// looks for them.
pub fn is_by_machine(headers: &[u8]) -> bool {
    let text = String::from_utf8_lossy(headers).to_lowercase();
    text.contains("auto-submitted: auto-") || text.contains("multipart/report")
}

/// The sent mail to follow, oldest first: what has waited its days, and what
/// was answered, sooner or later. It stays until the user says it is done.
///
/// A second letter of one's own in the conversation is no answer, nor is what
/// a machine sent back: an out-of-office note, a bounce, a read receipt.
pub fn due(conn: &Connection) -> rusqlite::Result<Vec<FollowUp>> {
    let mut stmt = conn.prepare_cached(
        "WITH waiting AS (
           SELECT f.*, (SELECT m.id FROM message_refs r JOIN messages m ON m.id = r.message_id
                         LEFT JOIN message_bodies b ON b.message_id = m.id
                         WHERE m.account_id = f.account_id AND r.ref = f.message_id
                           AND lower(COALESCE(m.from_addr, '')) <>
                               (SELECT lower(email) FROM accounts WHERE id = f.account_id)
                           AND instr(lower(COALESCE(b.headers_raw, '')),
                                     'auto-submitted: auto-') = 0
                           AND instr(lower(COALESCE(b.headers_raw, '')),
                                     'multipart/report') = 0
                         ORDER BY m.date DESC, m.id DESC LIMIT 1) AS answer
           FROM follow_ups f)
         SELECT w.id, w.account_id, w.subject, w.recipients, w.sent_at,
                m.folder_id, m.thread_id, m.id, w.answer IS NOT NULL
         FROM waiting w
         LEFT JOIN messages m ON m.id = COALESCE(w.answer,
                                        (SELECT id FROM messages
                                         WHERE account_id = w.account_id
                                           AND message_id = w.message_id
                                         ORDER BY id LIMIT 1))
         WHERE w.due_at <= unixepoch() OR w.answer IS NOT NULL
         ORDER BY w.sent_at, w.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(FollowUp {
            id: r.get(0)?,
            account_id: r.get(1)?,
            subject: r.get(2)?,
            recipients: r.get(3)?,
            sent_at: r.get(4)?,
            folder_id: r.get(5)?,
            thread_id: r.get(6)?,
            message_id: r.get(7)?,
            answered: r.get(8)?,
        })
    })?;
    rows.collect()
}

/// The reminders that came due without an answer since the last look, each
/// handed out once: the ones to announce with a notification. Costs one indexed
/// probe when nothing has come due, which is nearly every time.
pub fn take_newly_due(conn: &Connection) -> rusqlite::Result<Vec<FollowUp>> {
    let mut stmt = conn
        .prepare_cached("SELECT id FROM follow_ups WHERE due_at <= unixepoch() AND notified = 0")?;
    let fresh: Vec<i64> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    if fresh.is_empty() {
        return Ok(Vec::new());
    }
    let unanswered: Vec<FollowUp> = due(conn)?
        .into_iter()
        .filter(|f| !f.answered && fresh.contains(&f.id))
        .collect();
    for f in &unanswered {
        conn.execute(
            "UPDATE follow_ups SET notified = 1 WHERE id = ?1",
            params![f.id],
        )?;
    }
    Ok(unanswered)
}

/// "This is done."
pub fn dismiss(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM follow_ups WHERE id = ?1", params![id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    const RAW: &[u8] = b"From: me@pci.co.id\r\nMessage-ID:\r\n <abc.123@pci.co.id>\r\nSubject: Jadwal\r\n\r\nMessage-ID: <not-this@x>\r\n";

    fn seed(conn: &Connection) -> i64 {
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a1', 'me@pci.co.id', 'pop3', 'zext.pci.co.id', 'zext.pci.co.id', 0)",
            [],
        )
        .unwrap();
        crate::db::drafts::create(conn, "a1", "new", None, "sup@x.com", "Jadwal", "Halo")
            .unwrap()
            .id
    }

    fn make_due(conn: &Connection) {
        conn.execute("UPDATE follow_ups SET due_at = unixepoch() - 1", [])
            .unwrap();
    }

    #[test]
    fn the_message_id_comes_from_the_headers_even_when_folded() {
        assert_eq!(message_id_of(RAW).as_deref(), Some("abc.123@pci.co.id"));
        assert_eq!(message_id_of(b"Subject: x\r\n\r\nbody"), None);
    }

    #[test]
    fn a_reminder_waits_its_days_then_comes_due() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let draft = seed(conn);
            set_draft_reminder(conn, draft, Some(3))?;
            assert_eq!(draft_reminder(conn, draft)?, Some(3));
            record_sent(conn, "a1", draft, RAW, "Jadwal", "sup@x.com")?;
            assert_eq!(draft_reminder(conn, draft)?, None, "used up by the send");
            assert!(due(conn)?.is_empty(), "not yet");
            make_due(conn);
            let list = due(conn)?;
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].subject, "Jadwal");
            assert_eq!(list[0].message_id, None, "Sent copy not synced yet");
            dismiss(conn, list[0].id)?;
            assert!(due(conn)?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_reminder_is_announced_once_when_it_comes_due() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let draft = seed(conn);
            set_draft_reminder(conn, draft, Some(3))?;
            record_sent(conn, "a1", draft, RAW, "Jadwal", "sup@x.com")?;
            assert!(take_newly_due(conn)?.is_empty(), "not yet");
            make_due(conn);
            let fresh = take_newly_due(conn)?;
            assert_eq!(fresh.len(), 1);
            assert_eq!(fresh[0].subject, "Jadwal");
            assert!(take_newly_due(conn)?.is_empty(), "only once");
            assert_eq!(due(conn)?.len(), 1, "still listed in the app");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn an_answered_reminder_is_never_announced() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let draft = seed(conn);
            set_draft_reminder(conn, draft, Some(1))?;
            record_sent(conn, "a1", draft, RAW, "Jadwal", "sup@x.com")?;
            make_due(conn);
            answer(conn)?;
            // A second letter of one's own is not an answer.
            conn.execute(
                "UPDATE messages SET from_addr = (SELECT upper(email) FROM accounts)",
                [],
            )?;
            assert!(!due(conn)?[0].answered);
            conn.execute("UPDATE messages SET from_addr = 'sup@x.com'", [])?;
            assert!(take_newly_due(conn)?.is_empty());
            // Out of the office, as it turns out: that is no answer.
            let reply: i64 = conn.query_row("SELECT id FROM messages", [], |r| r.get(0))?;
            conn.execute(
                "INSERT INTO message_bodies (message_id, headers_raw)
                 VALUES (?1, 'From: sup@x.com\r\nAuto-Submitted: auto-replied (zimbra; vacation)\r\n')",
                params![reply],
            )?;
            assert!(!due(conn)?[0].answered);
            assert_eq!(take_newly_due(conn)?.len(), 1);
            Ok(())
        })
        .unwrap();
    }

    /// A message arrives that answers the one sent in `RAW`.
    fn answer(conn: &Connection) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
             VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0)",
            [],
        )?;
        let folder = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO messages (account_id, folder_id, uid, date, is_read, is_starred,
                                   has_attachments, body_state)
             VALUES ('a1', ?1, 9, 0, 0, 0, 0, 1)",
            params![folder],
        )?;
        let reply = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO message_refs (message_id, ref) VALUES (?1, 'abc.123@pci.co.id')",
            params![reply],
        )?;
        Ok(())
    }

    #[test]
    fn a_reply_does_not_end_the_reminder() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let draft = seed(conn);
            set_draft_reminder(conn, draft, Some(1))?;
            record_sent(conn, "a1", draft, RAW, "Jadwal", "sup@x.com")?;
            assert!(due(conn)?.is_empty());
            // Answered before its day: shown at once, to be ended or kept, and
            // opens the answer.
            answer(conn)?;
            let reply: i64 = conn.query_row("SELECT id FROM messages", [], |r| r.get(0))?;
            for _ in 0..2 {
                let list = due(conn)?;
                assert_eq!(list.len(), 1);
                assert!(list[0].answered);
                assert_eq!(list[0].message_id, Some(reply));
                make_due(conn);
            }
            dismiss(conn, due(conn)?[0].id)?;
            assert!(due(conn)?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn no_reminder_asked_means_nothing_recorded() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let draft = seed(conn);
            record_sent(conn, "a1", draft, RAW, "Jadwal", "sup@x.com")?;
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM follow_ups", [], |r| r.get(0))?;
            assert_eq!(n, 0);
            set_draft_reminder(conn, draft, Some(99))?;
            assert_eq!(draft_reminder(conn, draft)?, Some(MAX_DAYS));
            set_draft_reminder(conn, draft, None)?;
            assert_eq!(draft_reminder(conn, draft)?, None);
            Ok(())
        })
        .unwrap();
    }

    /// on IMAP the headers come first; an out-of-office note is one before its body is here.
    #[test]
    fn an_out_of_office_note_without_its_body_is_no_answer() {
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@x.com', 'custom', 'h', 'h', 0);
                 INSERT INTO folders (id, account_id, imap_name, role, display_name)
                 VALUES (3, 'a', 'INBOX', 'inbox', 'Inbox');
                 INSERT INTO follow_ups (account_id, message_id, subject, recipients, sent_at, due_at)
                 VALUES ('a', 'q@x.com', 's', 'ann@x.com', 0, unixepoch() + 86400);",
            )?;
            let raw = b"Message-ID: <r@x.com>\r\nFrom: ann@x.com\r\nIn-Reply-To: <q@x.com>\r\nSubject: Automatic reply\r\nAuto-Submitted: auto-replied\r\n\r\nAway";
            let msg = crate::mail::parse::parse_headers("a", 3, 1, raw, None, None, false, false, false);
            let (pk, _) = crate::db::queries::insert_message(conn, &msg)?.unwrap();
            // As the header pass does.
            assert!(is_by_machine(raw) && !is_by_machine(b"Subject: Re: auto\r\n\r\n"));
            crate::db::bodies::keep_headers(conn, pk, raw)?;
            assert!(due(conn)?.is_empty(), "shown as answered: {:?}", due(conn)?);
            Ok(())
        })
        .unwrap();
    }
}

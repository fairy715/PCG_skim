//! Read receipts (fork addition): asking for one on mail we send, noting the
//! ones that come back, and answering — only ever on the user's click — the
//! ones other people ask of us.

use crate::mail::parse::ReceiptFacts;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

/// Ask for a receipt on a draft, or take the request back.
pub fn set_draft_receipt(conn: &Connection, draft_id: i64, on: bool) -> rusqlite::Result<()> {
    if on {
        conn.execute(
            "INSERT OR IGNORE INTO draft_receipts (draft_id) VALUES (?1)",
            params![draft_id],
        )?;
    } else {
        conn.execute(
            "DELETE FROM draft_receipts WHERE draft_id = ?1",
            params![draft_id],
        )?;
    }
    Ok(())
}

pub fn draft_receipt(conn: &Connection, draft_id: i64) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM draft_receipts WHERE draft_id = ?1")?
        .exists(params![draft_id])
}

/// File what a message's body said about receipts: that it *is* one (someone
/// opened mail of ours), or that it asks for one. Called wherever a body is
/// stored, so it must be safe to run again on a refetch.
pub fn record(conn: &Connection, message_pk: i64, facts: &ReceiptFacts) -> rusqlite::Result<()> {
    if let Some(receipt) = &facts.receipt {
        // The reader the report names; failing that, whoever sent it.
        conn.execute(
            "INSERT OR IGNORE INTO read_receipts (account_id, message_id, reader, read_at)
             SELECT account_id, ?2, lower(COALESCE(?3, from_addr, '')), date
             FROM messages WHERE id = ?1",
            params![message_pk, receipt.original_message_id, receipt.reader],
        )?;
        // A receipt is never itself answered with a receipt.
        return Ok(());
    }
    if let Some(reply_to) = &facts.wanted_by {
        // Keeps the answer already given when the body is fetched again.
        conn.execute(
            "INSERT OR IGNORE INTO receipt_requests (message_pk, reply_to) VALUES (?1, ?2)",
            params![message_pk, reply_to],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadBy {
    pub reader: String,
    pub read_at: i64,
}

/// What the reading pane shows about receipts for one message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiptView {
    /// The sender asked for a receipt and the user hasn't decided yet.
    pub asked: bool,
    /// Who has opened this message, for one we sent — earliest first.
    pub read_by: Vec<ReadBy>,
}

impl ReceiptView {
    pub fn is_empty(&self) -> bool {
        !self.asked && self.read_by.is_empty()
    }
}

/// Folders where an unanswered request is not put to the user: mail of their
/// own, and mail they have thrown out or never trusted.
const NOT_ASKED_IN: &str = "'sent', 'drafts', 'trash', 'spam', 'junk'";

/// How old mail may be and still have its request put to the user. A receipt
/// for something read weeks later tells the sender nothing — and mail brought
/// in from an old mailbox would otherwise ask about years-old requests.
const ASK_WITHIN_SECS: i64 = 30 * 24 * 60 * 60;

pub fn view(conn: &Connection, message_pk: i64) -> rusqlite::Result<ReceiptView> {
    let asked = conn
        .prepare_cached(&format!(
            "SELECT 1 FROM receipt_requests q
             JOIN messages m ON m.id = q.message_pk
             JOIN accounts a ON a.id = m.account_id
             LEFT JOIN folders f ON f.id = m.folder_id
             WHERE q.message_pk = ?1 AND q.state = 0
               AND lower(COALESCE(m.from_addr, '')) != lower(a.email)
               AND COALESCE(f.role, '') NOT IN ({NOT_ASKED_IN})
               AND m.date > unixepoch() - {ASK_WITHIN_SECS}"
        ))?
        .exists(params![message_pk])?;
    let mut stmt = conn.prepare_cached(
        "SELECT r.reader, r.read_at FROM read_receipts r
         JOIN messages m ON m.account_id = r.account_id
                        AND trim(m.message_id, '<>') = r.message_id
         WHERE m.id = ?1 ORDER BY r.read_at, r.id",
    )?;
    let read_by = stmt
        .query_map(params![message_pk], |r| {
            Ok(ReadBy {
                reader: r.get(0)?,
                read_at: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ReceiptView { asked, read_by })
}

/// Everything the engine needs to send one receipt, so the queued op stands
/// on its own even if the mail it answers is gone by the time it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptJob {
    pub account_id: String,
    pub to: String,
    pub subject: String,
    pub original_message_id: String,
}

/// The user's answer to a request. Declining just remembers the answer;
/// agreeing also hands back the receipt to queue. `None` when there is
/// nothing left to answer (already answered, or the message is gone).
pub fn answer(
    conn: &Connection,
    message_pk: i64,
    send: bool,
) -> rusqlite::Result<Option<ReceiptJob>> {
    let job: Option<ReceiptJob> = conn
        .query_row(
            "SELECT m.account_id, q.reply_to, COALESCE(m.subject, ''),
                    trim(COALESCE(m.message_id, ''), '<>')
             FROM receipt_requests q JOIN messages m ON m.id = q.message_pk
             WHERE q.message_pk = ?1 AND q.state = 0",
            params![message_pk],
            |r| {
                Ok(ReceiptJob {
                    account_id: r.get(0)?,
                    to: r.get(1)?,
                    subject: r.get(2)?,
                    original_message_id: r.get(3)?,
                })
            },
        )
        .optional()?;
    let Some(job) = job else {
        return Ok(None);
    };
    conn.execute(
        "UPDATE receipt_requests SET state = ?2 WHERE message_pk = ?1",
        params![message_pk, if send { 1 } else { 2 }],
    )?;
    Ok(send.then_some(job))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::NewMessage;
    use crate::db::queries::insert_message;
    use crate::db::Db;
    use crate::mail::parse::ReadReceipt;

    /// An account with an inbox and a sent folder; returns their ids.
    fn seed(conn: &Connection) -> (i64, i64) {
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a1', 'Me@pci.co.id', 'custom', 'imap.x', 'smtp.x', 0)",
            [],
        )
        .unwrap();
        let folder = |name: &str, role: &str| {
            conn.execute(
                "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
                 VALUES ('a1', ?1, ?2, ?1, 0, 0)",
                params![name, role],
            )
            .unwrap();
            conn.last_insert_rowid()
        };
        (folder("INBOX", "inbox"), folder("Sent", "sent"))
    }

    fn message(conn: &mut Connection, folder: i64, uid: u32, id: &str, from: &str) -> i64 {
        insert_message(
            conn,
            &NewMessage {
                account_id: "a1".into(),
                folder_id: folder,
                uid,
                message_id: Some(format!("<{id}>")),
                subject: Some("Jadwal".into()),
                from_addr: Some(from.into()),
                date: now() + i64::from(uid),
                ..Default::default()
            },
        )
        .unwrap()
        .expect("stored")
        .0
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn wants(addr: &str) -> ReceiptFacts {
        ReceiptFacts {
            wanted_by: Some(addr.into()),
            receipt: None,
        }
    }

    #[test]
    fn a_draft_remembers_that_a_receipt_was_asked_for() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn);
            let draft = crate::db::drafts::create(conn, "a1", "new", None, "x@y.z", "s", "b")?.id;
            assert!(!draft_receipt(conn, draft)?);
            set_draft_receipt(conn, draft, true)?;
            set_draft_receipt(conn, draft, true)?;
            assert!(draft_receipt(conn, draft)?);
            set_draft_receipt(conn, draft, false)?;
            assert!(!draft_receipt(conn, draft)?);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_receipt_that_comes_back_shows_on_the_mail_we_sent() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let (inbox, sent) = seed(conn);
            let ours = message(conn, sent, 1, "po-1@pci.co.id", "me@pci.co.id");
            let other = message(conn, sent, 2, "po-2@pci.co.id", "me@pci.co.id");
            let mdn = message(conn, inbox, 3, "mdn-1@asics.com", "kiya@asics.com");
            let facts = ReceiptFacts {
                wanted_by: Some("loop@asics.com".into()),
                receipt: Some(ReadReceipt {
                    original_message_id: "po-1@pci.co.id".into(),
                    reader: Some("Kiya@asics.com".into()),
                }),
            };
            record(conn, mdn, &facts)?;
            record(conn, mdn, &facts)?; // a refetch
            let read_by = view(conn, ours)?.read_by;
            assert_eq!(read_by.len(), 1, "once, however often the body is stored");
            assert_eq!(read_by[0].reader, "kiya@asics.com");
            assert!(read_by[0].read_at >= now(), "when the receipt was sent");
            assert!(view(conn, other)?.is_empty());
            // The receipt itself asks nothing of us, whatever its headers say.
            assert!(view(conn, mdn)?.is_empty());
            // No reader named in the report: whoever sent it.
            let mdn2 = message(conn, inbox, 4, "mdn-2@asics.com", "yesi@asics.com");
            record(
                conn,
                mdn2,
                &ReceiptFacts {
                    wanted_by: None,
                    receipt: Some(ReadReceipt {
                        original_message_id: "po-1@pci.co.id".into(),
                        reader: None,
                    }),
                },
            )?;
            let readers: Vec<String> = view(conn, ours)?
                .read_by
                .into_iter()
                .map(|r| r.reader)
                .collect();
            assert_eq!(readers, ["kiya@asics.com", "yesi@asics.com"]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_request_is_put_to_the_user_once_and_answered_only_by_them() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            let (inbox, sent) = seed(conn);
            let asked = message(conn, inbox, 1, "q-1@asics.com", "kiya@asics.com");
            record(conn, asked, &wants("kiya@asics.com"))?;
            assert!(view(conn, asked)?.asked);

            // Declined: remembered, nothing to send, not asked again — not
            // even when the body is fetched afresh.
            assert_eq!(answer(conn, asked, false)?, None);
            assert!(!view(conn, asked)?.asked);
            record(conn, asked, &wants("kiya@asics.com"))?;
            assert!(!view(conn, asked)?.asked);
            assert_eq!(answer(conn, asked, true)?, None, "already answered");

            // Agreed: the receipt to send, once.
            let second = message(conn, inbox, 2, "q-2@asics.com", "kiya@asics.com");
            record(conn, second, &wants("boss@asics.com"))?;
            assert_eq!(
                answer(conn, second, true)?,
                Some(ReceiptJob {
                    account_id: "a1".into(),
                    to: "boss@asics.com".into(),
                    subject: "Jadwal".into(),
                    original_message_id: "q-2@asics.com".into(),
                })
            );
            assert_eq!(answer(conn, second, true)?, None);
            assert!(!view(conn, second)?.asked);

            // Mail from long ago — an old mailbox brought in — asks nothing now.
            let old = message(conn, inbox, 9, "q-9@asics.com", "kiya@asics.com");
            record(conn, old, &wants("kiya@asics.com"))?;
            assert!(view(conn, old)?.asked);
            conn.execute(
                "UPDATE messages SET date = unixepoch() - 31 * 86400 WHERE id = ?1",
                params![old],
            )?;
            assert!(!view(conn, old)?.asked);

            // Our own mail asking others is not a question for us.
            let mine = message(conn, sent, 3, "q-3@pci.co.id", "me@pci.co.id");
            record(conn, mine, &wants("me@pci.co.id"))?;
            assert!(!view(conn, mine)?.asked);
            let copy = message(conn, inbox, 4, "q-4@pci.co.id", "ME@pci.co.id");
            record(conn, copy, &wants("me@pci.co.id"))?;
            assert!(!view(conn, copy)?.asked, "a copy to myself");
            Ok(())
        })
        .unwrap();
    }
}

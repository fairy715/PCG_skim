//! What happens once the server has taken a message (fork addition).
//!
//! From that moment it must not go out again, whatever else goes wrong — and
//! the user must not be left without a record of it. So the draft goes away
//! and the copy for the Sent folder is written down in one step, as a queued
//! op of its own (`file_sent`): the app may close, the connection may drop,
//! and the copy is still filed later. It used to be filed on the way, where a
//! dead connection lost it without a word, and an app closed at that moment
//! sent the message a second time.

use crate::db::{bodies, drafts, follow_ups};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The op that files a copy.
pub const FILE_SENT: &str = "file_sent";

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("sent")
}

/// Put `raw` where it is safe until it has been filed.
pub fn keep(data_dir: &Path, raw: &[u8]) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let dir = folder(data_dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{}.eml", uuid::Uuid::new_v4().simple()));
    let mut file = std::fs::File::create(&path)?;
    file.write_all(raw)?;
    file.sync_all()?;
    Ok(path)
}

/// The server took this message: settle everything that hangs on it, all or
/// nothing. `draft` is what it was written as, if it was; `server_draft` the
/// Message-ID of the copy in the server's Drafts folder, to be removed there.
pub fn went_out(
    conn: &mut Connection,
    account_id: &str,
    raw: &[u8],
    copy: Option<&Path>,
    draft: Option<&drafts::Draft>,
    server_draft: Option<&str>,
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    if let Some(draft) = draft {
        // The reply reminder, if one was asked for.
        let to = [&draft.to, &draft.cc, &draft.bcc]
            .into_iter()
            .find(|field| !field.trim().is_empty())
            .unwrap_or(&draft.to);
        follow_ups::record_sent(&tx, account_id, draft.id, raw, &draft.subject, to)?;
        // Takes the op that sent it along.
        drafts::delete(&tx, draft.id)?;
    }
    if copy.is_some() || server_draft.is_some() {
        let payload = json!({
            "path": copy.map(|p| p.to_string_lossy()),
            "messageId": follow_ups::message_id_of(raw),
            "serverDraft": server_draft,
        });
        bodies::enqueue_op(&tx, account_id, FILE_SENT, &payload)?;
    }
    tx.commit()
}

/// A copy waiting to be filed.
pub struct Copy {
    path: PathBuf,
    pub raw: Vec<u8>,
    pub message_id: Option<String>,
}

/// The copy an op is about; `None` when it is not there any more.
pub fn copy_of(payload: &Value) -> Option<Copy> {
    let path = PathBuf::from(payload["path"].as_str()?);
    let raw = std::fs::read(&path).ok()?;
    let message_id = payload["messageId"].as_str().map(str::to_string);
    Some(Copy {
        path,
        raw,
        message_id,
    })
}

impl Copy {
    pub fn filed(self) {
        let _ = std::fs::remove_file(self.path);
    }
}

/// Remove copies no op asks for: those of accounts that are gone.
pub fn sweep(conn: &Connection, data_dir: &Path) -> rusqlite::Result<()> {
    let Ok(entries) = std::fs::read_dir(folder(data_dir)) else {
        return Ok(());
    };
    let wanted: std::collections::HashSet<PathBuf> = conn
        .prepare("SELECT payload FROM pending_ops WHERE kind = ?1")?
        .query_map([FILE_SENT], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .filter_map(|p| serde_json::from_str::<Value>(p).ok())
        .filter_map(|p| p["path"].as_str().map(PathBuf::from))
        .collect();
    for entry in entries.flatten() {
        if !wanted.contains(&entry.path()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn once_it_is_out_the_draft_is_gone_and_the_copy_is_written_down() {
        let dir = std::env::temp_dir().join(format!("skim-sent-{}", std::process::id()));
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@pci.co.id', 'custom', 'h', 'h', 0),
                        ('b', 'other@pci.co.id', 'custom', 'h', 'h', 0);",
            )?;
            let draft = drafts::create(conn, "a", "new", None, "ann@x.com", "Price", "Hi")?;
            bodies::enqueue_op(conn, "a", "send", &json!({ "draftId": draft.id }))?;
            let raw = b"Message-ID: <1@pci.co.id>\r\nSubject: Price\r\n\r\nHi";
            let path = keep(&dir, raw).unwrap();
            went_out(
                conn,
                "a",
                raw,
                Some(&path),
                Some(&draft),
                Some("d@skim.local"),
            )?;

            assert!(drafts::get(conn, draft.id)?.is_none());
            let (_, kind, payload, _) = bodies::next_op(conn, "a", true)?.expect("the copy");
            assert_eq!(kind, FILE_SENT, "and the send is not there to go out again");
            assert!(!bodies::is_outgoing(&kind));
            let payload: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload["serverDraft"], "d@skim.local");
            let copy = copy_of(&payload).expect("the message itself");
            assert_eq!(copy.raw, raw);
            assert_eq!(copy.message_id.as_deref(), Some("1@pci.co.id"));

            // Only what nobody asks for is swept away.
            let left_over = keep(&dir, b"x").unwrap();
            sweep(conn, &dir)?;
            assert!(path.exists() && !left_over.exists());
            copy.filed();
            assert!(!path.exists() && copy_of(&payload).is_none());

            // An invitation's answer has no draft; a full disk no copy.
            went_out(conn, "b", raw, None, None, None)?;
            assert!(bodies::next_op(conn, "b", false)?.is_none());
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

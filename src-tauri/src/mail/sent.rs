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
use crate::error::{Result, SkimError};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The op that files a copy.
pub const FILE_SENT: &str = "file_sent";

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("sent")
}

/// Send `raw` — once. A copy is on the disk before the server gets it, and is
/// renamed when the server has taken it (which a full disk does not prevent).
/// Should settling the rest fail then, or the app end, the next try finds it
/// by `id`, the Message-ID given when the letter was queued, and sends nothing.
/// Returns that copy; there is none where it could not be written.
pub async fn once(
    data_dir: &Path,
    raw: &[u8],
    id: Option<&str>,
    send: impl std::future::Future<Output = Result<()>>,
) -> Result<Option<PathBuf>> {
    let name = id.map_or_else(
        || uuid::Uuid::new_v4().simple().to_string(),
        |id| {
            let safe = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
            id.chars().map(safe).take(120).collect()
        },
    );
    let taken = folder(data_dir).join(format!("{name}.sent.eml"));
    if taken.exists() {
        return Ok(Some(taken));
    }
    let path = folder(data_dir).join(format!("{name}.eml"));
    let kept = keep(&path, raw);
    if let Err(e) = &kept {
        // No room: then there is none to note that it went out either.
        if matches!(
            e.kind(),
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
        ) {
            return Err(SkimError::other("io", e.to_string()));
        }
        tracing::warn!(error = %e, "cannot keep a copy of sent mail");
    }
    if let Err(e) = send.await {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    if kept.is_err() {
        return Ok(None);
    }
    Ok(Some(match std::fs::rename(&path, &taken) {
        Ok(()) => taken,
        Err(_) => path,
    }))
}

/// Write `raw` to the disk, all of it or nothing.
fn keep(path: &Path, raw: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::File::create(path)?;
    let written = file.write_all(raw).and_then(|()| file.sync_all());
    if written.is_err() {
        drop(file);
        let _ = std::fs::remove_file(path);
    }
    written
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

/// The copy an op is about; `None` when it is not there any more. One that
/// only cannot be read now (a virus scanner has it) is an error, to try again.
pub fn copy_of(payload: &Value) -> Result<Option<Copy>> {
    let Some(path) = payload["path"].as_str().map(PathBuf::from) else {
        return Ok(None);
    };
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let message_id = payload["messageId"].as_str().map(str::to_string);
    Ok(Some(Copy {
        path,
        raw,
        message_id,
    }))
}

impl Copy {
    pub fn filed(self) {
        let _ = std::fs::remove_file(self.path);
    }
}

/// How long a copy no op asks for is left alone: it may be of a letter that is
/// on its way right now, or that went out and has yet to be settled.
const LEFT_ALONE: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 3600);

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
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > LEFT_ALONE));
        if old && !wanted.contains(&entry.path()) {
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
            let path = folder(&dir).join("1.eml");
            keep(&path, raw).unwrap();
            went_out(
                conn,
                "a",
                raw,
                Some(&path),
                Some(&draft),
                Some("d@skim.local"),
            )?;

            assert!(drafts::get(conn, draft.id)?.is_none());
            let (_, kind, payload, _) = bodies::next_op(conn, "a", true, false)?.expect("the copy");
            assert_eq!(kind, FILE_SENT, "and the send is not there to go out again");
            assert!(!bodies::is_outgoing(&kind));
            let payload: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(payload["serverDraft"], "d@skim.local");
            let copy = copy_of(&payload).unwrap().expect("the message itself");
            assert_eq!(copy.raw, raw);
            assert_eq!(copy.message_id.as_deref(), Some("1@pci.co.id"));

            // Only what nobody asks for is swept away.
            let (new, old) = (folder(&dir).join("new.eml"), folder(&dir).join("old.eml"));
            let long_ago = std::time::SystemTime::now() - 2 * LEFT_ALONE;
            for file in [&new, &old] {
                keep(file, b"x").unwrap();
            }
            for file in [&path, &old] {
                let file = std::fs::File::options().write(true).open(file).unwrap();
                file.set_modified(long_ago).unwrap();
            }
            sweep(conn, &dir)?;
            assert!(path.exists() && new.exists() && !old.exists());
            copy.filed();
            assert!(!path.exists() && copy_of(&payload).unwrap().is_none());

            // An invitation's answer has no draft; a full disk no copy.
            went_out(conn, "b", raw, None, None, None)?;
            assert!(bodies::next_op(conn, "b", false, false)?.is_none());
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn what_the_server_took_is_not_sent_again_whatever_fails_after() {
        let dir = std::env::temp_dir().join(format!("skim-once-{}", uuid::Uuid::new_v4()));
        let times = std::cell::Cell::new(0);
        let send = |works: bool| {
            let times = &times;
            async move {
                times.set(times.get() + 1);
                match works {
                    true => Ok(()),
                    false => Err(SkimError::other("network", "down")),
                }
            }
        };
        let files = || std::fs::read_dir(folder(&dir)).unwrap().count();
        let id = Some("a.b@pci.co.id");
        assert!(once(&dir, b"raw", id, send(false)).await.is_err());
        assert_eq!((times.get(), files()), (1, 0), "nothing left behind");
        let first = once(&dir, b"raw", id, send(true)).await.unwrap().unwrap();
        // Settling failed, or the app ended: the same letter comes up again.
        let again = once(&dir, b"raw", id, send(true)).await.unwrap().unwrap();
        assert_eq!((times.get(), &again), (2, &first));
        assert_eq!(std::fs::read(&first).unwrap(), b"raw");
        // Another letter is another letter, and so is one without an id.
        once(&dir, b"raw", Some("c@pci.co.id"), send(true))
            .await
            .unwrap();
        once(&dir, b"raw", None, send(true)).await.unwrap();
        once(&dir, b"raw", None, send(true)).await.unwrap();
        assert_eq!(times.get(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

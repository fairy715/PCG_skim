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
use base64::prelude::{Engine, BASE64_STANDARD};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// The op that files a copy.
pub const FILE_SENT: &str = "file_sent";

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("sent")
}

/// The server took a message, and settling what hangs on it failed. Never a
/// letter that was not sent: to be settled later, however long that takes.
pub const SETTLING: &str = "settling";

/// The name of a copy whose letter is on its way, and of the note that stands
/// in for the name it gets afterwards, when it could not be given that.
fn copy_name(id: Option<&str>) -> String {
    id.map_or_else(
        || uuid::Uuid::new_v4().simple().to_string(),
        |id| {
            let safe = |c: char| if c.is_ascii_alphanumeric() { c } else { '_' };
            id.chars().map(safe).take(120).collect()
        },
    )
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
    let name = copy_name(id);
    let taken = folder(data_dir).join(format!("{name}.sent.eml"));
    // Not `.eml` yet: virus scanners take those apart, and hold on to them.
    let path = folder(data_dir).join(format!("{name}.part"));
    let note = path.with_extension("sent");
    if taken.exists() {
        return Ok(Some(taken));
    }
    if note.exists() {
        return Ok(path.exists().then_some(path));
    }
    let kept = keep(&path, raw);
    if let Err(e) = &kept {
        // No room: then there is none to note that it went out either.
        if is_full(e) {
            return Err(SkimError::other("disk_full", e.to_string()));
        }
        crate::append_log("skim-ops.log", &format!("no copy of a sent message: {e}"));
    }
    if let Err(e) = send.await {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    if kept.is_ok() {
        // A scanner may have the file right now, but not for long.
        for wait in [0, 50, 200, 500, 1500] {
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
            if std::fs::rename(&path, &taken).is_ok() {
                return Ok(Some(taken));
            }
        }
    }
    if let Err(e) = std::fs::write(&note, b"") {
        crate::append_log(
            "skim-ops.log",
            &format!("cannot note that a message went out: {e}"),
        );
    }
    Ok(kept.is_ok().then_some(path))
}

/// Whether the server has taken the letter queued under this Message-ID.
pub fn is_out(data_dir: &Path, id: &str) -> bool {
    let name = copy_name(Some(id));
    ["sent.eml", "sent"]
        .iter()
        .any(|end| folder(data_dir).join(format!("{name}.{end}")).exists())
}

/// The copy of a letter the server has taken, as it lies under `data_dir`.
pub fn copy_that_went(data_dir: &Path, id: &str) -> Option<PathBuf> {
    let name = copy_name(Some(id));
    let of = |end: &str| folder(data_dir).join(format!("{name}.{end}"));
    let (taken, part) = (of("sent.eml"), of("part"));
    if taken.exists() {
        return Some(taken);
    }
    (of("sent").exists() && part.exists()).then_some(part)
}

/// Whether a file could not be written for want of room.
pub fn is_full(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    matches!(e.kind(), StorageFull | QuotaExceeded)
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
/// Without a `copy` on the disk the op carries the message itself; `filed`
/// says that the server puts one in the Sent folder on its own.
pub fn went_out(
    conn: &mut Connection,
    account_id: &str,
    raw: &[u8],
    copy: Option<&Path>,
    filed: bool,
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
        // Its copy in the list of Drafts: the one on the server goes a little
        // later, and until then this one could be opened and sent again.
        if server_draft.is_some() {
            if let Some(copy) = drafts::live_copy(&tx, draft.id)? {
                crate::mail::local_store::take_message(&tx, copy)?;
            }
        }
        // Takes the op that sent it along.
        drafts::delete(&tx, draft.id)?;
    }
    if !filed || server_draft.is_some() {
        let inline = (!filed && copy.is_none()).then(|| BASE64_STANDARD.encode(raw));
        let payload = json!({
            "path": copy.filter(|_| !filed).map(|p| p.to_string_lossy()),
            "raw": inline,
            "messageId": follow_ups::message_id_of(raw),
            "serverDraft": server_draft,
            "subject": draft.map(|d| &d.subject),
        });
        bodies::enqueue_op(&tx, account_id, FILE_SENT, &payload)?;
    }
    tx.commit()
}

/// A copy waiting to be filed.
pub struct Copy {
    path: Option<PathBuf>,
    pub raw: Vec<u8>,
    pub message_id: Option<String>,
}

/// The copy an op is about; `None` when it is not there any more. One that
/// only cannot be read now (a virus scanner has it) is an error, to try again.
pub fn copy_of(payload: &Value) -> Result<Option<Copy>> {
    let message_id = payload["messageId"].as_str().map(str::to_string);
    if let Some(raw) = payload["raw"].as_str() {
        return Ok(BASE64_STANDARD.decode(raw).ok().map(|raw| Copy {
            path: None,
            raw,
            message_id,
        }));
    }
    let Some(path) = payload["path"].as_str().map(PathBuf::from) else {
        return Ok(None);
    };
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(Some(Copy {
        path: Some(path),
        raw,
        message_id,
    }))
}

impl Copy {
    pub fn filed(self) {
        if let Some(path) = self.path {
            remove(&path);
        }
    }
}

/// Remove a copy, and the note that it went out if there is one.
pub fn remove(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(path.with_extension("sent"));
}

/// The copies an account's queue still asks for.
pub fn copies_of(conn: &Connection, account_id: &str) -> rusqlite::Result<Vec<PathBuf>> {
    conn.prepare(
        "SELECT json_extract(payload, '$.path') FROM pending_ops
         WHERE account_id = ?1 AND kind = ?2 AND json_valid(payload)",
    )?
    .query_map([account_id, FILE_SENT], |r| r.get::<_, Option<String>>(0))?
    .filter_map(|path| path.map(|p| p.map(PathBuf::from)).transpose())
    .collect()
}

/// Take up again the copies that were given up on: each is the only record of
/// its letter, and what was in the way may be gone. The same for mail that is
/// still to be shown again.
pub fn retry(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE pending_ops SET state = 'pending', attempts = 0, not_before = 0
         WHERE kind IN (?1, ?2) AND state = 'failed'",
        [FILE_SENT, bodies::BRING_BACK],
    )?;
    Ok(())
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
                false,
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

            // Gmail files what it sends, and an answer to an invitation has no draft.
            went_out(conn, "b", raw, None, true, None, None)?;
            assert!(bodies::next_op(conn, "b", false, false)?.is_none());

            // No file could be written: the op itself has the message.
            went_out(conn, "b", raw, None, false, None, None)?;
            let (id, _, payload, _) = bodies::next_op(conn, "b", false, false)?.expect("the copy");
            let payload: Value = serde_json::from_str(&payload).unwrap();
            assert_eq!(copy_of(&payload).unwrap().unwrap().raw, raw);
            assert!(copies_of(conn, "b")?.is_empty());
            assert_eq!(copies_of(conn, "a")?, std::slice::from_ref(&path));

            // Given up on, it is taken up again with the next start.
            bodies::fail_op(conn, id, "no")?;
            assert!(bodies::next_op(conn, "b", false, false)?.is_none());
            retry(conn)?;
            assert!(bodies::next_op(conn, "b", false, false)?.is_some());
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

        // It went out, and its copy could not be renamed: a folder is in the
        // way here, a virus scanner on a real computer.
        let blocked = folder(&dir).join("d_pci_co_id.part");
        let id = Some("d@pci.co.id");
        let taking_over = async {
            std::fs::remove_file(&blocked).unwrap();
            send(true).await
        };
        assert_eq!(
            once(&dir, b"raw", id, taking_over).await.unwrap(),
            Some(blocked)
        );
        assert_eq!(once(&dir, b"raw", id, send(true)).await.unwrap(), None);
        // No copy at all: the letter goes out, and only once.
        std::fs::create_dir(folder(&dir).join("e_pci_co_id.part")).unwrap();
        let id = Some("e@pci.co.id");
        assert_eq!(once(&dir, b"raw", id, send(true)).await.unwrap(), None);
        assert!(once(&dir, b"raw", id, send(true)).await.is_ok());
        assert_eq!(times.get(), 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// a letter saved to Drafts and then sent, on an IMAP account.
    #[test]
    fn a_letter_that_went_out_is_not_offered_from_drafts() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@x.com', 'custom', 'h', 'h', 0);
                 INSERT INTO folders (id, account_id, imap_name, role, display_name)
                 VALUES (3, 'a', 'Drafts', 'drafts', 'Drafts');",
            )?;
            let msg = crate::db::models::NewMessage {
                account_id: "a".into(),
                folder_id: 3,
                uid: 1,
                date: 100,
                message_id: Some("m@skim.local".into()),
                subject: Some("Price".into()),
                ..Default::default()
            };
            let (pk, _) = crate::db::queries::insert_message(conn, &msg)?.unwrap();
            let d = drafts::create_server_draft(
                conn,
                "a",
                "new",
                None,
                "ann@x.com",
                "",
                "",
                "Price",
                "Hi",
                pk,
                "m@skim.local",
            )?;
            let raw = b"Message-ID: <m@skim.local>\r\nSubject: Price\r\n\r\nHi";
            went_out(conn, "a", raw, None, false, Some(&d), Some("m@skim.local"))?;
            let left: i64 = conn.query_row(
                "SELECT count(*) FROM messages WHERE folder_id = 3",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                left, 0,
                "still in the Drafts list, to be opened and sent once more"
            );
            Ok(())
        })
        .unwrap();
    }
}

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
use crate::db::{accounts as db_accounts, Db};
use crate::error::{Result, SkimError};
use crate::mail::sync::{SyncCommand, SyncHandle};
use crate::mail::{imap_client, local_store, pop3_client, smtp};
use serde_json::json;
use std::collections::HashSet;
use std::path::PathBuf;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;

/// No IDLE in POP3, so this poll is the only way new mail is noticed.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(180);
/// Messages downloaded per pass. A first sync of a deep maildrop runs as many
/// short passes rather than one long one, so sending, stopping and the UI are
/// never stuck behind it; the next pass starts as soon as this one ends.
const BATCH: usize = 50;
/// An op that keeps failing for a non-transient reason is given up on.
const MAX_ATTEMPTS: i64 = 5;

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
           PRIMARY KEY (account_id, uidl)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS pop3_options (
           account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
           keep_days  INTEGER NOT NULL
         );",
    )?;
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

/// Passes a message may fail in before it is given up on. One message that
/// cannot be stored (an antivirus refusing its attachment) or downloaded (too
/// large) must not hold back the rest of the mailbox, nor be fetched again
/// every few minutes for ever.
const MAX_TRIES: i64 = 3;

/// Count one more failure for `uidl`. True when that was its last chance:
/// it is then remembered as given up on, so later passes neither fetch it
/// again nor ever remove it from the server — it was not stored here.
fn note_failure(
    conn: &rusqlite::Connection,
    account_id: &str,
    uidl: &str,
) -> rusqlite::Result<bool> {
    let tries: i64 = conn.query_row(
        "INSERT INTO pop3_failed (account_id, uidl, tries) VALUES (?1, ?2, 1)
         ON CONFLICT(account_id, uidl) DO UPDATE SET tries = tries + 1
         RETURNING tries",
        rusqlite::params![account_id, uidl],
        |r| r.get(0),
    )?;
    if tries < MAX_TRIES {
        return Ok(false);
    }
    conn.execute(
        "INSERT OR IGNORE INTO pop3_seen (account_id, uidl, seen_at, given_up)
         VALUES (?1, ?2, ?3, 1)",
        rusqlite::params![account_id, uidl, now_unix()],
    )?;
    conn.execute(
        "DELETE FROM pop3_failed WHERE account_id = ?1 AND uidl = ?2",
        rusqlite::params![account_id, uidl],
    )?;
    Ok(true)
}

/// Which maildrop entries to download now, newest first, and whether more are
/// left for a later pass. `seen` holds the unique ids already downloaded.
fn plan_batch(
    listing: &[pop3_client::Listing],
    seen: &HashSet<String>,
    batch: usize,
) -> (Vec<pop3_client::Listing>, bool) {
    let mut fresh: Vec<pop3_client::Listing> = listing
        .iter()
        .filter(|l| !seen.contains(&l.uidl))
        .cloned()
        .collect();
    // Higher message numbers arrived later; the user wants those first.
    fresh.sort_by_key(|l| std::cmp::Reverse(l.number));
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

/// Message numbers to remove from the server this pass: ones downloaded long
/// enough ago (`expired`, already safely stored here).
fn expired_numbers(listing: &[pop3_client::Listing], expired: &HashSet<String>) -> Vec<u32> {
    listing
        .iter()
        .filter(|l| expired.contains(&l.uidl))
        .map(|l| l.number)
        .collect()
}

struct Engine {
    app: AppHandle,
    db: Db,
    account: Account,
    data_dir: PathBuf,
    /// Access token and its expiry, for a Microsoft 365 mailbox signed in
    /// with OAuth; the password accounts never fill it.
    oauth_token: Option<(String, i64)>,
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
}

/// A pass that failed part-way. What it stored before the failure is kept.
#[derive(Debug)]
pub struct PartialPass {
    pub inbox: i64,
    pub stored: Vec<i64>,
    pub error: SkimError,
}

impl From<SkimError> for PartialPass {
    fn from(error: SkimError) -> Self {
        PartialPass {
            inbox: 0,
            stored: Vec::new(),
            error,
        }
    }
}

/// Count a failure for one maildrop entry; see [`note_failure`].
async fn give_up_later(db: &Db, account_id: &str, uidl: &str) {
    let (account_id, uidl) = (account_id.to_string(), uidl.to_string());
    let outcome = db
        .call(move |conn| note_failure(conn, &account_id, &uidl))
        .await;
    match outcome {
        Ok(true) => tracing::warn!("giving up on a POP3 message after {MAX_TRIES} tries"),
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, "cannot record a POP3 failure"),
    }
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
        let days = keep_days(conn, &account_id)?;
        let cutoff = days.map(|d| now_unix() - i64::from(d) * 86_400);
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
        })
    })
    .await
}

/// One download pass: log in, list the maildrop, fetch up to `batch` messages
/// not seen before into the local inbox, log out. Independent of the app
/// window, so it can run against a real server in a test. `progress` gets
/// `(inbox, done, total)` after each message.
pub async fn download_pass(
    db: &Db,
    data_dir: &std::path::Path,
    account: &Account,
    credentials: &imap_client::Credentials,
    batch: usize,
    mut progress: impl FnMut(i64, usize, usize),
) -> std::result::Result<Pass, PartialPass> {
    let LocalState {
        inbox,
        initial_done,
        seen,
        expired,
        keep_none,
    } = local_state(db, &account.id).await?;
    let partial = |stored: Vec<i64>, error| PartialPass {
        inbox,
        stored,
        error,
    };
    let mut session = pop3_client::login_with(
        &account.imap_host,
        account.imap_port,
        account.login_user(),
        credentials,
    )
    .await
    .map_err(|e| partial(Vec::new(), e))?;
    let listing = match session.uidl().await {
        Ok(listing) => listing,
        Err(e) => {
            session.quit().await;
            return Err(partial(Vec::new(), e));
        }
    };
    let (todo, more) = plan_batch(&listing, &seen, batch);
    let stale = stale_ids(&listing, &seen);
    let total = todo.len();

    let mut stored = Vec::new();
    // Message numbers this pass stored safely here.
    let mut fetched = Vec::new();
    let mut failure = None;
    for (done, entry) in todo.into_iter().enumerate() {
        let raw = match session.retr(entry.number).await {
            Ok(raw) => raw,
            Err(e) => {
                // A refusal or an oversized message is this message's
                // problem; the connection is out of step after either, so
                // the pass ends here. A network failure is nobody's fault.
                if e.code() != "network" {
                    give_up_later(db, &account.id, &entry.uidl).await;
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
                let pk = match local_store::store_raw(
                    conn,
                    &data_dir,
                    &account_id,
                    inbox,
                    &raw,
                    false,
                ) {
                    Ok(pk) => pk,
                    Err(e) => return Ok(Err(e)),
                };
                // Recorded only once the message is safely stored: a crash
                // in between costs one duplicate, never a lost message.
                // The server's copy stays for good when a file is missing here.
                let incomplete = match pk {
                    Some(pk) => crate::db::bodies::has_unwritten_files(conn, pk)?,
                    None => false,
                };
                conn.execute(
                    "INSERT OR IGNORE INTO pop3_seen (account_id, uidl, seen_at, given_up)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![account_id, uidl, now_unix(), incomplete],
                )?;
                conn.execute(
                    "DELETE FROM pop3_failed WHERE account_id = ?1 AND uidl = ?2",
                    rusqlite::params![account_id, uidl],
                )?;
                Ok(Ok((pk, incomplete)))
            })
            .await;
        match outcome {
            Ok(Ok((pk, incomplete))) => {
                stored.extend(pk);
                if !incomplete {
                    fetched.push(entry.number);
                }
            }
            // This message would not store; the next one may. Keep going.
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "cannot store a POP3 message");
                give_up_later(db, &account.id, &entry.uidl).await;
                failure = Some(e);
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
        progress(inbox, done + 1, total);
    }
    // Mail kept on the server for the days the user chose goes now. Only
    // after a clean pass: after a failure the connection may be out of step.
    // The server removes it at QUIT, and the next pass forgets its id as stale.
    let mut removed = 0;
    if failure.is_none() {
        let mut due = expired_numbers(&listing, &expired);
        if keep_none {
            due.extend(fetched);
        }
        for number in due {
            if let Err(e) = session.dele(number).await {
                tracing::warn!(error = %e, "POP3 server refused to delete a message");
                break;
            }
            removed += 1;
        }
    }
    session.quit().await;
    if let Some(e) = failure {
        return Err(partial(stored, e));
    }

    let account_id = account.id.clone();
    let finished = !more;
    let cleanup = db
        .call(move |conn| {
            let tx = conn.transaction()?;
            for id in &stale {
                tx.execute(
                    "DELETE FROM pop3_seen WHERE account_id = ?1 AND uidl = ?2",
                    rusqlite::params![account_id, id],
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
    })
}

impl Engine {
    fn emit_status(&self, state: &str, message: Option<String>) {
        let _ = self.app.emit(
            "sync:status",
            json!({ "accountId": self.account.id, "state": state, "message": message }),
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
        crate::mail::sync::resolve_credentials(&self.account, &mut self.oauth_token).await
    }

    async fn download(&mut self) -> Result<Pass> {
        let credentials = self.credentials().await?;
        let app = self.app.clone();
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
            },
        )
        .await;
        // What was stored is real and should show up now, even when the pass
        // then failed part-way.
        let (inbox, stored) = match &pass {
            Ok(p) => (p.inbox, p.stored.as_slice()),
            Err(partial) => (partial.inbox, partial.stored.as_slice()),
        };
        if !stored.is_empty() {
            let _ = self.app.emit("mail:updated", json!({ "folderId": inbox }));
        }
        let pass = pass.map_err(|partial| partial.error)?;
        // Mail that was already in the maildrop when the account was added is
        // history, not news: only arrivals after the first full download toast.
        if pass.initial_done && !pass.stored.is_empty() {
            let _ = self
                .app
                .emit("mail:new", json!({ "count": pass.stored.len() }));
            crate::notify::notify_new_mail(&self.app, &self.db, &pass.stored).await;
        }
        Ok(pass)
    }

    /// One pass. Returns whether another should follow straight away.
    async fn run_sync(&mut self) -> bool {
        self.emit_status("syncing", None);
        let again = match self.download().await {
            Ok(pass) => {
                self.emit_status("idle", None);
                // `stored` guards against spinning on a maildrop whose entries
                // can never be stored: no progress, no immediate retry.
                pass.more && !pass.stored.is_empty()
            }
            Err(e) => {
                tracing::warn!(error = %e, "POP3 sync failed");
                self.emit_status("error", Some(e.to_string()));
                false
            }
        };
        crate::badge::refresh(&self.app).await;
        again
    }

    // ---- offline op queue ----------------------------------------------

    async fn drain_ops(&mut self) {
        loop {
            let account_id = self.account.id.clone();
            let next: Option<(i64, String, String, i64)> = match self
                .db
                .call(move |conn| {
                    use rusqlite::OptionalExtension;
                    conn.query_row(
                        "SELECT id, kind, payload, attempts FROM pending_ops
                         WHERE account_id = ?1 AND state = 'pending'
                           AND not_before <= unixepoch()
                         ORDER BY id LIMIT 1",
                        rusqlite::params![account_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                })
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
                    let _ = self.finish_op(op_id, Err("unreadable".into())).await;
                    continue;
                }
            };
            match self.execute_op(&kind, &parsed).await {
                Ok(()) => {
                    let _ = self.finish_op(op_id, Ok(())).await;
                }
                Err(e) => {
                    tracing::warn!(op = %kind, error = %e, "op failed");
                    // Transient — leave it queued and retry on the next drain.
                    if matches!(e.code(), "network" | "tls") {
                        break;
                    }
                    if attempts + 1 >= MAX_ATTEMPTS {
                        let _ = self.finish_op(op_id, Err(e.to_string())).await;
                        let _ = self.app.emit(
                            "ops:failed",
                            json!({ "kind": kind, "message": e.to_string() }),
                        );
                    } else {
                        let _ = self
                            .db
                            .call(move |conn| {
                                conn.execute(
                                    "UPDATE pending_ops SET attempts = attempts + 1 WHERE id = ?1",
                                    rusqlite::params![op_id],
                                )
                                .map(|_| ())
                            })
                            .await;
                        break;
                    }
                }
            }
        }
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

    /// File a sent message in the local Sent folder, already read.
    async fn file_sent(&self, raw: Vec<u8>) {
        let account_id = self.account.id.clone();
        let data_dir = self.data_dir.clone();
        let filed = self
            .db
            .call(move |conn| {
                local_store::ensure_folders(conn, &account_id)?;
                let Some(sent) = local_store::folder_by_role(conn, &account_id, "sent")? else {
                    return Ok(None);
                };
                Ok(
                    local_store::store_raw(conn, &data_dir, &account_id, sent, &raw, true)
                        .ok()
                        .flatten()
                        .map(|_| sent),
                )
            })
            .await;
        match filed {
            Ok(Some(sent)) => {
                let _ = self.app.emit("mail:updated", json!({ "folderId": sent }));
            }
            // The message did go out; not having a local copy is a loss worth
            // a log line, not a reason to send it again.
            Ok(None) => tracing::warn!("sent message was not filed locally"),
            Err(e) => tracing::warn!(error = %e, "cannot file sent message locally"),
        }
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
            None,
            false,
        )?;
        self.smtp_send(&raw).await?;
        // The server took it: start waiting for an answer, if one was asked
        // for (fork addition). A failure here costs the reminder, not the mail.
        {
            let account_id = self.account.id.clone();
            let raw = raw.clone();
            let (subject, to) = (draft.subject.clone(), draft.to.clone());
            if let Err(e) = self
                .db
                .call(move |conn| {
                    crate::db::follow_ups::record_sent(
                        conn,
                        &account_id,
                        draft_id,
                        &raw,
                        &subject,
                        &to,
                    )
                })
                .await
            {
                tracing::warn!(error = %e, "cannot record the reply reminder");
            }
        }
        self.file_sent(raw).await;

        let data_dir = self.data_dir.clone();
        let left = self
            .db
            .call(move |conn| {
                let left = local_store::remove_draft_copy(conn, &data_dir, draft_id)?;
                crate::db::drafts::delete(conn, draft_id)?;
                Ok(left)
            })
            .await?;
        if let Some(folder) = left {
            let _ = self.app.emit("mail:updated", json!({ "folderId": folder }));
        }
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
        let mut refs = self.outgoing_refs(draft.reply_to_message_id).await?;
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
    async fn outgoing_refs(&self, reply_to_message_id: Option<i64>) -> Result<smtp::OutgoingRefs> {
        let Some(parent_id) = reply_to_message_id else {
            return Ok(smtp::OutgoingRefs::default());
        };
        self.db
            .call(move |conn| {
                use rusqlite::OptionalExtension;
                let row: Option<(Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT message_id, references_ids FROM messages WHERE id = ?1",
                        rusqlite::params![parent_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let (msgid, refs_json) = row.unwrap_or((None, None));
                let mut references: Vec<String> = refs_json
                    .and_then(|j| serde_json::from_str::<Vec<String>>(&j).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| format!("<{r}>"))
                    .collect();
                let in_reply_to = msgid.map(|m| format!("<{m}>"));
                if let Some(irt) = &in_reply_to {
                    references.push(irt.clone());
                }
                Ok(smtp::OutgoingRefs {
                    in_reply_to,
                    references,
                    ..Default::default()
                })
            })
            .await
    }

    async fn execute_rsvp(&mut self, payload: &serde_json::Value) -> Result<()> {
        let to = payload["to"].as_str().unwrap_or_default();
        let subject = payload["subject"].as_str().unwrap_or_default();
        let text_body = payload["textBody"].as_str().unwrap_or_default();
        let ics = payload["ics"].as_str().unwrap_or_default();
        if to.is_empty() || ics.is_empty() {
            return Ok(());
        }
        let raw = smtp::build_calendar_reply(&self.account, to, subject, text_body, ics)?;
        self.smtp_send(&raw).await?;
        self.file_sent(raw).await;
        Ok(())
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
    };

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
        };
        // Folders first, so a brand-new account has a sidebar before (and even
        // without) its first successful login.
        let account_id = engine.account.id.clone();
        let _ = engine
            .db
            .call(move |conn| {
                ensure_schema(conn)?;
                local_store::ensure_folders(conn, &account_id)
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
            10,
        );
        assert_eq!(batch, listing(&[(3, "c")]));
        assert!(!more);
    }

    #[test]
    fn the_newest_mail_comes_first() {
        let (batch, _) = plan_batch(&listing(&[(1, "a"), (2, "b"), (3, "c")]), &seen(&[]), 10);
        let order: Vec<u32> = batch.iter().map(|l| l.number).collect();
        assert_eq!(order, [3, 2, 1]);
    }

    #[test]
    fn a_deep_maildrop_is_taken_a_batch_at_a_time() {
        let (batch, more) = plan_batch(&listing(&[(1, "a"), (2, "b"), (3, "c")]), &seen(&[]), 2);
        assert_eq!(batch.len(), 2);
        assert!(more, "the rest waits for the next pass");
        assert_eq!(batch[0].number, 3);
    }

    #[test]
    fn nothing_new_means_nothing_to_do() {
        let (batch, more) = plan_batch(&listing(&[(1, "a")]), &seen(&["a"]), 10);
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
            assert!(!note_failure(conn, "acc", "bad")?);
            assert!(!note_failure(conn, "acc", "bad")?);
            assert!(note_failure(conn, "acc", "bad")?);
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
            for _ in 0..MAX_TRIES {
                note_failure(conn, "acc", "lost")?;
            }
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
            assert!(plan_batch(&maildrop, &state.seen, 10).0.is_empty());
            expired_numbers(&maildrop, &state.expired)
        };
        // "Don't keep": what is stored here goes at once, the other stays.
        db.with(|conn| set_keep_days(conn, "acc", Some(0))).unwrap();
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

    #[test]
    fn only_mail_past_its_kept_days_leaves_the_server() {
        let numbers = expired_numbers(
            &listing(&[(1, "old"), (2, "new"), (3, "fresh")]),
            &seen(&["old"]),
        );
        assert_eq!(numbers, [1]);
        assert!(expired_numbers(&listing(&[(1, "a")]), &seen(&[])).is_empty());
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
}

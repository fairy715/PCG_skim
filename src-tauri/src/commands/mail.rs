use crate::db::models::{
    Folder, InviteView, RenderedBody, ThreadDetail, ThreadRow, TranslateState,
};
use crate::db::{bodies, queries};
use crate::error::{Result, SkimError};
use crate::mail::{ics, lang, sanitize, suspicion};
use crate::state::AppState;
use serde_json::json;
use tauri::{AppHandle, Emitter, State};

/// Parse the message's calendar part (if any) into card data. Any failure
/// degrades to None — the message then renders as a plain email.
pub async fn load_invite(state: &AppState, message_id: i64) -> Option<InviteView> {
    let found: Option<(String, String)> = state
        .db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            let Some(path) = bodies::find_calendar_part(conn, message_id)? else {
                return Ok(None);
            };
            let account_id: Option<String> = conn
                .query_row(
                    "SELECT account_id FROM messages WHERE id = ?1",
                    rusqlite::params![message_id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(account_id.map(|a| (path, a)))
        })
        .await
        .ok()
        .flatten();
    let (path, account_id) = found?;
    let bytes = tokio::fs::read(&path).await.ok()?;
    let inv = ics::parse_invite(&bytes)?;

    let uid = inv.uid.clone();
    let my_response: Option<String> = state
        .db
        .call(move |conn| bodies::get_rsvp(conn, &account_id, &uid))
        .await
        .ok()
        .flatten()
        .map(|p| p.to_lowercase());

    let (reply_attendee, reply_partstat) = if inv.method == ics::InviteMethod::Reply {
        match inv.attendees.first() {
            Some(a) => (
                Some(a.name.clone().unwrap_or_else(|| a.email.clone())),
                a.partstat.clone().map(|p| p.to_lowercase()),
            ),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    Some(InviteView {
        method: inv.method.as_str().to_string(),
        can_rsvp: inv.method == ics::InviteMethod::Request && inv.organizer_email.is_some(),
        uid: inv.uid,
        sequence: inv.sequence,
        summary: inv.summary,
        location: inv.location,
        organizer_name: inv.organizer_name,
        organizer_email: inv.organizer_email,
        starts_at: inv.starts_at,
        ends_at: inv.ends_at,
        is_all_day: inv.is_all_day,
        start_date: inv.start_date,
        end_date: inv.end_date,
        rrule: inv.rrule,
        attendee_count: inv.attendees.len(),
        my_response,
        reply_attendee,
        reply_partstat,
    })
}

#[tauri::command]
pub async fn list_folders(state: State<'_, AppState>, account_id: String) -> Result<Vec<Folder>> {
    state
        .db
        .read("list_folders", move |conn| {
            queries::list_folders(conn, &account_id)
        })
        .await
}

/// Which account a folder belongs to — lets the frontend switch the active
/// account before opening a location that lives in another mailbox (toast
/// clicks, cold-start pending opens, AI citations).
#[tauri::command]
pub async fn folder_account_id(state: State<'_, AppState>, folder_id: i64) -> Result<String> {
    state
        .db
        .read("folder_account_id", move |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT account_id FROM folders WHERE id = ?1",
                rusqlite::params![folder_id],
                |r| r.get(0),
            )
            .optional()
        })
        .await?
        .ok_or_else(|| SkimError::other("mail", "folder not found"))
}

#[tauri::command]
pub async fn list_threads(
    state: State<'_, AppState>,
    folder_id: i64,
    offset: i64,
    limit: i64,
    sort: Option<queries::ListSort>,
    filter: Option<queries::ListFilter>,
) -> Result<Vec<ThreadRow>> {
    state
        .db
        .read("list_threads", move |conn| {
            queries::list_threads(
                conn,
                folder_id,
                offset,
                limit.clamp(1, 200),
                sort.unwrap_or_default(),
                filter.unwrap_or_default(),
            )
        })
        .await
}

/// Flat (ungrouped) folder view: one row per message, newest first.
#[tauri::command]
pub async fn list_messages(
    state: State<'_, AppState>,
    folder_id: i64,
    offset: i64,
    limit: i64,
    sort: Option<queries::ListSort>,
    filter: Option<queries::ListFilter>,
) -> Result<Vec<ThreadRow>> {
    state
        .db
        .read("list_messages", move |conn| {
            queries::list_messages(
                conn,
                folder_id,
                offset,
                limit.clamp(1, 200),
                sort.unwrap_or_default(),
                filter.unwrap_or_default(),
            )
        })
        .await
}

/// The one logical folder set spanning every account — the "All inboxes" view.
#[tauri::command]
pub async fn list_unified_folders(state: State<'_, AppState>) -> Result<Vec<Folder>> {
    state
        .db
        .read("list_unified_folders", |conn| {
            queries::list_unified_folders(conn)
        })
        .await
}

/// Threads in a virtual folder (all accounts), newest first. The folder is
/// addressed by role, or by label display name when it has no role.
#[tauri::command]
pub async fn list_unified_threads(
    state: State<'_, AppState>,
    role: Option<String>,
    label: Option<String>,
    offset: i64,
    limit: i64,
    sort: Option<queries::ListSort>,
    filter: Option<queries::ListFilter>,
) -> Result<Vec<ThreadRow>> {
    state
        .db
        .read("list_unified_threads", move |conn| {
            queries::list_unified_threads(
                conn,
                role.as_deref(),
                label.as_deref(),
                offset,
                limit.clamp(1, 200),
                sort.unwrap_or_default(),
                filter.unwrap_or_default(),
            )
        })
        .await
}

/// Flat (ungrouped) unified view: one row per message across all accounts.
#[tauri::command]
pub async fn list_unified_messages(
    state: State<'_, AppState>,
    role: Option<String>,
    label: Option<String>,
    offset: i64,
    limit: i64,
    sort: Option<queries::ListSort>,
    filter: Option<queries::ListFilter>,
) -> Result<Vec<ThreadRow>> {
    state
        .db
        .read("list_unified_messages", move |conn| {
            queries::list_unified_messages(
                conn,
                role.as_deref(),
                label.as_deref(),
                offset,
                limit.clamp(1, 200),
                sort.unwrap_or_default(),
                filter.unwrap_or_default(),
            )
        })
        .await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderRef {
    pub role: Option<String>,
    pub display_name: String,
}

/// Role + name of a real folder — lets the unified view map a concrete folder
/// (from a search hit, toast, or AI citation) onto its virtual counterpart.
#[tauri::command]
pub async fn folder_ref(state: State<'_, AppState>, folder_id: i64) -> Result<FolderRef> {
    // Opened from a list that spans every mailbox.
    if let Some(role) = queries::virtual_folder_role(folder_id) {
        return Ok(FolderRef {
            role: Some(role.to_string()),
            display_name: String::new(),
        });
    }
    state
        .db
        .read("folder_ref", move |conn| {
            use rusqlite::OptionalExtension;
            conn.query_row(
                "SELECT role, display_name FROM folders WHERE id = ?1",
                rusqlite::params![folder_id],
                |r| {
                    Ok(FolderRef {
                        role: r.get(0)?,
                        display_name: r.get(1)?,
                    })
                },
            )
            .optional()
        })
        .await?
        .ok_or_else(|| SkimError::other("mail", "folder not found"))
}

#[tauri::command]
pub async fn get_thread(
    state: State<'_, AppState>,
    thread_id: i64,
    message_id: Option<i64>,
    folder_id: Option<i64>,
) -> Result<ThreadDetail> {
    let wanted = bodies::Wanted {
        message: message_id,
        folder: folder_id,
    };
    state
        .db
        .read("get_thread", move |conn| {
            bodies::get_thread(conn, thread_id, wanted)
        })
        .await?
        .ok_or_else(|| SkimError::other("mail", "thread not found"))
}

/// Fetch (if needed), sanitize, and return a message body for display.
///
/// `translated`: `Some(false)` asks for the original even when a translation is
/// cached; otherwise a cached translation is what comes back.
#[tauri::command]
pub async fn get_message_body(
    state: State<'_, AppState>,
    message_id: i64,
    show_images: Option<bool>,
    translated: Option<bool>,
) -> Result<RenderedBody> {
    // Ensure the body is cached locally.
    let cached = state
        .db
        .call(move |conn| bodies::body_state(conn, message_id))
        .await?;
    match cached {
        None => return Err(SkimError::other("mail", "message not found")),
        Some(0) => {
            let account_id: String = state
                .db
                .call(move |conn| {
                    conn.query_row(
                        "SELECT account_id FROM messages WHERE id = ?1",
                        rusqlite::params![message_id],
                        |r| r.get(0),
                    )
                })
                .await?;
            let handle = {
                let engines = state.engines.lock().await;
                engines.get(&account_id).cloned()
            };
            let handle =
                handle.ok_or_else(|| SkimError::other("sync", "sync engine is not running"))?;
            handle.fetch_body(message_id).await?;
        }
        _ => {}
    }

    // Image policy: global setting, per-sender allowlist, or one-off flag.
    let (body, from_addr, policy_always, sender_allowed, locale, cached) = state
        .db
        .call(move |conn| {
            let body = bodies::get_body(conn, message_id)?;
            let from_addr: Option<String> = conn
                .query_row(
                    "SELECT from_addr FROM messages WHERE id = ?1",
                    rusqlite::params![message_id],
                    |r| r.get(0),
                )
                .unwrap_or(None);
            let policy = queries::get_setting(conn, "images_policy")?;
            let allowed = match &from_addr {
                Some(addr) => {
                    let mut stmt =
                        conn.prepare_cached("SELECT 1 FROM remote_image_senders WHERE addr = ?1")?;
                    stmt.exists(rusqlite::params![addr.to_lowercase()])?
                }
                None => false,
            };
            let locale = queries::get_setting(conn, "locale")?.unwrap_or_else(|| "en".into());
            let cached = bodies::get_translation(conn, message_id, &locale)?;
            Ok((
                body,
                from_addr,
                policy.as_deref() == Some("always"),
                allowed,
                locale,
                cached,
            ))
        })
        .await?;

    let (html, text) = body.unwrap_or((None, None));
    let allow_images = show_images.unwrap_or(false) || policy_always || sender_allowed;

    // A stored translation stands in for the original and goes through the very
    // same pipeline below, so images, `cid:` parts and link checks keep working.
    // It is also what the pane comes up showing: having translated a message
    // once, seeing it translated again is the expected thing.
    let showing = cached.is_some() && translated != Some(false);
    let (html, text) = match (&cached, showing) {
        (Some(t), true) => (t.html.clone(), t.text.clone()),
        _ => (html, text),
    };

    let rendered = match (&html, &text) {
        (Some(html), _) => sanitize::sanitize_email_html(html, message_id, allow_images),
        (None, Some(text)) => sanitize::SanitizedHtml {
            html: sanitize::text_to_html(text),
            blocked_images: 0,
        },
        (None, None) => sanitize::SanitizedHtml {
            html: String::new(),
            blocked_images: 0,
        },
    };

    let mut attachments = state
        .db
        .read("list_attachments", move |conn| {
            bodies::list_attachments(conn, message_id)
        })
        .await?;

    let invite = load_invite(&state, message_id).await;
    if invite.is_some() {
        // The card supersedes the raw calendar part — hide its chip.
        attachments.retain(|a| {
            let mime = a.mime_type.as_deref().unwrap_or("");
            let name = a.filename.as_deref().unwrap_or("");
            !(mime.starts_with("text/calendar")
                || mime == "application/ics"
                || name.to_ascii_lowercase().ends_with(".ics"))
        });
    }

    let security = {
        let html = rendered.html.clone();
        state
            .db
            .call(move |conn| suspicion::security_for_message(conn, message_id, &html))
            .await?
    };

    // An invite's body is replaced by the card, so there is nothing to offer.
    let is_invite_card = invite.as_ref().is_some_and(|i| i.method != "reply");
    let translate = match &cached {
        Some(t) if !is_invite_card => Some(TranslateState {
            showing,
            // Only while the translation is on screen: the heading must match the
            // body it sits above.
            subject: showing.then(|| t.subject.clone()).flatten(),
            cached: true,
            truncated: t.truncated,
        }),
        // Nothing stored yet: offer only for mail the user's own language can't
        // read. Detection is local and costs microseconds, so it runs per render
        // rather than being cached and invalidated.
        None if !is_invite_card
            && text
                .as_deref()
                .is_some_and(|text| lang::is_foreign(text, &locale)) =>
        {
            Some(TranslateState {
                showing: false,
                subject: None,
                cached: false,
                truncated: false,
            })
        }
        _ => None,
    };

    // Fork: read receipts. Best effort — a mail must open without them.
    let receipt = state
        .db
        .read("receipt_view", move |conn| {
            crate::db::receipts::view(conn, message_id)
        })
        .await
        .ok()
        .filter(|view| !view.is_empty());
    let has_headers = state
        .db
        .read("has_headers", move |conn| bodies::headers(conn, message_id))
        .await
        .is_ok_and(|headers| headers.is_some());

    Ok(RenderedBody {
        message_id,
        html: rendered.html,
        blocked_images: rendered.blocked_images,
        from_addr,
        attachments,
        invite,
        security,
        translate,
        receipt,
        has_headers,
    })
}

/// The user's answer to a sender who asked for a read receipt (fork
/// addition). `send: false` just stops the question being asked again.
/// `send: true` queues the receipt like any other outgoing change, so it
/// works offline; nothing is ever sent without this call.
#[tauri::command]
pub async fn answer_receipt(state: State<'_, AppState>, message_id: i64, send: bool) -> Result<()> {
    let account_id = state
        .db
        .call(move |conn| {
            let Some(job) = crate::db::receipts::answer(conn, message_id, send)? else {
                return Ok(None);
            };
            let locale = queries::get_setting(conn, "locale")?.unwrap_or_else(|| "en".into());
            bodies::enqueue_op(
                conn,
                &job.account_id,
                "receipt",
                &json!({
                    "to": job.to,
                    "subject": job.subject,
                    "originalMessageId": job.original_message_id,
                    "locale": locale,
                }),
            )?;
            Ok(Some(job.account_id))
        })
        .await?;
    if let Some(account_id) = account_id {
        let engines = state.engines.lock().await;
        if let Some(handle) = engines.get(&account_id) {
            handle.run_ops();
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn allow_remote_images(state: State<'_, AppState>, sender_addr: String) -> Result<()> {
    state
        .db
        .call(move |conn| {
            conn.execute(
                "INSERT OR REPLACE INTO remote_image_senders (addr, allowed_at)
                 VALUES (?1, unixepoch())",
                rusqlite::params![sender_addr.to_lowercase()],
            )
            .map(|_| ())
        })
        .await
}

/// Mark messages read/unread outside the IPC path (toast quick action).
pub async fn apply_read(
    app: &AppHandle,
    state: &AppState,
    message_ids: Vec<i64>,
    read: bool,
) -> Result<()> {
    queue_op(
        app,
        state,
        message_ids,
        "set_flag",
        json!({ "flag": "seen", "on": read }),
        move |conn, ids| bodies::set_flag_local(conn, ids, "seen", read),
    )
    .await
}

/// The thread a cold-start `skim://open` toast click queued, if any.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingOpen {
    pub folder_id: i64,
    pub thread_id: i64,
    pub message_id: i64,
}

/// One-shot handoff: on cold start a toast click stashes its target in
/// `AppState` (the frontend listener isn't attached yet); the frontend calls
/// this once after boot to pick it up.
#[tauri::command]
pub fn take_pending_open(state: State<'_, AppState>) -> Option<PendingOpen> {
    state
        .pending_open
        .lock()
        .unwrap()
        .take()
        .map(|(folder_id, thread_id, message_id)| PendingOpen {
            folder_id,
            thread_id,
            message_id,
        })
}

/// Open a message in the main window from somewhere else — a citation clicked
/// in a popped-out AI chat. Reuses the toast-click path: the main window is
/// already listening for `mail:open-thread`.
#[tauri::command]
pub fn open_thread_in_main(
    app: AppHandle,
    folder_id: i64,
    thread_id: Option<i64>,
    message_id: i64,
) -> Result<()> {
    let _ = app.emit(
        "mail:open-thread",
        json!({ "folderId": folder_id, "threadId": thread_id, "messageId": message_id }),
    );
    crate::show_main_window(&app);
    Ok(())
}

/// Those of `ids` that are not in this folder.
pub(crate) fn not_in_folder(
    conn: &rusqlite::Connection,
    ids: Vec<i64>,
    folder_id: i64,
) -> rusqlite::Result<Vec<i64>> {
    let mut there =
        conn.prepare_cached("SELECT 1 FROM messages WHERE id = ?1 AND folder_id = ?2")?;
    let mut others = Vec::new();
    for id in ids {
        if !there.exists([id, folder_id])? {
            others.push(id);
        }
    }
    Ok(others)
}

/// Deleting what is in the trash is for good. That is only meant when all of
/// it is there: in a conversation that is being thrown away, what went before
/// stays where it is. Nor is it meant outside of the trash (`in_trash`): there
/// it is a second press, in a window that still shows what has gone.
pub(crate) fn spare_the_trash(
    conn: &rusqlite::Connection,
    ids: Vec<i64>,
    in_trash: bool,
) -> rusqlite::Result<Vec<i64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT 1 FROM messages m JOIN folders f ON f.id = m.folder_id
         WHERE m.id = ?1 AND f.role = 'trash'",
    )?;
    let mut others = Vec::new();
    for id in &ids {
        if !stmt.exists([id])? {
            others.push(*id);
        }
    }
    Ok(if others.is_empty() && in_trash {
        ids
    } else {
        others
    })
}

/// Optimistic mutation + queued server op, shared by all flag/move actions.
/// The database half of [`queue_op`]: apply the change locally and queue it for
/// the server. Returns the accounts whose op queue now has work. Also used by
/// the Claude connector (`mcp`), which runs in its own process and then asks
/// the running app to drain the queue.
pub(crate) async fn queue_op_in_db(
    db: &crate::db::Db,
    data_dir: &std::path::Path,
    message_ids: Vec<i64>,
    kind: &'static str,
    extra: serde_json::Value,
    local: impl FnOnce(&mut rusqlite::Connection, &[i64]) -> rusqlite::Result<()> + Send + 'static,
) -> Result<Vec<String>> {
    let ops = queue_held_in_db(db, data_dir, message_ids, kind, extra, 0, local).await?;
    Ok(ops.into_iter().map(|(account, _)| account).collect())
}

/// The same for ops the engine is to leave alone for `hold` seconds. Returns
/// each with its account.
async fn queue_held_in_db(
    db: &crate::db::Db,
    data_dir: &std::path::Path,
    message_ids: Vec<i64>,
    kind: &'static str,
    extra: serde_json::Value,
    hold: i64,
    local: impl FnOnce(&mut rusqlite::Connection, &[i64]) -> rusqlite::Result<()> + Send + 'static,
) -> Result<Vec<(String, i64)>> {
    let message_ids = match kind {
        "delete" => {
            let in_trash = extra["inTrash"].as_bool().unwrap_or(true);
            db.call(move |conn| {
                let ids = spare_the_trash(conn, message_ids, in_trash)?;
                // While they still stand in Drafts, whosever they are.
                crate::db::drafts::do_not_send(conn, &ids)?;
                Ok(ids)
            })
            .await?
        }
        _ => message_ids,
    };
    // Local-only accounts (POP3) have no server to move mail on: their messages
    // are relocated right here, and only what is left goes down the IMAP path.
    let message_ids =
        crate::mail::local_store::intercept(db, data_dir, message_ids, kind, &extra).await?;
    let ids = message_ids.clone();
    let queued: Vec<(String, i64)> = db
        .call(move |conn| {
            // Resolve coordinates BEFORE the optimistic mutation removes rows.
            let groups = bodies::resolve_uids(conn, &ids)?;
            let mut queued = Vec::new();
            for g in &groups {
                let mut payload = json!({
                    "imapName": g.imap_name,
                    "folderId": g.folder_id,
                    "uids": g.uids,
                    "uidvalidity": g.uidvalidity,
                });
                if let Some(obj) = payload.as_object_mut() {
                    if let Some(extra_obj) = extra.as_object() {
                        for (k, v) in extra_obj {
                            obj.insert(k.clone(), v.clone());
                        }
                    }
                }
                let op = bodies::enqueue_held_op(conn, &g.account_id, kind, &payload, hold)?;
                queued.push((g.account_id.clone(), op));
            }
            local(conn, &ids)?;
            Ok(queued)
        })
        .await?;
    Ok(queued)
}

async fn queue_op(
    app: &AppHandle,
    state: &AppState,
    message_ids: Vec<i64>,
    kind: &'static str,
    extra: serde_json::Value,
    local: impl FnOnce(&mut rusqlite::Connection, &[i64]) -> rusqlite::Result<()> + Send + 'static,
) -> Result<()> {
    let account_ids =
        queue_op_in_db(&state.db, &state.data_dir, message_ids, kind, extra, local).await?;

    let engines = state.engines.lock().await;
    for account_id in account_ids {
        if let Some(handle) = engines.get(&account_id) {
            handle.run_ops();
        }
    }
    let _ = app.emit("mail:updated", json!({}));
    // Reflect the optimistic read/archive/delete on the taskbar & tray badge
    // right away, without waiting for the next sync.
    crate::badge::refresh(app).await;
    Ok(())
}

/// How long archiving, deleting and moving can be taken back.
const UNDO_FILING_SECS: i64 = 10;

/// Mail that was just filed, and how to put it back where it was.
pub struct Filing {
    id: u64,
    at: std::time::Instant,
    /// Queued for the server, with the account each is of.
    ops: Vec<(String, i64)>,
    /// Filed on this computer, and the folder it was in.
    moved: Vec<(i64, i64)>,
    /// A letter that waited to go out was deleted among them. Had back, it is
    /// a draft: it is for the user to send it.
    unsent: bool,
}

/// The mail of local accounts among `ids`, and the folder each is in. What is
/// in the trash already is deleted for good, and is not among them.
fn whereabouts(conn: &rusqlite::Connection, ids: &[i64]) -> rusqlite::Result<Vec<(i64, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT m.folder_id FROM messages m JOIN accounts a ON a.id = m.account_id
         WHERE m.id = ?1 AND a.provider IN (?2, ?3)",
    )?;
    let mut found = Vec::new();
    for id in ids {
        use crate::mail::local_store::{ARCHIVE, POP3};
        let mut rows = stmt.query(rusqlite::params![id, POP3, ARCHIVE])?;
        if let Some(row) = rows.next()? {
            found.push((*id, row.get(0)?));
        }
    }
    Ok(found)
}

/// Archive, delete, mark as spam or move — and for a moment after, have it
/// back: on this computer it is put where it was, and the server is not told
/// before.
async fn file_messages(
    app: &AppHandle,
    state: &AppState,
    message_ids: Vec<i64>,
    kind: &'static str,
    extra: serde_json::Value,
) -> Result<()> {
    let ids = message_ids.clone();
    let (before, unsent) = state
        .db
        .call(move |conn| {
            let mut unsent = false;
            if kind == "delete" {
                for id in &ids {
                    unsent |= crate::db::drafts::is_going_out(conn, *id)?;
                }
            }
            Ok((whereabouts(conn, &ids)?, unsent))
        })
        .await?;
    let ops = queue_held_in_db(
        &state.db,
        &state.data_dir,
        message_ids.clone(),
        kind,
        extra,
        UNDO_FILING_SECS,
        bodies::remove_messages_local,
    )
    .await?;
    let moved: Vec<(i64, i64)> = state
        .db
        .call(move |conn| {
            let ids: Vec<i64> = before.iter().map(|(id, _)| *id).collect();
            let now: std::collections::HashMap<i64, i64> =
                whereabouts(conn, &ids)?.into_iter().collect();
            let moved = before
                .into_iter()
                .filter(|(id, was)| now.get(id).is_some_and(|folder| folder != was));
            Ok(moved.collect())
        })
        .await?;
    let _ = app.emit("mail:updated", json!({}));
    crate::badge::refresh(app).await;

    if !ops.is_empty() || !moved.is_empty() {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut last) = state.last_filing.lock() {
            *last = Some(Filing {
                id,
                at: std::time::Instant::now(),
                ops: ops.clone(),
                moved,
                unsent,
            });
        }
        let _ = app.emit(
            "mail:filed",
            json!({
                "id": id,
                "kind": kind,
                "count": message_ids.len(),
                "seconds": UNDO_FILING_SECS,
            }),
        );
    }
    // Wake the engines once it is over. Should the app quit first, the ops are
    // still queued, and run with the next start.
    if !ops.is_empty() {
        let waker = app.clone();
        tauri::async_runtime::spawn(async move {
            let hold = std::time::Duration::from_secs(UNDO_FILING_SECS as u64);
            tokio::time::sleep(hold + std::time::Duration::from_millis(1200)).await;
            let state = tauri::Manager::state::<AppState>(&waker);
            let engines = state.engines.lock().await;
            for (account_id, _) in &ops {
                if let Some(handle) = engines.get(account_id) {
                    handle.run_ops();
                }
            }
        });
    }
    Ok(())
}

/// Put the mail that was filed last back where it was. `id` is the one the
/// window offers: another may have been filed since. Returns whether a letter
/// is among it that is to be sent again.
#[tauri::command]
pub async fn undo_filing(app: AppHandle, state: State<'_, AppState>, id: u64) -> Result<bool> {
    let too_late = || SkimError::other("too_late", "the mail has been filed for good");
    let filing = {
        let mut last = state
            .last_filing
            .lock()
            .map_err(|_| SkimError::other("internal", "poisoned"))?;
        match &*last {
            Some(f) if f.id == id => last.take(),
            _ => None,
        }
    }
    .ok_or_else(too_late)?;
    // On this computer it could be had back for ever; but what is offered for
    // ten seconds is not to work an hour later for one mailbox only.
    if filing.at.elapsed().as_secs() > UNDO_FILING_SECS as u64 + 5 {
        return Err(too_late());
    }
    let (ops, moved) = (filing.ops.clone(), filing.moved);
    let back = state
        .db
        .call(move |conn| {
            let mut back = crate::mail::local_store::put_back(conn, &moved)?;
            for (_, op) in ops {
                back |= bodies::undo_filing(conn, op)?;
            }
            Ok(back)
        })
        .await?;
    if !back {
        return Err(too_late());
    }
    let engines = state.engines.lock().await;
    for (account_id, _) in &filing.ops {
        if let Some(handle) = engines.get(account_id) {
            handle.run_ops();
        }
    }
    drop(engines);
    let _ = app.emit("mail:updated", json!({}));
    crate::badge::refresh(&app).await;
    Ok(filing.unsent)
}

#[tauri::command]
pub async fn mark_read(
    app: AppHandle,
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    read: bool,
) -> Result<()> {
    queue_op(
        &app,
        state.inner(),
        message_ids,
        "set_flag",
        json!({ "flag": "seen", "on": read }),
        move |conn, ids| bodies::set_flag_local(conn, ids, "seen", read),
    )
    .await
}

/// The unread messages in one folder, or in every folder with `role` (the
/// unified view's folder). Neither given: nothing.
fn unread_ids(
    conn: &rusqlite::Connection,
    folder_id: Option<i64>,
    role: Option<&str>,
) -> rusqlite::Result<Vec<i64>> {
    let (sql, arg) = match (folder_id, role) {
        (Some(id), _) => (
            "SELECT id FROM messages WHERE folder_id = ?1 AND is_read = 0",
            rusqlite::types::Value::Integer(id),
        ),
        (None, Some(role)) => (
            "SELECT m.id FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.role = ?1 AND m.is_read = 0",
            rusqlite::types::Value::Text(role.to_string()),
        ),
        (None, None) => return Ok(Vec::new()),
    };
    let mut stmt = conn.prepare(sql)?;
    let ids = stmt
        .query_map([arg], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok(ids)
}

/// Mark every unread message in a folder as read — Thunderbird's "mark folder
/// read" (fork addition). `role` instead of `folder_id` is the unified view's
/// folder: that role in every mailbox. Goes through the same queued flag op as
/// marking one message, so it is instant here and the servers catch up.
#[tauri::command]
pub async fn mark_folder_read(
    app: AppHandle,
    state: State<'_, AppState>,
    folder_id: Option<i64>,
    role: Option<String>,
) -> Result<usize> {
    let ids = state
        .db
        .call(move |conn| unread_ids(conn, folder_id, role.as_deref()))
        .await?;
    let n = ids.len();
    if n > 0 {
        queue_op(
            &app,
            state.inner(),
            ids,
            "set_flag",
            json!({ "flag": "seen", "on": true }),
            |conn, ids| bodies::set_flag_local(conn, ids, "seen", true),
        )
        .await?;
    }
    Ok(n)
}

#[tauri::command]
pub async fn set_starred(
    app: AppHandle,
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    starred: bool,
) -> Result<()> {
    queue_op(
        &app,
        state.inner(),
        message_ids,
        "set_flag",
        json!({ "flag": "flagged", "on": starred }),
        move |conn, ids| bodies::set_flag_local(conn, ids, "flagged", starred),
    )
    .await
}

#[tauri::command]
pub async fn archive_messages(
    app: AppHandle,
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> Result<()> {
    file_messages(&app, state.inner(), message_ids, "archive", json!({})).await
}

#[tauri::command]
pub async fn delete_messages(
    app: AppHandle,
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    in_trash: bool,
) -> Result<()> {
    let extra = json!({ "inTrash": in_trash });
    file_messages(&app, state.inner(), message_ids, "delete", extra).await?;
    // A letter that was not sent may have been among them.
    let _ = app.emit("drafts:updated", json!({}));
    Ok(())
}

#[tauri::command]
pub async fn report_spam(
    app: AppHandle,
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> Result<()> {
    file_messages(&app, state.inner(), message_ids, "junk", json!({})).await
}

/// The accounts these messages belong to — one entry unless a selection somehow
/// spans mailboxes, and the folders they currently sit in.
pub(crate) fn message_origin(
    conn: &mut rusqlite::Connection,
    ids: &[i64],
) -> rusqlite::Result<(Vec<String>, Vec<i64>)> {
    let groups = bodies::resolve_uids(conn, ids)?;
    let sources: Vec<i64> = groups.iter().map(|g| g.folder_id).collect();
    let mut accounts: Vec<String> = groups.into_iter().map(|g| g.account_id).collect();
    accounts.sort();
    accounts.dedup();
    Ok((accounts, sources))
}

/// Turn a name the user typed into the pair the database stores: the wire name
/// (server's hierarchy separator, modified UTF-7) and the display name. Keeping
/// the two in step is what stops a folder we created or renamed from turning
/// into a second sidebar row on the next `discover_folders` sweep.
pub(crate) fn wire_folder_name(
    conn: &rusqlite::Connection,
    account_id: &str,
    typed: &str,
) -> rusqlite::Result<(String, String)> {
    let delimiter: Option<String> = conn.query_row(
        "SELECT folder_delimiter FROM accounts WHERE id = ?1",
        rusqlite::params![account_id],
        |r| r.get(0),
    )?;
    // The user types "/" for nesting; the server may want ".".
    let delimiter = delimiter
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/".into());
    let display_name = typed.replace('/', &delimiter);
    let imap_name = crate::mail::sync::encode_imap_utf7(&display_name);
    Ok((imap_name, display_name))
}

/// A folder the user is allowed to rename or delete: one of their own, i.e.
/// without a special-use role. Inbox, Sent, Trash and friends belong to the
/// provider and are refused here, not just hidden in the UI.
fn own_folder(
    conn: &rusqlite::Connection,
    folder_id: i64,
) -> rusqlite::Result<Option<(String, String, String)>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT account_id, imap_name, display_name FROM folders
         WHERE id = ?1 AND role IS NULL",
        rusqlite::params![folder_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .optional()
}

/// Queue a folder-level op (no messages involved) and kick the sync engine.
async fn queue_folder_op(
    state: &AppState,
    account_id: &str,
    kind: &'static str,
    payload: serde_json::Value,
) -> Result<()> {
    let account = account_id.to_string();
    state
        .db
        .call(move |conn| bodies::enqueue_op(conn, &account, kind, &payload))
        .await?;
    let engines = state.engines.lock().await;
    if let Some(handle) = engines.get(account_id) {
        handle.run_ops();
    }
    Ok(())
}

/// How much mail a folder holds. The rename/delete dialog asks before offering
/// to delete: deleting a mailbox destroys its contents on every server that
/// isn't Gmail, so we only ever offer it for an empty one.
#[tauri::command]
pub async fn folder_message_count(state: State<'_, AppState>, folder_id: i64) -> Result<i64> {
    state
        .db
        .read("folder_message_count", move |conn| {
            conn.query_row(
                "SELECT count(*) FROM messages WHERE folder_id = ?1",
                rusqlite::params![folder_id],
                |r| r.get(0),
            )
        })
        .await
}

/// Give a folder another name (on the server, and as it is shown), and the new
/// path to those under it: a server does the same of its own accord.
pub(crate) fn rename_with_what_is_in_it(
    conn: &mut rusqlite::Connection,
    folder_id: i64,
    from: (&str, &str),
    to: (&str, &str),
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    // Clearing the STATUS snapshot makes the next sweep actually open the
    // folder once, so a UIDVALIDITY the server changed during RENAME is
    // noticed instead of skipped.
    tx.execute(
        "UPDATE folders
            SET imap_name = ?2, display_name = ?3, status_uidvalidity = NULL
          WHERE id = ?1",
        rusqlite::params![folder_id, to.0, to.1],
    )?;
    let (account, delimiter): (String, String) = tx.query_row(
        "SELECT a.id, coalesce(nullif(a.folder_delimiter, ''), '/')
         FROM folders f JOIN accounts a ON a.id = f.account_id WHERE f.id = ?1",
        [folder_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    tx.execute(
        "UPDATE folders
            SET imap_name = ?3 || substr(imap_name, length(?2) + 1),
                display_name = CASE
                  WHEN substr(display_name, 1, length(?4 || ?6)) = ?4 || ?6
                  THEN ?5 || substr(display_name, length(?4) + 1) ELSE display_name END,
                status_uidvalidity = NULL
          WHERE account_id = ?1 AND substr(imap_name, 1, length(?2 || ?6)) = ?2 || ?6",
        rusqlite::params![account, from.0, to.0, from.1, to.1, delimiter],
    )?;
    tx.commit()
}

/// Rename one of the user's own folders. Applied locally at once and queued for
/// the server, like every other mutation.
#[tauri::command]
pub async fn rename_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    folder_id: i64,
    new_name: String,
) -> Result<()> {
    let typed = new_name.trim().to_string();
    if typed.is_empty() {
        return Err(SkimError::other("folder", "folder name is empty"));
    }
    let payload = state
        .db
        .call(move |conn| {
            let Some((account_id, from_imap, from_display)) = own_folder(conn, folder_id)? else {
                return Ok(None);
            };
            let (to_imap, to_display) = wire_folder_name(conn, &account_id, &typed)?;
            if to_imap == from_imap {
                return Ok(None); // nothing to do
            }
            rename_with_what_is_in_it(
                conn,
                folder_id,
                (&from_imap, &from_display),
                (&to_imap, &to_display),
            )?;
            Ok(Some((
                account_id,
                json!({
                    "folderId": folder_id,
                    // The old pair doubles as the rollback value if the op
                    // never lands.
                    "imapName": from_imap,
                    "displayName": from_display,
                    "destImapName": to_imap,
                }),
            )))
        })
        .await?;
    let Some((account_id, payload)) = payload else {
        return Ok(());
    };
    let _ = app.emit("folders:updated", json!({}));
    queue_folder_op(state.inner(), &account_id, "rename_folder", payload).await
}

/// Every level of a new folder's path, outermost first, as the user would type
/// them ("/" between levels): the parent's own path (split on the account's
/// separator) plus what was typed. Blank levels — "a//b", a stray "/" — drop out.
fn folder_levels(parent: Option<&str>, delimiter: &str, typed: &str) -> Vec<String> {
    let mut segments: Vec<&str> = parent
        .map(|p| {
            p.split(delimiter)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    segments.extend(typed.split('/').map(str::trim).filter(|s| !s.is_empty()));
    (1..=segments.len())
        .map(|n| segments[..n].join("/"))
        .collect()
}

/// Add an empty folder from the sidebar, under `parent_id` when given. Levels of
/// the path that don't exist yet are added too, so "Clients/2026" nests at once
/// instead of waiting for a server to report a parent — which a mailbox kept on
/// this computer (POP3, an imported archive) never would. The rows appear at
/// once; on an IMAP account each server CREATE is queued like every other
/// change, so it works offline. Returns the innermost folder's id.
#[tauri::command]
pub async fn create_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: String,
    name: String,
    parent_id: Option<i64>,
) -> Result<i64> {
    let account = account_id.clone();
    let created = state
        .db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            let (provider, delimiter): (String, Option<String>) = conn.query_row(
                "SELECT provider, folder_delimiter FROM accounts WHERE id = ?1",
                rusqlite::params![account],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let delimiter = delimiter
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| "/".into());
            // Matching on the account too keeps a folder from another
            // mailbox from becoming the parent.
            let parent: Option<String> = match parent_id {
                Some(id) => Some(
                    conn.query_row(
                        "SELECT display_name FROM folders WHERE id = ?1 AND account_id = ?2",
                        rusqlite::params![id, account],
                        |r| r.get(0),
                    )
                    .optional()?
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?,
                ),
                None => None,
            };
            let mut levels = Vec::new();
            for path in folder_levels(parent.as_deref(), &delimiter, &name) {
                let (imap_name, display_name) = wire_folder_name(conn, &account, &path)?;
                let existing: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM folders WHERE account_id = ?1 AND imap_name = ?2",
                        rusqlite::params![account, imap_name],
                        |r| r.get(0),
                    )
                    .optional()?;
                let (id, new) = match existing {
                    Some(id) => (id, false),
                    None => {
                        conn.execute(
                            "INSERT INTO folders
                               (account_id, imap_name, role, display_name, sort_order)
                             VALUES (?1, ?2, NULL, ?3, 100)",
                            rusqlite::params![account, imap_name, display_name],
                        )?;
                        (conn.last_insert_rowid(), true)
                    }
                };
                levels.push((id, imap_name, new));
            }
            Ok((provider, levels))
        })
        .await;
    let (provider, levels) = match created {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "create folder failed");
            return Err(SkimError::other("folder", "could not create the folder"));
        }
    };
    let Some(&(leaf, _, _)) = levels.last() else {
        return Err(SkimError::other("mail", "folder name is empty"));
    };
    let _ = app.emit("folders:updated", json!({}));
    if !crate::mail::local_store::is_local_provider(&provider) {
        // Outermost first: the queue runs in order, and some servers refuse
        // a child whose parent isn't there yet.
        for (folder_id, imap_name, _) in levels.into_iter().filter(|l| l.2) {
            queue_folder_op(
                state.inner(),
                &account_id,
                "create_folder",
                json!({ "folderId": folder_id, "imapName": imap_name }),
            )
            .await?;
        }
    }
    Ok(leaf)
}

/// What `export_mbox` wrote, for the confirmation line in Settings.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MboxExport {
    pub path: String,
    pub folders: usize,
    pub messages: usize,
    pub missing: usize,
}

/// Write a downloaded (POP3) or archive account's mail out as one mbox file per
/// folder, into a new directory under the one the user picks. Fork addition —
/// the way mail leaves Skim for another client. IMAP accounts are left out: their
/// mail already lives on the server, and Skim only caches part of it. `None`
/// when the user cancels the picker.
#[tauri::command]
pub async fn export_mbox(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: String,
) -> Result<Option<MboxExport>> {
    use tauri_plugin_dialog::DialogExt;
    let account = account_id.clone();
    let provider: String = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT provider FROM accounts WHERE id = ?1",
                rusqlite::params![account],
                |r| r.get(0),
            )
        })
        .await
        .map_err(|_| SkimError::other("export", "account not found"))?;
    if !crate::mail::local_store::is_local_provider(&provider) {
        return Err(SkimError::other(
            "export",
            "only downloaded and archive accounts can be exported",
        ));
    }
    // From here on: an update must not restart the app under the folder picker.
    let _exporting = crate::mail::export::Exporting::start();
    let dialog = app.dialog().file();
    let picked = tokio::task::spawn_blocking(move || dialog.blocking_pick_folder())
        .await
        .map_err(|e| SkimError::other("internal", e.to_string()))?;
    let Some(dest) = picked else {
        return Ok(None);
    };
    let dest = dest
        .into_path()
        .map_err(|e| SkimError::other("io", e.to_string()))?;
    let (root, summary) =
        crate::mail::export::export_account(&state.db, &account_id, &dest).await?;
    Ok(Some(MboxExport {
        path: root.to_string_lossy().into_owned(),
        folders: summary.folders,
        messages: summary.messages,
        missing: summary.missing,
    }))
}

/// Delete one of the user's own folders — only while it is empty. IMAP DELETE
/// takes the mail inside with it on everything but Gmail, and Skim has no undo,
/// so this stays a way to undo a mistyped folder rather than a way to destroy
/// mail in bulk.
#[tauri::command]
pub async fn delete_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    folder_id: i64,
) -> Result<()> {
    let queued = state
        .db
        .call(move |conn| {
            let Some((account_id, imap_name, _)) = own_folder(conn, folder_id)? else {
                return Ok(None);
            };
            let count: i64 = conn.query_row(
                "SELECT count(*) FROM messages WHERE folder_id = ?1",
                rusqlite::params![folder_id],
                |r| r.get(0),
            )?;
            if count > 0 {
                return Ok(Some((account_id, imap_name, count)));
            }
            // Local row goes now; if the server op fails for good,
            // discover_folders puts it back on the next sweep.
            conn.execute(
                "DELETE FROM folders WHERE id = ?1",
                rusqlite::params![folder_id],
            )?;
            Ok(Some((account_id, imap_name, 0)))
        })
        .await?;
    let Some((account_id, imap_name, count)) = queued else {
        return Ok(());
    };
    if count > 0 {
        return Err(SkimError::other("folder", "folder is not empty"));
    }
    let _ = app.emit("folders:updated", json!({}));
    queue_folder_op(
        state.inner(),
        &account_id,
        "delete_folder",
        json!({ "folderId": folder_id, "imapName": imap_name }),
    )
    .await
}

/// Folders these messages can be filed into. Resolved here rather than in the
/// UI because neither view can work it out on its own: unified-inbox folders
/// carry synthetic negative ids, and a thread row never says which folder its
/// messages live in.
///
/// Excluded: the folders the messages are already in, the "all mail" role (it is
/// deliberately never synced), Starred (a server-side view, not a destination)
/// and Drafts. Inbox stays — moving back into it is how you un-archive.
#[tauri::command]
pub async fn move_targets(
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
) -> Result<Vec<Folder>> {
    state
        .db
        .call(move |conn| {
            let groups = bodies::resolve_uids(conn, &message_ids)?;
            let mut accounts: Vec<&str> = groups.iter().map(|g| g.account_id.as_str()).collect();
            accounts.sort_unstable();
            accounts.dedup();
            // A cross-account move is a re-upload, not a MOVE — out of scope, so
            // offer nothing rather than something that cannot work.
            let [account_id] = accounts[..] else {
                return Ok(Vec::new());
            };
            // Where all of them are already. (Of a conversation that was filed
            // before, only the answer may be elsewhere.)
            let sources: Vec<i64> = match groups.as_slice() {
                [only] => vec![only.folder_id],
                _ => Vec::new(),
            };
            let folders = queries::list_folders(conn, account_id)?
                .into_iter()
                .filter(|f| !sources.contains(&f.id))
                .filter(|f| {
                    !matches!(
                        f.role.as_deref(),
                        Some("all") | Some("starred") | Some("drafts")
                    )
                })
                .collect();
            Ok(folders)
        })
        .await
}

/// Where a move goes, inside `account_id`: an existing folder, or a new one
/// named `new_folder_name`, inserted locally now and created on the server
/// with the queued move. Returns the folder's id, its wire name, and whether
/// it is new. Shared with the Claude connector (`mcp`).
pub(crate) async fn move_destination(
    db: &crate::db::Db,
    account_id: &str,
    dest_folder_id: Option<i64>,
    new_folder_name: Option<String>,
) -> Result<(i64, String, bool)> {
    Ok(match new_folder_name {
        Some(typed) => {
            let typed = typed.trim().to_string();
            if typed.is_empty() {
                return Err(SkimError::other("mail", "folder name is empty"));
            }
            let account = account_id.to_string();
            let (id, imap_name) = db
                .call(move |conn| {
                    // Store the wire name so discover_folders' ON CONFLICT
                    // reconciles onto this very row instead of adding a second
                    // one for the same mailbox.
                    let (imap_name, display_name) = wire_folder_name(conn, &account, &typed)?;
                    conn.execute(
                        "INSERT OR IGNORE INTO folders
                           (account_id, imap_name, role, display_name, sort_order)
                         VALUES (?1, ?2, NULL, ?3, 100)",
                        rusqlite::params![account, imap_name, display_name],
                    )?;
                    let id: i64 = conn.query_row(
                        "SELECT id FROM folders WHERE account_id = ?1 AND imap_name = ?2",
                        rusqlite::params![account, imap_name],
                        |r| r.get(0),
                    )?;
                    Ok((id, imap_name))
                })
                .await?;
            (id, imap_name, true)
        }
        None => {
            let Some(id) = dest_folder_id else {
                return Err(SkimError::other("mail", "no destination folder"));
            };
            let account = account_id.to_string();
            let imap_name: String = db
                .call(move |conn| {
                    use rusqlite::OptionalExtension;
                    // Matching on the account too is the cross-account guard.
                    conn.query_row(
                        "SELECT imap_name FROM folders WHERE id = ?1 AND account_id = ?2",
                        rusqlite::params![id, account],
                        |r| r.get(0),
                    )
                    .optional()
                })
                .await?
                .ok_or_else(|| SkimError::other("mail", "destination folder not found"))?;
            (id, imap_name, false)
        }
    })
}

/// File messages into another folder of the same account. With
/// `new_folder_name` the folder is created as part of the move: the row is
/// inserted locally right away so the sidebar shows it, and the server-side
/// CREATE rides inside the queued op so it works offline like everything else.
#[tauri::command]
pub async fn move_messages(
    app: AppHandle,
    state: State<'_, AppState>,
    message_ids: Vec<i64>,
    dest_folder_id: Option<i64>,
    new_folder_name: Option<String>,
) -> Result<()> {
    // Resolve the account before writing anything: creating the folder needs it,
    // and it rules out a cross-account move up front.
    let ids = message_ids.clone();
    let (accounts, _) = state
        .db
        .call(move |conn| message_origin(conn, &ids))
        .await?;
    let account_id = match accounts.as_slice() {
        [only] => only.clone(),
        [] => return Err(SkimError::other("mail", "no messages to move")),
        _ => {
            return Err(SkimError::other(
                "mail",
                "cannot move mail between accounts",
            ))
        }
    };

    let (dest_folder_id, dest_imap_name, create_dest) =
        move_destination(&state.db, &account_id, dest_folder_id, new_folder_name).await?;
    if create_dest {
        let _ = app.emit("folders:updated", json!({}));
    }

    // Filing mail where it already is does nothing — and must not go through
    // queue_op, whose optimistic step deletes the local rows for a move that
    // will then no-op on the server, hiding the mail until a full resync.
    // Reachable by typing the current folder's own name into the create row.
    let message_ids = state
        .db
        .call(move |conn| not_in_folder(conn, message_ids, dest_folder_id))
        .await?;
    if message_ids.is_empty() {
        return Ok(());
    }

    let extra = json!({
        "destFolderId": dest_folder_id,
        "destImapName": dest_imap_name,
        "createDest": create_dest,
    });
    file_messages(&app, state.inner(), message_ids, "move", extra).await
}

/// Unsubscribe from a mailing list using the message's `List-Unsubscribe`
/// header. Acts for the user: a one-click POST (RFC 8058) or an unsubscribe
/// email goes through the offline op queue; a plain https link is opened in the
/// browser (the only path that needs a manual step). Returns `"submitted"` when
/// an op was queued, or `"opened"` when the browser was launched.
#[tauri::command]
pub async fn unsubscribe(
    app: AppHandle,
    state: State<'_, AppState>,
    message_id: i64,
) -> Result<String> {
    use rusqlite::OptionalExtension;

    let row: Option<(Option<String>, bool, String)> = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT list_unsubscribe, list_unsubscribe_one_click, account_id
                 FROM messages WHERE id = ?1",
                rusqlite::params![message_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
        })
        .await?;

    let (raw, one_click, account_id) = match row {
        Some((Some(raw), one_click, account_id)) => (raw, one_click, account_id),
        _ => {
            return Err(SkimError::other(
                "unsubscribe",
                "this message has no unsubscribe option",
            ))
        }
    };

    use crate::mail::parse::{parse_unsub_targets, UnsubTarget};
    let targets = parse_unsub_targets(&raw);
    // The header is attacker-controlled; only https endpoints may receive the
    // silent one-click POST (RFC 8058 requires https). Plain http links are
    // never POSTed — at most opened visibly in the browser below.
    let https = targets.iter().find_map(|t| match t {
        UnsubTarget::Http(url) if url.starts_with("https://") => Some(url.clone()),
        _ => None,
    });
    let http = targets.iter().find_map(|t| match t {
        UnsubTarget::Http(url) => Some(url.clone()),
        _ => None,
    });
    let mail = targets.iter().find_map(|t| match t {
        UnsubTarget::Mail { to, subject } => Some((to.clone(), subject.clone())),
        _ => None,
    });

    // Priority: one-click POST → unsubscribe email → open link in the browser.
    if one_click {
        if let Some(url) = &https {
            let payload = json!({ "method": "post", "url": url });
            enqueue_unsub_op(&state, &account_id, payload).await?;
            let _ = app.emit("mail:updated", json!({}));
            return Ok("submitted".to_string());
        }
    }
    if let Some((to, subject)) = mail {
        let payload = json!({ "method": "mail", "to": to, "subject": subject });
        enqueue_unsub_op(&state, &account_id, payload).await?;
        let _ = app.emit("mail:updated", json!({}));
        return Ok("submitted".to_string());
    }
    if let Some(url) = http {
        use tauri_plugin_opener::OpenerExt;
        app.opener()
            .open_url(url, None::<&str>)
            .map_err(|e| SkimError::other("io", e.to_string()))?;
        return Ok("opened".to_string());
    }

    Err(SkimError::other(
        "unsubscribe",
        "no usable unsubscribe target",
    ))
}

/// Queue a self-contained unsubscribe op and kick the sync engine.
async fn enqueue_unsub_op(
    state: &AppState,
    account_id: &str,
    payload: serde_json::Value,
) -> Result<()> {
    let account = account_id.to_string();
    state
        .db
        .call(move |conn| bodies::enqueue_op(conn, &account, "unsubscribe", &payload))
        .await?;
    let engines = state.engines.lock().await;
    if let Some(handle) = engines.get(account_id) {
        handle.run_ops();
    }
    Ok(())
}

#[tauri::command]
pub async fn save_attachment(
    app: AppHandle,
    state: State<'_, AppState>,
    attachment_id: i64,
) -> Result<Option<String>> {
    use tauri_plugin_dialog::DialogExt;

    let file = state
        .db
        .call(move |conn| bodies::get_attachment(conn, attachment_id))
        .await?
        .ok_or_else(|| SkimError::other("mail", "attachment not found"))?;
    let cache_path = file.cache_path.ok_or_else(|| {
        SkimError::other("attachment_missing", "the file is not on this computer")
    })?;

    let suggested =
        crate::mail::attachment_files::name_to_save(file.filename.as_deref().unwrap_or_default());
    let dialog = app.dialog().file().set_file_name(&suggested);
    let picked = tokio::task::spawn_blocking(move || dialog.blocking_save_file())
        .await
        .map_err(|e| SkimError::other("internal", e.to_string()))?;

    let Some(dest) = picked else {
        return Ok(None); // user cancelled
    };
    let dest_path = dest
        .into_path()
        .map_err(|e| SkimError::other("io", e.to_string()))?;
    tokio::fs::copy(&cache_path, &dest_path).await?;
    // Fork: a saved attachment keeps its "downloaded from the internet" mark.
    crate::mail::attachment_files::mark_from_internet(&dest_path);
    Ok(Some(dest_path.to_string_lossy().into_owned()))
}

/// A name in `dir` that is not taken: "a.pdf", else "a (2).pdf".
fn free_name(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let whole = dir.join(name);
    if !whole.exists() {
        return whole;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|path| !path.exists())
        .unwrap_or(whole)
}

/// What [`save_attachments`] did, for the line under the files.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedAll {
    pub folder: String,
    pub saved: usize,
    /// Names of those that are not on this computer.
    pub missing: Vec<String>,
}

/// Save several attachments into one folder the user picks. Nothing that is
/// there already is written over: there is no asking about each.
#[tauri::command]
pub async fn save_attachments(
    app: AppHandle,
    state: State<'_, AppState>,
    attachment_ids: Vec<i64>,
) -> Result<Option<SavedAll>> {
    use tauri_plugin_dialog::DialogExt;

    let files = state
        .db
        .call(move |conn| {
            let mut files = Vec::new();
            for id in attachment_ids {
                files.extend(bodies::get_attachment(conn, id)?);
            }
            Ok(files)
        })
        .await?;
    let dialog = app.dialog().file();
    let picked = tokio::task::spawn_blocking(move || dialog.blocking_pick_folder())
        .await
        .map_err(|e| SkimError::other("internal", e.to_string()))?;
    let Some(folder) = picked else {
        return Ok(None); // user cancelled
    };
    let folder = folder
        .into_path()
        .map_err(|e| SkimError::other("io", e.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let mut all = SavedAll {
            folder: folder.to_string_lossy().into_owned(),
            saved: 0,
            missing: Vec::new(),
        };
        for file in files {
            let name = crate::mail::attachment_files::name_to_save(
                file.filename.as_deref().unwrap_or_default(),
            );
            let Some(from) = file.cache_path.filter(|p| std::path::Path::new(p).exists()) else {
                all.missing.push(name);
                continue;
            };
            let to = free_name(&folder, &name);
            std::fs::copy(from, &to)?;
            crate::mail::attachment_files::mark_from_internet(&to);
            all.saved += 1;
        }
        Ok(Some(all))
    })
    .await
    .map_err(|e| SkimError::other("internal", e.to_string()))?
}

/// How much there is in the trash to throw away. `None` while its history is
/// still coming down: emptied now, it would fill up again with what is older.
#[tauri::command]
pub async fn trash_count(state: State<'_, AppState>, folder_id: i64) -> Result<Option<i64>> {
    state
        .db
        .read("trash_count", move |conn| {
            conn.query_row(
                "SELECT CASE WHEN f.backfill_done OR a.provider IN (?2, ?3)
                             THEN (SELECT count(*) FROM messages WHERE folder_id = f.id) END
                 FROM folders f JOIN accounts a ON a.id = f.account_id WHERE f.id = ?1",
                rusqlite::params![
                    folder_id,
                    crate::mail::local_store::POP3,
                    crate::mail::local_store::ARCHIVE
                ],
                |r| r.get(0),
            )
        })
        .await
}

/// Throw away for good all that is in a mailbox's trash. Asked about first,
/// in the list: there is no way back.
#[tauri::command]
pub async fn empty_trash(app: AppHandle, state: State<'_, AppState>, folder_id: i64) -> Result<()> {
    let ids: Vec<i64> = state
        .db
        .call(move |conn| {
            conn.prepare(
                "SELECT m.id FROM messages m JOIN folders f ON f.id = m.folder_id
                 WHERE f.id = ?1 AND f.role = 'trash'",
            )?
            .query_map([folder_id], |r| r.get(0))?
            .collect()
        })
        .await?;
    // In portions: each is one command to the server, and has a length.
    for some in ids.chunks(500) {
        queue_op(
            &app,
            state.inner(),
            some.to_vec(),
            "delete",
            json!({}),
            bodies::remove_messages_local,
        )
        .await?;
    }
    Ok(())
}

#[tauri::command]
pub async fn open_attachment(
    app: AppHandle,
    state: State<'_, AppState>,
    attachment_id: i64,
) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;

    let file = state
        .db
        .call(move |conn| bodies::get_attachment(conn, attachment_id))
        .await?
        .ok_or_else(|| SkimError::other("mail", "attachment not found"))?;
    let cache_path = file.cache_path.ok_or_else(|| {
        SkimError::other("attachment_missing", "the file is not on this computer")
    })?;
    // Fork: a program, script or shortcut is never started from a mail — one
    // click would run whatever the sender chose. It can still be saved (and
    // then carries the Mark of the Web, so SmartScreen sees it first). Both
    // names are checked: the one shown and the one on disk.
    let shown = file.filename.as_deref().unwrap_or_default();
    if crate::mail::attachment_files::runs_code(shown)
        || crate::mail::attachment_files::runs_code(&cache_path)
    {
        return Err(SkimError::other(
            "attachment_blocked",
            "this kind of file can run programs, so it is not opened from mail; save it instead",
        ));
    }
    // Files cached before the mark was written get it now.
    crate::mail::attachment_files::mark_from_internet(std::path::Path::new(&cache_path));
    // Not the mail's own: what is changed and saved there would be what this
    // mail has from then on, and what goes along when it is forwarded.
    let opened = state.data_dir.join(crate::OPENED_DIR);
    let original = std::path::PathBuf::from(&cache_path);
    let copy = tokio::task::spawn_blocking(move || {
        crate::mail::attachment_files::copy_to_open(&original, &opened, attachment_id)
    })
    .await
    .map_err(|e| SkimError::other("internal", e.to_string()))?;
    let path = copy.map_or_else(
        |e| {
            // No room for it, say: it is to be seen all the same.
            tracing::warn!(error = %e, "cannot make a copy of an attachment to open");
            cache_path
        },
        |copy| copy.to_string_lossy().into_owned(),
    );
    app.opener()
        .open_path(path, None::<&str>)
        .map_err(|e| SkimError::other("io", e.to_string()))
}

/// The headers of a message as they came, for IT to see where it is from and
/// what held it up.
#[tauri::command]
pub async fn message_headers(
    state: State<'_, AppState>,
    message_id: i64,
) -> Result<Option<String>> {
    state
        .db
        .read("message_headers", move |conn| {
            bodies::headers(conn, message_id)
        })
        .await
}

#[tauri::command]
pub async fn sync_now(state: State<'_, AppState>, account_id: Option<String>) -> Result<()> {
    // Asked for: not the time to hold back.
    crate::mail::sign_in::forget(account_id.as_deref());
    let engines = state.engines.lock().await;
    match account_id {
        Some(id) => {
            if let Some(handle) = engines.get(&id) {
                handle.sync_all();
            }
        }
        None => {
            for handle in engines.values() {
                handle.sync_all();
            }
        }
    }
    Ok(())
}

/// Open one conversation in a window of its own (a double-click in the list).
/// The same conversation asked for twice brings the open window forward.
#[tauri::command]
pub async fn open_message_window(
    app: AppHandle,
    folder_id: i64,
    thread_id: i64,
    message_id: Option<i64>,
) -> Result<()> {
    let label = match message_id {
        Some(m) => format!("message-{thread_id}-{m}"),
        None => format!("message-{thread_id}"),
    };
    if let Some(existing) = tauri::Manager::get_webview_window(&app, &label) {
        let _ = existing.unminimize();
        let _ = existing.set_focus();
        return Ok(());
    }
    let route = match message_id {
        Some(m) => format!("index.html#/message/{folder_id}/{thread_id}/{m}"),
        None => format!("index.html#/message/{folder_id}/{thread_id}"),
    };
    tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::App(route.into()))
        .title(crate::brand::NAME)
        .inner_size(820.0, 760.0)
        .min_inner_size(520.0, 420.0)
        .prevent_overflow()
        .decorations(false)
        .center()
        .build()
        .map_err(|e| SkimError::other("window", e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod folder_level_tests {
    use super::{folder_levels, unread_ids};
    use crate::db::Db;

    #[test]
    fn a_file_saved_with_others_writes_over_nothing() {
        let dir = std::env::temp_dir().join(format!("skim-all-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let take = |name: &str| {
            let path = super::free_name(&dir, name);
            std::fs::write(&path, b"x").unwrap();
            path.file_name().unwrap().to_string_lossy().into_owned()
        };
        assert_eq!(take("PO 1.pdf"), "PO 1.pdf");
        assert_eq!(take("PO 1.pdf"), "PO 1 (2).pdf");
        assert_eq!(take("PO 1.pdf"), "PO 1 (3).pdf");
        assert_eq!([take("README"), take("README")], ["README", "README (2)"]);
        assert_eq!([take(".cfg"), take(".cfg")], [".cfg", ".cfg (2)"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mark_folder_read_finds_only_that_folders_unread_mail() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            for (acc, inbox, sent) in [("a", 1, 2), ("b", 3, 4)] {
                conn.execute(
                    "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                     VALUES (?1, ?1 || '@x.test', 'generic', 'h', 'h', 0)",
                    [acc],
                )?;
                for (id, role) in [(inbox, "inbox"), (sent, "sent")] {
                    conn.execute(
                        "INSERT INTO folders (id, account_id, imap_name, role, display_name)
                         VALUES (?1, ?2, ?3, ?3, ?3)",
                        rusqlite::params![id, acc, role],
                    )?;
                }
            }
            // (message id, folder, read)
            for (id, folder, read) in [(10, 1, 0), (11, 1, 1), (12, 2, 0), (13, 3, 0)] {
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_id, uid, date, is_read)
                     VALUES (?1, (SELECT account_id FROM folders WHERE id = ?2), ?2, ?1, 0, ?3)",
                    rusqlite::params![id, folder, read],
                )?;
            }
            assert_eq!(unread_ids(conn, Some(1), None)?, [10]);
            let mut both = unread_ids(conn, None, Some("inbox"))?;
            both.sort();
            assert_eq!(both, [10, 13], "the unified inbox spans both mailboxes");
            assert!(unread_ids(conn, None, None)?.is_empty());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_typed_path_lists_every_level() {
        assert_eq!(
            folder_levels(None, "/", "客戶/2026/報價"),
            ["客戶", "客戶/2026", "客戶/2026/報價"]
        );
    }

    #[test]
    fn a_parent_on_a_dot_server_is_split_on_its_own_separator() {
        assert_eq!(
            folder_levels(Some("Clients.Acme"), ".", "2026"),
            ["Clients", "Clients/Acme", "Clients/Acme/2026"]
        );
    }

    #[test]
    fn blank_levels_and_padding_drop_out() {
        assert_eq!(folder_levels(None, "/", " a // b /"), ["a", "a/b"]);
        assert!(folder_levels(None, "/", " / ").is_empty());
    }
}

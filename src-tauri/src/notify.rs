//! New-mail desktop notifications (Windows toasts) with a mark-read quick
//! action; a body click focuses the window and opens the newest message's
//! thread. Sent from the sync engine when new inbox mail arrives while the
//! window is unfocused; the "notifications" setting turns them off.

use crate::db::follow_ups::{self, FollowUp};
use crate::db::{queries, Db};
use crate::state::AppState;
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};
use windows::core::HSTRING;
use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

const AUMID: &str = crate::brand::IDENTIFIER;
const URL_SCHEME: &str = crate::brand::URL_SCHEME;

/// Where the toast icon lives. The notification platform silently drops
/// images under hidden directories — the whole AppData tree included — so
/// the icon goes to a visible per-user path (verified empirically on Win11).
pub fn toast_icon_path() -> Option<std::path::PathBuf> {
    let home = std::env::var("USERPROFILE").ok()?;
    Some(
        std::path::Path::new(&home)
            .join(crate::brand::PROFILE_DIR)
            .join("notify-icon.png"),
    )
}

/// Register the AppUserModelID so toasts carry Skim's name and icon.
///
/// Note: the registry entry alone is not enough on current Windows 11
/// builds — toasts actually display because the installer's Start Menu
/// shortcut carries `System.AppUserModel.ID`. This entry supplements it
/// with the display name and icon.
pub fn register_aumid() {
    use winreg::enums::{HKEY_CURRENT_USER, REG_EXPAND_SZ};
    use winreg::{RegKey, RegValue};

    fn expand_sz(value: &str) -> RegValue {
        let bytes: Vec<u8> = value
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(|u| u.to_le_bytes())
            .collect();
        RegValue {
            vtype: REG_EXPAND_SZ,
            bytes,
        }
    }

    let Some(icon_path) = toast_icon_path() else {
        return;
    };
    if let Some(dir) = icon_path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    let _ = std::fs::write(&icon_path, include_bytes!("../icons/128x128.png"));

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok((key, _)) = hkcu.create_subkey(format!(r"Software\Classes\AppUserModelId\{AUMID}")) {
        let _ = key.set_raw_value("DisplayName", &expand_sz(crate::brand::NAME));
        let _ = key.set_raw_value("IconUri", &expand_sz(&icon_path.to_string_lossy()));
    }
}

/// Register the `skim:` URL scheme so protocol-activated toasts (and any
/// `skim://…` link) launch the app with the URI as its argument. Toast body
/// and button clicks use `activationType="protocol"`, which the shell routes
/// here — no COM activator or in-process message pump required (the reason
/// the previous in-process `on_activated` callback never fired).
pub fn register_url_scheme() {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let exe = exe.to_string_lossy().replace('/', "\\");

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok((key, _)) = hkcu.create_subkey(format!(r"Software\Classes\{URL_SCHEME}")) {
        let _ = key.set_value("", &"URL:Skim Protocol");
        let _ = key.set_value("URL Protocol", &"");
    }
    if let Ok((key, _)) =
        hkcu.create_subkey(format!(r"Software\Classes\{URL_SCHEME}\shell\open\command"))
    {
        let _ = key.set_value("", &format!("\"{exe}\" \"%1\""));
    }
}

fn mark_read_label(locale: &str) -> &'static str {
    match locale {
        "ru" => "Прочитано",
        "de" => "Gelesen",
        "fr" => "Lu",
        "es" => "Leído",
        "it" => "Letto",
        "pl" => "Przeczytane",
        "sr" => "Pročitano",
        "zh" => "标为已读",
        "zh-TW" => "標示為已讀",
        "id" => "Tandai dibaca",
        "vi" => "Đánh dấu đã đọc",
        "ja" => "既読にする",
        "ko" => "읽음",
        _ => "Mark read",
    }
}

/// Show a toast for freshly arrived inbox messages.
pub async fn notify_new_mail(app: &AppHandle, db: &Db, message_pks: &[i64]) {
    if message_pks.is_empty() {
        return;
    }

    // Respect the user's setting (default: on).
    let (enabled, locale) = db
        .call(|conn| {
            Ok((
                queries::get_setting(conn, "notifications")?
                    .map(|v| v != "off")
                    .unwrap_or(true),
                queries::get_setting(conn, "locale")?.unwrap_or_else(|| "en".into()),
            ))
        })
        .await
        .unwrap_or((true, "en".into()));
    if !enabled {
        return;
    }

    // Only when the app is in the background.
    if let Some(window) = app.get_webview_window("main") {
        if window.is_focused().unwrap_or(false) {
            return;
        }
    }

    // Newest of the batch shapes the toast (and is what a body click opens).
    // With several mailboxes connected, the toast also names the receiving
    // account (a batch always belongs to one account — one engine sent it).
    let pks = message_pks.to_vec();
    type NewestRow = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        Option<i64>,
        Option<String>,
    );
    let newest: Option<NewestRow> = db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            let placeholders = pks.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let params: Vec<&dyn rusqlite::ToSql> =
                pks.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
            conn.query_row(
                &format!(
                    "SELECT m.id, m.from_name, m.from_addr, m.subject, m.folder_id, m.thread_id,
                            CASE WHEN (SELECT count(*) FROM accounts) > 1
                                 THEN (SELECT email FROM accounts WHERE id = m.account_id)
                            END
                     FROM messages m
                     WHERE m.id IN ({placeholders}) ORDER BY m.date DESC LIMIT 1"
                ),
                params.as_slice(),
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
        })
        .await
        .ok()
        .flatten();
    let Some((message_id, from_name, from_addr, subject, folder_id, thread_id, account_email)) =
        newest
    else {
        return;
    };
    // A body click opens the newest message's thread and highlights that message.
    let open_target = thread_id.map(|tid| (folder_id, tid, message_id));

    let title = from_name
        .filter(|s| !s.is_empty())
        .or(from_addr)
        .unwrap_or_else(|| crate::brand::NAME.into());
    let mut body = subject.unwrap_or_default();
    if message_pks.len() > 1 {
        body.push_str(&format!("  (+{})", message_pks.len() - 1));
    }

    let ids_csv = message_pks
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let open_uri = match open_target {
        Some((folder_id, thread_id, message_id)) => {
            format!(
                "{URL_SCHEME}://open?folder={folder_id}&thread={thread_id}&message={message_id}"
            )
        }
        None => format!("{URL_SCHEME}://open"),
    };
    let read_uri = format!("{URL_SCHEME}://read?ids={ids_csv}&t={}", read_token());
    let mark_read = mark_read_label(&locale);

    // Protocol-activated toast. A body click launches `open_uri`, the button
    // `read_uri`; Windows shell-launches these through the registered `skim:`
    // scheme (register_url_scheme), so no COM activator or in-process message
    // pump is needed — which is why the old in-process callback never fired.
    // The header logo comes from the AUMID (Start Menu shortcut + IconUri),
    // so no image goes inside the toast body.
    // The third <text> renders as the toast's attribution line — used to name
    // the receiving mailbox, but only when more than one account is connected.
    let attribution = account_email
        .map(|email| {
            format!(
                "\n            <text placement=\"attribution\">{}</text>",
                xml_escape(&email)
            )
        })
        .unwrap_or_default();
    let xml = format!(
        r#"<toast activationType="protocol" launch="{launch}">
    <visual>
        <binding template="ToastGeneric">
            <text>{title}</text>
            <text>{body}</text>{attribution}
        </binding>
    </visual>
    <actions>
        <action content="{mark}" activationType="protocol" arguments="{read}"/>
    </actions>
</toast>"#,
        launch = xml_escape(&open_uri),
        title = xml_escape(&title),
        body = xml_escape(&body),
        mark = xml_escape(mark_read),
        read = xml_escape(&read_uri),
    );

    // WinRT toast objects are !Send — build and show on a blocking thread.
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = show_toast_xml(&xml) {
            tracing::warn!(error = %e, "failed to show toast");
        }
    })
    .await;
}

/// Build and display a toast from a raw XML document under Skim's AUMID.
fn show_toast_xml(xml: &str) -> windows::core::Result<()> {
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?;
    notifier.Show(&toast)
}

fn no_reply_label(locale: &str) -> &'static str {
    match locale {
        "zh-TW" => "還沒收到回覆",
        "zh" => "还没收到回复",
        "id" => "Belum ada balasan",
        "vi" => "Chưa có trả lời",
        _ => "No reply yet",
    }
}

/// The toast for sent mail that has waited its days without an answer (fork
/// addition): what was sent, to whom, and a click that opens it. Several at
/// once — a Monday morning — are one toast, not a stack of them.
fn follow_up_toast_xml(due: &[FollowUp], locale: &str) -> Option<String> {
    let first = due.first()?;
    let mut subject = first.subject.clone();
    if due.len() > 1 {
        subject.push_str(&format!("  (+{})", due.len() - 1));
    }
    let open_uri = match (first.folder_id, first.thread_id, first.message_id) {
        (Some(folder), Some(thread), Some(message)) => {
            format!("{URL_SCHEME}://open?folder={folder}&thread={thread}&message={message}")
        }
        // The Sent copy isn't synced yet: bring the window up, where the
        // sidebar lists it.
        _ => format!("{URL_SCHEME}://open"),
    };
    Some(format!(
        r#"<toast activationType="protocol" launch="{launch}">
    <visual>
        <binding template="ToastGeneric">
            <text>{title}</text>
            <text>{subject}</text>
            <text placement="attribution">{to}</text>
        </binding>
    </visual>
</toast>"#,
        launch = xml_escape(&open_uri),
        title = xml_escape(no_reply_label(locale)),
        subject = xml_escape(subject.trim()),
        to = xml_escape(&first.recipients),
    ))
}

/// Say so, once, when a "remind me if there's no reply" comes due (fork
/// addition) — the app may be in the tray, where its own list can't be seen.
/// Called from the sync engines' existing poll, so it wakes nothing of its
/// own; with nothing newly due it is a single indexed lookup.
pub async fn notify_due_follow_ups(app: &AppHandle, db: &Db) {
    let found = db
        .call(|conn| {
            let due = follow_ups::take_newly_due(conn)?;
            if due.is_empty() {
                return Ok(None);
            }
            let enabled = queries::get_setting(conn, "notifications")?
                .map(|v| v != "off")
                .unwrap_or(true);
            let locale = queries::get_setting(conn, "locale")?.unwrap_or_else(|| "en".into());
            Ok(enabled.then_some((due, locale)))
        })
        .await
        .ok()
        .flatten();
    let Some((due, locale)) = found else {
        return;
    };
    // In front of the user already: the sidebar's own list has it.
    if let Some(window) = app.get_webview_window("main") {
        if window.is_focused().unwrap_or(false) {
            return;
        }
    }
    let Some(xml) = follow_up_toast_xml(&due, &locale) else {
        return;
    };
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = show_toast_xml(&xml) {
            tracing::warn!(error = %e, "failed to show toast");
        }
    })
    .await;
}

/// Say once that a mailbox no longer lets the app in (fork addition). With
/// the window in the tray, a day without mail looks like a quiet one.
pub async fn notify_signed_out(app: &AppHandle, db: &Db, account: &crate::db::models::Account) {
    if !crate::mail::sign_in::is_news(&account.id) {
        return;
    }
    let (enabled, locale) = db
        .call(|conn| {
            Ok((
                queries::get_setting(conn, "notifications")?
                    .map(|v| v != "off")
                    .unwrap_or(true),
                queries::get_setting(conn, "locale")?.unwrap_or_else(|| "en".into()),
            ))
        })
        .await
        .unwrap_or((true, "en".into()));
    if !enabled {
        return;
    }
    // In front of the user already: the sidebar says so.
    if let Some(window) = app.get_webview_window("main") {
        if window.is_focused().unwrap_or(false) {
            return;
        }
    }
    let (title, text) = match locale.as_str() {
        "zh-TW" => (
            "收不到信：需要重新登入",
            "密碼可能換過了。按這裡打開程式修改。",
        ),
        "zh" => (
            "收不到邮件：需要重新登录",
            "密码可能换过了。点这里打开程序修改。",
        ),
        "id" => (
            "Email tidak bisa diterima: perlu masuk lagi",
            "Kata sandi mungkin sudah diganti. Klik untuk membuka aplikasi.",
        ),
        "vi" => (
            "Không nhận được thư: cần đăng nhập lại",
            "Có thể mật khẩu đã được đổi. Nhấp để mở ứng dụng.",
        ),
        _ => (
            "No mail comes in: sign in again",
            "The password may have been changed. Click to open the app.",
        ),
    };
    let xml = format!(
        r#"<toast activationType="protocol" launch="{URL_SCHEME}://open">
    <visual>
        <binding template="ToastGeneric">
            <text>{title}</text>
            <text>{text}</text>
            <text placement="attribution">{email}</text>
        </binding>
    </visual>
</toast>"#,
        email = xml_escape(&account.email),
    );
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = show_toast_xml(&xml) {
            tracing::warn!(error = %e, "failed to show toast");
        }
    })
    .await;
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Route a `skim://…` activation URI into the app. Called from the
/// single-instance handler (running app: `frontend_ready = true`) and from
/// cold-start argv parsing (`frontend_ready = false`, no listener attached
/// yet — the target is stashed for `take_pending_open`).
pub fn handle_skim_uri(app: &AppHandle, uri: &str, frontend_ready: bool) {
    let Some(rest) = uri.strip_prefix(crate::brand::URL_PREFIX) else {
        return;
    };
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    match path.trim_end_matches('/') {
        "open" => {
            if frontend_ready {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            let folder = query_value(query, "folder").and_then(|v| v.parse::<i64>().ok());
            let thread = query_value(query, "thread").and_then(|v| v.parse::<i64>().ok());
            let message = query_value(query, "message").and_then(|v| v.parse::<i64>().ok());
            if let (Some(folder_id), Some(thread_id), Some(message_id)) = (folder, thread, message)
            {
                if frontend_ready {
                    let _ = app.emit(
                        "mail:open-thread",
                        json!({ "folderId": folder_id, "threadId": thread_id, "messageId": message_id }),
                    );
                } else if let Some(state) = app.try_state::<AppState>() {
                    *state.pending_open.lock().unwrap() = Some((folder_id, thread_id, message_id));
                }
            }
        }
        // A draft Claude wrote through the mail connector (`mcp`): open it
        // for the user to review. Opening a compose window is all this does,
        // so it needs no token — the draft is already the user's own.
        "draft" => {
            let Some(id) = query_value(query, "id").and_then(|v| v.parse::<i64>().ok()) else {
                return;
            };
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let Some(state) = app.try_state::<AppState>() else {
                    return;
                };
                let exists = state
                    .db
                    .call(move |conn| crate::db::drafts::get(conn, id))
                    .await
                    .ok()
                    .flatten()
                    .is_some();
                if exists {
                    let _ = crate::commands::compose::open_compose_window(app.clone(), id).await;
                }
            });
        }
        // The Claude connector (`mcp`, another process) queued changes: send
        // them to the server and redraw. Harmless from anywhere — it only does
        // what the next sync would do anyway — so it needs no token.
        "refresh" => {
            if !frontend_ready {
                return; // a cold start drains the queue on its first sync
            }
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let Some(state) = app.try_state::<AppState>() else {
                    return;
                };
                for engine in state.engines.lock().await.values() {
                    engine.run_ops();
                }
                let _ = app.emit("folders:updated", json!({}));
                let _ = app.emit("mail:updated", json!({}));
                crate::badge::refresh(&app).await;
            });
        }
        "read" => {
            // Fork: only our own toasts may mark mail read. Any web page can
            // open a `pcgmail://` link, and without this a page could mark
            // every message read, on the server too, with one URL.
            if query_value(query, "t") != Some(read_token()) {
                return;
            }
            let ids: Vec<i64> = query_value(query, "ids")
                .map(|v| v.split(',').filter_map(|s| s.parse().ok()).collect())
                .unwrap_or_default();
            if !ids.is_empty() {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app.state::<AppState>();
                    let _ = crate::commands::mail::apply_read(&app, state.inner(), ids, true).await;
                });
            }
        }
        _ => {}
    }
}

/// A secret that only this run of the app knows, put into the "mark as
/// read" button of the toasts it shows. A toast left over from an earlier run
/// no longer marks anything, which is a small price; opening still works.
fn read_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| uuid::Uuid::new_v4().simple().to_string())
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting(subject: &str, synced: bool) -> FollowUp {
        FollowUp {
            id: 1,
            account_id: "a1".into(),
            subject: subject.into(),
            recipients: "Lukman <lukman@pci.co.id>".into(),
            sent_at: 0,
            answered: false,
            folder_id: synced.then_some(3),
            thread_id: synced.then_some(41),
            message_id: synced.then_some(977),
        }
    }

    #[test]
    fn a_due_reminder_says_what_was_sent_and_opens_it() {
        let xml = follow_up_toast_xml(&[waiting("Jadwal Q&A <final>", true)], "zh-TW").unwrap();
        assert!(xml.contains("<text>還沒收到回覆</text>"));
        assert!(xml.contains("<text>Jadwal Q&amp;A &lt;final&gt;</text>"));
        assert!(xml.contains(">Lukman &lt;lukman@pci.co.id&gt;</text>"));
        assert!(xml.contains(&format!(
            "launch=\"{URL_SCHEME}://open?folder=3&amp;thread=41&amp;message=977\""
        )));
    }

    #[test]
    fn several_due_at_once_are_one_toast() {
        let due = [waiting("Jadwal", false), waiting("PO 4411", true)];
        let xml = follow_up_toast_xml(&due, "id").unwrap();
        assert!(xml.contains("<text>Belum ada balasan</text>"));
        assert!(xml.contains("<text>Jadwal  (+1)</text>"));
        // The first one's Sent copy isn't synced yet: just bring the app up.
        assert!(xml.contains(&format!("launch=\"{URL_SCHEME}://open\"")));
        assert!(follow_up_toast_xml(&[], "en").is_none());
        assert!(follow_up_toast_xml(&due, "fr")
            .unwrap()
            .contains("No reply yet"));
    }
}

use crate::db::queries;
use crate::error::{Result, SkimError};
use crate::state::AppState;
use serde::Serialize;
use std::collections::HashMap;
use tauri::{AppHandle, Emitter, Manager, State};

/// Keys the frontend may read/write. Everything else lives in Rust only.
const ALLOWED: &[&str] = &[
    "active_account",
    "locale",
    "theme",
    "zoom",
    "list_sort",
    "images_policy",
    "notifications",
    "group_threads",
    "last_from_account",
    "sidebar_collapsed",
    "autostart",
    "ai_model",
    "ai_provider",
    "openrouter_model",
    "custom_base_url",
    "custom_model",
    "ai_user_name",
    "ai_style",
    "ai_style_profile",
    "ai_instructions",
    "update_last_check",
    "update_dismissed",
    "update_installed",
];

/// A package manager (Scoop today) that owns the install drops this file next
/// to the exe. Our NSIS updater would install a *second* copy under
/// %LOCALAPPDATA% behind its back, so the marker turns self-updating off and
/// leaves the job to `scoop update`.
fn updates_managed() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(".managed-updates")))
        .is_some_and(|marker| marker.exists())
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<HashMap<String, String>> {
    let managed = updates_managed();
    state
        .db
        .read("get_settings", move |conn| {
            let mut map = HashMap::new();
            for key in ALLOWED {
                if let Some(v) = queries::get_setting(conn, key)? {
                    map.insert(key.to_string(), v);
                }
            }
            // Derived, not stored: read-only for the frontend (set_setting
            // rejects it, since it isn't in ALLOWED).
            if managed {
                map.insert("update_managed".to_string(), "1".to_string());
            }
            Ok(map)
        })
        .await
}

#[tauri::command]
pub async fn set_setting(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    key: String,
    value: String,
) -> Result<()> {
    if !ALLOWED.contains(&key.as_str()) {
        return Err(SkimError::other(
            "settings",
            format!("unknown setting: {key}"),
        ));
    }
    // How everything looks: the other windows follow (`follow-settings.ts`).
    let shown =
        matches!(key.as_str(), "locale" | "theme" | "zoom").then(|| (key.clone(), value.clone()));
    state
        .db
        .call(move |conn| {
            if key == "custom_base_url" {
                let current = queries::get_setting(conn, &key)?.unwrap_or_default();
                if !same_server(&current, &value) {
                    return Ok(Err(SkimError::other(
                        "settings",
                        "the AI endpoint changes only together with its key",
                    )));
                }
            }
            queries::set_setting(conn, &key, &value).map(Ok)
        })
        .await??;
    if let Some((key, value)) = shown {
        if key == "locale" {
            crate::relabel_tray(window.app_handle(), &value);
        }
        let _ = window.app_handle().emit(
            "setting:changed",
            serde_json::json!({ "from": window.label(), "key": key, "value": value }),
        );
    }
    Ok(())
}

/// The stored key goes to whatever server `custom_base_url` names, so that
/// setting may change here only within the same server (a path fix such as
/// adding `/v1`). Moving it elsewhere goes through `ai_set_custom`, which
/// replaces the key in the same step: a script that got into the window could
/// otherwise point the endpoint at itself and receive the key.
pub(crate) fn same_server(current: &str, new: &str) -> bool {
    let origin = |raw: &str| {
        url::Url::parse(raw.trim()).ok().map(|u| {
            (
                u.scheme().to_string(),
                u.host_str().map(str::to_string),
                u.port_or_known_default(),
            )
        })
    };
    match (origin(current), origin(new)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The Windows Credential Manager can refuse a write — most often because its
/// vault is full of other apps' entries. Take the user straight to the pane
/// where they can clear it, rather than describing a path through Control Panel.
#[tauri::command]
pub fn open_credential_manager() -> Result<()> {
    std::process::Command::new("control.exe")
        .args(["/name", "Microsoft.CredentialManager"])
        .spawn()?;
    Ok(())
}

/// Longer than this and the line is a dump, not a diagnostic.
const FRONTEND_LOG_MAX: usize = 2000;

/// A crash in the webview has nowhere to print — a windowed release build has no
/// stderr and the devtools are not there to open — so a boot that dies on an
/// unhandled rejection looks exactly like an app that simply stopped working.
/// Put the frontend's own failures next to the panic log, where they can be
/// asked for. Called from the global `error` / `unhandledrejection` handlers.
#[tauri::command]
pub fn log_frontend_error(message: String) {
    // By chars, not bytes: `String::truncate` panics mid-codepoint, and a
    // stack trace from a localized build is not guaranteed to be ASCII.
    let line: String = message
        .replace('\n', " | ")
        .chars()
        .take(FRONTEND_LOG_MAX)
        .collect();
    tracing::error!(target: "skim_lib", "frontend: {line}");
    crate::append_log("skim-frontend.log", &line);
}

/// Everything that must happen before the updater hands over to the NSIS
/// installer. The install path ends in `std::process::exit(0)` inside the
/// plugin — no unwinding, no destructors, no chance to finish a write — so the
/// app has exactly this one window to leave the machine in a state the next
/// process can boot from cleanly.
///
/// Best-effort throughout: a wedged database must never be the reason an update
/// doesn't install. The caller bounds the wait.
///
/// Fork: `show` is false when the update installs on its own while nobody is
/// looking (see `update_moment`) — the new build then comes back in the tray
/// the way the old one was, instead of popping a window up.
#[tauri::command]
pub async fn prepare_update(
    app: AppHandle,
    state: State<'_, AppState>,
    show: Option<bool>,
) -> Result<()> {
    let relaunch = if show.unwrap_or(true) { "1" } else { "hidden" };
    let started = std::time::Instant::now();

    // Fork: an import is paused before its engine is stopped, which would end
    // it for good; it goes on when the new version starts.
    crate::mail::pst_import::pause_all().await;

    // Park every engine first: no new writes means the flag below can't queue
    // behind a backfill, and no IMAP session is cut off mid-transaction.
    for handle in state.engines.lock().await.values() {
        handle.stop();
    }
    // One-shot flag `run()` consumes on the next boot: the installer relaunches
    // Skim with the old process args (possibly autostart's `--minimized`), but
    // the user clicked "Restart" and expects the window back.
    let flagged = state
        .db
        .call(move |conn| queries::set_setting(conn, "update_relaunch", relaunch))
        .await
        .is_ok();
    let flagged_ms = started.elapsed().as_millis();

    // One that is at it gets a moment: a letter cut off halfway is sent again.
    let ids: Vec<String> = state.engines.lock().await.keys().cloned().collect();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        for id in &ids {
            drop(crate::mail::turn(id).await);
        }
    })
    .await;
    let parked_ms = started.elapsed().as_millis();

    // The installer ends the process, which skips what an ordinary exit saves.
    {
        use tauri_plugin_window_state::{AppHandleExt, StateFlags};
        let _ = app.save_window_state(StateFlags::all() & !StateFlags::VISIBLE);
    }

    // Fold the WAL back into the database. Without this the hard exit leaves
    // megabytes of journal for the freshly installed build to recover on its
    // very first query — which is the moment the user is staring at an empty
    // message list.
    let checkpointed = state
        .db
        .call(|conn| conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())))
        .await
        .is_ok();

    crate::append_log(
        "skim-update.log",
        &format!(
            "preparing v{} for install ({relaunch}): engines parked {parked_ms}ms, flag {flagged} {flagged_ms}ms, \
             checkpoint {checkpointed} {}ms",
            env!("CARGO_PKG_VERSION"),
            started.elapsed().as_millis(),
        ),
    );
    Ok(())
}

/// The install [`prepare_update`] made way for did not happen (fork addition):
/// take it back. Without this the engines stayed stopped, and no mail came or
/// went until the app was started again.
#[tauri::command]
pub async fn update_not_installed(app: AppHandle, state: State<'_, AppState>) -> Result<()> {
    state
        .db
        .call(|conn| queries::set_setting(conn, "update_relaunch", "0"))
        .await?;
    crate::mail::spawn_all(&app).await
}

#[cfg(test)]
mod endpoint_tests {
    use super::same_server;

    #[test]
    fn the_ai_endpoint_moves_only_within_its_server() {
        assert!(same_server(
            "http://localhost:11434",
            "http://localhost:11434/v1"
        ));
        assert!(same_server(
            "https://api.example.com/v1",
            "https://API.example.com:443/x"
        ));
        assert!(!same_server(
            "http://localhost:11434",
            "https://evil.example/v1"
        ));
        assert!(!same_server(
            "http://localhost:11434",
            "http://localhost:8080"
        ));
        assert!(!same_server("", "https://evil.example"));
    }
}

/// Fork: what the frontend weighs before installing a downloaded update
/// unasked. The install closes every window and restarts the app, so it waits
/// for a moment nobody would notice: the window put away in the tray, or the
/// computer left alone for a while — and never while a message is being
/// written in its own window or is still on its way out, or while mail is being
/// imported or exported.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMoment {
    /// Seconds since the last keyboard or mouse input anywhere in Windows.
    idle_secs: u64,
    /// The main window is in the tray or minimized.
    hidden: bool,
    /// A compose window is open, a send has not gone out yet, or an import or
    /// export is running.
    busy: bool,
    /// Mail is being exported. That cannot be taken up again after a restart,
    /// so even one the user asks for waits for it.
    exporting: bool,
}

#[tauri::command]
pub async fn update_moment(app: AppHandle, state: State<'_, AppState>) -> Result<UpdateMoment> {
    let hidden = app
        .get_webview_window("main")
        .is_none_or(|w| !w.is_visible().unwrap_or(true) || w.is_minimized().unwrap_or(false))
        // A letter may be read in a window of its own.
        && app
            .webview_windows()
            .iter()
            .all(|(label, w)| label == "main" || !w.is_visible().unwrap_or(true));
    let composing = app
        .webview_windows()
        .keys()
        .any(|label| label.starts_with("compose-"));
    let exporting = crate::mail::export::is_running();
    let moving_mail = crate::mail::pst_import::is_running() || exporting;
    let sending = state
        .db
        .read("update_moment", |conn| {
            conn.query_row(
                // One that has been waiting for long goes on waiting after the
                // restart, and the update may be what it needs.
                "SELECT EXISTS(SELECT 1 FROM pending_ops
                               WHERE kind = 'send' AND state = 'pending' AND json_valid(payload)
                                 AND json_extract(payload, '$.heldBy') IS NULL
                                 AND created_at > unixepoch() - 900)",
                [],
                |r| r.get::<_, bool>(0),
            )
        })
        .await
        .unwrap_or(true);
    Ok(UpdateMoment {
        idle_secs: idle_secs(),
        hidden,
        busy: composing || moving_mail || sending || super::backup::is_restoring(),
        exporting,
    })
}

#[cfg(windows)]
pub(super) fn idle_secs() -> u64 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a properly sized LASTINPUTINFO the call fills in.
    if !unsafe { GetLastInputInfo(&mut info) }.as_bool() {
        return 0;
    }
    // Both are milliseconds since boot in a u32 that wraps every 49.7 days;
    // wrapping_sub keeps the difference right across the wrap.
    u64::from(unsafe { GetTickCount() }.wrapping_sub(info.dwTime)) / 1000
}

#[cfg(not(windows))]
pub(super) fn idle_secs() -> u64 {
    0
}

#[cfg(test)]
mod review_tests {
    /// Every text is there in every language that can be picked, with the same
    /// blanks to fill in. What is missing shows up in English.
    #[test]
    fn every_language_on_offer_is_complete() {
        use std::collections::{BTreeMap, BTreeSet};
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/lib/i18n");
        let read = |code: &str| -> BTreeMap<String, String> {
            let file = src.join("locales").join(format!("{code}.json"));
            serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
        };
        let blanks = |text: &str| -> BTreeSet<String> {
            let parts = text.split('{').skip(1);
            parts
                .filter_map(|p| Some(p.split_once('}')?.0.to_string()))
                .collect()
        };
        let menu = std::fs::read_to_string(src.join("index.svelte.ts")).unwrap();
        let offered: Vec<&str> = menu
            .split("{ code: \"")
            .skip(1)
            .filter_map(|part| part.split('"').next())
            .collect();
        assert!(offered.contains(&"zh-TW") && offered.contains(&"vi"));
        let en = read("en");
        for code in offered {
            let texts = read(code);
            for (key, english) in &en {
                let other = format!("{key}_other");
                let text = texts.get(key).or_else(|| texts.get(&other));
                // Only some languages have a singular.
                if text.is_none() && key.ends_with("_one") {
                    continue;
                }
                let text = text.unwrap_or_else(|| panic!("{code} lacks {key}"));
                assert_eq!(blanks(text), blanks(english), "{code}: {key}");
            }
        }
    }

    /// Every key the frontend writes with `setSetting("…")` must be one the
    /// backend stores and hands back.
    #[test]
    fn every_setting_the_ui_writes_is_kept() {
        fn walk(dir: &std::path::Path, out: &mut std::collections::BTreeSet<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "ts" || x == "svelte") {
                    let s = std::fs::read_to_string(&p).unwrap();
                    for part in s.split("setSetting(\"").skip(1) {
                        out.insert(part.split('"').next().unwrap().to_string());
                    }
                }
            }
        }
        let mut keys = Default::default();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../src"),
            &mut keys,
        );
        assert!(keys.contains("theme"));
        let lost: Vec<_> = keys
            .iter()
            .filter(|k| !super::ALLOWED.contains(&k.as_str()))
            .collect();
        assert!(
            lost.is_empty(),
            "written by the UI, refused by the core: {lost:?}"
        );
    }
}

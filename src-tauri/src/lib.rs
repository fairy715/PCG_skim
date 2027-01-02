pub mod ai;
pub mod backup;
pub mod badge;
pub mod brand;
pub mod commands;
pub mod company;
pub mod contacts;
pub mod db;
pub mod directory;
pub mod error;
pub mod mail;
pub mod mcp;
pub mod net;
pub mod notify;
pub mod secrets;
pub mod state;

use serde_json::json;
use state::AppState;
use std::path::PathBuf;
use tauri::{Emitter, Manager};

/// Local app-data dir (`%LOCALAPPDATA%\com.pcg.mail`) — the same place Tauri's
/// `app_local_data_dir()` resolves to on Windows, computed without an
/// `AppHandle` so the panic hook can reach it before setup runs.
///
/// Local, not roaming (fork change): with imported archives the database and
/// attachment cache run to tens of gigabytes, and a roaming profile would copy
/// all of it to the server at every sign-out.
fn app_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join(brand::IDENTIFIER))
}

/// Past this a diagnostic log is old news; the file is started over rather than
/// grown forever. Small enough that it can never be a disk-space question.
const LOG_MAX_BYTES: u64 = 256 * 1024;

/// Append one timestamped line to a log file next to the database. A windowed
/// release build has no stderr, so `tracing` output is invisible where it
/// matters most — the user's own machine. Only rare, diagnosable events go
/// through here (panics, pathologically slow fetches), never message content.
pub(crate) fn append_log(file: &str, line: &str) {
    let Some(dir) = app_data_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(file);
    let oversized = std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX_BYTES);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(!oversized)
        .write(oversized)
        .truncate(oversized)
        .open(&path)
    {
        use std::io::Write;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{ts}] {line}");
    }
}

/// A panic in a windowed release build has nowhere to print — stderr is not
/// attached — so a crash inside a DB closure or the sync worker would just look
/// like a freeze. Record every panic (payload + location) to `skim-panic.log`
/// and to the tracing log, then chain the default hook.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(target: "skim_lib", "panic: {info}");
        append_log("skim-panic.log", &info.to_string());
        default(info);
    }));
}

/// Whether the user has switched the app off among the startup apps of
/// Windows, in Task Manager or Settings: that is the last word.
fn autostart_taken_away(name: &str) -> bool {
    #[cfg(windows)]
    {
        let key = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
        winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
            .open_subkey(key)
            .and_then(|run| run.get_raw_value(name))
            // Even is on, odd is off; what follows is when.
            .is_ok_and(|value| value.bytes.first().is_some_and(|b| b & 1 == 1))
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        false
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Started by Claude as its mail connector: speak MCP on stdin/stdout and
    // nothing else — no window, no log lines on stdout.
    if mcp::requested() {
        mcp::serve();
        return;
    }
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let filter = std::env::var("RUST_LOG")
            .ok()
            .and_then(|v| v.parse::<tracing_subscriber::filter::Targets>().ok())
            .unwrap_or_else(|| "skim_lib=info".parse().unwrap());
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer())
            .with(filter)
            .init();
    }

    install_panic_hook();

    // ring is the only rustls crypto backend we compile (Cargo.toml disables the
    // default aws-lc one), but keep the explicit install: if a dependency ever
    // re-enables a second backend, rustls would panic on every TLS handshake.
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Still starting, or it cannot and is saying why: there is no
            // window to bring up yet.
            if app.try_state::<AppState>().is_none() {
                return;
            }
            // A protocol-activated toast click relaunches Skim with a
            // `skim://…` argument, forwarded here to the running instance.
            if let Some(uri) = args.iter().find(|a| a.starts_with(brand::URL_PREFIX)) {
                notify::handle_skim_uri(app, uri, true);
            } else {
                // A plain second launch surfaces the running instance (it may
                // be hidden in the tray).
                show_main_window(app);
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(
            tauri_plugin_window_state::Builder::default()
                // Visibility is controlled by us (tray / --minimized), not
                // by the previous session.
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::all()
                        & !tauri_plugin_window_state::StateFlags::VISIBLE,
                )
                // Only the main window is the same one tomorrow. Every letter,
                // draft and chat with a window of its own would leave an entry
                // behind for good.
                .with_filter(|label| label == "main")
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .register_asynchronous_uri_scheme_protocol("skim-cid", |ctx, request, responder| {
            // Serves cached inline (cid:) images to the message iframe:
            // http://skim-cid.localhost/<message_pk>/<url-encoded content id>
            // and, to the composer, the images inside a draft being written:
            // http://skim-cid.localhost/draft/<draft id>/<url-encoded content id>
            // Answered off the UI thread and from the reader connection: a
            // synchronous lookup here would freeze the window for as long as
            // a sync pass held the writer.
            let not_found = || {
                tauri::http::Response::builder()
                    .status(404)
                    .body(Vec::new())
                    .expect("static response")
            };
            let path = request.uri().path().trim_start_matches('/').to_string();
            let Some(target) = cid_target(&path) else {
                return responder.respond(not_found());
            };
            let app = ctx.app_handle().clone();
            let (message_pk, content_id) = match target {
                CidTarget::Message(message_pk, content_id) => (message_pk, content_id),
                CidTarget::Draft(draft_id, content_id) => {
                    tauri::async_runtime::spawn(async move {
                        let image = app
                            .state::<AppState>()
                            .db
                            .read("draft_image", move |conn| {
                                db::draft_attachments::inline_image(conn, draft_id, &content_id)
                            })
                            .await
                            .ok()
                            .flatten();
                        responder.respond(match image {
                            // The type was read off the bytes when the image
                            // was staged; `nosniff` keeps it at that.
                            Some((mime, bytes)) => tauri::http::Response::builder()
                                .status(200)
                                .header("content-type", mime)
                                .header("x-content-type-options", "nosniff")
                                .body(bytes)
                                .unwrap_or_else(|_| not_found()),
                            None => not_found(),
                        });
                    });
                    return;
                }
            };
            tauri::async_runtime::spawn(async move {
                let file = app
                    .state::<AppState>()
                    .db
                    .read("cid_image", move |conn| {
                        db::bodies::get_attachment_by_cid(conn, message_pk, &content_id)
                    })
                    .await
                    .ok()
                    .flatten();
                let Some((path, mime)) = file.and_then(|f| Some((f.cache_path?, f.mime_type)))
                else {
                    return responder.respond(not_found());
                };
                responder.respond(match tokio::fs::read(&path).await {
                    Ok(bytes) => tauri::http::Response::builder()
                        .status(200)
                        .header(
                            "content-type",
                            mime.as_deref().unwrap_or("application/octet-stream"),
                        )
                        // The type is the sender's word. As a picture this
                        // changes nothing; opened as a page it can run nothing.
                        .header("content-security-policy", "sandbox; default-src 'none'")
                        .body(bytes)
                        .unwrap_or_else(|_| not_found()),
                    Err(_) => not_found(),
                });
            });
        })
        .on_window_event(|window, event| {
            match event {
                // Closing the main window hides it to the tray; quitting is a
                // tray-menu action. Compose windows close normally.
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    if window.label() == "main" {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                }
                // A chat window is only a view onto a chat the main window owns.
                // However it was closed — the ✕, Esc, Alt+F4 — that chat goes
                // back to being shown inline, so say so.
                tauri::WindowEvent::Destroyed => {
                    if let Some(id) = window
                        .label()
                        .strip_prefix("ai-chat-")
                        .and_then(|rest| rest.parse::<u64>().ok())
                    {
                        let app = window.app_handle();
                        let _ = app.emit("ai-chat:closed", json!({ "id": id }));
                        // The chat is going back into the app, so put the app
                        // where the user can see it — it may be in the tray.
                        show_main_window(app);
                    }
                }
                // Coming back to the app is the best warning we get that a
                // message is about to be opened — and after a wake from sleep
                // it arrives while the user is still finding their place in the
                // list. Reconnecting the body-fetch socket here means the click
                // costs a FETCH instead of a login. Free when already warm.
                tauri::WindowEvent::Focused(true) if window.label() == "main" => {
                    let app = window.app_handle().clone();
                    tauri::async_runtime::spawn(async move {
                        for handle in app.state::<AppState>().engines.lock().await.values() {
                            handle.warm_fetch();
                        }
                    });
                }
                _ => {}
            }
        })
        .setup(|app| {
            let data_dir = app.path().app_local_data_dir()?;
            std::fs::create_dir_all(&data_dir).ok();
            notify::register_aumid();
            notify::register_url_scheme();
            // Fork: a restore that has been put together takes effect here.
            let restored = backup::finish(&data_dir);
            if let backup::Finish::NotDone(e) | backup::Finish::Halfway(e) = &restored {
                append_log("skim-backup.log", &format!("cannot change over: {e}"));
            }
            if let backup::Finish::Halfway(e) = &restored {
                let text = format!(
                    "備份還沒有還原完，因為有別的程式正在使用信件資料。\n\
                     請關閉其他程式（例如 Claude）或重新開機，再打開一次，就會接著做完。\
                     信都還在，不要刪除下面的資料夾。\n\n\
                     The backup has not been restored completely: another program is using \
                     the mail. Close other programs (Claude, for example) or restart the \
                     computer, then open this again, and it goes on. Nothing is lost; do not \
                     delete the folder below.\n\n\
                     Cadangan belum selesai dipulihkan karena program lain sedang memakai \
                     data email. Tutup program lain (misalnya Claude) atau mulai ulang \
                     komputer, lalu buka lagi untuk melanjutkan. Tidak ada yang hilang; \
                     jangan hapus folder di bawah ini.\n\n{}\n{e}",
                    data_dir.display()
                );
                say_and_end(&text);
            }
            let db = match open_database(&data_dir) {
                Ok(db) => db,
                Err(e) => cannot_start(&data_dir, &e),
            };
            if let backup::Finish::NotDone(_) = &restored {
                let failed = json!({ "failed": true }).to_string();
                let _ =
                    db.with(|conn| db::queries::set_setting(conn, backup::RESTORED_KEY, &failed));
            }
            let restored = !matches!(restored, backup::Finish::Nothing);
            app.manage(AppState::new(db.clone(), data_dir.clone()));

            let locale = db
                .with(|conn| db::queries::get_setting(conn, "locale"))
                .ok()
                .flatten()
                .unwrap_or_else(|| "en".into());
            setup_tray(app.handle(), &locale)?;

            // Autostart is on by default. The registry entry is reconciled
            // with the stored preference on every launch — the uninstaller
            // removes the Run key, so a reinstall must recreate it.
            {
                use tauri_plugin_autostart::ManagerExt;
                let wanted = db
                    .with(|conn| db::queries::get_setting(conn, "autostart"))
                    .ok()
                    .flatten()
                    .is_none_or(|v| v == "1");
                let autolaunch = app.autolaunch();
                match (wanted, autolaunch.is_enabled().unwrap_or(false)) {
                    (true, false) if !autostart_taken_away(&app.package_info().name) => {
                        let _ = autolaunch.enable();
                    }
                    (false, true) => {
                        let _ = autolaunch.disable();
                    }
                    _ => {}
                }
            }

            // Fork: mail indexed before Chinese could be searched by any word.
            tauri::async_runtime::spawn(db::fts::catch_up(db.clone()));

            // Fork: a model picked from an older version of the Settings list
            // follows that list to the current model of the same tier.
            let _ = db.with(|conn| ai::anthropic::upgrade_saved_model(conn));

            // `--minimized` (autostart) keeps the window hidden in the tray —
            // except right after a self-update: the installer relaunches Skim
            // with the old process args, but the user explicitly clicked
            // "Restart" and expects the window back. `prepare_update` sets this
            // one-shot flag just before handing over to the installer.
            // Fork: "hidden" when the update installed itself while the window
            // was away — come back the same way, in the tray.
            let relaunch = db
                .with(|conn| db::queries::get_setting(conn, "update_relaunch"))
                .ok()
                .flatten()
                .unwrap_or_default();
            let update_relaunch = relaunch == "1";
            let update_hidden = relaunch == "hidden";
            if update_relaunch || update_hidden {
                let _ = db.with(|conn| {
                    db::queries::set_setting(conn, "update_relaunch", "0")?;
                    // Read once by the frontend: "updated to vX" in the sidebar.
                    db::queries::set_setting(conn, "update_installed", env!("CARGO_PKG_VERSION"))
                });
                // Closes the pair `prepare_update` opened: one file says what
                // the old build did on the way out and which build came back.
                append_log(
                    "skim-update.log",
                    &format!("relaunched into v{}", env!("CARGO_PKG_VERSION")),
                );
            }
            let minimized = std::env::args().any(|a| a == "--minimized");
            if (!minimized && !update_hidden) || update_relaunch || restored {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }

            // Cold start from a toast click: stash the target so the frontend
            // opens it once its listeners attach (via take_pending_open). The
            // running-app case goes through the single-instance handler above.
            if let Some(uri) = std::env::args().find(|a| a.starts_with(brand::URL_PREFIX)) {
                notify::handle_skim_uri(app.handle(), &uri, false);
            }

            // Resume syncing for known accounts.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<AppState>();
                // Fork: database housekeeping, before the first sync takes the
                // writer (see `db::maintenance`). Usually milliseconds; a
                // rebuild only after a large account was removed.
                let disk_free = db::maintenance::disk_free(&state.data_dir);
                match state
                    .db
                    .call(move |conn| db::maintenance::run(conn, disk_free))
                    .await
                {
                    Ok(db::maintenance::Outcome::Optimized) => {}
                    Ok(outcome) => append_log("skim-maintenance.log", &format!("{outcome:?}")),
                    Err(e) => append_log("skim-maintenance.log", &format!("failed: {e}")),
                }
                let data_dir = state.data_dir.clone();
                let dir = data_dir.clone();
                let _ = state
                    .db
                    .call(move |conn| mail::local_store::put_aside_files_of_none(conn, &dir))
                    .await;
                tokio::task::spawn_blocking(move || mail::local_store::sweep_leftovers(&data_dir));
                let data_dir = state.data_dir.clone();
                let _ = state
                    .db
                    .call(move |conn| {
                        mail::sent::retry(conn)?;
                        mail::sent::sweep(conn, &data_dir)
                    })
                    .await;
                if let Err(e) = mail::spawn_all(&handle).await {
                    tracing::error!(error = %e, "cannot list accounts on startup");
                }
            });

            // The unread badge is deliberately *not* painted from cached
            // counts here: after a day away they describe yesterday, and mail
            // read elsewhere since would flash a stale count. Each engine
            // paints it after its first inbox sync attempt (cached counts are
            // the fallback when that attempt fails), see `Engine::sync_inbox`.

            // Fork: the daily backup, if a folder for it has been picked.
            tauri::async_runtime::spawn(commands::backup::daily(app.handle().clone()));

            // Attachments opened yesterday or before.
            let opened = data_dir.join(OPENED_DIR);
            let aside = data_dir.clone();
            std::thread::spawn(move || {
                let day = std::time::Duration::from_secs(86_400);
                mail::attachment_files::sweep_opened(&opened, day);
                backup::sweep(&aside);
            });
            // A successful self-update leaves the installer behind in
            // `%TEMP%\Skim-{version}-updater-{rand}\` — the updater plugin
            // keeps that dir alive across its own process::exit and never
            // gets a chance to delete it. Sweep leftovers from past updates.
            tauri::async_runtime::spawn(async {
                let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
                    return;
                };
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_lowercase();
                    let ours = format!("{}-", brand::NAME.to_lowercase());
                    if name.starts_with(&ours) && name.contains("-updater-") {
                        let _ = std::fs::remove_dir_all(entry.path());
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::accounts::autoconfig_lookup,
            commands::accounts::google_oauth_available,
            commands::accounts::microsoft_oauth_available,
            commands::accounts::list_accounts,
            commands::accounts::add_account,
            commands::accounts::start_google_oauth,
            commands::accounts::start_microsoft_oauth,
            commands::accounts::update_account_identity,
            commands::accounts::signature_image,
            commands::accounts::set_signature_image,
            commands::accounts::update_account_server,
            commands::accounts::pop3_keep_days,
            commands::accounts::set_pop3_keep_days,
            commands::accounts::remove_account,
            commands::accounts::inbox_unread_counts,
            commands::contacts::list_contacts,
            commands::contacts::contact_phone,
            commands::contacts::save_contact,
            commands::contacts::delete_contacts,
            commands::contacts::list_contact_groups,
            commands::contacts::save_contact_group,
            commands::contacts::delete_contact_group,
            commands::contacts::import_contacts,
            commands::contacts::export_contacts,
            commands::pst::import_pst,
            commands::mcp::mcp_status,
            commands::mcp::mcp_set_enabled,
            commands::mcp::mcp_set_organize,
            commands::mcp::mcp_add_to_claude_desktop,
            commands::pst::cancel_pst_import,
            commands::pst::pst_import_status,
            commands::mail::list_folders,
            commands::mail::folder_account_id,
            commands::mail::list_threads,
            commands::mail::list_messages,
            commands::mail::list_unified_folders,
            commands::mail::list_unified_threads,
            commands::mail::list_unified_messages,
            commands::mail::folder_ref,
            commands::mail::get_thread,
            commands::mail::get_message_body,
            commands::ai::ai_translate,
            commands::mail::allow_remote_images,
            commands::mail::mark_read,
            commands::mail::set_starred,
            commands::mail::archive_messages,
            commands::mail::delete_messages,
            commands::mail::report_spam,
            commands::mail::undo_filing,
            commands::mail::move_targets,
            commands::mail::move_messages,
            commands::mail::folder_message_count,
            commands::mail::rename_folder,
            commands::mail::delete_folder,
            commands::mail::unsubscribe,
            commands::mail::save_attachment,
            commands::mail::save_attachments,
            commands::mail::trash_count,
            commands::mail::empty_trash,
            commands::mail::open_attachment,
            commands::mail::message_headers,
            commands::mail::sync_now,
            commands::mail::take_pending_open,
            commands::mail::open_thread_in_main,
            commands::compose::create_draft,
            commands::compose::get_draft,
            commands::compose::update_draft,
            commands::compose::set_draft_account,
            commands::compose::save_server_draft,
            commands::compose::edit_draft,
            commands::compose::delete_draft,
            commands::compose::get_reply_template,
            commands::compose::get_draft_quote,
            commands::compose::set_draft_quote_on,
            commands::compose::draft_quote_as_text,
            commands::compose::send_draft,
            commands::compose::undo_send,
            commands::compose::unsent_drafts,
            commands::compose::waiting_sends,
            commands::compose::stop_waiting,
            commands::compose::letters_in_no_folder,
            commands::compose::set_draft_reminder,
            commands::compose::draft_reminder,
            commands::compose::set_draft_receipt,
            commands::compose::draft_receipt,
            commands::mail::answer_receipt,
            commands::compose::due_follow_ups,
            commands::compose::dismiss_follow_up,
            commands::compose::open_compose_window,
            commands::mail::open_message_window,
            commands::mail::create_folder,
            commands::mail::export_mbox,
            commands::mail::mark_folder_read,
            commands::compose::suggest_addresses,
            commands::directory::search_directory,
            commands::directory::directory_settings,
            commands::directory::save_directory,
            commands::directory::turn_off_directory,
            commands::compose::add_draft_attachment,
            commands::compose::add_draft_inline_image,
            commands::compose::list_draft_attachments,
            commands::compose::draft_left_out,
            commands::compose::draft_pictures_size,
            commands::compose::remove_draft_attachment,
            commands::invites::rsvp_invite,
            commands::invites::open_invite_ics,
            commands::ai::ai_set_key,
            commands::ai::ai_set_custom,
            commands::ai::ai_key_status,
            commands::ai::ai_clear_key,
            commands::ai::openrouter_models,
            commands::ai::ollama_models,
            commands::ai::custom_models,
            commands::ai::ai_cancel,
            commands::ai::ai_open_link,
            commands::ai::ai_compose,
            commands::ai::ai_ask,
            commands::ai::ai_chat,
            commands::ai::ai_analyze_style,
            commands::ai::ai_recap,
            commands::ai::open_ai_window,
            commands::search::search_messages,
            commands::search::prefetch_search_bodies,
            commands::search::thread_message_ids,
            commands::search::thread_message_ids_bulk,
            commands::search::thread_messages_here,
            commands::settings::get_settings,
            commands::settings::set_setting,
            commands::settings::log_frontend_error,
            commands::settings::open_credential_manager,
            commands::settings::prepare_update,
            commands::settings::update_not_installed,
            commands::settings::update_moment,
            commands::backup::backup_status,
            commands::backup::choose_backup_folder,
            commands::backup::turn_backup_off,
            commands::backup::backup_now,
            commands::backup::stop_backup,
            commands::backup::find_backups,
            commands::backup::restore_backup,
            commands::backup::restored_from,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn open_database(data_dir: &std::path::Path) -> error::Result<db::Db> {
    let db = db::Db::open(&data_dir.join("skim.db"))?;
    // Fork addition: the address book's tables, before anything asks.
    db.with(|conn| contacts::ensure_schema(conn))?;
    if let Err(e) = db.with(|conn| db::drafts::note_interrupted(conn)) {
        tracing::warn!(error = %e, "cannot look for drafts that were left open");
    }
    Ok(db)
}

/// The mail database cannot be opened: say so and end. The app used to
/// vanish at launch without a word. The user's language is in that database,
/// so the text comes in all those spoken at the factories.
fn cannot_start(data_dir: &std::path::Path, error: &error::SkimError) -> ! {
    append_log(
        "skim-startup.log",
        &format!(
            "v{} cannot open the database (version {}): {error}",
            env!("CARGO_PKG_VERSION"),
            db::version_of(&data_dir.join("skim.db"))
                .map_or_else(|| "unknown".into(), |v| v.to_string()),
        ),
    );
    let text = format!(
        "無法開啟這台電腦上的信件資料，所以不能啟動。\n\
         請確認磁碟還有空間，重新開機後再試一次。還是不行的話，請把這個畫面給 IT，\
         不要刪除下面的資料夾，信都在裡面。\n\n\
         The mail stored on this computer cannot be opened. Make sure the disk \
         is not full, restart the computer and try again. If that does not \
         help, show this to IT. Do not delete the folder below: your mail is \
         in it.\n\n\
         Email yang tersimpan di komputer ini tidak dapat dibuka. Pastikan disk \
         tidak penuh, mulai ulang komputer, lalu coba lagi. Jika tetap tidak \
         bisa, tunjukkan layar ini ke IT. Jangan hapus folder di bawah ini: \
         semua email Anda ada di dalamnya.\n\n{}\n{error}",
        data_dir.display()
    );
    say_and_end(&text)
}

/// A message on its own, before there is a window, and then the end.
fn say_and_end(text: &str) -> ! {
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
        };
        // SAFETY: both strings outlive the call; there is no owner window.
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(text),
                &HSTRING::from(brand::NAME),
                // Started with the computer, it would come up behind the rest.
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
            );
        }
    }
    #[cfg(not(windows))]
    eprintln!("{text}");
    std::process::exit(1)
}

pub(crate) fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        // Hiding to the tray only hides the webview — no frontend code runs
        // again on the way back. Say so, so a view left stale or empty by a
        // failed load can put itself right instead of waiting for the next
        // sync pass.
        let _ = window.emit("window:shown", ());
    }
    // Hiding the window to the tray destroys its taskbar button, and Windows
    // does not restore the overlay icon when the button is recreated on show —
    // so re-apply the unread badge. A short delay lets the shell register the
    // new taskbar button before we set the overlay on it.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        badge::refresh(&app).await;
    });
}

/// Under the data directory: the copies attachments are opened as.
pub(crate) const OPENED_DIR: &str = "opened";

/// What to say when the app is quit with letters still to go out: the
/// question, and its two answers.
fn quit_question(locale: &str, letters: usize) -> (String, &'static str, &'static str) {
    let (question, stay, quit) = match locale {
        "zh-TW" => (
            "還有 {} 封信沒寄出。現在結束的話，要等下次開啟才會寄。",
            "先不要結束",
            "仍要結束",
        ),
        "zh" => (
            "还有 {} 封信没发出。现在退出的话，要等下次打开才会发。",
            "先不要退出",
            "仍要退出",
        ),
        "id" => (
            "{} email belum terkirim. Jika keluar sekarang, email baru dikirim saat aplikasi dibuka lagi.",
            "Jangan keluar dulu",
            "Tetap keluar",
        ),
        "vi" => (
            "Còn {} thư chưa gửi. Nếu thoát bây giờ, thư sẽ được gửi khi mở ứng dụng lần sau.",
            "Chưa thoát",
            "Vẫn thoát",
        ),
        _ => (
            "Messages still to be sent: {}. If you quit now, they go out the next time the app is opened.",
            "Don't quit yet",
            "Quit anyway",
        ),
    };
    (question.replace("{}", &letters.to_string()), stay, quit)
}

/// Quit from the tray. A letter that was sent off just now, or that waits for
/// the server, would stay behind without a word.
fn ask_to_quit(app: &tauri::AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    let state = app.state::<AppState>();
    let found = state.db.with(|conn| {
        let letters = db::bodies::letters_to_send(conn)?;
        Ok((letters, db::queries::get_setting(conn, "locale")?))
    });
    // Not known is no reason to hold on to the user.
    let (letters, locale) = found.unwrap_or_default();
    if letters == 0 {
        app.exit(0);
        return;
    }
    // Asked already.
    static ASKING: AtomicBool = AtomicBool::new(false);
    if ASKING.swap(true, Ordering::Relaxed) {
        return;
    }
    let (question, stay, leave) = quit_question(&locale.unwrap_or_default(), letters);
    // Closing the question is no answer: staying goes where "cancel" does.
    let buttons = MessageDialogButtons::OkCancelCustom(leave.to_string(), stay.to_string());
    let handle = app.clone();
    app.dialog()
        .message(question)
        .title(brand::NAME)
        .kind(MessageDialogKind::Warning)
        .buttons(buttons)
        .show(move |leaves| {
            ASKING.store(false, Ordering::Relaxed);
            if leaves {
                handle.exit(0);
            }
        });
}

fn tray_labels(locale: &str) -> (String, &'static str) {
    // `{}` is the app's name; the word order differs by language.
    let (open, quit) = match locale {
        "ru" => ("Открыть {}", "Выход"),
        "de" => ("{} öffnen", "Beenden"),
        "fr" => ("Ouvrir {}", "Quitter"),
        "es" => ("Abrir {}", "Salir"),
        "it" => ("Apri {}", "Esci"),
        "pl" => ("Otwórz {}", "Zakończ"),
        "sr" => ("Otvori {}", "Izlaz"),
        "zh" => ("打开 {}", "退出"),
        "zh-TW" => ("開啟 {}", "結束"),
        "id" => ("Buka {}", "Keluar"),
        "vi" => ("Mở {}", "Thoát"),
        "ja" => ("{} を開く", "終了"),
        "ko" => ("{} 열기", "종료"),
        _ => ("Open {}", "Quit"),
    };
    (open.replace("{}", brand::NAME), quit)
}

fn tray_menu(app: &tauri::AppHandle, locale: &str) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem};
    let (open_label, quit_label) = tray_labels(locale);
    let open = MenuItem::with_id(app, "open", open_label, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", quit_label, true, None::<&str>)?;
    Menu::with_items(app, &[&open, &quit])
}

/// The language was changed: so is the tray's.
pub(crate) fn relabel_tray(app: &tauri::AppHandle, locale: &str) {
    if let (Some(tray), Ok(menu)) = (app.tray_by_id("main"), tray_menu(app, locale)) {
        let _ = tray.set_menu(Some(menu));
    }
}

fn setup_tray(app: &tauri::AppHandle, locale: &str) -> tauri::Result<()> {
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let menu = tray_menu(app, locale)?;
    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().expect("bundled icon").clone())
        .tooltip(brand::NAME)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "quit" => ask_to_quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

/// What a `skim-cid` address points at.
#[derive(Debug, PartialEq)]
enum CidTarget {
    /// An inline image of a received message: `<message pk>/<content id>`.
    Message(i64, String),
    /// An image inside a draft being written: `draft/<draft id>/<content id>`.
    Draft(i64, String),
}

fn cid_target(path: &str) -> Option<CidTarget> {
    let (first, rest) = path.split_once('/')?;
    if first == "draft" {
        let (id, cid) = rest.split_once('/')?;
        return Some(CidTarget::Draft(id.parse().ok()?, urlencoding_decode(cid)));
    }
    Some(CidTarget::Message(
        first.parse().ok()?,
        urlencoding_decode(rest),
    ))
}

pub(crate) fn urlencoding_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                bytes.get(i + 1).and_then(|b| (*b as char).to_digit(16)),
                bytes.get(i + 2).and_then(|b| (*b as char).to_digit(16)),
            ) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::{cid_target, CidTarget};

    #[test]
    fn a_cid_address_names_a_message_or_a_draft() {
        assert_eq!(
            cid_target("42/logo%40corp"),
            Some(CidTarget::Message(42, "logo@corp".into()))
        );
        assert_eq!(
            cid_target("draft/7/ab12%40skim.local"),
            Some(CidTarget::Draft(7, "ab12@skim.local".into()))
        );
        // A content id may hold a slash of its own; a draft's never does, but
        // a received message's is whatever its sender wrote.
        assert_eq!(
            cid_target("42/a/b"),
            Some(CidTarget::Message(42, "a/b".into()))
        );
        for bad in [
            "",
            "42",
            "draft",
            "draft/7",
            "draft/x/y",
            "x/y",
            "drafts/7/y",
        ] {
            assert_eq!(cid_target(bad), None, "{bad}");
        }
    }
}

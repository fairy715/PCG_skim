pub mod archive;
pub mod attachment_files;
pub mod autoconfig;
pub mod dns;
pub mod export;
pub mod html_budget;
pub mod ics;
pub mod imap_client;
pub mod lang;
pub mod local_store;
pub mod mail_files;
pub mod oauth;
pub mod parse;
pub mod pop3;
pub mod pop3_client;
pub mod pst_contacts;
pub mod pst_import;
pub mod rtf;
pub mod sanitize;
pub mod sent;
pub mod sign_in;
pub mod smtp;
pub mod suspicion;
pub mod sync;
pub mod threading;
pub mod tnef;
pub mod translate;

/// Start the engine that matches the account's kind: POP3 accounts get the
/// download-only engine, local archives the offline one, everything else the
/// IMAP sync engine. Fork addition —
/// the one place that decides, so callers never look at the provider.
pub fn spawn_engine(
    app: tauri::AppHandle,
    db: crate::db::Db,
    account: crate::db::models::Account,
    data_dir: std::path::PathBuf,
) -> sync::SyncHandle {
    // Perhaps with another password.
    sign_in::forget(Some(&account.id));
    if account.provider == local_store::POP3 {
        pop3::spawn(app, db, account, data_dir)
    } else if account.provider == local_store::ARCHIVE {
        archive::spawn(app, db, account, data_dir)
    } else {
        sync::spawn(app, db, account, data_dir)
    }
}

#[cfg(test)]
mod receive_tests;
#[cfg(test)]
mod server_tests;

#[cfg(test)]
#[path = "threading_tests.rs"]
mod threading_tests;

/// Start the engine of every account: when the app starts, and again when an
/// update they were stopped for did not install.
pub async fn spawn_all(app: &tauri::AppHandle) -> crate::error::Result<()> {
    use tauri::Manager;
    let state = app.state::<crate::state::AppState>();
    let accounts = state
        .db
        .call(|conn| crate::db::accounts::list(conn))
        .await?;
    let mut engines = state.engines.lock().await;
    for account in accounts {
        let id = account.id.clone();
        let handle = spawn_engine(
            app.clone(),
            state.db.clone(),
            account,
            state.data_dir.clone(),
        );
        engines.insert(id, handle);
    }
    Ok(())
}

/// The right to run an account's queue or fetch its POP3 mail, one engine at a
/// time. When the server settings change, a new engine starts while the old
/// one may still be in the middle of something: both would send the same
/// queued message, or store the same mail twice.
pub async fn turn(account_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    use std::sync::{Arc, Mutex, OnceLock};
    type Turns = std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>;
    static TURNS: OnceLock<Mutex<Turns>> = OnceLock::new();
    let turn = {
        let mut turns = TURNS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        turns.entry(account_id.to_string()).or_default().clone()
    };
    turn.lock_owned().await
}

#[cfg(test)]
mod import_review_tests;

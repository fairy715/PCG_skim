//! The company address book (fork addition): look colleagues up while an
//! address is typed, and say where the directory is.

use crate::db::{accounts as db_accounts, models::Account};
use crate::directory::{self, Found, Person, Settings, View};
use crate::error::{Result, SkimError};
use crate::mail::sign_in::{self, Way};
use crate::secrets;
use crate::state::AppState;
use tauri::State;

/// Most people one lookup offers; the address field shows a short list.
const LIMIT: u32 = 8;

/// The password an account signs in to its directory with: one saved for the
/// directory, else the mail password (company mail and Windows sign-ins are
/// usually the same account).
fn password(account: &Account) -> Result<Option<String>> {
    if let Some(own) = secrets::get(&directory::password_key(&account.id))? {
        return Ok(Some(own));
    }
    if account.auth_kind == "password" {
        return secrets::get(&secrets::mail_key(&account.id));
    }
    Ok(None)
}

/// Held while an account's directory and its password change, and while both
/// are read: seen half-changed, a directory the user typed a password for would
/// be sent the mail password in its place.
static CHANGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn account(state: &AppState, account_id: String) -> Result<Account> {
    state
        .db
        .call(move |conn| db_accounts::get(conn, &account_id))
        .await?
        .ok_or_else(|| SkimError::other("account", "account not found"))
}

/// Colleagues matching what is being typed, from every account's directory.
/// A directory that can't be reached right now (off the company network)
/// just adds nobody.
#[tauri::command]
pub async fn search_directory(state: State<'_, AppState>, query: String) -> Result<Vec<Person>> {
    let query = query.trim().to_string();
    if query.chars().count() < 2 {
        return Ok(Vec::new());
    }
    let changing = CHANGING.lock().await;
    let directories = state
        .db
        .call(|conn| {
            let mut out = Vec::new();
            for account in db_accounts::list(conn)? {
                if let Some(settings) = directory::effective(conn, &account)? {
                    out.push((account, settings));
                }
            }
            Ok(out)
        })
        .await?
        .into_iter()
        .map(|(account, settings)| password(&account).map(|p| (account.id, settings, p)))
        .collect::<Result<Vec<_>>>()?;
    drop(changing);
    let mut people: Vec<Person> = Vec::new();
    let mut asked = std::collections::HashSet::new();
    for (id, settings, password) in directories {
        // Two mailboxes of the same company share one directory. The second is
        // asked if the first could not.
        let server = (settings.host.to_ascii_lowercase(), settings.port);
        let Some(password) = password.filter(|_| !asked.contains(&server)) else {
            continue;
        };
        // While an address is typed this is every few letters: a password that
        // is not right any more would lock the Windows account.
        if sign_in::may_try(&id, Way::Directory).is_err() {
            continue;
        }
        let found = directory::search(&settings, &password, &query, LIMIT).await;
        match sign_in::noted(&id, Way::Directory, found) {
            Ok(found) => {
                asked.insert(server);
                for p in found.people {
                    if !people.iter().any(|q| q.addr.eq_ignore_ascii_case(&p.addr)) {
                        people.push(p);
                    }
                }
            }
            Err(e) => tracing::info!(error = %e, host = %settings.host, "directory lookup failed"),
        }
    }
    people.truncate(LIMIT as usize);
    Ok(people)
}

/// An account's directory, for settings.
#[tauri::command]
pub async fn directory_settings(state: State<'_, AppState>, account_id: String) -> Result<View> {
    let account = account(&state, account_id).await?;
    let own = secrets::get(&directory::password_key(&account.id))?.is_some();
    state
        .db
        .call(move |conn| directory::view(conn, &account, own))
        .await
}

/// Point an account at a directory: sign in and look the account's own
/// address up first, so a typo is caught here rather than as an address
/// field that quietly never finds anyone. An empty `password` keeps the one
/// in use (the saved directory password, else the mail password).
#[tauri::command]
pub async fn save_directory(
    state: State<'_, AppState>,
    account_id: String,
    settings: Settings,
    password: String,
) -> Result<Found> {
    let account = account(&state, account_id).await?;
    let settings = settings.checked()?;
    let typed = (!password.is_empty()).then_some(password);
    let password = match &typed {
        Some(p) => p.clone(),
        None => {
            // The server and the password it goes to are read as one: turned
            // off in between, the directory would be sent the mail password.
            let _changing = CHANGING.lock().await;
            known_server(&state, &account, &settings).await?;
            self::password(&account)?.ok_or_else(|| {
                SkimError::other("directory_auth", "no password for the directory")
            })?
        }
    };
    let found = directory::search(&settings, &password, &account.email, LIMIT).await?;
    let _changing = CHANGING.lock().await;
    let key = directory::password_key(&account.id);
    let before = secrets::get(&key)?;
    match &typed {
        Some(p) => secrets::set(&key, p)?,
        None => known_server(&state, &account, &settings).await?,
    }
    let id = account.id.clone();
    let saved = state
        .db
        .call(move |conn| directory::save(conn, &id, &settings))
        .await;
    if let (Err(e), Some(_)) = (&saved, &typed) {
        tracing::warn!(error = %e, "cannot save the directory");
        // The new password is not for the old server.
        match before {
            Some(old) => secrets::set(&key, &old)?,
            None => secrets::delete(&key)?,
        }
    }
    saved?;
    // This one was taken.
    sign_in::noted(&account.id, Way::Directory, Ok(found))
}

/// The stored password goes only where it already went.
async fn known_server(state: &AppState, account: &Account, settings: &Settings) -> Result<()> {
    let owner = account.clone();
    let current = state
        .db
        .call(move |conn| directory::effective(conn, &owner))
        .await?;
    if current.is_some_and(|c| c.host.eq_ignore_ascii_case(&settings.host)) {
        return Ok(());
    }
    Err(SkimError::other(
        "password_needed",
        "another server: the password has to be entered again",
    ))
}

/// No directory for this account.
#[tauri::command]
pub async fn turn_off_directory(state: State<'_, AppState>, account_id: String) -> Result<()> {
    let _changing = CHANGING.lock().await;
    let key = directory::password_key(&account_id);
    // The server first: left behind without its own password, it would be
    // sent the mail password.
    state
        .db
        .call(move |conn| directory::turn_off(conn, &account_id))
        .await?;
    secrets::delete(&key)
}

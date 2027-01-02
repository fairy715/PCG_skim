use crate::db::accounts as db_accounts;
use crate::db::models::Account;
use crate::error::{Result, SkimError};
use crate::mail::{attachment_files, autoconfig, imap_client, local_store, oauth, pop3_client};
use crate::secrets;
use crate::state::AppState;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tauri_plugin_opener::OpenerExt;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddAccountInput {
    pub email: String,
    #[serde(default)]
    pub imap_user: Option<String>,
    pub display_name: Option<String>,
    pub provider: String,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: String,
}

#[tauri::command]
pub async fn autoconfig_lookup(email: String) -> Option<autoconfig::ServerPreset> {
    autoconfig::lookup_async(&email).await
}

/// Whether a provider's one-click OAuth is offered, and whether its app has
/// cleared provider-side verification. `verified` is only meaningful when
/// `available`; when false, the UI shows an honest "limited sign-in" caveat.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OauthAvailability {
    pub available: bool,
    pub verified: bool,
}

fn oauth_availability(provider: oauth::OauthProvider) -> OauthAvailability {
    let available = oauth::baked_in_config(provider).is_some();
    OauthAvailability {
        available,
        verified: available && oauth::oauth_verified(provider),
    }
}

#[tauri::command]
pub fn google_oauth_available() -> OauthAvailability {
    oauth_availability(oauth::OauthProvider::Google)
}

#[tauri::command]
pub fn microsoft_oauth_available() -> OauthAvailability {
    oauth_availability(oauth::OauthProvider::Microsoft)
}

#[tauri::command]
pub async fn list_accounts(state: State<'_, AppState>) -> Result<Vec<Account>> {
    state
        .db
        .read("list_accounts", |conn| db_accounts::list(conn))
        .await
}

/// Inbox unread count per account id — fetched when the account switcher
/// opens, so the dropdown can hint where the new mail is.
#[tauri::command]
pub async fn inbox_unread_counts(
    state: State<'_, AppState>,
) -> Result<std::collections::HashMap<String, i64>> {
    let rows = state
        .db
        .call(|conn| crate::db::queries::inbox_unread_by_account(conn))
        .await?;
    Ok(rows.into_iter().collect())
}

async fn finish_add_account(
    app: &AppHandle,
    state: &State<'_, AppState>,
    account: Account,
    secret: &str,
    again: Option<String>,
) -> Result<Account> {
    if let Some(id) = again {
        return signed_in_again(app, state, id, &account.email, secret).await;
    }
    // Refuse a mailbox that is already connected — before any secret is
    // written, so a duplicate attempt leaves the existing account untouched.
    let existing = state.db.call(|conn| db_accounts::list(conn)).await?;
    if existing
        .iter()
        .any(|a| a.email.eq_ignore_ascii_case(&account.email))
    {
        return Err(SkimError::other(
            "account_exists",
            "this account is already connected",
        ));
    }

    secrets::set(&secrets::mail_key(&account.id), secret)?;
    let acc = account.clone();
    if let Err(e) = state
        .db
        .call(move |conn| db_accounts::insert(conn, &acc))
        .await
    {
        // Nothing will ever reference this id, so don't leave its credential
        // sitting in the vault. The cleanup's own failure is not the news here.
        let _ = secrets::delete(&secrets::mail_key(&account.id));
        return Err(e);
    }

    let handle = crate::mail::spawn_engine(
        app.clone(),
        state.db.clone(),
        account.clone(),
        state.data_dir.clone(),
    );
    state
        .engines
        .lock()
        .await
        .insert(account.id.clone(), handle);
    Ok(account)
}

/// The user signed in again to a mailbox that is connected, whose sign-in had
/// run out. Everything stays, and goes on with the new one: with POP3 the
/// mail is nowhere else, and taking the account off and adding it anew would
/// be the end of it.
async fn signed_in_again(
    app: &AppHandle,
    state: &State<'_, AppState>,
    account_id: String,
    email: &str,
    secret: &str,
) -> Result<Account> {
    let id = account_id.clone();
    let account = state
        .db
        .call(move |conn| db_accounts::get(conn, &id))
        .await?
        .ok_or_else(|| SkimError::other("account", "account not found"))?;
    if account.auth_kind != "oauth" || !account.email.eq_ignore_ascii_case(email) {
        return Err(SkimError::other(
            "another_account",
            format!("signed in as {email}, which is not {}", account.email),
        ));
    }
    if let Some(handle) = state.engines.lock().await.remove(&account_id) {
        handle.stop();
    }
    // It may be storing a token of its own: that one is not to come last.
    let turn = crate::mail::turn(&account_id);
    let turn = tokio::time::timeout(std::time::Duration::from_secs(5), turn).await;
    let saved = secrets::set(&secrets::mail_key(&account_id), secret);
    drop(turn);
    let handle = crate::mail::spawn_engine(
        app.clone(),
        state.db.clone(),
        account.clone(),
        state.data_dir.clone(),
    );
    state.engines.lock().await.insert(account_id, handle);
    saved?;
    Ok(account)
}

/// Verify credentials against the IMAP server, then persist the account and
/// start syncing.
#[tauri::command]
pub async fn add_account(
    app: AppHandle,
    state: State<'_, AppState>,
    mut input: AddAccountInput,
    password: String,
) -> Result<Account> {
    // Instead of a sign-in in the browser, if one is still waited for.
    oauth::take_over();
    let creds = imap_client::Credentials::Password(password.clone());
    let imap_user = input
        .imap_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != input.email)
        .map(str::to_string);
    let user = imap_user.as_deref().unwrap_or(input.email.as_str());
    if input.provider == local_store::POP3 {
        // POP3 account (fork addition): the host/port fields carry the POP3
        // server, and the login is verified over POP3 instead.
        match pop3_client::login(&input.imap_host, input.imap_port, user, &password).await {
            Ok(mut session) => {
                session.quit().await;
            }
            // (Out of reach is not refused.)
            Err(refused) if refused.code() != "auth" => return Err(refused),
            Err(refused) => {
                // A company can have a second server for the colleagues the
                // first one does not take (PCI: `zext`, then `zint`). The
                // address cannot say which, so the sign-in finds out. When
                // that one refuses too, the first refusal is the news: it is
                // the server the form named.
                let Some(other) = crate::company::other_mail_server(&input.email, &input.imap_host)
                else {
                    return Err(refused);
                };
                let Ok(mut session) =
                    pop3_client::login(other.imap_host, other.imap_port, user, &password).await
                else {
                    return Err(refused);
                };
                session.quit().await;
                input.imap_host = other.imap_host.into();
                input.imap_port = other.imap_port;
                input.smtp_host = other.smtp_host.into();
                input.smtp_port = other.smtp_port;
                input.smtp_security = other.smtp_security.into();
            }
        }
    } else {
        let session = imap_client::login(&input.imap_host, input.imap_port, user, &creds).await?;
        drop(session); // connection verified; the sync engine opens its own
    }

    let account = Account {
        id: uuid::Uuid::new_v4().to_string(),
        email: input.email,
        imap_user,
        display_name: input.display_name,
        provider: input.provider,
        imap_host: input.imap_host,
        imap_port: input.imap_port,
        smtp_host: input.smtp_host,
        smtp_port: input.smtp_port,
        smtp_security: input.smtp_security,
        auth_kind: "password".into(),
        signature: None,
    };
    let keep = (account.provider == local_store::POP3)
        .then(|| crate::company::pop3_keep_days(&account.email))
        .flatten();
    let account = finish_add_account(&app, &state, account, &password, None).await?;
    // A company mailbox keeps mail on the server as long as IT asks. Nothing
    // downloaded yet is older than that, so the first pass deletes nothing.
    if let Some(days) = keep {
        let id = account.id.clone();
        state
            .db
            .call(move |conn| crate::mail::pop3::set_keep_days(conn, &id, Some(days)))
            .await?;
    }
    Ok(account)
}

/// Full Google OAuth flow: browser consent → tokens → account.
#[tauri::command]
pub async fn start_google_oauth(
    app: AppHandle,
    state: State<'_, AppState>,
    again: Option<String>,
) -> Result<Account> {
    let config = oauth::baked_in_config(oauth::OauthProvider::Google).ok_or_else(|| {
        SkimError::other(
            "oauth_unconfigured",
            "Google OAuth client id is not configured",
        )
    })?;

    let opener = app.clone();
    let outcome = oauth::authorize(&config, move |url| {
        opener
            .opener()
            .open_url(url, None::<&str>)
            .map_err(|e| SkimError::other("oauth", format!("cannot open browser: {e}")))
    })
    .await?;

    // Verify the token actually works for IMAP before saving anything.
    let creds = imap_client::Credentials::OauthToken(outcome.access_token.clone());
    let session = imap_client::login("imap.gmail.com", 993, &outcome.email, &creds).await?;
    drop(session);

    let preset = autoconfig::lookup(&outcome.email);
    let account = Account {
        id: uuid::Uuid::new_v4().to_string(),
        email: outcome.email.clone(),
        imap_user: None,
        display_name: outcome.display_name.clone(),
        provider: "gmail".into(),
        imap_host: "imap.gmail.com".into(),
        imap_port: 993,
        smtp_host: preset
            .as_ref()
            .map(|p| p.smtp_host.to_string())
            .unwrap_or_else(|| "smtp.gmail.com".into()),
        smtp_port: preset.as_ref().map(|p| p.smtp_port).unwrap_or(587),
        smtp_security: "starttls".into(),
        auth_kind: "oauth".into(),
        signature: None,
    };
    finish_add_account(&app, &state, account, &outcome.refresh_token, again).await
}

/// Where a Microsoft 365 mailbox is read from.
const OUTLOOK_HOST: &str = "outlook.office365.com";
const OUTLOOK_POP3_PORT: u16 = 995;

/// Full Microsoft OAuth flow (Exchange Online / Office 365): browser consent →
/// tokens → account. Both work/school and personal Microsoft accounts sign in
/// through the same button; a company address typed beforehand is limited to
/// work and school accounts (see `OauthConfig::tenant`).
///
/// The mailbox is read over IMAP unless the user picked POP3. A company
/// mailbox whose IT switched IMAP off but left POP on (a common policy) falls
/// back to POP3 by itself: the user asked for their mail, not for a protocol.
#[tauri::command]
pub async fn start_microsoft_oauth(
    app: AppHandle,
    state: State<'_, AppState>,
    login_hint: Option<String>,
    pop3: Option<bool>,
    again: Option<String>,
) -> Result<Account> {
    let mut config = oauth::baked_in_config(oauth::OauthProvider::Microsoft).ok_or_else(|| {
        SkimError::other(
            "oauth_unconfigured",
            "Microsoft OAuth client id is not configured",
        )
    })?;
    // The address typed before pressing the button: a company one is signed
    // in with work and school accounts only.
    config.login_hint = login_hint.filter(|h| h.contains('@'));

    let opener = app.clone();
    let outcome = oauth::authorize(&config, move |url| {
        opener
            .opener()
            .open_url(url, None::<&str>)
            .map_err(|e| SkimError::other("oauth", format!("cannot open browser: {e}")))
    })
    .await?;

    // A company address registered as a personal Microsoft account too: the
    // sign-in went to that account, which holds no company mail.
    if outcome.personal_microsoft && oauth::is_work_address(&outcome.email) {
        return Err(SkimError::other(
            "microsoft_personal_account",
            format!(
                "{} signed in as a personal Microsoft account, which has no company \
                 mailbox. Try again and choose “Work or school account”.",
                outcome.email
            ),
        ));
    }

    // Verify the token actually reads the mailbox before saving anything.
    let creds = imap_client::Credentials::OauthToken(outcome.access_token.clone());
    let work = oauth::is_work_address(&outcome.email);
    let use_pop3 = if pop3 == Some(true) {
        check_pop3(&outcome.email, &creds).await?;
        true
    } else {
        match imap_client::login(OUTLOOK_HOST, 993, &outcome.email, &creds).await {
            Ok(session) => {
                drop(session);
                false
            }
            // A company mailbox with IMAP off is the IT department's switch,
            // not a setting the user can reach. Try POP before saying so.
            Err(e) if e.code() == "imap_disabled" && work => {
                match check_pop3(&outcome.email, &creds).await {
                    Ok(()) => true,
                    Err(_) => {
                        return Err(SkimError::other(
                            "imap_disabled_work",
                            "Signed in, but IMAP and POP are turned off for this \
                             mailbox. Ask IT to enable one of them in the Exchange \
                             admin center.",
                        ))
                    }
                }
            }
            Err(e) => return Err(e),
        }
    };

    let (provider, port) = if use_pop3 {
        (local_store::POP3, OUTLOOK_POP3_PORT)
    } else {
        ("microsoft", 993)
    };
    let account = Account {
        id: uuid::Uuid::new_v4().to_string(),
        email: outcome.email.clone(),
        imap_user: None,
        display_name: outcome.display_name.clone(),
        provider: provider.into(),
        imap_host: OUTLOOK_HOST.into(),
        imap_port: port,
        smtp_host: "smtp.office365.com".into(),
        smtp_port: 587,
        smtp_security: "starttls".into(),
        auth_kind: "oauth".into(),
        signature: None,
    };
    finish_add_account(&app, &state, account, &outcome.refresh_token, again).await
}

/// Sign in to the Microsoft 365 POP3 server with the token and leave.
async fn check_pop3(email: &str, creds: &imap_client::Credentials) -> Result<()> {
    let mut session = pop3_client::login_with(OUTLOOK_HOST, OUTLOOK_POP3_PORT, email, creds)
        .await
        .map_err(|e| {
            if e.code() == "pop3_disabled" && oauth::is_work_address(email) {
                SkimError::other(
                    "pop3_disabled_work",
                    "Signed in, but POP is turned off for this mailbox. Ask IT to \
                     enable POP for it in the Exchange admin center.",
                )
            } else {
                e
            }
        })?;
    session.quit().await;
    Ok(())
}

/// Server settings of a password account that the user can correct after the
/// fact: a mistyped host, a port the provider moved, a new password. The
/// receiving protocol stays as it is — IMAP and POP3 keep mail in different
/// places, so switching is a new account, not an edit.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSettingsInput {
    #[serde(default)]
    pub imap_user: Option<String>,
    pub imap_host: String,
    pub imap_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_security: String,
}

/// Apply edited server settings: sign in with them first, and only when that
/// works save them and restart the account's sync with them. A failed check
/// leaves the account exactly as it was. A blank `password` keeps the stored
/// one.
#[tauri::command]
pub async fn update_account_server(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: String,
    input: ServerSettingsInput,
    password: Option<String>,
) -> Result<Account> {
    let id = account_id.clone();
    let current = state
        .db
        .call(move |conn| db_accounts::get(conn, &id))
        .await?
        .ok_or_else(|| SkimError::other("account", "account not found"))?;
    if current.auth_kind != "password" {
        return Err(SkimError::other(
            "account_not_editable",
            "this account signs in with its provider; its servers are fixed",
        ));
    }
    let new_password = password.filter(|p| !p.is_empty());
    // The stored password goes only where it already went. Anywhere else has
    // to be told it anew: a script that got into the window could otherwise
    // name a server of its own and be sent it. (As with the AI key.)
    let moved = |old: &str, new: &str| !old.eq_ignore_ascii_case(new.trim());
    if new_password.is_none()
        && (moved(&current.imap_host, &input.imap_host)
            || moved(&current.smtp_host, &input.smtp_host))
    {
        return Err(SkimError::other(
            "password_needed",
            "another server: the password has to be entered again",
        ));
    }
    let secret = match &new_password {
        Some(p) => p.clone(),
        None => secrets::get(&secrets::mail_key(&account_id))?
            .ok_or_else(|| SkimError::other("auth", "no stored credentials for this account"))?,
    };

    let mut updated = current.clone();
    updated.imap_user = input
        .imap_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != current.email)
        .map(str::to_string);
    updated.imap_host = input.imap_host.trim().to_string();
    updated.imap_port = input.imap_port;
    updated.smtp_host = input.smtp_host.trim().to_string();
    updated.smtp_port = input.smtp_port;
    updated.smtp_security = input.smtp_security;
    if updated.imap_host.is_empty() || updated.smtp_host.is_empty() {
        return Err(SkimError::other("account", "server address is empty"));
    }

    // Same check as adding the account: the receiving side must sign in.
    if updated.provider == local_store::POP3 {
        let mut session = pop3_client::login(
            &updated.imap_host,
            updated.imap_port,
            updated.login_user(),
            &secret,
        )
        .await?;
        session.quit().await;
    } else {
        let creds = imap_client::Credentials::Password(secret.clone());
        let session = imap_client::login(
            &updated.imap_host,
            updated.imap_port,
            updated.login_user(),
            &creds,
        )
        .await?;
        drop(session);
    }

    // Verified: swap the running engine for one on the new settings.
    if let Some(handle) = state.engines.lock().await.remove(&account_id) {
        handle.stop();
    }
    // What the old engine still writes down is about the old server. It lets
    // go at once, unless a letter is going out right now.
    let turn = crate::mail::turn(&account_id);
    let turn = tokio::time::timeout(std::time::Duration::from_secs(5), turn).await;
    let key = secrets::mail_key(&account_id);
    let old_password = secrets::get(&key).ok().flatten();
    let saved = match new_password
        .as_ref()
        .map_or(Ok(()), |p| secrets::set(&key, p))
    {
        Ok(()) => {
            let row = updated.clone();
            state
                .db
                .call(move |conn| db_accounts::update_servers(conn, &row))
                .await
        }
        Err(e) => Err(e),
    };
    // The new password is not for the old server.
    if let (Err(_), Some(_), Some(old)) = (&saved, &new_password, &old_password) {
        let _ = secrets::set(&key, old);
    }
    drop(turn);
    // A failed write leaves the old row, so the engine comes back on it.
    let running = if saved.is_ok() {
        updated.clone()
    } else {
        current
    };
    let handle = crate::mail::spawn_engine(
        app.clone(),
        state.db.clone(),
        running,
        state.data_dir.clone(),
    );
    state
        .engines
        .lock()
        .await
        .insert(account_id.clone(), handle);
    saved?;
    Ok(updated)
}

/// The two identity fields the user owns: the name recipients see on the From
/// header, and the sign-off appended to mail written from this mailbox.
///
/// Blank clears the field (see `db_accounts::update_identity`), which is the
/// honest way to opt back out of both. The running sync engine re-reads the row
/// before every queued op, so the next message sent uses this without a restart.
#[tauri::command]
pub async fn update_account_identity(
    state: State<'_, AppState>,
    account_id: String,
    display_name: Option<String>,
    signature: Option<String>,
) -> Result<Account> {
    state
        .db
        .call(move |conn| {
            db_accounts::update_identity(
                conn,
                &account_id,
                display_name.as_deref(),
                signature.as_deref(),
            )?;
            db_accounts::get(conn, &account_id)
        })
        .await?
        .ok_or_else(|| SkimError::other("account", "account not found"))
}

/// The largest picture a signature takes. It goes out with every message, and
/// the settings page scales a logo down to a few dozen kilobytes first; this
/// only stops something that was not.
const MAX_SIGNATURE_IMAGE_BYTES: usize = 512 * 1024;

fn image_data_url(mime_type: &str, data: &[u8]) -> String {
    use base64::Engine;
    format!(
        "data:{mime_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(data)
    )
}

/// The picture under an account's signature, for the settings page to show
/// (fork addition).
#[tauri::command]
pub async fn signature_image(
    state: State<'_, AppState>,
    account_id: String,
) -> Result<Option<String>> {
    let image = state
        .db
        .call(move |conn| db_accounts::signature_image(conn, &account_id))
        .await?;
    Ok(image.map(|(mime_type, data)| image_data_url(&mime_type, &data)))
}

/// Put a picture under an account's signature, or take it away (`None`).
/// What kind it is comes from the bytes, and only what every mail program
/// shows is taken. Returns it as it is now shown.
#[tauri::command]
pub async fn set_signature_image(
    state: State<'_, AppState>,
    account_id: String,
    data: Option<Vec<u8>>,
) -> Result<Option<String>> {
    let Some(data) = data else {
        state
            .db
            .call(move |conn| db_accounts::clear_signature_image(conn, &account_id))
            .await?;
        return Ok(None);
    };
    if data.len() > MAX_SIGNATURE_IMAGE_BYTES {
        return Err(SkimError::other("account", "image too large"));
    }
    let Some(mime_type) = crate::db::draft_attachments::image_type(&data) else {
        return Err(SkimError::other("account", "not an image"));
    };
    let shown = image_data_url(mime_type, &data);
    state
        .db
        .call(move |conn| db_accounts::set_signature_image(conn, &account_id, mime_type, &data))
        .await?;
    Ok(Some(shown))
}

#[tauri::command]
pub async fn remove_account(
    app: AppHandle,
    state: State<'_, AppState>,
    account_id: String,
) -> Result<()> {
    if let Some(handle) = state.engines.lock().await.remove(&account_id) {
        handle.stop();
    }
    let id = account_id.clone();
    let data_dir = state.data_dir.clone();
    let removed = state
        .db
        .call(move |conn| {
            let copies = crate::mail::sent::copies_of(conn, &id)?;
            local_store::delete_account(conn, &data_dir, &id)?;
            copies
                .iter()
                .for_each(|copy| crate::mail::sent::remove(copy));
            Ok(())
        })
        .await;
    if let Err(e) = removed {
        // It is still there, and goes on.
        crate::mail::spawn_all(&app).await?;
        return Err(e);
    }
    // Last: Windows may refuse, and an account without its password would be
    // neither here nor there.
    for key in [
        secrets::mail_key(&account_id),
        crate::directory::password_key(&account_id),
    ] {
        if let Err(e) = secrets::delete(&key) {
            crate::append_log("skim-ops.log", &format!("cannot remove a password: {e}"));
        }
    }
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        local_store::sweep_leftovers(&data_dir);
        // What a restore set aside has this account's mail in it too.
        crate::backup::forget(&data_dir, i64::MAX);
        let opened = data_dir.join(crate::OPENED_DIR);
        attachment_files::sweep_opened(&opened, std::time::Duration::ZERO);
    });
    Ok(())
}

/// How many days a POP3 account keeps downloaded mail on the server; `None`
/// keeps it there for good (fork addition).
#[tauri::command]
pub async fn pop3_keep_days(state: State<'_, AppState>, account_id: String) -> Result<Option<u32>> {
    state
        .db
        .call(move |conn| crate::mail::pop3::keep_days(conn, &account_id))
        .await
}

/// Choose how long a POP3 account leaves downloaded mail on the server, so a
/// mailbox with a quota doesn't fill up. Mail on this computer is never
/// touched. `None` keeps server mail for good.
#[tauri::command]
pub async fn set_pop3_keep_days(
    state: State<'_, AppState>,
    account_id: String,
    days: Option<u32>,
) -> Result<()> {
    // 0: not kept at all — gone from the server once safely downloaded.
    if days.is_some_and(|d| d > 3650) {
        return Err(SkimError::other("settings", "keep days must be 0 to 3650"));
    }
    state
        .db
        .call(move |conn| crate::mail::pop3::set_keep_days(conn, &account_id, days))
        .await
}

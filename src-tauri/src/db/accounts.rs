use super::models::Account;
use rusqlite::{params, Connection, OptionalExtension};

fn row_to_account(r: &rusqlite::Row) -> rusqlite::Result<Account> {
    Ok(Account {
        id: r.get(0)?,
        email: r.get(1)?,
        imap_user: r.get(2)?,
        display_name: r.get(3)?,
        provider: r.get(4)?,
        imap_host: r.get(5)?,
        imap_port: r.get::<_, i64>(6)? as u16,
        smtp_host: r.get(7)?,
        smtp_port: r.get::<_, i64>(8)? as u16,
        smtp_security: r.get(9)?,
        auth_kind: r.get(10)?,
        signature: r.get(11)?,
    })
}

const COLS: &str = "id, email, imap_user, display_name, provider, imap_host, imap_port, smtp_host, smtp_port, smtp_security, auth_kind, signature";

pub fn insert(conn: &Connection, a: &Account) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO accounts (id, email, imap_user, display_name, provider, imap_host, imap_port,
                               smtp_host, smtp_port, smtp_security, auth_kind, signature,
                               created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, unixepoch())",
        params![
            a.id,
            a.email,
            a.imap_user,
            a.display_name,
            a.provider,
            a.imap_host,
            a.imap_port,
            a.smtp_host,
            a.smtp_port,
            a.smtp_security,
            a.auth_kind,
            a.signature,
        ],
    )?;
    Ok(())
}

pub fn list(conn: &Connection) -> rusqlite::Result<Vec<Account>> {
    let mut stmt =
        conn.prepare_cached(&format!("SELECT {COLS} FROM accounts ORDER BY created_at"))?;
    let rows = stmt
        .query_map([], row_to_account)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn get(conn: &Connection, id: &str) -> rusqlite::Result<Option<Account>> {
    conn.query_row(
        &format!("SELECT {COLS} FROM accounts WHERE id = ?1"),
        params![id],
        row_to_account,
    )
    .optional()
}

/// Marks this account's name as settled: either the sync engine has already
/// taken its one guess from Sent mail, or the user has edited the field by
/// hand. Either way the guess never runs again — a name the user deliberately
/// cleared reappearing on the next sync would be the app arguing with them.
fn settled_key(account_id: &str) -> String {
    format!("identity_settled_{account_id}")
}

pub fn identity_settled(conn: &Connection, account_id: &str) -> rusqlite::Result<bool> {
    Ok(super::queries::get_setting(conn, &settled_key(account_id))?.is_some())
}

pub fn mark_identity_settled(conn: &Connection, account_id: &str) -> rusqlite::Result<()> {
    super::queries::set_setting(conn, &settled_key(account_id), "1")
}

/// Adopt a name learned from the mailbox's own sent mail. Touches nothing else
/// — a signature the user has already written is not ours to overwrite — and
/// settles the field so the guess is never made twice.
///
/// The settle check and the write happen together, on one connection, because
/// scanning Sent takes long enough for the user to have opened Settings and
/// typed (or cleared) a name in the meantime. Whoever they are, they win:
/// `false` means the guess was dropped and nothing was written.
pub fn adopt_display_name(conn: &Connection, id: &str, name: &str) -> rusqlite::Result<bool> {
    if identity_settled(conn, id)? {
        return Ok(false);
    }
    let wrote = conn.execute(
        "UPDATE accounts SET display_name = ?2 WHERE id = ?1 AND display_name IS NULL",
        params![id, name],
    )?;
    // Settled either way: a name that arrived while we scanned is still a name,
    // and re-guessing over it later would be the same mistake one sweep later.
    mark_identity_settled(conn, id)?;
    Ok(wrote > 0)
}

/// The two fields the user owns. Server settings stay insert-once — changing a
/// host mid-flight would strand the running sync engine and the stored secret.
///
/// Blank input is stored as NULL, so every caller downstream only has to ask
/// whether the value is there, never whether it is there but empty.
/// The server half of an account: where it reads and sends mail, and as whom.
pub fn update_servers(conn: &Connection, a: &Account) -> rusqlite::Result<()> {
    if a.provider == crate::mail::local_store::POP3 {
        // Another mailbox numbers its messages its own way: one that happens to
        // have a known id would pass for downloaded, and in time be removed.
        // The same one under a new address has them all, though, and would be
        // downloaded again with what the user has deleted since. Which of the
        // two it is shows when the next pass lists it.
        if let Some(old) = get(conn, &a.id)? {
            let name = |a: &Account| {
                let user = a.login_user().to_lowercase();
                let user = user.rsplit('\\').next().unwrap_or_default().to_string();
                user.split('@').next().unwrap_or_default().to_string()
            };
            if name(&old) != name(a) {
                crate::mail::pop3::forget_maildrop(conn, &a.id)?;
            } else if !old.imap_host.eq_ignore_ascii_case(&a.imap_host)
                || old.login_user() != a.login_user()
            {
                let key = crate::mail::pop3::moved_key(&a.id);
                crate::db::queries::set_setting(conn, &key, "1")?;
            }
        }
    }
    conn.execute(
        "UPDATE accounts SET imap_user = ?2, imap_host = ?3, imap_port = ?4,
                             smtp_host = ?5, smtp_port = ?6, smtp_security = ?7
         WHERE id = ?1",
        params![
            a.id,
            a.imap_user,
            a.imap_host,
            a.imap_port,
            a.smtp_host,
            a.smtp_port,
            a.smtp_security,
        ],
    )?;
    Ok(())
}

pub fn update_identity(
    conn: &Connection,
    id: &str,
    display_name: Option<&str>,
    signature: Option<&str>,
) -> rusqlite::Result<()> {
    fn clean(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|s| !s.is_empty())
    }
    let name = clean(display_name);
    // Settings saves both fields on one blur, so a save is not by itself an
    // answer about the name: someone writing only a signature left the name box
    // empty because we hadn't guessed yet, not to refuse a name. Settle when the
    // name was actually decided — typed, or cleared after having been there.
    let had_name = get(conn, id)?.and_then(|a| a.display_name).is_some();
    conn.execute(
        "UPDATE accounts SET display_name = ?2, signature = ?3 WHERE id = ?1",
        params![id, name, clean(signature)],
    )?;
    if name.is_some() || had_name {
        mark_identity_settled(conn, id)?;
    }
    Ok(())
}

/// The picture under this account's signature, as `(MIME type, bytes)`
/// (fork addition).
pub fn signature_image(conn: &Connection, id: &str) -> rusqlite::Result<Option<(String, Vec<u8>)>> {
    conn.query_row(
        "SELECT mime_type, data FROM signature_images WHERE account_id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Put a picture under this account's signature, in place of any there was.
pub fn set_signature_image(
    conn: &Connection,
    id: &str,
    mime_type: &str,
    data: &[u8],
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO signature_images (account_id, mime_type, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id) DO UPDATE SET mime_type = excluded.mime_type, data = excluded.data",
        params![id, mime_type, data],
    )?;
    Ok(())
}

pub fn clear_signature_image(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM signature_images WHERE account_id = ?1",
        params![id],
    )?;
    Ok(())
}

pub fn delete(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    // FTS rows are contentless and don't cascade — clear them first.
    conn.execute(
        "DELETE FROM messages_fts WHERE rowid IN
           (SELECT id FROM messages WHERE account_id = ?1)",
        params![id],
    )?;
    conn.execute("DELETE FROM accounts WHERE id = ?1", params![id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::db::Db;

    fn seed(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('acc1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
            [],
        )?;
        Ok(())
    }

    #[test]
    fn editing_servers_leaves_identity_and_sign_in_kind_alone() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            super::update_identity(conn, "acc1", Some("Jane"), Some("Jane, Acme"))?;
            let mut a = super::get(conn, "acc1")?.expect("account");
            a.imap_host = "mail.example.com".into();
            a.imap_port = 143;
            a.imap_user = Some("jane".into());
            a.smtp_host = "out.example.com".into();
            a.smtp_port = 465;
            a.smtp_security = "tls".into();
            // Fields the edit must not reach, even when the struct carries them.
            a.provider = "pop3".into();
            a.display_name = Some("Someone".into());
            super::update_servers(conn, &a)?;

            let b = super::get(conn, "acc1")?.expect("account");
            assert_eq!(b.imap_host, "mail.example.com");
            assert_eq!(b.imap_port, 143);
            assert_eq!(b.imap_user.as_deref(), Some("jane"));
            assert_eq!(b.smtp_host, "out.example.com");
            assert_eq!(b.smtp_port, 465);
            assert_eq!(b.smtp_security, "tls");
            assert_eq!(b.provider, "custom");
            assert_eq!(b.display_name.as_deref(), Some("Jane"));
            assert_eq!(b.signature.as_deref(), Some("Jane, Acme"));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn adopting_a_name_leaves_the_signature_alone() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            super::update_identity(conn, "acc1", None, Some("Jane, Acme"))?;
            super::adopt_display_name(conn, "acc1", "Jane Doe")?;

            let a = super::get(conn, "acc1")?.expect("account");
            assert_eq!(a.display_name.as_deref(), Some("Jane Doe"));
            // The sign-off is the user's; a guess about the name must not eat it.
            assert_eq!(a.signature.as_deref(), Some("Jane, Acme"));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_cleared_name_is_never_guessed_again() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            assert!(!super::identity_settled(conn, "acc1")?);

            // Clearing a name that was there is a decision, not an absence of one.
            super::update_identity(conn, "acc1", Some("Jane Doe"), None)?;
            super::update_identity(conn, "acc1", Some("  "), None)?;
            let a = super::get(conn, "acc1")?.expect("account");
            assert_eq!(a.display_name, None);
            assert!(super::identity_settled(conn, "acc1")?);
            assert!(!super::adopt_display_name(conn, "acc1", "Jane Doe")?);
            Ok(())
        })
        .unwrap();
    }

    /// Settings saves name and signature on one blur. Writing only a signature
    /// before the mailbox has ever been scanned must not read as "I want no
    /// name" — that would be #43 all over again, silently.
    #[test]
    fn writing_only_a_signature_still_allows_the_guess() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            super::update_identity(conn, "acc1", Some(""), Some("Jane, Acme"))?;
            assert!(!super::identity_settled(conn, "acc1")?);
            assert!(super::adopt_display_name(conn, "acc1", "Jane Doe")?);
            let a = super::get(conn, "acc1")?.expect("account");
            assert_eq!(a.display_name.as_deref(), Some("Jane Doe"));
            assert_eq!(a.signature.as_deref(), Some("Jane, Acme"));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn one_guess_per_mailbox_ever() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            assert!(super::adopt_display_name(conn, "acc1", "Jane Doe")?);
            assert!(super::identity_settled(conn, "acc1")?);
            // A second sweep must not re-guess over the first answer.
            assert!(!super::adopt_display_name(conn, "acc1", "Someone Else")?);
            assert_eq!(
                super::get(conn, "acc1")?
                    .expect("account")
                    .display_name
                    .as_deref(),
                Some("Jane Doe")
            );
            Ok(())
        })
        .unwrap();
    }

    /// Scanning Sent is slow enough that the user can answer first. Whatever
    /// they chose — a name of their own, or none at all — outranks the guess.
    #[test]
    fn a_name_chosen_while_the_scan_ran_wins() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            super::update_identity(conn, "acc1", Some("J. Doe"), None)?;
            assert!(!super::adopt_display_name(conn, "acc1", "Jane Doe")?);
            assert_eq!(
                super::get(conn, "acc1")?
                    .expect("account")
                    .display_name
                    .as_deref(),
                Some("J. Doe")
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn blank_identity_fields_are_stored_as_absent() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            super::update_identity(conn, "acc1", Some(""), Some("   "))?;
            let a = super::get(conn, "acc1")?.expect("account");
            assert_eq!(a.display_name, None);
            assert_eq!(a.signature, None);
            // …and surrounding whitespace never reaches the wire.
            super::update_identity(conn, "acc1", Some("  Jane  "), None)?;
            assert_eq!(
                super::get(conn, "acc1")?
                    .expect("account")
                    .display_name
                    .as_deref(),
                Some("Jane")
            );
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_distinct_login_is_stored() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            seed(conn)?;
            let a = super::get(conn, "acc1")?.expect("account");
            assert_eq!(a.imap_user, None);
            assert_eq!(a.login_user(), "me@example.com");

            super::insert(
                conn,
                &super::Account {
                    id: "acc2".into(),
                    email: "other@example.com".into(),
                    imap_user: Some("other".into()),
                    display_name: None,
                    provider: "custom".into(),
                    imap_host: "imap.example.com".into(),
                    imap_port: 993,
                    smtp_host: "smtp.example.com".into(),
                    smtp_port: 587,
                    smtp_security: "starttls".into(),
                    auth_kind: "password".into(),
                    signature: None,
                },
            )?;
            let got = super::get(conn, "acc2")?.expect("account");
            assert_eq!(got.imap_user.as_deref(), Some("other"));
            assert_eq!(got.login_user(), "other");
            Ok(())
        })
        .unwrap();
    }
}

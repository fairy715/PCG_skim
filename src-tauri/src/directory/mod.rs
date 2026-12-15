//! The company address book (fork addition).
//!
//! Colleagues who have never written to you are still a name away: while an
//! address is being typed, the company directory (LDAP, usually Active
//! Directory's global catalog) is asked for people matching it. Company
//! addresses find their directory by themselves ([`crate::company`]); any
//! other account can be pointed at one in settings.

pub mod ldap;

use crate::company;
use crate::db::models::Account;
use crate::error::{Result, SkimError};
use ldap::{Conn, Filter, Scope};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

pub fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS directory_settings (
           account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
           host       TEXT NOT NULL,
           port       INTEGER NOT NULL,
           bind_user  TEXT NOT NULL,
           -- 1: the user turned the directory off for this account.
           off        INTEGER NOT NULL DEFAULT 0
         );",
    )
}

/// Where the directory is and who signs in to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub host: String,
    pub port: u16,
    /// A DN, or `DOMAIN\user` for Active Directory.
    pub bind_user: String,
}

impl Settings {
    pub fn checked(self) -> Result<Self> {
        let host = self.host.trim().to_string();
        let bind_user = self.bind_user.trim().to_string();
        if host.is_empty() || host.contains(char::is_whitespace) || self.port == 0 {
            return Err(SkimError::other(
                "directory_settings",
                "enter the directory server",
            ));
        }
        if bind_user.is_empty() {
            return Err(SkimError::other(
                "directory_settings",
                "enter the sign-in name",
            ));
        }
        Ok(Self {
            host,
            port: self.port,
            bind_user,
        })
    }
}

/// The settings screen's view of one account's directory.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    /// `None`: no directory (none known for this address, or turned off).
    pub settings: Option<Settings>,
    /// The settings came from what this build knows about the company.
    pub preset: bool,
    /// A directory password of its own is saved; otherwise the mail
    /// password is used.
    pub own_password: bool,
}

/// Credential Manager key of an account's own directory password.
pub fn password_key(account_id: &str) -> String {
    format!("directory:{account_id}")
}

/// What the user saved: the settings, and whether they turned it off.
fn stored(conn: &Connection, account_id: &str) -> rusqlite::Result<Option<(Settings, bool)>> {
    ensure_schema(conn)?;
    conn.query_row(
        "SELECT host, port, bind_user, off FROM directory_settings WHERE account_id = ?1",
        params![account_id],
        |r| {
            Ok((
                Settings {
                    host: r.get(0)?,
                    port: r.get(1)?,
                    bind_user: r.get(2)?,
                },
                r.get::<_, bool>(3)?,
            ))
        },
    )
    .optional()
}

fn preset(account: &Account) -> Option<Settings> {
    company::directory(&account.email).map(|(host, port, bind_user)| Settings {
        host: host.to_string(),
        port,
        bind_user,
    })
}

/// The directory an account uses: what the user saved, else the company's.
pub fn effective(conn: &Connection, account: &Account) -> rusqlite::Result<Option<Settings>> {
    Ok(match stored(conn, &account.id)? {
        Some((_, true)) => None,
        Some((settings, false)) => Some(settings),
        None => preset(account),
    })
}

pub fn view(conn: &Connection, account: &Account, own_password: bool) -> rusqlite::Result<View> {
    let saved = stored(conn, &account.id)?;
    let settings = effective(conn, account)?;
    Ok(View {
        preset: saved.is_none() && settings.is_some(),
        settings,
        own_password,
    })
}

pub fn save(conn: &Connection, account_id: &str, settings: &Settings) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO directory_settings (account_id, host, port, bind_user, off)
         VALUES (?1, ?2, ?3, ?4, 0)
         ON CONFLICT(account_id) DO UPDATE SET
           host = excluded.host, port = excluded.port,
           bind_user = excluded.bind_user, off = 0",
        params![account_id, settings.host, settings.port, settings.bind_user],
    )?;
    Ok(())
}

/// No directory for this account, not even the company's.
pub fn turn_off(conn: &Connection, account_id: &str) -> rusqlite::Result<()> {
    ensure_schema(conn)?;
    conn.execute(
        "INSERT INTO directory_settings (account_id, host, port, bind_user, off)
         VALUES (?1, '', 0, '', 1)
         ON CONFLICT(account_id) DO UPDATE SET off = 1",
        params![account_id],
    )?;
    Ok(())
}

/// A colleague the directory found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    pub name: Option<String>,
    pub addr: String,
    /// Department and job title, to tell two people of the same name apart.
    pub detail: Option<String>,
}

const ATTRS: &[&str] = &["displayName", "cn", "mail", "department", "title"];

/// People whose name, account or address starts with what was typed.
/// Active Directory's `anr` (ambiguous name resolution) also matches a first
/// name, a surname or "first last" the way Outlook's address book does;
/// other servers ignore it and go by the prefixes.
pub fn filter_for(query: &str) -> Filter {
    let q = query.trim().to_string();
    let prefix = |attr: &str| Filter::Prefix(attr.into(), q.clone());
    Filter::And(vec![
        Filter::Present("mail".into()),
        Filter::Or(vec![
            Filter::Equal("anr".into(), q.clone()),
            prefix("displayName"),
            prefix("cn"),
            prefix("givenName"),
            prefix("sn"),
            prefix("mail"),
        ]),
    ])
}

/// What the entries say, one person per address, in the order found.
pub fn people(entries: &[ldap::Entry]) -> Vec<Person> {
    let mut seen = std::collections::HashSet::new();
    entries
        .iter()
        .filter_map(|e| {
            let addr = e.first("mail")?.trim().to_string();
            if !crate::contacts::valid_email(&addr) || !seen.insert(addr.to_lowercase()) {
                return None;
            }
            let name = e
                .first("displayName")
                .or_else(|| e.first("cn"))
                .map(|n| n.trim().to_string())
                .filter(|n| !n.eq_ignore_ascii_case(&addr));
            let detail: Vec<&str> = [e.first("department"), e.first("title")]
                .into_iter()
                .flatten()
                .map(str::trim)
                .collect();
            Some(Person {
                name,
                addr,
                detail: (!detail.is_empty()).then(|| detail.join(" · ")),
            })
        })
        .collect()
}

/// Where searches start, per server, once found out.
fn bases() -> &'static Mutex<HashMap<String, String>> {
    static BASES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    BASES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_global_catalog(port: u16) -> bool {
    matches!(port, 3268 | 3269)
}

/// Where to search from, read off the server's root entry. A global catalog
/// searched from the empty base covers the whole forest, every company in
/// it; anything else is searched from its own naming context.
async fn find_base(conn: &mut Conn, port: u16) -> Result<String> {
    let (entries, _) = conn
        .search(
            "",
            Scope::Base,
            &Filter::Present("objectClass".into()),
            &[
                "defaultNamingContext",
                "namingContexts",
                "rootDomainNamingContext",
            ],
            1,
        )
        .await?;
    let root = entries.first().cloned().unwrap_or_default();
    let active_directory = root.first("rootDomainNamingContext").is_some();
    if active_directory && is_global_catalog(port) {
        return Ok(String::new());
    }
    Ok(root
        .first("defaultNamingContext")
        .or_else(|| root.all("namingContexts").first().map(String::as_str))
        .unwrap_or_default()
        .to_string())
}

/// Answers that still found people.
fn usable(code: i64) -> bool {
    matches!(
        code,
        ldap::SUCCESS | ldap::SIZE_LIMIT_EXCEEDED | ldap::TIME_LIMIT_EXCEEDED
    )
}

fn refused(outcome: &ldap::Outcome) -> SkimError {
    SkimError::other(
        "directory",
        format!(
            "the directory refused the search ({}): {}",
            outcome.code, outcome.message
        ),
    )
}

/// What a sign-in and search told us.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Found {
    pub people: Vec<Person>,
    /// The connection was encrypted.
    pub encrypted: bool,
}

/// Sign in to the directory and look for people matching `query`.
pub async fn search(settings: &Settings, password: &str, query: &str, limit: u32) -> Result<Found> {
    let mut conn = Conn::open(&settings.host, settings.port).await?;
    let encrypted = conn.encrypted();
    let result = search_on(&mut conn, settings, password, &filter_for(query), limit).await;
    conn.close().await;
    Ok(Found {
        people: people(&result?),
        encrypted,
    })
}

async fn search_on(
    conn: &mut Conn,
    settings: &Settings,
    password: &str,
    filter: &Filter,
    limit: u32,
) -> Result<Vec<ldap::Entry>> {
    conn.bind(&settings.bind_user, password).await?;
    let key = format!("{}:{}", settings.host.to_ascii_lowercase(), settings.port);
    let known = bases().lock().ok().and_then(|b| b.get(&key).cloned());
    let base = match known {
        Some(base) => base,
        None => {
            let base = find_base(conn, settings.port).await?;
            if let Ok(mut b) = bases().lock() {
                b.insert(key.clone(), base.clone());
            }
            base
        }
    };
    let (entries, outcome) = conn
        .search(&base, Scope::Subtree, filter, ATTRS, limit)
        .await?;
    if usable(outcome.code) {
        return Ok(entries);
    }
    // A forest-wide search the server won't do: fall back to its own domain.
    if base.is_empty()
        && matches!(
            outcome.code,
            ldap::NO_SUCH_OBJECT | ldap::OPERATIONS_ERROR | ldap::REFERRAL
        )
    {
        let (root, _) = conn
            .search(
                "",
                Scope::Base,
                &Filter::Present("objectClass".into()),
                &["defaultNamingContext", "rootDomainNamingContext"],
                1,
            )
            .await?;
        let own = root
            .first()
            .and_then(|r| {
                r.first("rootDomainNamingContext")
                    .or_else(|| r.first("defaultNamingContext"))
            })
            .unwrap_or_default()
            .to_string();
        if !own.is_empty() {
            let (entries, outcome) = conn
                .search(&own, Scope::Subtree, filter, ATTRS, limit)
                .await?;
            if usable(outcome.code) {
                if let Ok(mut b) = bases().lock() {
                    b.insert(key, own);
                }
                return Ok(entries);
            }
            return Err(refused(&outcome));
        }
    }
    Err(refused(&outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{accounts as db_accounts, Db};

    fn entry(attrs: &[(&str, &str)]) -> ldap::Entry {
        ldap::Entry {
            dn: "cn=x".into(),
            attrs: attrs
                .iter()
                .map(|(k, v)| (k.to_string(), vec![v.to_string()]))
                .collect(),
        }
    }

    #[test]
    fn people_carry_a_name_an_address_and_what_tells_them_apart() {
        let found = people(&[
            entry(&[
                ("displayName", "江 Andy Chiang"),
                ("mail", "andy.chiang@pouchen.com"),
                ("department", "IT"),
                ("title", "Manager"),
            ]),
            entry(&[("cn", "Budi"), ("mail", "budi@pci.co.id")]),
            entry(&[
                ("mail", "room@pci.co.id"),
                ("displayName", "room@pci.co.id"),
            ]),
        ]);
        assert_eq!(
            found,
            vec![
                Person {
                    name: Some("江 Andy Chiang".into()),
                    addr: "andy.chiang@pouchen.com".into(),
                    detail: Some("IT · Manager".into()),
                },
                Person {
                    name: Some("Budi".into()),
                    addr: "budi@pci.co.id".into(),
                    detail: None,
                },
                Person {
                    name: None,
                    addr: "room@pci.co.id".into(),
                    detail: None,
                },
            ]
        );
    }

    #[test]
    fn entries_without_a_real_address_or_repeating_one_are_left_out() {
        let found = people(&[
            entry(&[("cn", "No mail")]),
            entry(&[("cn", "Bad"), ("mail", "not an address")]),
            entry(&[("cn", "A"), ("mail", "a@x.test")]),
            entry(&[("cn", "A again"), ("mail", "A@X.test")]),
        ]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].addr, "a@x.test");
    }

    #[test]
    fn the_filter_wants_an_address_and_a_match_on_any_name() {
        let Filter::And(parts) = filter_for("  andy ") else {
            panic!("and")
        };
        assert_eq!(parts[0], Filter::Present("mail".into()));
        let Filter::Or(names) = &parts[1] else {
            panic!("or")
        };
        assert!(names.contains(&Filter::Equal("anr".into(), "andy".into())));
        assert!(names.contains(&Filter::Prefix("displayName".into(), "andy".into())));
        assert!(names.contains(&Filter::Prefix("mail".into(), "andy".into())));
    }

    fn account(email: &str) -> Account {
        Account {
            id: "acc".into(),
            email: email.into(),
            imap_user: None,
            display_name: None,
            provider: "pop3".into(),
            imap_host: "h".into(),
            imap_port: 995,
            smtp_host: "h".into(),
            smtp_port: 587,
            smtp_security: "starttls".into(),
            auth_kind: "password".into(),
            signature: None,
        }
    }

    #[test]
    fn a_company_account_has_its_directory_until_told_otherwise() {
        let db = Db::open_in_memory().unwrap();
        let acc = account("hedeyatch@pci.co.id");
        db.with(|conn| db_accounts::insert(conn, &acc)).unwrap();

        let v = db.with(|conn| view(conn, &acc, false)).unwrap();
        assert!(v.preset);
        let s = v.settings.unwrap();
        assert_eq!((s.host.as_str(), s.port), ("mailbook.pouchen.com", 3268));
        assert_eq!(s.bind_user, "pouchenid\\hedeyatch");

        let mine = Settings {
            host: "dc1.pci.co.id".into(),
            port: 389,
            bind_user: "pouchenid\\hedeyatch".into(),
        };
        db.with(|conn| save(conn, "acc", &mine)).unwrap();
        let v = db.with(|conn| view(conn, &acc, false)).unwrap();
        assert!(!v.preset);
        assert_eq!(v.settings, Some(mine.clone()));

        db.with(|conn| turn_off(conn, "acc")).unwrap();
        assert_eq!(db.with(|conn| effective(conn, &acc)).unwrap(), None);
        // Turning it back on is saving settings again.
        db.with(|conn| save(conn, "acc", &mine)).unwrap();
        assert_eq!(db.with(|conn| effective(conn, &acc)).unwrap(), Some(mine));
    }

    #[test]
    fn any_other_account_has_none_until_one_is_saved() {
        let db = Db::open_in_memory().unwrap();
        let acc = account("me@example.com");
        db.with(|conn| db_accounts::insert(conn, &acc)).unwrap();
        let v = db.with(|conn| view(conn, &acc, false)).unwrap();
        assert!(v.settings.is_none() && !v.preset);
    }

    #[test]
    fn settings_are_trimmed_and_must_name_a_server_and_a_user() {
        let ok = Settings {
            host: " ldap.x.test ".into(),
            port: 389,
            bind_user: " cn=me ".into(),
        }
        .checked()
        .unwrap();
        assert_eq!(
            (ok.host.as_str(), ok.bind_user.as_str()),
            ("ldap.x.test", "cn=me")
        );
        for bad in [
            ("", 389, "u"),
            ("a b", 389, "u"),
            ("h", 0, "u"),
            ("h", 389, " "),
        ] {
            let s = Settings {
                host: bad.0.into(),
                port: bad.1,
                bind_user: bad.2.into(),
            };
            assert!(s.checked().is_err(), "{bad:?}");
        }
    }
}

/// Run against a real LDAP server: `SKIM_TEST_LDAP_HOST`, `_PORT`, `_USER`,
/// `_PASS`, `_QUERY` and `_EXPECT` (an address the query must find).
#[cfg(test)]
mod server_tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        std::env::var(format!("SKIM_TEST_LDAP_{name}")).ok()
    }

    #[tokio::test]
    #[ignore]
    async fn real_ldap_server() {
        let Some(host) = env("HOST") else {
            eprintln!("SKIM_TEST_LDAP_HOST not set; skipping");
            return;
        };
        let settings = Settings {
            host,
            port: env("PORT").and_then(|p| p.parse().ok()).unwrap_or(389),
            bind_user: env("USER").unwrap(),
        };
        let password = env("PASS").unwrap();
        let query = env("QUERY").unwrap();
        let expect = env("EXPECT").unwrap();

        let found = search(&settings, &password, &query, 20).await.unwrap();
        eprintln!("found {:?}, encrypted {}", found.people, found.encrypted);
        assert!(found.people.iter().any(|p| p.addr == expect));
        if let Some(encrypted) = env("ENCRYPTED") {
            assert_eq!(found.encrypted, encrypted == "1");
        }
        // A name in another script, typed as it is written.
        if let (Some(q), Some(want)) = (env("QUERY2"), env("EXPECT2")) {
            let found = search(&settings, &password, &q, 20).await.unwrap();
            assert!(
                found.people.iter().any(|p| p.addr == want),
                "{q}: {:?}",
                found.people
            );
        }

        // Again, now that the base is known.
        let again = search(&settings, &password, &query, 20).await.unwrap();
        assert_eq!(again.people, found.people);

        // A wrong password is a sign-in failure, and an empty one never
        // reaches the server as an anonymous bind.
        let wrong = search(&settings, "wrong-password", &query, 20)
            .await
            .unwrap_err();
        assert_eq!(wrong.code(), "directory_auth");
        let empty = search(&settings, "", &query, 20).await.unwrap_err();
        assert_eq!(empty.code(), "directory_auth");

        // Nobody by that name.
        let none = search(&settings, &password, "zzzqqq-nobody", 20)
            .await
            .unwrap();
        assert!(none.people.is_empty());

        // At most the limit.
        let first: String = query.chars().take(1).collect();
        let one = search(&settings, &password, &first, 1).await.unwrap();
        assert!(one.people.len() <= 1);
    }
}

//! Holding back from a server that does not take the password (fork addition).
//!
//! The password of a company mailbox is changed every few months, and the app
//! goes on with the old one until it is told. Tried every three minutes, that
//! is a locked account before lunch. So: refused twice, a password is tried
//! twice an hour — enough to see that the refusal was the server's mistake —
//! or when the user asks for it.

use crate::error::{Result, SkimError};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const REFUSALS: u32 = 2;
const PATIENCE: Duration = Duration::from_secs(30 * 60);

struct Refused {
    times: u32,
    last: Instant,
    message: String,
    told: bool,
}

/// Where the password goes: a server for sending may have its own idea of it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Way {
    In,
    Out,
    /// To look up colleagues: mostly the password of the Windows account.
    Directory,
}

fn refused() -> &'static Mutex<HashMap<(String, Way), Refused>> {
    static REFUSED: OnceLock<Mutex<HashMap<(String, Way), Refused>>> = OnceLock::new();
    REFUSED.get_or_init(Default::default)
}

/// The refusal once more, without asking the server, when it is too early to.
pub fn may_try(account_id: &str, way: Way) -> Result<()> {
    let Ok(all) = refused().lock() else {
        return Ok(());
    };
    match all.get(&(account_id.to_string(), way)) {
        Some(r) if r.times >= REFUSALS && r.last.elapsed() < PATIENCE => {
            let code = match way {
                Way::In => "auth",
                Way::Out => "send_sign_in",
                Way::Directory => "directory_auth",
            };
            Err(SkimError::other(code, r.message.clone()))
        }
        _ => Ok(()),
    }
}

/// Take down how an attempt went. Anything but a refusal says that the
/// password was taken, or nothing at all.
pub fn noted<T>(account_id: &str, way: Way, result: Result<T>) -> Result<T> {
    let Ok(mut all) = refused().lock() else {
        return result;
    };
    let key = (account_id.to_string(), way);
    match &result {
        Ok(_) => {
            all.remove(&key);
        }
        Err(e)
            if matches!(
                e.code(),
                "auth" | "send_sign_in" | "oauth_expired" | "directory_auth"
            ) =>
        {
            let entry = all.entry(key).or_insert(Refused {
                times: 0,
                last: Instant::now(),
                message: String::new(),
                told: false,
            });
            entry.times += 1;
            entry.last = Instant::now();
            entry.message = e.to_string();
        }
        Err(_) => {}
    }
    result
}

/// Whether the user is to be told that mail no longer comes in: once, and not
/// for a single refusal.
pub fn is_news(account_id: &str) -> bool {
    let Ok(mut all) = refused().lock() else {
        return false;
    };
    match all.get_mut(&(account_id.to_string(), Way::In)) {
        Some(r) if r.times >= REFUSALS && !r.told => {
            r.told = true;
            true
        }
        _ => false,
    }
}

/// The user asked, or gave another password: try again at once.
pub fn forget(account_id: Option<&str>) {
    if let Ok(mut all) = refused().lock() {
        all.retain(|(id, _), _| account_id.is_some_and(|a| a != id));
    }
}

/// What went wrong with receiving mail, for the window to say in the user's
/// language.
pub fn reason(e: &SkimError) -> &'static str {
    let text = e.to_string().to_ascii_lowercase();
    match e.code() {
        "auth" | "basic_auth_disabled" => "password",
        "oauth_expired" => "sign_in",
        "disk_full" => "disk_full",
        "imap_disabled" | "pop3_disabled" => "disabled",
        _ if text.contains("certificate") => "certificate",
        "network" | "tls" | "oauth" | "pop3_garbled" => "network",
        _ => match e {
            SkimError::Io(io) if crate::mail::sent::is_full(io) => "disk_full",
            SkimError::Db(db) if db.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) => {
                "disk_full"
            }
            _ => "other",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no(code: &'static str) -> Result<()> {
        Err(SkimError::other(code, "535 no"))
    }

    #[test]
    fn a_refused_password_is_left_alone_for_a_while() {
        let (a, b) = ("sign-in-a", "sign-in-b");
        assert!(noted(a, Way::In, no("auth")).is_err());
        assert!(may_try(a, Way::In).is_ok(), "once may be a mistake");
        assert!(!is_news(a));
        // A broken line says nothing either way.
        let _ = noted(a, Way::In, no("network"));
        let _ = noted(a, Way::In, no("auth"));
        let e = may_try(a, Way::In).unwrap_err();
        assert_eq!((e.code(), e.to_string().as_str()), ("auth", "535 no"));
        assert!(is_news(a) && !is_news(a), "told once");
        // Neither the other mailbox nor the way out is held up by it.
        assert!(may_try(b, Way::In).is_ok() && may_try(a, Way::Out).is_ok());
        for _ in 0..2 {
            let _ = noted(a, Way::Out, no("send_sign_in"));
        }
        assert_eq!(may_try(a, Way::Out).unwrap_err().code(), "send_sign_in");
        for _ in 0..2 {
            assert!(may_try(a, Way::Directory).is_ok());
            let _ = noted(a, Way::Directory, no("directory_auth"));
        }
        assert_eq!(
            may_try(a, Way::Directory).unwrap_err().code(),
            "directory_auth"
        );
        // After a while it is tried once, and again left alone.
        let key = (a.to_string(), Way::In);
        refused().lock().unwrap().get_mut(&key).unwrap().last -= PATIENCE;
        assert!(may_try(a, Way::In).is_ok());
        let _ = noted(a, Way::In, no("auth"));
        assert!(may_try(a, Way::In).is_err());
        // Taken, or asked for by the user.
        assert!(noted(a, Way::In, Ok(())).is_ok());
        assert!(may_try(a, Way::In).is_ok() && may_try(a, Way::Out).is_err());
        forget(Some(b));
        assert!(may_try(a, Way::Out).is_err());
        forget(Some(a));
        assert!(may_try(a, Way::Out).is_ok());
    }

    #[test]
    fn what_went_wrong_has_a_name() {
        let of = |code: &'static str, text: &str| reason(&SkimError::other(code, text));
        assert_eq!(of("auth", "no"), "password");
        assert_eq!(of("oauth_expired", "invalid_grant"), "sign_in");
        assert_eq!(
            of("network", "invalid peer Certificate: Expired"),
            "certificate"
        );
        assert_eq!(of("network", "timed out"), "network");
        assert_eq!(of("pop3_no_uidl", "x"), "other");
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        assert_eq!(reason(&SkimError::Io(full)), "disk_full");
    }
}

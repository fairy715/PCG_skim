//! What this build knows about the group's own mail (fork addition).
//!
//! Typing a company address should be all it takes: the servers, how long
//! mail stays on a POP3 server with a quota, and where the company address
//! book lives come from IT's setup sheet, written down once here instead of
//! on a page every new colleague has to follow.

use crate::mail::autoconfig::ServerPreset;

/// The group's directory: Active Directory's global catalog, which answers
/// for every company in the forest.
const GROUP_DIRECTORY: &str = "mailbook.pouchen.com";
/// The global catalog port. Searches the whole forest, not one domain.
pub const GLOBAL_CATALOG_PORT: u16 = 3268;

struct Company {
    /// Mail domain, lower case.
    domain: &'static str,
    /// The Windows domain colleagues sign in to (`DOMAIN\user`).
    windows_domain: &'static str,
    /// Mail servers IT runs, in the order to try them. Empty when there are
    /// none of ours to name.
    mail: &'static [ServerPreset],
    /// Days a POP3 mailbox keeps downloaded mail on the server.
    pop3_keep_days: Option<u32>,
}

/// A Zimbra mailbox as IT's setup sheet gives it: POP3 over TLS, mail sent
/// through the same host with STARTTLS.
const fn zimbra(host: &'static str) -> ServerPreset {
    ServerPreset {
        provider: "pop3",
        imap_host: host,
        imap_port: 995,
        smtp_host: host,
        smtp_port: 587,
        smtp_security: "starttls",
        needs_app_password: false,
        supports_oauth: false,
    }
}

/// PCI Serang. `zext` is for colleagues cleared to send mail outside the
/// company, which is most of them; the rest are on `zint`, internal mail
/// only. Nothing in an address says which, so `zext` is tried first and
/// `zint` when it turns the sign-in down (see [`other_mail_server`]).
const PCI_MAIL: [ServerPreset; 2] = [zimbra("zext.pci.co.id"), zimbra("zint.pci.co.id")];

/// Headquarters colleagues whose mailbox is still on Zimbra. Those already on
/// Microsoft 365 cannot use a third-party client until the tenant allows one,
/// so this is the only sign-in that can work for the domain today.
const POUCHEN_MAIL: [ServerPreset; 1] = [zimbra("zext.pouchen.com")];

const COMPANIES: &[Company] = &[
    Company {
        domain: "pci.co.id",
        windows_domain: "pouchenid",
        mail: &PCI_MAIL,
        pop3_keep_days: Some(14),
    },
    Company {
        domain: "pouchen.com",
        windows_domain: "pouchentw",
        mail: &POUCHEN_MAIL,
        pop3_keep_days: Some(14),
    },
];

fn split(email: &str) -> Option<(&str, String)> {
    let (local, domain) = email.trim().rsplit_once('@')?;
    (!local.is_empty()).then(|| (local, domain.to_ascii_lowercase()))
}

fn company(email: &str) -> Option<(&'static Company, &str)> {
    let (local, domain) = split(email)?;
    COMPANIES
        .iter()
        .find(|c| c.domain == domain)
        .map(|c| (c, local))
}

/// The mail servers for a company address.
pub fn mail_preset(email: &str) -> Option<ServerPreset> {
    company(email).and_then(|(c, _)| c.mail.first().cloned())
}

/// The company's next server to try for this address after `tried` refused
/// the sign-in, if it has one. Only for a host that is one of the company's
/// own: a server the user typed themselves is theirs to get right.
pub fn other_mail_server(email: &str, tried: &str) -> Option<ServerPreset> {
    let (c, _) = company(email)?;
    let at = c
        .mail
        .iter()
        .position(|m| m.imap_host.eq_ignore_ascii_case(tried.trim()))?;
    c.mail.get(at + 1).cloned()
}

/// Whether `host` is one of the company's own mail servers for this address.
pub fn is_mail_server(email: &str, host: &str) -> bool {
    company(email).is_some_and(|(c, _)| {
        c.mail
            .iter()
            .any(|m| m.imap_host.eq_ignore_ascii_case(host.trim()))
    })
}

/// How many days a company POP3 mailbox keeps mail on the server.
pub fn pop3_keep_days(email: &str) -> Option<u32> {
    company(email).and_then(|(c, _)| c.pop3_keep_days)
}

/// Where a company address finds its colleagues, and the sign-in it uses
/// there: `(host, port, DOMAIN\user)`.
pub fn directory(email: &str) -> Option<(&'static str, u16, String)> {
    let (c, local) = company(email)?;
    Some((
        GROUP_DIRECTORY,
        GLOBAL_CATALOG_PORT,
        format!("{}\\{}", c.windows_domain, local),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pci_address_gets_its_servers_its_days_and_its_directory() {
        let mail = mail_preset("Hedeyatch@PCI.co.id").expect("pci preset");
        assert_eq!(mail.provider, "pop3");
        assert_eq!((mail.imap_host, mail.imap_port), ("zext.pci.co.id", 995));
        assert_eq!((mail.smtp_host, mail.smtp_port), ("zext.pci.co.id", 587));
        assert_eq!(mail.smtp_security, "starttls");
        assert_eq!(pop3_keep_days("hedeyatch@pci.co.id"), Some(14));
        assert_eq!(
            directory("hedeyatch@pci.co.id"),
            Some((
                "mailbook.pouchen.com",
                3268,
                "pouchenid\\hedeyatch".to_string()
            ))
        );
    }

    #[test]
    fn pci_falls_back_from_zext_to_zint_and_no_further() {
        let next = other_mail_server("a@pci.co.id", "ZEXT.pci.co.id").expect("zint");
        assert_eq!((next.imap_host, next.imap_port), ("zint.pci.co.id", 995));
        assert_eq!((next.smtp_host, next.smtp_port), ("zint.pci.co.id", 587));
        assert!(other_mail_server("a@pci.co.id", "zint.pci.co.id").is_none());
        // A host the user typed is not ours to second-guess.
        assert!(other_mail_server("a@pci.co.id", "mail.example.com").is_none());
        assert!(other_mail_server("a@gmail.com", "zext.pci.co.id").is_none());
    }

    #[test]
    fn headquarters_gets_its_zimbra_and_its_directory() {
        let mail = mail_preset("a.b@pouchen.com").expect("pouchen preset");
        assert_eq!(mail.provider, "pop3");
        assert_eq!((mail.imap_host, mail.imap_port), ("zext.pouchen.com", 995));
        assert_eq!((mail.smtp_host, mail.smtp_port), ("zext.pouchen.com", 587));
        assert_eq!(mail.smtp_security, "starttls");
        assert!(other_mail_server("a.b@pouchen.com", "zext.pouchen.com").is_none());
        assert_eq!(pop3_keep_days("a.b@pouchen.com"), Some(14));
        assert_eq!(directory("a.b@pouchen.com").unwrap().2, "pouchentw\\a.b");
    }

    #[test]
    fn other_addresses_and_lookalikes_get_nothing() {
        for email in [
            "a@gmail.com",
            "a@pci.co.id.evil.test",
            "a@xpci.co.id",
            "@pci.co.id",
            "pci.co.id",
        ] {
            assert!(mail_preset(email).is_none(), "{email}");
            assert!(directory(email).is_none(), "{email}");
        }
    }
}

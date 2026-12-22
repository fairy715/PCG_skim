//! Outgoing mail: MIME construction and SMTP submission via lettre.

use crate::db::drafts::Draft;
use crate::db::models::Account;
use crate::error::{Result, SkimError};
use crate::mail::imap_client::Credentials;
use lettre::address::Envelope;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Message, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials as SmtpCredentials, Mechanism};
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Tokio1Executor};

/// Parse a raw comma/semicolon-separated recipient string.
pub fn parse_recipients(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(|s| s.trim())
        .filter(|s| s.contains('@'))
        .map(|s| s.to_string())
        .collect()
}

/// The `From:` mailbox for this account: `Jane Doe <jane@x.com>` once a display
/// name is known, a bare address until then.
fn from_mailbox(account: &Account) -> Result<Mailbox> {
    match &account.display_name {
        Some(name) if !name.is_empty() => format!("{} <{}>", name, account.email),
        _ => account.email.clone(),
    }
    .parse()
    .map_err(|e| SkimError::other("send", format!("invalid sender: {e}")))
}

/// What a signature contributes to a freshly created draft body.
///
/// The `-- ` line (dash, dash, space) is the RFC 3676 §4.3 delimiter every mail
/// client uses to tell a sign-off from the message: we add it here rather than
/// making the user type it, which also means [`crate::mail::parse::strip_quoted`]
/// recognizes our own signatures for free.
///
/// An unset or blank signature yields an empty string, so a user who never sets
/// one gets a composer byte-identical to the one before this existed.
pub fn signature_block(signature: Option<&str>) -> String {
    match signature.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sig) => format!("\n\n-- \n{sig}"),
        None => String::new(),
    }
}

#[derive(Default)]
pub struct OutgoingRefs {
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// Ask the recipients' mail programs for a read receipt (fork addition):
    /// adds `Disposition-Notification-To` with the sender's own address.
    pub receipt: bool,
}

/// `Disposition-Notification-To` (RFC 8098): where a read receipt should go.
#[derive(Clone)]
struct DispositionNotificationTo(String);

impl lettre::message::header::Header for DispositionNotificationTo {
    fn name() -> lettre::message::header::HeaderName {
        lettre::message::header::HeaderName::new_from_ascii_str("Disposition-Notification-To")
    }

    fn parse(s: &str) -> std::result::Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self(s.to_string()))
    }

    fn display(&self) -> lettre::message::header::HeaderValue {
        lettre::message::header::HeaderValue::new(Self::name(), self.0.clone())
    }
}

/// Build the RFC822 message for a draft. Returns the raw bytes so the same
/// payload can be submitted over SMTP and appended to the Sent folder.
///
/// `attachments` is a list of `(filename, mime_type, bytes)`. With none, the
/// message is a single text/plain part (unchanged from plain mail); with any,
/// it becomes a `multipart/mixed` of the body plus one part per file.
///
/// `message_id` overrides the RFC822 Message-ID (given without angle brackets);
/// pass `Some` to keep a stable identity when the same draft is saved back to
/// the IMAP Drafts folder and later sent, `None` to let lettre generate one.
///
/// `allow_empty_recipients` is `true` only when storing a draft in the Drafts
/// folder (a work-in-progress may legitimately have no `To` yet); the send path
/// keeps it `false` so a message can never be submitted without a recipient.
pub fn build_message(
    account: &Account,
    draft: &Draft,
    refs: &OutgoingRefs,
    attachments: &[(String, String, Vec<u8>)],
    message_id: Option<&str>,
    allow_empty_recipients: bool,
) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;

    let mut builder = Message::builder().from(from);

    let to = parse_recipients(&draft.to);
    let cc = parse_recipients(&draft.cc);
    let bcc = parse_recipients(&draft.bcc);
    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        if !allow_empty_recipients {
            return Err(SkimError::other("send", "no valid recipients"));
        }
        // lettre refuses to build a message with no destination at all. A
        // work-in-progress draft legitimately has none yet, so hand it a
        // throwaway envelope (used only for lettre's validation — the envelope
        // is not serialized, so no bogus To header reaches the stored draft).
        let self_addr = account
            .email
            .parse::<Address>()
            .map_err(|e| SkimError::other("send", format!("invalid sender: {e}")))?;
        let envelope = Envelope::new(Some(self_addr.clone()), vec![self_addr])
            .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
        builder = builder.envelope(envelope);
    }
    for addr in &to {
        builder = builder.to(addr
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {addr}: {e}")))?);
    }
    for addr in &cc {
        builder = builder.cc(addr
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {addr}: {e}")))?);
    }
    for addr in &bcc {
        builder = builder.bcc(
            addr.parse()
                .map_err(|e| SkimError::other("send", format!("invalid recipient {addr}: {e}")))?,
        );
    }

    builder = builder.subject(&draft.subject);

    if let Some(mid) = message_id {
        // lettre uses the given value verbatim (unlike its auto-generated id,
        // which it wraps); our ids are stored bare, so add the angle brackets.
        let bare = mid.trim_matches(|c| c == '<' || c == '>');
        builder = builder.message_id(Some(format!("<{bare}>")));
    }

    if let Some(irt) = &refs.in_reply_to {
        builder = builder.in_reply_to(irt.clone());
    }
    if !refs.references.is_empty() {
        builder = builder.references(refs.references.join(" "));
    }
    if refs.receipt {
        builder = builder.header(DispositionNotificationTo(format!("<{}>", account.email)));
    }

    let message = if attachments.is_empty() {
        builder.body(draft.body.clone())
    } else {
        let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(draft.body.clone()));
        for (filename, mime_type, bytes) in attachments {
            let content_type = ContentType::parse(mime_type)
                .unwrap_or(ContentType::parse("application/octet-stream").unwrap());
            multipart = multipart
                .singlepart(Attachment::new(filename.clone()).body(bytes.clone(), content_type));
        }
        builder.multipart(multipart)
    }
    .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    Ok(message.formatted())
}

/// Build an iMIP RSVP message: text/plain + text/calendar (method=REPLY)
/// alternative, which organizers (Google, Outlook) auto-process.
pub fn build_calendar_reply(
    account: &Account,
    to: &str,
    subject: &str,
    text_body: &str,
    ics: &str,
) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;

    let calendar_type = ContentType::parse("text/calendar; charset=utf-8; method=REPLY")
        .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    let message = Message::builder()
        .from(from)
        .to(to
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {to}: {e}")))?)
        .subject(subject)
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(text_body.to_string()))
                .singlepart(
                    SinglePart::builder()
                        .header(calendar_type)
                        .body(ics.to_string()),
                ),
        )
        .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    Ok(message.formatted())
}

/// Build a minimal unsubscribe email (RFC 2369 mailto: path): an empty-bodied
/// message to the list's unsubscribe address. Subject/recipient come from the
/// `List-Unsubscribe` header, so they are protocol values, not UI copy.
/// The words of a read receipt, in the reader's own language: the subject's
/// prefix and the line a person reads. `{}` is where the reader's address and
/// then the subject go.
fn receipt_words(locale: &str) -> (&'static str, &'static str, &'static str) {
    match locale {
        "zh-TW" => ("已讀：", "您寄給 ", " 的郵件已開啟："),
        "zh" => ("已读：", "您发给 ", " 的邮件已打开："),
        "id" => ("Dibaca: ", "Email Anda kepada ", " telah dibuka:"),
        _ => ("Read: ", "Your message to ", " has been opened:"),
    }
}

/// Build a read receipt (an RFC 8098 MDN) for mail the user chose to
/// acknowledge (fork addition): a line a person can read, and the machine
/// part other mail programs match back to the message by its Message-ID.
/// Always "manual-action/MDN-sent-manually" — the app never sends one unasked.
pub fn build_read_receipt(
    account: &Account,
    to: &str,
    subject: &str,
    original_message_id: &str,
    locale: &str,
) -> Result<Vec<u8>> {
    let (prefix, before, after) = receipt_words(locale);
    // The report part is plain ASCII by definition; an id that isn't cannot
    // be one a mail server issued.
    let original: String = original_message_id
        .chars()
        .filter(|c| c.is_ascii_graphic() && *c != '<' && *c != '>')
        .collect();
    let mut report = format!(
        "Reporting-UA: {}\r\nFinal-Recipient: rfc822; {}\r\n",
        crate::brand::NAME,
        account.email
    );
    if !original.is_empty() {
        report.push_str(&format!("Original-Message-ID: <{original}>\r\n"));
    }
    report.push_str("Disposition: manual-action/MDN-sent-manually; displayed\r\n");

    let human = format!("{before}{}{after}\r\n\r\n    {subject}\r\n", account.email);
    let report_type = ContentType::parse("message/disposition-notification")
        .map_err(|e| SkimError::other("send", format!("cannot build receipt: {e}")))?;
    let message = Message::builder()
        .from(from_mailbox(account)?)
        .to(to
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {to}: {e}")))?)
        .subject(format!("{prefix}{subject}"))
        .multipart(
            MultiPart::mixed()
                .singlepart(SinglePart::plain(human))
                .singlepart(
                    SinglePart::builder()
                        .header(report_type)
                        .header(lettre::message::header::ContentTransferEncoding::SevenBit)
                        .body(report),
                ),
        )
        .map_err(|e| SkimError::other("send", format!("cannot build receipt: {e}")))?;
    // lettre has no multipart/report; the two differ only in this one label,
    // which is what tells the other side this is a receipt and not a letter.
    let raw = message.formatted();
    let text = String::from_utf8_lossy(&raw);
    let Some(at) = text.find("multipart/mixed") else {
        return Err(SkimError::other("send", "cannot build receipt"));
    };
    let mut out = Vec::with_capacity(raw.len() + 48);
    out.extend_from_slice(&raw[..at]);
    out.extend_from_slice(b"multipart/report; report-type=disposition-notification");
    out.extend_from_slice(&raw[at + "multipart/mixed".len()..]);
    Ok(out)
}

/// The receipt a queued "receipt" op asks for, or `None` when the payload
/// names no one to send it to (nothing to do, and nothing to retry).
pub fn read_receipt_from_payload(
    account: &Account,
    payload: &serde_json::Value,
) -> Result<Option<Vec<u8>>> {
    let text = |key: &str| payload[key].as_str().unwrap_or_default();
    if text("to").is_empty() {
        return Ok(None);
    }
    build_read_receipt(
        account,
        text("to"),
        text("subject"),
        text("originalMessageId"),
        text("locale"),
    )
    .map(Some)
}

pub fn build_unsubscribe_mail(account: &Account, to: &str, subject: &str) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;

    let message = Message::builder()
        .from(from)
        .to(to
            .parse()
            .map_err(|e| SkimError::other("send", format!("invalid recipient {to}: {e}")))?)
        .subject(subject)
        .body(String::new())
        .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    Ok(message.formatted())
}

/// Submit raw MIME over SMTP.
pub async fn send(account: &Account, credentials: &Credentials, raw: &[u8]) -> Result<()> {
    let mut builder = match account.smtp_security.as_str() {
        "tls" => AsyncSmtpTransport::<Tokio1Executor>::relay(&account.smtp_host),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&account.smtp_host),
    }
    .map_err(|e| SkimError::other("send", format!("SMTP setup failed: {e}")))?
    .port(account.smtp_port);

    builder = match credentials {
        Credentials::Password(password) => builder.credentials(SmtpCredentials::new(
            account.login_user().to_string(),
            password.clone(),
        )),
        Credentials::OauthToken(token) => builder
            .credentials(SmtpCredentials::new(
                account.login_user().to_string(),
                token.clone(),
            ))
            .authentication(vec![Mechanism::Xoauth2]),
    };

    let transport = builder.build();

    let envelope = envelope_from_raw(account, raw)?;
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        transport.send_raw(&envelope, raw),
    )
    .await
    .map_err(|_| SkimError::other("network", "SMTP send timed out"))?
    .map_err(map_smtp_error)?;
    Ok(())
}

fn envelope_from_raw(account: &Account, raw: &[u8]) -> Result<lettre::address::Envelope> {
    // Re-parse recipients out of the built message headers.
    let parsed = mail_parser::MessageParser::default()
        .parse_headers(raw)
        .ok_or_else(|| SkimError::other("send", "cannot parse outgoing message"))?;
    let mut rcpt = Vec::new();
    for header in [parsed.to(), parsed.cc(), parsed.bcc()]
        .into_iter()
        .flatten()
    {
        match header {
            mail_parser::Address::List(list) => {
                for a in list {
                    if let Some(addr) = &a.address {
                        rcpt.push(
                            addr.parse()
                                .map_err(|e| SkimError::other("send", format!("{e}")))?,
                        );
                    }
                }
            }
            mail_parser::Address::Group(groups) => {
                for g in groups {
                    for a in &g.addresses {
                        if let Some(addr) = &a.address {
                            rcpt.push(
                                addr.parse()
                                    .map_err(|e| SkimError::other("send", format!("{e}")))?,
                            );
                        }
                    }
                }
            }
        }
    }
    let from = account
        .email
        .parse()
        .map_err(|e| SkimError::other("send", format!("{e}")))?;
    lettre::address::Envelope::new(Some(from), rcpt)
        .map_err(|e| SkimError::other("send", format!("{e}")))
}

fn map_smtp_error(e: lettre::transport::smtp::Error) -> SkimError {
    let msg = e.to_string();
    if e.is_permanent() {
        SkimError::other("send", format!("server rejected the message: {msg}"))
    } else if e.is_client() || e.is_response() {
        SkimError::other("send", msg)
    } else {
        SkimError::other("network", msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            id: "acct".into(),
            email: "me@example.com".into(),
            imap_user: None,
            display_name: Some("Me".into()),
            provider: "generic".into(),
            imap_host: "imap.example.com".into(),
            imap_port: 993,
            smtp_host: "smtp.example.com".into(),
            smtp_port: 587,
            smtp_security: "tls".into(),
            auth_kind: "password".into(),
            signature: None,
        }
    }

    fn draft() -> Draft {
        Draft {
            id: 1,
            account_id: "acct".into(),
            reply_to_message_id: None,
            mode: "new".into(),
            to: "you@example.com".into(),
            cc: String::new(),
            bcc: String::new(),
            subject: "Hi".into(),
            body: "Body text".into(),
            origin_message_id: None,
        }
    }

    fn no_refs() -> OutgoingRefs {
        OutgoingRefs::default()
    }

    #[test]
    fn plain_message_has_no_multipart() {
        let raw = build_message(&account(), &draft(), &no_refs(), &[], None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.to_ascii_lowercase().contains("multipart/mixed"));
        assert!(text.contains("Body text"));
    }

    #[test]
    fn a_receipt_is_asked_for_only_when_the_draft_says_so() {
        let plain = build_message(&account(), &draft(), &no_refs(), &[], None, false).unwrap();
        assert!(!String::from_utf8_lossy(&plain)
            .to_ascii_lowercase()
            .contains("disposition-notification"));
        let refs = OutgoingRefs {
            receipt: true,
            ..Default::default()
        };
        let asking = build_message(&account(), &draft(), &refs, &[], None, false).unwrap();
        assert!(
            String::from_utf8_lossy(&asking)
                .contains("Disposition-Notification-To: <me@example.com>\r\n"),
            "{}",
            String::from_utf8_lossy(&asking)
        );
        // And reads back as a request to that address.
        assert_eq!(
            crate::mail::parse::receipt_facts(&asking)
                .wanted_by
                .as_deref(),
            Some("me@example.com")
        );
    }

    #[test]
    fn a_receipt_we_send_is_one_any_mail_program_can_match() {
        let raw = build_read_receipt(
            &account(),
            "kiya@asics.com",
            "Jadwal 開發排程",
            "<po-1@pci.co.id>",
            "zh-TW",
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.contains("multipart/report; report-type=disposition-notification;"),
            "{text}"
        );
        assert!(!text.contains("multipart/mixed"), "{text}");
        assert!(text.contains("To: kiya@asics.com\r\n"), "{text}");
        assert!(
            text.contains("Content-Type: message/disposition-notification"),
            "{text}"
        );
        assert!(
            text.contains("Final-Recipient: rfc822; me@example.com\r\n"),
            "{text}"
        );
        assert!(
            text.contains("Original-Message-ID: <po-1@pci.co.id>\r\n"),
            "{text}"
        );
        assert!(
            text.contains("Disposition: manual-action/MDN-sent-manually; displayed\r\n"),
            "{text}"
        );
        // Our own reader takes it for what it is — and never as a request.
        let facts = crate::mail::parse::receipt_facts(&raw);
        assert_eq!(
            facts.receipt,
            Some(crate::mail::parse::ReadReceipt {
                original_message_id: "po-1@pci.co.id".into(),
                reader: Some("me@example.com".into()),
            })
        );
        assert_eq!(facts.wanted_by, None);
        // A whole message a parser accepts, with both parts and the subject.
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(parsed.subject(), Some("已讀：Jadwal 開發排程"));
        assert!(parsed.body_text(0).unwrap().contains("Jadwal 開發排程"));
        // An id no server would issue can't smuggle a header in.
        let odd = build_read_receipt(&account(), "kiya@asics.com", "x", "a@b\r\nBcc: x@y.z", "en")
            .unwrap();
        let odd = String::from_utf8_lossy(&odd);
        assert!(
            odd.contains("Original-Message-ID: <a@bBcc:x@y.z>\r\n"),
            "{odd}"
        );
        assert!(odd.contains("Subject: Read: x\r\n"), "{odd}");
        assert!(build_read_receipt(&account(), "not an address", "x", "a@b", "en").is_err());
    }

    #[test]
    fn attachment_produces_multipart_with_file() {
        let attachments = vec![(
            "report.txt".to_string(),
            "text/plain".to_string(),
            b"hello attachment".to_vec(),
        )];
        let raw =
            build_message(&account(), &draft(), &no_refs(), &attachments, None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.to_ascii_lowercase().contains("multipart/mixed"));
        // The filename appears in the Content-Disposition of the attachment part.
        assert!(text.contains("report.txt"));
        assert!(text.contains("Body text"));
    }

    #[test]
    fn bad_mime_falls_back_to_octet_stream() {
        let attachments = vec![(
            "blob.bin".to_string(),
            "not a mime type".to_string(),
            vec![0u8, 1, 2, 3],
        )];
        // Must not panic on an unparseable MIME type.
        let raw =
            build_message(&account(), &draft(), &no_refs(), &attachments, None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("blob.bin"));
    }

    #[test]
    fn message_id_override_is_used() {
        let raw = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &[],
            Some("skim-abc@example.com"),
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        // lettre wraps the id in angle brackets on the Message-ID header line.
        assert!(text.contains("<skim-abc@example.com>"));
    }

    #[test]
    fn empty_recipients_rejected_unless_allowed() {
        let mut d = draft();
        d.to = String::new();
        // The send path refuses a recipient-less message.
        assert!(build_message(&account(), &d, &no_refs(), &[], None, false).is_err());
        // Saving to the Drafts folder allows it (work-in-progress, no To yet).
        let raw = build_message(&account(), &d, &no_refs(), &[], None, true).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("Body text"));
        // The throwaway envelope must not leak a To header into the draft.
        assert!(!text.contains("To:"));
    }

    #[test]
    fn from_header_carries_the_display_name() {
        let mailbox = from_mailbox(&account()).expect("valid sender");
        assert_eq!(mailbox.to_string(), "Me <me@example.com>");
    }

    #[test]
    fn from_header_is_a_bare_address_without_a_name() {
        let mut a = account();
        a.display_name = None;
        assert_eq!(
            from_mailbox(&a).expect("valid sender").to_string(),
            "me@example.com"
        );
        // An empty string is the same "no name" as NULL, never `<> me@…`.
        a.display_name = Some(String::new());
        assert_eq!(
            from_mailbox(&a).expect("valid sender").to_string(),
            "me@example.com"
        );
    }

    #[test]
    fn signature_block_is_empty_when_there_is_no_signature() {
        assert_eq!(signature_block(None), "");
        assert_eq!(signature_block(Some("")), "");
        assert_eq!(signature_block(Some("   \t ")), "");
    }

    #[test]
    fn signature_block_leads_with_the_sigdash() {
        assert_eq!(signature_block(Some("Jane")), "\n\n-- \nJane");
        // Surrounding whitespace is the composer's business, not the wire's.
        assert_eq!(signature_block(Some("  Jane  ")), "\n\n-- \nJane");
    }
}

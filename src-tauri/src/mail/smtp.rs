//! Outgoing mail: MIME construction and SMTP submission via lettre.

use crate::db::draft_attachments::InlineImage;
use crate::db::drafts::{Draft, Quote};
use crate::db::models::Account;
use crate::error::{Result, SkimError};
use crate::mail::imap_client::Credentials;
use lettre::address::Envelope;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, Message, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{
    Credentials as SmtpCredentials, Mechanism, DEFAULT_MECHANISMS,
};
use lettre::transport::smtp::client::{AsyncSmtpConnection, Tls, TlsParameters};
use lettre::transport::smtp::extension::ClientId;
use lettre::{Address, Executor, Tokio1Executor};

/// Read a recipient field as it was typed or pasted: the addresses in it, and
/// every piece that is not one.
///
/// Addresses are separated by commas or semicolons, half-width or full-width
/// (a Chinese keyboard types `；` and `，`), by `、`, by a line break, or by
/// nothing but a space. A name may stand in front of an address in angle
/// brackets, quoted or not; one with a comma of its own (`Lin, Kiya
/// <kiya@x.com>`, as Outlook lists people) is put back together. Nothing else
/// is: `王小明；林小華 <lin@x.com>` are two people, one without an address.
pub fn parse_recipients(raw: &str) -> (Vec<Mailbox>, Vec<String>) {
    let raw: String = raw.chars().filter(|c| !is_invisible(*c)).collect();
    let (mut found, mut bad) = (Vec::new(), Vec::new());
    // Pieces with no address in them yet: the front of a name with commas in
    // it when an address in brackets follows, not an address at all otherwise.
    let mut names: Vec<String> = Vec::new();
    for (piece, comma) in split_recipients(&raw) {
        if !comma {
            bad.append(&mut names);
        }
        if !piece.contains('@') && !piece.contains('<') {
            names.push(piece);
            continue;
        }
        if piece.contains('<') {
            names.push(piece);
            let whole = std::mem::take(&mut names).join(", ");
            match bracketed(&whole) {
                // An address in front of the name is somebody else, who would
                // be left out without a word.
                Some(mailbox) if !names_another(&whole, &mailbox) => found.push(mailbox),
                _ => bad.push(whole),
            }
            continue;
        }
        bad.append(&mut names);
        // Several addresses with only spaces between them.
        let words: Vec<&str> = piece.split_whitespace().collect();
        if words.iter().all(|w| w.contains('@')) {
            for word in words {
                match address(word) {
                    Some(address) => found.push(Mailbox::new(None, address)),
                    None => bad.push(word.to_string()),
                }
            }
        } else {
            bad.push(piece);
        }
    }
    bad.append(&mut names);
    (found, bad)
}

/// What comes along when an address is copied from a web page or a table, and
/// nobody sees.
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

/// An address mail can be sent to. With any other letter in it (`王小明ann@x.com`,
/// `ann@x。com`) it is a slip of the keyboard: hardly a server takes one, and
/// then the letter goes to nobody at all.
fn address(text: &str) -> Option<Address> {
    text.parse().ok().filter(|_| text.is_ascii())
}

/// Whether the unquoted name in front of an address has another address in it.
fn names_another(piece: &str, mailbox: &Mailbox) -> bool {
    let name = piece.rsplit_once('<').map_or("", |(name, _)| name).trim();
    let own = mailbox.email.to_string();
    !name.starts_with('"')
        && name.split_whitespace().any(|word| {
            let word = word.trim_matches(|c: char| "()[]'\",".contains(c));
            address(word).is_some() && !word.eq_ignore_ascii_case(&own)
        })
}

/// Cut a recipient field at its separators, except inside a quoted name. An
/// address in angle brackets ends its piece whatever follows it. With each
/// piece comes whether a comma, and nothing else, parts it from the last one.
fn split_recipients(raw: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = raw.chars().collect();
    let mut pieces: Vec<(String, bool)> = Vec::new();
    let mut piece = String::new();
    let mut comma = false;
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '"' if piece.trim().is_empty() => match closing_quote(&chars, i) {
                Some(end) => {
                    piece.extend(&chars[i..=end]);
                    i = end;
                }
                None => piece.push('"'),
            },
            '>' if piece.contains('<') => {
                piece.push('>');
                pieces.push((std::mem::take(&mut piece), comma));
                comma = false;
            }
            c @ (',' | ';' | '，' | '；' | '、' | '\r' | '\n') => {
                // No name is written with the full-width one: it parts people.
                let only = c == ',';
                if piece.trim().is_empty() {
                    piece.clear();
                    comma &= only;
                } else {
                    pieces.push((std::mem::take(&mut piece), comma));
                    comma = only;
                }
            }
            c => piece.push(c),
        }
        i += 1;
    }
    pieces.push((piece, comma));
    pieces
        .iter()
        .map(|(piece, comma)| (piece.trim().to_string(), *comma))
        .filter(|(piece, _)| !piece.is_empty())
        .collect()
}

/// Where the quoted string that opens at `open` closes.
fn closing_quote(chars: &[char], open: usize) -> Option<usize> {
    let mut i = open + 1;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 1,
            '"' => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// `Name <address>`, the name quoted or not.
fn bracketed(piece: &str) -> Option<Mailbox> {
    let (name, address) = piece.strip_suffix('>')?.rsplit_once('<')?;
    let name = name.trim();
    let name = match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        Some(quoted) => {
            let mut plain = String::with_capacity(quoted.len());
            let mut chars = quoted.chars();
            while let Some(c) = chars.next() {
                plain.push(if c == '\\' {
                    chars.next().unwrap_or(c)
                } else {
                    c
                });
            }
            plain
        }
        None => name.to_string(),
    };
    Some(mailbox(&name, self::address(address.trim())?))
}

/// A mailbox with a display name, whatever the name has in it: the name is
/// handed over as a name rather than written into a string to be parsed back,
/// where a comma or a bracket in it would read as address syntax.
fn mailbox(name: &str, address: Address) -> Mailbox {
    let name: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let name = name.trim();
    Mailbox::new((!name.is_empty()).then(|| name.to_string()), address)
}

/// What is said about a piece of a recipient field that is not an address.
pub fn bad_recipient(piece: &str) -> SkimError {
    SkimError::other("recipient", format!("invalid recipient: {piece}"))
}

/// The `From:` mailbox for this account: `Jane Doe <jane@x.com>` once a display
/// name is known, a bare address until then.
fn from_mailbox(account: &Account) -> Result<Mailbox> {
    let address = account
        .email
        .parse()
        .map_err(|e| SkimError::other("send", format!("invalid sender: {e}")))?;
    Ok(mailbox(
        account.display_name.as_deref().unwrap_or_default(),
        address,
    ))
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
    /// The original this reply or forward quotes with its formatting (fork
    /// addition), as stored on the draft; `None` for every other message.
    pub quote: Option<Quote>,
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
/// A draft with an HTML body (fork addition — an image in the text) sends
/// both versions: `multipart/alternative` of the plain text and the HTML, the
/// HTML wrapped in a `multipart/related` together with those of `inline` it
/// still shows. The HTML is cleaned first (see
/// [`crate::mail::sanitize::outgoing_html`]). A draft without one never
/// reaches any of this: it is built exactly as it was before.
///
/// A reply or forward that quotes its original with its formatting
/// (`refs.quote`, unless the user switched it off) always sends both
/// versions, whatever the draft's own body is: the text is the body and then
/// the original as `> ` lines, the HTML the body, the "On … wrote:" line and
/// the original in a quote block (see
/// [`crate::mail::sanitize::outgoing_html_quoting`]), with the images either
/// of them shows. Switched off, the message is built as if there were none.
///
/// `message_id` overrides the RFC822 Message-ID (given without angle brackets);
/// pass `Some` to keep a stable identity when the same draft is saved back to
/// the IMAP Drafts folder and later sent, `None` for a fresh one made here
/// (lettre adds none by itself).
///
/// `allow_empty_recipients` is `true` only when storing a draft in the Drafts
/// folder (a work-in-progress may legitimately have no `To` yet); the send path
/// keeps it `false` so a message can never be submitted without a recipient.
pub fn build_message(
    account: &Account,
    draft: &Draft,
    refs: &OutgoingRefs,
    attachments: &[(String, String, Vec<u8>)],
    inline: &[InlineImage],
    message_id: Option<&str>,
    allow_empty_recipients: bool,
) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;

    // The `Bcc` header stays in what is built here (lettre drops it unless
    // told otherwise): it is the only place the blind recipients are written
    // down, and [`send`] reads who to deliver to from these bytes. It is in
    // the copy kept under Sent and Drafts, as in any mail program, and is
    // taken out of what goes on the wire (see [`without_bcc`]).
    let mut builder = Message::builder().from(from).keep_bcc();

    let (to, bad_to) = parse_recipients(&draft.to);
    let (cc, bad_cc) = parse_recipients(&draft.cc);
    let (bcc, bad_bcc) = parse_recipients(&draft.bcc);
    // A draft being put away may hold half an address; what is sent may not
    // leave anybody out without a word.
    if !allow_empty_recipients {
        if let Some(piece) = bad_to.iter().chain(&bad_cc).chain(&bad_bcc).next() {
            return Err(bad_recipient(piece));
        }
    }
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
    for mailbox in to {
        builder = builder.to(mailbox);
    }
    for mailbox in cc {
        builder = builder.cc(mailbox);
    }
    for mailbox in bcc {
        builder = builder.bcc(mailbox);
    }

    builder = builder.subject(&draft.subject);

    // Every message leaves with an id of its own. Without one the server may
    // add its own, which this app never learns: the copy kept under Sent has
    // none, so a reply cannot be matched to it — the reply reminder is never
    // recorded and a read receipt has nothing to point at. (lettre adds none
    // unless asked to.)
    let own_id;
    let bare = match message_id {
        // lettre uses the given value verbatim (unlike its auto-generated id,
        // which it wraps); our ids are stored bare, so add the angle brackets.
        Some(mid) => mid.trim_matches(|c| c == '<' || c == '>'),
        None => {
            own_id = new_message_id(&account.email);
            own_id.as_str()
        }
    };
    builder = builder.message_id(Some(format!("<{bare}>")));

    if let Some(irt) = &refs.in_reply_to {
        builder = builder.in_reply_to(irt.clone());
    }
    if !refs.references.is_empty() {
        builder = builder.references(refs.references.join(" "));
    }
    if refs.receipt {
        builder = builder.header(DispositionNotificationTo(format!("<{}>", account.email)));
    }

    let own: Vec<&str> = inline.iter().map(|i| i.content_id.as_str()).collect();
    let own_html = || {
        draft
            .body_html
            .as_deref()
            .and_then(|html| crate::mail::sanitize::outgoing_html(html, &own))
    };
    let (body_text, rich) = match refs.quote.as_ref().filter(|quote| quote.on) {
        None => (draft.body.clone(), own_html()),
        Some(quote) => (
            // The text version ends with the original the way a reply
            // always quoted it.
            format!("{}{}", draft.body, quote.text),
            crate::mail::sanitize::outgoing_html_quoting(
                draft.body_html.as_deref(),
                &draft.body,
                &own,
                &quote.head,
                &quote.html,
            )
            // Nothing of the original can be shown as HTML after all: it
            // still goes out, as the text above.
            .or_else(own_html),
        ),
    };
    let message = match rich {
        // Said to be UTF-8 text, not left for the reader's program to guess:
        // with no Content-Type a message is US-ASCII by the standard, and a
        // mail program set up for Big5 or GBK shows Chinese sent that way as
        // garbage. Every other shape below already says so on its text part.
        None if attachments.is_empty() => builder.header(ContentType::TEXT_PLAIN).body(body_text),
        None => builder.multipart(with_attachments(
            MultiPart::mixed().singlepart(SinglePart::plain(body_text)),
            attachments,
        )),
        Some(rich) => {
            let text = SinglePart::plain(body_text);
            let html = SinglePart::html(rich.html);
            // Only the images the message still shows: one pasted and then
            // deleted is still staged on the draft, but is not sent.
            let shown: Vec<&InlineImage> = rich
                .images
                .iter()
                .filter_map(|id| inline.iter().find(|i| &i.content_id == id))
                .collect();
            let body = if shown.is_empty() {
                MultiPart::alternative().singlepart(text).singlepart(html)
            } else {
                let mut related = MultiPart::related().singlepart(html);
                for image in shown {
                    related = related.singlepart(
                        Attachment::new_inline_with_name(
                            image.content_id.clone(),
                            image.filename.clone(),
                        )
                        .body(image.data.clone(), content_type(&image.mime_type)),
                    );
                }
                MultiPart::alternative().singlepart(text).multipart(related)
            };
            if attachments.is_empty() {
                builder.multipart(body)
            } else {
                builder.multipart(with_attachments(
                    MultiPart::mixed().multipart(body),
                    attachments,
                ))
            }
        }
    }
    .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    Ok(message.formatted())
}

/// A fresh Message-ID, bare: random, at the sender's own mail domain — not at
/// this computer's name, which is nobody's business outside the building.
pub(crate) fn new_message_id(sender: &str) -> String {
    let domain: String = sender
        .rsplit_once('@')
        .map(|(_, domain)| domain.trim().to_ascii_lowercase())
        .filter(|domain| {
            !domain.is_empty()
                && domain
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        })
        .unwrap_or_else(|| "skim.local".into());
    format!("{}@{domain}", uuid::Uuid::new_v4().simple())
}

fn content_type(mime_type: &str) -> ContentType {
    ContentType::parse(mime_type).unwrap_or(ContentType::parse("application/octet-stream").unwrap())
}

/// Add one part per attached file to a `multipart/mixed` that already holds
/// the body.
fn with_attachments(mut mixed: MultiPart, attachments: &[(String, String, Vec<u8>)]) -> MultiPart {
    for (filename, mime_type, bytes) in attachments {
        mixed = mixed.singlepart(
            Attachment::new(filename.clone()).body(bytes.clone(), content_type(mime_type)),
        );
    }
    mixed
}

/// Build an iMIP RSVP message: text/plain + text/calendar (method=REPLY)
/// alternative, which organizers (Google, Outlook) auto-process.
pub fn build_calendar_reply(
    account: &Account,
    to: &str,
    subject: &str,
    text_body: &str,
    ics: &str,
    message_id: Option<&str>,
) -> Result<Vec<u8>> {
    let from = from_mailbox(account)?;
    let id = message_id.map_or_else(|| new_message_id(&account.email), str::to_string);

    let calendar_type = ContentType::parse("text/calendar; charset=utf-8; method=REPLY")
        .map_err(|e| SkimError::other("send", format!("cannot build message: {e}")))?;
    let message = Message::builder()
        .message_id(Some(format!("<{id}>")))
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
        "vi" => ("Đã đọc: ", "Thư bạn gửi cho ", " đã được mở:"),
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
        .message_id(Some(format!("<{}>", new_message_id(&account.email))))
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
    // The header, not the first place the words stand: the subject is written
    // before it, and quotes somebody else's.
    const HEADER: &[u8] = b"\r\nContent-Type: ";
    const LABEL: &[u8] = b"multipart/mixed";
    let label = [HEADER, LABEL].concat();
    let Some(at) = raw.windows(label.len()).position(|w| w == label) else {
        return Err(SkimError::other("send", "cannot build receipt"));
    };
    let at = at + HEADER.len();
    let mut out = Vec::with_capacity(raw.len() + 48);
    out.extend_from_slice(&raw[..at]);
    out.extend_from_slice(b"multipart/report; report-type=disposition-notification");
    out.extend_from_slice(&raw[at + LABEL.len()..]);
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
        .message_id(Some(format!("<{}>", new_message_id(&account.email))))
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
    let tls = TlsParameters::new(account.smtp_host.clone())
        .map_err(|e| SkimError::other("send", format!("SMTP setup failed: {e}")))?;
    let tls = match account.smtp_security.as_str() {
        "tls" => Tls::Wrapper(tls),
        _ => Tls::Required(tls),
    };
    let user = account.login_user().to_string();
    let (login, mechanisms) = match credentials {
        Credentials::Password(password) => (
            SmtpCredentials::new(user, password.clone()),
            DEFAULT_MECHANISMS,
        ),
        Credentials::OauthToken(token) => (
            SmtpCredentials::new(user, token.clone()),
            &[Mechanism::Xoauth2][..],
        ),
    };

    // Who gets it comes from all of To, Cc and Bcc; what they get has no Bcc.
    let envelope = envelope_from_raw(account, raw)?;
    let wire = without_bcc(raw);
    deliver(
        sign_in(
            &account.smtp_host,
            account.smtp_port,
            &tls,
            Some((&login, mechanisms)),
        ),
        &envelope,
        &wire,
        CONNECT_TIME,
        upload_time(wire.len()),
    )
    .await
}

/// Connect, encrypt and sign in. With `Tls::Required` nothing but the greeting
/// goes out before the connection is encrypted, and a server that cannot do
/// that is an error.
async fn sign_in(
    host: &str,
    port: u16,
    tls: &Tls,
    login: Option<(&SmtpCredentials, &[Mechanism])>,
) -> std::result::Result<AsyncSmtpConnection, lettre::transport::smtp::Error> {
    let hello = ClientId::default();
    let mut connection =
        Tokio1Executor::connect(host, port, Some(CONNECT_TIME), &hello, tls).await?;
    if let Some((credentials, mechanisms)) = login {
        connection.auth(mechanisms, credentials).await?;
    }
    Ok(connection)
}

/// To reach the server and sign in.
const CONNECT_TIME: std::time::Duration = std::time::Duration::from_secs(60);

/// How long handing over a message of `bytes` may take: a minute, and more for
/// a large one, down to 32 KB a second — a 25 MB drawing goes out over a slow
/// line, where a flat minute used to cut it off every time.
pub(crate) fn upload_time(bytes: usize) -> std::time::Duration {
    std::time::Duration::from_secs(60 + (bytes / (32 * 1024)) as u64)
}

/// Hand a message over in two steps that fail differently. Not getting through
/// to the server is `network`: the computer is offline, nothing is wrong with
/// the message, and it waits for as long as that takes. A connection that
/// breaks once the message is on its way is `send_interrupted`: it may be the
/// message (a server that hangs up on one it finds too large), so it is only
/// tried so often — also because the server may have taken it after all.
async fn deliver(
    connecting: impl std::future::Future<
        Output = std::result::Result<AsyncSmtpConnection, lettre::transport::smtp::Error>,
    >,
    envelope: &Envelope,
    wire: &[u8],
    connect_time: std::time::Duration,
    upload_time: std::time::Duration,
) -> Result<()> {
    let mut connection = tokio::time::timeout(connect_time, connecting)
        .await
        .map_err(|_| SkimError::other("network", "the mail server did not answer"))?
        .map_err(sign_in_error)?;
    match tokio::time::timeout(upload_time, connection.send(envelope, wire)).await {
        Ok(Ok(_)) => {
            // It is out; a server that is slow to say goodbye changes nothing.
            // Nobody waits for it: until this returns it is not noted that
            // the letter is out, and an app that ends now would send it again.
            tokio::spawn(async move {
                let goodbye = std::time::Duration::from_secs(5);
                let _ = tokio::time::timeout(goodbye, connection.quit()).await;
            });
            Ok(())
        }
        Ok(Err(e)) => Err(delivery_error(e)),
        Err(_) => Err(interrupted("it took too long")),
    }
}

/// The message as its recipients get it: without the `Bcc` header, which
/// would tell every one of them who the blind copies went to. Only the header
/// block is looked at — a body line that happens to begin with "Bcc:" is the
/// writer's own text.
fn without_bcc(raw: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    let mut kept = Vec::with_capacity(raw.len());
    let mut removed = false;
    let mut dropping = false;
    let mut pos = 0;
    while pos < raw.len() {
        let end = raw[pos..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(raw.len(), |i| pos + i + 1);
        let line = &raw[pos..end];
        // The empty line ends the headers; everything after it is the body.
        if line == b"\r\n" || line == b"\n" {
            kept.extend_from_slice(&raw[pos..]);
            break;
        }
        // A line that starts with a space or a tab continues the header
        // above it, and shares its fate.
        if !matches!(line.first(), Some(b' ' | b'\t')) {
            dropping = line
                .iter()
                .position(|b| *b == b':')
                .is_some_and(|colon| line[..colon].trim_ascii().eq_ignore_ascii_case(b"bcc"));
        }
        if dropping {
            removed = true;
        } else {
            kept.extend_from_slice(line);
        }
        pos = end;
    }
    if removed {
        std::borrow::Cow::Owned(kept)
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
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

/// Why the server would not let us in. One that breaks off or does not speak
/// SMTP is as good as not there; a refusal is about the account.
fn sign_in_error(e: lettre::transport::smtp::Error) -> SkimError {
    let code = if e.is_permanent() || e.is_client() {
        "send_sign_in"
    } else {
        "network"
    };
    SkimError::other(code, e.to_string())
}

/// Why a message did not go through once we were in.
fn delivery_error(e: lettre::transport::smtp::Error) -> SkimError {
    if e.is_permanent() {
        SkimError::other("send", format!("server rejected the message: {e}"))
    } else if e.is_transient() {
        // "Not now" is an answer: the message was not taken.
        SkimError::other("send_later", e.to_string())
    } else if e.is_client() {
        SkimError::other("send", e.to_string())
    } else {
        interrupted(&e.to_string())
    }
}

fn interrupted(why: &str) -> SkimError {
    // The composer knows this one by its first words.
    SkimError::other(
        "send_interrupted",
        format!("the connection broke while sending: {why}"),
    )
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
            written: false,
            id: 1,
            account_id: "acct".into(),
            reply_to_message_id: None,
            mode: "new".into(),
            to: "you@example.com".into(),
            cc: String::new(),
            bcc: String::new(),
            subject: "Hi".into(),
            body: "Body text".into(),
            body_html: None,
            origin_message_id: None,
            quote: None,
        }
    }

    fn no_refs() -> OutgoingRefs {
        OutgoingRefs::default()
    }

    fn recipients(raw: &[u8]) -> Vec<String> {
        let mut all: Vec<String> = envelope_from_raw(&account(), raw)
            .unwrap()
            .to()
            .iter()
            .map(|a| a.to_string())
            .collect();
        all.sort();
        all
    }

    #[test]
    fn a_blind_copy_is_delivered_and_nobody_is_told() {
        let mut d = draft();
        d.cc = "cc@example.com".into();
        d.bcc = "boss@example.com, audit@example.com".into();
        let raw = build_message(&account(), &d, &no_refs(), &[], &[], None, false).unwrap();

        // Everyone named is handed the message, the blind ones included.
        assert_eq!(
            recipients(&raw),
            [
                "audit@example.com",
                "boss@example.com",
                "cc@example.com",
                "you@example.com"
            ]
        );

        // What they are handed does not say who the blind ones are.
        let wire = without_bcc(&raw);
        let text = String::from_utf8_lossy(&wire);
        assert!(!text.to_ascii_lowercase().contains("bcc"), "{text}");
        assert!(!text.contains("boss@example.com"), "{text}");
        assert!(!text.contains("audit@example.com"), "{text}");
        let sent = mail_parser::MessageParser::default()
            .parse(&wire[..])
            .unwrap();
        assert!(sent.bcc().is_none());
        assert_eq!(sent.subject(), Some("Hi"));
        assert_eq!(sent.body_text(0).unwrap().trim(), "Body text");
        // Nothing but that header is gone.
        let original = String::from_utf8_lossy(&raw);
        let dropped: Vec<&str> = original.lines().filter(|l| !text.contains(l)).collect();
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(dropped[0].starts_with("Bcc: "), "{dropped:?}");

        // The copy kept under Sent still says who was blind-copied.
        let kept = mail_parser::MessageParser::default()
            .parse(&raw[..])
            .unwrap();
        assert!(kept.bcc().is_some());
    }

    #[test]
    fn a_blind_copy_alone_is_enough_to_deliver_to() {
        let mut d = draft();
        d.to = String::new();
        d.bcc = "boss@example.com".into();
        let raw = build_message(&account(), &d, &no_refs(), &[], &[], None, false).unwrap();
        assert_eq!(recipients(&raw), ["boss@example.com"]);
        assert!(!String::from_utf8_lossy(&without_bcc(&raw)).contains("boss@example.com"));
    }

    #[test]
    fn a_long_list_of_blind_copies_goes_whole() {
        let many: Vec<String> = (0..40)
            .map(|i| format!("colleague-number-{i}@example.com"))
            .collect();
        let mut d = draft();
        d.bcc = many.join(", ");
        let raw = build_message(&account(), &d, &no_refs(), &[], &[], None, false).unwrap();
        assert_eq!(recipients(&raw).len(), 41);

        let wire = without_bcc(&raw);
        let text = String::from_utf8_lossy(&wire);
        assert!(!text.contains("colleague-number-"), "{text}");
        let sent = mail_parser::MessageParser::default()
            .parse(&wire[..])
            .unwrap();
        assert_eq!(sent.subject(), Some("Hi"));
        assert_eq!(
            sent.to().unwrap().first().unwrap().address(),
            Some("you@example.com")
        );
        assert_eq!(sent.body_text(0).unwrap().trim(), "Body text");
    }

    #[test]
    fn only_the_header_is_taken_out_never_a_line_of_the_letter() {
        // No blind copies: the bytes go out as they are.
        let mut d = draft();
        d.body = "Bcc: this line is mine\nbcc:and so is this".into();
        let raw = build_message(&account(), &d, &no_refs(), &[], &[], None, false).unwrap();
        assert!(matches!(without_bcc(&raw), std::borrow::Cow::Borrowed(_)));

        // With one: the header goes, the same words in the body stay.
        d.bcc = "boss@example.com".into();
        let raw = build_message(&account(), &d, &no_refs(), &[], &[], None, false).unwrap();
        let wire = without_bcc(&raw);
        let sent = mail_parser::MessageParser::default()
            .parse(&wire[..])
            .unwrap();
        assert!(sent.bcc().is_none());
        let body = sent.body_text(0).unwrap();
        assert!(body.contains("Bcc: this line is mine"), "{body}");
        assert!(body.contains("bcc:and so is this"), "{body}");

        // However the header is written: folded over several lines, in
        // capitals, with bare line feeds.
        let odd = b"From: a@x.com\nBCC : one@x.com,\n\ttwo@x.com\nSubject: s\n\nBcc: text\n";
        assert_eq!(
            &without_bcc(odd)[..],
            b"From: a@x.com\nSubject: s\n\nBcc: text\n"
        );
    }

    #[test]
    fn a_receipt_is_one_whatever_the_subject_says_and_everything_has_an_id() {
        let subject = "How to fix multipart/mixed errors";
        let receipt = build_read_receipt(&account(), "a@x.com", subject, "1@x.com", "en").unwrap();
        let text = String::from_utf8(receipt).unwrap();
        assert!(text.contains(subject), "{text}");
        assert!(
            text.contains("Content-Type: multipart/report; report-type=disposition-notification"),
            "{text}"
        );
        let answer =
            build_calendar_reply(&account(), "a@x.com", "Accepted", "Yes", "ICS", None).unwrap();
        let goodbye = build_unsubscribe_mail(&account(), "a@x.com", "unsubscribe").unwrap();
        for raw in [text.into_bytes(), answer, goodbye] {
            let id = crate::db::follow_ups::message_id_of(&raw).expect("an id");
            assert!(id.ends_with("@example.com"), "{id}");
        }
    }

    /// What the pretend server does once a message is on its way.
    #[derive(Clone, Copy)]
    enum Then {
        Accept,
        Refuse,
        NotNow,
        TurnAway,
        HangUp,
        SaysNothing,
    }

    /// Just enough of an SMTP server; returns its port and how many
    /// connections it has had.
    async fn smtp_server(then: Then) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut io = BufReader::new(stream);
                    let greeting: &[u8] = match then {
                        Then::TurnAway => b"554 not from here\r\n",
                        _ => b"220 test ESMTP\r\n",
                    };
                    let _ = io.write_all(greeting).await;
                    let mut line = String::new();
                    let mut data = false;
                    while matches!(io.read_line(&mut line).await, Ok(n) if n > 0) {
                        let said = line.trim_end().to_string();
                        line.clear();
                        let reply: &[u8] = if data {
                            if said != "." {
                                continue;
                            }
                            data = false;
                            match then {
                                Then::Accept => b"250 taken\r\n",
                                Then::Refuse => b"552 too large\r\n",
                                Then::NotNow => b"451 try again later\r\n",
                                Then::HangUp => return,
                                Then::SaysNothing | Then::TurnAway => continue,
                            }
                        } else if said.starts_with("DATA") {
                            data = true;
                            b"354 go on\r\n"
                        } else {
                            b"250 ok\r\n"
                        };
                        if io.write_all(reply).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (port, count)
    }

    async fn hand_over(port: u16) -> std::result::Result<(), String> {
        let raw = build_message(&account(), &draft(), &no_refs(), &[], &[], None, false).unwrap();
        let envelope = envelope_from_raw(&account(), &raw).unwrap();
        let second = std::time::Duration::from_secs(1);
        deliver(
            sign_in("127.0.0.1", port, &Tls::None, None),
            &envelope,
            &raw,
            second * 5,
            second,
        )
        .await
        .map_err(|e| e.code().to_string())
    }

    #[tokio::test]
    async fn only_not_getting_through_is_waited_out_for_ever() {
        let (port, connections) = smtp_server(Then::Accept).await;
        assert_eq!(hand_over(port).await, Ok(()));
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "one sign-in, not two"
        );

        // Nobody there: offline.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nobody = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(hand_over(nobody).await, Err("network".into()));

        // There, and it breaks over the message.
        for then in [Then::HangUp, Then::SaysNothing] {
            let (port, _) = smtp_server(then).await;
            assert_eq!(hand_over(port).await, Err("send_interrupted".into()));
        }
        // There, and it says no.
        for (then, code) in [
            (Then::Refuse, "send"),
            (Then::NotNow, "send_later"),
            (Then::TurnAway, "send_sign_in"),
        ] {
            let (port, _) = smtp_server(then).await;
            assert_eq!(hand_over(port).await, Err(code.into()));
        }
    }

    #[tokio::test]
    async fn a_server_without_encryption_never_sees_the_password() {
        let (port, _) = smtp_server(Then::Accept).await;
        let tls = Tls::Required(TlsParameters::new("127.0.0.1".into()).unwrap());
        let login = SmtpCredentials::new("me".into(), "secret".into());
        let refused = sign_in("127.0.0.1", port, &tls, Some((&login, DEFAULT_MECHANISMS)))
            .await
            .err()
            .expect("no STARTTLS, no sign-in");
        assert!(
            refused.to_string().contains("STARTTLS") || refused.is_client(),
            "{refused}"
        );
    }

    #[test]
    fn a_large_message_gets_the_time_it_needs() {
        assert_eq!(upload_time(2_000).as_secs(), 60);
        // 25 MB of drawings, a third more once encoded.
        assert!(upload_time(34 * 1024 * 1024).as_secs() > 15 * 60);
    }

    #[test]
    fn plain_message_has_no_multipart() {
        let raw = build_message(&account(), &draft(), &no_refs(), &[], &[], None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.to_ascii_lowercase().contains("multipart/mixed"));
        assert!(text.contains("Body text"));
    }

    /// The smallest PNG there is: one transparent pixel.
    const PIXEL: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn image(content_id: &str) -> InlineImage {
        InlineImage {
            content_id: content_id.into(),
            filename: "pasted-1.png".into(),
            mime_type: "image/png".into(),
            data: PIXEL.to_vec(),
        }
    }

    /// A draft with a screenshot between two lines of text.
    fn rich_draft() -> Draft {
        Draft {
            body: "Line stopped here:\n\nPlease check. 請確認".into(),
            body_html: Some(
                "Line stopped here:<br><img src=\"cid:shot@skim.local\" alt=\"\"><br>Please check. 請確認"
                    .into(),
            ),
            ..draft()
        }
    }

    /// The message with its `Date:` line taken out — the one header that
    /// differs between two builds of the same draft.
    fn without_date(raw: &[u8]) -> String {
        String::from_utf8_lossy(raw)
            .split_inclusive("\r\n")
            .filter(|line| !line.starts_with("Date: "))
            .collect()
    }

    /// The rule everything else rests on: a draft without an HTML body is
    /// sent as plain mail always was — one text/plain part, these bytes. (The
    /// Content-Type line is the one thing added since: it names the encoding.)
    #[test]
    fn a_plain_draft_goes_out_exactly_as_it_always_has() {
        let raw = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &[],
            &[],
            Some("skim-abc@example.com"),
            false,
        )
        .unwrap();
        assert_eq!(
            without_date(&raw),
            "From: Me <me@example.com>\r\n\
             To: you@example.com\r\n\
             Subject: Hi\r\n\
             Message-ID: <skim-abc@example.com>\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: 7bit\r\n\
             MIME-Version: 1.0\r\n\
             \r\n\
             Body text"
        );

        // Images left staged on the draft (pasted, then deleted from the
        // text) change nothing: without an HTML body they are not looked at.
        let staged = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &[],
            &[image("shot@skim.local")],
            Some("skim-abc@example.com"),
            false,
        )
        .unwrap();
        assert_eq!(without_date(&staged), without_date(&raw));

        // An HTML body with nothing in it is no HTML body.
        for empty in ["", "   ", "<script>alert(1)</script>"] {
            let d = Draft {
                body_html: Some(empty.into()),
                ..draft()
            };
            let same = build_message(
                &account(),
                &d,
                &no_refs(),
                &[],
                &[],
                Some("skim-abc@example.com"),
                false,
            )
            .unwrap();
            assert_eq!(without_date(&same), without_date(&raw), "{empty:?}");
        }

        // With a file attached it is the body and the file, as before: no
        // second version of the body, nothing inline.
        let files = vec![(
            "report.txt".to_string(),
            "text/plain".to_string(),
            b"hello attachment".to_vec(),
        )];
        let with_file = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &files,
            &[image("shot@skim.local")],
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&with_file).to_ascii_lowercase();
        assert_eq!(
            text.matches("content-type: multipart/").count(),
            1,
            "{text}"
        );
        assert!(text.contains("content-type: multipart/mixed"), "{text}");
        for absent in [
            "text/html",
            "multipart/alternative",
            "multipart/related",
            "content-id",
            "image/png",
        ] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
    }

    #[test]
    fn an_image_in_the_body_sends_both_versions_with_the_image_inside() {
        let files = vec![(
            "PO 4411.pdf".to_string(),
            "application/pdf".to_string(),
            b"%PDF-1".to_vec(),
        )];
        // Two images are staged; the body shows only the first.
        let inline = [image("shot@skim.local"), image("deleted@skim.local")];
        let raw = build_message(
            &account(),
            &rich_draft(),
            &no_refs(),
            &files,
            &inline,
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);

        // mixed( alternative( text, related( html, image ) ), file )
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle} in {text}"))
        };
        let order = [
            at("Content-Type: multipart/mixed"),
            at("Content-Type: multipart/alternative"),
            at("Content-Type: text/plain"),
            at("Content-Type: multipart/related"),
            at("Content-Type: text/html"),
            at("Content-Type: image/png"),
            at("Content-Type: application/pdf"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?} in {text}");
        assert!(!text.contains("deleted@skim.local"), "{text}");

        use mail_parser::MimeHeaders;
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        // The text version is the draft's own text, not one derived from the HTML.
        assert!(matches!(
            parsed.text_part(0).map(|p| &p.body),
            Some(mail_parser::PartType::Text(_))
        ));
        assert_eq!(
            parsed
                .body_text(0)
                .unwrap()
                .replace("\r\n", "\n")
                .trim_end(),
            "Line stopped here:\n\nPlease check. 請確認"
        );
        let html = parsed.body_html(0).unwrap();
        assert!(html.contains("<!DOCTYPE html>"), "{html}");
        assert!(
            html.contains("Line stopped here:<br><img src=\"cid:shot@skim.local\""),
            "{html}"
        );
        assert!(html.contains("<br>Please check. 請確認"), "{html}");

        let parts: Vec<_> = parsed.attachments().collect();
        assert_eq!(parts.len(), 2, "{text}");
        let (picture, file) = (parts[0], parts[1]);
        assert_eq!(picture.content_id(), Some("shot@skim.local"));
        assert!(picture.content_disposition().is_some_and(|d| d.is_inline()));
        assert_eq!(picture.content_type().unwrap().ctype(), "image");
        assert_eq!(picture.content_type().unwrap().subtype(), Some("png"));
        assert_eq!(picture.attachment_name(), Some("pasted-1.png"));
        assert_eq!(picture.contents(), PIXEL);
        assert_eq!(file.attachment_name(), Some("PO 4411.pdf"));
        assert!(file
            .content_disposition()
            .is_some_and(|d| d.is_attachment()));
        assert_eq!(file.content_id(), None);
        assert_eq!(file.contents(), b"%PDF-1");

        // What this app makes of its own message when it comes back (the Sent
        // copy, a reply quoting it): the picture belongs to the text, the PDF
        // is the one attachment.
        let ours = crate::mail::parse::parse_body(&raw);
        assert!(ours
            .html
            .as_deref()
            .is_some_and(|h| h.contains("cid:shot@skim.local")));
        assert_eq!(
            ours.text
                .as_deref()
                .map(|t| t.replace("\r\n", "\n"))
                .as_deref()
                .map(str::trim_end),
            Some("Line stopped here:\n\nPlease check. 請確認")
        );
        let kinds: Vec<(Option<&str>, bool)> = ours
            .attachments
            .iter()
            .map(|a| (a.content_id.as_deref(), a.is_inline))
            .collect();
        assert_eq!(kinds, vec![(Some("shot@skim.local"), true), (None, false)]);
        let shown =
            crate::mail::sanitize::sanitize_email_html(ours.html.as_deref().unwrap(), 7, false);
        assert!(
            shown
                .html
                .contains("http://skim-cid.localhost/7/shot%40skim.local"),
            "{}",
            shown.html
        );
        assert_eq!(shown.blocked_images, 0);
    }

    #[test]
    fn an_image_without_attached_files_needs_no_outer_wrapper() {
        let inline = [image("shot@skim.local")];
        let raw = build_message(
            &account(),
            &rich_draft(),
            &no_refs(),
            &[],
            &inline,
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("multipart/mixed"), "{text}");
        let top = text
            .find("Content-Type: multipart/alternative")
            .expect("alternative");
        assert!(
            top < text.find("\r\n\r\n").unwrap(),
            "alternative is the message itself: {text}"
        );
        assert!(text.contains("Content-Type: multipart/related"), "{text}");
        assert!(text.contains("Content-ID: <shot@skim.local>"), "{text}");
        assert!(text.contains("Content-Disposition: inline"), "{text}");
        // Saved to the Drafts folder it is built the same way, recipient or not.
        let mut unaddressed = rich_draft();
        unaddressed.to = String::new();
        let saved = build_message(
            &account(),
            &unaddressed,
            &no_refs(),
            &[],
            &inline,
            None,
            true,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&saved).contains("Content-ID: <shot@skim.local>"));
    }

    #[test]
    fn html_that_shows_none_of_the_drafts_images_is_sent_without_any() {
        // The body points at an image that is not this draft's, and at the
        // web: neither is sent, and nothing is wrapped around the HTML.
        let d = Draft {
            body: "hello".into(),
            body_html: Some(
                "hello<img src=\"cid:not-mine@elsewhere\"><img src=\"https://tracker.example/p.gif\">"
                    .into(),
            ),
            ..draft()
        };
        let raw = build_message(
            &account(),
            &d,
            &no_refs(),
            &[],
            &[image("shot@skim.local")],
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.contains("Content-Type: multipart/alternative"),
            "{text}"
        );
        assert!(text.contains("Content-Type: text/html"), "{text}");
        for absent in [
            "multipart/related",
            "image/png",
            "Content-ID",
            "not-mine",
            "tracker.example",
            "<img",
        ] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
    }

    /// A draft with a table pasted between two lines of text, as the composer
    /// saves it: the cleaned table in the HTML, its rows in the text.
    fn table_draft() -> Draft {
        Draft {
            body: "出貨排程如下：\nItem\tQty\nOutsole GEL-KAYANO 31\t1,200\nPlease confirm. 請確認".into(),
            body_html: Some(
                "出貨排程如下：<table style=\"border-collapse:collapse\"><colgroup>\
                 <col style=\"width:90pt\"><col style=\"width:48pt\"></colgroup><tbody>\
                 <tr><td style=\"border:0.5pt solid #000000;background-color:#ffff00;\
                 font-weight:bold;text-align:center;width:90pt;padding:3px 6px\">Item</td>\
                 <td style=\"border:0.5pt solid #000000;background-color:#ffff00;\
                 font-weight:bold;text-align:center;width:48pt;padding:3px 6px\">Qty</td></tr>\
                 <tr><td style=\"border:0.5pt solid #000000;padding:3px 6px\">Outsole<br>GEL-KAYANO 31</td>\
                 <td style=\"border:0.5pt solid #000000;text-align:right;padding:3px 6px\">\
                 <a href=\"https://example.com/po/4411\">1,200</a></td></tr>\
                 </tbody></table>Please confirm. 請確認"
                    .into(),
            ),
            ..draft()
        }
    }

    #[test]
    fn a_table_in_the_body_sends_the_text_and_the_table() {
        // An image is staged on the draft (pasted, then deleted): the body
        // does not show it, so it is not sent and nothing is wrapped for it.
        let raw = build_message(
            &account(),
            &table_draft(),
            &no_refs(),
            &[],
            &[image("deleted@skim.local")],
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);

        // alternative( text, html ) — and that is the whole message.
        let top = text
            .find("Content-Type: multipart/alternative")
            .expect("alternative");
        assert!(top < text.find("\r\n\r\n").unwrap(), "{text}");
        assert_eq!(
            text.matches("Content-Type: multipart/").count(),
            1,
            "{text}"
        );
        assert!(
            text.find("Content-Type: text/plain").unwrap()
                < text.find("Content-Type: text/html").unwrap(),
            "{text}"
        );
        for absent in [
            "multipart/related",
            "multipart/mixed",
            "image/png",
            "Content-ID",
            "deleted@skim.local",
        ] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }

        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(parsed.attachments().count(), 0);
        // The text version: a line per row, a tab between cells.
        assert_eq!(
            parsed
                .body_text(0)
                .unwrap()
                .replace("\r\n", "\n")
                .trim_end(),
            "出貨排程如下：\nItem\tQty\nOutsole GEL-KAYANO 31\t1,200\nPlease confirm. 請確認"
        );
        let html = parsed.body_html(0).unwrap();
        assert!(html.contains("<!DOCTYPE html>"), "{html}");
        assert!(html.contains("charset=utf-8"), "{html}");
        for kept in [
            "出貨排程如下：<table style=\"border-collapse:collapse;font-family:",
            "<colgroup><col style=\"width:90pt\"><col style=\"width:48pt\"></colgroup>",
            "<td style=\"border:0.5pt solid #000000;background-color:#ffff00;\
             font-weight:bold;text-align:center;width:90pt;padding:3px 6px\">Item</td>",
            "<td style=\"border:0.5pt solid #000000;padding:3px 6px\">Outsole<br>GEL-KAYANO 31</td>",
            "<a href=\"https://example.com/po/4411\" rel=\"noopener noreferrer\">1,200</a>",
            "</tbody></table>Please confirm. 請確認",
        ] {
            assert!(html.contains(kept), "{kept} was lost from {html}");
        }

        // What this app makes of its own message when it comes back (the
        // Sent copy): the table is there, lines, fill and all.
        let ours = crate::mail::parse::parse_body(&raw);
        assert!(ours.attachments.is_empty());
        assert_eq!(
            ours.text
                .as_deref()
                .map(|t| t.replace("\r\n", "\n"))
                .as_deref()
                .map(str::trim_end),
            Some("出貨排程如下：\nItem\tQty\nOutsole GEL-KAYANO 31\t1,200\nPlease confirm. 請確認")
        );
        let shown =
            crate::mail::sanitize::sanitize_email_html(ours.html.as_deref().unwrap(), 7, false);
        assert_eq!(shown.blocked_images, 0);
        for kept in [
            "出貨排程如下：<table style=\"border-collapse:collapse;font-family:",
            "<col style=\"width:90pt\">",
            "<td style=\"border:0.5pt solid #000000;background-color:#ffff00;\
             font-weight:bold;text-align:center;width:90pt;padding:3px 6px\">Item</td>",
            "Outsole<br>GEL-KAYANO 31</td>",
            "<a href=\"https://example.com/po/4411\" rel=\"noopener noreferrer\">1,200</a>",
            "Please confirm. 請確認",
        ] {
            assert!(
                shown.html.contains(kept),
                "{kept} was lost from {}",
                shown.html
            );
        }
        assert!(!shown.html.contains("<style"), "{}", shown.html);

        // Saved to the Drafts folder it is built the same way, recipient or
        // not; and with a file attached, the file goes around both versions.
        let mut unaddressed = table_draft();
        unaddressed.to = String::new();
        let saved =
            build_message(&account(), &unaddressed, &no_refs(), &[], &[], None, true).unwrap();
        assert!(String::from_utf8_lossy(&saved).contains("multipart/alternative"));
        let files = vec![(
            "PO 4411.pdf".to_string(),
            "application/pdf".to_string(),
            b"%PDF-1".to_vec(),
        )];
        let with_file = build_message(
            &account(),
            &table_draft(),
            &no_refs(),
            &files,
            &[],
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&with_file);
        let order = [
            text.find("Content-Type: multipart/mixed").unwrap(),
            text.find("Content-Type: multipart/alternative").unwrap(),
            text.find("Content-Type: text/plain").unwrap(),
            text.find("Content-Type: text/html").unwrap(),
            text.find("Content-Type: application/pdf").unwrap(),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?} in {text}");
        assert!(!text.contains("multipart/related"), "{text}");
    }

    #[test]
    fn a_table_and_an_image_go_out_together() {
        let mut d = table_draft();
        d.body_html = Some(format!(
            "<img src=\"cid:shot@skim.local\" alt=\"\"><br>{}",
            d.body_html.unwrap()
        ));
        let inline = [image("shot@skim.local"), image("deleted@skim.local")];
        let raw = build_message(&account(), &d, &no_refs(), &[], &inline, None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        // alternative( text, related( html, image ) )
        let order = [
            text.find("Content-Type: multipart/alternative").unwrap(),
            text.find("Content-Type: text/plain").unwrap(),
            text.find("Content-Type: multipart/related").unwrap(),
            text.find("Content-Type: text/html").unwrap(),
            text.find("Content-Type: image/png").unwrap(),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?} in {text}");
        assert!(!text.contains("multipart/mixed"), "{text}");
        assert!(!text.contains("deleted@skim.local"), "{text}");

        use mail_parser::MimeHeaders;
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let html = parsed.body_html(0).unwrap();
        let picture = html
            .find("<img src=\"cid:shot@skim.local\"")
            .expect("image");
        let table = html.find("<table ").expect("table");
        assert!(picture < table, "{html}");
        assert!(html.contains("background-color:#ffff00"), "{html}");
        let parts: Vec<_> = parsed.attachments().collect();
        assert_eq!(parts.len(), 1, "{text}");
        assert_eq!(parts[0].content_id(), Some("shot@skim.local"));
        assert_eq!(parts[0].contents(), PIXEL);

        let ours = crate::mail::parse::parse_body(&raw);
        let shown =
            crate::mail::sanitize::sanitize_email_html(ours.html.as_deref().unwrap(), 7, false);
        assert!(
            shown
                .html
                .contains("http://skim-cid.localhost/7/shot%40skim.local"),
            "{}",
            shown.html
        );
        assert!(shown.html.contains("<table "), "{}", shown.html);
    }

    #[test]
    fn every_message_leaves_with_an_id_of_its_own() {
        let build =
            || build_message(&account(), &draft(), &no_refs(), &[], &[], None, false).unwrap();
        let (first, second) = (build(), build());
        let id = crate::db::follow_ups::message_id_of(&first).expect("an id");
        // Ours to recognise later: random, at the sender's mail domain.
        let (local, domain) = id.split_once('@').expect("local@domain");
        assert_eq!(domain, "example.com");
        assert_eq!(local.len(), 32);
        assert!(local.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
        assert!(
            String::from_utf8_lossy(&first).contains(&format!("Message-ID: <{id}>\r\n")),
            "{}",
            String::from_utf8_lossy(&first)
        );
        // Exactly one such header, and a different id the next time.
        assert_eq!(
            String::from_utf8_lossy(&first)
                .matches("Message-ID:")
                .count(),
            1
        );
        assert_ne!(Some(id), crate::db::follow_ups::message_id_of(&second));
        // An id that was given is kept, not replaced.
        let given = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &[],
            &[],
            Some("<kept@example.com>"),
            false,
        )
        .unwrap();
        assert_eq!(
            crate::db::follow_ups::message_id_of(&given).as_deref(),
            Some("kept@example.com")
        );
        // An address with nothing usable after the @ still gets an id.
        for (sender, domain) in [
            ("me@Example.COM", "example.com"),
            ("nobody", "skim.local"),
            ("a@b c", "skim.local"),
        ] {
            assert!(
                new_message_id(sender).ends_with(&format!("@{domain}")),
                "{sender}"
            );
        }
    }

    #[test]
    fn plain_mail_says_it_is_utf8() {
        let chinese = Draft {
            body: "您好，請確認出貨排程。謝謝".into(),
            ..draft()
        };
        let raw = build_message(&account(), &chinese, &no_refs(), &[], &[], None, false).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "{text}"
        );
        // Declared once, and still a single part.
        assert_eq!(text.matches("Content-Type:").count(), 1, "{text}");
        // Any reader gets the words back.
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(
            parsed.body_text(0).as_deref().map(str::trim),
            Some("您好，請確認出貨排程。謝謝")
        );
    }

    #[test]
    fn a_receipt_is_asked_for_only_when_the_draft_says_so() {
        let plain = build_message(&account(), &draft(), &no_refs(), &[], &[], None, false).unwrap();
        assert!(!String::from_utf8_lossy(&plain)
            .to_ascii_lowercase()
            .contains("disposition-notification"));
        let refs = OutgoingRefs {
            receipt: true,
            ..Default::default()
        };
        let asking = build_message(&account(), &draft(), &refs, &[], &[], None, false).unwrap();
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
        let raw = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &attachments,
            &[],
            None,
            false,
        )
        .unwrap();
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
        let raw = build_message(
            &account(),
            &draft(),
            &no_refs(),
            &attachments,
            &[],
            None,
            false,
        )
        .unwrap();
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
        assert!(build_message(&account(), &d, &no_refs(), &[], &[], None, false).is_err());
        // Saving to the Drafts folder allows it (work-in-progress, no To yet).
        let raw = build_message(&account(), &d, &no_refs(), &[], &[], None, true).unwrap();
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

    fn read(raw: &str) -> (Vec<(Option<String>, String)>, Vec<String>) {
        let (found, bad) = parse_recipients(raw);
        (
            found
                .into_iter()
                .map(|m| (m.name, m.email.to_string()))
                .collect(),
            bad,
        )
    }

    #[test]
    fn recipients_are_read_however_they_are_separated() {
        for raw in [
            "a@x.com, b@y.com",
            "a@x.com;b@y.com;",
            "a@x.com；b@y.com",
            "a@x.com，b@y.com，",
            "a@x.com、b@y.com",
            "a@x.com b@y.com",
            "a@x.com\r\nb@y.com",
            " a@x.com ,, ;  b@y.com",
            "<a@x.com> <b@y.com>",
        ] {
            let (found, bad) = read(raw);
            let addresses: Vec<&str> = found.iter().map(|(_, a)| a.as_str()).collect();
            assert_eq!(addresses, ["a@x.com", "b@y.com"], "{raw}");
            assert!(bad.is_empty(), "{raw}: {bad:?}");
        }
        assert_eq!(read(""), (vec![], vec![]));
        assert_eq!(read(" ，； "), (vec![], vec![]));
    }

    #[test]
    fn a_name_with_a_comma_in_it_stays_one_person() {
        let (found, bad) = read(
            "\"Doe, John\" <john@x.com>; Lin, Kiya (PCG) <kiya@x.com>; 王小明 <ming@x.com>, \
             \"A \\\"B\\\" C\" <abc@x.com>",
        );
        assert!(bad.is_empty(), "{bad:?}");
        let expected = [
            ("Doe, John", "john@x.com"),
            ("Lin, Kiya (PCG)", "kiya@x.com"),
            ("王小明", "ming@x.com"),
            ("A \"B\" C", "abc@x.com"),
        ]
        .map(|(n, a)| (Some(n.to_string()), a.to_string()));
        assert_eq!(found, expected);
    }

    #[test]
    fn nobody_disappears_into_the_name_of_the_next_one() {
        for raw in [
            "王小明；林小華 <lin@x.com>",
            "王小明、林小華 <lin@x.com>",
            "王小明\n林小華 <lin@x.com>",
            "王小明;, 林小華 <lin@x.com>",
        ] {
            let (found, bad) = read(raw);
            assert_eq!(
                found,
                [(Some("林小華".into()), "lin@x.com".into())],
                "{raw}"
            );
            assert_eq!(bad, ["王小明"], "{raw}");
        }
        // Some programs put the address in the name's place.
        let (found, bad) = read("kiya@x.com <Kiya@x.com>, (ann@x.com) <ann@x.com>");
        assert_eq!((found.len(), bad.len()), (2, 0));
    }

    #[test]
    fn what_is_not_an_address_is_named_not_dropped() {
        for (raw, wrong) in [
            ("andy, a@x.com", "andy"),
            ("a@x.com, andy", "andy"),
            ("a@x.com, Andy b@y.com", "Andy b@y.com"),
            ("a@x.com, b@y.com.", "b@y.com."),
            ("a@x.com, Bob <bob>", "Bob <bob>"),
            ("a@x.com, \"Bob", "\"Bob"),
            ("a@x.com; 王小明", "王小明"),
            (
                "a@x.com, boss@y.com Amy <amy@x.com>",
                "boss@y.com Amy <amy@x.com>",
            ),
        ] {
            let (found, bad) = read(raw);
            assert_eq!(found, [(None, "a@x.com".into())], "{raw}");
            assert_eq!(bad, [wrong], "{raw}");
            // Not sent to the others behind the writer's back.
            let mut d = draft();
            d.cc = raw.into();
            let e = build_message(&account(), &d, &no_refs(), &[], &[], None, false).unwrap_err();
            assert_eq!(e.code(), "recipient");
            assert!(e.to_string().contains(wrong), "{e}");
            // Putting the draft away works all the same.
            assert!(build_message(&account(), &d, &no_refs(), &[], &[], None, true).is_ok());
        }
    }

    #[test]
    fn any_display_name_can_send_and_be_written_to() {
        for name in [
            "Lin, Kiya (PCG)",
            "John (IT) Doe",
            "IT: Support @ HQ",
            "Ann [PCG] <x>",
            "O\"Brien \\ Co",
            "王小明, 資訊部",
        ] {
            let mut a = account();
            a.display_name = Some(name.into());
            let mut d = draft();
            d.to = format!(
                "\"{}\" <you@example.com>",
                name.replace('\\', "\\\\").replace('"', "\\\"")
            );
            let raw = build_message(&a, &d, &no_refs(), &[], &[], None, false).unwrap();
            let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
            let from = parsed.from().unwrap().first().unwrap();
            assert_eq!(from.name(), Some(name));
            assert_eq!(from.address(), Some("me@example.com"));
            let to = parsed.to().unwrap().first().unwrap();
            assert_eq!(to.name(), Some(name));
            assert_eq!(recipients(&raw), ["you@example.com"], "{name}");
        }
        // A line break in a name cannot start a header of its own.
        let mut a = account();
        a.display_name = Some("Me\r\nBcc: x@y.com".into());
        let raw = build_message(&a, &draft(), &no_refs(), &[], &[], None, false).unwrap();
        assert_eq!(recipients(&raw), ["you@example.com"]);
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

    // ---- A reply or forward that quotes its original with its formatting ----

    const LOGO: &str = "0123456789abcdef0123456789abcdef@skim.local";

    fn logo() -> InlineImage {
        InlineImage {
            content_id: LOGO.into(),
            filename: "logo.png".into(),
            mime_type: "image/png".into(),
            data: PIXEL.to_vec(),
        }
    }

    /// The quote of a message with a table and its sender's logo, as it is
    /// stored on the draft.
    fn quote() -> Quote {
        Quote {
            html: format!(
                "<p>Dear Alex, schedule <b>confirmed</b>:</p>\
                 <table border=\"1\" style=\"border-collapse:collapse\"><tbody>\
                 <tr><th bgcolor=\"#dddddd\">Item</th><th>Qty</th></tr>\
                 <tr><td>Outsole</td><td align=\"right\">1,200</td></tr></tbody></table>\
                 <p>Regards,<br>Kiya<br><img src=\"cid:{LOGO}\" alt=\"ASICS\" width=\"120\"></p>"
            ),
            text: "\n\nOn 2026-12-23 09:14, Kiya <kiya@asics.com> wrote:\n\
                   > Dear Alex, schedule confirmed:\n> Item\tQty\n> Outsole\t1,200\n> Regards,\n> Kiya\n"
                .into(),
            head: "On 2026-12-23 09:14, Kiya <kiya@asics.com> wrote:".into(),
            on: true,
        }
    }

    fn quoting(quote: Quote) -> OutgoingRefs {
        OutgoingRefs {
            in_reply_to: Some("<po-1@asics.com>".into()),
            references: vec!["<po-0@asics.com>".into(), "<po-1@asics.com>".into()],
            receipt: false,
            quote: Some(quote),
        }
    }

    /// A reply as typed: plain text over a signature.
    fn reply_draft() -> Draft {
        Draft {
            subject: "Re: Schedule".into(),
            body: "Noted, thanks. 收到，謝謝\n  - ship Friday\n\n-- \nAlex".into(),
            ..draft()
        }
    }

    /// The text of a part, line ends as `\n`.
    fn unix(text: &str) -> String {
        text.replace("\r\n", "\n")
    }

    /// What this app shows of a message it built, once received: the HTML
    /// cleaned for the reading pane, and the attachments as it files them.
    fn as_read(raw: &[u8]) -> (String, Vec<(Option<String>, bool)>) {
        let ours = crate::mail::parse::parse_body(raw);
        let shown = crate::mail::sanitize::sanitize_email_html(
            ours.html.as_deref().expect("an HTML part"),
            7,
            false,
        );
        assert_eq!(shown.blocked_images, 0, "{}", shown.html);
        (
            shown.html,
            ours.attachments
                .iter()
                .map(|a| (a.content_id.clone(), a.is_inline))
                .collect(),
        )
    }

    #[test]
    fn a_plain_reply_with_a_quote_sends_both_versions() {
        let raw = build_message(
            &account(),
            &reply_draft(),
            &quoting(quote()),
            &[],
            &[logo(), image("staged-and-unused@skim.local")],
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        // alternative( text, related( html, logo ) ) — the body is plain
        // text, and the message has an HTML version all the same.
        let at = |needle: &str| {
            text.find(needle)
                .unwrap_or_else(|| panic!("{needle} in {text}"))
        };
        let order = [
            at("Content-Type: multipart/alternative"),
            at("Content-Type: text/plain"),
            at("Content-Type: multipart/related"),
            at("Content-Type: text/html"),
            at("Content-Type: image/png"),
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?} in {text}");
        assert!(!text.contains("multipart/mixed"), "{text}");
        assert!(!text.contains("staged-and-unused"), "{text}");
        assert!(text.contains("In-Reply-To: <po-1@asics.com>"), "{text}");
        assert!(
            text.contains("References: <po-0@asics.com> <po-1@asics.com>"),
            "{text}"
        );

        use mail_parser::MimeHeaders;
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        // The text version: what was typed, then the original as `> ` lines.
        assert_eq!(
            unix(&parsed.body_text(0).unwrap()).trim_end(),
            "Noted, thanks. 收到，謝謝\n  - ship Friday\n\n-- \nAlex\n\n\
             On 2026-12-23 09:14, Kiya <kiya@asics.com> wrote:\n\
             > Dear Alex, schedule confirmed:\n> Item\tQty\n> Outsole\t1,200\n> Regards,\n> Kiya"
        );
        // The HTML version: the typed text written out literally, the head
        // line, and the original in a quote block.
        let html = parsed.body_html(0).unwrap();
        assert!(html.starts_with("<!DOCTYPE html>"), "{html}");
        let (own, quoted) = html.split_once("<blockquote").expect("a quote block");
        assert!(
            own.contains(
                ">Noted, thanks. 收到，謝謝<br>&nbsp;&nbsp;- ship Friday<br><br>-- <br>Alex</div>"
            ),
            "{own}"
        );
        assert!(
            own.contains("><br>On 2026-12-23 09:14, Kiya &lt;kiya@asics.com&gt; wrote:</div>"),
            "{own}"
        );
        assert!(!own.contains("&gt; Dear Alex"), "{own}");
        assert!(
            quoted.starts_with(
                " style=\"margin:0 0 0 0.8ex;border-left:1px solid #cccccc;padding-left:1ex;"
            ),
            "{quoted}"
        );
        for kept in [
            "<p>Dear Alex, schedule <b>confirmed</b>:</p>",
            "<table border=\"1\" style=\"border-collapse:collapse\">",
            "<th bgcolor=\"#dddddd\">Item</th>",
            "<td align=\"right\">1,200</td>",
            &format!("<img src=\"cid:{LOGO}\" alt=\"ASICS\" width=\"120\">"),
        ] {
            assert!(quoted.contains(kept), "{kept} in {quoted}");
        }
        assert!(
            html.trim_end().ends_with("</blockquote></body></html>"),
            "{html}"
        );

        let parts: Vec<_> = parsed.attachments().collect();
        assert_eq!(parts.len(), 1, "{text}");
        assert_eq!(parts[0].content_id(), Some(LOGO));
        assert!(parts[0]
            .content_disposition()
            .is_some_and(|d| d.is_inline()));
        assert_eq!(parts[0].contents(), PIXEL);

        // Received by this app: the quote is a quote, its table a table, its
        // logo the one picture — inline, not a file.
        let (shown, files) = as_read(&raw);
        assert_eq!(files, vec![(Some(LOGO.to_string()), true)]);
        for kept in [
            "<blockquote style=\"margin:0 0 0 0.8ex;border-left:1px solid #cccccc;padding-left:1ex;",
            "<table border=\"1\" style=\"border-collapse:collapse\">",
            "<b>confirmed</b>",
            "http://skim-cid.localhost/7/0123456789abcdef0123456789abcdef%40skim.local",
            "Noted, thanks. 收到，謝謝<br>",
        ] {
            assert!(shown.contains(kept), "{kept} in {shown}");
        }
        assert_eq!(
            crate::mail::sanitize::outside_blockquotes(&shown),
            "Noted, thanks. 收到，謝謝&nbsp;&nbsp;- ship Friday-- Alex\
             On 2026-12-23 09:14, Kiya &lt;kiya@asics.com&gt; wrote:"
        );
    }

    #[test]
    fn a_reply_with_a_picture_of_its_own_sends_that_and_the_quotes() {
        let files = vec![(
            "PO 4411.pdf".to_string(),
            "application/pdf".to_string(),
            b"%PDF-1".to_vec(),
        )];
        // Staged: the body's screenshot, the quote's logo, one deleted.
        let inline = [
            logo(),
            image("deleted@skim.local"),
            image("shot@skim.local"),
        ];
        let raw = build_message(
            &account(),
            &rich_draft(),
            &quoting(quote()),
            &files,
            &inline,
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        // mixed( alternative( text, related( html, shot, logo ) ), file )
        assert_eq!(
            text.matches("Content-Type: multipart/").count(),
            3,
            "{text}"
        );
        assert_eq!(text.matches("Content-Type: image/png").count(), 2, "{text}");
        assert!(!text.contains("deleted@skim.local"), "{text}");

        use mail_parser::MimeHeaders;
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let parts: Vec<_> = parsed.attachments().collect();
        // The body's picture first — the order the message shows them in.
        let ids: Vec<_> = parts.iter().map(|p| p.content_id()).collect();
        assert_eq!(ids, vec![Some("shot@skim.local"), Some(LOGO), None]);
        assert!(parts[0]
            .content_disposition()
            .is_some_and(|d| d.is_inline()));
        assert!(parts[1]
            .content_disposition()
            .is_some_and(|d| d.is_inline()));
        assert!(parts[2]
            .content_disposition()
            .is_some_and(|d| d.is_attachment()));
        assert_eq!(parts[2].attachment_name(), Some("PO 4411.pdf"));

        let html = parsed.body_html(0).unwrap();
        let (own, quoted) = html.split_once("<blockquote").unwrap();
        assert!(
            own.contains("Line stopped here:<br><img src=\"cid:shot@skim.local\""),
            "{own}"
        );
        assert!(!own.contains(LOGO), "{own}");
        assert!(quoted.contains(&format!("cid:{LOGO}")), "{quoted}");
        assert!(!quoted.contains("shot@skim.local"), "{quoted}");
        assert_eq!(
            unix(&parsed.body_text(0).unwrap()).trim_end(),
            format!("{}{}", rich_draft().body, quote().text).trim_end()
        );

        let (shown, files) = as_read(&raw);
        assert_eq!(
            files,
            vec![
                (Some("shot@skim.local".to_string()), true),
                (Some(LOGO.to_string()), true),
                (None, false)
            ]
        );
        assert_eq!(
            shown.matches("http://skim-cid.localhost/7/").count(),
            2,
            "{shown}"
        );

        // A pasted table over a quote: the body's table is the composer's,
        // the quote's is the original's, both arrive.
        let raw = build_message(
            &account(),
            &table_draft(),
            &quoting(quote()),
            &[],
            &inline,
            None,
            false,
        )
        .unwrap();
        let (shown, files) = as_read(&raw);
        assert_eq!(shown.matches("<table").count(), 2, "{shown}");
        assert_eq!(files, vec![(Some(LOGO.to_string()), true)]);
    }

    #[test]
    fn a_quote_that_is_switched_off_is_not_sent() {
        let off = Quote {
            on: false,
            ..quote()
        };
        // Plain body: the very bytes of a plain message — no HTML, no quote
        // text, no picture, though the logo is still staged on the draft.
        let build = |draft: &Draft, refs: &OutgoingRefs, inline: &[InlineImage]| {
            without_date(
                &build_message(
                    &account(),
                    draft,
                    refs,
                    &[],
                    inline,
                    Some("skim-abc@example.com"),
                    false,
                )
                .unwrap(),
            )
        };
        let plain = build(&draft(), &quoting(off.clone()), &[logo()]);
        assert_eq!(
            plain,
            "From: Me <me@example.com>\r\n\
             To: you@example.com\r\n\
             Subject: Hi\r\n\
             Message-ID: <skim-abc@example.com>\r\n\
             In-Reply-To: <po-1@asics.com>\r\n\
             References: <po-0@asics.com> <po-1@asics.com>\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: 7bit\r\n\
             MIME-Version: 1.0\r\n\
             \r\n\
             Body text"
        );
        let unquoted = OutgoingRefs {
            quote: None,
            ..quoting(off.clone())
        };
        assert_eq!(plain, build(&draft(), &unquoted, &[]));

        // A body with a picture: that picture, and nothing of the quote.
        let raw = build_message(
            &account(),
            &rich_draft(),
            &quoting(off),
            &[],
            &[logo(), image("shot@skim.local")],
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert_eq!(text.matches("Content-Type: image/png").count(), 1, "{text}");
        assert!(text.contains("Content-ID: <shot@skim.local>"), "{text}");
        for absent in [LOGO, "blockquote", "wrote:", "Dear Alex", "Outsole"] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert_eq!(
            unix(&parsed.body_text(0).unwrap()).trim_end(),
            rich_draft().body
        );
        // Received by this app: the body and its picture, no quote block.
        let (shown, files) = as_read(&raw);
        assert_eq!(files, vec![(Some("shot@skim.local".to_string()), true)]);
        assert!(!shown.contains("<blockquote"), "{shown}");
        assert!(shown.contains("Line stopped here:<br>"), "{shown}");
    }

    #[test]
    fn a_quote_goes_out_with_a_draft_saved_to_the_server_too() {
        // `save_draft` builds through the same function, recipient or not.
        let mut unaddressed = reply_draft();
        unaddressed.to = String::new();
        let raw = build_message(
            &account(),
            &unaddressed,
            &quoting(quote()),
            &[],
            &[logo()],
            Some("skim-abc@example.com"),
            true,
        )
        .unwrap();
        let (shown, files) = as_read(&raw);
        assert!(shown.contains("<blockquote"), "{shown}");
        assert_eq!(files, vec![(Some(LOGO.to_string()), true)]);
        // And a read receipt is asked for as on any other message.
        let refs = OutgoingRefs {
            receipt: true,
            ..quoting(quote())
        };
        let asking = build_message(
            &account(),
            &reply_draft(),
            &refs,
            &[],
            &[logo()],
            None,
            false,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&asking)
            .contains("Disposition-Notification-To: <me@example.com>\r\n"));
        assert_eq!(
            crate::mail::parse::receipt_facts(&asking)
                .wanted_by
                .as_deref(),
            Some("me@example.com")
        );
    }

    #[test]
    fn what_is_stored_as_a_quote_is_cleaned_again_before_it_is_sent() {
        // A row that holds what the cleaner would never have written.
        let tampered = Quote {
            html: format!(
                "<p onclick=\"steal()\">words</p><script>alert(1)</script>\
                 <img src=\"cid:{LOGO}\"><img src=\"cid:not-this-drafts@skim.local\">\
                 <img src=\"https://tracker.example/open.gif\">\
                 <a href=\"javascript:alert(1)\">x</a><iframe src=\"https://evil.example\"></iframe>\
                 <form action=\"https://evil.example\"><input name=\"p\"></form>\
                 <style>p{{background:url(https://evil.example/t.png)}}</style>\
                 <link rel=\"stylesheet\" href=\"https://evil.example/x.css\">\
                 </blockquote></div></body></html>ESCAPED"
            ),
            ..quote()
        };
        let raw = build_message(
            &account(),
            &reply_draft(),
            &quoting(tampered),
            &[],
            // The other image is staged on some other draft, not this one.
            &[logo()],
            None,
            false,
        )
        .unwrap();
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        let html = parsed.body_html(0).unwrap().to_lowercase();
        for never in [
            "<script",
            "alert(",
            "onclick",
            "steal",
            "javascript:",
            "<iframe",
            "<form",
            "<input",
            "<style",
            "<link",
            "evil.example",
            "tracker.example",
            "not-this-drafts",
            "url(",
        ] {
            assert!(!html.contains(never), "{never} in {html}");
        }
        assert_eq!(html.matches("<img").count(), 1, "{html}");
        use mail_parser::MimeHeaders;
        let ids: Vec<_> = parsed.attachments().map(|p| p.content_id()).collect();
        assert_eq!(ids, vec![Some(LOGO)]);
        // The word after the attempt to close the block is still in it.
        let outside = crate::mail::sanitize::outside_blockquotes(&parsed.body_html(0).unwrap());
        assert!(
            !outside.contains("ESCAPED") && !outside.contains("words"),
            "{outside}"
        );
        assert!(outside.contains("Alex"), "{outside}");
        // Nothing of it reached the headers or opened a part of its own.
        let text = String::from_utf8_lossy(&raw);
        assert_eq!(text.matches("Content-Type: text/html").count(), 1, "{text}");
        assert_eq!(
            text.matches("Content-Type: multipart/").count(),
            2,
            "{text}"
        );
    }

    #[test]
    fn a_quote_with_nothing_to_show_as_html_still_goes_out_as_text() {
        let empty = Quote {
            html: "<script>alert(1)</script>".into(),
            ..quote()
        };
        let raw = build_message(
            &account(),
            &reply_draft(),
            &quoting(empty),
            &[],
            &[],
            None,
            false,
        )
        .unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(
            !text.contains("text/html") && !text.contains("multipart/"),
            "{text}"
        );
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert!(
            unix(&parsed.body_text(0).unwrap())
                .contains("Alex\n\nOn 2026-12-23 09:14, Kiya <kiya@asics.com> wrote:\n> Dear Alex"),
            "{text}"
        );
    }

    #[test]
    fn a_sender_cannot_write_headers_or_parts_through_the_quote() {
        // Lines that would be headers or part boundaries if they ever
        // reached the message unencoded.
        let hostile = Quote {
            html: "<p>x</p>\r\n\r\n--boundary\r\nContent-Type: text/html\r\n\r\n<script>alert(1)</script>\r\nBcc: victim@example.com\r\n<pre>\r\n.\r\nMAIL FROM:&lt;a@b.c&gt;\r\n</pre>".into(),
            text: "\n\nOn x wrote:\n> x\n> --boundary\n> Bcc: victim@example.com\n".into(),
            head: "On 2026-12-23, Eve\r\nBcc: victim@example.com\r\n\r\n<eve@evil.example> wrote:".into(),
            on: true,
        };
        let raw = build_message(
            &account(),
            &reply_draft(),
            &quoting(hostile),
            &[],
            &[],
            None,
            false,
        )
        .unwrap();
        let headers = mail_parser::MessageParser::default()
            .parse_headers(&raw[..])
            .unwrap();
        assert!(headers.bcc().is_none());
        let parsed = mail_parser::MessageParser::default().parse(&raw).unwrap();
        assert!(parsed.bcc().is_none());
        assert_eq!(parsed.attachments().count(), 0);
        assert_eq!(parsed.text_body.len(), 1);
        assert_eq!(parsed.html_body.len(), 1);
        // The envelope the message is submitted with names the one recipient.
        let envelope = envelope_from_raw(&account(), &raw).unwrap();
        assert_eq!(envelope.to().len(), 1);
        assert_eq!(envelope.to()[0].to_string(), "you@example.com");
        let html = parsed.body_html(0).unwrap();
        assert!(!html.contains("<script"), "{html}");
    }

    /// what a Chinese keyboard leaves beside or inside an address.
    #[test]
    fn an_address_the_server_cannot_take_is_named_at_send() {
        let mut wrong = Vec::new();
        for raw in [
            "王小明ann@x.com",
            "收件者：ann@x.com",
            "ann@x.com。",
            "ann@x。com",
            "ａnn@x.com",
            "王小明＜ann@x.com＞",
            "ann@x.com）",
            "（ann@x.com",
            "《ann@x.com》",
            "ann＠x.com",
            "mailto:ann@x.com",
            "ann@x.com\u{200b}",
            "\u{feff}ann@x.com",
            "ann@localhost",
        ] {
            let (found, _) = read(raw);
            if let Some((_, a)) = found.first() {
                let mut d = draft();
                d.to = raw.into();
                let env = build_message(&account(), &d, &no_refs(), &[], &[], None, false)
                    .and_then(|raw| envelope_from_raw(&account(), &raw));
                println!(
                    "    envelope {:?}",
                    env.as_ref()
                        .map(|e| e.to().to_vec())
                        .map_err(|e| e.to_string())
                );
                if !a.is_ascii() || a != "ann@x.com" && !a.starts_with("ann@localhost") {
                    wrong.push(raw);
                }
            }
        }
        assert!(wrong.is_empty(), "taken for addresses: {wrong:?}");
    }

    /// whoever is read from the field is who the letter is handed over for.
    #[test]
    fn everybody_in_the_field_is_in_the_envelope() {
        let names = [
            "王小明",
            "林小華（採購）",
            "Lin, Kiya (PCG)",
            "=?utf-8?q?x?=",
            "a\\b",
            "O'Neil \"Q\"",
            "IT: Support; @ HQ",
            "ann@y.com",
            "Budi Santoso, S.T., M.M.",
            "🐕 柴",
            "x".repeat(200).leak(),
            "王".repeat(90).leak(),
            "<b@z.com>",
            "a  b",
            "Group: one",
        ];
        for n in [1usize, 3, 40, 300] {
            let mut d = draft();
            let one = |i: usize| {
                let name = names[i % names.len()]
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"");
                format!("\"{name}\" <p{i}@example.com>")
            };
            d.to = (0..n).map(one).collect::<Vec<_>>().join("；");
            d.cc = (n..2 * n).map(one).collect::<Vec<_>>().join("\n");
            d.bcc = (2 * n..3 * n).map(one).collect::<Vec<_>>().join(", ");
            let raw = build_message(&account(), &d, &no_refs(), &[], &[], None, false).unwrap();
            let mut all: Vec<String> = (0..3 * n).map(|i| format!("p{i}@example.com")).collect();
            all.sort();
            assert_eq!(recipients(&raw), all, "{n}");
            let wire = without_bcc(&raw);
            assert!(!String::from_utf8_lossy(&wire).contains(&format!("p{}@", 2 * n)));
        }
    }

    /// a full-width comma parts people, as in the changelog.
    #[test]
    fn a_full_width_comma_hides_nobody() {
        assert!(!read("王小明，林小華 <lin@x.com>").1.is_empty());
    }
}

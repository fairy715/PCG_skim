//! Conversion of fetched IMAP data into database rows via `mail-parser`.

use crate::db::models::{Address, NewMessage};
use mail_parser::{Addr, HeaderName, HeaderValue, MessageParser, MimeHeaders, PartType};

/// Display text from a sender, minus the explicit bidi controls (U+202A–202E,
/// U+2066–2069). One RLO turns "invoice\u{202E}fdp.exe" into what reads as
/// "invoiceexe.pdf", or a stranger's name into a colleague's. Ordinary
/// Arabic or Hebrew text needs none of them: the Unicode algorithm orders it.
pub fn shown(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .collect()
}

fn convert_addr(a: &Addr) -> Option<Address> {
    a.address.as_ref().map(|addr| Address {
        name: a.name.as_deref().map(shown),
        addr: addr.to_string(),
    })
}

fn convert_addrs(value: &mail_parser::Address) -> Vec<Address> {
    match value {
        mail_parser::Address::List(list) => list.iter().filter_map(convert_addr).collect(),
        mail_parser::Address::Group(groups) => groups
            .iter()
            .flat_map(|g| g.addresses.iter())
            .filter_map(convert_addr)
            .collect(),
    }
}

/// Parse fetched header bytes into a `NewMessage`. `date` is when the message
/// arrived — the server's `internal_date` (unix seconds) — so mail delivered
/// late (or with a skewed Date header) lands on top of the list, where the
/// user expects new mail, instead of days down. The Date header is only the
/// fallback when the server gave no INTERNALDATE.
#[allow(clippy::too_many_arguments)] // flat FETCH attributes, one call site
pub fn parse_headers(
    account_id: &str,
    folder_id: i64,
    uid: u32,
    header_bytes: &[u8],
    internal_date: Option<i64>,
    size: Option<u32>,
    is_read: bool,
    is_starred: bool,
    has_attachments: bool,
) -> NewMessage {
    let mended = with_words_readable(header_bytes);
    let header_bytes = mended.as_deref().unwrap_or(header_bytes);
    let parsed = MessageParser::default().parse_headers(header_bytes);

    let mut msg = NewMessage {
        account_id: account_id.to_string(),
        folder_id,
        uid,
        size: size.map(|s| s as i64),
        is_read,
        is_starred,
        has_attachments,
        date: internal_date.unwrap_or(0),
        ..Default::default()
    };

    let Some(parsed) = parsed else {
        return msg;
    };

    msg.subject = parsed.subject().map(shown);
    msg.message_id = parsed.message_id().map(|s| format!("<{s}>"));

    if internal_date.is_none() {
        if let Some(date) = parsed.date() {
            let ts = date.to_timestamp();
            if ts > 0 {
                msg.date = ts;
            }
        }
    }

    if let Some(from) = parsed.from().and_then(|a| match a {
        mail_parser::Address::List(l) => l.first(),
        mail_parser::Address::Group(g) => g.first().and_then(|g| g.addresses.first()),
    }) {
        msg.from_name = from.name.as_deref().map(shown);
        msg.from_addr = from.address.as_ref().map(|a| a.to_string());
    }

    if let Some(to) = parsed.to() {
        msg.to_addrs = convert_addrs(to);
    }
    if let Some(cc) = parsed.cc() {
        msg.cc_addrs = convert_addrs(cc);
    }
    if let Some(bcc) = parsed.bcc() {
        msg.bcc_addrs = convert_addrs(bcc);
    }

    if let Some(reply_to) = parsed.reply_to().and_then(|a| match a {
        mail_parser::Address::List(l) => l.first(),
        mail_parser::Address::Group(g) => g.first().and_then(|g| g.addresses.first()),
    }) {
        msg.reply_to_addr = reply_to.address.as_deref().map(shown);
    }

    // In-Reply-To / References come back as text or text lists.
    let mut saw_auth_results = false;
    for header in parsed.headers() {
        if header.name().eq_ignore_ascii_case("In-Reply-To") {
            if let Some(first) = header_text_list(header.value()).into_iter().next() {
                msg.in_reply_to = Some(format!("<{first}>"));
            }
        } else if header.name().eq_ignore_ascii_case("References") {
            msg.references = header_text_list(header.value())
                .into_iter()
                .map(|s| format!("<{s}>"))
                .collect();
        } else if !saw_auth_results && header.name().eq_ignore_ascii_case("Authentication-Results")
        {
            // Only the topmost occurrence: that's the one our own receiving
            // server added; lower ones may come from forwarders — or from the
            // sender, which is exactly what a phisher would forge. Read the
            // raw byte range so header parsing quirks can't drop the value.
            saw_auth_results = true;
            let start = header.offset_start as usize;
            let end = (header.offset_end as usize).min(header_bytes.len());
            if start < end {
                let raw = String::from_utf8_lossy(&header_bytes[start..end]);
                let verdicts = crate::mail::suspicion::parse_auth_results(&raw);
                msg.auth_spf = verdicts.spf;
                msg.auth_dkim = verdicts.dkim;
                msg.auth_dmarc = verdicts.dmarc;
            }
        }
    }

    // mail-parser types List-Unsubscribe as an address (the `<...>` brackets),
    // which drops the mailto:/https: scheme. Read the RAW header instead so the
    // full `<uri>, <uri>` list survives for the unsubscribe command to parse.
    msg.list_unsubscribe = parsed
        .header_raw(HeaderName::ListUnsubscribe)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(post) = parsed.header_raw("List-Unsubscribe-Post") {
        // Presence of "One-Click" opts the list into RFC 8058 one-click POST.
        if post.to_ascii_lowercase().contains("one-click") {
            msg.list_unsubscribe_one_click = true;
        }
    }

    msg
}

fn header_text_list(value: &HeaderValue) -> Vec<String> {
    match value {
        HeaderValue::Text(t) => vec![t.to_string()],
        HeaderValue::TextList(l) => l.iter().map(|t| t.to_string()).collect(),
        _ => vec![],
    }
}

/// A read receipt (an RFC 8098 "MDN"): the reader's mail program saying our
/// message was displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadReceipt {
    /// The Message-ID of the mail that was read, bare.
    pub original_message_id: String,
    /// Who read it, when the report names them.
    pub reader: Option<String>,
}

/// What a message says about read receipts (fork addition).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiptFacts {
    /// The address its sender wants a receipt sent to
    /// (`Disposition-Notification-To`).
    pub wanted_by: Option<String>,
    /// Set when the message is itself a receipt saying mail was displayed.
    pub receipt: Option<ReadReceipt>,
}

/// How much of a receipt's body is searched for its report fields. The report
/// is a few lines right after a short human-readable part.
const RECEIPT_SCAN: usize = 64 * 1024;

/// Read `ReceiptFacts` off a full RFC822 payload. Cheap by design, since it
/// runs for every body stored: one pass over the header block, and nothing
/// more unless that block mentions disposition notifications at all.
pub fn receipt_facts(raw: &[u8]) -> ReceiptFacts {
    let head_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n"))
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..head_end]);
    if !head
        .to_ascii_lowercase()
        .contains("disposition-notification")
    {
        return ReceiptFacts::default();
    }
    // Unfold the headers: a line starting with a space continues the last.
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in head.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = headers.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };

    let is_report = header("content-type").is_some_and(|ct| {
        let ct = ct.to_ascii_lowercase();
        ct.contains("multipart/report") && ct.contains("disposition-notification")
    });
    let receipt = is_report
        .then(|| {
            let body = &raw[head_end..raw.len().min(head_end + RECEIPT_SCAN)];
            let body = String::from_utf8_lossy(body);
            let field = |name: &str| {
                body.lines().find_map(|line| {
                    let (n, v) = line.split_once(':')?;
                    n.trim()
                        .eq_ignore_ascii_case(name)
                        .then(|| v.trim().to_string())
                })
            };
            // "displayed" is the only disposition that means it was opened;
            // "deleted" and "denied" reports say the opposite.
            let displayed = field("Disposition")?
                .to_ascii_lowercase()
                .rsplit(';')
                .next()?
                .trim()
                .starts_with("displayed");
            if !displayed {
                return None;
            }
            let original_message_id = field("Original-Message-ID")?
                .trim_matches(|c: char| c == '<' || c == '>' || c.is_whitespace())
                .to_string();
            if original_message_id.is_empty() {
                return None;
            }
            // `Final-Recipient: rfc822; someone@example.com`
            let reader = field("Final-Recipient")
                .and_then(|v| v.rsplit(';').next().map(mail_address))
                .flatten();
            Some(ReadReceipt {
                original_message_id,
                reader,
            })
        })
        .flatten();

    ReceiptFacts {
        wanted_by: header("disposition-notification-to").and_then(mail_address),
        receipt,
    }
}

/// The one address in a header value like `Name <a@b.c>` or `a@b.c`, lowercased
/// — or nothing, when what is there isn't a plain address to send mail to.
fn mail_address(value: &str) -> Option<String> {
    // Two addresses is a question of which; a receipt goes to exactly one.
    if value.matches('@').count() != 1 {
        return None;
    }
    let inner = match (value.rfind('<'), value.rfind('>')) {
        (Some(open), Some(close)) if open < close => &value[open + 1..close],
        _ => value,
    };
    let addr = inner.trim().to_ascii_lowercase();
    let (local, domain) = addr.split_once('@')?;
    let plain = |part: &str| {
        !part.is_empty()
            && part.is_ascii()
            && !part
                .contains(|c: char| c.is_whitespace() || c.is_control() || ",;<>\"()".contains(c))
    };
    (plain(local) && plain(domain) && domain.contains('.') && !domain.contains('@')).then_some(addr)
}

/// Extract plain-text + html bodies and a snippet from a full RFC822 payload.
pub struct ParsedBody {
    pub text: Option<String>,
    pub html: Option<String>,
    pub snippet: String,
    pub attachments: Vec<ParsedAttachment>,
}

pub struct ParsedAttachment {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub size: i64,
    pub content_id: Option<String>,
    pub is_inline: bool,
    pub data: Vec<u8>,
}

/// The value of parameter `key` in a block of headers, lowercased.
fn param_in(head: &str, key: &str) -> Option<String> {
    let at = head.find(key)? + key.len();
    let value = head[at..].trim_start().strip_prefix('=')?.trim_start();
    let value = match value.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => value
            .split(|c: char| c.is_whitespace() || c == ';')
            .next()?,
    };
    (!value.is_empty()).then(|| value.to_string())
}

/// Older mail programs in Taiwan and China, and many machines to this day,
/// write names, subjects and file names in the character set of their computer
/// and say so nowhere, or only about the text. Read as UTF-8 that is rubbish,
/// and the original is not kept: it is put into UTF-8 before anything is read.
/// `None` when there is nothing of the kind.
fn with_words_readable(raw: &[u8]) -> Option<Vec<u8>> {
    if std::str::from_utf8(raw).is_ok() {
        return None;
    }
    // What the letter says of itself anywhere, then this computer's own.
    let lower = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_ascii_lowercase();
    let mut sets: Vec<&'static encoding_rs::Encoding> = Vec::new();
    for line in raw.split(|b| *b == b'\n').filter(|l| l.len() < 1000) {
        if sets.len() < 4 && line.windows(8).any(|w| w.eq_ignore_ascii_case(b"charset=")) {
            let set = param_in(&lower(line), "charset");
            sets.extend(set.and_then(|s| encoding_rs::Encoding::for_label(s.as_bytes())));
        }
    }
    sets.retain(|set| *set != encoding_rs::UTF_8);
    sets.push(crate::mail::tnef::encoding_for(
        crate::mail::tnef::system_code_page(),
    ));
    // Latin text is what programs say when they do not know, and fits anything.
    sets.sort_by_key(|set| *set == encoding_rs::WINDOWS_1252);
    let set_of = |bytes: &[u8]| {
        sets.iter().copied().find(|set| {
            set.decode_without_bom_handling_and_without_replacement(bytes)
                .is_some()
        })
    };

    let lines: Vec<&[u8]> = raw.split_inclusive(|b| *b == b'\n').collect();
    let mut out: Vec<u8> = Vec::with_capacity(raw.len() + 256);
    let mut between: Vec<Vec<u8>> = Vec::new();
    let mut changed = false;
    // Where the headers being read began, in `out`; `None` in a body.
    let mut head = Some(0);
    let is_between = |line: &[u8], between: &[Vec<u8>]| {
        line.starts_with(b"--")
            && between
                .iter()
                .any(|b| line[2..].len() >= b.len() && line[2..][..b.len()].eq_ignore_ascii_case(b))
    };
    let mut at = 0;
    for (n, line) in lines.iter().enumerate() {
        at += line.len();
        let bare = line.trim_ascii_end();
        let Some(start) = head else {
            if is_between(bare, &between) && !bare.ends_with(b"--") {
                head = Some(out.len() + line.len());
            }
            out.extend_from_slice(line);
            continue;
        };
        if !bare.is_empty() {
            match (std::str::from_utf8(line), set_of(line)) {
                (Err(_), Some(set)) => {
                    out.extend_from_slice(set.decode_without_bom_handling(line).0.as_bytes());
                    changed = true;
                }
                _ => out.extend_from_slice(line),
            }
            continue;
        }
        // The headers end here. The same for a text that names no set.
        head = None;
        let said = lower(&out[start..]);
        let kind = said
            .find("content-type:")
            .filter(|at| *at == 0 || said.as_bytes()[at - 1] == b'\n');
        if let Some(b) = kind.and_then(|at| param_in(&said[at..], "boundary")) {
            if between.len() < 64 {
                between.push(b.into_bytes());
            }
        }
        let value = kind.map(|at| said[at + 13..].trim_start());
        if value.is_some_and(|v| v.starts_with("message/rfc822")) {
            head = Some(out.len() + line.len());
        }
        let encoded = ["base64", "quoted-printable"]
            .iter()
            .any(|e| param_after(&said, "content-transfer-encoding:", e));
        let text = value.is_none_or(|v| v.starts_with("text/") && !v.contains("charset"));
        if text && !encoded && !said.contains("content-disposition: attachment") {
            let len: usize = lines[n + 1..]
                .iter()
                .take_while(|l| !is_between(l.trim_ascii_end(), &between))
                .map(|l| l.len())
                .sum();
            let body = &raw[at..at + len];
            let whole = std::str::from_utf8(&out[start..]).is_ok();
            if let (Err(_), Some(set), true) = (std::str::from_utf8(body), set_of(body), whole) {
                let name = set.name();
                match kind {
                    None => out.extend_from_slice(
                        format!("Content-Type: text/plain; charset={name}\r\n").as_bytes(),
                    ),
                    Some(at) => {
                        let rest = &said[at + 13..];
                        let skip = rest.len() - rest.trim_start().len();
                        let len = rest[skip..]
                            .find(|c: char| c == ';' || c.is_whitespace())
                            .unwrap_or(rest.len() - skip);
                        let here = start + at + 13 + skip + len;
                        out.splice(here..here, format!("; charset={name}").into_bytes());
                    }
                }
                changed = true;
            }
        }
        out.extend_from_slice(line);
    }
    changed.then_some(out)
}

/// Whether the header `name` (with its colon) says `value`.
fn param_after(head: &str, name: &str, value: &str) -> bool {
    head.find(name)
        .is_some_and(|at| head[at + name.len()..].trim_start().starts_with(value))
}

pub fn parse_body(raw: &[u8]) -> ParsedBody {
    let readable = with_words_readable(raw);
    let raw = readable.as_deref().unwrap_or(raw);
    let mended = with_footer_packed(raw).or_else(|| with_parts_found(raw));
    let raw = mended.as_deref().unwrap_or(raw);
    let Some(parsed) = MessageParser::default().parse(raw) else {
        return ParsedBody {
            text: None,
            html: None,
            snippet: String::new(),
            attachments: vec![],
        };
    };

    // A base64 part whose closing `--boundary` never arrives (some mailers omit
    // it; a cut-short download looks the same) makes mail-parser give up on the
    // transfer encoding, and a part it could not decode is dropped from the body
    // lists and filed under attachments as raw base64 — headers with nothing
    // under them. The payload itself is intact, so close the multiparts
    // ourselves and let the parser have another go at it.
    let body = extract_body(&parsed);
    if body.html.is_some() || body.text.is_some() {
        return body;
    }
    let boundaries: Vec<String> = parsed
        .parts
        .iter()
        .filter_map(|p| p.content_type()?.attribute("boundary").map(str::to_string))
        .collect();
    if boundaries.is_empty() {
        return body;
    }
    let mut patched = raw.to_vec();
    // Innermost first: each `--b--` closes the deepest container still open.
    for b in boundaries.iter().rev() {
        patched.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    }
    match MessageParser::default().parse(&patched) {
        // Whole result, not just the body: the part that was mistaken for an
        // attachment must stop being one, or its raw base64 lands on disk.
        Some(reparsed) => {
            let recovered = extract_body(&reparsed);
            if recovered.html.is_some() || recovered.text.is_some() {
                recovered
            } else {
                body
            }
        }
        None => body,
    }
}

/// A message with its header block up to the empty line, and what follows.
fn head_and_body(raw: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = [&b"\r\n\r\n"[..], b"\n\n"]
        .iter()
        .filter_map(|gap| {
            let at = raw.windows(gap.len()).position(|w| w == *gap)?;
            Some(at + gap.len())
        })
        .min()?;
    Some(raw.split_at(end))
}

/// Gateways put "this message is confidential" under a letter without a look
/// at how it is packed. Below base64 it makes the whole unreadable: unpack
/// what is, and pack it again with the addition. `None` for any other message.
fn with_footer_packed(raw: &[u8]) -> Option<Vec<u8>> {
    let (head, body) = head_and_body(raw)?;
    let headers = MessageParser::default().parse_headers(head)?;
    let packed = headers
        .content_transfer_encoding()
        .is_some_and(|how| how.eq_ignore_ascii_case("base64"));
    let html = headers.is_content_type("text", "html");
    if !packed || !(html || headers.is_content_type("text", "plain")) {
        return None;
    }
    let is_packed = |line: &[u8]| {
        line.iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    };
    let mut at = 0;
    let mut code = Vec::new();
    for line in body.split_inclusive(|b| *b == b'\n') {
        let text = line.trim_ascii();
        // A footer may be a word, too; the packed text ends where it says so.
        if !is_packed(text) || (code.ends_with(b"=") && !text.is_empty()) {
            break;
        }
        code.extend_from_slice(text);
        at += line.len();
    }
    let footer = body[at..].trim_ascii();
    if footer.is_empty() {
        return None;
    }
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::STANDARD;
    let mut whole = engine.decode(&code).ok().filter(|text| !text.is_empty())?;
    if html {
        whole.extend_from_slice(b"\r\n<br>\r\n");
        for b in footer {
            match b {
                b'<' => whole.extend_from_slice(b"&lt;"),
                b'&' => whole.extend_from_slice(b"&amp;"),
                b'\n' => whole.extend_from_slice(b"<br>\n"),
                b => whole.push(*b),
            }
        }
    } else {
        whole.extend_from_slice(b"\r\n\r\n");
        whole.extend_from_slice(footer);
    }
    let mut mended = head.to_vec();
    mended.extend_from_slice(engine.encode(whole).as_bytes());
    Some(mended)
}

/// A message that is said to have parts, and not (or wrongly) what is between
/// them: see for ourselves, or else show what is there as it is.
fn with_parts_found(raw: &[u8]) -> Option<Vec<u8>> {
    let (head, body) = head_and_body(raw)?;
    let headers = MessageParser::default().parse_headers(head)?;
    let kind = headers.content_type()?;
    if !kind.ctype().eq_ignore_ascii_case("multipart") {
        return None;
    }
    let lines = || body.split(|b| *b == b'\n').map(<[u8]>::trim_ascii_end);
    let said = kind.attribute("boundary").map(|b| format!("--{b}"));
    if said.is_some_and(|between| lines().any(|line| line.starts_with(between.as_bytes()))) {
        return None;
    }
    // A line that is there again, with `--` after it or not.
    let found = lines()
        .filter(|line| line.len() > 2 && line.starts_with(b"--") && *line != b"--")
        .filter(|line| line.iter().all(|b| b.is_ascii_graphic() && *b != b'"'))
        .find(|line| {
            lines()
                .filter(|other| other.strip_suffix(b"--").unwrap_or(other) == *line)
                .count()
                > 1
        })
        .map(|line| String::from_utf8_lossy(&line[2..]).into_owned());
    let sub = kind.subtype().unwrap_or("mixed");
    let now = match found {
        Some(between) => format!("Content-Type: multipart/{sub}; boundary=\"{between}\"\r\n"),
        None => "Content-Type: text/plain; charset=utf-8\r\n".to_string(),
    };
    let mut mended = now.into_bytes();
    let mut dropping = false;
    for line in head.split_inclusive(|b| *b == b'\n') {
        if !line.starts_with(b" ") && !line.starts_with(b"\t") {
            let name = b"content-type:";
            dropping = line
                .get(..name.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(name));
        }
        if !dropping {
            mended.extend_from_slice(line);
        }
    }
    mended.extend_from_slice(body);
    Some(mended)
}

/// The pieces with `between` in between; `None` when there are none.
fn joined<'a>(
    pieces: impl Iterator<Item = std::borrow::Cow<'a, str>>,
    between: &str,
) -> Option<String> {
    pieces.map(|p| p.into_owned()).reduce(|mut all, piece| {
        all.push_str(between);
        all.push_str(&piece);
        all
    })
}

fn extract_body(parsed: &mail_parser::Message<'_>) -> ParsedBody {
    // All of the parts the message is to be read as, one after the other: text
    // below an attachment (Apple Mail), or a footer a gateway put on.
    let parts: Vec<_> = (0..parsed.html_body.len())
        .filter_map(|i| parsed.body_html(i))
        .collect();
    let pictures = Pictures::of(Some(&parts.join("\n")));
    // Each is closed first: an open comment or a hidden block would take the
    // gateway's warning with it.
    let several = parts.len() > 1;
    let html = joined(
        parts.into_iter().map(|part| match several {
            true => crate::mail::sanitize::by_itself(&part).into(),
            false => part,
        }),
        "\n<br>\n",
    );
    // `body_text` falls back to converting the HTML part, and that conversion
    // already skips `<style>` — CSS arriving through it is CSS the message
    // deliberately shows, so only the sender's own text part is cleaned.
    let text = joined(
        (0..parsed.text_body.len()).filter_map(|i| {
            let own_text_part = matches!(
                parsed.text_part(i as u32).map(|p| &p.body),
                Some(PartType::Text(_))
            );
            let text = parsed.body_text(i)?;
            Some(if own_text_part {
                strip_css(&text).into()
            } else {
                text
            })
        }),
        "\n\n",
    )
    .or_else(|| html.as_deref().map(html_to_text));

    let snippet = text.as_deref().map(make_snippet).unwrap_or_default();

    let attachments: Vec<ParsedAttachment> = parsed
        .attachments()
        .map(|part| {
            let mime_type = part.content_type().map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            });
            let mime = mime_type.as_deref();
            let name = part.attachment_name().map(shown);
            let content_id = part.content_id().map(|s| s.to_string());
            // Said to be an attachment, it is one. Said to be anything else,
            // or nothing — scanners, web forms and Apple Mail say `inline` or
            // leave it out — it still is, unless it can be seen some other
            // way or is no file at all.
            let said_so = part
                .content_disposition()
                .is_some_and(|d| d.is_attachment());
            let is_inline = !said_so
                && (pictures.show(mime, content_id.as_deref())
                    || (name.is_none() && is_machinery(mime)));
            ParsedAttachment {
                filename: name.or_else(|| (!is_inline).then(|| name_for(mime)).flatten()),
                size: part.contents().len() as i64,
                content_id,
                is_inline,
                data: part.contents().to_vec(),
                mime_type,
            }
        })
        .collect();

    unwrap_tnef(ParsedBody {
        text,
        html,
        snippet,
        attachments,
    })
}

/// The pictures a message's HTML shows in its text, by content id (fork
/// addition). Only a file among them may be left out of the attachment list:
/// a content id alone says nothing — Gmail puts one on every file.
pub struct Pictures(std::collections::HashSet<String>);

impl Pictures {
    pub fn of(html: Option<&str>) -> Self {
        let html = html.unwrap_or_default().to_lowercase();
        // Up to the next one, so that the work and what is kept grow with the
        // text and not with its square: a mail of nothing but `cid:` once
        // took all memory.
        Self(
            html.split("cid:")
                .skip(1)
                .filter_map(|id| {
                    let end = id
                        .find(|c: char| c.is_whitespace() || "\"'()<>".contains(c))
                        .unwrap_or(id.len());
                    (end <= 1000)
                        .then(|| crate::urlencoding_decode(&id[..end].replace("&amp;", "&")))
                })
                .collect(),
        )
    }

    /// Whether the text shows this file. A picture is sometimes sent as
    /// `application/octet-stream`, or with no type; a PDF is never shown.
    pub fn show(&self, mime_type: Option<&str>, content_id: Option<&str>) -> bool {
        let mime = mime_type.unwrap_or_default().to_ascii_lowercase();
        (mime.is_empty() || mime == "application/octet-stream" || mime.starts_with("image/"))
            && content_id.is_some_and(|id| {
                let id = id.trim_matches(['<', '>', ' ']).to_lowercase();
                !id.is_empty() && self.0.contains(&id)
            })
    }
}

/// Parts of a message that are how it works rather than something sent along:
/// other versions of the text, delivery reports, signatures, an invitation's
/// calendar data. Asked only about parts nobody gave a file name.
fn is_machinery(mime_type: Option<&str>) -> bool {
    let mime = mime_type.unwrap_or_default().to_ascii_lowercase();
    mime.starts_with("text/")
        || mime.starts_with("application/pgp-")
        || (mime.starts_with("application/") && mime.contains("pkcs7-"))
        || (mime.starts_with("message/") && mime != "message/rfc822")
}

/// A name for a file that came without one, so that Windows knows what opens
/// it.
pub(crate) fn name_for(mime_type: Option<&str>) -> Option<String> {
    let extension = match mime_type?.to_ascii_lowercase().as_str() {
        "application/pdf" => "pdf",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/tiff" => "tif",
        "message/rfc822" => "eml",
        "application/zip" => "zip",
        _ => return None,
    };
    Some(format!("attachment.{extension}"))
}

/// Replace Outlook's `winmail.dat` wrapper with the files inside it (fork
/// addition, see [`crate::mail::tnef`]).
///
/// Only a part that *says* it is a wrapper is opened: typed
/// `application/ms-tnef` (or `vnd.ms-tnef`), or named `winmail.dat` /
/// `win.dat`, which is what Outlook and the mail gateways in front of it
/// unpack too. Opening any attachment whose bytes happen to be TNEF would let
/// a sender wrap `invoice.exe` inside a part labelled `invoice.pdf`: the
/// gateway's extension blocking sees a PDF, and we would hand out the
/// executable.
///
/// It is dropped when everything in it has been brought out and the message
/// has a body: what is left in it then is rich-text formatting nobody can
/// open. Otherwise it is listed next to the files that did come out, so that
/// the only trace of the rest is never thrown away.
fn unwrap_tnef(mut body: ParsedBody) -> ParsedBody {
    if !body.attachments.iter().any(is_tnef_wrapper) {
        return body;
    }
    let mut attachments = Vec::with_capacity(body.attachments.len());
    for wrapper in std::mem::take(&mut body.attachments) {
        let decoded = if is_tnef_wrapper(&wrapper) {
            crate::mail::tnef::decode(&wrapper.data)
        } else {
            None
        };
        let Some(tnef) = decoded else {
            attachments.push(wrapper);
            continue;
        };
        // Its text is all there is to read, and is not all there was.
        let lossy = tnef.rtf_lossy && !says_something(&body);
        if !says_something(&body) && (tnef.html.is_some() || tnef.text.is_some()) {
            body.html = tnef.html;
            body.text = tnef.text.or_else(|| body.html.as_deref().map(html_to_text));
            if let Some(text) = &body.text {
                body.snippet = make_snippet(text);
            }
        }
        let has_body = says_something(&body);
        let pictures = Pictures::of(body.html.as_deref());
        // The per-wrapper cap holds for the whole message too: a mail of many
        // small wrappers must not unfold into tens of thousands of files.
        let room = crate::mail::tnef::MAX_ATTACHMENTS.saturating_sub(attachments.len());
        let keep = tnef.incomplete
            || lossy
            || tnef.attachments.len() > room
            || (!has_body && (tnef.attachments.is_empty() || tnef.rtf_only));
        attachments.extend(
            tnef.attachments
                .into_iter()
                .take(room)
                .map(|a| ParsedAttachment {
                    size: a.data.len() as i64,
                    is_inline: pictures.show(a.mime_type.as_deref(), a.content_id.as_deref()),
                    filename: a.filename.as_deref().map(shown),
                    mime_type: a.mime_type,
                    content_id: a.content_id,
                    data: a.data,
                }),
        );
        if keep {
            attachments.push(wrapper);
        }
    }
    body.attachments = attachments;
    body
}

/// Whether there is anything to read in a message. An empty text part comes
/// with HTML made from it, so HTML alone proves nothing — unless it shows a
/// picture.
fn says_something(body: &ParsedBody) -> bool {
    let text = body.text.as_deref().unwrap_or_default();
    let html = body.html.as_deref().unwrap_or_default();
    !text.trim().is_empty() || html.to_ascii_lowercase().contains("<img")
}

/// Whether a part is labelled as Outlook's TNEF wrapper and holds a TNEF
/// stream. See [`unwrap_tnef`] for why the label matters.
fn is_tnef_wrapper(part: &ParsedAttachment) -> bool {
    let typed = part.mime_type.as_deref().is_some_and(|t| {
        t.eq_ignore_ascii_case("application/ms-tnef")
            || t.eq_ignore_ascii_case("application/vnd.ms-tnef")
    });
    let named = part.filename.as_deref().is_some_and(|n| {
        let n = n.trim();
        n.eq_ignore_ascii_case("winmail.dat") || n.eq_ignore_ascii_case("win.dat")
    });
    (typed || named) && crate::mail::tnef::is_tnef(&part.data)
}

/// Cheap HTML → text for FTS/snippets when a message has no text part.
pub fn html_to_text(html: &str) -> String {
    // Tag names are ASCII, so compare bytes case-insensitively in place —
    // a `to_lowercase()` copy has different byte offsets (`İ` grows), and
    // indexing the original's offsets into it can split a UTF-8 char.
    fn starts_ignore_ascii_case(s: &str, prefix: &str) -> bool {
        s.len() >= prefix.len()
            && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    }

    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    let mut in_script = false;
    let mut i = 0;
    let bytes = html.as_bytes();
    while i < bytes.len() {
        if !in_tag && bytes[i] == b'<' {
            in_tag = true;
            let rest = &html[i..];
            if starts_ignore_ascii_case(rest, "<script") || starts_ignore_ascii_case(rest, "<style")
            {
                in_script = true;
            } else if in_script
                && (starts_ignore_ascii_case(rest, "</script")
                    || starts_ignore_ascii_case(rest, "</style"))
            {
                in_script = false;
            }
        } else if in_tag && bytes[i] == b'>' {
            in_tag = false;
        } else if !in_tag && !in_script {
            // SAFETY: outside tags `i` always sits on a char boundary — it
            // advances by whole chars here and past ASCII `<`/`>` elsewhere.
            let ch = html[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
    }
    let out = decode_entities(&out);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The handful of entities that matter for readability. Deliberately not a full
/// entity table: this feeds text extraction, not rendering.
pub fn decode_entities(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

/// How deep an at-rule may nest before we stop looking. Mail is untrusted, and
/// a body of nothing but `{` must not cost more than one pass.
const MAX_CSS_NEST: usize = 4;

/// Element names worth recognising as selectors: mail templates open with
/// `body{margin:0}` or `td{font-size:14px}` far more often than with a class.
const HTML_TAGS: &[&str] = &[
    "a",
    "body",
    "blockquote",
    "br",
    "button",
    "center",
    "div",
    "em",
    "font",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "html",
    "img",
    "input",
    "li",
    "ol",
    "p",
    "span",
    "strong",
    "table",
    "td",
    "th",
    "tr",
    "ul",
];

/// Drop CSS rule blocks from a plain-text body.
///
/// Some senders build their `text/plain` alternative by stripping tags from
/// their own HTML — `<style>` included — so the body opens with a stylesheet.
/// The list preview then shows braces instead of words, search indexes property
/// names, and language detection sees mostly CSS. A block is removed only when
/// *both* halves look like a rule: a selector in front of the brace and a
/// `prop: value` list inside it. A message that merely talks about code, or
/// pastes JSON, keeps every character.
pub fn strip_css(text: &str) -> String {
    strip_css_at(text, 0)
}

fn strip_css_at(text: &str, depth: usize) -> String {
    if !text.contains('{') {
        return text.to_string();
    }
    let mut out = String::new();
    // Everything before `kept` is already decided; `search` never re-enters a
    // block we have looked at, so one rule is examined once.
    let mut kept = 0;
    let mut search = 0;
    let mut changed = false;
    while let Some(rel) = text[search..].find('{') {
        let open = search + rel;
        let Some(close) = matching_brace(text, open) else {
            // Unbalanced: the rest of the body stays verbatim.
            break;
        };
        // The selector is what stands between the previous line — or the
        // previous rule — and the brace. Stopping at the newline is what keeps
        // a sentence that happens to precede a rule.
        let sel_start = text[kept..open]
            .rfind(['\n', '}'])
            .map_or(kept, |i| kept + i + 1);
        if is_selector(text[sel_start..open].trim())
            && is_declarations(&text[open + 1..close], depth)
        {
            out.push_str(&text[kept..sel_start]);
            kept = close + 1;
            changed = true;
        }
        search = close + 1;
    }
    if !changed {
        return text.to_string();
    }
    out.push_str(&text[kept..]);
    out.trim().to_string()
}

/// The `}` that closes the `{` at `open`, or `None` if the braces don't balance.
fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, ch) in text[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + i);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_selector(sel: &str) -> bool {
    if sel.is_empty() || sel.len() > 200 {
        return false;
    }
    // `@media`, `@supports`, `@font-face` — the at-rule keyword is enough,
    // because its body has to pass as rules of its own.
    if sel.starts_with('@') {
        return true;
    }
    sel.split(',').all(|part| {
        let part = part.trim();
        !part.is_empty() && part.split_whitespace().all(is_simple_selector)
    })
}

fn is_simple_selector(token: &str) -> bool {
    if !token.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '.' | '_'
                    | '-'
                    | '#'
                    | '*'
                    | ':'
                    | '>'
                    | '+'
                    | '~'
                    | '['
                    | ']'
                    | '('
                    | ')'
                    | '='
                    | '"'
                    | '\''
                    | '^'
                    | '$'
                    | '|'
                    | '/'
            )
    }) {
        return false;
    }
    if token.starts_with(['.', '#', '*', ':', '[', '>', '+', '~']) {
        return true;
    }
    // A bare word only counts as a selector if it names an element: this is
    // what tells `body {…}` from `struct Order {…}`.
    let name: String = token
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    HTML_TAGS.iter().any(|tag| tag.eq_ignore_ascii_case(&name))
}

fn is_declarations(inner: &str, depth: usize) -> bool {
    let inner = inner.trim();
    if inner.is_empty() {
        return false;
    }
    // An at-rule body holds rules of its own: it qualifies when stripping
    // those leaves nothing behind.
    if inner.contains('{') {
        return depth < MAX_CSS_NEST && strip_css_at(inner, depth + 1).is_empty();
    }
    let mut seen = 0;
    for decl in inner.split(';') {
        let decl = decl.trim();
        if decl.is_empty() {
            continue; // Trailing `;`.
        }
        let Some((prop, value)) = decl.split_once(':') else {
            return false;
        };
        let prop = prop.trim();
        if prop.is_empty()
            || prop.len() > 40
            || !prop.chars().all(|c| c.is_ascii_alphabetic() || c == '-')
            || value.trim().is_empty()
        {
            return false;
        }
        seen += 1;
    }
    seen > 0
}

/// The sender's own words: quoted tails, quote lines, and the signature
/// delimiter are stripped.
///
/// Only what comes *before* the attribution line survives, so a forwarded or
/// bottom-posted message reduces to nothing — callers that need text at any
/// cost (language detection) must fall back to the unstripped body.
pub fn strip_quoted(body: &str) -> String {
    let mut out = Vec::new();
    for line in body.lines() {
        let trimmed = line.trim_start();
        // Attribution line that introduces a quoted reply.
        let attribution = (trimmed.starts_with("On ") && trimmed.ends_with("wrote:"))
            || trimmed.ends_with("пишет:")
            || trimmed.ends_with("schrieb:")
            || trimmed.ends_with("a écrit :");
        if attribution || trimmed.starts_with("-----Original Message-----") || trimmed == "-- " {
            break;
        }
        if trimmed.starts_with('>') {
            continue;
        }
        out.push(line);
    }
    out.join("\n").trim().to_string()
}

/// A `<uri>`-bracketed target extracted from a `List-Unsubscribe` header.
pub enum UnsubTarget {
    /// An http(s): endpoint. Only `https:` ones may receive an RFC 8058
    /// one-click POST; plain `http:` is only ever opened in the browser.
    Http(String),
    /// A mailto: address plus its optional `?subject=`.
    Mail { to: String, subject: String },
}

/// Parse a raw `List-Unsubscribe` value (`<uri>, <uri>`) into its targets.
pub fn parse_unsub_targets(raw: &str) -> Vec<UnsubTarget> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let uri = part
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .trim();
        if let Some(rest) = uri.strip_prefix("mailto:") {
            let (addr, query) = rest.split_once('?').unwrap_or((rest, ""));
            let addr = addr.trim();
            if addr.is_empty() {
                continue;
            }
            let subject = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("subject="))
                .map(percent_decode)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unsubscribe".to_string());
            out.push(UnsubTarget::Mail {
                to: addr.to_string(),
                subject,
            });
        } else if uri.starts_with("https://") || uri.starts_with("http://") {
            out.push(UnsubTarget::Http(uri.to_string()));
        }
    }
    out
}

/// Minimal `application/x-www-form-urlencoded` decode for a mailto `subject`.
fn percent_decode(s: &str) -> String {
    let bytes = s.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn make_snippet(text: &str) -> String {
    let cleaned = shown(text).split_whitespace().collect::<Vec<_>>().join(" ");
    let mut snippet: String = cleaned.chars().take(140).collect();
    if cleaned.chars().count() > 140 {
        snippet.push('…');
    }
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASKING: &str = "From: Kiya <kiya@asics.com>\r\nTo: me@pci.co.id\r\n\
        Disposition-Notification-To: \"Kiya (ASICS)\"\r\n <Kiya@ASICS.com>\r\n\
        Subject: Jadwal\r\n\r\nHalo\r\n";

    fn mdn(disposition: &str) -> String {
        format!(
            "From: kiya@asics.com\r\nTo: me@pci.co.id\r\nSubject: Read: Jadwal\r\n\
             Content-Type: multipart/report; report-type=disposition-notification;\r\n\
             \tboundary=\"b1\"\r\n\r\n\
             --b1\r\nContent-Type: text/plain\r\n\r\nYour message was displayed.\r\n\
             --b1\r\nContent-Type: message/disposition-notification\r\n\r\n\
             Reporting-UA: Outlook\r\n\
             Final-Recipient: rfc822;Kiya@asics.com\r\n\
             Original-Message-ID: <po-1@pci.co.id>\r\n\
             Disposition: {disposition}\r\n\r\n--b1--\r\n"
        )
    }

    #[test]
    fn text_below_an_attachment_is_part_of_the_message() {
        let mixed = |parts: &str| {
            let raw = format!(
                "From: a@x.com\r\nMIME-Version: 1.0\r\n\
                 Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n{parts}--b--\r\n"
            );
            parse_body(raw.as_bytes())
        };
        let file = "--b\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\n\
                    Content-Disposition: attachment; filename=\"a.pdf\"\r\n\r\n%PDF\r\n";
        let plain = |t: &str| format!("--b\r\nContent-Type: text/plain\r\n\r\n{t}\r\n");
        let body = mixed(&format!("{}{file}{}", plain("Part one"), plain("Part two")));
        let text = body.text.unwrap();
        assert!(
            text.contains("Part one") && text.contains("Part two"),
            "{text}"
        );
        assert!(body.html.unwrap_or_default().contains("Part two"));
        assert_eq!(body.attachments.len(), 1);

        // HTML with a plain footer put on by a gateway.
        let html = "--b\r\nContent-Type: text/html\r\n\r\n<p>Dear all</p>\r\n";
        let body = mixed(&format!("{html}{}", plain("Disclaimer")));
        let shown = body.html.unwrap();
        assert!(
            shown.contains("<p>Dear all</p>") && shown.contains("Disclaimer"),
            "{shown}"
        );
        // And one the sender tries to keep from being seen.
        let footer = "--b\r\nContent-Type: text/html\r\n\r\n<p>External sender</p>\r\n";
        for open in [
            "<!--",
            "<style>",
            "<div style=\"display:none\">",
            "<a title=\"",
            "<a href=\"https://x.y\">",
        ] {
            let html = format!("--b\r\nContent-Type: text/html\r\n\r\n<p>Hi</p>{open}\r\n");
            let shown = mixed(&format!("{html}{footer}")).html.unwrap();
            let shown = crate::mail::sanitize::sanitize_email_html(&shown, 1, false).html;
            let (before, _) = shown.split_once("<p>External sender</p>").expect(open);
            for tag in ["<div", "<a "] {
                let end = tag.trim().replace('<', "</");
                // In a box of its own, and nothing else open.
                let open = before.matches(tag).count() - before.matches(&end).count();
                assert_eq!(open, usize::from(tag == "<div"), "{shown}");
            }
        }
        // A file that happens to be text is still a file.
        let notes = "--b\r\nContent-Type: text/plain; name=\"notes.txt\"\r\n\
                     Content-Disposition: attachment; filename=\"notes.txt\"\r\n\r\nsecret\r\n";
        let body = mixed(&format!("{}{notes}", plain("See file")));
        assert!(!body.text.unwrap().contains("secret"));
        assert_eq!(body.attachments.len(), 1);
    }

    #[test]
    fn a_message_can_ask_for_a_read_receipt() {
        let facts = receipt_facts(ASKING.as_bytes());
        assert_eq!(facts.wanted_by.as_deref(), Some("kiya@asics.com"));
        assert_eq!(facts.receipt, None);
        // Most mail says nothing about receipts — including in its body.
        let plain = "From: a@b.c\r\nSubject: x\r\n\r\nDisposition-Notification-To: a@b.c\r\n";
        assert_eq!(receipt_facts(plain.as_bytes()), ReceiptFacts::default());
        // Not somewhere a receipt could be sent.
        for bad in [
            "nobody",
            "a@b",
            "a b@c.d",
            "<a@b.c>, <d@e.f>",
            "a@b.c\r\nBcc: x@y.z",
        ] {
            let raw = format!("Disposition-Notification-To: {bad}\r\nSubject: x\r\n\r\nhi");
            let got = receipt_facts(raw.as_bytes()).wanted_by;
            assert!(
                got.is_none() || got.as_deref() == Some("a@b.c"),
                "{bad:?} gave {got:?}"
            );
        }
    }

    #[test]
    fn a_read_receipt_names_the_mail_that_was_opened() {
        let facts = receipt_facts(mdn("manual-action/MDN-sent-manually; displayed").as_bytes());
        assert_eq!(
            facts.receipt,
            Some(ReadReceipt {
                original_message_id: "po-1@pci.co.id".into(),
                reader: Some("kiya@asics.com".into()),
            })
        );
        // Deleted unread is the opposite of read.
        let deleted =
            receipt_facts(mdn("automatic-action/MDN-sent-automatically; deleted").as_bytes());
        assert_eq!(deleted.receipt, None);
        // Bare newlines, as a POP3 store may hold them.
        let unix = mdn("manual-action/MDN-sent-manually;displayed").replace("\r\n", "\n");
        assert!(receipt_facts(unix.as_bytes()).receipt.is_some());
        // A delivery report is a report too, but not this kind.
        let dsn = mdn("x; displayed").replace("disposition-notification;", "delivery-status;");
        assert_eq!(receipt_facts(dsn.as_bytes()).receipt, None);
    }

    fn headers(raw: &str) -> NewMessage {
        parse_headers(
            "acct",
            1,
            42,
            raw.as_bytes(),
            None,
            None,
            false,
            false,
            false,
        )
    }

    /// A late delivery sorts by arrival, not by its (days old) Date header;
    /// the header only fills in when the server sent no INTERNALDATE.
    #[test]
    fn bidi_overrides_never_reach_the_screen() {
        let msg = headers(
            "From: =?UTF-8?Q?=E2=80=AEBoss?= <x@evil.example>\r\n\
             Subject: =?UTF-8?Q?invoice=E2=80=AEfdp.exe?=\r\n\r\n",
        );
        assert_eq!(msg.subject.as_deref(), Some("invoicefdp.exe"));
        assert_eq!(msg.from_name.as_deref(), Some("Boss"));
        assert_eq!(make_snippet("a\u{2067}b\u{202D}c"), "abc");
        assert_eq!(shown("שלום world"), "שלום world");
    }

    #[test]
    fn date_is_arrival_with_header_fallback() {
        let raw = b"Date: Fri, 23 Oct 2026 11:12:10 +0000\r\nSubject: x\r\n\r\n";
        let arrived = 1_792_914_000;
        let msg = parse_headers("acct", 1, 42, raw, Some(arrived), None, false, false, false);
        assert_eq!(msg.date, arrived);
        let msg = parse_headers("acct", 1, 42, raw, None, None, false, false, false);
        assert_eq!(msg.date, 1_792_753_930);
    }

    /// Issue #53: Chinese mail showed up as U+FFFD because mail-parser was
    /// built without its multi-byte decoders.
    #[test]
    fn cjk_charsets_decode_in_headers() {
        let msg = headers(
            "Subject: =?GBK?Q?=C4=E3=BA=C3=CA=C0=BD=E7?=\r\n\
             From: =?gb18030?Q?=CC=DA=D1=B6?= <news@example.com>\r\n\
             To: =?big5?Q?=A7A=A6n?= <a@example.com>, =?shift_jis?Q?=83=6E=83=8D=81=5B?= <b@example.com>\r\n\r\n",
        );
        assert_eq!(msg.subject.as_deref(), Some("你好世界"));
        assert_eq!(msg.from_name.as_deref(), Some("腾讯"));
        let names: Vec<_> = msg.to_addrs.iter().map(|a| a.name.as_deref()).collect();
        assert_eq!(names, [Some("你好"), Some("ハロー")]);
    }

    #[test]
    fn cjk_charsets_decode_in_bodies() {
        let mut raw = b"Subject: x\r\nContent-Type: text/plain; charset=gb2312\r\n\r\n".to_vec();
        raw.extend_from_slice(b"\xC4\xE3\xBA\xC3\xCA\xC0\xBD\xE7");
        let body = parse_body(&raw);
        assert_eq!(body.text.as_deref().map(str::trim), Some("你好世界"));
    }

    #[test]
    fn strip_css_drops_a_stylesheet_flattened_into_the_text_part() {
        // The shape a real newsletter arrived in: its `text/plain` is the HTML
        // with the tags removed, so the `<style>` element came along with it.
        let body = ".bio{margin:auto}.bio .avatar{margin:auto 30px;width:fit-content}\
                    @media (max-width: 991px){.bio .avatar{margin:0 auto !important}}\
                    Hi there, here are this week's picks for you.";
        assert_eq!(
            strip_css(body),
            "Hi there, here are this week's picks for you."
        );
    }

    #[test]
    fn strip_css_removes_bare_element_rules() {
        let body = "body{margin:0;padding:0}td{font-size:14px}Welcome back.";
        assert_eq!(strip_css(body), "Welcome back.");
    }

    #[test]
    fn strip_css_keeps_a_message_that_talks_about_css() {
        // No braces at all: the fast path must hand the body back untouched.
        let body = "The margin on the banner is wrong in Outlook, and the @media \
                    query never fires. Could you check the .banner rule?";
        assert_eq!(strip_css(body), body);
    }

    #[test]
    fn strip_css_keeps_the_prose_around_an_inline_rule() {
        let body = "Please apply this:\n  .banner { margin: 0 auto; padding: 12px }\n\
                    and tell me if Outlook still breaks.";
        let out = strip_css(body);
        assert!(out.starts_with("Please apply this:"));
        assert!(out.ends_with("and tell me if Outlook still breaks."));
    }

    #[test]
    fn strip_css_leaves_code_that_is_not_css() {
        // Neither half looks like a rule: no selector, or no `prop: value`.
        for body in [
            "Payload: {\"total\": 42, \"currency\": \"EUR\"}",
            "fn main() { let x = 1; }",
            "struct Order { id: u64, total: u32 }",
        ] {
            assert_eq!(strip_css(body), body, "must not touch {body}");
        }
    }

    #[test]
    fn strip_css_survives_unbalanced_braces() {
        assert_eq!(
            strip_css("Totals {a: 1 and more text"),
            "Totals {a: 1 and more text"
        );
        let noise = "{".repeat(200);
        assert_eq!(strip_css(&noise), noise);
    }

    #[test]
    fn parse_body_cleans_a_senders_flattened_stylesheet() {
        let raw = "From: News <noreply@example.com>\r\n\
                   MIME-Version: 1.0\r\n\
                   Content-Type: multipart/alternative; boundary=\"b1\"\r\n\
                   \r\n\
                   --b1\r\n\
                   Content-Type: text/plain; charset=utf-8\r\n\
                   \r\n\
                   .bio{margin:auto}td{font-size:14px}Hi there, here are this week's picks.\r\n\
                   --b1\r\n\
                   Content-Type: text/html; charset=utf-8\r\n\
                   \r\n\
                   <html><head><style>.bio{margin:auto}</style></head>\
                   <body><p>Hi there, here are this week's picks.</p></body></html>\r\n\
                   --b1--\r\n";

        let parsed = parse_body(raw.as_bytes());
        let text = parsed.text.expect("the text part is kept");
        assert!(!text.contains('{'), "the stylesheet must be gone: {text}");
        assert!(text.starts_with("Hi there"));
        assert!(parsed.snippet.starts_with("Hi there"));
        // The HTML is what gets rendered — it must come through untouched.
        assert!(parsed.html.is_some_and(|h| h.contains("<style>")));
    }

    #[test]
    fn parse_body_keeps_css_shown_inside_html() {
        let raw = "From: Dev <dev@example.com>\r\n\
                   MIME-Version: 1.0\r\n\
                   Content-Type: text/html; charset=utf-8\r\n\
                   \r\n\
                   <html><body><p>Use this rule:</p>\
                   <pre>.banner { margin: 0 auto }</pre></body></html>\r\n";

        let parsed = parse_body(raw.as_bytes());
        let text = parsed.text.expect("text is derived from the html");
        assert!(text.contains("margin"), "quoted css must survive: {text}");
    }

    #[test]
    fn strip_quoted_keeps_only_the_words_above_the_attribution() {
        let body = "Sounds good, thanks!\n\n\
                    On Tue, Aug 4, 2026 at 10:00, Ann <ann@example.com> wrote:\n\
                    > the original question\n";
        assert_eq!(strip_quoted(body), "Sounds good, thanks!");
    }

    #[test]
    fn strip_quoted_drops_quote_lines_and_the_signature() {
        let body = "My answer\n> quoted bit\nStill mine\n-- \nSignature line";
        assert_eq!(strip_quoted(body), "My answer\nStill mine");
    }

    /// The contract `smtp::signature_block` relies on: whatever Skim puts below
    /// the sigdash is a sign-off, not the user's words, so style analysis and
    /// language detection never learn from it.
    #[test]
    fn strip_quoted_drops_a_signature_skim_wrote_itself() {
        let sig = crate::mail::smtp::signature_block(Some("Jane Doe\nAcme Inc"));
        assert_eq!(strip_quoted(&format!("My answer{sig}")), "My answer");
    }

    #[test]
    fn strip_quoted_returns_nothing_for_a_bottom_posted_reply() {
        // The whole point of the fallback in `mail::lang`: there are no own
        // words above the attribution, so detection must not rely on this.
        let body = "On Tue, Aug 4, 2026 at 10:00, Ann <ann@example.com> wrote:\n\
                    > die eigentliche Frage\n\n\
                    Meine Antwort steht darunter.";
        assert!(strip_quoted(body).is_empty());
    }

    #[test]
    fn recovers_a_base64_body_whose_closing_boundary_never_arrived() {
        // What a real sender's mailer produced: the last part's base64 ends the
        // message, with no `--b--` after it. mail-parser reads that as a broken
        // transfer encoding and files the part under attachments, undecoded —
        // headers and a blank pane. Nothing else in the payload is wrong.
        let body = base64_lines("<html><body><p>Ваш заказ подтверждён</p></body></html>");
        let raw = format!(
            "From: Travel <noreply@example.com>\r\n\
             Subject: Booking\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/alternative; boundary=\"b1\"\r\n\
             \r\n\
             --b1\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {body}"
        );

        let parsed = parse_body(raw.as_bytes());
        assert!(
            parsed.html.is_some_and(|h| h.contains("подтверждён")),
            "the html part must come back decoded, as the body"
        );
        assert!(
            parsed.attachments.is_empty(),
            "and must not also be filed as an attachment"
        );
        assert!(parsed.snippet.contains("подтверждён"));
    }

    #[test]
    fn recovery_closes_nested_multiparts_innermost_first() {
        let body = base64_lines("<html><body><p>Deep inside</p></body></html>");
        let raw = format!(
            "From: Travel <noreply@example.com>\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"outer\"\r\n\
             \r\n\
             --outer\r\n\
             Content-Type: multipart/alternative; boundary=\"inner\"\r\n\
             \r\n\
             --inner\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {body}"
        );

        let parsed = parse_body(raw.as_bytes());
        assert!(parsed.html.is_some_and(|h| h.contains("Deep inside")));
        assert!(parsed.attachments.is_empty());
    }

    #[test]
    fn a_well_formed_message_is_parsed_without_the_recovery_pass() {
        let body = base64_lines("<html><body><p>Nothing missing here</p></body></html>");
        let raw = format!(
            "From: Travel <noreply@example.com>\r\n\
             MIME-Version: 1.0\r\n\
             Content-Type: multipart/alternative; boundary=\"b1\"\r\n\
             \r\n\
             --b1\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             Content-Transfer-Encoding: base64\r\n\
             \r\n\
             {body}--b1--\r\n"
        );

        let parsed = parse_body(raw.as_bytes());
        assert!(parsed.html.is_some_and(|h| h.contains("Nothing missing")));
        assert!(parsed.attachments.is_empty());
    }

    /// Base64 the way mailers write it: 76-char lines, each CRLF-terminated.
    fn base64_lines(content: &str) -> String {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(content);
        encoded
            .as_bytes()
            .chunks(76)
            .map(|c| format!("{}\r\n", std::str::from_utf8(c).unwrap()))
            .collect()
    }

    #[test]
    fn decode_entities_covers_the_readability_set() {
        assert_eq!(
            decode_entities("a&nbsp;b &amp; &lt;c&gt; &quot;d&quot; &#39;e&#39;"),
            "a b & <c> \"d\" 'e'"
        );
    }

    #[test]
    fn extracts_list_unsubscribe_with_one_click() {
        let msg = headers(
            "From: News <news@example.com>\r\n\
             Subject: Weekly\r\n\
             List-Unsubscribe: <mailto:unsub@example.com?subject=stop>, <https://example.com/u?t=abc>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             \r\n",
        );
        let raw = msg.list_unsubscribe.expect("header should be captured");
        assert!(raw.contains("mailto:unsub@example.com"));
        assert!(raw.contains("https://example.com/u?t=abc"));
        assert!(msg.list_unsubscribe_one_click);
    }

    #[test]
    fn list_unsubscribe_without_post_is_not_one_click() {
        let msg = headers(
            "From: News <news@example.com>\r\n\
             List-Unsubscribe: <https://example.com/u>\r\n\
             \r\n",
        );
        assert!(msg.list_unsubscribe.is_some());
        assert!(!msg.list_unsubscribe_one_click);
    }

    #[test]
    fn no_list_header_means_no_unsubscribe() {
        let msg = headers("From: A Friend <friend@example.com>\r\nSubject: Hi\r\n\r\n");
        assert!(msg.list_unsubscribe.is_none());
        assert!(!msg.list_unsubscribe_one_click);
    }

    #[test]
    fn captures_auth_results_and_reply_to() {
        let msg = headers(
            "From: PayPal <service@paypal.com>\r\n\
             Reply-To: Support <help@evil.example>\r\n\
             Authentication-Results: mx.google.com;\r\n\
             \tspf=pass smtp.mailfrom=paypal.com;\r\n\
             \tdkim=pass header.d=paypal.com;\r\n\
             \tdmarc=fail (p=REJECT) header.from=paypal.com\r\n\
             Subject: Hi\r\n\
             \r\n",
        );
        assert_eq!(msg.reply_to_addr.as_deref(), Some("help@evil.example"));
        assert_eq!(msg.auth_spf.as_deref(), Some("pass"));
        assert_eq!(msg.auth_dkim.as_deref(), Some("pass"));
        assert_eq!(msg.auth_dmarc.as_deref(), Some("fail"));
    }

    #[test]
    fn first_auth_results_header_wins() {
        let msg = headers(
            "Authentication-Results: mx.example.com; dmarc=pass\r\n\
             Authentication-Results: forwarder.example; dmarc=fail\r\n\
             From: A <a@example.com>\r\n\
             \r\n",
        );
        assert_eq!(msg.auth_dmarc.as_deref(), Some("pass"));
    }

    #[test]
    fn absent_security_headers_stay_none() {
        let msg = headers("From: A Friend <friend@example.com>\r\nSubject: Hi\r\n\r\n");
        assert!(msg.reply_to_addr.is_none());
        assert!(msg.auth_spf.is_none());
        assert!(msg.auth_dkim.is_none());
        assert!(msg.auth_dmarc.is_none());
    }

    #[test]
    fn html_to_text_survives_length_changing_unicode() {
        // 'İ' lowercases to two chars — a lowercased copy has shifted byte
        // offsets, which used to desync and panic on a mid-char slice.
        let html = "İİİİ<script>var x = 1;</script><b>текст</b> ürün";
        assert_eq!(html_to_text(html), "İİİİтекст ürün");
    }

    #[test]
    fn html_to_text_strips_uppercase_script_and_style() {
        let html = "<SCRIPT>alert(1)</SCRIPT>hello <STYLE>b{}</STYLE>world";
        assert_eq!(html_to_text(html), "hello world");
    }

    /// `(name, listed as an attachment)` of a one-file message.
    fn one_part(html: &str, headers: &str) -> (Option<String>, bool) {
        let raw = format!(
            "From: a@x.com\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
             --b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n\
             --b\r\n{headers}\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK\r\n--b--\r\n"
        );
        let mut files = parse_body(raw.as_bytes()).attachments;
        assert_eq!(files.len(), 1, "{headers}");
        let file = files.remove(0);
        (file.filename, !file.is_inline)
    }

    #[test]
    fn a_file_is_listed_whatever_its_sender_called_it() {
        let pdf = "Content-Type: application/pdf; name=\"scan.pdf\"";
        for headers in [
            pdf.to_string(),
            format!("{pdf}\r\nContent-Disposition: inline; filename=\"scan.pdf\""),
            format!("{pdf}\r\nContent-Disposition: attachment; filename=\"scan.pdf\""),
            // Gmail and Apple Mail put a content id on every file.
            format!("{pdf}\r\nContent-ID: <f_1@mail.gmail.com>"),
            "Content-Type: image/jpeg; name=\"scan.pdf\"\r\nContent-ID: <x@y>".into(),
        ] {
            assert_eq!(
                one_part("<p>See the scan.</p>", &headers),
                (Some("scan.pdf".into()), true),
                "{headers}"
            );
        }
        // No name at all: one that Windows can open it by.
        assert_eq!(
            one_part("<p>x</p>", "Content-Type: application/pdf"),
            (Some("attachment.pdf".into()), true)
        );
        assert_eq!(
            one_part("<p>x</p>", "Content-Type: application/x-odd"),
            (None, true)
        );
    }

    #[test]
    fn a_picture_shown_in_the_text_is_not_listed_as_a_file() {
        let logo = "Content-Type: image/png; name=\"image001.png\"\r\n\
                    Content-ID: <image001.png@01DC7310.8A2B3C40>";
        for html in [
            "<img src=\"cid:image001.png@01DC7310.8A2B3C40\">",
            "<img src='CID:image001.png@01dc7310.8a2b3c40'>",
            "<img src=\"cid:image001.png%4001DC7310.8A2B3C40\">",
            "<td style=\"background:url(cid:image001.png@01DC7310.8A2B3C40)\">",
        ] {
            assert!(!one_part(html, logo).1, "{html}");
        }
        assert!(
            !one_part(
                "<img src=\"cid:a@b\">",
                "Content-Type: application/octet-stream; name=\"a.png\"\r\nContent-ID: <a@b>"
            )
            .1
        );
        // The same picture with nothing in the text showing it is a file.
        assert!(one_part("<p>Photo attached</p>", logo).1);
        // Said to be an attachment, it is listed even so.
        assert!(
            one_part(
                "<img src=\"cid:a@b\">",
                "Content-Type: image/png; name=\"a.png\"\r\nContent-ID: <a@b>\r\n\
                 Content-Disposition: attachment"
            )
            .1
        );
    }

    #[test]
    fn the_machinery_of_a_message_is_not_offered_as_files() {
        for mime in [
            "message/delivery-status",
            "text/calendar",
            "application/pgp-signature",
            "application/x-pkcs7-signature",
        ] {
            assert!(
                !one_part("<p>x</p>", &format!("Content-Type: {mime}")).1,
                "{mime}"
            );
            // With a name somebody means it to be seen.
            assert!(
                one_part("<p>x</p>", &format!("Content-Type: {mime}; name=\"a.bin\"")).1,
                "{mime}"
            );
        }
    }
}

#[cfg(test)]
mod tnef_tests {
    use super::*;
    use crate::mail::tnef::testing::{attribute, one_file, stream};
    use base64::Engine;

    /// A multipart message as Outlook sends it: a text part (optional) and the
    /// wrapper as an `application/ms-tnef` attachment.
    fn message(text: Option<&str>, wrapper: &[u8], extra_part: &str) -> Vec<u8> {
        labelled(
            text,
            wrapper,
            extra_part,
            "application/ms-tnef",
            "winmail.dat",
        )
    }

    /// The same, with the wrapper part's type and name chosen by the caller.
    fn labelled(
        text: Option<&str>,
        wrapper: &[u8],
        extra_part: &str,
        mime: &str,
        name: &str,
    ) -> Vec<u8> {
        let b64 = base64::engine::general_purpose::STANDARD.encode(wrapper);
        let text_part = text
            .map(|t| format!("--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{t}\r\n"))
            .unwrap_or_default();
        format!(
            "From: a@example.com\r\nSubject: s\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n\
             {text_part}\
             --b\r\nContent-Type: {mime}; name=\"{name}\"\r\n\
             Content-Transfer-Encoding: base64\r\n\
             Content-Disposition: attachment; filename=\"{name}\"\r\n\r\n\
             {b64}\r\n{extra_part}--b--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn the_wrapper_is_replaced_by_the_files_inside_it() {
        let raw = message(Some("See attached."), &one_file("報告.xlsx", b"sheet"), "");
        let body = parse_body(&raw);
        assert_eq!(body.text.as_deref().map(str::trim), Some("See attached."));
        assert_eq!(body.attachments.len(), 1);
        let a = &body.attachments[0];
        assert_eq!(a.filename.as_deref(), Some("報告.xlsx"));
        assert_eq!(a.data, b"sheet");
        assert_eq!(a.size, 5);
        assert!(!a.is_inline);
    }

    #[test]
    fn ordinary_attachments_next_to_the_wrapper_are_kept() {
        let extra = "--b\r\nContent-Type: text/csv; name=\"data.csv\"\r\n\
                     Content-Disposition: attachment; filename=\"data.csv\"\r\n\r\na,b\r\n";
        let raw = message(Some("Hi"), &one_file("inside.pdf", b"pdf"), extra);
        let mut names: Vec<_> = parse_body(&raw)
            .attachments
            .into_iter()
            .filter_map(|a| a.filename)
            .collect();
        names.sort();
        assert_eq!(names, ["data.csv", "inside.pdf"]);
    }

    #[test]
    fn a_formatting_only_wrapper_disappears_when_there_is_a_body() {
        let raw = message(Some("Just text."), &stream(&[]), "");
        assert!(parse_body(&raw).attachments.is_empty());
    }

    #[test]
    fn a_wrapper_that_yields_nothing_is_kept_when_it_is_all_there_is() {
        let raw = message(None, &stream(&[]), "");
        let body = parse_body(&raw);
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].filename.as_deref(), Some("winmail.dat"));
    }

    #[test]
    fn a_wrapper_that_did_not_open_in_full_stays_next_to_what_came_out() {
        let names = |raw: &[u8]| -> Vec<String> {
            let files = parse_body(raw).attachments;
            files.into_iter().filter_map(|a| a.filename).collect()
        };
        let one = one_file("one.pdf", b"pdf");
        let mut cut = [&one[..], &one_file("two.pdf", &[b'x'; 400])[6..]].concat();
        cut.truncate(one.len() + 200);
        for text in [Some("See attached."), None] {
            assert_eq!(names(&message(text, &cut, "")), ["one.pdf", "winmail.dat"]);
        }
        // Whole, but the text is only there as rich text.
        let props = [
            &1u32.to_le_bytes()[..],
            b"\x02\x01\x09\x10\x01\0\0\0\x04\0\0\0LZFu",
        ]
        .concat();
        let rtf = [&one[..], &attribute(1, 0x9003, &props)].concat();
        for blank in [None, Some(" ")] {
            assert_eq!(names(&message(blank, &rtf, "")), ["one.pdf", "winmail.dat"]);
        }
        assert_eq!(names(&message(Some("Same text"), &rtf, "")), ["one.pdf"]);

        // An empty text part does not hide the text in the wrapper either.
        let text = stream(&[attribute(1, 0x800C, b"Real text\0")]);
        let body = parse_body(&message(Some(" "), &text, ""));
        assert_eq!(body.text.as_deref(), Some("Real text"));
        assert!(body.attachments.is_empty());
    }

    #[test]
    fn the_wrapper_supplies_the_body_when_the_message_has_none() {
        let wrapper = stream(&[attribute(1, 0x800C, b"Body from the wrapper\0")]);
        let body = parse_body(&message(None, &wrapper, ""));
        assert_eq!(body.text.as_deref(), Some("Body from the wrapper"));
        assert_eq!(body.snippet, "Body from the wrapper");
        assert!(body.attachments.is_empty());
    }

    #[test]
    fn a_wrapper_disguised_as_another_file_is_not_opened() {
        // A TNEF stream holding an executable, labelled as a PDF so that a
        // gateway's extension blocking lets it through.
        let wrapper = one_file("invoice.pdf.exe", b"MZ");
        let raw = labelled(Some("Hi"), &wrapper, "", "application/pdf", "invoice.pdf");
        let body = parse_body(&raw);
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].filename.as_deref(), Some("invoice.pdf"));
        assert_eq!(body.attachments[0].data, wrapper);
    }

    #[test]
    fn a_wrapper_is_recognised_by_its_type_or_its_name() {
        let wrapper = one_file("a.txt", b"a");
        for (mime, name) in [
            ("application/vnd.ms-tnef", "ATT00001.dat"),
            ("application/octet-stream", "WINMAIL.DAT"),
            ("application/octet-stream", "win.dat"),
        ] {
            let body = parse_body(&labelled(Some("Hi"), &wrapper, "", mime, name));
            let names: Vec<_> = body
                .attachments
                .iter()
                .map(|a| a.filename.as_deref())
                .collect();
            assert_eq!(names, [Some("a.txt")], "{mime} {name}");
        }
    }

    #[test]
    fn a_file_merely_named_winmail_dat_is_left_alone() {
        let raw = message(Some("Hi"), b"not a tnef stream at all", "");
        let body = parse_body(&raw);
        assert_eq!(body.attachments.len(), 1);
        assert_eq!(body.attachments[0].data, b"not a tnef stream at all");
    }

    #[test]
    fn a_footer_under_a_packed_letter_hides_nothing() {
        use base64::Engine as _;
        let pack = |t: &str| base64::engine::general_purpose::STANDARD.encode(t);
        let letter = |kind: &str, text: &str, footer: &str| {
            format!(
                "From: a@x\r\nContent-Type: text/{kind}; charset=utf-8\r\n\
                 Content-Transfer-Encoding: base64\r\n\r\n{}\r\n{footer}",
                pack(text)
            )
        };
        let long = "信件內容 words ".repeat(30);
        let raw = letter("plain", &long, "-- \r\nConfidential & <private>\r\n");
        let text = parse_body(raw.as_bytes()).text.unwrap();
        assert!(text.contains("信件內容 words 信件內容"), "{text}");
        assert!(text.contains("Confidential & <private>"), "{text}");
        let raw = letter("html", "<p>報價 quote</p>", "\r\nSent <b> by gateway");
        let html = parse_body(raw.as_bytes()).html.unwrap();
        assert!(html.contains("<p>報價 quote</p>") && html.contains("Sent &lt;b> by"));
        // One without is left as it is, whatever its line ends.
        for raw in [
            letter("plain", &long, ""),
            letter("plain", &long, "\r\n").replace("\r\n", "\n"),
        ] {
            assert_eq!(with_footer_packed(raw.as_bytes()), None);
            assert!(parse_body(raw.as_bytes())
                .text
                .unwrap()
                .contains("信件內容"));
        }
    }

    #[test]
    fn parts_without_their_boundary_are_found() {
        let text = |kind: &str, body: &str| {
            let raw = format!("From: a@x\r\nContent-Type: {kind}\r\nSubject: s\r\n\r\n{body}");
            parse_body(raw.as_bytes())
        };
        let parts = "--b1\r\nContent-Type: text/plain\r\n\r\nWORDS\r\n--b1\r\n\
                     Content-Type: application/pdf; name=a.pdf\r\n\r\nPDF\r\n--b1--\r\n";
        for kind in [
            "multipart/mixed",
            "multipart/mixed;\r\n boundary=other",
            "multipart/mixed; boundary=b1",
        ] {
            let body = text(kind, parts);
            assert_eq!(body.text.as_deref().map(str::trim), Some("WORDS"), "{kind}");
            assert_eq!(body.attachments.len(), 1, "{kind}");
        }
        let body = text("multipart/mixed; boundary=none", "WORDS in the open\r\n");
        assert!(body.text.unwrap().contains("WORDS in the open"));
    }
}

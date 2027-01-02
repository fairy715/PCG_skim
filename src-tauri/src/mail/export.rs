//! Export a mailbox kept on this computer to mbox files.
//!
//! Fork addition. POP3 accounts and imported archives keep their mail only
//! here, so without an export there is no way to take it along to another
//! computer or client. Every folder becomes one `.mbox` file (mboxrd), nested
//! folders become sub-directories, so the result reads in Thunderbird, Apple
//! Mail — and back into Skim's own importer ([`super::mail_files`]).
//!
//! The original RFC 822 source is not kept (mail is stored parsed), so each
//! message is assembled again from what is: the headers that matter, the text
//! and HTML bodies, and the attachment files. What it cannot give back is the
//! original's exact bytes — signatures over them, odd headers.
//!
//! The database is read a batch at a time, so the reading pane stays
//! responsive however large the archive; files are written between batches.

use crate::db::models::Address;
use crate::db::{queries, Db};
use crate::error::{Result, SkimError};
use base64::Engine;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Messages read per database visit.
const BATCH: usize = 200;

/// One message, as much of it as the database keeps.
#[derive(Debug, Clone)]
pub struct ExportMessage {
    pub id: i64,
    pub date: i64,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub subject: Option<String>,
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Option<String>,
    pub is_read: bool,
    pub is_starred: bool,
    pub html: Option<String>,
    pub text: Option<String>,
    pub attachments: Vec<ExportAttachment>,
}

#[derive(Debug, Clone, Default)]
pub struct ExportAttachment {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub content_id: Option<String>,
    pub inline: bool,
    /// Where the file sits; read only when the message is written.
    pub path: Option<String>,
    pub data: Option<Vec<u8>>,
}

/// What an export wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSummary {
    pub folders: usize,
    pub messages: usize,
    /// Attachments that are not on this computer any more, or never were.
    pub missing: usize,
}

/// Exports being written right now.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Whether an export is being written. A restart would cut its files short.
pub fn is_running() -> bool {
    RUNNING.load(Ordering::Relaxed) > 0
}

/// Counts one export for as long as it lives, however the export ends.
pub struct Exporting;

impl Exporting {
    pub fn start() -> Self {
        RUNNING.fetch_add(1, Ordering::Relaxed);
        Exporting
    }
}

impl Drop for Exporting {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Write every folder of `account_id` under `dest`. Returns the directory the
/// files went to (a new one named after the account) and the counts.
pub async fn export_account(
    db: &Db,
    account_id: &str,
    dest: &Path,
) -> Result<(PathBuf, ExportSummary)> {
    let _exporting = Exporting::start();
    let account = account_id.to_string();
    let (email, delimiter, folders) = db
        .read("export_folders", move |conn| {
            let (email, delimiter): (String, Option<String>) = conn.query_row(
                "SELECT email, folder_delimiter FROM accounts WHERE id = ?1",
                rusqlite::params![account],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let folders = queries::list_folders(conn, &account)?;
            Ok((email, delimiter, folders))
        })
        .await?;
    let delimiter = delimiter
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "/".into());
    let mut taken = std::collections::HashSet::new();
    let root = unique_dir(&dest.join(safe_segment(&email)));
    std::fs::create_dir_all(&root)?;

    let mut summary = ExportSummary::default();
    for folder in folders {
        let folder_id = folder.id;
        let ids: Vec<i64> = db
            .read("export_ids", move |conn| {
                let mut stmt =
                    conn.prepare("SELECT id FROM messages WHERE folder_id = ?1 ORDER BY date, id")?;
                let ids = stmt
                    .query_map(rusqlite::params![folder_id], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<i64>>>()?;
                Ok(ids)
            })
            .await?;
        if ids.is_empty() {
            continue;
        }
        // System folders go by the plain English name every client recognizes
        // on import, whatever the server or the locale calls them.
        let name = match folder.role.as_deref() {
            Some("inbox") => "Inbox",
            Some("sent") => "Sent",
            Some("drafts") => "Drafts",
            Some("trash") => "Trash",
            Some("junk") => "Junk",
            Some("archive") => "Archive",
            _ => folder.display_name.as_str(),
        };
        let path = unique_file(mbox_path(&root, name, &delimiter), &mut taken);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = std::io::BufWriter::new(std::fs::File::create(&path)?);
        for chunk in ids.chunks(BATCH) {
            let chunk = chunk.to_vec();
            let batch = db
                .read("export_batch", move |conn| load_messages(conn, &chunk))
                .await?;
            for mut msg in batch {
                for a in &mut msg.attachments {
                    if a.data.is_none() {
                        a.data = a.path.as_deref().and_then(|p| std::fs::read(p).ok());
                    }
                    if a.data.is_none() {
                        summary.missing += 1;
                        // The place of a picture in the text is seen to be empty.
                        if !a.inline {
                            stand_in(a);
                        }
                    }
                }
                let raw = to_rfc822(&msg);
                append_mbox(&mut out, msg.date, &raw)?;
                summary.messages += 1;
            }
        }
        out.flush()?;
        summary.folders += 1;
    }
    Ok((root, summary))
}

/// A note in the place of a file that is not here: with nothing at all, nobody
/// would ever know that there was one.
fn stand_in(a: &mut ExportAttachment) {
    let name = a.filename.take().unwrap_or_else(|| "attachment".into());
    a.data = Some(
        format!("\"{name}\" was not on the computer this message was exported from.\r\n")
            .into_bytes(),
    );
    a.filename = Some(format!("{name}.missing.txt"));
    a.mime_type = Some("text/plain".into());
    a.content_id = None;
}

/// Read messages with their bodies and attachment records.
pub fn load_messages(
    conn: &rusqlite::Connection,
    ids: &[i64],
) -> rusqlite::Result<Vec<ExportMessage>> {
    let mut out = Vec::with_capacity(ids.len());
    let mut stmt = conn.prepare_cached(
        "SELECT m.date, m.message_id, m.in_reply_to, m.references_ids, m.subject,
                m.from_name, m.from_addr, m.to_addrs, m.cc_addrs, m.is_read, m.is_starred,
                b.body_html, b.body_text, m.bcc_addrs, m.reply_to_addr
           FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
          WHERE m.id = ?1",
    )?;
    let mut atts = conn.prepare_cached(
        "SELECT filename, mime_type, content_id, is_inline, cache_path
           FROM attachments WHERE message_id = ?1 ORDER BY id",
    )?;
    for &id in ids {
        let row = stmt.query_row(rusqlite::params![id], |r| {
            let refs: Option<String> = r.get(3)?;
            Ok(ExportMessage {
                id,
                date: r.get(0)?,
                message_id: r.get(1)?,
                in_reply_to: r.get(2)?,
                references: refs
                    .and_then(|j| serde_json::from_str(&j).ok())
                    .unwrap_or_default(),
                subject: r.get(4)?,
                from: Address {
                    name: r.get(5)?,
                    addr: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                },
                to: queries::addresses_from_json(r.get::<_, Option<String>>(7)?.as_deref()),
                cc: queries::addresses_from_json(r.get::<_, Option<String>>(8)?.as_deref()),
                bcc: queries::addresses_from_json(r.get::<_, Option<String>>(13)?.as_deref()),
                reply_to: r.get(14)?,
                is_read: r.get::<_, i64>(9)? != 0,
                is_starred: r.get::<_, i64>(10)? != 0,
                html: r.get(11)?,
                text: r.get(12)?,
                attachments: Vec::new(),
            })
        });
        let mut msg = match row {
            Ok(m) => m,
            // Gone since the ids were listed (deleted meanwhile): skip it.
            Err(rusqlite::Error::QueryReturnedNoRows) => continue,
            Err(e) => return Err(e),
        };
        msg.attachments = atts
            .query_map(rusqlite::params![id], |r| {
                Ok(ExportAttachment {
                    filename: r.get(0)?,
                    mime_type: r.get(1)?,
                    content_id: r.get(2)?,
                    inline: r.get::<_, i64>(3)? != 0,
                    path: r.get(4)?,
                    data: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        out.push(msg);
    }
    Ok(out)
}

/// Assemble an RFC 822 message from the stored parts. Bodies and attachments
/// go base64-encoded: safe for any content, and no body line can start with
/// "From ".
pub fn to_rfc822(msg: &ExportMessage) -> Vec<u8> {
    let mut h = String::new();
    if let Some(date) = chrono::DateTime::from_timestamp(msg.date, 0).filter(|_| msg.date > 0) {
        header(&mut h, "Date", &date.to_rfc2822());
    }
    header(&mut h, "From", &mailbox(&msg.from));
    if !msg.to.is_empty() {
        header(&mut h, "To", &mailbox_list(&msg.to));
    }
    if !msg.cc.is_empty() {
        header(&mut h, "Cc", &mailbox_list(&msg.cc));
    }
    if !msg.bcc.is_empty() {
        header(&mut h, "Bcc", &mailbox_list(&msg.bcc));
    }
    if let Some(to) = msg.reply_to.as_deref().filter(|s| !s.trim().is_empty()) {
        header(&mut h, "Reply-To", to.trim());
    }
    header(
        &mut h,
        "Subject",
        &encode_word(msg.subject.as_deref().unwrap_or_default()),
    );
    if let Some(id) = msg.message_id.as_deref().filter(|s| !s.trim().is_empty()) {
        header(&mut h, "Message-ID", &angle(id));
    }
    if let Some(id) = msg.in_reply_to.as_deref().filter(|s| !s.trim().is_empty()) {
        header(&mut h, "In-Reply-To", &angle(id));
    }
    if !msg.references.is_empty() {
        let mut refs: Vec<String> = Vec::new();
        for id in msg.references.iter().map(|r| angle(r)) {
            if !refs.contains(&id) {
                refs.push(id);
            }
        }
        header(&mut h, "References", &refs.join(" "));
    }
    // The flags as mbox readers (Thunderbird, mutt) know them.
    header(&mut h, "Status", if msg.is_read { "RO" } else { "O" });
    if msg.is_starred {
        header(&mut h, "X-Status", "F");
    }
    header(&mut h, "MIME-Version", "1.0");

    // Nobody who wrote a part of this message can know it beforehand.
    let tag = format!("skim{}", uuid::Uuid::new_v4().simple());
    let body = body_part(msg, &tag);
    let attachments: Vec<&ExportAttachment> = msg
        .attachments
        .iter()
        .filter(|a| a.data.is_some())
        .collect();
    let mut out = h.into_bytes();
    if attachments.is_empty() {
        out.extend_from_slice(body.as_bytes());
        return out;
    }
    let boundary = format!("=_{tag}_mixed");
    out.extend_from_slice(
        format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\n\n").as_bytes(),
    );
    out.extend_from_slice(format!("--{boundary}\n").as_bytes());
    out.extend_from_slice(body.as_bytes());
    for a in attachments {
        out.extend_from_slice(format!("\n--{boundary}\n").as_bytes());
        let mime = a
            .mime_type
            .as_deref()
            .filter(|m| m.contains('/') && !m.contains(|c: char| c.is_control() || c == '"'))
            .unwrap_or("application/octet-stream");
        // One without a name had none: a calendar next to the text, mostly.
        let named = |key: &str| match a.filename.as_deref().map(one_line) {
            Some(name) => param(key, &name),
            None if a.inline => String::new(),
            None => param(key, "attachment"),
        };
        // A letter in a letter must not be encoded (RFC 2046, 5.2.1): a mail
        // program that keeps to that shows gibberish otherwise.
        let letter = mime.eq_ignore_ascii_case("message/rfc822");
        let mut part = String::new();
        part.push_str(&format!("Content-Type: {mime}{}\n", named("name")));
        part.push_str(match letter {
            true => "Content-Transfer-Encoding: 8bit\n",
            false => "Content-Transfer-Encoding: base64\n",
        });
        let disposition = if a.inline { "inline" } else { "attachment" };
        part.push_str(&format!(
            "Content-Disposition: {disposition}{}\n",
            named("filename")
        ));
        if let Some(cid) = a.content_id.as_deref().filter(|c| !c.trim().is_empty()) {
            part.push_str(&format!("Content-ID: {}\n", angle(cid)));
        }
        part.push('\n');
        out.extend_from_slice(part.as_bytes());
        let data = a.data.as_deref().unwrap_or_default();
        if letter {
            out.extend_from_slice(data);
        } else {
            out.extend_from_slice(base64_lines(data).as_bytes());
        }
    }
    out.extend_from_slice(format!("\n--{boundary}--\n").as_bytes());
    out
}

/// The text part, the HTML part, or both as alternatives — with its own
/// Content-Type header, ready to follow the message headers or a boundary.
fn body_part(msg: &ExportMessage, tag: &str) -> String {
    let text = msg.text.as_deref().filter(|t| !t.is_empty());
    let html = msg.html.as_deref().filter(|t| !t.is_empty());
    let single = |kind: &str, content: &str| {
        format!(
            "Content-Type: text/{kind}; charset=utf-8\nContent-Transfer-Encoding: base64\n\n{}",
            base64_lines(content.as_bytes())
        )
    };
    match (text, html) {
        (Some(t), Some(h)) => {
            let b = format!("=_{tag}_alt");
            format!(
                "Content-Type: multipart/alternative; boundary=\"{b}\"\n\n--{b}\n{}\n--{b}\n{}\n--{b}--\n",
                single("plain", t),
                single("html", h)
            )
        }
        (None, Some(h)) => single("html", h),
        (Some(t), None) => single("plain", t),
        (None, None) => single("plain", ""),
    }
}

/// Append one message in mboxrd form: a `From ` separator line, the message
/// with `From ` lines (however many `>` they already carry) quoted once more,
/// and an empty line.
pub fn append_mbox(out: &mut impl Write, date: i64, raw: &[u8]) -> std::io::Result<()> {
    let when = chrono::DateTime::from_timestamp(date, 0)
        .unwrap_or_default()
        .format("%a %b %e %H:%M:%S %Y");
    writeln!(out, "From - {when}")?;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let quoted = line.iter().take_while(|&&b| b == b'>').count();
        if line[quoted..].starts_with(b"From ") {
            out.write_all(b">")?;
        }
        out.write_all(line)?;
    }
    if !raw.ends_with(b"\n") {
        out.write_all(b"\n")?;
    }
    out.write_all(b"\n")
}

fn header(h: &mut String, name: &str, value: &str) {
    // A value that carries a line break would start a header of its own.
    let clean: String = value.chars().filter(|c| *c != '\r' && *c != '\n').collect();
    h.push_str(name);
    h.push_str(": ");
    h.push_str(&clean);
    h.push('\n');
}

fn angle(id: &str) -> String {
    let id = one_line(id);
    format!("<{}>", id.trim().trim_matches(|c| c == '<' || c == '>'))
}

/// A line break in a value would start a header, or a part, of its own.
fn one_line(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

/// A file name as a parameter of a header. Encoded words are for running text:
/// split over several, a long Chinese name came back with gaps in it.
fn param(key: &str, name: &str) -> String {
    if name.is_ascii() && !name.contains(['"', '\\']) {
        return format!("; {key}=\"{name}\"");
    }
    let mut value = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
            value.push(b as char);
        } else {
            value.push_str(&format!("%{b:02X}"));
        }
    }
    format!(";\n {key}*=UTF-8''{value}")
}

fn mailbox(a: &Address) -> String {
    // Outlook knows people of its own company by name alone. Between the
    // brackets the name is no address, but it is there; on its own it would be
    // taken apart at the comma, or be nothing at all.
    let nameless = a.name.as_deref().is_none_or(|n| n.trim().is_empty());
    if nameless && !a.addr.contains('@') && !a.addr.trim().is_empty() {
        let who = one_line(&a.addr).replace(['<', '>', '"', '\\'], "");
        let shown = match who.is_ascii() {
            true => format!("\"{who}\""),
            false => encode_word(&who),
        };
        return format!("{shown} <{who}>");
    }
    match a.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        Some(name) if name.is_ascii() => {
            let name = name.replace('\\', "\\\\").replace('"', "\\\"");
            format!("\"{name}\" <{}>", a.addr)
        }
        Some(name) => format!("{} <{}>", encode_word(name), a.addr),
        None => a.addr.clone(),
    }
}

fn mailbox_list(list: &[Address]) -> String {
    list.iter().map(mailbox).collect::<Vec<_>>().join(", ")
}

/// RFC 2047: plain ASCII stays as it is, anything else becomes UTF-8 base64
/// encoded-words, split at character boundaries to stay within line limits.
pub fn encode_word(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in s.chars() {
        if chunk.len() + c.len_utf8() > 45 {
            words.push(std::mem::take(&mut chunk));
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(chunk);
    }
    words
        .iter()
        .map(|w| {
            format!(
                "=?UTF-8?B?{}?=",
                base64::engine::general_purpose::STANDARD.encode(w.as_bytes())
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn base64_lines(data: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 76 + 2);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push('\n');
    }
    out
}

/// A folder's file: `Work/Projects` → `<root>/Work/Projects.mbox`. Only the
/// account's own hierarchy separator makes a level, so "v1.2" stays one name
/// on a server that nests with "/".
fn mbox_path(root: &Path, display_name: &str, delimiter: &str) -> PathBuf {
    let parts: Vec<String> = display_name
        .split(delimiter)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(safe_segment)
        .collect();
    let mut path = root.to_path_buf();
    let Some((last, parents)) = parts.split_last() else {
        return root.join("Folder.mbox");
    };
    for p in parents {
        path.push(p);
    }
    path.push(format!("{last}.mbox"));
    path
}

/// `path`, or `name (2).mbox` and so on when another folder already cleaned
/// down to the same file — two folders must never write into one.
fn unique_file(path: PathBuf, taken: &mut std::collections::HashSet<PathBuf>) -> PathBuf {
    let key = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let mut candidate = path.clone();
    let mut n = 2;
    while !taken.insert(key(&candidate)) {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Folder");
        candidate = path.with_file_name(format!("{stem} ({n}).mbox"));
        n += 1;
    }
    candidate
}

/// A name Windows accepts as one path segment.
fn safe_segment(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Long enough for any folder, and short enough for a path.
    let cut: String = cleaned.trim().chars().take(100).collect();
    let trimmed = cut.trim_end_matches(['.', ' ']);
    // These are devices to Windows, with any ending.
    let stem = trimmed.split('.').next().unwrap_or_default().trim_end();
    let device = ["CON", "PRN", "AUX", "NUL"]
        .iter()
        .any(|d| stem.eq_ignore_ascii_case(d))
        || (stem.len() == 4
            && stem.is_char_boundary(3)
            && ["COM", "LPT"]
                .iter()
                .any(|d| stem[..3].eq_ignore_ascii_case(d))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    match trimmed {
        "" => "Mail".into(),
        name if device => format!("_{name}"),
        name => name.to_string(),
    }
}

/// `dir`, or `dir (2)`, `dir (3)`… — whichever does not exist yet, so a second
/// export never writes into the first.
fn unique_dir(dir: &Path) -> PathBuf {
    if !dir.exists() {
        return dir.to_path_buf();
    }
    let base = dir.file_name().map(|n| n.to_string_lossy().into_owned());
    let base = base.unwrap_or_else(|| "Mail".into());
    for n in 2.. {
        let next = dir.with_file_name(format!("{base} ({n})"));
        if !next.exists() {
            return next;
        }
    }
    unreachable!()
}

/// Turn an export failure into the user-facing error.
pub fn io_error(e: std::io::Error) -> SkimError {
    SkimError::other("export", e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_parser::MimeHeaders;

    fn sample() -> ExportMessage {
        ExportMessage {
            id: 7,
            date: 1_765_000_000,
            message_id: Some("<abc@x>".into()),
            in_reply_to: Some("<prev@x>".into()),
            references: vec!["<root@x>".into(), "<prev@x>".into()],
            subject: Some("報價確認 — Q4".into()),
            from: Address {
                name: Some("王小明".into()),
                addr: "wang@example.com".into(),
            },
            to: vec![Address {
                name: Some("Ann".into()),
                addr: "ann@example.com".into(),
            }],
            cc: Vec::new(),
            bcc: vec![Address {
                name: None,
                addr: "boss@example.com".into(),
            }],
            reply_to: Some("office@example.com".into()),
            is_read: true,
            is_starred: true,
            html: Some("<p>您好</p>".into()),
            text: Some("您好\nFrom here on, prices change.".into()),
            attachments: vec![ExportAttachment {
                filename: Some("報價單.pdf".into()),
                mime_type: Some("application/pdf".into()),
                content_id: None,
                inline: false,
                path: None,
                data: Some(b"%PDF-1.4 test".to_vec()),
            }],
        }
    }

    #[test]
    fn a_message_comes_back_through_the_parser_intact() {
        let raw = to_rfc822(&sample());
        let parsed = mail_parser::MessageParser::default()
            .parse(&raw)
            .expect("parses");
        assert_eq!(parsed.subject(), Some("報價確認 — Q4"));
        let from = parsed.from().and_then(|a| a.first()).expect("from");
        assert_eq!(from.name(), Some("王小明"));
        assert_eq!(from.address(), Some("wang@example.com"));
        assert_eq!(parsed.message_id(), Some("abc@x"));
        let bcc = parsed.bcc().and_then(|a| a.first()).expect("bcc");
        assert_eq!(bcc.address(), Some("boss@example.com"));
        assert_eq!(parsed.in_reply_to().as_text(), Some("prev@x"));
        assert_eq!(parsed.date().map(|d| d.to_timestamp()), Some(1_765_000_000));
        assert!(parsed.body_text(0).unwrap().contains("From here on"));
        assert!(parsed.body_html(0).unwrap().contains("您好"));
        let att = parsed.attachments().next().expect("attachment");
        assert_eq!(att.attachment_name(), Some("報價單.pdf"));
        assert_eq!(att.contents(), b"%PDF-1.4 test");
    }

    #[test]
    fn mbox_quotes_from_lines_so_the_importer_splits_correctly() {
        let mut a = sample();
        // A plain-text-only message whose header block cannot be base64'd.
        a.attachments.clear();
        let mut out = Vec::new();
        append_mbox(&mut out, a.date, &to_rfc822(&a)).unwrap();
        append_mbox(
            &mut out,
            a.date + 60,
            b"Subject: two\n\nFrom me\n>From you\n",
        )
        .unwrap();
        let text = String::from_utf8_lossy(&out);
        assert_eq!(text.matches("\nFrom - ").count() + 1, 2, "{text}");
        assert!(text.contains("\n>From me\n>>From you\n"));
    }

    #[test]
    fn folders_map_to_files_windows_accepts() {
        let root = Path::new("/x");
        assert_eq!(mbox_path(root, "Inbox", "/"), root.join("Inbox.mbox"));
        assert_eq!(
            mbox_path(root, "Work/Projects", "/"),
            root.join("Work").join("Projects.mbox")
        );
        assert_eq!(
            mbox_path(root, "Work.Projects", "."),
            root.join("Work").join("Projects.mbox")
        );
        assert_eq!(mbox_path(root, "v1.2", "/"), root.join("v1.2.mbox"));
        assert_eq!(mbox_path(root, "a:b?", "/"), root.join("a_b_.mbox"));
        assert_eq!(safe_segment("  "), "Mail");
    }

    #[test]
    fn two_folders_never_share_a_file() {
        let root = Path::new("/x");
        let mut taken = std::collections::HashSet::new();
        let a = unique_file(mbox_path(root, "a:b", "/"), &mut taken);
        let b = unique_file(mbox_path(root, "a_b", "/"), &mut taken);
        let c = unique_file(mbox_path(root, "A_B", "/"), &mut taken);
        assert_eq!(a, root.join("a_b.mbox"));
        assert_eq!(b, root.join("a_b (2).mbox"));
        assert_eq!(c, root.join("A_B (3).mbox"));
    }

    #[test]
    fn plain_ascii_headers_stay_readable() {
        assert_eq!(encode_word("Hello"), "Hello");
        let long = "測".repeat(40);
        let enc = encode_word(&long);
        assert!(enc.split(' ').all(|w| w.len() <= 75), "{enc}");
    }
}

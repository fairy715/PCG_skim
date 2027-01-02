//! TNEF (`winmail.dat`) unpacking.
//!
//! Fork addition. Outlook, when it believes the recipient is also Outlook,
//! wraps a message's attachments (and its rich-text formatting) into a single
//! `application/ms-tnef` part, usually named `winmail.dat`. Every other mail
//! client then shows one opaque file where the sender attached three. This
//! module opens that wrapper so the files inside can be listed as the
//! attachments they are.
//!
//! Scope: attachment names, content and content ids, plus the plain-text or
//! HTML body when the wrapper carries one, or the words of a rich-text one. An
//! attached message comes out as an `.eml` file beside the files in it.
//!
//! The input is attacker-controlled, so every read is bounds-checked and the
//! parser returns what it has instead of panicking: a truncated or malformed
//! stream yields the attachments that were complete, and says that there was
//! more, so that the wrapper itself is kept.

const SIGNATURE: u32 = 0x223E_9F78;

// Attribute ids (low word of the 32-bit attribute tag).
const ATT_BODY: u16 = 0x800C;
const ATT_ATTACH_DATA: u16 = 0x800F;
const ATT_ATTACH_TITLE: u16 = 0x8010;
const ATT_ATTACH_RENDDATA: u16 = 0x9002;
const ATT_MAPI_PROPS: u16 = 0x9003;
const ATT_ATTACHMENT: u16 = 0x9005;
const ATT_OEM_CODEPAGE: u16 = 0x9007;

const LVL_MESSAGE: u8 = 1;
const LVL_ATTACHMENT: u8 = 2;

// MAPI property ids.
const PR_SUBJECT: u16 = 0x0037;
const PR_CLIENT_SUBMIT_TIME: u16 = 0x0039;
const PR_SENT_REPRESENTING_NAME: u16 = 0x0042;
const PR_SENT_REPRESENTING_EMAIL: u16 = 0x0065;
const PR_SENDER_NAME: u16 = 0x0C1A;
const PR_SENDER_EMAIL: u16 = 0x0C1F;
const PR_SENDER_SMTP: u16 = 0x5D01;
const PR_MESSAGE_DELIVERY_TIME: u16 = 0x0E06;
const PR_BODY: u16 = 0x1000;
const PR_RTF_COMPRESSED: u16 = 0x1009;
const PR_BODY_HTML: u16 = 0x1013;
const PR_ATTACH_DATA: u16 = 0x3701;
const PR_ATTACH_FILENAME: u16 = 0x3704;
const PR_ATTACH_LONG_FILENAME: u16 = 0x3707;
const PR_ATTACH_MIME_TAG: u16 = 0x370E;
const PR_ATTACH_CONTENT_ID: u16 = 0x3712;

// MAPI property types.
const PT_OBJECT: u16 = 0x000D;
const PT_STRING8: u16 = 0x001E;
const PT_UNICODE: u16 = 0x001F;
const PT_BINARY: u16 = 0x0102;
const PT_SYSTIME: u16 = 0x0040;
const MV_FLAG: u16 = 0x1000;

/// Embedded messages are themselves TNEF; this bounds how deep we follow them.
const MAX_DEPTH: u8 = 3;
/// More attachments than this in one wrapper is not mail, it is an attack.
pub(crate) const MAX_ATTACHMENTS: usize = 500;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TnefAttachment {
    pub filename: Option<String>,
    pub mime_type: Option<String>,
    pub content_id: Option<String>,
    pub data: Vec<u8>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tnef {
    pub attachments: Vec<TnefAttachment>,
    pub text: Option<String>,
    pub html: Option<String>,
    /// What an attached message says of itself; the outer one has headers.
    subject: Option<String>,
    from_name: Option<String>,
    from_addr: Option<String>,
    date: Option<i64>,
    /// Something in the wrapper could not be brought out: the stream was cut
    /// short or damaged, a named file came without its content, or the text of
    /// an attached message could not be read. The wrapper is the only place
    /// that still has it.
    pub incomplete: bool,
    /// The text is there only as rich text that could not be read.
    pub rtf_only: bool,
    /// The text was brought out of rich text that held more than words: a
    /// picture, a link. Only the wrapper still has that.
    pub rtf_lossy: bool,
}

/// Cheap test for "this is a TNEF stream", by its 4-byte signature.
pub fn is_tnef(data: &[u8]) -> bool {
    data.len() >= 6 && u32::from_le_bytes([data[0], data[1], data[2], data[3]]) == SIGNATURE
}

/// Unpack a TNEF stream. `None` when the data is not TNEF at all.
pub fn decode(data: &[u8]) -> Option<Tnef> {
    decode_at(data, 0)
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    /// Skip the padding that aligns variable-length MAPI values to 4 bytes.
    fn skip_padding(&mut self, len: usize) -> Option<()> {
        self.take((4 - len % 4) % 4).map(|_| ())
    }
}

fn decode_at(data: &[u8], depth: u8) -> Option<Tnef> {
    if !is_tnef(data) {
        return None;
    }
    let mut r = Reader::new(data);
    r.u32()?; // signature
    r.u16()?; // key

    let mut out = Tnef::default();
    let mut codepage: u32 = 1252;
    // The attachment being assembled; RENDDATA opens a new one.
    let mut current: Option<TnefAttachment> = None;
    // Title from the legacy attribute — the MAPI long filename, when present,
    // is the real name and wins.
    let mut legacy_title: Option<String> = None;
    // The attachment in hand was an attached message whose own files were
    // already listed; the shell around them is not a file of its own.
    let mut expanded = false;
    // Content for the attachment in hand actually arrived — possibly empty.
    // A name whose content never came (a cut-short stream) is not a file.
    let mut has_data = false;
    // What the `.eml` files may come to together. Each holds its files once
    // more, and rich text is a good deal larger than it was compressed.
    let room = data.len().saturating_mul(3) + 16 * 1024 * 1024;
    let mut written = 0;
    let mut has_rtf = false;
    let mut rtf = None;

    // Every `?`-like exit below is a `break`: whatever was complete is kept.
    // Some gateways leave a line break or padding behind the last attribute.
    let end = data
        .iter()
        .rposition(|b| !b" \t\r\n\0".contains(b))
        .map_or(0, |last| last + 1);
    while r.pos < end {
        let header = (r.u8(), r.u32(), r.u32());
        let (Some(level), Some(tag), Some(len)) = header else {
            out.incomplete = true;
            break;
        };
        let Some(value) = r.take(len as usize) else {
            out.incomplete = true;
            break;
        };
        // There are no other levels: from here on the stream is out of step.
        if !matches!(level, LVL_MESSAGE | LVL_ATTACHMENT) {
            out.incomplete = true;
            break;
        }
        if r.u16().is_none() {
            // Missing checksum on the last attribute: the value itself is whole.
        }
        let id = (tag & 0xFFFF) as u16;

        match (level, id) {
            (LVL_MESSAGE, ATT_OEM_CODEPAGE) => {
                if let Some(cp) = Reader::new(value).u32() {
                    codepage = cp;
                }
            }
            (LVL_MESSAGE, ATT_BODY) => {
                let text = decode_string8(value, codepage);
                if !text.trim().is_empty() {
                    out.text.get_or_insert(text);
                }
            }
            (LVL_MESSAGE, ATT_MAPI_PROPS) => {
                for prop in parse_props(value).0 {
                    match (prop.id, &prop.value) {
                        (PR_RTF_COMPRESSED, PropValue::Bytes(b)) => {
                            has_rtf = true;
                            rtf = crate::mail::rtf::text_of_compressed(b);
                        }
                        (PR_RTF_COMPRESSED, _) => has_rtf = true,
                        (PR_CLIENT_SUBMIT_TIME, PropValue::Time(t)) => out.date = Some(*t),
                        (PR_MESSAGE_DELIVERY_TIME, PropValue::Time(t)) => {
                            out.date.get_or_insert(*t);
                        }
                        (PR_BODY, PropValue::Text(t)) if !t.trim().is_empty() => {
                            out.text.get_or_insert_with(|| t.clone());
                        }
                        (PR_BODY, PropValue::Bytes(b)) => {
                            let t = decode_string8(b, codepage);
                            if !t.trim().is_empty() {
                                out.text.get_or_insert(t);
                            }
                        }
                        (PR_BODY_HTML, PropValue::Text(t)) if !t.trim().is_empty() => {
                            out.html.get_or_insert_with(|| t.clone());
                        }
                        (PR_BODY_HTML, PropValue::Bytes(b)) => {
                            let t = decode_string8(b, codepage);
                            if !t.trim().is_empty() {
                                out.html.get_or_insert(t);
                            }
                        }
                        (PR_SUBJECT, v) => out.subject = v.text(codepage),
                        (PR_SENDER_NAME | PR_SENT_REPRESENTING_NAME, v) => {
                            out.from_name = out.from_name.or_else(|| v.text(codepage));
                        }
                        (PR_SENDER_SMTP, v) => out.from_addr = v.text(codepage),
                        (PR_SENDER_EMAIL | PR_SENT_REPRESENTING_EMAIL, v) => {
                            // Inside a company this is a directory name.
                            let addr = v.text(codepage).filter(|a| a.contains('@'));
                            out.from_addr = out.from_addr.or(addr);
                        }
                        _ => {}
                    }
                }
            }
            (LVL_ATTACHMENT, ATT_ATTACH_RENDDATA) => {
                finish(
                    &mut out,
                    current.take(),
                    legacy_title.take(),
                    expanded,
                    has_data,
                );
                expanded = false;
                has_data = false;
                current = Some(TnefAttachment::default());
            }
            (LVL_ATTACHMENT, ATT_ATTACH_TITLE) => {
                legacy_title = Some(decode_string8(value, codepage));
                current.get_or_insert_with(TnefAttachment::default);
            }
            (LVL_ATTACHMENT, ATT_ATTACH_DATA) => {
                current.get_or_insert_with(TnefAttachment::default).data = value.to_vec();
                has_data = true;
            }
            (LVL_ATTACHMENT, ATT_ATTACHMENT) => {
                let att = current.get_or_insert_with(TnefAttachment::default);
                let mut short_name = None;
                let (props, whole) = parse_props(value);
                out.incomplete |= !whole;
                for prop in props {
                    match (prop.id, prop.value) {
                        (PR_ATTACH_LONG_FILENAME, v) => att.filename = v.into_text(codepage),
                        (PR_ATTACH_FILENAME, v) => short_name = v.into_text(codepage),
                        (PR_ATTACH_MIME_TAG, v) => att.mime_type = v.into_text(codepage),
                        (PR_ATTACH_CONTENT_ID, v) => att.content_id = v.into_text(codepage),
                        (PR_ATTACH_DATA, PropValue::Bytes(b)) if att.data.is_empty() => {
                            att.data = b;
                            has_data = true;
                        }
                        (PR_ATTACH_DATA, PropValue::Object(b)) => {
                            // An attached message is itself TNEF, and its own
                            // files are what the reader is after. Any other
                            // object — an embedded Word or Excel document is an
                            // OLE compound file — is kept as the file it is.
                            let inner = (depth < MAX_DEPTH)
                                .then(|| decode_at(&b, depth + 1))
                                .flatten();
                            match inner {
                                Some(inner) => {
                                    out.incomplete |=
                                        inner.incomplete || inner.rtf_only || inner.rtf_lossy;
                                    // Its files are listed and are in the
                                    // `.eml`: done at every level, a few
                                    // nested messages would grow tenfold.
                                    let has_text = inner.text.is_some() || inner.html.is_some();
                                    let letter = (has_text && depth == 0 && written < room)
                                        .then(|| as_letter(&inner));
                                    out.incomplete |= has_text && letter.is_none();
                                    if let Some(letter) = letter {
                                        written += letter.data.len();
                                        out.attachments.push(letter);
                                    }
                                    out.attachments.extend(inner.attachments);
                                    expanded = true;
                                }
                                None if att.data.is_empty() => {
                                    att.data = b;
                                    has_data = true;
                                }
                                None => {}
                            }
                        }
                        _ => {}
                    }
                }
                if att.filename.is_none() {
                    att.filename = short_name;
                }
            }
            _ => {}
        }
        if out.attachments.len() > MAX_ATTACHMENTS {
            break;
        }
    }
    finish(&mut out, current, legacy_title, expanded, has_data);
    out.incomplete |= out.attachments.len() > MAX_ATTACHMENTS;
    out.attachments.truncate(MAX_ATTACHMENTS);
    if out.text.is_none() && out.html.is_none() {
        out.rtf_only = has_rtf && rtf.is_none();
        out.rtf_lossy = rtf.as_ref().is_some_and(|words| words.lossy);
        out.text = rtf.map(|words| words.text);
    }
    Some(out)
}

/// An attached message with a text of its own, as the `.eml` file it would
/// have been in any other mail program. One that only carries files is those.
fn as_letter(inner: &Tnef) -> TnefAttachment {
    use crate::mail::export::{to_rfc822, ExportAttachment, ExportMessage};
    let pictures = crate::mail::parse::Pictures::of(inner.html.as_deref());
    let title = inner
        .subject
        .as_deref()
        .map_or_else(String::new, |s| s.replace(['/', '\\'], "-"));
    let data = to_rfc822(&ExportMessage {
        id: 0,
        date: inner.date.unwrap_or(0),
        message_id: None,
        in_reply_to: None,
        references: Vec::new(),
        subject: inner.subject.clone(),
        from: crate::db::models::Address {
            name: inner.from_name.clone(),
            addr: inner.from_addr.clone().unwrap_or_default(),
        },
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        reply_to: None,
        is_read: true,
        is_starred: false,
        html: inner.html.clone(),
        text: inner.text.clone(),
        attachments: inner
            .attachments
            .iter()
            .map(|a| ExportAttachment {
                filename: a.filename.clone(),
                mime_type: a.mime_type.clone(),
                content_id: a.content_id.clone(),
                inline: pictures.show(a.mime_type.as_deref(), a.content_id.as_deref()),
                path: None,
                data: Some(a.data.clone()),
            })
            .collect(),
    });
    TnefAttachment {
        filename: Some(format!(
            "{}.eml",
            if title.is_empty() { "message" } else { &title }
        )),
        mime_type: Some("message/rfc822".into()),
        content_id: None,
        data,
    }
}

/// Close the attachment being assembled and keep it if it carries content.
fn finish(
    out: &mut Tnef,
    current: Option<TnefAttachment>,
    legacy_title: Option<String>,
    expanded: bool,
    has_data: bool,
) {
    let Some(mut att) = current else { return };
    if att.filename.as_deref().is_none_or(|n| n.trim().is_empty()) {
        att.filename = legacy_title;
    }
    att.filename = att
        .filename
        .map(|n| base_name(&n))
        .filter(|n| !n.is_empty());
    att.mime_type = att.mime_type.filter(|m| !m.trim().is_empty());
    att.content_id = att
        .content_id
        .map(|c| c.trim_matches(['<', '>', ' ']).to_string())
        .filter(|c| !c.is_empty());
    // A file the sender attached is listed even when it is empty — Outlook
    // writes zero-byte files with their name like any other. A name whose
    // content never arrived is a cut-short stream, not an empty file; an
    // entry with no name and no bytes is a placeholder; and the shell of an
    // attached message whose files were listed is not a file at all.
    let empty_file = has_data && att.filename.is_some();
    if !expanded && (!att.data.is_empty() || empty_file) {
        out.attachments.push(att);
    } else if !expanded && att.filename.is_some() {
        out.incomplete = true;
    }
}

/// The file name without any directory the sender's path carried.
fn base_name(name: &str) -> String {
    name.rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim()
        .to_string()
}

enum PropValue {
    Text(String),
    Bytes(Vec<u8>),
    /// `PT_OBJECT` content with its 16-byte interface id already removed.
    Object(Vec<u8>),
    /// Unix seconds.
    Time(i64),
}

impl PropValue {
    fn into_text(self, codepage: u32) -> Option<String> {
        self.text(codepage)
    }

    fn text(&self, codepage: u32) -> Option<String> {
        let text = match self {
            PropValue::Text(t) => t.clone(),
            PropValue::Bytes(b) => decode_string8(b, codepage),
            PropValue::Object(_) | PropValue::Time(_) => return None,
        };
        Some(text).filter(|t| !t.trim().is_empty())
    }
}

struct Prop {
    id: u16,
    value: PropValue,
}

/// Parse a MAPI property block, returning the string/binary properties and
/// skipping over everything else. Stops at the first value it cannot size, and
/// says whether it got to the end.
fn parse_props(data: &[u8]) -> (Vec<Prop>, bool) {
    let mut props = Vec::new();
    let mut r = Reader::new(data);
    let Some(count) = r.u32() else {
        return (props, false);
    };
    for _ in 0..count {
        if parse_prop(&mut r, &mut props).is_none() {
            return (props, false);
        }
    }
    (props, true)
}

fn parse_prop(r: &mut Reader<'_>, props: &mut Vec<Prop>) -> Option<()> {
    let raw_type = r.u16()?;
    let id = r.u16()?;
    // Named properties carry their name inline, before the value.
    if id >= 0x8000 {
        r.take(16)?; // property set GUID
        let kind = r.u32()?;
        if kind == 0 {
            r.u32()?; // numeric name
        } else {
            let len = r.u32()? as usize;
            r.take(len)?;
            r.skip_padding(len)?;
        }
    }
    let multi = raw_type & MV_FLAG != 0;
    let ty = raw_type & !MV_FLAG;
    match ty {
        PT_SYSTIME if !multi => {
            let ticks = u64::from(r.u32()?) | u64::from(r.u32()?) << 32;
            // 100 ns since 1601.
            let unix = i64::try_from(ticks / 10_000_000).ok()? - 11_644_473_600;
            if unix > 0 {
                let value = PropValue::Time(unix);
                props.push(Prop { id, value });
            }
        }
        PT_STRING8 | PT_UNICODE | PT_BINARY | PT_OBJECT => {
            // Variable-length values always carry a count, even when single.
            let values = r.u32()?;
            for i in 0..values {
                let len = r.u32()? as usize;
                let bytes = r.take(len)?;
                r.skip_padding(len)?;
                // Only the first value of a multi-valued property is of use.
                if i > 0 {
                    continue;
                }
                let value = match ty {
                    PT_UNICODE => PropValue::Text(decode_utf16(bytes)),
                    PT_OBJECT => PropValue::Object(bytes.get(16..).unwrap_or_default().to_vec()),
                    _ => PropValue::Bytes(bytes.to_vec()),
                };
                props.push(Prop { id, value });
            }
        }
        _ => {
            let width: usize = match ty {
                // Short, long, float, error, boolean: padded to 4 bytes.
                0x0002 | 0x0003 | 0x0004 | 0x000A | 0x000B => 4,
                // Double, currency, application time, int64, file time.
                0x0005 | 0x0006 | 0x0007 | 0x0014 | 0x0040 => 8,
                // GUID.
                0x0048 => 16,
                // Unknown type: its size is unknowable, so stop here.
                _ => return None,
            };
            let values = if multi { r.u32()? as usize } else { 1 };
            r.take(width.checked_mul(values)?)?;
        }
    }
    Some(())
}

fn decode_utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// Decode an 8-bit string: UTF-8 when it is valid UTF-8 (which covers plain
/// ASCII), otherwise the wrapper's declared Windows code page.
pub(crate) fn decode_string8(bytes: &[u8], codepage: u32) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let bytes = &bytes[..end];
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (text, _, _) = encoding_for(codepage).decode(bytes);
    text.into_owned()
}

/// Decode an 8-bit string that is in one of `pages`: the first it is valid
/// in, or the first of all. A page of single bytes takes anything for its own,
/// so those are asked last: Chinese mail kept by an English Outlook names both.
pub(crate) fn decode_in_one_of(bytes: &[u8], pages: &[u32]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let single = |page: &&u32| encoding_for(**page).is_single_byte();
    let asked = pages.iter().filter(|page| !single(page));
    let valid = asked.chain(pages.iter().filter(single)).find(|page| {
        let encoding = encoding_for(**page);
        encoding
            .decode_without_bom_handling_and_without_replacement(&bytes[..end])
            .is_some()
    });
    decode_string8(bytes, *valid.or(pages.first()).unwrap_or(&1252))
}

/// The code page programs without Unicode use on this computer. Text from an
/// old Outlook that does not name its own is in this one: the file is usually
/// opened where, or in the country where, it was written.
pub(crate) fn system_code_page() -> u32 {
    #[cfg(windows)]
    // SAFETY: takes nothing and cannot fail.
    return unsafe { windows::Win32::Globalization::GetACP() };
    #[cfg(not(windows))]
    1252
}

/// The same for a text whose own page is named first: that one is asked first,
/// whatever it is.
pub(crate) fn decode_named_first(bytes: &[u8], pages: &[u32]) -> String {
    let fits = |page: &&u32| {
        encoding_for(**page)
            .decode_without_bom_handling_and_without_replacement(bytes)
            .is_some()
    };
    let page = pages.iter().find(fits).or(pages.first());
    decode_string8(bytes, *page.unwrap_or(&1252))
}

/// Decode bytes that are known to be in `codepage`.
pub(crate) fn decode_page(bytes: &[u8], codepage: u32) -> String {
    let (text, _) = encoding_for(codepage).decode_without_bom_handling(bytes);
    text.into_owned()
}

pub(crate) fn encoding_for(codepage: u32) -> &'static encoding_rs::Encoding {
    use encoding_rs::*;
    match codepage {
        874 => WINDOWS_874,
        932 => SHIFT_JIS,
        936 => GBK,
        949 | 51949 => EUC_KR,
        950 => BIG5,
        866 => IBM866,
        20866 => KOI8_R,
        21866 => KOI8_U,
        28592 => ISO_8859_2,
        28595 => ISO_8859_5,
        28597 => ISO_8859_7,
        28605 => ISO_8859_15,
        50220..=50222 => ISO_2022_JP,
        51932 => EUC_JP,
        54936 => GB18030,
        1250 => WINDOWS_1250,
        1251 => WINDOWS_1251,
        1253 => WINDOWS_1253,
        1254 => WINDOWS_1254,
        1255 => WINDOWS_1255,
        1256 => WINDOWS_1256,
        1257 => WINDOWS_1257,
        1258 => WINDOWS_1258,
        65001 => UTF_8,
        _ => WINDOWS_1252,
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Builders for TNEF streams, shared with the parser's tests.
    use super::*;

    pub fn attribute(level: u8, id: u16, value: &[u8]) -> Vec<u8> {
        let mut out = vec![level];
        out.extend_from_slice(&(0x0006_0000u32 | u32::from(id)).to_le_bytes());
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value);
        let sum: u32 = value.iter().map(|b| u32::from(*b)).sum();
        out.extend_from_slice(&((sum & 0xFFFF) as u16).to_le_bytes());
        out
    }

    pub fn stream(attributes: &[Vec<u8>]) -> Vec<u8> {
        let mut out = SIGNATURE.to_le_bytes().to_vec();
        out.extend_from_slice(&1u16.to_le_bytes());
        for a in attributes {
            out.extend_from_slice(a);
        }
        out
    }

    fn padded(bytes: &[u8]) -> Vec<u8> {
        let mut out = (bytes.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(bytes);
        out.resize(out.len() + (4 - bytes.len() % 4) % 4, 0);
        out
    }

    pub fn prop_unicode(id: u16, text: &str) -> Vec<u8> {
        let mut bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        bytes.extend_from_slice(&[0, 0]);
        let mut out = PT_UNICODE.to_le_bytes().to_vec();
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend(padded(&bytes));
        out
    }

    pub fn prop_binary(ty: u16, id: u16, bytes: &[u8]) -> Vec<u8> {
        let mut out = ty.to_le_bytes().to_vec();
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend(padded(bytes));
        out
    }

    pub fn prop_long(id: u16, value: u32) -> Vec<u8> {
        let mut out = 0x0003u16.to_le_bytes().to_vec();
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&value.to_le_bytes());
        out
    }

    pub fn props(list: &[Vec<u8>]) -> Vec<u8> {
        let mut out = (list.len() as u32).to_le_bytes().to_vec();
        for p in list {
            out.extend_from_slice(p);
        }
        out
    }

    /// A wrapper holding one file, the way Outlook writes it.
    pub fn one_file(name: &str, content: &[u8]) -> Vec<u8> {
        stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, content),
            attribute(
                LVL_ATTACHMENT,
                ATT_ATTACHMENT,
                &props(&[prop_unicode(PR_ATTACH_LONG_FILENAME, name)]),
            ),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn anything_without_the_signature_is_not_tnef() {
        assert!(decode(b"").is_none());
        assert!(decode(b"%PDF-1.7 not a wrapper").is_none());
        assert!(!is_tnef(&SIGNATURE.to_le_bytes())); // signature but no key
    }

    #[test]
    fn an_empty_wrapper_holds_nothing() {
        let t = decode(&stream(&[])).unwrap();
        assert_eq!(t, Tnef::default());
    }

    #[test]
    fn unpacks_a_file_with_its_long_name() {
        let t = decode(&one_file("Quarterly report.xlsx", b"spreadsheet bytes")).unwrap();
        assert_eq!(t.attachments.len(), 1);
        assert_eq!(
            t.attachments[0].filename.as_deref(),
            Some("Quarterly report.xlsx")
        );
        assert_eq!(t.attachments[0].data, b"spreadsheet bytes");
    }

    #[test]
    fn several_files_stay_separate_and_in_order() {
        let data = stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"a.txt\0"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"first"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"b.txt\0"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"second"),
        ]);
        let t = decode(&data).unwrap();
        let names: Vec<_> = t
            .attachments
            .iter()
            .map(|a| a.filename.clone().unwrap())
            .collect();
        assert_eq!(names, ["a.txt", "b.txt"]);
        assert_eq!(t.attachments[1].data, b"second");
    }

    #[test]
    fn the_long_name_wins_over_the_8_3_title() {
        let data = stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"QUARTE~1.XLS\0"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"x"),
            attribute(
                LVL_ATTACHMENT,
                ATT_ATTACHMENT,
                &props(&[
                    prop_long(0x3705, 1), // attach method: skipped over
                    prop_unicode(PR_ATTACH_LONG_FILENAME, "Quarterly report.xlsx"),
                    prop_unicode(PR_ATTACH_MIME_TAG, "application/vnd.ms-excel"),
                    prop_unicode(PR_ATTACH_CONTENT_ID, "<img1@host>"),
                ]),
            ),
        ]);
        let a = &decode(&data).unwrap().attachments[0];
        assert_eq!(a.filename.as_deref(), Some("Quarterly report.xlsx"));
        assert_eq!(a.mime_type.as_deref(), Some("application/vnd.ms-excel"));
        assert_eq!(a.content_id.as_deref(), Some("img1@host"));
    }

    #[test]
    fn text_is_read_in_the_code_page_it_is_valid_in() {
        let (big5, _, _) = encoding_rs::BIG5.encode("寄件備份");
        let (sjis, _, _) = encoding_rs::SHIFT_JIS.encode("受信トレイ");
        assert_eq!(decode_in_one_of(&big5, &[950, 65001]), "寄件備份");
        // The first one named is wrong for it.
        assert_eq!(decode_in_one_of(&big5, &[65001, 950]), "寄件備份");
        assert_eq!(decode_in_one_of(&sjis, &[65001, 932]), "受信トレイ");
        assert_eq!(decode_in_one_of(b"Inbox\0junk", &[950, 950]), "Inbox");
        // Western by name, and Chinese by what it holds; and the other way.
        assert_eq!(decode_in_one_of(&big5, &[1252, 950]), "寄件備份");
        assert_eq!(decode_in_one_of(b"Caf\xE9", &[950, 1252]), "Café");
        assert_eq!(decode_in_one_of(b"Caf\xE9", &[1252, 1252]), "Café");
        // HTML says what it is in, and a Chinese Outlook kept it.
        let quotes = b"don\x92t, it\x92s";
        assert_eq!(decode_named_first(quotes, &[1252, 936]), "don’t, it’s");
        assert_eq!(decode_named_first(&big5, &[65001, 950]), "寄件備份");
        // Valid in none: the first, with marks where it does not fit.
        assert!(decode_in_one_of(b"\xFF\xFFa", &[950, 65001]).ends_with('a'));
    }

    #[test]
    fn a_big5_file_name_is_decoded_by_the_declared_code_page() {
        // "報告.txt" in Big5, with the wrapper declaring code page 950.
        let big5 = [0xB3, 0xF8, 0xA7, 0x69, b'.', b't', b'x', b't', 0];
        let mut codepage = 950u32.to_le_bytes().to_vec();
        codepage.extend_from_slice(&0u32.to_le_bytes());
        let data = stream(&[
            attribute(LVL_MESSAGE, ATT_OEM_CODEPAGE, &codepage),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, &big5),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"x"),
        ]);
        let a = &decode(&data).unwrap().attachments[0];
        assert_eq!(a.filename.as_deref(), Some("報告.txt"));
    }

    #[test]
    fn a_sender_path_is_reduced_to_the_file_name() {
        let t = decode(&one_file("C:\\Users\\ann\\..\\secret\\plan.docx", b"x")).unwrap();
        assert_eq!(t.attachments[0].filename.as_deref(), Some("plan.docx"));
    }

    #[test]
    fn content_can_arrive_as_a_mapi_property() {
        let data = stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(
                LVL_ATTACHMENT,
                ATT_ATTACHMENT,
                &props(&[
                    prop_unicode(PR_ATTACH_LONG_FILENAME, "note.txt"),
                    prop_binary(PT_BINARY, PR_ATTACH_DATA, b"from a property"),
                ]),
            ),
        ]);
        let a = &decode(&data).unwrap().attachments[0];
        assert_eq!(a.data, b"from a property");
    }

    #[test]
    fn files_inside_an_attached_message_are_surfaced() {
        let inner = one_file("inner.pdf", b"pdf bytes");
        let mut object = vec![0u8; 16]; // interface id
        object.extend_from_slice(&inner);
        let data = stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(
                LVL_ATTACHMENT,
                ATT_ATTACHMENT,
                &props(&[prop_binary(PT_OBJECT, PR_ATTACH_DATA, &object)]),
            ),
        ]);
        let t = decode(&data).unwrap();
        assert_eq!(t.attachments.len(), 1);
        assert_eq!(t.attachments[0].filename.as_deref(), Some("inner.pdf"));
    }

    /// Outlook embeds a pasted Office document as an OLE storage object
    /// (interface id IStorage, then a compound file). Found in a real sample.
    #[test]
    fn an_embedded_document_is_kept_as_a_file() {
        let mut object = vec![0x0B, 0, 0, 0, 0, 0, 0, 0, 0xC0, 0, 0, 0, 0, 0, 0, 0x46];
        object.extend_from_slice(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1, 1, 2, 3]);
        let data = stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"Untitled_Attachment\0"),
            attribute(
                LVL_ATTACHMENT,
                ATT_ATTACHMENT,
                &props(&[prop_binary(PT_OBJECT, PR_ATTACH_DATA, &object)]),
            ),
        ]);
        let t = decode(&data).unwrap();
        assert_eq!(t.attachments.len(), 1);
        let a = &t.attachments[0];
        assert_eq!(a.filename.as_deref(), Some("Untitled_Attachment"));
        assert_eq!(
            &a.data[..4],
            &[0xD0, 0xCF, 0x11, 0xE0],
            "the compound file, without the id"
        );
    }

    /// A real sample attaches AUTOEXEC.BAT and CONFIG.SYS with no bytes.
    #[test]
    fn an_empty_file_with_a_name_is_still_listed() {
        let data = stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b""),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"CONFIG.SYS\0"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"[boot loader]"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"boot.ini\0"),
        ]);
        let names: Vec<_> = decode(&data)
            .unwrap()
            .attachments
            .into_iter()
            .map(|a| (a.filename.unwrap(), a.data.len()))
            .collect();
        assert_eq!(
            names,
            [("CONFIG.SYS".to_string(), 0), ("boot.ini".to_string(), 13)]
        );
    }

    #[test]
    fn nesting_is_followed_only_so_deep() {
        let mut data = one_file("deep.txt", b"x");
        for _ in 0..10 {
            let mut object = vec![0u8; 16];
            object.extend_from_slice(&data);
            data = stream(&[
                attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
                attribute(
                    LVL_ATTACHMENT,
                    ATT_ATTACHMENT,
                    &props(&[prop_binary(PT_OBJECT, PR_ATTACH_DATA, &object)]),
                ),
            ]);
        }
        // Past the limit the innermost wrapper is not opened; it is kept as
        // an opaque file rather than lost.
        let t = decode(&data).unwrap();
        assert_eq!(t.attachments.len(), 1);
        assert!(is_tnef(&t.attachments[0].data[16..]) || is_tnef(&t.attachments[0].data));
    }

    #[test]
    fn the_body_is_read_when_the_wrapper_carries_one() {
        let data = stream(&[
            attribute(LVL_MESSAGE, ATT_BODY, b"Plain body\0"),
            attribute(
                LVL_MESSAGE,
                ATT_MAPI_PROPS,
                &props(&[prop_binary(PT_BINARY, PR_BODY_HTML, b"<p>Rich body</p>")]),
            ),
        ]);
        let t = decode(&data).unwrap();
        assert_eq!(t.text.as_deref(), Some("Plain body"));
        assert_eq!(t.html.as_deref(), Some("<p>Rich body</p>"));
    }

    #[test]
    fn a_truncated_stream_keeps_what_was_complete() {
        let mut data = stream(&[
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"whole.txt\0"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"complete"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"cut.txt\0"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"this one is cut short"),
        ]);
        data.truncate(data.len() - 10);
        let t = decode(&data).unwrap();
        assert_eq!(t.attachments.len(), 1);
        assert_eq!(t.attachments[0].filename.as_deref(), Some("whole.txt"));
        assert!(t.incomplete);
    }

    #[test]
    fn what_could_not_be_brought_out_is_reported() {
        let start = || attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]);
        let whole = one_file("a.txt", b"a");
        assert!(!decode(&whole).unwrap().incomplete);
        // Padding behind the last attribute is not a piece of a file.
        assert!(
            !decode(&[&whole[..], b"\r\n\0\0"].concat())
                .unwrap()
                .incomplete
        );

        // Cut anywhere past the first attribute.
        let two = [&whole[..], &one_file("b.txt", b"b")[6..]].concat();
        for cut in [two.len() - 30, whole.len() + 3, whole.len() - 30] {
            assert!(decode(&two[..cut]).unwrap().incomplete, "cut at {cut}");
        }
        // Damaged in the middle: an attribute of a level that does not exist.
        assert!(
            decode(&stream(&[start(), attribute(7, 1, b"?")]))
                .unwrap()
                .incomplete
        );
        // A name, and no content for it.
        let named = [
            start(),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_TITLE, b"plan.dwg\0"),
        ];
        assert!(decode(&stream(&named)).unwrap().incomplete);
        // A file's properties stop at something unknown.
        let odd = props(&[
            prop_unicode(PR_ATTACH_LONG_FILENAME, "a.txt"),
            vec![0xEE, 0x0E, 0x01, 0x30],
        ]);
        let data = attribute(LVL_ATTACHMENT, ATT_ATTACH_DATA, b"a");
        let stopped = [
            start(),
            data,
            attribute(LVL_ATTACHMENT, ATT_ATTACHMENT, &odd),
        ];
        let t = decode(&stream(&stopped)).unwrap();
        assert!(t.incomplete && t.attachments.len() == 1);
    }

    #[test]
    fn an_attached_message_with_a_text_of_its_own_is_not_just_its_files() {
        let holding = |inner: Vec<u8>| {
            let object = [&[0u8; 16][..], &inner].concat();
            decode(&stream(&[
                attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
                attribute(
                    LVL_ATTACHMENT,
                    ATT_ATTACHMENT,
                    &props(&[prop_binary(PT_OBJECT, PR_ATTACH_DATA, &object)]),
                ),
            ]))
            .unwrap()
        };
        assert!(!holding(one_file("a.txt", b"a")).incomplete);
        let text = stream(&[
            attribute(LVL_MESSAGE, ATT_BODY, b"See below\0"),
            attribute(
                LVL_MESSAGE,
                ATT_MAPI_PROPS,
                &props(&[
                    prop_binary(PT_STRING8, PR_SUBJECT, b"Re: 1/2 price\0"),
                    prop_binary(PT_STRING8, PR_SENDER_NAME, b"Ann\0"),
                    prop_binary(PT_STRING8, PR_SENDER_EMAIL, b"/O=PCG/CN=ANN\0"),
                    prop_binary(PT_STRING8, PR_SENT_REPRESENTING_EMAIL, b"ann@x.com\0"),
                ]),
            ),
            one_file("a.txt", b"a")[6..].to_vec(),
        ]);
        let t = holding(text);
        assert!(!t.incomplete, "nothing is missing");
        let names: Vec<_> = t
            .attachments
            .iter()
            .map(|a| a.filename.as_deref())
            .collect();
        assert_eq!(names, [Some("Re: 1-2 price.eml"), Some("a.txt")]);
        let eml = mail_parser::MessageParser::default()
            .parse(&t.attachments[0].data)
            .unwrap();
        assert_eq!(eml.subject(), Some("Re: 1/2 price"));
        let from = eml.from().and_then(|a| a.first()).unwrap();
        assert_eq!(
            (from.name(), from.address()),
            (Some("Ann"), Some("ann@x.com"))
        );
        assert!(eml.date().is_none(), "none is known");
        assert_eq!(eml.body_text(0).unwrap().trim(), "See below");
        assert_eq!(eml.attachments().count(), 1);
        // One inside another: the outer is a letter, the wrapper is kept.
        let note = stream(&[attribute(LVL_MESSAGE, ATT_BODY, b"Inner\0")]);
        let object = [&[0u8; 16][..], &note].concat();
        let t = holding(stream(&[
            attribute(LVL_MESSAGE, ATT_BODY, b"Outer\0"),
            attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
            attribute(
                LVL_ATTACHMENT,
                ATT_ATTACHMENT,
                &props(&[prop_binary(PT_OBJECT, PR_ATTACH_DATA, &object)]),
            ),
        ]));
        assert_eq!((t.attachments.len(), t.incomplete), (1, true));
        let rtf = props(&[prop_binary(PT_BINARY, PR_RTF_COMPRESSED, b"LZFu")]);
        assert!(holding(stream(&[attribute(LVL_MESSAGE, ATT_MAPI_PROPS, &rtf)])).incomplete);
    }

    /// Both once took minutes, holding the database all the while.
    #[test]
    fn a_wrapper_made_to_stall_is_read_at_once() {
        let started = std::time::Instant::now();
        let mut zeros = stream(&[]);
        zeros.resize(4 * 1024 * 1024, 0);
        zeros.push(1);
        assert!(decode(&zeros).unwrap().incomplete);
        let cids = "cid:".repeat(1024 * 1024);
        assert!(!crate::mail::parse::Pictures::of(Some(&cids)).show(None, Some("x")));
        assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
    }

    #[test]
    fn a_length_that_overruns_the_stream_does_not_panic() {
        let mut data = stream(&[]);
        data.push(LVL_ATTACHMENT);
        data.extend_from_slice(&(0x0006_0000u32 | u32::from(ATT_ATTACH_DATA)).to_le_bytes());
        data.extend_from_slice(&u32::MAX.to_le_bytes());
        data.extend_from_slice(b"short");
        assert!(decode(&data).unwrap().attachments.is_empty());
    }

    #[test]
    fn garbage_in_a_property_block_is_survived() {
        for seed in 0u8..=255 {
            let junk: Vec<u8> = (0..64u8)
                .map(|i| seed.wrapping_mul(31).wrapping_add(i.wrapping_mul(17)))
                .collect();
            let data = stream(&[
                attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14]),
                attribute(LVL_ATTACHMENT, ATT_ATTACHMENT, &junk),
                attribute(LVL_MESSAGE, ATT_MAPI_PROPS, &junk),
            ]);
            let _ = decode(&data);
        }
    }

    /// Manual check against real Outlook-written files:
    /// `SKIM_TNEF_SAMPLES=<dir> cargo test --lib -- --ignored real_tnef --nocapture`
    #[test]
    #[ignore = "needs SKIM_TNEF_SAMPLES pointing at a folder of winmail.dat files"]
    fn real_tnef_samples() {
        let Ok(dir) = std::env::var("SKIM_TNEF_SAMPLES") else {
            return;
        };
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("tnef" | "dat")))
            .collect();
        entries.sort();
        for path in entries {
            let data = std::fs::read(&path).unwrap();
            let name = path.file_name().unwrap().to_string_lossy();
            match decode(&data) {
                None => println!("{name}: NOT TNEF"),
                Some(t) => {
                    let files: Vec<String> = t
                        .attachments
                        .iter()
                        .map(|a| {
                            format!(
                                "{} ({} B{})",
                                a.filename.as_deref().unwrap_or("<no name>"),
                                a.data.len(),
                                a.mime_type
                                    .as_deref()
                                    .map(|m| format!(", {m}"))
                                    .unwrap_or_default()
                            )
                        })
                        .collect();
                    // Where a reference extraction exists, compare the bytes.
                    if let Ok(baselines) = std::env::var("SKIM_TNEF_BASELINES") {
                        for a in &t.attachments {
                            let Some(file) = &a.filename else { continue };
                            let reference =
                                std::path::Path::new(&baselines).join(format!("{file}.baseline"));
                            if let Ok(expected) = std::fs::read(&reference) {
                                // The reference keeps an OLE object's 16-byte id.
                                let same =
                                    expected == a.data || expected.get(16..) == Some(&a.data[..]);
                                println!(
                                    "  {file}: bytes {}",
                                    if same { "match" } else { "DIFFER" }
                                );
                                assert!(same, "{file} differs from the reference");
                            }
                        }
                    }
                    println!(
                        "{name}: incomplete={} rtf_only={} [{}] text={} html={}",
                        t.incomplete,
                        t.rtf_only,
                        files.join(" | "),
                        t.text.as_ref().map_or(0, |s| s.len()),
                        t.html.as_ref().map_or(0, |s| s.len())
                    );
                }
            }
        }
    }

    #[test]
    fn an_entry_with_neither_name_nor_content_is_not_listed() {
        let data = stream(&[attribute(LVL_ATTACHMENT, ATT_ATTACH_RENDDATA, &[0; 14])]);
        assert!(decode(&data).unwrap().attachments.is_empty());
    }
}

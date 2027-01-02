//! Outlook PST import.
//!
//! Fork addition. Reads an Outlook data file (`.pst`, both the Unicode format
//! of Outlook 2003+ and the older ANSI one) and writes its mail into a local
//! archive account through [`local_store::store_message`] — the same path POP3
//! uses, so everything downstream (reading pane, search, threading, AI) works
//! on imported mail unchanged.
//!
//! A PST does not hold RFC 822 messages; it holds MAPI property bags. Rather
//! than synthesize MIME only to parse it again, a message is converted straight
//! into the two structures the store wants ([`NewMessage`] + [`ParsedBody`]).
//! The original internet headers, when Outlook kept them, are still the best
//! source for threading ids and addresses, so they are parsed first and the
//! MAPI properties fill in what they lack.
//!
//! The file is opened read-only and never modified.
//!
//! Large files: a PST can run to tens of gigabytes. Messages are imported one
//! at a time, each recorded by its node id in `pst_imported` once it is safely
//! stored, so an import that is interrupted — cancelled, app closed, machine
//! asleep — continues from where it stopped instead of starting over.
//!
//! A message attached to a message becomes an `.eml` file on it.
//!
//! Not imported: calendar items, contacts, tasks and notes (Skim is a mail
//! client). Of a body that exists only as rich text, the words are.

use crate::db::models::{Address, NewMessage};
use crate::db::Db;
use crate::error::{Result, SkimError};
use crate::mail::parse::{self, ParsedAttachment, ParsedBody};
use crate::mail::{local_store, mail_files, pst_contacts, tnef};
use outlook_pst::ltp::prop_context::PropertyValue;
use outlook_pst::messaging::attachment::{
    AnsiAttachment, Attachment, AttachmentData, UnicodeAttachment,
};
use outlook_pst::messaging::folder::Folder;
use outlook_pst::messaging::message::{AnsiMessage, Message, UnicodeMessage};
use outlook_pst::messaging::store::{AnsiStore, Store, UnicodeStore};
use outlook_pst::ndb::node_id::NodeId;
use outlook_pst::{AnsiPstFile, UnicodePstFile};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Emitter};

// MAPI property ids used below.
const PR_SUBJECT: u16 = 0x0037;
const PR_CLIENT_SUBMIT_TIME: u16 = 0x0039;
const PR_SENT_REPRESENTING_NAME: u16 = 0x0042;
const PR_SENT_REPRESENTING_EMAIL: u16 = 0x0065;
const PR_TRANSPORT_HEADERS: u16 = 0x007D;
const PR_RECIPIENT_TYPE: u16 = 0x0C15;
const PR_SENDER_NAME: u16 = 0x0C1A;
const PR_SENDER_EMAIL: u16 = 0x0C1F;
const PR_MESSAGE_DELIVERY_TIME: u16 = 0x0E06;
const PR_MESSAGE_FLAGS: u16 = 0x0E07;
const PR_MESSAGE_SIZE: u16 = 0x0E08;
const PR_BODY: u16 = 0x1000;
const PR_HTML: u16 = 0x1013;
const PR_INTERNET_MESSAGE_ID: u16 = 0x1035;
const PR_INTERNET_REFERENCES: u16 = 0x1039;
const PR_IN_REPLY_TO_ID: u16 = 0x1042;
const PR_FLAG_STATUS: u16 = 0x1090;
const PR_DISPLAY_NAME: u16 = 0x3001;
const PR_EMAIL_ADDRESS: u16 = 0x3003;
const PR_CREATION_TIME: u16 = 0x3007;
const PR_CONTAINER_CLASS: u16 = 0x3613;
const PR_ATTACH_FILENAME: u16 = 0x3704;
const PR_ATTACH_LONG_FILENAME: u16 = 0x3707;
const PR_ATTACH_MIME_TAG: u16 = 0x370E;
const PR_ATTACH_CONTENT_ID: u16 = 0x3712;
const PR_SMTP_ADDRESS: u16 = 0x39FE;
const PR_RTF_COMPRESSED: u16 = 0x1009;
const PR_INTERNET_CPID: u16 = 0x3FDE;
const PR_MESSAGE_CODEPAGE: u16 = 0x3FFD;
const PR_SENDER_SMTP: u16 = 0x5D01;
const PR_SENT_REPRESENTING_SMTP: u16 = 0x5D02;

const MSGFLAG_READ: i32 = 0x1;
const FOLLOWUP_FLAGGED: i32 = 2;
const MAPI_TO: i32 = 1;
const MAPI_CC: i32 = 2;
const MAPI_BCC: i32 = 3;

/// Seconds between the FILETIME epoch (1601) and the Unix epoch (1970).
const FILETIME_UNIX_OFFSET: i64 = 11_644_473_600;

/// How often progress is reported, in messages.
const REPORT_EVERY: u64 = 25;
/// Consecutive write failures after which the import gives up.
const MAX_IO_FAILURES: u32 = 20;

fn pst_err(e: impl std::fmt::Display) -> SkimError {
    SkimError::other("pst", e.to_string())
}

/// A state of the import, as shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Running,
    Done,
    Cancelled,
    Error,
}

/// Running totals of one import.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub account_id: String,
    pub phase: Phase,
    /// Mail items the file holds in its mail folders.
    pub total: u64,
    /// Items dealt with so far: imported now, imported earlier, or skipped.
    pub done: u64,
    /// Messages written to the database by this run.
    pub imported: u64,
    /// Items that could not be read or stored, or came without an attachment
    /// that could not be read.
    pub failed: u64,
    /// Contacts added to or updated in the address book, from the file's
    /// contacts folders and distribution lists.
    pub contacts: u64,
    /// Set when `phase` is `Error`.
    pub message: Option<String>,
    /// Files and folders that were not read, or not to their end. How many
    /// messages were in them nobody can say.
    #[serde(default)]
    pub skipped: Vec<String>,
}

impl Progress {
    /// One that has nothing to show yet.
    fn begun(account_id: &str, phase: Phase) -> Self {
        Progress {
            account_id: account_id.to_string(),
            phase,
            total: 0,
            done: 0,
            imported: 0,
            failed: 0,
            contacts: 0,
            message: None,
            skipped: Vec::new(),
        }
    }
}

/// Write down what an import leaves behind: where it was, never what it said.
pub(crate) fn note(what: &str) {
    crate::append_log("skim-import.log", what);
}

// ---- reading the file ------------------------------------------------------

/// The two on-disk formats. The library's attachment API is typed by format,
/// so the store is kept in its concrete form rather than as `dyn Store`.
enum Source {
    Unicode(Rc<UnicodeStore>),
    Ansi(Rc<AnsiStore>),
}

impl Source {
    /// Open read-only. `open()` in the library also tries for write access;
    /// reading from a plain `File` cannot touch the user's archive.
    fn open(path: &Path) -> Result<Self> {
        let file = || std::fs::File::open(path).map_err(pst_err);
        if let Ok(pst) = UnicodePstFile::read_from(Box::new(file()?)) {
            return Ok(Source::Unicode(
                UnicodeStore::read(Rc::new(pst)).map_err(pst_err)?,
            ));
        }
        let pst = AnsiPstFile::read_from(Box::new(file()?)).map_err(|e| {
            SkimError::other("pst", format!("this is not an Outlook data file: {e}"))
        })?;
        Ok(Source::Ansi(
            AnsiStore::read(Rc::new(pst)).map_err(pst_err)?,
        ))
    }

    fn store(&self) -> &dyn Store {
        match self {
            Source::Unicode(s) => s.as_ref(),
            Source::Ansi(s) => s.as_ref(),
        }
    }

    /// The file's own identity: a GUID Outlook assigns when it creates the
    /// store. Lets a second import of the same file find its archive again.
    fn record_key(&self) -> Result<String> {
        let key = self.store().properties().record_key().map_err(pst_err)?;
        Ok(key
            .record_key()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    }

    fn folder(&self, node: NodeId) -> std::io::Result<Rc<dyn Folder>> {
        let entry_id = self.store().properties().make_entry_id(node)?;
        self.store().open_folder(&entry_id)
    }

    /// A message with all its properties and attachments.
    fn message(&self, node: NodeId) -> std::io::Result<Opened> {
        let entry_id = self.store().properties().make_entry_id(node)?;
        let mut left = ALLOWANCE;
        Ok(match self {
            Source::Unicode(store) => unicode_opened(
                UnicodeMessage::read(store.clone(), &entry_id, None)?,
                0,
                &mut left,
            ),
            Source::Ansi(store) => ansi_opened(
                AnsiMessage::read(store.clone(), &entry_id, None)?,
                0,
                &mut left,
            ),
        })
    }
}

/// A message as read from the file.
struct Opened {
    message: Rc<dyn Message>,
    /// Each with the message it is, when it is one.
    attachments: Vec<(Rc<dyn Attachment>, Option<Opened>)>,
    /// Attachments, here and in attached messages, that could not be read.
    /// The message still imports without them.
    lost: u64,
}

/// How far messages attached to attached messages are followed.
const MAX_ATTACHED_DEPTH: usize = 3;

/// What may still be read for one message of the file. Its tables can name the
/// same few blocks over and over, each time as another attachment.
struct Allowance {
    items: usize,
    bytes: usize,
}

const ALLOWANCE: Allowance = Allowance {
    items: 2_000,
    bytes: 512 * 1024 * 1024,
};

/// The two formats have a type each and nothing in common to read attachments
/// through, so the same function is written out for both.
macro_rules! opened {
    ($name:ident, $message:ty, $attachment:ty) => {
        fn $name(message: Rc<$message>, depth: usize, left: &mut Allowance) -> Opened {
            let mut attachments: Vec<(Rc<dyn Attachment>, Option<Opened>)> = Vec::new();
            let mut lost = 0;
            let mut seen = std::collections::HashSet::new();
            for row in message
                .attachment_table()
                .into_iter()
                .flat_map(|table| table.rows_matrix())
            {
                if left.items == 0 || left.bytes == 0 {
                    lost += 1;
                    break;
                }
                left.items -= 1;
                // The same attachment listed again is no other.
                if !seen.insert(u32::from(row.id())) {
                    continue;
                }
                let node = NodeId::from(u32::from(row.id()));
                let Ok(attachment) = <$attachment>::read(message.clone(), node, None) else {
                    lost += 1;
                    continue;
                };
                if let Some(AttachmentData::Binary(data)) = attachment.data() {
                    left.bytes = left.bytes.saturating_sub(data.buffer().len());
                }
                let letter = match attachment.data() {
                    Some(AttachmentData::Message(letter)) if depth < MAX_ATTACHED_DEPTH => {
                        // SAFETY: what is attached to a message of one format
                        // is read by the same format's reader, which makes it
                        // a `$message` and only hands it out as `dyn Message`
                        // (outlook-pst-fixed 1.2.0, `AttachmentInner::read`;
                        // the version is pinned). Its type is needed to read
                        // the files in it.
                        let letter: Rc<$message> = unsafe {
                            Rc::from_raw(Rc::into_raw(letter.clone()).cast::<$message>())
                        };
                        Some($name(letter, depth + 1, left))
                    }
                    Some(AttachmentData::Message(_)) => {
                        lost += 1;
                        None
                    }
                    Some(AttachmentData::Binary(_)) => None,
                    // A link to a file elsewhere, or an object of Office.
                    _ => {
                        lost += 1;
                        None
                    }
                };
                lost += letter.as_ref().map_or(0, |l| l.lost);
                attachments.push((attachment, letter));
            }
            Opened {
                message,
                attachments,
                lost,
            }
        }
    };
}
opened!(unicode_opened, UnicodeMessage, UnicodeAttachment);
opened!(ansi_opened, AnsiMessage, AnsiAttachment);

/// The folders of a file worth importing.
#[derive(Default)]
struct Folders {
    mail: Vec<PstFolder>,
    contacts: Vec<Rc<dyn Folder>>,
    /// Folders passed over because the app went down on them.
    lost: u64,
}

/// A mail folder found in the file.
struct PstFolder {
    /// Names from the top of the mailbox down to this folder.
    path: Vec<String>,
    folder: Rc<dyn Folder>,
}

/// The code pages an 8-bit text may be in, likeliest first.
type Pages = [u32; 2];

fn text_of(value: Option<&PropertyValue>, pages: Pages) -> Option<String> {
    let text = match value? {
        PropertyValue::String8(v) => tnef::decode_in_one_of(v.buffer(), &pages),
        PropertyValue::Unicode(v) => v.to_string(),
        _ => return None,
    };
    let text = text.trim_end_matches('\0').to_string();
    Some(text).filter(|t| !t.trim().is_empty())
}

fn int_of(value: Option<&PropertyValue>) -> Option<i32> {
    match value? {
        PropertyValue::Integer32(v) => Some(*v),
        PropertyValue::Integer16(v) => Some(i32::from(*v)),
        _ => None,
    }
}

/// FILETIME (100 ns ticks since 1601) to Unix seconds; `None` when unset.
fn unix_time(value: Option<&PropertyValue>) -> Option<i64> {
    match value? {
        PropertyValue::Time(ticks) if *ticks > 0 => {
            Some(ticks / 10_000_000 - FILETIME_UNIX_OFFSET).filter(|t| *t > 0)
        }
        _ => None,
    }
}

/// Is this a folder that holds mail? Calendar, contacts, tasks, journal and
/// notes folders say so in their container class; mail folders say `IPF.Note`
/// or nothing at all.
fn is_mail_folder(class: Option<&str>) -> bool {
    match class {
        None => true,
        Some(c) => {
            let c = c.to_ascii_lowercase();
            c.is_empty() || c == "ipf.note" || c.starts_with("ipf.note.")
        }
    }
}

/// Is this item mail? Notes, meeting requests, posts and delivery reports are;
/// contacts, appointments, tasks, sticky notes and journal entries are not.
fn is_mail_item(class: &str) -> bool {
    let c = class.to_ascii_lowercase();
    ["ipm.note", "ipm.schedule.", "ipm.post", "report."]
        .iter()
        .any(|p| c.starts_with(p))
        || c == "ipm"
}

/// Most folders a file may have. Real mailboxes hold hundreds; a file that
/// lists more is broken or built to make the walk run away.
const MAX_FOLDERS: usize = 20_000;

/// Walk the mailbox tree, collecting mail folders in display order and the
/// contacts folders. `None` when `cancel` was raised during the walk.
fn collect_folders(
    source: &Source,
    cancel: &AtomicBool,
    footing: &Footing<'_>,
) -> Result<Option<Folders>> {
    let root_id = source
        .store()
        .properties()
        .ipm_sub_tree_entry_id()
        .map_err(pst_err)?;
    let root = source.store().open_folder(&root_id).map_err(pst_err)?;
    let mut walk = Walk {
        source,
        cancel,
        footing,
        seen: HashSet::from([u32::from(root.properties().node_id())]),
        out: Folders::default(),
    };
    if !walk.descend(&root, &[], 0)? {
        return Ok(None);
    }
    Ok(Some(walk.out))
}

struct Walk<'a> {
    source: &'a Source,
    cancel: &'a AtomicBool,
    footing: &'a Footing<'a>,
    /// Every folder taken so far. A hierarchy table may name a folder that is
    /// already in the tree — its own parent, or itself — and each folder is
    /// visited once, so such a file cannot make the walk repeat or loop.
    seen: HashSet<u32>,
    out: Folders,
}

impl Walk<'_> {
    /// Collect the folders under `parent`. False when cancelled.
    fn descend(&mut self, parent: &Rc<dyn Folder>, path: &[String], depth: u8) -> Result<bool> {
        if self.cancel.load(Ordering::Relaxed) {
            return Ok(false);
        }
        // Deeper than any real mailbox; also keeps the recursion shallow.
        if depth > 32 {
            return Ok(true);
        }
        let node = u32::from(parent.properties().node_id());
        if !self.footing.step(&format!("folders in {node}"))? {
            self.out.lost += 1;
            return Ok(true);
        }
        let Some(table) = parent.hierarchy_table() else {
            // Every folder has one: what cannot be read is a damaged one.
            note(&format!(
                "the list of folders in \"{}\" could not be read",
                path.join("/")
            ));
            self.out.lost += 1;
            return Ok(true);
        };
        // Not `display_name()` below: it reads an old file's names as Latin-1,
        // and 收件匣 is then neither legible nor known as the inbox.
        let ansi = [tnef::system_code_page(); 2];
        let mut children: Vec<(String, Rc<dyn Folder>)> = Vec::new();
        for row in table.rows_matrix() {
            let id = u32::from(row.id());
            if self.seen.len() >= MAX_FOLDERS || !self.seen.insert(id) {
                continue;
            }
            if !self.footing.step(&format!("open folder {id}"))? {
                self.out.lost += 1;
                continue;
            }
            let Ok(folder) = self.source.folder(NodeId::from(id)) else {
                note(&format!(
                    "folder {id} in \"{}\" could not be read",
                    path.join("/")
                ));
                self.out.lost += 1;
                continue;
            };
            let name = text_of(folder.properties().get(PR_DISPLAY_NAME), ansi).unwrap_or_default();
            // "/" is the path separator in the sidebar.
            let name = name.trim().replace('/', "-");
            if !name.is_empty() {
                children.push((name, folder));
            }
        }
        children.sort_by_key(|(name, _)| name.to_lowercase());
        for (name, folder) in children {
            let class = text_of(folder.properties().get(PR_CONTAINER_CLASS), ansi);
            let mut child_path = path.to_vec();
            child_path.push(name);
            if is_mail_folder(class.as_deref()) {
                self.out.mail.push(PstFolder {
                    path: child_path.clone(),
                    folder: folder.clone(),
                });
            } else if pst_contacts::is_contacts_folder(class.as_deref()) {
                self.out.contacts.push(folder.clone());
            }
            // Mail folders can sit under a non-mail parent, so always descend.
            if !self.descend(&folder, &child_path, depth + 1)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The special-use role of a top-level folder, by the names Outlook gives it
/// in English, Chinese, Indonesian and Vietnamese.
pub(crate) fn role_for(path: &[String]) -> Option<&'static str> {
    let [name] = path else { return None };
    let role = match name.to_lowercase().as_str() {
        "inbox" | "收件匣" | "收件箱" | "kotak masuk" | "hộp thư đến" => "inbox",
        "sent items" | "sent" | "sent mail" | "寄件備份" | "已傳送的郵件" | "已发送邮件"
        | "item terkirim" | "mục đã gửi" | "thư đã gửi" => "sent",
        "deleted items" | "trash" | "刪除的郵件" | "已删除邮件" | "item terhapus"
        | "mục đã xóa" | "mục đã xoá" => "trash",
        "junk e-mail" | "junk email" | "junk" | "垃圾郵件" | "垃圾邮件" | "email sampah"
        | "thư rác" => "junk",
        "archive" | "archives" | "封存" | "存档" | "arsip" | "lưu trữ" => "archive",
        _ => return None,
    };
    Some(role)
}

// ---- converting one message -------------------------------------------------

fn addr_candidate<'a>(candidates: impl IntoIterator<Item = Option<&'a String>>) -> Option<String> {
    let all: Vec<&String> = candidates.into_iter().flatten().collect();
    // An SMTP address when there is one; an Exchange directory name
    // ("/O=ORG/CN=…") is better than nothing but not something to reply to.
    all.iter()
        .find(|a| a.contains('@'))
        .or(all.first())
        .map(|a| a.trim().to_string())
}

/// To, Cc and Bcc.
fn recipients(message: &dyn Message, pages: Pages) -> [Vec<Address>; 3] {
    let [mut to, mut cc, mut bcc] = [const { Vec::new() }; 3];
    let Some(table) = message.recipient_table() else {
        return [to, cc, bcc];
    };
    let context = table.context();
    for row in table.rows_matrix() {
        let Ok(columns) = row.columns(context) else {
            continue;
        };
        let mut props: HashMap<u16, PropertyValue> = HashMap::new();
        for (column, value) in context.columns().iter().zip(columns) {
            let wanted = matches!(
                column.prop_id(),
                PR_RECIPIENT_TYPE | PR_DISPLAY_NAME | PR_EMAIL_ADDRESS | PR_SMTP_ADDRESS
            );
            if let (true, Some(value)) = (wanted, value) {
                if let Ok(v) = table.read_column(&value, column.prop_type()) {
                    props.insert(column.prop_id(), v);
                }
            }
        }
        let name = text_of(props.get(&PR_DISPLAY_NAME), pages);
        let smtp = text_of(props.get(&PR_SMTP_ADDRESS), pages);
        let email = text_of(props.get(&PR_EMAIL_ADDRESS), pages);
        let Some(addr) = addr_candidate([smtp.as_ref(), email.as_ref(), name.as_ref()]) else {
            continue;
        };
        let address = Address {
            name: name.filter(|n| *n != addr),
            addr,
        };
        match int_of(props.get(&PR_RECIPIENT_TYPE)) {
            Some(MAPI_TO) => to.push(address),
            Some(MAPI_CC) => cc.push(address),
            Some(MAPI_BCC) => bcc.push(address),
            _ => {} // originator rows are not shown
        }
    }
    [to, cc, bcc]
}

fn bracketed(id: &str) -> String {
    let id = id.trim().trim_matches(['<', '>']);
    format!("<{id}>")
}

/// Outlook stores some subjects with a two-character prefix marker.
fn clean_subject(subject: String) -> String {
    let mut chars = subject.chars();
    if chars.next() == Some('\u{1}') {
        chars.next();
        chars.as_str().to_string()
    } else {
        subject
    }
}

fn html_body(value: Option<&PropertyValue>, pages: Pages) -> Option<String> {
    let html = match value? {
        PropertyValue::Binary(v) => {
            let bytes = v.buffer();
            match std::str::from_utf8(bytes) {
                Ok(s) => s.to_string(),
                Err(_) => tnef::decode_named_first(bytes, &pages),
            }
        }
        other => return text_of(Some(other), pages),
    };
    let html = html.trim_end_matches('\0').to_string();
    Some(html).filter(|h| !h.trim().is_empty())
}

/// How much the attached messages of one message may take as `.eml` files.
const MAX_LETTERS: usize = 256 * 1024 * 1024;

/// Turn a PST message into the header row and body the local store takes.
/// `room` is what is left of [`MAX_LETTERS`]; with none left, the attached
/// messages that did not fit are missing.
fn convert(
    opened: &Opened,
    account_id: &str,
    folder_id: i64,
    room: &mut usize,
) -> (NewMessage, ParsedBody) {
    let message = opened.message.as_ref();
    let props = message.properties();
    let page = |id: u16| int_of(props.get(id)).and_then(|cp| u32::try_from(cp).ok());
    let (own, internet) = (page(PR_MESSAGE_CODEPAGE), page(PR_INTERNET_CPID));
    // Outlook's own texts are in the code page of the computer; the HTML is
    // as it came, in the one the sender's program chose.
    let in_mapi = own.or(internet).unwrap_or_else(tnef::system_code_page);
    let on_the_net = internet.unwrap_or(in_mapi);
    let pages = [in_mapi, on_the_net];
    let text = |id: u16| text_of(props.get(id), pages);

    let flags = int_of(props.get(PR_MESSAGE_FLAGS)).unwrap_or(0);
    let is_read = flags & MSGFLAG_READ != 0;
    let is_starred = int_of(props.get(PR_FLAG_STATUS)) == Some(FOLLOWUP_FLAGGED);
    // When the mail arrived, like IMAP's INTERNALDATE; for sent mail, when it
    // was submitted.
    let date = unix_time(props.get(PR_MESSAGE_DELIVERY_TIME))
        .or_else(|| unix_time(props.get(PR_CLIENT_SUBMIT_TIME)))
        .or_else(|| unix_time(props.get(PR_CREATION_TIME)));
    let size = int_of(props.get(PR_MESSAGE_SIZE)).and_then(|s| u32::try_from(s).ok());

    // The original internet headers are the best source there is: real
    // addresses, threading ids, list and authentication headers.
    let mut msg = match text(PR_TRANSPORT_HEADERS) {
        Some(headers) => parse::parse_headers(
            account_id,
            folder_id,
            0,
            format!("{}\r\n\r\n", headers.trim_end()).as_bytes(),
            date,
            size,
            is_read,
            is_starred,
            false,
        ),
        None => NewMessage {
            account_id: account_id.to_string(),
            folder_id,
            size: size.map(i64::from),
            is_read,
            is_starred,
            date: date.unwrap_or(0),
            ..Default::default()
        },
    };

    if msg.subject.is_none() {
        msg.subject = text(PR_SUBJECT).map(clean_subject);
    }
    if msg.from_addr.is_none() {
        let name = text(PR_SENT_REPRESENTING_NAME).or_else(|| text(PR_SENDER_NAME));
        let smtp = [
            text(PR_SENT_REPRESENTING_SMTP),
            text(PR_SENDER_SMTP),
            text(PR_SENT_REPRESENTING_EMAIL),
            text(PR_SENDER_EMAIL),
        ];
        msg.from_addr = addr_candidate(smtp.iter().map(Option::as_ref));
        if msg.from_name.is_none() {
            msg.from_name = name.filter(|n| Some(n) != msg.from_addr.as_ref());
        }
    }
    let [to, cc, bcc] = recipients(message, pages);
    if msg.to_addrs.is_empty() && msg.cc_addrs.is_empty() {
        (msg.to_addrs, msg.cc_addrs) = (to, cc);
    }
    if msg.bcc_addrs.is_empty() {
        msg.bcc_addrs = bcc;
    }
    if msg.message_id.is_none() {
        msg.message_id = text(PR_INTERNET_MESSAGE_ID).map(|id| bracketed(&id));
    }
    if msg.in_reply_to.is_none() {
        msg.in_reply_to = text(PR_IN_REPLY_TO_ID).map(|id| bracketed(&id));
    }
    if msg.references.is_empty() {
        msg.references = text(PR_INTERNET_REFERENCES)
            .map(|refs| refs.split_whitespace().map(bracketed).collect())
            .unwrap_or_default();
    }

    let html = html_body(props.get(PR_HTML), [on_the_net, in_mapi]);
    let body_text = text(PR_BODY)
        .or_else(|| html.as_deref().map(parse::html_to_text))
        .or_else(|| match props.get(PR_RTF_COMPRESSED)? {
            PropertyValue::Binary(rtf) => {
                crate::mail::rtf::text_of_compressed(rtf.buffer()).map(|words| words.text)
            }
            _ => None,
        });
    let snippet = body_text
        .as_deref()
        .map(parse::make_snippet)
        .unwrap_or_default();

    let pictures = parse::Pictures::of(html.as_deref());
    let files = opened
        .attachments
        .iter()
        .filter_map(|(a, letter)| {
            let p = a.properties();
            if let Some(letter) = letter {
                if *room == 0 {
                    return None;
                }
                let file = attached_letter(letter, text_of(p.get(PR_DISPLAY_NAME), pages), room);
                *room = room.saturating_sub(file.data.len());
                return Some(file);
            }
            let Some(AttachmentData::Binary(data)) = a.data() else {
                return None;
            };
            let name = text_of(p.get(PR_ATTACH_LONG_FILENAME), pages)
                .or_else(|| text_of(p.get(PR_ATTACH_FILENAME), pages));
            let content_id = text_of(p.get(PR_ATTACH_CONTENT_ID), pages)
                .map(|c| c.trim_matches(['<', '>', ' ']).to_string())
                .filter(|c| !c.is_empty());
            let mime_type = text_of(p.get(PR_ATTACH_MIME_TAG), pages);
            Some(ParsedAttachment {
                filename: name,
                size: data.buffer().len() as i64,
                is_inline: pictures.show(mime_type.as_deref(), content_id.as_deref()),
                mime_type,
                content_id,
                data: data.buffer().to_vec(),
            })
        })
        .collect();

    (
        msg,
        ParsedBody {
            text: body_text,
            html,
            snippet,
            attachments: files,
        },
    )
}

/// A message that was attached to another, as the `.eml` file it would have
/// been in any other mail program.
fn attached_letter(letter: &Opened, title: Option<String>, room: &mut usize) -> ParsedAttachment {
    use crate::mail::export::{to_rfc822, ExportAttachment, ExportMessage};
    let (msg, body) = convert(letter, "", 0, room);
    let title = title
        .or_else(|| msg.subject.clone())
        .unwrap_or_else(|| "message".into());
    let data = to_rfc822(&ExportMessage {
        id: 0,
        date: msg.date,
        message_id: msg.message_id,
        in_reply_to: msg.in_reply_to,
        references: msg.references,
        reply_to: msg.reply_to_addr,
        subject: msg.subject,
        from: Address {
            name: msg.from_name,
            addr: msg.from_addr.unwrap_or_default(),
        },
        to: msg.to_addrs,
        cc: msg.cc_addrs,
        // Forwarded, the file goes along as it is: whom the letter went to
        // unseen stays out of it.
        bcc: Vec::new(),
        is_read: true,
        is_starred: false,
        html: body.html,
        text: body.text,
        attachments: body
            .attachments
            .into_iter()
            .map(|a| ExportAttachment {
                filename: a.filename,
                mime_type: a.mime_type,
                content_id: a.content_id,
                inline: a.is_inline,
                path: None,
                data: Some(a.data),
            })
            .collect(),
    });
    ParsedAttachment {
        filename: Some(format!("{}.eml", title.trim_end_matches(".eml"))),
        size: data.len() as i64,
        mime_type: Some("message/rfc822".into()),
        content_id: None,
        is_inline: false,
        data,
    }
}

// ---- the import --------------------------------------------------------------

/// Create the tables an import needs. Outside the numbered migrations on
/// purpose, like `pop3_seen`: those numbers belong to upstream.
pub fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    local_store::ensure_schema(conn)?;
    crate::contacts::ensure_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS pst_imported (
           account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
           node_id    INTEGER NOT NULL,
           PRIMARY KEY (account_id, node_id)
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS pst_known (
           account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
           node_id    INTEGER NOT NULL,
           mark       TEXT NOT NULL,
           PRIMARY KEY (account_id, node_id, mark)
         ) WITHOUT ROWID;",
    )
}

/// Find or create the sidebar folder for a PST folder path.
pub(crate) fn ensure_folder(
    conn: &rusqlite::Connection,
    account_id: &str,
    path: &[String],
) -> rusqlite::Result<i64> {
    let name = path.join("/");
    // A role is given to the first folder that claims it, and kept.
    let role = role_for(path).filter(|role| {
        local_store::folder_by_role(conn, account_id, role)
            .map(|existing| existing.is_none())
            .unwrap_or(false)
    });
    conn.execute(
        "INSERT OR IGNORE INTO folders (account_id, imap_name, role, display_name, sort_order)
         VALUES (?1, ?2, ?3, ?2, ?4)",
        rusqlite::params![account_id, name, role, local_store::role_sort_order(role)],
    )?;
    conn.query_row(
        "SELECT id FROM folders WHERE account_id = ?1 AND imap_name = ?2",
        rusqlite::params![account_id, name],
        |r| r.get(0),
    )
}

/// Import a PST file into an archive account. Synchronous and long-running:
/// call it from its own thread. `report` is called with running totals;
/// setting `cancel` stops the import after the message in hand.
pub fn run(
    db: &Db,
    data_dir: &Path,
    account_id: &str,
    path: &Path,
    cancel: &AtomicBool,
    report: impl FnMut(&Progress),
) -> Result<Progress> {
    // EML and MBOX sources share the running, progress and resuming here.
    if !mail_files::is_pst(path) {
        return mail_files::run_with(db, data_dir, account_id, path, cancel, REPORT_EVERY, report);
    }
    run_with(db, data_dir, account_id, path, cancel, REPORT_EVERY, report)
}

/// Where an import was when the app went down, so that a damaged item cannot
/// stop everything behind it for ever. The release build aborts on a panic, and
/// the PST library panics (or runs out of memory) on some damaged files: what
/// is about to be read is written down first, and an item the app went down on
/// twice is passed over. Once proves nothing — it may have been a power cut.
struct Footing<'a> {
    db: &'a Db,
    key: String,
    /// The item the app went down on, and how often in a row.
    fell_on: (String, u32),
    /// Items passed over, now or in an earlier import of the same file.
    passed: std::cell::RefCell<HashSet<String>>,
    passed_key: String,
}

impl<'a> Footing<'a> {
    fn new(db: &'a Db, account_id: &str) -> Self {
        let key = at_key(account_id);
        let passed_key = format!("pst_import_passed:{account_id}");
        let saved = |key: &str| {
            db.with(|conn| crate::db::queries::get_setting(conn, key))
                .ok()
                .flatten()
                .unwrap_or_default()
        };
        let fell_on = saved(&key)
            .split_once('|')
            .and_then(|(n, item)| Some((item.to_string(), n.parse().ok()?)))
            .unwrap_or_default();
        let passed = saved(&passed_key).lines().map(str::to_string).collect();
        Footing {
            db,
            key,
            fell_on,
            passed: std::cell::RefCell::new(passed),
            passed_key,
        }
    }

    /// About to read `item`. False when it is to be passed over.
    fn step(&self, item: &str) -> Result<bool> {
        let mut passed = self.passed.borrow_mut();
        if passed.contains(item) {
            return Ok(false);
        }
        let falls = match &self.fell_on {
            (on, n) if on == item => *n,
            _ => 0,
        };
        if falls >= 2 {
            note(&format!("passed over, the app closed on it twice: {item}"));
            passed.insert(item.to_string());
            let list = passed.iter().cloned().collect::<Vec<_>>().join("\n");
            self.db
                .with(|conn| crate::db::queries::set_setting(conn, &self.passed_key, &list))?;
            return Ok(false);
        }
        let mark = format!("{}|{item}", falls + 1);
        self.db
            .with(|conn| crate::db::queries::set_setting(conn, &self.key, &mark))?;
        Ok(true)
    }
}

/// What an earlier import passed over is read again once the file is another:
/// Outlook's repair tool writes a new one in its place.
///
/// Says whether it is: two copies of one file share its identity, and go on
/// giving the same numbers to other letters.
fn another_file(db: &Db, account_id: &str, path: &Path) -> Result<bool> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(true);
    };
    let changed = meta
        .modified()
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_secs());
    let now = format!("{}|{changed}", meta.len());
    let key = format!("pst_import_file:{account_id}");
    db.with(|conn| {
        let before = crate::db::queries::get_setting(conn, &key)?;
        let another = before.as_ref() != Some(&now);
        if before.is_some() && another {
            delete_setting(conn, &format!("pst_import_passed:{account_id}"))?;
            delete_setting(conn, &at_key(account_id))?;
        }
        crate::db::queries::set_setting(conn, &key, &now)?;
        Ok(another)
    })
}

/// What a letter is known by, next to its number in the file.
fn mark_of(msg: &NewMessage) -> String {
    let subject = msg.subject.as_deref().unwrap_or_default();
    match &msg.message_id {
        Some(id) => format!("{id}|{subject}"),
        None => format!("{}|{subject}", msg.date),
    }
}

fn run_with(
    db: &Db,
    data_dir: &Path,
    account_id: &str,
    path: &Path,
    cancel: &AtomicBool,
    report_every: u64,
    mut report: impl FnMut(&Progress),
) -> Result<Progress> {
    let another = another_file(db, account_id, path)?;
    let footing = Footing::new(db, account_id);
    if !footing.step("the file itself")? {
        return Err(SkimError::other(
            "pst",
            "this file is too damaged to be read",
        ));
    }
    let source = Source::open(path)?;
    let mut progress = Progress {
        account_id: account_id.to_string(),
        phase: Phase::Running,
        total: 0,
        done: 0,
        imported: 0,
        failed: 0,
        contacts: 0,
        message: None,
        skipped: Vec::new(),
    };
    let Some(Folders {
        mail: folders,
        contacts: contact_folders,
        lost,
    }) = collect_folders(&source, cancel, &footing)?
    else {
        progress.phase = Phase::Cancelled;
        report(&progress);
        return Ok(progress);
    };
    progress.failed = lost;
    progress.total = folders
        .iter()
        .map(|f| u64::try_from(f.folder.properties().content_count().unwrap_or(0)).unwrap_or(0))
        .sum();

    // The special folders first, so the sidebar is complete from the start —
    // then the standard ones for any role the file did not bring.
    let already: HashMap<u32, HashSet<String>> = db.with(|conn| {
        ensure_schema(conn)?;
        conn.execute(
            "UPDATE accounts SET folder_delimiter = '/' WHERE id = ?1",
            rusqlite::params![account_id],
        )?;
        for f in folders.iter().filter(|f| role_for(&f.path).is_some()) {
            ensure_folder(conn, account_id, &f.path)?;
        }
        local_store::ensure_folders(conn, account_id)?;
        // Up to 1.0.77 only the number was written down.
        let mut stmt = conn.prepare(
            "SELECT node_id, '' FROM pst_imported WHERE account_id = ?1
             UNION ALL SELECT node_id, mark FROM pst_known WHERE account_id = ?1",
        )?;
        let mut seen: HashMap<u32, HashSet<String>> = HashMap::new();
        let mut rows = stmt.query(rusqlite::params![account_id])?;
        while let Some(row) = rows.next()? {
            seen.entry(row.get(0)?).or_default().insert(row.get(1)?);
        }
        Ok(seen)
    })?;

    // The address book first: it is quick, and merging by address makes it
    // safe to repeat when an interrupted import resumes.
    if !contact_folders.is_empty() && footing.step("contacts")? {
        // Cancelled while reading: nothing is imported, and the mail loop
        // below sees the same flag and stops at once.
        let found =
            pst_contacts::read(source.store(), &contact_folders, cancel).unwrap_or_default();
        // People, not entries: someone who is a contact and also on a list
        // arrives twice and is one contact in the book.
        let people: HashSet<String> = found
            .entries
            .iter()
            .map(|e| e.contact.email.to_lowercase())
            .collect();
        match db.with(|conn| crate::contacts::import(conn, &found.entries, found.skipped)) {
            Ok(_) => progress.contacts = people.len() as u64,
            // Contacts are a side dish; the mail still imports.
            Err(e) => tracing::warn!(error = %e, "cannot import PST contacts"),
        }
    }
    report(&progress);

    let mut io_failures = 0u32;
    let mut met = HashSet::new();
    'folders: for pst_folder in &folders {
        let properties = pst_folder.folder.properties();
        if !footing.step(&format!("folder {}", u32::from(properties.node_id())))? {
            let lost = properties.content_count().unwrap_or(0);
            progress.failed += u64::try_from(lost).unwrap_or(0).max(1);
            continue;
        }
        let Some(table) = pst_folder.folder.contents_table() else {
            note(&format!(
                "the list of messages in {} could not be read",
                pst_folder.path.join("/")
            ));
            let lost = properties.content_count().unwrap_or(0);
            progress.failed += u64::try_from(lost).unwrap_or(0).max(1);
            continue;
        };
        // Created on the first message that lands in it, so empty folders
        // (Outbox, RSS Feeds, …) don't clutter the sidebar.
        let mut folder_id: Option<i64> = None;
        for row in table.rows_matrix() {
            if cancel.load(Ordering::Relaxed) {
                progress.phase = Phase::Cancelled;
                break 'folders;
            }
            let node = u32::from(row.id());
            if progress.done > 0 && progress.done.is_multiple_of(report_every) {
                report(&progress);
            }
            progress.done += 1;
            // `insert` doubles as the check: a damaged file can list one
            // message in several tables (or twice in one), and it is stored
            // once.
            if !met.insert(node) {
                continue;
            }
            let known = already.get(&node);
            if known.is_some_and(|marks| !another || marks.contains("")) {
                continue;
            }
            if !footing.step(&format!("message {node}"))? {
                progress.failed += 1;
                continue;
            }
            let opened = match source.message(NodeId::from(node)) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(node, error = %e, "cannot read PST message");
                    let folder = pst_folder.path.join("/");
                    note(&format!("{folder} message {node} could not be read: {e}"));
                    progress.failed += 1;
                    continue;
                }
            };
            // One whose kind cannot be read is taken for mail: better an odd
            // letter than one that is missing.
            if let Ok(class) = opened.message.properties().message_class() {
                if !is_mail_item(&class) {
                    note(&format!(
                        "{} item {node} is no mail: {class}",
                        pst_folder.path.join("/")
                    ));
                    continue;
                }
            }
            let mut incomplete = false;
            let stored = db.with(|conn| {
                let folder = match folder_id {
                    Some(id) => id,
                    None => ensure_folder(conn, account_id, &pst_folder.path)?,
                };
                folder_id = Some(folder);
                let mut room = MAX_LETTERS;
                let (msg, body) = convert(&opened, account_id, folder, &mut room);
                let mark = mark_of(&msg);
                if known.is_some_and(|marks| marks.contains(&mark)) {
                    return Ok(Ok(false));
                }
                incomplete = opened.lost > 0 || room == 0;
                if let Err(e) = local_store::store_message(conn, data_dir, msg, body) {
                    return Ok(Err(e));
                }
                // Only once the message is safely in: an interruption costs
                // one duplicate at worst, never a lost message.
                conn.execute(
                    "INSERT OR IGNORE INTO pst_known (account_id, node_id, mark)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![account_id, node, mark],
                )?;
                Ok(Ok(true))
            })?;
            match stored {
                Ok(false) => {}
                Ok(true) => {
                    progress.imported += 1;
                    progress.failed += u64::from(incomplete);
                    if incomplete {
                        note(&format!(
                            "{} message {node}: {} attachments could not be read",
                            pst_folder.path.join("/"),
                            opened.lost.max(1)
                        ));
                    }
                    io_failures = 0;
                }
                Err(e) => {
                    note(&format!("message {node} could not be stored: {e}"));
                    progress.failed += 1;
                    // One message that won't store is that message's problem.
                    // A run of write failures is the disk — full or gone — and
                    // nothing after it would fare better.
                    if matches!(e, SkimError::Io(_)) {
                        io_failures += 1;
                        if io_failures >= MAX_IO_FAILURES {
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    if progress.phase == Phase::Running {
        progress.phase = Phase::Done;
        progress.done = progress.total.max(progress.done);
    }
    report(&progress);
    Ok(progress)
}

/// What a PST file is, read before an account is created for it.
#[derive(Debug)]
pub struct Identity {
    /// Hex of the store's record key.
    pub key: String,
}

/// Check that `path` is a readable PST and return its identity.
pub fn identify(path: &Path) -> Result<Identity> {
    if !mail_files::is_pst(path) {
        return Ok(Identity {
            key: mail_files::identify(path)?,
        });
    }
    let source = Source::open(path)?;
    Ok(Identity {
        key: source.record_key()?,
    })
}

// ---- running imports --------------------------------------------------------

struct Running {
    cancel: Arc<AtomicBool>,
    /// Stopped by the app rather than the user: the next start goes on.
    paused: bool,
    last: Option<Progress>,
}

fn registry() -> &'static Mutex<HashMap<String, Running>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Running>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}

fn setting_key(account_id: &str) -> String {
    format!("pst_import:{account_id}")
}

/// Starts since the import last got anywhere, counted by [`resume`].
fn tries_key(account_id: &str) -> String {
    format!("pst_import_tries:{account_id}")
}

/// What the import is reading, for [`Footing`].
fn at_key(account_id: &str) -> String {
    format!("pst_import_at:{account_id}")
}

/// Automatic restarts allowed without progress. The release build aborts on
/// a panic, and a malformed file can make the PST library panic (or run out
/// of memory): without a limit, such a file would take the app down a few
/// seconds after every start, for good.
const MAX_RESUMES_WITHOUT_PROGRESS: u32 = 2;

/// Latest progress of every import that is running.
pub fn status() -> Vec<Progress> {
    registry()
        .lock()
        .map(|r| r.values().filter_map(|run| run.last.clone()).collect())
        .unwrap_or_default()
}

/// How an account's last import ended. Few people sit in front of Settings
/// until a large one is done.
fn result_key(account_id: &str) -> String {
    format!("import_result:{account_id}")
}

/// The last import of every account that has had one.
pub fn results(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<Progress>> {
    let all: Vec<String> = conn
        .prepare(
            "SELECT s.value FROM accounts a JOIN settings s ON s.key = 'import_result:' || a.id",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(all
        .iter()
        .filter_map(|result| serde_json::from_str(result).ok())
        .collect())
}

/// Ask a running import to stop. It will not resume by itself afterwards;
/// importing the same file again continues it.
pub fn cancel(account_id: &str) {
    if let Ok(registry) = registry().lock() {
        if let Some(run) = registry.get(account_id) {
            run.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Whether any import is running.
pub fn is_running() -> bool {
    registry().lock().is_ok_and(|r| !r.is_empty())
}

/// Stop every running import because the app is about to be restarted; each
/// goes on by itself at the next start. One the user stopped stays stopped.
/// Waits a moment for the messages in hand to be written down.
pub async fn pause_all() {
    if let Ok(mut registry) = registry().lock() {
        for run in registry.values_mut() {
            run.paused = !run.cancel.swap(true, Ordering::Relaxed);
        }
    }
    for _ in 0..50 {
        if !is_running() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Take an import that ended off the list, and forget its file unless it is
/// to go on at the next start: after a pause, or after an error (the file was
/// on a drive that went away).
fn ended(db: &Db, account_id: &str, phase: Phase) {
    let paused = registry()
        .lock()
        .is_ok_and(|r| r.get(account_id).is_some_and(|run| run.paused));
    let go_on = phase == Phase::Error || (paused && phase == Phase::Cancelled);
    let _ = db.with(|conn| {
        if !go_on {
            delete_setting(conn, &setting_key(account_id))?;
        }
        // It ended without bringing the app down.
        delete_setting(conn, &at_key(account_id))?;
        delete_setting(conn, &tries_key(account_id))
    });
    if let Ok(mut registry) = registry().lock() {
        registry.remove(account_id);
    }
}

/// Start importing `path` into `account_id` on a background thread. A second
/// call for an account that is already importing does nothing.
pub fn launch(app: &AppHandle, db: &Db, data_dir: &Path, account_id: &str, path: PathBuf) {
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let Ok(mut registry) = registry().lock() else {
            return;
        };
        if registry.contains_key(account_id) {
            return;
        }
        // Large files take a while to say anything: it is running all the same.
        registry.insert(
            account_id.to_string(),
            Running {
                cancel: cancel.clone(),
                paused: false,
                last: Some(Progress::begun(account_id, Phase::Running)),
            },
        );
    }
    let (app, db, data_dir, account_id) = (
        app.clone(),
        db.clone(),
        data_dir.to_path_buf(),
        account_id.to_string(),
    );
    std::thread::spawn(move || {
        // Remembered until the import finishes, so a restart can resume it.
        let key = setting_key(&account_id);
        let source = path.to_string_lossy().into_owned();
        let result = result_key(&account_id);
        let before = db
            .with(|conn| {
                let before = crate::db::queries::get_setting(conn, &result)?;
                delete_setting(conn, &result)?;
                crate::db::queries::set_setting(conn, &key, &source)?;
                Ok(before)
            })
            .ok()
            .flatten()
            .and_then(|before| serde_json::from_str::<Progress>(&before).ok())
            // One that was finished is counted for itself.
            .filter(|before| before.phase != Phase::Done)
            .map_or(0, |before| before.imported);

        let mut folders_seen = 0u64;
        let tries = tries_key(&account_id);
        let mut tries_cleared = false;
        let outcome = run(&db, &data_dir, &account_id, &path, &cancel, |progress| {
            // The file reads: count the next start as a fresh one.
            if !tries_cleared && progress.imported > 0 {
                tries_cleared = true;
                let _ = db.with(|conn| delete_setting(conn, &tries));
            }
            if let Ok(mut registry) = registry().lock() {
                if let Some(run) = registry.get_mut(&progress.account_id) {
                    run.last = Some(progress.clone());
                }
            }
            let _ = app.emit("import:progress", progress);
            // The list fills in as the import goes; the sidebar gains folders.
            if progress.imported > folders_seen {
                folders_seen = progress.imported;
                let _ = app.emit("folders:updated", serde_json::json!({}));
                let _ = app.emit("mail:updated", serde_json::json!({}));
            }
        });
        let mut last = match outcome {
            Ok(progress) => progress,
            Err(e) => {
                tracing::warn!(error = %e, "PST import failed");
                let reached = registry()
                    .lock()
                    .ok()
                    .and_then(|r| r.get(&account_id)?.last.clone());
                Progress {
                    message: Some(e.to_string()),
                    imported: reached.map_or(0, |p| p.imported),
                    ..Progress::begun(&account_id, Phase::Error)
                }
            }
        };
        // What earlier runs of the same import brought in counts as well.
        last.imported += before;
        if let Some(message) = &last.message {
            note(&format!("import ended: {message}"));
        }
        if let Ok(ended) = serde_json::to_string(&last) {
            let _ = db.with(|conn| crate::db::queries::set_setting(conn, &result, &ended));
        }
        ended(&db, &account_id, last.phase);
        let _ = app.emit("import:progress", &last);
        let _ = app.emit("folders:updated", serde_json::json!({}));
        let _ = app.emit("mail:updated", serde_json::json!({}));
        tauri::async_runtime::spawn(async move { crate::badge::refresh(&app).await });
    });
}

fn delete_setting(conn: &rusqlite::Connection, key: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM settings WHERE key = ?1",
        rusqlite::params![key],
    )
}

/// Continue an import that did not finish, if this account has one — unless
/// the last starts all ended with the app going down before any progress.
/// Importing the file again by hand still works, and resets the count.
pub fn resume(app: &AppHandle, db: &Db, data_dir: &Path, account_id: &str) {
    let key = setting_key(account_id);
    let path = db
        .with(|conn| crate::db::queries::get_setting(conn, &key))
        .ok()
        .flatten();
    let Some(path) = path.filter(|p| Path::new(p).exists()) else {
        return;
    };
    if !may_resume(db, account_id) {
        tracing::warn!(
            account_id,
            "PST import keeps stopping the app; not resuming it automatically"
        );
        return;
    }
    launch(app, db, data_dir, account_id, PathBuf::from(path));
}

/// Count this automatic start, and say whether it may go ahead.
fn may_resume(db: &Db, account_id: &str) -> bool {
    let key = tries_key(account_id);
    db.with(|conn| {
        let tries: u32 = crate::db::queries::get_setting(conn, &key)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if tries >= MAX_RESUMES_WITHOUT_PROGRESS {
            return Ok(false);
        }
        crate::db::queries::set_setting(conn, &key, &(tries + 1).to_string())?;
        Ok(true)
    })
    .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_converts_to_unix_seconds() {
        // 2026-03-03T02:00:00Z
        let ticks = PropertyValue::Time(134_169_768_000_000_000);
        assert_eq!(unix_time(Some(&ticks)), Some(1_772_503_200));
        assert_eq!(unix_time(Some(&PropertyValue::Time(0))), None);
        assert_eq!(unix_time(None), None);
    }

    #[test]
    fn mail_folders_are_told_from_the_rest() {
        assert!(is_mail_folder(None));
        assert!(is_mail_folder(Some("IPF.Note")));
        assert!(is_mail_folder(Some("IPF.Note.OutlookHomepage")));
        assert!(!is_mail_folder(Some("IPF.Appointment")));
        assert!(!is_mail_folder(Some("IPF.Contact")));
        assert!(!is_mail_folder(Some("IPF.Task")));
    }

    #[test]
    fn mail_items_are_told_from_the_rest() {
        assert!(is_mail_item("IPM.Note"));
        assert!(is_mail_item("IPM.Note.SMIME.MultipartSigned"));
        assert!(is_mail_item("IPM.Schedule.Meeting.Request"));
        assert!(is_mail_item("REPORT.IPM.Note.NDR"));
        assert!(!is_mail_item("IPM.Contact"));
        assert!(!is_mail_item("IPM.Appointment"));
        assert!(!is_mail_item("IPM.Task"));
        assert!(!is_mail_item("IPM.StickyNote"));
    }

    #[test]
    fn roles_come_from_top_level_names_in_three_languages() {
        let path = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(role_for(&path(&["Inbox"])), Some("inbox"));
        assert_eq!(role_for(&path(&["收件匣"])), Some("inbox"));
        assert_eq!(role_for(&path(&["Kotak Masuk"])), Some("inbox"));
        assert_eq!(role_for(&path(&["Sent Items"])), Some("sent"));
        assert_eq!(role_for(&path(&["寄件備份"])), Some("sent"));
        assert_eq!(role_for(&path(&["Deleted Items"])), Some("trash"));
        assert_eq!(role_for(&path(&["Projects"])), None);
        assert_eq!(
            role_for(&path(&["Projects", "Inbox"])),
            None,
            "only at the top"
        );
    }

    #[test]
    fn an_smtp_address_is_preferred_over_a_directory_name() {
        let dn = "/O=ORG/OU=SITE/CN=RECIPIENTS/CN=ANN".to_string();
        let smtp = "ann@example.com".to_string();
        assert_eq!(
            addr_candidate([Some(&dn), Some(&smtp)]).as_deref(),
            Some("ann@example.com")
        );
        assert_eq!(
            addr_candidate([Some(&dn), None]).as_deref(),
            Some(dn.as_str())
        );
        assert_eq!(addr_candidate([None, None]), None);
    }

    #[test]
    fn subject_prefix_markers_are_removed() {
        assert_eq!(clean_subject("\u{1}\u{5}RE: Plan".into()), "RE: Plan");
        assert_eq!(clean_subject("Plan".into()), "Plan");
    }

    #[test]
    fn message_ids_are_bracketed_once() {
        assert_eq!(bracketed("a@b"), "<a@b>");
        assert_eq!(bracketed(" <a@b> "), "<a@b>");
    }

    /// A small Unicode PST built from four `.eml` files: two in Inbox (a mail
    /// with a Chinese subject, HTML and two attachments, and a reply to it),
    /// two in Projects (plain text; HTML with an inline image).
    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.pst")
    }

    #[test]
    fn a_cancel_during_the_folder_walk_stops_before_anything_is_stored() {
        let db = archive_db();
        let dir = temp_dir("cancel-walk");
        let cancel = AtomicBool::new(true);
        let p = run(&db, &dir, "arc", &fixture(), &cancel, |_| {}).unwrap();
        assert_eq!(p.phase, Phase::Cancelled);
        assert_eq!(p.imported, 0);
    }

    #[test]
    fn automatic_restarts_stop_when_they_get_nowhere() {
        let db = archive_db();
        for _ in 0..MAX_RESUMES_WITHOUT_PROGRESS {
            assert!(may_resume(&db, "arc"));
        }
        // Every one of those starts took the app down before any progress.
        assert!(!may_resume(&db, "arc"));
        // Progress (or a clean end) clears the count.
        db.with(|conn| delete_setting(conn, &tries_key("arc")))
            .unwrap();
        assert!(may_resume(&db, "arc"));
    }

    fn archive_db() -> Db {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('arc', 'sample.pst', 'local', 'sample.pst', '', 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        db
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skim-pst-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn import(db: &Db, dir: &Path) -> Progress {
        run(db, dir, "arc", &fixture(), &AtomicBool::new(false), |_| {}).unwrap()
    }

    fn run_reporting_every(
        db: &Db,
        dir: &Path,
        cancel: &AtomicBool,
        every: u64,
        report: impl FnMut(&Progress),
    ) -> Progress {
        run_with(db, dir, "arc", &fixture(), cancel, every, report).unwrap()
    }

    fn count(db: &Db, sql: &str) -> i64 {
        let sql = sql.to_string();
        db.with(move |conn| conn.query_row(&sql, [], |r| r.get(0)))
            .unwrap()
    }

    /// A PST written by Outlook (see tests/fixtures/README.md): one contact
    /// and a distribution list of three in its Contacts folder, no mail.
    fn outlook_fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/outlook-dist-list.pst")
    }

    fn book(db: &Db) -> (Vec<crate::contacts::Contact>, Vec<crate::contacts::Group>) {
        db.with(|conn| {
            Ok((
                crate::contacts::list(conn)?,
                crate::contacts::list_groups(conn)?,
            ))
        })
        .unwrap()
    }

    #[test]
    fn contacts_and_a_distribution_list_written_by_outlook_are_imported() {
        let db = archive_db();
        let dir = temp_dir("outlook-contacts");
        let p = run(
            &db,
            &dir,
            "arc",
            &outlook_fixture(),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(p.phase, Phase::Done);
        assert_eq!(p.contacts, 3);
        assert_eq!(
            (p.total, p.imported),
            (0, 0),
            "no mail, and the appointment is not mail"
        );

        let (contacts, groups) = book(&db);
        let mut people: Vec<(&str, &str)> = contacts
            .iter()
            .map(|c| (c.email.as_str(), c.name.as_str()))
            .collect();
        people.sort();
        assert_eq!(
            people,
            [
                ("contact1@rjohnson.id.au", "contact name 1"),
                ("dist1@rjohnson.id.au", "dist name 1"),
                ("dist2@rjohnson.id.au", "dist name 2"),
            ]
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "test dist list");
        assert_eq!(
            groups[0].member_ids.len(),
            3,
            "the contact and both one-off members"
        );
    }

    #[test]
    fn importing_the_contacts_again_adds_no_one() {
        let db = archive_db();
        let dir = temp_dir("outlook-contacts-again");
        run(
            &db,
            &dir,
            "arc",
            &outlook_fixture(),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        let again = run(
            &db,
            &dir,
            "arc",
            &outlook_fixture(),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(again.contacts, 3, "merged into the same three");
        let (contacts, groups) = book(&db);
        assert_eq!(contacts.len(), 3);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].member_ids.len(), 3);
    }

    #[test]
    fn a_file_without_contacts_leaves_the_book_alone() {
        let db = archive_db();
        let p = import(&db, &temp_dir("no-contacts"));
        assert_eq!(p.contacts, 0);
        assert!(book(&db).0.is_empty());
    }

    #[test]
    fn the_fixture_has_a_stable_identity() {
        let a = identify(&fixture()).unwrap();
        let b = identify(&fixture()).unwrap();
        assert_eq!(a.key.len(), 32);
        assert_eq!(a.key, b.key);
    }

    #[test]
    fn imports_every_message_into_its_folder() {
        let db = archive_db();
        let dir = temp_dir("all");
        let p = import(&db, &dir);
        assert_eq!(p.phase, Phase::Done);
        assert_eq!((p.total, p.done, p.imported, p.failed), (4, 4, 4, 0));

        let inbox = count(
            &db,
            "SELECT count(*) FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.role = 'inbox'",
        );
        let projects = count(
            &db,
            "SELECT count(*) FROM messages m JOIN folders f ON f.id = m.folder_id
             WHERE f.imap_name = 'Projects'",
        );
        assert_eq!((inbox, projects), (2, 2));
    }

    #[test]
    fn the_sidebar_gets_one_folder_per_role_and_no_empty_extras() {
        let db = archive_db();
        import(&db, &temp_dir("folders"));
        for role in ["inbox", "sent", "archive", "junk", "trash"] {
            let n = count(
                &db,
                &format!("SELECT count(*) FROM folders WHERE role = '{role}'"),
            );
            assert_eq!(n, 1, "exactly one {role} folder");
        }
        // The file's own "Deleted Items" is the trash; no second one is made.
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM folders WHERE imap_name = 'Deleted Items' AND role = 'trash'"
            ),
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM folders WHERE imap_name = 'Trash'"
            ),
            0
        );
        let delimiter: Option<String> = db
            .with(|conn| conn.query_row("SELECT folder_delimiter FROM accounts", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(delimiter.as_deref(), Some("/"));
    }

    #[test]
    fn headers_body_and_attachments_survive() {
        let db = archive_db();
        let dir = temp_dir("content");
        import(&db, &dir);

        type Row = (i64, String, String, String, String, String, i64, i64, i64);
        let (pk, from_name, from_addr, to, cc, snippet, date, state, has_att): Row = db
            .with(|conn| {
                conn.query_row(
                    "SELECT id, from_name, from_addr, to_addrs, cc_addrs, snippet, date,
                            body_state, has_attachments
                     FROM messages WHERE subject = '季度報告 Q3'",
                    [],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                        ))
                    },
                )
            })
            .unwrap();
        assert_eq!(from_name, "王小明");
        assert_eq!(from_addr, "ming@example.com");
        assert!(
            to.contains("chen@example.com") && to.contains("team@example.com"),
            "{to}"
        );
        assert!(cc.contains("boss@example.com"), "{cc}");
        assert!(snippet.contains("第三季"), "{snippet}");
        assert_eq!(date, 1_772_503_200, "2026-03-03 10:00 +08:00");
        assert_eq!(state, 1);
        assert_eq!(has_att, 1);

        let (html, text) = db
            .with(|conn| crate::db::bodies::get_body(conn, pk))
            .unwrap()
            .unwrap();
        assert!(html.unwrap().contains("<b>第三季</b>"));
        assert!(text.unwrap().contains("請查收"));

        let files: Vec<(String, String, i64, String)> = db
            .with(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT filename, mime_type, size, cache_path FROM attachments
                     WHERE message_id = ?1 ORDER BY filename",
                )?;
                let rows = stmt
                    .query_map(rusqlite::params![pk], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .unwrap();
        let names: Vec<&str> = files.iter().map(|f| f.0.as_str()).collect();
        assert_eq!(names, ["summary.pdf", "報告.csv"]);
        assert_eq!(files[0].1, "application/pdf");
        assert_eq!(
            std::fs::read(&files[0].3).unwrap(),
            b"%PDF-1.4 fake pdf bytes",
            "the file on disk is the attachment"
        );
        assert_eq!(files[1].2, 16);
    }

    #[test]
    fn a_reply_joins_the_thread_of_the_message_it_answers() {
        let db = archive_db();
        import(&db, &temp_dir("thread"));
        let threads = count(
            &db,
            "SELECT count(DISTINCT thread_id) FROM messages WHERE subject LIKE '%季度報告%'",
        );
        assert_eq!(threads, 1);
        assert_eq!(count(&db, "SELECT count(*) FROM threads"), 3);
    }

    #[test]
    fn an_inline_image_is_inline_and_read_state_is_kept() {
        let db = archive_db();
        import(&db, &temp_dir("inline"));
        let inline = count(
            &db,
            "SELECT is_inline FROM attachments WHERE filename = 'logo.png' AND content_id = 'logo1'",
        );
        assert_eq!(inline, 1);
        // The converter marks everything read; nothing should show as new.
        assert_eq!(
            count(&db, "SELECT count(*) FROM messages WHERE is_read = 0"),
            0
        );
    }

    #[test]
    fn imported_mail_is_searchable() {
        let db = archive_db();
        import(&db, &temp_dir("search"));
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH 'rapat'"
            ),
            1
        );
    }

    #[test]
    fn importing_the_same_file_again_adds_nothing() {
        let db = archive_db();
        let dir = temp_dir("again");
        import(&db, &dir);
        let second = import(&db, &dir);
        assert_eq!(second.phase, Phase::Done);
        assert_eq!((second.done, second.imported), (4, 0));
        assert_eq!(count(&db, "SELECT count(*) FROM messages"), 4);
    }

    #[test]
    fn a_cancelled_import_resumes_where_it_stopped() {
        let db = archive_db();
        let dir = temp_dir("resume");
        // Cancelled after the second message is in.
        let cancel = AtomicBool::new(false);
        let mut stored = 0;
        let stopped = run_reporting_every(&db, &dir, &cancel, 1, |p| {
            stored = p.imported;
            if p.imported >= 2 {
                cancel.store(true, Ordering::Relaxed);
            }
        });
        assert_eq!(stopped.phase, Phase::Cancelled);
        assert!((2..4).contains(&stopped.imported), "{stopped:?}");
        let before = count(&db, "SELECT count(*) FROM messages");
        assert_eq!(before as u64, stopped.imported);

        let resumed = import(&db, &dir);
        assert_eq!(resumed.phase, Phase::Done);
        assert_eq!(resumed.imported, 4 - stopped.imported, "only the rest");
        assert_eq!(count(&db, "SELECT count(*) FROM messages"), 4);
        let _ = stored;
    }

    #[tokio::test]
    async fn an_import_the_app_stops_goes_on_and_one_the_user_stops_does_not() {
        let db = archive_db();
        let dir = temp_dir("pause");
        let start = |cancel: &Arc<AtomicBool>| {
            registry().lock().unwrap().insert(
                "arc".into(),
                Running {
                    cancel: cancel.clone(),
                    paused: false,
                    last: None,
                },
            );
            db.with(|conn| {
                crate::db::queries::set_setting(conn, &setting_key("arc"), "sample.pst")
            })
            .unwrap();
        };
        let remembered = || {
            db.with(|conn| crate::db::queries::get_setting(conn, &setting_key("arc")))
                .unwrap()
                .is_some()
        };

        // An update installs while the import runs on its own thread.
        let cancel = Arc::new(AtomicBool::new(false));
        start(&cancel);
        assert!(is_running());
        let (reached, second) = std::sync::mpsc::channel();
        let import_thread = std::thread::spawn({
            let (db, dir) = (db.clone(), dir.clone());
            move || {
                let p = run_reporting_every(&db, &dir, &cancel, 1, |p| {
                    // Hold still after the second message until told to stop.
                    if p.imported == 2 {
                        let _ = reached.send(());
                        while !cancel.load(Ordering::Relaxed) {
                            std::thread::yield_now();
                        }
                    }
                });
                ended(&db, "arc", p.phase);
                p
            }
        });
        second.recv().unwrap();
        pause_all().await;
        assert!(!is_running(), "waited for the import to put things away");
        // What stopping the engines does right after; it changes nothing now.
        super::cancel("arc");
        let stopped = import_thread.join().unwrap();
        // The message in hand is finished first.
        assert_eq!((stopped.phase, stopped.imported), (Phase::Cancelled, 3));
        assert!(remembered(), "the next start goes on");
        assert!(may_resume(&db, "arc"));
        assert_eq!(import(&db, &dir).imported, 1, "with the rest");
        assert_eq!(count(&db, "SELECT count(*) FROM messages"), 4);

        // The user presses Stop, and the update comes right after.
        start(&Arc::new(AtomicBool::new(false)));
        super::cancel("arc");
        tokio::join!(pause_all(), async {
            ended(&db, "arc", Phase::Cancelled);
        });
        assert!(!remembered(), "stopped means stopped");

        // Finished in the same moment: nothing left to go on with.
        start(&Arc::new(AtomicBool::new(false)));
        tokio::join!(pause_all(), async {
            ended(&db, "arc", Phase::Done);
        });
        assert!(!remembered());
    }

    /// The node of the fixture's Projects folder.
    fn projects() -> u32 {
        let db = archive_db();
        let source = Source::open(&fixture()).unwrap();
        let footing = Footing::new(&db, "arc");
        let folders = collect_folders(&source, &AtomicBool::new(false), &footing);
        let folders = folders.unwrap().unwrap().mail;
        let found = folders.iter().find(|f| f.path == ["Projects"]).unwrap();
        u32::from(found.folder.properties().node_id())
    }

    #[test]
    fn an_item_the_app_went_down_on_twice_is_passed_over() {
        let db = archive_db();
        let dir = temp_dir("footing");
        let first: u32 = {
            let source = Source::open(&fixture()).unwrap();
            let folders =
                collect_folders(&source, &AtomicBool::new(false), &Footing::new(&db, "arc"))
                    .unwrap()
                    .unwrap();
            let rows = folders.mail.iter().filter_map(|f| {
                let table = f.folder.contents_table()?;
                let row = table.rows_matrix().next()?;
                Some(u32::from(row.id()))
            });
            rows.into_iter().next().unwrap()
        };
        let item = format!("message {first}");
        // The app dies on it: what is written down stays there.
        // Once may have been anything: it is tried again, and imports.
        assert!(Footing::new(&db, "arc").step(&item).unwrap());
        let p = import(&db, &dir);
        assert_eq!((p.imported, p.failed), (4, 0));

        let db = archive_db();
        for _ in 0..2 {
            assert!(Footing::new(&db, "arc").step(&item).unwrap());
        }
        let p = import(&db, &dir);
        assert_eq!((p.phase, p.imported, p.failed), (Phase::Done, 3, 1));
        // For good: the next import of this file does not trip over it.
        ended(&db, "arc", p.phase);
        let again = import(&db, &dir);
        assert_eq!((again.imported, again.failed), (0, 1));

        // A damaged folder costs what is in it, not the rest of the file.
        let db = archive_db();
        for _ in 0..2 {
            assert!(Footing::new(&db, "arc")
                .step(&format!("open folder {}", projects()))
                .unwrap());
        }
        let p = import(&db, &dir);
        assert_eq!((p.phase, p.imported, p.failed), (Phase::Done, 2, 1));
    }

    #[test]
    fn a_missing_file_is_an_error_not_a_panic() {
        let db = archive_db();
        let e = run(
            &db,
            &temp_dir("missing"),
            "arc",
            Path::new("no-such-file.pst"),
            &AtomicBool::new(false),
            |_| {},
        )
        .expect_err("must fail");
        assert_eq!(e.code(), "pst");
    }

    /// Manual check against a real file, on a real on-disk database:
    /// `SKIM_TEST_PST=path\\to\\file.pst cargo test --lib -- --ignored real_pst --nocapture`
    #[test]
    #[ignore = "needs SKIM_TEST_PST pointing at a PST file"]
    fn real_pst() {
        let Ok(path) = std::env::var("SKIM_TEST_PST") else {
            return;
        };
        let dir = temp_dir("real");
        let db = Db::open(&dir.join("skim.db")).unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('arc', 'real.pst', 'local', 'real.pst', '', 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let started = std::time::Instant::now();
        // Rate per slice, so a slowdown as the database grows is visible.
        let mut lap = (std::time::Instant::now(), 0u64);
        let p = run_with(
            &db,
            &dir,
            "arc",
            Path::new(&path),
            &AtomicBool::new(false),
            5000,
            |p| {
                let secs = lap.0.elapsed().as_secs_f64().max(0.001);
                if p.imported > lap.1 {
                    println!(
                        "  at {}: {:.0} msg/s",
                        p.imported,
                        (p.imported - lap.1) as f64 / secs
                    );
                }
                lap = (std::time::Instant::now(), p.imported);
            },
        )
        .unwrap();
        let secs = started.elapsed().as_secs_f64();
        println!(
            "{:?}: {} of {} imported, {} failed, {:.1}s ({:.0} msg/s)",
            p.phase,
            p.imported,
            p.total,
            p.failed,
            secs,
            p.imported as f64 / secs.max(0.001)
        );
        for (label, sql) in [
            ("folders", "SELECT count(*) FROM folders"),
            ("threads", "SELECT count(*) FROM threads"),
            ("attachments", "SELECT count(*) FROM attachments"),
            (
                "no body",
                "SELECT count(*) FROM messages WHERE body_state <> 1",
            ),
            (
                "no sender",
                "SELECT count(*) FROM messages WHERE from_addr IS NULL",
            ),
        ] {
            println!("  {label}: {}", count(&db, sql));
        }
    }

    #[test]
    fn a_file_that_is_not_a_pst_is_refused_with_a_clear_error() {
        let path = std::env::temp_dir().join(format!("skim-not-a-pst-{}", std::process::id()));
        std::fs::write(&path, b"this is just text").unwrap();
        let e = identify(&path).expect_err("must be refused");
        assert_eq!(e.code(), "pst");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_attached_message_becomes_a_file_with_all_that_is_in_it() {
        let source = Source::open(&fixture()).unwrap();
        let db = archive_db();
        let footing = Footing::new(&db, "arc");
        let folders = collect_folders(&source, &AtomicBool::new(false), &footing)
            .unwrap()
            .unwrap();
        // Every message of the sample, as if it were attached to another.
        let mut files = 0;
        for folder in &folders.mail {
            let table = folder.folder.contents_table();
            for row in table.into_iter().flat_map(|t| t.rows_matrix()) {
                let opened = source.message(NodeId::from(u32::from(row.id()))).unwrap();
                let (msg, body) = convert(&opened, "arc", 1, &mut MAX_LETTERS.clone());
                let file = attached_letter(&opened, None, &mut MAX_LETTERS.clone());
                assert_eq!(file.mime_type.as_deref(), Some("message/rfc822"));
                assert!(file.filename.as_deref().unwrap().ends_with(".eml"));
                let again =
                    parse::parse_headers("arc", 1, 1, &file.data, None, None, true, false, false);
                assert_eq!(again.subject, msg.subject);
                assert_eq!(again.from_addr, msg.from_addr);
                assert_eq!(again.message_id, msg.message_id);
                let read = parse::parse_body(&file.data);
                let sizes = |b: &ParsedBody| -> Vec<(Option<String>, i64)> {
                    let of = |a: &ParsedAttachment| (a.filename.clone(), a.size);
                    b.attachments.iter().map(of).collect()
                };
                assert_eq!(sizes(&read), sizes(&body));
                files += read.attachments.len();
            }
        }
        assert!(files > 0, "the sample has files");
    }
}

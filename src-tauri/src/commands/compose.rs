use crate::db::draft_attachments::{self, DraftAttachment, InlineImage};
use crate::db::drafts::{self, Draft};
use crate::db::{accounts as db_accounts, bodies};
use crate::error::{Result, SkimError};
use crate::mail::sanitize;
use crate::mail::smtp::signature_block;
use crate::mail::threading;
use crate::state::AppState;
use serde::Serialize;
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddressSuggestion {
    pub name: Option<String>,
    pub addr: String,
}

/// Autocomplete for the To/Cc/Bcc fields. Candidates come from the whole
/// mailbox — people the user wrote to rank above mere senders.
#[tauri::command]
pub async fn suggest_addresses(
    state: State<'_, AppState>,
    query: String,
) -> Result<Vec<AddressSuggestion>> {
    let q = query.trim().to_string();
    if q.is_empty() {
        return Ok(Vec::new());
    }
    state
        .db
        .call(move |conn| {
            let like = format!(
                "%{}%",
                q.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            let mut stmt = conn.prepare_cached(
                "WITH cand(addr, name, weight, d) AS (
                     SELECT je.value->>'addr', je.value->>'name', 3, m.date
                     FROM messages m
                     JOIN folders f ON m.folder_id = f.id,
                          json_each(COALESCE(m.to_addrs, '[]')) je
                     WHERE f.role = 'sent'
                     UNION ALL
                     SELECT je.value->>'addr', je.value->>'name', 2, m.date
                     FROM messages m
                     JOIN folders f ON m.folder_id = f.id,
                          json_each(COALESCE(m.cc_addrs, '[]')) je
                     WHERE f.role = 'sent'
                     UNION ALL
                     SELECT m.from_addr, m.from_name, 1, m.date
                     FROM messages m
                     JOIN folders f ON m.folder_id = f.id
                     WHERE m.from_addr IS NOT NULL AND f.role != 'junk'
                 )
                 SELECT addr,
                        MAX(CASE WHEN name IS NOT NULL AND name != '' THEN name END),
                        SUM(weight) AS score,
                        MAX(d) AS last_date
                 FROM cand
                 WHERE addr IS NOT NULL
                   AND (addr LIKE ?1 ESCAPE '\\' OR COALESCE(name, '') LIKE ?1 ESCAPE '\\')
                 GROUP BY LOWER(addr)
                 ORDER BY score DESC, last_date DESC
                 LIMIT 8",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![like], |r| {
                    Ok(AddressSuggestion {
                        addr: r.get(0)?,
                        name: r.get(1)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            // Fork addition: the address book answers first.
            crate::commands::contacts::with_address_book(conn, &like, rows)
        })
        .await
}

#[tauri::command]
pub async fn create_draft(state: State<'_, AppState>, account_id: Option<String>) -> Result<Draft> {
    let account = state
        .db
        .call(|conn| db_accounts::list(conn))
        .await?
        .into_iter()
        .find(|a| account_id.as_ref().is_none_or(|id| *id == a.id))
        .ok_or_else(|| SkimError::other("mail", "no account configured"))?;
    state
        .db
        .call(move |conn| {
            let account = crate::mail::local_store::writes_as(conn, &account.id)?;
            new_draft(conn, &account)
        })
        .await
}

/// A fresh message from this mailbox: nothing but its sign-off.
fn new_draft(conn: &rusqlite::Connection, account_id: &str) -> rusqlite::Result<Draft> {
    let sign_off = SignOff::of(conn, account_id)?;
    let tx = conn.unchecked_transaction()?;
    let mut draft = drafts::create(&tx, account_id, "new", None, "", "", &sign_off.block())?;
    sign_off.place_image(&tx, &mut draft, "")?;
    tx.commit()?;
    Ok(draft)
}

#[tauri::command]
pub async fn get_draft(state: State<'_, AppState>, draft_id: i64) -> Result<Draft> {
    state
        .db
        .call(move |conn| drafts::get(conn, draft_id))
        .await?
        .ok_or_else(|| SkimError::other("mail", "draft not found"))
}

#[tauri::command]
pub async fn update_draft(state: State<'_, AppState>, draft: Draft) -> Result<()> {
    state
        .db
        .call(move |conn| {
            drafts::update(conn, &draft)?;
            drafts::set_edited(conn, draft.id)
        })
        .await
}

/// How a mailbox signs: its signature text, and the picture under it (a
/// company logo — fork addition, see pcg/寫信格式設計.md, stage 4). Either may
/// be missing; with neither, a draft starts empty.
#[derive(Default)]
struct SignOff {
    text: Option<String>,
    /// `(MIME type, bytes)`.
    image: Option<(String, Vec<u8>)>,
}

/// What the content id of a signature's picture starts with. The composer
/// tells it by this from a picture the user put in the message (see
/// `isSignatureImage` in lib/bodyHtml.ts).
const SIGNATURE_IMAGE_ID: &str = "sig-";

impl SignOff {
    fn of(conn: &rusqlite::Connection, account_id: &str) -> rusqlite::Result<Self> {
        Ok(Self {
            text: conn.query_row(
                "SELECT signature FROM accounts WHERE id = ?1",
                rusqlite::params![account_id],
                |r| r.get(0),
            )?,
            image: crate::db::accounts::signature_image(conn, account_id)?,
        })
    }

    /// Its text in a draft's body. A picture stands on a line of its own
    /// after this, and is signed off by the `-- ` line like any signature,
    /// whether or not there is text to go with it.
    fn block(&self) -> String {
        let text = signature_block(self.text.as_deref());
        match (&self.image, text.is_empty()) {
            (None, _) => text,
            (Some(_), false) => format!("{text}\n"),
            (Some(_), true) => "\n\n-- \n".into(),
        }
    }

    /// Stage the picture on a draft; returns its content id.
    fn stage_image(
        &self,
        conn: &rusqlite::Connection,
        draft_id: i64,
    ) -> rusqlite::Result<Option<String>> {
        let Some((mime_type, data)) = &self.image else {
            return Ok(None);
        };
        let content_id = format!(
            "{SIGNATURE_IMAGE_ID}{}@skim.local",
            uuid::Uuid::new_v4().simple()
        );
        let extension = match mime_type.as_str() {
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            _ => "png",
        };
        draft_attachments::add_inline(
            conn,
            draft_id,
            &format!("logo.{extension}"),
            mime_type,
            &content_id,
            data,
        )?;
        Ok(Some(content_id))
    }

    /// Put the picture into a draft just created with this sign-off as its
    /// body, over `below` (the original a reply quotes as text). Without a
    /// picture the draft stays the plain one it is.
    fn place_image(
        &self,
        conn: &rusqlite::Connection,
        draft: &mut Draft,
        below: &str,
    ) -> rusqlite::Result<()> {
        let Some(content_id) = self.stage_image(conn, draft.id)? else {
            return Ok(());
        };
        // As the composer writes a body with a picture in it (`partsToHtml`).
        draft.body_html = Some(format!(
            "{}<img src=\"cid:{content_id}\" alt=\"\">{}",
            sanitize::text_as_html(&self.block()),
            sanitize::text_as_html(below)
        ));
        drafts::update(conn, draft)
    }
}

/// Swap one mailbox's signature block for another's in a draft body. Returns
/// the body and where in it (in bytes) the new block ends, which is where
/// that mailbox's picture goes.
///
/// Only an *untouched* block is replaced: once the user has edited the sign-off
/// it is theirs, and changing mailbox must not throw the edit away. The From
/// picker only appears on a fresh compose, so there is never a quoted tail
/// below the block to preserve — an empty outgoing block simply appends.
fn swap_sign_off(body: &str, from: &SignOff, to: &SignOff) -> (String, usize) {
    let (old, new) = (from.block(), to.block());
    // The line end before a picture is the picture's: it goes when the user
    // takes the picture out, and the text is no less untouched for it.
    let text = if from.image.is_some() {
        old.trim_end_matches('\n')
    } else {
        old.as_str()
    };
    match body.rfind(text).filter(|_| !text.is_empty()) {
        Some(at) => {
            let mut rest = &body[at + text.len()..];
            if from.image.is_some() {
                rest = rest.strip_prefix('\n').unwrap_or(rest);
            }
            (format!("{}{new}{rest}", &body[..at]), at + new.len())
        }
        None if old == new => (body.to_string(), body.len()),
        None => (format!("{body}{new}"), body.len() + new.len()),
    }
}

/// A draft moved to another mailbox.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MovedDraft {
    #[serde(flatten)]
    draft: Draft,
    /// The new mailbox's signature picture, staged on the draft and not yet
    /// in its body — the composer holds that — and where in `body` it goes,
    /// counted as JavaScript counts a string.
    signature_image: Option<SignatureImageAt>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SignatureImageAt {
    content_id: String,
    at: usize,
}

/// Move a draft to another mailbox — the From picker in the unified view.
/// Only allowed while the draft is local-only: once it mirrors a server copy
/// (reply chain or saved to a Drafts folder), moving it would orphan that copy.
///
/// `body` is what the editor currently holds, not what the database last saw:
/// the composer's save is debounced, so a mailbox switched mid-sentence would
/// otherwise reword a stale copy and hand the newer text back as a deletion.
///
/// Returns the updated draft: the signature travels with the account, so the
/// composer has a new body to show — and a new signature picture to put in it.
#[tauri::command]
pub async fn set_draft_account(
    state: State<'_, AppState>,
    draft_id: i64,
    account_id: String,
    body: String,
) -> Result<MovedDraft> {
    let moved = state
        .db
        .call(move |conn| move_draft(conn, draft_id, &account_id, &body))
        .await?;
    moved.ok_or_else(|| SkimError::other("compose", "draft is already tied to a mailbox"))
}

fn move_draft(
    conn: &rusqlite::Connection,
    draft_id: i64,
    account_id: &str,
    body: &str,
) -> rusqlite::Result<Option<MovedDraft>> {
    use rusqlite::OptionalExtension;
    // The mailbox it is leaving, read under the same guard the update
    // uses — absent means the draft is already tied to a server copy.
    let was: Option<String> = conn
        .query_row(
            "SELECT account_id FROM drafts
             WHERE id = ?1 AND origin_message_id IS NULL AND imap_message_id IS NULL",
            rusqlite::params![draft_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(was) = was else { return Ok(None) };

    conn.execute(
        "UPDATE drafts SET account_id = ?2 WHERE id = ?1",
        rusqlite::params![draft_id, account_id],
    )?;
    let Some(mut draft) = drafts::get(conn, draft_id)? else {
        return Ok(None);
    };
    let now = SignOff::of(conn, account_id)?;
    let (body, end) = swap_sign_off(body, &SignOff::of(conn, &was)?, &now);
    let at = body[..end].encode_utf16().count();
    draft.body = body;
    drafts::update(conn, &draft)?;
    let signature_image = now
        .stage_image(conn, draft_id)?
        .map(|content_id| SignatureImageAt { content_id, at });
    Ok(Some(MovedDraft {
        draft,
        signature_image,
    }))
}

/// Persist edits to a draft and queue the write-back to the IMAP Drafts folder so
/// the draft becomes a real, reopenable message there. A server-backed draft
/// (opened from Drafts) already mirrors a local `messages` row, patched
/// optimistically so the list and a reopen show the new content before the op
/// drains; a local-only draft has no such row yet — it gets a freshly minted
/// Message-ID and the post-op folder resync creates the row.
#[tauri::command]
pub async fn save_server_draft(
    app: AppHandle,
    state: State<'_, AppState>,
    draft: Draft,
) -> Result<()> {
    let account_id = draft.account_id.clone();
    let candidate = format!("skim-{}@skim.local", uuid::Uuid::new_v4());
    state
        .db
        .call(move |conn| {
            drafts::update(conn, &draft)?;
            // Give a local-only draft a stable server identity (no-op if it
            // already has one) so the save_draft op can APPEND it to Drafts.
            drafts::ensure_imap_message_id(conn, draft.id, &candidate)?;
            if let Some(msg_id) = drafts::live_copy(conn, draft.id)? {
                drafts::relink_origin(conn, draft.id, msg_id)?;
                let [to, cc, bcc] = [&draft.to, &draft.cc, &draft.bcc].map(|field| {
                    let (found, _) = crate::mail::smtp::parse_recipients(field);
                    let found = found.into_iter().map(|m| crate::db::models::Address {
                        name: m.name,
                        addr: m.email.to_string(),
                    });
                    found.collect::<Vec<_>>()
                });
                let recipients = [&to[..], &cc[..], &bcc[..]];
                let (subject, body) = (&draft.subject, &draft.body);
                bodies::patch_local_draft(conn, msg_id, subject, body, recipients)?;
            }
            // What failed before is made good by this one.
            drafts::forget_failed(conn, draft.id, "save_draft")?;
            // Taken back and put in Drafts: nothing is left to warn about.
            drafts::forget_undone(conn, draft.id)?;
            bodies::enqueue_op(
                conn,
                &draft.account_id,
                "save_draft",
                &json!({ "draftId": draft.id }),
            )?;
            Ok(())
        })
        .await?;

    let engines = state.engines.lock().await;
    if let Some(handle) = engines.get(&account_id) {
        handle.run_ops();
    }
    let _ = app.emit("drafts:updated", json!({}));
    Ok(())
}

#[tauri::command]
pub async fn delete_draft(app: AppHandle, state: State<'_, AppState>, draft_id: i64) -> Result<()> {
    state
        .db
        .call(move |conn| drafts::delete(conn, draft_id))
        .await?;
    let _ = app.emit("drafts:updated", json!({}));
    Ok(())
}

/// Largest single attachment we accept, in bytes. Guards against wedging the
/// SMTP submission (most servers cap the whole message near 25 MB).
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;

#[tauri::command]
pub async fn add_draft_attachment(
    state: State<'_, AppState>,
    draft_id: i64,
    filename: String,
    mime_type: String,
    data: Vec<u8>,
) -> Result<DraftAttachment> {
    if data.len() > MAX_ATTACHMENT_BYTES {
        return Err(SkimError::other("attach", "file too large"));
    }
    state
        .db
        .call(move |conn| {
            drafts::set_edited(conn, draft_id)?;
            draft_attachments::add(conn, draft_id, &filename, &mime_type, &data)
        })
        .await
}

/// Stage an image that sits inside the body of the message (fork addition):
/// pasted or dropped into the text rather than attached to it. Returns its
/// content id, which the body refers to as `<img src="cid:…">`.
///
/// What kind of image it is comes from the bytes, not from the caller, and
/// only the formats every mail program shows are taken — the composer turns
/// anything else into one of them first, or attaches it as a file.
#[tauri::command]
pub async fn add_draft_inline_image(
    state: State<'_, AppState>,
    draft_id: i64,
    filename: String,
    data: Vec<u8>,
) -> Result<DraftAttachment> {
    if data.len() > MAX_ATTACHMENT_BYTES {
        return Err(SkimError::other("attach", "file too large"));
    }
    let Some(mime_type) = draft_attachments::image_type(&data) else {
        return Err(SkimError::other("attach", "not an image"));
    };
    let content_id = format!("{}@skim.local", uuid::Uuid::new_v4().simple());
    state
        .db
        .call(move |conn| {
            draft_attachments::add_inline(conn, draft_id, &filename, mime_type, &content_id, &data)
        })
        .await
}

#[tauri::command]
pub async fn list_draft_attachments(
    state: State<'_, AppState>,
    draft_id: i64,
) -> Result<Vec<DraftAttachment>> {
    state
        .db
        .call(move |conn| draft_attachments::list(conn, draft_id))
        .await
}

#[tauri::command]
pub async fn remove_draft_attachment(state: State<'_, AppState>, attachment_id: i64) -> Result<()> {
    state
        .db
        .call(move |conn| draft_attachments::remove(conn, attachment_id))
        .await
}

/// Prefill a reply/forward draft from an existing message.
#[tauri::command]
pub async fn get_reply_template(
    state: State<'_, AppState>,
    message_id: i64,
    mode: String, // 'reply' | 'reply_all' | 'forward'
) -> Result<Draft> {
    // The quoted body needs the message text — fetch it if not cached yet.
    let body_state = state
        .db
        .call(move |conn| bodies::body_state(conn, message_id))
        .await?
        .ok_or_else(|| SkimError::other("mail", "message not found"))?;
    if body_state == 0 {
        let account_id: String = state
            .db
            .call(move |conn| {
                conn.query_row(
                    "SELECT account_id FROM messages WHERE id = ?1",
                    rusqlite::params![message_id],
                    |r| r.get(0),
                )
            })
            .await?;
        let handle = {
            let engines = state.engines.lock().await;
            engines.get(&account_id).cloned()
        };
        if let Some(handle) = handle {
            // Best effort — an offline reply still works, just without the quote.
            let _ = handle.fetch_body(message_id).await;
        }
    }

    state
        .db
        .call(move |conn| build_reply_draft(conn, message_id, &mode))
        .await?
        .ok_or_else(|| SkimError::other("mail", "message not found"))
}

/// The largest original that is quoted with its formatting, in bytes of
/// cleaned HTML. Past it the original is quoted as text, as it always was:
/// the quote travels with every reply down the conversation.
const MAX_QUOTE_HTML_BYTES: usize = 1024 * 1024;

/// A received message as a reply or forward quotes it with its formatting.
struct RichQuote {
    /// The content ids its pictures had in the original.
    of: std::collections::HashSet<String>,
    /// The original's HTML, cleaned; its pictures are `cid:` + the content
    /// id of one of `images`.
    html: String,
    /// The original's inline pictures that the HTML shows, under content
    /// ids made here.
    images: Vec<InlineImage>,
}

/// Make the formatted quote of a message from its stored HTML (fork
/// addition — see pcg/寫信格式設計.md, stage 3).
///
/// The HTML is cleaned by the rules the reading pane shows it under. Of its
/// pictures, those the message carried itself (`cid:`) come along — PNG,
/// JPEG and GIF as told from the bytes, no larger than a hand-picked file
/// may be — each under a new content id of our own making; one that is
/// anything else, or is no longer in the cache, and every picture loaded
/// from the web, is left out of the quote.
///
/// `None` when the original is better quoted as text: there is no HTML to
/// speak of, nothing of it is left once cleaned, it is over
/// [`MAX_QUOTE_HTML_BYTES`], or it has a shape the parser would choke on.
fn rich_quote(
    conn: &rusqlite::Connection,
    message_id: i64,
    html: &str,
) -> rusqlite::Result<Option<RichQuote>> {
    if html.trim().is_empty() {
        return Ok(None);
    }
    let mut images: Vec<InlineImage> = Vec::new();
    // The content id the original names a picture by → the one it gets here.
    let mut renamed: std::collections::HashMap<String, String> = Default::default();
    for (named, path) in bodies::list_cid_files(conn, message_id)? {
        let named = named.trim().to_lowercase();
        let Some(path) = path else {
            continue;
        };
        if renamed.contains_key(&named)
            || !std::fs::metadata(&path).is_ok_and(|m| m.len() <= MAX_ATTACHMENT_BYTES as u64)
        {
            continue;
        }
        let Ok(data) = std::fs::read(&path) else {
            continue;
        };
        let Some(mime_type) = draft_attachments::image_type(&data) else {
            continue;
        };
        // Its content id and its name are made here; neither is the
        // sender's to choose in a message that goes out under the user's.
        let content_id = format!("{}@skim.local", uuid::Uuid::new_v4().simple());
        renamed.insert(named, content_id.clone());
        let extension = match mime_type {
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            _ => "png",
        };
        images.push(InlineImage {
            content_id,
            filename: format!("image{}.{extension}", images.len() + 1),
            mime_type: mime_type.to_string(),
            data,
        });
    }
    let Some(quote) = sanitize::quote_html(html, &renamed) else {
        return Ok(None);
    };
    if quote.html.len() > MAX_QUOTE_HTML_BYTES {
        return Ok(None);
    }
    images.retain(|image| quote.images.contains(&image.content_id));
    renamed.retain(|_, id| quote.images.contains(id));
    Ok(Some(RichQuote {
        of: renamed.into_keys().collect(),
        html: quote.html,
        images,
    }))
}

struct Picture {
    name: String,
    mime: String,
    path: Option<String>,
}

/// The pictures an original shows in its text that are not in the quote: one
/// of a kind few programs show, one that is not on the disk, or all of them
/// where the original is quoted as text. A forward is to have them still.
fn pictures_not_quoted(
    conn: &rusqlite::Connection,
    message_id: i64,
    html: &str,
    quote: Option<&RichQuote>,
) -> rusqlite::Result<Vec<Picture>> {
    let html = html.to_lowercase();
    let quoted = quote.map(|q| q.of.clone()).unwrap_or_default();
    let mut all = conn.prepare(
        "SELECT lower(trim(content_id)), filename, mime_type, cache_path FROM attachments
         WHERE message_id = ?1 AND content_id IS NOT NULL AND is_inline ORDER BY id",
    )?;
    let rows = all.query_map([message_id], |r| {
        let (id, name, mime): (String, Option<String>, Option<String>) =
            (r.get(0)?, r.get(1)?, r.get(2)?);
        let picture = Picture {
            name: name.unwrap_or_else(|| "image".into()),
            mime: mime.unwrap_or_else(|| "application/octet-stream".into()),
            path: r.get(3)?,
        };
        Ok((id, picture))
    })?;
    let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter(|(id, _)| !quoted.contains(id) && html.contains(&format!("cid:{id}")))
        .map(|(_, picture)| picture)
        .collect())
}

/// The draft a reply or forward starts from: recipients, subject, the quoted
/// original — and, for a forward, the original's attachments. `None` when
/// the message is gone.
///
/// An original with an HTML body is quoted with its formatting, apart from
/// the body the user types: the draft's body is then the signature alone
/// (see [`rich_quote`], [`drafts::Quote`]). Any other is quoted as it always
/// was, as `> ` lines in the body, under the signature.
fn build_reply_draft(
    conn: &rusqlite::Connection,
    message_id: i64,
    mode_for_db: &str,
) -> rusqlite::Result<Option<Draft>> {
    use rusqlite::OptionalExtension;
    type SourceRow = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i64,
        Option<String>,
    );
    let row: Option<SourceRow> = conn
        .query_row(
            "SELECT account_id, subject, from_name, from_addr, to_addrs, cc_addrs, date,
                            reply_to_addr
                     FROM messages WHERE id = ?1",
            rusqlite::params![message_id],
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
                ))
            },
        )
        .optional()?;
    let Some((account_id, subject, from_name, from_addr, to_json, cc_json, date, reply_to)) = row
    else {
        return Ok(None);
    };
    let archive = account_id;
    let account_id = crate::mail::local_store::writes_as(conn, &archive)?;
    let mut account_email: String = conn.query_row(
        "SELECT email FROM accounts WHERE id = ?1",
        rusqlite::params![account_id],
        |r| r.get(0),
    )?;
    // Old mail was to or from any of the addresses there are now.
    let mut own = vec![account_email.to_lowercase()];
    if archive != account_id {
        own = conn
            .prepare("SELECT lower(email) FROM accounts")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let from = from_addr.as_deref().unwrap_or_default().to_lowercase();
        if own.contains(&from) {
            account_email = from;
        }
    }
    let sign_off = SignOff::of(conn, &account_id)?;

    // Recipients. To all, whoever had a copy gets a copy again.
    let sent_to = crate::db::queries::addresses_from_json(to_json.as_deref());
    let answer = bodies::answer_goes_to(
        from_addr.as_deref(),
        reply_to.as_deref(),
        &account_email,
        &sent_to,
    );
    let (to_field, cc_field) = match mode_for_db {
        "reply" => (answer.join(", "), String::new()),
        "reply_all" => {
            let copies = crate::db::queries::addresses_from_json(cc_json.as_deref());
            let mut seen: std::collections::HashSet<String> = own.into_iter().collect();
            let mut once = |all: Vec<String>| -> Vec<String> {
                all.into_iter()
                    .filter(|a| seen.insert(a.to_lowercase()))
                    .collect()
            };
            let addresses = |all: Vec<crate::db::models::Address>| all.into_iter().map(|a| a.addr);
            let to = once(answer.into_iter().chain(addresses(sent_to)).collect());
            let cc = once(addresses(copies).collect());
            // Nobody left but those: then it is to them.
            if to.is_empty() {
                (cc.join(", "), String::new())
            } else {
                (to.join(", "), cc.join(", "))
            }
        }
        _ => (String::new(), String::new()),
    };

    // Subject.
    let base = subject.unwrap_or_default();
    let norm = threading::normalize_subject(&base).unwrap_or_default();
    let subject_field = if mode_for_db == "forward" {
        if base.to_lowercase().starts_with("fwd:") {
            base
        } else {
            format!("Fwd: {base}")
        }
    } else if !norm.is_empty() && base.to_lowercase().starts_with("re:") {
        base
    } else {
        format!("Re: {base}")
    };

    // Quoted body.
    let (html, text) = bodies::get_body(conn, message_id)?.unwrap_or((None, None));
    let head = {
        let when = format_date(date);
        let who = match (&from_name, &from_addr) {
            (Some(n), Some(a)) => format!("{n} <{a}>"),
            (_, Some(a)) => a.clone(),
            _ => "unknown sender".into(),
        };
        format!("On {when}, {who} wrote:")
    };
    let quoted = {
        let mut q = format!("\n\n{head}\n");
        for line in text.unwrap_or_default().lines() {
            q.push_str("> ");
            q.push_str(line);
            q.push('\n');
        }
        q
    };
    let rich = match html.as_deref() {
        Some(html) => rich_quote(conn, message_id, html)?,
        None => None,
    };
    let lost = match html.as_deref() {
        Some(html) if mode_for_db == "forward" => {
            pictures_not_quoted(conn, message_id, html, rich.as_ref())?
        }
        _ => Vec::new(),
    };

    // All of it or none: a reply must not come up without its original
    // because something failed halfway.
    let tx = conn.unchecked_transaction()?;
    // The sign-off goes above the quoted original, which is where a reply is
    // actually signed — and where the composer's own tail split expects to
    // find it, so the AI co-author rewrites the words above and leaves both
    // of these alone. With its formatting the original is not part of the
    // body.
    let below = if rich.is_some() { "" } else { quoted.as_str() };
    let body = format!("{}{below}", sign_off.block());
    let mut draft = drafts::create(
        &tx,
        &account_id,
        mode_for_db,
        Some(message_id),
        &to_field,
        &subject_field,
        &body,
    )?;
    if !cc_field.is_empty() {
        drafts::set_cc(&tx, draft.id, &cc_field)?;
        draft.cc = cc_field;
    }
    sign_off.place_image(&tx, &mut draft, below)?;
    if let Some(rich) = rich {
        for image in &rich.images {
            draft_attachments::add_inline(
                &tx,
                draft.id,
                &image.filename,
                &image.mime_type,
                &image.content_id,
                &image.data,
            )?;
        }
        drafts::set_quote(&tx, draft.id, &rich.html, &quoted, &head)?;
        draft = drafts::get(&tx, draft.id)?.expect("just inserted");
    }
    // Fork: a forward takes the original's files along — the order,
    // the drawing, the quote are usually the point of forwarding.
    if mode_for_db == "forward" {
        let mut left_out = drafts::LeftOut {
            original: bodies::body_state(&tx, message_id)? == Some(0),
            files: draft_attachments::copy_from_message(
                &tx,
                message_id,
                draft.id,
                MAX_ATTACHMENT_BYTES,
            )?,
        };
        for picture in lost {
            let data = picture
                .path
                .filter(|p| {
                    std::fs::metadata(p).is_ok_and(|m| m.len() <= MAX_ATTACHMENT_BYTES as u64)
                })
                .and_then(|path| std::fs::read(path).ok())
                .filter(|data| !data.is_empty());
            match data {
                Some(data) => {
                    let (name, mime) = (&picture.name, &picture.mime);
                    draft_attachments::add(&tx, draft.id, name, mime, &data)?;
                }
                None => left_out.files.push(picture.name),
            }
        }
        if left_out != drafts::LeftOut::default() {
            drafts::set_left_out(&tx, draft.id, &left_out)?;
        }
    }
    tx.commit()?;
    Ok(Some(draft))
}

/// The original a draft quotes with its formatting, as the composer shows
/// it under the body: cleaned once more, its pictures addressed through the
/// `skim-cid` protocol. `None` for a draft that quotes nothing this way.
///
/// This is the only way the quote reaches the composer, and it comes back
/// by none: no command takes quote HTML.
#[tauri::command]
pub async fn get_draft_quote(state: State<'_, AppState>, draft_id: i64) -> Result<Option<String>> {
    state
        .db
        .call(move |conn| draft_quote_for_display(conn, draft_id))
        .await
}

fn draft_quote_for_display(
    conn: &rusqlite::Connection,
    draft_id: i64,
) -> rusqlite::Result<Option<String>> {
    let Some(quote) = drafts::quote(conn, draft_id)? else {
        return Ok(None);
    };
    let own = draft_attachments::inline_ids(conn, draft_id)?;
    let own: Vec<&str> = own.iter().map(String::as_str).collect();
    Ok(sanitize::quote_for_display(&quote.html, &own, draft_id))
}

/// The pictures in the text of a letter and in its quote, in bytes.
#[tauri::command]
pub async fn draft_pictures_size(state: State<'_, AppState>, draft_id: i64) -> Result<i64> {
    state
        .db
        .call(move |conn| draft_attachments::inline_bytes(conn, draft_id))
        .await
}

/// What this forward could not take along; `None` when it has everything.
#[tauri::command]
pub async fn draft_left_out(
    state: State<'_, AppState>,
    draft_id: i64,
) -> Result<Option<drafts::LeftOut>> {
    state
        .db
        .call(move |conn| drafts::left_out(conn, draft_id))
        .await
}

/// Send this reply with the original it quotes, or without (the composer's
/// "don't include original" and its way back). The original stays on the
/// draft either way.
#[tauri::command]
pub async fn set_draft_quote_on(state: State<'_, AppState>, draft_id: i64, on: bool) -> Result<()> {
    state
        .db
        .call(move |conn| drafts::set_quote_on(conn, draft_id, on))
        .await
}

/// Turn the original a draft quotes into `> ` text at the end of its body,
/// where it can be edited line by line — for good: the formatted original
/// is dropped. Returns the text that was added (empty when the draft quoted
/// nothing), for the composer to add to the body it holds.
///
/// The composer saves what it holds before it asks, so the stored body this
/// adds to is the one on screen.
#[tauri::command]
pub async fn draft_quote_as_text(state: State<'_, AppState>, draft_id: i64) -> Result<String> {
    state
        .db
        .call(move |conn| {
            let tx = conn.transaction()?;
            let added = drafts::quote_to_text(&tx, draft_id, sanitize::text_as_html)?;
            tx.commit()?;
            Ok(added.unwrap_or_default())
        })
        .await
}

/// Render a stored `to`/`cc` address JSON array as the raw `Name <addr>`
/// string the compose fields (and `smtp::parse_recipients`) expect.
fn addrs_to_field(json: Option<&str>) -> String {
    crate::db::queries::addresses_from_json(json)
        .iter()
        .map(|a| match &a.name {
            Some(n) if !n.is_empty() => format!("{n} <{}>", a.addr),
            _ => a.addr.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Open a message from the IMAP Drafts folder as an editable local draft.
/// Reuses the existing local draft for the same server copy (so reopening never
/// forks a duplicate — matched first by the live row, then by the stable
/// Message-ID across resyncs); otherwise builds one from the stored headers and
/// body (fetching the body over IMAP if it isn't cached yet).
#[tauri::command]
pub async fn edit_draft(
    app: AppHandle,
    state: State<'_, AppState>,
    message_id: i64,
) -> Result<Draft> {
    // Fast path: a local draft already mirrors this server copy.
    let existing = state
        .db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            if let Some(d) = drafts::find_by_origin(conn, message_id)? {
                return Ok(Some(d));
            }
            // Somebody else's letter is no draft, and what would be made of it
            // would go out to its recipients.
            let in_drafts = conn
                .prepare(
                    "SELECT 1 FROM messages m JOIN folders f ON f.id = m.folder_id
                     WHERE m.id = ?1 AND f.role = 'drafts'",
                )?
                .exists([message_id])?;
            if !in_drafts {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            let header: Option<String> = conn
                .query_row(
                    "SELECT message_id FROM messages WHERE id = ?1",
                    rusqlite::params![message_id],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if let Some(h) = header {
                if let Some(mut d) = drafts::find_by_imap_message_id(conn, &h)? {
                    // A resync replaced the underlying row — re-point at the live one.
                    drafts::relink_origin(conn, d.id, message_id)?;
                    d.origin_message_id = Some(message_id);
                    return Ok(Some(d));
                }
            }
            Ok(None)
        })
        .await?;
    if let Some(d) = existing {
        if let Some(op_id) = hold_back(&state, d.id).await? {
            let _ = app.emit("send:undone", json!({ "opId": op_id, "draftId": d.id }));
            let _ = app.emit("drafts:updated", json!({}));
        }
        return Ok(d);
    }

    // Ensure the body is cached so the editor opens with the draft text.
    let body_state = state
        .db
        .call(move |conn| bodies::body_state(conn, message_id))
        .await?
        .ok_or_else(|| SkimError::other("mail", "message not found"))?;
    if body_state == 0 {
        let account_id: String = state
            .db
            .call(move |conn| {
                conn.query_row(
                    "SELECT account_id FROM messages WHERE id = ?1",
                    rusqlite::params![message_id],
                    |r| r.get(0),
                )
            })
            .await?;
        let handle = {
            let engines = state.engines.lock().await;
            engines.get(&account_id).cloned()
        };
        if let Some(handle) = handle {
            let _ = handle.fetch_body(message_id).await;
        }
    }
    // Not all of it is here: saving what is would put it in the place of the
    // whole one on the server. It can still be read, and tried again.
    let whole = state
        .db
        .call(move |conn| {
            Ok(bodies::body_state(conn, message_id)? != Some(0)
                && !bodies::has_unwritten_files(conn, message_id)?)
        })
        .await?;
    if !whole {
        return Err(SkimError::other(
            "draft_incomplete",
            "this draft has not been downloaded yet",
        ));
    }

    type SourceRow = (
        String,         // account_id
        Option<String>, // subject
        Option<String>, // to_addrs json
        Option<String>, // cc_addrs json
        Option<String>, // message_id (RFC822 header)
        Option<String>, // in_reply_to
        Option<String>, // bcc_addrs json
    );
    let (draft, att_coords) = state
        .db
        .call(move |conn| {
            use rusqlite::OptionalExtension;
            let row: Option<SourceRow> = conn
                .query_row(
                    "SELECT account_id, subject, to_addrs, cc_addrs, message_id, in_reply_to,
                            bcc_addrs
                     FROM messages WHERE id = ?1",
                    rusqlite::params![message_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some((account_id, subject, to_json, cc_json, header, in_reply_to, bcc_json)) = row
            else {
                return Ok(None);
            };

            let to_field = addrs_to_field(to_json.as_deref());
            let cc_field = addrs_to_field(cc_json.as_deref());
            let bcc_field = addrs_to_field(bcc_json.as_deref());

            // Prefer the plain-text body; an HTML-only draft opens empty.
            let body = bodies::get_body(conn, message_id)?
                .and_then(|(_, t)| t)
                .unwrap_or_default();

            // Thread the reply back to a locally-known parent, if any, so the
            // send path rebuilds In-Reply-To/References.
            let reply_to_id: Option<i64> = in_reply_to.as_deref().and_then(|irt| {
                let bare = irt.trim().trim_start_matches('<').trim_end_matches('>');
                if bare.is_empty() {
                    return None;
                }
                conn.query_row(
                    "SELECT id FROM messages WHERE account_id = ?1 AND message_id = ?2",
                    rusqlite::params![account_id, bare],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .ok()
                .flatten()
            });
            let mode = if reply_to_id.is_some() {
                "reply"
            } else {
                "new"
            };

            // Stable identity for the server copy: reuse its Message-ID header,
            // or mint one when the draft has none yet.
            let imap_message_id = match header {
                Some(h) if !h.trim().is_empty() => h,
                _ => format!("skim-{}@skim.local", uuid::Uuid::new_v4()),
            };

            let draft = drafts::create_server_draft(
                conn,
                &account_id,
                mode,
                reply_to_id,
                &to_field,
                &cc_field,
                &bcc_field,
                &subject.unwrap_or_default(),
                &body,
                message_id,
                &imap_message_id,
            )?;

            // The draft's existing (non-inline) attachments, already cached to
            // disk when the body was fetched. Return their coords so they can be
            // staged onto the draft without reading files under the DB lock.
            let mut stmt = conn.prepare(
                "SELECT filename, mime_type, cache_path FROM attachments
                 WHERE message_id = ?1 AND is_inline = 0 AND cache_path IS NOT NULL",
            )?;
            let att_coords: Vec<(Option<String>, Option<String>, String)> = stmt
                .query_map(rusqlite::params![message_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            Ok(Some((draft, att_coords)))
        })
        .await?
        .ok_or_else(|| SkimError::other("mail", "message not found"))?;

    // Stage the attachment bytes onto the draft so they show in the editor and
    // survive a re-save. File reads happen off the DB lock. All or none: one
    // that cannot be read would be missing from what is saved.
    let draft_id = draft.id;
    for (filename, mime_type, cache_path) in att_coords {
        let name = filename.unwrap_or_else(|| "attachment".into());
        let mime = mime_type.unwrap_or_else(|| "application/octet-stream".into());
        let staged = match tokio::fs::read(&cache_path).await {
            Ok(bytes) => state
                .db
                .call(move |conn| draft_attachments::add(conn, draft_id, &name, &mime, &bytes))
                .await
                .map(|_| ()),
            Err(e) => Err(e.into()),
        };
        if let Err(e) = staged {
            state
                .db
                .call(move |conn| drafts::delete(conn, draft_id))
                .await?;
            return Err(SkimError::other("draft_incomplete", e.to_string()));
        }
    }
    Ok(draft)
}

/// When a quoted original was written, as the clock here had it. It says by
/// which one: the others may be in Taiwan, in Java or in Bali.
fn format_date(unix: i64) -> String {
    use chrono::{DateTime, FixedOffset, Local, Offset, TimeZone};
    let at = DateTime::from_timestamp(unix, 0).unwrap_or_default();
    let here = if cfg!(test) {
        FixedOffset::east_opt(8 * 3600).unwrap_or(chrono::Utc.fix())
    } else {
        Local.offset_from_utc_datetime(&at.naive_utc()).fix()
    };
    at.with_timezone(&here)
        .format("%Y-%m-%d %H:%M %:z")
        .to_string()
}

#[tauri::command]
pub async fn send_draft(app: AppHandle, state: State<'_, AppState>, draft_id: i64) -> Result<()> {
    let draft = state
        .db
        .call(move |conn| drafts::get(conn, draft_id))
        .await?
        .ok_or_else(|| SkimError::other("mail", "draft not found"))?;
    // Said now, while the window is still open: once queued, a letter that
    // cannot be addressed would only fail after the writer has moved on.
    let mut anyone = false;
    for field in [&draft.to, &draft.cc, &draft.bcc] {
        let (found, bad) = crate::mail::smtp::parse_recipients(field);
        if let Some(piece) = bad.first() {
            return Err(crate::mail::smtp::bad_recipient(piece));
        }
        anyone |= !found.is_empty();
    }
    if !anyone {
        return Err(SkimError::other("no_recipient", "no valid recipients"));
    }

    let account_id = draft.account_id.clone();
    // Held a few seconds before the engine may send it (fork addition), so a
    // wrong recipient or a missing line can still be taken back: every window
    // hears `send:held`, and the main one offers Undo until the hold runs out.
    let op_id = state
        .db
        .call(move |conn| {
            drafts::forget_failed(conn, draft.id, "send")?;
            let sender: String = conn.query_row(
                "SELECT email FROM accounts WHERE id = ?1",
                rusqlite::params![draft.account_id],
                |r| r.get(0),
            )?;
            // Given now and kept through every try: should the line break and
            // the message arrive twice, it is recognizably one message.
            let message_id = crate::mail::smtp::new_message_id(&sender);
            bodies::enqueue_held_op(
                conn,
                &draft.account_id,
                "send",
                &json!({ "draftId": draft.id, "messageId": message_id }),
                UNDO_SEND_SECS,
            )
        })
        .await?;
    let _ = app.emit(
        "send:held",
        json!({ "opId": op_id, "draftId": draft_id, "seconds": UNDO_SEND_SECS }),
    );
    let _ = app.emit("drafts:updated", json!({}));

    // Wake the engine once the hold is over. Should the app quit first, the op
    // is still queued and goes out with the next pass after the restart.
    let waker = app.clone();
    tauri::async_runtime::spawn(async move {
        let hold = std::time::Duration::from_secs(UNDO_SEND_SECS as u64);
        tokio::time::sleep(hold + std::time::Duration::from_millis(1200)).await;
        let state = waker.state::<AppState>();
        let engines = state.engines.lock().await;
        if let Some(handle) = engines.get(&account_id) {
            handle.run_ops();
        }
    });
    Ok(())
}

/// Ask to be reminded when this draft, once sent, gets no reply in `days`
/// (fork addition); `None` takes the request back.
#[tauri::command]
pub async fn set_draft_reminder(
    state: State<'_, AppState>,
    draft_id: i64,
    days: Option<i64>,
) -> Result<()> {
    state
        .db
        .call(move |conn| crate::db::follow_ups::set_draft_reminder(conn, draft_id, days))
        .await
}

/// Ask the recipients for a read receipt when this draft is sent (fork
/// addition), or take the request back.
#[tauri::command]
pub async fn set_draft_receipt(state: State<'_, AppState>, draft_id: i64, on: bool) -> Result<()> {
    state
        .db
        .call(move |conn| crate::db::receipts::set_draft_receipt(conn, draft_id, on))
        .await
}

#[tauri::command]
pub async fn draft_receipt(state: State<'_, AppState>, draft_id: i64) -> Result<bool> {
    state
        .db
        .call(move |conn| crate::db::receipts::draft_receipt(conn, draft_id))
        .await
}

#[tauri::command]
pub async fn draft_reminder(state: State<'_, AppState>, draft_id: i64) -> Result<Option<i64>> {
    state
        .db
        .call(move |conn| crate::db::follow_ups::draft_reminder(conn, draft_id))
        .await
}

/// Sent messages still unanswered past the day their sender chose.
#[tauri::command]
pub async fn due_follow_ups(
    state: State<'_, AppState>,
) -> Result<Vec<crate::db::follow_ups::FollowUp>> {
    state.db.call(|conn| crate::db::follow_ups::due(conn)).await
}

#[tauri::command]
pub async fn dismiss_follow_up(state: State<'_, AppState>, id: i64) -> Result<()> {
    state
        .db
        .call(move |conn| crate::db::follow_ups::dismiss(conn, id))
        .await
}

/// How long a sent message waits before it really goes out (fork addition).
const UNDO_SEND_SECS: i64 = 10;

/// Take back a message sent moments ago (fork addition). Returns the draft,
/// which was never touched, so the composer can reopen it; `too_late` once the
/// engine has it.
#[tauri::command]
pub async fn undo_send(app: AppHandle, state: State<'_, AppState>, op_id: i64) -> Result<i64> {
    let payload = state
        .db
        .call(move |conn| bodies::take_back(conn, op_id))
        .await?
        .ok_or_else(|| SkimError::other("too_late", "the message has already been sent"))?;
    let draft_id = payload["draftId"]
        .as_i64()
        .ok_or_else(|| SkimError::other("mail", "send op without a draft"))?;
    let _ = app.emit("send:undone", json!({ "opId": op_id, "draftId": draft_id }));
    let _ = app.emit("drafts:updated", json!({}));
    Ok(draft_id)
}

/// Letters that could not be sent, for the sidebar to offer again and the
/// composer to say what went wrong (fork addition).
#[tauri::command]
pub async fn unsent_drafts(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<drafts::Unsent>> {
    let mut found = state
        .db
        .read("unsent_drafts", |conn| drafts::unsent(conn))
        .await?;
    for letter in &mut found {
        let label = format!("compose-{}", letter.draft_id);
        letter.open = tauri::Manager::get_webview_window(&app, &label).is_some();
    }
    Ok(found)
}

/// How many letters of an account are in no folder: not sent, still trying to,
/// or not finished. They go with the account, and are in no export.
#[tauri::command]
pub async fn letters_in_no_folder(state: State<'_, AppState>, account_id: String) -> Result<usize> {
    state
        .db
        .read("letters_in_no_folder", move |conn| {
            drafts::in_no_folder(conn, &account_id)
        })
        .await
}

/// Have back a letter that is still trying to go out: from now on it is one
/// that was not sent, to be changed, sent again or thrown away. Returns its
/// draft.
#[tauri::command]
pub async fn stop_waiting(app: AppHandle, state: State<'_, AppState>, op_id: i64) -> Result<i64> {
    let draft_id = take_from_queue(&state, op_id).await?;
    let _ = app.emit("drafts:updated", json!({}));
    Ok(draft_id)
}

async fn take_from_queue(state: &AppState, op_id: i64) -> Result<i64> {
    use rusqlite::OptionalExtension;
    let too_late = || SkimError::other("too_late", "the message is being sent");
    let found: Option<(String, Option<String>)> = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT account_id, json_extract(payload, '$.messageId') FROM pending_ops
                 WHERE id = ?1 AND kind = 'send' AND json_valid(payload)",
                [op_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })
        .await?;
    let (account_id, message_id) = found.ok_or_else(too_late)?;
    // Not while the engine is at it, nor once the server has taken it.
    let turn = crate::mail::turn(&account_id);
    let _turn = tokio::time::timeout(std::time::Duration::from_secs(3), turn)
        .await
        .map_err(|_| SkimError::other("busy", "the engine is at it right now"))?;
    if message_id.is_some_and(|id| crate::mail::sent::is_out(&state.data_dir, &id)) {
        return Err(too_late());
    }
    state
        .db
        .call(move |conn| bodies::stop_waiting(conn, op_id))
        .await?
        .ok_or_else(too_late)
}

/// A draft is opened from the Drafts folder while it waits to go out: it waits
/// no longer. What is written in it from here on would otherwise be sent, half
/// done, the moment the server answers.
/// Returns the op that was to send it.
async fn hold_back(state: &AppState, draft_id: i64) -> Result<Option<i64>> {
    let waiting = state
        .db
        .call(move |conn| drafts::waiting_send(conn, draft_id))
        .await?;
    let Some(op_id) = waiting else {
        return Ok(None);
    };
    let undone = state
        .db
        .call(move |conn| bodies::take_back(conn, op_id))
        .await?;
    if undone.is_none() {
        take_from_queue(state, op_id).await?;
    }
    Ok(Some(op_id))
}

/// How many letters have been trying to go out for a while, and why they have
/// not, for the sidebar to say (fork addition).
#[tauri::command]
pub async fn waiting_sends(state: State<'_, AppState>) -> Result<bodies::Waiting> {
    state
        .db
        .read("waiting_sends", |conn| bodies::waiting_sends(conn))
        .await
}

#[tauri::command]
pub async fn open_compose_window(app: AppHandle, draft_id: i64) -> Result<()> {
    let label = format!("compose-{draft_id}");
    if let Some(existing) = tauri::Manager::get_webview_window(&app, &label) {
        let _ = existing.set_focus();
        return Ok(());
    }
    let window = tauri::WebviewWindowBuilder::new(
        &app,
        label,
        tauri::WebviewUrl::App(format!("index.html#/compose/{draft_id}").into()),
    )
    .title(crate::brand::NAME)
    .inner_size(720.0, 680.0)
    .min_inner_size(520.0, 420.0)
    .prevent_overflow()
    .decorations(false)
    // Let HTML5 dragover/drop reach the webview (for file attachments) instead
    // of Tauri intercepting native file drops. Window-move via
    // data-tauri-drag-region is unaffected.
    .disable_drag_drop_handler()
    .center()
    .build()
    .map_err(|e| SkimError::other("window", e.to_string()))?;
    // The sidebar offers the unfinished letters that are not open.
    let _ = app.emit("drafts:updated", json!({}));
    window.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                // It is still listed as open at this moment.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let _ = app.emit("drafts:updated", json!({}));
            });
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{new_draft, swap_sign_off, SignOff};

    fn text_only(signature: Option<&str>) -> SignOff {
        SignOff {
            text: signature.map(Into::into),
            image: None,
        }
    }

    fn reword_signature(body: &str, from: Option<&str>, to: Option<&str>) -> String {
        swap_sign_off(body, &text_only(from), &text_only(to)).0
    }

    fn reply_body(signature: Option<&str>, quoted: &str) -> String {
        format!("{}{quoted}", text_only(signature).block())
    }

    /// One message with a PDF on it, in a fresh database; the file lives in
    /// `dir`. Returns the message's id.
    fn message_with_a_file(conn: &mut rusqlite::Connection, dir: &std::path::Path) -> i64 {
        use crate::db::bodies::{set_body, StoredAttachment};
        use crate::db::models::NewMessage;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("po.pdf");
        std::fs::write(&path, b"%PDF-1").unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
             VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0)",
            [],
        )
        .unwrap();
        let folder_id = conn.last_insert_rowid();
        let message = crate::db::queries::insert_message(
            conn,
            &NewMessage {
                account_id: "a1".into(),
                folder_id,
                uid: 1,
                message_id: Some("<po@example.com>".into()),
                subject: Some("PO 4411".into()),
                from_name: Some("Buyer".into()),
                from_addr: Some("buyer@example.com".into()),
                date: 100,
                ..Default::default()
            },
        )
        .unwrap()
        .expect("stored")
        .0;
        set_body(
            conn,
            message,
            None,
            Some("see attached"),
            "see attached",
            &[StoredAttachment {
                filename: Some("PO 4411.pdf".into()),
                mime_type: Some("application/pdf".into()),
                size: 6,
                content_id: None,
                is_inline: false,
                cache_path: Some(path.to_string_lossy().into_owned()),
            }],
        )
        .unwrap();
        message
    }

    #[test]
    fn a_forward_starts_with_the_originals_files_and_a_reply_with_none() {
        use crate::db::draft_attachments;
        let dir = std::env::temp_dir().join(format!("skim-fwd-cmd-{}", std::process::id()));
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = message_with_a_file(conn, &dir);

            let forward = super::build_reply_draft(conn, message, "forward")?.expect("draft");
            assert_eq!(forward.subject, "Fwd: PO 4411");
            assert_eq!(forward.to, "");
            assert!(forward.body.contains("> see attached"));
            // What the send path will read off the draft.
            assert_eq!(
                draft_attachments::load_for_send(conn, forward.id)?,
                vec![(
                    "PO 4411.pdf".to_string(),
                    "application/pdf".to_string(),
                    b"%PDF-1".to_vec()
                )]
            );

            for mode in ["reply", "reply_all"] {
                let reply = super::build_reply_draft(conn, message, mode)?.expect("draft");
                assert_eq!(reply.to, "buyer@example.com");
                assert!(draft_attachments::list(conn, reply.id)?.is_empty());
            }

            assert!(super::build_reply_draft(conn, message + 1, "forward")?.is_none());

            // What could not come along is written down for the composer.
            use crate::db::drafts::{left_out, LeftOut};
            assert_eq!(left_out(conn, forward.id)?, None);
            std::fs::remove_file(dir.join("po.pdf")).unwrap();
            let forward = super::build_reply_draft(conn, message, "forward")?.expect("draft");
            let expected = LeftOut {
                original: false,
                files: vec!["PO 4411.pdf".into()],
            };
            assert_eq!(left_out(conn, forward.id)?, Some(expected));
            conn.execute_batch("DELETE FROM attachments; UPDATE messages SET body_state = 0")?;
            let forward = super::build_reply_draft(conn, message, "forward")?.expect("draft");
            assert!(left_out(conn, forward.id)?.expect("noted").original);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reply_is_signed_above_the_quote() {
        let quoted = "\n\nOn Fri, Bob <bob@x.com> wrote:\n> hi\n";
        assert_eq!(
            reply_body(Some("Jane"), quoted),
            "\n\n-- \nJane\n\nOn Fri, Bob <bob@x.com> wrote:\n> hi\n"
        );
        // The composer finds the quote by this anchor; the signature must not
        // sit between the two newlines and the "On ".
        assert!(reply_body(Some("Jane"), quoted).contains("\n\nOn "));
        // No signature leaves the reply exactly as it was before the feature.
        assert_eq!(reply_body(None, quoted), quoted);
    }

    #[test]
    fn the_signature_follows_the_mailbox() {
        let body = "Hi Bob\n\n-- \nJane, Acme";
        assert_eq!(
            reword_signature(body, Some("Jane, Acme"), Some("Jane at home")),
            "Hi Bob\n\n-- \nJane at home"
        );
    }

    #[test]
    fn a_mailbox_without_one_leaves_the_body_bare() {
        let body = "Hi Bob\n\n-- \nJane, Acme";
        assert_eq!(reword_signature(body, Some("Jane, Acme"), None), "Hi Bob");
        // …and moving the other way appends rather than replacing nothing.
        assert_eq!(
            reword_signature("Hi Bob", None, Some("Jane")),
            "Hi Bob\n\n-- \nJane"
        );
    }

    #[test]
    fn a_hand_edited_signature_is_left_alone() {
        // The user rewrote the block; it is theirs now, so the new mailbox's
        // signature is added rather than silently overwriting the edit.
        let body = "Hi Bob\n\n-- \nJane (mobile)";
        assert_eq!(
            reword_signature(body, Some("Jane, Acme"), Some("Jane at home")),
            "Hi Bob\n\n-- \nJane (mobile)\n\n-- \nJane at home"
        );
    }

    #[test]
    fn two_mailboxes_sharing_a_signature_change_nothing() {
        let body = "Hi Bob\n\n-- \nJane";
        assert_eq!(reword_signature(body, Some("Jane"), Some("Jane")), body);
        assert_eq!(reword_signature("Hi Bob", None, None), "Hi Bob");
    }

    #[test]
    fn only_the_trailing_block_is_replaced() {
        // A quoted "-- " earlier in the body must not be mistaken for the
        // sign-off being swapped.
        let body = "Look at this\n\n-- \nJane\n> some quote\n\n-- \nJane";
        assert_eq!(
            reword_signature(body, Some("Jane"), Some("Jo")),
            "Look at this\n\n-- \nJane\n> some quote\n\n-- \nJo"
        );
    }

    // ---- Replies and forwards that keep the original's formatting ----

    use crate::db::bodies::StoredAttachment;
    use crate::db::{draft_attachments, drafts};

    /// The smallest PNG there is: one transparent pixel.
    const PIXEL: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    /// A message the way Outlook writes one (the shape of its markup, written
    /// out by hand): Word's classes and `<o:p>` tags, a stylesheet in the
    /// head, a bordered table, the sender's logo as an inline part with an
    /// upper-case content id — and, added to it, everything a quote must not
    /// carry on: a tracking pixel, a script, a handler, a `javascript:` link,
    /// a picture that belongs to some other message.
    const OUTLOOK: &str = "<html xmlns:o=\"urn:schemas-microsoft-com:office:office\"><head>\
        <meta http-equiv=\"Content-Type\" content=\"text/html; charset=utf-8\">\
        <style><!-- p.MsoNormal{margin:0cm;font-size:11.0pt;font-family:\"Calibri\",sans-serif} --></style>\
        </head><body lang=\"EN-US\" link=\"#0563C1\" vlink=\"#954F72\"><div class=\"WordSection1\">\
        <p class=\"MsoNormal\"><span style='font-size:11.0pt;font-family:\"Calibri\",sans-serif'>Dear Alex,<o:p></o:p></span></p>\
        <p class=\"MsoNormal\" onclick=\"steal()\">Schedule <b>confirmed</b>, \
        <span style=\"color:#C00000\">ship by Friday</span>:<o:p></o:p></p>\
        <table class=\"MsoTableGrid\" border=\"1\" cellspacing=\"0\" cellpadding=\"0\" style=\"border-collapse:collapse;border:none\">\
        <tr><td width=\"120\" valign=\"top\" style=\"width:90.0pt;border:solid windowtext 1.0pt;background:#FFFF00;padding:0cm 5.4pt 0cm 5.4pt\">\
        <p class=\"MsoNormal\"><b>Item</b></p></td>\
        <td width=\"64\" valign=\"top\" style=\"width:48.0pt;border:solid windowtext 1.0pt;border-left:none;padding:0cm 5.4pt 0cm 5.4pt\">\
        <p class=\"MsoNormal\" align=\"right\" style=\"text-align:right\">1,200</p></td></tr></table>\
        <p class=\"MsoNormal\"><a href=\"https://example.com/po/4411\">PO 4411</a> \
        <a href=\"javascript:alert(1)\">click</a><o:p></o:p></p>\
        <p class=\"MsoNormal\"><img width=\"120\" height=\"40\" id=\"Picture_x0020_1\" \
        src=\"cid:image001.png@01DC7421.5A3B2C10\" alt=\"ASICS\"></p>\
        <img src=\"https://tracker.example/open.gif?m=42\" width=\"1\" height=\"1\">\
        <img src=\"cid:someone-elses@other.example\"><img src=\"cid:drawing.svg@01DC7421\">\
        <img src=\"cid:gone.png@01DC7421\"><img src=\"cid:huge.png@01DC7421\">\
        <script>alert(1)</script></div></body></html>";

    /// The plain-text part that came with it.
    const OUTLOOK_TEXT: &str =
        "Dear Alex,\r\nSchedule confirmed, ship by Friday:\r\nItem\t1,200\r\nPO 4411";

    /// An inbox with one message in it, sent by Kiya; the account signs as
    /// Alex. `files` are written to `dir`: `(name, content id, bytes)`.
    fn original(
        conn: &mut rusqlite::Connection,
        dir: &std::path::Path,
        html: Option<&str>,
        text: Option<&str>,
        files: &[(&str, Option<&str>, &[u8])],
    ) -> i64 {
        use crate::db::models::NewMessage;
        std::fs::create_dir_all(dir).unwrap();
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, signature, created_at)
             VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 'Alex', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
             VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0)",
            [],
        )
        .unwrap();
        let folder_id = conn.last_insert_rowid();
        let message = crate::db::queries::insert_message(
            conn,
            &NewMessage {
                account_id: "a1".into(),
                folder_id,
                uid: 1,
                message_id: Some("<po@asics.com>".into()),
                subject: Some("Schedule".into()),
                from_name: Some("Kiya".into()),
                from_addr: Some("kiya@asics.com".into()),
                date: 1_797_930_840,
                ..Default::default()
            },
        )
        .unwrap()
        .expect("stored")
        .0;
        if html.is_none() && text.is_none() && files.is_empty() {
            return message; // never fetched
        }
        let attachments: Vec<StoredAttachment> = files
            .iter()
            .enumerate()
            .map(|(i, (name, content_id, bytes))| {
                let path = dir.join(format!("{i}-{name}"));
                if !bytes.is_empty() {
                    std::fs::write(&path, bytes).unwrap();
                }
                StoredAttachment {
                    filename: Some((*name).into()),
                    mime_type: Some(
                        if name.ends_with(".pdf") {
                            "application/pdf"
                        } else {
                            "image/png"
                        }
                        .into(),
                    ),
                    size: bytes.len() as i64,
                    content_id: content_id.map(Into::into),
                    is_inline: content_id.is_some(),
                    cache_path: Some(path.to_string_lossy().into_owned()),
                }
            })
            .collect();
        crate::db::bodies::set_body(conn, message, html, text, "snippet", &attachments).unwrap();
        message
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("skim-quote-{name}-{}", std::process::id()))
    }

    /// What the files of the Outlook message are: the logo its HTML shows
    /// (content id in upper case, as Outlook writes them), a PDF, an SVG
    /// that calls itself a PNG, an image that is no longer in the cache.
    fn outlook_files() -> Vec<(&'static str, Option<&'static str>, &'static [u8])> {
        vec![
            (
                "image001.png",
                Some("image001.png@01DC7421.5A3B2C10"),
                PIXEL,
            ),
            ("PO 4411.pdf", None, b"%PDF-1"),
            (
                "drawing.png",
                Some("drawing.svg@01DC7421"),
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
            ),
            ("gone.png", Some("gone.png@01DC7421"), b""),
        ]
    }

    const HEAD: &str = "On 2026-12-22 17:14 +08:00, Kiya <kiya@asics.com> wrote:";
    /// The original as a reply has always quoted it.
    const CLASSIC: &str = "\n\nOn 2026-12-22 17:14 +08:00, Kiya <kiya@asics.com> wrote:\n\
        > Dear Alex,\n> Schedule confirmed, ship by Friday:\n> Item\t1,200\n> PO 4411\n";
    const SIGNED: &str = "\n\n-- \nAlex";

    fn is_our_content_id(id: &str) -> bool {
        id.strip_suffix("@skim.local").is_some_and(|hex| {
            hex.len() == 32
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    }

    #[test]
    fn an_answer_to_ones_own_letter_goes_where_the_letter_went() {
        let dir = scratch("own");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(conn, &dir, None, Some("Hello"), &[]);
            let answers = |to: &str, cc: &str| {
                let list = |all: &str| {
                    let all = all.split_whitespace();
                    let all: Vec<_> = all
                        .map(|addr| serde_json::json!({ "name": null, "addr": addr }))
                        .collect();
                    serde_json::Value::from(all).to_string()
                };
                conn.execute(
                    "UPDATE messages SET from_addr = 'Me@example.com', to_addrs = ?1, cc_addrs = ?2",
                    [list(to), list(cc)],
                )
                .unwrap();
                ["reply", "reply_all"].map(|mode| {
                    let draft = super::build_reply_draft(conn, message, mode).unwrap();
                    let draft = draft.expect("draft");
                    format!("{} | {}", draft.to, draft.cc)
                })
            };
            assert_eq!(
                answers("plant@pci.co.id", "boss@pci.co.id"),
                ["plant@pci.co.id | ", "plant@pci.co.id | boss@pci.co.id"]
            );
            // Each address once, and the one to do something before the copy.
            assert_eq!(
                answers("a@x.com me@example.com b@x.com", "A@x.com c@x.com"),
                ["a@x.com, b@x.com | ", "a@x.com, b@x.com | c@x.com"]
            );
            // A note to oneself, and one that went to others as a copy only.
            assert_eq!(answers("me@example.com", "")[0], "Me@example.com | ");
            assert_eq!(answers("", "c@x.com")[1], "c@x.com | ");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_goes_to_the_address_the_sender_asked_for() {
        let dir = scratch("reply-to");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(conn, &dir, None, Some("Hello"), &[]);
            conn.execute(
                r#"UPDATE messages SET reply_to_addr = 'orders@asics.com',
                     to_addrs = '[{"name":null,"addr":"me@example.com"}]',
                     cc_addrs = '[{"name":null,"addr":"ann@example.com"}]'"#,
                [],
            )?;
            for (mode, to, cc) in [
                ("reply", "orders@asics.com", ""),
                ("reply_all", "orders@asics.com", "ann@example.com"),
                ("forward", "", ""),
            ] {
                let draft = super::build_reply_draft(conn, message, mode)?.expect("draft");
                assert_eq!((draft.to.as_str(), draft.cc.as_str()), (to, cc), "{mode}");
                let stored = crate::db::drafts::get(conn, draft.id)?.expect("stored");
                assert_eq!(stored.cc, cc);
                // The quote still says who wrote it.
                assert!(
                    draft.body.contains("Kiya <kiya@asics.com> wrote:"),
                    "{}",
                    draft.body
                );
            }
            let thread: i64 = conn.query_row("SELECT thread_id FROM messages", [], |r| r.get(0))?;
            let shown = |conn: &rusqlite::Connection| {
                let thread = crate::db::bodies::get_thread(conn, thread, Default::default())
                    .unwrap()
                    .unwrap();
                thread.messages[0].reply_to.clone()
            };
            assert_eq!(shown(conn).as_deref(), Some("orders@asics.com"));
            conn.execute("UPDATE messages SET reply_to_addr = 'Kiya@asics.com'", [])?;
            assert_eq!(
                shown(conn),
                None,
                "nothing to say when it is the sender's own"
            );
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reply_to_an_html_message_quotes_it_with_its_formatting() {
        let dir = scratch("reply");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let mut files = outlook_files();
            // A picture over the limit a hand-picked file gets: a PNG header
            // on a file one byte too long.
            let huge = dir.join("huge.png");
            std::fs::create_dir_all(&dir).unwrap();
            let message = original(conn, &dir, Some(OUTLOOK), Some(OUTLOOK_TEXT), &files);
            {
                use std::io::Write;
                let mut f = std::fs::File::create(&huge).unwrap();
                f.write_all(PIXEL).unwrap();
                f.set_len(super::MAX_ATTACHMENT_BYTES as u64 + 1).unwrap();
            }
            conn.execute(
                "INSERT INTO attachments (message_id, part_id, filename, mime_type, size, content_id, is_inline, cache_path)
                 VALUES (?1, '', 'huge.png', 'image/png', 0, 'huge.png@01DC7421', 1, ?2)",
                rusqlite::params![message, huge.to_string_lossy()],
            )?;
            files.clear();

            for mode in ["reply", "reply_all"] {
                let draft = super::build_reply_draft(conn, message, mode)?.expect("draft");
                assert_eq!(draft.to, "kiya@asics.com");
                assert_eq!(draft.subject, "Re: Schedule");
                // The body is the signature alone: no quote in what is typed.
                assert_eq!(draft.body, SIGNED);
                assert!(!draft.body.contains('>') && !draft.body.contains("wrote:"));
                assert_eq!(draft.body_html, None);
                assert_eq!(
                    draft.quote,
                    Some(drafts::QuoteState { on: true, head: HEAD.into() })
                );

                let quote = drafts::quote(conn, draft.id)?.expect("a quote");
                assert_eq!(quote.head, HEAD);
                assert_eq!(quote.text, CLASSIC);
                assert!(quote.on);

                // Formatting and the table, as the reading pane shows them.
                for kept in [
                    "<span style=\"font-size:11.0pt;font-family:&quot;Calibri&quot;,sans-serif\">Dear Alex,</span>",
                    "Schedule <b>confirmed</b>, <span style=\"color:#C00000\">ship by Friday</span>:",
                    "<table border=\"1\" cellspacing=\"0\" cellpadding=\"0\" style=\"border-collapse:collapse;border:none\">",
                    "<td width=\"120\" valign=\"top\" style=\"width:90.0pt;border:solid windowtext 1.0pt;background:#FFFF00;padding:0cm 5.4pt 0cm 5.4pt\">",
                    "<a href=\"https://example.com/po/4411\" rel=\"noopener noreferrer\">PO 4411</a>",
                ] {
                    assert!(quote.html.contains(kept), "{kept} in {}", quote.html);
                }
                // The logo came along under an id made here, and the HTML
                // points at that id — not at the sender's.
                let images = draft_attachments::load_inline(conn, draft.id)?;
                assert_eq!(images.len(), 1, "{:?}", images.iter().map(|i| &i.content_id).collect::<Vec<_>>());
                let logo = &images[0];
                assert!(is_our_content_id(&logo.content_id), "{}", logo.content_id);
                assert_eq!(logo.mime_type, "image/png");
                assert_eq!(logo.filename, "image1.png");
                assert_eq!(logo.data, PIXEL);
                assert!(
                    quote.html.contains(&format!(
                        "<img width=\"120\" height=\"40\" src=\"cid:{}\" alt=\"ASICS\">",
                        logo.content_id
                    )),
                    "{}",
                    quote.html
                );
                assert_eq!(quote.html.matches("<img").count(), 1, "{}", quote.html);
                // Gone: where it phoned home, what could run, what was not
                // this message's own, what was not a picture, what was lost
                // or too large — and the sender's content ids themselves.
                let lower = quote.html.to_lowercase();
                for gone in [
                    "tracker.example", "open.gif", "<script", "alert(", "onclick", "steal",
                    "javascript:", "someone-elses", "drawing.svg", "gone.png", "huge.png",
                    "image001", "01dc7421", "msonormal", "wordsection", "<style", "<o:p",
                    "picture_x0020_1", "data:",
                ] {
                    assert!(!lower.contains(gone), "{gone} in {}", quote.html);
                }
                // A reply carries no files; the logo is not a chip.
                assert!(draft_attachments::list(conn, draft.id)?.is_empty());
                assert!(draft_attachments::load_for_send(conn, draft.id)?.is_empty());
            }
            // Two replies to one message: each has its own copy of the logo.
            let ids: Vec<String> = conn
                .prepare("SELECT content_id FROM draft_attachments ORDER BY id")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            assert_eq!(ids.len(), 2);
            assert_ne!(ids[0], ids[1]);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forward_keeps_the_files_and_the_quotes_pictures_apart() {
        let dir = scratch("forward");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(
                conn,
                &dir,
                Some(OUTLOOK),
                Some(OUTLOOK_TEXT),
                &outlook_files(),
            );
            let draft = super::build_reply_draft(conn, message, "forward")?.expect("draft");
            assert_eq!(draft.subject, "Fwd: Schedule");
            assert_eq!(draft.to, "");
            assert_eq!(draft.body, SIGNED);
            assert!(draft.quote.is_some());

            // The chips, and the attachment part of a send: the PDF, and the
            // drawing the quote cannot show. What is gone is named.
            let chips = draft_attachments::list(conn, draft.id)?;
            assert_eq!(chips.len(), 2);
            assert_eq!(chips[1].filename, "drawing.png");
            let left_out = drafts::left_out(conn, draft.id)?.expect("noted");
            assert_eq!(left_out.files, ["gone.png"]);
            draft_attachments::remove(conn, chips[1].id)?;
            assert_eq!(chips[0].filename, "PO 4411.pdf");
            assert_eq!(chips[0].content_id, None);
            assert_eq!(
                draft_attachments::load_for_send(conn, draft.id)?,
                vec![(
                    "PO 4411.pdf".to_string(),
                    "application/pdf".to_string(),
                    b"%PDF-1".to_vec()
                )]
            );
            // The pictures that travel with the quote: the logo alone.
            let images = draft_attachments::load_inline(conn, draft.id)?;
            assert_eq!(images.len(), 1);
            assert_eq!(images[0].data, PIXEL);
            assert!(is_our_content_id(&images[0].content_id));
            assert!(drafts::quote(conn, draft.id)?
                .unwrap()
                .html
                .contains(&format!("cid:{}", images[0].content_id)));
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_original_that_cannot_be_quoted_with_its_formatting_is_quoted_as_text() {
        let over_a_megabyte = format!("<p>{}</p>", "word ".repeat(220_000));
        let too_deep = "<div>".repeat(4000) + "deep";
        let cases: [(&str, Option<&str>); 6] = [
            ("no HTML part", None),
            ("an empty HTML part", Some("  \r\n ")),
            (
                "nothing to see once cleaned",
                Some("<script>alert(1)</script><img src=\"https://tracker.example/p.gif\">"),
            ),
            ("over a megabyte", Some(&over_a_megabyte)),
            ("too costly to parse", Some(&too_deep)),
            (
                "a picture that is not the message's own",
                Some("<img src=\"cid:someone-elses\">"),
            ),
        ];
        for (why, html) in cases {
            let dir = scratch("fallback");
            let db = crate::db::Db::open_in_memory().unwrap();
            db.with(|conn| {
                let message = original(conn, &dir, html, Some(OUTLOOK_TEXT), &outlook_files());
                // None of these texts shows the original's two pictures, so
                // they are files like the third and a forward takes them too.
                for (mode, files) in [("reply", 0), ("reply_all", 0), ("forward", 3)] {
                    let draft = super::build_reply_draft(conn, message, mode)?.expect("draft");
                    // Exactly the reply of before: signature, then the quote,
                    // in the body, as text.
                    assert_eq!(draft.body, format!("{SIGNED}{CLASSIC}"), "{why}, {mode}");
                    assert_eq!(draft.body_html, None, "{why}");
                    assert_eq!(draft.quote, None, "{why}");
                    assert_eq!(drafts::quote(conn, draft.id)?, None, "{why}");
                    assert!(draft_attachments::inline_ids(conn, draft.id)?.is_empty(), "{why}");
                    assert_eq!(draft_attachments::list(conn, draft.id)?.len(), files, "{why}, {mode}");
                    let stored: (Option<String>, Option<String>, Option<String>, i64) = conn.query_row(
                        "SELECT quote_html, quote_text, quote_head, quote_on FROM drafts WHERE id = ?1",
                        [draft.id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )?;
                    assert_eq!(stored, (None, None, None, 1), "{why}");
                }
                Ok(())
            })
            .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }

        // A body that could not be fetched (offline): the head line, nothing
        // under it — what it always was.
        let dir = scratch("unfetched");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(conn, &dir, None, None, &[]);
            let draft = super::build_reply_draft(conn, message, "reply")?.expect("draft");
            assert_eq!(
                draft.body,
                format!("{SIGNED}\n\nOn 2026-12-22 17:14 +08:00, Kiya <kiya@asics.com> wrote:\n")
            );
            assert_eq!(draft.quote, None);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_composer_is_shown_the_quote_through_the_drafts_own_image_address() {
        let dir = scratch("display");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(
                conn,
                &dir,
                Some(OUTLOOK),
                Some(OUTLOOK_TEXT),
                &outlook_files(),
            );
            let draft = super::build_reply_draft(conn, message, "reply")?.expect("draft");
            let logo = draft_attachments::inline_ids(conn, draft.id)?.remove(0);
            let shown = super::draft_quote_for_display(conn, draft.id)?.expect("a quote to show");
            assert!(
                shown.contains(&format!(
                    "src=\"http://skim-cid.localhost/draft/{}/{}\"",
                    draft.id,
                    logo.replace('@', "%40")
                )),
                "{shown}"
            );
            assert!(!shown.contains("cid:"), "{shown}");
            assert!(
                shown.contains("<b>confirmed</b>") && shown.contains("<table"),
                "{shown}"
            );
            // That address serves this draft's image and no other draft's.
            assert!(draft_attachments::inline_image(conn, draft.id, &logo)?.is_some());
            assert!(draft_attachments::inline_image(conn, draft.id + 1, &logo)?.is_none());

            // Switched off it is still there to be shown again.
            drafts::set_quote_on(conn, draft.id, false)?;
            assert_eq!(
                super::draft_quote_for_display(conn, draft.id)?.as_deref(),
                Some(shown.as_str())
            );
            // A draft that quotes nothing has nothing to show.
            let fresh = drafts::create(conn, "a1", "new", None, "", "", "")?;
            assert_eq!(super::draft_quote_for_display(conn, fresh.id)?, None);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_quote_made_into_text_is_the_reply_as_it_always_was() {
        let dir = scratch("as-text");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(
                conn,
                &dir,
                Some(OUTLOOK),
                Some(OUTLOOK_TEXT),
                &outlook_files(),
            );
            let draft = super::build_reply_draft(conn, message, "forward")?.expect("draft");
            assert_eq!(draft_attachments::inline_ids(conn, draft.id)?.len(), 1);

            let added = drafts::quote_to_text(conn, draft.id, crate::mail::sanitize::text_as_html)?;
            assert_eq!(added.as_deref(), Some(CLASSIC));
            let after = drafts::get(conn, draft.id)?.unwrap();
            // Untouched, it is byte for byte the draft the text path makes.
            assert_eq!(after.body, format!("{SIGNED}{CLASSIC}"));
            assert_eq!(after.body_html, None);
            assert_eq!(after.quote, None);
            assert_eq!(drafts::quote(conn, draft.id)?, None);
            assert_eq!(super::draft_quote_for_display(conn, draft.id)?, None);
            // The quote's logo left with it; the forwarded file did not.
            assert!(draft_attachments::inline_ids(conn, draft.id)?.is_empty());
            assert_eq!(draft_attachments::list(conn, draft.id)?.len(), 2);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The whole way: a reply is made, typed into, switched off and on, sent
    /// — and read back by this app's own parser and cleaner, which is how
    /// the Sent copy and the other side's Shiba Mail will show it.
    #[test]
    fn a_reply_that_is_built_and_sent_reads_back_as_a_quoted_original() {
        use crate::mail::smtp;
        let dir = scratch("sent");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(conn, &dir, Some(OUTLOOK), Some(OUTLOOK_TEXT), &outlook_files());
            let mut draft = super::build_reply_draft(conn, message, "reply")?.expect("draft");
            // The composer saves what was typed; it knows nothing of the quote.
            draft.body = format!("Noted, will ship Friday.{SIGNED}");
            draft.quote = None;
            drafts::update(conn, &draft)?;

            let account = crate::db::accounts::list(conn)?.remove(0);
            let send = |conn: &rusqlite::Connection| -> rusqlite::Result<Vec<u8>> {
                let draft = drafts::get(conn, draft.id)?.unwrap();
                let refs = smtp::OutgoingRefs {
                    quote: drafts::quote(conn, draft.id)?,
                    ..Default::default()
                };
                Ok(smtp::build_message(
                    &account,
                    &draft,
                    &refs,
                    &draft_attachments::load_for_send(conn, draft.id)?,
                    &draft_attachments::load_inline(conn, draft.id)?,
                    None,
                    false,
                )
                .unwrap())
            };

            let raw = send(conn)?;
            let ours = crate::mail::parse::parse_body(&raw);
            assert_eq!(
                ours.text.as_deref().map(|t| t.replace("\r\n", "\n")).as_deref().map(str::trim_end),
                Some(format!("Noted, will ship Friday.{SIGNED}{CLASSIC}").trim_end())
            );
            let logo = draft_attachments::inline_ids(conn, draft.id)?.remove(0);
            let kinds: Vec<(Option<&str>, bool)> = ours
                .attachments
                .iter()
                .map(|a| (a.content_id.as_deref(), a.is_inline))
                .collect();
            assert_eq!(kinds, vec![(Some(logo.as_str()), true)]);
            let shown = crate::mail::sanitize::sanitize_email_html(ours.html.as_deref().unwrap(), 9, false);
            assert_eq!(shown.blocked_images, 0, "nothing in it loads from the web");
            let (own, quoted) = shown.html.split_once("<blockquote").expect("a quote block");
            assert!(own.contains("Noted, will ship Friday.<br><br>-- <br>Alex"), "{own}");
            assert!(own.contains("On 2026-12-22 17:14 +08:00, Kiya &lt;kiya@asics.com&gt; wrote:"), "{own}");
            for kept in [
                "Schedule <b>confirmed</b>",
                "<span style=\"color:#C00000\">ship by Friday</span>",
                "<table border=\"1\" cellspacing=\"0\" cellpadding=\"0\"",
                "background:#FFFF00",
                &format!("http://skim-cid.localhost/9/{}", logo.replace('@', "%40")),
            ] {
                assert!(quoted.contains(kept), "{kept} in {quoted}");
            }
            assert_eq!(
                crate::mail::sanitize::outside_blockquotes(&shown.html),
                "Noted, will ship Friday.-- AlexOn 2026-12-22 17:14 +08:00, Kiya &lt;kiya@asics.com&gt; wrote:"
            );
            let all = String::from_utf8_lossy(&raw).to_lowercase();
            for never in ["tracker.example", "image001", "01dc7421", "steal", "javascript"] {
                assert!(!all.contains(never), "{never}");
            }

            // What rides on a draft keeps working on one with a quote: the
            // read receipt, the reply reminder, taking a send back.
            crate::db::receipts::set_draft_receipt(conn, draft.id, true)?;
            assert!(crate::db::receipts::draft_receipt(conn, draft.id)?);
            crate::db::follow_ups::set_draft_reminder(conn, draft.id, Some(3))?;
            // (As it is recorded for a message that went out under an id.)
            let with_id = smtp::build_message(
                &account,
                &drafts::get(conn, draft.id)?.unwrap(),
                &smtp::OutgoingRefs {
                    quote: drafts::quote(conn, draft.id)?,
                    ..Default::default()
                },
                &[],
                &draft_attachments::load_inline(conn, draft.id)?,
                Some("reply-1@example.com"),
                false,
            )
            .unwrap();
            crate::db::follow_ups::record_sent(
                conn,
                "a1",
                draft.id,
                &with_id,
                "Re: Schedule",
                "kiya@asics.com",
            )?;
            conn.execute("UPDATE follow_ups SET due_at = unixepoch() - 1", [])?;
            assert_eq!(crate::db::follow_ups::due(conn)?.len(), 1);
            let held = crate::db::bodies::enqueue_held_op(
                conn,
                "a1",
                "send",
                &serde_json::json!({ "draftId": draft.id }),
                10,
            )?;
            let undone = crate::db::bodies::take_back(conn, held)?.expect("still held");
            assert_eq!(undone["draftId"].as_i64(), Some(draft.id));
            let reopened = drafts::get(conn, draft.id)?.expect("the draft is untouched");
            assert_eq!(
                reopened.quote,
                Some(drafts::QuoteState { on: true, head: HEAD.into() })
            );
            assert_eq!(send(conn)?.len(), raw.len(), "and sends the same message again");

            // "Don't include original": a plain message, as if never quoted.
            drafts::set_quote_on(conn, draft.id, false)?;
            let raw = send(conn)?;
            let text = String::from_utf8_lossy(&raw);
            assert!(!text.contains("multipart/") && !text.contains("text/html"), "{text}");
            assert!(!text.contains("wrote:") && !text.contains(&logo), "{text}");
            assert!(text.ends_with("Noted, will ship Friday.\r\n\r\n-- \r\nAlex"), "{text}");
            // And back.
            drafts::set_quote_on(conn, draft.id, true)?;
            assert!(String::from_utf8_lossy(&send(conn)?).contains("multipart/related"));

            // Made into text: plain again, the quote now part of the body.
            drafts::quote_to_text(conn, draft.id, crate::mail::sanitize::text_as_html)?;
            let raw = send(conn)?;
            let text = String::from_utf8_lossy(&raw);
            assert!(!text.contains("multipart/") && !text.contains("text/html"), "{text}");
            assert!(text.contains("wrote:\r\n> Dear Alex,\r\n"), "{text}");
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- A picture under the signature ----

    fn set_logo(conn: &rusqlite::Connection, account_id: &str) {
        crate::db::accounts::set_signature_image(conn, account_id, "image/png", PIXEL).unwrap();
    }

    fn add_account(conn: &rusqlite::Connection, id: &str, signature: Option<&str>) {
        conn.execute(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, signature, created_at)
             VALUES (?1, ?1 || '@example.com', 'custom', 'i', 's', ?2, 0)",
            rusqlite::params![id, signature],
        )
        .unwrap();
    }

    /// The one signature picture staged on a draft.
    fn logo_of(conn: &rusqlite::Connection, draft_id: i64) -> String {
        let ids: Vec<String> = draft_attachments::inline_ids(conn, draft_id)
            .unwrap()
            .into_iter()
            .filter(|id| id.starts_with("sig-"))
            .collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let id = ids[0].clone();
        assert!(is_our_content_id(id.strip_prefix("sig-").unwrap()), "{id}");
        id
    }

    #[test]
    fn a_new_message_starts_with_the_picture_under_the_signature() {
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            add_account(conn, "a1", Some("Alex <PCI>\nIT"));
            add_account(conn, "a2", None);

            // Without a picture: the plain draft it always was.
            let plain = new_draft(conn, "a1")?;
            assert_eq!(plain.body, "\n\n-- \nAlex <PCI>\nIT");
            assert_eq!(plain.body_html, None);
            let bare = new_draft(conn, "a2")?;
            assert_eq!((bare.body.as_str(), bare.body_html), ("", None));

            set_logo(conn, "a1");
            set_logo(conn, "a2");
            let signed = new_draft(conn, "a1")?;
            let logo = logo_of(conn, signed.id);
            assert_eq!(signed.body, "\n\n-- \nAlex <PCI>\nIT\n");
            assert_eq!(
                signed.body_html,
                Some(format!(
                    "<br><br>-- <br>Alex &lt;PCI&gt;<br>IT<br><img src=\"cid:{logo}\" alt=\"\">"
                ))
            );
            // Stored as returned, and never listed as an attached file.
            let stored = drafts::get(conn, signed.id)?.unwrap();
            assert_eq!(stored.body_html, signed.body_html);
            assert!(draft_attachments::list(conn, signed.id)?.is_empty());

            // A picture alone is a signature too.
            let bare = new_draft(conn, "a2")?;
            let logo = logo_of(conn, bare.id);
            assert_eq!(bare.body, "\n\n-- \n");
            assert_eq!(
                bare.body_html,
                Some(format!("<br><br>-- <br><img src=\"cid:{logo}\" alt=\"\">"))
            );

            // Taken away again, the next draft is plain; the one being
            // written keeps the picture it has.
            crate::db::accounts::clear_signature_image(conn, "a1")?;
            assert_eq!(new_draft(conn, "a1")?.body_html, None);
            assert_eq!(draft_attachments::load_inline(conn, signed.id)?.len(), 1);

            // And it goes with its account.
            crate::db::accounts::delete(conn, "a2")?;
            assert_eq!(crate::db::accounts::signature_image(conn, "a2")?, None);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_reply_has_the_picture_over_the_original() {
        let dir = scratch("logo-reply");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(conn, &dir, None, Some("one\r\ntwo < three"), &[]);
            set_logo(conn, "a1");
            // Quoted as text: signature, picture, then the quote, in both versions.
            let draft = super::build_reply_draft(conn, message, "reply")?.expect("draft");
            let logo = logo_of(conn, draft.id);
            let quoted =
                "\n\nOn 2026-12-22 17:14 +08:00, Kiya <kiya@asics.com> wrote:\n> one\n> two < three\n";
            assert_eq!(draft.body, format!("\n\n-- \nAlex\n{quoted}"));
            assert_eq!(
                draft.body_html,
                Some(format!(
                    "<br><br>-- <br>Alex<br><img src=\"cid:{logo}\" alt=\"\">{}",
                    crate::mail::sanitize::text_as_html(quoted)
                ))
            );
            assert!(draft.quote.is_none());
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_signed_reply_is_sent_with_its_picture_and_the_originals() {
        use crate::mail::smtp;
        let dir = scratch("logo-sent");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(
                conn,
                &dir,
                Some(OUTLOOK),
                Some(OUTLOOK_TEXT),
                &outlook_files(),
            );
            set_logo(conn, "a1");
            let draft = super::build_reply_draft(conn, message, "reply")?.expect("draft");
            let logo = logo_of(conn, draft.id);
            assert!(draft.quote.is_some());
            assert_eq!(
                draft.body, "\n\n-- \nAlex\n",
                "the original is not in the body"
            );

            let account = crate::db::accounts::list(conn)?.remove(0);
            let send = |quoting: bool| {
                drafts::set_quote_on(conn, draft.id, quoting).unwrap();
                let refs = smtp::OutgoingRefs {
                    quote: drafts::quote(conn, draft.id).unwrap(),
                    ..Default::default()
                };
                let raw = smtp::build_message(
                    &account,
                    &drafts::get(conn, draft.id).unwrap().unwrap(),
                    &refs,
                    &draft_attachments::load_for_send(conn, draft.id).unwrap(),
                    &draft_attachments::load_inline(conn, draft.id).unwrap(),
                    None,
                    false,
                )
                .unwrap();
                crate::mail::parse::parse_body(&raw)
            };
            let ids = |mail: &crate::mail::parse::ParsedBody| -> Vec<String> {
                assert!(mail.attachments.iter().all(|a| a.is_inline), "no paperclip");
                mail.attachments
                    .iter()
                    .filter_map(|a| a.content_id.clone())
                    .collect()
            };

            let with = send(true);
            let shown = ids(&with);
            assert_eq!(shown.len(), 2, "our logo and the sender's: {shown:?}");
            let html = with.html.unwrap();
            let (own, quoted) = html.split_once("<blockquote").expect("a quote");
            assert!(own.contains(&format!("cid:{logo}")) && !quoted.contains(&logo));

            // Without the original only our own picture goes.
            assert_eq!(ids(&send(false)), vec![logo]);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_picture_follows_the_mailbox() {
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            add_account(conn, "logo", Some("Alex"));
            add_account(conn, "text", Some("小龍 🏭"));
            add_account(conn, "both", Some("小龍 🏭"));
            add_account(conn, "only", None);
            for id in ["logo", "both", "only"] {
                set_logo(conn, id);
            }
            let draft = new_draft(conn, "logo")?;
            let go = |to: &str, body: &str| {
                let moved = super::move_draft(conn, draft.id, to, body)
                    .unwrap()
                    .unwrap();
                assert_eq!(moved.draft.account_id, to);
                (moved.draft.body, moved.signature_image.map(|i| i.at))
            };
            // Counted as JavaScript counts: the factory is two.
            assert_eq!(
                go("both", "Hi 🏭\n\n-- \nAlex\nPS"),
                ("Hi 🏭\n\n-- \n小龍 🏭\nPS".into(), Some(17))
            );
            // To the same words without a picture, and back.
            assert_eq!(
                go("text", "Hi\n\n-- \n小龍 🏭\n"),
                ("Hi\n\n-- \n小龍 🏭".into(), None)
            );
            assert_eq!(
                go("both", "Hi\n\n-- \n小龍 🏭"),
                ("Hi\n\n-- \n小龍 🏭\n".into(), Some(14))
            );
            // The picture deleted by hand took its line end with it: the
            // text is still the untouched signature.
            assert_eq!(
                go("only", "Hi\n\n-- \n小龍 🏭"),
                ("Hi\n\n-- \n".into(), Some(8))
            );
            assert_eq!(
                go("logo", "Hi\n\n-- "),
                ("Hi\n\n-- \nAlex\n".into(), Some(13))
            );
            // Every id handed out names a picture staged on the draft.
            let staged = draft_attachments::inline_ids(conn, draft.id)?;
            let last = super::move_draft(conn, draft.id, "only", "x")?.unwrap();
            let id = last.signature_image.unwrap().content_id;
            assert!(!staged.contains(&id));
            assert!(draft_attachments::inline_image(conn, draft.id, &id)?.is_some());

            // As the composer receives it: a draft, and the picture beside it.
            let told =
                serde_json::to_value(super::move_draft(conn, draft.id, "text", "x")?).unwrap();
            assert_eq!(told["accountId"], "text");
            assert!(told["signatureImage"].is_null());
            Ok(())
        })
        .unwrap();
    }

    /// letters from an imported archive.
    #[test]
    fn an_answer_from_an_archive_is_not_to_oneself() {
        let dir = scratch("arc-own");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(conn, &dir, None, Some("Hello"), &[]);
            conn.execute_batch(
                r#"INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                     VALUES ('real', 'me@pci.co.id', 'pop3', 'h', 'h', 0);
                   UPDATE accounts SET provider = 'local', email = 'old.pst' WHERE id = 'a1';
                   UPDATE messages SET from_addr = 'me@pci.co.id',
                     to_addrs = '[{"name":null,"addr":"plant@x.com"}]', cc_addrs = '[]';"#,
            )?;
            let to = |mode: &str| super::build_reply_draft(conn, message, mode).unwrap().unwrap().to;
            let own = [to("reply"), to("reply_all")];
            conn.execute_batch(
                r#"UPDATE messages SET from_addr = 'boss@x.com',
                     to_addrs = '[{"name":null,"addr":"me@pci.co.id"},{"name":null,"addr":"plant@x.com"}]'"#,
            )?;
            let all = super::build_reply_draft(conn, message, "reply_all")?.unwrap().to;
            assert_eq!((own, all.as_str()),
                (["plant@x.com".to_string(), "plant@x.com".to_string()], "boss@x.com, plant@x.com"));
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// a letter closed offline on an IMAP account.
    #[test]
    fn a_draft_put_away_offline_can_be_found_before_the_server_is_back() {
        use crate::db::{bodies, drafts};
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@x.com', 'custom', 'h', 'h', 0)",
            )?;
            let d = drafts::create(conn, "a", "new", None, "ann@x.com", "Price", "Hi")?;
            drafts::set_edited(conn, d.id)?;
            drafts::ensure_imap_message_id(conn, d.id, "skim-1@skim.local")?;
            bodies::enqueue_op(
                conn,
                "a",
                "save_draft",
                &serde_json::json!({"draftId": d.id}),
            )?;
            // Not while it is only on its way.
            assert!(drafts::unsent(conn)?.is_empty());
            conn.execute("UPDATE pending_ops SET created_at = created_at - 60", [])?;
            assert!(
                drafts::live_copy(conn, d.id)?.is_some() || !drafts::unsent(conn)?.is_empty(),
                "in no folder and not offered"
            );
            Ok(())
        })
        .unwrap();
    }

    /// accepted, then declined; the first try of the first was broken off.
    #[test]
    fn the_last_answer_to_an_invitation_goes_last() {
        use crate::db::bodies;
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@x.com', 'custom', 'h', 'h', 0)",
            )?;
            bodies::enqueue_op(
                conn,
                "a",
                "rsvp",
                &serde_json::json!({"s":"accepted","eventUid":"u"}),
            )?;
            let first = bodies::next_op(conn, "a", false, false)?.unwrap();
            bodies::count_failure(conn, first.0)?;
            bodies::enqueue_op(
                conn,
                "a",
                "rsvp",
                &serde_json::json!({"s":"x","eventUid":"v"}),
            )?;
            bodies::forget_rsvp(conn, "a", "u")?;
            bodies::enqueue_op(
                conn,
                "a",
                "rsvp",
                &serde_json::json!({"s":"declined","eventUid":"u"}),
            )?;
            let left: String = conn.query_row(
                "SELECT group_concat(json_extract(payload, '$.s')) FROM pending_ops",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(left, "x,declined");
            Ok(())
        })
        .unwrap();
    }

    /// A picture of the original that a forward cannot take into the
    /// text is attached, or at least named as left out.
    #[test]
    fn a_forward_says_which_pictures_it_lost() {
        let bmp: &[u8] = b"BM6\0\0\0\0\0\0\0rest";
        let big = format!(
            "<p>drawing</p><img src=\"cid:a@x\">{}",
            "<p>0123456789</p>".repeat(70_000)
        );
        let mut silent = Vec::new();
        for (name, html, bytes) in [
            (
                "a BMP",
                "<p>drawing</p><img src=\"cid:a@x\">".to_string(),
                bmp,
            ),
            (
                "gone from the disk",
                "<p>drawing</p><img src=\"cid:a@x\">".to_string(),
                &b""[..],
            ),
            ("original over 1 MB", big, PIXEL),
        ] {
            let dir = scratch("lost");
            let db = crate::db::Db::open_in_memory().unwrap();
            db.with(|conn| {
                let message = original(
                    conn,
                    &dir,
                    Some(&html),
                    Some("drawing"),
                    &[("seam.bmp", Some("a@x"), bytes)],
                );
                let d = super::build_reply_draft(conn, message, "forward")?.expect("draft");
                let inline = draft_attachments::load_inline(conn, d.id)?.len();
                let files = draft_attachments::list(conn, d.id)?.len();
                if inline + files == 0 && drafts::left_out(conn, d.id)?.is_none() {
                    silent.push(format!(
                        "{name}: quoted with formatting {}",
                        d.quote.is_some()
                    ));
                }
                Ok(())
            })
            .unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(silent.is_empty(), "{silent:#?}");
    }

    /// A letter with bold words, a picture and a quoted original, put
    /// in Drafts on a POP3 account and opened again, is the same letter.
    #[test]
    fn a_saved_draft_opens_with_all_its_formatting() {
        let dir = scratch("reopen");
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|conn| {
            let message = original(
                conn,
                &dir,
                Some(OUTLOOK),
                Some(OUTLOOK_TEXT),
                &outlook_files(),
            );
            conn.execute("UPDATE accounts SET provider = 'pop3'", [])?;
            let mut d = super::build_reply_draft(conn, message, "reply")?.expect("draft");
            draft_attachments::add_inline(
                conn,
                d.id,
                "s.png",
                "image/png",
                "shot@skim.local",
                PIXEL,
            )?;
            d.body = "  see 中文".into();
            d.body_html =
                Some("  see <b>中文</b><img src=\"cid:shot@skim.local\" alt=\"\">".into());
            drafts::update(conn, &d)?;
            drafts::ensure_imap_message_id(conn, d.id, "skim-9@skim.local")?;
            let account = crate::db::accounts::list(conn)?.remove(0);
            let build = |conn: &rusqlite::Connection, d: &drafts::Draft| {
                let refs = crate::mail::smtp::OutgoingRefs {
                    quote: drafts::quote(conn, d.id).unwrap(),
                    ..Default::default()
                };
                crate::mail::smtp::build_message(
                    &account,
                    d,
                    &refs,
                    &[],
                    &draft_attachments::load_inline(conn, d.id).unwrap(),
                    Some("skim-9@skim.local"),
                    true,
                )
                .unwrap()
            };
            let raw = build(conn, &d);
            crate::mail::local_store::save_draft(conn, &dir, &d, &raw).unwrap();
            let row: i64 = conn.query_row("SELECT max(id) FROM messages", [], |r| r.get(0))?;
            assert_ne!(row, message);
            let again = drafts::find_by_origin(conn, row)?.expect("the same draft");
            assert_eq!(
                (again.id, &again.body, &again.body_html),
                (d.id, &d.body, &d.body_html)
            );
            let images = |raw: &[u8]| String::from_utf8_lossy(raw).matches("Content-ID:").count();
            assert_eq!((images(&raw), images(&build(conn, &again))), (2, 2));
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

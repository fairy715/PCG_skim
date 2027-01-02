use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

/// Metadata for a file staged on a draft. Deliberately carries no bytes — the
/// frontend only ever needs the name/size to render a chip; the blob is loaded
/// separately at send time.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftAttachment {
    pub id: i64,
    pub draft_id: i64,
    pub filename: String,
    pub mime_type: String,
    pub size: i64,
    /// Set on an image shown inside the body (`<img src="cid:…">`); `None` on
    /// an ordinary attached file.
    pub content_id: Option<String>,
}

/// An image shown inside the body, as the send path needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct InlineImage {
    pub content_id: String,
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// The image formats that may sit inside a message body, told from the bytes
/// themselves rather than from what the sender of the bytes says they are:
/// these are the three every mail program shows, and nothing else is ever
/// served back to the composer as an image.
pub fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"\xFF\xD8\xFF") {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else {
        None
    }
}

fn row_to_meta(r: &rusqlite::Row) -> rusqlite::Result<DraftAttachment> {
    Ok(DraftAttachment {
        id: r.get(0)?,
        draft_id: r.get(1)?,
        filename: r.get(2)?,
        mime_type: r.get(3)?,
        size: r.get(4)?,
        content_id: r.get(5)?,
    })
}

const META_COLS: &str = "id, draft_id, filename, mime_type, size, content_id";

pub fn add(
    conn: &Connection,
    draft_id: i64,
    filename: &str,
    mime_type: &str,
    data: &[u8],
) -> rusqlite::Result<DraftAttachment> {
    insert(conn, draft_id, filename, mime_type, None, data)
}

/// Stage an image that is shown inside the body under `content_id`.
pub fn add_inline(
    conn: &Connection,
    draft_id: i64,
    filename: &str,
    mime_type: &str,
    content_id: &str,
    data: &[u8],
) -> rusqlite::Result<DraftAttachment> {
    insert(conn, draft_id, filename, mime_type, Some(content_id), data)
}

fn insert(
    conn: &Connection,
    draft_id: i64,
    filename: &str,
    mime_type: &str,
    content_id: Option<&str>,
    data: &[u8],
) -> rusqlite::Result<DraftAttachment> {
    conn.execute(
        "INSERT INTO draft_attachments
             (draft_id, filename, mime_type, size, data, content_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, unixepoch())",
        params![
            draft_id,
            filename,
            mime_type,
            data.len() as i64,
            data,
            content_id
        ],
    )?;
    let id = conn.last_insert_rowid();
    conn.query_row(
        &format!("SELECT {META_COLS} FROM draft_attachments WHERE id = ?1"),
        params![id],
        row_to_meta,
    )
}

/// The files attached to a draft — what the composer lists as chips. Images
/// inside the body are not among them: they are part of the text.
pub fn list(conn: &Connection, draft_id: i64) -> rusqlite::Result<Vec<DraftAttachment>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {META_COLS} FROM draft_attachments
         WHERE draft_id = ?1 AND content_id IS NULL ORDER BY id"
    ))?;
    let rows = stmt
        .query_map(params![draft_id], row_to_meta)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

pub fn remove(conn: &Connection, id: i64) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM draft_attachments WHERE id = ?1", params![id])?;
    Ok(())
}

/// How many bytes of pictures are shown in the text of a draft and in what it
/// quotes: they go along like the files do.
pub fn inline_bytes(conn: &Connection, draft_id: i64) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT coalesce(sum(length(a.data)), 0)
         FROM draft_attachments a JOIN drafts d ON d.id = a.draft_id
         WHERE a.draft_id = ?1 AND a.content_id IS NOT NULL
           AND (instr(coalesce(d.body_html, ''), a.content_id)
                OR (d.quote_on = 1 AND instr(coalesce(d.quote_html, ''), a.content_id)))",
        [draft_id],
        |r| r.get(0),
    )
}

/// Load full attachment payloads (filename, MIME type, bytes) for the send
/// path. Ordinary attachments only — images inside the body travel with the
/// HTML that shows them, see [`load_inline`].
pub fn load_for_send(
    conn: &Connection,
    draft_id: i64,
) -> rusqlite::Result<Vec<(String, String, Vec<u8>)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT filename, mime_type, data FROM draft_attachments
         WHERE draft_id = ?1 AND content_id IS NULL ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![draft_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The images inside a draft's body, and those of the original it quotes
/// with its formatting, for the send path — nothing when the draft is plain
/// text and sends no such original. An image the user has since deleted from
/// the body is still here (so that undo can bring it back); the message
/// builder sends only the ones the message still shows.
pub fn load_inline(conn: &Connection, draft_id: i64) -> rusqlite::Result<Vec<InlineImage>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.content_id, a.filename, a.mime_type, a.data
         FROM draft_attachments a JOIN drafts d ON d.id = a.draft_id
         WHERE a.draft_id = ?1 AND a.content_id IS NOT NULL
           AND (d.body_html IS NOT NULL OR (d.quote_html IS NOT NULL AND d.quote_on = 1))
         ORDER BY a.id",
    )?;
    let rows = stmt
        .query_map(params![draft_id], |r| {
            Ok(InlineImage {
                content_id: r.get(0)?,
                filename: r.get(1)?,
                mime_type: r.get(2)?,
                data: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// The content ids of every image staged on a draft.
pub fn inline_ids(conn: &Connection, draft_id: i64) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT content_id FROM draft_attachments
         WHERE draft_id = ?1 AND content_id IS NOT NULL ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![draft_id], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// One image inside a draft's body, as `(MIME type, bytes)` — what the
/// composer shows while the message is being written.
pub fn inline_image(
    conn: &Connection,
    draft_id: i64,
    content_id: &str,
) -> rusqlite::Result<Option<(String, Vec<u8>)>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT mime_type, data FROM draft_attachments
         WHERE draft_id = ?1 AND content_id = ?2",
        params![draft_id, content_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
}

/// Fork: a forward takes the original's files along. Copies every real
/// (non-inline) attachment of `message_pk` onto the draft from the on-disk
/// cache — inline `cid:` parts (logos in a signature) stay behind, the same
/// way the reading pane shows no chip for them. A file that is no longer in
/// the cache, or is over `max_bytes` (the limit a hand-picked file gets), is
/// left out. Returns the names of those, for the composer to say so.
pub fn copy_from_message(
    conn: &Connection,
    message_pk: i64,
    draft_id: i64,
    max_bytes: usize,
) -> rusqlite::Result<Vec<String>> {
    let files = crate::db::bodies::list_attachment_files(conn, message_pk)?;
    let mut left_out = Vec::new();
    for file in files {
        let data = file
            .cache_path
            .as_deref()
            .and_then(|path| std::fs::read(path).ok())
            .filter(|data| data.len() <= max_bytes);
        let name = file.filename.unwrap_or_else(|| "attachment".into());
        let Some(data) = data else {
            left_out.push(name);
            continue;
        };
        add(
            conn,
            draft_id,
            &name,
            file.mime_type
                .as_deref()
                .unwrap_or("application/octet-stream"),
            &data,
        )?;
    }
    Ok(left_out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::bodies::{set_body, StoredAttachment};
    use crate::db::models::NewMessage;
    use crate::db::queries::insert_message;
    use crate::db::{drafts, Db};

    #[test]
    fn an_image_in_the_body_is_kept_apart_from_the_attached_files() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            let mut draft = drafts::create(conn, "a1", "new", None, "", "", "see below")?;
            let other = drafts::create(conn, "a1", "new", None, "", "", "")?;

            let file = add(conn, draft.id, "po.pdf", "application/pdf", b"%PDF-1")?;
            assert_eq!(file.content_id, None);
            let image = add_inline(conn, draft.id, "shot.png", "image/png", "i1@skim.local", b"png")?;
            assert_eq!(image.content_id.as_deref(), Some("i1@skim.local"));
            assert_eq!(image.size, 3);

            // The chips list the file only; so does the attachment part of a send.
            let chips = list(conn, draft.id)?;
            assert_eq!(chips.len(), 1);
            assert_eq!(chips[0].filename, "po.pdf");
            assert_eq!(load_for_send(conn, draft.id)?.len(), 1);

            // The composer can show the image, by this draft's id only.
            assert_eq!(
                inline_image(conn, draft.id, "i1@skim.local")?,
                Some(("image/png".to_string(), b"png".to_vec()))
            );
            assert_eq!(inline_image(conn, other.id, "i1@skim.local")?, None);
            assert_eq!(inline_image(conn, draft.id, "nope")?, None);

            // While the draft is plain text, nothing inline is sent …
            assert_eq!(load_inline(conn, draft.id)?, vec![]);
            // … and once the body shows it, it is.
            draft.body_html = Some("see below<br><img src=\"cid:i1@skim.local\">".into());
            drafts::update(conn, &draft)?;
            assert_eq!(
                load_inline(conn, draft.id)?,
                vec![InlineImage {
                    content_id: "i1@skim.local".into(),
                    filename: "shot.png".into(),
                    mime_type: "image/png".into(),
                    data: b"png".to_vec(),
                }]
            );

            // A reply that quotes its original with its formatting sends
            // the original's images whatever its own body is — unless the
            // quote is switched off.
            let reply = drafts::create(conn, "a1", "reply", None, "", "", "noted")?;
            add_inline(conn, reply.id, "logo.png", "image/png", "l1@skim.local", b"png")?;
            assert_eq!(load_inline(conn, reply.id)?, vec![]);
            drafts::set_quote(conn, reply.id, "<img src=\"cid:l1@skim.local\">", "\n\n> x\n", "On x")?;
            assert_eq!(load_inline(conn, reply.id)?.len(), 1);
            assert_eq!(inline_ids(conn, reply.id)?, vec!["l1@skim.local".to_string()]);
            drafts::set_quote_on(conn, reply.id, false)?;
            assert_eq!(load_inline(conn, reply.id)?, vec![]);
            assert_eq!(list(conn, reply.id)?.len(), 0, "never a chip");

            // Both go when the draft does.
            drafts::delete(conn, draft.id)?;
            drafts::delete(conn, reply.id)?;
            let left: i64 =
                conn.query_row("SELECT COUNT(*) FROM draft_attachments", [], |r| r.get(0))?;
            assert_eq!(left, 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn an_image_is_told_by_its_bytes() {
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\n...."), Some("image/png"));
        assert_eq!(image_type(b"\xFF\xD8\xFF\xE0..JFIF"), Some("image/jpeg"));
        assert_eq!(image_type(b"GIF89a...."), Some("image/gif"));
        assert_eq!(image_type(b"GIF87a...."), Some("image/gif"));
        // Not what it claims to be, or not something every mail program shows.
        assert_eq!(
            image_type(b"<svg xmlns=\"http://www.w3.org/2000/svg\">"),
            None
        );
        assert_eq!(image_type(b"<html><script>"), None);
        assert_eq!(image_type(b"RIFF....WEBP"), None);
        assert_eq!(image_type(b""), None);
    }

    #[test]
    fn a_forward_takes_the_files_but_not_the_inline_logo() {
        let dir = std::env::temp_dir().join(format!("skim-fwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path.to_string_lossy().into_owned()
        };
        let att = |name: &str, mime: Option<&str>, inline: bool, path: String| StoredAttachment {
            filename: Some(name.into()),
            mime_type: mime.map(Into::into),
            size: 0,
            content_id: inline.then(|| "logo".into()),
            is_inline: inline,
            cache_path: Some(path),
        };

        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a1', 'me@example.com', 'custom', 'imap.example.com', 'smtp.example.com', 0)",
                [],
            )?;
            conn.execute(
                "INSERT INTO folders (account_id, imap_name, role, display_name, unread_count, sort_order)
                 VALUES ('a1', 'INBOX', 'inbox', 'Inbox', 0, 0)",
                [],
            )?;
            let folder_id = conn.last_insert_rowid();
            let message = insert_message(
                conn,
                &NewMessage {
                    account_id: "a1".into(),
                    folder_id,
                    uid: 1,
                    message_id: Some("<po@example.com>".into()),
                    subject: Some("PO 4411".into()),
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
                Some("<p>see attached</p><img src=\"cid:logo\">"),
                Some("see attached"),
                "see attached",
                &[
                    att("PO 4411.pdf", Some("application/pdf"), false, file("po.pdf", b"%PDF-1")),
                    att("logo.png", Some("image/png"), true, file("logo.png", b"png")),
                    att("圖面.dwg", None, false, file("dwg", b"drawing")),
                    att("big.zip", Some("application/zip"), false, file("big.zip", &[0; 64])),
                    att("gone.xlsx", None, false, dir.join("gone").to_string_lossy().into_owned()),
                ],
            )?;
            let draft = drafts::create(conn, "a1", "forward", Some(message), "", "Fwd: PO 4411", "")?;

            let left_out = copy_from_message(conn, message, draft.id, 32)?;
            assert_eq!(left_out.len(), 2, "{left_out:?}");
            let sent = load_for_send(conn, draft.id)?;
            assert_eq!(
                sent,
                vec![
                    ("PO 4411.pdf".to_string(), "application/pdf".to_string(), b"%PDF-1".to_vec()),
                    ("圖面.dwg".to_string(), "application/octet-stream".to_string(), b"drawing".to_vec()),
                ]
            );
            assert_eq!(list(conn, draft.id)?[0].size, 6);
            Ok(())
        })
        .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

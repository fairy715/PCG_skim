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
}

fn row_to_meta(r: &rusqlite::Row) -> rusqlite::Result<DraftAttachment> {
    Ok(DraftAttachment {
        id: r.get(0)?,
        draft_id: r.get(1)?,
        filename: r.get(2)?,
        mime_type: r.get(3)?,
        size: r.get(4)?,
    })
}

const META_COLS: &str = "id, draft_id, filename, mime_type, size";

pub fn add(
    conn: &Connection,
    draft_id: i64,
    filename: &str,
    mime_type: &str,
    data: &[u8],
) -> rusqlite::Result<DraftAttachment> {
    conn.execute(
        "INSERT INTO draft_attachments (draft_id, filename, mime_type, size, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, unixepoch())",
        params![draft_id, filename, mime_type, data.len() as i64, data],
    )?;
    let id = conn.last_insert_rowid();
    conn.query_row(
        &format!("SELECT {META_COLS} FROM draft_attachments WHERE id = ?1"),
        params![id],
        row_to_meta,
    )
}

pub fn list(conn: &Connection, draft_id: i64) -> rusqlite::Result<Vec<DraftAttachment>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {META_COLS} FROM draft_attachments WHERE draft_id = ?1 ORDER BY id"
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

/// Load full attachment payloads (filename, MIME type, bytes) for the send path.
pub fn load_for_send(
    conn: &Connection,
    draft_id: i64,
) -> rusqlite::Result<Vec<(String, String, Vec<u8>)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT filename, mime_type, data FROM draft_attachments WHERE draft_id = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![draft_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Fork: a forward takes the original's files along. Copies every real
/// (non-inline) attachment of `message_pk` onto the draft from the on-disk
/// cache — inline `cid:` parts (logos in a signature) stay behind, the same
/// way the reading pane shows no chip for them. A file that is no longer in
/// the cache, or is over `max_bytes` (the limit a hand-picked file gets), is
/// left out; the chips on the draft show exactly what did come along.
/// Returns how many were copied and how many were left out.
pub fn copy_from_message(
    conn: &Connection,
    message_pk: i64,
    draft_id: i64,
    max_bytes: usize,
) -> rusqlite::Result<(usize, usize)> {
    let files = crate::db::bodies::list_attachment_files(conn, message_pk)?;
    let (mut copied, mut left_out) = (0, 0);
    for file in files {
        let data = file
            .cache_path
            .as_deref()
            .and_then(|path| std::fs::read(path).ok())
            .filter(|data| data.len() <= max_bytes);
        let Some(data) = data else {
            left_out += 1;
            continue;
        };
        add(
            conn,
            draft_id,
            file.filename.as_deref().unwrap_or("attachment"),
            file.mime_type
                .as_deref()
                .unwrap_or("application/octet-stream"),
            &data,
        )?;
        copied += 1;
    }
    Ok((copied, left_out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::bodies::{set_body, StoredAttachment};
    use crate::db::models::NewMessage;
    use crate::db::queries::insert_message;
    use crate::db::{drafts, Db};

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
            cache_path: path,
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
                None,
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

            assert_eq!(copy_from_message(conn, message, draft.id, 32)?, (2, 2));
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

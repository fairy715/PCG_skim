//! How Chinese and Japanese text goes into the search index (fork addition).
//!
//! The index splits text into words at spaces and punctuation, and finds a
//! word by its beginning. Chinese and Japanese put no spaces between words, so
//! a whole clause became one word: searching for 開會 did not find 明天上午
//! 十點開會. Here every such character is indexed as a word of its own, and a
//! search for several asks for them next to each other.

use super::{queries, Db};
use rusqlite::{params, Connection, OptionalExtension};
use std::borrow::Cow;

/// A character of a script written without spaces between words.
pub fn is_cjk(c: char) -> bool {
    matches!(u32::from(c),
        0x2E80..=0x2FDF     // radicals
        | 0x3005..=0x3007   // 々 〆 〇
        | 0x3040..=0x30FF   // kana
        | 0x3100..=0x312F   // bopomofo
        | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFF66..=0xFF9F   // half-width kana
        | 0x20000..=0x323AF)
}

/// `text` with each of those characters set apart, as the index gets it and
/// as a search has to ask for it. Other text comes back as it is.
pub fn spaced(text: &str) -> Cow<'_, str> {
    if !text.contains(is_cjk) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + text.len() / 3);
    let mut previous: Option<char> = None;
    for c in text.chars() {
        let joined = previous
            .is_some_and(|p| (is_cjk(c) || is_cjk(p)) && !p.is_whitespace() && !c.is_whitespace());
        if joined {
            out.push(' ');
        }
        out.push(c);
        previous = Some(c);
    }
    Cow::Owned(out)
}

/// The id below which messages may still be indexed the old way; 0 when none
/// are left.
const BELOW_KEY: &str = "fts_cjk_below";
/// Set while the index is made again from nothing.
const EMPTY_KEY: &str = "fts_empty_below";

/// The index is empty, after a restore: everything is to be indexed.
pub fn index_anew(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM settings WHERE key = ?1", [BELOW_KEY])?;
    queries::set_setting(conn, EMPTY_KEY, "1")
}

/// Index some of the older messages anew, newest first, for at most `budget`.
/// Returns whether there are more.
pub(crate) fn catch_up_some(
    conn: &mut Connection,
    budget: std::time::Duration,
) -> rusqlite::Result<bool> {
    let started = std::time::Instant::now();
    let below: i64 = match queries::get_setting(conn, BELOW_KEY)?.and_then(|v| v.parse().ok()) {
        Some(0) => return Ok(false),
        Some(below) => below,
        None => conn.query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM messages", [], |r| {
            r.get(0)
        })?,
    };
    let tx = conn.transaction()?;
    let all = queries::get_setting(&tx, EMPTY_KEY)?.is_some();
    let mut next = below;
    loop {
        type Row = (
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Option<Row> = tx
            .prepare_cached(
                "SELECT m.id, m.subject, m.from_name, m.to_addrs, m.cc_addrs, b.body_text
                 FROM messages m LEFT JOIN message_bodies b ON b.message_id = m.id
                 WHERE m.id < ?1 ORDER BY m.id DESC LIMIT 1",
            )?
            .query_row(params![next], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .optional()?;
        let Some((id, subject, from, to, cc, body)) = row else {
            next = 0;
            break;
        };
        if all
            || [&subject, &from, &to, &cc, &body]
                .iter()
                .any(|t| t.as_deref().is_some_and(|t| t.contains(is_cjk)))
        {
            queries::fts_index_body(&tx, id, body.as_deref().unwrap_or(""))?;
        }
        next = id;
        if started.elapsed() >= budget {
            break;
        }
    }
    queries::set_setting(&tx, BELOW_KEY, &next.to_string())?;
    if next == 0 {
        tx.execute("DELETE FROM settings WHERE key = ?1", [EMPTY_KEY])?;
    }
    tx.commit()?;
    Ok(next > 0)
}

/// Bring the index of an existing mailbox up to date, a moment at a time so
/// that nothing waits for it, and going on where it was after a restart.
pub async fn catch_up(db: Db) {
    // The first sync and the first clicks come first.
    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    let budget = std::time::Duration::from_millis(40);
    loop {
        match db.call(move |conn| catch_up_some(conn, budget)).await {
            Ok(true) => tokio::time::sleep(budget * 3).await,
            Ok(false) => break,
            Err(e) => {
                tracing::warn!(error = %e, "cannot bring the search index up to date");
                break;
            }
        }
    }
    let pictures = move |conn: &mut Connection| super::bodies::file_pictures_some(conn, budget);
    while let Ok(true) = db.call(pictures).await {
        tokio::time::sleep(budget * 3).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::search::build_fts_query;
    use crate::db::models::NewMessage;

    #[test]
    fn each_character_stands_alone_and_other_text_is_left_alone() {
        assert!(matches!(spaced("Rapat besok 10:00"), Cow::Borrowed(_)));
        assert_eq!(spaced("明天ASICS會議 v2"), "明 天 ASICS 會 議 v2");
        assert_eq!(spaced("カタカナ"), "カ タ カ ナ");
        assert_eq!(
            spaced(&spaced("明天ASICS會議")),
            "明 天 ASICS 會 議",
            "once is enough"
        );
        // Korean has spaces of its own.
        assert!(matches!(spaced("회의 일정"), Cow::Borrowed(_)));
    }

    fn found(conn: &Connection, words: &str) -> Vec<i64> {
        let query = build_fts_query(words).unwrap();
        conn.prepare("SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1 ORDER BY rowid")
            .unwrap()
            .query_map([query], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn mailbox(conn: &mut Connection) {
        conn.execute_batch(
            "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
             VALUES ('a', 'me@pci.co.id', 'pop3', 'h', 'h', 0);
             INSERT INTO folders (id, account_id, imap_name, role, display_name)
             VALUES (1, 'a', 'Inbox', 'inbox', 'Inbox');",
        )
        .unwrap();
        for (uid, subject, body) in [
            (1, "生產會議", "明天上午十點開會，請準時出席。"),
            (2, "Rapat besok", "Jadwal rapat besok pagi"),
            (3, "出貨", "會先開立發票，再議價"),
        ] {
            let msg = NewMessage {
                account_id: "a".into(),
                folder_id: 1,
                uid,
                subject: Some(subject.into()),
                from_name: Some("王小明".into()),
                date: i64::from(uid),
                ..Default::default()
            };
            let id = queries::insert_message(conn, &msg).unwrap().unwrap().0;
            crate::db::bodies::set_body(conn, id, None, Some(body), "", &[]).unwrap();
        }
    }

    #[test]
    fn chinese_is_found_from_the_middle_of_a_sentence() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            mailbox(conn);
            assert_eq!(found(conn, "開會"), [1]);
            assert_eq!(
                found(conn, "會議"),
                [1],
                "next to each other, not just both there"
            );
            assert_eq!(found(conn, "小明"), [1, 2, 3]);
            assert_eq!(found(conn, "小明 發票"), [3]);
            assert_eq!(found(conn, "rapat 王小"), [2]);
            assert_eq!(found(conn, "jad"), [2]);
            assert_eq!(found(conn, "會開"), Vec::<i64>::new());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn older_mail_is_indexed_anew_and_stays_findable_meanwhile() {
        let db = Db::open_in_memory().unwrap();
        db.with(|conn| {
            mailbox(conn);
            // As an earlier version left it: a clause is one word.
            conn.execute("DELETE FROM messages_fts", [])?;
            conn.execute(
                "INSERT INTO messages_fts (rowid, subject, from_text, to_text, body)
                 SELECT m.id, m.subject, m.from_name, '', b.body_text
                 FROM messages m JOIN message_bodies b ON b.message_id = m.id",
                [],
            )?;
            assert_eq!(
                found(conn, "明天上午"),
                [1],
                "from its beginning, as before"
            );
            assert_eq!(found(conn, "開會"), Vec::<i64>::new());

            // One message a time, however little time there is.
            let mut turns = 0;
            while catch_up_some(conn, std::time::Duration::ZERO)? {
                turns += 1;
                assert!(turns < 10);
            }
            assert_eq!(turns, 3);
            assert_eq!(found(conn, "開會"), [1]);
            assert_eq!(found(conn, "小明"), [1, 2, 3]);
            assert_eq!(found(conn, "besok"), [2]);
            assert!(!catch_up_some(conn, std::time::Duration::ZERO)?);
            Ok(())
        })
        .unwrap();
    }

    /// `cargo test --lib -- --ignored index_speed --nocapture`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn index_speed() {
        let dir = std::env::temp_dir().join(format!("skim-fts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("skim.db")).unwrap();
        let clause = "關於下週的生產會議，請各單位先確認出貨數量與開立發票的時間，謝謝。";
        db.with(|conn| {
            conn.execute_batch(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES ('a', 'me@pci.co.id', 'pop3', 'h', 'h', 0);
                 INSERT INTO folders (id, account_id, imap_name, role, display_name)
                 VALUES (1, 'a', 'Inbox', 'inbox', 'Inbox'); BEGIN;",
            )?;
            for id in 1..=30_000i64 {
                let body = format!("{}第{id}號", clause.repeat(20));
                conn.execute(
                    "INSERT INTO messages (id, account_id, folder_id, uid, subject, from_name, date)
                     VALUES (?1, 'a', 1, ?1, '生產會議', '王小明', ?1)",
                    [id],
                )?;
                conn.execute(
                    "INSERT INTO message_bodies (message_id, body_text) VALUES (?1, ?2)",
                    params![id, body],
                )?;
            }
            conn.execute_batch("COMMIT")
        })
        .unwrap();
        let (started, mut turns, mut longest) = (std::time::Instant::now(), 0, 0);
        loop {
            let turn = std::time::Instant::now();
            let more = db
                .with(|conn| catch_up_some(conn, std::time::Duration::from_millis(40)))
                .unwrap();
            turns += 1;
            longest = longest.max(turn.elapsed().as_millis());
            if !more {
                break;
            }
        }
        println!(
            "30000 messages: {:?} in {turns} turns, longest {longest} ms",
            started.elapsed()
        );
        for words in ["會議", "的", "發票的時間", "第29999號"] {
            let started = std::time::Instant::now();
            let n = db.with(|conn| Ok(found(conn, words).len())).unwrap();
            println!("{words}: {n} in {:?}", started.elapsed());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

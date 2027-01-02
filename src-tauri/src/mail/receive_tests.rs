//! Messages that are there twice, folders that are renamed, and files that are
//! left over.

use crate::db::{bodies, queries, Db};
use crate::mail::local_store;

fn pop() -> (Db, i64, std::path::PathBuf) {
    let db = Db::open_in_memory().unwrap();
    let inbox = db.with(|c| {
        c.execute("INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at) VALUES ('acc', 'me@example.com', 'pop3', 'p', 's', 0)", [])?;
        crate::mail::pop3::ensure_schema(c)?;
        local_store::ensure_folders(c, "acc")?;
        Ok(local_store::folder_by_role(c, "acc", "inbox")?.unwrap())
    }).unwrap();
    (
        db,
        inbox,
        std::env::temp_dir().join(format!("skim-ar-{}", uuid::Uuid::new_v4())),
    )
}
fn store(db: &Db, dir: &std::path::Path, folder: i64, raw: &[u8], read: bool) -> i64 {
    db.with(|c| Ok(local_store::store_raw(c, dir, "acc", folder, raw, read)))
        .unwrap()
        .unwrap()
        .unwrap()
}

/// A scanner that writes the same Message-ID on every scan.
#[test]
fn two_letters_with_one_message_id_are_both_shown() {
    let (db, inbox, dir) = pop();
    let scan = |n: u32| {
        format!("From: scan@example.com\r\nTo: me@example.com\r\nSubject: Scan {n}\r\nMessage-ID: <scan@mfp>\r\nDate: Mon, 4 Jan 2027 1{n}:00:00 +0700\r\n\r\npage {n}\r\n")
    };
    let a = store(&db, &dir, inbox, scan(1).as_bytes(), false);
    let b = store(&db, &dir, inbox, scan(2).as_bytes(), false);
    db.with(|c| {
        let rows = queries::list_messages(c, inbox, 0, 50, Default::default(), Default::default())?;
        assert_eq!(rows.len(), 2, "both are in the list");
        let thread = rows[0].id;
        let shown: Vec<i64> = bodies::get_thread(c, thread, Default::default())?
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id)
            .collect();
        println!("stored {a},{b}; the reading pane gets {shown:?}");
        assert_eq!(shown.len(), 2);
        Ok(())
    })
    .unwrap();
}

/// Somebody who got the same letter sends a changed one under its number, dated
/// a minute earlier.
#[test]
fn a_changed_copy_does_not_stand_in_for_the_letter() {
    let (db, inbox, dir) = pop();
    let real = b"From: boss@example.com\r\nTo: me@example.com\r\nSubject: Bank\r\nMessage-ID: <b@example.com>\r\nDate: Mon, 4 Jan 2027 10:00:00 +0700\r\n\r\npay to 111\r\n";
    let fake = b"From: boss@example.com\r\nTo: me@example.com\r\nSubject: Bank\r\nMessage-ID: <b@example.com>\r\nDate: Mon, 4 Jan 2027 09:59:00 +0700\r\n\r\npay to 999\r\n";
    let real = store(&db, &dir, inbox, real, false);
    let fake = store(&db, &dir, inbox, fake, false);
    db.with(|c| {
        let thread: i64 =
            c.query_row("SELECT thread_id FROM messages WHERE id=?1", [real], |r| {
                r.get(0)
            })?;
        let shown: Vec<i64> = bodies::get_thread(c, thread, Default::default())?
            .unwrap()
            .messages
            .iter()
            .map(|m| m.id)
            .collect();
        println!("real {real}, changed {fake}, the pane gets {shown:?}");
        assert!(shown.contains(&real));
        Ok(())
    })
    .unwrap();
}

/// A letter with oneself in copy: the sent one and the received one.
#[test]
fn a_letter_to_oneself_can_be_read_in_the_inbox() {
    let (db, inbox, dir) = pop();
    let raw = b"From: me@example.com\r\nTo: ann@example.com\r\nCc: me@example.com\r\nSubject: Plan\r\nMessage-ID: <p1@example.com>\r\nDate: Mon, 4 Jan 2027 10:00:00 +0700\r\n\r\nhello\r\n";
    let sent = db
        .with(|c| Ok(local_store::folder_by_role(c, "acc", "sent")?.unwrap()))
        .unwrap();
    store(&db, &dir, sent, raw, true);
    let got = store(&db, &dir, inbox, raw, false);
    db.with(|c| {
        let thread: i64 =
            c.query_row("SELECT thread_id FROM messages WHERE id=?1", [got], |r| {
                r.get(0)
            })?;
        let shown = bodies::get_thread(c, thread, Default::default())?
            .unwrap()
            .messages;
        let unread: Vec<i64> = shown.iter().filter(|m| !m.is_read).map(|m| m.id).collect();
        println!(
            "pane gets {:?}, marks read {unread:?}; the unread one is {got}",
            shown
                .iter()
                .map(|m| (m.id, m.folder_id))
                .collect::<Vec<_>>()
        );
        assert_eq!(unread, [got], "opening it is what marks it read");
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_folder_takes_those_under_it_along_to_its_new_name() {
    let (db, ..) = pop();
    db.with(|c| {
        c.execute_batch(
            "INSERT INTO folders (id, account_id, imap_name, display_name) VALUES
               (101, 'acc', 'P', '專案'), (102, 'acc', 'P/2026', '專案/2026'),
               (103, 'acc', 'P/2026/a', '專案/2026/a'), (104, 'acc', 'Pq', '專案二'),
               (105, 'acc', 'x/P/2026', 'x/專案/2026');",
        )?;
        let names = |c: &rusqlite::Connection| -> rusqlite::Result<String> {
            c.query_row(
                "SELECT group_concat(imap_name || '=' || display_name, ' ')
                 FROM (SELECT * FROM folders WHERE id > 100 ORDER BY id)",
                [],
                |r| r.get(0),
            )
        };
        let before = names(c)?;
        let rename = crate::commands::mail::rename_with_what_is_in_it;
        rename(c, 101, ("P", "專案"), ("New", "新的"))?;
        assert_eq!(
            names(c)?,
            "New=新的 New/2026=新的/2026 New/2026/a=新的/2026/a Pq=專案二 x/P/2026=x/專案/2026"
        );
        // The server would not.
        rename(c, 101, ("New", "新的"), ("P", "專案"))?;
        assert_eq!(names(c)?, before);
        Ok(())
    })
    .unwrap();
}

#[test]
fn files_without_a_message_are_removed_and_no_others() {
    let (db, inbox, dir) = pop();
    let raw = b"From: a@x.com\r\nSubject: s\r\nMessage-ID: <f@x>\r\n\r\nx\r\n";
    let here = store(&db, &dir, inbox, raw, false);
    let files = dir.join("attachments");
    for name in [&here.to_string(), "987654", "notes"] {
        std::fs::create_dir_all(files.join(name)).unwrap();
        std::fs::write(files.join(name).join("0_a.pdf"), b"x").unwrap();
    }
    db.with(|c| local_store::put_aside_files_of_none(c, &dir))
        .unwrap();
    local_store::sweep_leftovers(&dir);
    let mut left: Vec<String> = std::fs::read_dir(&files)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, [here.to_string(), "notes".into()]);

    // An empty database says nothing about the files.
    db.with(|c| c.execute("DELETE FROM messages", [])).unwrap();
    db.with(|c| local_store::put_aside_files_of_none(c, &dir))
        .unwrap();
    local_store::sweep_leftovers(&dir);
    assert!(files.join(here.to_string()).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

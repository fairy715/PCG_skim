//! The list, conversations, filing, invitations and search, together.
use crate::db::models::{Address, NewMessage};
use crate::db::{bodies, queries, Db};
use crate::mail::{ics, suspicion, threading};
use rusqlite::Connection;

fn setup(conn: &Connection, provider: &str) {
    conn.execute(
        "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
         VALUES ('a', 'me@pci.co.id', ?1, 'h', 'h', 0)",
        [provider],
    )
    .unwrap();
    conn.execute_batch(
        "INSERT INTO folders (id, account_id, imap_name, role, display_name)
         VALUES (1, 'a', 'INBOX', 'inbox', 'Inbox'), (2, 'a', 'Trash', 'trash', 'Trash'),
                (3, 'a', 'Sent', 'sent', 'Sent');",
    )
    .unwrap();
}

fn letter(uid: u32, from: &str, subject: &str, date: i64) -> NewMessage {
    NewMessage {
        account_id: "a".into(),
        folder_id: 1,
        uid,
        message_id: Some(format!("<{uid}@{from}>")),
        subject: Some(subject.into()),
        from_name: Some(from.split('@').next().unwrap().into()),
        from_addr: Some(from.into()),
        to_addrs: vec![Address {
            name: None,
            addr: "me@pci.co.id".into(),
        }],
        date,
        ..Default::default()
    }
}

#[test]
fn letters_of_two_suppliers_stay_apart() {
    let db = Db::open_in_memory().unwrap();
    db.with(|conn| {
        setup(conn, "pop3");

        queries::insert_message(conn, &letter(1, "ann@supplier-a.com", "Invoice", 1_000_000))?
            .unwrap();
        queries::insert_message(
            conn,
            &letter(2, "bob@supplier-b.com", "Invoice", 1_000_000 + 20 * 86400),
        )?
        .unwrap();
        queries::insert_message(
            conn,
            &letter(3, "cat@bank-c.com", "INVOICE", 1_000_000 + 45 * 86400),
        )?
        .unwrap();
        let rows = queries::list_threads(conn, 1, 0, 100, Default::default(), Default::default())?;
        for r in &rows {
            println!(
                "row: {} | {} | count {}",
                r.participants.join("; "),
                r.subject,
                r.message_count
            );
        }
        assert_eq!(rows.len(), 3, "three strangers wrote three letters");
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_number_is_not_given_to_another_letter() {
    let db = Db::open_in_memory().unwrap();
    db.with(|conn| {
        setup(conn, "generic");
        queries::insert_message(conn, &letter(1, "x@a.com", "old", 1))?;
        let first = queries::insert_message(conn, &letter(2, "ann@a.com", "Lunch", 2))?.unwrap();
        bodies::remove_messages_local(conn, &[first.0])?;
        let second =
            queries::insert_message(conn, &letter(3, "boss@b.com", "Contract", 3))?.unwrap();
        assert_ne!(first.0, second.0, "message id reused");
        assert_ne!(first.1, second.1, "thread id reused");
        Ok(())
    })
    .unwrap();
}

fn invite(extra: &str, start: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VTIMEZONE\r\nTZID:Taipei Standard Time\r\nBEGIN:STANDARD\r\nDTSTART:16010101T000000\r\nTZOFFSETFROM:+0800\r\nTZOFFSETTO:+0800\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\nBEGIN:VEVENT\r\nUID:1\r\nSUMMARY:週會\r\n{extra}{start}END:VEVENT\r\nEND:VCALENDAR\r\n")
}

#[test]
fn an_invitation_with_a_chinese_attendee_does_not_panic() {
    let ok = ics::parse_invite(
        invite(
            "ORGANIZER;CN=Lin:mailto:lin@pouchen.com\r\nATTENDEE;CN=R1:會議室三樓\r\n",
            "DTSTART:20270105T020000Z\r\n",
        )
        .as_bytes(),
    );
    assert!(ok.is_some());
}

#[test]
fn an_outlook_invitation_is_at_the_time_its_sender_meant() {
    let inv = ics::parse_invite(invite("ORGANIZER;CN=Lin:mailto:lin@pouchen.com\r\n", "DTSTART;TZID=Taipei Standard Time:20270105T100000\r\nDTEND;TZID=Taipei Standard Time:20270105T110000\r\n").as_bytes()).unwrap();
    // 10:00 in Taipei is 02:00 UTC, wherever it is read.
    assert_eq!(inv.starts_at, Some(1_799_114_400));
}

#[test]
fn odd_text_panics_nowhere() {
    let bits = [
        "mailto:",
        "會",
        "議",
        "é",
        ":",
        ";",
        "=",
        "\"",
        "\\",
        "\n ",
        "\r\n",
        "https://",
        "a@b.co",
        "<a href=\"",
        "\">",
        "</a>",
        "&#x",
        "&amp",
        "İ",
        "ß",
        "Re[",
        "]:",
        "RE：",
        "轉寄",
        " ",
        "0",
        "20270105T",
        "Z",
        "P",
        "DT",
        "\u{202e}",
        "𠮷",
        "ORGANIZER",
        "ATTENDEE",
        "DTSTART",
        "TZID=",
        "DURATION:P9",
        "www.",
        ".com",
        "<",
        ">",
        "<span title='",
    ];
    let mut seed: u64 = 42;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let mut bad = std::collections::BTreeMap::<&str, String>::new();
    for _ in 0..40_000 {
        let n = 1 + next(12);
        let s: String = (0..n).map(|_| bits[next(bits.len())]).collect();
        let t = s.clone();
        for (name, f) in [
            (
                "ics",
                Box::new(|s: &str| {
                    ics::parse_invite(format!("BEGIN:VCALENDAR\nMETHOD:REQUEST\nBEGIN:VEVENT\nUID:1\n{s}\nEND:VEVENT\n").as_bytes());
                }) as Box<dyn Fn(&str)>,
            ),
            (
                "links",
                Box::new(|s: &str| {
                    for (h, t) in suspicion::extract_links(s) {
                        suspicion::analyze_link(&h, &t, true);
                    }
                    suspicion::looks_like_url(s);
                }),
            ),
            (
                "link",
                Box::new(|s: &str| {
                    suspicion::analyze_link(&format!("https://{s}"), s, true);
                    suspicion::registrable_domain(s);
                }),
            ),
            (
                "auth",
                Box::new(|s: &str| {
                    suspicion::parse_auth_results(s);
                }),
            ),
            (
                "subject",
                Box::new(|s: &str| {
                    threading::normalize_subject(s);
                }),
            ),
        ] {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&t))).is_err() {
                bad.entry(name).or_insert_with(|| t.clone());
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn search() {
    use crate::commands::search::build_fts_query;
    let db = Db::open_in_memory().unwrap();
    db.with(|conn| {
        setup(conn, "pop3");
        for (uid, subj, body) in [
            (1, "PO-4411 交期確認", "請於 2027/01/05 前回覆 NT$12,500"),
            (
                2,
                "Laporan produksi",
                "Bapak/Ibu, terlampir laporan produksi harian s.d. 31-12-2026",
            ),
            (3, "Ｆｕｌｌ ｗｉｄｔｈ １２３", "x"),
            (4, "Jum'at libur", "tidak masuk"),
            (5, "C++ and R&D", "v1.0.77 ok"),
        ] {
            let id = queries::insert_message(conn, &letter(uid, "a@b-c.co.id", subj, uid as i64))?
                .unwrap()
                .0;
            bodies::set_body(conn, id, None, Some(body), "", &[])?;
        }
        for (q, want) in [
            ("PO-4411", vec![1]),
            ("4411", vec![1]),
            ("交期", vec![1]),
            ("期確", vec![1]),
            ("2027/01/05", vec![1]),
            ("12,500", vec![1]),
            ("produksi harian", vec![2]),
            ("31-12-2026", vec![2]),
            ("lapor prod", vec![2]),
            ("s.d.", vec![2]),
            ("Jum'at", vec![4]),
            ("R&D", vec![5]),
            ("a@b-c.co.id", vec![1, 2, 3, 4, 5]),
        ] {
            let got: Vec<i64> = build_fts_query(q)
                .map(|m| {
                    conn.prepare(
                        "SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?1 ORDER BY rowid",
                    )
                    .unwrap()
                    .query_map([m], |r| r.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap()
                })
                .unwrap_or_default();
            assert_eq!(got, want, "{q:?}");
        }
        Ok(())
    })
    .unwrap();
}

/// What dragging a conversation onto a folder, or V, asks for: an answer to a
/// conversation that was filed in that folder before.
#[test]
fn an_answer_can_be_filed_where_its_conversation_is() {
    let db = Db::open_in_memory().unwrap();
    db.with(|conn| {
        setup(conn, "pop3");
        conn.execute("INSERT INTO folders (id, account_id, imap_name, display_name) VALUES (4, 'a', 'PO', 'PO')", [])?;
        let mut first = letter(1, "ann@a.com", "PO 4411", 1);
        first.folder_id = 4;
        let first = queries::insert_message(conn, &first)?.unwrap();
        let mut answer = letter(2, "ann@a.com", "Re: PO 4411", 2);
        answer.in_reply_to = Some("<1@ann@a.com>".into());
        let answer = queries::insert_message(conn, &answer)?.unwrap();
        assert_eq!(first.1, answer.1, "one conversation");
        let to_file = crate::commands::mail::not_in_folder(conn, vec![first.0, answer.0], 4)?;
        assert_eq!(to_file, [answer.0]);
        Ok(())
    })
    .unwrap();
}

/// Undo on a mailbox of this computer, and what the numbers say after.
#[test]
fn undo_puts_everything_back() {
    use crate::mail::local_store;
    let db = Db::open_in_memory().unwrap();
    let dir = std::env::temp_dir().join("al_undo");
    db.with(|conn| {
        setup(conn, "pop3");
        for uid in 1..=3 {
            queries::insert_message(
                conn,
                &letter(uid, "ann@a.com", &format!("s{uid}"), uid as i64),
            )?;
        }
        Ok(())
    })
    .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(local_store::intercept(
        &db,
        &dir,
        vec![1, 2],
        "delete",
        &serde_json::json!({}),
    ))
    .unwrap();
    db.with(|conn| {
        let count = |c: &Connection, f: i64| {
            queries::list_threads(c, f, 0, 9, Default::default(), Default::default())
                .unwrap()
                .len()
        };
        assert_eq!(
            (
                count(conn, 1),
                count(conn, 2),
                queries::total_inbox_unread(conn)?
            ),
            (1, 2, 1)
        );
        assert!(local_store::put_back(conn, &[(1, 1), (2, 1)])?);
        assert_eq!(
            (
                count(conn, 1),
                count(conn, 2),
                queries::total_inbox_unread(conn)?
            ),
            (3, 0, 3)
        );
        Ok(())
    })
    .unwrap();
}

/// Paging through every order and filter, with equal times among the letters,
/// shows each letter once.
#[test]
fn paging_shows_everything_once() {
    use queries::{ListFilter::*, ListSort::*};
    let db = Db::open_in_memory().unwrap();
    db.with(|conn| {
        setup(conn, "pop3");
        for uid in 1..=230u32 {
            let mut m = letter(
                uid,
                &format!("u{}@a{}.com", uid % 7, uid),
                &format!("s{uid}"),
                (uid / 40) as i64,
            );
            (m.is_read, m.is_starred, m.has_attachments) =
                (uid % 2 == 0, uid % 3 == 0, uid % 5 == 0);
            queries::insert_message(conn, &m)?;
        }
        for sort in [Newest, Oldest, Sender] {
            for (filter, n) in [(All, 230), (Unread, 115), (Starred, 76), (Attachments, 46)] {
                for flat in [false, true] {
                    for unified in [false, true] {
                        let mut seen = std::collections::BTreeSet::new();
                        let mut total = 0;
                        for page in 0..9 {
                            let rows = match (flat, unified) {
                                (false, false) => {
                                    queries::list_threads(conn, 1, page * 30, 30, sort, filter)?
                                }
                                (true, false) => {
                                    queries::list_messages(conn, 1, page * 30, 30, sort, filter)?
                                }
                                (false, true) => queries::list_unified_threads(
                                    conn,
                                    Some("inbox"),
                                    None,
                                    page * 30,
                                    30,
                                    sort,
                                    filter,
                                )?,
                                (true, true) => queries::list_unified_messages(
                                    conn,
                                    Some("inbox"),
                                    None,
                                    page * 30,
                                    30,
                                    sort,
                                    filter,
                                )?,
                            };
                            total += rows.len();
                            seen.extend(rows.iter().map(|r| r.message_id.unwrap_or(r.id)));
                        }
                        assert_eq!(
                            (seen.len(), total),
                            (n, n),
                            "{sort:?} {filter:?} flat {flat} unified {unified}"
                        );
                    }
                }
            }
        }
        Ok(())
    })
    .unwrap();
}

/// A letter deleted in the list, and once more in the window it is open in.
#[test]
fn what_is_in_the_trash_is_deleted_for_good_only_from_there() {
    use crate::commands::mail::spare_the_trash;
    let db = Db::open_in_memory().unwrap();
    db.with(|conn| {
        setup(conn, "pop3");
        let here = queries::insert_message(conn, &letter(1, "a@x.com", "s", 1))?.unwrap();
        let mut gone = letter(2, "a@x.com", "t", 2);
        gone.folder_id = 2;
        let gone = queries::insert_message(conn, &gone)?.unwrap();
        for (ids, in_trash, want) in [
            (vec![gone.0], false, vec![]),
            (vec![gone.0], true, vec![gone.0]),
            (vec![here.0, gone.0], false, vec![here.0]),
            (vec![here.0, gone.0], true, vec![here.0]),
        ] {
            assert_eq!(spare_the_trash(conn, ids, in_trash)?, want);
        }
        Ok(())
    })
    .unwrap();
}

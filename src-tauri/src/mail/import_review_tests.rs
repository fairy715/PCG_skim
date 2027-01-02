//! Import and export as a whole: hostile files, and there and back again.
use crate::db::Db;
use crate::mail::{export, mail_files, pst_import};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("audit-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn db(dir: &Path) -> Db {
    let db = Db::open(&dir.join("skim.db")).unwrap();
    for id in ["a", "b"] {
        db.with(|c| {
            c.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                 VALUES (?1, ?1, 'local', 'x', '', 0)",
                [id],
            )
        })
        .unwrap();
    }
    db
}

fn bring(db: &Db, dir: &Path, account: &str, from: &Path) -> pst_import::Progress {
    mail_files::run_with(db, dir, account, from, &AtomicBool::new(false), 50, |_| {}).unwrap()
}

/// Everything a reader of the message would see.
fn all(db: &Db, account: &str) -> Vec<String> {
    let account = account.to_string();
    db.with(|c| {
        let mut st = c.prepare(
            "SELECT m.id, f.display_name, m.subject, m.from_name, m.from_addr, m.to_addrs, m.cc_addrs,
                    m.bcc_addrs, m.date, m.is_read, m.is_starred, m.message_id, m.in_reply_to,
                    m.references_ids, b.body_text, b.body_html, m.reply_to_addr, m.has_attachments
             FROM messages m JOIN folders f ON f.id = m.folder_id
             LEFT JOIN message_bodies b ON b.message_id = m.id
             WHERE m.account_id = ?1 ORDER BY f.display_name, m.message_id, m.subject, m.id",
        )?;
        let rows = st
            .query_map([&account], |r| {
                let id: i64 = r.get(0)?;
                let mut s = String::new();
                for i in 1..18 {
                    let name = r.as_ref().column_name(i)?.to_string();
                    let v: rusqlite::types::Value = r.get(i)?;
                    s.push_str(&format!("  {name}={v:?}\n"));
                }
                Ok((id, s))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for (id, mut s) in rows {
            let mut a = c.prepare(
                "SELECT filename, mime_type, content_id, is_inline, cache_path, size FROM attachments
                 WHERE message_id = ?1 ORDER BY id",
            )?;
            let files = a
                .query_map([id], |r| {
                    let path: Option<String> = r.get(4)?;
                    let data = path.and_then(|p| std::fs::read(p).ok());
                    Ok(format!(
                        "  att name={:?} mime={:?} cid={:?} inline={} bytes={:?}\n",
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, i64>(3)?,
                        data.map(|d| (d.len(), String::from_utf8_lossy(&d[..d.len().min(60)]).into_owned()))
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            s.push_str(&files.concat());
            out.push(s);
        }
        Ok(out)
    })
    .unwrap()
}

fn letters() -> Vec<(&'static str, Vec<u8>)> {
    let b = |s: &str| s.replace('\n', "\r\n").into_bytes();
    let (big5, _, _) = encoding_rs::BIG5.encode("報價單確認");
    let (gbk, _, _) = encoding_rs::GBK.encode("报价单确认");
    let mut raw_big5 = b"From: ".to_vec();
    raw_big5.extend_from_slice(&big5);
    raw_big5.extend_from_slice(b" <wang@x.tw>\r\nTo: a@x\r\nMessage-ID: <raw-big5@x>\r\nDate: Mon, 1 Jan 2007 10:00:00 +0800\r\nSubject: ");
    raw_big5.extend_from_slice(&big5);
    raw_big5.extend_from_slice(
        b"\r\nContent-Type: text/plain; charset=big5\r\nContent-Transfer-Encoding: 8bit\r\n\r\n",
    );
    raw_big5.extend_from_slice(&big5);
    raw_big5.extend_from_slice(b"\r\n");
    let mut nocs = b"From: c@x\r\nTo: a@x\r\nMessage-ID: <nocharset@x>\r\nDate: Mon, 1 Jan 2007 10:00:00 +0800\r\nSubject: nocharset\r\n\r\n".to_vec();
    nocs.extend_from_slice(&big5);
    let mut rawname = b"From: c@x\r\nMessage-ID: <rawname@x>\r\nDate: Mon, 1 Jan 2007 10:00:00 +0800\r\nSubject: rawname\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nhi\r\n--b\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"".to_vec();
    rawname.extend_from_slice(&gbk);
    rawname.extend_from_slice(b".pdf\"\r\n\r\nPDF\r\n--b--\r\n");
    let long = "二零二六年第四季中爪廠資訊系統導入專案會議紀錄與後續追蹤事項彙整表第三版修訂.xlsx";
    vec![
        ("big5", raw_big5),
        ("nocharset", nocs),
        ("rawname", rawname),
        ("names", b("From: \"Chen, Tim \\\"Jr\\\"\" <tim@x>\nTo: \"Lee, Ann\" <ann@x>, =?UTF-8?B?546L5bCP5piOLCDnpr4=?= <w@x>, undisclosed-recipients:;\nCc: Group: a@x, b@x;\nBcc: boss@x\nReply-To: other@x\nMessage-ID: <names@x>\nIn-Reply-To: <p@x>\nReferences: <r@x> <p@x>\nDate: Mon, 1 Jan 2024 10:00:00 +0800\nSubject: a literal =?UTF-8?Q?x?= here\nX-Status: F\nStatus: O\n\nFrom me\n>From you\n>>From them\n\nFrom ann@x Mon Jan  1 00:00:00 2024\n")),
        ("nodate", b("From: z@x\nMessage-ID: <nodate@x>\n\nno subject, no date\n")),
        ("empty", b("From: z@x\nDate: Mon, 1 Jan 2024 10:00:00 +0800\nMessage-ID: <empty@x>\nSubject: empty\n\n")),
        ("nested", b(&format!("From: z@x\nDate: Mon, 1 Jan 2024 10:00:00 +0800\nMessage-ID: <nested@x>\nSubject: nested\nMIME-Version: 1.0\nContent-Type: multipart/mixed; boundary=\"o\"\n\n--o\nContent-Type: text/plain; charset=utf-8\n\nsee attached\n--o\nContent-Type: message/rfc822\nContent-Disposition: attachment; filename=\"inner.eml\"\n\nFrom: inner@x\nSubject: inner letter\nMIME-Version: 1.0\nContent-Type: multipart/mixed; boundary=\"i\"\n\n--i\nContent-Type: text/plain\n\ninner body\n--i\nContent-Type: application/pdf; name=\"deep.pdf\"\nContent-Transfer-Encoding: base64\n\nUERG\n--i--\n--o\nContent-Type: text/csv; charset=big5; name=\"t.csv\"\nContent-Disposition: attachment; filename=\"t.csv\"\nContent-Transfer-Encoding: base64\n\n{}\n--o\nContent-Type: text/plain; name=\"note.txt\"\nContent-Disposition: attachment; filename=\"note.txt\"\n\nline one\nline two\n--o\nContent-Type: application/octet-stream\nContent-Disposition: attachment; filename*=UTF-8''{}\nContent-Transfer-Encoding: base64\n\nAAEC\n--o\nContent-Type: application/x-empty; name=\"zero.bin\"\nContent-Disposition: attachment; filename=\"zero.bin\"\n\n\n--o--\n",
            { use base64::Engine; base64::engine::general_purpose::STANDARD.encode(&big5) },
            long.bytes().map(|c| format!("%{c:02X}")).collect::<String>()))),
        ("inline", b("From: z@x\nDate: Mon, 1 Jan 2024 10:00:00 +0800\nMessage-ID: <inline@x>\nSubject: inline\nMIME-Version: 1.0\nContent-Type: multipart/related; boundary=\"o\"\n\n--o\nContent-Type: text/html; charset=utf-8\n\n<style>p{color:red}</style><p>您好 <img src=\"cid:Logo01@x\"></p><!-- x -->\n--o\nContent-Type: image/png; name=\"logo.png\"\nContent-ID: <Logo01@x>\nContent-Disposition: inline; filename=\"logo.png\"\nContent-Transfer-Encoding: base64\n\niVBORw0KGgo=\n--o\nContent-Type: application/pdf\nContent-Disposition: inline; filename=\"scan.pdf\"\nContent-Transfer-Encoding: base64\n\nUERG\n--o--\n")),
        ("invite", b("From: z@x\nDate: Mon, 1 Jan 2024 10:00:00 +0800\nMessage-ID: <invite@x>\nSubject: invite\nMIME-Version: 1.0\nContent-Type: multipart/alternative; boundary=\"o\"\n\n--o\nContent-Type: text/plain\n\ncome\n--o\nContent-Type: text/html\n\n<b>come</b>\n--o\nContent-Type: text/calendar; method=REQUEST; charset=utf-8\n\nBEGIN:VCALENDAR\nMETHOD:REQUEST\nEND:VCALENDAR\n--o--\n")),
        ("quotename", b("From: z@x\nDate: Mon, 1 Jan 2024 10:00:00 +0800\nMessage-ID: <quotename@x>\nSubject: quotename\nMIME-Version: 1.0\nContent-Type: multipart/mixed; boundary=\"o\"\n\n--o\nContent-Type: text/plain\n\nx\n--o\nContent-Type: application/pdf\nContent-Disposition: attachment; filename=\"a \\\"b\\\" 100%; c.pdf\"\n\nPDF\n--o--\n")),
    ]
}

#[tokio::test]
async fn there_and_back() {
    let dir = tmp("round");
    let db = db(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(src.join("專案").join("2024")).unwrap();
    for (name, raw) in letters() {
        std::fs::write(
            src.join("專案").join("2024").join(format!("{name}.eml")),
            raw,
        )
        .unwrap();
    }
    let p = bring(&db, &dir, "a", &src);
    println!("import: {p:?}");
    let before = all(&db, "a");
    for m in &before {
        println!("MSG\n{m}");
    }
    let (root, s) = export::export_account(&db, "a", &dir).await.unwrap();
    println!("export: {root:?} {s:?}");
    let p = bring(&db, &dir, "b", &root);
    println!("again: {p:?}");
    let after = all(&db, "b");
    println!("{} before, {} after", before.len(), after.len());
    let mut bad = 0;
    for (x, y) in before.iter().zip(&after) {
        for d in x.lines().zip(y.lines()).filter(|(a, b)| a != b) {
            bad += 1;
            println!("DIFF\n -{}\n +{}", d.0, d.1);
        }
        if x.lines().count() != y.lines().count() {
            bad += 1;
            println!("FILES differ\n{x}\n---\n{y}");
        }
    }
    assert_eq!(before.len(), after.len());
    assert_eq!(bad, 0);
}

fn subjects(db: &Db, account: &str) -> Vec<String> {
    let account = account.to_string();
    db.with(|c| {
        c.prepare(
            "SELECT COALESCE(subject,'(none)') FROM messages WHERE account_id=?1 ORDER BY id",
        )?
        .query_map([account], |r| r.get(0))?
        .collect()
    })
    .unwrap()
}

/// The user empties the Inbox in Thunderbird, compacts, gets new mail from a
/// scanner that writes no Message-ID, and imports the folder again.
#[test]
fn a_letter_without_an_id_where_another_stood_comes_in() {
    let dir = tmp("noid");
    let db = db(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let scan = |n: &str| {
        format!("From - Mon Jan  1 00:00:00 2024\r\nX-Mozilla-Status: 0001\r\nFrom: scanner@x\r\nSubject: scan {n}\r\n\r\nbody\r\n\r\n")
    };
    std::fs::write(src.join("Inbox"), scan("old")).unwrap();
    bring(&db, &dir, "a", &src);
    std::fs::write(src.join("Inbox"), scan("NEW")).unwrap();
    let p = bring(&db, &dir, "a", &src);
    println!("{p:?} {:?}", subjects(&db, "a"));
    assert_eq!(subjects(&db, "a"), ["scan old", "scan NEW"]);
}

/// Every letter saved from webmail is called message.eml.
#[test]
fn another_letter_saved_under_the_same_name_comes_in() {
    let dir = tmp("samename");
    let db = db(&dir);
    let f = dir.join("message.eml");
    std::fs::write(&f, "Message-ID: <1@x>\nSubject: one\n\nx").unwrap();
    bring(&db, &dir, "a", &f);
    std::fs::write(&f, "Message-ID: <2@x>\nSubject: two\n\nx").unwrap();
    let p = bring(&db, &dir, "a", &f);
    println!("{p:?}");
    assert_eq!(subjects(&db, "a"), ["one", "two"]);
}

#[test]
fn a_paragraph_that_starts_with_from_and_a_line_with_a_colon() {
    let dir = tmp("from");
    let db = db(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("Inbox"), "From - Mon Jan  1 00:00:00 2024\nMessage-ID: <1@x>\nSubject: one\n\nDear all,\n\nFrom Monday the new price list applies:\nhttp://intranet/prices\n\nRegards\n\nFrom - Mon Jan  1 00:00:00 2024\nMessage-ID: <2@x>\nSubject: two\n\nx\n").unwrap();
    bring(&db, &dir, "a", &src);
    for m in all(&db, "a") {
        println!("{m}");
    }
    assert_eq!(subjects(&db, "a"), ["one", "two"]);
}

#[test]
fn what_is_passed_over_is_said() {
    let dir = tmp("passed");
    let db = db(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let one = "From - Mon Jan  1 00:00:00 2024\nSubject: @@\n\nx\n\n";
    for name in [
        "Inbox",
        "Price.txt",
        "Node.js",
        "index.html",
        "data.dat",
        "orders.json",
    ] {
        std::fs::write(src.join(name), one.replace("@@", name)).unwrap();
    }
    std::fs::write(src.join("old.pst"), b"!BDN....").unwrap();
    std::fs::write(src.join("notes.txt"), "From Monday the new prices apply.\n").unwrap();
    std::fs::write(
        src.join("Blank"),
        format!("\r\n{}", one.replace("@@", "Blank")),
    )
    .unwrap();
    std::fs::write(
        src.join("Bom"),
        format!("\u{feff}{}", one.replace("@@", "Bom")),
    )
    .unwrap();
    std::fs::write(
        src.join("Zeros"),
        format!("\0\0\0\0{}", one.replace("@@", "Zeros")),
    )
    .unwrap();
    let p = bring(&db, &dir, "a", &src);
    println!("{p:?}\n{:?}", subjects(&db, "a"));
    assert_eq!(p.imported, 9);
    assert_eq!(p.skipped, ["old.pst"]);
}

/// Mixed line ends, NULs, a cut end, one huge line, CR only.
#[test]
fn odd_mbox() {
    let dir = tmp("odd");
    let db = db(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let mut m = Vec::new();
    m.extend_from_slice(b"From - Mon Jan  1 00:00:00 2024\r\nX-Mozilla-Status: 0000\nMessage-ID: <1@x>\nSubject: mixed\r\n\r\nbody\n\r\n");
    m.extend_from_slice(
        b"From - Mon Jan  1 00:00:00 2024\nMessage-ID: <2@x>\nSubject: nul\n\na\0b\n",
    );
    m.extend_from_slice(&[0u8; 5000]);
    m.extend_from_slice(
        b"\nFrom - Mon Jan  1 00:00:00 2024\nMessage-ID: <3@x>\nSubject: afternul\n\n",
    );
    m.extend(std::iter::repeat_n(b'z', 200_000));
    m.extend_from_slice(b"\n\nFrom - Mon Jan  1 00:00:00 2024\n\nFrom - Mon Jan  1 00:00:00 2024\nX-Mozilla-Status: 0009\nSubject: deleted\n\nx\n\nFrom - Mon Jan  1 00:00:00 2024\nMessage-ID: <4@x>\nSubject: cut\nContent-Type: multipart/mixed; boundary=b\n\n--b\nContent-Type: text/plain\n\nhalf a le");
    std::fs::write(src.join("Inbox"), &m).unwrap();
    std::fs::write(src.join("CrOnly"), b"From - Mon Jan  1 00:00:00 2024\rSubject: cr\r\rbody\r\rFrom - Mon Jan  1 00:00:00 2024\rSubject: cr2\r\rbody\r").unwrap();
    let p = bring(&db, &dir, "a", &src);
    println!("{p:?}");
    for m in all(&db, "a") {
        println!("MSG {}", m.chars().take(900).collect::<String>());
    }
}

#[tokio::test]
async fn folder_names_windows_reserves() {
    let dir = tmp("names");
    let db = db(&dir);
    for name in [
        "AUX",
        "nul",
        "CON",
        "a/NUL",
        "尾.",
        "x ",
        "Inbox",
        "長".repeat(200).as_str(),
    ] {
        let n = name.to_string();
        db.with(|c| {
            c.execute("INSERT INTO folders (account_id, imap_name, display_name, sort_order) VALUES ('a', ?1, ?1, 9)", [&n])?;
            let f = c.last_insert_rowid();
            crate::mail::local_store::store_raw(c, &dir, "a", f, format!("Subject: in {n}\n\nx").as_bytes(), true).unwrap();
            Ok(())
        }).unwrap();
    }
    let out = export::export_account(&db, "a", &dir).await;
    println!("{out:?}");
    let (root, s) = out.unwrap();
    let p = bring(&db, &dir, "b", &root);
    println!("{p:?} {:?}", subjects(&db, "b"));
    assert_eq!(p.imported as usize, s.messages);
}

/// An attachment that is not there any more is said, shown in the text or not.
#[tokio::test]
async fn a_missing_picture_is_counted() {
    let dir = tmp("missing");
    let db = db(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for (n, raw) in letters() {
        if n == "inline" {
            std::fs::write(src.join("i.eml"), raw).unwrap();
        }
    }
    bring(&db, &dir, "a", &src);
    std::fs::remove_dir_all(dir.join("attachments")).unwrap();
    let (_, s) = export::export_account(&db, "a", &dir).await.unwrap();
    println!("{s:?}");
    assert_eq!(s.missing, 2);
}

/// Damage to a file that comes out as fewer letters and no word about it.
#[test]
fn damaged_pst_says_so() {
    let good = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.pst");
    let bytes = std::fs::read(&good).unwrap();
    println!("size {}", bytes.len());
    let dir = tmp("badpst");
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let (mut silent, mut said, mut fine, mut err, mut panics) = (Vec::new(), 0, 0, 0, 0);
    // A spoiled sector at each place in turn.
    let mut changed = Vec::new();
    let mut whole: Option<Vec<String>> = None;
    let strip = |m: &[String]| -> Vec<String> {
        m.iter()
            .map(|m| {
                m.lines()
                    .filter(|l| !l.contains("date="))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    };
    let mut at = 0x400;
    while at < bytes.len() {
        let mut bad = bytes.clone();
        let end = (at + 64).min(bad.len());
        if bad[at..end].iter().all(|b| *b == 0) {
            at += 64;
            continue;
        }
        for b in &mut bad[at..end] {
            *b ^= 0x5A;
        }
        let path = dir.join("bad.pst");
        std::fs::write(&path, &bad).unwrap();
        let d = Db::open_in_memory().unwrap();
        d.with(|c| c.execute("INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at) VALUES ('a','a','local','x','',0)", [])).unwrap();
        let sub = dir.join("d");
        let _ = std::fs::remove_dir_all(&sub);
        std::fs::create_dir_all(&sub).unwrap();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pst_import::run(&d, &sub, "a", &path, &AtomicBool::new(false), |_| {})
        }));
        match r {
            Err(_) => panics += 1,
            Ok(Err(_)) => err += 1,
            Ok(Ok(p)) if p.failed > 0 || !p.skipped.is_empty() => said += 1,
            Ok(Ok(p)) if p.imported < 4 => silent.push((at, p.imported, p.total)),
            Ok(Ok(_)) => {
                fine += 1;
                let now = strip(&all(&d, "a"));
                let whole = whole.get_or_insert_with(|| now.clone());
                if *whole != now {
                    let gone: Vec<String> = whole
                        .iter()
                        .zip(&now)
                        .flat_map(|(a, b)| {
                            a.lines()
                                .zip(b.lines())
                                .filter(|(a, b)| a != b)
                                .map(|(a, b)| format!("{:.90} => {:.90}", a, b))
                                .collect::<Vec<_>>()
                        })
                        .take(2)
                        .collect();
                    changed.push((at, gone));
                }
            }
        }
        at += 64;
    }
    std::panic::set_hook(hook);
    println!(
        "fine {fine}, said {said}, error {err}, panics {panics}, SILENT {}: {silent:?}",
        silent.len()
    );
    println!("CHANGED {}", changed.len());
    for c in changed.iter().take(60) {
        println!("  {c:?}");
    }
    assert!(silent.is_empty());
}

const OTHER_COPY: [(usize, u8); 23] = [
    (35624, 89),
    (35628, 44),
    (35632, 58),
    (35672, 89),
    (35676, 44),
    (35680, 58),
    (35892, 214),
    (35893, 223),
    (35894, 221),
    (35895, 167),
    (42034, 89),
    (42038, 44),
    (42042, 58),
    (42126, 89),
    (42130, 44),
    (42134, 58),
    (42544, 89),
    (42548, 44),
    (42552, 58),
    (43188, 122),
    (43189, 193),
    (43190, 123),
    (43191, 182),
];

/// Two computers went on with a copy each of one data file: same identity,
/// same numbers, other letters.
#[test]
fn the_other_copy_of_a_pst_brings_its_own_letters() {
    let one = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.pst");
    // "Jadwal rapat" is "Jadwal makan" there, with the checksums that go with it.
    let mut bytes = std::fs::read(&one).unwrap();
    for (at, byte) in OTHER_COPY {
        bytes[at] = byte;
    }
    let two = tmp("copy").join("sample.pst");
    std::fs::write(&two, bytes).unwrap();
    assert_eq!(
        pst_import::identify(&one).unwrap().key,
        pst_import::identify(&two).unwrap().key
    );
    let dir = tmp("diverged");
    let db = db(&dir);
    let go =
        |p: &Path| pst_import::run(&db, &dir, "a", p, &AtomicBool::new(false), |_| {}).unwrap();
    println!("{:?}", go(&one));
    println!("{:?}", go(&two));
    println!("{:?}", subjects(&db, "a"));
    // Alone, the second has what is missing above.
    let p = pst_import::run(&db, &dir, "b", &two, &AtomicBool::new(false), |_| {}).unwrap();
    println!("alone {p:?} {:?}", subjects(&db, "b"));
    assert!(subjects(&db, "a").iter().any(|s| s.contains("makan")));
}

#[tokio::test]
async fn folders_one_at_a_time() {
    let mut bad = Vec::new();
    for name in [
        "AUX",
        "NUL",
        "CON",
        "a/NUL",
        "COM1",
        "尾.",
        "x ",
        "..",
        "a/../b",
        "長".repeat(260).as_str(),
        "Inbox.mbox",
        "notes.txt",
        ".hidden",
        "x.sbd/y",
    ] {
        let dir = tmp("one");
        let db = db(&dir);
        let n = name.to_string();
        db.with(|c| {
            c.execute("INSERT INTO folders (account_id, imap_name, display_name, sort_order) VALUES ('a', ?1, ?1, 9)", [&n])?;
            let f = c.last_insert_rowid();
            crate::mail::local_store::store_raw(c, &dir, "a", f, b"Subject: in\n\nx", true).unwrap();
            Ok(())
        }).unwrap();
        let short: String = name.chars().take(20).collect();
        match export::export_account(&db, "a", &dir).await {
            Err(e) => {
                println!("{short}: export error {e}");
                bad.push(short);
            }
            Ok((root, s)) => {
                let r = mail_files::run_with(
                    &db,
                    &dir,
                    "b",
                    &root,
                    &AtomicBool::new(false),
                    50,
                    |_| {},
                );
                let f: Vec<String> = db.with(|c| c.prepare("SELECT DISTINCT f.display_name FROM messages m JOIN folders f ON f.id=m.folder_id WHERE m.account_id='b'")?.query_map([], |r| r.get(0))?.collect()).unwrap();
                println!(
                    "{short}: {s:?} back {:?} in {f:?}",
                    r.as_ref().map(|p| p.imported).map_err(|e| e.to_string())
                );
                if r.map_or(true, |p| p.imported != 1) {
                    bad.push(short);
                }
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn healthy_outlook_file_reports_nothing() {
    let dir = tmp("healthy");
    let db = db(&dir);
    let f = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/outlook-dist-list.pst");
    let p = pst_import::run(&db, &dir, "a", &f, &AtomicBool::new(false), |_| {}).unwrap();
    println!("{p:?}");
    assert_eq!(p.failed, 0);
}

/// More mail has come since; what was in the folder stays one letter each.
#[test]
fn a_folder_that_grew_brings_only_what_is_new() {
    for (n, end) in [
        ("blank line kept", "\r\n"),
        ("no blank line at the end", ""),
    ] {
        let dir = tmp("grew");
        let db = db(&dir);
        let f = dir.join("Inbox");
        let m = |i: u32| {
            format!("From - Mon Jan  1 00:00:00 2024\r\nX-Mozilla-Status: 0001\r\nMessage-ID: <{i}@x>\r\nSubject: m{i}\r\n\r\nbody\r\n\r\n{end}")
        };
        std::fs::write(&f, m(1) + &m(2)).unwrap();
        bring(&db, &dir, "a", &f);
        std::fs::write(&f, m(1) + &m(2) + &m(3)).unwrap();
        bring(&db, &dir, "a", &f);
        println!("GREW {n}: {:?}", subjects(&db, "a"));
    }
}

/// An archive in everyday use: search, move, delete twice, take away.
#[test]
fn an_archive_in_use() {
    let dir = tmp("use");
    let db = db(&dir);
    let src = dir.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for (name, raw) in letters() {
        std::fs::write(src.join(format!("{name}.eml")), raw).unwrap();
    }
    bring(&db, &dir, "a", &src);
    let n = |sql: &str| -> i64 {
        let s = sql.to_string();
        db.with(|c| c.query_row(&s, [], |r| r.get(0))).unwrap()
    };
    let id = n("SELECT id FROM messages WHERE subject = 'nested'");
    let files = dir.join("attachments").join(id.to_string());
    assert!(files.exists());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let go = |kind: &str| {
        rt.block_on(crate::mail::local_store::intercept(
            &db,
            &dir,
            vec![id],
            kind,
            &serde_json::json!({}),
        ))
        .unwrap()
    };
    assert!(go("archive").is_empty());
    assert_eq!(n("SELECT COUNT(*) FROM messages m JOIN folders f ON f.id=m.folder_id WHERE f.role='archive' AND subject='nested'"), 1);
    go("delete");
    assert_eq!(n("SELECT COUNT(*) FROM messages m JOIN folders f ON f.id=m.folder_id WHERE f.role='trash' AND subject='nested'"), 1);
    assert!(files.exists());
    // Import again while it is in the trash: not a second one.
    let p = bring(&db, &dir, "a", &src);
    assert_eq!(p.imported, 0);
    go("delete");
    assert!(!files.exists());
    assert_eq!(
        bring(&db, &dir, "a", &src).imported,
        0,
        "deleted stays deleted"
    );
    db.with(|c| crate::mail::local_store::delete_account(c, &dir, "a"))
        .unwrap();
    for t in [
        "messages",
        "message_bodies",
        "attachments",
        "mail_file_imported",
        "threads",
    ] {
        println!("{t} {}", n(&format!("SELECT COUNT(*) FROM {t}")));
    }
    println!("fts {}", n("SELECT COUNT(*) FROM messages_fts"));
    crate::mail::local_store::sweep_leftovers(&dir);
    println!(
        "files left {}",
        std::fs::read_dir(dir.join("attachments")).unwrap().count()
    );
}

fn many(n: u32, body: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..n {
        v.extend_from_slice(format!("From - Mon Jan  1 00:00:00 2024\r\nX-Mozilla-Status: 0001\r\nMessage-ID: <{i}@x>\r\nDate: Mon, 1 Jan 2024 10:00:00 +0800\r\nFrom: p{}@x\r\nSubject: m{i}\r\n\r\n", i % 50).as_bytes());
        v.extend(std::iter::repeat_n(b'k', body));
        v.extend_from_slice(b"\r\n\r\n");
    }
    v
}

#[test]
fn stopped_and_gone_on_and_large() {
    let dir = tmp("large");
    let db = db(&dir);
    let f = dir.join("Inbox");
    let mut data = many(2_500, 300);
    // One over the limit in the middle of others.
    data.extend_from_slice(
        b"From - Mon Jan  1 00:00:00 2024\r\nMessage-ID: <huge@x>\r\nSubject: huge\r\n\r\n",
    );
    data.extend(
        std::iter::repeat_n(
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd\r\n",
            2_500_000,
        )
        .flatten(),
    );
    data.extend_from_slice(b"\r\nFrom - Mon Jan  1 00:00:00 2024\r\nMessage-ID: <last@x>\r\nSubject: last\r\n\r\nx\r\n");
    std::fs::write(&f, data).unwrap();
    let cancel = AtomicBool::new(false);
    let t = std::time::Instant::now();
    let p = mail_files::run_with(&db, &dir, "a", &f, &cancel, 500, |p| {
        println!("  {} after {:?}", p.imported, t.elapsed());
        if p.imported >= 1_000 {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    })
    .unwrap();
    println!("{p:?}");
    let p = bring(&db, &dir, "a", &f);
    println!("{p:?}");
    let n: (i64, i64) = db
        .with(|c| {
            c.query_row(
                "SELECT COUNT(*), COUNT(DISTINCT subject) FROM messages",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .unwrap();
    assert_eq!(n, (2_501, 2_501));
    assert_eq!(p.failed, 1);
}

/// Outlook keeps people inside the company by directory name or by name alone.
#[tokio::test]
async fn people_without_an_address_survive_the_export() {
    let dir = tmp("ex");
    let db = db(&dir);
    db.with(|c| {
        c.execute("INSERT INTO folders (account_id, imap_name, display_name) VALUES ('a', 'X', 'X')", [])?;
        let f = c.last_insert_rowid();
        crate::mail::local_store::store_raw(c, &dir, "a", f, b"Message-ID: <1@x>\nSubject: ex\nDate: Mon, 1 Jan 2024 10:00:00 +0800\n\nx", true).unwrap();
        c.execute("UPDATE messages SET from_name='Tim', from_addr='/O=ORG/OU=FIRST GROUP/CN=RECIPIENTS/CN=TIM',
                   to_addrs='[{\"name\":null,\"addr\":\"Chen, Tim\"},{\"name\":null,\"addr\":\"\u{9673}\u{5c0f}\u{660e}\"},{\"name\":\"Ann\",\"addr\":\"/O=ORG/CN=ANN\"}]'", [])
    }).unwrap();
    let (root, _) = export::export_account(&db, "a", &dir).await.unwrap();
    bring(&db, &dir, "b", &root);
    let back = all(&db, "b").concat();
    for who in ["Chen, Tim", "陳小明", "/O=ORG/CN=ANN", "CN=TIM"] {
        assert!(back.contains(who), "{who}: {back}");
    }
}

/// A long Chinese file name as most senders write it: several encoded words.
#[test]
fn a_long_name_in_several_words_has_no_gaps() {
    let w = |s: &str| {
        format!("=?UTF-8?B?{}?=", {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.encode(s)
        })
    };
    for gap in [" ", "\r\n ", "\r\n\t"] {
        let raw = format!("Subject: {a}{gap}{b}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: application/pdf; name=\"{a}{gap}{b}\"\r\nContent-Disposition: attachment; filename=\"{a}{gap}{b}\"\r\n\r\nPDF\r\n--b--\r\n", a = w("會議"), b = w("紀錄.pdf"));
        let head = crate::mail::parse::parse_headers(
            "a",
            1,
            1,
            raw.as_bytes(),
            None,
            None,
            true,
            false,
            false,
        );
        println!(
            "NAME {gap:?}: subject {:?}, file {:?}",
            head.subject,
            crate::mail::parse::parse_body(raw.as_bytes()).attachments[0].filename
        );
    }
}

/// What an old mail program in Taiwan or China wrote, as the letter says it is.
#[test]
fn words_in_an_old_character_set_are_read() {
    for (label, set) in [("big5", encoding_rs::BIG5), ("gb2312", encoding_rs::GBK)] {
        let (word, file) = ("報價單確認", "中文附件.pdf");
        let word = if label == "big5" {
            word.to_string()
        } else {
            "报价单确认".to_string()
        };
        let raw = format!("From: {word} <a@x>\r\nSubject: {word}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain; charset={label}\r\n\r\n{word}\r\n--b1\r\nContent-Type: text/html\r\n\r\n<p>{word}</p>\r\n--b1\r\nContent-Type: application/pdf; name=\"{file}\"\r\nContent-Disposition: attachment; filename=\"{file}\"\r\nContent-Transfer-Encoding: base64\r\n\r\nUERG\r\n--b1--\r\n");
        let (bytes, _, _) = set.encode(&raw);
        let head =
            crate::mail::parse::parse_headers("a", 1, 1, &bytes, None, None, true, false, false);
        assert_eq!(head.subject.as_deref(), Some(word.as_str()), "{label}");
        assert_eq!(head.from_name.as_deref(), Some(word.as_str()));
        let body = crate::mail::parse::parse_body(&bytes);
        assert_eq!(body.text.unwrap().matches(&word).count(), 2, "{label}");
        let files: Vec<_> = body
            .attachments
            .iter()
            .filter_map(|a| a.filename.as_deref())
            .collect();
        assert_eq!(files, [file], "{label}");
    }
}

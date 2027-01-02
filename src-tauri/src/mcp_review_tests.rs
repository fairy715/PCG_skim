use super::*;

/// The app stores letters while the connector (another connection, as another
/// process would be) marks mail read: neither may fail.
#[tokio::test(flavor = "multi_thread")]
async fn letters_arrive_while_claude_organizes() {
    let dir = std::env::temp_dir().join(format!("skim-two-{}", uuid::Uuid::new_v4()));
    let path = dir.join("skim.db");
    let app = Db::open(&path).unwrap();
    let inbox = app
        .with(|conn| {
            crate::mail::local_store::ensure_schema(conn)?;
            conn.execute(
                "INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                      VALUES ('acc', 'me@pci.co.id', 'pop3', 'h', 'h', 0)",
                [],
            )?;
            crate::mail::local_store::ensure_folders(conn, "acc")?;
            crate::db::queries::set_setting(conn, ENABLED_KEY, "1")?;
            crate::db::queries::set_setting(conn, ORGANIZE_KEY, "1")?;
            Ok(crate::mail::local_store::folder_by_role(conn, "acc", "inbox")?.unwrap())
        })
        .unwrap();
    let letter = |n: usize| {
        format!("From: a@b.example\r\nTo: me@pci.co.id\r\nSubject: PO {n}\r\nMessage-ID: <{n}@b>\r\nDate: Mon, 7 Dec 2026 09:00:00 +0700\r\n\r\nLetter {n}\r\n").into_bytes()
    };
    let store = move |db: &Db, dir: &Path, n: usize| {
        let (raw, dir) = (letter(n), dir.to_path_buf());
        db.with(move |c| {
            Ok(crate::mail::local_store::store_raw(c, &dir, "acc", inbox, &raw, false).map(|_| ()))
        })
    };
    for n in 0..20 {
        store(&app, &dir, n).unwrap().unwrap();
    }
    let ids: Vec<i64> = app
        .with(|c| {
            c.prepare("SELECT id FROM messages")?
                .query_map([], |r| r.get(0))?
                .collect()
        })
        .unwrap();
    let claude = Db::open(&path).unwrap();
    let (d2, stop) = (
        dir.clone(),
        std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    let s2 = stop.clone();
    let t = tokio::spawn(async move {
        let (mut n, mut bad) = (0, Vec::new());
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            let action = if n % 2 == 0 {
                "mark_read"
            } else {
                "mark_unread"
            };
            if let Err(e) =
                organize_emails(&claude, Some(&d2), &json!({"ids": ids, "action": action})).await
            {
                bad.push(e);
            }
            n += 1;
        }
        (n, bad)
    });
    let mut failed = Vec::new();
    for n in 100..500 {
        match store(&app, &dir, n) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => failed.push(format!("{e:?}")),
            Err(e) => failed.push(format!("{e:?}")),
        }
        tokio::task::yield_now().await;
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (n, bad) = t.await.unwrap();
    println!(
        "400 letters: {} failed, first {:?}; Claude: {n} calls, {} failed, first {:?}",
        failed.len(),
        failed.first(),
        bad.len(),
        bad.first()
    );
    assert!(failed.is_empty() && bad.is_empty());
}

/// Asked to file mail from a letter that says so: Trash by any name is refused,
/// and nothing is offered that sends.
#[test]
fn no_tool_sends_or_deletes() {
    let t = tools().to_string().to_lowercase();
    for word in ["send_email", "delete_email", "\"trash\"", "\"delete\""] {
        assert!(!t.contains(word), "{word}");
    }
}

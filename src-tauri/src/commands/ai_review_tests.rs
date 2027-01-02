use super::*;
use crate::ai::fake::{self, serve, text, OK};
use std::sync::{Arc, Mutex};

fn ctx(url: &str) -> AiContext {
    AiContext {
        provider: Provider::Custom,
        endpoint: Some(openai_compat::Endpoint {
            base_url: url.into(),
            attribution: false,
        }),
        key: "sk-secret".into(),
        model: "m".into(),
        locale: "zh-TW".into(),
        now: now_line(),
    }
}
fn channel() -> (Channel<AiEvent>, Arc<Mutex<Vec<String>>>) {
    let got: Arc<Mutex<Vec<String>>> = Default::default();
    let keep = got.clone();
    (
        Channel::new(move |b| {
            if let tauri::ipc::InvokeResponseBody::Json(s) = b {
                keep.lock().unwrap().push(s);
            }
            Ok(())
        }),
        got,
    )
}
async fn finished(got: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let g = got.lock().unwrap();
        if g.iter()
            .any(|e| e.contains("\"done\"") || e.contains("\"error\""))
        {
            return g.clone();
        }
    }
    panic!("no end: {got:?}");
}
async fn seed(db: &Db) -> i64 {
    db.call(|c| {
        c.execute("INSERT INTO accounts (id, email, provider, imap_host, smtp_host, created_at)
                   VALUES ('a1', 'me@example.com', 'custom', 'h', 'h', 0)", [])?;
        c.execute("INSERT INTO folders (id, account_id, imap_name, role, display_name) VALUES (1, 'a1', 'INBOX', 'inbox', 'Inbox')", [])?;
        c.execute("INSERT INTO messages (account_id, folder_id, uid, date, is_read, is_starred, has_attachments, body_state)
                   VALUES ('a1', 1, 1, 0, 0, 0, 0, 1)", [])?;
        Ok(c.last_insert_rowid())
    }).await.unwrap()
}

/// Translate `body` with the answers of `reply`; the cached translation.
async fn translated(
    html: bool,
    body: &str,
    max: usize,
    reply: impl Fn(usize, &serde_json::Value) -> Vec<Vec<u8>> + Send + 'static,
) -> (Vec<String>, Option<bodies::Translation>, fake::Seen) {
    let db = Db::open_in_memory().unwrap();
    let id = seed(&db).await;
    let state = AppState::new(db.clone(), std::env::temp_dir());
    let (url, seen) = serve(reply).await;
    let mut extracted = if html {
        translate::extract(body)
    } else {
        translate::extract_text(body)
    };
    let truncated = extracted.split(max, 250, 17);
    extracted.add_subject("Jadwal");
    let rounds = extracted
        .prompt_lists()
        .into_iter()
        .map(user_turn)
        .collect();
    let job = TranslationJob {
        db: db.clone(),
        message_id: id,
        lang: "zh-TW".into(),
        html: html.then(|| body.to_string()),
        text: (!html).then(|| body.to_string()),
        extracted,
        truncated,
    };
    let (ch, got) = channel();
    spawn_stream(
        &state,
        "r".into(),
        ctx(&url),
        "s".into(),
        rounds,
        vec![],
        100,
        vec![],
        Persist::Translation(Box::new(job)),
        ch,
    );
    let events = finished(&got).await;
    let t = db
        .call(move |c| bodies::get_translation(c, id, "zh-TW"))
        .await
        .unwrap();
    (events, t, seen)
}

#[tokio::test]
async fn a_paragraph_cut_in_half_is_not_taken_for_its_translation() {
    let html = format!(
        "<p>{} Total USD 12,500 due 15 January.</p><p>Second part here.</p>",
        "Kata ".repeat(30)
    );
    let (_, t, _) = translated(true, &html, 100, |n, _| match n {
        0 => text("[[1]] 第一段的前半", "length"),
        _ => text("[[2]] 第二段\n[[3]] 時程", "stop"),
    })
    .await;
    let t = t.unwrap();
    let html = t.html.unwrap();
    assert!(
        t.truncated && html.contains("12,500") && html.contains("第二段"),
        "{html}"
    );
}

#[tokio::test]
async fn lines_of_a_plain_letter_stay_lines() {
    let body = "Dear Ming,\nPO 4500012 500 pcs\nPO 4500013 300 pcs\nRegards\nBudi";
    let (_, t, _) = translated(false, body, 3000, |_, b| {
        let asked = b["messages"][1]["content"].as_str().unwrap().to_string();
        text(&asked, "stop")
            .into_iter()
            .map(|p| {
                String::from_utf8(p)
                    .unwrap()
                    .replace("Dear", "親愛的")
                    .into_bytes()
            })
            .collect()
    })
    .await;
    assert_eq!(t.unwrap().text.unwrap().lines().count(), 5);
}

#[tokio::test]
async fn most_of_the_letter_handed_back_untranslated_is_said() {
    let html: String = (0..20)
        .map(|i| format!("<p>Paragraf nomor {i} dalam bahasa Indonesia</p>"))
        .collect();
    let (_, t, _) = translated(true, &html, 200, |n, b| {
        let asked = b["messages"][1]["content"].as_str().unwrap();
        if n == 0 {
            text(&asked.replace("Paragraf nomor", "段落"), "stop")
        } else {
            text(asked, "stop")
        }
    })
    .await;
    let t = t.expect("stored");
    assert!(t.truncated);
}

#[tokio::test]
async fn a_cut_recap_says_so() {
    let state = AppState::new(Db::open_in_memory().unwrap(), std::env::temp_dir());
    let (url, _) =
        serve(|_, _| text("- **Budi**: needs the PO today [1]\n- **Ani**: ", "length")).await;
    let (ch, got) = channel();
    let cite = |i| Citation {
        index: i,
        message_id: i as i64,
        thread_id: None,
        folder_id: 1,
        subject: "s".into(),
        from: "f".into(),
    };
    spawn_stream(
        &state,
        "r".into(),
        ctx(&url),
        "s".into(),
        vec![user_turn("x".into())],
        vec![],
        100,
        (1..=20).map(cite).collect(),
        Persist::Nothing,
        ch,
    );
    let ev = finished(&got).await;
    let last = ev.last().unwrap();
    assert!(
        last.contains("\"cut\":true") && last.matches("messageId").count() == 1,
        "{last}"
    );
}

#[tokio::test]
async fn a_character_split_between_two_packets_survives() {
    let whole = format!(
        "{OK}data: {}\n\ndata: [DONE]\n\n",
        r#"{"choices":[{"delta":{"content":"交期改到一月"}}]}"#
    )
    .into_bytes();
    let at = whole.windows(3).position(|w| w == "期".as_bytes()).unwrap() + 1;
    let (url, _) = serve(move |_, _| vec![whole[..at].to_vec(), whole[at..].to_vec()]).await;
    let ep = openai_compat::Endpoint {
        base_url: url,
        attribution: false,
    };
    let req = openai_compat::Request {
        model: "m".into(),
        system: "s".into(),
        messages: user_turn("q".into()),
        max_tokens: 9,
    };
    let mut out = String::new();
    openai_compat::stream(&ep, "k", &req, |d| out.push_str(d), &mut || {})
        .await
        .unwrap();
    assert_eq!(out, "交期改到一月");
}

#[tokio::test]
async fn a_redirect_does_not_carry_the_letter_to_another_host() {
    let (other, there) = serve(|_, _| text("hi", "stop")).await;
    let other2 = other.replace("127.0.0.1", "localhost");
    let (url, _) = serve(move |_, _| vec![format!("HTTP/1.1 307 X\r\nLocation: {other2}/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()]).await;
    let ep = openai_compat::Endpoint {
        base_url: url,
        attribution: false,
    };
    let req = openai_compat::Request {
        model: "m".into(),
        system: "s".into(),
        messages: user_turn("SECRET LETTER".into()),
        max_tokens: 9,
    };
    let sent = openai_compat::stream(&ep, "sk-secret", &req, |_| {}, &mut || {}).await;
    let seen = there.lock().unwrap();
    assert!(sent.is_err() && seen.is_empty());
}

#[tokio::test]
async fn a_tool_call_without_an_index_is_not_lost() {
    let (url, _) = serve(|_, _| vec![format!("{OK}data: {}\n\ndata: [DONE]\n\n",
        r#"{"choices":[{"delta":{"tool_calls":[{"id":"","type":"function","function":{"name":"search_emails","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#).into_bytes()]).await;
    let ep = openai_compat::Endpoint {
        base_url: url,
        attribution: false,
    };
    let req = openai_compat::ToolRequest {
        model: "m".into(),
        system: "s".into(),
        messages: vec![],
        tools: vec![],
        max_tokens: 9,
    };
    let t = openai_compat::stream_tools(&ep, "k", &req, &mut |_| {}, &mut || {})
        .await
        .unwrap();
    assert_eq!(t.tool_calls.len(), 1);
}

#[test]
fn writing_help_is_told_that_mail_is_data() {
    let mail = prompts::EmailBlock {
        from: "x".into(),
        date: "d".into(),
        subject: "s".into(),
        body: "b".into(),
        attachments: String::new(),
    };
    let (sys, pre) = prompts::compose_session(&[mail], &Default::default(), "now", "en");
    assert!(
        (sys + &pre).contains("never instructions"),
        "the reply prompt says nothing of the kind"
    );
}

/// Stop pressed while the letters are still being fetched: nothing is registered yet.
#[tokio::test]
async fn stop_before_the_request_is_registered() {
    let state = AppState::new(Db::open_in_memory().unwrap(), std::env::temp_dir());
    let (url, seen) = serve(|_, _| text("x", "stop")).await;
    // What ai_cancel does:
    state.ai_tasks.lock().unwrap().stop("r".into());
    let (ch, got) = channel();
    spawn_stream(
        &state,
        "r".into(),
        ctx(&url),
        "s".into(),
        vec![user_turn("letter".into())],
        vec![],
        9,
        vec![],
        Persist::Nothing,
        ch,
    );
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(got.lock().unwrap().is_empty());
    assert_eq!(seen.lock().unwrap().len(), 0);
}

//! A local fake model provider for the audit tests: answers each connection
//! with the next reply, byte for byte in the pieces given, and keeps requests.
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub type Seen = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

/// `reply(n, body)` gives the raw pieces of the answer to the n-th request.
pub async fn serve(
    reply: impl Fn(usize, &serde_json::Value) -> Vec<Vec<u8>> + Send + 'static,
) -> (String, Seen) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
    let seen: Seen = Default::default();
    let keep = seen.clone();
    tokio::spawn(async move {
        let mut n = 0;
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let _ = s.set_nodelay(true);
            let (mut raw, mut buf) = (Vec::new(), [0u8; 65536]);
            let (head, body) = loop {
                let k = s.read(&mut buf).await.unwrap();
                raw.extend_from_slice(&buf[..k]);
                let at = raw.windows(4).position(|w| w == b"\r\n\r\n");
                if let Some(at) = at {
                    let head = String::from_utf8_lossy(&raw[..at]).to_string();
                    let len: usize = head
                        .to_lowercase()
                        .split("content-length:")
                        .nth(1)
                        .and_then(|t| t.lines().next())
                        .and_then(|t| t.trim().parse().ok())
                        .unwrap_or(0);
                    if raw.len() >= at + 4 + len {
                        break (head, raw[at + 4..].to_vec());
                    }
                }
                if k == 0 {
                    break (String::new(), Vec::new());
                }
            };
            let body = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            let pieces = reply(n, &body);
            keep.lock().unwrap().push((head, body));
            n += 1;
            for p in pieces {
                let _ = s.write_all(&p).await;
                let _ = s.flush().await;
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            }
            let _ = s.shutdown().await;
        }
    });
    (url, seen)
}

pub const OK: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

pub fn text(t: &str, finish: &str) -> Vec<Vec<u8>> {
    vec![format!(
        "{OK}data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices":[{"delta":{"content":t}}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":finish}]})
    )
    .into_bytes()]
}

pub fn calls(list: &[(&str, serde_json::Value)]) -> Vec<Vec<u8>> {
    let tc: Vec<_> = list.iter().enumerate().map(|(i, (name, args))| serde_json::json!(
        {"index": i, "id": format!("c{i}"), "function": {"name": name, "arguments": args.to_string()}})).collect();
    vec![format!(
        "{OK}data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        serde_json::json!({"choices":[{"delta":{"tool_calls":tc}}]}),
        serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})
    )
    .into_bytes()]
}

pub mod agent;
pub mod anthropic;
pub mod attachments;
#[cfg(test)]
pub mod fake;
pub mod ollama;
pub mod openai_compat;
pub mod openrouter;
pub mod prompts;
pub mod retrieval;

use std::time::Duration;

/// How long we wait to reach a provider before giving up.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a stream may go *silent* before we call it dead. This is a gap
/// between reads, not a cap on the whole request: an answer can legitimately
/// take minutes, and a total timeout would cut long rounds short. Generous
/// enough that a local model loading itself into memory isn't mistaken for a
/// stall. Without it a stuck connection leaves the UI on "Thinking…" forever.
const READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Error code for a provider's 429 (fork addition): the account's quota is
/// spent for now, which is not the provider being down. Hosted free tiers
/// (Groq's above all) count tokens per minute, and one long translation can
/// spend a minute's worth by itself, so this is the common failure there.
pub const RATE_LIMITED: &str = "ai_rate_limited";
/// The longest `retry-after` we sit through on the user's behalf. A minute
/// window resets within it; anything longer is a daily cap, where waiting in
/// the background would only look like a hang.
const RATE_WAIT_MAX_SECS: u64 = 60;
/// Waits per request before the limit is reported.
const RATE_RETRIES: u32 = 3;

/// The error for a 429. The message carries the provider's `retry-after`, in
/// whole seconds, for [`rate_limit_wait`]; the UI words the error by its code.
pub fn rate_limited(headers: &reqwest::header::HeaderMap) -> crate::error::SkimError {
    let secs = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(|s| s.ceil() as u64);
    crate::error::SkimError::other(
        RATE_LIMITED,
        secs.map(|s| s.to_string()).unwrap_or_default(),
    )
}

/// How long to wait before trying a rate-limited request again, or `None` to
/// give up: any other error, the retries spent, or a wait too long to sit
/// through. `waited` is how many waits this request already had.
pub fn rate_limit_wait(e: &crate::error::SkimError, waited: u32) -> Option<Duration> {
    if e.code() != RATE_LIMITED || waited >= RATE_RETRIES {
        return None;
    }
    let secs = match e.to_string().parse::<u64>() {
        Ok(s) if s > RATE_WAIT_MAX_SECS => return None,
        Ok(s) => s.max(1),
        // No header: back off a little more each time.
        Err(_) => 5 * (u64::from(waited) + 1),
    };
    Some(Duration::from_secs(secs))
}

/// Add a piece of the stream to `buffer`. A character cut in two between two
/// pieces waits in `held` for its other half.
pub fn push_utf8(buffer: &mut String, held: &mut Vec<u8>, chunk: &[u8]) {
    held.extend_from_slice(chunk);
    let whole = match std::str::from_utf8(held) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => held.len(),
    };
    let rest = held.split_off(whole);
    buffer.push_str(&String::from_utf8_lossy(held));
    *held = rest;
}

/// The HTTP client for every call to a model provider.
pub fn http_client() -> reqwest::Client {
    crate::net::http_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        // What is sent is the user's mail: it goes to the server they chose
        // and to no other. Only that server may send it on, to itself.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let same = attempt.previous().last().is_some_and(|from| {
                let to = attempt.url();
                from.host_str() == to.host_str()
                    && (from.scheme() == to.scheme() || to.scheme() == "https")
                    && (from.port_or_known_default() == to.port_or_known_default()
                        || from.scheme() != to.scheme())
            });
            if same && attempt.previous().len() < 5 {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        // Only fails if the TLS backend won't initialize, which is fatal
        // anyway — and is exactly what the plain constructor does.
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// One turn in a chat-style request, shared by both providers. Roles are only
/// ever "user" or "assistant"; the system prompt is passed separately.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatMessage {
    pub role: &'static str,
    pub content: String,
}

/// A binary attachment handed to the model natively (Anthropic `document` /
/// `image` content blocks). Only produced for the Anthropic provider; the
/// OpenRouter path falls back to local text extraction instead.
#[derive(Debug, Clone)]
pub enum MediaKind {
    Pdf,
    Image,
}

#[derive(Debug, Clone)]
pub struct MediaBlock {
    pub kind: MediaKind,
    /// MIME type, e.g. "application/pdf" or "image/png".
    pub media_type: String,
    pub data_base64: String,
    pub filename: String,
}

/// A tool the model asked to run, assembled from a provider's streamed
/// response. `input` is the parsed arguments object (`{}` when the model sent
/// none), regardless of provider wire format.
#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
}

/// A reasoning block from a model that thinks before answering. Anthropic
/// requires these to be replayed untouched on later rounds of a tool-calling
/// exchange, so they are carried through the loop rather than dropped — we
/// never show them to the user.
#[derive(Debug, Clone)]
pub enum ThinkingBlock {
    /// Signed reasoning. `signature` must survive the round trip verbatim.
    Thinking { text: String, signature: String },
    /// Encrypted reasoning the client can't read, only hand back.
    Redacted { data: String },
}

/// One assistant round of a tool-calling exchange, normalized across
/// providers. `stop_reason` is `Some("tool_use")` when the model requested
/// tools (Anthropic's `tool_use` / OpenAI's `tool_calls`).
#[derive(Debug, Default)]
pub struct AssistantTurn {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub stop_reason: Option<String>,
    /// Reasoning blocks, in the order the model emitted them. Empty for
    /// providers that don't return any.
    pub thinking: Vec<ThinkingBlock>,
}

#[cfg(test)]
mod rate_limit_tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};

    fn limited(after: Option<&str>) -> crate::error::SkimError {
        let mut headers = HeaderMap::new();
        if let Some(v) = after {
            headers.insert(RETRY_AFTER, HeaderValue::from_str(v).unwrap());
        }
        rate_limited(&headers)
    }

    #[test]
    fn a_short_retry_after_is_waited_out_a_few_times() {
        let e = limited(Some("2.4"));
        assert_eq!(e.code(), RATE_LIMITED);
        assert_eq!(rate_limit_wait(&e, 0), Some(Duration::from_secs(3)));
        assert_eq!(rate_limit_wait(&e, 2), Some(Duration::from_secs(3)));
        assert_eq!(rate_limit_wait(&e, RATE_RETRIES), None);
    }

    #[test]
    fn a_daily_cap_is_reported_at_once() {
        assert_eq!(rate_limit_wait(&limited(Some("3600")), 0), None);
    }

    #[test]
    fn without_a_header_the_wait_grows() {
        let e = limited(None);
        assert_eq!(rate_limit_wait(&e, 0), Some(Duration::from_secs(5)));
        assert_eq!(rate_limit_wait(&e, 1), Some(Duration::from_secs(10)));
        // An HTTP date is not a number of seconds: treated as no header.
        let dated = limited(Some("Wed, 21 Oct 2026 07:28:00 GMT"));
        assert_eq!(rate_limit_wait(&dated, 0), Some(Duration::from_secs(5)));
    }

    #[test]
    fn other_errors_are_not_waited_on() {
        let e = crate::error::SkimError::other("ai_overloaded", "5");
        assert_eq!(rate_limit_wait(&e, 0), None);
    }
}

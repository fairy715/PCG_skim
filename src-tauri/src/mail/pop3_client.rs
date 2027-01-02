//! Minimal POP3 client (RFC 1939 + STLS from RFC 2595, UIDL, CAPA).
//!
//! Fork addition — upstream Skim is IMAP-only. POP3 is a download protocol:
//! there are no folders and no flags, so this client does exactly four things
//! after login — list the maildrop (`UIDL`), size it (`LIST`), download a
//! message (`RETR`) and leave (`QUIT`). Nothing is ever deleted from the
//! server.
//!
//! Port 995 gets implicit TLS from the first byte; every other port starts in
//! plaintext and must upgrade with STLS before the password is sent — a server
//! that can't is refused rather than handed credentials in the clear.

use crate::error::{Result, SkimError};
use crate::mail::imap_client::Credentials;
use base64::Engine;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
/// One command/response round trip that carries no message data.
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// The first word on a message asked for. Some servers read (or scan) all of
/// a large one before they answer.
const RETR_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// The headers of one message.
const MAX_HEADER_BYTES: usize = 1024 * 1024;
/// Silence allowed between two lines of a message being downloaded. A gap
/// leash rather than a total: a 30 MB attachment on a slow link is legitimate.
const LINE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// A status line longer than this is not POP3 (RFC 2449 caps it at 512).
const MAX_STATUS_LINE: usize = 4096;
/// Refuse to buffer a single message beyond this; nothing sane is larger.
const MAX_MESSAGE_BYTES: usize = 150 * 1024 * 1024;
/// The maildrop listing: about 400,000 entries at RFC 1939's longest ids.
const MAX_LISTING_BYTES: usize = 32 * 1024 * 1024;
/// The capability list.
const MAX_CAPA_BYTES: usize = 64 * 1024;
/// A whole download, however steadily the server trickles it: the per-line
/// leash alone would let a server keep one RETR going indefinitely, and the
/// account's outgoing mail waits behind the pass.
const RETR_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
/// A whole listing or capability response.
const LISTING_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5 * 60);

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// One entry of the maildrop listing: the session-local message number and the
/// server's stable unique id for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub number: u32,
    pub uidl: String,
}

pub struct Pop3<S> {
    io: BufReader<S>,
}

/// Port 995 is POP3S (TLS from the first byte); anything else upgrades via STLS.
fn uses_implicit_tls(port: u16) -> bool {
    port == 995
}

fn proto(message: impl Into<String>) -> SkimError {
    SkimError::other("pop3", message)
}

fn network(message: impl Into<String>) -> SkimError {
    SkimError::other("network", message)
}

/// Make room in `buf` by doubling, never past `limit` bytes of capacity, so
/// the last step up cannot overshoot the cap by half again.
fn grow_within(buf: &mut Vec<u8>, limit: usize) {
    const MIN_SPARE: usize = 4096;
    if buf.capacity() - buf.len() >= MIN_SPARE || buf.capacity() >= limit {
        return;
    }
    let target = (buf.capacity() * 2).max(8192).min(limit);
    buf.reserve_exact(target - buf.len());
}

impl<S: Stream> Pop3<S> {
    /// Wrap an already-connected stream. The greeting has not been read yet.
    pub fn new(stream: S) -> Self {
        Self {
            io: BufReader::new(stream),
        }
    }

    fn into_inner(self) -> S {
        // Dropping the read buffer is safe where this is used (STLS): after the
        // +OK the server stays silent until the client opens the handshake.
        self.io.into_inner()
    }

    /// Read one CRLF-terminated line of at most `max` bytes, without its line
    /// ending. The cap applies while reading: a server that never sends a line
    /// break must not be able to fill memory before the length is checked.
    async fn read_line(&mut self, leash: std::time::Duration, max: usize) -> Result<Vec<u8>> {
        let mut line = Vec::new();
        // Room for the CRLF on top of `max`, plus one byte to notice overflow.
        let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(3);
        let mut capped = (&mut self.io).take(limit);
        let n = tokio::time::timeout(leash, capped.read_until(b'\n', &mut line))
            .await
            .map_err(|_| network("the POP3 server stopped responding"))?
            .map_err(|e| network(format!("POP3 connection failed: {e}")))?;
        if n == 0 {
            return Err(network("the POP3 server closed the connection"));
        }
        if !line.ends_with(b"\n") && line.len() as u64 >= limit {
            return Err(proto("the server sent an oversized line"));
        }
        if line.ends_with(b"\n") {
            line.pop();
            if line.ends_with(b"\r") {
                line.pop();
            }
        }
        Ok(line)
    }

    /// Read a status line and return the text after `+OK`; `-ERR` is an error.
    async fn read_status(&mut self) -> Result<String> {
        self.read_status_within(COMMAND_TIMEOUT).await
    }

    async fn read_status_within(&mut self, leash: std::time::Duration) -> Result<String> {
        let line = self.read_line(leash, MAX_STATUS_LINE).await?;
        if line.len() > MAX_STATUS_LINE {
            return Err(proto("the server sent an oversized status line"));
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        if let Some(rest) = text.strip_prefix("+OK") {
            Ok(rest.trim().to_string())
        } else if let Some(rest) = text.strip_prefix("-ERR") {
            Err(proto(rest.trim().to_string()))
        } else {
            // Neither yes nor no: what comes next cannot be trusted either.
            Err(SkimError::other(
                "pop3_garbled",
                format!("unexpected reply: {text}"),
            ))
        }
    }

    async fn send(&mut self, command: &str) -> Result<()> {
        let io = self.io.get_mut();
        let write = async {
            io.write_all(command.as_bytes()).await?;
            io.write_all(b"\r\n").await?;
            io.flush().await
        };
        tokio::time::timeout(COMMAND_TIMEOUT, write)
            .await
            .map_err(|_| network("the POP3 server stopped accepting data"))?
            .map_err(|e| network(format!("POP3 connection failed: {e}")))
    }

    async fn command(&mut self, command: &str) -> Result<String> {
        self.send(command).await?;
        self.read_status().await
    }

    /// Read a multi-line response body of at most `max` bytes up to the lone
    /// `.` terminator, undoing dot-stuffing. Lines are rejoined with CRLF, as
    /// they were on the wire. The whole read must finish within `deadline`.
    ///
    /// Lines are read straight into the body and cleaned up in place, and the
    /// body grows by doubling only up to the cap: a server sending a body of
    /// `max` bytes costs about `max` of memory, not the three to four times a
    /// line buffer plus a doubling body would.
    async fn read_multiline(
        &mut self,
        max: usize,
        deadline: std::time::Duration,
    ) -> Result<Vec<u8>> {
        // Room for one stuffed dot and a CRLF past the cap while a line is
        // being looked at.
        let limit = max.saturating_add(3);
        let read = async {
            let mut out: Vec<u8> = Vec::new();
            loop {
                let start = out.len();
                // A line may take several reads when the body has to grow.
                loop {
                    grow_within(&mut out, limit);
                    let spare = out.capacity() - out.len();
                    if spare == 0 {
                        return Err(proto("message is too large to download"));
                    }
                    let mut capped = (&mut self.io).take(spare as u64);
                    let n = tokio::time::timeout(LINE_TIMEOUT, capped.read_until(b'\n', &mut out))
                        .await
                        .map_err(|_| network("the POP3 server stopped responding"))?
                        .map_err(|e| network(format!("POP3 connection failed: {e}")))?;
                    if n == 0 {
                        return Err(network("the POP3 server closed the connection"));
                    }
                    if out.ends_with(b"\n") {
                        break;
                    }
                }
                out.pop();
                if out.ends_with(b"\r") {
                    out.pop();
                }
                if &out[start..] == b"." {
                    out.truncate(start);
                    return Ok(out);
                }
                if out.get(start) == Some(&b'.') {
                    out.remove(start);
                }
                if out.len() + 2 > max {
                    return Err(proto("message is too large to download"));
                }
                grow_within(&mut out, limit);
                out.extend_from_slice(b"\r\n");
            }
        };
        tokio::time::timeout(deadline, read)
            .await
            // Not a `network` error: it is this message that cannot be
            // fetched in time, and it counts against the message (see
            // `pop3::note_failure`) rather than stalling every pass.
            .map_err(|_| SkimError::other("pop3_slow", "the POP3 server is sending too slowly"))?
    }

    pub async fn read_greeting(&mut self) -> Result<()> {
        self.read_status().await.map(|_| ())
    }

    /// Capability names, upper-cased (`STLS`, `UIDL`, `USER`, …). A server
    /// without CAPA answers `-ERR`; that reads as "no capabilities".
    pub async fn capabilities(&mut self) -> Result<Vec<String>> {
        self.send("CAPA").await?;
        match self.read_status().await {
            Ok(_) => {}
            Err(e) if e.code() == "pop3" => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
        let body = self
            .read_multiline(MAX_CAPA_BYTES, LISTING_DEADLINE)
            .await?;
        Ok(String::from_utf8_lossy(&body)
            .lines()
            .filter_map(|l| l.split_whitespace().next())
            .map(|c| c.to_ascii_uppercase())
            .collect())
    }

    /// USER/PASS. A refusal is an `auth` error so the UI can say "wrong
    /// password" rather than show protocol noise.
    pub async fn login(&mut self, user: &str, password: &str) -> Result<()> {
        if user.contains(['\r', '\n']) || password.contains(['\r', '\n']) {
            return Err(SkimError::other(
                "auth",
                "sign-in failed: invalid characters",
            ));
        }
        let as_auth = |e: SkimError| match e.code() {
            // "Not now" (RFC 2449, RFC 3206): the mailbox is open on another
            // device, or the server is busy. The password is not at fault.
            "pop3" if says_later(&e.to_string()) => SkimError::other("network", e.to_string()),
            "pop3" => crate::mail::imap_client::password_login_error(e),
            _ => e,
        };
        self.command(&format!("USER {user}"))
            .await
            .map_err(as_auth)?;
        self.command(&format!("PASS {password}"))
            .await
            .map_err(as_auth)?;
        Ok(())
    }

    /// SASL XOAUTH2 (Microsoft 365 / Exchange Online). The command and the
    /// encoded token go in two steps, as Exchange expects for POP3. A refusal
    /// may come as a `+` challenge carrying the JSON error first; the client
    /// answers it with an empty line and then reads the final `-ERR`.
    pub async fn authenticate_xoauth2(&mut self, user: &str, token: &str) -> Result<()> {
        if user.contains(['\r', '\n']) || token.contains(['\r', '\n']) {
            return Err(SkimError::other(
                "auth",
                "sign-in failed: invalid characters",
            ));
        }
        self.send("AUTH XOAUTH2").await?;
        let ready = self.read_reply().await?;
        if !ready.starts_with('+') || ready.starts_with("+OK") {
            return Err(oauth_login_error(&ready));
        }
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("user={user}\x01auth=Bearer {token}\x01\x01"));
        self.send(&auth).await?;
        let reply = self.read_reply().await?;
        if reply.starts_with("+OK") {
            return Ok(());
        }
        if reply.starts_with('+') {
            // The error challenge; the server waits for an empty answer.
            self.send("").await?;
            let last = self.read_reply().await?;
            if last.starts_with("+OK") {
                return Ok(());
            }
            return Err(oauth_login_error(&format!("{reply} {last}")));
        }
        Err(oauth_login_error(&reply))
    }

    /// One reply line as text, whatever it starts with (`+OK`, `-ERR` or a
    /// SASL `+` continuation).
    async fn read_reply(&mut self) -> Result<String> {
        let line = self.read_line(COMMAND_TIMEOUT, MAX_STATUS_LINE).await?;
        if line.len() > MAX_STATUS_LINE {
            return Err(proto("the server sent an oversized status line"));
        }
        Ok(String::from_utf8_lossy(&line).into_owned())
    }

    /// The whole maildrop as `(message number, unique id)`.
    pub async fn uidl(&mut self) -> Result<Vec<Listing>> {
        self.command("UIDL").await.map_err(|e| match e.code() {
            "pop3" => SkimError::other(
                "pop3_no_uidl",
                "this POP3 server does not support UIDL, which is needed to tell \
                 new mail from mail already downloaded",
            ),
            _ => e,
        })?;
        let body = self
            .read_multiline(MAX_LISTING_BYTES, LISTING_DEADLINE)
            .await?;
        Ok(parse_uidl(&body))
    }

    /// Download one message in full.
    pub async fn retr(&mut self, number: u32) -> Result<Vec<u8>> {
        self.send(&format!("RETR {number}")).await?;
        // A plain "no" is not about this message as long as it may be the
        // server's own trouble.
        self.read_status_within(RETR_REPLY_TIMEOUT)
            .await
            .map_err(|e| match e.code() {
                "pop3" => SkimError::other("pop3_refused", e.to_string()),
                _ => e,
            })?;
        self.read_multiline(MAX_MESSAGE_BYTES, RETR_DEADLINE).await
    }

    /// The headers of one message, or `None` when the server will not give
    /// them (TOP is optional). After an error the connection is out of step.
    pub async fn top(&mut self, number: u32) -> Result<Option<Vec<u8>>> {
        match self.command(&format!("TOP {number} 0")).await {
            Ok(_) => {}
            Err(e) if e.code() == "pop3" => return Ok(None),
            Err(e) => return Err(e),
        }
        self.read_multiline(MAX_HEADER_BYTES, RETR_REPLY_TIMEOUT)
            .await
            .map(Some)
    }

    /// Mark one message for removal. The server removes it only at a clean
    /// QUIT, so a dropped connection deletes nothing. Used only for mail that
    /// is already stored locally and was kept on the server for the days the
    /// user chose (fork addition).
    pub async fn dele(&mut self, number: u32) -> Result<()> {
        self.command(&format!("DELE {number}")).await.map(|_| ())
    }

    /// End the session; this is when the server removes what DELE marked.
    /// Whether the server has done what it was asked to: only now does it
    /// remove anything.
    pub async fn quit(&mut self) -> bool {
        self.command("QUIT").await.is_ok()
    }
}

/// Turn a refused XOAUTH2 sign-in into a user-facing error. Exchange Online
/// accepts the token but answers "not connected" when POP is switched off for
/// the mailbox — that is IT's switch, so it gets its own `pop3_disabled` code.
/// The base64 challenge, when there is one, is decoded so the message reads.
fn oauth_login_error(reply: &str) -> SkimError {
    let decoded: String = reply
        .split_whitespace()
        .map(|w| {
            base64::engine::general_purpose::STANDARD
                .decode(w)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or_else(|| w.to_string())
        })
        .collect::<Vec<_>>()
        .join(" ");
    if decoded.to_ascii_lowercase().contains("not connected") {
        SkimError::other(
            "pop3_disabled",
            "POP is turned off for this mailbox. Ask IT to enable POP for it \
             in the Exchange admin center.",
        )
    } else {
        let detail = decoded.trim_start_matches("-ERR").trim();
        SkimError::other("auth", format!("sign-in failed: {detail}"))
    }
}

/// Whether a refusal to sign in carries a code that means "try again later".
fn says_later(reply: &str) -> bool {
    let reply = reply.to_ascii_uppercase();
    ["[IN-USE]", "[LOGIN-DELAY]", "[SYS/TEMP]"]
        .iter()
        .any(|code| reply.contains(code))
}

fn parse_uidl(body: &[u8]) -> Vec<Listing> {
    String::from_utf8_lossy(body)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let number = parts.next()?.parse().ok()?;
            let uidl = parts.next()?.to_string();
            Some(Listing { number, uidl })
        })
        .collect()
}

pub type Session = Pop3<Box<dyn Stream>>;

async fn tcp_connect(host: &str, port: u16) -> Result<TcpStream> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| network(format!("connection to {host}:{port} timed out")))?
        .map_err(|e| network(format!("cannot reach {host}:{port}: {e}")))?;
    tcp.set_nodelay(true).ok();
    Ok(tcp)
}

async fn tls_handshake(
    host: &str,
    port: u16,
    tcp: TcpStream,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| SkimError::other("tls", e.to_string()))?;
    let connector = TlsConnector::from(Arc::new(crate::net::tls_config()?));
    tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
        .await
        .map_err(|_| SkimError::other("tls", format!("TLS handshake with {host} timed out")))?
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("InvalidContentType") || msg.contains("corrupt message") {
                SkimError::other(
                    "plaintext_port",
                    format!(
                        "{host}:{port} answered without encryption — this doesn't look \
                         like a TLS port. POP3 normally uses port 995, or 110 with STLS."
                    ),
                )
            } else {
                SkimError::other("tls", format!("TLS handshake with {host} failed: {msg}"))
            }
        })
}

/// Connect, secure the channel, and consume the greeting.
pub async fn connect(host: &str, port: u16) -> Result<Session> {
    let tcp = tcp_connect(host, port).await?;
    if uses_implicit_tls(port) {
        let tls = tls_handshake(host, port, tcp).await?;
        let mut session: Session = Pop3::new(Box::new(tls));
        session.read_greeting().await?;
        return Ok(session);
    }
    // Plaintext phase: greeting, CAPA and STLS only. Nothing sensitive is sent
    // before the handshake completes.
    let mut plain = Pop3::new(tcp);
    plain.read_greeting().await?;
    let caps = plain.capabilities().await?;
    if !caps.iter().any(|c| c == "STLS") {
        return Err(SkimError::other(
            "starttls_unsupported",
            format!(
                "{host}:{port} does not offer encryption (STLS). Skim will not send \
                 a password over an unencrypted connection — try port 995."
            ),
        ));
    }
    plain.command("STLS").await?;
    let tls = tls_handshake(host, port, plain.into_inner()).await?;
    // No second greeting after STLS.
    Ok(Pop3::new(Box::new(tls)))
}

/// Connect and sign in with a password.
pub async fn login(host: &str, port: u16, user: &str, password: &str) -> Result<Session> {
    let mut session = connect(host, port).await?;
    session.login(user, password).await?;
    Ok(session)
}

/// Connect and sign in with whichever credential the account holds.
pub async fn login_with(
    host: &str,
    port: u16,
    user: &str,
    credentials: &Credentials,
) -> Result<Session> {
    match credentials {
        Credentials::Password(password) => login(host, port, user, password).await,
        Credentials::OauthToken(token) => {
            let mut session = connect(host, port).await?;
            session.authenticate_xoauth2(user, token).await?;
            Ok(session)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// A scripted server: for each `(expected command, reply)` pair it reads
    /// one line, checks it, and writes the reply. `greeting` goes out first.
    async fn scripted(
        greeting: &'static str,
        script: Vec<(&'static str, &'static str)>,
    ) -> Pop3<tokio::io::DuplexStream> {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            server.write_all(greeting.as_bytes()).await.unwrap();
            for (expect, reply) in script {
                let mut got = Vec::new();
                let mut byte = [0u8; 1];
                while !got.ends_with(b"\r\n") {
                    if server.read(&mut byte).await.unwrap() == 0 {
                        return;
                    }
                    got.push(byte[0]);
                }
                assert_eq!(String::from_utf8_lossy(&got).trim_end(), expect);
                server.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        Pop3::new(client)
    }

    #[tokio::test]
    async fn signs_in_with_an_oauth_token() {
        let mut pop = scripted(
            "+OK ready\r\n",
            vec![
                ("AUTH XOAUTH2", "+ \r\n"),
                (
                    "dXNlcj1tZQFhdXRoPUJlYXJlciB0b2sBAQ==",
                    "+OK User successfully authenticated.\r\n",
                ),
            ],
        )
        .await;
        pop.read_greeting().await.unwrap();
        pop.authenticate_xoauth2("me", "tok").await.unwrap();
    }

    #[tokio::test]
    async fn an_oauth_refusal_challenge_is_answered_and_reported() {
        let mut pop = scripted(
            "+OK ready\r\n",
            vec![
                ("AUTH XOAUTH2", "+ \r\n"),
                ("dXNlcj1tZQFhdXRoPUJlYXJlciB0b2sBAQ==", "+ eyJzdGF0dXMiOiI0MDEiLCJzY2hlbWVzIjoiQmVhcmVyIiwic2NvcGUiOiJodHRwczovL291dGxvb2sub2ZmaWNlLmNvbS9QT1AuQWNjZXNzQXNVc2VyLkFsbCJ9\r\n"),
                ("", "-ERR Authentication failure: unknown user name or bad password.\r\n"),
            ],
        )
        .await;
        pop.read_greeting().await.unwrap();
        let e = pop.authenticate_xoauth2("me", "tok").await.unwrap_err();
        assert_eq!(e.code(), "auth");
        assert!(e.to_string().contains("POP.AccessAsUser.All"), "{e}");
    }

    #[tokio::test]
    async fn pop_switched_off_for_the_mailbox_has_its_own_code() {
        let mut pop = scripted(
            "+OK ready\r\n",
            vec![
                ("AUTH XOAUTH2", "+ \r\n"),
                (
                    "dXNlcj1tZQFhdXRoPUJlYXJlciB0b2sBAQ==",
                    "-ERR User is authenticated but not connected.\r\n",
                ),
            ],
        )
        .await;
        pop.read_greeting().await.unwrap();
        let e = pop.authenticate_xoauth2("me", "tok").await.unwrap_err();
        assert_eq!(e.code(), "pop3_disabled");
    }

    #[tokio::test]
    async fn logs_in_and_lists_the_maildrop() {
        let mut pop = scripted(
            "+OK ready\r\n",
            vec![
                ("USER me", "+OK\r\n"),
                ("PASS secret", "+OK logged in\r\n"),
                ("UIDL", "+OK\r\n1 abc\r\n2 def-2\r\n.\r\n"),
            ],
        )
        .await;
        pop.read_greeting().await.unwrap();
        pop.login("me", "secret").await.unwrap();
        let list = pop.uidl().await.unwrap();
        assert_eq!(
            list,
            vec![
                Listing {
                    number: 1,
                    uidl: "abc".into()
                },
                Listing {
                    number: 2,
                    uidl: "def-2".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_password_is_an_auth_error() {
        let mut pop = scripted(
            "+OK ready\r\n",
            vec![
                ("USER me", "+OK\r\n"),
                ("PASS nope", "-ERR bad password\r\n"),
            ],
        )
        .await;
        pop.read_greeting().await.unwrap();
        let e = pop.login("me", "nope").await.unwrap_err();
        assert_eq!(e.code(), "auth");
        assert!(e.to_string().contains("bad password"), "{e}");
    }

    #[tokio::test]
    async fn retr_undoes_dot_stuffing_and_keeps_line_endings() {
        let mut pop = scripted(
            "+OK ready\r\n",
            vec![(
                "RETR 3",
                "+OK 42 octets\r\nSubject: hi\r\n\r\n..leading dot\r\n.. \r\nlast\r\n.\r\n",
            )],
        )
        .await;
        pop.read_greeting().await.unwrap();
        let raw = pop.retr(3).await.unwrap();
        assert_eq!(
            String::from_utf8(raw).unwrap(),
            "Subject: hi\r\n\r\n.leading dot\r\n. \r\nlast\r\n"
        );
    }

    #[tokio::test]
    async fn a_server_without_capa_has_no_capabilities() {
        let mut pop = scripted("+OK ready\r\n", vec![("CAPA", "-ERR unknown command\r\n")]).await;
        pop.read_greeting().await.unwrap();
        assert!(pop.capabilities().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn capabilities_are_upper_cased_names() {
        let mut pop = scripted(
            "+OK ready\r\n",
            vec![("CAPA", "+OK\r\nstls\r\nUIDL\r\nSASL PLAIN LOGIN\r\n.\r\n")],
        )
        .await;
        pop.read_greeting().await.unwrap();
        assert_eq!(pop.capabilities().await.unwrap(), ["STLS", "UIDL", "SASL"]);
    }

    #[tokio::test]
    async fn a_server_without_uidl_gets_its_own_error_code() {
        let mut pop = scripted("+OK ready\r\n", vec![("UIDL", "-ERR not supported\r\n")]).await;
        pop.read_greeting().await.unwrap();
        assert_eq!(pop.uidl().await.unwrap_err().code(), "pop3_no_uidl");
    }

    #[tokio::test]
    async fn a_dropped_connection_is_a_network_error() {
        let (client, server) = tokio::io::duplex(1024);
        drop(server);
        let mut pop = Pop3::new(client);
        assert_eq!(pop.read_greeting().await.unwrap_err().code(), "network");
    }

    #[tokio::test]
    async fn a_busy_mailbox_is_not_a_wrong_password() {
        for (reply, code) in [
            (
                "-ERR [IN-USE] mailbox locked by another session\r\n",
                "network",
            ),
            ("-ERR [AUTH] wrong password\r\n", "auth"),
        ] {
            let mut pop = scripted(
                "+OK ready\r\n",
                vec![("USER me", "+OK\r\n"), ("PASS x", reply)],
            )
            .await;
            pop.read_greeting().await.unwrap();
            assert_eq!(pop.login("me", "x").await.unwrap_err().code(), code);
        }
    }

    #[tokio::test]
    async fn line_breaks_in_credentials_are_refused_before_sending() {
        let mut pop = scripted("+OK ready\r\n", vec![]).await;
        pop.read_greeting().await.unwrap();
        let e = pop.login("me\r\nDELE 1", "x").await.unwrap_err();
        assert_eq!(e.code(), "auth");
    }

    #[tokio::test]
    async fn an_endless_line_is_refused_without_reading_it_all() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            // A "greeting" that never ends: refused once it passes the cap,
            // not after the server stops sending.
            let chunk = vec![b'A'; 16 * 1024];
            while server.write_all(&chunk).await.is_ok() {}
        });
        let mut pop = Pop3::new(client);
        let err = pop.read_greeting().await.unwrap_err();
        assert_eq!(err.code(), "pop3");
    }

    #[tokio::test]
    async fn a_body_line_is_capped_by_the_room_left() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            server.write_all(b"short\r\n").await.unwrap();
            server.write_all(&[b'B'; 100]).await.unwrap();
            server.write_all(b"\r\n.\r\n").await.unwrap();
        });
        let mut pop = Pop3::new(client);
        let err = pop
            .read_multiline(64, std::time::Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "pop3");
    }

    #[tokio::test]
    async fn a_body_that_fits_its_cap_is_read() {
        let (client, mut server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            server.write_all(b"..dot\r\nend\r\n.\r\n").await.unwrap();
        });
        let mut pop = Pop3::new(client);
        let body = pop
            .read_multiline(12, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(body, b".dot\r\nend\r\n");
    }

    #[tokio::test]
    async fn a_trickling_server_runs_into_the_deadline() {
        let (client, mut server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            loop {
                if server.write_all(b"x\r\n").await.is_err() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        let mut pop = Pop3::new(client);
        let err = pop
            .read_multiline(MAX_MESSAGE_BYTES, std::time::Duration::from_millis(200))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "pop3_slow");
    }

    #[test]
    fn only_995_is_implicit_tls() {
        assert!(uses_implicit_tls(995));
        assert!(!uses_implicit_tls(110));
        assert!(!uses_implicit_tls(993));
    }

    #[test]
    fn malformed_uidl_lines_are_skipped() {
        let list = parse_uidl(b"1 a\r\nnonsense\r\n2\r\n3 c extra\r\n");
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].uidl, "c");
    }
}

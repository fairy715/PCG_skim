//! The little LDAP a company address book needs: sign in with a password,
//! search, sign off. Nothing else (fork addition).
//!
//! Written here rather than pulled in as a crate: a full LDAP client brings a
//! certificate parser and a second set of TLS plumbing for features (SASL,
//! paging, referral chasing, modify) an address lookup never uses. This
//! speaks LDAPv3 (RFC 4511) over the same rustls connector as IMAP and POP3.

use crate::error::{Result, SkimError};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// One request and its whole answer. A directory that takes longer than this
/// to find twenty people is not going to help anyone typing an address.
const REPLY_TIMEOUT: Duration = Duration::from_secs(8);
/// No single answer from an address lookup comes near this.
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// Result codes (RFC 4511 §4.1.9) this client tells apart.
pub const SUCCESS: i64 = 0;
pub const OPERATIONS_ERROR: i64 = 1;
pub const TIME_LIMIT_EXCEEDED: i64 = 3;
pub const SIZE_LIMIT_EXCEEDED: i64 = 4;
pub const REFERRAL: i64 = 10;
pub const NO_SUCH_OBJECT: i64 = 32;
pub const INVALID_CREDENTIALS: i64 = 49;

const START_TLS_OID: &str = "1.3.6.1.4.1.1466.20037";

// ---- BER ------------------------------------------------------------------

fn push_len(out: &mut Vec<u8>, len: usize) {
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let skip = bytes.iter().take_while(|b| **b == 0).count();
        out.push(0x80 | (bytes.len() - skip) as u8);
        out.extend_from_slice(&bytes[skip..]);
    }
}

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    push_len(&mut out, content.len());
    out.extend_from_slice(content);
    out
}

fn constructed(tag: u8, parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(tag, &parts.concat())
}

/// A non-negative INTEGER or ENUMERATED, in the fewest bytes.
fn int(tag: u8, value: u32) -> Vec<u8> {
    let bytes = u64::from(value).to_be_bytes();
    let mut start = 0;
    // Drop leading zero bytes, but keep one if the next byte would read as a
    // sign bit.
    while start < 7 && bytes[start] == 0 && bytes[start + 1] & 0x80 == 0 {
        start += 1;
    }
    tlv(tag, &bytes[start..])
}

fn octets(tag: u8, value: &[u8]) -> Vec<u8> {
    tlv(tag, value)
}

/// A search filter (RFC 4511 §4.5.1), only the shapes an address lookup uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    And(Vec<Filter>),
    Or(Vec<Filter>),
    /// `(attr=value)`
    Equal(String, String),
    /// `(attr=value*)`
    Prefix(String, String),
    /// `(attr=*)`
    Present(String),
}

impl Filter {
    fn encode(&self) -> Vec<u8> {
        match self {
            Filter::And(parts) => {
                constructed(0xa0, &parts.iter().map(Filter::encode).collect::<Vec<_>>())
            }
            Filter::Or(parts) => {
                constructed(0xa1, &parts.iter().map(Filter::encode).collect::<Vec<_>>())
            }
            Filter::Equal(attr, value) => constructed(
                0xa3,
                &[
                    octets(0x04, attr.as_bytes()),
                    octets(0x04, value.as_bytes()),
                ],
            ),
            Filter::Prefix(attr, value) => constructed(
                0xa4,
                &[
                    octets(0x04, attr.as_bytes()),
                    constructed(0x30, &[octets(0x80, value.as_bytes())]),
                ],
            ),
            Filter::Present(attr) => octets(0x87, attr.as_bytes()),
        }
    }
}

/// Reads one BER element after another out of a buffer.
struct Reader<'a> {
    buf: &'a [u8],
}

fn malformed(what: &str) -> SkimError {
    SkimError::other(
        "directory",
        format!("the directory sent a malformed {what}"),
    )
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The next element's tag and content.
    fn next(&mut self) -> Result<(u8, &'a [u8])> {
        let (&tag, rest) = self.buf.split_first().ok_or_else(|| malformed("reply"))?;
        if tag & 0x1f == 0x1f {
            return Err(malformed("tag"));
        }
        let (len, rest) = read_len(rest)?;
        if rest.len() < len {
            return Err(malformed("length"));
        }
        let (content, rest) = rest.split_at(len);
        self.buf = rest;
        Ok((tag, content))
    }

    fn expect(&mut self, tag: u8) -> Result<&'a [u8]> {
        match self.next()? {
            (t, content) if t == tag => Ok(content),
            _ => Err(malformed("element")),
        }
    }

    fn int(&mut self, tag: u8) -> Result<i64> {
        decode_int(self.expect(tag)?)
    }
}

/// A BER length from the front of `buf`, and what follows it.
fn read_len(buf: &[u8]) -> Result<(usize, &[u8])> {
    let (&first, rest) = buf.split_first().ok_or_else(|| malformed("length"))?;
    if first < 0x80 {
        return Ok((first as usize, rest));
    }
    let n = (first & 0x7f) as usize;
    // 0x80 is the indefinite form, which LDAP forbids; more than four length
    // bytes is no message this client would accept anyway.
    if n == 0 || n > 4 || rest.len() < n {
        return Err(malformed("length"));
    }
    let len = rest[..n]
        .iter()
        .fold(0usize, |acc, b| (acc << 8) | *b as usize);
    Ok((len, &rest[n..]))
}

fn decode_int(bytes: &[u8]) -> Result<i64> {
    if bytes.is_empty() || bytes.len() > 8 {
        return Err(malformed("number"));
    }
    let sign = if bytes[0] & 0x80 != 0 { -1i64 } else { 0 };
    Ok(bytes.iter().fold(sign, |acc, b| (acc << 8) | *b as i64))
}

// ---- messages ---------------------------------------------------------------

fn message(id: u32, op: Vec<u8>) -> Vec<u8> {
    constructed(0x30, &[int(0x02, id), op])
}

fn bind_request(id: u32, name: &str, password: &str) -> Vec<u8> {
    message(
        id,
        constructed(
            0x60,
            &[
                int(0x02, 3),
                octets(0x04, name.as_bytes()),
                octets(0x80, password.as_bytes()),
            ],
        ),
    )
}

fn start_tls_request(id: u32) -> Vec<u8> {
    message(
        id,
        constructed(0x77, &[octets(0x80, START_TLS_OID.as_bytes())]),
    )
}

/// How far below the base a search looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The base entry alone (reading the root DSE).
    Base = 0,
    /// The base and everything under it.
    Subtree = 2,
}

fn search_request(
    id: u32,
    base: &str,
    scope: Scope,
    filter: &Filter,
    attrs: &[&str],
    size_limit: u32,
) -> Vec<u8> {
    let attrs: Vec<Vec<u8>> = attrs.iter().map(|a| octets(0x04, a.as_bytes())).collect();
    message(
        id,
        constructed(
            0x63,
            &[
                octets(0x04, base.as_bytes()),
                int(0x0a, scope as u32),
                int(0x0a, 0), // never dereference aliases
                int(0x02, size_limit),
                int(0x02, REPLY_TIMEOUT.as_secs() as u32),
                tlv(0x01, &[0x00]), // typesOnly: false
                filter.encode(),
                constructed(0x30, &attrs),
            ],
        ),
    )
}

const UNBIND: [u8; 2] = [0x42, 0x00];

/// The outcome of a request (an `LDAPResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub code: i64,
    pub message: String,
}

impl Outcome {
    fn parse(content: &[u8]) -> Result<Self> {
        let mut r = Reader::new(content);
        let code = r.int(0x0a)?;
        let _matched = r.expect(0x04)?;
        let message = String::from_utf8_lossy(r.expect(0x04)?).into_owned();
        Ok(Self { code, message })
    }
}

/// One entry a search found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub dn: String,
    pub attrs: Vec<(String, Vec<String>)>,
}

impl Entry {
    fn parse(content: &[u8]) -> Result<Self> {
        let mut r = Reader::new(content);
        let dn = String::from_utf8_lossy(r.expect(0x04)?).into_owned();
        let mut list = Reader::new(r.expect(0x30)?);
        let mut attrs = Vec::new();
        while !list.is_empty() {
            let mut attr = Reader::new(list.expect(0x30)?);
            let name = String::from_utf8_lossy(attr.expect(0x04)?).into_owned();
            let mut vals = Reader::new(attr.expect(0x31)?);
            let mut values = Vec::new();
            while !vals.is_empty() {
                values.push(String::from_utf8_lossy(vals.expect(0x04)?).into_owned());
            }
            attrs.push((name, values));
        }
        Ok(Self { dn, attrs })
    }

    /// The first value of an attribute; names compare without case, as LDAP's do.
    pub fn first(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .and_then(|(_, v)| v.first())
            .map(String::as_str)
            .filter(|v| !v.trim().is_empty())
    }

    pub fn all(&self, name: &str) -> &[String] {
        self.attrs
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[])
    }
}

// ---- the connection ---------------------------------------------------------

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// Read one whole LDAPMessage: its id, operation tag and operation content.
async fn read_message<S: AsyncRead + Unpin + ?Sized>(s: &mut S) -> Result<(i64, u8, Vec<u8>)> {
    let mut head = [0u8; 2];
    s.read_exact(&mut head).await?;
    if head[0] != 0x30 {
        return Err(malformed("message"));
    }
    let len = if head[1] < 0x80 {
        head[1] as usize
    } else {
        let n = (head[1] & 0x7f) as usize;
        if n == 0 || n > 4 {
            return Err(malformed("length"));
        }
        let mut bytes = [0u8; 4];
        s.read_exact(&mut bytes[..n]).await?;
        bytes[..n]
            .iter()
            .fold(0usize, |acc, b| (acc << 8) | *b as usize)
    };
    if len > MAX_MESSAGE_BYTES {
        return Err(SkimError::other("directory", "the directory sent too much"));
    }
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).await?;
    let mut r = Reader::new(&body);
    let id = r.int(0x02)?;
    let (tag, op) = r.next()?;
    Ok((id, tag, op.to_vec()))
}

fn network(e: impl std::fmt::Display) -> SkimError {
    SkimError::other("network", e.to_string())
}

async fn within<T>(fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(REPLY_TIMEOUT, fut)
        .await
        .map_err(|_| network("the directory did not answer in time"))?
}

/// An open, not yet signed-in connection.
pub struct Conn {
    stream: Box<dyn Stream>,
    next_id: u32,
    encrypted: bool,
}

/// Ports where the connection is TLS from the first byte: LDAPS and the
/// global catalog's LDAPS.
fn implicit_tls(port: u16) -> bool {
    matches!(port, 636 | 3269)
}

async fn tcp(host: &str, port: u16) -> Result<TcpStream> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| network(format!("connection to {host}:{port} timed out")))?
        .map_err(|e| network(format!("cannot reach {host}:{port}: {e}")))?;
    tcp.set_nodelay(true).ok();
    Ok(tcp)
}

async fn tls(host: &str, tcp: TcpStream) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| SkimError::other("tls", e.to_string()))?;
    let connector = TlsConnector::from(Arc::new(crate::net::tls_config()?));
    tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(|_| SkimError::other("tls", format!("TLS handshake with {host} timed out")))?
        .map_err(|e| SkimError::other("tls", format!("TLS handshake with {host} failed: {e}")))
}

impl Conn {
    /// Connect, encrypted wherever the server allows it.
    ///
    /// LDAPS ports are TLS or nothing. On any other port the connection asks
    /// for StartTLS first; a directory that can't do it (many company global
    /// catalogs, whose certificate the machine may not trust) is used the way
    /// Outlook uses it on that port, unencrypted. [`Conn::encrypted`] says
    /// which it got.
    pub async fn open(host: &str, port: u16) -> Result<Self> {
        if implicit_tls(port) {
            let stream = tls(host, tcp(host, port).await?).await?;
            return Ok(Self::new(Box::new(stream), true));
        }
        let mut plain = tcp(host, port).await?;
        let agreed = within(async {
            plain.write_all(&start_tls_request(1)).await?;
            loop {
                let (id, tag, op) = read_message(&mut plain).await?;
                if id == 1 && tag == 0x78 {
                    return Ok(Outcome::parse(&op)?.code == SUCCESS);
                }
                if id == 0 {
                    return Err(network("the directory closed the connection"));
                }
            }
        })
        .await?;
        if !agreed {
            return Ok(Self::new(Box::new(plain), false).numbered_from(2));
        }
        match tls(host, plain).await {
            Ok(stream) => Ok(Self::new(Box::new(stream), true).numbered_from(2)),
            Err(e) => {
                tracing::info!(error = %e, "directory StartTLS failed; using it unencrypted");
                Ok(Self::new(Box::new(tcp(host, port).await?), false))
            }
        }
    }

    fn new(stream: Box<dyn Stream>, encrypted: bool) -> Self {
        Self {
            stream,
            next_id: 1,
            encrypted,
        }
    }

    fn numbered_from(mut self, id: u32) -> Self {
        self.next_id = id;
        self
    }

    pub fn encrypted(&self) -> bool {
        self.encrypted
    }

    fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Read until the reply to `id` with operation `tag` arrives. A message
    /// id 0 is the server hanging up (a notice of disconnection).
    async fn reply(&mut self, id: u32, tag: u8) -> Result<Vec<u8>> {
        loop {
            let (got, t, op) = read_message(&mut self.stream).await?;
            if got == 0 {
                return Err(network("the directory closed the connection"));
            }
            if got == i64::from(id) && t == tag {
                return Ok(op);
            }
        }
    }

    /// Sign in with a name (a DN, or `DOMAIN\user` for Active Directory) and
    /// password. An empty password is refused here: LDAP would take it as an
    /// anonymous sign-in and report success.
    pub async fn bind(&mut self, name: &str, password: &str) -> Result<()> {
        if password.is_empty() {
            return Err(SkimError::other(
                "directory_auth",
                "no password for the directory",
            ));
        }
        let id = self.id();
        let request = bind_request(id, name, password);
        let op = within(async {
            self.stream.write_all(&request).await?;
            self.reply(id, 0x61).await
        })
        .await?;
        let outcome = Outcome::parse(&op)?;
        match outcome.code {
            SUCCESS => Ok(()),
            INVALID_CREDENTIALS => Err(SkimError::other(
                "directory_auth",
                format!("the directory refused the sign-in: {}", outcome.message),
            )),
            code => Err(SkimError::other(
                "directory",
                format!("sign-in failed ({code}): {}", outcome.message),
            )),
        }
    }

    /// Run a search. Entries come back with the outcome, which the caller
    /// judges: a size limit reached still found something.
    pub async fn search(
        &mut self,
        base: &str,
        scope: Scope,
        filter: &Filter,
        attrs: &[&str],
        size_limit: u32,
    ) -> Result<(Vec<Entry>, Outcome)> {
        let id = self.id();
        let request = search_request(id, base, scope, filter, attrs, size_limit);
        within(async {
            self.stream.write_all(&request).await?;
            let mut entries = Vec::new();
            loop {
                let (got, tag, op) = read_message(&mut self.stream).await?;
                if got == 0 {
                    return Err(network("the directory closed the connection"));
                }
                if got != i64::from(id) {
                    continue;
                }
                match tag {
                    0x64 => entries.push(Entry::parse(&op)?),
                    0x65 => return Ok((entries, Outcome::parse(&op)?)),
                    _ => {} // continuation references: not chased
                }
            }
        })
        .await
    }

    /// Sign off and hang up; nothing to wait for.
    pub async fn close(mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            let _ = self.stream.write_all(&UNBIND).await;
            let _ = self.stream.shutdown().await;
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_use_the_short_form_below_128_and_the_long_form_above() {
        assert_eq!(tlv(0x04, &[7; 3])[..2], [0x04, 0x03]);
        assert_eq!(tlv(0x04, &[7; 200])[..3], [0x04, 0x81, 200]);
        assert_eq!(tlv(0x04, &[7; 300])[..4], [0x04, 0x82, 0x01, 0x2c]);
        let long = tlv(0x04, &[7; 300]);
        let mut r = Reader::new(&long);
        assert_eq!(r.next().unwrap().1.len(), 300);
        assert!(r.is_empty());
    }

    #[test]
    fn numbers_take_the_fewest_bytes_and_keep_their_sign_clear() {
        assert_eq!(int(0x02, 0), [0x02, 0x01, 0x00]);
        assert_eq!(int(0x02, 3), [0x02, 0x01, 0x03]);
        assert_eq!(int(0x02, 128), [0x02, 0x02, 0x00, 0x80]);
        assert_eq!(int(0x02, 70_000), [0x02, 0x03, 0x01, 0x11, 0x70]);
        for v in [0u32, 1, 127, 128, 255, 256, 65_535, 70_000, u32::MAX] {
            let bytes = int(0x02, v);
            assert_eq!(decode_int(&bytes[2..]).unwrap(), i64::from(v));
        }
        assert_eq!(decode_int(&[0xff]).unwrap(), -1);
    }

    #[test]
    fn a_bind_request_is_what_rfc_4511_spells_out() {
        let got = bind_request(1, "cn=a", "pw");
        let want = [
            0x30, 0x12, // LDAPMessage
            0x02, 0x01, 0x01, // messageID 1
            0x60, 0x0d, // BindRequest
            0x02, 0x01, 0x03, // version 3
            0x04, 0x04, b'c', b'n', b'=', b'a', // name
            0x80, 0x02, b'p', b'w', // simple
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn filters_encode_as_their_context_tags() {
        let f = Filter::And(vec![
            Filter::Present("mail".into()),
            Filter::Or(vec![
                Filter::Prefix("cn".into(), "an".into()),
                Filter::Equal("anr".into(), "an".into()),
            ]),
        ]);
        let want = [
            0xa0, 0x1f, // and
            0x87, 0x04, b'm', b'a', b'i', b'l', // present
            0xa1, 0x17, // or
            0xa4, 0x0a, 0x04, 0x02, b'c', b'n', 0x30, 0x04, 0x80, 0x02, b'a',
            b'n', // substrings
            0xa3, 0x09, 0x04, 0x03, b'a', b'n', b'r', 0x04, 0x02, b'a', b'n', // equality
        ];
        assert_eq!(f.encode(), want);
    }

    #[test]
    fn a_typed_value_goes_out_as_is_with_no_filter_escaping_to_get_wrong() {
        // `*`, `(` and `\` mean something in a filter *string*; in BER they are
        // just bytes of the value, so a name with them can't widen the search.
        let f = Filter::Prefix("cn".into(), "a*)(".into());
        let bytes = f.encode();
        assert!(bytes.windows(4).any(|w| w == b"a*)("));
    }

    #[test]
    fn a_search_entry_parses_its_attributes_case_blind() {
        let attr = |name: &str, vals: &[&str]| {
            constructed(
                0x30,
                &[
                    octets(0x04, name.as_bytes()),
                    constructed(
                        0x31,
                        &vals
                            .iter()
                            .map(|v| octets(0x04, v.as_bytes()))
                            .collect::<Vec<_>>(),
                    ),
                ],
            )
        };
        let content = [
            octets(0x04, b"cn=Ann,dc=x"),
            constructed(
                0x30,
                &[
                    attr("displayName", &["Ann Lee"]),
                    attr("mail", &["ann@x.test", "a@x.test"]),
                ],
            ),
        ]
        .concat();
        let entry = Entry::parse(&content).unwrap();
        assert_eq!(entry.dn, "cn=Ann,dc=x");
        assert_eq!(entry.first("DISPLAYNAME"), Some("Ann Lee"));
        assert_eq!(entry.all("mail").len(), 2);
        assert_eq!(entry.first("title"), None);
    }

    #[test]
    fn broken_replies_are_errors_not_panics() {
        for bad in [
            &[][..],
            &[0x04],
            &[0x04, 0x05, 1, 2],
            &[0x04, 0x80],
            &[0x04, 0x85, 1, 1, 1, 1, 1],
            &[0x1f, 0x01, 0x00],
        ] {
            assert!(Reader::new(bad).next().is_err(), "{bad:?}");
        }
        assert!(Outcome::parse(&[0x0a, 0x01]).is_err());
        assert!(Entry::parse(&[0x04, 0x00, 0x30, 0x03, 0x30, 0x01, 0x04]).is_err());
    }

    #[tokio::test]
    async fn a_message_is_read_whole_from_the_stream() {
        let msg = message(
            7,
            constructed(
                0x65,
                &[int(0x0a, 0), octets(0x04, b""), octets(0x04, b"ok")],
            ),
        );
        let mut stream = &msg[..];
        let (id, tag, op) = read_message(&mut stream).await.unwrap();
        assert_eq!((id, tag), (7, 0x65));
        assert_eq!(
            Outcome::parse(&op).unwrap(),
            Outcome {
                code: 0,
                message: "ok".into()
            }
        );
    }
}

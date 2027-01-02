//! The requests the client sends and the one kind of reply it takes for an answer. The
//! subscription to the notification bus is read here too, as lines of a reply that does not
//! end ([`Lines`]); no line of it is an answer to anything.
//!
//! Written here and not taken from an HTTP library because admission rests on it: a reply is
//! an answer only when its status is 200 and its body is complete within the limits, and
//! everything else is no answer. Nothing here reads the body or says anything of a peer.
//!
//! It is stricter than HTTP where Tailscale's server gives it no reason not to be: a body
//! must be framed by exactly one of `Content-Length` and `chunked`, so a body that ends where
//! the connection closes is never taken for a whole one.

use std::net::IpAddr;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::{
    tailscale::local::{NoAnswer, Peers, Proto, Subject, MAX_ANSWER},
    NodeId,
};

/// The name Tailscale's server expects of a local client. Any other is refused by a server
/// that asks for no password.
const HOST: &str = "local-tailscaled.sock";

/// The most a reply's status line and headers may take. Tailscale's are a few hundred bytes.
const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
/// A chunk's length is at most this many hexadecimal digits, which a `u64` always holds.
const MAX_CHUNK_SIZE_DIGITS: usize = 16;
/// The most that may follow the last chunk. Tailscale's server sends no trailers.
const MAX_TRAILERS: usize = 1024;
const READ: usize = 8 * 1024;

/// The path and query of the `status` question.
pub(super) fn status(peers: Peers) -> String {
    match peers {
        // As Tailscale's own client asks: the server lists the peers unless told not to.
        Peers::Included => "/localapi/v0/status".to_owned(),
        Peers::Omitted => "/localapi/v0/status?peers=false".to_owned(),
    }
}

/// The path and query of the `whois` question. The subject is written as the command is
/// given it, so both backends ask about the same text.
pub(super) fn whois(proto: Proto, about: Subject) -> String {
    let proto = match proto {
        Proto::Tcp => "tcp",
    };
    let mut target = format!("/localapi/v0/whois?proto={proto}&addr=");
    percent_encode(&about.text(), &mut target);
    target
}

pub(super) fn prefs() -> String {
    "/localapi/v0/prefs".to_owned()
}

pub(super) fn ping(ip: IpAddr) -> String {
    let mut target = "/localapi/v0/ping?ip=".to_owned();
    percent_encode(&ip.to_string(), &mut target);
    target.push_str("&type=disco");
    target
}

pub(super) fn peer_by_id(node_id: &NodeId) -> String {
    let mut target = "/localapi/v0/peer-by-id?id=".to_owned();
    percent_encode(node_id.as_str(), &mut target);
    target
}

fn percent_encode(text: &str, out: &mut String) {
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
}

/// The path and query of the subscription to Tailscale's notification bus, with `mask` as
/// the server reads it: a decimal number.
pub(super) fn watch_bus(mask: u64) -> String {
    format!("/localapi/v0/watch-ipn-bus?mask={mask}")
}

/// One `GET`. It names no `Origin` and no `Referer`: the server refuses a request with
/// either, since only a browser sends them.
pub(super) fn request(target: &str, authorization: Option<&str>) -> Vec<u8> {
    let mut request = format!("GET {target} HTTP/1.1\r\nHost: {HOST}\r\n");
    if let Some(authorization) = authorization {
        request.push_str("Authorization: ");
        request.push_str(authorization);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.into_bytes()
}

pub(super) fn post_request(target: &str, authorization: Option<&str>) -> Vec<u8> {
    let mut request = format!("POST {target} HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 0\r\n");
    if let Some(authorization) = authorization {
        request.push_str("Authorization: ");
        request.push_str(authorization);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.into_bytes()
}

/// A reply that is an answer.
pub(super) struct Reply {
    pub(super) body: Vec<u8>,
    /// Whether the server keeps the connection for another question.
    pub(super) is_kept: bool,
}

pub(super) enum ReplyError {
    Unauthorized,
    Other(NoAnswer),
}

impl From<ReplyError> for NoAnswer {
    fn from(error: ReplyError) -> Self {
        match error {
            ReplyError::Unauthorized => Self::DaemonUnavailable,
            ReplyError::Other(no_answer) => no_answer,
        }
    }
}

/// Reads one reply. Anything but a complete 200 within the limits is an error, and the
/// connection it came on must then not be used again: how much of it was read is unknown.
pub(super) async fn read_reply<S>(stream: &mut S) -> Result<Reply, NoAnswer>
where
    S: AsyncRead + Unpin,
{
    read_reply_classified(stream).await.map_err(NoAnswer::from)
}

pub(super) async fn read_reply_classified<S>(stream: &mut S) -> Result<Reply, ReplyError>
where
    S: AsyncRead + Unpin,
{
    let mut incoming = Incoming {
        stream,
        bytes: Vec::new(),
        at: 0,
    };
    let head = incoming.head().await?;
    incoming.at = head.length;
    let body = match head.framing {
        Framing::Length(length) => {
            // The length is within the limit, so this is no more than an answer may hold.
            let mut body = Vec::with_capacity(length);
            incoming
                .exactly(length, &mut body)
                .await
                .map_err(ReplyError::Other)?;
            body
        }
        Framing::Chunked => chunked(&mut incoming).await.map_err(ReplyError::Other)?,
    };
    // Bytes past the body belong to no question that was asked. A reply that brings them is
    // not framed as it was read, so it is not believed either.
    if incoming.at != incoming.bytes.len() {
        return Err(ReplyError::Other(NoAnswer::DaemonUnavailable));
    }
    Ok(Reply {
        body,
        is_kept: !head.closes,
    })
}

/// The lines of a reply that does not end: a 200 whose chunked body the server goes on
/// writing, one line at a time. Nothing here says what a line holds.
pub(super) struct Lines<'a, S> {
    incoming: Incoming<'a, S>,
    /// How much of the chunk that is being read is still to come.
    left: u64,
    /// Whether a chunk was read to its end and its closing line end was not.
    is_between_chunks: bool,
}

impl<'a, S> Lines<'a, S>
where
    S: AsyncRead + Unpin,
{
    /// Reads the head of the reply on `stream`. Anything but a chunked 200 is an error: a
    /// body with a length is one that ends, which this is not.
    pub(super) async fn open(stream: &'a mut S) -> Result<Self, NoAnswer> {
        let mut incoming = Incoming {
            stream,
            bytes: Vec::new(),
            at: 0,
        };
        let head = incoming.head().await.map_err(NoAnswer::from)?;
        incoming.at = head.length;
        match head.framing {
            Framing::Chunked => Ok(Self {
                incoming,
                left: 0,
                is_between_chunks: false,
            }),
            Framing::Length(_) => Err(NoAnswer::DaemonUnavailable),
        }
    }

    /// The next line without its line feed, or None where the server ended the reply
    /// between two lines. A line of more than `limit` bytes is an error, and so is a reply
    /// that ends within a line. After an error, and after a wait that was given up, the
    /// connection must not be read again.
    pub(super) async fn next(&mut self, limit: usize) -> Result<Option<Vec<u8>>, NoAnswer> {
        let mut line = Vec::new();
        loop {
            if self.left == 0 && !self.next_chunk().await? {
                return if line.is_empty() {
                    Ok(None)
                } else {
                    Err(NoAnswer::DaemonUnavailable)
                };
            }
            // One byte past the limit is room for the line feed of a line of the limit.
            let room = limit + 1 - line.len();
            let most = usize::try_from(self.left).map_or(room, |left| left.min(room));
            let before = line.len();
            let is_whole = self.incoming.up_to_line_feed(most, &mut line).await?;
            self.left -= (line.len() - before) as u64;
            if is_whole {
                line.pop();
                return Ok(Some(line));
            }
            if line.len() > limit {
                return Err(NoAnswer::LimitExceeded);
            }
        }
    }

    /// Reads up to the next chunk's bytes. False at the chunk that ends the body.
    async fn next_chunk(&mut self) -> Result<bool, NoAnswer> {
        if self.is_between_chunks {
            // A chunk's bytes end in a line end. Anything else there means the length lied.
            self.incoming.line(0).await?;
            self.is_between_chunks = false;
        }
        self.left = chunk_size(&self.incoming.line(MAX_CHUNK_SIZE_DIGITS).await?)?;
        self.is_between_chunks = self.left > 0;
        Ok(self.left > 0)
    }
}

struct Head {
    length: usize,
    framing: Framing,
    closes: bool,
}

enum Framing {
    Length(usize),
    Chunked,
}

/// None while the head is not all there.
fn parse_head(bytes: &[u8]) -> Result<Option<Head>, ReplyError> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut response = httparse::Response::new(&mut headers);
    let length = match response.parse(bytes) {
        Ok(httparse::Status::Complete(length)) => length,
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(_) => return Err(ReplyError::Other(NoAnswer::DaemonUnavailable)),
    };
    if length > MAX_HEAD || response.version != Some(1) {
        return Err(ReplyError::Other(NoAnswer::DaemonUnavailable));
    }
    if has_bare_line_feed(&bytes[..length]) {
        return Err(ReplyError::Other(NoAnswer::DaemonUnavailable));
    }
    if response.code == Some(401) {
        return Err(ReplyError::Unauthorized);
    }
    if response.code != Some(200) {
        return Err(ReplyError::Other(NoAnswer::DaemonUnavailable));
    }
    let (framing, closes) = framing(response.headers).map_err(ReplyError::Other)?;
    Ok(Some(Head {
        length,
        framing,
        closes,
    }))
}

/// Whether a line of the head ends in a line feed with no carriage return before it. The
/// head's parser takes such a line for a whole one, and the body's reader here does not: a
/// reply is read one way throughout, or it is not read.
fn has_bare_line_feed(head: &[u8]) -> bool {
    head.first() == Some(&b'\n')
        || head
            .windows(2)
            .any(|pair| pair[1] == b'\n' && pair[0] != b'\r')
}

/// How the body is framed and whether the server closes after it. A header that frames the
/// body counts once: two of either, or one of each, could be read two ways.
fn framing(headers: &[httparse::Header<'_>]) -> Result<(Framing, bool), NoAnswer> {
    let mut length = None;
    let mut is_chunked = false;
    let mut closes = false;
    for header in headers {
        let value = header.value.trim_ascii();
        if header.name.eq_ignore_ascii_case("content-length") {
            if length.replace(content_length(value)?).is_some() {
                return Err(NoAnswer::DaemonUnavailable);
            }
        } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
            if is_chunked || !value.eq_ignore_ascii_case(b"chunked") {
                return Err(NoAnswer::DaemonUnavailable);
            }
            is_chunked = true;
        } else if header.name.eq_ignore_ascii_case("connection") {
            closes |= value
                .split(|byte| *byte == b',')
                .any(|option| option.trim_ascii().eq_ignore_ascii_case(b"close"));
        }
    }
    match (length, is_chunked) {
        (Some(length), false) => Ok((Framing::Length(length), closes)),
        (None, true) => Ok((Framing::Chunked, closes)),
        _ => Err(NoAnswer::DaemonUnavailable),
    }
}

fn content_length(value: &[u8]) -> Result<usize, NoAnswer> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return Err(NoAnswer::DaemonUnavailable);
    }
    let length = std::str::from_utf8(value)
        .ok()
        .and_then(|digits| digits.parse::<u64>().ok())
        .ok_or(NoAnswer::DaemonUnavailable)?;
    within_limit(length, 0)
}

/// `more` bytes of body after `held`, where an answer may hold both.
fn within_limit(more: u64, held: usize) -> Result<usize, NoAnswer> {
    match usize::try_from(more) {
        Ok(more) if more <= MAX_ANSWER - held => Ok(more),
        _ => Err(NoAnswer::LimitExceeded),
    }
}

async fn chunked<S>(incoming: &mut Incoming<'_, S>) -> Result<Vec<u8>, NoAnswer>
where
    S: AsyncRead + Unpin,
{
    let mut body = Vec::new();
    loop {
        let size = chunk_size(&incoming.line(MAX_CHUNK_SIZE_DIGITS).await?)?;
        if size == 0 {
            break;
        }
        let size = within_limit(size, body.len())?;
        incoming.exactly(size, &mut body).await?;
        // A chunk's bytes end in a line end. Anything else there means the length lied.
        incoming.line(0).await?;
    }
    let mut left = MAX_TRAILERS;
    loop {
        let trailer = incoming.line(left).await?;
        if trailer.is_empty() {
            return Ok(body);
        }
        left = left.saturating_sub(trailer.len() + 2);
    }
}

/// A chunk's length: hexadecimal digits and nothing else. Chunk extensions are not read,
/// since Tailscale's server sends none.
fn chunk_size(line: &[u8]) -> Result<u64, NoAnswer> {
    if line.is_empty() || !line.iter().all(u8::is_ascii_hexdigit) {
        return Err(NoAnswer::DaemonUnavailable);
    }
    std::str::from_utf8(line)
        .ok()
        .and_then(|digits| u64::from_str_radix(digits, 16).ok())
        .ok_or(NoAnswer::DaemonUnavailable)
}

/// What has come from the server and how far it has been read.
struct Incoming<'a, S> {
    stream: &'a mut S,
    bytes: Vec<u8>,
    at: usize,
}

impl<S> Incoming<'_, S>
where
    S: AsyncRead + Unpin,
{
    /// Reads the reply's head, which must be all of what has come so far.
    async fn head(&mut self) -> Result<Head, ReplyError> {
        loop {
            if let Some(head) = parse_head(&self.bytes)? {
                return Ok(head);
            }
            if self.bytes.len() >= MAX_HEAD {
                return Err(ReplyError::Other(NoAnswer::DaemonUnavailable));
            }
            self.more().await.map_err(ReplyError::Other)?;
        }
    }

    /// Moves bytes to `into` up to and with the next line feed, and no more than `most` of
    /// them. Whether the line feed was among them.
    async fn up_to_line_feed(&mut self, most: usize, into: &mut Vec<u8>) -> Result<bool, NoAnswer> {
        if self.at == self.bytes.len() {
            self.more().await?;
        }
        let held = &self.bytes[self.at..];
        let within = &held[..held.len().min(most)];
        let line_feed = within.iter().position(|byte| *byte == b'\n');
        let taken = line_feed.map_or(within.len(), |at| at + 1);
        into.extend_from_slice(&within[..taken]);
        self.at += taken;
        Ok(line_feed.is_some())
    }

    /// Waits for more bytes. A server that closes here has cut the reply short.
    async fn more(&mut self) -> Result<(), NoAnswer> {
        // What was read is let go, so a long body is not held twice.
        self.bytes.drain(..self.at);
        self.at = 0;
        let mut read = [0; READ];
        match self.stream.read(&mut read).await {
            Ok(count) if count > 0 => {
                self.bytes.extend_from_slice(&read[..count]);
                Ok(())
            }
            _ => Err(NoAnswer::DaemonUnavailable),
        }
    }

    /// Moves the next `count` bytes to `into`.
    async fn exactly(&mut self, count: usize, into: &mut Vec<u8>) -> Result<(), NoAnswer> {
        let mut left = count;
        loop {
            let held = &self.bytes[self.at..];
            let taken = held.len().min(left);
            into.extend_from_slice(&held[..taken]);
            self.at += taken;
            left -= taken;
            if left == 0 {
                return Ok(());
            }
            self.more().await?;
        }
    }

    /// The next line without its end, which is a carriage return and a line feed. A line
    /// longer than `limit` is an error.
    async fn line(&mut self, limit: usize) -> Result<Vec<u8>, NoAnswer> {
        loop {
            let held = &self.bytes[self.at..];
            if let Some(length) = held.windows(2).position(|pair| pair == b"\r\n") {
                if length > limit {
                    return Err(NoAnswer::DaemonUnavailable);
                }
                let line = held[..length].to_vec();
                self.at += length + 2;
                return Ok(line);
            }
            if held.len() > limit + 1 {
                return Err(NoAnswer::DaemonUnavailable);
            }
            self.more().await?;
        }
    }
}

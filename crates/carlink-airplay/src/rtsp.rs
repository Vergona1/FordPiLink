//! RTSP-like control framing (spec 03 §4) and the encrypted block framing of
//! §6.5. Sans-IO: bytes in, messages out, and the reverse.
//!
//! Hard limits, independent of configuration: header block 16 KiB, body 1 MiB,
//! encrypted plaintext block 16 KiB on receive and 1 KiB on send.

use std::collections::VecDeque;

use crate::crypto::{CryptoError, aead_open, aead_seal, nonce_from_counter};

/// Largest header block accepted.
pub const MAX_HEADER: usize = 16 * 1024;
/// Largest body accepted.
pub const MAX_BODY: usize = 1024 * 1024;
/// Largest plaintext block accepted on receive.
pub const MAX_RECV_BLOCK: usize = 16 * 1024;
/// Plaintext bytes per block on send.
pub const SEND_BLOCK: usize = 1024;
/// Unexpected replies kept for later pickup (spec 03 §4.3).
pub const STASH_LIMIT: usize = 8;

/// Framing errors. Any of them ends the connection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RtspError {
    /// Header block exceeds [`MAX_HEADER`].
    #[error("RTSP header block too large")]
    HeaderTooLarge,
    /// Declared body exceeds [`MAX_BODY`].
    #[error("RTSP body too large")]
    BodyTooLarge,
    /// The message does not parse.
    #[error("malformed RTSP message: {0}")]
    Malformed(&'static str),
    /// Encrypted block failed authentication.
    #[error("encrypted block failed authentication")]
    Auth,
}

impl From<CryptoError> for RtspError {
    fn from(_: CryptoError) -> Self {
        Self::Auth
    }
}

/// A request we send or receive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// `SETUP`, `POST`, `GET`, `RECORD`, `TEARDOWN`, ...
    pub method: String,
    /// Bare path such as `/info`.
    pub path: String,
    /// Sequence number, when present.
    pub cseq: Option<u32>,
    /// `User-Agent`, written right after CSeq (spec 03 §4.1) and filled by the
    /// parser when a request carries one.
    pub user_agent: Option<String>,
    /// Headers other than CSeq, User-Agent, Content-Length and Content-Type.
    pub headers: Vec<(String, String)>,
    /// `Content-Type`, when present.
    pub content_type: Option<String>,
    /// Body bytes.
    pub body: Vec<u8>,
}

/// A response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Reason phrase.
    pub reason: String,
    /// Every header with its original name.
    pub headers: Vec<(String, String)>,
    /// Body bytes.
    pub body: Vec<u8>,
}

impl Response {
    /// The `CSeq` header as a number.
    pub fn cseq(&self) -> Option<u32> {
        self.header("CSeq").and_then(|v| v.trim().parse().ok())
    }

    /// First header with this name, case-insensitive.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// `true` for 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Either kind of message, as parsed from the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// A request.
    Request(Request),
    /// A response.
    Response(Response),
}

/// Monotonic CSeq source; starts at 1 (spec 03 §4.1).
#[derive(Debug, Clone)]
pub struct CseqCounter {
    next: u32,
}

impl Default for CseqCounter {
    fn default() -> Self {
        Self { next: 1 }
    }
}

impl CseqCounter {
    /// The next number to use.
    pub fn next_cseq(&mut self) -> u32 {
        let v = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        v
    }
}

/// Replies that arrived before anyone asked for them (spec 03 §4.3).
#[derive(Debug, Default)]
pub struct ReplyStash {
    items: VecDeque<Response>,
}

impl ReplyStash {
    /// Keeps a reply; the oldest is dropped when the stash is full.
    pub fn put(&mut self, response: Response) {
        if self.items.len() >= STASH_LIMIT {
            self.items.pop_front();
        }
        self.items.push_back(response);
    }

    /// Removes and returns the reply with this CSeq.
    pub fn take(&mut self, cseq: u32) -> Option<Response> {
        let pos = self.items.iter().position(|r| r.cseq() == Some(cseq))?;
        self.items.remove(pos)
    }

    /// Number of stashed replies.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// `true` when nothing is stashed.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl Request {
    /// A request with no body and no extra headers.
    pub fn new(method: &str, path: &str, cseq: u32) -> Self {
        Self {
            method: method.to_owned(),
            path: path.to_owned(),
            cseq: Some(cseq),
            user_agent: None,
            headers: Vec::new(),
            content_type: None,
            body: Vec::new(),
        }
    }

    /// Serialises the request. `Content-Type` and `Content-Length` appear only
    /// with a body, unless `always_length` (spec 03 §4.1).
    pub fn encode(&self, always_length: bool) -> Vec<u8> {
        let mut out = Vec::with_capacity(128 + self.body.len());
        out.extend_from_slice(format!("{} {} RTSP/1.0\r\n", self.method, self.path).as_bytes());
        if let Some(c) = self.cseq {
            out.extend_from_slice(format!("CSeq: {c}\r\n").as_bytes());
        }
        if let Some(agent) = &self.user_agent {
            out.extend_from_slice(format!("User-Agent: {agent}\r\n").as_bytes());
        }
        for (k, v) in &self.headers {
            out.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
        }
        if !self.body.is_empty() || always_length {
            if let Some(ct) = &self.content_type {
                out.extend_from_slice(format!("Content-Type: {ct}\r\n").as_bytes());
            }
            out.extend_from_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.body);
        out
    }
}

/// Serialises a response we send to a car request (spec 03 §4.4).
pub fn encode_response(
    status: u16,
    reason: &str,
    cseq: Option<u32>,
    content_type: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + body.len());
    out.extend_from_slice(format!("RTSP/1.0 {status} {reason}\r\n").as_bytes());
    if let Some(c) = cseq {
        out.extend_from_slice(format!("CSeq: {c}\r\n").as_bytes());
    }
    if !body.is_empty() {
        if let Some(ct) = content_type {
            out.extend_from_slice(format!("Content-Type: {ct}\r\n").as_bytes());
        }
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

/// Incremental parser over a byte stream (spec 03 §4.2). Feed it whatever
/// the socket returned; pull complete messages until it yields `None`.
#[derive(Debug, Default)]
pub struct Parser {
    buf: Vec<u8>,
}

impl Parser {
    /// Bytes buffered and not yet parsed.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// Appends received bytes.
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next complete message, `Ok(None)` when more bytes are needed.
    pub fn next_message(&mut self) -> Result<Option<Message>, RtspError> {
        let Some(split) = find_double_crlf(&self.buf) else {
            if self.buf.len() > MAX_HEADER {
                return Err(RtspError::HeaderTooLarge);
            }
            return Ok(None);
        };
        if split > MAX_HEADER {
            return Err(RtspError::HeaderTooLarge);
        }
        let head = String::from_utf8_lossy(&self.buf[..split]).into_owned();
        let mut lines = head.split("\r\n");
        let start = lines.next().unwrap_or_default();
        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once(':') else {
                return Err(RtspError::Malformed("header without colon"));
            };
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
        let content_length = match headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
        {
            Some((_, v)) => v
                .trim()
                .parse::<usize>()
                .map_err(|_| RtspError::Malformed("bad Content-Length"))?,
            None => 0,
        };
        if content_length > MAX_BODY {
            return Err(RtspError::BodyTooLarge);
        }
        let total = split + 4 + content_length;
        if self.buf.len() < total {
            return Ok(None);
        }
        let body = self.buf[split + 4..total].to_vec();
        self.buf.drain(..total);

        let cseq = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("CSeq"))
            .and_then(|(_, v)| v.parse::<u32>().ok());
        let content_type = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Content-Type"))
            .map(|(_, v)| v.clone());

        if start.starts_with("RTSP/") {
            let mut parts = start.splitn(3, ' ');
            let _version = parts.next();
            let status = parts
                .next()
                .and_then(|s| s.parse::<u16>().ok())
                .ok_or(RtspError::Malformed("bad status line"))?;
            let reason = parts.next().unwrap_or_default().to_owned();
            headers.retain(|(k, _)| !is_framing(k));
            if let Some(c) = cseq {
                headers.push(("CSeq".to_owned(), c.to_string()));
            }
            Ok(Some(Message::Response(Response {
                status,
                reason,
                headers,
                body,
            })))
        } else {
            let mut parts = start.split(' ');
            let method = parts
                .next()
                .filter(|m| !m.is_empty())
                .ok_or(RtspError::Malformed("empty request line"))?;
            let path = parts
                .next()
                .ok_or(RtspError::Malformed("request without path"))?;
            let user_agent = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("User-Agent"))
                .map(|(_, v)| v.clone());
            headers.retain(|(k, _)| !is_framing(k) && !k.eq_ignore_ascii_case("User-Agent"));
            Ok(Some(Message::Request(Request {
                method: method.to_owned(),
                path: path.to_owned(),
                cseq,
                user_agent,
                headers,
                content_type,
                body,
            })))
        }
    }
}

fn is_framing(name: &str) -> bool {
    ["CSeq", "Content-Length", "Content-Type"]
        .iter()
        .any(|n| n.eq_ignore_ascii_case(name))
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Seals outgoing RTSP bytes into encrypted blocks (spec 03 §6.5).
pub struct Sealer {
    key: [u8; 32],
    counter: u64,
}

impl Sealer {
    /// A sealer for one direction of one connection.
    pub fn new(key: [u8; 32]) -> Self {
        Self { key, counter: 0 }
    }

    /// Encrypts `plaintext` into one or more blocks of at most [`SEND_BLOCK`] bytes.
    pub fn seal(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, RtspError> {
        let mut out = Vec::with_capacity(plaintext.len() + 18 * (plaintext.len() / SEND_BLOCK + 1));
        for chunk in plaintext.chunks(SEND_BLOCK) {
            let len = u16::try_from(chunk.len()).map_err(|_| RtspError::Malformed("block"))?;
            let aad = len.to_le_bytes();
            let nonce = nonce_from_counter(self.counter);
            let sealed = aead_seal(&self.key, &nonce, &aad, chunk)?;
            out.extend_from_slice(&aad);
            out.extend_from_slice(&sealed);
            self.counter = self.counter.wrapping_add(1);
        }
        Ok(out)
    }
}

/// Opens incoming encrypted blocks back into plaintext (spec 03 §6.5).
pub struct Opener {
    key: [u8; 32],
    counter: u64,
    buf: Vec<u8>,
}

impl Opener {
    /// An opener for one direction of one connection.
    pub fn new(key: [u8; 32]) -> Self {
        Self {
            key,
            counter: 0,
            buf: Vec::new(),
        }
    }

    /// Appends ciphertext from the socket.
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Decrypts every complete block now buffered. Returns the plaintext
    /// (possibly empty). A failure is fatal for the connection.
    pub fn open_available(&mut self) -> Result<Vec<u8>, RtspError> {
        let mut out = Vec::new();
        loop {
            if self.buf.len() < 2 {
                break;
            }
            let n = usize::from(u16::from_le_bytes([self.buf[0], self.buf[1]]));
            if n > MAX_RECV_BLOCK {
                return Err(RtspError::Malformed("encrypted block too long"));
            }
            let total = 2 + n + 16;
            if self.buf.len() < total {
                break;
            }
            let nonce = nonce_from_counter(self.counter);
            let aad = [self.buf[0], self.buf[1]];
            let plain = aead_open(&self.key, &nonce, &aad, &self.buf[2..total])?;
            out.extend_from_slice(&plain);
            self.buf.drain(..total);
            self.counter = self.counter.wrapping_add(1);
        }
        Ok(out)
    }
}

impl std::fmt::Debug for Sealer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The key is never printed.
        f.debug_struct("Sealer")
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Opener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The key is never printed.
        f.debug_struct("Opener")
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_encoding_omits_length_without_body() {
        let r = Request::new("RECORD", "/", 4);
        assert_eq!(
            r.encode(false),
            b"RECORD / RTSP/1.0\r\nCSeq: 4\r\n\r\n".to_vec()
        );
        assert_eq!(
            r.encode(true),
            b"RECORD / RTSP/1.0\r\nCSeq: 4\r\nContent-Length: 0\r\n\r\n".to_vec()
        );
    }

    #[test]
    fn user_agent_is_the_second_header_line() {
        let mut r = Request::new("RECORD", "/", 4);
        r.user_agent = Some("AirPlay/566.25.21".into());
        let wire = r.encode(false);
        assert_eq!(
            wire,
            b"RECORD / RTSP/1.0\r\nCSeq: 4\r\nUser-Agent: AirPlay/566.25.21\r\n\r\n".to_vec()
        );
        // The parser hands the header back in its own field.
        let mut p = Parser::default();
        p.push(&wire);
        match p.next_message().expect("parse") {
            Some(Message::Request(req)) => {
                assert_eq!(req.user_agent.as_deref(), Some("AirPlay/566.25.21"));
                assert!(req.headers.is_empty());
            }
            other => panic!("expected a request, got {other:?}"),
        }
        assert_eq!(
            r.encode(true),
            b"RECORD / RTSP/1.0\r\nCSeq: 4\r\nUser-Agent: AirPlay/566.25.21\r\nContent-Length: 0\r\n\r\n"
                .to_vec()
        );
    }

    #[test]
    fn request_with_body_has_type_and_length() {
        let mut r = Request::new("POST", "/pair-setup", 2);
        r.headers.push(("X-Apple-HKP".into(), "2".into()));
        r.content_type = Some("application/pairing+tlv8".into());
        r.body = vec![6, 1, 1];
        let text = r.encode(false);
        assert_eq!(
            text,
            b"POST /pair-setup RTSP/1.0\r\nCSeq: 2\r\nX-Apple-HKP: 2\r\n\
              Content-Type: application/pairing+tlv8\r\nContent-Length: 3\r\n\r\n\x06\x01\x01"
                .to_vec()
        );
    }

    #[test]
    fn parses_split_reads_and_pipelined_messages() {
        let wire = b"RTSP/1.0 200 OK\r\nCSeq: 7\r\nContent-Length: 4\r\n\r\nabcdRTSP/1.0 200 OK\r\nCSeq: 8\r\n\r\n";
        let mut p = Parser::default();
        let mut got = Vec::new();
        for byte in wire.iter() {
            p.push(std::slice::from_ref(byte));
            // Partial messages must never be returned early.
            while let Some(Message::Response(r)) = p.next_message().expect("parse") {
                got.push(r);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].cseq(), Some(7));
        assert_eq!(got[0].body, b"abcd");
        assert_eq!(got[1].cseq(), Some(8));
        assert!(got[1].body.is_empty());
        assert_eq!(p.buffered(), 0);
    }

    #[test]
    fn pipelined_replies_matched_by_cseq() {
        let mut p = Parser::default();
        p.push(b"RTSP/1.0 200 OK\r\nCSeq: 9\r\n\r\nRTSP/1.0 200 OK\r\nCSeq: 8\r\n\r\n");
        let mut stash = ReplyStash::default();
        let mut seen = Vec::new();
        while let Some(Message::Response(r)) = p.next_message().expect("parse") {
            stash.put(r);
        }
        if let Some(r) = stash.take(8) {
            seen.push(r.cseq());
        }
        if let Some(r) = stash.take(9) {
            seen.push(r.cseq());
        }
        assert_eq!(seen, vec![Some(8), Some(9)]);
        assert!(stash.is_empty());
    }

    #[test]
    fn stash_is_bounded() {
        let mut stash = ReplyStash::default();
        for c in 1..=(STASH_LIMIT as u32 + 4) {
            stash.put(Response {
                status: 200,
                reason: "OK".into(),
                headers: vec![("CSeq".into(), c.to_string())],
                body: vec![],
            });
        }
        assert_eq!(stash.len(), STASH_LIMIT);
        assert!(stash.take(1).is_none(), "oldest entries are dropped");
        assert!(stash.take(STASH_LIMIT as u32 + 4).is_some());
    }

    #[test]
    fn oversized_header_and_body_rejected() {
        let mut p = Parser::default();
        p.push(&vec![b'a'; MAX_HEADER + 1]);
        assert_eq!(p.next_message(), Err(RtspError::HeaderTooLarge));

        let mut p = Parser::default();
        p.push(
            format!(
                "RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n",
                MAX_BODY + 1
            )
            .as_bytes(),
        );
        assert_eq!(p.next_message(), Err(RtspError::BodyTooLarge));
    }

    #[test]
    fn bad_content_length_is_malformed_not_panic() {
        let mut p = Parser::default();
        p.push(b"POST /command RTSP/1.0\r\nCSeq: 1\r\nContent-Length: abc\r\n\r\n");
        assert!(matches!(p.next_message(), Err(RtspError::Malformed(_))));
    }

    #[test]
    fn encrypted_round_trip_across_blocks() {
        let key = [0x42u8; 32];
        let plain: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
        let mut sealer = Sealer::new(key);
        let wire = sealer.seal(&plain).expect("seal");
        // Three blocks: 1024, 1024, 452.
        assert_eq!(wire.len(), 2500 + 3 * 18);
        let mut opener = Opener::new(key);
        let mut got = Vec::new();
        for chunk in wire.chunks(37) {
            opener.push(chunk);
            got.extend(opener.open_available().expect("open"));
        }
        assert_eq!(got, plain);
    }

    #[test]
    fn tampered_block_is_fatal() {
        let key = [1u8; 32];
        let mut wire = Sealer::new(key).seal(b"hello").expect("seal");
        let last = wire.len() - 1;
        wire[last] ^= 0x80;
        let mut opener = Opener::new(key);
        opener.push(&wire);
        assert_eq!(opener.open_available(), Err(RtspError::Auth));
    }

    #[test]
    fn oversized_receive_block_rejected() {
        let mut opener = Opener::new([0u8; 32]);
        opener.push(&[0xFF, 0xFF]);
        assert!(matches!(
            opener.open_available(),
            Err(RtspError::Malformed(_))
        ));
    }

    #[test]
    fn encode_response_matches_spec_bytes() {
        assert_eq!(
            encode_response(200, "OK", Some(12), None, &[]),
            b"RTSP/1.0 200 OK\r\nCSeq: 12\r\n\r\n".to_vec()
        );
        assert_eq!(CseqCounter::default().next_cseq(), 1);
    }
}

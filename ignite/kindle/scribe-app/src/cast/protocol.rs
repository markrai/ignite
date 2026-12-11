//! IGTV/1 wire format and handshake cryptography (tv-receivers/roku/PROTOCOL.md).
//!
//! Pure functions and an incremental frame reader: nothing here opens a socket. The Kindle is
//! always the sender. The `nav1` capability (FT.4D.2a) is negotiated, never assumed: a receiver
//! without it keeps the IGTV/1 key set (left, right, rewind, fastforward) and its own OK/BACK.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const PORT: u16 = 8790;
pub const MAGIC: &[u8; 4] = b"IGTV";
pub const VERSION: u8 = 1;
pub const PREFIX_LEN: usize = 16;
pub const MAX_HEADER: usize = 4096;
pub const MAX_BODY: usize = 4 * 1024 * 1024;
pub const MAC_LEN: usize = 32;
pub const FLAG_MAC: u16 = 1;
pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1080;
/// Remote navigation beyond page turns: UP, DOWN, OK and BACK reach the sender.
pub const CAP_NAV1: &str = "nav1";
const MAX_CAPS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Kind {
    Hello = 1,
    Auth = 2,
    Pair = 3,
    PairProof = 4,
    Welcome = 5,
    Page = 6,
    Clear = 7,
    Key = 8,
    Ping = 9,
    Bye = 10,
    Shown = 11,
    Error = 12,
}

impl Kind {
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Hello,
            2 => Self::Auth,
            3 => Self::Pair,
            4 => Self::PairProof,
            5 => Self::Welcome,
            6 => Self::Page,
            7 => Self::Clear,
            8 => Self::Key,
            9 => Self::Ping,
            10 => Self::Bye,
            11 => Self::Shown,
            12 => Self::Error,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// The peer broke a framing, field or authentication rule: the connection must end.
    Violation(&'static str),
    /// The connection closed or failed.
    Io(String),
    /// The receiver refused (ERROR code), e.g. `bad_proof` or `busy`.
    Refused(String),
}

pub type Result<T> = std::result::Result<T, ProtocolError>;

fn violation<T>(why: &'static str) -> Result<T> {
    Err(ProtocolError::Violation(why))
}

// ------------------------------------------------------------------------------- HMAC-SHA256

/// HMAC-SHA256 over the concatenation of `parts` (RFC 2104).
pub fn hmac(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    for part in parts {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Constant-time equality for MACs.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !is_lower_hex(text) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn is_hex_id(text: &str) -> bool {
    text.len() == 32 && is_lower_hex(text)
}

/// `receiver|sender|nonce_r|nonce_s`.
pub fn context(receiver: &str, sender: &str, nonce_r: &str, nonce_s: &str) -> String {
    [receiver, sender, nonce_r, nonce_s].join("|")
}

pub fn auth_mac(key: &[u8], ctx: &str) -> String {
    hex(&hmac(key, &[b"IGTV1|auth|", ctx.as_bytes()]))
}

pub fn pair_proof(code: &str, ctx: &str) -> String {
    hex(&hmac(code.as_bytes(), &[b"IGTV1|pair|", ctx.as_bytes()]))
}

pub fn pair_key(code: &str, ctx: &str) -> [u8; 32] {
    hmac(code.as_bytes(), &[b"IGTV1|key|", ctx.as_bytes()])
}

pub fn welcome_mac(key: &[u8], ctx: &str, session: &str) -> String {
    hex(&hmac(
        key,
        &[b"IGTV1|welcome|", ctx.as_bytes(), b"|", session.as_bytes()],
    ))
}

pub fn valid_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())
}

// ------------------------------------------------------------------------------- frames

/// The session key and id that authenticate frames after WELCOME.
#[derive(Clone)]
pub struct SessionKey {
    pub key: [u8; 32],
    pub session: String,
}

impl std::fmt::Debug for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the key.
        f.debug_struct("SessionKey")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

/// JSON with every non-ASCII character escaped (`\uXXXX`, surrogate pairs above U+FFFF).
pub fn ascii_json(value: &Value) -> String {
    let text = value.to_string();
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// One frame; with `auth` it carries the session MAC.
pub fn encode(
    kind: Kind,
    header: &Map<String, Value>,
    body: &[u8],
    auth: Option<&SessionKey>,
) -> Result<Vec<u8>> {
    let raw = ascii_json(&Value::Object(header.clone())).into_bytes();
    if raw.is_empty() || raw.len() > MAX_HEADER || body.len() > MAX_BODY {
        return violation("frame exceeds protocol limits");
    }
    if !body.is_empty() && kind != Kind::Page {
        return violation("only PAGE carries a body");
    }
    let flags = if auth.is_some() { FLAG_MAC } else { 0 };
    let mut frame = Vec::with_capacity(PREFIX_LEN + raw.len() + body.len() + MAC_LEN);
    frame.extend_from_slice(MAGIC);
    frame.push(VERSION);
    frame.push(kind as u8);
    frame.extend_from_slice(&flags.to_be_bytes());
    frame.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&raw);
    frame.extend_from_slice(body);
    if let Some(auth) = auth {
        let tag = hmac(
            &auth.key,
            &[auth.session.as_bytes(), &frame[..PREFIX_LEN], &raw, body],
        );
        frame.extend_from_slice(&tag);
    }
    Ok(frame)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub kind: Kind,
    pub header: Map<String, Value>,
    pub body: Vec<u8>,
}

/// Incremental reader: feed bytes as they arrive (partial reads across socket timeouts are
/// fine). Holds at most one frame; every rule is checked before the next stage is buffered.
pub struct FrameReader {
    buf: Vec<u8>,
    need: usize,
    stage: Stage,
}

enum Stage {
    Prefix,
    Rest {
        kind: Kind,
        prefix: [u8; PREFIX_LEN],
        header_len: usize,
        body_len: usize,
        mac: bool,
    },
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            need: PREFIX_LEN,
            stage: Stage::Prefix,
        }
    }

    /// How many more bytes complete the current stage (never more than one frame).
    pub fn wanted(&self) -> usize {
        self.need - self.buf.len()
    }

    /// Takes up to [`Self::wanted`] bytes from `data`; returns how many were consumed and a frame
    /// once one is complete and verified. `auth` must be the session key after WELCOME.
    pub fn push(
        &mut self,
        data: &[u8],
        auth: Option<&SessionKey>,
    ) -> Result<(usize, Option<Frame>)> {
        let take = self.wanted().min(data.len());
        self.buf.extend_from_slice(&data[..take]);
        if self.buf.len() < self.need {
            return Ok((take, None));
        }
        match self.stage {
            Stage::Prefix => {
                let p = &self.buf;
                if &p[0..4] != MAGIC || p[4] != VERSION {
                    return violation("bad frame prefix");
                }
                let kind = Kind::from_u8(p[5]).ok_or(ProtocolError::Violation("bad frame type"))?;
                let flags = u16::from_be_bytes([p[6], p[7]]);
                let header_len = u32::from_be_bytes([p[8], p[9], p[10], p[11]]) as usize;
                let body_len = u32::from_be_bytes([p[12], p[13], p[14], p[15]]) as usize;
                if (flags != 0 && flags != FLAG_MAC)
                    || header_len == 0
                    || header_len > MAX_HEADER
                    || body_len > MAX_BODY
                {
                    return violation("bad frame lengths");
                }
                if body_len != 0 && kind != Kind::Page {
                    return violation("unexpected body");
                }
                let mac = flags == FLAG_MAC;
                if mac != auth.is_some() {
                    return violation("frame authentication does not match the session state");
                }
                let mut prefix = [0u8; PREFIX_LEN];
                prefix.copy_from_slice(p);
                self.stage = Stage::Rest {
                    kind,
                    prefix,
                    header_len,
                    body_len,
                    mac,
                };
                self.need = header_len + body_len + if mac { MAC_LEN } else { 0 };
                self.buf = Vec::with_capacity(self.need.min(64 * 1024));
                Ok((take, None))
            }
            Stage::Rest {
                kind,
                prefix,
                header_len,
                body_len,
                mac,
            } => {
                let raw = &self.buf[..header_len];
                let body = &self.buf[header_len..header_len + body_len];
                if mac {
                    let auth = auth.ok_or(ProtocolError::Violation("missing session key"))?;
                    let tag = hmac(&auth.key, &[auth.session.as_bytes(), &prefix, raw, body]);
                    if !same(&tag, &self.buf[header_len + body_len..]) {
                        return violation("bad frame MAC");
                    }
                }
                if !raw.is_ascii() {
                    return violation("header is not ASCII JSON");
                }
                let header = match serde_json::from_slice::<Value>(raw) {
                    Ok(Value::Object(map)) => map,
                    _ => return violation("header is not a JSON object"),
                };
                let frame = Frame {
                    kind,
                    header,
                    body: body.to_vec(),
                };
                *self = Self::new();
                Ok((take, Some(frame)))
            }
        }
    }
}

// ------------------------------------------------------------------------------- fields

pub fn text_field<'a>(header: &'a Map<String, Value>, name: &str, limit: usize) -> Result<&'a str> {
    match header.get(name) {
        Some(Value::String(s)) if s.chars().count() <= limit => Ok(s),
        _ => violation("bad text field"),
    }
}

pub fn hex_field<'a>(header: &'a Map<String, Value>, name: &str, len: usize) -> Result<&'a str> {
    match header.get(name) {
        Some(Value::String(s)) if s.len() == len && is_lower_hex(s) => Ok(s),
        _ => violation("bad hex field"),
    }
}

pub fn int_field(header: &Map<String, Value>, name: &str, low: i64, high: i64) -> Result<i64> {
    match header.get(name) {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) if (low..=high).contains(&v) => Ok(v),
            _ => violation("integer field out of range"),
        },
        _ => violation("bad integer field"),
    }
}

/// Capabilities named by a peer. Absent is the IGTV/1 baseline; a malformed list is a violation.
pub fn caps_field(header: &Map<String, Value>) -> Result<Vec<String>> {
    match header.get("caps") {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) if items.len() <= MAX_CAPS => items
            .iter()
            .map(|item| match item {
                Value::String(s) if !s.is_empty() && s.len() <= 16 && s.is_ascii() => Ok(s.clone()),
                _ => violation("bad capability"),
            })
            .collect(),
        Some(_) => violation("bad capabilities"),
    }
}

/// Builds a header from `(name, value)` pairs.
pub fn header<const N: usize>(fields: [(&str, Value); N]) -> Map<String, Value> {
    fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

/// What a receiver offers in HELLO.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub receiver: String,
    pub name: String,
    pub nonce: String,
    pub max_width: u32,
    pub max_height: u32,
    pub max_body: usize,
    pub caps: Vec<String>,
    /// The receiver also takes JPEG pages (PNG is required of every receiver).
    pub jpeg: bool,
}

impl Hello {
    pub fn parse(frame: &Frame) -> Result<Self> {
        if frame.kind != Kind::Hello || frame.header.get("proto") != Some(&Value::from(1)) {
            return violation("expected HELLO");
        }
        let h = &frame.header;
        let formats = match h.get("formats") {
            Some(Value::Array(items)) => items,
            _ => return violation("bad formats"),
        };
        if !formats.iter().any(|f| f == "png") {
            return violation("receiver offers no supported format");
        }
        Ok(Self {
            receiver: hex_field(h, "receiver", 32)?.to_owned(),
            name: text_field(h, "name", 64)?.to_owned(),
            nonce: hex_field(h, "nonce", 32)?.to_owned(),
            max_width: int_field(h, "max_width", 1, MAX_WIDTH as i64)? as u32,
            max_height: int_field(h, "max_height", 1, MAX_HEIGHT as i64)? as u32,
            max_body: int_field(h, "max_body", 1, MAX_BODY as i64)? as usize,
            caps: caps_field(h)?,
            jpeg: formats.iter().any(|f| f == "jpeg"),
        })
    }

    pub fn offers(&self, cap: &str) -> bool {
        self.caps.iter().any(|c| c == cap)
    }
}

/// Strictly increasing per-direction frame numbers.
#[derive(Debug, Default)]
pub struct Sequence {
    sent: i64,
    received: i64,
}

impl Sequence {
    pub fn next_out(&mut self) -> i64 {
        self.sent += 1;
        self.sent
    }

    pub fn accept(&mut self, header: &Map<String, Value>) -> Result<i64> {
        let seq = int_field(header, "seq", 1, i32::MAX as i64)?;
        if seq != self.received + 1 {
            return violation("frame out of sequence");
        }
        self.received = seq;
        Ok(seq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> (String, String, String, String) {
        let h = |start: u8| hex(&(start..start + 16).collect::<Vec<_>>());
        (h(0), h(16), h(32), h(48))
    }

    /// PROTOCOL.md test vectors, shared with test_igtv.py and ReceiverTask.brs.
    #[test]
    fn reproduces_the_protocol_vectors() {
        let (r, s, nr, ns) = ids();
        let ctx = context(&r, &s, &nr, &ns);
        assert_eq!(
            pair_proof("123456", &ctx),
            "164fff06fd1e6bcdff56e76457a93f11d3af6dc0edb1d7a1ff363504b456936f"
        );
        let key = pair_key("123456", &ctx);
        assert_eq!(
            hex(&key),
            "b1fe2984755f09792adca496a98596de5c1a438cd7c93c1f7a1c88523c615f52"
        );
        assert_eq!(
            auth_mac(&key, &ctx),
            "ef2ffd8a28e701f6d0e624b1f14c4e2d87d06414056d8505ba79717625130799"
        );
        let session = "ab".repeat(16);
        assert_eq!(
            welcome_mac(&key, &ctx, &session),
            "f47d606922d5bc16a18740a8f2af9fd9da2abf80acf3e3b0bf728343afc82fb4"
        );
        let auth = SessionKey { key, session };
        let ping = encode(Kind::Ping, &header([("seq", 1.into())]), &[], Some(&auth)).unwrap();
        assert_eq!(
            hex(&ping),
            "494754560109000100000009000000007b22736571223a317d\
             7734c9bb9dfbca437b4ca1babda23c9df40f6748b919cf47d740e93c55064ea3"
        );
    }

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        assert_eq!(
            hex(&hmac(b"Jefe", &[b"what do ya want ", b"for nothing?"])),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Keys longer than the block are hashed first (RFC 4231 case 6).
        assert_eq!(
            hex(&hmac(
                &[0xaa; 131],
                &[b"Test Using Larger Than Block-Size Key - Hash Key First"]
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    fn read_all(bytes: &[u8], auth: Option<&SessionKey>) -> Result<Vec<Frame>> {
        let mut reader = FrameReader::new();
        let mut frames = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            // One byte at a time: partial reads must never lose or reorder data.
            let (used, frame) = reader.push(&rest[..1], auth)?;
            rest = &rest[used..];
            frames.extend(frame);
        }
        Ok(frames)
    }

    #[test]
    fn frames_round_trip_byte_by_byte_and_escape_non_ascii() {
        let auth = SessionKey {
            key: [7; 32],
            session: "cd".repeat(16),
        };
        let page = header([("seq", 1.into()), ("title", "Ōkami 🐺".into())]);
        let bytes = encode(Kind::Page, &page, b"img", Some(&auth)).unwrap();
        assert!(bytes[PREFIX_LEN..bytes.len() - MAC_LEN - 3].is_ascii());
        let frames = read_all(&bytes, Some(&auth)).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].header, page);
        assert_eq!(frames[0].body, b"img");
    }

    #[test]
    fn every_framing_rule_is_enforced() {
        let auth = SessionKey {
            key: [7; 32],
            session: "cd".repeat(16),
        };
        let ping = encode(Kind::Ping, &header([("seq", 1.into())]), &[], Some(&auth)).unwrap();
        // Bad MAC, wrong session, plain frame inside a session, MAC frame before one.
        let mut tampered = ping.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(read_all(&tampered, Some(&auth)).is_err());
        let other = SessionKey {
            key: [7; 32],
            session: "ef".repeat(16),
        };
        assert!(read_all(&ping, Some(&other)).is_err());
        assert!(read_all(&ping, None).is_err());
        let plain = encode(Kind::Ping, &header([("seq", 1.into())]), &[], None).unwrap();
        assert!(read_all(&plain, Some(&auth)).is_err());
        // Magic, version, type, flags, lengths, body on a non-PAGE frame.
        for (offset, value) in [(0, b'X'), (4, 2), (5, 13), (5, 0), (7, 2)] {
            let mut bad = plain.clone();
            bad[offset] = value;
            assert!(read_all(&bad, None).is_err(), "offset {offset}");
        }
        let mut huge = plain.clone();
        huge[8..12].copy_from_slice(&(MAX_HEADER as u32 + 1).to_be_bytes());
        assert!(read_all(&huge, None).is_err());
        let mut zero = plain.clone();
        zero[8..12].copy_from_slice(&0u32.to_be_bytes());
        assert!(read_all(&zero, None).is_err());
        let mut body = plain.clone();
        body[12..16].copy_from_slice(&1u32.to_be_bytes());
        assert!(read_all(&body, None).is_err());
        // Not a JSON object.
        let mut list = plain.clone();
        let start = PREFIX_LEN;
        list.splice(start.., b"[1,2,3,4]".iter().copied());
        assert!(read_all(&list, None).is_err());
        // The encoder refuses what the reader would refuse.
        assert!(encode(Kind::Key, &header([("seq", 1.into())]), b"x", None).is_err());
    }

    #[test]
    fn sequence_rejects_repeats_gaps_and_bad_types() {
        let mut seq = Sequence::default();
        assert_eq!(seq.accept(&header([("seq", 1.into())])), Ok(1));
        assert!(seq.accept(&header([("seq", 1.into())])).is_err());
        assert!(seq.accept(&header([("seq", 3.into())])).is_err());
        assert!(seq.accept(&header([("seq", "2".into())])).is_err());
        assert!(seq.accept(&header([("seq", 2.5.into())])).is_err());
        assert_eq!(seq.accept(&header([("seq", 2.into())])), Ok(2));
    }

    #[test]
    fn hello_parses_baseline_and_nav1_receivers() {
        let mut h = header([
            ("proto", 1.into()),
            ("receiver", "0a".repeat(16).into()),
            ("name", "Ignite TV - Den".into()),
            ("nonce", "0b".repeat(16).into()),
            ("max_width", 1920.into()),
            ("max_height", 1080.into()),
            ("max_body", (MAX_BODY as i64).into()),
            ("formats", serde_json::json!(["png", "jpeg"])),
        ]);
        let frame = |h: &Map<String, Value>| Frame {
            kind: Kind::Hello,
            header: h.clone(),
            body: Vec::new(),
        };
        let baseline = Hello::parse(&frame(&h)).unwrap();
        assert!(!baseline.offers(CAP_NAV1));
        h.insert("caps".into(), serde_json::json!(["nav1", "future"]));
        assert!(Hello::parse(&frame(&h)).unwrap().offers(CAP_NAV1));
        h.insert("caps".into(), serde_json::json!("nav1"));
        assert!(Hello::parse(&frame(&h)).is_err());
        h.remove("caps");
        h.insert("formats".into(), serde_json::json!(["jpeg"]));
        assert!(Hello::parse(&frame(&h)).is_err());
    }
}

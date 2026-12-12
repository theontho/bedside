//! The token handshake's messages and token format (protocol version 2;
//! docs/PROTOCOL.md "Authentication").
//!
//! - The daemon keeps one line per client in its tokens file
//!   (`NAME SECRET`, the secret 64 hex digits = 256 bits).
//! - A client asks for a challenge (`a`); the daemon answers `A` with its
//!   mode and a fresh 32-byte nonce for this connection. The client answers
//!   `h` with its name and `HMAC-SHA256(secret, nonce || "bedside-auth-v1")`;
//!   the daemon checks it and answers `K`, or `E` and closes.
//! - No secret crosses the wire, and a response is good for one nonce, so
//!   one seen on the network cannot be replayed on another connection.
//! - The local socket or pipe never needs a token.
//!
//! The HMAC itself is in `bedside-client` (its `remote` feature), so this
//! crate needs no cryptography.
use crate::codec::{Corrupt, Reader};

/// Bytes in a secret.
pub const SECRET_LEN: usize = 32;
/// Bytes in a challenge's nonce.
pub const NONCE_LEN: usize = 32;
/// Bytes in a response's MAC.
pub const MAC_LEN: usize = 32;
/// Appended to the nonce before the MAC, so a tag is bound to this use.
pub const CONTEXT: &[u8] = b"bedside-auth-v1";
/// Longest client name in a tokens file.
pub const MAX_NAME: usize = 64;

/// A client's secret.
pub type Secret = [u8; SECRET_LEN];
/// A challenge's nonce.
pub type Nonce = [u8; NONCE_LEN];

/// Handshake request types.
pub mod req {
    /// no payload: ask for a challenge (answer `A`)
    pub const HELLO: u8 = b'a';
    /// str16 name, 32-byte MAC (answer `K`, or `E` and the connection closes)
    pub const RESPONSE: u8 = b'h';
}

/// Handshake answer types.
pub mod resp {
    /// u8 mode (0 off, 2 required), then 32-byte nonce unless off
    pub const CHALLENGE: u8 = b'A';
    /// authenticated: text, the client name
    pub const OK: u8 = b'K';
}

/// `E` frame texts of the handshake.
pub mod err {
    /// a request other than `a`/`h` before authenticating, with auth = required
    pub const REQUIRED: &str = "AuthRequired";
    /// unknown name, wrong or revoked secret
    pub const FAILED: &str = "AuthFailed";
    /// too many failed attempts from this address; try later
    pub const RATE: &str = "RateLimited";
    /// `h` without a challenge, a second challenge, `a` after authenticating
    pub const STATE: &str = "AuthState";
    /// a malformed `h` payload
    pub const CORRUPT: &str = "AuthCorrupt";
}

// ------------------------------------------------------------------- mode

/// `[api] auth`: who may use the TCP listeners.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// no authentication
    Off = 0,
    // 1 was "optional" (clients without a token served); no longer valid
    /// every TCP client must authenticate first
    Required = 2,
}

impl Mode {
    /// The mode named `s` in a config (`off`, `required`).
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "off" => Some(Mode::Off),
            "required" => Some(Mode::Required),
            _ => None,
        }
    }
    /// The mode of an `A` frame's first byte.
    pub fn from_u8(b: u8) -> Option<Mode> {
        match b {
            0 => Some(Mode::Off),
            2 => Some(Mode::Required),
            _ => None,
        }
    }
    /// The mode's name in a config and in the info (`auth=`).
    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Required => "required",
        }
    }
}

// ------------------------------------------------------------ token format

/// Lower-case hex of `b`.
pub fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

/// A secret from its 64 hex digits.
pub fn unhex(s: &str) -> Option<Secret> {
    let b = s.as_bytes();
    if b.len() != 2 * SECRET_LEN {
        return None;
    }
    let mut out = [0u8; SECRET_LEN];
    for (i, o) in out.iter_mut().enumerate() {
        let d = |c: u8| (c as char).to_digit(16);
        *o = (d(b[2 * i])? * 16 + d(b[2 * i + 1])?) as u8;
    }
    Some(out)
}

/// Whether `s` may name a token: letters, digits, `.`, `_` and `-`, at
/// most [`MAX_NAME`] bytes.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_NAME && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

// --------------------------------------------------------------- messages

/// Parse an `h` payload: str16 name, 32-byte MAC, nothing after.
pub fn parse_response(payload: &[u8]) -> Result<(&str, &[u8]), Corrupt> {
    let mut r = Reader::new(payload);
    let name = crate::read_str16(&mut r)?;
    let tag = r.take(MAC_LEN)?;
    if r.rest() != 0 {
        return Err(Corrupt);
    }
    Ok((name, tag))
}

/// An `h` frame: the client's name and its MAC of the nonce.
pub fn encode_response(b: &mut Vec<u8>, name: &str, tag: &[u8; MAC_LEN]) {
    let at = crate::begin(b, req::RESPONSE);
    crate::str16(b, name);
    b.extend_from_slice(tag);
    crate::end(b, at);
}

/// Parse an `A` payload: the daemon's mode and, unless off, the nonce.
pub fn parse_challenge(payload: &[u8]) -> Result<(Mode, Option<Nonce>), Corrupt> {
    let mut r = Reader::new(payload);
    let mode = Mode::from_u8(r.byte()?).ok_or(Corrupt)?;
    if mode == Mode::Off {
        return Ok((mode, None));
    }
    let n: Nonce = r.take(NONCE_LEN)?.try_into().map_err(|_| Corrupt)?;
    Ok((mode, Some(n)))
}

/// An `A` frame: the mode and, unless off, the nonce.
pub fn encode_challenge(b: &mut Vec<u8>, mode: Mode, nonce: Option<&Nonce>) {
    let at = crate::begin(b, resp::CHALLENGE);
    b.push(mode as u8);
    if let Some(n) = nonce {
        b.extend_from_slice(n);
    }
    crate::end(b, at);
}

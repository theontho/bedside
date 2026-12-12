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
    /// no payload, or a [`caps`](super::caps) byte: ask for a challenge
    /// (answer `A`)
    pub const HELLO: u8 = b'a';
    /// str16 name, 32-byte MAC (answer `K`, or `E` and the connection closes)
    pub const RESPONSE: u8 = b'h';
    /// str16 name, then the first Noise handshake message: authenticate and
    /// start an encrypted session (answer `X`, or `E` and the connection
    /// closes); see [`Encrypt`](super::Encrypt)
    pub const KEY_EXCHANGE: u8 = b'x';
}

/// Handshake answer types.
pub mod resp {
    /// u8 mode (0 off, 2 required), then 32-byte nonce unless off, then a
    /// [`caps`](super::caps) byte if the `a` carried one
    pub const CHALLENGE: u8 = b'A';
    /// authenticated: text, the client name
    pub const OK: u8 = b'K';
    /// the second Noise handshake message: authenticated, and every byte
    /// after this frame, both ways, is an encrypted record
    pub const KEY_EXCHANGE: u8 = b'X';
}

/// The capability byte a client may send with `a` and a daemon then
/// appends to `A` (docs/PROTOCOL.md, "Encryption").
pub mod caps {
    /// in `a`: the client can encrypt and wants to; in `A`: the daemon
    /// offers encryption
    pub const ENCRYPT: u8 = 1;
    /// in `A`: the daemon serves TCP clients only over encryption
    pub const REQUIRED: u8 = 2;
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
    /// the daemon serves TCP clients only over an encrypted session, and
    /// this one did not ask for it
    pub const ENCRYPT_REQUIRED: &str = "EncryptRequired";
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

// ------------------------------------------------------------- encryption

/// The Noise protocol of an encrypted session: the NNpsk0 pattern with the
/// token's secret as the pre-shared key, X25519, ChaCha20-Poly1305 and
/// SHA-256 (docs/PROTOCOL.md, "Encryption").
pub const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
/// The start of the Noise prologue, so a handshake is bound to this use.
pub const NOISE_CONTEXT: &[u8] = b"bedside-noise-v1";
/// Bytes of the first Noise message (an ephemeral key and the tag of an
/// empty payload).
pub const NOISE_MSG1_LEN: usize = 48;
/// Bytes of an encrypted record's length field.
pub const RECORD_HEADER: usize = 2;
/// Largest ciphertext in one record (a Noise transport message).
pub const MAX_RECORD: usize = 65535;
/// Bytes of a record's authentication tag.
pub const RECORD_TAG: usize = 16;
/// Largest plaintext in one record.
pub const MAX_RECORD_PLAIN: usize = MAX_RECORD - RECORD_TAG;

/// Whether TCP connections are encrypted: `[api] encrypt` on a daemon,
/// a host's `encrypt` on a client.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Encrypt {
    /// never: the plain token handshake (what every bedside before the
    /// `encrypt` feature does)
    #[default]
    Off,
    /// when the other side offers it; plain otherwise
    On,
    /// only encrypted: a peer that cannot encrypt is refused
    Required,
}

impl Encrypt {
    /// The setting named `s` (`off`, `on`, `required`).
    pub fn parse(s: &str) -> Option<Encrypt> {
        match s {
            "off" => Some(Encrypt::Off),
            "on" => Some(Encrypt::On),
            "required" => Some(Encrypt::Required),
            _ => None,
        }
    }
    /// The setting's name in a config.
    pub fn name(self) -> &'static str {
        match self {
            Encrypt::Off => "off",
            Encrypt::On => "on",
            Encrypt::Required => "required",
        }
    }
    /// The [`caps`] byte a daemon with this setting appends to `A`.
    pub fn caps(self) -> u8 {
        match self {
            Encrypt::Off => 0,
            Encrypt::On => caps::ENCRYPT,
            Encrypt::Required => caps::ENCRYPT | caps::REQUIRED,
        }
    }
}

/// An `a` frame, with a [`caps`] byte unless None (None is the `a` of
/// every client before encryption).
pub fn encode_hello(b: &mut Vec<u8>, caps: Option<u8>) {
    let at = crate::begin(b, req::HELLO);
    if let Some(c) = caps {
        b.push(c);
    }
    crate::end(b, at);
}

/// The [`caps`] byte of an `a` payload: None when it has none. Bytes after
/// it are left for later versions.
pub fn parse_hello(payload: &[u8]) -> Option<u8> {
    payload.first().copied()
}

/// An `A` payload in full: the mode, the nonce (unless off) and, when the
/// `a` carried one, the daemon's [`caps`] byte (None: the `A` of a daemon
/// that knows no caps, or of any daemon to an `a` without them).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Challenge {
    /// the daemon's auth mode
    pub mode: Mode,
    /// the nonce to answer (mode `Required`)
    pub nonce: Option<Nonce>,
    /// the daemon's caps byte
    pub caps: Option<u8>,
}

impl Challenge {
    /// Whether the daemon offers an encrypted session.
    pub fn offers_encryption(&self) -> bool {
        self.caps.is_some_and(|c| c & caps::ENCRYPT != 0)
    }
    /// Whether the daemon serves TCP clients only encrypted.
    pub fn requires_encryption(&self) -> bool {
        self.caps.is_some_and(|c| c & caps::REQUIRED != 0)
    }
}

/// Parse an `A` payload with its caps byte ([`parse_challenge`] reads the
/// mode and nonce only). Bytes after the caps byte are left for later
/// versions.
pub fn parse_challenge_full(payload: &[u8]) -> Result<Challenge, Corrupt> {
    let mut r = Reader::new(payload);
    let mode = Mode::from_u8(r.byte()?).ok_or(Corrupt)?;
    let nonce = match mode {
        Mode::Off => None,
        Mode::Required => Some(r.take(NONCE_LEN)?.try_into().map_err(|_| Corrupt)?),
    };
    let caps = r.byte().ok();
    Ok(Challenge { mode, nonce, caps })
}

/// An `A` frame with a caps byte.
pub fn encode_challenge_caps(b: &mut Vec<u8>, mode: Mode, nonce: Option<&Nonce>, caps: u8) {
    let at = crate::begin(b, resp::CHALLENGE);
    b.push(mode as u8);
    if let Some(n) = nonce {
        b.extend_from_slice(n);
    }
    b.push(caps);
    crate::end(b, at);
}

/// An `x` frame: the client's name and its first Noise message.
pub fn encode_key_exchange(b: &mut Vec<u8>, name: &str, msg: &[u8]) {
    let at = crate::begin(b, req::KEY_EXCHANGE);
    crate::str16(b, name);
    b.extend_from_slice(msg);
    crate::end(b, at);
}

/// Parse an `x` payload: str16 name, then the Noise message (exactly
/// [`NOISE_MSG1_LEN`] bytes).
pub fn parse_key_exchange(payload: &[u8]) -> Result<(&str, &[u8]), Corrupt> {
    let mut r = Reader::new(payload);
    let name = crate::read_str16(&mut r)?;
    let msg = r.take(NOISE_MSG1_LEN)?;
    if r.rest() != 0 {
        return Err(Corrupt);
    }
    Ok((name, msg))
}

/// The Noise prologue both sides start from: [`NOISE_CONTEXT`], the
/// client's caps byte (from its `a`), the whole `A` payload the daemon
/// sent (mode, nonce, caps) and the token name. It binds the session to
/// this connection's nonce (a recorded `x` is useless on another
/// connection) and to the capabilities both sides announced (an attacker
/// who changes them breaks the handshake).
pub fn noise_prologue(client_caps: u8, challenge: &[u8], name: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(NOISE_CONTEXT.len() + 1 + challenge.len() + name.len());
    p.extend_from_slice(NOISE_CONTEXT);
    p.push(client_caps);
    p.extend_from_slice(challenge);
    p.extend_from_slice(name.as_bytes());
    p
}

/// Length of the encrypted record at the start of `buf`, its 2-byte
/// header included: None until all of it is buffered; Corrupt when the
/// ciphertext is shorter than a tag (a record holds at least one byte).
pub fn record_size(buf: &[u8]) -> Result<Option<usize>, Corrupt> {
    let Some(h) = buf.first_chunk::<RECORD_HEADER>() else { return Ok(None) };
    let n = u16::from_le_bytes(*h) as usize;
    if n <= RECORD_TAG {
        return Err(Corrupt);
    }
    Ok((buf.len() >= RECORD_HEADER + n).then_some(RECORD_HEADER + n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_settings() {
        for e in [Encrypt::Off, Encrypt::On, Encrypt::Required] {
            assert_eq!(Encrypt::parse(e.name()), Some(e));
        }
        assert_eq!(Encrypt::parse("optional"), None);
        assert_eq!(Encrypt::default(), Encrypt::Off);
        assert_eq!((Encrypt::Off.caps(), Encrypt::On.caps(), Encrypt::Required.caps()), (0, 1, 3));
    }

    #[test]
    fn hello_and_challenge_with_caps() {
        let mut b = Vec::new();
        encode_hello(&mut b, None);
        assert_eq!(b, [1, 0, 0, 0, b'a']);
        b.clear();
        encode_hello(&mut b, Some(caps::ENCRYPT));
        assert_eq!(b, [2, 0, 0, 0, b'a', 1]);
        assert_eq!(parse_hello(&b[5..]), Some(1));
        assert_eq!(parse_hello(&[]), None);
        let n = [9u8; NONCE_LEN];
        b.clear();
        encode_challenge_caps(&mut b, Mode::Required, Some(&n), 3);
        let c = parse_challenge_full(&b[5..]).unwrap();
        assert_eq!(c, Challenge { mode: Mode::Required, nonce: Some(n), caps: Some(3) });
        assert!(c.offers_encryption() && c.requires_encryption());
        // an old client reads it as before: the caps byte is ignored
        assert_eq!(parse_challenge(&b[5..]).unwrap(), (Mode::Required, Some(n)));
        // an old daemon's A has no caps
        b.clear();
        encode_challenge(&mut b, Mode::Required, Some(&n));
        let c = parse_challenge_full(&b[5..]).unwrap();
        assert!(c.caps.is_none() && !c.offers_encryption());
        assert_eq!(parse_challenge_full(&[0, 1]).unwrap(), Challenge { mode: Mode::Off, nonce: None, caps: Some(1) });
        assert!(parse_challenge_full(&[2, 1, 2]).is_err());
        assert!(parse_challenge_full(&[]).is_err());
        assert!(parse_challenge_full(&[7]).is_err());
    }

    #[test]
    fn key_exchange_frames() {
        let mut b = Vec::new();
        let msg = [5u8; NOISE_MSG1_LEN];
        encode_key_exchange(&mut b, "laptop", &msg);
        assert_eq!(b[4], b'x');
        assert_eq!(parse_key_exchange(&b[5..]).unwrap(), ("laptop", &msg[..]));
        assert!(parse_key_exchange(&b[5..b.len() - 1]).is_err(), "short");
        let mut long = b[5..].to_vec();
        long.push(0);
        assert!(parse_key_exchange(&long).is_err(), "trailing bytes");
        assert!(parse_key_exchange(&[]).is_err());
        let p = noise_prologue(1, &[2, 3], "ab");
        assert_eq!(p, [NOISE_CONTEXT, &[1, 2, 3], b"ab"].concat());
    }

    #[test]
    fn record_sizes() {
        assert_eq!(record_size(&[]), Ok(None));
        assert_eq!(record_size(&[17]), Ok(None));
        assert_eq!(record_size(&[17, 0]), Ok(None));
        assert_eq!(record_size(&[17, 0, 1, 2]), Ok(None));
        let mut r = vec![17, 0];
        r.extend([0u8; 17]);
        assert_eq!(record_size(&r), Ok(Some(19)));
        assert_eq!(record_size(&[16, 0]), Err(Corrupt));
        assert_eq!(record_size(&[0, 0]), Err(Corrupt));
        assert_eq!(record_size(&[0xff, 0xff]), Ok(None));
    }
}

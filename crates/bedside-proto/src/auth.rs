//! The handshake every connection starts with, and the token format
//! (docs/PROTOCOL.md, "Handshake").
//!
//! - The client sends a hello (`a`) with its protocol version; the daemon
//!   answers its challenge (`A`): its version, its auth mode and, where a
//!   token is required, a fresh 32-byte nonce for this connection. A
//!   daemon of another version answers an `E` that says which side to
//!   upgrade ([`err::CLIENT_TOO_OLD`], [`err::CLIENT_TOO_NEW`]); a client
//!   that gets a challenge of another version stops there.
//! - Where a token is required (TCP with `[api] auth = "required"`), the
//!   client answers `x`: its token's name and the first message of a
//!   Noise handshake keyed by the token's secret; the daemon answers `X`
//!   with the second, and every byte after that, both ways, is an
//!   encrypted record. No secret crosses the wire, a recorded `x` is
//!   useless on another connection, and each side proves to the other that
//!   it holds the secret.
//! - The local socket or pipe, and TCP with auth off, need no token: the
//!   challenge says so and the client goes on in the clear.
//!
//! The Noise handshake itself is in `bedside-client` (its `remote`
//! feature), so this crate needs no cryptography.
use crate::codec::{Corrupt, Reader};

/// Bytes in a secret.
pub const SECRET_LEN: usize = 32;
/// Bytes in a challenge's nonce.
pub const NONCE_LEN: usize = 32;
/// Longest client name in a tokens file.
pub const MAX_NAME: usize = 64;

/// A client's secret.
pub type Secret = [u8; SECRET_LEN];
/// A challenge's nonce.
pub type Nonce = [u8; NONCE_LEN];

/// Handshake request types.
pub mod req {
    /// u32 protocol version: the first frame of every connection (answer
    /// `A`, or `E` and the connection closes)
    pub const HELLO: u8 = b'a';
    /// str16 name, then the first Noise handshake message: authenticate and
    /// start the encrypted session (answer `X`, or `E` and the connection
    /// closes)
    pub const KEY_EXCHANGE: u8 = b'x';
}

/// Handshake answer types.
pub mod resp {
    /// u32 protocol version, u8 mode (0 off, 2 required), then the 32-byte
    /// nonce with mode 2
    pub const CHALLENGE: u8 = b'A';
    /// the second Noise handshake message: authenticated, and every byte
    /// after this frame, both ways, is an encrypted record
    pub const KEY_EXCHANGE: u8 = b'X';
}

/// `E` frame texts of the handshake.
pub mod err {
    /// a request other than `a` first, or before authenticating with auth
    /// = required
    pub const REQUIRED: &str = "AuthRequired";
    /// unknown name, wrong or revoked secret
    pub const FAILED: &str = "AuthFailed";
    /// too many failed attempts from this address; try later (bedside 0.4.3
    /// and earlier; later daemons never refuse for it)
    pub const RATE: &str = "RateLimited";
    /// `x` without a challenge that asked for a token, a second `a`
    pub const STATE: &str = "AuthState";
    /// a malformed `a` or `x` payload
    pub const CORRUPT: &str = "AuthCorrupt";
    /// What every error about the protocol version starts with: `Version`,
    /// the daemon's version, a colon, then words for the user
    /// ([`super::parse_version_error`]). A client of any version shows
    /// the text as it is.
    pub const VERSION_PREFIX: &str = "Version ";
    /// The answer to a client of an older protocol: a hello without a
    /// version (protocol 3 and before) or with an older one, or a first
    /// request that is not a hello (an older client on the local socket).
    pub const CLIENT_TOO_OLD: &str = "Version 4: this daemon speaks bedside protocol 4 (bedside 0.4.0 or later); upgrade bedside on the client";
    /// The answer to a hello of a newer protocol.
    pub const CLIENT_TOO_NEW: &str = "Version 4: this daemon speaks bedside protocol 4, older than the client's; upgrade bedside on the daemon's host";
}

// ------------------------------------------------------------------- mode

/// `[api] auth`: who may use the TCP listeners. Exhaustive on purpose: a
/// new mode would change the handshake (a new protocol [`VERSION`]), and
/// a match on the mode should then fail to build rather than let a client
/// fall through to an unchecked arm.
///
/// [`VERSION`]: crate::VERSION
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
    /// The mode byte of an `A` frame.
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

/// The hello (`a`): this protocol's [`VERSION`](crate::VERSION).
pub fn hello_frame(b: &mut Vec<u8>) {
    let at = crate::begin(b, req::HELLO);
    b.extend_from_slice(&crate::VERSION.to_le_bytes());
    crate::end(b, at);
}

/// The protocol version of an `a` payload: None when it has none (a client
/// of protocol 3 or before sent no payload or one byte).
pub fn hello_version(payload: &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(*payload.first_chunk::<4>()?))
}

/// The `E` text for a hello of `version` (None: none), or None when it is
/// this protocol's.
pub fn version_error(version: Option<u32>) -> Option<&'static str> {
    match version {
        Some(crate::VERSION) => None,
        Some(v) if v > crate::VERSION => Some(err::CLIENT_TOO_NEW),
        _ => Some(err::CLIENT_TOO_OLD),
    }
}

/// The daemon's version in an `E` text about the protocol version
/// ([`err::VERSION_PREFIX`]): `Version 4: ...` is 4. None for any other
/// text.
pub fn parse_version_error(text: &str) -> Option<u32> {
    let rest = text.strip_prefix(err::VERSION_PREFIX)?;
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// A challenge (`A`) as a client reads it ([`parse_challenge`]). Later
/// versions may add fields.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[non_exhaustive]
pub struct Challenge {
    /// the daemon's protocol version; 3 for the challenge of a daemon of
    /// protocol 3 (bedside 0.3), which sent none
    pub version: u32,
    /// the daemon's auth mode
    pub mode: Mode,
    /// the nonce, with mode [`Mode::Required`]
    pub nonce: Option<Nonce>,
}

/// Parse an `A` payload: u32 version, u8 mode, the nonce with mode 2. The
/// challenge of a protocol 3 daemon starts with its mode byte (0 or 2)
/// instead: it reads as version 3, and its mode and nonce as that daemon
/// sent them, so a client can say which side to upgrade. Bytes after the
/// nonce (or after the mode when off) are corrupt in this version's
/// challenge.
pub fn parse_challenge(payload: &[u8]) -> Result<Challenge, Corrupt> {
    let mut r = Reader::new(payload);
    // a protocol 3 `A`: u8 mode, the nonce with mode 2, then perhaps a
    // caps byte; never a first byte of 4 or more
    if let Some(&m) = payload.first()
        && m < 4
    {
        let mode = Mode::from_u8(r.byte()?).ok_or(Corrupt)?;
        let nonce = match mode {
            Mode::Off => None,
            Mode::Required => Some(r.take(NONCE_LEN)?.try_into().map_err(|_| Corrupt)?),
        };
        return Ok(Challenge { version: 3, mode, nonce });
    }
    let version = r.u32le()?;
    if version != crate::VERSION {
        // another version's layout after the version: not read
        return Ok(Challenge { version, mode: Mode::Off, nonce: None });
    }
    let mode = Mode::from_u8(r.byte()?).ok_or(Corrupt)?;
    let nonce = match mode {
        Mode::Off => None,
        Mode::Required => Some(r.take(NONCE_LEN)?.try_into().map_err(|_| Corrupt)?),
    };
    if r.rest() != 0 {
        return Err(Corrupt);
    }
    Ok(Challenge { version, mode, nonce })
}

/// An `A` frame: this protocol's version, the mode and, unless off, the
/// nonce.
pub fn challenge_frame(b: &mut Vec<u8>, mode: Mode, nonce: Option<&Nonce>) {
    let at = crate::begin(b, resp::CHALLENGE);
    b.extend_from_slice(&crate::VERSION.to_le_bytes());
    b.push(mode as u8);
    if let Some(n) = nonce {
        b.extend_from_slice(n);
    }
    crate::end(b, at);
}

// ------------------------------------------------------------- encryption

/// The Noise protocol of the encrypted session: the NNpsk0 pattern with the
/// token's secret as the pre-shared key, X25519, ChaCha20-Poly1305 and
/// SHA-256 (docs/PROTOCOL.md, "Encryption").
pub const NOISE_PARAMS: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
/// The start of the Noise prologue, so a handshake is bound to this use
/// and this protocol version.
pub const NOISE_CONTEXT: &[u8] = b"bedside-noise-v2";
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

/// An `x` frame: the client's name and its first Noise message.
pub fn key_exchange_frame(b: &mut Vec<u8>, name: &str, msg: &[u8]) {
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

/// The Noise prologue both sides start from: [`NOISE_CONTEXT`], the whole
/// `a` payload the client sent (its version), the whole `A` payload the
/// daemon sent (version, mode, nonce) and the token name. It binds the
/// session to this connection's nonce (a recorded `x` is useless on
/// another connection) and to the versions both sides announced (an
/// attacker who changes them breaks the handshake).
pub fn noise_prologue(hello: &[u8], challenge: &[u8], name: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(NOISE_CONTEXT.len() + hello.len() + challenge.len() + name.len());
    p.extend_from_slice(NOISE_CONTEXT);
    p.extend_from_slice(hello);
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
    fn hello_and_challenge() {
        let mut b = Vec::new();
        hello_frame(&mut b);
        assert_eq!(b, [5, 0, 0, 0, b'a', 4, 0, 0, 0]);
        assert_eq!(hello_version(&b[5..]), Some(crate::VERSION));
        assert_eq!(version_error(hello_version(&b[5..])), None);
        // protocol 3 hellos: none, or a caps byte
        for old in [&[][..], &[1]] {
            assert_eq!(version_error(hello_version(old)), Some(err::CLIENT_TOO_OLD));
        }
        assert_eq!(version_error(Some(3)), Some(err::CLIENT_TOO_OLD));
        assert_eq!(version_error(Some(5)), Some(err::CLIENT_TOO_NEW));
        for e in [err::CLIENT_TOO_OLD, err::CLIENT_TOO_NEW] {
            assert_eq!(parse_version_error(e), Some(crate::VERSION));
            assert!(e.contains(&format!("protocol {}", crate::VERSION)), "{e}");
        }
        assert_eq!(parse_version_error("Version 12"), Some(12));
        assert_eq!(parse_version_error("AuthFailed"), None);
        let n = [9u8; NONCE_LEN];
        b.clear();
        challenge_frame(&mut b, Mode::Required, Some(&n));
        assert_eq!(&b[4..10], [b'A', 4, 0, 0, 0, 2]);
        assert_eq!(parse_challenge(&b[5..]).unwrap(), Challenge { version: 4, mode: Mode::Required, nonce: Some(n) });
        b.clear();
        challenge_frame(&mut b, Mode::Off, None);
        assert_eq!(parse_challenge(&b[5..]).unwrap(), Challenge { version: 4, mode: Mode::Off, nonce: None });
        assert!(parse_challenge(&[&b[5..], &[0]].concat()).is_err(), "trailing bytes");
        assert!(parse_challenge(&[4, 0, 0, 0, 7]).is_err(), "unknown mode");
        assert!(parse_challenge(&[4, 0, 0, 0, 2, 1]).is_err(), "short nonce");
        // a protocol 3 daemon's challenges: mode, nonce, perhaps caps
        let mut old = vec![2];
        old.extend_from_slice(&n);
        for caps in [None, Some(3)] {
            let mut o = old.clone();
            o.extend(caps);
            assert_eq!(parse_challenge(&o).unwrap(), Challenge { version: 3, mode: Mode::Required, nonce: Some(n) });
        }
        assert_eq!(parse_challenge(&[0]).unwrap().version, 3);
        assert_eq!(parse_challenge(&[0, 0]).unwrap().version, 3);
        // a newer daemon's: its version, the rest not read
        assert_eq!(parse_challenge(&[5, 0, 0, 0, 9, 9]).unwrap().version, 5);
        assert!(parse_challenge(&[]).is_err() && parse_challenge(&[7]).is_err() && parse_challenge(&[4, 0]).is_err());
    }

    #[test]
    fn key_exchange_frames() {
        let mut b = Vec::new();
        let msg = [5u8; NOISE_MSG1_LEN];
        key_exchange_frame(&mut b, "laptop", &msg);
        assert_eq!(b[4], b'x');
        assert_eq!(parse_key_exchange(&b[5..]).unwrap(), ("laptop", &msg[..]));
        assert!(parse_key_exchange(&b[5..b.len() - 1]).is_err(), "short");
        let mut long = b[5..].to_vec();
        long.push(0);
        assert!(parse_key_exchange(&long).is_err(), "trailing bytes");
        assert!(parse_key_exchange(&[]).is_err());
        let p = noise_prologue(&[1], &[2, 3], "ab");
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

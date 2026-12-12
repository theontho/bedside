//! The client half of the token handshake (protocol version 2;
//! docs/PROTOCOL.md "Authentication"), and the HMAC both halves compute.
//!
//! A daemon with `[api] auth = "required"` serves a TCP client only after
//! it proves that it holds a secret from the daemon's tokens file: the
//! client asks for a challenge (`a`), the daemon sends a fresh nonce (`A`),
//! the client answers with its name and `HMAC-SHA256(secret, nonce ||
//! "bedside-auth-v1")` (`h`), and the daemon accepts (`K`) or refuses (`E`).
//! No secret crosses the wire. The local socket or pipe needs no token.
//!
//! A client's credentials are one line, `NAME SECRET`, as
//! `bedside token add NAME` prints it on the daemon's host; [`load_key`]
//! reads it from a private file (`file:PATH`) or a variable (`env:VAR`).
//!
//! [`open`] and [`handshake`] run the handshake on a blocking connection;
//! [`Handshake`] is the same, fed frame by frame, for an event loop.
use crate::conn::{Conn, ConnError};
use crate::transport::Stream;
#[cfg(feature = "remote")]
use bedside_proto::auth::{MAC_LEN, Nonce};
use bedside_proto::auth::{SECRET_LEN, Secret, err, parse_challenge, req, resp, unhex, valid_name};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(feature = "remote")]
use hmac::{Hmac, KeyInit, Mac};
#[cfg(feature = "remote")]
use sha2::Sha256;

// ----------------------------------------------------------------- crypto

/// The HMAC-SHA256 state after (nonce || CONTEXT) under `secret`.
#[cfg(feature = "remote")]
fn hmac_of(secret: &Secret, nonce: &Nonce) -> Hmac<Sha256> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).expect("HMAC takes any key length");
    m.update(nonce);
    m.update(bedside_proto::auth::CONTEXT);
    m
}

/// HMAC-SHA256(secret, nonce || CONTEXT): the tag of an `h` response.
#[cfg(feature = "remote")]
pub fn mac(secret: &Secret, nonce: &Nonce) -> [u8; MAC_LEN] {
    hmac_of(secret, nonce).finalize().into_bytes().into()
}

/// Whether `tag` is the MAC of `nonce` under `secret` (the daemon's
/// check); constant time in the tag's contents.
#[cfg(feature = "remote")]
pub fn verify(secret: &Secret, nonce: &Nonce, tag: &[u8]) -> bool {
    hmac_of(secret, nonce).verify_slice(tag).is_ok()
}

/// Short public fingerprint of a secret (the first 4 bytes of its SHA-256,
/// in hex), to tell tokens apart without showing them.
#[cfg(feature = "remote")]
pub fn fingerprint(secret: &Secret) -> String {
    use sha2::Digest;
    let h = Sha256::digest(secret);
    bedside_proto::auth::hex(&h[..4])
}

// -------------------------------------------------------------- key files

/// A secret file must belong to us and be unreadable by anyone else.
/// (Windows: not checked; files under the user's profile get an ACL that
/// admits only the user, SYSTEM and administrators.)
#[cfg(windows)]
pub fn check_private(_path: &Path, _md: &std::fs::Metadata) -> Result<(), String> {
    Ok(())
}

/// A secret file must belong to us and be unreadable by anyone else.
#[cfg(unix)]
pub fn check_private(path: &Path, md: &std::fs::Metadata) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // SAFETY: geteuid cannot fail.
    let me = unsafe { libc::geteuid() };
    if md.uid() != me {
        return Err(format!("{} belongs to uid {}, not to this user (uid {me})", path.display(), md.uid()));
    }
    let mode = md.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!("{} is readable by others (mode {mode:03o}); run: chmod 600 {}", path.display(), path.display()));
    }
    Ok(())
}

/// Read a secret file: at most 64 KiB, ours and private ([`check_private`]).
/// Ok(None) when it does not exist.
pub fn read_private(path: &Path) -> Result<Option<String>, String> {
    let md = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    check_private(path, &md)?;
    let b = read_file(path, 64 << 10).map_err(|e| format!("{}: {e}", path.display()))?;
    String::from_utf8(b).map(Some).map_err(|_| format!("{}: not UTF-8", path.display()))
}

/// Read a whole file, failing if it exceeds `max` bytes.
fn read_file(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut v = Vec::new();
    let n = (&mut f).take(max as u64 + 1).read_to_end(&mut v)?;
    if n > max {
        return Err(io::Error::other("file too large"));
    }
    Ok(v)
}

fn getenv(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

/// `~/x` under the home directory (bedside's config paths).
fn expand(p: &str) -> String {
    match p.strip_prefix("~/") {
        Some(rest) => {
            #[cfg(windows)]
            let home = getenv("USERPROFILE").or_else(|| getenv("HOME"));
            #[cfg(unix)]
            let home = getenv("HOME");
            let home = home.unwrap_or_else(|| if cfg!(windows) { std::env::temp_dir().to_string_lossy().into_owned() } else { "/tmp".into() });
            format!("{home}/{rest}")
        }
        None => p.to_string(),
    }
}

/// A client's credentials: its name in the daemon's tokens file and the secret.
#[derive(Clone)]
pub struct Key {
    /// the token's name
    pub name: String,
    /// the token's secret
    pub secret: Secret,
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        #[cfg(feature = "remote")]
        let fp = fingerprint(&self.secret);
        #[cfg(not(feature = "remote"))]
        let fp = "-";
        write!(f, "Key({}, sha256:{fp})", self.name)
    }
}

impl Key {
    /// Parse `NAME SECRET` (or `NAME:SECRET`): the first line of a key file
    /// that is not empty or a `#` comment.
    pub fn parse(text: &str) -> Result<Key, String> {
        let line = text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).find(|l| !l.is_empty()).ok_or("empty")?;
        let (name, sec) = line.split_once(|c: char| c == ':' || c.is_whitespace()).ok_or("expected NAME SECRET")?;
        let sec = sec.split_whitespace().next().unwrap_or("");
        if !valid_name(name) {
            return Err("bad name".into());
        }
        let secret = unhex(sec).ok_or_else(|| format!("the secret must be {} hex digits", 2 * SECRET_LEN))?;
        Ok(Key { name: name.to_string(), secret })
    }
}

/// Resolve a token spec, as `[hosts]` `token` and `--token` take it:
/// `file:PATH` (a private file holding `NAME SECRET`, as `bedside token add`
/// prints; `~/` is the home directory) or `env:VAR`.
pub fn load_key(spec: &str) -> Result<Key, String> {
    if let Some(p) = spec.strip_prefix("file:") {
        let path = PathBuf::from(expand(p));
        let text = read_private(&path)?.ok_or_else(|| format!("{}: no such file", path.display()))?;
        return Key::parse(&text).map_err(|e| format!("{}: {e}", path.display()));
    }
    if let Some(v) = spec.strip_prefix("env:") {
        let text = getenv(v).ok_or_else(|| format!("${v} is not set"))?;
        return Key::parse(&text).map_err(|e| format!("${v}: {e}"));
    }
    Err(format!("token = \"{}\": use \"file:PATH\" or \"env:VAR\"", spec.chars().take(40).collect::<String>()))
}

// -------------------------------------------------------------- handshake

/// The client half of the handshake, fed frame by frame (an event loop
/// drives it without blocking; [`open`] drives it on a blocking connection).
pub struct Handshake {
    key: Option<Key>,
    sent: bool,
}

/// How the handshake ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    /// authenticated as this token name
    Authenticated,
    /// the daemon does not need a token here (the local socket, or auth off)
    Open,
}

impl Handshake {
    /// `spec`: the host's token ([`load_key`]; empty: none). A token that
    /// cannot be read is an error at once: the client never silently goes
    /// without it.
    pub fn new(spec: &str) -> Result<Handshake, String> {
        let key = if spec.is_empty() { None } else { Some(load_key(spec)?) };
        Ok(Handshake { key, sent: false })
    }

    /// With a key already loaded (None: none).
    pub fn with_key(key: Option<Key>) -> Handshake {
        Handshake { key, sent: false }
    }

    /// The first frame to send (`a`).
    pub fn hello(b: &mut Vec<u8>) {
        bedside_proto::simple(b, req::HELLO);
    }

    /// Feed one received frame. Ok(None): keep going (an `h` may have been
    /// written to `out`); Ok(Some(_)): done; Err: authentication failed,
    /// with a message for the user.
    pub fn on_frame(&mut self, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<Option<Done>, String> {
        match ty {
            bedside_proto::resp::ERR => Err(describe(&String::from_utf8_lossy(payload))),
            resp::CHALLENGE if !self.sent => {
                // a nonce comes with auth = required, none with auth = off
                let (_, nonce) = parse_challenge(payload).map_err(|_| "malformed challenge from the daemon".to_string())?;
                match (nonce, &self.key) {
                    #[cfg(feature = "remote")]
                    (Some(n), Some(k)) => {
                        bedside_proto::auth::encode_response(out, &k.name, &mac(&k.secret, &n));
                        self.sent = true;
                        Ok(None)
                    }
                    #[cfg(not(feature = "remote"))]
                    (Some(_), Some(_)) => {
                        let _ = out;
                        Err(crate::NO_NET.to_string())
                    }
                    (Some(_), None) => Err(describe("NoToken")),
                    (None, _) => Ok(Some(Done::Open)),
                }
            }
            resp::OK if self.sent => Ok(Some(Done::Authenticated)),
            _ => Ok(None),
        }
    }
}

/// A user-facing explanation of an auth error name.
pub fn describe(e: &str) -> String {
    match e {
        err::FAILED => "token rejected (unknown name, wrong or revoked secret)".into(),
        err::RATE => "too many failed attempts from this address; retry in a few minutes".into(),
        err::REQUIRED => "the daemon requires a token".into(),
        "NoToken" => "the daemon requires a token: set token = \"file:…\" for this host".into(),
        other => other.to_string(),
    }
}

/// Connect to `addr` and, over TCP, run the handshake with the token
/// `spec` ([`load_key`]; empty: none). The local socket needs no token.
pub fn open(addr: &str, spec: &str, timeout_ms: i32) -> Result<Conn, ConnError> {
    let cn = Conn::open(addr)?;
    handshake(cn, spec, timeout_ms)
}

/// Run the client handshake on a fresh connection (a no-op on the local
/// socket).
pub fn handshake(cn: Conn, spec: &str, timeout_ms: i32) -> Result<Conn, ConnError> {
    if matches!(cn.stream, Stream::Local(_)) {
        return Ok(cn);
    }
    let hs = Handshake::new(spec).map_err(ConnError::Auth)?;
    run(cn, hs, timeout_ms)
}

/// [`handshake`] with a key already loaded (None: none).
pub fn handshake_with_key(cn: Conn, key: Option<Key>, timeout_ms: i32) -> Result<Conn, ConnError> {
    if matches!(cn.stream, Stream::Local(_)) {
        return Ok(cn);
    }
    run(cn, Handshake::with_key(key), timeout_ms)
}

fn run(mut cn: Conn, mut hs: Handshake, timeout_ms: i32) -> Result<Conn, ConnError> {
    let mut b = Vec::new();
    Handshake::hello(&mut b);
    cn.send(&b)?;
    let until = Instant::now() + Duration::from_millis(timeout_ms.max(0) as u64);
    loop {
        while let Some((ty, p)) = cn.poll_frame()? {
            let mut out = Vec::new();
            match hs.on_frame(ty, &p, &mut out).map_err(ConnError::Auth)? {
                Some(_) => return Ok(cn),
                None if !out.is_empty() => cn.send(&out)?,
                None => {}
            }
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ConnError::Timeout);
        }
        if !cn.fill((left.as_millis() as u64).clamp(1, i32::MAX as u64) as i32)? {
            return Err(ConnError::Closed);
        }
    }
}

#[cfg(all(test, feature = "remote"))]
mod tests {
    use super::*;
    use bedside_proto::auth::hex;

    const S1: Secret = [7u8; 32];
    const N1: Nonce = [1u8; 32];

    /// RFC 4231 test case 2 (HMAC-SHA256 with key "Jefe"), to pin the crate.
    #[test]
    fn hmac_sha256_matches_rfc4231() {
        let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(b"Jefe").unwrap();
        m.update(b"what do ya want for nothing?");
        assert_eq!(hex(&m.finalize().into_bytes()), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn mac_binds_secret_nonce_and_context() {
        let t = mac(&S1, &N1);
        assert!(verify(&S1, &N1, &t));
        let mut s2 = S1;
        s2[31] ^= 1;
        assert!(!verify(&s2, &N1, &t), "wrong secret");
        let mut n2 = N1;
        n2[0] ^= 0x80;
        assert!(!verify(&S1, &n2, &t), "replayed on another nonce");
        assert!(!verify(&S1, &N1, &t[..31]), "short tag");
        assert!(!verify(&S1, &N1, &[]), "empty tag");
        // the context string is part of it
        let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&S1).unwrap();
        m.update(&N1);
        assert_ne!(&m.finalize().into_bytes()[..], &t[..]);
    }

    #[test]
    fn key_lines() {
        let s = hex(&S1);
        let k = Key::parse(&format!("# made by bedside token add\nlaptop {s} added=2026-12-08\n")).unwrap();
        assert_eq!((k.name.as_str(), k.secret), ("laptop", S1));
        assert_eq!(Key::parse(&format!("laptop:{s}")).unwrap().name, "laptop");
        assert!(Key::parse("").is_err() && Key::parse("laptop").is_err() && Key::parse("laptop 00ff").is_err());
        assert!(format!("{k:?}").starts_with("Key(laptop, sha256:"));
        assert!(!format!("{k:?}").contains(&s));
    }
}

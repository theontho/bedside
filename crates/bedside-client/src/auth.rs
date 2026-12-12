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
//! `bedside token add NAME` prints it on the daemon's host; a
//! [`TokenSpec`] says where to read it: a private file (`file:PATH`) or a
//! variable (`env:VAR`).
//!
//! [`open`] and [`handshake`] run the handshake on a blocking connection;
//! [`Handshake`] is the same, fed frame by frame, for an event loop.
//!
//! With the `encrypt` feature a client can ask for an encrypted session
//! ([`Encrypt`], [`open_with`], [`Handshake::with_encrypt`]): where the
//! daemon offers one, the token's secret keys a Noise handshake in place of
//! the HMAC, and everything after it is encrypted (the `secure` module).
//! Without it, or with [`Encrypt::Off`] (the default), the bytes on the
//! wire are those of every earlier version.
use crate::addr::Addr;
use crate::conn::Conn;
use crate::error::{AuthError, ConnError};
pub use bedside_proto::auth::Encrypt;
#[cfg(feature = "remote")]
use bedside_proto::auth::{MAC_LEN, Nonce};
use bedside_proto::auth::{SECRET_LEN, Secret, parse_challenge_full, req, resp, unhex, valid_name};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

#[cfg(feature = "remote")]
use hmac::{Hmac, KeyInit, Mac};
#[cfg(feature = "remote")]
use sha2::Sha256;

// ----------------------------------------------------------------- crypto

/// The HMAC-SHA256 state after (nonce || CONTEXT) under `secret`.
#[cfg(feature = "remote")]
fn hmac_of(secret: &Secret, nonce: &Nonce) -> Hmac<Sha256> {
    // HMAC pads a key shorter than the hash's 64-byte block with zeros: a
    // 32-byte secret padded here is the same key, and needs no fallible
    // variable-length constructor
    let mut key = [0u8; 64];
    key[..SECRET_LEN].copy_from_slice(secret);
    let mut m = <Hmac<Sha256> as KeyInit>::new(&key.into());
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

/// Why a token could not be read. It displays as a message for the user.
#[derive(Debug)]
#[non_exhaustive]
pub enum KeyError {
    /// a token spec that is neither `file:PATH` nor `env:VAR` (its first
    /// 40 characters)
    BadSpec(String),
    /// the key file does not exist
    NotFound(PathBuf),
    /// the variable is not set, or empty
    EnvNotSet(String),
    /// the file belongs to another user
    NotOwned {
        /// the file
        path: PathBuf,
        /// its owner's uid
        owner: u32,
        /// our effective uid
        me: u32,
    },
    /// others may read the file
    NotPrivate {
        /// the file
        path: PathBuf,
        /// its permission bits
        mode: u32,
    },
    /// the file could not be read, or is over 64 KiB; displays as
    /// "cannot read PATH", the error is its source
    Io {
        /// the file
        path: PathBuf,
        /// what failed
        source: io::Error,
    },
    /// the file is not UTF-8
    NotUtf8(PathBuf),
    /// the text is not a `NAME SECRET` line
    Invalid {
        /// where it came from (None: [`Key::parse`] on a string)
        origin: Option<KeyOrigin>,
        /// what is wrong with it
        reason: InvalidKey,
    },
}

/// Where a key's text came from, for messages.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyOrigin {
    /// a key file
    File(PathBuf),
    /// an environment variable
    Env(String),
}

/// What is wrong with a key's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InvalidKey {
    /// no line that is not empty or a comment
    Empty,
    /// a name without a secret
    NoSecret,
    /// a name with characters other than letters, digits, `.`, `_`, `-`,
    /// or over 64 bytes
    BadName,
    /// a secret that is not [`SECRET_LEN`] bytes of hex
    BadSecret,
}

impl fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvalidKey::Empty => f.write_str("empty"),
            InvalidKey::NoSecret => f.write_str("expected NAME SECRET"),
            InvalidKey::BadName => f.write_str("bad name"),
            InvalidKey::BadSecret => write!(f, "the secret must be {} hex digits", 2 * SECRET_LEN),
        }
    }
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::BadSpec(s) => write!(f, "token = \"{s}\": use \"file:PATH\" or \"env:VAR\""),
            KeyError::NotFound(p) => write!(f, "{}: no such file", p.display()),
            KeyError::EnvNotSet(v) => write!(f, "${v} is not set"),
            KeyError::NotOwned { path, owner, me } => write!(f, "{} belongs to uid {owner}, not to this user (uid {me})", path.display()),
            KeyError::NotPrivate { path, mode } => {
                write!(f, "{} is readable by others (mode {mode:03o}); run: chmod 600 {}", path.display(), path.display())
            }
            KeyError::Io { path, .. } => write!(f, "cannot read {}", path.display()),
            KeyError::NotUtf8(p) => write!(f, "{}: not UTF-8", p.display()),
            KeyError::Invalid { origin: None, reason } => write!(f, "{reason}"),
            KeyError::Invalid { origin: Some(KeyOrigin::File(p)), reason } => write!(f, "{}: {reason}", p.display()),
            KeyError::Invalid { origin: Some(KeyOrigin::Env(v)), reason } => write!(f, "${v}: {reason}"),
        }
    }
}

impl std::error::Error for KeyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            KeyError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// A secret file must belong to us and be unreadable by anyone else.
/// (Windows: not checked; files under the user's profile get an ACL that
/// admits only the user, SYSTEM and administrators.)
#[cfg(windows)]
pub fn check_private(_path: &Path, _md: &std::fs::Metadata) -> Result<(), KeyError> {
    Ok(())
}

/// A secret file must belong to us and be unreadable by anyone else.
#[cfg(unix)]
pub fn check_private(path: &Path, md: &std::fs::Metadata) -> Result<(), KeyError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    // SAFETY: geteuid cannot fail.
    let me = unsafe { libc::geteuid() };
    if md.uid() != me {
        return Err(KeyError::NotOwned { path: path.to_path_buf(), owner: md.uid(), me });
    }
    let mode = md.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(KeyError::NotPrivate { path: path.to_path_buf(), mode });
    }
    Ok(())
}

/// Read a secret file: at most 64 KiB, ours and private ([`check_private`]).
/// Ok(None) when it does not exist.
pub fn read_private(path: &Path) -> Result<Option<String>, KeyError> {
    let io_err = |source| KeyError::Io { path: path.to_path_buf(), source };
    let md = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(e)),
    };
    check_private(path, &md)?;
    let b = read_file(path, 64 << 10).map_err(io_err)?;
    String::from_utf8(b).map(Some).map_err(|_| KeyError::NotUtf8(path.to_path_buf()))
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

pub(crate) fn getenv(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

/// The home directory as bedside's daemon takes it: `HOME` (on Windows
/// `USERPROFILE` first), else `/tmp` (Windows: the temporary directory).
pub(crate) fn home() -> String {
    #[cfg(windows)]
    let h = getenv("USERPROFILE").or_else(|| getenv("HOME"));
    #[cfg(unix)]
    let h = getenv("HOME");
    h.unwrap_or_else(|| if cfg!(windows) { std::env::temp_dir().to_string_lossy().into_owned() } else { "/tmp".into() })
}

/// `~/x` under the home directory (bedside's config paths).
fn expand(p: &Path) -> PathBuf {
    let Some(rest) = p.to_str().and_then(|s| s.strip_prefix("~/")) else { return p.to_path_buf() };
    PathBuf::from(format!("{}/{rest}", home()))
}

/// A client's credentials: its name in the daemon's tokens file and the secret.
#[derive(Clone)]
pub struct Key {
    /// the token's name
    pub name: String,
    /// the token's secret
    pub secret: Secret,
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
    pub fn parse(text: &str) -> Result<Key, KeyError> {
        let invalid = |reason| KeyError::Invalid { origin: None, reason };
        let line = text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).find(|l| !l.is_empty()).ok_or(invalid(InvalidKey::Empty))?;
        let (name, sec) = line.split_once(|c: char| c == ':' || c.is_whitespace()).ok_or(invalid(InvalidKey::NoSecret))?;
        let sec = sec.split_whitespace().next().unwrap_or("");
        if !valid_name(name) {
            return Err(invalid(InvalidKey::BadName));
        }
        let secret = unhex(sec).ok_or(invalid(InvalidKey::BadSecret))?;
        Ok(Key { name: name.to_string(), secret })
    }
}

/// Where a client's token is: as `[hosts]` `token` and `--token` take it,
/// `file:PATH` (a private file holding `NAME SECRET`, as `bedside token
/// add` prints; a leading `~/` is the home directory, expanded when it is
/// loaded) or `env:VAR` (a variable holding that line).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TokenSpec {
    /// `file:PATH`
    File(PathBuf),
    /// `env:VAR`
    Env(String),
}

impl TokenSpec {
    /// Read the key it names.
    pub fn load(&self) -> Result<Key, KeyError> {
        match self {
            TokenSpec::File(p) => {
                let path = expand(p);
                let text = read_private(&path)?.ok_or_else(|| KeyError::NotFound(path.clone()))?;
                Key::parse(&text).map_err(|e| e.with_origin(KeyOrigin::File(path)))
            }
            TokenSpec::Env(v) => {
                let text = getenv(v).ok_or_else(|| KeyError::EnvNotSet(v.clone()))?;
                Key::parse(&text).map_err(|e| e.with_origin(KeyOrigin::Env(v.clone())))
            }
        }
    }
}

impl KeyError {
    fn with_origin(self, o: KeyOrigin) -> KeyError {
        match self {
            KeyError::Invalid { reason, .. } => KeyError::Invalid { origin: Some(o), reason },
            other => other,
        }
    }
}

impl FromStr for TokenSpec {
    type Err = KeyError;
    fn from_str(spec: &str) -> Result<TokenSpec, KeyError> {
        if let Some(p) = spec.strip_prefix("file:") {
            return Ok(TokenSpec::File(PathBuf::from(p)));
        }
        if let Some(v) = spec.strip_prefix("env:") {
            return Ok(TokenSpec::Env(v.to_string()));
        }
        Err(KeyError::BadSpec(spec.chars().take(40).collect()))
    }
}

impl fmt::Display for TokenSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TokenSpec::File(p) => write!(f, "file:{}", p.display()),
            TokenSpec::Env(v) => write!(f, "env:{v}"),
        }
    }
}

/// Parse a token spec and read the key it names ([`TokenSpec`]).
pub fn load_key(spec: &str) -> Result<Key, KeyError> {
    spec.parse::<TokenSpec>()?.load()
}

// -------------------------------------------------------------- handshake

/// The client half of the handshake, fed frame by frame (an event loop
/// drives it without blocking; [`open`] drives it on a blocking connection).
///
/// Send [`Handshake::first_frame`], feed each frame received to
/// [`Handshake::on_frame`] (sending what it writes) until it is done, then
/// call [`Handshake::finish`] before reading or sending anything else: on
/// an encrypted session that switches the connection to records.
pub struct Handshake {
    key: Option<Key>,
    sent: bool,
    encrypt: Encrypt,
    /// the caps byte our `a` carried
    asked: Option<u8>,
    #[cfg(feature = "encrypt")]
    init: Option<crate::secure::Initiator>,
    #[cfg(feature = "encrypt")]
    session: Option<crate::secure::Channel>,
}

/// How the handshake ended.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Done {
    /// authenticated as this token name
    Authenticated,
    /// the daemon does not need a token here (the local socket, or auth off)
    Open,
}

impl Handshake {
    /// With the key `token` names (None: none). A token that cannot be read
    /// is an error at once: the client never silently goes without it.
    pub fn new(token: Option<&TokenSpec>) -> Result<Handshake, KeyError> {
        let key = token.map(TokenSpec::load).transpose()?;
        Ok(Handshake::with_key(key))
    }

    /// With a key already loaded (None: none).
    pub fn with_key(key: Option<Key>) -> Handshake {
        Handshake {
            key,
            sent: false,
            encrypt: Encrypt::Off,
            asked: None,
            #[cfg(feature = "encrypt")]
            init: None,
            #[cfg(feature = "encrypt")]
            session: None,
        }
    }

    /// Ask for an encrypted session ([`Encrypt::On`]: when the daemon
    /// offers one; [`Encrypt::Required`]: fail with
    /// [`AuthError::NotEncrypted`] when it does not). Encryption needs a
    /// token and a build with the `encrypt` feature; without the feature
    /// `On` is plain and `Required` fails with [`AuthError::NoEncrypt`].
    pub fn with_encrypt(mut self, encrypt: Encrypt) -> Handshake {
        self.encrypt = encrypt;
        self
    }

    /// The first frame to send (`a`), as every client before encryption
    /// sends it; [`Handshake::first_frame`] asks for encryption when it is on.
    pub fn hello(b: &mut Vec<u8>) {
        bedside_proto::simple(b, req::HELLO);
    }

    /// The first frame to send: `a`, with the encryption capability when
    /// this handshake asks for encryption (and the build can encrypt).
    pub fn first_frame(&mut self, b: &mut Vec<u8>) {
        self.asked = (cfg!(feature = "encrypt") && self.encrypt != Encrypt::Off).then_some(bedside_proto::auth::caps::ENCRYPT);
        bedside_proto::auth::encode_hello(b, self.asked);
    }

    /// Feed one received frame. Ok(None): keep going (an `h` or `x` may
    /// have been written to `out`); Ok(Some(_)): done (call
    /// [`Handshake::finish`]); Err: authentication failed.
    pub fn on_frame(&mut self, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<Option<Done>, AuthError> {
        match ty {
            bedside_proto::resp::ERR => match AuthError::from_handshake(&String::from_utf8_lossy(payload)) {
                // asked for by this host's setting, but not in this build
                AuthError::EncryptRequired if self.encrypt != Encrypt::Off && !cfg!(feature = "encrypt") => Err(AuthError::NoEncrypt),
                e => Err(e),
            },
            resp::CHALLENGE if !self.sent => {
                // a nonce comes with auth = required, none with auth = off;
                // caps only if we asked for them
                let ch = parse_challenge_full(payload).map_err(|_| AuthError::BadChallenge)?;
                #[cfg(feature = "encrypt")]
                let offered = self.asked.is_some() && ch.offers_encryption();
                match (ch.nonce, &self.key) {
                    #[cfg(feature = "encrypt")]
                    (Some(_), Some(k)) if offered => {
                        let caps = self.asked.unwrap_or(0);
                        let prologue = bedside_proto::auth::noise_prologue(caps, payload, &k.name);
                        let (init, msg) = crate::secure::Initiator::start(&k.secret, &prologue).map_err(|e| AuthError::Other(e.to_string()))?;
                        bedside_proto::auth::encode_key_exchange(out, &k.name, &msg);
                        self.init = Some(init);
                        self.sent = true;
                        Ok(None)
                    }
                    (Some(_), None) => Err(AuthError::NoToken),
                    _ if self.encrypt == Encrypt::Required && !cfg!(feature = "encrypt") => Err(AuthError::NoEncrypt),
                    // not offered, or offered without auth (nothing to key it)
                    _ if self.encrypt == Encrypt::Required => Err(AuthError::NotEncrypted),
                    #[cfg(feature = "remote")]
                    (Some(n), Some(k)) => {
                        bedside_proto::auth::encode_response(out, &k.name, &mac(&k.secret, &n));
                        self.sent = true;
                        Ok(None)
                    }
                    #[cfg(not(feature = "remote"))]
                    (Some(_), Some(_)) => {
                        let _ = out;
                        Err(AuthError::NoRemote)
                    }
                    (None, _) => Ok(Some(Done::Open)),
                }
            }
            #[cfg(feature = "encrypt")]
            resp::KEY_EXCHANGE if self.init.is_some() => {
                let Some(init) = self.init.take() else { return Ok(None) };
                self.session = Some(init.finish(payload).map_err(|_| AuthError::ServerProof)?);
                Ok(Some(Done::Authenticated))
            }
            #[cfg(feature = "encrypt")]
            _ if self.init.is_some() => Ok(None),
            resp::OK if self.sent => Ok(Some(Done::Authenticated)),
            _ => Ok(None),
        }
    }

    /// After [`Handshake::on_frame`] returned done: switch `cn` to the
    /// encrypted session if the handshake set one up (a no-op otherwise).
    /// Call it before reading or sending anything else on `cn`.
    pub fn finish(&mut self, cn: &mut Conn) -> Result<(), ConnError> {
        #[cfg(feature = "encrypt")]
        if let Some(ch) = self.session.take() {
            return cn.start_encryption(ch);
        }
        let _ = cn;
        Ok(())
    }

    /// Whether the handshake set up an encrypted session (until
    /// [`Handshake::finish`] hands it to the connection).
    pub fn is_encrypted(&self) -> bool {
        #[cfg(feature = "encrypt")]
        return self.session.is_some();
        #[cfg(not(feature = "encrypt"))]
        false
    }
}

/// Connect to `addr` and, over TCP, run the handshake with `token`
/// (None: none). The local socket needs no token. `timeout` bounds the
/// lookup of a TCP host's name, and the handshake (None: no limit).
pub fn open(addr: &Addr, token: Option<&TokenSpec>, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    let cn = Conn::open_timeout(addr, timeout)?;
    handshake(cn, token, timeout)
}

/// Run the client handshake on a fresh connection (a no-op on the local
/// socket or pipe and over a child process, which need no token).
pub fn handshake(cn: Conn, token: Option<&TokenSpec>, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    if !cn.stream().is_tcp() {
        return Ok(cn);
    }
    let hs = Handshake::new(token).map_err(|e| ConnError::Auth(e.into()))?;
    run(cn, hs, timeout)
}

/// [`open`] with an encryption setting ([`Handshake::with_encrypt`]).
pub fn open_with(addr: &Addr, token: Option<&TokenSpec>, encrypt: Encrypt, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    let cn = Conn::open_timeout(addr, timeout)?;
    if !cn.stream().is_tcp() {
        return Ok(cn);
    }
    let hs = Handshake::new(token).map_err(|e| ConnError::Auth(e.into()))?.with_encrypt(encrypt);
    run(cn, hs, timeout)
}

/// [`handshake`] with a key already loaded (None: none).
pub fn handshake_with_key(cn: Conn, key: Option<Key>, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    if !cn.stream().is_tcp() {
        return Ok(cn);
    }
    run(cn, Handshake::with_key(key), timeout)
}

/// Run `hs` to the end on `cn` (any stream: also a child process that
/// reaches a TCP listener), within `timeout` (None: no limit); the
/// connection, ready for requests.
pub fn run(mut cn: Conn, mut hs: Handshake, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    use crate::conn::Fill;
    let mut b = Vec::new();
    hs.first_frame(&mut b);
    cn.send_req(&b)?;
    // a deadline past what Instant holds is no deadline
    let until = timeout.and_then(|t| Instant::now().checked_add(t));
    loop {
        while let Some((ty, p)) = cn.poll_frame()? {
            let mut out = Vec::new();
            match hs.on_frame(ty, &p, &mut out)? {
                Some(_) => {
                    hs.finish(&mut cn)?;
                    return Ok(cn);
                }
                None if !out.is_empty() => cn.send_req(&out)?,
                None => {}
            }
        }
        let left = match until {
            Some(u) => {
                let left = u.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(ConnError::Timeout);
                }
                Some(left)
            }
            None => None,
        };
        if cn.fill(left)? == Fill::Eof {
            return Err(cn.eof_error());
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

    /// The padded key of `hmac_of` is the key `new_from_slice` takes.
    #[test]
    fn padded_key_is_the_same_hmac() {
        let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(&S1).unwrap();
        m.update(&N1);
        m.update(bedside_proto::auth::CONTEXT);
        assert_eq!(&m.finalize().into_bytes()[..], &mac(&S1, &N1)[..]);
    }

    #[test]
    fn token_specs_and_key_errors() {
        assert_eq!("file:~/k".parse::<TokenSpec>().unwrap(), TokenSpec::File("~/k".into()));
        assert_eq!("env:BEDSIDE_KEY".parse::<TokenSpec>().unwrap(), TokenSpec::Env("BEDSIDE_KEY".into()));
        assert_eq!("file:/a/b".parse::<TokenSpec>().unwrap().to_string(), "file:/a/b");
        let e = "plain-secret".parse::<TokenSpec>().unwrap_err();
        assert!(matches!(e, KeyError::BadSpec(_)));
        assert_eq!(e.to_string(), "token = \"plain-secret\": use \"file:PATH\" or \"env:VAR\"");
        assert_eq!(load_key("env:BEDSIDE_TEST_SURELY_UNSET_VAR").unwrap_err().to_string(), "$BEDSIDE_TEST_SURELY_UNSET_VAR is not set");
        assert!(matches!(Key::parse("laptop 00ff"), Err(KeyError::Invalid { origin: None, reason: InvalidKey::BadSecret })));
        assert_eq!(Key::parse("").unwrap_err().to_string(), "empty");
        assert_eq!(Key::parse("a/b 00").unwrap_err().to_string(), "bad name");
        let e = KeyError::Invalid { origin: Some(KeyOrigin::File("/k".into())), reason: InvalidKey::NoSecret };
        assert_eq!(e.to_string(), "/k: expected NAME SECRET");
        assert!(matches!(load_key("file:/surely/not/here/bedside.key"), Err(KeyError::NotFound(_))));
    }

    #[test]
    fn handshake_errors_are_typed() {
        let mut hs = Handshake::with_key(None);
        let mut out = Vec::new();
        assert!(matches!(hs.on_frame(bedside_proto::resp::ERR, b"AuthFailed", &mut out), Err(AuthError::Rejected)));
        assert!(matches!(hs.on_frame(bedside_proto::resp::ERR, b"Sys", &mut out), Err(AuthError::Other(s)) if s == "Sys"));
        assert!(matches!(hs.on_frame(resp::CHALLENGE, b"", &mut out), Err(AuthError::BadChallenge)));
        let mut ch = Vec::new();
        bedside_proto::auth::encode_challenge(&mut ch, bedside_proto::auth::Mode::Required, Some(&N1));
        assert!(matches!(hs.on_frame(resp::CHALLENGE, &ch[5..], &mut out), Err(AuthError::NoToken)));
        ch.clear();
        bedside_proto::auth::encode_challenge(&mut ch, bedside_proto::auth::Mode::Off, None);
        assert!(matches!(hs.on_frame(resp::CHALLENGE, &ch[5..], &mut out), Ok(Some(Done::Open))));
    }

    /// The encryption setting decides at the challenge: `Off` sends what
    /// every client before it did; `On` falls back to the HMAC where the
    /// daemon offers nothing; `Required` never does.
    #[test]
    fn encryption_settings_decide_at_the_challenge() {
        use bedside_proto::auth::{Mode, encode_challenge, encode_challenge_caps};
        let key = Key { name: "laptop".into(), secret: S1 };
        let mut b = Vec::new();
        let mut hs = Handshake::with_key(Some(key.clone()));
        hs.first_frame(&mut b);
        assert_eq!(b, [1, 0, 0, 0, b'a'], "off: the old hello");
        let mut old = Vec::new();
        encode_challenge(&mut old, Mode::Required, Some(&N1));
        let mut no_auth = Vec::new();
        encode_challenge(&mut no_auth, Mode::Off, None);
        for enc in [Encrypt::On, Encrypt::Required] {
            b.clear();
            let mut hs = Handshake::with_key(Some(key.clone())).with_encrypt(enc);
            hs.first_frame(&mut b);
            if cfg!(feature = "encrypt") {
                assert_eq!(b, [2, 0, 0, 0, b'a', 1]);
            } else {
                assert_eq!(b, [1, 0, 0, 0, b'a'], "a build that cannot encrypt does not ask");
            }
            let mut out = Vec::new();
            let r = hs.on_frame(resp::CHALLENGE, &old[5..], &mut out);
            match enc {
                Encrypt::On => {
                    assert!(matches!(r, Ok(None)));
                    assert_eq!(out[4], req::RESPONSE, "the plain HMAC response");
                }
                _ if cfg!(feature = "encrypt") => assert!(matches!(r, Err(AuthError::NotEncrypted)), "{r:?}"),
                _ => assert!(matches!(r, Err(AuthError::NoEncrypt)), "{r:?}"),
            }
            // a daemon without auth has nothing to key a session with
            let mut hs = Handshake::with_key(Some(key.clone())).with_encrypt(enc);
            hs.first_frame(&mut Vec::new());
            let r = hs.on_frame(resp::CHALLENGE, &no_auth[5..], &mut out);
            assert_eq!(matches!(r, Ok(Some(Done::Open))), enc == Encrypt::On, "{r:?}");
            // no token: that is the error, whatever the setting
            let mut hs = Handshake::with_key(None).with_encrypt(enc);
            hs.first_frame(&mut Vec::new());
            assert!(matches!(hs.on_frame(resp::CHALLENGE, &old[5..], &mut out), Err(AuthError::NoToken)));
        }
        // a daemon that offers: the Noise message instead of the HMAC
        let mut offer = Vec::new();
        encode_challenge_caps(&mut offer, Mode::Required, Some(&N1), 1);
        let mut hs = Handshake::with_key(Some(key.clone())).with_encrypt(Encrypt::On);
        hs.first_frame(&mut Vec::new());
        let mut out = Vec::new();
        assert!(matches!(hs.on_frame(resp::CHALLENGE, &offer[5..], &mut out), Ok(None)));
        let want = if cfg!(feature = "encrypt") { b'x' } else { req::RESPONSE };
        assert_eq!(out[4], want);
        // a daemon that requires it: a build that cannot encrypt says so
        // where the host asked for encryption
        let r = hs.on_frame(bedside_proto::resp::ERR, b"EncryptRequired", &mut out);
        if cfg!(feature = "encrypt") {
            assert!(matches!(r, Err(AuthError::EncryptRequired)), "{r:?}");
        } else {
            assert!(matches!(r, Err(AuthError::NoEncrypt)), "{r:?}");
        }
        let mut hs = Handshake::with_key(Some(key));
        hs.first_frame(&mut Vec::new());
        assert!(matches!(hs.on_frame(bedside_proto::resp::ERR, b"EncryptRequired", &mut out), Err(AuthError::EncryptRequired)));
    }

    /// A timeout past what `Instant` can hold is no limit, not a panic.
    #[test]
    fn a_huge_timeout_does_not_panic() {
        use crate::transport::{LocalStream, Stream};
        use std::io::Write;
        let (a, b) = LocalStream::pair().unwrap();
        let mut peer = Stream::Local(a);
        let mut ch = Vec::new();
        bedside_proto::auth::encode_challenge(&mut ch, bedside_proto::auth::Mode::Off, None);
        peer.write_all(&ch).unwrap();
        assert!(run(Conn::new(Stream::Local(b)), Handshake::with_key(None), Some(Duration::MAX)).is_ok());
    }
}

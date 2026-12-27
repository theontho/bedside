//! The handshake every connection starts with (docs/PROTOCOL.md,
//! "Handshake"), and the tokens a TCP client authenticates with.
//!
//! The client sends a hello (`a`) with its protocol version; the daemon
//! answers its challenge (`A`) with its own version and whether it wants a
//! token. A daemon of another version answers with an error that says
//! which side to upgrade, and a challenge of another version stops the
//! client: either is [`ConnError::Version`]. The local socket or pipe, a
//! command such as `ssh HOST bedside connect --stdio`, and TCP to a daemon
//! with `[api] auth = "off"` need no token. A daemon that requires one is
//! answered with `x`, the first message of a Noise handshake keyed by the
//! token's secret; its `X` proves it holds the secret too, and every byte
//! after it, both ways, is encrypted (the `secure` module). No secret
//! crosses the wire.
//!
//! A client's credentials are one line, `NAME SECRET`, as
//! `bedside token add NAME` prints it on the daemon's host; a
//! [`TokenSpec`] says where to read it: a private file (`file:PATH`) or a
//! variable (`env:VAR`).
//!
//! [`open`] and [`handshake`] run the handshake on a blocking connection;
//! [`Handshake`] is the same, fed frame by frame, for an event loop.
use crate::addr::Addr;
use crate::conn::Conn;
use crate::error::{AuthError, ConnError};
use bedside_proto::auth::{SECRET_LEN, Secret, parse_challenge, resp, unhex, valid_name};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

// ----------------------------------------------------------------- crypto

/// Short public fingerprint of a secret (the first 4 bytes of its SHA-256,
/// in hex), to tell tokens apart without showing them.
#[cfg(feature = "remote")]
pub fn fingerprint(secret: &Secret) -> String {
    use sha2::Digest;
    let h = sha2::Sha256::digest(secret);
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
    /// a secret of zeros only: a placeholder, not one that
    /// `bedside token add` made
    ZeroSecret,
}

impl fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvalidKey::Empty => f.write_str("empty"),
            InvalidKey::NoSecret => f.write_str("expected NAME SECRET"),
            InvalidKey::BadName => f.write_str("bad name"),
            InvalidKey::BadSecret => write!(f, "the secret must be {} hex digits", 2 * SECRET_LEN),
            InvalidKey::ZeroSecret => f.write_str("the secret is all zeros; make one with: bedside token add NAME"),
        }
    }
}

impl std::error::Error for InvalidKey {}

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

/// Overwrite a secret that is no longer needed. Best effort: copies the
/// compiler or the cipher made are not reached. (For bedside itself, no
/// stable API.)
#[doc(hidden)]
pub fn wipe(secret: &mut [u8]) {
    for b in secret {
        // SAFETY: b is a valid, exclusive reference.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// [`wipe`] for a text that held one.
#[doc(hidden)]
pub fn wipe_text(text: String) {
    wipe(&mut text.into_bytes());
}

/// A secret file must belong to us and be unreadable by anyone else.
/// (Windows: not checked; files under the user's profile get an ACL that
/// admits only the user, SYSTEM and administrators.)
#[cfg(windows)]
#[doc(hidden)]
pub fn check_private(_path: &Path, _md: &std::fs::Metadata) -> Result<(), KeyError> {
    Ok(())
}

/// A secret file must belong to us and be unreadable by anyone else.
/// (For bedside itself, no stable API.)
#[cfg(unix)]
#[doc(hidden)]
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

/// Read a secret file: at most 64 KiB, ours and private ([`check_private`]:
/// of the file opened, not of what the path names a moment before or
/// after). Ok(None) when it does not exist. (For bedside itself, no stable
/// API.)
#[doc(hidden)]
pub fn read_private(path: &Path) -> Result<Option<String>, KeyError> {
    let io_err = |source| KeyError::Io { path: path.to_path_buf(), source };
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            // another user's private file: say whose it is
            if let Ok(md) = std::fs::metadata(path) {
                check_private(path, &md)?;
            }
            return Err(io_err(e));
        }
    };
    check_private(path, &f.metadata().map_err(io_err)?)?;
    let b = read_file(f, 64 << 10).map_err(io_err)?;
    String::from_utf8(b).map(Some).map_err(|_| KeyError::NotUtf8(path.to_path_buf()))
}

/// Read a whole file, failing if it exceeds `max` bytes.
fn read_file(f: std::fs::File, max: usize) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut v = Vec::new();
    let n = f.take(max as u64 + 1).read_to_end(&mut v)?;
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

/// A client's credentials: its name in the daemon's tokens file and the
/// secret, which is overwritten in memory when the key is dropped. Later
/// versions may add fields: build one with [`Key::new`] or [`Key::parse`].
#[derive(Clone)]
#[non_exhaustive]
pub struct Key {
    /// the token's name
    pub name: String,
    /// the token's secret
    pub secret: Secret,
}

impl Drop for Key {
    fn drop(&mut self) {
        wipe(&mut self.secret);
    }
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
    /// The credentials of token `name` with this secret (as
    /// `bedside token add NAME` printed them).
    pub fn new(name: impl Into<String>, secret: Secret) -> Key {
        Key { name: name.into(), secret }
    }

    /// Parse `NAME SECRET` (or `NAME:SECRET`): the first line of a key file
    /// that is not empty or a `#` comment.
    pub fn parse(text: &str) -> Result<Key, KeyError> {
        let invalid = |reason| KeyError::Invalid { origin: None, reason };
        let line = text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).find(|l| !l.is_empty()).ok_or_else(|| invalid(InvalidKey::Empty))?;
        let (name, sec) = line.split_once(|c: char| c == ':' || c.is_whitespace()).ok_or_else(|| invalid(InvalidKey::NoSecret))?;
        let sec = sec.split_whitespace().next().unwrap_or("");
        if !valid_name(name) {
            return Err(invalid(InvalidKey::BadName));
        }
        let secret = unhex(sec).ok_or_else(|| invalid(InvalidKey::BadSecret))?;
        if secret == [0; SECRET_LEN] {
            return Err(invalid(InvalidKey::ZeroSecret));
        }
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
                let key = Key::parse(&text).map_err(|e| e.with_origin(KeyOrigin::File(path)));
                wipe_text(text);
                key
            }
            TokenSpec::Env(v) => {
                let text = getenv(v).ok_or_else(|| KeyError::EnvNotSet(v.clone()))?;
                let key = Key::parse(&text).map_err(|e| e.with_origin(KeyOrigin::Env(v.clone())));
                wipe_text(text);
                key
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
    /// the hello's payload (the Noise prologue starts with it)
    hello: Vec<u8>,
    #[cfg(feature = "remote")]
    init: Option<crate::secure::Initiator>,
    #[cfg(feature = "remote")]
    session: Option<crate::secure::Channel>,
}

/// How the handshake ended.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Done {
    /// authenticated as the token's name, over an encrypted session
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

    /// With a key already loaded (None: none). Give a key only for a TCP
    /// connection: a daemon that does not ask for it (auth off, or the
    /// local socket) fails the handshake with [`AuthError::NotEncrypted`]
    /// rather than going on in the clear.
    pub fn with_key(key: Option<Key>) -> Handshake {
        Handshake {
            key,
            hello: Vec::new(),
            #[cfg(feature = "remote")]
            init: None,
            #[cfg(feature = "remote")]
            session: None,
        }
    }

    /// The first frame to send: the hello (`a`), with this protocol's
    /// version.
    pub fn first_frame(&mut self, b: &mut Vec<u8>) {
        let at = b.len();
        bedside_proto::auth::hello_frame(b);
        self.hello = b[at + 5..].to_vec();
    }

    /// Feed one received frame. Ok(None): keep going (an `x` may have been
    /// written to `out`); Ok(Some(_)): done (call [`Handshake::finish`]);
    /// Err: the daemon speaks another protocol version
    /// ([`ConnError::Version`]), is full ([`ConnError::Server`]) or authentication failed
    /// ([`ConnError::Auth`]).
    pub fn on_frame(&mut self, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<Option<Done>, ConnError> {
        match ty {
            bedside_proto::resp::ERR => {
                let text = crate::error::err_text(payload);
                if let Some(v) = bedside_proto::auth::parse_version_error(&text) {
                    return Err(ConnError::Version { daemon: v });
                }
                // a protocol 3 daemon with `encrypt = "required"` refuses
                // a hello whose first byte (its caps) does not ask for it
                if text == "EncryptRequired" {
                    return Err(ConnError::Version { daemon: 3 });
                }
                if text == bedside_proto::err::FULL {
                    return Err(ConnError::Server(crate::ServerError::Full));
                }
                Err(AuthError::from_handshake(&text).into())
            }
            #[cfg(feature = "remote")]
            resp::CHALLENGE if self.init.is_none() && self.session.is_none() => self.on_challenge(payload, out),
            #[cfg(not(feature = "remote"))]
            resp::CHALLENGE => self.on_challenge(payload, out),
            #[cfg(feature = "remote")]
            resp::KEY_EXCHANGE => {
                let Some(init) = self.init.take() else { return Err(ConnError::corrupt("handshake answer")) };
                self.session = Some(init.finish(payload).map_err(|_| AuthError::ServerProof)?);
                Ok(Some(Done::Authenticated))
            }
            _ => Err(ConnError::corrupt("handshake answer")),
        }
    }

    /// The daemon's challenge: go on in the clear, or answer with `x`.
    fn on_challenge(&mut self, payload: &[u8], out: &mut Vec<u8>) -> Result<Option<Done>, ConnError> {
        let ch = parse_challenge(payload).map_err(|_| AuthError::BadChallenge)?;
        if ch.version != bedside_proto::VERSION {
            return Err(ConnError::Version { daemon: ch.version });
        }
        match (ch.mode, &self.key) {
            (bedside_proto::auth::Mode::Off, None) => Ok(Some(Done::Open)),
            // a token, and a daemon that asks for none: an attacker who
            // answers in its place would get the session in the clear
            (bedside_proto::auth::Mode::Off, Some(_)) => Err(AuthError::NotEncrypted.into()),
            (bedside_proto::auth::Mode::Required, None) => Err(AuthError::NoToken.into()),
            #[cfg(feature = "remote")]
            (bedside_proto::auth::Mode::Required, Some(k)) => {
                let prologue = bedside_proto::auth::noise_prologue(&self.hello, payload, &k.name);
                let (init, msg) = crate::secure::Initiator::start(&k.secret, &prologue).map_err(|e| AuthError::Other(e.to_string()))?;
                bedside_proto::auth::key_exchange_frame(out, &k.name, &msg);
                self.init = Some(init);
                Ok(None)
            }
            #[cfg(not(feature = "remote"))]
            (bedside_proto::auth::Mode::Required, Some(_)) => {
                let _ = out;
                Err(AuthError::NoRemote.into())
            }
        }
    }

    /// After [`Handshake::on_frame`] returned done: switch `cn` to the
    /// encrypted session if the handshake set one up (a no-op otherwise).
    /// Call it before reading or sending anything else on `cn`.
    pub fn finish(&mut self, cn: &mut Conn) -> Result<(), ConnError> {
        #[cfg(feature = "remote")]
        if let Some(ch) = self.session.take() {
            return cn.start_encryption(ch);
        }
        let _ = cn;
        Ok(())
    }

    /// Whether the handshake set up an encrypted session (until
    /// [`Handshake::finish`] hands it to the connection).
    pub fn is_encrypted(&self) -> bool {
        #[cfg(feature = "remote")]
        return self.session.is_some();
        #[cfg(not(feature = "remote"))]
        false
    }
}

/// The daemon's answer to a hello sent without a key ([`crate::Client::over_command`]
/// reads it before the first answer): Ok for a challenge that asks for no
/// token.
pub(crate) fn check_open(ty: u8, payload: &[u8]) -> Result<(), ConnError> {
    match Handshake::with_key(None).on_frame(ty, payload, &mut Vec::new())? {
        Some(_) => Ok(()),
        None => Err(ConnError::corrupt("handshake answer")),
    }
}

/// Connect to `addr` and run the handshake: over TCP with `token` (None:
/// none), which sets up an encrypted session; elsewhere with none. The
/// local socket needs no token. `timeout` bounds the lookup of a TCP
/// host's name, and the handshake (None: no limit).
pub fn open(addr: &Addr, token: Option<&TokenSpec>, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    let cn = Conn::open_timeout(addr, timeout)?;
    handshake(cn, token, timeout)
}

/// Run the client handshake on a fresh connection, with `token` over TCP
/// (the local socket or pipe and a child process need none: it is not
/// even read there).
pub fn handshake(cn: Conn, token: Option<&TokenSpec>, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    let token = if cn.stream().is_tcp() { token } else { None };
    let hs = Handshake::new(token).map_err(|e| ConnError::Auth(e.into()))?;
    run(cn, hs, timeout)
}

/// [`handshake`] with a key already loaded (None: none), used over TCP
/// only.
pub fn handshake_with_key(cn: Conn, key: Option<Key>, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    let key = if cn.stream().is_tcp() { key } else { None };
    run(cn, Handshake::with_key(key), timeout)
}

/// Run `hs` to the end on `cn` (any stream: also a child process that
/// reaches a TCP listener), within `timeout` (None: no limit); the
/// connection, ready for requests.
pub fn run(cn: Conn, hs: Handshake, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    #[cfg(windows)]
    if matches!(cn.stream(), crate::transport::Stream::Local(pipe) if pipe.is_user_pipe()) && hs.key.is_none() {
        // Only the default user endpoint, and only before any application
        // request. Never replay a request or retry authentication over TCP.
        let start = Instant::now();
        let first = run_once(cn, hs, timeout);
        if !matches!(first, Err(ConnError::Closed | ConnError::Io(_) | ConnError::Version { .. } | ConnError::Corrupt { .. })) {
            return first;
        }
        let pipe = match crate::transport::LocalStream::connect_system() {
            Ok(pipe) => pipe,
            Err(e) if crate::win::pipe::fallback_unavailable(&e) => return first,
            Err(e) => return Err(e.into()),
        };
        let cn = Conn::new(crate::transport::Stream::Local(pipe));
        return run_once(cn, Handshake::with_key(None), timeout.map(|t| t.saturating_sub(start.elapsed())));
    }
    run_once(cn, hs, timeout)
}

fn run_once(mut cn: Conn, mut hs: Handshake, timeout: Option<Duration>) -> Result<Conn, ConnError> {
    use crate::conn::Fill;
    // a deadline past what Instant holds is no deadline
    let until = timeout.and_then(|t| Instant::now().checked_add(t));
    let remaining = || -> Result<Option<Duration>, ConnError> {
        match until {
            Some(u) => {
                let left = u.saturating_duration_since(Instant::now());
                if left.is_zero() { Err(ConnError::Timeout) } else { Ok(Some(left)) }
            }
            None => Ok(None),
        }
    };
    let mut b = Vec::new();
    hs.first_frame(&mut b);
    cn.send_req(&b, timeout)?;
    loop {
        while let Some((ty, p)) = cn.poll_frame()? {
            let mut out = Vec::new();
            match hs.on_frame(ty, &p, &mut out)? {
                Some(_) => {
                    hs.finish(&mut cn)?;
                    return Ok(cn);
                }
                None if !out.is_empty() => cn.send_req(&out, remaining()?)?,
                None => {}
            }
        }
        let left = remaining()?;
        if cn.fill(left)? == Fill::Eof {
            return Err(cn.eof_error());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bedside_proto::auth::{Mode, Nonce, challenge_frame, hex};

    const S1: Secret = [7u8; 32];
    const N1: Nonce = [1u8; 32];

    #[test]
    fn key_lines() {
        let s = hex(&S1);
        let k = Key::parse(&format!("# made by bedside token add\nlaptop {s} added=2026-12-08\n")).unwrap();
        assert_eq!((k.name.as_str(), k.secret), ("laptop", S1));
        assert_eq!(Key::parse(&format!("laptop:{s}")).unwrap().name, "laptop");
        assert!(Key::parse("").is_err() && Key::parse("laptop").is_err() && Key::parse("laptop 00ff").is_err());
        // a placeholder is no secret
        let e = Key::parse(&format!("laptop {}", hex(&[0; SECRET_LEN]))).unwrap_err();
        assert!(matches!(e, KeyError::Invalid { origin: None, reason: InvalidKey::ZeroSecret }), "{e}");
        assert!(format!("{k:?}").starts_with("Key(laptop, sha256:"));
        assert!(!format!("{k:?}").contains(&s));
    }

    #[test]
    fn secrets_are_wiped() {
        let mut s = S1;
        wipe(&mut s);
        assert_eq!(s, [0; SECRET_LEN]);
        // a key's clone outlives it
        let k = Key::new("laptop", S1);
        let k2 = k.clone();
        drop(k);
        assert_eq!(k2.secret, S1);
    }

    /// The checks are of the file that is read: through a link, of what it
    /// leads to.
    #[cfg(unix)]
    #[test]
    fn private_files_are_checked_once_open() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("bedside-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (file, link) = (dir.join("key"), dir.join("link"));
        std::fs::write(&file, "text").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let mode = |m| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o644);
        assert!(matches!(read_private(&link), Err(KeyError::NotPrivate { mode: 0o644, .. })));
        mode(0o600);
        assert_eq!(read_private(&link).unwrap().as_deref(), Some("text"));
        // one that cannot be opened and is open to others: the mode is why
        mode(0o044);
        assert!(matches!(read_private(&file), Err(KeyError::NotPrivate { mode: 0o044, .. })));
        std::fs::remove_file(&file).unwrap();
        assert!(read_private(&link).unwrap().is_none(), "a link to nothing");
        std::fs::remove_dir_all(&dir).unwrap();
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

    fn challenge(mode: Mode, nonce: Option<&Nonce>) -> Vec<u8> {
        let mut ch = Vec::new();
        challenge_frame(&mut ch, mode, nonce);
        ch.split_off(5)
    }

    #[test]
    fn handshake_errors_are_typed() {
        let mut hs = Handshake::with_key(None);
        let mut b = Vec::new();
        hs.first_frame(&mut b);
        assert_eq!(b, [5, 0, 0, 0, b'a', 4, 0, 0, 0]);
        let mut out = Vec::new();
        assert!(matches!(hs.on_frame(bedside_proto::resp::ERR, b"AuthFailed", &mut out), Err(ConnError::Auth(AuthError::Rejected))));
        assert!(matches!(hs.on_frame(bedside_proto::resp::ERR, b"Full", &mut out), Err(ConnError::Server(crate::ServerError::Full))));
        assert!(matches!(hs.on_frame(bedside_proto::resp::ERR, b"Sys", &mut out), Err(ConnError::Auth(AuthError::Other(s))) if s == "Sys"));
        assert!(matches!(hs.on_frame(resp::CHALLENGE, b"", &mut out), Err(ConnError::Auth(AuthError::BadChallenge))));
        assert!(matches!(hs.on_frame(resp::CHALLENGE, &challenge(Mode::Required, Some(&N1)), &mut out), Err(ConnError::Auth(AuthError::NoToken))));
        assert!(matches!(hs.on_frame(resp::CHALLENGE, &challenge(Mode::Off, None), &mut out), Ok(Some(Done::Open))));
        assert!(matches!(hs.on_frame(b'K', b"laptop", &mut out), Err(ConnError::Corrupt { .. })));
        // a token, and a daemon that asks for none: not in the clear
        let key = Key { name: "laptop".into(), secret: S1 };
        let mut hs = Handshake::with_key(Some(key.clone()));
        hs.first_frame(&mut Vec::new());
        assert!(matches!(hs.on_frame(resp::CHALLENGE, &challenge(Mode::Off, None), &mut out), Err(ConnError::Auth(AuthError::NotEncrypted))));
        // a daemon that asks: the Noise message
        let mut hs = Handshake::with_key(Some(key));
        hs.first_frame(&mut Vec::new());
        let r = hs.on_frame(resp::CHALLENGE, &challenge(Mode::Required, Some(&N1)), &mut out);
        if cfg!(feature = "remote") {
            assert!(matches!(r, Ok(None)), "{r:?}");
            assert_eq!(out[4], bedside_proto::auth::req::KEY_EXCHANGE);
        } else {
            assert!(matches!(r, Err(ConnError::Auth(AuthError::NoRemote))), "{r:?}");
        }
    }

    /// A daemon of another protocol version: its challenge (a protocol 3
    /// one starts with its mode), its error texts, and a protocol 3
    /// daemon's refusal of a hello that did not ask to encrypt.
    #[test]
    fn other_versions_are_named() {
        let version = |ty: u8, p: &[u8]| {
            let mut hs = Handshake::with_key(None);
            hs.first_frame(&mut Vec::new());
            match hs.on_frame(ty, p, &mut Vec::new()) {
                Err(ConnError::Version { daemon }) => Some(daemon),
                _ => None,
            }
        };
        let mut old = vec![2];
        old.extend_from_slice(&N1);
        old.push(3);
        for p in [&[0][..], &[0, 0], &old[..old.len() - 1], &old] {
            assert_eq!(version(resp::CHALLENGE, p), Some(3), "{p:?}");
        }
        assert_eq!(version(resp::CHALLENGE, &[5, 0, 0, 0, 2]), Some(5));
        assert_eq!(version(bedside_proto::resp::ERR, bedside_proto::auth::err::CLIENT_TOO_NEW.as_bytes()), Some(4));
        assert_eq!(version(bedside_proto::resp::ERR, b"Version 5: upgrade bedside on the client"), Some(5));
        assert_eq!(version(bedside_proto::resp::ERR, b"EncryptRequired"), Some(3));
        assert_eq!(version(resp::CHALLENGE, &challenge(Mode::Off, None)), None);
    }

    /// A timeout past what `Instant` can hold is no limit, not a panic.
    #[test]
    fn a_huge_timeout_does_not_panic() {
        use crate::transport::{LocalStream, Stream};
        use std::io::Write;
        let (a, b) = LocalStream::pair().unwrap();
        let mut peer = Stream::Local(a);
        let mut ch = Vec::new();
        challenge_frame(&mut ch, Mode::Off, None);
        peer.write_all(&ch).unwrap();
        assert!(run(Conn::new(Stream::Local(b)), Handshake::with_key(None), Some(Duration::MAX)).is_ok());
    }

    /// Regression (CRT-007): the handshake timeout bounds the whole exchange,
    /// including sending the key-exchange response after a delayed challenge.
    #[cfg(feature = "remote")]
    #[test]
    fn handshake_timeout_bounds_exchange() {
        use crate::transport::{LocalStream, Stream};
        use std::io::{Read, Write};
        let (a, b) = LocalStream::pair().unwrap();
        let mut filler = Stream::Local(b.try_clone().unwrap());
        let mut peer = Stream::Local(a);
        let budget = Duration::from_millis(350);
        let delay = Duration::from_millis(200);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let t0 = Instant::now();
        let server = std::thread::spawn(move || {
            // Let the initial 9-byte hello succeed, then fill the client's send
            // buffer so the follow-up key-exchange write must wait on its timeout.
            let mut hello = [0u8; 9];
            peer.read_exact(&mut hello).unwrap();
            filler.set_nonblocking(true).unwrap();
            let chunk = vec![0u8; 65536];
            for size in [chunk.len(), 64, 1] {
                loop {
                    match filler.write(&chunk[..size]) {
                        Ok(0) => panic!("peer closed"),
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("unexpected error filling socket buffer: {e}"),
                    }
                }
            }
            filler.set_nonblocking(false).unwrap();
            drop(filler);
            if let Some(wait) = delay.checked_sub(t0.elapsed()) {
                std::thread::sleep(wait);
            }
            let mut ch = Vec::new();
            challenge_frame(&mut ch, Mode::Required, Some(&N1));
            let _ = peer.write_all(&ch);
            // Keep the peer open (unread) until the client returns.
            let _ = done_rx.recv();
            drop(peer);
        });
        let key = Key::new("laptop", S1);
        let r = run(Conn::new(Stream::Local(b)), Handshake::with_key(Some(key)), Some(budget));
        let took = t0.elapsed();
        let _ = done_tx.send(());
        server.join().unwrap();
        let err = r.err();
        assert!(matches!(err, Some(ConnError::Timeout)), "{err:?}");
        // Without CRT-007, send_req(&out, timeout) restarts a fresh `budget` after `delay`
        // (>= delay + budget = 550 ms). With CRT-007 it times out near `budget` (350 ms).
        assert!(took >= delay, "timed out before challenge arrived: {took:?}");
        assert!(took < delay + budget - Duration::from_millis(50), "took {took:?} (budget {budget:?}, delay {delay:?})");
    }
}

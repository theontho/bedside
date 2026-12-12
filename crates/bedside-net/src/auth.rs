//! Authentication for the TCP API (protocol version 2): per-client tokens
//! and an HMAC-SHA256 challenge-response. See docs/PROTOCOL.md
//! "Authentication".
//!
//! - The daemon keeps one line per client in its tokens file
//!   (`NAME SECRET`, the secret 64 hex digits = 256 bits), mode 0600.
//! - A client asks for a challenge (`a`); the daemon answers `A` with its
//!   mode and a fresh 32-byte nonce for this connection. The client answers
//!   `h` with its name and `HMAC-SHA256(secret, nonce || "bedside-auth-v1")`;
//!   the daemon checks it in constant time and answers `K`, or `E` and closes.
//! - No secret crosses the wire, and a response is good for one nonce, so
//!   one seen on the network cannot be replayed on another connection.
//! - The Unix socket never needs a token: its file mode limits it to the user.
use crate::codec::{Corrupt, Reader};
use crate::proto;
use crate::sys::MetadataExt;
use crate::{elog, sys};
#[cfg(feature = "net")]
use hmac::{Hmac, KeyInit, Mac};
#[cfg(feature = "net")]
use sha2::Sha256;
use std::io::{self, Write};
use std::net::IpAddr;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const SECRET_LEN: usize = 32;
pub const NONCE_LEN: usize = 32;
pub const MAC_LEN: usize = 32;
/// Appended to the nonce before the MAC, so a tag is bound to this use.
pub const CONTEXT: &[u8] = b"bedside-auth-v1";
/// Longest client name in a tokens file.
pub const MAX_NAME: usize = 64;

pub type Secret = [u8; SECRET_LEN];
pub type Nonce = [u8; NONCE_LEN];

pub mod req {
    /// no payload: ask for a challenge (answer `A`)
    pub const HELLO: u8 = b'a';
    /// str16 name, 32-byte MAC (answer `K`, or `E` and the connection closes)
    pub const RESPONSE: u8 = b'h';
}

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
    pub fn parse(s: &str) -> Option<Mode> {
        match s {
            "off" => Some(Mode::Off),
            "required" => Some(Mode::Required),
            _ => None,
        }
    }
    pub fn from_u8(b: u8) -> Option<Mode> {
        match b {
            0 => Some(Mode::Off),
            2 => Some(Mode::Required),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Required => "required",
        }
    }
}

// ----------------------------------------------------------------- crypto

// Without the `net` feature there is no TCP API and no remote host, so
// nothing is ever authenticated: no MAC is computed and none verifies.

/// The HMAC-SHA256 state after (nonce || CONTEXT) under `secret`.
#[cfg(feature = "net")]
fn hmac_of(secret: &Secret, nonce: &Nonce) -> Hmac<Sha256> {
    let mut m = <Hmac<Sha256> as KeyInit>::new_from_slice(secret).expect("HMAC takes any key length");
    m.update(nonce);
    m.update(CONTEXT);
    m
}

/// HMAC-SHA256(secret, nonce || CONTEXT).
#[cfg(feature = "net")]
pub fn mac(secret: &Secret, nonce: &Nonce) -> [u8; MAC_LEN] {
    hmac_of(secret, nonce).finalize().into_bytes().into()
}

#[cfg(not(feature = "net"))]
pub fn mac(_secret: &Secret, _nonce: &Nonce) -> [u8; MAC_LEN] {
    [0; MAC_LEN]
}

/// Whether `tag` is the MAC of `nonce` under `secret`; constant time in
/// the tag's contents (hmac's `verify_slice`).
#[cfg(feature = "net")]
pub fn verify(secret: &Secret, nonce: &Nonce, tag: &[u8]) -> bool {
    hmac_of(secret, nonce).verify_slice(tag).is_ok()
}

#[cfg(not(feature = "net"))]
pub fn verify(_secret: &Secret, _nonce: &Nonce, _tag: &[u8]) -> bool {
    false
}

/// Fill `buf` from the OS random source (getentropy: Linux 3.17+/glibc
/// 2.25+, macOS 10.12+; at most 256 bytes per call).
pub fn random(buf: &mut [u8]) -> io::Result<()> {
    #[cfg(windows)]
    return if crate::win::random(buf) { Ok(()) } else { Err(io::Error::other("BCryptGenRandom failed")) };
    #[cfg(unix)]
    for chunk in buf.chunks_mut(256) {
        // SAFETY: chunk is a valid writable buffer of chunk.len() <= 256 bytes.
        if unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(unix)]
    Ok(())
}

pub fn hex(b: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        let _ = write!(s, "{x:02x}");
    }
    s
}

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

/// Short public fingerprint of a secret (for `token list`; not the secret).
#[cfg(not(feature = "net"))]
pub fn fingerprint(_secret: &Secret) -> String {
    "-".into()
}

#[cfg(feature = "net")]
pub fn fingerprint(secret: &Secret) -> String {
    use sha2::Digest;
    let h = Sha256::digest(secret);
    hex(&h[..4])
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_NAME && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

// ------------------------------------------------------------ tokens file

#[derive(Clone, Debug)]
pub struct Token {
    pub name: String,
    pub secret: Secret,
    /// anything after the secret (e.g. `added=2026-12-08`), kept as is
    pub extra: String,
}

/// Parse a tokens file: `NAME SECRET [extra…]` per line, `#` comments.
pub fn parse_tokens(text: &str) -> Result<Vec<Token>, String> {
    let mut out: Vec<Token> = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let (Some(name), Some(sec)) = (it.next(), it.next()) else {
            return Err(format!("line {}: expected NAME SECRET", i + 1));
        };
        if !valid_name(name) {
            return Err(format!("line {}: bad name (letters, digits, . _ -; at most {MAX_NAME})", i + 1));
        }
        let Some(secret) = unhex(sec) else {
            return Err(format!("line {}: the secret must be {} hex digits", i + 1, 2 * SECRET_LEN));
        };
        if out.iter().any(|t| t.name == name) {
            return Err(format!("line {}: {name} is listed twice", i + 1));
        }
        out.push(Token { name: name.to_string(), secret, extra: it.collect::<Vec<_>>().join(" ") });
    }
    Ok(out)
}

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

/// Read a secret file: at most 64 KiB, ours and private.
pub fn read_private(path: &Path) -> Result<Option<String>, String> {
    let md = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    check_private(path, &md)?;
    let b = sys::read_file(path, 64 << 10).map_err(|e| format!("{}: {e}", path.display()))?;
    String::from_utf8(b).map(Some).map_err(|_| format!("{}: not UTF-8", path.display()))
}

/// What identifies a version of the tokens file (a revoke or a chmod changes it).
type Stamp = (i64, i64, i64, i64, u64, u64);

fn stamp(md: &std::fs::Metadata) -> Stamp {
    (md.mtime(), md.mtime_nsec(), md.ctime(), md.ctime_nsec(), md.ino(), md.size())
}

/// The daemon's view of its tokens file, re-read when it changes.
pub struct Tokens {
    pub path: PathBuf,
    list: Vec<Token>,
    stamp: Option<Stamp>,
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Tokens({}, {} names)", self.path.display(), self.list.len())
    }
}

impl Tokens {
    /// Load at start: a file that others can read, or that does not parse,
    /// is an error (the daemon refuses to start). A missing file is empty.
    pub fn load(path: &Path) -> Result<Tokens, String> {
        let mut t = Tokens { path: path.to_path_buf(), list: Vec::new(), stamp: None };
        t.read()?;
        Ok(t)
    }

    fn read(&mut self) -> Result<(), String> {
        self.stamp = std::fs::metadata(&self.path).ok().map(|m| stamp(&m));
        self.list = match read_private(&self.path)? {
            Some(text) => parse_tokens(&text).map_err(|e| format!("{}: {e}", self.path.display()))?,
            None => Vec::new(),
        };
        Ok(())
    }

    /// Re-read the file if it changed. Ok(true) when it did. A file that
    /// became unreadable, public or malformed accepts nobody until fixed.
    pub fn refresh(&mut self) -> Result<bool, String> {
        let now = std::fs::metadata(&self.path).ok().map(|m| stamp(&m));
        if now == self.stamp {
            return Ok(false);
        }
        match self.read() {
            Ok(()) => Ok(true),
            Err(e) => {
                self.list.clear();
                Err(e)
            }
        }
    }

    pub fn find(&self, name: &str) -> Option<&Secret> {
        self.list.iter().find(|t| t.name == name).map(|t| &t.secret)
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    /// Check a response to `nonce`. An unknown name costs the same HMAC as
    /// a known one, so timing does not reveal which names exist.
    pub fn check(&self, name: &str, nonce: &Nonce, tag: &[u8]) -> bool {
        match self.find(name) {
            Some(s) => verify(s, nonce, tag),
            None => {
                let _ = verify(&[0u8; SECRET_LEN], nonce, tag);
                false
            }
        }
    }
}

/// Parse an `h` payload: str16 name, 32-byte MAC, nothing after.
pub fn parse_response(payload: &[u8]) -> Result<(&str, &[u8]), Corrupt> {
    let mut r = Reader::new(payload);
    let name = proto::read_str16(&mut r)?;
    let tag = r.take(MAC_LEN)?;
    if r.rest() != 0 {
        return Err(Corrupt);
    }
    Ok((name, tag))
}

pub fn encode_response(b: &mut Vec<u8>, name: &str, tag: &[u8; MAC_LEN]) {
    let at = proto::begin(b, req::RESPONSE);
    proto::str16(b, name);
    b.extend_from_slice(tag);
    proto::end(b, at);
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

pub fn encode_challenge(b: &mut Vec<u8>, mode: Mode, nonce: Option<&Nonce>) {
    let at = proto::begin(b, resp::CHALLENGE);
    b.push(mode as u8);
    if let Some(n) = nonce {
        b.extend_from_slice(n);
    }
    proto::end(b, at);
}

// ----------------------------------------------------------- rate limiting

/// After a failed attempt an address may try again only after this.
pub const RETRY_NS: u64 = 1_000_000_000;
/// Failures within this window count toward a block.
pub const FAIL_WINDOW_NS: u64 = 600_000_000_000;
/// This many failures in the window block the address ...
pub const MAX_FAILS: u32 = 5;
/// ... for this long.
pub const BLOCK_NS: u64 = 300_000_000_000;
/// The same address is logged at most this often (blocks always are).
const LOG_EVERY_NS: u64 = 60_000_000_000;
/// Addresses tracked at once (the table never grows past this).
const MAX_ENTRIES: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Entry {
    key: IpAddr,
    fails: u32,
    last_fail_ns: u64,
    blocked_until_ns: u64,
    log_ns: u64,
}

/// Per-source-address limits on failed authentication. IPv6 addresses are
/// grouped by /64 (one host usually has a whole /64), IPv4-mapped ones
/// count as IPv4.
#[derive(Default)]
pub struct Limiter {
    list: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fail {
    /// counted; log it
    Log(u32),
    /// counted; logged recently
    Quiet,
    /// this failure started a block
    Blocked,
}

pub fn source_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

impl Limiter {
    fn find(&mut self, key: IpAddr) -> Option<&mut Entry> {
        self.list.iter_mut().find(|e| e.key == key)
    }

    fn entry(&mut self, key: IpAddr, now: u64) -> &mut Entry {
        if let Some(i) = self.list.iter().position(|e| e.key == key) {
            return &mut self.list[i];
        }
        if self.list.len() >= MAX_ENTRIES {
            self.list.retain(|e| e.blocked_until_ns > now || now.saturating_sub(e.last_fail_ns) < FAIL_WINDOW_NS);
        }
        if self.list.len() >= MAX_ENTRIES {
            // full of recent failures: forget the least recent that is not blocked
            let victim = (0..self.list.len()).filter(|&i| self.list[i].blocked_until_ns <= now).min_by_key(|&i| self.list[i].last_fail_ns);
            match victim {
                Some(v) => {
                    self.list.swap_remove(v);
                }
                None => {
                    let v = (0..self.list.len()).min_by_key(|&i| self.list[i].blocked_until_ns).unwrap_or(0);
                    self.list.swap_remove(v);
                }
            }
        }
        self.list.push(Entry { key, fails: 0, last_fail_ns: 0, blocked_until_ns: 0, log_ns: 0 });
        self.list.last_mut().expect("just pushed")
    }

    /// May `ip` try to authenticate now?
    pub fn allowed(&mut self, ip: IpAddr, now: u64) -> bool {
        let key = source_key(ip);
        match self.find(key) {
            None => true,
            Some(e) => {
                if e.blocked_until_ns > now {
                    return false;
                }
                e.fails == 0 || now.saturating_sub(e.last_fail_ns) >= RETRY_NS
            }
        }
    }

    /// Count a failed attempt.
    pub fn fail(&mut self, ip: IpAddr, now: u64) -> Fail {
        let e = self.entry(source_key(ip), now);
        if now.saturating_sub(e.last_fail_ns) >= FAIL_WINDOW_NS || e.blocked_until_ns != 0 && e.blocked_until_ns <= now {
            e.fails = 0;
            e.blocked_until_ns = 0;
        }
        e.fails += 1;
        e.last_fail_ns = now;
        if e.fails >= MAX_FAILS {
            e.blocked_until_ns = now + BLOCK_NS;
            e.log_ns = now;
            return Fail::Blocked;
        }
        if e.log_ns == 0 || now.saturating_sub(e.log_ns) >= LOG_EVERY_NS {
            e.log_ns = now;
            Fail::Log(e.fails)
        } else {
            Fail::Quiet
        }
    }

    /// A good response clears the address's record.
    pub fn success(&mut self, ip: IpAddr) {
        let key = source_key(ip);
        self.list.retain(|e| e.key != key);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.list.len()
    }
}

/// A client-supplied name, safe to log (printable ASCII, at most 64).
pub fn log_name(s: &str) -> String {
    s.chars().take(MAX_NAME).map(|c| if c.is_ascii_graphic() { c } else { '?' }).collect()
}

// --------------------------------------------------------------- the CLI

/// `bedside token add NAME | list | revoke NAME`, on the tokens file at `path`.
pub fn token_cmd(path: &Path, args: &[String]) -> io::Result<()> {
    let usage = || {
        elog!("usage: bedside token add NAME | list | revoke NAME");
        io::Error::new(io::ErrorKind::InvalidInput, "BadArgs")
    };
    let fail = |m: String| {
        elog!("{m}");
        io::Error::new(io::ErrorKind::InvalidInput, m)
    };
    let current = || -> io::Result<Vec<Token>> {
        match read_private(path) {
            Ok(Some(t)) => parse_tokens(&t).map_err(|e| fail(format!("{}: {e}", path.display()))),
            Ok(None) => Ok(Vec::new()),
            Err(e) => Err(fail(e)),
        }
    };
    match args.first().map(String::as_str) {
        Some("add") => {
            let name = args.get(1).ok_or_else(usage)?;
            if !valid_name(name) {
                return Err(fail(format!("bad name '{name}': letters, digits, '.', '_' and '-', at most {MAX_NAME}")));
            }
            let mut list = current()?;
            if list.iter().any(|t| &t.name == name) {
                return Err(fail(format!("{name} already has a token; revoke it first")));
            }
            let mut secret = [0u8; SECRET_LEN];
            random(&mut secret)?;
            list.push(Token {
                name: name.clone(),
                secret,
                extra: {
                    let tm = sys::local_tm(sys::now());
                    format!("added={:04}-{:02}-{:02}", tm.year, tm.mon, tm.mday)
                },
            });
            write_tokens(path, &list)?;
            elog!("added {name} to {}; its secret is shown only now.", path.display());
            elog!("put this line in the client's key file (mode 0600) and name it in [hosts]: token = \"file:PATH\"");
            println!("{name} {}", hex(&secret));
            Ok(())
        }
        Some("list") => {
            let list = current()?;
            if list.is_empty() {
                elog!("no tokens in {}", path.display());
            }
            let mut o = String::new();
            for t in &list {
                o += &format!("{:<20} sha256:{}  {}\n", t.name, fingerprint(&t.secret), t.extra);
            }
            print!("{o}");
            Ok(())
        }
        Some("revoke") => {
            let name = args.get(1).ok_or_else(usage)?;
            let mut list = current()?;
            let n = list.len();
            list.retain(|t| &t.name != name);
            if list.len() == n {
                return Err(fail(format!("no token named {name} in {}", path.display())));
            }
            write_tokens(path, &list)?;
            elog!("revoked {name}; a running daemon drops its connections within a minute");
            Ok(())
        }
        _ => Err(usage()),
    }
}

/// Replace the tokens file atomically (temporary file, fsync, rename), mode 0600.
pub fn write_tokens(path: &Path, list: &[Token]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() && !dir.exists() {
            sys::mkdirp(dir)?;
        }
    }
    let mut text = String::from("# bedside API tokens: NAME SECRET [added=DATE]. Keep this file mode 0600.\n");
    for t in list {
        text += &format!("{} {}{}{}\n", t.name, hex(&t.secret), if t.extra.is_empty() { "" } else { " " }, t.extra);
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = sys::private(std::fs::OpenOptions::new().write(true).create_new(true)).open(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}

// the handshake and token checks need the HMAC (the `net` feature)
#[cfg(all(test, feature = "net"))]
mod tests {
    use super::*;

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
    fn random_nonces_differ() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        random(&mut a).unwrap();
        random(&mut b).unwrap();
        assert_ne!(a, b);
        let mut big = vec![0u8; 600];
        random(&mut big).unwrap();
        assert!(big[300..].iter().any(|&x| x != 0));
    }

    #[test]
    fn tokens_file_parses_and_rejects_bad_lines() {
        let s = hex(&S1);
        let t = parse_tokens(&format!("# c\n\nlaptop {s} added=2026-12-08\n  gpu-box.ts {s}  # x\n")).unwrap();
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].name, "laptop");
        assert_eq!(t[0].extra, "added=2026-12-08");
        assert_eq!(t[1].secret, S1);
        assert!(parse_tokens("laptop\n").is_err());
        assert!(parse_tokens(&format!("lap top {s}\n")).is_err());
        assert!(parse_tokens(&format!("a/b {s}\n")).is_err());
        assert!(parse_tokens("a 00ff\n").is_err());
        assert!(parse_tokens(&format!("a {}zz\n", &s[..62])).is_err());
        assert!(parse_tokens(&format!("a {s}\na {s}\n")).is_err(), "duplicate");
        assert!(!valid_name(&"x".repeat(65)));
    }

    #[cfg(unix)]
    fn tmp(tag: &str) -> crate::sys::TmpDir {
        crate::sys::TmpDir::new(tag)
    }

    #[cfg(unix)]
    fn set_mode(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn tokens_file_must_be_private() {
        let d = tmp("tokperm");
        let p = d.0.join("tokens");
        write_tokens(&p, &[Token { name: "a".into(), secret: S1, extra: String::new() }]).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(Tokens::load(&p).unwrap().len(), 1);
        for m in [0o640, 0o604, 0o644, 0o660] {
            set_mode(&p, m);
            let e = Tokens::load(&p).expect_err("refused");
            assert!(e.contains("readable by others"), "{e}");
        }
        set_mode(&p, 0o400);
        assert!(Tokens::load(&p).is_ok());
        // a missing tokens file is empty, not an error
        assert_eq!(Tokens::load(&d.0.join("none")).unwrap().len(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn revocation_is_picked_up_on_refresh_and_a_bad_file_accepts_nobody() {
        let d = tmp("tokrev");
        let p = d.0.join("tokens");
        let mut s2 = S1;
        s2[0] = 9;
        write_tokens(&p, &[Token { name: "a".into(), secret: S1, extra: String::new() }, Token { name: "b".into(), secret: s2, extra: String::new() }])
            .unwrap();
        let mut t = Tokens::load(&p).unwrap();
        assert!(t.check("a", &N1, &mac(&S1, &N1)));
        assert!(!t.refresh().unwrap(), "unchanged");
        token_cmd(&p, &["revoke".into(), "a".into()]).unwrap();
        assert!(t.refresh().unwrap());
        assert!(!t.check("a", &N1, &mac(&S1, &N1)), "revoked");
        assert!(t.check("b", &N1, &mac(&s2, &N1)));
        assert!(token_cmd(&p, &["revoke".into(), "a".into()]).is_err());
        set_mode(&p, 0o644);
        assert!(t.refresh().is_err());
        assert!(!t.check("b", &N1, &mac(&s2, &N1)), "public file: nobody");
        set_mode(&p, 0o600);
        assert!(t.refresh().is_ok());
        assert!(t.check("b", &N1, &mac(&s2, &N1)));
        std::fs::remove_file(&p).unwrap();
        assert!(t.refresh().unwrap());
        assert_eq!(t.len(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn token_add_writes_a_private_file_and_refuses_duplicates() {
        let d = tmp("tokadd");
        let p = d.0.join("sub/tokens");
        token_cmd(&p, &["add".into(), "laptop".into()]).unwrap();
        let md = std::fs::metadata(&p).unwrap();
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(p.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(token_cmd(&p, &["add".into(), "laptop".into()]).is_err());
        assert!(token_cmd(&p, &["add".into(), "bad name".into()]).is_err());
        token_cmd(&p, &["add".into(), "phone".into()]).unwrap();
        let t = Tokens::load(&p).unwrap();
        assert_eq!(t.len(), 2);
        assert_ne!(t.find("laptop"), t.find("phone"));
        token_cmd(&p, &["list".into()]).unwrap();
        assert!(token_cmd(&p, &["nope".into()]).is_err());
    }

    #[test]
    fn rate_limit_delays_then_blocks_then_forgets() {
        let mut l = Limiter::default();
        let ip: IpAddr = "100.64.0.9".parse().unwrap();
        let other: IpAddr = "100.64.0.10".parse().unwrap();
        let mut now = 1_000_000_000_000u64;
        assert!(l.allowed(ip, now));
        assert_eq!(l.fail(ip, now), Fail::Log(1));
        // a short delay after each failure
        assert!(!l.allowed(ip, now + RETRY_NS - 1));
        assert!(l.allowed(other, now));
        now += RETRY_NS;
        assert!(l.allowed(ip, now));
        for k in 2..MAX_FAILS {
            assert_eq!(l.fail(ip, now), Fail::Quiet, "{k}");
            now += RETRY_NS;
        }
        assert_eq!(l.fail(ip, now), Fail::Blocked);
        assert!(!l.allowed(ip, now + RETRY_NS));
        assert!(!l.allowed(ip, now + BLOCK_NS - 1));
        assert!(l.allowed(ip, now + BLOCK_NS));
        // after the block the count starts over
        assert_eq!(l.fail(ip, now + BLOCK_NS), Fail::Log(1));
        // success clears
        l.success(ip);
        assert!(l.allowed(ip, now + BLOCK_NS));
        // failures far apart never block
        let mut t = now;
        for _ in 0..20 {
            t += FAIL_WINDOW_NS;
            assert_ne!(l.fail(other, t), Fail::Blocked);
        }
        // an IPv6 /64 is one source; v4-mapped is v4
        let a: IpAddr = "fd7a:115c:a1e0:1::1".parse().unwrap();
        let b: IpAddr = "fd7a:115c:a1e0:1::2".parse().unwrap();
        assert_eq!(source_key(a), source_key(b));
        assert_eq!(source_key("::ffff:100.64.0.9".parse().unwrap()), ip);
    }

    #[test]
    fn rate_limit_table_stays_bounded() {
        let mut l = Limiter::default();
        let now = 1_000_000_000_000u64;
        for i in 0..5000u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x6440_0000 + i));
            l.fail(ip, now + i as u64);
        }
        assert!(l.len() <= MAX_ENTRIES);
    }

    fn challenge(mode: Mode, nonce: Option<&Nonce>) -> Vec<u8> {
        let mut b = Vec::new();
        encode_challenge(&mut b, mode, nonce);
        b[5..].to_vec()
    }

    #[test]
    fn handshake_frames_round_trip() {
        let mut b = Vec::new();
        encode_response(&mut b, "gpu-box", &[3u8; 32]);
        let (n, t) = parse_response(&b[5..]).unwrap();
        assert_eq!((n, t), ("gpu-box", &[3u8; 32][..]));
        assert!(parse_response(&b[5..b.len() - 1]).is_err());
        let mut long = b[5..].to_vec();
        long.push(0);
        assert!(parse_response(&long).is_err(), "trailing bytes");
        assert_eq!(parse_challenge(&challenge(Mode::Required, Some(&N1))).unwrap(), (Mode::Required, Some(N1)));
        assert_eq!(parse_challenge(&[0]).unwrap(), (Mode::Off, None));
        assert!(parse_challenge(&[]).is_err());
        assert!(parse_challenge(&[1; 32]).is_err(), "short nonce");
    }
}

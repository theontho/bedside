//! Authentication for the TCP API: per-client tokens that key an
//! encrypted session. See docs/PROTOCOL.md, "Handshake" and "Encryption".
//!
//! - The daemon keeps one line per client in its tokens file
//!   (`NAME SECRET`, the secret 64 hex digits = 256 bits), mode 0600.
//! - Every connection starts with a hello (`a`, the protocol version);
//!   the daemon answers `A` with its version, its mode and, when it
//!   requires a token, a fresh 32-byte nonce for this connection. The
//!   client answers `x`: its name and the first message of a Noise
//!   handshake (`NNpsk0`) keyed by the token's secret, bound to the hello
//!   and the challenge; the daemon answers `X`, and everything after it is
//!   encrypted both ways.
//! - No secret crosses the wire, and a handshake is good for one nonce, so
//!   one seen on the network cannot be replayed on another connection.
//! - The local socket never needs a token: its file mode limits it to the
//!   user.
//!
//! This module is the daemon's half: the tokens file, the rate limiter and
//! `bedside token`. The messages and token format are bedside-proto's
//! (`bedside_proto::auth`), the client half and the sessions
//! bedside-client's (`bedside_client::auth`, `bedside_client::secure`);
//! both are re-exported here.
use crate::sys::MetadataExt;
use crate::{elog, sys};
use std::fmt::Write as _;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

// the messages, constants and token format: bedside-proto; the client half:
// bedside-client (one implementation for bedside's own clients and other
// programs)
use crate::proto::{Conn, ConnError};
#[cfg(feature = "net")]
pub use bedside_client::auth::fingerprint;
pub use bedside_client::auth::{Handshake as ClientHs, KeyError};
use bedside_client::auth::{read_private, wipe, wipe_text};
#[cfg(all(any(test, fuzzing), feature = "net"))]
pub use bedside_proto::auth::key_exchange_frame;
pub use bedside_proto::auth::{
    MAX_NAME, Mode, NONCE_LEN, Nonce, SECRET_LEN, Secret, challenge_frame, err, hello_version, hex, req, resp, unhex, valid_name, version_error,
};
#[cfg(any(test, fuzzing))]
pub use bedside_proto::auth::{hello_frame, parse_challenge};
#[cfg(feature = "net")]
pub use bedside_proto::auth::{noise_prologue, parse_key_exchange};

/// The client handshake for a host's `token` setting ("" = none).
pub fn client_hs(token: &str) -> Result<ClientHs, KeyError> {
    if token.is_empty() {
        return Ok(ClientHs::with_key(None));
    }
    ClientHs::new(Some(&token.parse()?))
}

/// Connect to `addr` and run the handshake: over TCP with `token` ("" =
/// none; see bedside_client::auth::TokenSpec), which sets up an encrypted
/// session, within `timeout_ms`. The local socket needs no token (and the
/// setting is not read there). The lookup of a host's name gets 10 s (or
/// `timeout_ms`, if longer), so a resolver that hangs ends the attempt.
pub fn open(addr: &str, token: &str, timeout_ms: u64) -> Result<Conn, ConnError> {
    let cn = Conn::new(crate::proto::connect_timeout(addr, crate::proto::ms(timeout_ms.max(10_000)))?);
    authenticate(cn, token, timeout_ms)
}

/// Run the handshake on a connection just made, as [`open`] does.
pub fn authenticate(cn: Conn, token: &str, timeout_ms: u64) -> Result<Conn, ConnError> {
    let hs = if cn.stream().is_tcp() { client_hs(token).map_err(|e| ConnError::Auth(e.into()))? } else { ClientHs::with_key(None) };
    bedside_client::auth::run(cn, hs, crate::proto::ms(timeout_ms))
}

// ----------------------------------------------------------------- crypto

/// Short public fingerprint of a secret (for `token list`; not the secret).
/// Without the `net` feature there is no TCP API, and no hash.
#[cfg(not(feature = "net"))]
pub fn fingerprint(_secret: &Secret) -> String {
    "-".into()
}

/// Fill `buf` from the system's random source.
pub fn random(buf: &mut [u8]) -> io::Result<()> {
    getrandom::fill(buf).map_err(|e| io::Error::other(format!("no random bytes from the system: {e}")))
}

// ------------------------------------------------------------ tokens file

/// One client's line. The secret is overwritten in memory when the token
/// is dropped, and `Debug` shows its fingerprint only.
#[derive(Clone)]
pub struct Token {
    pub name: String,
    pub secret: Secret,
    /// anything after the secret (e.g. `added=2026-12-08`), kept as is
    pub extra: String,
}

impl Drop for Token {
    fn drop(&mut self) {
        wipe(&mut self.secret);
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Token({}, sha256:{}, {:?})", self.name, fingerprint(&self.secret), self.extra)
    }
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
        if secret == [0; SECRET_LEN] {
            return Err(format!("line {}: the secret is all zeros; make one with: bedside token add NAME", i + 1));
        }
        if out.iter().any(|t| t.name == name) {
            return Err(format!("line {}: {name} is listed twice", i + 1));
        }
        out.push(Token { name: name.to_string(), secret, extra: it.collect::<Vec<_>>().join(" ") });
    }
    Ok(out)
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
        self.list = match read_private(&self.path).map_err(|e| crate::proto::why(&e))? {
            Some(text) => {
                let list = parse_tokens(&text);
                wipe_text(text);
                list.map_err(|e| format!("{}: {e}", self.path.display()))?
            }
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
}

// ----------------------------------------------------------- rate limiting

/// Handshakes one source may have checked in a second; one past it waits
/// for the next second ([`Limiter::attempt`]). At least
/// `daemon::conn::MAX_PENDING_PER_SOURCE`, so whatever a source has pending
/// is checked within about a second.
pub const ATTEMPTS_PER_SEC: u32 = 10;
/// Failures within this window are counted together in the log.
pub const FAIL_WINDOW_NS: u64 = 600_000_000_000;
/// Failures of the same address are logged at most this often.
const LOG_EVERY_NS: u64 = 60_000_000_000;
/// A token's successful authentications from one address are logged at most
/// this often.
const LOGIN_LOG_EVERY_NS: u64 = 3_600_000_000_000;
/// Addresses tracked at once (neither table grows past this).
const MAX_ENTRIES: usize = 256;

#[derive(Clone, Copy, Debug)]
struct Entry {
    key: IpAddr,
    /// the second being counted: when it began, the attempts in it
    sec_ns: u64,
    attempts: u32,
    fails: u32,
    last_fail_ns: u64,
    log_ns: u64,
    /// last attempt or failure
    used_ns: u64,
}

/// Per-source-address pacing of authentication, and what of it is logged.
/// IPv6 addresses are grouped by /64 (one host usually has a whole /64),
/// IPv4-mapped ones count as IPv4. Nobody is refused for another's
/// failures: secrets are 256 random bits, so guessing needs no block, and
/// one would lock out whoever shares the address. Pacing only bounds the
/// time a flood of handshakes takes.
#[derive(Default)]
pub struct Limiter {
    list: Vec<Entry>,
    /// (token name, source, when logged)
    logins: Vec<(String, IpAddr, u64)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fail {
    /// counted; log it
    Log(u32),
    /// counted; logged recently
    Quiet,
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
    fn entry(&mut self, key: IpAddr, now: u64) -> &mut Entry {
        if let Some(i) = self.list.iter().position(|e| e.key == key) {
            return &mut self.list[i];
        }
        if self.list.len() >= MAX_ENTRIES
            && let Some(v) = (0..self.list.len()).min_by_key(|&i| self.list[i].used_ns)
        {
            self.list.swap_remove(v);
        }
        self.list.push(Entry { key, sec_ns: now, attempts: 0, fails: 0, last_fail_ns: 0, log_ns: 0, used_ns: now });
        self.list.last_mut().expect("just pushed")
    }

    /// Count a handshake from `ip` and go on with it; Err: the source had
    /// its [`ATTEMPTS_PER_SEC`], check this one at the time returned.
    pub fn attempt(&mut self, ip: IpAddr, now: u64) -> Result<(), u64> {
        let e = self.entry(source_key(ip), now);
        e.used_ns = now;
        if now.saturating_sub(e.sec_ns) >= 1_000_000_000 {
            e.sec_ns = now;
            e.attempts = 0;
        }
        if e.attempts >= ATTEMPTS_PER_SEC {
            return Err(e.sec_ns + 1_000_000_000);
        }
        e.attempts += 1;
        Ok(())
    }

    /// Count a failed attempt.
    pub fn fail(&mut self, ip: IpAddr, now: u64) -> Fail {
        let e = self.entry(source_key(ip), now);
        if now.saturating_sub(e.last_fail_ns) >= FAIL_WINDOW_NS {
            e.fails = 0;
        }
        e.fails = e.fails.saturating_add(1);
        e.last_fail_ns = now;
        e.used_ns = now;
        if e.log_ns == 0 || now.saturating_sub(e.log_ns) >= LOG_EVERY_NS {
            e.log_ns = now;
            Fail::Log(e.fails)
        } else {
            Fail::Quiet
        }
    }

    /// Token `name` authenticated from `ip`: whether to log it (the first
    /// time, then once an hour).
    pub fn login(&mut self, name: &str, ip: IpAddr, now: u64) -> bool {
        let key = source_key(ip);
        if let Some(l) = self.logins.iter_mut().find(|l| l.0 == name && l.1 == key) {
            let due = now.saturating_sub(l.2) >= LOGIN_LOG_EVERY_NS;
            if due {
                l.2 = now;
            }
            return due;
        }
        if self.logins.len() >= MAX_ENTRIES
            && let Some(v) = (0..self.logins.len()).min_by_key(|&i| self.logins[i].2)
        {
            self.logins.swap_remove(v);
        }
        self.logins.push((name.to_string(), key, now));
        true
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.list.len().max(self.logins.len())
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
            Err(e) => Err(fail(crate::proto::why(&e))),
        }
    };
    match args.first().map(String::as_str) {
        Some("add") => {
            let name = args.get(1).ok_or_else(usage)?;
            if !valid_name(name) {
                return Err(fail(format!("bad name '{name}': letters, digits, '.', '_' and '-', at most {MAX_NAME}")));
            }
            let _lock = lock_tokens(path)?;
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
                let _ = writeln!(o, "{:<20} sha256:{}  {}", t.name, fingerprint(&t.secret), t.extra);
            }
            print!("{o}");
            Ok(())
        }
        Some("revoke") => {
            let name = args.get(1).ok_or_else(usage)?;
            let _lock = lock_tokens(path)?;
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

/// A tokens file's text.
pub fn tokens_text(list: &[Token]) -> String {
    const HDR: &str = "# bedside API tokens: NAME SECRET [added=DATE]. Keep this file mode 0600.\n";
    let mut text = String::with_capacity(HDR.len() + list.len() * 112);
    text.push_str(HDR);
    for t in list {
        text.push_str(&t.name);
        text.push(' ');
        for b in t.secret {
            let _ = write!(text, "{b:02x}");
        }
        if !t.extra.is_empty() {
            text.push(' ');
            text.push_str(&t.extra);
        }
        text.push('\n');
    }
    text
}

/// The tokens file's directory, made if it is missing.
fn make_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() && !dir.exists() => sys::mkdirp(dir),
        _ => Ok(()),
    }
}

/// Wait for our turn to change the tokens file (held until the returned
/// file is dropped): of two commands that read and rewrite it at once, one
/// would undo the other. The lock is on a file beside it, `tokens.lock`, as
/// the tokens file itself is replaced.
fn lock_tokens(path: &Path) -> io::Result<std::fs::File> {
    make_parent(path)?;
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let name = PathBuf::from(name);
    let mut o = std::fs::OpenOptions::new();
    sys::private(o.read(true).write(true).create(true).truncate(false));
    // Windows: no other handle may open the file while this one is
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0);
    #[cfg(windows)]
    let free = || match o.open(&name) {
        // a sharing violation
        Err(e) if e.raw_os_error() == Some(32) => Ok(None),
        r => r.map(Some),
    };
    #[cfg(unix)]
    let free = || {
        use std::os::fd::AsRawFd;
        let f = o.open(&name)?;
        // SAFETY: valid fd owned by f.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(f));
        }
        match io::Error::last_os_error() {
            e if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => Ok(None),
            e => Err(e),
        }
    };
    for _ in 0..200 {
        if let Some(f) = free()? {
            return Ok(f);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, format!("another bedside token command holds {}", name.display())))
}

/// Replace the tokens file atomically (temporary file, fsync, rename, dir fsync), mode 0600.
pub fn write_tokens(path: &Path, list: &[Token]) -> io::Result<()> {
    make_parent(path)?;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".tmp-");
    tmp_name.push(name);
    let tmp = dir.join(tmp_name);
    let _ = std::fs::remove_file(&tmp);
    let text = tokens_text(list);
    let f = sys::private(std::fs::OpenOptions::new().write(true).create_new(true)).open(&tmp);
    let res = sys::write_renamed(f, &tmp, path, text.as_bytes());
    wipe_text(text);
    res
}

// the token checks need the fingerprint and the handshake (the `net` feature)
#[cfg(all(test, feature = "net"))]
mod tests {
    use super::*;
    #[cfg(unix)]
    use bedside_client::auth::load_key;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const S1: Secret = [7u8; 32];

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
        assert!(parse_tokens(&format!("a {}\n", "0".repeat(64))).unwrap_err().contains("all zeros"));
        let shown = format!("{t:?}");
        assert!(shown.contains("laptop, sha256:") && !shown.contains(&s) && !shown.contains("7, 7"), "{shown}");
        assert!(!valid_name(&"x".repeat(65)));
    }

    #[cfg(unix)]
    fn tmp(tag: &str) -> crate::store::TmpDir {
        crate::store::TmpDir::new(tag)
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
        // COR-008: sibling `tokens.tmp` must not be clobbered when writing `tokens.bak`,
        // paths ending in `.tmp` must not collide with the temp file, and a failed rename
        // must remove its temp file so secrets are not left behind.
        let dot_tmp = d.0.join("tokens.tmp");
        std::fs::write(&dot_tmp, b"sentinel\n").unwrap();
        let bak = d.0.join("tokens.bak");
        write_tokens(&bak, &[Token { name: "a".into(), secret: S1, extra: String::new() }]).unwrap();
        assert_eq!(std::fs::read(&dot_tmp).unwrap(), b"sentinel\n", "writing tokens.bak must not clobber tokens.tmp");
        assert_eq!(Tokens::load(&bak).unwrap().len(), 1);
        write_tokens(&dot_tmp, &[Token { name: "b".into(), secret: S1, extra: String::new() }]).unwrap();
        assert!(Tokens::load(&dot_tmp).unwrap().find("b").is_some());
        assert!(!d.0.join(".tmp-tokens.tmp").exists());
        let fail_dir = d.0.join("fail");
        let dir_target = fail_dir.join("as-dir");
        sys::mkdirp(dir_target.join("keep")).unwrap();
        assert!(write_tokens(&dir_target, &[Token { name: "a".into(), secret: S1, extra: String::new() }]).is_err());
        let leftover: Vec<_> = std::fs::read_dir(&fail_dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(leftover, [std::ffi::OsStr::new("as-dir")], "failed write_tokens must remove its temp file");
        assert!(Tokens::load(&p).is_ok());
        // a client key file too
        let k = d.0.join("key");
        std::fs::write(&k, format!("laptop {}\n", hex(&S1))).unwrap();
        set_mode(&k, 0o644);
        assert!(load_key(&format!("file:{}", k.display())).unwrap_err().to_string().contains("readable by others"));
        set_mode(&k, 0o600);
        let key = load_key(&format!("file:{}", k.display())).unwrap();
        assert_eq!(key.name, "laptop");
        assert_eq!(key.secret, S1);
        assert!(load_key("plain-secret").is_err());
        assert!(load_key(&format!("file:{}/nope", d.0.display())).is_err());
        // a missing tokens file is empty, not an error
        assert_eq!(Tokens::load(&d.0.join("none")).unwrap().len(), 0);
        // one that cannot be read says why (the cause is the client
        // error's source)
        set_mode(&p, 0o600);
        std::fs::write(&p, vec![b'#'; 100 << 10]).unwrap();
        let e = Tokens::load(&p).expect_err("too large");
        assert_eq!(e, format!("cannot read {}: file too large", p.display()));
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
        assert!(t.find("a") == Some(&S1));
        assert!(!t.refresh().unwrap(), "unchanged");
        token_cmd(&p, &["revoke".into(), "a".into()]).unwrap();
        assert!(t.refresh().unwrap());
        assert!(t.find("a").is_none(), "revoked");
        assert!(t.find("b") == Some(&s2));
        assert!(token_cmd(&p, &["revoke".into(), "a".into()]).is_err());
        set_mode(&p, 0o644);
        assert!(t.refresh().is_err());
        assert!(t.find("b").is_none(), "public file: nobody");
        set_mode(&p, 0o600);
        assert!(t.refresh().is_ok());
        assert!(t.find("b") == Some(&s2));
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

    /// Commands at the same time each change the file the last one left.
    #[test]
    #[cfg(unix)]
    fn tokens_added_at_once_are_all_kept() {
        let d = tmp("tokrace");
        let p = d.0.join("new/tokens");
        std::thread::scope(|s| {
            for i in 0..8 {
                let p = &p;
                s.spawn(move || token_cmd(p, &["add".into(), format!("c{i}")]).unwrap());
            }
        });
        assert_eq!(Tokens::load(&p).unwrap().len(), 8);
        let mode = std::fs::metadata(p.with_file_name("tokens.lock")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// A source gets so many handshakes a second and is told when the next
    /// may go on; failures block nobody, they are only logged.
    #[test]
    fn attempts_are_paced_and_failures_do_not_block() {
        let mut l = Limiter::default();
        let ip: IpAddr = "100.64.0.9".parse().unwrap();
        let other: IpAddr = "100.64.0.10".parse().unwrap();
        let now = 1_000_000_000_000u64;
        for k in 0..ATTEMPTS_PER_SEC {
            assert_eq!(l.attempt(ip, now + k as u64), Ok(()));
            assert_eq!(l.fail(ip, now + k as u64), if k == 0 { Fail::Log(1) } else { Fail::Quiet });
        }
        let next = now + 1_000_000_000;
        assert_eq!(l.attempt(ip, now + 500), Err(next));
        assert_eq!(l.attempt(other, now + 500), Ok(()), "another source");
        assert_eq!(l.attempt(ip, next), Ok(()), "the next second");
        assert_eq!(l.fail(ip, now + LOG_EVERY_NS), Fail::Log(ATTEMPTS_PER_SEC + 1));
        assert_eq!(l.fail(ip, now + LOG_EVERY_NS + FAIL_WINDOW_NS), Fail::Log(1), "an old count starts over");
        // an IPv6 /64 is one source; v4-mapped is v4
        let a: IpAddr = "fd7a:115c:a1e0:1::1".parse().unwrap();
        let b: IpAddr = "fd7a:115c:a1e0:1::2".parse().unwrap();
        assert_eq!(source_key(a), source_key(b));
        assert_eq!(source_key("::ffff:100.64.0.9".parse().unwrap()), ip);
    }

    /// A successful authentication is logged once per name and source an
    /// hour.
    #[test]
    fn logins_are_logged_once_an_hour() {
        let mut l = Limiter::default();
        let (a, b): (IpAddr, IpAddr) = ("100.64.0.9".parse().unwrap(), "100.64.0.10".parse().unwrap());
        assert!(l.login("laptop", a, 5));
        assert!(!l.login("laptop", a, 6));
        assert!(l.login("laptop", b, 6) && l.login("phone", a, 6));
        assert!(!l.login("laptop", a, 4 + LOGIN_LOG_EVERY_NS));
        assert!(l.login("laptop", a, 5 + LOGIN_LOG_EVERY_NS));
    }

    #[test]
    fn rate_limit_tables_stay_bounded() {
        let mut l = Limiter::default();
        let now = 1_000_000_000_000u64;
        for i in 0..5000u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(0x6440_0000 + i));
            let _ = l.attempt(ip, now + i as u64);
            l.fail(ip, now + i as u64);
            l.login("laptop", ip, now + i as u64);
        }
        assert!(l.len() <= MAX_ENTRIES);
    }
}

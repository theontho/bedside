//! bedside-client: connecting to a bedside daemon, over its local socket
//! (or pipe) or over TCP with a token: the client half of the handshake
//! (docs/PROTOCOL.md "Authentication") and the key it uses.
use bedside_core::sys;
use bedside_net::auth::{SECRET_LEN, Secret, encode_response, err, fingerprint, mac, parse_challenge, read_private, req, resp, unhex, valid_name};
use bedside_proto::{self as proto, Conn, ConnError, Stream};
use std::path::PathBuf;

/// A client's credentials: its name in the daemon's tokens file and the secret.
#[derive(Clone)]
pub struct Key {
    pub name: String,
    pub secret: Secret,
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Key({}, sha256:{})", self.name, fingerprint(&self.secret))
    }
}

/// Parse `NAME SECRET` (or `NAME:SECRET`): a key file's first line.
fn parse_key(text: &str) -> Result<Key, String> {
    let line = text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).find(|l| !l.is_empty()).ok_or("empty")?;
    let (name, sec) = line.split_once(|c: char| c == ':' || c.is_whitespace()).ok_or("expected NAME SECRET")?;
    let sec = sec.split_whitespace().next().unwrap_or("");
    if !valid_name(name) {
        return Err("bad name".into());
    }
    let secret = unhex(sec).ok_or_else(|| format!("the secret must be {} hex digits", 2 * SECRET_LEN))?;
    Ok(Key { name: name.to_string(), secret })
}

/// Resolve a `[hosts]` `token` (or `--token`): `file:PATH` (a private file
/// holding `NAME SECRET`, as `bedside token add` prints) or `env:VAR`.
pub fn load_key(spec: &str) -> Result<Key, String> {
    if let Some(p) = spec.strip_prefix("file:") {
        let path = PathBuf::from(sys::expand(p));
        let text = read_private(&path)?.ok_or_else(|| format!("{}: no such file", path.display()))?;
        return parse_key(&text).map_err(|e| format!("{}: {e}", path.display()));
    }
    if let Some(v) = spec.strip_prefix("env:") {
        let text = sys::getenv(v).ok_or_else(|| format!("${v} is not set"))?;
        return parse_key(&text).map_err(|e| format!("${v}: {e}"));
    }
    Err(format!("token = \"{}\": use \"file:PATH\" or \"env:VAR\"", spec.chars().take(40).collect::<String>()))
}

/// The client half of the handshake, fed frame by frame (the fleet view
/// drives it without blocking; `open` drives it with a blocking connection).
pub struct ClientHs {
    key: Option<Key>,
    sent: bool,
}

/// How the handshake ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    /// authenticated as this token name
    Authenticated,
    /// the daemon does not need a token here (the Unix socket, or auth off)
    Open,
}

impl ClientHs {
    /// `spec`: the host's token (empty: none). A token that cannot be read
    /// is an error at once: the client never silently goes without it.
    pub fn new(spec: &str) -> Result<ClientHs, String> {
        let key = if spec.is_empty() { None } else { Some(load_key(spec)?) };
        Ok(ClientHs { key, sent: false })
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn with_key(key: Option<Key>) -> ClientHs {
        ClientHs { key, sent: false }
    }

    /// The first frame to send (`a`).
    pub fn hello(b: &mut Vec<u8>) {
        proto::simple(b, req::HELLO);
    }

    /// Feed one received frame. Ok(None): keep going (an `h` may have been
    /// written to `out`); Ok(Some(_)): done; Err: authentication failed,
    /// with a message for the user.
    pub fn on_frame(&mut self, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<Option<Done>, String> {
        match ty {
            proto::resp::ERR => Err(describe(&String::from_utf8_lossy(payload))),
            resp::CHALLENGE if !self.sent => {
                // a nonce comes with auth = required, none with auth = off
                let (_, nonce) = parse_challenge(payload).map_err(|_| "malformed challenge from the daemon".to_string())?;
                match (nonce, &self.key) {
                    (Some(n), Some(k)) => {
                        encode_response(out, &k.name, &mac(&k.secret, &n));
                        self.sent = true;
                        Ok(None)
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
/// `spec` (empty: none). The Unix socket needs no token.
pub fn open(addr: &str, spec: &str, timeout_ms: i32) -> Result<Conn, ConnError> {
    let cn = Conn::open(addr)?;
    handshake(cn, spec, timeout_ms)
}

/// Run the client handshake on a fresh connection (a no-op on a Unix socket).
pub fn handshake(mut cn: Conn, spec: &str, timeout_ms: i32) -> Result<Conn, ConnError> {
    if matches!(cn.stream, Stream::Local(_)) {
        return Ok(cn);
    }
    let mut hs = ClientHs::new(spec).map_err(ConnError::Auth)?;
    let mut b = Vec::new();
    ClientHs::hello(&mut b);
    cn.send(&b)?;
    let until = sys::mono_ns() + timeout_ms.max(0) as u64 * 1_000_000;
    loop {
        while let Some((ty, p)) = cn.poll_frame()? {
            let mut out = Vec::new();
            match hs.on_frame(ty, &p, &mut out).map_err(ConnError::Auth)? {
                Some(_) => return Ok(cn),
                None if !out.is_empty() => cn.send(&out)?,
                None => {}
            }
        }
        let left = until.saturating_sub(sys::mono_ns());
        if left == 0 {
            return Err(ConnError::Timeout);
        }
        if !cn.fill((left / 1_000_000).max(1) as i32)? {
            return Err(ConnError::Closed);
        }
    }
}

// the handshake needs the HMAC (the `net` feature)
#[cfg(all(test, feature = "net"))]
mod tests {
    use super::*;
    #[cfg(unix)]
    use bedside_net::auth::hex;
    use bedside_net::auth::{MAC_LEN, Mode, NONCE_LEN, Nonce, encode_challenge, parse_response, verify};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    const S1: Secret = [7u8; 32];
    const N1: Nonce = [1u8; NONCE_LEN];

    fn key() -> Key {
        Key { name: "laptop".into(), secret: S1 }
    }

    fn challenge(mode: Mode, nonce: Option<&Nonce>) -> Vec<u8> {
        let mut b = Vec::new();
        encode_challenge(&mut b, mode, nonce);
        b[5..].to_vec()
    }

    #[test]
    #[cfg(unix)]
    fn key_file_must_be_private() {
        let d = sys::TmpDir::new("keyperm");
        let set_mode = |p: &std::path::Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
        let k = d.0.join("key");
        std::fs::write(&k, format!("laptop {}\n", hex(&S1))).unwrap();
        set_mode(&k, 0o644);
        assert!(load_key(&format!("file:{}", k.display())).unwrap_err().contains("readable by others"));
        set_mode(&k, 0o600);
        let key = load_key(&format!("file:{}", k.display())).unwrap();
        assert_eq!(key.name, "laptop");
        assert_eq!(key.secret, S1);
        assert!(load_key("plain-secret").is_err());
        assert!(load_key(&format!("file:{}/nope", d.0.display())).is_err());
    }

    #[test]
    fn client_handshake_steps() {
        // required, with a key: h, then K
        let mut hs = ClientHs::with_key(Some(key()));
        let mut out = Vec::new();
        assert_eq!(hs.on_frame(resp::CHALLENGE, &challenge(Mode::Required, Some(&N1)), &mut out), Ok(None));
        assert_eq!(out[4], req::RESPONSE);
        let (name, tag) = parse_response(&out[5..]).unwrap();
        assert_eq!(name, "laptop");
        assert!(verify(&S1, &N1, tag));
        // live frames in between are ignored
        assert_eq!(hs.on_frame(b'L', b"", &mut Vec::new()), Ok(None));
        assert_eq!(hs.on_frame(resp::OK, b"laptop", &mut Vec::new()), Ok(Some(Done::Authenticated)));
        // rejected
        let mut hs = ClientHs::with_key(Some(key()));
        hs.on_frame(resp::CHALLENGE, &challenge(Mode::Required, Some(&N1)), &mut Vec::new()).unwrap();
        assert!(hs.on_frame(proto::resp::ERR, b"AuthFailed", &mut Vec::new()).unwrap_err().contains("rejected"));
        // no key: required fails
        let mut hs = ClientHs::with_key(None);
        assert!(hs.on_frame(resp::CHALLENGE, &challenge(Mode::Required, Some(&N1)), &mut Vec::new()).is_err());
        // auth off: no h even with a key
        let mut hs = ClientHs::with_key(Some(key()));
        let mut out = Vec::new();
        assert_eq!(hs.on_frame(resp::CHALLENGE, &challenge(Mode::Off, None), &mut out), Ok(Some(Done::Open)));
        assert!(out.is_empty());
        // any error, before or after h, is a failure
        let mut hs = ClientHs::with_key(Some(key()));
        assert!(hs.on_frame(proto::resp::ERR, b"UnknownRequest", &mut Vec::new()).is_err());
        let mut hs = ClientHs::with_key(Some(key()));
        hs.on_frame(resp::CHALLENGE, &challenge(Mode::Required, Some(&N1)), &mut Vec::new()).unwrap();
        assert!(hs.on_frame(proto::resp::ERR, b"Whatever", &mut Vec::new()).is_err());
        // a malformed challenge
        let mut hs = ClientHs::with_key(Some(key()));
        assert!(hs.on_frame(resp::CHALLENGE, &[2, 1, 2], &mut Vec::new()).is_err());
        assert!(hs.on_frame(resp::CHALLENGE, &[9], &mut Vec::new()).is_err());
        // mode 1 (the former "optional") is not a mode
        let mut one = challenge(Mode::Required, Some(&N1));
        one[0] = 1;
        assert!(ClientHs::with_key(Some(key())).on_frame(resp::CHALLENGE, &one, &mut Vec::new()).is_err());
    }

    /// Fuzz the handshake parsers (as the chunk fuzzers do): random and
    /// mutated payloads never panic, and only well-formed ones parse.
    #[test]
    fn fuzz_handshake_parsers() {
        let mut rng = bedside_core::codec::Rng(0xA17E);
        let mut good = Vec::new();
        encode_response(&mut good, "laptop", &mac(&S1, &N1));
        let good = good[5..].to_vec();
        let goodc = challenge(Mode::Required, Some(&N1));
        for i in 0..200_000u32 {
            let base: &[u8] = if i % 3 == 0 {
                &good
            } else if i % 3 == 1 {
                &goodc
            } else {
                &[]
            };
            let mut p: Vec<u8> = if base.is_empty() || rng.below(4) == 0 {
                let n = rng.below(80) as usize;
                (0..n).map(|_| rng.next() as u8).collect()
            } else {
                let mut p = base.to_vec();
                for _ in 0..1 + rng.below(3) {
                    match rng.below(3) {
                        0 if !p.is_empty() => {
                            let k = rng.below(p.len() as u64) as usize;
                            p[k] = rng.next() as u8;
                        }
                        1 if !p.is_empty() => {
                            let k = rng.below(p.len() as u64) as usize;
                            p.truncate(k);
                        }
                        _ => p.push(rng.next() as u8),
                    }
                }
                p
            };
            if let Ok((name, tag)) = parse_response(&p) {
                assert_eq!(tag.len(), MAC_LEN);
                assert_eq!(p.len(), 2 + name.len() + MAC_LEN);
            }
            if let Ok((m, n)) = parse_challenge(&p) {
                assert_eq!(n.is_some(), m != Mode::Off);
            }
            let mut hs = ClientHs::with_key(Some(key()));
            let ty = [resp::CHALLENGE, resp::OK, proto::resp::ERR, b'L'][rng.below(4) as usize];
            let _ = hs.on_frame(ty, &p, &mut Vec::new());
            p.clear();
        }
    }
}

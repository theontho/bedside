//! The requests: the authentication gate and the answer to each request
//! type.
use super::conn::Gate;
use super::{Daemon, MAX_REQ};
use crate::auth::{self, Mode};
use crate::codec::Reader;
use crate::config::Config;
use crate::proto::{self, check_query, req, resp};
use crate::{elog, procs, sys};
use std::net::{IpAddr, Ipv4Addr};

/// A `[api] proc_args` / `agent_details` setting: "all", "none", or
/// "local" (the default: the Unix socket only, not TCP clients).
fn disclose(setting: &str, tcp: bool) -> bool {
    match setting {
        "all" => true,
        "none" => false,
        _ => !tcp,
    }
}

/// A frame of type `ty` whose payload is the text `f` writes, through the
/// reused buffer `buf`.
fn text_frame(buf: &mut String, out: &mut Vec<u8>, ty: u8, f: impl FnOnce(&mut String)) {
    buf.clear();
    f(buf);
    let at = proto::begin(out, ty);
    out.extend_from_slice(buf.as_bytes());
    proto::end(out, at);
}

/// Leave out the last rows of `l` (counted in `more`) until its `T` text
/// fits in `max` bytes: environment variables can make a list of
/// thousands of sockets larger than a frame.
fn fit_listening(l: &mut proto::listening::Listening, max: usize) {
    let mut s = String::new();
    proto::listening::write_header(&mut s, l);
    // `more=` may come into the header: room for it
    let mut size = s.len() + 16;
    for (i, r) in l.listeners.iter().enumerate() {
        s.clear();
        proto::listening::write_row(&mut s, r);
        size += s.len();
        if size > max {
            l.more = l.more.saturating_add((l.listeners.len() - i) as u32);
            l.listeners.truncate(i);
            return;
        }
    }
}

/// Whether a `[api] listen` address only accepts connections from this
/// machine: a loopback IP or `localhost`. A bare port, a wildcard or a name
/// that is not `localhost` counts as the network.
fn loopback_only(addr: &str) -> bool {
    // the same split `listen_tcp` binds with, so both agree on the host
    let (host, _) = proto::split_host_port(addr, proto::PORT_DEFAULT);
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The auth mode and tokens for `cfg`: `[api] auth` if set, else required
/// when the tokens file exists. Without a tokens file and without `[api]
/// auth`, a daemon listening beyond loopback refuses to start: running the
/// TCP API with no authentication has to be chosen with `auth = "off"`, not
/// follow from a missing file. Loopback-only listeners run without auth,
/// with a warning. Err: the daemon must not start.
pub fn auth_setup(cfg: &Config) -> Result<(Mode, Option<auth::Tokens>), String> {
    // no TCP API: nothing to authenticate, and no tokens file is read
    if !cfg!(feature = "net") {
        return Ok((Mode::Off, None));
    }
    let path = &cfg.tokens;
    let exists = !path.as_os_str().is_empty() && std::fs::symlink_metadata(path).is_ok();
    let mode = match cfg.auth.as_str() {
        "" if exists => Mode::Required,
        "" => {
            if let Some(a) = cfg.listen.iter().find(|a| !loopback_only(a)) {
                return Err(format!(
                    "[api] listen = \"{a}\" is reachable from the network, but there is no tokens file at {}: add client tokens with `bedside token add NAME`, or set [api] auth = \"off\" to run the TCP API without authentication",
                    path.display()
                ));
            }
            if !cfg.listen.is_empty() {
                elog!(
                    "warning: the TCP API (loopback only) has no authentication (no tokens file at {}); add client tokens with `bedside token add NAME`, or set [api] auth",
                    path.display()
                );
            }
            Mode::Off
        }
        m => Mode::parse(m).ok_or_else(|| format!("[api] auth = \"{m}\": use \"required\" or \"off\""))?,
    };
    if mode == Mode::Off {
        return Ok((mode, None));
    }
    if mode == Mode::Required && !exists {
        return Err(format!("[api] auth = \"required\" but there is no tokens file at {}; create one with `bedside token add NAME`", path.display()));
    }
    let t = auth::Tokens::load(path)?;
    if t.len() == 0 && !cfg.listen.is_empty() {
        elog!("warning: no tokens in {}: no TCP client can authenticate", path.display());
    }
    Ok((mode, Some(t)))
}

/// `[api] encrypt` for auth mode `mode`. Encryption is keyed by the
/// client tokens, so it needs auth = "required"; "required" in a build
/// without the `encrypt` feature is an error, not a silent fallback to
/// plain TCP (features::fit_config turned "on" off with a warning).
pub fn encrypt_setup(cfg: &Config, mode: Mode) -> Result<auth::Encrypt, String> {
    let e = cfg.encrypt;
    if e == auth::Encrypt::Off {
        return Ok(e);
    }
    if !cfg!(feature = "encrypt") {
        return Err(format!("[api] encrypt = \"{}\": this bedside was built without the encrypt feature", e.name()));
    }
    if mode != Mode::Required {
        return Err(format!("[api] encrypt = \"{}\" needs auth = \"required\": the session keys come from the client tokens", e.name()));
    }
    Ok(e)
}

impl Daemon<'_> {
    /// Re-read the tokens file if it changed, and drop the connections of
    /// tokens no longer in it.
    pub(super) fn refresh_tokens(&mut self) {
        let Some(t) = self.tokens.as_mut() else { return };
        match t.refresh() {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => elog!("auth: {e}; no client can authenticate until it is fixed"),
        }
        for c in &mut self.clients {
            if !c.user.is_empty() && t.find(&c.user).is_none() {
                elog!("auth: closing a connection of {} (token revoked)", c.user);
                c.dead = true;
            }
        }
    }

    /// CPU package power for the Linux per-process energy estimate.
    pub(super) fn cpu_watts(&self) -> Option<f64> {
        ["p.pkg", "p.apu.cpu"].iter().find_map(|n| crate::collect::sval(&self.reg, &self.sample, self.reg.find(n)?))
    }

    /// Answer a process request. A cold start (nobody asked in the last
    /// 10 s) scans once and answers without rates (window=0); clients ask
    /// again a second later. The daemon never sleeps for a client.
    fn answer_procs(&mut self, tcp: bool, payload: &[u8], out: &mut Vec<u8>) {
        let mut r = Reader::new(payload);
        let kraw = r.byte().unwrap_or(0);
        let n = r.u16le().unwrap_or(20);
        let key = match procs::Key::from_u8(kraw) {
            Some(k) if self.procs.keys()[k as usize] => k,
            _ => procs::Key::Cpu,
        };
        let now = sys::mono_ns();
        if key == procs::Key::Net {
            self.procs.want_net(now);
        }
        if now >= self.procs_until_ns || self.procs.last_ns == 0 {
            self.procs.reset();
            self.procs_w = procs::PowerMean::default();
            self.procs.scan(now, self.cpu_watts());
        } else if self.procs.due(now, 0) {
            // a request before the next tick: fresh rates
            let mean = self.procs_w.take(self.cpu_watts());
            self.procs.scan(now, mean);
        }
        self.procs_until_ns = sys::mono_ns() + 10_000_000_000;
        let args = disclose(&self.cfg.proc_args, tcp);
        text_frame(&mut self.text_buf, out, resp::PROCS, |s| self.procs.write(s, procs::Opts { key, n: (n as usize).max(1), args }));
    }

    /// The authentication requests (`a`, `h`), and the gate in front of
    /// every other request from a TCP client that has not authenticated.
    /// Ok(true): `ty` was handled here.
    fn gate(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<bool, &'static str> {
        let now = sys::mono_ns();
        let mode = self.mode;
        let encrypt = self.encrypt;
        let c = &mut self.clients[ci];
        let ip = c.peer.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        // the caps byte of an `a`, answered only by a daemon that encrypts
        // (one that does not answers as every daemon before encryption)
        let caps = if encrypt != auth::Encrypt::Off && ty == auth::req::HELLO { auth::parse_hello(payload) } else { None };
        match ty {
            auth::req::HELLO => match c.gate {
                // the Unix socket and auth = off: no token needed
                Gate::Open if !c.tcp || mode == Mode::Off => {
                    match caps {
                        Some(_) => auth::encode_challenge_caps(out, Mode::Off, None, 0),
                        None => auth::encode_challenge(out, Mode::Off, None),
                    }
                    Ok(true)
                }
                Gate::Pending => {
                    if !self.limiter.allowed(ip, now) {
                        c.close(now);
                        return Err(auth::err::RATE);
                    }
                    // no plaintext session: refused before any nonce
                    if encrypt == auth::Encrypt::Required && caps.is_none_or(|b| b & auth::caps::ENCRYPT == 0) {
                        c.close(now);
                        return Err(auth::err::ENCRYPT_REQUIRED);
                    }
                    let mut n = [0u8; auth::NONCE_LEN];
                    if auth::random(&mut n).is_err() {
                        c.close(now);
                        return Err("Sys");
                    }
                    c.gate = Gate::Challenged(n);
                    match caps {
                        Some(b) => {
                            #[cfg(feature = "encrypt")]
                            {
                                c.caps = Some((b, encrypt.caps()));
                            }
                            let _ = b;
                            auth::encode_challenge_caps(out, mode, Some(&n), encrypt.caps());
                        }
                        None => auth::encode_challenge(out, mode, Some(&n)),
                    }
                    Ok(true)
                }
                // a second challenge, or one after authenticating
                _ => {
                    c.close(now);
                    Err(auth::err::STATE)
                }
            },
            #[cfg(feature = "encrypt")]
            auth::req::KEY_EXCHANGE => self.key_exchange(ci, payload, out, now, ip),
            auth::req::RESPONSE => {
                // the plain response is no way around required encryption
                if encrypt == auth::Encrypt::Required {
                    c.close(now);
                    return Err(auth::err::ENCRYPT_REQUIRED);
                }
                let Gate::Challenged(nonce) = c.gate else {
                    c.close(now);
                    return Err(auth::err::STATE);
                };
                // one response per nonce
                c.gate = Gate::Pending;
                if !self.limiter.allowed(ip, now) {
                    c.close(now);
                    return Err(auth::err::RATE);
                }
                let parsed = auth::parse_response(payload).ok().map(|(n, t)| (n.to_string(), t.to_vec()));
                self.refresh_tokens();
                let ok = match (&parsed, &self.tokens) {
                    (Some((name, tag)), Some(t)) => t.check(name, &nonce, tag),
                    _ => false,
                };
                let c = &mut self.clients[ci];
                if ok {
                    let name = parsed.map(|p| p.0).unwrap_or_default();
                    self.limiter.success(ip);
                    c.gate = Gate::Open;
                    c.limit = MAX_REQ;
                    let at = proto::begin(out, auth::resp::OK);
                    out.extend_from_slice(name.as_bytes());
                    proto::end(out, at);
                    c.user = name;
                    return Ok(true);
                }
                c.close(now);
                let who = parsed.as_ref().map_or("(malformed response)".to_string(), |p| format!("as \"{}\"", auth::log_name(&p.0)));
                match self.limiter.fail(ip, now) {
                    auth::Fail::Log(n) => elog!("auth: failed attempt from {ip} {who} ({n} in the last 10 min)"),
                    auth::Fail::Blocked => elog!("auth: blocking {ip} for {} min after {} failed attempts", auth::BLOCK_NS / 60_000_000_000, auth::MAX_FAILS),
                    auth::Fail::Quiet => {}
                }
                Err(if parsed.is_none() { auth::err::CORRUPT } else { auth::err::FAILED })
            }
            _ if c.gate == Gate::Open => Ok(false),
            // any other request before authenticating
            _ => {
                c.close(now);
                Err(auth::err::REQUIRED)
            }
        }
    }

    /// `x`: the Noise handshake keyed by the client's token, in place of the
    /// HMAC response (docs/PROTOCOL.md, "Encryption"). On success the
    /// answer is `X` and the session starts after it.
    #[cfg(feature = "encrypt")]
    fn key_exchange(&mut self, ci: usize, payload: &[u8], out: &mut Vec<u8>, now: u64, ip: IpAddr) -> Result<bool, &'static str> {
        let c = &mut self.clients[ci];
        let Gate::Challenged(nonce) = c.gate else {
            c.close(now);
            return Err(auth::err::STATE);
        };
        // only after an `a` that asked for it, from a daemon that offers it
        let Some((ccaps, dcaps)) = c.caps.filter(|&(cc, dc)| cc & dc & auth::caps::ENCRYPT != 0) else {
            c.close(now);
            return Err(auth::err::STATE);
        };
        // one handshake per nonce
        c.gate = Gate::Pending;
        if !self.limiter.allowed(ip, now) {
            c.close(now);
            return Err(auth::err::RATE);
        }
        let parsed = auth::parse_key_exchange(payload).ok().map(|(n, m)| (n.to_string(), m.to_vec()));
        self.refresh_tokens();
        let secret = match (&parsed, &self.tokens) {
            (Some((name, _)), Some(t)) => t.find(name).copied(),
            _ => None,
        };
        let session = parsed.as_ref().and_then(|(name, msg)| {
            let mut challenge = Vec::with_capacity(2 + auth::NONCE_LEN);
            challenge.push(Mode::Required as u8);
            challenge.extend_from_slice(&nonce);
            challenge.push(dcaps);
            let prologue = auth::noise_prologue(ccaps, &challenge, name);
            // an unknown name costs the same handshake, keyed by a secret
            // nobody holds: drawn now, so nobody can key a first message
            // that passes with it (one that did would go on to the second
            // message, and take longer than a known name's wrong secret)
            let key = match secret {
                Some(k) => k,
                None => {
                    let mut k = [0u8; auth::SECRET_LEN];
                    auth::random(&mut k).ok()?;
                    k
                }
            };
            let r = bedside_client::secure::respond(&key, &prologue, msg);
            r.ok().filter(|_| secret.is_some())
        });
        let c = &mut self.clients[ci];
        if let (Some((msg2, ch)), Some((name, _))) = (session, &parsed) {
            self.limiter.success(ip);
            c.gate = Gate::Open;
            c.limit = MAX_REQ;
            let at = proto::begin(out, auth::resp::KEY_EXCHANGE);
            out.extend_from_slice(&msg2);
            proto::end(out, at);
            c.user = name.clone();
            c.sec_next = Some(ch);
            return Ok(true);
        }
        c.close(now);
        let who = parsed.as_ref().map_or("(malformed key exchange)".to_string(), |p| format!("as \"{}\" (encrypted)", auth::log_name(&p.0)));
        match self.limiter.fail(ip, now) {
            auth::Fail::Log(n) => elog!("auth: failed attempt from {ip} {who} ({n} in the last 10 min)"),
            auth::Fail::Blocked => elog!("auth: blocking {ip} for {} min after {} failed attempts", auth::BLOCK_NS / 60_000_000_000, auth::MAX_FAILS),
            auth::Fail::Quiet => {}
        }
        Err(if parsed.is_none() { auth::err::CORRUPT } else { auth::err::FAILED })
    }

    /// Answer one request into `out`; Err(name) becomes an 'E' frame.
    pub(super) fn handle(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        if self.gate(ci, ty, payload, out)? {
            return Ok(());
        }
        match ty {
            req::INFO => {
                let at = proto::begin(out, resp::INFO);
                out.extend_from_slice(&self.info);
                proto::end(out, at);
            }
            req::SUBSCRIBE => {
                // a flags byte (bedside after 0.3.0); older daemons ignore it
                let ms = payload.first().is_some_and(|f| f & proto::SUBSCRIBE_MS != 0);
                self.clients[ci].subscribed = true;
                self.clients[ci].live_ms = ms;
                self.write_directory(out);
                self.clients[ci].dir_gen = self.reg.generation;
                if self.sample.t != 0 {
                    self.write_live(out, ms);
                }
            }
            req::QUERY => {
                let mut r = Reader::new(payload);
                let (start, stop) = (r.i64le().map_err(|_| "Corrupt")?, r.i64le().map_err(|_| "Corrupt")?);
                let step = r.u32le().map_err(|_| "Corrupt")?.max(1);
                let n = r.u16le().map_err(|_| "Corrupt")?;
                // names are bytes on the wire: one that is not UTF-8 (or
                // holds a NUL) matches no series and is echoed back
                let mut raw = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    let len = r.u16le().map_err(|_| "Corrupt")? as usize;
                    raw.push(r.take(len).map_err(|_| "Corrupt")?);
                }
                check_query(start, stop, step, &raw)?;
                let names: Vec<&str> = raw.iter().map(|b| std::str::from_utf8(b).unwrap_or("\0")).collect();
                let res = self.db.query(&self.reg, &names, start, stop, step);
                proto::encode_result_compact(out, &res, Some(&raw));
            }
            req::JOBS => {
                let mut r = Reader::new(payload);
                let since = r.i64le().unwrap_or(0);
                let groups = r.byte().unwrap_or(0) & proto::JOBS_GROUPS != 0;
                let details = disclose(&self.cfg.agent_details, self.clients[ci].tcp);
                text_frame(&mut self.text_buf, out, resp::JOBS, |s| match &mut self.jobs {
                    Some(j) => {
                        let links = crate::links::agents_for_jobs(self.agents.as_mut(), j, sys::now(), details);
                        if groups {
                            j.write_groups_json(s, since, &links);
                        } else {
                            j.write_json_with_agents(s, since, &links);
                        }
                    }
                    None => s.push_str("{\"live\":[],\"done\":[]}"),
                });
            }
            req::JOB_SERIES => {
                let key = proto::read_str16(&mut Reader::new(payload)).map_err(|_| "Corrupt")?;
                let j = self.jobs.as_ref().ok_or("NoJobs")?;
                proto::encode_result_compact(out, &j.series(key), None);
            }
            req::PROCS => {
                let tcp = self.clients[ci].tcp;
                self.answer_procs(tcp, payload, out);
            }
            req::AGENTS => {
                let mut r = Reader::new(payload);
                let since = r.i64le().unwrap_or(0);
                let flags = r.byte().unwrap_or(0);
                let days = r.u16le().unwrap_or(0);
                let details = flags & proto::AGENTS_NO_DETAILS == 0 && disclose(&self.cfg.agent_details, self.clients[ci].tcp);
                let jlinks = crate::links::jobs_for_agents(self.jobs.as_ref());
                let a = self.agents.as_mut().ok_or("NoAgents")?;
                text_frame(&mut self.text_buf, out, resp::AGENTS, |s| a.write_json_with_jobs(s, sys::now(), since, details, &jlinks, flags, days));
            }
            req::SENSORS => {
                use std::fmt::Write as _;
                text_frame(&mut self.text_buf, out, resp::SENSORS, |s| {
                    let _ = write!(s, "t={}\n\n", self.sample.t);
                    self.col.sensor_list(&self.reg, &self.sample, s);
                });
            }
            req::LISTENING => {
                let tcp = self.clients[ci].tcp;
                let args = disclose(&self.cfg.proc_args, tcp);
                let names = proto::listening::decode_request(payload).map_err(|_| "Corrupt")?;
                // environments as command lines, but never over TCP
                let env_ok = args && !tcp;
                let got = self.listening.collect_with(args, if env_ok { &names } else { &[] });
                let mut l = got.map_err(|e| {
                    elog!("listening sockets: {e}");
                    "Sys"
                })?;
                if !names.is_empty() && !env_ok {
                    l.env = proto::listening::EnvStatus::Withheld;
                }
                fit_listening(&mut l, proto::MAX_FRAME as usize - 1);
                text_frame(&mut self.text_buf, out, resp::LISTENING, |s| proto::listening::write(s, &l));
            }
            req::RELOAD => {
                // changes what the daemon deletes: never from the network
                if self.clients[ci].tcp {
                    return Err("LocalOnly");
                }
                let m = self.reload().map_err(|e| {
                    elog!("reload failed, settings unchanged: {e}");
                    "ReloadFailed"
                })?;
                elog!("{m}");
                text_frame(&mut self.text_buf, out, resp::RELOADED, |s| s.push_str(&m));
            }
            req::ALERTS => {
                let a = self.alerts.as_ref().ok_or(proto::err::NO_ALERTS)?;
                text_frame(&mut self.text_buf, out, resp::ALERTS, |s| a.write_answer(s, sys::now()));
            }
            _ => return Err("UnknownRequest"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Put;
    use crate::daemon::conn::{AUTH_DEADLINE_NS, Client, MAX_CLIENTS, MAX_PENDING_PER_SOURCE, PREAUTH_REQ, add_client, add_peer, sweep_idle};
    use crate::daemon::tests::*;
    use crate::sys::AsRawFd;
    use std::io::{Read, Write};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// `p` scans on demand (rates on a later request), falls back to cpu for
    /// an unknown key, sends command lines only where proc_args allows; `n`
    /// answers the sensor list with a sample-time header.
    #[test]
    fn process_and_sensor_requests() {
        let (_root, mut cfg) = test_cfg("dpn");
        for (proc_args, tcp, want_args) in [("local", false, true), ("local", true, false), ("all", true, true), ("none", false, false)] {
            cfg.proc_args = proc_args.into();
            let mut d = test_daemon(&cfg);
            d.build_info();
            assert!(String::from_utf8_lossy(&d.info).contains("\nprocs=cpu,mem,disk,"));
            let mut c = attach(&mut d);
            d.clients[0].tcp = tcp;
            let mut b = Vec::new();
            let at = proto::begin(&mut b, req::PROCS);
            b.push(99); // unknown key
            b.u16le(0); // at least one row
            proto::end(&mut b, at);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!(ty, resp::PROCS);
            let (hdr, rows) = procs::parse(&body, 50);
            assert_eq!(hdr.sort, procs::Key::Cpu);
            assert_eq!(rows.len(), 1);
            assert_eq!(hdr.window, 0.0, "a cold start has no rates");
            assert!(hdr.interval == 2.0 || hdr.interval == 4.0, "interval= is sent");
            assert!(d.procs_until_ns > sys::mono_ns());
            // the own process (by memory, 500 rows) carries args or not
            let mut b = Vec::new();
            let at = proto::begin(&mut b, req::PROCS);
            b.push(procs::Key::Mem as u8);
            b.u16le(500);
            proto::end(&mut b, at);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (_, body) = read_answer(&mut d, &mut c);
            let (hdr, rows) = procs::parse(&body, 500);
            assert_eq!(hdr.sort, procs::Key::Mem);
            let me = rows.iter().find(|r| r.pid == std::process::id() as i32).expect("own process");
            assert_eq!(!me.args.is_empty(), want_args, "{proc_args} tcp={tcp}");
        }
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let mut b = Vec::new();
        let at = proto::begin(&mut b, req::SENSORS);
        proto::end(&mut b, at);
        c.write_all(&b).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!(ty, resp::SENSORS);
        assert!(body.starts_with(b"t=0\n\n"), "{:?}", String::from_utf8_lossy(&body));
        crate::sensors::parse(&body, 1000); // well-formed or empty
    }

    /// `t` lists a socket this process listens on, with this process; the
    /// command line only where proc_args allows; the info announces it.
    #[test]
    fn listening_request() {
        let (_root, mut cfg) = test_cfg("dlt");
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        for (proc_args, tcp, want_args) in [("local", false, true), ("local", true, false), ("all", true, true), ("none", false, false)] {
            cfg.proc_args = proc_args.into();
            let mut d = test_daemon(&cfg);
            d.build_info();
            assert!(String::from_utf8_lossy(&d.info).contains("\nlistening=1\n"));
            let mut c = attach(&mut d);
            d.clients[0].tcp = tcp;
            let mut b = Vec::new();
            proto::simple(&mut b, req::LISTENING);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!(ty, resp::LISTENING, "{}", String::from_utf8_lossy(&body));
            let ls = proto::listening::parse(&body).unwrap();
            let me = ls.listeners.iter().find(|r| r.port == port && r.pid == Some(std::process::id())).expect("our listener");
            assert_eq!(me.args.is_some(), want_args, "{proc_args} tcp={tcp}");
            assert!(!me.name.is_empty());
            assert_eq!((ls.env, me.env.as_ref()), (proto::listening::EnvStatus::NotAsked, None));
            // environment variables: as command lines, but never over TCP
            let mut b = Vec::new();
            proto::listening::encode_request(&mut b, &["PATH"]);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!(ty, resp::LISTENING, "{}", String::from_utf8_lossy(&body));
            let ls = proto::listening::parse(&body).unwrap();
            let me = ls.listeners.iter().find(|r| r.port == port && r.pid == Some(std::process::id())).expect("our listener");
            let want_env = want_args && !tcp;
            use proto::listening::EnvStatus;
            let want = if !want_env {
                EnvStatus::Withheld
            } else if cfg!(windows) {
                EnvStatus::Unsupported
            } else {
                EnvStatus::Sent
            };
            assert_eq!(ls.env, want, "{proc_args} tcp={tcp}");
            assert_eq!(me.env.is_some(), want == EnvStatus::Sent, "{proc_args} tcp={tcp}");
        }
        // a payload that does not decode
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let mut b = Vec::new();
        let at = proto::begin(&mut b, req::LISTENING);
        b.extend_from_slice(&[2, 0, 9]);
        proto::end(&mut b, at);
        c.write_all(&b).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!((ty, body.as_slice()), (resp::ERR, &b"Corrupt"[..]));
    }

    /// A list larger than a frame loses its last rows, counted in `more`.
    #[test]
    fn listening_answers_fit_in_a_frame() {
        use proto::listening::{Listener, Listening, Proto};
        let mut l = Listening::default();
        for port in 1..=100 {
            let mut r = Listener::new(Proto::Tcp, "127.0.0.1".parse().unwrap(), port);
            r.env = Some(vec![("A".into(), "x".repeat(1000))]);
            l.listeners.push(r);
        }
        let mut whole = String::new();
        proto::listening::write(&mut whole, &l);
        fit_listening(&mut l, whole.len() + 100);
        assert_eq!((l.listeners.len(), l.more), (100, 0), "fits: untouched");
        fit_listening(&mut l, whole.len() / 2);
        let mut s = String::new();
        proto::listening::write(&mut s, &l);
        assert!(s.len() <= whole.len() / 2 && l.listeners.len() >= 45, "{} rows, {} bytes", l.listeners.len(), s.len());
        assert_eq!(l.listeners.len() as u32 + l.more, 100);
    }

    /// Regression: a name that is not UTF-8 got `E:Corrupt` for the whole
    /// query instead of an empty series for that name.
    #[test]
    fn query_names_that_are_not_utf8_get_empty_series() {
        let (_root, cfg) = test_cfg("dqn");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let now = sys::now();
        let mut b = Vec::new();
        let at = proto::begin(&mut b, req::QUERY);
        b.i64le(now - 600);
        b.i64le(now);
        b.u32le(60);
        b.u16le(2);
        for nm in [&b"\xff\xfe"[..], &b"cpu\0x"[..]] {
            b.u16le(nm.len() as u16);
            b.extend_from_slice(nm);
        }
        proto::end(&mut b, at);
        c.write_all(&b).unwrap();
        d.read_client(0);
        assert!(!d.clients[0].dead);
        let mut buf = vec![0u8; 1 << 16];
        let n = c.read(&mut buf).unwrap();
        assert_eq!(buf[4], b'C', "{:?}", String::from_utf8_lossy(&buf[4..n.min(40)]));
        let body = &buf[5..n];
        let win = |pat: &[u8]| body.windows(pat.len()).any(|w| w == pat);
        assert!(win(b"\x02\x00\xff\xfe"), "raw name echoed");
        assert!(win(b"\x05\x00cpu\0x"));
    }

    /// A query is answered with `C`, holding the buckets an `R` of the same
    /// result would; the old query `q` is refused.
    #[test]
    fn query_answers_compact_and_q_is_gone() {
        let (_root, cfg) = test_cfg("dqc");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let now = sys::now();
        let ask = |d: &mut Daemon, c: &mut LocalStream, b: &[u8]| {
            c.write_all(b).unwrap();
            d.read_client(0);
            let mut buf = vec![0u8; 1 << 16];
            let n = c.read(&mut buf).unwrap();
            buf.truncate(n);
            buf
        };
        let mut b = Vec::new();
        proto::encode_query(&mut b, now - 600, now, 10, &["cpu", "nope"]);
        let got = ask(&mut d, &mut c, &b);
        assert_eq!(got[4], resp::COMPACT);
        let k = proto::decode_any(got[4], &got[5..]).unwrap();
        let mut rb = Vec::new();
        proto::encode_result(&mut rb, &d.db.query(&d.reg, &["cpu", "nope"], now - 600, now, 10));
        let r = proto::decode_result(&rb[5..]).unwrap();
        assert!(got.len() < rb.len());
        assert_eq!((r.nb, r.series.len()), (k.nb, k.series.len()));
        for (a, b) in r.series.iter().zip(&k.series) {
            assert_eq!((&a.name, a.scale), (&b.name, b.scale));
            assert!(a.b.iter().zip(&b.b).all(|(x, y)| (x.n, x.min, x.avg, x.max) == (y.n, y.min, y.avg, y.max)));
        }
        b[4] = b'q';
        let got = ask(&mut d, &mut c, &b);
        assert_eq!((got[4], &got[5..]), (resp::ERR, &b"UnknownRequest"[..]));
    }

    /// Regression: a query with start = i64::MIN, end = i64::MAX overflowed
    /// `stop - start` and killed the daemon.
    #[test]
    fn extreme_query_times_get_bad_range_not_a_panic() {
        let (_root, cfg) = test_cfg("dq");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        for (a, b, step) in [(i64::MIN, i64::MAX, 1), (i64::MIN, i64::MAX, u32::MAX), (i64::MIN, i64::MIN + 60, 1), (i64::MAX - 60, i64::MAX, 1)] {
            c.write_all(&query_frame(a, b, step, &["cpu"])).unwrap();
            d.read_client(0);
            assert!(!d.clients[0].dead);
            let mut buf = [0u8; 64];
            let n = c.read(&mut buf).unwrap();
            assert_eq!(&buf[4..n], b"EBadRange", "{a} {b} {step}");
        }
    }

    #[test]
    fn check_query_rejects_extreme_or_oversized_ranges() {
        let names = ["cpu", "mem.used"];
        assert!(check_query(1_800_000_000, 1_800_003_600, 1, &names).is_ok());
        assert_eq!(check_query(i64::MIN, i64::MAX, 1, &names), Err("BadRange"));
        assert_eq!(check_query(i64::MIN, 0, u32::MAX, &names), Err("BadRange"));
        assert_eq!(check_query(0, i64::MAX, u32::MAX, &names), Err("BadRange"));
        assert_eq!(check_query(5, 5, 1, &names), Err("BadRange"));
        assert_eq!(check_query(0, 200_001, 1, &names), Err("BadRange"));
        assert!(check_query(0, 200_000, 1, &names[..1]).is_ok());
        // the limit is on the rounded-up bucket count the answer holds
        assert!(check_query(0, 400_000, 2, &names[..1]).is_ok());
        assert_eq!(check_query(0, 400_001, 2, &names[..1]), Err("BadRange"));
        assert_eq!(crate::store::QueryResult::new(&["cpu"], 0, 400_001, 2, "raw").nb as u64, proto::MAX_BUCKETS + 1);
        let many = ["x"; 80];
        assert_eq!(check_query(0, 200_000, 1, &many), Err("TooLarge"));
        assert!(check_query(0, 3600, 1, &many).is_ok());
    }

    // ------------------------------------------------------------ auth

    const SECRET: auth::Secret = [0x5a; 32];

    /// A daemon with auth = `mode` and one token, "laptop".
    fn auth_daemon(tag: &str, mode: &str) -> (crate::store::TmpDir, Config) {
        let (root, mut cfg) = test_cfg(tag);
        cfg.tokens = root.0.join("tokens");
        cfg.auth = mode.into();
        auth::write_tokens(&cfg.tokens, &[auth::Token { name: "laptop".into(), secret: SECRET, extra: String::new() }]).unwrap();
        (root, cfg)
    }

    /// A client that came in over TCP from `ip` (a socket pair stands in).
    fn attach_tcp(d: &mut Daemon, ip: &str) -> (LocalStream, usize) {
        let (a, b) = LocalStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        let mut c = Client::new(proto::Stream::Local(b), true, sys::mono_ns());
        c.peer = Some(ip.parse().unwrap());
        c.admit(d.mode);
        d.clients.push(c);
        (a, d.clients.len() - 1)
    }

    /// Send `data` as client `i`, let the daemon answer, read one frame.
    fn roundtrip(d: &mut Daemon, i: usize, c: &mut LocalStream, data: &[u8]) -> (u8, Vec<u8>) {
        c.write_all(data).unwrap();
        d.read_client(i);
        read_answer_of(d, i, c)
    }

    fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        let at = proto::begin(&mut b, ty);
        b.extend_from_slice(payload);
        proto::end(&mut b, at);
        b
    }

    fn hello(d: &mut Daemon, i: usize, c: &mut LocalStream) -> (Mode, Option<auth::Nonce>) {
        let (ty, p) = roundtrip(d, i, c, &frame(auth::req::HELLO, b""));
        assert_eq!(ty, auth::resp::CHALLENGE, "{:?}", String::from_utf8_lossy(&p));
        auth::parse_challenge(&p).unwrap()
    }

    fn response(name: &str, tag: &[u8; 32]) -> Vec<u8> {
        let mut b = Vec::new();
        auth::encode_response(&mut b, name, tag);
        b
    }

    /// The client was told and is being closed: after its output it sees EOF.
    fn assert_closed(d: &mut Daemon, i: usize, c: &mut LocalStream) {
        assert!(d.clients[i].closing);
        d.clients[i].flush();
        c.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
        let mut buf = [0u8; 256];
        assert_eq!(c.read(&mut buf).unwrap(), 0, "EOF after the error frame");
    }

    #[cfg(feature = "net")]
    #[test]
    fn auth_handshake_serves_a_good_token_and_refuses_a_wrong_one() {
        let (_root, cfg) = auth_daemon("dauth", "required");
        let mut d = test_daemon(&cfg);
        assert_eq!(d.mode, Mode::Required);
        d.build_info();
        let info = String::from_utf8_lossy(&d.info).into_owned();
        assert!(info.contains("\nproto=3\n") && info.contains("\nauth=required\n"), "{info}");
        // the good secret
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.5");
        let (mode, nonce) = hello(&mut d, i, &mut c);
        assert_eq!(mode, Mode::Required);
        let nonce = nonce.unwrap();
        let good = auth::mac(&SECRET, &nonce);
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &good));
        assert_eq!((ty, p.as_slice()), (auth::resp::OK, &b"laptop"[..]));
        assert_eq!(d.clients[i].gate, Gate::Open);
        assert_eq!(d.clients[i].limit, MAX_REQ);
        let (ty, _) = roundtrip(&mut d, i, &mut c, &frame(req::INFO, b""));
        assert_eq!(ty, resp::INFO);
        // a second challenge on the same connection is refused
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::STATE.as_bytes()));
        assert_closed(&mut d, i, &mut c);

        // a wrong secret (another address, so no rate limit from before)
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.6");
        let (_, nonce) = hello(&mut d, i, &mut c);
        let mut wrong = SECRET;
        wrong[0] ^= 1;
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&wrong, &nonce.unwrap())));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
        assert_closed(&mut d, i, &mut c);
        // an unknown name, the right secret
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.7");
        let (_, nonce) = hello(&mut d, i, &mut c);
        let (ty, _) = roundtrip(&mut d, i, &mut c, &response("nobody", &auth::mac(&SECRET, &nonce.unwrap())));
        assert_eq!(ty, resp::ERR);

        // replay: the response that worked above, on a new connection
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.8");
        let (_, nonce2) = hello(&mut d, i, &mut c);
        assert_ne!(nonce2, nonce, "a fresh nonce per connection");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &good));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
        // ... and a response without a challenge, or a malformed one
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.9");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &good));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::STATE.as_bytes()));
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.10");
        hello(&mut d, i, &mut c);
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::RESPONSE, b"\x05\x00ab"));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::CORRUPT.as_bytes()));
    }

    #[cfg(feature = "net")]
    #[test]
    fn auth_failures_are_rate_limited_per_address() {
        let (_root, cfg) = auth_daemon("dauthrl", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
        let (_, n) = hello(&mut d, i, &mut c);
        roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&[1; 32], &n.unwrap())));
        // at once again from the same address: refused before any challenge
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::RATE.as_bytes()));
        assert_closed(&mut d, i, &mut c);
        // another address is not affected
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.21");
        let (_, n) = hello(&mut d, i, &mut c);
        let (ty, _) = roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&SECRET, &n.unwrap())));
        assert_eq!(ty, auth::resp::OK);
        // five failures block the address even for the right secret
        let ip: IpAddr = "100.64.0.22".parse().unwrap();
        let now = sys::mono_ns();
        for k in 0..auth::MAX_FAILS as u64 {
            d.limiter.fail(ip, now - (10 - k) * auth::RETRY_NS);
        }
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.22");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::RATE.as_bytes()));
    }

    /// A TCP client that sends `i` before authenticating gets
    /// `E AuthRequired` and the connection closes (no hang). `a` on the
    /// Unix socket or with auth off says no token is needed.
    #[cfg(feature = "net")]
    #[test]
    fn auth_unauthenticated_requests_and_modes() {
        let (_root, cfg) = auth_daemon("dauthold", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.30");
        // info and subscribe pipelined without a handshake
        let mut b = frame(req::INFO, b"");
        b.extend(frame(req::SUBSCRIBE, b""));
        let (ty, p) = roundtrip(&mut d, i, &mut c, &b);
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::REQUIRED.as_bytes()));
        assert!(!d.clients[i].subscribed);
        assert_closed(&mut d, i, &mut c);
        // before authenticating, a large frame drops the client (1 KiB cap)
        let (c2, i) = attach_tcp(&mut d, "100.64.0.31");
        (&c2).write_all(&((PREAUTH_REQ + 1) as u32).to_le_bytes()).unwrap();
        d.read_client(i);
        assert!(d.clients[i].dead);
        // the Unix socket needs no token
        let mut u = attach(&mut d);
        let ui = d.clients.len() - 1;
        assert_eq!(hello(&mut d, ui, &mut u), (Mode::Off, None));
        let (ty, _) = roundtrip(&mut d, ui, &mut u, &frame(req::INFO, b""));
        assert_eq!(ty, resp::INFO);

        let (_root3, cfg) = auth_daemon("dauthoff", "off");
        let mut d = test_daemon(&cfg);
        assert!(d.tokens.is_none());
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.34");
        assert_eq!(hello(&mut d, i, &mut c), (Mode::Off, None));
    }

    #[cfg(feature = "net")]
    #[test]
    fn auth_revoked_tokens_lose_their_connections() {
        let (_root, cfg) = auth_daemon("dauthrev", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.40");
        let (_, n) = hello(&mut d, i, &mut c);
        assert_eq!(roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&SECRET, &n.unwrap()))).0, auth::resp::OK);
        assert_eq!(d.clients[i].user, "laptop");
        auth::token_cmd(&cfg.tokens, &["revoke".into(), "laptop".into()]).unwrap();
        d.refresh_tokens();
        assert!(d.clients[i].dead, "the open connection is closed");
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.41");
        let (_, n) = hello(&mut d, i, &mut c);
        let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&SECRET, &n.unwrap())));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
    }

    /// Without the `net` feature there is no TCP API: whatever [api] says,
    /// nothing is authenticated and no tokens file is read (one that others
    /// can read does not stop the daemon).
    #[test]
    #[cfg(all(unix, not(feature = "net")))]
    fn auth_setup_without_net_is_off_and_reads_no_tokens() {
        let (root, mut cfg) = test_cfg("dauthnonet");
        cfg.tokens = root.0.join("tokens");
        auth::write_tokens(&cfg.tokens, &[auth::Token { name: "a".into(), secret: [1; 32], extra: String::new() }]).unwrap();
        std::fs::set_permissions(&cfg.tokens, std::fs::Permissions::from_mode(0o644)).unwrap();
        for (listen, mode) in [(vec![], ""), (vec!["0.0.0.0:47123".to_string()], ""), (vec!["127.0.0.1:0".to_string()], "required")] {
            cfg.listen = listen;
            cfg.auth = mode.into();
            let (m, t) = auth_setup(&cfg).unwrap();
            assert_eq!((m, t.is_none()), (Mode::Off, true));
        }
        assert!(Daemon::new(&cfg).is_ok());
    }

    #[test]
    #[cfg(all(unix, feature = "net"))]
    fn auth_setup_defaults_and_refusals() {
        let (root, mut cfg) = test_cfg("dauthset");
        cfg.tokens = root.0.join("tokens");
        cfg.listen = vec!["127.0.0.1:0".into()];
        // no tokens file, loopback only: off (with a warning)
        assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Off);
        // ... but reachable from the network: refused unless auth is off
        // on purpose
        for a in ["0.0.0.0:47123", "192.168.1.5:47123", "[::]:47123", ":47123", "nas.local:47123", "::1:1234", "[::1:1234]", "fe80::1"] {
            cfg.listen = vec!["127.0.0.1:0".into(), a.into()];
            let e = auth_setup(&cfg).unwrap_err();
            assert!(e.contains(a) && e.contains("auth = \"off\""), "{a}: {e}");
            cfg.auth = "off".into();
            assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Off, "{a}");
            cfg.auth = String::new();
        }
        for a in ["127.0.0.1:1", "[::1]:1", "localhost:1", "LOCALHOST:1", "127.1.2.3:1", "::1", "[::1]", "localhost", "127.0.0.1"] {
            cfg.listen = vec![a.into()];
            assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Off, "{a}");
        }
        cfg.listen = vec!["127.0.0.1:0".into()];
        cfg.auth = "required".into();
        assert!(auth_setup(&cfg).unwrap_err().contains("no tokens file"));
        cfg.auth = "optional".into();
        assert!(auth_setup(&cfg).unwrap_err().contains("\"required\" or \"off\""));
        // a tokens file makes required the default
        auth::write_tokens(&cfg.tokens, &[auth::Token { name: "a".into(), secret: SECRET, extra: String::new() }]).unwrap();
        cfg.auth = String::new();
        assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Required);
        // one that others can read stops the daemon from starting
        std::fs::set_permissions(&cfg.tokens, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(auth_setup(&cfg).unwrap_err().contains("readable by others"));
        assert!(Daemon::new(&cfg).is_err());
        cfg.auth = "off".into();
        assert_eq!(auth_setup(&cfg).unwrap().0, Mode::Off);
    }

    /// Regression: a host that connected in a loop and never authenticated
    /// evicted every other client's pending handshake (the oldest pending
    /// connection makes room), so over a link slower than its loop nobody
    /// could authenticate (measured: 0 of 10 with a 200 ms handshake against
    /// ~1000 connects/s). Now it only replaces its own connections.
    #[cfg(feature = "net")]
    #[test]
    fn one_source_cannot_push_other_handshakes_out() {
        let (_root, cfg) = auth_daemon("dauthflood", "required");
        let mut d = test_daemon(&cfg);
        let mode = d.mode;
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let (mut legit, b) = pair_stream();
        add_peer(&mut d.clients, b, true, ip("100.64.0.60"), mode, 1).unwrap();
        // an authenticated client that is idle
        let (_idle, b) = pair_stream();
        add_peer(&mut d.clients, b, true, ip("100.64.0.61"), mode, 2).unwrap();
        d.clients[1].gate = Gate::Open;
        for k in 0..500u64 {
            // the far ends close at once; the daemon's side stays pending
            let (_far, b) = pair_stream();
            add_peer(&mut d.clients, b, true, ip("100.64.0.66"), mode, 10 + k).unwrap();
            // a whole IPv6 /64 is one source
            let (_far, b) = pair_stream();
            add_peer(&mut d.clients, b, true, ip(&format!("fd7a:115c:a1e0:7::{k:x}")), mode, 10 + k).unwrap();
        }
        d.clients.retain(|c| !c.dead);
        let from = |s: &str| d.clients.iter().filter(|c| c.peer.map(auth::source_key) == ip(s).map(auth::source_key)).count();
        assert_eq!(from("100.64.0.66"), MAX_PENDING_PER_SOURCE);
        assert_eq!(from("fd7a:115c:a1e0:7::1"), MAX_PENDING_PER_SOURCE);
        assert!(d.clients[1].gate == Gate::Open && d.clients[1].born_ns == 2, "the authenticated client stays");
        // the first client still finishes its handshake
        assert_eq!(d.clients[0].born_ns, 1);
        let (_, n) = hello(&mut d, 0, &mut legit);
        let (ty, _) = roundtrip(&mut d, 0, &mut legit, &response("laptop", &auth::mac(&SECRET, &n.unwrap())));
        assert_eq!(ty, auth::resp::OK);
        // auth off, or the Unix socket: no pending clients, no per-source limit
        let mut clients = Vec::new();
        for k in 0..20 {
            let (_far, b) = pair_stream();
            add_peer(&mut clients, b, true, ip("100.64.0.66"), Mode::Off, k).unwrap();
        }
        assert_eq!(clients.len(), 20);
    }

    /// Regression (review of #109): with 57 authenticated subscribers, an
    /// older legitimate handshake and six pending connections from one
    /// attacker filled the 64 slots; the attacker's seventh was within its
    /// per-source quota, so the oldest pending connection, the legitimate
    /// one, made room. Now the attacker's own oldest does, and a newcomer
    /// from a third source takes room from the source holding the most.
    #[cfg(feature = "net")]
    #[test]
    fn a_full_table_takes_room_from_the_flooding_source_not_a_handshake() {
        let (_root, cfg) = auth_daemon("dauthfull", "required");
        let mut d = test_daemon(&cfg);
        let mode = d.mode;
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let key = |s: &str| ip(s).map(auth::source_key);
        let mut far = Vec::new();
        for k in 0..57u64 {
            let (a, b) = pair_stream();
            far.push(a);
            add_peer(&mut d.clients, b, true, ip(&format!("100.64.1.{k}")), mode, k).unwrap();
            let c = d.clients.last_mut().unwrap();
            c.gate = Gate::Open;
            c.subscribed = true;
        }
        let (mut legit, b) = pair_stream();
        add_peer(&mut d.clients, b, true, ip("100.64.0.60"), mode, 100).unwrap();
        for k in 0..7u64 {
            let (a, b) = pair_stream();
            far.push(a);
            add_peer(&mut d.clients, b, true, ip("100.64.0.66"), mode, 200 + k).unwrap();
            assert!(d.clients.len() <= MAX_CLIENTS);
        }
        let from = |d: &Daemon, s: &str| d.clients.iter().filter(|c| c.peer.map(auth::source_key) == key(s)).count();
        assert_eq!(d.clients.len(), MAX_CLIENTS);
        assert_eq!(from(&d, "100.64.0.60"), 1, "the legitimate handshake stays");
        assert_eq!(from(&d, "100.64.0.66"), 6);
        assert!(d.clients.iter().all(|c| c.born_ns != 200), "the attacker's oldest made room");
        // a newcomer from a third source: room comes from the attacker (6) not the legit client (1)
        let (_c, b) = pair_stream();
        add_peer(&mut d.clients, b, true, ip("100.64.0.70"), mode, 300).unwrap();
        assert_eq!((from(&d, "100.64.0.60"), from(&d, "100.64.0.66"), from(&d, "100.64.0.70")), (1, 5, 1));
        // and the legitimate client still finishes its handshake
        let i = d.clients.iter().position(|c| c.born_ns == 100).unwrap();
        let (_, n) = hello(&mut d, i, &mut legit);
        let (ty, _) = roundtrip(&mut d, i, &mut legit, &response("laptop", &auth::mac(&SECRET, &n.unwrap())));
        assert_eq!(ty, auth::resp::OK);
    }

    /// Regression (review of #109): a client being closed after an error
    /// frame had all its further input drained in one loop, so one that kept
    /// streaming held the daemon. The drain now takes a bounded turn, and
    /// the linger deadline ends the connection.
    #[cfg(feature = "net")]
    #[test]
    fn a_rejected_client_that_keeps_sending_does_not_hold_the_loop() {
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
        let (_root, cfg) = auth_daemon("dauthstream", "required");
        let mut d = test_daemon(&cfg);
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (srv, _) = l.accept().unwrap();
        srv.set_nonblocking(true).unwrap();
        // room for a few MiB of unread input, so one turn's bound shows
        #[cfg(unix)]
        let fd = {
            let fd = srv.as_raw_fd();
            let n: libc::c_int = 4 << 20;
            // SAFETY: fd is a valid socket; n is a c_int option value.
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVBUF,
                    (&n as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            fd
        };
        #[cfg(unix)]
        let unread = move || {
            let mut n: libc::c_int = 0;
            // SAFETY: FIONREAD writes a c_int.
            unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) };
            n as usize
        };
        let mut cl = Client::new(proto::Stream::Tcp(srv), true, sys::mono_ns());
        cl.peer = Some("100.64.0.80".parse().unwrap());
        cl.admit(d.mode);
        d.clients.push(cl);
        // a request before authenticating: E AuthRequired, then closing
        (&c).write_all(&frame(req::INFO, b"")).unwrap();
        for _ in 0..200 {
            d.read_client(0);
            if d.clients[0].closing {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(d.clients[0].closing);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let s1 = stop.clone();
        let w = c.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            let junk = vec![0x41u8; 1 << 16];
            let t = std::time::Instant::now();
            while !s1.load(Relaxed) && t.elapsed().as_secs() < 3 {
                if (&w).write_all(&junk).is_err() {
                    break;
                }
            }
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        // one turn reads at most READS_PER_TURN x 16 KiB of what is waiting
        #[cfg(unix)]
        {
            let before = unread();
            d.read_client(0);
            let after = unread();
            if before > 2 << 20 {
                assert!(after > 0, "one turn drained all {before} bytes waiting");
            }
        }
        let t0 = std::time::Instant::now();
        let (mut turns, mut longest) = (0, std::time::Duration::ZERO);
        while t0.elapsed().as_millis() < 500 && !d.clients[0].dead {
            let t = std::time::Instant::now();
            d.read_client(0);
            longest = longest.max(t.elapsed());
            turns += 1;
        }
        // past the linger deadline the sweep ends it
        let at = d.clients[0].close_at_ns;
        sweep_idle(&mut d.clients, at);
        assert!(d.clients[0].dead);
        stop.store(true, Relaxed);
        d.clients.clear();
        drop(c);
        writer.join().unwrap();
        assert!(turns > 10 && longest.as_millis() < 200, "{turns} turns, the longest {longest:?}");
    }

    /// A handshake that never finishes does not hold a slot.
    #[cfg(feature = "net")]
    #[test]
    fn auth_pending_clients_time_out_and_are_evicted_first() {
        let (_root, cfg) = auth_daemon("dauthto", "required");
        let mut d = test_daemon(&cfg);
        let (_c, i) = attach_tcp(&mut d, "100.64.0.50");
        let born = d.clients[i].born_ns;
        sweep_idle(&mut d.clients, born + AUTH_DEADLINE_NS - 1);
        assert!(!d.clients[i].dead);
        sweep_idle(&mut d.clients, born + AUTH_DEADLINE_NS);
        assert!(d.clients[i].dead);
        // eviction prefers a pending client over an older authenticated one
        let mut clients = Vec::new();
        let mut peers = Vec::new();
        for k in 0..MAX_CLIENTS {
            let (a, b) = pair_stream();
            peers.push(a);
            add_client(&mut clients, b, true, 1000 + k as u64).unwrap();
        }
        clients[MAX_CLIENTS - 1].gate = Gate::Pending;
        let pend_fd = clients[MAX_CLIENTS - 1].stream.as_raw_fd();
        let (a, b) = pair_stream();
        peers.push(a);
        add_client(&mut clients, b, true, 9000).unwrap();
        assert!(clients.iter().all(|c| c.stream.as_raw_fd() != pend_fd || c.active_ns == 9000));
    }

    // ------------------------------------------------------ encryption

    /// `[api] encrypt` needs auth and the feature; off is always fine.
    #[test]
    #[cfg(feature = "net")]
    fn encrypt_setup_needs_auth_and_the_feature() {
        let (_root, mut cfg) = test_cfg("dencset");
        assert_eq!(encrypt_setup(&cfg, Mode::Off), Ok(auth::Encrypt::Off));
        for e in [auth::Encrypt::On, auth::Encrypt::Required] {
            cfg.encrypt = e;
            if cfg!(feature = "encrypt") {
                assert!(encrypt_setup(&cfg, Mode::Off).unwrap_err().contains("needs auth = \"required\""));
                assert_eq!(encrypt_setup(&cfg, Mode::Required), Ok(e));
            } else {
                assert!(encrypt_setup(&cfg, Mode::Required).unwrap_err().contains("without the encrypt feature"));
            }
        }
        // a daemon that would serve plain TCP against its config does not start
        let (_root, mut cfg) = auth_daemon("dencset2", "off");
        cfg.encrypt = auth::Encrypt::Required;
        assert!(Daemon::new(&cfg).is_err());
    }

    /// A daemon with encryption on answers an `a` without caps (every
    /// client before encryption) exactly as before, byte for byte.
    #[cfg(feature = "encrypt")]
    #[test]
    fn an_old_hello_gets_the_old_challenge() {
        for (enc, tag) in [(auth::Encrypt::Off, "dencold0"), (auth::Encrypt::On, "dencold1")] {
            let (_root, mut cfg) = auth_daemon(tag, "required");
            cfg.encrypt = enc;
            let mut d = test_daemon(&cfg);
            let (mut c, i) = attach_tcp(&mut d, "100.64.1.1");
            let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
            assert_eq!((ty, p.len()), (auth::resp::CHALLENGE, 1 + auth::NONCE_LEN));
            // and with encryption off, an `a` that asks is answered as before too
            let (mut c, i) = attach_tcp(&mut d, "100.64.1.2");
            let (_, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, &[auth::caps::ENCRYPT]));
            assert_eq!(p.len(), 1 + auth::NONCE_LEN + usize::from(enc != auth::Encrypt::Off), "{enc:?}");
        }
    }

    #[cfg(feature = "encrypt")]
    mod encrypted {
        use super::*;
        use bedside_client::auth::{Encrypt, Handshake, Key};
        use bedside_client::secure::{Channel, Initiator};
        use bedside_client::{AuthError, Conn, ConnError};

        fn daemon(tag: &str, enc: Encrypt) -> (crate::store::TmpDir, Config) {
            let (root, mut cfg) = auth_daemon(tag, "required");
            cfg.encrypt = enc;
            (root, cfg)
        }

        fn key() -> Key {
            Key { name: "laptop".into(), secret: SECRET }
        }

        /// Run `client` on a thread, on a socket pair the daemon serves as
        /// a TCP client from `ip`, polling the daemon until it returns.
        fn with_client<T: Send + 'static>(d: &mut Daemon, ip: &str, client: impl FnOnce(Conn) -> T + Send + 'static) -> T {
            let (a, i) = attach_tcp(d, ip);
            let t = std::thread::spawn(move || client(Conn::new(proto::Stream::Local(a))));
            let t0 = std::time::Instant::now();
            while !t.is_finished() {
                if i < d.clients.len() && !d.clients[i].dead {
                    d.read_client(i);
                    d.clients[i].flush();
                    d.answer(i);
                }
                std::thread::sleep(std::time::Duration::from_micros(300));
                assert!(t0.elapsed().as_secs() < 30, "client stuck");
            }
            t.join().unwrap()
        }

        /// The handshake with `enc` and then, on success, the info asked
        /// 2000 times at once (megabytes: many records, sealed a piece at a
        /// time) and a history query; whether it was encrypted.
        fn session(d: &mut Daemon, ip: &str, hs: Handshake) -> Result<bool, ConnError> {
            with_client(d, ip, move |cn| {
                let t = Some(std::time::Duration::from_secs(10));
                let mut cn = bedside_client::auth::run(cn, hs, t)?;
                let mut b = Vec::new();
                for _ in 0..2000 {
                    proto::simple(&mut b, req::INFO);
                }
                cn.send(&b)?;
                for _ in 0..2000 {
                    let info = cn.await_frame(resp::INFO, t)?;
                    assert!(
                        info.starts_with(b"host=") || info.windows(6).any(|w| w == b"proto="),
                        "{:?}",
                        String::from_utf8_lossy(&info[..info.len().min(40)])
                    );
                }
                let now = sys::now();
                b.clear();
                proto::encode_query(&mut b, now - 3600, now, 1, &["cpu"]);
                cn.send(&b)?;
                cn.await_any(&[resp::RESULT, resp::COMPACT], t)?;
                Ok(cn.is_encrypted())
            })
        }

        fn new_client(enc: Encrypt) -> Handshake {
            Handshake::with_key(Some(key())).with_encrypt(enc)
        }

        /// What a client of bedside-client 0.3.0 (or bedside before the
        /// encrypt feature) sends: an `a` without caps, then `h`.
        fn old_client() -> Handshake {
            Handshake::with_key(Some(key()))
        }

        /// Every pairing of old and new clients and daemons, and the three
        /// settings on each side.
        #[test]
        fn interop_old_and_new_clients_and_daemons() {
            use Encrypt::*;
            for (k, denc) in [Off, On, Required].into_iter().enumerate() {
                let (_root, cfg) = daemon(&format!("denc{k}"), denc);
                let mut d = test_daemon(&cfg);
                d.build_info();
                // an old client: plain unless the daemon requires encryption
                let r = session(&mut d, &format!("100.64.2.{k}"), old_client());
                match denc {
                    Required => assert!(matches!(r, Err(ConnError::Auth(AuthError::EncryptRequired))), "{r:?}"),
                    _ => assert!(!r.unwrap()),
                }
                for (j, cenc) in [Off, On, Required].into_iter().enumerate() {
                    let ip = format!("100.64.{}.{}", 3 + k, j);
                    let r = session(&mut d, &ip, new_client(cenc));
                    match (cenc, denc) {
                        (Off, Required) => assert!(matches!(r, Err(ConnError::Auth(AuthError::EncryptRequired))), "{r:?}"),
                        (Required, Off) => assert!(matches!(r, Err(ConnError::Auth(AuthError::NotEncrypted))), "{r:?}"),
                        (Off, _) | (_, Off) => assert!(!r.unwrap(), "{cenc:?} {denc:?}"),
                        _ => assert!(r.unwrap(), "{cenc:?} {denc:?}"),
                    }
                }
            }
            // a new client against a daemon that knows no caps (an old one,
            // or one built without the feature): its `A` has none, which
            // is what a daemon with encrypt = "off" sends (checked above)
        }

        /// A wrong secret or unknown name fails the encrypted handshake as
        /// the plain one does; the client tells an impostor daemon apart.
        #[test]
        fn wrong_keys_are_refused_both_ways() {
            let (_root, cfg) = daemon("dencwrong", Encrypt::On);
            let mut d = test_daemon(&cfg);
            let mut wrong = key();
            wrong.secret[5] ^= 1;
            let r = session(&mut d, "100.64.9.1", Handshake::with_key(Some(wrong)).with_encrypt(Encrypt::On));
            assert!(matches!(r, Err(ConnError::Auth(AuthError::Rejected))), "{r:?}");
            let r = session(&mut d, "100.64.9.2", Handshake::with_key(Some(Key { name: "nobody".into(), secret: SECRET })).with_encrypt(Encrypt::On));
            assert!(matches!(r, Err(ConnError::Auth(AuthError::Rejected))), "{r:?}");
        }

        /// Send `a` with caps, answer with `x`: the session's channel and
        /// the `A` payload. `ccaps` is the caps byte the client puts in
        /// its prologue (an attacker's change shows as a mismatch).
        fn manual(d: &mut Daemon, i: usize, c: &mut LocalStream, ccaps: u8, edit_a: impl Fn(&mut Vec<u8>)) -> Result<Channel, Vec<u8>> {
            let (ty, mut a) = roundtrip(d, i, c, &frame(auth::req::HELLO, &[auth::caps::ENCRYPT]));
            assert_eq!(ty, auth::resp::CHALLENGE);
            edit_a(&mut a);
            let p = auth::noise_prologue(ccaps, &a, "laptop");
            let (init, m1) = Initiator::start(&SECRET, &p).unwrap();
            let mut b = Vec::new();
            auth::encode_key_exchange(&mut b, "laptop", &m1);
            let (ty, m2) = roundtrip(d, i, c, &b);
            if ty != auth::resp::KEY_EXCHANGE {
                return Err(m2);
            }
            Ok(init.finish(&m2).unwrap())
        }

        /// One frame from an encrypted daemon.
        fn read_sealed(d: &mut Daemon, i: usize, c: &mut LocalStream, ch: &mut Channel) -> (u8, Vec<u8>) {
            c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
            let mut plain = Vec::new();
            let mut buf = vec![0u8; 1 << 16];
            for _ in 0..500 {
                d.clients[i].flush();
                if let Ok(n) = c.read(&mut buf) {
                    ch.push(&buf[..n]);
                    ch.open(&mut plain, usize::MAX).unwrap();
                }
                if let Ok(Some(n)) = proto::frame_size(&plain, proto::MAX_FRAME as usize) {
                    return (plain[4], plain[5..n].to_vec());
                }
            }
            panic!("no answer");
        }

        /// After `X` nothing goes in the clear; a changed, replayed or
        /// dropped record ends the connection; a plain frame on an
        /// encrypted connection too.
        #[test]
        fn records_are_checked() {
            let (_root, cfg) = daemon("dencrec", Encrypt::Required);
            let mut d = test_daemon(&cfg);
            d.build_info();
            let info = frame(req::INFO, b"");
            for case in 0..5 {
                let (mut c, i) = attach_tcp(&mut d, &format!("100.64.10.{case}"));
                let mut ch = manual(&mut d, i, &mut c, auth::caps::ENCRYPT, |_| {}).unwrap();
                assert!(d.clients[i].encrypted() && d.clients[i].gate == Gate::Open && d.clients[i].user == "laptop");
                let mut rec = Vec::new();
                ch.seal(&info, &mut rec).unwrap();
                c.write_all(&rec).unwrap();
                d.read_client(i);
                let (ty, body) = read_sealed(&mut d, i, &mut c, &mut ch);
                assert_eq!(ty, resp::INFO);
                assert_eq!(body, d.info);
                let mut next = Vec::new();
                ch.seal(&info, &mut next).unwrap();
                let bad = match case {
                    0 => {
                        let mut b = next.clone();
                        let n = b.len();
                        b[n - 3] ^= 1; // the tag
                        b
                    }
                    1 => {
                        let mut b = next.clone();
                        b[4] ^= 0x80; // the ciphertext
                        b
                    }
                    2 => rec.clone(), // replayed
                    3 => {
                        let mut later = Vec::new(); // one dropped
                        ch.seal(&info, &mut later).unwrap();
                        later
                    }
                    _ => info.clone(), // a frame in the clear
                };
                c.write_all(&bad).unwrap();
                d.read_client(i);
                assert!(d.clients[i].dead, "case {case}");
            }
        }

        /// No way to a session in the clear, or to one whose negotiation an
        /// attacker changed, when the daemon requires encryption.
        #[test]
        fn downgrades_are_refused() {
            let (_root, cfg) = daemon("dencdown", Encrypt::Required);
            let mut d = test_daemon(&cfg);
            // the caps stripped from `a`: refused before a challenge
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.1");
            let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
            assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::ENCRYPT_REQUIRED.as_bytes()));
            assert_closed(&mut d, i, &mut c);
            // caps sent, then the plain HMAC response
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.2");
            let (_, a) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, &[auth::caps::ENCRYPT]));
            let ch = auth::parse_challenge_full(&a).unwrap();
            assert!(ch.offers_encryption() && ch.requires_encryption());
            let (ty, p) = roundtrip(&mut d, i, &mut c, &response("laptop", &auth::mac(&SECRET, &ch.nonce.unwrap())));
            assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::ENCRYPT_REQUIRED.as_bytes()));
            // the daemon's caps changed on the way (the client would think
            // encryption optional): the prologues differ, the handshake fails
            d.limiter = auth::Limiter::default();
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.3");
            let r = manual(&mut d, i, &mut c, auth::caps::ENCRYPT, |a| *a.last_mut().unwrap() = auth::caps::ENCRYPT);
            assert_eq!(r.unwrap_err(), auth::err::FAILED.as_bytes());
            // the client's caps changed on the way
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.4");
            let r = manual(&mut d, i, &mut c, 0x81, |_| {});
            assert_eq!(r.unwrap_err(), auth::err::FAILED.as_bytes());
            // `x` without having asked in `a`
            let (_root, cfg) = daemon("dencdown2", Encrypt::On);
            let mut d = test_daemon(&cfg);
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.5");
            let (_, a) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, b""));
            let (_, m1) = Initiator::start(&SECRET, &auth::noise_prologue(0, &a, "laptop")).unwrap();
            let mut b = Vec::new();
            auth::encode_key_exchange(&mut b, "laptop", &m1);
            let (ty, p) = roundtrip(&mut d, i, &mut c, &b);
            assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::STATE.as_bytes()));
            // a recorded `x` replayed on another connection (another nonce)
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.6");
            let (_, a) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, &[auth::caps::ENCRYPT]));
            let (_, m1) = Initiator::start(&SECRET, &auth::noise_prologue(1, &a, "laptop")).unwrap();
            let mut x = Vec::new();
            auth::encode_key_exchange(&mut x, "laptop", &m1);
            let (ty, _) = roundtrip(&mut d, i, &mut c, &x);
            assert_eq!(ty, auth::resp::KEY_EXCHANGE);
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.7");
            roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, &[auth::caps::ENCRYPT]));
            let (ty, p) = roundtrip(&mut d, i, &mut c, &x);
            assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
            // a malformed `x`
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.8");
            roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, &[auth::caps::ENCRYPT]));
            let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::KEY_EXCHANGE, b"\x06\x00laptop\x01\x02"));
            assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::CORRUPT.as_bytes()));
        }

        /// The live stream and pipelined requests sent with the `x` (before
        /// the `X` came back) still work: the bytes after `x` are records.
        #[test]
        fn requests_pipelined_after_the_key_exchange_are_records() {
            let (_root, cfg) = daemon("dencpipe", Encrypt::On);
            let mut d = test_daemon(&cfg);
            d.build_info();
            let (mut c, i) = attach_tcp(&mut d, "100.64.12.1");
            let (_, a) = roundtrip(&mut d, i, &mut c, &frame(auth::req::HELLO, &[auth::caps::ENCRYPT]));
            let (init, m1) = Initiator::start(&SECRET, &auth::noise_prologue(1, &a, "laptop")).unwrap();
            let mut b = Vec::new();
            auth::encode_key_exchange(&mut b, "laptop", &m1);
            c.write_all(&b).unwrap();
            d.read_client(i);
            let (ty, m2) = read_answer_of(&mut d, i, &mut c);
            assert_eq!(ty, auth::resp::KEY_EXCHANGE);
            let mut ch = init.finish(&m2).unwrap();
            // subscribe, and a request; the daemon has a sample to send
            let mut reqs = frame(req::SUBSCRIBE, b"");
            reqs.extend(frame(req::INFO, b""));
            let mut rec = Vec::new();
            ch.seal(&reqs, &mut rec).unwrap();
            // in two writes cut inside a record
            c.write_all(&rec[..7]).unwrap();
            d.read_client(i);
            c.write_all(&rec[7..]).unwrap();
            d.read_client(i);
            let (ty, _) = read_sealed(&mut d, i, &mut c, &mut ch);
            assert_eq!(ty, resp::DIRECTORY);
            assert!(d.clients[i].subscribed);
        }
    }
}

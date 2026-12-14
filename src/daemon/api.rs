//! The requests: the authentication gate and the answer to each request
//! type.
use super::Daemon;
use super::conn::Gate;
use super::events::{Queue, View};
use crate::auth::{self, Mode};
use crate::config::Config;
use crate::proto::{self, check_query, req, resp};
use crate::{elog, procs, sys};
use std::net::{IpAddr, Ipv4Addr};

/// What the `[api]` disclosure settings (`proc_args`, `proc_env`,
/// `agent_details`) know of a connection: from the session it actually
/// negotiated, not from the config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Session {
    /// the local socket or named pipe (the CLI, the TUI, `connect --stdio`)
    pub(super) local: bool,
    /// TCP, authenticated with a token, over the encrypted session the
    /// token sets up (false: `auth = "off"`)
    pub(super) authenticated: bool,
}

/// Whether a disclosure setting gives the session `s` its details:
/// "auto" (the default) to local clients and to authenticated TCP clients
/// (whose sessions are encrypted); "local" to local clients; "all" to everyone; "none" to no
/// one. `env` (`proc_env`): "all" still keeps environment variables from
/// a client that has not authenticated, as they hold secrets more often
/// than command lines do. An unknown value (the config refuses them) is
/// "auto".
pub(super) fn disclose(setting: &str, s: Session, env: bool) -> bool {
    let Session { local, authenticated } = s;
    match setting {
        "all" => local || authenticated || !env,
        "none" => false,
        "local" => local,
        _ => local || authenticated,
    }
}

/// Whether the info carries `machine_id` to the session `s`: the local
/// socket or pipe and every TCP client that authenticated with a token;
/// not a TCP client of a daemon with auth off. It names
/// the machine, not a person, so it needs no `[api]` setting of its own
/// (what [`disclose`] gives under "all", with `env`); with auth off anyone
/// who can reach the port could read it.
fn send_machine_id(s: Session) -> bool {
    s.local || s.authenticated
}

/// A request that takes no payload: one with a payload is malformed.
fn no_payload(payload: &[u8]) -> Result<(), &'static str> {
    if payload.is_empty() { Ok(()) } else { Err("Corrupt") }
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
    /// A pid list answers only those processes; Err: the request is
    /// malformed or the list too long.
    fn answer_procs(&mut self, session: Session, payload: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        let (kraw, n, pids) = proto::procs::decode_request(payload).map_err(|_| "Corrupt")?;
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
            self.procs.scan_with_gpu(now, self.cpu_watts(), self.col.nvml());
        } else if self.procs.due(now, 0) {
            // a request before the next tick: fresh rates
            let mean = self.procs_w.take(self.cpu_watts());
            self.procs.scan_with_gpu(now, mean, self.col.nvml());
        }
        self.procs_until_ns = sys::mono_ns() + 10_000_000_000;
        let args = disclose(&self.cfg.proc_args, session, false);
        text_frame(&mut self.text_buf, out, resp::PROCS, |s| self.procs.write_pids(s, procs::Opts { key, n: (n as usize).max(1), args }, &pids));
        Ok(())
    }

    /// The handshake (`a`, `x`), and the gate in front of every other
    /// request: the hello first, from every client (one of another
    /// protocol version is told which side to upgrade), then a TCP client
    /// of a daemon that requires a token authenticates. Ok(true): `ty` was
    /// handled here.
    fn gate(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<bool, &'static str> {
        let now = sys::mono_ns();
        let mode = self.mode;
        let c = &mut self.clients[ci];
        let ip = c.peer.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        match (ty, c.gate) {
            (_, Gate::Open) if ty != auth::req::HELLO => Ok(false),
            (auth::req::HELLO, Gate::Hello) => {
                // a client of another protocol, or a request before the
                // hello (a client before protocol 4 sends `i` or `s` first)
                if let Some(e) = auth::version_error(auth::hello_version(payload)) {
                    c.close(now);
                    return Err(e);
                }
                if payload.len() != 4 {
                    c.close(now);
                    return Err(auth::err::CORRUPT);
                }
                // the local socket, a child stream and auth = off: no token
                if !c.tcp || mode == Mode::Off {
                    c.open();
                    auth::challenge_frame(out, Mode::Off, None);
                    return Ok(true);
                }
                if !self.limiter.allowed(ip, now) {
                    c.close(now);
                    return Err(auth::err::RATE);
                }
                let mut n = [0u8; auth::NONCE_LEN];
                if auth::random(&mut n).is_err() {
                    c.close(now);
                    return Err("Sys");
                }
                c.gate = Gate::Challenged(n);
                auth::challenge_frame(out, mode, Some(&n));
                Ok(true)
            }
            (_, Gate::Hello) => {
                c.close(now);
                Err(auth::err::CLIENT_TOO_OLD)
            }
            #[cfg(feature = "net")]
            (auth::req::KEY_EXCHANGE, Gate::Challenged(nonce)) => self.key_exchange(ci, nonce, payload, out, now, ip),
            // a second hello, or a request before authenticating
            (auth::req::HELLO, _) => {
                c.close(now);
                Err(auth::err::STATE)
            }
            _ => {
                c.close(now);
                Err(auth::err::REQUIRED)
            }
        }
    }

    /// `x`: the Noise handshake keyed by the client's token, bound to the
    /// hello and to the challenge with `nonce` (docs/PROTOCOL.md,
    /// "Encryption"). On success the answer is `X` and the encrypted
    /// session starts after it.
    #[cfg(feature = "net")]
    fn key_exchange(&mut self, ci: usize, nonce: auth::Nonce, payload: &[u8], out: &mut Vec<u8>, now: u64, ip: IpAddr) -> Result<bool, &'static str> {
        // one handshake per nonce: a failure closes the connection
        if !self.limiter.allowed(ip, now) {
            self.clients[ci].close(now);
            return Err(auth::err::RATE);
        }
        let parsed = auth::parse_key_exchange(payload).ok().map(|(n, m)| (n.to_string(), m.to_vec()));
        self.refresh_tokens();
        let secret = match (&parsed, &self.tokens) {
            (Some((name, _)), Some(t)) => t.find(name).copied(),
            _ => None,
        };
        let session = parsed.as_ref().and_then(|(name, msg)| {
            // the hello and challenge as sent (the hello was checked to be
            // exactly this version)
            let mut challenge = Vec::with_capacity(5 + 5 + auth::NONCE_LEN);
            auth::challenge_frame(&mut challenge, Mode::Required, Some(&nonce));
            let prologue = auth::noise_prologue(&proto::VERSION.to_le_bytes(), &challenge[5..], name);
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
            c.open();
            let at = proto::begin(out, auth::resp::KEY_EXCHANGE);
            out.extend_from_slice(&msg2);
            proto::end(out, at);
            c.user = name.clone();
            c.sec_next = Some(ch);
            return Ok(true);
        }
        c.close(now);
        let who = parsed.as_ref().map_or("(malformed key exchange)".to_string(), |p| format!("as \"{}\"", auth::log_name(&p.0)));
        match self.limiter.fail(ip, now) {
            auth::Fail::Log(n) => elog!("auth: failed attempt from {ip} {who} ({n} in the last 10 min)"),
            auth::Fail::Blocked => elog!("auth: blocking {ip} for {} min after {} failed attempts", auth::BLOCK_NS / 60_000_000_000, auth::MAX_FAILS),
            auth::Fail::Quiet => {}
        }
        Err(if parsed.is_none() { auth::err::CORRUPT } else { auth::err::FAILED })
    }

    /// What changed since `cursor` (`y`), and a new cursor.
    pub(super) fn changes_since(&mut self, cursor: &proto::changes::Cursor) -> proto::changes::Changes {
        use proto::changes::{Changes, Span};
        let now = sys::now();
        let mut j = self.changes.borrow_mut();
        let since = j.since(cursor);
        let mut c = Changes::default();
        c.t = now;
        c.cursor = j.cursor();
        c.full = since.is_none();
        drop(j);
        c.history_oldest = self.db.oldest_held();
        let first = c.history_oldest.iter().flatten().min().copied();
        // a full answer: everything kept; else the earliest change, when
        // anything is kept at all
        let from = |i: usize, oldest: Option<i64>| match since {
            Some(f) => oldest.map(|_| f[i]),
            None => oldest,
        };
        c.history_from = from(0, first);
        if let Some(a) = &self.agents {
            let o = a.oldest(now);
            c.agents = Some(Span::new(from(1, o), o));
        }
        if let Some(jt) = &self.jobs {
            let o = jt.oldest();
            c.jobs = Some(Span::new(from(2, o), o));
        }
        c
    }

    /// Answer one request into `out`; Err(name) becomes an 'E' frame.
    pub(super) fn handle(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        if self.gate(ci, ty, payload, out)? {
            return Ok(());
        }
        match ty {
            req::INFO => {
                no_payload(payload)?;
                let at = proto::begin(out, resp::INFO);
                out.extend_from_slice(&self.info);
                if let Some(id) = &self.machine_id
                    && send_machine_id(self.clients[ci].session())
                {
                    out.extend_from_slice(b"machine_id=");
                    out.extend_from_slice(id.as_bytes());
                    out.push(b'\n');
                }
                proto::end(out, at);
            }
            req::SUBSCRIBE => {
                let sub = proto::Subscribe::decode(payload).map_err(|_| "Corrupt")?;
                self.clients[ci].subscribed = true;
                if sub.events() {
                    let s = self.clients[ci].session();
                    let view = View { details: disclose(&self.cfg.agent_details, s, false), args: disclose(&self.cfg.proc_args, s, false) };
                    self.clients[ci].events.get_or_insert_with(|| Box::new(Queue::new(view)));
                    self.start_feed();
                } else {
                    self.clients[ci].events = None;
                }
                self.write_directory(out);
                self.clients[ci].dir_gen = self.reg.generation;
                if self.sample.t != 0 {
                    self.write_live(out);
                }
            }
            req::QUERY => {
                let q = proto::decode_query(payload).map_err(|_| "Corrupt")?;
                let (start, stop, step) = (q.start, q.stop, q.step.max(1));
                check_query(start, stop, step, &q.names).map_err(proto::QueryError::name)?;
                // names are bytes on the wire: one that is not UTF-8 (or
                // holds a NUL) matches no series and is echoed back
                let raw = q.names;
                let names: Vec<&str> = raw.iter().map(|b| std::str::from_utf8(b).unwrap_or("\0")).collect();
                let res = self.db.query(&self.reg, &names, start, stop, step);
                proto::history_frame(out, &res, Some(&raw)).map_err(|_| proto::err::TOO_LARGE)?;
            }
            req::JOBS => {
                let (since, flags) = proto::decode_jobs(payload).map_err(|_| "Corrupt")?;
                let groups = flags & proto::JOBS_GROUPS != 0;
                let details = disclose(&self.cfg.agent_details, self.clients[ci].session(), false);
                text_frame(&mut self.text_buf, out, resp::JOBS, |s| match &mut self.jobs {
                    Some(j) => {
                        let links = crate::links::agents_for_jobs(self.agents.as_mut(), j, sys::now(), details);
                        if groups {
                            j.write_groups_json(s, since, &links, details);
                        } else {
                            j.write_json_with_agents(s, since, &links, details);
                        }
                    }
                    None => s.push_str("{\"live\":[],\"done\":[]}"),
                });
            }
            req::JOB_SERIES => {
                let key = proto::decode_job_series(payload).map_err(|_| "Corrupt")?;
                let j = self.jobs.as_ref().ok_or("NoJobs")?;
                proto::history_frame(out, &j.series(key), None).map_err(|_| proto::err::TOO_LARGE)?;
            }
            req::PROCS => {
                let session = self.clients[ci].session();
                self.answer_procs(session, payload, out)?;
            }
            req::AGENTS => {
                // every form of `g`, ranges included (proto::usage)
                let q = proto::usage::decode(payload).map_err(|_| "Corrupt")?;
                let details = q.flags & proto::AGENTS_NO_DETAILS == 0 && disclose(&self.cfg.agent_details, self.clients[ci].session(), false);
                let jlinks = crate::links::jobs_for_agents(self.jobs.as_ref());
                let a = self.agents.as_mut().ok_or("NoAgents")?;
                self.text_buf.clear();
                a.write_answer(&mut self.text_buf, sys::now(), details, &jlinks, &q);
                // (years of per-day rows by model and repository)
                if self.text_buf.len() > proto::MAX_FRAME as usize - 64 {
                    return Err("TooLarge");
                }
                let at = proto::begin(out, resp::AGENTS);
                out.extend_from_slice(self.text_buf.as_bytes());
                proto::end(out, at);
            }
            req::SENSORS => {
                use std::fmt::Write as _;
                no_payload(payload)?;
                text_frame(&mut self.text_buf, out, resp::SENSORS, |s| {
                    let _ = write!(s, "t={}\n\n", self.sample.t);
                    self.col.sensor_list(&self.reg, &self.sample, s);
                });
            }
            req::LISTENING => {
                let session = self.clients[ci].session();
                let args = disclose(&self.cfg.proc_args, session, false);
                let names = proto::listening::decode_request(payload).map_err(|_| "Corrupt")?;
                // only the variables asked for, where proc_env allows
                let env_ok = disclose(&self.cfg.proc_env, session, true);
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
                no_payload(payload)?;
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
            // the host's files and its config file: never from the network
            #[cfg(feature = "storage")]
            req::STORAGE => {
                no_payload(payload)?;
                if self.clients[ci].tcp {
                    return Err("LocalOnly");
                }
                let f = self.storage_facts();
                text_frame(&mut self.text_buf, out, resp::STORAGE, |s| proto::storage::write(s, &f));
            }
            #[cfg(feature = "storage")]
            req::SET_STORAGE => {
                if self.clients[ci].tcp {
                    return Err("LocalOnly");
                }
                let set = proto::storage::decode_set(payload).map_err(|_| "Corrupt")?;
                let m = self.set_storage(&set)?;
                elog!("storage settings set: {m}");
                text_frame(&mut self.text_buf, out, resp::RELOADED, |s| s.push_str(&m));
            }
            req::CHANGES => {
                let cursor = proto::changes::decode_request(payload).map_err(|_| "Corrupt")?;
                let c = self.changes_since(&cursor);
                text_frame(&mut self.text_buf, out, resp::CHANGES, |s| proto::changes::write(s, &c));
            }
            req::ALERTS => {
                no_payload(payload)?;
                let a = self.alerts.as_ref().ok_or(proto::err::NO_ALERTS)?;
                // waiting sessions' places and titles as agent details
                let details = disclose(&self.cfg.agent_details, self.clients[ci].session(), false);
                text_frame(&mut self.text_buf, out, resp::ALERTS, |s| a.write_answer(s, sys::now(), details));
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

    /// The disclosure rule: "auto" gives the details to local clients and
    /// to authenticated TCP clients (whose sessions are encrypted);
    /// "local", "all" and "none" keep their meaning; environments never go
    /// to a client that has not authenticated.
    #[test]
    fn disclosure_by_setting_and_session() {
        let ses = |local, authenticated| Session { local, authenticated };
        // local; TCP auth off; TCP with a token
        let sessions = [ses(true, false), ses(false, false), ses(false, true)];
        for (setting, details, env) in [
            ("auto", [true, false, true], [true, false, true]),
            ("local", [true, false, false], [true, false, false]),
            ("all", [true, true, true], [true, false, true]),
            ("none", [false; 3], [false; 3]),
            // refused by the config; the safe reading if it got here
            ("bogus", [true, false, true], [true, false, true]),
        ] {
            let got: Vec<bool> = sessions.iter().map(|&s| disclose(setting, s, false)).collect();
            assert_eq!(got, details, "{setting}");
            let got: Vec<bool> = sessions.iter().map(|&s| disclose(setting, s, true)).collect();
            assert_eq!(got, env, "{setting} (proc_env)");
        }
        // the machine id: everyone but TCP with auth off, whatever the settings
        assert_eq!(sessions.map(send_machine_id), [true, false, true]);
    }

    /// A connection's [`Session`] comes from what it negotiated (the key
    /// exchange is tested end to end, tests/disclosure_api.rs).
    #[test]
    fn session_follows_the_handshake() {
        let ses = |local, authenticated| Session { local, authenticated };
        let (_root, cfg) = test_cfg("dpeer");
        let mut d = test_daemon(&cfg);
        let _c = attach(&mut d);
        assert_eq!(d.clients[0].session(), ses(true, false));
        d.clients[0].tcp = true;
        assert_eq!(d.clients[0].session(), ses(false, false));
        d.clients[0].user = "laptop".into();
        assert_eq!(d.clients[0].session(), ses(false, true));
        d.clients[0].gate = Gate::Hello;
        assert_eq!(d.clients[0].session(), ses(false, false), "not through the gate");
    }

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
            b.u16le(0); // no pid list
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
            b.u16le(0);
            proto::end(&mut b, at);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (_, body) = read_answer(&mut d, &mut c);
            let (hdr, rows) = procs::parse(&body, 500);
            assert_eq!(hdr.sort, procs::Key::Mem);
            let me = rows.iter().find(|r| r.pid == std::process::id() as i32).expect("own process");
            assert_eq!(!me.args.is_empty(), want_args, "{proc_args} tcp={tcp}");
            // a pid list: only those processes (a pid nobody has: no row),
            // command lines by the same rule
            let me = std::process::id();
            let mut b = Vec::new();
            proto::procs::request_pids_frame(&mut b, proto::procs::SortKey::Cpu, 3, &[me, 1, u32::MAX - 1]).unwrap();
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!(ty, resp::PROCS);
            let p = proto::procs::parse(&body).unwrap();
            assert!(p.by_pid && String::from_utf8_lossy(&body).contains("\npids=3\n"));
            assert!(p.processes.iter().all(|r| r.pid == me || r.pid == 1), "{:?}", p.processes);
            let mine = p.processes.iter().find(|r| r.pid == me).expect("own process");
            assert_eq!(mine.args.is_some(), want_args, "{proc_args} tcp={tcp}");
            // more than MAX_PIDS, or a list cut short: Corrupt
            for payload in [[&[0u8, 1, 0][..], &257u16.to_le_bytes(), &[0; 257 * 4]].concat(), vec![0, 1, 0, 2, 0, 1, 0, 0, 0]] {
                let mut b = Vec::new();
                let at = proto::begin(&mut b, req::PROCS);
                b.extend_from_slice(&payload);
                proto::end(&mut b, at);
                c.write_all(&b).unwrap();
                d.read_client(0);
                let (ty, body) = read_answer(&mut d, &mut c);
                assert_eq!((ty, body.as_slice()), (resp::ERR, &b"Corrupt"[..]));
            }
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
        crate::proto::sensors::parse(&body).unwrap(); // well-formed or empty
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
            let mut c = attach(&mut d);
            d.clients[0].tcp = tcp;
            let mut b = Vec::new();
            proto::listening::request_frame(&mut b, &[] as &[&str]);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!(ty, resp::LISTENING, "{}", String::from_utf8_lossy(&body));
            let ls = proto::listening::parse(&body).unwrap();
            let me = ls.listeners.iter().find(|r| r.port == port && r.pid == Some(std::process::id())).expect("our listener");
            assert_eq!(me.args.is_some(), want_args, "{proc_args} tcp={tcp}");
            assert!(!me.name.is_empty());
            assert_eq!((ls.env, me.env.as_ref()), (proto::listening::EnvStatus::NotAsked, None));
            // environment variables (proc_env = "auto"): local clients
            // only here (the TCP client has not authenticated)
            let mut b = Vec::new();
            proto::listening::request_frame(&mut b, &["PATH"]);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!(ty, resp::LISTENING, "{}", String::from_utf8_lossy(&body));
            let ls = proto::listening::parse(&body).unwrap();
            let me = ls.listeners.iter().find(|r| r.port == port && r.pid == Some(std::process::id())).expect("our listener");
            let want_env = !tcp;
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

    /// proto::check_request (which bedside-client's FakeDaemon runs)
    /// refuses exactly the payloads the daemon refuses, with its error.
    #[test]
    fn check_request_agrees_with_the_daemon() {
        let (_root, mut cfg) = test_cfg("dcheckreq");
        cfg.jobs = true;
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let mut good: Vec<Vec<u8>> = Vec::new();
        let mut b = Vec::new();
        for ty in [req::INFO, req::SENSORS, req::ALERTS] {
            proto::empty_frame(&mut b, ty);
        }
        proto::query_frame(&mut b, 1_800_000_000, 1_800_000_060, 10, &["cpu"]);
        proto::jobs_frame(&mut b, 0, proto::JOBS_GROUPS);
        proto::job_series_frame(&mut b, "L1");
        proto::procs::request_pids_frame(&mut b, proto::procs::SortKey::Mem, 3, &[1]).unwrap();
        proto::usage::request_frame(&mut b, &proto::usage::AgentsRequest::new(0, 0, 0));
        proto::listening::request_frame(&mut b, &["PATH"]);
        proto::changes::request_frame(&mut b, &proto::changes::Cursor::NONE);
        let mut rest = &b[..];
        while let Ok(Some(n)) = proto::frame_size(rest, proto::MAX_REQUEST as usize) {
            good.push(rest[..n].to_vec());
            rest = &rest[n..];
        }
        let mut cases: Vec<(u8, Vec<u8>)> = Vec::new();
        for f in &good {
            let (ty, p) = proto::split_frame(f).unwrap();
            cases.push((ty, p.to_vec()));
            let mut more = p.to_vec();
            more.push(0);
            cases.push((ty, more));
            if !p.is_empty() {
                cases.push((ty, p[..p.len() - 1].to_vec()));
            }
        }
        for ty in [req::SUBSCRIBE, req::RELOAD, req::STORAGE, req::SET_STORAGE] {
            // (a build without storage knows no `v` or `u`)
            if cfg!(feature = "storage") || !matches!(ty, req::STORAGE | req::SET_STORAGE) {
                cases.push((ty, vec![0xff, 0xfe]));
            }
        }
        cases.push((req::SUBSCRIBE, vec![2]));
        cases.push((req::QUERY, {
            let mut q = Vec::new();
            proto::query_frame(&mut q, 100, 50, 10, &["cpu"]);
            q[5..].to_vec()
        }));
        cases.push((b'?', vec![]));
        for (ty, p) in cases {
            let (aty, body) = roundtrip(&mut d, 0, &mut c, &frame(ty, &p));
            let name = (aty == resp::ERR).then(|| String::from_utf8_lossy(&body).into_owned());
            match proto::check_request(ty, &p) {
                Err(e) => assert_eq!(name.as_deref(), Some(e), "{} {p:?}", ty as char),
                Ok(()) => assert!(!matches!(name.as_deref(), Some("Corrupt" | "BadRange" | "TooLarge")), "{} {p:?}: {name:?}", ty as char),
            }
        }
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

    /// A query is answered with `C`, holding the buckets of the result; the
    /// old query `q` is refused, and so is a query with bytes after it.
    /// `y` on a daemon with agents and jobs: a first answer is full and
    /// spans what each store keeps; a cursor then follows a late write of
    /// each store.
    #[cfg(all(feature = "agents", feature = "jobs", feature = "storage"))]
    #[test]
    fn changes_answer_follows_the_stores() {
        use crate::changes::Store;
        use proto::changes::{Cursor, decode_request, parse};
        let (root, mut cfg) = test_cfg("dchanges");
        cfg.jobs = true;
        cfg.agent_coord_dir = root.0.join("ac");
        cfg.cgroup_root = root.0.join("cg");
        let now = sys::now();
        let mut d = test_daemon(&cfg);
        // the journal as started at `now`: the daemon's own start may come
        // a second later, and its start lines would be the frontiers then
        *d.changes.borrow_mut() = crate::changes::Journal::open(None, now);
        d.agents = Some(scratch_agents(&root.0, &d));
        let mut c = attach(&mut d);
        let ask = |d: &mut Daemon, c: &mut LocalStream, cur: &Cursor| {
            let mut b = Vec::new();
            proto::changes::request_frame(&mut b, cur);
            let (ty, p) = roundtrip(d, 0, c, &b);
            assert_eq!(ty, resp::CHANGES, "{}", String::from_utf8_lossy(&p));
            parse(&p).unwrap()
        };
        let first = ask(&mut d, &mut c, &Cursor::NONE);
        assert!(first.full && first.history_from.is_none(), "nothing stored yet: {first:?}");
        let a_old = Some(crate::agents::bucket_of(now - 90 * 86400));
        assert_eq!(first.agents, Some(proto::changes::Span::new(a_old, a_old)));
        assert_eq!(first.jobs, Some(proto::changes::Span::new(None, None)));
        assert!(decode_request(first.cursor.as_bytes()).is_ok());
        // a sample, a job that ends, usage of two hours ago read late
        let vals = vec![1; d.reg.count()];
        d.db.append(&mut d.reg, now, &vals).unwrap();
        let second = ask(&mut d, &mut c, &first.cursor);
        assert!(!second.full && second.history_from == Some(now) && second.history_oldest[0] == Some(now - now.rem_euclid(3600)), "{second:?}");
        crate::changes::note(&Some(d.changes.clone()), Store::Agents, now - 7200, now - 7200);
        crate::changes::note(&Some(d.changes.clone()), Store::Jobs, now, now);
        let third = ask(&mut d, &mut c, &second.cursor);
        assert_eq!(third.agents.unwrap().from, Some(now - 7200));
        assert_eq!(third.history_from, Some(now));
        // the start's own lines: frontiers at the daemon's start
        assert!(third.jobs.unwrap().from.is_none(), "no job kept: nothing to fetch");
        let fourth = ask(&mut d, &mut c, &third.cursor);
        assert!(fourth.agents.unwrap().from.unwrap() >= now - 1, "{fourth:?}");
        // a cursor of another daemon
        let mut alien = *third.cursor.as_bytes();
        alien[1] ^= 1;
        let alien = Cursor::from_bytes(alien);
        assert!(ask(&mut d, &mut c, &alien).full);
        let (ty, p) = roundtrip(&mut d, 0, &mut c, &frame(req::CHANGES, &[0; 39]));
        assert_eq!((ty, p.as_slice()), (resp::ERR, &b"Corrupt"[..]));
    }

    /// An agents tracker on a scratch home (none of this user's logs),
    /// noting into `d`'s change journal.
    #[cfg(all(feature = "agents", feature = "jobs", feature = "storage"))]
    fn scratch_agents(root: &std::path::Path, d: &Daemon) -> crate::features::AgentsTracker {
        let o = crate::agents::Opts {
            home: root.join("home"),
            claude_dir: None,
            codex_dir: None,
            opencode_dir: None,
            opencode_db: None,
            dir: root.join("agents"),
            retention: 90 * 86400,
            scan_secs: 5,
            read_per_pass: 1 << 20,
            watch: false,
            migrate: false,
        };
        let mut a = crate::features::AgentsTracker::new(o);
        a.set_changes(d.changes.clone());
        a
    }

    /// The measurement in the PR of #173: a client that synced 8 hours ago
    /// reconnects to a host with 30 days of history (the series this
    /// machine samples), 30 days of agent usage and 1200 finished jobs.
    /// Requests and bytes (frames both ways) of a full scan as a client
    /// does it without `y` (per series, and all series in one query per
    /// tier), and of the `y` sync. `cargo test --release measure_reconnect
    /// -- --ignored --nocapture`.
    #[cfg(all(feature = "agents", feature = "jobs", feature = "storage"))]
    #[test]
    #[ignore]
    fn measure_reconnect_after_8h() {
        use crate::agents::{DayRow, parse::Kind};
        use crate::store::{self, OwnedSeries, RawSeries};
        let (root, mut cfg) = test_cfg("dmeasure");
        cfg.jobs = true;
        cfg.agent_coord_dir = root.0.join("ac");
        cfg.cgroup_root = root.0.join("cg");
        let now = sys::now();
        let days: i64 = std::env::var("BEDSIDE_MEASURE_DAYS").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
        let away = 8 * 3600;
        let t0 = now - away;
        // jobs: 40 a day, summaries as the tracker writes them
        let jdir = cfg.data_dir.join("jobs");
        sys::mkdirp(&jdir).unwrap();
        let mut rng = 0x9e3779b97f4a7c15u64;
        let mut rand = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for k in 0..days * 40 {
            let end = now - days * 86400 + k * 86400 / 40 + 300;
            let start = end - 60 - (rand() % 3000) as i64;
            let line = format!(
                "{{\"v\":1,\"lease\":\"L{k}\",\"unit\":\"agent-coord-L{k}.scope\",\"label\":\"cargo test\",\"as\":\"agent-{}\",\"repo\":\"/Users/me/src/proj{}\",\"locks\":\"\",\"start\":{start},\"end\":{end},\"wall\":{},\"res_cores\":4,\"res_mem\":8589934592,\"cpu_user_s\":812.4,\"cpu_sys_s\":61.2,\"cpu_seen_s\":870.1,\"cores_avg\":2.71,\"cores_p95\":3.9,\"cores_max\":4.0,\"mem_peak\":3221225472,\"mem_avg\":1610612736,\"io_r\":104857600,\"io_w\":52428800,\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null,\"e_cpu_wh\":3.2,\"e_gpu_wh\":0.0,\"e_wh\":3.9}}\n",
                k % 7,
                k % 3,
                end - start
            );
            let month = crate::jobs::month_name(end);
            let mut f = sys::open_append(jdir.join(format!("{month}.jsonl"))).unwrap();
            std::io::Write::write_all(&mut f, line.as_bytes()).unwrap();
        }
        // the cursor of a sync 8 hours ago (as a journal written then)
        let cursor = {
            let mut j = crate::changes::Journal::open(Some(cfg.data_dir.join(crate::changes::FILE)), t0);
            j.cursor()
        };
        let mut d = test_daemon(&cfg);
        d.agents = Some(scratch_agents(&root.0, &d));
        d.sample.reset(d.reg.count(), now);
        d.col.sample(&mut d.reg, &mut d.sample);
        let series: Vec<(String, u32)> = d.reg.list.iter().map(|s| (s.name.clone(), s.scale)).collect();
        let names: Vec<&str> = series.iter().map(|(n, _)| n.as_str()).collect();
        // history: every sealed hour of the 30 days, values that wander
        // as a machine's do (most change little from second to second)
        let tiers = cfg.tiers;
        let mut sc = crate::codec::Scratch::new();
        let open = tiers.raw.chunk_start(now);
        let mut level: Vec<i64> = series.iter().map(|_| (rand() % 1000) as i64).collect();
        let noise: Vec<u64> = series.iter().map(|_| [0u64, 1, 2, 5, 20][(rand() % 5) as usize]).collect();
        let mut hour = open - days * 86400;
        while hour < open {
            let owned: Vec<OwnedSeries> = series
                .iter()
                .enumerate()
                .map(|(i, (name, scale))| {
                    let vals = (0..3600)
                        .map(|_| {
                            if noise[i] > 0 {
                                level[i] = (level[i] + (rand() % (2 * noise[i] + 1)) as i64 - noise[i] as i64).clamp(0, 100_000);
                            }
                            level[i]
                        })
                        .collect();
                    OwnedSeries { name: name.clone(), scale: *scale, vals }
                })
                .collect();
            let raws: Vec<RawSeries> = owned.iter().map(|s| RawSeries { name: &s.name, scale: s.scale, vals: &s.vals }).collect();
            for t in tiers.rollups() {
                store::rollup_into(&mut sc, &cfg.data_dir, &t, hour, 1, &raws).unwrap();
            }
            let data = store::encode_raw(&mut sc, hour, 1, 3600, &owned).unwrap();
            sys::write_atomic(cfg.data_dir.join("raw"), &store::chunk_name(hour), &data).unwrap();
            hour += 3600;
        }
        for t in open..now {
            let vals: Vec<i64> = (0..d.reg.count()).map(|i| level.get(i).copied().unwrap_or(0) + (t % 3)).collect();
            d.db.append(&mut d.reg, t, &vals).unwrap();
        }
        // agent usage: 12 active hours a day, 3 of 12 (kind, model, repo)
        // keys a bucket
        if let Some(a) = &mut d.agents {
            let keys: Vec<(Kind, String, String)> = (0..12)
                .map(|k| ([Kind::Claude, Kind::Codex][k % 2], ["opus", "haiku", "gpt"][k % 3].to_string(), format!("/Users/me/src/proj{}", k % 4)))
                .collect();
            let mut b = (now - days * 86400) / 900 * 900;
            while b < now {
                if (b / 3600) % 24 >= 8 && (b / 3600) % 24 < 20 {
                    for _ in 0..3 {
                        let (k, m, r) = keys[(rand() % 12) as usize].clone();
                        let row = a.usage.entry((b, k, m, r)).or_insert_with(DayRow::default);
                        row.u.inp += rand() % 50_000;
                        row.u.out += rand() % 20_000;
                        row.u.cache_r += rand() % 2_000_000;
                        row.u.cost = Some(row.u.cost.unwrap_or(0.0) + (rand() % 400) as f64 / 100.0);
                        row.reqs += 1 + rand() % 40;
                        row.active_min += rand() % 15;
                    }
                }
                b += 900;
            }
        }
        let mut c = attach(&mut d);
        #[derive(Default)]
        struct Tally {
            reqs: usize,
            up: usize,
            down: usize,
        }
        let ask = |d: &mut Daemon, c: &mut LocalStream, t: &mut Tally, b: &[u8]| -> (u8, Vec<u8>) {
            // a request larger than the socket's buffer goes in parts, the
            // daemon reading between them
            c.set_nonblocking(true).unwrap();
            let mut sent = 0;
            while sent < b.len() {
                if let Ok(n) = c.write(&b[sent..]) {
                    sent += n;
                }
                d.read_client(0);
            }
            c.set_nonblocking(false).unwrap();
            c.set_read_timeout(Some(std::time::Duration::from_millis(1))).unwrap();
            let mut got = Vec::new();
            let mut buf = vec![0u8; 1 << 20];
            for spin in 0.. {
                assert!(spin < 100_000, "no answer to {:?}", b.get(4).map(|&x| x as char));
                d.clients[0].flush();
                d.answer(0);
                if let Ok(n) = c.read(&mut buf) {
                    got.extend_from_slice(&buf[..n]);
                }
                if got.len() >= 4 && got.len() >= 4 + u32::from_le_bytes(got[..4].try_into().unwrap()) as usize {
                    break;
                }
            }
            t.reqs += 1;
            t.up += b.len();
            t.down += got.len();
            (got[4], got[5..].to_vec())
        };
        // history over [start, end) at `step`: split as the size check asks
        let history = |d: &mut Daemon, c: &mut LocalStream, t: &mut Tally, names: &[&str], start: i64, end: i64, step: u32| {
            let start = start - start.rem_euclid(step as i64);
            let mut at = start;
            while at < end {
                let mut nb = proto::MAX_BUCKETS as i64;
                while check_query(at, (at + nb * step as i64).min(end), step, names).is_err() {
                    nb /= 2;
                }
                let stop = (at + nb * step as i64).min(end);
                let (ty, p) = ask(d, c, t, &query_bytes(at, stop, step, names));
                assert_eq!(ty, resp::COMPACT, "{}", String::from_utf8_lossy(&p));
                at = stop;
            }
        };
        let agents = |d: &mut Daemon, c: &mut LocalStream, t: &mut Tally, from: i64| {
            let mut b = from - from.rem_euclid(900);
            while b < now {
                let ranges: Vec<(i64, i64)> = (0..4096).map(|k| (b + k * 900, b + (k + 1) * 900)).take_while(|r| r.0 < now).collect();
                b = ranges.last().unwrap().1;
                let mut f = Vec::new();
                proto::usage::request_frame(&mut f, &proto::usage::AgentsRequest::new(0, 0, 0).with_ranges(proto::usage::BY_KEY, ranges));
                let (ty, p) = ask(d, c, t, &f);
                assert_eq!(ty, resp::AGENTS, "{}", String::from_utf8_lossy(&p));
            }
        };
        let jobs = |d: &mut Daemon, c: &mut LocalStream, t: &mut Tally, since: i64| {
            let mut f = Vec::new();
            proto::jobs_frame(&mut f, since, 0);
            assert_eq!(ask(d, c, t, &f).0, resp::JOBS);
        };
        eprintln!("stores written");
        let kept = d.db.oldest_held();
        let a_old = d.agents.as_ref().unwrap().oldest(now).unwrap();
        let j_old = d.jobs.as_ref().unwrap().oldest().unwrap();
        let steps = [(1usize, 60u32), (2, 900)];
        let mut rows = Vec::new();
        // without `y`: everything kept, one query per series
        let mut t = Tally::default();
        for &(i, step) in &steps {
            for n in &names {
                history(&mut d, &mut c, &mut t, &[n], kept[i].unwrap(), now + 1, step);
            }
        }
        let hist = (t.reqs, t.up, t.down);
        agents(&mut d, &mut c, &mut t, a_old);
        jobs(&mut d, &mut c, &mut t, j_old);
        rows.push(("full scan, a query per series", hist, (t.reqs, t.up, t.down)));
        // without `y`: everything kept, every series in one query per tier
        let mut t = Tally::default();
        for &(i, step) in &steps {
            history(&mut d, &mut c, &mut t, &names, kept[i].unwrap(), now + 1, step);
        }
        let hist = (t.reqs, t.up, t.down);
        agents(&mut d, &mut c, &mut t, a_old);
        jobs(&mut d, &mut c, &mut t, j_old);
        rows.push(("full scan, every series in one query", hist, (t.reqs, t.up, t.down)));
        // with `y`
        let mut t = Tally::default();
        let mut f = Vec::new();
        proto::changes::request_frame(&mut f, &cursor);
        let (ty, p) = ask(&mut d, &mut c, &mut t, &f);
        assert_eq!(ty, resp::CHANGES);
        let ch = proto::changes::parse(&p).unwrap();
        assert!(!ch.full && ch.history_from == Some(t0), "{ch:?}");
        eprintln!("{}", String::from_utf8_lossy(&p));
        for &(i, step) in &steps {
            history(&mut d, &mut c, &mut t, &names, ch.history_start(i).unwrap(), now + 1, step);
        }
        let hist = (t.reqs, t.up, t.down);
        agents(&mut d, &mut c, &mut t, ch.agents.unwrap().start().unwrap());
        jobs(&mut d, &mut c, &mut t, ch.jobs.unwrap().start().unwrap());
        rows.push(("y, then what changed", hist, (t.reqs, t.up, t.down)));
        // raw, for the record: 8 h with `y`, 30 days without
        let mut r = Tally::default();
        history(&mut d, &mut c, &mut r, &names, t0, now + 1, 1);
        let mut r30 = Tally::default();
        history(&mut d, &mut c, &mut r30, &names, kept[0].unwrap(), now + 1, 1);
        eprintln!(
            "{} series, {days} days kept, away {} h; agents rows {}, jobs {}",
            names.len(),
            away / 3600,
            d.agents.as_ref().unwrap().usage.len(),
            days * 40
        );
        eprintln!("| sync | requests | sent | received | of which history (1m + 15m): requests, received |");
        eprintln!("|---|---:|---:|---:|---:|");
        for (name, h, all) in rows {
            eprintln!("| {name} | {} | {} | {} | {}, {} |", all.0, all.1, all.2, h.0, h.2);
        }
        eprintln!("raw at 1 s: 8 h {} requests {} bytes; 30 days {} requests {} bytes", r.reqs, r.down, r30.reqs, r30.down);
    }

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
        proto::query_frame(&mut b, now - 600, now, 10, &["cpu", "nope"]);
        let got = ask(&mut d, &mut c, &b);
        assert_eq!(got[4], resp::COMPACT);
        let k = proto::decode_history(&got[5..]).unwrap();
        let r = proto::RFrame::from_result(&d.db.query(&d.reg, &["cpu", "nope"], now - 600, now, 10));
        assert_eq!((r.nb, r.series.len()), (k.nb, k.series.len()));
        for (a, b) in r.series.iter().zip(&k.series) {
            assert_eq!((&a.name, a.scale), (&b.name, b.scale));
            assert!(a.buckets.iter().zip(&b.buckets).all(|(x, y)| (x.n, x.min, x.avg, x.max) == (y.n, y.min, y.avg, y.max)));
        }
        let mut long = b.clone();
        long[0] += 1;
        long.push(0);
        let got = ask(&mut d, &mut c, &long);
        assert_eq!((got[4], &got[5..]), (resp::ERR, &b"Corrupt"[..]));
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
            c.write_all(&query_bytes(a, b, step, &["cpu"])).unwrap();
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
        assert_eq!(check_query(i64::MIN, i64::MAX, 1, &names), Err(proto::QueryError::BadRange));
        assert_eq!(check_query(i64::MIN, 0, u32::MAX, &names), Err(proto::QueryError::BadRange));
        assert_eq!(check_query(0, i64::MAX, u32::MAX, &names), Err(proto::QueryError::BadRange));
        assert_eq!(check_query(5, 5, 1, &names), Err(proto::QueryError::BadRange));
        assert_eq!(check_query(0, 200_001, 1, &names), Err(proto::QueryError::BadRange));
        assert!(check_query(0, 200_000, 1, &names[..1]).is_ok());
        // the limit is on the rounded-up bucket count the answer holds
        assert!(check_query(0, 400_000, 2, &names[..1]).is_ok());
        assert_eq!(check_query(0, 400_001, 2, &names[..1]), Err(proto::QueryError::BadRange));
        assert_eq!(crate::store::QueryResult::new(&["cpu"], 0, 400_001, 2, "raw").nb as u64, proto::MAX_BUCKETS + 1);
        let many = ["x"; 80];
        assert_eq!(check_query(0, 200_000, 1, &many), Err(proto::QueryError::TooLarge));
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

    fn hello_bytes() -> Vec<u8> {
        let mut b = Vec::new();
        auth::hello_frame(&mut b);
        b
    }

    /// The hello and the daemon's challenge: its mode and nonce.
    fn hello(d: &mut Daemon, i: usize, c: &mut LocalStream) -> (Mode, Option<auth::Nonce>) {
        let (ty, p) = roundtrip(d, i, c, &hello_bytes());
        assert_eq!(ty, auth::resp::CHALLENGE, "{:?}", String::from_utf8_lossy(&p));
        let ch = auth::parse_challenge(&p).unwrap();
        assert_eq!(ch.version, proto::VERSION);
        (ch.mode, ch.nonce)
    }

    /// The client was told and is being closed: after its output it sees EOF.
    fn assert_closed(d: &mut Daemon, i: usize, c: &mut LocalStream) {
        assert!(d.clients[i].closing);
        d.clients[i].flush();
        c.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
        let mut buf = [0u8; 256];
        assert_eq!(c.read(&mut buf).unwrap(), 0, "EOF after the error frame");
    }

    /// The hello, then the key exchange as `name` with `secret`: the
    /// session on `X`, else the daemon's answer.
    #[cfg(feature = "net")]
    fn login(d: &mut Daemon, i: usize, c: &mut LocalStream, name: &str, secret: &auth::Secret) -> Result<bedside_client::secure::Channel, (u8, Vec<u8>)> {
        let h = hello_bytes();
        let (ty, a) = roundtrip(d, i, c, &h);
        if ty != auth::resp::CHALLENGE {
            return Err((ty, a));
        }
        let p = auth::noise_prologue(&h[5..], &a, name);
        let (init, m1) = bedside_client::secure::Initiator::start(secret, &p).unwrap();
        let mut b = Vec::new();
        auth::key_exchange_frame(&mut b, name, &m1);
        let (ty, m2) = roundtrip(d, i, c, &b);
        if ty != auth::resp::KEY_EXCHANGE {
            return Err((ty, m2));
        }
        Ok(init.finish(&m2).unwrap())
    }

    /// One frame from an encrypted daemon.
    #[cfg(feature = "net")]
    fn read_sealed(d: &mut Daemon, i: usize, c: &mut LocalStream, ch: &mut bedside_client::secure::Channel) -> (u8, Vec<u8>) {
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

    /// Send `data` sealed and read one sealed frame.
    #[cfg(feature = "net")]
    fn sealed_roundtrip(d: &mut Daemon, i: usize, c: &mut LocalStream, ch: &mut bedside_client::secure::Channel, data: &[u8]) -> (u8, Vec<u8>) {
        let mut rec = Vec::new();
        ch.seal(data, &mut rec).unwrap();
        c.write_all(&rec).unwrap();
        d.read_client(i);
        read_sealed(d, i, c, ch)
    }

    #[cfg(feature = "net")]
    #[test]
    fn auth_handshake_serves_a_good_token_and_refuses_a_wrong_one() {
        let (_root, cfg) = auth_daemon("dauth", "required");
        let mut d = test_daemon(&cfg);
        assert_eq!(d.mode, Mode::Required);
        d.build_info();
        let info = String::from_utf8_lossy(&d.info).into_owned();
        assert!(info.contains("\nproto=4\n") && info.contains("\nauth=required\n"), "{info}");
        // the good secret
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.5");
        assert_eq!(d.clients[i].limit, PREAUTH_REQ);
        let mut ch = login(&mut d, i, &mut c, "laptop", &SECRET).unwrap();
        assert_eq!((d.clients[i].gate, d.clients[i].limit, d.clients[i].user.as_str()), (Gate::Open, crate::daemon::MAX_REQ, "laptop"));
        assert!(d.clients[i].session().authenticated);
        // an authenticated TCP client gets the machine id
        d.machine_id = Some("6f1c2b8e-0000-5000-8000-000000000001".into());
        let (ty, p) = sealed_roundtrip(&mut d, i, &mut c, &mut ch, &frame(req::INFO, b""));
        assert_eq!(ty, resp::INFO);
        assert_eq!(bedside_proto::info::Info::parse(&p).machine_id(), d.machine_id.as_deref());
        // a second hello on the same connection is refused
        let (ty, p) = sealed_roundtrip(&mut d, i, &mut c, &mut ch, &hello_bytes());
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::STATE.as_bytes()));

        // a wrong secret (another address, so no rate limit from before)
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.6");
        let mut wrong = SECRET;
        wrong[0] ^= 1;
        let (ty, p) = login(&mut d, i, &mut c, "laptop", &wrong).unwrap_err();
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
        assert_closed(&mut d, i, &mut c);
        // an unknown name, the right secret
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.7");
        let (ty, p) = login(&mut d, i, &mut c, "nobody", &SECRET).unwrap_err();
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));

        // a key exchange before the hello, or a malformed one
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.9");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::KEY_EXCHANGE, b"\x06\x00laptop"));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::CLIENT_TOO_OLD.as_bytes()));
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.10");
        hello(&mut d, i, &mut c);
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(auth::req::KEY_EXCHANGE, b"\x06\x00laptop\x01\x02"));
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::CORRUPT.as_bytes()));
    }

    /// Every connection starts with the hello: a client of protocol 3 or
    /// before (whose first frame is a request, or an `a` without a
    /// version) and one of a later protocol are told which side to
    /// upgrade, on the local socket as over TCP, and closed.
    #[test]
    fn the_hello_carries_the_version() {
        let (_root, cfg) = test_cfg("dhello");
        let mut d = test_daemon(&cfg);
        d.build_info();
        let mut v5 = hello_bytes();
        v5[5] = 5;
        let mut long = hello_bytes();
        long[0] += 1;
        long.push(0);
        for (data, want) in [
            (frame(req::INFO, b""), auth::err::CLIENT_TOO_OLD),
            (frame(req::SUBSCRIBE, &[0]), auth::err::CLIENT_TOO_OLD),
            (frame(auth::req::HELLO, b""), auth::err::CLIENT_TOO_OLD),
            (frame(auth::req::HELLO, &[1]), auth::err::CLIENT_TOO_OLD),
            (v5, auth::err::CLIENT_TOO_NEW),
            (long, auth::err::CORRUPT),
        ] {
            let mut c = attach_hello(&mut d);
            let i = d.clients.len() - 1;
            let (ty, p) = roundtrip(&mut d, i, &mut c, &data);
            assert_eq!((ty, String::from_utf8_lossy(&p)), (resp::ERR, want.into()));
            assert!(!d.clients[i].subscribed);
            assert_closed(&mut d, i, &mut c);
        }
        assert!(auth::err::CLIENT_TOO_OLD.contains("upgrade bedside on the client"));
        assert!(auth::err::CLIENT_TOO_NEW.contains("upgrade bedside on the daemon"));
        // the local socket needs no token: open after the hello
        let mut u = attach_hello(&mut d);
        let ui = d.clients.len() - 1;
        assert_eq!(d.clients[ui].limit, PREAUTH_REQ);
        assert_eq!(hello(&mut d, ui, &mut u), (Mode::Off, None));
        assert_eq!(d.clients[ui].gate, Gate::Open);
        let (ty, _) = roundtrip(&mut d, ui, &mut u, &frame(req::INFO, b""));
        assert_eq!(ty, resp::INFO);
        // a request with a payload it does not take is malformed
        let (ty, p) = roundtrip(&mut d, ui, &mut u, &frame(req::INFO, b"x"));
        assert_eq!((ty, p.as_slice()), (resp::ERR, b"Corrupt".as_slice()));
        let (ty, p) = roundtrip(&mut d, ui, &mut u, &hello_bytes());
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::STATE.as_bytes()));
    }

    #[cfg(feature = "net")]
    #[test]
    fn auth_failures_are_rate_limited_per_address() {
        let (_root, cfg) = auth_daemon("dauthrl", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
        assert!(login(&mut d, i, &mut c, "laptop", &[1; 32]).is_err());
        // at once again from the same address: refused before any challenge
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &hello_bytes());
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::RATE.as_bytes()));
        assert_closed(&mut d, i, &mut c);
        // another address is not affected
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.21");
        assert!(login(&mut d, i, &mut c, "laptop", &SECRET).is_ok());
        // five failures block the address even for the right secret
        let ip: IpAddr = "100.64.0.22".parse().unwrap();
        let now = sys::mono_ns();
        for k in 0..auth::MAX_FAILS as u64 {
            d.limiter.fail(ip, now - (10 - k) * auth::RETRY_NS);
        }
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.22");
        let (ty, p) = roundtrip(&mut d, i, &mut c, &hello_bytes());
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::RATE.as_bytes()));
    }

    /// A TCP client that sends `i` after the hello but before
    /// authenticating gets `E AuthRequired` and the connection closes (no
    /// hang). With auth off the hello says no token is needed.
    #[cfg(feature = "net")]
    #[test]
    fn auth_unauthenticated_requests_and_modes() {
        let (_root, cfg) = auth_daemon("dauthold", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.30");
        hello(&mut d, i, &mut c);
        // info and subscribe pipelined without the key exchange
        let mut b = frame(req::INFO, b"");
        b.extend(frame(req::SUBSCRIBE, &[0]));
        let (ty, p) = roundtrip(&mut d, i, &mut c, &b);
        assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::REQUIRED.as_bytes()));
        assert!(!d.clients[i].subscribed);
        assert_closed(&mut d, i, &mut c);
        // before authenticating, a large frame drops the client (1 KiB cap)
        let (c2, i) = attach_tcp(&mut d, "100.64.0.31");
        (&c2).write_all(&((PREAUTH_REQ + 1) as u32).to_le_bytes()).unwrap();
        d.read_client(i);
        assert!(d.clients[i].dead);

        let (_root3, cfg) = auth_daemon("dauthoff", "off");
        let mut d = test_daemon(&cfg);
        assert!(d.tokens.is_none());
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.34");
        assert_eq!(hello(&mut d, i, &mut c), (Mode::Off, None));
        // with auth off, TCP clients do not get the machine id; the local
        // socket does
        d.build_info();
        d.machine_id = Some("6f1c2b8e-0000-5000-8000-000000000001".into());
        let (ty, p) = roundtrip(&mut d, i, &mut c, &frame(req::INFO, b""));
        assert_eq!(ty, resp::INFO);
        let info = bedside_proto::info::Info::parse(&p);
        assert!(info.proto().is_some() && info.machine_id().is_none(), "{info:?}");
        let mut u = attach(&mut d);
        let ui = d.clients.len() - 1;
        let (_, p) = roundtrip(&mut d, ui, &mut u, &frame(req::INFO, b""));
        assert_eq!(bedside_proto::info::Info::parse(&p).machine_id(), d.machine_id.as_deref());
    }

    #[cfg(feature = "net")]
    #[test]
    fn auth_revoked_tokens_lose_their_connections() {
        let (_root, cfg) = auth_daemon("dauthrev", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.40");
        login(&mut d, i, &mut c, "laptop", &SECRET).unwrap();
        assert_eq!(d.clients[i].user, "laptop");
        auth::token_cmd(&cfg.tokens, &["revoke".into(), "laptop".into()]).unwrap();
        d.refresh_tokens();
        assert!(d.clients[i].dead, "the open connection is closed");
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.41");
        let (ty, p) = login(&mut d, i, &mut c, "laptop", &SECRET).unwrap_err();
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
        assert!(login(&mut d, 0, &mut legit, "laptop", &SECRET).is_ok());
        // auth off: no per-source limit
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
        assert!(login(&mut d, i, &mut legit, "laptop", &SECRET).is_ok());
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
        d.clients.push(cl);
        // a request before the hello: E (the version), then closing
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
        for c in &mut clients[..MAX_CLIENTS - 1] {
            c.gate = Gate::Open;
        }
        let pend_fd = clients[MAX_CLIENTS - 1].stream.as_raw_fd();
        let (a, b) = pair_stream();
        peers.push(a);
        add_client(&mut clients, b, true, 9000).unwrap();
        assert!(clients.iter().all(|c| c.stream.as_raw_fd() != pend_fd || c.active_ns == 9000));
    }

    // ------------------------------------------------------ encryption

    #[cfg(feature = "net")]
    mod encrypted {
        use super::*;
        use bedside_client::auth::{Handshake, Key};
        use bedside_client::secure::{Channel, Initiator};
        use bedside_client::{AuthError, Conn, ConnError};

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

        /// The handshake and then, on success, the info asked 2000 times
        /// at once (megabytes: many records, sealed a piece at a time) and
        /// a history query; whether it was encrypted.
        fn session(d: &mut Daemon, ip: &str, hs: Handshake) -> Result<bool, ConnError> {
            with_client(d, ip, move |cn| {
                let t = Some(std::time::Duration::from_secs(10));
                let mut cn = bedside_client::auth::run(cn, hs, t)?;
                let mut b = Vec::new();
                for _ in 0..2000 {
                    proto::empty_frame(&mut b, req::INFO);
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
                proto::query_frame(&mut b, now - 3600, now, 1, &["cpu"]);
                cn.send(&b)?;
                cn.await_frame(resp::COMPACT, t)?;
                Ok(cn.is_encrypted())
            })
        }

        /// A client with a token always gets an encrypted session; one
        /// without a token gets none from a daemon that requires one; a
        /// client with a token refuses a daemon that asks for none.
        #[test]
        fn sessions_with_a_token_are_encrypted() {
            let (_root, cfg) = auth_daemon("denc", "required");
            let mut d = test_daemon(&cfg);
            d.build_info();
            assert!(session(&mut d, "100.64.2.1", Handshake::with_key(Some(key()))).unwrap());
            let r = session(&mut d, "100.64.2.2", Handshake::with_key(None));
            assert!(matches!(r, Err(ConnError::Auth(AuthError::NoToken))), "{r:?}");
            let (_root, cfg) = auth_daemon("dencoff", "off");
            let mut d = test_daemon(&cfg);
            d.build_info();
            assert!(!session(&mut d, "100.64.2.3", Handshake::with_key(None)).unwrap());
            let r = session(&mut d, "100.64.2.4", Handshake::with_key(Some(key())));
            assert!(matches!(r, Err(ConnError::Auth(AuthError::NotEncrypted))), "{r:?}");
        }

        /// A wrong secret or unknown name fails the handshake; the client
        /// tells an impostor daemon apart.
        #[test]
        fn wrong_keys_are_refused_both_ways() {
            let (_root, cfg) = auth_daemon("dencwrong", "required");
            let mut d = test_daemon(&cfg);
            let mut wrong = key();
            wrong.secret[5] ^= 1;
            let r = session(&mut d, "100.64.9.1", Handshake::with_key(Some(wrong)));
            assert!(matches!(r, Err(ConnError::Auth(AuthError::Rejected))), "{r:?}");
            let r = session(&mut d, "100.64.9.2", Handshake::with_key(Some(Key { name: "nobody".into(), secret: SECRET })));
            assert!(matches!(r, Err(ConnError::Auth(AuthError::Rejected))), "{r:?}");
        }

        /// Send the hello, answer with `x`: the session's channel. The
        /// client's prologue takes the hello and challenge as `edit`
        /// leaves them (an attacker's change shows as a mismatch).
        fn manual(d: &mut Daemon, i: usize, c: &mut LocalStream, edit: impl Fn(&mut Vec<u8>, &mut Vec<u8>)) -> Result<Channel, Vec<u8>> {
            let mut h = hello_bytes()[5..].to_vec();
            let (ty, mut a) = roundtrip(d, i, c, &hello_bytes());
            assert_eq!(ty, auth::resp::CHALLENGE);
            edit(&mut h, &mut a);
            let p = auth::noise_prologue(&h, &a, "laptop");
            let (init, m1) = Initiator::start(&SECRET, &p).unwrap();
            let mut b = Vec::new();
            auth::key_exchange_frame(&mut b, "laptop", &m1);
            let (ty, m2) = roundtrip(d, i, c, &b);
            if ty != auth::resp::KEY_EXCHANGE {
                return Err(m2);
            }
            Ok(init.finish(&m2).unwrap())
        }

        /// After `X` nothing goes in the clear; a changed, replayed or
        /// dropped record ends the connection; a plain frame on an
        /// encrypted connection too.
        #[test]
        fn records_are_checked() {
            let (_root, cfg) = auth_daemon("dencrec", "required");
            let mut d = test_daemon(&cfg);
            d.build_info();
            let info = frame(req::INFO, b"");
            for case in 0..5 {
                let (mut c, i) = attach_tcp(&mut d, &format!("100.64.10.{case}"));
                let mut ch = manual(&mut d, i, &mut c, |_, _| {}).unwrap();
                assert!(d.clients[i].encrypted() && d.clients[i].gate == Gate::Open && d.clients[i].user == "laptop");
                let mut rec = Vec::new();
                ch.seal(&info, &mut rec).unwrap();
                c.write_all(&rec).unwrap();
                d.read_client(i);
                let (ty, body) = read_sealed(&mut d, i, &mut c, &mut ch);
                assert_eq!(ty, resp::INFO);
                // the info, then the machine id an authenticated client gets
                assert!(body.starts_with(&d.info), "{:?}", String::from_utf8_lossy(&body));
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

        /// A handshake whose hello or challenge an attacker changed fails,
        /// and so does one recorded on another connection.
        #[test]
        fn changed_or_replayed_handshakes_are_refused() {
            let (_root, cfg) = auth_daemon("dencdown", "required");
            let mut d = test_daemon(&cfg);
            // the daemon's nonce, its mode or the client's version changed
            // on the way: the prologues differ, the handshake fails
            type Edit<'a> = &'a dyn Fn(&mut Vec<u8>, &mut Vec<u8>);
            let edits: [Edit; 3] = [&|_, a| *a.last_mut().unwrap() ^= 1, &|_, a| a[4] = 0, &|h, _| h[0] = 3];
            for (k, edit) in edits.into_iter().enumerate() {
                d.limiter = auth::Limiter::default();
                let (mut c, i) = attach_tcp(&mut d, &format!("100.64.11.{k}"));
                let r = manual(&mut d, i, &mut c, edit);
                assert_eq!(r.unwrap_err(), auth::err::FAILED.as_bytes(), "edit {k}");
            }
            // a recorded `x` replayed on another connection (another nonce)
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.6");
            let h = hello_bytes();
            let (_, a) = roundtrip(&mut d, i, &mut c, &h);
            let (_, m1) = Initiator::start(&SECRET, &auth::noise_prologue(&h[5..], &a, "laptop")).unwrap();
            let mut x = Vec::new();
            auth::key_exchange_frame(&mut x, "laptop", &m1);
            let (ty, _) = roundtrip(&mut d, i, &mut c, &x);
            assert_eq!(ty, auth::resp::KEY_EXCHANGE);
            let (mut c, i) = attach_tcp(&mut d, "100.64.11.7");
            hello(&mut d, i, &mut c);
            let (ty, p) = roundtrip(&mut d, i, &mut c, &x);
            assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
        }

        /// The live stream and pipelined requests sent with the `x` (before
        /// the `X` came back) still work: the bytes after `x` are records.
        #[test]
        fn requests_pipelined_after_the_key_exchange_are_records() {
            let (_root, cfg) = auth_daemon("dencpipe", "required");
            let mut d = test_daemon(&cfg);
            d.build_info();
            let (mut c, i) = attach_tcp(&mut d, "100.64.12.1");
            let h = hello_bytes();
            let (_, a) = roundtrip(&mut d, i, &mut c, &h);
            let (init, m1) = Initiator::start(&SECRET, &auth::noise_prologue(&h[5..], &a, "laptop")).unwrap();
            let mut b = Vec::new();
            auth::key_exchange_frame(&mut b, "laptop", &m1);
            c.write_all(&b).unwrap();
            d.read_client(i);
            let (ty, m2) = read_answer_of(&mut d, i, &mut c);
            assert_eq!(ty, auth::resp::KEY_EXCHANGE);
            let mut ch = init.finish(&m2).unwrap();
            // subscribe, and a request; the daemon has a sample to send
            let mut reqs = frame(req::SUBSCRIBE, &[0]);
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

    // ------------------------------------------------------------ events

    use crate::proto::events::{self as ev, AgentDetails, AgentSession, EventKind, Job};

    fn subscribe_bytes(flags: u8) -> Vec<u8> {
        let mut b = Vec::new();
        proto::Subscribe::new(flags).frame(&mut b);
        b
    }

    /// One event of each kind, with everything a client may be kept from:
    /// a session's id, place and title, a command line, a waiting
    /// session's alert.
    fn every_kind() -> Vec<EventKind> {
        let mut details = AgentDetails::default();
        details.session = Some("5e55-secret-id".into());
        details.cwd = Some("/home/me/secret-project".into());
        details.repo = Some("/home/me/secret-project".into());
        details.branch = Some("secret-branch".into());
        details.title = Some("secret title".into());
        let mut session = AgentSession::default();
        (session.id, session.kind, session.state, session.pid) = (1, "claude".into(), ev::AgentState::Working, Some(4242));
        (session.model, session.start, session.last) = (Some("opus".into()), Some(100), Some(160));
        session.details = Some(details);
        let in_state = |state: &str| {
            let mut s = session.clone();
            s.state = ev::AgentState::from_name(state);
            s
        };
        let mut l = proto::listening::Listener::new(proto::listening::Proto::Tcp, "127.0.0.1".parse().unwrap(), 8080);
        l.pid = Some(77);
        l.name = "srv".into();
        l.args = Some("srv --password secret-arg".into());
        let mut alert = proto::alerts::Alert::default();
        (alert.rule, alert.subject, alert.since, alert.value) = ("wait".into(), "agents.claude.5e55-sec".into(), 150, Some(120.0));
        alert.msg = "claude session in secret-project (secret title) waiting for input for 2m".into();
        let mut job = Job::default();
        (job.lease, job.label, job.unit) = (Some("L9".into()), "secret-label".into(), Some("secret-unit.service".into()));
        (job.agent, job.repo, job.start) = (Some("secret-agent".into()), Some("/home/me/secret-repo".into()), Some(100));
        let mut ended = job.clone();
        ended.end = Some(200);
        let mut v = vec![
            EventKind::AgentStarted(session.clone()),
            EventKind::AgentWaiting(in_state("idle")),
            EventKind::AgentWorking(session.clone()),
            EventKind::AgentEnded(in_state("recent")),
            EventKind::JobStarted(job),
            EventKind::JobEnded(ended),
            EventKind::ListenerOpened(l.clone()),
            EventKind::ListenerClosed(l),
        ];
        // a build without alerts has none to send (nor the rules to hide
        // a place in one)
        if cfg!(feature = "alerts") {
            v.push(EventKind::AlertFired(alert.clone()));
            let mut cleared = alert;
            (cleared.state, cleared.until) = (proto::alerts::State::Cleared, Some(170));
            v.push(EventKind::AlertCleared(cleared));
        }
        v
    }

    /// The `H` payloads among `frames`.
    fn events_of(frames: &[(u8, Vec<u8>)]) -> Vec<String> {
        frames.iter().filter(|(t, _)| *t == resp::EVENTS).map(|(_, p)| String::from_utf8(p.clone()).unwrap()).collect()
    }

    /// `s` takes one byte of flags: none, or a reserved bit, is Corrupt;
    /// with the events flag the client gets a queue of its view, and a
    /// later `s` without it takes the queue away.
    #[test]
    fn subscribe_takes_its_flags() {
        let (_root, cfg) = test_cfg("devflags");
        let mut d = test_daemon(&cfg);
        d.build_info();
        let mut c = attach(&mut d);
        // the info says it serves both, and it does (events below; `y`: changes_answer_follows_the_stores)
        let (ty, p) = roundtrip(&mut d, 0, &mut c, &frame(req::INFO, b""));
        let info = bedside_proto::info::Info::parse(&p);
        assert!(ty == resp::INFO && info.serves_events() && info.serves_changes(), "{info:?}");
        for bad in [vec![2], vec![1, 0], vec![0x81], vec![0, 0]] {
            let mut b = Vec::new();
            let at = proto::begin(&mut b, req::SUBSCRIBE);
            b.extend_from_slice(&bad);
            proto::end(&mut b, at);
            let (ty, p) = roundtrip(&mut d, 0, &mut c, &b);
            assert_eq!((ty, p.as_slice()), (resp::ERR, &b"Corrupt"[..]), "{bad:?}");
            assert!(!d.clients[0].subscribed && d.clients[0].events.is_none());
        }
        let (ty, _) = roundtrip(&mut d, 0, &mut c, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        assert_eq!(ty, resp::DIRECTORY);
        assert_eq!(d.clients[0].events.as_ref().map(|q| q.view), Some(View { details: true, args: true }), "a local client sees everything");
        assert!(d.feed.is_some(), "the sources are looked at from the subscribe on");
        let (ty, _) = roundtrip(&mut d, 0, &mut c, &subscribe_bytes(0));
        assert_eq!(ty, resp::DIRECTORY);
        assert!(d.clients[0].events.is_none());
        // a flags byte of 0 is a plain subscribe too
        let (ty, _) = roundtrip(&mut d, 0, &mut c, &frame(req::SUBSCRIBE, &[0]));
        assert_eq!(ty, resp::DIRECTORY);
        assert!(d.clients[0].events.is_none());
        // nobody asks any more: the next pass lets the sources go
        d.event_pass();
        assert!(d.feed.is_none());
    }

    /// What each connection is told follows its view: the local socket and
    /// a token's encrypted session get the details and command lines
    /// ("auto"), a TCP client of a daemon with auth off gets neither, nor a
    /// waiting session's place in its alert; settings narrow them.
    #[cfg(feature = "net")]
    #[test]
    fn events_follow_each_connections_view() {
        let secrets = [
            "5e55-secret-id", "secret-project", "secret-branch", "secret title", "secret-arg", "5e55-sec", "secret-agent", "secret-repo", "secret-label",
            "secret-unit",
        ];
        let kinds = every_kind();
        let check = |text: &str, open: bool, what: &str| {
            let got = ev::parse(text.as_bytes()).unwrap().events;
            assert_eq!(got.len(), kinds.len(), "{what}: every event: {text}");
            for s in secrets {
                assert_eq!(text.contains(s), open, "{what}: {s} in {text}");
            }
            // without details the session is still told apart by its id
            assert!(text.contains("ev=agent.started\tid=1\tkind=claude\tstate=working\tpid=4242"), "{what}: {text}");
            // a job's label: its own, or "job N" (the same in every view
            // without details)
            let label = if open { "secret-label".to_string() } else { crate::links::job_label("L9") };
            assert!(text.contains(&format!("ev=job.started\tlease=L9\tlabel={label}\t")), "{what}: {text}");
            if !open && cfg!(feature = "alerts") {
                assert!(text.contains("subject=agents.claude\t") && text.contains("msg=claude session waiting for input for 2m"), "{what}: {text}");
            }
        };
        // required: the local socket, and a token's session
        let (_root, cfg) = auth_daemon("devview", "required");
        let mut d = test_daemon(&cfg);
        d.build_info();
        let mut local = attach(&mut d);
        let (ty, _) = roundtrip(&mut d, 0, &mut local, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        assert_eq!(ty, resp::DIRECTORY);
        let (mut tcp, i) = attach_tcp(&mut d, "100.64.0.9");
        let mut ch = login(&mut d, i, &mut tcp, "laptop", &SECRET).unwrap();
        let (ty, _) = sealed_roundtrip(&mut d, i, &mut tcp, &mut ch, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        assert_eq!(ty, resp::DIRECTORY);
        assert_eq!(d.clients[i].events.as_ref().map(|q| q.view), Some(View { details: true, args: true }));
        d.deliver(&kinds);
        check(&events_of(&drain(&mut d, 0, &mut local))[0], true, "local");
        let mut f = read_sealed(&mut d, i, &mut tcp, &mut ch);
        while f.0 != resp::EVENTS {
            f = read_sealed(&mut d, i, &mut tcp, &mut ch);
        }
        check(&String::from_utf8(f.1).unwrap(), true, "token");
        // auth off: the safe view
        let (_root2, mut cfg2) = test_cfg("devviewoff");
        cfg2.auth = "off".into();
        let mut d2 = test_daemon(&cfg2);
        d2.build_info();
        let (mut open, j) = attach_tcp(&mut d2, "100.64.0.10");
        assert_eq!(hello(&mut d2, j, &mut open).0, Mode::Off);
        let (ty, _) = roundtrip(&mut d2, j, &mut open, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        assert_eq!(ty, resp::DIRECTORY);
        assert_eq!(d2.clients[j].events.as_ref().map(|q| q.view), Some(View { details: false, args: false }));
        d2.deliver(&kinds);
        check(&events_of(&drain(&mut d2, j, &mut open))[0], false, "auth off");
        // agent_details = "none" keeps the details from the local socket
        // too; proc_args = "all" gives command lines to everyone
        let (_root3, mut cfg3) = test_cfg("devviewset");
        (cfg3.agent_details, cfg3.proc_args, cfg3.auth) = ("none".into(), "all".into(), "off".into());
        let mut d3 = test_daemon(&cfg3);
        d3.build_info();
        let mut c = attach(&mut d3);
        roundtrip(&mut d3, 0, &mut c, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        let (mut t3, k) = attach_tcp(&mut d3, "100.64.0.11");
        hello(&mut d3, k, &mut t3);
        roundtrip(&mut d3, k, &mut t3, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        assert_eq!(d3.clients[0].events.as_ref().map(|q| q.view), Some(View { details: false, args: true }));
        assert_eq!(d3.clients[k].events.as_ref().map(|q| q.view), Some(View { details: false, args: true }));
    }

    /// A subscriber without the flag gets exactly the bytes it got before
    /// events existed: those of a subscriber with events, less the `H`
    /// frames. The sockets come from the system (one this test opens
    /// and closes), the rest is injected.
    #[test]
    fn subscribers_without_events_see_the_same_bytes() {
        let (_root, cfg) = test_cfg("devbytes");
        let mut d = test_daemon(&cfg);
        d.build_info();
        let t = sys::now();
        d.tick(t).unwrap();
        let mut plain = attach(&mut d);
        let mut with = attach(&mut d);
        plain.write_all(&subscribe_bytes(0)).unwrap();
        with.write_all(&subscribe_bytes(proto::SUBSCRIBE_EVENTS)).unwrap();
        d.read_client(0);
        d.read_client(1);
        let sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        let mut sock = Some(sock);
        let read_all = |d: &mut Daemon, i: usize, c: &mut LocalStream| -> Vec<u8> {
            d.clients[i].flush();
            c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
            let mut got = Vec::new();
            let mut buf = vec![0u8; 1 << 16];
            while let Ok(n) = c.read(&mut buf) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            got
        };
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for k in 1..=4 {
            if k == 3 {
                sock = None;
            }
            // the sockets are read again at this tick
            d.feed.as_mut().unwrap().listening_ns = 0;
            d.tick(t + k).unwrap();
            if k == 2 {
                d.deliver(&every_kind());
            }
            a.extend(read_all(&mut d, 0, &mut plain));
            b.extend(read_all(&mut d, 1, &mut with));
        }
        drop(sock);
        let mut rest = &b[..];
        let mut without_y = Vec::new();
        let mut ys = Vec::new();
        while let Ok(Some(n)) = proto::frame_size(rest, usize::MAX) {
            if rest[4] == resp::EVENTS {
                ys.push(String::from_utf8(rest[5..n].to_vec()).unwrap());
            } else {
                without_y.extend_from_slice(&rest[..n]);
            }
            rest = &rest[n..];
        }
        assert!(rest.is_empty());
        assert_eq!(without_y, a, "the same bytes, less the events");
        assert!(!a.is_empty() && !ys.is_empty());
        let all: Vec<ev::Event> = ys.iter().flat_map(|y| ev::parse(y.as_bytes()).unwrap().events).collect();
        let mine = |e: &ev::Event, open: bool| match &e.kind {
            EventKind::ListenerOpened(l) if open => l.port == port && l.pid == Some(std::process::id()),
            EventKind::ListenerClosed(l) if !open => l.port == port && l.pid == Some(std::process::id()),
            _ => false,
        };
        assert!(all.iter().any(|e| mine(e, true)), "the socket opened: {ys:?}");
        assert!(all.iter().any(|e| mine(e, false)), "the socket closed: {ys:?}");
        assert!(all.iter().filter(|e| matches!(e.kind, EventKind::JobStarted(_))).count() == 1);
    }

    /// A subscriber that stops reading: its samples back up as before,
    /// its events wait in a bounded queue, which overflows into one
    /// `resync` that goes out (before the newer events) once it reads
    /// again.
    #[test]
    fn a_subscriber_that_stops_reading_gets_one_resync() {
        use super::super::events::{HOLD_OUT, QUEUE_BYTES};
        let (_root, cfg) = test_cfg("devslow");
        let mut d = test_daemon(&cfg);
        d.build_info();
        let mut c = attach(&mut d);
        roundtrip(&mut d, 0, &mut c, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        let big = |i: usize| -> Vec<EventKind> {
            (0..16)
                .map(|k| {
                    let mut j = Job::default();
                    (j.lease, j.label) = (Some(format!("L{i}.{k}")), "x".repeat(1000));
                    EventKind::JobStarted(j)
                })
                .collect()
        };
        // ~16 KB a pass; nothing read: the output passes HOLD_OUT, then
        // the queue its bound
        // (the socket's own buffer takes some first: more on Linux)
        let mut passes = 0;
        while d.clients[0].events.as_ref().unwrap().waiting().2 == 0 {
            assert!(passes < 4000, "the queue never overflowed");
            d.deliver(&big(passes));
            d.clients[0].flush();
            passes += 1;
        }
        // and a few more after it
        for _ in 0..8 {
            d.deliver(&big(passes));
            d.clients[0].flush();
            passes += 1;
        }
        assert!(passes > (HOLD_OUT + QUEUE_BYTES) / 16_500, "overflowed after {passes} passes");
        let (n, _, dropped) = d.clients[0].events.as_ref().unwrap().waiting();
        assert!(dropped > 0, "the queue overflowed");
        assert!(d.clients[0].pending() < HOLD_OUT + 32_000, "events stopped at the hold: {}", d.clients[0].pending());
        // reading again: everything sent, then the resync, then what came after
        c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
        let mut raw = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        for _ in 0..2000 {
            d.clients[0].flush();
            while let Ok(n @ 1..) = c.read(&mut buf) {
                raw.extend_from_slice(&buf[..n]);
                d.clients[0].flush();
            }
            if d.clients[0].pending() == 0 && d.clients[0].events.as_ref().unwrap().waiting() == (0, 0, 0) {
                break;
            }
            d.deliver(&Vec::new());
        }
        let mut got = Vec::new();
        let mut rest = &raw[..];
        while let Ok(Some(n)) = proto::frame_size(rest, usize::MAX) {
            got.push((rest[4], rest[5..n].to_vec()));
            rest = &rest[n..];
        }
        assert!(rest.is_empty());
        let events: Vec<ev::Event> = events_of(&got).iter().flat_map(|y| ev::parse(y.as_bytes()).unwrap().events).collect();
        let r = events.iter().position(|e| matches!(e.kind, EventKind::Resync { .. })).expect("a resync");
        assert_eq!(events.iter().filter(|e| matches!(e.kind, EventKind::Resync { .. })).count(), 1);
        let EventKind::Resync { dropped: told } = events[r].kind else { unreachable!() };
        assert_eq!(told, dropped);
        assert_eq!(events.len() - 1 + told as usize, passes * 16, "every event either sent or counted as dropped");
        assert_eq!(events.len() - r - 1, n, "after it, the events queued since");
        assert!(!d.clients[0].dead, "a subscriber is not dropped for its events");
    }
}

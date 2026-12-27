//! The requests: the authentication gate and the answer to each request
//! type.
use super::Daemon;
use super::conn::Gate;
#[cfg(feature = "net")]
use super::conn::make_token_room;
use super::events::{Queue, View};
use crate::auth::{self, Mode};
use crate::config::Config;
use crate::proto::{self, check_query, req, resp};
use crate::{elog, procs, sys};
#[cfg(feature = "net")]
use std::net::{IpAddr, Ipv4Addr};

/// What the `[api]` disclosure settings (`proc_args`, `proc_env`) know of
/// a connection: from the session it actually negotiated, not from the
/// config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Session {
    /// the local socket or named pipe (the CLI, the TUI, `connect --stdio`)
    pub(super) local: bool,
    /// TCP, authenticated with a token, over the encrypted session the
    /// token sets up (false: `auth = "off"`)
    pub(super) authenticated: bool,
    pub(super) read_only_pipe: bool,
}

/// Whether a disclosure setting gives the session `s` its details:
/// "auto" (the default) to local clients and to authenticated TCP clients
/// (whose sessions are encrypted); "local" to local clients; "all" to everyone; "none" to no
/// one. `env` (`proc_env`): "all" still keeps environment variables from
/// a client that has not authenticated, as they hold secrets more often
/// than command lines do. An unknown value (the config refuses them) is
/// "auto".
pub(super) fn disclose(setting: &str, s: Session, env: bool) -> bool {
    let Session { local, authenticated, read_only_pipe } = s;
    if read_only_pipe {
        return false; // even `proc_args = "all"` cannot opt other users in
    }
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

/// Positive list for the shared Windows service. A future request starts
/// privileged. Only the canonical zero-name LISTENING form is a plain read.
fn reader_request(ty: u8, payload: &[u8]) -> bool {
    match ty {
        req::INFO | req::SUBSCRIBE | req::QUERY | req::PROCS | req::SENSORS | req::CHANGES | req::NAMES | req::MARKS | req::TOP_PROCS => true,
        req::LISTENING => payload == [0, 0],
        _ => false,
    }
}

/// Cap retained `Daemon::query_res` capacity after answering a `QUERY` so a
/// single oversized request does not pin tens of MiB of RSS until the idle
/// cache sweep runs.
const QUERY_RES_KEEP_BYTES: usize = 4 << 20;

fn query_res_bytes(res: &proto::QueryResult) -> usize {
    res.series.iter().map(|s| s.aggs.capacity() * std::mem::size_of::<proto::Agg>()).sum()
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
    super::clear_text_buf(buf);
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
    /// `[api] auth` unset and no tokens file at start (so a loopback
    /// listener without authentication): once the file exists, require
    /// tokens from here on, as a restart would, and drop the TCP clients
    /// that came in without one. False: the file is there but cannot be
    /// used, so no TCP client may be served.
    pub(super) fn adopt_tokens(&mut self) -> bool {
        if !cfg!(feature = "net") || self.mode != Mode::Off || !self.cfg.auth.is_empty() || self.cfg.listen.is_empty() {
            return true;
        }
        let path = &self.cfg.tokens;
        if path.as_os_str().is_empty() || std::fs::symlink_metadata(path).is_err() {
            return true;
        }
        match auth::Tokens::load(path) {
            Ok(t) => {
                elog!("auth: {} exists now: TCP clients need a token from here on", path.display());
                self.mode = Mode::Required;
                self.tokens = Some(t);
                for c in self.clients.iter_mut().filter(|c| c.tcp) {
                    c.dead = true;
                }
                self.build_info();
                true
            }
            Err(e) => {
                let now = sys::mono_ns();
                if self.tokens_check_ns == 0 || now.saturating_sub(self.tokens_check_ns) >= super::TOKENS_CHECK_NS {
                    self.tokens_check_ns = now;
                    elog!("auth: {e}; no TCP client is served until it is fixed");
                }
                false
            }
        }
    }

    /// Re-read the tokens file if it changed, and drop the connections
    /// whose token is no longer in it, or is there with another secret.
    pub(super) fn refresh_tokens(&mut self) {
        let Some(t) = self.tokens.as_mut() else { return };
        match t.refresh() {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => elog!("auth: {e}; no client can authenticate until it is fixed"),
        }
        for c in &mut self.clients {
            if !c.user.is_empty() && t.find(&c.user) != c.secret.as_ref() {
                elog!("auth: closing a connection of {} (token revoked or changed)", c.user);
                c.dead = true;
            }
        }
    }

    /// CPU power (or whole-system battery draw when discharging, or
    /// battery-calibrated AC estimate when plugged in without RAPL/EMI) for
    /// the Linux and Windows per-process energy estimate.
    pub(super) fn cpu_watts(&self) -> Option<f64> {
        ["p.pkg", "p.apu.cpu", "p.cpu"].iter().find_map(|n| crate::collect::sval(&self.reg, &self.sample, self.reg.find(n)?)).or_else(|| {
            let id = self.reg.find("batt.w")?;
            let bw = crate::collect::sval(&self.reg, &self.sample, id)?;
            if bw < -0.05 {
                Some(-bw)
            } else if let Some((base, slope, gpu_slope)) = self.power_est.fit_full()
                && let Some(cpu) = self.reg.find("cpu").and_then(|cid| crate::collect::sval(&self.reg, &self.sample, cid))
            {
                let gpu = self
                    .reg
                    .list
                    .iter()
                    .enumerate()
                    .find(|(_, s)| crate::energy::is_gpu_util(&s.name))
                    .and_then(|(id, _)| crate::collect::sval(&self.reg, &self.sample, id as u32))
                    .unwrap_or(0.0);
                Some(crate::energy::PowerEst::eval_with_gpu(base, slope, gpu_slope, cpu, gpu))
            } else {
                None
            }
        })
    }

    /// Answer a process request. A cold start (nobody asked in the last
    /// 10 s) scans once and answers without rates (window=0); clients ask
    /// again a second later. The daemon never sleeps for a client.
    /// A pid list or a name answers only those processes; Err: the request
    /// is malformed or the list too long.
    fn answer_procs(&mut self, session: Session, payload: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        let req = proto::procs::decode_request(payload).map_err(|_| "Corrupt")?;
        let key = match procs::Key::from_u8(req.key) {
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
            #[cfg(windows)]
            self.procs.fill_win_gpu(self.col.generic_gpu(), self.col.npu());
        } else if self.procs.due(now, 0) {
            // a request before the next tick: fresh rates
            let mean = self.procs_w.take(self.cpu_watts());
            self.procs.scan_with_gpu(now, mean, self.col.nvml());
            #[cfg(windows)]
            self.procs.fill_win_gpu(self.col.generic_gpu(), self.col.npu());
        }
        self.procs_until_ns = sys::mono_ns() + 10_000_000_000;
        let args = disclose(&self.cfg.proc_args, session, false);
        let o = procs::Opts { key, n: usize::from(req.n).max(1), args };
        text_frame(&mut self.text_buf, out, resp::PROCS, |s| match req.name.as_str() {
            "" => self.procs.write_pids(s, o, &req.pids),
            name => self.procs.write_named(s, o, name),
        });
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
            (auth::req::KEY_EXCHANGE, Gate::Challenged(nonce)) => self.key_exchange(ci, nonce, payload, out, now),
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
    fn key_exchange(&mut self, ci: usize, nonce: auth::Nonce, payload: &[u8], out: &mut Vec<u8>, now: u64) -> Result<bool, &'static str> {
        let ip = self.clients[ci].peer.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        // one handshake per nonce: a failure closes the connection
        // (a source past its attempts a second does not get here: `answer`
        // holds its request back)
        let parsed = auth::parse_key_exchange(payload).ok();
        self.refresh_tokens();
        let secret = match (parsed, &self.tokens) {
            (Some((name, _)), Some(t)) => t.find(name).copied(),
            _ => None,
        };
        let session = parsed.and_then(|(name, msg)| {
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
        if let (Some((msg2, ch)), Some((name, _))) = (session, parsed) {
            c.open();
            let at = proto::begin(out, auth::resp::KEY_EXCHANGE);
            out.extend_from_slice(&msg2);
            proto::end(out, at);
            c.user = name.to_string();
            c.secret = secret;
            c.sec_next = Some(ch);
            if self.limiter.login(name, ip, now) {
                elog!("auth: {name} from {ip}");
            }
            make_token_room(&mut self.clients, ci);
            return Ok(true);
        }
        c.close(now);
        let who = parsed.map_or_else(|| "(malformed key exchange)".to_string(), |(name, _)| format!("as \"{}\"", auth::log_name(name)));
        match self.limiter.fail(ip, now) {
            auth::Fail::Log(n) => elog!("auth: failed attempt from {ip} {who} ({n} in the last 10 min)"),
            auth::Fail::Quiet => {}
        }
        Err(if parsed.is_none() { auth::err::CORRUPT } else { auth::err::FAILED })
    }

    /// What changed since `cursor` (`y`), and a new cursor.
    pub(super) fn changes_since(&mut self, cursor: &proto::changes::Cursor) -> proto::changes::Changes {
        use proto::changes::Changes;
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
        c.history_from = match since {
            Some(f) => first.map(|_| f),
            None => first,
        };
        c
    }

    pub(super) fn info_frame(&self, session: Session, diagnostic: bool, out: &mut Vec<u8>) {
        let at = proto::begin(out, resp::INFO);
        if session.read_only_pipe {
            for line in self.info.split_inclusive(|&b| b == b'\n') {
                if !line.starts_with(b"storage_cfg=") {
                    out.extend_from_slice(line);
                }
            }
        } else {
            out.extend_from_slice(&self.info);
        }
        if session.local {
            out.extend_from_slice(b"clients=");
            out.extend_from_slice(self.client_counts().as_bytes());
            out.push(b'\n');
            if diagnostic {
                out.extend_from_slice(b"clients.full=1\n");
            }
        }
        if let Some(id) = &self.machine_id
            && send_machine_id(session)
        {
            out.extend_from_slice(b"machine_id=");
            out.extend_from_slice(id.as_bytes());
            out.push(b'\n');
        }
        proto::end(out, at);
    }

    /// Answer `n` (`SENSORS`), reusing a cached `Rc<String>` within
    /// `SENSORS_TTL_NS` (2 s) unless the daemon has transitioned from unprimed
    /// (`t == 0`) to a real sample.
    fn answer_sensors(&mut self) -> std::rc::Rc<String> {
        let now = sys::mono_ns();
        if let Some(c) = &self.sensors_cache
            && now.saturating_sub(c.at_ns) < super::SENSORS_TTL_NS
            && (c.sample_t != 0 || self.sample.t == 0)
        {
            return std::rc::Rc::clone(&c.text);
        }
        use std::fmt::Write as _;
        let cap = self.sensors_cache.as_ref().map_or(2048, |c| c.text.len());
        let mut s = String::with_capacity(cap);
        let _ = write!(s, "t={}\n\n", self.sample.t);
        self.col.sensor_list(&self.reg, &self.sample, &mut s);
        if let Some(c) = &self.custom {
            c.sensor_list(&self.reg, &self.sample, &mut s);
        }
        let text = std::rc::Rc::new(s);
        self.sensors_cache = Some(super::SensorsCache { at_ns: sys::mono_ns(), sample_t: self.sample.t, text: std::rc::Rc::clone(&text) });
        text
    }

    /// Answer one request into `out`; Err(name) becomes an 'E' frame.
    pub(super) fn handle(&mut self, ci: usize, ty: u8, payload: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
        if self.gate(ci, ty, payload, out)? {
            return Ok(());
        }
        if self.clients[ci].read_only_pipe && !reader_request(ty, payload) {
            return Err("AdminRequired");
        }
        match ty {
            req::INFO => {
                no_payload(payload)?;
                self.info_frame(self.clients[ci].session(), false, out);
            }
            req::SUBSCRIBE => {
                let sub = proto::Subscribe::decode(payload).map_err(|_| "Corrupt")?;
                self.clients[ci].subscribed = true;
                if sub.events() {
                    let s = self.clients[ci].session();
                    let view = View { args: disclose(&self.cfg.proc_args, s, false) };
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
                self.db.query_into(&self.reg, &names, start, stop, step, &mut self.query_res);
                self.query_res_last_ns = sys::mono_ns();
                let res = proto::history_frame(out, &self.query_res, Some(&raw)).map_err(|_| proto::err::TOO_LARGE);
                if query_res_bytes(&self.query_res) > QUERY_RES_KEEP_BYTES {
                    self.query_res.clear_and_shrink();
                    sys::release_heap();
                }
                res?;
            }
            req::PROCS => {
                let session = self.clients[ci].session();
                self.answer_procs(session, payload, out)?;
            }
            req::SENSORS => {
                no_payload(payload)?;
                let text = self.answer_sensors();
                let at = proto::begin(out, resp::SENSORS);
                out.extend_from_slice(text.as_bytes());
                proto::end(out, at);
            }
            req::LISTENING => {
                let session = self.clients[ci].session();
                let args = disclose(&self.cfg.proc_args, session, false);
                let names = proto::listening::decode_request(payload).map_err(|_| "Corrupt")?;
                // only the variables asked for, where proc_env allows
                let env_ok = disclose(&self.cfg.proc_env, session, true);
                let text = self.listening.answer(args, &names, env_ok)?;
                let at = proto::begin(out, resp::LISTENING);
                out.extend_from_slice(text.as_bytes());
                proto::end(out, at);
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
            req::NAMES => {
                proto::check_request(ty, payload)?;
                let (start, stop) = proto::decode_names_request(payload).map_err(|_| "Corrupt")?;
                proto::names_frame(out, &self.db.names_in(&self.reg, start, stop));
            }
            req::MARKS => {
                proto::check_request(ty, payload)?;
                let (start, stop) = proto::marks::decode_request(payload).map_err(|_| "Corrupt")?;
                let list = self.marks.within(start, stop);
                text_frame(&mut self.text_buf, out, resp::MARKS, |s| proto::marks::write(s, sys::now(), &list));
            }
            req::ADD_MARK => {
                // writes to the host's disk: never from the network
                if self.clients[ci].tcp {
                    return Err("LocalOnly");
                }
                let text = proto::marks::decode_add(payload).map_err(|_| "Corrupt")?;
                let m = proto::marks::Mark::new(sys::now(), proto::marks::MarkKind::Note).with_text(&text);
                self.marks.add(m.clone());
                self.new_marks.push(proto::events::EventKind::Mark(m.clone()));
                text_frame(&mut self.text_buf, out, resp::MARKS, |s| proto::marks::write(s, m.t, std::slice::from_ref(&m)));
            }
            req::TOP_PROCS => {
                proto::check_request(ty, payload)?;
                let (start, stop) = proto::top_procs::decode_request(payload).map_err(|_| "Corrupt")?;
                let snaps = self.top_store.as_ref().map_or_else(Vec::new, |st| st.query(start, stop));
                text_frame(&mut self.text_buf, out, resp::TOP_PROCS, |s| proto::top_procs::write(s, sys::now(), &snaps));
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
    use crate::daemon::conn::{AUTH_DEADLINE_NS, Client, MAX_PENDING_PER_SOURCE, PREAUTH_REQ, TCP_SLOTS, add_client, add_peer, sweep_idle};
    use crate::daemon::tests::*;
    use crate::sys::AsRawFd;
    use std::io::{Read, Write};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn system_pipe_reader_allowlist_and_disclosure() {
        let (_root, mut cfg) = test_cfg("pipe_reader");
        cfg.proc_args = "all".into();
        cfg.proc_env = "all".into();
        let mut d = test_daemon(&cfg);
        let _c = attach(&mut d);
        d.clients[0].read_only_pipe = true;
        let session = d.clients[0].session();
        assert!(!send_machine_id(session));
        assert!(!disclose("all", session, false));
        assert!(!disclose("all", session, true));
        for ty in 0..=u8::MAX {
            let allowed = matches!(
                ty,
                req::INFO | req::SUBSCRIBE | req::QUERY | req::PROCS | req::SENSORS | req::LISTENING | req::CHANGES | req::MARKS | req::TOP_PROCS | req::NAMES
            );
            assert_eq!(reader_request(ty, &[0, 0]), allowed, "request {ty}");
        }
        let mut out = Vec::new();
        for ty in [req::RELOAD, req::SET_STORAGE, req::STORAGE, req::ADD_MARK, 255] {
            assert_eq!(d.handle(0, ty, &[], &mut out), Err("AdminRequired"));
        }
        let mut env = Vec::new();
        proto::listening::request_frame(&mut env, &["PATH"]);
        assert_eq!(d.handle(0, req::LISTENING, &env[5..], &mut out), Err("AdminRequired"));
        d.machine_id = Some("not-for-readers".into());
        d.info = b"storage_cfg=1\nproto=4\n".to_vec();
        d.handle(0, req::INFO, &[], &mut out).unwrap();
        assert_eq!(&out[5..], b"proto=4\n");
        out.clear();
        d.handle(0, req::SUBSCRIBE, &[proto::SUBSCRIBE_EVENTS], &mut out).unwrap();
        assert!(!d.clients[0].events.as_ref().unwrap().view.args);

        // Even a privileged client's cached command line must stay hidden.
        let _admin = attach(&mut d);
        let mut pids = Vec::new();
        proto::procs::request_pids_frame(&mut pids, proto::procs::SortKey::Cpu, 1, &[std::process::id()]).unwrap();
        for ci in [1, 0] {
            out.clear();
            d.handle(ci, req::PROCS, &pids[5..], &mut out).unwrap();
            let rows = proto::procs::parse(&out[5..]).unwrap();
            assert_eq!(rows.processes[0].args.is_some(), ci == 1);
        }
    }

    /// A note comes from the local socket only, anyone reads the marks of a
    /// range, and subscribers with events hear of new ones.
    #[test]
    fn marks_are_added_locally_and_read_by_all() {
        use proto::events::EventKind;
        let (_root, mut cfg) = test_cfg("devmarks");
        cfg.auth = "off".into();
        let mut d = test_daemon(&cfg);
        d.build_info();
        assert!(proto::info::Info::parse(&d.info).serves_marks());
        let mut c = attach(&mut d);
        let (mut t, k) = attach_tcp(&mut d, "100.64.0.11");
        hello(&mut d, k, &mut t);
        let mut add = Vec::new();
        proto::marks::add_frame(&mut add, "new\nkernel");
        assert_eq!(roundtrip(&mut d, k, &mut t, &add), (resp::ERR, b"LocalOnly".to_vec()));
        let (ty, p) = roundtrip(&mut d, 0, &mut c, &add);
        let kept = proto::marks::parse(&p).unwrap().marks;
        assert_eq!((ty, kept.len(), kept[0].text.as_str()), (resp::MARKS, 1, "new kernel"));
        // an hour's suspend shows in the clocks of the next sample
        let now = kept[0].t;
        d.mark_suspend(now, d.asleep_ns + 3600 * 1_000_000_000);
        d.mark_suspend(now + 1, d.asleep_ns);
        let mut ask = Vec::new();
        proto::marks::request_frame(&mut ask, now - 1800, now + 1);
        let (ty, p) = roundtrip(&mut d, k, &mut t, &ask);
        let got = proto::marks::parse(&p).unwrap().marks;
        assert_eq!((ty, got.len(), &got[1], got[0].t, got[0].end), (resp::MARKS, 2, &kept[0], now - 3600, Some(now)));
        assert_eq!(d.new_marks, [EventKind::Mark(got[1].clone()), EventKind::Mark(got[0].clone())]);
        // as an event reads back
        let mut s = String::new();
        proto::events::write_line(&mut s, &d.new_marks[1]);
        assert_eq!(proto::events::parse_line(&s).unwrap(), d.new_marks[1]);
        // nobody asked for events
        d.event_pass();
        assert!(d.new_marks.is_empty());
        roundtrip(&mut d, 0, &mut c, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        d.new_marks.push(EventKind::Mark(kept[0].clone()));
        d.event_pass();
        assert!(d.new_marks.is_empty());
        assert!(String::from_utf8_lossy(&d.clients[0].out).contains("ev=mark\tt="));
    }

    /// The disclosure rule: "auto" gives the details to local clients and
    /// to authenticated TCP clients (whose sessions are encrypted);
    /// "local", "all" and "none" keep their meaning; environments never go
    /// to a client that has not authenticated.
    #[test]
    fn disclosure_by_setting_and_session() {
        let ses = |local, authenticated| Session { local, authenticated, read_only_pipe: false };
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
        let ses = |local, authenticated| Session { local, authenticated, read_only_pipe: false };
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

    /// `r` names what was recorded in a range, and refuses an empty one.
    #[test]
    fn names_of_a_time_range() {
        let (_root, cfg) = test_cfg("dnames");
        let mut d = test_daemon(&cfg);
        let id = d.reg.add("x.live", 1) as usize;
        let mut vals = vec![crate::codec::MISSING; d.reg.count()];
        vals[id] = 1;
        let now = sys::now();
        d.db.append(&mut d.reg, now, &vals).unwrap();
        let mut c = attach(&mut d);
        for (start, stop, want) in [(now - 60, now + 1, Some(vec!["x.live".to_string()])), (now - 9000, now - 8000, Some(vec![])), (now, now, None)] {
            let mut b = Vec::new();
            proto::names_request_frame(&mut b, start, stop);
            c.write_all(&b).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            match want {
                Some(w) => assert_eq!((ty, proto::decode_names(&body).unwrap()), (resp::NAMES, w)),
                None => assert_eq!((ty, body.as_slice()), (resp::ERR, &b"BadRange"[..])),
            }
        }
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

    /// `n` (`SENSORS`) reuses a cached `Rc<String>` within `SENSORS_TTL_NS`,
    /// refreshes immediately when transitioning from unprimed `t=0` to a real
    /// sample, refreshes after TTL expiry, and clears on `reload()`.
    #[test]
    fn sensors_request_caches_within_ttl_and_refreshes_after_expiry() {
        let (_root, cfg) = test_cfg("dsensors-cache");
        let mut d = test_daemon(&cfg);

        // Two calls at t=0 return the exact same cached Rc<String>.
        let r0 = d.answer_sensors();
        let r1 = d.answer_sensors();
        assert!(std::rc::Rc::ptr_eq(&r0, &r1), "back-to-back SENSORS should reuse cached Rc");
        assert!(r0.starts_with("t=0\n\n"));

        // Transitioning from unprimed t=0 to a real sample refreshes immediately.
        d.sample.t = 1_700_000_000;
        let r2 = d.answer_sensors();
        assert!(!std::rc::Rc::ptr_eq(&r1, &r2));
        assert!(r2.starts_with("t=1700000000\n\n"));

        // Subsequent calls within TTL reuse r2 even as sample.t ticks forward.
        d.sample.t = 1_700_000_001;
        let r3 = d.answer_sensors();
        assert!(std::rc::Rc::ptr_eq(&r2, &r3), "SENSORS within TTL should hit cache");

        // Simulating TTL expiry forces a fresh scan with the new timestamp.
        d.sensors_cache.as_mut().unwrap().at_ns = d.sensors_cache.as_ref().unwrap().at_ns.saturating_sub(crate::daemon::SENSORS_TTL_NS);
        let r4 = d.answer_sensors();
        assert!(!std::rc::Rc::ptr_eq(&r3, &r4), "SENSORS after TTL expiry must refresh");
        assert!(r4.starts_with("t=1700000001\n\n"));

        // reload() clears the cache.
        d.reload().unwrap();
        assert!(d.sensors_cache.is_none());
        let r5 = d.answer_sensors();
        assert!(!std::rc::Rc::ptr_eq(&r4, &r5));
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
            let want = if !want_env { EnvStatus::Withheld } else { EnvStatus::Sent };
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
        let (_root, cfg) = test_cfg("dcheckreq");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        let mut good: Vec<Vec<u8>> = Vec::new();
        let mut b = Vec::new();
        for ty in [req::INFO, req::SENSORS] {
            proto::empty_frame(&mut b, ty);
        }
        proto::query_frame(&mut b, 1_800_000_000, 1_800_000_060, 10, &["cpu"]);
        proto::procs::request_pids_frame(&mut b, proto::procs::SortKey::Mem, 3, &[1]).unwrap();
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

    /// `y` on a daemon: a first answer is full and spans what the store
    /// keeps; a cursor then follows a late write.
    #[cfg(feature = "storage")]
    #[test]
    fn changes_answer_follows_the_stores() {
        use proto::changes::{Cursor, decode_request, parse};
        let (_root, cfg) = test_cfg("dchanges");
        let now = sys::now();
        let mut d = test_daemon(&cfg);
        // the journal as started at `now`: the daemon's own start may come
        // a second later, and its start lines would be the frontiers then
        *d.changes.borrow_mut() = crate::changes::Journal::open(None, now);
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
        assert!(decode_request(first.cursor.as_bytes()).is_ok());
        // a sample, and a late write two hours back
        let vals = vec![1; d.reg.count()];
        d.db.append(&mut d.reg, now, &vals).unwrap();
        let second = ask(&mut d, &mut c, &first.cursor);
        assert!(!second.full && second.history_from == Some(now) && second.history_oldest[0] == Some(now - now.rem_euclid(3600)), "{second:?}");
        crate::changes::note(&Some(d.changes.clone()), now - 7200, now - 7200);
        let third = ask(&mut d, &mut c, &second.cursor);
        assert_eq!(third.history_from, Some(now - 7200));
        // a cursor of another daemon
        let mut alien = *third.cursor.as_bytes();
        alien[1] ^= 1;
        let alien = Cursor::from_bytes(alien);
        assert!(ask(&mut d, &mut c, &alien).full);
        let (ty, p) = roundtrip(&mut d, 0, &mut c, &frame(req::CHANGES, &[0; 39]));
        assert_eq!((ty, p.as_slice()), (resp::ERR, &b"Corrupt"[..]));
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

    /// One frame from an encrypted daemon, keeping any trailing plaintext in `plain`.
    #[cfg(feature = "net")]
    fn read_sealed_from(d: &mut Daemon, i: usize, c: &mut LocalStream, ch: &mut bedside_client::secure::Channel, plain: &mut Vec<u8>) -> (u8, Vec<u8>) {
        c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
        let mut buf = vec![0u8; 1 << 16];
        for _ in 0..500 {
            if let Ok(Some(n)) = proto::frame_size(plain, proto::MAX_FRAME as usize) {
                let frame = (plain[4], plain[5..n].to_vec());
                plain.drain(..n);
                return frame;
            }
            d.clients[i].flush();
            if let Ok(n) = c.read(&mut buf) {
                ch.push(&buf[..n]);
                ch.open(plain, usize::MAX).unwrap();
            }
        }
        panic!("no answer");
    }

    /// One frame from an encrypted daemon.
    #[cfg(feature = "net")]
    fn read_sealed(d: &mut Daemon, i: usize, c: &mut LocalStream, ch: &mut bedside_client::secure::Channel) -> (u8, Vec<u8>) {
        read_sealed_from(d, i, c, ch, &mut Vec::new())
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

    /// Regression: failed attempts from an address made the daemon refuse
    /// the next ones from it, with the right key too, for up to minutes:
    /// anyone behind the same address could lock a client out. Now a source
    /// past its handshakes a second only waits for the next second.
    #[cfg(feature = "net")]
    #[test]
    fn failed_attempts_never_refuse_the_right_key() {
        let (_root, cfg) = auth_daemon("dauthrl", "required");
        let mut d = test_daemon(&cfg);
        for _ in 0..7 {
            let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
            let (ty, p) = login(&mut d, i, &mut c, "laptop", &[1; 32]).unwrap_err();
            assert_eq!((ty, p.as_slice()), (resp::ERR, auth::err::FAILED.as_bytes()));
            d.clients.clear();
        }
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.20");
        assert!(login(&mut d, i, &mut c, "laptop", &SECRET).is_ok());
        // a source that used up its second
        d.limiter = auth::Limiter::default();
        let ip: IpAddr = "100.64.0.22".parse().unwrap();
        let now = sys::mono_ns();
        let can_shift = now >= 1_000_000_000;
        let t0 = if can_shift { now.saturating_add(60_000_000_000) } else { now };
        while d.limiter.attempt(ip, t0).is_ok() {}
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.22");
        let h = hello_bytes();
        let (_, a) = roundtrip(&mut d, i, &mut c, &h);
        let prologue = auth::noise_prologue(&h[5..], &a, "laptop");
        let (init, m1) = bedside_client::secure::Initiator::start(&SECRET, &prologue).unwrap();
        let mut x = Vec::new();
        auth::key_exchange_frame(&mut x, "laptop", &m1);
        c.write_all(&x).unwrap();
        d.read_client(i);
        let polled = vec![sys::PollFd { fd: 0, events: 0, revents: 0 }; i + 1];
        if sys::mono_ns() < t0 + 1_000_000_000 {
            assert_eq!((d.clients[i].held_ns, d.clients[i].pending()), (t0 + 1_000_000_000, 0), "waits, not refused");
            // Still held while the second has not elapsed.
            d.serve_clients(&polled, u64::MAX);
            assert_eq!((d.clients[i].held_ns, d.clients[i].pending()), (t0 + 1_000_000_000, 0));
        }
        if can_shift {
            // Shift the exhausted second 1 s into the past (equivalent to
            // advancing `mono_ns` past `t0 + 1 s` without sleeping 1 s).
            let prev_sec = sys::mono_ns().saturating_sub(1_000_000_000);
            d.limiter = auth::Limiter::default();
            while d.limiter.attempt(ip, prev_sec).is_ok() {}
            assert_eq!(d.limiter.attempt(ip, prev_sec + 999_999_999), Err(prev_sec + 1_000_000_000));
            d.clients[i].held_ns = prev_sec + 1_000_000_000;
        } else {
            while sys::mono_ns() < t0 + 1_000_000_000 {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        // what the loop does once the time is up, with nothing new to read
        d.serve_clients(&polled, u64::MAX);
        let (ty, m2) = read_answer_of(&mut d, i, &mut c);
        assert_eq!(ty, auth::resp::KEY_EXCHANGE);
        assert!(init.finish(&m2).is_ok());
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

    /// Regression: a name given another secret kept the connections made
    /// with the old one.
    #[cfg(feature = "net")]
    #[test]
    fn a_replaced_secret_ends_the_connections_made_with_the_old_one() {
        let (_root, cfg) = auth_daemon("dauthrot", "required");
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "100.64.0.42");
        login(&mut d, i, &mut c, "laptop", &SECRET).unwrap();
        let write = |names: &[(&str, u8)]| {
            let t: Vec<_> = names.iter().map(|(n, b)| auth::Token { name: n.to_string(), secret: [*b; 32], extra: String::new() }).collect();
            auth::write_tokens(&cfg.tokens, &t).unwrap();
        };
        write(&[("laptop", 0x5a), ("phone", 7)]);
        d.refresh_tokens();
        assert!(!d.clients[i].dead, "another token changes nothing for this one");
        write(&[("laptop", 9), ("phone", 7), ("tv", 8)]);
        d.refresh_tokens();
        assert!(d.clients[i].dead);
    }

    /// Regression: with `[api] auth` unset and no tokens file at start, a
    /// loopback listener stayed open to everybody after the first `token
    /// add`, until a restart.
    #[cfg(feature = "net")]
    #[test]
    fn a_tokens_file_that_appears_is_required_from_then_on() {
        let (_root, mut cfg) = auth_daemon("dauthnew", "");
        cfg.listen = vec!["127.0.0.1:0".into()];
        let file = std::fs::read(&cfg.tokens).unwrap();
        std::fs::remove_file(&cfg.tokens).unwrap();
        let mut d = test_daemon(&cfg);
        let (mut c, i) = attach_tcp(&mut d, "127.0.0.1");
        assert_eq!(hello(&mut d, i, &mut c).0, Mode::Off);
        let _local = attach(&mut d);
        assert!(d.adopt_tokens() && d.mode == Mode::Off, "no file yet");
        // a file that cannot be used: nobody is served over TCP
        std::fs::write(&cfg.tokens, "nonsense\n").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&cfg.tokens, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        assert!(!d.adopt_tokens());
        std::fs::write(&cfg.tokens, file).unwrap();
        assert!(d.adopt_tokens());
        assert_eq!(d.mode, Mode::Required);
        assert!(d.clients[0].dead && !d.clients[1].dead, "the TCP client goes, the local one stays");
        assert!(String::from_utf8_lossy(&d.info).contains("\nauth=required\n"));
        let (mut c, i) = attach_tcp(&mut d, "127.0.0.1");
        assert!(login(&mut d, i, &mut c, "laptop", &SECRET).is_ok());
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
        // auth off: only the limit on all of a source's connections
        let mut clients = Vec::new();
        for k in 0..20 {
            let (_far, b) = pair_stream();
            add_peer(&mut clients, b, true, ip("100.64.0.66"), Mode::Off, k).unwrap();
        }
        assert_eq!(clients.len(), 20);
    }

    /// Regression (review of #109): with authenticated subscribers, an
    /// older legitimate handshake and six pending connections from one
    /// attacker filling the slots; the attacker's seventh was within its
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
        for k in 0..TCP_SLOTS as u64 - 7 {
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
            assert!(d.clients.len() <= TCP_SLOTS);
        }
        let from = |d: &Daemon, s: &str| d.clients.iter().filter(|c| c.peer.map(auth::source_key) == key(s)).count();
        assert_eq!(d.clients.len(), TCP_SLOTS);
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
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(d.clients[0].closing);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let ready = std::sync::Arc::new(AtomicBool::new(false));
        let s1 = stop.clone();
        let r1 = ready.clone();
        let w = c.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            let junk = vec![0x41u8; 1 << 16];
            let t = std::time::Instant::now();
            while !s1.load(Relaxed) && t.elapsed().as_secs() < 3 {
                if (&w).write_all(&junk).is_err() {
                    break;
                }
                r1.store(true, Relaxed);
            }
        });
        let wait_t0 = std::time::Instant::now();
        #[cfg(unix)]
        {
            let mut prev = 0;
            let mut stable = 0u8;
            while wait_t0.elapsed() < std::time::Duration::from_millis(50) {
                let cur = unread();
                if ready.load(Relaxed) && cur > 2 << 20 {
                    break;
                }
                if ready.load(Relaxed) && cur >= (256 << 10) && cur == prev {
                    stable += 1;
                    if stable >= 3 {
                        break;
                    }
                } else {
                    prev = cur;
                    stable = 0;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        #[cfg(not(unix))]
        while !ready.load(Relaxed) && wait_t0.elapsed() < std::time::Duration::from_millis(50) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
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
        while turns < 25 && t0.elapsed().as_secs() < 3 && !d.clients[0].dead {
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
        for k in 0..TCP_SLOTS {
            let (a, b) = pair_stream();
            peers.push(a);
            add_client(&mut clients, b, true, None, 1000 + k as u64).unwrap();
        }
        for c in &mut clients[..TCP_SLOTS - 1] {
            c.gate = Gate::Open;
        }
        let pend_fd = clients[TCP_SLOTS - 1].stream.as_raw_fd();
        let (a, b) = pair_stream();
        peers.push(a);
        add_client(&mut clients, b, true, None, 9000).unwrap();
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
            Key::new("laptop", SECRET)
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
            let r = session(&mut d, "100.64.9.2", Handshake::with_key(Some(Key::new("nobody", SECRET))));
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
                assert!(d.clients[i].sec.is_some() && d.clients[i].gate == Gate::Open && d.clients[i].user == "laptop");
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

        /// Requests pipelined in one sealed record (split across two TCP
        /// writes) after the key exchange are decoded and served.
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
            // subscribe and a pipelined info request in one sealed record
            let mut reqs = frame(req::SUBSCRIBE, &[0]);
            reqs.extend(frame(req::INFO, b""));
            let mut rec = Vec::new();
            ch.seal(&reqs, &mut rec).unwrap();
            // in two writes cut inside a record
            c.write_all(&rec[..7]).unwrap();
            d.read_client(i);
            c.write_all(&rec[7..]).unwrap();
            d.read_client(i);
            let mut plain = Vec::new();
            let (ty, _) = read_sealed_from(&mut d, i, &mut c, &mut ch, &mut plain);
            assert_eq!(ty, resp::DIRECTORY);
            assert!(d.clients[i].subscribed);
            let (ty, body) = read_sealed_from(&mut d, i, &mut c, &mut ch, &mut plain);
            assert_eq!(ty, resp::INFO);
            assert!(body.starts_with(&d.info), "{:?}", String::from_utf8_lossy(&body));
        }
    }

    // ------------------------------------------------------------ events

    use crate::proto::events::{self as ev, EventKind};

    fn subscribe_bytes(flags: u8) -> Vec<u8> {
        let mut b = Vec::new();
        proto::Subscribe::new(flags).frame(&mut b);
        b
    }

    /// One event of each kind, with everything a client may be kept from:
    /// a command line on a listening socket.
    fn every_kind() -> Vec<EventKind> {
        let mut l = proto::listening::Listener::new(proto::listening::Proto::Tcp, "127.0.0.1".parse().unwrap(), 8080);
        l.pid = Some(77);
        l.name = "srv".into();
        l.args = Some("srv --password secret-arg".into());
        vec![EventKind::ListenerOpened(l.clone()), EventKind::ListenerClosed(l)]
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
        assert_eq!(d.clients[0].events.as_ref().map(|q| q.view), Some(View { args: true }), "a local client sees everything");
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
    /// a token's encrypted session get command lines ("auto"), a TCP client
    /// of a daemon with auth off does not; settings narrow or widen them.
    #[cfg(feature = "net")]
    #[test]
    fn events_follow_each_connections_view() {
        let kinds = every_kind();
        let check = |text: &str, open: bool, what: &str| {
            let got = ev::parse(text.as_bytes()).unwrap().events;
            assert_eq!(got.len(), kinds.len(), "{what}: every event: {text}");
            assert_eq!(text.contains("secret-arg"), open, "{what}: secret-arg in {text}");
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
        assert_eq!(d.clients[i].events.as_ref().map(|q| q.view), Some(View { args: true }));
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
        assert_eq!(d2.clients[j].events.as_ref().map(|q| q.view), Some(View { args: false }));
        d2.deliver(&kinds);
        check(&events_of(&drain(&mut d2, j, &mut open))[0], false, "auth off");
        // proc_args = "all" gives command lines to everyone
        let (_root3, mut cfg3) = test_cfg("devviewset");
        (cfg3.proc_args, cfg3.auth) = ("all".into(), "off".into());
        let mut d3 = test_daemon(&cfg3);
        d3.build_info();
        let mut c = attach(&mut d3);
        roundtrip(&mut d3, 0, &mut c, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        let (mut t3, k) = attach_tcp(&mut d3, "100.64.0.11");
        hello(&mut d3, k, &mut t3);
        roundtrip(&mut d3, k, &mut t3, &subscribe_bytes(proto::SUBSCRIBE_EVENTS));
        assert_eq!(d3.clients[0].events.as_ref().map(|q| q.view), Some(View { args: true }));
        assert_eq!(d3.clients[k].events.as_ref().map(|q| q.view), Some(View { args: true }));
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
                    let mut l = proto::listening::Listener::new(proto::listening::Proto::Tcp, "127.0.0.1".parse().unwrap(), (1000 + k) as u16);
                    l.pid = Some((i * 16 + k) as u32);
                    l.name = "srv".into();
                    l.args = Some("x".repeat(1000));
                    EventKind::ListenerOpened(l)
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

    #[test]
    fn top_procs_request_returns_recorded_snapshots() {
        let (_root, mut cfg) = test_cfg("top-procs-api");
        cfg.auth = "off".into();
        let mut d = test_daemon(&cfg);
        d.build_info();
        assert!(proto::info::Info::parse(&d.info).serves_top_procs());

        let snap =
            proto::top_procs::TopSnapshot::new(1_800_000_060, vec![proto::top_procs::TopProc::new(42, "alice", "python3").with_cpu(75.5).with_mem(128 << 20)]);
        d.top_store.as_mut().unwrap().append(&snap);

        let mut c = attach(&mut d);
        let mut b = Vec::new();
        proto::top_procs::request_frame(&mut b, 1_800_000_000, 1_800_000_120);
        c.write_all(&b).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!(ty, resp::TOP_PROCS);
        let parsed = proto::top_procs::parse(&body).unwrap();
        assert_eq!(parsed.snapshots.len(), 1);
        assert_eq!(parsed.snapshots[0].t, 1_800_000_060);
        assert_eq!(parsed.snapshots[0].procs[0].name, "python3");
        assert_eq!(parsed.snapshots[0].procs[0].cpu, Some(75.5));
    }

    #[test]
    fn oversized_query_shrinks_query_res_and_normal_query_reuses_it() {
        let (_root, cfg) = test_cfg("query-res-trim");
        let mut d = test_daemon(&cfg);
        let _c = attach(&mut d);
        let now = sys::now();
        let mut out = Vec::new();

        // Small query stays under QUERY_RES_KEEP_BYTES and keeps its buffer for reuse.
        let mut small = Vec::new();
        proto::query_frame(&mut small, now - 60, now, 1, &["cpu"]);
        d.handle(0, req::QUERY, &small[5..], &mut out).unwrap();
        let kept = query_res_bytes(&d.query_res);
        assert!(kept > 0 && kept <= QUERY_RES_KEEP_BYTES, "kept={kept}");

        // Oversized query (> QUERY_RES_KEEP_BYTES of Aggs: 10 series * 12,000 buckets * 40 B = 4.8 MiB)
        // answers cleanly and immediately releases `query_res` capacity.
        let series: Vec<String> = (0..10).map(|i| format!("s{i}")).collect();
        let srefs: Vec<&str> = series.iter().map(String::as_str).collect();
        let mut big = Vec::new();
        proto::query_frame(&mut big, now - 12_000, now, 1, &srefs);
        out.clear();
        d.handle(0, req::QUERY, &big[5..], &mut out).unwrap();
        assert_eq!(query_res_bytes(&d.query_res), 0, "oversized query_res must be shrunk immediately");
    }
}

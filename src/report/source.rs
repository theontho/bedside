use super::*;

/// Cap on interleaved `DIRECTORY`/`LIVE` frames buffered while awaiting a
/// request response on a subscribed connection (`bedside tail`).
const MAX_PENDING_FRAMES: usize = 64;

/// Push a buffered `DIRECTORY` or `LIVE` frame onto `pending`, keeping the
/// queue bounded (evicting the oldest `LIVE` frame first so `DIRECTORY`
/// updates are never dropped).
fn push_pending_frame(pending: &mut Vec<(u8, Vec<u8>)>, ty: u8, payload: &[u8]) {
    if pending.len() >= MAX_PENDING_FRAMES {
        if let Some(pos) = pending.iter().position(|(t, _)| *t == resp::LIVE) {
            pending.remove(pos);
        } else {
            pending.remove(0);
        }
    }
    pending.push((ty, payload.to_vec()));
}

/// Latest sample captured from the daemon's initial `L` frame on subscribe
/// (`export --prom` seeds dense series from this instead of querying 120 s).
pub(super) struct LiveSample {
    pub(super) t: i64,
    pub(super) vals: std::collections::HashMap<String, (i32, u32), sys::FastBuildHasher>,
}

pub struct Source<'a> {
    cfg: &'a Config,
    pub(crate) conn: Option<Conn>,
    /// True once `req::SUBSCRIBE` has been sent on `conn` (so the daemon may
    /// push `L`/`D` frames and applies `subscriber_stalled` at `MAX_OUT`).
    pub(super) subscribed: bool,
    #[cfg(feature = "storage")]
    pub(super) wal: Option<(crate::db::Db, crate::series::Registry)>,
    pub(super) info: String,
    pub names: Vec<String>,
    pub interval: u32,
    pub label: String,
    /// where the files are read without a daemon: the data directory and
    /// its tiers, or a host's copy in the collector's store
    pub(super) root: std::path::PathBuf,
    pub(super) tiers: store::Tiers,
    /// true when reading a host's offline copy in the collector's store
    #[cfg(feature = "collector")]
    is_copy: bool,
    /// latest sample captured from the daemon's initial `L` frame (for `export --prom`)
    pub(super) live_sample: Option<LiveSample>,
    /// live series directory when connected as a push subscriber (`bedside tail`)
    pub(crate) live_dir: Option<proto::Directory>,
    /// interleaved `DIRECTORY`/`LIVE` frames received while awaiting a request
    /// response on a subscribed connection
    pub(crate) pending_frames: Vec<(u8, Vec<u8>)>,
    /// reusable buffer for outgoing request frames
    req_buf: Vec<u8>,
}

/// A daemon's info text without control characters: its values reach the
/// terminal (the host's name, the currency).
pub(super) fn clean_info(text: &str) -> String {
    text.split('\n').map(|l| crate::procs::no_controls(l.to_string(), ' ')).collect::<Vec<_>>().join("\n")
}

/// Series names as a daemon sent them, without those that hold a control
/// character (no bedside records one, and they reach the terminal).
pub(super) fn clean_names(mut names: Vec<String>) -> Vec<String> {
    names.retain(|n| !n.contains(char::is_control));
    names
}

/// The address and token for `--host` (a `[hosts]` name, else an address
/// with none), or the local socket.
pub(super) fn host_of<'a>(cfg: &'a Config, host: Option<&'a str>) -> (&'a str, &'a str) {
    match host {
        Some(h) => cfg.hosts.iter().find(|x| x.name == h).map_or((h, ""), |x| (x.addr.as_str(), x.token.as_str())),
        None => (cfg.socket.as_str(), ""),
    }
}

/// Read a `DIRECTORY` frame from `cn` into `(name, scale)` pairs in wire order.
fn read_directory(cn: &mut Conn) -> Result<Vec<(String, u32)>, proto::ConnError> {
    cn.await_any_with(&[resp::DIRECTORY], proto::ms(5000), |_, dir| {
        let mut r = crate::codec::Reader::new(dir);
        let corrupt = |_| proto::ConnError::corrupt("directory");
        r.u32le().map_err(corrupt)?;
        let n = r.u16le().map_err(corrupt)?;
        let mut out = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let name = proto::read_str16(&mut r).map_err(corrupt)?.to_string();
            let scale = r.u32le().map_err(corrupt)?;
            out.push((name, scale));
        }
        Ok::<_, proto::ConnError>(out)
    })?
}

/// Read the `L` live frame that the daemon emits immediately after `D` on
/// subscribe (if it has already taken a sample). Returns `Some(secs)` on
/// success, or `None` if no `L` frame arrives promptly (so the caller falls
/// back to a normal history query).
fn read_initial_live(cn: &mut Conn, vals: &mut Vec<i32>) -> Option<i64> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
    let mut saw_progress = false;
    loop {
        while let Ok(Some((ty, p))) = cn.poll_frame_ref() {
            if ty == resp::LIVE {
                return proto::decode_live(p, vals).ok().map(|lt| lt.secs);
            }
            if ty == resp::ERR {
                return None;
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let step_ms = if saw_progress { 500 } else { 150 };
        let wait = std::time::Duration::from_millis(step_ms).min(deadline - now);
        match cn.fill(Some(wait)) {
            Ok(proto::Fill::Ready) => saw_progress = true,
            Ok(proto::Fill::WouldBlock | proto::Fill::Eof) | Err(_) => return None,
        }
    }
}

/// Filter control-character names out of `dir` without shifting `live_vals`
/// indices, returning sanitized names and an optional seeded `LiveSample`.
fn finish_live_directory(dir: Vec<(String, u32)>, live_t: Option<i64>, live_vals: &[i32]) -> (Vec<String>, Option<LiveSample>) {
    let mut names = Vec::with_capacity(dir.len());
    let mut live_map = live_t.map(|_| std::collections::HashMap::with_capacity_and_hasher(live_vals.len(), sys::FastBuildHasher::default()));
    for (i, (name, scale)) in dir.into_iter().enumerate() {
        if name.contains(char::is_control) {
            continue;
        }
        if let Some(map) = &mut live_map
            && let Some(&v) = live_vals.get(i)
            && v != proto::NONE
        {
            let scale = scale.max(1);
            map.entry(name.clone()).or_insert((v, scale));
        }
        names.push(name);
    }
    (names, live_t.and_then(|t| live_map.map(|vals| LiveSample { t, vals })))
}

impl<'a> Source<'a> {
    /// The daemon at `at`, over the new connection `cn`: its info, and no
    /// names yet.
    #[cfg(windows)]
    pub(super) fn from_daemon(cfg: &'a Config, at: (&'a str, &'a str), cn: Conn) -> io::Result<Source<'a>> {
        Self::from_daemon_inner(cfg, at, cn, false, false).map_err(io::Error::from)
    }

    /// The daemon at `at`, over the new connection `cn`: its info, and (when
    /// `with_live` is set) its live directory pipelined in the same round trip.
    /// When `capture_live` is also set, captures the immediately-following `L`
    /// frame for `export --prom`.
    fn from_daemon_inner(cfg: &'a Config, at: (&'a str, &'a str), mut cn: Conn, with_live: bool, capture_live: bool) -> Result<Source<'a>, proto::ConnError> {
        let mut req_buf = Vec::with_capacity(256);
        proto::empty_frame(&mut req_buf, proto::req::INFO);
        if with_live {
            proto::empty_frame(&mut req_buf, proto::req::SUBSCRIBE);
        }
        cn.send(&req_buf)?;
        let info = cn.await_any_with(&[resp::INFO], proto::ms(5000), |_, p| clean_info(&String::from_utf8_lossy(p)))?;
        let (names, live_sample) = if with_live {
            let dir = read_directory(&mut cn)?;
            if capture_live {
                let mut live_vals = Vec::new();
                let live_t = read_initial_live(&mut cn, &mut live_vals);
                finish_live_directory(dir, live_t, &live_vals)
            } else {
                (clean_names(dir.into_iter().map(|(n, _)| n).collect()), None)
            }
        } else {
            (Vec::new(), None)
        };
        let mut s = Source {
            cfg,
            conn: Some(cn),
            subscribed: with_live,
            #[cfg(feature = "storage")]
            wal: None,
            info,
            names,
            interval: 1,
            label: String::new(),
            root: cfg.data_dir.clone(),
            tiers: cfg.tiers,
            #[cfg(feature = "collector")]
            is_copy: false,
            live_sample,
            live_dir: None,
            pending_frames: Vec::new(),
            req_buf,
        };
        s.interval = remote_interval(s.num("interval"));
        s.label = s.get("host").unwrap_or(at.0).to_string();
        Ok(s)
    }

    /// Connect to a daemon on a single connection, pipelining `INFO` and
    /// `SUBSCRIBE` so `bedside tail` receives `DIRECTORY` + live push frames
    /// without opening a second TCP/Noise connection.
    fn from_daemon_subscribed(cfg: &'a Config, at: (&'a str, &'a str), mut cn: Conn) -> Result<Source<'a>, proto::ConnError> {
        let mut req_buf = Vec::with_capacity(256);
        proto::empty_frame(&mut req_buf, proto::req::INFO);
        proto::subscribe_frame(&mut req_buf);
        cn.send(&req_buf)?;
        let info = cn.await_any_with(&[resp::INFO], proto::ms(5000), |_, p| clean_info(&String::from_utf8_lossy(p)))?;
        let dir =
            cn.await_any_with(&[resp::DIRECTORY], proto::ms(5000), |_, p| proto::decode_directory(p).map_err(|_| proto::ConnError::corrupt("directory")))??;
        let names = clean_names(dir.series.iter().map(|(n, _)| n.clone()).collect());
        let mut pending_frames = Vec::new();
        while let Some((ty, p)) = cn.poll_frame_ref()? {
            if ty == resp::DIRECTORY || ty == resp::LIVE {
                push_pending_frame(&mut pending_frames, ty, p);
            }
        }
        let mut s = Source {
            cfg,
            conn: Some(cn),
            subscribed: true,
            #[cfg(feature = "storage")]
            wal: None,
            info,
            names,
            interval: 1,
            label: String::new(),
            root: cfg.data_dir.clone(),
            tiers: cfg.tiers,
            #[cfg(feature = "collector")]
            is_copy: false,
            live_sample: None,
            live_dir: Some(dir),
            pending_frames,
            req_buf,
        };
        s.interval = remote_interval(s.num("interval"));
        s.label = s.get("host").unwrap_or(at.0).to_string();
        Ok(s)
    }

    /// Populate `names` from local files or a collector copy when no daemon
    /// connection is open.
    fn load_offline_names(&mut self) {
        if self.names.is_empty() {
            #[cfg(feature = "collector")]
            if self.is_copy {
                self.names = clean_names(crate::collector::copy::names_in_dir(&self.root));
                return;
            }
            #[cfg(feature = "storage")]
            {
                self.names = local_names(&self.root, self.wal.as_ref().map(|(_, r)| r));
            }
        }
    }

    /// Make `names` the series the daemon has now, its directory (without
    /// a daemon they are those of the newest local/copy chunks). Keeps the
    /// existing connection open (`await_any_with` skips any subsequent live
    /// frames) to avoid a second TCP + Noise handshake.
    pub(super) fn list_live(&mut self) -> io::Result<()> {
        let Some(cn) = &mut self.conn else {
            self.load_offline_names();
            return Ok(());
        };
        self.req_buf.clear();
        proto::empty_frame(&mut self.req_buf, proto::req::SUBSCRIBE);
        cn.send(&self.req_buf)?;
        self.subscribed = true;
        let dir = read_directory(cn).map_err(io::Error::from)?;
        self.names = clean_names(dir.into_iter().map(|(n, _)| n).collect());
        Ok(())
    }

    /// Like [`Source::list_live`], but also captures the daemon's immediately-
    /// following `L` live frame (when available) so `export --prom` avoids a
    /// 120 s history download for dense series already present in `L`.
    #[cfg(all(test, unix))]
    pub(super) fn list_live_sample(&mut self) -> io::Result<()> {
        let Some(cn) = &mut self.conn else {
            self.load_offline_names();
            return Ok(());
        };
        self.req_buf.clear();
        proto::empty_frame(&mut self.req_buf, proto::req::SUBSCRIBE);
        cn.send(&self.req_buf)?;
        self.subscribed = true;
        let dir = read_directory(cn).map_err(io::Error::from)?;
        let mut live_vals = Vec::new();
        let live_t = read_initial_live(cn, &mut live_vals);
        let (names, live_sample) = finish_live_directory(dir, live_t, &live_vals);
        self.names = names;
        self.live_sample = live_sample;
        Ok(())
    }

    /// Make `names` the series recorded in `[start, end)`, those of devices
    /// since removed included. Where nothing was recorded, and from a
    /// daemon that cannot tell, they are those there are now.
    pub(super) fn list_recorded(&mut self, start: i64, end: i64) -> io::Result<()> {
        let can_tell = proto::info::Info::parse(self.info.as_bytes()).serves_names();
        let names = match &mut self.conn {
            Some(cn) if can_tell => {
                self.req_buf.clear();
                proto::names_request_frame(&mut self.req_buf, start, end);
                cn.send(&self.req_buf)?;
                cn.await_any_with(&[resp::NAMES], proto::ms(60_000), |_, p| proto::decode_names(p).map_err(|_| io::Error::from(crate::codec::Corrupt)))??
            }
            Some(_) => Vec::new(),
            None => self.recorded_in_files(start, end),
        };
        let names = clean_names(names);
        if names.is_empty() {
            return self.list_live();
        }
        self.names = names;
        Ok(())
    }

    fn recorded_in_files(&mut self, start: i64, end: i64) -> Vec<String> {
        #[cfg(feature = "storage")]
        if let Some((db, reg)) = &mut self.wal {
            return db.names_in(reg, start, end);
        }
        store::names_in(&self.root, &self.tiers, start, end, sys::now(), std::iter::empty())
    }

    /// The daemon of [`Source::open_subscribed`], and only it: no fallback to
    /// files or a copy, and nothing said when it does not answer (`tail`
    /// waiting for one). Uses a single subscribed connection.
    pub(crate) fn reconnect_subscribed(cfg: &'a Config, host: Option<&'a str>) -> Result<Source<'a>, proto::ConnError> {
        let (addr, token) = host_of(cfg, host);
        let cn = crate::auth::open(addr, token, 5000)?;
        Self::from_daemon_subscribed(cfg, (addr, token), cn)
    }

    /// Like [`Source::open`], keeping the live `SUBSCRIBE` stream on the
    /// single daemon connection (for `bedside tail`), or falling back to local
    /// files / collector copy when no daemon answers.
    pub(crate) fn open_subscribed(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        let (addr, token) = host_of(cfg, host);
        match crate::auth::open(addr, token, 5000) {
            Ok(cn) => Self::from_daemon_subscribed(cfg, (addr, token), cn).map_err(io::Error::from),
            Err(e) => Self::open_offline(cfg, host, addr, e, true),
        }
    }

    /// The history of `host` (None: this machine), with the series it has
    /// now as `names`. Suitable for short-lived one-shot commands: pipelines
    /// `INFO` + `SUBSCRIBE` over a single connection.
    pub fn open(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        Self::open_inner(cfg, host, true, false)
    }

    /// Like [`Source::open`], and also captures the daemon's initial `L` frame
    /// in the same pipelined `INFO` + `SUBSCRIBE` round trip so `export --prom`
    /// seeds dense series with zero `QUERY` RPCs.
    pub(super) fn open_live_sample(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        Self::open_inner(cfg, host, true, true)
    }

    /// [`Source::open`], leaving `names` to [`Source::list_live`] or
    /// [`Source::list_recorded`].
    pub(super) fn open_unlisted(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        Self::open_inner(cfg, host, false, false)
    }

    fn open_inner(cfg: &'a Config, host: Option<&'a str>, with_live: bool, capture_live: bool) -> io::Result<Source<'a>> {
        let (addr, token) = host_of(cfg, host);
        match crate::auth::open(addr, token, 5000) {
            Ok(cn) => Self::from_daemon_inner(cfg, (addr, token), cn, with_live, capture_live).map_err(io::Error::from),
            Err(e) => Self::open_offline(cfg, host, addr, e, with_live),
        }
    }

    fn open_offline(cfg: &'a Config, host: Option<&'a str>, addr: &'a str, e: proto::ConnError, with_live: bool) -> io::Result<Source<'a>> {
        if let proto::ConnError::Auth(m) = &e {
            elog!("{addr}: auth failed: {}", proto::why(m));
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "AuthFailed"));
        }
        if let Some(h) = host {
            #[cfg(feature = "collector")]
            if let Some(s) = Self::open_copy(cfg, h, &e, with_live) {
                return Ok(s);
            }
            let _ = h;
            elog!("cannot connect to {addr}");
            return Err(e.into());
        }
        let mut info = format!("baseline_watts={}\npsu_efficiency={}\ncurrency={}\n", cfg.baseline_watts, cfg.psu_efficiency, cfg.currency);
        if let Some(p) = cfg.price_per_kwh {
            let _ = writeln!(info, "price_per_kwh={p}");
        }
        #[cfg(feature = "storage")]
        let wal = crate::db::Db::read_wal(&cfg.data_dir, cfg.tiers);
        #[cfg(feature = "storage")]
        let names = if with_live { local_names(&cfg.data_dir, wal.as_ref().map(|(_, r)| r)) } else { Vec::new() };
        // no files to read
        #[cfg(not(feature = "storage"))]
        let names = {
            let _ = with_live;
            Vec::new()
        };
        Ok(Source {
            cfg,
            conn: None,
            subscribed: false,
            #[cfg(feature = "storage")]
            wal,
            info,
            names,
            interval: cfg.interval,
            label: format!("{} (files, no daemon)", sys::hostname()),
            root: cfg.data_dir.clone(),
            tiers: store::held_tiers(&cfg.data_dir, &cfg.tiers, sys::now()),
            #[cfg(feature = "collector")]
            is_copy: false,
            live_sample: None,
            live_dir: None,
            pending_frames: Vec::new(),
            req_buf: Vec::new(),
        })
    }

    /// Host `h` did not answer: its copy in the collector's store, when
    /// this machine runs a collector that has one (said on stderr, and in
    /// the label every report prints). When `with_live` is false, `names` is
    /// left empty until [`Source::list_live`] or [`Source::list_recorded`]
    /// needs it, so commands like `marks` and `top` never open metric chunks.
    #[cfg(feature = "collector")]
    fn open_copy(cfg: &'a Config, h: &str, e: &proto::ConnError, with_live: bool) -> Option<Source<'a>> {
        if !cfg.collector.on() {
            return None;
        }
        let c = crate::collector::copy::open(&cfg.collector_dir(), h)?;
        let now = sys::now();
        let label = format!("{h} ({})", c.label(now));
        elog!("{h} does not answer ({}); reading the collector's copy (history until {})", proto::conn_why(e), sys::fmt_local(c.until()));
        let mut info = clean_info(&c.info);
        if !info.is_empty() && !info.ends_with('\n') {
            info.push('\n');
        }
        let names = if with_live { clean_names(c.names()) } else { Vec::new() };
        Some(Source {
            cfg,
            conn: None,
            subscribed: false,
            #[cfg(feature = "storage")]
            wal: None,
            names,
            interval: c.interval(),
            label,
            tiers: c.tiers(now),
            root: c.dir,
            is_copy: true,
            live_sample: None,
            live_dir: None,
            pending_frames: Vec::new(),
            info,
            req_buf: Vec::new(),
        })
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.info.lines().find_map(|l| l.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
    }

    pub fn num(&self, key: &str) -> Option<f64> {
        self.get(key)?.parse().ok()
    }

    /// Send an asynchronous `req::INFO` on the live connection so dynamic
    /// metadata (such as calibrated `power_est` / `power_est.gpu` or new
    /// `if.<iface>=` entries) stays fresh during long-running `tail` sessions.
    pub(crate) fn send_info_req(&mut self) -> io::Result<()> {
        let Some(cn) = &mut self.conn else { return Ok(()) };
        self.req_buf.clear();
        proto::empty_frame(&mut self.req_buf, proto::req::INFO);
        cn.send(&self.req_buf)
    }

    /// Apply a `resp::INFO` payload received asynchronously on a subscribed
    /// connection.
    pub(crate) fn apply_info(&mut self, payload: &[u8]) {
        self.info = clean_info(&String::from_utf8_lossy(payload));
        self.interval = remote_interval(self.num("interval"));
    }

    /// Apply an updated `resp::DIRECTORY` received on a subscribed connection.
    pub(crate) fn apply_directory(&mut self, dir: proto::Directory) {
        self.names = clean_names(dir.series.iter().map(|(n, _)| n.clone()).collect());
        self.live_dir = Some(dir);
    }

    /// Wait for a response frame of type `want` on `self.conn`. When this
    /// source is subscribed (`self.live_dir.is_some()`), any interleaved
    /// `DIRECTORY` / `LIVE` frames are preserved in `self.pending_frames` so
    /// backfill queries never drop live updates.
    fn await_resp<T>(&mut self, want: u8, timeout: Option<std::time::Duration>, f: impl FnOnce(&[u8]) -> T) -> Result<T, proto::ConnError> {
        let cn = self.conn.as_mut().expect("await_resp requires a daemon connection");
        if self.live_dir.is_none() {
            return cn.await_any_with(&[want], timeout, |_, p| f(p));
        }
        let deadline = timeout.and_then(|t| std::time::Instant::now().checked_add(t));
        loop {
            while let Some((ty, p)) = cn.poll_frame_ref()? {
                if ty == want {
                    return Ok(f(p));
                }
                if ty == resp::ERR {
                    return Err(proto::ConnError::from_err_frame(p));
                }
                if ty == resp::DIRECTORY || ty == resp::LIVE {
                    push_pending_frame(&mut self.pending_frames, ty, p);
                }
            }
            let wait = match deadline {
                Some(d) => match d.checked_duration_since(std::time::Instant::now()) {
                    Some(rem) if !rem.is_zero() => Some(rem),
                    _ => return Err(proto::ConnError::Timeout),
                },
                None => None,
            };
            match cn.fill(wait)? {
                proto::Fill::Ready => {}
                proto::Fill::Eof => return Err(cn.eof_error()),
                proto::Fill::WouldBlock => return Err(proto::ConnError::Timeout),
            }
        }
    }

    pub fn params(&self) -> Params {
        Params {
            baseline_watts: self.num("baseline_watts").unwrap_or(30.0),
            psu_efficiency: self.num("psu_efficiency").unwrap_or(0.9),
            model: self.get("power_method") == Some("model"),
            power_est: self.get("power_est").and_then(energy::PowerEst::parse_info),
            power_est_gpu: self.get("power_est.gpu").and_then(energy::PowerEst::parse_gpu_info).unwrap_or(0.0),
        }
    }

    /// Send one or more history query frames in a single write without waiting
    /// for responses (for pipelined multi-slice queries).
    pub(super) fn send_queries(&mut self, names: &[&str], ranges: &[(i64, i64)], step: u32) -> io::Result<()> {
        let cn = self.conn.as_mut().expect("send_queries requires a daemon connection");
        self.req_buf.clear();
        for &(start, end) in ranges {
            proto::query_frame(&mut self.req_buf, start, end, step, names);
        }
        cn.send(&self.req_buf)
    }

    /// Receive and validate the response to a previously sent history query,
    /// reusing `out`'s allocations across time slices. Returns the encoded
    /// payload length in bytes.
    pub(super) fn recv_query_into(&mut self, names: &[&str], start: i64, end: i64, step: u32, out: &mut RFrame) -> io::Result<usize> {
        let wire_len = self.await_resp(resp::COMPACT, proto::ms(60_000), |payload| proto::decode_history_into(payload, out).map(|()| payload.len()))??;
        check_answer(out, names, start, end, step)?;
        Ok(wire_len)
    }

    pub fn query(&mut self, names: &[&str], start: i64, end: i64, step: u32) -> io::Result<RFrame> {
        if self.conn.is_some() {
            self.send_queries(names, &[(start, end)], step)?;
            let mut f = RFrame::new(0, 1, 0, "", Vec::new());
            self.recv_query_into(names, start, end, step, &mut f)?;
            return Ok(f);
        }
        self.files_readable()?;
        let tier = store::pick_tier(&self.tiers, start, step, sys::now());
        self.query_local_tier(names, start, end, step, &tier)
    }

    fn query_local_tier(&self, names: &[&str], start: i64, end: i64, step: u32, tier: &store::Tier) -> io::Result<RFrame> {
        // the daemon's limits: a huge --since must not allocate gigabytes
        proto::check_query(start, end, step, names).map_err(io::Error::other)?;
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        store::query_files(&self.root, tier, &mut res);
        // the open hour, from the WAL cached when Source was opened
        #[cfg(feature = "storage")]
        if let Some((db, reg)) = &self.wal {
            db.add_open_to_result(reg, &mut res);
        }
        Ok(RFrame::from_result(&res))
    }

    /// The zone days and times are shown in (`--tz`): for `host`, the
    /// host's (its info's `tz`, else its offset; this machine's without a
    /// daemon or from a daemon that does not say).
    pub fn zone(&self) -> Zone {
        match crate::tz::view() {
            crate::tz::View::Zone(z) => z,
            crate::tz::View::Host => Zone::of_host(self.get("tz"), self.get("tz_offset").and_then(|o| o.trim().parse().ok())).unwrap_or(Zone::Local),
        }
    }

    /// Without a daemon the history is in the files, which a build without
    /// storage cannot read: Err (reported) for any metrics query then.
    pub(super) fn files_readable(&self) -> io::Result<()> {
        if cfg!(feature = "storage") {
            return Ok(());
        }
        elog!("no daemon at {}, and {}", self.cfg.socket, NO_FILES);
        Err(io::Error::new(io::ErrorKind::InvalidInput, "NoDaemon"))
    }

    /// Seconds per stored slot of the tier that answers a query from
    /// `start` in buckets of `step` (a daemon says which tier that is).
    pub fn slot(&mut self, start: i64, step: u32) -> io::Result<u32> {
        // the tier as of half a minute later, so that the retention passing
        // `start` before the query is made cannot move it to a coarser one
        let start = start.saturating_sub(30);
        if self.conn.is_none() {
            return Ok(store::pick_tier(&self.tiers, start, step, sys::now()).interval.max(1));
        }
        // Live-only daemons (built without `storage`) always answer from the
        // in-memory ring ("raw" tier) at their sampling interval.
        if self.get("storage") == Some("memory") {
            return Ok(self.interval.max(1));
        }
        let f = self.query(&["cpu"], start, start.saturating_add(step.max(1) as i64), step)?;
        Ok(match f.tier.as_str() {
            "1m" => 60,
            "15m" => 900,
            _ => self.interval,
        }
        .max(1))
    }

    /// The bucket grid of a report from `start_raw` in buckets of about
    /// `step` seconds: the start aligned down to a bucket, and the step
    /// rounded up to whole slots of the tier that answers. A slot lands
    /// whole in the bucket it starts in, so in finer (or uneven) buckets
    /// its samples would stand for more time than the bucket has, and the
    /// energy and the hours covered would come out short.
    pub fn grid(&mut self, start_raw: i64, step: u32) -> io::Result<(i64, u32)> {
        let mut step = step.max(1);
        loop {
            let start = start_raw - start_raw.rem_euclid(step as i64);
            // If `step` is already a whole multiple of every possible tier
            // slot (`interval`, 60 s, 900 s), no tier choice can round it up.
            if whole_slots(step, self.interval, self.interval) == step
                && whole_slots(step, 60, self.interval) == step
                && whole_slots(step, 900, self.interval) == step
            {
                return Ok((start, step));
            }
            let slot = self.slot(start, step)?;
            let up = whole_slots(step, slot, self.interval);
            if up == step {
                return Ok((start, step));
            }
            // (only ever up, and a coarser step never picks a finer tier;
            // once on the coarsest 15m tier, `up` is already a fixed point)
            if slot >= 900 {
                return Ok((start_raw - start_raw.rem_euclid(up as i64), up));
            }
            step = up;
        }
    }

    /// `--metrics LIST`: the series it names ([`expand_metrics`]). A name
    /// that is not listed may have history (a device since removed, on a
    /// daemon that lists only those of now); one with no data in the range either is an error, and a
    /// glob that matches nothing is said on stderr.
    pub(super) fn metrics(&mut self, list: &str, start: i64, end: i64) -> io::Result<Vec<String>> {
        for item in list.split(',').map(str::trim).filter(|n| crate::series::is_glob(n)) {
            if !self.names.iter().any(|n| crate::series::glob_match(item.as_bytes(), n.as_bytes())) {
                elog!("--metrics: no series of {} matches '{item}'", self.label);
            }
        }
        let names = expand_metrics(list, &self.names);
        if names.is_empty() {
            return Err(bad_args(format!("--metrics '{list}' names no series")));
        }
        let has_literal = list.split(',').map(str::trim).any(|n| !n.is_empty() && !crate::series::is_glob(n));
        let unknown: Vec<&str> = if has_literal {
            let known: std::collections::HashSet<&str, sys::FastBuildHasher> = self.names.iter().map(String::as_str).collect();
            names.iter().filter(|n| !known.contains(n.as_str())).map(String::as_str).collect()
        } else {
            Vec::new()
        };
        if !unknown.is_empty() && start < end {
            let mut seen = vec![false; unknown.len()];
            let (from, step) = self.grid(start, pick_step(self.interval, end - start, 1000))?;
            query_time_sliced_ref(self, &unknown, from, end, step, |f| {
                for (seen, s) in seen.iter_mut().zip(&f.series) {
                    *seen |= s.buckets.iter().any(|b| b.n > 0);
                }
                Ok(())
            })?;
            let none: Vec<&str> = unknown.iter().zip(&seen).filter(|(_, s)| !**s).map(|(n, _)| *n).collect();
            if !none.is_empty() {
                return Err(bad_args(format!("--metrics: {} has no series '{}' in that time", self.label, none.join("', '"))));
            }
        }
        Ok(names)
    }

    pub fn is_remote(&self) -> bool {
        self.conn.is_some()
    }

    /// Round `t` down to the start of its local 1-hour raw chunk when reading
    /// files directly, provided the earlier timestamp stays in the same tier.
    pub(crate) fn align_local_raw_chunk_start(&self, t: i64, step: u32) -> i64 {
        if self.conn.is_some() {
            return t;
        }
        let now = sys::now();
        let tier = store::pick_tier(&self.tiers, t, step, now);
        if tier.chunk_secs > store::HOUR {
            return t;
        }
        let aligned = t - t.rem_euclid(tier.chunk_secs as i64);
        if store::pick_tier(&self.tiers, aligned, step, now).name == tier.name { aligned } else { t }
    }

    /// Stored slot interval (in seconds) of the local/copy tier that answers a
    /// query starting at `start` with `step`. Only meaningful when `!is_remote()`.
    pub(crate) fn local_slot(&self, start: i64, step: u32) -> u32 {
        store::pick_tier(&self.tiers, start, step, sys::now()).interval.max(1)
    }

    /// Tier-checked `(start, step)` for offline `show::fetch` over `[orig_start, end)`:
    /// clamps `step` to the answering tier's slot interval (e.g. 60 s on a 1m copy,
    /// 900 s on a 15m copy) and aligns `start` down to a `step` boundary only when
    /// the aligned start remains on the exact same tier (never downgrading across
    /// a retention boundary).
    pub(crate) fn local_fetch_grid(&self, orig_start: i64, base_step: u32) -> (i64, u32) {
        let now = sys::now();
        let tier = store::pick_tier(&self.tiers, orig_start, base_step, now);
        let step = tier.interval.max(base_step).max(1);
        let aligned = orig_start - orig_start.rem_euclid(step as i64);
        if store::pick_tier(&self.tiers, aligned, step, now).name == tier.name { (aligned, step) } else { (orig_start, base_step) }
    }

    /// Find the newest minute with `"cpu"` data in `[from, end)` on a
    /// local/copy source, scanning chunks newest-to-oldest so a recent sample
    /// opens only 1 chunk instead of all 7 days. Returns `Some((first, last))`
    /// where `last` is the end of the newest 60 s bucket with data and `first`
    /// is the 60 s-aligned lower bound of `[from, end)`.
    pub(crate) fn local_last_cpu_minute(&self, from: i64, end: i64) -> io::Result<Option<(i64, i64)>> {
        self.files_readable()?;
        let start = from - from.rem_euclid(60);
        if end <= start {
            return Ok(None);
        }
        #[cfg(feature = "storage")]
        let mut best_last: Option<i64> = if let Some((db, reg)) = &self.wal {
            let mut res = QueryResult::new(&["cpu"], start, end, 60, "raw");
            db.add_open_to_result(reg, &mut res);
            res.series[0].aggs.iter().rposition(|a| a.n > 0).map(|i| res.start + (i as i64 + 1) * 60)
        } else {
            None
        };
        #[cfg(not(feature = "storage"))]
        let mut best_last: Option<i64> = None;

        let tier = store::pick_tier(&self.tiers, start, 60, sys::now());
        let dir = store::tier_dir(&self.root, tier.name);
        let chunk_secs = tier.chunk_secs as i64;
        let chunks = store::list_chunks(&dir);
        let mut session = store::FileQuerySession::new(&self.root, tier, &["cpu"]);
        for &cstart in chunks.iter().rev() {
            let cend = cstart.saturating_add(chunk_secs);
            if cstart >= end {
                continue;
            }
            if cend <= best_last.unwrap_or(start) {
                break;
            }
            let s0 = start.max(cstart - cstart.rem_euclid(60));
            let s1 = end.min(cend);
            if s1 <= s0 {
                continue;
            }
            let mut res = QueryResult::new(&["cpu"], s0, s1, 60, tier.name);
            if let Ok(data) = store::read_chunk(&dir, cstart) {
                session.fold_chunk(&data, &mut res);
            }
            if let Some(i) = res.series[0].aggs.iter().rposition(|a| a.n > 0) {
                let last = res.start + (i as i64 + 1) * 60;
                best_last = Some(best_last.map_or(last, |b| b.max(last)));
                break;
            }
        }
        Ok(best_last.map(|last| (start, last)))
    }

    /// Earliest timestamp this source may hold across all tiers (`raw`, `1m`,
    /// `15m`, and the open hour / live ring), so `show -n N` on a fresh store
    /// does not query hours of empty buckets.
    pub(crate) fn history_floor(&mut self) -> io::Result<HistoryFloor> {
        if self.conn.is_some() {
            if !proto::info::Info::parse(self.info.as_bytes()).serves_changes() {
                return Ok(HistoryFloor::Unknown);
            }
            self.req_buf.clear();
            proto::changes::request_frame(&mut self.req_buf, &proto::changes::Cursor::NONE);
            self.conn.as_mut().expect("conn").send(&self.req_buf)?;
            let ch = self.await_resp(resp::CHANGES, proto::ms(5000), proto::changes::parse)?;
            return Ok(match ch {
                Ok(c) => match c.history_oldest.into_iter().flatten().chain(c.history_from).min() {
                    Some(t) => HistoryFloor::At(t),
                    None => HistoryFloor::Empty,
                },
                Err(_) => HistoryFloor::Unknown,
            });
        }
        #[cfg(feature = "storage")]
        {
            let oldest = match &mut self.wal {
                Some((db, _)) => db.oldest_held(),
                None => store::oldest_chunks(&self.root, &self.tiers),
            };
            Ok(match oldest.into_iter().flatten().min() {
                Some(t) => HistoryFloor::At(t),
                None => HistoryFloor::Empty,
            })
        }
        #[cfg(not(feature = "storage"))]
        Ok(HistoryFloor::Unknown)
    }
}

/// The earliest timestamp a [`Source`] may hold across all tiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryFloor {
    /// Stored samples begin no earlier than `t` (Unix seconds).
    At(i64),
    /// The source is known to have no stored samples at all.
    Empty,
    /// Earliest timestamp is unknown (e.g. an older daemon without `caps=changes`).
    Unknown,
}

/// Series names from the WAL and the newest raw chunks (no daemon running),
/// deduplicated in first-seen order.
#[cfg(feature = "storage")]
pub(super) fn local_names(root: &std::path::Path, wal_reg: Option<&crate::series::Registry>) -> Vec<String> {
    let dir = store::tier_dir(root, "raw");
    let mut list: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String, sys::FastBuildHasher> = std::collections::HashSet::default();
    for &start in store::list_chunks(&dir).iter().rev().take(3) {
        let Ok(data) = store::read_chunk(&dir, start) else { continue };
        let Ok(mut cr) = store::ChunkReader::open(&data) else { continue };
        while let Ok(Some(e)) = cr.next_entry() {
            if !crate::series::removed(&e.name) && !seen.contains(e.name.as_ref()) {
                let name = e.name.into_owned();
                seen.insert(name.clone());
                list.push(name);
            }
        }
    }
    // after those of whole hours: the WAL lacks a series without a value yet
    for s in wal_reg.iter().flat_map(|r| &r.list) {
        if !seen.contains(s.name.as_str()) {
            seen.insert(s.name.clone());
            list.push(s.name.clone());
        }
    }
    list
}

/// Refuse a daemon's answer to another question than the one asked: the
/// callers index its series and buckets by position, and compute times
/// from its start and step.
pub(super) fn check_answer(f: &RFrame, names: &[&str], start: i64, end: i64, step: u32) -> io::Result<()> {
    let step = step.max(1);
    let nb = end.saturating_sub(start).max(0) as u64;
    let same = f.start == start
        && f.step == step
        && f.nb as u64 == nb.div_ceil(step as u64)
        && f.series.len() == names.len()
        && f.series.iter().zip(names).all(|(s, n)| s.name == *n);
    if same { Ok(()) } else { Err(io::Error::new(io::ErrorKind::InvalidData, "the daemon's answer is not for the query sent")) }
}

/// `step` rounded up to whole slots of `slot` seconds, themselves of
/// samples `interval` seconds apart.
pub(super) fn whole_slots(step: u32, slot: u32, interval: u32) -> u32 {
    let (slot, interval) = (slot.max(1) as u64, interval.max(1) as u64);
    // a rollup of samples further apart than its slots
    let unit = if interval > slot {
        let (mut a, mut b) = (interval, slot);
        while b > 0 {
            (a, b) = (b, a % b);
        }
        interval / a * slot
    } else {
        slot
    };
    u32::try_from((step.max(1) as u64).div_ceil(unit) * unit).unwrap_or(step)
}

/// The daemon's sampling interval, clamped to 1 s .. 1 day: 0 divided by
/// zero in `summary`, and a huge value is not an interval.
pub(super) fn remote_interval(v: Option<f64>) -> u32 {
    v.filter(|v| !v.is_nan()).unwrap_or(1.0).clamp(1.0, 86400.0) as u32
}

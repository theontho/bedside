use super::*;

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

/// Read and sanitize the series directory frame returned for `req::SUBSCRIBE`.
fn decode_live_directory(cn: &mut Conn) -> Result<Vec<String>, proto::ConnError> {
    let names = cn.await_any_with(&[resp::DIRECTORY], proto::ms(5000), |_, dir| {
        let mut r = crate::codec::Reader::new(dir);
        let corrupt = |_| proto::ConnError::corrupt("directory");
        r.u32le().map_err(corrupt)?;
        let n = r.u16le().map_err(corrupt)?;
        let mut names = Vec::with_capacity(n as usize);
        for _ in 0..n {
            names.push(proto::read_str16(&mut r).map_err(corrupt)?.to_string());
            r.u32le().map_err(corrupt)?;
        }
        Ok::<_, proto::ConnError>(names)
    })??;
    Ok(clean_names(names))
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
    /// When `keep_subscribed` is false, drops the subscribed connection and
    /// opens a fresh unsubscribed one so long-lived polling callers do not
    /// receive unused `LIVE` push frames every tick.
    fn from_daemon_inner(
        cfg: &'a Config,
        at: (&'a str, &'a str),
        mut cn: Conn,
        with_live: bool,
        keep_subscribed: bool,
    ) -> Result<Source<'a>, proto::ConnError> {
        let mut req_buf = Vec::with_capacity(256);
        proto::empty_frame(&mut req_buf, proto::req::INFO);
        if with_live {
            proto::empty_frame(&mut req_buf, proto::req::SUBSCRIBE);
        }
        cn.send(&req_buf)?;
        let info = cn.await_any_with(&[resp::INFO], proto::ms(5000), |_, p| clean_info(&String::from_utf8_lossy(p)))?;
        let names = if with_live { decode_live_directory(&mut cn)? } else { Vec::new() };
        let (cn, subscribed) = if with_live && !keep_subscribed {
            drop(cn);
            (crate::auth::open(at.0, at.1, 5000)?, false)
        } else {
            (cn, with_live)
        };
        let mut s = Source {
            cfg,
            conn: Some(cn),
            subscribed,
            #[cfg(feature = "storage")]
            wal: None,
            info,
            names,
            interval: 1,
            label: String::new(),
            root: cfg.data_dir.clone(),
            tiers: cfg.tiers,
            req_buf,
        };
        s.interval = remote_interval(s.num("interval"));
        s.label = s.get("host").unwrap_or(at.0).to_string();
        Ok(s)
    }

    /// Make `names` the series the daemon has now, its directory (without
    /// a daemon they are those of the newest files). Keeps the existing
    /// connection open (`await_any_with` skips any subsequent live frames)
    /// to avoid a second TCP + Noise handshake.
    pub(super) fn list_live(&mut self) -> io::Result<()> {
        let Some(cn) = &mut self.conn else {
            #[cfg(feature = "storage")]
            if self.names.is_empty() {
                self.names = local_names(&self.root, self.wal.as_ref().map(|(_, r)| r));
            }
            return Ok(());
        };
        self.req_buf.clear();
        proto::empty_frame(&mut self.req_buf, proto::req::SUBSCRIBE);
        cn.send(&self.req_buf)?;
        self.subscribed = true;
        self.names = decode_live_directory(cn).map_err(io::Error::from)?;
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

    /// The daemon of [`Source::open_unsubscribed`], and only it: no fallback to
    /// files or a copy, and nothing said when it does not answer (`tail`
    /// waiting for one). Reconnects without a live subscription so polling
    /// callers do not receive unused `LIVE` push frames every tick.
    pub fn reconnect(cfg: &'a Config, host: Option<&'a str>) -> Result<Source<'a>, proto::ConnError> {
        let (addr, token) = host_of(cfg, host);
        let cn = crate::auth::open(addr, token, 5000)?;
        Self::from_daemon_inner(cfg, (addr, token), cn, true, false)
    }

    /// The history of `host` (None: this machine), with the series it has
    /// now as `names`. Suitable for short-lived one-shot commands: pipelines
    /// `INFO` + `SUBSCRIBE` over a single connection.
    pub fn open(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        Self::open_inner(cfg, host, true, true)
    }

    /// Like [`Source::open`], but closes the `SUBSCRIBE` stream once the
    /// directory is read so long-lived polling callers (`bedside tail`) do not
    /// have the daemon push unused `LIVE` frames every tick.
    pub fn open_unsubscribed(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        Self::open_inner(cfg, host, true, false)
    }

    /// [`Source::open`], leaving a daemon's `names` to
    /// [`Source::list_recorded`].
    pub(super) fn open_unlisted(cfg: &'a Config, host: Option<&'a str>) -> io::Result<Source<'a>> {
        Self::open_inner(cfg, host, false, false)
    }

    fn open_inner(cfg: &'a Config, host: Option<&'a str>, with_live: bool, keep_subscribed: bool) -> io::Result<Source<'a>> {
        let (addr, token) = host_of(cfg, host);
        match crate::auth::open(addr, token, 5000) {
            Ok(cn) => Self::from_daemon_inner(cfg, (addr, token), cn, with_live, keep_subscribed).map_err(io::Error::from),
            Err(e) => {
                if let proto::ConnError::Auth(m) = &e {
                    elog!("{addr}: auth failed: {}", proto::why(m));
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "AuthFailed"));
                }
                if let Some(h) = host {
                    #[cfg(feature = "collector")]
                    if let Some(s) = Self::open_copy(cfg, h, &e) {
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
                let names = Vec::new();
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
                    req_buf: Vec::new(),
                })
            }
        }
    }

    /// Host `h` did not answer: its copy in the collector's store, when
    /// this machine runs a collector that has one (said on stderr, and in
    /// the label every report prints).
    #[cfg(feature = "collector")]
    fn open_copy(cfg: &'a Config, h: &str, e: &proto::ConnError) -> Option<Source<'a>> {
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
        Some(Source {
            cfg,
            conn: None,
            subscribed: false,
            #[cfg(feature = "storage")]
            wal: None,
            names: clean_names(c.names()),
            interval: c.interval(),
            label,
            tiers: c.tiers(now),
            root: c.dir,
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

    /// Re-read the daemon's `INFO` lines over the live connection so dynamic
    /// metadata (such as calibrated `power_est` / `power_est.gpu`) stays fresh
    /// during long-running `tail` sessions.
    pub fn refresh_info(&mut self) -> io::Result<()> {
        let Some(cn) = &mut self.conn else { return Ok(()) };
        self.req_buf.clear();
        proto::empty_frame(&mut self.req_buf, proto::req::INFO);
        cn.send(&self.req_buf)?;
        self.info = cn.await_any_with(&[resp::INFO], proto::ms(5000), |_, p| clean_info(&String::from_utf8_lossy(p)))?;
        Ok(())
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
        let cn = self.conn.as_mut().expect("recv_query_into requires a daemon connection");
        let wire_len =
            cn.await_any_with(&[resp::COMPACT], proto::ms(60_000), |_, payload| proto::decode_history_into(payload, out).map(|()| payload.len()))??;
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

    /// Earliest timestamp this source may hold across all tiers (`raw`, `1m`,
    /// `15m`, and the open hour / live ring), so `show -n N` on a fresh store
    /// does not query hours of empty buckets.
    pub(crate) fn history_floor(&mut self) -> io::Result<HistoryFloor> {
        if let Some(cn) = &mut self.conn {
            if !proto::info::Info::parse(self.info.as_bytes()).serves_changes() {
                return Ok(HistoryFloor::Unknown);
            }
            self.req_buf.clear();
            proto::changes::request_frame(&mut self.req_buf, &proto::changes::Cursor::NONE);
            cn.send(&self.req_buf)?;
            let ch = cn.await_any_with(&[resp::CHANGES], proto::ms(5000), |_, p| proto::changes::parse(p))?;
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

/// Series names from the WAL and the newest raw chunks (no daemon running).
#[cfg(feature = "storage")]
fn local_names(root: &std::path::Path, wal_reg: Option<&crate::series::Registry>) -> Vec<String> {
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

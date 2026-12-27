use super::*;

impl FHost {
    pub(super) fn new(h: &CfgHost, idx: usize) -> FHost {
        FHost {
            name: h.name.clone(),
            addr: h.addr.clone(),
            token: h.token.clone(),
            machine: h.machine.clone(),
            disconnected: h.disconnected,
            idx,
            conn: None,
            opener: Opener::default(),
            state: if h.disconnected { HostState::Disconnected } else { HostState::Idle },
            why: String::new(),
            zone: None,
            dir: Dir::default(),
            info: Info::default(),
            have: false,
            live_seen: false,
            last_t: 0,
            last_frame_ns: 0,
            reconnect_at_ns: 0,
            backoff_ms: 0,
            interval_s: 1,
            dup: false,
            prefilled: false,
            filled: false,
            h_cpu: Hist::default(),
            h_gpu: Default::default(),
            h_ram: Hist::default(),
            h_watts: Hist::default(),
            top_name: String::new(),
            top_home: false,
            top_cpu: None,
            top_req_ns: 0,
            info_req_ns: 0,
            top_followup_at_ns: 0,
            top_retry_armed: false,
            frame_buf: Vec::new(),
            period_req_ns: 0,
            period_start: 0,
            pending: 0,
            energy: None,
            copy: None,
            copy_at_ns: 0,
        }
    }
}

/// What the cards show of a host from the collector's copy.
pub(crate) struct CopyView {
    /// when the collector last pulled it, and how far its history goes
    pub(super) pulled: i64,
    pub(super) until: i64,
    /// the period start its energy was read for (0: none)
    pub(super) period: i64,
}

impl FHost {
    /// The card shows the collector's copy: the host does not answer (its
    /// last live values, if any, are stale) and there is a copy.
    pub(crate) fn copy_shown(&self) -> bool {
        self.copy.is_some() && matches!(self.state, HostState::Down | HostState::AuthFailed | HostState::Version(_))
    }

    /// Configured `[hosts]` name, masked at `privacy >= 1` (matches `H` Hosts modal rows).
    pub(crate) fn config_label(&self, privacy: u8) -> std::borrow::Cow<'_, str> {
        super::super::masked(privacy, 1, "host ", self.idx + 1, &self.name)
    }

    pub(super) fn label(&self, privacy: u8) -> std::borrow::Cow<'_, str> {
        let raw = match self.info.get("host") {
            // Multi-boot OSes often share the physical box's OS hostname (e.g.
            // `host=minipc` on both `win-minipc` and `lin-minipc` with
            // `machine = "minipc"`): prefer the configured profile name so the
            // active OS is unmistakable in cards, tables, and standby labels.
            Some(host)
                if self.idx > 0
                    && !self.machine.is_empty()
                    && !self.name.is_empty()
                    && host.eq_ignore_ascii_case(&self.machine)
                    && !self.name.eq_ignore_ascii_case(&self.machine) =>
            {
                self.name.as_str()
            }
            Some(host) => host,
            None => self.name.as_str(),
        };
        super::super::masked(privacy, 1, "host ", self.idx + 1, raw)
    }

    /// Live sampling interval in ms for this host's history rings (clamped to
    /// 1s..=1h to match the remote 1 sample/s graph ring cadence).
    pub(crate) fn live_interval_ms(&self) -> u64 {
        if let Some(secs) = self.info.num("interval").filter(|&v| v > 0.0) {
            let iv_s = secs.clamp(1.0, 3600.0) as u32;
            if self.interval_s > 1 && iv_s != self.interval_s {
                return u64::from(self.interval_s) * 1000;
            }
            return ((secs * 1000.0).round() as u64).clamp(1000, 3_600_000);
        }
        u64::from(self.interval_s.max(1)) * 1000
    }

    /// Visible graph timespan in milliseconds for a card with inner area
    /// `in_w` × `in_h`, or `None` when no graph or CPU sparkline is drawn.
    pub(super) fn card_span_ms(&self, in_w: usize, in_h: usize, cx: &Ctx) -> Option<u64> {
        let symbol_cols = cx.o.graph_symbol.cols();
        if in_w == 0 || in_h == 0 || symbol_cols == 0 {
            return None;
        }
        if self.copy_shown() {
            let gh = in_h.saturating_sub(1);
            if gh == 0 || self.h_cpu.len() == 0 {
                return None;
            }
            let plotted = (in_w * symbol_cols).min(self.h_cpu.len());
            return (plotted > 0).then(|| (plotted as u64).saturating_mul(60_000));
        }
        if !self.have {
            return None;
        }
        let lay = CardLayout::for_live(self, in_w, in_h, cx);
        if lay.graph_w == 0 {
            return None;
        }
        let samples = lay.graph_w * symbol_cols;
        Some((samples as u64).saturating_mul(self.live_interval_ms()))
    }

    /// Time anchor (last sample, ms between samples) for this host's history rings:
    /// collector copies hold 60 s buckets ending at `c.until` aligned to 60 s,
    /// while live hosts use their own `(last_t, live_interval_ms)`.
    pub(crate) fn hover_time_anchor(&self) -> (i64, u64) {
        if let Some(c) = self.copy.as_deref().filter(|_| self.copy_shown()) {
            let end = if c.until > 0 { c.until - c.until.rem_euclid(60) } else { 0 };
            (end, 60_000)
        } else {
            (self.last_t, self.live_interval_ms())
        }
    }

    /// True when the host has an established connection and has sent a live frame.
    pub(crate) fn is_live(&self) -> bool {
        self.state == HostState::Live && self.have && self.live_seen
    }

    /// True when the host is manually disconnected.
    pub(crate) fn is_disconnected(&self) -> bool {
        self.disconnected || self.state == HostState::Disconnected
    }

    /// Cancel any pending cold-start top-process follow-up timer.
    pub(super) fn clear_top_followup(&mut self) {
        self.top_followup_at_ns = 0;
        self.top_retry_armed = false;
    }

    /// Drop the active connection and its per-connection timers.
    pub(super) fn drop_conn(&mut self) {
        self.conn = None;
        self.info_req_ns = 0;
        self.clear_top_followup();
    }

    /// True when this host is eligible for top-process polls (and follow-ups)
    /// while the cards view is shown.
    pub(super) fn can_poll_top(&self) -> bool {
        !self.dup
            && !self.is_disconnected()
            && self.have
            && self.state == HostState::Live
            && self.conn.is_some()
            && self.info.get("procs").is_some_and(|v| !v.is_empty())
    }

    pub(super) fn schedule_with_sibling(&mut self, sibling_live: bool) {
        self.why.clear();
        self.clear_top_followup();
        if sibling_live {
            // Paused standby: another OS on this physical machine is live, so
            // do not schedule background dials. Dropping the active sibling
            // wakes all non-disconnected siblings immediately.
            self.backoff_ms = 0;
            self.reconnect_at_ns = 0;
            self.state = HostState::Down;
            return;
        }
        self.backoff_ms = fleet_lost_wait_ms(self.backoff_ms);
        self.retry_later();
    }

    /// Down until `backoff_ms` from now and up to a quarter more, so hosts
    /// lost together do not all come back in the same instant.
    pub(super) fn retry_later(&mut self) {
        let mut b = [0u8; 1];
        let _ = crate::auth::random(&mut b);
        let wait_ms = self.backoff_ms + self.backoff_ms / 4 * u64::from(b[0]) / 255;
        self.reconnect_at_ns = sys::mono_ns() + wait_ms * 1_000_000;
        self.state = HostState::Down;
    }

    pub(super) fn lost(&mut self) {
        self.drop_conn();
        self.schedule_with_sibling(false);
    }

    /// The daemon refused the handshake: tried again after a long wait when
    /// that can help, else shown as failed until the view is reopened.
    pub(super) fn auth_failed(&mut self, e: &AuthError) {
        self.drop_conn();
        self.why = refusal(e);
        if retryable(e) {
            self.backoff_ms = refused_wait_ms(self.backoff_ms, e);
            self.retry_later();
            return;
        }
        self.reconnect_at_ns = 0;
        self.state = HostState::AuthFailed;
    }

    /// The daemon's info arrived.
    pub(super) fn on_info(&mut self, p: &[u8], own_zone: bool) {
        self.info.set(p);
        if let Some(iv) = self.info.num("interval") {
            self.interval_s = iv.clamp(1.0, 3600.0) as u32;
        }
        if self.info.get("procs").is_none_or(str::is_empty) {
            self.clear_top_followup();
        }
        self.find_zone(own_zone);
    }

    /// Look the host's time zone up (it reads a file), when the view counts
    /// days in each host's own.
    pub(super) fn find_zone(&mut self, own_zone: bool) {
        self.zone = own_zone.then(|| crate::tz::Zone::of_host(self.info.get("tz"), self.info.get("tz_offset").and_then(|o| o.trim().parse().ok()))).flatten();
    }

    /// A connection ready for requests: ask for the info and the samples.
    pub(super) fn established(&mut self, mut cn: Conn) {
        let mut b = Vec::with_capacity(16);
        proto::empty_frame(&mut b, proto::req::INFO);
        proto::subscribe_frame(&mut b);
        // answers asked for on the last connection never come
        self.pending = 0;
        self.live_seen = false;
        self.prefilled = false;
        self.filled = false;
        self.reconnect_at_ns = 0;
        self.clear_top_followup();
        self.last_frame_ns = sys::mono_ns();
        if cn.send(&b).is_err() {
            return self.lost();
        }
        self.backoff_ms = 0;
        self.why.clear();
        self.conn = Some(cn);
        self.state = HostState::Live;
    }

    pub(super) fn start_connect(&mut self, wake: Option<&LocalStream>) {
        self.reconnect_at_ns = 0;
        self.clear_top_followup();
        self.state = HostState::Connecting;
        self.opener.start(&self.addr, &self.token, wake);
    }

    /// The attempt to connect, if it is done. True when it was.
    pub(super) fn finish_connect(&mut self, sibling_live: bool) -> bool {
        match self.opener.poll() {
            None => return false,
            Some(Ok(cn)) => self.established(cn),
            Some(Err(ConnError::Auth(e))) => self.auth_failed(&e),
            Some(Err(ConnError::Version { daemon })) => {
                self.drop_conn();
                self.reconnect_at_ns = 0;
                self.state = HostState::Version(daemon);
            }
            Some(Err(ConnError::Server(bedside_client::ServerError::Full))) => {
                self.schedule_with_sibling(sibling_live);
                self.why = "daemon is full".into();
            }
            Some(Err(_)) => self.schedule_with_sibling(sibling_live),
        }
        true
    }

    pub(super) fn on_top(&mut self, payload: &[u8]) {
        let (hdr, rows) = crate::procs::parse(payload, 1);
        // Cold daemon baseline reply (window=0 with no computed CPU rate,
        // including an empty reply): preserve any previously shown top process
        // so the card does not flicker, and schedule one follow-up after the
        // daemon's 2 s rate scan.
        let cold_baseline = hdr.window == 0.0 && rows.first().is_none_or(|r| r.cpu.is_none());
        if cold_baseline && self.top_retry_armed {
            self.top_retry_armed = false;
            self.top_followup_at_ns = sys::mono_ns() + TOP_FOLLOWUP_NS;
            return;
        }
        self.top_retry_armed = false;
        self.top_followup_at_ns = 0;
        match rows.first() {
            Some(r) => {
                // at most 32 bytes ending on a character boundary (also at most
                // 32 characters; a daemon other than ours may send any name)
                self.top_name = sys::str_prefix(&r.name, 32).to_string();
                // started from a home directory: its name can name the work
                self.top_home = super::super::anon::in_home(&r.args) || super::super::anon::in_home(&r.name);
                self.top_cpu = r.cpu;
            }
            None => {
                self.top_name.clear();
                self.top_cpu = None;
            }
        }
    }
}

// ---------------------------------------------------------------- frames

/// What `drain` took: whole frames, and whether an info was among them.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Got {
    pub(super) frames: usize,
    pub(super) info: bool,
}

pub(super) fn drain(h: &mut FHost) -> Got {
    let mut p = std::mem::take(&mut h.frame_buf);
    let mut got = Got::default();
    while let Some(cn) = h.conn.as_mut() {
        let Ok(Some(ty)) = cn.poll_frame_into(&mut p) else { break };
        got.frames += 1;
        match ty {
            resp::DIRECTORY => {
                let _ = h.dir.on_directory(&p);
                if !h.prefilled {
                    prefill(h);
                }
            }
            resp::LIVE => {
                if let Ok(t) = h.dir.on_live(&p) {
                    // under a second: one sample a second to the graphs
                    let again = t == h.last_t && h.info.num("interval").is_some_and(|i| i < 1.0);
                    let gaps = missed(&h.info, h.last_t, t);
                    h.last_t = t;
                    h.have = true;
                    h.live_seen = true;
                    if !again {
                        for _ in 0..gaps {
                            [&mut h.h_cpu, &mut h.h_ram, &mut h.h_watts].into_iter().chain(&mut h.h_gpu).for_each(|r| r.push(None));
                        }
                        push_hist(h);
                    }
                }
            }
            resp::COMPACT => {
                if let Ok(r) = proto::decode_history(&p) {
                    // the period view's energy query is tagged with its start
                    match table::period_tag(&r) {
                        Some(start) => {
                            h.pending &= !table::PEND_ENERGY;
                            h.energy = Some(table::energy_of(&h.info, h.interval_s, &r, start));
                        }
                        None => on_result(h, &r),
                    }
                }
            }
            resp::PROCS => h.on_top(&p),
            resp::ERR => {
                // a request refused: nothing more to wait for in a dump
                h.pending = 0;
            }
            resp::INFO => {
                h.on_info(&p, matches!(crate::tz::view(), crate::tz::View::Host));
                h.info_req_ns = sys::mono_ns().max(1);
                got.info = true;
            }
            _ => {}
        }
    }
    h.frame_buf = p;
    got
}

/// Ask for the last few minutes so the histories start full (the answer
/// replaces the rings in on_result).
pub(super) fn prefill(h: &mut FHost) {
    h.prefilled = true;
    let mut names: Vec<String> = PREFILL_NAMES.iter().map(|s| s.to_string()).collect();
    for g in gpus_of(&h.info) {
        names.push(format!("{}.u", g.prefix));
        names.push(format!("{}.pw", g.prefix));
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let step = h.interval_s;
    let end = sys::now();
    let mut b = Vec::new();
    proto::query_frame(&mut b, end - PREFILL_SAMPLES * step as i64, end, step, &names);
    if let Some(cn) = h.conn.as_mut() {
        let _ = cn.send(&b);
    }
}

pub(super) fn on_result(h: &mut FHost, r: &proto::RFrame) {
    fill_hists(&mut h.h_cpu, &mut h.h_gpu, &mut h.h_ram, &mut h.h_watts, &h.info, r);
    // the newest live value, so the rings end where the meters are
    if h.have {
        push_hist(h);
    }
    h.filled = true;
}

/// Replace the history rings with a history answer's buckets.
pub(super) fn fill_hists(h_cpu: &mut Hist, h_gpu: &mut [Hist; MAX_GPU_ROWS], h_ram: &mut Hist, h_watts: &mut Hist, info: &Info, r: &proto::RFrame) {
    let idx = r.index();
    let s_cpu = idx.find("cpu");
    let s_mem_u = idx.find("mem.used");
    let s_mem_t = idx.find("mem.total");
    let gpu_u: Vec<Option<&proto::RSeries>> = gpus_of(info).map(|g| idx.find(&sf!(32, "{}.u", g.prefix))).collect();
    h_cpu.clear();
    h_ram.clear();
    h_watts.clear();
    h_gpu.iter_mut().for_each(Hist::clear);
    for i in 0..r.nb as usize {
        let lk = idx.at(i);
        h_cpu.push(s_cpu.and_then(|s| s.avg(i)));
        for (gi, hg) in h_gpu.iter_mut().enumerate() {
            hg.push(gpu_u.get(gi).copied().flatten().and_then(|s| s.avg(i)));
        }
        h_ram.push(match (s_mem_u.and_then(|s| s.avg(i)), s_mem_t.and_then(|s| s.avg(i))) {
            (Some(u), Some(t)) if t > 0.0 => Some(100.0 * u / t),
            _ => None,
        });
        h_watts.push(power_of(info, &lk).total);
    }
}

/// Minutes of history a card shows from the collector's copy.
pub(super) const COPY_MINUTES: i64 = 300;

/// Read host `h`'s copy under the collector directory `root`: the last
/// hours of history into its rings, and with `period` the energy since
/// then. No copy: none shown.
#[cfg(feature = "collector")]
pub(super) fn load_copy(root: &std::path::Path, h: &mut FHost, period: Option<i64>) {
    let Some(c) = crate::collector::copy::open(root, &h.name) else {
        h.copy = None;
        return;
    };
    let now = sys::now();
    let mut info = Info::default();
    info.set(c.info.as_bytes());
    let mut names: Vec<String> = PREFILL_NAMES.iter().map(|s| s.to_string()).collect();
    for g in gpus_of(&info) {
        names.push(format!("{}.u", g.prefix));
        names.push(format!("{}.pw", g.prefix));
    }
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    // the copy's last hours, whenever they were
    let end = c.until().max(60).min(now + 60);
    let end = end - end.rem_euclid(60);
    let res = c.query(&refs, end - COPY_MINUTES * 60, end, 60, now);
    fill_hists(&mut h.h_cpu, &mut h.h_gpu, &mut h.h_ram, &mut h.h_watts, &info, &proto::RFrame::from_result(&res));
    if let Some(start) = period {
        let inputs = crate::energy::inputs(&c.names());
        if !inputs.is_empty() {
            let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
            let stop = now.max(start + 1);
            let res = c.query(&refs, start, stop, table::energy_step(stop - start), now);
            h.energy = Some(table::energy_of(&info, c.interval(), &proto::RFrame::from_result(&res), start));
        }
    }
    // the period view's price and currency come with the info
    if h.info.get("host").is_none() {
        h.info = info;
        h.find_zone(matches!(crate::tz::view(), crate::tz::View::Host));
    }
    h.copy = Some(Box::new(CopyView { pulled: c.pulled_at(), until: c.until(), period: period.unwrap_or(0) }));
}

/// Append the current values to the host's history rings.
pub(super) fn push_hist(h: &mut FHost) {
    let d = &h.dir;
    h.h_cpu.push(d.get("cpu"));
    let mut gpus = gpus_of(&h.info);
    h.h_gpu.iter_mut().for_each(|hg| hg.push(gpus.next().and_then(|g| d.get(&sf!(32, "{}.u", g.prefix)))));
    h.h_ram.push(ram_pct(&|n| d.get(n)));
    h.h_watts.push(power_of(&h.info, &|n| d.get(n)).total);
}

pub(super) fn ram_pct(look: super::super::Look) -> Option<f64> {
    let u = look("mem.used")?;
    let t = look("mem.total")?;
    (t > 0.0).then(|| 100.0 * u / t)
}

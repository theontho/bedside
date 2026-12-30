//! Connecting to a host, the per-host cache, reconnection, the history
//! fill-in after connecting and the frames that arrive; local sampling.

use super::*;
use bedside_client::AuthError;

pub(super) struct Local {
    reg: Registry,
    col: Collector,
    sample: Sample,
    procs: crate::procs::Scanner,
    /// CPU package power since the last process scan (energy split)
    procs_w: crate::procs::PowerMean,
}

/// Samples missing between the last one and the one at `t` (the host slept,
/// or its daemon stalled): the graphs get that many gaps, so a column's
/// place says its time. None while less than two intervals are missing, or
/// when the host's info does not give the interval.
pub(super) fn missed(info: &Info, last_t: i64, t: i64) -> usize {
    let Some(iv) = info.num("interval").filter(|v| v.is_finite() && *v > 0.0) else { return 0 };
    let iv = iv.max(1.0);
    let gap = t.saturating_sub(last_t) as f64;
    if last_t <= 0 || gap <= 2.0 * iv {
        return 0;
    }
    ((gap / iv).round() as usize).saturating_sub(1).min(HIST)
}

/// What `drain_frames` took from the connection.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Drained {
    /// whole frames; 0 when only a part of one had arrived
    pub frames: usize,
    /// one of them is worth a draw at once: an answer, or the first sample
    pub at_once: bool,
}

/// State of a host switched away from, restored on return within the TTL.
pub(super) struct HostCache {
    saved: i64,
    /// Monotonic sequence number breaking same-second eviction ties (oldest first).
    used_seq: u64,
    /// Wall time through which `h_*`/`tracks.hist` hold completed history
    /// (`None` when initial backfill never completed or a gap prefill failed).
    hist_upto: Option<i64>,
    hist_fresh: usize,
    last_t: i64,
    interval_s: u32,
    dir: Dir,
    info: Info,
    tracks: Tracks,
    h_cpu: Hist,
    h_gpu: [Hist; MAX_GPUS],
    h_watts: Hist,
    h_ram: Hist,
    h_rx: Hist,
    h_tx: Hist,
    panels: panels::PanelData,
}

impl<'c> State<'c> {
    fn clear_hists(&mut self) {
        self.h_cpu.clear();
        self.h_gpu.iter_mut().for_each(Hist::clear);
        self.h_watts.clear();
        self.h_rx.clear();
        self.h_tx.clear();
        self.h_ram.clear();
        for h in &mut self.tracks.hist {
            h.clear();
        }
    }

    /// Move the loaded host's state (directory, values, info, histories)
    /// into the cache, leaving the state empty.
    fn save_host(&mut self) {
        let Some(i) = self.loaded.take() else { return };
        if self.dir.names.is_empty() || !self.have_data {
            return;
        }
        if i >= self.cache.len() {
            self.cache.resize_with(i + 1, || None);
        }
        // Keep the previous snapshot timestamp when no fresh live frame
        // arrived during this visit (e.g. rapid Tab sweeping across a cached
        // host before it reconnects), so cache age and TTL stay truthful.
        let now = sys::now();
        let saved = if self.cached_at != 0 { self.cached_at } else { now };
        // Only mark history complete via the full-ring fallback once `HIST`
        // contiguous post-gap live samples have replaced every older slot; an
        // interrupted/failed initial or gap prefill otherwise stays `None`.
        let hist_upto = self.hist_upto.or_else(|| (self.hist_fresh >= HIST).then_some(saved));
        // Zoom buffers are always re-queried after switching hosts (`z_dirty = true`),
        // so drop them before stashing `tracks` into the cache.
        let mut freed = self.tracks.clear_zoom();
        self.cache_seq = self.cache_seq.wrapping_add(1);
        self.cache[i] = Some(Box::new(HostCache {
            saved,
            used_seq: self.cache_seq,
            hist_upto,
            hist_fresh: self.hist_fresh,
            last_t: self.last_t,
            interval_s: self.interval_s,
            dir: std::mem::take(&mut self.dir),
            info: std::mem::take(&mut self.info),
            tracks: std::mem::take(&mut self.tracks),
            h_cpu: self.h_cpu.clone(),
            h_gpu: self.h_gpu.clone(),
            h_watts: self.h_watts.clone(),
            h_ram: self.h_ram.clone(),
            h_rx: self.h_rx.clone(),
            h_tx: self.h_tx.clone(),
            panels: self.pv.take_data(),
        }));
        // Enforce TTL and MAX_CACHED cap so tabbing across many hosts cannot
        // grow RSS unboundedly.
        let mut active = 0usize;
        for slot in &mut self.cache {
            if let Some(hc) = slot.as_ref() {
                if now - hc.saved > self.cache_ttl {
                    *slot = None;
                    freed = true;
                } else {
                    active += 1;
                }
            }
        }
        while active > MAX_CACHED {
            let victim = self
                .cache
                .iter()
                .enumerate()
                .filter_map(|(idx, slot)| {
                    if idx == i {
                        return None;
                    }
                    slot.as_ref().map(|hc| (idx, hc.saved, hc.used_seq))
                })
                .min_by_key(|&(_, s, seq)| (s, seq))
                .map(|(idx, _, _)| idx);
            let Some(victim) = victim else { break };
            self.cache[victim] = None;
            active -= 1;
            freed = true;
        }
        if freed {
            sys::release_heap();
        }
    }

    /// Restore host `i` from the cache if it is younger than the TTL;
    /// returns when the snapshot was saved (for the "cached Ns ago" label).
    /// `self.hist_upto` is restored separately so an uncompleted initial
    /// backfill stays `None`.
    fn restore_host(&mut self, i: usize) -> Option<i64> {
        let hc = self.cache.get_mut(i)?.take()?;
        if sys::now() - hc.saved > self.cache_ttl {
            return None;
        }
        let hc = *hc;
        self.dir = hc.dir;
        self.tracks = hc.tracks;
        self.info = hc.info;
        self.last_t = hc.last_t;
        self.interval_s = hc.interval_s;
        self.hist_upto = hc.hist_upto;
        self.hist_fresh = hc.hist_fresh;
        self.h_cpu = hc.h_cpu;
        self.h_gpu = hc.h_gpu;
        self.h_watts = hc.h_watts;
        self.h_ram = hc.h_ram;
        self.h_rx = hc.h_rx;
        self.h_tx = hc.h_tx;
        self.pv.restore_data(hc.panels);
        Some(hc.saved)
    }

    /// Swap the shown state to host_i: save the old host's, then restore the
    /// new one's from the cache (marked cached) or start empty (loading).
    /// Nothing of the previous host stays on screen. Returns the start of the
    /// history gap to prefill (`None` when a full live backfill is needed).
    pub(super) fn switch_state(&mut self) -> Option<i64> {
        let same_host = self.loaded == Some(self.host_i);
        let shown = self.info.get("host").is_some().then(|| self.box_opts(self.has_power()));
        self.save_host();
        self.prefill = None;
        self.late_prefill = None;
        self.pend_live.clear();
        self.ports.reset();
        self.pv.reset();
        self.hover = None;
        let restored = self.restore_host(self.host_i);
        self.cached_at = restored.unwrap_or(0);
        if restored.is_none() {
            self.clear_hists();
            self.tracks.clear();
            // a fresh directory comes with the subscription
            self.dir.clear();
            self.info.set(b"");
            self.interval_s = self.cfg.interval.max(1);
            self.last_t = 0;
            self.hist_upto = None;
            self.hist_fresh = 0;
        }
        self.loaded = Some(self.host_i);
        self.z_dirty = true;
        if !same_host {
            self.local = None;
            self.z.n = 0;
            self.marks.clear();
            self.clear_top_hist();
            self.top_hist_asked = false;
            self.top_hist_out = 0;
            self.z_req_window = (0, 0);
            self.reconnect_at_ns = 0;
            self.backoff_ms = 0;
        }
        self.have_data = restored.is_some();
        self.connect_ns = sys::mono_ns();
        self.info_req_ns = 0;
        if restored.is_none() {
            self.layout_hint = shown.or(self.layout_hint);
        }
        self.settle_until_ns = if restored.is_none() { self.connect_ns + SETTLE_NS } else { 0 };
        self.slow_painted = false;
        if same_host {
            // Preserve active transient notices across automatic same-host retries.
            self.clear_conn_status();
        } else {
            self.clear_all_status();
        }
        self.hist_upto
    }

    /// Arm the next reconnection attempt; returns the wait in seconds.
    fn schedule_reconnect(&mut self) -> u64 {
        self.backoff_ms = lost_wait_ms(self.backoff_ms);
        self.reconnect_at_ns = sys::mono_ns() + self.backoff_ms * 1_000_000;
        self.backoff_ms / 1000
    }

    /// Record that `idx` is currently online for its multi-boot `machine` group.
    pub(super) fn note_host_online(&mut self, idx: usize) {
        if idx == 0 {
            return;
        }
        if let Some(h) = self.hosts.get(idx)
            && !h.disconnected
            && !h.machine.is_empty()
        {
            self.machine_online.insert(h.machine.clone(), idx);
        }
    }

    /// Clear `idx` as the known-online sibling for its multi-boot `machine` group.
    pub(super) fn note_host_offline(&mut self, idx: usize) {
        if let Some(h) = self.hosts.get(idx)
            && !h.machine.is_empty()
            && self.machine_online.get(&h.machine) == Some(&idx)
        {
            self.machine_online.remove(&h.machine);
        }
    }

    /// Synchronize `machine_online` from Fleet's current live/offline host state.
    pub(super) fn sync_machine_online_from_fleet(&mut self) {
        let Some(f) = self.fleet.as_ref() else { return };
        let n = f.hosts_len().min(self.hosts.len());
        for idx in 1..n {
            let h = &self.hosts[idx];
            if h.machine.is_empty() {
                continue;
            }
            if !h.disconnected && f.host_is_live(idx) {
                self.machine_online.insert(h.machine.clone(), idx);
            } else if self.machine_online.get(&h.machine) == Some(&idx) && !f.host_is_connecting_or_live(idx) {
                self.machine_online.remove(&h.machine);
            }
        }
    }

    /// Returns `Some(active_sibling_idx)` when `idx` is a multi-boot standby
    /// sibling whose physical `machine` already has another OS online.
    pub(super) fn standby_sibling(&self, idx: usize) -> Option<usize> {
        let h = self.hosts.get(idx)?;
        if idx == 0 || h.disconnected || h.machine.is_empty() {
            return None;
        }
        if self.view == View::Fleet
            && let Some(f) = self.fleet.as_ref()
            && let Some(si) = f.live_sibling_idx(idx)
            && si < self.hosts.len()
        {
            return Some(si);
        }
        self.machine_online
            .get(&h.machine)
            .copied()
            .filter(|&si| si != idx && si < self.hosts.len() && !self.hosts[si].disconnected && self.hosts[si].machine == h.machine)
    }

    pub(super) fn conn_lost(&mut self, why: &str) {
        self.conn = None;
        self.note_host_offline(self.host_i);
        let wait = self.schedule_reconnect();
        self.set_conn_status(true, |_| format!("daemon connection {why}; reconnecting in {wait}s (r now)"));
    }

    /// A connection attempt failed.
    pub(super) fn connect_failed(&mut self, full: bool) {
        self.note_host_offline(self.host_i);
        let wait = self.schedule_reconnect();
        let urgent = self.backoff_ms == 1000;
        let addr = self.hosts[self.host_i].addr.clone();
        if self.host_i == 0 {
            self.start_local();
            self.set_conn_status(urgent, |p| {
                let addr = if p >= 1 { "this host" } else { &addr };
                if full {
                    format!("daemon is full; sampling locally, retrying in {wait}s")
                } else {
                    format!("no daemon on {addr}: sampling locally, retrying in {wait}s")
                }
            });
            return;
        }
        let (name, masked) = (self.hosts[self.host_i].name.clone(), self.host_name_at(1).into_owned());
        self.set_conn_status(urgent, |p| {
            if full {
                format!("daemon is full on {}; retrying in {wait}s (r now)", if p >= 1 { &masked } else { &name })
            } else if p >= 1 {
                format!("cannot connect to {masked}; retrying in {wait}s (r now)")
            } else {
                format!("cannot connect to {name} ({addr}); retrying in {wait}s (r now)")
            }
        });
        if !self.have_data {
            self.info.set(b"");
            self.dir.clear();
        }
    }

    /// The daemon refused to authenticate us. A refusal that can pass by
    /// itself (its rate limit, a garbled handshake) is tried again after a
    /// long wait; a token it does not take is not, and `r` tries again.
    pub(super) fn auth_failed(&mut self, e: &AuthError) {
        self.conn = None;
        self.note_host_offline(self.host_i);
        let why = refusal(e);
        let names = [self.host_name_at(0).into_owned(), self.host_name_at(1).into_owned()];
        let name = |p: u8| &names[usize::from(p >= 1)];
        if retryable(e) {
            self.backoff_ms = refused_wait_ms(self.backoff_ms, e);
            self.reconnect_at_ns = sys::mono_ns() + self.backoff_ms * 1_000_000;
            let wait = self.backoff_ms / 1000;
            self.set_conn_status(true, |p| format!("{} refused the connection: {why}; retrying in {wait}s (r now)", name(p)));
        } else {
            self.reconnect_at_ns = 0;
            self.backoff_ms = 0;
            self.set_conn_status(true, |p| format!("auth failed for {}: {why} (r retries)", name(p)));
        }
        if !self.have_data {
            self.info.set(b"");
            self.dir.clear();
        }
        self.auth_err = Some(why);
    }

    /// The daemon speaks another protocol version: no automatic retries
    /// (it will not change by itself); `r` tries again.
    pub(super) fn wrong_version(&mut self, e: &ConnError) {
        self.conn = None;
        self.note_host_offline(self.host_i);
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        let names = [self.host_name_at(0).into_owned(), self.host_name_at(1).into_owned()];
        self.set_conn_status(true, |p| format!("{}: {e} (r retries)", names[usize::from(p >= 1)]));
        // sampling here while no daemon answered: one does now, so stop
        // and say which to upgrade
        if self.local.take().is_some() {
            self.have_data = false;
        }
        if !self.have_data {
            self.info.set(b"");
            self.dir.clear();
        }
        if let ConnError::Version { daemon } = e {
            self.version_err = Some(*daemon);
        }
    }

    /// A retry after a lost or failed connection (the status line says so):
    /// keep saying it until data arrives, not a plain "loading…".
    fn is_retry(&self) -> bool {
        !self.conn_status().is_empty() && self.loaded == Some(self.host_i)
    }

    /// Subscribe on a fresh connection.
    pub(super) fn connected(&mut self, mut cn: Conn, retry: bool) {
        self.note_host_online(self.host_i);
        self.auth_err = None;
        self.version_err = None;
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        self.last_frame_ns = sys::mono_ns();
        self.local = None;
        self.hist_oldest = None;
        self.marks.clear();
        self.clear_top_hist();
        self.top_hist_asked = false;
        self.top_hist_out = 0;
        self.z_req_window = (0, 0);
        self.hist_asked = false;
        let mut b = Vec::with_capacity(16);
        proto::empty_frame(&mut b, proto::req::INFO);
        proto::empty_frame(&mut b, proto::req::SUBSCRIBE);
        let _ = cn.send(&b);
        self.conn = Some(cn);
        self.clear_all_status();
        self.await_live = retry;
        if retry {
            let names = [self.host_name_at(0).into_owned(), self.host_name_at(1).into_owned()];
            self.set_conn_status(true, |p| format!("reconnected; waiting for data from {}…", names[usize::from(p >= 1)]));
        }
        #[cfg(windows)]
        if let Some(proto::Stream::Local(pipe)) = self.conn.as_ref().map(Conn::stream)
            && let Some(name) = pipe.system_pipe()
        {
            self.set_status(format_args!("connected to system service on {name}"));
        }
        self.pend_live.clear();
        self.late_prefill = None;
        // answers asked for on the last connection never come
        self.z_out = 0;
    }

    /// (Re)connect the current host. The connection is opened on a thread
    /// and the main loop goes on (keys, drawing): a cached host shows at
    /// once, and holding Tab never waits for the network; `finish_connect`
    /// takes it. Without a terminal (dump, tests) nothing else runs
    /// meanwhile: the whole sequence, history included, is waited for.
    pub(super) fn connect_host(&mut self) {
        self.conn = None;
        let retry = self.is_retry();
        if self.loaded != Some(self.host_i) {
            self.opener = Opener::default(); // another host's
        }
        // Local sampling continues across failed background probes. Only
        // switch away from its live state once the daemon really has room.
        let since = if retry && self.local.is_some() { None } else { self.switch_state() };
        self.auth_err = None;
        self.version_err = None;
        let h = &self.hosts[self.host_i];
        if self.host_i > 0 && h.disconnected {
            self.connecting = false;
            self.reconnect_at_ns = 0;
            self.backoff_ms = 0;
            let raw_name = h.name.clone();
            let idx = self.host_i;
            self.set_conn_status(true, |p| {
                let n = masked(p, 1, "host ", idx + 1, &raw_name);
                format!("{n} is disconnected (r or ? → H reconnects)")
            });
            return;
        }
        if let Some(sib_idx) = self.standby_sibling(self.host_i) {
            self.connecting = false;
            self.reconnect_at_ns = 0;
            self.backoff_ms = 0;
            let raw_name = self.hosts[self.host_i].name.clone();
            let sib_raw = self.hosts[sib_idx].name.clone();
            let idx = self.host_i;
            self.set_conn_status(true, |p| {
                let n = masked(p, 1, "host ", idx + 1, &raw_name);
                let sib = masked(p, 1, "host ", sib_idx + 1, &sib_raw);
                format!("{n} is in standby ({sib} is online; r probes)")
            });
            return;
        }
        self.connecting = true;
        self.opener.start(&h.addr, &h.token, self.wake.as_ref());
        self.opening = (retry, since);
        if self.tty {
            return;
        }
        while !self.finish_connect() {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let until = sys::mono_ns() + self.prefill_ns;
        while self.prefill.is_some() && sys::mono_ns() < until {
            let Some(cn) = self.conn.as_mut() else { break };
            match cn.fill(proto::ms(100)) {
                Ok(Fill::Ready) => {
                    self.drain_frames();
                }
                Ok(Fill::Eof) | Err(_) => break,
                Ok(Fill::WouldBlock) => {}
            }
        }
        self.timeout_prefill();
    }

    /// Take the connection being opened, if it is done. True when it was.
    pub(super) fn finish_connect(&mut self) -> bool {
        let Some(res) = self.opener.poll() else { return false };
        self.connecting = false;
        let (retry, since) = self.opening;
        match res {
            Ok(cn) => {
                let since = if retry && self.local.is_some() { self.switch_state() } else { since };
                self.connected(cn, retry);
                self.start_prefill(since);
            }
            Err(ConnError::Auth(why)) => self.auth_failed(&why),
            Err(e @ ConnError::Version { .. }) => self.wrong_version(&e),
            #[cfg(windows)]
            Err(ConnError::Io(e)) if self.host_i == 0 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                let wait = self.schedule_reconnect();
                self.start_local();
                self.set_conn_status(true, |p| {
                    if p == 0 {
                        format!("{e}; sampling locally, retrying in {wait}s")
                    } else {
                        format!("daemon pipe access denied; sampling locally, retrying in {wait}s")
                    }
                });
            }
            Err(e) => self.connect_failed(matches!(e, ConnError::Server(bedside_client::ServerError::Full))),
        }
        true
    }

    fn apply_pend_live(&mut self) {
        if !self.pend_live.is_empty() {
            let p = std::mem::take(&mut self.pend_live);
            // `peek_live` showed this sample (and its time) already: its
            // graph point is still to come, also from a sub-second daemon
            self.last_t = 0;
            self.on_live(&p);
        }
    }

    pub(super) fn start_local(&mut self) {
        if self.local.is_some() {
            return;
        }
        let mut reg = Registry::new();
        let Ok(col) = Collector::new(&mut reg) else { return };
        let mut l = Box::new(Local { reg, col, sample: Sample::new(), procs: crate::procs::Scanner::new(), procs_w: Default::default() });
        self.interval_s = self.cfg.interval;
        let mut ib = format!("host={}\nsource=local\n", sys::hostname());
        if let Some(id) = crate::machineid::machine_id() {
            let _ = writeln!(ib, "machine_id={id}");
        }
        l.sample.reset(l.reg.count(), sys::now());
        l.col.sample(&mut l.reg, &mut l.sample);
        l.col.info(&mut ib);
        let _ = writeln!(ib, "procs={}", l.procs.keys_text());
        if let Some(p) = self.cfg.price_per_kwh {
            let _ = write!(ib, "price_per_kwh={p}\ncurrency={}\n", self.cfg.currency);
        }
        let _ = write!(ib, "baseline_watts={}\npsu_efficiency={}\n", self.cfg.baseline_watts, self.cfg.psu_efficiency);
        self.info.set(ib.as_bytes());
        // Seed `dir` immediately with the instantaneous gauges already read in
        // sample 0 (memory, swap, load, temps, battery, filesystems, clocks,
        // GPU) so Frame 1 renders live data instead of blank boxes while
        // `FIRST_LOCAL_NS` waits for the first rate/delta tick. Leave `live_n`
        // untouched so `--dump` still waits for full delta samples (CPU%).
        self.dir.set_all(l.reg.list.iter().map(|s| (s.name.as_str(), s.scale)));
        self.tracks.sync(&self.dir.names);
        for (slot, &v) in self.dir.vals.iter_mut().zip(&l.sample.vals) {
            *slot = v;
        }
        self.have_data = true;
        self.cached_at = 0;
        self.last_t = l.sample.t;
        self.local = Some(l);
    }

    /// A local sample; with `panels`, the process and sensors boxes too
    /// (without: the caller refreshes them, after drawing the numbers).
    pub(super) fn local_sample(&mut self, panels: bool) {
        let Some(l) = self.local.as_mut() else { return };
        l.sample.reset(l.reg.count(), sys::now());
        l.col.sample(&mut l.reg, &mut l.sample);
        if self.dir.names.len() != l.reg.count() {
            self.dir.set_all(l.reg.list.iter().map(|s| (s.name.as_str(), s.scale)));
            self.tracks.sync(&self.dir.names);
        }
        for (slot, &v) in self.dir.vals.iter_mut().zip(&l.sample.vals) {
            *slot = v;
        }
        self.dir.bump_vals();
        self.have_data = true;
        self.cached_at = 0;
        self.last_t = l.sample.t;
        self.live_n += 1;
        self.push_hist();
        self.hist_fresh = (self.hist_fresh + 1).min(HIST);
        if panels {
            self.local_panels();
        }
    }

    /// Standalone mode: the process and sensors boxes from in-process readers.
    pub(super) fn local_panels(&mut self) {
        let Some(l) = self.local.as_mut() else { return };
        if !self.pv.wants_live_procs() && !self.pv.want_sensors {
            return;
        }
        let cpu_w = self
            .dir
            .get("p.pkg")
            .or_else(|| self.dir.get("p.apu.cpu"))
            .or_else(|| self.dir.get("p.cpu"))
            .or_else(|| self.dir.get("batt.w").filter(|&w| w < -0.05).map(|w| -w));
        let l = &mut **l;
        if self.pv.wants_live_procs() {
            l.procs_w.add(cpu_w);
        }
        self.pv.local_refresh(&mut l.procs, &mut l.procs_w, &mut l.col, &l.reg, &l.sample, cpu_w);
    }

    /// Fill in the history since the cached snapshot (or the whole graph
    /// width) once the host's info and directory have arrived: no waiting,
    /// the steps run as their frames come in (`drain_frames`). Live samples
    /// meanwhile show their numbers at once; their graph points are held so
    /// the history stays in time order.
    pub(super) fn start_prefill(&mut self, since: Option<i64>) {
        self.prefill = Some(Prefill { since, info: false, dir: false, sent: false, end: 0, at_ns: sys::mono_ns() });
    }

    /// Send the history query once info and directory are in.
    fn prefill_step(&mut self) {
        let Some(pf) = self.prefill.as_ref() else { return };
        if pf.sent || !pf.info || !pf.dir || self.dir.names.is_empty() {
            return;
        }
        let since = pf.since;
        let now = sys::now();
        let iv = self.interval_s as i64;
        let mut start = now - HIST as i64 * iv;
        if let Some(s0) = since {
            if now - s0 < iv {
                return self.end_prefill();
            }
            start = start.max(s0);
        }
        let mut b = Vec::new();
        proto::query_frame(&mut b, start, now, iv as u32, &self.graph_names());
        if self.conn.as_mut().is_none_or(|c| c.send(&b).is_err()) {
            return self.fail_prefill();
        }
        if let Some(pf) = self.prefill.as_mut() {
            pf.sent = true;
            pf.end = now;
        }
    }

    /// Apply a decoded history prefill reply to the live rings. Returns
    /// `None` on decode failure, `Some(true)` when a full backfill replaced
    /// the rings with historical buckets, and `Some(false)` otherwise.
    fn apply_prefill_frame(&mut self, full: bool, end: i64, payload: &[u8]) -> Option<bool> {
        let Ok(f) = proto::decode_history(payload) else {
            return None;
        };
        let has_any = f.series.iter().any(|sr| (0..f.nb as usize).any(|k| sr.avg(k).is_some()));
        if full {
            if has_any {
                self.clear_hists();
            } else if self.h_cpu.len() > 0 {
                // Keep any live samples already collected rather than
                // overwriting them with an all-empty history answer.
                self.hist_upto = Some(end);
                return Some(false);
            }
        }
        let idx = f.index();
        let net_series = self.phys_net_series(&idx);
        let nb = f.nb as usize;
        for i in 0..nb {
            let look = idx.at(i);
            let d = self.derive_with_net(&look, phys_net_at(&net_series, i));
            self.push_derived(d);
        }
        self.tracks.push_frame(&idx, nb);
        let mut updated_vals = false;
        for di in 0..self.dir.names.len() {
            if self.dir.vals[di] != MISSING {
                continue;
            }
            let Some(sr) = idx.find(&self.dir.names[di]) else { continue };
            if let Some(v) = (0..nb).rev().find_map(|k| sr.avg(k)) {
                self.dir.vals[di] = (v * self.dir.scales[di] as f64).round() as i64;
                self.have_data = true;
                updated_vals = true;
            }
        }
        if updated_vals {
            self.dir.bump_vals();
        }
        self.hist_upto = Some(end);
        Some(full && has_any)
    }

    /// Apply a late full prefill reply that arrived after `timeout_prefill()`,
    /// preserving any newer live samples already plotted since the timeout.
    fn apply_late_prefill(&mut self, lp: LatePrefill, payload: &[u8]) {
        if !lp.full || self.hist_upto.is_some() {
            return;
        }
        let k = lp.live_since.min(self.h_cpu.len());
        let saved = (k > 0).then(|| {
            (
                self.h_cpu.tail(k),
                std::array::from_fn::<_, MAX_GPUS, _>(|i| self.h_gpu[i].tail(k)),
                self.h_watts.tail(k),
                self.h_ram.tail(k),
                self.h_rx.tail(k),
                self.h_tx.tail(k),
                self.tracks.hist.iter().map(|h| h.tail(k)).collect::<Vec<_>>(),
            )
        });
        if self.apply_prefill_frame(true, lp.end, payload) == Some(true)
            && let Some((cpu, gpu, watts, ram, rx, tx, tracks)) = saved
        {
            for v in cpu {
                self.h_cpu.push_f32(v);
            }
            for (h, vals) in self.h_gpu.iter_mut().zip(gpu) {
                for v in vals {
                    h.push_f32(v);
                }
            }
            for v in watts {
                self.h_watts.push_f32(v);
            }
            for v in ram {
                self.h_ram.push_f32(v);
            }
            for v in rx {
                self.h_rx.push_f32(v);
            }
            for v in tx {
                self.h_tx.push_f32(v);
            }
            for (h, vals) in self.tracks.hist.iter_mut().zip(tracks) {
                for v in vals {
                    h.push_f32(v);
                }
            }
            self.hist_upto = Some(sys::now());
        }
    }

    /// The history query's answer.
    fn prefill_answer(&mut self, payload: &[u8]) {
        let (full, end) = self.prefill.as_ref().map_or_else(|| (false, sys::now()), |pf| (pf.since.is_none(), pf.end));
        if self.apply_prefill_frame(full, end, payload).is_some() {
            self.end_prefill();
        } else {
            self.fail_prefill();
        }
    }

    /// Prefill failed (send error, daemon `ERR`, or timeout): mark the live
    /// rings incomplete so an unfilled gap or missing backfill is repaired on
    /// the next visit rather than masked by subsequent live ticks.
    fn fail_prefill(&mut self) {
        self.hist_upto = None;
        self.hist_fresh = 0;
        self.end_prefill();
    }

    /// Timed out waiting for the history fill-in: let live ticks plot at once,
    /// and remember an in-flight query so its late answer does not clobber zoom.
    pub(super) fn timeout_prefill(&mut self) {
        if let Some(pf) = self.prefill.as_ref()
            && pf.sent
        {
            self.late_prefill = Some(LatePrefill { full: pf.since.is_none(), end: pf.end, live_since: 0 });
        }
        self.fail_prefill();
    }

    /// Done (or given up): the held live sample follows the history.
    pub(super) fn end_prefill(&mut self) {
        self.prefill = None;
        self.apply_pend_live();
    }

    pub(super) fn drain_frames(&mut self) -> Drained {
        let mut p = std::mem::take(&mut self.frame_buf);
        let mut got = Drained::default();
        while let Some(cn) = self.conn.as_mut() {
            let Ok(Some(ty)) = cn.poll_frame_into(&mut p) else { break };
            got.frames += 1;
            got.at_once |= ty != resp::LIVE || !self.have_data;
            match ty {
                resp::DIRECTORY => {
                    self.on_directory(&p);
                    if let Some(pf) = self.prefill.as_mut() {
                        pf.dir = true;
                    }
                    self.prefill_step();
                }
                resp::LIVE if self.prefill.is_some() => self.peek_live(&p),
                resp::LIVE => self.on_live(&p),
                resp::INFO => {
                    self.info.set(&p);
                    self.info_req_ns = sys::mono_ns().max(1);
                    if let Some(ivl) = self.info.num("interval") {
                        self.interval_s = ivl.clamp(1.0, 3600.0) as u32;
                    }
                    if let Some(pf) = self.prefill.as_mut() {
                        pf.info = true;
                        self.prefill_step();
                    }
                }
                resp::COMPACT if self.prefill.as_ref().is_some_and(|pf| pf.sent) => self.prefill_answer(&p),
                resp::COMPACT if self.late_prefill.is_some() => {
                    if let Some(lp) = self.late_prefill.take() {
                        self.apply_late_prefill(lp, &p);
                    }
                }
                resp::COMPACT => self.on_result(&p),
                resp::LISTENING => self.ports.on_ports(&p),
                // `t` that the daemon could not answer (no socket table)
                resp::ERR if self.ports.pending && (p == b"Sys" || p == b"UnknownRequest") => self.ports.on_error(&p),
                // the history query failed: go on without it
                resp::ERR if self.prefill.as_ref().is_some_and(|pf| pf.sent) => self.fail_prefill(),
                resp::ERR if self.late_prefill.is_some() => {
                    self.late_prefill = None;
                }
                resp::ERR if self.z_out > 0 => self.zoom_answered(),
                resp::ERR if self.top_hist_out > 0 => self.top_hist_out -= 1,
                proto::resp::PROCS => self.pv.on_procs(&p),
                proto::resp::SENSORS => self.pv.on_sensors(&p),
                proto::resp::CHANGES => self.on_changes(&p),
                proto::resp::MARKS => self.set_marks(proto::marks::parse(&p).map(|m| m.marks).unwrap_or_default()),
                proto::resp::TOP_PROCS => {
                    let snaps = proto::top_procs::parse(&p).map(|h| h.snapshots).unwrap_or_default();
                    self.set_top_hist(snaps);
                }
                _ => {}
            }
        }
        const DRAIN_FRAME_BUF_KEEP: usize = 256 * 1024;
        if p.capacity() > DRAIN_FRAME_BUF_KEEP {
            p = Vec::new();
            sys::release_heap();
        }
        self.frame_buf = p;
        got
    }

    /// Refresh `INFO` once a minute on an open daemon connection so newly
    /// calibrated keys (such as `power_est`) reach long-lived TUI sessions.
    pub(super) fn maybe_refresh_info(&mut self) {
        const INFO_EVERY_NS: u64 = 60_000_000_000;
        if self.info_req_ns == 0 || self.prefill.is_some() {
            return;
        }
        let now = sys::mono_ns();
        if now.saturating_sub(self.info_req_ns) < INFO_EVERY_NS {
            return;
        }
        let Some(cn) = self.conn.as_mut() else { return };
        let mut b = Vec::with_capacity(8);
        proto::empty_frame(&mut b, proto::req::INFO);
        if cn.send(&b).is_ok() {
            self.info_req_ns = now.max(1);
        }
    }

    pub(super) fn on_directory(&mut self, p: &[u8]) {
        let _ = self.dir.on_directory(p);
        self.tracks.sync(&self.dir.names);
    }

    /// A live sample while the history fill-in runs: its numbers show at
    /// once (the first frame never waits for the history query), and its
    /// point in the graphs waits in `pend_live` until the history is in,
    /// so the graphs stay in time order.
    fn peek_live(&mut self, p: &[u8]) {
        if let Ok(t) = self.dir.on_live(p) {
            // the clock and uptime go with the numbers
            self.last_t = t;
            self.have_data = true;
            self.cached_at = 0;
            if self.await_live {
                self.await_live = false;
                self.clear_conn_status();
            }
        }
        self.pend_live.clear();
        self.pend_live.extend_from_slice(p);
    }

    pub(super) fn on_live(&mut self, p: &[u8]) {
        if let Ok(t) = self.dir.on_live(p) {
            let gaps = missed(&self.info, self.last_t, t);
            // a daemon that samples more than once a second: the graphs
            // take one sample a second (the first), the numbers every one
            let again = t == self.last_t && self.info.num("interval").is_some_and(|i| i < 1.0);
            self.last_t = t;
            self.have_data = true;
            self.live_n += 1;
            self.cached_at = 0;
            if self.await_live {
                self.await_live = false;
                self.clear_conn_status();
            }
            if !again {
                for _ in 0..gaps {
                    self.push_derived(Derived::default());
                }
                self.tracks.push_gaps(gaps);
                self.push_hist();
                self.hist_fresh = (self.hist_fresh + gaps + 1).min(HIST);
                if let Some(lp) = self.late_prefill.as_mut() {
                    lp.live_since = (lp.live_since + gaps + 1).min(HIST);
                }
                if self.hist_upto.is_some() || self.hist_fresh >= HIST {
                    self.hist_upto = Some(sys::now());
                }
            }
        }
    }

    pub(super) fn push_hist(&mut self) {
        let look = |n: &str| self.dir.get(n);
        let d = self.derive(&look);
        self.push_derived(d);
        self.tracks.push_dir(&self.dir);
    }

    fn push_derived(&mut self, d: Derived) {
        self.h_cpu.push(d.cpu);
        for (h, g) in self.h_gpu.iter_mut().zip(d.gpu) {
            h.push(g);
        }
        self.h_watts.push(d.watts);
        self.h_ram.push(d.ram);
        self.h_rx.push(d.rx);
        self.h_tx.push(d.tx);
    }
}

/// How long the history fill-in after connecting may take before it is
/// given up (live samples' graph points are held meanwhile).
pub(super) const PREFILL_NS: u64 = 5_000_000_000;

pub(super) struct Prefill {
    since: Option<i64>,
    /// the host's info has arrived
    info: bool,
    /// the host's directory has arrived on this connection
    dir: bool,
    /// the query is sent; the next `R`/`C` is its answer
    sent: bool,
    /// wall-clock end passed to the history query
    end: i64,
    pub(super) at_ns: u64,
}

#[derive(Clone, Copy)]
pub(super) struct LatePrefill {
    full: bool,
    end: i64,
    /// Post-query live samples plotted since `timeout_prefill()`.
    live_since: usize,
}

/// After a switch, how long frames wait for the host's data before an
/// incomplete one ("connecting", "loading") is shown: a host that answers
/// sooner goes straight from the previous screen to its full one.
const SETTLE_NS: u64 = 100_000_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_local_seeds_instantaneous_gauges_for_frame_one_without_advancing_live_n() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.hosts.push(Host::new("local", "/nonexistent"));
        st.start_local();
        assert!(st.local.is_some());
        assert!(st.have_data, "Frame 1 must immediately render instantaneous gauges");
        assert_eq!(st.live_n, 0, "--dump must still wait for full delta samples");
        assert!(!st.dir.names.is_empty());
        assert!(st.dir.get("mem.total").is_some_and(|v| v > 0.0), "mem.total should be populated on sample 0");
        assert!(st.dir.get("mem.used").is_some(), "mem.used should be populated on sample 0");
        #[cfg(unix)]
        assert!(st.dir.get("load1").is_some(), "load1 should be populated on sample 0");
        let mut scr = Screen::default();
        scr.resize(120, 40);
        st.draw(&mut scr);
        let frame: String = scr.back.iter().map(|c| c.ch).collect();
        assert!(frame.contains("mem") && (frame.contains("GiB") || frame.contains("MiB") || frame.contains("G") || frame.contains("M")), "{frame}");
    }

    #[test]
    fn host_cache_enforces_max_cached_and_ttl_and_drops_zoom_buffers() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.cache_ttl = 60;
        let now = sys::now();

        // Save 64 distinct hosts: active HostCache slots must never exceed MAX_CACHED,
        // and zoom buffers (`tracks.z`) must be cleared before saving.
        for i in 0..64usize {
            st.loaded = Some(i);
            st.have_data = true;
            st.cached_at = now - (64 - i as i64).min(30);
            st.dir.set_all([("cpu", 10), ("c.0", 10)].into_iter());
            st.tracks.sync(&st.dir.names);
            for zv in &mut st.tracks.z {
                zv.resize(512, 42.0);
            }
            st.save_host();
            let active = st.cache.iter().filter(|c| c.is_some()).count();
            assert!(active <= MAX_CACHED, "active cache {active} exceeded MAX_CACHED={MAX_CACHED} at host {i}");
        }
        let active = st.cache.iter().filter(|c| c.is_some()).count();
        assert_eq!(active, MAX_CACHED);
        // The 10 most recently saved hosts (54..64) remain cached with zero zoom buffer capacity.
        for (i, slot) in st.cache.iter().enumerate().take(54) {
            assert!(slot.is_none(), "expected older host {i} evicted");
        }
        for (i, slot) in st.cache.iter().enumerate().take(64).skip(54) {
            let hc = slot.as_ref().expect("recent host retained");
            assert!(hc.tracks.z.iter().all(|v| v.capacity() == 0), "cached host {i} retained tracks.z");
        }

        // Expired entries (older than cache_ttl) are evicted eagerly on next save_host.
        st.cache[54].as_mut().unwrap().saved = now - st.cache_ttl - 10;
        st.loaded = Some(64);
        st.have_data = true;
        st.cached_at = now;
        st.dir.set_all([("cpu", 10)].into_iter());
        st.tracks.sync(&st.dir.names);
        st.save_host();
        assert!(st.cache[54].is_none(), "expired cache entry must be evicted");
        assert!(st.cache[64].is_some());
        assert_eq!(st.cache.iter().filter(|c| c.is_some()).count(), MAX_CACHED);
    }
}

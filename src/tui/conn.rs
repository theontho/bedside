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
        let saved = if self.cached_at != 0 { self.cached_at } else { sys::now() };
        // Only mark history complete via the full-ring fallback once `HIST`
        // contiguous post-gap live samples have replaced every older slot; an
        // interrupted/failed initial or gap prefill otherwise stays `None`.
        let hist_upto = self.hist_upto.or_else(|| (self.hist_fresh >= HIST).then_some(saved));
        self.cache[i] = Some(Box::new(HostCache {
            saved,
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

    pub(super) fn conn_lost(&mut self, why: &str) {
        self.conn = None;
        let wait = self.schedule_reconnect();
        self.set_conn_status(true, |_| format!("daemon connection {why}; reconnecting in {wait}s (r now)"));
    }

    /// A connection attempt failed.
    pub(super) fn connect_failed(&mut self, full: bool) {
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
        self.auth_err = None;
        self.version_err = None;
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        self.last_frame_ns = sys::mono_ns();
        self.local = None;
        self.hist_oldest = None;
        self.marks.clear();
        self.top_hist.clear();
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
        if !self.pv.want_procs && !self.pv.want_sensors {
            return;
        }
        let cpu_w = self
            .dir
            .get("p.pkg")
            .or_else(|| self.dir.get("p.apu.cpu"))
            .or_else(|| self.dir.get("p.cpu"))
            .or_else(|| self.dir.get("batt.w").filter(|&w| w < -0.05).map(|w| -w));
        let l = &mut **l;
        if self.pv.want_procs {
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
        self.prefill = Some(Prefill { since, info: false, dir: false, remaining: 0, primary_done: false, failed: false, end: 0, at_ns: sys::mono_ns() });
    }

    /// Number of history buckets needed to fill the widest primary graph on
    /// screen (2 braille dots per column, clamped to `[60, HIST]`). Falls back
    /// to `HIST` when the screen has not been sized yet.
    pub(super) fn prefill_primary_buckets(&self) -> usize {
        if self.scr_w == 0 { HIST } else { (self.scr_w * 2).clamp(60, HIST) }
    }

    /// Number of history buckets needed to fill per-core/cgroup sparklines.
    /// `core_entry` caps core sparklines at `<= 10` cells (20 dots) when core
    /// temps are shown (`t.c.*` is 5 cells = 10 dots), `<= 16` cells (32 dots)
    /// without temps, and `<= 22` cells (44 dots) in solo CPU mode.
    pub(super) fn prefill_spark_buckets(&self, spark: &[&str]) -> usize {
        if self.scr_w == 0 {
            return self.prefill_primary_buckets();
        }
        let solo_cpu = self.focus_panel == Some(btop::BOX_CPU);
        let has_core_temps = spark.iter().any(|n| n.starts_with("t.c."));
        let nc = spark.iter().filter(|n| n.starts_with("c.")).count();
        let want = if has_core_temps {
            if solo_cpu { 32 } else { 20 }
        } else if nc <= 3 {
            64
        } else if solo_cpu {
            44
        } else {
            32
        };
        want.min(self.prefill_primary_buckets())
    }

    /// Send the history query (or pipelined primary + sparkline queries) once
    /// info and directory are in.
    fn prefill_step(&mut self) {
        let Some(pf) = self.prefill.as_ref() else { return };
        if pf.remaining > 0 || !pf.info || !pf.dir || self.dir.names.is_empty() {
            return;
        }
        let since = pf.since;
        let now = sys::now();
        let iv = self.interval_s as i64;
        if let Some(s0) = since
            && now - s0 < iv
        {
            return self.end_prefill();
        }
        let (primary, spark) = self.live_prefill_series();
        if primary.is_empty() && spark.is_empty() {
            return self.end_prefill();
        }
        let primary_n = self.prefill_primary_buckets() as i64;
        let spark_n = self.prefill_spark_buckets(&spark) as i64;
        let mut primary_start = now - primary_n * iv;
        let mut spark_start = now - spark_n * iv;
        if let Some(s0) = since {
            primary_start = primary_start.max(s0);
            spark_start = spark_start.max(s0);
        }
        let mut b = Vec::new();
        let remaining: u8 = if spark.is_empty() || spark_start <= primary_start {
            let mut all = primary;
            all.extend_from_slice(&spark);
            proto::query_frame(&mut b, primary_start, now, iv as u32, &all);
            1
        } else if primary.is_empty() {
            proto::query_frame(&mut b, spark_start, now, iv as u32, &spark);
            1
        } else {
            // Pipeline primary (visible graph width) + sparklines (compact width)
            // in one write so there is zero extra RTT.
            proto::query_frame(&mut b, primary_start, now, iv as u32, &primary);
            proto::query_frame(&mut b, spark_start, now, iv as u32, &spark);
            2
        };
        if self.conn.as_mut().is_none_or(|c| c.send(&b).is_err()) {
            return self.fail_prefill_now();
        }
        if let Some(pf) = self.prefill.as_mut() {
            pf.remaining = remaining;
            pf.end = now;
        }
    }

    /// Fill any still-`MISSING` live values in `self.dir` from the latest
    /// populated bucket of each series in `f`.
    fn fill_missing_dir_from_history(&mut self, f: &proto::RFrame) {
        let nb = f.nb as usize;
        for sr in &f.series {
            let Some(&di) = self.dir.map.get(&sr.name) else { continue };
            if self.dir.vals[di] != MISSING {
                continue;
            }
            if let Some(v) = (0..nb).rev().find_map(|k| sr.avg(k)) {
                self.dir.vals[di] = (v * self.dir.scales[di] as f64).round() as i64;
                self.have_data = true;
            }
        }
    }

    /// Apply a decoded primary history prefill reply to the live rings. Returns
    /// `None` on decode failure, `Some(true)` when a full backfill replaced
    /// the rings with historical buckets, and `Some(false)` otherwise.
    fn apply_prefill_primary(&mut self, full: bool, payload: &[u8]) -> Option<bool> {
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
                return Some(false);
            }
        }
        for i in 0..f.nb as usize {
            let look = f.at(i);
            let d = self.derive(&look);
            self.push_derived(d);
        }
        self.tracks.push_result(&f, false);
        self.fill_missing_dir_from_history(&f);
        Some(full && has_any)
    }

    /// Apply a decoded sparkline history prefill reply to matching `tracks`.
    fn apply_prefill_spark(&mut self, clear_tracks: bool, payload: &[u8]) -> Option<()> {
        let Ok(f) = proto::decode_history(payload) else {
            return None;
        };
        self.tracks.push_result(&f, clear_tracks);
        self.fill_missing_dir_from_history(&f);
        Some(())
    }

    /// Apply a late full prefill reply that arrived after `timeout_prefill()`,
    /// preserving any newer live samples already plotted since the timeout.
    fn apply_late_prefill(&mut self, mut lp: LatePrefill, payload: &[u8]) {
        lp.remaining = lp.remaining.saturating_sub(1);
        if !lp.primary_done {
            lp.primary_done = true;
            if lp.full && self.hist_upto.is_none() {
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
                match self.apply_prefill_primary(true, payload) {
                    Some(true) => {
                        if let Some((cpu, gpu, watts, ram, rx, tx, tracks)) = saved {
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
                        }
                    }
                    Some(false) => {}
                    None => lp.failed = true,
                }
            }
        } else if lp.full && !lp.failed && self.hist_upto.is_none() {
            if let Ok(f) = proto::decode_history(payload) {
                let nb = f.nb as usize;
                for sr in &f.series {
                    let Some(ti) = self.tracks.find(&sr.name) else { continue };
                    let h = &mut self.tracks.hist[ti];
                    let k = lp.live_since.min(h.len());
                    let saved = (k > 0).then(|| h.tail(k));
                    h.clear();
                    for i in 0..nb {
                        h.push(sr.avg(i));
                    }
                    if let Some(vals) = saved {
                        for v in vals {
                            h.push_f32(v);
                        }
                    }
                }
                self.fill_missing_dir_from_history(&f);
            } else {
                lp.failed = true;
            }
        }
        if lp.remaining > 0 {
            self.late_prefill = Some(lp);
        } else if lp.full && !lp.failed && self.hist_upto.is_none() {
            self.hist_upto = Some(sys::now());
        }
    }

    /// One history query answer arrived during active prefill.
    fn prefill_answer(&mut self, payload: &[u8]) {
        let Some((full, primary_done, end)) = self.prefill.as_ref().map(|pf| (pf.since.is_none(), pf.primary_done, pf.end)) else {
            return;
        };
        let ok = if !primary_done {
            self.apply_prefill_primary(full, payload).is_some()
        } else {
            // Secondary sparkline reply covers only the newest spark horizon:
            // clear matched spark tracks so time aligns cleanly on both full
            // backfills and long cached-host gaps.
            self.apply_prefill_spark(true, payload).is_some()
        };
        let done = if let Some(pf) = self.prefill.as_mut() {
            pf.primary_done = true;
            pf.remaining = pf.remaining.saturating_sub(1);
            if !ok {
                pf.failed = true;
            }
            (pf.remaining == 0, pf.failed)
        } else {
            (true, !ok)
        };
        if !ok {
            self.hist_upto = None;
            self.hist_fresh = 0;
        }
        if done.0 {
            if !done.1 {
                self.hist_upto = Some(end);
            }
            self.end_prefill();
        }
    }

    /// A daemon `ERR` arrived for one in-flight prefill query. Keep consuming
    /// any remaining pipelined reply so it never leaks into zoom state.
    fn prefill_err(&mut self) {
        self.hist_upto = None;
        self.hist_fresh = 0;
        let done = if let Some(pf) = self.prefill.as_mut() {
            pf.primary_done = true;
            pf.failed = true;
            pf.remaining = pf.remaining.saturating_sub(1);
            pf.remaining == 0
        } else {
            true
        };
        if done {
            self.end_prefill();
        }
    }

    /// Abort prefill immediately (send error or timeout): mark the live rings
    /// incomplete so an unfilled gap or missing backfill is repaired on the
    /// next visit rather than masked by subsequent live ticks.
    fn fail_prefill_now(&mut self) {
        self.hist_upto = None;
        self.hist_fresh = 0;
        self.end_prefill();
    }

    /// Timed out waiting for the history fill-in: let live ticks plot at once,
    /// and remember in-flight queries so their late answers do not clobber zoom.
    pub(super) fn timeout_prefill(&mut self) {
        if let Some(pf) = self.prefill.as_ref()
            && pf.remaining > 0
        {
            self.late_prefill =
                Some(LatePrefill { full: pf.since.is_none(), remaining: pf.remaining, primary_done: pf.primary_done, failed: pf.failed, live_since: 0 });
        }
        self.fail_prefill_now();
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
                resp::COMPACT if self.prefill.as_ref().is_some_and(|pf| pf.remaining > 0) => self.prefill_answer(&p),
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
                resp::ERR if self.prefill.as_ref().is_some_and(|pf| pf.remaining > 0) => self.prefill_err(),
                resp::ERR if self.late_prefill.is_some() => {
                    if let Some(mut lp) = self.late_prefill.take() {
                        lp.primary_done = true;
                        lp.failed = true;
                        lp.remaining = lp.remaining.saturating_sub(1);
                        if lp.remaining > 0 {
                            self.late_prefill = Some(lp);
                        }
                    }
                }
                resp::ERR if self.z_out > 0 => self.zoom_answered(),
                proto::resp::PROCS => self.pv.on_procs(&p),
                proto::resp::SENSORS => self.pv.on_sensors(&p),
                proto::resp::CHANGES => self.on_changes(&p),
                proto::resp::MARKS => self.marks = proto::marks::parse(&p).map(|m| m.marks).unwrap_or_default(),
                proto::resp::TOP_PROCS => self.top_hist = proto::top_procs::parse(&p).map(|h| h.snapshots).unwrap_or_default(),
                _ => {}
            }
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
    /// in-flight prefill queries remaining (0 before sent, 1 or 2 after sent)
    remaining: u8,
    /// true once the first (primary) prefill reply has been processed
    primary_done: bool,
    /// true if any prefill reply returned `ERR` or failed to decode
    failed: bool,
    /// wall-clock end passed to the history query
    end: i64,
    pub(super) at_ns: u64,
}

#[derive(Clone, Copy)]
pub(super) struct LatePrefill {
    full: bool,
    /// in-flight timed-out prefill replies still expected on the wire
    remaining: u8,
    primary_done: bool,
    failed: bool,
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

    fn live_payload(t_secs: i64, cpu_tenths: i32) -> Vec<u8> {
        let mut frame = Vec::new();
        proto::live_frame(&mut frame, t_secs * 1000, [cpu_tenths].into_iter());
        frame[5..].to_vec()
    }

    #[test]
    fn peek_live_updates_numbers_without_pushing_graphs_and_on_live_handles_gaps_and_subsec() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.dir.set_all([("cpu", 10)].into_iter());
        st.tracks.sync(&st.dir.names);
        st.info.set(b"interval=0.5\n");
        st.await_live = true;
        st.set_conn_status(false, |_| "reconnecting".into());

        // peek_live updates last_t/have_data and buffers pend_live, but leaves h_cpu empty.
        let p0 = live_payload(1000, 250);
        st.peek_live(&p0);
        assert_eq!(st.last_t, 1000);
        assert!(st.have_data);
        assert!(!st.await_live);
        assert_eq!(st.pend_live, p0);
        assert_eq!(st.h_cpu.len(), 0);

        // First on_live at t=1001 pushes one point (25.0%).
        let p1 = live_payload(1001, 250);
        st.on_live(&p1);
        assert_eq!(st.h_cpu.len(), 1);
        assert_eq!(st.h_cpu.at(1, 0), Some(25.0));

        // Second sample in the same second on a sub-second daemon updates dir without double-plotting.
        let p1b = live_payload(1001, 500);
        st.on_live(&p1b);
        assert_eq!(st.h_cpu.len(), 1);
        assert_eq!(st.dir.get("cpu"), Some(50.0));

        // Jump +5 s -> inserts gap NaNs before plotting the new point, and tracks late_prefill.live_since.
        st.late_prefill = Some(LatePrefill { full: true, remaining: 1, primary_done: false, failed: false, live_since: 1 });
        let p2 = live_payload(1006, 750);
        st.on_live(&p2);
        let lp = st.late_prefill.unwrap();
        assert!(lp.live_since > 2, "expected gap + point counted in live_since, got {}", lp.live_since);
        assert!(st.h_cpu.len() > 2);
        assert_eq!(st.h_cpu.at(st.h_cpu.len(), st.h_cpu.len() - 1), Some(75.0));
    }

    type DecodedQuery = (i64, i64, u32, Vec<String>);

    fn recv_next_query(peer: &mut Conn) -> Option<DecodedQuery> {
        let mut p = Vec::new();
        loop {
            if let Ok(Some(ty)) = peer.poll_frame_into(&mut p) {
                if ty == proto::req::QUERY {
                    let q = proto::decode_query(&p).ok()?;
                    let names = q.names.into_iter().map(|n| String::from_utf8_lossy(n).into_owned()).collect();
                    return Some((q.start, q.stop, q.step, names));
                }
                continue;
            }
            match peer.fill(proto::ms(50)) {
                Ok(Fill::Ready) => continue,
                _ => return None,
            }
        }
    }

    fn send_compact(st: &mut State, peer: &mut Conn, q: &DecodedQuery, val: i64) {
        let refs: Vec<&str> = q.3.iter().map(String::as_str).collect();
        let mut res = proto::QueryResult::new(&refs, q.0, q.1, q.2, "raw");
        for sr in &mut res.series {
            sr.scale = 10;
            for agg in &mut sr.aggs {
                agg.add_raw(val);
            }
        }
        let mut w = Vec::new();
        proto::history_frame(&mut w, &res, None).unwrap();
        peer.send(&w).unwrap();
        assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        st.drain_frames();
    }

    fn send_multi_greeting(st: &mut State, peer: &mut Conn, t_s: i64, live_val: i32) {
        let mut names = vec!["cpu".to_string(), "mem.used".into(), "mem.total".into(), "d.nvme0n1.u".into(), "cg.svc.cpu".into(), "cg.svc.mem".into()];
        for i in 0..8 {
            names.push(format!("c.{i}"));
            names.push(format!("t.c.{i}"));
        }
        let mut w = Vec::new();
        let at = proto::begin(&mut w, resp::INFO);
        w.extend_from_slice(b"host=srv\nos=linux\ninterval=1\n");
        proto::end(&mut w, at);
        let at = proto::begin(&mut w, resp::DIRECTORY);
        w.extend_from_slice(&1u32.to_le_bytes());
        w.extend_from_slice(&(names.len() as u16).to_le_bytes());
        for n in &names {
            proto::str16(&mut w, n);
            w.extend_from_slice(&10u32.to_le_bytes());
        }
        proto::end(&mut w, at);
        proto::live_frame(&mut w, t_s * 1000, std::iter::repeat_n(live_val, names.len()));
        peer.send(&w).unwrap();
        assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        st.drain_frames();
    }

    #[test]
    fn split_live_prefill_uses_visible_and_sparkline_horizons_and_handles_timeout_and_err() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.hosts.push(Host { name: "srv".into(), addr: String::new(), ..Default::default() });
        st.scr_w = 120;
        let now = sys::now();

        // 1. Fresh connect sends two pipelined queries: primary (240s) + spark (20s).
        let (client, server) = LocalStream::pair().unwrap();
        let mut peer = Conn::new(proto::Stream::Local(server));
        st.connected(Conn::new(proto::Stream::Local(client)), false);
        st.start_prefill(None);
        send_multi_greeting(&mut st, &mut peer, now, 550);

        let q1 = recv_next_query(&mut peer).expect("primary query");
        let q2 = recv_next_query(&mut peer).expect("sparkline query");
        assert!(recv_next_query(&mut peer).is_none(), "only 2 queries expected");

        assert_eq!(q1.1 - q1.0, 240);
        assert!(q1.3.iter().any(|n| n == "cpu") && q1.3.iter().any(|n| n == "d.nvme0n1.u"));
        assert!(!q1.3.iter().any(|n| n == "p.ane"), "absent FIXED omitted");
        assert!(!q1.3.iter().any(|n| n == "c.0") && !q1.3.iter().any(|n| n == "t.c.0"));
        assert!(!q1.3.iter().any(|n| n == "cg.svc.cpu"));

        assert_eq!(q2.1 - q2.0, 20);
        assert!(q2.3.iter().any(|n| n == "c.0") && q2.3.iter().any(|n| n == "t.c.7"));
        assert!(!q2.3.iter().any(|n| n == "cpu"));

        // Q1 reply populates primary rings; prefill waits for Q2 before setting hist_upto.
        send_compact(&mut st, &mut peer, &q1, 200);
        assert!(st.prefill.is_some());
        assert!(st.hist_upto.is_none());
        assert_eq!(st.h_cpu.len(), 240);

        // Q2 reply finishes prefill, populates spark tracks, and applies held pend_live.
        send_compact(&mut st, &mut peer, &q2, 300);
        assert!(st.prefill.is_none());
        assert!(st.hist_upto.is_some());
        assert_eq!(st.h_cpu.len(), 241);
        assert_eq!(st.h_cpu.at(241, 240), Some(55.0));
        let c0 = &st.tracks.hist[st.tracks.find("c.0").unwrap()];
        assert_eq!(c0.len(), 21);
        assert_eq!(c0.at(21, 0), Some(30.0));
        assert_eq!(c0.at(21, 20), Some(55.0));

        // 2. Short cached-host gap (< 20s) collapses into a single combined query.
        let (client, server) = LocalStream::pair().unwrap();
        let mut peer = Conn::new(proto::Stream::Local(server));
        st.connected(Conn::new(proto::Stream::Local(client)), false);
        st.start_prefill(Some(now - 8));
        send_multi_greeting(&mut st, &mut peer, now, 600);
        let q_gap = recv_next_query(&mut peer).expect("single combined gap query");
        assert!(recv_next_query(&mut peer).is_none(), "short gap should use 1 query");
        assert!(q_gap.3.iter().any(|n| n == "cpu") && q_gap.3.iter().any(|n| n == "c.0"));
        send_compact(&mut st, &mut peer, &q_gap, 400);
        assert!(st.prefill.is_none() && st.hist_upto.is_some());

        // 3. ERR on Q1 keeps consuming Q2 so Q2 never leaks into zoom.
        let (client, server) = LocalStream::pair().unwrap();
        let mut peer = Conn::new(proto::Stream::Local(server));
        st.connected(Conn::new(proto::Stream::Local(client)), false);
        st.start_prefill(None);
        send_multi_greeting(&mut st, &mut peer, now, 500);
        let _q1 = recv_next_query(&mut peer).unwrap();
        let q2 = recv_next_query(&mut peer).unwrap();
        let mut err_f = Vec::new();
        let at = proto::begin(&mut err_f, resp::ERR);
        err_f.extend_from_slice(b"Busy");
        proto::end(&mut err_f, at);
        peer.send(&err_f).unwrap();
        assert!(matches!(st.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        st.drain_frames();
        assert!(st.prefill.is_some(), "must still wait for pipelined Q2");
        send_compact(&mut st, &mut peer, &q2, 300);
        assert!(st.prefill.is_none());
        assert!(st.hist_upto.is_none(), "Q1 ERR leaves backfill incomplete");
        assert_eq!(st.z.n, 0, "Q2 must not leak into zoom");

        // 4. Timeout while both Q1 and Q2 are in flight: both late replies rescue
        // live history without clobbering a subsequent zoom query.
        let (client, server) = LocalStream::pair().unwrap();
        let mut peer = Conn::new(proto::Stream::Local(server));
        st.connected(Conn::new(proto::Stream::Local(client)), false);
        st.start_prefill(None);
        send_multi_greeting(&mut st, &mut peer, now, 220);
        let q1 = recv_next_query(&mut peer).unwrap();
        let q2 = recv_next_query(&mut peer).unwrap();
        st.timeout_prefill();
        assert!(st.late_prefill.is_some());
        st.mode = Mode::H1;
        st.refresh_zoom(100);
        let qz = recv_next_query(&mut peer).expect("zoom query");
        send_compact(&mut st, &mut peer, &q1, 150);
        assert_eq!(st.z.n, 0);
        assert!(st.late_prefill.is_some(), "still expecting late Q2");
        send_compact(&mut st, &mut peer, &q2, 250);
        assert_eq!(st.z.n, 0);
        assert!(st.late_prefill.is_none());
        assert!(st.hist_upto.is_some());
        let c0 = &st.tracks.hist[st.tracks.find("c.0").unwrap()];
        assert_eq!(c0.at(c0.len(), 0), Some(25.0));
        send_compact(&mut st, &mut peer, &qz, 700);
        assert!(st.z.n > 0);
    }
}

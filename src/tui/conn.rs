//! Connecting to a host, the per-host cache, reconnection, the history
//! fill-in after connecting and the frames that arrive; local sampling.

use super::*;

pub(super) struct Local {
    reg: Registry,
    col: Collector,
    sample: Sample,
    procs: crate::procs::Scanner,
    /// CPU package power since the last process scan (energy split)
    procs_w: crate::procs::PowerMean,
}

/// State of a host switched away from, restored on return within the TTL.
pub(super) struct HostCache {
    saved: i64,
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
    /// Move the loaded host's state (directory, values, info, histories)
    /// into the cache, leaving the state empty.
    fn save_host(&mut self) {
        let Some(i) = self.loaded.take() else { return };
        if i >= MAX_CACHED || self.dir.names.is_empty() {
            return;
        }
        self.cache[i] = Some(Box::new(HostCache {
            saved: sys::now(),
            last_t: self.last_t,
            interval_s: self.interval_s,
            dir: std::mem::take(&mut self.dir),
            info: self.info.clone(),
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
    /// returns when it was saved (the start of the gap to prefill).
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
    /// Nothing of the previous host stays on screen. Returns the restored
    /// snapshot's time, if any.
    pub(super) fn switch_state(&mut self) -> Option<i64> {
        let same_host = self.loaded == Some(self.host_i);
        let shown = self.info.get("host").is_some().then(|| self.box_opts(self.has_power()));
        self.save_host();
        self.ports.reset();
        self.pv.reset();
        let since = self.restore_host(self.host_i);
        self.cached_at = since.unwrap_or(0);
        if since.is_none() {
            self.h_cpu.clear();
            self.h_gpu.iter_mut().for_each(Hist::clear);
            self.h_watts.clear();
            self.h_rx.clear();
            self.h_tx.clear();
            self.h_ram.clear();
            self.tracks.clear();
            // a fresh directory comes with the subscription
            self.dir.clear();
            self.info.set(b"");
            self.last_t = 0;
        }
        self.loaded = Some(self.host_i);
        self.z_dirty = true;
        self.have_data = since.is_some();
        self.connect_ns = sys::mono_ns();
        if since.is_none() {
            self.layout_hint = shown.or(self.layout_hint);
        }
        self.settle_until_ns = if since.is_none() { self.connect_ns + SETTLE_NS } else { 0 };
        self.slow_painted = false;
        if same_host {
            // Preserve active transient notices across automatic same-host retries.
            self.clear_conn_status();
        } else {
            self.clear_all_status();
        }
        since
    }

    /// Arm the next reconnection attempt; returns the wait in seconds.
    fn schedule_reconnect(&mut self) -> u64 {
        self.backoff_ms = if self.backoff_ms == 0 { 1000 } else { (self.backoff_ms * 2).min(10_000) };
        self.reconnect_at_ns = sys::mono_ns() + self.backoff_ms * 1_000_000;
        self.backoff_ms / 1000
    }

    pub(super) fn conn_lost(&mut self, why: &str) {
        self.conn = None;
        let wait = self.schedule_reconnect();
        self.set_conn_status(true, format_args!("daemon connection {why}; reconnecting in {wait}s (r now)"));
    }

    /// A connection attempt failed.
    pub(super) fn connect_failed(&mut self) {
        let wait = self.schedule_reconnect();
        let urgent = self.backoff_ms == 1000;
        let h = self.hosts[self.host_i].clone();
        if self.host_i == 0 {
            self.start_local();
            let addr = if self.privacy >= 1 { "this host" } else { &h.addr };
            self.set_conn_status(urgent, format_args!("no daemon on {addr}: sampling locally, retrying in {wait}s"));
        } else if self.privacy >= 1 {
            let name = self.host_name().into_owned();
            self.set_conn_status(urgent, format_args!("cannot connect to {name}; retrying in {wait}s (r now)"));
        } else {
            self.set_conn_status(urgent, format_args!("cannot connect to {} ({}); retrying in {wait}s (r now)", h.name, h.addr));
            if !self.have_data {
                self.info.set(b"");
                self.dir.clear();
            }
        }
    }

    /// The daemon refused to authenticate us: no automatic retries (they
    /// would only run into its rate limit); `r` tries again.
    fn auth_failed(&mut self, why: String) {
        self.conn = None;
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        let name = self.host_name().into_owned();
        self.set_conn_status(true, format_args!("auth failed for {name}: {why} (r retries)"));
        if !self.have_data {
            self.info.set(b"");
            self.dir.clear();
        }
        self.auth_err = Some(why);
    }

    /// The daemon speaks another protocol version: no automatic retries
    /// (it will not change by itself); `r` tries again.
    fn wrong_version(&mut self, e: &ConnError) {
        self.conn = None;
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        let name = self.host_name().into_owned();
        self.set_conn_status(true, format_args!("{name}: {e} (r retries)"));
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
        !self.conn_status.is_empty() && self.loaded == Some(self.host_i)
    }

    /// Subscribe on a fresh connection.
    fn connected(&mut self, mut cn: Conn, retry: bool) {
        self.auth_err = None;
        self.version_err = None;
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        self.last_frame_ns = sys::mono_ns();
        self.local = None;
        self.hist_oldest = None;
        self.hist_asked = false;
        let mut b = Vec::with_capacity(16);
        proto::empty_frame(&mut b, proto::req::INFO);
        proto::empty_frame(&mut b, proto::req::SUBSCRIBE);
        let _ = cn.send(&b);
        self.conn = Some(cn);
        self.clear_all_status();
        self.await_live = retry;
        if retry {
            let host = self.host_name().into_owned();
            self.set_conn_status(true, format_args!("reconnected; waiting for data from {host}…"));
        }
        self.pend_live.clear();
    }

    /// Without a terminal (dump, tests): the whole connect sequence.
    pub(super) fn connect_host(&mut self) {
        self.conn = None;
        let retry = self.is_retry();
        let since = self.switch_state();
        let (addr, token) = (self.hosts[self.host_i].addr.clone(), self.hosts[self.host_i].token.clone());
        self.auth_err = None;
        self.version_err = None;
        match crate::auth::open(&addr, &token, 3000) {
            Ok(cn) => {
                self.connected(cn, retry);
                self.start_prefill(since);
                // without a terminal nothing else runs meanwhile: wait for it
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
                self.end_prefill();
            }
            Err(ConnError::Auth(why)) => self.auth_failed(proto::why(&why)),
            Err(e @ ConnError::Version { .. }) => self.wrong_version(&e),
            Err(_) => self.connect_failed(),
        }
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
        self.last_t = l.sample.t;
        self.live_n += 1;
        self.push_hist();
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
        let cpu_w = self.dir.get("p.pkg").or_else(|| self.dir.get("p.apu.cpu"));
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
        self.prefill = Some(Prefill { since, sent: false, info: false, at_ns: sys::mono_ns() });
    }

    /// Send the history query once info and directory are in.
    fn prefill_step(&mut self) {
        let Some(pf) = self.prefill.as_ref() else { return };
        if pf.sent || !pf.info || self.dir.names.is_empty() {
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
            return self.end_prefill();
        }
        if let Some(pf) = self.prefill.as_mut() {
            pf.sent = true;
        }
    }

    /// The history query's answer.
    fn prefill_answer(&mut self, payload: &[u8]) {
        if let Ok(f) = proto::decode_history(payload) {
            for i in 0..f.nb as usize {
                let look = f.at(i);
                let d = self.derive(&look);
                self.push_derived(d);
                self.tracks.push(&look);
            }
            for di in 0..self.dir.names.len() {
                if self.dir.vals[di] != MISSING {
                    continue;
                }
                let Some(sr) = f.find(&self.dir.names[di]) else { continue };
                if let Some(v) = (0..f.nb as usize).rev().find_map(|k| sr.avg(k)) {
                    self.dir.vals[di] = (v * self.dir.scales[di] as f64).round() as i64;
                    self.have_data = true;
                }
            }
        }
        self.end_prefill();
    }

    /// Done (or given up): the held live sample follows the history.
    pub(super) fn end_prefill(&mut self) {
        self.prefill = None;
        self.apply_pend_live();
    }

    pub(super) fn drain_frames(&mut self) -> bool {
        let mut p = std::mem::take(&mut self.frame_buf);
        let mut now = false;
        while let Some(cn) = self.conn.as_mut() {
            let Ok(Some(ty)) = cn.poll_frame_into(&mut p) else { break };
            now |= ty != resp::LIVE || !self.have_data;
            match ty {
                resp::DIRECTORY => {
                    self.on_directory(&p);
                    self.prefill_step();
                }
                resp::LIVE if self.prefill.is_some() => self.peek_live(&p),
                resp::LIVE => self.on_live(&p),
                resp::INFO => {
                    self.info.set(&p);
                    if let Some(pf) = self.prefill.as_mut() {
                        pf.info = true;
                        self.interval_s = self.info.num("interval").unwrap_or(1.0).clamp(1.0, 3600.0) as u32;
                        self.prefill_step();
                    }
                }
                resp::COMPACT if self.prefill.as_ref().is_some_and(|pf| pf.sent) => self.prefill_answer(&p),
                resp::COMPACT => self.on_result(&p),
                resp::LISTENING => self.ports.on_ports(&p),
                // `t` that the daemon could not answer (no socket table)
                resp::ERR if self.ports.pending && (p == b"Sys" || p == b"UnknownRequest") => self.ports.on_error(&p),
                // the history query failed: go on without it
                resp::ERR if self.prefill.as_ref().is_some_and(|pf| pf.sent) => self.end_prefill(),
                proto::resp::PROCS => self.pv.on_procs(&p),
                proto::resp::SENSORS => self.pv.on_sensors(&p),
                proto::resp::CHANGES => self.on_changes(&p),
                _ => {}
            }
        }
        self.frame_buf = p;
        now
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
                self.push_hist();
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

impl App<'_> {
    /// (Re)connect the current host. The connection is opened on a thread
    /// and the loop goes on (keys, drawing): a cached host shows at once,
    /// and holding Tab never waits for the network. `finish_connect` takes
    /// the connection when the thread is done.
    pub(super) fn connect_host(&mut self) {
        if !self.st.tty {
            return self.st.connect_host();
        }
        self.st.conn = None;
        self.st.prefill = None;
        let retry = self.st.is_retry();
        let since = self.st.switch_state();
        self.st.connecting = true;
        let (addr, token) = (self.st.hosts[self.st.host_i].addr.clone(), self.st.hosts[self.st.host_i].token.clone());
        self.st.auth_err = None;
        self.st.version_err = None;
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = self.wake.as_ref().and_then(|w| w.try_clone().ok());
        std::thread::spawn(move || {
            // after a newer switch nobody listens: the connection is dropped
            if tx.send(crate::auth::open(&addr, &token, 3000)).is_ok()
                && let Some(mut w) = wake
            {
                let _ = io::Write::write(&mut w, b"c");
            }
        });
        self.opening = Some(Opening { host_i: self.st.host_i, retry, since, rx });
    }

    /// Take the connection the thread opened, if it is done. True when it was.
    pub(super) fn finish_connect(&mut self) -> bool {
        let Some(op) = self.opening.as_ref() else { return false };
        let res = match op.rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(ConnError::Closed),
        };
        let Some(op) = self.opening.take() else { return false };
        if op.host_i != self.st.host_i {
            return false;
        }
        self.st.connecting = false;
        match res {
            Ok(cn) => {
                self.st.connected(cn, op.retry);
                self.st.start_prefill(op.since);
            }
            Err(ConnError::Auth(why)) => self.st.auth_failed(proto::why(&why)),
            Err(e @ ConnError::Version { .. }) => self.st.wrong_version(&e),
            Err(_) => self.st.connect_failed(),
        }
        true
    }
}

/// How long the history fill-in after connecting may take before it is
/// given up (live samples' graph points are held meanwhile).
pub(super) const PREFILL_NS: u64 = 5_000_000_000;

pub(super) struct Prefill {
    since: Option<i64>,
    /// the host's info has arrived
    info: bool,
    /// the query is sent; the next `R`/`C` is its answer
    sent: bool,
    pub(super) at_ns: u64,
}

/// After a switch, how long frames wait for the host's data before an
/// incomplete one ("connecting", "loading") is shown: a host that answers
/// sooner goes straight from the previous screen to its full one.
const SETTLE_NS: u64 = 100_000_000;

use super::*;

impl<'a> Daemon<'a> {
    pub fn run(&mut self, on_ready: impl FnOnce()) -> io::Result<()> {
        let now = sys::now();
        self.db.recover(&mut self.reg, now)?;
        // retention and budgets as configured now, not only from the next seal
        self.db.retention(now);
        match listen_local(&self.cfg.socket) {
            Ok(l) => {
                self.listeners.push(Listener::Local(l));
                self.socket_path = self.cfg.socket.clone();
            }
            Err(e) => {
                // without it no local command reaches this daemon: say so by
                // failing, not by running unreachable
                elog!("cannot listen on {}: {e}", self.cfg.socket);
                return Err(e);
            }
        }
        // without the net feature config::apply has emptied the list
        for addr in &self.cfg.listen {
            match listen_tcp(addr) {
                Ok(l) => self.listeners.push(Listener::Tcp(l)),
                Err(e) => {
                    elog!("cannot listen on {addr}: {e}; retrying every 30 s");
                    self.pending_listen.push(addr.clone());
                }
            }
        }
        self.last_listen_try_ns = sys::mono_ns();
        // prime rate counters
        self.sample.reset(self.reg.count(), now);
        self.col.sample(&mut self.reg, &mut self.sample);
        // Seed after WAL recovery and initial collector registration so
        // unsealed current-hour battery discharge samples are included.
        self.seed_power_est();
        if !self.cfg.custom_dir.as_os_str().is_empty() {
            let max_age = std::time::Duration::from_secs(self.cfg.custom_max_age.unsigned_abs());
            self.custom = crate::custom::Custom::start(self.cfg.custom_dir.clone(), max_age);
        }
        if self.cfg.cgroups.enabled() {
            #[cfg(target_os = "linux")]
            {
                let mut cg = crate::collect::cgroup_series::CgroupSeries::new(self.cfg.cgroups.clone());
                cg.sample(&mut self.reg, &mut self.sample, sys::mono_ns());
                self.cgroups = Some(cg);
            }
            #[cfg(not(target_os = "linux"))]
            {
                elog!("[cgroups] is Linux-only, ignored on this OS");
            }
        }
        self.build_info();
        self.last_info_ns = sys::mono_ns();
        self.mark_start(now);
        on_ready();
        let iv = sample_period_ns(self.cfg);
        let mut next_ns = sys::now_ns().div_euclid(iv) * iv + iv;
        let mut pfds: Vec<crate::sys::PollFd> = Vec::new();
        while !stopping() {
            sys::log_tend();
            if RELOAD.swap(false, Ordering::AcqRel) {
                match self.reload() {
                    Ok(m) => elog!("{m}"),
                    Err(e) => elog!("reload failed, settings unchanged: {e}"),
                }
            }
            let wait_ns = next_ns - sys::now_ns();
            if wait_ns > iv {
                // the clock was set back: sample from now on rather than
                // waiting for the old time to come round (Db::append then
                // seals and reopens the earlier hour)
                next_ns = sys::now_ns().div_euclid(iv) * iv + iv;
                continue;
            }
            if wait_ns <= 0 {
                let t = next_ns.div_euclid(1_000_000_000) as i64;
                self.sample_ms = (next_ns.rem_euclid(1_000_000_000) / 1_000_000) as u16;
                if let Err(e) = self.tick(t) {
                    elog!("storing a sample failed: {e}");
                }
                next_ns += iv;
                let behind = sys::now_ns() - next_ns;
                if behind > 0 {
                    next_ns += behind.div_euclid(iv) * iv + iv;
                }
                continue;
            }
            self.resume_out_paused();
            let (total_out, tcp_out, local_out) = self.pending_totals();
            pfds.clear();
            pfds.extend(self.listeners.iter().map(|l| crate::sys::PollFd { fd: l.fd(), events: crate::sys::POLLIN, revents: 0 }));
            pfds.extend(self.clients.iter().map(|c| crate::sys::PollFd {
                // Skip polling clients paused on global budget with no pending
                // output so peer POLLHUP/disconnect cannot spin poll() while
                // events == 0; resume_out_paused() wakes them once headroom returns.
                fd: if c.out_paused && c.pending() == 0 { -1 } else { c.stream.as_raw_fd() },
                // over the per-client or global output cap: only write until
                // output drains; after EOF there is nothing more to read, and
                // while requests are held back nothing is
                events: if c.output_blocked()
                    || c.out_paused
                    || c.eof
                    || c.held_ns != 0
                    || (c.pending() >= SMALL_OUT_RESERVE && conn::global_out_full(c, total_out, tcp_out, local_out))
                {
                    0
                } else {
                    crate::sys::POLLIN
                } | if c.pending() > 0 { crate::sys::POLLOUT } else { 0 },
                revents: 0,
            }));
            pfds.extend(self.refusals.iter().chain(&self.diagnostic).map(|c| crate::sys::PollFd {
                fd: c.stream.as_raw_fd(),
                events: if c.output_blocked() || c.eof || c.held_ns != 0 { 0 } else { crate::sys::POLLIN }
                    | if c.pending() > 0 { crate::sys::POLLOUT } else { 0 },
                revents: 0,
            }));
            let now_ns = sys::mono_ns();
            let awake_ns = sys::awake_ns();
            let held = self.held_ms(now_ns);
            let ms = self.poll_timeout_ms(wait_ns, now_ns, awake_ns, held);
            let n = sys::poll(&mut pfds, ms);
            let now = sys::mono_ns();
            let end = self.listeners.len() + self.clients.len();
            let (refusals, diagnostic) = pfds[end..].split_at(self.refusals.len());
            self.drain_refusals(refusals, now);
            if let Some(p) = diagnostic.first() {
                self.serve_diagnostic(p.revents, now);
            }
            sweep_idle(&mut self.clients, now);
            if n <= 0 && held.is_none() {
                self.retain_clients();
                continue;
            }
            let nl = self.listeners.len();
            // clients first: accepting may evict one and reorder the list
            self.serve_clients(&pfds[nl..end], now_ns.saturating_add(wait_ns as u64));
            for (i, p) in pfds[..nl].iter().enumerate() {
                if p.revents & crate::sys::POLLIN != 0 {
                    self.accept(i);
                }
            }
        }
        self.db.sync();
        self.marks.sync();
        Ok(())
    }

    /// Compute the `poll(2)` timeout in milliseconds from the time remaining
    /// until the next sampling tick (`wait_ns`) and every active client,
    /// refusal, and diagnostic deadline.
    ///
    /// On Unix, `SIGTERM`/`SIGINT`/`SIGHUP` interrupt `poll(2)` immediately
    /// with `EINTR`, so we do not impose an artificial 1,000 ms wake-up cap
    /// when no timer is due sooner. On Windows, console/service stop events
    /// set `STOP` asynchronously without waking `WSAPoll`, so the 1,000 ms cap
    /// is kept there.
    pub(super) fn poll_timeout_ms(&self, wait_ns: i128, now_ns: u64, awake_ns: u64, held: Option<i32>) -> i32 {
        let mut ms = (wait_ns.max(0) / 1_000_000 + 1).min(i128::from(i32::MAX)) as i32;
        #[cfg(windows)]
        {
            ms = ms.min(1000);
        }
        if let Some(h) = held {
            ms = ms.min(h);
        }
        let mut clamp_deadline = |deadline_ns: u64, base_ns: u64| {
            let rem = if deadline_ns <= base_ns { 0 } else { ((deadline_ns - base_ns) / 1_000_000 + 1).min(i32::MAX as u64) as i32 };
            ms = ms.min(rem);
        };
        for c in &self.clients {
            if c.dead {
                continue;
            }
            if c.pending() > 0 {
                let since = c.stalled_since.unwrap_or(awake_ns);
                clamp_deadline(since.saturating_add(conn::IDLE_NS), awake_ns);
            }
            if !c.subscribed && !c.out_paused {
                clamp_deadline(c.active_ns.saturating_add(conn::IDLE_NS), now_ns);
            }
            if c.gate != conn::Gate::Open {
                clamp_deadline(c.born_ns.saturating_add(conn::AUTH_DEADLINE_NS), now_ns);
            }
            if c.closing {
                clamp_deadline(c.close_at_ns, now_ns);
            }
        }
        for c in &self.refusals {
            if !c.dead {
                clamp_deadline(c.close_at_ns, now_ns);
            }
        }
        if let Some(c) = &self.diagnostic {
            clamp_deadline(c.born_ns.saturating_add(conn::DIAGNOSTIC_NS), now_ns);
        }
        ms
    }

    /// The marks of this start, and of the host's boot when no daemon has
    /// made one since.
    pub(super) fn mark_start(&mut self, now: i64) {
        use std::time::UNIX_EPOCH;
        let boot = proto::info::Info::parse(&self.info).boot().and_then(|b| b.duration_since(UNIX_EPOCH).ok());
        let boot = boot.and_then(|b| i64::try_from(b.as_secs()).ok());
        self.marks.started(now, boot, self.db.kept_from(), &sys::BUILD.version_text());
    }

    /// A mark when the host was suspended since the last sample: `asleep`
    /// is `sys::asleep_ns` read at wall-clock time `now`.
    pub(super) fn mark_suspend(&mut self, now: i64, asleep: u64) {
        let slept = asleep.saturating_sub(std::mem::replace(&mut self.asleep_ns, asleep)) / 1_000_000_000;
        if let Some(m) = self.marks.suspended(now, slept as i64) {
            self.new_marks.push(proto::events::EventKind::Mark(m));
        }
    }

    pub(super) fn tick(&mut self, t: i64) -> io::Result<()> {
        self.tick_with_asleep(t, sys::asleep_ns())
    }

    fn tick_procs_and_top_store(&mut self, t: i64, now: u64) {
        // the 12-hour per-app energy ledger (macOS; once a minute)
        self.procs.tick_ledger(now);
        // processes: while asked, every 2 s, or 4 s on hosts with many
        // processes (procs::next_period)
        if now < self.procs_until_ns {
            let w = self.cpu_watts();
            self.procs_w.add(w);
            if self.procs.due(now, 100_000_000) {
                let mean = self.procs_w.take(w);
                self.procs.scan_with_gpu(now, mean, self.col.nvml());
                #[cfg(windows)]
                self.procs.fill_win_gpu(self.col.generic_gpu(), self.col.npu());
            }
        }
        // nobody is asking any more: drop the kept /proc fds and old readings
        if now >= self.procs_until_ns && self.procs.last_ns != 0 {
            self.procs.reset();
            self.procs_w = procs::PowerMean::default();
        }
        // periodic recorded top-process snapshots (`[top_procs]`, F-1)
        if self.top_store.is_some() && now >= self.top_next_ns {
            let w = self.cpu_watts();
            let nv = self.col.nvml();
            #[cfg(windows)]
            let (gg, npu) = (self.col.generic_gpu(), self.col.npu());
            if let (Some(store), Some(scanner)) = (&mut self.top_store, &mut self.top_scanner) {
                scanner.scan_with_gpu(now, w, nv);
                #[cfg(windows)]
                scanner.fill_win_gpu(gg, npu);
                if self.top_primed {
                    let rows = scanner.snapshot_top(self.cfg.top_procs.top_n as usize, now);
                    if !rows.is_empty() {
                        store.append(&proto::top_procs::TopSnapshot::new(t, rows));
                    }
                } else {
                    self.top_primed = true;
                }
                scanner.release_fds();
                self.top_next_ns = now.saturating_add(u64::from(self.cfg.top_procs.every) * 1_000_000_000);
                if t.saturating_sub(self.top_last_prune) >= 3600 {
                    store.prune(t);
                    self.top_last_prune = t;
                }
            }
        }
    }

    fn tick_housekeeping(&mut self) {
        self.marks.expire(self.db.kept_from());
        self.marks.sync();
        #[cfg(feature = "storage")]
        if sys::mono_ns().saturating_sub(self.replan_ns) >= REPLAN_NS {
            self.replan();
        }
        #[cfg(feature = "storage")]
        {
            let sweep_now = sys::mono_ns();
            if sweep_now.saturating_sub(self.cache_sweep_ns) >= CACHE_SWEEP_NS {
                self.cache_sweep_ns = sweep_now;
                let mut freed = self.db.cache.evict_idle(sweep_now, crate::store::CACHE_IDLE_TTL_NS);
                freed = freed.saturating_add(self.db.evict_idle_scan_cache(sweep_now, crate::store::CACHE_IDLE_TTL_NS));
                if self.db.cache.is_empty() {
                    self.db.shrink_query_scratch();
                }
                if sweep_now.saturating_sub(self.query_res_last_ns) >= CACHE_SWEEP_NS {
                    freed = freed.saturating_add(self.query_res.clear_and_shrink());
                }
                self.cache_freed = self.cache_freed.saturating_add(freed);
                if self.cache_freed >= CACHE_TRIM_MIN_BYTES {
                    self.cache_freed = 0;
                    sys::release_heap();
                }
            }
        }
        if self.out_freed >= OUT_TRIM_MIN_BYTES {
            self.out_freed = 0;
            sys::release_heap();
        }
        if !self.pending_listen.is_empty() && sys::mono_ns() - self.last_listen_try_ns >= LISTEN_RETRY_NS {
            self.last_listen_try_ns = sys::mono_ns();
            self.retry_listeners();
        }
        let info_dirty = self.col.info_dirty();
        if sys::mono_ns() - self.last_info_ns > 60_000_000_000 || self.info_gen != self.reg.generation || info_dirty {
            self.build_info();
            self.last_info_ns = sys::mono_ns();
        }
        // revocations reach open connections within a minute; nothing is
        // checked while no authenticated client is connected. Without a
        // tokens file, one that appears is taken up as soon
        if sys::mono_ns().saturating_sub(self.tokens_check_ns) >= TOKENS_CHECK_NS && (self.tokens.is_none() || self.clients.iter().any(|c| !c.user.is_empty()))
        {
            self.adopt_tokens();
            self.tokens_check_ns = sys::mono_ns();
            self.refresh_tokens();
        }
        self.listening.sweep();
        if self.sensors_cache.as_ref().is_some_and(|c| sys::mono_ns().saturating_sub(c.at_ns) >= SENSORS_TTL_NS) {
            self.sensors_cache = None;
        }
    }

    fn broadcast_live_sample(&mut self) {
        let generation = self.reg.generation;
        let mut dir = std::mem::take(&mut self.dir_buf);
        let mut live = std::mem::take(&mut self.live_buf);
        dir.clear();
        live.clear();
        for i in 0..self.clients.len() {
            if !self.clients[i].subscribed || self.clients[i].dead {
                continue;
            }
            // a subscriber that stopped reading
            if self.clients[i].subscriber_stalled() {
                self.clients[i].dead = true;
                continue;
            }
            if self.clients[i].dir_gen != generation {
                if dir.is_empty() {
                    self.write_directory(&mut dir);
                }
                self.clients[i].out.extend_from_slice(&dir);
                self.clients[i].dir_gen = generation;
            }
            if live.is_empty() {
                self.write_live(&mut live);
            }
            let c = &mut self.clients[i];
            c.out.extend_from_slice(&live);
            c.flush();
        }
        self.dir_buf = dir;
        self.live_buf = live;
        self.retain_clients();
    }

    pub(super) fn tick_with_asleep(&mut self, t: i64, asleep: u64) -> io::Result<()> {
        let t0 = sys::mono_ns();
        self.sample.reset(self.reg.count(), t);
        self.col.sample(&mut self.reg, &mut self.sample);
        if let Some(c) = &mut self.custom {
            c.sample(&mut self.reg, &mut self.sample);
        }
        let now = sys::mono_ns();
        self.update_power_est(now);
        if let Some(ai) = self.reg.find("ac")
            && let Some(ac_val) = crate::collect::sval(&self.reg, &self.sample, ai)
        {
            let cur = ac_val >= 0.5;
            match self.last_ac {
                None => self.last_ac = Some(cur),
                Some(prev) if prev != cur => {
                    // Only advance `last_ac` once the mark is actually recorded;
                    // if rejected by the 60 s debounce, keep retrying until the
                    // sustained state can be recorded (while brief glitches revert).
                    if let Some(m) = self.marks.power_changed(t, cur) {
                        self.last_ac = Some(cur);
                        self.new_marks.push(proto::events::EventKind::Mark(m));
                    }
                }
                Some(_) => {}
            }
        }
        if let Some(cg) = &mut self.cgroups {
            cg.sample(&mut self.reg, &mut self.sample, now);
        }
        self.tick_procs_and_top_store(t, now);
        // a series registered after reset() but never set must still get an id slot
        if self.sample.vals.len() < self.reg.count() {
            self.sample.vals.resize(self.reg.count(), MISSING);
        }
        self.mark_suspend(sys::now(), asleep);
        // a store that fails does not stop what follows: the live stream,
        // events, the listeners, the token check
        let stored = self.store_sample(t);
        self.sample_ns_total += sys::mono_ns() - t0;
        self.ticks += 1;
        self.tick_housekeeping();
        // events, for the subscribers that asked for them
        self.event_pass();
        self.broadcast_live_sample();
        stored
    }

    /// Append the sample to the store. Under a second the raw tier has one
    /// slot a second (docs/FORMAT.md): the first sample of each second goes
    /// there, and a later one of the same second adds only the series the
    /// slot has no value for yet (readings a collector takes now and then,
    /// such as the process count, may come on any tick of the second; a
    /// WAL record skips the series it leaves missing).
    pub(super) fn store_sample(&mut self, t: i64) -> io::Result<()> {
        if self.cfg.subsec_ms == 0 || t != self.stored_t {
            self.db.append(&mut self.reg, t, &self.sample.vals)?;
            if self.cfg.subsec_ms > 0 {
                self.stored_t = t;
                self.stored_have.clear();
                self.stored_have.extend(self.sample.vals.iter().map(|&v| v != MISSING));
            }
            return Ok(());
        }
        let mut extra = std::mem::take(&mut self.store_extra);
        extra.clear();
        let mut any = false;
        for (i, &v) in self.sample.vals.iter().enumerate() {
            let new = v != MISSING && !self.stored_have.get(i).copied().unwrap_or(false);
            extra.push(if new { v } else { MISSING });
            any |= new;
        }
        if any {
            self.db.append(&mut self.reg, t, &extra)?;
            self.stored_have.resize(extra.len(), false);
            for (h, &v) in self.stored_have.iter_mut().zip(&extra) {
                *h |= v != MISSING;
            }
        }
        self.store_extra = extra;
        Ok(())
    }

    pub(super) fn write_directory(&self, b: &mut Vec<u8>) {
        let at = proto::begin(b, resp::DIRECTORY);
        b.u32le(self.reg.generation);
        // as many as the live frame has values for (proto::live_frame)
        let n = self.reg.count().min(u16::MAX as usize);
        b.u16le(n as u16);
        for s in &self.reg.list[..n] {
            proto::str16(b, &s.name);
            b.u32le(s.scale);
        }
        proto::end(b, at);
    }

    /// The `L` frame of the last sample, taken at Unix milliseconds.
    pub(super) fn write_live(&self, b: &mut Vec<u8>) {
        let vals = self.sample.vals.iter().map(|&v| if v == MISSING { proto::NONE } else { proto::clamp32(v) });
        let ms = self.sample.t.saturating_mul(1000).saturating_add(i64::from(self.sample_ms));
        proto::live_frame(b, ms, vals);
    }
}

/// Nanoseconds between two samples: `interval` seconds, or `subsec_ms`.
pub(super) fn sample_period_ns(cfg: &Config) -> i128 {
    if cfg.subsec_ms > 0 { cfg.subsec_ms as i128 * 1_000_000 } else { cfg.interval.max(1) as i128 * 1_000_000_000 }
}

/// The info's `interval`: whole seconds as before ("1"), a fraction as
/// seconds ("0.25").
pub(super) fn interval_text(cfg: &Config) -> String {
    if cfg.subsec_ms > 0 { format!("{}", cfg.subsec_ms as f64 / 1000.0) } else { cfg.interval.to_string() }
}

pub fn main(cfg: &Config) -> io::Result<()> {
    #[cfg(windows)]
    {
        crate::win::enable_efficiency_mode();
        crate::win::service::stop_on_event(&crate::service::stop_event_name(&cfg.socket));
    }
    run_with_ready(cfg, || {})
}

pub fn run_with_ready(cfg: &Config, on_ready: impl FnOnce()) -> io::Result<()> {
    install_signals();
    sys::log_collapse();
    let mut d = Daemon::new(cfg).inspect_err(|e| {
        if e.kind() == ErrorKind::AddrInUse {
            elog!("another daemon already uses {}", cfg.data_dir.display());
        } else {
            elog!("{e}");
        }
    })?;
    elog!(
        "daemon on {}: {} series, data in {}, {} {}",
        d.host,
        d.series_count(),
        cfg.data_dir.display(),
        if sys::IS_WINDOWS { "pipe" } else { "socket" },
        cfg.socket
    );
    if !cfg.listen.is_empty() {
        elog!("TCP API auth: {}", d.auth_mode().name());
    }
    crate::features::collector_start(cfg);
    d.run(on_ready)?;
    elog!("stopping after {} samples (avg {} us/sample)", d.ticks, d.sample_ns_total.checked_div(d.ticks).unwrap_or(0) / 1000);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::tests::{attach, attach_hello, test_cfg, test_daemon};

    #[test]
    fn poll_timeout_skips_1s_cap_on_unix_and_respects_all_client_timers() {
        let (_root, cfg) = test_cfg("poll-timeout");
        let mut d = test_daemon(&cfg);
        let now = 100_000_000_000u64;
        let awake = 100_000_000_000u64;

        // Idle daemon with 10 s and 60 s until next tick: no artificial 1,000 ms clamp on Unix.
        let ms_10s = d.poll_timeout_ms(10_000_000_000, now, awake, None);
        let ms_60s = d.poll_timeout_ms(60_000_000_000, now, awake, None);
        #[cfg(unix)]
        {
            assert_eq!(ms_10s, 10_001);
            assert_eq!(ms_60s, 60_001);
        }
        #[cfg(windows)]
        {
            assert_eq!(ms_10s, 1_000);
            assert_eq!(ms_60s, 1_000);
        }

        // Quiet subscribed open client has no idle timer -> still sleeps full tick interval on Unix.
        let _sub_peer = attach(&mut d);
        d.clients[0].subscribed = true;
        d.clients[0].active_ns = now;
        #[cfg(unix)]
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 60_001);

        // Stalled subscribed client with unread output clamps to IDLE_NS via awake_ns.
        d.clients[0].out.push(b'L');
        d.clients[0].stalled_since = Some(awake - 5_000_000_000);
        #[cfg(unix)]
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 25_001);
        d.clients[0].out.clear();
        d.clients[0].stalled_since = None;

        // Non-subscribed open client clamps to IDLE_NS (30 s).
        let _idle_peer = attach(&mut d);
        d.clients[1].active_ns = now;
        #[cfg(unix)]
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 30_001);

        // Non-subscribed stalled client with unread output clamps to stalled_since + IDLE_NS
        // even when active_ns is fresh.
        d.clients[1].out.push(b'Q');
        d.clients[1].stalled_since = Some(awake - 10_000_000_000);
        #[cfg(unix)]
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 20_001);
        d.clients[1].out.clear();
        d.clients[1].stalled_since = None;

        // Non-subscribed out_paused client is exempt from active_ns idle expiry (matches
        // sweep_at) so waiting past IDLE_NS never busy-spins with ms = 0.
        d.clients[1].out_paused = true;
        d.clients[1].active_ns = now - conn::IDLE_NS - 1_000_000_000;
        #[cfg(unix)]
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 60_001);
        d.clients[1].out_paused = false;
        d.clients[1].active_ns = now;

        // Unauthenticated client clamps to AUTH_DEADLINE_NS (10 s).
        let _hello_peer = attach_hello(&mut d);
        d.clients[2].born_ns = now;
        #[cfg(unix)]
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 10_001);

        // Closing client / refusal clamps to LINGER_NS (2 s).
        d.clients[2].close(now);
        #[cfg(unix)]
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 2_001);

        // Diagnostic overflow client clamps to DIAGNOSTIC_NS (2 s).
        let (_a, b) = sys::LocalStream::pair().unwrap();
        let mut diag = Client::new(proto::Stream::Local(b), false, now - 1_500_000_000);
        diag.born_ns = now - 1_500_000_000;
        d.diagnostic = Some(diag);
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, None), 501);

        // Held client request clamps to `held`.
        assert_eq!(d.poll_timeout_ms(60_000_000_000, now, awake, Some(25)), 25);
    }
}

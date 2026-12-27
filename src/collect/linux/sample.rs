use super::*;

impl Linux {
    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        let now_ns = sys::mono_ns();
        let mut pt = self.prof.start();
        if now_ns - self.last_scan >= RESCAN_NS {
            self.rescan(reg, now_ns);
            self.last_scan = now_ns;
        }
        let dt = if self.prev_ns != 0 { (now_ns - self.prev_ns) as f64 / 1e9 } else { 0.0 };
        // CPU frequency, per-core temperatures, and container cgroup v2 limits
        // refresh every 5 s (limits pick up live `docker update` changes via pread).
        let medium_tick = self.last_medium.is_none_or(|t| now_ns - t >= MEDIUM_NS);
        let slow_tick = self.last_slow_dev.is_none_or(|t| now_ns - t >= SLOW_DEV_NS);
        // Seconds since the last rate tick (0: this is the first). The second
        // comes early, so that a new daemon soon has the rates.
        let every = if self.last_rate[1].is_some() { RATE_NS } else { MEDIUM_NS };
        let rate = match self.last_rate[0] {
            None => Some(0.0),
            Some(t) => (now_ns - t >= every).then(|| (now_ns - t) as f64 / 1e9),
        };
        if rate.is_some() {
            self.held.clear();
            self.last_rate = [Some(now_ns), self.last_rate[0]];
        }
        if medium_tick && let Some(cg) = &mut self.cgroup {
            cg.refresh_limits();
        }
        let mut buf = std::mem::take(&mut self.buf);
        self.sample_cpu(reg, s, &mut buf, dt, rate);
        self.prof.mark(5, &mut pt);
        self.sample_psi(s, &mut buf, dt);
        self.prof.mark(6, &mut pt);
        self.sample_mem(reg, s, &mut buf, dt, rate.is_some());
        self.prof.mark(7, &mut pt);
        self.sample_disk_net(s, &mut buf, dt, rate);
        self.held.write(s);
        self.prof.mark(8, &mut pt);

        self.drain_slow(reg);
        let first_sample = self.prev_ns == 0;
        let (due_temps, idle_spins) = self.sample_thermals_and_power(reg, s, &mut buf, now_ns, medium_tick, slow_tick);
        self.sample_battery_and_wifi(reg, s, now_ns, slow_tick, first_sample, due_temps, idle_spins);
        self.prof.mark(0, &mut pt);

        if self.rapl.mode != Mode::None {
            let w = self.rapl.watts(now_ns);
            self.id.sample_rapl(s, w);
        }
        self.prof.mark(1, &mut pt);

        let nv_dead = self.sample_nvml(s, slow_tick, medium_tick);
        let nv_missing = self.nv.as_ref().map_or(0, Nvml::n) < self.nv_known.len();
        if (self.nv.is_some() || (nv_missing && Nvml::driver_loaded())) && self.nv_reload.check(now_ns, nv_dead, nv_missing) {
            if nv_dead {
                crate::elog!("NVML has had no answer from a GPU for 30 s; loading it again");
            } else {
                crate::elog!("an NVIDIA GPU is missing; loading NVML again");
            }
            self.load_nvml(reg);
        }
        self.prof.mark(2, &mut pt);
        self.sample_amd(s, medium_tick);
        self.sample_intel(s, dt);
        self.sample_adreno(s, now_ns, medium_tick);
        self.prof.mark(3, &mut pt);

        if slow_tick {
            self.last_slow_dev = Some(now_ns);
        }
        self.fs.sample(reg, s, now_ns);
        self.storage_health.sample_linux(reg, s, now_ns);
        // sparse: process count
        if self.last_slow.is_none_or(|t| now_ns - t >= SLOW_NS) {
            self.last_slow = Some(now_ns);
            self.scan_procs(s);
        }
        self.prof.mark(4, &mut pt);
        self.buf = buf;
        self.prev_ns = now_ns;
    }

    fn sample_thermals_and_power(
        &mut self,
        reg: &mut Registry,
        s: &mut Sample,
        buf: &mut [u8],
        now_ns: u64,
        medium_tick: bool,
        slow_tick: bool,
    ) -> (Vec<slow_poller::SlowTempReq>, Vec<String>) {
        // temperatures (millidegrees). Only the CPU sensor every sample: NVMe
        // and drive sensors issue device commands (milliseconds of blocking),
        // so they refresh asynchronously every 10 s on the slow-device worker.
        let disks = &self.disks;
        let ios = |name: &str| disks.iter().find(|d| d.name == name)?.prev.map(|c| c.rd_ios.wrapping_add(c.wr_ios));
        let due_slow = sample_temps_async(&mut self.temps, slow_tick, now_ns, ios, s);
        sample_cpu_multi_temps(&self.cpu_multi_files, self.cpu_multi_id, &mut self.cpu_multi_last, &mut self.qcom_core_temps, medium_tick, s);
        if medium_tick {
            self.npu_temp_last = max_temp(&self.npu_temps);
            self.adreno_temp_last = max_temp(&self.adreno_temps);
        }
        if let (Some(id), Some(t)) = (self.npu_temp_id, self.npu_temp_last) {
            s.set(id, t);
        }
        self.sample_pi(s);
        if let Some(ids) = self.module_ids
            && let Some([gpu, cpu, sys]) = self.hw.sample_orin()
        {
            for (id, watts) in ids.into_iter().zip([gpu + cpu + sys, gpu, cpu, sys]) {
                s.set_f(id, 10, watts);
            }
        } else if let Some(id) = self.ina_power_id
            && let Some(watts) = self.hw.sample_ina_power()
        {
            s.set_f(id, 10, watts);
        }
        if medium_tick {
            self.last_medium = Some(now_ns);
            for (last, f) in self.ct_last.iter_mut().zip(&self.ct_files) {
                *last = read_temp(f);
            }
            if !self.freq.is_empty() || self.f_cpuinfo.is_some() {
                (self.mhz_last, self.mhz_tiers_last) = self.read_mhz(buf);
            }
            if let Some(mc) = &mut self.media_codec {
                if let (Some(act), Some(susp)) = (read_u64(&mc.active_ms), read_u64(&mc.suspended_ms)) {
                    mc.last_pct = mc.prev_pm.and_then(|prev| adreno_busy_pct(prev, (act, susp)));
                    mc.prev_pm = Some((act, susp));
                } else {
                    mc.prev_pm = None;
                    mc.last_pct = None;
                }
            }
            if !self.cooling.is_empty() {
                let mut max_ratio: Option<f64> = None;
                for c in &mut self.cooling {
                    if let Some(raw) = read_u64(&c.cur_file) {
                        let cur = raw.min(c.max_state);
                        c.last_cur = Some(cur);
                        let r = cur as f64 / c.max_state as f64;
                        max_ratio = Some(max_ratio.map_or(r, |m| m.max(r)));
                    } else {
                        c.last_cur = None;
                    }
                }
                self.thermal_last = max_ratio.map(thermal_level_from_ratio);
            }
            if self.vcio.mode != vcio::Mode::None {
                self.vcio_last = self.vcio.read(now_ns);
            }
        }
        if slow_tick && self.pi4_model.is_some() {
            self.pi4_periph = rpi_power::probe_peripherals_in(Path::new("/sys"));
        }
        self.sample_pi4_power(reg, s);
        if !self.ct_files.is_empty() {
            for (&(slot, id), _) in self.ct_of_cpu.iter().zip(&self.cores_prev).filter(|(_, ticks)| **ticks != [0; 8]) {
                if let Some(Some(v)) = self.ct_last.get(slot) {
                    s.set(id, *v);
                }
            }
        }
        if !self.qcom_core_temps.is_empty() {
            for &(cpu, id, _, last) in &self.qcom_core_temps {
                if let Some(v) = last
                    && self.cores_prev.get(cpu).is_some_and(|ticks| *ticks != [0; 8])
                {
                    s.set(id, v);
                }
            }
        }
        if let Some(v) = self.mhz_last {
            s.set_f(self.id.mhz, 1, parse::quantize_mhz(v));
        }
        for (id_opt, val_opt) in [(self.id.mhz_e, self.mhz_tiers_last[0]), (self.id.mhz_p, self.mhz_tiers_last[1]), (self.id.mhz_s, self.mhz_tiers_last[2])] {
            if let (Some(id), Some(v)) = (id_opt, val_opt) {
                s.set_f(id, 1, parse::quantize_mhz(v));
            }
        }
        if let Some(mc) = &self.media_codec
            && let Some(pct) = mc.last_pct
        {
            s.set(mc.id_dec, pct);
        }
        if let (Some(id), Some(lvl)) = (self.thermal_id, self.thermal_last) {
            s.set(id, lvl);
        }
        if slow_tick {
            self.hw.refresh_stored();
        }
        if let Some(bid) = self.board_id
            && let Some(v) = self.hw.board_max()
        {
            s.set(bid, v.round() as i64);
        }
        for &(id, item) in &self.fan_ids {
            if let Some(v) = self.hw.value_at(item) {
                s.set(id, v.round() as i64);
            }
        }
        due_slow
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sample_battery_and_wifi(
        &mut self,
        reg: &mut Registry,
        s: &mut Sample,
        now_ns: u64,
        slow_tick: bool,
        first_sample: bool,
        mut due_temps: Vec<slow_poller::SlowTempReq>,
        idle_spins: Vec<String>,
    ) {
        let mut wifi_ifaces = Vec::new();
        if slow_tick {
            for idx in self.nets.iter().filter(|n| n.seen && n.kind == "wifi").filter_map(|n| n.ifindex) {
                if wifi_ifaces.len() < MAX_NETS {
                    wifi_ifaces.push(idx);
                }
            }
        }
        let mut poll_wifi = slow_tick && (!wifi_ifaces.is_empty() || self.wifi.last.is_some());
        let wireless_file = poll_wifi.then(|| self.wifi.file.clone()).flatten();

        // On Sample 1 (startup / `bedside --dump`), prime slow drive temperatures
        // and Wi-Fi synchronously so Sample 1 never drops NVMe temps or Wi-Fi and
        // one-shot runs do not spawn the background slow-poller thread.
        if first_sample {
            for req in due_temps.drain(..) {
                let deg = read_temp(&req.file);
                if let Some(t) = self.temps.iter_mut().find(|t| t.path == req.path) {
                    t.last = deg;
                    if let Some(v) = deg {
                        s.set(t.id, v);
                    }
                }
            }
            if poll_wifi {
                let mut nl = None;
                let mut nl_tried = false;
                if let Some(raw) = slow_poller::poll_wifi_raw(&mut nl, &mut nl_tried, &wifi_ifaces, wireless_file.as_deref(), || false) {
                    apply_wifi_raw(&mut self.wifi, raw, reg);
                }
                poll_wifi = false;
            }
        }

        // Only poll panel-only slow hwmon items and `/sys/class/power_supply`
        // extra sensors when a `SENSORS` (`N`) client has recently demanded them
        // so idle/headless hosts never spawn `bedside-slow` or walk power_supply.
        let sensors_demanded = self.sensors_demanded_ns != 0 && now_ns.saturating_sub(self.sensors_demanded_ns) < SENSORS_DEMAND_TTL_NS;
        let hw_items: Vec<slow_poller::SlowHwReq> = if sensors_demanded && (slow_tick || !self.slow_hw_ready) {
            self.hw
                .slow_items()
                .into_iter()
                .filter(|(_, path, _, _)| !idle_spins.iter().any(|p| p == path))
                .map(|(idx, path, kind, file)| slow_poller::SlowHwReq { idx, path, kind, file })
                .collect()
        } else {
            Vec::new()
        };
        let batt_file = if slow_tick && self.batt_id.is_some() {
            if self.batt_seeded {
                // `scan_sensors` just read a fresh `Battery` during `find()`;
                // reuse it for sample 1 instead of blocking a second time.
                self.batt_seeded = false;
                None
            } else {
                self.batt_file.clone()
            }
        } else {
            None
        };
        let poll_ps_sensors = slow_tick && sensors_demanded;
        if !hw_items.is_empty() {
            self.hw_in_flight_gen = self.hw_gen;
        }
        if poll_ps_sensors {
            self.ps_in_flight_ns = now_ns;
        }
        self.submit_slow_job(slow_poller::SlowJob {
            hw_gen: self.hw_gen,
            batt_file,
            temps: due_temps,
            hw_items,
            poll_wifi,
            wifi_ifaces,
            wireless_file,
            poll_ps_sensors,
        });

        if let Some(bid) = self.batt_id
            && let Some(b) = &self.batt_last
        {
            if let Some(w) = b.watts {
                s.set_f(bid, 10, w);
            }
            if let Some([pct, ac, min]) = self.batt_ids {
                if let Some(p) = b.pct {
                    s.set_f(pct, 1, p);
                }
                if !b.state.is_empty() {
                    s.set(ac, i64::from(b.state != "discharging"));
                }
                if let Some(m) = b.minutes.filter(|m| (0.0..100_000.0).contains(m)) {
                    s.set(min, m.round() as i64);
                }
            }
        }
        write_wifi_sample(&self.wifi, s);
    }

    pub(super) fn sample_cpu(&mut self, reg: &mut Registry, s: &mut Sample, buf: &mut [u8], dt: f64, rate: Option<f64>) {
        let id = &mut self.id;
        let mut host_cores = self.ncores;
        let mut host_split = None;
        if let Some(text) = read_text(&self.f_stat, buf) {
            let st = parse::parse_stat(text, &mut self.cores_cur);
            host_cores = st.ncores;
            for i in self.core_ids.len()..self.cores_cur.len() {
                self.core_ids.push(reg.add(&format!("c.{i}"), 1));
            }
            if let Some(wide) = rate
                && let Some((ticks, ctxt, intr)) = self.stat_prev.replace((st.total, st.ctxt, st.intr))
                && wide > 0.0
            {
                if st.total[7] > 0 && id.steal.is_none() {
                    id.steal = Some(reg.add("cpu.steal", 10));
                }
                if let Some(sp) = parse::cpu_split(&ticks, &st.total) {
                    self.held.once(id.irq, 10, sp.irq);
                    if let Some(steal) = id.steal {
                        self.held.keep(steal, 10, sp.steal);
                    }
                }
                self.held.once(id.ctxt, 1, parse::sig(st.ctxt.saturating_sub(ctxt) as f64 / wide, 2));
                self.held.once(id.intr, 1, parse::sig(st.intr.saturating_sub(intr) as f64 / wide, 2));
            }
            if let Some(p) = self.total_prev
                && let Some(sp) = parse::cpu_split(&p, &st.total)
            {
                host_split = Some(sp);
            }
            let mut summary: Option<(f64, i64)> = None;
            let (mut sum_e, mut cnt_e) = (0.0f64, 0u32);
            let (mut sum_p, mut cnt_p) = (0.0f64, 0u32);
            let (mut sum_s, mut cnt_s) = (0.0f64, 0u32);
            for (i, ((prev, cur), &core)) in self.cores_prev.iter().zip(&self.cores_cur).zip(&self.core_ids).enumerate() {
                if let Some(b) = parse::cpu_busy(prev, cur) {
                    s.set_f(core, 1, b);
                    let (mx, n) = summary.get_or_insert((f64::NEG_INFINITY, 0));
                    *mx = mx.max(b);
                    if b >= parse::BUSY_CORE_PCT {
                        *n += 1;
                    }
                    match self.core_tiers.get(i).copied() {
                        Some(b'E') => {
                            sum_e += b;
                            cnt_e += 1;
                        }
                        Some(b'P') => {
                            sum_p += b;
                            cnt_p += 1;
                        }
                        Some(b'S') => {
                            sum_s += b;
                            cnt_s += 1;
                        }
                        _ => {}
                    }
                }
            }
            if let Some((mx, n)) = summary {
                s.set_f(id.cmax, 10, mx);
                s.set(id.cbusy, n);
            }
            if let Some(eid) = id.cpu_e
                && cnt_e > 0
            {
                s.set_f(eid, 1, sum_e / f64::from(cnt_e));
            }
            if let Some(pid) = id.cpu_p
                && cnt_p > 0
            {
                s.set_f(pid, 1, sum_p / f64::from(cnt_p));
            }
            if let Some(sid) = id.cpu_s
                && cnt_s > 0
            {
                s.set_f(sid, 1, sum_s / f64::from(cnt_s));
            }
            self.total_prev = Some(st.total);
            self.ncores = st.ncores;
            std::mem::swap(&mut self.cores_prev, &mut self.cores_cur);
            s.set(id.run, st.procs_running.min(i64::MAX as u64) as i64);
            s.set(id.blk, st.procs_blocked.min(i64::MAX as u64) as i64);
            if let Some(fp) = self.forks_prev
                && dt > 0.0
            {
                s.set_f(id.forks, 1, parse::sig(st.forks.saturating_sub(fp) as f64 / dt, 2));
            }
            self.forks_prev = Some(st.forks);
            if st.over {
                self.truncate("cpus", parse::MAX_CPUS);
            }
        }
        let id = &self.id;
        // In a container constrained by cgroup v2 `cpu.max` / `cpuset.cpus.effective`,
        // report overall `cpu` (and `cpu.usr`/`cpu.sys`) against the container's quota
        // from `cpu.stat`. Always keep `cpu.stat` warm in container mode so dynamic
        // quota updates take effect without a missed sample.
        let mut used_cgroup_cpu = false;
        if let Some(cg) = &mut self.cgroup {
            let constrained = cg.tracks_cpu_quota(host_cores);
            let cg_sample = cg.sample_cpu(dt, host_cores);
            if constrained {
                used_cgroup_cpu = true;
                if let Some(c) = cg_sample {
                    s.set_f(id.cpu, 10, c.busy);
                    s.set_f(id.usr, 1, c.usr);
                    s.set_f(id.sys, 1, c.sys);
                }
            }
        }
        if !used_cgroup_cpu && let Some(sp) = host_split {
            s.set_f(id.cpu, 10, sp.busy);
            s.set_f(id.usr, 1, sp.usr);
            s.set_f(id.sys, 1, sp.sys);
            s.set_f(id.iow, 1, sp.iow);
            s.set_f(id.nice, 1, sp.nice);
        }
        if let Some((v, threads)) = read_text_one(&self.f_load, buf).and_then(parse::parse_load_threads) {
            s.set_f(id.load1, 100, v[0]);
            s.set_f(id.load5, 100, v[1]);
            s.set_f(id.load15, 100, v[2]);
            if let Some(t) = threads {
                s.set(id.threads, t.min(i64::MAX as u64) as i64);
            }
        }
    }

    /// PSI from the total= counters (exact, unlike avg10): psi.* as % of
    /// the interval stalled, stall.* as stalled ms per second.
    pub(super) fn sample_psi(&mut self, s: &mut Sample, buf: &mut [u8], dt: f64) {
        for k in 0..3 {
            let Some(text) = read_text_one(&self.f_psi[k], buf) else { continue };
            let (some_us, full_us) = parse::parse_pressure_totals(text);
            for (j, cur) in [some_us, full_us].into_iter().enumerate() {
                if let (Some(v), Some(pv)) = (cur, self.psi_prev[k][j])
                    && dt > 0.0
                {
                    s.set_f(self.id.psi[k * 2 + j], 1, (v.saturating_sub(pv) as f64 / (dt * 1e4)).min(100.0));
                }
                if let Some(ms) = parse::stall_ms_per_s(self.psi_prev[k][j], cur, dt) {
                    s.set_f(self.id.stall[k * 2 + j], 1, ms);
                }
                self.psi_prev[k][j] = cur;
            }
        }
    }

    pub(super) fn sample_mem(&mut self, reg: &mut Registry, s: &mut Sample, buf: &mut [u8], dt: f64, rate_tick: bool) {
        let id = &mut self.id;
        let mut meminfo = None;
        let mut host_mem_bytes = 0u64;
        let mut host_swap_bytes = 0u64;
        if let Some(text) = read_text(&self.f_mem, buf) {
            let m = parse::parse_meminfo(text);
            meminfo = Some(m);
            host_mem_bytes = m.total.saturating_mul(1024);
            host_swap_bytes = m.swap_total.saturating_mul(1024);
            self.host_mem_bytes = host_mem_bytes;
        }
        let cg_mem = self.cgroup.as_ref().and_then(|cg| cg.sample_mem(host_mem_bytes, buf));
        let cg_swap = self.cgroup.as_ref().and_then(|cg| cg.sample_swap(host_swap_bytes));
        if let Some(cm) = cg_mem {
            s.set(id.mtotal, cm.total);
            s.set(id.mavail, cm.avail);
            s.set(id.mused, cm.used);
            s.set(id.mcache, cm.cache);
            s.set(id.mfree, cm.free);
            s.set(id.mwired, cm.wired);
            s.set(id.mapp, cm.app);
        } else if let Some(m) = meminfo {
            let mib = |kb: u64| (kb.saturating_add(512) / 1024) as i64;
            s.set(id.mtotal, mib(m.total));
            s.set(id.mavail, mib(m.available));
            s.set(id.mused, mib(m.total.saturating_sub(m.available)));
            s.set(id.mcache, mib(m.buffers.saturating_add(m.cached).saturating_add(m.sreclaimable)));
            s.set(id.mfree, mib(m.free));
            s.set(id.mwired, mib(m.wired()));
            if rate_tick {
                let held = &mut self.held;
                held.once.extend([(id.mdirty, mib(m.dirty)), (id.mslab, mib(m.slab()))]);
                held.kept.push((id.mwback, mib(m.writeback)));
                if m.huge_total > 0 && id.mhuge.is_none() {
                    id.mhuge = Some([reg.add("mem.huge", 1), reg.add("mem.hugefree", 1)]);
                }
                if let Some([total, free]) = id.mhuge {
                    held.kept.extend([(total, mib(m.huge().0)), (free, mib(m.huge().1))]);
                }
            }
        }
        if let Some((swtotal, swused)) = cg_swap {
            s.set(id.swtotal, swtotal);
            s.set(id.swused, swused);
        } else if let Some(m) = meminfo {
            let mib = |kb: u64| (kb.saturating_add(512) / 1024) as i64;
            s.set(id.swtotal, mib(m.swap_total));
            s.set(id.swused, mib(m.swap_total.saturating_sub(m.swap_free)));
        }
        if let Some(text) = read_text(&self.f_vm, buf) {
            let v = parse::parse_vmstat(text);
            if let Some(p) = self.vm_prev
                && dt > 0.0
            {
                let rate = |cur: u64, prev: u64| parse::sig(cur.saturating_sub(prev) as f64 / dt, 2);
                s.set_f(id.swin, 1, rate(v.pswpin, p.pswpin));
                s.set_f(id.swout, 1, rate(v.pswpout, p.pswpout));
                s.set_f(id.majflt, 1, rate(v.pgmajfault, p.pgmajfault));
            }
            self.vm_prev = Some(v);
        }
        let mut zram_kb = 0u64;
        if !self.zram.is_empty() {
            let (mut orig, mut used) = (0u64, 0u64);
            for f in &self.zram {
                let Some(text) = pread_one(f, buf).and_then(|b| std::str::from_utf8(b).ok()) else { continue };
                let Some(mm) = parse::parse_mm_stat(text) else { continue };
                orig = orig.saturating_add(mm[0]);
                used = used.saturating_add(mm[2]);
            }
            s.set(id.zorig, (orig >> 20) as i64);
            s.set(id.zmem, (used >> 20) as i64);
            zram_kb = used >> 10;
        }
        // app = used - wired - compressed (zram), as macOS splits it
        if cg_mem.is_none()
            && let Some(m) = meminfo
        {
            let app = m.total.saturating_sub(m.available).saturating_sub(m.wired()).saturating_sub(zram_kb);
            s.set(id.mapp, (app.saturating_add(512) / 1024) as i64);
        }
        if let Some(text) = read_text(&self.f_arc, buf) {
            let a = parse::parse_arcstats(text);
            s.set(id.arc, (a.size >> 20) as i64);
            if let Some(p) = self.arc_prev {
                let h = a.hits.saturating_sub(p.hits);
                let m = a.misses.saturating_sub(p.misses);
                if h.saturating_add(m) > 0 {
                    s.set_f(id.archit, 1, 100.0 * h as f64 / h.saturating_add(m) as f64);
                }
            }
            self.arc_prev = Some(a);
        }
    }

    pub(super) fn sample_disk_net(&mut self, s: &mut Sample, buf: &mut [u8], dt: f64, rate: Option<f64>) {
        if self.disks.iter().any(|d| d.seen)
            && let Some(text) = read_text(&self.f_disk, buf)
        {
            for line in text.split('\n') {
                let Some((name, rest)) = parse::diskstat_name(line) else { continue };
                let Some(ds) = self.disks.iter_mut().find(|x| x.seen && x.name == name) else { continue };
                let Some(cur) = parse::parse_diskstat_rest(rest) else { continue };
                if let Some(p) = ds.prev
                    && dt > 0.0
                {
                    s.set_f(ds.ids[0], 1, parse::sig(cur.rd_sectors.saturating_sub(p.rd_sectors) as f64 * 0.5 / dt, 2));
                    s.set_f(ds.ids[1], 1, parse::sig(cur.wr_sectors.saturating_sub(p.wr_sectors) as f64 * 0.5 / dt, 2));
                    s.set_f(ds.ids[2], 1, (cur.io_ms.saturating_sub(p.io_ms) as f64 / 10.0 / dt).min(100.0));
                }
                ds.prev = Some(cur);
                if let Some(wide) = rate
                    && let Some((r, w, wait)) = ds.prev_io.replace(cur).and_then(|p| cur.io_since(&p, wide))
                {
                    let two = |v: f64| if v < 10.0 { v } else { parse::sig(v, 2) };
                    self.held.once(ds.io_ids[0], 10, two(r));
                    self.held.once(ds.io_ids[1], 10, two(w));
                    if let Some(ms) = wait {
                        self.held.once(ds.io_ids[2], 100, two(ms));
                    }
                }
            }
        }
        if self.nets.iter().any(|n| n.seen)
            && let Some(text) = read_text(&self.f_net, buf)
        {
            for line in text.split('\n') {
                let Some((name, rest)) = parse::netdev_name(line) else { continue };
                let Some(ns) = self.nets.iter_mut().find(|x| x.seen && x.name == name) else { continue };
                let Some(c) = parse::parse_netdev_rest(rest) else { continue };
                crate::collect::set_net(s, &ns.ids, &mut ns.prev, c.rx, c.tx, dt);
                if let (Some(wide), Some(ids)) = (rate, ns.detail)
                    && let Some(p) = ns.prev_detail.replace(c.detail)
                    && wide > 0.0
                {
                    for k in 0..6 {
                        let put = if k < 2 { Held::once } else { Held::keep };
                        put(&mut self.held, ids[k], 100, slow_rate(c.detail[k].saturating_sub(p[k]), wide));
                    }
                }
            }
        }
        if let Some(wide) = rate
            && let Some(t) = read_text(&self.f_snmp, buf).and_then(parse::parse_snmp_tcp)
        {
            let ids = self.id.tcp;
            self.held.once(ids[0], 1, t.estab as f64);
            if let Some(p) = self.tcp_prev.replace(t)
                && wide > 0.0
            {
                let rate = |cur: u64, prev: u64| slow_rate(cur.saturating_sub(prev), wide);
                self.held.keep(ids[1], 100, rate(t.retrans, p.retrans));
                self.held.once(ids[2], 100, rate(t.active, p.active));
                self.held.once(ids[3], 100, rate(t.passive, p.passive));
            }
        }
    }

    /// NVIDIA GPUs: the fast fields every sample, memory use every 5 s and
    /// the slow fields every 10 s, held in between. True when one of them
    /// answered nothing.
    pub(super) fn sample_nvml(&mut self, s: &mut Sample, slow_tick: bool, medium_tick: bool) -> bool {
        let Some(nv) = &mut self.nv else {
            if let Some((id, file)) = &self.jetson_load
                && let Some(percent) = jetson_percent(file)
            {
                s.set(*id, percent);
            }
            return false;
        };
        let mut dead = false;
        for i in 0..nv.n() {
            let Some(mut g) = nv.read_paced(i, slow_tick, medium_tick || slow_tick) else { continue };
            if g.dead() {
                // nor the held values of a GPU that is gone
                dead = true;
                continue;
            }
            if g.suspended {
                // powered down: nothing in VRAM; the size held from before
                g.mem_used = Some(0);
                g.mem_total = self.nv_mem[i].1;
            } else if medium_tick || slow_tick {
                self.nv_mem[i] = (g.mem_used, g.mem_total);
            } else {
                (g.mem_used, g.mem_total) = self.nv_mem[i];
            }
            let ids = self.nv_ids[i];
            // hold the slow fields between refreshes
            if slow_tick {
                self.nv_slow[i] = [g.limit_w, g.fan.map(f64::from), g.pstate.map(f64::from), g.enc.map(f64::from), g.dec.map(f64::from)];
            } else {
                let held = self.nv_slow[i];
                g.limit_w = held[0];
                g.fan = held[1].map(|f| f as u32);
                g.pstate = held[2].map(|p| p as i32);
                g.enc = held[3].map(|v| v as u32);
                g.dec = held[4].map(|v| v as u32);
            }
            let set = |s: &mut Sample, k: usize, v: Option<i64>| {
                if let Some(v) = v {
                    s.set(ids[k], v);
                }
            };
            let load = self.jetson_load.as_ref().and_then(|(id, file)| (*id == ids[0]).then_some(file));
            set(s, 0, gpu_util(&g, load));
            set(s, 1, g.mem_util.map(i64::from));
            set(s, 2, g.mem_used.map(|v| (v >> 20) as i64));
            set(s, 3, g.mem_total.map(|v| (v >> 20) as i64));
            if let Some(v) = g.power_w {
                s.set_f(ids[4], 10, v);
            }
            if let Some(v) = g.limit_w {
                s.set_f(ids[5], 1, v);
            }
            let temp = g.temp.map(i64::from).or_else(|| {
                let zone = self.orin_gpu_temp.as_ref()?;
                if g.suspended || nv.dev_name(i) != ORIN_GPU {
                    return None;
                }
                read_temp(zone)
            });
            set(s, 6, temp);
            set(s, 7, g.sm_mhz.map(i64::from));
            set(s, 8, g.mem_mhz.map(i64::from));
            set(s, 9, g.reasons.map(|v| (v & 0x7fff_ffff) as i64));
            set(s, 10, g.fan.map(i64::from));
            set(s, 11, g.pstate.map(i64::from));
            set(s, 12, g.enc.map(i64::from));
            set(s, 13, g.dec.map(i64::from));
        }
        dead
    }

    pub(super) fn sample_amd(&mut self, s: &mut Sample, medium_tick: bool) {
        for a in &mut self.amd {
            sample_amd_gpu(a, s, medium_tick);
        }
    }

    pub(super) fn sample_intel(&mut self, s: &mut Sample, dt: f64) {
        for g in &mut self.intel {
            sample_intel_gpu(g, s, dt);
        }
    }

    pub(super) fn sample_adreno(&mut self, s: &mut Sample, now_ns: u64, medium_tick: bool) {
        let qcom_r = if self.qcom.mode != QcomMode::None { self.qcom.sample(now_ns, medium_tick) } else { Default::default() };
        if let (Some(id), Some(pct)) = (self.npu_u_id, qcom_r.npu_busy_pct) {
            s.set(id, pct.round() as i64);
        }
        if self.adreno.is_empty() {
            return;
        }
        for (i, g) in self.adreno.iter_mut().enumerate() {
            if i == 0 {
                let ctx = AdrenoSampleCtx {
                    temp: self.adreno_temp_last,
                    gem_res_bytes: qcom_r.gem_res_bytes,
                    host_mem_bytes: self.host_mem_bytes,
                    now_ns,
                    medium_tick,
                };
                sample_adreno_with_scan(g, self.msm_scan.as_mut(), ctx, s);
            } else {
                let pm = read_adreno_pm(g);
                sample_adreno_gpu_with_pm(g, pm, None, None, None, self.host_mem_bytes, s);
            }
        }
    }

    pub(super) fn scan_procs(&mut self, s: &mut Sample) {
        if let Some(dir) = sys::ProcDir::open(c"/proc") {
            s.set(self.id.procs, dir.count() as i64);
        }
    }

    /// Raspberry Pi 4 software power estimation model (`p.sys`, `p.cpu`, `p.gpu`).
    pub(super) fn sample_pi4_power(&mut self, reg: &Registry, s: &mut Sample) {
        let (Some(model), Some((p_sys, p_cpu, p_gpu))) = (self.pi4_model, self.pi4_ids) else {
            return;
        };
        let Some(cpu_pct) = crate::collect::sval(reg, s, self.id.cpu) else {
            return;
        };
        let cpu_mhz = self.mhz_last.unwrap_or(600.0);
        let v3d_pct = self.v3d.as_ref().and_then(|v| crate::collect::sval(reg, s, v.id));
        let cpu_temp_c = self.temps.iter().find(|t| t.name == "cpu").and_then(|t| t.last).map(|c| c as f64);
        let (mut eth_kib_s, mut wifi_kib_s) = (0.0, 0.0);
        for n in &self.nets {
            if !n.seen {
                continue;
            }
            let rate = crate::collect::sval(reg, s, n.ids[0]).unwrap_or(0.0) + crate::collect::sval(reg, s, n.ids[1]).unwrap_or(0.0);
            match n.kind {
                "ether" => eth_kib_s += rate,
                "wifi" => wifi_kib_s += rate,
                _ => {}
            }
        }
        let est = rpi_power::estimate(&rpi_power::Pi4Input {
            model,
            cpu_pct,
            cpu_mhz,
            core_v: self.vcio_last.core_volts(),
            v3d_pct,
            cpu_temp_c,
            periph: self.pi4_periph,
            eth_kib_s,
            wifi_kib_s,
            psu_efficiency: rpi_power::DEFAULT_PSU_EFFICIENCY,
        });
        s.set_f(p_sys, 10, est.wall_w);
        s.set_f(p_cpu, 10, est.cpu_w);
        if let (Some(gid), Some(gw)) = (p_gpu, est.gpu_w) {
            s.set_f(gid, 10, gw);
        }
        self.pi4_wall_last = Some(est.wall_w);
    }

    /// Raspberry Pi: V3D GPU busy % and the firmware's under-voltage alarm.
    pub(super) fn sample_pi(&mut self, s: &mut Sample) {
        if let Some(v3d) = &mut self.v3d {
            let mut b = [0u8; 512];
            let cur_ts = pread_one(&v3d.file, &mut b).and_then(|t| parse::parse_v3d_stats_into(std::str::from_utf8(t).ok()?, &mut v3d.cur_run));
            if let (Some(pts), Some(cts)) = (v3d.prev_ts, cur_ts)
                && let Some(u) = parse::v3d_busy_slices(pts, &v3d.prev_run, cts, &v3d.cur_run)
            {
                s.set(v3d.id, u.round() as i64);
            }
            if cur_ts.is_some() {
                v3d.prev_ts = cur_ts;
                std::mem::swap(&mut v3d.prev_run, &mut v3d.cur_run);
            }
        }
        if let Some((f, id)) = &self.uv
            && let Some(v) = read_i64(f)
        {
            s.set(*id, i64::from(v != 0));
            if v != 0 {
                self.uv_last = Some(sys::mono_ns());
            }
        }
    }
}

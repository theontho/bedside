use super::*;

impl Mac {
    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        let now_ns = mono_ns();
        let dt = if self.prev_ns > 0 { (now_ns - self.prev_ns) as f64 / 1e9 } else { 0.0 };
        self.prev_ns = now_ns;
        let mut pt = self.prof.start();
        if now_ns - self.last_scan > 60 * SEC {
            self.last_scan = now_ns;
            self.scan(reg);
        }
        self.prof.mark(0, &mut pt);
        self.sample_cpu(s);
        let mut la = [0f64; 3];
        // SAFETY: la holds 3 doubles.
        if unsafe { libc::getloadavg(la.as_mut_ptr(), 3) } == 3 {
            s.set_f(self.id.load1, 100, la[0]);
            s.set_f(self.id.load5, 100, la[1]);
            s.set_f(self.id.load15, 100, la[2]);
        }
        let rate = if self.last_rate == 0 || now_ns.saturating_sub(self.last_rate) >= 30 * SEC {
            let wide = if self.last_rate > 0 { (now_ns - self.last_rate) as f64 / 1e9 } else { 0.0 };
            self.last_rate = now_ns;
            Some(wide)
        } else {
            None
        };
        self.prof.mark(1, &mut pt);
        self.sample_mem(s, dt);
        self.prof.mark(2, &mut pt);
        self.sample_net(s, dt, rate);
        self.sample_tcp(reg, s, now_ns, rate);
        if rate.is_some() {
            self.sample_intr(s, now_ns);
        }
        self.prof.mark(3, &mut pt);
        self.sample_disk(s, dt, rate);
        self.fs.sample(reg, s, now_ns);
        self.storage_health.sample_with(reg, s, now_ns, |_| d::read_nvme_smart().into_iter().map(|sh| (sh, false)).collect());
        self.prof.mark(4, &mut pt);
        // IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy
        // Model driver), so it runs every 4 s; counters are cumulative, so
        // energy stays exact and the held power is the 4 s average.
        if let Some(ior) = &self.ior
            && (ior.prev_ns == 0 || now_ns - ior.prev_ns >= IOR_EVERY_NS)
        {
            self.sample_power(now_ns);
        }
        for (i, v) in self.power_last.iter().enumerate() {
            if let Some(w) = v {
                s.set_f(self.id.power[i], if i == 4 { 1 } else { 10 }, *w);
            }
        }
        if let (Some(id), Some(mhz)) = (self.cpu_mhz_id, self.cpu_mhz_last) {
            s.set_f(id, 1, super::super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(mhz)) = (self.cpu_e_mhz_id, self.cpu_e_mhz_last) {
            s.set_f(id, 1, super::super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(mhz)) = (self.cpu_p_mhz_id, self.cpu_p_mhz_last) {
            s.set_f(id, 1, super::super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(mhz)) = (self.cpu_s_mhz_id, self.cpu_s_mhz_last) {
            s.set_f(id, 1, super::super::parse::quantize_mhz(mhz));
        }
        if let (Some(id), Some(clk)) = (self.gpu_clk_id, self.gpu_clk_last) {
            s.set_f(id, 1, super::super::parse::quantize_mhz(clk));
        }
        if let (Some(id), Some(u)) = (self.ane_u_id, self.ane_u_last) {
            s.set_f(id, 1, u);
        }
        if let (Some(id), Some(u)) = (self.media_enc_id, self.media_enc_last) {
            s.set_f(id, 1, u);
        }
        if let (Some(id), Some(u)) = (self.media_dec_id, self.media_dec_last) {
            s.set_f(id, 1, u);
        }
        if let (Some(id), Some(bw)) = (self.mem_bw_id, self.mem_bw_last) {
            s.set_f(id, 10, bw);
        }
        self.prof.mark(5, &mut pt);
        // SMC first: the battery's SystemLoad is the fallback when PSTR is
        // missing or fails to read this sample
        let sys_from_smc = self.sample_smc(s, now_ns);
        self.sample_battery(s, sys_from_smc);
        self.sample_gpu_mem(s, now_ns);
        self.sample_ioacc_gpus(s);
        self.prof.mark(6, &mut pt);
        if self.last_slow == 0 || now_ns - self.last_slow >= 10 * SEC {
            self.last_slow = now_ns;
            self.read_temps();
            self.read_fans();
            self.read_battery_slow(reg);
            self.read_wifi_slow(reg);
        }
        if let Some(ids) = self.wifi_ids {
            if let Some(v) = self.wifi_last[0] {
                s.set(ids[0], v.round() as i64);
            }
            if let Some(v) = self.wifi_last[1] {
                s.set(ids[1], v.round() as i64);
            }
            if let Some(v) = self.wifi_last[2] {
                s.set_f(ids[2], 10, super::super::parse::quantize_wifi_rate(v));
            }
        }
        if let (Some(id), Some(cca)) = (self.wifi_cca_id, self.wifi_cca_last) {
            s.set(id, cca.round() as i64);
        }
        if let Some(pct) = self.batt_pct_last {
            s.set_f(self.id.batt, 1, pct);
        }
        if let Some(e) = self.ac_last {
            s.set(self.id.ac, e);
        }
        if let (Some(id), Some(m)) = (self.batt_min_id, self.batt_min_last) {
            s.set(id, m.round() as i64);
        }
        for (k, v) in self.fan_last.iter().enumerate() {
            if let Some(v) = v {
                s.set_f(self.fan_ids[k], 1, *v);
            }
        }
        if let Some(bid) = self.batt_w_id
            && let Some(w) = self.batt_w_last
        {
            s.set_f(bid, 10, w);
        }
        if let Some(id) = self.p_in_id
            && let Some(w) = self.p_in_last
        {
            s.set_f(id, 10, w);
        }
        for (i, t) in self.temp_last.iter().enumerate() {
            if let Some(v) = t {
                s.set(self.id.t[i], v.round() as i64);
            }
        }
        for (&id, &t) in self.core_temp_ids.iter().zip(&self.core_temp_last) {
            if let Some(v) = t {
                s.set(id, v.round() as i64);
            }
        }
        self.prof.mark(7, &mut pt);
        self.sample_thermal(s);
        self.prof.mark(8, &mut pt);
        if self.last_procs == 0 || now_ns - self.last_procs >= 30 * SEC {
            self.last_procs = now_ns;
            self.scan_procs(reg, s);
        }
        self.prof.mark(9, &mut pt);
    }

    pub(super) fn sample_cpu(&mut self, s: &mut Sample) {
        let mut ncpu: d::natural_t = 0;
        let mut info: *mut c_int = std::ptr::null_mut();
        let mut cnt: c_uint = 0;
        // SAFETY: all three are valid out-pointers.
        if unsafe { d::host_processor_info(self.host, d::PROCESSOR_CPU_LOAD_INFO, &mut ncpu, &mut info, &mut cnt) } != 0 || info.is_null() {
            return;
        }
        let n = (ncpu as usize).min(self.ncores);
        // SAFETY: the kernel returned `cnt` ints (4 per CPU, n <= ncpu) at `info`.
        let ticks = unsafe { std::slice::from_raw_parts(info as *const u32, cnt as usize) };
        let count = n.min(ticks.len() / 4);
        let have_prev = self.prev_len == count;
        let mut tot = [0u64; 4]; // user, system, idle, nice
        let mut grp = [[0f64; 2]; 3]; // [e/p/s][busy, total]
        let mut busy_pct = [0f64; MAX_CORES];
        let mut nb = 0;
        for i in 0..count {
            let base = i * 4;
            let c = [ticks[base], ticks[base + 1], ticks[base + 2], ticks[base + 3]];
            if have_prev {
                let p = self.prev[i];
                // u32 counters wrap
                let dl: [u64; 4] = std::array::from_fn(|k| c[k].wrapping_sub(p[k]) as u64);
                let all: u64 = dl[0] + dl[1] + dl[2] + dl[3];
                for k in 0..4 {
                    tot[k] += dl[k];
                }
                if all > 0 {
                    let busy = all - dl[2];
                    busy_pct[nb] = 100.0 * busy as f64 / all as f64;
                    s.set_f(self.core_ids[i], 1, busy_pct[nb]);
                    nb += 1;
                    let g = if i < self.n_e {
                        0
                    } else if self.n_s > 0 && i < self.n_e + self.n_s {
                        2
                    } else {
                        1
                    };
                    grp[g][0] += busy as f64;
                    grp[g][1] += all as f64;
                }
            }
            self.prev[i] = c;
        }
        // SAFETY: the array was vm_allocate'd for us; `ticks` is not used after this.
        unsafe { d::vm_deallocate(d::mach_task_self(), info as usize, cnt as usize * size_of::<c_int>()) };
        self.prev_len = count;
        if have_prev {
            let all: u64 = tot[0] + tot[1] + tot[2] + tot[3];
            if all > 0 {
                let f = 100.0 / all as f64;
                s.set_f(self.id.cpu, 10, (all - tot[2]) as f64 * f);
                s.set_f(self.id.usr, 1, tot[0] as f64 * f);
                s.set_f(self.id.sys, 1, tot[1] as f64 * f);
                s.set_f(self.id.nice, 1, tot[3] as f64 * f);
            }
            if let Some((mx, n)) = crate::collect::parse::core_summary(busy_pct[..nb].iter().copied()) {
                s.set_f(self.id.cmax, 10, mx);
                s.set(self.id.cbusy, n);
            }
            if self.n_e > 0 && grp[0][1] > 0.0 {
                s.set_f(self.id.cpu_e, 1, 100.0 * grp[0][0] / grp[0][1]);
            }
            if self.n_e > 0 && grp[1][1] > 0.0 {
                s.set_f(self.id.cpu_p, 1, 100.0 * grp[1][0] / grp[1][1]);
            }
            if let Some(id_s) = self.id.cpu_s
                && grp[2][1] > 0.0
            {
                s.set_f(id_s, 1, 100.0 * grp[2][0] / grp[2][1]);
            }
        }
    }

    pub(super) fn sample_mem(&mut self, s: &mut Sample, dt: f64) {
        let mut vm = d::VmStats64::default();
        let mut cnt = (size_of::<d::VmStats64>() / size_of::<c_int>()) as c_uint;
        // SAFETY: vm is a host_vm_info64 buffer of `cnt` integers.
        if unsafe { d::host_statistics64(self.host, d::HOST_VM_INFO64, &mut vm as *mut _ as *mut c_void, &mut cnt) } == 0 {
            let pg = self.page;
            let app = (vm.internal_page_count as u64).saturating_sub(vm.purgeable_count as u64) * pg;
            let wired = vm.wire_count as u64 * pg;
            let compressed = vm.compressor_page_count as u64 * pg;
            let used = app + wired + compressed;
            let cache = (vm.external_page_count as u64 + vm.purgeable_count as u64) * pg;
            s.set(self.id.mtotal, (self.mem_total >> 20) as i64);
            s.set(self.id.mused, (used >> 20) as i64);
            s.set(self.id.mavail, (self.mem_total.saturating_sub(used) >> 20) as i64);
            s.set(self.id.mcache, (cache >> 20) as i64);
            s.set(self.id.mapp, (app >> 20) as i64);
            s.set(self.id.mwired, (wired >> 20) as i64);
            s.set(self.id.mcomp, (compressed >> 20) as i64);
            s.set(self.id.mfree, (((vm.free_count as u64 + vm.speculative_count as u64) * pg) >> 20) as i64);
            // what the compressor holds, uncompressed
            s.set(self.id.mcorig, ((vm.total_uncompressed_pages_in_compressor * pg) >> 20) as i64);
            if let Some(p) = self.prev_vm
                && dt > 0.0
            {
                let rate = |a: u64, b: u64| sig(a.saturating_sub(b) as f64 / dt, 2);
                s.set_f(self.id.swin, 1, rate(vm.swapins, p.swapins));
                s.set_f(self.id.swout, 1, rate(vm.swapouts, p.swapouts));
                s.set_f(self.id.majflt, 1, rate(vm.pageins, p.pageins));
                s.set_f(self.id.dcmp, 1, rate(vm.decompressions, p.decompressions));
            }
            self.prev_vm = Some(vm);
        }
        if let Some(l) = self.oid_mpress.and_then(|o| o.read::<c_int>()).and_then(pressure_level) {
            s.set(self.id.mpress, l);
        }
        if let Some(p) = self.oid_mpress_pct.and_then(|o| o.read::<c_int>()).and_then(pressure_pct) {
            s.set(self.id.mpress_pct, p);
        }
        if let Some(xs) = self.oid_swap.and_then(|o| o.read::<d::XswUsage>()) {
            s.set(self.id.swtotal, (xs.total >> 20) as i64);
            s.set(self.id.swused, (xs.used >> 20) as i64);
        }
    }

    pub(super) fn sample_net(&mut self, s: &mut Sample, dt: f64, rate: Option<f64>) {
        if self.nets.is_empty() {
            return;
        }
        // Query each tracked interface directly via IFMIB_IFDATA (180-byte
        // struct ifmibdata with true 64-bit byte, packet, error, and drop
        // counters; ~23x faster than NET_RT_IFLIST2 and verifies interface name).
        let mut buf = [0u8; d::IFMIB_SIZE];
        for n in self.nets.iter_mut().filter(|n| n.seen) {
            let entry = match d::if_mib_for(n.index, &mut buf) {
                Some(e) if e.name == n.name.as_bytes() => Some(e),
                _ => {
                    // Interface index may have changed between 60 s scans (e.g. VPN reconnect).
                    if let Some(idx) = d::name_to_index(n.name.as_bytes()) {
                        n.index = idx;
                        d::if_mib_for(idx, &mut buf).filter(|e| e.name == n.name.as_bytes())
                    } else {
                        None
                    }
                }
            };
            if let Some(e) = entry {
                super::super::set_net(s, &n.ids, &mut n.prev, e.ibytes, e.obytes, dt);
                if let Some(ids) = n.detail {
                    if let Some(wide) = rate {
                        let cur = [e.ipackets, e.opackets, e.ierrors, e.oerrors, e.iqdrops];
                        if let Some(p) = n.prev_detail.replace(cur)
                            && wide > 0.0
                        {
                            for k in 0..5 {
                                let v = slow_rate(cur[k].saturating_sub(p[k]), wide);
                                if k < 2 {
                                    s.set_f(ids[k], 100, v);
                                } else {
                                    n.err_held[k - 2] = Some(v);
                                }
                            }
                        }
                    }
                    for k in 0..3 {
                        if let Some(v) = n.err_held[k] {
                            s.set_f(ids[k + 2], 100, v);
                        }
                    }
                }
            } else {
                // Missed IFMIB read: clear byte baseline immediately and, on a
                // 30 s rate tick, clear detail baseline + held error/drop rates
                // so recovery does not divide multi-interval growth by one tick.
                n.prev = None;
                if rate.is_some() {
                    n.prev_detail = None;
                    n.err_held = [None; 3];
                }
            }
        }
    }

    pub(super) fn sample_tcp(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64, rate: Option<f64>) {
        if rate.is_some() {
            let reading = match self.wifi.latest_tcp() {
                Some((cap_ns, t)) => Some((true, cap_ns, d::TcpStats { estab: t.estab, retrans: t.retrans, active: t.active, passive: t.passive })),
                None => d::read_tcp_stats().map(|t| (false, now_ns, t)),
            };
            if let Some((estab, rates)) = advance_tcp_rates(&mut self.tcp_prev, &mut self.tcp_from_helper, &mut self.tcp_retrans_held, reading) {
                let ids = *self
                    .tcp_ids
                    .get_or_insert_with(|| [reg.add("tcp.estab", 1), reg.add("tcp.retrans", 100), reg.add("tcp.active", 100), reg.add("tcp.passive", 100)]);
                s.set(ids[0], estab as i64);
                if let Some((active, passive)) = rates {
                    s.set_f(ids[2], 100, active);
                    s.set_f(ids[3], 100, passive);
                }
            }
        }
        if let (Some(ids), Some(r)) = (self.tcp_ids, self.tcp_retrans_held) {
            s.set_f(ids[1], 100, r);
        }
    }

    pub(super) fn sample_disk(&mut self, s: &mut Sample, dt: f64, rate: Option<f64>) {
        for i in 0..self.disks.len() {
            let obj = self.disks[i].obj;
            if obj == 0 {
                continue;
            }
            let Some(cur) = self.disk_stats(obj) else {
                let dk = &mut self.disks[i];
                dk.prev = None;
                if rate.is_some() {
                    dk.prev_io = None;
                }
                continue;
            };
            let dk = &mut self.disks[i];
            if let Some(p) = dk.prev
                && dt > 0.0
            {
                s.set_f(dk.ids[0], 1, kib_per_s(cur[0].saturating_sub(p[0]), dt));
                s.set_f(dk.ids[1], 1, kib_per_s(cur[1].saturating_sub(p[1]), dt));
                s.set_f(dk.ids[2], 1, (cur[2].saturating_sub(p[2]) as f64 / 1e7 / dt).min(100.0));
            }
            dk.prev = Some([cur[0], cur[1], cur[2]]);
            if let Some(wide) = rate
                && let Some(p) = dk.prev_io.replace([cur[3], cur[4], cur[2]])
                && wide > 0.0
            {
                let (rio, wio, await_ms) = disk_io_since([cur[3], cur[4], cur[2]], p, wide);
                s.set_f(dk.io_ids[0], 10, rio);
                s.set_f(dk.io_ids[1], 10, wio);
                if let Some(ms) = await_ms {
                    s.set_f(dk.io_ids[2], 100, ms);
                }
            }
        }
    }

    pub(super) fn sample_intr(&mut self, s: &mut Sample, now_ns: u64) {
        let Some(intr) = &mut self.ior_intr else { return };
        let r = intr.r;
        // SAFETY: sub and chans came from a successful IOReportCreateSubscription; result is +1.
        let Some(cur) = Cf::new(unsafe { (r.create_samples)(intr.sub, intr.chans.ptr(), std::ptr::null()) }) else { return };
        let prev_ns = intr.prev_ns;
        intr.prev_ns = now_ns;
        let Some(prev) = intr.prev.replace(cur) else { return };
        let elapsed = (now_ns.saturating_sub(prev_ns)) as f64 / 1e9;
        if elapsed <= 0.0 {
            return;
        }
        let cur = intr.prev.as_ref().map_or(std::ptr::null(), Cf::ptr);
        // SAFETY: two sample dictionaries from the same subscription; result is +1.
        let Some(delta) = Cf::new(unsafe { (r.create_samples_delta)(prev.ptr(), cur, std::ptr::null()) }) else { return };
        d::array_items_into(d::dict_get(delta.ptr(), &self.k.channels), &mut intr.items);
        let mut total: u64 = 0;
        for &it in &intr.items {
            // kIOReportFormatSimple = 1
            // SAFETY: `it` is a channel dictionary from `delta`.
            if unsafe { (r.channel_get_format)(it) } == 1 {
                // SAFETY: format 1 is simple integer.
                let v = unsafe { (r.simple_get_integer_value)(it, 0) };
                if v > 0 {
                    total = total.saturating_add(v as u64);
                }
            }
        }
        s.set_f(intr.id, 1, super::super::parse::sig(total as f64 / elapsed, 2));
    }

    pub(super) fn sample_power(&mut self, now_ns: u64) {
        let Some(ior) = &mut self.ior else { return };
        let r = ior.r;
        // SAFETY: sub and chans came from a successful IOReportCreateSubscription; result is +1.
        let Some(cur) = Cf::new(unsafe { (r.create_samples)(ior.sub, ior.chans.ptr(), std::ptr::null()) }) else { return };
        let prev_ns = ior.prev_ns;
        ior.prev_ns = now_ns;
        let Some(prev) = ior.prev.replace(cur) else { return };
        let dt = (now_ns - prev_ns) as f64 / 1e9;
        if dt <= 0.0 {
            return;
        }
        let cur = ior.prev.as_ref().map_or(std::ptr::null(), Cf::ptr);
        // SAFETY: two sample dictionaries from the same subscription; result is +1.
        let Some(delta) = Cf::new(unsafe { (r.create_samples_delta)(prev.ptr(), cur, std::ptr::null()) }) else { return };
        d::array_items_into(d::dict_get(delta.ptr(), &self.k.channels), &mut ior.items);
        let need_helper = ior.need_helper_power;
        let has_ecpu = !ior.dvfs.ecpu.is_empty();
        let has_pcpu = !ior.dvfs.pcpu.is_empty();
        let has_gpu = !ior.dvfs.gpu.is_empty();
        let p = power_delta(&r, &ior.items, &mut ior.slots, &ior.dvfs, dt);
        let hp = if need_helper { self.helper_power.latest() } else { None };
        let [cpu_w, gpu_w, ane_w, dram_w] = merge_power_rails(&p, dt, hp.as_ref());
        let util = (p.gpu_all > 0.0).then(|| 100.0 * p.gpu_busy / p.gpu_all);
        self.power_last = [cpu_w, gpu_w, ane_w, dram_w, util];
        self.cpu_mhz_last = weighted_mhz(p.cpu_freq_weighted, p.cpu_freq_res, p.cpu_freq_res, false);
        self.cpu_e_mhz_last = weighted_mhz(p.cpu_e_weighted, p.cpu_e_res, p.cpu_e_all, has_ecpu && p.cpu_e_res == 0.0);
        // On 3-tier M6+, PACC0_MCPU* isolates Performance cores from Super cores;
        // on 2-tier Apple Silicon (or if MCPU channels are absent), use the P cluster.
        self.cpu_p_mhz_last = if p.cpu_m_all > 0.0 {
            weighted_mhz(p.cpu_m_weighted, p.cpu_m_res, p.cpu_m_all, has_pcpu && p.cpu_m_res == 0.0)
        } else {
            weighted_mhz(p.cpu_p_weighted, p.cpu_p_res, p.cpu_p_all, has_pcpu && p.cpu_p_res == 0.0)
        };
        self.cpu_s_mhz_last = weighted_mhz(p.cpu_s_weighted, p.cpu_s_res, p.cpu_s_all, has_pcpu && p.cpu_s_res == 0.0);
        self.gpu_clk_last = weighted_mhz(p.gpu_freq_weighted, p.gpu_freq_res, p.gpu_all, has_gpu && p.gpu_busy == 0.0);
        self.ane_u_last = (p.ane_all > 0.0).then(|| (100.0 * p.ane_busy / p.ane_all).clamp(0.0, 100.0));
        self.media_enc_last = (p.media_enc_all > 0.0).then(|| (100.0 * p.media_enc_busy / p.media_enc_all).clamp(0.0, 100.0));
        self.media_dec_last = (p.media_dec_all > 0.0).then(|| (100.0 * p.media_dec_busy / p.media_dec_all).clamp(0.0, 100.0));
        self.mem_bw_last = if p.have_amc_mem_bw && dt > 0.0 {
            Some(p.amc_mem_bw_bytes / (1e9 * dt))
        } else if p.have_mem_bw {
            Some(p.mem_bw_gbs)
        } else {
            None
        };
    }
}

/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical;
/// anything else is not a level (0 before the kernel has set one).
pub(super) fn pressure_level(v: c_int) -> Option<i64> {
    matches!(v, 1 | 2 | 4).then_some(v as i64)
}

/// `kern.memorystatus_level` is the 0–100 system-wide memory free percentage;
/// Activity Monitor and iStat Menus graph `100 - level` as memory pressure %.
pub(super) fn pressure_pct(free_level: c_int) -> Option<i64> {
    (0..=100).contains(&free_level).then_some((100 - free_level) as i64)
}

/// A PowerTelemetryData milliwatt field as watts (negative = not a reading).
pub(super) fn telemetry_watts(mw: Option<i64>) -> Option<f64> {
    mw.filter(|&v| v >= 0).map(|v| v as f64 / 1000.0)
}

/// A PowerTelemetryData 1-second micro-watt-hour energy field
/// (`AdapterEfficiencyLoss`, `WallEnergyEstimate`) converted to watts:
/// `1 uWh / 1 s = 3.6 mW = 0.0036 W`.
pub(super) fn telemetry_uwh_watts(uwh: Option<i64>) -> Option<f64> {
    uwh.filter(|&v| v > 0).map(|v| v as f64 * 0.0036).filter(|&w| w < 500.0)
}

/// Slow 30 s per-second rate (packets, errors, drops, TCP opens/retransmits),
/// matching Linux's `slow_rate` rounding so quiet values keep 2 decimals while
/// busy values compress to 2 significant digits.
pub(super) fn slow_rate(delta: u64, dt: f64) -> f64 {
    let v = delta as f64 / dt;
    if v < 10.0 { v } else { sig(v, 2) }
}

/// Disk read IOPS, write IOPS, and mean I/O latency (ms) over `dt` seconds
/// from `[ops_r, ops_w, total_time_ns]` deltas.
pub(super) fn disk_io_since(cur: [u64; 3], prev: [u64; 3], dt: f64) -> (f64, f64, Option<f64>) {
    let dr = cur[0].saturating_sub(prev[0]);
    let dw = cur[1].saturating_sub(prev[1]);
    let dt_ns = cur[2].saturating_sub(prev[2]);
    let ops = dr.saturating_add(dw);
    let two = |v: f64| if v < 10.0 { v } else { sig(v, 2) };
    let await_ms = (ops > 0).then(|| two(dt_ns as f64 / 1e6 / ops as f64));
    (two(dr as f64 / dt), two(dw as f64 / dt), await_ms)
}

/// Merge Apple Silicon power rails (`[cpu, gpu, ane, dram]` in watts) with
/// precedence: direct unprivileged `Energy Model` > `macos-helper` `powermetrics`
/// (exact Apple-entitled energy on M6+) > unprivileged `PMP` / `Energy` histogram.
pub(super) fn merge_power_rails(p: &PowerDelta, dt: f64, helper: Option<&crate::macos_helper::PowerInfo>) -> [Option<f64>; 4] {
    let cpu_w = if p.have_cpu_energy {
        Some(p.cpu_j / dt)
    } else if let Some(w) = helper.and_then(|h| h.cpu_w) {
        Some(w)
    } else if p.have_pmp_cpu {
        Some(p.pmp_cpu_w)
    } else {
        None
    };
    let gpu_w = if p.have_gpu_energy {
        Some(p.gpu_j / dt)
    } else if p.have_gpu0_energy {
        Some(p.gpu0_j / dt)
    } else if let Some(w) = helper.and_then(|h| h.gpu_w) {
        Some(w)
    } else if p.have_pmp_gpu {
        Some(p.pmp_gpu_w)
    } else {
        None
    };
    let ane_w = if p.have_ane_energy { Some(p.ane_j / dt) } else { helper.and_then(|h| h.ane_w) };
    let dram_w = if p.have_dram_energy { Some(p.dram_j / dt) } else { helper.and_then(|h| h.dram_w) };
    [cpu_w, gpu_w, ane_w, dram_w]
}

/// Whole-system power from SMC `PSTR`: on battery-equipped laptops `PSTR` is
/// the DC system draw directly; on battery-less desktop Macs (Mac mini, Mac
/// Studio, iMac) whose AC/DC PSU is inside the chassis, add `PowerTelemetryData`
/// `AdapterEfficiencyLoss` so `p.sys` matches AC wall draw (`WallEnergyEstimate`)
/// while preserving `PSTR`'s 1 Hz responsiveness.
pub(super) fn desktop_wall_watts(dc_w: f64, has_batt: bool, psu_loss_w: Option<f64>) -> f64 {
    if has_batt { dc_w } else { dc_w + psu_loss_w.unwrap_or(0.0) }
}

/// Convert raw CoreWLAN `CWInterface` readings into a `WifiInfo`. Returns
/// `None` when Wi-Fi is off, unassociated, or has no valid PHY readings.
/// Convert raw CoreWLAN `CWInterface` + `CWChannel` PHY readings (plus optional
/// background IOReport CCA %) into `WifiInfo`.
pub(super) fn parse_corewlan_phy(phy: d::CoreWlanPhy, fallback_cca: Option<i32>) -> Option<crate::macos_helper::WifiInfo> {
    if !phy.power_on || !phy.associated {
        return None;
    }
    let rssi = (-128..0).contains(&phy.rssi).then_some(phy.rssi as i32);
    let noise = (-128..0).contains(&phy.noise).then_some(phy.noise as i32);
    let tx_rate = (phy.tx_rate.is_finite() && phy.tx_rate > 0.0).then_some(phy.tx_rate);
    if rssi.is_none() && noise.is_none() && tx_rate.is_none() {
        return None;
    }
    let cca = fallback_cca.filter(|&c| (0..=100).contains(&c));
    let channel = d::format_corewlan_channel(phy.channel_num, phy.channel_band, phy.channel_width, phy.phy_mode);
    Some(crate::macos_helper::WifiInfo { rssi, noise, tx_rate, cca, channel })
}

/// Merge Wi-Fi PHY readings with `macos-helper` taking precedence over the
/// unprivileged CoreWLAN + IOReport fallback on every field the helper provides.
pub(super) fn resolve_wifi(
    helper: Option<&crate::macos_helper::WifiInfo>,
    fallback: Option<&crate::macos_helper::WifiInfo>,
) -> Option<crate::macos_helper::WifiInfo> {
    let rssi = helper.and_then(|h| h.rssi).or_else(|| fallback.and_then(|f| f.rssi));
    let noise = helper.and_then(|h| h.noise).or_else(|| fallback.and_then(|f| f.noise));
    let tx_rate = helper.and_then(|h| h.tx_rate).or_else(|| fallback.and_then(|f| f.tx_rate));
    if rssi.is_none() && noise.is_none() && tx_rate.is_none() {
        return None;
    }
    let cca = helper.and_then(|h| h.cca).or_else(|| fallback.and_then(|f| f.cca));
    let channel = helper
        .and_then(|h| (!h.channel.is_empty()).then(|| h.channel.clone()))
        .or_else(|| fallback.and_then(|f| (!f.channel.is_empty()).then(|| f.channel.clone())))
        .unwrap_or_default();
    Some(crate::macos_helper::WifiInfo { rssi, noise, tx_rate, cca, channel })
}

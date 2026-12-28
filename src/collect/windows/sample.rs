use super::*;

impl Win {
    pub(super) fn sample_storage_health(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        let mut dirty = false;
        if self.last_nvme_smart_ns == 0 || now_ns.saturating_sub(self.last_nvme_smart_ns) >= SMART_REFRESH_NS {
            self.last_nvme_smart_ns = now_ns.max(1);
            self.nvme_smart = self
                .disks
                .iter()
                .filter(|d| !d.is_sata)
                .filter_map(|d| d.h.as_ref().and_then(|h| winsensors::query_nvme_smart(h.0, &d.name)).map(|sh| (sh, false)))
                .collect();
            dirty = true;
        }
        let has_sata = self.disks.iter().any(|d| d.is_sata);
        if !has_sata {
            if !self.sata_smart.is_empty() || !self.storage_health.note_smart.is_empty() || self.sata_helper_connected {
                self.sata_smart.clear();
                self.storage_health.note_smart = "";
                self.sata_helper_connected = false;
                self.smart_info_dirty = true;
                dirty = true;
            }
        } else if self.last_sata_smart_ns == 0 || now_ns.saturating_sub(self.last_sata_smart_ns) >= SMART_REFRESH_NS {
            self.last_sata_smart_ns = now_ns.max(1);
            let include_rot = self.last_sata_rot_ns == 0 || now_ns.saturating_sub(self.last_sata_rot_ns) >= ROT_SMART_REFRESH_NS;
            if include_rot {
                self.last_sata_rot_ns = now_ns.max(1);
            }
            if self.disks.iter().any(|d| d.is_sata && (include_rot || !d.rotational)) {
                let sata_targets: Vec<SataDiskTarget> =
                    self.disks.iter().filter(|d| d.is_sata).map(|d| SataDiskTarget { num: d.num, name: d.name.clone(), rotational: d.rotational }).collect();
                self.sata_poller.request(sata_targets, include_rot);
            }
        }
        if let Some(res) = self.sata_poller.take_ready()
            && has_sata
        {
            if res.included_rot {
                self.sata_smart = res.items;
            } else {
                let mut next = res.items;
                for (sh, rot) in self.sata_smart.drain(..) {
                    if rot && self.disks.iter().any(|d| d.is_sata && d.name == sh.dev) && !next.iter().any(|(existing, _)| existing.dev == sh.dev) {
                        next.push((sh, rot));
                    }
                }
                self.sata_smart = next;
            }
            self.storage_health.note_smart = res.note_smart;
            self.sata_helper_connected = res.helper_connected;
            self.smart_info_dirty = true;
            dirty = true;
        }
        if dirty {
            let mut combined = self.nvme_smart.clone();
            for item in &self.sata_smart {
                if !combined.iter().any(|(existing, _)| existing.dev == item.0.dev) {
                    combined.push(item.clone());
                }
            }
            self.storage_health.update_smart(reg, combined, false);
        }
        self.storage_health.write_sample(s);
    }

    /// Read every CPU's times into `cur`; how many there are.
    pub(super) fn cpu_times(&mut self) -> Option<usize> {
        let sz = std::mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
        let mut cap = self.active_cores.clamp(1, MAX_CORES);
        let mut ret = 0u32;
        for attempt in 0..2 {
            if self.cur.len() < cap {
                self.cur.resize(cap, Default::default());
            }
            // SAFETY: cur holds at least cap entries of sz bytes.
            let st = unsafe { NtQuerySystemInformation(SystemProcessorPerformanceInformation, self.cur.as_mut_ptr().cast(), (cap * sz) as u32, &mut ret) };
            if st == STATUS_INFO_LENGTH_MISMATCH && attempt == 0 {
                // CPU hot-plug between rescans: refresh active core count and retry.
                cap = active_processor_count().max((ret as usize).div_ceil(sz)).clamp(1, MAX_CORES);
                self.active_cores = cap;
                continue;
            }
            if st != 0 {
                return None;
            }
            break;
        }
        Some((ret as usize / sz).min(cap))
    }

    /// The same one processor group at a time, where there are several: the
    /// plain call may answer for the caller's group only (64 CPUs at most).
    /// None with one group, or when that fails.
    pub(super) fn cpu_times_by_group(&mut self) -> Option<usize> {
        // SAFETY: no arguments.
        let groups = unsafe { GetActiveProcessorGroupCount() };
        if groups < 2 {
            return None;
        }
        let query = self.query_ex?;
        let sz = std::mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
        let mut n = 0;
        for group in 0..groups {
            // SAFETY: no memory arguments.
            let cpus = unsafe { GetActiveProcessorCount(group) } as usize;
            if n + cpus > MAX_CORES {
                break;
            }
            if self.cur.len() < n + cpus {
                self.cur.resize(n + cpus, Default::default());
            }
            let mut ret = 0u32;
            // SAFETY: the input is the group number; cur holds cpus entries of
            // sz bytes from n on.
            let st = unsafe {
                query(SystemProcessorPerformanceInformation, (&group as *const u16).cast(), 2, self.cur[n..].as_mut_ptr().cast(), (cpus * sz) as u32, &mut ret)
            };
            if st != 0 || ret as usize != cpus * sz {
                return None;
            }
            n += cpus;
        }
        (n > 0).then_some(n)
    }

    pub(super) fn sample_cpu(&mut self, reg: &mut Registry, s: &mut Sample, now_ns: u64) {
        let n = match self.cpu_times_by_group() {
            Some(n) => n,
            None => match self.cpu_times() {
                Some(n) => n,
                None => return,
            },
        };
        let cpu_dt = if self.prev_cpu_ns != 0 { (now_ns.saturating_sub(self.prev_cpu_ns)) as f64 / 1e9 } else { 0.0 };
        self.prev_cpu_ns = now_ns;
        for i in self.core_ids.len()..n {
            self.core_ids.push(reg.add(&format!("c.{i}"), 1));
        }
        if self.prev.len() == n {
            let (mut tot, mut idle, mut user, mut irq_time, mut intr_cnt) = (0u64, 0u64, 0u64, 0u64, 0u64);
            let (mut e_busy, mut e_tot, mut p_busy, mut p_tot, mut s_busy, mut s_tot) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
            let types = self.cpu_clusters.types.as_bytes();
            let has_clusters = types.len() == n;
            let busy = &mut self.busy;
            busy.clear();
            for (i, (c, p)) in self.cur[..n].iter().zip(&self.prev).enumerate() {
                let di = c.IdleTime.wrapping_sub(p.IdleTime).max(0) as u64;
                let dk = c.KernelTime.wrapping_sub(p.KernelTime).max(0) as u64;
                let du = c.UserTime.wrapping_sub(p.UserTime).max(0) as u64;
                let ddpc = c.DpcTime.wrapping_sub(p.DpcTime).max(0) as u64;
                let dirq = c.InterruptTime.wrapping_sub(p.InterruptTime).max(0) as u64;
                let t = dk + du; // kernel time includes idle time
                let ci = di.min(t);
                let cb = t - ci;
                tot += t;
                idle += ci;
                user += du;
                irq_time = irq_time.saturating_add(ddpc.saturating_add(dirq).min(cb));
                intr_cnt = intr_cnt.saturating_add(u64::from(c.InterruptCount.wrapping_sub(p.InterruptCount)));
                if has_clusters {
                    match types[i] {
                        b'E' => {
                            e_busy += cb;
                            e_tot += t;
                        }
                        b'S' => {
                            s_busy += cb;
                            s_tot += t;
                        }
                        _ => {
                            p_busy += cb;
                            p_tot += t;
                        }
                    }
                }
                if t > 0 {
                    let b = 100.0 * cb as f64 / t as f64;
                    s.set_f(self.core_ids[i], 1, b);
                    busy.push(b);
                }
            }
            if tot > 0 {
                let b = (tot - idle) as f64;
                s.set_f(self.id.cpu, 10, 100.0 * b / tot as f64);
                s.set_f(self.id.usr, 1, 100.0 * user as f64 / tot as f64);
                s.set_f(self.id.sys, 1, 100.0 * (b - user as f64).max(0.0) / tot as f64);
                s.set_f(self.id.irq, 10, (100.0 * irq_time as f64 / tot as f64).clamp(0.0, 100.0));
            }
            if cpu_dt > 0.0 {
                s.set_f(self.id.intr, 1, super::super::parse::sig(intr_cnt as f64 / cpu_dt, 2));
            }
            if has_clusters && (e_tot > 0 || p_tot > 0 || s_tot > 0) {
                let [e_id, p_id] = *self.cpu_ep_ids.get_or_insert_with(|| [reg.add("cpu.e", 1), reg.add("cpu.p", 1)]);
                if e_tot > 0 {
                    s.set_f(e_id, 1, 100.0 * e_busy as f64 / e_tot as f64);
                }
                if p_tot > 0 {
                    s.set_f(p_id, 1, 100.0 * p_busy as f64 / p_tot as f64);
                }
                if s_tot > 0 {
                    let s_id = *self.cpu_s_id.get_or_insert_with(|| reg.add("cpu.s", 1));
                    s.set_f(s_id, 1, 100.0 * s_busy as f64 / s_tot as f64);
                }
            }
            if let Some((mx, nb)) = core_summary(busy.iter().copied()) {
                s.set_f(self.id.cmax, 10, mx);
                s.set(self.id.cbusy, nb);
            }
        }
        self.ncores = n;
        // O(1) swap instead of copying n*48 bytes every second.
        std::mem::swap(&mut self.prev, &mut self.cur);
        self.prev.truncate(n);
    }

    /// Process, runnable-thread and paging-blocked thread counts (one system
    /// call), load; `dt` is the time since the last call.
    pub(super) fn sample_procs(&mut self, s: &mut Sample, dt: f64) {
        let (mut n, mut run, mut blk, mut comp_bytes) = (0i64, 0u32, 0u32, 0u64);
        let mut buf = std::mem::take(&mut self.proc_buf);
        let ok = crate::win::procs::scan_brief(&mut buf, |name, runnable, blocked, ws| {
            n += 1;
            run += runnable;
            blk += blocked;
            if winsensors::wide_eq_ascii_ci(name, b"memory compression") {
                comp_bytes = ws;
            }
        });
        // the scan reserves room for growth; keep it from creeping past 4 MiB
        if buf.capacity() > winsensors::PROC_BUF_MAX_RETAIN_WORDS {
            buf = Vec::new();
        }
        self.proc_buf = buf;
        if !ok {
            return;
        }
        self.mem_comp_bytes = comp_bytes;
        s.set(self.id.procs, n);
        s.set(self.id.run, run as i64);
        s.set(self.id.blk, blk as i64);
        let r = run as f64;
        let load = self.load.get_or_insert([r; 3]);
        if dt > 0.0 {
            damp(load, r, dt);
        }
    }

    pub(super) fn sample_mem(&mut self, s: &mut Sample, dt: f64, stat30_dt: Option<f64>) {
        let id = &self.id;
        let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        let mut pi = PERFORMANCE_INFORMATION { cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
        // SAFETY: both structures carry their sizes.
        let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
        let ok_pi = unsafe { K32GetPerformanceInfo(&mut pi, pi.cb) } != 0;
        let mib = |b: u64| (b.saturating_add(1 << 19) >> 20) as i64;
        if ok_pi && (stat30_dt.is_some() || self.prev_ns == 0) && pi.ThreadCount > 0 {
            s.set(id.procs_threads, i64::from(pi.ThreadCount));
        }
        if ok {
            let used = m.ullTotalPhys.saturating_sub(m.ullAvailPhys);
            s.set(id.mtotal, mib(m.ullTotalPhys));
            s.set(id.mavail, mib(m.ullAvailPhys));
            s.set(id.mused, mib(used));
            if ok_pi {
                let page = pi.PageSize as u64;
                let wired = pi.KernelNonpaged as u64 * page;
                let comp = self.mem_comp_bytes.min(used.saturating_sub(wired));
                // the system cache counts the standby list (part of
                // available memory) and the cache's working set
                let cache = pi.SystemCache as u64 * page;
                s.set(id.mwired, mib(wired));
                s.set(id.mcomp, mib(comp));
                s.set(id.mcache, mib(cache));
                s.set(id.mfree, mib(m.ullAvailPhys.saturating_sub(cache)));
                s.set(id.mapp, mib(used.saturating_sub(wired).saturating_sub(comp)));
                if let Some((pct, level)) = winsensors::windows_mem_pressure(pi.CommitTotal as u64, pi.CommitLimit as u64) {
                    s.set_f(id.mpress_pct, 1, pct);
                    s.set(id.mpress, level);
                }
            }
        }
        let page_size = if ok_pi && pi.PageSize > 0 { pi.PageSize as u64 } else { 4096 };
        let (swtotal, swused, swin, swout, majflt, ctxt_id) = (id.swtotal, id.swused, id.swin, id.swout, id.majflt, id.ctxt);
        if let Some((total, used)) = self.pagefiles(page_size) {
            s.set(swtotal, mib(total));
            s.set(swused, mib(used));
        }
        if let Some(cur) = winsensors::query_sys_perf_info(&mut self.perf_buf) {
            if let Some(prev) = self.perf_prev
                && let Some((mf, si, so)) = winsensors::paging_rates(prev, cur, dt)
            {
                s.set_f(majflt, 1, mf);
                s.set_f(swin, 1, si);
                s.set_f(swout, 1, so);
            }
            if let Some(cs) = cur.context_switches {
                if let Some(wide) = stat30_dt {
                    if let Some(prev_cs) = self.ctxt_prev.replace(cs)
                        && let Some(rate) = winsensors::ctxt_rate(prev_cs, cs, wide)
                    {
                        s.set_f(ctxt_id, 1, rate);
                    }
                } else if self.ctxt_prev.is_none() {
                    self.ctxt_prev = Some(cs);
                }
            }
            self.perf_prev = Some(cur);
        } else {
            self.perf_prev = None;
            self.ctxt_prev = None;
        }
    }

    /// (size, in use) of all page files, bytes.
    pub(super) fn pagefiles(&mut self, page_size: u64) -> Option<(u64, u64)> {
        if self.pf_buf.is_empty() {
            self.pf_buf.resize(512, 0);
        }
        let mut ret = 0u32;
        for _ in 0..2 {
            let cap = (self.pf_buf.len() * 8) as u32;
            // SAFETY: pf_buf holds len*8 bytes, 8-aligned.
            let st = unsafe { NtQuerySystemInformation(PAGE_FILE_INFORMATION, self.pf_buf.as_mut_ptr().cast(), cap, &mut ret) };
            if st == STATUS_INFO_LENGTH_MISMATCH && ret > cap && ret <= 65_536 {
                self.pf_buf.resize((ret as usize).div_ceil(8), 0);
                continue;
            }
            if st != 0 {
                return None;
            }
            let n = (ret as usize).min(self.pf_buf.len() * 8);
            // SAFETY: pf_buf holds len*8 initialized bytes.
            let bytes = unsafe { std::slice::from_raw_parts(self.pf_buf.as_ptr().cast::<u8>(), n) };
            return Some(winsensors::parse_pagefiles(bytes, page_size));
        }
        None
    }

    pub(super) fn sample_disks(&mut self, s: &mut Sample, dt: f64, stat30_dt: Option<f64>) {
        for d in &mut self.disks {
            let Some(p) = d.with_handle(disk_perf).flatten() else {
                d.prev = None;
                d.io_prev = None;
                continue;
            };
            let cur = [p.BytesRead as u64, p.BytesWritten as u64, p.IdleTime as u64, p.QueryTime as u64];
            if let Some(o) = d.prev
                && dt > 0.0
            {
                s.set_f(d.ids[0], 1, kib_per_s(cur[0].saturating_sub(o[0]), dt));
                s.set_f(d.ids[1], 1, kib_per_s(cur[1].saturating_sub(o[1]), dt));
                let q = cur[3].saturating_sub(o[3]);
                if q > 0 {
                    let idle = cur[2].saturating_sub(o[2]).min(q);
                    s.set_f(d.ids[2], 1, 100.0 * (q - idle) as f64 / q as f64);
                }
            }
            d.prev = Some(cur);
            let io_cur = [u64::from(p.ReadCount), u64::from(p.WriteCount), (p.ReadTime.max(0) as u64).saturating_add(p.WriteTime.max(0) as u64)];
            if let Some(wide) = stat30_dt {
                if let Some(prev_io) = d.io_prev.replace(io_cur)
                    && let Some((rio, wio, await_ms)) = winsensors::disk_io_since(io_cur, prev_io, wide)
                {
                    s.set_f(d.io_ids[0], 10, rio);
                    s.set_f(d.io_ids[1], 10, wio);
                    if let Some(ms) = await_ms {
                        s.set_f(d.io_ids[2], 100, ms);
                    }
                }
            } else if d.io_prev.is_none() {
                d.io_prev = Some(io_cur);
            }
        }
    }

    /// Every known interface by its LUID (`GetIfEntry2`, stack-allocated, zero
    /// kernel table copy) on 1 Hz ticks; full `GetIfTable2` only on startup
    /// and 60 s rescan, reusing the returned table rows directly to avoid
    /// redundant `GetIfEntry2` calls on rescan ticks.
    pub(super) fn sample_nets(&mut self, reg: &mut Registry, s: &mut Sample, dt: f64, rescan: bool, stat30_dt: Option<f64>) {
        if rescan && self.scan_and_sample_nets(reg, s, dt, stat30_dt) {
            return;
        }
        for n in &mut self.nets {
            if n.suppressed || n.absent {
                n.seen = false;
                n.prev = None;
                n.prev_detail = None;
                n.err_held = [None; 4];
                continue;
            }
            // SAFETY: plain data; all zeroes is a valid MIB_IF_ROW2.
            let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
            row.InterfaceLuid = n.luid;
            // SAFETY: row is a MIB_IF_ROW2 with its LUID set.
            let rc = unsafe { GetIfEntry2(&mut row) };
            if rc != 0 {
                n.seen = false;
                n.prev = None;
                n.prev_detail = None;
                n.err_held = [None; 4];
                if rc == ERROR_FILE_NOT_FOUND {
                    n.absent = true;
                }
                continue;
            }
            n.seen = true;
            super::super::set_net(s, &n.ids, &mut n.prev, row.InOctets, row.OutOctets, dt);
            record_net_detail(s, n, &row, stat30_dt);
        }
    }

    /// Physical adapters (Ethernet, Wi-Fi, mobile broadband), Tailscale and
    /// other VPN tunnels that carried traffic; filter drivers
    /// and virtual switches are skipped. Also records counters directly from
    /// the returned table rows so rescan ticks make zero extra `GetIfEntry2`
    /// calls.
    pub(super) fn scan_and_sample_nets(&mut self, reg: &mut Registry, s: &mut Sample, dt: f64, stat30_dt: Option<f64>) -> bool {
        let mut t: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        // SAFETY: GetIfTable2 allocates the table; freed below.
        if unsafe { GetIfTable2(&mut t) } != 0 || t.is_null() {
            return false;
        }
        // SAFETY: the table holds NumEntries rows.
        let rows = unsafe { std::slice::from_raw_parts((*t).Table.as_ptr(), (*t).NumEntries as usize) };
        let hyperv_macs: Vec<&[u8]> = rows
            .iter()
            .filter(|r| (r.InterfaceAndOperStatusFlags & 1 != 0) && (r.InterfaceAndOperStatusFlags & 2 == 0) && r.Type == 6)
            .filter(|r| is_hyperv_master_wide(&r.Description))
            .filter_map(|r| mac_bytes(r.PhysicalAddressLength, &r.PhysicalAddress))
            .collect();
        for n in &mut self.nets {
            n.suppressed = false;
            n.seen = false;
            n.absent = true;
        }
        for r in rows {
            let hw = r.InterfaceAndOperStatusFlags & 1 != 0;
            let filter = r.InterfaceAndOperStatusFlags & 2 != 0;
            let is_tailscale = winsensors::wide_starts_with_ascii_ci(&r.Alias, b"tailscale");
            let paired_vf =
                !is_tailscale && hw && !filter && r.Type == 6 && is_paired_vf_wide(&r.Description, r.PhysicalAddressLength, &r.PhysicalAddress, &hyperv_macs);
            if let Some(n) = self.nets.iter_mut().find(|n| n.luid == r.InterfaceLuid) {
                n.absent = false;
                n.index = r.InterfaceIndex;
                set_net_suppressed(n, paired_vf);
                if !n.suppressed {
                    n.seen = true;
                    super::super::set_net(s, &n.ids, &mut n.prev, r.InOctets, r.OutOctets, dt);
                    record_net_detail(s, n, r, stat30_dt);
                } else {
                    n.prev_detail = None;
                    n.err_held = [None; 4];
                }
                continue;
            }
            if paired_vf {
                continue;
            }
            let kind = if is_tailscale {
                "tailscale"
            } else {
                let octets = r.InOctets.saturating_add(r.OutOctets);
                // IfOperStatusUp
                let up = r.OperStatus == 1;
                let Some(k) = winsensors::net_kind(hw, filter, r.Type, &crate::win::from_wide(&r.Description), octets, up) else { continue };
                k
            };
            if self.nets.len() == MAX_NETS {
                // one that is gone makes room
                let Some(gone) = self.nets.iter().position(|n| n.absent && !rows.iter().any(|r| r.InterfaceLuid == n.luid)) else {
                    if !self.nets_over {
                        crate::elog!("this machine has more interfaces than the {MAX_NETS} bedside records; the rest are left out");
                    }
                    self.nets_over = true;
                    continue;
                };
                self.nets.swap_remove(gone);
            }
            let alias = crate::win::from_wide(&r.Alias);
            let mut name = net_name(&alias);
            if self.nets.iter().any(|n| n.name == name) {
                name = format!("{name}-{}", r.InterfaceIndex);
            }
            let ids = super::super::net_ids(reg, &name);
            let detail = matches!(kind, "ether" | "wifi").then(|| super::super::parse::NET_DETAIL.map(|k| reg.add(&format!("n.{name}.{k}"), 100)));
            let mut prev = None;
            super::super::set_net(s, &ids, &mut prev, r.InOctets, r.OutOctets, dt);
            let prev_detail = detail.map(|_| net_detail_counters(r));
            self.nets.push(Net {
                luid: r.InterfaceLuid,
                index: r.InterfaceIndex,
                name,
                kind,
                ids,
                prev,
                detail,
                prev_detail,
                err_held: [None; 4],
                seen: true,
                absent: false,
                suppressed: false,
            });
        }
        for n in &mut self.nets {
            if n.absent {
                n.prev = None;
                n.prev_detail = None;
                n.err_held = [None; 4];
            }
        }
        // SAFETY: allocated by GetIfTable2.
        unsafe { FreeMibTable(t.cast()) };
        true
    }

    /// System-wide TCP stats (`tcp.estab`, `tcp.retrans`, `tcp.active`,
    /// `tcp.passive`) every 30 s via unprivileged `GetTcpStatisticsEx` (IPv4 + IPv6).
    pub(super) fn sample_tcp(&mut self, reg: &mut Registry, s: &mut Sample, stat30_dt: Option<f64>, first: bool) {
        if !first && stat30_dt.is_none() {
            return;
        }
        let Some((estab, cur)) = query_tcp_stats() else {
            self.tcp_prev = None;
            return;
        };
        let ids = *self
            .tcp_ids
            .get_or_insert_with(|| [reg.add("tcp.estab", 1), reg.add("tcp.retrans", 100), reg.add("tcp.active", 100), reg.add("tcp.passive", 100)]);
        s.set(ids[0], i64::from(estab));
        if let Some(wide) = stat30_dt {
            if let Some(prev) = self.tcp_prev.replace(cur)
                && let Some((retrans, active, passive)) = winsensors::tcp_rates_since(prev, cur, wide)
            {
                s.set_f(ids[1], 100, retrans);
                s.set_f(ids[2], 100, active);
                s.set_f(ids[3], 100, passive);
            }
        } else if self.tcp_prev.is_none() {
            self.tcp_prev = Some(cur);
        }
    }

    /// True when a GPU that should answer did not.
    pub(super) fn sample_gpus(&mut self, s: &mut Sample, dt: f64, slow_tick: bool, medium_tick: bool) -> bool {
        let mut lost = false;
        if let Some(nv) = &mut self.nv {
            for i in 0..nv.n() {
                let Some(mut g) = nv.read_paced(i, slow_tick, medium_tick || slow_tick) else { continue };
                if g.dead() {
                    lost = true;
                    continue;
                }
                if medium_tick || slow_tick {
                    self.nv_mem[i] = (g.mem_used, g.mem_total);
                } else {
                    (g.mem_used, g.mem_total) = self.nv_mem[i];
                }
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
                let ids = self.nv_ids[i];
                let set = |s: &mut Sample, k: usize, v: Option<i64>| {
                    if let Some(v) = v {
                        s.set(ids[k], v);
                    }
                };
                set(s, 0, g.util.filter(|&v| v <= 100).map(i64::from));
                set(s, 1, g.mem_util.map(i64::from));
                set(s, 2, g.mem_used.map(|v| (v >> 20) as i64));
                set(s, 3, g.mem_total.map(|v| (v >> 20) as i64));
                if let Some(v) = g.power_w {
                    s.set_f(ids[4], 10, v);
                }
                if let Some(v) = g.limit_w {
                    s.set_f(ids[5], 1, v);
                }
                set(s, 6, g.temp.map(i64::from));
                set(s, 7, g.sm_mhz.map(i64::from));
                set(s, 8, g.mem_mhz.map(i64::from));
                set(s, 9, g.reasons.map(|v| (v & 0x7fff_ffff) as i64));
                set(s, 10, g.fan.map(i64::from));
                set(s, 11, g.pstate.map(i64::from));
                set(s, 12, g.enc.map(i64::from));
                set(s, 13, g.dec.map(i64::from));
            }
        }
        if let Some(gg) = &mut self.generic_gpu {
            let read_mem = medium_tick || slow_tick;
            for (k, &(_, ids)) in self.generic_gpu_ids.iter().enumerate() {
                let st = gg.sample(k, dt, read_mem);
                wingpu::apply_generic_sample(s, ids, st);
                if let Some(&(enc_id, dec_id)) = self.generic_gpu_enc_dec.get(k) {
                    if let (Some(id), Some(v)) = (enc_id, st.enc) {
                        s.set(id, i64::from(v));
                    }
                    if let (Some(id), Some(v)) = (dec_id, st.dec) {
                        s.set(id, i64::from(v));
                    }
                }
                if let Some(&Some(id)) = self.generic_gpu_sm.get(k)
                    && let Some(mhz) = st.sm_mhz
                {
                    s.set(id, i64::from(mhz));
                }
            }
            lost |= gg.lost();
        }
        if let (Some(npu), Some(ids)) = (&mut self.npu, self.npu_ids) {
            let st = npu.sample(dt, medium_tick || slow_tick);
            wingpu::apply_generic_sample(s, ids, st);
        }
        lost
    }

    pub(super) fn sample_drive_temps(&mut self, reg: &mut Registry, s: &mut Sample, medium_tick: bool) {
        for d in &mut self.disks {
            if medium_tick && d.temp_supported != Some(false) {
                let mut slot = d.temps.take().unwrap_or_default();
                let ok = match d.with_handle(|h| winsensors::query_drive_temps_into(h, &mut slot)) {
                    Some(ok) => ok,
                    None => {
                        slot.sensors.clear();
                        false
                    }
                };
                d.temps = Some(slot);
                if ok {
                    d.temp_supported = Some(true);
                    if d.temp_id.is_none() {
                        d.temp_id = Some(reg.add(&format!("t.{}", d.name), 1));
                    }
                } else {
                    if d.temp_supported.is_none() {
                        d.temp_supported = Some(false);
                    }
                    if d.temp_id.is_none() {
                        d.temps = None;
                    }
                }
            }
            let temp = d.temps.as_ref().and_then(DriveTemps::primary_temp).or_else(|| self.storage_health.smart_temp(&d.name).map(f64::from));
            if let Some(temp) = temp {
                let tid = *d.temp_id.get_or_insert_with(|| reg.add(&format!("t.{}", d.name), 1));
                s.set_f(tid, 1, temp);
            }
        }
    }

    pub(super) fn apply_slow_snap(&mut self, snap: WinSlowSnap, on_battery: bool) -> bool {
        if self.queries_using_helper != snap.perf.using_helper || self.queries_access_denied != snap.perf.access_denied {
            self.queries_using_helper = snap.perf.using_helper;
            self.queries_access_denied = snap.perf.access_denied;
            self.smart_info_dirty = true;
        }
        if let Some(zones) = snap.perf.zones {
            self.last_zones_ns = snap.perf.zones_ns;
            match zones {
                Some((order, data)) => {
                    self.readings.update(&data, &order, on_battery);
                }
                None => self.readings.clear_zones(),
            }
        }
        if let Some(energy) = snap.perf.energy {
            self.last_energy_ns = snap.perf.energy_ns;
            match energy {
                Some((order, data)) => {
                    self.readings.update(&data, &order, on_battery);
                    if snap.perf.energy_direct {
                        if self.readings.has_recognized_energy_instances() {
                            self.energy_empty_streak = 0;
                        } else {
                            self.energy_empty_streak = self.energy_empty_streak.saturating_add(1);
                            if self.energy_empty_streak >= 3 {
                                self.energy_unused = true;
                            }
                        }
                    }
                }
                None => self.readings.clear_energy(),
            }
        }
        let got_actual = match snap.perf.freq {
            Some(Some((order, data))) => {
                self.last_freq_ns = snap.perf.freq_ns;
                if snap.perf.combined_rates {
                    self.last_energy_ns = snap.perf.freq_ns;
                }
                let mhz = if snap.perf.combined_rates {
                    self.readings.update_combined_rates(&data, &order, on_battery)
                } else {
                    self.readings.update(&data, &order, on_battery)
                };
                if let Some(v) = mhz {
                    self.mhz_last = Some(v);
                    self.last_actual_ns = snap.perf.freq_ns.max(1);
                    true
                } else {
                    false
                }
            }
            Some(None) => {
                self.last_freq_ns = snap.perf.freq_ns;
                self.readings.clear_freq();
                false
            }
            None => false,
        };
        if let Some(w) = snap.wifi {
            self.wifi_last = w;
            self.last_wifi_ns = snap.wifi_ns;
        }
        if let Some(b) = snap.batt {
            self.batt_w_last = b.as_ref().and_then(|x| x.watts);
            self.batt_t_last = b.as_ref().and_then(|x| x.temp);
            self.batt_sensor = b;
            self.batt_sensor_ns = snap.batt_ns;
        }
        got_actual
    }

    /// Clear cached slow-worker readings if the worker stalls past each
    /// probe's grace window so the daemon never publishes stale telemetry as live.
    pub(super) fn expire_stale_slow(&mut self, now_ns: u64) {
        const RATE_GRACE_NS: u64 = 15_000_000_000;
        const ZONES_GRACE_NS: u64 = 30_000_000_000;
        const SLOW_DEV_GRACE_NS: u64 = 45_000_000_000;
        if self.last_freq_ns != 0 && now_ns.saturating_sub(self.last_freq_ns) >= RATE_GRACE_NS {
            self.readings.clear_freq();
            self.last_freq_ns = 0;
        }
        if !self.energy_unused && self.last_energy_ns != 0 && now_ns.saturating_sub(self.last_energy_ns) >= RATE_GRACE_NS {
            self.readings.clear_energy();
            self.last_energy_ns = 0;
        }
        if self.last_zones_ns != 0 && now_ns.saturating_sub(self.last_zones_ns) >= ZONES_GRACE_NS {
            self.readings.clear_zones();
            self.last_zones_ns = 0;
        }
        if self.last_wifi_ns != 0 && now_ns.saturating_sub(self.last_wifi_ns) >= SLOW_DEV_GRACE_NS {
            self.wifi_last = None;
            self.last_wifi_ns = 0;
        }
        if self.batt_sensor_ns != 0 && now_ns.saturating_sub(self.batt_sensor_ns) >= SLOW_DEV_GRACE_NS {
            self.batt_w_last = None;
            self.batt_t_last = None;
            self.batt_sensor = None;
            self.batt_sensor_ns = 0;
        }
    }

    pub(super) fn write_wifi(&mut self, reg: &mut Registry, s: &mut Sample) {
        if let Some(w) = self.wifi_last {
            let ids = *self.wifi_ids.get_or_insert_with(|| [reg.add("wifi.rssi", 1), reg.add("wifi.rate", 10)]);
            if let Some(rssi) = w.rssi_dbm {
                s.set(ids[0], i64::from(rssi));
            }
            if let Some(rate) = w.rate_mbps {
                s.set_f(ids[1], 10, super::super::parse::quantize_wifi_rate(rate));
            }
        }
    }

    pub(super) fn sample_battery_fast(&self, s: &mut Sample) -> Option<SystemPowerFallback> {
        let ids = self.batt_ids?;
        let mut ps = SYSTEM_POWER_STATUS::default();
        // SAFETY: valid out-pointer.
        let ok = unsafe { GetSystemPowerStatus(&mut ps) } != 0;
        if ok {
            if ps.BatteryLifePercent <= 100 {
                s.set(ids[0], ps.BatteryLifePercent as i64);
            }
            if ps.ACLineStatus <= 1 {
                s.set(ids[1], ps.ACLineStatus as i64);
            }
            if ps.BatteryLifeTime != u32::MAX && ps.ACLineStatus == 0 {
                s.set(ids[2], (ps.BatteryLifeTime / 60) as i64);
            }
        }
        (ok && ps.BatteryFlag != 128 && ps.BatteryFlag != 255).then_some(SystemPowerFallback {
            ac_line: ps.ACLineStatus,
            battery_flag: ps.BatteryFlag,
            life_pct: ps.BatteryLifePercent,
            life_secs: ps.BatteryLifeTime,
        })
    }

    pub(super) fn write_battery_slow(&mut self, reg: &mut Registry, s: &mut Sample) {
        if self.batt_ids.is_none() {
            return;
        }
        if let Some(w) = self.batt_w_last {
            let id = *self.batt_w_id.get_or_insert_with(|| reg.add("batt.w", 10));
            s.set_f(id, 10, w);
        }
        if let Some(t) = self.batt_t_last {
            let id = *self.batt_t_id.get_or_insert_with(|| reg.add("t.batt", 1));
            s.set_f(id, 1, t);
        }
    }

    pub(crate) fn has_sensors(&self) -> bool {
        self.readings.has_sensors()
            || self.rapl.latest().is_some()
            || self.nv.is_some()
            || self.batt_ids.is_some()
            || self.power_policy.0.is_some()
            || self.power_policy.1.is_some()
            || self.disks.iter().any(|d| d.temps.as_ref().is_some_and(|t| !t.sensors.is_empty()))
            || self.storage_health.has_sensors()
    }

    /// Thermal zones, power rails, per-core clocks, power plan/mode, drives,
    /// NVIDIA GPU sensors and battery details (`IOCTL_BATTERY_*` with `GetSystemPowerStatus` fallback).
    pub fn sensor_list(&mut self, reg: &Registry, s: &Sample, out: &mut String) {
        self.readings.write_sensors(out);
        self.readings.write_rapl(self.rapl.latest(), out);
        self.readings.write_core_clocks(&self.cpu_clusters, out);
        let now_ns = sys::mono_ns();
        if self.power_policy_ns == 0 || now_ns.saturating_sub(self.power_policy_ns) >= 2_000_000_000 {
            self.power_policy = winsensors::query_power_policy();
            self.power_policy_ns = now_ns;
        }
        if let Some(plan) = &self.power_policy.0 {
            crate::sensors::write_text(out, "power", "Power Plan", plan);
        }
        if let Some(mode) = self.power_policy.1 {
            crate::sensors::write_text(out, "power", "Power Mode", mode);
        }
        let sval = |id: u32| super::super::sval(reg, s, id);
        for d in &self.disks {
            if let Some(t) = &d.temps {
                t.write_sensors(&d.name, out);
            }
        }
        if let Some(nv) = &self.nv {
            for (i, &ids) in self.nv_ids.iter().enumerate().take(nv.n()) {
                let name = nv.dev_name(i);
                crate::sensors::write_row(out, "gpu", &format!("{name} Die"), "C", sval(ids[6]), None);
                crate::sensors::write_row(out, "gpu", &format!("{name} Fan"), "%", sval(ids[10]), Some(100.0));
                crate::sensors::write_row(out, "gpu", &format!("{name} Power"), "W", sval(ids[4]), sval(ids[5]));
            }
        }
        if self.batt_ids.is_some() {
            let now_ns = sys::mono_ns();
            let on_battery = self.batt_ids.is_some_and(|ids| s.get(ids[1]) == 0);
            if let Some(snap) = self.slow_poller.take_ready() {
                self.apply_slow_snap(snap, on_battery);
            }
            if self.batt_sensor_ns == 0 || now_ns.saturating_sub(self.batt_sensor_ns) >= 2_000_000_000 {
                self.slow_poller.request(WinSlowReq { poll_batt: Some(read_system_power_fallback()), ..Default::default() });
            }
            if let Some(b) = &self.batt_sensor {
                b.write(out);
            }
        }
        self.storage_health
            .write_sensors_skip_temps(out, |dev| self.disks.iter().any(|d| d.name == dev && d.temps.as_ref().is_some_and(DriveTemps::has_composite)));
    }
}

pub(super) fn net_detail_counters(r: &MIB_IF_ROW2) -> [u64; 6] {
    [r.InUcastPkts.saturating_add(r.InNUcastPkts), r.OutUcastPkts.saturating_add(r.OutNUcastPkts), r.InErrors, r.OutErrors, r.InDiscards, r.OutDiscards]
}

pub(super) fn record_net_detail(s: &mut Sample, n: &mut Net, r: &MIB_IF_ROW2, stat30_dt: Option<f64>) {
    let Some(ids) = n.detail else { return };
    if let Some(wide) = stat30_dt {
        let cur = net_detail_counters(r);
        if let Some(prev) = n.prev_detail.replace(cur)
            && let Some(rates) = winsensors::net_detail_rates(prev, cur, wide)
        {
            s.set_f(ids[0], 100, rates[0]);
            s.set_f(ids[1], 100, rates[1]);
            for k in 0..4 {
                n.err_held[k] = Some(rates[k + 2]);
                s.set_f(ids[k + 2], 100, rates[k + 2]);
            }
        }
    } else {
        if n.prev_detail.is_none() {
            n.prev_detail = Some(net_detail_counters(r));
        }
        for (k, v) in n.err_held.iter().enumerate() {
            if let Some(rate) = v {
                s.set_f(ids[k + 2], 100, *rate);
            }
        }
    }
}

/// Summed IPv4 + IPv6 TCP stats from `GetTcpStatisticsEx`:
/// `(estab, [retrans, active, passive])`.
pub(super) fn query_tcp_stats() -> Option<(u32, [u32; 3])> {
    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    let mut ok_any = false;
    let mut estab = 0u32;
    let mut retrans = 0u32;
    let mut active = 0u32;
    let mut passive = 0u32;
    for af in [AF_INET, AF_INET6] {
        let mut st = MIB_TCPSTATS_LH::default();
        // SAFETY: st is a valid MIB_TCPSTATS_LH out-pointer.
        if unsafe { GetTcpStatisticsEx(&mut st, af) } == 0 {
            ok_any = true;
            estab = estab.saturating_add(st.dwCurrEstab);
            retrans = retrans.wrapping_add(st.dwRetransSegs);
            active = active.wrapping_add(st.dwActiveOpens);
            passive = passive.wrapping_add(st.dwPassiveOpens);
        }
    }
    ok_any.then_some((estab, [retrans, active, passive]))
}

pub(super) fn read_system_power_fallback() -> Option<SystemPowerFallback> {
    let mut ps = SYSTEM_POWER_STATUS::default();
    // SAFETY: valid out-pointer.
    if unsafe { GetSystemPowerStatus(&mut ps) } == 0 || ps.BatteryFlag == 128 || ps.BatteryFlag == 255 {
        return None;
    }
    Some(SystemPowerFallback { ac_line: ps.ACLineStatus, battery_flag: ps.BatteryFlag, life_pct: ps.BatteryLifePercent, life_secs: ps.BatteryLifeTime })
}

pub(super) fn disk_perf(h: HANDLE) -> Option<DISK_PERFORMANCE> {
    let mut p = DISK_PERFORMANCE::default();
    let mut ret = 0u32;
    // SAFETY: p is a DISK_PERFORMANCE-sized out-buffer.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_PERFORMANCE,
            std::ptr::null_mut(),
            0,
            (&mut p as *mut DISK_PERFORMANCE).cast(),
            std::mem::size_of::<DISK_PERFORMANCE>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(p)
}

pub(super) type FnQueryEx = unsafe extern "system" fn(u32, *const std::ffi::c_void, u32, *mut std::ffi::c_void, u32, *mut u32) -> i32;

/// ntdll's NtQuerySystemInformationEx (Windows 7 and later). ntdll is in
/// every process and never unloaded.
pub(super) fn load_query_ex() -> Option<FnQueryEx> {
    let name = crate::win::wide("ntdll.dll");
    // SAFETY: a NUL-terminated name looked up in System32 only; the symbol
    // has the signature above.
    unsafe {
        let lib = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if lib.is_null() { None } else { crate::sys::dlsym(lib, c"NtQuerySystemInformationEx") }
    }
}

pub(super) fn active_processor_count() -> usize {
    // SAFETY: no memory arguments.
    (unsafe { GetActiveProcessorCount(0xFFFF) } as usize).clamp(1, MAX_CORES)
}

/// Non-zero hardware address bytes of an interface row.
pub(super) fn mac_bytes(len: u32, addr: &[u8]) -> Option<&[u8]> {
    let n = (len as usize).min(addr.len());
    (n > 0 && addr[..n].iter().any(|&b| b != 0)).then_some(&addr[..n])
}

/// Zero-alloc UTF-16 check for a Hyper-V synthetic NIC that teams with an SR-IOV / MANA VF.
pub(super) fn is_hyperv_master_wide(desc: &[u16]) -> bool {
    winsensors::wide_starts_with_ascii_ci(desc, b"microsoft hyper-v network adapter")
}

/// Zero-alloc UTF-16 check for an Azure / Hyper-V SR-IOV VF adapter sharing a Hyper-V master's MAC.
pub(super) fn is_paired_vf_wide(desc: &[u16], len: u32, addr: &[u8], hyperv_macs: &[&[u8]]) -> bool {
    !is_hyperv_master_wide(desc) && mac_bytes(len, addr).is_some_and(|m| hyperv_macs.contains(&m))
}

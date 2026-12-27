use super::*;

/// Maximum top CPU and top RSS candidates inspected for Linux DRM `fdinfo`
/// during a periodic `snapshot_top` pass (in addition to every PID already
/// known to hold DRM FDs or already reporting GPU usage).
#[cfg(target_os = "linux")]
pub(super) const DRM_CANDIDATES: usize = 48;

impl Scanner {
    /// The start time of `list[i]`'s process (0: unknown), and whether its
    /// cached name, user and arguments can be used: same process, younger
    /// than its ttl (8-12 scans, staggered by pid), with arguments when
    /// asked for (Linux: and the name still the same; it changes at exec).
    pub(super) fn meta_hit(&self, i: usize, args: bool, need_cgroup: bool) -> (u64, bool) {
        let pid = self.list[i].pid;
        let start = self.prev.get(&pid).map_or(0, |v| v.start);
        let ttl = 8 + (pid as u32 % 5);
        let hit = start != 0
            && self.meta.get(&pid).is_some_and(|m| {
                m.start == start
                    && self.scan_gen.wrapping_sub(m.epoch) < ttl
                    && (!args || m.args.is_some())
                    && (!sys::IS_LINUX || (m.name == self.list[i].name && (!need_cgroup || m.cgroup.is_some())))
            });
        (start, hit)
    }

    /// Select top CPU, GPU, and memory processes from the latest scan
    /// without reading command-line args or spawning external helpers.
    pub fn snapshot_top(&mut self, max_rows: usize, now_ns: u64) -> Vec<crate::proto::top_procs::TopProc> {
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            let candidates: Vec<usize> = if self.list.len() <= DRM_CANDIDATES {
                (0..self.list.len()).filter(|&i| self.list[i].mem.is_some_and(|m| m > 0)).collect()
            } else {
                let mut c = Vec::with_capacity(DRM_CANDIDATES * 2 + 16);
                for (i, p) in self.list.iter().enumerate() {
                    if p.mem.is_none_or(|m| m == 0) {
                        continue;
                    }
                    let start = self.prev.get(&p.pid).map_or(0, |v| v.start);
                    if drm.has_known_drm(p.pid, start) || p.gpu.is_some() || p.gpu_mem.is_some() {
                        c.push(i);
                    }
                }
                for key in [Key::Cpu, Key::Mem] {
                    for i in top_n(&self.list, key, DRM_CANDIDATES) {
                        if self.list[i].mem.is_some_and(|m| m > 0) {
                            c.push(i);
                        }
                    }
                }
                c.sort_unstable();
                c.dedup();
                c
            };
            for i in candidates {
                let p = &mut self.list[i];
                let start = self.prev.get(&p.pid).map_or(0, |v| v.start);
                if let Some(g) = drm.sample_pid_once(p.pid, start, now_ns, self.scan_gen) {
                    let mut merged = crate::procgpu::PidGpu { gpu: p.gpu, vram: p.gpu_mem };
                    merged.merge(g);
                    p.gpu = merged.gpu;
                    p.gpu_mem = merged.vram;
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = now_ns;

        let cap = max_rows.clamp(1, crate::proto::top_procs::MAX_ROWS_PER_SNAPSHOT);
        let mut chosen: Vec<usize> = Vec::with_capacity(cap);
        fn push_unique(chosen: &mut Vec<usize>, cap: usize, idx: usize) {
            if chosen.len() < cap && !chosen.contains(&idx) {
                chosen.push(idx);
            }
        }

        let cpu_quota = cap.div_ceil(2);
        let mut by_cpu: Vec<usize> = (0..self.list.len()).filter(|&i| self.list[i].cpu.is_some_and(|c| c > 0.1)).collect();
        by_cpu.sort_by(|&a, &b| self.list[b].cpu.unwrap_or(0.0).total_cmp(&self.list[a].cpu.unwrap_or(0.0)));
        for &i in by_cpu.iter().take(cpu_quota) {
            push_unique(&mut chosen, cap, i);
        }

        let mut by_gpu: Vec<usize> =
            (0..self.list.len()).filter(|&i| self.list[i].gpu.is_some_and(|g| g > 0.5) || self.list[i].gpu_mem.is_some_and(|m| m > 0)).collect();
        by_gpu.sort_by(|&a, &b| {
            self.list[b]
                .gpu
                .unwrap_or(0.0)
                .total_cmp(&self.list[a].gpu.unwrap_or(0.0))
                .then_with(|| self.list[b].gpu_mem.unwrap_or(0).cmp(&self.list[a].gpu_mem.unwrap_or(0)))
        });
        for &i in by_gpu.iter().take(2) {
            push_unique(&mut chosen, cap, i);
        }

        let disk_quota = if cap >= 3 { (cap / 4).clamp(1, 2) } else { 0 };
        if disk_quota > 0 {
            let disk_of = |i: usize| self.list[i].rd.unwrap_or(0.0) + self.list[i].wr.unwrap_or(0.0);
            let mut by_disk: Vec<usize> = (0..self.list.len()).filter(|&i| disk_of(i) > 0.0).collect();
            by_disk.sort_by(|&a, &b| disk_of(b).total_cmp(&disk_of(a)));
            for &i in by_disk.iter().take(disk_quota) {
                push_unique(&mut chosen, cap, i);
            }
        }

        for i in top_n(&self.list, Key::Mem, cap) {
            if chosen.len() >= cap {
                break;
            }
            if self.list[i].mem.is_some_and(|m| m > 0) {
                push_unique(&mut chosen, cap, i);
            }
        }
        if chosen.len() < cap {
            for i in top_n(&self.list, Key::Cpu, cap) {
                push_unique(&mut chosen, cap, i);
            }
        }

        let mut out = Vec::with_capacity(chosen.len());
        for &i in &chosen {
            let pid = self.list[i].pid;
            let (start, hit) = self.meta_hit(i, false, false);
            let mut user = if hit { self.meta[&pid].user.clone() } else { String::new() };
            #[cfg(target_os = "macos")]
            if hit && self.list[i].name.is_empty() && !self.meta[&pid].name.is_empty() {
                self.list[i].set_name(self.meta[&pid].name.as_bytes());
            }
            if !hit {
                #[cfg(target_os = "linux")]
                {
                    let mut pbuf = [0u8; 12];
                    let pbytes = fmt_pid_bytes(&mut pbuf, pid);
                    let mut sb = [0u8; 2048];
                    if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/status", &mut sb))
                        && let Some(uid) = parse_status_uid(&sb[..k])
                    {
                        user = self.users.name(uid).to_string();
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    let m = mac_meta(pid, None);
                    if !m.name.is_empty() {
                        self.list[i].name = m.name;
                    }
                    if let Some((uid, ppid, state)) = m.ids {
                        user = self.users.name(uid).to_string();
                        self.list[i].ppid = ppid;
                        self.list[i].state = state;
                    }
                }
                #[cfg(windows)]
                {
                    user = crate::win::procs::user_of(pid as u32).unwrap_or_default();
                }
                if start != 0 {
                    self.meta.insert(
                        pid,
                        ProcMeta {
                            start,
                            epoch: self.scan_gen,
                            ppid: self.list[i].ppid,
                            state: self.list[i].state,
                            name: self.list[i].name.clone(),
                            user: user.clone(),
                            args: None,
                            cgroup: None,
                            bundle: None,
                        },
                    );
                }
            }

            let p = &self.list[i];
            let mut tp = crate::proto::top_procs::TopProc::new(p.pid, &user, &p.name);
            tp.cpu = p.cpu.filter(|v| v.is_finite() && *v >= 0.0);
            tp.mem = p.mem;
            tp.rd = p.rd.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v.round() as u64);
            tp.wr = p.wr.filter(|v| v.is_finite() && *v >= 0.0).map(|v| v.round() as u64);
            tp.gpu = p.gpu.filter(|v| v.is_finite() && *v >= 0.0);
            tp.gpu_mem = p.gpu_mem;
            out.push(tp);
        }

        out.sort_by(|a, b| {
            b.cpu
                .unwrap_or(0.0)
                .total_cmp(&a.cpu.unwrap_or(0.0))
                .then_with(|| b.gpu.unwrap_or(0.0).total_cmp(&a.gpu.unwrap_or(0.0)))
                .then_with(|| b.mem.unwrap_or(0).cmp(&a.mem.unwrap_or(0)))
        });
        out
    }

    /// Close cached `/proc` file descriptors while retaining `prev` counters.
    pub fn release_fds(&mut self) {
        Self::close_fds(&mut self.prev, &mut self.open_fds);
        Self::close_fds(&mut self.next, &mut self.open_fds);
    }

    /// Answer: header, then the top `o.n` rows for `o.key`.
    pub fn write(&mut self, out: &mut String, o: Opts) {
        self.write_pids(out, o, &[]);
    }

    /// [`Scanner::write`] for the processes in `pids` only (none: every
    /// process), still sorted by `o.key` and at most `o.n`; the header
    /// says `pids=` how many were asked for. A pid the scan did not see
    /// (gone, or not readable) has no row.
    pub fn write_pids(&mut self, out: &mut String, o: Opts, pids: &[u32]) {
        self.write_pids_at(out, o, pids, sys::mono_ns());
    }

    pub(super) fn write_pids_at(&mut self, out: &mut String, o: Opts, pids: &[u32], now_ns: u64) {
        let top = if pids.is_empty() { top_n(&self.list, o.key, o.n.min(500)) } else { top_of(&self.list, o.key, o.n.min(500), pids) };
        self.write_head(out, o, if pids.is_empty() { None } else { Some(("pids", pids.len())) });
        self.write_rows(out, o, top, now_ns);
    }

    /// [`Scanner::write`] for the processes whose name or pid holds `text`;
    /// the header says `matches=` how many do. It looks at what every client
    /// is sent only: not at users or command lines, which are read for the
    /// rows of an answer, not for every process.
    pub fn write_named(&mut self, out: &mut String, o: Opts, text: &str) {
        // the names this scan left out (macOS), once per scan
        #[cfg(target_os = "macos")]
        for p in self.list.iter_mut().filter(|p| p.name.is_empty()) {
            match self.meta.get(&p.pid).filter(|m| self.prev.get(&p.pid).is_some_and(|v| v.start == m.start)) {
                Some(m) => p.set_name(m.name.as_bytes()),
                None => p.set_name(crate::appenergy::proc_name(p.pid).as_bytes()),
            }
        }
        let (top, all) = top_named(&self.list, o.key, o.n.min(500), text);
        self.write_head(out, o, Some(("matches", all)));
        self.write_rows(out, o, top, sys::mono_ns());
    }

    /// The answer's header; `sel`: what its rows were selected by.
    pub(super) fn write_head(&self, out: &mut String, o: Opts, sel: Option<(&str, usize)>) {
        let _ = write!(
            out,
            "sort={}\nkeys={}\nenergy={}\nprocs={}\nunreadable={}\nwindow={:.2}\ninterval={}\n\n",
            o.key.name(),
            self.keys_text(),
            if self.energy_est { "est" } else { "measured" },
            self.list.len() + self.unreadable,
            self.unreadable,
            self.window_s,
            self.period_ns / 1_000_000_000
        );
        #[cfg(target_os = "macos")]
        {
            // inserted before the blank line that ends the header
            out.pop();
            let _ = write!(out, "e12span={}\n\n", self.apps.ledger.span_s(sys::mono_ns()));
        }
        if let Some((what, n)) = sel {
            out.pop();
            let _ = write!(out, "{what}={n}\n\n");
        }
    }

    fn write_cached_row(&mut self, out: &mut String, i: usize, pid: i32, o: Opts) {
        let m = &self.meta[&pid];
        #[cfg(target_os = "macos")]
        {
            if self.list[i].name.is_empty() && !m.name.is_empty() {
                self.list[i].set_name(m.name.as_bytes());
            }
            if self.list[i].ppid == 0 {
                self.list[i].ppid = m.ppid;
            }
            if self.list[i].state == '\0' {
                self.list[i].state = m.state;
            }
        }
        #[cfg(windows)]
        let cg =
            self.win_svcs.get(&(pid as u32)).map(String::as_str).or_else(|| m.cgroup.as_ref().and_then(|c| c.as_deref()).filter(|s| !s.starts_with("svc:")));
        #[cfg(not(windows))]
        let cg = m.cgroup.as_ref().and_then(|c| c.as_deref());
        let raw_args = if o.args { m.args.as_deref().unwrap_or("") } else { "" };
        let bundle = if o.args { m.bundle.as_deref() } else { None };
        #[cfg(windows)]
        let svc_args: String;
        #[cfg(windows)]
        let args = if o.args
            && let Some(svc) = cg.and_then(|s| s.strip_prefix("svc:"))
            && (raw_args.is_empty() || self.list[i].name.eq_ignore_ascii_case("svchost"))
        {
            svc_args = if raw_args.is_empty() { svc.to_string() } else { format!("{svc} · {raw_args}") };
            svc_args.as_str()
        } else {
            raw_args
        };
        #[cfg(not(windows))]
        let args = raw_args;
        #[cfg(target_os = "macos")]
        {
            if self.list[i].threads == 0
                && let Some((thr, _)) = crate::collect::darwin::read_task_info(pid)
            {
                self.list[i].threads = thr;
            }
            self.list[i].e12 = self.apps.ledger.total(&self.list[i].name);
        }
        write_row(out, &self.list[i], &m.user, args, cg, bundle);
    }

    #[cfg(target_os = "linux")]
    fn read_linux_meta(&mut self, i: usize, pid: i32, start: u64, o: Opts) -> (String, String, Option<String>) {
        let mut user = String::new();
        let mut args = String::new();
        let mut cgroup = None;
        let mut pbuf = [0u8; 12];
        let pbytes = fmt_pid_bytes(&mut pbuf, pid);
        let mut sb = [0u8; 2048];
        if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/status", &mut sb))
            && let Some(uid) = parse_status_uid(&sb[..k])
        {
            user = self.users.name(uid).to_string();
        }
        if o.args {
            let mut cb = [0u8; 512];
            if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/cmdline", &mut cb)) {
                args = cmdline(&cb[..k], 512);
            }
        }
        // Reuse cached cgroup for the same `(pid, start)` when still
        // running the same executable (e.g. TTL refresh or args toggle)
        // so steady-state scans perform zero extra `/proc/<pid>/cgroup` opens.
        if start != 0
            && let Some(prev_meta) = self.meta.get(&pid)
            && prev_meta.start == start
            && prev_meta.name == self.list[i].name
            && let Some(cached) = &prev_meta.cgroup
        {
            cgroup = cached.clone();
        } else {
            let mut cgb = [0u8; 1024];
            if let Some(k) = self.proc_raw().and_then(|fd| read_at_parts(fd, pbytes, b"/cgroup", &mut cgb))
                && let Ok(text) = std::str::from_utf8(sys::utf8_prefix(&cgb[..k], k))
            {
                cgroup = crate::collect::cgroup::parse_proc_cgroup_label(text);
            }
        }
        (user, args, cgroup)
    }

    pub(super) fn write_rows(&mut self, out: &mut String, o: Opts, top: Vec<usize>, now_ns: u64) {
        // Linux DRM fdinfo (AMD/Intel): read on demand for the selected rows
        // only (requested pids for `p <pids>`, or top-N rows for unfiltered
        // `p`), at most once per scan_gen so repeated answers cost nothing.
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            for &i in &top {
                let pid = self.list[i].pid;
                let start = self.prev.get(&pid).map_or(0, |v| v.start);
                if let Some(g) = drm.sample_pid_once(pid, start, now_ns, self.scan_gen) {
                    let mut merged = crate::procgpu::PidGpu { gpu: self.list[i].gpu, vram: self.list[i].gpu_mem };
                    merged.merge(g);
                    self.list[i].gpu = merged.gpu;
                    self.list[i].gpu_mem = merged.vram;
                }
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = now_ns;
        #[cfg(target_os = "macos")]
        let helper_meta: HashMap<i32, crate::macos_helper::MetaRow, sys::FastBuildHasher> = if self.helper.is_active() {
            let missed: Vec<i32> = top.iter().filter(|&&i| !self.meta_hit(i, o.args, true).1).map(|&i| self.list[i].pid).collect();
            if missed.is_empty() { HashMap::default() } else { self.helper.meta(&missed, o.args).unwrap_or_default().into_iter().map(|r| (r.pid, r)).collect() }
        } else {
            HashMap::default()
        };
        #[cfg(windows)]
        let mut cmd_buf = Vec::new();
        #[cfg(windows)]
        {
            const WIN_SVCS_EVERY_NS: u64 = 10_000_000_000;
            if self.win_svcs_ns == 0 || now_ns.saturating_sub(self.win_svcs_ns) >= WIN_SVCS_EVERY_NS {
                self.win_svcs_ns = now_ns.max(1);
                match crate::win::procs::service_pids() {
                    Ok(map) => self.win_svcs = map,
                    Err(5) => {
                        self.win_svc_helper.try_connect();
                        if let Some(map) = self.win_svc_helper.query_services() {
                            self.win_svcs = map;
                        }
                    }
                    Err(_) => {}
                }
            }
        }
        for i in top {
            let pid = self.list[i].pid;
            let (start, hit) = self.meta_hit(i, o.args, true);
            if hit {
                self.write_cached_row(out, i, pid, o);
                continue;
            }
            #[cfg(windows)]
            let (user, args, cgroup) = {
                let cmd = if o.args {
                    crate::win::command_line(pid as u32, &mut cmd_buf).map(|a| sys::str_prefix(&a, 512).to_string()).unwrap_or_default()
                } else {
                    String::new()
                };
                // Keep `win_svcs` authoritative and cache only undecorated
                // command lines in `ProcMeta`; decorate `svchost` at write time.
                (crate::win::procs::user_of(pid as u32).unwrap_or_default(), cmd, None::<String>)
            };
            #[cfg(target_os = "linux")]
            let (user, args, cgroup) = self.read_linux_meta(i, pid, start, o);
            #[cfg(target_os = "macos")]
            let (mut user, mut args, cgroup) = (String::new(), String::new(), None::<String>);
            #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
            let mut bundle: Option<String> = None;
            #[cfg(target_os = "macos")]
            {
                if let Some(hm) = helper_meta.get(&pid) {
                    if !hm.name.is_empty() {
                        self.list[i].set_name(hm.name.as_bytes());
                    }
                    self.list[i].ppid = hm.ppid;
                    self.list[i].state = hm.state;
                    user = self.users.name(hm.uid).to_string();
                    if o.args {
                        args = hm.args.clone();
                        if !hm.bundle.is_empty() {
                            bundle = Some(hm.bundle.clone());
                        }
                    }
                } else {
                    let m = mac_meta(pid, o.args.then_some(&mut self.args_buf));
                    if !m.name.is_empty() {
                        self.list[i].name = m.name;
                    }
                    if let Some((uid, ppid, state)) = m.ids {
                        user = self.users.name(uid).to_string();
                        self.list[i].ppid = ppid;
                        self.list[i].state = state;
                    }
                    args = m.args;
                    if !m.bundle.is_empty() {
                        bundle = Some(m.bundle);
                    }
                }
                if self.list[i].threads == 0
                    && let Some((thr, _)) = crate::collect::darwin::read_task_info(pid)
                {
                    self.list[i].threads = thr;
                }
                self.list[i].e12 = self.apps.ledger.total(&self.list[i].name);
            }
            #[cfg(windows)]
            {
                let cg = self.win_svcs.get(&(pid as u32)).map(String::as_str);
                let svc_args: String;
                let shown_args = if o.args
                    && let Some(svc) = cg.and_then(|s| s.strip_prefix("svc:"))
                    && (args.is_empty() || self.list[i].name.eq_ignore_ascii_case("svchost"))
                {
                    svc_args = if args.is_empty() { svc.to_string() } else { format!("{svc} · {args}") };
                    svc_args.as_str()
                } else {
                    args.as_str()
                };
                write_row(out, &self.list[i], &user, shown_args, cg, bundle.as_deref());
            }
            #[cfg(not(windows))]
            write_row(out, &self.list[i], &user, &args, cgroup.as_deref(), bundle.as_deref());
            if start != 0 {
                self.meta.insert(
                    pid,
                    ProcMeta {
                        start,
                        epoch: self.scan_gen,
                        ppid: self.list[i].ppid,
                        state: self.list[i].state,
                        name: self.list[i].name.clone(),
                        user,
                        args: if o.args { Some(args) } else { None },
                        cgroup: Some(cgroup),
                        bundle,
                    },
                );
            }
        }
    }
}

impl Drop for Scanner {
    fn drop(&mut self) {
        Self::close_fds(&mut self.prev, &mut self.open_fds);
        Self::close_fds(&mut self.next, &mut self.open_fds);
    }
}

use super::*;

impl Default for Scanner {
    fn default() -> Self {
        Self::new()
    }
}

impl Scanner {
    pub fn new() -> Scanner {
        Self::new_at("/proc")
    }

    /// A scanner reading processes under `root` (Linux; tests use a fake one).
    pub fn new_at(root: &str) -> Scanner {
        #[cfg(not(unix))]
        let _ = root;
        #[cfg_attr(windows, allow(unused_mut))]
        let mut s = Scanner {
            list: Vec::new(),
            prev: HashMap::default(),
            next: HashMap::default(),
            meta: HashMap::default(),
            scan_gen: 0,
            last_ns: 0,
            window_s: 0.0,
            unreadable: 0,
            period_ns: PERIOD_SMALL_NS,
            users: Users::default(),
            energy_est: sys::IS_LINUX || sys::IS_WINDOWS,
            #[cfg(unix)]
            croot: std::ffi::CString::new(root).unwrap_or_default(),
            dtks: Vec::new(),
            boot_ms: None,
            hz: 100,
            #[cfg(unix)]
            proc_fd: None,
            page: 4096,
            open_fds: 0,
            fd_budget: 0,
            pids: Vec::new(),
            #[cfg(target_os = "macos")]
            rusage: crate::rusage::RusageReader::new(),
            args_buf: Vec::new(),
            #[cfg(windows)]
            win_buf: Vec::new(),
            #[cfg(target_os = "macos")]
            helper: crate::macos_helper::Client::default_path(),
            #[cfg(target_os = "macos")]
            apps: Default::default(),
            #[cfg(target_os = "macos")]
            gpu_prev: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_now: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_prev_starts: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_rates: HashMap::default(),
            #[cfg(target_os = "macos")]
            gpu_have_prev: false,
            #[cfg(target_os = "macos")]
            gpu_have_rates: false,
            #[cfg(target_os = "macos")]
            gpu_last_ns: 0,
            #[cfg(target_os = "macos")]
            asserts: HashMap::default(),
            #[cfg(target_os = "macos")]
            asserts_starts: HashMap::default(),
            #[cfg(target_os = "macos")]
            asserts_last_ns: 0,
            #[cfg(target_os = "macos")]
            table: Default::default(),
            #[cfg(target_os = "macos")]
            table_by_pid: HashMap::default(),
            #[cfg(any(target_os = "linux", windows))]
            nvml: Default::default(),
            #[cfg(windows)]
            win_gpu_prev: HashMap::default(),
            #[cfg(windows)]
            win_gpu_next: HashMap::default(),
            #[cfg(windows)]
            win_svcs: HashMap::new(),
            #[cfg(windows)]
            win_svcs_ns: 0,
            #[cfg(windows)]
            win_svc_helper: crate::win_helper::Client::default(),
            #[cfg(target_os = "linux")]
            drm: (root == "/proc" && crate::procgpu::has_drm()).then(crate::procgpu::ProcDrmScan::new),
            net: NetPoller::default(),
            net_ok: false,
        };
        #[cfg(target_os = "linux")]
        {
            // SAFETY: s.croot is NUL-terminated; flags are valid for open(2); a
            // returned fd is new and owned by nothing else.
            s.proc_fd = unsafe {
                let fd = libc::open(s.croot.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
                (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
            };
            // SAFETY: sysconf has no memory arguments.
            let ps = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if ps > 0 {
                s.page = ps as u64;
            }
            // SAFETY: as above.
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            if hz > 0 {
                s.hz = hz as u64;
            }
            s.boot_ms =
                std::fs::read_to_string(format!("{root}/stat")).ok().and_then(|t| crate::collect::parse::parse_btime(&t)).map(|b| b.saturating_mul(1000));
            // room for a stat fd per process: raise the soft limit toward
            // the hard one, and leave 512 for clients and collectors
            let mut rl = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            // SAFETY: rl is a valid out-pointer.
            if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0 {
                let want = rl.rlim_max.min(16384);
                if rl.rlim_cur < want {
                    rl.rlim_cur = want;
                    // SAFETY: as above.
                    unsafe {
                        libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
                        libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl);
                    }
                }
                s.fd_budget = (rl.rlim_cur.min(16384) as usize).saturating_sub(512);
            }
        }
        #[cfg(target_os = "macos")]
        {
            // SAFETY: literal path.
            s.net_ok = unsafe { libc::access(c"/usr/bin/nettop".as_ptr(), libc::X_OK) } == 0;
        }
        s
    }

    /// Disable caching `/proc/<pid>/{stat,io}` descriptors across scans
    /// (for infrequent periodic scanners such as `[top_procs]`), closing any
    /// descriptors already held.
    pub fn disable_fd_cache(&mut self) {
        self.fd_budget = 0;
        self.release_fds();
    }

    /// Close the fds the entries of `map` hold (the entries stay).
    pub(super) fn close_fds(map: &mut HashMap<i32, Prev, sys::FastBuildHasher>, open_fds: &mut usize) {
        #[cfg(unix)]
        if *open_fds > 0 {
            for v in map.values_mut() {
                for fd in [&mut v.stat_fd, &mut v.io_fd] {
                    if fd.take().is_some() {
                        *open_fds = open_fds.saturating_sub(1);
                    }
                }
            }
        }
        #[cfg(not(unix))]
        let _ = (map, open_fds);
    }

    /// Forget previous readings and release peak scan buffers while idle (a
    /// scan after a long pause would average rates over the whole pause). The
    /// period is kept: it follows the host's process count, not the client.
    pub fn reset(&mut self) {
        self.list.clear();
        self.list.shrink_to_fit();
        Self::close_fds(&mut self.prev, &mut self.open_fds);
        Self::close_fds(&mut self.next, &mut self.open_fds);
        self.prev.clear();
        self.prev.shrink_to_fit();
        self.next.clear();
        self.next.shrink_to_fit();
        self.meta.clear();
        self.meta.shrink_to_fit();
        self.dtks.clear();
        self.dtks.shrink_to_fit();
        self.pids.clear();
        self.pids.shrink_to_fit();
        self.args_buf = Vec::new();
        self.last_ns = 0;
        self.window_s = 0.0;
        #[cfg(windows)]
        {
            self.win_buf = Vec::new();
            self.win_gpu_prev.clear();
            self.win_gpu_prev.shrink_to_fit();
            self.win_gpu_next.clear();
            self.win_gpu_next.shrink_to_fit();
        }
        #[cfg(target_os = "macos")]
        {
            self.table.release();
            self.table_by_pid.clear();
            self.table_by_pid.shrink_to_fit();
            self.gpu_prev.clear();
            self.gpu_prev.shrink_to_fit();
            self.gpu_now.clear();
            self.gpu_now.shrink_to_fit();
            self.gpu_prev_starts.clear();
            self.gpu_prev_starts.shrink_to_fit();
            self.gpu_rates.clear();
            self.gpu_rates.shrink_to_fit();
            self.gpu_have_prev = false;
            self.gpu_have_rates = false;
            self.gpu_last_ns = 0;
            self.asserts.clear();
            self.asserts.shrink_to_fit();
            self.asserts_starts.clear();
            self.asserts_starts.shrink_to_fit();
            self.asserts_last_ns = 0;
        }
        #[cfg(any(target_os = "linux", windows))]
        self.nvml.reset();
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            drm.reset();
        }
    }

    /// Keep the 12-hour per-app energy ledger (macOS; sweeps once a minute
    /// whether or not anyone is looking). When active process scanning is
    /// running, defers to [`Scanner::scan_with_gpu`] so both share one
    /// `helper.procs()` / `proc_pid_rusage` snapshot instead of issuing two in
    /// the same tick. A no-op elsewhere.
    pub fn tick_ledger(&mut self, now_ns: u64) {
        #[cfg(target_os = "macos")]
        if self.apps.due(now_ns) {
            let scan_active = self.last_ns != 0 && now_ns.saturating_sub(self.last_ns) <= self.period_now().saturating_add(1_000_000_000);
            if !scan_active {
                self.apps.sweep(now_ns, &mut self.helper, &mut self.rusage);
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = now_ns;
    }

    /// Time from the last scan to the next one. A scan without rates (the
    /// first after a pause) is followed by one at the short period, so a
    /// client that just opened the box sees rates as soon as on a small host.
    pub fn period_now(&self) -> u64 {
        if self.window_s == 0.0 { PERIOD_SMALL_NS } else { self.period_ns }
    }

    /// A scan is due at `now` (`slack`: how early a periodic caller may be).
    pub fn due(&self, now_ns: u64, slack_ns: u64) -> bool {
        self.last_ns == 0 || now_ns.saturating_sub(self.last_ns) + slack_ns >= self.period_now()
    }

    /// Sort keys this host can answer.
    pub fn keys(&self) -> [bool; KEY_COUNT] {
        let mut k = [true; KEY_COUNT];
        k[Key::Net as usize] = sys::IS_MACOS && self.net_ok;
        k
    }

    pub fn keys_text(&self) -> String {
        let k = self.keys();
        KEY_NAMES.iter().enumerate().filter(|(i, _)| k[*i]).map(|(_, n)| *n).collect::<Vec<_>>().join(",")
    }

    /// Read every process; rates are against the previous scan. `cpu_w` is
    /// the CPU package power for the Linux and Windows energy estimate (None: none).
    #[cfg(test)]
    pub fn scan(&mut self, now_ns: u64, cpu_w: Option<f64>) {
        self.scan_with_gpu(now_ns, cpu_w, None);
    }

    /// Like [`Scanner::scan`], also attaching NVIDIA NVML per-PID GPU % and
    /// VRAM when `nv` is active (Linux and Windows; no-op on macOS, which uses
    /// Apple AGX user clients).
    pub fn scan_with_gpu(&mut self, now_ns: u64, cpu_w: Option<f64>, nv: Option<&crate::collect::nvml::Nvml>) {
        let dt = if self.last_ns > 0 && now_ns > self.last_ns { (now_ns - self.last_ns) as f64 / 1e9 } else { 0.0 };
        #[cfg(not(target_os = "linux"))]
        self.list.clear();
        self.next.clear();
        self.unreadable = 0;
        #[cfg(target_os = "linux")]
        self.scan_linux(dt, cpu_w);
        #[cfg(target_os = "macos")]
        {
            let _ = (cpu_w, nv);
            self.scan_mac(now_ns, dt);
        }
        #[cfg(windows)]
        {
            self.scan_win(dt);
            // CPU percentages cover the same scan window; PID 0 (idle)
            // is already excluded by scan_raw.
            if let Some(w) = cpu_w {
                split_cpu_watts(&mut self.list, w);
            }
        }
        #[cfg(any(target_os = "linux", windows))]
        if let Some(nv) = nv {
            self.nvml.scan(nv, dt > 0.0);
            if !self.nvml.pids.is_empty() {
                for p in &mut self.list {
                    if let Some(&g) = self.nvml.pids.get(&p.pid) {
                        p.gpu = g.gpu;
                        p.gpu_mem = g.vram;
                    }
                }
            }
        }
        Self::close_fds(&mut self.prev, &mut self.open_fds); // processes that are gone
        std::mem::swap(&mut self.prev, &mut self.next);
        self.next.clear();
        self.scan_gen = self.scan_gen.wrapping_add(1);
        if !self.meta.is_empty() {
            let live = &self.prev;
            self.meta.retain(|pid, m| live.get(pid).is_some_and(|v| v.start == m.start));
        }
        #[cfg(target_os = "linux")]
        if let Some(drm) = &mut self.drm {
            let live = &self.prev;
            drm.prune(|pid, start| live.get(&pid).is_some_and(|v| v.start == start));
        }
        self.window_s = dt;
        self.last_ns = now_ns;
        self.period_ns = next_period(self.period_ns, self.list.len() + self.unreadable);
        self.net.with_latest(now_ns, |r| {
            for p in &mut self.list {
                if let Some(&[rx, tx]) = r.rates.get(&p.pid) {
                    (p.rx, p.tx) = (Some(rx), Some(tx));
                }
                if let Some(&[rx, tx]) = r.totals.get(&p.pid) {
                    (p.rxtot, p.txtot) = (Some(rx), Some(tx));
                }
            }
        });
    }

    /// Populate per-process GPU % and committed GPU memory via WDDM
    /// `D3DKMTQueryStatistics`: full utilization + memory for non-NVML GPUs
    /// and NPUs, and committed memory only for NVML-covered WDDM adapters
    /// (where NVML reports `N/A`), without overwriting any real NVML value.
    /// Runs right after [`Self::scan_with_gpu`] so `self.prev` holds the
    /// current scan's process start times and `self.window_s` holds the
    /// elapsed scan window.
    #[cfg(windows)]
    pub(crate) fn fill_win_gpu(&mut self, gpu: Option<&crate::collect::wingpu::WinGpu>, npu: Option<&crate::collect::wingpu::WinNpu>) {
        let has_generic = gpu.is_some_and(|g| g.n() > 0) || npu.is_some();
        let has_nvml_mem = gpu.is_some_and(crate::collect::wingpu::WinGpu::has_nvml_mem);
        if !has_generic && !has_nvml_mem {
            return;
        }
        self.win_gpu_next.clear();
        for p in &mut self.list {
            if p.pid <= 0 {
                continue;
            }
            let need_generic = has_generic && (p.gpu.is_none() || p.gpu_mem.is_none());
            let need_nvml_mem = has_nvml_mem && p.gpu_mem.is_none();
            if !need_generic && !need_nvml_mem {
                continue;
            }
            let pid = p.pid as u32;
            let Some(proc_h) = crate::win::Handle::process(pid, crate::win::ffi::PROCESS_QUERY_INFORMATION) else {
                continue;
            };
            let (mut generic_pct, mut generic_rt, mut generic_mem) = (None, 0i64, 0u64);
            if need_generic {
                let gs = gpu.filter(|g| g.n() > 0).and_then(|g| g.query_proc_stats_handle(proc_h.0));
                let ns = npu.and_then(|n| n.query_proc_stats_handle(proc_h.0));
                if let Some((cur_rt, cur_mem)) = match (gs, ns) {
                    (Some((gr, gm)), Some((nr, nm))) => Some((gr.saturating_add(nr), gm.saturating_add(nm))),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    (None, None) => None,
                } {
                    let cur_start = self.prev.get(&p.pid).map_or(0, |v| v.start);
                    let prev = self.win_gpu_prev.get(&p.pid).copied();
                    let reused = prev.is_some_and(|(old_start, _)| cur_start == 0 || old_start == 0 || old_start != cur_start);
                    generic_pct = crate::collect::wingpu::proc_gpu_pct(prev.map(|(_, rt)| rt), cur_rt, reused, self.window_s);
                    self.win_gpu_next.insert(p.pid, (cur_start, cur_rt));
                    generic_rt = cur_rt;
                    generic_mem = cur_mem;
                }
            }
            let nvml_wddm_mem = if need_nvml_mem { gpu.and_then(|g| g.query_proc_nvml_mem_handle(proc_h.0)) } else { None };
            crate::collect::wingpu::merge_win_gpu_proc(&mut p.gpu, &mut p.gpu_mem, generic_pct, generic_rt, generic_mem, nvml_wddm_mem);
        }
        std::mem::swap(&mut self.win_gpu_prev, &mut self.win_gpu_next);
        self.win_gpu_next.clear();
    }

    /// The process root's fd, for openat (None when it could not be opened).
    #[cfg(target_os = "linux")]
    pub(super) fn proc_raw(&self) -> Option<i32> {
        self.proc_fd.as_ref().map(|f| f.as_raw_fd())
    }

    #[cfg(target_os = "linux")]
    #[allow(clippy::too_many_arguments)]
    fn read_linux_proc_io(
        &mut self,
        pfd: libc::c_int,
        name: &[u8],
        same: bool,
        ticks: u64,
        dt: f64,
        o: Prev,
        mut old_io_fd: Option<OwnedFd>,
        np: &mut Prev,
        p: &mut Proc,
    ) {
        // storage I/O: readable for our own processes only; a denied
        // process is not retried. /proc/<pid>/io sums every thread and
        // costs as much as stat, so a process that used no CPU since the
        // last scan (it cannot have issued I/O) keeps its counters.
        let mut io_fd = if same {
            old_io_fd
        } else {
            if old_io_fd.take().is_some() {
                self.open_fds = self.open_fds.saturating_sub(1);
            }
            None
        };
        let idle = same && ticks == o.cpu && !o.io_denied;
        if idle {
            np.rd = o.rd;
            np.wr = o.wr;
            np.io_denied = o.io_denied;
            np.io_fd = io_fd;
            if dt > 0.0 && np.rd.is_some() {
                p.rd = Some(0.0);
                p.wr = Some(0.0);
            }
        } else if !(same && o.io_denied) {
            let mut ib = [0u8; 512];
            let mut got = None;
            if let Some(f) = io_fd.take() {
                got = pread_all(f.as_fd(), &mut ib);
                if got.is_some() {
                    io_fd = Some(f);
                } else {
                    self.open_fds = self.open_fds.saturating_sub(1);
                }
            }
            if got.is_none()
                && let Some(f) = open_at_parts(pfd, name, b"/io")
            {
                got = pread_all(f.as_fd(), &mut ib);
                if got.is_some() && self.open_fds < self.fd_budget {
                    io_fd = Some(f);
                    self.open_fds += 1;
                }
            }
            np.io_fd = io_fd;
            match got {
                Some(k) => {
                    if let Some(io) = parse_io(&ib[..k]) {
                        np.rd = Some(io[0]);
                        np.wr = Some(io[1]);
                        if same
                            && dt > 0.0
                            && let (Some(r0), Some(w0)) = (o.rd, o.wr)
                        {
                            p.rd = Some(io[0].saturating_sub(r0) as f64 / dt);
                            p.wr = Some(io[1].saturating_sub(w0) as f64 / dt);
                        }
                    }
                }
                None => np.io_denied = true,
            }
        } else {
            np.io_denied = true;
            if io_fd.take().is_some() {
                self.open_fds = self.open_fds.saturating_sub(1);
            }
        }
        p.rdtot = np.rd;
        p.wrtot = np.wr;
    }

    #[cfg(target_os = "linux")]
    pub(super) fn scan_linux(&mut self, dt: f64, cpu_w: Option<f64>) {
        let Some(pfd) = self.proc_raw() else {
            self.list.clear();
            return;
        };
        let Some(dir) = sys::ProcDir::open(&self.croot) else {
            self.list.clear();
            return;
        };
        let mut total_dticks: u64 = 0;
        let mut buf = [0u8; 1024];
        let mut n_procs = 0usize;
        self.dtks.clear();
        for e in dir {
            let pid = e.pid;
            let name = e.name();
            // Single HashMap lookup into `self.prev` takes both kept fds
            // (a read fails once its process is gone, even if the pid was reused).
            let mut fd: Option<OwnedFd> = None;
            let mut old_io_fd: Option<OwnedFd> = None;
            let mut n: Option<usize> = None;
            let old = if let Some(o) = self.prev.get_mut(&pid) {
                if let Some(f) = o.stat_fd.take() {
                    n = pread_all(f.as_fd(), &mut buf);
                    if n.is_some() {
                        fd = Some(f);
                    } else {
                        self.open_fds = self.open_fds.saturating_sub(1);
                    }
                }
                old_io_fd = o.io_fd.take();
                Some(o.values())
            } else {
                None
            };
            if n.is_none()
                && let Some(f) = open_at_parts(pfd, name, b"/stat")
            {
                n = pread_all(f.as_fd(), &mut buf);
                if n.is_some() && self.open_fds < self.fd_budget {
                    fd = Some(f);
                    self.open_fds += 1;
                }
            }
            let Some(st) = n.and_then(|k| parse_stat(&buf[..k])) else {
                if fd.take().is_some() {
                    self.open_fds = self.open_fds.saturating_sub(1);
                }
                if old_io_fd.take().is_some() {
                    self.open_fds = self.open_fds.saturating_sub(1);
                }
                continue;
            };
            let state = if st.state.is_ascii_graphic() { st.state as char } else { '\0' };
            // Reuse existing `Proc` slots (and their `name` String buffers) across scans
            // so steady-state scans perform zero per-process String heap allocations.
            if n_procs == self.list.len() {
                self.list.push(Proc::default());
            } else {
                self.list[n_procs].reset_keep_bufs();
            }
            let mut p = std::mem::take(&mut self.list[n_procs]);
            p.pid = pid;
            p.ppid = st.ppid;
            p.state = state;
            p.threads = st.threads;
            p.mem = Some(st.rss_pages.saturating_mul(self.page));
            p.set_name(st.comm);
            p.pgid = Some(st.pgrp);
            p.tpgid = st.tpgid;
            p.start_ms = self.boot_ms.and_then(|b| linux_start_ms(b, self.hz, st.start));
            p.time_s = Some(st.ticks as f64 / self.hz.max(1) as f64);
            let same = old.as_ref().is_some_and(|o| o.start == st.start);
            let o = old.unwrap_or_default();
            let mut np = Prev { start: st.start, cpu: st.ticks, stat_fd: fd, ..Default::default() };
            let mut dtk_for_energy = u64::MAX;
            if same && dt > 0.0 {
                let dtk = st.ticks.saturating_sub(o.cpu);
                total_dticks = total_dticks.saturating_add(dtk);
                dtk_for_energy = dtk;
                p.cpu = Some((dtk as f64 / self.hz.max(1) as f64 / dt * 100.0) as f32);
            }
            self.read_linux_proc_io(pfd, name, same, st.ticks, dt, o, old_io_fd, &mut np, &mut p);
            self.list[n_procs] = p;
            self.next.insert(pid, np);
            n_procs += 1;
            self.dtks.push(dtk_for_energy);
        }
        self.list.truncate(n_procs);
        // energy estimate: package power split by each process's CPU time
        if let Some(w) = cpu_w
            && total_dticks > 0
            && dt > 0.0
        {
            let inv = w / total_dticks as f64;
            for (p, &dtk) in self.list.iter_mut().zip(&self.dtks) {
                if dtk != u64::MAX {
                    p.watts = Some((dtk as f64 * inv) as f32);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[cfg(test)]
    pub fn new_with_helper(sock: String) -> Scanner {
        let mut s = Self::new();
        s.helper = crate::macos_helper::Client::new(sock);
        s
    }

    #[cfg(target_os = "macos")]
    pub(super) fn scan_mac(&mut self, now_ns: u64, dt: f64) {
        self.scan_mac_rusage(now_ns, dt);
        // start times and process groups of this scan's processes (one
        // KERN_PROC_ALL sysctl for all, avoiding per-row KERN_PROC_PID calls)
        if self.table.load() {
            self.table_by_pid.clear();
            self.table_by_pid.reserve(self.table.procs.len());
            for (idx, e) in self.table.procs.iter().enumerate() {
                self.table_by_pid.insert(e.pid, idx);
            }
            for p in &mut self.list {
                if let Some(&idx) = self.table_by_pid.get(&p.pid) {
                    let e = self.table.procs[idx];
                    if e.start_us > 0 {
                        p.start_ms = Some((e.start_us / 1000) as i64);
                        p.pgid = Some(e.pgid);
                        p.tpgid = e.tpgid;
                    }
                }
            }
        }
        // GPU time of every Metal client: walk IOAccelerator on the baseline
        // scan, immediately on the first rate scan, and then every GPU_EVERY_NS
        // (computing exact deltas over the actual elapsed time between samples).
        let sample_gpu = self.gpu_last_ns == 0
            || (!self.gpu_have_rates && self.gpu_have_prev && now_ns > self.gpu_last_ns)
            || now_ns.saturating_sub(self.gpu_last_ns) >= GPU_EVERY_NS;
        if sample_gpu {
            let gpu_dt = if self.gpu_last_ns > 0 && now_ns > self.gpu_last_ns { (now_ns - self.gpu_last_ns) as f64 / 1e9 } else { 0.0 };
            std::mem::swap(&mut self.gpu_prev, &mut self.gpu_now);
            let gpu_ok = crate::appenergy::gpu_times(&mut self.gpu_now);
            let have_gpu = gpu_ok && self.gpu_have_prev && gpu_dt > 0.0;
            self.gpu_have_prev = gpu_ok;
            self.gpu_have_rates = have_gpu;
            self.gpu_last_ns = now_ns.max(1);
            self.gpu_rates.clear();
            if have_gpu {
                for p in &mut self.list {
                    let cur_start = self.next.get(&p.pid).map_or(0, |cur| cur.start);
                    let prev_ns = self.gpu_prev.get(&p.pid).copied();
                    // Rebaseline if either start time is unknown or changed, so a
                    // PID that was unreadable during the previous GPU walk cannot
                    // have its counter subtracted from a replacement process.
                    let pid_reused = prev_ns.is_some() && (cur_start == 0 || self.gpu_prev_starts.get(&p.pid).is_none_or(|&old| old == 0 || old != cur_start));
                    let pct = gpu_busy_pct(prev_ns, self.gpu_now.get(&p.pid).copied(), pid_reused, gpu_dt);
                    p.gpu = pct;
                    if let Some(g) = pct
                        && g > 0.0
                        && cur_start != 0
                    {
                        self.gpu_rates.insert(p.pid, (cur_start, g));
                    }
                }
            }
            self.gpu_prev_starts.clear();
            for &pid in self.gpu_now.keys() {
                if let Some(cur) = self.next.get(&pid)
                    && cur.start != 0
                {
                    self.gpu_prev_starts.insert(pid, cur.start);
                }
            }
        } else if self.gpu_have_rates {
            for p in &mut self.list {
                let cur_start = self.next.get(&p.pid).map_or(0, |cur| cur.start);
                let pct = if cur_start != 0 { self.gpu_rates.get(&p.pid).filter(|&&(s, _)| s == cur_start).map_or(0.0, |&(_, g)| g) } else { 0.0 };
                p.gpu = Some(pct);
            }
        }
        // Power assertions are long-lived state: query powerd at most every ASSERTS_EVERY_NS.
        let fresh_asserts = self.asserts_last_ns == 0 || now_ns.saturating_sub(self.asserts_last_ns) >= ASSERTS_EVERY_NS;
        if fresh_asserts {
            crate::appenergy::assertions(&mut self.asserts);
            self.asserts_starts.clear();
            for &pid in self.asserts.keys() {
                if let Some(cur) = self.next.get(&pid)
                    && cur.start != 0
                {
                    self.asserts_starts.insert(pid, cur.start);
                }
            }
            self.asserts_last_ns = now_ns.max(1);
        } else if !self.asserts.is_empty() {
            // Invalidate cached assertions if the owning process exited or its PID was reused.
            self.asserts.retain(|pid, _| self.next.get(pid).is_some_and(|cur| cur.start != 0 && self.asserts_starts.get(pid) == Some(&cur.start)));
            self.asserts_starts.retain(|pid, _| self.asserts.contains_key(pid));
        }
        if !self.asserts.is_empty() {
            for p in &mut self.list {
                if let Some(a) = self.asserts.get(&p.pid) {
                    p.sleep = a.clone();
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn scan_mac_rusage(&mut self, now_ns: u64, dt: f64) {
        let feed_apps = self.apps.due(now_ns);
        if let Some((rows, unreadable)) = self.helper.procs() {
            self.unreadable = unreadable;
            if feed_apps {
                self.apps.sweep_rows(now_ns, &rows);
            }
            for r in rows {
                self.push_mac_proc(dt, r.pid, r.start, r.cpu_ns, r.mem, r.rd, r.wr, r.energy_nj);
                if let Some(p) = self.list.last_mut() {
                    p.threads = r.threads;
                }
            }
            return;
        }
        use crate::collect::darwin as d;
        if feed_apps {
            self.apps.begin(now_ns);
        }
        let mut pids = std::mem::take(&mut self.pids);
        // SAFETY: RusageV6 is plain old data.
        let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
        for &pid in d::list_all_pids(&mut pids) {
            if pid <= 0 {
                continue;
            }
            let Some(r) = self.rusage.proc_row(pid, &mut ri) else {
                self.unreadable += 1;
                continue;
            };
            if feed_apps && let Some(e) = r.energy_nj {
                self.apps.observe(r.pid, r.start, e, || crate::appenergy::proc_name(r.pid));
            }
            self.push_mac_proc(dt, r.pid, r.start, r.cpu_ns, r.mem, r.rd, r.wr, r.energy_nj);
        }
        self.pids = pids;
        if feed_apps {
            self.apps.end();
        }
    }

    #[cfg(windows)]
    pub(super) fn scan_win(&mut self, dt: f64) {
        let mut buf = std::mem::take(&mut self.win_buf);
        crate::win::procs::scan_raw(&mut buf, |w, name| {
            self.push_mac_proc(dt, w.pid as i32, w.start, w.cpu_ns, w.mem, w.rd, w.wr, None);
            if let Some(p) = self.list.last_mut() {
                p.ppid = w.ppid as i32;
                p.start_ms = filetime_to_ms(w.start);
                p.state = w.state;
                p.threads = w.threads;
                p.set_name_utf16(crate::collect::winsensors::strip_exe_utf16(name));
            }
            true
        });
        if buf.capacity() > crate::collect::winsensors::PROC_BUF_MAX_RETAIN_WORDS {
            buf = Vec::new();
        }
        self.win_buf = buf;
    }

    #[cfg(any(target_os = "macos", windows))]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_mac_proc(&mut self, dt: f64, pid: i32, start: u64, cpu_ns: u64, mem: u64, rd: u64, wr: u64, energy: Option<u64>) {
        let mut p = Proc { pid, mem: Some(mem), time_s: Some(cpu_ns as f64 / 1e9), rdtot: Some(rd), wrtot: Some(wr), ..Default::default() };
        let np = Prev { start, cpu: cpu_ns, rd: Some(rd), wr: Some(wr), energy, ..Default::default() };
        if let Some(old) = self.prev.get(&pid)
            && old.start == np.start
            && dt > 0.0
        {
            p.cpu = Some((cpu_ns.saturating_sub(old.cpu) as f64 / 1e9 / dt * 100.0) as f32);
            p.rd = Some(rd.saturating_sub(old.rd.unwrap_or(0)) as f64 / dt);
            p.wr = Some(wr.saturating_sub(old.wr.unwrap_or(0)) as f64 / dt);
            if let (Some(e), Some(e0)) = (energy, old.energy) {
                p.watts = Some((e.saturating_sub(e0) as f64 / 1e9 / dt) as f32);
            }
        }
        self.next.insert(pid, np);
        self.list.push(p);
    }

    /// Keep network sampling on while a client sorts by network.
    pub fn want_net(&mut self, now_ns: u64) {
        if sys::IS_MACOS && self.net_ok {
            self.net.want(now_ns, nettop);
        }
    }
}

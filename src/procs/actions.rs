use super::*;

// ---------------------------------------------------------------- actions

/// What the process box can do to a local process (never to a remote host:
/// the TUI checks that the host is this machine before calling `act`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PAction {
    /// send a signal (number, name without "SIG")
    Signal(i32, &'static str),
    /// change the nice value by this much (clamped to -20..19)
    Renice(i32),
}

/// Signals offered by the signal menu, in menu order (keys 1-6).
#[cfg(unix)]
pub const SIGNALS: &[(i32, &str)] =
    &[(sig::SIGTERM, "TERM"), (sig::SIGKILL, "KILL"), (sig::SIGHUP, "HUP"), (sig::SIGINT, "INT"), (sig::SIGSTOP, "STOP"), (sig::SIGCONT, "CONT")];
/// What Windows can do to another process: end it (there is no polite
/// request to send an arbitrary process), suspend or resume it.
#[cfg(windows)]
pub const SIGNALS: &[(i32, &str)] = &[(sig::SIGTERM, "end"), (sig::SIGSTOP, "suspend"), (sig::SIGCONT, "resume")];
/// `K`: the first entry (SIGTERM; on Windows, end).
pub const TERM: (i32, &str) = SIGNALS[0];
/// The menu as the process box's bottom line and the detail card show it.
#[cfg(unix)]
pub const MENU: (&str, &str) = ("1term 2kill 3hup 4int 5stop 6cont 0other +/-nice", " signal: 1-6 · 0 other · +/- nice ");
#[cfg(windows)]
pub const MENU: (&str, &str) = ("1end 2suspend 3resume +/-priority", " 1 end · 2 suspend · 3 resume · +/- priority ");

/// Every signal by its name, for the menu's `0`.
#[cfg(unix)]
pub(super) const ALL_SIGNALS: &[(i32, &str)] = &[
    (libc::SIGHUP, "HUP"),
    (libc::SIGINT, "INT"),
    (libc::SIGQUIT, "QUIT"),
    (libc::SIGILL, "ILL"),
    (libc::SIGTRAP, "TRAP"),
    (libc::SIGABRT, "ABRT"),
    (libc::SIGBUS, "BUS"),
    (libc::SIGFPE, "FPE"),
    (libc::SIGKILL, "KILL"),
    (libc::SIGUSR1, "USR1"),
    (libc::SIGSEGV, "SEGV"),
    (libc::SIGUSR2, "USR2"),
    (libc::SIGPIPE, "PIPE"),
    (libc::SIGALRM, "ALRM"),
    (libc::SIGTERM, "TERM"),
    (libc::SIGCHLD, "CHLD"),
    (libc::SIGCONT, "CONT"),
    (libc::SIGSTOP, "STOP"),
    (libc::SIGTSTP, "TSTP"),
    (libc::SIGTTIN, "TTIN"),
    (libc::SIGTTOU, "TTOU"),
    (libc::SIGURG, "URG"),
    (libc::SIGXCPU, "XCPU"),
    (libc::SIGXFSZ, "XFSZ"),
    (libc::SIGVTALRM, "VTALRM"),
    (libc::SIGPROF, "PROF"),
    (libc::SIGWINCH, "WINCH"),
    (libc::SIGIO, "IO"),
    (libc::SIGSYS, "SYS"),
    #[cfg(target_os = "linux")]
    (libc::SIGPWR, "PWR"),
    #[cfg(target_os = "macos")]
    (libc::SIGINFO, "INFO"),
];
#[cfg(windows)]
pub(super) const ALL_SIGNALS: &[(i32, &str)] = SIGNALS;

/// How much `+` / `-` in the signal menu change the nice value.
pub const RENICE_STEP: i32 = 5;

impl PAction {
    /// Menu entry `k` (b'1'..b'6' signals, b'+' / b'-' renice).
    pub fn from_menu_key(k: u8) -> Option<PAction> {
        match k {
            b'1'..=b'9' => SIGNALS.get((k - b'1') as usize).map(|&(n, s)| PAction::Signal(n, s)),
            b'+' | b'=' => Some(PAction::Renice(RENICE_STEP)),
            b'-' | b'_' => Some(PAction::Renice(-RENICE_STEP)),
            _ => None,
        }
    }

    /// The signal called `text`: "usr1", "SIGUSR1" or its number here.
    pub fn from_signal_name(text: &str) -> Option<PAction> {
        let t = text.trim().to_ascii_uppercase();
        let name = t.strip_prefix("SIG").unwrap_or(&t);
        let num = name.parse::<i32>().ok();
        ALL_SIGNALS.iter().find(|(n, s)| num == Some(*n) || s.eq_ignore_ascii_case(name)).map(|&(n, s)| PAction::Signal(n, s))
    }

    /// "SIGKILL", "nice +5"; on Windows "end", "priority down"
    pub fn label(self) -> String {
        match self {
            PAction::Signal(_, s) if sys::IS_WINDOWS => s.to_string(),
            PAction::Signal(_, s) => format!("SIG{s}"),
            PAction::Renice(d) if sys::IS_WINDOWS => format!("priority {}", if d > 0 { "down" } else { "up" }),
            PAction::Renice(d) => format!("nice {d:+}"),
        }
    }
}

#[cfg(windows)]
pub fn nice_of(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    crate::win::procs::nice_of(pid as u32)
}

/// The local user's name (the process box's scope filter).
pub fn my_user() -> String {
    #[cfg(windows)]
    return crate::win::procs::my_user();
    #[cfg(unix)]
    // SAFETY: getuid has no arguments and cannot fail.
    return Users::default().name(unsafe { libc::getuid() }).to_string();
}

#[cfg(target_os = "linux")]
pub(super) fn errno_loc() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__errno_location() }
}
#[cfg(target_os = "macos")]
pub(super) fn errno_loc() -> *mut libc::c_int {
    // SAFETY: always valid for the calling thread.
    unsafe { libc::__error() }
}

/// The nice value of a process (None: gone or unreadable).
#[cfg(unix)]
pub fn nice_of(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    // getpriority can return -1 legitimately: errno tells them apart
    // SAFETY: errno_loc points at this thread's errno.
    unsafe { *errno_loc() = 0 };
    // SAFETY: getpriority has no memory arguments.
    let v = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
    // SAFETY: as above.
    if v == -1 && unsafe { *errno_loc() } != 0 { None } else { Some(v) }
}

#[cfg(windows)]
pub(super) fn filetime_to_ms(ft: u64) -> Option<i64> {
    // FILETIME: 100 ns ticks since 1601
    (ft > 0).then(|| (ft / 10_000) as i64 - 11_644_473_600_000).filter(|&v| v > 0)
}

#[cfg(target_os = "linux")]
pub(super) fn linux_start_ms(boot_ms: i64, hz: u64, start_ticks: u64) -> Option<i64> {
    Some(boot_ms.saturating_add((start_ticks.saturating_mul(1000) / hz.max(1)).min(i64::MAX as u64) as i64)).filter(|&v| v > 0)
}

/// When the local process `pid` started, in Unix milliseconds: matches
/// `Row::start_ms` so a reused PID never passes for the displayed row
/// (None: gone, unreadable, or unknown).
pub fn start_of(pid: i32) -> Option<i64> {
    #[cfg(windows)]
    return filetime_to_ms(crate::win::procs::start_of(u32::try_from(pid).ok()?)?);
    #[cfg(target_os = "macos")]
    return kinfo(pid).map(|k| k.start_ms).filter(|&v| v > 0);
    #[cfg(target_os = "linux")]
    {
        static CLK: std::sync::OnceLock<Option<(i64, u64)>> = std::sync::OnceLock::new();
        let (boot_ms, hz) = (*CLK.get_or_init(|| {
            // SAFETY: sysconf has no memory arguments.
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            let hz = if hz > 0 { hz as u64 } else { 100 };
            let boot_ms = std::fs::read_to_string("/proc/stat").ok().and_then(|t| crate::collect::parse::parse_btime(&t))?.saturating_mul(1000);
            Some((boot_ms, hz))
        }))?;
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let st = parse_stat(&stat)?;
        linux_start_ms(boot_ms, hz, st.start)
    }
}

/// Do `a` to the local process `pid`; Ok holds a status line. pid 0 and 1
/// (and negative pids, which mean process groups) are refused.
pub fn act(pid: i32, a: PAction) -> Result<String, String> {
    if pid <= 1 {
        return Err(format!("refusing to act on pid {pid}"));
    }
    match a {
        PAction::Signal(sig, name) => {
            #[cfg(windows)]
            return match crate::win::procs::signal(pid as u32, sig) {
                Ok(()) => Ok(format!("{} pid {pid}", crate::win::procs::past_tense(name))),
                Err(e) => Err(format!("cannot {name} pid {pid}: {e}")),
            };
            // SAFETY: kill(2) to one user-confirmed local pid.
            #[cfg(unix)]
            let sent = unsafe { libc::kill(pid, sig) } == 0;
            #[cfg(unix)]
            let e = std::io::Error::last_os_error();
            #[cfg(unix)]
            if sent { Ok(format!("sent SIG{name} to pid {pid}")) } else { Err(format!("cannot SIG{name} pid {pid}: {e}")) }
        }
        #[cfg(windows)]
        PAction::Renice(d) => {
            use crate::win::procs::{priority_name, set_nice, step_nice};
            let Some(cur) = nice_of(pid) else { return Err(format!("cannot read the priority of pid {pid}: {}", std::io::Error::last_os_error())) };
            let new = step_nice(cur, d > 0);
            match set_nice(pid as u32, new) {
                Ok(()) => Ok(format!("pid {pid} priority {} -> {}", priority_name(cur), priority_name(new))),
                Err(e) => Err(format!("cannot change the priority of pid {pid}: {e}")),
            }
        }
        #[cfg(unix)]
        PAction::Renice(d) => {
            let Some(cur) = nice_of(pid) else { return Err(format!("cannot read nice of pid {pid}: {}", std::io::Error::last_os_error())) };
            let new = cur.saturating_add(d).clamp(-20, 19);
            // SAFETY: setpriority has no memory arguments.
            let done = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, new) } == 0;
            if done {
                Ok(format!("pid {pid} nice {cur} -> {new}"))
            } else {
                let e = std::io::Error::last_os_error();
                let hint = if new < cur { " (lowering nice needs root)" } else { "" };
                Err(format!("cannot renice pid {pid}: {e}{hint}"))
            }
        }
    }
}

// ---------------------------------------------------------------- inspector

/// Details of one local process for the detail card, read on demand (only
/// while the card is open, every few seconds): what is too costly to read
/// for every process in a scan. Fields are None when the OS does not give
/// them or the process is not readable (another user's, without root).
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Inspect {
    pub nice: Option<i32>,
    /// open descriptors, and of them sockets, files (vnodes) and pipes
    pub fds: Option<usize>,
    pub sockets: usize,
    pub files: usize,
    pub pipes: usize,
    /// macOS: "Apple" or "Intel" (Rosetta 2 translated, or an Intel Mac)
    pub arch: Option<&'static str>,
    /// macOS: thread count from `PROC_PIDTASKINFO`
    pub threads: Option<u32>,
    /// macOS: package idle wakeups since start (ri_pkg_idle_wkups)
    pub idle_wakeups: Option<u64>,
    /// macOS: resident and footprint bytes
    pub resident: Option<u64>,
    pub footprint: Option<u64>,
    /// Linux /proc/<pid>/status: RssAnon (private), RssFile, RssShmem (shared), VmSwap
    pub anon: Option<u64>,
    pub file: Option<u64>,
    pub shmem: Option<u64>,
    pub swap: Option<u64>,
    /// Windows: private commit charge (`PagefileUsage`)
    pub commit: Option<u64>,
    /// Linux: voluntary / involuntary context switches
    pub ctx: Option<(u64, u64)>,
    /// macOS / Windows: total context switches (`PROC_PIDTASKINFO` / `SYSTEM_THREAD_INFORMATION.ContextSwitches`)
    pub csw: Option<u64>,
}

/// Fields of /proc/<pid>/status the inspector shows (kB values in bytes).
pub fn parse_status_detail(text: &str, out: &mut Inspect) {
    let mut vol = None;
    let mut inv = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let num = || v.trim().trim_end_matches("kB").trim().parse::<u64>().ok();
        match k {
            "Threads" => out.threads = num().map(|x| x.min(u32::MAX as u64) as u32),
            "RssAnon" => out.anon = num().map(|x| x.saturating_mul(1024)),
            "RssFile" => out.file = num().map(|x| x.saturating_mul(1024)),
            "RssShmem" => out.shmem = num().map(|x| x.saturating_mul(1024)),
            "VmSwap" => out.swap = num().map(|x| x.saturating_mul(1024)),
            "voluntary_ctxt_switches" => vol = num(),
            "nonvoluntary_ctxt_switches" => inv = num(),
            _ => {}
        }
    }
    if let (Some(a), Some(b)) = (vol, inv) {
        out.ctx = Some((a, b));
    }
}

/// Kind of a /proc/<pid>/fd link target: 0 socket, 1 file, 2 pipe, 3 other.
pub fn fd_kind(target: &[u8]) -> u8 {
    if target.starts_with(b"socket:") {
        0
    } else if target.starts_with(b"pipe:") {
        2
    } else if target.starts_with(b"/") {
        1
    } else {
        3
    }
}

/// Most descriptors counted per inspection (a process with more shows this many).
pub const INSPECT_MAX_FDS: usize = 8192;

#[cfg(unix)]
pub(super) struct DirGuard(std::ptr::NonNull<libc::DIR>);

#[cfg(unix)]
impl Drop for DirGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from opendir and is closed once here.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

/// Combine a capped `readdir` FD count with `stat("/proc/<pid>/fd").st_size`.
/// On Linux >= 6.2 procfs reports the exact total open FD count in `st_size`
/// in O(1); older kernels report `0` and non-procfs directories (synthetic
/// test fixtures) report filesystem byte sizes, both falling back to `counted`.
#[cfg(unix)]
pub(super) fn resolve_fd_total(is_procfs: bool, st_size: i64, counted: usize) -> usize {
    if is_procfs
        && st_size > 0
        && let Ok(sz) = usize::try_from(st_size)
    {
        return sz.max(counted);
    }
    counted
}

#[cfg(target_os = "linux")]
pub(super) fn proc_fd_total(dfd: libc::c_int, counted: usize) -> usize {
    // SAFETY: zeroed kernel structs populated by `fstatfs` and `fstat` for open `dfd`.
    unsafe {
        let mut sfs: libc::statfs = std::mem::zeroed();
        if libc::fstatfs(dfd, &mut sfs) != 0 {
            return counted;
        }
        let is_procfs = (sfs.f_type as u64) == (libc::PROC_SUPER_MAGIC as u64);
        if !is_procfs {
            return counted;
        }
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(dfd, &mut st) != 0 {
            return counted;
        }
        resolve_fd_total(true, st.st_size as i64, counted)
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn proc_fd_total(_dfd: libc::c_int, counted: usize) -> usize {
    counted
}

#[cfg(unix)]
/// Linux inspector reading `<root>/<pid>/…` (tests use a fake root).
/// Walks `fd/` with `opendir` + `readlinkat` into a 16-byte stack buffer so
/// inspecting a process with thousands of FDs does zero `PathBuf` allocations
/// and avoids repeated full-path VFS lookups. When the per-FD walk hits
/// [`INSPECT_MAX_FDS`], queries `fstat(dfd).st_size` on procfs to report the
/// true total FD count in O(1) on Linux >= 6.2 (falling back cleanly on older
/// kernels and non-procfs test fixtures).
pub fn inspect_linux_at(root: &str, pid: i32, out: &mut Inspect) {
    if let Ok(t) = std::fs::read_to_string(format!("{root}/{pid}/status")) {
        parse_status_detail(&t, out);
    }
    let Ok(fd_dir) = std::ffi::CString::new(format!("{root}/{pid}/fd")) else { return };
    // SAFETY: `fd_dir` is NUL-terminated.
    let Some(dir) = std::ptr::NonNull::new(unsafe { libc::opendir(fd_dir.as_ptr()) }).map(DirGuard) else { return };
    // SAFETY: `dir.0` is a live DIR*.
    let dfd = unsafe { libc::dirfd(dir.0.as_ptr()) };
    if dfd < 0 {
        return;
    }
    let mut n = 0;
    let mut link_buf = [0u8; 16];
    while n < INSPECT_MAX_FDS {
        // SAFETY: `dir.0` is a live DIR*; returned pointer is valid until next readdir/closedir.
        let ent = unsafe { libc::readdir(dir.0.as_ptr()) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` is NUL-terminated inside dirent.
        let dname = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
        let bytes = dname.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        n += 1;
        // SAFETY: `dfd` is an open directory fd, `dname` is NUL-terminated, `link_buf` is valid for its len.
        let r = unsafe { libc::readlinkat(dfd, dname.as_ptr(), link_buf.as_mut_ptr().cast(), link_buf.len()) };
        if r <= 0 {
            continue;
        }
        match fd_kind(&link_buf[..r as usize]) {
            0 => out.sockets += 1,
            1 => out.files += 1,
            2 => out.pipes += 1,
            _ => {}
        }
    }
    out.fds = Some(if n == INSPECT_MAX_FDS { proc_fd_total(dfd, n) } else { n });
}

/// Read the inspector fields of local process `pid`.
pub fn inspect(pid: i32) -> Inspect {
    let mut out = Inspect { nice: nice_of(pid), ..Default::default() };
    #[cfg(target_os = "linux")]
    inspect_linux_at("/proc", pid, &mut out);
    #[cfg(target_os = "macos")]
    inspect_mac_with_helper(pid, &mut out);
    #[cfg(windows)]
    {
        if let Some(info) = crate::win::procs::find_pid(pid as u32) {
            out.fds = Some(info.handles as usize);
            out.resident = Some(info.working_set);
            out.anon = Some(info.private_ws);
            out.commit = Some(info.pagefile);
            out.csw = Some(info.ctx_switches);
        }
        out.arch = crate::win::procs::arch_of(pid as u32);
    }
    out
}

/// kinfo_proc (macOS) is 648 bytes; kp_proc.p_flag is at 32 and p_pid at
/// 40 (extern_proc: a 16-byte union, two pointers, p_flag, p_stat, p_pid).
#[cfg(target_os = "macos")]
pub(super) const KINFO_SIZE: usize = 648;
#[cfg(target_os = "macos")]
pub(super) const P_TRANSLATED: i32 = 0x0002_0000;

/// What sysctl kern.proc.pid says of a process (macOS, any user's).
#[cfg(target_os = "macos")]
pub struct Kinfo {
    pub flag: i32,
    pub pid: i32,
    /// p_starttime, Unix ms
    pub start_ms: i64,
    pub pgid: i32,
    /// the controlling terminal's foreground group, if any
    pub tpgid: Option<i32>,
}

/// kinfo_proc of any user's process: p_starttime (timeval) at 0, p_flag at
/// 32, p_pid at 40, kp_eproc.e_pgid at 564 and e_tpgid at 576 (arm64 and
/// x86_64 alike).
#[cfg(target_os = "macos")]
pub fn kinfo(pid: i32) -> Option<Kinfo> {
    let mut buf = [0u8; KINFO_SIZE];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    // SAFETY: buf holds len bytes; mib has 4 entries.
    let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 4, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) };
    if rc != 0 || len < KINFO_SIZE {
        return None;
    }
    let rd = |o: usize| i32::from_ne_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
    let sec = i64::from_ne_bytes(buf[0..8].try_into().unwrap_or_default());
    Some(Kinfo {
        flag: rd(32),
        pid: rd(40),
        start_ms: sec.saturating_mul(1000).saturating_add(i64::from(rd(8)) / 1000),
        pgid: rd(564),
        tpgid: Some(rd(576)).filter(|&g| g > 0),
    })
}

#[cfg(target_os = "macos")]
pub(super) fn inspect_mac(pid: i32, out: &mut Inspect) {
    use crate::collect::darwin as d;
    if let Some(k) = kinfo(pid)
        && k.pid == pid
    {
        out.arch = Some(if k.flag & P_TRANSLATED != 0 || cfg!(target_arch = "x86_64") { "Intel" } else { "Apple" });
    }
    // SAFETY: RusageV6 is plain old data.
    let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
    // SAFETY: ri is larger than rusage_info_v4.
    if unsafe { d::proc_pid_rusage(pid, 4, &mut ri) } == 0 {
        out.idle_wakeups = Some(ri.f[2]);
        out.resident = Some(ri.f[6]);
        out.footprint = Some(ri.f[7]);
    }
    if let Some((threads, csw)) = d::read_task_info(pid) {
        out.threads = Some(threads);
        out.csw = Some(csw);
    }
    // PROC_PIDLISTFDS: an array of proc_fdinfo { int32 fd; uint32 type }
    let mut cap = 1024usize;
    let mut fds = vec![0u32; cap * 2];
    loop {
        let bytes = (cap * 8) as i32;
        // SAFETY: fds holds `bytes` bytes.
        let n = unsafe { d::proc_pidinfo(pid, 1, 0, fds.as_mut_ptr() as *mut libc::c_void, bytes) };
        if n <= 0 {
            return;
        }
        let cnt = n as usize / 8;
        if cnt >= cap && cap < INSPECT_MAX_FDS {
            cap = (cap * 4).min(INSPECT_MAX_FDS);
            fds.resize(cap * 2, 0);
            continue;
        }
        for i in 0..cnt {
            match fds[2 * i + 1] {
                1 => out.files += 1,   // PROX_FDTYPE_VNODE
                2 => out.sockets += 1, // PROX_FDTYPE_SOCKET
                6 => out.pipes += 1,   // PROX_FDTYPE_PIPE
                _ => {}
            }
        }
        out.fds = Some(cnt);
        return;
    }
}

/// Fill missing macOS `Inspect` fields via the optional root `macos-helper`
/// (`I <pid>`) when unprivileged `proc_pid_rusage`/`proc_pidinfo` hit `EPERM`.
#[cfg(target_os = "macos")]
pub(super) fn inspect_mac_with_helper(pid: i32, out: &mut Inspect) {
    inspect_mac(pid, out);
    if out.footprint.is_none()
        && out.threads.is_none()
        && out.fds.is_none()
        && let Some(h) = crate::macos_helper::inspect_pid(pid)
    {
        out.idle_wakeups = out.idle_wakeups.or(h.idle_wakeups);
        out.resident = out.resident.or(h.resident);
        out.footprint = out.footprint.or(h.footprint);
        out.threads = out.threads.or(h.threads);
        out.csw = out.csw.or(h.csw);
        if out.fds.is_none()
            && let Some(n) = h.fds
        {
            out.fds = Some(n);
            out.files = h.files;
            out.sockets = h.sockets;
            out.pipes = h.pipes;
        }
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn open_at_parts(dirfd: i32, pid: &[u8], suffix: &[u8]) -> Option<OwnedFd> {
    let total = pid.len() + suffix.len();
    if total >= 48 || pid.contains(&0) || suffix.contains(&0) {
        return None;
    }
    let mut path = [0u8; 48];
    path[..pid.len()].copy_from_slice(pid);
    path[pid.len()..total].copy_from_slice(suffix);
    // path[total] is already 0 (NUL terminator)
    // SAFETY: path is NUL-terminated; dirfd is an open directory or the call
    // fails; a returned fd is new and owned by nothing else.
    unsafe {
        let fd = libc::openat(dirfd, path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        (fd >= 0).then(|| OwnedFd::from_raw_fd(fd))
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn read_at_parts(dirfd: i32, pid: &[u8], suffix: &[u8], buf: &mut [u8]) -> Option<usize> {
    pread_all(open_at_parts(dirfd, pid, suffix)?.as_fd(), buf)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn fmt_pid_bytes(buf: &mut [u8; 12], pid: i32) -> &[u8] {
    let mut v = pid.max(0) as u32;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

/// "/proc/<pid><suffix>", NUL-terminated in `buf` (for readers that keep
/// no /proc directory fd).
#[cfg(target_os = "linux")]
pub(crate) fn proc_path(buf: &mut [u8; 48], pid: i32, suffix: &[u8]) -> *const libc::c_char {
    let mut pb = [0u8; 12];
    let p = fmt_pid_bytes(&mut pb, pid);
    let n = 6 + p.len();
    buf[..6].copy_from_slice(b"/proc/");
    buf[6..n].copy_from_slice(p);
    buf[n..n + suffix.len()].copy_from_slice(suffix);
    buf[n + suffix.len()] = 0;
    buf.as_ptr().cast()
}

/// Read "/proc/<pid><suffix>" into `buf` with one pread; None when it
/// cannot be opened or read, or is empty.
#[cfg(target_os = "linux")]
pub(crate) fn read_proc(pid: i32, suffix: &[u8], buf: &mut [u8]) -> Option<usize> {
    let mut path = [0u8; 48];
    let p = proc_path(&mut path, pid, suffix);
    // SAFETY: p is NUL-terminated; a returned fd is new and owned by nothing else.
    let fd = unsafe {
        let fd = libc::open(p, libc::O_RDONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        OwnedFd::from_raw_fd(fd)
    };
    pread_all(fd.as_fd(), buf).filter(|&k| k > 0)
}

#[cfg(unix)]
/// Single-shot pread at offset 0 into `buf`; None on a read error.
/// Procfs seq_files (stat, io, status, cmdline) return their full contents
/// in one syscall when smaller than `buf.len()`, halving syscalls per scan.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn pread_all(fd: std::os::fd::BorrowedFd<'_>, buf: &mut [u8]) -> Option<usize> {
    loop {
        // SAFETY: buf is valid for writes of its length; fd is open.
        let r = unsafe { libc::pread(fd.as_raw_fd(), buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if r < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        return Some(r as usize);
    }
}

#[cfg(windows)]
pub(super) fn run_capture(_prog: &str, _args: &[&str], _ms: u64) -> Option<Vec<u8>> {
    None
}

#[cfg(unix)]
/// Run a program (no shell, empty environment) and collect its stdout,
/// waiting at most `ms`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn run_capture(prog: &str, args: &[&str], ms: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new(prog).args(args).env_clear().stdin(Stdio::null()).stderr(Stdio::null()).stdout(Stdio::piped()).spawn().ok()?;
    let mut so = child.stdout.take()?;
    let deadline = sys::mono_ns() + ms * 1_000_000;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let now = sys::mono_ns();
        if now >= deadline {
            break;
        }
        let mut pfd = [crate::sys::pollfd(so.as_raw_fd(), crate::sys::POLLIN)];
        if crate::sys::poll(&mut pfd, ((deadline - now) / 1_000_000 + 1) as i32) <= 0 {
            break;
        }
        match so.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
        if out.len() > 4 << 20 {
            break;
        }
    }
    drop(so);
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
        let _ = child.wait();
    }
    Some(out)
}

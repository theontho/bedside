//! The page `O` opens on the selected process: its threads, its open files
//! and its environment. Only for the user's own processes on this machine;
//! read once when asked for, gone when the page closes, never sent. An
//! environment often holds secrets: it is read only when `e` is pressed,
//! and at privacy 1 and 2 there is no page.
use super::btop::Rect;
use super::btop::{Ctx, panel, tag, tag_r};
use super::draw::{ListScroll, more_tag};
use super::input::{Act, Hits, Nav};
use super::term::{Screen, Style};
use super::ulen;

/// Most lines read for a page.
const MAX_LINES: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Threads,
    Files,
    Env,
}

pub(crate) struct View {
    pid: i32,
    name: String,
    /// when the process started: a pid used again is another process
    start: u64,
    /// true for the user's own process (threads, files, and env); false on
    /// macOS when opened via `macos-helper` for another user's threads only.
    own_only: bool,
    page: Page,
    /// the page's lines, or why there are none
    lines: Result<Vec<String>, String>,
    scroll: ListScroll,
}

impl View {
    /// The threads of `pid`; Err: not a process the page is for.
    pub fn open(pid: i32, name: &str) -> Result<View, String> {
        match own_start(pid) {
            Ok(start) => {
                let mut v = View { pid, name: name.into(), start, own_only: true, page: Page::Threads, lines: Ok(Vec::new()), scroll: ListScroll::default() };
                v.read(Page::Threads);
                Ok(v)
            }
            #[cfg(target_os = "macos")]
            Err(e) if e == NOT_OWN => {
                let start = mac::any_start(pid)?;
                let rows = mac::helper_threads(pid).ok_or(e)?;
                if mac::any_start(pid).ok() != Some(start) {
                    return Err(GONE.into());
                }
                Ok(View { pid, name: name.into(), start, own_only: false, page: Page::Threads, lines: Ok(rows), scroll: ListScroll::default() })
            }
            Err(e) => Err(e),
        }
    }

    fn read(&mut self, page: Page) {
        self.page = page;
        self.scroll = ListScroll::default();
        let check = |own: bool, pid: i32| -> Result<u64, String> {
            #[cfg(target_os = "macos")]
            if !own {
                return mac::any_start(pid);
            }
            let _ = own;
            own_start(pid)
        };
        let same = |r: Result<u64, String>| r.and_then(|s| if s == self.start { Ok(()) } else { Err(GONE.to_string()) });
        self.lines = same(check(self.own_only, self.pid))
            .and_then(|()| {
                #[cfg(target_os = "macos")]
                if !self.own_only {
                    return match page {
                        Page::Threads => mac::helper_threads(self.pid).ok_or_else(|| UNREADABLE.to_string()),
                        Page::Files | Page::Env => Err(NOT_OWN.to_string()),
                    };
                }
                match page {
                    Page::Threads => threads(self.pid),
                    Page::Files => files(self.pid),
                    Page::Env => env(self.pid),
                }
            })
            // still the same process after it was read
            .and_then(|l| same(check(self.own_only, self.pid)).map(|()| l));
    }

    /// A key on the page; true when it did something.
    pub fn on_key(&mut self, k: u8) -> bool {
        match k {
            b't' => self.read(Page::Threads),
            b'f' => self.read(Page::Files),
            b'e' => self.read(Page::Env),
            b'r' => self.read(self.page),
            b'j' => return self.nav(Nav::Down),
            b'k' => return self.nav(Nav::Up),
            _ => return false,
        }
        true
    }

    pub fn nav(&mut self, n: Nav) -> bool {
        self.scroll.nav(n)
    }

    pub fn draw(&self, cx: &Ctx, s: &mut Screen, hits: &mut Hits) {
        hits.clear();
        if s.w < 24 || s.h < 8 {
            let y = s.h / 2;
            s.repeat(0, y, ' ', s.w, Style::PLAIN);
            s.text(0, y, "process: too small · q closes", Style::BOLD, s.w);
            return;
        }
        let th = cx.th;
        let w = if s.w <= 84 { s.w } else { (s.w - 4).min(140) };
        let h = s.h - 2;
        let r = Rect { x: (s.w - w) / 2, y: 1, w, h };
        let fill = Style { fg: th.main_fg, bg: cx.bg_ink(), bold: false, dim: false };
        panel(cx, s, r, th.proc_box, fill);
        let title = format!("{} · {}", self.pid, self.name);
        tag(cx, s, r, 2, 0, th.proc_box, &[(super::cut(&title, w.saturating_sub(14)), cx.title_st())], false);
        let cw = tag_r(cx, s, r, w - 1, 0, th.proc_box, &[("×", cx.hi_st()), (" close", cx.gtext())], false);
        if cw > 0 {
            hits.add(r.x + w - 1 - cw, r.y, cw, 1, Act::Key(b'q'));
        }
        let in_ = cx.reg(r).sub(1, 1, w - 2, h - 2);
        let mut x = 1;
        for (page, key, rest) in [(Page::Threads, "t", "hreads"), (Page::Files, "f", "iles"), (Page::Env, "e", "nvironment")] {
            let x0 = x;
            x += in_.text(s, x, 0, key, cx.hi_st());
            x += in_.text(s, x, 0, rest, if page == self.page { cx.title_st() } else { cx.gtext() });
            hits.add(in_.r.x + x0, in_.r.y, x - x0, 1, Act::Key(key.as_bytes()[0]));
            x += 2;
        }
        if x + 12 <= in_.r.w {
            in_.text(s, x, 0, "r", cx.hi_st());
            in_.text(s, x + 1, 0, " reads again", cx.gtext());
        }
        let room = in_.r.h - 2;
        let lines = match &self.lines {
            Ok(l) => l,
            Err(e) => {
                for (i, l) in super::storageview::wrap(e, in_.r.w - 2).iter().take(room).enumerate() {
                    in_.text(s, 1, 2 + i, l, cx.gtext());
                }
                return;
            }
        };
        let head = match self.page {
            Page::Threads => "     TID  STATE         CPU TIME  NAME",
            Page::Files => {
                if cfg!(windows) {
                    "  HANDLE  OPEN"
                } else {
                    "  FD  OPEN"
                }
            }
            Page::Env => "VARIABLE",
        };
        in_.text(s, 1, 1, head, cx.title_st());
        let first = self.scroll.layout(lines.len(), room);
        for (y, l) in lines.iter().skip(first).take(room).enumerate() {
            in_.text(s, 1, 2 + y, super::cut(l, in_.r.w - 2), fill);
        }
        let more = more_tag(first, room.min(lines.len()), lines.len());
        if ulen(&more) + 4 < w {
            tag_r(cx, s, r, w - 1, h - 1, th.proc_box, &[(&more, cx.gtext())], true);
        }
    }
}

const GONE: &str = "the process has exited";
const NOT_OWN: &str = "only for your own processes";
const UNREADABLE: &str = "the system does not let bedside read this";

fn thread_line(tid: u64, state: &str, cpu: f64, name: &str) -> String {
    format!("{tid:>8}  {state:<12} {:>9}  {name}", &*super::panels::fmt_time(cpu))
}

/// The `NAME=value` strings of an environment block.
#[cfg(unix)]
fn env_lines(block: &[u8]) -> Vec<String> {
    let mut v: Vec<String> = block.split(|&b| b == 0).take_while(|s| !s.is_empty()).take(MAX_LINES).map(|s| String::from_utf8_lossy(s).into_owned()).collect();
    v.sort();
    v
}

#[cfg(target_os = "linux")]
use linux::{env, files, own_start, threads};
#[cfg(target_os = "macos")]
use mac::{env, files, own_start, threads};
#[cfg(windows)]
use win::{env, files, own_start, threads};

#[cfg(windows)]
mod win {
    use super::*;
    use crate::win::Handle;
    use crate::win::ffi::*;

    pub fn own_start(pid: i32) -> Result<u64, String> {
        let Ok(pid) = u32::try_from(pid) else { return Err(GONE.into()) };
        if pid == 0 {
            return Err(NOT_OWN.into());
        }
        let Some(start) = crate::win::procs::start_of(pid) else {
            // Distinguish exited process from another user's unreadable process.
            return if crate::win::procs::find_pid(pid).is_some() { Err(NOT_OWN.into()) } else { Err(GONE.into()) };
        };
        if pid != std::process::id() {
            let me = crate::win::procs::my_sid().ok_or_else(|| UNREADABLE.to_string())?;
            let owner = crate::win::procs::sid_of(pid).ok_or_else(|| NOT_OWN.to_string())?;
            if owner != me {
                return Err(NOT_OWN.into());
            }
        }
        Ok(start)
    }

    pub fn threads(pid: i32) -> Result<Vec<String>, String> {
        let Ok(pid) = u32::try_from(pid) else { return Err(GONE.into()) };
        let list = crate::win::procs::threads_of(pid, MAX_LINES).ok_or_else(|| GONE.to_string())?;
        Ok(list.into_iter().map(|t| thread_line(t.tid, t.state, t.cpu_s, &t.name)).collect())
    }

    /// Classify a file handle using non-blocking `NtQueryVolumeInformationFile`
    /// (`FileFsDeviceInformation`), calling `GetFinalPathNameByHandleW` only on
    /// disk / filesystem devices so synchronous pipes can never hang.
    fn describe_file_handle(h: HANDLE) -> Option<String> {
        let mut iosb = IO_STATUS_BLOCK::default();
        let mut dev = FILE_FS_DEVICE_INFORMATION::default();
        // SAFETY: valid handle and writable out-structs.
        let st = unsafe {
            NtQueryVolumeInformationFile(
                h,
                &mut iosb,
                (&mut dev as *mut FILE_FS_DEVICE_INFORMATION).cast(),
                std::mem::size_of::<FILE_FS_DEVICE_INFORMATION>() as u32,
                FileFsDeviceInformation,
            )
        };
        if st != 0 {
            return None;
        }
        match dev.DeviceType {
            FILE_DEVICE_DISK | FILE_DEVICE_DISK_FILE_SYSTEM | FILE_DEVICE_NETWORK_FILE_SYSTEM => {
                let mut buf = [0u16; 1024];
                // SAFETY: buf holds buf.len() UTF-16 units.
                let n = unsafe { GetFinalPathNameByHandleW(h, buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
                if n > 0 && n < buf.len() {
                    let s = String::from_utf16_lossy(&buf[..n]);
                    let clean = s.strip_prefix(r"\\?\UNC\").map(|r| format!(r"\\{r}")).or_else(|| s.strip_prefix(r"\\?\").map(str::to_string)).unwrap_or(s);
                    Some(clean)
                } else {
                    Some("file".into())
                }
            }
            FILE_DEVICE_NAMED_PIPE => Some("pipe".into()),
            FILE_DEVICE_NETWORK => Some("socket".into()),
            FILE_DEVICE_CONSOLE => Some("console".into()),
            _ => None,
        }
    }

    pub fn files(pid: i32) -> Result<Vec<String>, String> {
        let Ok(pid) = u32::try_from(pid) else { return Err(GONE.into()) };
        let is_self = pid == std::process::id();
        let proc_h =
            if is_self { None } else { Some(Handle::process(pid, PROCESS_QUERY_INFORMATION | PROCESS_DUP_HANDLE).ok_or_else(|| UNREADABLE.to_string())?) };
        // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
        let cur_proc = unsafe { GetCurrentProcess() };
        let target_h = proc_h.as_ref().map_or(cur_proc, |h| h.0);

        let mut buf: Vec<u64> = vec![0; 4096];
        let mut ret = 0u32;
        let mut ok = false;
        for _ in 0..4 {
            let cap = (buf.len() * 8).min(u32::MAX as usize) as u32;
            // SAFETY: buf is 8-aligned with `cap` writable bytes.
            let st = unsafe { NtQueryInformationProcess(target_h, ProcessHandleInformation, buf.as_mut_ptr().cast(), cap, &mut ret) };
            if st == STATUS_INFO_LENGTH_MISMATCH {
                let want = ((ret as usize).max(buf.len() * 16) + 4096).min(16 << 20);
                buf.resize(want.div_ceil(8), 0);
                continue;
            }
            ok = st == 0;
            break;
        }
        if !ok {
            return Err(UNREADABLE.into());
        }
        let bytes_len = (ret as usize).min(buf.len() * 8);
        if bytes_len < 16 {
            return Ok(Vec::new());
        }
        // SAFETY: header is two usizes (NumberOfHandles, Reserved), followed by entries.
        let snap = unsafe { &*(buf.as_ptr() as *const PROCESS_HANDLE_SNAPSHOT_INFORMATION) };
        let esz = std::mem::size_of::<PROCESS_HANDLE_TABLE_ENTRY_INFO>();
        let max_fit = (bytes_len - 16) / esz;
        let n = snap.NumberOfHandles.min(max_fit).min(MAX_LINES);
        let mut out: Vec<(usize, String)> = Vec::new();
        for i in 0..n {
            // SAFETY: i < max_fit guarantees entry is within buf[..bytes_len].
            let ent = unsafe { &*((buf.as_ptr() as *const u8).add(16 + i * esz) as *const PROCESS_HANDLE_TABLE_ENTRY_INFO) };
            let hv = ent.HandleValue;
            if hv.is_null() {
                continue;
            }
            let desc = if is_self {
                describe_file_handle(hv)
            } else {
                let mut dup: HANDLE = std::ptr::null_mut();
                // SAFETY: valid process handles and out-pointer.
                if unsafe { DuplicateHandle(target_h, hv, cur_proc, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS) } != 0 && !dup.is_null() {
                    let dup = Handle(dup);
                    describe_file_handle(dup.0)
                } else {
                    None
                }
            };
            if let Some(d) = desc {
                let val = hv as usize;
                out.push((val, format!("{val:>6x}  {d}")));
            }
        }
        out.sort_by_key(|(v, _)| *v);
        Ok(out.into_iter().map(|(_, l)| l).collect())
    }

    pub fn env(pid: i32) -> Result<Vec<String>, String> {
        let Ok(pid) = u32::try_from(pid) else { return Err(GONE.into()) };
        crate::win::procs::env_of(pid, MAX_LINES).ok_or_else(|| UNREADABLE.to_string())
    }
}

/// From `/proc`; compiled for macOS too, where the tests read a made-up one.
#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux {
    use super::*;
    use crate::procs::parse_stat;
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    pub fn own_start(pid: i32) -> Result<u64, String> {
        // SAFETY: geteuid cannot fail.
        own_start_at("/proc", pid, unsafe { libc::geteuid() })
    }

    pub fn threads(pid: i32) -> Result<Vec<String>, String> {
        // SAFETY: sysconf reads no memory of ours.
        threads_at("/proc", pid, unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64)
    }

    pub fn files(pid: i32) -> Result<Vec<String>, String> {
        files_at("/proc", pid)
    }

    pub fn env(pid: i32) -> Result<Vec<String>, String> {
        env_at("/proc", pid)
    }

    fn unreadable(e: std::io::Error) -> String {
        if e.kind() == std::io::ErrorKind::PermissionDenied { UNREADABLE.into() } else { GONE.into() }
    }

    pub fn own_start_at(root: &str, pid: i32, uid: u32) -> Result<u64, String> {
        let dir = format!("{root}/{pid}");
        if std::fs::metadata(&dir).map_err(|_| GONE)?.uid() != uid {
            return Err(NOT_OWN.into());
        }
        let stat = std::fs::read(format!("{dir}/stat")).map_err(|_| GONE)?;
        Ok(parse_stat(&stat).ok_or(GONE)?.start)
    }

    struct DirGuard(std::ptr::NonNull<libc::DIR>);

    impl Drop for DirGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from opendir and is closed once here.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    fn open_dir(path: &str) -> Result<DirGuard, String> {
        let cpath = std::ffi::CString::new(path).map_err(|_| GONE.to_string())?;
        // SAFETY: `cpath` is NUL-terminated.
        let raw = unsafe { libc::opendir(cpath.as_ptr()) };
        std::ptr::NonNull::new(raw).map(DirGuard).ok_or_else(|| unreadable(std::io::Error::last_os_error()))
    }

    fn parse_ascii_u64(b: &[u8]) -> Option<u64> {
        if b.is_empty() {
            return None;
        }
        let mut v = 0u64;
        for &c in b {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v.checked_mul(10)?.checked_add(u64::from(c - b'0'))?;
        }
        Some(v)
    }

    pub fn threads_at(root: &str, pid: i32, hz: f64) -> Result<Vec<String>, String> {
        let dir = open_dir(&format!("{root}/{pid}/task"))?;
        // SAFETY: `dir.0` is a live DIR*.
        let dfd = unsafe { libc::dirfd(dir.0.as_ptr()) };
        if dfd < 0 {
            return Err(GONE.into());
        }
        let mut v = Vec::new();
        let mut stat_buf = [0u8; 1024];
        let mut seen = 0usize;
        while seen < MAX_LINES {
            // SAFETY: `dir.0` is a live DIR*; returned pointer is valid until next readdir/closedir.
            let ent = unsafe { libc::readdir(dir.0.as_ptr()) };
            if ent.is_null() {
                break;
            }
            // SAFETY: `d_name` is NUL-terminated inside dirent.
            let bytes = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            seen += 1;
            let Some(tid) = parse_ascii_u64(bytes) else { continue };
            // one that ended meanwhile has no stat; openat + single pread avoids
            // per-thread PathBuf allocations and extra fstat/EOF read syscalls
            let Some(n) = crate::procs::read_at_parts(dfd, bytes, b"/stat", &mut stat_buf) else { continue };
            let Some(f) = parse_stat(&stat_buf[..n]) else { continue };
            let state = match f.state {
                b'R' => "running",
                b'S' => "sleeping",
                b'D' => "disk wait",
                b'T' | b't' => "stopped",
                b'I' => "idle",
                b'Z' | b'X' => "ended",
                _ => "-",
            };
            v.push((tid, thread_line(tid, state, f.ticks as f64 / hz, &String::from_utf8_lossy(f.comm))));
        }
        v.sort_unstable_by_key(|(tid, _)| *tid);
        Ok(v.into_iter().map(|(_, l)| l).collect())
    }

    pub fn files_at(root: &str, pid: i32) -> Result<Vec<String>, String> {
        let dir = open_dir(&format!("{root}/{pid}/fd"))?;
        // SAFETY: `dir.0` is a live DIR*.
        let dfd = unsafe { libc::dirfd(dir.0.as_ptr()) };
        if dfd < 0 {
            return Err(GONE.into());
        }
        let mut v = Vec::new();
        let mut link_buf = [0u8; 512];
        let mut big_buf: Vec<u8> = Vec::new();
        let mut seen = 0usize;
        while seen < MAX_LINES {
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
            seen += 1;
            let Some(fd) = parse_ascii_u64(bytes).and_then(|x| u32::try_from(x).ok()) else { continue };
            // SAFETY: `dfd` is an open directory fd, `dname` is NUL-terminated, `link_buf` is valid for its len.
            let r = unsafe { libc::readlinkat(dfd, dname.as_ptr(), link_buf.as_mut_ptr().cast(), link_buf.len()) };
            if r < 0 {
                continue;
            }
            let r = r as usize;
            let target: &[u8] = if r < link_buf.len() {
                &link_buf[..r]
            } else {
                // Rare >511-byte symlink target: retry with a 4 KiB buffer.
                if big_buf.len() < 4096 {
                    big_buf.resize(4096, 0);
                }
                // SAFETY: `dfd` is open, `dname` is NUL-terminated, `big_buf` is valid for its len.
                let r2 = unsafe { libc::readlinkat(dfd, dname.as_ptr(), big_buf.as_mut_ptr().cast(), big_buf.len()) };
                if r2 < 0 {
                    continue;
                }
                &big_buf[..r2 as usize]
            };
            v.push((fd, format!("{fd:>4}  {}", String::from_utf8_lossy(target))));
        }
        v.sort_unstable_by_key(|(fd, _)| *fd);
        Ok(v.into_iter().map(|(_, l)| l).collect())
    }

    pub fn env_at(root: &str, pid: i32) -> Result<Vec<String>, String> {
        let mut b = Vec::new();
        let f = std::fs::File::open(format!("{root}/{pid}/environ")).map_err(unreadable)?;
        f.take(1 << 20).read_to_end(&mut b).map_err(unreadable)?;
        Ok(env_lines(&b))
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use crate::collect::darwin::proc_pidinfo;

    // flavours of proc_pidinfo and proc_pidfdinfo (sys/proc_info.h)
    const LIST_FDS: i32 = 1;
    const SHORT_INFO: i32 = 13;
    const THREAD_BY_ID: i32 = 15;
    const LIST_THREAD_IDS: i32 = 28;
    const FD_VNODE_PATH: i32 = 2;
    const FD_SOCKET_INFO: i32 = 3;
    /// struct vnode_fdinfowithpath: proc_fileinfo (24), vnode_info (152),
    /// the path (1024)
    const VNODE_PATH_SIZE: usize = 1200;
    const VNODE_PATH_AT: usize = 176;
    /// sizeof(struct socket_fdinfo) and offsets from `<sys/proc_info.h>` (arm64/x86_64).
    pub(super) const SFI_SIZE: usize = 792;
    pub(super) const SOI_PROTOCOL: usize = 180;
    pub(super) const SOI_KIND: usize = 256;
    pub(super) const INSI_FPORT: usize = 264;
    pub(super) const INSI_LPORT: usize = 268;
    pub(super) const INSI_VFLAG: usize = 288;
    pub(super) const INSI_FADDR: usize = 296;
    pub(super) const INSI_LADDR: usize = 312;
    pub(super) const TCPSI_STATE: usize = 344;
    pub(super) const UNSI_ADDR_PATH: usize = 282;
    pub(super) const UNSI_CADDR_PATH: usize = 537;
    pub(super) const SOCKINFO_IN: i32 = 1;
    pub(super) const SOCKINFO_TCP: i32 = 2;
    pub(super) const SOCKINFO_UN: i32 = 3;
    pub(super) const INI_IPV6: u8 = 2;

    unsafe extern "C" {
        fn proc_pidfdinfo(pid: i32, fd: i32, flavor: i32, buf: *mut libc::c_void, size: i32) -> i32;
    }

    /// proc_pidinfo into `buf`: the bytes written.
    fn pidinfo<T: Copy>(pid: i32, flavor: i32, arg: u64, buf: &mut [T]) -> usize {
        let size = std::mem::size_of_val(buf) as i32;
        // SAFETY: buf is writable for `size` bytes, and the callers' types
        // (integers) take any of them.
        unsafe { proc_pidinfo(pid, flavor, arg, buf.as_mut_ptr().cast(), size) }.max(0) as usize
    }

    pub fn any_start(pid: i32) -> Result<u64, String> {
        Ok(crate::procs::kinfo(pid).ok_or(GONE)?.start_ms as u64)
    }

    pub fn helper_threads(pid: i32) -> Option<Vec<String>> {
        let rows = crate::macos_helper::pid_threads(pid)?;
        if rows.is_empty() {
            return None;
        }
        Some(rows.into_iter().map(|r| thread_line(r.tid, &r.state, r.cpu_ns as f64 / 1e9, &r.name)).collect())
    }

    /// Format a `struct socket_fdinfo` (`PROC_PIDFDSOCKETINFO`) into a concise
    /// human-readable endpoint description (`tcp ...`, `udp ...`, `unix ...`).
    pub(super) fn decode_socket_fd(b: &[u8]) -> Option<String> {
        use std::net::IpAddr;
        if b.len() < SFI_SIZE {
            return None;
        }
        let i32_at = |at: usize| i32::from_ne_bytes(b[at..at + 4].try_into().unwrap_or_default());
        let addr_at = |at: usize, ipv6: bool| -> Option<IpAddr> {
            let raw: [u8; 16] = b[at..at + 16].try_into().ok()?;
            if ipv6 { Some(IpAddr::from(raw)) } else { Some(IpAddr::from(<[u8; 4]>::try_from(&raw[12..16]).ok()?)) }
        };
        let fmt_ep = |a: IpAddr, port: u16| match a {
            IpAddr::V4(v4) => format!("{v4}:{port}"),
            IpAddr::V6(v6) => format!("[{v6}]:{port}"),
        };
        match i32_at(SOI_KIND) {
            SOCKINFO_TCP => {
                let ipv6 = b[INSI_VFLAG] & INI_IPV6 != 0;
                let lport = u16::from_be(i32_at(INSI_LPORT) as u16);
                let fport = u16::from_be(i32_at(INSI_FPORT) as u16);
                let laddr = addr_at(INSI_LADDR, ipv6)?;
                let st = match i32_at(TCPSI_STATE) {
                    0 => "CLOSED",
                    1 => "LISTEN",
                    2 => "SYN_SENT",
                    3 => "SYN_RECV",
                    4 => "ESTABLISHED",
                    5 => "CLOSE_WAIT",
                    6 => "FIN_WAIT_1",
                    7 => "CLOSING",
                    8 => "LAST_ACK",
                    9 => "FIN_WAIT_2",
                    10 => "TIME_WAIT",
                    _ => "",
                };
                let lep = fmt_ep(laddr, lport);
                if fport == 0 {
                    Some(if st.is_empty() { format!("tcp {lep}") } else { format!("tcp {lep} ({st})") })
                } else {
                    let fep = fmt_ep(addr_at(INSI_FADDR, ipv6)?, fport);
                    Some(if st.is_empty() { format!("tcp {lep} -> {fep}") } else { format!("tcp {lep} -> {fep} ({st})") })
                }
            }
            SOCKINFO_IN if i32_at(SOI_PROTOCOL) == libc::IPPROTO_UDP => {
                let ipv6 = b[INSI_VFLAG] & INI_IPV6 != 0;
                let lport = u16::from_be(i32_at(INSI_LPORT) as u16);
                let fport = u16::from_be(i32_at(INSI_FPORT) as u16);
                let lep = fmt_ep(addr_at(INSI_LADDR, ipv6)?, lport);
                if fport == 0 { Some(format!("udp {lep}")) } else { Some(format!("udp {lep} -> {}", fmt_ep(addr_at(INSI_FADDR, ipv6)?, fport))) }
            }
            SOCKINFO_UN => {
                let cstr = |off: usize| -> Option<String> {
                    let end = (off + 104).min(b.len());
                    let s = b[off..end].split(|&c| c == 0).next().unwrap_or_default();
                    (!s.is_empty()).then(|| String::from_utf8_lossy(s).into_owned())
                };
                match cstr(UNSI_ADDR_PATH).or_else(|| cstr(UNSI_CADDR_PATH)) {
                    Some(path) => Some(format!("unix {path}")),
                    None => Some("unix socket".into()),
                }
            }
            _ => None,
        }
    }

    pub fn own_start(pid: i32) -> Result<u64, String> {
        // proc_bsdshortinfo: pid, ppid, pgid, status, comm (16 bytes),
        // flags, uid (effective)
        let mut b = [0u32; 16];
        if pidinfo(pid, SHORT_INFO, 0, &mut b) != 64 || b[0] != pid as u32 {
            return Err(GONE.into());
        }
        // SAFETY: geteuid cannot fail.
        if b[9] != unsafe { libc::geteuid() } {
            return Err(NOT_OWN.into());
        }
        Ok(crate::procs::kinfo(pid).ok_or(GONE)?.start_ms as u64)
    }

    pub fn threads(pid: i32) -> Result<Vec<String>, String> {
        let mut ids = vec![0u64; MAX_LINES];
        let n = pidinfo(pid, LIST_THREAD_IDS, 0, &mut ids) / 8;
        if n == 0 {
            return Err(UNREADABLE.into());
        }
        let mut v = Vec::new();
        for &id in &ids[..n.min(MAX_LINES)] {
            // proc_threadinfo: user and system time (ns), then usage,
            // policy, run state and five more i32, then the name (64 bytes)
            let mut t = [0u8; 112];
            if pidinfo(pid, THREAD_BY_ID, id, &mut t) != t.len() {
                continue; // ended meanwhile
            }
            let ns = |at: usize| u64::from_ne_bytes(t[at..at + 8].try_into().unwrap_or_default()) as f64;
            let state = match t[24] {
                1 => "running",
                2 => "stopped",
                3 => "waiting",
                4 => "blocked",
                5 => "halted",
                _ => "-",
            };
            let name = t[48..].split(|&b| b == 0).next().unwrap_or_default();
            v.push(thread_line(id, state, (ns(0) + ns(8)) / 1e9, &String::from_utf8_lossy(name)));
        }
        Ok(v)
    }

    pub fn files(pid: i32) -> Result<Vec<String>, String> {
        // proc_fdinfo: the descriptor and its type
        let mut fds = vec![[0u32; 2]; MAX_LINES];
        let n = pidinfo(pid, LIST_FDS, 0, &mut fds) / 8;
        if n == 0 && pidinfo(pid, LIST_THREAD_IDS, 0, &mut [0u64; 1]) == 0 {
            return Err(UNREADABLE.into());
        }
        fds.truncate(n);
        fds.sort_unstable();
        Ok(fds.iter().map(|&[fd, kind]| format!("{fd:>4}  {}", what(pid, fd as i32, kind))).collect())
    }

    fn what(pid: i32, fd: i32, kind: u32) -> String {
        let name = match kind {
            1 => {
                let mut b = [0u8; VNODE_PATH_SIZE];
                // SAFETY: b is writable for its length.
                let n = unsafe { proc_pidfdinfo(pid, fd, FD_VNODE_PATH, b.as_mut_ptr().cast(), b.len() as i32) };
                let path = b[VNODE_PATH_AT..].split(|&c| c == 0).next().unwrap_or_default();
                if n as usize == b.len() && !path.is_empty() {
                    return String::from_utf8_lossy(path).into_owned();
                }
                "file"
            }
            2 => {
                let mut sfi = [0u8; SFI_SIZE];
                // SAFETY: sfi holds SFI_SIZE bytes matching struct socket_fdinfo.
                let n = unsafe { proc_pidfdinfo(pid, fd, FD_SOCKET_INFO, sfi.as_mut_ptr().cast(), SFI_SIZE as i32) };
                if n as usize == SFI_SIZE
                    && let Some(desc) = decode_socket_fd(&sfi)
                {
                    return desc;
                }
                "socket"
            }
            3 => "shared memory",
            4 => "semaphore",
            5 => "kqueue",
            6 => "pipe",
            7 => "fsevents",
            _ => "other",
        };
        name.to_string()
    }

    pub fn env(pid: i32) -> Result<Vec<String>, String> {
        let mut buf = vec![0u8; 1 << 20];
        let mut len = buf.len();
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        // SAFETY: buf holds len bytes; mib has 3 entries.
        let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
        let v = if rc == 0 { env_lines(crate::procs::procargs2_env(&buf[..len])) } else { Vec::new() };
        if !v.is_empty() {
            return Ok(v);
        }
        if let Some(res) = crate::macos_helper::pid_env_all(pid) {
            return res;
        }
        Err("macOS gives a process's environment to root only".into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// This process's own threads, files and (its own also on macOS)
    /// environment; another user's process is refused.
    #[test]
    fn reads_the_own_process() {
        let pid = std::process::id() as i32;
        let path = std::env::current_exe().unwrap();
        let held = std::fs::File::open(&path).unwrap();
        let mut v = View::open(pid, "me").unwrap();
        let has = |v: &View, t: &str| v.lines.as_ref().unwrap().iter().any(|l| l.contains(t));
        // the thread a test runs on is named after it
        assert!(has(&v, "reads_the_own") || has(&v, "running"), "{:?}", v.lines);
        assert!(v.on_key(b'f'));
        assert!(has(&v, path.file_name().unwrap().to_str().unwrap()), "{:?}", v.lines);
        drop(held);
        assert!(v.on_key(b'e') && v.page == Page::Env);
        assert!(has(&v, "PATH="));
        // the pid is another process's now
        v.start += 1;
        assert!(v.on_key(b'e'));
        assert_eq!(v.lines.as_ref().unwrap_err(), GONE);
        // SAFETY: geteuid cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            match View::open(1, "init") {
                Err(e) => assert_eq!(e, NOT_OWN),
                #[cfg(target_os = "macos")]
                Ok(mut init_v) => {
                    // When the updated root helper is active, threads of PID 1 are readable
                    // while files and environment remain restricted to own processes.
                    assert!(init_v.lines.as_ref().is_ok_and(|l| !l.is_empty()));
                    assert!(init_v.on_key(b'f'));
                    assert_eq!(init_v.lines.as_ref().unwrap_err(), NOT_OWN);
                    assert!(init_v.on_key(b'e'));
                    assert_eq!(init_v.lines.as_ref().unwrap_err(), NOT_OWN);
                }
                #[cfg(not(target_os = "macos"))]
                Ok(_) => panic!("expected NOT_OWN for PID 1"),
            }
        }
        assert_eq!(View::open(i32::MAX, "none").err().as_deref(), Some(GONE));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_socket_fd_decodes_tcp_udp_and_unix() {
        let put_i32 = |b: &mut [u8], at: usize, v: i32| b[at..at + 4].copy_from_slice(&v.to_ne_bytes());

        // TCP IPv4 LISTEN on 127.0.0.1:8080
        let mut b = [0u8; mac::SFI_SIZE];
        put_i32(&mut b, mac::SOI_KIND, mac::SOCKINFO_TCP);
        put_i32(&mut b, mac::TCPSI_STATE, 1);
        put_i32(&mut b, mac::INSI_LPORT, i32::from(8080u16.to_be()));
        b[mac::INSI_LADDR + 12..mac::INSI_LADDR + 16].copy_from_slice(&[127, 0, 0, 1]);
        assert_eq!(mac::decode_socket_fd(&b).as_deref(), Some("tcp 127.0.0.1:8080 (LISTEN)"));

        // TCP IPv6 ESTABLISHED [::1]:443 -> [::1]:54321
        let mut b6 = [0u8; mac::SFI_SIZE];
        put_i32(&mut b6, mac::SOI_KIND, mac::SOCKINFO_TCP);
        put_i32(&mut b6, mac::TCPSI_STATE, 4);
        b6[mac::INSI_VFLAG] = mac::INI_IPV6;
        put_i32(&mut b6, mac::INSI_LPORT, i32::from(443u16.to_be()));
        put_i32(&mut b6, mac::INSI_FPORT, i32::from(54321u16.to_be()));
        b6[mac::INSI_LADDR + 15] = 1;
        b6[mac::INSI_FADDR + 15] = 1;
        assert_eq!(mac::decode_socket_fd(&b6).as_deref(), Some("tcp [::1]:443 -> [::1]:54321 (ESTABLISHED)"));

        // UDP bound on 0.0.0.0:5353
        let mut bu = [0u8; mac::SFI_SIZE];
        put_i32(&mut bu, mac::SOI_KIND, mac::SOCKINFO_IN);
        put_i32(&mut bu, mac::SOI_PROTOCOL, libc::IPPROTO_UDP);
        put_i32(&mut bu, mac::INSI_LPORT, i32::from(5353u16.to_be()));
        assert_eq!(mac::decode_socket_fd(&bu).as_deref(), Some("udp 0.0.0.0:5353"));

        // UNIX domain socket with path
        let mut bx = [0u8; mac::SFI_SIZE];
        put_i32(&mut bx, mac::SOI_KIND, mac::SOCKINFO_UN);
        let p = b"/var/run/bedside-helper.sock";
        bx[mac::UNSI_ADDR_PATH..mac::UNSI_ADDR_PATH + p.len()].copy_from_slice(p);
        assert_eq!(mac::decode_socket_fd(&bx).as_deref(), Some("unix /var/run/bedside-helper.sock"));
    }

    /// Linux's files, from a made-up /proc.
    #[test]
    fn reads_a_made_up_proc() {
        let dir = crate::store::TmpDir::new("procpage");
        let p = dir.0.join("42");
        std::fs::create_dir_all(p.join("task/43")).unwrap();
        std::fs::create_dir_all(p.join("task/42")).unwrap();
        std::fs::create_dir_all(p.join("fd")).unwrap();
        let stat = |id: u32, name: &str| format!("{id} ({name}) S 1 42 42 0 -1 0 0 0 0 0 150 50 0 0 20 0 2 0 777 1000 10 0\n");
        std::fs::write(p.join("stat"), stat(42, "srv")).unwrap();
        std::fs::write(p.join("task/42/stat"), stat(42, "srv")).unwrap();
        std::fs::write(p.join("task/43/stat"), stat(43, "wor) ker")).unwrap();
        std::fs::write(p.join("environ"), b"B=2\0A=1\0").unwrap();
        for (fd, to) in [("10", "/var/log/x"), ("3", "socket:[99]")] {
            std::os::unix::fs::symlink(to, p.join("fd").join(fd)).unwrap();
        }
        // Long symlink target (>512 bytes) exercises the readlinkat heap fallback,
        // and non-numeric entries in task/ and fd/ are skipped cleanly.
        let long_path = format!("/tmp/{}", "a".repeat(600));
        std::os::unix::fs::symlink(&long_path, p.join("fd/25")).unwrap();
        std::fs::write(p.join("fd/not_an_fd"), b"").unwrap();
        std::fs::create_dir_all(p.join("task/not_a_tid")).unwrap();
        let r = dir.0.to_str().unwrap();
        // SAFETY: geteuid cannot fail.
        let me = unsafe { libc::geteuid() };
        assert_eq!(linux::own_start_at(r, 42, me), Ok(777));
        assert_eq!(linux::own_start_at(r, 42, me + 1), Err(NOT_OWN.into()));
        assert_eq!(linux::own_start_at(r, 41, me), Err(GONE.into()));
        let t = linux::threads_at(r, 42, 100.0).unwrap();
        assert_eq!(t, ["      42  sleeping       0:02.00  srv", "      43  sleeping       0:02.00  wor) ker"]);
        assert_eq!(linux::files_at(r, 42).unwrap(), ["   3  socket:[99]", "  10  /var/log/x", &format!("  25  {long_path}")]);
        assert_eq!(linux::env_at(r, 42).unwrap(), ["A=1", "B=2"]);
        assert_eq!(linux::threads_at(r, 99999, 100.0).unwrap_err(), GONE);
        assert_eq!(linux::files_at(r, 99999).unwrap_err(), GONE);
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    #[test]
    fn reads_own_and_child_process_on_windows() {
        let pid = std::process::id() as i32;
        let path = std::env::current_exe().unwrap();
        let held = std::fs::File::open(&path).unwrap();
        let mut v = View::open(pid, "me").unwrap();
        let lines = v.lines.as_ref().unwrap();
        assert!(!lines.is_empty(), "expected at least one thread");
        assert!(v.on_key(b'f'));
        let fname = path.file_name().unwrap().to_str().unwrap();
        assert!(v.lines.as_ref().unwrap().iter().any(|l| l.contains(fname)), "expected open exe handle {fname:?} in {:?}", v.lines);
        drop(held);
        assert!(v.on_key(b'e') && v.page == Page::Env);
        assert!(v.lines.as_ref().unwrap().iter().any(|l| l.to_ascii_uppercase().starts_with("PATH=")));

        // PID reuse guard
        v.start += 1;
        assert!(v.on_key(b'e'));
        assert_eq!(v.lines.as_ref().unwrap_err(), GONE);

        // Non-existent PID -> GONE; System (PID 4) -> NOT_OWN
        assert_eq!(View::open(i32::MAX, "none").err().as_deref(), Some(GONE));
        assert_eq!(View::open(4, "System").err().as_deref(), Some(NOT_OWN));

        // Child process: verify cross-process threads, files, and PEB environment reading
        let mut child =
            std::process::Command::new("cmd.exe").args(["/C", "ping -n 30 127.0.0.1 >nul"]).env("BEDSIDE_PROCPAGE_TEST", "hello_peb").spawn().unwrap();
        let cpid = child.id() as i32;
        // Brief pause for child process startup/PEB initialization
        std::thread::sleep(std::time::Duration::from_millis(150));
        let cv = View::open(cpid, "cmd");
        let env_res = win::env(cpid);
        let _ = child.kill();
        let _ = child.wait();
        let cv = cv.expect("View::open on own child process");
        assert!(!cv.lines.as_ref().unwrap().is_empty());
        let env_lines = env_res.expect("win::env on own child process");
        assert!(env_lines.iter().any(|l| l == "BEDSIDE_PROCPAGE_TEST=hello_peb"), "missing test env var in {env_lines:?}");
    }

    #[test]
    fn env_lines_utf16_splits_and_sorts() {
        let block: Vec<u16> = "B=2\0A=1\0\0IGNORED=3\0".encode_utf16().collect();
        assert_eq!(crate::win::procs::env_lines_utf16(&block, MAX_LINES), ["A=1", "B=2"]);
    }
}

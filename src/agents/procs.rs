//! Running agent processes: which processes are agents (by name, or the
//! script a node/bun process runs), their working directory, and the CPU
//! time and memory of each one's process tree (tools, MCP servers). Only
//! read when a client asks for the live session list.
use super::parse::Kind;
use crate::sys::FastBuildHasher;
use std::collections::HashMap;

type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;

/// One process of the table.
#[derive(Clone, Debug, Default)]
pub struct PInfo {
    pub pid: i32,
    pub ppid: i32,
    /// start time (an identity, in the OS's unit)
    pub start: u64,
    pub comm: String,
    /// CPU time (ns) and resident memory (bytes), when already known
    /// (Linux: from the same /proc read)
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub cpu_ns: Option<u64>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub rss: Option<u64>,
}

/// An agent process with its tree totals.
#[derive(Clone, Debug, Default)]
pub struct Agent {
    pub kind: Option<Kind>,
    pub pid: i32,
    pub start: u64,
    pub cwd: String,
    pub cpu_ns: u64,
    pub rss: u64,
    pub nprocs: u32,
    /// PIDs in this agent's process tree (for linking agent-coord leases).
    pub pids: Vec<i32>,
}

/// Agent kind from a process name, or (for script runtimes) from the
/// first arguments.
pub fn classify(comm: &str, args: &[&str]) -> Option<Kind> {
    let by_name = |n: &str| -> Option<Kind> {
        match n {
            "claude" => Some(Kind::Claude),
            "codex" => Some(Kind::Codex),
            "pi" | "omp" => Some(Kind::Pi),
            "copilot" => Some(Kind::Copilot),
            "agy" => Some(Kind::Agy),
            "opencode" => Some(Kind::OpenCode),
            _ => None,
        }
    };
    if let Some(k) = by_name(comm) {
        return Some(k);
    }
    // Claude Code's native binary is named after its version (e.g. 2.1.3)
    if !comm.is_empty() && comm.bytes().all(|c| c == b'.' || c.is_ascii_digit()) && comm.matches('.').count() == 2 {
        return Some(Kind::Claude);
    }
    if !matches!(comm, "node" | "bun" | "deno") && !comm.starts_with("node-") {
        return None;
    }
    for a in args.iter().skip(1).take(3) {
        if a.starts_with('-') {
            continue;
        }
        // Windows paths: C:\...\node_modules\@openai\codex\bin\codex.js
        let a = &a.replace('\\', "/");
        for (pkg, k) in [
            ("@anthropic-ai/claude-code", Kind::Claude),
            ("@openai/codex", Kind::Codex),
            ("pi-coding-agent", Kind::Pi),
            ("@github/copilot", Kind::Copilot),
            ("opencode-ai", Kind::OpenCode),
        ] {
            if a.contains(pkg) {
                return Some(k);
            }
        }
        let base = a.rsplit('/').next().unwrap_or(a);
        let base = base.trim_end_matches(".js").trim_end_matches(".mjs").trim_end_matches(".cjs");
        if let Some(k) = by_name(base) {
            return Some(k);
        }
    }
    None
}

/// Agents of `table` (with `args(pid)` for script runtimes): the outermost
/// process of each kind (a wrapper's native child is part of its tree).
pub fn find_agents(table: &[PInfo], mut args: impl FnMut(i32) -> Vec<String>) -> Vec<(usize, Kind)> {
    let mut kind_of: FastMap<i32, Kind> = FastMap::with_hasher(FastBuildHasher::default());
    for p in table {
        let a = if matches!(p.comm.as_str(), "node" | "bun" | "deno") || p.comm.starts_with("node-") { args(p.pid) } else { Vec::new() };
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        if let Some(k) = classify(&p.comm, &refs) {
            kind_of.insert(p.pid, k);
        }
    }
    if kind_of.is_empty() {
        return Vec::new();
    }
    let mut parent: FastMap<i32, i32> = FastMap::with_capacity_and_hasher(table.len(), FastBuildHasher::default());
    for p in table {
        parent.insert(p.pid, p.ppid);
    }
    let mut out = Vec::new();
    for (i, p) in table.iter().enumerate() {
        let Some(&k) = kind_of.get(&p.pid) else { continue };
        // an ancestor of the same kind owns it
        let (mut q, mut hops, mut inner) = (p.ppid, 0, false);
        while q > 1 && hops < 16 {
            if kind_of.get(&q) == Some(&k) {
                inner = true;
                break;
            }
            q = parent.get(&q).copied().unwrap_or(0);
            hops += 1;
        }
        if !inner {
            out.push((i, k));
        }
    }
    out
}

fn build_kids(table: &[PInfo]) -> FastMap<i32, Vec<usize>> {
    let mut kids: FastMap<i32, Vec<usize>> = FastMap::with_capacity_and_hasher(table.len() / 2, FastBuildHasher::default());
    for (i, p) in table.iter().enumerate() {
        if p.pid != p.ppid {
            kids.entry(p.ppid).or_default().push(i);
        }
    }
    kids
}

fn tree_with(table: &[PInfo], kids: &FastMap<i32, Vec<usize>>, root: usize) -> Vec<usize> {
    let mut out = vec![root];
    let mut k = 0;
    while k < out.len() && out.len() < 4096 {
        if let Some(ch) = kids.get(&table[out[k]].pid) {
            out.extend(ch.iter().copied().filter(|&c| table[c].pid > 0));
        }
        k += 1;
    }
    out
}

/// Members of the tree rooted at table[root] (indices, root first).
#[cfg(test)]
pub fn tree(table: &[PInfo], root: usize) -> Vec<usize> {
    let kids = build_kids(table);
    tree_with(table, &kids, root)
}

// ---------------------------------------------------------------- OS readers

#[cfg(target_os = "linux")]
fn fmt_proc_path(buf: &mut [u8; 40], pid: i32, suffix: &[u8]) -> *const libc::c_char {
    let mut n = 0;
    buf[..6].copy_from_slice(b"/proc/");
    n += 6;
    let mut tmp = [0u8; 12];
    let mut v = pid.max(0) as u32;
    let mut d = 0;
    loop {
        tmp[d] = b'0' + (v % 10) as u8;
        v /= 10;
        d += 1;
        if v == 0 {
            break;
        }
    }
    for i in (0..d).rev() {
        buf[n] = tmp[i];
        n += 1;
    }
    buf[n..n + suffix.len()].copy_from_slice(suffix);
    buf[n + suffix.len()] = 0;
    buf.as_ptr() as *const libc::c_char
}

#[cfg(target_os = "linux")]
pub fn table() -> Vec<PInfo> {
    let mut out = Vec::with_capacity(512);
    // SAFETY: sysconf has no preconditions.
    let (hz, page) = unsafe { (libc::sysconf(libc::_SC_CLK_TCK).max(1) as u64, libc::sysconf(libc::_SC_PAGESIZE).max(1) as u64) };
    // SAFETY: c"/proc" is a valid NUL-terminated path.
    let dir = unsafe { libc::opendir(c"/proc".as_ptr()) };
    if dir.is_null() {
        return out;
    }
    // SAFETY: dir is non-null and open until closedir below.
    let dfd = unsafe { libc::dirfd(dir) };
    let mut sub = [0u8; 32];
    let mut buf = [0u8; 1024];
    loop {
        // SAFETY: dir is valid and single-threaded here.
        let ent = unsafe { libc::readdir(dir) };
        if ent.is_null() {
            break;
        }
        // SAFETY: d_name is a NUL-terminated C string inside dirent.
        let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()).to_bytes() };
        if name.is_empty() || name.len() > 10 || !name[0].is_ascii_digit() {
            continue;
        }
        let mut pid = 0i32;
        let mut ok = true;
        for &b in name {
            if !b.is_ascii_digit() {
                ok = false;
                break;
            }
            pid = pid.saturating_mul(10).saturating_add((b - b'0') as i32);
        }
        if !ok || pid <= 0 {
            continue;
        }
        sub[..name.len()].copy_from_slice(name);
        sub[name.len()..name.len() + 6].copy_from_slice(b"/stat\0");
        // SAFETY: dfd is open /proc fd; sub is NUL-terminated.
        let fd = unsafe { libc::openat(dfd, sub.as_ptr() as *const libc::c_char, libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            continue;
        }
        // SAFETY: buf is writable for its length; fd is open and closed below.
        let k = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        unsafe { libc::close(fd) };
        if k <= 0 {
            continue;
        }
        let Some(st) = crate::procs::parse_stat(&buf[..k as usize]) else { continue };
        out.push(PInfo {
            pid,
            ppid: st.ppid,
            start: st.start,
            comm: String::from_utf8_lossy(st.comm).into_owned(),
            cpu_ns: Some(st.ticks.saturating_mul(1_000_000_000) / hz),
            rss: Some(st.rss_pages.saturating_mul(page)),
        });
    }
    // SAFETY: dir was returned non-null by opendir.
    unsafe { libc::closedir(dir) };
    out
}

#[cfg(target_os = "linux")]
pub fn args(pid: i32) -> Vec<String> {
    let mut path = [0u8; 40];
    let p = fmt_proc_path(&mut path, pid, b"/cmdline");
    // SAFETY: p is NUL-terminated.
    let fd = unsafe { libc::open(p, libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Vec::new();
    }
    let mut buf = [0u8; 4096];
    // SAFETY: buf is writable for its length; fd is closed below.
    let k = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    unsafe { libc::close(fd) };
    if k <= 0 {
        return Vec::new();
    }
    buf[..k as usize].split(|&c| c == 0).take(4).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

#[cfg(target_os = "linux")]
pub fn cwd(pid: i32) -> String {
    let mut path = [0u8; 40];
    let p = fmt_proc_path(&mut path, pid, b"/cwd");
    let mut buf = [0u8; 1024];
    // SAFETY: p is NUL-terminated; buf is writable for its length.
    let k = unsafe { libc::readlink(p, buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if k <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..k as usize]).into_owned()
}


#[cfg(target_os = "linux")]
impl Usage {
    pub fn new() -> Self {
        Usage
    }
    /// (CPU ns, RSS bytes) of one process (already in the Linux table).
    pub fn read(&mut self, p: &PInfo) -> Option<(u64, u64)> {
        Some((p.cpu_ns?, p.rss?))
    }
}

#[cfg(target_os = "macos")]
pub fn table() -> Vec<PInfo> {
    use crate::collect::darwin as d;
    let mut t = crate::jobs::ProcTable::default();
    if !t.load() {
        return Vec::new();
    }
    t.procs
        .iter()
        .map(|p| {
            let mut nb = [0u8; 64];
            // SAFETY: nb is writable for its length.
            let k = unsafe { d::proc_name(p.pid, nb.as_mut_ptr() as *mut libc::c_void, nb.len() as u32) };
            let comm = if k > 0 { String::from_utf8_lossy(&nb[..k as usize]).into_owned() } else { String::new() };
            PInfo { pid: p.pid, ppid: p.ppid, start: p.start_us, comm, cpu_ns: None, rss: None }
        })
        .collect()
}

#[cfg(target_os = "macos")]
pub fn args(pid: i32) -> Vec<String> {
    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
    let mut stack = [0u8; 4096];
    let mut len = stack.len();
    // SAFETY: stack holds len bytes; mib has 3 entries.
    let mut heap = Vec::new();
    let raw: &[u8] = if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, stack.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } == 0 {
        &stack[..len]
    } else {
        heap.resize(64 * 1024, 0);
        len = heap.len();
        // SAFETY: heap holds len bytes; mib has 3 entries.
        if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, heap.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
            return Vec::new();
        }
        &heap[..len]
    };
    if raw.len() < 4 {
        return Vec::new();
    }
    let argc = i32::from_le_bytes(raw[..4].try_into().unwrap()).max(0) as usize;
    let mut i = 4;
    while i < raw.len() && raw[i] != 0 {
        i += 1; // exec path
    }
    while i < raw.len() && raw[i] == 0 {
        i += 1;
    }
    raw[i..].split(|&c| c == 0).take(argc.min(4)).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

/// The working directory (proc_pidinfo PROC_PIDVNODEPATHINFO: struct
/// proc_vnodepathinfo, whose first member is the cwd's vnode_info_path: a
/// 152-byte vnode_info, then the path, MAXPATHLEN bytes).
#[cfg(target_os = "macos")]
pub fn cwd(pid: i32) -> String {
    use crate::collect::darwin as d;
    let mut buf = [0u8; 2 * (152 + 1024)];
    // SAFETY: buf is writable for its length.
    let n = unsafe { d::proc_pidinfo(pid, 9, 0, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as libc::c_int) };
    if n < (152 + 1024) as libc::c_int {
        return String::new();
    }
    let p = &buf[152..152 + 1024];
    let end = p.iter().position(|&c| c == 0).unwrap_or(p.len());
    String::from_utf8_lossy(&p[..end]).into_owned()
}

#[cfg(target_os = "macos")]
pub struct Usage(crate::jobs::RusageReader);

#[cfg(target_os = "macos")]
impl Usage {
    pub fn new() -> Self {
        Usage(crate::jobs::RusageReader::new())
    }
    pub fn read(&mut self, p: &PInfo) -> Option<(u64, u64)> {
        let u = self.0.read(p.pid)?;
        Some((u.u + u.s, u.mem))
    }
}

/// Every process (Windows): names without ".exe", lowercased; a parent
/// that started after its child is a reused pid, not the parent.
#[cfg(windows)]
pub fn table() -> Vec<PInfo> {
    let mut out = Vec::new();
    crate::win::procs::scan(&mut Vec::new(), |w| {
        let lower = w.name.to_ascii_lowercase();
        out.push(PInfo {
            pid: w.pid as i32,
            ppid: w.ppid as i32,
            start: w.start,
            comm: lower.strip_suffix(".exe").unwrap_or(&lower).to_string(),
            cpu_ns: Some(w.cpu_ns),
            rss: Some(w.mem),
        });
    });
    let starts: FastMap<i32, u64> = out.iter().map(|p| (p.pid, p.start)).collect();
    for p in &mut out {
        if starts.get(&p.ppid).is_none_or(|&s| s > p.start) {
            p.ppid = 0;
        }
    }
    out
}

#[cfg(windows)]
pub fn args(pid: i32) -> Vec<String> {
    crate::win::command_line(pid as u32, &mut Vec::new()).map(|c| crate::win::split_args(&c)).unwrap_or_default()
}

#[cfg(windows)]
pub fn cwd(pid: i32) -> String {
    crate::win::procs::cwd(pid as u32).unwrap_or_default()
}

#[cfg(any(target_os = "linux", windows))]
pub struct Usage;

#[cfg(windows)]
impl Usage {
    pub fn new() -> Self {
        Usage
    }
    /// (CPU ns, private working set bytes), from the process list.
    pub fn read(&mut self, p: &PInfo) -> Option<(u64, u64)> {
        Some((p.cpu_ns?, p.rss?))
    }
}

/// The running agents with their tree totals.
pub fn scan() -> Vec<Agent> {
    let table = table();
    let found = find_agents(&table, args);
    if found.is_empty() {
        return Vec::new();
    }
    let kids = build_kids(&table);
    let mut usage = Usage::new();
    found
        .into_iter()
        .map(|(i, k)| {
            let mut a = Agent { kind: Some(k), pid: table[i].pid, start: table[i].start, cwd: cwd(table[i].pid), ..Agent::default() };
            let members = tree_with(&table, &kids, i);
            a.pids.reserve(members.len().min(256));
            for m in members {
                if let Some((c, r)) = usage.read(&table[m]) {
                    a.cpu_ns += c;
                    a.rss += r;
                }
                if a.pids.len() < 256 {
                    a.pids.push(table[m].pid);
                }
                a.nprocs += 1;
            }
            a
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_by_name_or_script_outermost_only() {
        assert_eq!(classify("claude", &[]), Some(Kind::Claude));
        assert_eq!(classify("node", &["node", r"C:\Users\dev\AppData\Roaming\npm\node_modules\@openai\codex\bin\codex.js"]), Some(Kind::Codex));
        assert_eq!(classify("2.1.30", &[]), Some(Kind::Claude));
        assert_eq!(classify("node", &["node", "/usr/lib/node_modules/@openai/codex/bin/codex.js"]), Some(Kind::Codex));
        assert_eq!(classify("node", &["node", "--no-warnings", "/home/u/.npm/bin/pi"]), Some(Kind::Pi));
        assert_eq!(classify("node", &["node", "server.js"]), None);
        assert_eq!(classify("bash", &["bash", "claude"]), None);
        let p = |pid, ppid, comm: &str| PInfo { pid, ppid, comm: comm.into(), ..PInfo::default() };
        // a node wrapper (10) of a native codex (11); a claude (20) with a
        // shell (21) that runs another claude (22: a separate session? no:
        // inside the first one's tree, so it is part of it)
        let t = vec![p(1, 0, "launchd"), p(10, 1, "node"), p(11, 10, "codex"), p(20, 1, "claude"), p(21, 20, "zsh"), p(22, 21, "claude"), p(30, 1, "claude")];
        let found = find_agents(&t, |pid| if pid == 10 { vec!["node".into(), "/x/codex".into()] } else { vec![] });
        let pids: Vec<(i32, Kind)> = found.iter().map(|&(i, k)| (t[i].pid, k)).collect();
        assert_eq!(pids, [(10, Kind::Codex), (20, Kind::Claude), (30, Kind::Claude)]);
        let members: Vec<i32> = tree(&t, 3).iter().map(|&i| t[i].pid).collect();
        assert_eq!(members, [20, 21, 22]);
    }

    #[test]
    fn this_process_has_a_cwd_and_usage() {
        let me = std::process::id() as i32;
        // a fresh test process may not have used one clock tick (10 ms) yet
        let t0 = crate::sys::thread_cpu_ns();
        let mut x = 0u64;
        while crate::sys::thread_cpu_ns() - t0 < 30_000_000 {
            x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
        }
        let t = table();
        let p = t.iter().find(|p| p.pid == me).expect("own pid in the table");
        assert!(!cwd(me).is_empty());
        let (cpu, rss) = Usage::new().read(p).expect("own usage");
        assert!(cpu > 0 && rss > 0);
    }
}

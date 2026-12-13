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

/// A script runtime: its agent is named by the script it runs.
fn is_runtime(comm: &str) -> bool {
    matches!(comm, "node" | "bun" | "deno") || comm.starts_with("node-")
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
            // grok, or its versioned binary (grok-1.0.104)
            "grok" => Some(Kind::Grok),
            n if n.starts_with("grok-1.") => Some(Kind::Grok),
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
    if !is_runtime(comm) {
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
        let a = if is_runtime(&p.comm) { args(p.pid) } else { Vec::new() };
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
pub fn table() -> Vec<PInfo> {
    let mut out = Vec::with_capacity(512);
    // SAFETY: sysconf has no preconditions.
    let (hz, page) = unsafe { (libc::sysconf(libc::_SC_CLK_TCK).max(1) as u64, libc::sysconf(libc::_SC_PAGESIZE).max(1) as u64) };
    let Some(dir) = crate::sys::ProcDir::open(c"/proc") else { return out };
    let Some(dfd) = dir.fd() else { return out };
    let mut buf = [0u8; 1024];
    for e in dir {
        let pid = e.pid;
        if pid <= 0 {
            continue;
        }
        let Some(k) = crate::procs::read_at_parts(dfd, e.name(), b"/stat", &mut buf).filter(|&k| k > 0) else { continue };
        let Some(st) = crate::procs::parse_stat(&buf[..k]) else { continue };
        out.push(PInfo {
            pid,
            ppid: st.ppid,
            start: st.start,
            comm: String::from_utf8_lossy(st.comm).into_owned(),
            cpu_ns: Some(st.ticks.saturating_mul(1_000_000_000) / hz),
            rss: Some(st.rss_pages.saturating_mul(page)),
        });
    }
    out
}

#[cfg(target_os = "linux")]
pub fn args(pid: i32) -> Vec<String> {
    let mut buf = [0u8; 4096];
    let Some(k) = crate::procs::read_proc(pid, b"/cmdline", &mut buf) else { return Vec::new() };
    buf[..k].split(|&c| c == 0).take(4).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

#[cfg(target_os = "linux")]
pub fn cwd(pid: i32) -> String {
    let mut path = [0u8; 48];
    let p = crate::procs::proc_path(&mut path, pid, b"/cwd");
    let mut buf = [0u8; 1024];
    // SAFETY: p is NUL-terminated; buf is writable for its length.
    let k = unsafe { libc::readlink(p, buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if k <= 0 {
        return String::new();
    }
    String::from_utf8_lossy(&buf[..k as usize]).into_owned()
}

/// Quick byte check: could `comm` be classified as an agent or runtime?
#[cfg(target_os = "macos")]
fn maybe_agent_comm(b: &[u8]) -> bool {
    matches!(b, b"claude" | b"codex" | b"pi" | b"omp" | b"copilot" | b"agy" | b"opencode" | b"grok" | b"node" | b"bun" | b"deno")
        || b.starts_with(b"node-")
        || b.starts_with(b"grok-1.")
        || (!b.is_empty() && b.iter().all(|&c| c == b'.' || c.is_ascii_digit()))
}

#[cfg(target_os = "macos")]
fn table_with(t: &mut crate::rusage::ProcTable, all_comm: bool) -> Vec<PInfo> {
    use crate::collect::darwin as d;
    let mut out = Vec::with_capacity(t.procs.len().max(512));
    if !t.visit_comm(|pid, ppid, start, comm_bytes| {
        let comm = if !all_comm && !maybe_agent_comm(comm_bytes) {
            String::new()
        } else if comm_bytes.len() == 16 && comm_bytes.iter().all(|&b| b == b'.' || b.is_ascii_digit()) {
            // p_comm holds up to MAXCOMLEN (16) bytes; only a 16-byte all-digit/dot
            // name could be truncated from a longer non-version name.
            let mut nb = [0u8; 64];
            String::from_utf8_lossy(d::name_of(pid, &mut nb)).into_owned()
        } else {
            String::from_utf8_lossy(comm_bytes).into_owned()
        };
        out.push(PInfo { pid, ppid, start, comm, cpu_ns: None, rss: None });
    }) {
        return Vec::new();
    }
    out
}

#[cfg(target_os = "macos")]
#[cfg_attr(not(test), allow(dead_code))]
pub fn table() -> Vec<PInfo> {
    let mut t = crate::rusage::ProcTable::default();
    table_with(&mut t, true)
}

#[cfg(target_os = "macos")]
fn args_with(pid: i32, buf: &mut Vec<u8>) -> Vec<String> {
    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
    if buf.len() < 64 * 1024 {
        buf.resize(64 * 1024, 0);
    }
    let mut len = buf.len();
    // SAFETY: buf holds len bytes; mib has 3 entries.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return Vec::new();
    }
    let Some((argc, rest)) = crate::procs::procargs2_split(&buf[..len]) else { return Vec::new() };
    rest.split(|&c| c == 0).take((argc.max(0) as usize).min(4)).map(|s| String::from_utf8_lossy(s).into_owned()).collect()
}

#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub fn args(pid: i32) -> Vec<String> {
    let mut buf = Vec::new();
    args_with(pid, &mut buf)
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
pub struct Usage(crate::rusage::RusageReader);

#[cfg(target_os = "macos")]
impl Usage {
    pub fn new() -> Self {
        Usage(crate::rusage::RusageReader::new())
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

#[cfg(any(target_os = "linux", windows))]
impl Usage {
    pub fn new() -> Self {
        Usage
    }
    /// (CPU ns, resident bytes) of one process, already in the table (the
    /// Linux /proc read; Windows: private working set, from the process list).
    pub fn read(&mut self, p: &PInfo) -> Option<(u64, u64)> {
        Some((p.cpu_ns?, p.rss?))
    }
}

/// Reusable scratch buffers across `scan_with` calls.
#[derive(Default)]
pub struct ScanBufs {
    #[cfg(target_os = "macos")]
    table: crate::rusage::ProcTable,
    #[cfg(target_os = "macos")]
    args: Vec<u8>,
}

/// The running agents with their tree totals, reusing `bufs` across calls.
pub fn scan_with(bufs: &mut ScanBufs) -> Vec<Agent> {
    #[cfg(target_os = "macos")]
    let table = table_with(&mut bufs.table, false);
    #[cfg(not(target_os = "macos"))]
    let table = {
        let _ = bufs;
        self::table()
    };
    #[cfg(target_os = "macos")]
    let found = find_agents(&table, |pid| args_with(pid, &mut bufs.args));
    #[cfg(not(target_os = "macos"))]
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

/// The running agents with their tree totals.
#[allow(dead_code)]
pub fn scan() -> Vec<Agent> {
    scan_with(&mut ScanBufs::default())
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

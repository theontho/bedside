//! Running agent processes: which processes are agents (by name, or the
//! script a node/bun process runs), their working directory, and the CPU
//! time and memory of each one's process tree (tools, MCP servers). Only
//! read when a client asks for the live session list.
use super::parse::Kind;
use std::collections::HashMap;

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
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub cpu_ns: Option<u64>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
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
    let mut kind_of: HashMap<i32, Kind> = HashMap::new();
    for p in table {
        let a = if matches!(p.comm.as_str(), "node" | "bun" | "deno") || p.comm.starts_with("node-") { args(p.pid) } else { Vec::new() };
        let refs: Vec<&str> = a.iter().map(String::as_str).collect();
        if let Some(k) = classify(&p.comm, &refs) {
            kind_of.insert(p.pid, k);
        }
    }
    let parent: HashMap<i32, i32> = table.iter().map(|p| (p.pid, p.ppid)).collect();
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

/// Members of the tree rooted at table[root] (indices, root first).
pub fn tree(table: &[PInfo], root: usize) -> Vec<usize> {
    let mut kids: HashMap<i32, Vec<usize>> = HashMap::new();
    for (i, p) in table.iter().enumerate() {
        if p.pid != p.ppid {
            kids.entry(p.ppid).or_default().push(i);
        }
    }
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

// ---------------------------------------------------------------- OS readers

#[cfg(target_os = "linux")]
pub fn table() -> Vec<PInfo> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else { return out };
    // SAFETY: sysconf has no preconditions.
    let (hz, page) = unsafe { (libc::sysconf(libc::_SC_CLK_TCK).max(1) as u64, libc::sysconf(libc::_SC_PAGESIZE).max(1) as u64) };
    for e in rd.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/stat")) else { continue };
        let Some(st) = crate::procs::parse_stat(&raw) else { continue };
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
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| b.split(|&c| c == 0).take(4).map(|s| String::from_utf8_lossy(s).into_owned()).collect())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn cwd(pid: i32) -> String {
    std::fs::read_link(format!("/proc/{pid}/cwd")).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub struct Usage;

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
    let mut buf = vec![0u8; 64 * 1024];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, 49, pid]; // KERN_PROCARGS2
    // SAFETY: buf holds len bytes; mib has 3 entries.
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr() as *mut libc::c_void, &mut len, std::ptr::null_mut(), 0) } != 0 {
        return Vec::new();
    }
    let raw = &buf[..len];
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
    let mut buf = vec![0u8; 2 * (152 + 1024)];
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

/// The running agents with their tree totals.
pub fn scan() -> Vec<Agent> {
    let table = table();
    let mut usage = Usage::new();
    find_agents(&table, args)
        .into_iter()
        .map(|(i, k)| {
            let mut a = Agent { kind: Some(k), pid: table[i].pid, start: table[i].start, cwd: cwd(table[i].pid), ..Agent::default() };
            for m in tree(&table, i) {
                if let Some((c, r)) = usage.read(&table[m]) {
                    a.cpu_ns += c;
                    a.rss += r;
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

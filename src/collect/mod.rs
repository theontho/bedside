//! Platform collectors. Each exposes the same API (see `Collector` below):
//!
//! ```ignore
//! impl Collector {
//!     pub fn new(reg: &mut Registry) -> io::Result<Collector>;
//!     /// Sample every source into `s` (values indexed by registry id; new
//!     /// series may be registered on the way).
//!     pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample);
//!     /// Host description, `key=value\n` lines (docs/PROTOCOL.md, "Info keys").
//!     pub fn info(&self, out: &mut String);
//!     pub shared: Shared;                       // for the job tracker
//!     pub fn set_profile(&mut self, on: bool);  // bench-sample
//!     pub fn profile(&self) -> Vec<(&'static str, u64)>; // ns per phase
//! }
//! ```
pub mod cgroup;
pub mod fs;
pub mod parse;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(any(target_os = "linux", windows, test))]
pub mod nvml;
#[cfg(target_os = "linux")]
pub mod rapl;
#[cfg(target_os = "linux")]
pub use linux::Linux as Collector;

#[cfg(target_os = "macos")]
pub mod darwin;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub use macos::Mac as Collector;

#[cfg(windows)]
pub mod windows;
#[cfg(any(windows, test))]
pub mod wingpu;
#[cfg(any(windows, test))]
pub mod winsensors;
#[cfg(windows)]
pub use windows::Win as Collector;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("bedside supports Linux, macOS and Windows");

pub const MAX_GPUS: usize = 8;

/// Latest whole-machine readings for the job tracker.
#[derive(Clone, Copy, Debug, Default)]
pub struct Shared {
    pub dt_s: f64,
    /// all-CPU busy time during the last interval, microseconds
    pub busy_us: f64,
    pub pkg_w: Option<f64>,
    pub gpu_w: [Option<f64>; MAX_GPUS],
}

/// Per-phase cost of `sample` for bench-sample: ns summed per phase since
/// `set(true)`, from `clock` (wall or thread CPU time).
pub struct Prof<const N: usize> {
    names: [&'static str; N],
    clock: fn() -> u64,
    on: bool,
    ns: [u64; N],
}

impl<const N: usize> Prof<N> {
    pub fn new(names: [&'static str; N], clock: fn() -> u64) -> Self {
        Prof { names, clock, on: false, ns: [0; N] }
    }

    pub fn set(&mut self, on: bool) {
        self.on = on;
        self.ns = [0; N];
    }

    /// The clock now when profiling (the start of the first phase), else 0.
    pub fn start(&self) -> u64 {
        if self.on { (self.clock)() } else { 0 }
    }

    /// Charge the time since `*t` to phase `slot` and restart `*t`.
    pub fn mark(&mut self, slot: usize, t: &mut u64) {
        if self.on {
            let now = (self.clock)();
            self.ns[slot] += now - *t;
            *t = now;
        }
    }

    pub fn list(&self) -> Vec<(&'static str, u64)> {
        self.names.iter().copied().zip(self.ns).collect()
    }
}

/// The ids of an interface's n.NAME.rx / tx / rxtot / txtot series.
pub fn net_ids(reg: &mut crate::series::Registry, name: &str) -> [u32; 4] {
    ["rx", "tx", "rxtot", "txtot"].map(|k| reg.add(&format!("n.{name}.{k}"), 1))
}

/// The ids of a disk's d.NAME.r / w / u series.
pub fn disk_ids(reg: &mut crate::series::Registry, name: &str) -> [u32; 3] {
    ["r", "w", "u"].map(|k| reg.add(&format!("d.{name}.{k}"), 1))
}

/// A byte count over `dt` seconds as KiB/s, to two significant digits.
pub fn kib_per_s(bytes: u64, dt: f64) -> f64 {
    parse::sig(bytes as f64 / 1024.0 / dt, 2)
}

/// An interface's byte counters into its `net_ids` series: rates against
/// `prev` (none for the first reading or a counter that went back) and the
/// totals in MiB.
pub fn set_net(s: &mut crate::series::Sample, ids: &[u32; 4], prev: &mut Option<[u64; 2]>, rx: u64, tx: u64, dt: f64) {
    if let Some(p) = *prev
        && dt > 0.0
        && rx >= p[0]
        && tx >= p[1]
    {
        s.set_f(ids[0], 1, kib_per_s(rx - p[0], dt));
        s.set_f(ids[1], 1, kib_per_s(tx - p[1], dt));
    }
    *prev = Some([rx, tx]);
    s.set(ids[2], (rx >> 20) as i64);
    s.set(ids[3], (tx >> 20) as i64);
}

/// A sample value in real units, or None.
pub fn sval(reg: &crate::series::Registry, s: &crate::series::Sample, id: u32) -> Option<f64> {
    if id as usize >= reg.count() {
        return None;
    }
    let v = s.get(id);
    if v == crate::series::MISSING {
        return None;
    }
    Some(v as f64 / reg.get(id).scale as f64)
}

/// Agent process classification from comm: 0 claude, 1 codex, 2 node.
#[cfg_attr(windows, allow(dead_code))]
pub fn agent_kind(comm: &str) -> Option<usize> {
    if comm == "claude" {
        return Some(0);
    }
    // Claude Code's native binary is named after its version (e.g. 2.1.3)
    if !comm.is_empty() && comm.bytes().all(|c| c == b'.' || c.is_ascii_digit()) && comm.matches('.').count() == 2 {
        return Some(0);
    }
    if comm == "codex" {
        return Some(1);
    }
    if comm == "node" || comm.starts_with("node-") {
        return Some(2);
    }
    None
}

/// `agent_kind` of a Windows image name in UTF-16 ("Claude.EXE"):
/// ASCII-lowercased with ".exe" stripped, matching `agent_kind` for every
/// UTF-16 slice (including long or non-ASCII `node-*` names) with zero heap
/// allocations and O(1) first-code-unit rejection.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn agent_kind_utf16(name: &[u16]) -> Option<usize> {
    // O(1) reject: every matching agent name begins with c/n/digit/'.' (ASCII).
    let first = *name.first()?;
    if first >= 0x80 {
        return None;
    }
    let f0 = (first as u8).to_ascii_lowercase();
    if !matches!(f0, b'c' | b'n' | b'.' | b'0'..=b'9') {
        return None;
    }
    // Strip one trailing ".exe" (ASCII case-insensitive).
    let core = if name.len() >= 4 {
        let t = &name[name.len() - 4..];
        if t[0] == b'.' as u16
            && (t[1] == b'e' as u16 || t[1] == b'E' as u16)
            && (t[2] == b'x' as u16 || t[2] == b'X' as u16)
            && (t[3] == b'e' as u16 || t[3] == b'E' as u16)
        {
            &name[..name.len() - 4]
        } else {
            name
        }
    } else {
        name
    };
    if core.is_empty() {
        return None;
    }
    let eq_ascii_ci = |w: &[u16], lower: &[u8]| w.len() == lower.len() && w.iter().zip(lower).all(|(&c, &b)| c < 0x80 && (c as u8).to_ascii_lowercase() == b);
    match f0 {
        b'c' => {
            if eq_ascii_ci(core, b"claude") {
                Some(0)
            } else if eq_ascii_ci(core, b"codex") {
                Some(1)
            } else {
                None
            }
        }
        b'n' => ((core.len() == 4 && eq_ascii_ci(core, b"node")) || (core.len() >= 5 && eq_ascii_ci(&core[..5], b"node-"))).then_some(2),
        _ => {
            // Claude Code's native binary is named after its version (e.g. 2.1.3)
            let mut dots = 0usize;
            for &c in core {
                if c == b'.' as u16 {
                    dots += 1;
                } else if !((b'0' as u16)..=(b'9' as u16)).contains(&c) {
                    return None;
                }
            }
            (dots == 2).then_some(0)
        }
    }
}

/// "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core" (first four words).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn clean_cpu_name(raw: &str) -> String {
    const JUNK: [&str; 8] = ["AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics"];
    let mut tmp = String::new();
    let mut rest = raw;
    'outer: while !rest.is_empty() {
        for j in JUNK {
            if let Some(r) = rest.strip_prefix(j) {
                rest = r;
                continue 'outer;
            }
        }
        let ch = rest.chars().next().unwrap();
        tmp.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    let mut out: String = tmp.split(' ').filter(|w| !w.is_empty()).take(4).collect::<Vec<_>>().join(" ");
    // String::truncate panics inside a character
    let n = crate::sys::str_prefix(&out, 48).len();
    out.truncate(n);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agent_kind_and_cpu_name() {
        assert_eq!(agent_kind("2.1.30"), Some(0));
        assert_eq!(agent_kind("claude"), Some(0));
        assert_eq!(agent_kind("node-MainThread"), Some(2));
        assert_eq!(agent_kind("bash"), None);
        assert_eq!(clean_cpu_name("AMD Ryzen 5 5600X 6-Core Processor"), "Ryzen 5 5600X 6-Core");
    }

    /// The UTF-16 path gives what the lossy-String path did.
    #[test]
    fn agent_kind_utf16_matches_lossy_string() {
        let old = |w: &[u16]| {
            let mut lower = String::from_utf16_lossy(w);
            lower.make_ascii_lowercase();
            agent_kind(lower.strip_suffix(".exe").unwrap_or(&lower))
        };
        let long = format!("node-{}.exe", "x".repeat(80));
        let long_ver = format!("{}.2.3.exe", "1".repeat(70));
        let long_other = format!("{}.exe", "s".repeat(100));
        let names = [
            "claude.exe", "Claude.EXE", "claude", "2.1.30.exe", "2.1.exe", ".1.2.exe", "..", "codex.exe", "CODEX.exe", "node.exe", "node-", "node-.exe",
            "Node-Helper.exe", "node-\u{e9}.exe", "n\u{f6}de.exe", "svchost.exe", "", ".exe", "claude.exe.exe", "\u{c9}CLAUDE.exe", &long, &long_ver,
            &long_other,
        ];
        for n in names {
            let w: Vec<u16> = n.encode_utf16().collect();
            assert_eq!(agent_kind_utf16(&w), old(&w), "{n:?}");
        }
        assert_eq!(agent_kind_utf16(&"Claude.EXE".encode_utf16().collect::<Vec<_>>()), Some(0));
        assert_eq!(agent_kind_utf16(&"node-\u{e9}.exe".encode_utf16().collect::<Vec<_>>()), Some(2));
        assert_eq!(agent_kind_utf16(&long.encode_utf16().collect::<Vec<_>>()), Some(2));
        assert_eq!(agent_kind_utf16(&long_ver.encode_utf16().collect::<Vec<_>>()), Some(0));
        // an unpaired surrogate (lossy: U+FFFD)
        let bad = [b'n' as u16, b'o' as u16, b'd' as u16, b'e' as u16, b'-' as u16, 0xd800];
        assert_eq!(agent_kind_utf16(&bad), old(&bad));
        assert_eq!(agent_kind_utf16(&[0xd800]), old(&[0xd800]));
    }

    #[test]
    fn clean_cpu_name_cuts_on_a_char_boundary() {
        // regression: String::truncate(48) inside a multi-byte character panicked
        let raw = format!("AMD {} {}", "a".repeat(46), "\u{e9}\u{e9}");
        let out = clean_cpu_name(&raw);
        assert!(out.len() <= 48 && out.starts_with("aaaa"), "{out}");
    }
}

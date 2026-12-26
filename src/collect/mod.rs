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
//!     pub fn set_profile(&mut self, on: bool);  // bench-sample
//!     pub fn profile(&self) -> Vec<(&'static str, u64)>; // ns per phase
//! }
//! ```
pub mod cgroup;
pub mod cgroup_series;
pub mod fs;
#[cfg(unix)]
pub(crate) mod helper;
pub mod netif;
pub mod nl80211;
pub mod parse;
pub mod rpi_power;
pub mod smart_raw;
pub mod storage_health;
pub mod vcio_raw;

#[cfg(target_os = "linux")]
pub mod linux;
pub mod nvml;
#[cfg(target_os = "linux")]
pub mod qcom;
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
pub(crate) mod winperf;
#[cfg(any(windows, test))]
pub mod winsensors;
#[cfg(windows)]
pub use windows::Win as Collector;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("bedside supports Linux, macOS and Windows");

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
        let Some(ch) = rest.chars().next() else { break };
        tmp.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    // a lone "-" separates parts ("Snapdragon(R) X2 Elite - X2E88100 -
    // Qualcomm(R) Oryon(TM) CPU"); it is not a word of the name
    let mut out: String = tmp.split(' ').filter(|w| !w.is_empty() && *w != "-").take(4).collect::<Vec<_>>().join(" ");
    // String::truncate panics inside a character
    let n = crate::sys::str_prefix(&out, 48).len();
    out.truncate(n);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cpu_name() {
        assert_eq!(clean_cpu_name("AMD Ryzen 5 5600X 6-Core Processor"), "Ryzen 5 5600X 6-Core");
        // Windows on Snapdragon: the separating dashes are not words
        assert_eq!(clean_cpu_name("Snapdragon(R) X2 Elite - X2E88100 - Qualcomm Oryon(TM) CPU"), "Snapdragon X2 Elite X2E88100");
        assert_eq!(clean_cpu_name("Snapdragon(R) X Elite - X1E78100 - Qualcomm(R) Oryon(TM) CPU"), "Snapdragon X Elite X1E78100");
    }

    #[test]
    fn clean_cpu_name_cuts_on_a_char_boundary() {
        // regression: String::truncate(48) inside a multi-byte character panicked
        let raw = format!("AMD {} {}", "a".repeat(46), "\u{e9}\u{e9}");
        let out = clean_cpu_name(&raw);
        assert!(out.len() <= 48 && out.starts_with("aaaa"), "{out}");
    }
}

//! Series registry and naming conventions (units, display, thresholds).
pub use crate::codec::MISSING;

#[derive(Clone, Debug)]
pub struct Series {
    pub name: String,
    pub scale: u32,
}

/// Name -> id directory of the series this process records. Ids are dense
/// and stable while the process runs; the directory only grows.
#[derive(Default)]
pub struct Registry {
    pub list: Vec<Series>,
    /// Bumped whenever a series is added (clients resend the directory).
    pub generation: u32,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn count(&self) -> usize {
        self.list.len()
    }
    pub fn find(&self, name: &str) -> Option<u32> {
        self.list.iter().position(|s| s.name == name).map(|i| i as u32)
    }
    /// Return the id for `name`, adding it when new.
    pub fn add(&mut self, name: &str, scale: u32) -> u32 {
        if let Some(id) = self.find(name) {
            return id;
        }
        self.list.push(Series { name: name.to_string(), scale });
        self.generation = self.generation.wrapping_add(1);
        (self.list.len() - 1) as u32
    }
    pub fn get(&self, id: u32) -> &Series {
        &self.list[id as usize]
    }
}

/// Whether `name` is a series of a feature bedside no longer has (the
/// coding-agent figures up to 0.3). Old files still hold them; they are not
/// listed.
pub fn removed(name: &str) -> bool {
    name == "ses" || ["ag.", "tok.", "ses.", "lim."].iter().any(|p| name.starts_with(p))
}

/// One sample: a value per registry id (MISSING when not measured).
#[derive(Default, Clone)]
pub struct Sample {
    pub t: i64,
    pub vals: Vec<i64>,
}

impl Sample {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn reset(&mut self, n: usize, t: i64) {
        self.vals.clear();
        self.vals.resize(n, MISSING);
        self.t = t;
    }
    pub fn set(&mut self, id: u32, v: i64) {
        let id = id as usize;
        if id >= self.vals.len() {
            self.vals.resize(id + 1, MISSING);
        }
        self.vals[id] = v;
    }
    /// Store a real value: stored = round(v * scale), clamped to +-2e9.
    pub fn set_f(&mut self, id: u32, scale: u32, v: f64) {
        if !v.is_finite() {
            return;
        }
        self.set(id, (v * scale as f64).clamp(-2e9, 2e9).round() as i64);
    }
    pub fn get(&self, id: u32) -> i64 {
        self.vals.get(id as usize).copied().unwrap_or(MISSING)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unit {
    Pct,
    Mib,
    Kibps,
    Watts,
    Celsius,
    Count,
    Mhz,
    Load,
    Rpm,
    /// stalled milliseconds per second (PSI totals)
    MsPerS,
    /// memory / fabric bandwidth (GB/s)
    GigaBytesPerS,
}

/// Display unit from a series name (see docs/PROTOCOL.md, "Series").
pub fn unit_of(name: &str) -> Unit {
    if matches!(name, bedside_proto::series::LOAD1 | bedside_proto::series::LOAD5 | bedside_proto::series::LOAD15) {
        return Unit::Load;
    }
    match bedside_proto::series::unit(name) {
        Some("%") => Unit::Pct,
        Some("MiB") => Unit::Mib,
        Some("KiB/s") => Unit::Kibps,
        Some("W") => Unit::Watts,
        Some("°C") => Unit::Celsius,
        Some("MHz") => Unit::Mhz,
        Some("rpm") => Unit::Rpm,
        Some("ms/s") => Unit::MsPerS,
        Some("GB/s") => Unit::GigaBytesPerS,
        Some(_) => Unit::Count,
        None => {
            if name.ends_with(".temp") {
                Unit::Celsius
            } else if name.ends_with(".u") || name.ends_with(".mu") {
                Unit::Pct
            } else {
                Unit::Count
            }
        }
    }
}

pub fn unit_suffix(u: Unit) -> &'static str {
    match u {
        Unit::Pct => "%",
        Unit::Mib => "MiB",
        Unit::Kibps => "KiB/s",
        Unit::Watts => "W",
        Unit::Celsius => "C",
        Unit::Mhz => "MHz",
        Unit::Rpm => "rpm",
        Unit::MsPerS => "ms/s",
        Unit::GigaBytesPerS => "GB/s",
        _ => "",
    }
}

/// Default "% time above" thresholds for `summary`.
pub fn default_threshold(name: &str) -> Option<f64> {
    let gpu = bedside_proto::series::group(name) == bedside_proto::series::SeriesGroup::Gpu;
    match name {
        "cpu" => Some(90.0),
        // one core saturated (single-thread bound) while the average looks fine
        "cpu.max" => Some(95.0),
        "t.cpu" => Some(85.0),
        // macOS memory pressure: band 2 = warn / 4 = critical; percentage leaves normal near 50%
        "mem.press" => Some(1.0),
        "mem.press.pct" => Some(50.0),
        _ if gpu && name.ends_with(".t") => Some(80.0),
        _ if gpu && name.ends_with(".u") => Some(90.0),
        _ if name.starts_with("psi.mem") => Some(10.0),
        _ if name.starts_with("psi.io") => Some(20.0),
        _ if name.starts_with("d.") && name.ends_with(".u") => Some(90.0),
        _ if name.starts_with("d.") && name.ends_with(".health") => Some(0.0),
        _ if name.starts_with("d.") && name.ends_with(".wear") => Some(90.0),
        _ if name.starts_with("zfs.") && name.ends_with(".state") => Some(0.0),
        _ if name.starts_with("md.") && (name.ends_with(".state") || name.ends_with(".degraded")) => Some(0.0),
        _ => None,
    }
}

/// One `[thresholds]` entry of the config: a series name or a glob
/// (`*`, `?`, `[abc]`, `[!a-z]`) and its limit; `None` turns a default off.
#[derive(Clone, Debug, PartialEq)]
pub struct Threshold {
    pub pattern: String,
    pub limit: Option<f64>,
}

/// The "% time above" threshold of a series: an exact `[thresholds]` name
/// first, then the first glob that matches (in config order), else the
/// built-in default.
pub fn threshold_for(name: &str, configured: &[Threshold]) -> Option<f64> {
    if let Some(t) = configured.iter().find(|t| t.pattern == name) {
        return t.limit;
    }
    if let Some(t) = configured.iter().find(|t| is_glob(&t.pattern) && glob_match(t.pattern.as_bytes(), name.as_bytes())) {
        return t.limit;
    }
    default_threshold(name)
}

pub fn is_glob(p: &str) -> bool {
    p.contains(['*', '?', '['])
}

/// Shell-style glob match (fnmatch without flags: `*` also matches dots).
pub fn glob_match(p: &[u8], s: &[u8]) -> bool {
    // iterative, with one backtrack point for the last `*`
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                b'*' => {
                    star = Some((pi, si));
                    pi += 1;
                    continue;
                }
                b'?' => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                b'[' => {
                    if let Some((ok, next)) = class_match(&p[pi..], s[si]) {
                        if ok {
                            pi += next;
                            si += 1;
                            continue;
                        }
                    } else if s[si] == b'[' {
                        // an unclosed `[` is a literal
                        pi += 1;
                        si += 1;
                        continue;
                    }
                }
                c if c == s[si] => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|&c| c == b'*')
}

/// `[...]` at the start of `p` against `c`: (matched, pattern bytes used),
/// or None when the class is not closed.
fn class_match(p: &[u8], c: u8) -> Option<(bool, usize)> {
    let mut i = 1;
    let neg = matches!(p.get(i), Some(b'!') | Some(b'^'));
    if neg {
        i += 1;
    }
    let mut hit = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == b']' && !first {
            return Some((hit != neg, i + 1));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == b'-' && p[i + 2] != b']' {
            hit |= p[i] <= c && c <= p[i + 2];
            i += 3;
        } else {
            hit |= p[i] == c;
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_and_units() {
        let mut r = Registry::new();
        let a = r.add("cpu", 10);
        let b = r.add(&format!("c.{}", 3), 1);
        assert_eq!(a, r.add("cpu", 10));
        assert_ne!(a, b);
        assert_eq!(r.generation, 2);
        assert_eq!(unit_of("c.3"), Unit::Pct);
        assert_eq!(unit_of("p.pkg"), Unit::Watts);
        assert_eq!(unit_of("batt.w"), Unit::Watts);
        assert_eq!(unit_of("fan.0"), Unit::Rpm);
        assert_eq!(unit_of("t.board"), Unit::Celsius);
        assert_eq!(unit_of("n.eth0.rx"), Unit::Kibps);
        assert_eq!(unit_of("n.eth0.rxtot"), Unit::Mib);
        assert_eq!(unit_of("cpu.mhz"), Unit::Mhz);
        assert_eq!(unit_of("cpu.e.mhz"), Unit::Mhz);
        assert_eq!(unit_of("cpu.s.mhz"), Unit::Mhz);
        assert_eq!(unit_of("cpu.p.mhz"), Unit::Mhz);
        assert_eq!(unit_of("ane.u"), Unit::Pct);
        assert_eq!(unit_of("media.enc"), Unit::Pct);
        assert_eq!(unit_of("media.dec"), Unit::Pct);
        assert_eq!(unit_of("mem.bw"), Unit::GigaBytesPerS);
        assert_eq!(unit_of("wifi.cca"), Unit::Pct);
        assert_eq!(unit_of("m0.clk"), Unit::Mhz);
        assert_eq!(unit_of("t.c.3"), Unit::Celsius);
        assert_eq!(unit_of("t.cpu.e"), Unit::Celsius);
        assert_eq!(unit_of("t.cpu.p"), Unit::Celsius);
        assert_eq!(unit_of("t.cpu.s"), Unit::Celsius);
        assert_eq!(unit_of("load15"), Unit::Load);
        assert_eq!(unit_of("g0.mem"), Unit::Mib);
        assert_eq!(unit_of("g0.pw"), Unit::Watts);
        assert_eq!(unit_of("cpu.max"), Unit::Pct);
        assert_eq!(unit_of("cpu.nbusy"), Unit::Count);
        assert_eq!(unit_of("stall.io.f"), Unit::MsPerS);
        assert_eq!(unit_suffix(unit_of("stall.cpu")), "ms/s");
        assert_eq!(unit_of("mem.press"), Unit::Count);
        assert_eq!(unit_of("mem.press.pct"), Unit::Pct);
        assert_eq!(default_threshold("mem.press"), Some(1.0));
        assert_eq!(default_threshold("mem.press.pct"), Some(50.0));
        assert_eq!(unit_of("mem.dcmp"), Unit::Count);
        assert_eq!(unit_of("mem.comp.orig"), Unit::Mib);
        assert_eq!(unit_of("p.in"), Unit::Watts);
        assert_eq!(unit_of("p.psys"), Unit::Watts);
        assert_eq!(unit_of("p.display"), Unit::Watts);
        assert_eq!(unit_of("fs.root.used"), Unit::Mib);
        assert_eq!(unit_of("i0.u"), Unit::Pct);
        assert_eq!(unit_of("i0.sm"), Unit::Mhz);
        assert_eq!(unit_of("i0.pw"), Unit::Watts);
        assert_eq!(unit_of("i0.pl"), Unit::Watts);
        assert_eq!(unit_of("i0.t"), Unit::Celsius);
        assert_eq!(unit_of("i0.mem"), Unit::Mib);
        assert_eq!(unit_of("i0.memt"), Unit::Mib);
        assert_eq!(unit_of("a0.vram"), Unit::Mib);
        assert_eq!(default_threshold("i0.u"), Some(90.0));
        assert_eq!(default_threshold("i0.t"), Some(80.0));
        assert_eq!(default_threshold("m0.u"), Some(90.0));
    }

    #[test]
    fn globs_match_like_fnmatch() {
        let m = |p: &str, s: &str| glob_match(p.as_bytes(), s.as_bytes());
        assert!(m("g*.t", "g0.t"));
        assert!(m("g*.t", "g12.t"));
        assert!(!m("g*.t", "g0.tx"));
        assert!(m("*", ""));
        assert!(m("d.*.u", "d.nvme0n1.u"));
        assert!(m("t.nvme?", "t.nvme0"));
        assert!(!m("t.nvme?", "t.nvme10"));
        assert!(m("g[01].pw", "g1.pw"));
        assert!(!m("g[!01].pw", "g1.pw"));
        assert!(m("g[0-3].pw", "g2.pw"));
        assert!(!m("g[0-3].pw", "g7.pw"));
        assert!(m("a[b", "a[b"), "an unclosed class is literal");
        assert!(m("*.*.*", "n.eth0.rx"));
        assert!(!m("cpu", "cpu.max"));
        assert!(m("a*b*c", "aXXbYYbZc"));
    }

    #[test]
    fn thresholds_exact_then_globs_in_order_then_defaults() {
        let t = |p: &str, l: Option<f64>| Threshold { pattern: p.into(), limit: l };
        let cfg = [t("g*.t", Some(70.0)), t("g0.t", Some(85.0)), t("g*", Some(1.0)), t("cpu", None), t("psi.*", Some(5.0))];
        assert_eq!(threshold_for("g0.t", &cfg), Some(85.0), "an exact name wins over an earlier glob");
        assert_eq!(threshold_for("g1.t", &cfg), Some(70.0), "the first matching glob wins");
        assert_eq!(threshold_for("g1.pw", &cfg), Some(1.0));
        assert_eq!(threshold_for("cpu", &cfg), None, "off");
        assert_eq!(threshold_for("psi.mem", &cfg), Some(5.0));
        assert_eq!(threshold_for("t.cpu", &cfg), Some(85.0), "built-in default");
        assert_eq!(threshold_for("cpu", &[]), Some(90.0));
        assert_eq!(threshold_for("stall.io", &[]), None);
    }
}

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
}

/// Display unit from a series name (see docs/PROTOCOL.md, "Series").
pub fn unit_of(name: &str) -> Unit {
    let sw = |p: &str| name.starts_with(p);
    let ew = |p: &str| name.ends_with(p);
    if sw("p.") || name == "batt.w" {
        return Unit::Watts;
    }
    if sw("fan.") {
        return Unit::Rpm;
    }
    if sw("t.") || ew(".temp") {
        return Unit::Celsius;
    }
    if sw("n.") && (ew(".rxtot") || ew(".txtot")) {
        return Unit::Mib;
    }
    if name == "cpu.mhz" {
        return Unit::Mhz;
    }
    if sw("n.") || (sw("d.") && (ew(".r") || ew(".w"))) {
        return Unit::Kibps;
    }
    if sw("d.") && ew(".u") {
        return Unit::Pct;
    }
    if sw("mem.") || sw("swap.used") || sw("swap.total") || sw("zram.") || name == "arc.size" {
        return Unit::Mib;
    }
    if sw("g") && (ew(".mem") || ew(".memt")) {
        return Unit::Mib;
    }
    if sw("g") && (ew(".pw") || ew(".pl")) {
        return Unit::Watts;
    }
    if sw("g") && ew(".t") {
        return Unit::Celsius;
    }
    if sw("g") && (ew(".sm") || ew(".mclk")) {
        return Unit::Mhz;
    }
    if name == "load1" || name == "load5" || name == "load15" {
        return Unit::Load;
    }
    if sw("cpu") || sw("c.") || sw("psi.") || name == "arc.hit" || ew(".u") || ew(".mu") || name == "batt" {
        return Unit::Pct;
    }
    Unit::Count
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
        _ => "",
    }
}

/// Default "% time above" thresholds for `summary`.
pub fn default_threshold(name: &str) -> Option<f64> {
    let gpu = name.starts_with('g');
    match name {
        "cpu" => Some(90.0),
        "t.cpu" => Some(85.0),
        _ if gpu && name.ends_with(".t") => Some(80.0),
        _ if gpu && name.ends_with(".u") => Some(90.0),
        _ if name.starts_with("psi.mem") => Some(10.0),
        _ if name.starts_with("psi.io") => Some(20.0),
        _ if name.starts_with("d.") && name.ends_with(".u") => Some(90.0),
        _ => None,
    }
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
        assert_eq!(unit_of("t.c.3"), Unit::Celsius);
        assert_eq!(unit_of("load15"), Unit::Load);
        assert_eq!(unit_of("g0.mem"), Unit::Mib);
        assert_eq!(unit_of("g0.pw"), Unit::Watts);
    }
}

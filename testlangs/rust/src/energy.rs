//! Whole-machine ("wall") power from the recorded series, shared by the TUI
//! cost line, `summary` and `export`. Rules, in order:
//!   1. p.wall (smart plug)                       -> measured at the wall
//!   2. p.sys  (macOS battery controller)         -> whole machine, DC side
//!   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
//!      parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram, or p.pkg + every gN.pw / aN.pw.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Plug,
    System,
    Estimate,
}

impl Method {
    pub fn tag(self) -> &'static str {
        match self {
            Method::Plug => "plug",
            Method::System => "system",
            Method::Estimate => "estimate",
        }
    }
    pub fn text(self) -> &'static str {
        match self {
            Method::Plug => "measured at the wall (smart plug)",
            Method::System => "whole machine (battery controller)",
            Method::Estimate => "estimated: (measured parts + baseline) / PSU efficiency",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Wall {
    pub w: f64,
    pub method: Method,
}

#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub baseline_watts: f64,
    pub psu_efficiency: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params { baseline_watts: 30.0, psu_efficiency: 0.9 }
    }
}

/// `look(name)` gives the real value of a series; `names` lists the series
/// present (to find GPU power series).
pub fn wall(look: &dyn Fn(&str) -> Option<f64>, names: &[String], p: Params) -> Option<Wall> {
    if let Some(w) = look("p.wall") {
        return Some(Wall { w, method: Method::Plug });
    }
    if let Some(w) = look("p.sys") {
        return Some(Wall { w, method: Method::System });
    }
    let mut parts: Option<f64> = None;
    if let Some(w) = look("p.apu") {
        parts = Some(w);
    } else if let Some(w) = look("p.cpu") {
        parts = Some(w + look("p.gpu").unwrap_or(0.0) + look("p.ane").unwrap_or(0.0) + look("p.dram").unwrap_or(0.0));
    } else {
        parts = look("p.pkg").or(parts);
        for n in names.iter().filter(|n| is_gpu_power(n)) {
            if let Some(w) = look(n) {
                parts = Some(parts.unwrap_or(0.0) + w);
            }
        }
    }
    let m = parts?;
    Some(Wall { w: (m + p.baseline_watts) / p.psu_efficiency.max(0.1), method: Method::Estimate })
}

/// gN.pw (NVIDIA) and aN.pw (discrete AMD).
pub fn is_gpu_power(n: &str) -> bool {
    let b = n.as_bytes();
    b.len() >= 5 && (b[0] == b'g' || b[0] == b'a') && b[1].is_ascii_digit() && n.ends_with(".pw")
}

/// The series `wall` may read, for a query.
pub fn inputs(names: &[String]) -> Vec<String> {
    const FIXED: [&str; 8] = ["p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"];
    names.iter().filter(|n| is_gpu_power(n) || FIXED.contains(&n.as_str())).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn look<'a>(vals: &'a [(&'a str, f64)]) -> impl Fn(&str) -> Option<f64> + 'a {
        move |n| vals.iter().find(|v| v.0 == n).map(|v| v.1)
    }
    #[test]
    fn wall_rules() {
        let names: Vec<String> = ["p.pkg", "g0.pw", "g0.pl", "cpu"].iter().map(|s| s.to_string()).collect();
        let a = wall(&look(&[("p.pkg", 70.0), ("g0.pw", 200.0)]), &names, Params { baseline_watts: 30.0, psu_efficiency: 0.75 }).unwrap();
        assert!((a.w - 400.0).abs() < 1e-9);
        assert_eq!(a.method, Method::Estimate);
        let b = wall(&look(&[("p.sys", 20.0), ("p.cpu", 5.0)]), &names, Params::default()).unwrap();
        assert_eq!(b.method, Method::System);
        assert!(wall(&look(&[]), &names, Params::default()).is_none());
        assert!(!is_gpu_power("g0.pl") && is_gpu_power("a1.pw"));
    }
}

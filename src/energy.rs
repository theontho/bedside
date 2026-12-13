//! Whole-machine ("wall") power from the recorded series, shared by the TUI
//! cost line, `summary` and `export`. Rules, in order:
//!   1. p.wall (smart plug)                       -> measured at the wall
//!   2. p.sys  (macOS battery controller)         -> whole machine, DC side
//!   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
//!      parts = p.module, or p.apu, or p.cpu + p.gpu + p.ane + p.dram, or p.pkg + every gN.pw / aN.pw / iN.pw.

use bedside_proto::series::{self, PowerRole};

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
#[cfg(test)]
pub fn wall(look: &dyn Fn(&str) -> Option<f64>, names: &[String], p: Params) -> Option<Wall> {
    if let Some(w) = look(series::P_WALL) {
        return Some(Wall { w, method: Method::Plug });
    }
    if let Some(w) = look(series::P_SYS) {
        return Some(Wall { w, method: Method::System });
    }
    let mut parts: Option<f64> = None;
    if let Some(w) = look(series::P_MODULE).or_else(|| look(series::P_APU)) {
        parts = Some(w);
    } else if let Some(w) = look(series::P_CPU) {
        parts = Some(w + look(series::P_GPU).unwrap_or(0.0) + look(series::P_ANE).unwrap_or(0.0) + look(series::P_DRAM).unwrap_or(0.0));
    } else {
        parts = look(series::P_PKG).or(parts);
        for n in names.iter().filter(|n| is_gpu_power(n)) {
            if let Some(w) = look(n) {
                parts = Some(parts.unwrap_or(0.0) + w);
            }
        }
    }
    let m = parts?;
    Some(Wall { w: (m + p.baseline_watts) / p.psu_efficiency.max(0.1), method: Method::Estimate })
}

/// Pre-resolved indices into a series slice for zero-allocation, zero-string-lookup
/// wall power calculation across many buckets (identical rules to `wall`).
pub struct WallPlan {
    p_wall: Option<usize>,
    p_sys: Option<usize>,
    p_module: Option<usize>,
    p_apu: Option<usize>,
    p_cpu: Option<usize>,
    p_gpu: Option<usize>,
    p_ane: Option<usize>,
    p_dram: Option<usize>,
    p_pkg: Option<usize>,
    gpus: Vec<usize>,
    params: Params,
}

impl WallPlan {
    pub fn new(all_names: &[String], find_idx: impl Fn(&str) -> Option<usize>, params: Params) -> Self {
        let gpus = all_names.iter().filter(|n| is_gpu_power(n)).filter_map(|n| find_idx(n)).collect();
        WallPlan {
            p_wall: find_idx(series::P_WALL),
            p_sys: find_idx(series::P_SYS),
            p_module: find_idx(series::P_MODULE),
            p_apu: find_idx(series::P_APU),
            p_cpu: find_idx(series::P_CPU),
            p_gpu: find_idx(series::P_GPU),
            p_ane: find_idx(series::P_ANE),
            p_dram: find_idx(series::P_DRAM),
            p_pkg: find_idx(series::P_PKG),
            gpus,
            params,
        }
    }

    #[inline]
    pub fn eval(&self, get: impl Fn(usize) -> Option<f64>) -> Option<Wall> {
        if let Some(w) = self.p_wall.and_then(&get) {
            return Some(Wall { w, method: Method::Plug });
        }
        if let Some(w) = self.p_sys.and_then(&get) {
            return Some(Wall { w, method: Method::System });
        }
        let mut parts: Option<f64> = None;
        if let Some(w) = self.p_module.and_then(&get).or_else(|| self.p_apu.and_then(&get)) {
            parts = Some(w);
        } else if let Some(w) = self.p_cpu.and_then(&get) {
            parts = Some(w + self.p_gpu.and_then(&get).unwrap_or(0.0) + self.p_ane.and_then(&get).unwrap_or(0.0) + self.p_dram.and_then(&get).unwrap_or(0.0));
        } else {
            parts = self.p_pkg.and_then(&get).or(parts);
            for &g in &self.gpus {
                if let Some(w) = get(g) {
                    parts = Some(parts.unwrap_or(0.0) + w);
                }
            }
        }
        let m = parts?;
        Some(Wall { w: (m + self.params.baseline_watts) / self.params.psu_efficiency.max(0.1), method: Method::Estimate })
    }
}

/// gN.pw (NVIDIA), aN.pw (discrete AMD), and iN.pw (discrete Intel).
pub fn is_gpu_power(n: &str) -> bool {
    matches!(n.as_bytes().first(), Some(b'g' | b'a' | b'i')) && series::power_role(n) == Some(PowerRole::Gpu)
}

/// The series `wall` may read, for a query.
pub fn inputs(names: &[String]) -> Vec<String> {
    const FIXED: [&str; 9] =
        [series::P_MODULE, series::P_WALL, series::P_SYS, series::P_APU, series::P_CPU, series::P_GPU, series::P_ANE, series::P_DRAM, series::P_PKG];
    names.iter().filter(|n| is_gpu_power(n) || FIXED.contains(&n.as_str())).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn look<'a>(vals: &'a [(&'a str, f64)]) -> impl Fn(&str) -> Option<f64> + 'a {
        move |n| vals.iter().find(|v| v.0 == n).map(|v| v.1)
    }
    #[test]
    fn module_is_a_measured_part_and_plug_takes_precedence() {
        let names = inputs(&["p.module".into(), "p.module.5v".into(), "g0.pw".into(), "p.wall".into()]);
        assert_eq!(names, ["p.module", "g0.pw", "p.wall"]);
        let plan = WallPlan::new(&names, |n| names.iter().position(|x| x == n), Params { baseline_watts: 2.0, psu_efficiency: 0.8 });
        let est = plan.eval(|i| [Some(10.0), Some(4.0), None][i]).unwrap();
        assert_eq!((est.method, est.w), (Method::Estimate, 15.0));
        let plug = plan.eval(|i| [Some(10.0), Some(4.0), Some(18.0)][i]).unwrap();
        assert_eq!((plug.method, plug.w), (Method::Plug, 18.0));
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
        assert!(!is_gpu_power("g0.pl") && is_gpu_power("a1.pw") && is_gpu_power("i0.pw") && !is_gpu_power("g0foo.pw") && !is_gpu_power("p.gpu"));
        // WallPlan matches wall() identically
        let plan = WallPlan::new(&names, |nm| names.iter().position(|x| x == nm), Params { baseline_watts: 30.0, psu_efficiency: 0.75 });
        let vals = [Some(70.0), Some(200.0), None, Some(10.0)];
        let p = plan.eval(|i| vals[i]).unwrap();
        assert!((p.w - a.w).abs() < 1e-12 && p.method == a.method);
    }
}

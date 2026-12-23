//! Whole-machine ("wall") power from the recorded series, shared by the TUI
//! cost line, `summary` and `export`. Rules, in order:
//!   1. p.sys  (battery controller or Energy Meter)         -> whole machine, DC side
//!   2. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
//!      parts = p.module, or p.apu, or p.cpu + p.gpu + p.ane/p.npu + p.dram, or p.pkg + every gN.pw / aN.pw / iN.pw.
//!   3. batt.w < 0 (battery discharging, when no other power rail exists) -> whole machine, DC side

use bedside_proto::series::{self, PowerRole};

/// The power series besides the GPUs' own.
const FIXED: [&str; 10] =
    [series::P_MODULE, series::P_SYS, series::P_APU, series::P_CPU, series::P_GPU, series::P_ANE, series::P_NPU, series::P_DRAM, series::P_PKG, series::BATT_W];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    System,
    Model,
    BatteryModel,
    Estimate,
}

impl Method {
    pub fn tag(self) -> &'static str {
        match self {
            Method::System => "system",
            Method::Model => "model",
            Method::BatteryModel => "battery_model",
            Method::Estimate => "estimate",
        }
    }
    pub fn text(self) -> &'static str {
        match self {
            Method::System => "whole machine",
            Method::Model => "estimated: software power model (CPU/GPU/freq/voltage)",
            Method::BatteryModel => "estimated: battery-calibrated AC power model",
            Method::Estimate => "estimated: (measured parts + baseline) / PSU efficiency",
        }
    }
    /// True for whole-machine software/battery power models rendered with `≈`.
    pub fn is_model(self) -> bool {
        matches!(self, Method::Model | Method::BatteryModel)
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
    /// True when `p.sys` comes from a software power model (e.g. Raspberry Pi 4)
    /// rather than a hardware whole-system sensor.
    pub model: bool,
    /// Optional battery-calibrated AC whole-machine power model `(base_w, slope_w)`
    /// from `INFO` `power_est`, used only when no direct power rail exists and
    /// `batt.w >= -0.05` (plugged into AC).
    pub power_est: Option<(f64, f64)>,
    /// Optional GPU-utilization slope (watts per 100% GPU busy) from `INFO`
    /// `power_est.gpu` when calibrated alongside `power_est`.
    pub power_est_gpu: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params { baseline_watts: 30.0, psu_efficiency: 0.9, model: false, power_est: None, power_est_gpu: 0.0 }
    }
}

/// `look(name)` gives the real value of a series; `names` lists the series
/// present (to find GPU power series).
#[cfg(test)]
pub fn wall(look: &dyn Fn(&str) -> Option<f64>, names: &[String], p: Params) -> Option<Wall> {
    if let Some(w) = look(series::P_SYS) {
        return Some(Wall { w, method: if p.model { Method::Model } else { Method::System } });
    }
    let mut parts: Option<f64> = None;
    if let Some(w) = look(series::P_MODULE).or_else(|| look(series::P_APU)) {
        parts = Some(w);
    } else if let Some(w) = look(series::P_CPU) {
        parts = Some(
            w + look(series::P_GPU).unwrap_or(0.0)
                + look(series::P_ANE).unwrap_or(0.0)
                + look(series::P_NPU).unwrap_or(0.0)
                + look(series::P_DRAM).unwrap_or(0.0),
        );
    } else {
        parts = look(series::P_PKG).or(parts);
        for n in names.iter().filter(|n| is_gpu_power(n)) {
            if let Some(w) = look(n) {
                parts = Some(parts.unwrap_or(0.0) + w);
            }
        }
    }
    if let Some(m) = parts {
        return Some(Wall { w: (m + p.baseline_watts) / p.psu_efficiency.max(0.1), method: Method::Estimate });
    }
    if let Some(bw) = look(series::BATT_W) {
        if bw < -0.05 {
            return Some(Wall { w: -bw, method: Method::System });
        }
        if let Some((base, slope)) = p.power_est
            && let Some(cpu) = look(series::CPU)
        {
            let gpu = names.iter().find(|n| is_gpu_util(n)).and_then(|n| look(n)).unwrap_or(0.0);
            return Some(Wall { w: PowerEst::eval_with_gpu(base, slope, p.power_est_gpu, cpu, gpu), method: Method::BatteryModel });
        }
    }
    None
}

/// Pre-resolved indices into a series slice for zero-allocation, zero-string-lookup
/// wall power calculation across many buckets (identical rules to `wall`).
pub struct WallPlan {
    p_sys: Option<usize>,
    p_module: Option<usize>,
    p_apu: Option<usize>,
    p_cpu: Option<usize>,
    p_gpu: Option<usize>,
    p_ane: Option<usize>,
    p_npu: Option<usize>,
    p_dram: Option<usize>,
    p_pkg: Option<usize>,
    batt_w: Option<usize>,
    cpu: Option<usize>,
    gpu_u: Option<usize>,
    gpus: Vec<usize>,
    params: Params,
}

impl WallPlan {
    pub fn new(all_names: &[String], find_idx: impl Fn(&str) -> Option<usize>, params: Params) -> Self {
        let gpus = all_names.iter().filter(|n| is_gpu_power(n)).filter_map(|n| find_idx(n)).collect();
        let gpu_u = all_names.iter().find(|n| is_gpu_util(n)).and_then(|n| find_idx(n));
        WallPlan {
            p_sys: find_idx(series::P_SYS),
            p_module: find_idx(series::P_MODULE),
            p_apu: find_idx(series::P_APU),
            p_cpu: find_idx(series::P_CPU),
            p_gpu: find_idx(series::P_GPU),
            p_ane: find_idx(series::P_ANE),
            p_npu: find_idx(series::P_NPU),
            p_dram: find_idx(series::P_DRAM),
            p_pkg: find_idx(series::P_PKG),
            batt_w: find_idx(series::BATT_W),
            cpu: find_idx(series::CPU),
            gpu_u,
            gpus,
            params,
        }
    }

    #[inline]
    pub fn eval(&self, get: impl Fn(usize) -> Option<f64>) -> Option<Wall> {
        if let Some(w) = self.p_sys.and_then(&get) {
            return Some(Wall { w, method: if self.params.model { Method::Model } else { Method::System } });
        }
        let mut parts: Option<f64> = None;
        if let Some(w) = self.p_module.and_then(&get).or_else(|| self.p_apu.and_then(&get)) {
            parts = Some(w);
        } else if let Some(w) = self.p_cpu.and_then(&get) {
            parts = Some(
                w + self.p_gpu.and_then(&get).unwrap_or(0.0)
                    + self.p_ane.and_then(&get).unwrap_or(0.0)
                    + self.p_npu.and_then(&get).unwrap_or(0.0)
                    + self.p_dram.and_then(&get).unwrap_or(0.0),
            );
        } else {
            parts = self.p_pkg.and_then(&get).or(parts);
            for &g in &self.gpus {
                if let Some(w) = get(g) {
                    parts = Some(parts.unwrap_or(0.0) + w);
                }
            }
        }
        if let Some(m) = parts {
            return Some(Wall { w: (m + self.params.baseline_watts) / self.params.psu_efficiency.max(0.1), method: Method::Estimate });
        }
        if let Some(bw) = self.batt_w.and_then(&get) {
            if bw < -0.05 {
                return Some(Wall { w: -bw, method: Method::System });
            }
            if let Some((base, slope)) = self.params.power_est
                && let Some(cpu) = self.cpu.and_then(&get)
            {
                let gpu = self.gpu_u.and_then(&get).unwrap_or(0.0);
                return Some(Wall { w: PowerEst::eval_with_gpu(base, slope, self.params.power_est_gpu, cpu, gpu), method: Method::BatteryModel });
            }
        }
        None
    }

    /// True when this bucket has any whole-machine, CPU, APU, module, or
    /// effective battery power reading (matching `WallPlan::eval`, where
    /// discrete GPU power takes precedence over the battery fallback when no
    /// system/CPU rail exists).
    #[inline]
    pub fn has_non_gpu_power(&self, get: impl Fn(usize) -> Option<f64>) -> bool {
        if self.p_sys.and_then(&get).is_some()
            || self.p_module.and_then(&get).is_some()
            || self.p_apu.and_then(&get).is_some()
            || self.p_cpu.and_then(&get).is_some()
            || self.p_pkg.and_then(&get).is_some()
        {
            return true;
        }
        // Only count the battery fallback when no discrete GPU rail would
        // preempt it in `WallPlan::eval`.
        self.gpu_sum(&get).is_none()
            && self.batt_w.and_then(&get).is_some_and(|bw| bw < -0.05 || (self.params.power_est.is_some() && self.cpu.and_then(&get).is_some()))
    }

    /// Sum of discrete GPU board power readings in this bucket, if any.
    #[inline]
    pub fn gpu_sum(&self, get: impl Fn(usize) -> Option<f64>) -> Option<f64> {
        let mut sum: Option<f64> = None;
        for &g in &self.gpus {
            if let Some(w) = get(g) {
                sum = Some(sum.unwrap_or(0.0) + w);
            }
        }
        sum
    }
}

/// gN.pw (NVIDIA), aN.pw (discrete AMD), and iN.pw (discrete Intel).
pub fn is_gpu_power(n: &str) -> bool {
    matches!(n.as_bytes().first(), Some(b'g' | b'a' | b'i')) && series::power_role(n) == Some(PowerRole::Gpu)
}

/// Primary GPU utilization series (`q0.u`, `g0.u`, `a0.u`, `i0.u`, `m0.u`, `v0.u`).
pub fn is_gpu_util(n: &str) -> bool {
    let b = n.as_bytes();
    b.len() >= 4 && matches!(b[0], b'q' | b'g' | b'a' | b'i' | b'm' | b'v') && b[1].is_ascii_digit() && n.ends_with(".u")
}

/// The series `wall` may read, for a query. On battery-only hosts (no direct
/// power rail besides `batt.w`), also includes `cpu` (and the primary GPU
/// utilization series, if any) so battery-calibrated AC estimation works in
/// `summary`, `export --wall`, and the fleet period view.
pub fn inputs(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = names.iter().filter(|n| is_gpu_power(n) || FIXED.contains(&n.as_str())).cloned().collect();
    let only_batt = out.len() == 1 && out[0] == series::BATT_W;
    if only_batt {
        if names.iter().any(|n| n == series::CPU) {
            out.push(series::CPU.to_string());
        }
        if let Some(gu) = names.iter().find(|n| is_gpu_util(n)) {
            out.push(gu.clone());
        }
    }
    out
}

/// Seconds a bucket of `step` s with `n` samples counts for: what its daemon
/// says they cover, which for samples taken at a longer interval is more
/// than the bucket's width (the buckets up to the next sample are empty);
/// from an older daemon, which does not say, `n` at its `interval`.
pub fn bucket_secs(covered: Option<f64>, n: i64, interval: u32, step: u32) -> f64 {
    let iv = interval.max(1);
    match covered {
        // (no interval is longer than an hour)
        Some(s) => s.clamp(0.0, step.max(3600) as f64),
        None => (n.max(0) as f64 * iv as f64).min(step.max(iv) as f64),
    }
}

/// Online 2D ordinary least-squares estimator of whole-machine system power on
/// AC (`W ≈ base_w + cpu_slope * cpu_frac + gpu_slope * gpu_frac`), calibrated
/// solely from a laptop's own measured battery discharge history
/// (`ac == 0 && batt.w < -0.1`). Falls back to 1D CPU regression when GPU
/// variance is low, and to a constant mean estimate when CPU variance is low.
#[derive(Clone, Copy, Debug, Default)]
pub struct PowerEst {
    n: u64,
    sum_x: f64,
    sum_g: f64,
    sum_y: f64,
    sum_xx: f64,
    sum_gg: f64,
    sum_xg: f64,
    sum_xy: f64,
    sum_gy: f64,
}

impl PowerEst {
    /// Record one measured battery discharge observation (`cpu_pct` in 0..=100,
    /// `discharge_w` > 0 in watts) with `gpu_pct = 0.0`.
    #[cfg(test)]
    pub fn push(&mut self, cpu_pct: f64, discharge_w: f64) {
        self.push_with_gpu(cpu_pct, 0.0, discharge_w);
    }

    /// Record one measured battery discharge observation (`cpu_pct`, `gpu_pct`
    /// in 0..=100, `discharge_w` > 0 in watts).
    pub fn push_with_gpu(&mut self, cpu_pct: f64, gpu_pct: f64, discharge_w: f64) {
        if !cpu_pct.is_finite() || !gpu_pct.is_finite() || !discharge_w.is_finite() || !(0.2..=300.0).contains(&discharge_w) {
            return;
        }
        let x = (cpu_pct / 100.0).clamp(0.0, 1.0);
        let g = (gpu_pct / 100.0).clamp(0.0, 1.0);
        self.n = self.n.saturating_add(1);
        self.sum_x += x;
        self.sum_g += g;
        self.sum_y += discharge_w;
        self.sum_xx += x * x;
        self.sum_gg += g * g;
        self.sum_xg += x * g;
        self.sum_xy += x * discharge_w;
        self.sum_gy += g * discharge_w;
    }

    /// Fitted `(base_w, cpu_slope_w, gpu_slope_w)` once at least 5 discharge
    /// observations exist.
    pub fn fit_full(&self) -> Option<(f64, f64, f64)> {
        if self.n < 5 {
            return None;
        }
        let n = self.n as f64;
        let mx = self.sum_x / n;
        let mg = self.sum_g / n;
        let my = self.sum_y / n;
        let var_x = (self.sum_xx / n - mx * mx).max(0.0);
        let var_g = (self.sum_gg / n - mg * mg).max(0.0);
        let cov_xg = self.sum_xg / n - mx * mg;
        let cov_xy = self.sum_xy / n - mx * my;
        let cov_gy = self.sum_gy / n - mg * my;
        let det = var_x * var_g - cov_xg * cov_xg;
        if var_x >= 0.0005 && var_g >= 0.002 && det > 1e-6 {
            let raw_a = (var_g * cov_xy - cov_xg * cov_gy) / det;
            let raw_b = (var_x * cov_gy - cov_xg * cov_xy) / det;
            if raw_b >= 1.0 {
                let a = raw_a.clamp(4.0, 150.0);
                let b = raw_b.clamp(0.0, 100.0);
                let base = (my - a * mx - b * mg).clamp(1.0, 60.0);
                return Some((base, a, b));
            }
        }
        let (base, slope) = if var_x >= 0.0005 {
            let slope = (cov_xy / var_x).clamp(4.0, 150.0);
            let base = (my - slope * mx).clamp(1.0, 60.0);
            (base, slope)
        } else {
            // Too little CPU-load variation to separate idle power from slope:
            // anchor to the observed mean as a constant estimate until varied
            // load samples arrive (never add a guessed slope on top of `my`).
            (my.clamp(1.0, 200.0), 0.0)
        };
        Some((base, slope, 0.0))
    }

    /// Fitted `(base_w, cpu_slope_w)` once at least 5 discharge observations exist.
    pub fn fit(&self) -> Option<(f64, f64)> {
        self.fit_full().map(|(b, a, _)| (b, a))
    }

    /// Format as `INFO` value `base,slope` (e.g. `"4.6,43.6"`).
    pub fn format_info(&self) -> Option<String> {
        let (b, s) = self.fit()?;
        Some(format!("{b:.1},{s:.1}"))
    }

    /// Format optional `INFO` `power_est.gpu` slope when calibrated (`>= 1.0 W`).
    pub fn format_gpu_info(&self) -> Option<String> {
        let (_, _, g) = self.fit_full()?;
        (g >= 1.0).then(|| format!("{g:.1}"))
    }

    /// Parse `INFO` `power_est=base,slope`.
    pub fn parse_info(s: &str) -> Option<(f64, f64)> {
        let (a, b) = s.trim().split_once(',')?;
        let base: f64 = a.trim().parse().ok()?;
        let slope: f64 = b.trim().parse().ok()?;
        (base.is_finite() && slope.is_finite() && (0.5..=200.0).contains(&base) && (0.0..=500.0).contains(&slope)).then_some((base, slope))
    }

    /// Parse optional `INFO` `power_est.gpu=slope`.
    pub fn parse_gpu_info(s: &str) -> Option<f64> {
        let g: f64 = s.trim().parse().ok()?;
        (g.is_finite() && (0.0..=300.0).contains(&g)).then_some(g)
    }

    /// Estimated whole-machine watts at `cpu_pct` (0..=100).
    #[cfg(test)]
    pub fn eval(base: f64, slope: f64, cpu_pct: f64) -> f64 {
        Self::eval_with_gpu(base, slope, 0.0, cpu_pct, 0.0)
    }

    /// Estimated whole-machine watts at `cpu_pct` and `gpu_pct` (0..=100).
    pub fn eval_with_gpu(base: f64, cpu_slope: f64, gpu_slope: f64, cpu_pct: f64, gpu_pct: f64) -> f64 {
        (base + cpu_slope * (cpu_pct / 100.0).clamp(0.0, 1.0) + gpu_slope * (gpu_pct / 100.0).clamp(0.0, 1.0)).max(0.5)
    }
}

/// [`bucket_secs`] of bucket `i` of an answer's power series: that of the
/// most covered one.
#[cfg(feature = "tui")]
pub fn answer_secs(r: &crate::proto::RFrame, i: usize, interval: u32) -> f64 {
    let power = |n: &str| is_gpu_power(n) || FIXED.contains(&n);
    (r.series.iter().filter(|s| power(&s.name)))
        .filter_map(|s| Some(bucket_secs(s.covered(i).map(f64::from), s.buckets.get(i)?.n as i64, interval, r.step)))
        .fold(0.0, f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn look<'a>(vals: &'a [(&'a str, f64)]) -> impl Fn(&str) -> Option<f64> + 'a {
        move |n| vals.iter().find(|v| v.0 == n).map(|v| v.1)
    }
    #[test]
    fn module_is_a_measured_part_and_sys_takes_precedence() {
        let names = inputs(&["p.module".into(), "p.module.5v".into(), "g0.pw".into(), "p.sys".into()]);
        assert_eq!(names, ["p.module", "g0.pw", "p.sys"]);
        let plan = WallPlan::new(&names, |n| names.iter().position(|x| x == n), Params { baseline_watts: 2.0, psu_efficiency: 0.8, ..Params::default() });
        let est = plan.eval(|i| [Some(10.0), Some(4.0), None][i]).unwrap();
        assert_eq!((est.method, est.w), (Method::Estimate, 15.0));
        let sys = plan.eval(|i| [Some(10.0), Some(4.0), Some(18.0)][i]).unwrap();
        assert_eq!((sys.method, sys.w), (Method::System, 18.0));
        let model_plan = WallPlan::new(&names, |n| names.iter().position(|x| x == n), Params { model: true, ..Params::default() });
        let m = model_plan.eval(|i| [None, None, Some(3.2)][i]).unwrap();
        assert_eq!((m.method, m.w), (Method::Model, 3.2));
    }

    #[test]
    fn windows_rails_without_system_meter() {
        let names = inputs(&["p.cpu".into(), "p.npu".into(), "p.in".into()]);
        assert_eq!(names, ["p.cpu", "p.npu"]);
        let params = Params { baseline_watts: 0.0, psu_efficiency: 1.0, ..Params::default() };
        let plan = WallPlan::new(&names, |n| names.iter().position(|x| x == n), params);
        assert_eq!(plan.eval(|i| Some([2.0, 1.0][i])).unwrap().w, 3.0);
        assert_eq!(wall(&look(&[("p.cpu", 2.0), ("p.npu", 1.0)]), &names, params).unwrap().w, 3.0);
    }

    #[test]
    fn wall_rules() {
        let names: Vec<String> = ["p.pkg", "g0.pw", "g0.pl", "cpu"].iter().map(|s| s.to_string()).collect();
        let a = wall(&look(&[("p.pkg", 70.0), ("g0.pw", 200.0)]), &names, Params { baseline_watts: 30.0, psu_efficiency: 0.75, ..Params::default() }).unwrap();
        assert!((a.w - 400.0).abs() < 1e-9);
        assert_eq!(a.method, Method::Estimate);
        let b = wall(&look(&[("p.sys", 20.0), ("p.cpu", 5.0)]), &names, Params::default()).unwrap();
        assert_eq!(b.method, Method::System);
        assert!(wall(&look(&[]), &names, Params::default()).is_none());
        assert!(!is_gpu_power("g0.pl") && is_gpu_power("a1.pw") && is_gpu_power("i0.pw") && !is_gpu_power("g0foo.pw") && !is_gpu_power("p.gpu"));
        // WallPlan matches wall() identically
        let plan = WallPlan::new(&names, |nm| names.iter().position(|x| x == nm), Params { baseline_watts: 30.0, psu_efficiency: 0.75, ..Params::default() });
        let vals = [Some(70.0), Some(200.0), None, Some(10.0)];
        let p = plan.eval(|i| vals[i]).unwrap();
        assert!((p.w - a.w).abs() < 1e-12 && p.method == a.method);
    }

    #[test]
    fn battery_discharge_fallback_for_wall_power() {
        let names: Vec<String> = ["cpu", "batt.w"].iter().map(|s| s.to_string()).collect();
        assert_eq!(inputs(&names), ["batt.w", "cpu"]);
        let plan = WallPlan::new(&names, |nm| names.iter().position(|x| x == nm), Params::default());
        // Discharging: negative batt.w is whole-machine DC draw (no desktop baseline added).
        let dis = wall(&look(&[("batt.w", -6.5)]), &names, Params::default()).unwrap();
        assert!((dis.w - 6.5).abs() < 1e-9 && dis.method == Method::System);
        let p_dis = plan.eval(|i| [Some(5.0), Some(-6.5)][i]).unwrap();
        assert!((p_dis.w - 6.5).abs() < 1e-9 && p_dis.method == Method::System);
        // Charging or full on AC without calibration: does not misreport charge rate as system draw.
        assert!(wall(&look(&[("batt.w", 25.0)]), &names, Params::default()).is_none());
        assert!(wall(&look(&[("batt.w", 0.0)]), &names, Params::default()).is_none());
        assert!(plan.eval(|i| [Some(5.0), Some(25.0)][i]).is_none());
        // With battery-calibrated power_est, AC buckets estimate whole-machine draw from CPU%.
        let est_params = Params { power_est: Some((4.5, 40.0)), ..Params::default() };
        let est_plan = WallPlan::new(&names, |nm| names.iter().position(|x| x == nm), est_params);
        let ac_w = wall(&look(&[("cpu", 10.0), ("batt.w", 12.0)]), &names, est_params).unwrap();
        assert!((ac_w.w - 8.5).abs() < 1e-9 && ac_w.method == Method::BatteryModel && ac_w.method.is_model());
        let p_ac = est_plan.eval(|i| [Some(10.0), Some(12.0)][i]).unwrap();
        assert!((p_ac.w - 8.5).abs() < 1e-9 && p_ac.method == Method::BatteryModel);
        // While discharging, exact -batt.w still wins over power_est.
        let p_bat = est_plan.eval(|i| [Some(10.0), Some(-6.2)][i]).unwrap();
        assert!((p_bat.w - 6.2).abs() < 1e-9 && p_bat.method == Method::System);
        // Explicit power rails (p.pkg / p.sys) always take precedence over batt.w.
        let both: Vec<String> = ["p.pkg", "batt.w"].iter().map(|s| s.to_string()).collect();
        let pkg = wall(&look(&[("p.pkg", 15.0), ("batt.w", -20.0)]), &both, Params { baseline_watts: 5.0, psu_efficiency: 1.0, ..Params::default() }).unwrap();
        assert!((pkg.w - 20.0).abs() < 1e-9 && pkg.method == Method::Estimate);
    }

    #[test]
    fn power_est_calibrates_from_battery_discharge_and_round_trips() {
        let mut est = PowerEst::default();
        // Fewer than 5 samples: not calibrated yet.
        for _ in 0..4 {
            est.push(5.0, 5.0);
        }
        assert!(est.fit().is_none());
        // True model: 4.5 + 30.0 * cpu_frac
        let mut est2 = PowerEst::default();
        for &(cpu, w) in &[(0.0, 4.5), (10.0, 7.5), (20.0, 10.5), (50.0, 19.5), (80.0, 28.5), (100.0, 34.5)] {
            est2.push(cpu, w);
        }
        let (base, slope) = est2.fit().unwrap();
        assert!((base - 4.5).abs() < 1e-6 && (slope - 30.0).abs() < 1e-6, "({base}, {slope})");
        let s = est2.format_info().unwrap();
        assert_eq!(s, "4.5,30.0");
        assert_eq!(PowerEst::parse_info(&s), Some((4.5, 30.0)));
        assert!((PowerEst::eval(4.5, 30.0, 50.0) - 19.5).abs() < 1e-6);
        // Low-variance samples anchor to the observed mean as a constant estimate
        // rather than inventing a slope on top of `my`.
        let mut idle = PowerEst::default();
        for _ in 0..6 {
            idle.push(2.0, 4.8);
        }
        let (ib, is) = idle.fit().unwrap();
        assert!((ib - 4.8).abs() < 1e-6 && is == 0.0, "({ib}, {is})");
        let mut loaded = PowerEst::default();
        for _ in 0..5 {
            loaded.push(100.0, 30.0);
        }
        let (lb, ls) = loaded.fit().unwrap();
        assert!((lb - 30.0).abs() < 1e-6 && ls == 0.0, "({lb}, {ls})");
        assert!((PowerEst::eval(lb, ls, 100.0) - 30.0).abs() < 1e-6);
        // 2D CPU+GPU OLS separates GPU draw accurately when GPU load varies.
        let mut est_2d = PowerEst::default();
        // True model: 4.0 + 30.0 * cpu_frac + 15.0 * gpu_frac
        for &(cpu, gpu) in &[(0.0, 0.0), (50.0, 0.0), (0.0, 50.0), (50.0, 50.0), (100.0, 20.0), (20.0, 100.0)] {
            est_2d.push_with_gpu(cpu, gpu, 4.0 + 30.0 * (cpu / 100.0) + 15.0 * (gpu / 100.0));
        }
        let (b2, a2, g2) = est_2d.fit_full().unwrap();
        assert!((b2 - 4.0).abs() < 1e-5 && (a2 - 30.0).abs() < 1e-5 && (g2 - 15.0).abs() < 1e-5, "({b2}, {a2}, {g2})");
        assert_eq!(est_2d.format_gpu_info().as_deref(), Some("15.0"));
        assert_eq!(PowerEst::parse_gpu_info("15.0"), Some(15.0));
        assert!((PowerEst::eval_with_gpu(b2, a2, g2, 20.0, 40.0) - 16.0).abs() < 1e-5);
        // Malformed INFO values rejected.
        assert!(PowerEst::parse_info("bad").is_none());
        assert!(PowerEst::parse_info("-1,10").is_none());
        assert!(PowerEst::parse_gpu_info("-5").is_none());
    }
}

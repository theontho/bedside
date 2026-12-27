use super::*;

/// Write fast Linux sysfs sensors: devfreq memory/cache (`ddr`, `llcc`,
/// `ddr-qos`), display backlight, ACPI platform profile, and CPU governor/EPP.
pub(super) fn write_linux_fast_extra_sensors(devfreq_root: &Path, bl_root: &Path, cpu_root: &Path, acpi_profile: &Path, out: &mut String) {
    let read_mhz = |p: &Path| sys::read_small(p).and_then(|s| parse::parse_u64(&s)).filter(|&hz| hz > 0).map(|hz| hz as f64 / 1e6);
    if let Some(cur) = read_mhz(&devfreq_root.join("ddr/cur_freq")) {
        let max = read_mhz(&devfreq_root.join("ddr/max_freq"));
        sensors::write_row(out, "memory", "DDR Clock", "MHz", Some(cur), max);
    }
    if let Some(cur) = sys::read_small(devfreq_root.join("ddr-qos/cur_freq")).and_then(|s| parse::parse_u64(&s)) {
        let max = sys::read_small(devfreq_root.join("ddr-qos/max_freq")).and_then(|s| parse::parse_u64(&s)).filter(|&m| m > 0);
        if let Some(m) = max {
            let pct = ((cur as f64 / m as f64) * 100.0).clamp(0.0, 100.0);
            sensors::write_row(out, "memory", "DDR Demand", "%", Some(pct), Some(100.0));
        }
    }
    if let Some(cur) = read_mhz(&devfreq_root.join("llcc/cur_freq")) {
        let max = read_mhz(&devfreq_root.join("llcc/max_freq"));
        sensors::write_row(out, "soc", "System Cache (LLCC)", "MHz", Some(cur), max);
    }
    if let Some(pct) = read_backlight_pct_in(bl_root) {
        sensors::write_row(out, "power", "Display brightness", "%", Some(pct), Some(100.0));
    }
    if let Some(prof) = sys::read_small(acpi_profile) {
        let t = prof.trim();
        if !t.is_empty() {
            sensors::write_text(out, "power", "Power profile", t);
        }
    }
    if let Some(gov) =
        sys::read_small(cpu_root.join("cpufreq/policy0/scaling_governor")).or_else(|| sys::read_small(cpu_root.join("cpu0/cpufreq/scaling_governor")))
    {
        let t = gov.trim();
        if !t.is_empty() {
            sensors::write_text(out, "power", "CPU governor", t);
        }
    }
    if let Some(epp) = sys::read_small(cpu_root.join("cpufreq/policy0/energy_performance_preference"))
        .or_else(|| sys::read_small(cpu_root.join("cpu0/cpufreq/energy_performance_preference")))
    {
        let t = epp.trim();
        if !t.is_empty() && t != "default" {
            sensors::write_text(out, "power", "Power preference", t);
        }
    }
}

/// Write Linux `/sys/class/power_supply` extra sensors: online USB-C PD
/// supplies, battery charge-limit threshold (`charge_control_end_threshold`,
/// which can block up to ~200 ms on EC/PMIC-GLINK firmware), and peripheral
/// (`scope=Device`) Bluetooth/HID batteries. Run on the background slow worker
/// so it never stalls the main daemon event loop.
pub(super) fn write_linux_power_supply_sensors(ps_root: &Path, out: &mut String) {
    let mut ps_names = sys::list_dir(ps_root);
    ps_names.sort_unstable();
    let mut pd_idx = 0usize;
    let mut periph_batts = 0usize;
    let mut periph_labels: Vec<(String, usize)> = Vec::new();
    for name in ps_names {
        let base = ps_root.join(&name);
        let Some(ty) = sys::read_small(base.join("type")) else { continue };
        match ty.trim() {
            "Battery" => {
                let is_device = sys::read_small(base.join("scope")).is_some_and(|s| s.trim() == "Device");
                if is_device {
                    if periph_batts >= 16 {
                        continue;
                    }
                    let cap = sys::read_small(base.join("capacity")).and_then(|s| parse::parse_u64(&s)).filter(|&v| v <= 100);
                    let level = sys::read_small(base.join("capacity_level"))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"));
                    if cap.is_none() && level.is_none() {
                        continue;
                    }
                    let model = sys::read_small(base.join("model_name"));
                    let base_lbl = friendly_device_battery_label(&name, model.as_deref());
                    let lbl = if let Some((_, count)) = periph_labels.iter_mut().find(|(k, _)| k == &base_lbl) {
                        *count += 1;
                        format!("{base_lbl} {}", *count)
                    } else {
                        periph_labels.push((base_lbl.clone(), 1));
                        base_lbl
                    };
                    if let Some(pct) = cap {
                        sensors::write_row(out, "battery", &lbl, "%", Some(pct as f64), None);
                    } else if let Some(lvl) = level {
                        sensors::write_text(out, "battery", &lbl, &lvl);
                    }
                    periph_batts += 1;
                } else if let Some(lim) = sys::read_small(base.join("charge_control_end_threshold")).and_then(|s| parse::parse_u64(&s))
                    && (1..100).contains(&lim)
                {
                    sensors::write_row(out, "battery", "Charge limit", "%", Some(lim as f64), Some(100.0));
                }
            }
            "USB" if name.contains("ucsi") || name.contains("pd") || name.contains("typec") => {
                let online = sys::read_small(base.join("online")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0);
                if online == 0 {
                    continue;
                }
                pd_idx += 1;
                let lbl = if pd_idx == 1 { "USB-C PD".to_string() } else { format!("USB-C PD {pd_idx}") };
                let v_now = sys::read_small(base.join("voltage_now")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let i_now = sys::read_small(base.join("current_now")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let v_max = sys::read_small(base.join("voltage_max")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let i_max = sys::read_small(base.join("current_max")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let max_w = (v_max > 0.0 && i_max > 0.0).then_some(v_max * i_max);
                if v_now > 0.0 && i_now > 0.0 {
                    sensors::write_row(out, "power", &lbl, "W", Some(v_now * i_now), max_w);
                } else if let Some(mw) = max_w {
                    sensors::write_text(out, "power", &lbl, &format!("{v_max:.0}V · {i_max:.1}A ({mw:.0}W max)"));
                }
            }
            _ => {}
        }
    }
}

/// Write Linux devfreq memory/cache sensors (`ddr`, `llcc`, `ddr-qos`),
/// display backlight, CPU governor / ACPI platform profile, online USB-C PD
/// power supplies, and peripheral (`scope=Device`) Bluetooth/HID batteries
/// into the sensors panel output.
#[cfg(test)]
pub(super) fn write_linux_extra_sensors(devfreq_root: &Path, ps_root: &Path, bl_root: &Path, cpu_root: &Path, acpi_profile: &Path, out: &mut String) {
    write_linux_fast_extra_sensors(devfreq_root, bl_root, cpu_root, acpi_profile, out);
    write_linux_power_supply_sensors(ps_root, out);
}

/// Discovered sysfs paths for a Qualcomm Adreno GPU under `/sys/class/devfreq`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AdrenoPaths {
    pub(super) name: &'static str,
    pub(super) cur_freq: std::path::PathBuf,
    pub(super) active_ms: std::path::PathBuf,
    pub(super) suspended_ms: std::path::PathBuf,
    pub(super) runtime_status: std::path::PathBuf,
}

/// Discover Qualcomm Adreno GPUs exposed via devfreq (`device/driver` -> `adreno`).
pub(super) fn discover_adreno_in(devfreq_root: &Path) -> Vec<AdrenoPaths> {
    let mut names = sys::list_dir(devfreq_root);
    names.sort_unstable();
    let mut out = Vec::new();
    for name in names {
        let base = devfreq_root.join(&name);
        let drv = std::fs::read_link(base.join("device/driver")).ok();
        if drv.as_ref().and_then(|p| p.file_name()).and_then(|s| s.to_str()) != Some("adreno") {
            continue;
        }
        let model = std::fs::read(base.join("device/of_node/compatible")).ok().map_or("Qualcomm Adreno", |b| parse::qcom_adreno_name(&b));
        out.push(AdrenoPaths {
            name: model,
            cur_freq: base.join("cur_freq"),
            active_ms: base.join("device/power/runtime_active_time"),
            suspended_ms: base.join("device/power/runtime_suspended_time"),
            runtime_status: base.join("device/power/runtime_status"),
        });
    }
    out
}

/// Discover Qualcomm Hexagon Compute DSP (NPU) `state` sysfs file under `/sys/class/remoteproc`.
pub(super) fn discover_qcom_cdsp_state(remoteproc_root: &Path) -> Option<std::path::PathBuf> {
    let mut entries = sys::list_dir(remoteproc_root);
    entries.sort_unstable();
    for name in entries {
        let base = remoteproc_root.join(&name);
        if sys::read_small(base.join("name")).as_deref() == Some("cdsp") {
            let st = base.join("state");
            if st.exists() {
                return Some(st);
            }
        }
    }
    None
}

pub(super) struct AdrenoState {
    pub(super) idx: usize,
    pub(super) name: &'static str,
    pub(super) cur_freq: Option<File>,
    pub(super) active_ms: Option<File>,
    pub(super) suspended_ms: Option<File>,
    pub(super) runtime_status: Option<File>,
    pub(super) prev_pm: Option<(u64, u64)>,
    pub(super) mem_last_bytes: Option<u64>,
    pub(super) id_u: Option<u32>,
    pub(super) id_mem: Option<u32>,
    pub(super) id_memt: Option<u32>,
    pub(super) id_sm: Option<u32>,
    pub(super) id_t: Option<u32>,
}

pub(super) fn open_adreno_gpu(p: &AdrenoPaths, idx: usize, has_temp: bool, reg: &mut Registry) -> Option<AdrenoState> {
    let cur_freq = open(&p.cur_freq);
    let active_ms = open(&p.active_ms);
    let suspended_ms = open(&p.suspended_ms);
    let runtime_status = open(&p.runtime_status);
    let has_pm = active_ms.is_some() && suspended_ms.is_some();
    if !has_pm && cur_freq.is_none() && !has_temp {
        return None;
    }
    let id_u = (has_pm || idx == 0).then(|| reg.add(&format!("q{idx}.u"), 1));
    let id_mem = (idx == 0).then(|| reg.add(&format!("q{idx}.mem"), 1));
    let id_memt = (idx == 0).then(|| reg.add(&format!("q{idx}.memt"), 1));
    let id_sm = cur_freq.is_some().then(|| reg.add(&format!("q{idx}.sm"), 1));
    let id_t = has_temp.then(|| reg.add(&format!("q{idx}.t"), 1));
    Some(AdrenoState {
        idx,
        name: p.name,
        cur_freq,
        active_ms,
        suspended_ms,
        runtime_status,
        prev_pm: None,
        mem_last_bytes: None,
        id_u,
        id_mem,
        id_memt,
        id_sm,
        id_t,
    })
}

/// Active residency % from consecutive `(runtime_active_time, runtime_suspended_time)` ms pairs.
pub(super) fn adreno_busy_pct(prev: (u64, u64), cur: (u64, u64)) -> Option<i64> {
    if cur.0 < prev.0 || cur.1 < prev.1 {
        return None;
    }
    let d_act = cur.0 - prev.0;
    let d_susp = cur.1 - prev.1;
    let total = d_act.saturating_add(d_susp);
    if total == 0 {
        return None;
    }
    Some(((d_act.saturating_mul(100).saturating_add(total / 2)) / total).min(100) as i64)
}

/// Maximum plausible temperature (°C) across a group of thermal zone files.
pub(super) fn max_temp(files: &[File]) -> Option<i64> {
    files.iter().filter_map(read_temp).filter(|&t| t > -40 && t < 200 && t != 0).max()
}

/// Refresh Qualcomm multi-zone CPU thermal files (`t.cpu` max and per-core
/// `t.c.N` maxima) on `medium_tick` (5 s) and hold `cpu_multi_last` in between.
pub(super) fn sample_cpu_multi_temps(
    files: &[File],
    cpu_multi_id: Option<u32>,
    cpu_multi_last: &mut Option<i64>,
    qcom_core_temps: &mut [(usize, u32, Vec<usize>, Option<i64>)],
    medium_tick: bool,
    s: &mut Sample,
) {
    if medium_tick {
        if !qcom_core_temps.is_empty() {
            let mut vals: [Option<i64>; 64] = [None; 64];
            let n = files.len();
            let mut extra_vals = if n > vals.len() { vec![None; n] } else { Vec::new() };
            let slice: &mut [Option<i64>] = if n > vals.len() { &mut extra_vals } else { &mut vals[..n] };
            let mut max_v = None;
            for (slot, f) in slice.iter_mut().zip(files) {
                let t = read_temp(f).filter(|&t| t > -40 && t < 200 && t != 0);
                *slot = t;
                if let Some(v) = t {
                    max_v = Some(max_v.map_or(v, |m: i64| m.max(v)));
                }
            }
            *cpu_multi_last = max_v;
            for (_, _, idxs, last) in qcom_core_temps {
                *last = idxs.iter().filter_map(|&idx| slice.get(idx).copied().flatten()).max();
            }
        } else if cpu_multi_id.is_some() {
            *cpu_multi_last = max_temp(files);
        }
    }
    if let (Some(id), Some(t)) = (cpu_multi_id, *cpu_multi_last) {
        s.set(id, t);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AdrenoPm {
    pub(super) suspended: bool,
    pub(super) pm_pct: Option<i64>,
    /// True when a previous PM baseline exists and `runtime_active_time` did
    /// not advance (`d_active_ms == 0`) with non-decreasing `runtime_suspended_time`.
    pub(super) idle_since_prev: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct AdrenoSampleCtx {
    pub(super) temp: Option<i64>,
    pub(super) gem_res_bytes: Option<u64>,
    pub(super) host_mem_bytes: u64,
    pub(super) now_ns: u64,
    pub(super) medium_tick: bool,
}

/// Read Adreno runtime-PM status and residency counters first (~3 us), updating
/// `g.prev_pm`.
pub(super) fn read_adreno_pm(g: &mut AdrenoState) -> AdrenoPm {
    let suspended = g.runtime_status.as_ref().is_some_and(|f| {
        let mut b = [0u8; 32];
        pread_one(f, &mut b).is_some_and(|raw| text(raw).trim() == "suspended")
    });
    let (pm_pct, idle_since_prev) = if let (Some(act), Some(susp)) = (g.active_ms.as_ref().and_then(read_u64), g.suspended_ms.as_ref().and_then(read_u64)) {
        let prev = g.prev_pm.replace((act, susp));
        let pct = prev.and_then(|p| adreno_busy_pct(p, (act, susp)));
        let idle = prev.is_some_and(|(pa, ps)| act == pa && susp >= ps);
        (pct, idle)
    } else {
        g.prev_pm = None;
        (None, false)
    };
    AdrenoPm { suspended, pm_pct, idle_since_prev }
}

/// Sample primary Adreno GPU: reads runtime-PM files first, skips `msm_scan`
/// when the GPU is runtime-suspended with `d_active_ms == 0` on non-`medium_tick`
/// ticks (and on `medium_tick` when `gem_res_bytes` is already available), and
/// resumes full `fdinfo` scanning immediately whenever `d_active_ms > 0`.
pub(super) fn sample_adreno_with_scan(g: &mut AdrenoState, msm_scan: Option<&mut MsmGpuScan>, ctx: AdrenoSampleCtx, s: &mut Sample) {
    let pm = read_adreno_pm(g);
    let suspended_idle = pm.suspended && pm.idle_since_prev;
    let msm = msm_scan.map(|sc| {
        if suspended_idle && (!ctx.medium_tick || ctx.gem_res_bytes.is_some()) {
            sc.advance_idle_baseline(ctx.now_ns);
            MsmGpuSample { util_pct: Some(0.0), mem_bytes: g.mem_last_bytes, clients: 0 }
        } else {
            let allow_discover = !pm.suspended;
            let mut m = sc.sample_paced(ctx.now_ns, ctx.medium_tick, allow_discover, false);
            if suspended_idle {
                m.util_pct = Some(0.0);
            }
            m
        }
    });
    sample_adreno_gpu_with_pm(g, pm, ctx.temp, msm, ctx.gem_res_bytes, ctx.host_mem_bytes, s);
}

#[cfg(test)]
pub(super) fn sample_adreno_gpu(
    g: &mut AdrenoState,
    temp: Option<i64>,
    msm: Option<MsmGpuSample>,
    gem_res_bytes: Option<u64>,
    host_mem_bytes: u64,
    s: &mut Sample,
) {
    let pm = read_adreno_pm(g);
    sample_adreno_gpu_with_pm(g, pm, temp, msm, gem_res_bytes, host_mem_bytes, s);
}

pub(super) fn sample_adreno_gpu_with_pm(
    g: &mut AdrenoState,
    pm: AdrenoPm,
    temp: Option<i64>,
    msm: Option<MsmGpuSample>,
    gem_res_bytes: Option<u64>,
    host_mem_bytes: u64,
    s: &mut Sample,
) {
    if let Some(id) = g.id_u {
        if let Some(u) = msm.and_then(|m| m.util_pct) {
            s.set(id, u.round() as i64);
        } else if let Some(pct) = pm.pm_pct {
            s.set(id, pct);
        }
    }
    let mem_bytes = gem_res_bytes.or_else(|| msm.and_then(|m| m.mem_bytes));
    g.mem_last_bytes = mem_bytes;
    if let (Some(id), Some(bytes)) = (g.id_mem, mem_bytes) {
        s.set(id, (bytes >> 20) as i64);
    }
    if let Some(id) = g.id_memt
        && host_mem_bytes > 0
    {
        s.set(id, ((host_mem_bytes / 2) >> 20) as i64);
    }
    if let Some(id) = g.id_sm {
        if pm.suspended {
            s.set(id, 0);
        } else if let Some(hz) = g.cur_freq.as_ref().and_then(read_u64) {
            s.set(id, ((hz.saturating_add(500_000)) / 1_000_000).min(i64::MAX as u64) as i64);
        }
    }
    if let (Some(id), Some(t)) = (g.id_t, temp) {
        s.set(id, t);
    }
}

/// Per-core tier (`b'E'` efficiency, `b'P'` performance, `b'S'` super/prime)
/// detected from Linux `/sys/devices/system/cpu/cpuN/{cpu_capacity,cpufreq/cpuinfo_max_freq}`.
/// Returns an empty `Vec` for homogeneous CPUs (all cores in one tier).
pub(super) fn detect_core_tiers_in(cpu_root: &Path) -> Vec<u8> {
    let mut cpus = parse::cpu_numbers(&sys::list_dir(cpu_root));
    cpus.sort_unstable();
    let Some(&max_cpu) = cpus.last() else { return Vec::new() };
    let nc = max_cpu + 1;
    if !(2..=parse::MAX_CPUS).contains(&nc) {
        return Vec::new();
    }
    let read_metric = |subpath: &str| -> Option<Vec<u64>> {
        let mut vals = vec![0u64; nc];
        for &c in &cpus {
            let v = sys::read_small(cpu_root.join(format!("cpu{c}/{subpath}"))).and_then(|s| parse::parse_u64(&s))?;
            if v == 0 {
                return None;
            }
            vals[c] = v;
        }
        // Only trust when every logical slot 0..nc has a positive metric.
        vals.iter().all(|&v| v > 0).then_some(vals)
    };
    let vals = read_metric("cpu_capacity").or_else(|| read_metric("cpufreq/cpuinfo_max_freq"));
    let Some(vals) = vals else { return Vec::new() };

    // Cluster distinct sorted values into tiers (merge values within 5% of a tier anchor).
    let mut sorted = vals.clone();
    sorted.sort_unstable();
    let mut anchors: Vec<u64> = Vec::new();
    for v in sorted {
        if anchors.last().is_none_or(|&a| v.saturating_sub(a) * 20 > a) {
            anchors.push(v);
        }
    }
    if anchors.len() < 2 {
        return Vec::new();
    }
    let tier_of = |v: u64| -> usize { anchors.iter().enumerate().min_by_key(|(_, a)| v.abs_diff(**a)).map_or(0, |(idx, _)| idx) };
    let last = anchors.len() - 1;
    vals.into_iter()
        .map(|v| {
            let t = tier_of(v);
            if anchors.len() == 2 {
                if t == 0 { b'E' } else { b'P' }
            } else if t == 0 {
                b'E'
            } else if t == last {
                b'S'
            } else {
                b'P'
            }
        })
        .collect()
}

/// Format Linux heterogeneous core topology lines for `INFO`:
/// emits `cores.e=<n>` when 2-tier efficiency cores form a leading prefix (for
/// older clients) and always emits `cores.types=<E|P|S>...` so any layout
/// (2-tier, 3-tier E/P/S, or P-first Intel hybrid) labels every logical CPU.
pub(super) fn write_core_tiers_info(tiers: &[u8], out: &mut String) {
    use std::fmt::Write as _;
    if tiers.is_empty() {
        return;
    }
    let n_e = tiers.iter().filter(|&&t| t == b'E').count();
    let n_s = tiers.iter().filter(|&&t| t == b'S').count();
    if n_e > 0 && n_s == 0 && n_e < tiers.len() && tiers[..n_e].iter().all(|&t| t == b'E') {
        let _ = writeln!(out, "cores.e={n_e}");
    }
    if let Ok(types) = std::str::from_utf8(tiers) {
        let _ = writeln!(out, "cores.types={types}");
    }
}

/// Build `(cluster_id, core_id) -> "E-core 0" / "P-core 4" / "S-core 0"` for
/// naming Qualcomm per-core thermal zones cleanly in the sensors panel.
pub(super) fn build_qcom_core_labels(cpu_root: &Path, tiers: &[u8]) -> std::collections::HashMap<(u64, u64), String> {
    let mut out = std::collections::HashMap::new();
    let mut cpus = parse::cpu_numbers(&sys::list_dir(cpu_root));
    cpus.sort_unstable();
    let (mut ne, mut np, mut ns) = (0usize, 0usize, 0usize);
    for cpu in cpus {
        let label = match tiers.get(cpu).copied() {
            Some(b'E') => {
                let s = format!("E-core {ne}");
                ne += 1;
                s
            }
            Some(b'P') => {
                let s = format!("P-core {np}");
                np += 1;
                s
            }
            Some(b'S') => {
                let s = format!("S-core {ns}");
                ns += 1;
                s
            }
            _ => format!("CPU Core {cpu}"),
        };
        let topo = |f: &str| sys::read_small(cpu_root.join(format!("cpu{cpu}/topology/{f}"))).and_then(|s| parse::parse_u64(&s));
        let Some(core) = topo("core_id") else { continue };
        let cluster = topo("cluster_id").filter(|&c| c < 65535).or_else(|| topo("physical_package_id")).unwrap_or(0);
        out.entry((cluster, core)).or_insert(label);
    }
    out
}

/// Map Qualcomm `cpu_<cluster>_<core>[_<sensor>]_thermal` entries onto logical
/// CPU indices using `/sys/devices/system/cpu/cpuN/topology/{cluster_id,core_id}`.
pub(super) fn build_qcom_core_map(cpu_root: &Path, cpu_multi: &[(String, String)]) -> Vec<(usize, Vec<String>)> {
    let mut cpus: Vec<(usize, u64, u64)> = parse::cpu_numbers(&sys::list_dir(cpu_root))
        .into_iter()
        .filter_map(|cpu| {
            let topo = |f: &str| sys::read_small(cpu_root.join(format!("cpu{cpu}/topology/{f}"))).and_then(|s| parse::parse_u64(&s));
            let core = topo("core_id")?;
            let cluster = topo("cluster_id").filter(|&c| c < 65535).or_else(|| topo("physical_package_id")).unwrap_or(0);
            Some((cpu, cluster, core))
        })
        .collect();
    cpus.sort_unstable_by_key(|&(cpu, _, _)| cpu);
    let mut out = Vec::new();
    for (cpu, cluster, core) in cpus {
        let paths: Vec<String> = cpu_multi
            .iter()
            .filter_map(|(name, path)| {
                let (c, k) = sensors::parse_qcom_cpu_core_sensor(name)?;
                (c == cluster && k == core).then(|| path.clone())
            })
            .collect();
        if !paths.is_empty() {
            out.push((cpu, paths));
        }
    }
    out
}

/// Extract rounded GPU temperature (°C) and busy percentage (0..=100) from an
/// amdgpu `gpu_metrics` v2.1+ table (`format_revision == 2`,
/// `content_revision >= 1`), where `temperature_gfx` is in centi-Celsius at
/// offset 4 and `average_gfx_activity` is in centi-percent at offset 28.
pub(super) fn amd_metrics_v2_temp_busy(b: &[u8]) -> (Option<i64>, Option<i64>) {
    if b.len() < 64 || b[2] != 2 || b[3] == 0 {
        return (None, None);
    }
    let rd = |off: usize| u16::from_le_bytes([b[off], b[off + 1]]);
    let raw_t = rd(4);
    let raw_u = rd(28);
    let temp = (raw_t > 0 && raw_t != 0xFFFF).then(|| (i64::from(raw_t) + 50) / 100);
    let busy = (raw_u <= 10_000).then(|| (i64::from(raw_u) + 50) / 100);
    (temp, busy)
}

pub(super) fn sample_amd_gpu(a: &mut AmdState, s: &mut Sample, medium_tick: bool) {
    if medium_tick {
        a.vram_last = a.vram.as_ref().and_then(read_u64).map(|v| (v >> 20) as i64);
        a.gtt_last = a.gtt.as_ref().and_then(read_u64).map(|v| (v >> 20) as i64);
    }
    // the sizes were read once: not written for a GPU that stopped answering
    if let Some(v) = a.vram_last {
        s.set(a.ids[1], v);
    }
    if a.vram.is_none() || a.vram_last.is_some() {
        s.set(a.ids[2], (a.vram_total >> 20) as i64);
    }
    if let Some(v) = a.gtt_last {
        s.set(a.ids[3], v);
    }
    if a.gtt.is_none() || a.gtt_last.is_some() {
        s.set(a.ids[4], (a.gtt_total >> 20) as i64);
    }

    let mut busy = None;
    let mut temp = None;
    let mut pw = None;
    if a.apu
        && let Some(f) = &a.metrics
    {
        let mut mb = [0u8; 512];
        let bytes = pread_one(f, &mut mb).unwrap_or(&[]);
        if let Some(sp) = parse::parse_gpu_metrics_v2(bytes) {
            pw = sp.socket;
            s.set_f(a.ids[6], 10, sp.cpu);
            match sp.gfx {
                Some(gfx) => {
                    s.set_f(a.ids[8], 10, gfx);
                    s.set_f(a.ids[7], 10, (sp.soc - gfx).max(0.0));
                }
                None => s.set_f(a.ids[7], 10, sp.soc),
            }
            (temp, busy) = amd_metrics_v2_temp_busy(bytes);
        }
    }
    if busy.is_none() {
        busy = a.busy.as_ref().and_then(read_u64).map(|v| v.min(i64::MAX as u64) as i64);
    }
    if temp.is_none() {
        temp = a.temp.as_ref().and_then(read_temp);
    }
    if pw.is_none() {
        pw = a.power.as_ref().and_then(read_u64).map(|v| v as f64 / 1e6);
    }
    if let Some(v) = busy {
        s.set(a.ids[0], v);
    }
    if let Some(v) = temp {
        s.set(a.ids[9], v);
    }
    if let Some(v) = pw {
        s.set_f(a.ids[5], 10, v);
    }
}

//! Automatic missing-metric and collection-blocker analysis for `bedside report-issue`.

use super::probe::{HardwareProbe, LinuxProbe};
use super::{Bundle, DaemonState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Severity::Error => "[ERROR]",
            Severity::Warning => "[WARN]",
            Severity::Info => "[INFO]",
        }
    }
}

/// One detected missing metric, permission blocker, or configuration/daemon problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub code: &'static str,
    pub category: &'static str,
    pub summary: String,
    pub detail: String,
    pub hint: Option<String>,
}

/// Analyze a collected bundle for missing metrics and collection blockers.
pub fn analyze(b: &Bundle) -> Vec<Finding> {
    let mut out = Vec::new();
    check_daemon(b, &mut out);
    // If we have neither live daemon metrics nor local fallback metrics (e.g. unreachable --host),
    // skip metric-gap checks so we don't emit noisy false positives for an unreached machine.
    if b.metrics.series.is_empty() && b.metrics.info.is_empty() {
        check_probe_blockers(b, &mut out);
        return out;
    }
    check_cpu_temp(b, &mut out);
    check_gpu(b, &mut out);
    check_power(b, &mut out);
    check_fans(b, &mut out);
    check_battery(b, &mut out);
    check_probe_blockers(b, &mut out);
    check_daemon_notes(b, &mut out);
    out
}

fn has_live_series(b: &Bundle, name: &str) -> bool {
    // True if the series is registered AND (either no sample snapshot was taken or the value is present).
    let registered = b.metrics.series.iter().any(|s| s == name);
    if !registered {
        return false;
    }
    if b.metrics.sample.is_empty() {
        return true;
    }
    b.metrics.sample.iter().any(|s| s.name == name && s.value.is_some())
}

fn has_any_live_series(b: &Bundle, names: &[&str]) -> bool {
    names.iter().any(|n| has_live_series(b, n))
}

fn has_prefix_live_series(b: &Bundle, prefix: &str) -> bool {
    let reg_names: Vec<&str> = b.metrics.series.iter().filter(|s| s.starts_with(prefix)).map(String::as_str).collect();
    if reg_names.is_empty() {
        return false;
    }
    if b.metrics.sample.is_empty() {
        return true;
    }
    reg_names.iter().any(|name| b.metrics.sample.iter().any(|s| s.name == *name && s.value.is_some()))
}

fn info_val<'a>(b: &'a Bundle, key: &str) -> Option<&'a str> {
    b.metrics.info.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn check_daemon(b: &Bundle, out: &mut Vec<Finding>) {
    match b.daemon.state {
        DaemonState::Running => {}
        DaemonState::VersionMismatch => {
            out.push(Finding {
                severity: Severity::Error,
                code: "daemon_version_mismatch",
                category: "daemon",
                summary: "Daemon protocol version mismatch".to_string(),
                detail: b.daemon.error.clone().unwrap_or_else(|| "client and daemon speak different protocol versions".to_string()),
                hint: Some("Restart or upgrade bedside so client and daemon match versions.".to_string()),
            });
        }
        DaemonState::AuthFailed => {
            out.push(Finding {
                severity: Severity::Error,
                code: "daemon_auth_failed",
                category: "daemon",
                summary: "Daemon authentication failed".to_string(),
                detail: b.daemon.error.clone().unwrap_or_else(|| "token rejected or missing".to_string()),
                hint: Some("Verify --token or the [hosts] token entry in config.toml.".to_string()),
            });
        }
        DaemonState::Unreachable => {
            let sev = if b.target_remote { Severity::Error } else { Severity::Warning };
            let summary = if b.target_remote {
                "Remote daemon unreachable".to_string()
            } else {
                "Local daemon not running (collected in-process fallback snapshot)".to_string()
            };
            out.push(Finding {
                severity: sev,
                code: "daemon_unreachable",
                category: "daemon",
                summary,
                detail: b.daemon.error.clone().unwrap_or_else(|| "no response on daemon socket/address".to_string()),
                hint: Some(if b.target_remote {
                    "Check that bedside daemon is running on the remote host and reachable.".to_string()
                } else {
                    "Run `bedside daemon` or `bedside service enable` to start the background daemon.".to_string()
                }),
            });
        }
    }
}

fn check_cpu_temp(b: &Bundle, out: &mut Vec<Finding>) {
    if has_live_series(b, "t.cpu") {
        return;
    }
    let mut clues = Vec::new();
    if let Some(lp) = b.hardware.linux.as_ref() {
        let tz: Vec<String> = lp
            .thermal_zones
            .iter()
            .filter_map(|z| {
                let ty = z.zone_type.as_ok()?;
                let low = ty.to_ascii_lowercase();
                if low.contains("cpu") || low.contains("pkg") || low.contains("soc") || low.contains("core") || low.contains("tdie") || low.contains("tctl") {
                    Some(format!("{} (type={}, temp={})", z.dir, ty, z.temp.display()))
                } else {
                    None
                }
            })
            .collect();
        if !tz.is_empty() {
            clues.push(format!("candidate thermal zones: {}", tz.join(", ")));
        }
        let hw: Vec<String> =
            lp.hwmon.iter().filter(|c| c.entries.iter().any(|e| e.file.starts_with("temp"))).map(|c| format!("{} ({})", c.dir, c.name.display())).collect();
        if !hw.is_empty() {
            clues.push(format!("hwmon temp chips: {}", hw.join(", ")));
        }
    } else if let Some(mp) = b.hardware.macos.as_ref() {
        clues.push(format!("SMC available={}, IOHID available={}", mp.smc_available, mp.iohid_available));
    }
    let detail = if clues.is_empty() {
        "Series `t.cpu` is absent or has no valid reading in the snapshot.".to_string()
    } else {
        format!("Series `t.cpu` is absent or missing; {}", clues.join("; "))
    };
    out.push(Finding {
        severity: Severity::Warning,
        code: "cpu_temp_missing",
        category: "temperature",
        summary: "CPU temperature (`t.cpu`) missing".to_string(),
        detail,
        hint: Some("Include the hwmon/thermal_zone probe output when filing a hardware support issue.".to_string()),
    });
}

fn check_gpu(b: &Bundle, out: &mut Vec<Finding>) {
    let info_gpus: Vec<(&str, &str)> = b.metrics.info.iter().filter(|(k, _)| k.starts_with("gpu.")).map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let linux_gpu_clues = linux_gpu_probe_clues(b.hardware.linux.as_ref());
    let has_probe_gpu = !linux_gpu_clues.is_empty() || b.hardware.windows.as_ref().and_then(|w| w.nvidia_smi.as_ref()).is_some_and(|s| !s.gpus.is_empty());

    if info_gpus.is_empty() && !has_probe_gpu {
        return;
    }

    if info_gpus.is_empty() && has_probe_gpu {
        out.push(Finding {
            severity: Severity::Warning,
            code: "gpu_undetected",
            category: "gpu",
            summary: "GPU detected by OS/driver probes but not reported by bedside".to_string(),
            detail: linux_gpu_clues.join("; "),
            hint: Some("Check NVML/DRM/platform driver permissions and include the GPU probe section in the issue.".to_string()),
        });
        return;
    }

    // For each GPU reported in INFO (e.g. `gpu.g0`, `gpu.a0`, `gpu.m0`, `gpu.v0`), check util/temp/power/VRAM.
    for (gpu_key, gpu_name) in info_gpus {
        let id = gpu_key.strip_prefix("gpu.").unwrap_or(gpu_key);
        let series_spec = info_val(b, &format!("gpu_series.{id}"));
        let gs = parse_gpu_series(id, series_spec);
        let mut missing = Vec::new();
        if gs.util.is_none_or(|n| !has_live_series(b, n)) {
            missing.push("utilization");
        }
        if gs.temp.is_none_or(|n| !has_live_series(b, n)) {
            missing.push("temperature");
        }
        if gs.power.is_none_or(|n| !has_live_series(b, n)) {
            missing.push("power");
        }
        // Apple Silicon / integrated unified memory GPUs (m0, a0, nvgpu) may not expose discrete VRAM.
        let unified = id.starts_with('m') || gpu_name.to_ascii_lowercase().contains("nvgpu") || gpu_name.to_ascii_lowercase().contains("orin");
        if !unified && (gs.mem.is_none_or(|n| !has_live_series(b, n)) || gs.memt.is_none_or(|n| !has_live_series(b, n))) {
            missing.push("VRAM");
        }
        if !missing.is_empty() {
            let mut detail = format!("GPU `{id}` ({gpu_name}) is missing: {}", missing.join(", "));
            if !linux_gpu_clues.is_empty() {
                detail.push_str("; probes: ");
                detail.push_str(&linux_gpu_clues.join("; "));
            }
            out.push(Finding {
                severity: Severity::Warning,
                code: "gpu_metrics_missing",
                category: "gpu",
                summary: format!("GPU `{id}` missing {}", missing.join(", ")),
                detail,
                hint: Some("Check DRM/NVML/nvgpu/thermal_zone probes below for alternate kernel paths.".to_string()),
            });
        }
    }
}

struct GpuSeries<'a> {
    util: Option<&'a str>,
    mem: Option<&'a str>,
    memt: Option<&'a str>,
    power: Option<&'a str>,
    temp: Option<&'a str>,
}

fn parse_gpu_series<'a>(id: &str, spec: Option<&'a str>) -> GpuSeries<'a> {
    if let Some(s) = spec {
        // Format: vendor,util,mem_used,mem_total,power,temp
        let parts: Vec<&str> = s.split(',').collect();
        let opt = |i: usize| parts.get(i).copied().filter(|x| !x.is_empty());
        return GpuSeries { util: opt(1), mem: opt(2), memt: opt(3), power: opt(4), temp: opt(5) };
    }
    match id {
        "g0" => GpuSeries { util: Some("g0.u"), mem: Some("g0.mem"), memt: Some("g0.memt"), power: Some("g0.pw"), temp: Some("g0.t") },
        "a0" => GpuSeries { util: Some("a0.u"), mem: Some("a0.mem"), memt: Some("a0.memt"), power: Some("a0.pw"), temp: Some("t.agpu") },
        "m0" => GpuSeries { util: Some("m0.u"), mem: None, memt: None, power: Some("p.gpu"), temp: Some("m0.t") },
        "v0" => GpuSeries { util: Some("v0.u"), mem: Some("v0.mem"), memt: Some("v0.memt"), power: Some("v0.pw"), temp: Some("v0.t") },
        _ => GpuSeries { util: None, mem: None, memt: None, power: None, temp: None },
    }
}

fn linux_gpu_probe_clues(lp: Option<&LinuxProbe>) -> Vec<String> {
    let Some(lp) = lp else { return Vec::new() };
    let mut clues = Vec::new();
    for c in &lp.drm_cards {
        clues.push(format!(
            "drm/{} driver={} vendor={} device={} busy={}",
            c.card,
            c.driver.as_deref().unwrap_or("?"),
            c.vendor.as_deref().unwrap_or("?"),
            c.device.as_deref().unwrap_or("?"),
            c.gpu_busy_percent.display()
        ));
    }
    for p in &lp.platform_gpus {
        clues.push(format!("platform/{} load={}", p.path, p.load.display()));
    }
    if let Some(smi) = &lp.nvidia_smi {
        for g in &smi.gpus {
            if g.na_fields.is_empty() {
                clues.push(format!("nvidia-smi[{}] {}", g.index, g.name));
            } else {
                clues.push(format!("nvidia-smi[{}] {} reports N/A for: {}", g.index, g.name, g.na_fields.join(", ")));
            }
        }
        if let Some(err) = &smi.error {
            clues.push(format!("nvidia-smi error: {err}"));
        }
    }
    clues
}

fn check_power(b: &Bundle, out: &mut Vec<Finding>) {
    let has_power = has_any_live_series(b, &["p.pkg", "p.module", "p.dram", "p.wall", "p.sys", "p.apu", "p.gpu", "p.bat"]);

    if let Some(lp) = b.hardware.linux.as_ref() {
        let eacces_zones: Vec<&str> = lp.powercap.iter().filter(|z| z.energy_uj.is_permission_denied()).map(|z| z.path.as_str()).collect();
        if !eacces_zones.is_empty() && !has_any_live_series(b, &["p.pkg", "p.dram"]) {
            let helper_note = b.helper.summary.clone();
            out.push(Finding {
                severity: Severity::Warning,
                code: "rapl_permission_denied",
                category: "power",
                summary: "Intel/AMD RAPL energy counters unreadable (EACCES)".to_string(),
                detail: format!("Permission denied on powercap zones: {}; helper status: {helper_note}", eacces_zones.join(", ")),
                hint: Some("Install `bedside-rapl` with `setcap cap_dac_read_search+ep` (see INSTALL.md).".to_string()),
            });
        }

        // Catch Xeon D case (#230): child powercap zone named `dram` while `p.dram` is missing.
        let has_dram_zone = lp.powercap.iter().any(|z| z.name.as_ok().is_some_and(|n| n.eq_ignore_ascii_case("dram")));
        if has_dram_zone && !has_live_series(b, "p.dram") && eacces_zones.is_empty() {
            out.push(Finding {
                severity: Severity::Warning,
                code: "rapl_dram_missing",
                category: "power",
                summary: "RAPL `dram` zone exists in powercap but `p.dram` is missing".to_string(),
                detail: "Found a powercap zone named `dram`, yet `p.dram` is absent or missing in the live sample.".to_string(),
                hint: Some("Check powercap zone hierarchy and permissions in the raw probes below.".to_string()),
            });
        }

        // Catch Jetson INA3221 case (#231): volt + curr rails present without watt inputs while `p.module` is missing.
        let has_ina3221 = lp.hwmon.iter().any(|c| c.name.as_ok().is_some_and(|n| n.eq_ignore_ascii_case("ina3221")));
        if has_ina3221 && !has_live_series(b, "p.module") {
            let rails: Vec<String> = lp
                .hwmon
                .iter()
                .filter(|c| c.name.as_ok().is_some_and(|n| n.eq_ignore_ascii_case("ina3221")))
                .flat_map(|c| c.entries.iter().filter_map(|e| e.label.clone()))
                .collect();
            out.push(Finding {
                severity: Severity::Warning,
                code: "power_missing",
                category: "power",
                summary: "Module power (`p.module`) missing despite INA3221 hwmon rails".to_string(),
                detail: format!(
                    "Found `ina3221` hwmon chip (volt/curr rails: {}) without `p.module`.",
                    if rails.is_empty() { "unlabeled".into() } else { rails.join(", ") }
                ),
                hint: Some("INA3221 exposes volt/curr channels without direct watt inputs; share the hwmon probe output.".to_string()),
            });
            return;
        }
    }

    if !has_power {
        let mut detail = "None of `p.pkg`, `p.module`, `p.dram`, `p.wall`, `p.sys`, `p.apu`, `p.gpu`, or `p.bat` have readings.".to_string();
        if let Some(note) = info_val(b, "note.power") {
            detail.push_str(&format!(" Daemon note: {note}"));
        }
        if let Some(mp) = b.hardware.macos.as_ref() {
            detail.push_str(&format!(
                " macOS probes: IOReport available={} (energy_ch={}), SMC available={} (PSTR={}).",
                mp.ioreport_available, mp.ioreport_energy_channels, mp.smc_available, mp.smc_has_pstr
            ));
        }
        let already_rapl = out.iter().any(|f| f.code == "rapl_permission_denied");
        if !already_rapl {
            out.push(Finding {
                severity: Severity::Warning,
                code: "power_missing",
                category: "power",
                summary: "Power telemetry missing (`p.pkg`/`p.module`/`p.dram`/`p.wall`/`p.sys`)".to_string(),
                detail,
                hint: Some("Check powercap/hwmon/IOReport/SMC probe details below.".to_string()),
            });
        }
    }
}

fn check_fans(b: &Bundle, out: &mut Vec<Finding>) {
    let has_fan_series = has_prefix_live_series(b, "fan.");
    let has_fan_sensor = b.metrics.sensors.iter().any(|s| s.group == "fans" || s.unit == "rpm");
    if has_fan_series || has_fan_sensor {
        return;
    }

    let mut available_fans = Vec::new();
    if let Some(lp) = b.hardware.linux.as_ref() {
        for chip in &lp.hwmon {
            let cname = chip.name.as_ok().unwrap_or("");
            for e in &chip.entries {
                if e.file.starts_with("fan") || e.file == "rpm" || (cname == "pwm_tach" && e.file == "rpm") {
                    available_fans.push(format!("{}/{}/{}={}", chip.dir, cname, e.file, e.value.display()));
                }
            }
        }
    } else if let Some(mp) = b.hardware.macos.as_ref()
        && mp.smc_available
        && mp.smc_fan_count > 0
    {
        available_fans.push(format!("AppleSMC reports {} fan(s) via FNum", mp.smc_fan_count));
    }

    if !available_fans.is_empty() {
        out.push(Finding {
            severity: Severity::Warning,
            code: "fans_missing",
            category: "fans",
            summary: "Fan RPM missing despite available hardware fan sensors".to_string(),
            detail: format!("Detected fan endpoints: {}", available_fans.join(", ")),
            hint: Some("Share the hwmon/SMC fan probe entries when filing an issue.".to_string()),
        });
    }
}

fn check_battery(b: &Bundle, out: &mut Vec<Finding>) {
    let has_bat_series = has_prefix_live_series(b, "bat.") || has_live_series(b, "p.bat");
    let has_bat_sensor = b.metrics.sensors.iter().any(|s| s.group == "battery");
    if has_bat_series || has_bat_sensor {
        return;
    }

    let mut expected = Vec::new();
    if let Some(lp) = b.hardware.linux.as_ref() {
        for ps in &lp.power_supplies {
            if ps.ps_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("Battery") || t.eq_ignore_ascii_case("UPS")) {
                expected.push(format!(
                    "{} (type={}, status={}, capacity={})",
                    ps.name,
                    ps.ps_type.as_deref().unwrap_or("?"),
                    ps.status.as_deref().unwrap_or("?"),
                    ps.capacity.as_deref().unwrap_or("?")
                ));
            }
        }
    } else if let Some(mp) = b.hardware.macos.as_ref()
        && mp.battery_present
    {
        expected.push("AppleSmartBattery present in IOKit".to_string());
    } else if let Some(wp) = b.hardware.windows.as_ref()
        && wp.battery_present == Some(true)
    {
        expected.push("Windows system battery reported present".to_string());
    }

    if !expected.is_empty() {
        out.push(Finding {
            severity: Severity::Warning,
            code: "battery_missing",
            category: "battery",
            summary: "Battery/UPS missing from bedside metrics despite OS presence".to_string(),
            detail: format!("Detected power supply devices: {}", expected.join(", ")),
            hint: Some("Check power_supply uevent readability and share the probe output.".to_string()),
        });
    }
}

fn check_probe_blockers(b: &Bundle, out: &mut Vec<Finding>) {
    let mut denied = Vec::new();
    collect_denied_paths(&b.hardware, &mut denied);
    // Exclude powercap energy_uj if already surfaced by `rapl_permission_denied`.
    let has_rapl_finding = out.iter().any(|f| f.code == "rapl_permission_denied");
    if has_rapl_finding {
        denied.retain(|p| !p.starts_with("powercap/"));
    }
    if !denied.is_empty() {
        out.push(Finding {
            severity: Severity::Warning,
            code: "probe_permission_denied",
            category: "permissions",
            summary: format!("Permission denied (EACCES) on {} hardware probe path(s)", denied.len()),
            detail: format!("Blocked paths: {}", denied.join(", ")),
            hint: Some("Running unprivileged is expected; surface these paths in the issue so a safe reader or capability can be considered.".to_string()),
        });
    }
}

fn collect_denied_paths(hw: &HardwareProbe, out: &mut Vec<String>) {
    let Some(lp) = hw.linux.as_ref() else { return };
    for z in &lp.powercap {
        if z.energy_uj.is_permission_denied() {
            out.push(format!("powercap/{}/energy_uj", z.path));
        }
    }
    for c in &lp.hwmon {
        for e in &c.entries {
            if e.value.is_permission_denied() {
                out.push(format!("hwmon/{}/{}", c.dir, e.file));
            }
        }
    }
    for tz in &lp.thermal_zones {
        if tz.temp.is_permission_denied() {
            out.push(format!("thermal/{}/temp", tz.dir));
        }
    }
    for d in &lp.drm_cards {
        if d.gpu_busy_percent.is_permission_denied() {
            out.push(format!("drm/{}/device/gpu_busy_percent", d.card));
        }
    }
    for pg in &lp.platform_gpus {
        if pg.load.is_permission_denied() {
            out.push(format!("platform/{}", pg.path));
        }
    }
}

fn check_daemon_notes(b: &Bundle, out: &mut Vec<Finding>) {
    for (k, v) in &b.metrics.info {
        if let Some(topic) = k.strip_prefix("note.") {
            // Avoid duplicating note.power if already reported in power_missing/rapl_permission_denied.
            if topic == "power" && out.iter().any(|f| f.category == "power") {
                continue;
            }
            out.push(Finding {
                severity: Severity::Info,
                code: "daemon_note",
                category: "daemon",
                summary: format!("Daemon note ({topic}): {v}"),
                detail: format!("INFO key `{k}={v}`"),
                hint: None,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::probe::{HwmonChip, HwmonEntry, NvidiaSmiGpu, NvidiaSmiProbe, PlatformGpu, PowerSupply, PowercapZone, ReadVal, ThermalZone};
    use crate::diag::{DaemonReport, MetricsReport, SampleEntry};

    fn empty_bundle() -> Bundle {
        Bundle {
            daemon: DaemonReport { state: DaemonState::Running, ..Default::default() },
            metrics: MetricsReport {
                source: "daemon".into(),
                info: vec![("os".into(), "linux".into()), ("cores".into(), "8".into())],
                series: vec!["cpu".into(), "mem.used".into()],
                sample: vec![SampleEntry { name: "cpu".into(), value: Some(12.5) }, SampleEntry { name: "mem.used".into(), value: Some(4096.0) }],
                sensors: Vec::new(),
                sample_timestamp: Some(1_800_000_000),
            },
            ..Default::default()
        }
    }

    #[test]
    fn detects_xeon_d_rapl_eacces_and_dram_gap() {
        let mut b = empty_bundle();
        b.helper.summary = "bedside-rapl not found".into();
        b.hardware.linux = Some(LinuxProbe {
            powercap: vec![
                PowercapZone {
                    path: "intel-rapl:0".into(),
                    name: ReadVal::Ok("package-0".into()),
                    energy_uj: ReadVal::PermissionDenied,
                    energy_mode: Some("0400".into()),
                    max_energy_range_uj: ReadVal::Ok("262143328850".into()),
                    max_energy_mode: Some("0444".into()),
                    enabled: Some("1".into()),
                },
                PowercapZone {
                    path: "intel-rapl:0:0".into(),
                    name: ReadVal::Ok("dram".into()),
                    energy_uj: ReadVal::PermissionDenied,
                    energy_mode: Some("0400".into()),
                    max_energy_range_uj: ReadVal::Ok("65712999613".into()),
                    max_energy_mode: Some("0444".into()),
                    enabled: Some("1".into()),
                },
            ],
            ..Default::default()
        });
        let findings = analyze(&b);
        assert!(findings.iter().any(|f| f.code == "rapl_permission_denied"), "{findings:?}");
        assert!(findings.iter().any(|f| f.code == "cpu_temp_missing"), "{findings:?}");
    }

    #[test]
    fn detects_jetson_orin_missing_temp_gpu_power_and_fan() {
        let mut b = empty_bundle();
        b.metrics.info.push(("gpu.g0".into(), "Orin (nvgpu)".into()));
        b.metrics.info.push(("gpu_series.g0".into(), "nvidia,g0.u,,,,".into()));
        b.metrics.series.push("g0.u".into());
        b.metrics.sample.push(SampleEntry { name: "g0.u".into(), value: None });
        b.hardware.linux = Some(LinuxProbe {
            hwmon: vec![
                HwmonChip {
                    dir: "hwmon1".into(),
                    name: ReadVal::Ok("pwm_tach".into()),
                    driver: Some("pwm-fan".into()),
                    entries: vec![HwmonEntry { file: "rpm".into(), label: None, value: ReadVal::Ok("1800".into()) }],
                },
                HwmonChip {
                    dir: "hwmon2".into(),
                    name: ReadVal::Ok("ina3221".into()),
                    driver: Some("ina3221".into()),
                    entries: vec![
                        HwmonEntry { file: "in1_input".into(), label: Some("VDD_GPU_SOC".into()), value: ReadVal::Ok("5000".into()) },
                        HwmonEntry { file: "curr1_input".into(), label: Some("VDD_GPU_SOC".into()), value: ReadVal::Ok("880".into()) },
                    ],
                },
            ],
            thermal_zones: vec![
                ThermalZone { dir: "thermal_zone4".into(), zone_type: ReadVal::Ok("gpu-thermal".into()), temp: ReadVal::Ok("41000".into()) },
                ThermalZone { dir: "thermal_zone6".into(), zone_type: ReadVal::Ok("cpu-thermal".into()), temp: ReadVal::Ok("44000".into()) },
            ],
            platform_gpus: vec![PlatformGpu {
                driver: "nvgpu".into(),
                path: "nvgpu/17000000.ga10b/load".into(),
                mode: Some("0444".into()),
                load: ReadVal::Ok("320".into()),
            }],
            nvidia_smi: Some(NvidiaSmiProbe {
                nvml_lib_found: true,
                smi_available: true,
                error: None,
                gpus: vec![NvidiaSmiGpu {
                    index: "0".into(),
                    name: "Orin (nvgpu)".into(),
                    util_gpu: "[N/A]".into(),
                    temp_gpu: "41".into(),
                    power_draw: "[N/A]".into(),
                    mem_used: "[N/A]".into(),
                    mem_total: "[N/A]".into(),
                    na_fields: vec!["utilization.gpu".into(), "power.draw".into(), "memory.used".into(), "memory.total".into()],
                }],
            }),
            power_supplies: vec![PowerSupply {
                name: "BAT0".into(),
                ps_type: Some("Battery".into()),
                status: Some("Discharging".into()),
                capacity: Some("78".into()),
                power_now: None,
                voltage_now: None,
                current_now: None,
                online: None,
            }],
            ..Default::default()
        });
        let findings = analyze(&b);
        let codes: Vec<&str> = findings.iter().map(|f| f.code).collect();
        assert!(codes.contains(&"cpu_temp_missing"), "{codes:?}");
        assert!(codes.contains(&"gpu_metrics_missing"), "{codes:?}");
        assert!(codes.contains(&"power_missing"), "{codes:?}");
        assert!(codes.contains(&"fans_missing"), "{codes:?}");
        assert!(codes.contains(&"battery_missing"), "{codes:?}");
        let power = findings.iter().find(|f| f.code == "power_missing").unwrap();
        assert!(power.detail.contains("ina3221") && power.detail.contains("VDD_GPU_SOC"), "{}", power.detail);
        let gpu = findings.iter().find(|f| f.code == "gpu_metrics_missing").unwrap();
        assert!(gpu.detail.contains("N/A") && gpu.detail.contains("nvgpu/17000000.ga10b/load"), "{}", gpu.detail);
    }

    #[test]
    fn detects_version_mismatch_without_false_metric_gaps() {
        let b = Bundle {
            target_remote: true,
            daemon: DaemonReport { state: DaemonState::VersionMismatch, error: Some("protocol version 3 (upgrade daemon)".into()), ..Default::default() },
            ..Default::default()
        };
        let findings = analyze(&b);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].code, "daemon_version_mismatch");
        assert_eq!(findings[0].severity, Severity::Error);
    }

    #[test]
    fn detects_undetected_drm_gpu_rapl_dram_and_probe_eacces() {
        let mut b = empty_bundle();
        b.metrics.series.push("t.cpu".into());
        b.metrics.sample.push(SampleEntry { name: "t.cpu".into(), value: Some(52.0) });
        b.metrics.series.push("p.pkg".into());
        b.metrics.sample.push(SampleEntry { name: "p.pkg".into(), value: Some(35.0) });
        b.hardware.linux = Some(LinuxProbe {
            powercap: vec![PowercapZone {
                path: "intel-rapl:0:0".into(),
                name: ReadVal::Ok("dram".into()),
                energy_uj: ReadVal::Ok("12345".into()),
                energy_mode: Some("0444".into()),
                max_energy_range_uj: ReadVal::Ok("999999".into()),
                max_energy_mode: Some("0444".into()),
                enabled: Some("1".into()),
            }],
            drm_cards: vec![crate::diag::probe::DrmCard {
                card: "card0".into(),
                vendor: Some("0x1002".into()),
                device: Some("0x744c".into()),
                driver: Some("amdgpu".into()),
                gpu_busy_percent: ReadVal::PermissionDenied,
                vram_used: None,
                vram_total: None,
            }],
            ..Default::default()
        });
        let findings = analyze(&b);
        let codes: Vec<&str> = findings.iter().map(|f| f.code).collect();
        assert!(codes.contains(&"gpu_undetected"), "{codes:?}");
        assert!(codes.contains(&"rapl_dram_missing"), "{codes:?}");
        assert!(codes.contains(&"probe_permission_denied"), "{codes:?}");
        assert!(!codes.contains(&"cpu_temp_missing"), "{codes:?}");
    }

    #[test]
    fn detects_macos_missing_fans_and_battery() {
        let mut b = empty_bundle();
        b.metrics.series.push("t.cpu".into());
        b.metrics.sample.push(SampleEntry { name: "t.cpu".into(), value: Some(48.0) });
        b.metrics.series.push("p.sys".into());
        b.metrics.sample.push(SampleEntry { name: "p.sys".into(), value: Some(18.0) });
        b.hardware.macos = Some(crate::diag::probe::MacProbe { smc_available: true, smc_fan_count: 2, battery_present: true, ..Default::default() });
        let findings = analyze(&b);
        let codes: Vec<&str> = findings.iter().map(|f| f.code).collect();
        assert!(codes.contains(&"fans_missing"), "{codes:?}");
        assert!(codes.contains(&"battery_missing"), "{codes:?}");
    }
}

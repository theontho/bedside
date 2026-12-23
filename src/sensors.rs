//! Sensor list for the sensors panel: every temperature, fan, voltage,
//! current and power reading the host exposes, grouped, plus battery
//! details. Read on demand (an `n` request) and throttled; a few readings
//! are also stored as series by the collectors (temperatures, fans and
//! battery power; see docs/PROTOCOL.md). The text format is in
//! docs/PROTOCOL.md (`n` / `N`).
// The Linux readers (procfs, hwmon) are compiled everywhere so their
// tests run on any host; the few macOS-only items say so one by one.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

pub use crate::proto::sensors::{write_row, write_text};

/// `s` with tabs and line breaks (the wire format's separators) as spaces.
pub fn field(out: &mut String, s: &str) {
    out.extend(s.chars().map(|ch| if ch == '\t' || ch == '\n' || ch == '\r' { ' ' } else { ch }));
}

/// Human-readable label for a logical CPU in the frequency sensor list
/// (`E-core 0`, `P-core 0`, `S-core 0`, or `CPU 0` when homogeneous), from
/// one tier byte per logical CPU (`tiers` is empty on homogeneous CPUs).
pub fn cpu_freq_label(tiers: &[u8], cpu: usize) -> String {
    match tiers.get(cpu).copied() {
        Some(k @ (b'E' | b'P' | b'S')) => {
            let idx = tiers[..cpu].iter().filter(|&&t| t == k).count();
            format!("{}-core {idx}", k as char)
        }
        _ => format!("CPU {cpu}"),
    }
}

/// The Raspberry Pi firmware's under-voltage alarm: "now" (value 0 in unit
/// `ago`), `age_s`, the seconds since the daemon last saw it, or "no" when
/// it has not seen it since it started. (The firmware's own since-boot bit is no help:
/// the rpi_volt driver clears it at every poll.)
pub fn write_under_voltage(out: &mut String, alarm: bool, age_s: Option<u64>) {
    let g = "power";
    let label = "Under-voltage";
    match (alarm, age_s) {
        (true, _) => write_row(out, g, label, "ago", Some(0.0), None),
        (false, Some(a)) => write_row(out, g, label, "ago", Some(a.max(1) as f64), None),
        (false, None) => write_text(out, g, label, "no"),
    }
}

// ---------------------------------------------------------------- battery

/// Battery details (macOS AppleSmartBattery, Linux power_supply).
#[derive(Clone, Default, Debug)]
pub struct Battery {
    pub pct: Option<f64>,
    /// charging, discharging, full, not charging, on AC
    pub state: &'static str,
    pub cycles: Option<f64>,
    pub design_cycles: Option<f64>,
    /// % of design capacity
    pub health: Option<f64>,
    pub full_mah: Option<f64>,
    pub design_mah: Option<f64>,
    pub full_wh: Option<f64>,
    pub design_wh: Option<f64>,
    /// + charging, - discharging
    pub watts: Option<f64>,
    pub volts: Option<f64>,
    pub amps: Option<f64>,
    pub temp: Option<f64>,
    /// to empty (discharging) or to full (charging)
    pub minutes: Option<f64>,
    pub adapter_w: Option<f64>,
}

impl Battery {
    pub fn write(&self, out: &mut String) {
        let g = "battery";
        write_row(out, g, "Charge", "%", self.pct, Some(100.0));
        if !self.state.is_empty() {
            write_text(out, g, "State", self.state);
        }
        write_row(out, g, "Health", "%", self.health, Some(100.0));
        write_row(out, g, "Cycles", "cycles", self.cycles, self.design_cycles);
        write_row(out, g, "Full charge", "mAh", self.full_mah, self.design_mah);
        write_row(out, g, "Full charge", "Wh", self.full_wh, self.design_wh);
        write_row(out, g, "Power", "W", self.watts, None);
        write_row(out, g, "Voltage", "V", self.volts, None);
        write_row(out, g, "Current", "A", self.amps, None);
        write_row(out, g, "Temperature", "C", self.temp, None);
        write_row(out, g, if self.watts.is_some_and(|w| w > 0.0) { "Time to full" } else { "Time left" }, "min", self.minutes, None);
        write_row(out, g, "Adapter", "W", self.adapter_w, None);
    }
}

/// Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines).
pub fn parse_uevent(text: &str) -> Battery {
    let mut b = Battery::default();
    let mut st = "";
    let mut en_now = None;
    let mut ch_now = None;
    let mut cur = None;
    let mut pw = None;
    for line in text.split('\n') {
        let Some((k, v)) = line.split_once('=') else { continue };
        let Some(k) = k.strip_prefix("POWER_SUPPLY_") else { continue };
        let num = || v.parse::<f64>().ok();
        let div = |d: f64| num().map(|y| y / d);
        match k {
            "STATUS" => st = v,
            "CAPACITY" => b.pct = num(),
            "CYCLE_COUNT" => b.cycles = num(),
            "ENERGY_FULL" => b.full_wh = div(1e6),
            "ENERGY_FULL_DESIGN" => b.design_wh = div(1e6),
            "ENERGY_NOW" => en_now = div(1e6),
            "CHARGE_FULL" => b.full_mah = div(1e3),
            "CHARGE_FULL_DESIGN" => b.design_mah = div(1e3),
            "CHARGE_NOW" => ch_now = div(1e3),
            "POWER_NOW" => pw = div(1e6),
            "CURRENT_NOW" => cur = div(1e6),
            "VOLTAGE_NOW" => b.volts = div(1e6),
            "TEMP" => b.temp = div(10.0),
            _ => {}
        }
    }
    b.state = match st {
        "Charging" => "charging",
        "Discharging" => "discharging",
        "Full" => "full",
        "Not charging" => "not charging",
        _ => "",
    };
    let sign = if b.state == "discharging" { -1.0 } else { 1.0 };
    if pw.is_none()
        && let (Some(a), Some(v)) = (cur, b.volts)
    {
        pw = Some(a * v);
    }
    if let Some(p) = pw {
        b.watts = Some(sign * f64::abs(p));
    }
    if let Some(a) = cur {
        b.amps = Some(sign * f64::abs(a));
    }
    if let (Some(f), Some(d)) = (b.full_wh, b.design_wh)
        && d > 0.0
    {
        b.health = Some(100.0 * f / d);
    } else if let (Some(f), Some(d)) = (b.full_mah, b.design_mah)
        && d > 0.0
    {
        b.health = Some(100.0 * f / d);
    }
    // time left from energy (or charge) and the current draw
    if let Some(w) = b.watts
        && w.abs() > 0.05
    {
        if let Some(e) = en_now {
            let full = b.full_wh.unwrap_or(e);
            b.minutes = Some(60.0 * (if w < 0.0 { e } else { (full - e).max(0.0) }) / w.abs());
        } else if let (Some(q), Some(a)) = (ch_now, b.amps)
            && a.abs() > 0.001
        {
            let full = b.full_mah.unwrap_or(q);
            b.minutes = Some(60.0 * (if a < 0.0 { q } else { (full - q).max(0.0) }) / 1000.0 / a.abs());
        }
    }
    if b.state.is_empty() && b.pct.is_none() {
        return Battery::default();
    }
    b
}

// ---------------------------------------------------------------- Linux hwmon

/// Whether `name` is a Qualcomm Snapdragon per-core/cluster CPU thermal hwmon
/// (e.g. `cpu_0_0_0_thermal`, `cpu-1-3-0-thermal`, `cpu0_0_thermal`,
/// `cpuss0_thermal`, `cpuss-0-thermal`).
pub fn is_qcom_cpu_thermal(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("cpu_").or_else(|| name.strip_prefix("cpu-")) {
        return rest.as_bytes().first().is_some_and(u8::is_ascii_digit);
    }
    if let Some(rest) = name.strip_prefix("cpuss") {
        return rest.as_bytes().first().is_some_and(|b| b.is_ascii_digit() || *b == b'_' || *b == b'-');
    }
    if let Some(rest) = name.strip_prefix("cpu") {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            let tail = &rest[digits..];
            return tail.starts_with('_') || tail.starts_with('-');
        }
    }
    false
}

/// Parse a Qualcomm `cpu_<cluster>_<core>[_<sensor>]_thermal` hwmon name into
/// `(cluster_id, core_id, optional_sensor_idx)`.
pub fn parse_qcom_cpu_core_sensor_idx(name: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = name.strip_prefix("cpu_").or_else(|| name.strip_prefix("cpu-"))?;
    let body = rest.strip_suffix("_thermal").or_else(|| rest.strip_suffix("-thermal")).unwrap_or(rest);
    let mut parts = body.split(['_', '-']);
    let cluster = parts.next()?.parse::<u64>().ok()?;
    let core = parts.next()?.parse::<u64>().ok()?;
    let sensor = match parts.next() {
        Some(s) => {
            let v = s.parse::<u64>().ok()?;
            if parts.next().is_some() {
                return None;
            }
            Some(v)
        }
        None => None,
    };
    Some((cluster, core, sensor))
}

/// Parse a Qualcomm `cpu_<cluster>_<core>[_<sensor>]_thermal` hwmon name into
/// `(cluster_id, core_id)` for mapping onto `/sys/devices/system/cpu/cpuN/topology`.
pub fn parse_qcom_cpu_core_sensor(name: &str) -> Option<(u64, u64)> {
    let (cl, core, _) = parse_qcom_cpu_core_sensor_idx(name)?;
    Some((cl, core))
}

/// Whether `name` is a Qualcomm Snapdragon GPU thermal hwmon
/// (e.g. `gpu_0_0_thermal`, `gpu-3-2-thermal`, `gpuss_0_thermal`, `gpuss-1-thermal`).
pub fn is_qcom_gpu_thermal(name: &str) -> bool {
    if matches!(name, "gpu_thermal" | "gpu-thermal") {
        return true;
    }
    if let Some(rest) = name.strip_prefix("gpu_").or_else(|| name.strip_prefix("gpu-")) {
        return rest.as_bytes().first().is_some_and(u8::is_ascii_digit);
    }
    if let Some(rest) = name.strip_prefix("gpuss") {
        return rest.as_bytes().first().is_some_and(|b| b.is_ascii_digit() || *b == b'_' || *b == b'-');
    }
    false
}

/// Whether `name` is a Qualcomm Hexagon NPU / CDSP thermal hwmon
/// (e.g. `nsphvx_0_thermal`, `nsphmx_0_thermal`, `nsp_0_thermal`, `cdsp_0_thermal`).
pub fn is_qcom_npu_thermal(name: &str) -> bool {
    if name.starts_with("nsphvx") || name.starts_with("nsphmx") {
        return true;
    }
    for prefix in ["nsp_", "nsp-", "cdsp_", "cdsp-"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest.as_bytes().first().is_some_and(u8::is_ascii_digit) || rest == "thermal";
        }
    }
    false
}

/// Group of an hwmon chip by its driver name.
pub fn chip_group(name: &str) -> &'static str {
    let sw = |p: &str| name.starts_with(p);
    match name {
        "k10temp" | "zenpower" | "coretemp" | "cpu_thermal" | "amd_energy" | "zenergy" => return "cpu",
        "amdgpu" | "radeon" | "nouveau" | "i915" | "xe" => return "gpu",
        "nvme" | "drivetemp" => return "drives",
        "spd5118" | "jc42" => return "memory",
        "battery" | "qcom_battmgr_bat" | "qcom-battmgr-bat" => return "battery",
        "gigabyte_wmi" | "dell_smm" | "thinkpad" | "ath12k_hwmon" => return "board",
        _ => {}
    }
    if sw("x86_pkg") || is_qcom_cpu_thermal(name) || sw("cpullc") || sw("cpuillc") {
        return "cpu";
    }
    if is_qcom_gpu_thermal(name) {
        return "gpu";
    }
    if is_qcom_npu_thermal(name) {
        return "npu";
    }
    if sw("qmx_") || sw("qmx-") || sw("aoss_") || sw("aoss-") || sw("video_") || sw("camera_") {
        return "soc";
    }
    if sw("ddr_") || sw("ddr-") {
        return "memory";
    }
    if sw("BAT") {
        return "battery";
    }
    if sw("nct") || sw("it8") || sw("w83") || sw("f71") || sw("asus") || sw("applesmc") || sw("pmh") || sw("pmcx") {
        return "board";
    }
    if sw("iwlwifi") || sw("mt79") || sw("rtw89") || sw("wsa88") {
        return "board";
    }
    "other"
}

/// Strip a trailing `_thermal` or `-thermal` suffix from a thermal-zone hwmon chip name.
fn strip_thermal_suffix(name: &str) -> &str {
    name.strip_suffix("_thermal").or_else(|| name.strip_suffix("-thermal")).unwrap_or(name)
}

/// Parse trailing `_a` or `_a_b` (or `-a` / `-a-b`) numeric indices after `prefix`.
fn parse_one_or_two_nums(body: &str, prefix: &str) -> Option<(u64, Option<u64>)> {
    let rest = body.strip_prefix(prefix)?;
    let rest = rest.strip_prefix(['_', '-']).unwrap_or(rest);
    let mut it = rest.split(['_', '-']);
    let a = it.next()?.parse::<u64>().ok()?;
    let b = match it.next() {
        Some(s) => {
            let v = s.parse::<u64>().ok()?;
            if it.next().is_some() {
                return None;
            }
            Some(v)
        }
        None => None,
    };
    Some((a, b))
}

/// Human-readable iStat-style label for raw Linux thermal-zone / SoC / driver
/// hwmon chips when sysfs provides no descriptive `*_label` file.
/// Returns `None` for standard chips (`k10temp`, `nct*`, `amdgpu`, `nvme`,
/// `ina3221`, etc.) so their existing labels remain unchanged.
pub fn friendly_hwmon_label(
    chip: &str,
    raw_label: Option<&str>,
    kind: Kind,
    n: u32,
    core_labels: &std::collections::HashMap<(u64, u64), String>,
) -> Option<String> {
    // Only rename single-temp / unlabeled thermal-zone or driver sensors.
    if raw_label.is_some_and(|l| !l.is_empty()) || kind != Kind::Temp {
        return None;
    }
    let body = strip_thermal_suffix(chip);

    // 1. Qualcomm per-core CPU thermal sensors: cpu_<cluster>_<core>[_<diode>]_thermal
    if let Some((cl, core, diode)) = parse_qcom_cpu_core_sensor_idx(chip) {
        let base = core_labels.get(&(cl, core)).cloned().unwrap_or_else(|| format!("CPU Core {cl}.{core}"));
        return Some(match diode {
            Some(d) if d > 0 => format!("{base} ({})", d + 1),
            _ => base,
        });
    }
    if let Some((a, b)) = parse_one_or_two_nums(body, "cpuss") {
        return Some(match b {
            Some(b) => format!("CPU Subsystem {a}.{}", b + 1),
            None => format!("CPU Subsystem {}", a + 1),
        });
    }
    if let Some((a, b)) = parse_one_or_two_nums(body, "cpullc") {
        return Some(match b {
            Some(b) => format!("CPU L3 Cache {a}.{}", b + 1),
            None => format!("CPU L3 Cache {}", a + 1),
        });
    }
    if let Some((a, b)) = parse_one_or_two_nums(body, "cpuillc") {
        return Some(match b {
            Some(b) => format!("CPU Cache Link {a}.{}", b + 1),
            None => format!("CPU Cache Link {}", a + 1),
        });
    }

    // 2. Qualcomm GPU thermal zones
    if body == "gpu" && chip != body {
        return Some("GPU".into());
    }
    if let Some((a, b)) = parse_one_or_two_nums(body, "gpu") {
        return Some(match b {
            Some(b) => format!("GPU Core {a}.{}", b + 1),
            None => format!("GPU Core {}", a + 1),
        });
    }
    if let Some((a, b)) = parse_one_or_two_nums(body, "gpuss") {
        return Some(match b {
            Some(b) => format!("GPU Subsystem {a}.{}", b + 1),
            None => format!("GPU Subsystem {}", a + 1),
        });
    }

    // 3. Qualcomm Hexagon NPU (HVX vector / HMX matrix / CDSP)
    if let Some((a, _)) = parse_one_or_two_nums(body, "nsphvx") {
        return Some(format!("NPU Vector {}", a + 1));
    }
    if let Some((a, _)) = parse_one_or_two_nums(body, "nsphmx") {
        return Some(format!("NPU Matrix {}", a + 1));
    }
    if let Some((a, _)) = parse_one_or_two_nums(body, "nsp").or_else(|| parse_one_or_two_nums(body, "cdsp")) {
        return Some(format!("NPU {}", a + 1));
    }

    // 4. Memory, SoC rails, multimedia, and Always-On subsystem
    if let Some((a, b)) = parse_one_or_two_nums(body, "ddr") {
        return Some(match b {
            Some(b) => format!("Memory Channel {a}.{}", b + 1),
            None => format!("Memory Channel {}", a + 1),
        });
    }
    if let Some((a, _)) = parse_one_or_two_nums(body, "aoss") {
        return Some(format!("SoC Always-On {}", a + 1));
    }
    if let Some((a, b)) = parse_one_or_two_nums(body, "qmx") {
        return Some(match b {
            Some(b) => format!("SoC Rail {a}.{}", b + 1),
            None => format!("SoC Rail {}", a + 1),
        });
    }
    if let Some((a, _)) = parse_one_or_two_nums(body, "video") {
        return Some(format!("Video Engine {}", a + 1));
    }
    if let Some((a, _)) = parse_one_or_two_nums(body, "camera") {
        return Some(format!("Camera ISP {}", a + 1));
    }

    // 5. Qualcomm PMICs (pmcx0102_c0_thermal -> Power Controller C0; pmh0110_f0_thermal -> PMIC F0)
    if body.starts_with("pmcx") {
        let id = body.split_once(['_', '-']).map(|(_, s)| s.to_ascii_uppercase());
        return Some(match id {
            Some(s) if !s.is_empty() => format!("Power Controller {s}"),
            _ => "Power Controller".into(),
        });
    }
    if body.starts_with("pmh") {
        let id = body.split_once(['_', '-']).map(|(_, s)| s.to_ascii_uppercase());
        return Some(match id {
            Some(s) if !s.is_empty() => format!("PMIC {s}"),
            _ => "PMIC Main".into(),
        });
    }

    // 6. Common wireless / audio / generic thermal zones
    if chip == "ath12k_hwmon" || chip.starts_with("iwlwifi") || chip.starts_with("mt79") || chip.starts_with("rtw89") {
        return Some(if n > 1 { format!("Wi-Fi {n}") } else { "Wi-Fi".into() });
    }
    if chip.starts_with("wsa88") {
        return Some("Speaker Amp".into());
    }
    if matches!(chip, "cpu_thermal" | "cpu-thermal") {
        return Some("CPU".into());
    }
    if matches!(chip, "soc_thermal" | "soc-thermal") {
        return Some("SoC".into());
    }
    if chip == "acpitz" {
        return Some(if n > 1 { format!("ACPI Thermal {n}") } else { "ACPI Thermal".into() });
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Temp,
    Fan,
    In,
    Curr,
    Power,
}
const KIND_PREFIX: [&str; 5] = ["temp", "fan", "in", "curr", "power"];
const KIND_UNIT: [&str; 5] = ["C", "rpm", "V", "A", "W"];
const KIND_DIV: [f64; 5] = [1000.0, 1.0, 1000.0, 1000.0, 1e6];
const KINDS: [Kind; 5] = [Kind::Temp, Kind::Fan, Kind::In, Kind::Curr, Kind::Power];

/// "temp3_input" -> (temp, 3); also power1_average.
pub fn hwmon_file(name: &str) -> Option<(Kind, u32)> {
    let us = name.find('_')?;
    let suffix = &name[us + 1..];
    if suffix != "input" && suffix != "average" {
        return None;
    }
    for (k, p) in KIND_PREFIX.iter().enumerate() {
        let Some(rest) = name.strip_prefix(p) else { continue };
        let digits = &rest[..us - p.len()];
        if digits.is_empty() {
            continue;
        }
        let Ok(n) = digits.parse::<u32>() else { continue };
        let kind = KINDS[k];
        // power: prefer *_input, *_average only when no input exists (checked by the caller)
        if suffix != "input" && kind != Kind::Power {
            return None;
        }
        return Some((kind, n));
    }
    None
}

/// A plausible reading (absent sensors report 0, -273 or huge values).
pub fn plausible(kind: Kind, v: f64) -> bool {
    match kind {
        Kind::Temp => v > -40.0 && v < 200.0 && v != 0.0,
        Kind::Fan => (0.0..30000.0).contains(&v),
        Kind::In => v > -100.0 && v < 1000.0,
        Kind::Curr => v > -1000.0 && v < 1000.0,
        Kind::Power => (0.0..5000.0).contains(&v),
    }
}

pub struct Item {
    fd: std::fs::File,
    pub kind: Kind,
    pub group: &'static str,
    pub label: String,
    pub max: Option<f64>,
    /// nvme / drivetemp: device commands, every 10 s
    slow: bool,
    pub board: bool,
    /// read periodically by the collector (t.board, fan.N)
    stored: bool,
    pub value: Option<f64>,
}

/// Every hwmon reading (Linux), read on demand at most every 2 s (drive
/// sensors every 10 s).
pub struct Hwmon {
    pub root: String,
    pub items: Vec<Item>,
    // Voltage/current item indices on a single Jetson AGX Orin INA3221.
    orin: Option<[(usize, usize); 3]>,
    // Single-rail I2C INA2xx power monitor (e.g. INA219/INA226/INA260 power1_input).
    ina_power: Option<usize>,
    /// Optional `(cluster_id, core_id) -> "E-core 0" / "P-core 4"` map for
    /// naming Qualcomm per-core thermal zones cleanly.
    core_labels: std::collections::HashMap<(u64, u64), String>,
    pub scan_ns: u64,
    read_ns: u64,
    slow_ns: u64,
}

impl Default for Hwmon {
    fn default() -> Self {
        Hwmon {
            root: "/sys/class/hwmon".into(),
            items: Vec::new(),
            orin: None,
            ina_power: None,
            core_labels: Default::default(),
            scan_ns: 0,
            read_ns: 0,
            slow_ns: 0,
        }
    }
}

/// What the Linux collector takes from an hwmon tree at a rescan: the
/// temperature series (t.NAME) with their input files, in hwmonN order, and
/// the chips it reads otherwise.
#[derive(Default, Debug, PartialEq)]
pub struct TempSources {
    /// (series name, temp1_input path): cpu, nvmeN, sdX
    pub temps: Vec<(String, String)>,
    /// hwmonN directories of Intel coretemp chips (per-core temperatures)
    pub coretemp: Vec<String>,
    /// (chip name, temp1_input path) of Qualcomm per-core/cluster CPU thermal zones
    pub cpu_multi: Vec<(String, String)>,
    /// temp1_input paths of Qualcomm GPU thermal zones
    pub gpu_multi: Vec<String>,
    /// temp1_input paths of Qualcomm Hexagon NPU (HVX/HMX) thermal zones
    pub npu_multi: Vec<String>,
    /// directory of the Raspberry Pi firmware voltage monitor
    pub rpi_volt: Option<String>,
}

/// Cap on hwmon directories scanned: modern ARM SoCs (e.g. Snapdragon X2 Elite)
/// expose >110 thermal/PMIC/driver hwmon entries.
const MAX_HWMON_DIRS: usize = 256;

/// hwmonN entries of `root` in numeric order, so order-dependent names
/// (nvme fallbacks) are stable.
fn hwmon_dirs(root: &str) -> Vec<String> {
    let mut names: Vec<String> = crate::sys::list_dir(root).into_iter().take(MAX_HWMON_DIRS).map(|n| crate::sys::str_prefix(&n, 15).to_string()).collect();
    names.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
    names
}

/// The entries of an hwmon tree with their inode numbers, sorted. It stays
/// the same while no chip is added, removed or re-created (a new sysfs
/// node gets a new inode, even under a reused hwmonN), so a rescan that
/// finds it unchanged can keep every file it has open.
#[cfg(unix)]
pub fn hwmon_sig(root: &str) -> Vec<(String, u64)> {
    use std::os::unix::fs::DirEntryExt;
    let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
    let mut v: Vec<(String, u64)> = rd.filter_map(|e| e.ok()).filter_map(|e| Some((e.file_name().into_string().ok()?, e.ino()))).collect();
    v.sort_unstable();
    v
}

/// Whether an hwmon chip must be skipped before opening or reading any
/// `temp*`/`in*`/`curr*`/`power*`/`fan*` sysfs attribute files.
///
/// - `qcom_battmgr_*` / `qcom-battmgr-*`: mirrors `/sys/class/power_supply/qcom-battmgr-bat`
///   (already read in full by `Battery::write()`).
/// - `ucsi_source_psy_*`: exposes USB-C Rp/PDO port current limits (e.g. 3.00 A
///   even while offline at 0 V) rather than live draw.
/// - `wsa884*` (e.g. `wsa884x`): Qualcomm SoundWire speaker amplifier
///   (`snd_soc_wsa884x` / `wsa884x-codec`). Reading `temp1_input` triggers
///   `wsa884x_hwmon_read` -> `swrm_runtime_resume` (`soundwire_qcom`) ->
///   `rpm_resume`, which can wedge the caller permanently in uninterruptible
///   kernel `D` state across `SIGKILL`.
pub fn is_skipped_hwmon_chip(name: &str) -> bool {
    name.starts_with("qcom_battmgr_") || name.starts_with("qcom-battmgr-") || name.starts_with("ucsi_source_psy_") || name.starts_with("wsa884")
}

/// The temperature sources an hwmon tree (/sys/class/hwmon) offers now.
/// A device that went away is not listed; one that came back under a new
/// hwmonN is listed with its new path.
pub fn temp_sources(root: &str) -> TempSources {
    let mut out = TempSources::default();
    let mut nvme_n = 0;
    let chips: Vec<(String, String)> = hwmon_dirs(root)
        .into_iter()
        .filter_map(|hw| Some((read_trim(&format!("{root}/{hw}/name"))?, hw)))
        .filter(|(name, _)| !is_skipped_hwmon_chip(name))
        .collect();
    let packages = cpu_packages(root, &chips);
    for (name, hw) in chips {
        let base = format!("{root}/{hw}");
        let input = format!("{base}/temp1_input");
        match name.as_str() {
            // ARM SoCs: the thermal zone's hwmon (Raspberry Pi
            // "cpu_thermal", Rockchip "soc_thermal", ...)
            "k10temp" | "zenpower" => out.temps.push((packages[&hw].clone(), input)),
            "cpu_thermal" | "cpu-thermal" | "soc_thermal" | "soc-thermal" | "cpu0_thermal" => out.temps.push(("cpu".into(), input)),
            "rpi_volt" if out.rpi_volt.is_none() => out.rpi_volt = Some(base),
            "coretemp" => {
                out.temps.push((packages[&hw].clone(), input));
                out.coretemp.push(hw);
            }
            "nvme" => {
                let target = std::fs::read_link(format!("{base}/device")).ok();
                let dev = target.as_ref().and_then(|t| t.file_name()).and_then(|s| s.to_str()).unwrap_or("");
                let key = if dev.starts_with("nvme") { dev.to_string() } else { format!("nvme{nvme_n}") };
                nvme_n += 1;
                out.temps.push((key, input));
            }
            "drivetemp" => {
                let Some(disk) = crate::sys::list_dir(format!("{base}/device/block")).into_iter().next() else { continue };
                out.temps.push((disk, input));
            }
            _ if is_qcom_cpu_thermal(&name) => out.cpu_multi.push((name, input)),
            _ if is_qcom_gpu_thermal(&name) => out.gpu_multi.push(input),
            _ if is_qcom_npu_thermal(&name) => out.npu_multi.push(input),
            _ => {}
        }
    }
    out
}

/// The series names of the processor packages' chips: `cpu` for the first
/// of a driver, then `cpu1`, `cpu2`, ... in the order of the devices
/// (coretemp.0, coretemp.1; 0000:00:18.3, 0000:00:19.3), which is the same
/// at every boot, unlike the hwmonN.
fn cpu_packages(root: &str, chips: &[(String, String)]) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for driver in ["k10temp", "zenpower", "coretemp"] {
        let mut of: Vec<(String, &String)> = chips
            .iter()
            .filter(|(name, _)| name == driver)
            .map(|(_, hw)| {
                let link = std::fs::read_link(format!("{root}/{hw}/device")).ok();
                (link.and_then(|t| Some(t.file_name()?.to_string_lossy().into_owned())).unwrap_or_default(), hw)
            })
            .collect();
        of.sort_by(|a, b| (a.0.len(), &a.0).cmp(&(b.0.len(), &b.0)));
        for (i, (_, hw)) in of.into_iter().enumerate() {
            out.insert(hw.clone(), if i == 0 { "cpu".into() } else { format!("cpu{i}") });
        }
    }
    out
}

fn read_trim(path: &str) -> Option<String> {
    let mut s = std::fs::read_to_string(path).ok()?;
    let t = s.trim_end_matches(['\n', ' ']).len();
    s.truncate(t);
    Some(s)
}

const ORIN_RAILS: [&str; 3] = ["ina3221 VDD_GPU_SOC", "ina3221 VDD_CPU_CV", "ina3221 VIN_SYS_5V0"];

pub fn thermal_zone(root: &str, kind: &str) -> Option<String> {
    crate::sys::list_dir(root).into_iter().filter(|d| d.starts_with("thermal_zone")).find_map(|d| {
        let base = format!("{root}/{d}");
        (read_trim(&format!("{base}/type")).as_deref() == Some(kind)).then(|| format!("{base}/temp"))
    })
}

impl Hwmon {
    /// Provide `(cluster_id, core_id) -> human label` (e.g. `"E-core 0"`,
    /// `"P-core 3"`) so Qualcomm per-core thermal zones get friendly names.
    pub fn set_core_labels(&mut self, map: std::collections::HashMap<(u64, u64), String>) {
        self.core_labels = map;
    }

    pub fn scan(&mut self) {
        self.items.clear();
        self.orin = None;
        self.ina_power = None;
        // hwmonN in numeric order, so the list order is stable
        for hw in hwmon_dirs(&self.root) {
            self.scan_chip(&hw);
        }
    }

    fn scan_chip(&mut self, hw: &str) {
        let root = self.root.clone();
        let Some(chip_raw) = read_trim(&format!("{root}/{hw}/name")) else { return };
        if is_skipped_hwmon_chip(&chip_raw) {
            return;
        }
        let mut chip = crate::sys::str_prefix(&chip_raw, 64).to_string();
        let group = chip_group(&chip);
        // a drive's sensors are named after the drive (nvme0, sda)
        if chip == "nvme" {
            if let Ok(t) = std::fs::read_link(format!("{root}/{hw}/device")) {
                let t = t.to_string_lossy().into_owned();
                let base = t.rsplit('/').next().unwrap_or(&t);
                if base.starts_with("nvme") {
                    chip = crate::sys::str_prefix(base, 64).to_string();
                }
            }
        } else if chip == "drivetemp"
            && let Some(disk) = crate::sys::list_dir(format!("{root}/{hw}/device/block")).into_iter().next()
        {
            chip = crate::sys::str_prefix(&disk, 64).to_string();
        }
        let dir = format!("{root}/{hw}");
        // Jetson's tachometer calls its sole fan input "rpm".
        let input = |f: &str| if chip == "pwm_tach" && f == "rpm" { Some((Kind::Fan, 1)) } else { hwmon_file(f) };
        let mut files: Vec<(String, Kind, u32, bool)> = crate::sys::list_dir(&dir)
            .into_iter()
            .filter_map(|f| {
                if f.len() >= 24 {
                    return None;
                }
                let (kind, n) = input(&f)?;
                let is_input = f.ends_with("_input");
                Some((f, kind, n, is_input))
            })
            .take(128)
            .collect();
        files.sort_by(|a, b| (a.1 as u8).cmp(&(b.1 as u8)).then(a.2.cmp(&b.2)).then_with(|| b.3.cmp(&a.3)));
        let mut rails = [(None, None); 3];
        for (fi, &(ref f, kind, n, is_input)) in files.iter().enumerate() {
            // power: skip *_average when *_input of the same sensor exists
            if kind == Kind::Power && !is_input && fi > 0 && files[fi - 1].1 == Kind::Power && files[fi - 1].2 == n {
                continue;
            }
            let Ok(fd) = std::fs::File::open(format!("{dir}/{f}")) else { continue };
            let is_ina2xx = matches!(chip.as_str(), "ina209" | "ina219" | "ina226" | "ina230" | "ina238" | "ina260");
            // a GPU keeps its fans, voltages and currents in its own group
            let igroup: &'static str = match kind {
                Kind::Fan if group != "gpu" => "fans",
                Kind::In if group != "gpu" => "voltage",
                Kind::Curr if group != "gpu" => "current",
                Kind::Power if is_ina2xx => "power",
                _ => group,
            };
            let board = group == "board" && kind == Kind::Temp;
            let pre = KIND_PREFIX[kind as usize];
            let raw_label = read_trim(&format!("{dir}/{pre}{n}_label"));
            let label = if let Some(nice) = friendly_hwmon_label(&chip, raw_label.as_deref(), kind, n, &self.core_labels) {
                nice
            } else {
                match raw_label {
                    Some(l) if !l.is_empty() => format!("{chip} {l}"),
                    Some(_) => chip.clone(),
                    None => format!("{chip} {pre}{n}"),
                }
            };
            let label = crate::sys::str_prefix(&label, 64).to_string();
            let max_name = match kind {
                Kind::Temp => "crit",
                Kind::Fan | Kind::In | Kind::Curr => "max",
                Kind::Power => "cap",
            };
            let max =
                read_trim(&format!("{dir}/{pre}{n}_{max_name}")).and_then(|m| m.parse::<f64>().ok()).filter(|&m| m > 0.0).map(|m| m / KIND_DIV[kind as usize]);
            if is_ina2xx && kind == Kind::Power && n == 1 && self.ina_power.is_none() {
                self.ina_power = Some(self.items.len());
            }
            if chip == "ina3221" && (1..=3).contains(&n) {
                let pair = &mut rails[n as usize - 1];
                match kind {
                    Kind::In => pair.0 = Some(self.items.len()),
                    Kind::Curr => pair.1 = Some(self.items.len()),
                    _ => {}
                }
            }
            self.items.push(Item {
                fd,
                kind,
                group: igroup,
                label,
                max,
                slow: group == "drives",
                board,
                stored: board || (kind == Kind::Fan && igroup == "fans"),
                value: None,
            });
        }
        // Match the three module inputs by label, independent of hwmon numbering.
        // The second monitor's VDDQ_VDD2_1V8AO is already fed by VIN_SYS_5V0.
        if chip == "ina3221" {
            let pair = |name: &str| {
                rails.iter().find_map(|&(v, a)| {
                    let (v, a) = (v?, a?);
                    (self.items[v].label == name).then_some((v, a))
                })
            };
            if let [Some(gpu), Some(cpu), Some(sys)] = ORIN_RAILS.map(pair) {
                self.orin = Some([gpu, cpu, sys]);
            }
        }
    }

    pub fn has_orin_power(&self) -> bool {
        self.orin.is_some()
    }

    pub fn has_ina_power(&self) -> bool {
        self.ina_power.is_some()
    }

    /// Read single-rail INA2xx hardware power monitor (watts).
    pub fn sample_ina_power(&mut self) -> Option<f64> {
        let idx = self.ina_power?;
        read_item(&mut self.items[idx]);
        self.items[idx].value
    }

    /// Read all six inputs each sample. Never report a partial module total.
    pub fn sample_orin(&mut self) -> Option<[f64; 3]> {
        let rails = self.orin?;
        for (v, a) in rails {
            read_item(&mut self.items[v]);
            read_item(&mut self.items[a]);
        }
        let [Some(gpu), Some(cpu), Some(sys)] = self.orin_watts(rails) else { return None };
        Some([gpu, cpu, sys])
    }

    fn orin_watts(&self, rails: [(usize, usize); 3]) -> [Option<f64>; 3] {
        rails.map(|(v, a)| {
            let volts = self.items[v].value?;
            let watts = volts * self.items[a].value?;
            (volts > 0.0 && plausible(Kind::Power, watts)).then_some(watts)
        })
    }

    /// Read every item for the panel (scan first if needed), at most every
    /// 2 s; drive sensors (device commands) at most every 10 s.
    pub fn refresh_all(&mut self, now_ns: u64) {
        if self.scan_ns == 0 {
            self.scan();
            self.scan_ns = now_ns;
        }
        if self.read_ns != 0 && now_ns - self.read_ns < 2_000_000_000 {
            return;
        }
        self.read_ns = now_ns;
        let slow = self.slow_ns == 0 || now_ns - self.slow_ns >= 10_000_000_000;
        if slow {
            self.slow_ns = now_ns;
        }
        for it in &mut self.items {
            if it.slow && !slow && it.value.is_some() {
                continue;
            }
            read_item(it);
        }
    }

    /// Read only the items kept as series (board temperatures, fans).
    pub fn refresh_stored(&mut self) {
        for it in self.items.iter_mut().filter(|i| i.stored) {
            read_item(it);
        }
    }

    pub fn value_at(&self, i: usize) -> Option<f64> {
        self.items.get(i).and_then(|it| it.value)
    }

    pub fn write(&self, out: &mut String) {
        if let Some(rails) = self.orin {
            for (label, w) in ORIN_RAILS.into_iter().zip(self.orin_watts(rails)) {
                write_row(out, "power", label, "W", w, None);
            }
        }
        for it in &self.items {
            write_row(out, it.group, &it.label, KIND_UNIT[it.kind as usize], it.value, it.max);
        }
    }

    /// Hottest motherboard temperature (t.board), from the last refresh.
    pub fn board_max(&self) -> Option<f64> {
        self.items.iter().filter(|it| it.board).filter_map(|it| it.value).fold(None, |m, v| Some(m.map_or(v, |x: f64| x.max(v))))
    }
}

fn read_item(it: &mut Item) {
    let mut b = [0u8; 32];
    it.value = crate::sys::pread_one(&it.fd, &mut b)
        .and_then(|bytes| {
            // Fast path: hwmon sysfs values are almost always signed integers.
            crate::collect::parse::parse_i64_bytes(bytes)
                .map(|x| x as f64)
                .or_else(|| std::str::from_utf8(bytes).ok().and_then(|s| s.trim_matches([' ', '\n']).parse::<f64>().ok()))
        })
        .map(|x| x / KIND_DIV[it.kind as usize])
        .filter(|&v| plausible(it.kind, v));
}

const POWER_SUPPLY: &str = "/sys/class/power_supply";

/// A battery from the bytes of its uevent, if it reports a charge or a state.
pub fn battery_from_uevent(raw: &[u8]) -> Option<Battery> {
    let b = parse_uevent(&String::from_utf8_lossy(raw));
    (b.pct.is_some() || !b.state.is_empty()).then_some(b)
}

/// A power_supply battery's uevent, kept open and re-read with pread into
/// a stack buffer (sysfs regenerates the text on every read at offset 0).
pub struct BatteryFile {
    file: std::fs::File,
}

impl BatteryFile {
    /// The battery now, None when the read fails (battery gone) or it
    /// reports neither a charge nor a state.
    pub fn read(&self) -> Option<Battery> {
        let mut buf = [0u8; 4096];
        battery_from_uevent(crate::sys::pread_one(&self.file, &mut buf)?)
    }

    /// Open the uevent of power_supply `name` under `root`.
    pub fn open_at(root: &str, name: &str) -> Option<BatteryFile> {
        let file = std::fs::File::open(format!("{root}/{name}/uevent")).ok()?;
        Some(BatteryFile { file })
    }

    /// The first system power_supply of type Battery under `root` that reports a
    /// charge or a state, opened, with its reading. Skips peripheral batteries
    /// (`scope == "Device"`, e.g. Bluetooth headsets, mice, keyboards) so they
    /// never override the host's main battery.
    pub fn find_at(root: &str) -> Option<(BatteryFile, Battery)> {
        let mut names = crate::sys::list_dir(root);
        names.sort_unstable();
        names.into_iter().find_map(|name| {
            if read_trim(&format!("{root}/{name}/type"))? != "Battery" {
                return None;
            }
            if read_trim(&format!("{root}/{name}/scope")).as_deref() == Some("Device") {
                return None;
            }
            let f = BatteryFile::open_at(root, &name)?;
            let b = f.read()?;
            Some((f, b))
        })
    }

    /// Linux batteries (/sys/class/power_supply).
    pub fn find() -> Option<(BatteryFile, Battery)> {
        Self::find_at(POWER_SUPPLY)
    }
}

// ---------------------------------------------------------------- macOS SMC keys

/// Hardware family used to pick platform-specific SMC sensor names and
/// deduplicate M1-family `(raw, calibrated, peak)` thermal triplets.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmcChip {
    M1,
    M5,
    M6,
    AppleOther,
    Intel,
}

impl SmcChip {
    /// Classify a macOS CPU brand string (`"Apple M1 Pro"`, `"Apple M6"`, `"Intel(R)..."`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn from_cpu(cpu_name: &str) -> Self {
        let is_gen = |prefix: &str| cpu_name.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
        if is_gen("Apple M1") {
            Self::M1
        } else if is_gen("Apple M5") {
            Self::M5
        } else if is_gen("Apple M6") {
            Self::M6
        } else if cpu_name.starts_with("Apple ") {
            Self::AppleOther
        } else {
            Self::Intel
        }
    }
}

/// Three-tier human-friendly naming for macOS SMC keys:
/// 1. [`SmcLabel::Exact`]: unique well-known sensor (e.g. `"CPU Die"`, `"Neural Engine"`, `"System Total"`).
/// 2. [`SmcLabel::Family`]: multi-sensor family auto-numbered 1..N when more than one exists
///    in the same group (e.g. `"Efficiency Core 1"`, `"GPU Core 4"`, `"Power Manager 2"`).
/// 3. [`SmcLabel::Raw`]: fallback to the raw 4-character SMC key for unknown/future sensors.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmcLabel {
    Exact(&'static str),
    Family(&'static str),
    Raw,
}

impl SmcLabel {
    #[cfg(test)]
    fn as_str(self) -> &'static str {
        match self {
            SmcLabel::Exact(s) | SmcLabel::Family(s) => s,
            SmcLabel::Raw => "",
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn base62_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'Z' => Some(10 + (b - b'A')),
        b'a'..=b'z' => Some(36 + (b - b'a')),
        _ => None,
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn base62_char(v: u8) -> Option<u8> {
    match v {
        0..=9 => Some(b'0' + v),
        10..=35 => Some(b'A' + (v - 10)),
        36..=61 => Some(b'a' + (v - 36)),
        _ => None,
    }
}

/// On M1-family SoCs (M1 / Pro / Max / Ultra), Apple's SMC exposes each
/// physical on-die thermal diode as a stride-4 triplet in base-62:
/// `+0` uncalibrated raw, `+1` calibrated (the reading iStat Menus displays),
/// and `+2` unfiltered peak. Returns `Some(calibrated_sibling)` when `key` is
/// a `+0` or `+2` shadow member so callers can drop duplicates when the `+1`
/// calibrated sibling is present.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn m1_triplet_calibrated_sibling(key: &[u8; 4]) -> Option<[u8; 4]> {
    if key[0] != b'T' || !matches!(key[1], b'p' | b'e' | b'g' | b'h' | b'd' | b'm' | b's') || !key[2].is_ascii_digit() {
        return None;
    }
    let idx = base62_val(key[3])?;
    let rem = idx % 4;
    if rem != 0 && rem != 2 {
        return None;
    }
    let cal_ch = base62_char(idx - rem + 1)?;
    Some([key[0], key[1], key[2], cal_ch])
}

/// Group and three-tier display label of a generic Apple Silicon SMC key.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn smc_describe(key: &[u8]) -> Option<(&'static str, SmcLabel)> {
    smc_describe_for(key, SmcChip::AppleOther)
}

/// Group and three-tier display label of an SMC key for `chip`.
/// Returns `None` for non-sensor keys and static calibration/limit registers
/// (`TR0Z` factory `PMU tcal`, `PHPB`/`PHPV`/`PZT0` static power caps).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn smc_describe_for(key: &[u8], chip: SmcChip) -> Option<(&'static str, SmcLabel)> {
    use SmcLabel::{Exact, Family, Raw};
    if key.len() != 4 {
        return None;
    }
    // Static calibration constants, power-limit caps, and M1 uncalibrated `Ta0<digit>`
    // ADC channels (`Ta00..06` read 0–10.9 C at room temp), not live sensors.
    if matches!(key, b"TR0Z" | b"PHPB" | b"PHPV" | b"PZT0") {
        return None;
    }
    if chip == SmcChip::M1 && key[0] == b'T' && key[1] == b'a' && key[2] == b'0' && key[3].is_ascii_digit() {
        return None;
    }
    let apple = chip != SmcChip::Intel;
    let k1 = key[1];
    match key[0] {
        b'T' => {
            if let Some(exact) = match key {
                b"TCMb" => Some(("cpu", Exact("CPU Average"))),
                b"TCMz" => Some(("cpu", Exact("CPU Die Peak"))),
                b"TVDC" => Some(("cpu", Exact("CPU Die"))),
                b"TVDE" => Some(("cpu", Exact("Efficiency Cluster"))),
                b"TVDP" => Some(("cpu", Exact("Performance Cluster"))),
                b"TVV0" => Some(("cpu", Exact("CPU VRM Peak"))),
                b"TVDG" => Some(("gpu", Exact("GPU Die"))),
                b"TVDA" => Some(("soc", Exact("Neural Engine"))),
                b"TVD0" => Some(("soc", Exact("Chip Peak"))),
                b"TVS0" => Some(("soc", Exact("SoC Average"))),
                b"TVSx" => Some(("soc", Exact("SoC Virtual Peak"))),
                b"TSCB" => Some(("soc", Exact("SoC Main"))),
                b"TSCD" => Some(("soc", Exact("SoC Die"))),
                b"TCDX" => Some(("soc", Exact("VRM Peak"))),
                b"TH0a" => Some(("drives", Exact("SSD NAND A"))),
                b"TH0b" => Some(("drives", Exact("SSD NAND B"))),
                b"TH0x" => Some(("drives", Exact("SSD NAND Peak"))),
                b"THSP" => Some(("drives", Exact("SSD Proximity"))),
                b"TVNS" => Some(("drives", Exact("SSD NAND Average"))),
                b"TAOL" => Some(("other", Exact("Ambient"))),
                b"TVA0" => Some(("other", Exact("Ambient Virtual"))),
                b"Ts0P" => Some(("other", Exact("Palm Rest Left"))),
                b"Ts1P" => Some(("other", Exact("Palm Rest Right"))),
                b"TaLP" => Some(("other", Exact("Airflow Left"))),
                b"TaRF" => Some(("other", Exact("Airflow Right"))),
                b"TaLW" => Some(("other", Exact("Airflow Left Wall"))),
                b"TaRW" => Some(("other", Exact("Airflow Right Wall"))),
                b"TaLT" => Some(("other", Exact("Thunderbolt Left Proximity"))),
                b"TaRT" => Some(("other", Exact("Thunderbolt Right Proximity"))),
                b"TaFL" => Some(("other", Exact("Airflow Front Left"))),
                b"TaFR" => Some(("other", Exact("Airflow Front Right"))),
                b"TaRL" => Some(("other", Exact("Airflow Rear Left"))),
                b"TaRR" => Some(("other", Exact("Airflow Rear Right"))),
                b"TaTP" => Some(("other", Exact("Logic Board Top"))),
                b"TDVx" => Some(("other", Exact("Display Peak"))),
                b"TDBP" => Some(("other", Exact("Display Backlight Proximity"))),
                b"TDEL" => Some(("other", Exact("Display Edge Left"))),
                b"TDER" => Some(("other", Exact("Display Edge Right"))),
                b"TDeL" => Some(("other", Exact("Enclosure Left"))),
                b"TDeR" => Some(("other", Exact("Enclosure Right"))),
                b"TDTC" => Some(("other", Exact("Display TCON"))),
                b"TDTP" => Some(("other", Exact("Display Top Proximity"))),
                b"TCHP" => Some(("other", Exact("Charger Proximity"))),
                b"TS0P" => Some(("other", Exact("Logic Board Proximity"))),
                b"TPDX" => Some(("other", Exact("Power Manager Peak"))),
                b"TRDX" => Some(("other", Exact("Aux Power Manager Peak"))),
                b"TPMP" => Some(("other", Exact("Power Manager Package"))),
                b"TPSD" => Some(("other", Exact("Power Supply"))),
                b"TPSP" => Some(("other", Exact("Power Supply Proximity"))),
                b"TPVD" => Some(("other", Exact("Power Delivery Diode"))),
                b"TMVR" => Some(("other", Exact("Main Voltage Regulator"))),
                b"TIED" => Some(("other", Exact("I/O Controller"))),
                b"TUVS" => Some(("other", Exact("USB-C Controller"))),
                b"TW0P" => Some(("other", Exact("Wi-Fi"))),
                b"TT0P" => Some(("other", Exact("Thunderbolt"))),
                b"TTLD" => Some(("other", Exact("Thunderbolt Left"))),
                b"TTRD" => Some(("other", Exact("Thunderbolt Right"))),
                _ => None,
            } {
                return Some(exact);
            }
            if &key[1..3] == b"VN" {
                return Some(("drives", Family("SSD NAND")));
            }
            if &key[1..3] == b"VS" && key[3].is_ascii_digit() {
                return Some(("soc", Family("SoC Virtual")));
            }
            if &key[1..3] == b"PD" {
                return Some(("other", Family("Power Manager")));
            }
            if &key[1..3] == b"RD" {
                return Some(("other", Family("Aux Power Manager")));
            }
            if key[1] == b'R' && key[2].is_ascii_digit() && key[3] == b'd' {
                return Some(("other", Family("PMU Die")));
            }
            if &key[1..3] == b"fC" {
                return Some(("other", Family("Fan Intake")));
            }
            if key[1] == b'D' && key[2].is_ascii_digit() && key[3].is_ascii_digit() {
                return Some(("other", Family("Display Zone")));
            }
            if matches!(key, b"TSVR" | b"TSWR" | b"TSXR") {
                return Some(("other", Family("SoC Voltage Regulator")));
            }
            // M1/Apple Silicon 3-cluster VRM phase thermal probes (`TC10..13`, `TC20..23`, `TC30..33`)
            if apple && key[1] == b'C' && key[3].is_ascii_digit() {
                match key[2] {
                    b'1' => return Some(("cpu", Family("CPU VRM"))),
                    b'2' => return Some(("gpu", Family("GPU VRM"))),
                    b'3' => return Some(("soc", Family("SoC VRM"))),
                    _ => {}
                }
            }
            // Chip-specific CPU core / die key layouts
            if k1 == b'p' {
                let fam = match chip {
                    SmcChip::M1 => match M1_CORE_KEYS.iter().find(|(k, _)| k[..] == *key).map(|&(_, l)| l) {
                        Some("E-core") => "Efficiency Core",
                        Some("P-core") => "Performance Core",
                        _ => "CPU Core",
                    },
                    SmcChip::M5 if matches!(key, b"Tp00" | b"Tp04" | b"Tp08" | b"Tp0C" | b"Tp0G" | b"Tp0K") => "Super Core",
                    SmcChip::M6 if matches!(key, b"Tp07" | b"Tp09" | b"Tp0g" | b"Tp0j") => "Super Core",
                    _ => "Performance Core",
                };
                return Some(("cpu", Family(fam)));
            }
            if k1 == b'e' {
                return Some(if chip == SmcChip::M1 { ("cpu", Family("CPU Cluster")) } else { ("cpu", Family("Efficiency Core")) });
            }
            Some(match k1 {
                b'C' => ("cpu", Family("CPU Sensor")),
                b'g' => ("gpu", Family("GPU Core")),
                // On Apple Silicon, uppercase `TG*` (`TG0B`, `TG0C`, `TG0H`, `TG0V`, `TG1B`, `TG2B`)
                // are battery gas-gauge sensors, whereas Intel uses `TG*` for discrete GPU diodes.
                b'G' if apple => ("battery", Family("Battery Gas Gauge")),
                b'G' => match key {
                    b"TG0D" => ("gpu", Exact("GPU Diode")),
                    b"TG0H" => ("gpu", Exact("GPU Heatsink")),
                    b"TG0P" => ("gpu", Exact("GPU Proximity")),
                    b"TGDD" => ("gpu", Exact("AMD Radeon GPU")),
                    _ => ("gpu", Family("GPU Core")),
                },
                b'h' if apple => ("soc", Family("SoC Heatsink")),
                b'h' => ("other", Family("Heatpipe")),
                b'd' if apple => ("soc", Family("SoC Die")),
                b'm' => ("memory", Family("Memory")),
                b's' | b'S' => ("soc", Family("SoC Sensor")),
                b'B' => ("battery", Family("Battery")),
                b'H' => ("drives", Family("SSD")),
                b'N' => ("drives", Family("SSD NAND")),
                b'T' => ("other", Family("Thunderbolt")),
                b'a' if key[2].is_ascii_digit() => ("soc", Family("SoC Sensor")),
                b'a' => ("other", Family("Airflow")),
                b'W' => ("other", Family("Wi-Fi")),
                _ => ("other", Raw),
            })
        }
        b'P' => Some(("power", smc_power_label(key))),
        b'V' => Some(("voltage", smc_voltage_label(key))),
        b'I' => Some(("current", smc_current_label(key))),
        _ => None,
    }
}

/// The CPU core sensors of the M1 family (M1, Pro, Max, Ultra), as iStat
/// Menus reads them (its "CPU Performance/Efficiency Core" sensors, whose
/// average is its CPU temperature). Their other `Tp` keys run 10-15 C
/// hotter and are not cores.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const M1_CORE_KEYS: [(&[u8; 4], &str); 10] = [
    (b"Tp01", "P-core"),
    (b"Tp05", "P-core"),
    (b"Tp0D", "P-core"),
    (b"Tp0H", "P-core"),
    (b"Tp0L", "P-core"),
    (b"Tp0P", "P-core"),
    (b"Tp0X", "P-core"),
    (b"Tp0b", "P-core"),
    (b"Tp09", "E-core"),
    (b"Tp0T", "E-core"),
];

/// Apple M6 (T8152, 6E + 2S + 4P) per-core SMC temperature keys, matching
/// the `temp-sensor` hardware map (`dom=0x03` EACC 6 diodes, `dom=0x04 sub=0`
/// Everest Super-core primary hotspot pairs, `dom=0x04 sub=2` Sawtooth-M
/// Performance-core 4 diodes). M6 omits IOHID MTR core sensors, so the macOS
/// collector reads these SMC keys directly for per-core `t.c.0..11`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const M6_E_CORE_KEYS: [&[u8; 4]; 6] = [b"Te07", b"Te08", b"Te09", b"Te0e", b"Te0h", b"Te0i"];

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const M6_S_CORE_KEY_GROUPS: [&[&[u8; 4]]; 2] = [&[b"Tp07", b"Tp09"], &[b"Tp0g", b"Tp0j"]];

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const M6_P_CORE_KEYS: [&[u8; 4]; 4] = [b"Tp0E", b"Tp0G", b"Tp0I", b"Tp0L"];

/// An M1-family chip, by its brand string ("Apple M1 Pro").
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn is_m1_family(cpu_name: &str) -> bool {
    SmcChip::from_cpu(cpu_name) == SmcChip::M1
}

/// Format final human-readable sensor labels for a list of `(group, SmcLabel, raw_key)`
/// entries: Tier 1 exact names stay clean, Tier 2 families are numbered 1..N when
/// multiple sensors share a `(group, family)`, and Tier 3 falls back to the raw key.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn format_smc_labels(entries: &[(&'static str, SmcLabel, [u8; 4])]) -> Vec<String> {
    use std::collections::HashMap;
    let mut totals: HashMap<(&'static str, &'static str), usize> = HashMap::new();
    for &(group, label, _) in entries {
        if let SmcLabel::Exact(s) | SmcLabel::Family(s) = label {
            *totals.entry((group, s)).or_insert(0) += 1;
        }
    }
    let mut seen: HashMap<(&'static str, &'static str), usize> = HashMap::new();
    entries
        .iter()
        .map(|&(group, label, kb)| match label {
            SmcLabel::Exact(s) | SmcLabel::Family(s) => {
                let total = totals.get(&(group, s)).copied().unwrap_or(1);
                if total <= 1 {
                    s.to_string()
                } else {
                    let n = seen.entry((group, s)).or_insert(0);
                    *n += 1;
                    format!("{s} {n}")
                }
            }
            SmcLabel::Raw => String::from_utf8_lossy(&kb).into_owned(),
        })
        .collect()
}

/// Common PMU buck / LDO / switch / battery rail naming for `P*`, `V*`, and `I*` SMC keys.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn smc_pmu_rail_label(key: &[u8]) -> SmcLabel {
    if key[1] == b'b' && key[3] == b'f' {
        return SmcLabel::Family("Battery Rail");
    }
    match (key[1], key[3]) {
        (b'P', b'b') => SmcLabel::Family("Power Manager Buck"),
        (b'P', b'l') => SmcLabel::Family("Power Manager LDO"),
        (b'P', b's') => SmcLabel::Family("Power Manager Switch"),
        (b'R', b'b') => SmcLabel::Family("Aux Power Rail"),
        (b'R', b'l') => SmcLabel::Family("Aux Power LDO"),
        (b'R', b's') => SmcLabel::Family("Aux Power Switch"),
        _ => SmcLabel::Raw,
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn smc_power_label(key: &[u8]) -> SmcLabel {
    const NAMES: [(&[u8], &str); 27] = [
        (b"PSTR", "System Total"),
        (b"PDTR", "DC Input"),
        (b"PD0R", "DC Input Rail"),
        (b"PPBR", "Battery"),
        (b"PDBR", "Display Backlight"),
        (b"PBwo", "Display Backlight"),
        (b"PBLR", "Display Backlight"),
        (b"PHPC", "Chip Package"),
        (b"PHPS", "SoC Package"),
        (b"PPSM", "Chip Package Avg"),
        (b"PHPM", "Platform Baseline"),
        (b"PPMR", "SoC Main Rail"),
        (b"PPMC", "PMU Main Rail"),
        (b"PPSC", "PMU Aux Rail"),
        (b"PPSR", "SSD Rail"),
        (b"PSVC", "SoC 3.8V Bus"),
        (b"PSVR", "SoC Voltage Regulator"),
        (b"PO5R", "5V Rail"),
        (b"P5SR", "5V System Rail"),
        (b"PMVC", "Main 3.8V Bus"),
        (b"PMVR", "Main Voltage Regulator"),
        (b"PN00", "NAND Storage"),
        (b"PUTC", "USB-C Ports"),
        (b"PUFC", "USB-C Front"),
        (b"PURC", "USB-C Rear"),
        (b"PU1R", "Thunderbolt Left"),
        (b"PU2R", "Thunderbolt Right"),
    ];
    if let Some((_, name)) = NAMES.iter().find(|n| n.0 == key) {
        return SmcLabel::Exact(name);
    }
    if key[1] == b'Z' {
        return SmcLabel::Family("Power Zone");
    }
    smc_pmu_rail_label(key)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn smc_voltage_label(key: &[u8]) -> SmcLabel {
    const NAMES: [(&[u8], &str); 8] = [
        (b"VD0R", "DC Input"),
        (b"VDMA", "Main Bus A"),
        (b"VDMM", "Main Bus M"),
        (b"VMVC", "Main 3.8V Bus"),
        (b"VSPC", "SoC 3.8V Rail"),
        (b"VSVR", "SoC Voltage Regulator"),
        (b"VP0R", "Battery Bus"),
        (b"VRTC", "Clock Battery (RTC)"),
    ];
    if let Some((_, name)) = NAMES.iter().find(|n| n.0 == key) {
        return SmcLabel::Exact(name);
    }
    if key[1] == b'C' && key[3].is_ascii_digit() {
        match key[2] {
            b'1' => return SmcLabel::Family("CPU Core Rail"),
            b'2' => return SmcLabel::Family("GPU Rail"),
            b'3' => return SmcLabel::Family("SoC Rail"),
            _ => {}
        }
    }
    smc_pmu_rail_label(key)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn smc_current_label(key: &[u8]) -> SmcLabel {
    const NAMES: [(&[u8], &str); 17] = [
        (b"ID0R", "DC Input"),
        (b"IDBR", "Display Backlight"),
        (b"IPBR", "Battery"),
        (b"IMVC", "Main 3.8V Bus"),
        (b"IMVR", "Main Voltage Regulator"),
        (b"IO5R", "5V Rail"),
        (b"I5SR", "5V System Rail"),
        (b"IPMR", "SoC Main Rail"),
        (b"IPMC", "PMU Main Rail"),
        (b"IPSC", "PMU Aux Rail"),
        (b"IPSR", "SSD Rail"),
        (b"ISVC", "SoC 3.8V Bus"),
        (b"ISVR", "SoC Voltage Regulator"),
        (b"IUFC", "USB-C Front"),
        (b"IURC", "USB-C Rear"),
        (b"IU1R", "Thunderbolt Left"),
        (b"IU2R", "Thunderbolt Right"),
    ];
    if let Some((_, name)) = NAMES.iter().find(|n| n.0 == key) {
        return SmcLabel::Exact(name);
    }
    smc_pmu_rail_label(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_voltage_row_says_no_now_or_when() {
        let mut b = String::from("t=1\n\n");
        write_under_voltage(&mut b, false, None);
        write_under_voltage(&mut b, true, Some(0));
        write_under_voltage(&mut b, false, Some(720));
        // seen in this very second but already clear: not "now"
        write_under_voltage(&mut b, false, Some(0));
        assert_eq!(&b[5..], "power\tUnder-voltage\t\tno\npower\tUnder-voltage\tago\t0\npower\tUnder-voltage\tago\t720\npower\tUnder-voltage\tago\t1\n");
        let rows = crate::proto::sensors::parse(b.as_bytes()).unwrap().readings;
        assert_eq!((rows[0].number(), rows[0].text()), (None, Some("no")));
        assert_eq!((rows[1].unit.name(), rows[1].number()), ("ago", Some(0.0)));
        assert_eq!(rows[2].number(), Some(720.0));
    }

    #[test]
    fn hwmon_file_names_and_chip_groups() {
        assert_eq!(hwmon_file("temp3_input"), Some((Kind::Temp, 3)));
        assert_eq!(hwmon_file("power1_average").map(|x| x.0), Some(Kind::Power));
        assert!(hwmon_file("temp1_label").is_none());
        assert!(hwmon_file("fan1_average").is_none());
        assert!(hwmon_file("in_input").is_none());
        assert!(hwmon_file("uevent").is_none());
        assert_eq!(chip_group("k10temp"), "cpu");
        assert_eq!(chip_group("nct6798"), "board");
        assert_eq!(chip_group("gigabyte_wmi"), "board");
        assert_eq!(chip_group("nvme"), "drives");
        assert_eq!(chip_group("amdgpu"), "gpu");
        assert_eq!(chip_group("iwlwifi_1"), "board");
        assert_eq!(chip_group("acpitz"), "other");
        // Qualcomm Snapdragon thermal/PMIC/driver hwmon names
        assert_eq!(chip_group("cpu_0_0_0_thermal"), "cpu");
        assert_eq!(chip_group("cpuss0_thermal"), "cpu");
        assert_eq!(chip_group("cpullc0_thermal"), "cpu");
        assert_eq!(chip_group("gpu_3_2_thermal"), "gpu");
        assert_eq!(chip_group("gpuss_0_thermal"), "gpu");
        assert_eq!(chip_group("nsphvx_0_thermal"), "npu");
        assert_eq!(chip_group("nsphmx_2_thermal"), "npu");
        assert_eq!(chip_group("qmx_1_2_thermal"), "soc");
        assert_eq!(chip_group("aoss_0_thermal"), "soc");
        assert_eq!(chip_group("ddr_0_thermal"), "memory");
        assert_eq!(chip_group("qcom_battmgr_bat"), "battery");
        assert_eq!(chip_group("ath12k_hwmon"), "board");
        assert_eq!(chip_group("pmh0101_a_tz"), "board");
        assert!(is_qcom_npu_thermal("nsphvx_0_thermal") && is_qcom_npu_thermal("nsphmx_3_thermal") && is_qcom_npu_thermal("cdsp_0_thermal"));
        assert!(!is_qcom_npu_thermal("nsp_foo"));
        assert!(is_qcom_cpu_thermal("cpu_2_5_1_thermal") && is_qcom_cpu_thermal("cpu-0-1-thermal") && is_qcom_cpu_thermal("cpuss_0_thermal"));
        assert!(!is_qcom_cpu_thermal("cpu_thermal") && !is_qcom_cpu_thermal("cpullc0_thermal"));
        assert_eq!(parse_qcom_cpu_core_sensor("cpu_2_5_1_thermal"), Some((2, 5)));
        assert_eq!(parse_qcom_cpu_core_sensor("cpu-1-3-thermal"), Some((1, 3)));
        assert_eq!(parse_qcom_cpu_core_sensor("cpuss0_thermal"), None);
        assert!(is_qcom_gpu_thermal("gpu_0_0_thermal") && is_qcom_gpu_thermal("gpuss_1_thermal") && is_qcom_gpu_thermal("gpu_thermal"));
        assert!(!is_qcom_gpu_thermal("gpu_foo"));
        assert!(!plausible(Kind::Temp, 0.0) && plausible(Kind::Temp, 45.0) && !plausible(Kind::Temp, -273.0));
    }

    #[cfg(unix)]
    #[test]
    fn temp_sources_scans_past_64_hwmon_entries_and_collects_qcom_zones() {
        let root = crate::store::TmpDir::new("qcom-hwmon");
        let put = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        for i in 0..80 {
            put(&format!("hwmon{i}/name"), "pmh0101_tz\n");
            put(&format!("hwmon{i}/temp1_input"), "31000\n");
        }
        put("hwmon81/name", "cpu_0_0_0_thermal\n");
        put("hwmon81/temp1_input", "34000\n");
        put("hwmon82/name", "cpu_1_2_1_thermal\n");
        put("hwmon82/temp1_input", "36000\n");
        put("hwmon95/name", "gpu_0_0_thermal\n");
        put("hwmon95/temp1_input", "29000\n");
        put("hwmon96/name", "gpuss_0_thermal\n");
        put("hwmon96/temp1_input", "30000\n");
        put("hwmon97/name", "nsphvx_0_thermal\n");
        put("hwmon97/temp1_input", "31000\n");
        put("hwmon103/name", "nvme\n");
        put("hwmon103/temp1_input", "33000\n");
        put("hwmon104/name", "qcom_battmgr_bat\n");
        put("hwmon104/temp1_input", "29000\n");
        put("hwmon108/name", "ucsi_source_psy_pmic_glink.ucsi.01\n");
        put("hwmon108/curr1_input", "3000\n");
        put("hwmon110/name", "wsa884x\n");
        put("hwmon110/temp1_input", "42000\n");
        put("hwmon111/name", "wsa884x\n");
        put("hwmon111/temp1_input", "43000\n");
        put("hwmon112/name", "ath12k_hwmon\n");
        put("hwmon112/temp1_input", "35000\n");
        put("dev/nvme0/x", "");
        std::os::unix::fs::symlink(root.0.join("dev/nvme0"), root.0.join("hwmon103/device")).unwrap();

        let r = root.0.to_string_lossy().into_owned();
        let found = temp_sources(&r);
        assert_eq!(found.temps, vec![("nvme0".into(), format!("{r}/hwmon103/temp1_input"))]);
        assert_eq!(found.cpu_multi.len(), 2);
        assert_eq!(found.cpu_multi[0].0, "cpu_0_0_0_thermal");
        assert_eq!(found.cpu_multi[1].0, "cpu_1_2_1_thermal");
        assert_eq!(found.gpu_multi, vec![format!("{r}/hwmon95/temp1_input"), format!("{r}/hwmon96/temp1_input")]);
        assert_eq!(found.npu_multi, vec![format!("{r}/hwmon97/temp1_input")]);
        let mut hw = Hwmon { root: r, ..Default::default() };
        hw.scan();
        assert!(hw.items.iter().any(|i| i.group == "npu"));
        assert!(hw.items.iter().any(|i| i.label == "Wi-Fi"));
        assert!(
            !hw.items
                .iter()
                .any(|i| i.label.contains("qcom_battmgr_bat") || i.label.contains("ucsi_source_psy") || i.label.contains("wsa884") || i.label == "Speaker Amp")
        );
    }

    #[test]
    fn skipped_hwmon_chips_exclude_wsa884_and_keep_normal_devices() {
        for skipped in ["wsa884x", "wsa8840", "wsa8845", "wsa884x_0", "qcom_battmgr_bat", "qcom-battmgr-bat", "ucsi_source_psy_pmic_glink.ucsi.01"] {
            assert!(is_skipped_hwmon_chip(skipped), "should skip {skipped}");
        }
        for kept in [
            "coretemp", "k10temp", "zenpower", "amdgpu", "nvme", "drivetemp", "ath12k_hwmon", "cpu_0_0_0_thermal", "gpu_0_0_thermal", "nsphvx_0_thermal",
            "qcom_tsens", "qcom_spmi_temp_alarm", "nct6798",
        ] {
            assert!(!is_skipped_hwmon_chip(kept), "should keep {kept}");
        }

        let root = crate::store::TmpDir::new("wsa884x-skip");
        let put = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        put("hwmon0/name", "coretemp\n");
        put("hwmon0/temp1_input", "51000\n");
        put("hwmon1/name", "k10temp\n");
        put("hwmon1/temp1_input", "52000\n");
        put("hwmon2/name", "amdgpu\n");
        put("hwmon2/temp1_input", "47000\n");
        put("hwmon3/name", "nvme\n");
        put("hwmon3/temp1_input", "38000\n");
        put("hwmon4/name", "qcom_tsens\n");
        put("hwmon4/temp1_input", "40000\n");
        put("hwmon5/name", "wsa884x\n");
        put("hwmon5/temp1_input", "88000\n");
        put("hwmon5/in0_input", "5000\n");
        put("hwmon5/curr1_input", "500\n");
        put("hwmon5/power1_input", "2500000\n");
        put("hwmon5/fan1_input", "1200\n");
        put("hwmon6/name", "wsa8845\n");
        put("hwmon6/temp1_input", "89000\n");

        let r = root.0.to_string_lossy().into_owned();
        let mut hw = Hwmon { root: r, ..Default::default() };
        hw.scan();
        hw.refresh_all(10_000_000_000);
        let labels: Vec<&str> = hw.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels.len(), 5, "{labels:?}");
        assert!(labels.iter().any(|l| l.starts_with("coretemp")));
        assert!(labels.iter().any(|l| l.starts_with("k10temp")));
        assert!(labels.iter().any(|l| l.starts_with("amdgpu")));
        assert!(labels.iter().any(|l| l.starts_with("nvme")));
        assert!(labels.iter().any(|l| l.starts_with("qcom_tsens")));
        assert!(!labels.iter().any(|l| l.contains("wsa884") || *l == "Speaker Amp"), "{labels:?}");
        assert_eq!(hw.board_max(), None);
    }

    #[test]
    fn orin_power_requires_all_three_pairs_on_one_monitor() {
        let root = crate::store::TmpDir::new("orin");
        let put = |name: &str, value: &str| {
            let path = root.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, value).unwrap();
        };
        put("hwmon2/name", "ina3221");
        put("hwmon2/in1_label", "VIN_SYS_5V0");
        put("hwmon2/in1_input", "5000");
        put("hwmon2/curr1_input", "600");
        put("hwmon2/in2_label", "VDD_GPU_SOC");
        put("hwmon2/in2_input", "20000");
        put("hwmon2/curr2_input", "220");
        put("hwmon2/in3_label", "VDD_CPU_CV");
        put("hwmon2/in3_input", "20000");
        put("hwmon7/name", "ina3221");
        put("hwmon7/in3_label", "VDDQ_VDD2_1V8AO");
        put("hwmon7/in3_input", "5000");
        put("hwmon7/curr3_input", "200");
        let mut h = Hwmon { root: root.0.to_string_lossy().into_owned(), ..Hwmon::default() };
        h.scan();
        assert!(!h.has_orin_power());
        put("hwmon2/curr3_input", "100");
        h.scan();
        assert_eq!(h.sample_orin(), Some([4.4, 2.0, 3.0]));
        let mut rows = String::new();
        h.write(&mut rows);
        assert!(rows.contains("power\tina3221 VDD_GPU_SOC\tW\t4.40\n"));
        assert_eq!(rows.matches("power\t").count(), 3);
        for invalid in ["", "-1", "NaN"] {
            put("hwmon2/curr3_input", invalid);
            assert_eq!(h.sample_orin(), None);
        }
        put("hwmon2/curr3_input", "0");
        assert_eq!(h.sample_orin(), Some([4.4, 0.0, 3.0]));
        put("hwmon2/in3_label", "unrelated");
        h.scan();
        assert_eq!(h.sample_orin(), None);
    }

    #[test]
    fn jetson_thermal_zones_and_tachometer() {
        let root = crate::store::TmpDir::new("thermal");
        for (dir, name) in [("thermal_zone4", "gpu-thermal"), ("thermal_zone6", "cpu-thermal"), ("hwmon1", "pwm_tach"), ("hwmon2", "other")] {
            let path = root.0.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            if dir.starts_with("hwmon") {
                std::fs::write(path.join("name"), name).unwrap();
                std::fs::write(path.join("rpm"), "918").unwrap();
            } else {
                std::fs::write(path.join("type"), name).unwrap();
            }
        }
        let mut h = Hwmon { root: root.0.to_string_lossy().into_owned(), ..Hwmon::default() };
        assert!(thermal_zone(&h.root, "cpu-thermal").unwrap().ends_with("thermal_zone6/temp"));
        assert!(thermal_zone(&h.root, "gpu-thermal").unwrap().ends_with("thermal_zone4/temp"));
        h.scan();
        h.refresh_stored();
        assert_eq!(h.items.len(), 1);
        assert_eq!(h.items[0].group, "fans");
        assert_eq!(h.value_at(0), Some(918.0));
    }

    #[test]
    fn hwmon_tree_every_reading_labels_groups_board_max() {
        let root = crate::store::TmpDir::new("hwmon");
        let files = [
            ("hwmon0/name", "k10temp\n"),
            ("hwmon0/temp1_input", "70875\n"),
            ("hwmon0/temp1_label", "Tctl\n"),
            ("hwmon0/temp3_input", "75250\n"),
            ("hwmon0/temp3_label", "Tccd1\n"),
            ("hwmon2/name", "nct6798\n"),
            ("hwmon2/fan2_input", "1203\n"),
            ("hwmon2/fan2_max", "2400\n"),
            ("hwmon2/in0_input", "1218\n"),
            ("hwmon2/temp1_input", "41000\n"),
            ("hwmon2/temp2_input", "-273000\n"),
            ("hwmon2/temp7_input", "52000\n"),
            ("hwmon2/temp7_crit", "100000\n"),
            ("hwmon10/name", "amdgpu\n"),
            ("hwmon10/power1_input", "32000000\n"),
            ("hwmon10/power1_average", "31000000\n"),
            ("hwmon10/in0_input", "949\n"),
            ("hwmon10/in0_label", "vddnb\n"),
        ];
        for (p, body) in files {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        let mut h = Hwmon { root: root.0.to_string_lossy().into_owned(), ..Hwmon::default() };
        h.refresh_all(crate::sys::mono_ns());
        let mut b = String::from("\n");
        h.write(&mut b);
        let rows = crate::proto::sensors::parse(b.as_bytes()).unwrap().readings;
        // hwmon0 (k10temp) first, hwmon2 before hwmon10; the -273 sensor is dropped
        assert_eq!(rows[0].label, "k10temp Tctl");
        assert_eq!(rows[0].group.name(), "cpu");
        assert_eq!(rows[1].label, "k10temp Tccd1");
        assert_eq!(rows[2].label, "nct6798 temp1");
        assert_eq!(rows[2].group.name(), "board");
        assert_eq!(rows[3].label, "nct6798 temp7");
        assert_eq!(rows[3].max, Some(100.0));
        assert_eq!(rows[4].group.name(), "fans");
        assert_eq!(rows[4].max, Some(2400.0));
        assert_eq!(rows[5].group.name(), "voltage");
        assert!((rows[5].number().unwrap() - 1.218).abs() < 1e-9);
        assert_eq!(rows[6].label, "amdgpu vddnb");
        assert_eq!(rows[6].group.name(), "gpu");
        assert_eq!(rows[7].label, "amdgpu power1");
        assert_eq!(rows[7].number(), Some(32.0)); // input, not average
        assert_eq!(rows.len(), 8);
        assert_eq!(h.board_max(), Some(52.0));
    }

    // sysfs-like tree with symlinks (Unix only)
    #[cfg(unix)]
    #[test]
    fn temp_sources_follow_the_tree() {
        let root = crate::store::TmpDir::new("tsrc");
        let put = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        put("hwmon0/name", "coretemp\n");
        put("hwmon0/temp1_input", "50000\n");
        put("hwmon2/name", "nvme\n");
        put("hwmon2/temp1_input", "40000\n");
        put("dev/nvme1/x", "");
        std::os::unix::fs::symlink(root.0.join("dev/nvme1"), root.0.join("hwmon2/device")).unwrap();
        put("hwmon10/name", "drivetemp\n");
        put("hwmon10/device/block/sdb/size", "1\n");
        put("hwmon3/name", "rpi_volt\n");
        put("hwmon4/name", "acpitz\n");
        let r = root.0.to_string_lossy().into_owned();
        let pair = |n: &str, hw: &str| (n.to_string(), format!("{r}/{hw}/temp1_input"));
        let found = temp_sources(&r);
        assert_eq!(found.temps, vec![pair("cpu", "hwmon0"), pair("nvme1", "hwmon2"), pair("sdb", "hwmon10")]);
        assert_eq!(found.coretemp, vec!["hwmon0".to_string()]);
        assert_eq!(found.rpi_volt, Some(format!("{r}/hwmon3")));
        // the drive leaves and comes back as hwmon11
        std::fs::remove_dir_all(root.0.join("hwmon10")).unwrap();
        assert_eq!(temp_sources(&r).temps, vec![pair("cpu", "hwmon0"), pair("nvme1", "hwmon2")]);
        put("hwmon11/name", "drivetemp\n");
        put("hwmon11/device/block/sdb/size", "1\n");
        assert_eq!(temp_sources(&r).temps.last(), Some(&pair("sdb", "hwmon11")));
        // a second processor, whose chip came first this boot
        for (hw, dev) in [("hwmon0", "coretemp.1"), ("hwmon12", "coretemp.0")] {
            put(&format!("{hw}/name"), "coretemp\n");
            put(&format!("{hw}/temp1_input"), "50000\n");
            put(&format!("dev/{dev}/x"), "");
            std::os::unix::fs::symlink(root.0.join("dev").join(dev), root.0.join(hw).join("device")).unwrap();
        }
        let temps = temp_sources(&r).temps;
        assert!(temps.contains(&pair("cpu", "hwmon12")) && temps.contains(&pair("cpu1", "hwmon0")), "{temps:?}");
    }

    #[test]
    fn battery_uevent_health_signed_power_time_left() {
        let text = "POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CYCLE_COUNT=412\nPOWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n";
        let b = parse_uevent(text);
        assert_eq!(b.state, "discharging");
        assert_eq!(b.pct, Some(39.0));
        assert_eq!(b.cycles, Some(412.0));
        assert!((b.health.unwrap() - 85.0).abs() < 1e-9);
        assert!((b.watts.unwrap() + 9.5).abs() < 1e-9);
        assert!((b.minutes.unwrap() - 120.0).abs() < 1e-6);
        assert!((b.temp.unwrap() - 31.2).abs() < 1e-9);
        // charge-based battery charging, power from current x voltage
        let c2 = parse_uevent(
            "POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n",
        );
        assert!((c2.watts.unwrap() - 18.0).abs() < 1e-9);
        assert!((c2.health.unwrap() - 80.0).abs() < 1e-9);
        assert!((c2.minutes.unwrap() - 60.0).abs() < 1e-6);
        assert!(parse_uevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").pct.is_none());
    }

    /// The battery read through its open uevent gives what parsing the
    /// text gives, follows changes, and is found past a non-battery supply.
    #[test]
    fn battery_file_reads_the_same_as_parsing() {
        let root = crate::store::TmpDir::new("psupply");
        let put = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let text = "POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_POWER_NOW=9500000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\n";
        put("00_mouse/type", "Battery\n");
        put("00_mouse/scope", "Device\n");
        put("00_mouse/uevent", "POWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CAPACITY=85\n");
        put("AC/type", "Mains\n");
        put("AC/uevent", "POWER_SUPPLY_ONLINE=0\n");
        put("BAT0/type", "Battery\n");
        put("BAT0/scope", "System\n");
        put("BAT0/uevent", text);
        let r = root.0.to_string_lossy().into_owned();
        let (f, b) = BatteryFile::find_at(&r).unwrap();
        let want = parse_uevent(text);
        let again = f.read().unwrap();
        for got in [&b, &again] {
            assert_eq!(format!("{got:?}"), format!("{want:?}"));
        }
        assert!((again.minutes.unwrap() - 120.0).abs() < 1e-6);
        // rewritten in place: the open file reads the new text
        put("BAT0/uevent", "POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CAPACITY=40\n");
        let c = f.read().unwrap();
        assert_eq!((c.state, c.pct), ("charging", Some(40.0)));
        // nothing that reports a charge or a state is not a battery
        put("BAT0/uevent", "POWER_SUPPLY_PRESENT=0\n");
        assert!(f.read().is_none());
        assert!(BatteryFile::find_at(&r).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn hwmon_sig_changes_when_a_chip_comes_or_goes() {
        let root = crate::store::TmpDir::new("hwsig");
        let r = root.0.to_string_lossy().into_owned();
        std::fs::create_dir_all(root.0.join("hwmon0")).unwrap();
        std::fs::create_dir_all(root.0.join("hwmon1")).unwrap();
        let a = hwmon_sig(&r);
        assert_eq!(a.iter().map(|e| e.0.as_str()).collect::<Vec<_>>(), ["hwmon0", "hwmon1"]);
        assert_eq!(hwmon_sig(&r), a);
        std::fs::remove_dir_all(root.0.join("hwmon1")).unwrap();
        let b = hwmon_sig(&r);
        assert_ne!(b, a);
        std::fs::create_dir_all(root.0.join("hwmon2")).unwrap();
        assert_ne!(hwmon_sig(&r), b);
        assert!(hwmon_sig("/nonexistent-bedside").is_empty());
    }

    #[test]
    fn smc_key_groups() {
        use SmcChip::{AppleOther, Intel, M1, M5, M6};
        use SmcLabel::{Exact, Family, Raw};
        assert_eq!(SmcChip::from_cpu("Apple M1"), M1);
        assert_eq!(SmcChip::from_cpu("Apple M1 Pro"), M1);
        assert_eq!(SmcChip::from_cpu("Apple M2 Max"), AppleOther);
        assert_eq!(SmcChip::from_cpu("Apple M5 Pro"), M5);
        assert_eq!(SmcChip::from_cpu("Apple M6"), M6);
        assert_eq!(SmcChip::from_cpu("Apple M10"), AppleOther);
        assert_eq!(SmcChip::from_cpu("Intel(R) Core(TM) i9-9980HK"), Intel);
        assert!(is_m1_family("Apple M1") && is_m1_family("Apple M1 Pro") && !is_m1_family("Apple M10") && !is_m1_family("Apple M2 Max"));

        assert_eq!(smc_describe(b"Tp01"), Some(("cpu", Family("Performance Core"))));
        assert_eq!(smc_describe(b"Te05"), Some(("cpu", Family("Efficiency Core"))));
        assert_eq!(smc_describe(b"Tg0D"), Some(("gpu", Family("GPU Core"))));
        assert_eq!(smc_describe(b"Ts0P"), Some(("other", Exact("Palm Rest Left"))));
        assert_eq!(smc_describe(b"Ts1P"), Some(("other", Exact("Palm Rest Right"))));
        assert_eq!(smc_describe(b"TAOL"), Some(("other", Exact("Ambient"))));
        assert_eq!(smc_describe(b"TVA0"), Some(("other", Exact("Ambient Virtual"))));
        assert_eq!(smc_describe(b"TaLP"), Some(("other", Exact("Airflow Left"))));
        assert_eq!(smc_describe(b"TaRF"), Some(("other", Exact("Airflow Right"))));
        assert_eq!(smc_describe(b"TaLW"), Some(("other", Exact("Airflow Left Wall"))));
        assert_eq!(smc_describe(b"TaRW"), Some(("other", Exact("Airflow Right Wall"))));
        assert_eq!(smc_describe(b"TaLT"), Some(("other", Exact("Thunderbolt Left Proximity"))));
        assert_eq!(smc_describe(b"TaRT"), Some(("other", Exact("Thunderbolt Right Proximity"))));
        assert_eq!(smc_describe(b"TaTP"), Some(("other", Exact("Logic Board Top"))));
        assert_eq!(smc_describe(b"TD00"), Some(("other", Family("Display Zone"))));
        assert_eq!(smc_describe(b"TDVx"), Some(("other", Exact("Display Peak"))));
        assert_eq!(smc_describe(b"TDEL"), Some(("other", Exact("Display Edge Left"))));
        assert_eq!(smc_describe(b"TDeR"), Some(("other", Exact("Enclosure Right"))));
        assert_eq!(smc_describe(b"TDTC"), Some(("other", Exact("Display TCON"))));
        assert_eq!(smc_describe(b"TCHP"), Some(("other", Exact("Charger Proximity"))));
        assert_eq!(smc_describe(b"TCMz"), Some(("cpu", Exact("CPU Die Peak"))));
        assert_eq!(smc_describe(b"TVV0"), Some(("cpu", Exact("CPU VRM Peak"))));
        assert_eq!(smc_describe(b"TCDX"), Some(("soc", Exact("VRM Peak"))));
        assert_eq!(smc_describe(b"TC10"), Some(("cpu", Family("CPU VRM"))));
        assert_eq!(smc_describe(b"TC21"), Some(("gpu", Family("GPU VRM"))));
        assert_eq!(smc_describe(b"TC33"), Some(("soc", Family("SoC VRM"))));
        assert_eq!(smc_describe(b"Th01"), Some(("soc", Family("SoC Heatsink"))));
        assert_eq!(smc_describe(b"Td05"), Some(("soc", Family("SoC Die"))));
        assert_eq!(smc_describe(b"TH0a"), Some(("drives", Exact("SSD NAND A"))));
        assert_eq!(smc_describe(b"TH0x"), Some(("drives", Exact("SSD NAND Peak"))));
        assert_eq!(smc_describe(b"TR1d"), Some(("other", Family("PMU Die"))));
        assert_eq!(smc_describe(b"TPDX"), Some(("other", Exact("Power Manager Peak"))));
        assert_eq!(smc_describe(b"TRDX"), Some(("other", Exact("Aux Power Manager Peak"))));
        assert_eq!(smc_describe(b"TSVR"), Some(("other", Family("SoC Voltage Regulator"))));
        assert_eq!(smc_describe(b"TVS1"), Some(("soc", Family("SoC Virtual"))));
        assert_eq!(smc_describe(b"TVSx"), Some(("soc", Exact("SoC Virtual Peak"))));
        assert_eq!(smc_describe(b"PSTR"), Some(("power", Exact("System Total"))));
        assert_eq!(smc_describe(b"PHPC"), Some(("power", Exact("Chip Package"))));
        assert_eq!(smc_describe(b"PBLR"), Some(("power", Exact("Display Backlight"))));
        assert_eq!(smc_describe(b"PSVC"), Some(("power", Exact("SoC 3.8V Bus"))));
        assert_eq!(smc_describe(b"PU1R"), Some(("power", Exact("Thunderbolt Left"))));
        assert_eq!(smc_describe(b"PP0s"), Some(("power", Family("Power Manager Switch"))));
        assert_eq!(smc_describe(b"Pb0f"), Some(("power", Family("Battery Rail"))));
        assert_eq!(smc_describe(b"TVDG"), Some(("gpu", Exact("GPU Die"))));
        assert_eq!(smc_describe(b"TVDC"), Some(("cpu", Exact("CPU Die"))));
        assert_eq!(smc_describe(b"TVDA"), Some(("soc", Exact("Neural Engine"))));
        assert_eq!(smc_describe(b"TVN0"), Some(("drives", Family("SSD NAND"))));
        assert_eq!(smc_describe(b"TVNS"), Some(("drives", Exact("SSD NAND Average"))));
        assert_eq!(smc_describe(b"TVS0"), Some(("soc", Exact("SoC Average"))));
        assert_eq!(smc_describe(b"TN00"), Some(("drives", Family("SSD NAND"))));
        assert_eq!(smc_describe(b"TPD0"), Some(("other", Family("Power Manager"))));
        assert_eq!(smc_describe(b"TRD5"), Some(("other", Family("Aux Power Manager"))));
        assert_eq!(smc_describe(b"TPSD"), Some(("other", Exact("Power Supply"))));
        assert_eq!(smc_describe(b"TT0P"), Some(("other", Exact("Thunderbolt"))));
        assert_eq!(smc_describe(b"TfC1"), Some(("other", Family("Fan Intake"))));
        assert_eq!(smc_describe(b"PPMR"), Some(("power", Exact("SoC Main Rail"))));
        assert_eq!(smc_describe(b"PUTC"), Some(("power", Exact("USB-C Ports"))));
        assert_eq!(smc_describe(b"PPjl"), Some(("power", Family("Power Manager LDO"))));
        assert_eq!(smc_describe(b"PR5b"), Some(("power", Family("Aux Power Rail"))));
        assert_eq!(smc_describe(b"PZC0"), Some(("power", Family("Power Zone"))));
        assert_eq!(smc_describe(b"VD0R"), Some(("voltage", Exact("DC Input"))));
        assert_eq!(smc_describe(b"VDMA"), Some(("voltage", Exact("Main Bus A"))));
        assert_eq!(smc_describe(b"VC10"), Some(("voltage", Family("CPU Core Rail"))));
        assert_eq!(smc_describe(b"VC20"), Some(("voltage", Family("GPU Rail"))));
        assert_eq!(smc_describe(b"VC32"), Some(("voltage", Family("SoC Rail"))));
        assert_eq!(smc_describe(b"Vb0f"), Some(("voltage", Family("Battery Rail"))));
        assert_eq!(smc_describe(b"VRTC"), Some(("voltage", Exact("Clock Battery (RTC)"))));
        assert_eq!(smc_describe(b"VP7l"), Some(("voltage", Family("Power Manager LDO"))));
        assert_eq!(smc_describe(b"IPMR"), Some(("current", Exact("SoC Main Rail"))));
        assert_eq!(smc_describe(b"ISVC"), Some(("current", Exact("SoC 3.8V Bus"))));
        assert_eq!(smc_describe(b"IR8b"), Some(("current", Family("Aux Power Rail"))));
        assert_eq!(smc_describe(b"PMVR"), Some(("power", Exact("Main Voltage Regulator"))));
        assert_eq!(smc_describe(b"IDBR"), Some(("current", Exact("Display Backlight"))));
        assert_eq!(smc_describe(b"VP0R"), Some(("voltage", Exact("Battery Bus"))));
        assert_eq!(smc_describe(b"Ta00"), Some(("soc", Family("SoC Sensor"))));
        assert_eq!(smc_describe(b"TX9Z"), Some(("other", Raw)));
        assert_eq!(Raw.as_str(), "");

        // Static calibration constants, power-limit caps, and M1 dead `Ta0<digit>` ADC keys are excluded
        for ignored in [b"F0Ac", b"TR0Z", b"PHPB", b"PHPV", b"PZT0"] {
            assert!(smc_describe(ignored).is_none(), "should skip {:?}", std::str::from_utf8(ignored));
        }
        assert!(smc_describe_for(b"Ta05", M1).is_none() && smc_describe_for(b"Ta06", M1).is_none());
        assert_eq!(smc_describe_for(b"Ta0O", M6), Some(("soc", Family("SoC Sensor"))));
        assert!(smc_describe(b"Tp0").is_none());

        // Apple Silicon uppercase `TG*` are battery gas-gauge sensors; Intel `TG*` are GPU diodes
        assert_eq!(smc_describe_for(b"TG0B", M1), Some(("battery", Family("Battery Gas Gauge"))));
        assert_eq!(smc_describe_for(b"TG0H", M1), Some(("battery", Family("Battery Gas Gauge"))));
        assert_eq!(smc_describe_for(b"TG0H", Intel), Some(("gpu", Exact("GPU Heatsink"))));
        assert_eq!(smc_describe_for(b"TG0D", Intel), Some(("gpu", Exact("GPU Diode"))));
        assert_eq!(smc_describe_for(b"Th1H", Intel), Some(("other", Family("Heatpipe"))));

        // Chip-specific CPU core naming: M1 cores/clusters, M5/M6 Super Cores
        assert_eq!(smc_describe_for(b"Tp09", M1), Some(("cpu", Family("Efficiency Core"))));
        assert_eq!(smc_describe_for(b"Tp0b", M1), Some(("cpu", Family("Performance Core"))));
        assert_eq!(smc_describe_for(b"Te01", M1), Some(("cpu", Family("CPU Cluster"))));
        assert_eq!(smc_describe_for(b"Te01", AppleOther), Some(("cpu", Family("Efficiency Core"))));
        assert_eq!(smc_describe_for(b"Tg05", M1), Some(("gpu", Family("GPU Core"))));
        assert_eq!(smc_describe_for(b"Tp0j", M6), Some(("cpu", Family("Super Core"))));
        assert_eq!(smc_describe_for(b"Tp0m", M6), Some(("cpu", Family("Performance Core"))));
        assert_eq!(smc_describe_for(b"Tp00", M5), Some(("cpu", Family("Super Core"))));
        assert_eq!(smc_describe_for(b"Tp0O", M5), Some(("cpu", Family("Performance Core"))));

        // M1 stride-4 triplet sibling mapping (`+0` raw and `+2` peak map to `+1` calibrated)
        assert_eq!(m1_triplet_calibrated_sibling(b"Tp00"), Some(*b"Tp01"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tp01"), None);
        assert_eq!(m1_triplet_calibrated_sibling(b"Tp02"), Some(*b"Tp01"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tp0W"), Some(*b"Tp0X"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tp0Y"), Some(*b"Tp0X"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tp0a"), Some(*b"Tp0b"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tp0c"), Some(*b"Tp0b"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tg04"), Some(*b"Tg05"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tg05"), None);
        assert_eq!(m1_triplet_calibrated_sibling(b"Th00"), Some(*b"Th01"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Td0E"), Some(*b"Td0D"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Tm06"), Some(*b"Tm05"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Ts02"), Some(*b"Ts01"));
        assert_eq!(m1_triplet_calibrated_sibling(b"Ts0P"), None);
        assert_eq!(m1_triplet_calibrated_sibling(b"TC10"), None);

        // Three-tier formatting: exact names stay clean, families number 1..N when >1,
        // singleton families drop "1", and unknown keys fall back to raw 4-char key.
        let labels = format_smc_labels(&[
            ("cpu", Exact("CPU Die"), *b"TVDC"),
            ("cpu", Family("Efficiency Core"), *b"Te07"),
            ("cpu", Family("Efficiency Core"), *b"Te08"),
            ("other", Family("Thunderbolt"), *b"TT01"),
            ("other", Raw, *b"TX9Z"),
        ]);
        assert_eq!(labels, ["CPU Die", "Efficiency Core 1", "Efficiency Core 2", "Thunderbolt", "TX9Z"]);

        // M6 per-core SMC key tables match their respective SmcChip::M6 core families and are disjoint
        let mut seen_m6 = std::collections::HashSet::new();
        for k in M6_E_CORE_KEYS {
            assert_eq!(smc_describe_for(k, M6), Some(("cpu", Family("Efficiency Core"))));
            assert!(seen_m6.insert(*k));
        }
        for grp in M6_S_CORE_KEY_GROUPS {
            for &k in grp {
                assert_eq!(smc_describe_for(k, M6), Some(("cpu", Family("Super Core"))));
                assert!(seen_m6.insert(*k));
            }
        }
        for k in M6_P_CORE_KEYS {
            assert_eq!(smc_describe_for(k, M6), Some(("cpu", Family("Performance Core"))));
            assert!(seen_m6.insert(*k));
        }
    }

    #[test]
    fn ina2xx_hwmon_single_rail_power_monitor() {
        let root = crate::store::TmpDir::new("ina219");
        let put = |name: &str, value: &str| {
            let path = root.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, value).unwrap();
        };
        put("hwmon0/name", "ina219\n");
        put("hwmon0/in1_input", "5100\n");
        put("hwmon0/curr1_input", "620\n");
        put("hwmon0/power1_input", "3162000\n");
        let mut h = Hwmon { root: root.0.to_string_lossy().into_owned(), ..Hwmon::default() };
        h.scan();
        assert!(h.has_ina_power());
        assert!((h.sample_ina_power().unwrap() - 3.162).abs() < 1e-6);
        let mut rows = String::new();
        h.write(&mut rows);
        assert!(rows.contains("power\tina219 power1\tW\t3.16\n"), "{rows}");
    }

    #[test]
    fn friendly_hwmon_labels_humanize_qcom_and_driver_sensors() {
        let mut core_map = std::collections::HashMap::new();
        core_map.insert((0, 0), "E-core 0".into());
        core_map.insert((1, 3), "P-core 3".into());
        let f = |chip: &str| friendly_hwmon_label(chip, None, Kind::Temp, 1, &core_map);
        assert_eq!(f("cpu_0_0_0_thermal").as_deref(), Some("E-core 0"));
        assert_eq!(f("cpu_0_0_1_thermal").as_deref(), Some("E-core 0 (2)"));
        assert_eq!(f("cpu_1_3_0_thermal").as_deref(), Some("P-core 3"));
        assert_eq!(f("cpu_2_5_1_thermal").as_deref(), Some("CPU Core 2.5 (2)"));
        assert_eq!(f("cpullc_0_1_thermal").as_deref(), Some("CPU L3 Cache 0.2"));
        assert_eq!(f("cpuillc_2_1_thermal").as_deref(), Some("CPU Cache Link 2.2"));
        assert_eq!(f("gpu_0_2_thermal").as_deref(), Some("GPU Core 0.3"));
        assert_eq!(f("gpuss_0_thermal").as_deref(), Some("GPU Subsystem 1"));
        assert_eq!(f("nsphvx_0_thermal").as_deref(), Some("NPU Vector 1"));
        assert_eq!(f("nsphmx_3_thermal").as_deref(), Some("NPU Matrix 4"));
        assert_eq!(f("ddr_0_thermal").as_deref(), Some("Memory Channel 1"));
        assert_eq!(f("aoss_4_thermal").as_deref(), Some("SoC Always-On 5"));
        assert_eq!(f("qmx_1_2_thermal").as_deref(), Some("SoC Rail 1.3"));
        assert_eq!(f("video_0_thermal").as_deref(), Some("Video Engine 1"));
        assert_eq!(f("camera_1_thermal").as_deref(), Some("Camera ISP 2"));
        assert_eq!(f("pmcx0102_c0_thermal").as_deref(), Some("Power Controller C0"));
        assert_eq!(f("pmh0101_thermal").as_deref(), Some("PMIC Main"));
        assert_eq!(f("pmh0110_f0_thermal").as_deref(), Some("PMIC F0"));
        assert_eq!(f("ath12k_hwmon").as_deref(), Some("Wi-Fi"));
        assert_eq!(f("wsa884x").as_deref(), Some("Speaker Amp"));
        // Standard chips keep their own labels untouched.
        assert_eq!(f("k10temp"), None);
        assert_eq!(f("nct6798"), None);
        assert_eq!(friendly_hwmon_label("nvme0", Some("Composite"), Kind::Temp, 1, &core_map), None);
    }
}

use super::*;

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
pub(super) fn strip_thermal_suffix(name: &str) -> &str {
    name.strip_suffix("_thermal").or_else(|| name.strip_suffix("-thermal")).unwrap_or(name)
}

/// Parse trailing `_a` or `_a_b` (or `-a` / `-a-b`) numeric indices after `prefix`.
pub(super) fn parse_one_or_two_nums(body: &str, prefix: &str) -> Option<(u64, Option<u64>)> {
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
pub(super) const KIND_PREFIX: [&str; 5] = ["temp", "fan", "in", "curr", "power"];
pub(super) const KIND_UNIT: [&str; 5] = ["C", "rpm", "V", "A", "W"];
pub(super) const KIND_DIV: [f64; 5] = [1000.0, 1.0, 1000.0, 1000.0, 1e6];
pub(super) const KINDS: [Kind; 5] = [Kind::Temp, Kind::Fan, Kind::In, Kind::Curr, Kind::Power];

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
    pub(super) fd: std::fs::File,
    pub kind: Kind,
    pub group: &'static str,
    pub label: String,
    pub max: Option<f64>,
    /// nvme / drivetemp: device commands, every 10 s
    pub(super) slow: bool,
    pub board: bool,
    /// read periodically by the collector (t.board, fan.N)
    pub(super) stored: bool,
    pub value: Option<f64>,
}

/// Every hwmon reading (Linux), read on demand at most every 2 s (drive
/// sensors every 10 s).
pub struct Hwmon {
    pub root: String,
    pub items: Vec<Item>,
    // Voltage/current item indices on a single Jetson AGX Orin INA3221.
    pub(super) orin: Option<[(usize, usize); 3]>,
    // Single-rail I2C INA2xx power monitor (e.g. INA219/INA226/INA260 power1_input).
    pub(super) ina_power: Option<usize>,
    /// Optional `(cluster_id, core_id) -> "E-core 0" / "P-core 4"` map for
    /// naming Qualcomm per-core thermal zones cleanly.
    pub(super) core_labels: std::collections::HashMap<(u64, u64), String>,
    pub scan_ns: u64,
    pub(super) read_ns: u64,
    pub(super) slow_ns: u64,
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
pub(super) const MAX_HWMON_DIRS: usize = 256;

/// hwmonN entries of `root` in numeric order, so order-dependent names
/// (nvme fallbacks) are stable.
pub(super) fn hwmon_dirs(root: &str) -> Vec<String> {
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
pub(super) fn cpu_packages(root: &str, chips: &[(String, String)]) -> std::collections::HashMap<String, String> {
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

pub(super) fn read_trim(path: &str) -> Option<String> {
    let mut s = std::fs::read_to_string(path).ok()?;
    let t = s.trim_end_matches(['\n', ' ']).len();
    s.truncate(t);
    Some(s)
}

pub(super) const ORIN_RAILS: [&str; 3] = ["ina3221 VDD_GPU_SOC", "ina3221 VDD_CPU_CV", "ina3221 VIN_SYS_5V0"];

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

    pub(super) fn scan_chip(&mut self, hw: &str) {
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

    pub(super) fn orin_watts(&self, rails: [(usize, usize); 3]) -> [Option<f64>; 3] {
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

pub(super) fn read_item(it: &mut Item) {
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

pub(super) const POWER_SUPPLY: &str = "/sys/class/power_supply";

/// A battery from the bytes of its uevent, if it reports a charge or a state.
pub fn battery_from_uevent(raw: &[u8]) -> Option<Battery> {
    let b = parse_uevent(&String::from_utf8_lossy(raw));
    (b.pct.is_some() || !b.state.is_empty()).then_some(b)
}

/// A power_supply battery's uevent, kept open and re-read with pread into
/// a stack buffer (sysfs regenerates the text on every read at offset 0).
pub struct BatteryFile {
    pub(super) file: std::fs::File,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qcom_thermal_and_chip_group_classification() {
        assert!(is_qcom_cpu_thermal("cpu_0_0_0_thermal"));
        assert!(is_qcom_cpu_thermal("cpu-1-3-0-thermal"));
        assert!(is_qcom_cpu_thermal("cpuss0_thermal"));
        assert!(is_qcom_cpu_thermal("cpu0_0_thermal"));
        assert!(!is_qcom_cpu_thermal("cpu_thermal"));
        assert!(!is_qcom_cpu_thermal("gpu_0_0_thermal"));

        assert_eq!(parse_qcom_cpu_core_sensor_idx("cpu-1-3-2-thermal"), Some((1, 3, Some(2))));
        assert_eq!(parse_qcom_cpu_core_sensor_idx("cpu_0_5_thermal"), Some((0, 5, None)));
        assert_eq!(parse_qcom_cpu_core_sensor_idx("cpu-0-1-2-3-thermal"), None);
        assert_eq!(parse_qcom_cpu_core_sensor("cpu_2_4_0_thermal"), Some((2, 4)));

        assert!(is_qcom_gpu_thermal("gpu_thermal"));
        assert!(is_qcom_gpu_thermal("gpu-3-2-thermal"));
        assert!(is_qcom_gpu_thermal("gpuss-0-thermal"));
        assert!(!is_qcom_gpu_thermal("amdgpu"));

        assert!(is_qcom_npu_thermal("nsphvx_0_thermal"));
        assert!(is_qcom_npu_thermal("nsphmx-1-thermal"));
        assert!(is_qcom_npu_thermal("cdsp_0_thermal"));
        assert!(is_qcom_npu_thermal("nsp-thermal"));
        assert!(!is_qcom_npu_thermal("cpu_0_0_thermal"));

        assert_eq!(chip_group("k10temp"), "cpu");
        assert_eq!(chip_group("cpu-1-2-0-thermal"), "cpu");
        assert_eq!(chip_group("amdgpu"), "gpu");
        assert_eq!(chip_group("gpuss_0_thermal"), "gpu");
        assert_eq!(chip_group("nsphvx_0_thermal"), "npu");
        assert_eq!(chip_group("nvme"), "drives");
        assert_eq!(chip_group("spd5118"), "memory");
        assert_eq!(chip_group("ddr_0_thermal"), "memory");
        assert_eq!(chip_group("qcom_battmgr_bat"), "battery");
        assert_eq!(chip_group("BAT0"), "battery");
        assert_eq!(chip_group("qmx_0_thermal"), "soc");
        assert_eq!(chip_group("nct6798"), "board");
        assert_eq!(chip_group("iwlwifi_1"), "board");
        assert_eq!(chip_group("unknown_sensor"), "other");
    }

    #[test]
    fn battery_file_find_at_skips_device_scope_and_picks_system_battery() {
        let root = crate::store::TmpDir::new("hwmon-batt-find");
        // Peripheral Bluetooth mouse battery (sorted alphabetically first) must be skipped.
        let dev = root.0.join("BAT0_mouse");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("type"), "Battery\n").unwrap();
        std::fs::write(dev.join("scope"), "Device\n").unwrap();
        std::fs::write(dev.join("uevent"), "POWER_SUPPLY_CAPACITY=42\nPOWER_SUPPLY_STATUS=Discharging\n").unwrap();

        // AC supply must be skipped.
        let ac = root.0.join("ACAD");
        std::fs::create_dir_all(&ac).unwrap();
        std::fs::write(ac.join("type"), "Mains\n").unwrap();
        std::fs::write(ac.join("uevent"), "POWER_SUPPLY_ONLINE=1\n").unwrap();

        // System laptop battery should be selected.
        let sys_bat = root.0.join("qcom-battmgr-bat");
        std::fs::create_dir_all(&sys_bat).unwrap();
        std::fs::write(sys_bat.join("type"), "Battery\n").unwrap();
        std::fs::write(sys_bat.join("scope"), "System\n").unwrap();
        std::fs::write(sys_bat.join("uevent"), "POWER_SUPPLY_CAPACITY=87\nPOWER_SUPPLY_STATUS=Charging\n").unwrap();

        let (bf, b) = BatteryFile::find_at(root.0.to_str().unwrap()).expect("system battery");
        assert_eq!(b.pct, Some(87.0));
        assert_eq!(b.state, "charging");
        assert_eq!(bf.read().and_then(|x| x.pct), Some(87.0));
    }
}

//! Read-only hardware and driver probes for `bedside report-issue`.
//!
//! Linux sysfs/procfs probing is compiled on every OS and takes a [`SysRoot`]
//! so fixture-based tests (Xeon D RAPL, Jetson AGX Orin INA3221 / thermal_zone
//! / pwm_tach / nvgpu, DRM, power_supply) run everywhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum entries read per sysfs directory so probes stay bounded.
const MAX_ENTRIES: usize = 64;
/// Maximum bytes read from any single sysfs/procfs text file.
const MAX_READ_BYTES: usize = 8192;

/// Root directories for Linux sysfs/procfs/etc probing (overrideable in tests).
#[derive(Clone, Debug)]
pub struct SysRoot {
    pub sys: PathBuf,
    pub proc: PathBuf,
    pub etc: PathBuf,
}

impl SysRoot {
    pub fn live() -> Self {
        Self { sys: PathBuf::from("/sys"), proc: PathBuf::from("/proc"), etc: PathBuf::from("/etc") }
    }

    #[cfg(test)]
    pub fn under(root: &Path) -> Self {
        Self { sys: root.join("sys"), proc: root.join("proc"), etc: root.join("etc") }
    }
}

/// Outcome of reading a single sysfs/procfs attribute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadVal {
    Ok(String),
    PermissionDenied,
    Missing,
    Error(String),
}

impl ReadVal {
    pub fn is_permission_denied(&self) -> bool {
        matches!(self, ReadVal::PermissionDenied)
    }

    pub fn as_ok(&self) -> Option<&str> {
        match self {
            ReadVal::Ok(s) => Some(s),
            _ => None,
        }
    }

    pub fn display(&self) -> String {
        match self {
            ReadVal::Ok(s) => s.clone(),
            ReadVal::PermissionDenied => "permission denied (EACCES)".to_string(),
            ReadVal::Missing => "missing".to_string(),
            ReadVal::Error(e) => format!("error: {e}"),
        }
    }
}

/// Platform-specific raw hardware probe results.
#[derive(Clone, Debug, Default)]
pub struct HardwareProbe {
    pub skipped_reason: Option<String>,
    pub linux: Option<LinuxProbe>,
    pub macos: Option<MacProbe>,
    pub windows: Option<WinProbe>,
}

// ---------------------------------------------------------------- Linux probes

#[derive(Clone, Debug, Default)]
pub struct LinuxProbe {
    pub dmi: DmiInfo,
    pub device_tree: DeviceTreeInfo,
    pub powercap: Vec<PowercapZone>,
    pub hwmon: Vec<HwmonChip>,
    pub thermal_zones: Vec<ThermalZone>,
    pub drm_cards: Vec<DrmCard>,
    pub platform_gpus: Vec<PlatformGpu>,
    pub nvidia_smi: Option<NvidiaSmiProbe>,
    pub power_supplies: Vec<PowerSupply>,
    pub truncated: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DmiInfo {
    pub sys_vendor: Option<String>,
    pub product_name: Option<String>,
    pub product_family: Option<String>,
    pub board_vendor: Option<String>,
    pub board_name: Option<String>,
    pub chassis_type: Option<String>,
}

impl DmiInfo {
    pub fn is_empty(&self) -> bool {
        self.sys_vendor.is_none()
            && self.product_name.is_none()
            && self.product_family.is_none()
            && self.board_vendor.is_none()
            && self.board_name.is_none()
            && self.chassis_type.is_none()
    }
}

#[derive(Clone, Debug, Default)]
pub struct DeviceTreeInfo {
    pub model: Option<String>,
    pub compatible: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PowercapZone {
    pub path: String,
    pub name: ReadVal,
    pub energy_uj: ReadVal,
    pub energy_mode: Option<String>,
    pub max_energy_range_uj: ReadVal,
    pub max_energy_mode: Option<String>,
    pub enabled: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HwmonEntry {
    pub file: String,
    pub label: Option<String>,
    pub value: ReadVal,
}

#[derive(Clone, Debug)]
pub struct HwmonChip {
    pub dir: String,
    pub name: ReadVal,
    pub driver: Option<String>,
    pub entries: Vec<HwmonEntry>,
}

#[derive(Clone, Debug)]
pub struct ThermalZone {
    pub dir: String,
    pub zone_type: ReadVal,
    pub temp: ReadVal,
}

#[derive(Clone, Debug)]
pub struct DrmCard {
    pub card: String,
    pub vendor: Option<String>,
    pub device: Option<String>,
    pub driver: Option<String>,
    pub gpu_busy_percent: ReadVal,
    pub vram_used: Option<String>,
    pub vram_total: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PlatformGpu {
    pub driver: String,
    pub path: String,
    pub mode: Option<String>,
    pub load: ReadVal,
}

#[derive(Clone, Debug)]
pub struct NvidiaSmiGpu {
    pub index: String,
    pub name: String,
    pub util_gpu: String,
    pub temp_gpu: String,
    pub power_draw: String,
    pub mem_used: String,
    pub mem_total: String,
    pub na_fields: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct NvidiaSmiProbe {
    pub nvml_lib_found: bool,
    pub smi_available: bool,
    pub error: Option<String>,
    pub gpus: Vec<NvidiaSmiGpu>,
}

#[derive(Clone, Debug)]
pub struct PowerSupply {
    pub name: String,
    pub ps_type: Option<String>,
    pub status: Option<String>,
    pub capacity: Option<String>,
    pub power_now: Option<String>,
    pub voltage_now: Option<String>,
    pub current_now: Option<String>,
    pub online: Option<String>,
}

// ---------------------------------------------------------------- macOS probes

#[derive(Clone, Debug, Default)]
pub struct MacProbe {
    pub model: Option<String>,
    pub chip: Option<String>,
    pub physical_cores: Option<u32>,
    pub logical_cores: Option<u32>,
    pub mem_bytes: Option<u64>,
    pub os_product: Option<String>,
    pub os_version: Option<String>,
    pub os_build: Option<String>,
    pub kernel_release: Option<String>,
    pub helper_socket: String,
    pub helper_socket_exists: bool,
    pub helper_active: bool,
    pub helper_plist_exists: bool,
    pub smc_available: bool,
    pub smc_key_count: u32,
    pub smc_fan_count: usize,
    pub smc_has_pstr: bool,
    pub smc_error: Option<String>,
    pub ioreport_available: bool,
    pub ioreport_energy_channels: usize,
    pub ioreport_gpu_channels: usize,
    pub ioreport_error: Option<String>,
    pub iohid_available: bool,
    pub battery_present: bool,
}

// ---------------------------------------------------------------- Windows probes

#[derive(Clone, Debug, Default)]
pub struct WinProbe {
    pub os_version: Option<String>,
    pub cpu_model: Option<String>,
    pub logical_cores: Option<u32>,
    pub battery_present: Option<bool>,
    pub ac_line_status: Option<String>,
    pub nvidia_smi: Option<NvidiaSmiProbe>,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------- helpers

fn read_attr(path: &Path) -> ReadVal {
    match fs::File::open(path) {
        Ok(mut f) => {
            use io::Read;
            let mut buf = vec![0u8; MAX_READ_BYTES];
            match f.read(&mut buf) {
                Ok(n) => {
                    let s = String::from_utf8_lossy(&buf[..n]);
                    ReadVal::Ok(s.trim().to_string())
                }
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => ReadVal::PermissionDenied,
                Err(e) => ReadVal::Error(e.to_string()),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => ReadVal::Missing,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => ReadVal::PermissionDenied,
        Err(e) => ReadVal::Error(e.to_string()),
    }
}

fn read_opt_trimmed(path: &Path) -> Option<String> {
    match read_attr(path) {
        ReadVal::Ok(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

fn file_mode_octal(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(path).ok()?;
        Some(format!("{:04o}", m.mode() & 0o7777))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn symlink_basename(path: &Path) -> Option<String> {
    let target = fs::read_link(path).ok()?;
    target.file_name().and_then(|n| n.to_str()).map(str::to_string)
}

/// List directory entries matching `keep`, sorted numerically and truncated to
/// `MAX_ENTRIES` *after* filtering. Returns `(entries, omitted_count)`.
fn list_filtered_sorted_numeric(dir: &Path, keep: impl Fn(&str) -> bool) -> (Vec<String>, usize) {
    let Ok(rd) = fs::read_dir(dir) else { return (Vec::new(), 0) };
    let mut names: Vec<String> = rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).filter(|n| keep(n)).collect();
    names.sort_by(|a, b| numeric_key(a).cmp(&numeric_key(b)).then_with(|| a.cmp(b)));
    let omitted = names.len().saturating_sub(MAX_ENTRIES);
    names.truncate(MAX_ENTRIES);
    (names, omitted)
}

fn record_truncation(truncated: &mut Vec<String>, scope: &str, omitted: usize) {
    if omitted > 0 {
        truncated.push(format!("{scope}: truncated {omitted} additional matching entries (cap {MAX_ENTRIES})"));
    }
}

fn is_hwmon_sensor_file(f: &str) -> bool {
    f.ends_with("_input") || f.ends_with("_average") || f == "rpm"
}

fn numeric_key(s: &str) -> (&str, u64) {
    let split = s.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    let prefix = &s[..split];
    let num = s[split..].parse::<u64>().unwrap_or(u64::MAX);
    (prefix, num)
}

/// Probe Linux sysfs/procfs under `root`. Compiles on every OS for fixture tests.
pub fn probe_linux_at(root: &SysRoot, nvidia_smi: Option<NvidiaSmiProbe>) -> LinuxProbe {
    let mut truncated = Vec::new();
    LinuxProbe {
        dmi: probe_dmi(&root.sys),
        device_tree: probe_device_tree(&root.proc),
        powercap: probe_powercap(&root.sys, &mut truncated),
        hwmon: probe_hwmon(&root.sys, &mut truncated),
        thermal_zones: probe_thermal(&root.sys, &mut truncated),
        drm_cards: probe_drm(&root.sys, &mut truncated),
        platform_gpus: probe_platform_gpus(&root.sys, &mut truncated),
        nvidia_smi,
        power_supplies: probe_power_supplies(&root.sys, &mut truncated),
        truncated,
    }
}

/// Read `/etc/os-release` `PRETTY_NAME` (or `NAME` + `VERSION_ID`) under `root`.
pub fn read_linux_distro(root: &SysRoot) -> Option<String> {
    let text = fs::read_to_string(root.etc.join("os-release")).ok()?;
    let mut pretty = None;
    let mut name = None;
    let mut ver = None;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim().trim_matches('"').trim_matches('\'').to_string();
        match k.trim() {
            "PRETTY_NAME" => pretty = Some(v),
            "NAME" => name = Some(v),
            "VERSION_ID" => ver = Some(v),
            _ => {}
        }
    }
    pretty.or_else(|| match (name, ver) {
        (Some(n), Some(v)) => Some(format!("{n} {v}")),
        (Some(n), None) => Some(n),
        _ => None,
    })
}

/// Read `/proc/sys/kernel/osrelease` under `root`.
pub fn read_linux_kernel(root: &SysRoot) -> Option<String> {
    read_opt_trimmed(&root.proc.join("sys/kernel/osrelease"))
}

/// Parse `/proc/cpuinfo` for CPU model name and logical/physical core counts.
pub fn read_linux_cpuinfo(root: &SysRoot) -> (Option<String>, Option<u32>, Option<u32>) {
    let Ok(text) = fs::read_to_string(root.proc.join("cpuinfo")) else {
        return (None, None, None);
    };
    let mut model: Option<String> = None;
    let mut logical = 0u32;
    let mut phys_pairs = std::collections::BTreeSet::new();
    let mut cur_phys: Option<String> = None;
    let mut cur_core: Option<String> = None;
    let mut seen_proc = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            if let (Some(p), Some(c)) = (cur_phys.take(), cur_core.take()) {
                phys_pairs.insert((p, c));
            }
            seen_proc = false;
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let k = k.trim();
        let v = v.trim();
        match k {
            "processor" => {
                logical += 1;
                seen_proc = true;
            }
            "model name" | "Model" | "Hardware" if model.is_none() && !v.is_empty() => {
                model = Some(v.to_string());
            }
            "physical id" => cur_phys = Some(v.to_string()),
            "core id" => cur_core = Some(v.to_string()),
            _ => {}
        }
    }
    if seen_proc && let (Some(p), Some(c)) = (cur_phys, cur_core) {
        phys_pairs.insert((p, c));
    }
    let phys = if !phys_pairs.is_empty() { Some(phys_pairs.len() as u32) } else { None };
    (model, (logical > 0).then_some(logical), phys)
}

fn probe_dmi(sys: &Path) -> DmiInfo {
    let dmi = sys.join("devices/virtual/dmi/id");
    // Explicitly NEVER read *_serial or *_uuid files.
    DmiInfo {
        sys_vendor: read_opt_trimmed(&dmi.join("sys_vendor")),
        product_name: read_opt_trimmed(&dmi.join("product_name")),
        product_family: read_opt_trimmed(&dmi.join("product_family")),
        board_vendor: read_opt_trimmed(&dmi.join("board_vendor")),
        board_name: read_opt_trimmed(&dmi.join("board_name")),
        chassis_type: read_opt_trimmed(&dmi.join("chassis_type")),
    }
}

fn probe_device_tree(proc: &Path) -> DeviceTreeInfo {
    let dt = proc.join("device-tree");
    let model =
        fs::read(dt.join("model")).ok().map(|b| String::from_utf8_lossy(&b).trim_matches(['\0', '\n', '\r', ' ']).to_string()).filter(|s| !s.is_empty());
    let compatible = fs::read(dt.join("compatible"))
        .ok()
        .map(|b| b.split(|&c| c == 0).map(|part| String::from_utf8_lossy(part).trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>())
        .unwrap_or_default();
    DeviceTreeInfo { model, compatible }
}

fn probe_powercap(sys: &Path, truncated: &mut Vec<String>) -> Vec<PowercapZone> {
    let root = sys.join("class/powercap");
    let (mut dirs, omitted) = list_filtered_sorted_numeric(&root, |_| true);
    record_truncation(truncated, "powercap", omitted);
    // Keep intel-rapl* first, then any other powercap domains.
    dirs.sort_by(|a, b| (!a.starts_with("intel-rapl")).cmp(&(!b.starts_with("intel-rapl"))).then_with(|| a.cmp(b)));
    let mut zones = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for entry in dirs {
        let p = root.join(&entry);
        if !p.is_dir() {
            continue;
        }
        collect_powercap_dir(&p, &entry, &mut seen, &mut zones, truncated, 0);
    }
    zones
}

fn collect_powercap_dir(
    dir: &Path,
    rel: &str,
    seen: &mut std::collections::BTreeSet<String>,
    out: &mut Vec<PowercapZone>,
    truncated: &mut Vec<String>,
    depth: usize,
) {
    if depth > 3 || out.len() >= MAX_ENTRIES || !seen.insert(rel.to_string()) {
        return;
    }
    let name = read_attr(&dir.join("name"));
    let e_path = dir.join("energy_uj");
    let m_path = dir.join("max_energy_range_uj");
    let energy_uj = read_attr(&e_path);
    let max_energy_range_uj = read_attr(&m_path);
    let enabled = read_opt_trimmed(&dir.join("enabled"));
    let has_zone_files = !matches!(name, ReadVal::Missing) || !matches!(energy_uj, ReadVal::Missing) || !matches!(max_energy_range_uj, ReadVal::Missing);
    if has_zone_files {
        out.push(PowercapZone {
            path: rel.to_string(),
            name,
            energy_uj,
            energy_mode: file_mode_octal(&e_path),
            max_energy_range_uj,
            max_energy_mode: file_mode_octal(&m_path),
            enabled,
        });
    }
    // Also inspect nested subzones if a fixture or sysfs exposes them inside the parent dir.
    let (subs, omitted) = list_filtered_sorted_numeric(dir, |s| s.contains(':'));
    record_truncation(truncated, &format!("powercap/{rel}"), omitted);
    for sub in subs {
        let sub_path = dir.join(&sub);
        if sub_path.is_dir() {
            // In Linux sysfs, `/sys/class/powercap/intel-rapl:0/intel-rapl:0:0` is the same zone as `/sys/class/powercap/intel-rapl:0:0`.
            collect_powercap_dir(&sub_path, &sub, seen, out, truncated, depth + 1);
        }
    }
}

fn probe_hwmon(sys: &Path, truncated: &mut Vec<String>) -> Vec<HwmonChip> {
    let root = sys.join("class/hwmon");
    let mut chips = Vec::new();
    let (dirs, dirs_omitted) = list_filtered_sorted_numeric(&root, |d| d.starts_with("hwmon"));
    record_truncation(truncated, "hwmon", dirs_omitted);
    for dir in dirs {
        let chip_path = root.join(&dir);
        let name = read_attr(&chip_path.join("name"));
        let driver = symlink_basename(&chip_path.join("device/driver"));
        let (label_files, _) = list_filtered_sorted_numeric(&chip_path, |f| f.ends_with("_label"));
        let (sensor_files, sensors_omitted) = list_filtered_sorted_numeric(&chip_path, is_hwmon_sensor_file);
        record_truncation(truncated, &format!("hwmon/{dir}"), sensors_omitted);
        // Map `<prefix><n>` -> label string from `<prefix><n>_label`.
        let mut labels = std::collections::BTreeMap::new();
        for f in &label_files {
            if let Some(stem) = f.strip_suffix("_label")
                && let ReadVal::Ok(lbl) = read_attr(&chip_path.join(f))
            {
                labels.insert(stem.to_string(), lbl);
            }
        }
        let mut entries = Vec::new();
        for f in &sensor_files {
            let stem = f.strip_suffix("_input").or_else(|| f.strip_suffix("_average")).unwrap_or(f);
            let label = labels.get(stem).cloned();
            let value = read_attr(&chip_path.join(f));
            entries.push(HwmonEntry { file: f.clone(), label, value });
        }
        // If there are label files without a matching _input (e.g., disabled channels), still note them if entries is empty.
        if entries.is_empty() {
            for (stem, lbl) in labels {
                entries.push(HwmonEntry { file: format!("{stem}_label"), label: Some(lbl), value: ReadVal::Missing });
            }
        }
        chips.push(HwmonChip { dir, name, driver, entries });
    }
    chips
}

fn probe_thermal(sys: &Path, truncated: &mut Vec<String>) -> Vec<ThermalZone> {
    let root = sys.join("class/thermal");
    let mut zones = Vec::new();
    let (dirs, omitted) = list_filtered_sorted_numeric(&root, |d| d.starts_with("thermal_zone"));
    record_truncation(truncated, "thermal", omitted);
    for dir in dirs {
        let p = root.join(&dir);
        zones.push(ThermalZone { dir, zone_type: read_attr(&p.join("type")), temp: read_attr(&p.join("temp")) });
    }
    zones
}

fn probe_drm(sys: &Path, truncated: &mut Vec<String>) -> Vec<DrmCard> {
    let root = sys.join("class/drm");
    let mut cards = Vec::new();
    let (entries, omitted) = list_filtered_sorted_numeric(&root, |entry| {
        // Match base cards (`card0`, `card1`), skip connectors (`card0-DP-1`).
        entry.strip_prefix("card").is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    });
    record_truncation(truncated, "drm", omitted);
    for entry in entries {
        let dev = root.join(&entry).join("device");
        if !dev.exists() {
            continue;
        }
        cards.push(DrmCard {
            card: entry,
            vendor: read_opt_trimmed(&dev.join("vendor")),
            device: read_opt_trimmed(&dev.join("device")),
            driver: symlink_basename(&dev.join("driver")),
            gpu_busy_percent: read_attr(&dev.join("gpu_busy_percent")),
            vram_used: read_opt_trimmed(&dev.join("mem_info_vram_used")),
            vram_total: read_opt_trimmed(&dev.join("mem_info_vram_total")),
        });
    }
    cards
}

fn probe_platform_gpus(sys: &Path, truncated: &mut Vec<String>) -> Vec<PlatformGpu> {
    let mut out = Vec::new();
    for drv in ["gk20a", "nvgpu"] {
        let base = sys.join("bus/platform/drivers").join(drv);
        if !base.is_dir() {
            continue;
        }
        scan_platform_gpu_dir(&base, drv, "", &mut out, truncated, 0);
    }
    out
}

fn scan_platform_gpu_dir(dir: &Path, driver: &str, rel: &str, out: &mut Vec<PlatformGpu>, truncated: &mut Vec<String>, depth: usize) {
    if depth > 2 || out.len() >= MAX_ENTRIES {
        return;
    }
    let (entries, omitted) = list_filtered_sorted_numeric(dir, |entry| !matches!(entry, "bind" | "unbind" | "uevent" | "module"));
    record_truncation(truncated, &format!("platform/{driver}"), omitted);
    for entry in entries {
        let p = dir.join(&entry);
        let next_rel = if rel.is_empty() { entry.clone() } else { format!("{rel}/{entry}") };
        let load_path = p.join("load");
        if load_path.exists() {
            out.push(PlatformGpu {
                driver: driver.to_string(),
                path: format!("{driver}/{next_rel}/load"),
                mode: file_mode_octal(&load_path),
                load: read_attr(&load_path),
            });
            continue;
        }
        if p.is_dir() {
            scan_platform_gpu_dir(&p, driver, &next_rel, out, truncated, depth + 1);
        }
    }
}

fn probe_power_supplies(sys: &Path, truncated: &mut Vec<String>) -> Vec<PowerSupply> {
    let root = sys.join("class/power_supply");
    let mut out = Vec::new();
    let (names, omitted) = list_filtered_sorted_numeric(&root, |_| true);
    record_truncation(truncated, "power_supply", omitted);
    for name in names {
        let p = root.join(&name);
        if !p.is_dir() {
            continue;
        }
        // Explicitly NEVER read `serial_number`.
        out.push(PowerSupply {
            name,
            ps_type: read_opt_trimmed(&p.join("type")),
            status: read_opt_trimmed(&p.join("status")),
            capacity: read_opt_trimmed(&p.join("capacity")),
            power_now: read_opt_trimmed(&p.join("power_now")),
            voltage_now: read_opt_trimmed(&p.join("voltage_now")),
            current_now: read_opt_trimmed(&p.join("current_now")),
            online: read_opt_trimmed(&p.join("online")),
        });
    }
    out
}

/// Parse `nvidia-smi --query-gpu=index,name,utilization.gpu,temperature.gpu,power.draw,memory.used,memory.total --format=csv,noheader`
/// output and identify which fields report `N/A` / `[N/A]` / `[Not Supported]`.
pub fn parse_nvidia_smi_csv(stdout: &str) -> Vec<NvidiaSmiGpu> {
    let mut gpus = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').map(str::trim).collect();
        if cols.len() < 7 {
            continue;
        }
        let mut na_fields = Vec::new();
        let fields = [("utilization.gpu", cols[2]), ("temperature.gpu", cols[3]), ("power.draw", cols[4]), ("memory.used", cols[5]), ("memory.total", cols[6])];
        for (fname, val) in fields {
            if is_na_field(val) {
                na_fields.push(fname.to_string());
            }
        }
        gpus.push(NvidiaSmiGpu {
            index: cols[0].to_string(),
            name: cols[1].to_string(),
            util_gpu: cols[2].to_string(),
            temp_gpu: cols[3].to_string(),
            power_draw: cols[4].to_string(),
            mem_used: cols[5].to_string(),
            mem_total: cols[6].to_string(),
            na_fields,
        });
    }
    gpus
}

fn is_na_field(val: &str) -> bool {
    let low = val.trim().to_ascii_lowercase();
    low.is_empty() || low == "n/a" || low == "[n/a]" || low.contains("not supported") || low.contains("n/a")
}

/// Probe `nvidia-smi` (bounded 3s timeout) and NVML shared library presence.
#[cfg(any(target_os = "linux", windows))]
pub fn probe_nvidia_smi_live() -> NvidiaSmiProbe {
    let nvml_lib_found = nvml_library_present();
    let args = ["--query-gpu=index,name,utilization.gpu,temperature.gpu,power.draw,memory.used,memory.total", "--format=csv,noheader"];
    match super::run_cmd_bounded("nvidia-smi", &args, Duration::from_secs(3)) {
        Ok(out) if out.success => {
            let gpus = parse_nvidia_smi_csv(&out.stdout);
            NvidiaSmiProbe { nvml_lib_found, smi_available: true, error: None, gpus }
        }
        Ok(out) => {
            let msg = if !out.stderr.trim().is_empty() {
                out.stderr.trim().to_string()
            } else if !out.stdout.trim().is_empty() {
                out.stdout.trim().to_string()
            } else {
                format!("exited with status {:?}", out.status_code)
            };
            NvidiaSmiProbe { nvml_lib_found, smi_available: true, error: Some(msg), gpus: Vec::new() }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => NvidiaSmiProbe { nvml_lib_found, smi_available: false, error: None, gpus: Vec::new() },
        Err(e) => NvidiaSmiProbe { nvml_lib_found, smi_available: false, error: Some(e.to_string()), gpus: Vec::new() },
    }
}

#[cfg(any(target_os = "linux", windows))]
fn nvml_library_present() -> bool {
    #[cfg(target_os = "linux")]
    {
        for p in [
            "/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
            "/usr/lib/aarch64-linux-gnu/libnvidia-ml.so.1",
            "/usr/lib64/libnvidia-ml.so.1",
            "/usr/lib/libnvidia-ml.so.1",
        ] {
            if Path::new(p).exists() {
                return true;
            }
        }
        // SAFETY: dlopen/dlclose of standard library name; read-only availability check.
        let h = unsafe { libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_LAZY) };
        if !h.is_null() {
            unsafe { libc::dlclose(h) };
            return true;
        }
        false
    }
    #[cfg(windows)]
    {
        Path::new(r"C:\Windows\System32\nvml.dll").exists()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        false
    }
}

/// Run live raw hardware probes for the current operating system.
pub fn probe_live() -> HardwareProbe {
    #[cfg(target_os = "linux")]
    {
        let smi = probe_nvidia_smi_live();
        let include_smi = smi.smi_available || smi.nvml_lib_found || smi.error.is_some();
        let linux = probe_linux_at(&SysRoot::live(), include_smi.then_some(smi));
        HardwareProbe { skipped_reason: None, linux: Some(linux), macos: None, windows: None }
    }
    #[cfg(target_os = "macos")]
    {
        HardwareProbe { skipped_reason: None, linux: None, macos: Some(probe_macos_live()), windows: None }
    }
    #[cfg(windows)]
    {
        HardwareProbe { skipped_reason: None, linux: None, macos: None, windows: Some(probe_windows_live()) }
    }
}

#[cfg(target_os = "macos")]
fn probe_macos_live() -> MacProbe {
    let sysctl_str = |name: &str| -> Option<String> {
        super::run_cmd_bounded("sysctl", &["-n", name], Duration::from_secs(2))
            .ok()
            .filter(|o| o.success)
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let sysctl_u32 = |name: &str| sysctl_str(name).and_then(|s| s.parse::<u32>().ok());
    let sysctl_u64 = |name: &str| sysctl_str(name).and_then(|s| s.parse::<u64>().ok());

    let sw_vers = |flag: &str| -> Option<String> {
        super::run_cmd_bounded("sw_vers", &[flag], Duration::from_secs(2))
            .ok()
            .filter(|o| o.success)
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
    };

    let helper_socket = crate::macos_helper::socket_path();
    let helper_socket_exists = Path::new(&helper_socket).exists();
    let helper_active = crate::macos_helper::probe_path(&helper_socket);
    let helper_plist_exists = Path::new("/Library/LaunchDaemons/com.theontho.bedside-helper.plist").exists();

    // Probe AppleSMC (read-only, no root needed)
    let (smc_available, smc_key_count, smc_fan_count, smc_has_pstr, smc_error) = match crate::collect::darwin::Smc::open() {
        Some(smc) => {
            let key_count = smc.key_count();
            let fnum_key = u32::from_be_bytes(*b"FNum");
            let fan_count = smc.key_info(fnum_key).and_then(|info| smc.read_value(fnum_key, info)).map(|v| v.round().max(0.0) as usize).unwrap_or(0);
            let pstr_key = u32::from_be_bytes(*b"PSTR");
            let has_pstr = smc.key_info(pstr_key).is_some();
            (true, key_count, fan_count, has_pstr, None)
        }
        None => (false, 0, 0, false, Some("AppleSMC user client unavailable".to_string())),
    };

    // Probe IOReport (read-only)
    let (ioreport_available, ioreport_energy_channels, ioreport_gpu_channels, ioreport_error) = probe_macos_ioreport();

    // Probe IOHID temperature sensors availability
    let iohid_available = crate::collect::darwin::Hid::load().is_some();

    // Check AppleSmartBattery presence via IOKit
    let battery_present = macos_battery_present();

    MacProbe {
        model: sysctl_str("hw.model"),
        chip: sysctl_str("machdep.cpu.brand_string"),
        physical_cores: sysctl_u32("hw.physicalcpu"),
        logical_cores: sysctl_u32("hw.logicalcpu").or_else(|| sysctl_u32("hw.ncpu")),
        mem_bytes: sysctl_u64("hw.memsize"),
        os_product: sw_vers("-productName"),
        os_version: sw_vers("-productVersion"),
        os_build: sw_vers("-buildVersion"),
        kernel_release: sysctl_str("kern.osrelease"),
        helper_socket,
        helper_socket_exists,
        helper_active,
        helper_plist_exists,
        smc_available,
        smc_key_count,
        smc_fan_count,
        smc_has_pstr,
        smc_error,
        ioreport_available,
        ioreport_energy_channels,
        ioreport_gpu_channels,
        ioreport_error,
        iohid_available,
        battery_present,
    }
}

#[cfg(target_os = "macos")]
fn probe_macos_ioreport() -> (bool, usize, usize, Option<String>) {
    use crate::collect::darwin as d;
    let Some(r) = d::IOReport::load() else {
        return (false, 0, 0, Some("libIOReport.dylib failed to load".to_string()));
    };
    let count_group = |group: &str| -> usize {
        let g = d::cfstr(group);
        // SAFETY: IOReportCopyChannelsInGroup returns a +1 CFDictionaryRef (or null).
        let dict = unsafe { (r.copy_channels_in_group)(g.ptr(), std::ptr::null(), 0, 0, 0) };
        let Some(dict_cf) = d::Cf::new(dict) else { return 0 };
        let key = d::cfstr("IOReportChannels");
        // SAFETY: CFDictionaryGetValue borrows the array value.
        let arr = unsafe { d::CFDictionaryGetValue(dict_cf.ptr(), key.ptr()) };
        if arr.is_null() {
            return 0;
        }
        // SAFETY: `arr` is a CFArrayRef from IOReportChannels.
        unsafe { d::CFArrayGetCount(arr) }.max(0) as usize
    };
    let energy = count_group("Energy Model");
    let gpu = count_group("GPU Stats");
    (true, energy, gpu, None)
}

#[cfg(target_os = "macos")]
fn macos_battery_present() -> bool {
    use crate::collect::darwin as d;
    // SAFETY: IOServiceMatching / IOServiceGetMatchingService with static C string.
    let svc = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AppleSmartBattery".as_ptr())) };
    if svc != 0 {
        d::IOObjectRelease(svc);
        return true;
    }
    false
}

#[cfg(windows)]
fn probe_windows_live() -> WinProbe {
    let smi = probe_nvidia_smi_live();
    let include_smi = smi.smi_available || smi.nvml_lib_found || smi.error.is_some();
    let os_version = super::run_cmd_bounded("cmd", &["/C", "ver"], Duration::from_secs(2))
        .ok()
        .filter(|o| o.success)
        .map(|o| o.stdout.trim().to_string())
        .filter(|s| !s.is_empty());
    let cpu_model = std::env::var("PROCESSOR_IDENTIFIER").ok().filter(|s| !s.is_empty());
    let logical_cores = std::thread::available_parallelism().ok().map(|n| n.get() as u32);
    let mut notes = Vec::new();
    notes.push("Windows sensor/temperature/fan telemetry depends on driver/WMI/NVML exposure".to_string());
    WinProbe { os_version, cpu_model, logical_cores, battery_present: None, ac_line_status: None, nvidia_smi: include_smi.then_some(smi), notes }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    fn put(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, text).unwrap();
    }

    // Uses `intel-rapl:0` directory names, which Windows forbids (`:` in paths).
    #[cfg(unix)]
    #[test]
    fn probes_xeon_d_rapl_dram_and_eacces_fixture() {
        let tmp = TmpDir::new("diag-xeon");
        let root = SysRoot::under(&tmp.0);
        put(&tmp.0, "sys/devices/virtual/dmi/id/sys_vendor", "Supermicro\n");
        put(&tmp.0, "sys/devices/virtual/dmi/id/board_name", "X10SDV-4C-TLN2F\n");
        put(&tmp.0, "sys/devices/virtual/dmi/id/product_name", "SYS-5028D-TN4T\n");
        // Serial must NEVER be read even if present!
        put(&tmp.0, "sys/devices/virtual/dmi/id/board_serial", "SECRET-BOARD-SERIAL-999\n");

        put(&tmp.0, "sys/class/powercap/intel-rapl:0/name", "package-0\n");
        put(&tmp.0, "sys/class/powercap/intel-rapl:0/energy_uj", "123456789\n");
        put(&tmp.0, "sys/class/powercap/intel-rapl:0/max_energy_range_uj", "262143328850\n");
        put(&tmp.0, "sys/class/powercap/intel-rapl:0:0/name", "dram\n");
        put(&tmp.0, "sys/class/powercap/intel-rapl:0:0/energy_uj", "4567890\n");
        put(&tmp.0, "sys/class/powercap/intel-rapl:0:0/max_energy_range_uj", "65712999613\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Simulate root-only 0000/0400 EACCES when running unprivileged (skip mode 0000 check if root).
            if crate::sys::uid() != 0 {
                fs::set_permissions(tmp.0.join("sys/class/powercap/intel-rapl:0/energy_uj"), fs::Permissions::from_mode(0o000)).unwrap();
                fs::set_permissions(tmp.0.join("sys/class/powercap/intel-rapl:0:0/energy_uj"), fs::Permissions::from_mode(0o000)).unwrap();
            }
        }

        let probe = probe_linux_at(&root, None);
        // Restore permissions so TmpDir cleanup always succeeds.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(tmp.0.join("sys/class/powercap/intel-rapl:0/energy_uj"), fs::Permissions::from_mode(0o644));
            let _ = fs::set_permissions(tmp.0.join("sys/class/powercap/intel-rapl:0:0/energy_uj"), fs::Permissions::from_mode(0o644));
        }

        assert_eq!(probe.dmi.sys_vendor.as_deref(), Some("Supermicro"));
        assert_eq!(probe.dmi.board_name.as_deref(), Some("X10SDV-4C-TLN2F"));
        assert_eq!(probe.powercap.len(), 2);
        assert_eq!(probe.powercap[0].path, "intel-rapl:0");
        assert_eq!(probe.powercap[0].name.as_ok(), Some("package-0"));
        assert_eq!(probe.powercap[1].path, "intel-rapl:0:0");
        assert_eq!(probe.powercap[1].name.as_ok(), Some("dram"));
        #[cfg(unix)]
        if crate::sys::uid() != 0 {
            assert!(probe.powercap[0].energy_uj.is_permission_denied());
            assert!(probe.powercap[1].energy_uj.is_permission_denied());
        }
    }

    #[test]
    fn probes_jetson_agx_orin_fixture() {
        let tmp = TmpDir::new("diag-orin");
        let root = SysRoot::under(&tmp.0);
        // Device tree identity
        fs::create_dir_all(tmp.0.join("proc/device-tree")).unwrap();
        fs::write(tmp.0.join("proc/device-tree/model"), b"NVIDIA Jetson AGX Orin Developer Kit\0").unwrap();
        fs::write(tmp.0.join("proc/device-tree/compatible"), b"nvidia,p3737-0000+p3701-0005\0nvidia,tegra234\0").unwrap();

        // INA3221 volt/curr rails without watt inputs
        put(&tmp.0, "sys/class/hwmon/hwmon2/name", "ina3221\n");
        put(&tmp.0, "sys/class/hwmon/hwmon2/in1_label", "VDD_GPU_SOC\n");
        put(&tmp.0, "sys/class/hwmon/hwmon2/in1_input", "5000\n");
        put(&tmp.0, "sys/class/hwmon/hwmon2/curr1_input", "880\n");
        put(&tmp.0, "sys/class/hwmon/hwmon2/in2_label", "VDD_CPU_CV\n");
        put(&tmp.0, "sys/class/hwmon/hwmon2/in2_input", "5000\n");
        put(&tmp.0, "sys/class/hwmon/hwmon2/curr2_input", "420\n");

        // pwm_tach fan
        put(&tmp.0, "sys/class/hwmon/hwmon1/name", "pwm_tach\n");
        put(&tmp.0, "sys/class/hwmon/hwmon1/rpm", "1850\n");

        // Named thermal zones
        put(&tmp.0, "sys/class/thermal/thermal_zone4/type", "gpu-thermal\n");
        put(&tmp.0, "sys/class/thermal/thermal_zone4/temp", "41500\n");
        put(&tmp.0, "sys/class/thermal/thermal_zone6/type", "cpu-thermal\n");
        put(&tmp.0, "sys/class/thermal/thermal_zone6/temp", "44200\n");

        // nvgpu platform driver load
        put(&tmp.0, "sys/bus/platform/drivers/nvgpu/17000000.ga10b/load", "340\n");

        // nvidia-smi reporting [N/A] on Jetson
        let smi_csv = "0, Orin (nvgpu), [N/A], 41, [N/A], [N/A], [N/A]\n";
        let smi = NvidiaSmiProbe { nvml_lib_found: true, smi_available: true, error: None, gpus: parse_nvidia_smi_csv(smi_csv) };

        let probe = probe_linux_at(&root, Some(smi));
        assert_eq!(probe.device_tree.model.as_deref(), Some("NVIDIA Jetson AGX Orin Developer Kit"));
        assert_eq!(probe.device_tree.compatible, ["nvidia,p3737-0000+p3701-0005", "nvidia,tegra234"]);
        assert_eq!(probe.hwmon.len(), 2);
        assert_eq!(probe.hwmon[0].name.as_ok(), Some("pwm_tach"));
        assert_eq!(probe.hwmon[0].entries[0].file, "rpm");
        assert_eq!(probe.hwmon[0].entries[0].value.as_ok(), Some("1850"));
        assert_eq!(probe.hwmon[1].name.as_ok(), Some("ina3221"));
        assert!(probe.hwmon[1].entries.iter().any(|e| e.file == "in1_input" && e.label.as_deref() == Some("VDD_GPU_SOC")));
        assert!(probe.hwmon[1].entries.iter().any(|e| e.file == "curr1_input"));
        assert_eq!(probe.thermal_zones.len(), 2);
        assert_eq!(probe.thermal_zones[0].zone_type.as_ok(), Some("gpu-thermal"));
        assert_eq!(probe.thermal_zones[1].zone_type.as_ok(), Some("cpu-thermal"));
        assert_eq!(probe.platform_gpus.len(), 1);
        assert_eq!(probe.platform_gpus[0].path, "nvgpu/17000000.ga10b/load");
        assert_eq!(probe.platform_gpus[0].load.as_ok(), Some("340"));
        let smi_gpu = &probe.nvidia_smi.as_ref().unwrap().gpus[0];
        assert_eq!(smi_gpu.na_fields, ["utilization.gpu", "power.draw", "memory.used", "memory.total"]);
    }

    #[test]
    fn probes_drm_gk20a_power_supply_and_distro_fixtures() {
        let tmp = TmpDir::new("diag-drm");
        let root = SysRoot::under(&tmp.0);
        put(&tmp.0, "etc/os-release", "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nPRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n");
        put(&tmp.0, "proc/sys/kernel/osrelease", "6.8.0-45-generic\n");
        put(
            &tmp.0,
            "proc/cpuinfo",
            "processor\t: 0\nmodel name\t: AMD Ryzen 9 7950X\nphysical id\t: 0\ncore id\t\t: 0\n\nprocessor\t: 1\nmodel name\t: AMD Ryzen 9 7950X\nphysical id\t: 0\ncore id\t\t: 0\n\nprocessor\t: 2\nmodel name\t: AMD Ryzen 9 7950X\nphysical id\t: 0\ncore id\t\t: 1\n",
        );

        // DRM card0 (and a connector card0-DP-1 that must be skipped)
        put(&tmp.0, "sys/class/drm/card0/device/vendor", "0x1002\n");
        put(&tmp.0, "sys/class/drm/card0/device/device", "0x744c\n");
        put(&tmp.0, "sys/class/drm/card0/device/gpu_busy_percent", "47\n");
        put(&tmp.0, "sys/class/drm/card0/device/mem_info_vram_used", "2147483648\n");
        put(&tmp.0, "sys/class/drm/card0/device/mem_info_vram_total", "25769803776\n");
        put(&tmp.0, "sys/class/drm/card0-DP-1/status", "connected\n");
        #[cfg(unix)]
        {
            fs::create_dir_all(tmp.0.join("sys/bus/pci/drivers/amdgpu")).unwrap();
            std::os::unix::fs::symlink(tmp.0.join("sys/bus/pci/drivers/amdgpu"), tmp.0.join("sys/class/drm/card0/device/driver")).unwrap();
        }

        // Legacy Tegra gk20a platform driver
        put(&tmp.0, "sys/bus/platform/drivers/gk20a/host1x/57000000.gpu/load", "120\n");

        // Power supply Battery + AC (and serial_number which must NOT be read)
        put(&tmp.0, "sys/class/power_supply/BAT0/type", "Battery\n");
        put(&tmp.0, "sys/class/power_supply/BAT0/status", "Discharging\n");
        put(&tmp.0, "sys/class/power_supply/BAT0/capacity", "82\n");
        put(&tmp.0, "sys/class/power_supply/BAT0/power_now", "14500000\n");
        put(&tmp.0, "sys/class/power_supply/BAT0/voltage_now", "11400000\n");
        put(&tmp.0, "sys/class/power_supply/BAT0/current_now", "1271000\n");
        put(&tmp.0, "sys/class/power_supply/BAT0/serial_number", "SECRET-BAT-SERIAL\n");
        put(&tmp.0, "sys/class/power_supply/AC/type", "Mains\n");
        put(&tmp.0, "sys/class/power_supply/AC/online", "0\n");

        assert_eq!(read_linux_distro(&root).as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(read_linux_kernel(&root).as_deref(), Some("6.8.0-45-generic"));
        assert_eq!(read_linux_cpuinfo(&root), (Some("AMD Ryzen 9 7950X".into()), Some(3), Some(2)));

        let probe = probe_linux_at(&root, None);
        assert_eq!(probe.drm_cards.len(), 1);
        assert_eq!(probe.drm_cards[0].card, "card0");
        assert_eq!(probe.drm_cards[0].vendor.as_deref(), Some("0x1002"));
        assert_eq!(probe.drm_cards[0].gpu_busy_percent.as_ok(), Some("47"));
        #[cfg(unix)]
        assert_eq!(probe.drm_cards[0].driver.as_deref(), Some("amdgpu"));
        assert_eq!(probe.platform_gpus.len(), 1);
        assert_eq!(probe.platform_gpus[0].path, "gk20a/host1x/57000000.gpu/load");
        assert_eq!(probe.power_supplies.len(), 2);
        let bat = probe.power_supplies.iter().find(|p| p.name == "BAT0").unwrap();
        assert_eq!(bat.ps_type.as_deref(), Some("Battery"));
        assert_eq!(bat.capacity.as_deref(), Some("82"));
    }

    #[test]
    fn filters_entries_before_truncating_and_records_truncation() {
        let tmp = TmpDir::new("diag-trunc");
        let root = SysRoot::under(&tmp.0);
        // 70 cooling_device* entries must NOT displace thermal_zone0
        for i in 0..70 {
            put(&tmp.0, &format!("sys/class/thermal/cooling_device{i}/type"), "Processor\n");
        }
        put(&tmp.0, "sys/class/thermal/thermal_zone0/type", "x86_pkg_temp\n");
        put(&tmp.0, "sys/class/thermal/thermal_zone0/temp", "45000\n");

        // 70 unrelated hwmon attributes + 66 temp*_input files -> sensor files preserved and truncation reported
        put(&tmp.0, "sys/class/hwmon/hwmon0/name", "nct6775\n");
        for i in 0..70 {
            put(&tmp.0, &format!("sys/class/hwmon/hwmon0/alarm_dummy_{i}"), "0\n");
        }
        for i in 1..=66 {
            put(&tmp.0, &format!("sys/class/hwmon/hwmon0/temp{i}_input"), "40000\n");
        }

        let probe = probe_linux_at(&root, None);
        assert_eq!(probe.thermal_zones.len(), 1);
        assert_eq!(probe.thermal_zones[0].dir, "thermal_zone0");
        assert_eq!(probe.hwmon.len(), 1);
        assert_eq!(probe.hwmon[0].entries.len(), MAX_ENTRIES);
        assert!(probe.truncated.iter().any(|t| t.contains("hwmon/hwmon0") && t.contains("truncated 2")), "{:?}", probe.truncated);
    }
}

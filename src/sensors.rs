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

/// Group of an hwmon chip by its driver name.
pub fn chip_group(name: &str) -> &'static str {
    let sw = |p: &str| name.starts_with(p);
    match name {
        "k10temp" | "zenpower" | "coretemp" | "cpu_thermal" | "amd_energy" | "zenergy" => return "cpu",
        "amdgpu" | "radeon" | "nouveau" | "i915" | "xe" => return "gpu",
        "nvme" | "drivetemp" => return "drives",
        "spd5118" | "jc42" => return "memory",
        "battery" => return "battery",
        "gigabyte_wmi" | "dell_smm" | "thinkpad" => return "board",
        _ => {}
    }
    if sw("x86_pkg") {
        return "cpu";
    }
    if sw("BAT") {
        return "battery";
    }
    if sw("nct") || sw("it8") || sw("w83") || sw("f71") || sw("asus") || sw("applesmc") {
        return "board";
    }
    "other"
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
    pub scan_ns: u64,
    read_ns: u64,
    slow_ns: u64,
}

impl Default for Hwmon {
    fn default() -> Self {
        Hwmon { root: "/sys/class/hwmon".into(), items: Vec::new(), orin: None, ina_power: None, scan_ns: 0, read_ns: 0, slow_ns: 0 }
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
    /// directory of the Raspberry Pi firmware voltage monitor
    pub rpi_volt: Option<String>,
}

/// hwmonN entries of `root` in numeric order, so order-dependent names
/// (nvme fallbacks) are stable.
fn hwmon_dirs(root: &str) -> Vec<String> {
    let mut names: Vec<String> = crate::sys::list_dir(root).into_iter().take(64).map(|n| crate::sys::str_prefix(&n, 15).to_string()).collect();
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

/// The temperature sources an hwmon tree (/sys/class/hwmon) offers now.
/// A device that went away is not listed; one that came back under a new
/// hwmonN is listed with its new path.
pub fn temp_sources(root: &str) -> TempSources {
    let mut out = TempSources::default();
    let mut nvme_n = 0;
    let chips: Vec<(String, String)> = hwmon_dirs(root).into_iter().filter_map(|hw| Some((read_trim(&format!("{root}/{hw}/name"))?, hw))).collect();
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
            let label = match read_trim(&format!("{dir}/{pre}{n}_label")) {
                Some(l) if !l.is_empty() => format!("{chip} {l}"),
                Some(_) => chip.clone(),
                None => format!("{chip} {pre}{n}"),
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

    /// The first power_supply of type Battery under `root` that reports a
    /// charge or a state, opened, with its reading.
    pub fn find_at(root: &str) -> Option<(BatteryFile, Battery)> {
        crate::sys::list_dir(root).into_iter().find_map(|name| {
            if read_trim(&format!("{root}/{name}/type"))? != "Battery" {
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

/// Three-tier human-friendly naming for Apple Silicon SMC keys:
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

/// Group and three-tier display label of an Apple Silicon SMC key.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn smc_describe(key: &[u8]) -> Option<(&'static str, SmcLabel)> {
    use SmcLabel::{Exact, Family, Raw};
    if key.len() != 4 {
        return None;
    }
    let k1 = key[1];
    match key[0] {
        b'T' => {
            if let Some(exact) = match key {
                b"TCMb" => Some(("cpu", Exact("CPU Average"))),
                b"TVDC" => Some(("cpu", Exact("CPU Die"))),
                b"TVDE" => Some(("cpu", Exact("Efficiency Cluster"))),
                b"TVDP" => Some(("cpu", Exact("Performance Cluster"))),
                b"TVDG" => Some(("gpu", Exact("GPU Die"))),
                b"TVDA" => Some(("soc", Exact("Neural Engine"))),
                b"TVD0" => Some(("soc", Exact("Chip Peak"))),
                b"TVS0" => Some(("soc", Exact("SoC Average"))),
                b"TSCB" => Some(("soc", Exact("SoC Main"))),
                b"TSCD" => Some(("soc", Exact("SoC Die"))),
                b"THSP" => Some(("drives", Exact("SSD Proximity"))),
                b"TVNS" => Some(("drives", Exact("SSD NAND Average"))),
                b"Ts0P" => Some(("other", Exact("Palm Rest"))),
                b"TPMP" => Some(("other", Exact("Power Manager Package"))),
                b"TPSD" => Some(("other", Exact("Power Supply"))),
                b"TPSP" => Some(("other", Exact("Power Supply Proximity"))),
                b"TMVR" => Some(("other", Exact("Main Voltage Regulator"))),
                b"TIED" => Some(("other", Exact("I/O Controller"))),
                b"TUVS" => Some(("other", Exact("USB-C Controller"))),
                b"TW0P" => Some(("other", Exact("Wi-Fi"))),
                b"TT0P" => Some(("other", Exact("Thunderbolt"))),
                _ => None,
            } {
                return Some(exact);
            }
            if &key[1..3] == b"VN" {
                return Some(("drives", Family("SSD NAND")));
            }
            if &key[1..3] == b"PD" {
                return Some(("other", Family("Power Manager")));
            }
            if &key[1..3] == b"RD" {
                return Some(("other", Family("Aux Power Manager")));
            }
            if &key[1..3] == b"fC" {
                return Some(("other", Family("Fan Intake")));
            }
            Some(match k1 {
                b'p' => ("cpu", Family("Performance Core")),
                b'e' => ("cpu", Family("Efficiency Core")),
                b'C' => ("cpu", Family("CPU Sensor")),
                b'g' | b'G' => ("gpu", Family("GPU Core")),
                b'm' => ("memory", Family("Memory")),
                b's' | b'S' => ("soc", Family("SoC Sensor")),
                b'B' => ("battery", Family("Battery")),
                b'H' => ("drives", Family("SSD")),
                b'N' => ("drives", Family("SSD NAND")),
                b'T' => ("other", Family("Thunderbolt")),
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

/// An M1-family chip, by its brand string ("Apple M1 Pro").
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn is_m1_family(cpu_name: &str) -> bool {
    cpu_name == "Apple M1" || cpu_name.starts_with("Apple M1 ")
}

/// [`smc_describe`], with the M1 family's core sensors named as Performance /
/// Efficiency cores and its other `Tp` keys as plain CPU sensors.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn smc_describe_on(key: &[u8], m1: bool) -> Option<(&'static str, SmcLabel)> {
    let g = smc_describe(key)?;
    if m1 && key[0] == b'T' && key[1] == b'p' {
        let fam = match M1_CORE_KEYS.iter().find(|(k, _)| k[..] == *key).map(|&(_, l)| l) {
            Some("E-core") => "Efficiency Core",
            Some("P-core") => "Performance Core",
            _ => "CPU Sensor",
        };
        return Some(("cpu", SmcLabel::Family(fam)));
    }
    Some(g)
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

/// Common PMU buck / LDO naming for `P*`, `V*`, and `I*` SMC rail keys.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn smc_pmu_rail_label(key: &[u8]) -> SmcLabel {
    match (key[1], key[3]) {
        (b'P', b'b') => SmcLabel::Family("Power Manager Buck"),
        (b'P', b'l') => SmcLabel::Family("Power Manager LDO"),
        (b'R', b'b') => SmcLabel::Family("Aux Power Rail"),
        (b'R', b'l') => SmcLabel::Family("Aux Power LDO"),
        _ => SmcLabel::Raw,
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn smc_power_label(key: &[u8]) -> SmcLabel {
    const NAMES: [(&[u8], &str); 17] = [
        (b"PSTR", "System Total"),
        (b"PDTR", "DC Input"),
        (b"PD0R", "DC Input Rail"),
        (b"PPBR", "Battery"),
        (b"PDBR", "Display Backlight"),
        (b"PBwo", "Display Backlight"),
        (b"PHPC", "Chip Package"),
        (b"PPSM", "Chip Package Avg"),
        (b"PHPM", "Platform Baseline"),
        (b"PPMR", "SoC Main Rail"),
        (b"PPSR", "SSD Rail"),
        (b"PO5R", "5V Rail"),
        (b"PMVC", "Main 3.8V Bus"),
        (b"PN00", "NAND Storage"),
        (b"PUTC", "USB-C Ports"),
        (b"PUFC", "USB-C Front"),
        (b"PURC", "USB-C Rear"),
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
    const NAMES: [(&[u8], &str); 4] = [(b"VD0R", "DC Input"), (b"VMVC", "Main 3.8V Bus"), (b"VSPC", "SoC 3.8V Rail"), (b"VRTC", "Clock Battery (RTC)")];
    if let Some((_, name)) = NAMES.iter().find(|n| n.0 == key) {
        return SmcLabel::Exact(name);
    }
    smc_pmu_rail_label(key)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn smc_current_label(key: &[u8]) -> SmcLabel {
    const NAMES: [(&[u8], &str); 7] = [
        (b"ID0R", "DC Input"),
        (b"IMVC", "Main 3.8V Bus"),
        (b"IO5R", "5V Rail"),
        (b"IPMR", "SoC Main Rail"),
        (b"IPSR", "SSD Rail"),
        (b"IUFC", "USB-C Front"),
        (b"IURC", "USB-C Rear"),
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
        assert_eq!(chip_group("iwlwifi_1"), "other");
        assert_eq!(chip_group("acpitz"), "other");
        assert!(!plausible(Kind::Temp, 0.0) && plausible(Kind::Temp, 45.0) && !plausible(Kind::Temp, -273.0));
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
        put("AC/type", "Mains\n");
        put("AC/uevent", "POWER_SUPPLY_ONLINE=0\n");
        put("BAT0/type", "Battery\n");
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
        use SmcLabel::{Exact, Family, Raw};
        assert_eq!(smc_describe(b"Tp01"), Some(("cpu", Family("Performance Core"))));
        assert_eq!(smc_describe(b"Te05"), Some(("cpu", Family("Efficiency Core"))));
        assert_eq!(smc_describe(b"Tg0D"), Some(("gpu", Family("GPU Core"))));
        assert_eq!(smc_describe(b"Ts0P"), Some(("other", Exact("Palm Rest"))));
        assert_eq!(smc_describe(b"PSTR"), Some(("power", Exact("System Total"))));
        assert_eq!(smc_describe(b"PHPC"), Some(("power", Exact("Chip Package"))));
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
        assert_eq!(smc_describe(b"VRTC"), Some(("voltage", Exact("Clock Battery (RTC)"))));
        assert_eq!(smc_describe(b"VP7l"), Some(("voltage", Family("Power Manager LDO"))));
        assert_eq!(smc_describe(b"IPMR"), Some(("current", Exact("SoC Main Rail"))));
        assert_eq!(smc_describe(b"IR8b"), Some(("current", Family("Aux Power Rail"))));
        assert_eq!(smc_describe(b"TX9Z"), Some(("other", Raw)));
        assert_eq!(Raw.as_str(), "");
        assert!(smc_describe(b"F0Ac").is_none() && smc_describe(b"Tp0").is_none());

        // M1 family: cores by iStat's map, other Tp keys plain CPU sensors
        assert_eq!(smc_describe_on(b"Tp09", true), Some(("cpu", Family("Efficiency Core"))));
        assert_eq!(smc_describe_on(b"Tp0b", true), Some(("cpu", Family("Performance Core"))));
        assert_eq!(smc_describe_on(b"Tp02", true), Some(("cpu", Family("CPU Sensor"))));
        assert_eq!(smc_describe_on(b"Tp02", false), Some(("cpu", Family("Performance Core"))));
        assert_eq!(smc_describe_on(b"Tg05", true), smc_describe(b"Tg05"));
        assert!(is_m1_family("Apple M1") && is_m1_family("Apple M1 Pro") && !is_m1_family("Apple M10") && !is_m1_family("Apple M2 Max"));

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
}

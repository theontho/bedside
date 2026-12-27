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

/// Raw parsed fields from either `/sys/class/power_supply/<BAT>/uevent` or
/// individual sysfs attribute files.
#[derive(Default)]
pub(super) struct RawBattery<'a> {
    pub status: &'a str,
    pub pct: Option<f64>,
    pub cycles: Option<f64>,
    pub full_wh: Option<f64>,
    pub design_wh: Option<f64>,
    pub en_now: Option<f64>,
    pub full_mah: Option<f64>,
    pub design_mah: Option<f64>,
    pub ch_now: Option<f64>,
    pub power_w: Option<f64>,
    pub current_a: Option<f64>,
    pub volts: Option<f64>,
    pub temp: Option<f64>,
}

/// Assemble a `Battery` from parsed fields, returning `None` when the battery
/// reports neither a charge percentage nor a recognized state.
pub(super) fn build_battery(raw: RawBattery<'_>) -> Option<Battery> {
    let state = match raw.status {
        "Charging" => "charging",
        "Discharging" => "discharging",
        "Full" => "full",
        "Not charging" => "not charging",
        _ => "",
    };
    if state.is_empty() && raw.pct.is_none() {
        return None;
    }
    let mut b = Battery {
        pct: raw.pct,
        state,
        cycles: raw.cycles,
        full_wh: raw.full_wh,
        design_wh: raw.design_wh,
        full_mah: raw.full_mah,
        design_mah: raw.design_mah,
        volts: raw.volts,
        temp: raw.temp,
        ..Battery::default()
    };
    let sign = if b.state == "discharging" { -1.0 } else { 1.0 };
    let mut pw = raw.power_w;
    if pw.is_none()
        && let (Some(a), Some(v)) = (raw.current_a, b.volts)
    {
        pw = Some(a * v);
    }
    if let Some(p) = pw {
        b.watts = Some(sign * f64::abs(p));
    }
    if let Some(a) = raw.current_a {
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
        if let Some(e) = raw.en_now {
            let full = b.full_wh.unwrap_or(e);
            b.minutes = Some(60.0 * (if w < 0.0 { e } else { (full - e).max(0.0) }) / w.abs());
        } else if let (Some(q), Some(a)) = (raw.ch_now, b.amps)
            && a.abs() > 0.001
        {
            let full = b.full_mah.unwrap_or(q);
            b.minutes = Some(60.0 * (if a < 0.0 { q } else { (full - q).max(0.0) }) / 1000.0 / a.abs());
        }
    }
    Some(b)
}

/// Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines).
pub fn parse_uevent(text: &str) -> Battery {
    let mut raw = RawBattery::default();
    for line in text.split('\n') {
        let Some((k, v)) = line.split_once('=') else { continue };
        let Some(k) = k.strip_prefix("POWER_SUPPLY_") else { continue };
        let num = || v.parse::<f64>().ok();
        let div = |d: f64| num().map(|y| y / d);
        match k {
            "STATUS" => raw.status = v,
            "CAPACITY" => raw.pct = num(),
            "CYCLE_COUNT" => raw.cycles = num(),
            "ENERGY_FULL" => raw.full_wh = div(1e6),
            "ENERGY_FULL_DESIGN" => raw.design_wh = div(1e6),
            "ENERGY_NOW" => raw.en_now = div(1e6),
            "CHARGE_FULL" => raw.full_mah = div(1e3),
            "CHARGE_FULL_DESIGN" => raw.design_mah = div(1e3),
            "CHARGE_NOW" => raw.ch_now = div(1e3),
            "POWER_NOW" => raw.power_w = div(1e6),
            "CURRENT_NOW" => raw.current_a = div(1e6),
            "VOLTAGE_NOW" => raw.volts = div(1e6),
            "TEMP" => raw.temp = div(10.0),
            _ => {}
        }
    }
    build_battery(raw).unwrap_or_default()
}

mod battery;
mod hwmon;
mod smc;

#[cfg(any(target_os = "linux", test))]
pub use battery::*;
#[cfg(any(target_os = "linux", test))]
pub use hwmon::*;
#[cfg(any(target_os = "macos", test))]
pub use smc::*;

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn smc_key_groups() {
        use SmcChip::{AppleOther, Intel, M1, M5, M6};
        use SmcLabel::{Named, Raw};
        for (cpu, want) in [
            ("Apple M1", M1),
            ("Apple M1 Pro", M1),
            ("Apple M2 Max", AppleOther),
            ("Apple M5 Pro", M5),
            ("Apple M6", M6),
            ("Apple M10", AppleOther),
            ("Intel(R) Core(TM) i9-9980HK", Intel),
        ] {
            assert_eq!(SmcChip::from_cpu(cpu), want, "{cpu}");
        }

        // Spot-check key families, ignored calibration/limit keys, and Apple Silicon vs Intel `TG*`.
        for (k, chip, want) in [
            (&b"Tp01"[..], AppleOther, Some(("cpu", Named("Performance Core")))),
            (b"Te05", AppleOther, Some(("cpu", Named("Efficiency Core")))),
            (b"Tg0D", AppleOther, Some(("gpu", Named("GPU Core")))),
            (b"TH0a", AppleOther, Some(("drives", Named("SSD NAND A")))),
            (b"PSTR", AppleOther, Some(("power", Named("System Total")))),
            (b"VD0R", AppleOther, Some(("voltage", Named("DC Input")))),
            (b"IPMR", AppleOther, Some(("current", Named("SoC Main Rail")))),
            (b"TX9Z", AppleOther, Some(("other", Raw))),
            (b"TG0B", M1, Some(("battery", Named("Battery Gas Gauge")))),
            (b"TG0H", Intel, Some(("gpu", Named("GPU Heatsink")))),
            (b"TG0D", Intel, Some(("gpu", Named("GPU Diode")))),
            (b"Tp09", M1, Some(("cpu", Named("Efficiency Core")))),
            (b"Tp0b", M1, Some(("cpu", Named("Performance Core")))),
            (b"Te01", M1, Some(("cpu", Named("CPU Cluster")))),
            (b"Tp0j", M6, Some(("cpu", Named("Super Core")))),
            (b"Tp0m", M6, Some(("cpu", Named("Performance Core")))),
            (b"Tp00", M5, Some(("cpu", Named("Super Core")))),
            (b"Tp0O", M5, Some(("cpu", Named("Performance Core")))),
            (b"Ta0O", M6, Some(("soc", Named("SoC Sensor")))),
            (b"Ta05", M1, None),
            (b"Tp0", AppleOther, None),
        ] {
            assert_eq!(smc_describe_for(k, chip), want, "{:?}/{chip:?}", std::str::from_utf8(k));
        }
        for ignored in [b"F0Ac", b"TR0Z", b"PHPB", b"PHPV", b"PZT0"] {
            assert!(smc_describe_for(ignored, AppleOther).is_none());
        }

        // M1 stride-4 triplet sibling mapping (`+0`/`+2` -> `+1` calibrated)
        for (k, want) in [
            (*b"Tp00", Some(*b"Tp01")),
            (*b"Tp01", None),
            (*b"Tp02", Some(*b"Tp01")),
            (*b"Tp0W", Some(*b"Tp0X")),
            (*b"Tp0a", Some(*b"Tp0b")),
            (*b"Tg04", Some(*b"Tg05")),
            (*b"Td0E", Some(*b"Td0D")),
            (*b"Ts0P", None),
            (*b"TC10", None),
        ] {
            assert_eq!(m1_triplet_calibrated_sibling(k), want);
        }

        // Label numbering + M6 per-core SMC key tables are disjoint and match SmcChip::M6 families.
        let labels = format_smc_labels(&[
            ("cpu", Named("CPU Die"), *b"TVDC"),
            ("cpu", Named("Efficiency Core"), *b"Te07"),
            ("cpu", Named("Efficiency Core"), *b"Te08"),
            ("other", Raw, *b"TX9Z"),
        ]);
        assert_eq!(labels, ["CPU Die", "Efficiency Core 1", "Efficiency Core 2", "TX9Z"]);

        let mut seen_m6 = std::collections::HashSet::new();
        for (keys, name) in [
            (M6_E_CORE_KEYS.to_vec(), "Efficiency Core"),
            (M6_S_CORE_KEY_GROUPS.iter().flat_map(|g| g.iter().copied()).collect(), "Super Core"),
            (M6_P_CORE_KEYS.to_vec(), "Performance Core"),
        ] {
            for k in keys {
                assert_eq!(smc_describe_for(&k, M6), Some(("cpu", Named(name))));
                assert!(seen_m6.insert(k));
            }
        }
    }

    #[test]
    fn battery_file_dynamic_sysfs_matches_uevent_and_tracks_updates() {
        let put_all = |root: &std::path::Path, files: &[(&str, &str)]| {
            for &(p, body) in files {
                let path = root.join(p);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
            }
        };

        // 1. Dynamic sysfs ignores poisoned uevent, caches static metadata, and tracks live updates.
        let root = crate::store::TmpDir::new("psupply-dyn");
        put_all(
            &root.0,
            &[
                ("BAT0/type", "Battery\n"),
                ("BAT0/scope", "System\n"),
                ("BAT0/status", "Discharging\n"),
                ("BAT0/capacity", "39\n"),
                ("BAT0/voltage_now", "11800000\n"),
                ("BAT0/power_now", "9500000\n"),
                ("BAT0/energy_now", "19000000\n"),
                ("BAT0/energy_full", "48450000\n"),
                ("BAT0/energy_full_design", "57000000\n"),
                ("BAT0/cycle_count", "412\n"),
                ("BAT0/uevent", "POWER_SUPPLY_STATUS=Full\nPOWER_SUPPLY_CAPACITY=100\n"),
            ],
        );
        let (f, b0) = BatteryFile::find_at(root.0.to_str().unwrap()).unwrap();
        assert_eq!((b0.state, b0.pct, b0.cycles), ("discharging", Some(39.0), Some(412.0)));
        put_all(&root.0, &[("BAT0/status", "Charging\n"), ("BAT0/capacity", "42\n"), ("BAT0/power_now", "20000000\n"), ("BAT0/energy_now", "20450000\n")]);
        let b1 = f.read().unwrap();
        assert_eq!((b1.state, b1.pct, b1.cycles), ("charging", Some(42.0), Some(412.0)));
        assert!((b1.watts.unwrap() - 20.0).abs() < 1e-9 && (b1.health.unwrap() - 85.0).abs() < 1e-9 && (b1.minutes.unwrap() - 84.0).abs() < 1e-6);

        // 2. Charge-based dynamic sysfs (charge_now + current_now) + invalid state -> None.
        let root2 = crate::store::TmpDir::new("psupply-charge");
        put_all(
            &root2.0,
            &[
                ("BAT1/type", "Battery\n"),
                ("BAT1/status", "Charging\n"),
                ("BAT1/capacity", "62\n"),
                ("BAT1/current_now", "1500000\n"),
                ("BAT1/voltage_now", "12000000\n"),
                ("BAT1/charge_full", "4000000\n"),
                ("BAT1/charge_full_design", "5000000\n"),
                ("BAT1/charge_now", "2500000\n"),
            ],
        );
        let (f2, bc) = BatteryFile::find_at(root2.0.to_str().unwrap()).unwrap();
        assert!((bc.watts.unwrap() - 18.0).abs() < 1e-9 && (bc.health.unwrap() - 80.0).abs() < 1e-9 && (bc.minutes.unwrap() - 60.0).abs() < 1e-6);
        put_all(&root2.0, &[("BAT1/status", "Unknown\n"), ("BAT1/capacity", "\n")]);
        assert!(f2.read().is_none());
    }

    #[test]
    fn battery_file_keeps_fd_after_initial_empty_power_now_at_full() {
        let root = crate::store::TmpDir::new("psupply-enodata");
        let put = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        // Laptop boots plugged in at 100% Full: power_now/current_now/temp exist
        // in sysfs and open cleanly, but return empty/ENODATA until unplugged.
        put("BAT0/type", "Battery\n");
        put("BAT0/scope", "System\n");
        put("BAT0/status", "Full\n");
        put("BAT0/capacity", "100\n");
        put("BAT0/voltage_now", "12600000\n");
        put("BAT0/power_now", "");
        put("BAT0/current_now", "");
        put("BAT0/energy_now", "48450000\n");
        put("BAT0/energy_full", "48450000\n");
        put("BAT0/energy_full_design", "57000000\n");
        put("BAT0/temp", "");

        let r = root.0.to_string_lossy().into_owned();
        let (f, b0) = BatteryFile::find_at(&r).unwrap();
        assert_eq!(b0.state, "full");
        assert_eq!(b0.pct, Some(100.0));
        assert_eq!(b0.watts, None);
        assert_eq!(b0.minutes, None);
        assert_eq!(b0.temp, None);

        // Unplugging populates power_now and temp in place: existing open FDs
        // must report signed wattage, time remaining, and temperature.
        put("BAT0/status", "Discharging\n");
        put("BAT0/capacity", "95\n");
        put("BAT0/power_now", "9500000\n");
        put("BAT0/energy_now", "19000000\n");
        put("BAT0/temp", "312\n");
        let b1 = f.read().unwrap();
        assert_eq!(b1.state, "discharging");
        assert!((b1.watts.unwrap() + 9.5).abs() < 1e-9);
        assert!((b1.minutes.unwrap() - 120.0).abs() < 1e-6);
        assert!((b1.temp.unwrap() - 31.2).abs() < 1e-9);
    }
}

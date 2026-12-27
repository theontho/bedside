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
        assert_eq!(chip_group("spd5118"), "memory");
        assert_eq!(chip_group("qcom_battmgr_bat"), "battery");
        assert_eq!(chip_group("BAT0"), "battery");
        assert_eq!(chip_group("ath12k_hwmon"), "board");
        assert_eq!(chip_group("pmh0101_a_tz"), "board");
        assert!(
            is_qcom_npu_thermal("nsphvx_0_thermal")
                && is_qcom_npu_thermal("nsphmx_3_thermal")
                && is_qcom_npu_thermal("cdsp_0_thermal")
                && is_qcom_npu_thermal("nsp-thermal")
        );
        assert!(!is_qcom_npu_thermal("nsp_foo"));
        assert!(
            is_qcom_cpu_thermal("cpu_2_5_1_thermal")
                && is_qcom_cpu_thermal("cpu-0-1-thermal")
                && is_qcom_cpu_thermal("cpuss_0_thermal")
                && is_qcom_cpu_thermal("cpuss0_thermal")
                && is_qcom_cpu_thermal("cpu0_0_thermal")
        );
        assert!(!is_qcom_cpu_thermal("cpu_thermal") && !is_qcom_cpu_thermal("cpullc0_thermal"));
        assert_eq!(parse_qcom_cpu_core_sensor("cpu_2_5_1_thermal"), Some((2, 5)));
        assert_eq!(parse_qcom_cpu_core_sensor("cpu-1-3-thermal"), Some((1, 3)));
        assert_eq!(parse_qcom_cpu_core_sensor("cpuss0_thermal"), None);
        assert_eq!(parse_qcom_cpu_core_sensor_idx("cpu-1-3-2-thermal"), Some((1, 3, Some(2))));
        assert_eq!(parse_qcom_cpu_core_sensor_idx("cpu_0_5_thermal"), Some((0, 5, None)));
        assert_eq!(parse_qcom_cpu_core_sensor_idx("cpu-0-1-2-3-thermal"), None);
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
        put("hwmon5/name", "ath12k_hwmon\n");
        put("hwmon5/temp1_input", "36000\n");
        put("hwmon6/name", "wsa884x\n");
        put("hwmon6/temp1_input", "88000\n");
        put("hwmon6/in0_input", "5000\n");
        put("hwmon6/curr1_input", "500\n");
        put("hwmon6/power1_input", "2500000\n");
        put("hwmon6/fan1_input", "1200\n");
        put("hwmon7/name", "wsa8845\n");
        put("hwmon7/temp1_input", "89000\n");

        let r = root.0.to_string_lossy().into_owned();
        let sources = temp_sources(&r);
        assert!(sources.temps.iter().any(|(_, p)| p.ends_with("hwmon0/temp1_input")));
        assert!(sources.temps.iter().any(|(_, p)| p.ends_with("hwmon1/temp1_input")));
        assert!(sources.temps.iter().any(|(_, p)| p.ends_with("hwmon3/temp1_input")));
        assert!(!sources.temps.iter().any(|(_, p)| p.contains("hwmon6") || p.contains("hwmon7")));

        let mut hw = Hwmon { root: r, ..Default::default() };
        hw.scan();
        hw.refresh_all(10_000_000_000);
        let labels: Vec<&str> = hw.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels.len(), 6, "{labels:?}");
        assert!(labels.iter().any(|l| l.starts_with("coretemp")));
        assert!(labels.iter().any(|l| l.starts_with("k10temp")));
        assert!(labels.iter().any(|l| l.starts_with("amdgpu")));
        assert!(labels.iter().any(|l| l.starts_with("nvme")));
        assert!(labels.iter().any(|l| l.starts_with("qcom_tsens")));
        assert!(labels.contains(&"Wi-Fi"));
        assert!(!labels.iter().any(|l| l.contains("wsa884") || *l == "Speaker Amp"), "{labels:?}");
        // Only ath12k_hwmon (36 C) contributes to board_max, never wsa884x (88 C) or wsa8845 (89 C).
        assert_eq!(hw.board_max(), Some(36.0));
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
        use SmcLabel::{Named, Raw};
        assert_eq!(SmcChip::from_cpu("Apple M1"), M1);
        assert_eq!(SmcChip::from_cpu("Apple M1 Pro"), M1);
        assert_eq!(SmcChip::from_cpu("Apple M2 Max"), AppleOther);
        assert_eq!(SmcChip::from_cpu("Apple M5 Pro"), M5);
        assert_eq!(SmcChip::from_cpu("Apple M6"), M6);
        assert_eq!(SmcChip::from_cpu("Apple M10"), AppleOther);
        assert_eq!(SmcChip::from_cpu("Intel(R) Core(TM) i9-9980HK"), Intel);
        let smc_describe = |k: &[u8]| smc_describe_for(k, AppleOther);

        assert_eq!(smc_describe(b"Tp01"), Some(("cpu", Named("Performance Core"))));
        assert_eq!(smc_describe(b"Te05"), Some(("cpu", Named("Efficiency Core"))));
        assert_eq!(smc_describe(b"Tg0D"), Some(("gpu", Named("GPU Core"))));
        assert_eq!(smc_describe(b"Ts0P"), Some(("other", Named("Palm Rest Left"))));
        assert_eq!(smc_describe(b"Ts1P"), Some(("other", Named("Palm Rest Right"))));
        assert_eq!(smc_describe(b"TAOL"), Some(("other", Named("Ambient"))));
        assert_eq!(smc_describe(b"TVA0"), Some(("other", Named("Ambient Virtual"))));
        assert_eq!(smc_describe(b"TaLP"), Some(("other", Named("Airflow Left"))));
        assert_eq!(smc_describe(b"TaRF"), Some(("other", Named("Airflow Right"))));
        assert_eq!(smc_describe(b"TaLW"), Some(("other", Named("Airflow Left Wall"))));
        assert_eq!(smc_describe(b"TaRW"), Some(("other", Named("Airflow Right Wall"))));
        assert_eq!(smc_describe(b"TaLT"), Some(("other", Named("Thunderbolt Left Proximity"))));
        assert_eq!(smc_describe(b"TaRT"), Some(("other", Named("Thunderbolt Right Proximity"))));
        assert_eq!(smc_describe(b"TaTP"), Some(("other", Named("Logic Board Top"))));
        assert_eq!(smc_describe(b"TD00"), Some(("other", Named("Display Zone"))));
        assert_eq!(smc_describe(b"TDVx"), Some(("other", Named("Display Peak"))));
        assert_eq!(smc_describe(b"TDEL"), Some(("other", Named("Display Edge Left"))));
        assert_eq!(smc_describe(b"TDeR"), Some(("other", Named("Enclosure Right"))));
        assert_eq!(smc_describe(b"TDTC"), Some(("other", Named("Display TCON"))));
        assert_eq!(smc_describe(b"TCHP"), Some(("other", Named("Charger Proximity"))));
        assert_eq!(smc_describe(b"TCMz"), Some(("cpu", Named("CPU Die Peak"))));
        assert_eq!(smc_describe(b"TVV0"), Some(("cpu", Named("CPU VRM Peak"))));
        assert_eq!(smc_describe(b"TCDX"), Some(("soc", Named("VRM Peak"))));
        assert_eq!(smc_describe(b"TC10"), Some(("cpu", Named("CPU VRM"))));
        assert_eq!(smc_describe(b"TC21"), Some(("gpu", Named("GPU VRM"))));
        assert_eq!(smc_describe(b"TC33"), Some(("soc", Named("SoC VRM"))));
        assert_eq!(smc_describe(b"Th01"), Some(("soc", Named("SoC Heatsink"))));
        assert_eq!(smc_describe(b"Td05"), Some(("soc", Named("SoC Die"))));
        assert_eq!(smc_describe(b"TH0a"), Some(("drives", Named("SSD NAND A"))));
        assert_eq!(smc_describe(b"TH0x"), Some(("drives", Named("SSD NAND Peak"))));
        assert_eq!(smc_describe(b"TR1d"), Some(("other", Named("PMU Die"))));
        assert_eq!(smc_describe(b"TPDX"), Some(("other", Named("Power Manager Peak"))));
        assert_eq!(smc_describe(b"TRDX"), Some(("other", Named("Aux Power Manager Peak"))));
        assert_eq!(smc_describe(b"TSVR"), Some(("other", Named("SoC Voltage Regulator"))));
        assert_eq!(smc_describe(b"TVS1"), Some(("soc", Named("SoC Virtual"))));
        assert_eq!(smc_describe(b"TVSx"), Some(("soc", Named("SoC Virtual Peak"))));
        assert_eq!(smc_describe(b"PSTR"), Some(("power", Named("System Total"))));
        assert_eq!(smc_describe(b"PHPC"), Some(("power", Named("Chip Package"))));
        assert_eq!(smc_describe(b"PBLR"), Some(("power", Named("Display Backlight"))));
        assert_eq!(smc_describe(b"PSVC"), Some(("power", Named("SoC 3.8V Bus"))));
        assert_eq!(smc_describe(b"PU1R"), Some(("power", Named("Thunderbolt Left"))));
        assert_eq!(smc_describe(b"PP0s"), Some(("power", Named("Power Manager Switch"))));
        assert_eq!(smc_describe(b"Pb0f"), Some(("power", Named("Battery Rail"))));
        assert_eq!(smc_describe(b"TVDG"), Some(("gpu", Named("GPU Die"))));
        assert_eq!(smc_describe(b"TVDC"), Some(("cpu", Named("CPU Die"))));
        assert_eq!(smc_describe(b"TVDA"), Some(("soc", Named("Neural Engine"))));
        assert_eq!(smc_describe(b"TVN0"), Some(("drives", Named("SSD NAND"))));
        assert_eq!(smc_describe(b"TVNS"), Some(("drives", Named("SSD NAND Average"))));
        assert_eq!(smc_describe(b"TVS0"), Some(("soc", Named("SoC Average"))));
        assert_eq!(smc_describe(b"TN00"), Some(("drives", Named("SSD NAND"))));
        assert_eq!(smc_describe(b"TPD0"), Some(("other", Named("Power Manager"))));
        assert_eq!(smc_describe(b"TRD5"), Some(("other", Named("Aux Power Manager"))));
        assert_eq!(smc_describe(b"TPSD"), Some(("other", Named("Power Supply"))));
        assert_eq!(smc_describe(b"TT0P"), Some(("other", Named("Thunderbolt"))));
        assert_eq!(smc_describe(b"TfC1"), Some(("other", Named("Fan Intake"))));
        assert_eq!(smc_describe(b"PPMR"), Some(("power", Named("SoC Main Rail"))));
        assert_eq!(smc_describe(b"PUTC"), Some(("power", Named("USB-C Ports"))));
        assert_eq!(smc_describe(b"PPjl"), Some(("power", Named("Power Manager LDO"))));
        assert_eq!(smc_describe(b"PR5b"), Some(("power", Named("Aux Power Rail"))));
        assert_eq!(smc_describe(b"PZC0"), Some(("power", Named("Power Zone"))));
        assert_eq!(smc_describe(b"VD0R"), Some(("voltage", Named("DC Input"))));
        assert_eq!(smc_describe(b"VDMA"), Some(("voltage", Named("Main Bus A"))));
        assert_eq!(smc_describe(b"VC10"), Some(("voltage", Named("CPU Core Rail"))));
        assert_eq!(smc_describe(b"VC20"), Some(("voltage", Named("GPU Rail"))));
        assert_eq!(smc_describe(b"VC32"), Some(("voltage", Named("SoC Rail"))));
        assert_eq!(smc_describe(b"Vb0f"), Some(("voltage", Named("Battery Rail"))));
        assert_eq!(smc_describe(b"VRTC"), Some(("voltage", Named("Clock Battery (RTC)"))));
        assert_eq!(smc_describe(b"VP7l"), Some(("voltage", Named("Power Manager LDO"))));
        assert_eq!(smc_describe(b"IPMR"), Some(("current", Named("SoC Main Rail"))));
        assert_eq!(smc_describe(b"ISVC"), Some(("current", Named("SoC 3.8V Bus"))));
        assert_eq!(smc_describe(b"IR8b"), Some(("current", Named("Aux Power Rail"))));
        assert_eq!(smc_describe(b"PMVR"), Some(("power", Named("Main Voltage Regulator"))));
        assert_eq!(smc_describe(b"IDBR"), Some(("current", Named("Display Backlight"))));
        assert_eq!(smc_describe(b"VP0R"), Some(("voltage", Named("Battery Bus"))));
        assert_eq!(smc_describe(b"Ta00"), Some(("soc", Named("SoC Sensor"))));
        assert_eq!(smc_describe(b"TX9Z"), Some(("other", Raw)));

        // Static calibration constants, power-limit caps, and M1 dead `Ta0<digit>` ADC keys are excluded
        for ignored in [b"F0Ac", b"TR0Z", b"PHPB", b"PHPV", b"PZT0"] {
            assert!(smc_describe(ignored).is_none(), "should skip {:?}", std::str::from_utf8(ignored));
        }
        assert!(smc_describe_for(b"Ta05", M1).is_none() && smc_describe_for(b"Ta06", M1).is_none());
        assert_eq!(smc_describe_for(b"Ta0O", M6), Some(("soc", Named("SoC Sensor"))));
        assert!(smc_describe(b"Tp0").is_none());

        // Apple Silicon uppercase `TG*` are battery gas-gauge sensors; Intel `TG*` are GPU diodes
        assert_eq!(smc_describe_for(b"TG0B", M1), Some(("battery", Named("Battery Gas Gauge"))));
        assert_eq!(smc_describe_for(b"TG0H", M1), Some(("battery", Named("Battery Gas Gauge"))));
        assert_eq!(smc_describe_for(b"TG0H", Intel), Some(("gpu", Named("GPU Heatsink"))));
        assert_eq!(smc_describe_for(b"TG0D", Intel), Some(("gpu", Named("GPU Diode"))));
        assert_eq!(smc_describe_for(b"Th1H", Intel), Some(("other", Named("Heatpipe"))));

        // Chip-specific CPU core naming: M1 cores/clusters, M5/M6 Super Cores
        assert_eq!(smc_describe_for(b"Tp09", M1), Some(("cpu", Named("Efficiency Core"))));
        assert_eq!(smc_describe_for(b"Tp0b", M1), Some(("cpu", Named("Performance Core"))));
        assert_eq!(smc_describe_for(b"Te01", M1), Some(("cpu", Named("CPU Cluster"))));
        assert_eq!(smc_describe_for(b"Te01", AppleOther), Some(("cpu", Named("Efficiency Core"))));
        assert_eq!(smc_describe_for(b"Tg05", M1), Some(("gpu", Named("GPU Core"))));
        assert_eq!(smc_describe_for(b"Tp0j", M6), Some(("cpu", Named("Super Core"))));
        assert_eq!(smc_describe_for(b"Tp0m", M6), Some(("cpu", Named("Performance Core"))));
        assert_eq!(smc_describe_for(b"Tp00", M5), Some(("cpu", Named("Super Core"))));
        assert_eq!(smc_describe_for(b"Tp0O", M5), Some(("cpu", Named("Performance Core"))));

        // M1 stride-4 triplet sibling mapping (`+0` raw and `+2` peak map to `+1` calibrated)
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tp00"), Some(*b"Tp01"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tp01"), None);
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tp02"), Some(*b"Tp01"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tp0W"), Some(*b"Tp0X"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tp0Y"), Some(*b"Tp0X"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tp0a"), Some(*b"Tp0b"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tp0c"), Some(*b"Tp0b"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tg04"), Some(*b"Tg05"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tg05"), None);
        assert_eq!(m1_triplet_calibrated_sibling(*b"Th00"), Some(*b"Th01"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Td0E"), Some(*b"Td0D"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Tm06"), Some(*b"Tm05"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Ts02"), Some(*b"Ts01"));
        assert_eq!(m1_triplet_calibrated_sibling(*b"Ts0P"), None);
        assert_eq!(m1_triplet_calibrated_sibling(*b"TC10"), None);

        // Label formatting: unique names stay clean, repeated names number 1..N,
        // and unknown keys fall back to raw 4-char key.
        let labels = format_smc_labels(&[
            ("cpu", Named("CPU Die"), *b"TVDC"),
            ("cpu", Named("Efficiency Core"), *b"Te07"),
            ("cpu", Named("Efficiency Core"), *b"Te08"),
            ("other", Named("Thunderbolt"), *b"TT01"),
            ("other", Raw, *b"TX9Z"),
        ]);
        assert_eq!(labels, ["CPU Die", "Efficiency Core 1", "Efficiency Core 2", "Thunderbolt", "TX9Z"]);

        // M6 per-core SMC key tables match their respective SmcChip::M6 core families and are disjoint
        let mut seen_m6 = std::collections::HashSet::new();
        for k in M6_E_CORE_KEYS {
            assert_eq!(smc_describe_for(k, M6), Some(("cpu", Named("Efficiency Core"))));
            assert!(seen_m6.insert(*k));
        }
        for grp in M6_S_CORE_KEY_GROUPS {
            for &k in grp {
                assert_eq!(smc_describe_for(k, M6), Some(("cpu", Named("Super Core"))));
                assert!(seen_m6.insert(*k));
            }
        }
        for k in M6_P_CORE_KEYS {
            assert_eq!(smc_describe_for(k, M6), Some(("cpu", Named("Performance Core"))));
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

    #[test]
    fn battery_file_dynamic_sysfs_matches_uevent_and_tracks_updates() {
        let root = crate::store::TmpDir::new("psupply-dyn");
        let put = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let uevent_text = "\
POWER_SUPPLY_NAME=BAT0\n\
POWER_SUPPLY_TYPE=Battery\n\
POWER_SUPPLY_STATUS=Discharging\n\
POWER_SUPPLY_CYCLE_COUNT=412\n\
POWER_SUPPLY_VOLTAGE_NOW=11800000\n\
POWER_SUPPLY_POWER_NOW=9500000\n\
POWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\n\
POWER_SUPPLY_ENERGY_FULL=48450000\n\
POWER_SUPPLY_ENERGY_NOW=19000000\n\
POWER_SUPPLY_CAPACITY=39\n\
POWER_SUPPLY_TEMP=312\n";
        put("BAT0/type", "Battery\n");
        put("BAT0/scope", "System\n");
        put("BAT0/status", "Discharging\n");
        put("BAT0/capacity", "39\n");
        put("BAT0/voltage_now", "11800000\n");
        put("BAT0/power_now", "9500000\n");
        put("BAT0/energy_now", "19000000\n");
        put("BAT0/energy_full", "48450000\n");
        put("BAT0/energy_full_design", "57000000\n");
        put("BAT0/cycle_count", "412\n");
        put("BAT0/temp", "312\n");
        // Deliberately poison uevent with different values to prove dynamic
        // sysfs reads do not touch uevent on normal ticks.
        put("BAT0/uevent", "POWER_SUPPLY_STATUS=Full\nPOWER_SUPPLY_CAPACITY=100\n");

        let r = root.0.to_string_lossy().into_owned();
        let (f, b0) = BatteryFile::find_at(&r).unwrap();
        let want = parse_uevent(uevent_text);
        let b1 = f.read().unwrap();
        assert_eq!(format!("{b0:?}"), format!("{want:?}"));
        assert_eq!(format!("{b1:?}"), format!("{want:?}"));

        // Live updates to dynamic sysfs files are reflected immediately while
        // static metadata (health/cycles/full_wh) stays cached from discovery.
        put("BAT0/status", "Charging\n");
        put("BAT0/capacity", "42\n");
        put("BAT0/power_now", "20000000\n");
        put("BAT0/energy_now", "20450000\n");
        let b2 = f.read().unwrap();
        assert_eq!(b2.state, "charging");
        assert_eq!(b2.pct, Some(42.0));
        assert!((b2.watts.unwrap() - 20.0).abs() < 1e-9);
        assert!((b2.health.unwrap() - 85.0).abs() < 1e-9);
        assert_eq!(b2.cycles, Some(412.0));
        // (48.45 - 20.45) Wh / 20 W * 60 = 84 min
        assert!((b2.minutes.unwrap() - 84.0).abs() < 1e-6);

        // Charge-based battery (charge_now + current_now, no energy_now/power_now).
        let root2 = crate::store::TmpDir::new("psupply-charge");
        let put2 = |p: &str, body: &str| {
            let path = root2.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        let uevent_chg = "\
POWER_SUPPLY_STATUS=Charging\n\
POWER_SUPPLY_CURRENT_NOW=1500000\n\
POWER_SUPPLY_VOLTAGE_NOW=12000000\n\
POWER_SUPPLY_CHARGE_FULL=4000000\n\
POWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\n\
POWER_SUPPLY_CHARGE_NOW=2500000\n\
POWER_SUPPLY_CAPACITY=62\n";
        put2("BAT1/type", "Battery\n");
        put2("BAT1/status", "Charging\n");
        put2("BAT1/capacity", "62\n");
        put2("BAT1/current_now", "1500000\n");
        put2("BAT1/voltage_now", "12000000\n");
        put2("BAT1/charge_full", "4000000\n");
        put2("BAT1/charge_full_design", "5000000\n");
        put2("BAT1/charge_now", "2500000\n");
        let r2 = root2.0.to_string_lossy().into_owned();
        let (f2, bc0) = BatteryFile::find_at(&r2).unwrap();
        let bc1 = f2.read().unwrap();
        let want_chg = parse_uevent(uevent_chg);
        assert_eq!(format!("{bc0:?}"), format!("{want_chg:?}"));
        assert_eq!(format!("{bc1:?}"), format!("{want_chg:?}"));

        // Battery reports unknown state and unreadable capacity -> None.
        put2("BAT1/status", "Unknown\n");
        put2("BAT1/capacity", "\n");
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

    #[cfg(unix)]
    #[test]
    fn hwmon_single_pass_scan_with_temps_matches_temp_sources_and_scan() {
        let root = crate::store::TmpDir::new("hwmon-single-pass");
        let put = |p: &str, body: &str| {
            let path = root.0.join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        put("hwmon0/name", "coretemp\n");
        put("hwmon0/temp1_input", "51000\n");
        put("hwmon0/temp1_label", "Package id 0\n");
        put("hwmon0/temp1_crit", "100000\n");
        put("hwmon1/name", "nvme\n");
        put("hwmon1/temp1_input", "38000\n");
        put("dev/nvme0/x", "");
        std::os::unix::fs::symlink(root.0.join("dev/nvme0"), root.0.join("hwmon1/device")).unwrap();
        put("hwmon2/name", "drivetemp\n");
        put("hwmon2/temp1_input", "35000\n");
        put("hwmon2/device/block/sda/size", "1\n");
        put("hwmon3/name", "cpu_0_0_0_thermal\n");
        put("hwmon3/temp1_input", "44000\n");
        put("hwmon4/name", "gpu_0_0_thermal\n");
        put("hwmon4/temp1_input", "41000\n");
        put("hwmon5/name", "nsphvx_0_thermal\n");
        put("hwmon5/temp1_input", "39000\n");
        put("hwmon6/name", "rpi_volt\n");
        put("hwmon7/name", "wsa884x\n");
        put("hwmon7/temp1_input", "99000\n");

        let r = root.0.to_string_lossy().into_owned();
        let expected_temps = temp_sources(&r);
        let mut hw = Hwmon { root: r, ..Default::default() };
        let got_temps = hw.scan_with_temps();
        assert_eq!(got_temps, expected_temps);
        hw.refresh_all(10_000_000_000);
        let labels: Vec<(&str, &str, Option<f64>)> = hw.items.iter().map(|i| (i.group, i.label.as_str(), i.max)).collect();
        assert!(labels.contains(&("cpu", "coretemp Package id 0", Some(100.0))), "{labels:?}");
        assert!(labels.contains(&("drives", "nvme0 temp1", None)), "{labels:?}");
        assert!(labels.contains(&("drives", "sda temp1", None)), "{labels:?}");
        assert!(labels.contains(&("cpu", "CPU Core 0.0", None)), "{labels:?}");
        assert!(labels.contains(&("gpu", "GPU Core 0.1", None)), "{labels:?}");
        assert!(labels.contains(&("npu", "NPU Vector 1", None)), "{labels:?}");
        assert!(!labels.iter().any(|(_, l, _)| l.contains("wsa884") || *l == "Speaker Amp"));
    }
}

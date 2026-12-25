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
    pub(super) fn as_str(self) -> &'static str {
        match self {
            SmcLabel::Exact(s) | SmcLabel::Family(s) => s,
            SmcLabel::Raw => "",
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn base62_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'Z' => Some(10 + (b - b'A')),
        b'a'..=b'z' => Some(36 + (b - b'a')),
        _ => None,
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn base62_char(v: u8) -> Option<u8> {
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
pub(super) fn smc_pmu_rail_label(key: &[u8]) -> SmcLabel {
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
pub(super) fn smc_power_label(key: &[u8]) -> SmcLabel {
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
pub(super) fn smc_voltage_label(key: &[u8]) -> SmcLabel {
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
pub(super) fn smc_current_label(key: &[u8]) -> SmcLabel {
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

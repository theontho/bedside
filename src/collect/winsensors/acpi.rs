use super::*;

/// Allocation-free case-insensitive ASCII exact match on a UTF-16 slice.
pub(crate) fn wide_eq_ascii_ci(wide: &[u16], target_lower: &[u8]) -> bool {
    wide.len() == target_lower.len() && wide.iter().zip(target_lower).all(|(&w, &t)| w < 0x80 && (w as u8).to_ascii_lowercase() == t)
}

// ---------------------------------------------------------------- ACPI DSDT/SSDT ThermalZone _STR & iStat-style names

/// Decode an ACPI AML `PkgLength` starting at `aml[off]`, returning
/// `(header_bytes, pkg_len)`. Only `header_bytes <= aml.len() - off` and
/// `pkg_len >= header_bytes` are checked; callers must clamp or bounds-check
/// `pkg_len` against the enclosing buffer.
pub(super) fn aml_pkg_len(aml: &[u8], off: usize) -> Option<(usize, usize)> {
    let lead = *aml.get(off)?;
    let extra = (lead >> 6) as usize;
    let hdr = 1 + extra;
    if off.checked_add(hdr)? > aml.len() {
        return None;
    }
    let len = if extra == 0 {
        usize::from(lead & 0x3F)
    } else {
        let mut v = usize::from(lead & 0x0F);
        for i in 0..extra {
            v |= usize::from(aml[off + 1 + i]) << (4 + i * 8);
        }
        v
    };
    (len >= hdr).then_some((hdr, len))
}

pub(super) fn is_aml_name_seg(seg: &[u8]) -> bool {
    seg.len() == 4 && (seg[0].is_ascii_uppercase() || seg[0] == b'_') && seg[1..].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

/// Decode an AML `NameString` (ACPI §20.2.2) starting at `off` within `aml[..end]`.
/// Returns `(final_segment_trimmed_uppercase, next_offset)` so bare names
/// (`TZ0_`), rooted names (`\_TZ.TZ00`), multi-segment paths (`\_SB.PCI0.TZ01`),
/// and parent-prefixed names (`^TZ2_`) all resolve cleanly.
pub(super) fn aml_name_string(aml: &[u8], off: usize, end: usize) -> Option<(String, usize)> {
    let mut p = off;
    if p >= end {
        return None;
    }
    if aml[p] == b'\\' {
        p += 1;
    } else {
        while p < end && aml[p] == b'^' {
            p += 1;
        }
    }
    if p >= end {
        return None;
    }
    let seg_count = match aml[p] {
        0x00 => return None, // NullName
        0x2E => {
            p += 1;
            2usize
        }
        0x2F => {
            if p + 1 >= end {
                return None;
            }
            let n = usize::from(aml[p + 1]);
            if n == 0 {
                return None;
            }
            p += 2;
            n
        }
        _ => 1usize,
    };
    let seg_bytes = seg_count.checked_mul(4)?;
    let next = p.checked_add(seg_bytes)?;
    if next > end {
        return None;
    }
    for i in 0..seg_count {
        if !is_aml_name_seg(&aml[p + i * 4..p + (i + 1) * 4]) {
            return None;
        }
    }
    let last = &aml[next - 4..next];
    let seg = std::str::from_utf8(last).ok()?.trim_end_matches('_').to_ascii_uppercase();
    (!seg.is_empty()).then_some((seg, next))
}

/// Call `f(zone_seg, body)` for every ACPI `ThermalZone` in a DSDT or SSDT
/// AML table, where `body` is the zone's package after its name. Each zone
/// is bounded by its own `PkgLength`, clipped to the table.
pub(super) fn for_each_acpi_thermal_zone(aml: &[u8], mut f: impl FnMut(String, &[u8])) {
    if aml.len() < 44 {
        return;
    }
    let mut p = 36usize; // skip 36-byte ACPI SDT header
    while p + 8 <= aml.len() {
        // AML ExtOpPrefix (0x5B) + ThermalZoneOp (0x85)
        if aml[p] != 0x5B || aml[p + 1] != 0x85 {
            p += 1;
            continue;
        }
        let pkg_start = p + 2;
        let Some((hdr, pkg_len)) = aml_pkg_len(aml, pkg_start) else {
            p += 2;
            continue;
        };
        let pkg_end = pkg_start.saturating_add(pkg_len).min(aml.len());
        let name_off = pkg_start + hdr;
        let Some((zone_seg, body_off)) = aml_name_string(aml, name_off, pkg_end) else {
            p += 2;
            continue;
        };
        f(zone_seg, &aml[body_off..pkg_end]);
        p = pkg_end.max(p + 2);
    }
}

/// Extract ACPI `ThermalZone` `_STR` description strings from an ACPI DSDT or
/// SSDT AML table into `out` (keyed by uppercase 4-char NameSeg without
/// trailing `_`, e.g. `"TZ0"` -> `"CPU Cluster 0 Thermal Zone"`).
pub(crate) fn parse_acpi_thermal_zone_strs(aml: &[u8], out: &mut std::collections::BTreeMap<String, String>) {
    for_each_acpi_thermal_zone(aml, |zone_seg, body| {
        if out.contains_key(&zone_seg) {
            return;
        }
        // Search inside this ThermalZone's package for `_STR` followed by
        // a UTF-16LE Unicode string buffer (ACPI spec §6.1.10).
        let pkg_end = body.len();
        let mut k = 0;
        while k + 8 < pkg_end {
            if &body[k..k + 4] == b"_STR" {
                let scan_end = (k + 40).min(pkg_end);
                let mut u = k + 4;
                while u + 6 <= scan_end {
                    if (0x20..0x7F).contains(&body[u]) && body[u + 1] == 0 {
                        let mut s = String::new();
                        let mut uu = u;
                        while uu + 1 < pkg_end && s.len() < 96 {
                            let lo = body[uu];
                            let hi = body[uu + 1];
                            if lo == 0 && hi == 0 {
                                break;
                            }
                            if (0x20..0x7F).contains(&lo) && hi == 0 {
                                s.push(lo as char);
                                uu += 2;
                            } else {
                                s.clear();
                                break;
                            }
                        }
                        let trimmed = s.trim();
                        if trimmed.len() >= 3 {
                            out.insert(zone_seg, trimmed.to_string());
                            return;
                        }
                    }
                    u += 1;
                }
                return;
            }
            k += 1;
        }
    });
}

/// The value of an AML integer constant (`Zero`, `One`, `Ones`, `ByteConst`,
/// `WordConst`, `DWordConst` or `QWordConst`) that exactly fills `b`.
pub(super) fn aml_integer_const(b: &[u8]) -> Option<u64> {
    let (&op, data) = b.split_first()?;
    let width = match op {
        0x00 | 0x01 | 0xFF => return data.is_empty().then_some(if op == 0xFF { u64::MAX } else { u64::from(op) }),
        0x0A => 1,
        0x0B => 2,
        0x0C => 4,
        0x0E => 8,
        _ => return None,
    };
    (data.len() == width).then(|| data.iter().rev().fold(0u64, |v, &x| (v << 8) | u64::from(x)))
}

/// A ThermalZone's constant `_TMP` return value (tenths of a kelvin) and
/// whether the AML method also contains an early `Return (Zero)` branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConstantTmp {
    pub value: u64,
    pub may_return_zero: bool,
}

/// The constant a ThermalZone's `_TMP` always returns, in tenths of a kelvin,
/// when firmware defines it as a fixed number rather than a sensor read.
/// Desktop boards publish such placeholder zones (one returns 2900, 16.9 °C,
/// at any load). `body` is the zone's package after its name.
///
/// Any doubt means `None` (a real sensor): `_TMP` must be defined exactly
/// once in the zone, as `Name (_TMP, Integer)` or as a method whose final
/// `ReturnOp` returns an integer constant and any earlier `ReturnOp` bytes are
/// `Return (Zero)` (`0xA4 0x00`, inactive 0 K). Some laptop DSDTs (e.g. ASUS
/// `TZ91` `QC_TZ`) use a fake thermal zone with `_PSV < _TMP` as a periodic
/// ACPI timer whose `_TMP` has an early `Return (Zero)` branch and otherwise
/// always returns a fixed constant (`0x0BCC`, 28.85 °C). A stray `0xA4` inside
/// other data can only hide a constant zone, never invent one.
pub(crate) fn aml_thermal_zone_constant_tmp(body: &[u8]) -> Option<ConstantTmp> {
    const METHOD_OP: u8 = 0x14;
    const NAME_OP: u8 = 0x08;
    const RETURN_OP: u8 = 0xA4;
    let mut found: Option<Option<ConstantTmp>> = None;
    let mut at = 0;
    while let Some(rel) = body.get(at..)?.windows(4).position(|w| w == b"_TMP") {
        let seg = at + rel;
        at = seg + 4;
        let verdict = if let Some(method_end) = (1..=4usize).find_map(|n| {
            // MethodOp PkgLength(n bytes) _TMP MethodFlags TermList
            let len_off = seg.checked_sub(n)?;
            (len_off >= 1 && body[len_off - 1] == METHOD_OP).then_some(())?;
            let (hdr, len) = aml_pkg_len(body, len_off)?;
            (hdr == n).then(|| len_off.checked_add(len))?
        }) {
            let terms = body.get(at + 1..method_end)?;
            [2usize, 3, 4, 6, 10].into_iter().find_map(|k| {
                let ret = terms.len().checked_sub(k)?;
                if terms[ret] != RETURN_OP {
                    return None;
                }
                let value = aml_integer_const(&terms[ret + 1..])?;
                let prefix = &terms[..ret];
                let mut may_return_zero = false;
                let mut i = 0;
                while let Some(pos_rel) = prefix[i..].iter().position(|&b| b == RETURN_OP) {
                    let pos = i + pos_rel;
                    if prefix.get(pos + 1) != Some(&0x00) {
                        return None;
                    }
                    may_return_zero = true;
                    i = pos + 2;
                }
                Some(ConstantTmp { value, may_return_zero })
            })
        } else if seg >= 1 && body[seg - 1] == NAME_OP {
            // Name (_TMP, Integer): the longest integer encoding is 9 bytes.
            (1..=9).find_map(|n| body.get(at..at + n).and_then(aml_integer_const)).map(|value| ConstantTmp { value, may_return_zero: false })
        } else {
            continue; // a reference to _TMP, not its definition
        };
        if found.is_some() {
            return None; // defined twice: not sure which one Windows reads
        }
        found = Some(verdict);
    }
    found.flatten()
}

/// Collect each ACPI ThermalZone's constant `_TMP` (see
/// [`aml_thermal_zone_constant_tmp`]) from one AML table into `out`, keyed
/// like [`parse_acpi_thermal_zone_strs`]. A NameSeg whose zones disagree
/// across tables (one constant, one not, or two constants) maps to `None`;
/// [`AcpiThermalZones::from_tables`] drops those.
pub(super) fn parse_acpi_constant_zones(aml: &[u8], out: &mut std::collections::BTreeMap<String, Option<ConstantTmp>>) {
    for_each_acpi_thermal_zone(aml, |zone_seg, body| {
        let verdict = aml_thermal_zone_constant_tmp(body);
        out.entry(zone_seg).and_modify(|v| *v = v.filter(|&c| Some(c) == verdict).and(verdict)).or_insert(verdict);
    });
}

/// What the ACPI tables say about thermal zones, read once at startup:
/// `_STR` descriptions and placeholder zones whose `_TMP` is a constant.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AcpiThermalZones {
    /// `_STR` descriptions keyed by uppercase NameSeg (`"TZ6"` -> `"GPU Thermal Zone"`).
    pub names: std::collections::BTreeMap<String, String>,
    /// The fixed `_TMP` value, tenths of a kelvin, keyed by uppercase NameSeg.
    pub constant_tmp: std::collections::BTreeMap<String, ConstantTmp>,
}

impl AcpiThermalZones {
    pub(crate) fn from_tables<'a>(tables: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut names = std::collections::BTreeMap::new();
        let mut constant = std::collections::BTreeMap::new();
        for aml in tables {
            parse_acpi_thermal_zone_strs(aml, &mut names);
            parse_acpi_constant_zones(aml, &mut constant);
        }
        let constant_tmp = constant.into_iter().filter_map(|(seg, v)| Some((seg, v?))).collect();
        Self { names, constant_tmp }
    }

    /// Whether the PerfLib zone `zone_path` (`\_TZ.TZ10`) reads `raw` (tenths
    /// of a kelvin), matching the constant its ACPI `_TMP` returns (or `0`,
    /// inactive, only when the AML `_TMP` method actually had an early
    /// `Return (Zero)` branch): a placeholder, not a sensor. Both must agree,
    /// so a misread table or a NameSeg shared with a real zone keeps the zone.
    pub(crate) fn is_constant(&self, zone_path: &str, raw: u64) -> bool {
        !self.constant_tmp.is_empty() && self.constant_tmp.get(&acpi_zone_seg(zone_path)).is_some_and(|c| c.value == raw || (raw == 0 && c.may_return_zero))
    }
}

/// Extract the trailing ACPI segment of a PerfLib thermal zone path
/// (e.g. `r"\_SB.TZ37"` -> `"TZ37"`, `r"\_TZ.THM0"` -> `"THM0"`).
pub(crate) fn acpi_zone_seg(raw_path: &str) -> String {
    let tail = raw_path.rsplit(['.', '\\']).next().unwrap_or(raw_path);
    tail.trim().trim_end_matches('_').to_ascii_uppercase()
}

/// Strip noisy trailing words (`Thermal Zone`, `Thermal Sensor`, `Zone`, etc.)
/// case-insensitively.
pub(super) fn strip_thermal_suffixes(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim();
        let lo = trimmed.to_ascii_lowercase();
        let cut = [" thermal zone", " thermal sensor", " temperature sensor", " temp sensor", " thermal", " sensor", " zone"]
            .iter()
            .find_map(|suf| lo.ends_with(suf).then(|| trimmed.len() - suf.len()));
        match cut {
            Some(n) if n > 0 => s = &trimmed[..n],
            _ => return trimmed,
        }
    }
}

/// Extract a 0-based hardware CPU cluster index from an ACPI `_STR` description
/// (e.g. `"CPU Cluster 0 Thermal Zone"` -> `Some(0)`, `"CPU Cluster 2"` -> `Some(2)`).
/// Requires an explicit `"cpu cluster <N>"` description so generic zones like
/// `"Thermal Zone 0"`, `"CPU Die"`, or `"CPU Proximity (U5000)"` never match.
pub(crate) fn acpi_cpu_cluster_index(acpi_str: Option<&str>) -> Option<usize> {
    let raw = acpi_str?.trim();
    if raw.is_empty() {
        return None;
    }
    let clean = strip_thermal_suffixes(raw).to_ascii_lowercase();
    let rest = clean.strip_prefix("cpu cluster ").or_else(|| clean.strip_prefix("cpu_cluster_")).or_else(|| clean.strip_prefix("cpu cluster"))?;
    let digits = rest.trim();
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.parse::<usize>().ok()).flatten()
}

/// Map a Windows ACPI thermal zone path (plus optional DSDT/SSDT `_STR`
/// description) to a canonical `bedside-proto` sensor group (`"cpu"`, `"gpu"`,
/// `"soc"`, `"memory"`, `"drives"`, `"battery"`, `"board"`) and an
/// iStat Menus–style friendly label.
pub(crate) fn friendly_acpi_zone(raw_path: &str, acpi_str: Option<&str>) -> (&'static str, String) {
    if let Some(raw_str) = acpi_str.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = strip_thermal_suffixes(raw_str);
        let lo = clean.to_ascii_lowercase();

        // Well-known Snapdragon / Qualcomm / OEM ACPI _STR descriptions
        if lo == "soc cpu" || lo == "cpu die" || lo == "cpu package" || lo == "cpu" {
            return ("cpu", "CPU Die".into());
        }
        if lo == "gpu" || lo == "gpu die" {
            return ("gpu", "GPU Die".into());
        }
        if lo == "nsp" || lo == "nsp0" || lo == "cdsp" || lo == "npu" {
            return ("npu", "NPU".into());
        }
        if let Some(rest) = lo.strip_prefix("qmx")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return ("soc", format!("SoC Matrix {rest}"));
        }
        if lo == "qc_tz" || lo == "qctz" {
            return ("soc", "SoC Thermal".into());
        }
        if lo.contains("internal tsens") || lo.contains("all internal") {
            return ("soc", "SoC Peak".into());
        }
        // Board reference designator with parenthesized target, e.g. "U5000(CPU)"
        if let Some((prefix, inside)) = clean.split_once('(')
            && let Some(target) = inside.strip_suffix(')')
        {
            let p = prefix.trim();
            let t = target.trim();
            let tlo = t.to_ascii_lowercase();
            if tlo == "cpu" {
                return ("cpu", if p.is_empty() { "CPU Proximity".into() } else { format!("CPU Proximity ({p})") });
            }
            if tlo == "gpu" {
                return ("gpu", if p.is_empty() { "GPU Proximity".into() } else { format!("GPU Proximity ({p})") });
            }
            if tlo == "ssd" || tlo == "nvme" {
                return ("drives", if p.is_empty() { "SSD Proximity".into() } else { format!("SSD Proximity ({p})") });
            }
            if tlo == "mem" || tlo == "ddr" || tlo == "ram" {
                return ("memory", if p.is_empty() { "Memory Proximity".into() } else { format!("Memory Proximity ({p})") });
            }
        }
        // Generic classification by meaningful keywords
        if lo.contains("cpu") || lo.contains("core") || lo.contains("processor") || lo.contains("package") {
            return ("cpu", clean.to_string());
        }
        if lo.contains("gpu") || lo.contains("gfx") || lo.contains("graphics") || lo.contains("adreno") {
            return ("gpu", clean.to_string());
        }
        if lo.contains("npu") || lo.contains("nsp") || lo.contains("neural") {
            return ("npu", clean.to_string());
        }
        if lo.contains("soc") {
            return ("soc", clean.to_string());
        }
        if lo.contains("ddr") || lo.contains("dram") || lo.contains("dimm") || lo.contains("memory") {
            return ("memory", clean.to_string());
        }
        if lo.contains("nvme") || lo.contains("ssd") || lo.contains("disk") || lo.contains("storage") {
            return ("drives", clean.to_string());
        }
        if lo.contains("batt") {
            return ("battery", clean.to_string());
        }
        if lo.contains("wlan") || lo.contains("wifi") || lo.contains("wi-fi") {
            return ("board", "Wi-Fi".into());
        }
        if !clean.is_empty() {
            return ("board", clean.to_string());
        }
    }

    // Fallback when firmware provides no `_STR`: turn `\_SB.TZ00` / `\_TZ.THM0`
    // into clean human labels instead of raw ACPI backslash paths.
    let seg = acpi_zone_seg(raw_path);
    if let Some(num) = seg.strip_prefix("TZ").or_else(|| seg.strip_prefix("THM"))
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
    {
        let n = num.parse::<u32>().unwrap_or(0);
        return ("board", format!("Thermal Zone {n}"));
    }
    if seg.starts_with("CPU") {
        return ("cpu", format!("CPU ({seg})"));
    }
    if seg.starts_with("GPU") || seg.starts_with("GFX") {
        return ("gpu", format!("GPU ({seg})"));
    }
    if seg.starts_with("BAT") {
        return ("battery", format!("Battery ({seg})"));
    }
    if seg.starts_with("SSD") || seg.starts_with("NVME") {
        return ("drives", format!("SSD ({seg})"));
    }
    if seg.starts_with("MEM") || seg.starts_with("DDR") {
        return ("memory", format!("Memory ({seg})"));
    }
    if seg.starts_with("SKIN") {
        return ("board", "Chassis Skin".into());
    }
    if seg.starts_with("PCH") {
        return ("board", "Chipset (PCH)".into());
    }
    if seg.starts_with("VRM") {
        return ("board", "VRM".into());
    }
    if !seg.is_empty() { ("board", seg) } else { ("board", raw_path.to_string()) }
}

/// Format the list of Windows Services hosted by one PID into a compact
/// `"svc:Name1,Name2,+N"` label fitting `MAX_CGROUP_LABEL_LEN` (64 UTF-8 bytes).
pub(crate) fn format_win_services(names: Vec<String>) -> Option<String> {
    let mut clean: Vec<String> = names
        .into_iter()
        .map(|s| s.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r' | '\0')).collect::<String>().trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean.is_empty() {
        return None;
    }
    clean.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then_with(|| a.cmp(b)));
    clean.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

    const MAX_LEN: usize = crate::collect::cgroup::MAX_CGROUP_LABEL_LEN;
    let mut out = String::from("svc:");
    for (idx, name) in clean.iter().enumerate() {
        let rem = clean.len() - idx;
        if idx == 0 {
            let room = MAX_LEN - out.len();
            let take = crate::sys::str_prefix(name, room);
            out.push_str(take);
            if take.len() < name.len() {
                break;
            }
            continue;
        }
        // Leave room for `,+N` suffix if additional services remain after this one.
        let tail_reserve = if rem > 1 { 6 } else { 0 };
        if out.len() + 1 + name.len() + tail_reserve <= MAX_LEN {
            out.push(',');
            out.push_str(name);
        } else {
            let suffix = format!(",+{rem}");
            if out.len() + suffix.len() <= MAX_LEN {
                out.push_str(&suffix);
            }
            break;
        }
    }
    Some(out)
}

/// Well-known Windows Power Plan GUIDs -> friendly display name.
pub(crate) fn power_plan_name(g: &Guid) -> Option<&'static str> {
    // Balanced: 381b4222-f694-41f0-9685-ff5bb260df2e
    const BALANCED: Guid = Guid::new(0x381b_4222, 0xf694, 0x41f0, [0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf, 0x2e]);
    // High Performance: 8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c
    const HIGH_PERF: Guid = Guid::new(0x8c5e_7fda, 0xe8bf, 0x4a96, [0x9a, 0x85, 0xa6, 0xe2, 0x3a, 0x8c, 0x63, 0x5c]);
    // Power Saver: a1841308-3541-4fab-bc81-f71556f20b4a
    const POWER_SAVER: Guid = Guid::new(0xa184_1308, 0x3541, 0x4fab, [0xbc, 0x81, 0xf7, 0x15, 0x56, 0xf2, 0x0b, 0x4a]);
    // Ultimate Performance: e9a42b02-d5df-448d-aa00-03f14749eb61
    const ULTIMATE: Guid = Guid::new(0xe9a4_2b02, 0xd5df, 0x448d, [0xaa, 0x00, 0x03, 0xf1, 0x47, 0x49, 0xeb, 0x61]);
    if *g == BALANCED {
        Some("Balanced")
    } else if *g == HIGH_PERF {
        Some("High Performance")
    } else if *g == POWER_SAVER {
        Some("Power Saver")
    } else if *g == ULTIMATE {
        Some("Ultimate Performance")
    } else {
        None
    }
}

/// Windows 10/11 Power Mode (effective overlay scheme GUID) -> friendly display name.
pub(crate) fn power_mode_name(g: &Guid) -> Option<&'static str> {
    const ZERO: Guid = Guid::new(0, 0, 0, [0; 8]);
    // Balanced: 381b4222-f694-41f0-9685-ff5bb260df2e
    const BALANCED: Guid = Guid::new(0x381b_4222, 0xf694, 0x41f0, [0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf, 0x2e]);
    // Best Power Efficiency (Win11) / Better Battery (Win10): 961cc777-2547-4f9d-8174-7d86181b8a7a
    const EFFICIENCY: Guid = Guid::new(0x961c_c777, 0x2547, 0x4f9d, [0x81, 0x74, 0x7d, 0x86, 0x18, 0x1b, 0x8a, 0x7a]);
    // Best Performance: ded574b5-45a0-4f42-8737-46345c09c238
    const BEST_PERF: Guid = Guid::new(0xded5_74b5, 0x45a0, 0x4f42, [0x87, 0x37, 0x46, 0x34, 0x5c, 0x09, 0xc2, 0x38]);
    // Legacy Win10 slider overlays
    const BETTER_BATTERY: Guid = Guid::new(0x3af9_b8d9, 0x7c97, 0x431d, [0xad, 0x78, 0x34, 0xa8, 0xbf, 0xea, 0x43, 0x9f]);
    const BETTER_PERF: Guid = Guid::new(0x7d24_baa7, 0x0b84, 0x480f, [0x84, 0x0c, 0x1b, 0x07, 0x43, 0xc0, 0x0f, 0x5f]);
    if *g == EFFICIENCY {
        Some("Best Power Efficiency")
    } else if *g == BEST_PERF {
        Some("Best Performance")
    } else if *g == BALANCED || *g == ZERO {
        Some("Balanced")
    } else if *g == BETTER_BATTERY {
        Some("Better Battery")
    } else if *g == BETTER_PERF {
        Some("Better Performance")
    } else {
        None
    }
}

// ---------------------------------------------------------------- pure hot-path helpers

/// Initial `SystemProcessInformation` buffer size in 8-byte words (512 KiB).
pub(crate) const PROC_BUF_INIT_WORDS: usize = 64 * 1024;
/// Retention cap for `Win::proc_buf` / `Procs::win_buf` in 8-byte words (4 MiB).
pub(crate) const PROC_BUF_MAX_RETAIN_WORDS: usize = 512 * 1024;
/// Hard ceiling for a single `SystemProcessInformation` growth attempt (64 MiB).
pub(crate) const PROC_BUF_HARD_LIMIT_WORDS: usize = 8 * 1024 * 1024;

/// Compute the next `u64`-word capacity for `NtQuerySystemInformation(SystemProcessInformation)`
/// after `STATUS_INFO_LENGTH_MISMATCH`. Uses saturating arithmetic (safe under
/// `overflow-checks = true`) and bounds growth to `PROC_BUF_HARD_LIMIT_WORDS`.
pub(crate) fn next_proc_buf_words(cur_cap_words: usize, ret_bytes: u32) -> Option<usize> {
    let cur_bytes = cur_cap_words.saturating_mul(8);
    let base_bytes = (ret_bytes as usize).max(cur_bytes).max(PROC_BUF_INIT_WORDS * 8);
    let grown_bytes = base_bytes.saturating_mul(5) / 4;
    let mut words = grown_bytes.div_ceil(8).max(cur_cap_words.saturating_add(1024));
    if cur_cap_words >= PROC_BUF_HARD_LIMIT_WORDS {
        return None;
    }
    if words > PROC_BUF_HARD_LIMIT_WORDS {
        words = PROC_BUF_HARD_LIMIT_WORDS;
    }
    Some(words)
}

/// Case-insensitive ASCII prefix match directly on a NUL-terminated (or
/// bounded) UTF-16 slice, with zero heap allocation. `prefix_lower` must be
/// lowercase ASCII bytes.
pub(crate) fn wide_starts_with_ascii_ci(wide: &[u16], prefix_lower: &[u8]) -> bool {
    if wide.len() < prefix_lower.len() {
        return false;
    }
    for (&w, &p) in wide.iter().zip(prefix_lower) {
        if w == 0 || w >= 0x80 || (w as u8).to_ascii_lowercase() != p {
            return false;
        }
    }
    true
}

/// Strip a trailing `.exe` (ASCII case-insensitive) from a UTF-16 image name
/// without allocating.
pub(crate) fn strip_exe_utf16(name: &[u16]) -> &[u16] {
    if name.len() >= 4 {
        let tail = &name[name.len() - 4..];
        if tail[0] == b'.' as u16
            && (tail[1] == b'e' as u16 || tail[1] == b'E' as u16)
            && (tail[2] == b'x' as u16 || tail[2] == b'X' as u16)
            && (tail[3] == b'e' as u16 || tail[3] == b'E' as u16)
        {
            return &name[..name.len() - 4];
        }
    }
    name
}

/// Format `\\.\PhysicalDrive{n}\0` into a fixed stack UTF-16 buffer (zero
/// heap allocation). Supports `0..=999`.
pub(crate) fn physical_drive_wide(n: usize) -> ([u16; 24], usize) {
    const PREFIX: &[u8] = br"\\.\PhysicalDrive";
    let mut buf = [0u16; 24];
    for (dst, &b) in buf.iter_mut().zip(PREFIX) {
        *dst = u16::from(b);
    }
    let mut len = PREFIX.len();
    let mut tmp = [0u8; 20];
    let mut d = 0usize;
    let mut v = n;
    loop {
        tmp[d] = b'0' + (v % 10) as u8;
        d += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while d > 0 && len + 1 < buf.len() {
        d -= 1;
        buf[len] = u16::from(tmp[d]);
        len += 1;
    }
    buf[len] = 0;
    (buf, len)
}

/// Per-logical-processor efficiency classification from
/// `GetSystemCpuSetInformation` (ordered by `(group, logical_processor)` to
/// match `SystemProcessorPerformanceInformation`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CpuClusters {
    /// `true` for cores in the lowest `EfficiencyClass` on heterogeneous CPUs
    /// (Snapdragon X / X2, Intel Hybrid, AMD Zen 4c/5c). Empty on homogeneous CPUs.
    pub is_efficiency: Vec<bool>,
    /// Non-zero only when all efficiency cores form the contiguous prefix
    /// `0..leading_e` (as on Snapdragon X2 Elite and Apple Silicon), so
    /// `cores.e` matches `bedside-proto`'s prefix contract.
    pub leading_e: usize,
    /// Per-logical-core cluster map (`E`, `P`, `S`), one ASCII character per
    /// logical CPU in `(group, logical_processor)` order. Empty on homogeneous CPUs.
    pub types: String,
    /// Sorted `(group, logical_processor)` keys parallel to `types` for exact
    /// lookup of PerfLib `Processor Information` (`group,proc`) instances.
    pub core_keys: Vec<(u16, u8)>,
    /// Tier (`Some(b'E' | b'P' | b'S')`) of each hardware CPU cluster indexed by
    /// first-seen `(group, last_level_cache_index)` in `(group, lp)` order.
    /// A cluster whose LLC is shared by mixed tiers (e.g. Intel Hybrid L3) is
    /// `None` so thermal zones are never misattributed. Empty on homogeneous CPUs.
    pub cluster_tiers: Vec<Option<u8>>,
}

impl CpuClusters {
    /// Return the tier byte (`b'E'`, `b'P'`, `b'S'`) for logical processor `(group, lp)`.
    pub fn tier_of(&self, group: u16, lp: u16) -> Option<u8> {
        let lp = u8::try_from(lp).ok()?;
        let idx = self.core_keys.binary_search(&(group, lp)).ok()?;
        self.types.as_bytes().get(idx).copied()
    }
}

/// Parse a raw `SYSTEM_CPU_SET_INFORMATION` stream into [`CpuClusters`].
/// Pure logic compiled on every platform for CI tests.
pub(crate) fn parse_cpu_sets(bytes: &[u8]) -> CpuClusters {
    const CPU_SET_INFORMATION: u32 = 0;
    const MIN_RECORD: usize = 24;
    const MAX_CORES: usize = 1024;
    let mut entries: Vec<(u16, u8, u8, u8)> = Vec::new();
    let mut off = 0usize;
    while off.checked_add(MIN_RECORD).is_some_and(|end| end <= bytes.len()) {
        let size = le_u32(bytes, off) as usize;
        if size < MIN_RECORD || off.checked_add(size).is_none_or(|end| end > bytes.len()) {
            break;
        }
        let ty = le_u32(bytes, off + 4);
        if ty == CPU_SET_INFORMATION && entries.len() < MAX_CORES {
            let group = le_u16(bytes, off + 12);
            let lp = bytes[off + 14];
            let llc = bytes[off + 16];
            let eff = bytes[off + 18];
            entries.push((group, lp, llc, eff));
        }
        off += size;
    }
    entries.sort_unstable_by_key(|&(g, lp, _, _)| (g, lp));
    entries.dedup_by_key(|&mut (g, lp, _, _)| (g, lp));
    let Some(&(_, _, _, first_eff)) = entries.first() else {
        return CpuClusters::default();
    };
    let (mut min_eff, mut max_eff) = (first_eff, first_eff);
    let mut distinct_eff = [first_eff; 3];
    let mut n_distinct = 1usize;
    for &(_, _, _, eff) in &entries {
        min_eff = min_eff.min(eff);
        max_eff = max_eff.max(eff);
        if !distinct_eff[..n_distinct].contains(&eff) && n_distinct < distinct_eff.len() {
            distinct_eff[n_distinct] = eff;
            n_distinct += 1;
        }
    }
    if min_eff == max_eff {
        return CpuClusters::default();
    }
    let is_efficiency: Vec<bool> = entries.iter().map(|&(_, _, _, eff)| eff == min_eff).collect();
    let first_p = is_efficiency.iter().position(|&e| !e).unwrap_or(is_efficiency.len());
    let leading_e = if first_p > 0 && is_efficiency[first_p..].iter().all(|&e| !e) { first_p } else { 0 };
    let three_tier = n_distinct >= 3;
    let types: String = entries
        .iter()
        .map(|&(_, _, _, eff)| {
            if eff == min_eff {
                'E'
            } else if three_tier && eff == max_eff {
                'S'
            } else {
                'P'
            }
        })
        .collect();
    let core_keys: Vec<(u16, u8)> = entries.iter().map(|&(g, lp, _, _)| (g, lp)).collect();
    let mut llc_keys: Vec<(u16, u8)> = Vec::new();
    let mut cluster_tiers: Vec<Option<u8>> = Vec::new();
    for (&(group, _, llc, _), &tier) in entries.iter().zip(types.as_bytes()) {
        if let Some(ci) = llc_keys.iter().position(|&k| k == (group, llc)) {
            if cluster_tiers[ci] != Some(tier) {
                cluster_tiers[ci] = None;
            }
        } else {
            llc_keys.push((group, llc));
            cluster_tiers.push(Some(tier));
        }
    }
    // If every LP reported a distinct LLC even though at least one tier has
    // multiple cores, LastLevelCacheIndex tracks private per-core caches
    // rather than hardware clusters; refuse to index cluster thermal zones by LP.
    if llc_keys.len() == entries.len() && entries.len() > n_distinct {
        cluster_tiers.clear();
    }
    CpuClusters { is_efficiency, leading_e, types, core_keys, cluster_tiers }
}

/// Sum `(total_bytes, used_bytes)` across a `SYSTEM_PAGEFILE_INFORMATION`
/// linked list written by `NtQuerySystemInformation(18)`.
pub(crate) fn parse_pagefiles(bytes: &[u8], page_size: u64) -> (u64, u64) {
    let page = if page_size > 0 { page_size } else { 4096 };
    let (mut total, mut used, mut off) = (0u64, 0u64, 0usize);
    // SYSTEM_PAGEFILE_INFORMATION: NextEntryOffset, TotalSize, TotalInUse, PeakUsage (all u32)
    while off.checked_add(16).is_some_and(|end| end <= bytes.len()) {
        let next = le_u32(bytes, off) as usize;
        let sz = u64::from(le_u32(bytes, off + 4));
        let in_use = u64::from(le_u32(bytes, off + 8));
        total = total.saturating_add(sz.saturating_mul(page));
        used = used.saturating_add(in_use.saturating_mul(page));
        if next == 0 {
            break;
        }
        let Some(next_off) = off.checked_add(next) else { break };
        off = next_off;
    }
    (total, used)
}

// ---------------------------------------------------------------- compile-time layout assertions

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<StoragePropertyQuery>() == 12);
    assert!(std::mem::offset_of!(StoragePropertyQuery, property_id) == 0);
    assert!(std::mem::offset_of!(StoragePropertyQuery, query_type) == 4);
    assert!(std::mem::offset_of!(StoragePropertyQuery, additional_parameters) == 8);

    assert!(std::mem::size_of::<StorageTemperatureInfo>() == 16);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, index) == 0);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, temperature) == 2);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, over_threshold) == 4);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, under_threshold) == 6);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, over_threshold_changeable) == 8);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, under_threshold_changeable) == 9);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, event_generated) == 10);

    assert!(std::mem::size_of::<StorageTemperatureDataDescriptorHeader>() == 24);
    assert!(std::mem::size_of::<StorageTemperatureDataDescriptor>() == 40);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, critical_temperature) == 8);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, warning_temperature) == 10);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, info_count) == 12);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, temperature_info) == 24);

    assert!(std::mem::size_of::<WlanInterfaceInfo>() == 532);
    assert!(std::mem::offset_of!(WlanInterfaceInfo, interface_guid) == 0);
    assert!(std::mem::offset_of!(WlanInterfaceInfo, description) == 16);
    assert!(std::mem::offset_of!(WlanInterfaceInfo, state) == 528);
    assert!(std::mem::size_of::<WlanInterfaceInfoList>() == 540);
    assert!(std::mem::offset_of!(WlanInterfaceInfoList, items) == 8);

    assert!(std::mem::size_of::<Dot11Ssid>() == 36);
    assert!(std::mem::size_of::<WlanAssociationAttributes>() == 68);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, dot11_bss_type) == 36);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, dot11_bssid) == 40);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, dot11_phy_type) == 48);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, wlan_signal_quality) == 56);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, rx_rate) == 60);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, tx_rate) == 64);

    assert!(std::mem::size_of::<WlanConnectionAttributes>() == 604);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, is_state) == 0);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, wlan_connection_mode) == 4);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, profile_name) == 8);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, association) == 520);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, security) == 588);

    assert!(std::mem::size_of::<SpDeviceInterfaceData>() == 32);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, cb_size) == 0);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, interface_class_guid) == 4);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, flags) == 20);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, reserved) == 24);
    assert!(std::mem::size_of::<SpDeviceInterfaceDetailDataW>() == 8);
    assert!(std::mem::offset_of!(SpDeviceInterfaceDetailDataW, cb_size) == 0);
    assert!(std::mem::offset_of!(SpDeviceInterfaceDetailDataW, device_path) == 4);

    assert!(std::mem::size_of::<BatteryQueryInformation>() == 12);
    assert!(std::mem::size_of::<BatteryInformation>() == 36);
    assert!(std::mem::offset_of!(BatteryInformation, designed_capacity) == 12);
    assert!(std::mem::offset_of!(BatteryInformation, full_charged_capacity) == 16);
    assert!(std::mem::offset_of!(BatteryInformation, cycle_count) == 32);
    assert!(std::mem::size_of::<BatteryWaitStatus>() == 20);
    assert!(std::mem::size_of::<BatteryStatus>() == 16);
    assert!(std::mem::offset_of!(BatteryStatus, power_state) == 0);
    assert!(std::mem::offset_of!(BatteryStatus, capacity) == 4);
    assert!(std::mem::offset_of!(BatteryStatus, voltage) == 8);
    assert!(std::mem::offset_of!(BatteryStatus, rate) == 12);
};

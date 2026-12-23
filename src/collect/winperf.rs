//! PerfLib V2 consumer. Query energy and clocks together; reading ACPI
//! thermal zones can take several ms, so query them on the 5 s tick.
#![cfg_attr(not(windows), allow(dead_code))]

use super::winsensors::Guid;
use crate::series::{Registry, Sample};
use std::collections::BTreeMap;

// Stable provider IDs, not the localized counter names or PDH title indexes.
// PerfQueryCounterSetRegistrationInfo: Thermal Zone Information, Energy
// Meter and Processor Information, respectively.
const THERMAL: Guid = Guid { d1: 0x52bc5412, d2: 0xdac2, d3: 0x449c, d4: [0x8b, 0xc2, 0x96, 0x44, 0x38, 0x88, 0xfe, 0x6b] };
const METER: Guid = Guid { d1: 0x06ebf20d, d2: 0x17fb, d3: 0x4338, d4: [0xa0, 0x8d, 0x7a, 0x99, 0xf1, 0x7c, 0xa6, 0x78] };
const POWER_METER: Guid = Guid { d1: 0xad8644c4, d2: 0xae02, d3: 0x4b22, d4: [0x99, 0x0d, 0x52, 0xb4, 0x91, 0xf9, 0x1c, 0x26] };
const PROCESSOR: Guid = Guid { d1: 0xb4fc721a, d2: 0x0378, d3: 0x476f, d4: [0x89, 0xba, 0xa5, 0xa7, 0x9f, 0x81, 0x0b, 0x36] };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Counter {
    Temperature,
    PassiveLimit,
    ThrottleReason,
    Energy,
    Time,
    PowerMeter,
    Frequency,
    Base,
}
use Counter::*;
pub(crate) type Spec = (Guid, u32, Counter);
pub(crate) const ZONES: [Spec; 3] = [(THERMAL, 3, Temperature), (THERMAL, 1, PassiveLimit), (THERMAL, 2, ThrottleReason)];
pub(crate) const RATES: [Spec; 5] = [(METER, 2, Energy), (METER, 1, Time), (POWER_METER, 1, PowerMeter), (PROCESSOR, 33, Frequency), (PROCESSOR, 34, Base)];

/// PERF_COUNTER_IDENTIFIER with a padded L"*" instance name (perflib.h).
#[repr(C, align(8))]
#[derive(Clone, Copy, Default)]
struct Identifier {
    set: Guid,
    status: u32,
    size: u32,
    counter: u32,
    instance: u32,
    index: u32,
    reserved: u32,
    name: [u16; 4],
}
const _: () = assert!(size_of::<Identifier>() == 48 && std::mem::offset_of!(Identifier, name) == 40);

fn dword(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// Each size includes the header and padding. Bound every child by its
/// parent, even if the next counter would have enough bytes to read it.
fn block<'a>(bytes: &mut &'a [u8], size_at: usize, min: usize) -> Option<&'a [u8]> {
    let n = dword(bytes, size_at)? as usize;
    if n < min || !n.is_multiple_of(8) {
        return None;
    }
    let (b, rest) = bytes.split_at_checked(n)?;
    *bytes = rest;
    Some(b)
}

fn parse(mut data: &[u8], order: &[Counter], name: &mut String, mut read: impl FnMut(Counter, &str, u64)) -> Option<()> {
    let header = block(&mut data, 0, 48)?; // PERF_DATA_HEADER
    if dword(header, 4)? as usize != order.len() {
        return None;
    }
    let mut counters = &header[48..];
    for &kind in order {
        let c = block(&mut counters, 8, 16)?; // PERF_COUNTER_HEADER
        const PERF_MULTIPLE_INSTANCES: u32 = 4;
        if dword(c, 0)? != 0 || dword(c, 4)? != PERF_MULTIPLE_INSTANCES {
            continue;
        }
        let multi = block(&mut &c[16..], 0, 8)?; // PERF_MULTI_INSTANCES
        let mut rows = &multi[8..];
        for _ in 0..dword(multi, 4)? {
            let inst = block(&mut rows, 0, 16)?; // PERF_INSTANCE_HEADER
            let value = block(&mut rows, 4, 16)?; // PERF_COUNTER_DATA
            let v = match dword(value, 0)? {
                4 => u64::from(dword(value, 8)?),
                8 => u64::from_le_bytes(value[8..16].try_into().ok()?),
                _ => continue,
            };
            name.clear();
            let words = inst[8..].as_chunks::<2>().0.iter().map(|&w| u16::from_le_bytes(w));
            for ch in char::decode_utf16(words) {
                match ch.unwrap_or(char::REPLACEMENT_CHARACTER) {
                    '\0' => {
                        if matches!(kind, Energy | Time | PowerMeter) {
                            name.make_ascii_lowercase();
                        }
                        read(kind, name, v);
                        break;
                    }
                    c => name.push(c),
                }
            }
        }
    }
    Some(())
}

/// Join the two counters by instance name, not position (queries can
/// reorder instances). A missing half or a reset costs one baseline.
#[derive(Default)]
struct Pair {
    cur: [Option<u64>; 2],
    prev: Option<(u64, u64)>,
    last_val: Option<f64>,
}

impl Pair {
    fn ratio(&mut self, base32: bool) -> Option<f64> {
        let [n, d] = std::mem::take(&mut self.cur);
        let (old_n, old_d) = std::mem::replace(&mut self.prev, n.zip(d))?;
        let dn = n?.checked_sub(old_n)?;
        let dd = if base32 { u64::from((d? as u32).wrapping_sub(old_d as u32)) } else { d?.checked_sub(old_d)? };
        (dd > 0).then(|| dn as f64 / dd as f64)
    }
}

fn pair<'a>(map: &'a mut BTreeMap<String, Pair>, name: &str) -> &'a mut Pair {
    if !map.contains_key(name) {
        map.insert(name.to_owned(), Pair::default());
    }
    map.get_mut(name).unwrap()
}

const SYSTEM_RAIL_IDX: usize = 4;

const RAILS: [(&str, &str, &str); 6] = [
    ("cpu_cluster_", "p.cpu", "CPU Package"),
    ("gpu", "p.gpu", "GPU"),
    ("npu", "p.npu", "NPU"),
    ("memory", "p.dram", "Memory"),
    ("system", "p.sys", "System Total"),
    ("psu_usb", "p.in", "DC In"),
];

/// Additional SoC rails (Snapdragon X / X2, etc.) shown in the Sensors panel
/// without adding redundant power series or double-counting into `p.sys`.
const EXTRA_RAILS: [(&str, &str); 4] = [("soc", "SoC Total"), ("infra", "SoC Fabric"), ("multimedia", "Media Engine"), ("usbc_total", "USB-C")];

fn rail(name: &str) -> Option<usize> {
    let key = if let Some(cluster) = name.strip_prefix("cpu_cluster_") {
        cluster.parse::<u16>().ok()?;
        "cpu_cluster_"
    } else {
        name
    };
    RAILS.iter().position(|&(instance, _, _)| instance == key)
}

fn extra_rail(name: &str) -> Option<usize> {
    EXTRA_RAILS.iter().position(|&(instance, _)| instance == name)
}

/// Map Windows thermal zone `% Passive Limit` (100 = nominal) and `Throttle
/// Reasons` bitmask to `bedside`'s `thermal` scale (`0` nominal, `1` fair,
/// `2` serious, `3` critical).
pub(crate) fn thermal_level(passive_min: Option<u64>, throttle_reasons: u64) -> Option<i64> {
    if passive_min.is_none() && throttle_reasons == 0 {
        return None;
    }
    let p = passive_min.unwrap_or(100);
    Some(if p <= 50 {
        3
    } else if p <= 75 {
        2
    } else if p < 100 || throttle_reasons != 0 {
        1
    } else {
        0
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
struct ZoneReading {
    raw: String,
    group: &'static str,
    label: String,
    /// 0-based hardware CPU cluster index when ACPI `_STR` names a
    /// `"CPU Cluster N"` zone, used to aggregate `t.cpu.{e,p,s}`.
    cpu_cluster: Option<usize>,
    temp: f64,
    /// The zone has reported two different temperatures since it was first
    /// read, so it is a live sensor rather than a frozen firmware value.
    varied: bool,
}

#[derive(Default)]
pub(super) struct Readings {
    name: String,
    cores: BTreeMap<(u16, u16), Pair>,
    meters: BTreeMap<String, Pair>,
    zones: Vec<ZoneReading>,
    /// Cached hottest CPU / GPU / NPU zone temps, recomputed only on 5 s zone ticks.
    cpu_temp: Option<f64>,
    gpu_temp: Option<f64>,
    npu_temp: Option<f64>,
    /// ACPI DSDT/SSDT `_STR` descriptions and constant `_TMP` placeholders.
    acpi: super::winsensors::AcpiThermalZones,
    passive_min: Option<u64>,
    throttle_reasons: u64,
    watts: [Option<f64>; RAILS.len()],
    extra_watts: [Option<f64>; EXTRA_RAILS.len()],
    ids: [Option<u32>; RAILS.len()],
    temp_id: Option<u32>,
    cluster_temp_ids: [Option<u32>; 3],
    npu_temp_id: Option<u32>,
    thermal_id: Option<u32>,
}

impl Readings {
    pub(super) fn with_acpi_zones(acpi: super::winsensors::AcpiThermalZones) -> Self {
        Self { acpi, ..Default::default() }
    }

    fn recompute_zone_temps(&mut self) {
        let mut cpu_max: Option<f64> = None;
        let mut any_max: Option<f64> = None;
        let mut gpu_max: Option<f64> = None;
        let mut npu_max: Option<f64> = None;
        for z in &self.zones {
            // Without a CPU zone, fall back only to zones seen to change: a
            // desktop board's lone ACPI zone is often a frozen value.
            if z.varied {
                any_max = Some(any_max.map_or(z.temp, |m| m.max(z.temp)));
            }
            if z.group == "cpu" {
                cpu_max = Some(cpu_max.map_or(z.temp, |m| m.max(z.temp)));
            } else if z.group == "gpu" {
                gpu_max = Some(gpu_max.map_or(z.temp, |m| m.max(z.temp)));
            } else if z.group == "npu" {
                npu_max = Some(npu_max.map_or(z.temp, |m| m.max(z.temp)));
            }
        }
        self.cpu_temp = cpu_max.or(any_max);
        self.gpu_temp = gpu_max;
        self.npu_temp = npu_max;
    }

    /// Hottest active GPU thermal zone (when firmware identifies one via ACPI `_STR`,
    /// e.g. Snapdragon X2 Elite `TZ6` = `"GPU Thermal Zone"`).
    pub(super) fn gpu_temp(&self) -> Option<f64> {
        self.gpu_temp
    }

    /// Hottest active NPU thermal zone (when firmware identifies one via ACPI `_STR`,
    /// e.g. Snapdragon X2 Elite `TZ11` = `"NSP Thermal Zone"`).
    #[cfg(test)]
    pub(super) fn npu_temp(&self) -> Option<f64> {
        self.npu_temp
    }

    /// Hottest active CPU cluster thermal zone per tier `[E, P, S]`, matched
    /// against `clusters.cluster_tiers` using ACPI `_STR` `"CPU Cluster N"`
    /// indices. Multiple hardware clusters sharing a tier (e.g. Snapdragon X2
    /// Elite's two P-core clusters `TZ1` and `TZ2`) take the maximum. Rejects
    /// duplicate ACPI leaf names across zones so an unrelated zone sharing a
    /// leaf NameSeg never contributes to a tier reading.
    pub(super) fn cluster_temps(&self, clusters: &super::winsensors::CpuClusters) -> [Option<f64>; 3] {
        if clusters.cluster_tiers.is_empty() {
            return [None; 3];
        }
        let mut max = [None::<f64>; 3];
        for (zi, z) in self.zones.iter().enumerate() {
            let Some(ci) = z.cpu_cluster else { continue };
            let seg = super::winsensors::acpi_zone_seg(&z.raw);
            if self.zones.iter().enumerate().any(|(oj, other)| oj != zi && super::winsensors::acpi_zone_seg(&other.raw) == seg) {
                continue;
            }
            let idx = match clusters.cluster_tiers.get(ci).copied().flatten() {
                Some(b'E') => 0,
                Some(b'P') => 1,
                Some(b'S') => 2,
                _ => continue,
            };
            max[idx] = Some(max[idx].map_or(z.temp, |m| m.max(z.temp)));
        }
        max
    }

    /// Mean actual frequency (MHz) per cluster tier `[E, P, S]` from the latest
    /// `Processor Information` readings, matched against `clusters`.
    pub(super) fn cluster_mhz(&self, clusters: &super::winsensors::CpuClusters) -> [Option<f64>; 3] {
        if clusters.core_keys.is_empty() {
            return [None; 3];
        }
        let mut sum = [0.0f64; 3];
        let mut cnt = [0u32; 3];
        for (&(g, p), core) in &self.cores {
            let Some(mhz) = core.last_val else { continue };
            let idx = match clusters.tier_of(g, p) {
                Some(b'E') => 0,
                Some(b'P') => 1,
                Some(b'S') => 2,
                _ => continue,
            };
            sum[idx] += mhz;
            cnt[idx] += 1;
        }
        [0, 1, 2].map(|i| (cnt[i] > 0).then(|| sum[i] / f64::from(cnt[i])))
    }

    fn update(&mut self, data: &[u8], order: &[Counter], on_battery: bool) -> Option<f64> {
        let mut nz = 0;
        let mut min_passive: Option<u64> = None;
        let mut throttle_mask = 0u64;
        let mut pm_total: Option<f64> = None;
        let mut pm_sum = 0.0f64;
        let mut pm_any = false;
        // Placeholder zones (constant ACPI `_TMP`) are dropped entirely; their
        // passive limit and throttle reasons wait until the temperature
        // counter has confirmed which zones those are.
        let mut constant_zones: Vec<String> = Vec::new();
        let mut zone_limits: Vec<(String, Counter, u64)> = Vec::new();
        let ok = parse(data, order, &mut self.name, |kind, name, v| match kind {
            Temperature => {
                if self.acpi.is_constant(name, v) {
                    constant_zones.push(name.to_owned());
                    return;
                }
                // High Precision Temperature is in tenths of kelvin. Some
                // firmware publishes inactive zones as zero.
                let c = v as f64 / 10.0 - 273.15;
                if (0.0..=125.0).contains(&c) && !name.is_empty() {
                    if nz == self.zones.len() {
                        self.zones.push(ZoneReading::default());
                    }
                    let z = &mut self.zones[nz];
                    if z.raw != name {
                        let seg = super::winsensors::acpi_zone_seg(name);
                        let acpi_str = self.acpi.names.get(&seg).map(String::as_str);
                        let (group, label) = super::winsensors::friendly_acpi_zone(name, acpi_str);
                        z.raw.clear();
                        z.raw.push_str(name);
                        z.group = group;
                        z.label = label;
                        z.cpu_cluster = super::winsensors::acpi_cpu_cluster_index(acpi_str);
                        z.varied = false;
                    } else if z.temp != c {
                        z.varied = true;
                    }
                    z.temp = c;
                    nz += 1;
                }
            }
            PassiveLimit | ThrottleReason if !name.is_empty() && !self.acpi.constant_tmp.is_empty() => {
                zone_limits.push((name.to_owned(), kind, v));
            }
            PassiveLimit => {
                if v <= 100 && !name.is_empty() {
                    min_passive = Some(min_passive.map_or(v, |m| m.min(v)));
                }
            }
            ThrottleReason => {
                if !name.is_empty() {
                    throttle_mask |= v;
                }
            }
            PowerMeter => {
                // ACPI Power Meter reports milliwatts. Prefer _total when
                // present; otherwise sum individual meters.
                if v > 0 && v < 10_000_000 {
                    let w = v as f64 / 1000.0;
                    if name == "_total" {
                        pm_total = Some(w);
                    } else if !name.is_empty() {
                        pm_sum += w;
                        pm_any = true;
                    }
                }
            }
            Frequency | Base => {
                // group,processor; omit both _Total and group,_Total.
                if let Some((g, p)) = name.split_once(',')
                    && let (Ok(gn), Ok(pn)) = (g.parse::<u16>(), p.parse::<u16>())
                {
                    self.cores.entry((gn, pn)).or_default().cur[usize::from(kind == Base)] = Some(v);
                }
            }
            Energy | Time => pair(&mut self.meters, name).cur[usize::from(kind == Time)] = Some(v),
        });
        for (name, kind, v) in zone_limits {
            if constant_zones.contains(&name) {
                continue;
            }
            match kind {
                PassiveLimit if v <= 100 => min_passive = Some(min_passive.map_or(v, |m| m.min(v))),
                ThrottleReason => throttle_mask |= v,
                _ => {}
            }
        }
        // Only replace the sources this query sampled. A failed thermal
        // read clears the held zones but must not reset either rate baseline.
        let is_zones = order.iter().any(|c| matches!(c, Temperature | PassiveLimit | ThrottleReason));
        let is_rates = order.iter().any(|c| matches!(c, Energy | Time | PowerMeter | Frequency | Base));
        if is_zones {
            self.zones.truncate(if ok.is_some() { nz } else { 0 });
            self.passive_min = if ok.is_some() { min_passive } else { None };
            self.throttle_reasons = if ok.is_some() { throttle_mask } else { 0 };
            self.recompute_zone_temps();
            if !is_rates {
                return None;
            }
        }
        self.watts.fill(None);
        self.extra_watts.fill(None);
        if ok.is_none() {
            self.cores.clear();
            self.meters.clear();
            return None;
        }
        self.meters.retain(|name, meter| {
            // Energy in pWh, Time in ms: 1 pWh/ms = 3.6e-6 W.
            if let Some(w) = meter.ratio(false).map(|r| r * 3.6e-6) {
                if let Some(i) = rail(name) {
                    if name != "psu_usb" || (!on_battery && w > 0.0) {
                        *self.watts[i].get_or_insert(0.0) += w;
                    }
                } else if let Some(ei) = extra_rail(name) {
                    *self.extra_watts[ei].get_or_insert(0.0) += w;
                }
            }
            meter.prev.is_some()
        });
        if self.watts[SYSTEM_RAIL_IDX].is_none() {
            self.watts[SYSTEM_RAIL_IDX] = pm_total.or_else(|| pm_any.then_some(pm_sum));
        }
        // Actual Frequency is PERF_AVERAGE_BULK: delta numerator / delta
        // 32-bit base, in MHz. A parked core may have no base ticks.
        let (mut sum, mut n) = (0.0, 0);
        self.cores.retain(|_, core| {
            core.last_val = core.ratio(true).filter(|v| (1.0..=20000.0).contains(v));
            if let Some(mhz) = core.last_val {
                sum += mhz;
                n += 1;
            }
            core.prev.is_some()
        });
        (n > 0).then(|| sum / f64::from(n))
    }

    pub(super) fn clear_zones(&mut self) {
        self.zones.clear();
        self.cpu_temp = None;
        self.gpu_temp = None;
        self.npu_temp = None;
        self.passive_min = None;
        self.throttle_reasons = 0;
    }

    pub(super) fn record(&mut self, reg: &mut Registry, s: &mut Sample) {
        if let Some(t) = self.cpu_temp {
            s.set_f(*self.temp_id.get_or_insert_with(|| reg.add("t.cpu", 1)), 1, t);
        }
        if let Some(t) = self.npu_temp {
            s.set_f(*self.npu_temp_id.get_or_insert_with(|| reg.add("t.npu", 1)), 1, t);
        }
        if let Some(lvl) = thermal_level(self.passive_min, self.throttle_reasons) {
            s.set(*self.thermal_id.get_or_insert_with(|| reg.add("thermal", 1)), lvl);
        }
        for (i, &(_, series, _)) in RAILS.iter().enumerate() {
            if let Some(w) = self.watts[i] {
                s.set_f(*self.ids[i].get_or_insert_with(|| reg.add(series, 10)), 10, w);
            }
        }
    }

    /// Record honest per-cluster CPU temperatures (`t.cpu.e`, `t.cpu.p`, `t.cpu.s`)
    /// when ACPI `_STR` exposes `"CPU Cluster N"` thermal zones matching distinct
    /// heterogeneous hardware clusters.
    pub(super) fn record_cluster_temps(&mut self, clusters: &super::winsensors::CpuClusters, reg: &mut Registry, s: &mut Sample) {
        const NAMES: [&str; 3] = ["t.cpu.e", "t.cpu.p", "t.cpu.s"];
        for (i, temp) in self.cluster_temps(clusters).into_iter().enumerate() {
            if let Some(t) = temp {
                let id = *self.cluster_temp_ids[i].get_or_insert_with(|| reg.add(NAMES[i], 1));
                s.set_f(id, 1, t);
            }
        }
    }

    /// A working Energy Meter CPU rail wins. Never publish two packages
    /// (and never add the core subdomain to the package total).
    fn rapl(&self, power: Option<crate::win_helper::power::Power>) -> [Option<i32>; 2] {
        let Some(power) = power else { return [None, None] };
        [power.package.filter(|_| self.watts[0].is_none()), power.cores]
    }

    pub(super) fn record_rapl(&self, power: Option<crate::win_helper::power::Power>, reg: &mut Registry, s: &mut Sample) {
        for (name, watts) in ["p.pkg", "p.core"].into_iter().zip(self.rapl(power)) {
            if let Some(v) = watts {
                s.set(reg.add(name, 10), v.into());
            }
        }
    }

    pub(super) fn write_rapl(&self, power: Option<crate::win_helper::power::Power>, out: &mut String) {
        for (label, watts) in ["CPU Package", "CPU Cores"].into_iter().zip(self.rapl(power)) {
            crate::sensors::write_row(out, "power", label, "W", watts.map(|v| f64::from(v) / 10.0), None);
        }
    }

    /// Each logical processor's Actual Frequency over the last interval, in
    /// the sensors panel's `frequency` group (live only, as on Linux: a
    /// series per core would be the largest part of the store). Hybrid CPUs
    /// label cores by tier (`E-core 0`), like Linux.
    pub(super) fn write_core_clocks(&self, clusters: &super::winsensors::CpuClusters, out: &mut String) {
        let tiers = clusters.types.as_bytes();
        for (n, (&(g, p), core)) in self.cores.iter().enumerate() {
            let cpu = u8::try_from(p).ok().and_then(|lp| clusters.core_keys.binary_search(&(g, lp)).ok());
            let label = match cpu {
                Some(i) if tiers.len() == clusters.core_keys.len() => crate::sensors::cpu_freq_label(tiers, i),
                _ => crate::sensors::cpu_freq_label(&[], n),
            };
            crate::sensors::write_row(out, "frequency", &label, "MHz", core.last_val, None);
        }
    }

    pub(super) fn has_gpu_power(&self) -> bool {
        self.ids[1].is_some()
    }

    pub(super) fn has_sensors(&self) -> bool {
        !self.zones.is_empty() || self.watts.iter().any(Option::is_some) || self.extra_watts.iter().any(Option::is_some)
    }

    pub(super) fn write_sensors(&self, out: &mut String) {
        for ((_, _, label), w) in RAILS.into_iter().zip(self.watts) {
            crate::sensors::write_row(out, "power", label, "W", w, None);
        }
        for ((_, label), w) in EXTRA_RAILS.into_iter().zip(self.extra_watts) {
            crate::sensors::write_row(out, "power", label, "W", w, None);
        }
        for z in &self.zones {
            crate::sensors::write_row(out, z.group, &z.label, "C", Some(z.temp), None);
        }
        if let Some(p) = self.passive_min.filter(|&p| p < 100) {
            crate::sensors::write_row(out, "cpu", "Thermal Limit", "%", Some(p as f64), Some(100.0));
        }
    }
}

fn data(buf: &mut Vec<u64>, mut query: impl FnMut(&mut [u64], &mut u32) -> u32) -> Option<&[u8]> {
    const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
    let mut used = 0;
    for _ in 0..2 {
        let bytes = size_of_val(buf.as_slice()) as u32;
        let status = query(buf, &mut used);
        match status {
            0 if used <= bytes => {
                // SAFETY: the initialized prefix, borrowed until the next query.
                return Some(unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), used as usize) });
            }
            ERROR_NOT_ENOUGH_MEMORY if used > bytes && used <= 1024 * 1024 => buf.resize((used as usize).div_ceil(8), 0),
            _ => return None,
        }
    }
    None
}

#[cfg(windows)]
pub(super) use native::Queries;

#[cfg(windows)]
pub(crate) mod native {
    use super::*;
    pub(crate) use super::{RATES, ZONES};

    const ERROR_ACCESS_DENIED: u32 = 5;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn PerfOpenQueryHandle(machine: *const u16, query: *mut usize) -> u32;
        fn PerfCloseQueryHandle(query: usize) -> u32;
        fn PerfAddCounters(query: usize, counters: *mut Identifier, bytes: u32) -> u32;
        fn PerfQueryCounterInfo(query: usize, counters: *mut Identifier, bytes: u32, used: *mut u32) -> u32;
        fn PerfQueryCounterData(query: usize, data: *mut u64, bytes: u32, used: *mut u32) -> u32;
    }

    #[derive(Default)]
    pub(in crate::collect) struct Queries {
        rates: Option<Query>,
        zones: Option<Query>,
        denied: bool,
        helper: crate::win_helper::Client,
        h_order: Vec<Counter>,
        h_data: Vec<u8>,
    }

    impl Queries {
        pub(in crate::collect) fn rescan(&mut self) {
            let mut denied = false;
            Query::refresh_with_denied(&mut self.rates, RATES, &mut denied);
            Query::refresh_with_denied(&mut self.zones, ZONES, &mut denied);
            self.denied = denied && self.rates.is_none() && self.zones.is_none();
            if self.rates.is_none() && self.zones.is_none() {
                self.helper.try_connect();
            }
        }

        pub(in crate::collect) fn using_helper(&self) -> bool {
            self.rates.is_none() && self.zones.is_none() && self.helper.connected()
        }

        pub(in crate::collect) fn access_denied(&self) -> bool {
            self.denied && !self.helper.connected()
        }

        pub(in crate::collect) fn sample(&mut self, readings: &mut Readings, on_battery: bool, medium_tick: bool) -> Option<f64> {
            if self.rates.is_some() || self.zones.is_some() {
                if medium_tick {
                    if let Some(q) = &mut self.zones {
                        q.sample(readings, on_battery);
                    } else {
                        readings.clear_zones();
                    }
                }
                return self.rates.as_mut()?.sample(readings, on_battery);
            }
            if !self.helper.connected() {
                readings.clear_zones();
                readings.update(&[], &[Energy, Time, PowerMeter, Frequency, Base], on_battery);
                return None;
            }
            if medium_tick {
                if self.helper.query(b'Z', &mut self.h_order, &mut self.h_data) {
                    readings.update(&self.h_data, &self.h_order, on_battery);
                } else {
                    readings.clear_zones();
                }
            }
            if self.helper.query(b'R', &mut self.h_order, &mut self.h_data) {
                readings.update(&self.h_data, &self.h_order, on_battery)
            } else {
                if !self.helper.connected() {
                    readings.clear_zones();
                }
                readings.update(&[], &[Energy, Time, PowerMeter, Frequency, Base], on_battery)
            }
        }
    }

    pub(crate) struct Query {
        handle: usize,
        order: Vec<Counter>,
        buf: Vec<u64>,
    }

    impl Drop for Query {
        fn drop(&mut self) {
            // SAFETY: sole owner of a successfully opened query.
            unsafe { PerfCloseQueryHandle(self.handle) };
        }
    }

    impl Query {
        // Providers can register after the daemon starts. Keep a working
        // partial query unless the retry finds more counters.
        pub(crate) fn refresh<const N: usize>(slot: &mut Option<Self>, specs: [Spec; N]) {
            let mut denied = false;
            Self::refresh_with_denied(slot, specs, &mut denied);
        }

        fn refresh_with_denied<const N: usize>(slot: &mut Option<Self>, specs: [Spec; N], denied: &mut bool) {
            let have = slot.as_ref().map_or(0, |q| q.order.len());
            if have < N
                && let Some(q) = Self::new_with_denied(specs, denied)
                && q.order.len() > have
            {
                *slot = Some(q);
            }
        }

        #[cfg(test)]
        fn new<const N: usize>(specs: [Spec; N]) -> Option<Self> {
            let mut denied = false;
            Self::new_with_denied(specs, &mut denied)
        }

        fn new_with_denied<const N: usize>(specs: [Spec; N], denied: &mut bool) -> Option<Self> {
            let mut handle = 0;
            // SAFETY: local machine, valid out-pointer.
            let open_rc = unsafe { PerfOpenQueryHandle(std::ptr::null(), &mut handle) };
            if open_rc != 0 {
                if open_rc == ERROR_ACCESS_DENIED {
                    *denied = true;
                }
                return None;
            }
            let mut q = Self { handle, order: Vec::new(), buf: Vec::new() };
            let mut ids = specs.map(|(set, counter, _)| Identifier {
                set,
                size: size_of::<Identifier>() as u32,
                counter,
                instance: u32::MAX,
                name: [u16::from(b'*'), 0, 0, 0],
                ..Default::default()
            });
            let bytes = size_of_val(&ids) as u32;
            let mut used = 0;
            // SAFETY: writable aligned array of complete identifiers, including
            // each wildcard name. Info returns only the successful additions,
            // in provider order, not necessarily the order we asked for.
            unsafe {
                let add_rc = PerfAddCounters(handle, ids.as_mut_ptr(), bytes);
                if add_rc != 0 {
                    if add_rc == ERROR_ACCESS_DENIED {
                        *denied = true;
                    }
                    return None;
                }
                if ids.iter().all(|id| id.status != 0) {
                    if ids.iter().any(|id| id.status == ERROR_ACCESS_DENIED) {
                        *denied = true;
                    }
                    return None;
                }
                if PerfQueryCounterInfo(handle, ids.as_mut_ptr(), bytes, &mut used) != 0
                    || used == 0
                    || used > bytes
                    || !(used as usize).is_multiple_of(size_of::<Identifier>())
                {
                    return None;
                }
            }
            let count = used as usize / size_of::<Identifier>();
            let mut order = [None; N];
            for id in &ids[..count] {
                if id.size as usize != size_of::<Identifier>() {
                    return None;
                }
                *order.get_mut(id.index as usize)? = specs.iter().find(|(g, n, _)| *g == id.set && *n == id.counter).map(|s| s.2);
            }
            q.order = order[..count].iter().copied().collect::<Option<_>>()?;
            q.buf.resize(1024, 0);
            Some(q)
        }

        pub(crate) fn sample_raw(&mut self) -> Option<(&[Counter], &[u8])> {
            let bytes = data(&mut self.buf, |buf, used| {
                // SAFETY: live query and a writable, 8-aligned buffer of the supplied size.
                unsafe { PerfQueryCounterData(self.handle, buf.as_mut_ptr(), size_of_val(buf) as u32, used) }
            })?;
            Some((&self.order, bytes))
        }

        fn sample(&mut self, readings: &mut Readings, on_battery: bool) -> Option<f64> {
            let bytes = data(&mut self.buf, |buf, used| {
                // SAFETY: live query and a writable, 8-aligned buffer of the supplied size.
                unsafe { PerfQueryCounterData(self.handle, buf.as_mut_ptr(), size_of_val(buf) as u32, used) }
            });
            readings.update(bytes.unwrap_or_default(), &self.order, on_battery)
        }
    }

    #[test]
    #[ignore]
    fn query_cost() {
        let [energy, time, _pm, freq, base] = RATES;
        measure([energy, time], 10000);
        measure([freq, base], 10000);
        measure(RATES, 10000);
        measure(ZONES, 2500);
        measure([ZONES[0], energy, time, freq, base], 2500);
    }

    #[cfg(test)]
    fn measure<const N: usize>(specs: [Spec; N], n: u64) {
        let Some(mut q) = Query::new(specs) else { return };
        let mut r = Readings::default();
        let (mut reg, mut s) = (Registry::new(), Sample::new());
        q.sample(&mut r, false);
        let (cpu, wall) = (crate::win::process_cpu_ns(), crate::sys::mono_ns());
        for _ in 0..n {
            q.sample(&mut r, false);
            r.record(&mut reg, &mut s);
        }
        eprintln!(
            "PerfLib {:?}: {} us process CPU, {} us wall per call",
            q.order,
            (crate::win::process_cpu_ns() - cpu) / n / 1000,
            (crate::sys::mono_ns() - wall) / n / 1000
        );
    }

    #[cfg(test)]
    fn perflib_access_denied() -> bool {
        let mut handle = 0;
        // SAFETY: local machine, valid out-pointer.
        if unsafe { PerfOpenQueryHandle(std::ptr::null(), &mut handle) } != 0 {
            return true;
        }
        let mut id = Identifier {
            set: PROCESSOR,
            size: size_of::<Identifier>() as u32,
            counter: 17,
            instance: u32::MAX,
            name: [u16::from(b'*'), 0, 0, 0],
            ..Default::default()
        };
        // SAFETY: live handle and complete wildcard identifier.
        let rc = unsafe { PerfAddCounters(handle, &mut id, size_of::<Identifier>() as u32) };
        // SAFETY: handle opened above.
        unsafe { PerfCloseQueryHandle(handle) };
        const ERROR_ACCESS_DENIED: u32 = 5;
        rc == ERROR_ACCESS_DENIED
    }

    #[test]
    fn absent_counter_set() {
        // Non-interactive SSH logons without INTERACTIVE or Performance Monitor
        // Users receive ERROR_ACCESS_DENIED from PerfAddCounters.
        if perflib_access_denied() {
            return;
        }
        // Processor Frequency (17) is available even on Windows versions
        // without Actual Frequency. A bogus set fails only its own identifier.
        let good = (PROCESSOR, 17, Frequency);
        let bad = (Guid::default(), 3, Temperature);
        let mut slot = None;
        Query::refresh(&mut slot, [bad]);
        assert!(slot.is_none());
        Query::refresh(&mut slot, [bad, good]);
        assert_eq!(slot.as_ref().unwrap().order, [Frequency]);
        Query::refresh(&mut slot, [bad, bad]);
        assert_eq!(slot.as_ref().unwrap().order, [Frequency]);
        Query::refresh(&mut slot, [good, (PROCESSOR, 18, Base)]);
        assert_eq!(slot.unwrap().order.len(), 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Two consecutive PerfQueryCounterData buffers, one second apart,
    // Windows 11 ARM64, Zenbook A14 (X2E88100). Order from PerfQueryCounterInfo.
    const FIRST: &[u8] = include_bytes!("../../tests/fixtures/zenbook-0.bin");
    const SECOND: &[u8] = include_bytes!("../../tests/fixtures/zenbook-1.bin");
    const ORDER: &[Counter] = &[Frequency, Base, Energy, Time, Temperature];

    /// A PerfLib V2 buffer (as from `PerfQueryCounterData`) holding one
    /// multi-instance counter per entry of `counters`, each a list of
    /// `(instance name, 64-bit value)` rows.
    fn perf_buffer(counters: &[&[(&str, u64)]]) -> Vec<u8> {
        let mut body = Vec::new();
        for rows in counters {
            let mut multi = Vec::new();
            for (name, val) in rows.iter() {
                let mut w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
                while !(8 + w.len() * 2).is_multiple_of(8) {
                    w.push(0);
                }
                let inst_sz = 8 + w.len() * 2;
                multi.extend_from_slice(&(inst_sz as u32).to_le_bytes()); // PERF_INSTANCE_HEADER
                multi.extend_from_slice(&[0; 4]);
                w.iter().for_each(|ch| multi.extend_from_slice(&ch.to_le_bytes()));
                multi.extend_from_slice(&8u32.to_le_bytes()); // PERF_COUNTER_DATA
                multi.extend_from_slice(&16u32.to_le_bytes());
                multi.extend_from_slice(&val.to_le_bytes());
            }
            let multi_sz = 8 + multi.len();
            body.extend_from_slice(&[0; 4]); // PERF_COUNTER_HEADER: status
            body.extend_from_slice(&4u32.to_le_bytes()); // PERF_MULTIPLE_INSTANCES
            body.extend_from_slice(&(16 + multi_sz as u32).to_le_bytes());
            body.extend_from_slice(&[0; 4]);
            body.extend_from_slice(&(multi_sz as u32).to_le_bytes()); // PERF_MULTI_INSTANCES
            body.extend_from_slice(&(rows.len() as u32).to_le_bytes());
            body.extend_from_slice(&multi);
        }
        let mut buf = vec![0u8; 48]; // PERF_DATA_HEADER
        buf[0..4].copy_from_slice(&(48 + body.len() as u32).to_le_bytes());
        buf[4..8].copy_from_slice(&(counters.len() as u32).to_le_bytes());
        buf.extend_from_slice(&body);
        buf
    }

    /// One 5 s zone query: each zone's `(name, tenths of a kelvin, % passive
    /// limit, throttle reasons)`, with counters in `ZONES` order.
    fn zone_tick(r: &mut Readings, zones: &[(&str, u64, u64, u64)]) {
        let temps: Vec<_> = zones.iter().map(|&(n, t, _, _)| (n, t)).collect();
        let passive: Vec<_> = zones.iter().map(|&(n, _, p, _)| (n, p)).collect();
        let reasons: Vec<_> = zones.iter().map(|&(n, _, _, x)| (n, x)).collect();
        let order = ZONES.map(|(_, _, c)| c);
        assert_eq!(r.update(&perf_buffer(&[&temps, &passive, &reasons]), &order, false), None);
    }

    fn recorded(r: &mut Readings) -> (Option<i64>, Option<i64>, String) {
        let (mut reg, mut s) = (Registry::new(), Sample::new());
        (r.temp_id, r.npu_temp_id, r.thermal_id) = (None, None, None); // series ids of a fresh registry
        r.record(&mut reg, &mut s);
        let mut sensors = String::new();
        r.write_sensors(&mut sensors);
        (reg.find("t.cpu").map(|id| s.get(id)), reg.find("thermal").map(|id| s.get(id)), sensors)
    }

    #[test]
    fn rapl_fallback_is_per_domain_and_not_held() {
        let mut r = Readings::default();
        let (mut reg, mut s) = (Registry::new(), Sample::new());
        let power = Some(crate::win_helper::power::Power { ms: 30, package: Some(122), cores: Some(66) });
        r.record_rapl(power, &mut reg, &mut s);
        assert_eq!(s.get(reg.find("p.pkg").unwrap()), 122);
        assert_eq!(s.get(reg.find("p.core").unwrap()), 66);
        let mut sensors = String::new();
        r.write_rapl(power, &mut sensors);
        assert!(sensors.contains("CPU Package") && sensors.contains("CPU Cores") && sensors.contains("12.2"), "{sensors}");
        r.watts[0] = Some(12.0);
        s.reset(reg.count(), 31);
        r.record(&mut reg, &mut s);
        r.record_rapl(power, &mut reg, &mut s);
        assert_eq!(s.get(reg.find("p.cpu").unwrap()), 120);
        assert_eq!(s.get(reg.find("p.pkg").unwrap()), crate::series::MISSING);
        s.reset(reg.count(), 32);
        r.record_rapl(None, &mut reg, &mut s);
        assert_eq!(s.get(reg.find("p.core").unwrap()), crate::series::MISSING);
    }

    #[test]
    fn constant_acpi_zone_is_not_cpu_temperature_or_throttling() {
        // A desktop board's lone zone: constant `_TMP` 2900 (16.9 °C) with
        // `_PSV` at the same value, so Windows reports Throttle Reasons = 1.
        let acpi = crate::collect::winsensors::AcpiThermalZones { constant_tmp: [("TZ10".into(), 2900)].into(), ..Default::default() };
        let mut r = Readings::with_acpi_zones(acpi.clone());
        for _ in 0..3 {
            zone_tick(&mut r, &[(r"\_TZ.TZ10", 2900, 100, 1)]);
        }
        assert!(r.zones.is_empty());
        assert_eq!(recorded(&mut r), (None, None, String::new()));
        assert!(!r.has_sensors());

        // Without the ACPI evidence the same frozen zone is shown in the
        // sensors panel but never becomes t.cpu; its throttling still counts.
        let mut r = Readings::default();
        for _ in 0..3 {
            zone_tick(&mut r, &[(r"\_TZ.TZ10", 2900, 100, 1)]);
        }
        let (t_cpu, thermal, sensors) = recorded(&mut r);
        assert_eq!((t_cpu, thermal), (None, Some(1)));
        assert!(sensors.contains("board\tThermal Zone 10\tC\t16.85"), "{sensors}");

        // A real zone sharing the placeholder's NameSeg reads something else:
        // the ACPI guess is wrong, so it is a sensor after all.
        let mut r = Readings::with_acpi_zones(acpi.clone());
        zone_tick(&mut r, &[(r"\_SB.TZ10", 3132, 100, 0)]);
        zone_tick(&mut r, &[(r"\_SB.TZ10", 3142, 90, 0)]);
        let (t_cpu, thermal, _) = recorded(&mut r);
        assert_eq!((t_cpu, thermal), (Some(41), Some(1)));

        // Next to a live zone, only the placeholder's limits are dropped.
        let mut r = Readings::with_acpi_zones(acpi);
        zone_tick(&mut r, &[(r"\_TZ.TZ10", 2900, 100, 1), (r"\_TZ.TZ00", 3132, 100, 0)]);
        zone_tick(&mut r, &[(r"\_TZ.TZ10", 2900, 100, 1), (r"\_TZ.TZ00", 3152, 100, 0)]);
        let (t_cpu, thermal, sensors) = recorded(&mut r);
        assert_eq!((t_cpu, thermal), (Some(42), Some(0)));
        assert!(sensors.contains("Thermal Zone 0\t") && !sensors.contains("Thermal Zone 10"), "{sensors}");
    }

    #[test]
    fn unnamed_zone_feeds_cpu_temperature_once_it_changes() {
        let mut r = Readings::default();
        zone_tick(&mut r, &[(r"\_TZ.THRM", 3010, 100, 0)]);
        zone_tick(&mut r, &[(r"\_TZ.THRM", 3010, 100, 0)]);
        assert_eq!(recorded(&mut r).0, None, "a zone frozen at 27.8 °C is not the CPU");
        zone_tick(&mut r, &[(r"\_TZ.THRM", 3020, 100, 0)]);
        assert_eq!(recorded(&mut r).0, Some(29));
        // Held between ticks; a different zone in the slot starts over.
        zone_tick(&mut r, &[(r"\_TZ.THRM", 3020, 100, 0)]);
        assert_eq!(recorded(&mut r).0, Some(29));
        zone_tick(&mut r, &[(r"\_TZ.TZ01", 3200, 100, 0)]);
        assert_eq!(recorded(&mut r).0, None);
        // A zone that firmware names as the CPU counts at once.
        let names = [("TZ02".to_string(), "CPU Thermal Zone".to_string())].into();
        let mut r = Readings::with_acpi_zones(crate::collect::winsensors::AcpiThermalZones { names, ..Default::default() });
        zone_tick(&mut r, &[(r"\_TZ.TZ02", 3232, 100, 0)]);
        assert_eq!(recorded(&mut r).0, Some(50));
    }

    #[test]
    fn zenbook_samples() {
        let mut r = Readings::default();
        assert_eq!(r.update(FIRST, ORDER, false), None);
        assert!(r.watts.iter().all(Option::is_none));
        let mhz = r.update(SECOND, ORDER, false).unwrap();
        assert_eq!(r.cores.len(), 18);
        assert!((mhz - 798.413).abs() < 0.001);
        // Verify per-cluster frequency rollup on Snapdragon X2 Elite (6 E + 6 P + 6 S)
        let clusters = crate::collect::winsensors::CpuClusters {
            is_efficiency: (0..18).map(|i| i < 6).collect(),
            leading_e: 6,
            types: "EEEEEEPPPPPPSSSSSS".into(),
            core_keys: (0..18u8).map(|lp| (0u16, lp)).collect(),
            cluster_tiers: vec![Some(b'E'), Some(b'P'), Some(b'S')],
        };
        let cmhz = r.cluster_mhz(&clusters);
        assert!(cmhz[0].is_some() && cmhz[1].is_some() && cmhz[2].is_some(), "expected E/P/S MHz: {cmhz:?}");
        assert_eq!(r.zones.len(), 12);
        assert!((r.watts[0].unwrap() - 1.034519).abs() < 0.000001); // three clusters
        assert!((r.watts[4].unwrap() - 6.759628).abs() < 0.000001);
        let (mut reg, mut s) = (Registry::new(), Sample::new());
        r.record(&mut reg, &mut s);
        for (name, v) in [("t.cpu", 40), ("p.cpu", 10), ("p.sys", 68), ("p.dram", 2), ("p.gpu", 0), ("p.npu", 0), ("p.in", 66)] {
            assert_eq!(s.get(reg.find(name).unwrap()), v, "{name}");
        }
        let mut out = String::new();
        r.write_sensors(&mut out);
        assert!(out.contains("board\tThermal Zone 99\tC\t") && !out.contains("Thermal Zone 90") && out.contains("DC In"), "{out}");
        assert_eq!(r.update(SECOND, ORDER, false), None);
        assert!(r.watts.iter().all(Option::is_none));
        r.update(FIRST, ORDER, false); // reset
        assert!(r.watts.iter().all(Option::is_none));
        r.update(SECOND, ORDER, true);
        assert!(r.watts[5].is_none());
    }

    #[test]
    fn core_clocks_in_the_sensors_panel_follow_linux_labels() {
        let mut r = Readings::default();
        r.update(FIRST, ORDER, false);
        r.update(SECOND, ORDER, false);
        let rows = |clusters: &crate::collect::winsensors::CpuClusters| {
            let mut out = String::new();
            r.write_core_clocks(clusters, &mut out);
            out.lines().map(|l| l.split('\t').take(3).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>()
        };
        let homogeneous = rows(&Default::default());
        assert_eq!(homogeneous.len(), 18);
        assert_eq!((homogeneous[0].as_str(), homogeneous[17].as_str()), ("frequency CPU 0 MHz", "frequency CPU 17 MHz"));
        let hybrid = rows(&crate::collect::winsensors::CpuClusters {
            is_efficiency: (0..18).map(|i| i < 6).collect(),
            leading_e: 6,
            types: "EEEEEEPPPPPPSSSSSS".into(),
            core_keys: (0..18u8).map(|lp| (0u16, lp)).collect(),
            cluster_tiers: vec![Some(b'E'), Some(b'P'), Some(b'S')],
        });
        assert_eq!(
            [&hybrid[0], &hybrid[5], &hybrid[6], &hybrid[12], &hybrid[17]],
            ["frequency E-core 0 MHz", "frequency E-core 5 MHz", "frequency P-core 0 MHz", "frequency S-core 0 MHz", "frequency S-core 5 MHz"]
        );
        // No interval yet (first sample): no rows rather than zeros.
        let mut first = Readings::default();
        first.update(FIRST, ORDER, false);
        let mut out = String::new();
        first.write_core_clocks(&Default::default(), &mut out);
        assert_eq!(out, "");
    }

    #[test]
    fn thermal_tick_holds_zones_without_resetting_rates() {
        // Split the captured query immediately before the thermal counter.
        const AT: usize = 2720;
        let mut zones = [&FIRST[..48], &FIRST[AT..]].concat();
        let mut fast = SECOND[..AT].to_vec();
        for (b, count) in [(&mut zones, 1u32), (&mut fast, 4)] {
            let size = b.len() as u32;
            b[..4].copy_from_slice(&size.to_le_bytes());
            b[4..8].copy_from_slice(&count.to_le_bytes());
        }
        let mut r = Readings::default();
        r.update(FIRST, ORDER, false);
        r.update(&zones, &[Temperature], false);
        let held = r.zones.clone();
        assert_eq!(held.len(), 12);
        assert!(r.update(&fast, &ORDER[..4], false).is_some());
        assert_eq!(r.zones, held);
        let watts = r.watts;
        assert!(watts[0].is_some());
        r.update(&[], &[Temperature], false);
        assert!(r.zones.is_empty());
        assert_eq!(r.watts, watts);
        assert_eq!(r.cores.len(), 18);
    }

    #[test]
    fn malformed_zone_name_only_replaces_the_bad_character() {
        let mut b = SECOND.to_vec();
        // Unpaired high surrogate in the first thermal zone (\\_SB.TZ37).
        b[2752..2754].copy_from_slice(&0xd800u16.to_le_bytes());
        let mut r = Readings::default();
        r.update(FIRST, ORDER, false);
        assert!(r.update(&b, ORDER, false).is_some());
        assert!(r.watts[0].is_some());
        assert_eq!(r.zones.len(), 12);
        assert_eq!(r.zones[0].raw, "\u{fffd}_SB.TZ37");
    }

    #[test]
    fn rate_pairs_follow_names_not_instance_order() {
        let mut b = SECOND.to_vec();
        // Swap two processor numerators (0,17 and 0,16) and two energy
        // readings (PSU_USB and SYSTEM), leaving the denominators in place.
        b[160..240].rotate_left(40);
        b[1792..1872].rotate_left(40);
        let mut r = Readings::default();
        r.update(FIRST, ORDER, false);
        let mut reference = Readings::default();
        reference.update(FIRST, ORDER, false);
        assert_eq!(r.update(&b, ORDER, false), reference.update(SECOND, ORDER, false));
        assert_eq!(r.watts, reference.watts);
    }

    #[test]
    fn meter_time_must_advance() {
        let mut p = Pair { prev: Some((100, 20)), cur: [Some(200), Some(20)], last_val: None };
        assert_eq!(p.ratio(false), None);
        p.cur = [Some(260), Some(30)];
        assert_eq!(p.ratio(false), Some(6.0));
    }

    #[test]
    fn data_grows_and_retries_once() {
        let mut buf = vec![0; 1];
        let mut calls = 0;
        let result = data(&mut buf, |words, used| {
            calls += 1;
            *used = 17;
            if calls == 1 {
                return 8; // ERROR_NOT_ENOUGH_MEMORY
            }
            assert_eq!(words.len(), 3);
            words.fill(u64::MAX);
            0
        });
        assert_eq!(result.unwrap(), &[255; 17]);
        assert_eq!(calls, 2);
        let mut calls = 0;
        assert!(
            data(&mut buf, |words, used| {
                calls += 1;
                *used = size_of_val(words) as u32 + 8;
                8
            })
            .is_none()
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn frequency_base_wrap() {
        let mut p = Pair { prev: Some((100, u64::from(u32::MAX) - 1)), cur: [Some(4100), Some(2)], last_val: None };
        assert_eq!(p.ratio(true), Some(1000.0));
        assert_eq!(p.ratio(true), None);
    }

    #[test]
    fn malformed_and_failed_counters() {
        for i in 0..FIRST.len() {
            assert!(parse(&FIRST[..i], ORDER, &mut String::new(), |_, _, _| {}).is_none());
        }
        for at in [56, 64, 72, 100] {
            let mut b = FIRST.to_vec();
            b[at..at + 4].fill(0xff);
            assert!(parse(&b, ORDER, &mut String::new(), |_, _, _| {}).is_none());
        }
        let mut b = FIRST.to_vec();
        b[48] = 1; // error instead of Actual Frequency
        let mut r = Readings::default();
        r.update(&b, ORDER, false);
        assert_eq!(r.update(SECOND, ORDER, false), None);
        assert!(r.watts[0].is_some());
    }

    #[test]
    fn thermal_level_power_meter_fallback_and_extra_rails() {
        assert_eq!(thermal_level(None, 0), None);
        assert_eq!(thermal_level(Some(100), 0), Some(0));
        assert_eq!(thermal_level(Some(100), 1), Some(1));
        assert_eq!(thermal_level(Some(90), 0), Some(1));
        assert_eq!(thermal_level(Some(75), 0), Some(2));
        assert_eq!(thermal_level(Some(50), 0), Some(3));
        assert_eq!(thermal_level(Some(0), 0), Some(3));

        // Extra Snapdragon X2 SoC rails and DSDT-resolved iStat-style names + GPU temp
        let mut names = BTreeMap::new();
        names.insert("TZ0".into(), "CPU Cluster 0 Thermal Zone".into());
        names.insert("TZ6".into(), "GPU Thermal Zone".into());
        names.insert("TZ11".into(), "NSP Thermal Zone".into());
        names.insert("TZ37".into(), "SOC CPU".into());
        names.insert("TZ99".into(), "Critical Thermal Zones for All Internal TSENS".into());
        let mut r = Readings::with_acpi_zones(crate::collect::winsensors::AcpiThermalZones { names, ..Default::default() });
        r.update(FIRST, ORDER, false);
        r.update(SECOND, ORDER, false);
        assert!(r.gpu_temp().is_some(), "expected GPU temp from TZ6");
        assert!(r.npu_temp().is_some(), "expected NPU temp from TZ11");
        let (mut zreg, mut zsamp) = (Registry::new(), Sample::new());
        r.record(&mut zreg, &mut zsamp);
        let t_npu = zreg.find("t.npu").map(|id| zsamp.get(id));
        assert!(t_npu.is_some_and(|v| v > 20 && v < 100), "expected plausible t.npu from TZ11: {t_npu:?}");
        let mut sensors = String::new();
        r.write_sensors(&mut sensors);
        assert!(sensors.contains("power\tSoC Total\tW\t"), "expected SoC Total rail in sensors:\n{sensors}");
        assert!(sensors.contains("power\tSoC Fabric\tW\t"), "expected SoC Fabric rail in sensors:\n{sensors}");
        assert!(sensors.contains("cpu\tCPU Cluster 0\tC\t"), "expected CPU Cluster 0:\n{sensors}");
        assert!(sensors.contains("cpu\tCPU Die\tC\t"), "expected CPU Die:\n{sensors}");
        assert!(sensors.contains("gpu\tGPU Die\tC\t"), "expected GPU Die:\n{sensors}");
        assert!(sensors.contains("npu\tNPU\tC\t"), "expected NPU:\n{sensors}");
        assert!(sensors.contains("soc\tSoC Peak\tC\t"), "expected SoC Peak:\n{sensors}");

        // Synthetic PerfLib V2 buffer with ACPI Power Meter only -> falls back to p.sys
        let pm_buf = perf_buffer(&[&[("_Total", 4250)]]);
        let mut r2 = Readings::default();
        r2.update(&pm_buf, &[PowerMeter], false);
        assert_eq!(r2.watts[SYSTEM_RAIL_IDX], Some(4.25));

        let pl_buf = perf_buffer(&[&[(r"\_SB.TZ0", 70)]]);
        r2.update(&pl_buf, &[PassiveLimit], false);
        assert_eq!(thermal_level(r2.passive_min, r2.throttle_reasons), Some(2));
        let mut s2 = String::new();
        r2.write_sensors(&mut s2);
        assert!(s2.contains("cpu\tThermal Limit\t%\t70\t100\n"), "{s2}");

        // Clearing zones (e.g. when win-helper disconnects between thermal ticks)
        // must stop publishing stale temperatures and throttling levels.
        r.clear_zones();
        assert_eq!(r.gpu_temp(), None);
        assert_eq!(r.npu_temp(), None);
        let mut reg = Registry::new();
        let mut samp = Sample::new();
        r.record(&mut reg, &mut samp);
        assert_eq!(reg.find("t.cpu"), None);
        assert_eq!(reg.find("t.npu"), None);
        assert_eq!(reg.find("thermal"), None);
    }

    #[test]
    fn cpu_cluster_temps_from_zenbook_fixtures_and_edge_cases() {
        // Real Zenbook A14 (Snapdragon X2 Elite X2E88100): 6 E (Cluster 0 / TZ0)
        // + 6 P (Cluster 1 / TZ1) + 6 P (Cluster 2 / TZ2).
        let x2_clusters = crate::collect::winsensors::CpuClusters {
            is_efficiency: (0..18).map(|i| i < 6).collect(),
            leading_e: 6,
            types: "EEEEEEPPPPPPPPPPPP".into(),
            core_keys: (0..18u8).map(|lp| (0u16, lp)).collect(),
            cluster_tiers: vec![Some(b'E'), Some(b'P'), Some(b'P')],
        };
        let mut names = BTreeMap::new();
        names.insert("TZ0".into(), "CPU Cluster 0 Thermal Zone".into());
        names.insert("TZ1".into(), "CPU Cluster 1 Thermal Zone".into());
        names.insert("TZ2".into(), "CPU Cluster 2 Thermal Zone".into());
        names.insert("TZ37".into(), "SOC CPU".into());
        names.insert("TZ33".into(), "U5000(CPU)".into());
        let mut r = Readings::with_acpi_zones(crate::collect::winsensors::AcpiThermalZones { names: names.clone(), ..Default::default() });
        r.update(FIRST, ORDER, false);
        r.update(SECOND, ORDER, false);

        let tz = |seg: &str| r.zones.iter().find(|z| super::super::winsensors::acpi_zone_seg(&z.raw) == seg).map(|z| z.temp).unwrap();
        let (tz0, tz1, tz2) = (tz("TZ0"), tz("TZ1"), tz("TZ2"));
        let ct = r.cluster_temps(&x2_clusters);
        assert_eq!(ct[0], Some(tz0), "E cluster must map to TZ0");
        assert_eq!(ct[1], Some(tz1.max(tz2)), "P cluster must take max(TZ1, TZ2)");
        assert_eq!(ct[2], None, "X2 Elite has no S tier");

        let (mut reg, mut s) = (Registry::new(), Sample::new());
        r.record(&mut reg, &mut s);
        r.record_cluster_temps(&x2_clusters, &mut reg, &mut s);
        let e_id = reg.find("t.cpu.e").unwrap();
        let p_id = reg.find("t.cpu.p").unwrap();
        assert_eq!(s.get(e_id), tz0.round() as i64);
        assert_eq!(s.get(p_id), tz1.max(tz2).round() as i64);
        assert_eq!(reg.find("t.cpu.s"), None);
        assert_eq!(reg.find("t.c.0"), None, "must never fabricate per-core t.c.N from cluster zones");

        // clear_zones() drops cluster temps immediately so registered series read MISSING on the next sample
        r.clear_zones();
        assert_eq!(r.cluster_temps(&x2_clusters), [None, None, None]);
        s.reset(reg.count(), 2);
        r.record(&mut reg, &mut s);
        r.record_cluster_temps(&x2_clusters, &mut reg, &mut s);
        assert_eq!(s.get(e_id), crate::series::MISSING);
        assert_eq!(s.get(p_id), crate::series::MISSING);

        // Duplicate ACPI leaf segments (e.g. \_SB.TZ0 colliding with \_TZ.TZ0) are excluded
        // from tier attribution without hiding raw sensors.
        let mut r_dup = Readings::with_acpi_zones(crate::collect::winsensors::AcpiThermalZones { names: names.clone(), ..Default::default() });
        zone_tick(&mut r_dup, &[(r"\_SB.TZ0", 3082, 100, 0), (r"\_TZ.TZ0", 3500, 100, 0), (r"\_SB.TZ1", 3152, 100, 0)]);
        assert_eq!(r_dup.cluster_temps(&x2_clusters)[0], None, "ambiguous leaf TZ0 must not feed t.cpu.e");
        assert!((r_dup.cluster_temps(&x2_clusters)[1].unwrap() - 42.05).abs() < 0.01);
        assert_eq!(r_dup.zones.len(), 3, "raw zones remain visible in Sensors");

        // Synthetic edge cases: 3-tier E/P/S, multiple P clusters taking max, out-of-bounds cluster ignored
        let mut r3 = Readings::with_acpi_zones(crate::collect::winsensors::AcpiThermalZones {
            names: [
                ("TZ0".into(), "CPU Cluster 0 Thermal Zone".into()),
                ("TZ1".into(), "CPU Cluster 1 Thermal Zone".into()),
                ("TZ2".into(), "CPU Cluster 2 Thermal Zone".into()),
                ("TZ9".into(), "CPU Cluster 9 Thermal Zone".into()),
            ]
            .into(),
            ..Default::default()
        });
        zone_tick(&mut r3, &[(r"\_SB.TZ0", 3082, 100, 0), (r"\_SB.TZ1", 3142, 100, 0), (r"\_SB.TZ2", 3282, 100, 0), (r"\_SB.TZ9", 3400, 100, 0)]);
        // With X2 clusters [E, P, P]: P takes max(41.05, 55.05) = 55.05, TZ9 ignored
        let ct_x2 = r3.cluster_temps(&x2_clusters);
        assert!((ct_x2[0].unwrap() - 35.05).abs() < 0.01);
        assert!((ct_x2[1].unwrap() - 55.05).abs() < 0.01);
        assert_eq!(ct_x2[2], None);
        // With 3-tier clusters [E, P, S]
        let tri = crate::collect::winsensors::CpuClusters { cluster_tiers: vec![Some(b'E'), Some(b'P'), Some(b'S')], ..Default::default() };
        let ct_tri = r3.cluster_temps(&tri);
        assert!((ct_tri[0].unwrap() - 35.05).abs() < 0.01);
        assert!((ct_tri[1].unwrap() - 41.05).abs() < 0.01);
        assert!((ct_tri[2].unwrap() - 55.05).abs() < 0.01);

        // Missing cluster zones: only E present -> P stays None (never fabricated)
        let mut r_partial = Readings::with_acpi_zones(crate::collect::winsensors::AcpiThermalZones { names: names.clone(), ..Default::default() });
        zone_tick(&mut r_partial, &[(r"\_SB.TZ0", 3102, 100, 0)]);
        assert!(r_partial.cluster_temps(&x2_clusters)[0].is_some());
        assert_eq!(r_partial.cluster_temps(&x2_clusters)[1], None);

        // Non-heterogeneous CPU (homogeneous x86 like win-minipc) -> always None
        assert_eq!(r3.cluster_temps(&crate::collect::winsensors::CpuClusters::default()), [None, None, None]);

        // Shared-LLC hybrid CPU (Intel Hybrid with cluster_tiers = [None]) -> always None
        let shared_llc = crate::collect::winsensors::CpuClusters { cluster_tiers: vec![None], ..Default::default() };
        assert_eq!(r3.cluster_temps(&shared_llc), [None, None, None]);

        // Generic / single-zone x86 host without "CPU Cluster N" _STR -> never matches
        let mut r_x86 = Readings::with_acpi_zones(crate::collect::winsensors::AcpiThermalZones {
            names: [("TZ00".into(), "CPU Thermal Zone".into()), ("TZ10".into(), "Thermal Zone".into())].into(),
            ..Default::default()
        });
        zone_tick(&mut r_x86, &[(r"\_TZ.TZ00", 3232, 100, 0), (r"\_TZ.TZ10", 3100, 100, 0)]);
        assert_eq!(r_x86.cluster_temps(&x2_clusters), [None, None, None]);
    }
}

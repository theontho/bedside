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
#[cfg(windows)]
const FREQ: [Spec; 2] = [(PROCESSOR, 33, Frequency), (PROCESSOR, 34, Base)];
#[cfg(windows)]
const ENERGY: [Spec; 3] = [(METER, 2, Energy), (METER, 1, Time), (POWER_METER, 1, PowerMeter)];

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
const ADAPTER_RAIL_IDX: usize = 5;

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
    /// True when the last energy query saw at least one recognized rail
    /// instance (`RAILS`, `EXTRA_RAILS`, or a valid `PowerMeter`), even if
    /// watts were suppressed (e.g. `psu_usb` while on battery) or still priming.
    recognized_energy_instances: bool,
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

    pub(super) fn update(&mut self, data: &[u8], order: &[Counter], on_battery: bool) -> Option<f64> {
        let mut nz = 0;
        let mut min_passive: Option<u64> = None;
        let mut throttle_mask = 0u64;
        let mut pm_total: Option<f64> = None;
        let mut pm_sum = 0.0f64;
        let mut pm_any = false;
        let mut saw_energy_instance = false;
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
                        saw_energy_instance = true;
                    } else if !name.is_empty() {
                        pm_sum += w;
                        pm_any = true;
                        saw_energy_instance = true;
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
            Energy | Time => {
                if rail(name).is_some() || extra_rail(name).is_some() {
                    saw_energy_instance = true;
                }
                pair(&mut self.meters, name).cur[usize::from(kind == Time)] = Some(v);
            }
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
        // Only replace the sources this query sampled. A failed thermal or
        // energy read clears only its own held values without resetting the
        // other counter groups' rate baselines.
        let is_zones = order.iter().any(|c| matches!(c, Temperature | PassiveLimit | ThrottleReason));
        let is_energy = order.iter().any(|c| matches!(c, Energy | Time | PowerMeter));
        let is_freq = order.iter().any(|c| matches!(c, Frequency | Base));
        if is_zones {
            self.zones.truncate(if ok.is_some() { nz } else { 0 });
            self.passive_min = if ok.is_some() { min_passive } else { None };
            self.throttle_reasons = if ok.is_some() { throttle_mask } else { 0 };
            self.recompute_zone_temps();
        }
        if is_energy {
            self.watts.fill(None);
            self.extra_watts.fill(None);
            self.recognized_energy_instances = ok.is_some() && saw_energy_instance;
            if ok.is_none() {
                self.meters.clear();
            } else {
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
            }
        }
        if is_freq {
            if ok.is_none() {
                self.cores.clear();
                return None;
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
            return (n > 0).then(|| sum / f64::from(n));
        }
        None
    }

    pub(super) fn clear_zones(&mut self) {
        self.zones.clear();
        self.cpu_temp = None;
        self.gpu_temp = None;
        self.npu_temp = None;
        self.passive_min = None;
        self.throttle_reasons = 0;
    }

    pub(super) fn clear_energy(&mut self) {
        self.watts.fill(None);
        self.extra_watts.fill(None);
        self.meters.clear();
        self.recognized_energy_instances = false;
    }

    pub(super) fn clear_freq(&mut self) {
        self.cores.clear();
    }

    /// Suppress cached AC adapter input (`psu_usb` / `p.in`) immediately when
    /// fast power status reports battery, even before a new worker snapshot arrives.
    pub(super) fn suppress_adapter_input(&mut self) {
        self.watts[ADAPTER_RAIL_IDX] = None;
    }

    /// Apply a combined `win-helper` `R` reply, clearing whichever counter
    /// group (`ENERGY` or `FREQ`) the reply omitted after a helper rescan.
    pub(super) fn update_combined_rates(&mut self, data: &[u8], order: &[Counter], on_battery: bool) -> Option<f64> {
        let actual = self.update(data, order, on_battery);
        if !order.iter().any(|c| matches!(c, Energy | Time | PowerMeter)) {
            self.clear_energy();
        }
        if !order.iter().any(|c| matches!(c, Frequency | Base)) {
            self.clear_freq();
        }
        actual
    }

    pub(super) fn has_recognized_energy_instances(&self) -> bool {
        self.recognized_energy_instances
    }

    pub(super) fn has_core_clocks(&self) -> bool {
        self.cores.values().any(|c| c.last_val.is_some())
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
pub(super) use native::{Queries, RawPerfSnap};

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

    /// Raw PerfLib V2 / `win-helper` buffers returned by [`Queries::poll_raw`]
    /// so the background worker does all blocking I/O and the main sampling
    /// thread parses them into [`Readings`] without stalling.
    #[derive(Default)]
    pub(in crate::collect) struct RawPerfSnap {
        /// `None` = not polled this cycle; `Some(None)` = unavailable/failed;
        /// `Some(Some((order, bytes)))` = raw PerfLib V2 buffer.
        pub(in crate::collect) zones: Option<Option<(Vec<Counter>, Vec<u8>)>>,
        pub(in crate::collect) zones_ns: u64,
        /// Direct `ENERGY` (`Energy Meter` + `Power Meter`) result when polled
        /// separately from `FREQ`.
        pub(in crate::collect) energy: Option<Option<(Vec<Counter>, Vec<u8>)>>,
        pub(in crate::collect) energy_ns: u64,
        /// Direct `FREQ` (`Processor Information`) or combined `win-helper` `R`
        /// (`RATES`) result.
        pub(in crate::collect) freq: Option<Option<(Vec<Counter>, Vec<u8>)>>,
        pub(in crate::collect) freq_ns: u64,
        /// True when `freq` came from a combined `win-helper` `R` reply.
        pub(in crate::collect) combined_rates: bool,
        /// True when `energy` came from a direct `ENERGY` query (used to back
        /// off slow EMI queries on hosts whose instances expose no usable rails).
        pub(in crate::collect) energy_direct: bool,
        pub(in crate::collect) using_helper: bool,
        pub(in crate::collect) access_denied: bool,
    }

    impl RawPerfSnap {
        pub(in crate::collect) fn merge(&mut self, newer: RawPerfSnap) {
            if newer.zones.is_some() {
                self.zones = newer.zones;
                self.zones_ns = newer.zones_ns;
            }
            if newer.energy.is_some() {
                self.energy = newer.energy;
                self.energy_ns = newer.energy_ns;
                self.energy_direct = newer.energy_direct;
            }
            if newer.freq.is_some() {
                self.freq = newer.freq;
                self.freq_ns = newer.freq_ns;
                self.combined_rates = newer.combined_rates;
            }
            self.using_helper = newer.using_helper;
            self.access_denied = newer.access_denied;
        }
    }

    #[derive(Default)]
    pub(in crate::collect) struct Queries {
        freq: Option<Query>,
        energy: Option<Query>,
        zones: Option<Query>,
        denied: bool,
        helper: crate::win_helper::Client,
        h_order: Vec<Counter>,
        h_data: Vec<u8>,
    }

    impl Queries {
        fn has_direct(&self) -> bool {
            self.freq.is_some() || self.energy.is_some() || self.zones.is_some()
        }

        pub(in crate::collect) fn rescan(&mut self) {
            let mut denied = false;
            Query::refresh_with_denied(&mut self.freq, FREQ, &mut denied);
            Query::refresh_with_denied(&mut self.energy, ENERGY, &mut denied);
            Query::refresh_with_denied(&mut self.zones, ZONES, &mut denied);
            self.denied = denied && !self.has_direct();
            if !self.has_direct() {
                self.helper.try_connect();
            }
        }

        pub(in crate::collect) fn using_helper(&self) -> bool {
            !self.has_direct() && self.helper.connected()
        }

        pub(in crate::collect) fn access_denied(&self) -> bool {
            self.denied && !self.helper.connected()
        }

        pub(in crate::collect) fn poll_raw(&mut self, poll_freq: bool, poll_energy: bool, poll_zones: bool) -> RawPerfSnap {
            let mut snap = RawPerfSnap { using_helper: self.using_helper(), access_denied: self.access_denied(), ..Default::default() };
            if self.has_direct() {
                if poll_zones {
                    snap.zones = Some(self.zones.as_mut().and_then(|q| q.sample_raw().map(|(o, b)| (o.to_vec(), b.to_vec()))));
                    snap.zones_ns = crate::sys::mono_ns().max(1);
                }
                if poll_energy {
                    snap.energy_direct = self.energy.is_some();
                    snap.energy = Some(self.energy.as_mut().and_then(|q| q.sample_raw().map(|(o, b)| (o.to_vec(), b.to_vec()))));
                    snap.energy_ns = crate::sys::mono_ns().max(1);
                }
                if poll_freq {
                    snap.freq = Some(self.freq.as_mut().and_then(|q| q.sample_raw().map(|(o, b)| (o.to_vec(), b.to_vec()))));
                    snap.freq_ns = crate::sys::mono_ns().max(1);
                }
                return snap;
            }
            if !self.helper.connected() {
                let now = crate::sys::mono_ns().max(1);
                if poll_zones {
                    snap.zones = Some(None);
                    snap.zones_ns = now;
                }
                if poll_freq || poll_energy {
                    snap.freq = Some(None);
                    snap.freq_ns = now;
                    snap.energy = Some(None);
                    snap.energy_ns = now;
                }
                return snap;
            }
            if poll_zones {
                snap.zones =
                    Some(if self.helper.query(b'Z', &mut self.h_order, &mut self.h_data) { Some((self.h_order.clone(), self.h_data.clone())) } else { None });
                snap.zones_ns = crate::sys::mono_ns().max(1);
            }
            if poll_freq || poll_energy {
                let ok = self.helper.query(b'R', &mut self.h_order, &mut self.h_data);
                let now = crate::sys::mono_ns().max(1);
                if ok {
                    snap.freq = Some(Some((self.h_order.clone(), self.h_data.clone())));
                    snap.freq_ns = now;
                    snap.combined_rates = true;
                } else {
                    if !self.helper.connected() {
                        snap.zones = Some(None);
                        snap.zones_ns = now;
                    }
                    snap.freq = Some(None);
                    snap.freq_ns = now;
                    snap.energy = Some(None);
                    snap.energy_ns = now;
                }
            }
            snap.using_helper = self.using_helper();
            snap.access_denied = self.access_denied();
            snap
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
        let acpi = crate::collect::winsensors::AcpiThermalZones {
            constant_tmp: [("TZ10".into(), crate::collect::winsensors::ConstantTmp { value: 2900, may_return_zero: false })].into(),
            ..Default::default()
        };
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
        assert!(r.npu_temp.is_some(), "expected NPU temp from TZ11");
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
        assert_eq!(r.npu_temp, None);
        let mut reg = Registry::new();
        let mut samp = Sample::new();
        r.record(&mut reg, &mut samp);
        assert_eq!(reg.find("t.cpu"), None);
        assert_eq!(reg.find("t.npu"), None);
        assert_eq!(reg.find("thermal"), None);
    }

    #[test]
    fn cpu_cluster_temps_from_zenbook_fixtures_and_edge_cases() {
        use crate::collect::winsensors::{AcpiThermalZones, CpuClusters};
        let clusters = |tiers: &[Option<u8>]| CpuClusters { cluster_tiers: tiers.to_vec(), ..Default::default() };
        let with_names = |pairs: &[(&str, &str)]| {
            Readings::with_acpi_zones(AcpiThermalZones { names: pairs.iter().map(|&(k, v)| (k.into(), v.into())).collect(), ..Default::default() })
        };
        let x2 = clusters(&[Some(b'E'), Some(b'P'), Some(b'P')]);
        let tz_names = &[
            ("TZ0", "CPU Cluster 0 Thermal Zone"),
            ("TZ1", "CPU Cluster 1 Thermal Zone"),
            ("TZ2", "CPU Cluster 2 Thermal Zone"),
            ("TZ9", "CPU Cluster 9 Thermal Zone"),
            ("TZ37", "SOC CPU"),
        ];

        // 1. Real Zenbook X2 fixture: E -> TZ0, P -> max(TZ1, TZ2), S -> None; no fabricated t.c.0; clear_zones -> MISSING.
        let mut r = with_names(tz_names);
        r.update(FIRST, ORDER, false);
        r.update(SECOND, ORDER, false);
        let tz = |seg: &str| r.zones.iter().find(|z| super::super::winsensors::acpi_zone_seg(&z.raw) == seg).unwrap().temp;
        let (tz0, p_max) = (tz("TZ0"), tz("TZ1").max(tz("TZ2")));
        assert_eq!(r.cluster_temps(&x2), [Some(tz0), Some(p_max), None]);
        let (mut reg, mut s) = (Registry::new(), Sample::new());
        r.record(&mut reg, &mut s);
        r.record_cluster_temps(&x2, &mut reg, &mut s);
        let (e_id, p_id) = (reg.find("t.cpu.e").unwrap(), reg.find("t.cpu.p").unwrap());
        assert_eq!((s.get(e_id), s.get(p_id), reg.find("t.cpu.s"), reg.find("t.c.0")), (tz0.round() as i64, p_max.round() as i64, None, None));
        r.clear_zones();
        s.reset(reg.count(), 2);
        r.record_cluster_temps(&x2, &mut reg, &mut s);
        assert_eq!((s.get(e_id), s.get(p_id)), (crate::series::MISSING, crate::series::MISSING));

        // 2. Duplicate leaf segment (\_SB.TZ0 vs \_TZ.TZ0) excluded from tier attribution; raw zones kept.
        let mut r_dup = with_names(tz_names);
        zone_tick(&mut r_dup, &[(r"\_SB.TZ0", 3082, 100, 0), (r"\_TZ.TZ0", 3500, 100, 0), (r"\_SB.TZ1", 3152, 100, 0)]);
        assert!(r_dup.cluster_temps(&x2)[0].is_none() && (r_dup.cluster_temps(&x2)[1].unwrap() - 42.05).abs() < 0.01 && r_dup.zones.len() == 3);

        // 3. Synthetic 3-tier [E, P, S], out-of-bounds TZ9 ignored, missing cluster/homogeneous/shared-LLC/generic x86 -> None.
        let mut r3 = with_names(tz_names);
        zone_tick(&mut r3, &[(r"\_SB.TZ0", 3082, 100, 0), (r"\_SB.TZ1", 3142, 100, 0), (r"\_SB.TZ2", 3282, 100, 0), (r"\_SB.TZ9", 3400, 100, 0)]);
        let ct3 = r3.cluster_temps(&clusters(&[Some(b'E'), Some(b'P'), Some(b'S')]));
        assert!((ct3[0].unwrap() - 35.05).abs() < 0.01 && (ct3[1].unwrap() - 41.05).abs() < 0.01 && (ct3[2].unwrap() - 55.05).abs() < 0.01);
        assert_eq!(r3.cluster_temps(&CpuClusters::default()), [None, None, None]);
        assert_eq!(r3.cluster_temps(&clusters(&[None])), [None, None, None]);

        let mut r_x86 = with_names(&[("TZ00", "CPU Thermal Zone"), ("TZ10", "Thermal Zone")]);
        zone_tick(&mut r_x86, &[(r"\_TZ.TZ00", 3232, 100, 0), (r"\_TZ.TZ10", 3100, 100, 0)]);
        assert_eq!(r_x86.cluster_temps(&x2), [None, None, None]);
    }

    #[test]
    fn split_freq_and_energy_updates_preserve_each_other_and_zones() {
        let mut r = Readings::default();
        // Seed zones with two temperatures so the unlabeled zone is treated as live (`varied`).
        let z0 = perf_buffer(&[&[(r"\_SB.TZ0", 3150)], &[(r"\_SB.TZ0", 100)], &[(r"\_SB.TZ0", 0)]]);
        let z1 = perf_buffer(&[&[(r"\_SB.TZ0", 3160)], &[(r"\_SB.TZ0", 100)], &[(r"\_SB.TZ0", 0)]]);
        assert_eq!(r.update(&z0, &[Temperature, PassiveLimit, ThrottleReason], false), None);
        assert_eq!(r.update(&z1, &[Temperature, PassiveLimit, ThrottleReason], false), None);
        assert!(r.cpu_temp.is_some());

        // Seed and update FREQ without touching energy or zones.
        let f0 = perf_buffer(&[&[("0,0", 1000)], &[("0,0", 1)]]);
        let f1 = perf_buffer(&[&[("0,0", 3500)], &[("0,0", 2)]]);
        assert_eq!(r.update(&f0, &[Frequency, Base], false), None);
        assert_eq!(r.update(&f1, &[Frequency, Base], false), Some(2500.0));
        assert!(r.has_core_clocks());
        assert!(!r.has_recognized_energy_instances());

        // Unrecognized desktop EMI instances (`rapl_package0_pkg`) do not count as recognized rails.
        let unrec = perf_buffer(&[&[("rapl_package0_pkg", 1_000_000)], &[("rapl_package0_pkg", 1000)]]);
        assert_eq!(r.update(&unrec, &[Energy, Time], false), None);
        assert!(!r.has_recognized_energy_instances());

        // `psu_usb` on battery suppresses `p.in` watts, yet still counts as a recognized rail instance.
        let psu0 = perf_buffer(&[&[("psu_usb", 1_000_000)], &[("psu_usb", 1000)]]);
        let psu1 = perf_buffer(&[&[("psu_usb", 2_000_000)], &[("psu_usb", 2000)]]);
        assert_eq!(r.update(&psu0, &[Energy, Time], true), None);
        assert_eq!(r.update(&psu1, &[Energy, Time], true), None);
        assert!(r.has_recognized_energy_instances());
        assert_eq!(r.watts[ADAPTER_RAIL_IDX], None);

        // On AC `psu_usb` populates `p.in`, and `suppress_adapter_input` clears it immediately on unplug.
        let psu2 = perf_buffer(&[&[("psu_usb", 3_000_000)], &[("psu_usb", 3000)]]);
        assert_eq!(r.update(&psu2, &[Energy, Time], false), None);
        assert!(r.watts[ADAPTER_RAIL_IDX].is_some());
        r.suppress_adapter_input();
        assert_eq!(r.watts[ADAPTER_RAIL_IDX], None);

        // Seed and update ENERGY without clobbering core clocks or zones.
        let e0 = perf_buffer(&[&[("system", 1_000_000)], &[("system", 1000)]]);
        let e1 = perf_buffer(&[&[("system", 2_000_000)], &[("system", 2000)]]);
        assert_eq!(r.update(&e0, &[Energy, Time], false), None);
        assert_eq!(r.update(&e1, &[Energy, Time], false), None);
        assert!(r.has_recognized_energy_instances());
        assert!(r.watts[SYSTEM_RAIL_IDX].is_some());
        assert!(r.has_core_clocks());
        assert!(r.cpu_temp.is_some());

        // A combined helper `R` reply omitting ENERGY clears stale watts while updating clocks.
        let f2 = perf_buffer(&[&[("0,0", 6000)], &[("0,0", 3)]]);
        assert_eq!(r.update_combined_rates(&f2, &[Frequency, Base], false), Some(2500.0));
        assert!(r.has_core_clocks());
        assert_eq!(r.watts[SYSTEM_RAIL_IDX], None);
        assert!(!r.has_recognized_energy_instances());

        // A combined helper `R` reply omitting FREQ clears stale clocks while updating energy.
        let e2 = perf_buffer(&[&[("system", 3_000_000)], &[("system", 3000)]]);
        assert_eq!(r.update_combined_rates(&e2, &[Energy, Time], false), None);
        assert!(!r.has_core_clocks());
        assert!(r.has_recognized_energy_instances());
        assert!(r.cpu_temp.is_some());
    }
}

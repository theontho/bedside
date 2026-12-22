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
const PROCESSOR: Guid = Guid { d1: 0xb4fc721a, d2: 0x0378, d3: 0x476f, d4: [0x89, 0xba, 0xa5, 0xa7, 0x9f, 0x81, 0x0b, 0x36] };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Counter {
    Temperature,
    Energy,
    Time,
    Frequency,
    Base,
}
use Counter::*;
pub(crate) type Spec = (Guid, u32, Counter);
pub(crate) const ZONES: [Spec; 1] = [(THERMAL, 3, Temperature)];
pub(crate) const RATES: [Spec; 4] = [(METER, 2, Energy), (METER, 1, Time), (PROCESSOR, 33, Frequency), (PROCESSOR, 34, Base)];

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
            let words = inst[8..].chunks_exact(2).map(|w| u16::from_le_bytes([w[0], w[1]]));
            for ch in char::decode_utf16(words) {
                match ch.unwrap_or(char::REPLACEMENT_CHARACTER) {
                    '\0' => {
                        if matches!(kind, Energy | Time) {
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

const RAILS: [(&str, &str, &str); 6] = [
    ("cpu_cluster_", "p.cpu", "CPU"),
    ("gpu", "p.gpu", "GPU"),
    ("npu", "p.npu", "NPU"),
    ("memory", "p.dram", "DRAM"),
    ("system", "p.sys", "System"),
    ("psu_usb", "p.in", "Adapter input"),
];

fn rail(name: &str) -> Option<usize> {
    let key = if let Some(cluster) = name.strip_prefix("cpu_cluster_") {
        cluster.parse::<u16>().ok()?;
        "cpu_cluster_"
    } else {
        name
    };
    RAILS.iter().position(|&(instance, _, _)| instance == key)
}

#[derive(Default)]
pub(super) struct Readings {
    name: String,
    cores: BTreeMap<String, Pair>,
    meters: BTreeMap<String, Pair>,
    zones: Vec<(String, f64)>,
    watts: [Option<f64>; RAILS.len()],
    ids: [Option<u32>; RAILS.len()],
    temp_id: Option<u32>,
}

impl Readings {
    fn update(&mut self, data: &[u8], order: &[Counter], on_battery: bool) -> Option<f64> {
        let mut nz = 0;
        let ok = parse(data, order, &mut self.name, |kind, name, v| match kind {
            Temperature => {
                // High Precision Temperature is in tenths of kelvin. Some
                // firmware publishes inactive zones as zero.
                let c = v as f64 / 10.0 - 273.15;
                if (0.0..=125.0).contains(&c) && !name.is_empty() {
                    if nz == self.zones.len() {
                        self.zones.push(Default::default());
                    }
                    name.clone_into(&mut self.zones[nz].0);
                    self.zones[nz].1 = c;
                    nz += 1;
                }
            }
            Frequency | Base => {
                // group,processor; omit both _Total and group,_Total.
                if let Some((g, p)) = name.split_once(',')
                    && g.parse::<u16>().is_ok()
                    && p.parse::<u16>().is_ok()
                {
                    pair(&mut self.cores, name).cur[usize::from(kind == Base)] = Some(v);
                }
            }
            Energy | Time => pair(&mut self.meters, name).cur[usize::from(kind == Time)] = Some(v),
        });
        // Only replace the sources this query sampled. A failed thermal
        // read clears the held zones but must not reset either rate baseline.
        if order.contains(&Temperature) {
            self.zones.truncate(if ok.is_some() { nz } else { 0 });
            if order.len() == 1 {
                return None;
            }
        }
        self.watts.fill(None);
        if ok.is_none() {
            self.cores.clear();
            self.meters.clear();
            return None;
        }
        self.meters.retain(|name, meter| {
            // Energy in pWh, Time in ms: 1 pWh/ms = 3.6e-6 W.
            if let Some(w) = meter.ratio(false).map(|r| r * 3.6e-6)
                && let Some(i) = rail(name)
                && (name != "psu_usb" || (!on_battery && w > 0.0))
            {
                *self.watts[i].get_or_insert(0.0) += w;
            }
            meter.prev.is_some()
        });
        // Actual Frequency is PERF_AVERAGE_BULK: delta numerator / delta
        // 32-bit base, in MHz. A parked core may have no base ticks.
        let (mut sum, mut n) = (0.0, 0);
        self.cores.retain(|_, core| {
            if let Some(mhz) = core.ratio(true).filter(|v| (1.0..=20000.0).contains(v)) {
                sum += mhz;
                n += 1;
            }
            core.prev.is_some()
        });
        (n > 0).then(|| sum / f64::from(n))
    }

    pub(super) fn record(&mut self, reg: &mut Registry, s: &mut Sample) {
        if let Some(t) = self.zones.iter().map(|z| z.1).reduce(f64::max) {
            s.set_f(*self.temp_id.get_or_insert_with(|| reg.add("t.cpu", 1)), 1, t);
        }
        for (i, &(_, series, _)) in RAILS.iter().enumerate() {
            if let Some(w) = self.watts[i] {
                s.set_f(*self.ids[i].get_or_insert_with(|| reg.add(series, 10)), 10, w);
            }
        }
    }

    pub(super) fn has_gpu_power(&self) -> bool {
        self.ids[1].is_some()
    }

    pub(super) fn has_sensors(&self) -> bool {
        !self.zones.is_empty() || self.watts.iter().any(Option::is_some)
    }

    pub(super) fn write_sensors(&self, out: &mut String) {
        for ((_, _, label), w) in RAILS.into_iter().zip(self.watts) {
            crate::sensors::write_row(out, "power", label, "W", w, None);
        }
        for (name, c) in &self.zones {
            crate::sensors::write_row(out, "thermal zones", name, "C", Some(*c), None);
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
                if medium_tick && let Some(q) = &mut self.zones {
                    q.sample(readings, on_battery);
                }
                return self.rates.as_mut()?.sample(readings, on_battery);
            }
            if !self.helper.connected() {
                return None;
            }
            if medium_tick {
                if self.helper.query(b'Z', &mut self.h_order, &mut self.h_data) {
                    readings.update(&self.h_data, &self.h_order, on_battery);
                } else {
                    readings.update(&[], &[Temperature], on_battery);
                }
            }
            if self.helper.query(b'R', &mut self.h_order, &mut self.h_data) {
                readings.update(&self.h_data, &self.h_order, on_battery)
            } else {
                readings.update(&[], &[Energy, Time, Frequency, Base], on_battery)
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
        let [energy, time, freq, base] = RATES;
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

    #[test]
    fn zenbook_samples() {
        let mut r = Readings::default();
        assert_eq!(r.update(FIRST, ORDER, false), None);
        assert!(r.watts.iter().all(Option::is_none));
        let mhz = r.update(SECOND, ORDER, false).unwrap();
        assert_eq!(r.cores.len(), 18);
        assert!((mhz - 798.413).abs() < 0.001);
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
        assert!(out.contains("\\_SB.TZ99") && !out.contains("TZ90") && out.contains("Adapter input"));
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
    fn malformed_zone_name_only_replaces_the_bad_character() {
        let mut b = SECOND.to_vec();
        // Unpaired high surrogate in the first thermal zone (\\_SB.TZ37).
        b[2752..2754].copy_from_slice(&0xd800u16.to_le_bytes());
        let mut r = Readings::default();
        r.update(FIRST, ORDER, false);
        assert!(r.update(&b, ORDER, false).is_some());
        assert!(r.watts[0].is_some());
        assert_eq!(r.zones.len(), 12);
        assert_eq!(r.zones[0].0, "\u{fffd}_SB.TZ37");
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
        let mut p = Pair { prev: Some((100, 20)), cur: [Some(200), Some(20)] };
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
        let mut p = Pair { prev: Some((100, u64::from(u32::MAX) - 1)), cur: [Some(4100), Some(2)] };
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
}

//! PerfLib V2 consumer. One local query, one call per sample. Only the
//! query handle and its buffer need Windows; decode the bytes on any host.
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
enum Counter {
    Temperature,
    Energy,
    Time,
    Frequency,
    Base,
}
use Counter::*;
const COUNTERS: [(Guid, u32, Counter); 5] =
    [(THERMAL, 3, Temperature), (METER, 2, Energy), (METER, 1, Time), (PROCESSOR, 33, Frequency), (PROCESSOR, 34, Base)];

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
                match ch.ok()? {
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
        self.watts.fill(None);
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
        if ok.is_none() {
            self.zones.clear();
            self.cores.clear();
            self.meters.clear();
            return None;
        }
        self.zones.truncate(nz);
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

#[cfg(windows)]
pub(super) use native::Query;

#[cfg(windows)]
mod native {
    use super::*;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn PerfOpenQueryHandle(machine: *const u16, query: *mut usize) -> u32;
        fn PerfCloseQueryHandle(query: usize) -> u32;
        fn PerfAddCounters(query: usize, counters: *mut Identifier, bytes: u32) -> u32;
        fn PerfQueryCounterInfo(query: usize, counters: *mut Identifier, bytes: u32, used: *mut u32) -> u32;
        fn PerfQueryCounterData(query: usize, data: *mut u64, bytes: u32, used: *mut u32) -> u32;
    }

    pub(in crate::collect) struct Query {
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
        pub(in crate::collect) fn open() -> Option<Self> {
            Self::new(COUNTERS)
        }

        fn new(specs: [(Guid, u32, Counter); 5]) -> Option<Self> {
            let mut handle = 0;
            // SAFETY: local machine, valid out-pointer.
            if unsafe { PerfOpenQueryHandle(std::ptr::null(), &mut handle) } != 0 {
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
                if PerfAddCounters(handle, ids.as_mut_ptr(), bytes) != 0 || ids.iter().all(|id| id.status != 0) {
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
            let mut order = [None; 5];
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

        fn data(handle: usize, buf: &mut Vec<u64>) -> Option<&[u8]> {
            const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
            let mut used = 0;
            for _ in 0..2 {
                let bytes = size_of_val(buf.as_slice()) as u32;
                // SAFETY: live query and an 8-aligned buffer of `bytes` bytes.
                let status = unsafe { PerfQueryCounterData(handle, buf.as_mut_ptr(), bytes, &mut used) };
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

        pub(in crate::collect) fn sample(&mut self, readings: &mut Readings, on_battery: bool) -> Option<f64> {
            readings.update(Self::data(self.handle, &mut self.buf).unwrap_or_default(), &self.order, on_battery)
        }
    }

    #[test]
    #[ignore]
    fn query_cost() {
        let mut q = Query::open().unwrap();
        let mut r = Readings::default();
        let (mut reg, mut s) = (Registry::new(), Sample::new());
        q.sample(&mut r, false);
        let (cpu, wall) = (crate::win::process_cpu_ns(), crate::sys::mono_ns());
        let n = 5000;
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

    #[test]
    fn absent_counter_set() {
        let mut specs = COUNTERS;
        specs[0].0 = Guid::default();
        if let Some(q) = Query::new(specs) {
            assert!(!q.order.contains(&Temperature));
        }
        assert!(Query::new([(Guid::default(), 3, Temperature); 5]).is_none());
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

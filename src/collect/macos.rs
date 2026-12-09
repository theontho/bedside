//! macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses.
//!
//! - CPU: host_processor_info ticks per core; E/P cluster averages.
//! - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//!   compressed), vm.swapusage, swap in/out and page-in rates.
//! - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//!   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
//! - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
//! - Power and GPU: IOReport "Energy Model" (CPU/GPU/ANE/DRAM energy) and
//!   "GPU Stats" residency, as macmon does; whole-machine power from
//!   AppleSmartBattery PowerTelemetryData (SystemLoad).
//! - Temperatures: IOHIDEventSystem sensors (no SMC, no sudo), every 10 s.
//! - Thermal pressure via notify(3); battery percent and AC state.
use super::darwin::{self as d, Cf, CFTypeRef, io_object_t};
use super::fs::Fs;
use super::{Shared, agent_kind};
use crate::series::{Registry, Sample};
use crate::sys::{mono_ns, thread_cpu_ns};
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::io;

const MAX_CORES: usize = 64;
const MAX_NETS: usize = 8;
const MAX_DISKS: usize = 16;
const MAX_TEMPS: usize = 16;
const SEC: u64 = 1_000_000_000;
const IOR_EVERY_NS: u64 = 3_900_000_000;
const PROF_NAMES: [&str; 10] = ["scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"];

/// Significant-digit rounding for rates (bedside `parse.sig`).
fn sig(v: f64, digits: u8) -> f64 {
    if v.is_nan() || v <= 0.0 {
        return 0.0;
    }
    let mag = v.log10().floor() + 1.0;
    let p = 10f64.powf(mag - digits as f64);
    if p <= 1.0 { v.round() } else { (v / p).round() * p }
}

struct Net {
    name: String,
    kind: &'static str,
    index: u32,
    rx: u32,
    tx: u32,
    rxt: u32,
    txt: u32,
    prev: Option<(u64, u64)>,
    seen: bool,
}

struct Disk {
    name: String,
    obj: io_object_t,
    r: u32,
    w: u32,
    u: u32,
    prev: Option<[u64; 3]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TempKind {
    Cpu = 0,
    Gpu = 1,
    Ssd = 2,
    Batt = 3,
}

struct Keys {
    stats: Cf,
    bytes_r: Cf,
    bytes_w: Cf,
    time_r: Cf,
    time_w: Cf,
    bsd: Cf,
    telemetry: Cf,
    sys_load: Cf,
    power_in: Cf,
    cur_cap: Cf,
    max_cap: Cf,
    ext: Cf,
    channels: Cf,
    product: Cf,
    protocol: Cf,
    interconnect: Cf,
}

struct Ids {
    cpu: u32,
    usr: u32,
    sys: u32,
    nice: u32,
    cpu_e: u32,
    cpu_p: u32,
    load1: u32,
    load5: u32,
    load15: u32,
    mtotal: u32,
    mavail: u32,
    mused: u32,
    mcache: u32,
    mapp: u32,
    mwired: u32,
    mcomp: u32,
    mfree: u32,
    swtotal: u32,
    swused: u32,
    swin: u32,
    swout: u32,
    majflt: u32,
    procs: u32,
    ag: [u32; 3],
    /// p.cpu p.gpu p.ane p.dram m0.u, in power_last order
    power: [u32; 5],
    p_sys: u32,
    p_disp: u32,
    gmem: u32,
    gmemt: u32,
    t: [u32; 4],
    batt: u32,
    ac: u32,
    thermal: u32,
    cmax: u32,
    cbusy: u32,
    mpress: u32,
    mpress_pct: u32,
    dcmp: u32,
    mcorig: u32,
}

struct Ior {
    r: d::IOReport,
    /// IOReportSubscriptionRef; kept for the process lifetime (never released, as in bedside).
    sub: *const c_void,
    chans: Cf,
    prev: Option<Cf>,
    prev_ns: u64,
}

struct Temps {
    h: d::Hid,
    _client: Cf,
    /// Owns the service clients that `list` borrows.
    _services: Cf,
    list: Vec<(CFTypeRef, TempKind)>,
}

const MAX_FANS: usize = 4;

/// A plausible SMC reading by key kind (T temperature, P power, V volts,
/// else amps): absent sensors read 0 or junk, and some power keys hold
/// round placeholder values.
fn smc_plausible(kind: u8, v: f64) -> bool {
    match kind {
        b'T' => v > 10.0 && v < 150.0,
        b'P' => v != 0.0 && v.abs() < 400.0 && !(v.abs() >= 100.0 && v == v.round()),
        b'V' => v != 0.0 && v.abs() <= 60.0,
        _ => v != 0.0 && v.abs() <= 40.0,
    }
}

/// A HID temperature worth keeping: NaN fails every comparison, so it is
/// tested the positive way.
fn plausible_temp(v: f64) -> bool {
    v > 0.0 && v <= 150.0
}

/// SMC fan key F<n><suffix> (n < MAX_FANS, one digit).
fn fan_key(n: usize, suffix: &[u8; 2]) -> u32 {
    d::fourcc(&[b'F', b'0' + n as u8, suffix[0], suffix[1]])
}

struct SmcKey {
    key: u32,
    info: [u32; 2],
    group: &'static str,
    label: String,
    unit: &'static str,
    kind: u8,
    value: Option<f64>,
    rail: bool,
}

struct BattKeys {
    voltage: Cf,
    amperage: Cf,
    cycles: Cf,
    design_cycles: Cf,
    to_empty: Cf,
    to_full: Cf,
    charging: Cf,
    full: Cf,
    data: Cf,
    design_cap: Cf,
    raw_max: Cf,
    nominal: Cf,
    adapter: Cf,
    watts: Cf,
    temp: Cf,
}

pub struct Mac {
    pub shared: Shared,
    host: d::mach_port_t,
    page: u64,
    ncores: usize,
    n_e: usize,
    cpu_name: String,
    prev: [[u32; 4]; MAX_CORES],
    prev_len: usize,
    prev_vm: Option<d::VmStats64>,
    prev_ns: u64,
    mem_total: u64,
    nets: Vec<Net>,
    disks: Vec<Disk>,
    rtbuf: Vec<u8>,
    last_scan: u64,
    last_slow: u64,
    last_procs: u64,
    ior: Option<Ior>,
    power_last: [Option<f64>; 5],
    temps: Option<Temps>,
    temp_last: [Option<f64>; 4],
    batt: io_object_t,
    fs: Fs,
    smc: Option<d::Smc>,
    /// PSTR key info
    smc_sys: Option<[u32; 2]>,
    smc_disp_key: u32,
    /// PDBR / PBwo key info
    smc_disp: Option<[u32; 2]>,
    /// Direct AppleSMC CPU/GPU die temperature keys (used on M1/M1 Pro where
    /// IOHID only exposes PMIC `PMU tdie*`/`PMU TP*g` sensors).
    smc_cpu_temp: Vec<(u32, [u32; 2])>,
    smc_gpu_temp: Vec<(u32, [u32; 2])>,
    hid_has_mtr: [bool; 2],
    agx: io_object_t,
    k_perf: Cf,
    k_gin: Cf,
    k_galloc: Cf,
    thermal_token: Option<c_int>,
    k: Keys,
    id: Ids,
    core_ids: Vec<u32>,
    profiling: bool,
    prof_ns: [u64; 10],
    pids: Vec<c_int>,
    sc_tried: bool,
    sc: Option<d::Sc>,
    // fans (SMC F<n>Ac) and battery power, every 10 s
    fan_info: Vec<[u32; 2]>,
    fan_ids: Vec<u32>,
    fan_max: Vec<Option<f64>>,
    fan_last: Vec<Option<f64>>,
    batt_w_id: Option<u32>,
    batt_w_last: Option<f64>,
    batt_pct_last: Option<f64>,
    ac_last: Option<i64>,
    /// batt.min: minutes to empty (on battery) or to full (charging)
    batt_min_id: Option<u32>,
    batt_min_last: Option<f64>,
    /// adapter input (PowerTelemetryData SystemPowerIn), every 10 s
    p_in_id: Option<u32>,
    p_in_last: Option<f64>,
    // sensors panel: every SMC temperature, power, voltage and current key
    smc_list: Vec<SmcKey>,
    smc_enumerated: bool,
    smc_temps_ns: u64,
    smc_tcur: usize,
    smc_rcur: usize,
    bk: BattKeys,
    helper: crate::macos_helper::Client,
    wifi_ids: Option<[u32; 3]>,
    wifi_last: [Option<f64>; 3],
}

// SAFETY: the raw pointers are CF/IOReport/IOHID objects owned by this value and
// only used through `&mut self`; moving them to another thread is fine (CF
// reference counting is thread-safe), and Mac is not Sync.
unsafe impl Send for Mac {}

impl Drop for Mac {
    fn drop(&mut self) {
        for dk in &self.disks {
            d::IOObjectRelease(dk.obj);
        }
        if self.batt != 0 {
            d::IOObjectRelease(self.batt);
        }
        if self.agx != 0 {
            d::IOObjectRelease(self.agx);
        }
        // SAFETY: host came from mach_host_self (one send right per call).
        unsafe { d::mach_port_deallocate(d::mach_task_self(), self.host) };
    }
}

impl Mac {
    pub fn new(reg: &mut Registry) -> io::Result<Mac> {
        let page = d::sysctl_int::<u64>("hw.pagesize").unwrap_or(16384);
        let mem_total = d::sysctl_int::<u64>("hw.memsize").unwrap_or(0);
        let ncores = (d::sysctl_int::<u32>("hw.ncpu").unwrap_or(1) as usize).min(MAX_CORES);
        // On Apple Silicon the efficiency cores come first.
        let n_e = if d::sysctl_int::<u32>("hw.nperflevels").unwrap_or(1) > 1 {
            d::sysctl_int::<u32>("hw.perflevel1.logicalcpu").unwrap_or(0) as usize
        } else {
            0
        };
        let cpu_name = d::sysctl_str("machdep.cpu.brand_string").unwrap_or_else(|| "Mac".into());
        let id = Ids {
            cpu: reg.add("cpu", 10),
            usr: reg.add("cpu.usr", 1),
            sys: reg.add("cpu.sys", 1),
            nice: reg.add("cpu.nice", 1),
            cpu_e: reg.add("cpu.e", 1),
            cpu_p: reg.add("cpu.p", 1),
            load1: reg.add("load1", 100),
            load5: reg.add("load5", 100),
            load15: reg.add("load15", 100),
            mtotal: reg.add("mem.total", 1),
            mavail: reg.add("mem.avail", 1),
            mused: reg.add("mem.used", 1),
            mcache: reg.add("mem.cache", 1),
            mapp: reg.add("mem.app", 1),
            mwired: reg.add("mem.wired", 1),
            mcomp: reg.add("mem.comp", 1),
            mfree: reg.add("mem.free", 1),
            swtotal: reg.add("swap.total", 1),
            swused: reg.add("swap.used", 1),
            swin: reg.add("swap.in", 1),
            swout: reg.add("swap.out", 1),
            majflt: reg.add("majflt", 1),
            procs: reg.add("procs", 1),
            ag: [reg.add("ag.claude", 1), reg.add("ag.codex", 1), reg.add("ag.node", 1)],
            power: [reg.add("p.cpu", 10), reg.add("p.gpu", 10), reg.add("p.ane", 10), reg.add("p.dram", 10), 0],
            p_sys: reg.add("p.sys", 10),
            p_disp: reg.add("p.display", 10),
            gmem: reg.add("m0.mem", 1),
            gmemt: reg.add("m0.memt", 1),
            t: [0; 4],
            batt: 0,
            ac: 0,
            thermal: 0,
            cmax: 0,
            cbusy: 0,
            mpress: 0,
            dcmp: 0,
            mcorig: 0,
            mpress_pct: 0,
        };
        let mut id = id;
        id.power[4] = reg.add("m0.u", 1);
        id.t = [reg.add("t.cpu", 1), reg.add("m0.t", 1), reg.add("t.ssd", 1), reg.add("t.batt", 1)];
        id.batt = reg.add("batt", 1);
        id.ac = reg.add("ac", 1);
        id.thermal = reg.add("thermal", 1);
        let core_ids = (0..ncores).map(|i| reg.add(&format!("c.{i}"), 1)).collect();
        id.cmax = reg.add("cpu.max", 10);
        id.cbusy = reg.add("cpu.nbusy", 1);
        id.mpress = reg.add("mem.press", 1);
        id.dcmp = reg.add("mem.dcmp", 1);
        id.mcorig = reg.add("mem.comp.orig", 1);
        id.mpress_pct = reg.add("mem.press.pct", 1);
        let k = Keys {
            stats: d::cfstr("Statistics"),
            bytes_r: d::cfstr("Bytes (Read)"),
            bytes_w: d::cfstr("Bytes (Write)"),
            time_r: d::cfstr("Total Time (Read)"),
            time_w: d::cfstr("Total Time (Write)"),
            bsd: d::cfstr("BSD Name"),
            telemetry: d::cfstr("PowerTelemetryData"),
            sys_load: d::cfstr("SystemLoad"),
            power_in: d::cfstr("SystemPowerIn"),
            cur_cap: d::cfstr("CurrentCapacity"),
            max_cap: d::cfstr("MaxCapacity"),
            ext: d::cfstr("ExternalConnected"),
            channels: d::cfstr("IOReportChannels"),
            product: d::cfstr("Product"),
            protocol: d::cfstr("Protocol Characteristics"),
            interconnect: d::cfstr("Physical Interconnect"),
        };
        let mut m = Mac {
            shared: Shared::default(),
            host: d::mach_host_self(),
            page,
            ncores,
            n_e,
            cpu_name,
            prev: [[0; 4]; MAX_CORES],
            prev_len: 0,
            prev_vm: None,
            prev_ns: 0,
            mem_total,
            nets: Vec::new(),
            disks: Vec::new(),
            rtbuf: vec![0; 64 * 1024],
            last_scan: mono_ns(),
            last_slow: 0,
            last_procs: 0,
            ior: None,
            power_last: [None; 5],
            temps: None,
            temp_last: [None; 4],
            batt: 0,
            fs: Fs::default(),
            smc: None,
            smc_sys: None,
            smc_disp_key: 0,
            smc_disp: None,
            smc_cpu_temp: Vec::new(),
            smc_gpu_temp: Vec::new(),
            hid_has_mtr: [false; 2],
            agx: 0,
            k_perf: d::cfstr("PerformanceStatistics"),
            k_gin: d::cfstr("In use system memory"),
            k_galloc: d::cfstr("Alloc system memory"),
            thermal_token: None,
            k,
            id,
            core_ids,
            profiling: false,
            prof_ns: [0; 10],
            pids: Vec::new(),
            sc_tried: false,
            sc: None,
            fan_info: Vec::new(),
            fan_ids: Vec::new(),
            fan_max: Vec::new(),
            fan_last: Vec::new(),
            batt_w_id: None,
            batt_w_last: None,
            batt_pct_last: None,
            ac_last: None,
            batt_min_id: None,
            batt_min_last: None,
            p_in_id: None,
            p_in_last: None,
            smc_list: Vec::new(),
            smc_enumerated: false,
            smc_temps_ns: 0,
            smc_tcur: 0,
            smc_rcur: 0,
            bk: BattKeys {
                voltage: d::cfstr("Voltage"),
                amperage: d::cfstr("Amperage"),
                cycles: d::cfstr("CycleCount"),
                design_cycles: d::cfstr("DesignCycleCount9C"),
                to_empty: d::cfstr("AvgTimeToEmpty"),
                to_full: d::cfstr("AvgTimeToFull"),
                charging: d::cfstr("IsCharging"),
                full: d::cfstr("FullyCharged"),
                data: d::cfstr("BatteryData"),
                design_cap: d::cfstr("DesignCapacity"),
                raw_max: d::cfstr("AppleRawMaxCapacity"),
                nominal: d::cfstr("NominalChargeCapacity"),
                adapter: d::cfstr("AdapterDetails"),
                watts: d::cfstr("Watts"),
                temp: d::cfstr("Temperature"),
            },
            helper: crate::macos_helper::Client::default_path(),
            wifi_ids: None,
            wifi_last: [None; 3],
        };
        m.ior = m.init_ioreport();
        m.temps = m.init_temps();
        // SAFETY: literal class name; the matching dictionary is consumed by the call.
        m.batt = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AppleSmartBattery".as_ptr())) };
        m.init_smc();
        if m.batt != 0 {
            m.batt_w_id = Some(reg.add("batt.w", 10));
            m.p_in_id = Some(reg.add("p.in", 10));
        }
        m.init_fans(reg);
        // SAFETY: literal class name; the matching dictionary is consumed by the call.
        m.agx = unsafe { d::IOServiceGetMatchingService(0, d::IOServiceMatching(c"AGXAccelerator".as_ptr())) };
        let mut tok: c_int = 0;
        // SAFETY: literal notification name; tok is a valid out-pointer.
        if unsafe { d::notify_register_check(c"com.apple.system.thermalpressurelevel".as_ptr(), &mut tok) } == 0 {
            m.thermal_token = Some(tok);
        }
        m.scan(reg);
        Ok(m)
    }

    // ------------------------------------------------------------ setup

    fn init_ioreport(&self) -> Option<Ior> {
        let r = d::IOReport::load()?;
        let groups: [(&str, Option<&str>); 2] = [("Energy Model", None), ("GPU Stats", Some("GPU Performance States"))];
        let mut all: Option<Cf> = None;
        for (g, sub) in groups {
            let (g, sub) = (d::cfstr(g), sub.map(d::cfstr));
            let subp = sub.as_ref().map_or(std::ptr::null(), Cf::ptr);
            // SAFETY: CFString arguments; the result is +1 (Copy rule).
            let Some(ch) = Cf::new(unsafe { (r.copy_channels_in_group)(g.ptr(), subp, 0, 0, 0) }) else { continue };
            match &all {
                // SAFETY: ch is a CFDictionary; the copy is +1.
                None => all = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), d::CFDictionaryGetCount(ch.ptr()), ch.ptr()) }),
                // SAFETY: both are IOReport channel dictionaries; `a` is mutable.
                Some(a) => unsafe { (r.merge_channels)(a.ptr(), ch.ptr(), std::ptr::null()) },
            }
        }
        let all = all?;
        // Subscribe only to the channels we read: sampling cost scales with
        // the channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
        // SAFETY: all is a CFDictionary; the copy is +1.
        let ch = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), 0, all.ptr()) })?;
        let arr = d::dict_get(all.ptr(), &self.k.channels);
        if !arr.is_null() {
            // SAFETY: kCFTypeArrayCallBacks is the CF-provided callbacks struct; result is +1.
            let keep = Cf::new(unsafe { d::CFArrayCreateMutable(std::ptr::null(), 0, &d::kCFTypeArrayCallBacks) })?;
            for it in d::array_items(arr) {
                // SAFETY: it is an IOReport channel dictionary; Get rule (borrowed).
                let name = d::to_string(unsafe { (r.channel_get_channel_name)(it) });
                if want_channel(&name) {
                    // SAFETY: keep is a mutable CFArray retaining its values.
                    unsafe { d::CFArrayAppendValue(keep.ptr(), it) };
                }
            }
            // SAFETY: ch is a mutable CFDictionary with CFType callbacks.
            unsafe { d::CFDictionarySetValue(ch.ptr(), self.k.channels.ptr(), keep.ptr()) };
        }
        let mut subbed: CFTypeRef = std::ptr::null();
        // SAFETY: ch is a channel dictionary; subbed is a valid out-pointer.
        let sub = unsafe { (r.create_subscription)(std::ptr::null(), ch.ptr(), &mut subbed, 0, std::ptr::null()) };
        // `subbed` is leaked as in bedside (a one-off at startup).
        if sub.is_null() {
            return None;
        }
        Some(Ior { r, sub, chans: ch, prev: None, prev_ns: 0 })
    }

    fn init_temps(&mut self) -> Option<Temps> {
        let h = d::Hid::load()?;
        // SAFETY: default allocator; result is +1.
        let client = Cf::new(unsafe { (h.client_create)(std::ptr::null()) })?;
        // SAFETY: CF-provided callback structs; result is +1.
        let matching = Cf::new(unsafe {
            d::CFDictionaryCreateMutable(std::ptr::null(), 0, &d::kCFTypeDictionaryKeyCallBacks, &d::kCFTypeDictionaryValueCallBacks)
        })?;
        for (key, v) in [("PrimaryUsagePage", 0xff00i32), ("PrimaryUsage", 5)] {
            // SAFETY: v is a valid i32 for kCFNumberSInt32Type; result is +1.
            let n = Cf::new(unsafe { d::CFNumberCreate(std::ptr::null(), d::kCFNumberSInt32Type, &v as *const i32 as *const c_void) })?;
            let key = d::cfstr(key);
            // SAFETY: matching is a mutable CFDictionary that retains key and value.
            unsafe { d::CFDictionarySetValue(matching.ptr(), key.ptr(), n.ptr()) };
        }
        // SAFETY: client and matching are live CF objects.
        unsafe { (h.set_matching)(client.ptr(), matching.ptr()) };
        // SAFETY: client is live; result is +1.
        let services = Cf::new(unsafe { (h.copy_services)(client.ptr()) })?;
        // Keep a handful of sensors per kind: reading each one is an IPC.
        let mut per = [0usize; 4];
        let mut list = Vec::new();
        for s in d::array_items(services.ptr()) {
            // SAFETY: s is an IOHIDServiceClient; result is +1.
            let Some(p) = Cf::new(unsafe { (h.service_copy_property)(s, self.k.product.ptr()) }) else { continue };
            let pname = d::to_string(p.ptr());
            let Some(kind) = classify_temp(&pname) else { continue };
            if pname.contains("ACC MTR Temp") {
                self.hid_has_mtr[0] = true;
            } else if pname.starts_with("GPU MTR Temp") {
                self.hid_has_mtr[1] = true;
            }
            let cap = match kind {
                TempKind::Cpu => 6,
                TempKind::Gpu => 4,
                _ => 1,
            };
            if per[kind as usize] >= cap || list.len() == MAX_TEMPS {
                continue;
            }
            per[kind as usize] += 1;
            list.push((s, kind));
        }
        Some(Temps { h, _client: client, _services: services, list })
    }

    /// Discover interfaces and disks (startup and every 60 s).
    fn scan(&mut self, reg: &mut Registry) {
        self.scan_nets(reg);
        self.scan_disks(reg);
    }

    fn scan_nets(&mut self, reg: &mut Registry) {
        // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
        let mut wifi = Vec::new();
        let mut ether = Vec::new();
        if !self.sc_tried {
            self.sc_tried = true;
            self.sc = d::Sc::load();
        }
        if let Some(sc) = self.sc
            // SAFETY: no arguments; result is +1.
            && let Some(all) = Cf::new(unsafe { (sc.copy_all)() })
        {
            for ifc in d::array_items(all.ptr()) {
                // SAFETY: ifc is an SCNetworkInterface; both getters follow the Get rule.
                let (bsd, ty) = unsafe { (d::to_string((sc.get_bsd_name)(ifc)), d::to_string((sc.get_type)(ifc))) };
                if bsd.is_empty() {
                    continue;
                }
                if ty == "IEEE80211" && wifi.len() < 8 {
                    wifi.push(bsd);
                } else if ty == "Ethernet" && ether.len() < 8 {
                    ether.push(bsd);
                }
            }
        }
        let ts_name = tailscale_if();
        for n in &mut self.nets {
            n.seen = false;
        }
        for_each_rt_entry(&mut self.rtbuf, |e| {
            let Some(name) = index_name(e.index) else { return };
            let kind = if ts_name.as_deref() == Some(name.as_str()) {
                "tailscale"
            } else if wifi.contains(&name) {
                "wifi"
            } else if ether.contains(&name) {
                "ether"
            } else {
                return;
            };
            // only interfaces that are up and have carried traffic
            if e.flags & 1 == 0 || (e.ibytes == 0 && e.obytes == 0) {
                return;
            }
            if let Some(n) = self.nets.iter_mut().find(|n| n.name == name) {
                n.seen = true;
                n.index = e.index;
                return;
            }
            if self.nets.len() == MAX_NETS {
                return;
            }
            let rx = reg.add(&format!("n.{name}.rx"), 1);
            let tx = reg.add(&format!("n.{name}.tx"), 1);
            let rxt = reg.add(&format!("n.{name}.rxtot"), 1);
            let txt = reg.add(&format!("n.{name}.txtot"), 1);
            self.nets.push(Net { name, kind, index: e.index, rx, tx, rxt, txt, prev: None, seen: true });
        });
    }

    fn scan_disks(&mut self, reg: &mut Registry) {
        let mut iter: io_object_t = 0;
        // SAFETY: literal class name; matching dict consumed; iter is a valid out-pointer.
        if unsafe { d::IOServiceGetMatchingServices(0, d::IOServiceMatching(c"IOBlockStorageDriver".as_ptr()), &mut iter) } != 0 {
            return;
        }
        loop {
            let obj = d::IOIteratorNext(iter);
            if obj == 0 {
                break;
            }
            let mut child: io_object_t = 0;
            let mut nm = String::new();
            // SAFETY: obj is a live registry entry; child is a valid out-pointer.
            if unsafe { d::IORegistryEntryGetChildEntry(obj, c"IOService".as_ptr(), &mut child) } == 0 {
                if let Some(p) = d::io_property(child, &self.k.bsd) {
                    nm = d::to_string(p.ptr());
                }
                d::IOObjectRelease(child);
            }
            if nm.is_empty() {
                d::IOObjectRelease(obj);
                continue;
            }
            // rescans (every 60 s) add disks attached since: external drives
            if let Some(i) = self.disks.iter().position(|dk| dk.name == nm) {
                if d::IOObjectIsEqualTo(self.disks[i].obj, obj) != 0 || self.is_virtual(obj) {
                    d::IOObjectRelease(obj);
                } else {
                    // that disk went away and another took its name: keep the series
                    let dk = &mut self.disks[i];
                    d::IOObjectRelease(dk.obj);
                    dk.obj = obj;
                    dk.prev = None;
                }
                continue;
            }
            // physical disks only: skip disk images ("Virtual Interface") and idle readers
            if self.disks.len() == MAX_DISKS || self.is_virtual(obj) || !self.disk_has_io(obj) {
                d::IOObjectRelease(obj);
                continue;
            }
            let r = reg.add(&format!("d.{nm}.r"), 1);
            let w = reg.add(&format!("d.{nm}.w"), 1);
            let u = reg.add(&format!("d.{nm}.u"), 1);
            self.disks.push(Disk { name: nm, obj, r, w, u, prev: None });
        }
        d::IOObjectRelease(iter);
    }

    fn is_virtual(&self, obj: io_object_t) -> bool {
        // SAFETY: obj is live; plane literal; key is a CFString; result is +1.
        // Options 3 = kIORegistryIterateRecursively | kIORegistryIterateParents.
        let pc = unsafe { d::IORegistryEntrySearchCFProperty(obj, c"IOService".as_ptr(), self.k.protocol.ptr(), std::ptr::null(), 3) };
        let Some(pc) = Cf::new(pc) else { return false };
        d::to_string(d::dict_get(pc.ptr(), &self.k.interconnect)) == "Virtual Interface"
    }

    fn disk_has_io(&self, obj: io_object_t) -> bool {
        self.disk_stats(obj).is_some_and(|st| st[0] + st[1] > 0)
    }

    fn disk_stats(&self, obj: io_object_t) -> Option<[u64; 3]> {
        let p = d::io_property(obj, &self.k.stats)?;
        if d::type_of(p.ptr()) != d::CFDictionaryGetTypeID() {
            return None;
        }
        let get = |k: &Cf| d::dict_i64(p.ptr(), k).unwrap_or(0).max(0) as u64;
        Some([get(&self.k.bytes_r), get(&self.k.bytes_w), get(&self.k.time_r) + get(&self.k.time_w)])
    }

    // ------------------------------------------------------------ sampling

    fn mark(&mut self, slot: usize, t: &mut u64) {
        if self.profiling {
            let n = thread_cpu_ns();
            self.prof_ns[slot] += n - *t;
            *t = n;
        }
    }

    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        let now_ns = mono_ns();
        let dt = if self.prev_ns > 0 { (now_ns - self.prev_ns) as f64 / 1e9 } else { 0.0 };
        self.prev_ns = now_ns;
        self.shared = Shared { dt_s: dt, ..Shared::default() };
        let mut pt = if self.profiling { thread_cpu_ns() } else { 0 };
        if now_ns - self.last_scan > 60 * SEC {
            self.last_scan = now_ns;
            self.scan(reg);
        }
        self.mark(0, &mut pt);
        self.sample_cpu(s);
        let mut la = [0f64; 3];
        // SAFETY: la holds 3 doubles.
        if unsafe { libc::getloadavg(la.as_mut_ptr(), 3) } == 3 {
            s.set_f(self.id.load1, 100, la[0]);
            s.set_f(self.id.load5, 100, la[1]);
            s.set_f(self.id.load15, 100, la[2]);
        }
        self.mark(1, &mut pt);
        self.sample_mem(s, dt);
        self.mark(2, &mut pt);
        self.sample_net(s, dt);
        self.mark(3, &mut pt);
        self.sample_disk(s, dt);
        self.fs.sample(reg, s, now_ns);
        self.mark(4, &mut pt);
        // IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy
        // Model driver), so it runs every 4 s; counters are cumulative, so
        // energy stays exact and the held power is the 4 s average.
        if let Some(ior) = &self.ior
            && (ior.prev_ns == 0 || now_ns - ior.prev_ns >= IOR_EVERY_NS)
        {
            self.sample_power(now_ns);
        }
        for (i, v) in self.power_last.iter().enumerate() {
            if let Some(w) = v {
                s.set_f(self.id.power[i], if i == 4 { 1 } else { 10 }, *w);
            }
        }
        self.shared.pkg_w = self.power_last[0];
        self.shared.gpu_w[0] = self.power_last[1];
        self.mark(5, &mut pt);
        // SMC first: the battery's SystemLoad is the fallback when PSTR is
        // missing or fails to read this sample
        let sys_from_smc = self.sample_smc(s);
        self.sample_battery(s, sys_from_smc);
        self.sample_gpu_mem(s);
        self.mark(6, &mut pt);
        if self.last_slow == 0 || now_ns - self.last_slow >= 10 * SEC {
            self.last_slow = now_ns;
            self.read_temps();
            self.read_fans();
            self.read_battery_slow(reg);
            self.read_wifi_slow(reg);
        }
        if let Some(ids) = self.wifi_ids {
            if let Some(v) = self.wifi_last[0] {
                s.set(ids[0], v.round() as i64);
            }
            if let Some(v) = self.wifi_last[1] {
                s.set(ids[1], v.round() as i64);
            }
            if let Some(v) = self.wifi_last[2] {
                s.set_f(ids[2], 10, v);
            }
        }
        if let Some(pct) = self.batt_pct_last {
            s.set_f(self.id.batt, 1, pct);
        }
        if let Some(e) = self.ac_last {
            s.set(self.id.ac, e);
        }
        if let (Some(id), Some(m)) = (self.batt_min_id, self.batt_min_last) {
            s.set(id, m.round() as i64);
        }
        for (k, v) in self.fan_last.iter().enumerate() {
            if let Some(v) = v {
                s.set_f(self.fan_ids[k], 1, *v);
            }
        }
        if let Some(bid) = self.batt_w_id
            && let Some(w) = self.batt_w_last
        {
            s.set_f(bid, 10, w);
        }
        if let Some(id) = self.p_in_id
            && let Some(w) = self.p_in_last
        {
            s.set_f(id, 10, w);
        }
        for (i, t) in self.temp_last.iter().enumerate() {
            if let Some(v) = t {
                s.set(self.id.t[i], v.round() as i64);
            }
        }
        self.mark(7, &mut pt);
        if let Some(tok) = self.thermal_token {
            let mut st = 0u64;
            // SAFETY: tok came from notify_register_check; st is a valid out-pointer.
            if unsafe { d::notify_get_state(tok, &mut st) } == 0 {
                s.set(self.id.thermal, st.min(100) as i64);
            }
        }
        self.mark(8, &mut pt);
        if self.last_procs == 0 || now_ns - self.last_procs >= 30 * SEC {
            self.last_procs = now_ns;
            self.scan_procs(s);
        }
        self.mark(9, &mut pt);
    }

    fn sample_cpu(&mut self, s: &mut Sample) {
        let mut ncpu: d::natural_t = 0;
        let mut info: *mut c_int = std::ptr::null_mut();
        let mut cnt: c_uint = 0;
        // SAFETY: all three are valid out-pointers.
        if unsafe { d::host_processor_info(self.host, d::PROCESSOR_CPU_LOAD_INFO, &mut ncpu, &mut info, &mut cnt) } != 0 || info.is_null() {
            return;
        }
        let n = (ncpu as usize).min(self.ncores);
        // SAFETY: the kernel returned `cnt` ints (4 per CPU, n <= ncpu) at `info`.
        let ticks = unsafe { std::slice::from_raw_parts(info as *const u32, cnt as usize) };
        let count = n.min(ticks.len() / 4);
        let mut cur = [[0u32; 4]; MAX_CORES];
        for i in 0..count {
            cur[i] = [ticks[i * 4], ticks[i * 4 + 1], ticks[i * 4 + 2], ticks[i * 4 + 3]];
        }
        // SAFETY: the array was vm_allocate'd for us; `ticks` is not used after this.
        unsafe { d::vm_deallocate(d::mach_task_self(), info as usize, cnt as usize * size_of::<c_int>()) };
        if self.prev_len == count {
            let mut tot = [0u64; 4]; // user, system, idle, nice
            let mut grp = [[0f64; 2]; 2]; // [e/p][busy, total]
            let mut busy_pct = [0f64; MAX_CORES];
            let mut nb = 0;
            for (i, (c, p)) in cur[..count].iter().zip(&self.prev[..count]).enumerate() {
                // u32 counters wrap
                let dl: [u64; 4] = std::array::from_fn(|k| c[k].wrapping_sub(p[k]) as u64);
                let all: u64 = dl.iter().sum();
                for k in 0..4 {
                    tot[k] += dl[k];
                }
                if all == 0 {
                    continue;
                }
                let busy = all - dl[2];
                busy_pct[nb] = 100.0 * busy as f64 / all as f64;
                s.set_f(self.core_ids[i], 1, busy_pct[nb]);
                nb += 1;
                let g = if i < self.n_e { 0 } else { 1 };
                grp[g][0] += busy as f64;
                grp[g][1] += all as f64;
            }
            let all: u64 = tot.iter().sum();
            if all > 0 {
                let f = 100.0 / all as f64;
                s.set_f(self.id.cpu, 10, (all - tot[2]) as f64 * f);
                s.set_f(self.id.usr, 1, tot[0] as f64 * f);
                s.set_f(self.id.sys, 1, tot[1] as f64 * f);
                s.set_f(self.id.nice, 1, tot[3] as f64 * f);
                // ticks are 1/100 s
                self.shared.busy_us = (all - tot[2]) as f64 * 10000.0;
            }
            if let Some((mx, n)) = crate::collect::parse::core_summary(busy_pct[..nb].iter().copied()) {
                s.set_f(self.id.cmax, 10, mx);
                s.set(self.id.cbusy, n);
            }
            if self.n_e > 0 && grp[0][1] > 0.0 {
                s.set_f(self.id.cpu_e, 1, 100.0 * grp[0][0] / grp[0][1]);
            }
            if self.n_e > 0 && grp[1][1] > 0.0 {
                s.set_f(self.id.cpu_p, 1, 100.0 * grp[1][0] / grp[1][1]);
            }
        }
        self.prev[..count].copy_from_slice(&cur[..count]);
        self.prev_len = count;
    }

    fn sample_mem(&mut self, s: &mut Sample, dt: f64) {
        let mut vm = d::VmStats64::default();
        let mut cnt = (size_of::<d::VmStats64>() / size_of::<c_int>()) as c_uint;
        // SAFETY: vm is a host_vm_info64 buffer of `cnt` integers.
        if unsafe { d::host_statistics64(self.host, d::HOST_VM_INFO64, &mut vm as *mut _ as *mut c_void, &mut cnt) } == 0 {
            let pg = self.page;
            let app = (vm.internal_page_count as u64).saturating_sub(vm.purgeable_count as u64) * pg;
            let wired = vm.wire_count as u64 * pg;
            let compressed = vm.compressor_page_count as u64 * pg;
            let used = app + wired + compressed;
            let cache = (vm.external_page_count as u64 + vm.purgeable_count as u64) * pg;
            s.set(self.id.mtotal, (self.mem_total >> 20) as i64);
            s.set(self.id.mused, (used >> 20) as i64);
            s.set(self.id.mavail, (self.mem_total.saturating_sub(used) >> 20) as i64);
            s.set(self.id.mcache, (cache >> 20) as i64);
            s.set(self.id.mapp, (app >> 20) as i64);
            s.set(self.id.mwired, (wired >> 20) as i64);
            s.set(self.id.mcomp, (compressed >> 20) as i64);
            s.set(self.id.mfree, (((vm.free_count as u64 + vm.speculative_count as u64) * pg) >> 20) as i64);
            // what the compressor holds, uncompressed (host-telemetry's mcsrc)
            s.set(self.id.mcorig, ((vm.total_uncompressed_pages_in_compressor * pg) >> 20) as i64);
            if let Some(p) = self.prev_vm
                && dt > 0.0
            {
                let rate = |a: u64, b: u64| sig(a.saturating_sub(b) as f64 / dt, 2);
                s.set_f(self.id.swin, 1, rate(vm.swapins, p.swapins));
                s.set_f(self.id.swout, 1, rate(vm.swapouts, p.swapouts));
                s.set_f(self.id.majflt, 1, rate(vm.pageins, p.pageins));
                s.set_f(self.id.dcmp, 1, rate(vm.decompressions, p.decompressions));
            }
            self.prev_vm = Some(vm);
        }
        if let Some(l) = d::sysctl_int::<c_int>("kern.memorystatus_vm_pressure_level").and_then(pressure_level) {
            s.set(self.id.mpress, l);
        }
        if let Some(p) = d::sysctl_int::<c_int>("kern.memorystatus_level").and_then(pressure_pct) {
            s.set(self.id.mpress_pct, p);
        }
        if let Some(xs) = d::sysctl_int::<d::XswUsage>("vm.swapusage") {
            s.set(self.id.swtotal, (xs.total >> 20) as i64);
            s.set(self.id.swused, (xs.used >> 20) as i64);
        }
    }

    fn sample_net(&mut self, s: &mut Sample, dt: f64) {
        if self.nets.is_empty() {
            return;
        }
        // Query each tracked interface directly by index (mib[5] = index) so the
        // kernel returns ~160 bytes per interface instead of dumping every
        // virtual/utun/awdl/bridge interface on the system (~15-30 KB).
        let mut buf = [0u8; 2048];
        for n in self.nets.iter_mut().filter(|n| n.seen) {
            if let Some(e) = rt_entry_for(n.index, &mut buf) {
                if let Some((pi, po)) = n.prev
                    && dt > 0.0
                    && e.ibytes >= pi
                    && e.obytes >= po
                {
                    s.set_f(n.rx, 1, sig((e.ibytes - pi) as f64 / 1024.0 / dt, 2));
                    s.set_f(n.tx, 1, sig((e.obytes - po) as f64 / 1024.0 / dt, 2));
                }
                n.prev = Some((e.ibytes, e.obytes));
                s.set(n.rxt, (e.ibytes >> 20) as i64);
                s.set(n.txt, (e.obytes >> 20) as i64);
            }
        }
    }

    fn sample_disk(&mut self, s: &mut Sample, dt: f64) {
        for i in 0..self.disks.len() {
            let Some(cur) = self.disk_stats(self.disks[i].obj) else { continue };
            let dk = &mut self.disks[i];
            if let Some(p) = dk.prev
                && dt > 0.0
            {
                s.set_f(dk.r, 1, sig(cur[0].saturating_sub(p[0]) as f64 / 1024.0 / dt, 2));
                s.set_f(dk.w, 1, sig(cur[1].saturating_sub(p[1]) as f64 / 1024.0 / dt, 2));
                s.set_f(dk.u, 1, (cur[2].saturating_sub(p[2]) as f64 / 1e7 / dt).min(100.0));
            }
            dk.prev = Some(cur);
        }
    }

    fn sample_power(&mut self, now_ns: u64) {
        let Some(ior) = &mut self.ior else { return };
        let r = ior.r;
        // SAFETY: sub and chans came from a successful IOReportCreateSubscription; result is +1.
        let Some(cur) = Cf::new(unsafe { (r.create_samples)(ior.sub, ior.chans.ptr(), std::ptr::null()) }) else { return };
        let prev_ns = ior.prev_ns;
        ior.prev_ns = now_ns;
        let Some(prev) = ior.prev.replace(cur) else { return };
        let dt = (now_ns - prev_ns) as f64 / 1e9;
        if dt <= 0.0 {
            return;
        }
        let cur = ior.prev.as_ref().map_or(std::ptr::null(), Cf::ptr);
        // SAFETY: two sample dictionaries from the same subscription; result is +1.
        let Some(delta) = Cf::new(unsafe { (r.create_samples_delta)(prev.ptr(), cur, std::ptr::null()) }) else { return };
        let arr = d::dict_get(delta.ptr(), &self.k.channels);
        let (mut cpu_j, mut gpu_j, mut ane_j, mut dram_j, mut gpu0_j) = (0.0, 0.0, 0.0, 0.0, 0.0);
        let (mut gpu_busy, mut gpu_all) = (0.0, 0.0);
        let mut have_gpu_energy = false;
        for it in d::array_items(arr) {
            // SAFETY: it is a channel dictionary from the delta sample; Get rule.
            let (grp, name) = unsafe { (d::to_string((r.channel_get_group)(it)), d::to_string((r.channel_get_channel_name)(it))) };
            if grp == "Energy Model" {
                // skip the per-state "DTL" breakdowns quickly
                if name.contains("DTL") {
                    continue;
                }
                // SAFETY: it is a simple (integer) Energy Model channel.
                let (unit, v) = unsafe { (d::to_string((r.channel_get_unit_label)(it)), (r.simple_get_integer_value)(it, 0)) };
                let j = energy_j(v as f64, &unit);
                if name == "CPU Energy" {
                    cpu_j += j;
                } else if name == "GPU Energy" {
                    gpu_j += j;
                    have_gpu_energy = true;
                } else if name.starts_with("GPU") && !name.starts_with("GPU SRAM") {
                    gpu0_j += j;
                } else if name.starts_with("ANE") {
                    ane_j += j;
                } else if name.starts_with("DRAM") {
                    dram_j += j;
                }
            } else if grp == "GPU Stats" && name == "GPUPH" {
                // SAFETY: GPUPH is a state channel; indices stay below its count.
                unsafe {
                    for k in 0..(r.state_get_count)(it) {
                        let res = (r.state_get_residency)(it, k) as f64;
                        let st = d::to_string((r.state_get_name_for_index)(it, k));
                        gpu_all += res;
                        if st != "OFF" && st != "IDLE" && st != "DOWN" {
                            gpu_busy += res;
                        }
                    }
                }
            }
        }
        if !have_gpu_energy {
            gpu_j = gpu0_j;
        }
        let util = (gpu_all > 0.0).then(|| 100.0 * gpu_busy / gpu_all);
        self.power_last = [Some(cpu_j / dt), Some(gpu_j / dt), Some(ane_j / dt), Some(dram_j / dt), util];
    }

    /// SMC power keys (as macmon reads them): PSTR = whole-system power,
    /// PDBR (M1-M4) or PBwo (M5) = built-in display backlight. Both are
    /// instantaneous watts, read every sample.
    fn init_smc(&mut self) {
        let Some(sm) = d::Smc::open() else { return };
        self.smc_sys = sm.key_info(d::fourcc(b"PSTR"));
        for k in [b"PDBR", b"PBwo"] {
            if let Some(inf) = sm.key_info(d::fourcc(k)) {
                self.smc_disp_key = d::fourcc(k);
                self.smc_disp = Some(inf);
                break;
            }
        }
        // CPU temperature: on the M1 family the mean of the core sensors,
        // as iStat Menus shows it (TCMb runs a few degrees above); elsewhere
        // TCMb (the die mean), else a sample of the Tp*/Te* sensors.
        if crate::sensors::is_m1_family(&self.cpu_name) {
            for (k, _) in crate::sensors::M1_CORE_KEYS {
                if let Some(inf) = sm.key_info(d::fourcc(k)).filter(|&i| d::Smc::numeric_type(i)) {
                    self.smc_cpu_temp.push((d::fourcc(k), inf));
                }
            }
        }
        let tcmb = sm.key_info(d::fourcc(b"TCMb")).filter(|&i| d::Smc::numeric_type(i));
        if !self.smc_cpu_temp.is_empty() {
            // the M1 core sensors above
        } else if let Some(inf) = tcmb {
            self.smc_cpu_temp.push((d::fourcc(b"TCMb"), inf));
        } else {
            for k in [b"Tp01", b"Tp02", b"Tp05", b"Tp06", b"Tp09", b"Tp0A", b"Te00", b"Te01", b"Te02"] {
                if self.smc_cpu_temp.len() >= 6 {
                    break;
                }
                if let Some(inf) = sm.key_info(d::fourcc(k)).filter(|&i| d::Smc::numeric_type(i)) {
                    self.smc_cpu_temp.push((d::fourcc(k), inf));
                }
            }
        }
        for k in [b"Tg04", b"Tg05", b"Tg0C", b"Tg0D", b"Tg0f", b"Tg0j"] {
            if self.smc_gpu_temp.len() >= 4 {
                break;
            }
            if let Some(inf) = sm.key_info(d::fourcc(k)).filter(|&i| d::Smc::numeric_type(i)) {
                self.smc_gpu_temp.push((d::fourcc(k), inf));
            }
        }
        // kept open even without power keys: fans and the sensors panel use it
        self.smc = Some(sm);
    }

    /// Fans from the SMC: F<n>Ac (actual rpm), F<n>Mx (limit).
    fn init_fans(&mut self, reg: &mut Registry) {
        let Some(sm) = &self.smc else { return };
        let mut n = 0usize;
        if let Some(inf) = sm.key_info(d::fourcc(b"FNum")) {
            n = sm.read_value(d::fourcc(b"FNum"), inf).filter(|v| *v >= 0.0).map_or(0, |v| (v as usize).min(MAX_FANS));
        }
        for i in 0..n.min(MAX_FANS) {
            let key = fan_key(i, b"Ac");
            let Some(inf) = sm.key_info(key) else { continue };
            if !d::Smc::numeric_type(inf) {
                continue;
            }
            let k = self.fan_ids.len();
            self.fan_info.push(inf);
            self.fan_ids.push(reg.add(&format!("fan.{k}"), 1));
            let mk = fan_key(i, b"Mx");
            self.fan_max.push(sm.key_info(mk).and_then(|li| sm.read_value(mk, li)));
            self.fan_last.push(None);
        }
    }

    fn read_fans(&mut self) {
        let Some(sm) = &self.smc else { return };
        for k in 0..self.fan_ids.len() {
            let key = fan_key(k, b"Ac");
            self.fan_last[k] = sm.read_value(key, self.fan_info[k]).filter(|x| (0.0..30000.0).contains(x));
        }
    }

    /// Read battery %, AC status, battery watts, and adapter input watts in a
    /// single IOKit IPC on the 10 s slow tick instead of 6+ IPCs per sample.
    fn read_battery_slow(&mut self, reg: &mut Registry) {
        if self.batt == 0 {
            return;
        }
        let mut raw_dict: CFTypeRef = std::ptr::null();
        // SAFETY: self.batt is a live io_object_t; raw_dict is a valid out-pointer (+1 on success).
        let Some(dict) = (if unsafe { d::IORegistryEntryCreateCFProperties(self.batt, &mut raw_dict, std::ptr::null(), 0) } == 0 {
            Cf::new(raw_dict)
        } else {
            None
        }) else {
            return;
        };
        let bprop = |k: &Cf| d::dict_i64(dict.ptr(), k);
        self.batt_pct_last = match (bprop(&self.k.cur_cap), bprop(&self.k.max_cap)) {
            (Some(cur), Some(max)) if max > 0 => Some(100.0 * cur as f64 / max as f64),
            _ => None,
        };
        self.ac_last = bprop(&self.k.ext);
        // AvgTimeToFull while charging, AvgTimeToEmpty on battery; 65535
        // means "still calculating"
        let mins = if bprop(&self.bk.charging).unwrap_or(0) != 0 {
            bprop(&self.bk.to_full)
        } else if self.ac_last.unwrap_or(0) == 0 {
            bprop(&self.bk.to_empty)
        } else {
            None
        };
        self.batt_min_last = mins.filter(|&t| t > 0 && t < 65535).map(|t| t as f64);
        if self.batt_min_last.is_some() && self.batt_min_id.is_none() {
            self.batt_min_id = Some(reg.add("batt.min", 1));
        }
        self.batt_w_last = match (bprop(&self.bk.voltage), bprop(&self.bk.amperage)) {
            (Some(v), Some(a)) => Some(v as f64 * a as f64 / 1e6),
            _ => None,
        };
        if self.p_in_id.is_some() {
            let t = d::dict_get(dict.ptr(), &self.k.telemetry);
            self.p_in_last = if !t.is_null() && d::type_of(t) == d::CFDictionaryGetTypeID() {
                telemetry_watts(d::dict_i64(t, &self.k.power_in))
            } else {
                None
            };
        }
    }

    fn battery(&self, s: &Sample) -> Option<crate::sensors::Battery> {
        if self.batt == 0 {
            return None;
        }
        // Fetch all AppleSmartBattery properties in a single IOKit IPC instead of ~14 calls.
        let mut raw_dict: CFTypeRef = std::ptr::null();
        // SAFETY: self.batt is a live io_object_t; raw_dict is a valid out-pointer (+1 on success).
        let dict = if unsafe { d::IORegistryEntryCreateCFProperties(self.batt, &mut raw_dict, std::ptr::null(), 0) } == 0 {
            Cf::new(raw_dict)?
        } else {
            return None;
        };
        let bprop = |k: &Cf| d::dict_i64(dict.ptr(), k);
        let mut b = crate::sensors::Battery::default();
        if let (Some(cur), Some(max)) = (bprop(&self.k.cur_cap), bprop(&self.k.max_cap))
            && max > 0
        {
            b.pct = Some(100.0 * cur as f64 / max as f64);
        }
        let f = |v: Option<i64>| v.map(|y| y as f64);
        b.cycles = f(bprop(&self.bk.cycles));
        b.design_cycles = f(bprop(&self.bk.design_cycles));
        b.volts = bprop(&self.bk.voltage).map(|v| v as f64 / 1000.0);
        b.amps = bprop(&self.bk.amperage).map(|a| a as f64 / 1000.0);
        if let (Some(v), Some(a)) = (b.volts, b.amps) {
            b.watts = Some(v * a);
        }
        let ext = bprop(&self.k.ext).unwrap_or(0) != 0;
        let charging = bprop(&self.bk.charging).unwrap_or(0) != 0;
        let full = bprop(&self.bk.full).unwrap_or(0) != 0;
        b.state = if charging {
            "charging"
        } else if full {
            "full"
        } else if ext {
            "on AC, not charging"
        } else {
            "discharging"
        };
        let mins = if charging {
            bprop(&self.bk.to_full)
        } else if !ext {
            bprop(&self.bk.to_empty)
        } else {
            None
        };
        if let Some(t) = mins
            && t > 0
            && t < 65535
        {
            b.minutes = Some(t as f64);
        }
        let dd = d::dict_get(dict.ptr(), &self.bk.data);
        if !dd.is_null() && d::type_of(dd) == d::CFDictionaryGetTypeID() {
            let design = d::dict_i64(dd, &self.bk.design_cap);
            let raw = d::dict_i64(dd, &self.bk.raw_max).or_else(|| d::dict_i64(dd, &self.bk.nominal));
            b.design_mah = f(design);
            b.full_mah = f(raw);
            if let (Some(de), Some(r)) = (design, raw)
                && de > 0
            {
                b.health = Some(100.0 * r as f64 / de as f64);
            }
        }
        if ext {
            let ad = d::dict_get(dict.ptr(), &self.bk.adapter);
            if !ad.is_null() && d::type_of(ad) == d::CFDictionaryGetTypeID() {
                b.adapter_w = f(d::dict_i64(ad, &self.bk.watts));
            }
        }
        // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        if let Some(t) = bprop(&self.bk.temp) {
            b.temp = Some(t as f64 / 100.0);
        } else if s.get(self.id.t[3]) != crate::series::MISSING {
            b.temp = Some(s.get(self.id.t[3]) as f64);
        }
        Some(b)
    }

    /// Every SMC temperature, power, voltage and current key, once (about
    /// 0.4 s on an M1 Pro: 2000+ keys, one call each).
    fn enumerate_smc(&mut self) {
        self.smc_enumerated = true;
        let m1 = crate::sensors::is_m1_family(&self.cpu_name);
        let Some(sm) = &self.smc else { return };
        let n = sm.key_count();
        for i in 0..n.min(8192) {
            let Some(key) = sm.key_at(i) else { continue };
            let kb = key.to_be_bytes();
            let Some((group, what)) = crate::sensors::smc_group_on(&kb, m1) else { continue };
            let Some(inf) = sm.key_info(key) else { continue };
            if !d::Smc::numeric_type(inf) {
                continue;
            }
            let Some(v) = sm.read_value(key, inf) else { continue };
            if !smc_plausible(kb[0], v) {
                continue;
            }
            let ks = String::from_utf8_lossy(&kb);
            let label = if what.is_empty() { ks.into_owned() } else { format!("{what} {ks}") };
            let unit = match kb[0] {
                b'T' => "C",
                b'P' => "W",
                b'V' => "V",
                _ => "A",
            };
            self.smc_list.push(SmcKey { key, info: inf, group, label, unit, kind: kb[0], value: Some(v), rail: kb[0] != b'T' });
        }
        self.smc_temps_ns = mono_ns();
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`). SMC
    /// reads cost about 90 us each and there are hundreds of keys, so each
    /// refresh (at most every 4 s, however many clients ask) re-reads a
    /// slice of them in turn: 40 temperatures and 8 rails, about 4 ms.
    pub fn sensor_list(&mut self, _reg: &Registry, s: &Sample, out: &mut String) {
        use crate::sensors::write_row;
        if !self.smc_enumerated {
            self.enumerate_smc();
        }
        let now = mono_ns();
        if now.saturating_sub(self.smc_temps_ns) >= 4 * SEC {
            self.smc_temps_ns = now;
            if let Some(sm) = &self.smc {
                let n = self.smc_list.len();
                // temperatures from one cursor, rails from the other
                let (mut temps, mut i) = (0, 0);
                while i < n && temps < 40 {
                    i += 1;
                    self.smc_tcur = (self.smc_tcur + 1) % n;
                    let k = &mut self.smc_list[self.smc_tcur];
                    if k.rail {
                        continue;
                    }
                    k.value = sm.read_value(k.key, k.info);
                    temps += 1;
                }
                let (mut rails, mut i) = (0, 0);
                while i < n && rails < 8 {
                    i += 1;
                    self.smc_rcur = (self.smc_rcur + 1) % n;
                    let k = &mut self.smc_list[self.smc_rcur];
                    if !k.rail {
                        continue;
                    }
                    k.value = sm.read_value(k.key, k.info);
                    rails += 1;
                }
            }
        }
        for k in &self.smc_list {
            let v = k.value.filter(|x| smc_plausible(k.kind, *x));
            write_row(out, k.group, &k.label, k.unit, v, None);
        }
        for k in 0..self.fan_ids.len() {
            write_row(out, "fans", &format!("Fan {}", k + 1), "rpm", self.fan_last[k], self.fan_max[k]);
        }
        if let Some(b) = self.battery(s) {
            b.write(out);
        }
    }

    /// SMC system and display power; true when p.sys came from PSTR.
    fn sample_smc(&self, s: &mut Sample) -> bool {
        let Some(sm) = &self.smc else { return false };
        let mut sys = false;
        if let Some(inf) = self.smc_sys
            && let Some(w) = sm.read_float(d::fourcc(b"PSTR"), inf)
            && w > 0.0
        {
            s.set_f(self.id.p_sys, 10, w as f64);
            sys = true;
        }
        if let Some(inf) = self.smc_disp
            && let Some(w) = sm.read_float(self.smc_disp_key, inf)
            && w >= 0.0
        {
            s.set_f(self.id.p_disp, 10, w as f64);
        }
        sys
    }

    /// Unified memory the GPU has in use / has allocated (bytes -> MiB).
    fn sample_gpu_mem(&self, s: &mut Sample) {
        if self.agx == 0 {
            return;
        }
        let Some(ps) = d::io_property(self.agx, &self.k_perf) else { return };
        let (Some(used), Some(alloc)) = (d::dict_i64(ps.ptr(), &self.k_gin), d::dict_i64(ps.ptr(), &self.k_galloc)) else {
            return;
        };
        if used < 0 || alloc <= 0 {
            return;
        }
        s.set(self.id.gmem, used >> 20);
        s.set(self.id.gmemt, alloc >> 20);
    }

    fn sample_battery(&self, s: &mut Sample, sys_from_smc: bool) {
        if self.batt == 0 || sys_from_smc {
            return;
        }
        if let Some(t) = d::io_property(self.batt, &self.k.telemetry)
            && let Some(mw) = d::dict_i64(t.ptr(), &self.k.sys_load)
            && mw > 0
        {
            s.set_f(self.id.p_sys, 10, mw as f64 / 1000.0);
        }
    }

    fn read_wifi_slow(&mut self, reg: &mut Registry) {
        let Some(w) = self.helper.wifi() else {
            self.wifi_last = [None; 3];
            return;
        };
        if w.rssi.is_some() || w.noise.is_some() || w.tx_rate.is_some() {
            if self.wifi_ids.is_none() {
                self.wifi_ids = Some([reg.add("wifi.rssi", 1), reg.add("wifi.noise", 1), reg.add("wifi.rate", 10)]);
            }
            self.wifi_last = [w.rssi.map(f64::from), w.noise.map(f64::from), w.tx_rate];
        } else {
            self.wifi_last = [None; 3];
        }
    }

    fn read_temps(&mut self) {
        if let Some(t) = &self.temps {
            let mut sum = [0f64; 4];
            let mut max = [-1000f64; 4];
            let mut cnt = [0u32; 4];
            for &(svc, kind) in &t.list {
                // SAFETY: svc is a service client kept alive by t._services; result is +1.
                let Some(ev) = Cf::new(unsafe { (t.h.service_copy_event)(svc, 15, 0, 0) }) else { continue };
                // SAFETY: ev is a temperature event (type 15); field 15 << 16 is its level.
                let v = unsafe { (t.h.event_get_float_value)(ev.ptr(), 15 << 16) };
                if !plausible_temp(v) {
                    continue;
                }
                let k = kind as usize;
                sum[k] += v;
                cnt[k] += 1;
                max[k] = max[k].max(v);
            }
            for k in 0..4 {
                // CPU: hottest die sensor on MTR hosts; others: average
                self.temp_last[k] = match cnt[k] {
                    0 => None,
                    _ if k == 0 => Some(max[k]),
                    c => Some(sum[k] / c as f64),
                };
            }
        }
        // On M1/M1 Pro, IOHID only exposes PMIC `PMU tdie*`/`PMU TP*g` (~53 C);
        // prefer real AppleSMC CPU/GPU die keys whenever IOHID lacks MTR sensors.
        if let Some(sm) = &self.smc {
            let smc_avg = |keys: &[(u32, [u32; 2])]| -> Option<f64> {
                let (mut sum, mut n) = (0.0, 0u32);
                for &(k, inf) in keys {
                    if let Some(v) = sm.read_value(k, inf).filter(|&x| plausible_temp(x)) {
                        sum += v;
                        n += 1;
                    }
                }
                (n > 0).then(|| sum / n as f64)
            };
            if !self.hid_has_mtr[0]
                && !self.smc_cpu_temp.is_empty()
                && let Some(v) = smc_avg(&self.smc_cpu_temp)
            {
                self.temp_last[0] = Some(v);
            }
            if !self.hid_has_mtr[1]
                && !self.smc_gpu_temp.is_empty()
                && let Some(v) = smc_avg(&self.smc_gpu_temp)
            {
                self.temp_last[1] = Some(v);
            }
        }
    }

    fn scan_procs(&mut self, s: &mut Sample) {
        // sized from the kernel's count: a fixed 8192-entry buffer cut the
        // list (and the counts) on hosts with more processes
        let mut buf = std::mem::take(&mut self.pids);
        let pids = d::list_all_pids(&mut buf);
        let n = pids.len();
        if n == 0 {
            self.pids = buf;
            return;
        }
        let mut ag = [0i64; 3];
        for &pid in pids {
            let mut nb = [0u8; 64];
            // SAFETY: nb is writable for its length.
            let k = unsafe { d::proc_name(pid, nb.as_mut_ptr() as *mut c_void, nb.len() as u32) };
            if k <= 0 {
                continue;
            }
            if let Ok(name) = std::str::from_utf8(&nb[..k as usize])
                && let Some(a) = agent_kind(name)
            {
                ag[a] += 1;
            }
        }
        self.pids = buf;
        s.set(self.id.procs, n as i64);
        for (&id, &c) in self.id.ag.iter().zip(&ag) {
            s.set(id, c);
        }
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    pub fn info(&self, out: &mut String) {
        use std::fmt::Write as _;
        out.push_str("os=macos\n");
        self.fs.info(out);
        let _ = write!(out, "cpu={}\ncores={}\n", self.cpu_name, self.ncores);
        if self.n_e > 0 {
            let _ = writeln!(out, "cores.e={}", self.n_e);
        }
        if let Some(bt) = d::sysctl_int::<libc::timeval>("kern.boottime")
            && bt.tv_sec > 0
        {
            let _ = writeln!(out, "boot={}", bt.tv_sec);
        }
        if self.ior.is_some() {
            let _ = writeln!(out, "gpu.m0={} GPU", self.cpu_name);
        }
        for n in &self.nets {
            let _ = writeln!(out, "if.{}={}", n.name, n.kind);
            if let Some(a) = crate::sys::ipv4_of(&n.name) {
                let _ = writeln!(out, "addr.{}={a}", n.name);
            }
        }
        if self.ior.is_none() {
            out.push_str("note.power=IOReport unavailable\n");
        }
        for k in 0..self.fan_ids.len() {
            let _ = writeln!(out, "fan.{k}=Fan {}", k + 1);
            if let Some(x) = self.fan_max[k] {
                let _ = writeln!(out, "fan.{k}.max={:.0}", crate::sys::zf(x));
            }
        }
        if self.smc.is_some() || self.batt != 0 {
            out.push_str("sensors=1\n");
        }
        if self.helper.is_active() || crate::macos_helper::probe_default() {
            out.push_str("helper=1\n");
        }
    }

    pub fn set_profile(&mut self, on: bool) {
        self.profiling = on;
        self.prof_ns = [0; 10];
    }

    pub fn profile(&self) -> Vec<(&'static str, u64)> {
        PROF_NAMES.iter().copied().zip(self.prof_ns).collect()
    }
}

/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical;
/// anything else is not a level (0 before the kernel has set one).
fn pressure_level(v: c_int) -> Option<i64> {
    matches!(v, 1 | 2 | 4).then_some(v as i64)
}

/// `kern.memorystatus_level` is the 0–100 system-wide memory free percentage;
/// Activity Monitor and iStat Menus graph `100 - level` as memory pressure %.
fn pressure_pct(free_level: c_int) -> Option<i64> {
    (0..=100).contains(&free_level).then_some((100 - free_level) as i64)
}

/// A PowerTelemetryData milliwatt field as watts (negative = not a reading).
fn telemetry_watts(mw: Option<i64>) -> Option<f64> {
    mw.filter(|&v| v >= 0).map(|v| v as f64 / 1000.0)
}

fn want_channel(name: &str) -> bool {
    !name.contains("DTL")
        && (name == "CPU Energy" || name == "GPU Energy" || name == "GPUPH" || name.starts_with("ANE") || name.starts_with("DRAM") || name == "GPU0")
}

fn energy_j(v: f64, unit: &str) -> f64 {
    match unit {
        "uJ" => v / 1e6,
        "nJ" => v / 1e9,
        _ => v / 1e3, // mJ and unlabelled
    }
}

/// Sensor product name -> kind, for Apple Silicon generations seen so far:
/// M1/M1 Pro "PMU tdie*" (CPU die) and "PMU TP*g" (GPU); M2+ "pACC/eACC MTR
/// Temp Sensor*" and "GPU MTR Temp Sensor*"; "NAND CH0 temp"; "gas gauge battery".
pub fn classify_temp(name: &str) -> Option<TempKind> {
    if name.starts_with("PMU tdie") || name.contains("ACC MTR Temp") {
        Some(TempKind::Cpu)
    } else if name.starts_with("GPU MTR Temp") || (name.starts_with("PMU TP") && name.len() > 6 && name.ends_with('g')) {
        Some(TempKind::Gpu)
    } else if name.starts_with("NAND") {
        Some(TempKind::Ssd)
    } else if name == "gas gauge battery" {
        Some(TempKind::Batt)
    } else {
        None
    }
}

/// Name of the Tailscale interface: a utun with an IPv4 address in 100.64.0.0/10.
fn tailscale_if() -> Option<String> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: ifap is a valid out-pointer.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
        return None;
    }
    let mut found = None;
    let mut it = ifap;
    while !it.is_null() {
        // SAFETY: it is a node of the list getifaddrs returned (freed below).
        let ifa = unsafe { &*it };
        it = ifa.ifa_next;
        if ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: ifa_addr is non-null and its family says whether it is a sockaddr_in.
        let a = unsafe {
            if (*ifa.ifa_addr).sa_family as c_int != libc::AF_INET {
                continue;
            }
            (*(ifa.ifa_addr as *const libc::sockaddr_in)).sin_addr.s_addr.to_ne_bytes()
        };
        // SAFETY: ifa_name is a NUL-terminated C string.
        let nm = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_string_lossy();
        if nm.starts_with("utun") && a[0] == 100 && (a[1] & 0xc0) == 64 {
            found = Some(nm.into_owned());
        }
    }
    // SAFETY: ifap came from getifaddrs and is not used afterwards.
    unsafe { libc::freeifaddrs(ifap) };
    found
}

fn index_name(index: u32) -> Option<String> {
    let mut nb = [0 as c_char; libc::IF_NAMESIZE];
    // SAFETY: nb holds IF_NAMESIZE bytes as if_indextoname requires.
    let p = unsafe { libc::if_indextoname(index, nb.as_mut_ptr()) };
    if p.is_null() {
        return None;
    }
    // SAFETY: on success nb holds a NUL-terminated name.
    Some(unsafe { CStr::from_ptr(nb.as_ptr()) }.to_string_lossy().into_owned())
}

#[derive(Clone, Copy)]
struct RtEntry {
    index: u32,
    flags: u32,
    ibytes: u64,
    obytes: u64,
}

/// Walk sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages without allocating.
fn for_each_rt_entry(buf: &mut [u8], mut f: impl FnMut(RtEntry)) {
    let mut mib: [c_int; 6] = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
    let mut len = buf.len();
    // SAFETY: buf is writable for len bytes.
    let r = unsafe { libc::sysctl(mib.as_mut_ptr(), mib.len() as c_uint, buf.as_mut_ptr() as *mut c_void, &mut len, std::ptr::null_mut(), 0) };
    if r != 0 {
        return;
    }
    parse_rt_into(&buf[..len.min(buf.len())], &mut f);
}

/// Fetch one interface's RTM_IFINFO2 entry by interface index.
fn rt_entry_for(index: u32, buf: &mut [u8]) -> Option<RtEntry> {
    let mut mib: [c_int; 6] = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, index as c_int];
    let mut len = buf.len();
    // SAFETY: buf is writable for len bytes.
    let r = unsafe { libc::sysctl(mib.as_mut_ptr(), mib.len() as c_uint, buf.as_mut_ptr() as *mut c_void, &mut len, std::ptr::null_mut(), 0) };
    if r != 0 {
        return None;
    }
    let mut found = None;
    parse_rt_into(&buf[..len.min(buf.len())], &mut |e| {
        if e.index == index {
            found = Some(e);
        }
    });
    found
}

fn parse_rt_into(buf: &[u8], f: &mut impl FnMut(RtEntry)) {
    let mut pos = 0;
    while pos + 4 <= buf.len() {
        let msg = &buf[pos..];
        let mlen = u16::from_le_bytes([msg[0], msg[1]]) as usize;
        if mlen < 4 || mlen > msg.len() {
            break;
        }
        pos += mlen;
        if msg[3] != libc::RTM_IFINFO2 as u8 || mlen < 32 + 80 {
            continue;
        }
        let flags = u32::from_le_bytes([msg[8], msg[9], msg[10], msg[11]]);
        let index = u16::from_le_bytes([msg[12], msg[13]]) as u32;
        let ibytes = u64::from_le_bytes(msg[96..104].try_into().unwrap());
        let obytes = u64::from_le_bytes(msg[104..112].try_into().unwrap());
        f(RtEntry { flags, index, ibytes, obytes });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_temp_names() {
        assert_eq!(classify_temp("PMU tdie3"), Some(TempKind::Cpu));
        assert_eq!(classify_temp("PMU TP2g"), Some(TempKind::Gpu));
        assert_eq!(classify_temp("PMU TP2s"), None);
        assert_eq!(classify_temp("pACC MTR Temp Sensor4"), Some(TempKind::Cpu));
        assert_eq!(classify_temp("GPU MTR Temp Sensor1"), Some(TempKind::Gpu));
        assert_eq!(classify_temp("NAND CH0 temp"), Some(TempKind::Ssd));
        assert_eq!(classify_temp("gas gauge battery"), Some(TempKind::Batt));
    }

    #[test]
    fn sig_and_energy() {
        assert_eq!(sig(0.0, 2), 0.0);
        assert_eq!(sig(f64::NAN, 2), 0.0);
        assert_eq!(sig(7.4, 2), 7.0);
        assert_eq!(sig(1234.0, 2), 1200.0);
        assert_eq!(energy_j(5000.0, "mJ"), 5.0);
        assert_eq!(energy_j(5e6, "uJ"), 5.0);
        assert!(want_channel("ANE0") && !want_channel("GPU SRAM") && !want_channel("CPU Energy DTL"));
    }

    fn collect_two() -> (Registry, Sample, Mac) {
        let mut reg = Registry::new();
        let mut m = Mac::new(&mut reg).expect("collector");
        let mut s = Sample::new();
        s.reset(reg.count(), 0);
        m.sample(&mut reg, &mut s);
        std::thread::sleep(std::time::Duration::from_millis(2100));
        s.reset(reg.count(), 0);
        m.sample(&mut reg, &mut s);
        (reg, s, m)
    }

    #[test]
    fn samples_twice() {
        let (reg, s, m) = collect_two();
        let get = |n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::series::MISSING);
        let cpu = get("cpu").expect("cpu");
        assert!((0..=1000).contains(&cpu), "cpu {cpu}");
        assert!(get("mem.total").expect("mem.total") > 0);
        assert!(get("c.0").is_some());
        assert!(m.shared.dt_s > 2.0);
        let mut info = String::new();
        m.info(&mut info);
        assert!(info.starts_with("os=macos\nfs.root=/\n"), "{info}");
        assert!(info.contains("\ncpu=") && info.contains("\nboot="), "{info}");
        assert!(get("fs.root.size").is_some() && get("mem.app").is_some());
        // registration order matches bedside
        let names: Vec<&str> = (0..reg.count() as u32).map(|i| reg.get(i).name.as_str()).collect();
        assert_eq!(&names[..10], ["cpu", "cpu.usr", "cpu.sys", "cpu.nice", "cpu.e", "cpu.p", "load1", "load5", "load15", "mem.total"]);
        assert_eq!(&names[13..17], ["mem.app", "mem.wired", "mem.comp", "mem.free"]);
        assert_eq!(names[42], "c.0");
        assert!(get("cpu.max").is_some_and(|v| (0..=1000).contains(&v)));
        assert!(get("cpu.nbusy").is_some());
        assert!(matches!(get("mem.press"), Some(1 | 2 | 4)));
        assert!(get("mem.press.pct").is_some_and(|v| (0..=100).contains(&v)));
        assert!(get("mem.dcmp").is_some() && get("mem.comp.orig").is_some());
    }

    #[test]
    fn pressure_level_and_telemetry_watts() {
        assert_eq!(pressure_level(1), Some(1));
        assert_eq!(pressure_level(2), Some(2));
        assert_eq!(pressure_level(4), Some(4));
        assert_eq!(pressure_level(0), None);
        assert_eq!(pressure_level(3), None);
        assert_eq!(pressure_pct(100), Some(0));
        assert_eq!(pressure_pct(75), Some(25));
        assert_eq!(pressure_pct(0), Some(100));
        assert_eq!(pressure_pct(-1), None);
        assert_eq!(pressure_pct(101), None);
        assert_eq!(telemetry_watts(Some(61_234)), Some(61.234));
        assert_eq!(telemetry_watts(Some(0)), Some(0.0), "on battery");
        assert_eq!(telemetry_watts(Some(-1)), None);
        assert_eq!(telemetry_watts(None), None);
    }

    /// Throwaway comparison against `vitals-zig bench-sample`:
    /// `cargo test --release dump_sample -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_sample() {
        let (reg, s, mut m) = collect_two();
        for i in 0..reg.count() as u32 {
            let sr = reg.get(i);
            let v = s.get(i);
            if v != crate::series::MISSING {
                println!("{:<16} {}", sr.name, v as f64 / sr.scale as f64);
            }
        }
        let mut info = String::new();
        m.info(&mut info);
        print!("{info}");
        // per-sample CPU cost (thread time), ~20 samples 100 ms apart
        let mut reg2 = reg;
        let mut s2 = Sample::new();
        m.set_profile(true);
        let n = 20;
        let t0 = thread_cpu_ns();
        for _ in 0..n {
            std::thread::sleep(std::time::Duration::from_millis(100));
            s2.reset(reg2.count(), 0);
            m.sample(&mut reg2, &mut s2);
        }
        let per = (thread_cpu_ns() - t0) as f64 / n as f64 / 1e3;
        println!("per-sample cpu: {per:.1} us (n={n})");
        for name in ["p.cpu", "p.gpu", "p.ane", "p.dram", "m0.u", "procs", "ag.claude"] {
            if let Some(id) = reg2.find(name) {
                println!("  last {name} = {}", s2.get(id) as f64 / reg2.get(id).scale as f64);
            }
        }
        for (name, ns) in m.profile() {
            println!("  {name:<9} {:.1} us", ns as f64 / n as f64 / 1e3);
        }
    }
}

//! Windows collector, from the Win32 and Native APIs (no WMI, no PDH, no
//! administrator rights).
use super::parse::core_summary;
use super::{Prof, Shared, agent_kind, clean_cpu_name, kib_per_s};
use crate::collect::fs::Fs;
use crate::series::{Registry, Sample};
use crate::sys;
use crate::win::Handle;
use crate::win::ffi::*;
use std::io;

const MAX_CORES: usize = 1024;
const MAX_DISKS: usize = 16;
const MAX_NETS: usize = 16;
const RESCAN_NS: u64 = 60_000_000_000;
const MEDIUM_NS: u64 = 5_000_000_000;
const LOAD_NS: u64 = 5_000_000_000;
const PHASES: [&str; 5] = ["cpu", "procs", "mem", "disk+net", "other"];
const PAGE_FILE_INFORMATION: u32 = 18;

#[derive(Default)]
struct Ids {
    cpu: u32,
    usr: u32,
    sys: u32,
    load1: u32,
    load5: u32,
    load15: u32,
    run: u32,
    mtotal: u32,
    mavail: u32,
    mused: u32,
    mcache: u32,
    mfree: u32,
    mwired: u32,
    mapp: u32,
    swused: u32,
    swtotal: u32,
    procs: u32,
    ag: [u32; 3],
    cmax: u32,
    cbusy: u32,
    mhz: u32,
}

struct Disk {
    name: String,
    h: Handle,
    ids: [u32; 3],
    prev: Option<[u64; 4]>,
}

struct Net {
    luid: u64,
    index: u32,
    name: String,
    kind: &'static str,
    ids: [u32; 4],
    prev: Option<[u64; 2]>,
    seen: bool,
}

pub struct Win {
    pub shared: Shared,
    id: Ids,
    core_ids: Vec<u32>,
    prev: Vec<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>,
    cur: Vec<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>,
    ncores: usize,
    prev_ns: u64,
    disks: Vec<Disk>,
    nets: Vec<Net>,
    last_scan: u64,
    last_medium: Option<u64>,
    mhz_last: Option<f64>,
    fs: Fs,
    cpu_name: String,
    boot: i64,
    load: Option<[f64; 3]>,
    last_load: Option<u64>,
    proc_buf: Vec<u64>,
    pf_buf: Vec<u64>,
    batt_ids: Option<[u32; 3]>,
    busy: Vec<f64>,
    prof: Prof<5>,
}

fn net_name(alias: &str) -> String {
    let mut out = String::new();
    for c in alias.chars() {
        match c {
            'A'..='Z' => out.push(c.to_ascii_lowercase()),
            'a'..='z' | '0'..='9' | '_' | '-' => out.push(c),
            _ if !out.ends_with('-') => out.push('-'),
            _ => {}
        }
    }
    let t = out.trim_matches('-');
    if t.is_empty() { "if".into() } else { sys::str_prefix(t, 32).to_string() }
}

fn damp(load: &mut [f64; 3], n: f64, dt: f64) {
    for (l, period) in load.iter_mut().zip([60.0, 300.0, 900.0]) {
        let e = (-dt / period).exp();
        *l = *l * e + n * (1.0 - e);
    }
}

impl Win {
    pub fn new(reg: &mut Registry) -> io::Result<Win> {
        let mut w = Win {
            shared: Shared::default(),
            id: Ids::default(),
            core_ids: Vec::new(),
            prev: Vec::new(),
            cur: Vec::new(),
            ncores: 0,
            prev_ns: 0,
            disks: Vec::new(),
            nets: Vec::new(),
            last_scan: 0,
            last_medium: None,
            mhz_last: None,
            fs: Fs::default(),
            cpu_name: String::new(),
            // SAFETY: no arguments.
            boot: sys::now() - (unsafe { GetTickCount64() } / 1000) as i64,
            load: None,
            last_load: None,
            proc_buf: Vec::new(),
            pf_buf: Vec::new(),
            batt_ids: None,
            busy: Vec::new(),
            prof: Prof::new(PHASES, sys::mono_ns),
        };
        let r = reg;
        let id = &mut w.id;
        id.cpu = r.add("cpu", 10);
        id.usr = r.add("cpu.usr", 1);
        id.sys = r.add("cpu.sys", 1);
        id.load1 = r.add("load1", 100);
        id.load5 = r.add("load5", 100);
        id.load15 = r.add("load15", 100);
        id.run = r.add("procs.run", 1);
        id.mtotal = r.add("mem.total", 1);
        id.mavail = r.add("mem.avail", 1);
        id.mused = r.add("mem.used", 1);
        id.mcache = r.add("mem.cache", 1);
        id.mfree = r.add("mem.free", 1);
        id.mwired = r.add("mem.wired", 1);
        id.mapp = r.add("mem.app", 1);
        id.swused = r.add("swap.used", 1);
        id.swtotal = r.add("swap.total", 1);
        id.procs = r.add("procs", 1);
        id.ag = [r.add("ag.claude", 1), r.add("ag.codex", 1), r.add("ag.node", 1)];
        id.cmax = r.add("cpu.max", 10);
        id.cbusy = r.add("cpu.nbusy", 1);
        id.mhz = r.add("cpu.mhz", 1);
        let raw = crate::win::reg_string(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0", "ProcessorNameString").unwrap_or_default();
        w.cpu_name = if raw.is_empty() { "CPU".into() } else { clean_cpu_name(&raw) };
        let mut ps = SYSTEM_POWER_STATUS::default();
        // SAFETY: valid out-pointer.
        if unsafe { GetSystemPowerStatus(&mut ps) } != 0 && ps.BatteryFlag != 128 && ps.BatteryFlag != 255 {
            w.batt_ids = Some([r.add("batt", 1), r.add("ac", 1), r.add("batt.min", 1)]);
        }
        w.rescan(r);
        w.last_scan = sys::mono_ns();
        Ok(w)
    }

    fn rescan(&mut self, reg: &mut Registry) {
        self.scan_disks(reg);
    }

    fn scan_disks(&mut self, reg: &mut Registry) {
        for n in 0..MAX_DISKS {
            let name = format!("disk{n}");
            if self.disks.iter().any(|d| d.name == name) {
                continue;
            }
            let path = crate::win::wide(format!(r"\\.\PhysicalDrive{n}"));
            // SAFETY: path is NUL-terminated; no security attributes or template.
            let h = unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
            if h == INVALID_HANDLE_VALUE {
                continue;
            }
            let h = Handle(h);
            if disk_perf(h.0).is_none() {
                continue;
            }
            let ids = super::disk_ids(reg, &name);
            self.disks.push(Disk { name, h, ids, prev: None });
        }
    }

    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        let now_ns = sys::mono_ns();
        let mut pt = self.prof.start();
        let rescan = now_ns - self.last_scan >= RESCAN_NS;
        if rescan {
            self.rescan(reg);
            self.last_scan = now_ns;
        }
        let dt = if self.prev_ns != 0 { (now_ns - self.prev_ns) as f64 / 1e9 } else { 0.0 };
        self.shared.dt_s = dt;
        self.sample_cpu(reg, s);
        self.prof.mark(0, &mut pt);
        if self.last_load.is_none_or(|t| now_ns - t >= LOAD_NS) {
            let ldt = self.last_load.map_or(0.0, |t| (now_ns - t) as f64 / 1e9);
            self.last_load = Some(now_ns);
            self.sample_procs(s, ldt);
        }
        if let Some(l) = self.load {
            s.set_f(self.id.load1, 100, l[0]);
            s.set_f(self.id.load5, 100, l[1]);
            s.set_f(self.id.load15, 100, l[2]);
        }
        self.prof.mark(1, &mut pt);
        self.sample_mem(s);
        self.prof.mark(2, &mut pt);
        self.sample_disks(s, dt);
        self.sample_nets(reg, s, dt, rescan || self.prev_ns == 0);
        self.prof.mark(3, &mut pt);
        if self.last_medium.is_none_or(|t| now_ns - t >= MEDIUM_NS) {
            self.last_medium = Some(now_ns);
            self.mhz_last = cpu_mhz(self.ncores.max(1));
        }
        if let Some(v) = self.mhz_last {
            s.set_f(self.id.mhz, 1, v);
        }
        self.sample_battery(s);
        self.fs.sample(reg, s, now_ns);
        self.prof.mark(4, &mut pt);
        self.prev_ns = now_ns;
    }

    fn sample_cpu(&mut self, reg: &mut Registry, s: &mut Sample) {
        self.shared.busy_us = 0.0;
        // SAFETY: no memory arguments.
        let n = (unsafe { GetActiveProcessorCount(0xFFFF) } as usize).clamp(1, MAX_CORES);
        self.cur.resize(n, Default::default());
        let sz = std::mem::size_of::<SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION>();
        let mut ret = 0u32;
        // SAFETY: cur holds n entries of sz bytes.
        let st = unsafe { NtQuerySystemInformation(SystemProcessorPerformanceInformation, self.cur.as_mut_ptr().cast(), (n * sz) as u32, &mut ret) };
        if st != 0 {
            return;
        }
        let n = (ret as usize / sz).min(n);
        for i in self.core_ids.len()..n {
            self.core_ids.push(reg.add(&format!("c.{i}"), 1));
        }
        if self.prev.len() == n {
            let (mut tot, mut idle, mut user) = (0u64, 0u64, 0u64);
            let busy = &mut self.busy;
            busy.clear();
            for (i, (c, p)) in self.cur[..n].iter().zip(&self.prev).enumerate() {
                let di = c.IdleTime.wrapping_sub(p.IdleTime).max(0) as u64;
                let dk = c.KernelTime.wrapping_sub(p.KernelTime).max(0) as u64;
                let du = c.UserTime.wrapping_sub(p.UserTime).max(0) as u64;
                let t = dk + du;
                tot += t;
                idle += di.min(t);
                user += du;
                if t > 0 {
                    let b = 100.0 * (t - di.min(t)) as f64 / t as f64;
                    s.set_f(self.core_ids[i], 1, b);
                    busy.push(b);
                }
            }
            if tot > 0 {
                let b = (tot - idle) as f64;
                s.set_f(self.id.cpu, 10, 100.0 * b / tot as f64);
                s.set_f(self.id.usr, 1, 100.0 * user as f64 / tot as f64);
                s.set_f(self.id.sys, 1, 100.0 * (b - user as f64).max(0.0) / tot as f64);
                self.shared.busy_us = b / 10.0;
            }
            if let Some((mx, nb)) = core_summary(busy.iter().copied()) {
                s.set_f(self.id.cmax, 10, mx);
                s.set(self.id.cbusy, nb);
            }
        }
        self.ncores = n;
        self.prev.clear();
        self.prev.extend_from_slice(&self.cur[..n]);
    }

    fn sample_procs(&mut self, s: &mut Sample, dt: f64) {
        let (mut n, mut run) = (0i64, 0u32);
        let mut ag = [0i64; 3];
        let mut buf = std::mem::take(&mut self.proc_buf);
        let ok = crate::win::procs::scan(&mut buf, |p| {
            n += 1;
            run += p.runnable;
            let mut lower = p.name;
            lower.make_ascii_lowercase();
            if let Some(k) = agent_kind(lower.strip_suffix(".exe").unwrap_or(&lower)) {
                ag[k] += 1;
            }
        });
        if buf.len() > 4 << 20 {
            buf = Vec::new();
        }
        self.proc_buf = buf;
        if !ok {
            return;
        }
        s.set(self.id.procs, n);
        s.set(self.id.run, run as i64);
        for (&id, &c) in self.id.ag.iter().zip(&ag) {
            s.set(id, c);
        }
        let r = run as f64;
        let load = self.load.get_or_insert([r; 3]);
        if dt > 0.0 {
            damp(load, r, dt);
        }
    }

    fn sample_mem(&mut self, s: &mut Sample) {
        let id = &self.id;
        let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        let mut pi = PERFORMANCE_INFORMATION { cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
        // SAFETY: both structures carry their sizes.
        let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
        let ok_pi = unsafe { K32GetPerformanceInfo(&mut pi, pi.cb) } != 0;
        let mib = |b: u64| (b.saturating_add(1 << 19) >> 20) as i64;
        if ok {
            let used = m.ullTotalPhys.saturating_sub(m.ullAvailPhys);
            s.set(id.mtotal, mib(m.ullTotalPhys));
            s.set(id.mavail, mib(m.ullAvailPhys));
            s.set(id.mused, mib(used));
            if ok_pi {
                let page = pi.PageSize as u64;
                let wired = pi.KernelNonpaged as u64 * page;
                let cache = pi.SystemCache as u64 * page;
                s.set(id.mwired, mib(wired));
                s.set(id.mcache, mib(cache));
                s.set(id.mfree, mib(m.ullAvailPhys.saturating_sub(cache)));
                s.set(id.mapp, mib(used.saturating_sub(wired)));
            }
        }
        let (swtotal, swused) = (id.swtotal, id.swused);
        if let Some((total, used)) = self.pagefiles() {
            s.set(swtotal, mib(total));
            s.set(swused, mib(used));
        }
    }

    fn pagefiles(&mut self) -> Option<(u64, u64)> {
        if self.pf_buf.is_empty() {
            self.pf_buf.resize(512, 0);
        }
        let mut ret = 0u32;
        // SAFETY: pf_buf holds len*8 bytes, 8-aligned.
        let st = unsafe { NtQuerySystemInformation(PAGE_FILE_INFORMATION, self.pf_buf.as_mut_ptr().cast(), (self.pf_buf.len() * 8) as u32, &mut ret) };
        if st != 0 {
            return None;
        }
        let page = 4096u64;
        let base = self.pf_buf.as_ptr() as *const u8;
        let (mut total, mut used, mut off) = (0u64, 0u64, 0usize);
        while off + 16 <= ret as usize {
            // SAFETY: in bounds of what the kernel wrote; u32 fields.
            let f = unsafe { std::slice::from_raw_parts(base.add(off) as *const u32, 4) };
            total += f[1] as u64 * page;
            used += f[2] as u64 * page;
            if f[0] == 0 {
                break;
            }
            off += f[0] as usize;
        }
        Some((total, used))
    }

    fn sample_disks(&mut self, s: &mut Sample, dt: f64) {
        for d in &mut self.disks {
            let Some(p) = disk_perf(d.h.0) else { continue };
            let cur = [p.BytesRead as u64, p.BytesWritten as u64, p.IdleTime as u64, p.QueryTime as u64];
            if let Some(o) = d.prev
                && dt > 0.0
            {
                s.set_f(d.ids[0], 1, kib_per_s(cur[0].saturating_sub(o[0]), dt));
                s.set_f(d.ids[1], 1, kib_per_s(cur[1].saturating_sub(o[1]), dt));
                let q = cur[3].saturating_sub(o[3]);
                if q > 0 {
                    let idle = cur[2].saturating_sub(o[2]).min(q);
                    s.set_f(d.ids[2], 1, 100.0 * (q - idle) as f64 / q as f64);
                }
            }
            d.prev = Some(cur);
        }
    }

    fn sample_nets(&mut self, reg: &mut Registry, s: &mut Sample, dt: f64, rescan: bool) {
        if rescan {
            self.scan_nets(reg);
        }
        for n in &mut self.nets {
            // SAFETY: plain data; all zeroes is a valid MIB_IF_ROW2.
            let mut row: MIB_IF_ROW2 = unsafe { std::mem::zeroed() };
            row.InterfaceLuid = n.luid;
            // SAFETY: row is a MIB_IF_ROW2 with its LUID set.
            n.seen = unsafe { GetIfEntry2(&mut row) } == 0;
            if !n.seen {
                n.prev = None;
                continue;
            }
            super::set_net(s, &n.ids, &mut n.prev, row.InOctets, row.OutOctets, dt);
        }
    }

    fn scan_nets(&mut self, reg: &mut Registry) {
        let mut t: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        // SAFETY: GetIfTable2 allocates the table; freed below.
        if unsafe { GetIfTable2(&mut t) } != 0 || t.is_null() {
            return;
        }
        // SAFETY: the table holds NumEntries rows.
        let rows = unsafe { std::slice::from_raw_parts((*t).Table.as_ptr(), (*t).NumEntries as usize) };
        for r in rows {
            if self.nets.len() == MAX_NETS {
                break;
            }
            if self.nets.iter().any(|n| n.luid == r.InterfaceLuid) {
                continue;
            }
            let alias = crate::win::from_wide(&r.Alias);
            let hw = r.InterfaceAndOperStatusFlags & 1 != 0;
            let filter = r.InterfaceAndOperStatusFlags & 2 != 0;
            let kind = if alias.to_ascii_lowercase().starts_with("tailscale") {
                "tailscale"
            } else if !hw || filter {
                continue;
            } else if r.Type == 71 {
                "wifi"
            } else if r.Type == 6 {
                "ether"
            } else {
                continue;
            };
            let mut name = net_name(&alias);
            if self.nets.iter().any(|n| n.name == name) {
                name = format!("{name}-{}", r.InterfaceIndex);
            }
            let ids = super::net_ids(reg, &name);
            self.nets.push(Net { luid: r.InterfaceLuid, index: r.InterfaceIndex, name, kind, ids, prev: None, seen: false });
        }
        // SAFETY: allocated by GetIfTable2.
        unsafe { FreeMibTable(t.cast()) };
    }

    fn sample_battery(&mut self, s: &mut Sample) {
        let Some(ids) = self.batt_ids else { return };
        let mut ps = SYSTEM_POWER_STATUS::default();
        // SAFETY: valid out-pointer.
        if unsafe { GetSystemPowerStatus(&mut ps) } == 0 {
            return;
        }
        if ps.BatteryLifePercent <= 100 {
            s.set(ids[0], ps.BatteryLifePercent as i64);
        }
        if ps.ACLineStatus <= 1 {
            s.set(ids[1], ps.ACLineStatus as i64);
        }
        if ps.BatteryLifeTime != u32::MAX && ps.ACLineStatus == 0 {
            s.set(ids[2], (ps.BatteryLifeTime / 60) as i64);
        }
    }

    pub fn sensor_list(&mut self, _reg: &Registry, _s: &Sample, _out: &mut String) {}

    pub fn info(&self, out: &mut String) {
        use std::fmt::Write as _;
        out.push_str("os=windows\n");
        self.fs.info(out);
        let _ = write!(out, "cpu={}\ncores={}\nboot={}\n", self.cpu_name, self.ncores, self.boot);
        let addrs = sys::ipv4_addrs();
        for n in self.nets.iter().filter(|n| n.seen) {
            let _ = writeln!(out, "if.{}={}", n.name, n.kind);
            if let Some(a) = sys::ipv4_in(&addrs, &n.index.to_string()) {
                let _ = writeln!(out, "addr.{}={a}", n.name);
            }
        }
    }

    pub fn set_profile(&mut self, on: bool) {
        self.prof.set(on);
    }

    pub fn profile(&self) -> Vec<(&'static str, u64)> {
        self.prof.list()
    }
}

fn disk_perf(h: HANDLE) -> Option<DISK_PERFORMANCE> {
    let mut p = DISK_PERFORMANCE::default();
    let mut ret = 0u32;
    // SAFETY: p is a DISK_PERFORMANCE-sized out-buffer.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_DISK_PERFORMANCE,
            std::ptr::null_mut(),
            0,
            (&mut p as *mut DISK_PERFORMANCE).cast(),
            std::mem::size_of::<DISK_PERFORMANCE>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(p)
}

fn cpu_mhz(n: usize) -> Option<f64> {
    let mut v = vec![PROCESSOR_POWER_INFORMATION::default(); n];
    let sz = (n * std::mem::size_of::<PROCESSOR_POWER_INFORMATION>()) as u32;
    // SAFETY: v holds n entries.
    if unsafe { CallNtPowerInformation(ProcessorInformation, std::ptr::null_mut(), 0, v.as_mut_ptr().cast(), sz) } != 0 {
        return None;
    }
    let (sum, k) = v.iter().filter(|p| p.CurrentMhz > 0).fold((0f64, 0usize), |(s, k), p| (s + p.CurrentMhz as f64, k + 1));
    (k > 0).then(|| sum / k as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_load() {
        assert_eq!(net_name("Ethernet 2"), "ethernet-2");
        assert_eq!(net_name("Wi-Fi"), "wi-fi");
        assert_eq!(net_name("vEthernet (WSL (Hyper-V firewall))"), "vethernet-wsl-hyper-v-firewall");
        let mut l = [0.0; 3];
        for _ in 0..60 {
            damp(&mut l, 4.0, 1.0);
        }
        assert!((l[0] - 4.0 * (1.0 - (-1.0f64).exp())).abs() < 1e-9, "{l:?}");
        assert!(l[0] > l[1] && l[1] > l[2]);
    }

    #[test]
    fn samples_twice() {
        let mut reg = Registry::new();
        let mut w = Win::new(&mut reg).unwrap();
        let mut s = Sample::new();
        let get = |reg: &Registry, s: &Sample, n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::series::MISSING);
        for i in 0..2 {
            s.reset(reg.count(), sys::now());
            w.sample(&mut reg, &mut s);
            assert_eq!(get(&reg, &s, "procs").is_some_and(|v| v > 10), i == 0);
            assert!(get(&reg, &s, "load1").is_some());
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        assert!(get(&reg, &s, "cpu").is_some() && get(&reg, &s, "mem.total").is_some_and(|v| v > 0));
        let mut info = String::new();
        w.info(&mut info);
        assert!(info.contains("os=windows\n"));
    }
}

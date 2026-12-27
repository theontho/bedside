//! The data model: history rings, zoom sources, tracked series, the
//! directory and info of a host, and what is derived from them (power, GPUs).

use super::*;

/// Source of graph values: the i-th of the last n (0 = oldest), None = gap.
pub(crate) trait Src {
    fn at(&self, n: usize, i: usize) -> Option<f32>;
    /// Exact value at underlying zoom bucket `bucket` (None for live sources or gaps).
    fn zoom_at(&self, _bucket: usize) -> Option<f32> {
        None
    }
    fn max(&self, n: usize) -> f32 {
        (0..n).filter_map(|i| self.at(n, i)).fold(0.0, f32::max)
    }
}

impl<S: Src + ?Sized> Src for &S {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        (**self).at(n, i)
    }
    fn zoom_at(&self, bucket: usize) -> Option<f32> {
        (**self).zoom_at(bucket)
    }
    fn max(&self, n: usize) -> f32 {
        (**self).max(n)
    }
}

/// Ring of the last HIST live values (NaN = missing).
#[derive(Clone)]
pub(crate) struct Hist {
    v: [f32; HIST],
    head: usize,
    len: usize,
}

impl Default for Hist {
    fn default() -> Self {
        Hist { v: [f32::NAN; HIST], head: 0, len: 0 }
    }
}

impl Hist {
    pub(super) fn push(&mut self, x: Option<f64>) {
        self.push_f32(x.map_or(f32::NAN, |y| y as f32));
    }
    pub(super) fn push_f32(&mut self, x: f32) {
        self.v[self.head] = x;
        self.head = (self.head + 1) % HIST;
        self.len = (self.len + 1).min(HIST);
    }
    pub(super) fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
    }
    pub(super) fn len(&self) -> usize {
        self.len
    }
    /// Copy the newest `k` samples (oldest-to-newest) from the ring.
    pub(super) fn tail(&self, k: usize) -> Vec<f32> {
        let k = k.min(self.len);
        let mut out = Vec::with_capacity(k);
        for i in 0..k {
            let idx = (self.head + HIST - k + i) % HIST;
            out.push(self.v[idx]);
        }
        out
    }
}

impl Src for Hist {
    #[inline]
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        if n > self.len {
            let pad = n - self.len;
            return if i < pad { None } else { self.at(self.len, i - pad) };
        }
        let raw = self.head + HIST - n + i;
        let idx = if raw < HIST {
            raw
        } else if raw < 2 * HIST {
            raw - HIST
        } else {
            raw % HIST
        };
        let x = self.v[idx];
        (!x.is_nan()).then_some(x)
    }
    fn max(&self, n: usize) -> f32 {
        let k = n.min(self.len);
        (0..k).filter_map(|i| self.at(k, i)).fold(0.0, f32::max)
    }
}

/// A slice of zoom buckets, right-aligned in the graph (tests feed graphs
/// with it).
#[cfg(test)]
pub(crate) struct ZSrc<'a>(pub &'a [f32]);

#[cfg(test)]
impl Src for ZSrc<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        let len = self.0.len();
        if n > len {
            return if i < n - len { None } else { self.at(len, i - (n - len)) };
        }
        let x = self.0[len - n + i];
        (!x.is_nan()).then_some(x)
    }
    fn max(&self, n: usize) -> f32 {
        let k = n.min(self.0.len());
        self.0[self.0.len() - k..].iter().filter(|x| !x.is_nan()).fold(0.0, |m, &x| m.max(x))
    }
}

pub(super) fn last_z(v: &[f32]) -> Option<f64> {
    v.iter().rev().find(|x| !x.is_nan()).map(|&x| x as f64)
}

/// Per-series history for the btop view (cores, memory parts, disk busy,
/// temperatures, GPU memory): a live ring and zoom buckets for each wanted
/// directory name. The directory only grows, so tracks are only appended
/// (cleared on host switch).
#[derive(Default)]
pub(crate) struct Tracks {
    pub(super) names: Vec<String>,
    pub(super) hist: Vec<Hist>,
    pub(super) z: Vec<Vec<f32>>,
    /// Global revision bumped whenever zoom tracks `z` are updated or cleared.
    z_rev: u64,
    /// Cached index in `Dir.vals` for each track (updated by `sync`).
    dir_idx: Vec<Option<usize>>,
    pub(super) map: HashMap<String, usize, sys::FastBuildHasher>,
}

impl Tracks {
    #[inline]
    pub(super) fn z_rev(&self) -> u64 {
        self.z_rev
    }
    pub(super) fn clear(&mut self) {
        self.names.clear();
        self.hist.clear();
        self.z.clear();
        self.z_rev = next_rev();
        self.dir_idx.clear();
        self.map.clear();
    }
    pub(super) fn bump_z_rev(&mut self) {
        self.z_rev = next_rev();
    }
    fn wanted(name: &str) -> bool {
        let b = name.as_bytes();
        if name.starts_with("c.") && b.len() > 2 && b[2].is_ascii_digit() {
            return true;
        }
        if name.starts_with("d.") && (name.ends_with(".u") || name.ends_with(".r") || name.ends_with(".w")) {
            return true;
        }
        if name.starts_with("n.") && (name.ends_with(".rx") || name.ends_with(".tx")) {
            return true;
        }
        if name.starts_with("cg.") {
            return true;
        }
        // temperatures (btop sparklines): CPU, per core, GPU
        if name.starts_with("t.c.") || name == "t.cpu" {
            return true;
        }
        if b.len() > 2 && matches!(b[0], b'g' | b'a' | b'm' | b'v' | b'i' | b'q') && b[1].is_ascii_digit() && name.ends_with(".t") {
            return true;
        }
        if name == "t.agpu" {
            return true;
        }
        // GPU memory in use (VRAM/GMEM/SHRD history) and board power (GPU box)
        if b.len() > 2
            && matches!(b[0], b'g' | b'a' | b'm' | b'v' | b'i' | b'q')
            && b[1].is_ascii_digit()
            && (name.ends_with(".mem") || name.ends_with(".vram") || name.ends_with(".gtt") || name.ends_with(".pw"))
        {
            return true;
        }
        matches!(
            name,
            "cpu.usr"
                | "cpu.sys"
                | "cpu.iow"
                | "cpu.nice"
                | "mem.used"
                | "mem.avail"
                | "mem.cache"
                | "mem.free"
                | "mem.app"
                | "mem.wired"
                | "mem.comp"
                | "zram.mem"
                | "swap.used"
                | "arc.size"
                | "mem.press.pct"
                | "psi.mem"
                | "p.sys"
                | "p.cpu"
                | "p.gpu"
                | "p.ane"
                | "p.npu"
                | "npu.u"
                | "p.dram"
                | "p.display"
                | "p.module"
                | "p.module.gpu_soc"
                | "p.module.cpu_cv"
                | "p.module.5v"
                | "p.apu"
                | "p.apu.cpu"
                | "p.apu.gfx"
                | "p.apu.soc"
                | "p.pkg"
                | "npu.mem"
                | "t.npu"
                | "batt.w"
        )
    }

    /// Add tracks for wanted names new in the directory and refresh cached indices.
    pub(super) fn sync(&mut self, names: &[String]) {
        self.dir_idx.fill(None);
        for (di, name) in names.iter().enumerate() {
            if let Some(&ti) = self.map.get(name) {
                self.dir_idx[ti] = Some(di);
                continue;
            }
            if !Self::wanted(name) {
                continue;
            }
            let ti = self.names.len();
            self.map.insert(name.clone(), ti);
            self.names.push(name.clone());
            self.hist.push(Hist::default());
            self.z.push(Vec::new());
            self.dir_idx.push(Some(di));
        }
    }
    #[cfg(test)]
    pub(super) fn push(&mut self, look: Look) {
        for (n, h) in self.names.iter().zip(self.hist.iter_mut()) {
            h.push(look(n));
        }
    }
    /// Push `nb` historical buckets from an indexed history frame, resolving
    /// each tracked series once in `O(log S)` instead of once per bucket.
    pub(super) fn push_frame(&mut self, idx: &proto::RFrameIndex<'_>, nb: usize) {
        if nb == 0 {
            return;
        }
        for (name, h) in self.names.iter().zip(self.hist.iter_mut()) {
            match idx.find(name) {
                Some(sr) => {
                    for i in 0..nb {
                        h.push(sr.avg(i));
                    }
                }
                None if nb >= HIST => {
                    h.v.fill(f32::NAN);
                    h.head = (h.head + nb) % HIST;
                    h.len = HIST;
                }
                None => {
                    for _ in 0..nb {
                        h.push_f32(f32::NAN);
                    }
                }
            }
        }
    }
    /// Clear and release capacity of all zoomed series buffers; returns true if
    /// any allocation was freed.
    pub(super) fn clear_zoom(&mut self) -> bool {
        let mut freed = false;
        for zv in &mut self.z {
            if zv.capacity() > 0 {
                *zv = Vec::new();
                freed = true;
            }
        }
        if freed {
            self.bump_z_rev();
        }
        freed
    }
    /// Samples that never came: `n` gaps.
    pub(super) fn push_gaps(&mut self, n: usize) {
        for h in &mut self.hist {
            (0..n).for_each(|_| h.push(None));
        }
    }
    pub(super) fn push_dir(&mut self, dir: &Dir) {
        for (idx, h) in self.dir_idx.iter().zip(self.hist.iter_mut()) {
            h.push(idx.and_then(|di| dir.val_at(di)));
        }
    }
    #[inline]
    pub(super) fn find(&self, name: &str) -> Option<usize> {
        self.map.get(name).copied()
    }
}

/// The current series directory with the latest value of each.
#[derive(Default)]
pub(crate) struct Dir {
    pub(super) names: Vec<String>,
    pub(super) scales: Vec<u32>,
    pub(super) vals: Vec<i64>,
    pub(super) map: HashMap<String, usize, sys::FastBuildHasher>,
    rev: u64,
    val_rev: u64,
}

impl Dir {
    #[inline]
    pub(super) fn rev(&self) -> u64 {
        self.rev
    }
    #[inline]
    pub(super) fn val_rev(&self) -> u64 {
        self.val_rev
    }
    /// "batt 80%", "batt 60% AC": the battery's charge, if it has one.
    pub(super) fn batt_label(&self) -> Option<SBuf<32>> {
        let b = self.get("batt")?;
        let ac = if self.get("ac").unwrap_or(0.0) > 0.0 { " AC" } else { "" };
        Some(sf!(32, "batt {b:.0}%{ac}"))
    }

    /// A GPU's temperature: its own `{pre}.t`, except that an AMD APU's
    /// is the SoC sensor `t.agpu` when the host has one.
    pub(super) fn gpu_temp(&self, kind: GpuKind, pre: &str) -> Option<f64> {
        let own = || self.get(&sf!(32, "{pre}.t"));
        if kind == GpuKind::Amd { self.get("t.agpu").or_else(own) } else { own() }
    }

    /// Physical disks: each `d.DEV.u` (busy %) series and its DEV (a bare
    /// `d.u` names no disk).
    pub(super) fn disks(&self) -> impl Iterator<Item = (&str, &str)> {
        self.names.iter().filter(|n| n.starts_with("d.") && n.ends_with(".u") && n.len() >= 4).map(|n| (n.as_str(), &n[2..n.len() - 2]))
    }

    pub(super) fn set_all<'a>(&mut self, list: impl Iterator<Item = (&'a str, u32)>) {
        self.names.clear();
        self.scales.clear();
        self.map.clear();
        for (i, (name, scale)) in list.enumerate() {
            self.names.push(name.to_string());
            self.scales.push(scale.max(1));
            self.map.insert(name.to_string(), i);
        }
        self.vals.clear();
        self.vals.resize(self.names.len(), MISSING);
        self.rev = next_rev();
        self.val_rev = next_rev();
    }

    pub(super) fn bump_vals(&mut self) {
        self.val_rev = next_rev();
    }

    pub(super) fn clear(&mut self) {
        self.set_all(std::iter::empty());
    }

    /// Apply a 'D' frame: u32 generation, u16 count, (str16 name, u32 scale)*.
    /// The same directory again (resubscribe, restored host) keeps the values.
    pub(super) fn on_directory(&mut self, p: &[u8]) -> Result<(), crate::codec::Corrupt> {
        let mut r = crate::codec::Reader::new(p);
        r.u32le()?;
        let n = r.u16le()?;
        let mut list = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let name = proto::read_str16(&mut r)?;
            list.push((name, r.u32le()?));
        }
        let same = n > 0
            && list.len() == self.names.len()
            && list.iter().zip(self.names.iter().zip(&self.scales)).all(|((a, sa), (b, sb))| a == b && (*sa).max(1) == *sb);
        if !same {
            self.set_all(list.into_iter());
        }
        Ok(())
    }

    /// Apply an 'L' frame: i64 Unix milliseconds, u16 count, i32 values.
    /// Returns the time in whole Unix seconds.
    pub(super) fn on_live(&mut self, p: &[u8]) -> Result<i64, crate::codec::Corrupt> {
        let mut r = crate::codec::Reader::new(p);
        let t = r.i64le()?.div_euclid(1000);
        let n = r.u16le()?;
        if r.rest() != 4 * n as usize {
            return Err(crate::codec::Corrupt);
        }
        for i in 0..n as usize {
            let v = r.i32le()?;
            if let Some(slot) = self.vals.get_mut(i) {
                *slot = if v == proto::NONE { MISSING } else { v as i64 };
            }
        }
        self.val_rev = next_rev();
        Ok(t)
    }

    #[inline]
    pub(super) fn val_at(&self, i: usize) -> Option<f64> {
        let v = *self.vals.get(i)?;
        (v != MISSING).then(|| v as f64 / self.scales[i] as f64)
    }

    #[inline]
    pub(super) fn get(&self, name: &str) -> Option<f64> {
        let &i = self.map.get(name)?;
        let v = self.vals[i];
        (v != MISSING).then(|| v as f64 / self.scales[i] as f64)
    }

    #[inline]
    pub(super) fn has(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }
}

/// Values used by panels and graphs, from any name lookup.
#[derive(Default, Clone, Copy)]
pub(crate) struct Derived {
    pub(super) cpu: Option<f64>,
    pub(super) gpu: [Option<f64>; MAX_GPUS],
    pub(super) watts: Option<f64>,
    /// System consumption watts only (excludes uncalibrated battery charging).
    pub(super) draw_watts: Option<f64>,
    pub(super) watts_charging: bool,
    pub(super) watts_est: bool,
    pub(super) ram: Option<f64>, // % of memory used
    pub(super) rx: Option<f64>,  // bytes/s, physical interfaces
    pub(super) tx: Option<f64>,
}

#[derive(Clone, Copy)]
pub(crate) struct PowerPart {
    pub(super) label: &'static str,
    pub(super) w: Option<f64>,
    pub(super) limit: Option<f64>,
}

#[derive(Default)]
pub(crate) struct Power<'a> {
    pub(super) total: Option<f64>,
    pub(super) label: &'static str,
    /// True when `total` is estimated (e.g. Raspberry Pi 4 software power
    /// model or battery-calibrated AC estimate): rendered with `≈`.
    pub(super) estimated: bool,
    pub(super) parts: Vec<PowerPart>,
    pub(super) note: &'a str,
}

impl Power<'_> {
    fn add(&mut self, label: &'static str, w: Option<f64>, limit: Option<f64>) {
        self.parts.push(PowerPart { label, w, limit });
    }

    /// True when only discrete GPU board power is measured (no system,
    /// module, APU, CPU or package power rail).
    pub(crate) fn is_gpu_only(&self) -> bool {
        self.label == "GPU only"
    }
}

pub(crate) type Look<'a> = &'a dyn Fn(&str) -> Option<f64>;

/// Power breakdown from a host's info and a value lookup (the fleet view
/// keeps one Info and Dir per host).
pub(crate) fn power_of<'a>(info: &'a Info, look: Look) -> Power<'a> {
    let mut p = Power::default();
    if let Some(sysw) = look("p.sys") {
        let model = info.get("power_method") == Some("model");
        // Whole machine from the battery controller, Windows Energy Meter, or Linux software model.
        p.add("CPU", look("p.cpu").or_else(|| look("p.pkg")), None);
        p.add("GPU", look("p.gpu"), None);
        if let Some(a) = look("p.ane").filter(|&a| a > 0.05) {
            p.add("ANE", Some(a), None);
        }
        if let Some(w) = look("p.npu").filter(|&w| w > 0.05) {
            p.add("NPU", Some(w), None);
        }
        if let Some(a) = look("p.dram") {
            p.add("DRAM", Some(a), None);
        }
        if let Some(a) = look("p.display").filter(|&a| a > 0.05) {
            p.add("Display", Some(a), None);
        }
        let known: f64 = p.parts.iter().filter_map(|x| x.w).sum();
        if sysw - known > 0.05 {
            p.add("Other", Some(sysw - known), None);
        }
        p.total = Some(sysw);
        if model {
            p.estimated = true;
            p.label = "board (est.)";
            p.note = info.get("note.vcio").unwrap_or("estimated from CPU/GPU/freq/voltage model");
        } else {
            p.label = if info.get("os") == Some("windows") { "system" } else { "whole Mac" };
        }
        return p;
    }
    if let Some(module) = look("p.module") {
        p.add("GPU+SoC", look("p.module.gpu_soc"), None);
        p.add("CPU+CV", look("p.module.cpu_cv"), None);
        p.add("5V", look("p.module.5v"), None);
        p.total = Some(module);
        p.label = "module";
        return p;
    }
    if let Some(apu) = look("p.apu") {
        p.add("CPU", look("p.apu.cpu"), None);
        if let Some(g) = look("p.apu.gfx") {
            p.add("GPU", Some(g), None);
            p.add("SoC", look("p.apu.soc"), None);
        } else {
            p.add("GPU+SoC", look("p.apu.soc"), None);
        }
        p.total = Some(apu);
        p.label = "chip";
        return p;
    }
    if let Some(cpuw) = look("p.cpu") {
        p.add("CPU", Some(cpuw), None);
        p.add("GPU", look("p.gpu"), None);
        let ane = look("p.ane");
        if let Some(a) = ane.filter(|&w| w > 0.05) {
            p.add("ANE", Some(a), None);
        }
        let npu = look("p.npu");
        if let Some(w) = npu.filter(|&w| w > 0.05) {
            p.add("NPU", Some(w), None);
        }
        let dram = look("p.dram");
        if dram.is_some() {
            p.add("DRAM", dram, None);
        }
        p.total = Some(cpuw + look("p.gpu").unwrap_or(0.0) + ane.unwrap_or(0.0) + npu.unwrap_or(0.0) + dram.unwrap_or(0.0));
        p.label = "chip";
        return p;
    }
    let pkg = look("p.pkg");
    p.add("CPU", pkg, None);
    let (mut gsum, mut ng) = (0.0, 0);
    for g in gpus_of(info) {
        let w = look(&sf!(32, "{}.pw", g.prefix));
        p.add("GPU", w, look(&sf!(32, "{}.pl", g.prefix)));
        if let Some(x) = w {
            gsum += x;
            ng += 1;
        }
    }
    match (pkg, ng > 0) {
        (Some(x), true) => {
            p.total = Some(x + gsum);
            p.label = "CPU+GPU";
        }
        (None, true) => {
            p.total = Some(gsum);
            p.label = "GPU only";
            p.note = match (info.get("note.rapl"), info.get("os")) {
                (Some(why), _) => why,
                (None, Some("linux")) => "CPU power: RAPL is root-only (install bedside-read)",
                (None, Some("windows")) => "CPU power: Windows has no Energy Meter for this CPU",
                (None, _) => "",
            };
        }
        (Some(x), false) => {
            p.total = Some(x);
            p.label = "CPU";
        }
        (None, false) => {
            if let Some(bw) = look("batt.w") {
                p.parts.clear();
                if bw < -0.05 {
                    p.total = Some(-bw);
                    p.label = "battery";
                } else {
                    if bw > 0.05 {
                        p.add("Charge", Some(bw), None);
                    }
                    if let Some((base, slope)) = info.get("power_est").and_then(crate::energy::PowerEst::parse_info)
                        && let Some(cpu) = look("cpu")
                    {
                        let gpu_slope = info.get("power_est.gpu").and_then(crate::energy::PowerEst::parse_gpu_info).unwrap_or(0.0);
                        let gpu = if gpu_slope > 0.0 { gpus_of(info).next().and_then(|g| look(&sf!(32, "{}.u", g.prefix))).unwrap_or(0.0) } else { 0.0 };
                        p.total = Some(crate::energy::PowerEst::eval_with_gpu(base, slope, gpu_slope, cpu, gpu));
                        p.estimated = true;
                        p.label = "est. from battery";
                        p.note = "on AC · calibrated from battery history";
                    } else {
                        if bw > 0.05 {
                            p.total = Some(bw);
                            p.label = "charging";
                        }
                        p.note = "on AC (system draw measured on battery)";
                    }
                }
            }
        }
    }
    p
}

/// Compact corner power badge: `↯6.4W` for measured draw, `↯≈5.5W` for
/// estimated draw, `↯+12W` for battery charge, `↯GPU 29W` when only GPU
/// board power is measured (never presented as whole-host draw).
pub(super) fn power_badge(pw: &Power) -> Option<SBuf<24>> {
    let w = pw.total?;
    if pw.is_gpu_only() {
        return Some(sf!(24, "↯GPU {}", watts_str(w)));
    }
    let prefix = if pw.estimated {
        "≈"
    } else if pw.label == "charging" {
        "+"
    } else {
        ""
    };
    Some(sf!(24, "↯{prefix}{}", watts_str(w)))
}

impl<'c> State<'c> {
    pub(super) fn gpus(&self) -> impl Iterator<Item = Gpu<'_>> {
        gpus_of(&self.info)
    }

    pub(super) fn iface_kind(&self, ifname: &str) -> &str {
        self.info.get2("if.", ifname).unwrap_or("")
    }

    /// Series needed for graphs (history queries).
    pub(super) fn graph_names(&self) -> Vec<&str> {
        const FIXED: [&str; 23] = [
            "cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.psys", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane",
            "p.npu", "npu.u", "p.dram", "p.display", "p.module", "p.module.gpu_soc", "p.module.cpu_cv", "p.module.5v", "batt.w",
        ];
        const MAX: usize = 512;
        let mut v: Vec<&str> = FIXED.to_vec();
        let mut seen: std::collections::HashSet<&str, sys::FastBuildHasher> = v.iter().copied().collect();
        for name in &self.dir.names {
            if v.len() >= MAX {
                break;
            }
            let b = name.as_bytes();
            let is_gpu = b.len() > 2
                && matches!(b[0], b'g' | b'a' | b'm' | b'v' | b'i' | b'q')
                && b[1].is_ascii_digit()
                && (name.ends_with(".u") || name.ends_with(".pw"));
            let is_net = name.starts_with("n.") && (name.ends_with(".rx") || name.ends_with(".tx"));
            if (is_gpu || is_net) && seen.insert(name.as_str()) {
                v.push(name);
            }
        }
        for name in &self.tracks.names {
            if v.len() >= MAX {
                break;
            }
            if seen.insert(name.as_str()) {
                v.push(name);
            }
        }
        v
    }

    /// Physical interface `(rx, tx)` sum using the cached physical NIC list.
    fn phys_net_with(&self, look: Look) -> Option<(f64, f64)> {
        let mut cache = self.phys_net_cache.borrow_mut();
        cache.refresh(&self.info, &self.dir);
        let (mut rx, mut tx, mut any) = (0.0, 0.0, false);
        for &(di, is_rx) in &cache.entries {
            let Some(v) = look(&self.dir.names[di]) else { continue };
            any = true;
            if is_rx {
                rx += v * 1024.0;
            } else {
                tx += v * 1024.0;
            }
        }
        any.then_some((rx, tx))
    }

    /// Resolve the cached physical NIC series once against an indexed history
    /// frame so per-bucket loops avoid repeated `dir.names` / `Info::get2` /
    /// `RFrame` lookups.
    pub(super) fn phys_net_series<'a>(&self, idx: &proto::RFrameIndex<'a>) -> Vec<(&'a proto::RSeries, bool)> {
        let mut cache = self.phys_net_cache.borrow_mut();
        cache.refresh(&self.info, &self.dir);
        cache.entries.iter().filter_map(|&(di, is_rx)| idx.find(&self.dir.names[di]).map(|sr| (sr, is_rx))).collect()
    }

    /// Derived values from a lookup and a precomputed physical-net `(rx, tx)`
    /// pair.
    pub(super) fn derive_with_net(&self, look: Look, net: Option<(f64, f64)>) -> Derived {
        let mut d = Derived { cpu: look("cpu"), ..Derived::default() };
        if let (Some(u), Some(t)) = (look("mem.used"), look("mem.total"))
            && t > 0.0
        {
            d.ram = Some(100.0 * u / t);
        }
        for (i, g) in self.gpus().enumerate() {
            d.gpu[i] = look(&sf!(32, "{}.u", g.prefix));
        }
        let pw = self.power(look);
        d.watts = pw.total;
        d.watts_charging = pw.total.is_some() && pw.label == "charging";
        d.draw_watts = if d.watts_charging { None } else { pw.total };
        d.watts_est = pw.estimated;
        if let Some((rx, tx)) = net {
            d.rx = Some(rx);
            d.tx = Some(tx);
        }
        d
    }

    /// Derived values from a lookup (current values or one history bucket).
    pub(super) fn derive(&self, look: Look) -> Derived {
        self.derive_with_net(look, self.phys_net_with(look))
    }

    /// Traffic of the tailnet interfaces in B/s (down, up), None without one.
    pub(super) fn vpn_rates(&self) -> Option<(f64, f64)> {
        let (mut rx, mut tx) = (None::<f64>, None::<f64>);
        for name in &self.dir.names {
            if !name.starts_with("n.") || name.len() < 6 {
                continue;
            }
            let is_rx = name.ends_with(".rx");
            if !is_rx && !name.ends_with(".tx") {
                continue;
            }
            if self.iface_kind(&name[2..name.len() - 3]) != "tailscale" {
                continue;
            }
            let v = self.dir.get(name).unwrap_or(0.0) * 1024.0;
            let sum = if is_rx { &mut rx } else { &mut tx };
            *sum = Some(sum.unwrap_or(0.0) + v);
        }
        (rx.is_some() || tx.is_some()).then(|| (rx.unwrap_or(0.0), tx.unwrap_or(0.0)))
    }

    /// The cost line under the power parts: the zoom window's energy and
    /// cost, or the cost per hour and day at the wall (the whole machine, or
    /// estimated from the total). None without a price.
    pub(super) fn cost_line(&self, pw: &Power) -> Option<SBuf<128>> {
        let price = self.info.num("price_per_kwh")?;
        let cur = self.info.get("currency").unwrap_or("$");
        if self.zoomed() && self.z_stale {
            return Some(sf!(128, "{} window: loading…", self.mode.name()));
        }
        if self.zoomed() {
            if self.z.kwh_charging_only {
                return None;
            }
            let kwh = self.z.kwh;
            let approx = if self.z.kwh_est { "≈" } else { "" };
            return Some(sf!(128, "{} window: {approx}{kwh:.2} kWh = {approx}{cur}{:.2} ({cur}{price:.2}/kWh)", self.mode.name(), kwh * price));
        }
        if pw.label == "charging" {
            return None;
        }
        let t = pw.total?;
        let whole_measured = matches!(pw.label, "whole Mac" | "system" | "battery");
        let whole_wall = whole_measured || pw.estimated;
        let base = self.info.num("baseline_watts").unwrap_or(30.0);
        let eff = self.info.num("psu_efficiency").unwrap_or(0.9).max(0.1);
        let wall = if whole_wall { t } else { (t + base) / eff };
        let approx = if whole_measured { "" } else { "≈" };
        let tag = if whole_measured { "" } else { " wall est." };
        let ws = watts_str(wall);
        Some(sf!(128, "{cur}{:.3}/h · {cur}{:.2}/day at {approx}{ws}{tag}", wall / 1000.0 * price, wall * 24.0 / 1000.0 * price))
    }

    pub(super) fn power(&self, look: Look) -> Power<'_> {
        power_of(&self.info, look)
    }
}

#[cfg(test)]
impl Dir {
    /// Insert or update a series value (and scale) in place.
    pub(crate) fn set(&mut self, name: &str, scale: u32, val: i64) {
        let sc = scale.max(1);
        if let Some(&i) = self.map.get(name) {
            self.scales[i] = sc;
            self.vals[i] = val;
        } else {
            let i = self.names.len();
            self.names.push(name.to_string());
            self.scales.push(sc);
            self.vals.push(val);
            self.map.insert(name.to_string(), i);
            self.rev = next_rev();
        }
        self.val_rev = next_rev();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chip_power_includes_ane_in_parts() {
        let mut info = Info::default();
        info.set(b"os=macos\n");
        let pw = power_of(&info, &|n| match n {
            "p.cpu" => Some(5.0),
            "p.gpu" => Some(2.0),
            "p.ane" => Some(1.5),
            _ => None,
        });
        assert_eq!(pw.total, Some(8.5));
        assert!(pw.parts.iter().any(|p| p.label == "ANE" && p.w == Some(1.5)));
    }

    #[test]
    fn graph_names_have_no_duplicates() {
        let cfg = crate::config::Config::default();
        let st = btop::tests::fake_state(&cfg, false);
        let names = st.graph_names();
        let unique: std::collections::HashSet<&str> = names.iter().copied().collect();
        assert_eq!(names.len(), unique.len(), "duplicate graph_names: {names:?}");
    }

    #[test]
    fn cost_line_clamps_zero_psu_efficiency() {
        let cfg = crate::config::Config::default();
        let mut st = btop::tests::fake_state(&cfg, false);
        st.info.set(b"host=x\nprice_per_kwh=0.25\npsu_efficiency=0\nbaseline_watts=30\n");
        let pw = power_of(&st.info, &|n| (n == "p.pkg").then_some(50.0));
        let line = st.cost_line(&pw).expect("cost_line");
        assert!(line.contains("800W") && !line.contains("inf") && !line.contains("NaN"), "{line}");
    }

    #[test]
    fn windows_meter_power() {
        let mut info = Info::default();
        info.set(b"os=windows\n");
        let p = power_of(&info, &|name| match name {
            "p.cpu" => Some(2.0),
            "p.npu" => Some(1.0),
            "p.sys" => Some(6.0),
            _ => None,
        });
        assert_eq!(p.label, "system");
        assert_eq!(p.total, Some(6.0));
        assert!(p.parts.iter().any(|part| part.label == "NPU" && part.w == Some(1.0)));
        assert!(p.parts.iter().any(|part| part.label == "Other" && part.w == Some(3.0)));
    }

    #[test]
    fn windows_package_is_a_component_not_extra_system_power() {
        let mut info = Info::default();
        info.set(b"os=windows\n");
        let p = power_of(&info, &|name| match name {
            "p.sys" => Some(40.0),
            "p.pkg" => Some(12.0),
            "p.core" => Some(6.0),
            _ => None,
        });
        assert_eq!(p.total, Some(40.0));
        assert!(p.parts.iter().any(|part| part.label == "CPU" && part.w == Some(12.0)));
        assert!(p.parts.iter().any(|part| part.label == "Other" && part.w == Some(28.0)));
    }

    #[test]
    fn gpu_only_power_explains_the_missing_cpu_per_os() {
        let note = |os: &[u8]| {
            let mut info = Info::default();
            info.set(&[os, b"gpu.g0=RTX 3090\ngpu_series.g0=nvidia,g0.u,g0.mem,g0.memt,g0.pw,g0.t\n"].concat());
            let p = power_of(&info, &|n| (n == "g0.pw").then_some(29.0));
            assert_eq!((p.label, p.total), ("GPU only", Some(29.0)));
            p.note.to_string()
        };
        assert_eq!(note(b"os=linux\n"), "CPU power: RAPL is root-only (install bedside-read)");
        assert_eq!(note(b"os=linux\nnote.rapl=no RAPL domains\n"), "no RAPL domains");
        assert_eq!(note(b"os=windows\n"), "CPU power: Windows has no Energy Meter for this CPU");
        assert_eq!(note(b"os=macos\n"), "");
    }

    #[test]
    fn chip_power_includes_dram_without_system_meter() {
        let info = Info::default();
        let p = power_of(&info, &|name| match name {
            "p.cpu" => Some(2.0),
            "p.gpu" => Some(1.0),
            "p.npu" => Some(0.5),
            "p.dram" => Some(0.25),
            _ => None,
        });
        assert_eq!(p.total, Some(3.75));
        assert!(p.parts.iter().any(|part| part.label == "DRAM" && part.w == Some(0.25)));
    }

    #[test]
    fn orin_power_keeps_shared_rails_distinct() {
        let info = Info::default();
        let p = power_of(&info, &|name| match name {
            "p.module" => Some(10.0),
            "p.module.cpu_cv" => Some(2.0),
            "p.module.gpu_soc" => Some(5.0),
            "p.module.5v" => Some(3.0),
            _ => None,
        });
        assert_eq!((p.label, p.total, p.estimated), ("module", Some(10.0), false));
        assert_eq!(p.parts.iter().map(|part| (part.label, part.w)).collect::<Vec<_>>(), [("GPU+SoC", Some(5.0)), ("CPU+CV", Some(2.0)), ("5V", Some(3.0))]);
    }

    #[test]
    fn modeled_pi4_power_is_marked_estimated() {
        let mut info = Info::default();
        info.set(b"os=linux\nboard=Raspberry Pi 4 Model B Rev 1.4\npower_method=model\n");
        let p = power_of(&info, &|name| match name {
            "p.sys" => Some(3.2),
            "p.cpu" => Some(0.3),
            "p.gpu" => Some(0.0),
            _ => None,
        });
        assert!(p.estimated);
        assert_eq!(p.label, "board (est.)");
        assert_eq!(p.total, Some(3.2));
        assert!(p.note.contains("estimated"));
        assert_eq!(p.parts.iter().map(|part| part.label).collect::<Vec<_>>(), ["CPU", "GPU", "Other"]);
    }

    #[test]
    fn battery_power_fallback_and_adreno_tracks() {
        let mut info = Info::default();
        info.set(b"gpu.q0=Qualcomm Adreno\nprice_per_kwh=0.50\ncurrency=$\nbaseline_watts=30\npsu_efficiency=0.9\n");

        // Discharging: whole-machine battery draw with no fake CPU/GPU n/a parts.
        let dis = power_of(&info, &|n| (n == "batt.w").then_some(-6.4));
        assert_eq!((dis.label, dis.total, dis.parts.len(), dis.note), ("battery", Some(6.4), 0, ""));

        // Charging on AC: surfaces +charging total for corner/graph + Charge part + AC note, and skips $/day cost estimate.
        let chg = power_of(&info, &|n| (n == "batt.w").then_some(24.0));
        assert_eq!((chg.label, chg.total, chg.parts.len()), ("charging", Some(24.0), 1));
        assert_eq!((chg.parts[0].label, chg.parts[0].w), ("Charge", Some(24.0)));
        assert_eq!(power_badge(&chg).as_deref(), Some("↯+24W"));
        assert_eq!(power_badge(&dis).as_deref(), Some("↯6.4W"));
        assert!(chg.note.starts_with("on AC"), "{}", chg.note);

        // GPU-only power (no CPU/system rail): qualified so fleet cards never present GPU board draw as host power (#311).
        let mut gpu_info = Info::default();
        gpu_info.set(b"os=windows\ngpu.g0=RTX 3090\n");
        let gpu_only = power_of(&gpu_info, &|n| (n == "g0.pw").then_some(29.0));
        assert!(gpu_only.is_gpu_only());
        assert_eq!(power_badge(&gpu_only).as_deref(), Some("↯GPU 29W"));

        // Full on AC: no total, AC note.
        let full = power_of(&info, &|n| (n == "batt.w").then_some(0.0));
        assert_eq!((full.total, full.parts.len()), (None, 0));
        assert!(full.note.starts_with("on AC"), "{}", full.note);

        // Track & graph discovery include batt.w and Qualcomm Adreno q0.*.
        assert!(Tracks::wanted("batt.w"));
        assert!(Tracks::wanted("q0.t"));
        assert!(Tracks::wanted("q0.pw"));
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.info = info.clone();
        st.dir.set_all([("cpu", 1), ("q0.u", 1), ("q0.t", 1), ("batt.w", 10)].into_iter());
        assert!(st.has_power());
        let gn = st.graph_names();
        assert!(gn.contains(&"batt.w") && gn.contains(&"q0.u"), "{gn:?}");
        let cost = st.cost_line(&dis).unwrap();
        assert!(cost.contains("at 6.4W") && !cost.contains("wall est."), "{cost}");
        assert!(st.cost_line(&chg).is_none());

        // With calibrated power_est in INFO, AC falls back to ≈ estimated whole-machine power.
        let mut info_est = info.clone();
        info_est.set(b"gpu.q0=Qualcomm Adreno\nprice_per_kwh=0.50\ncurrency=$\npower_est=4.6,40.0\n");
        let est = power_of(&info_est, &|n| match n {
            "batt.w" => Some(12.0),
            "cpu" => Some(10.0),
            _ => None,
        });
        assert!(est.estimated);
        assert!((est.total.unwrap() - 8.6).abs() < 1e-6);
        assert_eq!(power_badge(&est).as_deref(), Some("↯≈8.6W"));
        assert_eq!(est.parts.len(), 1);
        assert_eq!(est.parts[0].label, "Charge");
        st.info = info_est.clone();
        let est_cost = st.cost_line(&est).unwrap();
        assert!(est_cost.contains("at ≈8.6W"), "{est_cost}");

        // Zoomed windows exclude uncalibrated charging-only buckets from energy accumulation.
        let mut zst = State::new(&cfg);
        zst.info = info.clone();
        zst.mode = Mode::H1;
        let enc = |vals: &[i64]| {
            let mut aggs = Vec::with_capacity(vals.len());
            for &v in vals {
                let a = crate::proto::Agg { n: 1800, sum: (v * 1800) as f64, min: v, max: v, secs: 1800 };
                aggs.push(a);
            }
            let qr = crate::proto::QueryResult {
                start: 1_700_000_000,
                step: 1800,
                nb: vals.len(),
                tier: "1m".into(),
                series: vec![crate::proto::SeriesResult { name: "batt.w".into(), scale: 10, aggs }],
            };
            let mut f = Vec::new();
            crate::proto::history_frame(&mut f, &qr, None).unwrap();
            f[5..].to_vec()
        };
        // Pure charging (+24W for 1h) -> 0 kWh and no zoomed cost line.
        zst.on_result(&enc(&[240, 240]));
        assert_eq!(zst.z.kwh, 0.0);
        assert!(zst.z.kwh_charging_only);
        assert!(zst.cost_line(&chg).is_none());
        // Mixed window (0.5h discharging at 10W + 0.5h charging at +24W) -> only 0.005 kWh from discharge.
        zst.on_result(&enc(&[-100, 240]));
        assert!((zst.z.kwh - 0.005).abs() < 1e-6, "{}", zst.z.kwh);
        assert!(!zst.z.kwh_charging_only);
        assert!(zst.cost_line(&dis).unwrap().contains("0.01 kWh"));
    }

    #[test]
    fn rframe_index_and_tracks_push_frame_are_bit_identical_to_linear_path() {
        let cfg = crate::config::Config::default();
        let nb = 16usize;
        let mk_series = |name: &str, scale: u32, vals: Vec<Option<i64>>| {
            let aggs = vals
                .into_iter()
                .map(|v| match v {
                    Some(x) => crate::proto::Agg { n: 1, sum: x as f64, min: x, max: x, secs: 1 },
                    None => crate::proto::Agg::default(),
                })
                .collect();
            crate::proto::SeriesResult { name: name.into(), scale, aggs }
        };

        // Exercise every power branch plus multi-GPU, multi-NIC (ether/wifi/tailscale), and per-core tracks.
        let cases: Vec<(&[u8], Vec<crate::proto::SeriesResult>)> = vec![
            (
                b"os=linux\npower_method=model\nif.eth0=ether\nif.wlan0=wifi\nif.ts0=tailscale\ngpu.g0=RTX 4090\ngpu.g1=RTX 4090\n",
                vec![
                    mk_series("cpu", 10, (0..nb).map(|i| Some(250 + i as i64 * 15)).collect()),
                    mk_series("mem.used", 1, (0..nb).map(|i| Some(8192 + i as i64 * 10)).collect()),
                    mk_series("mem.total", 1, vec![Some(32768); nb]),
                    mk_series("p.sys", 10, (0..nb).map(|i| (i % 3 != 0).then_some(450 + i as i64)).collect()),
                    mk_series("g0.u", 10, (0..nb).map(|i| Some(100 + i as i64 * 5)).collect()),
                    mk_series("g1.u", 10, (0..nb).map(|i| Some(200 + i as i64 * 3)).collect()),
                    mk_series("n.eth0.rx", 1, (0..nb).map(|i| Some(100 + i as i64)).collect()),
                    mk_series("n.eth0.tx", 1, (0..nb).map(|i| Some(50 + i as i64)).collect()),
                    mk_series("n.wlan0.rx", 1, (0..nb).map(|i| Some(20 + i as i64)).collect()),
                    mk_series("n.ts0.rx", 1, vec![Some(9999); nb]),
                    mk_series("c.0", 10, (0..nb).map(|i| Some(100 + i as i64)).collect()),
                    mk_series("c.1", 10, (0..nb).map(|i| (i % 2 == 0).then_some(300 + i as i64)).collect()),
                ],
            ),
            (
                b"os=macos\nif.en0=ether\n",
                vec![
                    mk_series("cpu", 10, vec![Some(300); nb]),
                    mk_series("p.cpu", 10, (0..nb).map(|i| (i % 2 == 0).then_some(80 + i as i64)).collect()),
                    mk_series("p.gpu", 10, vec![Some(25); nb]),
                    mk_series("p.ane", 10, vec![Some(10); nb]),
                    mk_series("p.npu", 10, vec![Some(5); nb]),
                    mk_series("p.dram", 10, vec![Some(15); nb]),
                    mk_series("p.module", 10, (0..nb).map(|i| (i == 3).then_some(120)).collect()),
                    mk_series("p.apu", 10, (0..nb).map(|i| (i == 5).then_some(95)).collect()),
                ],
            ),
            (
                b"os=linux\ngpu.g0=RTX 4090\ngpu.g1=RTX 4090\npower_est=5.0,30.0\npower_est.gpu=10.0\n",
                vec![
                    mk_series("cpu", 10, (0..nb).map(|i| Some(100 + i as i64 * 20)).collect()),
                    mk_series("p.pkg", 10, (0..nb).map(|i| (i < 4).then_some(650)).collect()),
                    mk_series("g0.pw", 10, (0..nb).map(|i| (i < 6).then_some(2200)).collect()),
                    mk_series("g1.pw", 10, (0..nb).map(|i| (i < 2).then_some(1800)).collect()),
                    mk_series("g0.u", 10, vec![Some(400); nb]),
                    mk_series("batt.w", 10, (0..nb).map(|i| Some(if i % 3 == 0 { -120 } else { 180 })).collect()),
                ],
            ),
        ];

        let opt_bits = |x: Option<f64>| x.map(f64::to_bits);
        for (ci, (info_bytes, sres)) in cases.into_iter().enumerate() {
            let mut st_ref = State::new(&cfg);
            let mut st_fast = State::new(&cfg);
            st_ref.info.set(info_bytes);
            st_fast.info.set(info_bytes);
            let dir_entries: Vec<(String, u32)> = sres.iter().map(|s| (s.name.clone(), s.scale)).collect();
            st_ref.dir.set_all(dir_entries.iter().map(|(n, sc)| (n.as_str(), *sc)));
            st_fast.dir.set_all(dir_entries.iter().map(|(n, sc)| (n.as_str(), *sc)));
            st_ref.tracks.sync(&st_ref.dir.names);
            st_fast.tracks.sync(&st_fast.dir.names);

            let qr = crate::proto::QueryResult { start: 1_700_000_000, step: 1, nb, tier: "raw".into(), series: sres };
            let rf = crate::proto::RFrame::from_result(&qr);
            let idx = rf.index();
            let net_series = st_fast.phys_net_series(&idx);

            for i in 0..nb {
                let look = rf.at(i);
                let a = st_ref.derive(&look);
                let b = st_fast.derive_with_net(&idx.at(i), phys_net_at(&net_series, i));
                assert_eq!(opt_bits(a.cpu), opt_bits(b.cpu), "case {ci} bucket {i} cpu");
                assert_eq!(opt_bits(a.ram), opt_bits(b.ram), "case {ci} bucket {i} ram");
                assert_eq!(opt_bits(a.watts), opt_bits(b.watts), "case {ci} bucket {i} watts");
                assert_eq!(opt_bits(a.draw_watts), opt_bits(b.draw_watts), "case {ci} bucket {i} draw_watts");
                assert_eq!((a.watts_charging, a.watts_est), (b.watts_charging, b.watts_est), "case {ci} bucket {i} flags");
                assert_eq!(opt_bits(a.rx), opt_bits(b.rx), "case {ci} bucket {i} rx");
                assert_eq!(opt_bits(a.tx), opt_bits(b.tx), "case {ci} bucket {i} tx");
                for g in 0..MAX_GPUS {
                    assert_eq!(opt_bits(a.gpu[g]), opt_bits(b.gpu[g]), "case {ci} bucket {i} gpu[{g}]");
                }
                st_ref.tracks.push(&look);
            }
            st_fast.tracks.push_frame(&idx, nb);
            assert_eq!(st_ref.tracks.names, st_fast.tracks.names);
            for (ti, (hr, hf)) in st_ref.tracks.hist.iter().zip(&st_fast.tracks.hist).enumerate() {
                assert_eq!(hr.len(), hf.len(), "case {ci} track {ti} len");
                for k in 0..nb {
                    assert_eq!(hr.at(nb, k).map(f32::to_bits), hf.at(nb, k).map(f32::to_bits), "case {ci} track {ti} sample {k}");
                }
            }
        }
    }
}

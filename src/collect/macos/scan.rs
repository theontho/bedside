use super::*;

/// Decode a 4-byte or 8-byte little-endian integer from an IOKit `CFData`
/// property (such as `VRAM,totalMB` or `VRAM,totalsize` on PCI GPUs).
pub(super) fn decode_le_int(bytes: &[u8]) -> Option<i64> {
    match bytes.len() {
        4 => Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64),
        8 => i64::try_from(u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]])).ok(),
        _ => None,
    }
}

/// Decode an IOKit `model` property (often NUL-terminated `CFData` on Intel/AMD
/// PCI GPUs, or `CFString`), falling back to `IOClass` then `"GPU"`.
pub(super) fn decode_ioacc_name(model_str: Option<&str>, model_data: Option<&[u8]>, io_class: &str) -> String {
    let clean = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.replace(['\r', '\n'], " "))
    };
    if let Some(s) = model_str.and_then(clean) {
        return s;
    }
    if let Some(raw) = model_data {
        let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        if let Some(s) = clean(&String::from_utf8_lossy(&raw[..end])) {
            return s;
        }
    }
    clean(io_class).unwrap_or_else(|| "GPU".to_string())
}

/// Map an `IOAccelerator` model name / `IOClass` to the `gpu_series` vendor
/// name (`amd`, `nvidia`, or `other` for Intel/generic accelerators).
pub(super) fn classify_ioacc_vendor(name: &str, io_class: &str) -> &'static str {
    let lo_name = name.to_ascii_lowercase();
    let lo_cls = io_class.to_ascii_lowercase();
    if lo_name.contains("amd") || lo_name.contains("radeon") || lo_cls.contains("amd") || lo_cls.contains("ati") {
        "amd"
    } else if lo_name.contains("nvidia") || lo_name.contains("geforce") || lo_name.contains("quadro") || lo_cls.starts_with("nv") || lo_cls.contains("nvidia") {
        "nvidia"
    } else {
        "other"
    }
}

/// Parse an `IOAccelerator` `PerformanceStatistics` dictionary (as key/value
/// pairs) together with optional static `VRAM,totalMB` / `VRAM,totalsize`
/// properties read from the accelerator or its parent `IOPCIDevice`.
pub(super) fn parse_ioacc_stats<'a>(perf: impl IntoIterator<Item = (&'a str, i64)>, static_vram_mb: Option<i64>, static_vram_bytes: Option<i64>) -> IoAccStats {
    let mut util_dev = None;
    let mut util_act = None;
    let mut util_core = None;
    let mut util_rend = None;
    let mut vram_used = None;
    let mut vram_free = None;
    let mut in_use = None;
    let mut alloc = None;
    let mut perf_vram_mb = None;
    let mut perf_vram_bytes = None;

    for (k, v) in perf {
        match k {
            "Device Utilization %" => util_dev = Some(v),
            "GPU Activity(%)" => util_act = Some(v),
            "Core Utilization %" => util_core = Some(v),
            "Renderer Utilization %" => util_rend = Some(v),
            "vramUsedBytes" => vram_used = Some(v),
            "vramFreeBytes" => vram_free = Some(v),
            "In use system memory" | "inUseSystemMemory" => {
                if in_use.is_none() {
                    in_use = Some(v);
                }
            }
            "Alloc system memory" | "allocSystemMemory" => {
                if alloc.is_none() {
                    alloc = Some(v);
                }
            }
            "VRAM,totalMB" => perf_vram_mb = Some(v),
            "VRAM,totalsize" => perf_vram_bytes = Some(v),
            _ => {}
        }
    }

    let util_pct = util_dev.or(util_act).or(util_core).or(util_rend).filter(|&v| v >= 0).map(|v| v.min(100));
    let mem_total_mib = perf_vram_mb
        .or(static_vram_mb)
        .filter(|&v| v > 0)
        .or_else(|| perf_vram_bytes.or(static_vram_bytes).filter(|&v| v > 0).map(|b| b >> 20).filter(|&m| m > 0))
        .or_else(|| alloc.filter(|&v| v > 0).map(|b| b >> 20).filter(|&m| m > 0));
    let mem_used_mib = vram_used.filter(|&v| v >= 0).map(|b| b >> 20).or_else(|| in_use.filter(|&v| v >= 0).map(|b| b >> 20)).or_else(|| {
        let free_mib = vram_free.filter(|&v| v >= 0)? >> 20;
        let total_mib = mem_total_mib?;
        Some((total_mib - free_mib).max(0))
    });

    IoAccStats { util_pct, mem_used_mib, mem_total_mib }
}

/// Pre-interned `CFString` keys for `IOAccelerator` `PerformanceStatistics`
/// lookups (avoids per-tick `CFDictionaryGetKeysAndValues` + `String` allocs).
pub(super) struct IoAccPerfKeys {
    pub(super) entries: [(&'static str, d::StaticCf); 12],
}

pub(super) fn ioacc_perf_keys() -> &'static IoAccPerfKeys {
    static KEYS: OnceLock<IoAccPerfKeys> = OnceLock::new();
    KEYS.get_or_init(|| IoAccPerfKeys {
        entries: [
            ("Device Utilization %", d::StaticCf::cfstr("Device Utilization %")),
            ("GPU Activity(%)", d::StaticCf::cfstr("GPU Activity(%)")),
            ("Core Utilization %", d::StaticCf::cfstr("Core Utilization %")),
            ("Renderer Utilization %", d::StaticCf::cfstr("Renderer Utilization %")),
            ("vramUsedBytes", d::StaticCf::cfstr("vramUsedBytes")),
            ("vramFreeBytes", d::StaticCf::cfstr("vramFreeBytes")),
            ("In use system memory", d::StaticCf::cfstr("In use system memory")),
            ("inUseSystemMemory", d::StaticCf::cfstr("inUseSystemMemory")),
            ("Alloc system memory", d::StaticCf::cfstr("Alloc system memory")),
            ("allocSystemMemory", d::StaticCf::cfstr("allocSystemMemory")),
            ("VRAM,totalMB", d::StaticCf::cfstr("VRAM,totalMB")),
            ("VRAM,totalsize", d::StaticCf::cfstr("VRAM,totalsize")),
        ],
    })
}

/// Extract integer entries from a `PerformanceStatistics` `CFDictionary` and
/// parse them with [`parse_ioacc_stats`] without heap allocations.
pub(super) fn parse_ioacc_dict(dict: CFTypeRef, static_vram_mb: Option<i64>, static_vram_bytes: Option<i64>) -> Option<IoAccStats> {
    if d::type_of(dict) != d::CFDictionaryGetTypeID() {
        return None;
    }
    let keys = ioacc_perf_keys();
    let mut pairs = [("", 0i64); 12];
    let mut n = 0usize;
    for (name, key) in &keys.entries {
        // SAFETY: dict is a verified CFDictionary.
        if let Some(num) = unsafe { d::dict_i64_raw(dict, key.as_cf()) } {
            pairs[n] = (name, num);
            n += 1;
        }
    }
    Some(parse_ioacc_stats(pairs[..n].iter().copied(), static_vram_mb, static_vram_bytes))
}

pub(super) fn format_ioacc_gpu_info(idx: usize, name: &str, vendor: &str, out: &mut String) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "gpu.g{idx}={name}\ngpu_series.g{idx}={vendor},g{idx}.u,g{idx}.mem,g{idx}.memt,,");
}

impl Mac {
    pub(super) fn init_ioreport_intr(&self, r: d::IOReport, reg: &mut Registry) -> Option<IorIntr> {
        let g = d::cfstr("Interrupt Statistics (by index)");
        // SAFETY: CFString argument; result is +1 (Copy rule).
        let ch0 = Cf::new(unsafe { (r.copy_channels_in_group)(g.ptr(), std::ptr::null(), 0, 0, 0) })?;
        let arr0 = d::dict_get(ch0.ptr(), &self.k.channels);
        if arr0.is_null() {
            return None;
        }
        // SAFETY: ch0 is a CFDictionary; the copy is +1.
        let ch = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), 0, ch0.ptr()) })?;
        // SAFETY: kCFTypeArrayCallBacks is the CF-provided callbacks struct; result is +1.
        let keep = Cf::new(unsafe { d::CFArrayCreateMutable(std::ptr::null(), 0, &d::kCFTypeArrayCallBacks) })?;
        let mut nbuf = [0u8; 256];
        let mut kept = 0usize;
        d::for_each_array_item(arr0, |it| {
            // SAFETY: `it` is a channel dictionary from `arr0` (borrowed).
            let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
            if is_first_level_intr_channel(name) {
                // SAFETY: `keep` is a mutable CFArray retaining its values.
                unsafe { d::CFArrayAppendValue(keep.ptr(), it) };
                kept += 1;
            }
        });
        if kept == 0 {
            return None;
        }
        // SAFETY: `ch` is a mutable CFDictionary with CFType callbacks.
        unsafe { d::CFDictionarySetValue(ch.ptr(), self.k.channels.ptr(), keep.ptr()) };
        let mut subbed: CFTypeRef = std::ptr::null();
        // SAFETY: ch is a channel dictionary; subbed is a valid out-pointer (+1 on success).
        let sub = unsafe { (r.create_subscription)(std::ptr::null(), ch.ptr(), &mut subbed, 0, std::ptr::null()) };
        let _subbed = Cf::new(subbed);
        if sub.is_null() {
            return None;
        }
        Some(IorIntr { r, sub, chans: ch, _subbed, prev: None, prev_ns: 0, items: Vec::new(), id: reg.add("intr", 1) })
    }

    pub(super) fn init_ioreport(&self, dvfs: DvfsTables) -> Option<Ior> {
        let r = d::IOReport::load()?;
        let mut groups: Vec<(&str, Option<&str>)> = vec![
            ("Energy Model", None),
            ("GPU Stats", Some("GPU Performance States")),
            ("SoC Stats", Some("Device States")),
            ("AMC Stats", Some("Perf Counters")),
            ("PMP", Some("DCS BW")),
        ];
        if !dvfs.ecpu.is_empty() || !dvfs.pcpu.is_empty() {
            groups.push(("CPU Stats", Some("CPU Complex Performance States")));
            if self.n_s > 0 && !dvfs.pcpu.is_empty() {
                groups.push(("CPU Stats", Some("CPU Core Performance States")));
            }
        }
        let mut all: Option<Cf> = None;
        let merge_group = |all: &mut Option<Cf>, g: &str, sub: Option<&str>| {
            let (g, sub) = (d::cfstr(g), sub.map(d::cfstr));
            let subp = sub.as_ref().map_or(std::ptr::null(), Cf::ptr);
            // SAFETY: CFString arguments; the result is +1 (Copy rule).
            let Some(ch) = Cf::new(unsafe { (r.copy_channels_in_group)(g.ptr(), subp, 0, 0, 0) }) else { return };
            match all {
                // SAFETY: ch is a CFDictionary; the copy is +1.
                None => *all = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), d::CFDictionaryGetCount(ch.ptr()), ch.ptr()) }),
                // SAFETY: both are IOReport channel dictionaries; `a` is mutable.
                Some(a) => unsafe { (r.merge_channels)(a.ptr(), ch.ptr(), std::ptr::null()) },
            }
        };
        for (g, sub) in groups {
            merge_group(&mut all, g, sub);
        }
        let mut all = all?;
        // Detect whether Energy Model exposes CPU / GPU / ANE energy directly (M1–M5),
        // and whether SoC Stats / Device States exposes video encode/decode (M2+).
        // On M6 (`pmgr2,arch`), Energy Model omits CPU Energy and ANE, so merge `PMP` / `Energy`
        // and enable `macos-helper` `R` polling. On M1-family SoCs where `SoC Stats` / `Device
        // States` is absent, merge `PMP` for `AVE*`/`AVD*` floor residency (`ane.u` stays
        // intentionally omitted on M1–M5 because `Cluster Power States / ANE0` only reflects
        // power-gate wake state, not compute utilization; see docs/PLATFORM-SUPPORT.md).
        let (mut has_em_cpu, mut has_em_gpu, mut has_em_ane) = (false, false, false);
        let (mut has_dev_enc, mut has_dev_dec) = (false, false);
        let (mut gbuf, mut sgbuf, mut nbuf) = ([0u8; 256], [0u8; 256], [0u8; 256]);
        let arr0 = d::dict_get(all.ptr(), &self.k.channels);
        if !arr0.is_null() {
            d::for_each_array_item(arr0, |it| {
                // SAFETY: it is an IOReport channel dictionary; Get rule (borrowed).
                let grp = d::to_str(unsafe { (r.channel_get_group)(it) }, &mut gbuf);
                // SAFETY: as above.
                let sgrp = d::to_str(unsafe { (r.channel_get_sub_group)(it) }, &mut sgbuf);
                // SAFETY: as above.
                let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
                if grp == "SoC Stats" && sgrp == "Device States" {
                    match classify_soc_device(name) {
                        Some(ChanKind::MediaEnc) => has_dev_enc = true,
                        Some(ChanKind::MediaDec) => has_dev_dec = true,
                        _ => {}
                    }
                    return;
                }
                if grp != "Energy Model" {
                    return;
                }
                if name == "CPU Energy" {
                    has_em_cpu = true;
                } else if name == "GPU Energy" || name == "GPU0" {
                    has_em_gpu = true;
                } else if name.starts_with("ANE") && !name.contains("DTL") {
                    has_em_ane = true;
                }
            });
        }
        let want_pmp_cpu = !has_em_cpu;
        let want_pmp_gpu = !has_em_gpu;
        let need_helper_power = !has_em_cpu || !has_em_ane;
        let want_pmp_enc = !has_dev_enc;
        let want_pmp_dec = !has_dev_dec;
        if want_pmp_enc || want_pmp_dec {
            let mut opt = Some(all);
            merge_group(&mut opt, "PMP", None);
            all = opt?;
        } else if want_pmp_cpu || want_pmp_gpu {
            let mut opt = Some(all);
            merge_group(&mut opt, "PMP", Some("Energy"));
            all = opt?;
        }
        // Subscribe only to the channels we read: sampling cost scales with
        // the channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
        // Always keep `PMP / DCS BW` alongside `AMC Stats / Perf Counters / DCS`
        // because M6 exposes `AMC Stats` in the catalog but silently rejects it
        // from unprivileged subscriptions (`sample_power` still prefers AMC when
        // it delivers bytes).
        // SAFETY: all is a CFDictionary; the copy is +1.
        let ch = Cf::new(unsafe { d::CFDictionaryCreateMutableCopy(std::ptr::null(), 0, all.ptr()) })?;
        let arr = d::dict_get(all.ptr(), &self.k.channels);
        if !arr.is_null() {
            // SAFETY: kCFTypeArrayCallBacks is the CF-provided callbacks struct; result is +1.
            let keep = Cf::new(unsafe { d::CFArrayCreateMutable(std::ptr::null(), 0, &d::kCFTypeArrayCallBacks) })?;
            d::for_each_array_item(arr, |it| {
                // SAFETY: it is an IOReport channel dictionary; Get rule (borrowed).
                let grp = d::to_str(unsafe { (r.channel_get_group)(it) }, &mut gbuf);
                // SAFETY: as above.
                let sgrp = d::to_str(unsafe { (r.channel_get_sub_group)(it) }, &mut sgbuf);
                // SAFETY: as above.
                let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
                let kind = classify_channel(grp, sgrp, name);
                let ok = match kind {
                    ChanKind::Skip => false,
                    ChanKind::PmpCpu => want_pmp_cpu,
                    ChanKind::PmpGpu => want_pmp_gpu,
                    ChanKind::PmpMediaEnc => want_pmp_enc,
                    ChanKind::PmpMediaDec => want_pmp_dec,
                    ChanKind::CpuDvfsS | ChanKind::CpuDvfsM => self.n_s > 0,
                    _ => true,
                };
                if ok {
                    // SAFETY: keep is a mutable CFArray retaining its values.
                    unsafe { d::CFArrayAppendValue(keep.ptr(), it) };
                }
            });
            // SAFETY: ch is a mutable CFDictionary with CFType callbacks.
            unsafe { d::CFDictionarySetValue(ch.ptr(), self.k.channels.ptr(), keep.ptr()) };
        }
        let mut subbed: CFTypeRef = std::ptr::null();
        // SAFETY: ch is a channel dictionary; subbed is a valid out-pointer (+1 on success).
        let sub = unsafe { (r.create_subscription)(std::ptr::null(), ch.ptr(), &mut subbed, 0, std::ptr::null()) };
        let _subbed = Cf::new(subbed);
        if sub.is_null() {
            return None;
        }
        // Derive capability flags from the channels the kernel actually subscribed
        // (omitting channels rejected unprivileged, e.g. `AMC Stats` on M6).
        let (mut has_cpu_e_dvfs, mut has_cpu_p_dvfs, mut has_cpu_s_dvfs) = (false, false, false);
        let (mut has_ane_dev, mut has_media_enc, mut has_media_dec, mut has_mem_bw) = (false, false, false, false);
        let sub_arr = _subbed.as_ref().map_or(std::ptr::null(), |s| d::dict_get(s.ptr(), &self.k.channels));
        let check_arr = if !sub_arr.is_null() { sub_arr } else { d::dict_get(ch.ptr(), &self.k.channels) };
        if !check_arr.is_null() {
            d::for_each_array_item(check_arr, |it| {
                // SAFETY: it is an IOReport channel dictionary; Get rule (borrowed).
                let grp = d::to_str(unsafe { (r.channel_get_group)(it) }, &mut gbuf);
                // SAFETY: as above.
                let sgrp = d::to_str(unsafe { (r.channel_get_sub_group)(it) }, &mut sgbuf);
                // SAFETY: as above.
                let name = d::to_str(unsafe { (r.channel_get_channel_name)(it) }, &mut nbuf);
                match classify_channel(grp, sgrp, name) {
                    ChanKind::CpuDvfsE => has_cpu_e_dvfs = true,
                    ChanKind::CpuDvfsP | ChanKind::CpuDvfsM => has_cpu_p_dvfs = true,
                    ChanKind::CpuDvfsS => has_cpu_s_dvfs = true,
                    ChanKind::AneDev => has_ane_dev = true,
                    ChanKind::MediaEnc | ChanKind::PmpMediaEnc => has_media_enc = true,
                    ChanKind::MediaDec | ChanKind::PmpMediaDec => has_media_dec = true,
                    ChanKind::PmpMemBw | ChanKind::AmcMemBw => has_mem_bw = true,
                    _ => {}
                }
            });
        }
        Some(Ior {
            r,
            sub,
            chans: ch,
            _subbed,
            prev: None,
            prev_ns: 0,
            items: Vec::new(),
            slots: Vec::new(),
            dvfs,
            need_helper_power,
            has_cpu_e_dvfs,
            has_cpu_p_dvfs,
            has_cpu_s_dvfs,
            has_ane_dev,
            has_media_enc,
            has_media_dec,
            has_mem_bw,
        })
    }

    pub(super) fn init_temps(&mut self, reg: &mut Registry) -> Option<Temps> {
        let h = d::Hid::load()?;
        // SAFETY: default allocator; result is +1.
        let client = Cf::new(unsafe { (h.client_create)(std::ptr::null()) })?;
        // SAFETY: CF-provided callback structs; result is +1.
        let matching =
            Cf::new(unsafe { d::CFDictionaryCreateMutable(std::ptr::null(), 0, &d::kCFTypeDictionaryKeyCallBacks, &d::kCFTypeDictionaryValueCallBacks) })?;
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
        // M2+ eACC/pACC MTR sensors are deduplicated and sorted by (cluster, sensor)
        // so they map deterministically to per-core `t.c.N` while also feeding `t.cpu`.
        let mut named = Vec::new();
        d::for_each_array_item(services.ptr(), |s| {
            // SAFETY: s is an IOHIDServiceClient; result is +1.
            if let Some(p) = Cf::new(unsafe { (h.service_copy_property)(s, self.k.product.ptr()) }) {
                named.push((d::to_string(p.ptr()), s));
            }
        });
        let HidTempSet { mtr_e, mtr_p, mut list, hid_has_mtr } = classify_hid_services(named);
        self.hid_has_mtr = hid_has_mtr;
        let mut cpu_count = list.iter().filter(|(_, k)| *k == TempKind::Cpu).count();
        let (e_cpus, p_cpus) = map_core_sensors(mtr_e.len(), mtr_p.len(), self.n_e, self.ncores);
        let mut mtr_cores = Vec::new();
        for (cpu, &(_, svc)) in e_cpus.iter().zip(&mtr_e).chain(p_cpus.iter().zip(&mtr_p)) {
            let slot = self.core_temp_ids.len();
            self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
            self.core_temp_last.push(None);
            mtr_cores.push((svc, slot));
        }
        // Any excess MTR sensors beyond core count still feed `t.cpu` max.
        for &(_, svc) in mtr_e.iter().skip(e_cpus.len()).chain(mtr_p.iter().skip(p_cpus.len())) {
            if cpu_count >= 6 || list.len() == MAX_TEMPS {
                break;
            }
            cpu_count += 1;
            list.push((svc, TempKind::Cpu));
        }
        Some(Temps { h, _client: client, _services: services, list, mtr_cores })
    }

    /// Discover interfaces, disks, and Bluetooth HID peripherals (startup and every 60 s).
    pub(super) fn scan(&mut self, reg: &mut Registry) {
        self.scan_nets(reg);
        self.scan_disks(reg);
        self.bt_batts = d::read_bt_batteries();
    }

    pub(super) fn scan_nets(&mut self, reg: &mut Registry) {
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
            let (mut bbuf, mut tbuf) = ([0u8; 256], [0u8; 256]);
            d::for_each_array_item(all.ptr(), |ifc| {
                // SAFETY: ifc is an SCNetworkInterface; both getters follow the Get rule.
                let (bsd, ty) = unsafe { (d::to_str((sc.get_bsd_name)(ifc), &mut bbuf), d::to_str((sc.get_type)(ifc), &mut tbuf)) };
                if bsd.is_empty() {
                    return;
                }
                if ty == "IEEE80211" && wifi.len() < MAX_NETS {
                    wifi.push(bsd.to_owned());
                } else if ty == "Ethernet" && ether.len() < MAX_NETS {
                    ether.push(bsd.to_owned());
                }
            });
        }
        let (ts_name, tunnels) = tunnels();
        for n in &mut self.nets {
            n.seen = false;
        }
        let mut vpns = self.nets.iter().filter(|n| n.kind == "vpn").count();
        let mut full = None;
        d::for_each_if_mib(&mut self.ifbuf, |e| {
            // only interfaces that are up and have carried traffic
            if e.flags & 1 == 0 || (e.ibytes == 0 && e.obytes == 0) {
                return;
            }
            let Ok(name) = std::str::from_utf8(e.name) else { return };
            let kind = if ts_name.as_deref() == Some(name) {
                "tailscale"
            } else if wifi.iter().any(|w| w == name) {
                "wifi"
            } else if ether.iter().any(|w| w == name) {
                "ether"
            } else if tunnels.iter().any(|t| t == name) {
                "vpn"
            } else {
                return;
            };
            let Some(index) = d::name_to_index(e.name) else { return };
            if let Some(n) = self.nets.iter_mut().find(|n| n.name == name) {
                n.seen = true;
                n.index = index;
                // a utunN goes from one VPN program to another
                n.kind = kind;
                return;
            }
            if self.nets.len() == MAX_NETS || (kind == "vpn" && vpns == MAX_VPNS) {
                full = Some(if kind == "vpn" { MAX_VPNS } else { MAX_NETS });
                return;
            }
            vpns += usize::from(kind == "vpn");
            let ids = super::super::net_ids(reg, name);
            let detail = matches!(kind, "ether" | "wifi").then(|| MAC_NET_DETAIL.map(|k| reg.add(&format!("n.{name}.{k}"), 100)));
            self.nets.push(Net { name: name.to_owned(), kind, index, ids, prev: None, detail, prev_detail: None, err_held: [None; 3], seen: true });
        });
        if let Some(max) = full {
            self.truncate("interfaces", max);
        }
    }

    /// Note, and log the first time, that only `max` of something are recorded.
    pub(super) fn truncate(&mut self, what: &'static str, max: usize) {
        if !self.truncated.contains(&what) {
            crate::elog!("this machine has more {what} than the {max} bedside records; the rest are left out");
            self.truncated.push(what);
        }
    }

    pub(super) fn scan_disks(&mut self, reg: &mut Registry) {
        let mut iter: io_object_t = 0;
        // SAFETY: literal class name; matching dict consumed; iter is a valid out-pointer.
        if unsafe { d::IOServiceGetMatchingServices(0, d::IOServiceMatching(c"IOBlockStorageDriver".as_ptr()), &mut iter) } != 0 {
            return;
        }
        for dk in &mut self.disks {
            dk.seen = false;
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
                if self.disks[i].obj != 0 && d::IOObjectIsEqualTo(self.disks[i].obj, obj) != 0 {
                    self.disks[i].seen = true;
                    d::IOObjectRelease(obj);
                } else if self.is_virtual(obj) {
                    d::IOObjectRelease(obj);
                } else {
                    // that disk went away and another took its name: keep the series
                    let dk = &mut self.disks[i];
                    if dk.obj != 0 {
                        d::IOObjectRelease(dk.obj);
                    }
                    dk.obj = obj;
                    dk.prev = None;
                    dk.prev_io = None;
                    dk.seen = true;
                }
                continue;
            }
            // physical disks only: skip disk images ("Virtual Interface") and idle readers
            if self.is_virtual(obj) || !self.disk_has_io(obj) {
                d::IOObjectRelease(obj);
                continue;
            }
            if self.disks.len() == MAX_DISKS {
                d::IOObjectRelease(obj);
                self.truncate("disks", MAX_DISKS);
                continue;
            }
            let ids = super::super::disk_ids(reg, &nm);
            let io_ids = [("rio", 10), ("wio", 10), ("await", 100)].map(|(k, scale)| reg.add(&format!("d.{nm}.{k}"), scale));
            self.disks.push(Disk { name: nm, obj, ids, io_ids, prev: None, prev_io: None, seen: true });
        }
        d::IOObjectRelease(iter);
        // Release handles for disconnected external disks so sample_disk skips them.
        for dk in &mut self.disks {
            if !dk.seen && dk.obj != 0 {
                d::IOObjectRelease(dk.obj);
                dk.obj = 0;
                dk.prev = None;
                dk.prev_io = None;
            }
        }
    }

    pub(super) fn is_virtual(&self, obj: io_object_t) -> bool {
        // SAFETY: obj is live; plane literal; key is a CFString; result is +1.
        // Options 3 = kIORegistryIterateRecursively | kIORegistryIterateParents.
        let pc = unsafe { d::IORegistryEntrySearchCFProperty(obj, c"IOService".as_ptr(), self.k.protocol.ptr(), std::ptr::null(), 3) };
        let Some(pc) = Cf::new(pc) else { return false };
        d::to_str(d::dict_get(pc.ptr(), &self.k.interconnect), &mut [0; 256]) == "Virtual Interface"
    }

    pub(super) fn disk_has_io(&self, obj: io_object_t) -> bool {
        self.disk_stats(obj).is_some_and(|st| st[0] + st[1] > 0)
    }

    pub(super) fn disk_stats(&self, obj: io_object_t) -> Option<[u64; 5]> {
        let p = d::io_property(obj, &self.k.stats)?;
        if d::type_of(p.ptr()) != d::CFDictionaryGetTypeID() {
            return None;
        }
        // SAFETY: p.ptr() is a verified CFDictionary.
        let get = |k: &Cf| unsafe { d::dict_i64_raw(p.ptr(), k) }.unwrap_or(0).max(0) as u64;
        Some([get(&self.k.bytes_r), get(&self.k.bytes_w), get(&self.k.time_r) + get(&self.k.time_w), get(&self.k.ops_r), get(&self.k.ops_w)])
    }

    // ------------------------------------------------------------ sampling
}

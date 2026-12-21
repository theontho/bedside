//! Generic Windows GPU collector via dynamically loaded DXGI (`dxgi.dll`) and
//! D3DKMT (`gdi32.dll`), with zero external crates and no administrator rights.
//!
//! Used for AMD, Intel and virtual GPUs (and NVIDIA GPUs when `nvml.dll` is
//! unavailable), exposing adapter name, dedicated/shared VRAM (`gN.mem`,
//! `gN.memt`), and engine utilization (`gN.u`) while skipping software
//! renderers (Microsoft Basic Render Driver) and deduplicating adapters
//! already reported by NVML.
#![cfg_attr(not(windows), allow(dead_code))]

use std::ffi::c_void;

pub(crate) const VENDOR_NVIDIA: u32 = 0x10DE;
pub(crate) const VENDOR_AMD: u32 = 0x1002;
pub(crate) const VENDOR_INTEL: u32 = 0x8086;
pub(crate) const VENDOR_MICROSOFT: u32 = 0x1414;
pub(crate) const DEVICE_MS_BASIC_RENDER: u32 = 0x008C;

pub(crate) const DXGI_ADAPTER_FLAG_REMOTE: u32 = 1;
pub(crate) const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;

pub(crate) const D3DKMT_QUERYSTATISTICS_ADAPTER: u32 = 0;
pub(crate) const D3DKMT_QUERYSTATISTICS_SEGMENT: u32 = 3;
pub(crate) const D3DKMT_QUERYSTATISTICS_NODE: u32 = 5;

pub(crate) const KMTQAITYPE_ADAPTERADDRESS: u32 = 6;
pub(crate) const KMTQAITYPE_ADAPTERTYPE: u32 = 15;
pub(crate) const D3DKMT_ADAPTERTYPE_SOFTWARE_DEVICE: u32 = 1 << 2;

const MAX_ENUM_ADAPTERS: u32 = 64;
const MAX_SEGMENTS: u32 = 64;
const MAX_NODES: u32 = 64;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

/// `IDXGIFactory1` (`{770aae78-f26f-4dba-a829-253c83d1b387}`).
pub(crate) const IID_IDXGIFACTORY1: Guid = Guid { d1: 0x770a_ae78, d2: 0xf26f, d3: 0x4dba, d4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87] };

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Luid {
    pub low_part: u32,
    pub high_part: i32,
}

impl Luid {
    pub(crate) fn as_u64(self) -> u64 {
        ((self.high_part as u32 as u64) << 32) | u64::from(self.low_part)
    }
}

/// `DXGI_ADAPTER_DESC1` from `dxgi.h`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct DxgiAdapterDesc1 {
    pub description: [u16; 128],
    pub vendor_id: u32,
    pub device_id: u32,
    pub sub_sys_id: u32,
    pub revision: u32,
    pub dedicated_video_memory: usize,
    pub dedicated_system_memory: usize,
    pub shared_system_memory: usize,
    pub adapter_luid: Luid,
    pub flags: u32,
}

/// `IDXGIFactory1Vtbl` from `dxgi.h` (slots 0..=13).
#[repr(C)]
pub(crate) struct IDXGIFactory1Vtbl {
    pub query_interface: *const c_void,
    pub add_ref: *const c_void,
    pub release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub set_private_data: *const c_void,
    pub set_private_data_interface: *const c_void,
    pub get_private_data: *const c_void,
    pub get_parent: *const c_void,
    pub enum_adapters: *const c_void,
    pub make_window_association: *const c_void,
    pub get_window_association: *const c_void,
    pub create_swap_chain: *const c_void,
    pub create_software_adapter: *const c_void,
    pub enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32,
    pub is_current: *const c_void,
}

/// `IDXGIAdapter1Vtbl` from `dxgi.h` (slots 0..=10).
#[repr(C)]
pub(crate) struct IDXGIAdapter1Vtbl {
    pub query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    pub add_ref: *const c_void,
    pub release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub set_private_data: *const c_void,
    pub set_private_data_interface: *const c_void,
    pub get_private_data: *const c_void,
    pub get_parent: *const c_void,
    pub enum_outputs: *const c_void,
    pub get_desc: *const c_void,
    pub check_interface_support: *const c_void,
    pub get_desc1: unsafe extern "system" fn(*mut c_void, *mut DxgiAdapterDesc1) -> i32,
}

/// `D3DKMT_QUERYSTATISTICS` from `d3dkmthk.h` (exact 64-bit size `0x328` = 808 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct D3dkmtQueryStatistics {
    pub query_type: u32,
    pub adapter_luid: Luid,
    pub h_process: *mut c_void,
    /// `D3DKMT_QUERYSTATISTICS_RESULT` union (`0x308` = 776 bytes, 8-aligned).
    pub query_result: [u64; 97],
    /// Trailing query selector union (`QuerySegment.SegmentId` / `QueryNode.NodeId`).
    pub query_id: u32,
}

impl D3dkmtQueryStatistics {
    pub(crate) fn new(query_type: u32, adapter_luid: Luid, query_id: u32) -> Self {
        Self { query_type, adapter_luid, h_process: std::ptr::null_mut(), query_result: [0; 97], query_id }
    }
}

/// Leading fields of `D3DKMT_QUERYSTATISTICS_ADAPTER_INFORMATION`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct D3dkmtAdapterInfoHead {
    pub nb_segments: u32,
    pub node_count: u32,
    pub vid_pn_source_count: u32,
}

/// Leading fields of `D3DKMT_QUERYSTATISTICS_SEGMENT_INFORMATION` (Win8+ / WDDM 1.2+).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct D3dkmtSegmentInfoHead {
    pub commit_limit: u64,
    pub bytes_committed: u64,
    pub bytes_resident: u64,
    pub total_bytes_evicted: u64,
    pub allocs_committed: u32,
    pub allocs_resident: u32,
    pub aperture: u32,
}

/// Leading fields of `D3DKMT_QUERYSTATISTICS_NODE_INFORMATION` (`GlobalInformation`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct D3dkmtNodeInfoHead {
    /// Cumulative node execution time in 100-nanosecond units.
    pub running_time: i64,
    pub context_switch: u32,
}

/// `D3DKMT_OPENADAPTERFROMLUID` from `d3dkmthk.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct D3dkmtOpenAdapterFromLuid {
    pub adapter_luid: Luid,
    pub h_adapter: u32,
}

/// `D3DKMT_CLOSEADAPTER` from `d3dkmthk.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct D3dkmtCloseAdapter {
    pub h_adapter: u32,
}

/// `D3DKMT_QUERYADAPTERINFO` from `d3dkmthk.h`.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct D3dkmtQueryAdapterInfo {
    pub h_adapter: u32,
    pub query_type: u32,
    pub private_driver_data: *mut c_void,
    pub private_driver_data_size: u32,
}

/// `D3DKMT_ADAPTERADDRESS` from `d3dkmthk.h`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct D3dkmtAdapterAddress {
    pub bus_number: u32,
    pub device_number: u32,
    pub function_number: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<Guid>() == 16);
    assert!(std::mem::size_of::<Luid>() == 8);
    assert!(std::mem::size_of::<DxgiAdapterDesc1>() == 312);
    assert!(std::mem::offset_of!(DxgiAdapterDesc1, vendor_id) == 256);
    assert!(std::mem::offset_of!(DxgiAdapterDesc1, device_id) == 260);
    assert!(std::mem::offset_of!(DxgiAdapterDesc1, dedicated_video_memory) == 272);
    assert!(std::mem::offset_of!(DxgiAdapterDesc1, dedicated_system_memory) == 280);
    assert!(std::mem::offset_of!(DxgiAdapterDesc1, shared_system_memory) == 288);
    assert!(std::mem::offset_of!(DxgiAdapterDesc1, adapter_luid) == 296);
    assert!(std::mem::offset_of!(DxgiAdapterDesc1, flags) == 304);

    assert!(std::mem::size_of::<D3dkmtQueryStatistics>() == 0x328);
    assert!(std::mem::offset_of!(D3dkmtQueryStatistics, query_type) == 0);
    assert!(std::mem::offset_of!(D3dkmtQueryStatistics, adapter_luid) == 4);
    assert!(std::mem::offset_of!(D3dkmtQueryStatistics, h_process) == 16);
    assert!(std::mem::offset_of!(D3dkmtQueryStatistics, query_result) == 24);
    assert!(std::mem::offset_of!(D3dkmtQueryStatistics, query_id) == 0x320);

    assert!(std::mem::offset_of!(D3dkmtSegmentInfoHead, commit_limit) == 0);
    assert!(std::mem::offset_of!(D3dkmtSegmentInfoHead, bytes_committed) == 8);
    assert!(std::mem::offset_of!(D3dkmtSegmentInfoHead, bytes_resident) == 16);
    assert!(std::mem::offset_of!(D3dkmtSegmentInfoHead, total_bytes_evicted) == 24);
    assert!(std::mem::offset_of!(D3dkmtSegmentInfoHead, aperture) == 40);
    assert!(std::mem::size_of::<D3dkmtSegmentInfoHead>() <= 6 * 8);

    assert!(std::mem::offset_of!(D3dkmtNodeInfoHead, running_time) == 0);
    assert!(std::mem::size_of::<D3dkmtNodeInfoHead>() <= 2 * 8);

    assert!(std::mem::size_of::<D3dkmtOpenAdapterFromLuid>() == 12);
    assert!(std::mem::size_of::<D3dkmtCloseAdapter>() == 4);
    assert!(std::mem::size_of::<D3dkmtQueryAdapterInfo>() == 24);
    assert!(std::mem::offset_of!(D3dkmtQueryAdapterInfo, private_driver_data) == 8);
    assert!(std::mem::offset_of!(D3dkmtQueryAdapterInfo, private_driver_data_size) == 16);
    assert!(std::mem::size_of::<D3dkmtAdapterAddress>() == 12);
};

// ---------------------------------------------------------------- pure logic

/// Vendor name for `gpu_series.<p>` from PCI vendor ID.
pub(crate) fn vendor_name(vendor_id: u32) -> &'static str {
    match vendor_id {
        VENDOR_NVIDIA => "nvidia",
        VENDOR_AMD => "amd",
        VENDOR_INTEL => "intel",
        _ => "other",
    }
}

/// True when a DXGI adapter is a software or remote renderer (such as
/// Microsoft Basic Render Driver) and should not be reported as a GPU.
pub(crate) fn is_software_adapter(vendor_id: u32, device_id: u32, flags: u32, adapter_type: Option<u32>, name: &str) -> bool {
    if (flags & (DXGI_ADAPTER_FLAG_SOFTWARE | DXGI_ADAPTER_FLAG_REMOTE)) != 0 {
        return true;
    }
    if vendor_id == VENDOR_MICROSOFT && device_id == DEVICE_MS_BASIC_RENDER {
        return true;
    }
    if adapter_type.is_some_and(|t| (t & D3DKMT_ADAPTERTYPE_SOFTWARE_DEVICE) != 0) {
        return true;
    }
    name.trim().to_ascii_lowercase().starts_with("microsoft basic render driver")
}

/// True when a DXGI adapter is already covered: either its LUID was already
/// seen in this DXGI enumeration, or NVML is active and already reports it
/// (by exact PCI `(bus, device)` when both sides provide PCI addresses, falling
/// back to NVIDIA vendor ID `0x10DE` only when PCI addresses are unavailable).
pub(crate) fn is_duplicate_adapter(vendor_id: u32, luid: u64, pci: Option<(u32, u32)>, seen_luids: &[u64], nvml_active: bool, nvml_pci: &[(u32, u32)]) -> bool {
    if seen_luids.contains(&luid) {
        return true;
    }
    if !nvml_active {
        return false;
    }
    if let Some((bus, dev)) = pci
        && (bus != 0 || dev != 0)
        && !nvml_pci.is_empty()
    {
        return nvml_pci.contains(&(bus, dev));
    }
    vendor_id == VENDOR_NVIDIA
}

/// Trim and bound a DXGI adapter description to 63 UTF-8 bytes.
pub(crate) fn clean_adapter_name(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return "GPU".into();
    }
    crate::sys::str_prefix(s, 63).to_string()
}

/// Summed D3DKMT memory segments across an adapter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SegmentTotals {
    pub dedicated_used: u64,
    pub dedicated_limit: u64,
    pub dedicated_count: u32,
    pub shared_used: u64,
    pub shared_limit: u64,
    pub shared_count: u32,
}

impl SegmentTotals {
    pub(crate) fn add_segment(&mut self, commit_limit: u64, bytes_committed: u64, aperture: bool) {
        if aperture {
            self.shared_used = self.shared_used.saturating_add(bytes_committed);
            self.shared_limit = self.shared_limit.saturating_add(commit_limit);
            self.shared_count = self.shared_count.saturating_add(1);
        } else {
            self.dedicated_used = self.dedicated_used.saturating_add(bytes_committed);
            self.dedicated_limit = self.dedicated_limit.saturating_add(commit_limit);
            self.dedicated_count = self.dedicated_count.saturating_add(1);
        }
    }
}

/// Choose which D3DKMT segment indices to poll on subsequent samples.
///
/// WDDM segment aperture flags are static driver properties. When a discrete
/// GPU (`dedicated_total_desc > 0`) exposes dedicated segments
/// (`aperture == 0`), `resolve_vram` ignores aperture/shared segments, so we
/// only need to query the dedicated bitmask. Otherwise poll all `0..nb_segments`.
pub(crate) fn select_segment_mask(dedicated_total_desc: u64, nb_segments: u32, valid_mask: u64, aperture_mask: u64) -> u64 {
    let n = nb_segments.min(MAX_SEGMENTS);
    let all_mask = if n == 0 {
        0
    } else if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    };
    let all_probed = (valid_mask & all_mask) == all_mask;
    let dedicated_mask = valid_mask & !aperture_mask & all_mask;
    if dedicated_total_desc > 0 && all_probed && dedicated_mask != 0 { dedicated_mask } else { all_mask }
}

/// Resolve `(mem_used_bytes, mem_total_bytes)` from DXGI adapter descriptor
/// sizes and system-wide D3DKMT segment totals. (`IDXGIAdapter3::QueryVideoMemoryInfo`
/// is per-process, not adapter-wide, so when D3DKMT segment queries are unavailable
/// `mem_used` stays `None` while `mem_total` still comes from the adapter descriptor.)
pub(crate) fn resolve_vram(dedicated_total_desc: u64, shared_total_desc: u64, segs: Option<SegmentTotals>) -> (Option<u64>, Option<u64>) {
    if dedicated_total_desc > 0 {
        if let Some(s) = segs {
            if s.dedicated_count > 0 {
                return (Some(s.dedicated_used), Some(dedicated_total_desc));
            }
            if s.shared_count > 0 {
                return (Some(s.shared_used), Some(shared_total_desc.max(dedicated_total_desc)));
            }
        }
        return (None, Some(dedicated_total_desc));
    }

    if let Some(s) = segs {
        if s.dedicated_count > 0 && s.dedicated_limit > 0 {
            return (Some(s.dedicated_used), Some(s.dedicated_limit));
        }
        if s.shared_count > 0 {
            let total = if shared_total_desc > 0 { shared_total_desc } else { s.shared_limit };
            return (Some(s.shared_used), (total > 0).then_some(total));
        }
    }
    (None, (shared_total_desc > 0).then_some(shared_total_desc))
}

/// Compute overall GPU utilization % from per-node cumulative `RunningTime`
/// counters (100-nanosecond units) over `dt_s` seconds, taking the busiest
/// engine (as Windows Task Manager does). Each node entry is `Option<i64>` so
/// failed queries are skipped rather than recorded as a bogus zero baseline.
pub(crate) fn node_utilization_pct(prev_100ns: &[Option<i64>], cur_100ns: &[Option<i64>], dt_s: f64) -> Option<u32> {
    if dt_s <= 0.0 || !dt_s.is_finite() || cur_100ns.is_empty() || prev_100ns.len() != cur_100ns.len() {
        return None;
    }
    let dt_100ns = dt_s * 10_000_000.0;
    let mut max_pct = 0.0_f64;
    let mut any_valid = false;
    for (&p, &c) in prev_100ns.iter().zip(cur_100ns) {
        if let (Some(p), Some(c)) = (p, c)
            && c >= p
        {
            any_valid = true;
            let pct = ((c - p) as f64 / dt_100ns * 100.0).clamp(0.0, 100.0);
            if pct > max_pct {
                max_pct = pct;
            }
        }
    }
    any_valid.then(|| max_pct.round() as u32)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GenericGpuStats {
    pub util: Option<u32>,
    pub mem_used: Option<u64>,
    pub mem_total: Option<u64>,
}

/// The 14 NVML series suffixes for `gN.*`, in the same order and scale as
/// Linux (`docs/PROTOCOL.md`): `pw` has scale 10, all others scale 1.
pub(crate) const NVML_SERIES: [(&str, u32); 14] = [
    ("u", 1),
    ("mu", 1),
    ("mem", 1),
    ("memt", 1),
    ("pw", 10),
    ("pl", 1),
    ("t", 1),
    ("sm", 1),
    ("mclk", 1),
    ("thr", 1),
    ("fan", 1),
    ("ps", 1),
    ("enc", 1),
    ("dec", 1),
];

/// How a GPU not known to NVML is recognised after the adapters are listed
/// anew: by its name, and its place among those of the same name.
pub(crate) fn generic_id(names: &[&str], k: usize) -> String {
    format!("{}#{}", names[k], names[..k].iter().filter(|n| **n == names[k]).count())
}

/// Register the 14 NVML series for `g{idx}.*`.
pub(crate) fn register_nvml_series(reg: &mut crate::series::Registry, idx: usize) -> [u32; 14] {
    let mut ids = [0u32; 14];
    for (k, (name, scale)) in NVML_SERIES.iter().enumerate() {
        ids[k] = reg.add(&format!("g{idx}.{name}"), *scale);
    }
    ids
}

/// Register the 3 generic DXGI/D3DKMT series (`g{idx}.u`, `.mem`, `.memt`).
pub(crate) fn register_generic_series(reg: &mut crate::series::Registry, idx: usize) -> [u32; 3] {
    [reg.add(&format!("g{idx}.u"), 1), reg.add(&format!("g{idx}.mem"), 1), reg.add(&format!("g{idx}.memt"), 1)]
}

/// Append `gpu.g{idx}` and `gpu_series.g{idx}` lines for an NVML GPU.
pub(crate) fn write_nvml_info(out: &mut String, idx: usize, name: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "gpu.g{idx}={name}\ngpu_series.g{idx}=nvidia,g{idx}.u,g{idx}.mem,g{idx}.memt,g{idx}.pw,g{idx}.t");
}

/// Append `gpu.g{idx}` and `gpu_series.g{idx}` lines for a generic DXGI/D3DKMT GPU.
pub(crate) fn write_generic_info(out: &mut String, idx: usize, name: &str, vendor: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "gpu.g{idx}={name}\ngpu_series.g{idx}={vendor},g{idx}.u,g{idx}.mem,g{idx}.memt,,");
}

/// Write a generic DXGI/D3DKMT GPU sample into `s`.
pub(crate) fn apply_generic_sample(s: &mut crate::series::Sample, ids: [u32; 3], g: GenericGpuStats) {
    if let Some(u) = g.util.filter(|&v| v <= 100) {
        s.set(ids[0], i64::from(u));
    }
    if let Some(v) = g.mem_used {
        s.set(ids[1], (v >> 20) as i64);
    }
    if let Some(v) = g.mem_total {
        s.set(ids[2], (v >> 20) as i64);
    }
}

// ---------------------------------------------------------------- Windows runtime

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::sys::dlsym as sym;
    use crate::win::ffi::{FreeLibrary, HMODULE, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};

    type FnCreateDxgiFactory1 = unsafe extern "system" fn(*const Guid, *mut *mut c_void) -> i32;
    type FnD3dkmtQueryStatistics = unsafe extern "system" fn(*mut D3dkmtQueryStatistics) -> i32;
    type FnD3dkmtOpenAdapterFromLuid = unsafe extern "system" fn(*mut D3dkmtOpenAdapterFromLuid) -> i32;
    type FnD3dkmtQueryAdapterInfo = unsafe extern "system" fn(*mut D3dkmtQueryAdapterInfo) -> i32;
    type FnD3dkmtCloseAdapter = unsafe extern "system" fn(*const D3dkmtCloseAdapter) -> i32;

    struct DxgiFactory1(*mut c_void);

    impl DxgiFactory1 {
        fn enum_adapters1(&self, idx: u32) -> Option<DxgiAdapter1> {
            let mut out: *mut c_void = std::ptr::null_mut();
            // SAFETY: self.0 is a live IDXGIFactory1 COM pointer.
            let hr = unsafe {
                let vtbl = *(self.0 as *const *const IDXGIFactory1Vtbl);
                ((*vtbl).enum_adapters1)(self.0, idx, &mut out)
            };
            (hr >= 0 && !out.is_null()).then_some(DxgiAdapter1(out))
        }
    }

    impl Drop for DxgiFactory1 {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: self.0 is an owned COM interface pointer.
                unsafe {
                    let vtbl = *(self.0 as *const *const IDXGIFactory1Vtbl);
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }

    struct DxgiAdapter1(*mut c_void);

    impl DxgiAdapter1 {
        fn get_desc1(&self) -> Option<DxgiAdapterDesc1> {
            // SAFETY: plain old data, all zeroes valid.
            let mut desc: DxgiAdapterDesc1 = unsafe { std::mem::zeroed() };
            // SAFETY: self.0 is a live IDXGIAdapter1 COM pointer.
            let hr = unsafe {
                let vtbl = *(self.0 as *const *const IDXGIAdapter1Vtbl);
                ((*vtbl).get_desc1)(self.0, &mut desc)
            };
            (hr >= 0).then_some(desc)
        }
    }

    impl Drop for DxgiAdapter1 {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: self.0 is an owned COM interface pointer.
                unsafe {
                    let vtbl = *(self.0 as *const *const IDXGIAdapter1Vtbl);
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    struct D3dkmtFns {
        query_statistics: FnD3dkmtQueryStatistics,
        open_adapter: Option<FnD3dkmtOpenAdapterFromLuid>,
        query_adapter_info: Option<FnD3dkmtQueryAdapterInfo>,
        close_adapter: Option<FnD3dkmtCloseAdapter>,
    }

    impl D3dkmtFns {
        /// Query `(adapter_type_flags, pci_bus_dev)` via `D3DKMTQueryAdapterInfo`.
        fn query_adapter_meta(&self, luid: Luid) -> (Option<u32>, Option<(u32, u32)>) {
            let (Some(open), Some(query), Some(close)) = (self.open_adapter, self.query_adapter_info, self.close_adapter) else {
                return (None, None);
            };
            let mut oa = D3dkmtOpenAdapterFromLuid { adapter_luid: luid, h_adapter: 0 };
            // SAFETY: oa is a valid in/out D3DKMT_OPENADAPTERFROMLUID.
            if unsafe { open(&mut oa) } != 0 || oa.h_adapter == 0 {
                return (None, None);
            }
            let h = oa.h_adapter;

            let mut ty_val: u32 = 0;
            let mut qi_ty = D3dkmtQueryAdapterInfo {
                h_adapter: h,
                query_type: KMTQAITYPE_ADAPTERTYPE,
                private_driver_data: (&mut ty_val as *mut u32).cast(),
                private_driver_data_size: std::mem::size_of::<u32>() as u32,
            };
            // SAFETY: qi_ty points to ty_val of the documented size.
            let adapter_type = (unsafe { query(&mut qi_ty) } == 0).then_some(ty_val);

            let mut addr = D3dkmtAdapterAddress::default();
            let mut qi_addr = D3dkmtQueryAdapterInfo {
                h_adapter: h,
                query_type: KMTQAITYPE_ADAPTERADDRESS,
                private_driver_data: (&mut addr as *mut D3dkmtAdapterAddress).cast(),
                private_driver_data_size: std::mem::size_of::<D3dkmtAdapterAddress>() as u32,
            };
            // SAFETY: qi_addr points to addr of the documented size.
            let pci = (unsafe { query(&mut qi_addr) } == 0).then_some((addr.bus_number, addr.device_number));

            let ca = D3dkmtCloseAdapter { h_adapter: h };
            // SAFETY: h came from D3DKMTOpenAdapterFromLuid and is closed once.
            unsafe { close(&ca) };
            (adapter_type, pci)
        }

        /// Query `(nb_segments, node_count)` for an adapter LUID.
        fn query_adapter_counts(&self, luid: Luid) -> Option<(u32, u32)> {
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_ADAPTER, luid, 0);
            // SAFETY: qs has exact Windows SDK size 0x328 and valid fields.
            if unsafe { (self.query_statistics)(&mut qs) } != 0 {
                return None;
            }
            // SAFETY: D3dkmtAdapterInfoHead fits inside query_result.
            let head = unsafe { std::ptr::read_unaligned(qs.query_result.as_ptr().cast::<D3dkmtAdapterInfoHead>()) };
            Some((head.nb_segments.min(MAX_SEGMENTS), head.node_count.min(MAX_NODES)))
        }

        /// Probe all segments of an adapter once at startup, returning
        /// `(totals, valid_mask, aperture_mask)` so steady-state sampling can
        /// skip aperture segments on discrete GPUs.
        fn probe_segments(&self, luid: Luid, nb_segments: u32) -> (Option<SegmentTotals>, u64, u64) {
            if nb_segments == 0 {
                return (None, 0, 0);
            }
            let mut totals = SegmentTotals::default();
            let mut valid_mask = 0u64;
            let mut aperture_mask = 0u64;
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_SEGMENT, luid, 0);
            for seg in 0..nb_segments.min(MAX_SEGMENTS) {
                qs.query_id = seg;
                qs.query_result[..6].fill(0);
                // SAFETY: qs has exact Windows SDK size 0x328.
                if unsafe { (self.query_statistics)(&mut qs) } == 0 {
                    // SAFETY: D3dkmtSegmentInfoHead fits inside query_result[..6].
                    let head = unsafe { std::ptr::read_unaligned(qs.query_result.as_ptr().cast::<D3dkmtSegmentInfoHead>()) };
                    let bit = 1u64 << seg;
                    valid_mask |= bit;
                    if head.aperture != 0 {
                        aperture_mask |= bit;
                    }
                    totals.add_segment(head.commit_limit, head.bytes_committed, head.aperture != 0);
                }
            }
            ((valid_mask != 0).then_some(totals), valid_mask, aperture_mask)
        }

        /// Sum dedicated and shared memory across the segments selected by `seg_mask`.
        fn query_segments(&self, luid: Luid, mut seg_mask: u64) -> Option<SegmentTotals> {
            if seg_mask == 0 {
                return None;
            }
            let mut totals = SegmentTotals::default();
            let mut any = false;
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_SEGMENT, luid, 0);
            while seg_mask != 0 {
                let seg = seg_mask.trailing_zeros();
                seg_mask &= seg_mask - 1;
                qs.query_id = seg;
                qs.query_result[..6].fill(0);
                // SAFETY: qs has exact Windows SDK size 0x328.
                if unsafe { (self.query_statistics)(&mut qs) } == 0 {
                    // SAFETY: D3dkmtSegmentInfoHead fits inside query_result[..6].
                    let head = unsafe { std::ptr::read_unaligned(qs.query_result.as_ptr().cast::<D3dkmtSegmentInfoHead>()) };
                    totals.add_segment(head.commit_limit, head.bytes_committed, head.aperture != 0);
                    any = true;
                }
            }
            any.then_some(totals)
        }

        /// Read cumulative `RunningTime` (100ns) for each engine node of an adapter.
        /// Failed per-node queries record `None` instead of `0` so recovery never
        /// produces a bogus spike against a zero baseline.
        fn query_nodes(&self, luid: Luid, node_count: u32, out: &mut Vec<Option<i64>>) -> bool {
            out.clear();
            if node_count == 0 {
                return false;
            }
            let mut any = false;
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_NODE, luid, 0);
            for node in 0..node_count {
                qs.query_id = node;
                qs.query_result[..2].fill(0);
                // SAFETY: qs has exact Windows SDK size 0x328.
                if unsafe { (self.query_statistics)(&mut qs) } == 0 {
                    // SAFETY: D3dkmtNodeInfoHead fits inside query_result[..2].
                    let head = unsafe { std::ptr::read_unaligned(qs.query_result.as_ptr().cast::<D3dkmtNodeInfoHead>()) };
                    out.push(Some(head.running_time));
                    any = true;
                } else {
                    out.push(None);
                }
            }
            any
        }
    }

    struct DllGuard(HMODULE);

    impl Drop for DllGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: module handle came from LoadLibraryExW.
                unsafe { FreeLibrary(self.0) };
                self.0 = std::ptr::null_mut();
            }
        }
    }

    struct GenericAdapter {
        name: String,
        vendor: &'static str,
        luid: Luid,
        dedicated_total: u64,
        shared_total: u64,
        segment_mask: u64,
        node_count: u32,
        mem_used: Option<u64>,
        mem_total: Option<u64>,
        prev_nodes: Vec<Option<i64>>,
        cur_nodes: Vec<Option<i64>>,
        /// its engines were read once, and cannot be read now
        answered: bool,
        lost: bool,
    }

    pub(crate) struct WinGpu {
        adapters: Vec<GenericAdapter>,
        d3dkmt: Option<D3dkmtFns>,
        gdi32_lib: Option<HMODULE>,
    }

    impl Drop for WinGpu {
        fn drop(&mut self) {
            self.adapters.clear();
            // SAFETY: module handle came from LoadLibraryExW in WinGpu::load.
            unsafe {
                if let Some(g) = self.gdi32_lib.take() {
                    FreeLibrary(g);
                }
            }
        }
    }

    impl WinGpu {
        /// Enumerate non-software DXGI adapters that are not already covered by
        /// NVML (up to `max_adapters`). Returns `None` if `dxgi.dll` is absent
        /// or no eligible hardware/virtual GPU is present.
        pub(crate) fn load(nvml_active: bool, nvml_pci: &[(u32, u32)], max_adapters: usize) -> Option<WinGpu> {
            if max_adapters == 0 {
                return None;
            }
            let dxgi_name = crate::win::wide("dxgi.dll");
            // SAFETY: NUL-terminated DLL name searched in System32 only.
            let dxgi_lib = unsafe { LoadLibraryExW(dxgi_name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
            if dxgi_lib.is_null() {
                return None;
            }
            // Free dxgi.dll as soon as enumeration finishes (after `factory`
            // and all `DxgiAdapter1` COM objects are dropped): steady-state
            // sampling only calls gdi32.dll's D3DKMTQueryStatistics.
            let _dxgi_guard = DllGuard(dxgi_lib);

            let gdi_name = crate::win::wide("gdi32.dll");
            // SAFETY: NUL-terminated DLL name searched in System32 only.
            let gdi_raw = unsafe { LoadLibraryExW(gdi_name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
            let gdi32_lib = (!gdi_raw.is_null()).then_some(gdi_raw);

            // Construct the RAII shell early so any early return frees gdi32 cleanly.
            let mut wg = WinGpu { adapters: Vec::new(), d3dkmt: None, gdi32_lib };

            // SAFETY: dxgi_lib is live; CreateDXGIFactory1 matches dxgi.h.
            let create_factory: FnCreateDxgiFactory1 = unsafe { sym(dxgi_lib, c"CreateDXGIFactory1") }?;

            if let Some(g) = gdi32_lib {
                // SAFETY: g is live gdi32.dll; signatures match d3dkmthk.h.
                if let Some(query_statistics) = unsafe { sym::<FnD3dkmtQueryStatistics>(g, c"D3DKMTQueryStatistics") } {
                    wg.d3dkmt = Some(D3dkmtFns {
                        query_statistics,
                        open_adapter: unsafe { sym(g, c"D3DKMTOpenAdapterFromLuid") },
                        query_adapter_info: unsafe { sym(g, c"D3DKMTQueryAdapterInfo") },
                        close_adapter: unsafe { sym(g, c"D3DKMTCloseAdapter") },
                    });
                }
            }

            let mut factory_raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: IID_IDXGIFACTORY1 and out-pointer are valid.
            let hr = unsafe { create_factory(&IID_IDXGIFACTORY1, &mut factory_raw) };
            if hr < 0 || factory_raw.is_null() {
                return None;
            }
            let factory = DxgiFactory1(factory_raw);

            let mut seen_luids = Vec::new();
            for i in 0..MAX_ENUM_ADAPTERS {
                if wg.adapters.len() == max_adapters {
                    break;
                }
                let Some(ad) = factory.enum_adapters1(i) else { break };
                let Some(desc) = ad.get_desc1() else { continue };
                let name = clean_adapter_name(&crate::win::from_wide(&desc.description));
                let (adapter_type, pci) = wg.d3dkmt.map_or((None, None), |d| d.query_adapter_meta(desc.adapter_luid));
                if is_software_adapter(desc.vendor_id, desc.device_id, desc.flags, adapter_type, &name) {
                    continue;
                }
                let luid_u64 = desc.adapter_luid.as_u64();
                if is_duplicate_adapter(desc.vendor_id, luid_u64, pci, &seen_luids, nvml_active, nvml_pci) {
                    continue;
                }
                seen_luids.push(luid_u64);

                let dedicated_total = desc.dedicated_video_memory as u64;
                let shared_total = desc.shared_system_memory as u64;
                let (nb_segments, node_count) = wg.d3dkmt.and_then(|d| d.query_adapter_counts(desc.adapter_luid)).unwrap_or((0, 0));
                let (initial_segs, valid_mask, aperture_mask) = wg.d3dkmt.map_or((None, 0, 0), |d| d.probe_segments(desc.adapter_luid, nb_segments));
                let segment_mask = select_segment_mask(dedicated_total, nb_segments, valid_mask, aperture_mask);
                let (mem_used, mem_total) = resolve_vram(dedicated_total, shared_total, initial_segs);
                wg.adapters.push(GenericAdapter {
                    name,
                    vendor: vendor_name(desc.vendor_id),
                    luid: desc.adapter_luid,
                    dedicated_total,
                    shared_total,
                    segment_mask,
                    node_count,
                    mem_used,
                    mem_total,
                    prev_nodes: Vec::with_capacity(node_count as usize),
                    cur_nodes: Vec::with_capacity(node_count as usize),
                    answered: false,
                    lost: false,
                });
            }

            if wg.adapters.is_empty() { None } else { Some(wg) }
        }

        pub(crate) fn n(&self) -> usize {
            self.adapters.len()
        }

        /// An adapter that answered before no longer does: a driver update or
        /// an eGPU plugged in again gives it another LUID.
        pub(crate) fn lost(&self) -> bool {
            self.adapters.iter().any(|a| a.lost)
        }

        pub(crate) fn dev_name(&self, i: usize) -> &str {
            &self.adapters[i].name
        }

        pub(crate) fn dev_vendor(&self, i: usize) -> &'static str {
            self.adapters[i].vendor
        }

        /// Sample GPU `i`. Engine utilization (`gN.u`) runs every call; VRAM
        /// segment queries run only when `read_mem` is true (cadenced to 5 s,
        /// matching NVML) and are held in `ad.mem_used`/`ad.mem_total` between
        /// medium ticks.
        pub(crate) fn sample(&mut self, i: usize, dt_s: f64, read_mem: bool) -> GenericGpuStats {
            let d3dkmt = self.d3dkmt;
            let ad = &mut self.adapters[i];
            if read_mem {
                let segs = d3dkmt.and_then(|d| d.query_segments(ad.luid, ad.segment_mask));
                let (mem_used, mem_total) = resolve_vram(ad.dedicated_total, ad.shared_total, segs);
                ad.mem_used = mem_used;
                ad.mem_total = mem_total;
            }

            let mut util = None;
            if let Some(d) = d3dkmt
                && d.query_nodes(ad.luid, ad.node_count, &mut ad.cur_nodes)
            {
                (ad.answered, ad.lost) = (true, false);
                util = node_utilization_pct(&ad.prev_nodes, &ad.cur_nodes, dt_s);
                std::mem::swap(&mut ad.prev_nodes, &mut ad.cur_nodes);
            } else {
                // Clear baseline on failure so recovery primes cleanly instead of
                // dividing multi-interval work by a single-tick dt_s.
                ad.prev_nodes.clear();
                ad.lost = ad.answered;
            }
            GenericGpuStats { util, mem_used: ad.mem_used, mem_total: ad.mem_total }
        }
    }
}

#[cfg(windows)]
pub(crate) use imp::WinGpu;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_struct_layouts_match_windows_sdk() {
        assert_eq!(std::mem::size_of::<Guid>(), 16);
        assert_eq!(std::mem::size_of::<Luid>(), 8);
        assert_eq!(std::mem::size_of::<D3dkmtOpenAdapterFromLuid>(), 12);
        assert_eq!(std::mem::size_of::<D3dkmtCloseAdapter>(), 4);
        assert_eq!(std::mem::size_of::<D3dkmtAdapterAddress>(), 12);
        assert_eq!(std::mem::offset_of!(D3dkmtSegmentInfoHead, commit_limit), 0);
        assert_eq!(std::mem::offset_of!(D3dkmtSegmentInfoHead, bytes_committed), 8);
        assert_eq!(std::mem::offset_of!(D3dkmtSegmentInfoHead, bytes_resident), 16);
        assert_eq!(std::mem::offset_of!(D3dkmtSegmentInfoHead, total_bytes_evicted), 24);
        assert_eq!(std::mem::offset_of!(D3dkmtSegmentInfoHead, aperture), 40);
        assert_eq!(std::mem::offset_of!(D3dkmtNodeInfoHead, running_time), 0);

        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<DxgiAdapterDesc1>(), 312);
            assert_eq!(std::mem::offset_of!(DxgiAdapterDesc1, vendor_id), 256);
            assert_eq!(std::mem::offset_of!(DxgiAdapterDesc1, device_id), 260);
            assert_eq!(std::mem::offset_of!(DxgiAdapterDesc1, dedicated_video_memory), 272);
            assert_eq!(std::mem::offset_of!(DxgiAdapterDesc1, shared_system_memory), 288);
            assert_eq!(std::mem::offset_of!(DxgiAdapterDesc1, adapter_luid), 296);
            assert_eq!(std::mem::offset_of!(DxgiAdapterDesc1, flags), 304);
            assert_eq!(std::mem::size_of::<D3dkmtQueryStatistics>(), 0x328);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, query_type), 0);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, adapter_luid), 4);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, h_process), 16);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, query_result), 24);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryStatistics, query_id), 0x320);
            assert_eq!(std::mem::size_of::<D3dkmtQueryAdapterInfo>(), 24);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryAdapterInfo, private_driver_data), 8);
            assert_eq!(std::mem::offset_of!(D3dkmtQueryAdapterInfo, private_driver_data_size), 16);
            // COM vtable slot counts
            let ptr = std::mem::size_of::<*const c_void>();
            assert_eq!(std::mem::offset_of!(IDXGIFactory1Vtbl, enum_adapters1), 12 * ptr);
            assert_eq!(std::mem::offset_of!(IDXGIAdapter1Vtbl, get_desc1), 10 * ptr);
        }
    }

    #[test]
    fn filters_software_and_remote_renderers() {
        // Microsoft Basic Render Driver via DXGI software flag
        assert!(is_software_adapter(VENDOR_MICROSOFT, DEVICE_MS_BASIC_RENDER, DXGI_ADAPTER_FLAG_SOFTWARE, None, "Microsoft Basic Render Driver"));
        // Microsoft Basic Render Driver even if flags == 0
        assert!(is_software_adapter(VENDOR_MICROSOFT, DEVICE_MS_BASIC_RENDER, 0, None, "Basic"));
        // Remote RDP adapter
        assert!(is_software_adapter(VENDOR_INTEL, 0x1234, DXGI_ADAPTER_FLAG_REMOTE, None, "Remote Adapter"));
        // D3DKMT SoftwareDevice bit
        assert!(is_software_adapter(0x1234, 0x5678, 0, Some(D3DKMT_ADAPTERTYPE_SOFTWARE_DEVICE), "WARP"));
        // Name-based fallback
        assert!(is_software_adapter(0, 0, 0, None, "  Microsoft Basic Render Driver  "));

        // Real hardware and paravirtualized GPUs pass through
        assert!(!is_software_adapter(VENDOR_AMD, 0x744C, 0, Some(0x3), "AMD Radeon RX 7900 XTX"));
        assert!(!is_software_adapter(VENDOR_INTEL, 0xA7A0, 0, Some(0x23), "Intel(R) Iris(R) Xe Graphics"));
        assert!(!is_software_adapter(VENDOR_NVIDIA, 0x2684, 0, Some(0x13), "NVIDIA GeForce RTX 4090"));
        assert!(!is_software_adapter(0x1AF4, 0x1050, 0, Some(1 << 7), "Red Hat VirtIO GPU"));
    }

    #[test]
    fn deduplicates_nvml_and_repeated_dxgi_adapters() {
        let nvml_pci = [(1, 0), (8, 0)];
        let seen = [0x1111_0001u64];

        // Repeated LUID in DXGI enumeration is skipped
        assert!(is_duplicate_adapter(VENDOR_AMD, 0x1111_0001, Some((3, 0)), &seen, false, &[]));
        // Distinct LUID is kept
        assert!(!is_duplicate_adapter(VENDOR_AMD, 0x1111_0002, Some((3, 0)), &seen, false, &[]));

        // When NVML is active: NVIDIA adapter matching nvml_pci is skipped, while
        // a second NVIDIA adapter with a distinct valid PCI address not in nvml_pci is kept.
        assert!(is_duplicate_adapter(VENDOR_NVIDIA, 0x2222, Some((1, 0)), &[], true, &nvml_pci));
        assert!(!is_duplicate_adapter(VENDOR_NVIDIA, 0x2224, Some((9, 0)), &[], true, &nvml_pci));
        // When PCI address is unavailable, fall back to NVIDIA vendor dedup
        assert!(is_duplicate_adapter(VENDOR_NVIDIA, 0x2223, None, &[], true, &nvml_pci));
        // Non-NVIDIA iGPU on the same hybrid laptop is kept alongside NVML dGPU
        assert!(!is_duplicate_adapter(VENDOR_INTEL, 0x3333, Some((0, 2)), &[], true, &nvml_pci));
        assert!(!is_duplicate_adapter(VENDOR_AMD, 0x3334, Some((0, 0)), &[], true, &[(0, 0)]));

        // When NVML is NOT active: NVIDIA adapter falls back to DXGI/D3DKMT
        assert!(!is_duplicate_adapter(VENDOR_NVIDIA, 0x2222, Some((1, 0)), &[], false, &[]));
    }

    #[test]
    fn resolves_vram_for_discrete_integrated_and_fallback() {
        let gib = 1024 * 1024 * 1024u64;

        // Discrete GPU with D3DKMT dedicated + aperture segments: uses dedicated VRAM
        let mut segs = SegmentTotals::default();
        segs.add_segment(8 * gib, 3 * gib, false);
        segs.add_segment(16 * gib, 512 * 1024 * 1024, true);
        assert_eq!(resolve_vram(8 * gib, 16 * gib, Some(segs)), (Some(3 * gib), Some(8 * gib)));

        // Integrated GPU (dedicated_total == 0) with aperture segments: uses shared memory
        let mut igpu = SegmentTotals::default();
        igpu.add_segment(16 * gib, 2 * gib, true);
        assert_eq!(resolve_vram(0, 16 * gib, Some(igpu)), (Some(2 * gib), Some(16 * gib)));

        // Integrated GPU where DXGI shared_total == 0 falls back to D3DKMT commit_limit
        assert_eq!(resolve_vram(0, 0, Some(igpu)), (Some(2 * gib), Some(16 * gib)));

        // Without D3DKMT segments: keep mem_used None (no per-process Adapter3 fallback), report total from descriptor
        assert_eq!(resolve_vram(8 * gib, 16 * gib, None), (None, Some(8 * gib)));
        assert_eq!(resolve_vram(0, 16 * gib, None), (None, Some(16 * gib)));
        assert_eq!(resolve_vram(0, 0, None), (None, None));
    }

    #[test]
    fn computes_node_utilization_deltas() {
        // First sample / empty / non-positive dt -> None
        assert_eq!(node_utilization_pct(&[], &[Some(100)], 1.0), None);
        assert_eq!(node_utilization_pct(&[Some(0)], &[Some(100)], 0.0), None);
        assert_eq!(node_utilization_pct(&[Some(0)], &[Some(100)], -1.0), None);
        assert_eq!(node_utilization_pct(&[Some(0)], &[Some(100)], f64::NAN), None);
        assert_eq!(node_utilization_pct(&[Some(0), Some(0)], &[Some(100)], 1.0), None);

        // 1 second = 10_000_000 ticks (100ns units). Two nodes: 25% and 75% -> max = 75%
        assert_eq!(node_utilization_pct(&[Some(1_000_000), Some(5_000_000)], &[Some(3_500_000), Some(12_500_000)], 1.0), Some(75));

        // Idle nodes -> 0%
        assert_eq!(node_utilization_pct(&[Some(500), Some(600)], &[Some(500), Some(600)], 1.0), Some(0));

        // Slight clock jitter over 100% clamps to 100%
        assert_eq!(node_utilization_pct(&[Some(0)], &[Some(12_000_000)], 1.0), Some(100));

        // Failed node query (None) does not invent a 0 baseline on recovery
        assert_eq!(node_utilization_pct(&[None, Some(1_000_000)], &[Some(999_000_000), Some(3_000_000)], 1.0), Some(20));
        assert_eq!(node_utilization_pct(&[None], &[Some(999_000_000)], 1.0), None);

        // One node reset (counter went backwards), another valid -> uses valid node
        assert_eq!(node_utilization_pct(&[Some(5_000_000), Some(1_000_000)], &[Some(1_000), Some(3_000_000)], 1.0), Some(20));

        // All nodes went backwards (e.g. driver TDR reset) -> None
        assert_eq!(node_utilization_pct(&[Some(5_000_000), Some(2_000_000)], &[Some(100), Some(200)], 1.0), None);
    }

    #[test]
    fn vendor_names_and_clean_adapter_name() {
        assert_eq!(vendor_name(VENDOR_NVIDIA), "nvidia");
        assert_eq!(vendor_name(VENDOR_AMD), "amd");
        assert_eq!(vendor_name(VENDOR_INTEL), "intel");
        assert_eq!(vendor_name(0x1AF4), "other");
        assert_eq!(clean_adapter_name("  AMD Radeon RX 7900 XTX  "), "AMD Radeon RX 7900 XTX");
        assert_eq!(clean_adapter_name("   "), "GPU");
        let long = "é".repeat(40);
        let cleaned = clean_adapter_name(&long);
        assert!(cleaned.len() <= 63 && cleaned.is_char_boundary(cleaned.len()));
        assert_eq!(Luid { low_part: 0x0000_1234, high_part: 1 }.as_u64(), 0x0000_0001_0000_1234);
    }

    #[test]
    fn registers_series_and_formats_info_for_hybrid_nvml_and_dxgi_gpus() {
        let mut reg = crate::series::Registry::new();
        let nv_ids = register_nvml_series(&mut reg, 0);
        let dx_ids = register_generic_series(&mut reg, 1);

        assert_eq!(reg.get(nv_ids[0]).name, "g0.u");
        assert_eq!(reg.get(nv_ids[4]).name, "g0.pw");
        assert_eq!(reg.get(nv_ids[4]).scale, 10);
        assert_eq!(reg.get(nv_ids[5]).name, "g0.pl");
        assert_eq!(reg.get(nv_ids[7]).name, "g0.sm");
        assert_eq!(reg.get(nv_ids[9]).name, "g0.thr");
        assert_eq!(reg.get(nv_ids[11]).name, "g0.ps");
        assert_eq!(reg.get(nv_ids[13]).name, "g0.dec");
        assert_eq!(reg.get(dx_ids[0]).name, "g1.u");
        assert_eq!(reg.get(dx_ids[1]).name, "g1.mem");
        assert_eq!(reg.get(dx_ids[2]).name, "g1.memt");

        let mut s = crate::series::Sample::new();
        s.reset(reg.count(), 1_700_000_000);
        apply_generic_sample(&mut s, dx_ids, GenericGpuStats { util: Some(42), mem_used: Some(1536 << 20), mem_total: Some(8192 << 20) });
        assert_eq!(s.get(dx_ids[0]), 42);
        assert_eq!(s.get(dx_ids[1]), 1536);
        assert_eq!(s.get(dx_ids[2]), 8192);

        let mut info_text = String::from("os=windows\n");
        write_nvml_info(&mut info_text, 0, "RTX 4090");
        write_generic_info(&mut info_text, 1, "Intel(R) UHD Graphics 770", vendor_name(VENDOR_INTEL));
        let info = crate::proto::info::Info::parse(info_text.as_bytes());
        let gpus = info.gpus();
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].prefix, "g0");
        assert_eq!(gpus[0].name, "RTX 4090");
        assert_eq!(gpus[0].vendor, crate::proto::info::GpuVendor::Nvidia);
        assert_eq!(gpus[0].usage.as_deref(), Some("g0.u"));
        assert_eq!(gpus[0].mem_used.as_deref(), Some("g0.mem"));
        assert_eq!(gpus[0].mem_total.as_deref(), Some("g0.memt"));
        assert_eq!(gpus[0].power.as_deref(), Some("g0.pw"));
        assert_eq!(gpus[0].temp.as_deref(), Some("g0.t"));

        assert_eq!(gpus[1].prefix, "g1");
        assert_eq!(gpus[1].name, "Intel(R) UHD Graphics 770");
        assert_eq!(gpus[1].vendor, crate::proto::info::GpuVendor::Other);
        assert_eq!(gpus[1].usage.as_deref(), Some("g1.u"));
        assert_eq!(gpus[1].mem_used.as_deref(), Some("g1.mem"));
        assert_eq!(gpus[1].mem_total.as_deref(), Some("g1.memt"));
        assert_eq!(gpus[1].power, None);
        assert_eq!(gpus[1].temp, None);
    }

    #[test]
    fn selects_dedicated_segment_mask_for_discrete_gpus() {
        let gib = 1024 * 1024 * 1024u64;
        // Discrete GPU with 6 segments: 0 and 2 dedicated, 1,3,4,5 aperture -> poll only {0, 2}
        let valid = 0b11_1111u64;
        let aperture = 0b11_1010u64;
        assert_eq!(select_segment_mask(8 * gib, 6, valid, aperture), 0b00_0101u64);

        // Discrete GPU where a startup segment query failed -> keep polling all segments
        assert_eq!(select_segment_mask(8 * gib, 2, 0b01, 0b00), 0b11);
        assert_eq!(select_segment_mask(8 * gib, 6, 0b01_1111, 0b01_1010), 0b11_1111);

        // Discrete GPU where all probed segments are aperture -> fall back to all segments
        assert_eq!(select_segment_mask(8 * gib, 4, 0b1111, 0b1111), 0b1111);

        // Integrated GPU (dedicated_total == 0) always polls all segments
        assert_eq!(select_segment_mask(0, 4, 0b1111, 0b1100), 0b1111);

        // Boundary segment counts: 0, 64, >64 (no shift overflow)
        assert_eq!(select_segment_mask(8 * gib, 0, 0, 0), 0);
        assert_eq!(select_segment_mask(0, 64, u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(select_segment_mask(0, 128, u64::MAX, u64::MAX), u64::MAX);
    }
}

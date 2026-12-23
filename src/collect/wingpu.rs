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
pub(crate) const VENDOR_QUALCOMM_PCI: u32 = 0x5143;
pub(crate) const VENDOR_QUALCOMM_PCI2: u32 = 0x17CB;
/// Qualcomm ACPI vendor ID ("QCOM" in little-endian ASCII, Snapdragon Adreno).
pub(crate) const VENDOR_QUALCOMM_ACPI: u32 = 0x4D4F_4351;
pub(crate) const VENDOR_MICROSOFT: u32 = 0x1414;
pub(crate) const DEVICE_MS_BASIC_RENDER: u32 = 0x008C;

pub(crate) const DXGI_ADAPTER_FLAG_REMOTE: u32 = 1;
pub(crate) const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;

pub(crate) const D3DKMT_QUERYSTATISTICS_ADAPTER: u32 = 0;
pub(crate) const D3DKMT_QUERYSTATISTICS_PROCESS: u32 = 1;
pub(crate) const D3DKMT_QUERYSTATISTICS_SEGMENT: u32 = 3;
pub(crate) const D3DKMT_QUERYSTATISTICS_PROCESS_SEGMENT: u32 = 4;
pub(crate) const D3DKMT_QUERYSTATISTICS_NODE: u32 = 5;
pub(crate) const D3DKMT_QUERYSTATISTICS_PROCESS_NODE: u32 = 6;

pub(crate) const KMTQAITYPE_ADAPTERADDRESS: u32 = 6;
pub(crate) const KMTQAITYPE_ADAPTERTYPE: u32 = 15;
pub(crate) const KMTQAITYPE_NODEMETADATA: u32 = 25;
pub(crate) const KMTQAITYPE_NODEPERFDATA: u32 = 61;
pub(crate) const D3DKMT_ADAPTERTYPE_SOFTWARE_DEVICE: u32 = 1 << 2;
pub(crate) const D3DKMT_ADAPTERTYPE_HYBRID_INTEGRATED: u32 = 1 << 5;
pub(crate) const DXGK_ENGINE_TYPE_OTHER: u32 = 0;
pub(crate) const DXGK_ENGINE_TYPE_3D: u32 = 1;
pub(crate) const DXGK_ENGINE_TYPE_VIDEO_DECODE: u32 = 2;
pub(crate) const DXGK_ENGINE_TYPE_VIDEO_ENCODE: u32 = 3;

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

/// `IDXCoreAdapterFactory` (`{78ee5945-c36e-4b13-a669-005dd11c0f06}`).
pub(crate) const IID_IDXCORE_ADAPTER_FACTORY: Guid = Guid { d1: 0x78ee_5945, d2: 0xc36e, d3: 0x4b13, d4: [0xa6, 0x69, 0x00, 0x5d, 0xd1, 0x1c, 0x0f, 0x06] };
/// `IDXCoreAdapterList` (`{526c7776-40e9-459b-b711-f32ad76dfc28}`).
pub(crate) const IID_IDXCORE_ADAPTER_LIST: Guid = Guid { d1: 0x526c_7776, d2: 0x40e9, d3: 0x459b, d4: [0xb7, 0x11, 0xf3, 0x2a, 0xd7, 0x6d, 0xfc, 0x28] };
/// `IDXCoreAdapter` (`{f0db4c7f-fe5a-42a2-bd62-f2a6cf6fc83e}`).
pub(crate) const IID_IDXCORE_ADAPTER: Guid = Guid { d1: 0xf0db_4c7f, d2: 0xfe5a, d3: 0x42a2, d4: [0xbd, 0x62, 0xf2, 0xa6, 0xcf, 0x6f, 0xc8, 0x3e] };
/// `DXCORE_ADAPTER_ATTRIBUTE_D3D12_GRAPHICS` (`{0c9ece4d-2f6e-4f01-8c96-e89e331b47b1}`).
pub(crate) const DXCORE_ATTR_D3D12_GRAPHICS: Guid = Guid { d1: 0x0c9e_ce4d, d2: 0x2f6e, d3: 0x4f01, d4: [0x8c, 0x96, 0xe8, 0x9e, 0x33, 0x1b, 0x47, 0xb1] };
/// `DXCORE_ADAPTER_ATTRIBUTE_D3D12_GENERIC_ML` (`{b71b0d41-1088-422f-a27c-0250b7d3a988}`).
pub(crate) const DXCORE_ATTR_D3D12_GENERIC_ML: Guid = Guid { d1: 0xb71b_0d41, d2: 0x1088, d3: 0x422f, d4: [0xa2, 0x7c, 0x02, 0x50, 0xb7, 0xd3, 0xa9, 0x88] };

/// `IDXCoreAdapterFactoryVtbl` from `dxcore_interface.h` (slots 0..=3).
#[repr(C)]
pub(crate) struct IDXCoreAdapterFactoryVtbl {
    pub query_interface: *const c_void,
    pub add_ref: *const c_void,
    pub release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub create_adapter_list: unsafe extern "system" fn(*mut c_void, u32, *const Guid, *const Guid, *mut *mut c_void) -> i32,
}

/// `IDXCoreAdapterListVtbl` from `dxcore_interface.h` (slots 0..=4).
#[repr(C)]
pub(crate) struct IDXCoreAdapterListVtbl {
    pub query_interface: *const c_void,
    pub add_ref: *const c_void,
    pub release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub get_adapter: unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> i32,
    pub get_adapter_count: unsafe extern "system" fn(*mut c_void) -> u32,
}

/// `IDXCoreAdapterVtbl` from `dxcore_interface.h` (slots 0..=7).
#[repr(C)]
pub(crate) struct IDXCoreAdapterVtbl {
    pub query_interface: *const c_void,
    pub add_ref: *const c_void,
    pub release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub is_valid: *const c_void,
    pub is_attribute_supported: unsafe extern "system" fn(*mut c_void, *const Guid) -> bool,
    pub is_property_supported: *const c_void,
    pub get_property: unsafe extern "system" fn(*mut c_void, u32, usize, *mut c_void) -> i32,
    pub get_property_size: unsafe extern "system" fn(*mut c_void, u32, *mut usize) -> i32,
}

pub(crate) const DXCORE_PROP_INSTANCE_LUID: u32 = 0;
pub(crate) const DXCORE_PROP_DRIVER_DESCRIPTION: u32 = 2;
pub(crate) const DXCORE_PROP_DEDICATED_ADAPTER_MEMORY: u32 = 7;
pub(crate) const DXCORE_PROP_SHARED_SYSTEM_MEMORY: u32 = 9;
pub(crate) const DXCORE_PROP_IS_HARDWARE: u32 = 11;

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

/// `D3DKMT_NODE_PERFDATA` from `d3dkmthk.h` (56 bytes on 64-bit).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct D3dkmtNodePerfData {
    pub node_ordinal: u32,
    pub physical_adapter_index: u32,
    /// Current engine clock frequency in Hz.
    pub frequency: u64,
    /// Default maximum non-overclocked engine clock frequency in Hz.
    pub max_frequency: u64,
    /// Maximum overclocked engine clock frequency in Hz.
    pub max_frequency_oc: u64,
    pub voltage: u32,
    pub voltage_max: u32,
    pub voltage_max_oc: u32,
    pub max_transition_latency: u64,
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
    assert!(std::mem::size_of::<D3dkmtNodePerfData>() == 56);
    assert!(std::mem::offset_of!(D3dkmtNodePerfData, node_ordinal) == 0);
    assert!(std::mem::offset_of!(D3dkmtNodePerfData, physical_adapter_index) == 4);
    assert!(std::mem::offset_of!(D3dkmtNodePerfData, frequency) == 8);
    assert!(std::mem::offset_of!(D3dkmtNodePerfData, max_frequency) == 16);
    assert!(std::mem::offset_of!(D3dkmtNodePerfData, max_frequency_oc) == 24);
    assert!(std::mem::offset_of!(D3dkmtNodePerfData, voltage) == 32);
    assert!(std::mem::offset_of!(D3dkmtNodePerfData, max_transition_latency) == 48);
};

// ---------------------------------------------------------------- pure logic

/// Vendor name for `gpu_series.<p>` from PCI or ACPI vendor ID.
pub(crate) fn vendor_name(vendor_id: u32) -> &'static str {
    match vendor_id {
        VENDOR_NVIDIA => "nvidia",
        VENDOR_AMD => "amd",
        VENDOR_INTEL => "intel",
        VENDOR_QUALCOMM_PCI | VENDOR_QUALCOMM_PCI2 | VENDOR_QUALCOMM_ACPI => "qualcomm",
        _ => "other",
    }
}

/// True when a DXGI adapter is an integrated / unified-memory GPU whose active
/// pool is shared system memory (Qualcomm Adreno, Intel iGPU, AMD APU) rather
/// than a discrete card's dedicated VRAM. Many integrated GPUs publish a tiny
/// dummy dedicated carveout (128 MiB) for legacy compatibility while keeping
/// all live allocations in aperture/shared segments.
pub(crate) fn is_integrated_adapter(dedicated_total_desc: u64, shared_total_desc: u64, adapter_type: Option<u32>) -> bool {
    if adapter_type.is_some_and(|t| (t & D3DKMT_ADAPTERTYPE_HYBRID_INTEGRATED) != 0) {
        return true;
    }
    if dedicated_total_desc == 0 {
        return true;
    }
    dedicated_total_desc <= 256 * 1024 * 1024 && shared_total_desc >= dedicated_total_desc.saturating_mul(4)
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

/// True when NVML is active and already covers this DXGI adapter (by exact
/// PCI `(bus, device)` when both sides provide PCI addresses, falling back to
/// NVIDIA vendor ID `0x10DE` only when PCI addresses are unavailable).
pub(crate) fn is_nvml_covered_adapter(vendor_id: u32, pci: Option<(u32, u32)>, nvml_active: bool, nvml_pci: &[(u32, u32)]) -> bool {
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

/// True when a DXGI adapter is already covered: either its LUID was already
/// seen in this DXGI enumeration, or NVML is active and already reports it.
#[cfg(test)]
pub(crate) fn is_duplicate_adapter(vendor_id: u32, luid: u64, pci: Option<(u32, u32)>, seen_luids: &[u64], nvml_active: bool, nvml_pci: &[(u32, u32)]) -> bool {
    seen_luids.contains(&luid) || is_nvml_covered_adapter(vendor_id, pci, nvml_active, nvml_pci)
}

/// Merge WDDM per-process GPU statistics into a process row that may already
/// carry NVML data. Never overwrites a real NVML `gpu` % or `gpu_mem` value.
pub(crate) fn merge_win_gpu_proc(
    gpu: &mut Option<f32>,
    gpu_mem: &mut Option<u64>,
    generic_pct: Option<f32>,
    generic_rt: i64,
    generic_mem: u64,
    nvml_wddm_mem: Option<u64>,
) {
    if gpu.is_none() && (generic_mem > 0 || generic_rt > 0 || generic_pct.is_some_and(|v| v > 0.0)) {
        *gpu = generic_pct;
    }
    if gpu_mem.is_none() {
        let total_mem = generic_mem.saturating_add(nvml_wddm_mem.unwrap_or(0));
        if total_mem > 0 {
            *gpu_mem = Some(total_mem);
        }
    }
}

/// Trim, remove trademark tokens (`(R)`, `(TM)`), normalize redundant Qualcomm
/// Adreno `"GPU"` suffixes (matching Linux `"Qualcomm Adreno X2-90"`), and
/// bound a DXGI adapter description to 63 UTF-8 bytes.
pub(crate) fn clean_adapter_name(raw: &str) -> String {
    let cleaned = raw.trim().replace("(R)", "").replace("(TM)", "");
    let mut compact: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.contains("Adreno")
        && let Some(stripped) = compact.strip_suffix(" GPU")
    {
        compact = stripped.trim_end().to_string();
    }
    if compact.is_empty() {
        return "GPU".into();
    }
    crate::sys::str_prefix(&compact, 63).to_string()
}

/// Logical role of a WDDM engine node from `KMTQAITYPE_NODEMETADATA`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NodeEngineKind {
    ThreeD,
    VideoDecode,
    VideoEncode,
    Other,
}

/// Classify a WDDM engine node using its `DXGK_ENGINE_TYPE` and `FriendlyName`.
/// Standard drivers use `DXGK_ENGINE_TYPE_VIDEO_DECODE` (2) / `VIDEO_ENCODE` (3);
/// drivers that expose direction-specific video nodes under
/// `DXGK_ENGINE_TYPE_OTHER` (0) are matched only when `FriendlyName` explicitly
/// identifies encode or decode. Ambiguous shared/bidirectional nodes (such as
/// Qualcomm Adreno's `"Video Engine 1/2/3"`, which schedule both decode and
/// encode workloads on the same node) are left unclassified so encode work is
/// never misreported as `gN.dec`.
pub(crate) fn classify_node_engine(engine_type: u32, friendly_name: &str) -> NodeEngineKind {
    match engine_type {
        DXGK_ENGINE_TYPE_3D => NodeEngineKind::ThreeD,
        DXGK_ENGINE_TYPE_VIDEO_DECODE => NodeEngineKind::VideoDecode,
        DXGK_ENGINE_TYPE_VIDEO_ENCODE => NodeEngineKind::VideoEncode,
        DXGK_ENGINE_TYPE_OTHER => {
            let lo = friendly_name.trim().to_ascii_lowercase();
            let has_enc = lo.contains("encode");
            let has_dec = lo.contains("decode");
            if lo.contains("video") && has_enc && !has_dec {
                NodeEngineKind::VideoEncode
            } else if lo.contains("video") && has_dec && !has_enc {
                NodeEngineKind::VideoDecode
            } else {
                NodeEngineKind::Other
            }
        }
        _ => NodeEngineKind::Other,
    }
}

/// Convert `D3DKMT_NODE_PERFDATA` `(frequency_hz, max_frequency_hz)` into MHz.
/// Returns `None` when the node does not report clocks (both zero) or exceeds
/// a plausible GPU clock ceiling (20 GHz). Returns `Some(0)` when a clock-capable
/// node (`max_frequency_hz > 0`) is currently clock-gated at 0 Hz.
pub(crate) fn node_clock_mhz(freq_hz: u64, max_freq_hz: u64) -> Option<u32> {
    const MAX_PLAUSIBLE_HZ: u64 = 20_000_000_000;
    if freq_hz == 0 && max_freq_hz == 0 {
        return None;
    }
    if freq_hz > MAX_PLAUSIBLE_HZ {
        return None;
    }
    Some(((freq_hz.saturating_add(500_000)) / 1_000_000) as u32)
}

/// Shorten and clean a DXCore NPU driver description:
/// `"Snapdragon(R) X2 Elite - X2E88100 - Qualcomm(R) Hexagon(TM) NPU"` ->
/// `"Qualcomm Hexagon NPU"`.
pub(crate) fn clean_npu_name(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some((_, tail)) = s.rsplit_once(" - ") {
        let lo = tail.to_ascii_lowercase();
        if lo.contains("npu") || lo.contains("neural") || lo.contains("ai") {
            s = tail.trim();
        }
    }
    let cleaned = s.replace("(R)", "").replace("(TM)", "");
    let compact: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return "NPU".into();
    }
    crate::sys::str_prefix(&compact, 63).to_string()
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
/// GPU (`!is_integrated && dedicated_total_desc > 0`) exposes dedicated
/// segments (`aperture == 0`), `resolve_vram` ignores aperture/shared segments,
/// so we only need to query the dedicated bitmask. Integrated GPUs poll all
/// segments so shared system memory allocations are counted.
pub(crate) fn select_segment_mask(dedicated_total_desc: u64, is_integrated: bool, nb_segments: u32, valid_mask: u64, aperture_mask: u64) -> u64 {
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
    if !is_integrated && dedicated_total_desc > 0 && all_probed && dedicated_mask != 0 { dedicated_mask } else { all_mask }
}

/// Resolve `(mem_used_bytes, mem_total_bytes)` from DXGI/DXCore adapter
/// descriptor sizes and system-wide D3DKMT segment totals.
///
/// For integrated/unified GPUs (`is_integrated`), sums dedicated carveout and
/// aperture/shared segments against `dedicated + shared` total memory (matching
/// Task Manager's GPU Memory figure, avoiding `0 / 128 MiB` on Qualcomm Adreno
/// and Intel iGPUs). For discrete GPUs, reports dedicated VRAM only.
pub(crate) fn resolve_vram(dedicated_total_desc: u64, shared_total_desc: u64, is_integrated: bool, segs: Option<SegmentTotals>) -> (Option<u64>, Option<u64>) {
    if is_integrated {
        let desc_total = dedicated_total_desc.saturating_add(shared_total_desc);
        if let Some(s) = segs
            && (s.dedicated_count > 0 || s.shared_count > 0)
        {
            let used = s.dedicated_used.saturating_add(s.shared_used);
            let total = if desc_total > 0 {
                desc_total
            } else if s.shared_limit > 0 {
                s.shared_limit
            } else {
                s.dedicated_limit
            };
            return (Some(used), (total > 0).then_some(total));
        }
        return (None, (desc_total > 0).then_some(desc_total));
    }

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

/// Per-process GPU utilization % from cumulative WDDM `RunningTime` (100 ns
/// units) summed across an adapter's nodes over `dt_s` seconds.
pub(crate) fn proc_gpu_pct(prev_100ns: Option<i64>, cur_100ns: i64, pid_reused: bool, dt_s: f64) -> Option<f32> {
    if !dt_s.is_finite() || dt_s <= 0.0 || cur_100ns < 0 {
        return None;
    }
    let was = if pid_reused { 0 } else { prev_100ns? };
    let delta = cur_100ns.saturating_sub(was).max(0);
    Some((delta as f64 / (dt_s * 10_000_000.0) * 100.0).clamp(0.0, 100.0) as f32)
}

/// `D3DKMT_NODEMETADATA` (`d3dkmthk.h`, packed to 1 byte per `pshpack1.h` = 78 bytes).
#[repr(C, packed(1))]
#[derive(Clone, Copy)]
pub(crate) struct D3dkmtNodeMetadata {
    pub node_ordinal_and_adapter_index: u32,
    pub engine_type: u32,
    pub friendly_name: [u16; 32],
    pub flags: u32,
    pub gpu_mmu_supported: u8,
    pub io_mmu_supported: u8,
}

/// Compute overall GPU utilization % from per-node cumulative `RunningTime`
/// counters (100-nanosecond units) over `dt_s` seconds, taking the busiest
/// engine (as Windows Task Manager does). Each node entry is `Option<i64>` so
/// failed queries are skipped rather than recorded as a bogus zero baseline.
pub(crate) fn node_utilization_pct(prev_100ns: &[Option<i64>], cur_100ns: &[Option<i64>], dt_s: f64) -> Option<u32> {
    node_utilization_pct_masked(prev_100ns, cur_100ns, dt_s, u64::MAX)
}

/// Like [`node_utilization_pct`], restricted to nodes whose bit is set in `mask`.
pub(crate) fn node_utilization_pct_masked(prev_100ns: &[Option<i64>], cur_100ns: &[Option<i64>], dt_s: f64, mask: u64) -> Option<u32> {
    if mask == 0 || dt_s <= 0.0 || !dt_s.is_finite() || cur_100ns.is_empty() || prev_100ns.len() != cur_100ns.len() {
        return None;
    }
    let dt_100ns = dt_s * 10_000_000.0;
    let mut max_pct = 0.0_f64;
    let mut any_valid = false;
    for (idx, (&p, &c)) in prev_100ns.iter().zip(cur_100ns).enumerate() {
        if idx >= 64 || (mask & (1u64 << idx)) == 0 {
            continue;
        }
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
    pub enc: Option<u32>,
    pub dec: Option<u32>,
    pub sm_mhz: Option<u32>,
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

/// Register the 3 NPU series (`npu.u`, `npu.mem`, `npu.memt`).
pub(crate) fn register_npu_series(reg: &mut crate::series::Registry) -> [u32; 3] {
    [reg.add("npu.u", 1), reg.add("npu.mem", 1), reg.add("npu.memt", 1)]
}

/// Append `gpu.g{idx}` and `gpu_series.g{idx}` lines for an NVML GPU.
pub(crate) fn write_nvml_info(out: &mut String, idx: usize, name: &str) {
    use std::fmt::Write as _;
    let _ = writeln!(out, "gpu.g{idx}={name}\ngpu_series.g{idx}=nvidia,g{idx}.u,g{idx}.mem,g{idx}.memt,g{idx}.pw,g{idx}.t");
}

/// Append `gpu.g{idx}` and `gpu_series.g{idx}` lines for a generic DXGI/D3DKMT GPU.
pub(crate) fn write_generic_info(out: &mut String, idx: usize, name: &str, vendor: &str, power: Option<&str>, temp: Option<&str>) {
    use std::fmt::Write as _;
    let pw = power.unwrap_or("");
    let tp = temp.unwrap_or("");
    let _ = writeln!(out, "gpu.g{idx}={name}\ngpu_series.g{idx}={vendor},g{idx}.u,g{idx}.mem,g{idx}.memt,{pw},{tp}");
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
    type FnDXCoreCreateAdapterFactory = unsafe extern "system" fn(*const Guid, *mut *mut c_void) -> i32;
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

        /// Query `KMTQAITYPE_NODEPERFDATA` (61) on an already-opened adapter handle.
        fn query_node_perf_mhz(&self, query: FnD3dkmtQueryAdapterInfo, h_adapter: u32, node: u32) -> Option<u32> {
            let mut perf = D3dkmtNodePerfData { node_ordinal: node, physical_adapter_index: 0, ..Default::default() };
            let mut qi = D3dkmtQueryAdapterInfo {
                h_adapter,
                query_type: KMTQAITYPE_NODEPERFDATA,
                private_driver_data: (&mut perf as *mut D3dkmtNodePerfData).cast(),
                private_driver_data_size: std::mem::size_of::<D3dkmtNodePerfData>() as u32,
            };
            // SAFETY: qi points to perf with exact Windows SDK size (56 bytes).
            if unsafe { query(&mut qi) } != 0 {
                return None;
            }
            node_clock_mhz(perf.frequency, perf.max_frequency)
        }

        /// Query live engine clock frequency (MHz) for `node` on `luid` via
        /// `D3DKMTQueryAdapterInfo(KMTQAITYPE_NODEPERFDATA)`. Opens and closes
        /// the adapter handle immediately so WDDM adapter teardown/TDR is never
        /// pinned across driver reloads.
        fn query_node_clock_mhz(&self, luid: Luid, node: u32) -> Option<u32> {
            let (Some(open), Some(query), Some(close)) = (self.open_adapter, self.query_adapter_info, self.close_adapter) else {
                return None;
            };
            let mut oa = D3dkmtOpenAdapterFromLuid { adapter_luid: luid, h_adapter: 0 };
            // SAFETY: oa is a valid in/out D3DKMT_OPENADAPTERFROMLUID.
            if unsafe { open(&mut oa) } != 0 || oa.h_adapter == 0 {
                return None;
            }
            let mhz = self.query_node_perf_mhz(query, oa.h_adapter, node);
            let ca = D3dkmtCloseAdapter { h_adapter: oa.h_adapter };
            // SAFETY: oa.h_adapter came from D3DKMTOpenAdapterFromLuid and is closed once.
            unsafe { close(&ca) };
            mhz
        }

        /// Probe `KMTQAITYPE_NODEMETADATA` and `KMTQAITYPE_NODEPERFDATA` for
        /// each node of `luid` to identify dedicated video encode/decode
        /// engines and the primary 3D/compute clock node:
        /// `(encode_mask, decode_mask, clock_node)`.
        fn probe_node_meta(&self, luid: Luid, node_count: u32) -> (u64, u64, Option<u32>) {
            let (Some(open), Some(query), Some(close)) = (self.open_adapter, self.query_adapter_info, self.close_adapter) else {
                return (0, 0, None);
            };
            if node_count == 0 {
                return (0, 0, None);
            }
            let mut oa = D3dkmtOpenAdapterFromLuid { adapter_luid: luid, h_adapter: 0 };
            // SAFETY: oa is a valid in/out D3DKMT_OPENADAPTERFROMLUID.
            if unsafe { open(&mut oa) } != 0 || oa.h_adapter == 0 {
                return (0, 0, None);
            }
            let h = oa.h_adapter;
            let (mut enc_mask, mut dec_mask) = (0u64, 0u64);
            let mut three_d_clock: Option<u32> = None;
            let mut fallback_clock: Option<u32> = None;
            for node in 0..node_count.min(MAX_NODES) {
                let mut meta = D3dkmtNodeMetadata {
                    node_ordinal_and_adapter_index: node,
                    engine_type: 0,
                    friendly_name: [0; 32],
                    flags: 0,
                    gpu_mmu_supported: 0,
                    io_mmu_supported: 0,
                };
                let mut qi = D3dkmtQueryAdapterInfo {
                    h_adapter: h,
                    query_type: KMTQAITYPE_NODEMETADATA,
                    private_driver_data: (&mut meta as *mut D3dkmtNodeMetadata).cast(),
                    private_driver_data_size: std::mem::size_of::<D3dkmtNodeMetadata>() as u32,
                };
                // SAFETY: qi points to meta with exact packed SDK size (78 bytes).
                if unsafe { query(&mut qi) } == 0 {
                    let et = meta.engine_type;
                    let fname_raw = meta.friendly_name;
                    let fname = crate::win::from_wide(&fname_raw);
                    match classify_node_engine(et, &fname) {
                        NodeEngineKind::VideoEncode => enc_mask |= 1u64 << node,
                        NodeEngineKind::VideoDecode => dec_mask |= 1u64 << node,
                        NodeEngineKind::ThreeD => {
                            if three_d_clock.is_none() && self.query_node_perf_mhz(query, h, node).is_some() {
                                three_d_clock = Some(node);
                            }
                        }
                        NodeEngineKind::Other => {
                            if three_d_clock.is_none()
                                && fallback_clock.is_none()
                                && !fname.to_ascii_lowercase().contains("video")
                                && self.query_node_perf_mhz(query, h, node).is_some()
                            {
                                fallback_clock = Some(node);
                            }
                        }
                    }
                }
            }
            let ca = D3dkmtCloseAdapter { h_adapter: h };
            // SAFETY: h came from D3DKMTOpenAdapterFromLuid and is closed once.
            unsafe { close(&ca) };
            (enc_mask, dec_mask, three_d_clock.or(fallback_clock))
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

        /// Probe engine nodes once at startup and return a bitmask of valid nodes
        /// (`1u64 << node`). Returns `0` only if `node_count == 0` or every node
        /// query fails (callers treat `0` as "all `0..node_count`" so recovery works).
        fn probe_nodes(&self, luid: Luid, node_count: u32) -> u64 {
            let mut mask = 0u64;
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_NODE, luid, 0);
            for node in 0..node_count.min(MAX_NODES) {
                qs.query_id = node;
                qs.query_result[..2].fill(0);
                // SAFETY: qs has exact Windows SDK size 0x328.
                if unsafe { (self.query_statistics)(&mut qs) } == 0 {
                    mask |= 1u64 << node;
                }
            }
            mask
        }

        /// Read cumulative `RunningTime` (100ns) for each valid engine node of
        /// an adapter, keeping indices aligned to `0..node_count` so
        /// `encode_mask` / `decode_mask` bit positions stay exact.
        /// Failed per-node queries record `None` instead of `0` so recovery never
        /// produces a bogus spike against a zero baseline.
        fn query_nodes(&self, luid: Luid, node_count: u32, valid_node_mask: u64, out: &mut Vec<Option<i64>>) -> bool {
            out.clear();
            let count = node_count.min(MAX_NODES);
            if count == 0 {
                return false;
            }
            out.resize(count as usize, None);
            let mut mask = if valid_node_mask != 0 {
                valid_node_mask
            } else if count >= 64 {
                u64::MAX
            } else {
                (1u64 << count) - 1
            };
            let mut any = false;
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_NODE, luid, 0);
            while mask != 0 {
                let node = mask.trailing_zeros();
                mask &= mask - 1;
                if node >= count {
                    break;
                }
                qs.query_id = node;
                qs.query_result[..2].fill(0);
                // SAFETY: qs has exact Windows SDK size 0x328.
                if unsafe { (self.query_statistics)(&mut qs) } == 0 {
                    // SAFETY: D3dkmtNodeInfoHead fits inside query_result[..2].
                    let head = unsafe { std::ptr::read_unaligned(qs.query_result.as_ptr().cast::<D3dkmtNodeInfoHead>()) };
                    out[node as usize] = Some(head.running_time);
                    any = true;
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
        is_integrated: bool,
        segment_mask: u64,
        node_count: u32,
        valid_node_mask: u64,
        encode_mask: u64,
        decode_mask: u64,
        clock_node: Option<u32>,
        mem_used: Option<u64>,
        mem_total: Option<u64>,
        prev_nodes: Vec<Option<i64>>,
        cur_nodes: Vec<Option<i64>>,
        /// its engines were read once, and cannot be read now
        answered: bool,
        lost: bool,
    }

    /// Minimal D3DKMT handle for an NVML-covered WDDM adapter, used only for
    /// per-process committed GPU memory (NVML reports N/A under WDDM). Never
    /// registers device series so nothing is counted twice.
    struct MemOnlyAdapter {
        luid: Luid,
        segment_mask: u64,
    }

    pub(crate) struct WinGpu {
        adapters: Vec<GenericAdapter>,
        nvml_mem_adapters: Vec<MemOnlyAdapter>,
        d3dkmt: Option<D3dkmtFns>,
        gdi32_lib: Option<HMODULE>,
    }

    impl Drop for WinGpu {
        fn drop(&mut self) {
            self.adapters.clear();
            self.nvml_mem_adapters.clear();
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
        /// NVML (up to `max_adapters`), plus memory-only WDDM handles for
        /// NVML-covered adapters so per-process `gpu_mem` works under WDDM.
        /// Returns `None` if `dxgi.dll` is absent or no eligible adapter exists.
        pub(crate) fn load(nvml_active: bool, nvml_pci: &[(u32, u32)], max_adapters: usize) -> Option<WinGpu> {
            if max_adapters == 0 && !nvml_active {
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
            let mut wg = WinGpu { adapters: Vec::new(), nvml_mem_adapters: Vec::new(), d3dkmt: None, gdi32_lib };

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
            let max_nvml_mem = crate::collect::nvml::MAX_DEVS;
            for i in 0..MAX_ENUM_ADAPTERS {
                if wg.adapters.len() == max_adapters && (!nvml_active || wg.nvml_mem_adapters.len() >= max_nvml_mem) {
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
                if seen_luids.contains(&luid_u64) {
                    continue;
                }
                let dedicated_total = desc.dedicated_video_memory as u64;
                let shared_total = desc.shared_system_memory as u64;
                let is_integrated = is_integrated_adapter(dedicated_total, shared_total, adapter_type);
                if is_nvml_covered_adapter(desc.vendor_id, pci, nvml_active, nvml_pci) {
                    seen_luids.push(luid_u64);
                    if wg.nvml_mem_adapters.len() < max_nvml_mem
                        && let Some(d) = wg.d3dkmt
                        && let Some((nb_segments, _)) = d.query_adapter_counts(desc.adapter_luid)
                    {
                        let (_, valid_mask, aperture_mask) = d.probe_segments(desc.adapter_luid, nb_segments);
                        let segment_mask = select_segment_mask(dedicated_total, is_integrated, nb_segments, valid_mask, aperture_mask);
                        if segment_mask != 0 {
                            wg.nvml_mem_adapters.push(MemOnlyAdapter { luid: desc.adapter_luid, segment_mask });
                        }
                    }
                    continue;
                }
                if wg.adapters.len() == max_adapters {
                    continue;
                }
                seen_luids.push(luid_u64);

                let (nb_segments, node_count) = wg.d3dkmt.and_then(|d| d.query_adapter_counts(desc.adapter_luid)).unwrap_or((0, 0));
                let valid_node_mask = wg.d3dkmt.map_or(0, |d| d.probe_nodes(desc.adapter_luid, node_count));
                let (encode_mask, decode_mask, clock_node) = wg.d3dkmt.map_or((0, 0, None), |d| d.probe_node_meta(desc.adapter_luid, node_count));
                let (initial_segs, valid_mask, aperture_mask) = wg.d3dkmt.map_or((None, 0, 0), |d| d.probe_segments(desc.adapter_luid, nb_segments));
                let segment_mask = select_segment_mask(dedicated_total, is_integrated, nb_segments, valid_mask, aperture_mask);
                let (mem_used, mem_total) = resolve_vram(dedicated_total, shared_total, is_integrated, initial_segs);
                wg.adapters.push(GenericAdapter {
                    name,
                    vendor: vendor_name(desc.vendor_id),
                    luid: desc.adapter_luid,
                    dedicated_total,
                    shared_total,
                    is_integrated,
                    segment_mask,
                    node_count,
                    valid_node_mask,
                    encode_mask,
                    decode_mask,
                    clock_node,
                    mem_used,
                    mem_total,
                    prev_nodes: Vec::with_capacity(node_count as usize),
                    cur_nodes: Vec::with_capacity(node_count as usize),
                    answered: false,
                    lost: false,
                });
            }

            if wg.adapters.is_empty() && wg.nvml_mem_adapters.is_empty() { None } else { Some(wg) }
        }

        pub(crate) fn n(&self) -> usize {
            self.adapters.len()
        }

        pub(crate) fn has_nvml_mem(&self) -> bool {
            !self.nvml_mem_adapters.is_empty()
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

        pub(crate) fn has_encode(&self, i: usize) -> bool {
            self.adapters[i].encode_mask != 0
        }

        pub(crate) fn has_decode(&self, i: usize) -> bool {
            self.adapters[i].decode_mask != 0
        }

        pub(crate) fn has_clock(&self, i: usize) -> bool {
            self.adapters[i].clock_node.is_some()
        }

        /// Sample GPU `i`. Engine utilization (`gN.u`, plus `gN.enc`/`gN.dec`
        /// when dedicated video engines exist) and live GPU clock (`gN.sm` via
        /// `KMTQAITYPE_NODEPERFDATA`) run every call; VRAM segment queries run
        /// only when `read_mem` is true (cadenced to 5 s, matching NVML) and
        /// are held in `ad.mem_used`/`ad.mem_total` between medium ticks.
        pub(crate) fn sample(&mut self, i: usize, dt_s: f64, read_mem: bool) -> GenericGpuStats {
            let d3dkmt = self.d3dkmt;
            let ad = &mut self.adapters[i];
            if read_mem {
                let segs = d3dkmt.and_then(|d| d.query_segments(ad.luid, ad.segment_mask));
                let (mem_used, mem_total) = resolve_vram(ad.dedicated_total, ad.shared_total, ad.is_integrated, segs);
                ad.mem_used = mem_used;
                ad.mem_total = mem_total;
            }

            let mut util = None;
            let mut enc = None;
            let mut dec = None;
            if let Some(d) = d3dkmt
                && d.query_nodes(ad.luid, ad.node_count, ad.valid_node_mask, &mut ad.cur_nodes)
            {
                (ad.answered, ad.lost) = (true, false);
                util = node_utilization_pct(&ad.prev_nodes, &ad.cur_nodes, dt_s);
                enc = node_utilization_pct_masked(&ad.prev_nodes, &ad.cur_nodes, dt_s, ad.encode_mask);
                dec = node_utilization_pct_masked(&ad.prev_nodes, &ad.cur_nodes, dt_s, ad.decode_mask);
                std::mem::swap(&mut ad.prev_nodes, &mut ad.cur_nodes);
            } else {
                // Clear baseline on failure so recovery primes cleanly instead of
                // dividing multi-interval work by a single-tick dt_s.
                ad.prev_nodes.clear();
                ad.lost = ad.answered;
            }
            let sm_mhz = if !ad.lost { d3dkmt.and_then(|d| ad.clock_node.and_then(|node| d.query_node_clock_mhz(ad.luid, node))) } else { None };
            GenericGpuStats { util, mem_used: ad.mem_used, mem_total: ad.mem_total, enc, dec, sm_mhz }
        }

        /// Query cumulative WDDM `(running_time_100ns, committed_bytes)` using
        /// an already-opened process handle (`PROCESS_QUERY_INFORMATION`).
        pub(crate) fn query_proc_stats_handle(&self, proc_h: crate::win::ffi::HANDLE) -> Option<(i64, u64)> {
            let d = self.d3dkmt?;
            query_adapters_proc_stats(d, proc_h, &self.adapters)
        }

        /// Query WDDM per-process committed GPU memory on NVML-covered adapters
        /// using an already-opened process handle (`PROCESS_QUERY_INFORMATION`).
        pub(crate) fn query_proc_nvml_mem_handle(&self, proc_h: crate::win::ffi::HANDLE) -> Option<u64> {
            let d = self.d3dkmt?;
            query_mem_only_proc_bytes(d, proc_h, &self.nvml_mem_adapters)
        }
    }

    fn query_mem_only_proc_bytes(d: D3dkmtFns, proc_h: crate::win::ffi::HANDLE, adapters: &[MemOnlyAdapter]) -> Option<u64> {
        let mut total_mem = 0u64;
        let mut any = false;
        for ad in adapters {
            let mut qp = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_PROCESS, ad.luid, 0);
            qp.h_process = proc_h;
            // SAFETY: qp has exact SDK size 0x328 and valid process handle.
            if unsafe { (d.query_statistics)(&mut qp) } != 0 {
                continue;
            }
            let mut mask = ad.segment_mask;
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_PROCESS_SEGMENT, ad.luid, 0);
            qs.h_process = proc_h;
            while mask != 0 {
                let seg = mask.trailing_zeros();
                mask &= mask - 1;
                qs.query_id = seg;
                qs.query_result[0] = 0;
                // SAFETY: qs has exact SDK size 0x328 and valid process handle.
                if unsafe { (d.query_statistics)(&mut qs) } == 0 {
                    total_mem = total_mem.saturating_add(qs.query_result[0]);
                    any = true;
                }
            }
        }
        any.then_some(total_mem)
    }

    fn query_adapters_proc_stats(d: D3dkmtFns, proc_h: crate::win::ffi::HANDLE, adapters: &[GenericAdapter]) -> Option<(i64, u64)> {
        let mut total_rt = 0i64;
        let mut total_mem = 0u64;
        let mut any = false;
        for ad in adapters {
            // Fast 1-syscall pre-check: skip per-node and per-segment ioctls
            // completely for processes with no WDDM device/context on `ad`.
            let mut qp = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_PROCESS, ad.luid, 0);
            qp.h_process = proc_h;
            // SAFETY: qp has exact SDK size 0x328 and valid process handle.
            if unsafe { (d.query_statistics)(&mut qp) } != 0 {
                continue;
            }
            let mut nmask = if ad.valid_node_mask != 0 {
                ad.valid_node_mask
            } else if ad.node_count >= 64 {
                u64::MAX
            } else {
                (1u64 << ad.node_count) - 1
            };
            let mut qn = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_PROCESS_NODE, ad.luid, 0);
            qn.h_process = proc_h;
            while nmask != 0 {
                let node = nmask.trailing_zeros();
                nmask &= nmask - 1;
                qn.query_id = node;
                qn.query_result[0] = 0;
                // SAFETY: qn has exact SDK size 0x328 and valid process handle.
                if unsafe { (d.query_statistics)(&mut qn) } == 0 {
                    total_rt = total_rt.saturating_add((qn.query_result[0] as i64).max(0));
                    any = true;
                }
            }
            let mut mask = ad.segment_mask;
            let mut qs = D3dkmtQueryStatistics::new(D3DKMT_QUERYSTATISTICS_PROCESS_SEGMENT, ad.luid, 0);
            qs.h_process = proc_h;
            while mask != 0 {
                let seg = mask.trailing_zeros();
                mask &= mask - 1;
                qs.query_id = seg;
                qs.query_result[0] = 0;
                // SAFETY: qs has exact SDK size 0x328 and valid process handle.
                if unsafe { (d.query_statistics)(&mut qs) } == 0 {
                    total_mem = total_mem.saturating_add(qs.query_result[0]);
                    any = true;
                }
            }
        }
        any.then_some((total_rt, total_mem))
    }

    struct DxCoreFactory(*mut c_void);
    impl Drop for DxCoreFactory {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: live IDXCoreAdapterFactory COM pointer.
                unsafe {
                    let vtbl = *(self.0 as *const *const IDXCoreAdapterFactoryVtbl);
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }

    struct DxCoreList(*mut c_void);
    impl Drop for DxCoreList {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: live IDXCoreAdapterList COM pointer.
                unsafe {
                    let vtbl = *(self.0 as *const *const IDXCoreAdapterListVtbl);
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }

    struct DxCoreAdapter(*mut c_void);
    impl Drop for DxCoreAdapter {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: live IDXCoreAdapter COM pointer.
                unsafe {
                    let vtbl = *(self.0 as *const *const IDXCoreAdapterVtbl);
                    ((*vtbl).release)(self.0);
                }
            }
        }
    }

    impl DxCoreAdapter {
        fn is_attr(&self, attr: &Guid) -> bool {
            // SAFETY: self.0 is a live IDXCoreAdapter COM pointer.
            unsafe {
                let vtbl = *(self.0 as *const *const IDXCoreAdapterVtbl);
                ((*vtbl).is_attribute_supported)(self.0, attr)
            }
        }

        fn prop_bytes(&self, prop: u32, buf: &mut [u8]) -> bool {
            // SAFETY: self.0 is a live IDXCoreAdapter COM pointer and buf is writable.
            let hr = unsafe {
                let vtbl = *(self.0 as *const *const IDXCoreAdapterVtbl);
                ((*vtbl).get_property)(self.0, prop, buf.len(), buf.as_mut_ptr().cast())
            };
            hr >= 0
        }

        fn description(&self) -> String {
            let mut sz = 0usize;
            // SAFETY: self.0 is a live IDXCoreAdapter COM pointer.
            let hr = unsafe {
                let vtbl = *(self.0 as *const *const IDXCoreAdapterVtbl);
                ((*vtbl).get_property_size)(self.0, DXCORE_PROP_DRIVER_DESCRIPTION, &mut sz)
            };
            if hr < 0 || sz == 0 || sz > 4096 {
                return String::new();
            }
            let mut buf = vec![0u8; sz];
            if !self.prop_bytes(DXCORE_PROP_DRIVER_DESCRIPTION, &mut buf) {
                return String::new();
            }
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..end]).into_owned()
        }
    }

    /// Hardware NPU (MCDM compute-only accelerator) discovered via `dxcore.dll`
    /// (`DXCORE_ADAPTER_ATTRIBUTE_D3D12_GENERIC_ML` without `D3D12_GRAPHICS`)
    /// and sampled via `gdi32.dll` `D3DKMTQueryStatistics` — covers Qualcomm
    /// Hexagon NPU (Snapdragon X / X2), Intel AI Boost, and AMD Ryzen AI.
    pub(crate) struct WinNpu {
        ad: GenericAdapter,
        d3dkmt: D3dkmtFns,
        gdi32_lib: HMODULE,
    }

    impl Drop for WinNpu {
        fn drop(&mut self) {
            if !self.gdi32_lib.is_null() {
                // SAFETY: module handle came from LoadLibraryExW in WinNpu::load.
                unsafe { FreeLibrary(self.gdi32_lib) };
                self.gdi32_lib = std::ptr::null_mut();
            }
        }
    }

    impl WinNpu {
        pub(crate) fn load() -> Option<WinNpu> {
            let dxcore_name = crate::win::wide("dxcore.dll");
            // SAFETY: NUL-terminated DLL name searched in System32 only.
            let dxcore_lib = unsafe { LoadLibraryExW(dxcore_name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
            if dxcore_lib.is_null() {
                return None;
            }
            let _dxcore_guard = DllGuard(dxcore_lib);

            // SAFETY: dxcore_lib is live; DXCoreCreateAdapterFactory matches dxcore.h.
            let create_factory: FnDXCoreCreateAdapterFactory = unsafe { sym(dxcore_lib, c"DXCoreCreateAdapterFactory") }?;
            let mut fac_raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: valid IID and out-pointer.
            if unsafe { create_factory(&IID_IDXCORE_ADAPTER_FACTORY, &mut fac_raw) } < 0 || fac_raw.is_null() {
                return None;
            }
            let factory = DxCoreFactory(fac_raw);

            let mut list_raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: factory.0 is a live IDXCoreAdapterFactory COM pointer.
            let hr = unsafe {
                let vtbl = *(factory.0 as *const *const IDXCoreAdapterFactoryVtbl);
                ((*vtbl).create_adapter_list)(factory.0, 1, &DXCORE_ATTR_D3D12_GENERIC_ML, &IID_IDXCORE_ADAPTER_LIST, &mut list_raw)
            };
            if hr < 0 || list_raw.is_null() {
                return None;
            }
            let list = DxCoreList(list_raw);

            // SAFETY: list.0 is a live IDXCoreAdapterList COM pointer.
            let count = unsafe {
                let vtbl = *(list.0 as *const *const IDXCoreAdapterListVtbl);
                ((*vtbl).get_adapter_count)(list.0)
            }
            .min(MAX_ENUM_ADAPTERS);

            let mut found: Option<(String, Luid, u64, u64)> = None;
            for i in 0..count {
                let mut ad_raw: *mut c_void = std::ptr::null_mut();
                // SAFETY: list.0 is live and i < count.
                let hr = unsafe {
                    let vtbl = *(list.0 as *const *const IDXCoreAdapterListVtbl);
                    ((*vtbl).get_adapter)(list.0, i, &IID_IDXCORE_ADAPTER, &mut ad_raw)
                };
                if hr < 0 || ad_raw.is_null() {
                    continue;
                }
                let ad = DxCoreAdapter(ad_raw);
                let mut is_hw = [0u8; 1];
                if !ad.prop_bytes(DXCORE_PROP_IS_HARDWARE, &mut is_hw) || is_hw[0] == 0 {
                    continue;
                }
                // Skip GPUs (which support D3D12 Graphics as well as Generic ML).
                if ad.is_attr(&DXCORE_ATTR_D3D12_GRAPHICS) {
                    continue;
                }
                let mut luid_bytes = [0u8; 8];
                if !ad.prop_bytes(DXCORE_PROP_INSTANCE_LUID, &mut luid_bytes) {
                    continue;
                }
                let luid = Luid {
                    low_part: u32::from_le_bytes([luid_bytes[0], luid_bytes[1], luid_bytes[2], luid_bytes[3]]),
                    high_part: i32::from_le_bytes([luid_bytes[4], luid_bytes[5], luid_bytes[6], luid_bytes[7]]),
                };
                let mut ded_b = [0u8; 8];
                let mut sh_b = [0u8; 8];
                let ded = if ad.prop_bytes(DXCORE_PROP_DEDICATED_ADAPTER_MEMORY, &mut ded_b) { u64::from_le_bytes(ded_b) } else { 0 };
                let sh = if ad.prop_bytes(DXCORE_PROP_SHARED_SYSTEM_MEMORY, &mut sh_b) { u64::from_le_bytes(sh_b) } else { 0 };
                let name = clean_npu_name(&ad.description());
                found = Some((name, luid, ded, sh));
                break;
            }
            let (name, luid, dedicated_total, shared_total) = found?;

            let gdi_name = crate::win::wide("gdi32.dll");
            // SAFETY: NUL-terminated DLL name searched in System32 only.
            let gdi32_lib = unsafe { LoadLibraryExW(gdi_name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
            if gdi32_lib.is_null() {
                return None;
            }
            // SAFETY: gdi32_lib is live; D3DKMTQueryStatistics matches d3dkmthk.h.
            let Some(query_statistics) = (unsafe { sym::<FnD3dkmtQueryStatistics>(gdi32_lib, c"D3DKMTQueryStatistics") }) else {
                unsafe { FreeLibrary(gdi32_lib) };
                return None;
            };
            let d3dkmt = D3dkmtFns { query_statistics, open_adapter: None, query_adapter_info: None, close_adapter: None };
            let (nb_segments, node_count) = d3dkmt.query_adapter_counts(luid).unwrap_or((0, 0));
            if node_count == 0 && nb_segments == 0 {
                unsafe { FreeLibrary(gdi32_lib) };
                return None;
            }
            let valid_node_mask = d3dkmt.probe_nodes(luid, node_count);
            let (initial_segs, valid_mask, aperture_mask) = d3dkmt.probe_segments(luid, nb_segments);
            let segment_mask = select_segment_mask(dedicated_total, true, nb_segments, valid_mask, aperture_mask);
            let (mem_used, mem_total) = resolve_vram(dedicated_total, shared_total, true, initial_segs);
            Some(WinNpu {
                ad: GenericAdapter {
                    name,
                    vendor: "other",
                    luid,
                    dedicated_total,
                    shared_total,
                    is_integrated: true,
                    segment_mask,
                    node_count,
                    valid_node_mask,
                    encode_mask: 0,
                    decode_mask: 0,
                    clock_node: None,
                    mem_used,
                    mem_total,
                    prev_nodes: Vec::with_capacity(node_count as usize),
                    cur_nodes: Vec::with_capacity(node_count as usize),
                    answered: false,
                    lost: false,
                },
                d3dkmt,
                gdi32_lib,
            })
        }

        pub(crate) fn name(&self) -> &str {
            &self.ad.name
        }

        pub(crate) fn sample(&mut self, dt_s: f64, read_mem: bool) -> GenericGpuStats {
            let ad = &mut self.ad;
            if read_mem {
                let segs = self.d3dkmt.query_segments(ad.luid, ad.segment_mask);
                let (mem_used, mem_total) = resolve_vram(ad.dedicated_total, ad.shared_total, true, segs);
                ad.mem_used = mem_used;
                ad.mem_total = mem_total;
            }
            let mut util = None;
            if self.d3dkmt.query_nodes(ad.luid, ad.node_count, ad.valid_node_mask, &mut ad.cur_nodes) {
                (ad.answered, ad.lost) = (true, false);
                util = node_utilization_pct(&ad.prev_nodes, &ad.cur_nodes, dt_s);
                std::mem::swap(&mut ad.prev_nodes, &mut ad.cur_nodes);
            } else {
                ad.prev_nodes.clear();
                ad.lost = ad.answered;
            }
            GenericGpuStats { util, mem_used: ad.mem_used, mem_total: ad.mem_total, enc: None, dec: None, sm_mhz: None }
        }

        /// Query cumulative WDDM `(running_time_100ns, committed_bytes)` using
        /// an already-opened process handle (`PROCESS_QUERY_INFORMATION`).
        pub(crate) fn query_proc_stats_handle(&self, proc_h: crate::win::ffi::HANDLE) -> Option<(i64, u64)> {
            query_adapters_proc_stats(self.d3dkmt, proc_h, std::slice::from_ref(&self.ad))
        }
    }
}

#[cfg(windows)]
pub(crate) use imp::{WinGpu, WinNpu};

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
        assert_eq!(std::mem::size_of::<D3dkmtNodeMetadata>(), 78);
        assert_eq!(std::mem::size_of::<D3dkmtNodePerfData>(), 56);
        assert_eq!(std::mem::offset_of!(D3dkmtNodePerfData, frequency), 8);
        assert_eq!(std::mem::offset_of!(D3dkmtNodePerfData, max_frequency), 16);
        assert_eq!(std::mem::offset_of!(D3dkmtNodePerfData, max_transition_latency), 48);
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
            assert_eq!(std::mem::offset_of!(IDXCoreAdapterFactoryVtbl, create_adapter_list), 3 * ptr);
            assert_eq!(std::mem::offset_of!(IDXCoreAdapterListVtbl, get_adapter), 3 * ptr);
            assert_eq!(std::mem::offset_of!(IDXCoreAdapterListVtbl, get_adapter_count), 4 * ptr);
            assert_eq!(std::mem::offset_of!(IDXCoreAdapterVtbl, is_attribute_supported), 4 * ptr);
            assert_eq!(std::mem::offset_of!(IDXCoreAdapterVtbl, get_property), 6 * ptr);
            assert_eq!(std::mem::offset_of!(IDXCoreAdapterVtbl, get_property_size), 7 * ptr);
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
        let mib = 1024 * 1024u64;

        // Discrete GPU with D3DKMT dedicated + aperture segments: uses dedicated VRAM only
        let mut segs = SegmentTotals::default();
        segs.add_segment(8 * gib, 3 * gib, false);
        segs.add_segment(16 * gib, 512 * mib, true);
        assert!(!is_integrated_adapter(8 * gib, 16 * gib, Some(0x13)));
        assert_eq!(resolve_vram(8 * gib, 16 * gib, false, Some(segs)), (Some(3 * gib), Some(8 * gib)));

        // Integrated GPU (Qualcomm Adreno X2-90 / Intel iGPU): 128 MiB dummy
        // dedicated carveout (0 used) + shared system memory (205 MiB used of 8003 MiB)
        let mut adreno = SegmentTotals::default();
        adreno.add_segment(128 * mib, 0, false);
        adreno.add_segment(32 * gib, 60 * mib, true);
        adreno.add_segment(32 * gib, 145 * mib, true);
        assert!(is_integrated_adapter(128 * mib, 8003 * mib, Some(0x232b)));
        assert!(is_integrated_adapter(128 * mib, 8003 * mib, None));
        assert_eq!(resolve_vram(128 * mib, 8003 * mib, true, Some(adreno)), (Some(205 * mib), Some((128 + 8003) * mib)));

        // Pure UMA integrated GPU (dedicated_total == 0) with aperture segments: uses shared memory
        let mut igpu = SegmentTotals::default();
        igpu.add_segment(16 * gib, 2 * gib, true);
        assert!(is_integrated_adapter(0, 16 * gib, None));
        assert_eq!(resolve_vram(0, 16 * gib, true, Some(igpu)), (Some(2 * gib), Some(16 * gib)));

        // Integrated GPU where DXGI shared_total == 0 falls back to D3DKMT commit_limit
        assert_eq!(resolve_vram(0, 0, true, Some(igpu)), (Some(2 * gib), Some(16 * gib)));

        // Without D3DKMT segments: keep mem_used None (no per-process Adapter3 fallback), report total from descriptor
        assert_eq!(resolve_vram(8 * gib, 16 * gib, false, None), (None, Some(8 * gib)));
        assert_eq!(resolve_vram(0, 16 * gib, true, None), (None, Some(16 * gib)));
        assert_eq!(resolve_vram(0, 0, true, None), (None, None));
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

        // Masked per-engine utilization (e.g. VideoEncode on node 1, VideoDecode on node 2)
        let prev = [Some(0), Some(1_000_000), Some(2_000_000)];
        let cur = [Some(8_000_000), Some(4_000_000), Some(3_000_000)];
        assert_eq!(node_utilization_pct_masked(&prev, &cur, 1.0, 1 << 1), Some(30));
        assert_eq!(node_utilization_pct_masked(&prev, &cur, 1.0, 1 << 2), Some(10));
        assert_eq!(node_utilization_pct_masked(&prev, &cur, 1.0, 0), None);
    }

    #[test]
    fn vendor_names_and_clean_adapter_name() {
        assert_eq!(vendor_name(VENDOR_NVIDIA), "nvidia");
        assert_eq!(vendor_name(VENDOR_AMD), "amd");
        assert_eq!(vendor_name(VENDOR_INTEL), "intel");
        assert_eq!(vendor_name(VENDOR_QUALCOMM_PCI), "qualcomm");
        assert_eq!(vendor_name(VENDOR_QUALCOMM_ACPI), "qualcomm");
        assert_eq!(vendor_name(0x1AF4), "other");
        assert_eq!(clean_adapter_name("  AMD Radeon RX 7900 XTX  "), "AMD Radeon RX 7900 XTX");
        assert_eq!(clean_adapter_name("Qualcomm(R) Adreno(TM) X2-90 GPU"), "Qualcomm Adreno X2-90");
        assert_eq!(clean_adapter_name("Intel(R) UHD Graphics 770"), "Intel UHD Graphics 770");
        assert_eq!(clean_adapter_name("   "), "GPU");
        assert_eq!(clean_npu_name("Snapdragon(R) X2 Elite - X2E88100 - Qualcomm(R) Hexagon(TM) NPU"), "Qualcomm Hexagon NPU");
        assert_eq!(clean_npu_name("Intel(R) AI Boost"), "Intel AI Boost");
        assert_eq!(clean_npu_name("   "), "NPU");
        let long = "é".repeat(40);
        let cleaned = clean_adapter_name(&long);
        assert!(cleaned.len() <= 63 && cleaned.is_char_boundary(cleaned.len()));
        assert_eq!(Luid { low_part: 0x0000_1234, high_part: 1 }.as_u64(), 0x0000_0001_0000_1234);

        // WDDM engine classification: standard DXGK types + direction-explicit named nodes;
        // ambiguous/shared video nodes (e.g. Qualcomm Adreno "Video Engine 1/2/3") stay Other.
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_3D, ""), NodeEngineKind::ThreeD);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_VIDEO_DECODE, ""), NodeEngineKind::VideoDecode);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_VIDEO_ENCODE, ""), NodeEngineKind::VideoEncode);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Video Decode 0"), NodeEngineKind::VideoDecode);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Video Encode 0"), NodeEngineKind::VideoEncode);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Video Encode/Decode"), NodeEngineKind::Other);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Video Engine 1"), NodeEngineKind::Other);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Video Engine 2"), NodeEngineKind::Other);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Video Codec"), NodeEngineKind::Other);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Compute"), NodeEngineKind::Other);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "HW Rotator"), NodeEngineKind::Other);
        assert_eq!(classify_node_engine(DXGK_ENGINE_TYPE_OTHER, "Decryption"), NodeEngineKind::Other);

        // WDDM node clock Hz -> MHz conversion
        assert_eq!(node_clock_mhz(0, 0), None);
        assert_eq!(node_clock_mhz(0, 1_700_000_000), Some(0));
        assert_eq!(node_clock_mhz(310_000_000, 1_700_000_000), Some(310));
        assert_eq!(node_clock_mhz(1_950_000_000, 2_130_000_000), Some(1950));
        assert_eq!(node_clock_mhz(38_092_800_000, 38_092_800_000), None);

        // Per-process WDDM GPU % delta
        assert_eq!(proc_gpu_pct(None, 1_000_000, false, 1.0), None);
        assert_eq!(proc_gpu_pct(Some(1_000_000), 3_500_000, false, 1.0), Some(25.0));
        assert_eq!(proc_gpu_pct(Some(9_000_000), 2_000_000, true, 1.0), Some(20.0));
        assert_eq!(proc_gpu_pct(Some(1_000_000), 1_000_000, false, 0.0), None);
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
        apply_generic_sample(&mut s, dx_ids, GenericGpuStats { util: Some(42), mem_used: Some(1536 << 20), mem_total: Some(8192 << 20), ..Default::default() });
        assert_eq!(s.get(dx_ids[0]), 42);
        assert_eq!(s.get(dx_ids[1]), 1536);
        assert_eq!(s.get(dx_ids[2]), 8192);

        let mut info_text = String::from("os=windows\n");
        write_nvml_info(&mut info_text, 0, "RTX 4090");
        write_generic_info(&mut info_text, 1, "Intel(R) UHD Graphics 770", vendor_name(VENDOR_INTEL), Some("p.gpu"), Some("g1.t"));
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
        assert_eq!(gpus[1].power.as_deref(), Some("p.gpu"));
        assert_eq!(gpus[1].temp.as_deref(), Some("g1.t"));

        let npu_ids = register_npu_series(&mut reg);
        assert_eq!(reg.get(npu_ids[0]).name, "npu.u");
        assert_eq!(reg.get(npu_ids[1]).name, "npu.mem");
        assert_eq!(reg.get(npu_ids[2]).name, "npu.memt");
        s.reset(reg.count(), 1_700_000_001);
        apply_generic_sample(&mut s, npu_ids, GenericGpuStats { util: Some(15), mem_used: Some(474 << 20), mem_total: Some(8003 << 20), ..Default::default() });
        assert_eq!((s.get(npu_ids[0]), s.get(npu_ids[1]), s.get(npu_ids[2])), (15, 474, 8003));
    }

    #[test]
    fn selects_dedicated_segment_mask_for_discrete_gpus() {
        let gib = 1024 * 1024 * 1024u64;
        // Discrete GPU with 6 segments: 0 and 2 dedicated, 1,3,4,5 aperture -> poll only {0, 2}
        let valid = 0b11_1111u64;
        let aperture = 0b11_1010u64;
        assert_eq!(select_segment_mask(8 * gib, false, 6, valid, aperture), 0b00_0101u64);

        // Integrated GPU with a dummy dedicated carveout still polls ALL segments
        assert_eq!(select_segment_mask(128 << 20, true, 4, 0b1111, 0b1011), 0b1111);

        // Discrete GPU where a startup segment query failed -> keep polling all segments
        assert_eq!(select_segment_mask(8 * gib, false, 2, 0b01, 0b00), 0b11);
        assert_eq!(select_segment_mask(8 * gib, false, 6, 0b01_1111, 0b01_1010), 0b11_1111);

        // Discrete GPU where all probed segments are aperture -> fall back to all segments
        assert_eq!(select_segment_mask(8 * gib, false, 4, 0b1111, 0b1111), 0b1111);

        // Pure UMA integrated GPU (dedicated_total == 0) always polls all segments
        assert_eq!(select_segment_mask(0, true, 4, 0b1111, 0b1100), 0b1111);

        // Boundary segment counts: 0, 64, >64 (no shift overflow)
        assert_eq!(select_segment_mask(8 * gib, false, 0, 0, 0), 0);
        assert_eq!(select_segment_mask(0, true, 64, u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(select_segment_mask(0, true, 128, u64::MAX, u64::MAX), u64::MAX);
    }

    #[test]
    fn merges_wddm_gpu_mem_without_overwriting_nvml() {
        let mib = 1024 * 1024u64;

        // NVML WDDM: has per-process GPU %, lacks gpu_mem -> fills gpu_mem only, keeps NVML GPU %
        let (mut gpu, mut mem) = (Some(12.5), None);
        merge_win_gpu_proc(&mut gpu, &mut mem, None, 0, 0, Some(512 * mib));
        assert_eq!((gpu, mem), (Some(12.5), Some(512 * mib)));

        // NVML TCC / real value: already has gpu_mem -> never overwrites it
        let (mut gpu, mut mem) = (Some(12.5), Some(1024 * mib));
        merge_win_gpu_proc(&mut gpu, &mut mem, Some(99.0), 100, 64 * mib, Some(512 * mib));
        assert_eq!((gpu, mem), (Some(12.5), Some(1024 * mib)));

        // Idle NVIDIA WDDM process holding VRAM: fills gpu_mem, does not fabricate gpu %
        let (mut gpu, mut mem) = (None, None);
        merge_win_gpu_proc(&mut gpu, &mut mem, None, 0, 0, Some(256 * mib));
        assert_eq!((gpu, mem), (None, Some(256 * mib)));

        // Zero committed WDDM memory stays None
        let (mut gpu, mut mem) = (Some(2.0), None);
        merge_win_gpu_proc(&mut gpu, &mut mem, None, 0, 0, Some(0));
        assert_eq!((gpu, mem), (Some(2.0), None));

        // Non-NVML generic adapter only (unchanged behavior)
        let (mut gpu, mut mem) = (None, None);
        merge_win_gpu_proc(&mut gpu, &mut mem, Some(25.0), 100, 64 * mib, None);
        assert_eq!((gpu, mem), (Some(25.0), Some(64 * mib)));

        // Hybrid iGPU + NVML dGPU: sums committed memory when gpu_mem is None, preserves NVML gpu %
        let (mut gpu, mut mem) = (Some(40.0), None);
        merge_win_gpu_proc(&mut gpu, &mut mem, Some(5.0), 50, 32 * mib, Some(128 * mib));
        assert_eq!((gpu, mem), (Some(40.0), Some(160 * mib)));

        let (mut gpu, mut mem) = (None, None);
        merge_win_gpu_proc(&mut gpu, &mut mem, Some(5.0), 50, 32 * mib, Some(128 * mib));
        assert_eq!((gpu, mem), (Some(5.0), Some(160 * mib)));
    }
}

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
mod imp;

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

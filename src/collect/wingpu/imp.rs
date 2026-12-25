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

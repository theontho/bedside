use super::*;
use crate::sys::dlsym as sym;
use crate::win::Handle;
use crate::win::ffi::{
    BOOL, CreateFileW, DeviceIoControl, FILE_SHARE_READ, FILE_SHARE_WRITE, FreeLibrary, GENERIC_READ, HANDLE, HMODULE, INVALID_HANDLE_VALUE,
    LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW, OPEN_EXISTING,
};
use std::ffi::c_void;

// ---- wlanapi.dll

type FnWlanOpenHandle = unsafe extern "system" fn(u32, *mut c_void, *mut u32, *mut HANDLE) -> u32;
type FnWlanCloseHandle = unsafe extern "system" fn(HANDLE, *mut c_void) -> u32;
type FnWlanFreeMemory = unsafe extern "system" fn(*mut c_void);
type FnWlanEnumInterfaces = unsafe extern "system" fn(HANDLE, *mut c_void, *mut *mut WlanInterfaceInfoList) -> u32;
type FnWlanQueryInterface = unsafe extern "system" fn(HANDLE, *const Guid, u32, *mut c_void, *mut u32, *mut *mut c_void, *mut u32) -> u32;

#[derive(Clone, Copy)]
struct WlanFns {
    open_handle: FnWlanOpenHandle,
    close_handle: FnWlanCloseHandle,
    free_memory: FnWlanFreeMemory,
    enum_interfaces: FnWlanEnumInterfaces,
    query_interface: FnWlanQueryInterface,
}

/// RAII guard ensuring every `wlanapi.dll` allocation is freed via `WlanFreeMemory`.
struct WlanMem {
    free: FnWlanFreeMemory,
    ptr: *mut c_void,
}

impl Drop for WlanMem {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: ptr was allocated by WlanEnumInterfaces/WlanQueryInterface.
            unsafe { (self.free)(self.ptr) };
        }
    }
}

/// Dynamically loaded `wlanapi.dll` reader for Wi-Fi RSSI and link rate.
/// Gracefully stays inactive on headless Server SKUs or when WLAN AutoConfig
/// (`WlanSvc`) is stopped; retries opening the service handle only on rescan.
pub(crate) struct WinWifi {
    dll: HMODULE,
    fns: Option<WlanFns>,
    handle: HANDLE,
    dll_missing: bool,
    /// Set when `wlan_intf_opcode_realtime_connection_quality` returns
    /// `ERROR_NOT_SUPPORTED` / `ERROR_INVALID_PARAMETER` (pre-24H2 Windows),
    /// so subsequent ticks skip the guaranteed-failing RPC call.
    realtime_unsupported: bool,
}

impl Default for WinWifi {
    fn default() -> Self {
        Self { dll: std::ptr::null_mut(), fns: None, handle: std::ptr::null_mut(), dll_missing: false, realtime_unsupported: false }
    }
}

impl Drop for WinWifi {
    fn drop(&mut self) {
        self.close_handle();
        if !self.dll.is_null() {
            // SAFETY: dll came from LoadLibraryExW in load_dll.
            unsafe { FreeLibrary(self.dll) };
            self.dll = std::ptr::null_mut();
        }
    }
}

impl WinWifi {
    fn close_handle(&mut self) {
        if !self.handle.is_null()
            && let Some(fns) = self.fns
        {
            // SAFETY: handle came from WlanOpenHandle and is closed once.
            unsafe { (fns.close_handle)(self.handle, std::ptr::null_mut()) };
        }
        self.handle = std::ptr::null_mut();
        self.realtime_unsupported = false;
    }

    fn ensure_dll(&mut self) -> Option<WlanFns> {
        if let Some(fns) = self.fns {
            return Some(fns);
        }
        if self.dll_missing {
            return None;
        }
        let name = crate::win::wide("wlanapi.dll");
        // SAFETY: NUL-terminated DLL name searched in System32 only.
        let dll = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if dll.is_null() {
            self.dll_missing = true;
            return None;
        }
        // SAFETY: dll is a live wlanapi.dll module; signatures match wlanapi.h.
        let fns = (|| unsafe {
            Some(WlanFns {
                open_handle: sym(dll, c"WlanOpenHandle")?,
                close_handle: sym(dll, c"WlanCloseHandle")?,
                free_memory: sym(dll, c"WlanFreeMemory")?,
                enum_interfaces: sym(dll, c"WlanEnumInterfaces")?,
                query_interface: sym(dll, c"WlanQueryInterface")?,
            })
        })();
        match fns {
            Some(f) => {
                self.dll = dll;
                self.fns = Some(f);
                Some(f)
            }
            None => {
                // SAFETY: dll was loaded above and is not stored.
                unsafe { FreeLibrary(dll) };
                self.dll_missing = true;
                None
            }
        }
    }

    /// Attempt to load `wlanapi.dll` and open a client handle. Called at
    /// startup and again on the 60 s rescan if `WlanSvc` was previously down.
    pub(crate) fn try_open(&mut self) {
        if !self.handle.is_null() {
            return;
        }
        let Some(fns) = self.ensure_dll() else { return };
        let mut negotiated = 0u32;
        let mut h: HANDLE = std::ptr::null_mut();
        // SAFETY: client version 2 (Vista+); valid out-pointers.
        let rc = unsafe { (fns.open_handle)(2, std::ptr::null_mut(), &mut negotiated, &mut h) };
        if rc == 0 && !h.is_null() {
            self.handle = h;
        }
    }

    /// Read RSSI (dBm) and link rate (Mb/s) from the first connected Wi-Fi
    /// interface. Returns `None` when WLAN is unavailable or disconnected.
    pub(crate) fn sample(&mut self) -> Option<WifiSample> {
        let fns = self.fns?;
        if self.handle.is_null() {
            return None;
        }
        let mut list_ptr: *mut WlanInterfaceInfoList = std::ptr::null_mut();
        // SAFETY: self.handle is a live WLAN handle.
        let rc = unsafe { (fns.enum_interfaces)(self.handle, std::ptr::null_mut(), &mut list_ptr) };
        if rc != 0 || list_ptr.is_null() {
            if rc == ERROR_SERVICE_NOT_ACTIVE || rc == ERROR_INVALID_HANDLE {
                self.close_handle();
            }
            return None;
        }
        let _list_guard = WlanMem { free: fns.free_memory, ptr: list_ptr.cast() };
        // SAFETY: list_ptr is non-null and holds dwNumberOfItems entries; addr_of!
        // avoids constructing an &[WlanInterfaceInfo; 1] reference over ANYSIZE_ARRAY.
        let num = (unsafe { (*list_ptr).num_items } as usize).min(64);
        let items = if num == 0 {
            &[]
        } else {
            let base = unsafe { std::ptr::addr_of!((*list_ptr).items).cast::<WlanInterfaceInfo>() };
            // SAFETY: list_ptr holds `num` initialized WlanInterfaceInfo entries.
            unsafe { std::slice::from_raw_parts(base, num) }
        };

        for iface in items {
            if iface.state != WLAN_INTERFACE_STATE_CONNECTED {
                continue;
            }
            let mut state = iface.state;
            let mut quality: Option<u32> = None;
            let mut tx_rate = 0u32;
            let mut rx_rate = 0u32;
            let mut rt_rssi: Option<i32> = None;

            // 1) Prefer `wlan_intf_opcode_realtime_connection_quality`
            //    (Windows 11 24H2+), which omits BSSID and therefore works
            //    even when Windows Location consent is disabled. Skip once
            //    this OS version reports the opcode unsupported.
            if !self.realtime_unsupported {
                let mut rt_sz = 0u32;
                let mut rt_ptr: *mut c_void = std::ptr::null_mut();
                // SAFETY: self.handle and interface_guid are valid; rt_ptr freed by WlanMem.
                let rt_rc = unsafe {
                    (fns.query_interface)(
                        self.handle,
                        &iface.interface_guid,
                        WLAN_INTF_OPCODE_REALTIME_CONNECTION_QUALITY,
                        std::ptr::null_mut(),
                        &mut rt_sz,
                        &mut rt_ptr,
                        std::ptr::null_mut(),
                    )
                };
                if rt_rc == 0 && !rt_ptr.is_null() {
                    let _rt_guard = WlanMem { free: fns.free_memory, ptr: rt_ptr };
                    // SAFETY: rt_ptr points to rt_sz bytes allocated by WlanQueryInterface.
                    let bytes = unsafe { std::slice::from_raw_parts(rt_ptr.cast::<u8>(), rt_sz as usize) };
                    if let Some((rssi, q, tx, rx)) = parse_realtime_connection_quality(bytes) {
                        rt_rssi = rssi;
                        quality = Some(q);
                        tx_rate = tx;
                        rx_rate = rx;
                    }
                } else if is_wlan_opcode_unsupported(rt_rc) {
                    self.realtime_unsupported = true;
                }
            }

            // 2) Fall back to `wlan_intf_opcode_current_connection` on older
            //    Windows versions where realtime quality is unsupported. If
            //    Location consent denies this call, do not abort: direct RSSI
            //    below still works without Location permission.
            if quality.is_none() && tx_rate == 0 && rx_rate == 0 {
                let mut conn_sz = 0u32;
                let mut conn_ptr: *mut c_void = std::ptr::null_mut();
                // SAFETY: self.handle and interface_guid are valid; conn_ptr freed by WlanMem.
                let rc = unsafe {
                    (fns.query_interface)(
                        self.handle,
                        &iface.interface_guid,
                        WLAN_INTF_OPCODE_CURRENT_CONNECTION,
                        std::ptr::null_mut(),
                        &mut conn_sz,
                        &mut conn_ptr,
                        std::ptr::null_mut(),
                    )
                };
                if rc == 0 && !conn_ptr.is_null() {
                    let _conn_guard = WlanMem { free: fns.free_memory, ptr: conn_ptr };
                    if (conn_sz as usize) >= std::mem::size_of::<WlanConnectionAttributes>() {
                        // SAFETY: conn_ptr holds at least size_of::<WlanConnectionAttributes>() bytes.
                        let conn = unsafe { std::ptr::read_unaligned(conn_ptr.cast::<WlanConnectionAttributes>()) };
                        state = conn.is_state;
                        if state != WLAN_INTERFACE_STATE_CONNECTED {
                            continue;
                        }
                        quality = Some(conn.association.wlan_signal_quality);
                        tx_rate = conn.association.tx_rate;
                        rx_rate = conn.association.rx_rate;
                    }
                }
            }

            // 3) Query direct RSSI only when realtime connection quality did
            //    not already deliver a valid direct `lRssi` in dBm.
            let mut rssi_opcode = rt_rssi;
            if rssi_opcode.is_none() {
                let mut rssi_sz = 0u32;
                let mut rssi_ptr: *mut c_void = std::ptr::null_mut();
                // SAFETY: self.handle and interface_guid are valid; rssi_ptr freed by WlanMem.
                let rrc = unsafe {
                    (fns.query_interface)(
                        self.handle,
                        &iface.interface_guid,
                        WLAN_INTF_OPCODE_RSSI,
                        std::ptr::null_mut(),
                        &mut rssi_sz,
                        &mut rssi_ptr,
                        std::ptr::null_mut(),
                    )
                };
                if rrc == 0 && !rssi_ptr.is_null() {
                    let _rssi_guard = WlanMem { free: fns.free_memory, ptr: rssi_ptr };
                    if (rssi_sz as usize) >= std::mem::size_of::<i32>() {
                        // SAFETY: rssi_ptr holds at least 4 bytes.
                        rssi_opcode = Some(unsafe { std::ptr::read_unaligned(rssi_ptr.cast::<i32>()) });
                    }
                }
            }

            if let Some(sample) = resolve_wifi_sample(state, rssi_opcode, quality, tx_rate, rx_rate) {
                return Some(sample);
            }
        }
        None
    }
}

// ---- setupapi.dll + IOCTL_BATTERY_*

type FnSetupDiGetClassDevsW = unsafe extern "system" fn(*const Guid, *const u16, *mut c_void, u32) -> HANDLE;
type FnSetupDiEnumDeviceInterfaces = unsafe extern "system" fn(HANDLE, *mut c_void, *const Guid, u32, *mut SpDeviceInterfaceData) -> BOOL;
type FnSetupDiGetDeviceInterfaceDetailW =
    unsafe extern "system" fn(HANDLE, *mut SpDeviceInterfaceData, *mut SpDeviceInterfaceDetailDataW, u32, *mut u32, *mut c_void) -> BOOL;
type FnSetupDiDestroyDeviceInfoList = unsafe extern "system" fn(HANDLE) -> BOOL;

#[derive(Clone, Copy)]
struct SetupApiFns {
    get_class_devs: FnSetupDiGetClassDevsW,
    enum_interfaces: FnSetupDiEnumDeviceInterfaces,
    get_detail: FnSetupDiGetDeviceInterfaceDetailW,
    destroy_list: FnSetupDiDestroyDeviceInfoList,
}

struct DevInfoSet {
    destroy: FnSetupDiDestroyDeviceInfoList,
    handle: HANDLE,
}

impl Drop for DevInfoSet {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            // SAFETY: handle came from SetupDiGetClassDevsW.
            unsafe { (self.destroy)(self.handle) };
        }
    }
}

/// Dynamically loaded `setupapi.dll` reader for unprivileged
/// `IOCTL_BATTERY_QUERY_INFORMATION` / `IOCTL_BATTERY_QUERY_STATUS` details.
///
/// Keeps the discovered system batteries' handles and static
/// `BatteryInformation` cached across samples so 10 s ticks and 2 s
/// sensors-panel refreshes avoid repeating SetupAPI PnP enumeration and
/// `CreateFileW` / `CloseHandle`; they are looked for anew once a minute.
pub(crate) struct WinBatteryReader {
    dll: HMODULE,
    fns: Option<SetupApiFns>,
    dll_missing: bool,
    cells: Vec<Cell>,
}

/// One open battery device.
struct Cell {
    handle: Handle,
    tag: u32,
    info: Option<BatteryInformation>,
    temp_supported: Option<bool>,
}

impl Default for WinBatteryReader {
    fn default() -> Self {
        Self { dll: std::ptr::null_mut(), fns: None, dll_missing: false, cells: Vec::new() }
    }
}

impl Drop for WinBatteryReader {
    fn drop(&mut self) {
        self.cells.clear();
        if !self.dll.is_null() {
            // SAFETY: dll came from LoadLibraryExW.
            unsafe { FreeLibrary(self.dll) };
            self.dll = std::ptr::null_mut();
        }
    }
}

impl WinBatteryReader {
    /// Look for the batteries again at the next read, with their static
    /// metadata (called on the 60 s rescan).
    pub(crate) fn refresh_info(&mut self) {
        self.cells.clear();
    }

    fn ensure_dll(&mut self) -> Option<SetupApiFns> {
        if let Some(fns) = self.fns {
            return Some(fns);
        }
        if self.dll_missing {
            return None;
        }
        let name = crate::win::wide("setupapi.dll");
        // SAFETY: NUL-terminated DLL name searched in System32 only.
        let dll = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if dll.is_null() {
            self.dll_missing = true;
            return None;
        }
        // SAFETY: dll is setupapi.dll; signatures match SetupAPI.h.
        let fns = (|| unsafe {
            Some(SetupApiFns {
                get_class_devs: sym(dll, c"SetupDiGetClassDevsW")?,
                enum_interfaces: sym(dll, c"SetupDiEnumDeviceInterfaces")?,
                get_detail: sym(dll, c"SetupDiGetDeviceInterfaceDetailW")?,
                destroy_list: sym(dll, c"SetupDiDestroyDeviceInfoList")?,
            })
        })();
        match fns {
            Some(f) => {
                self.dll = dll;
                self.fns = Some(f);
                Some(f)
            }
            None => {
                // SAFETY: dll was loaded above and is not stored.
                unsafe { FreeLibrary(dll) };
                self.dll_missing = true;
                None
            }
        }
    }

    /// Read rich battery details via `IOCTL_BATTERY_*`, falling back to `ps`
    /// (`GetSystemPowerStatus`) whenever SetupAPI or battery IOCTLs are unavailable.
    pub(crate) fn read(&mut self, ps: Option<SystemPowerFallback>) -> Option<Battery> {
        if let Some(b) = self.read_ioctl(ps) {
            return Some(b);
        }
        build_battery(None, None, None, None, ps)
    }

    fn read_ioctl(&mut self, ps: Option<SystemPowerFallback>) -> Option<Battery> {
        // Fast path: reuse the open battery device handles without SetupAPI enumeration.
        if !self.cells.is_empty() {
            if let Some(all) = self.cells.iter_mut().map(|c| c.read(ps)).collect::<Option<Vec<_>>>() {
                return combine_batteries(all, ps);
            }
            self.cells.clear();
        }

        let fns = self.ensure_dll()?;
        // SAFETY: GUID_DEVICE_BATTERY is valid; returned set freed by DevInfoSet.
        let hdev = unsafe { (fns.get_class_devs)(&GUID_DEVICE_BATTERY, std::ptr::null(), std::ptr::null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE) };
        if hdev.is_null() || hdev == INVALID_HANDLE_VALUE {
            return None;
        }
        let _set = DevInfoSet { destroy: fns.destroy_list, handle: hdev };

        let mut stack_buf = [0u64; 128];
        let mut heap_buf: Vec<u64> = Vec::new();
        let mut all = Vec::new();
        for idx in 0..8u32 {
            let mut did = SpDeviceInterfaceData { cb_size: std::mem::size_of::<SpDeviceInterfaceData>() as u32, ..Default::default() };
            // SAFETY: hdev is valid; did carries its cbSize.
            if unsafe { (fns.enum_interfaces)(hdev, std::ptr::null_mut(), &GUID_DEVICE_BATTERY, idx, &mut did) } == 0 {
                break;
            }
            let mut req = 0u32;
            // SAFETY: size query with null detail buffer.
            unsafe { (fns.get_detail)(hdev, &mut did, std::ptr::null_mut(), 0, &mut req, std::ptr::null_mut()) };
            let min_sz = std::mem::size_of::<SpDeviceInterfaceDetailDataW>() as u32;
            if req < min_sz || req > 4096 {
                continue;
            }
            let detail_ptr = if (req as usize) + 2 <= stack_buf.len() * std::mem::size_of::<u64>() {
                stack_buf.as_mut_ptr().cast::<SpDeviceInterfaceDetailDataW>()
            } else {
                let words = (req as usize + 2).div_ceil(std::mem::size_of::<u64>());
                heap_buf.resize(words, 0u64);
                heap_buf.as_mut_ptr().cast::<SpDeviceInterfaceDetailDataW>()
            };
            // SAFETY: detail_ptr is 8-aligned and at least req >= min_sz bytes long.
            unsafe { (*detail_ptr).cb_size = min_sz };
            // SAFETY: detail_ptr holds req bytes and carries cbSize = sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA_W).
            if unsafe { (fns.get_detail)(hdev, &mut did, detail_ptr, req, &mut req, std::ptr::null_mut()) } == 0 {
                continue;
            }
            // SAFETY: DevicePath starts at offset 4 inside detail and is NUL-terminated within req bytes.
            let path_ptr = unsafe { std::ptr::addr_of!((*detail_ptr).device_path).cast::<u16>() };
            // SAFETY: path_ptr is NUL-terminated; GENERIC_READ works unprivileged for battery query IOCTLs.
            let raw_h = unsafe {
                CreateFileW(path_ptr, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut())
            };
            if raw_h == INVALID_HANDLE_VALUE {
                continue;
            }
            let mut cell = Cell { handle: Handle(raw_h), tag: 0, info: None, temp_supported: None };
            if let Some(b) = cell.read(ps) {
                all.push(b);
                self.cells.push(cell);
            }
        }
        combine_batteries(all, ps)
    }
}

impl Cell {
    fn read(&mut self, ps: Option<SystemPowerFallback>) -> Option<Battery> {
        let h = self.handle.0;
        let tag = query_battery_tag(h)?;
        if tag != self.tag || self.info.is_none() {
            self.info = Some(query_battery_info(h, tag)?);
            self.temp_supported = None;
            self.tag = tag;
        }
        let info = self.info.as_ref()?;
        let status = query_battery_status(h, tag);
        let temp_dk = if self.temp_supported != Some(false) {
            let t = query_battery_u32(h, tag, BATTERY_TEMPERATURE_LEVEL);
            self.temp_supported = Some(t.is_some());
            t
        } else {
            None
        };
        let est_secs = query_battery_u32(h, tag, BATTERY_ESTIMATED_TIME_LEVEL);
        build_battery(Some(info), status.as_ref(), temp_dk, est_secs, ps)
    }
}

fn query_battery_tag(h: HANDLE) -> Option<u32> {
    let mut wait = 0u32;
    let mut tag = 0u32;
    let mut ret = 0u32;
    // SAFETY: wait and tag are valid u32 buffers.
    let ok = unsafe {
        DeviceIoControl(h, IOCTL_BATTERY_QUERY_TAG, (&mut wait as *mut u32).cast(), 4, (&mut tag as *mut u32).cast(), 4, &mut ret, std::ptr::null_mut())
    };
    (ok != 0 && tag != 0).then_some(tag)
}

fn query_battery_info(h: HANDLE, tag: u32) -> Option<BatteryInformation> {
    let mut bqi = BatteryQueryInformation { battery_tag: tag, information_level: BATTERY_INFORMATION_LEVEL, at_rate: 0 };
    let mut info = BatteryInformation::default();
    let mut ret = 0u32;
    // SAFETY: bqi and info are valid structs of the passed sizes.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_BATTERY_QUERY_INFORMATION,
            (&mut bqi as *mut BatteryQueryInformation).cast(),
            std::mem::size_of::<BatteryQueryInformation>() as u32,
            (&mut info as *mut BatteryInformation).cast(),
            std::mem::size_of::<BatteryInformation>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    } != 0;
    (ok && (info.capabilities & BATTERY_SYSTEM_BATTERY) != 0).then_some(info)
}

fn query_battery_status(h: HANDLE, tag: u32) -> Option<BatteryStatus> {
    let mut bws = BatteryWaitStatus { battery_tag: tag, ..Default::default() };
    let mut status = BatteryStatus::default();
    let mut ret = 0u32;
    // SAFETY: bws and status are valid structs of the passed sizes.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_BATTERY_QUERY_STATUS,
            (&mut bws as *mut BatteryWaitStatus).cast(),
            std::mem::size_of::<BatteryWaitStatus>() as u32,
            (&mut status as *mut BatteryStatus).cast(),
            std::mem::size_of::<BatteryStatus>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    } != 0;
    ok.then_some(status)
}

fn query_battery_u32(h: HANDLE, tag: u32, level: u32) -> Option<u32> {
    let mut bqi = BatteryQueryInformation { battery_tag: tag, information_level: level, at_rate: 0 };
    let mut val = 0u32;
    let mut ret = 0u32;
    // SAFETY: bqi and val are valid buffers.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_BATTERY_QUERY_INFORMATION,
            (&mut bqi as *mut BatteryQueryInformation).cast(),
            std::mem::size_of::<BatteryQueryInformation>() as u32,
            (&mut val as *mut u32).cast(),
            4,
            &mut ret,
            std::ptr::null_mut(),
        )
    } != 0;
    ok.then_some(val)
}

/// Query the active Windows Power Plan name (`PowerGetActiveScheme` +
/// `PowerReadFriendlyName`) and effective Windows 10/11 Power Mode
/// (`PowerGetEffectiveOverlayScheme` + `GetSystemPowerStatus().SystemStatusFlag`).
pub(crate) fn query_power_policy() -> (Option<String>, Option<&'static str>) {
    use crate::win::ffi::{GUID, GetModuleHandleW, GetSystemPowerStatus, LocalFree, PowerGetActiveScheme, PowerReadFriendlyName, SYSTEM_POWER_STATUS};
    let mut plan: Option<String> = None;
    let mut active_ptr: *mut GUID = std::ptr::null_mut();
    // SAFETY: valid out-pointer; freed with LocalFree below.
    if unsafe { PowerGetActiveScheme(std::ptr::null_mut(), &mut active_ptr) } == 0 && !active_ptr.is_null() {
        // SAFETY: active_ptr points to a valid GUID allocated by PowerGetActiveScheme.
        let raw = unsafe { *active_ptr };
        let g = Guid::new(raw.d1, raw.d2, raw.d3, raw.d4);
        if let Some(known) = power_plan_name(&g) {
            plan = Some(known.to_string());
        } else {
            let mut sz = 0u32;
            // SAFETY: querying required byte length for friendly name.
            let rc = unsafe { PowerReadFriendlyName(std::ptr::null_mut(), active_ptr, std::ptr::null(), std::ptr::null(), std::ptr::null_mut(), &mut sz) };
            if rc == 0 && (2..=512).contains(&sz) {
                let mut buf = vec![0u8; sz as usize];
                // SAFETY: buf has sz writable bytes.
                if unsafe { PowerReadFriendlyName(std::ptr::null_mut(), active_ptr, std::ptr::null(), std::ptr::null(), buf.as_mut_ptr(), &mut sz) } == 0 {
                    let n = (sz as usize / 2).min(buf.len() / 2);
                    let wide: Vec<u16> = buf[..n * 2].as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
                    let s = crate::win::from_wide(&wide);
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        plan = Some(trimmed.to_string());
                    }
                }
            }
        }
        // SAFETY: allocated by PowerGetActiveScheme.
        unsafe { LocalFree(active_ptr.cast()) };
    }

    let mut ps = SYSTEM_POWER_STATUS::default();
    // SAFETY: valid out-pointer.
    let energy_saver = unsafe { GetSystemPowerStatus(&mut ps) } != 0 && ps.SystemStatusFlag == 1;

    type FnOverlay = unsafe extern "system" fn(*mut GUID) -> u32;
    static OVERLAY_FN: std::sync::OnceLock<Option<FnOverlay>> = std::sync::OnceLock::new();
    let overlay_fn = *OVERLAY_FN.get_or_init(|| {
        let name = crate::win::wide("powrprof.dll");
        // SAFETY: powrprof.dll is linked by this binary and permanently loaded.
        let m = unsafe { GetModuleHandleW(name.as_ptr()) };
        if m.is_null() {
            return None;
        }
        // SAFETY: matches PowerGetEffectiveOverlayScheme(GUID*).
        unsafe { crate::sys::dlsym::<FnOverlay>(m, c"PowerGetEffectiveOverlayScheme") }
    });
    let mode = if energy_saver {
        Some("Energy Saver")
    } else if let Some(f) = overlay_fn {
        let mut raw = GUID::default();
        // SAFETY: valid GUID out-pointer.
        if unsafe { f(&mut raw) } == 0 {
            let g = Guid::new(raw.d1, raw.d2, raw.d3, raw.d4);
            power_mode_name(&g)
        } else {
            None
        }
    } else {
        None
    };
    (plan, mode)
}

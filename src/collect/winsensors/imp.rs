use super::*;
use crate::win::Handle;
use crate::win::ffi::{
    CreateFileW, DeviceIoControl, FILE_SHARE_READ, FILE_SHARE_WRITE, GENERIC_READ, GetLastError, GetSystemCpuSetInformation, HANDLE, INVALID_HANDLE_VALUE,
    NtQuerySystemInformation, OPEN_EXISTING, STATUS_INFO_LENGTH_MISMATCH, SystemPerformanceInformation,
};

/// Read ACPI DSDT/SSDT thermal zone `_STR` descriptions and constant
/// `_TMP` placeholders once at startup (unprivileged registry read of
/// `HKLM\HARDWARE\ACPI\{DSDT,SSDT}`).
pub(crate) fn query_acpi_thermal_zones() -> AcpiThermalZones {
    let tables = crate::win::read_acpi_tables();
    AcpiThermalZones::from_tables(tables.iter().map(Vec::as_slice))
}

/// Query `GetSystemCpuSetInformation` to classify efficiency vs performance
/// cores on heterogeneous Windows CPUs (Snapdragon X/X2, Intel Hybrid, AMD).
pub(crate) fn query_cpu_clusters() -> CpuClusters {
    let mut need = 0u32;
    // SAFETY: null buffer queries required byte count.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut need, std::ptr::null_mut(), 0) };
    if !(24..=1024 * 1024).contains(&need) {
        return CpuClusters::default();
    }
    let mut buf = vec![0u8; need as usize];
    let mut got = 0u32;
    // SAFETY: buf holds need writable bytes.
    let ok = unsafe { GetSystemCpuSetInformation(buf.as_mut_ptr().cast(), need, &mut got, std::ptr::null_mut(), 0) };
    if ok == 0 {
        return CpuClusters::default();
    }
    parse_cpu_sets(&buf[..(got as usize).min(buf.len())])
}

/// Query `StorageDeviceTemperatureProperty` on an already-open
/// `\\.\PhysicalDriveN` handle (opened with `dwDesiredAccess = 0`: no
/// administrator rights needed), reusing `out.sensors` capacity in-place.
pub(crate) fn query_drive_temps_into(h: HANDLE, out: &mut DriveTemps) -> bool {
    let mut query =
        StoragePropertyQuery { property_id: STORAGE_DEVICE_TEMPERATURE_PROPERTY, query_type: STORAGE_PROPERTY_STANDARD_QUERY, additional_parameters: [0] };
    // 288 bytes: 24-byte header + up to 16 StorageTemperatureInfo entries.
    let mut buf = [0u32; 72];
    let mut ret = 0u32;
    // SAFETY: query and buf are valid, properly aligned buffers of the passed sizes.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&mut query as *mut StoragePropertyQuery).cast(),
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            buf.as_mut_ptr().cast(),
            (buf.len() * 4) as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        out.sensors.clear();
        return false;
    }
    let n = (ret as usize).min(buf.len() * 4);
    // SAFETY: buf holds buf.len()*4 initialized bytes.
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
    parse_storage_temperature_descriptor_into(bytes, out)
}

/// Query `StorageDeviceTemperatureProperty` into a freshly allocated
/// `DriveTemps` (used during initial disk discovery).
pub(crate) fn query_drive_temps(h: HANDLE) -> Option<DriveTemps> {
    let mut out = DriveTemps::default();
    query_drive_temps_into(h, &mut out).then_some(out)
}

/// Query NVMe Log Page `0x02` (SMART / Health) via `IOCTL_STORAGE_QUERY_PROPERTY`,
/// trying adapter-level then device-level protocol-specific property queries.
pub(crate) fn query_nvme_smart(h: HANDLE, dev: &str) -> Option<crate::collect::smart_raw::SmartHealth> {
    for prop_id in [STORAGE_ADAPTER_PROTOCOL_SPECIFIC_PROPERTY, STORAGE_DEVICE_PROTOCOL_SPECIFIC_PROPERTY] {
        let query = StorageProtocolQuery {
            property_id: prop_id,
            query_type: STORAGE_PROPERTY_STANDARD_QUERY,
            protocol_specific: StorageProtocolSpecificData {
                protocol_type: STORAGE_PROTOCOL_TYPE_NVME,
                data_type: NVME_DATA_TYPE_LOG_PAGE,
                protocol_data_request_value: NVME_LOG_PAGE_HEALTH_INFO,
                protocol_data_request_sub_value: 0,
                protocol_data_offset: std::mem::size_of::<StorageProtocolSpecificData>() as u32,
                protocol_data_length: 512,
                ..Default::default()
            },
        };
        // 48-byte query/descriptor header + 512-byte NVMe log payload (4-byte aligned).
        let mut in_buf = [0u32; (48 + 512) / 4];
        let mut out_buf = [0u32; (48 + 512) / 4];
        // SAFETY: `query` is 48 bytes (`#[repr(C)]` POD) and fits inside `in_buf`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&query as *const StorageProtocolQuery).cast::<u8>(),
                in_buf.as_mut_ptr().cast::<u8>(),
                std::mem::size_of::<StorageProtocolQuery>(),
            );
        }
        let mut ret = 0u32;
        // SAFETY: `in_buf` and `out_buf` are valid 560-byte buffers.
        let ok = unsafe {
            DeviceIoControl(
                h,
                IOCTL_STORAGE_QUERY_PROPERTY,
                in_buf.as_mut_ptr().cast(),
                (in_buf.len() * 4) as u32,
                out_buf.as_mut_ptr().cast(),
                (out_buf.len() * 4) as u32,
                &mut ret,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            let n = (ret as usize).min(out_buf.len() * 4);
            // SAFETY: `out_buf` holds initialized bytes.
            let bytes = unsafe { std::slice::from_raw_parts(out_buf.as_ptr().cast::<u8>(), n) };
            if let Some(sh) = parse_nvme_protocol_descriptor(dev, bytes) {
                return Some(sh);
            }
        }
    }
    None
}

/// Physical disk bus classification queried unprivileged (`dwDesiredAccess = 0`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DiskBusInfo {
    pub removable: bool,
    pub is_sata: bool,
    pub rotational: bool,
}

/// Filter for [`scan_sata_smart`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SataScanFilter {
    NonRotational,
    Rotational,
}

/// Outcome of a direct SATA SMART query on a physical drive.
pub(crate) enum SataSmartResult {
    Ok(crate::collect::smart_raw::SmartHealth),
    /// Only bare health (`IOCTL_STORAGE_PREDICT_FAILURE` without ATA attributes)
    /// was readable after `GENERIC_READ | GENERIC_WRITE` returned `ERROR_ACCESS_DENIED`;
    /// prefer `win-helper` for full attributes/temperature when available.
    Partial(crate::collect::smart_raw::SmartHealth),
    AccessDenied,
    Unsupported,
}

const GENERIC_WRITE: u32 = 0x4000_0000;
const ERROR_ACCESS_DENIED: u32 = 5;

/// Query `StorageDeviceProperty` (and `StorageDeviceSeekPenaltyProperty` for
/// fixed SATA/ATA drives) on an already-open unprivileged drive handle.
pub(crate) fn query_disk_bus_info(h: HANDLE) -> DiskBusInfo {
    let mut query = StoragePropertyQuery { property_id: STORAGE_DEVICE_PROPERTY, query_type: STORAGE_PROPERTY_STANDARD_QUERY, additional_parameters: [0] };
    let mut buf = [0u8; 1024];
    let mut ret = 0u32;
    // SAFETY: query and buf are valid buffers of the passed sizes.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&mut query as *mut StoragePropertyQuery).cast(),
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return DiskBusInfo::default();
    }
    let desc = &buf[..(ret as usize).min(buf.len())];
    let removable = unpluggable(desc);
    let is_sata = !removable && is_fixed_sata_descriptor(desc);
    // Treat unknown seek penalty conservatively as rotational so sleeping
    // HDDs on controllers omitting the property stay on the 30 min cadence.
    let rotational = if is_sata { query_sata_rotational(h) } else { false };
    DiskBusInfo { removable, is_sata, rotational }
}

fn query_sata_rotational(h: HANDLE) -> bool {
    let mut query =
        StoragePropertyQuery { property_id: STORAGE_DEVICE_SEEK_PENALTY_PROPERTY, query_type: STORAGE_PROPERTY_STANDARD_QUERY, additional_parameters: [0] };
    let mut out = DeviceSeekPenaltyDescriptor::default();
    let mut ret = 0u32;
    // SAFETY: query and out are valid properly aligned structs.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&mut query as *mut StoragePropertyQuery).cast(),
            std::mem::size_of::<StoragePropertyQuery>() as u32,
            (&mut out as *mut DeviceSeekPenaltyDescriptor).cast(),
            std::mem::size_of::<DeviceSeekPenaltyDescriptor>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return sata_rotational_from_seek_penalty(None);
    }
    let n = (ret as usize).min(std::mem::size_of::<DeviceSeekPenaltyDescriptor>());
    // SAFETY: out holds initialized POD bytes.
    let bytes = unsafe { std::slice::from_raw_parts((&out as *const DeviceSeekPenaltyDescriptor).cast::<u8>(), n) };
    sata_rotational_from_seek_penalty(Some(bytes))
}

fn ioctl_smart_rcv(h: HANDLE, drive_num: u8, cmd: SmartReadCmd, denied: &mut bool) -> Option<[u8; 512]> {
    let mut in_buf = build_smart_cmd_in_params(drive_num, cmd);
    // 16-byte SENDCMDOUTPARAMS header + 512-byte ATA SMART payload (528 bytes, 4-byte aligned).
    let mut out_buf = [0u32; (SEND_CMD_OUT_HDR_SIZE + SMART_ATTR_BUF_SIZE) / 4];
    let mut ret = 0u32;
    // SAFETY: in_buf and out_buf are valid stack buffers of the passed sizes.
    let ok = unsafe {
        DeviceIoControl(
            h,
            SMART_RCV_DRIVE_DATA,
            in_buf.as_mut_ptr().cast(),
            in_buf.len() as u32,
            out_buf.as_mut_ptr().cast(),
            (out_buf.len() * 4) as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: no arguments.
        if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            *denied = true;
        }
        return None;
    }
    let n = (ret as usize).min(out_buf.len() * 4);
    // SAFETY: out_buf holds initialized bytes.
    let bytes = unsafe { std::slice::from_raw_parts(out_buf.as_ptr().cast::<u8>(), n) };
    parse_smart_rcv_drive_data(bytes).copied()
}

fn ioctl_smart_return_status(h: HANDLE, drive_num: u8, denied: &mut bool) -> Option<bool> {
    let mut in_buf = build_smart_cmd_in_params(drive_num, SmartReadCmd::ReturnStatus);
    // 16-byte SENDCMDOUTPARAMS header + 8-byte IDEREGS (rounded up to 32 bytes, 4-byte aligned).
    let mut out_buf = [0u32; 8];
    let mut ret = 0u32;
    // SAFETY: in_buf and out_buf are valid stack buffers of the passed sizes.
    let ok = unsafe {
        DeviceIoControl(
            h,
            SMART_SEND_DRIVE_COMMAND,
            in_buf.as_mut_ptr().cast(),
            in_buf.len() as u32,
            out_buf.as_mut_ptr().cast(),
            (out_buf.len() * 4) as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: no arguments.
        if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            *denied = true;
        }
        return None;
    }
    let n = (ret as usize).min(out_buf.len() * 4);
    // SAFETY: out_buf holds initialized bytes.
    let bytes = unsafe { std::slice::from_raw_parts(out_buf.as_ptr().cast::<u8>(), n) };
    parse_smart_return_status(bytes)
}

fn ioctl_predict_failure(h: HANDLE, denied: &mut bool) -> Option<(bool, Option<[u8; 512]>)> {
    // 4-byte PredictFailure + 512-byte VendorSpecific = 516 bytes (4-byte aligned).
    let mut out_buf = [0u32; 516 / 4];
    let mut ret = 0u32;
    // SAFETY: out_buf is a valid 516-byte buffer.
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_PREDICT_FAILURE,
            std::ptr::null_mut(),
            0,
            out_buf.as_mut_ptr().cast(),
            (out_buf.len() * 4) as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        // SAFETY: no arguments.
        if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
            *denied = true;
        }
        return None;
    }
    let n = (ret as usize).min(out_buf.len() * 4);
    // SAFETY: out_buf holds initialized bytes.
    let bytes = unsafe { std::slice::from_raw_parts(out_buf.as_ptr().cast::<u8>(), n) };
    parse_storage_predict_failure(bytes).map(|(predict_ok, vendor)| (predict_ok, vendor.copied()))
}

/// Query read-only SATA SMART health & attributes on `\\.\PhysicalDrive{drive_num}`.
///
/// Opens with `GENERIC_READ | GENERIC_WRITE` (required by `SMART_RCV_DRIVE_DATA`'s
/// IOCTL access bits, issuing only read-only ATA commands `0xD0`, `0xD1`, `0xDA`
/// plus `IOCTL_STORAGE_PREDICT_FAILURE`), falling back to `GENERIC_READ` alone
/// for `IOCTL_STORAGE_PREDICT_FAILURE` when write access is denied.
pub(crate) fn query_sata_smart(drive_num: usize, dev: &str) -> SataSmartResult {
    let Ok(drive_u8) = u8::try_from(drive_num) else {
        return SataSmartResult::Unsupported;
    };
    let (path, _) = physical_drive_wide(drive_num);
    // SAFETY: path is NUL-terminated.
    let rw = unsafe {
        CreateFileW(
            path.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if rw == INVALID_HANDLE_VALUE {
        // SAFETY: no arguments.
        if unsafe { GetLastError() } != ERROR_ACCESS_DENIED {
            return SataSmartResult::Unsupported;
        }
        // Fallback: try GENERIC_READ only for IOCTL_STORAGE_PREDICT_FAILURE.
        // SAFETY: path is NUL-terminated.
        let ro = unsafe {
            CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut())
        };
        if ro == INVALID_HANDLE_VALUE {
            // SAFETY: no arguments.
            return if unsafe { GetLastError() } == ERROR_ACCESS_DENIED { SataSmartResult::AccessDenied } else { SataSmartResult::Unsupported };
        }
        let h = Handle(ro);
        let mut denied = false;
        let predict = ioctl_predict_failure(h.0, &mut denied);
        let predict_ref = predict.as_ref().map(|(ok, v)| (*ok, v.as_ref()));
        return match combine_win_sata_smart(dev, None, None, None, predict_ref) {
            Some(sh) if sh.temp_c.is_some() || sh.wear_pct.is_some() || sh.power_on_hours.is_some() || sh.media_errors.is_some() => SataSmartResult::Ok(sh),
            Some(sh) => SataSmartResult::Partial(sh),
            // `CreateFileW(GENERIC_READ | GENERIC_WRITE)` already failed with
            // `ERROR_ACCESS_DENIED`, so preserve `AccessDenied` for win-helper fallback.
            None => SataSmartResult::AccessDenied,
        };
    }
    let h = Handle(rw);
    let mut denied = false;
    let attrs = ioctl_smart_rcv(h.0, drive_u8, SmartReadCmd::ReadAttributes, &mut denied);
    let thresh = ioctl_smart_rcv(h.0, drive_u8, SmartReadCmd::ReadThresholds, &mut denied);
    let ret_ok = ioctl_smart_return_status(h.0, drive_u8, &mut denied);
    let predict = ioctl_predict_failure(h.0, &mut denied);
    let predict_ref = predict.as_ref().map(|(ok, v)| (*ok, v.as_ref()));
    match combine_win_sata_smart(dev, attrs.as_ref(), thresh.as_ref(), ret_ok, predict_ref) {
        Some(sh) => SataSmartResult::Ok(sh),
        None if denied => SataSmartResult::AccessDenied,
        None => SataSmartResult::Unsupported,
    }
}

/// Discover fixed SATA/ATA physical drives (`\\.\PhysicalDrive0..63`) and
/// read their SMART health & temperatures (used by `win-helper`).
/// Never takes device paths from untrusted callers; skips NVMe, USB, virtual,
/// removable, and unsupported drives cleanly.
pub(crate) fn scan_sata_smart(filter: SataScanFilter) -> Vec<(crate::collect::smart_raw::SmartHealth, bool)> {
    let mut out = Vec::new();
    for n in 0..64usize {
        let (path, _) = physical_drive_wide(n);
        // Probe bus type & seek penalty with dwDesiredAccess = 0 first so we
        // never open non-SATA or spinning drives unnecessarily.
        // SAFETY: path is NUL-terminated.
        let probe = unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
        if probe == INVALID_HANDLE_VALUE {
            continue;
        }
        let h = Handle(probe);
        let info = query_disk_bus_info(h.0);
        drop(h);
        if !info.is_sata || info.removable {
            continue;
        }
        match filter {
            SataScanFilter::NonRotational if info.rotational => continue,
            SataScanFilter::Rotational if !info.rotational => continue,
            _ => {}
        }
        let dev = format!("disk{n}");
        match query_sata_smart(n, &dev) {
            SataSmartResult::Ok(sh) | SataSmartResult::Partial(sh) => out.push((sh, info.rotational)),
            SataSmartResult::AccessDenied | SataSmartResult::Unsupported => {}
        }
    }
    out
}

/// Whether the disk behind `h` is one people unplug (`unpluggable`).
#[allow(dead_code)]
pub(crate) fn on_removable_bus(h: HANDLE) -> bool {
    query_disk_bus_info(h).removable
}

/// Query `NtQuerySystemInformation(SystemPerformanceInformation)` for
/// hard page fault and pagefile write counters (no administrator rights).
pub(crate) fn query_sys_perf_info(buf: &mut Vec<u64>) -> Option<SysPerfCounters> {
    if buf.len() < 64 {
        buf.resize(64, 0);
    }
    let mut ret = 0u32;
    for _ in 0..2 {
        let bytes_len = (buf.len() * 8) as u32;
        // SAFETY: buf holds bytes_len bytes, 8-aligned.
        let st = unsafe { NtQuerySystemInformation(SystemPerformanceInformation, buf.as_mut_ptr().cast(), bytes_len, &mut ret) };
        if st == STATUS_INFO_LENGTH_MISMATCH && ret > bytes_len && ret <= 8192 {
            buf.resize((ret as usize).div_ceil(8), 0);
            continue;
        }
        if st != 0 {
            return None;
        }
        let n = if ret > 0 { (ret as usize).min(buf.len() * 8) } else { buf.len() * 8 };
        // SAFETY: buf holds n initialized bytes.
        let slice = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        return parse_sys_perf_info(slice);
    }
    None
}

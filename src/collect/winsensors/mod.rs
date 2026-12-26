//! No-admin Windows hardware sensors, drive temperatures, Wi-Fi PHY stats,
//! battery details, and paging counter helpers.
//!
//! Pure parsing/mapping logic and FFI struct layout assertions are compiled on
//! every platform (under `test` on Unix) so unit tests run in Linux/macOS CI as
//! well as on Windows. All Win32 optional DLLs (`wlanapi.dll`, `setupapi.dll`)
//! are loaded dynamically from `System32` so headless Windows Server SKUs
//! without Wireless LAN or battery drivers start cleanly.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::collect::parse;
use crate::sensors::{self, Battery};

// ---------------------------------------------------------------- drive temperatures

/// `CTL_CODE(FILE_DEVICE_MASS_STORAGE = 0x2d, 0x0500, METHOD_BUFFERED = 0, FILE_ANY_ACCESS = 0)`.
pub(crate) const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
/// `CTL_CODE(FILE_DEVICE_MASS_STORAGE = 0x2d, 0x0440, METHOD_BUFFERED = 0, FILE_ANY_ACCESS = 0)`.
pub(crate) const IOCTL_STORAGE_PREDICT_FAILURE: u32 = 0x002D_1100;
/// `CTL_CODE(IOCTL_DISK_BASE = 0x07, 0x0021, METHOD_BUFFERED = 0, FILE_READ_ACCESS | FILE_WRITE_ACCESS = 3)`.
pub(crate) const SMART_SEND_DRIVE_COMMAND: u32 = 0x0007_C084;
/// `CTL_CODE(IOCTL_DISK_BASE = 0x07, 0x0022, METHOD_BUFFERED = 0, FILE_READ_ACCESS | FILE_WRITE_ACCESS = 3)`.
pub(crate) const SMART_RCV_DRIVE_DATA: u32 = 0x0007_C088;
/// `STORAGE_QUERY_TYPE::PropertyStandardQuery`.
pub(crate) const STORAGE_PROPERTY_STANDARD_QUERY: u32 = 0;
/// `STORAGE_PROPERTY_ID::StorageDeviceProperty`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const STORAGE_DEVICE_PROPERTY: u32 = 0;
/// `STORAGE_PROPERTY_ID::StorageDeviceSeekPenaltyProperty` (7 in `winioctl.h`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const STORAGE_DEVICE_SEEK_PENALTY_PROPERTY: u32 = 7;
/// `STORAGE_PROPERTY_ID::StorageAdapterProtocolSpecificProperty` (49 in `winioctl.h`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const STORAGE_ADAPTER_PROTOCOL_SPECIFIC_PROPERTY: u32 = 49;
/// `STORAGE_PROPERTY_ID::StorageDeviceProtocolSpecificProperty` (50 in `winioctl.h`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const STORAGE_DEVICE_PROTOCOL_SPECIFIC_PROPERTY: u32 = 50;
/// `STORAGE_PROPERTY_ID::StorageDeviceTemperatureProperty` (52 in `winioctl.h`).
pub(crate) const STORAGE_DEVICE_TEMPERATURE_PROPERTY: u32 = 52;
/// `STORAGE_BUS_TYPE` constants (`winioctl.h`).
pub(crate) const BUS_TYPE_ATA: u32 = 3;
pub(crate) const BUS_TYPE_SATA: u32 = 11;
#[cfg(test)]
pub(crate) const BUS_TYPE_NVME: u32 = 17;
/// ATA SMART register constants (`ntdddisk.h`).
pub(crate) const SMART_CMD: u8 = 0xB0;
pub(crate) const SMART_CYL_LOW: u8 = 0x4F;
pub(crate) const SMART_CYL_HI: u8 = 0xC2;
pub(crate) const SMART_READ_ATTRIBUTES: u8 = 0xD0;
pub(crate) const SMART_READ_THRESHOLDS: u8 = 0xD1;
pub(crate) const SMART_RETURN_STATUS: u8 = 0xDA;
pub(crate) const SMART_ATTR_BUF_SIZE: usize = 512;
pub(crate) const SEND_CMD_IN_PARAMS_SIZE: usize = 33;
pub(crate) const SEND_CMD_OUT_HDR_SIZE: usize = 16;
/// `STORAGE_PROTOCOL_TYPE::ProtocolTypeNvme` (3 in `winioctl.h`).
pub(crate) const STORAGE_PROTOCOL_TYPE_NVME: u32 = 3;
/// `STORAGE_PROTOCOL_NVME_DATA_TYPE::NVMeDataTypeLogPage` (2 in `winioctl.h`).
pub(crate) const NVME_DATA_TYPE_LOG_PAGE: u32 = 2;
/// NVMe Log Page `0x02` (SMART / Health Information).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const NVME_LOG_PAGE_HEALTH_INFO: u32 = 2;
/// `STORAGE_TEMPERATURE_VALUE_NOT_REPORTED` (`0x8000` as signed `i16`).
pub(crate) const STORAGE_TEMPERATURE_VALUE_NOT_REPORTED: i16 = i16::MIN;

pub(crate) const MAX_DRIVE_TEMP_SENSORS: usize = 16;

/// `STORAGE_PROPERTY_QUERY` from `winioctl.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct StoragePropertyQuery {
    pub property_id: u32,
    pub query_type: u32,
    pub additional_parameters: [u8; 1],
}

/// `STORAGE_BUS_TYPE` at offset 28 of `STORAGE_DEVICE_DESCRIPTOR`.
pub(crate) fn storage_bus_type(bytes: &[u8]) -> Option<u32> {
    let b = bytes.get(28..32)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Whether the `STORAGE_DEVICE_DESCRIPTOR` in `bytes` is of a disk people
/// unplug: on USB, IEEE 1394, SD or MMC (`STORAGE_BUS_TYPE`, at offset 28).
pub(crate) fn unpluggable(bytes: &[u8]) -> bool {
    matches!(storage_bus_type(bytes), Some(4 | 7 | 12 | 13))
}

/// Whether the `STORAGE_DEVICE_DESCRIPTOR` in `bytes` describes a fixed
/// (non-removable) ATA or SATA drive (excluding NVMe, USB, virtual, spaces, etc.).
pub(crate) fn is_fixed_sata_descriptor(bytes: &[u8]) -> bool {
    let removable = bytes.get(10).copied().unwrap_or(1) != 0;
    !removable && matches!(storage_bus_type(bytes), Some(BUS_TYPE_ATA | BUS_TYPE_SATA))
}

/// Parse `DEVICE_SEEK_PENALTY_DESCRIPTOR` (`StorageDeviceSeekPenaltyProperty`):
/// returns `Some(true)` for spinning/rotational media, `Some(false)` for SSDs.
pub(crate) fn parse_seek_penalty(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < 9 || le_u32(bytes, 4) < 9 {
        return None;
    }
    Some(bytes[8] != 0)
}

/// Classify whether a SATA/ATA drive should be treated as rotational from an
/// optional `StorageDeviceSeekPenaltyProperty` reply. Defaults conservatively to
/// `true` when unknown/unsupported so sleeping spinning HDDs are never polled at
/// the 60 s / 5 min SSD cadence.
pub(crate) fn sata_rotational_from_seek_penalty(bytes: Option<&[u8]>) -> bool {
    bytes.and_then(parse_seek_penalty).unwrap_or(true)
}

/// The kind (`if.<name>`) of a Windows interface other than Tailscale's:
/// physical adapters, and the tunnels of VPN programs once used. Filter
/// drivers, virtual switches and other software adapters are None.
/// `ty` is the IANA interface type, `desc` the driver's description and
/// `up` whether its `OperStatus` is `IfOperStatusUp`. A physical adapter
/// that is down and never carried traffic is None until it does (the 60 s
/// rescan finds it then): Wi-Fi 7 drivers (Qualcomm FastConnect on
/// Snapdragon) keep several spare station adapters, absent or disconnected,
/// that would be empty `wi-fi-2`, `wi-fi-3`, ... series.
pub(crate) fn net_kind(hw: bool, filter: bool, ty: u32, desc: &str, octets: u64, up: bool) -> Option<&'static str> {
    if filter {
        return None;
    }
    if hw && !up && octets == 0 {
        return None;
    }
    if hw {
        match ty {
            71 => return Some("wifi"),
            // Ethernet, and mobile broadband (GSM, CDMA)
            6 | 243 | 244 => return Some("ether"),
            _ => {}
        }
    }
    let d = desc.to_ascii_lowercase();
    let tunnel = match ty {
        // TAP-Windows calls itself Ethernet
        6 => d.starts_with("tap-"),
        // IF_TYPE_PROP_VIRTUAL: Wintun's, WireGuard's, OpenVPN's data channel
        53 => ["wintun", "wireguard", "openvpn", "tunnel", "vpn"].iter().any(|w| d.contains(w)),
        _ => false,
    };
    (tunnel && octets > 0).then_some("vpn")
}

/// Several batteries as one: capacities and rates added up, the charge
/// weighted by capacity.
pub(crate) fn combine_batteries(mut all: Vec<Battery>, ps: Option<SystemPowerFallback>) -> Option<Battery> {
    if all.len() < 2 {
        return all.pop();
    }
    let sum = |f: fn(&Battery) -> Option<f64>| all.iter().map(f).collect::<Option<Vec<f64>>>().map(|v| v.iter().sum::<f64>());
    let max = |f: fn(&Battery) -> Option<f64>| all.iter().filter_map(f).fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))));
    let (full_wh, design_wh) = (sum(|b| b.full_wh).filter(|&w| w > 0.0), sum(|b| b.design_wh).filter(|&w| w > 0.0));
    let left_wh = sum(|b| Some(b.full_wh? * b.pct? / 100.0));
    let mean = sum(|b| b.pct).map(|p| p / all.len() as f64);
    let mut b = Battery {
        pct: left_wh
            .zip(full_wh)
            .map(|(l, f)| (100.0 * l / f).clamp(0.0, 100.0))
            .or(mean)
            .or_else(|| ps.filter(|p| p.life_pct <= 100).map(|p| f64::from(p.life_pct))),
        // one at work says what the machine does; the others wait their turn
        state: ["discharging", "charging"].into_iter().find(|s| all.iter().any(|b| b.state == *s)).unwrap_or(all[0].state),
        cycles: max(|b| b.cycles),
        health: full_wh.zip(design_wh).map(|(f, d)| 100.0 * f / d).filter(|&h| h <= 200.0),
        full_wh,
        design_wh,
        watts: sum(|b| b.watts),
        temp: max(|b| b.temp),
        ..Battery::default()
    };
    // a battery's own estimate covers itself alone
    let secs = ps.filter(|p| p.ac_line == 0 && p.life_secs > 0 && p.life_secs != u32::MAX).map(|p| f64::from(p.life_secs));
    b.minutes = secs.map(|s| s / 60.0).or_else(|| {
        let (w, left, full) = (b.watts.filter(|w| w.abs() > 0.05)?, left_wh?, full_wh?);
        Some(60.0 * (if w < 0.0 { left } else { (full - left).max(0.0) }) / w.abs())
    });
    Some(b)
}

/// `STORAGE_TEMPERATURE_INFO` from `winioctl.h`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct StorageTemperatureInfo {
    pub index: u16,
    pub temperature: i16,
    pub over_threshold: i16,
    pub under_threshold: i16,
    pub over_threshold_changeable: u8,
    pub under_threshold_changeable: u8,
    pub event_generated: u8,
    pub reserved0: u8,
    pub reserved1: u32,
}

/// Fixed header of `STORAGE_TEMPERATURE_DATA_DESCRIPTOR` before `TemperatureInfo[]`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct StorageTemperatureDataDescriptorHeader {
    pub version: u32,
    pub size: u32,
    pub critical_temperature: i16,
    pub warning_temperature: i16,
    pub info_count: u16,
    pub reserved0: [u8; 2],
    pub reserved1: [u32; 2],
}

/// `STORAGE_TEMPERATURE_DATA_DESCRIPTOR` with `TemperatureInfo[ANYSIZE_ARRAY]` from `winioctl.h`:
/// only its layout is used, by the checks below.
#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct StorageTemperatureDataDescriptor {
    pub version: u32,
    pub size: u32,
    pub critical_temperature: i16,
    pub warning_temperature: i16,
    pub info_count: u16,
    pub reserved0: [u8; 2],
    pub reserved1: [u32; 2],
    pub temperature_info: [StorageTemperatureInfo; 1],
}

/// `STORAGE_PROTOCOL_SPECIFIC_DATA` from `winioctl.h`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct StorageProtocolSpecificData {
    pub protocol_type: u32,
    pub data_type: u32,
    pub protocol_data_request_value: u32,
    pub protocol_data_request_sub_value: u32,
    pub protocol_data_offset: u32,
    pub protocol_data_length: u32,
    pub fixed_protocol_return_data: u32,
    pub protocol_data_request_sub_value2: u32,
    pub protocol_data_request_sub_value3: u32,
    pub protocol_data_request_sub_value4: u32,
}

/// `STORAGE_PROPERTY_QUERY` with inline `STORAGE_PROTOCOL_SPECIFIC_DATA`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct StorageProtocolQuery {
    pub property_id: u32,
    pub query_type: u32,
    pub protocol_specific: StorageProtocolSpecificData,
}

/// Fixed header of `STORAGE_PROTOCOL_DATA_DESCRIPTOR` (`winioctl.h`).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct StorageProtocolDataDescriptorHeader {
    pub version: u32,
    pub size: u32,
    pub protocol_specific_data: StorageProtocolSpecificData,
}

/// Parse a `STORAGE_PROTOCOL_DATA_DESCRIPTOR` containing NVMe Log Page `0x02`.
pub(crate) fn parse_nvme_protocol_descriptor(dev: &str, bytes: &[u8]) -> Option<super::smart_raw::SmartHealth> {
    if bytes.len() < std::mem::size_of::<StorageProtocolDataDescriptorHeader>() {
        return None;
    }
    let protocol_type = le_u32(bytes, 8);
    let data_type = le_u32(bytes, 12);
    let data_offset = le_u32(bytes, 24) as usize;
    let data_len = le_u32(bytes, 28) as usize;
    if protocol_type != STORAGE_PROTOCOL_TYPE_NVME || data_type != NVME_DATA_TYPE_LOG_PAGE || data_len < 512 {
        return None;
    }
    let start = 8usize.checked_add(data_offset)?;
    let end = start.checked_add(512)?;
    let payload: &[u8; 512] = bytes.get(start..end)?.try_into().ok()?;
    Some(super::smart_raw::parse_nvme_smart_log(dev, payload))
}

/// `IDEREGS` from `ntdddisk.h` (`#pragma pack(push, 1)`).
#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub(crate) struct IdeRegs {
    pub features: u8,
    pub sector_count: u8,
    pub sector_number: u8,
    pub cyl_low: u8,
    pub cyl_high: u8,
    pub drive_head: u8,
    pub command: u8,
    pub reserved: u8,
}

/// `SENDCMDINPARAMS` from `ntdddisk.h` (`#pragma pack(push, 1)`).
#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub(crate) struct SendCmdInParams {
    pub buffer_size: u32,
    pub drive_regs: IdeRegs,
    pub drive_number: u8,
    pub reserved: [u8; 3],
    pub reserved2: [u32; 4],
    pub buffer: [u8; 1],
}

/// `DRIVERSTATUS` from `ntdddisk.h` (`#pragma pack(push, 1)`).
#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub(crate) struct DriverStatus {
    pub driver_error: u8,
    pub ide_error: u8,
    pub reserved: [u8; 2],
    pub reserved2: [u32; 2],
}

/// Fixed header of `SENDCMDOUTPARAMS` before `bBuffer` (`ntdddisk.h`, packed).
#[allow(dead_code)]
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
pub(crate) struct SendCmdOutParamsHeader {
    pub buffer_size: u32,
    pub driver_status: DriverStatus,
}

/// `STORAGE_PREDICT_FAILURE` from `winioctl.h`.
#[allow(dead_code)]
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct StoragePredictFailure {
    pub predict_failure: u32,
    pub vendor_specific: [u8; 512],
}

/// `DEVICE_SEEK_PENALTY_DESCRIPTOR` from `winioctl.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct DeviceSeekPenaltyDescriptor {
    pub version: u32,
    pub size: u32,
    pub incurs_seek_penalty: u8,
    pub reserved: [u8; 3],
}

const _: () = {
    assert!(std::mem::size_of::<IdeRegs>() == 8);
    assert!(std::mem::size_of::<SendCmdInParams>() == SEND_CMD_IN_PARAMS_SIZE);
    assert!(std::mem::offset_of!(SendCmdInParams, drive_regs) == 4);
    assert!(std::mem::offset_of!(SendCmdInParams, drive_number) == 12);
    assert!(std::mem::offset_of!(SendCmdInParams, buffer) == 32);
    assert!(std::mem::size_of::<DriverStatus>() == 12);
    assert!(std::mem::size_of::<SendCmdOutParamsHeader>() == SEND_CMD_OUT_HDR_SIZE);
    assert!(std::mem::offset_of!(SendCmdOutParamsHeader, driver_status) == 4);
    assert!(std::mem::size_of::<StoragePredictFailure>() == 516);
    assert!(std::mem::offset_of!(StoragePredictFailure, predict_failure) == 0);
    assert!(std::mem::offset_of!(StoragePredictFailure, vendor_specific) == 4);
    assert!(std::mem::size_of::<DeviceSeekPenaltyDescriptor>() == 12);
    assert!(std::mem::offset_of!(DeviceSeekPenaltyDescriptor, incurs_seek_penalty) == 8);
};

/// Closed set of strictly read-only ATA SMART commands issued by Windows SATA
/// SMART collection. No enable/disable/self-test/write commands exist here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SmartReadCmd {
    ReadAttributes,
    ReadThresholds,
    ReturnStatus,
}

/// Build a packed 33-byte `SENDCMDINPARAMS` payload for a strictly read-only
/// ATA SMART command (`0xD0`, `0xD1`, or `0xDA`).
pub(crate) fn build_smart_cmd_in_params(drive_num: u8, cmd: SmartReadCmd) -> [u8; SEND_CMD_IN_PARAMS_SIZE] {
    let (features, buf_size): (u8, u32) = match cmd {
        SmartReadCmd::ReadAttributes => (SMART_READ_ATTRIBUTES, SMART_ATTR_BUF_SIZE as u32),
        SmartReadCmd::ReadThresholds => (SMART_READ_THRESHOLDS, SMART_ATTR_BUF_SIZE as u32),
        SmartReadCmd::ReturnStatus => (SMART_RETURN_STATUS, 0),
    };
    let mut out = [0u8; SEND_CMD_IN_PARAMS_SIZE];
    out[0..4].copy_from_slice(&buf_size.to_le_bytes());
    out[4] = features; // irDriveRegs.bFeaturesReg
    out[5] = 1; // irDriveRegs.bSectorCountReg
    out[6] = 1; // irDriveRegs.bSectorNumberReg
    out[7] = SMART_CYL_LOW; // irDriveRegs.bCylLowReg
    out[8] = SMART_CYL_HI; // irDriveRegs.bCylHighReg
    out[9] = 0xA0; // irDriveRegs.bDriveHeadReg
    out[10] = SMART_CMD; // irDriveRegs.bCommandReg
    out[12] = drive_num; // bDriveNumber
    out
}

/// Parse a `SENDCMDOUTPARAMS` buffer from `SMART_RCV_DRIVE_DATA` (`READ_ATTRIBUTES`
/// or `READ_THRESHOLDS`), returning the 512-byte ATA SMART payload when valid.
pub(crate) fn parse_smart_rcv_drive_data(bytes: &[u8]) -> Option<&[u8; 512]> {
    if bytes.len() < SEND_CMD_OUT_HDR_SIZE + SMART_ATTR_BUF_SIZE {
        return None;
    }
    let buf_size = le_u32(bytes, 0) as usize;
    let driver_err = bytes[4];
    if driver_err != 0 || buf_size < SMART_ATTR_BUF_SIZE {
        return None;
    }
    bytes[SEND_CMD_OUT_HDR_SIZE..SEND_CMD_OUT_HDR_SIZE + SMART_ATTR_BUF_SIZE].try_into().ok()
}

/// Parse a `SENDCMDOUTPARAMS` buffer from `SMART_SEND_DRIVE_COMMAND`
/// (`RETURN_SMART_STATUS = 0xDA`), where `bBuffer` holds an 8-byte `IDEREGS`.
/// Returns `Some(true)` on `(0x4F, 0xC2)` (healthy), `Some(false)` on
/// `(0xF4, 0x2C)` (threshold exceeded / failing), or `None` otherwise.
pub(crate) fn parse_smart_return_status(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < SEND_CMD_OUT_HDR_SIZE + 8 {
        return None;
    }
    if bytes[4] != 0 {
        return None;
    }
    let cyl_low = bytes[SEND_CMD_OUT_HDR_SIZE + 3];
    let cyl_high = bytes[SEND_CMD_OUT_HDR_SIZE + 4];
    match (cyl_low, cyl_high) {
        (0x4F, 0xC2) => Some(true),
        (0xF4, 0x2C) => Some(false),
        _ => None,
    }
}

/// Parse a `STORAGE_PREDICT_FAILURE` output buffer from `IOCTL_STORAGE_PREDICT_FAILURE`.
/// Returns `(predict_ok, optional_vendor_512)` where `predict_ok` is `true` when
/// `PredictFailure == 0`.
pub(crate) fn parse_storage_predict_failure(bytes: &[u8]) -> Option<(bool, Option<&[u8; 512]>)> {
    if bytes.len() < 4 {
        return None;
    }
    let predict_ok = le_u32(bytes, 0) == 0;
    let vendor: Option<&[u8; 512]> = bytes.get(4..516).and_then(|s| s.try_into().ok());
    Some((predict_ok, vendor))
}

/// Combine outputs of read-only Windows SATA SMART IOCTLs into a [`SmartHealth`].
///
/// Prefers the 512-byte attribute page from `SMART_RCV_DRIVE_DATA(READ_ATTRIBUTES)`
/// and falls back to `IOCTL_STORAGE_PREDICT_FAILURE`'s `VendorSpecific` page.
/// Requires at least one genuine health assessment (`RETURN_SMART_STATUS`,
/// `IOCTL_STORAGE_PREDICT_FAILURE`, or a non-empty `READ_THRESHOLDS` table) so
/// unreadable health status is never fabricated as `ok`.
pub(crate) fn combine_win_sata_smart(
    dev: &str,
    attrs: Option<&[u8; 512]>,
    thresh: Option<&[u8; 512]>,
    return_status_ok: Option<bool>,
    predict_failure: Option<(bool, Option<&[u8; 512]>)>,
) -> Option<super::smart_raw::SmartHealth> {
    let has_threshold_check = thresh.is_some_and(|t| super::smart_raw::parse_ata_smart_thresholds(t).iter().any(|&v| v > 0));
    if return_status_ok.is_none() && predict_failure.is_none() && !has_threshold_check {
        return None;
    }
    let predict_ok = predict_failure.map(|(ok, _)| ok);
    let smart_ok = return_status_ok.unwrap_or(true) && predict_ok.unwrap_or(true);
    let thresh_slice = thresh.map(|t| t.as_slice());
    if let Some(a) = attrs
        && let Some(sh) = super::smart_raw::parse_ata_smart_page(dev, smart_ok, a, thresh_slice)
    {
        return Some(sh);
    }
    if let Some((_, Some(vendor))) = predict_failure
        && let Some(sh) = super::smart_raw::parse_ata_smart_page(dev, smart_ok, vendor, thresh_slice)
    {
        return Some(sh);
    }
    if return_status_ok.is_some() || predict_failure.is_some() {
        return Some(super::smart_raw::SmartHealth { dev: dev.to_string(), healthy: smart_ok, critical_warning: u8::from(!smart_ok), ..Default::default() });
    }
    None
}

/// Merge `win-helper` SATA SMART entries with direct `Partial` health-only
/// results (from `IOCTL_STORAGE_PREDICT_FAILURE` after `GENERIC_READ|GENERIC_WRITE`
/// got `ERROR_ACCESS_DENIED`), keeping the helper's richer attributes while
/// preserving any failing direct health status and warning bits so an older
/// cached helper entry cannot mask a newly observed failure.
pub(crate) fn merge_sata_partial_and_helper(
    out: &mut Vec<(super::smart_raw::SmartHealth, bool)>,
    partial: Vec<(super::smart_raw::SmartHealth, bool)>,
    helper_items: Option<Vec<(super::smart_raw::SmartHealth, bool)>>,
) {
    if let Some(items) = helper_items {
        for (mut sh, rot) in items {
            if out.iter().any(|(existing, _)| existing.dev == sh.dev) {
                continue;
            }
            if let Some((p, _)) = partial.iter().find(|(p, _)| p.dev == sh.dev) {
                sh.healthy = sh.healthy && p.healthy;
                sh.critical_warning |= p.critical_warning;
            }
            out.push((sh, rot));
        }
    }
    for (sh, rot) in partial {
        if !out.iter().any(|(existing, _)| existing.dev == sh.dev) {
            out.push((sh, rot));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DriveTempSensor {
    pub index: u16,
    pub temp_c: f64,
    pub over_threshold_c: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct DriveTemps {
    pub critical_c: Option<f64>,
    pub warning_c: Option<f64>,
    pub sensors: Vec<DriveTempSensor>,
}

impl DriveTemps {
    /// Primary temperature for `t.<disk>`: sensor 0 (composite) when present,
    /// else the first valid sensor.
    pub(crate) fn primary_temp(&self) -> Option<f64> {
        self.sensors.iter().find(|s| s.index == 0).or_else(|| self.sensors.first()).map(|s| s.temp_c)
    }

    /// Append `"drives"` sensor rows for this disk to `out`.
    pub(crate) fn write_sensors(&self, disk_name: &str, out: &mut String) {
        for s in &self.sensors {
            let label = if s.index == 0 { format!("{disk_name} Composite") } else { format!("{disk_name} Sensor {}", s.index) };
            let max = self.critical_c.or(s.over_threshold_c);
            sensors::write_row(out, "drives", &label, "C", Some(s.temp_c), max);
        }
    }
}

/// Validate a signed drive temperature reading (°C). Rejects the SDK sentinel
/// `0x8000` (`i16::MIN`), zero (often left zeroed by drivers for unpopulated
/// slots), and physically implausible readings (`<= -40` or `> 150`).
pub(crate) fn valid_drive_temp(raw: i16) -> Option<f64> {
    if raw == STORAGE_TEMPERATURE_VALUE_NOT_REPORTED || raw == 0 || raw <= -40 || raw > 150 {
        return None;
    }
    Some(f64::from(raw))
}

/// Validate a drive warning/critical temperature threshold (°C).
pub(crate) fn valid_drive_threshold(raw: i16) -> Option<f64> {
    if raw == STORAGE_TEMPERATURE_VALUE_NOT_REPORTED || raw <= 0 || raw > 150 {
        return None;
    }
    Some(f64::from(raw))
}

fn le_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le_i16(b: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([b[off], b[off + 1]])
}

fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Parse a raw `STORAGE_TEMPERATURE_DATA_DESCRIPTOR` buffer returned by
/// `IOCTL_STORAGE_QUERY_PROPERTY` (`StorageDeviceTemperatureProperty`) into
/// `out`, reusing its `sensors` allocation in-place. Returns `true` if at
/// least one valid temperature sensor was decoded.
pub(crate) fn parse_storage_temperature_descriptor_into(bytes: &[u8], out: &mut DriveTemps) -> bool {
    const HDR: usize = std::mem::size_of::<StorageTemperatureDataDescriptorHeader>();
    const ENTRY: usize = std::mem::size_of::<StorageTemperatureInfo>();
    out.sensors.clear();
    out.critical_c = None;
    out.warning_c = None;
    if bytes.len() < HDR {
        return false;
    }
    out.critical_c = valid_drive_threshold(le_i16(bytes, 8));
    out.warning_c = valid_drive_threshold(le_i16(bytes, 10));
    let info_count = le_u16(bytes, 12) as usize;
    let avail = (bytes.len() - HDR) / ENTRY;
    let count = info_count.min(avail).min(MAX_DRIVE_TEMP_SENSORS);

    if out.sensors.capacity() < count {
        out.sensors.reserve(count - out.sensors.len());
    }
    for i in 0..count {
        let base = HDR + i * ENTRY;
        let index = le_u16(bytes, base);
        let temp_raw = le_i16(bytes, base + 2);
        let over_raw = le_i16(bytes, base + 4);
        if let Some(temp_c) = valid_drive_temp(temp_raw) {
            out.sensors.push(DriveTempSensor { index, temp_c, over_threshold_c: valid_drive_threshold(over_raw) });
        }
    }
    !out.sensors.is_empty()
}

/// Parse a raw `STORAGE_TEMPERATURE_DATA_DESCRIPTOR` buffer returned by
/// `IOCTL_STORAGE_QUERY_PROPERTY` (`StorageDeviceTemperatureProperty`).
/// Bounds `InfoCount` against `bytes.len()` and filters out invalid sensors.
#[cfg(test)]
pub(crate) fn parse_storage_temperature_descriptor(bytes: &[u8]) -> Option<DriveTemps> {
    let mut out = DriveTemps::default();
    parse_storage_temperature_descriptor_into(bytes, &mut out).then_some(out)
}

// ---------------------------------------------------------------- Wi-Fi (wlanapi.dll)

mod acpi;
#[cfg(windows)]
mod devices;
#[cfg(windows)]
mod imp;
mod wlan_battery;

pub(crate) use acpi::*;
pub(crate) use wlan_battery::*;

#[cfg(windows)]
pub(crate) use devices::{WinBatteryReader, WinWifi, query_power_policy};
#[cfg(windows)]
pub(crate) use imp::{
    SataScanFilter, SataSmartResult, query_acpi_thermal_zones, query_cpu_clusters, query_disk_bus_info, query_drive_temps, query_drive_temps_into,
    query_nvme_smart, query_sata_smart, query_sys_perf_info, scan_sata_smart,
};

// ---------------------------------------------------------------- account names

/// How long a SID that had no name is not looked up again.
const ACCOUNT_RETRY_NS: u64 = 600_000_000_000;

/// Account names by SID. A lookup that fails is remembered too: for a domain
/// account with no domain controller in reach it blocks for seconds.
pub(crate) struct AccountNames(Vec<(Vec<u8>, Result<String, u64>)>);

impl AccountNames {
    pub(crate) const fn new() -> Self {
        AccountNames(Vec::new())
    }

    /// The name of `sid`, from `lookup` the first time and, after a failure,
    /// again once ACCOUNT_RETRY_NS have passed.
    pub(crate) fn get(&mut self, sid: &[u8], now_ns: u64, lookup: impl FnOnce() -> Option<String>) -> Option<String> {
        if let Some(i) = self.0.iter().position(|(k, _)| k == sid) {
            match &self.0[i].1 {
                Ok(name) => return Some(name.clone()),
                Err(failed) if now_ns.saturating_sub(*failed) < ACCOUNT_RETRY_NS => return None,
                Err(_) => drop(self.0.swap_remove(i)),
            }
        }
        let r = lookup();
        if self.0.len() >= 64 {
            self.0.clear();
        }
        self.0.push((sid.to_vec(), r.clone().ok_or(now_ns)));
        r
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn make_temp_descriptor(crit: i16, warn: i16, info_count: u16, entries: &[(u16, i16, i16)]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&40u32.to_le_bytes()); // Version
        let size = (24 + entries.len() * 16) as u32;
        buf.extend_from_slice(&size.to_le_bytes()); // Size
        buf.extend_from_slice(&crit.to_le_bytes());
        buf.extend_from_slice(&warn.to_le_bytes());
        buf.extend_from_slice(&info_count.to_le_bytes());
        buf.extend_from_slice(&[0u8; 2]); // Reserved0
        buf.extend_from_slice(&[0u8; 8]); // Reserved1
        for &(idx, temp, over) in entries {
            buf.extend_from_slice(&idx.to_le_bytes());
            buf.extend_from_slice(&temp.to_le_bytes());
            buf.extend_from_slice(&over.to_le_bytes());
            buf.extend_from_slice(&STORAGE_TEMPERATURE_VALUE_NOT_REPORTED.to_le_bytes());
            buf.extend_from_slice(&[0u8; 8]);
        }
        buf
    }

    #[test]
    fn two_batteries_are_added_up() {
        let cell = |cap: u32, full: u32, design: u32, rate: i32, state: u32| {
            let info =
                BatteryInformation { capabilities: 0, full_charged_capacity: full, designed_capacity: design, cycle_count: full / 100, ..Default::default() };
            let status = BatteryStatus { power_state: state, capacity: cap, voltage: 12_000, rate };
            build_battery(Some(&info), Some(&status), None, None, None).unwrap()
        };
        // a ThinkPad: the internal battery rests while the other discharges
        let (a, b) = (cell(20_000, 20_000, 25_000, 0, 0), cell(10_000, 40_000, 50_000, -15_000, BATTERY_DISCHARGING));
        let one = combine_batteries(vec![b.clone()], None).unwrap();
        assert_eq!((one.pct, one.watts), (Some(25.0), Some(-15.0)));
        let both = combine_batteries(vec![a, b], None).unwrap();
        assert_eq!((both.pct, both.watts, both.state, both.full_wh), (Some(50.0), Some(-15.0), "discharging", Some(60.0)));
        assert_eq!((both.health, both.cycles, both.minutes), (Some(80.0), Some(400.0), Some(120.0)));
        assert!(combine_batteries(Vec::new(), None).is_none());
    }

    #[test]
    fn windows_interface_kinds() {
        for (hw, filter, ty, desc, octets, want) in [
            (true, false, 6, "Intel(R) Ethernet", 0, Some("ether")),
            (true, false, 71, "Intel(R) Wi-Fi 6E", 0, Some("wifi")),
            (true, false, 243, "Quectel Mobile Broadband", 0, Some("ether")),
            // down but once used: kept
            (true, false, 6, "Intel(R) Ethernet", 7, Some("ether")),
            (true, true, 6, "Intel(R) Ethernet-WFP Filter", 9, None),
            (false, false, 53, "Wintun Userspace Tunnel", 10, Some("vpn")),
            (false, false, 53, "WireGuard Tunnel", 10, Some("vpn")),
            (false, false, 53, "WireGuard Tunnel", 0, None),
            (false, false, 6, "TAP-Windows Adapter V9", 10, Some("vpn")),
            (true, false, 53, "OpenVPN Data Channel Offload", 10, Some("vpn")),
            (false, false, 6, "Hyper-V Virtual Ethernet Adapter", 10, None),
            (false, false, 131, "Microsoft Teredo Tunneling Adapter", 10, None),
            (false, false, 53, "Microsoft Wi-Fi Direct Virtual Adapter", 10, None),
        ] {
            assert_eq!(net_kind(hw, filter, ty, desc, octets, octets > 0 || want.is_some()), want, "{desc}");
        }
        // a Wi-Fi 7 driver's spare station adapters (absent or
        // disconnected, never used) are not listed until they carry traffic
        assert_eq!(net_kind(true, false, 71, "Qualcomm FastConnect C7700 NCM820A Wi-Fi 7 Network Adapter", 0, false), None);
        assert_eq!(net_kind(true, false, 71, "Qualcomm FastConnect C7700 NCM820A Wi-Fi 7 Network Adapter", 0, true), Some("wifi"));
        assert_eq!(net_kind(true, false, 71, "Qualcomm FastConnect C7700 NCM820A Wi-Fi 7 Network Adapter", 1, false), Some("wifi"));
        assert_eq!(net_kind(true, false, 6, "Unplugged Ethernet", 0, false), None);
    }

    #[test]
    fn disks_people_unplug() {
        let on = |bus: u32| {
            let mut d = [0u8; 40];
            d[28..32].copy_from_slice(&bus.to_le_bytes());
            unpluggable(&d)
        };
        assert!(on(7) && on(4) && on(12) && on(13));
        assert!(!on(11) && !on(17) && !on(0) && !unpluggable(&[7; 8]));
    }

    #[test]
    fn a_failed_account_lookup_is_not_repeated_at_once() {
        const S: u64 = 1_000_000_000;
        let mut a = AccountNames::new();
        assert_eq!(a.get(b"x", S, || Some("dev".into())).as_deref(), Some("dev"));
        assert_eq!(a.get(b"x", 2 * S, || unreachable!()).as_deref(), Some("dev"));
        assert_eq!(a.get(b"d", S, || None), None);
        assert_eq!(a.get(b"d", 600 * S, || unreachable!()), None);
        assert_eq!(a.get(b"d", 601 * S, || Some("me".into())).as_deref(), Some("me"));
        for i in 0..200u8 {
            let _ = a.get(&[i], S, || None);
        }
        assert!(a.0.len() <= 64);
    }

    #[test]
    fn ffi_layouts_match_windows_sdk() {
        assert_eq!(std::mem::size_of::<StoragePropertyQuery>(), 12);
        assert_eq!(std::mem::size_of::<StorageTemperatureInfo>(), 16);
        assert_eq!(std::mem::size_of::<StorageTemperatureDataDescriptorHeader>(), 24);
        assert_eq!(std::mem::size_of::<StorageTemperatureDataDescriptor>(), 40);
        assert_eq!(std::mem::size_of::<StorageProtocolSpecificData>(), 40);
        assert_eq!(std::mem::size_of::<StorageProtocolQuery>(), 48);
        assert_eq!(std::mem::size_of::<StorageProtocolDataDescriptorHeader>(), 48);
        assert_eq!(std::mem::size_of::<WlanInterfaceInfo>(), 532);
        assert_eq!(std::mem::size_of::<WlanInterfaceInfoList>(), 540);
        assert_eq!(std::mem::size_of::<Dot11Ssid>(), 36);
        assert_eq!(std::mem::size_of::<WlanAssociationAttributes>(), 68);
        assert_eq!(std::mem::size_of::<WlanConnectionAttributes>(), 604);
        assert_eq!(std::mem::size_of::<WlanRealtimeConnectionQualityHeader>(), 24);
        assert_eq!(std::mem::size_of::<BatteryQueryInformation>(), 12);
        assert_eq!(std::mem::size_of::<BatteryInformation>(), 36);
        assert_eq!(std::mem::size_of::<BatteryWaitStatus>(), 20);
        assert_eq!(std::mem::size_of::<BatteryStatus>(), 16);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<SpDeviceInterfaceData>(), 32);
            assert_eq!(std::mem::size_of::<SpDeviceInterfaceDetailDataW>(), 8);
        }
    }

    #[test]
    fn storage_temperature_descriptor_parsing_and_bounds() {
        assert_eq!(parse_storage_temperature_descriptor(&[]), None);
        assert_eq!(parse_storage_temperature_descriptor(&[0u8; 23]), None);

        // Multi-sensor NVMe drive with composite + sensor 1 + an unreported slot
        let buf = make_temp_descriptor(85, 80, 3, &[(0, 42, 80), (1, 51, 82), (2, STORAGE_TEMPERATURE_VALUE_NOT_REPORTED, 0)]);
        let parsed = parse_storage_temperature_descriptor(&buf).unwrap();
        assert_eq!(parsed.critical_c, Some(85.0));
        assert_eq!(parsed.warning_c, Some(80.0));
        assert_eq!(parsed.primary_temp(), Some(42.0));
        assert_eq!(parsed.sensors.len(), 2);

        let mut rows = String::from("t=1\n\n");
        parsed.write_sensors("disk0", &mut rows);
        assert!(rows.contains("drives\tdisk0 Composite\tC\t42.00\t85.00\n"), "{rows}");
        assert!(rows.contains("drives\tdisk0 Sensor 1\tC\t51.00\t85.00\n"), "{rows}");

        // Out-of-range and zero temperatures rejected
        let bad = make_temp_descriptor(
            STORAGE_TEMPERATURE_VALUE_NOT_REPORTED,
            0,
            4,
            &[(0, 0, 0), (1, -40, 0), (2, 151, 0), (3, STORAGE_TEMPERATURE_VALUE_NOT_REPORTED, 0)],
        );
        assert_eq!(parse_storage_temperature_descriptor(&bad), None);

        // Truncated buffer where InfoCount claims more entries than returned bytes
        let trunc = make_temp_descriptor(90, 85, 10, &[(0, 38, 85)]);
        let parsed = parse_storage_temperature_descriptor(&trunc).unwrap();
        assert_eq!(parsed.sensors.len(), 1);
        assert_eq!(parsed.primary_temp(), Some(38.0));

        // Sub-zero cold drive (-10 C) still valid; per-sensor threshold fallback when crit absent
        let cold = make_temp_descriptor(STORAGE_TEMPERATURE_VALUE_NOT_REPORTED, STORAGE_TEMPERATURE_VALUE_NOT_REPORTED, 1, &[(1, -10, 75)]);
        let parsed = parse_storage_temperature_descriptor(&cold).unwrap();
        assert_eq!(parsed.primary_temp(), Some(-10.0));
        let mut rows = String::new();
        parsed.write_sensors("disk1", &mut rows);
        assert_eq!(rows, "drives\tdisk1 Sensor 1\tC\t-10.00\t75.00\n");
    }

    #[test]
    fn wifi_quality_rssi_and_rate_mapping() {
        assert_eq!(wlan_quality_to_dbm(0), Some(-100));
        assert_eq!(wlan_quality_to_dbm(50), Some(-75));
        assert_eq!(wlan_quality_to_dbm(80), Some(-60));
        assert_eq!(wlan_quality_to_dbm(100), Some(-50));
        assert_eq!(wlan_quality_to_dbm(101), None);

        assert_eq!(valid_rssi_dbm(-58), Some(-58));
        assert_eq!(valid_rssi_dbm(0), None);
        assert_eq!(valid_rssi_dbm(-121), None);

        assert_eq!(wlan_rate_mbps(866_700, 433_300), Some(866.7));
        assert_eq!(wlan_rate_mbps(0, 300_000), Some(300.0));
        assert_eq!(wlan_rate_mbps(0, 0), None);
        assert_eq!(wlan_rate_mbps(u32::MAX, 0), None);

        // Disconnected interface emits nothing
        assert_eq!(resolve_wifi_sample(4, Some(-55), Some(90), 866_700, 866_700), None);
        // Connected prefers direct RSSI opcode over signal quality
        assert_eq!(
            resolve_wifi_sample(WLAN_INTERFACE_STATE_CONNECTED, Some(-54), Some(80), 1_201_000, 866_700),
            Some(WifiSample { rssi_dbm: Some(-54), rate_mbps: Some(1201.0) })
        );
        // Falls back to signal quality when RSSI opcode unavailable or invalid
        assert_eq!(
            resolve_wifi_sample(WLAN_INTERFACE_STATE_CONNECTED, None, Some(80), 866_700, 0),
            Some(WifiSample { rssi_dbm: Some(-60), rate_mbps: Some(866.7) })
        );
        assert_eq!(resolve_wifi_sample(WLAN_INTERFACE_STATE_CONNECTED, Some(0), Some(100), 0, 0), Some(WifiSample { rssi_dbm: Some(-50), rate_mbps: None }));
        // Direct RSSI still emits when current-connection query is denied (Location off)
        assert_eq!(resolve_wifi_sample(WLAN_INTERFACE_STATE_CONNECTED, Some(-62), None, 0, 0), Some(WifiSample { rssi_dbm: Some(-62), rate_mbps: None }));

        // Realtime connection quality (location-independent Windows 11 24H2+ path)
        assert_eq!(parse_realtime_connection_quality(&[0u8; 23]), None);
        let mut rt = [0u8; 40];
        rt[4..8].copy_from_slice(&84u32.to_le_bytes()); // ulLinkQuality
        rt[8..12].copy_from_slice(&866_700u32.to_le_bytes()); // ulRxRate
        rt[12..16].copy_from_slice(&1_201_000u32.to_le_bytes()); // ulTxRate
        rt[20..24].copy_from_slice(&1u32.to_le_bytes()); // ulNumLinks
        rt[36..40].copy_from_slice(&(-57i32).to_le_bytes()); // linksInfo[0].lRssi
        assert_eq!(parse_realtime_connection_quality(&rt), Some((Some(-57), 84, 1_201_000, 866_700)));
        // Header-only (ulNumLinks == 0) still yields quality and rates
        rt[20..24].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_realtime_connection_quality(&rt[..24]), Some((None, 84, 1_201_000, 866_700)));
    }

    #[test]
    fn battery_ioctl_and_fallback_conversion() {
        let info = BatteryInformation {
            capabilities: BATTERY_SYSTEM_BATTERY,
            designed_capacity: 60_000,
            full_charged_capacity: 54_000,
            cycle_count: 142,
            ..Default::default()
        };
        let status = BatteryStatus { power_state: BATTERY_DISCHARGING, capacity: 27_000, voltage: 11_400, rate: -12_000 };
        let b = build_battery(Some(&info), Some(&status), Some(3032), Some(8100), None).unwrap();
        assert_eq!(b.pct, Some(50.0));
        assert_eq!(b.state, "discharging");
        assert_eq!(b.health, Some(90.0));
        assert_eq!(b.full_wh, Some(54.0));
        assert_eq!(b.design_wh, Some(60.0));
        assert_eq!(b.cycles, Some(142.0));
        assert_eq!(b.watts, Some(-12.0));
        assert!((b.volts.unwrap() - 11.4).abs() < 1e-9);
        assert!((b.amps.unwrap() + 12.0 / 11.4).abs() < 1e-6);
        assert!((b.temp.unwrap() - 30.05).abs() < 1e-6);
        assert_eq!(b.minutes, Some(135.0));

        // Relative-capacity battery omits Wh/W but still reports % and health
        let rel_info = BatteryInformation {
            capabilities: BATTERY_SYSTEM_BATTERY | BATTERY_CAPACITY_RELATIVE,
            designed_capacity: 100,
            full_charged_capacity: 95,
            ..Default::default()
        };
        let rel_status = BatteryStatus { power_state: BATTERY_POWER_ON_LINE | BATTERY_CHARGING, capacity: 76, voltage: BATTERY_UNKNOWN_VOLTAGE, rate: 500 };
        let b = build_battery(Some(&rel_info), Some(&rel_status), None, None, None).unwrap();
        assert_eq!(b.pct, Some(80.0));
        assert_eq!(b.health, Some(95.0));
        assert_eq!(b.full_wh, None);
        assert_eq!(b.watts, None);
        assert_eq!(b.state, "charging");

        // Fallback to GetSystemPowerStatus when IOCTLs are unavailable
        let ps = SystemPowerFallback { ac_line: 0, battery_flag: 1, life_pct: 72, life_secs: 7200 };
        let b = build_battery(None, None, None, None, Some(ps)).unwrap();
        assert_eq!(b.pct, Some(72.0));
        assert_eq!(b.state, "discharging");
        assert_eq!(b.minutes, Some(120.0));

        let ps_full = SystemPowerFallback { ac_line: 1, battery_flag: 1, life_pct: 100, life_secs: u32::MAX };
        let b = build_battery(None, None, None, None, Some(ps_full)).unwrap();
        assert_eq!(b.state, "full");
        assert_eq!(b.minutes, None);

        let ps_chg = SystemPowerFallback { ac_line: 1, battery_flag: 9, life_pct: 55, life_secs: u32::MAX };
        let b = build_battery(None, None, None, None, Some(ps_chg)).unwrap();
        assert_eq!(b.state, "charging");

        // Absent battery returns None
        assert!(build_battery(None, None, None, None, None).is_none());
    }

    #[test]
    fn sys_perf_info_parsing_and_wraparound() {
        assert_eq!(parse_sys_perf_info(&[0u8; 0x63]), None);
        let mut raw = [0u8; 352];
        raw[0x50..0x54].copy_from_slice(&1000u32.to_le_bytes());
        raw[0x54..0x58].copy_from_slice(&400u32.to_le_bytes());
        raw[0x60..0x64].copy_from_slice(&250u32.to_le_bytes());
        let c1 = parse_sys_perf_info(&raw).unwrap();
        assert_eq!(c1, SysPerfCounters { page_read_count: 1000, page_read_io_count: 400, dirty_pages_write_count: 250, context_switches: Some(0) });

        let c2 = SysPerfCounters { page_read_count: 1045, page_read_io_count: 412, dirty_pages_write_count: 270, context_switches: Some(0) };
        assert_eq!(paging_rates(c1, c2, 1.0), Some((12.0, 45.0, 20.0)));
        assert_eq!(paging_rates(c1, c2, 0.0), None);
        assert_eq!(paging_rates(c1, c2, f64::NAN), None);

        // 32-bit ULONG wraparound
        let before =
            SysPerfCounters { page_read_count: u32::MAX - 9, page_read_io_count: u32::MAX - 2, dirty_pages_write_count: u32::MAX - 4, context_switches: None };
        let after = SysPerfCounters { page_read_count: 10, page_read_io_count: 5, dirty_pages_write_count: 5, context_switches: None };
        assert_eq!(paging_rates(before, after, 1.0), Some((8.0, 20.0, 10.0)));

        // Memory pressure bands
        assert_eq!(windows_mem_pressure(0, 0), None);
        assert_eq!(windows_mem_pressure(40, 100), Some((40.0, 1)));
        assert_eq!(windows_mem_pressure(75, 100), Some((75.0, 2)));
        assert_eq!(windows_mem_pressure(92, 100), Some((92.0, 4)));

        // ARM64 Prism & x64 process arch labels
        assert_eq!(win_arch_label(0x0000, 0xAA64), Some("ARM64"));
        assert_eq!(win_arch_label(0x8664, 0xAA64), Some("x64 (Prism)"));
        assert_eq!(win_arch_label(0x014C, 0xAA64), Some("x86 (Prism)"));
        assert_eq!(win_arch_label(0x0000, 0x8664), Some("x64"));
        assert_eq!(win_arch_label(0x014C, 0x8664), Some("x86"));

        let mc: Vec<u16> = "Memory Compression".encode_utf16().collect();
        assert!(wide_eq_ascii_ci(&mc, b"memory compression"));
        assert!(!wide_eq_ascii_ci(&mc, b"memory"));
    }

    #[test]
    fn storage_temp_parser_reuses_sensor_vec_in_place() {
        let mut temps = DriveTemps::default();
        let buf1 = make_temp_descriptor(85, 80, 2, &[(0, 40, 80), (1, 48, 82)]);
        assert!(parse_storage_temperature_descriptor_into(&buf1, &mut temps));
        assert_eq!(temps.sensors.len(), 2);
        let ptr1 = temps.sensors.as_ptr();
        let cap1 = temps.sensors.capacity();

        // Second parse with <= capacity reuses the exact same heap allocation
        let buf2 = make_temp_descriptor(85, 80, 2, &[(0, 43, 80), (1, 52, 82)]);
        assert!(parse_storage_temperature_descriptor_into(&buf2, &mut temps));
        assert_eq!(temps.sensors.as_ptr(), ptr1);
        assert_eq!(temps.sensors.capacity(), cap1);
        assert_eq!(temps.primary_temp(), Some(43.0));

        // Invalid/truncated buffer clears sensors cleanly without dropping capacity
        assert!(!parse_storage_temperature_descriptor_into(&[0u8; 8], &mut temps));
        assert!(temps.sensors.is_empty());
        assert_eq!(temps.primary_temp(), None);
        assert_eq!(temps.sensors.as_ptr(), ptr1);
    }

    #[test]
    fn wlan_unsupported_opcode_detection() {
        assert!(is_wlan_opcode_unsupported(ERROR_NOT_SUPPORTED));
        assert!(is_wlan_opcode_unsupported(ERROR_INVALID_PARAMETER));
        assert!(!is_wlan_opcode_unsupported(0));
        assert!(!is_wlan_opcode_unsupported(5)); // ERROR_ACCESS_DENIED (Location consent off)
        assert!(!is_wlan_opcode_unsupported(ERROR_INVALID_HANDLE));
        assert!(!is_wlan_opcode_unsupported(ERROR_SERVICE_NOT_ACTIVE));
    }

    #[test]
    fn proc_buf_growth_bounds_and_overflow_safety() {
        // Initial growth from empty uses at least 1.25x initial size
        let w1 = next_proc_buf_words(0, 0).unwrap();
        assert!(w1 >= PROC_BUF_INIT_WORDS);

        // Growth respects kernel-reported ReturnLength with 25% headroom
        let ret = 1_000_000u32;
        let w2 = next_proc_buf_words(PROC_BUF_INIT_WORDS, ret).unwrap();
        assert!(w2 * 8 >= (ret as usize) * 5 / 4);

        // Monotonic progress even when kernel returns 0
        let w3 = next_proc_buf_words(w2, 0).unwrap();
        assert!(w3 > w2);

        // Saturates cleanly at hard limit without overflowing under overflow-checks
        assert_eq!(next_proc_buf_words(PROC_BUF_INIT_WORDS, u32::MAX), Some(PROC_BUF_HARD_LIMIT_WORDS));
        assert_eq!(next_proc_buf_words(PROC_BUF_HARD_LIMIT_WORDS, u32::MAX), None);
    }

    #[test]
    fn utf16_prefix_strip_and_physical_drive_helpers() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(wide_starts_with_ascii_ci(&w("Tailscale\0"), b"tailscale"));
        assert!(wide_starts_with_ascii_ci(&w("TAILSCALE 2\0"), b"tailscale"));
        assert!(wide_starts_with_ascii_ci(&w("Microsoft Hyper-V Network Adapter #2\0"), b"microsoft hyper-v network adapter"));
        assert!(!wide_starts_with_ascii_ci(&w("Tail\0scale"), b"tailscale"));
        assert!(!wide_starts_with_ascii_ci(&w("Täilscale"), b"tailscale"));
        assert!(!wide_starts_with_ascii_ci(&w("Eth"), b"ethernet"));

        assert_eq!(String::from_utf16_lossy(strip_exe_utf16(&w("Claude.EXE"))), "Claude");
        assert_eq!(String::from_utf16_lossy(strip_exe_utf16(&w("svchost.exe"))), "svchost");
        assert_eq!(String::from_utf16_lossy(strip_exe_utf16(&w("claude.exe.exe"))), "claude.exe");
        assert_eq!(String::from_utf16_lossy(strip_exe_utf16(&w(".exe"))), "");
        assert_eq!(String::from_utf16_lossy(strip_exe_utf16(&w("a"))), "a");
        assert_eq!(String::from_utf16_lossy(strip_exe_utf16(&w("app\u{e9}.Exe"))), "app\u{e9}");

        for n in [0usize, 1, 9, 15, 123] {
            let (buf, len) = physical_drive_wide(n);
            assert_eq!(buf[len], 0);
            assert_eq!(String::from_utf16_lossy(&buf[..len]), format!(r"\\.\PhysicalDrive{n}"));
        }
    }

    #[test]
    fn parses_pagefile_linked_list() {
        assert_eq!(parse_pagefiles(&[], 4096), (0, 0));
        assert_eq!(parse_pagefiles(&[0u8; 15], 4096), (0, 0));

        // Two SYSTEM_PAGEFILE_INFORMATION entries linked by NextEntryOffset = 32
        let mut raw = vec![0u8; 64];
        raw[0..4].copy_from_slice(&32u32.to_le_bytes()); // NextEntryOffset
        raw[4..8].copy_from_slice(&1024u32.to_le_bytes()); // TotalSize (pages)
        raw[8..12].copy_from_slice(&256u32.to_le_bytes()); // TotalInUse (pages)
        raw[32..36].copy_from_slice(&0u32.to_le_bytes()); // end of chain
        raw[36..40].copy_from_slice(&2048u32.to_le_bytes());
        raw[40..44].copy_from_slice(&512u32.to_le_bytes());
        assert_eq!(parse_pagefiles(&raw, 4096), (3072 * 4096, 768 * 4096));
        assert_eq!(parse_pagefiles(&raw, 0), (3072 * 4096, 768 * 4096));
        assert_eq!(parse_pagefiles(&raw, 8192), (3072 * 8192, 768 * 8192));

        // Bogus NextEntryOffset past buffer end stops cleanly without panic
        raw[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_pagefiles(&raw, 4096), (1024 * 4096, 256 * 4096));
    }

    #[test]
    fn parses_nvme_protocol_descriptor_payload() {
        let mut buf = vec![0u8; 48 + 512];
        let total = buf.len() as u32;
        buf[0..4].copy_from_slice(&1u32.to_le_bytes()); // version
        buf[4..8].copy_from_slice(&total.to_le_bytes()); // size
        buf[8..12].copy_from_slice(&STORAGE_PROTOCOL_TYPE_NVME.to_le_bytes());
        buf[12..16].copy_from_slice(&NVME_DATA_TYPE_LOG_PAGE.to_le_bytes());
        buf[24..28].copy_from_slice(&40u32.to_le_bytes()); // protocol_data_offset
        buf[28..32].copy_from_slice(&512u32.to_le_bytes()); // protocol_data_length
        buf[48] = 0x04; // critical warning
        buf[49..51].copy_from_slice(&315u16.to_le_bytes()); // 42 C
        buf[51] = 97; // spare
        buf[53] = 11; // wear
        buf[48 + 128..48 + 136].copy_from_slice(&1234u64.to_le_bytes());
        buf[48 + 160..48 + 168].copy_from_slice(&2u64.to_le_bytes());

        let parsed = parse_nvme_protocol_descriptor("disk0", &buf).unwrap();
        assert_eq!(parsed.dev, "disk0");
        assert!(!parsed.healthy);
        assert_eq!(parsed.critical_warning, 0x04);
        assert_eq!(parsed.temp_c, Some(42));
        assert_eq!(parsed.avail_spare, Some(97));
        assert_eq!(parsed.wear_pct, Some(11));
        assert_eq!(parsed.power_on_hours, Some(1234));
        assert_eq!(parsed.media_errors, Some(2));

        // Reject wrong protocol or truncated payload
        let mut wrong_proto = buf.clone();
        wrong_proto[8..12].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(parse_nvme_protocol_descriptor("disk0", &wrong_proto), None);
        assert_eq!(parse_nvme_protocol_descriptor("disk0", &buf[..100]), None);
    }

    #[test]
    fn sata_descriptor_bus_and_seek_penalty_classification() {
        let make_desc = |removable: u8, bus: u32| {
            let mut b = [0u8; 40];
            b[10] = removable;
            b[28..32].copy_from_slice(&bus.to_le_bytes());
            b
        };
        assert!(is_fixed_sata_descriptor(&make_desc(0, BUS_TYPE_SATA)));
        assert!(is_fixed_sata_descriptor(&make_desc(0, BUS_TYPE_ATA)));
        assert!(!is_fixed_sata_descriptor(&make_desc(1, BUS_TYPE_SATA))); // removable SATA media skipped
        assert!(!is_fixed_sata_descriptor(&make_desc(0, BUS_TYPE_NVME))); // NVMe skipped
        assert!(!is_fixed_sata_descriptor(&make_desc(0, 7))); // USB skipped
        assert!(!is_fixed_sata_descriptor(&make_desc(0, 14))); // Virtual skipped
        assert!(!is_fixed_sata_descriptor(&make_desc(0, 16))); // Storage Spaces skipped
        assert!(!is_fixed_sata_descriptor(&[0u8; 20])); // truncated

        let mut sp = [0u8; 12];
        sp[4..8].copy_from_slice(&12u32.to_le_bytes());
        sp[8] = 0;
        assert_eq!(parse_seek_penalty(&sp), Some(false));
        assert!(!sata_rotational_from_seek_penalty(Some(&sp)));
        sp[8] = 1;
        assert_eq!(parse_seek_penalty(&sp), Some(true));
        assert!(sata_rotational_from_seek_penalty(Some(&sp)));
        assert_eq!(parse_seek_penalty(&sp[..8]), None);
        // Unknown / truncated seek penalty defaults conservatively to rotational
        assert!(sata_rotational_from_seek_penalty(None));
        assert!(sata_rotational_from_seek_penalty(Some(&sp[..8])));
    }

    #[test]
    fn sata_ioctl_builders_parsers_and_combine() {
        // Verify SENDCMDINPARAMS bytes for strictly read-only commands
        let in_attr = build_smart_cmd_in_params(2, SmartReadCmd::ReadAttributes);
        assert_eq!(u32::from_le_bytes(in_attr[0..4].try_into().unwrap()), 512);
        assert_eq!(in_attr[4], SMART_READ_ATTRIBUTES);
        assert_eq!(in_attr[7], SMART_CYL_LOW);
        assert_eq!(in_attr[8], SMART_CYL_HI);
        assert_eq!(in_attr[9], 0xA0);
        assert_eq!(in_attr[10], SMART_CMD);
        assert_eq!(in_attr[12], 2);

        let in_th = build_smart_cmd_in_params(1, SmartReadCmd::ReadThresholds);
        assert_eq!(u32::from_le_bytes(in_th[0..4].try_into().unwrap()), 512);
        assert_eq!(in_th[4], SMART_READ_THRESHOLDS);

        let in_st = build_smart_cmd_in_params(1, SmartReadCmd::ReturnStatus);
        assert_eq!(u32::from_le_bytes(in_st[0..4].try_into().unwrap()), 0);
        assert_eq!(in_st[4], SMART_RETURN_STATUS);

        // Build valid SMART_RCV_DRIVE_DATA response with attributes
        let mut rcv = vec![0u8; SEND_CMD_OUT_HDR_SIZE + 512];
        rcv[0..4].copy_from_slice(&512u32.to_le_bytes());
        rcv[4] = 0; // SMART_NO_ERROR
        let attr_base = SEND_CMD_OUT_HDR_SIZE + 2;
        // Slot 0: attr 194 temp = 37 C
        rcv[attr_base] = 194;
        rcv[attr_base + 3] = 63;
        rcv[attr_base + 5] = 37;
        // Slot 1: attr 5 reallocated = 2 (pre-fail bit 0 set)
        let s1 = attr_base + 12;
        rcv[s1] = 5;
        rcv[s1 + 1] = 0x33;
        rcv[s1 + 3] = 95;
        rcv[s1 + 5] = 2;
        // Slot 2: attr 197 pending = 1
        let s2 = attr_base + 24;
        rcv[s2] = 197;
        rcv[s2 + 3] = 100;
        rcv[s2 + 5] = 1;
        // Slot 3: attr 231 SSD life left = 94 (6% wear)
        let s3 = attr_base + 36;
        rcv[s3] = 231;
        rcv[s3 + 3] = 94;

        let attrs = parse_smart_rcv_drive_data(&rcv).unwrap();
        assert_eq!(attrs[2], 194);

        // Driver error or truncated SMART_RCV_DRIVE_DATA rejected
        let mut rcv_err = rcv.clone();
        rcv_err[4] = 3; // driver error
        assert_eq!(parse_smart_rcv_drive_data(&rcv_err), None);
        assert_eq!(parse_smart_rcv_drive_data(&rcv[..100]), None);

        // SMART_SEND_DRIVE_COMMAND RETURN_SMART_STATUS responses
        let mut st_buf = [0u8; 24];
        st_buf[19] = 0x4F;
        st_buf[20] = 0xC2;
        assert_eq!(parse_smart_return_status(&st_buf), Some(true));
        st_buf[19] = 0xF4;
        st_buf[20] = 0x2C;
        assert_eq!(parse_smart_return_status(&st_buf), Some(false));
        st_buf[4] = 1; // driver error
        assert_eq!(parse_smart_return_status(&st_buf), None);
        assert_eq!(parse_smart_return_status(&st_buf[..20]), None);

        // IOCTL_STORAGE_PREDICT_FAILURE response (healthy + vendor page)
        let mut pf = vec![0u8; 516];
        pf[0..4].copy_from_slice(&0u32.to_le_bytes()); // PredictFailure = 0
        pf[4..516].copy_from_slice(attrs);
        let (pf_ok, pf_vendor) = parse_storage_predict_failure(&pf).unwrap();
        assert!(pf_ok);
        assert!(pf_vendor.is_some());
        assert_eq!(parse_storage_predict_failure(&pf[..3]), None);
        assert_eq!(parse_storage_predict_failure(&pf[..4]), Some((true, None)));

        // Combine: SMART_RCV_DRIVE_DATA + RETURN_SMART_STATUS + PREDICT_FAILURE
        let sh = combine_win_sata_smart("disk1", Some(attrs), None, Some(true), Some((true, pf_vendor))).unwrap();
        assert!(sh.healthy);
        assert_eq!(sh.critical_warning, 0);
        assert_eq!(sh.temp_c, Some(37));
        assert_eq!(sh.wear_pct, Some(6));
        assert_eq!(sh.media_errors, Some(3));

        // Combine: IOCTL_STORAGE_PREDICT_FAILURE failing overrides passing RETURN_SMART_STATUS
        let sh_pf_fail = combine_win_sata_smart("disk1", Some(attrs), None, Some(true), Some((false, None))).unwrap();
        assert!(!sh_pf_fail.healthy);
        assert_eq!(sh_pf_fail.critical_warning, 1);

        // Combine: SMART_RCV_DRIVE_DATA absent, falls back to IOCTL_STORAGE_PREDICT_FAILURE VendorSpecific
        let sh_fb = combine_win_sata_smart("disk1", None, None, None, Some((true, pf_vendor))).unwrap();
        assert!(sh_fb.healthy);
        assert_eq!(sh_fb.temp_c, Some(37));
        assert_eq!(sh_fb.media_errors, Some(3));

        // Combine: threshold pre-fail trips health failure
        let mut th = [0u8; 512];
        th[2] = 5;
        th[3] = 95; // attr 5 cur=95 <= thresh=95 with pre-fail bit set
        let sh_th_fail = combine_win_sata_smart("disk1", Some(attrs), Some(&th), Some(true), Some((true, None))).unwrap();
        assert!(!sh_th_fail.healthy);
        assert_eq!(sh_th_fail.critical_warning, 1);

        // Combine: PredictFailure only (empty VendorSpecific) still emits health
        let sh_min = combine_win_sata_smart("disk1", None, None, None, Some((false, Some(&[0u8; 512])))).unwrap();
        assert!(!sh_min.healthy);
        assert_eq!(sh_min.critical_warning, 1);
        assert_eq!(sh_min.temp_c, None);

        // Combine: threshold-only health check (no RETURN_SMART_STATUS / PREDICT_FAILURE)
        let mut th_pass = [0u8; 512];
        th_pass[2] = 5;
        th_pass[3] = 10; // cur 95 > thresh 10 -> passing
        let sh_th_pass = combine_win_sata_smart("disk1", Some(attrs), Some(&th_pass), None, None).unwrap();
        assert!(sh_th_pass.healthy);
        assert_eq!(sh_th_pass.temp_c, Some(37));

        // Combine: bare attribute page with zero health assessment (no status, no predict, no thresholds) -> None
        assert_eq!(combine_win_sata_smart("disk1", Some(attrs), None, None, None), None);
        assert_eq!(combine_win_sata_smart("disk1", Some(attrs), Some(&[0u8; 512]), None, None), None);

        // Combine: nothing succeeded -> None
        assert_eq!(combine_win_sata_smart("disk1", None, None, None, None), None);

        // Merge: direct Partial failing PredictFailure must not be masked by a cached healthy helper entry
        let direct_fail = crate::collect::smart_raw::SmartHealth { dev: "disk1".into(), healthy: false, critical_warning: 1, ..Default::default() };
        let helper_cached_ok = crate::collect::smart_raw::SmartHealth {
            dev: "disk1".into(),
            healthy: true,
            critical_warning: 0,
            temp_c: Some(37),
            wear_pct: Some(6),
            avail_spare: None,
            power_on_hours: Some(5000),
            media_errors: Some(3),
        };
        let mut merged = Vec::new();
        merge_sata_partial_and_helper(&mut merged, vec![(direct_fail.clone(), false)], Some(vec![(helper_cached_ok, false)]));
        assert_eq!(merged.len(), 1);
        assert!(!merged[0].0.healthy);
        assert_eq!(merged[0].0.critical_warning, 1);
        assert_eq!(merged[0].0.temp_c, Some(37));
        assert_eq!(merged[0].0.media_errors, Some(3));

        // Merge: when helper is unavailable, Partial result is preserved as fallback
        let mut fallback = Vec::new();
        merge_sata_partial_and_helper(&mut fallback, vec![(direct_fail, false)], None);
        assert_eq!(fallback.len(), 1);
        assert!(!fallback[0].0.healthy);
        assert_eq!(fallback[0].0.critical_warning, 1);
    }

    #[test]
    fn sata_smart_ipc_to_storage_health_daemon_integration() {
        use crate::collect::storage_health::StorageHealth;
        use crate::series::{Registry, Sample};

        // Synthesize SATA SSD (disk1, healthy) + rotational SATA HDD (disk2, pre-fail tripped)
        let mut rcv1 = vec![0u8; SEND_CMD_OUT_HDR_SIZE + 512];
        rcv1[0..4].copy_from_slice(&512u32.to_le_bytes());
        let b1 = SEND_CMD_OUT_HDR_SIZE + 2;
        rcv1[b1] = 194;
        rcv1[b1 + 3] = 64;
        rcv1[b1 + 5] = 36; // 36 C
        rcv1[b1 + 12] = 5;
        rcv1[b1 + 12 + 3] = 100;
        rcv1[b1 + 12 + 5] = 0; // 0 reallocated
        rcv1[b1 + 24] = 9;
        rcv1[b1 + 24 + 5..b1 + 24 + 7].copy_from_slice(&4000u16.to_le_bytes());
        rcv1[b1 + 36] = 231;
        rcv1[b1 + 36 + 3] = 93; // 7% wear

        let mut rcv2 = vec![0u8; SEND_CMD_OUT_HDR_SIZE + 512];
        rcv2[0..4].copy_from_slice(&512u32.to_le_bytes());
        let b2 = SEND_CMD_OUT_HDR_SIZE + 2;
        rcv2[b2] = 190;
        rcv2[b2 + 3] = 58;
        rcv2[b2 + 5] = 42; // 42 C via 190 fallback
        rcv2[b2 + 12] = 5;
        rcv2[b2 + 12 + 1] = 0x33; // pre-fail
        rcv2[b2 + 12 + 3] = 8;
        rcv2[b2 + 12 + 5] = 4; // 4 reallocated
        rcv2[b2 + 24] = 198;
        rcv2[b2 + 24 + 3] = 100;
        rcv2[b2 + 24 + 5] = 2; // 2 offline uncorrectable

        let mut th2 = [0u8; 512];
        th2[2] = 5;
        th2[3] = 10; // cur 8 <= thresh 10 -> failing

        let sh1 = combine_win_sata_smart("disk1", parse_smart_rcv_drive_data(&rcv1), None, Some(true), None).unwrap();
        let sh2 = combine_win_sata_smart("disk2", parse_smart_rcv_drive_data(&rcv2), Some(&th2), Some(true), None).unwrap();

        // Round-trip through win-helper wire codec
        let mut wire = Vec::new();
        crate::win_helper::encode_smart(&mut wire, Some(&[(sh1, false), (sh2, true)]));
        let decoded = crate::win_helper::decode_smart_slice(&wire).unwrap().unwrap();
        assert_eq!(decoded.len(), 2);

        // Feed into StorageHealth and verify series, INFO, temp fallback, and sensors
        let mut reg = Registry::new();
        let mut sample = Sample::new();
        let mut storage = StorageHealth::default();
        storage.sample_with(&mut reg, &mut sample, 1_000_000_000, |include_rot| {
            assert!(include_rot);
            decoded.clone()
        });

        let get = |name: &str| reg.find(name).map(|id| sample.get(id));
        assert_eq!(get("d.disk1.health"), Some(0));
        assert_eq!(get("d.disk1.wear"), Some(7));
        assert_eq!(get("d.disk1.err"), Some(0));
        assert_eq!(storage.smart_temp("disk1"), Some(36));

        assert_eq!(get("d.disk2.health"), Some(1));
        assert_eq!(get("d.disk2.err"), Some(6));
        assert_eq!(storage.smart_temp("disk2"), Some(42));

        let mut info = String::new();
        storage.info(&mut info);
        assert!(info.contains("smart.disk1=ok\n"), "{info}");
        assert!(info.contains("smart.disk2=warn(0x01)\n"), "{info}");

        let mut sens = String::new();
        storage.write_sensors(&mut sens);
        assert!(sens.contains("drives\tdisk1 health\t\tok"), "{sens}");
        assert!(sens.contains("drives\tdisk1 temp\tC\t36.00"), "{sens}");
        assert!(sens.contains("drives\tdisk1 wear\t%\t7\t100"), "{sens}");
        assert!(sens.contains("drives\tdisk2 health\t\twarn(0x01)"), "{sens}");
        assert!(sens.contains("drives\tdisk2 temp\tC\t42.00"), "{sens}");
        assert!(sens.contains("drives\tdisk2 media errors\t\t6"), "{sens}");

        // Next 5-minute refresh (include_rot = false) updates SSD while keeping cached rotational HDD
        let mut sample2 = Sample::new();
        storage.sample_with(&mut reg, &mut sample2, 301_000_000_000, |include_rot| {
            assert!(!include_rot);
            let mut ssd_only = decoded[0].clone();
            ssd_only.0.temp_c = Some(38);
            vec![ssd_only]
        });
        assert_eq!(storage.smart_temp("disk1"), Some(38));
        assert_eq!(storage.smart_temp("disk2"), Some(42));
        assert_eq!(reg.find("d.disk2.health").map(|id| sample2.get(id)), Some(1));
    }

    #[test]
    fn parses_cpu_set_efficiency_clusters() {
        let make = |items: &[(u16, u8, u8, u8)]| {
            let mut out = Vec::with_capacity(items.len() * 32);
            for &(grp, lp, llc, eff) in items {
                let mut rec = [0u8; 32];
                rec[0..4].copy_from_slice(&32u32.to_le_bytes()); // Size
                rec[4..8].copy_from_slice(&0u32.to_le_bytes()); // CpuSetInformation
                rec[12..14].copy_from_slice(&grp.to_le_bytes());
                rec[14] = lp;
                rec[16] = llc;
                rec[18] = eff;
                out.extend_from_slice(&rec);
            }
            out
        };

        // Homogeneous CPU -> empty (no cpu.e/cpu.p, no cluster_tiers)
        let homo = make(&[(0, 0, 0, 0), (0, 1, 0, 0), (0, 2, 0, 0), (0, 3, 0, 0)]);
        assert_eq!(parse_cpu_sets(&homo), CpuClusters::default());

        // Snapdragon X2 Elite (18 cores: 6 E-cores at LLC 0, 6 P-cores at LLC 6, 6 P-cores at LLC 12)
        let mut x2 = Vec::new();
        for lp in 0..18u8 {
            let llc = (lp / 6) * 6;
            x2.push((0u16, lp, llc, u8::from(lp >= 6)));
        }
        let parsed = parse_cpu_sets(&make(&x2));
        assert_eq!(parsed.is_efficiency.len(), 18);
        assert_eq!(parsed.leading_e, 6);
        assert_eq!(parsed.types, "EEEEEEPPPPPPPPPPPP");
        assert!(parsed.is_efficiency[..6].iter().all(|&e| e));
        assert!(parsed.is_efficiency[6..].iter().all(|&e| !e));
        assert_eq!(parsed.cluster_tiers, vec![Some(b'E'), Some(b'P'), Some(b'P')]);

        // Intel Hybrid (P-cores first, E-cores last, all sharing L3 LLC 0):
        // classifies both, omits leading cores.e, emits types, marks shared LLC ambiguous (None)
        let intel = make(&[(0, 0, 0, 1), (0, 1, 0, 1), (0, 2, 0, 0), (0, 3, 0, 0)]);
        let parsed = parse_cpu_sets(&intel);
        assert_eq!(parsed.is_efficiency, vec![false, false, true, true]);
        assert_eq!(parsed.leading_e, 0);
        assert_eq!(parsed.types, "PPEE");
        assert_eq!(parsed.cluster_tiers, vec![None]);

        // Interleaved mixed tiers sharing one LLC stay ambiguous (never flip back to Some)
        let mixed = make(&[(0, 0, 0, 1), (0, 1, 0, 0), (0, 2, 0, 1)]);
        assert_eq!(parse_cpu_sets(&mixed).cluster_tiers, vec![None]);

        // Per-core private LLCs (every LP has a distinct LLC despite multi-core tiers)
        // must not map cluster thermal zones by LP index
        let private_llc = make(&[(0, 0, 0, 0), (0, 1, 1, 0), (0, 2, 2, 1), (0, 3, 3, 1)]);
        let parsed_priv = parse_cpu_sets(&private_llc);
        assert_eq!(parsed_priv.types, "EEPP");
        assert!(parsed_priv.cluster_tiers.is_empty());

        // Asymmetric multi-core + single-core tier (e.g. 4E + 3P + 1S) still maps clusters
        let asym = make(&[(0, 0, 0, 0), (0, 1, 0, 0), (0, 2, 0, 0), (0, 3, 0, 0), (0, 4, 4, 1), (0, 5, 4, 1), (0, 6, 4, 1), (0, 7, 7, 2)]);
        assert_eq!(parse_cpu_sets(&asym).cluster_tiers, vec![Some(b'E'), Some(b'P'), Some(b'S')]);

        // 3-tier hybrid (E + P + S) with distinct per-cluster LLCs: lowest=E, middle=P, highest=S
        let tri = make(&[(0, 0, 0, 0), (0, 1, 0, 0), (0, 2, 2, 1), (0, 3, 2, 1), (0, 4, 4, 2), (0, 5, 4, 2)]);
        let parsed = parse_cpu_sets(&tri);
        assert_eq!(parsed.leading_e, 2);
        assert_eq!(parsed.types, "EEPPSS");
        assert_eq!(parsed.cluster_tiers, vec![Some(b'E'), Some(b'P'), Some(b'S')]);

        // Unsorted / multi-group entries sort into (group, lp) order
        let multi = make(&[(1, 0, 0, 1), (0, 1, 0, 0), (0, 0, 0, 0)]);
        let parsed = parse_cpu_sets(&multi);
        assert_eq!(parsed.is_efficiency, vec![true, true, false]);
        assert_eq!(parsed.leading_e, 2);
        assert_eq!(parsed.types, "EEP");
        assert_eq!(parsed.cluster_tiers, vec![Some(b'E'), Some(b'P')]);

        // Truncated / bogus size stops cleanly
        assert_eq!(parse_cpu_sets(&[0u8; 10]), CpuClusters::default());
        assert_eq!(parse_cpu_sets(&[4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), CpuClusters::default());
    }

    /// A ThermalZone package: `ThermalZone (name) { body }`.
    fn thermal_zone(name: &[u8], body: &[u8]) -> Vec<u8> {
        let inner = name.len() + body.len();
        let mut tz = vec![0x5B, 0x85];
        if inner + 1 < 64 {
            tz.push((inner + 1) as u8);
        } else {
            let pkg_len = inner + 2;
            tz.push(0x40 | (pkg_len & 0x0F) as u8);
            tz.push((pkg_len >> 4) as u8);
        }
        tz.extend_from_slice(name);
        tz.extend_from_slice(body);
        tz
    }

    /// `Method (seg, 0, Serialized) { terms }` with a one-byte PkgLength.
    fn aml_method(seg: [u8; 4], terms: &[u8]) -> Vec<u8> {
        let mut m = vec![0x14, (1 + 4 + 1 + terms.len()) as u8];
        m.extend_from_slice(&seg);
        m.push(0x08);
        m.extend_from_slice(terms);
        m
    }

    fn ssdt(zones: &[Vec<u8>]) -> Vec<u8> {
        let mut aml = b"SSDT".to_vec();
        aml.resize(36, 0);
        zones.iter().for_each(|z| aml.extend_from_slice(z));
        aml
    }

    // A Gigabyte AM4 desktop board's only ACPI thermal zone (`\_TZ.TZ10`, from
    // its SSDT), behind a blank table header. Its `_TMP` calls a method, may
    // Notify, then returns 0x0B54 (290.0 K, 16.9 °C) whatever the load;
    // `_PSV` returns the same constant, so Windows also reports Throttle
    // Reasons = 1 forever.
    const CONSTANT_TZ10: &[u8] = include_bytes!("../../../tests/fixtures/gigabyte-am4-tz10.aml");

    #[test]
    fn constant_tmp_placeholder_zone_from_a_desktop_board() {
        let zones = AcpiThermalZones::from_tables([CONSTANT_TZ10]);
        assert_eq!(zones.constant_tmp, [("TZ10".to_string(), 2900)].into());
        assert!(zones.names.is_empty());
        assert!(zones.is_constant(r"\_TZ.TZ10", 2900));
        assert!(!zones.is_constant(r"\_TZ.TZ10", 2901), "a reading that moves is a sensor");
        assert!(!zones.is_constant(r"\_TZ.TZ11", 2900));
        assert!(!AcpiThermalZones::default().is_constant(r"\_TZ.TZ10", 2900));
    }

    #[test]
    fn constant_tmp_needs_a_single_definition_returning_only_an_integer() {
        let one = |body: &[u8]| AcpiThermalZones::from_tables([ssdt(&[thermal_zone(b"TZ00", body)]).as_slice()]).constant_tmp.get("TZ00").copied();
        // Name (_TMP, 0x0BB8) and Method (_TMP) { Return (0x0BB8) }, with each integer encoding.
        assert_eq!(one(&[&[0x08][..], b"_TMP", &[0x0B, 0xB8, 0x0B]].concat()), Some(3000));
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B])), Some(3000));
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x0A, 0x64])), Some(100));
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x0C, 0xB8, 0x0B, 0, 0])), Some(3000));
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x0E, 0xB8, 0x0B, 0, 0, 0, 0, 0, 0])), Some(3000));
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x00])), Some(0));
        // The constant itself may contain the ReturnOp byte.
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x0B, 0xA4, 0x0B])), Some(0x0BA4));
        // Sensor reads: Return (Local0), Return (\_SB.TMPV), Return (Add (…)).
        assert_eq!(one(&aml_method(*b"_TMP", &[0x70, 0x0B, 0xB8, 0x0B, 0x60, 0xA4, 0x60])), None);
        assert_eq!(one(&aml_method(*b"_TMP", &[&[0xA4, 0x5C, 0x2E][..], b"_SB_TMPV"].concat())), None);
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x72, 0x60, 0x0B, 0xAC, 0x0A, 0x00])), None);
        // A sensor read with a constant fallback: If (ECOK) { Return (Local0) } Return (0x0BB8).
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA0, 0x04, 0x45, 0xA4, 0x60, 0xA4, 0x0B, 0xB8, 0x0B])), None);
        // Defined twice, not defined, or a trailing term after the Return.
        let twice = [aml_method(*b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]), aml_method(*b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B])].concat();
        assert_eq!(one(&twice), None);
        assert_eq!(one(&aml_method(*b"_PSV", &[0xA4, 0x0B, 0xB8, 0x0B])), None);
        assert_eq!(one(&aml_method(*b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B, 0x5B, 0x22, 0x0A, 0x0A])), None);
        // A method whose PkgLength runs past the zone.
        let mut long = aml_method(*b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]);
        long[1] += 8;
        assert_eq!(one(&long), None);
        // A reference to _TMP elsewhere in the zone is not a definition.
        let referenced =
            [aml_method(*b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]), aml_method(*b"_CRT", &[&[0xA4, 0x72][..], b"_TMP", &[0x0A, 0x64, 0x00]].concat())].concat();
        assert_eq!(one(&referenced), Some(3000));
    }

    #[test]
    fn constant_tmp_zones_must_agree_across_tables() {
        let constant = ssdt(&[thermal_zone(b"TZ00", &aml_method(*b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]))]);
        let other = ssdt(&[thermal_zone(b"TZ00", &aml_method(*b"_TMP", &[0xA4, 0x0B, 0x00, 0x0C]))]);
        let sensor = ssdt(&[thermal_zone(b"\\\x2E_SB_TZ00", &aml_method(*b"_TMP", &[0xA4, 0x60]))]);
        let agree = AcpiThermalZones::from_tables([constant.as_slice(), constant.as_slice()]);
        assert_eq!(agree.constant_tmp.get("TZ00"), Some(&3000));
        for tables in [[constant.as_slice(), sensor.as_slice()], [sensor.as_slice(), constant.as_slice()], [constant.as_slice(), other.as_slice()]] {
            assert!(AcpiThermalZones::from_tables(tables).constant_tmp.is_empty());
        }
    }

    #[test]
    fn constant_tmp_parser_survives_truncated_and_corrupted_tables() {
        // A table cut inside `_TMP` gives nothing; one cut after it still has it.
        let tmp_end = CONSTANT_TZ10.windows(4).rposition(|w| w == [0xA4, 0x0B, 0x54, 0x0B]).unwrap() + 4;
        for n in 0..=CONSTANT_TZ10.len() {
            let zones = AcpiThermalZones::from_tables([&CONSTANT_TZ10[..n]]);
            let want = if n >= tmp_end { Some(&2900) } else { None };
            assert_eq!(zones.constant_tmp.get("TZ10"), want, "prefix {n}: {zones:?}");
        }
        let mut b = CONSTANT_TZ10.to_vec();
        for i in 36..b.len() {
            for x in [0x00, 0x14, 0x40, 0xA4, 0xFF] {
                let old = std::mem::replace(&mut b[i], x);
                let zones = AcpiThermalZones::from_tables([b.as_slice()]);
                assert!(zones.constant_tmp.len() <= 1, "byte {i} = {x:#x}: {zones:?}");
                b[i] = old;
            }
        }
    }

    #[test]
    fn parses_acpi_thermal_zone_strs_and_friendly_names() {
        // Synthetic DSDT with bare, rooted, dual, multi, and parent-prefixed
        // ThermalZone AML NameStrings carrying _STR UTF-16LE buffers.
        let make_tz = |name_bytes: &[u8], desc: &str| -> Vec<u8> {
            let mut body = Vec::new();
            body.extend_from_slice(name_bytes);
            body.extend_from_slice(b"_STR");
            body.push(0x11); // BufferOp
            body.push(0x00); // placeholder
            for ch in desc.encode_utf16().chain(Some(0)) {
                body.extend_from_slice(&ch.to_le_bytes());
            }
            let mut tz = vec![0x5B, 0x85];
            if 1 + body.len() < 64 {
                tz.push((1 + body.len()) as u8);
            } else {
                let pkg_len = 2 + body.len();
                tz.push(0x40 | (pkg_len & 0x0F) as u8);
                tz.push((pkg_len >> 4) as u8);
            }
            tz.extend_from_slice(&body);
            tz
        };
        let mut aml = vec![0u8; 36]; // ACPI SDT header
        aml.extend_from_slice(&make_tz(b"TZ0_", "CPU Cluster 0 Thermal Zone"));
        aml.extend_from_slice(&make_tz(b"TZ6_", "GPU Thermal Zone"));
        aml.extend_from_slice(&make_tz(b"TZ11", "NSP Thermal Zone"));
        // Rooted DualNamePath: \_TZ.TZ00
        aml.extend_from_slice(&make_tz(b"\\\x2E_TZ_TZ00", "Rooted GPU Thermal Zone"));
        // Rooted MultiNamePath: \_SB.PCI0.TZ02
        aml.extend_from_slice(&make_tz(b"\\\x2F\x03_SB_PCI0TZ02", "Chassis Skin Thermal Zone"));
        // Parent-prefixed NameSeg: ^^TZ03
        aml.extend_from_slice(&make_tz(b"^^TZ03", "Memory Thermal Zone"));
        let mut map = std::collections::BTreeMap::new();
        parse_acpi_thermal_zone_strs(&aml, &mut map);
        assert_eq!(map.get("TZ0").map(String::as_str), Some("CPU Cluster 0 Thermal Zone"));
        assert_eq!(map.get("TZ6").map(String::as_str), Some("GPU Thermal Zone"));
        assert_eq!(map.get("TZ11").map(String::as_str), Some("NSP Thermal Zone"));
        assert_eq!(map.get("TZ00").map(String::as_str), Some("Rooted GPU Thermal Zone"));
        assert_eq!(map.get("TZ02").map(String::as_str), Some("Chassis Skin Thermal Zone"));
        assert_eq!(map.get("TZ03").map(String::as_str), Some("Memory Thermal Zone"));

        // Truncated or malformed AML NameStrings never panic
        assert_eq!(aml_name_string(b"\\\x2F\x03_SB_", 0, 7), None);
        assert_eq!(aml_name_string(b"\x00", 0, 1), None);
        let mut empty = std::collections::BTreeMap::new();
        parse_acpi_thermal_zone_strs(&[0x5B, 0x85, 0xFF], &mut empty);
        assert!(empty.is_empty());

        // Friendly iStat-style names & canonical groups
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ0", Some("CPU Cluster 0 Thermal Zone")), ("cpu", "CPU Cluster 0".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ37", Some("SOC CPU")), ("cpu", "CPU Die".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ33", Some("U5000(CPU)")), ("cpu", "CPU Proximity (U5000)".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ6", Some("GPU Thermal Zone")), ("gpu", "GPU Die".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ11", Some("NSP Thermal Zone")), ("npu", "NPU".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ3", Some("QMX0 Thermal Zone")), ("soc", "SoC Matrix 0".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ91", Some("QC_TZ")), ("soc", "SoC Thermal".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.TZ99", Some("Critical Thermal Zones for All Internal TSENS")), ("soc", "SoC Peak".into()));
        assert_eq!(friendly_acpi_zone(r"\_TZ.TZ00", None), ("board", "Thermal Zone 0".into()));
        assert_eq!(friendly_acpi_zone(r"\_TZ.THM1", None), ("board", "Thermal Zone 1".into()));
        assert_eq!(friendly_acpi_zone(r"\_SB.PCI0.EC.SKIN", None), ("board", "Chassis Skin".into()));

        // Explicit CPU cluster index parsing from ACPI _STR (no false matches on generic zones)
        assert_eq!(acpi_cpu_cluster_index(Some("CPU Cluster 0 Thermal Zone")), Some(0));
        assert_eq!(acpi_cpu_cluster_index(Some("CPU Cluster 1 Thermal Zone")), Some(1));
        assert_eq!(acpi_cpu_cluster_index(Some("CPU Cluster 2")), Some(2));
        assert_eq!(acpi_cpu_cluster_index(Some("CPU_CLUSTER_3 Thermal Sensor")), Some(3));
        assert_eq!(acpi_cpu_cluster_index(Some("CPU Cluster0 Thermal Zone")), Some(0));
        assert_eq!(acpi_cpu_cluster_index(Some("SOC CPU")), None);
        assert_eq!(acpi_cpu_cluster_index(Some("CPU Thermal Zone")), None);
        assert_eq!(acpi_cpu_cluster_index(Some("U5000(CPU)")), None);
        assert_eq!(acpi_cpu_cluster_index(Some("GPU Thermal Zone")), None);
        assert_eq!(acpi_cpu_cluster_index(Some("QMX0 Thermal Zone")), None);
        assert_eq!(acpi_cpu_cluster_index(None), None);
    }

    #[test]
    fn formats_windows_services_and_maps_power_policy_guids() {
        assert_eq!(format_win_services(vec![]), None);
        assert_eq!(format_win_services(vec!["Audiosrv".into()]).as_deref(), Some("svc:Audiosrv"));
        assert_eq!(
            format_win_services(vec!["lmhosts".into(), "Dhcp".into(), "dhcp".into(), "EventLog\t\n".into()]).as_deref(),
            Some("svc:Dhcp,EventLog,lmhosts")
        );
        // Many services sharing one svchost stay within MAX_CGROUP_LABEL_LEN with +N suffix
        let many: Vec<String> = (0..15).map(|i| format!("ServiceName{i:02}")).collect();
        let lbl = format_win_services(many).unwrap();
        assert!(lbl.len() <= crate::collect::cgroup::MAX_CGROUP_LABEL_LEN, "{lbl}");
        assert!(lbl.starts_with("svc:ServiceName00,") && lbl.contains(",+"), "{lbl}");

        // Power Plan & Power Mode GUID mapping
        let balanced = Guid::new(0x381b_4222, 0xf694, 0x41f0, [0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf, 0x2e]);
        let best_perf = Guid::new(0xded5_74b5, 0x45a0, 0x4f42, [0x87, 0x37, 0x46, 0x34, 0x5c, 0x09, 0xc2, 0x38]);
        let efficiency = Guid::new(0x961c_c777, 0x2547, 0x4f9d, [0x81, 0x74, 0x7d, 0x86, 0x18, 0x1b, 0x8a, 0x7a]);
        let unknown = Guid::new(0x1111_2222, 0x3333, 0x4444, [5; 8]);
        assert_eq!(power_plan_name(&balanced), Some("Balanced"));
        assert_eq!(power_plan_name(&unknown), None);
        assert_eq!(power_mode_name(&best_perf, false), Some("Best Performance"));
        assert_eq!(power_mode_name(&efficiency, false), Some("Best Power Efficiency"));
        assert_eq!(power_mode_name(&best_perf, true), Some("Energy Saver"));
        assert_eq!(power_mode_name(&unknown, false), None);
    }

    #[test]
    fn windows_disk_net_tcp_ctxt_and_volume_extents_helpers() {
        // Context switches offset 0x128 in SYSTEM_PERFORMANCE_INFORMATION
        let mut buf = vec![0u8; 0x130];
        buf[SYS_PERF_PAGE_READ_COUNT_OFF..SYS_PERF_PAGE_READ_COUNT_OFF + 4].copy_from_slice(&100u32.to_le_bytes());
        buf[SYS_PERF_PAGE_READ_IO_COUNT_OFF..SYS_PERF_PAGE_READ_IO_COUNT_OFF + 4].copy_from_slice(&50u32.to_le_bytes());
        buf[SYS_PERF_DIRTY_PAGES_WRITE_COUNT_OFF..SYS_PERF_DIRTY_PAGES_WRITE_COUNT_OFF + 4].copy_from_slice(&20u32.to_le_bytes());
        buf[SYS_PERF_CONTEXT_SWITCHES_OFF..SYS_PERF_CONTEXT_SWITCHES_OFF + 4].copy_from_slice(&900_000u32.to_le_bytes());
        let parsed = parse_sys_perf_info(&buf).unwrap();
        assert_eq!(parsed.context_switches, Some(900_000));
        // Short buffer still parses paging counters with context_switches = None
        assert_eq!(parse_sys_perf_info(&buf[..SYS_PERF_MIN_BYTES]).unwrap().context_switches, None);
        // 32-bit wrapping delta for ctxt_rate
        assert_eq!(ctxt_rate(u32::MAX - 99, 200, 30.0), Some(10.0));
        assert_eq!(ctxt_rate(0, 100, 0.0), None);

        // Disk IOPS + await (100 ns -> ms)
        let (rio, wio, await_ms) = disk_io_since([300, 600, 3_000_000], [150, 300, 1_500_000], 30.0).unwrap();
        assert!((rio - 5.0).abs() < 1e-9);
        assert!((wio - 10.0).abs() < 1e-9);
        assert!((await_ms.unwrap() - (150.0 / 450.0)).abs() < 1e-9);
        // Zero ops -> await_ms is None
        let (rio0, wio0, aw0) = disk_io_since([10, 20, 500], [10, 20, 500], 30.0).unwrap();
        assert_eq!((rio0, wio0, aw0), (0.0, 0.0, None));
        // 32-bit wrap on ReadCount/WriteCount
        let (riow, wiow, _) = disk_io_since([5, 10, 100_000], [u32::MAX as u64 - 4, u32::MAX as u64 - 9, 0], 10.0).unwrap();
        assert!((riow - 1.0).abs() < 1e-9);
        assert!((wiow - 2.0).abs() < 1e-9);

        // Net detail rates
        let nr = net_detail_rates([100, 200, 1, 2, 3, 4], [400, 800, 1, 5, 6, 4], 30.0).unwrap();
        assert_eq!(nr, [10.0, 20.0, 0.0, 0.1, 0.1, 0.0]);

        // TCP rates with 32-bit wrap
        let (retrans, active, passive) = tcp_rates_since([u32::MAX - 2, 10, 20], [3, 40, 80], 30.0).unwrap();
        assert_eq!((retrans, active, passive), (0.2, 1.0, 2.0));

        // VOLUME_DISK_EXTENTS parsing (deduplicates disks, ignores truncated trailing extent)
        let mut vde = vec![0u8; 8 + 24 * 3];
        vde[0..4].copy_from_slice(&3u32.to_le_bytes());
        vde[8..12].copy_from_slice(&0u32.to_le_bytes());
        vde[32..36].copy_from_slice(&2u32.to_le_bytes());
        vde[56..60].copy_from_slice(&0u32.to_le_bytes()); // duplicate
        assert_eq!(parse_volume_disk_extents(&vde), vec![0, 2]);
        assert_eq!(parse_volume_disk_extents(&vde[..4]), Vec::<u32>::new());
    }
}

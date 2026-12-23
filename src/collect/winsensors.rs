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
        pct: left_wh.zip(full_wh).map(|(l, f)| (100.0 * l / f).clamp(0.0, 100.0)).or(mean).or(ps.filter(|p| p.life_pct <= 100).map(|p| f64::from(p.life_pct))),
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

pub(crate) const WLAN_MAX_NAME_LENGTH: usize = 256;
pub(crate) const WLAN_INTERFACE_STATE_CONNECTED: u32 = 1;
pub(crate) const WLAN_INTF_OPCODE_CURRENT_CONNECTION: u32 = 7;
/// `wlan_intf_opcode_realtime_connection_quality` (19 in `wlanapi.h`): does
/// not include BSSID, so it works on Windows 11 24H2+ without Location consent.
pub(crate) const WLAN_INTF_OPCODE_REALTIME_CONNECTION_QUALITY: u32 = 19;
pub(crate) const WLAN_INTF_OPCODE_RSSI: u32 = 0x1000_0102;
pub(crate) const ERROR_INVALID_HANDLE: u32 = 6;
pub(crate) const ERROR_NOT_SUPPORTED: u32 = 50;
pub(crate) const ERROR_INVALID_PARAMETER: u32 = 87;
pub(crate) const ERROR_SERVICE_NOT_ACTIVE: u32 = 1062;

/// True when a `WlanQueryInterface` return code indicates the opcode itself is
/// unsupported on this OS version (so subsequent ticks should skip it).
pub(crate) fn is_wlan_opcode_unsupported(rc: u32) -> bool {
    matches!(rc, ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER)
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl Guid {
    pub(crate) const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        Self { d1, d2, d3, d4 }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WlanInterfaceInfo {
    pub interface_guid: Guid,
    pub description: [u16; WLAN_MAX_NAME_LENGTH],
    pub state: u32,
}

#[repr(C)]
pub(crate) struct WlanInterfaceInfoList {
    pub num_items: u32,
    pub index: u32,
    pub items: [WlanInterfaceInfo; 1],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Dot11Ssid {
    pub ssid_length: u32,
    pub ssid: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WlanAssociationAttributes {
    pub dot11_ssid: Dot11Ssid,
    pub dot11_bss_type: u32,
    pub dot11_bssid: [u8; 6],
    pub dot11_phy_type: u32,
    pub dot11_phy_index: u32,
    pub wlan_signal_quality: u32,
    pub rx_rate: u32,
    pub tx_rate: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WlanSecurityAttributes {
    pub security_enabled: i32,
    pub one_x_enabled: i32,
    pub dot11_auth_algorithm: u32,
    pub dot11_cipher_algorithm: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct WlanConnectionAttributes {
    pub is_state: u32,
    pub wlan_connection_mode: u32,
    pub profile_name: [u16; WLAN_MAX_NAME_LENGTH],
    pub association: WlanAssociationAttributes,
    pub security: WlanSecurityAttributes,
}

/// Fixed header of `WLAN_REALTIME_CONNECTION_QUALITY` before `linksInfo[]`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct WlanRealtimeConnectionQualityHeader {
    pub dot11_phy_type: u32,
    pub ul_link_quality: u32,
    pub ul_rx_rate: u32,
    pub ul_tx_rate: u32,
    pub b_is_mlo_connection: i32,
    pub ul_num_links: u32,
}

/// Parse a `WLAN_REALTIME_CONNECTION_QUALITY` buffer into
/// `(first_link_rssi, ul_link_quality, ul_tx_rate, ul_rx_rate)`.
pub(crate) fn parse_realtime_connection_quality(bytes: &[u8]) -> Option<(Option<i32>, u32, u32, u32)> {
    const HDR: usize = std::mem::size_of::<WlanRealtimeConnectionQualityHeader>();
    if bytes.len() < HDR {
        return None;
    }
    let quality = le_u32(bytes, 4);
    let rx_rate = le_u32(bytes, 8);
    let tx_rate = le_u32(bytes, 12);
    let num_links = le_u32(bytes, 20);
    // `linksInfo[0]` starts at offset 24: `UCHAR ucLinkID` (0), 3 bytes pad,
    // `ULONG ulChannelCenterFrequencyMhz` (4), `ULONG ulBandwidth` (8),
    // `LONG lRssi` (12..16).
    let link_rssi = if num_links >= 1 && bytes.len() >= HDR + 16 {
        let raw = i32::from_le_bytes([bytes[HDR + 12], bytes[HDR + 13], bytes[HDR + 14], bytes[HDR + 15]]);
        valid_rssi_dbm(raw)
    } else {
        None
    };
    Some((link_rssi, quality, tx_rate, rx_rate))
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WifiSample {
    pub rssi_dbm: Option<i32>,
    pub rate_mbps: Option<f64>,
}

/// Convert Windows `WLAN_SIGNAL_QUALITY` (`0..=100`) to dBm using Microsoft's
/// documented linear mapping: `0` -> `-100` dBm, `100` -> `-50` dBm
/// (`quality / 2 - 100`).
pub(crate) fn wlan_quality_to_dbm(quality: u32) -> Option<i32> {
    (quality <= 100).then(|| (quality as i32) / 2 - 100)
}

/// Accept a direct RSSI reading from `wlan_intf_opcode_rssi` when plausible.
pub(crate) fn valid_rssi_dbm(rssi: i32) -> Option<i32> {
    (-120..=-1).contains(&rssi).then_some(rssi)
}

/// Convert `ulTxRate` / `ulRxRate` (kbps) to Mb/s (`wifi.rate`). Prefers
/// `tx_kbps` when positive, falling back to `rx_kbps`.
pub(crate) fn wlan_rate_mbps(tx_kbps: u32, rx_kbps: u32) -> Option<f64> {
    let kbps = if tx_kbps > 0 { tx_kbps } else { rx_kbps };
    if kbps == 0 || kbps > 100_000_000 {
        return None;
    }
    Some(f64::from(kbps) / 1000.0)
}

/// Combine connection attributes (or realtime connection quality) and optional
/// `wlan_intf_opcode_rssi` into a `WifiSample`. Returns `None` unless the
/// interface is connected and reports at least one valid field.
pub(crate) fn resolve_wifi_sample(state: u32, rssi_opcode: Option<i32>, signal_quality: Option<u32>, tx_kbps: u32, rx_kbps: u32) -> Option<WifiSample> {
    if state != WLAN_INTERFACE_STATE_CONNECTED {
        return None;
    }
    let rssi_dbm = rssi_opcode.and_then(valid_rssi_dbm).or_else(|| signal_quality.and_then(wlan_quality_to_dbm));
    let rate_mbps = wlan_rate_mbps(tx_kbps, rx_kbps);
    (rssi_dbm.is_some() || rate_mbps.is_some()).then_some(WifiSample { rssi_dbm, rate_mbps })
}

// ---------------------------------------------------------------- Battery (SetupAPI + IOCTL_BATTERY_*)

/// `GUID_DEVICE_BATTERY` (`{72631e54-78a4-11d0-bcf7-00aa00b7b32a}`) from `poclass.h`.
pub(crate) const GUID_DEVICE_BATTERY: Guid = Guid { d1: 0x7263_1e54, d2: 0x78a4, d3: 0x11d0, d4: [0xbc, 0xf7, 0x00, 0xaa, 0x00, 0xb7, 0xb3, 0x2a] };

pub(crate) const DIGCF_PRESENT: u32 = 0x0000_0002;
pub(crate) const DIGCF_DEVICEINTERFACE: u32 = 0x0000_0010;

/// `CTL_CODE(FILE_DEVICE_BATTERY = 0x29, 0x10..=0x13, METHOD_BUFFERED = 0, FILE_READ_ACCESS = 1)`.
pub(crate) const IOCTL_BATTERY_QUERY_TAG: u32 = 0x0029_4040;
pub(crate) const IOCTL_BATTERY_QUERY_INFORMATION: u32 = 0x0029_4044;
pub(crate) const IOCTL_BATTERY_QUERY_STATUS: u32 = 0x0029_404C;

pub(crate) const BATTERY_INFORMATION_LEVEL: u32 = 0;
pub(crate) const BATTERY_TEMPERATURE_LEVEL: u32 = 2;
pub(crate) const BATTERY_ESTIMATED_TIME_LEVEL: u32 = 3;

pub(crate) const BATTERY_SYSTEM_BATTERY: u32 = 0x8000_0000;
pub(crate) const BATTERY_CAPACITY_RELATIVE: u32 = 0x4000_0000;
pub(crate) const BATTERY_UNKNOWN_CAPACITY: u32 = 0xFFFF_FFFF;
pub(crate) const BATTERY_UNKNOWN_TIME: u32 = 0xFFFF_FFFF;
pub(crate) const BATTERY_UNKNOWN_VOLTAGE: u32 = 0xFFFF_FFFF;
pub(crate) const BATTERY_UNKNOWN_RATE: i32 = i32::MIN;

pub(crate) const BATTERY_POWER_ON_LINE: u32 = 0x0000_0001;
pub(crate) const BATTERY_DISCHARGING: u32 = 0x0000_0002;
pub(crate) const BATTERY_CHARGING: u32 = 0x0000_0004;

/// `SP_DEVICE_INTERFACE_DATA` from `SetupAPI.h` (8-byte packed on 64-bit).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct SpDeviceInterfaceData {
    pub cb_size: u32,
    pub interface_class_guid: Guid,
    pub flags: u32,
    pub reserved: usize,
}

/// `SP_DEVICE_INTERFACE_DETAIL_DATA_W` header from `SetupAPI.h` (8-byte packed on 64-bit).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct SpDeviceInterfaceDetailDataW {
    pub cb_size: u32,
    pub device_path: [u16; 1],
}

/// `BATTERY_QUERY_INFORMATION` from `poclass.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct BatteryQueryInformation {
    pub battery_tag: u32,
    pub information_level: u32,
    pub at_rate: u32,
}

/// `BATTERY_INFORMATION` from `poclass.h`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct BatteryInformation {
    pub capabilities: u32,
    pub technology: u8,
    pub reserved: [u8; 3],
    pub chemistry: [u8; 4],
    pub designed_capacity: u32,
    pub full_charged_capacity: u32,
    pub default_alert1: u32,
    pub default_alert2: u32,
    pub critical_bias: u32,
    pub cycle_count: u32,
}

/// `BATTERY_WAIT_STATUS` from `poclass.h`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct BatteryWaitStatus {
    pub battery_tag: u32,
    pub timeout: u32,
    pub power_state: u32,
    pub low_capacity: u32,
    pub high_capacity: u32,
}

/// `BATTERY_STATUS` from `poclass.h`.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct BatteryStatus {
    pub power_state: u32,
    pub capacity: u32,
    pub voltage: u32,
    pub rate: i32,
}

/// Snapshot from `GetSystemPowerStatus` used as fallback when battery IOCTLs
/// are unavailable or omit fields.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemPowerFallback {
    pub ac_line: u8,
    pub battery_flag: u8,
    pub life_pct: u8,
    pub life_secs: u32,
}

/// Build a `sensors::Battery` from optional `IOCTL_BATTERY_*` responses and an
/// optional `GetSystemPowerStatus` fallback.
pub(crate) fn build_battery(
    info: Option<&BatteryInformation>,
    status: Option<&BatteryStatus>,
    temp_dk: Option<u32>,
    est_secs: Option<u32>,
    ps: Option<SystemPowerFallback>,
) -> Option<Battery> {
    let mut b = Battery::default();
    let relative = info.is_some_and(|i| (i.capabilities & BATTERY_CAPACITY_RELATIVE) != 0);

    let full_raw = info.map(|i| i.full_charged_capacity).filter(|&v| v > 0 && v != BATTERY_UNKNOWN_CAPACITY);
    let design_raw = info.map(|i| i.designed_capacity).filter(|&v| v > 0 && v != BATTERY_UNKNOWN_CAPACITY);
    let cap_raw = status.map(|s| s.capacity).filter(|&v| v != BATTERY_UNKNOWN_CAPACITY);

    if let (Some(full), Some(design)) = (full_raw, design_raw) {
        let health = 100.0 * f64::from(full) / f64::from(design);
        if health > 0.0 && health <= 200.0 {
            b.health = Some(health);
        }
    }
    if !relative {
        b.full_wh = full_raw.map(|v| f64::from(v) / 1000.0);
        b.design_wh = design_raw.map(|v| f64::from(v) / 1000.0);
    }
    if let Some(i) = info
        && i.cycle_count > 0
    {
        b.cycles = Some(f64::from(i.cycle_count));
    }

    if let (Some(cap), Some(full)) = (cap_raw, full_raw) {
        b.pct = Some((100.0 * f64::from(cap) / f64::from(full)).clamp(0.0, 100.0));
    } else if let Some(p) = ps
        && p.life_pct <= 100
    {
        b.pct = Some(f64::from(p.life_pct));
    }

    if let Some(st) = status {
        b.state = if (st.power_state & BATTERY_CHARGING) != 0 {
            "charging"
        } else if (st.power_state & BATTERY_DISCHARGING) != 0 {
            "discharging"
        } else if (st.power_state & BATTERY_POWER_ON_LINE) != 0 {
            if b.pct.is_some_and(|p| p >= 99.5) { "full" } else { "not charging" }
        } else {
            ""
        };
        if st.voltage > 0 && st.voltage != BATTERY_UNKNOWN_VOLTAGE {
            let v = f64::from(st.voltage) / 1000.0;
            if v > 0.0 && v < 100.0 {
                b.volts = Some(v);
            }
        }
        if !relative && st.rate != BATTERY_UNKNOWN_RATE {
            let mut w = f64::from(st.rate) / 1000.0;
            if (b.state == "discharging" && w > 0.0) || (b.state == "charging" && w < 0.0) {
                w = -w;
            }
            if w.abs() < 1000.0 {
                b.watts = Some(w);
                if let Some(v) = b.volts
                    && v > 0.5
                {
                    b.amps = Some(w / v);
                }
            }
        }
    }

    if b.state.is_empty()
        && let Some(p) = ps
    {
        b.state = if (p.battery_flag & 8) != 0 {
            "charging"
        } else if p.ac_line == 0 {
            "discharging"
        } else if p.ac_line == 1 {
            if b.pct.is_some_and(|pct| pct >= 99.5) { "full" } else { "on AC" }
        } else {
            ""
        };
    }

    // BatteryTemperature returns tenths of a Kelvin (e.g. 3000 = 26.85 C).
    if let Some(dk) = temp_dk.filter(|&v| v > 0) {
        let c = f64::from(dk) / 10.0 - 273.15;
        if c > -40.0 && c < 150.0 {
            b.temp = Some(c);
        }
    }

    if let Some(secs) = est_secs.filter(|&s| s > 0 && s != BATTERY_UNKNOWN_TIME) {
        b.minutes = Some(f64::from(secs) / 60.0);
    } else if let Some(p) = ps
        && p.ac_line == 0
        && p.life_secs > 0
        && p.life_secs != u32::MAX
    {
        b.minutes = Some(f64::from(p.life_secs) / 60.0);
    } else if !relative
        && let (Some(cap), Some(w)) = (cap_raw, b.watts)
        && w.abs() > 0.05
    {
        let rem_wh = f64::from(cap) / 1000.0;
        let full_wh = b.full_wh.unwrap_or(rem_wh);
        b.minutes = Some(60.0 * (if w < 0.0 { rem_wh } else { (full_wh - rem_wh).max(0.0) }) / w.abs());
    }

    (b.pct.is_some() || !b.state.is_empty()).then_some(b)
}

// ---------------------------------------------------------------- SystemPerformanceInformation

/// Offset of `PageReadCount` (`ULONG`) in `SYSTEM_PERFORMANCE_INFORMATION`.
pub(crate) const SYS_PERF_PAGE_READ_COUNT_OFF: usize = 0x50;
/// Offset of `PageReadIoCount` (`ULONG`) in `SYSTEM_PERFORMANCE_INFORMATION`.
pub(crate) const SYS_PERF_PAGE_READ_IO_COUNT_OFF: usize = 0x54;
/// Offset of `DirtyPagesWriteCount` (`ULONG`) in `SYSTEM_PERFORMANCE_INFORMATION`.
pub(crate) const SYS_PERF_DIRTY_PAGES_WRITE_COUNT_OFF: usize = 0x60;
/// Offset of `ContextSwitches` (`ULONG`) in `SYSTEM_PERFORMANCE_INFORMATION`.
pub(crate) const SYS_PERF_CONTEXT_SWITCHES_OFF: usize = 0x128;
/// Minimum byte length needed to read paging counters safely.
pub(crate) const SYS_PERF_MIN_BYTES: usize = 0x64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SysPerfCounters {
    /// Pages read from disk to resolve hard page faults (`\Memory\Pages Input/sec`, pages).
    pub page_read_count: u32,
    /// Hard page fault read I/Os (`\Memory\Page Reads/sec`, ops).
    pub page_read_io_count: u32,
    /// Dirty pages written to the pagefile (`\Memory\Pages Output/sec`, pages).
    pub dirty_pages_write_count: u32,
    /// System-wide thread context switches (`\System\Context Switches/sec`).
    pub context_switches: Option<u32>,
}

/// Extract `PageReadCount`, `PageReadIoCount`, `DirtyPagesWriteCount`, and
/// `ContextSwitches` from a raw `SYSTEM_PERFORMANCE_INFORMATION` buffer.
/// Resilient to trailing struct growth across Windows 10/11/Server builds.
pub(crate) fn parse_sys_perf_info(bytes: &[u8]) -> Option<SysPerfCounters> {
    if bytes.len() < SYS_PERF_MIN_BYTES {
        return None;
    }
    let context_switches = (bytes.len() >= SYS_PERF_CONTEXT_SWITCHES_OFF + 4).then(|| le_u32(bytes, SYS_PERF_CONTEXT_SWITCHES_OFF));
    Some(SysPerfCounters {
        page_read_count: le_u32(bytes, SYS_PERF_PAGE_READ_COUNT_OFF),
        page_read_io_count: le_u32(bytes, SYS_PERF_PAGE_READ_IO_COUNT_OFF),
        dirty_pages_write_count: le_u32(bytes, SYS_PERF_DIRTY_PAGES_WRITE_COUNT_OFF),
        context_switches,
    })
}

/// Context switches per second (2 significant digits) from two consecutive
/// `SYSTEM_PERFORMANCE_INFORMATION::ContextSwitches` (`ULONG`) counters.
pub(crate) fn ctxt_rate(prev: u32, cur: u32, dt_s: f64) -> Option<f64> {
    if dt_s <= 0.0 || !dt_s.is_finite() {
        return None;
    }
    Some(parse::sig(f64::from(cur.wrapping_sub(prev)) / dt_s, 2))
}

/// Keep full precision for fractional values under 10 (matching Linux/macOS
/// `slow_rate`), rounding larger numbers to two significant digits.
fn slow_val(v: f64) -> f64 {
    if v.is_nan() || v <= 0.0 {
        0.0
    } else if v < 10.0 {
        v
    } else {
        parse::sig(v, 2)
    }
}

/// Disk read/write IOPS and mean wait time in ms from two `DISK_PERFORMANCE`
/// snapshots: `[ReadCount, WriteCount, ReadTime + WriteTime]` where `ReadTime`
/// and `WriteTime` are in 100 ns ticks and counts are 32-bit.
pub(crate) fn disk_io_since(cur: [u64; 3], prev: [u64; 3], dt_s: f64) -> Option<(f64, f64, Option<f64>)> {
    if dt_s <= 0.0 || !dt_s.is_finite() {
        return None;
    }
    let dr = (cur[0] as u32).wrapping_sub(prev[0] as u32) as u64;
    let dw = (cur[1] as u32).wrapping_sub(prev[1] as u32) as u64;
    let dt_100ns = cur[2].saturating_sub(prev[2]);
    let ops = dr.saturating_add(dw);
    let await_ms = (ops > 0).then(|| slow_val(dt_100ns as f64 / 10_000.0 / ops as f64));
    Some((slow_val(dr as f64 / dt_s), slow_val(dw as f64 / dt_s), await_ms))
}

/// Per-interface 30 s detail rates (`rxpk`, `txpk`, `rxerr`, `txerr`, `rxdrop`,
/// `txdrop`) in /s from two `MIB_IF_ROW2` snapshots.
pub(crate) fn net_detail_rates(prev: [u64; 6], cur: [u64; 6], dt_s: f64) -> Option<[f64; 6]> {
    if dt_s <= 0.0 || !dt_s.is_finite() {
        return None;
    }
    let mut out = [0.0; 6];
    for i in 0..6 {
        out[i] = slow_val(cur[i].saturating_sub(prev[i]) as f64 / dt_s);
    }
    Some(out)
}

/// TCP rates `(retrans, active, passive)` per second from two summed IPv4+IPv6
/// `MIB_TCPSTATS_LH` snapshots (`[retrans, active, passive]`).
pub(crate) fn tcp_rates_since(prev: [u32; 3], cur: [u32; 3], dt_s: f64) -> Option<(f64, f64, f64)> {
    if dt_s <= 0.0 || !dt_s.is_finite() {
        return None;
    }
    let r = |i: usize| slow_val(f64::from(cur[i].wrapping_sub(prev[i])) / dt_s);
    Some((r(0), r(1), r(2)))
}

/// Parse `VOLUME_DISK_EXTENTS` into deduplicated physical disk numbers in order.
/// Layout: `NumberOfDiskExtents: u32` (offset 0), 4 bytes padding, then
/// `NumberOfDiskExtents` `DISK_EXTENT` structs (24 bytes each, `DiskNumber: u32`
/// at offset 0 of each extent).
pub(crate) fn parse_volume_disk_extents(bytes: &[u8]) -> Vec<u32> {
    if bytes.len() < 8 {
        return Vec::new();
    }
    let count = le_u32(bytes, 0) as usize;
    let max_fit = (bytes.len() - 8) / 24;
    let mut out = Vec::new();
    for i in 0..count.min(max_fit) {
        let disk = le_u32(bytes, 8 + i * 24);
        if !out.contains(&disk) {
            out.push(disk);
        }
    }
    out
}

/// Compute `(majflt_per_s, swap_in_per_s, swap_out_per_s)` (2 significant
/// digits) from two consecutive `SYSTEM_PERFORMANCE_INFORMATION` snapshots.
/// Uses 32-bit `wrapping_sub` because NT's counters are `ULONG`.
pub(crate) fn paging_rates(prev: SysPerfCounters, cur: SysPerfCounters, dt_s: f64) -> Option<(f64, f64, f64)> {
    if dt_s <= 0.0 || !dt_s.is_finite() {
        return None;
    }
    let majflt = parse::sig(f64::from(cur.page_read_io_count.wrapping_sub(prev.page_read_io_count)) / dt_s, 2);
    let swap_in = parse::sig(f64::from(cur.page_read_count.wrapping_sub(prev.page_read_count)) / dt_s, 2);
    let swap_out = parse::sig(f64::from(cur.dirty_pages_write_count.wrapping_sub(prev.dirty_pages_write_count)) / dt_s, 2);
    Some((majflt, swap_in, swap_out))
}

/// Windows memory pressure `(pct, level)` from commit charge (`CommitTotal /
/// CommitLimit`). `level` follows `bedside`'s `mem.press` bands: `1` normal,
/// `2` warn (`>= 75%`), `4` critical (`>= 90%`).
pub(crate) fn windows_mem_pressure(commit_total: u64, commit_limit: u64) -> Option<(f64, i64)> {
    if commit_limit == 0 {
        return None;
    }
    let pct = (100.0 * commit_total as f64 / commit_limit as f64).clamp(0.0, 100.0);
    let level = if pct >= 90.0 {
        4
    } else if pct >= 75.0 {
        2
    } else {
        1
    };
    Some((pct, level))
}

/// Architecture / Prism emulation label from `IsWow64Process2` machine codes.
pub(crate) fn win_arch_label(process_machine: u16, native_machine: u16) -> Option<&'static str> {
    const UNKNOWN: u16 = 0x0000;
    const I386: u16 = 0x014C;
    const ARMNT: u16 = 0x01C4;
    const AMD64: u16 = 0x8664;
    const ARM64: u16 = 0xAA64;
    match native_machine {
        ARM64 => match process_machine {
            UNKNOWN | ARM64 => Some("ARM64"),
            AMD64 => Some("x64 (Prism)"),
            I386 => Some("x86 (Prism)"),
            ARMNT => Some("ARM32"),
            _ => None,
        },
        AMD64 => match process_machine {
            UNKNOWN | AMD64 => Some("x64"),
            I386 => Some("x86"),
            _ => None,
        },
        I386 => Some("x86"),
        _ => None,
    }
}

/// Allocation-free case-insensitive ASCII exact match on a UTF-16 slice.
pub(crate) fn wide_eq_ascii_ci(wide: &[u16], target_lower: &[u8]) -> bool {
    wide.len() == target_lower.len() && wide.iter().zip(target_lower).all(|(&w, &t)| w < 0x80 && (w as u8).to_ascii_lowercase() == t)
}

// ---------------------------------------------------------------- ACPI DSDT/SSDT ThermalZone _STR & iStat-style names

/// Decode an ACPI AML `PkgLength` starting at `aml[off]`, returning
/// `(header_bytes, pkg_len)` bounded by `aml.len() - off`.
fn aml_pkg_len(aml: &[u8], off: usize) -> Option<(usize, usize)> {
    let lead = *aml.get(off)?;
    let extra = (lead >> 6) as usize;
    let hdr = 1 + extra;
    if off.checked_add(hdr)? > aml.len() {
        return None;
    }
    let len = if extra == 0 {
        usize::from(lead & 0x3F)
    } else {
        let mut v = usize::from(lead & 0x0F);
        for i in 0..extra {
            v |= usize::from(aml[off + 1 + i]) << (4 + i * 8);
        }
        v
    };
    (len >= hdr).then_some((hdr, len))
}

fn is_aml_name_seg(seg: &[u8]) -> bool {
    seg.len() == 4 && (seg[0].is_ascii_uppercase() || seg[0] == b'_') && seg[1..].iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
}

/// Decode an AML `NameString` (ACPI §20.2.2) starting at `off` within `aml[..end]`.
/// Returns `(final_segment_trimmed_uppercase, next_offset)` so bare names
/// (`TZ0_`), rooted names (`\_TZ.TZ00`), multi-segment paths (`\_SB.PCI0.TZ01`),
/// and parent-prefixed names (`^TZ2_`) all resolve cleanly.
fn aml_name_string(aml: &[u8], off: usize, end: usize) -> Option<(String, usize)> {
    let mut p = off;
    if p >= end {
        return None;
    }
    if aml[p] == b'\\' {
        p += 1;
    } else {
        while p < end && aml[p] == b'^' {
            p += 1;
        }
    }
    if p >= end {
        return None;
    }
    let seg_count = match aml[p] {
        0x00 => return None, // NullName
        0x2E => {
            p += 1;
            2usize
        }
        0x2F => {
            if p + 1 >= end {
                return None;
            }
            let n = usize::from(aml[p + 1]);
            if n == 0 {
                return None;
            }
            p += 2;
            n
        }
        _ => 1usize,
    };
    let seg_bytes = seg_count.checked_mul(4)?;
    let next = p.checked_add(seg_bytes)?;
    if next > end {
        return None;
    }
    for i in 0..seg_count {
        if !is_aml_name_seg(&aml[p + i * 4..p + (i + 1) * 4]) {
            return None;
        }
    }
    let last = &aml[next - 4..next];
    let seg = std::str::from_utf8(last).ok()?.trim_end_matches('_').to_ascii_uppercase();
    (!seg.is_empty()).then_some((seg, next))
}

/// Call `f(zone_seg, body)` for every ACPI `ThermalZone` in a DSDT or SSDT
/// AML table, where `body` is the zone's package after its name. Each zone
/// is bounded by its own `PkgLength`, clipped to the table.
fn for_each_acpi_thermal_zone(aml: &[u8], mut f: impl FnMut(String, &[u8])) {
    if aml.len() < 44 {
        return;
    }
    let mut p = 36usize; // skip 36-byte ACPI SDT header
    while p + 8 <= aml.len() {
        // AML ExtOpPrefix (0x5B) + ThermalZoneOp (0x85)
        if aml[p] != 0x5B || aml[p + 1] != 0x85 {
            p += 1;
            continue;
        }
        let pkg_start = p + 2;
        let Some((hdr, pkg_len)) = aml_pkg_len(aml, pkg_start) else {
            p += 2;
            continue;
        };
        let pkg_end = pkg_start.saturating_add(pkg_len).min(aml.len());
        let name_off = pkg_start + hdr;
        let Some((zone_seg, body_off)) = aml_name_string(aml, name_off, pkg_end) else {
            p += 2;
            continue;
        };
        f(zone_seg, &aml[body_off..pkg_end]);
        p = pkg_end.max(p + 2);
    }
}

/// Extract ACPI `ThermalZone` `_STR` description strings from an ACPI DSDT or
/// SSDT AML table into `out` (keyed by uppercase 4-char NameSeg without
/// trailing `_`, e.g. `"TZ0"` -> `"CPU Cluster 0 Thermal Zone"`).
pub(crate) fn parse_acpi_thermal_zone_strs(aml: &[u8], out: &mut std::collections::BTreeMap<String, String>) {
    for_each_acpi_thermal_zone(aml, |zone_seg, body| {
        if out.contains_key(&zone_seg) {
            return;
        }
        // Search inside this ThermalZone's package for `_STR` followed by
        // a UTF-16LE Unicode string buffer (ACPI spec §6.1.10).
        let pkg_end = body.len();
        let mut k = 0;
        while k + 8 < pkg_end {
            if &body[k..k + 4] == b"_STR" {
                let scan_end = (k + 40).min(pkg_end);
                let mut u = k + 4;
                while u + 6 <= scan_end {
                    if (0x20..0x7F).contains(&body[u]) && body[u + 1] == 0 {
                        let mut s = String::new();
                        let mut uu = u;
                        while uu + 1 < pkg_end && s.len() < 96 {
                            let lo = body[uu];
                            let hi = body[uu + 1];
                            if lo == 0 && hi == 0 {
                                break;
                            }
                            if (0x20..0x7F).contains(&lo) && hi == 0 {
                                s.push(lo as char);
                                uu += 2;
                            } else {
                                s.clear();
                                break;
                            }
                        }
                        let trimmed = s.trim();
                        if trimmed.len() >= 3 {
                            out.insert(zone_seg, trimmed.to_string());
                            return;
                        }
                    }
                    u += 1;
                }
                return;
            }
            k += 1;
        }
    });
}

/// The value of an AML integer constant (`Zero`, `One`, `Ones`, `ByteConst`,
/// `WordConst`, `DWordConst` or `QWordConst`) that exactly fills `b`.
fn aml_integer_const(b: &[u8]) -> Option<u64> {
    let (&op, data) = b.split_first()?;
    let width = match op {
        0x00 | 0x01 | 0xFF => return data.is_empty().then_some(if op == 0xFF { u64::MAX } else { u64::from(op) }),
        0x0A => 1,
        0x0B => 2,
        0x0C => 4,
        0x0E => 8,
        _ => return None,
    };
    (data.len() == width).then(|| data.iter().rev().fold(0u64, |v, &x| (v << 8) | u64::from(x)))
}

/// The constant a ThermalZone's `_TMP` always returns, in tenths of a kelvin,
/// when firmware defines it as a fixed number rather than a sensor read.
/// Desktop boards publish such placeholder zones (one returns 2900, 16.9 °C,
/// at any load). `body` is the zone's package after its name.
///
/// Any doubt means `None` (a real sensor): `_TMP` must be defined exactly
/// once in the zone, as `Name (_TMP, Integer)` or as a method whose only
/// `ReturnOp` byte is its final `Return (Integer)`. A stray `0xA4` inside
/// other data can only hide a constant zone, never invent one.
pub(crate) fn aml_thermal_zone_constant_tmp(body: &[u8]) -> Option<u64> {
    const METHOD_OP: u8 = 0x14;
    const NAME_OP: u8 = 0x08;
    const RETURN_OP: u8 = 0xA4;
    let mut found: Option<Option<u64>> = None;
    let mut at = 0;
    while let Some(rel) = body.get(at..)?.windows(4).position(|w| w == b"_TMP") {
        let seg = at + rel;
        at = seg + 4;
        let verdict = if let Some(method_end) = (1..=4usize).find_map(|n| {
            // MethodOp PkgLength(n bytes) _TMP MethodFlags TermList
            let len_off = seg.checked_sub(n)?;
            (len_off >= 1 && body[len_off - 1] == METHOD_OP).then_some(())?;
            let (hdr, len) = aml_pkg_len(body, len_off)?;
            (hdr == n).then(|| len_off.checked_add(len))?
        }) {
            let terms = body.get(at + 1..method_end)?;
            [2usize, 3, 4, 6, 10].into_iter().find_map(|k| {
                let ret = terms.len().checked_sub(k)?;
                (terms[ret] == RETURN_OP && !terms[..ret].contains(&RETURN_OP)).then(|| aml_integer_const(&terms[ret + 1..]))?
            })
        } else if seg >= 1 && body[seg - 1] == NAME_OP {
            // Name (_TMP, Integer): the longest integer encoding is 9 bytes.
            (1..=9).find_map(|n| body.get(at..at + n).and_then(aml_integer_const))
        } else {
            continue; // a reference to _TMP, not its definition
        };
        if found.is_some() {
            return None; // defined twice: not sure which one Windows reads
        }
        found = Some(verdict);
    }
    found.flatten()
}

/// Collect each ACPI ThermalZone's constant `_TMP` (see
/// [`aml_thermal_zone_constant_tmp`]) from one AML table into `out`, keyed
/// like [`parse_acpi_thermal_zone_strs`]. A NameSeg whose zones disagree
/// across tables (one constant, one not, or two constants) maps to `None`;
/// [`AcpiThermalZones::from_tables`] drops those.
fn parse_acpi_constant_zones(aml: &[u8], out: &mut std::collections::BTreeMap<String, Option<u64>>) {
    for_each_acpi_thermal_zone(aml, |zone_seg, body| {
        let verdict = aml_thermal_zone_constant_tmp(body);
        out.entry(zone_seg).and_modify(|v| *v = v.filter(|&c| Some(c) == verdict).and(verdict)).or_insert(verdict);
    });
}

/// What the ACPI tables say about thermal zones, read once at startup:
/// `_STR` descriptions and placeholder zones whose `_TMP` is a constant.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AcpiThermalZones {
    /// `_STR` descriptions keyed by uppercase NameSeg (`"TZ6"` -> `"GPU Thermal Zone"`).
    pub names: std::collections::BTreeMap<String, String>,
    /// The fixed `_TMP` value, tenths of a kelvin, keyed by uppercase NameSeg.
    pub constant_tmp: std::collections::BTreeMap<String, u64>,
}

impl AcpiThermalZones {
    pub(crate) fn from_tables<'a>(tables: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut names = std::collections::BTreeMap::new();
        let mut constant = std::collections::BTreeMap::new();
        for aml in tables {
            parse_acpi_thermal_zone_strs(aml, &mut names);
            parse_acpi_constant_zones(aml, &mut constant);
        }
        let constant_tmp = constant.into_iter().filter_map(|(seg, v)| Some((seg, v?))).collect();
        Self { names, constant_tmp }
    }

    /// Whether the PerfLib zone `zone_path` (`\_TZ.TZ10`) reads `raw` (tenths
    /// of a kelvin), the constant its ACPI `_TMP` returns: a placeholder, not
    /// a sensor. Both must agree, so a misread table or a NameSeg shared with
    /// a real zone keeps the zone.
    pub(crate) fn is_constant(&self, zone_path: &str, raw: u64) -> bool {
        !self.constant_tmp.is_empty() && self.constant_tmp.get(&acpi_zone_seg(zone_path)) == Some(&raw)
    }
}

/// Extract the trailing ACPI segment of a PerfLib thermal zone path
/// (e.g. `r"\_SB.TZ37"` -> `"TZ37"`, `r"\_TZ.THM0"` -> `"THM0"`).
pub(crate) fn acpi_zone_seg(raw_path: &str) -> String {
    let tail = raw_path.rsplit(['.', '\\']).next().unwrap_or(raw_path);
    tail.trim().trim_end_matches('_').to_ascii_uppercase()
}

/// Strip noisy trailing words (`Thermal Zone`, `Thermal Sensor`, `Zone`, etc.)
/// case-insensitively.
fn strip_thermal_suffixes(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim();
        let lo = trimmed.to_ascii_lowercase();
        let cut = [" thermal zone", " thermal sensor", " temperature sensor", " temp sensor", " thermal", " sensor", " zone"]
            .iter()
            .find_map(|suf| lo.ends_with(suf).then(|| trimmed.len() - suf.len()));
        match cut {
            Some(n) if n > 0 => s = &trimmed[..n],
            _ => return trimmed,
        }
    }
}

/// Extract a 0-based hardware CPU cluster index from an ACPI `_STR` description
/// (e.g. `"CPU Cluster 0 Thermal Zone"` -> `Some(0)`, `"CPU Cluster 2"` -> `Some(2)`).
/// Requires an explicit `"cpu cluster <N>"` description so generic zones like
/// `"Thermal Zone 0"`, `"CPU Die"`, or `"CPU Proximity (U5000)"` never match.
pub(crate) fn acpi_cpu_cluster_index(acpi_str: Option<&str>) -> Option<usize> {
    let raw = acpi_str?.trim();
    if raw.is_empty() {
        return None;
    }
    let clean = strip_thermal_suffixes(raw).to_ascii_lowercase();
    let rest = clean.strip_prefix("cpu cluster ").or_else(|| clean.strip_prefix("cpu_cluster_")).or_else(|| clean.strip_prefix("cpu cluster"))?;
    let digits = rest.trim();
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| digits.parse::<usize>().ok()).flatten()
}

/// Map a Windows ACPI thermal zone path (plus optional DSDT/SSDT `_STR`
/// description) to a canonical `bedside-proto` sensor group (`"cpu"`, `"gpu"`,
/// `"soc"`, `"memory"`, `"drives"`, `"battery"`, `"board"`) and an
/// iStat Menus–style friendly label.
pub(crate) fn friendly_acpi_zone(raw_path: &str, acpi_str: Option<&str>) -> (&'static str, String) {
    if let Some(raw_str) = acpi_str.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = strip_thermal_suffixes(raw_str);
        let lo = clean.to_ascii_lowercase();

        // Well-known Snapdragon / Qualcomm / OEM ACPI _STR descriptions
        if lo == "soc cpu" || lo == "cpu die" || lo == "cpu package" || lo == "cpu" {
            return ("cpu", "CPU Die".into());
        }
        if lo == "gpu" || lo == "gpu die" {
            return ("gpu", "GPU Die".into());
        }
        if lo == "nsp" || lo == "nsp0" || lo == "cdsp" || lo == "npu" {
            return ("npu", "NPU".into());
        }
        if let Some(rest) = lo.strip_prefix("qmx")
            && !rest.is_empty()
            && rest.bytes().all(|b| b.is_ascii_digit())
        {
            return ("soc", format!("SoC Matrix {rest}"));
        }
        if lo == "qc_tz" || lo == "qctz" {
            return ("soc", "SoC Thermal".into());
        }
        if lo.contains("internal tsens") || lo.contains("all internal") {
            return ("soc", "SoC Peak".into());
        }
        // Board reference designator with parenthesized target, e.g. "U5000(CPU)"
        if let Some((prefix, inside)) = clean.split_once('(')
            && let Some(target) = inside.strip_suffix(')')
        {
            let p = prefix.trim();
            let t = target.trim();
            let tlo = t.to_ascii_lowercase();
            if tlo == "cpu" {
                return ("cpu", if p.is_empty() { "CPU Proximity".into() } else { format!("CPU Proximity ({p})") });
            }
            if tlo == "gpu" {
                return ("gpu", if p.is_empty() { "GPU Proximity".into() } else { format!("GPU Proximity ({p})") });
            }
            if tlo == "ssd" || tlo == "nvme" {
                return ("drives", if p.is_empty() { "SSD Proximity".into() } else { format!("SSD Proximity ({p})") });
            }
            if tlo == "mem" || tlo == "ddr" || tlo == "ram" {
                return ("memory", if p.is_empty() { "Memory Proximity".into() } else { format!("Memory Proximity ({p})") });
            }
        }
        // Generic classification by meaningful keywords
        if lo.contains("cpu") || lo.contains("core") || lo.contains("processor") || lo.contains("package") {
            return ("cpu", clean.to_string());
        }
        if lo.contains("gpu") || lo.contains("gfx") || lo.contains("graphics") || lo.contains("adreno") {
            return ("gpu", clean.to_string());
        }
        if lo.contains("npu") || lo.contains("nsp") || lo.contains("neural") {
            return ("npu", clean.to_string());
        }
        if lo.contains("soc") {
            return ("soc", clean.to_string());
        }
        if lo.contains("ddr") || lo.contains("dram") || lo.contains("dimm") || lo.contains("memory") {
            return ("memory", clean.to_string());
        }
        if lo.contains("nvme") || lo.contains("ssd") || lo.contains("disk") || lo.contains("storage") {
            return ("drives", clean.to_string());
        }
        if lo.contains("batt") {
            return ("battery", clean.to_string());
        }
        if lo.contains("wlan") || lo.contains("wifi") || lo.contains("wi-fi") {
            return ("board", "Wi-Fi".into());
        }
        if !clean.is_empty() {
            return ("board", clean.to_string());
        }
    }

    // Fallback when firmware provides no `_STR`: turn `\_SB.TZ00` / `\_TZ.THM0`
    // into clean human labels instead of raw ACPI backslash paths.
    let seg = acpi_zone_seg(raw_path);
    if let Some(num) = seg.strip_prefix("TZ").or_else(|| seg.strip_prefix("THM"))
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
    {
        let n = num.parse::<u32>().unwrap_or(0);
        return ("board", format!("Thermal Zone {n}"));
    }
    if seg.starts_with("CPU") {
        return ("cpu", format!("CPU ({seg})"));
    }
    if seg.starts_with("GPU") || seg.starts_with("GFX") {
        return ("gpu", format!("GPU ({seg})"));
    }
    if seg.starts_with("BAT") {
        return ("battery", format!("Battery ({seg})"));
    }
    if seg.starts_with("SSD") || seg.starts_with("NVME") {
        return ("drives", format!("SSD ({seg})"));
    }
    if seg.starts_with("MEM") || seg.starts_with("DDR") {
        return ("memory", format!("Memory ({seg})"));
    }
    if seg.starts_with("SKIN") {
        return ("board", "Chassis Skin".into());
    }
    if seg.starts_with("PCH") {
        return ("board", "Chipset (PCH)".into());
    }
    if seg.starts_with("VRM") {
        return ("board", "VRM".into());
    }
    if !seg.is_empty() { ("board", seg) } else { ("board", raw_path.to_string()) }
}

/// Format the list of Windows Services hosted by one PID into a compact
/// `"svc:Name1,Name2,+N"` label fitting `MAX_CGROUP_LABEL_LEN` (64 UTF-8 bytes).
pub(crate) fn format_win_services(names: Vec<String>) -> Option<String> {
    let mut clean: Vec<String> = names
        .into_iter()
        .map(|s| s.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r' | '\0')).collect::<String>().trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if clean.is_empty() {
        return None;
    }
    clean.sort_by(|a, b| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()).then_with(|| a.cmp(b)));
    clean.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

    const MAX_LEN: usize = crate::collect::cgroup::MAX_CGROUP_LABEL_LEN;
    let mut out = String::from("svc:");
    for (idx, name) in clean.iter().enumerate() {
        let rem = clean.len() - idx;
        let sep = if idx == 0 { "" } else { "," };
        if idx == 0 {
            let room = MAX_LEN - out.len();
            let take = crate::sys::str_prefix(name, room);
            out.push_str(take);
            if take.len() < name.len() {
                break;
            }
            continue;
        }
        // Leave room for `,+N` suffix if additional services remain after this one.
        let tail_reserve = if rem > 1 { 6 } else { 0 };
        if out.len() + sep.len() + name.len() + tail_reserve <= MAX_LEN {
            out.push_str(sep);
            out.push_str(name);
        } else {
            let suffix = format!(",+{rem}");
            if out.len() + suffix.len() <= MAX_LEN {
                out.push_str(&suffix);
            }
            break;
        }
    }
    Some(out)
}

/// Well-known Windows Power Plan GUIDs -> friendly display name.
pub(crate) fn power_plan_name(g: &Guid) -> Option<&'static str> {
    // Balanced: 381b4222-f694-41f0-9685-ff5bb260df2e
    const BALANCED: Guid = Guid::new(0x381b_4222, 0xf694, 0x41f0, [0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf, 0x2e]);
    // High Performance: 8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c
    const HIGH_PERF: Guid = Guid::new(0x8c5e_7fda, 0xe8bf, 0x4a96, [0x9a, 0x85, 0xa6, 0xe2, 0x3a, 0x8c, 0x63, 0x5c]);
    // Power Saver: a1841308-3541-4fab-bc81-f71556f20b4a
    const POWER_SAVER: Guid = Guid::new(0xa184_1308, 0x3541, 0x4fab, [0xbc, 0x81, 0xf7, 0x15, 0x56, 0xf2, 0x0b, 0x4a]);
    // Ultimate Performance: e9a42b02-d5df-448d-aa00-03f14749eb61
    const ULTIMATE: Guid = Guid::new(0xe9a4_2b02, 0xd5df, 0x448d, [0xaa, 0x00, 0x03, 0xf1, 0x47, 0x49, 0xeb, 0x61]);
    if *g == BALANCED {
        Some("Balanced")
    } else if *g == HIGH_PERF {
        Some("High Performance")
    } else if *g == POWER_SAVER {
        Some("Power Saver")
    } else if *g == ULTIMATE {
        Some("Ultimate Performance")
    } else {
        None
    }
}

/// Windows 10/11 Power Mode (effective overlay scheme GUID) + Energy Saver flag
/// -> friendly display name.
pub(crate) fn power_mode_name(g: &Guid, energy_saver: bool) -> Option<&'static str> {
    if energy_saver {
        return Some("Energy Saver");
    }
    const ZERO: Guid = Guid::new(0, 0, 0, [0; 8]);
    // Balanced: 381b4222-f694-41f0-9685-ff5bb260df2e
    const BALANCED: Guid = Guid::new(0x381b_4222, 0xf694, 0x41f0, [0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf, 0x2e]);
    // Best Power Efficiency (Win11) / Better Battery (Win10): 961cc777-2547-4f9d-8174-7d86181b8a7a
    const EFFICIENCY: Guid = Guid::new(0x961c_c777, 0x2547, 0x4f9d, [0x81, 0x74, 0x7d, 0x86, 0x18, 0x1b, 0x8a, 0x7a]);
    // Best Performance: ded574b5-45a0-4f42-8737-46345c09c238
    const BEST_PERF: Guid = Guid::new(0xded5_74b5, 0x45a0, 0x4f42, [0x87, 0x37, 0x46, 0x34, 0x5c, 0x09, 0xc2, 0x38]);
    // Legacy Win10 slider overlays
    const BETTER_BATTERY: Guid = Guid::new(0x3af9_b8d9, 0x7c97, 0x431d, [0xad, 0x78, 0x34, 0xa8, 0xbf, 0xea, 0x43, 0x9f]);
    const BETTER_PERF: Guid = Guid::new(0x7d24_baa7, 0x0b84, 0x480f, [0x84, 0x0c, 0x1b, 0x07, 0x43, 0xc0, 0x0f, 0x5f]);
    if *g == EFFICIENCY {
        Some("Best Power Efficiency")
    } else if *g == BEST_PERF {
        Some("Best Performance")
    } else if *g == BALANCED || *g == ZERO {
        Some("Balanced")
    } else if *g == BETTER_BATTERY {
        Some("Better Battery")
    } else if *g == BETTER_PERF {
        Some("Better Performance")
    } else {
        None
    }
}

// ---------------------------------------------------------------- pure hot-path helpers

/// Initial `SystemProcessInformation` buffer size in 8-byte words (512 KiB).
pub(crate) const PROC_BUF_INIT_WORDS: usize = 64 * 1024;
/// Retention cap for `Win::proc_buf` / `Procs::win_buf` in 8-byte words (4 MiB).
pub(crate) const PROC_BUF_MAX_RETAIN_WORDS: usize = 512 * 1024;
/// Hard ceiling for a single `SystemProcessInformation` growth attempt (64 MiB).
pub(crate) const PROC_BUF_HARD_LIMIT_WORDS: usize = 8 * 1024 * 1024;

/// Compute the next `u64`-word capacity for `NtQuerySystemInformation(SystemProcessInformation)`
/// after `STATUS_INFO_LENGTH_MISMATCH`. Uses saturating arithmetic (safe under
/// `overflow-checks = true`) and bounds growth to `PROC_BUF_HARD_LIMIT_WORDS`.
pub(crate) fn next_proc_buf_words(cur_cap_words: usize, ret_bytes: u32) -> Option<usize> {
    let cur_bytes = cur_cap_words.saturating_mul(8);
    let base_bytes = (ret_bytes as usize).max(cur_bytes).max(PROC_BUF_INIT_WORDS * 8);
    let grown_bytes = base_bytes.saturating_mul(5) / 4;
    let mut words = grown_bytes.div_ceil(8).max(cur_cap_words.saturating_add(1024));
    if cur_cap_words >= PROC_BUF_HARD_LIMIT_WORDS {
        return None;
    }
    if words > PROC_BUF_HARD_LIMIT_WORDS {
        words = PROC_BUF_HARD_LIMIT_WORDS;
    }
    Some(words)
}

/// Case-insensitive ASCII prefix match directly on a NUL-terminated (or
/// bounded) UTF-16 slice, with zero heap allocation. `prefix_lower` must be
/// lowercase ASCII bytes.
pub(crate) fn wide_starts_with_ascii_ci(wide: &[u16], prefix_lower: &[u8]) -> bool {
    if wide.len() < prefix_lower.len() {
        return false;
    }
    for (&w, &p) in wide.iter().zip(prefix_lower) {
        if w == 0 || w >= 0x80 || (w as u8).to_ascii_lowercase() != p {
            return false;
        }
    }
    true
}

/// Strip a trailing `.exe` (ASCII case-insensitive) from a UTF-16 image name
/// without allocating.
pub(crate) fn strip_exe_utf16(name: &[u16]) -> &[u16] {
    if name.len() >= 4 {
        let tail = &name[name.len() - 4..];
        if tail[0] == b'.' as u16
            && (tail[1] == b'e' as u16 || tail[1] == b'E' as u16)
            && (tail[2] == b'x' as u16 || tail[2] == b'X' as u16)
            && (tail[3] == b'e' as u16 || tail[3] == b'E' as u16)
        {
            return &name[..name.len() - 4];
        }
    }
    name
}

/// Format `\\.\PhysicalDrive{n}\0` into a fixed stack UTF-16 buffer (zero
/// heap allocation). Supports `0..=999`.
pub(crate) fn physical_drive_wide(n: usize) -> ([u16; 24], usize) {
    const PREFIX: &[u8] = br"\\.\PhysicalDrive";
    let mut buf = [0u16; 24];
    for (dst, &b) in buf.iter_mut().zip(PREFIX) {
        *dst = u16::from(b);
    }
    let mut len = PREFIX.len();
    let mut tmp = [0u8; 20];
    let mut d = 0usize;
    let mut v = n;
    loop {
        tmp[d] = b'0' + (v % 10) as u8;
        d += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while d > 0 && len + 1 < buf.len() {
        d -= 1;
        buf[len] = u16::from(tmp[d]);
        len += 1;
    }
    buf[len] = 0;
    (buf, len)
}

/// Per-logical-processor efficiency classification from
/// `GetSystemCpuSetInformation` (ordered by `(group, logical_processor)` to
/// match `SystemProcessorPerformanceInformation`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CpuClusters {
    /// `true` for cores in the lowest `EfficiencyClass` on heterogeneous CPUs
    /// (Snapdragon X / X2, Intel Hybrid, AMD Zen 4c/5c). Empty on homogeneous CPUs.
    pub is_efficiency: Vec<bool>,
    /// Non-zero only when all efficiency cores form the contiguous prefix
    /// `0..leading_e` (as on Snapdragon X2 Elite and Apple Silicon), so
    /// `cores.e` matches `bedside-proto`'s prefix contract.
    pub leading_e: usize,
    /// Per-logical-core cluster map (`E`, `P`, `S`), one ASCII character per
    /// logical CPU in `(group, logical_processor)` order. Empty on homogeneous CPUs.
    pub types: String,
    /// Sorted `(group, logical_processor)` keys parallel to `types` for exact
    /// lookup of PerfLib `Processor Information` (`group,proc`) instances.
    pub core_keys: Vec<(u16, u8)>,
    /// Tier (`Some(b'E' | b'P' | b'S')`) of each hardware CPU cluster indexed by
    /// first-seen `(group, last_level_cache_index)` in `(group, lp)` order.
    /// A cluster whose LLC is shared by mixed tiers (e.g. Intel Hybrid L3) is
    /// `None` so thermal zones are never misattributed. Empty on homogeneous CPUs.
    pub cluster_tiers: Vec<Option<u8>>,
}

impl CpuClusters {
    /// Return the tier byte (`b'E'`, `b'P'`, `b'S'`) for logical processor `(group, lp)`.
    pub fn tier_of(&self, group: u16, lp: u16) -> Option<u8> {
        let lp = u8::try_from(lp).ok()?;
        let idx = self.core_keys.binary_search(&(group, lp)).ok()?;
        self.types.as_bytes().get(idx).copied()
    }
}

/// Parse a raw `SYSTEM_CPU_SET_INFORMATION` stream into [`CpuClusters`].
/// Pure logic compiled on every platform for CI tests.
pub(crate) fn parse_cpu_sets(bytes: &[u8]) -> CpuClusters {
    const CPU_SET_INFORMATION: u32 = 0;
    const MIN_RECORD: usize = 24;
    const MAX_CORES: usize = 1024;
    let mut entries: Vec<(u16, u8, u8, u8)> = Vec::new();
    let mut off = 0usize;
    while off.checked_add(MIN_RECORD).is_some_and(|end| end <= bytes.len()) {
        let size = le_u32(bytes, off) as usize;
        if size < MIN_RECORD || off.checked_add(size).is_none_or(|end| end > bytes.len()) {
            break;
        }
        let ty = le_u32(bytes, off + 4);
        if ty == CPU_SET_INFORMATION && entries.len() < MAX_CORES {
            let group = le_u16(bytes, off + 12);
            let lp = bytes[off + 14];
            let llc = bytes[off + 16];
            let eff = bytes[off + 18];
            entries.push((group, lp, llc, eff));
        }
        off += size;
    }
    entries.sort_unstable_by_key(|&(g, lp, _, _)| (g, lp));
    entries.dedup_by_key(|&mut (g, lp, _, _)| (g, lp));
    let Some(&(_, _, _, first_eff)) = entries.first() else {
        return CpuClusters::default();
    };
    let (mut min_eff, mut max_eff) = (first_eff, first_eff);
    let mut distinct_eff = [first_eff; 3];
    let mut n_distinct = 1usize;
    for &(_, _, _, eff) in &entries {
        min_eff = min_eff.min(eff);
        max_eff = max_eff.max(eff);
        if !distinct_eff[..n_distinct].contains(&eff) && n_distinct < distinct_eff.len() {
            distinct_eff[n_distinct] = eff;
            n_distinct += 1;
        }
    }
    if min_eff == max_eff {
        return CpuClusters::default();
    }
    let is_efficiency: Vec<bool> = entries.iter().map(|&(_, _, _, eff)| eff == min_eff).collect();
    let first_p = is_efficiency.iter().position(|&e| !e).unwrap_or(is_efficiency.len());
    let leading_e = if first_p > 0 && is_efficiency[first_p..].iter().all(|&e| !e) { first_p } else { 0 };
    let three_tier = n_distinct >= 3;
    let types: String = entries
        .iter()
        .map(|&(_, _, _, eff)| {
            if eff == min_eff {
                'E'
            } else if three_tier && eff == max_eff {
                'S'
            } else {
                'P'
            }
        })
        .collect();
    let core_keys: Vec<(u16, u8)> = entries.iter().map(|&(g, lp, _, _)| (g, lp)).collect();
    let mut llc_keys: Vec<(u16, u8)> = Vec::new();
    let mut cluster_tiers: Vec<Option<u8>> = Vec::new();
    for (&(group, _, llc, _), &tier) in entries.iter().zip(types.as_bytes()) {
        if let Some(ci) = llc_keys.iter().position(|&k| k == (group, llc)) {
            if cluster_tiers[ci] != Some(tier) {
                cluster_tiers[ci] = None;
            }
        } else {
            llc_keys.push((group, llc));
            cluster_tiers.push(Some(tier));
        }
    }
    // If every LP reported a distinct LLC even though at least one tier has
    // multiple cores, LastLevelCacheIndex tracks private per-core caches
    // rather than hardware clusters; refuse to index cluster thermal zones by LP.
    if llc_keys.len() == entries.len() && entries.len() > n_distinct {
        cluster_tiers.clear();
    }
    CpuClusters { is_efficiency, leading_e, types, core_keys, cluster_tiers }
}

/// Sum `(total_bytes, used_bytes)` across a `SYSTEM_PAGEFILE_INFORMATION`
/// linked list written by `NtQuerySystemInformation(18)`.
pub(crate) fn parse_pagefiles(bytes: &[u8], page_size: u64) -> (u64, u64) {
    let page = if page_size > 0 { page_size } else { 4096 };
    let (mut total, mut used, mut off) = (0u64, 0u64, 0usize);
    // SYSTEM_PAGEFILE_INFORMATION: NextEntryOffset, TotalSize, TotalInUse, PeakUsage (all u32)
    while off.checked_add(16).is_some_and(|end| end <= bytes.len()) {
        let next = le_u32(bytes, off) as usize;
        let sz = u64::from(le_u32(bytes, off + 4));
        let in_use = u64::from(le_u32(bytes, off + 8));
        total = total.saturating_add(sz.saturating_mul(page));
        used = used.saturating_add(in_use.saturating_mul(page));
        if next == 0 {
            break;
        }
        let Some(next_off) = off.checked_add(next) else { break };
        off = next_off;
    }
    (total, used)
}

// ---------------------------------------------------------------- compile-time layout assertions

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<StoragePropertyQuery>() == 12);
    assert!(std::mem::offset_of!(StoragePropertyQuery, property_id) == 0);
    assert!(std::mem::offset_of!(StoragePropertyQuery, query_type) == 4);
    assert!(std::mem::offset_of!(StoragePropertyQuery, additional_parameters) == 8);

    assert!(std::mem::size_of::<StorageTemperatureInfo>() == 16);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, index) == 0);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, temperature) == 2);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, over_threshold) == 4);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, under_threshold) == 6);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, over_threshold_changeable) == 8);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, under_threshold_changeable) == 9);
    assert!(std::mem::offset_of!(StorageTemperatureInfo, event_generated) == 10);

    assert!(std::mem::size_of::<StorageTemperatureDataDescriptorHeader>() == 24);
    assert!(std::mem::size_of::<StorageTemperatureDataDescriptor>() == 40);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, critical_temperature) == 8);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, warning_temperature) == 10);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, info_count) == 12);
    assert!(std::mem::offset_of!(StorageTemperatureDataDescriptor, temperature_info) == 24);

    assert!(std::mem::size_of::<WlanInterfaceInfo>() == 532);
    assert!(std::mem::offset_of!(WlanInterfaceInfo, interface_guid) == 0);
    assert!(std::mem::offset_of!(WlanInterfaceInfo, description) == 16);
    assert!(std::mem::offset_of!(WlanInterfaceInfo, state) == 528);
    assert!(std::mem::size_of::<WlanInterfaceInfoList>() == 540);
    assert!(std::mem::offset_of!(WlanInterfaceInfoList, items) == 8);

    assert!(std::mem::size_of::<Dot11Ssid>() == 36);
    assert!(std::mem::size_of::<WlanAssociationAttributes>() == 68);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, dot11_bss_type) == 36);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, dot11_bssid) == 40);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, dot11_phy_type) == 48);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, wlan_signal_quality) == 56);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, rx_rate) == 60);
    assert!(std::mem::offset_of!(WlanAssociationAttributes, tx_rate) == 64);

    assert!(std::mem::size_of::<WlanConnectionAttributes>() == 604);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, is_state) == 0);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, wlan_connection_mode) == 4);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, profile_name) == 8);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, association) == 520);
    assert!(std::mem::offset_of!(WlanConnectionAttributes, security) == 588);

    assert!(std::mem::size_of::<SpDeviceInterfaceData>() == 32);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, cb_size) == 0);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, interface_class_guid) == 4);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, flags) == 20);
    assert!(std::mem::offset_of!(SpDeviceInterfaceData, reserved) == 24);
    assert!(std::mem::size_of::<SpDeviceInterfaceDetailDataW>() == 8);
    assert!(std::mem::offset_of!(SpDeviceInterfaceDetailDataW, cb_size) == 0);
    assert!(std::mem::offset_of!(SpDeviceInterfaceDetailDataW, device_path) == 4);

    assert!(std::mem::size_of::<BatteryQueryInformation>() == 12);
    assert!(std::mem::size_of::<BatteryInformation>() == 36);
    assert!(std::mem::offset_of!(BatteryInformation, designed_capacity) == 12);
    assert!(std::mem::offset_of!(BatteryInformation, full_charged_capacity) == 16);
    assert!(std::mem::offset_of!(BatteryInformation, cycle_count) == 32);
    assert!(std::mem::size_of::<BatteryWaitStatus>() == 20);
    assert!(std::mem::size_of::<BatteryStatus>() == 16);
    assert!(std::mem::offset_of!(BatteryStatus, power_state) == 0);
    assert!(std::mem::offset_of!(BatteryStatus, capacity) == 4);
    assert!(std::mem::offset_of!(BatteryStatus, voltage) == 8);
    assert!(std::mem::offset_of!(BatteryStatus, rate) == 12);
};

// ---------------------------------------------------------------- Windows runtime

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::sys::dlsym as sym;
    use crate::win::Handle;
    use crate::win::ffi::{
        BOOL, CreateFileW, DeviceIoControl, FILE_SHARE_READ, FILE_SHARE_WRITE, FreeLibrary, GENERIC_READ, GetLastError, GetSystemCpuSetInformation, HANDLE,
        HMODULE, INVALID_HANDLE_VALUE, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW, NtQuerySystemInformation, OPEN_EXISTING, STATUS_INFO_LENGTH_MISMATCH,
        SystemPerformanceInformation,
    };
    use std::ffi::c_void;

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
            let probe =
                unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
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
            let fns = unsafe {
                Some(WlanFns {
                    open_handle: sym(dll, c"WlanOpenHandle")?,
                    close_handle: sym(dll, c"WlanCloseHandle")?,
                    free_memory: sym(dll, c"WlanFreeMemory")?,
                    enum_interfaces: sym(dll, c"WlanEnumInterfaces")?,
                    query_interface: sym(dll, c"WlanQueryInterface")?,
                })
            };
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
            // SAFETY: list_ptr is non-null and holds dwNumberOfItems entries.
            let num = (unsafe { (*list_ptr).num_items } as usize).min(64);
            let items = unsafe { std::slice::from_raw_parts((*list_ptr).items.as_ptr(), num) };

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
            let fns = unsafe {
                Some(SetupApiFns {
                    get_class_devs: sym(dll, c"SetupDiGetClassDevsW")?,
                    enum_interfaces: sym(dll, c"SetupDiEnumDeviceInterfaces")?,
                    get_detail: sym(dll, c"SetupDiGetDeviceInterfaceDetailW")?,
                    destroy_list: sym(dll, c"SetupDiDestroyDeviceInfoList")?,
                })
            };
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
                power_mode_name(&g, false)
            } else {
                None
            }
        } else {
            None
        };
        (plan, mode)
    }
}

#[cfg(windows)]
pub(crate) use imp::{
    SataScanFilter, SataSmartResult, WinBatteryReader, WinWifi, query_acpi_thermal_zones, query_cpu_clusters, query_disk_bus_info, query_drive_temps,
    query_drive_temps_into, query_nvme_smart, query_power_policy, query_sata_smart, query_sys_perf_info, scan_sata_smart,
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
    fn aml_method(seg: &[u8; 4], terms: &[u8]) -> Vec<u8> {
        let mut m = vec![0x14, (1 + 4 + 1 + terms.len()) as u8];
        m.extend_from_slice(seg);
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
    const CONSTANT_TZ10: &[u8] = include_bytes!("../../tests/fixtures/gigabyte-am4-tz10.aml");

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
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B])), Some(3000));
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x0A, 0x64])), Some(100));
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x0C, 0xB8, 0x0B, 0, 0])), Some(3000));
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x0E, 0xB8, 0x0B, 0, 0, 0, 0, 0, 0])), Some(3000));
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x00])), Some(0));
        // The constant itself may contain the ReturnOp byte.
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x0B, 0xA4, 0x0B])), Some(0x0BA4));
        // Sensor reads: Return (Local0), Return (\_SB.TMPV), Return (Add (…)).
        assert_eq!(one(&aml_method(b"_TMP", &[0x70, 0x0B, 0xB8, 0x0B, 0x60, 0xA4, 0x60])), None);
        assert_eq!(one(&aml_method(b"_TMP", &[&[0xA4, 0x5C, 0x2E][..], b"_SB_TMPV"].concat())), None);
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x72, 0x60, 0x0B, 0xAC, 0x0A, 0x00])), None);
        // A sensor read with a constant fallback: If (ECOK) { Return (Local0) } Return (0x0BB8).
        assert_eq!(one(&aml_method(b"_TMP", &[0xA0, 0x04, 0x45, 0xA4, 0x60, 0xA4, 0x0B, 0xB8, 0x0B])), None);
        // Defined twice, not defined, or a trailing term after the Return.
        let twice = [aml_method(b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]), aml_method(b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B])].concat();
        assert_eq!(one(&twice), None);
        assert_eq!(one(&aml_method(b"_PSV", &[0xA4, 0x0B, 0xB8, 0x0B])), None);
        assert_eq!(one(&aml_method(b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B, 0x5B, 0x22, 0x0A, 0x0A])), None);
        // A method whose PkgLength runs past the zone.
        let mut long = aml_method(b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]);
        long[1] += 8;
        assert_eq!(one(&long), None);
        // A reference to _TMP elsewhere in the zone is not a definition.
        let referenced =
            [aml_method(b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]), aml_method(b"_CRT", &[&[0xA4, 0x72][..], b"_TMP", &[0x0A, 0x64, 0x00]].concat())].concat();
        assert_eq!(one(&referenced), Some(3000));
    }

    #[test]
    fn constant_tmp_zones_must_agree_across_tables() {
        let constant = ssdt(&[thermal_zone(b"TZ00", &aml_method(b"_TMP", &[0xA4, 0x0B, 0xB8, 0x0B]))]);
        let other = ssdt(&[thermal_zone(b"TZ00", &aml_method(b"_TMP", &[0xA4, 0x0B, 0x00, 0x0C]))]);
        let sensor = ssdt(&[thermal_zone(b"\\\x2E_SB_TZ00", &aml_method(b"_TMP", &[0xA4, 0x60]))]);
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

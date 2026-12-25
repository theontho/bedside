use super::*;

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
pub(super) fn slow_val(v: f64) -> f64 {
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

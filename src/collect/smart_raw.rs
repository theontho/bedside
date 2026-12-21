//! Shared NVMe/SATA SMART binary log parsers, helper wire formatting, and
//! Linux ioctl readers (compiled by both `bedside` and `bedside-smart`).
#![allow(dead_code)]

use std::fmt::Write as _;

/// Parsed SMART health metrics for a single physical drive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmartHealth {
    /// Device label (`nvme0`, `disk0`, `sda`, ...).
    pub dev: String,
    /// `true` when SMART health passed with zero critical warning.
    pub healthy: bool,
    /// NVMe critical warning byte (0 on SATA unless failing).
    pub critical_warning: u8,
    /// Composite temperature in °C, when reported.
    pub temp_c: Option<i32>,
    /// Percentage of rated endurance used (0..=100+ on NVMe; 0..=100 on SATA).
    pub wear_pct: Option<u8>,
    /// Available spare capacity percentage (0..=100).
    pub avail_spare: Option<u8>,
    /// Cumulative power-on hours.
    pub power_on_hours: Option<u64>,
    /// Cumulative media/data-integrity errors (NVMe) or reallocated/pending/offline sectors (SATA).
    pub media_errors: Option<u64>,
}

/// Decode a 512-byte NVMe SMART / Health Information Log (Log Page `0x02`).
pub fn parse_nvme_smart_log(dev: &str, buf: &[u8; 512]) -> SmartHealth {
    let critical_warning = buf[0];
    let temp_k = u16::from_le_bytes([buf[1], buf[2]]);
    let temp_c = (temp_k > 0).then(|| i32::from(temp_k) - 273).filter(|&t| (-40..=150).contains(&t));
    let avail_spare = Some(buf[3].min(100));
    let wear_pct = Some(buf[5]);
    let u128_at = |off: usize| -> u64 {
        let v = u128::from_le_bytes(buf[off..off + 16].try_into().unwrap_or([0; 16]));
        v.min(u64::MAX as u128) as u64
    };
    let power_on_hours = Some(u128_at(128));
    let media_errors = Some(u128_at(160));
    SmartHealth { dev: dev.to_string(), healthy: critical_warning == 0, critical_warning, temp_c, wear_pct, avail_spare, power_on_hours, media_errors }
}

/// Decode a 512-byte ATA SMART READ DATA (`0xB0`/`0xD0`) page plus the drive's
/// SMART RETURN STATUS result (`smart_ok`).
pub fn parse_ata_smart_data(dev: &str, smart_ok: bool, page: &[u8; 512]) -> SmartHealth {
    let mut temp_c = None;
    let mut wear_pct = None;
    let mut power_on_hours = None;
    let mut err_sum: u64 = 0;
    let mut has_err_attr = false;
    // 30 vendor-attribute entries starting at byte 2, 12 bytes each.
    for i in 0..30 {
        let off = 2 + i * 12;
        let id = page[off];
        if id == 0 {
            continue;
        }
        let current = page[off + 3];
        let mut raw = [0u8; 8];
        raw[..6].copy_from_slice(&page[off + 5..off + 11]);
        let raw_u48 = u64::from_le_bytes(raw);
        match id {
            // Reallocated Sectors Count / Current Pending Sector / Offline Uncorrectable
            5 | 197 | 198 => {
                has_err_attr = true;
                err_sum = err_sum.saturating_add(raw_u48 & 0xFFFF_FFFF);
            }
            // Power-On Hours (low 32 bits; upper bits can hold vendor flags/minutes)
            9 => {
                power_on_hours = Some(raw_u48 & 0xFFFF_FFFF);
            }
            // Airflow Temperature / Drive Temperature (low byte is °C)
            190 | 194 => {
                let t = i32::from(page[off + 5] as i8);
                if (-40..=150).contains(&t) && (temp_c.is_none() || id == 194) {
                    temp_c = Some(t);
                }
            }
            // SSD Life Left / Media Wearout Indicator: normalized `current` counts down from 100 -> 0
            231 | 233 => {
                if (1..=100).contains(&current) {
                    wear_pct = Some(100u8.saturating_sub(current));
                }
            }
            // Wear Leveling Count fallback when 231/233 absent
            177 if wear_pct.is_none() && (1..=100).contains(&current) => {
                wear_pct = Some(100u8.saturating_sub(current));
            }
            _ => {}
        }
    }
    SmartHealth {
        dev: dev.to_string(),
        healthy: smart_ok,
        critical_warning: u8::from(!smart_ok),
        temp_c,
        wear_pct,
        avail_spare: None,
        power_on_hours,
        media_errors: has_err_attr.then_some(err_sum),
    }
}

/// Format a single `v1` response line for `bedside-smart` (`v1 -` when empty).
/// Each token is `dev:health:crit_hex:wear:spare:hours:errors`.
pub fn format_smart_helper_line(items: &[SmartHealth], out: &mut String) {
    out.clear();
    out.push_str("v1");
    if items.is_empty() {
        out.push_str(" -");
        return;
    }
    let opt = |out: &mut String, v: Option<u64>| match v {
        Some(n) => {
            let _ = write!(out, ":{n}");
        }
        None => out.push_str(":-"),
    };
    for s in items {
        let ok = u8::from(s.healthy);
        let _ = write!(out, " {}:{ok}:{:02x}", s.dev, s.critical_warning);
        opt(out, s.wear_pct.map(u64::from));
        opt(out, s.avail_spare.map(u64::from));
        opt(out, s.power_on_hours);
        opt(out, s.media_errors);
    }
}

/// Parse one `v1` response line produced by [`format_smart_helper_line`].
pub fn parse_smart_helper_line(line: &str) -> Option<Vec<SmartHealth>> {
    let mut parts = line.split_ascii_whitespace();
    if parts.next()? != "v1" {
        return None;
    }
    let mut out = Vec::new();
    for tok in parts {
        if tok == "-" {
            continue;
        }
        let mut f = tok.split(':');
        let dev = f.next()?;
        if dev.is_empty() || dev.len() > 32 || !dev.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) {
            continue;
        }
        let healthy = f.next()? == "1";
        let critical_warning = u8::from_str_radix(f.next()?, 16).ok()?;
        let opt_u64 = |s: Option<&str>| -> Option<Option<u64>> {
            let s = s?;
            if s == "-" { Some(None) } else { s.parse::<u64>().ok().map(Some) }
        };
        let wear_pct = opt_u64(f.next())?.map(|v| v.min(255) as u8);
        let avail_spare = opt_u64(f.next())?.map(|v| v.min(100) as u8);
        let power_on_hours = opt_u64(f.next())?;
        let media_errors = opt_u64(f.next())?;
        if f.next().is_some() {
            continue;
        }
        out.push(SmartHealth { dev: dev.to_string(), healthy, critical_warning, temp_c: None, wear_pct, avail_spare, power_on_hours, media_errors });
    }
    Some(out)
}

/// Parse SAT ATA Status Return descriptor (0x09) from SCSI sense data to decide
/// whether `SMART RETURN STATUS` (`0xB0`/`0xDA`) passed (`0x4F`/`0xC2`) or
/// exceeded threshold (`0xF4`/`0x2C`). Returns `None` if no ATA descriptor.
pub fn parse_ata_return_status_sense(sense: &[u8]) -> Option<bool> {
    if sense.len() < 8 || !matches!(sense[0] & 0x7F, 0x72 | 0x73) {
        return None;
    }
    let add_len = sense[7] as usize;
    let end = (8 + add_len).min(sense.len());
    let mut i = 8;
    while i + 2 <= end {
        let desc_len = sense[i + 1] as usize + 2;
        if i + desc_len > end {
            break;
        }
        if sense[i] == 0x09 && desc_len >= 14 {
            let lba_mid = sense[i + 9];
            let lba_high = sense[i + 11];
            return match (lba_mid, lba_high) {
                (0x4F, 0xC2) => Some(true),
                (0xF4, 0x2C) => Some(false),
                _ => None,
            };
        }
        if desc_len < 2 {
            break;
        }
        i += desc_len;
    }
    None
}

// ---------------------------------------------------------------- Linux ioctl

#[cfg(target_os = "linux")]
pub mod linux_ioctl {
    use super::{SmartHealth, parse_ata_return_status_sense, parse_ata_smart_data, parse_nvme_smart_log};
    use std::ffi::{CString, c_int, c_uint, c_void};
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::path::Path;

    const NVME_IOCTL_ADMIN_CMD: libc::Ioctl = 0xC048_4E41u32 as libc::Ioctl;
    const SG_IO: libc::Ioctl = 0x2285;
    const SG_DXFER_NONE: c_int = -1;
    const SG_DXFER_FROM_DEV: c_int = -3;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct NvmePassthruCmd {
        opcode: u8,
        flags: u8,
        rsvd1: u16,
        nsid: u32,
        cdw2: u32,
        cdw3: u32,
        metadata: u64,
        addr: u64,
        metadata_len: u32,
        data_len: u32,
        cdw10: u32,
        cdw11: u32,
        cdw12: u32,
        cdw13: u32,
        cdw14: u32,
        cdw15: u32,
        timeout_ms: u32,
        result: u32,
    }

    const _: () = assert!(std::mem::size_of::<NvmePassthruCmd>() == 72);

    #[repr(C)]
    struct SgIoHdr {
        interface_id: c_int,
        dxfer_direction: c_int,
        cmd_len: u8,
        mx_sb_len: u8,
        iovec_count: u16,
        dxfer_len: c_uint,
        dxferp: *mut c_void,
        cmdp: *const u8,
        sbp: *mut u8,
        timeout: c_uint,
        flags: c_uint,
        pack_id: c_int,
        usr_ptr: *mut c_void,
        status: u8,
        masked_status: u8,
        msg_status: u8,
        sb_len_wr: u8,
        host_status: u16,
        driver_status: u16,
        resid: c_int,
        duration: c_uint,
        info: c_uint,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<SgIoHdr>() == 88);

    /// Read NVMe Log Page `0x02` (SMART / Health) from an open `/dev/nvmeN` fd.
    pub fn read_nvme_smart_file(dev: &str, f: &File) -> Option<SmartHealth> {
        read_nvme_smart_with_perm(dev, f).0
    }

    fn is_perm_denied(err: &std::io::Error) -> bool {
        err.kind() == std::io::ErrorKind::PermissionDenied
    }

    fn read_nvme_smart_with_perm(dev: &str, f: &File) -> (Option<SmartHealth>, bool) {
        let mut buf = [0u8; 512];
        let mut cmd = NvmePassthruCmd {
            opcode: 0x02,
            nsid: 0xFFFF_FFFF,
            addr: buf.as_mut_ptr() as u64,
            data_len: 512,
            // LID = 0x02, NUMDL = 127 (128 dwords = 512 bytes)
            cdw10: 0x02 | (127 << 16),
            timeout_ms: 5000,
            ..Default::default()
        };
        // SAFETY: `cmd` matches kernel `nvme_passthru_cmd` and `buf` is 512 bytes.
        let rc = unsafe { libc::ioctl(f.as_raw_fd(), NVME_IOCTL_ADMIN_CMD, &mut cmd) };
        if rc != 0 {
            return (None, is_perm_denied(&std::io::Error::last_os_error()));
        }
        (Some(parse_nvme_smart_log(dev, &buf)), false)
    }

    /// Read SATA SMART data + health status from an open `/dev/sdX` fd via `SG_IO`.
    pub fn read_sata_smart_file(dev: &str, f: &File) -> Option<SmartHealth> {
        read_sata_smart_with_perm(dev, f).0
    }

    fn read_sata_smart_with_perm(dev: &str, f: &File) -> (Option<SmartHealth>, bool) {
        let mut page = [0u8; 512];
        let cdb_read: [u8; 16] = [0x85, 4 << 1, 0x0E, 0, 0xD0, 0, 1, 0, 0, 0, 0x4F, 0, 0xC2, 0, 0xB0, 0];
        let mut sense = [0u8; 64];
        let mut hdr = SgIoHdr {
            interface_id: i32::from(b'S'),
            dxfer_direction: SG_DXFER_FROM_DEV,
            cmd_len: 16,
            mx_sb_len: sense.len() as u8,
            iovec_count: 0,
            dxfer_len: 512,
            dxferp: page.as_mut_ptr().cast(),
            cmdp: cdb_read.as_ptr(),
            sbp: sense.as_mut_ptr(),
            timeout: 5000,
            flags: 0,
            pack_id: 0,
            usr_ptr: std::ptr::null_mut(),
            status: 0,
            masked_status: 0,
            msg_status: 0,
            sb_len_wr: 0,
            host_status: 0,
            driver_status: 0,
            resid: 0,
            duration: 0,
            info: 0,
        };
        // SAFETY: `hdr` points to valid stack buffers (`page`, `cdb_read`, `sense`).
        let rc = unsafe { libc::ioctl(f.as_raw_fd(), SG_IO, &mut hdr) };
        if rc != 0 {
            return (None, is_perm_denied(&std::io::Error::last_os_error()));
        }
        if hdr.host_status != 0 || hdr.status != 0 || hdr.driver_status != 0 {
            return (None, false);
        }
        if !page[2..362].iter().any(|&b| b != 0) {
            return (None, false);
        }
        // Check SMART RETURN STATUS (`0xB0`/`0xDA`) for overall pass/fail.
        let cdb_status: [u8; 16] = [0x85, 3 << 1, 0x20, 0, 0xDA, 0, 0, 0, 0, 0, 0x4F, 0, 0xC2, 0, 0xB0, 0];
        let mut sense2 = [0u8; 64];
        let mut hdr2 = SgIoHdr {
            interface_id: i32::from(b'S'),
            dxfer_direction: SG_DXFER_NONE,
            cmd_len: 16,
            mx_sb_len: sense2.len() as u8,
            iovec_count: 0,
            dxfer_len: 0,
            dxferp: std::ptr::null_mut(),
            cmdp: cdb_status.as_ptr(),
            sbp: sense2.as_mut_ptr(),
            timeout: 5000,
            flags: 0,
            pack_id: 0,
            usr_ptr: std::ptr::null_mut(),
            status: 0,
            masked_status: 0,
            msg_status: 0,
            sb_len_wr: 0,
            host_status: 0,
            driver_status: 0,
            resid: 0,
            duration: 0,
            info: 0,
        };
        // SAFETY: `hdr2` points to valid stack buffers (`cdb_status`, `sense2`).
        let rc2 = unsafe { libc::ioctl(f.as_raw_fd(), SG_IO, &mut hdr2) };
        if rc2 != 0 {
            return (None, is_perm_denied(&std::io::Error::last_os_error()));
        }
        let n = (hdr2.sb_len_wr as usize).min(sense2.len());
        let Some(smart_ok) = parse_ata_return_status_sense(&sense2[..n]) else {
            return (None, false);
        };
        (Some(parse_ata_smart_data(dev, smart_ok, &page)), false)
    }

    pub fn is_nvme_ctrl_name(name: &str) -> bool {
        let Some(rest) = name.strip_prefix("nvme") else { return false };
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
    }

    pub fn is_sd_dev_name(name: &str) -> bool {
        let Some(rest) = name.strip_prefix("sd") else { return false };
        (1..=3).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_lowercase())
    }

    /// Discover NVMe controllers and non-removable SATA (`sd*`) drives, reading
    /// SMART directly when permissions allow. Returns `(results, permission_denied)`.
    pub fn scan_smart(include_rotational: bool) -> (Vec<SmartHealth>, bool) {
        let mut out = Vec::new();
        let mut denied = false;
        if let Ok(rd) = std::fs::read_dir("/sys/class/nvme") {
            let mut devs: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| is_nvme_ctrl_name(n)).collect();
            devs.sort();
            for dev in devs.into_iter().take(32) {
                let path = format!("/dev/{dev}");
                match OpenOptions::new().read(true).open(&path) {
                    Ok(f) => {
                        let (s, d) = read_nvme_smart_with_perm(&dev, &f);
                        denied |= d;
                        if let Some(s) = s {
                            out.push(s);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => denied = true,
                    Err(_) => {}
                }
            }
        }
        if let Ok(rd) = std::fs::read_dir("/sys/block") {
            let mut devs: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| is_sd_dev_name(n)).collect();
            devs.sort();
            for dev in devs.into_iter().take(32) {
                let base = Path::new("/sys/block").join(&dev);
                if std::fs::read_to_string(base.join("removable")).ok().is_some_and(|s| s.trim() == "1") {
                    continue;
                }
                if !include_rotational && std::fs::read_to_string(base.join("queue/rotational")).ok().is_some_and(|s| s.trim() == "1") {
                    continue;
                }
                let path = format!("/dev/{dev}");
                // O_RDONLY | O_NONBLOCK avoids blocking on spinning media open.
                let Ok(cpath) = CString::new(path) else { continue };
                // SAFETY: cpath is a valid NUL-terminated path.
                let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
                if fd < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::PermissionDenied {
                        denied = true;
                    }
                    continue;
                }
                // SAFETY: fd is a valid owned file descriptor.
                let f = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(fd) };
                let (s, d) = read_sata_smart_with_perm(&dev, &f);
                denied |= d;
                if let Some(s) = s {
                    out.push(s);
                }
                if out.len() >= 32 {
                    break;
                }
            }
        }
        (out, denied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvme_smart_log_decodes_fields() {
        let mut buf = [0u8; 512];
        buf[0] = 0x02; // critical warning: temperature
        buf[1..3].copy_from_slice(&310u16.to_le_bytes()); // 310 K = 37 C
        buf[3] = 98; // available spare 98%
        buf[5] = 8; // percentage used 8%
        buf[128..136].copy_from_slice(&6761u64.to_le_bytes()); // power-on hours
        buf[160..168].copy_from_slice(&3u64.to_le_bytes()); // media errors
        let s = parse_nvme_smart_log("nvme0", &buf);
        assert_eq!(
            s,
            SmartHealth {
                dev: "nvme0".into(),
                healthy: false,
                critical_warning: 0x02,
                temp_c: Some(37),
                wear_pct: Some(8),
                avail_spare: Some(98),
                power_on_hours: Some(6761),
                media_errors: Some(3),
            }
        );
    }

    #[test]
    fn ata_smart_data_and_sense_decode() {
        let mut page = [0u8; 512];
        let mut put = |slot: usize, id: u8, cur: u8, raw: u64| {
            let off = 2 + slot * 12;
            page[off] = id;
            page[off + 3] = cur;
            page[off + 5..off + 11].copy_from_slice(&raw.to_le_bytes()[..6]);
        };
        put(0, 5, 100, 2); // reallocated = 2
        put(1, 9, 99, 12345); // power-on hours = 12345
        put(2, 194, 66, 34); // temp = 34 C
        put(3, 197, 100, 1); // pending = 1
        put(4, 231, 92, 0); // SSD life left 92 -> 8% wear
        let s = parse_ata_smart_data("sda", true, &page);
        assert_eq!(
            s,
            SmartHealth {
                dev: "sda".into(),
                healthy: true,
                critical_warning: 0,
                temp_c: Some(34),
                wear_pct: Some(8),
                avail_spare: None,
                power_on_hours: Some(12345),
                media_errors: Some(3),
            }
        );

        // Descriptor format sense: LBA mid 0x4F, LBA high 0xC2 => healthy
        let mut sense = [0u8; 22];
        sense[0] = 0x72;
        sense[7] = 14;
        sense[8] = 0x09;
        sense[9] = 0x0C;
        sense[17] = 0x4F;
        sense[19] = 0xC2;
        assert_eq!(parse_ata_return_status_sense(&sense), Some(true));
        sense[17] = 0xF4;
        sense[19] = 0x2C;
        assert_eq!(parse_ata_return_status_sense(&sense), Some(false));
        assert_eq!(parse_ata_return_status_sense(&[]), None);
        sense[8] = 0xFF;
        assert_eq!(parse_ata_return_status_sense(&sense), None);
    }

    #[test]
    fn helper_line_round_trips() {
        let items = vec![
            SmartHealth {
                dev: "nvme0".into(),
                healthy: true,
                critical_warning: 0,
                temp_c: None,
                wear_pct: Some(8),
                avail_spare: Some(100),
                power_on_hours: Some(6761),
                media_errors: Some(0),
            },
            SmartHealth {
                dev: "sda".into(),
                healthy: false,
                critical_warning: 1,
                temp_c: None,
                wear_pct: None,
                avail_spare: None,
                power_on_hours: Some(25000),
                media_errors: Some(12),
            },
        ];
        let mut line = String::new();
        format_smart_helper_line(&items, &mut line);
        assert_eq!(line, "v1 nvme0:1:00:8:100:6761:0 sda:0:01:-:-:25000:12");
        assert_eq!(parse_smart_helper_line(&line), Some(items));

        format_smart_helper_line(&[], &mut line);
        assert_eq!(line, "v1 -");
        assert_eq!(parse_smart_helper_line(&line), Some(Vec::new()));
    }
}

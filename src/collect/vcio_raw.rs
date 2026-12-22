//! Low-level Raspberry Pi VideoCore mailbox (`/dev/vcio`) telemetry primitives
//! shared by the Linux collector and the optional `bedside-vcio` helper binary.
//!
//! Uses `IOCTL_MBOX_PROPERTY` (`_IOWR(100, 0, char *)`) with tag `0x00030080`
//! (`RPI_FIRMWARE_GET_GENCMD_RESULT`) to query fixed read-only telemetry
//! (`measure_volts core`, `measure_temp pmic`) without spawning `vcgencmd`.
//! Prefer `GENCMD` over raw `GET_VOLTAGE` (`0x00030003`), whose response units
//! have varied across firmware generations.

#![allow(dead_code)]

/// Live readings from the Raspberry Pi VideoCore firmware.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcioReading {
    /// SoC core rail voltage (`measure_volts core`) in millivolts.
    pub core_mv: Option<u32>,
    /// PMIC die temperature (`measure_temp pmic`) in millidegrees Celsius.
    pub pmic_mc: Option<i32>,
}

impl VcioReading {
    pub fn any(self) -> bool {
        self.core_mv.is_some() || self.pmic_mc.is_some()
    }

    pub fn core_volts(self) -> Option<f64> {
        self.core_mv.map(|mv| f64::from(mv) / 1000.0)
    }

    pub fn pmic_celsius(self) -> Option<f64> {
        self.pmic_mc.map(|mc| f64::from(mc) / 1000.0)
    }
}

/// Parse `vcgencmd measure_volts core` output such as `"volt=0.8500V\n"` into
/// millivolts (`850`), rejecting implausible readings outside `0.50..=1.60 V`.
pub fn parse_vc_volts_mv(raw: &str) -> Option<u32> {
    let s = raw.trim();
    let num = s.strip_prefix("volt=")?.strip_suffix('V')?.trim();
    let v: f64 = num.parse().ok()?;
    if !v.is_finite() || !(0.50..=1.60).contains(&v) {
        return None;
    }
    Some((v * 1000.0).round() as u32)
}

/// Parse `vcgencmd measure_temp pmic` output such as `"temp=42.8'C\n"` into
/// millidegrees Celsius (`42800`), rejecting readings outside `-20..=150 °C`.
pub fn parse_vc_temp_mc(raw: &str) -> Option<i32> {
    let s = raw.trim();
    let body = s.strip_prefix("temp=")?;
    let num = body.strip_suffix("'C").or_else(|| body.strip_suffix("°C")).or_else(|| body.strip_suffix('C'))?.trim();
    let c: f64 = num.parse().ok()?;
    if !c.is_finite() || !(-20.0..=150.0).contains(&c) {
        return None;
    }
    Some((c * 1000.0).round() as i32)
}

/// Format one `bedside-vcio` v1 reply line:
/// `v1 <core_mv|-> <pmic_mc|->\n`.
pub fn format_helper_line(r: VcioReading, out: &mut Vec<u8>) {
    use std::io::Write as _;
    out.clear();
    let _ = write!(out, "v1 ");
    match r.core_mv {
        Some(mv) => {
            let _ = write!(out, "{mv} ");
        }
        None => out.extend_from_slice(b"- "),
    }
    match r.pmic_mc {
        Some(mc) => {
            let _ = writeln!(out, "{mc}");
        }
        None => out.extend_from_slice(b"-\n"),
    }
}

/// Parse one `bedside-vcio` v1 reply line (`v1 <core_mv|-> <pmic_mc|->`).
pub fn parse_helper_line(line: &str) -> Option<VcioReading> {
    let mut f = line.split_ascii_whitespace();
    if f.next()? != "v1" {
        return None;
    }
    let a = f.next()?;
    let b = f.next()?;
    if f.next().is_some() {
        return None;
    }
    let core_mv = if a == "-" {
        None
    } else {
        let mv: u32 = a.parse().ok()?;
        Some((500..=1600).contains(&mv).then_some(mv)?)
    };
    let pmic_mc = if b == "-" {
        None
    } else {
        let mc: i32 = b.parse().ok()?;
        Some((-20_000..=150_000).contains(&mc).then_some(mc)?)
    };
    Some(VcioReading { core_mv, pmic_mc })
}

#[cfg(target_os = "linux")]
pub mod linux_ioctl {
    use super::{VcioReading, parse_vc_temp_mc, parse_vc_volts_mv};
    use std::os::fd::RawFd;

    /// `IOCTL_MBOX_PROPERTY` = `_IOWR(100, 0, char *)` (depends on pointer size:
    /// `0xC0086400` on 64-bit, `0xC0046400` on 32-bit ARM).
    const IOCTL_MBOX_PROPERTY: libc::Ioctl = ((3u32 << 30) | ((std::mem::size_of::<*mut libc::c_char>() as u32) << 16) | (100u32 << 8)) as libc::Ioctl;
    const TAG_GET_GENCMD_RESULT: u32 = 0x0003_0080;
    const MBOX_SUCCESS: u32 = 0x8000_0000;
    /// Payload buffer size in bytes (matching upstream `vcgencmd.c`).
    const MAX_STRING: usize = 1024;
    const BUF_WORDS: usize = 6 + (MAX_STRING / 4) + 1;

    /// Open `/dev/vcio` read-only with `O_CLOEXEC`.
    pub fn open_vcio() -> Result<RawFd, i32> {
        // SAFETY: constant NUL-terminated path.
        let fd = unsafe { libc::open(c"/dev/vcio".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 { Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)) } else { Ok(fd) }
    }

    /// Execute one read-only `GENCMD` string over an open `/dev/vcio` fd and
    /// copy the NUL-terminated response into `out`, returning its UTF-8 slice.
    pub fn gencmd<'a>(fd: RawFd, cmd: &[u8], out: &'a mut [u8; MAX_STRING]) -> Option<&'a str> {
        if fd < 0 || cmd.is_empty() || cmd.len() >= MAX_STRING - 4 {
            return None;
        }
        // Mailbox property buffers require 16-byte alignment on VideoCore.
        #[repr(align(16))]
        struct Aligned([u32; BUF_WORDS]);
        let mut msg = Aligned([0u32; BUF_WORDS]);
        msg.0[0] = (BUF_WORDS * 4) as u32;
        msg.0[1] = 0; // request
        msg.0[2] = TAG_GET_GENCMD_RESULT;
        msg.0[3] = MAX_STRING as u32;
        msg.0[4] = 0; // request/response length
        msg.0[5] = 0; // command status (0 on success)
        // SAFETY: msg.0[6..6 + MAX_STRING/4] is MAX_STRING contiguous bytes.
        unsafe {
            let dst = msg.0.as_mut_ptr().add(6).cast::<u8>();
            std::ptr::copy_nonoverlapping(cmd.as_ptr(), dst, cmd.len());
            *dst.add(cmd.len()) = 0;
        }
        msg.0[BUF_WORDS - 1] = 0; // end tag

        // SAFETY: `msg.0` is 16-byte aligned and sized per `msg.0[0]`.
        let rc = unsafe { libc::ioctl(fd, IOCTL_MBOX_PROPERTY, msg.0.as_mut_ptr()) };
        if rc < 0 || msg.0[1] != MBOX_SUCCESS || msg.0[5] != 0 {
            return None;
        }
        // SAFETY: payload starts at word 6 and spans MAX_STRING bytes.
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(msg.0.as_ptr().add(6).cast::<u8>(), MAX_STRING) };
        let nul = bytes.iter().position(|&b| b == 0).unwrap_or(MAX_STRING);
        out[..nul].copy_from_slice(&bytes[..nul]);
        std::str::from_utf8(&out[..nul]).ok()
    }

    /// Query core rail voltage and PMIC die temperature from `/dev/vcio`.
    pub fn read_vcio(fd: RawFd) -> VcioReading {
        let mut buf = [0u8; MAX_STRING];
        let core_mv = gencmd(fd, b"measure_volts core", &mut buf).and_then(parse_vc_volts_mv);
        let pmic_mc = gencmd(fd, b"measure_temp pmic", &mut buf).and_then(parse_vc_temp_mc);
        VcioReading { core_mv, pmic_mc }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vcgencmd_voltage_and_pmic_temp() {
        assert_eq!(parse_vc_volts_mv("volt=0.8500V\n"), Some(850));
        assert_eq!(parse_vc_volts_mv("volt=1.2000V"), Some(1200));
        assert_eq!(parse_vc_volts_mv("volt=0.1000V"), None);
        assert_eq!(parse_vc_volts_mv("volt=2.5000V"), None);
        assert_eq!(parse_vc_volts_mv("error=1"), None);

        assert_eq!(parse_vc_temp_mc("temp=42.8'C\n"), Some(42800));
        assert_eq!(parse_vc_temp_mc("temp=35.0°C"), Some(35000));
        assert_eq!(parse_vc_temp_mc("temp=-5.5'C"), Some(-5500));
        assert_eq!(parse_vc_temp_mc("temp=250.0'C"), None);
        assert_eq!(parse_vc_temp_mc("not supported"), None);
    }

    #[test]
    fn formats_and_parses_helper_lines() {
        let mut out = Vec::new();
        let r = VcioReading { core_mv: Some(850), pmic_mc: Some(41200) };
        format_helper_line(r, &mut out);
        assert_eq!(out, b"v1 850 41200\n");
        assert_eq!(parse_helper_line("v1 850 41200"), Some(r));

        let partial = VcioReading { core_mv: Some(1200), pmic_mc: None };
        format_helper_line(partial, &mut out);
        assert_eq!(out, b"v1 1200 -\n");
        assert_eq!(parse_helper_line("v1 1200 -"), Some(partial));

        let empty = VcioReading::default();
        format_helper_line(empty, &mut out);
        assert_eq!(out, b"v1 - -\n");
        assert_eq!(parse_helper_line("v1 - -"), Some(empty));

        assert_eq!(parse_helper_line("v2 850 41200"), None);
        assert_eq!(parse_helper_line("v1 850"), None);
        assert_eq!(parse_helper_line("v1 9999 41200"), None);
        assert_eq!(parse_helper_line("v1 850 999999"), None);
    }
}

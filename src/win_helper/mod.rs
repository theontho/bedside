//! Optional Windows privileged read-only PerfLib V2 helper
//! (`bedside win-helper`), designed to run as an opt-in `LocalSystem` Windows
//! Service (`bedside-helper`) alongside the unprivileged `bedside` user daemon
//! or standalone TUI (same narrow pattern as macOS's `bedside macos-helper`
//! and Linux's `bedside-rapl`).
//!
//! Windows denies `PerfLib V2` (`PerfAddCounters` -> `ERROR_ACCESS_DENIED`)
//! to non-interactive standard logons (such as the default per-user S4U
//! Scheduled Task, SSH, or Rex sessions) unless the account is in
//! `Performance Monitor Users` or elevated. When `bedside-helper` is running,
//! it listens on `\\.\pipe\bedside-win-helper` (`PIPE_REJECT_REMOTE_CLIENTS`,
//! local `Authenticated Users` read/write) and serves narrow
//! read-only queries:
//! - `V\n` -> version check (`[0, HELPER_VERSION]`)
//! - `C\n`, `H\n` -> optional CPU power capabilities and cached snapshot
//! - `R\n` -> raw PerfLib V2 `RATES` buffer (Energy Meter + Actual Frequency)
//! - `Z\n` -> raw PerfLib V2 `ZONES` buffer (ACPI Thermal Zones)
//! - `S\n` -> active Windows service PID map (`pid\tsvc:Name1,Name2\n`) for
//!   `svchost.exe` attribution in non-interactive S4U sessions
//! - `d\n`, `D\n` -> cached read-only SATA SMART health & temperatures for fixed
//!   ATA/SATA drives (`d\n`: SSDs only, 60 s cache; `D\n`: also rotational
//!   HDDs, 30 min cache)
//!
//! Returning the raw PerfLib V2 buffer keeps the helper stateless across
//! multiple concurrent clients (daemon, standalone TUI, `bench-sample`): each
//! client maintains its own delta baselines via [`crate::collect::winperf`].
//! The client verifies the pipe is owned by `SYSTEM` or `Administrators`
//! before sending anything, and falls back silently when the helper is absent.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::collect::smart_raw::SmartHealth;
#[cfg(any(windows, test))]
use crate::collect::winperf::Counter;
use std::io;

#[cfg(all(windows, target_arch = "x86_64"))]
mod pawnio;
pub(crate) mod power;
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) use pawnio::check_install;

pub const DEFAULT_PIPE: &str = r"\\.\pipe\bedside-win-helper";
pub const HELPER_VERSION: u8 = 3;
pub const MAX_RESP: usize = 1024 * 1024;
pub const MAX_SMART_RESP: usize = 64 * 1024;
const MAX_SMART_DRIVES: usize = 64;
const MAX_ORDER: usize = 8;

/// Resolve the helper pipe path (`BEDSIDE_WIN_HELPER_PIPE` or [`DEFAULT_PIPE`]).
pub fn pipe_path() -> String {
    crate::sys::getenv("BEDSIDE_WIN_HELPER_PIPE").filter(|s| !s.is_empty()).unwrap_or_else(|| DEFAULT_PIPE.to_string())
}

#[cfg(any(windows, test))]
pub fn counter_to_u8(c: Counter) -> u8 {
    match c {
        Counter::Temperature => 0,
        Counter::Energy => 1,
        Counter::Time => 2,
        Counter::Frequency => 3,
        Counter::Base => 4,
        Counter::PassiveLimit => 5,
        Counter::ThrottleReason => 6,
        Counter::PowerMeter => 7,
    }
}

#[cfg(any(windows, test))]
pub fn u8_to_counter(b: u8) -> Option<Counter> {
    match b {
        0 => Some(Counter::Temperature),
        1 => Some(Counter::Energy),
        2 => Some(Counter::Time),
        3 => Some(Counter::Frequency),
        4 => Some(Counter::Base),
        5 => Some(Counter::PassiveLimit),
        6 => Some(Counter::ThrottleReason),
        7 => Some(Counter::PowerMeter),
        _ => None,
    }
}

/// Encode a `V` (version) reply: `[0, HELPER_VERSION]`.
#[cfg(any(windows, test))]
pub fn encode_version() -> [u8; 2] {
    [0, HELPER_VERSION]
}

/// True when `buf` is a matching version reply.
#[cfg(any(windows, test))]
pub fn decode_version(buf: [u8; 2]) -> bool {
    buf[0] == 0 && buf[1] == HELPER_VERSION
}

/// Encode an `R` or `Z` reply into `out`:
/// `status (u8)`, `order_len (u8)`, `order[order_len]`, `data_len (u32 LE)`, `data[data_len]`.
#[cfg(any(windows, test))]
pub fn encode_query(out: &mut Vec<u8>, order: &[Counter], data: &[u8]) {
    out.clear();
    if order.is_empty() || order.len() > MAX_ORDER || data.is_empty() || data.len() > MAX_RESP {
        out.extend_from_slice(&[1, 0, 0, 0, 0, 0]);
        return;
    }
    out.reserve(6 + order.len() + data.len());
    out.push(0);
    out.push(order.len() as u8);
    for &c in order {
        out.push(counter_to_u8(c));
    }
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// Decode an `R` or `Z` wire reply using `read_exact` (shared by `Client::query`
/// over the Windows named pipe and by unit tests over a byte slice).
/// Returns `Ok(true)` when data was populated, `Ok(false)` when unavailable
/// (`status != 0` or empty), or `Err` on I/O error or malformed framing.
#[cfg(any(windows, test))]
pub(crate) fn decode_query_from(
    mut read_exact: impl FnMut(&mut [u8]) -> io::Result<()>,
    order_out: &mut Vec<Counter>,
    data_out: &mut Vec<u8>,
) -> io::Result<bool> {
    order_out.clear();
    data_out.clear();
    let mut head = [0u8; 2];
    read_exact(&mut head)?;
    let status = head[0];
    let olen = head[1] as usize;
    if olen > MAX_ORDER {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad win-helper order"));
    }
    let mut meta = [0u8; MAX_ORDER + 4];
    read_exact(&mut meta[..olen + 4])?;
    for &b in &meta[..olen] {
        let Some(c) = u8_to_counter(b) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown win-helper counter"));
        };
        order_out.push(c);
    }
    let dlen = u32::from_le_bytes(meta[olen..olen + 4].try_into().unwrap()) as usize;
    if dlen > MAX_RESP {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad win-helper payload length"));
    }
    if dlen > 0 {
        data_out.resize(dlen, 0);
        if let Err(e) = read_exact(data_out) {
            data_out.clear();
            return Err(e);
        }
    }
    if status != 0 || order_out.is_empty() || data_out.is_empty() {
        order_out.clear();
        data_out.clear();
        return Ok(false);
    }
    Ok(true)
}

/// Encode an `S` (service PID map) reply into `out`:
/// `status (u8)`, `len (u32 LE)`, `utf8 ("pid\tlabel\n"...)`.
#[cfg(any(windows, test))]
pub fn encode_services(out: &mut Vec<u8>, map: Option<&std::collections::HashMap<u32, String>>) {
    use std::fmt::Write as _;
    out.clear();
    let Some(map) = map else {
        out.extend_from_slice(&[1, 0, 0, 0, 0]);
        return;
    };
    let mut text = String::new();
    for (&pid, label) in map {
        if pid == 0 || label.is_empty() {
            continue;
        }
        let line_len = 12 + label.len();
        if text.len() + line_len > MAX_RESP {
            break;
        }
        let _ = writeln!(text, "{pid}\t{label}");
    }
    let bytes = text.as_bytes();
    out.reserve(5 + bytes.len());
    out.push(0);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Parse the UTF-8 body of an `S` (service PID map) reply.
#[cfg(any(windows, test))]
pub fn decode_services_body(body: &[u8]) -> std::collections::HashMap<u32, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(text) = std::str::from_utf8(body) else { return out };
    for line in text.lines() {
        let Some((pid_s, lbl)) = line.split_once('\t') else { continue };
        let Ok(pid) = pid_s.parse::<u32>() else { continue };
        if pid != 0 && !lbl.is_empty() {
            out.insert(pid, lbl.to_string());
        }
    }
    out
}

fn valid_smart_dev(dev: &str) -> bool {
    !dev.is_empty()
        && dev.len() <= 32
        && dev.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && !dev.contains("..")
        && dev.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Encode a `d`/`D` (SATA SMART) reply into `out`:
/// `status (u8)`, `len (u32 LE)`, `utf8 ("dev\thealthy\tcrit_hex\ttemp_c\twear\tspare\thours\terrors\trotational\n"...)`.
pub fn encode_smart(out: &mut Vec<u8>, items: Option<&[(SmartHealth, bool)]>) {
    use std::fmt::Write as _;
    out.clear();
    let Some(items) = items else {
        out.extend_from_slice(&[1, 0, 0, 0, 0]);
        return;
    };
    let mut text = String::new();
    let mut written = 0usize;
    for (sh, rot) in items {
        if written >= MAX_SMART_DRIVES || !valid_smart_dev(&sh.dev) {
            continue;
        }
        let start = text.len();
        let ok = u8::from(sh.healthy);
        let rot_b = u8::from(*rot);
        let _ = write!(text, "{}\t{ok}\t{:02x}", sh.dev, sh.critical_warning);
        match sh.temp_c.filter(|&t| t != 0 && (-40..=150).contains(&t)) {
            Some(t) => {
                let _ = write!(text, "\t{t}");
            }
            None => text.push_str("\t-"),
        }
        match sh.wear_pct {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        match sh.avail_spare.map(|v| v.min(100)) {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        match sh.power_on_hours {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        match sh.media_errors {
            Some(v) => {
                let _ = write!(text, "\t{v}");
            }
            None => text.push_str("\t-"),
        }
        let _ = writeln!(text, "\t{rot_b}");
        if text.len() > MAX_SMART_RESP {
            text.truncate(start);
            break;
        }
        written += 1;
    }
    let bytes = text.as_bytes();
    out.reserve(5 + bytes.len());
    out.push(0);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Parse the UTF-8 body of a `d`/`D` (SATA SMART) reply.
/// Returns `None` on malformed UTF-8, invalid fields, or excess entries.
pub fn decode_smart_body(body: &[u8]) -> Option<Vec<(SmartHealth, bool)>> {
    if body.len() > MAX_SMART_RESP {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let mut out = Vec::new();
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if out.len() >= MAX_SMART_DRIVES {
            return None;
        }
        let mut f = line.split('\t');
        let dev = f.next()?;
        if !valid_smart_dev(dev) {
            return None;
        }
        let healthy = match f.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let crit_s = f.next()?;
        if !(1..=2).contains(&crit_s.len()) || !crit_s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let critical_warning = u8::from_str_radix(crit_s, 16).ok()?;
        let temp_s = f.next()?;
        let temp_c = if temp_s == "-" {
            None
        } else {
            let t = temp_s.parse::<i32>().ok()?;
            if t == 0 || !(-40..=150).contains(&t) {
                return None;
            }
            Some(t)
        };
        let wear_s = f.next()?;
        let wear_pct = if wear_s == "-" { None } else { Some(wear_s.parse::<u8>().ok()?) };
        let spare_s = f.next()?;
        let avail_spare = if spare_s == "-" {
            None
        } else {
            let v = spare_s.parse::<u8>().ok()?;
            if v > 100 {
                return None;
            }
            Some(v)
        };
        let hours_s = f.next()?;
        let power_on_hours = if hours_s == "-" { None } else { Some(hours_s.parse::<u64>().ok()?) };
        let err_s = f.next()?;
        let media_errors = if err_s == "-" { None } else { Some(err_s.parse::<u64>().ok()?) };
        let rot = match f.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        if f.next().is_some() {
            return None;
        }
        out.push((SmartHealth { dev: dev.to_string(), healthy, critical_warning, temp_c, wear_pct, avail_spare, power_on_hours, media_errors }, rot));
    }
    Some(out)
}

/// Decode a complete `d`/`D` (SATA SMART) wire reply (`status + len + body`).
/// Returns `Ok(Some(items))` on success, `Ok(None)` when unavailable
/// (`status != 0`), or `Err` on malformed framing/payload.
#[cfg(any(test, fuzzing))]
pub fn decode_smart_slice(bytes: &[u8]) -> io::Result<Option<Vec<(SmartHealth, bool)>>> {
    if bytes.len() < 5 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short win-helper smart reply"));
    }
    let status = bytes[0];
    let dlen = u32::from_le_bytes(bytes[1..5].try_into().unwrap()) as usize;
    if dlen > MAX_SMART_RESP || bytes.len() != 5 + dlen {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad win-helper smart length"));
    }
    if status != 0 {
        return Ok(None);
    }
    decode_smart_body(&bytes[5..]).map(Some).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad win-helper smart body"))
}

#[cfg(not(windows))]
pub fn run(_pipe: Option<&str>, _windows_service: bool, _pawnio: bool) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "win-helper is only supported on Windows"))
}

// ---------------------------------------------------------------- Windows runtime

#[cfg(windows)]
mod imp;

#[cfg(windows)]
pub(crate) use imp::Client;
#[cfg(windows)]
pub(crate) use imp::PowerPoller;
#[cfg(windows)]
pub use imp::{power_status, probe_pipe, run};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_codec_round_trip_and_bounds() {
        assert!(decode_version(encode_version()));
        assert!(!decode_version([1, HELPER_VERSION]));
        assert!(!decode_version([0, HELPER_VERSION + 1]));

        let decode = |mut bytes: &[u8], order_out: &mut Vec<Counter>, data_out: &mut Vec<u8>| {
            decode_query_from(|dst| io::Read::read_exact(&mut bytes, dst), order_out, data_out)
        };
        let mut buf = Vec::new();
        let order = [Counter::Frequency, Counter::Base, Counter::Energy, Counter::Time, Counter::PowerMeter, Counter::PassiveLimit, Counter::ThrottleReason];
        let payload = [0xAAu8; 64];
        encode_query(&mut buf, &order, &payload);
        let (mut got_order, mut got_data) = (Vec::new(), Vec::new());
        assert!(decode(&buf, &mut got_order, &mut got_data).unwrap());
        assert_eq!(got_order, order);
        assert_eq!(got_data, payload);

        // Unavailable query
        encode_query(&mut buf, &[], &[]);
        assert!(!decode(&buf, &mut got_order, &mut got_data).unwrap());
        assert!(got_order.is_empty() && got_data.is_empty());

        // Truncated or malformed frames rejected
        assert!(decode(&[0, 1, 0], &mut got_order, &mut got_data).is_err());
        assert!(decode(&[0, 99, 0, 0, 0, 0], &mut got_order, &mut got_data).is_err());
        assert!(decode(&[0, 1, 99, 0, 0, 0, 0], &mut got_order, &mut got_data).is_err());
        // Truncated payload rejected and leaves data_out empty
        assert!(decode(&[0, 1, 0, 8, 0, 0, 0, 1, 2], &mut got_order, &mut got_data).is_err());
        assert!(got_data.is_empty());

        // Service PID map codec round-trip
        let mut svcs = std::collections::HashMap::new();
        svcs.insert(1234u32, "svc:Audiosrv".to_string());
        svcs.insert(5678u32, "svc:Dhcp,EventLog".to_string());
        encode_services(&mut buf, Some(&svcs));
        assert_eq!(buf[0], 0);
        let dlen = u32::from_le_bytes(buf[1..5].try_into().unwrap()) as usize;
        assert_eq!(buf.len(), 5 + dlen);
        assert_eq!(decode_services_body(&buf[5..]), svcs);
        encode_services(&mut buf, None);
        assert_eq!(buf, [1, 0, 0, 0, 0]);

        // SATA SMART IPC codec round-trip and validation
        let smart_items = vec![
            (
                SmartHealth {
                    dev: "disk1".into(),
                    healthy: true,
                    critical_warning: 0,
                    temp_c: Some(36),
                    wear_pct: Some(8),
                    avail_spare: None,
                    power_on_hours: Some(12345),
                    media_errors: Some(0),
                },
                false,
            ),
            (
                SmartHealth {
                    dev: "disk2".into(),
                    healthy: false,
                    critical_warning: 1,
                    temp_c: Some(-3),
                    wear_pct: None,
                    avail_spare: Some(95),
                    power_on_hours: None,
                    media_errors: Some(7),
                },
                true,
            ),
        ];
        encode_smart(&mut buf, Some(&smart_items));
        assert_eq!(decode_smart_slice(&buf).unwrap(), Some(smart_items.clone()));

        // Empty list round-trips as Some(vec![])
        encode_smart(&mut buf, Some(&[]));
        assert_eq!(buf, [0, 0, 0, 0, 0]);
        assert_eq!(decode_smart_slice(&buf).unwrap(), Some(Vec::new()));

        // Unavailable reply round-trips as None
        encode_smart(&mut buf, None);
        assert_eq!(buf, [1, 0, 0, 0, 0]);
        assert_eq!(decode_smart_slice(&buf).unwrap(), None);

        // Reject truncated/malformed SMART frames and bodies
        assert!(decode_smart_slice(&[0, 1, 0]).is_err());
        assert!(decode_smart_slice(&[0, 10, 0, 0, 0, b'x']).is_err());
        assert!(decode_smart_body(b"../evil\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b".\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"..\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b".disk0\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"-disk0\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk..1\t1\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t2\t00\t35\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t0\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t200\t-\t-\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t35\t-\t101\t-\t0\t0\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t35\t-\t-\t-\t0\t2\n").is_none());
        assert!(decode_smart_body(b"disk1\t1\t00\t35\t-\t-\t-\t0\t0\textra\n").is_none());
    }
}

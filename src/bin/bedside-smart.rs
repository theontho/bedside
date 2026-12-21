//! bedside-smart: optional Linux helper for reading NVMe and SATA SMART
//! health logs without running the bedside daemon as root.
//!
//! Install with `sudo setcap cap_dac_read_search,cap_sys_rawio,cap_sys_admin=ep /usr/local/bin/bedside-smart`.
//! It only reads SMART log pages from `/dev/nvme*` and `/dev/sd*` devices
//! discovered in `/sys/class/nvme` and `/sys/block`, never taking paths from
//! its input.
//!
//! Protocol (stdin/stdout, one line each way):
//! - `s\n` -> `v1 <dev>:<health>:<crit_hex>:<wear>:<spare>:<hours>:<errors> ...\n`
//!   (NVMe and non-rotational SATA; `v1 -\n` when none)
//! - `S\n` -> same, also probing rotational SATA drives
//!
//! Exits on EOF.

#[cfg(target_os = "linux")]
#[path = "../collect/smart_raw.rs"]
mod smart_raw;

#[cfg(target_os = "linux")]
fn main() {
    use std::io::{BufRead, Write};

    // Never allow gaining additional privileges after exec.
    // SAFETY: PR_SET_NO_NEW_PRIVS takes constant integer arguments.
    unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let mut line_buf = String::new();
    for line in stdin.lock().lines() {
        let Ok(cmd) = line else { break };
        let include_rot = match cmd.trim() {
            "s" => false,
            "S" => true,
            _ => continue,
        };
        let (items, _) = smart_raw::linux_ioctl::scan_smart(include_rot);
        smart_raw::format_smart_helper_line(&items, &mut line_buf);
        if writeln!(out, "{line_buf}").is_err() || out.flush().is_err() {
            break;
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("bedside-smart: SMART helper is Linux-only");
    std::process::exit(1);
}

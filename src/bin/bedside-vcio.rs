//! bedside-vcio: optional Linux helper for reading Raspberry Pi VideoCore
//! mailbox telemetry (`/dev/vcio`) without adding the daemon user to the
//! `video` group or running the daemon as root.
//!
//! Install with `sudo setcap cap_dac_override=ep /usr/local/bin/bedside-vcio`.
//! It closes inherited file descriptors, opens `/dev/vcio` read-only once,
//! immediately drops all capabilities and sets `PR_SET_NO_NEW_PRIVS` before
//! reading stdin, and only ever issues two hardcoded read-only firmware
//! queries (`measure_volts core` and `measure_temp pmic`).
//!
//! Protocol (stdin/stdout, one line each way; see docs/PROTOCOL.md):
//! - `v\n` -> `v1 <core_mv|-> <pmic_mc|->\n`
//!
//! Exits on EOF.

#[cfg(target_os = "linux")]
#[path = "../collect/vcio_raw.rs"]
mod vcio_raw;

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("bedside-vcio: VideoCore mailbox helper is Linux-only");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::vcio_raw::{format_helper_line, linux_ioctl};

    fn close_inherited_fds() {
        // SAFETY: close_range takes plain integers.
        let rc = unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) };
        if rc != 0 {
            for fd in 3..1024 {
                // SAFETY: closing a descriptor that may not be open is harmless.
                unsafe { libc::close(fd) };
            }
        }
    }

    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    fn drop_privileges() -> bool {
        const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
        let mut hdr = CapHeader { version: LINUX_CAPABILITY_VERSION_3, pid: 0 };
        let data = [CapData { effective: 0, permitted: 0, inheritable: 0 }; 2];
        // SAFETY: capset reads a v3 header and two data structs.
        unsafe {
            if libc::syscall(libc::SYS_capset, &mut hdr as *mut CapHeader, data.as_ptr()) != 0 {
                return false;
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return false;
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
            libc::getppid() != 1
        }
    }

    fn emit(line: &[u8]) -> bool {
        let mut off = 0;
        while off < line.len() {
            // SAFETY: slice is valid for its length.
            let n = unsafe { libc::write(1, line[off..].as_ptr().cast(), line.len() - off) };
            if n <= 0 {
                return false;
            }
            off += n as usize;
        }
        true
    }

    pub fn main() {
        close_inherited_fds();
        let fd = linux_ioctl::open_vcio().unwrap_or(-1);
        if !drop_privileges() {
            if fd >= 0 {
                // SAFETY: fd was opened above.
                unsafe { libc::close(fd) };
            }
            return;
        }
        let mut line = Vec::with_capacity(64);
        let mut input = [0u8; 128];
        let mut have = 0usize;
        loop {
            // SAFETY: tail of input is valid for its length.
            let n = unsafe { libc::read(0, input[have..].as_mut_ptr().cast(), input.len() - have) };
            if n <= 0 {
                break;
            }
            have += n as usize;
            while let Some(nl) = input[..have].iter().position(|&c| c == b'\n') {
                let req = input[..nl].trim_ascii();
                if req == b"v" {
                    let r = linux_ioctl::read_vcio(fd);
                    format_helper_line(r, &mut line);
                    if !emit(&line) {
                        if fd >= 0 {
                            // SAFETY: fd is owned by main.
                            unsafe { libc::close(fd) };
                        }
                        return;
                    }
                }
                input.copy_within(nl + 1..have, 0);
                have -= nl + 1;
            }
            if have == input.len() {
                have = 0;
            }
        }
        if fd >= 0 {
            // SAFETY: fd is owned by main.
            unsafe { libc::close(fd) };
        }
    }
}

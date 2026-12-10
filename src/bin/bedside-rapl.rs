//! bedside-rapl: the only bedside binary that needs a capability.
//!
//! Install with `sudo setcap cap_dac_read_search=ep /usr/local/bin/bedside-rapl`.
//! It opens the RAPL package and core `energy_uj` counters (root-only since the
//! 2020 PLATYPUS fix) plus their `max_energy_range_uj`, then drops every
//! capability and sets no_new_privs before reading any input. It never opens
//! another file.
//!
//! Protocol (stdin/stdout, one line each way; see docs/PROTOCOL.md):
//!   at start      prints "<pkg_uj>\n"                                  (legacy-compatible)
//!   "z\n"         prints "<pkg_uj> <core_uj> <pkg_max> <core_max>\n"  ("-" if absent)
//!   any other line prints "<pkg_uj>\n"
//! It exits on EOF.

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("bedside-rapl: RAPL counters are Linux-only");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CStr;

    const ZONES: [&CStr; 4] = [
        c"/sys/class/powercap/intel-rapl:0/energy_uj",
        c"/sys/class/powercap/intel-rapl:0:0/energy_uj",
        c"/sys/class/powercap/intel-rapl:0/max_energy_range_uj",
        c"/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj",
    ];

    /// The counter in `fd` as its digits, or "-" when it is absent or unreadable.
    fn read_num(fd: i32, out: &mut [u8; 24]) -> &[u8] {
        if fd < 0 {
            return b"-";
        }
        let mut buf = [0u8; 32];
        // SAFETY: buf is valid for buf.len() bytes.
        let n = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n <= 0 {
            return b"-";
        }
        let s = buf[..n as usize].trim_ascii();
        if s.is_empty() || s.len() > out.len() || !s.iter().all(u8::is_ascii_digit) {
            return b"-";
        }
        out[..s.len()].copy_from_slice(s);
        &out[..s.len()]
    }

    /// Close every descriptor but stdin, stdout and stderr: the helper keeps
    /// nothing its parent happened to leave open.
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

    /// Drop every capability and set no_new_privs. False when the parent is
    /// already gone.
    fn drop_privileges() -> bool {
        const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
        let mut hdr = CapHeader { version: LINUX_CAPABILITY_VERSION_3, pid: 0 };
        let data = [CapData { effective: 0, permitted: 0, inheritable: 0 }; 2];
        // SAFETY: capset reads a v3 header and two data structs, as given.
        unsafe {
            libc::syscall(libc::SYS_capset, &mut hdr as *mut CapHeader, data.as_ptr());
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
            // The kernel clears pdeath_signal on execve of a setcap binary, so
            // set it here after execve; exit at once if the parent already died.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
            libc::getppid() != 1
        }
    }

    fn emit(line: &[u8]) -> bool {
        let mut off = 0;
        while off < line.len() {
            // SAFETY: the slice is valid for its length.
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
        // SAFETY: each path is a NUL-terminated C string.
        let fds = ZONES.map(|p| unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) });
        if !drop_privileges() {
            return;
        }
        let (mut a, mut b, mut m1, mut m2) = ([0u8; 24], [0u8; 24], [0u8; 24], [0u8; 24]);
        let mut line = Vec::with_capacity(128);
        line.extend_from_slice(read_num(fds[0], &mut a));
        line.push(b'\n');
        if !emit(&line) {
            return;
        }
        let mut input = [0u8; 256];
        let mut have = 0usize;
        loop {
            // SAFETY: the tail of input is valid for its length.
            let n = unsafe { libc::read(0, input[have..].as_mut_ptr().cast(), input.len() - have) };
            if n <= 0 {
                return;
            }
            have += n as usize;
            while let Some(nl) = input[..have].iter().position(|&c| c == b'\n') {
                let req = input[..nl].trim_ascii();
                line.clear();
                if req == b"z" {
                    for (i, v) in [read_num(fds[0], &mut a), read_num(fds[1], &mut b), read_num(fds[2], &mut m1), read_num(fds[3], &mut m2)].iter().enumerate() {
                        if i > 0 {
                            line.push(b' ');
                        }
                        line.extend_from_slice(v);
                    }
                } else {
                    line.extend_from_slice(read_num(fds[0], &mut a));
                }
                line.push(b'\n');
                if !emit(&line) {
                    return;
                }
                input.copy_within(nl + 1..have, 0);
                have -= nl + 1;
            }
            if have == input.len() {
                have = 0; // overlong line: discard
            }
        }
    }
}

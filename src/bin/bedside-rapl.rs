//! bedside-rapl: the only bedside binary that needs a capability.
//!
//! Install with `sudo setcap cap_dac_read_search=ep /usr/local/bin/bedside-rapl`.
//! It opens the Linux RAPL powercap `energy_uj` counters across all sockets and
//! child zones (`package-*`, `core`, `dram`, `psys`) — or `amd_energy`/`zenergy`
//! hwmon `energy*_input` counters when powercap is absent — plus the legacy
//! `intel-rapl:0` / `intel-rapl:0:0` counters, then drops every capability and
//! sets no_new_privs before reading any input. It never opens another file.
//!
//! Protocol (stdin/stdout, one line each way; see docs/PROTOCOL.md):
//! - `m\n` -> `v2 <kind>:<energy_uj>:<max_uj> ...\n` (`v2 -\n` when none opened)
//! - `z\n` (legacy) -> `<pkg_uj> <child_uj> <pkg_max> <child_max>\n`
//!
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

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod discover {
    use std::path::{Path, PathBuf};

    pub struct ZoneSpec {
        pub tag: &'static str,
        pub energy_path: PathBuf,
        pub max_uj: String,
    }

    pub fn parse_powercap_name(dir_name: &str) -> Option<(u32, Option<u32>)> {
        let rest = dir_name.strip_prefix("intel-rapl:")?;
        if let Some((pkg, sub)) = rest.split_once(':') {
            if sub.contains(':') {
                return None;
            }
            Some((pkg.parse().ok()?, Some(sub.parse().ok()?)))
        } else {
            Some((rest.parse().ok()?, None))
        }
    }

    pub fn classify_powercap(is_child: bool, zone_name: &str) -> Option<&'static str> {
        let name = zone_name.trim();
        if is_child {
            match name {
                "core" => Some("core"),
                "dram" => Some("dram"),
                _ => None,
            }
        } else if name == "package" || name.starts_with("package-") {
            Some("pkg")
        } else if name == "psys" {
            Some("psys")
        } else {
            None
        }
    }

    fn read_trimmed(path: &Path) -> Option<String> {
        let s = std::fs::read_to_string(path).ok()?;
        Some(s.trim().to_string())
    }

    fn digits_or_zero(s: Option<String>) -> String {
        match s {
            Some(v) if !v.is_empty() && v.len() <= 24 && v.bytes().all(|b| b.is_ascii_digit()) => v,
            _ => "0".to_string(),
        }
    }

    pub fn powercap_zones(root: &Path) -> Vec<ZoneSpec> {
        let Ok(rd) = std::fs::read_dir(root) else { return Vec::new() };
        let mut raw: Vec<((u32, Option<u32>), PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let Some(key) = parse_powercap_name(&name) else { continue };
            raw.push((key, entry.path()));
        }
        let parents: Vec<(u32, PathBuf)> = raw.iter().filter(|((_, sub), _)| sub.is_none()).map(|((pkg, _), p)| (*pkg, p.clone())).collect();
        for (pkg, parent) in parents {
            let Ok(sub_rd) = std::fs::read_dir(&parent) else { continue };
            for entry in sub_rd.flatten() {
                let Ok(name) = entry.file_name().into_string() else { continue };
                let Some((p, Some(m))) = parse_powercap_name(&name) else { continue };
                if p == pkg && !raw.iter().any(|(k, _)| *k == (p, Some(m))) {
                    raw.push(((p, Some(m)), entry.path()));
                }
            }
        }
        raw.sort_by_key(|((pkg, sub), _)| (*pkg, sub.is_some(), sub.unwrap_or(0)));
        let mut out = Vec::new();
        for ((_, sub), dir) in raw {
            if out.len() >= 64 {
                break;
            }
            let Some(zone_name) = read_trimmed(&dir.join("name")) else { continue };
            let Some(tag) = classify_powercap(sub.is_some(), &zone_name) else { continue };
            let energy_path = dir.join("energy_uj");
            if !energy_path.exists() {
                continue;
            }
            let max_uj = digits_or_zero(read_trimmed(&dir.join("max_energy_range_uj")));
            out.push(ZoneSpec { tag, energy_path, max_uj });
        }
        out
    }

    pub fn amd_energy_zones(hwmon_root: &Path) -> Vec<ZoneSpec> {
        let Ok(rd) = std::fs::read_dir(hwmon_root) else { return Vec::new() };
        let mut dirs: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        dirs.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        let mut out = Vec::new();
        for hw in dirs {
            let base = hwmon_root.join(&hw);
            let Some(name) = read_trimmed(&base.join("name")) else { continue };
            if name != "amd_energy" && name != "zenergy" {
                continue;
            }
            let Ok(files) = std::fs::read_dir(&base) else { continue };
            let mut indices: Vec<u32> = files
                .flatten()
                .filter_map(|e| {
                    let s = e.file_name().into_string().ok()?;
                    s.strip_prefix("energy")?.strip_suffix("_input")?.parse::<u32>().ok()
                })
                .collect();
            indices.sort_unstable();
            for idx in indices {
                let Some(label) = read_trimmed(&base.join(format!("energy{idx}_label"))) else { continue };
                let tag = if label.starts_with("Esocket") {
                    "pkg"
                } else if label.starts_with("Ecore") {
                    "core"
                } else {
                    continue;
                };
                let energy_path = base.join(format!("energy{idx}_input"));
                if energy_path.exists() {
                    out.push(ZoneSpec { tag, energy_path, max_uj: "0".to_string() });
                }
            }
        }
        out
    }

    pub fn start_v2(line: &mut Vec<u8>) {
        line.clear();
        line.extend_from_slice(b"v2");
    }

    pub fn push_v2(line: &mut Vec<u8>, tag: &str, val: &[u8], max: &[u8]) {
        line.push(b' ');
        line.extend_from_slice(tag.as_bytes());
        line.push(b':');
        line.extend_from_slice(val);
        line.push(b':');
        line.extend_from_slice(max);
    }

    pub fn finish_v2(line: &mut Vec<u8>, any: bool) {
        if !any {
            line.extend_from_slice(b" -");
        }
        line.push(b'\n');
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::discover::{self, ZoneSpec};
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const ZONES: [&CStr; 4] = [
        c"/sys/class/powercap/intel-rapl:0/energy_uj",
        c"/sys/class/powercap/intel-rapl:0:0/energy_uj",
        c"/sys/class/powercap/intel-rapl:0/max_energy_range_uj",
        c"/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj",
    ];

    struct OpenZone {
        tag: &'static str,
        fd: i32,
        max_uj: Vec<u8>,
    }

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

    fn open_zones(specs: Vec<ZoneSpec>) -> Vec<OpenZone> {
        let mut out = Vec::with_capacity(specs.len());
        for spec in specs {
            // Preserve every discovered slot even if open fails (fd = -1) or a
            // startup read would return "-"; omitting a slot would make a
            // multi-socket/multi-core domain look complete with a partial sum.
            let fd = match CString::new(spec.energy_path.as_os_str().as_bytes()) {
                Ok(cpath) => {
                    // SAFETY: cpath is a NUL-terminated C string.
                    unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) }
                }
                Err(_) => -1,
            };
            out.push(OpenZone { tag: spec.tag, fd, max_uj: spec.max_uj.into_bytes() });
        }
        out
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

    /// Drop every capability and set no_new_privs. False when either fails
    /// (the helper must not serve with its capability kept) or the parent is
    /// already gone.
    fn drop_privileges() -> bool {
        const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
        let mut hdr = CapHeader { version: LINUX_CAPABILITY_VERSION_3, pid: 0 };
        let data = [CapData { effective: 0, permitted: 0, inheritable: 0 }; 2];
        // SAFETY: capset reads a v3 header and two data structs, as given.
        unsafe {
            if libc::syscall(libc::SYS_capset, &mut hdr as *mut CapHeader, data.as_ptr()) != 0 {
                return false;
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return false;
            }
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
        let legacy_fds = ZONES.map(|p| unsafe { libc::open(p.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) });
        let mut v2 = open_zones(discover::powercap_zones(Path::new("/sys/class/powercap")));
        if v2.is_empty() {
            v2 = open_zones(discover::amd_energy_zones(Path::new("/sys/class/hwmon")));
        }
        if !drop_privileges() {
            return;
        }
        let (mut a, mut b, mut m1, mut m2) = ([0u8; 24], [0u8; 24], [0u8; 24], [0u8; 24]);
        let mut num = [0u8; 24];
        let mut line = Vec::with_capacity(256);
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
                if req == b"m" {
                    discover::start_v2(&mut line);
                    for z in &v2 {
                        let val = read_num(z.fd, &mut num);
                        discover::push_v2(&mut line, z.tag, val, &z.max_uj);
                    }
                    discover::finish_v2(&mut line, !v2.is_empty());
                } else {
                    line.clear();
                    for (i, v) in
                        [read_num(legacy_fds[0], &mut a), read_num(legacy_fds[1], &mut b), read_num(legacy_fds[2], &mut m1), read_num(legacy_fds[3], &mut m2)]
                            .iter()
                            .enumerate()
                    {
                        if i > 0 {
                            line.push(b' ');
                        }
                        line.extend_from_slice(v);
                    }
                    line.push(b'\n');
                }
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

#[cfg(test)]
mod tests {
    use super::discover::*;

    #[test]
    fn v2_formatting_handles_empty_and_multi_zone() {
        let mut line = Vec::new();
        start_v2(&mut line);
        finish_v2(&mut line, false);
        assert_eq!(line, b"v2 -\n");
        start_v2(&mut line);
        for (tag, val, max) in [("pkg", &b"100"[..], &b"999"[..]), ("core", &b"40"[..], &b"999"[..]), ("dram", &b"10"[..], &b"500"[..])] {
            push_v2(&mut line, tag, val, max);
        }
        finish_v2(&mut line, true);
        assert_eq!(line, b"v2 pkg:100:999 core:40:999 dram:10:500\n");
    }

    #[test]
    fn amd_energy_discovery_reads_sockets_and_cores() {
        let dir = std::env::temp_dir().join(format!("bedside-rapl-bin-amd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hw = dir.join("hwmon3");
        std::fs::create_dir_all(&hw).unwrap();
        std::fs::write(hw.join("name"), "zenergy\n").unwrap();
        std::fs::write(hw.join("energy1_label"), "Ecore000\n").unwrap();
        std::fs::write(hw.join("energy1_input"), "1000\n").unwrap();
        std::fs::write(hw.join("energy10_label"), "Esocket0\n").unwrap();
        std::fs::write(hw.join("energy10_input"), "5000\n").unwrap();
        std::fs::write(hw.join("energy2_label"), "Ecore001\n").unwrap();
        std::fs::write(hw.join("energy2_input"), "2000\n").unwrap();
        let zones = amd_energy_zones(&dir);
        assert_eq!(zones.len(), 3);
        assert_eq!(zones.iter().map(|z| z.tag).collect::<Vec<_>>(), ["core", "core", "pkg"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn powercap_discovery_handles_multi_socket_children_and_psys() {
        let dir = std::env::temp_dir().join(format!("bedside-rapl-bin-pc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let put = |rel: &str, body: &str| {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        put("intel-rapl:0/name", "package-0\n");
        put("intel-rapl:0/energy_uj", "100\n");
        put("intel-rapl:0/max_energy_range_uj", "1000\n");
        put("intel-rapl:0:0/name", "core\n");
        put("intel-rapl:0:0/energy_uj", "50\n");
        put("intel-rapl:0:1/name", "dram\n");
        put("intel-rapl:0:1/energy_uj", "20\n");
        put("intel-rapl:1/name", "package-1\n");
        put("intel-rapl:1/energy_uj", "110\n");
        put("intel-rapl:2/name", "psys\n");
        put("intel-rapl:2/energy_uj", "250\n");
        put("intel-rapl-mmio:0/name", "package-0\n");
        put("intel-rapl-mmio:0/energy_uj", "100\n");
        let zones = powercap_zones(&dir);
        assert_eq!(zones.iter().map(|z| z.tag).collect::<Vec<_>>(), ["pkg", "core", "dram", "pkg", "psys"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

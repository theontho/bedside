//! RAPL energy counters (CPU package and cores): read directly from powercap
//! when readable, else through the `vitals-rapl` helper (docs/PROTOCOL.md,
//! "RAPL helper"), which is installed separately with cap_dac_read_search.
use super::parse::{fields, parse_u64};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    None,
    Direct,
    Helper,
}

struct Helper {
    child: Child,
    to: ChildStdin,
    from: ChildStdout,
    pending: Vec<u8>,
}

pub struct Rapl {
    pub mode: Mode,
    pub legacy: bool,
    pub problem: &'static str,
    files: [Option<File>; 2],
    max: [u64; 2],
    helper: Option<Helper>,
    prev: [Option<u64>; 2],
    prev_ns: u64,
}

const ZONE_E: [&str; 2] = ["/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"];
const ZONE_M: [&str; 2] =
    ["/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"];

fn read_counter(f: &File) -> Option<u64> {
    let mut b = [0u8; 32];
    let n = f.read_at(&mut b, 0).ok()?;
    parse_u64(std::str::from_utf8(&b[..n]).ok()?.trim_matches([' ', '\n']))
}

impl Helper {
    fn spawn(path: &Path) -> Option<Helper> {
        let mut child = Command::new(path)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let to = child.stdin.take()?;
        let from = child.stdout.take()?;
        Some(Helper { child, to, from, pending: Vec::new() })
    }

    /// One line (trimmed), waiting at most 500 ms for each read.
    fn read_line(&mut self) -> Option<String> {
        let deadline = crate::sys::mono_ns() + 500_000_000;
        loop {
            if let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=nl).collect();
                let s = String::from_utf8_lossy(&line[..nl]);
                return Some(s.trim_matches([' ', '\r']).to_string());
            }
            if self.pending.len() >= 128 {
                return None;
            }
            let rem_ns = deadline.saturating_sub(crate::sys::mono_ns());
            if rem_ns == 0 {
                return None;
            }
            let timeout_ms = rem_ns.div_ceil(1_000_000).min(500) as libc::c_int;
            let mut pfd = libc::pollfd { fd: self.from.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: pfd is one valid pollfd.
            let pr = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if pr < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            if pr == 0 {
                return None;
            }
            let mut b = [0u8; 128];
            match self.from.read(&mut b) {
                Ok(0) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return None,
                Ok(k) => self.pending.extend_from_slice(&b[..k]),
            }
        }
    }

    fn request(&mut self) -> Option<String> {
        self.to.write_all(b"z\n").ok()?;
        self.read_line()
    }

    fn stop(mut self) {
        drop(self.to);
        drop(self.from);
        // SAFETY: the pid is our own unreaped child.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.child.wait();
    }
}

impl Rapl {
    /// Not probed yet (mode None, no problem note).
    pub fn new_inactive() -> Rapl {
        Rapl {
            mode: Mode::None,
            legacy: false,
            problem: "",
            files: [None, None],
            max: [0, 0],
            helper: None,
            prev: [None, None],
            prev_ns: 0,
        }
    }

    /// Probe powercap, then the helper.
    pub fn new() -> Rapl {
        let mut r = Rapl::new_inactive();
        if !Path::new(ZONE_E[0]).exists() {
            r.problem = "no RAPL powercap zone";
            return r;
        }
        for (m, path) in r.max.iter_mut().zip(ZONE_M) {
            if let Some(s) = crate::sys::read_small(path) {
                *m = parse_u64(&s).unwrap_or(0);
            }
        }
        if let Ok(f) = File::open(ZONE_E[0]) {
            let mut tmp = [0u8; 32];
            if f.read_at(&mut tmp, 0).is_ok() {
                r.files = [Some(f), File::open(ZONE_E[1]).ok()];
                r.mode = Mode::Direct;
                return r;
            }
        }
        r.spawn_helper();
        r
    }

    fn spawn_helper(&mut self) {
        let mut paths: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::fs::read_link("/proc/self/exe")
            && let Some(dir) = exe.parent()
        {
            paths.push(dir.join("bedside-rapl"));
            paths.push(dir.join("vitals-rapl"));
        }
        paths.push(PathBuf::from("/usr/local/bin/bedside-rapl"));
        paths.push(PathBuf::from("/usr/local/bin/vitals-rapl"));
        for p in paths {
            use std::os::unix::fs::PermissionsExt;
            let executable = std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            if !executable {
                continue;
            }
            if self.try_helper(&p) {
                return;
            }
        }
        self.problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
    }

    fn try_helper(&mut self, path: &Path) -> bool {
        let Some(mut h) = Helper::spawn(path) else { return false };
        let ok = h.read_line().is_some_and(|first| parse_u64(&first).is_some());
        // probe the extended request; a legacy helper answers with one number
        let resp = if ok { h.request() } else { None };
        let Some(resp) = resp else {
            h.stop();
            return false;
        };
        self.legacy = fields(&resp).count() < 4;
        self.helper = Some(h);
        self.mode = Mode::Helper;
        true
    }

    /// Current (pkg, core) energy counters in microjoules.
    fn read(&mut self) -> [Option<u64>; 2] {
        let mut out = [None, None];
        match self.mode {
            Mode::None => {}
            Mode::Direct => {
                for (o, f) in out.iter_mut().zip(&self.files) {
                    *o = f.as_ref().and_then(read_counter);
                }
            }
            Mode::Helper => {
                let Some(resp) = self.helper.as_mut().and_then(Helper::request) else {
                    if let Some(h) = self.helper.take() {
                        h.stop();
                    }
                    self.mode = Mode::None;
                    self.problem = "vitals-rapl helper stopped answering";
                    return out;
                };
                let mut f = fields(&resp);
                let mut next = || f.next().and_then(parse_u64);
                out[0] = next();
                if !self.legacy {
                    out[1] = next();
                    let (m0, m1) = (next(), next());
                    if self.max[0] == 0 {
                        self.max[0] = m0.unwrap_or(0);
                    }
                    if self.max[1] == 0 {
                        self.max[1] = m1.unwrap_or(0);
                    }
                }
            }
        }
        out
    }

    /// Watts for (pkg, core) since the previous call.
    pub fn watts(&mut self, now_ns: u64) -> [Option<f64>; 2] {
        let e = self.read();
        let mut out = [None, None];
        let dt = now_ns.wrapping_sub(self.prev_ns) as f64 / 1e9;
        for i in 0..2 {
            if let (Some(cur), Some(p)) = (e[i], self.prev[i])
                && dt > 0.05
            {
                let d = super::parse::wrap_delta(cur, p, self.max[i]);
                out[i] = Some(d as f64 / 1e6 / dt);
            }
            self.prev[i] = e[i];
        }
        self.prev_ns = now_ns;
        out
    }
}

impl Drop for Rapl {
    fn drop(&mut self) {
        if let Some(h) = self.helper.take() {
            h.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn helper_protocol_and_clean_shutdown() {
        let dir = std::env::temp_dir().join(format!("vitals-rapl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = write_script(
            &dir,
            "fake-rapl",
            "#!/bin/sh\necho 1000000\nwhile read -r line; do\n  echo \"2000000 500000 10000000 10000000\"\ndone\n",
        );

        let mut r = Rapl::new_inactive();
        assert!(r.try_helper(&script));
        assert_eq!(r.mode, Mode::Helper);
        assert!(!r.legacy);
        let pid = r.helper.as_ref().unwrap().child.id() as libc::pid_t;
        let _ = r.watts(1_000_000_000);
        let w = r.watts(2_000_000_000);
        assert_eq!(w[0], Some(0.0));
        drop(r);
        // Helper must be reaped and gone after Drop.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

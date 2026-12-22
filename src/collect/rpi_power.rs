//! Raspberry Pi 4 software power estimation model and VideoCore `/dev/vcio`
//! telemetry client.
//!
//! The Raspberry Pi 4's MaxLinear MxL7704-P4 PMIC has no current shunts or
//! hardware wattmeter; its 8-bit ADC only monitors PMIC die temperature and
//! USB-C CC pins. This module estimates board and AC wall power from:
//! - CPU utilization (`cpu`, 0–100%), clock frequency (`cpu.mhz`), and either
//!   real core voltage (`V_core` via `/dev/vcio` or `bedside-vcio`) or the
//!   empirical BCM2711 DVFS `V(f)` curve;
//! - V3D GPU utilization (`v0.u`);
//! - SoC die temperature (`t.cpu`) for subthreshold leakage;
//! - Active onboard peripherals probed from `/sys` (Ethernet link speed +
//!   traffic, Wi-Fi state + traffic, Bluetooth, connected HDMI outputs);
//! - Typical official 15 W USB-C PSU efficiency (~82%).
//!
//! All model math and sysfs parsers are platform-independent and unit-tested
//! on every OS. On Linux, [`Vcio`] reads `/dev/vcio` directly when permitted
//! (e.g., user in the `video` group) or via the optional `bedside-vcio`
//! helper installed with `cap_dac_override=ep`.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::path::Path;

/// Official Raspberry Pi 4 15 W USB-C PSU typical efficiency across 2.5–7 W DC.
pub const DEFAULT_PSU_EFFICIENCY: f64 = 0.82;

/// Raspberry Pi 4 board variants detected from `/proc/device-tree/model`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pi4Model {
    /// Raspberry Pi 4 Model B (2/4/8 GB, B0/C0 stepping).
    ModelB,
    /// Raspberry Pi 400 (C0 stepping, no VL805 PCIe USB controller).
    Pi400,
    /// Raspberry Pi Compute Module 4 (no onboard VL805 unless on carrier).
    Cm4,
}

impl Pi4Model {
    /// Bare headless idle DC power floor (5V rail) at 600 MHz with no active
    /// Ethernet/Wi-Fi/Bluetooth/HDMI/USB peripherals.
    pub const fn base_watts(self) -> f64 {
        match self {
            Pi4Model::ModelB => 1.95,
            Pi4Model::Pi400 => 1.85,
            Pi4Model::Cm4 => 1.50,
        }
    }
}

/// Identify a Raspberry Pi 4 family board from `/proc/device-tree/model`.
/// Returns `None` for Raspberry Pi 3, Raspberry Pi 5, or non-Pi boards.
pub fn parse_pi4_model(board: &str) -> Option<Pi4Model> {
    if board.starts_with("Raspberry Pi 4 Model ") {
        Some(Pi4Model::ModelB)
    } else if board.starts_with("Raspberry Pi 400") {
        Some(Pi4Model::Pi400)
    } else if board.starts_with("Raspberry Pi Compute Module 4") {
        Some(Pi4Model::Cm4)
    } else {
        None
    }
}

/// Empirical BCM2711 core voltage `V(f)` fallback when live `V_core` from
/// `/dev/vcio` is unavailable. Piecewise linear across standard RPi4 OPPs.
pub fn est_core_volts(mhz: f64) -> f64 {
    const POINTS: [(f64, f64); 7] = [(600.0, 0.85), (750.0, 0.88), (1000.0, 0.96), (1200.0, 1.04), (1500.0, 1.20), (1800.0, 1.30), (2000.0, 1.38)];
    let f = mhz.clamp(POINTS[0].0, POINTS[POINTS.len() - 1].0);
    for w in POINTS.windows(2) {
        let ((f0, v0), (f1, v1)) = (w[0], w[1]);
        if f <= f1 {
            let t = (f - f0) / (f1 - f0);
            return v0 + t * (v1 - v0);
        }
    }
    POINTS[POINTS.len() - 1].1
}

/// Active onboard peripheral baseline power probed from `/sys` (unprivileged).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PeriphState {
    /// Active wired Ethernet PHY baseline (W).
    pub eth_base_w: f64,
    /// Active Wi-Fi interface baseline (W).
    pub wifi_base_w: f64,
    /// Active Bluetooth controller baseline (W).
    pub bt_w: f64,
    /// Connected HDMI output baseline (W).
    pub hdmi_w: f64,
    /// Number of connected HDMI displays.
    pub hdmi_count: u8,
}

impl PeriphState {
    pub fn total_base_w(self) -> f64 {
        self.eth_base_w + self.wifi_base_w + self.bt_w + self.hdmi_w
    }
}

fn read_trim(path: &Path) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?;
    Some(s.trim().to_string())
}

/// Probe active onboard Raspberry Pi 4 peripherals under `sys_root`
/// (normally `/sys`), without privileges or subprocesses.
pub fn probe_peripherals_in(sys_root: &Path) -> PeriphState {
    let mut p = PeriphState::default();

    // Wired Ethernet PHY (BCM54213PE): linked at 1 Gbps draws ~0.50 W idle,
    // 100 Mbps ~0.25 W, 10 Mbps ~0.10 W.
    let net_dir = sys_root.join("class/net");
    if let Ok(rd) = std::fs::read_dir(&net_dir) {
        for entry in rd.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let dir = entry.path();
            if name.starts_with("eth") || name.starts_with("end") || name.starts_with("enp") {
                if read_trim(&dir.join("carrier")).as_deref() == Some("1") {
                    let speed: u32 = read_trim(&dir.join("speed")).and_then(|s| s.parse().ok()).unwrap_or(1000);
                    let w = if speed >= 1000 {
                        0.50
                    } else if speed >= 100 {
                        0.25
                    } else {
                        0.10
                    };
                    p.eth_base_w = p.eth_base_w.max(w);
                }
            } else if (name.starts_with("wlan") || name.starts_with("wlp")) && read_trim(&dir.join("operstate")).as_deref() == Some("up") {
                p.wifi_base_w = 0.25;
            }
        }
    }

    // Bluetooth controller active (and not rfkill-blocked).
    let bt_dir = sys_root.join("class/bluetooth");
    let has_bt = std::fs::read_dir(&bt_dir).ok().is_some_and(|mut rd| rd.any(|e| e.is_ok()));
    if has_bt {
        let rfkill_dir = sys_root.join("class/rfkill");
        let mut bt_blocked = false;
        if let Ok(rd) = std::fs::read_dir(&rfkill_dir) {
            for entry in rd.flatten() {
                let d = entry.path();
                if read_trim(&d.join("type")).as_deref() == Some("bluetooth") {
                    let soft = read_trim(&d.join("soft")).as_deref() == Some("1");
                    let hard = read_trim(&d.join("hard")).as_deref() == Some("1");
                    if soft || hard {
                        bt_blocked = true;
                    }
                }
            }
        }
        if !bt_blocked {
            p.bt_w = 0.15;
        }
    }

    // Connected HDMI outputs (~0.35 W per active display pipeline).
    let drm_dir = sys_root.join("class/drm");
    if let Ok(rd) = std::fs::read_dir(&drm_dir) {
        for entry in rd.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            if name.contains("HDMI") && read_trim(&entry.path().join("status")).as_deref() == Some("connected") {
                p.hdmi_count = p.hdmi_count.saturating_add(1);
            }
        }
    }
    p.hdmi_w = f64::from(p.hdmi_count) * 0.35;

    p
}

/// Inputs to one sample of the Raspberry Pi 4 power model.
#[derive(Clone, Copy, Debug)]
pub struct Pi4Input {
    pub model: Pi4Model,
    /// Aggregate CPU utilization (0..=100%).
    pub cpu_pct: f64,
    /// Current ARM CPU frequency (MHz).
    pub cpu_mhz: f64,
    /// Live `V_core` (V) from `/dev/vcio`, or `None` to use [`est_core_volts`].
    pub core_v: Option<f64>,
    /// V3D GPU busy % (0..=100%), if V3D `gpu_stats` is present.
    pub v3d_pct: Option<f64>,
    /// CPU die temperature (°C), if available.
    pub cpu_temp_c: Option<f64>,
    /// Probed active peripheral baselines.
    pub periph: PeriphState,
    /// Aggregate wired Ethernet throughput (rx + tx, KiB/s).
    pub eth_kib_s: f64,
    /// Aggregate Wi-Fi throughput (rx + tx, KiB/s).
    pub wifi_kib_s: f64,
    /// AC-to-DC PSU efficiency (default [`DEFAULT_PSU_EFFICIENCY`] = 0.82).
    pub psu_efficiency: f64,
}

/// Output of one sample of the Raspberry Pi 4 power model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pi4Estimate {
    /// Estimated whole-board AC wall power (`p.sys`), watts.
    pub wall_w: f64,
    /// Estimated whole-board 5V DC input power, watts.
    pub dc_w: f64,
    /// Estimated ARM CPU power (clock-tree idle penalty + dynamic switching), watts (`p.cpu`).
    pub cpu_w: f64,
    /// Estimated V3D GPU dynamic power, watts (`p.gpu`), when V3D is present.
    pub gpu_w: Option<f64>,
}

/// Compute instantaneous Raspberry Pi 4 power breakdown in watts.
///
/// Calibrated against published Pi 4 Model B measurements (Pi Dramble /
/// RasPi.TV / DVFS benchmarks):
/// - Headless idle w/ GbE at 600 MHz (~0.85 V): ~2.5–2.6 W DC (~3.1 W wall)
/// - Forced 1500 MHz idle (~1.20 V): +0.45 W DC over 600 MHz idle
/// - 4-core 100% load at 1500 MHz (~1.20 V, 70 °C): ~6.6–6.8 W DC (~8.2 W wall)
/// - 4-core 100% load at 1800 MHz (~1.30 V, 75 °C): ~8.1–8.4 W DC (~10.0 W wall)
pub fn estimate(inp: &Pi4Input) -> Pi4Estimate {
    const V_REF: f64 = 1.20;
    const F_MIN: f64 = 600.0;
    const F_REF: f64 = 1500.0;

    let mhz = inp.cpu_mhz.clamp(200.0, 2500.0);
    let v = inp.core_v.unwrap_or_else(|| est_core_volts(mhz)).clamp(0.50, 1.60);
    let v_ratio_sq = (v / V_REF) * (v / V_REF);
    let u_cpu = (inp.cpu_pct / 100.0).clamp(0.0, 1.0);

    // Clock-tree + WFI idle scaling above 600 MHz (~0.45 W at 1500 MHz / 1.20 V).
    let cpu_clk_w = 0.45 * v_ratio_sq * ((mhz - F_MIN) / (F_REF - F_MIN)).max(0.0);
    // Active CMOS switching across 4 Cortex-A72 cores (~3.40 W at 100% / 1500 MHz / 1.20 V).
    let cpu_dyn_w = 3.40 * u_cpu * v_ratio_sq * (mhz / F_REF);
    let cpu_w = cpu_clk_w + cpu_dyn_w;

    // VideoCore VI (V3D) active 3D rendering power (~1.50 W at 100% / 1.20 V).
    let gpu_w = inp.v3d_pct.map(|pct| 1.50 * (pct / 100.0).clamp(0.0, 1.0) * v_ratio_sq);

    // Dynamic network TX/RX overhead above idle link power.
    let eth_dyn_w = (inp.eth_kib_s.max(0.0) / 102_400.0 * 0.40).min(0.45);
    let wifi_dyn_w = (inp.wifi_kib_s.max(0.0) / 30_720.0 * 0.60).min(0.75);

    // Subthreshold thermal leakage above ~35 °C (~0.008 W/°C).
    let leak_w = inp.cpu_temp_c.map_or(0.0, |t| 0.008 * (t - 35.0).clamp(0.0, 65.0));

    let dc_w = inp.model.base_watts() + inp.periph.total_base_w() + eth_dyn_w + wifi_dyn_w + cpu_w + gpu_w.unwrap_or(0.0) + leak_w;
    let eff = inp.psu_efficiency.clamp(0.50, 1.0);
    let wall_w = dc_w / eff;

    Pi4Estimate { wall_w, dc_w, cpu_w, gpu_w }
}

// ---------------------------------------------------------------- /dev/vcio client + helper

#[cfg(unix)]
pub mod client {
    use super::super::vcio_raw::{VcioReading, parse_helper_line};
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, RawFd};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Mode {
        None,
        Direct,
        Helper,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Sig {
        dev: u64,
        ino: u64,
        mode: u32,
        size: u64,
        mtime: (i64, i64),
        ctime: (i64, i64),
    }

    fn sig(p: &Path) -> Option<Sig> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(p).ok()?;
        Some(Sig { dev: m.dev(), ino: m.ino(), mode: m.mode(), size: m.size(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) })
    }

    const RETRY_NS: u64 = 60_000_000_000;
    const RESTART_MAX_NS: u64 = 3_600_000_000_000;
    const STABLE_NS: u64 = 600_000_000_000;
    const STOP_MS: u64 = 50;
    pub const NO_HELPER: &str = "vcio restricted; add user to video group or install bedside-vcio with cap_dac_override (see INSTALL.md)";

    fn helper_paths() -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Ok(exe) = std::fs::read_link("/proc/self/exe")
            && let Some(dir) = exe.parent()
        {
            paths.push(dir.join("bedside-vcio"));
        }
        paths.push(PathBuf::from("/usr/local/bin/bedside-vcio"));
        paths
    }

    struct Helper {
        child: Child,
        to: ChildStdin,
        from: ChildStdout,
        pending: Vec<u8>,
        line: Vec<u8>,
    }

    impl Helper {
        fn spawn(path: &Path) -> Option<Helper> {
            let mut child = Command::new(path).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
            let to = child.stdin.take()?;
            let from = child.stdout.take()?;
            Some(Helper { child, to, from, pending: Vec::with_capacity(128), line: Vec::with_capacity(128) })
        }

        fn read_line(&mut self) -> Option<&str> {
            let deadline = crate::sys::mono_ns() + 500_000_000;
            loop {
                if let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
                    self.line.clear();
                    self.line.extend_from_slice(&self.pending[..nl]);
                    let rem = self.pending.len() - (nl + 1);
                    self.pending.copy_within(nl + 1.., 0);
                    self.pending.truncate(rem);
                    let s = std::str::from_utf8(&self.line).ok()?;
                    return Some(s.trim_matches([' ', '\r']));
                }
                if self.pending.len() >= 4096 {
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
                let mut b = [0u8; 256];
                match self.from.read(&mut b) {
                    Ok(0) => return None,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return None,
                    Ok(k) => self.pending.extend_from_slice(&b[..k]),
                }
            }
        }

        fn request(&mut self) -> Option<&str> {
            self.to.write_all(b"v\n").ok()?;
            self.read_line()
        }

        fn stop(mut self) {
            drop(self.to);
            drop(self.from);
            // SAFETY: pid is our own unreaped child.
            unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
            for _ in 0..STOP_MS / 2 {
                if !matches!(self.child.try_wait(), Ok(None)) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            let _ = self.child.kill();
            let _ = std::thread::Builder::new().name("vcio-reap".into()).spawn(move || self.child.wait());
        }
    }

    /// VideoCore mailbox client: direct `/dev/vcio` ioctl when readable
    /// (`video` group), else via the optional `bedside-vcio` helper.
    pub struct Vcio {
        pub mode: Mode,
        pub problem: &'static str,
        fd: RawFd,
        helper: Option<Helper>,
        helper_path: Option<PathBuf>,
        want_helper: bool,
        paths: Vec<PathBuf>,
        sigs: Vec<Option<Sig>>,
        next_check_ns: u64,
        restart_at_ns: Option<u64>,
        backoff_ns: u64,
        started_ns: u64,
    }

    impl Vcio {
        pub fn new_inactive() -> Self {
            Vcio {
                mode: Mode::None,
                problem: "",
                fd: -1,
                helper: None,
                helper_path: None,
                want_helper: false,
                paths: Vec::new(),
                sigs: Vec::new(),
                next_check_ns: 0,
                restart_at_ns: None,
                backoff_ns: RETRY_NS,
                started_ns: 0,
            }
        }

        /// Probe `/dev/vcio` directly, falling back to `bedside-vcio` if
        /// `/dev/vcio` exists but permission is denied.
        #[cfg(target_os = "linux")]
        pub fn new(now_ns: u64) -> Self {
            use super::super::vcio_raw::linux_ioctl;
            let mut v = Self::new_inactive();
            match linux_ioctl::open_vcio() {
                Ok(fd) => {
                    if linux_ioctl::read_vcio(fd).any() {
                        v.fd = fd;
                        v.mode = Mode::Direct;
                        return v;
                    }
                    // SAFETY: fd was just opened.
                    unsafe { libc::close(fd) };
                    return v;
                }
                Err(e) if e == libc::EACCES || e == libc::EPERM => {
                    v.use_helpers(helper_paths(), now_ns);
                    v
                }
                Err(_) => v,
            }
        }

        pub fn use_helpers(&mut self, mut paths: Vec<PathBuf>, now_ns: u64) {
            self.want_helper = true;
            let mut seen = Vec::new();
            paths.retain(|p| {
                let new = !seen.contains(p);
                seen.push(p.clone());
                new
            });
            self.sigs = vec![None; paths.len()];
            self.paths = paths;
            self.next_check_ns = now_ns + RETRY_NS;
            if !self.spawn_helper(now_ns) {
                self.problem = NO_HELPER;
            }
        }

        fn spawn_helper(&mut self, now_ns: u64) -> bool {
            use std::os::unix::fs::PermissionsExt;
            self.sigs = self.paths.iter().map(|p| sig(p)).collect();
            for i in 0..self.paths.len() {
                let p = self.paths[i].clone();
                let executable = std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
                if executable && self.try_helper(&p) {
                    self.started_ns = now_ns;
                    self.problem = "";
                    return true;
                }
            }
            false
        }

        pub fn try_helper(&mut self, path: &Path) -> bool {
            let Some(mut h) = Helper::spawn(path) else { return false };
            let Some(resp) = h.request() else {
                h.stop();
                return false;
            };
            let Some(r) = parse_helper_line(resp) else {
                h.stop();
                return false;
            };
            if !r.any() {
                h.stop();
                return false;
            }
            self.helper = Some(h);
            self.helper_path = Some(path.to_path_buf());
            self.mode = Mode::Helper;
            true
        }

        pub fn retry(&mut self, now_ns: u64) -> bool {
            if !self.want_helper || self.mode != Mode::None || now_ns < self.next_check_ns {
                return false;
            }
            self.next_check_ns = now_ns + RETRY_NS;
            let restart_due = self.restart_at_ns.is_some_and(|t| now_ns >= t);
            let changed = self.paths.iter().zip(&self.sigs).any(|(p, s)| sig(p) != *s);
            if !restart_due && !changed {
                return false;
            }
            if self.spawn_helper(now_ns) {
                self.restart_at_ns = None;
                if let Some(p) = &self.helper_path {
                    crate::elog!("Raspberry Pi vcio: using {}", p.display());
                }
                return true;
            }
            if restart_due {
                self.plan_restart(now_ns);
                self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
            }
            false
        }

        fn helper_died(&mut self, now_ns: u64) {
            if let Some(h) = self.helper.take() {
                h.stop();
            }
            self.mode = Mode::None;
            self.problem = "bedside-vcio helper stopped answering";
            if now_ns.saturating_sub(self.started_ns) >= STABLE_NS {
                self.backoff_ns = RETRY_NS;
            }
            crate::elog!("Raspberry Pi vcio: bedside-vcio stopped answering; restarting within {} s", self.backoff_ns / 1_000_000_000);
            self.plan_restart(now_ns);
            self.backoff_ns = (self.backoff_ns * 2).min(RESTART_MAX_NS);
        }

        fn plan_restart(&mut self, now_ns: u64) {
            self.restart_at_ns = Some(now_ns + self.backoff_ns - RETRY_NS);
        }

        /// Query core rail voltage and PMIC die temperature.
        pub fn read(&mut self, now_ns: u64) -> VcioReading {
            match self.mode {
                Mode::None => VcioReading::default(),
                Mode::Direct => {
                    #[cfg(target_os = "linux")]
                    {
                        super::super::vcio_raw::linux_ioctl::read_vcio(self.fd)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = now_ns;
                        VcioReading::default()
                    }
                }
                Mode::Helper => {
                    let Some(resp) = self.helper.as_mut().and_then(Helper::request) else {
                        self.helper_died(now_ns);
                        return VcioReading::default();
                    };
                    parse_helper_line(resp).unwrap_or_default()
                }
            }
        }
    }

    impl Drop for Vcio {
        fn drop(&mut self) {
            if let Some(h) = self.helper.take() {
                h.stop();
            }
            if self.fd >= 0 {
                // SAFETY: fd is owned by self.
                unsafe { libc::close(self.fd) };
                self.fd = -1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_only_pi4_family_boards() {
        assert_eq!(parse_pi4_model("Raspberry Pi 4 Model B Rev 1.2"), Some(Pi4Model::ModelB));
        assert_eq!(parse_pi4_model("Raspberry Pi 4 Model B Rev 1.5"), Some(Pi4Model::ModelB));
        assert_eq!(parse_pi4_model("Raspberry Pi 400 Rev 1.0"), Some(Pi4Model::Pi400));
        assert_eq!(parse_pi4_model("Raspberry Pi Compute Module 4 Rev 1.1"), Some(Pi4Model::Cm4));
        assert_eq!(parse_pi4_model("Raspberry Pi 5 Model B Rev 1.0"), None);
        assert_eq!(parse_pi4_model("Raspberry Pi 3 Model B Plus Rev 1.3"), None);
        assert_eq!(parse_pi4_model("NVIDIA Jetson AGX Orin Developer Kit"), None);
    }

    #[test]
    fn dvfs_voltage_curve_interpolates_and_clamps() {
        assert!((est_core_volts(600.0) - 0.85).abs() < 1e-9);
        assert!((est_core_volts(300.0) - 0.85).abs() < 1e-9);
        assert!((est_core_volts(1500.0) - 1.20).abs() < 1e-9);
        assert!((est_core_volts(1800.0) - 1.30).abs() < 1e-9);
        assert!((est_core_volts(1350.0) - 1.12).abs() < 1e-9);
        assert!((est_core_volts(2500.0) - 1.38).abs() < 1e-9);
    }

    #[test]
    fn power_model_matches_empirical_pi4_benchmarks() {
        let periph = PeriphState { eth_base_w: 0.50, wifi_base_w: 0.0, bt_w: 0.15, hdmi_w: 0.0, hdmi_count: 0 };

        // Headless Pi 4B idle at 600 MHz w/ GbE + BT: ~2.6 W DC, ~3.2 W AC wall
        let idle = estimate(&Pi4Input {
            model: Pi4Model::ModelB,
            cpu_pct: 0.4,
            cpu_mhz: 600.0,
            core_v: None,
            v3d_pct: Some(0.0),
            cpu_temp_c: Some(36.0),
            periph,
            eth_kib_s: 2.0,
            wifi_kib_s: 0.0,
            psu_efficiency: DEFAULT_PSU_EFFICIENCY,
        });
        assert!((2.5..=2.8).contains(&idle.dc_w), "idle dc={:.2}", idle.dc_w);
        assert!((3.0..=3.5).contains(&idle.wall_w), "idle wall={:.2}", idle.wall_w);
        assert!(idle.cpu_w < 0.05);
        assert_eq!(idle.gpu_w, Some(0.0));

        // Forced 1500 MHz idle adds ~0.45 W clock-tree penalty over 600 MHz idle
        let idle_1500 = estimate(&Pi4Input {
            model: Pi4Model::ModelB,
            cpu_pct: 0.0,
            cpu_mhz: 1500.0,
            core_v: Some(1.20),
            v3d_pct: Some(0.0),
            cpu_temp_c: Some(36.0),
            periph,
            eth_kib_s: 0.0,
            wifi_kib_s: 0.0,
            psu_efficiency: DEFAULT_PSU_EFFICIENCY,
        });
        assert!(((idle_1500.dc_w - idle.dc_w) - 0.45).abs() < 0.05);

        // Full 4-core CPU burn at 1500 MHz / 1.20 V / 70 C: ~6.6-6.9 W DC
        let full = estimate(&Pi4Input {
            model: Pi4Model::ModelB,
            cpu_pct: 100.0,
            cpu_mhz: 1500.0,
            core_v: Some(1.20),
            v3d_pct: Some(0.0),
            cpu_temp_c: Some(70.0),
            periph,
            eth_kib_s: 0.0,
            wifi_kib_s: 0.0,
            psu_efficiency: DEFAULT_PSU_EFFICIENCY,
        });
        assert!((6.4..=7.1).contains(&full.dc_w), "full dc={:.2}", full.dc_w);
        assert!((3.8..=4.0).contains(&full.cpu_w), "full cpu={:.2}", full.cpu_w);

        // Overclocked 1800 MHz / 1.30 V 4-core burn: ~8.1-8.6 W DC
        let oc = estimate(&Pi4Input {
            model: Pi4Model::ModelB,
            cpu_pct: 100.0,
            cpu_mhz: 1800.0,
            core_v: Some(1.30),
            v3d_pct: Some(0.0),
            cpu_temp_c: Some(75.0),
            periph,
            eth_kib_s: 0.0,
            wifi_kib_s: 0.0,
            psu_efficiency: DEFAULT_PSU_EFFICIENCY,
        });
        assert!((8.0..=8.8).contains(&oc.dc_w), "oc dc={:.2}", oc.dc_w);

        // Active V3D adds ~1.5 W at 100% / 1.20 V
        let gpu = estimate(&Pi4Input {
            model: Pi4Model::ModelB,
            cpu_pct: 25.0,
            cpu_mhz: 1500.0,
            core_v: Some(1.20),
            v3d_pct: Some(100.0),
            cpu_temp_c: Some(60.0),
            periph,
            eth_kib_s: 0.0,
            wifi_kib_s: 0.0,
            psu_efficiency: DEFAULT_PSU_EFFICIENCY,
        });
        assert!((gpu.gpu_w.unwrap() - 1.50).abs() < 1e-6);
    }

    #[test]
    fn probes_peripherals_from_sysfs_fixture() {
        let tmp = crate::store::TmpDir::new("pi4-periph");
        let put = |rel: &str, body: &str| {
            let p = tmp.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        put("class/net/eth0/carrier", "1\n");
        put("class/net/eth0/speed", "1000\n");
        put("class/net/wlan0/operstate", "down\n");
        std::fs::create_dir_all(tmp.0.join("class/bluetooth/hci0")).unwrap();
        put("class/rfkill/rfkill0/type", "bluetooth\n");
        put("class/rfkill/rfkill0/soft", "0\n");
        put("class/rfkill/rfkill0/hard", "0\n");
        put("class/drm/card1-HDMI-A-1/status", "connected\n");
        put("class/drm/card1-HDMI-A-2/status", "disconnected\n");

        let p = probe_peripherals_in(&tmp.0);
        assert_eq!(p.eth_base_w, 0.50);
        assert_eq!(p.wifi_base_w, 0.0);
        assert_eq!(p.bt_w, 0.15);
        assert_eq!(p.hdmi_count, 1);
        assert!((p.hdmi_w - 0.35).abs() < 1e-9);

        // Soft-blocking Bluetooth removes BT power; bringing wlan0 up adds 0.25 W.
        put("class/rfkill/rfkill0/soft", "1\n");
        put("class/net/wlan0/operstate", "up\n");
        let p2 = probe_peripherals_in(&tmp.0);
        assert_eq!(p2.bt_w, 0.0);
        assert_eq!(p2.wifi_base_w, 0.25);
    }

    #[cfg(unix)]
    #[test]
    fn vcio_helper_protocol_retry_and_clean_shutdown() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::store::TmpDir::new("vcio-helper");
        let script = tmp.0.join("fake-vcio");
        std::fs::write(&script, "#!/bin/sh\n[ \"$1\" = probe ] && exit 0\nwhile read -r line; do\n  echo \"v1 850 41200\"\ndone\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Wait for script to be executable without ETXTBSY.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::process::Command::new(&script).arg("probe").status().is_err() && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let mut v = client::Vcio::new_inactive();
        assert!(v.try_helper(&script));
        assert_eq!(v.mode, client::Mode::Helper);
        let r = v.read(1_000_000_000);
        assert_eq!(r.core_mv, Some(850));
        assert_eq!(r.pmic_mc, Some(41200));
        assert!((r.core_volts().unwrap() - 0.85).abs() < 1e-9);
        assert!((r.pmic_celsius().unwrap() - 41.2).abs() < 1e-9);
        drop(v);
    }
}

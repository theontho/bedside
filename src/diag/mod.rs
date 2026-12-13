//! `bedside report-issue`: collect a safe-to-share diagnostic bundle covering
//! build/platform identity, daemon/service/helper/config state, observed
//! metrics & missing-metric analysis, raw hardware/driver probes, and recent
//! daemon logs.

pub mod analyze;
pub mod probe;
pub mod redact;
pub mod render;

use crate::codec::MISSING;
use crate::collect::Collector;
use crate::config::Config;
use crate::proto::{self, ConnError, resp};
use crate::series::{Registry, Sample};
use crate::sys;
use analyze::Finding;
use probe::HardwareProbe;
use redact::Redactor;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const DEFAULT_LOG_LINES: usize = 100;
/// Maximum tail bytes read from a log file so giant logs stay bounded.
const MAX_LOG_READ_BYTES: u64 = 512 * 1024;
/// Maximum output bytes captured from any single bounded subprocess.
const MAX_CMD_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DaemonState {
    Running,
    #[default]
    Unreachable,
    VersionMismatch,
    AuthFailed,
}

#[derive(Clone, Debug, Default)]
pub struct BuildInfo {
    pub version: String,
    pub dev: bool,
    pub dev_label: Option<String>,
    pub git_commit: Option<String>,
    pub features_enabled: Vec<String>,
    pub features_disabled: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PlatformInfo {
    pub os: String,
    pub arch: String,
    pub distro: Option<String>,
    pub kernel: Option<String>,
    pub cpu_model: Option<String>,
    pub physical_cores: Option<u32>,
    pub logical_cores: Option<u32>,
    pub board_identity: Option<String>,
    pub device_tree_model: Option<String>,
    pub device_tree_compatible: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DaemonReport {
    pub state: DaemonState,
    pub endpoint: String,
    pub version: Option<String>,
    pub proto: Option<u32>,
    pub error: Option<String>,
    pub storage_summary: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ServiceReport {
    pub summary: String,
    pub details: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct HelperReport {
    pub summary: String,
    pub details: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ConfigReport {
    pub path: String,
    pub warnings: Vec<String>,
    pub redacted_toml: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SampleEntry {
    pub name: String,
    pub value: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct SensorEntry {
    pub group: String,
    pub label: String,
    pub unit: String,
    pub value: String,
    pub max: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct MetricsReport {
    pub source: String,
    pub sample_timestamp: Option<i64>,
    pub info: Vec<(String, String)>,
    pub series: Vec<String>,
    pub sample: Vec<SampleEntry>,
    pub sensors: Vec<SensorEntry>,
}

#[derive(Clone, Debug, Default)]
pub struct LogReport {
    pub source: String,
    pub requested_lines: usize,
    pub note: Option<String>,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Bundle {
    pub generated_utc: String,
    pub redacted: bool,
    pub target_remote: bool,
    pub target_label: String,
    pub build: BuildInfo,
    pub platform: PlatformInfo,
    pub daemon: DaemonReport,
    pub service: ServiceReport,
    pub helper: HelperReport,
    pub config: ConfigReport,
    pub metrics: MetricsReport,
    pub hardware: HardwareProbe,
    pub logs: LogReport,
    pub findings: Vec<Finding>,
}

/// CLI entry point for `bedside report-issue`.
pub fn run(cfg: &Config, host: Option<&str>, output: Option<&str>, as_json: bool, logs_n: usize, no_redact: bool) -> io::Result<()> {
    let bundle = collect(cfg, host, logs_n, !no_redact);
    let rendered = if as_json { render::render_json(&bundle) } else { render::render_markdown(&bundle) };
    if let Some(path_str) = output {
        let p = Path::new(path_str);
        if let Some(parent) = p.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(p, rendered.as_bytes())?;
        let summary = render::render_terminal_summary(&bundle, Some(p));
        write_stdout(&summary)?;
    } else {
        write_stdout(&rendered)?;
        let summary = render::render_terminal_summary(&bundle, None);
        let _ = io::stderr().write_all(summary.as_bytes());
    }
    Ok(())
}

fn write_stdout(s: &str) -> io::Result<()> {
    let mut o = io::stdout().lock();
    match o.write_all(s.as_bytes()).and_then(|_| o.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

/// Collect the complete diagnostic bundle (strictly read-only, bounded timeouts).
pub fn collect(cfg: &Config, host: Option<&str>, logs_n: usize, redact_pii: bool) -> Bundle {
    let mut redactor = Redactor::from_env_and_config(redact_pii, cfg, host);

    // Pre-read raw config text so any hostnames declared there are registered in the redactor
    // before we redact logs, INFO frames, or errors.
    let raw_cfg = if !cfg.config_path.as_os_str().is_empty() { fs::read_to_string(&cfg.config_path).ok() } else { None };
    if let Some(raw) = &raw_cfg {
        for h in redact::extract_config_hosts(raw) {
            redactor.add_host(&h);
        }
    }

    let target_remote = host.is_some();
    let (daemon_raw, metrics_raw) = collect_daemon_and_metrics(cfg, host, &mut redactor);

    // Hardware probes: local host only (for remote --host, explain clearly and collect local client build/platform).
    let hardware_raw = if target_remote {
        HardwareProbe {
            skipped_reason: Some(
                "Skipped raw hardware probes because `--host` targets a remote daemon; run `bedside report-issue` directly on that host for sysfs/SMC/driver probes and daemon logs."
                    .to_string(),
            ),
            ..Default::default()
        }
    } else {
        probe::probe_live()
    };
    let hardware = redact_hardware(hardware_raw, &redactor);

    let build = collect_build_info();
    let platform = redact_platform(collect_platform_info(&hardware, &metrics_raw, target_remote), &redactor);
    let service = if target_remote {
        ServiceReport { summary: "skipped (remote --host target)".to_string(), details: Vec::new() }
    } else {
        collect_service_status(cfg, &redactor)
    };
    let helper = if target_remote {
        HelperReport { summary: "skipped (remote --host target)".to_string(), details: Vec::new() }
    } else {
        collect_helper_status(&hardware, &redactor)
    };
    let config = collect_config_report(cfg, raw_cfg.as_deref(), &redactor);
    let logs = if target_remote {
        LogReport {
            source: "remote".to_string(),
            requested_lines: logs_n,
            note: Some("skipped (remote --host target; run on the target host for daemon logs)".to_string()),
            lines: Vec::new(),
        }
    } else {
        collect_logs(logs_n, &redactor)
    };

    // Apply redaction to daemon, metrics, and target label.
    let daemon = redact_daemon(daemon_raw, &redactor);
    let metrics = redact_metrics(metrics_raw, &redactor);
    let target_label = match host {
        Some(h) if redact_pii => {
            let _ = h;
            "<redacted-host>".to_string()
        }
        Some(h) => redactor.text(h),
        None => "local".to_string(),
    };

    let mut bundle = Bundle {
        generated_utc: fmt_utc(sys::now()),
        redacted: redact_pii,
        target_remote,
        target_label,
        build,
        platform,
        daemon,
        service,
        helper,
        config,
        metrics,
        hardware,
        logs,
        findings: Vec::new(),
    };
    bundle.findings = analyze::analyze(&bundle);
    bundle
}

fn collect_build_info() -> BuildInfo {
    let mut enabled = Vec::new();
    let mut disabled = Vec::new();
    for (name, on) in crate::features::ALL {
        if on {
            enabled.push(name.to_string());
        } else {
            disabled.push(name.to_string());
        }
    }
    let git_commit = (!sys::BUILD_SHA.is_empty()).then(|| sys::BUILD_SHA.to_string());
    BuildInfo {
        version: sys::BUILD.version_text(),
        dev: sys::BUILD.dev,
        dev_label: sys::BUILD.label().map(str::to_string),
        git_commit,
        features_enabled: enabled,
        features_disabled: disabled,
    }
}

fn collect_platform_info(hw: &HardwareProbe, metrics: &MetricsReport, target_remote: bool) -> PlatformInfo {
    let mut info = PlatformInfo { os: std::env::consts::OS.to_string(), arch: std::env::consts::ARCH.to_string(), ..Default::default() };

    if let Some(lp) = &hw.linux {
        let root = probe::SysRoot::live();
        info.distro = probe::read_linux_distro(&root);
        info.kernel = probe::read_linux_kernel(&root);
        let (cpu, logical, phys) = probe::read_linux_cpuinfo(&root);
        info.cpu_model = cpu;
        info.logical_cores = logical;
        info.physical_cores = phys;
        if !lp.dmi.is_empty() {
            let parts: Vec<&str> = [lp.dmi.sys_vendor.as_deref(), lp.dmi.product_name.as_deref(), lp.dmi.board_vendor.as_deref(), lp.dmi.board_name.as_deref()]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect();
            if !parts.is_empty() {
                info.board_identity = Some(parts.join(" / "));
            }
        }
        info.device_tree_model = lp.device_tree.model.clone();
        info.device_tree_compatible = lp.device_tree.compatible.clone();
    } else if let Some(mp) = &hw.macos {
        info.distro = match (&mp.os_product, &mp.os_version, &mp.os_build) {
            (Some(p), Some(v), Some(b)) => Some(format!("{p} {v} ({b})")),
            (Some(p), Some(v), None) => Some(format!("{p} {v}")),
            _ => None,
        };
        info.kernel = mp.kernel_release.clone();
        info.cpu_model = mp.chip.clone();
        info.physical_cores = mp.physical_cores;
        info.logical_cores = mp.logical_cores;
        info.board_identity = mp.model.clone();
    } else if let Some(wp) = &hw.windows {
        info.distro = wp.os_version.clone();
        info.cpu_model = wp.cpu_model.clone();
        info.logical_cores = wp.logical_cores;
    } else if target_remote {
        // Basic local client context when diagnosing a remote host.
        #[cfg(target_os = "linux")]
        {
            let root = probe::SysRoot::live();
            info.distro = probe::read_linux_distro(&root);
            info.kernel = probe::read_linux_kernel(&root);
            let (cpu, logical, phys) = probe::read_linux_cpuinfo(&root);
            info.cpu_model = cpu;
            info.logical_cores = logical;
            info.physical_cores = phys;
        }
        #[cfg(target_os = "macos")]
        {
            info.distro = run_cmd_bounded("sw_vers", &["-productVersion"], Duration::from_secs(2))
                .ok()
                .filter(|o| o.success)
                .map(|o| format!("macOS {}", o.stdout.trim()));
            info.kernel = run_cmd_bounded("uname", &["-r"], Duration::from_secs(2)).ok().filter(|o| o.success).map(|o| o.stdout.trim().to_string());
        }
    }

    // Fill any missing CPU/core details from local INFO when not remote.
    if !target_remote {
        let get = |k: &str| metrics.info.iter().find(|(ik, _)| ik == k).map(|(_, v)| v.clone());
        if info.cpu_model.is_none() {
            info.cpu_model = get("cpu");
        }
        if info.logical_cores.is_none() {
            info.logical_cores = get("cores").and_then(|s| s.parse::<u32>().ok());
        }
        if info.physical_cores.is_none() {
            info.physical_cores = get("pcores").and_then(|s| s.parse::<u32>().ok());
        }
    }
    info
}

fn host_of<'a>(cfg: &'a Config, host: Option<&'a str>) -> (&'a str, &'a str) {
    match host {
        Some(h) => cfg.hosts.iter().find(|x| x.name == h).map_or((h, ""), |x| (x.addr.as_str(), x.token.as_str())),
        None => (cfg.socket.as_str(), ""),
    }
}

fn collect_daemon_and_metrics(cfg: &Config, host: Option<&str>, redactor: &mut Redactor) -> (DaemonReport, MetricsReport) {
    let (addr, token) = host_of(cfg, host);
    let mut daemon = DaemonReport {
        state: DaemonState::Unreachable,
        endpoint: addr.to_string(),
        version: None,
        proto: None,
        error: None,
        storage_summary: if host.is_none() { local_storage_summary(cfg) } else { None },
    };

    match crate::auth::open_timeout(addr, token, 4000) {
        Ok(mut cn) => {
            let mut b = Vec::new();
            proto::empty_frame(&mut b, proto::req::INFO);
            let info_bytes = match cn.request(&b, resp::INFO, proto::ms(3000)) {
                Ok(bytes) => bytes,
                Err(e) => {
                    daemon.state = DaemonState::Unreachable;
                    daemon.error = Some(format!("INFO request failed: {}", proto::why(&e)));
                    return if host.is_none() {
                        (daemon, collect_local_in_process_metrics())
                    } else {
                        (daemon, MetricsReport { source: "unavailable".into(), ..Default::default() })
                    };
                }
            };
            daemon.state = DaemonState::Running;
            let parsed_info = proto::info::Info::parse(&info_bytes);
            if let Some(h) = parsed_info.host() {
                redactor.add_host(h);
            }
            daemon.version = parsed_info.version().map(str::to_string);
            daemon.proto = parsed_info.proto();

            let mut sensors = Vec::new();
            if parsed_info.serves_sensors() {
                b.clear();
                proto::empty_frame(&mut b, proto::req::SENSORS);
                if let Ok(sb) = cn.request(&b, resp::SENSORS, proto::ms(4000))
                    && let Ok(parsed) = proto::sensors::parse(&sb)
                {
                    sensors = parsed.readings.into_iter().map(sensor_entry_from_proto).collect();
                }
            }

            // Subscribe briefly to obtain DIRECTORY + one live SAMPLE snapshot.
            b.clear();
            proto::empty_frame(&mut b, proto::req::SUBSCRIBE);
            let mut series = Vec::new();
            let mut sample = Vec::new();
            let mut sample_ts = None;
            if cn.send(&b).is_ok()
                && let Ok(dir_bytes) = cn.await_frame(resp::DIRECTORY, proto::ms(3000))
                && let Ok(dir) = proto::decode_directory(&dir_bytes)
            {
                series = dir.series.iter().map(|(n, _)| n.clone()).collect();
                if let Ok(smp_bytes) = cn.await_frame(resp::LIVE, proto::ms(3000)) {
                    let mut vals = Vec::new();
                    if let Ok(lt) = proto::decode_live(&smp_bytes, &mut vals) {
                        sample_ts = Some(lt.secs);
                        for ((name, scale), raw) in dir.series.iter().zip(vals.iter().copied()) {
                            let value = if raw == proto::NONE { None } else { Some(raw as f64 / (*scale).max(1) as f64) };
                            sample.push(SampleEntry { name: name.clone(), value });
                        }
                    }
                }
            }

            let info_pairs = parsed_info.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let metrics = MetricsReport {
                source: if host.is_some() { "remote-daemon".into() } else { "daemon".into() },
                sample_timestamp: sample_ts,
                info: info_pairs,
                series,
                sample,
                sensors,
            };
            (daemon, metrics)
        }
        Err(e) => {
            match &e {
                ConnError::Version { .. } => {
                    daemon.state = DaemonState::VersionMismatch;
                }
                ConnError::Auth(_) => {
                    daemon.state = DaemonState::AuthFailed;
                }
                _ => {
                    daemon.state = DaemonState::Unreachable;
                }
            }
            daemon.error = Some(proto::conn_why(&e));
            // When diagnosing the local machine without a running daemon, collect an in-process snapshot.
            if host.is_none() {
                let fallback = collect_local_in_process_metrics();
                (daemon, fallback)
            } else {
                (daemon, MetricsReport { source: "unavailable".into(), ..Default::default() })
            }
        }
    }
}

fn collect_local_in_process_metrics() -> MetricsReport {
    let mut reg = Registry::new();
    let Ok(mut col) = Collector::new(&mut reg) else {
        return MetricsReport { source: "local-fallback-failed".into(), ..Default::default() };
    };
    let mut s = Sample::new();
    s.reset(reg.count(), sys::now());
    col.sample(&mut reg, &mut s);
    // Brief pause then second sample so delta-based counters (CPU%, RAPL/IOReport power, net/disk rates) populate.
    std::thread::sleep(Duration::from_millis(150));
    s.reset(reg.count(), sys::now());
    col.sample(&mut reg, &mut s);

    let mut ib = format!("host={}\nsource=local-fallback\n", sys::hostname());
    col.info(&mut ib);
    let parsed_info = proto::info::Info::parse(ib.as_bytes());
    let info_pairs: Vec<(String, String)> = parsed_info.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();

    let mut series = Vec::with_capacity(reg.count());
    let mut sample = Vec::with_capacity(reg.count());
    for id in 0..reg.count() {
        let meta = reg.get(id as u32);
        series.push(meta.name.clone());
        let raw = s.get(id as u32);
        let value = if raw == MISSING { None } else { Some(raw as f64 / meta.scale.max(1) as f64) };
        sample.push(SampleEntry { name: meta.name.clone(), value });
    }

    let mut sb = format!("t={}\n\n", s.t);
    col.sensor_list(&reg, &s, &mut sb);
    let sensors = proto::sensors::parse(sb.as_bytes()).map(|ps| ps.readings.into_iter().map(sensor_entry_from_proto).collect()).unwrap_or_default();

    MetricsReport { source: "local-fallback".into(), sample_timestamp: Some(s.t), info: info_pairs, series, sample, sensors }
}

fn sensor_entry_from_proto(r: proto::sensors::Reading) -> SensorEntry {
    let value = match r.value {
        proto::sensors::Value::Number(v) => format!("{v:.2}"),
        proto::sensors::Value::Text(t) => t,
    };
    SensorEntry { group: r.group.name().to_string(), label: r.label, unit: r.unit.name().to_string(), value, max: r.max }
}

fn local_storage_summary(cfg: &Config) -> Option<String> {
    let mut parts = vec![format!("data={}", cfg.data_dir.display())];
    if let Some(w) = sys::file_size(cfg.data_dir.join("wal")) {
        parts.push(format!("wal={}", crate::textfmt::human_bytes(w as f64)));
    }
    if !cfg!(feature = "storage") {
        parts.push("built-without-storage".into());
    }
    Some(parts.join(", "))
}

fn collect_service_status(cfg: &Config, redactor: &Redactor) -> ServiceReport {
    let mut details = Vec::new();
    let summary = if sys::IS_LINUX {
        let active = run_cmd_bounded("systemctl", &["--user", "is-active", crate::service::UNIT], Duration::from_secs(2))
            .ok()
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into());
        let enabled = run_cmd_bounded("systemctl", &["--user", "is-enabled", crate::service::UNIT], Duration::from_secs(2))
            .ok()
            .map(|o| o.stdout.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "not installed".into());
        let unit_dir = sys::getenv("XDG_CONFIG_HOME")
            .map(|x| PathBuf::from(x).join("systemd/user"))
            .unwrap_or_else(|| PathBuf::from(sys::home()).join(".config/systemd/user"));
        let unit_path = unit_dir.join(crate::service::UNIT);
        details.push(format!("unit_file={} exists={}", redactor.text(&unit_path.display().to_string()), unit_path.exists()));
        format!("{}: {active} ({enabled})", crate::service::UNIT)
    } else if sys::IS_MACOS {
        let target = format!("gui/{}/{}", sys::uid(), crate::service::LABEL);
        let state = match run_cmd_bounded("launchctl", &["print", &target], Duration::from_secs(2)) {
            Ok(o) if o.success => o.stdout.lines().find_map(|l| l.trim().strip_prefix("state = ")).unwrap_or("loaded").to_string(),
            Ok(_) => "not loaded".into(),
            Err(e) => format!("launchctl error: {e}"),
        };
        let plist = PathBuf::from(sys::home()).join(format!("Library/LaunchAgents/{}.plist", crate::service::LABEL));
        let installed = if plist.exists() { "installed" } else { "not installed" };
        details.push(format!("plist={} exists={}", redactor.text(&plist.display().to_string()), plist.exists()));
        format!("{}: {state} ({installed})", crate::service::LABEL)
    } else {
        let state = match run_cmd_bounded("schtasks", &["/Query", "/TN", crate::service::TASK, "/FO", "LIST"], Duration::from_secs(3)) {
            Ok(o) if o.success => {
                o.stdout.lines().find_map(|l| l.strip_prefix("Status:")).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("installed").to_string()
            }
            Ok(_) => "not installed".into(),
            Err(e) => format!("schtasks error: {e}"),
        };
        format!("task {}: {state}", crate::service::TASK)
    };
    let _ = cfg;
    ServiceReport { summary: redactor.text(&summary), details }
}

fn collect_helper_status(hw: &HardwareProbe, redactor: &Redactor) -> HelperReport {
    if sys::IS_LINUX {
        collect_linux_rapl_helper(redactor)
    } else if sys::IS_MACOS {
        if let Some(mp) = &hw.macos {
            let summary = if mp.helper_active {
                format!("{} active ({})", crate::service::HELPER_LABEL, redactor.text(&mp.helper_socket))
            } else {
                format!("{} not running (optional)", crate::service::HELPER_LABEL)
            };
            let details = vec![
                format!("socket={} exists={} active={}", redactor.text(&mp.helper_socket), mp.helper_socket_exists, mp.helper_active),
                format!("launchdaemon_plist=/Library/LaunchDaemons/{}.plist exists={}", crate::service::HELPER_LABEL, mp.helper_plist_exists),
            ];
            HelperReport { summary, details }
        } else {
            HelperReport { summary: "macos-helper not probed".into(), details: Vec::new() }
        }
    } else {
        HelperReport { summary: "no privileged helper used on Windows".into(), details: Vec::new() }
    }
}

fn collect_linux_rapl_helper(redactor: &Redactor) -> HelperReport {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("bedside-rapl"));
    }
    for p in ["/usr/local/bin/bedside-rapl", "/usr/bin/bedside-rapl"] {
        let pb = PathBuf::from(p);
        if !candidates.contains(&pb) {
            candidates.push(pb);
        }
    }
    let mut details = Vec::new();
    let mut found_summary = None;
    for p in candidates {
        let disp = redactor.text(&p.display().to_string());
        if !p.exists() {
            details.push(format!("{disp}: absent"));
            continue;
        }
        let mode = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                fs::metadata(&p).ok().map(|m| format!("{:04o}", m.mode() & 0o7777)).unwrap_or_else(|| "?".into())
            }
            #[cfg(not(unix))]
            {
                "?".to_string()
            }
        };
        let caps = linux_file_caps(&p);
        details.push(format!("{disp}: present (mode={mode}, caps={caps})"));
        if found_summary.is_none() {
            found_summary = Some(format!("bedside-rapl found at {disp} (caps={caps})"));
        }
    }
    let summary = found_summary.unwrap_or_else(|| "bedside-rapl not found (optional; needed only if RAPL is root-only)".into());
    HelperReport { summary, details }
}

fn linux_file_caps(path: &Path) -> String {
    let p_str = path.to_string_lossy();
    if let Ok(out) = run_cmd_bounded("getcap", &[p_str.as_ref()], Duration::from_secs(2))
        && out.success
    {
        let line = out.stdout.trim();
        if line.is_empty() {
            return "none".into();
        }
        if let Some((_, caps)) = line.split_once(" = ") {
            return caps.trim().to_string();
        }
        if let Some((_, caps)) = line.split_once(' ') {
            return caps.trim().to_string();
        }
        return line.to_string();
    }
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        if let Ok(cp) = CString::new(path.as_os_str().as_encoded_bytes()) {
            let mut buf = [0u8; 64];
            // SAFETY: valid NUL-terminated path and xattr name; bounded buffer.
            let n = unsafe { libc::getxattr(cp.as_ptr(), c"security.capability".as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 20 {
                let magic = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
                let perm0 = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let eff = (magic & 1) != 0;
                let mut names = Vec::new();
                if (perm0 & (1 << 2)) != 0 {
                    names.push("cap_dac_read_search");
                }
                if (perm0 & (1 << 17)) != 0 {
                    names.push("cap_sys_rawio");
                }
                if !names.is_empty() {
                    return format!("{}={}", names.join(","), if eff { "ep" } else { "p" });
                }
                return format!("xattr(perm0=0x{perm0:x})");
            }
            return "none".into();
        }
    }
    "unknown (getcap unavailable)".into()
}

fn collect_config_report(cfg: &Config, raw: Option<&str>, redactor: &Redactor) -> ConfigReport {
    let path_str = if cfg.config_path.as_os_str().is_empty() { "<default>".to_string() } else { redactor.text(&cfg.config_path.display().to_string()) };
    let warnings = cfg.warnings.iter().map(|w| redactor.text(w)).collect();
    let redacted_toml = raw.map(|t| redactor.config_toml(t));
    ConfigReport { path: path_str, warnings, redacted_toml }
}

fn collect_logs(logs_n: usize, redactor: &Redactor) -> LogReport {
    if logs_n == 0 {
        return LogReport { source: "disabled".into(), requested_lines: 0, note: Some("skipped (--logs 0)".into()), lines: Vec::new() };
    }
    if sys::IS_MACOS {
        let log_path = PathBuf::from(sys::home()).join("Library/Logs/bedside.log");
        return read_log_file_tail(&log_path, logs_n, redactor);
    }
    if sys::IS_WINDOWS {
        let log_path = crate::config::state_home().join(crate::config::APP).join("bedside.log");
        return read_log_file_tail(&log_path, logs_n, redactor);
    }
    // Linux: try journalctl --user -u bedside.service first, then fallback to state log file.
    let n_str = logs_n.to_string();
    let j_args = ["--user", "-u", crate::service::UNIT, "-n", &n_str, "--no-pager", "--output=short-iso"];
    match run_cmd_bounded("journalctl", &j_args, Duration::from_secs(3)) {
        Ok(out) if out.success => {
            let lines: Vec<String> =
                out.stdout.lines().filter(|l| !l.trim().is_empty() && !l.starts_with("-- No entries --")).map(|l| redactor.log_line(l)).collect();
            if !lines.is_empty() {
                return LogReport { source: format!("journalctl --user -u {}", crate::service::UNIT), requested_lines: logs_n, note: None, lines };
            }
        }
        _ => {}
    }
    let fallback = crate::config::state_home().join(crate::config::APP).join("bedside.log");
    if fallback.exists() {
        return read_log_file_tail(&fallback, logs_n, redactor);
    }
    LogReport {
        source: format!("journalctl --user -u {}", crate::service::UNIT),
        requested_lines: logs_n,
        note: Some("no journal entries or fallback log file found".into()),
        lines: Vec::new(),
    }
}

/// Read the last `logs_n` lines of `path` safely (bounded to [`MAX_LOG_READ_BYTES`]).
pub fn read_log_file_tail(path: &Path, logs_n: usize, redactor: &Redactor) -> LogReport {
    let source = redactor.text(&path.display().to_string());
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return LogReport { source, requested_lines: logs_n, note: Some("log file does not exist".into()), lines: Vec::new() };
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return LogReport { source, requested_lines: logs_n, note: Some("permission denied (EACCES)".into()), lines: Vec::new() };
        }
        Err(e) => {
            return LogReport { source, requested_lines: logs_n, note: Some(redactor.text(&format!("cannot read log: {e}"))), lines: Vec::new() };
        }
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(MAX_LOG_READ_BYTES);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    if let Err(e) = f.take(MAX_LOG_READ_BYTES).read_to_end(&mut buf) {
        return LogReport { source, requested_lines: logs_n, note: Some(redactor.text(&format!("read error: {e}"))), lines: Vec::new() };
    }
    let text = String::from_utf8_lossy(&buf);
    let mut all: Vec<&str> = text.lines().collect();
    // If we seeked into the middle of a line, drop the partial leading fragment.
    if start > 0 && !all.is_empty() {
        all.remove(0);
    }
    let keep = all.len().saturating_sub(logs_n);
    let lines: Vec<String> = all[keep..].iter().map(|l| redactor.log_line(l)).collect();
    LogReport { source, requested_lines: logs_n, note: if lines.is_empty() { Some("log file is empty".into()) } else { None }, lines }
}

fn redact_daemon(mut d: DaemonReport, r: &Redactor) -> DaemonReport {
    d.endpoint = r.text(&d.endpoint);
    d.error = d.error.map(|e| r.text(&e));
    d.storage_summary = d.storage_summary.map(|s| r.text(&s));
    d
}

fn redact_platform(mut p: PlatformInfo, r: &Redactor) -> PlatformInfo {
    p.distro = p.distro.map(|s| r.text(&s));
    p.kernel = p.kernel.map(|s| r.text(&s));
    p.cpu_model = p.cpu_model.map(|s| r.text(&s));
    p.board_identity = p.board_identity.map(|s| r.text(&s));
    p.device_tree_model = p.device_tree_model.map(|s| r.text(&s));
    p.device_tree_compatible = p.device_tree_compatible.into_iter().map(|s| r.text(&s)).collect();
    p
}

fn redact_read_val(v: probe::ReadVal, r: &Redactor) -> probe::ReadVal {
    match v {
        probe::ReadVal::Ok(s) => probe::ReadVal::Ok(r.text(&s)),
        probe::ReadVal::Error(s) => probe::ReadVal::Error(r.text(&s)),
        other => other,
    }
}

fn redact_nvidia_smi(mut smi: probe::NvidiaSmiProbe, r: &Redactor) -> probe::NvidiaSmiProbe {
    smi.error = smi.error.map(|e| r.text(&e));
    for g in &mut smi.gpus {
        g.name = r.text(&g.name);
        g.util_gpu = r.text(&g.util_gpu);
        g.temp_gpu = r.text(&g.temp_gpu);
        g.power_draw = r.text(&g.power_draw);
        g.mem_used = r.text(&g.mem_used);
        g.mem_total = r.text(&g.mem_total);
    }
    smi
}

pub(crate) fn redact_hardware(mut hw: HardwareProbe, r: &Redactor) -> HardwareProbe {
    hw.skipped_reason = hw.skipped_reason.map(|s| r.text(&s));
    if let Some(lp) = &mut hw.linux {
        lp.dmi.sys_vendor = lp.dmi.sys_vendor.take().map(|s| r.text(&s));
        lp.dmi.product_name = lp.dmi.product_name.take().map(|s| r.text(&s));
        lp.dmi.product_family = lp.dmi.product_family.take().map(|s| r.text(&s));
        lp.dmi.board_vendor = lp.dmi.board_vendor.take().map(|s| r.text(&s));
        lp.dmi.board_name = lp.dmi.board_name.take().map(|s| r.text(&s));
        lp.dmi.chassis_type = lp.dmi.chassis_type.take().map(|s| r.text(&s));
        lp.device_tree.model = lp.device_tree.model.take().map(|s| r.text(&s));
        lp.device_tree.compatible = lp.device_tree.compatible.iter().map(|s| r.text(s)).collect();
        for z in &mut lp.powercap {
            z.path = r.text(&z.path);
            z.name = redact_read_val(std::mem::replace(&mut z.name, probe::ReadVal::Missing), r);
            z.energy_uj = redact_read_val(std::mem::replace(&mut z.energy_uj, probe::ReadVal::Missing), r);
            z.max_energy_range_uj = redact_read_val(std::mem::replace(&mut z.max_energy_range_uj, probe::ReadVal::Missing), r);
        }
        for c in &mut lp.hwmon {
            c.dir = r.text(&c.dir);
            c.name = redact_read_val(std::mem::replace(&mut c.name, probe::ReadVal::Missing), r);
            c.driver = c.driver.take().map(|s| r.text(&s));
            for e in &mut c.entries {
                e.file = r.text(&e.file);
                e.label = e.label.take().map(|s| r.text(&s));
                e.value = redact_read_val(std::mem::replace(&mut e.value, probe::ReadVal::Missing), r);
            }
        }
        for tz in &mut lp.thermal_zones {
            tz.dir = r.text(&tz.dir);
            tz.zone_type = redact_read_val(std::mem::replace(&mut tz.zone_type, probe::ReadVal::Missing), r);
            tz.temp = redact_read_val(std::mem::replace(&mut tz.temp, probe::ReadVal::Missing), r);
        }
        for card in &mut lp.drm_cards {
            card.driver = card.driver.take().map(|s| r.text(&s));
            card.gpu_busy_percent = redact_read_val(std::mem::replace(&mut card.gpu_busy_percent, probe::ReadVal::Missing), r);
        }
        for pg in &mut lp.platform_gpus {
            pg.path = r.text(&pg.path);
            pg.load = redact_read_val(std::mem::replace(&mut pg.load, probe::ReadVal::Missing), r);
        }
        lp.nvidia_smi = lp.nvidia_smi.take().map(|s| redact_nvidia_smi(s, r));
        for ps in &mut lp.power_supplies {
            ps.name = r.text(&ps.name);
            ps.ps_type = ps.ps_type.take().map(|s| r.text(&s));
            ps.status = ps.status.take().map(|s| r.text(&s));
        }
        lp.truncated = lp.truncated.iter().map(|s| r.text(s)).collect();
    }
    if let Some(mp) = &mut hw.macos {
        mp.model = mp.model.take().map(|s| r.text(&s));
        mp.chip = mp.chip.take().map(|s| r.text(&s));
        mp.os_product = mp.os_product.take().map(|s| r.text(&s));
        mp.os_version = mp.os_version.take().map(|s| r.text(&s));
        mp.os_build = mp.os_build.take().map(|s| r.text(&s));
        mp.kernel_release = mp.kernel_release.take().map(|s| r.text(&s));
        mp.helper_socket = r.text(&mp.helper_socket);
        mp.smc_error = mp.smc_error.take().map(|s| r.text(&s));
        mp.ioreport_error = mp.ioreport_error.take().map(|s| r.text(&s));
    }
    if let Some(wp) = &mut hw.windows {
        wp.os_version = wp.os_version.take().map(|s| r.text(&s));
        wp.cpu_model = wp.cpu_model.take().map(|s| r.text(&s));
        wp.ac_line_status = wp.ac_line_status.take().map(|s| r.text(&s));
        wp.nvidia_smi = wp.nvidia_smi.take().map(|s| redact_nvidia_smi(s, r));
        wp.notes = wp.notes.iter().map(|s| r.text(s)).collect();
    }
    hw
}

fn is_generic_fs_label(label: &str) -> bool {
    matches!(label, "root" | "boot" | "efi" | "tmp" | "var" | "home") || (label.len() == 1 && label.as_bytes()[0].is_ascii_alphabetic())
}

fn is_generic_mount_path(path: &str) -> bool {
    matches!(path, "/" | "/boot" | "/boot/efi" | "/tmp" | "/var" | "/home")
        || (path.len() == 3 && path.as_bytes()[0].is_ascii_alphabetic() && path.as_bytes()[1] == b':' && matches!(path.as_bytes()[2], b'\\' | b'/'))
}

fn map_fs_label(label: &str, map: &mut std::collections::BTreeMap<String, String>) -> String {
    if is_generic_fs_label(label) {
        return label.to_string();
    }
    if let Some(existing) = map.get(label) {
        return existing.clone();
    }
    let next = format!("fs-{}", map.len() + 1);
    map.insert(label.to_string(), next.clone());
    next
}

fn remap_fs_series_name(name: &str, map: &mut std::collections::BTreeMap<String, String>) -> String {
    let Some(rest) = name.strip_prefix("fs.") else { return name.to_string() };
    let Some((label, suffix)) = rest.rsplit_once('.') else { return name.to_string() };
    if matches!(suffix, "used" | "size" | "avail") {
        let mapped = map_fs_label(label, map);
        format!("fs.{mapped}.{suffix}")
    } else {
        name.to_string()
    }
}

pub(crate) fn redact_metrics(mut m: MetricsReport, r: &Redactor) -> MetricsReport {
    let mut fs_map = std::collections::BTreeMap::new();
    m.info = m
        .info
        .into_iter()
        .map(|(k, v)| {
            if r.redact_pii {
                if k == "home_fs" {
                    let mapped = map_fs_label(&v, &mut fs_map);
                    return (k, mapped);
                }
                if let Some(rest) = k.strip_prefix("fs.") {
                    if let Some(label) = rest.strip_suffix(".dev") {
                        let mapped = map_fs_label(label, &mut fs_map);
                        return (format!("fs.{mapped}.dev"), r.text(&v));
                    }
                    let mapped = map_fs_label(rest, &mut fs_map);
                    let val = if is_generic_mount_path(&v) { v } else { "<redacted-path>".to_string() };
                    return (format!("fs.{mapped}"), val);
                }
            }
            r.info_pair(&k, &v)
        })
        .collect();
    if r.redact_pii {
        m.series = m.series.into_iter().map(|s| remap_fs_series_name(&s, &mut fs_map)).collect();
        for s in &mut m.sample {
            s.name = remap_fs_series_name(&s.name, &mut fs_map);
        }
    }
    m.sensors = m
        .sensors
        .into_iter()
        .map(|mut s| {
            s.label = r.text(&s.label);
            s.value = r.text(&s.value);
            s
        })
        .collect();
    m
}

// ---------------------------------------------------------------- bounded command runner

#[derive(Debug)]
pub struct CmdOutput {
    pub success: bool,
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    pub status_code: Option<i32>,
    pub stdout: String,
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    pub stderr: String,
}

fn kill_child_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: child was spawned in its own process group (`process_group(0)`),
            // so signaling `-pid` kills the child and any descendants holding pipes.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Run a read-only external command with a hard wall-clock timeout and bounded
/// stdout/stderr capture so diagnostics can never hang, even if a descendant
/// inherits stdout/stderr.
pub fn run_cmd_bounded(program: &str, args: &[&str], timeout: Duration) -> io::Result<CmdOutput> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    let child_pid = child.id() as libc::pid_t;
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.take(MAX_CMD_BYTES as u64).read_to_end(&mut buf);
        }
        let _ = out_tx.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.take(MAX_CMD_BYTES as u64).read_to_end(&mut buf);
        }
        let _ = err_tx.send(buf);
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(st) => break st,
            None if Instant::now() >= deadline => {
                kill_child_tree(&mut child);
                return Err(io::Error::new(io::ErrorKind::TimedOut, format!("{program} timed out after {} ms", timeout.as_millis())));
            }
            None => std::thread::sleep(Duration::from_millis(15)),
        }
    };
    let out_rem = deadline.saturating_duration_since(Instant::now());
    let out_res = out_rx.recv_timeout(out_rem);
    let err_rem = deadline.saturating_duration_since(Instant::now());
    let err_res = err_rx.recv_timeout(err_rem);
    #[cfg(unix)]
    if (out_res.is_err() || err_res.is_err()) && child_pid > 0 {
        // Clean up any grandchild still holding inherited stdout/stderr pipes.
        unsafe {
            libc::kill(-child_pid, libc::SIGKILL);
        }
    }
    let stdout = String::from_utf8_lossy(&out_res.unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_res.unwrap_or_default()).into_owned();
    Ok(CmdOutput { success: status.success(), status_code: status.code(), stdout, stderr })
}

/// Format Unix seconds as ISO-8601 UTC (`2026-12-13T18:30:05Z`).
pub fn fmt_utc(epoch: i64) -> String {
    let days = epoch.div_euclid(86400);
    let secs = epoch.rem_euclid(86400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, (secs % 3600) / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;

    #[test]
    fn fmt_utc_formats_iso_timestamps() {
        assert_eq!(fmt_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(fmt_utc(1_798_761_599), "2026-12-31T23:59:59Z");
    }

    #[test]
    fn reads_and_redacts_log_tail() {
        let tmp = TmpDir::new("diag-log");
        let p = tmp.0.join("bedside.log");
        let mut content = String::new();
        for i in 1..=15 {
            content.push_str(&format!("2026-12-13T10:00:{i:02}Z mybox bedside[99]: line {i} from 192.168.1.{i} token=secret_{i}\n"));
        }
        fs::write(&p, content).unwrap();
        let mut r = Redactor::new(true);
        r.add_host("mybox");
        let log = read_log_file_tail(&p, 5, &r);
        assert_eq!(log.lines.len(), 5);
        assert!(log.lines[0].contains("line 11"), "{}", log.lines[0]);
        assert!(log.lines[4].contains("line 15"), "{}", log.lines[4]);
        for l in &log.lines {
            assert!(!l.contains("mybox") && !l.contains("192.168.1.") && !l.contains("secret_"), "{l}");
        }
    }

    #[test]
    fn redacts_hardware_and_custom_fs_labels_consistently() {
        let mut r = Redactor::new(true);
        r.add_home("/Users/alice");
        r.add_custom_path("/Users/alice/private/helper.sock");

        let hw = HardwareProbe {
            skipped_reason: None,
            linux: Some(probe::LinuxProbe {
                power_supplies: vec![probe::PowerSupply {
                    name: "hid-aa:bb:cc:dd:ee:ff-battery".into(),
                    ps_type: Some("Battery".into()),
                    status: None,
                    capacity: Some("90".into()),
                    power_now: None,
                    voltage_now: None,
                    current_now: None,
                    online: None,
                }],
                ..Default::default()
            }),
            macos: Some(probe::MacProbe { helper_socket: "/Users/alice/private/helper.sock".into(), ..Default::default() }),
            windows: None,
        };
        let hw = redact_hardware(hw, &r);
        assert!(!hw.macos.unwrap().helper_socket.contains("alice"));
        assert!(!hw.linux.unwrap().power_supplies[0].name.contains("aa:bb:cc"));

        let m = MetricsReport {
            source: "daemon".into(),
            sample_timestamp: Some(1),
            info: vec![
                ("fs.root".into(), "/".into()),
                ("fs.customer-project".into(), "/mnt/customer-project".into()),
                ("fs.customer-project.dev".into(), "nvme0n1".into()),
                ("home_fs".into(), "customer-project".into()),
            ],
            series: vec!["fs.root.used".into(), "fs.customer-project.used".into(), "fs.customer-project.size".into()],
            sample: vec![
                SampleEntry { name: "fs.root.used".into(), value: Some(10.0) },
                SampleEntry { name: "fs.customer-project.used".into(), value: Some(20.0) },
            ],
            sensors: Vec::new(),
        };
        let m = redact_metrics(m, &r);
        assert!(m.info.contains(&("fs.root".into(), "/".into())));
        assert!(m.info.contains(&("fs.fs-1".into(), "<redacted-path>".into())));
        assert!(m.info.contains(&("fs.fs-1.dev".into(), "nvme0n1".into())));
        assert!(m.info.contains(&("home_fs".into(), "fs-1".into())));
        assert_eq!(m.series, vec!["fs.root.used", "fs.fs-1.used", "fs.fs-1.size"]);
        assert_eq!(m.sample[1].name, "fs.fs-1.used");
    }

    #[cfg(unix)]
    #[test]
    fn run_cmd_bounded_does_not_hang_on_descendant_holding_pipe() {
        let t0 = Instant::now();
        let res = run_cmd_bounded("sh", &["-c", "sleep 30 & echo hi"], Duration::from_millis(200));
        assert!(res.is_ok(), "{res:?}");
        assert!(t0.elapsed() < Duration::from_secs(2), "blocked for {:?}", t0.elapsed());
    }
}

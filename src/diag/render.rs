//! Markdown, JSON, and concise terminal summary renderers for `bedside report-issue`.

use super::analyze::Finding;
use super::probe::{HardwareProbe, LinuxProbe, MacProbe, NvidiaSmiProbe, WinProbe};
use super::{Bundle, DaemonState};
use crate::json::{self, Value};
use std::fmt::Write as _;
use std::path::Path;

pub const NEW_ISSUE_URL: &str = "https://github.com/theontho/bedside/issues/new";

/// Concise terminal summary printed to stderr (or stdout when `--output` is set).
pub fn render_terminal_summary(b: &Bundle, output_path: Option<&Path>) -> String {
    let mut o = String::new();
    if let Some(p) = output_path {
        let _ = writeln!(o, "Wrote diagnostic bundle to {}", p.display());
    }
    if !b.redacted {
        let _ = writeln!(
            o,
            "WARNING: --no-redact was set; hostnames, IPs, paths, and usernames are NOT redacted (tokens and secrets are still scrubbed). Review before sharing."
        );
    }
    if b.findings.is_empty() {
        let _ = writeln!(o, "Detected issues: none (all expected core metrics and probes look healthy)");
    } else {
        let _ = writeln!(o, "Detected issues ({}):", b.findings.len());
        for f in &b.findings {
            let _ = writeln!(o, "  {} {}: {}", f.severity.badge(), f.category, f.summary);
        }
    }
    let _ = writeln!(o, "Open an issue: {NEW_ISSUE_URL}");
    o
}

/// Copy-paste-ready Markdown diagnostic bundle with collapsible `<details>` sections.
pub fn render_markdown(b: &Bundle) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "# bedside Diagnostic Report\n");
    if !b.redacted {
        let _ = writeln!(
            o,
            "> **WARNING (`--no-redact`)**: Privacy redaction was disabled. Hostnames, IPs, paths, and usernames may appear below. Tokens and secrets remain redacted — please review before posting publicly.\n"
        );
    }
    let _ = writeln!(o, "- **Generated**: `{}`", b.generated_utc);
    let _ = writeln!(
        o,
        "- **Target**: {}",
        if b.target_remote { format!("remote host (`{}`) — local client context also shown", b.target_label) } else { "local machine".to_string() }
    );
    let _ = writeln!(o, "- **Redaction**: {}\n", if b.redacted { "enabled (default)" } else { "disabled (`--no-redact`; secrets still scrubbed)" });

    // Summary of detected missing metrics / blockers
    let _ = writeln!(o, "## Summary of Detected Issues & Missing Metrics\n");
    if b.findings.is_empty() {
        let _ = writeln!(o, "No missing metrics or collection blockers were automatically detected.\n");
    } else {
        for f in &b.findings {
            let _ = writeln!(o, "- **{}** `{}` ({}): {}", f.severity.badge(), f.code, f.category, f.summary);
            if !f.detail.is_empty() {
                let _ = writeln!(o, "  - {}", f.detail);
            }
            if let Some(h) = &f.hint {
                let _ = writeln!(o, "  - *Hint*: {h}");
            }
        }
        o.push('\n');
    }

    // 1. Build & platform identity
    let heading = if b.target_remote { "## 1. Build & Local Client Platform Identity\n" } else { "## 1. Build & Platform Identity\n" };
    let _ = writeln!(o, "{heading}");
    let _ = writeln!(o, "| Field | Value |");
    let _ = writeln!(o, "| --- | --- |");
    let _ = writeln!(o, "| bedside version | `{}` |", esc_md(&b.build.version));
    if let Some(sha) = &b.build.git_commit {
        let _ = writeln!(o, "| Git commit | `{}` |", esc_md(sha));
    }
    if let Some(lbl) = &b.build.dev_label {
        let _ = writeln!(o, "| Dev build label | `{}` |", esc_md(lbl));
    }
    let _ = writeln!(
        o,
        "| Cargo features (enabled) | `{}` |",
        if b.build.features_enabled.is_empty() { "none".into() } else { b.build.features_enabled.join(", ") }
    );
    if !b.build.features_disabled.is_empty() {
        let _ = writeln!(o, "| Cargo features (disabled) | `{}` |", b.build.features_disabled.join(", "));
    }
    let _ = writeln!(o, "| OS / Arch | `{}` / `{}` |", esc_md(&b.platform.os), esc_md(&b.platform.arch));
    if let Some(d) = &b.platform.distro {
        let _ = writeln!(o, "| Distro / OS version | `{}` |", esc_md(d));
    }
    if let Some(k) = &b.platform.kernel {
        let _ = writeln!(o, "| Kernel | `{}` |", esc_md(k));
    }
    if let Some(cpu) = &b.platform.cpu_model {
        let _ = writeln!(o, "| CPU | `{}` |", esc_md(cpu));
    }
    match (b.platform.physical_cores, b.platform.logical_cores) {
        (Some(p), Some(l)) => {
            let _ = writeln!(o, "| Cores | `{p}` physical / `{l}` logical |");
        }
        (None, Some(l)) => {
            let _ = writeln!(o, "| Cores | `{l}` logical |");
        }
        _ => {}
    }
    if let Some(board) = &b.platform.board_identity {
        let _ = writeln!(o, "| Board / Product | `{}` |", esc_md(board));
    }
    if let Some(dt) = &b.platform.device_tree_model {
        let _ = writeln!(o, "| Device-tree model | `{}` |", esc_md(dt));
    }
    if !b.platform.device_tree_compatible.is_empty() {
        let _ = writeln!(o, "| Device-tree compatible | `{}` |", esc_md(&b.platform.device_tree_compatible.join(", ")));
    }
    o.push('\n');

    // 2. Daemon, service, helper & config state
    let _ = writeln!(o, "## 2. Daemon, Service, Helper & Config State\n");
    let _ = writeln!(o, "- **Daemon**: `{}` (`{}`)", b.daemon.state.as_str(), esc_md(&b.daemon.endpoint));
    if let Some(v) = &b.daemon.version {
        let _ = writeln!(o, "  - Daemon version: `{}` (proto `{}`)", esc_md(v), b.daemon.proto.map_or("?".into(), |p| p.to_string()));
    }
    if let Some(e) = &b.daemon.error {
        let _ = writeln!(o, "  - Error: `{}`", esc_md(e));
    }
    if let Some(st) = &b.daemon.storage_summary {
        let _ = writeln!(o, "  - Storage: {}", st);
    }
    let _ = writeln!(o, "- **Service**: {}", b.service.summary);
    let _ = writeln!(o, "- **Helper**: {}", b.helper.summary);
    if !b.helper.details.is_empty() {
        for d in &b.helper.details {
            let _ = writeln!(o, "  - {d}");
        }
    }
    if !b.config.warnings.is_empty() {
        let _ = writeln!(o, "- **Config warnings**:");
        for w in &b.config.warnings {
            let _ = writeln!(o, "  - `{}`", esc_md(w));
        }
    }
    o.push('\n');

    if let Some(cfg_text) = &b.config.redacted_toml {
        let _ = writeln!(
            o,
            "<details>\n<summary>Redacted config.toml ({})</summary>\n\n```toml\n{}\n```\n</details>\n",
            esc_md(&b.config.path),
            cfg_text.trim_end()
        );
    } else {
        let _ = writeln!(o, "- **Config**: `{}` (not present or unreadable)\n", esc_md(&b.config.path));
    }

    // 3. Observed metrics
    let _ = writeln!(o, "## 3. Observed Metrics\n");
    let present_count = b.metrics.sample.iter().filter(|s| s.value.is_some()).count();
    let missing_count = b.metrics.sample.iter().filter(|s| s.value.is_none()).count();
    let _ = writeln!(
        o,
        "- **Source**: `{}` · **Series registered**: `{}` · **Sample snapshot**: `{}` present / `{}` missing · **Sensors**: `{}`\n",
        b.metrics.source,
        b.metrics.series.len(),
        present_count,
        missing_count,
        b.metrics.sensors.len()
    );

    if !b.metrics.info.is_empty() {
        let _ = writeln!(o, "<details>\n<summary>Live INFO frame ({} keys)</summary>\n\n```text", b.metrics.info.len());
        for (k, v) in &b.metrics.info {
            let _ = writeln!(o, "{k}={v}");
        }
        let _ = writeln!(o, "```\n</details>\n");
    }

    if !b.metrics.sample.is_empty() || !b.metrics.series.is_empty() {
        let _ = writeln!(o, "<details>\n<summary>Registered series & live sample snapshot ({} series)</summary>\n\n```text", b.metrics.series.len());
        if let Some(ts) = b.metrics.sample_timestamp {
            let _ = writeln!(o, "sample_t={ts}");
        }
        if !b.metrics.sample.is_empty() {
            for s in &b.metrics.sample {
                match s.value {
                    Some(v) => {
                        let _ = writeln!(o, "{:<24} {:.3}", s.name, v);
                    }
                    None => {
                        let _ = writeln!(o, "{:<24} MISSING", s.name);
                    }
                }
            }
        } else {
            for name in &b.metrics.series {
                let _ = writeln!(o, "{name}");
            }
        }
        let _ = writeln!(o, "```\n</details>\n");
    }

    if !b.metrics.sensors.is_empty() {
        let _ = writeln!(o, "<details>\n<summary>Sensors breakdown ({} readings)</summary>\n\n```text", b.metrics.sensors.len());
        for r in &b.metrics.sensors {
            let max_s = r.max.map_or(String::new(), |m| format!(" (max {m:.2})"));
            let unit_s = if r.unit.is_empty() { String::new() } else { format!(" {}", r.unit) };
            let _ = writeln!(o, "[{}] {}: {}{}{}", r.group, r.label, r.value, unit_s, max_s);
        }
        let _ = writeln!(o, "```\n</details>\n");
    }

    // 4. Hardware / driver raw probes
    let _ = writeln!(o, "## 4. Hardware & Driver Raw Probes\n");
    render_hardware_md(&mut o, &b.hardware);

    // 5. Recent logs
    let _ = writeln!(o, "## 5. Recent Daemon Logs\n");
    if b.logs.lines.is_empty() {
        let note = b.logs.note.as_deref().unwrap_or("no daemon log lines collected");
        let _ = writeln!(o, "- Source: `{}` — {note}\n", esc_md(&b.logs.source));
    } else {
        let _ = writeln!(o, "<details>\n<summary>Recent daemon logs ({} lines from {})</summary>\n\n```text", b.logs.lines.len(), esc_md(&b.logs.source));
        for line in &b.logs.lines {
            let _ = writeln!(o, "{line}");
        }
        let _ = writeln!(o, "```\n</details>\n");
    }

    let _ = writeln!(o, "---\n*File an issue at {NEW_ISSUE_URL} and paste this bundle.*");
    o
}

fn render_hardware_md(o: &mut String, hw: &HardwareProbe) {
    if let Some(reason) = &hw.skipped_reason {
        let _ = writeln!(o, "_{reason}_\n");
        return;
    }
    if let Some(lp) = &hw.linux {
        render_linux_probe_md(o, lp);
    }
    if let Some(mp) = &hw.macos {
        render_macos_probe_md(o, mp);
    }
    if let Some(wp) = &hw.windows {
        render_windows_probe_md(o, wp);
    }
}

fn render_linux_probe_md(o: &mut String, lp: &LinuxProbe) {
    // Powercap / RAPL
    let _ = writeln!(o, "<details>\n<summary>Linux powercap / RAPL ({} zones)</summary>\n", lp.powercap.len());
    if lp.powercap.is_empty() {
        let _ = writeln!(o, "No `/sys/class/powercap` zones found.\n");
    } else {
        let _ = writeln!(o, "```text");
        for z in &lp.powercap {
            let _ = writeln!(
                o,
                "{:<20} name={:<14} energy_uj={} (mode={}) max_energy_range_uj={} (mode={}){}",
                z.path,
                z.name.display(),
                z.energy_uj.display(),
                z.energy_mode.as_deref().unwrap_or("?"),
                z.max_energy_range_uj.display(),
                z.max_energy_mode.as_deref().unwrap_or("?"),
                z.enabled.as_deref().map_or(String::new(), |e| format!(" enabled={e}"))
            );
        }
        let _ = writeln!(o, "```");
    }
    let _ = writeln!(o, "</details>\n");

    // Hwmon
    let _ = writeln!(o, "<details>\n<summary>Linux hwmon ({} chips)</summary>\n", lp.hwmon.len());
    if lp.hwmon.is_empty() {
        let _ = writeln!(o, "No `/sys/class/hwmon/hwmon*` chips found.\n");
    } else {
        let _ = writeln!(o, "```text");
        for c in &lp.hwmon {
            let drv = c.driver.as_deref().map_or(String::new(), |d| format!(" driver={d}"));
            let _ = writeln!(o, "{} name={}{drv}", c.dir, c.name.display());
            for e in &c.entries {
                let lbl = e.label.as_deref().map_or(String::new(), |l| format!(" ({l})"));
                let _ = writeln!(o, "  {}{lbl} = {}", e.file, e.value.display());
            }
        }
        let _ = writeln!(o, "```");
    }
    let _ = writeln!(o, "</details>\n");

    // Thermal zones
    let _ = writeln!(o, "<details>\n<summary>Linux thermal zones ({} zones)</summary>\n", lp.thermal_zones.len());
    if lp.thermal_zones.is_empty() {
        let _ = writeln!(o, "No `/sys/class/thermal/thermal_zone*` entries found.\n");
    } else {
        let _ = writeln!(o, "```text");
        for tz in &lp.thermal_zones {
            let _ = writeln!(o, "{:<16} type={:<24} temp={}", tz.dir, tz.zone_type.display(), tz.temp.display());
        }
        let _ = writeln!(o, "```");
    }
    let _ = writeln!(o, "</details>\n");

    // GPUs: DRM + platform + nvidia-smi
    let gpu_count = lp.drm_cards.len() + lp.platform_gpus.len() + lp.nvidia_smi.as_ref().map_or(0, |s| s.gpus.len());
    let _ = writeln!(
        o,
        "<details>\n<summary>Linux GPUs: DRM ({}) / platform nvgpu+gk20a ({}) / NVML ({})</summary>\n",
        lp.drm_cards.len(),
        lp.platform_gpus.len(),
        lp.nvidia_smi.as_ref().map_or(0, |s| s.gpus.len())
    );
    if gpu_count == 0 && lp.nvidia_smi.is_none() {
        let _ = writeln!(o, "No DRM, platform GPU, or NVIDIA endpoints detected.\n");
    } else {
        let _ = writeln!(o, "```text");
        for c in &lp.drm_cards {
            let _ = writeln!(
                o,
                "drm/{}: vendor={} device={} driver={} gpu_busy_percent={} vram_used={} vram_total={}",
                c.card,
                c.vendor.as_deref().unwrap_or("-"),
                c.device.as_deref().unwrap_or("-"),
                c.driver.as_deref().unwrap_or("-"),
                c.gpu_busy_percent.display(),
                c.vram_used.as_deref().unwrap_or("-"),
                c.vram_total.as_deref().unwrap_or("-")
            );
        }
        for pg in &lp.platform_gpus {
            let _ = writeln!(o, "platform/{}: load={} (mode={})", pg.path, pg.load.display(), pg.mode.as_deref().unwrap_or("?"));
        }
        if let Some(smi) = &lp.nvidia_smi {
            render_nvidia_smi_text(o, smi);
        }
        let _ = writeln!(o, "```");
    }
    let _ = writeln!(o, "</details>\n");

    // Power supply
    let _ = writeln!(o, "<details>\n<summary>Linux power_supply ({} devices)</summary>\n", lp.power_supplies.len());
    if lp.power_supplies.is_empty() {
        let _ = writeln!(o, "No `/sys/class/power_supply/*` devices found.\n");
    } else {
        let _ = writeln!(o, "```text");
        for ps in &lp.power_supplies {
            let _ = writeln!(
                o,
                "{}: type={} status={} capacity={} power_now={} voltage_now={} current_now={} online={}",
                ps.name,
                ps.ps_type.as_deref().unwrap_or("-"),
                ps.status.as_deref().unwrap_or("-"),
                ps.capacity.as_deref().unwrap_or("-"),
                ps.power_now.as_deref().unwrap_or("-"),
                ps.voltage_now.as_deref().unwrap_or("-"),
                ps.current_now.as_deref().unwrap_or("-"),
                ps.online.as_deref().unwrap_or("-")
            );
        }
        let _ = writeln!(o, "```");
    }
    let _ = writeln!(o, "</details>\n");
    if !lp.truncated.is_empty() {
        let _ = writeln!(o, "- Probe truncation notes:");
        for t in &lp.truncated {
            let _ = writeln!(o, "  - `{}`", esc_md(t));
        }
        let _ = writeln!(o);
    }
}

fn render_nvidia_smi_text(o: &mut String, smi: &NvidiaSmiProbe) {
    let _ = writeln!(o, "nvml_lib_found={} nvidia_smi_available={}", smi.nvml_lib_found, smi.smi_available);
    if let Some(err) = &smi.error {
        let _ = writeln!(o, "nvidia_smi_error={err}");
    }
    for g in &smi.gpus {
        let na = if g.na_fields.is_empty() { "none".to_string() } else { g.na_fields.join(",") };
        let _ = writeln!(
            o,
            "nvidia-smi[{}]: name={} util={} temp={} power={} mem={}/{} na_fields={na}",
            g.index, g.name, g.util_gpu, g.temp_gpu, g.power_draw, g.mem_used, g.mem_total
        );
    }
}

fn render_macos_probe_md(o: &mut String, mp: &MacProbe) {
    let _ = writeln!(o, "<details>\n<summary>macOS sysctl, helper, SMC & IOReport probes</summary>\n\n```text");
    let _ = writeln!(o, "hw.model={}", mp.model.as_deref().unwrap_or("-"));
    let _ = writeln!(o, "chip={}", mp.chip.as_deref().unwrap_or("-"));
    let _ = writeln!(
        o,
        "cores=physical:{} logical:{}",
        mp.physical_cores.map_or("-".into(), |c| c.to_string()),
        mp.logical_cores.map_or("-".into(), |c| c.to_string())
    );
    if let Some(m) = mp.mem_bytes {
        let _ = writeln!(o, "hw.memsize={} ({})", m, crate::textfmt::human_bytes(m as f64));
    }
    let _ = writeln!(
        o,
        "os={} {} ({}) kernel={}",
        mp.os_product.as_deref().unwrap_or("-"),
        mp.os_version.as_deref().unwrap_or("-"),
        mp.os_build.as_deref().unwrap_or("-"),
        mp.kernel_release.as_deref().unwrap_or("-")
    );
    let _ = writeln!(
        o,
        "macos-helper: socket={} exists={} active={} launchdaemon_plist={}",
        mp.helper_socket, mp.helper_socket_exists, mp.helper_active, mp.helper_plist_exists
    );
    let _ = writeln!(
        o,
        "AppleSMC: available={} keys={} fans={} has_PSTR={} error={}",
        mp.smc_available,
        mp.smc_key_count,
        mp.smc_fan_count,
        mp.smc_has_pstr,
        mp.smc_error.as_deref().unwrap_or("none")
    );
    let _ = writeln!(
        o,
        "IOReport: available={} energy_channels={} gpu_channels={} error={}",
        mp.ioreport_available,
        mp.ioreport_energy_channels,
        mp.ioreport_gpu_channels,
        mp.ioreport_error.as_deref().unwrap_or("none")
    );
    let _ = writeln!(o, "IOHID: available={}", mp.iohid_available);
    let _ = writeln!(o, "AppleSmartBattery: present={}", mp.battery_present);
    let _ = writeln!(o, "```\n</details>\n");
}

fn render_windows_probe_md(o: &mut String, wp: &WinProbe) {
    let _ = writeln!(o, "<details>\n<summary>Windows OS, CPU, GPU & power probes</summary>\n\n```text");
    let _ = writeln!(o, "os_version={}", wp.os_version.as_deref().unwrap_or("-"));
    let _ = writeln!(o, "cpu_model={}", wp.cpu_model.as_deref().unwrap_or("-"));
    let _ = writeln!(o, "logical_cores={}", wp.logical_cores.map_or("-".into(), |c| c.to_string()));
    if let Some(b) = wp.battery_present {
        let _ = writeln!(o, "battery_present={b}");
    }
    if let Some(ac) = &wp.ac_line_status {
        let _ = writeln!(o, "ac_line_status={ac}");
    }
    if let Some(smi) = &wp.nvidia_smi {
        render_nvidia_smi_text(o, smi);
    }
    for n in &wp.notes {
        let _ = writeln!(o, "note={n}");
    }
    let _ = writeln!(o, "```\n</details>\n");
}

fn esc_md(s: &str) -> String {
    s.replace('`', "'").replace('|', "\\|").replace(['\n', '\r'], " ")
}

// ---------------------------------------------------------------- JSON output

/// Structured pretty-printed JSON diagnostic bundle (strictly valid JSON via `crate::json::Value`).
pub fn render_json(b: &Bundle) -> String {
    let v = bundle_to_json(b);
    let mut out = String::new();
    write_pretty_json(&v, 0, &mut out);
    out.push('\n');
    out
}

fn jstr(s: &str) -> Value {
    Value::Str(s.to_string())
}

fn jopt(s: Option<&str>) -> Value {
    match s {
        Some(x) => jstr(x),
        None => Value::Null,
    }
}

fn jopt_u64(v: Option<u64>) -> Value {
    match v {
        Some(x) => Value::Num(x as f64),
        None => Value::Null,
    }
}

fn jstrs(xs: &[String]) -> Value {
    Value::Arr(xs.iter().map(|s| jstr(s)).collect())
}

fn bundle_to_json(b: &Bundle) -> Value {
    let mut top = vec![
        ("schema_version".into(), Value::Num(1.0)),
        ("generated_utc".into(), jstr(&b.generated_utc)),
        ("redacted".into(), Value::Bool(b.redacted)),
        ("issue_url".into(), jstr(NEW_ISSUE_URL)),
        ("target".into(), Value::Obj(vec![("remote".into(), Value::Bool(b.target_remote)), ("label".into(), jstr(&b.target_label))])),
    ];
    if !b.redacted {
        top.push(("warning".into(), jstr("--no-redact was set: hostnames, IPs, paths, and usernames are unredacted (tokens and secrets remain redacted)")));
    }
    top.push(("findings".into(), Value::Arr(b.findings.iter().map(finding_json).collect())));
    top.push((
        "build".into(),
        Value::Obj(vec![
            ("version".into(), jstr(&b.build.version)),
            ("dev".into(), Value::Bool(b.build.dev)),
            ("dev_label".into(), jopt(b.build.dev_label.as_deref())),
            ("git_commit".into(), jopt(b.build.git_commit.as_deref())),
            ("features_enabled".into(), jstrs(&b.build.features_enabled)),
            ("features_disabled".into(), jstrs(&b.build.features_disabled)),
        ]),
    ));
    top.push((
        "platform".into(),
        Value::Obj(vec![
            ("os".into(), jstr(&b.platform.os)),
            ("arch".into(), jstr(&b.platform.arch)),
            ("distro".into(), jopt(b.platform.distro.as_deref())),
            ("kernel".into(), jopt(b.platform.kernel.as_deref())),
            ("cpu_model".into(), jopt(b.platform.cpu_model.as_deref())),
            ("physical_cores".into(), jopt_u64(b.platform.physical_cores.map(u64::from))),
            ("logical_cores".into(), jopt_u64(b.platform.logical_cores.map(u64::from))),
            ("board_identity".into(), jopt(b.platform.board_identity.as_deref())),
            ("device_tree_model".into(), jopt(b.platform.device_tree_model.as_deref())),
            ("device_tree_compatible".into(), jstrs(&b.platform.device_tree_compatible)),
        ]),
    ));
    top.push((
        "daemon".into(),
        Value::Obj(vec![
            ("state".into(), jstr(b.daemon.state.as_str())),
            ("endpoint".into(), jstr(&b.daemon.endpoint)),
            ("version".into(), jopt(b.daemon.version.as_deref())),
            ("proto".into(), jopt_u64(b.daemon.proto.map(u64::from))),
            ("error".into(), jopt(b.daemon.error.as_deref())),
            ("storage_summary".into(), jopt(b.daemon.storage_summary.as_deref())),
        ]),
    ));
    top.push(("service".into(), Value::Obj(vec![("summary".into(), jstr(&b.service.summary)), ("details".into(), jstrs(&b.service.details))])));
    top.push(("helper".into(), Value::Obj(vec![("summary".into(), jstr(&b.helper.summary)), ("details".into(), jstrs(&b.helper.details))])));
    top.push((
        "config".into(),
        Value::Obj(vec![
            ("path".into(), jstr(&b.config.path)),
            ("warnings".into(), jstrs(&b.config.warnings)),
            ("redacted_toml".into(), jopt(b.config.redacted_toml.as_deref())),
        ]),
    ));
    top.push((
        "metrics".into(),
        Value::Obj(vec![
            ("source".into(), jstr(&b.metrics.source)),
            ("sample_timestamp".into(), b.metrics.sample_timestamp.map_or(Value::Null, |t| Value::Num(t as f64))),
            ("info".into(), Value::Obj(b.metrics.info.iter().map(|(k, v)| (k.clone(), jstr(v))).collect())),
            ("series".into(), jstrs(&b.metrics.series)),
            ("sample".into(), Value::Obj(b.metrics.sample.iter().map(|s| (s.name.clone(), s.value.map_or(Value::Null, Value::Num))).collect())),
            (
                "sensors".into(),
                Value::Arr(
                    b.metrics
                        .sensors
                        .iter()
                        .map(|r| {
                            Value::Obj(vec![
                                ("group".into(), jstr(&r.group)),
                                ("label".into(), jstr(&r.label)),
                                ("unit".into(), jstr(&r.unit)),
                                ("value".into(), jstr(&r.value)),
                                ("max".into(), r.max.map_or(Value::Null, Value::Num)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]),
    ));
    top.push(("hardware".into(), hardware_json(&b.hardware)));
    top.push((
        "logs".into(),
        Value::Obj(vec![
            ("source".into(), jstr(&b.logs.source)),
            ("requested_lines".into(), Value::Num(b.logs.requested_lines as f64)),
            ("note".into(), jopt(b.logs.note.as_deref())),
            ("lines".into(), jstrs(&b.logs.lines)),
        ]),
    ));
    Value::Obj(top)
}

fn finding_json(f: &Finding) -> Value {
    Value::Obj(vec![
        ("severity".into(), jstr(f.severity.as_str())),
        ("code".into(), jstr(f.code)),
        ("category".into(), jstr(f.category)),
        ("summary".into(), jstr(&f.summary)),
        ("detail".into(), jstr(&f.detail)),
        ("hint".into(), jopt(f.hint.as_deref())),
    ])
}

fn hardware_json(hw: &HardwareProbe) -> Value {
    let mut fields = vec![("skipped_reason".into(), jopt(hw.skipped_reason.as_deref()))];
    if let Some(lp) = &hw.linux {
        fields.push((
            "linux".into(),
            Value::Obj(vec![
                (
                    "dmi".into(),
                    Value::Obj(vec![
                        ("sys_vendor".into(), jopt(lp.dmi.sys_vendor.as_deref())),
                        ("product_name".into(), jopt(lp.dmi.product_name.as_deref())),
                        ("product_family".into(), jopt(lp.dmi.product_family.as_deref())),
                        ("board_vendor".into(), jopt(lp.dmi.board_vendor.as_deref())),
                        ("board_name".into(), jopt(lp.dmi.board_name.as_deref())),
                        ("chassis_type".into(), jopt(lp.dmi.chassis_type.as_deref())),
                    ]),
                ),
                (
                    "device_tree".into(),
                    Value::Obj(vec![("model".into(), jopt(lp.device_tree.model.as_deref())), ("compatible".into(), jstrs(&lp.device_tree.compatible))]),
                ),
                (
                    "powercap".into(),
                    Value::Arr(
                        lp.powercap
                            .iter()
                            .map(|z| {
                                Value::Obj(vec![
                                    ("path".into(), jstr(&z.path)),
                                    ("name".into(), jstr(&z.name.display())),
                                    ("energy_uj".into(), jstr(&z.energy_uj.display())),
                                    ("energy_mode".into(), jopt(z.energy_mode.as_deref())),
                                    ("max_energy_range_uj".into(), jstr(&z.max_energy_range_uj.display())),
                                    ("max_energy_mode".into(), jopt(z.max_energy_mode.as_deref())),
                                    ("enabled".into(), jopt(z.enabled.as_deref())),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "hwmon".into(),
                    Value::Arr(
                        lp.hwmon
                            .iter()
                            .map(|c| {
                                Value::Obj(vec![
                                    ("dir".into(), jstr(&c.dir)),
                                    ("name".into(), jstr(&c.name.display())),
                                    ("driver".into(), jopt(c.driver.as_deref())),
                                    (
                                        "entries".into(),
                                        Value::Arr(
                                            c.entries
                                                .iter()
                                                .map(|e| {
                                                    Value::Obj(vec![
                                                        ("file".into(), jstr(&e.file)),
                                                        ("label".into(), jopt(e.label.as_deref())),
                                                        ("value".into(), jstr(&e.value.display())),
                                                    ])
                                                })
                                                .collect(),
                                        ),
                                    ),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "thermal_zones".into(),
                    Value::Arr(
                        lp.thermal_zones
                            .iter()
                            .map(|t| {
                                Value::Obj(vec![
                                    ("dir".into(), jstr(&t.dir)),
                                    ("type".into(), jstr(&t.zone_type.display())),
                                    ("temp".into(), jstr(&t.temp.display())),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "drm_cards".into(),
                    Value::Arr(
                        lp.drm_cards
                            .iter()
                            .map(|c| {
                                Value::Obj(vec![
                                    ("card".into(), jstr(&c.card)),
                                    ("vendor".into(), jopt(c.vendor.as_deref())),
                                    ("device".into(), jopt(c.device.as_deref())),
                                    ("driver".into(), jopt(c.driver.as_deref())),
                                    ("gpu_busy_percent".into(), jstr(&c.gpu_busy_percent.display())),
                                    ("vram_used".into(), jopt(c.vram_used.as_deref())),
                                    ("vram_total".into(), jopt(c.vram_total.as_deref())),
                                ])
                            })
                            .collect(),
                    ),
                ),
                (
                    "platform_gpus".into(),
                    Value::Arr(
                        lp.platform_gpus
                            .iter()
                            .map(|p| {
                                Value::Obj(vec![
                                    ("driver".into(), jstr(&p.driver)),
                                    ("path".into(), jstr(&p.path)),
                                    ("mode".into(), jopt(p.mode.as_deref())),
                                    ("load".into(), jstr(&p.load.display())),
                                ])
                            })
                            .collect(),
                    ),
                ),
                ("nvidia_smi".into(), lp.nvidia_smi.as_ref().map_or(Value::Null, nvidia_smi_json)),
                (
                    "power_supplies".into(),
                    Value::Arr(
                        lp.power_supplies
                            .iter()
                            .map(|ps| {
                                Value::Obj(vec![
                                    ("name".into(), jstr(&ps.name)),
                                    ("type".into(), jopt(ps.ps_type.as_deref())),
                                    ("status".into(), jopt(ps.status.as_deref())),
                                    ("capacity".into(), jopt(ps.capacity.as_deref())),
                                    ("power_now".into(), jopt(ps.power_now.as_deref())),
                                    ("voltage_now".into(), jopt(ps.voltage_now.as_deref())),
                                    ("current_now".into(), jopt(ps.current_now.as_deref())),
                                    ("online".into(), jopt(ps.online.as_deref())),
                                ])
                            })
                            .collect(),
                    ),
                ),
                ("truncated".into(), jstrs(&lp.truncated)),
            ]),
        ));
    }
    if let Some(mp) = &hw.macos {
        fields.push((
            "macos".into(),
            Value::Obj(vec![
                ("model".into(), jopt(mp.model.as_deref())),
                ("chip".into(), jopt(mp.chip.as_deref())),
                ("physical_cores".into(), jopt_u64(mp.physical_cores.map(u64::from))),
                ("logical_cores".into(), jopt_u64(mp.logical_cores.map(u64::from))),
                ("mem_bytes".into(), jopt_u64(mp.mem_bytes)),
                ("os_product".into(), jopt(mp.os_product.as_deref())),
                ("os_version".into(), jopt(mp.os_version.as_deref())),
                ("os_build".into(), jopt(mp.os_build.as_deref())),
                ("kernel_release".into(), jopt(mp.kernel_release.as_deref())),
                ("helper_socket".into(), jstr(&mp.helper_socket)),
                ("helper_socket_exists".into(), Value::Bool(mp.helper_socket_exists)),
                ("helper_active".into(), Value::Bool(mp.helper_active)),
                ("helper_plist_exists".into(), Value::Bool(mp.helper_plist_exists)),
                ("smc_available".into(), Value::Bool(mp.smc_available)),
                ("smc_key_count".into(), Value::Num(mp.smc_key_count as f64)),
                ("smc_fan_count".into(), Value::Num(mp.smc_fan_count as f64)),
                ("smc_has_pstr".into(), Value::Bool(mp.smc_has_pstr)),
                ("smc_error".into(), jopt(mp.smc_error.as_deref())),
                ("ioreport_available".into(), Value::Bool(mp.ioreport_available)),
                ("ioreport_energy_channels".into(), Value::Num(mp.ioreport_energy_channels as f64)),
                ("ioreport_gpu_channels".into(), Value::Num(mp.ioreport_gpu_channels as f64)),
                ("ioreport_error".into(), jopt(mp.ioreport_error.as_deref())),
                ("iohid_available".into(), Value::Bool(mp.iohid_available)),
                ("battery_present".into(), Value::Bool(mp.battery_present)),
            ]),
        ));
    }
    if let Some(wp) = &hw.windows {
        fields.push((
            "windows".into(),
            Value::Obj(vec![
                ("os_version".into(), jopt(wp.os_version.as_deref())),
                ("cpu_model".into(), jopt(wp.cpu_model.as_deref())),
                ("logical_cores".into(), jopt_u64(wp.logical_cores.map(u64::from))),
                ("battery_present".into(), wp.battery_present.map_or(Value::Null, Value::Bool)),
                ("ac_line_status".into(), jopt(wp.ac_line_status.as_deref())),
                ("nvidia_smi".into(), wp.nvidia_smi.as_ref().map_or(Value::Null, nvidia_smi_json)),
                ("notes".into(), jstrs(&wp.notes)),
            ]),
        ));
    }
    Value::Obj(fields)
}

fn nvidia_smi_json(smi: &NvidiaSmiProbe) -> Value {
    Value::Obj(vec![
        ("nvml_lib_found".into(), Value::Bool(smi.nvml_lib_found)),
        ("smi_available".into(), Value::Bool(smi.smi_available)),
        ("error".into(), jopt(smi.error.as_deref())),
        (
            "gpus".into(),
            Value::Arr(
                smi.gpus
                    .iter()
                    .map(|g| {
                        Value::Obj(vec![
                            ("index".into(), jstr(&g.index)),
                            ("name".into(), jstr(&g.name)),
                            ("utilization_gpu".into(), jstr(&g.util_gpu)),
                            ("temperature_gpu".into(), jstr(&g.temp_gpu)),
                            ("power_draw".into(), jstr(&g.power_draw)),
                            ("memory_used".into(), jstr(&g.mem_used)),
                            ("memory_total".into(), jstr(&g.mem_total)),
                            ("na_fields".into(), jstrs(&g.na_fields)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn write_pretty_json(v: &Value, indent: usize, out: &mut String) {
    match v {
        Value::Null | Value::Bool(_) | Value::Num(_) | Value::Str(_) => v.write(out),
        Value::Arr(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, indent + 2);
                write_pretty_json(item, indent + 2, out);
            }
            out.push('\n');
            push_indent(out, indent);
            out.push(']');
        }
        Value::Obj(kv) => {
            if kv.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (k, val)) in kv.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                push_indent(out, indent + 2);
                json::write_str(out, k);
                out.push_str(": ");
                write_pretty_json(val, indent + 2, out);
            }
            out.push('\n');
            push_indent(out, indent);
            out.push('}');
        }
    }
}

fn push_indent(out: &mut String, n: usize) {
    for _ in 0..n {
        out.push(' ');
    }
}

impl DaemonState {
    pub fn as_str(self) -> &'static str {
        match self {
            DaemonState::Running => "running",
            DaemonState::Unreachable => "unreachable",
            DaemonState::VersionMismatch => "version_mismatch",
            DaemonState::AuthFailed => "auth_failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::analyze::{Finding, Severity};
    use crate::diag::{BuildInfo, ConfigReport, DaemonReport, HelperReport, LogReport, MetricsReport, PlatformInfo, SampleEntry, SensorEntry, ServiceReport};

    fn fixture_bundle(redacted: bool) -> Bundle {
        Bundle {
            generated_utc: "2026-12-13 18:00 UTC".into(),
            redacted,
            target_remote: false,
            target_label: "local".into(),
            build: BuildInfo {
                version: "0.4.0dev".into(),
                dev: true,
                dev_label: Some("feat/report-issue-234".into()),
                git_commit: Some("d997e8a".into()),
                features_enabled: vec!["agents".into(), "tui".into()],
                features_disabled: vec!["collector".into()],
            },
            platform: PlatformInfo {
                os: "linux".into(),
                arch: "aarch64".into(),
                distro: Some("Ubuntu 22.04.5 LTS".into()),
                kernel: Some("5.15.136-tegra".into()),
                cpu_model: Some("ARMv8".into()),
                physical_cores: Some(12),
                logical_cores: Some(12),
                board_identity: None,
                device_tree_model: Some("NVIDIA Jetson AGX Orin Developer Kit".into()),
                device_tree_compatible: vec!["nvidia,tegra234".into()],
            },
            daemon: DaemonReport {
                state: DaemonState::Running,
                endpoint: "~/.local/state/bedside/bedside.sock".into(),
                version: Some("0.4.0".into()),
                proto: Some(4),
                error: None,
                storage_summary: Some("data=~/.local/state/bedside wal=4.0 KiB".into()),
            },
            service: ServiceReport { summary: "bedside.service: active (enabled)".into(), details: vec![] },
            helper: HelperReport { summary: "bedside-rapl not installed".into(), details: vec![] },
            config: ConfigReport { path: "~/.config/bedside/config.toml".into(), warnings: vec![], redacted_toml: Some("interval = 2\n".into()) },
            metrics: MetricsReport {
                source: "daemon".into(),
                sample_timestamp: Some(1_800_000_000),
                info: vec![("host".into(), "<redacted-host>".into()), ("os".into(), "linux".into())],
                series: vec!["cpu".into(), "t.cpu".into()],
                sample: vec![SampleEntry { name: "cpu".into(), value: Some(22.5) }, SampleEntry { name: "t.cpu".into(), value: None }],
                sensors: vec![SensorEntry { group: "cpu".into(), label: "cpu-thermal".into(), unit: "C".into(), value: "44.2".into(), max: Some(95.0) }],
            },
            hardware: HardwareProbe::default(),
            logs: LogReport {
                source: "journalctl --user -u bedside.service".into(),
                requested_lines: 100,
                note: None,
                lines: vec!["2026-12-13T18:00:00Z <redacted-host> bedside[1]: started".into()],
            },
            findings: vec![Finding {
                severity: Severity::Warning,
                code: "cpu_temp_missing",
                category: "temperature",
                summary: "CPU temperature (`t.cpu`) missing".into(),
                detail: "Series `t.cpu` is missing".into(),
                hint: Some("Share thermal_zone probe".into()),
            }],
        }
    }

    #[test]
    fn renders_markdown_with_details_and_summary() {
        let md = render_markdown(&fixture_bundle(true));
        assert!(md.contains("# bedside Diagnostic Report"), "{md}");
        assert!(md.contains("`cpu_temp_missing`"), "{md}");
        assert!(md.contains("<details>"), "{md}");
        assert!(md.contains("Redacted config.toml"), "{md}");
        assert!(md.contains("Recent daemon logs (1 lines"), "{md}");
        assert!(md.contains(NEW_ISSUE_URL), "{md}");
        assert!(!md.contains("WARNING (`--no-redact`)"), "{md}");

        let md_nr = render_markdown(&fixture_bundle(false));
        assert!(md_nr.contains("WARNING (`--no-redact`)"), "{md_nr}");
    }

    #[test]
    fn renders_strict_valid_json() {
        let text = render_json(&fixture_bundle(true));
        let v = crate::json::parse(&text).expect("must be valid JSON");
        assert_eq!(v.get("schema_version").and_then(Value::as_f64), Some(1.0));
        assert_eq!(v.get("redacted").and_then(Value::as_bool), Some(true));
        assert_eq!(v.get("build").unwrap().str_of("git_commit"), "d997e8a");
        assert_eq!(v.get("findings").unwrap().as_arr().unwrap().len(), 1);
        assert_eq!(v.get("metrics").unwrap().get("sample").unwrap().num_of("cpu"), Some(22.5));
        assert_eq!(v.get("metrics").unwrap().get("sample").unwrap().get("t.cpu"), Some(&Value::Null));

        let text_nr = render_json(&fixture_bundle(false));
        let v_nr = crate::json::parse(&text_nr).expect("must be valid JSON");
        assert_eq!(v_nr.get("redacted").and_then(Value::as_bool), Some(false));
        assert!(v_nr.str_of("warning").contains("--no-redact"));
    }
}

use super::*;

pub(super) fn capture(a: &[&str]) -> Option<String> {
    let out = Command::new(a[0]).args(&a[1..]).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// "state = running" from `launchctl print`.
pub(super) fn launchd_state(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.trim().strip_prefix("state = "))
}

/// Parse the state token from `sc.exe query` output (locale-independent: the
/// state keyword after `:` is always English, e.g. `4  RUNNING`).
pub(super) fn sc_query_state(text: &str) -> Option<&'static str> {
    for line in text.lines() {
        let Some((_, rhs)) = line.split_once(':') else { continue };
        for tok in rhs.split_whitespace() {
            match tok {
                "STOPPED" => return Some("stopped"),
                "START_PENDING" => return Some("starting"),
                "STOP_PENDING" => return Some("stopping"),
                "RUNNING" => return Some("running"),
                "CONTINUE_PENDING" => return Some("continuing"),
                "PAUSE_PENDING" => return Some("pausing"),
                "PAUSED" => return Some("paused"),
                _ => {}
            }
        }
    }
    None
}

/// Parse the start-type keyword from `sc.exe qc` output (e.g. `2   AUTO_START`).
pub(super) fn sc_start_type(text: &str) -> Option<&'static str> {
    for line in text.lines() {
        let Some((_, rhs)) = line.split_once(':') else { continue };
        for tok in rhs.split_whitespace() {
            match tok {
                "AUTO_START" => return Some("auto-start"),
                "DEMAND_START" => return Some("manual"),
                "DISABLED" => return Some("disabled"),
                "BOOT_START" => return Some("boot"),
                "SYSTEM_START" => return Some("system"),
                _ => {}
            }
        }
    }
    None
}

pub(super) fn query_win_service_named(name: &str) -> Option<(&'static str, Option<&'static str>, Option<String>)> {
    let out = Command::new("sc.exe").args(["query", name]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let state = sc_query_state(&String::from_utf8_lossy(&out.stdout))?;
    let qc = capture(&["sc.exe", "qc", name]);
    let start = qc.as_deref().and_then(sc_start_type);
    Some((state, start, qc))
}

pub(super) fn query_win_service() -> Option<(&'static str, Option<&'static str>, Option<String>)> {
    query_win_service_named(WIN_SERVICE)
}

/// Split a Windows `CommandLineToArgvW`-style command line (such as `sc.exe qc`'s
/// `BINARY_PATH_NAME`) into unquoted arguments.
pub(super) fn split_win_cmdline(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let mut arg = String::new();
        let mut in_quotes = false;
        while i < bytes.len() {
            if !in_quotes && bytes[i].is_ascii_whitespace() {
                break;
            }
            if bytes[i] == b'\\' {
                let start = i;
                while i < bytes.len() && bytes[i] == b'\\' {
                    i += 1;
                }
                let bs = i - start;
                if i < bytes.len() && bytes[i] == b'"' {
                    for _ in 0..(bs / 2) {
                        arg.push('\\');
                    }
                    if bs % 2 == 1 {
                        arg.push('"');
                    } else {
                        in_quotes = !in_quotes;
                    }
                    i += 1;
                } else {
                    for _ in 0..bs {
                        arg.push('\\');
                    }
                }
            } else if bytes[i] == b'"' {
                in_quotes = !in_quotes;
                i += 1;
            } else {
                let ch = s[i..].chars().next().unwrap();
                arg.push(ch);
                i += ch.len_utf8();
            }
        }
        args.push(arg);
    }
    args
}

/// Extract registered `(--data, --socket, --log)` overrides from `sc.exe qc`
/// output's `BINARY_PATH_NAME` line.
pub(super) fn parse_sc_service_paths(qc_out: &str) -> (Option<String>, Option<String>, Option<String>) {
    let Some(line) = qc_out.lines().find(|l| l.trim_start().starts_with("BINARY_PATH_NAME")) else {
        return (None, None, None);
    };
    let Some((_, rhs)) = line.split_once(':') else {
        return (None, None, None);
    };
    let args = split_win_cmdline(rhs.trim());
    let mut data = None;
    let mut socket = None;
    let mut log = None;
    let mut i = 1;
    while i < args.len() {
        let take_next = |i: &mut usize| -> Option<String> {
            let v = args.get(*i + 1).filter(|s| !s.is_empty()).cloned();
            if v.is_some() {
                *i += 1;
            }
            v
        };
        match args[i].as_str() {
            "--data" => data = take_next(&mut i),
            "--socket" => socket = take_next(&mut i),
            "--log" => log = take_next(&mut i),
            s if s.starts_with("--data=") => data = Some(s["--data=".len()..].to_string()).filter(|v| !v.is_empty()),
            s if s.starts_with("--socket=") => socket = Some(s["--socket=".len()..].to_string()).filter(|v| !v.is_empty()),
            s if s.starts_with("--log=") => log = Some(s["--log=".len()..].to_string()).filter(|v| !v.is_empty()),
            _ => {}
        }
        i += 1;
    }
    (data, socket, log)
}

/// True when a Windows daemon is answering on `addr` (including busy/version
/// mismatches), without depending on localized `schtasks` text.
#[cfg(windows)]
fn win_pipe_live(addr: &str) -> bool {
    match crate::proto::open_exact(addr) {
        Ok(_) => true,
        Err(e) => crate::proto::is_full_error(&e) || crate::proto::is_version_error(&e),
    }
}

#[cfg(not(windows))]
fn win_pipe_live(_addr: &str) -> bool {
    false
}

pub(super) fn status(env: &Env, cfg: &Config, opts: &Opts) -> io::Result<()> {
    match env.os {
        Os::Linux => {
            let active = capture(&["systemctl", "--user", "is-active", UNIT]).filter(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into());
            let enabled = capture(&["systemctl", "--user", "is-enabled", UNIT]).filter(|s| !s.is_empty()).unwrap_or_else(|| "not installed".into());
            println!("{UNIT}: {active} ({enabled})");
            if let Some(note) = linger(env.uid) {
                println!("{note}");
            }
            print_linux_helper_status(Path::new(&env.bin));
        }
        Os::Windows if opts.helper => {
            let pipe = opts.socket.clone().unwrap_or_else(crate::win_helper::pipe_path);
            match query_win_service_named(WIN_HELPER_SERVICE) {
                Some((state, Some(start), _)) => println!("service {WIN_HELPER_SERVICE}: {state} ({start})"),
                Some((state, None, _)) => println!("service {WIN_HELPER_SERVICE}: {state}"),
                None => println!("service {WIN_HELPER_SERVICE}: not installed"),
            }
            #[cfg(windows)]
            {
                if crate::win_helper::probe_pipe(&pipe) {
                    println!("helper pipe {pipe}: active");
                    if cfg!(target_arch = "x86_64") {
                        println!("PawnIO CPU power: {}", crate::win_helper::power_status(&pipe));
                    }
                } else {
                    println!("helper pipe {pipe}: not answering");
                    if cfg!(target_arch = "x86_64") {
                        println!("Optional CPU power: see INSTALL.md before enabling --helper --pawnio");
                    }
                }
                warn_if_win_helper_stale(&env.bin);
            }
            #[cfg(not(windows))]
            println!("helper pipe {pipe}");
            return Ok(());
        }
        Os::Windows if opts.system => {
            let (_config, mut data, mut socket, mut log) = win_service_paths(env, opts);
            match query_win_service() {
                Some((state, start, qc)) => {
                    if let Some(qc_text) = qc.as_deref() {
                        let (reg_data, reg_socket, reg_log) = parse_sc_service_paths(qc_text);
                        if opts.data.is_none()
                            && let Some(d) = reg_data
                        {
                            data = d;
                        }
                        if opts.socket.is_none()
                            && let Some(s) = reg_socket
                        {
                            socket = s;
                        }
                        if opts.data.is_none()
                            && let Some(l) = reg_log
                        {
                            log = l;
                        }
                    }
                    match start {
                        Some(st) => println!("service {WIN_SERVICE}: {state} ({st})  ·  log {log}"),
                        None => println!("service {WIN_SERVICE}: {state}  ·  log {log}"),
                    }
                }
                None => println!("service {WIN_SERVICE}: not installed  ·  log {log}"),
            }
            println!("pipe {socket}  ·  data {data}  (bedside status --socket {socket} for the daemon's view)");
            return Ok(());
        }
        Os::Windows => {
            // "Status:   Running" from schtasks /Query /FO LIST
            let text = capture(&["schtasks", "/Query", "/TN", TASK, "/FO", "LIST"]).unwrap_or_default();
            let state = text.lines().find_map(|l| l.strip_prefix("Status:")).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("not installed");
            println!("task {TASK}: {state}  ·  log {}", env.unit_dir.join(LOG_FILE).display());
            let mut sys_running = None;
            if let Some((svc_state, start, qc)) = query_win_service() {
                let (_config, mut data, mut socket, mut log) = win_service_paths(env, opts);
                if let Some(qc_text) = qc.as_deref() {
                    let (reg_data, reg_socket, reg_log) = parse_sc_service_paths(qc_text);
                    if let Some(d) = reg_data {
                        data = d;
                    }
                    if let Some(s) = reg_socket {
                        socket = s;
                    }
                    if let Some(l) = reg_log {
                        log = l;
                    }
                }
                match start {
                    Some(st) => println!("service {WIN_SERVICE}: {svc_state} ({st})  ·  log {log}"),
                    None => println!("service {WIN_SERVICE}: {svc_state}  ·  log {log}"),
                }
                if svc_state == "running" {
                    sys_running = Some((socket, data));
                }
            }
            #[cfg(windows)]
            {
                let hpipe = crate::win_helper::pipe_path();
                if crate::win_helper::probe_pipe(&hpipe) {
                    println!("{WIN_HELPER_SERVICE}: active ({hpipe})");
                    if cfg!(target_arch = "x86_64") {
                        println!("PawnIO CPU power: {}", crate::win_helper::power_status(&hpipe));
                    }
                } else {
                    println!("{WIN_HELPER_SERVICE}: not running (optional; 'bedside service enable --helper' as Administrator for PerfLib V2)");
                    if cfg!(target_arch = "x86_64") {
                        println!("Optional CPU power: see INSTALL.md before enabling --helper --pawnio");
                    }
                }
                warn_if_win_helper_stale(&env.bin);
            }
            if let Some((socket, data)) = sys_running
                && !win_pipe_live(&cfg.socket)
            {
                if socket.eq_ignore_ascii_case(WIN_SYSTEM_PIPE) {
                    println!("pipe {socket}  ·  data {data}  (bedside status for the daemon's view)");
                } else {
                    println!("pipe {socket}  ·  data {data}  (bedside status --socket {socket} for the daemon's view)");
                }
                return Ok(());
            }
        }
        Os::Mac => {
            let target = format!("gui/{}/{LABEL}", env.uid);
            let out = Command::new("launchctl").args(["print", &target]).output()?;
            let text = String::from_utf8_lossy(&out.stdout);
            let state = if out.status.success() { launchd_state(&text).unwrap_or("loaded").to_string() } else { "not loaded".into() };
            let file = Path::new(&env.home).join(format!("Library/LaunchAgents/{LABEL}.plist"));
            let installed = if file.exists() { "installed" } else { "not installed" };
            let sys_plist = PathBuf::from(format!("/Library/LaunchDaemons/{LABEL}.plist"));
            let sys_state = if !out.status.success() && sys_plist.exists() {
                Command::new("launchctl")
                    .args(["print", &format!("system/{LABEL}")])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| launchd_state(&String::from_utf8_lossy(&o.stdout)).unwrap_or("loaded").to_string())
            } else {
                None
            };
            if let Some(st) = sys_state {
                println!("{LABEL} (system): {st} (installed)");
            } else {
                println!("{LABEL}: {state} ({installed})");
            }
            #[cfg(target_os = "macos")]
            {
                let hsock = crate::macos_helper::socket_path();
                if crate::macos_helper::probe_path(&hsock) {
                    println!("{HELPER_LABEL}: active ({hsock})");
                } else {
                    println!("{HELPER_LABEL}: not running (optional; 'bedside service helper-plist' for setup)");
                }
                if helper_binary_stale(Path::new(&env.bin), Path::new(HELPER_BIN)) == Some(true) {
                    println!(
                        "warning: {HELPER_BIN} differs from {} (update with: sudo install -o root -g wheel -m 755 \"{}\" {HELPER_BIN} && sudo launchctl kickstart -k system/{HELPER_LABEL})",
                        env.bin, env.bin
                    );
                }
            }
        }
    }
    let what = if sys::IS_WINDOWS { "pipe" } else { "socket" };
    println!("{what} {}  ·  data {}  (bedside status for the daemon's view)", cfg.socket, cfg.data_dir.display());
    Ok(())
}

/// Parse `getcap` output (e.g. `"/usr/local/bin/bedside-read cap_dac_read_search=ep"`,
/// legacy `"... = cap_dac_read_search+ep"`, or multi-clause `"... cap_dac_read_search=ep cap_sys_admin=ep"`)
/// and verify that every capability in `req_caps` has both effective (`e`) and permitted (`p`) flags.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn getcap_has_effective_caps(getcap_out: &str, req_caps: &[&str]) -> bool {
    let mut granted: Vec<&str> = Vec::new();
    let mut has_all = false;
    for line in getcap_out.lines() {
        for tok in line.split_whitespace().rev() {
            if tok == "=" {
                break;
            }
            let Some((caps_part, flags)) = tok.split_once('=').or_else(|| tok.split_once('+')) else {
                break;
            };
            if !caps_part.starts_with("cap_") && caps_part != "all" {
                break;
            }
            if flags.contains('e') && flags.contains('p') {
                if caps_part == "all" {
                    has_all = true;
                } else {
                    for cap in caps_part.split(',') {
                        if !cap.is_empty() {
                            granted.push(cap.trim());
                        }
                    }
                }
            }
        }
    }
    has_all || req_caps.iter().all(|req| granted.contains(req))
}

/// Status summary for an installed Linux privilege helper next to `bedside`.
/// `getcap_out` is `Some(stdout)` when `getcap` ran and exited 0, or `None`
/// when `getcap` is unavailable or failed.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn linux_helper_status_line(bedside_bin: &Path, helper_bin: &Path, name: &str, req_caps: &[&str], getcap_out: Option<&str>) -> Option<String> {
    let hmeta = std::fs::metadata(helper_bin).ok()?;
    let caps_joined = req_caps.join(",");
    let stale = std::fs::metadata(bedside_bin)
        .ok()
        .and_then(|bm| bm.modified().ok().zip(hmeta.modified().ok()))
        .is_some_and(|(bt, ht)| bt.duration_since(ht).is_ok_and(|d| d.as_secs() > 60));
    let mut msg = match getcap_out {
        Some(out) if getcap_has_effective_caps(out, req_caps) => format!("{name}: ok ({})", helper_bin.display()),
        Some(_) => format!("{name}: missing caps (sudo setcap {caps_joined}=ep {})", helper_bin.display()),
        None => format!("{name}: installed ({}; getcap unavailable)", helper_bin.display()),
    };
    if stale {
        msg.push_str("  [warning: older than bedside binary]");
    }
    Some(msg)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn print_linux_helper_status(bedside_bin: &Path) {
    let Some(dir) = bedside_bin.parent() else { return };
    for (name, caps) in [
        ("bedside-read", &["cap_dac_read_search"][..]),
        ("bedside-smart", &["cap_dac_read_search", "cap_sys_rawio", "cap_sys_admin"][..]),
        ("bedside-vcio", &["cap_dac_override"][..]),
    ] {
        let p = dir.join(name);
        if !p.exists() {
            continue;
        }
        let cap_out = Command::new("getcap").arg(&p).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        // bedside-vcio is Raspberry Pi VideoCore-only: skip it on machines
        // without /dev/vcio unless capabilities were explicitly granted.
        if name == "bedside-vcio" && !Path::new("/dev/vcio").exists() && !cap_out.as_deref().is_some_and(|out| getcap_has_effective_caps(out, caps)) {
            continue;
        }
        if let Some(line) = linux_helper_status_line(bedside_bin, &p, name, caps, cap_out.as_deref()) {
            println!("{line}");
        }
    }
}

/// Compare an installed helper binary (`helper_bin`) against the running
/// `bedside` binary (`current_bin`). Returns `None` if `helper_bin` does not
/// exist or either file cannot be opened, `Some(false)` if they are the same
/// file or have identical bytes, and `Some(true)` if the helper copy is stale
/// after an upgrade.
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
pub(super) fn helper_binary_stale(current_bin: &Path, helper_bin: &Path) -> Option<bool> {
    if !helper_bin.exists() {
        return None;
    }
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(current_bin), std::fs::canonicalize(helper_bin))
        && a == b
    {
        return Some(false);
    }
    let mut fa = std::fs::File::open(current_bin).ok()?;
    let mut fb = std::fs::File::open(helper_bin).ok()?;
    if fa.metadata().ok()?.len() != fb.metadata().ok()?.len() {
        return Some(true);
    }
    use std::io::Read as _;
    let mut ba = vec![0u8; 64 * 1024];
    let mut bb = vec![0u8; 64 * 1024];
    loop {
        let na = fa.read(&mut ba).ok()?;
        if na == 0 {
            return Some(false);
        }
        fb.read_exact(&mut bb[..na]).ok()?;
        if ba[..na] != bb[..na] {
            return Some(true);
        }
    }
}

/// Extract the executable path from `sc.exe qc <service>` output
/// (`BINARY_PATH_NAME : "C:\path\bedside.exe" win-helper ...`).
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(super) fn parse_sc_binary_path(qc_out: &str) -> Option<String> {
    let line = qc_out.lines().find(|l| l.trim_start().starts_with("BINARY_PATH_NAME"))?;
    let (_, rhs) = line.split_once(':')?;
    let s = rhs.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('"') {
        let end = rest.find('"')?;
        let p = &rest[..end];
        return (!p.is_empty()).then(|| p.to_string());
    }
    let p = s.split_whitespace().next()?;
    (!p.is_empty()).then(|| p.to_string())
}

#[cfg(windows)]
pub(super) fn warn_if_win_helper_stale(current_bin: &str) {
    let Some(qc) = capture(&["sc.exe", "qc", WIN_HELPER_SERVICE]) else { return };
    let Some(svc_bin) = parse_sc_binary_path(&qc) else { return };
    let svc_path = Path::new(&svc_bin);
    if !svc_path.exists() {
        println!(
            "warning: {WIN_HELPER_SERVICE} points to missing binary {svc_bin} (update with: bedside service enable --helper as Administrator; add --pawnio to opt back in)"
        );
    } else if helper_binary_stale(Path::new(current_bin), svc_path) == Some(true) {
        println!(
            "warning: {WIN_HELPER_SERVICE} binary ({svc_bin}) differs from {current_bin} (update with: bedside service enable --helper as Administrator; add --pawnio to opt back in)"
        );
    }
}

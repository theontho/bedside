//! `bedside service enable | disable | status`: run the daemon as a user
//! service, opt-in per machine.
//!
//! - Linux: a systemd user unit, `~/.config/systemd/user/bedside.service`
//!   (contrib/bedside.service); enable = install it, enable at login,
//!   (re)start now; disable = stop and disable (the file stays).
//! - macOS: a LaunchAgent, `~/Library/LaunchAgents/com.theontho.bedside.plist`
//!   (contrib/com.theontho.bedside.plist); enable = install it, clear the
//!   launchd "disabled" override and (re)load it; disable = set the override
//!   (so it stays off across logins) and unload it.
//! - Windows: by default, a Task Scheduler task, `bedside`
//!   (contrib/bedside-task.xml), run as the user at boot and at logon (S4U:
//!   no stored password, no console window); enable = register it (replacing
//!   an older one), stop what runs and start it now; disable = stop it and
//!   disable the task. With `--system` (from an elevated Administrator shell),
//!   registers a native Windows Service (`bedside`, running as LocalSystem at
//!   boot before any interactive login) via `sc.exe` and
//!   `bedside daemon --windows-service`, keeping config, data and logs under
//!   `%ProgramData%\bedside` by default.
//!
//! The service runs the binary that ran `service enable`. `--dry-run`
//! prints the steps instead.
use crate::config::Config;
use crate::sys;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const UNIT: &str = "bedside.service";
pub const LABEL: &str = "com.theontho.bedside";
#[cfg(unix)]
pub const HELPER_LABEL: &str = "com.theontho.bedside-helper";
/// The root-owned copy of bedside the helper runs from.
#[cfg(unix)]
pub const HELPER_BIN: &str = "/Library/PrivilegedHelperTools/bedside";
const SYSTEMD_UNIT: &str = include_str!("../contrib/bedside.service");
const PLIST: &str = include_str!("../contrib/com.theontho.bedside.plist");
#[cfg(unix)]
const HELPER_PLIST: &str = include_str!("../contrib/com.theontho.bedside-helper.plist");
pub const TASK: &str = "bedside";
pub const WIN_SERVICE: &str = "bedside";
pub const WIN_SERVICE_DISPLAY: &str = "bedside daemon";
pub const WIN_SERVICE_DESC: &str = "bedside daemon: samples the machine and serves the read-only API";
pub const WIN_SYSTEM_PIPE: &str = r"\\.\pipe\bedside-system";
pub const WIN_HELPER_SERVICE: &str = "bedside-helper";
pub const WIN_HELPER_DISPLAY: &str = "bedside PerfLib helper";
pub const WIN_HELPER_DESC: &str = "bedside read-only PerfLib V2 helper: serves energy meter, thermal zones and CPU clocks to local bedside processes";
const TASK_XML: &str = include_str!("../contrib/bedside-task.xml");

#[derive(Default, Clone, Debug)]
pub struct Opts {
    pub dry_run: bool,
    pub system: bool,
    /// Windows: manage the optional LocalSystem PerfLib V2 helper service (`bedside-helper`)
    pub helper: bool,
    pub pawnio: bool,
    /// `helper-plist`: the helper also reads environments
    pub allow_env: bool,
    pub config: Option<String>,
    pub data: Option<String>,
    pub socket: Option<String>,
}

#[derive(Debug, PartialEq)]
enum Step {
    /// create the parent directory and write the file (if it differs)
    Write(PathBuf, String),
    /// create the parent directory and write the file only if it does not exist
    WriteIfAbsent(PathBuf, String),
    /// the same as UTF-16LE with a byte-order mark (schtasks reads task XML so)
    WriteUtf16(PathBuf, String),
    Mkdir(PathBuf),
    /// a command that must succeed
    Run(Vec<String>),
    /// a command whose failure is fine (unloading what is not loaded)
    Try(Vec<String>),
    /// wait (up to 10 s) until `launchctl print TARGET` fails
    WaitUnloaded(String),
    /// wait (up to 10 s) until `sc.exe query SERVICE` reports stopped or absent
    WaitServiceStopped(String),
    /// Windows: ask the daemon serving this pipe to stop, and wait (up to
    /// 10 s) until it let go of its data directory
    StopDaemon(String, PathBuf),
    /// Windows: fail when this exists and belongs to anyone but the
    /// administrators or the system, or is a link
    CheckOwner(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Os {
    Linux,
    Mac,
    Windows,
}

struct Env {
    os: Os,
    bin: String,
    home: String,
    uid: u32,
    /// systemd user unit directory; on Windows where the task XML is kept
    unit_dir: PathBuf,
    /// Windows: the SID of the user the task runs as
    user: String,
    /// Windows: `%ProgramData%\bedside`, default config/data/log dir for `--system`
    program_data: PathBuf,
    /// the daemon's socket or pipe, and its data directory
    socket: String,
    data: PathBuf,
}

fn cmd(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn render_unit(bin: &str) -> String {
    let exec = if bin.contains(char::is_whitespace) { format!("\"{bin}\"") } else { bin.to_string() };
    SYSTEMD_UNIT.replace("%h/.local/bin/bedside", &exec)
}

/// `s` as XML text.
fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn render_plist(bin: &str, home: &str) -> String {
    PLIST.replace("@HOME@/.local/bin/bedside", &esc(bin)).replace("@HOME@", &esc(home))
}

/// The daemon's log on Windows, beside the task file (a task's console is
/// hidden, so its messages would be lost).
const LOG_FILE: &str = "bedside.log";

fn render_task(bin: &str, user: &str, log: &str) -> String {
    TASK_XML.replace("@BIN@", &esc(bin)).replace("@USER@", &esc(user)).replace("@LOG@", &esc(log))
}

/// The helper's LaunchDaemon: it serves the user `uid` only (and root).
#[cfg(unix)]
fn render_helper_plist(bin: &str, uid: u32, allow_env: bool) -> String {
    let user = format!("<string>{uid}</string>\n");
    let flag = if allow_env { "\t\t<string>--allow-env</string>\n" } else { "" };
    HELPER_PLIST.replace("@BIN@", &esc(bin)).replace("<string>@UID@</string>\n", &(user + flag))
}

/// `service helper-plist`: the plist on stdout and how to install it on
/// stderr, when the program is one only root can change.
#[cfg(unix)]
fn helper_plist(env: &Env, allow_env: bool) -> io::Result<()> {
    let flag = if allow_env { " --allow-env" } else { "" };
    let install = |bin: &str| {
        format!(
            "  {bin} service helper-plist{flag} | sudo tee /Library/LaunchDaemons/{HELPER_LABEL}.plist >/dev/null
  sudo chown root:wheel /Library/LaunchDaemons/{HELPER_LABEL}.plist
  sudo chmod 644 /Library/LaunchDaemons/{HELPER_LABEL}.plist
  sudo launchctl bootstrap system /Library/LaunchDaemons/{HELPER_LABEL}.plist"
        )
    };
    if let Err(e) = crate::macos_helper::check_root_owned(Path::new(&env.bin)) {
        crate::elog!("the helper runs as root, so only from a program nobody else can replace: {e}");
        eprintln!(
            "Install a copy that belongs to root (again after each update), and make the plist with it:
  sudo mkdir -p /Library/PrivilegedHelperTools
  sudo install -o root -g wheel -m 755 \"{}\" {HELPER_BIN}
{}",
            env.bin,
            install(HELPER_BIN)
        );
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "NotRootOwned"));
    }
    // the person, also when this runs under sudo
    let uid = sys::getenv("SUDO_UID").filter(|_| env.uid == 0).and_then(|u| u.parse().ok()).unwrap_or(env.uid);
    print!("{}", render_helper_plist(&env.bin, uid, allow_env));
    eprintln!(
        "\n# Optional macOS root helper, for uid {uid} (read-only socket /var/run/bedside-helper.sock). Install:
{}
# Uninstall:
  sudo launchctl bootout system/{HELPER_LABEL}
  sudo rm -f /Library/LaunchDaemons/{HELPER_LABEL}.plist {HELPER_BIN}",
        install(&format!("\"{}\"", env.bin))
    );
    Ok(())
}

/// What to tell about `loginctl show-user UID -p Linger --value`: without
/// lingering, systemd ends a user's services at logout and starts them at
/// login.
fn linger_note(answer: Option<&str>) -> Option<&'static str> {
    (answer == Some("no"))
        .then_some("lingering is off: the daemon stops when you log out and starts when you log in; to keep it running: loginctl enable-linger")
}

fn linger(uid: u32) -> Option<&'static str> {
    linger_note(capture(&["loginctl", "show-user", &uid.to_string(), "-p", "Linger", "--value"]).as_deref())
}

/// The event that asks the Windows daemon serving the pipe `socket` to stop
/// (ending its task ends the process at once, in the middle of a write).
#[cfg(any(windows, test))]
pub fn stop_event_name(socket: &str) -> String {
    let leaf = socket.rsplit(['\\', '/']).next().unwrap_or("").to_ascii_lowercase();
    format!("Global\\bedside-stop-{}", leaf.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '.', "_"))
}

/// Quote one argument for a Windows `CommandLineToArgvW` command line (used in
/// `sc.exe binPath=`).
fn win_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in s.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(c);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Join a Windows directory and file name with `\` even when tested on Unix.
fn join_win(dir: &Path, leaf: &str) -> String {
    let base = dir.to_string_lossy();
    let trimmed = base.trim_end_matches(['\\', '/']);
    format!("{trimmed}\\{leaf}")
}

const DEFAULT_SYSTEM_CONFIG: &str = "# bedside Windows Service configuration\n";

/// Whether `path` is inside one of `roots` (Windows paths, any case), without
/// a way back out of it.
fn is_under(path: &str, roots: &[&str]) -> bool {
    let norm = |p: &str| p.trim().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
    let p = norm(path);
    !p.split('\\').any(|c| c == "..") && roots.iter().map(|r| norm(r)).any(|r| !r.is_empty() && p.starts_with(&format!("{r}\\")))
}

/// Whether a LocalSystem service may run `bin` with these paths: the
/// program, and a config outside the data directory (whose owner and access
/// are checked and set), only from where Windows lets nobody but
/// administrators write (`machine`: Program Files, the system directory).
fn check_system_paths(bin: &str, config: &str, data: &str, user: &[&str], machine: &[&str]) -> Result<(), (String, &'static str)> {
    let admin_only = |p: &str| is_under(p, machine) && !is_unsafe_system_path(p, user);
    if !admin_only(bin) {
        return Err((
            format!(
                "refusing to run '{bin}' as LocalSystem: install bedside.exe where only administrators can write, such as 'C:\\Program Files\\bedside\\bin'"
            ),
            "UnsafeSystemBinPath",
        ));
    }
    let d = data.trim().replace('/', "\\");
    if is_unsafe_system_path(data, user) || d.split('\\').any(|c| c == "..") || d.trim_end_matches('\\').len() < 3 {
        return Err((
            format!("refusing to use '{data}' as a LocalSystem service's data directory; use '%ProgramData%\\bedside' or another directory of its own"),
            "UnsafeSystemDataPath",
        ));
    }
    if !is_under(config, &[data]) && !admin_only(config) {
        return Err((
            format!("refusing the config '{config}' for a LocalSystem service: keep it in the data directory or under 'C:\\Program Files'"),
            "UnsafeSystemDataPath",
        ));
    }
    Ok(())
}

/// True when `path` sits under a user-writable profile or temp location that
/// must not hold a LocalSystem service executable or its config/data.
fn is_unsafe_system_path(path: &str, user_roots: &[&str]) -> bool {
    let norm = path.trim().replace('/', "\\");
    let low = norm.trim_end_matches('\\').to_ascii_lowercase();
    for r in user_roots {
        let rl = r.trim().replace('/', "\\").trim_end_matches('\\').to_ascii_lowercase();
        if !rl.is_empty() && (low == rl || low.starts_with(&format!("{rl}\\"))) {
            return true;
        }
    }
    // Reject `<drive>:\Users\...` and `...\AppData\...` / `...\Temp\...`
    let b = low.as_bytes();
    if b.len() >= 9 && b[0].is_ascii_alphabetic() && b[1] == b':' && low[2..].starts_with("\\users\\") {
        return true;
    }
    low.contains("\\appdata\\") || low.contains("\\temp\\") || low.ends_with("\\temp")
}

/// Resolve a relative filesystem override against `cwd`, leaving named-pipe
/// addresses (`\\.\pipe\...`) and already-absolute paths untouched.
fn resolve_win_override(raw: &str, cwd: &Path) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with(r"\\.\pipe\")
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with('/')
        || (trimmed.len() >= 3 && trimmed.as_bytes()[0].is_ascii_alphabetic() && trimmed.as_bytes()[1] == b':' && matches!(trimmed.as_bytes()[2], b'\\' | b'/'))
    {
        return trimmed.to_string();
    }
    cwd.join(trimmed).to_string_lossy().into_owned()
}

/// Resolve `(config, data, socket, log)` for the Windows `--system` service.
fn win_service_paths(env: &Env, opts: &Opts) -> (String, String, String, String) {
    let data = opts.data.clone().unwrap_or_else(|| env.program_data.to_string_lossy().into_owned());
    let config = opts.config.clone().unwrap_or_else(|| join_win(Path::new(&data), "config.toml"));
    let socket = opts.socket.clone().unwrap_or_else(|| WIN_SYSTEM_PIPE.to_string());
    let log = join_win(Path::new(&data), LOG_FILE);
    (config, data, socket, log)
}

fn render_win_service_bin_path(bin: &str, config: &str, data: &str, socket: &str, log: &str) -> String {
    format!(
        "{} daemon --windows-service --config {} --data {} --socket {} --log {}",
        win_quote(bin),
        win_quote(config),
        win_quote(data),
        win_quote(socket),
        win_quote(log),
    )
}

fn render_win_helper_bin_path(bin: &str, socket: Option<&str>) -> String {
    match socket {
        Some(s) if !s.is_empty() => format!("{} win-helper --windows-service --socket {}", win_quote(bin), win_quote(s)),
        _ => format!("{} win-helper --windows-service", win_quote(bin)),
    }
}

fn plan(env: &Env, verb: &str, opts: &Opts) -> Option<Vec<Step>> {
    if opts.helper {
        return match (env.os, verb) {
            (Os::Windows, "enable") => {
                let mut bin_path = render_win_helper_bin_path(&env.bin, opts.socket.as_deref());
                if opts.pawnio {
                    bin_path.push_str(" --pawnio");
                }
                Some(vec![
                    Step::Try(cmd(&["sc.exe", "stop", WIN_HELPER_SERVICE])),
                    Step::WaitServiceStopped(WIN_HELPER_SERVICE.into()),
                    Step::Try(cmd(&["sc.exe", "create", WIN_HELPER_SERVICE, "binPath=", &bin_path, "start=", "auto", "DisplayName=", WIN_HELPER_DISPLAY])),
                    Step::Run(cmd(&["sc.exe", "config", WIN_HELPER_SERVICE, "binPath=", &bin_path, "start=", "auto", "DisplayName=", WIN_HELPER_DISPLAY])),
                    Step::Run(cmd(&["sc.exe", "description", WIN_HELPER_SERVICE, WIN_HELPER_DESC])),
                    Step::Run(cmd(&["sc.exe", "failure", WIN_HELPER_SERVICE, "reset=", "86400", "actions=", "restart/60000/restart/60000/restart/60000"])),
                    Step::Run(cmd(&["sc.exe", "failureflag", WIN_HELPER_SERVICE, "1"])),
                    Step::Run(cmd(&["sc.exe", "start", WIN_HELPER_SERVICE])),
                ])
            }
            (Os::Windows, "disable") => Some(vec![
                Step::Try(cmd(&["sc.exe", "stop", WIN_HELPER_SERVICE])),
                Step::WaitServiceStopped(WIN_HELPER_SERVICE.into()),
                Step::Run(cmd(&["sc.exe", "config", WIN_HELPER_SERVICE, "start=", "disabled"])),
            ]),
            _ => None,
        };
    }
    let ctl = |a: &[&str]| {
        let mut v = cmd(&["systemctl", "--user"]);
        v.extend(cmd(a));
        v
    };
    let domain = format!("gui/{}", env.uid);
    let target = format!("{domain}/{LABEL}");
    let plist = format!("{}/Library/LaunchAgents/{LABEL}.plist", env.home);
    Some(match (env.os, verb, opts.system) {
        (Os::Linux, "enable", false) => vec![
            Step::Write(env.unit_dir.join(UNIT), render_unit(&env.bin)),
            Step::Run(ctl(&["daemon-reload"])),
            Step::Run(ctl(&["enable", UNIT])),
            Step::Run(ctl(&["restart", UNIT])),
        ],
        (Os::Linux, "disable", false) => vec![Step::Run(ctl(&["disable", "--now", UNIT]))],
        (Os::Mac, "enable", false) => vec![
            Step::Mkdir(format!("{}/Library/Logs", env.home).into()),
            Step::Write(plist.clone().into(), render_plist(&env.bin, &env.home)),
            Step::Run(cmd(&["launchctl", "enable", &target])),
            Step::Try(cmd(&["launchctl", "bootout", &target])),
            // bootout returns before the old job is gone; bootstrapping too
            // early fails with "Bootstrap failed: 5: Input/output error"
            Step::WaitUnloaded(target.clone()),
            Step::Run(cmd(&["launchctl", "bootstrap", &domain, &plist])),
        ],
        (Os::Mac, "disable", false) => vec![Step::Run(cmd(&["launchctl", "disable", &target])), Step::Try(cmd(&["launchctl", "bootout", &target]))],
        (Os::Windows, "enable", false) => {
            let xml = env.unit_dir.join("bedside-task.xml");
            let xs = xml.to_string_lossy().into_owned();
            let log = env.unit_dir.join(LOG_FILE);
            vec![
                Step::WriteUtf16(xml, render_task(&env.bin, &env.user, &log.to_string_lossy())),
                Step::StopDaemon(env.socket.clone(), env.data.clone()),
                Step::Try(cmd(&["schtasks", "/End", "/TN", TASK])),
                Step::Run(cmd(&["schtasks", "/Create", "/TN", TASK, "/XML", &xs, "/F"])),
                Step::Run(cmd(&["schtasks", "/Run", "/TN", TASK])),
            ]
        }
        (Os::Windows, "disable", false) => {
            vec![
                Step::StopDaemon(env.socket.clone(), env.data.clone()),
                Step::Try(cmd(&["schtasks", "/End", "/TN", TASK])),
                Step::Run(cmd(&["schtasks", "/Change", "/TN", TASK, "/DISABLE"])),
            ]
        }
        (Os::Windows, "enable", true) => {
            let (config, data, socket, log) = win_service_paths(env, opts);
            let bin_path = render_win_service_bin_path(&env.bin, &config, &data, &socket, &log);
            // (*S-1-5-32-544: the local Administrators group)
            let own = |p: &str| Step::Run(cmd(&["icacls", p, "/setowner", "*S-1-5-32-544"]));
            let mut steps = vec![
                // any user can make directories in %ProgramData%: one made
                // before the service was installed is its maker's, who can
                // always change its access again
                Step::CheckOwner(PathBuf::from(&data)),
                Step::Mkdir(PathBuf::from(&data)),
                own(&data),
                // Lock down the service data/config directory to SYSTEM and local Administrators
                // using locale-independent well-known SIDs so pre-created user ACEs cannot tamper
                // with config.toml loaded by LocalSystem.
                Step::Run(cmd(&["icacls", &data, "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "/grant:r", "*S-1-5-32-544:(OI)(CI)F"])),
                Step::CheckOwner(PathBuf::from(&data)),
            ];
            if opts.config.is_none() {
                steps.push(Step::CheckOwner(PathBuf::from(&config)));
                steps.push(Step::WriteIfAbsent(PathBuf::from(&config), DEFAULT_SYSTEM_CONFIG.into()));
                steps.push(own(&config));
            } else if is_under(&config, &[&data]) {
                steps.push(Step::CheckOwner(PathBuf::from(&config)));
            }
            steps.extend([
                Step::Try(cmd(&["sc.exe", "stop", WIN_SERVICE])),
                Step::WaitServiceStopped(WIN_SERVICE.into()),
                Step::Try(cmd(&["sc.exe", "create", WIN_SERVICE, "binPath=", &bin_path, "start=", "auto", "DisplayName=", WIN_SERVICE_DISPLAY])),
                Step::Run(cmd(&["sc.exe", "config", WIN_SERVICE, "binPath=", &bin_path, "start=", "auto", "DisplayName=", WIN_SERVICE_DISPLAY])),
                Step::Run(cmd(&["sc.exe", "description", WIN_SERVICE, WIN_SERVICE_DESC])),
                Step::Run(cmd(&["sc.exe", "failure", WIN_SERVICE, "reset=", "86400", "actions=", "restart/60000/restart/60000/restart/60000"])),
                Step::Run(cmd(&["sc.exe", "failureflag", WIN_SERVICE, "1"])),
                Step::Run(cmd(&["sc.exe", "start", WIN_SERVICE])),
            ]);
            steps
        }
        (Os::Windows, "disable", true) => vec![
            Step::Try(cmd(&["sc.exe", "stop", WIN_SERVICE])),
            Step::WaitServiceStopped(WIN_SERVICE.into()),
            Step::Run(cmd(&["sc.exe", "config", WIN_SERVICE, "start=", "disabled"])),
        ],
        _ => return None,
    })
}

fn describe(s: &Step) -> String {
    match s {
        Step::Write(p, _) | Step::WriteUtf16(p, _) => format!("write {}", p.display()),
        Step::WriteIfAbsent(p, _) => format!("write {} (if absent)", p.display()),
        Step::Mkdir(p) => format!("mkdir -p {}", p.display()),
        Step::Run(a) => a.join(" "),
        Step::Try(a) => format!("{} (may fail)", a.join(" ")),
        Step::WaitUnloaded(t) => format!("wait until {t} is unloaded"),
        Step::WaitServiceStopped(n) => format!("wait until Windows Service {n} is stopped"),
        Step::StopDaemon(s, _) => format!("ask the daemon on {s} to stop and wait for it"),
        Step::CheckOwner(p) => format!("check that {} is absent or belongs to the administrators", p.display()),
    }
}

fn run_cmd(a: &[String]) -> io::Result<bool> {
    Ok(Command::new(&a[0]).args(&a[1..]).status()?.success())
}

fn execute(steps: &[Step]) -> io::Result<()> {
    for s in steps {
        match s {
            Step::Mkdir(p) => sys::mkdirp(p)?,
            Step::Write(p, text) => {
                if let Some(dir) = p.parent() {
                    sys::mkdirp(dir)?;
                }
                if std::fs::read_to_string(p).ok().as_deref() != Some(text.as_str()) {
                    std::fs::write(p, text)?;
                    println!("wrote {}", p.display());
                }
            }
            Step::WriteIfAbsent(p, text) => {
                if !p.exists() {
                    if let Some(dir) = p.parent() {
                        sys::mkdirp(dir)?;
                    }
                    std::fs::write(p, text)?;
                    println!("wrote {}", p.display());
                }
            }
            Step::WriteUtf16(p, text) => {
                if let Some(dir) = p.parent() {
                    sys::mkdirp(dir)?;
                }
                let mut b = vec![0xFF, 0xFE];
                b.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
                std::fs::write(p, b)?;
                println!("wrote {}", p.display());
            }
            Step::Run(a) => {
                if !run_cmd(a)? {
                    crate::elog!("failed: {}", a.join(" "));
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "ServiceCommandFailed"));
                }
            }
            Step::Try(a) => {
                let _ = Command::new(&a[0]).args(&a[1..]).stderr(std::process::Stdio::null()).status();
            }
            Step::WaitUnloaded(t) => {
                for _ in 0..50 {
                    let loaded = Command::new("launchctl")
                        .args(["print", t])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success());
                    if !loaded {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
            #[cfg(windows)]
            Step::StopDaemon(socket, data) => crate::win::service::stop_daemon(&stop_event_name(socket), &data.join("lock")),
            #[cfg(windows)]
            Step::CheckOwner(p) => crate::win::service::check_owner(p)?,
            #[cfg(not(windows))]
            Step::StopDaemon(..) | Step::CheckOwner(_) => {}
            Step::WaitServiceStopped(name) => {
                for _ in 0..50 {
                    let Ok(out) = Command::new("sc.exe").args(["query", name]).output() else {
                        break;
                    };
                    if !out.status.success() {
                        break;
                    }
                    let text = String::from_utf8_lossy(&out.stdout);
                    if matches!(sc_query_state(&text), None | Some("stopped")) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
    }
    Ok(())
}

fn capture(a: &[&str]) -> Option<String> {
    let out = Command::new(a[0]).args(&a[1..]).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// "state = running" from `launchctl print`.
fn launchd_state(text: &str) -> Option<&str> {
    text.lines().find_map(|l| l.trim().strip_prefix("state = "))
}

/// Parse the state token from `sc.exe query` output (locale-independent: the
/// state keyword after `:` is always English, e.g. `4  RUNNING`).
fn sc_query_state(text: &str) -> Option<&'static str> {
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
fn sc_start_type(text: &str) -> Option<&'static str> {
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

fn query_win_service_named(name: &str) -> Option<(&'static str, Option<&'static str>)> {
    let out = Command::new("sc.exe").args(["query", name]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let state = sc_query_state(&String::from_utf8_lossy(&out.stdout))?;
    let start = capture(&["sc.exe", "qc", name]).and_then(|t| sc_start_type(&t));
    Some((state, start))
}

fn query_win_service() -> Option<(&'static str, Option<&'static str>)> {
    query_win_service_named(WIN_SERVICE)
}

fn status(env: &Env, cfg: &Config, opts: &Opts) -> io::Result<()> {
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
                Some((state, Some(start))) => println!("service {WIN_HELPER_SERVICE}: {state} ({start})"),
                Some((state, None)) => println!("service {WIN_HELPER_SERVICE}: {state}"),
                None => println!("service {WIN_HELPER_SERVICE}: not installed"),
            }
            #[cfg(windows)]
            {
                if crate::win_helper::probe_pipe(&pipe) {
                    println!("helper pipe {pipe}: active");
                    println!("PawnIO CPU power: {}", crate::win_helper::power_status(&pipe));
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
            let (_config, data, socket, log) = win_service_paths(env, opts);
            match query_win_service() {
                Some((state, Some(start))) => println!("service {WIN_SERVICE}: {state} ({start})  ·  log {log}"),
                Some((state, None)) => println!("service {WIN_SERVICE}: {state}  ·  log {log}"),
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
            if let Some((svc_state, start)) = query_win_service() {
                let (_config, _data, _socket, log) = win_service_paths(env, opts);
                match start {
                    Some(st) => println!("service {WIN_SERVICE}: {svc_state} ({st})  ·  log {log}"),
                    None => println!("service {WIN_SERVICE}: {svc_state}  ·  log {log}"),
                }
            }
            #[cfg(windows)]
            {
                let hpipe = crate::win_helper::pipe_path();
                if crate::win_helper::probe_pipe(&hpipe) {
                    println!("{WIN_HELPER_SERVICE}: active ({hpipe})");
                    println!("PawnIO CPU power: {}", crate::win_helper::power_status(&hpipe));
                } else {
                    println!("{WIN_HELPER_SERVICE}: not running (optional; 'bedside service enable --helper' as Administrator for PerfLib V2)");
                    if cfg!(target_arch = "x86_64") {
                        println!("Optional CPU power: see INSTALL.md before enabling --helper --pawnio");
                    }
                }
                warn_if_win_helper_stale(&env.bin);
            }
        }
        Os::Mac => {
            let target = format!("gui/{}/{LABEL}", env.uid);
            let out = Command::new("launchctl").args(["print", &target]).output()?;
            let text = String::from_utf8_lossy(&out.stdout);
            let state = if out.status.success() { launchd_state(&text).unwrap_or("loaded").to_string() } else { "not loaded".into() };
            let file = Path::new(&env.home).join(format!("Library/LaunchAgents/{LABEL}.plist"));
            let installed = if file.exists() { "installed" } else { "not installed" };
            println!("{LABEL}: {state} ({installed})");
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
fn getcap_has_effective_caps(getcap_out: &str, req_caps: &[&str]) -> bool {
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
fn linux_helper_status_line(bedside_bin: &Path, helper_bin: &Path, name: &str, req_caps: &[&str], getcap_out: Option<&str>) -> Option<String> {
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
fn print_linux_helper_status(bedside_bin: &Path) {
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
fn helper_binary_stale(current_bin: &Path, helper_bin: &Path) -> Option<bool> {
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
    let mut ba = [0u8; 64 * 1024];
    let mut bb = [0u8; 64 * 1024];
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
fn parse_sc_binary_path(qc_out: &str) -> Option<String> {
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
fn warn_if_win_helper_stale(current_bin: &str) {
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

/// A package manager's path for the binary that survives upgrades, for one
/// that canonicalizes into a versioned directory the next upgrade deletes:
/// Homebrew's `<prefix>/Cellar/bedside/<version>/bin/bedside` is also
/// `<prefix>/opt/bedside/bin/bedside`, and Scoop's
/// `...\apps\bedside\<version>\bedside.exe` is also `...\apps\bedside\current\bedside.exe`.
fn unversioned(bin: &str) -> Option<String> {
    for (marker, sep) in [("/Cellar/bedside/", '/'), ("\\apps\\bedside\\", '\\')] {
        let Some(at) = bin.find(marker) else { continue };
        let rest = &bin[at + marker.len()..];
        let (_version, tail) = rest.split_once(sep)?;
        return Some(if sep == '/' { format!("{}/opt/bedside/{tail}", &bin[..at]) } else { format!("{}{marker}current\\{tail}", &bin[..at]) });
    }
    None
}

fn this_env(cfg: &Config) -> io::Result<Env> {
    let exe = std::env::current_exe()?;
    let bin = std::fs::canonicalize(&exe).unwrap_or(exe).to_string_lossy().into_owned();
    let home = sys::home();
    // canonicalize gives \\?\C:\...: the task wants a plain path
    let bin = bin.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(bin);
    let bin = match unversioned(&bin) {
        Some(stable) if std::path::Path::new(&stable).exists() => stable,
        _ => bin,
    };
    let unit_dir = match sys::getenv("XDG_CONFIG_HOME") {
        _ if sys::IS_WINDOWS => crate::config::state_home().join(crate::config::APP),
        Some(x) => PathBuf::from(x).join("systemd/user"),
        None => PathBuf::from(&home).join(".config/systemd/user"),
    };
    #[cfg(windows)]
    let user = crate::win::procs::my_sid().ok_or_else(|| io::Error::other("cannot read this user's SID"))?;
    #[cfg(unix)]
    let user = String::new();
    let program_data = if sys::IS_WINDOWS {
        PathBuf::from(sys::getenv("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into())).join(crate::config::APP)
    } else {
        PathBuf::new()
    };
    Ok(Env {
        os: if sys::IS_MACOS {
            Os::Mac
        } else if sys::IS_WINDOWS {
            Os::Windows
        } else {
            Os::Linux
        },
        bin,
        home,
        uid: sys::uid(),
        unit_dir,
        user,
        program_data,
        socket: cfg.socket.clone(),
        data: cfg.data_dir.clone(),
    })
}

pub fn run(cfg: &Config, verb: Option<&str>, mut opts: Opts) -> io::Result<()> {
    let env = this_env(cfg)?;
    let verb = verb.unwrap_or("status");
    if (opts.system || opts.helper) && env.os != Os::Windows {
        crate::elog!("--system and --helper are only supported on Windows (on Linux/macOS, bedside service manages the user service)");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BadArgs"));
    }
    if opts.pawnio {
        if !opts.helper || verb != "enable" || !cfg!(all(windows, target_arch = "x86_64")) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "--pawnio requires service enable --helper on Windows x64"));
        }
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            if crate::win::procs::arch_of(std::process::id()) != Some("x64") {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "--pawnio requires native x64, not emulation"));
            }
            if !opts.dry_run {
                crate::win_helper::check_install()?;
            }
        }
        println!(
            "Opting into CPU power for local readers via a separately installed kernel driver. See INSTALL.md for trust and crash risks; no driver will be installed."
        );
    }
    if opts.system && opts.helper {
        crate::elog!("--system and --helper cannot be combined");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BadArgs"));
    }
    if (opts.system || opts.helper) && verb == "enable" {
        let cwd = std::env::current_dir()?;
        if let Some(c) = opts.config.as_deref() {
            opts.config = Some(resolve_win_override(c, &cwd));
        }
        if let Some(d) = opts.data.as_deref() {
            opts.data = Some(resolve_win_override(d, &cwd));
        }
        if let Some(s) = opts.socket.as_deref() {
            opts.socket = Some(resolve_win_override(s, &cwd));
        }
        let local_app = sys::getenv("LOCALAPPDATA").unwrap_or_default();
        let app_data = sys::getenv("APPDATA").unwrap_or_default();
        let temp = sys::getenv("TEMP").unwrap_or_default();
        let tmp = sys::getenv("TMP").unwrap_or_default();
        let roots = [env.home.as_str(), local_app.as_str(), app_data.as_str(), temp.as_str(), tmp.as_str()];
        let machine: Vec<String> = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)", "SystemRoot"].iter().filter_map(|v| sys::getenv(v)).collect();
        let machine: Vec<&str> = machine.iter().map(String::as_str).collect();
        let (config_p, data_p, _, _) = win_service_paths(&env, &opts);
        if let Err((why, name)) = check_system_paths(&env.bin, &config_p, &data_p, &roots, &machine) {
            crate::elog!("{why}");
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, name));
        }
    }
    if verb == "status" {
        return status(&env, cfg, &opts);
    }
    if opts.allow_env && verb != "helper-plist" {
        crate::elog!("--allow-env only applies to helper-plist");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BadArgs"));
    }
    #[cfg(unix)]
    if verb == "helper-plist" {
        return helper_plist(&env, opts.allow_env);
    }
    let Some(steps) = plan(&env, verb, &opts) else {
        crate::elog!("usage: bedside service enable | disable | status | helper-plist [--system | --helper] [--dry-run]");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BadArgs"));
    };
    if opts.dry_run {
        for s in &steps {
            println!("{}", describe(s));
        }
        return Ok(());
    }
    if let Err(e) = execute(&steps) {
        if opts.system || opts.helper {
            let flag = if opts.helper { "--helper" } else { "--system" };
            crate::elog!("hint: {flag} manages a Windows Service and requires an elevated Administrator shell");
        }
        return Err(e);
    }
    match (verb, opts.system, opts.helper) {
        ("enable", _, true) => {
            println!("enabled: Windows Service {WIN_HELPER_SERVICE} runs now and at boot as LocalSystem (bedside service disable --helper stops it)")
        }
        ("disable", _, true) => println!("disabled: Windows Service {WIN_HELPER_SERVICE} is stopped and does not start at boot"),
        ("enable", true, false) => {
            println!("enabled: Windows Service {WIN_SERVICE} runs now and at boot as LocalSystem (bedside service disable --system stops it)")
        }
        ("disable", true, false) => println!("disabled: Windows Service {WIN_SERVICE} is stopped and does not start at boot"),
        ("enable", false, false) => {
            println!("enabled: the daemon runs now and at login (bedside service disable stops it)");
            if env.os == Os::Linux
                && let Some(note) = linger(env.uid)
            {
                println!("{note}");
            }
        }
        _ => println!("disabled: the daemon is stopped and does not start at login"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn env(os: Os) -> Env {
        Env {
            os,
            bin: "/opt/bedside bin/bedside".into(),
            home: "/home/ann".into(),
            uid: 501,
            unit_dir: "/home/ann/.config/systemd/user".into(),
            user: String::new(),
            program_data: PathBuf::new(),
            socket: String::new(),
            data: PathBuf::new(),
        }
    }

    #[test]
    fn unversioned_paths_survive_upgrades() {
        assert_eq!(unversioned("/opt/homebrew/Cellar/bedside/0.2.0/bin/bedside").as_deref(), Some("/opt/homebrew/opt/bedside/bin/bedside"));
        assert_eq!(
            unversioned("/home/linuxbrew/.linuxbrew/Cellar/bedside/0.2.0_1/bin/bedside").as_deref(),
            Some("/home/linuxbrew/.linuxbrew/opt/bedside/bin/bedside")
        );
        assert_eq!(unversioned(r"C:\Users\me\scoop\apps\bedside\0.2.0\bedside.exe").as_deref(), Some(r"C:\Users\me\scoop\apps\bedside\current\bedside.exe"));
        assert_eq!(unversioned("/home/me/.local/bin/bedside"), None);
        assert_eq!(unversioned("/usr/bin/bedside"), None);
    }

    #[test]
    #[cfg(unix)]
    fn linux_enable_writes_the_unit_and_starts_it() {
        let d = Opts::default();
        let steps = plan(&env(Os::Linux), "enable", &d).unwrap();
        let Step::Write(path, text) = &steps[0] else { panic!("{steps:?}") };
        assert_eq!(path, Path::new("/home/ann/.config/systemd/user/bedside.service"));
        assert!(text.contains("\nExecStart=\"/opt/bedside bin/bedside\" daemon\n"), "{text}");
        assert!(text.contains("Restart=always") && text.contains("WantedBy=default.target"));
        let cmds: Vec<String> = steps[1..].iter().map(describe).collect();
        assert_eq!(cmds, ["systemctl --user daemon-reload", "systemctl --user enable bedside.service", "systemctl --user restart bedside.service"]);
        let off: Vec<String> = plan(&env(Os::Linux), "disable", &d).unwrap().iter().map(describe).collect();
        assert_eq!(off, ["systemctl --user disable --now bedside.service"]);
        assert!(plan(&env(Os::Linux), "start", &d).is_none());
        assert!(plan(&env(Os::Linux), "enable", &Opts { system: true, ..d }).is_none());
        assert_eq!(render_unit("/usr/bin/bedside").lines().find(|l| l.starts_with("ExecStart")), Some("ExecStart=/usr/bin/bedside daemon"));
    }

    #[test]
    #[cfg(unix)]
    fn macos_enable_installs_and_loads_the_agent() {
        let d = Opts::default();
        let steps = plan(&env(Os::Mac), "enable", &d).unwrap();
        let text = steps.iter().find_map(|s| if let Step::Write(_, t) = s { Some(t) } else { None }).unwrap();
        assert!(text.contains("<string>/opt/bedside bin/bedside</string>"), "{text}");
        assert!(text.contains("<string>/home/ann/Library/Logs/bedside.log</string>"), "{text}");
        assert!(text.contains("<string>daemon</string>\n\t\t<string>--log</string>\n\t\t<string>/home/ann/Library/Logs/bedside.log</string>\n"), "{text}");
        assert!(!text.contains("@HOME@"));
        let cmds: Vec<String> = steps.iter().map(describe).collect();
        assert_eq!(
            cmds,
            [
                "mkdir -p /home/ann/Library/Logs",
                "write /home/ann/Library/LaunchAgents/com.theontho.bedside.plist",
                "launchctl enable gui/501/com.theontho.bedside",
                "launchctl bootout gui/501/com.theontho.bedside (may fail)",
                "wait until gui/501/com.theontho.bedside is unloaded",
                "launchctl bootstrap gui/501 /home/ann/Library/LaunchAgents/com.theontho.bedside.plist",
            ]
        );
        let off: Vec<String> = plan(&env(Os::Mac), "disable", &d).unwrap().iter().map(describe).collect();
        assert_eq!(off, ["launchctl disable gui/501/com.theontho.bedside", "launchctl bootout gui/501/com.theontho.bedside (may fail)"]);
        assert!(render_plist("/a&b/bedside", "/h").contains("<string>/a&amp;b/bedside</string>"));
        // the helper serves one user, and environments only when asked to
        let hp = render_helper_plist("/opt/bedside", 501, false);
        assert!(hp.contains("<string>/opt/bedside</string>") && hp.contains("<string>--uid</string>\n\t\t<string>501</string>\n\t</array>"), "{hp}");
        assert!(!hp.contains('@') && !hp.contains("--gid"));
        assert!(render_helper_plist("/opt/bedside", 501, true).contains("<string>501</string>\n\t\t<string>--allow-env</string>\n\t</array>"));
        assert_eq!(launchd_state("gui/501/x = {\n\tactive count = 1\n\tstate = running\n"), Some("running"));
    }

    #[test]
    fn windows_enable_registers_and_runs_the_task() {
        let e = Env {
            os: Os::Windows,
            bin: r"C:\Program Files\bedside\bedside.exe".into(),
            home: r"C:\Users\dev".into(),
            uid: 0,
            unit_dir: r"C:\Users\dev\AppData\Local\bedside".into(),
            user: r"PC\dev".into(),
            program_data: r"C:\ProgramData\bedside".into(),
            socket: r"\\.\pipe\bedside-dev".into(),
            data: r"C:\Users\dev\AppData\Local\bedside".into(),
        };
        let d = Opts::default();
        let steps = plan(&e, "enable", &d).unwrap();
        let Step::WriteUtf16(path, xml) = &steps[0] else { panic!("{steps:?}") };
        assert!(path.to_string_lossy().ends_with("bedside-task.xml"));
        assert!(xml.contains(r"<Command>C:\Program Files\bedside\bedside.exe</Command>") && xml.contains(r"<UserId>PC\dev</UserId>"), "{xml}");
        // (the test runs on Unix too, where the path joins with '/')
        assert!(xml.contains(r#"<Arguments>daemon --log "C:\Users\dev\AppData\Local\bedside"#) && xml.contains(r#"bedside.log"</Arguments>"#), "{xml}");
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>") && xml.contains("<LogonType>S4U</LogonType>") && !xml.contains('@'));
        let cmds: Vec<String> = steps[1..].iter().map(describe).collect();
        let stop = r"ask the daemon on \\.\pipe\bedside-dev to stop and wait for it";
        assert_eq!(cmds[..2], [stop, "schtasks /End /TN bedside (may fail)"]);
        assert!(cmds[2].starts_with("schtasks /Create /TN bedside /XML ") && cmds[2].ends_with(" /F"));
        assert_eq!(cmds[3], "schtasks /Run /TN bedside");
        let off: Vec<String> = plan(&e, "disable", &d).unwrap().iter().map(describe).collect();
        assert_eq!(off, [stop, "schtasks /End /TN bedside (may fail)", "schtasks /Change /TN bedside /DISABLE"]);
        assert_eq!(stop_event_name(r"\\.\pipe\Bedside dev"), r"Global\bedside-stop-bedside_dev");
    }

    #[test]
    fn linger_is_mentioned_only_when_it_is_off() {
        assert!(linger_note(Some("no")).is_some_and(|n| n.contains("loginctl enable-linger")));
        for a in [None, Some("yes"), Some("")] {
            assert_eq!(linger_note(a), None);
        }
    }

    /// The unit's umask keeps new files to the user, and nothing in it
    /// stops bedside-read / bedside-smart from getting their file capabilities.
    #[test]
    fn the_systemd_unit_allows_the_energy_helper() {
        let settings: Vec<&str> = SYSTEMD_UNIT.lines().filter(|l| !l.starts_with('#')).collect();
        assert!(settings.contains(&"UMask=0077") && settings.contains(&"LimitCORE=0"));
        assert!(!settings.iter().any(|l| ["NoNewPrivileges", "Protect", "Private", "Restrict", "SystemCall", "After"].iter().any(|k| l.starts_with(k))));
    }

    #[test]
    fn windows_system_enable_and_disable_plan() {
        let e = Env {
            os: Os::Windows,
            bin: r"C:\Program Files\bedside\bedside.exe".into(),
            home: r"C:\Users\dev".into(),
            uid: 0,
            unit_dir: r"C:\Users\dev\AppData\Local\bedside".into(),
            user: r"PC\dev".into(),
            program_data: r"C:\ProgramData\bedside".into(),
            socket: r"\\.\pipe\bedside-dev".into(),
            data: r"C:\Users\dev\AppData\Local\bedside".into(),
        };
        let sys_opts = Opts { system: true, ..Opts::default() };
        let steps = plan(&e, "enable", &sys_opts).unwrap();
        let expected_bin_path = concat!(
            r#""C:\Program Files\bedside\bedside.exe" daemon --windows-service "#,
            r#"--config "C:\ProgramData\bedside\config.toml" "#,
            r#"--data "C:\ProgramData\bedside" "#,
            r#"--socket "\\.\pipe\bedside-system" "#,
            r#"--log "C:\ProgramData\bedside\bedside.log""#,
        );
        let dir = r"C:\ProgramData\bedside";
        let file = r"C:\ProgramData\bedside\config.toml";
        let own = |p: &str| Step::Run(cmd(&["icacls", p, "/setowner", "*S-1-5-32-544"]));
        assert_eq!(
            steps[..8],
            [
                Step::CheckOwner(dir.into()),
                Step::Mkdir(dir.into()),
                own(dir),
                Step::Run(cmd(&["icacls", dir, "/inheritance:r", "/grant:r", "*S-1-5-18:(OI)(CI)F", "/grant:r", "*S-1-5-32-544:(OI)(CI)F"])),
                Step::CheckOwner(dir.into()),
                Step::CheckOwner(file.into()),
                Step::WriteIfAbsent(file.into(), DEFAULT_SYSTEM_CONFIG.into()),
                own(file),
            ]
        );
        let steps = &steps[5..];
        assert_eq!(steps[3], Step::Try(cmd(&["sc.exe", "stop", "bedside"])));
        assert_eq!(steps[4], Step::WaitServiceStopped("bedside".into()));
        assert_eq!(
            steps[5],
            Step::Try(cmd(&["sc.exe", "create", "bedside", "binPath=", expected_bin_path, "start=", "auto", "DisplayName=", "bedside daemon"]))
        );
        assert_eq!(
            steps[6],
            Step::Run(cmd(&["sc.exe", "config", "bedside", "binPath=", expected_bin_path, "start=", "auto", "DisplayName=", "bedside daemon"]))
        );
        assert_eq!(steps[7], Step::Run(cmd(&["sc.exe", "description", "bedside", WIN_SERVICE_DESC])));
        assert_eq!(steps[8], Step::Run(cmd(&["sc.exe", "failure", "bedside", "reset=", "86400", "actions=", "restart/60000/restart/60000/restart/60000"])));
        assert_eq!(steps[9], Step::Run(cmd(&["sc.exe", "failureflag", "bedside", "1"])));
        assert_eq!(steps[10], Step::Run(cmd(&["sc.exe", "start", "bedside"])));

        let off: Vec<String> = plan(&e, "disable", &sys_opts).unwrap().iter().map(describe).collect();
        assert_eq!(off, ["sc.exe stop bedside (may fail)", "wait until Windows Service bedside is stopped", "sc.exe config bedside start= disabled"]);

        // Custom --config / --data / --socket overrides propagate into binPath= (and do not write a default config)
        let custom = Opts {
            system: true,
            config: Some(r"D:\cfg\my bedside.toml".into()),
            data: Some(r"D:\bedside data".into()),
            socket: Some(r"\\.\pipe\bedside-custom".into()),
            ..Opts::default()
        };
        let steps = plan(&e, "enable", &custom).unwrap();
        assert_eq!(steps[1], Step::Mkdir(PathBuf::from(r"D:\bedside data")));
        assert!(!steps.iter().any(|s| matches!(s, Step::WriteIfAbsent(..))));
        let Step::Run(cfg_cmd) = &steps[8] else { panic!("{steps:?}") };
        assert_eq!(cfg_cmd[3], "binPath=");
        assert!(cfg_cmd[4].contains(r#"--config "D:\cfg\my bedside.toml""#), "{}", cfg_cmd[4]);
        assert!(cfg_cmd[4].contains(r#"--data "D:\bedside data""#), "{}", cfg_cmd[4]);
        assert!(cfg_cmd[4].contains(r#"--socket "\\.\pipe\bedside-custom""#), "{}", cfg_cmd[4]);
        assert!(cfg_cmd[4].contains(r#"--log "D:\bedside data\bedside.log""#), "{}", cfg_cmd[4]);

        // Unsafe user-writable paths rejected for LocalSystem; machine-wide paths allowed
        let roots = [r"C:\Users\dev", r"C:\Users\dev\AppData\Local"];
        assert!(is_unsafe_system_path(r"C:\Users\dev\AppData\Local\bedside\bin\bedside.exe", &roots));
        assert!(is_unsafe_system_path(r"C:\Users\other\bedside.exe", &roots));
        assert!(is_unsafe_system_path(r"C:\Windows\Temp\bedside.exe", &roots));
        assert!(!is_unsafe_system_path(r"C:\Program Files\bedside\bin\bedside.exe", &roots));
        assert!(!is_unsafe_system_path(r"C:\ProgramData\bedside\config.toml", &roots));

        // the program only from where nobody but administrators can write
        let machine = [r"C:\Program Files", r"C:\Windows", ""];
        let check = |bin: &str, config: &str, data: &str| check_system_paths(bin, config, data, &roots, &machine).map_err(|e| e.1);
        let (bin, conf, data) = (r"c:\program files\bedside\bedside.exe", r"C:\ProgramData\bedside\config.toml", r"C:\ProgramData\bedside");
        assert_eq!(check(bin, conf, data), Ok(()));
        assert_eq!(check(bin, r"C:/Program Files/bedside/config.toml", r"D:\bedside data"), Ok(()));
        for b in [
            r"C:\tools\bedside.exe",
            r"C:\Program Files\..\tools\bedside.exe",
            r"C:\Program Files x\bedside.exe",
            r"C:\Windows\Temp\bedside.exe",
            r"C:\ProgramData\x\bedside.exe",
        ] {
            assert_eq!(check(b, conf, data), Err("UnsafeSystemBinPath"), "{b}");
        }
        for (c, d) in [(r"D:\cfg\bedside.toml", data), (r"D:\config.toml", r"D:\"), (conf, r"C:\ProgramData\bedside\..\x"), (conf, r"C:\Users\dev\x")] {
            assert_eq!(check(bin, c, d), Err("UnsafeSystemDataPath"), "{c} {d}");
        }

        // Relative overrides resolve against cwd; named pipes and absolute paths stay unchanged
        let cwd = Path::new(r"C:\Admin");
        assert_eq!(resolve_win_override(r"\\.\pipe\bedside-custom", cwd), r"\\.\pipe\bedside-custom");
        assert_eq!(resolve_win_override(r"D:\cfg\bedside.toml", cwd), r"D:\cfg\bedside.toml");
        assert!(resolve_win_override("bedside.toml", cwd).ends_with("bedside.toml"));
        assert!(resolve_win_override("bedside.toml", cwd).starts_with(r"C:\Admin"));
    }

    #[test]
    fn win_quote_handles_spaces_quotes_and_trailing_backslashes() {
        assert_eq!(win_quote(r"C:\Program Files\bedside\bedside.exe"), r#""C:\Program Files\bedside\bedside.exe""#);
        assert_eq!(win_quote(r"C:\ProgramData\bedside\"), r#""C:\ProgramData\bedside\\""#);
        assert_eq!(win_quote(r#"a"b"#), r#""a\"b""#);
        assert_eq!(win_quote(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn sc_query_and_qc_parsing() {
        let running = "\
SERVICE_NAME: bedside
        TYPE               : 10  WIN32_OWN_PROCESS
        STATE              : 4  RUNNING
                                (STOPPABLE, NOT_PAUSABLE, ACCEPTS_SHUTDOWN)
        WIN32_EXIT_CODE    : 0  (0x0)
";
        assert_eq!(sc_query_state(running), Some("running"));
        let stopped_de = "        ZUSTAND            : 1  STOPPED\n";
        assert_eq!(sc_query_state(stopped_de), Some("stopped"));
        assert_eq!(sc_query_state("        STATE              : 2  START_PENDING\n"), Some("starting"));
        assert_eq!(sc_query_state("        STATE              : 3  STOP_PENDING\n"), Some("stopping"));
        assert_eq!(sc_query_state("[SC] EnumQueryServicesStatus:OpenService FAILED 1060"), None);

        let qc_auto = "\
SERVICE_NAME: bedside
        TYPE               : 10  WIN32_OWN_PROCESS
        START_TYPE         : 2   AUTO_START
        BINARY_PATH_NAME   : \"C:\\Program Files\\bedside\\bedside.exe\" daemon --windows-service
";
        assert_eq!(sc_start_type(qc_auto), Some("auto-start"));
        assert_eq!(sc_start_type("        START_TYPE         : 4   DISABLED\n"), Some("disabled"));
        assert_eq!(sc_start_type("        START_TYPE         : 3   DEMAND_START\n"), Some("manual"));
        assert_eq!(sc_start_type("not found"), None);
    }

    #[test]
    fn windows_helper_enable_and_disable_plan() {
        let e = Env {
            os: Os::Windows,
            bin: r"C:\Program Files\bedside\bin\bedside.exe".into(),
            home: r"C:\Users\dev".into(),
            uid: 0,
            unit_dir: r"C:\Users\dev\AppData\Local\bedside".into(),
            user: r"PC\dev".into(),
            program_data: r"C:\ProgramData\bedside".into(),
            socket: r"\\.\pipe\bedside-dev".into(),
            data: r"C:\Users\dev\AppData\Local\bedside".into(),
        };
        let helper_opts = Opts { helper: true, ..Opts::default() };
        let hsteps = plan(&e, "enable", &helper_opts).unwrap();
        let expected_hbin = r#""C:\Program Files\bedside\bin\bedside.exe" win-helper --windows-service"#;
        assert_eq!(hsteps[0], Step::Try(cmd(&["sc.exe", "stop", WIN_HELPER_SERVICE])));
        assert_eq!(hsteps[1], Step::WaitServiceStopped(WIN_HELPER_SERVICE.into()));
        assert_eq!(
            hsteps[2],
            Step::Try(cmd(&["sc.exe", "create", WIN_HELPER_SERVICE, "binPath=", expected_hbin, "start=", "auto", "DisplayName=", WIN_HELPER_DISPLAY]))
        );
        assert_eq!(
            hsteps[3],
            Step::Run(cmd(&["sc.exe", "config", WIN_HELPER_SERVICE, "binPath=", expected_hbin, "start=", "auto", "DisplayName=", WIN_HELPER_DISPLAY]))
        );
        assert_eq!(hsteps[7], Step::Run(cmd(&["sc.exe", "start", WIN_HELPER_SERVICE])));

        let opted = plan(&e, "enable", &Opts { pawnio: true, ..helper_opts.clone() }).unwrap();
        let Step::Run(cmd) = &opted[3] else { panic!() };
        assert_eq!(cmd[4], format!("{expected_hbin} --pawnio"));
        let hoff: Vec<String> = plan(&e, "disable", &helper_opts).unwrap().iter().map(describe).collect();
        assert_eq!(
            hoff,
            ["sc.exe stop bedside-helper (may fail)", "wait until Windows Service bedside-helper is stopped", "sc.exe config bedside-helper start= disabled",]
        );
    }

    #[test]
    fn helper_binary_stale_detects_missing_matching_and_diverged_copies() {
        let dir = crate::store::TmpDir::new("helper-stale");
        let cur = Path::new(&dir.0).join("bedside");
        let hlp = Path::new(&dir.0).join("helper");
        std::fs::write(&cur, b"binary-v2-payload").unwrap();

        // Missing helper binary -> None
        assert_eq!(helper_binary_stale(&cur, &hlp), None);
        // Same path -> Some(false)
        assert_eq!(helper_binary_stale(&cur, &cur), Some(false));
        // Identical copy -> Some(false)
        std::fs::write(&hlp, b"binary-v2-payload").unwrap();
        assert_eq!(helper_binary_stale(&cur, &hlp), Some(false));
        // Same length, different bytes -> Some(true)
        std::fs::write(&hlp, b"binary-v1-payload").unwrap();
        assert_eq!(helper_binary_stale(&cur, &hlp), Some(true));
        // Different length -> Some(true)
        std::fs::write(&hlp, b"short").unwrap();
        assert_eq!(helper_binary_stale(&cur, &hlp), Some(true));
    }

    #[test]
    fn linux_helper_status_reports_caps_and_missing_caps() {
        let dir = crate::store::TmpDir::new("linux-helper-status");
        let cur = Path::new(&dir.0).join("bedside");
        let hlp = Path::new(&dir.0).join("bedside-read");
        std::fs::write(&cur, b"bin").unwrap();
        assert!(linux_helper_status_line(&cur, &hlp, "bedside-read", &["cap_dac_read_search"], None).is_none());
        std::fs::write(&hlp, b"hlp").unwrap();
        let ok = linux_helper_status_line(&cur, &hlp, "bedside-read", &["cap_dac_read_search"], Some("/usr/local/bin/bedside-read cap_dac_read_search=ep\n"))
            .unwrap();
        assert!(ok.starts_with("bedside-read: ok "), "{ok}");
        // Older libcap `= cap_dac_read_search+ep` format also accepted.
        let ok_old =
            linux_helper_status_line(&cur, &hlp, "bedside-read", &["cap_dac_read_search"], Some("/usr/local/bin/bedside-read = cap_dac_read_search+ep\n"))
                .unwrap();
        assert!(ok_old.starts_with("bedside-read: ok "), "{ok_old}");
        // Multi-clause and path-with-spaces getcap output also parsed cleanly.
        assert!(getcap_has_effective_caps(
            "/my dir/bedside-smart cap_dac_read_search=ep cap_sys_rawio,cap_sys_admin=ep\n",
            &["cap_dac_read_search", "cap_sys_rawio", "cap_sys_admin"]
        ));
        // Permitted-only (`=p`, not effective) must NOT report ok.
        let perm_only =
            linux_helper_status_line(&cur, &hlp, "bedside-read", &["cap_dac_read_search"], Some("/usr/local/bin/bedside-read cap_dac_read_search=p\n"))
                .unwrap();
        assert!(perm_only.contains("missing caps"), "{perm_only}");
        let miss = linux_helper_status_line(&cur, &hlp, "bedside-read", &["cap_dac_read_search"], Some("")).unwrap();
        assert!(miss.contains("missing caps") && miss.contains("sudo setcap cap_dac_read_search=ep"), "{miss}");
        // Unavailable getcap must NOT falsely report missing caps.
        let unavail = linux_helper_status_line(&cur, &hlp, "bedside-read", &["cap_dac_read_search"], None).unwrap();
        assert!(unavail.contains("getcap unavailable") && !unavail.contains("missing caps"), "{unavail}");
    }

    #[test]
    fn parse_sc_binary_path_handles_quoted_and_unquoted_paths() {
        let quoted = "SERVICE_NAME: bedside-helper\n        TYPE               : 10  WIN32_OWN_PROCESS\n        BINARY_PATH_NAME   : \"C:\\Program Files\\bedside\\bedside.exe\" win-helper --windows-service\n";
        assert_eq!(parse_sc_binary_path(quoted).as_deref(), Some(r"C:\Program Files\bedside\bedside.exe"));
        let unquoted = "        BINARY_PATH_NAME   : C:\\bin\\bedside.exe win-helper --windows-service\n";
        assert_eq!(parse_sc_binary_path(unquoted).as_deref(), Some(r"C:\bin\bedside.exe"));
        assert_eq!(parse_sc_binary_path("SERVICE_NAME: foo\n"), None);
    }
}

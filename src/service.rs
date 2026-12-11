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
//! - Windows: a Task Scheduler task, `bedside` (contrib/bedside-task.xml),
//!   run as the user at boot and at logon (S4U: no stored password, no
//!   console window); enable = register it (replacing an older one), stop
//!   what runs and start it now; disable = stop it and disable the task.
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
pub const HELPER_LABEL: &str = "com.theontho.bedside-helper";
const SYSTEMD_UNIT: &str = include_str!("../contrib/bedside.service");
const PLIST: &str = include_str!("../contrib/com.theontho.bedside.plist");
const HELPER_PLIST: &str = include_str!("../contrib/com.theontho.bedside-helper.plist");
pub const TASK: &str = "bedside";
const TASK_XML: &str = include_str!("../contrib/bedside-task.xml");

#[derive(Debug, PartialEq)]
enum Step {
    /// create the parent directory and write the file (if it differs)
    Write(PathBuf, String),
    /// the same as UTF-16LE with a byte-order mark (schtasks reads task XML so)
    WriteUtf16(PathBuf, String),
    Mkdir(PathBuf),
    /// a command that must succeed
    Run(Vec<String>),
    /// a command whose failure is fine (unloading what is not loaded)
    Try(Vec<String>),
    /// wait (up to 10 s) until `launchctl print TARGET` fails
    WaitUnloaded(String),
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

fn render_helper_plist(bin: &str, gid: u32) -> String {
    HELPER_PLIST.replace("@BIN@", &esc(bin)).replace("@GID@", &gid.to_string())
}

fn plan(env: &Env, verb: &str) -> Option<Vec<Step>> {
    let ctl = |a: &[&str]| {
        let mut v = cmd(&["systemctl", "--user"]);
        v.extend(cmd(a));
        v
    };
    let domain = format!("gui/{}", env.uid);
    let target = format!("{domain}/{LABEL}");
    let plist = format!("{}/Library/LaunchAgents/{LABEL}.plist", env.home);
    Some(match (env.os, verb) {
        (Os::Linux, "enable") => vec![
            Step::Write(env.unit_dir.join(UNIT), render_unit(&env.bin)),
            Step::Run(ctl(&["daemon-reload"])),
            Step::Run(ctl(&["enable", UNIT])),
            Step::Run(ctl(&["restart", UNIT])),
        ],
        (Os::Linux, "disable") => vec![Step::Run(ctl(&["disable", "--now", UNIT]))],
        (Os::Mac, "enable") => vec![
            Step::Mkdir(format!("{}/Library/Logs", env.home).into()),
            Step::Write(plist.clone().into(), render_plist(&env.bin, &env.home)),
            Step::Run(cmd(&["launchctl", "enable", &target])),
            Step::Try(cmd(&["launchctl", "bootout", &target])),
            // bootout returns before the old job is gone; bootstrapping too
            // early fails with "Bootstrap failed: 5: Input/output error"
            Step::WaitUnloaded(target.clone()),
            Step::Run(cmd(&["launchctl", "bootstrap", &domain, &plist])),
        ],
        (Os::Mac, "disable") => vec![Step::Run(cmd(&["launchctl", "disable", &target])), Step::Try(cmd(&["launchctl", "bootout", &target]))],
        (Os::Windows, "enable") => {
            let xml = env.unit_dir.join("bedside-task.xml");
            let xs = xml.to_string_lossy().into_owned();
            let log = env.unit_dir.join(LOG_FILE);
            vec![
                Step::WriteUtf16(xml, render_task(&env.bin, &env.user, &log.to_string_lossy())),
                Step::Try(cmd(&["schtasks", "/End", "/TN", TASK])),
                Step::Run(cmd(&["schtasks", "/Create", "/TN", TASK, "/XML", &xs, "/F"])),
                Step::Run(cmd(&["schtasks", "/Run", "/TN", TASK])),
            ]
        }
        (Os::Windows, "disable") => vec![Step::Try(cmd(&["schtasks", "/End", "/TN", TASK])), Step::Run(cmd(&["schtasks", "/Change", "/TN", TASK, "/DISABLE"]))],
        _ => return None,
    })
}

fn describe(s: &Step) -> String {
    match s {
        Step::Write(p, _) | Step::WriteUtf16(p, _) => format!("write {}", p.display()),
        Step::Mkdir(p) => format!("mkdir -p {}", p.display()),
        Step::Run(a) => a.join(" "),
        Step::Try(a) => format!("{} (may fail)", a.join(" ")),
        Step::WaitUnloaded(t) => format!("wait until {t} is unloaded"),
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

fn status(env: &Env, cfg: &Config) -> io::Result<()> {
    match env.os {
        Os::Linux => {
            let active = capture(&["systemctl", "--user", "is-active", UNIT]).filter(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into());
            let enabled = capture(&["systemctl", "--user", "is-enabled", UNIT]).filter(|s| !s.is_empty()).unwrap_or_else(|| "not installed".into());
            println!("{UNIT}: {active} ({enabled})");
        }
        Os::Windows => {
            // "Status:   Running" from schtasks /Query /FO LIST
            let text = capture(&["schtasks", "/Query", "/TN", TASK, "/FO", "LIST"]).unwrap_or_default();
            let state = text.lines().find_map(|l| l.strip_prefix("Status:")).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("not installed");
            println!("task {TASK}: {state}  ·  log {}", env.unit_dir.join(LOG_FILE).display());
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
            }
        }
    }
    let what = if sys::IS_WINDOWS { "pipe" } else { "socket" };
    println!("{what} {}  ·  data {}  (bedside status for the daemon's view)", cfg.socket, cfg.data_dir.display());
    Ok(())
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

fn this_env() -> io::Result<Env> {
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
    })
}

pub fn run(cfg: &Config, verb: Option<&str>, dry_run: bool) -> io::Result<()> {
    let env = this_env()?;
    let verb = verb.unwrap_or("status");
    if verb == "status" {
        return status(&env, cfg);
    }
    if verb == "helper-plist" {
        #[cfg(unix)]
        // SAFETY: getgid cannot fail.
        let gid = unsafe { libc::getgid() };
        #[cfg(windows)]
        let gid = 0;
        let plist = render_helper_plist(&env.bin, gid);
        print!("{plist}");
        eprintln!("\n# Optional macOS root helper install (read-only socket /var/run/bedside-helper.sock):");
        eprintln!("#   bedside service helper-plist | sudo tee /Library/LaunchDaemons/{HELPER_LABEL}.plist >/dev/null");
        eprintln!("#   sudo chown root:wheel /Library/LaunchDaemons/{HELPER_LABEL}.plist");
        eprintln!("#   sudo chmod 644 /Library/LaunchDaemons/{HELPER_LABEL}.plist");
        eprintln!("#   sudo launchctl bootstrap system /Library/LaunchDaemons/{HELPER_LABEL}.plist");
        eprintln!("# Uninstall:");
        eprintln!("#   sudo launchctl bootout system/{HELPER_LABEL}");
        eprintln!("#   sudo rm -f /Library/LaunchDaemons/{HELPER_LABEL}.plist");
        return Ok(());
    }
    let Some(steps) = plan(&env, verb) else {
        crate::elog!("usage: bedside service enable | disable | status | helper-plist [--dry-run]");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BadArgs"));
    };
    if dry_run {
        for s in &steps {
            println!("{}", describe(s));
        }
        return Ok(());
    }
    execute(&steps)?;
    match verb {
        "enable" => println!("enabled: the daemon runs now and at login (bedside service disable stops it)"),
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
            home: "/home/mac".into(),
            uid: 501,
            unit_dir: "/home/mac/.config/systemd/user".into(),
            user: String::new(),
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
        let steps = plan(&env(Os::Linux), "enable").unwrap();
        let Step::Write(path, text) = &steps[0] else { panic!("{steps:?}") };
        assert_eq!(path, Path::new("/home/mac/.config/systemd/user/bedside.service"));
        assert!(text.contains("\nExecStart=\"/opt/bedside bin/bedside\" daemon\n"), "{text}");
        assert!(text.contains("Restart=always") && text.contains("WantedBy=default.target"));
        let cmds: Vec<String> = steps[1..].iter().map(describe).collect();
        assert_eq!(cmds, ["systemctl --user daemon-reload", "systemctl --user enable bedside.service", "systemctl --user restart bedside.service"]);
        let off: Vec<String> = plan(&env(Os::Linux), "disable").unwrap().iter().map(describe).collect();
        assert_eq!(off, ["systemctl --user disable --now bedside.service"]);
        assert!(plan(&env(Os::Linux), "start").is_none());
        assert_eq!(render_unit("/usr/bin/bedside").lines().find(|l| l.starts_with("ExecStart")), Some("ExecStart=/usr/bin/bedside daemon"));
    }

    #[test]
    #[cfg(unix)]
    fn macos_enable_installs_and_loads_the_agent() {
        let steps = plan(&env(Os::Mac), "enable").unwrap();
        let text = steps.iter().find_map(|s| if let Step::Write(_, t) = s { Some(t) } else { None }).unwrap();
        assert!(text.contains("<string>/opt/bedside bin/bedside</string>"), "{text}");
        assert!(text.contains("<string>/home/mac/Library/Logs/bedside.log</string>"), "{text}");
        assert!(!text.contains("@HOME@"));
        let cmds: Vec<String> = steps.iter().map(describe).collect();
        assert_eq!(
            cmds,
            [
                "mkdir -p /home/mac/Library/Logs",
                "write /home/mac/Library/LaunchAgents/com.theontho.bedside.plist",
                "launchctl enable gui/501/com.theontho.bedside",
                "launchctl bootout gui/501/com.theontho.bedside (may fail)",
                "wait until gui/501/com.theontho.bedside is unloaded",
                "launchctl bootstrap gui/501 /home/mac/Library/LaunchAgents/com.theontho.bedside.plist",
            ]
        );
        let off: Vec<String> = plan(&env(Os::Mac), "disable").unwrap().iter().map(describe).collect();
        assert_eq!(off, ["launchctl disable gui/501/com.theontho.bedside", "launchctl bootout gui/501/com.theontho.bedside (may fail)"]);
        assert!(render_plist("/a&b/bedside", "/h").contains("<string>/a&amp;b/bedside</string>"));
        let hp = render_helper_plist("/opt/bedside", 20);
        assert!(hp.contains("<string>/opt/bedside</string>") && hp.contains("<string>20</string>") && !hp.contains("@BIN@"));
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
        };
        let steps = plan(&e, "enable").unwrap();
        let Step::WriteUtf16(path, xml) = &steps[0] else { panic!("{steps:?}") };
        assert!(path.to_string_lossy().ends_with("bedside-task.xml"));
        assert!(xml.contains(r"<Command>C:\Program Files\bedside\bedside.exe</Command>") && xml.contains(r"<UserId>PC\dev</UserId>"), "{xml}");
        // (the test runs on Unix too, where the path joins with '/')
        assert!(xml.contains(r#"<Arguments>daemon --log "C:\Users\dev\AppData\Local\bedside"#) && xml.contains(r#"bedside.log"</Arguments>"#), "{xml}");
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>") && xml.contains("<LogonType>S4U</LogonType>") && !xml.contains('@'));
        let cmds: Vec<String> = steps[1..].iter().map(describe).collect();
        assert_eq!(cmds[0], "schtasks /End /TN bedside (may fail)");
        assert!(cmds[1].starts_with("schtasks /Create /TN bedside /XML ") && cmds[1].ends_with(" /F"));
        assert_eq!(cmds[2], "schtasks /Run /TN bedside");
        let off: Vec<String> = plan(&e, "disable").unwrap().iter().map(describe).collect();
        assert_eq!(off, ["schtasks /End /TN bedside (may fail)", "schtasks /Change /TN bedside /DISABLE"]);
    }
}

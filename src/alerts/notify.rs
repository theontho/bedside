//! Where notifications go: a desktop notification (macOS `osascript`,
//! Linux `notify-send` when it is installed) and the `[alerts] command`
//! hook, run by the shell with the alert in its environment and as JSON on
//! its standard input. Both run as child processes the daemon does not
//! wait for: they are reaped on later ticks, and killed after a minute.
use crate::elog;
use crate::sys;
use std::io::Write as _;
use std::process::{Child, Command, Stdio};

/// Children still running beyond this many are not started (a hook that
/// hangs must not pile up processes).
const MAX_CHILDREN: usize = 8;
const CHILD_LIMIT_NS: u64 = 60_000_000_000;

/// One notification: an alert that fired or cleared.
#[derive(Clone, Debug, Default)]
pub struct Event {
    /// "fired" or "cleared"
    pub state: &'static str,
    pub host: String,
    pub rule: String,
    pub subject: String,
    pub value: Option<f64>,
    pub limit: f64,
    pub op: &'static str,
    pub since: i64,
    pub t: i64,
    pub msg: String,
}

impl Event {
    pub fn title(&self) -> String {
        let what = if self.state == "cleared" { "cleared" } else { "alert" };
        format!("bedside {what}: {} on {}", self.rule, self.host)
    }

    pub fn json(&self) -> String {
        let q = crate::json::quote;
        let num = |v: Option<f64>| v.filter(|v| v.is_finite()).map_or("null".to_string(), |v| v.to_string());
        format!(
            "{{\"state\":{},\"host\":{},\"rule\":{},\"subject\":{},\"value\":{},\"op\":{},\"limit\":{},\"since\":{},\"t\":{},\"message\":{}}}\n",
            q(self.state),
            q(&self.host),
            q(&self.rule),
            q(&self.subject),
            num(self.value),
            q(self.op),
            num(Some(self.limit)),
            self.since,
            self.t,
            q(&self.msg)
        )
    }

    fn env(&self, c: &mut Command) {
        let num = |v: Option<f64>| v.filter(|v| v.is_finite()).map_or(String::new(), |v| v.to_string());
        c.env("BEDSIDE_ALERT_STATE", self.state)
            .env("BEDSIDE_ALERT_HOST", &self.host)
            .env("BEDSIDE_ALERT_RULE", &self.rule)
            .env("BEDSIDE_ALERT_SUBJECT", &self.subject)
            .env("BEDSIDE_ALERT_VALUE", num(self.value))
            .env("BEDSIDE_ALERT_OP", self.op)
            .env("BEDSIDE_ALERT_LIMIT", num(Some(self.limit)))
            .env("BEDSIDE_ALERT_SINCE", self.since.to_string())
            .env("BEDSIDE_ALERT_TIME", self.t.to_string())
            .env("BEDSIDE_ALERT_TITLE", self.title())
            .env("BEDSIDE_ALERT_MESSAGE", &self.msg);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Desktop {
    None,
    Osascript,
    NotifySend(std::path::PathBuf),
}

pub struct Notifier {
    command: String,
    desktop: Desktop,
    children: Vec<(Child, u64)>,
}

/// `name` on $PATH.
fn on_path(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

impl Notifier {
    pub fn new(command: &str, desktop: bool) -> Notifier {
        let desktop = if !desktop {
            Desktop::None
        } else if sys::IS_MACOS {
            Desktop::Osascript
        } else if cfg!(target_os = "linux") {
            match on_path("notify-send") {
                Some(p) => Desktop::NotifySend(p),
                None => {
                    elog!("alerts: no notify-send on PATH, so no desktop notifications (install libnotify, or use [alerts] command)");
                    Desktop::None
                }
            }
        } else {
            Desktop::None
        };
        Notifier { command: command.to_string(), desktop, children: Vec::new() }
    }

    /// New settings (`bedside reload`); the children still running stay
    /// to be reaped.
    pub fn reconfigure(&mut self, command: &str, desktop: bool) {
        let children = std::mem::take(&mut self.children);
        *self = Notifier::new(command, desktop);
        self.children = children;
    }

    pub fn sends(&self) -> bool {
        self.desktop != Desktop::None || !self.command.is_empty()
    }

    pub fn send(&mut self, ev: &Event) {
        self.reap();
        match &self.desktop {
            Desktop::None => {}
            Desktop::Osascript => {
                let mut c = Command::new("osascript");
                // the text goes in as arguments, never into the script
                c.args(["-e", "on run argv", "-e", "display notification (item 1 of argv) with title (item 2 of argv)", "-e", "end run", &ev.msg, &ev.title()]);
                self.spawn(c, None);
            }
            Desktop::NotifySend(p) => {
                let mut c = Command::new(p);
                c.args(["-a", "bedside", &ev.title(), &ev.msg]);
                self.spawn(c, None);
            }
        }
        if !self.command.is_empty() {
            #[cfg(unix)]
            let mut c = {
                let mut c = Command::new("/bin/sh");
                c.args(["-c", &self.command]);
                c
            };
            #[cfg(windows)]
            let mut c = {
                let mut c = Command::new("cmd");
                c.args(["/C", &self.command]);
                c
            };
            ev.env(&mut c);
            self.spawn(c, Some(ev.json()));
        }
    }

    fn spawn(&mut self, mut c: Command, stdin: Option<String>) {
        if self.children.len() >= MAX_CHILDREN {
            elog!("alerts: {MAX_CHILDREN} notifications still running; not starting another");
            return;
        }
        c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::null());
        // its own process group, so a timeout ends whatever it started too
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut c, 0);
        match c.spawn() {
            Ok(mut ch) => {
                if let (Some(text), Some(mut w)) = (stdin, ch.stdin.take()) {
                    // on a thread of its own: a hook that keeps its stdin open
                    // without reading must not hold up the daemon; the write
                    // ends when the hook exits or is killed (EPIPE, ignored)
                    let _ = std::thread::Builder::new().name("alerts-stdin".into()).spawn(move || {
                        let _ = w.write_all(text.as_bytes());
                    });
                }
                self.children.push((ch, sys::mono_ns()));
            }
            Err(e) => elog!("alerts: cannot run {:?}: {e}", c.get_program()),
        }
    }

    /// Reap finished children; kill those running over a minute.
    pub fn reap(&mut self) {
        let now = sys::mono_ns();
        self.children.retain_mut(|(ch, at)| match ch.try_wait() {
            Ok(Some(st)) => {
                if !st.success() {
                    elog!("alerts: notification command exited with {st}");
                }
                false
            }
            Ok(None) if now.saturating_sub(*at) > CHILD_LIMIT_NS => {
                elog!("alerts: notification command still running after a minute; killing it");
                // the whole group (the shell and what it started)
                #[cfg(unix)]
                // SAFETY: kill only sends a signal to the child's process group.
                unsafe {
                    libc::kill(-(ch.id() as libc::pid_t), libc::SIGKILL);
                }
                let _ = ch.kill();
                let _ = ch.wait();
                false
            }
            Ok(None) => true,
            Err(_) => false,
        });
    }

    /// Wait (briefly) for running children at shutdown.
    pub fn shutdown(&mut self) {
        let until = sys::mono_ns() + 2_000_000_000;
        while !self.children.is_empty() && sys::mono_ns() < until {
            self.reap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// End the children still running (and what they started) and reap
    /// them: the notifier is going away while the daemon runs on (alerts
    /// turned off by a reload), so none is left without its timeout or
    /// as a zombie.
    pub fn kill_all(&mut self) {
        for (mut ch, _) in self.children.drain(..) {
            #[cfg(unix)]
            // SAFETY: kill only sends a signal to the child's process group.
            unsafe {
                libc::kill(-(ch.id() as libc::pid_t), libc::SIGKILL);
            }
            let _ = ch.kill();
            let _ = ch.wait();
        }
    }

    #[cfg(all(test, unix))]
    pub fn running(&self) -> usize {
        self.children.len()
    }

    #[cfg(all(test, unix))]
    pub fn with_command(command: &str) -> Notifier {
        Notifier { command: command.to_string(), desktop: Desktop::None, children: Vec::new() }
    }
}

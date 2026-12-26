//! The TUI starts near instantly: in a pseudo-terminal, against a daemon on
//! a scratch socket that is already sampling, its first frame with data
//! (numbers, not "connecting…" or "loading…") comes within a second, even
//! with a `[hosts]` entry that cannot be reached (a blackhole address) and
//! a history that the daemon has to read for the graphs.
//!
//! Unix only (a pty); needs the TUI and `[hosts]` (the `tui` and `net`
//! features).
#![cfg(all(unix, feature = "tui", feature = "net"))]
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The binary under test; BEDSIDE_BIN overrides it.
fn bin() -> String {
    std::env::var("BEDSIDE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bedside").to_string())
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A child killed when dropped (also when an assertion fails).
struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How long the first data frame may take: generous for a loaded CI
/// runner and a debug build; on a desktop it takes some 20-50 ms.
const FIRST_DATA: Duration = Duration::from_secs(1);

fn config(dir: &Path) {
    let key = dir.join("key");
    std::fs::write(&key, "blackhole-token\n").unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    // 10.255.255.1 drops packets: a connection there hangs until it times out
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "interval = 1\n[hosts]\nblackhole = {{ addr = \"10.255.255.1:7777\", token = \"file:{}\" }}\nlate = {{ addr = \"10.255.255.2:7777\", token = \"file:{}\" }}\n",
            key.display(),
            key.display()
        ),
    )
    .unwrap();
}

fn start_daemon(dir: &Path, sock: &Path) -> Kill {
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    let child = Command::new(bin())
        .args(["daemon", "--interval", "1"])
        .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
        .args(["--socket", sock.to_str().unwrap()])
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    Kill(child)
}

/// A pty of 160x50: (master, slave).
fn pty() -> (OwnedFd, OwnedFd) {
    let (mut m, mut s) = (-1, -1);
    let ws = libc::winsize { ws_row: 50, ws_col: 160, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: valid out pointers and winsize; null name and termios.
    let r = unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), &ws as *const _ as *mut _) };
    assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: openpty returned two fresh descriptors we own.
    unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) }
}

/// Start the TUI in a pty; return how long until its output first holds a
/// number with a percent sign (the CPU box's figures: drawn only from data)
/// and the output so far.
fn first_data(dir: &Path, sock: &Path) -> (Option<Duration>, String) {
    let (master, slave) = pty();
    let io = |fd: &OwnedFd| Stdio::from(fd.try_clone().unwrap());
    let t0 = Instant::now();
    let tui = Kill(
        Command::new(bin())
            .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
            .args(["--socket", sock.to_str().unwrap(), "--no-mouse"])
            .env("XDG_CONFIG_HOME", dir.join("xdg"))
            .env("TERM", "xterm-256color")
            .stdin(io(&slave))
            .stdout(io(&slave))
            .stderr(io(&slave))
            .spawn()
            .unwrap(),
    );
    drop(slave);
    let mut f = std::fs::File::from(master);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 65536];
    let until = t0 + Duration::from_secs(10);
    let mut found = None;
    while Instant::now() < until {
        let mut pfd = libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut pfd, 1, 50) } <= 0 {
            continue;
        }
        let n = match f.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        out.extend_from_slice(&buf[..n]);
        if out.windows(2).any(|w| w[0].is_ascii_digit() && w[1] == b'%') {
            found = Some(t0.elapsed());
            break;
        }
    }
    drop(tui);
    (found, String::from_utf8_lossy(&out).into_owned())
}

#[test]
fn first_data_frame_is_near_instant() {
    let d = std::env::temp_dir().join(format!("bedside-it-tuistart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let scratch = Scratch(d);
    let dir = scratch.0.as_path();
    config(dir);
    let sock = dir.join("sock");
    let _daemon = start_daemon(dir, &sock);
    let until = Instant::now() + Duration::from_secs(20);
    while std::os::unix::net::UnixStream::connect(&sock).is_err() {
        assert!(Instant::now() < until, "the daemon did not start: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(50));
    }
    // a sample or two (and some history) to show
    std::thread::sleep(Duration::from_millis(2500));
    // the best of three: one slow start on a busy runner is not the TUI's
    let mut times = Vec::new();
    for _ in 0..3 {
        let (t, out) = first_data(dir, &sock);
        let t = t.unwrap_or_else(|| panic!("no data frame in 10 s; the TUI printed:\n{out}"));
        times.push(t);
        eprintln!("first data frame after {t:?}");
        if t < FIRST_DATA {
            return;
        }
    }
    panic!("the first data frame took {times:?} (want under {FIRST_DATA:?})");
}

/// The TUI in a pty, and what its terminal shows.
struct Tui {
    child: Kill,
    master: std::fs::File,
    out: Vec<u8>,
    size: (usize, usize),
}

impl Tui {
    fn start(dir: &Path, sock: &Path) -> Tui {
        let (master, slave) = pty();
        let io = |fd: &OwnedFd| Stdio::from(fd.try_clone().unwrap());
        let child = Command::new(bin())
            .args(["--config", dir.join("config.toml").to_str().unwrap(), "--data", dir.join("data").to_str().unwrap()])
            .args(["--socket", sock.to_str().unwrap()])
            .env("XDG_CONFIG_HOME", dir.join("xdg"))
            .env("TERM", "xterm-256color")
            .stdin(io(&slave))
            .stdout(io(&slave))
            .stderr(io(&slave))
            .spawn()
            .unwrap();
        Tui { child: Kill(child), master: std::fs::File::from(master), out: Vec::new(), size: (160, 50) }
    }

    /// Read for `ms`, or until `done` says so.
    fn read(&mut self, ms: u64, done: impl Fn(&Tui) -> bool) -> bool {
        let until = Instant::now() + Duration::from_millis(ms);
        let mut buf = vec![0u8; 65536];
        while Instant::now() < until {
            let mut pfd = libc::pollfd { fd: self.master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: one valid pollfd.
            if unsafe { libc::poll(&mut pfd, 1, 20) } > 0 {
                match self.master.read(&mut buf) {
                    Ok(0) | Err(_) => return done(self),
                    Ok(n) => self.out.extend_from_slice(&buf[..n]),
                }
                if done(self) {
                    return true;
                }
            }
        }
        done(self)
    }

    fn type_keys(&mut self, b: &[u8]) {
        std::io::Write::write_all(&mut self.master, b).unwrap();
    }

    fn signal(&self, sig: libc::c_int) {
        // SAFETY: our own child, not waited for yet.
        assert_eq!(unsafe { libc::kill(self.child.0.id() as libc::pid_t, sig) }, 0);
    }

    fn resize(&mut self, w: usize, h: usize) {
        let ws = libc::winsize { ws_row: h as u16, ws_col: w as u16, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: TIOCSWINSZ reads one winsize.
        assert_eq!(unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) }, 0);
        self.size = (w, h);
        self.signal(libc::SIGWINCH);
    }

    /// What was written from byte `at` on.
    fn since(&self, at: usize) -> String {
        String::from_utf8_lossy(&self.out[at..]).into_owned()
    }

    /// The screen after everything written since the last clear; None when
    /// a cell outside the window was written.
    fn screen(&self) -> Option<String> {
        let (w, h) = self.size;
        let text = self.since(0);
        let text = text.rsplit("\x1b[2J").next().unwrap_or("");
        let mut cells = vec![vec![' '; w]; h];
        let (mut x, mut y) = (0, 0);
        let mut it = text.chars();
        while let Some(c) = it.next() {
            if c != '\x1b' {
                *cells.get_mut(y)?.get_mut(x)? = c;
                x += 1;
                continue;
            }
            if it.next() != Some('[') {
                continue;
            }
            let mut arg = String::new();
            let end = it.by_ref().find(|c| {
                c.is_ascii_alphabetic() || {
                    arg.push(*c);
                    false
                }
            });
            if end == Some('H') {
                let (r, c) = arg.split_once(';')?;
                (y, x) = (r.parse::<usize>().ok()? - 1, c.parse::<usize>().ok()? - 1);
            }
        }
        Some(cells.iter().map(|r| r.iter().collect::<String>() + "\n").collect())
    }

    fn shows(&self, what: &str) -> bool {
        self.screen().is_some_and(|s| s.contains(what))
    }
}

fn wait_for_daemon(dir: &Path, sock: &Path) {
    let until = Instant::now() + Duration::from_secs(20);
    while std::os::unix::net::UnixStream::connect(sock).is_err() {
        assert!(Instant::now() < until, "the daemon did not start: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The live loop through what a terminal and a daemon do to it: a window
/// being resized, ^Z and fg, a paste, a daemon that stops and comes back,
/// and `q`.
#[test]
fn the_loop_survives_resize_suspend_paste_and_a_daemon_restart() {
    let d = std::env::temp_dir().join(format!("bedside-it-tuiloop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let scratch = Scratch(d);
    let dir = scratch.0.as_path();
    config(dir);
    let sock = dir.join("sock");
    let daemon = start_daemon(dir, &sock);
    wait_for_daemon(dir, &sock);
    let mut t = Tui::start(dir, &sock);
    assert!(t.read(15_000, |t| t.shows("%") && t.shows("q quits")), "no data:\n{:?}", t.screen());

    // ten sizes in a burst: drawn once or twice, at the last one, inside it
    let at = t.out.len();
    for i in 0..10 {
        t.resize(150 - 5 * i, 40 - i);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(t.read(10_000, |t| t.out[at..].windows(4).any(|w| w == b"\x1b[2J") && t.shows("%")), "not redrawn:\n{:?}", t.screen());
    t.read(500, |_| false);
    let clears = t.since(at).matches("\x1b[2J").count();
    assert!((1..=4).contains(&clears), "{clears} full repaints for one drag");
    assert!(t.screen().is_some(), "drawn outside {:?}", t.size);

    // ^Z gives the terminal back; fg takes it and paints everything
    let at = t.out.len();
    t.signal(libc::SIGTSTP);
    assert!(t.read(5000, |t| t.since(at).contains("\x1b[?1049l")), "terminal not given back");
    let left = t.since(at);
    assert!(left.contains("\x1b[?2004l") && left.contains("\x1b[?1003l"), "{left:?}");
    // (as a shell does, only once it has stopped; in an orphaned process
    // group, as some CI runners have, it does not stop but goes on)
    let pid = t.child.0.id() as libc::pid_t;
    for _ in 0..100 {
        let mut st = 0;
        // SAFETY: our own child; a stop is reported without reaping it.
        if unsafe { libc::waitpid(pid, &mut st, libc::WUNTRACED | libc::WNOHANG) } == pid {
            assert!(libc::WIFSTOPPED(st), "ended instead of stopping: {st:#x}");
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    t.signal(libc::SIGCONT);
    let back = |t: &Tui| t.since(at).split_once("\x1b[?1049h").is_some_and(|(_, after)| after.contains("\x1b[2J")) && t.shows("%");
    assert!(t.read(10_000, back), "not taken back:\n{:?}", t.screen());

    // pasted text is not typed
    t.type_keys(b"\x1b[200~q\x1b[201~");
    t.read(500, |_| false);
    assert!(t.child.0.try_wait().unwrap().is_none(), "a pasted q quit");

    // the daemon stops: the TUI says so and samples here; it comes back
    drop(daemon);
    assert!(t.read(15_000, |t| t.shows("no daemon on")), "{:?}", t.screen());
    let _ = std::fs::remove_file(&sock);
    let _daemon = start_daemon(dir, &sock);
    wait_for_daemon(dir, &sock);
    assert!(t.read(30_000, |t| t.shows("q quits") && !t.shows("no daemon on")), "{:?}", t.screen());

    t.type_keys(b"q");
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        t.read(50, |_| false);
        if let Some(st) = t.child.0.try_wait().unwrap() {
            assert!(st.success(), "{st}");
            break;
        }
        assert!(Instant::now() < until, "q did not quit");
    }
    assert!(t.since(0).ends_with("\x1b[?1049l"), "the terminal is left as it was");
}

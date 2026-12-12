//! Terminal output: a cell grid with front/back buffers; each frame writes
//! only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers are
//! sized on resize only, so steady-state rendering does not allocate.
use crate::sys::RawFd;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

#[cfg(unix)]
type Saved = libc::termios;
#[cfg(windows)]
type Saved = ();

/// The 8 basic ANSI colors (the full palette, not all used).
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Color {
    #[default]
    Default,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
}

/// A colour: the terminal default, one of the 8 ANSI colours, a 256-colour
/// palette index or 24-bit RGB.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Ink {
    #[default]
    Default,
    Ansi(Color),
    #[allow(dead_code)] // the palette index form, kept for themes that want it
    X256(u8),
    Rgb(u8, u8, u8),
}

impl Ink {
    pub const fn rgb(r: u8, g: u8, b: u8) -> Ink {
        Ink::Rgb(r, g, b)
    }
    pub const fn ansi(c: Color) -> Ink {
        match c {
            Color::Default => Ink::Default,
            c => Ink::Ansi(c),
        }
    }
    /// (r, g, b) of an RGB ink; other kinds give black.
    pub fn rgb8(self) -> (u8, u8, u8) {
        match self {
            Ink::Rgb(r, g, b) => (r, g, b),
            _ => (0, 0, 0),
        }
    }
    pub fn is_default(self) -> bool {
        self == Ink::Default
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Style {
    pub fg: Ink,
    pub bg: Ink,
    pub bold: bool,
    pub dim: bool,
}

impl Style {
    pub const PLAIN: Style = Style { fg: Ink::Default, bg: Ink::Default, bold: false, dim: false };
    pub const DIM: Style = Style { fg: Ink::Default, bg: Ink::Default, bold: false, dim: true };
    pub const BOLD: Style = Style { fg: Ink::Default, bg: Ink::Default, bold: true, dim: false };
    pub const fn fg(c: Color) -> Style {
        Style { fg: Ink::ansi(c), bg: Ink::Default, bold: false, dim: false }
    }
    pub const fn ink(k: Ink) -> Style {
        Style { fg: k, bg: Ink::Default, bold: false, dim: false }
    }
}

/// How RGB inks are written: 24-bit SGR when the terminal says it can
/// (COLORTERM=truecolor or 24bit), else mapped to the 256-colour cube.
static TRUECOLOR: AtomicBool = AtomicBool::new(false);

pub fn set_truecolor(on: bool) {
    TRUECOLOR.store(on, Ordering::Relaxed);
}

pub fn detect_truecolor() -> bool {
    matches!(std::env::var("COLORTERM").as_deref(), Ok("truecolor") | Ok("24bit"))
}

/// Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp).
pub fn to256(r: u8, g: u8, b: u8) -> u8 {
    let q = |x: u8| -> u8 {
        if x < 48 {
            0
        } else if x < 115 {
            1
        } else {
            ((x as u16 - 35) / 40) as u8
        }
    };
    let lvl = |i: u8| -> i32 { if i == 0 { 0 } else { 55 + i as i32 * 40 } };
    let (qr, qg, qb) = (q(r), q(g), q(b));
    let cube = 16 + 36 * qr + 6 * qg + qb;
    let avg = (r as i32 + g as i32 + b as i32).div_euclid(3);
    let gi = if avg > 238 { 23 } else { ((avg - 3).div_euclid(10)).max(0) };
    let gv = 8 + gi * 10;
    let d = |ar: i32, ag: i32, ab: i32, br: i32, bg: i32, bb: i32| (ar - br).pow(2) + (ag - bg).pow(2) + (ab - bb).pow(2);
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let dc = d(r, g, b, lvl(qr), lvl(qg), lvl(qb));
    let dg = d(r, g, b, gv, gv, gv);
    if dg < dc { (232 + gi) as u8 } else { cube }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub ch: char,
    pub st: Style,
}

impl Default for Cell {
    fn default() -> Self {
        Cell { ch: ' ', st: Style::PLAIN }
    }
}

#[derive(Default)]
pub struct Screen {
    pub w: usize,
    pub h: usize,
    pub back: Vec<Cell>,
    front: Vec<Cell>,
    out: Vec<u8>,
    full: bool,
    /// Writes that fell outside the screen (clipped); layout tests expect 0.
    pub clipped: usize,
}

impl Screen {
    pub fn resize(&mut self, w: usize, h: usize) {
        if w == self.w && h == self.h && !self.back.is_empty() {
            return;
        }
        self.back = vec![Cell::default(); w * h];
        self.front = vec![Cell::default(); w * h];
        // worst case per cell: cursor move (12) + SGR (MAX_SGR) + 4 bytes UTF-8
        self.out = Vec::with_capacity(w * h * (12 + Self::MAX_SGR + 4) + 64);
        self.w = w;
        self.h = h;
        self.full = true;
    }

    /// A grid that is drawn into but never flushed (the host view's page
    /// taller than the window): no front buffer, no output buffer.
    pub fn resize_grid(&mut self, w: usize, h: usize) {
        if w == self.w && h == self.h && self.back.len() == w * h {
            return;
        }
        self.back = vec![Cell::default(); w * h];
        self.w = w;
        self.h = h;
    }

    /// Repaint every cell on the next flush.
    pub fn invalidate(&mut self) {
        self.full = true;
    }

    pub fn clear(&mut self) {
        self.back.fill(Cell::default());
    }

    pub fn put(&mut self, x: usize, y: usize, ch: char, st: Style) {
        if x >= self.w || y >= self.h {
            self.clipped += 1;
            return;
        }
        self.back[y * self.w + x] = Cell { ch, st };
    }

    /// Write text at (x, y), clipped at `maxw` cells; returns cells used.
    pub fn text(&mut self, x: usize, y: usize, s: &str, st: Style, maxw: usize) -> usize {
        let mut n = 0;
        for ch in s.chars() {
            if n >= maxw {
                break;
            }
            self.put(x + n, y, ch, st);
            n += 1;
        }
        n
    }

    pub fn repeat(&mut self, x: usize, y: usize, ch: char, n: usize, st: Style) {
        for i in 0..n {
            self.put(x + i, y, ch, st);
        }
    }

    /// Longest SGR sequence: "\x1b[0;1;2;38;2;255;255;255;48;2;255;255;255m".
    pub const MAX_SGR: usize = 48;

    fn ink_sgr(out: &mut Vec<u8>, ink: Ink, bg: bool) {
        let base = if bg { 48 } else { 38 };
        match ink {
            Ink::Default => {}
            Ink::Ansi(c) => {
                let n = c as u8;
                if n != 0 {
                    let _ = write!(out, ";{}", if bg { 40 } else { 30 } + n);
                }
            }
            Ink::X256(i) => {
                let _ = write!(out, ";{base};5;{i}");
            }
            Ink::Rgb(r, g, b) => {
                if TRUECOLOR.load(Ordering::Relaxed) {
                    let _ = write!(out, ";{base};2;{r};{g};{b}");
                } else {
                    let _ = write!(out, ";{base};5;{}", to256(r, g, b));
                }
            }
        }
    }

    pub fn sgr(out: &mut Vec<u8>, st: Style) {
        out.extend_from_slice(b"\x1b[0");
        if st.bold {
            out.extend_from_slice(b";1");
        }
        if st.dim {
            out.extend_from_slice(b";2");
        }
        Self::ink_sgr(out, st.fg, false);
        Self::ink_sgr(out, st.bg, true);
        out.push(b'm');
    }

    /// Emit changed cells and swap. Returns bytes written.
    pub fn flush(&mut self, w: &mut dyn Write) -> usize {
        let mut o = std::mem::take(&mut self.out);
        o.clear();
        if self.full {
            o.extend_from_slice(b"\x1b[0m\x1b[2J");
        }
        let mut cur: Option<Style> = None;
        let (mut cx, mut cy) = (usize::MAX, usize::MAX);
        for y in 0..self.h {
            for x in 0..self.w {
                let i = y * self.w + x;
                let b = self.back[i];
                if !self.full && b == self.front[i] {
                    continue;
                }
                if cy != y || cx != x {
                    let _ = write!(o, "\x1b[{};{}H", y + 1, x + 1);
                }
                if cur != Some(b.st) {
                    Self::sgr(&mut o, b.st);
                    cur = Some(b.st);
                }
                let mut tmp = [0u8; 4];
                o.extend_from_slice(b.ch.encode_utf8(&mut tmp).as_bytes());
                cx = x + 1;
                cy = y;
            }
        }
        let n = if o.is_empty() {
            0
        } else {
            o.extend_from_slice(b"\x1b[0m");
            let _ = w.write_all(&o);
            let _ = w.flush();
            o.len()
        };
        self.front.copy_from_slice(&self.back);
        self.full = false;
        self.out = o;
        n
    }
}

// ---------------------------------------------------------------- terminal mode

/// Mouse reporting: button presses and releases (1000), motion while a
/// button is held (1002, touch drags), SGR coordinates (1006: no 223-column
/// limit, releases say which button). Wheel and swipe arrive as buttons 64/65.
pub const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
pub const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
const SCREEN_ON: &str = "\x1b[?1049h\x1b[?25l";
const SCREEN_OFF: &str = "\x1b[0m\x1b[?25h\x1b[?1049l";

/// The terminal's modes. `leave` is async-signal-safe (write and tcsetattr
/// only, flags in atomics): the signal and panic paths use it too.
pub struct Term {
    #[cfg_attr(windows, allow(dead_code))]
    pub fd_in: RawFd,
    pub fd_out: RawFd,
    /// the terminal's mode before enter (restored by leave)
    saved: Option<Saved>,
    /// mouse reporting wanted (the TUI: on unless --no-mouse or `mouse = false`)
    pub mouse: bool,
    /// mouse reporting is on now (leave turns it off)
    pub mouse_active: AtomicBool,
    /// in the alternate screen with the raw mode set
    pub active: AtomicBool,
}

impl Default for Term {
    fn default() -> Self {
        Term { fd_in: 0, fd_out: 1, saved: None, mouse: false, mouse_active: AtomicBool::new(false), active: AtomicBool::new(false) }
    }
}

#[cfg(windows)]
fn write_all_fd(_fd: RawFd, b: &[u8]) {
    let mut o = io::stdout().lock();
    let _ = o.write_all(b);
    let _ = o.flush();
}

#[cfg(unix)]
fn write_all_fd(fd: RawFd, mut b: &[u8]) {
    while !b.is_empty() {
        // SAFETY: b is valid for b.len() bytes; write(2) is async-signal-safe.
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if n == 0 {
            return;
        }
        b = &b[n as usize..];
    }
}

impl Term {
    pub fn enter(&mut self) {
        #[cfg(windows)]
        let out_tty = {
            crate::win::console::enter();
            self.saved = Some(());
            crate::win::console::is_console_out()
        };
        #[cfg(unix)]
        let out_tty = {
            // SAFETY: isatty/tcgetattr on fd_in with a valid termios buffer.
            unsafe {
                if libc::isatty(self.fd_in) != 0 {
                    let mut tio: libc::termios = std::mem::zeroed();
                    if libc::tcgetattr(self.fd_in, &mut tio) == 0 {
                        self.saved = Some(tio);
                    }
                }
            }
            // SAFETY: isatty has no memory arguments.
            unsafe { libc::isatty(self.fd_out) != 0 }
        };
        self.enter_tty(out_tty);
    }

    /// Raw mode, alternate screen, hidden cursor and (on a terminal, when
    /// wanted) mouse reporting. Also used on SIGCONT: the saved mode stays
    /// the one from before the first enter.
    pub fn enter_tty(&self, out_tty: bool) {
        #[cfg(unix)]
        if let Some(mut tio) = self.saved {
            tio.c_lflag &= !(libc::ICANON | libc::ECHO);
            tio.c_cc[libc::VMIN] = 1;
            tio.c_cc[libc::VTIME] = 0;
            // SAFETY: tio is a valid termios derived from the saved one.
            unsafe { libc::tcsetattr(self.fd_in, libc::TCSAFLUSH, &tio) };
        }
        let mut b = [0u8; 64];
        let mut n = SCREEN_ON.len();
        b[..n].copy_from_slice(SCREEN_ON.as_bytes());
        let on = self.mouse && out_tty;
        self.mouse_active.store(on, Ordering::SeqCst);
        if on {
            b[n..n + MOUSE_ON.len()].copy_from_slice(MOUSE_ON.as_bytes());
            n += MOUSE_ON.len();
        }
        self.active.store(true, Ordering::SeqCst);
        write_all_fd(self.fd_out, &b[..n]);
    }

    /// Undo enter: mouse reporting off first (so a terminal never stays in
    /// mouse mode), then the main screen, the cursor and the saved mode.
    /// Writes nothing when not entered.
    pub fn leave(&self) {
        if !self.active.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut b = [0u8; 64];
        let mut n = 0;
        if self.mouse_active.swap(false, Ordering::SeqCst) {
            b[..MOUSE_OFF.len()].copy_from_slice(MOUSE_OFF.as_bytes());
            n = MOUSE_OFF.len();
        }
        b[n..n + SCREEN_OFF.len()].copy_from_slice(SCREEN_OFF.as_bytes());
        n += SCREEN_OFF.len();
        write_all_fd(self.fd_out, &b[..n]);
        #[cfg(unix)]
        if let Some(tio) = self.saved {
            // SAFETY: restores the attributes saved by enter().
            unsafe { libc::tcsetattr(self.fd_in, libc::TCSAFLUSH, &tio) };
        }
        #[cfg(windows)]
        if self.saved.is_some() {
            crate::win::console::leave();
        }
    }

    /// (columns, rows) of the terminal on stdout, 80x24 if unknown.
    pub fn size(&self) -> (usize, usize) {
        #[cfg(windows)]
        return crate::win::console::size().unwrap_or((80, 24));
        #[cfg(unix)]
        {
            // SAFETY: TIOCGWINSZ writes a winsize into ws.
            let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
            let r = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) };
            if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 { (ws.ws_col as usize, ws.ws_row as usize) } else { (80, 24) }
        }
    }
}

// ---------------------------------------------------------------- signals

/// Set by SIGTERM, SIGINT, SIGHUP and SIGQUIT; checked by the main loop.
pub static QUIT: AtomicBool = AtomicBool::new(false);
/// Set on SIGCONT: repaint every cell.
pub static REDRAW_ALL: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static WAKE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
/// The terminal set up by the TUI (restored by the signal and panic paths).
static ACTIVE_TERM: AtomicPtr<Term> = AtomicPtr::new(std::ptr::null_mut());

#[cfg(unix)]
fn wake() {
    let fd = WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the buffer is a static byte.
        unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) };
    }
}

fn with_term(f: impl FnOnce(&Term)) {
    let p = ACTIVE_TERM.load(Ordering::SeqCst);
    if !p.is_null() {
        // SAFETY: set_active stores a Term that outlives the registration
        // (cleared before it is dropped); only its atomics and fds are used.
        f(unsafe { &*p });
    }
}

/// Register the TUI's terminal for the signal and panic paths (None: gone).
pub fn set_active(t: Option<&Term>) {
    ACTIVE_TERM.store(t.map_or(std::ptr::null_mut(), |t| t as *const Term as *mut Term), Ordering::SeqCst);
}

/// Leave the TUI's terminal modes (mouse reporting first) from a signal or
/// panic path; nothing when the TUI is not running.
pub fn emergency_restore() {
    with_term(Term::leave);
}

#[cfg(unix)]
extern "C" fn on_signal(sig: libc::c_int) {
    if sig != libc::SIGWINCH {
        QUIT.store(true, Ordering::Relaxed); // TERM, INT, HUP, QUIT
    }
    wake();
}

#[cfg(unix)]
fn set_handler(sig: libc::c_int, h: libc::sighandler_t) {
    // SAFETY: a zeroed sigaction with a plain handler (or SIG_DFL) is valid.
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = h;
        libc::sigaction(sig, &act, std::ptr::null_mut());
    }
}

#[cfg(unix)]
extern "C" fn on_tstp(_: libc::c_int) {
    emergency_restore();
    set_handler(libc::SIGTSTP, libc::SIG_DFL);
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTSTP);
        libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
        libc::raise(libc::SIGTSTP); // stops here until fg
    }
    set_handler(libc::SIGTSTP, on_tstp as extern "C" fn(libc::c_int) as libc::sighandler_t);
    retake();
}

#[cfg(unix)]
extern "C" fn on_cont(_: libc::c_int) {
    retake();
}

#[cfg(unix)]
fn retake() {
    with_term(|t| {
        if !t.active.load(Ordering::SeqCst) {
            // SAFETY: isatty has no memory arguments.
            t.enter_tty(unsafe { libc::isatty(t.fd_out) } != 0);
        }
    });
    REDRAW_ALL.store(true, Ordering::SeqCst);
    wake();
}

#[cfg(unix)]
extern "C" fn on_crash(sig: libc::c_int) {
    emergency_restore();
    set_handler(sig, libc::SIG_DFL);
    // SAFETY: raise is async-signal-safe.
    unsafe { libc::raise(sig) };
}

#[cfg(unix)]
pub fn install_signals(wake_fd: RawFd) {
    WAKE_FD.store(wake_fd, Ordering::Relaxed);
    let h = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sg in [libc::SIGWINCH, libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
        set_handler(sg, h);
    }
    set_handler(libc::SIGTSTP, on_tstp as extern "C" fn(libc::c_int) as libc::sighandler_t);
    set_handler(libc::SIGCONT, on_cont as extern "C" fn(libc::c_int) as libc::sighandler_t);
    let c = on_crash as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sg in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT] {
        set_handler(sg, c);
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emergency_restore();
        prev(info);
    }));
}

#[cfg(unix)]
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> isize {
    // SAFETY: buf is valid for buf.len() bytes.
    unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) }
}

#[cfg(windows)]
static WIN_WAKE: std::sync::OnceLock<std::net::TcpStream> = std::sync::OnceLock::new();
#[cfg(windows)]
static WIN_INPUT: std::sync::OnceLock<crate::sys::LocalStream> = std::sync::OnceLock::new();

#[cfg(windows)]
fn wake() {
    if let Some(w) = WIN_WAKE.get() {
        let _ = (&mut &*w).write(b"x");
    }
}

#[cfg(windows)]
pub fn install_signals(wake_fd: RawFd) {
    use std::os::windows::io::FromRawSocket;
    let w = std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_socket(wake_fd as u64) });
    if let (Ok(w1), Ok(w2)) = (w.try_clone(), w.try_clone()) {
        let _ = WIN_WAKE.set(w1);
        if let Ok((r, keys)) = crate::sys::LocalStream::pair() {
            let _ = r.set_nonblocking(true);
            if WIN_INPUT.set(r).is_ok() {
                crate::win::console::spawn_reader(keys, w2);
            }
        }
    }
    crate::win::console::on_ctrl_event(|| {
        QUIT.store(true, Ordering::Relaxed);
        wake();
    });
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emergency_restore();
        prev(info);
    }));
}

pub fn input_fd() -> RawFd {
    #[cfg(windows)]
    return WIN_INPUT.get().map_or(-1, crate::sys::AsRawFd::as_raw_fd);
    #[cfg(unix)]
    return 0;
}

#[cfg(windows)]
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> isize {
    use std::os::windows::io::FromRawSocket;
    let s = std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_socket(fd as u64) });
    match io::Read::read(&mut &*s, buf) {
        Ok(n) => n as isize,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => -1,
        Err(_) => -1,
    }
}

/// (user+system CPU microseconds, max RSS KiB) of this process.
pub fn rusage() -> (i64, i64) {
    crate::sys::rusage()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn read_pipe(fd: RawFd) -> String {
        let mut b = [0u8; 256];
        let n = read_fd(fd, &mut b);
        String::from_utf8_lossy(&b[..n.max(0) as usize]).into_owned()
    }

    #[test]
    #[cfg(unix)]
    fn terminal_modes_mouse_on_only_on_a_terminal_always_off_on_leave() {
        let mut fds = [0; 2];
        // SAFETY: fds holds two ints.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let tm = Term { fd_in: -1, fd_out: fds[1], mouse: true, ..Term::default() };
        // on a terminal: alternate screen, cursor hidden, mouse reporting on;
        // leave turns mouse reporting off before leaving the alternate screen
        tm.enter_tty(true);
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{MOUSE_ON}"));
        tm.leave();
        let off = read_pipe(fds[0]);
        assert_eq!(off, format!("{MOUSE_OFF}{SCREEN_OFF}"));
        for m in ["\x1b[?1000l", "\x1b[?1002l", "\x1b[?1006l"] {
            assert!(off.contains(m));
        }
        // a second leave (signal path, then the normal exit) writes nothing
        tm.leave();
        tm.enter_tty(true); // SIGCONT: the same sequences again
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{MOUSE_ON}"));
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{MOUSE_OFF}{SCREEN_OFF}"));
        // not a terminal, or --no-mouse: never enabled, so not disabled either
        tm.enter_tty(false);
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{SCREEN_OFF}"));
        let tm = Term { fd_in: -1, fd_out: fds[1], mouse: false, ..Term::default() };
        tm.enter_tty(true);
        assert!(!tm.mouse_active.load(Ordering::SeqCst));
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{SCREEN_OFF}"));
        // SAFETY: both fds are ours.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
    #[test]
    fn screen_diff_only_writes_changes() {
        let mut s = Screen::default();
        s.resize(10, 2);
        s.clear();
        s.text(0, 0, "hello", Style::BOLD, 10);
        let mut sink = io::sink();
        let first = s.flush(&mut sink);
        assert!(first > 20);
        s.clear();
        s.text(0, 0, "hello", Style::BOLD, 10);
        assert_eq!(s.flush(&mut sink), 0);
        s.put(9, 1, '\u{2588}', Style::fg(Color::Red));
        let third = s.flush(&mut sink);
        assert!(third > 0 && third < 30);
    }

    #[test]
    fn colour_256_mapping_and_sgr() {
        assert_eq!(to256(0, 0, 0), 16);
        assert_eq!(to256(255, 255, 255), 231);
        assert_eq!(to256(255, 0, 0), 196);
        assert_eq!(to256(0, 255, 0), 46);
        assert_eq!(to256(128, 128, 128), 244);
        let saved = TRUECOLOR.load(Ordering::Relaxed);
        let sgr = |st: Style| {
            let mut v = Vec::new();
            Screen::sgr(&mut v, st);
            String::from_utf8(v).unwrap()
        };
        set_truecolor(true);
        assert_eq!(sgr(Style { fg: Ink::rgb(1, 2, 3), bg: Ink::X256(236), bold: true, dim: false }), "\x1b[0;1;38;2;1;2;3;48;5;236m");
        let longest = sgr(Style { fg: Ink::rgb(255, 255, 255), bg: Ink::rgb(255, 255, 255), bold: true, dim: true });
        assert!(longest.len() <= Screen::MAX_SGR);
        set_truecolor(false);
        assert_eq!(sgr(Style::ink(Ink::rgb(255, 0, 0))), "\x1b[0;38;5;196m");
        assert_eq!(sgr(Style::fg(Color::Red)), "\x1b[0;31m");
        set_truecolor(saved);
    }
}

//! Terminal output: a cell grid with front/back buffers; each frame writes
//! only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers are
//! sized on resize only, so steady-state rendering does not allocate.
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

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

#[derive(Default)]
pub struct Term {
    saved: Option<libc::termios>,
}

impl Term {
    pub fn enter(&mut self) {
        // SAFETY: isatty/tcgetattr/tcsetattr on fd 0 with a valid termios buffer.
        unsafe {
            if libc::isatty(0) != 0 {
                let mut tio: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(0, &mut tio) == 0 {
                    self.saved = Some(tio);
                    tio.c_lflag &= !(libc::ICANON | libc::ECHO);
                    tio.c_cc[libc::VMIN] = 1;
                    tio.c_cc[libc::VTIME] = 0;
                    libc::tcsetattr(0, libc::TCSAFLUSH, &tio);
                }
            }
        }
        let _ = io::stdout().write_all(b"\x1b[?1049h\x1b[?25l");
        let _ = io::stdout().flush();
    }

    pub fn leave(&mut self) {
        let _ = io::stdout().write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
        if let Some(tio) = self.saved.take() {
            // SAFETY: restores the attributes saved by enter().
            unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &tio) };
        }
    }

    /// (columns, rows) of the terminal on stdout, 80x24 if unknown.
    pub fn size(&self) -> (usize, usize) {
        // SAFETY: TIOCGWINSZ writes a winsize into ws.
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) };
        if r == 0 && ws.ws_col > 0 && ws.ws_row > 0 { (ws.ws_col as usize, ws.ws_row as usize) } else { (80, 24) }
    }
}

// ---------------------------------------------------------------- syscalls

/// Set by SIGTERM; checked by the main loop.
pub static QUIT: AtomicBool = AtomicBool::new(false);
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    if sig == libc::SIGTERM {
        QUIT.store(true, Ordering::Relaxed);
    }
    let fd = WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) is async-signal-safe; the buffer is a static byte.
        unsafe { libc::write(fd, b"x".as_ptr().cast(), 1) };
    }
}

/// Route SIGWINCH and SIGTERM to a byte on `wake_fd` (a non-blocking socket).
pub fn install_signals(wake_fd: RawFd) {
    WAKE_FD.store(wake_fd, Ordering::Relaxed);
    // SAFETY: a zeroed sigaction with a plain handler is valid; the handler
    // only touches atomics and calls write(2).
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        libc::sigaction(libc::SIGWINCH, &act, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &act, std::ptr::null_mut());
    }
}

/// read(2) straight from a raw fd (stdin is used unbuffered); <= 0 on EOF/error.
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> isize {
    // SAFETY: buf is valid for buf.len() bytes.
    unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) }
}

/// (user+system CPU microseconds, max RSS KiB) of this process.
pub fn rusage() -> (i64, i64) {
    // SAFETY: getrusage fills a zeroed rusage.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let us = (ru.ru_utime.tv_sec + ru.ru_stime.tv_sec) as i64 * 1_000_000 + (ru.ru_utime.tv_usec + ru.ru_stime.tv_usec) as i64;
    let rss = if cfg!(target_os = "macos") { ru.ru_maxrss as i64 / 1024 } else { ru.ru_maxrss as i64 };
    (us, rss)
}

#[cfg(test)]
mod tests {
    use super::*;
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

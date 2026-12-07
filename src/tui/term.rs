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

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Style {
    pub fg: Color,
    pub bold: bool,
    pub dim: bool,
}

impl Style {
    pub const PLAIN: Style = Style { fg: Color::Default, bold: false, dim: false };
    pub const DIM: Style = Style { fg: Color::Default, bold: false, dim: true };
    pub const BOLD: Style = Style { fg: Color::Default, bold: true, dim: false };
    pub const fn fg(c: Color) -> Style {
        Style { fg: c, bold: false, dim: false }
    }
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
}

impl Screen {
    pub fn resize(&mut self, w: usize, h: usize) {
        if w == self.w && h == self.h && !self.back.is_empty() {
            return;
        }
        self.back = vec![Cell::default(); w * h];
        self.front = vec![Cell::default(); w * h];
        // worst case per cell: cursor move (12) + SGR (16) + 4 bytes UTF-8
        self.out = Vec::with_capacity(w * h * 32 + 64);
        self.w = w;
        self.h = h;
        self.full = true;
    }

    pub fn clear(&mut self) {
        self.back.fill(Cell::default());
    }

    pub fn put(&mut self, x: usize, y: usize, ch: char, st: Style) {
        if x >= self.w || y >= self.h {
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

    fn sgr(out: &mut Vec<u8>, st: Style) {
        out.extend_from_slice(b"\x1b[0");
        if st.bold {
            out.extend_from_slice(b";1");
        }
        if st.dim {
            out.extend_from_slice(b";2");
        }
        let code: &[u8] = match st.fg {
            Color::Default => b"",
            Color::Red => b";31",
            Color::Green => b";32",
            Color::Yellow => b";33",
            Color::Blue => b";34",
            Color::Magenta => b";35",
            Color::Cyan => b";36",
            Color::White => b";37",
        };
        out.extend_from_slice(code);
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

/// poll(2) for input on `fds` (negative fds are ignored); returns which are
/// readable or hung up.
pub fn poll_in<const N: usize>(fds: [RawFd; N], timeout_ms: i32) -> [bool; N] {
    let mut p: [libc::pollfd; N] = fds.map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
    // SAFETY: p is a valid array of N pollfd.
    unsafe { libc::poll(p.as_mut_ptr(), N as libc::nfds_t, timeout_ms) };
    p.map(|x| x.fd >= 0 && x.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0)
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
}

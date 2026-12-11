//! Terminal output: a cell grid with front/back buffers; each frame writes
//! only changed cells (cursor moves + SGR + UTF-8) in one write(). Buffers are
//! sized on resize only, so steady-state rendering does not allocate.
use crate::sys::RawFd;
use std::io::{self, Write};
#[cfg(unix)]
use std::sync::atomic::AtomicI32;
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
/// (COLORTERM=truecolor or 24bit), else mapped to the 256-colour cube, or to
/// the 16-colour ANSI palette when `LOW_COLOR` (`force_tty`) is enabled.
static TRUECOLOR: AtomicBool = AtomicBool::new(false);
static LOW_COLOR: AtomicBool = AtomicBool::new(false);

pub fn set_truecolor(on: bool) {
    TRUECOLOR.store(on, Ordering::Relaxed);
}

pub fn set_low_color(on: bool) {
    LOW_COLOR.store(on, Ordering::Relaxed);
}

/// Windows programs get no COLORTERM (Windows Terminal sets none and ssh
/// passes none on), but every Windows 10 console and Windows Terminal draw
/// 24-bit colour: there it is the default unless COLORTERM says otherwise.
pub fn detect_truecolor() -> bool {
    match std::env::var("COLORTERM").as_deref() {
        Ok("truecolor") | Ok("24bit") => true,
        Ok(v) if !v.is_empty() => false,
        _ => crate::sys::IS_WINDOWS,
    }
}

/// Nearest standard 16-colour ANSI palette index (0..7 normal, 8..15 bright).
pub fn to16(r: u8, g: u8, b: u8) -> u8 {
    const PAL: [(i32, i32, i32); 16] = [
        (0, 0, 0),
        (170, 0, 0),
        (0, 170, 0),
        (170, 170, 0),
        (0, 0, 170),
        (170, 0, 170),
        (0, 170, 170),
        (170, 170, 170),
        (85, 85, 85),
        (255, 85, 85),
        (85, 255, 85),
        (255, 255, 85),
        (85, 85, 255),
        (255, 85, 255),
        (85, 255, 255),
        (255, 255, 255),
    ];
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let mut best = 0u8;
    let mut best_d = i32::MAX;
    for (i, &(pr, pg, pb)) in PAL.iter().enumerate() {
        let d = (r - pr) * (r - pr) + (g - pg) * (g - pg) + (b - pb) * (b - pb);
        if d < best_d {
            best_d = d;
            best = i as u8;
        }
    }
    best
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

    /// Draw one character into one cell. Control characters (C0, DEL, C1)
    /// become '?': names come from processes and remote daemons, and an
    /// escape sequence among them would move the cursor or retitle the
    /// terminal. A wide glyph here takes one cell; `text` gives it two.
    #[inline]
    pub fn put(&mut self, x: usize, y: usize, ch: char, st: Style) {
        self.set(x, y, clean_char(ch), st);
    }

    #[inline]
    fn set(&mut self, x: usize, y: usize, ch: char, st: Style) {
        if x >= self.w || y >= self.h {
            self.clipped += 1;
            return;
        }
        let i = y * self.w + x;
        // overwriting half of a wide glyph: blank its other half
        if self.back[i].ch == WIDE_TAIL {
            if x > 0 {
                self.back[i - 1].ch = ' ';
            }
        } else if x + 1 < self.w && self.back[i + 1].ch == WIDE_TAIL {
            self.back[i + 1].ch = ' ';
        }
        self.back[i] = Cell { ch, st };
    }

    /// Write text at (x, y), clipped at `maxw` cells; returns cells used.
    /// Wide glyphs (CJK, emoji) take two cells, or '…' when only one is
    /// left; zero-width ones (combining marks, joiners) are dropped.
    pub fn text(&mut self, x: usize, y: usize, s: &str, st: Style, maxw: usize) -> usize {
        let mut n = 0;
        for ch in s.chars() {
            if n >= maxw {
                break;
            }
            if (ch as u32) < 0x7f {
                self.put(x + n, y, ch, st);
                n += 1;
                continue;
            }
            match char_width(ch) {
                0 => {}
                1 => {
                    self.put(x + n, y, ch, st);
                    n += 1;
                }
                _ => {
                    if n + 2 > maxw || x + n + 2 > self.w {
                        self.put(x + n, y, '…', st);
                        n += 1;
                        break;
                    }
                    self.set(x + n, y, ch, st);
                    self.set(x + n + 1, y, WIDE_TAIL, st);
                    n += 2;
                }
            }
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

    #[inline]
    fn push_u8(out: &mut Vec<u8>, v: u8) {
        if v >= 100 {
            out.push(b'0' + v / 100);
            out.push(b'0' + (v / 10) % 10);
            out.push(b'0' + v % 10);
        } else if v >= 10 {
            out.push(b'0' + v / 10);
            out.push(b'0' + v % 10);
        } else {
            out.push(b'0' + v);
        }
    }

    #[inline]
    fn push_usize(out: &mut Vec<u8>, mut v: usize) {
        if v < 10 {
            out.push(b'0' + v as u8);
            return;
        }
        if v < 100 {
            out.push(b'0' + (v / 10) as u8);
            out.push(b'0' + (v % 10) as u8);
            return;
        }
        if v < 1000 {
            out.push(b'0' + (v / 100) as u8);
            out.push(b'0' + ((v / 10) % 10) as u8);
            out.push(b'0' + (v % 10) as u8);
            return;
        }
        let mut buf = [0u8; 20];
        let mut i = 20;
        while v > 0 {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        out.extend_from_slice(&buf[i..]);
    }

    #[inline]
    fn ansi16_sgr(out: &mut Vec<u8>, idx: u8, bg: bool) {
        out.push(b';');
        let base = if idx < 8 {
            if bg { 40 } else { 30 }
        } else if bg {
            100
        } else {
            90
        };
        Self::push_u8(out, base + (idx & 7));
    }

    #[inline]
    fn ink_sgr(out: &mut Vec<u8>, ink: Ink, bg: bool, truecolor: bool, low_color: bool) {
        match ink {
            Ink::Default => {}
            Ink::Ansi(c) => {
                let n = c as u8;
                if n != 0 {
                    out.push(b';');
                    Self::push_u8(out, if bg { 40 } else { 30 } + n);
                }
            }
            Ink::X256(i) => {
                if low_color {
                    Self::ansi16_sgr(out, if i < 16 { i } else { 7 }, bg);
                } else {
                    out.extend_from_slice(if bg { b";48;5;" } else { b";38;5;" });
                    Self::push_u8(out, i);
                }
            }
            Ink::Rgb(r, g, b) => {
                if low_color {
                    Self::ansi16_sgr(out, to16(r, g, b), bg);
                } else if truecolor {
                    out.extend_from_slice(if bg { b";48;2;" } else { b";38;2;" });
                    Self::push_u8(out, r);
                    out.push(b';');
                    Self::push_u8(out, g);
                    out.push(b';');
                    Self::push_u8(out, b);
                } else {
                    out.extend_from_slice(if bg { b";48;5;" } else { b";38;5;" });
                    Self::push_u8(out, to256(r, g, b));
                }
            }
        }
    }

    #[inline]
    fn sgr_tc(out: &mut Vec<u8>, st: Style, truecolor: bool, low_color: bool) {
        out.extend_from_slice(b"\x1b[0");
        if st.bold {
            out.extend_from_slice(b";1");
        }
        if st.dim {
            out.extend_from_slice(b";2");
        }
        Self::ink_sgr(out, st.fg, false, truecolor, low_color);
        Self::ink_sgr(out, st.bg, true, truecolor, low_color);
        out.push(b'm');
    }

    pub fn sgr(out: &mut Vec<u8>, st: Style) {
        Self::sgr_tc(out, st, TRUECOLOR.load(Ordering::Relaxed), LOW_COLOR.load(Ordering::Relaxed));
    }

    /// Emit changed cells and swap. Returns bytes written.
    pub fn flush(&mut self, w: &mut dyn Write) -> usize {
        let mut o = std::mem::take(&mut self.out);
        o.clear();
        let full = self.full;
        if full {
            o.extend_from_slice(b"\x1b[0m\x1b[2J");
        }
        let truecolor = TRUECOLOR.load(Ordering::Relaxed);
        let low_color = LOW_COLOR.load(Ordering::Relaxed);
        let mut cur: Option<Style> = None;
        let (mut cx, mut cy) = (usize::MAX, usize::MAX);
        let width = self.w;
        for y in 0..self.h {
            let row_start = y * width;
            let row_end = row_start + width;
            let back_row = &self.back[row_start..row_end];
            let front_row = &self.front[row_start..row_end];
            if !full && back_row == front_row {
                continue;
            }
            for x in 0..width {
                let b = back_row[x];
                if !full && b == front_row[x] {
                    continue;
                }
                if b.ch == WIDE_TAIL {
                    // drawn by the wide glyph to its left
                    continue;
                }
                if cy != y || cx != x {
                    o.extend_from_slice(b"\x1b[");
                    Self::push_usize(&mut o, y + 1);
                    o.push(b';');
                    Self::push_usize(&mut o, x + 1);
                    o.push(b'H');
                }
                if cur != Some(b.st) {
                    Self::sgr_tc(&mut o, b.st, truecolor, low_color);
                    cur = Some(b.st);
                }
                if b.ch == ' ' && WIN_FILL && b.st.bg != Ink::Default {
                    // Windows' console host skips plain spaces it thinks are
                    // blank and clears with erase sequences, which terminals
                    // without "background colour erase" (bce) leave in their
                    // own colour: a no-break space looks the same and is sent
                    o.extend_from_slice("\u{a0}".as_bytes());
                } else if b.ch.is_ascii() {
                    o.push(b.ch as u8);
                } else {
                    let mut tmp = [0u8; 4];
                    o.extend_from_slice(b.ch.encode_utf8(&mut tmp).as_bytes());
                }
                // a symbol some terminals draw two columns wide (▲ ■ ↯):
                // place the next cell explicitly, so the rest of the row
                // never shifts and leaves stale characters
                cx = if narrow_everywhere(b.ch) { x + 1 } else { usize::MAX };
                cy = y;
            }
        }
        let (n, ok) = if o.is_empty() {
            (0, true)
        } else {
            o.extend_from_slice(b"\x1b[0m");
            let ok = w.write_all(&o).is_ok() && w.flush().is_ok();
            self.front.copy_from_slice(&self.back);
            (o.len(), ok)
        };
        // after a failed write what the terminal shows is unknown: the next
        // flush repaints everything rather than diff against it
        self.full = !ok;
        self.out = o;
        n
    }
}

/// The right half of a wide glyph drawn in the cell to its left: never
/// written to the terminal. A control character, so no content can carry it.
pub const WIDE_TAIL: char = '\0';

/// A character safe to send to the terminal: C0 controls, DEL and C1
/// controls (which some terminals treat as ESC-sequences) become '?'.
#[inline]
pub fn clean_char(c: char) -> char {
    let u = c as u32;
    if (0x20..0x7f).contains(&u) || u > 0x9f { c } else { '?' }
}

/// Terminal cells a character takes: 0 for combining marks, joiners and
/// variation selectors, 2 for East Asian wide and full-width characters
/// and emoji, else 1. A small table of the common blocks, not all of
/// Unicode's East Asian Width data.
#[inline]
pub fn char_width(c: char) -> usize {
    let u = c as u32;
    if u < 0x300 {
        return 1;
    }
    match u {
        0x300..=0x36f | 0x200b..=0x200f | 0x20d0..=0x20ff | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0xe0100..=0xe01ef => 0,
        0x1100..=0x115f
        | 0x231a..=0x231b
        | 0x2329..=0x232a
        | 0x23e9..=0x23ec
        | 0x23f0
        | 0x23f3
        | 0x25fd..=0x25fe
        | 0x2614..=0x2615
        | 0x2648..=0x2653
        | 0x267f
        | 0x2693
        | 0x26a1
        | 0x26aa..=0x26ab
        | 0x26bd..=0x26be
        | 0x26c4..=0x26c5
        | 0x26ce
        | 0x26d4
        | 0x26ea
        | 0x26f2..=0x26f3
        | 0x26f5
        | 0x26fa
        | 0x26fd
        | 0x2705
        | 0x270a..=0x270b
        | 0x2728
        | 0x274c
        | 0x274e
        | 0x2753..=0x2755
        | 0x2757
        | 0x2795..=0x2797
        | 0x27b0
        | 0x27bf
        | 0x2b1b..=0x2b1c
        | 0x2b50
        | 0x2b55
        | 0x2e80..=0x303e
        | 0x3041..=0x33ff
        | 0x3400..=0x4dbf
        | 0x4e00..=0x9fff
        | 0xa000..=0xa4cf
        | 0xa960..=0xa97f
        | 0xac00..=0xd7a3
        | 0xf900..=0xfaff
        | 0xfe10..=0xfe19
        | 0xfe30..=0xfe6f
        | 0xff00..=0xff60
        | 0xffe0..=0xffe6
        | 0x16fe0..=0x16fe4
        | 0x17000..=0x18cff
        | 0x1b000..=0x1b2ff
        | 0x1f004
        | 0x1f0cf
        | 0x1f18e
        | 0x1f191..=0x1f19a
        | 0x1f200..=0x1f251
        | 0x1f300..=0x1f64f
        | 0x1f680..=0x1f6ff
        | 0x1f7e0..=0x1f7eb
        | 0x1f90c..=0x1f9ff
        | 0x1fa70..=0x1faff
        | 0x20000..=0x3fffd => 2,
        _ => 1,
    }
}

/// Cells a string takes when drawn with `Screen::text`.
#[inline]
pub fn str_width(s: &str) -> usize {
    if s.is_ascii() { s.len() } else { s.chars().map(char_width).sum() }
}

/// Painted blanks as no-break spaces (see `flush`).
const WIN_FILL: bool = crate::sys::IS_WINDOWS;

/// Characters every terminal draws one column wide: ASCII, Latin-1, box
/// drawing, block elements and braille (the graphs). Others are placed
/// one by one.
fn narrow_everywhere(c: char) -> bool {
    matches!(c as u32, 0x20..=0x7e | 0xa0..=0x24f | 0x2500..=0x259f | 0x2800..=0x28ff)
}

// ---------------------------------------------------------------- terminal mode

/// Mouse reporting: button presses and releases (1000), motion while a
/// button is held (1002, touch drags), SGR coordinates (1006: no 223-column
/// limit, releases say which button). Wheel and swipe arrive as buttons 64/65.
pub const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
pub const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
/// Alternate screen, cursor hidden, autowrap off: a glyph in the last
/// column (a wide one, or one the terminal draws wider than we think)
/// must not wrap and scroll the whole screen.
const SCREEN_ON: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l";
const SCREEN_OFF: &str = "\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l";
/// Colour-scheme reports on (mode 2031: the terminal says when it turns
/// light or dark) and queries for the scheme now (DSR 996) and the
/// background colour (OSC 11), so `preset = "auto"` can follow the terminal.
pub const APPEAR_ON: &str = "\x1b[?2031h\x1b[?996n\x1b]11;?\x1b\\";
const APPEAR_OFF: &str = "\x1b[?2031l";
/// Ask again for the colour scheme and background (for terminals that do
/// not report a change by themselves).
pub const BG_QUERY: &str = "\x1b[?996n\x1b]11;?\x1b\\";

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
    /// colour-scheme reports are on (leave turns them off)
    appear_active: AtomicBool,
}

impl Default for Term {
    fn default() -> Self {
        Term {
            fd_in: 0,
            fd_out: 1,
            saved: None,
            mouse: false,
            mouse_active: AtomicBool::new(false),
            active: AtomicBool::new(false),
            appear_active: AtomicBool::new(false),
        }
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
        let mut b = [0u8; 96];
        let mut n = SCREEN_ON.len();
        b[..n].copy_from_slice(SCREEN_ON.as_bytes());
        let on = self.mouse && out_tty;
        self.mouse_active.store(on, Ordering::SeqCst);
        if on {
            b[n..n + MOUSE_ON.len()].copy_from_slice(MOUSE_ON.as_bytes());
            n += MOUSE_ON.len();
        }
        self.appear_active.store(out_tty, Ordering::SeqCst);
        if out_tty {
            b[n..n + APPEAR_ON.len()].copy_from_slice(APPEAR_ON.as_bytes());
            n += APPEAR_ON.len();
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
        if self.appear_active.swap(false, Ordering::SeqCst) {
            b[n..n + APPEAR_OFF.len()].copy_from_slice(APPEAR_OFF.as_bytes());
            n += APPEAR_OFF.len();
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
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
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
/// ^Z: give the terminal back (mouse reporting off, main screen, the saved
/// mode), stop as the default action would, and take it again on fg. When
/// the stop is discarded (an orphaned process group) the terminal is taken
/// back at once.
extern "C" fn on_tstp(_: libc::c_int) {
    emergency_restore();
    set_handler(libc::SIGTSTP, libc::SIG_DFL);
    // SAFETY: sigset operations on a local set; raise and sigprocmask are
    // async-signal-safe.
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
/// fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
/// terminal again if it was given back.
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
/// A crash: restore the terminal, then die of the same signal.
extern "C" fn on_crash(sig: libc::c_int) {
    emergency_restore();
    set_handler(sig, libc::SIG_DFL);
    // SAFETY: raise is async-signal-safe.
    unsafe { libc::raise(sig) };
}

#[cfg(unix)]
/// SIGWINCH and the quit signals wake the loop through `wake_fd` (a
/// non-blocking socket); ^Z and fg give the terminal back and take it again;
/// crashes and panics restore it before the process dies.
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
    // a panic prints its message on the main screen, mouse reporting off
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        emergency_restore();
        prev(info);
    }));
}

#[cfg(unix)]
/// read(2) straight from a raw fd (stdin is used unbuffered); <= 0 on EOF/error.
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> isize {
    // SAFETY: buf is valid for buf.len() bytes.
    unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) }
}

// ---------------------------------------------------------------- Windows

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

/// ^C, ^Break and closing the console window quit through the loop (as the
/// quit signals do on Unix); console input arrives on a socket fed by a
/// reader thread (`input_fd`) and resizes wake the loop; panics restore the
/// console first.
#[cfg(windows)]
pub fn install_signals(wake_fd: RawFd) {
    use std::os::windows::io::FromRawSocket;
    // SAFETY: wake_fd is the loop's socket; ManuallyDrop leaves it open and
    // try_clone gives this module its own handles to it.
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

/// Where keyboard input is read from: fd 0 on Unix, the console reader's
/// socket on Windows.
pub fn input_fd() -> RawFd {
    #[cfg(windows)]
    return WIN_INPUT.get().map_or(-1, crate::sys::AsRawFd::as_raw_fd);
    #[cfg(unix)]
    return 0;
}

#[cfg(windows)]
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> isize {
    use std::os::windows::io::FromRawSocket;
    // SAFETY: fd is a socket owned elsewhere; ManuallyDrop keeps it open.
    let s = std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_socket(fd as u64) });
    match io::Read::read(&mut &*s, buf) {
        Ok(n) => n as isize,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => -1,
        Err(_) => -1,
    }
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
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{MOUSE_ON}{APPEAR_ON}"));
        tm.leave();
        let off = read_pipe(fds[0]);
        assert_eq!(off, format!("{MOUSE_OFF}{APPEAR_OFF}{SCREEN_OFF}"));
        for m in ["\x1b[?1000l", "\x1b[?1002l", "\x1b[?1006l"] {
            assert!(off.contains(m));
        }
        // a second leave (signal path, then the normal exit) writes nothing
        tm.leave();
        tm.enter_tty(true); // SIGCONT: the same sequences again
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{MOUSE_ON}{APPEAR_ON}"));
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{MOUSE_OFF}{APPEAR_OFF}{SCREEN_OFF}"));
        // not a terminal, or --no-mouse: never enabled, so not disabled either
        tm.enter_tty(false);
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{SCREEN_OFF}"));
        let tm = Term { fd_in: -1, fd_out: fds[1], mouse: false, ..Term::default() };
        tm.enter_tty(true);
        assert!(!tm.mouse_active.load(Ordering::SeqCst));
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{APPEAR_ON}{APPEAR_OFF}{SCREEN_OFF}"));
        // SAFETY: both fds are ours.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
    #[test]
    fn symbols_of_uncertain_width_reposition_the_cursor() {
        let mut s = Screen::default();
        s.resize(6, 1);
        s.clear();
        s.text(0, 0, "a▼b⣿─c", Style::PLAIN, 6);
        let mut out = Vec::new();
        s.flush(&mut out);
        let t = String::from_utf8(out).unwrap();
        // after ▼ the cursor is placed for b; braille and box drawing run on
        assert!(t.contains("a▼\x1b[1;3Hb⣿─c"), "{t:?}");
    }

    fn flushed(s: &mut Screen) -> String {
        let mut out = Vec::new();
        s.flush(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn control_characters_in_names_never_reach_the_terminal() {
        let mut s = Screen::default();
        s.resize(40, 2);
        s.clear();
        // a process or job name from a remote daemon
        let name = "x\x1b]0;pwned\x07\x1b[2J\u{9b}31m\u{7f}\ty";
        s.text(0, 0, name, Style::PLAIN, 40);
        s.put(0, 1, '\x1b', Style::PLAIN);
        s.repeat(1, 1, '\u{85}', 2, Style::PLAIN);
        let t = flushed(&mut s);
        let row: String = s.back[..40].iter().map(|c| c.ch).collect();
        assert_eq!(row.trim_end(), "x?]0;pwned??[2J?31m??y");
        assert!(s.back[40..43].iter().all(|c| c.ch == '?'));
        // only our own sequences: every ESC starts a CSI we wrote
        assert!(!t.contains('\x07') && !t.contains('\u{9b}') && !t.contains('\u{85}') && !t.contains('\x7f') && !t.contains('\t'), "{t:?}");
        // the ESCs are ours: clear, two cursor moves and three SGR resets
        assert_eq!(t.matches('\x1b').count(), 6, "{t:?}");
    }

    #[test]
    fn wide_characters_take_two_cells() {
        assert_eq!(str_width("ab"), 2);
        assert_eq!(str_width("名前"), 4);
        assert_eq!(str_width("😀x"), 3);
        assert_eq!(str_width("e\u{301}"), 1);
        assert_eq!(str_width("▲■↯€…"), 5);
        let mut s = Screen::default();
        s.resize(8, 2);
        s.clear();
        assert_eq!(s.text(0, 0, "a名😀b", Style::PLAIN, 8), 6);
        let row: Vec<char> = s.back[..8].iter().map(|c| c.ch).collect();
        assert_eq!(row, ['a', '名', WIDE_TAIL, '😀', WIDE_TAIL, 'b', ' ', ' ']);
        // the tails are never sent; the cell after a wide glyph is placed
        let t = flushed(&mut s);
        assert!(!t.contains('\0'), "{t:?}");
        assert!(t.contains("a名\x1b[1;4H😀\x1b[1;6Hb"), "{t:?}");
        // no room for both halves: '…' instead, at maxw and at the edge
        assert_eq!(s.text(0, 1, "ab名", Style::PLAIN, 3), 3);
        assert_eq!(s.back[8 + 2].ch, '…');
        assert_eq!(s.text(6, 1, "x名", Style::PLAIN, 9), 2);
        assert_eq!(s.back[8 + 7].ch, '…');
        assert_eq!(s.clipped, 0);
        // a narrow glyph over either half blanks the other half
        s.put(2, 0, 'z', Style::PLAIN);
        s.put(3, 0, 'y', Style::PLAIN);
        let row: Vec<char> = s.back[..8].iter().map(|c| c.ch).collect();
        assert_eq!(row, ['a', ' ', 'z', 'y', ' ', 'b', ' ', ' ']);
        let t = flushed(&mut s);
        assert!(t.contains("\x1b[1;2H\x1b[0m zy "), "{t:?}");
        assert!(!t.contains('\0'));
    }

    #[test]
    fn a_failed_write_repaints_everything_next_time() {
        struct Fail;
        impl Write for Fail {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("gone"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut s = Screen::default();
        s.resize(10, 2);
        s.clear();
        flushed(&mut s);
        s.text(0, 0, "hello", Style::PLAIN, 10);
        assert!(s.flush(&mut Fail) > 0);
        // the same frame again: not "unchanged" but a full repaint
        let t = flushed(&mut s);
        assert!(t.starts_with("\x1b[0m\x1b[2J") && t.contains("hello"), "{t:?}");
        assert_eq!(flushed(&mut s), "");
    }

    #[test]
    fn autowrap_is_off_on_the_alternate_screen() {
        assert!(SCREEN_ON.contains("\x1b[?7l") && SCREEN_OFF.contains("\x1b[?7h"));
        // the fixed buffers in enter_tty and leave hold every sequence
        assert!(SCREEN_ON.len() + MOUSE_ON.len() + APPEAR_ON.len() <= 96);
        assert!(MOUSE_OFF.len() + APPEAR_OFF.len() + SCREEN_OFF.len() <= 64);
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
        set_low_color(true);
        assert_eq!(to16(0, 0, 0), 0);
        assert_eq!(to16(255, 255, 255), 15);
        assert_eq!(sgr(Style::ink(Ink::rgb(255, 85, 85))), "\x1b[0;91m");
        assert_eq!(sgr(Style { fg: Ink::rgb(0, 170, 0), bg: Ink::rgb(0, 0, 0), bold: false, dim: false }), "\x1b[0;32;40m");
        set_low_color(false);
        set_truecolor(saved);
    }
}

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

/// The basic ANSI colours the TUI uses (the value is the colour's SGR
/// offset, 30 + n; 0 is the terminal's default).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Color {
    #[default]
    Default = 0,
    Yellow = 3,
    Cyan = 6,
}

/// A colour: the terminal default, a basic ANSI colour or 24-bit RGB.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Ink {
    #[default]
    Default,
    Ansi(Color),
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
/// No colours at all on the terminal: only bold and dim.
static NO_COLOR: AtomicBool = AtomicBool::new(false);

/// <https://no-color.org>: `NO_COLOR` set and not empty.
pub fn detect_no_color() -> bool {
    std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty())
}

pub fn set_no_color(on: bool) {
    NO_COLOR.store(on, Ordering::Relaxed);
}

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
        Ok("truecolor" | "24bit") => true,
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

/// Quantized ink in the active terminal colour mode, so `Screen::flush`
/// diffs on emitted ANSI codes rather than unquantized 24-bit RGB values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EmitInk {
    Default,
    /// Standard 16-colour ANSI index (0..7 normal, 8..15 bright).
    Ansi16(u8),
    /// xterm-256 palette index.
    Idx256(u8),
    /// 24-bit RGB.
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct EmitStyle {
    fg: EmitInk,
    bg: EmitInk,
    bold: bool,
    dim: bool,
}

impl EmitStyle {
    const PLAIN: EmitStyle = EmitStyle { fg: EmitInk::Default, bg: EmitInk::Default, bold: false, dim: false };
}

#[inline]
fn quantize_ink(ink: Ink, truecolor: bool, low_color: bool, no_color: bool) -> EmitInk {
    if no_color {
        return EmitInk::Default;
    }
    match ink {
        Ink::Default => EmitInk::Default,
        Ink::Ansi(c) => {
            let n = c as u8;
            if n == 0 { EmitInk::Default } else { EmitInk::Ansi16(n) }
        }
        Ink::Rgb(r, g, b) => {
            if low_color {
                EmitInk::Ansi16(to16(r, g, b))
            } else if truecolor {
                EmitInk::Rgb(r, g, b)
            } else {
                EmitInk::Idx256(to256(r, g, b))
            }
        }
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
    /// left; a combining mark joins the character before it when Unicode has
    /// the two as one (`compose`), other zero-width ones are dropped.
    pub fn text(&mut self, x: usize, y: usize, s: &str, st: Style, maxw: usize) -> usize {
        let mut n = 0;
        for ch in s.chars() {
            if (ch as u32) < 0x7f {
                if n >= maxw {
                    break;
                }
                self.put(x + n, y, ch, st);
                n += 1;
                continue;
            }
            match char_width(ch) {
                0 => {
                    if n > 0 {
                        self.combine(x + n - 1, y, ch);
                    }
                }
                1 => {
                    if n >= maxw {
                        break;
                    }
                    self.put(x + n, y, ch, st);
                    n += 1;
                }
                _ => {
                    if n >= maxw {
                        break;
                    }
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

    /// Join a combining mark to the character whose last cell is (x, y).
    fn combine(&mut self, x: usize, y: usize, mark: char) {
        if x >= self.w || y >= self.h {
            return;
        }
        let mut i = y * self.w + x;
        if self.back[i].ch == WIDE_TAIL && x > 0 {
            i -= 1;
        }
        if let Some(c) = compose(self.back[i].ch, mark) {
            self.back[i].ch = c;
        }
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
    fn emit_ink_sgr(out: &mut Vec<u8>, ink: EmitInk, bg: bool) {
        match ink {
            EmitInk::Default => {}
            EmitInk::Ansi16(idx) => Self::ansi16_sgr(out, idx, bg),
            EmitInk::Idx256(idx) => {
                out.extend_from_slice(if bg { b";48;5;" } else { b";38;5;" });
                Self::push_u8(out, idx);
            }
            EmitInk::Rgb(r, g, b) => {
                out.extend_from_slice(if bg { b";48;2;" } else { b";38;2;" });
                Self::push_u8(out, r);
                out.push(b';');
                Self::push_u8(out, g);
                out.push(b';');
                Self::push_u8(out, b);
            }
        }
    }

    pub fn sgr(out: &mut Vec<u8>, st: Style) {
        let truecolor = TRUECOLOR.load(Ordering::Relaxed);
        let low_color = LOW_COLOR.load(Ordering::Relaxed);
        out.extend_from_slice(b"\x1b[0");
        if st.bold {
            out.extend_from_slice(b";1");
        }
        if st.dim {
            out.extend_from_slice(b";2");
        }
        Self::emit_ink_sgr(out, quantize_ink(st.fg, truecolor, low_color, false), false);
        Self::emit_ink_sgr(out, quantize_ink(st.bg, truecolor, low_color, false), true);
        out.push(b'm');
    }

    /// The SGR sequence from quantized style `cur` to `to`: only what differs.
    fn sgr_diff(out: &mut Vec<u8>, cur: EmitStyle, to: EmitStyle) {
        if to == EmitStyle::PLAIN {
            out.extend_from_slice(b"\x1b[0m");
            return;
        }
        out.push(0x1b);
        let at = out.len();
        // 22 ends bold and dim alike
        let off = (cur.bold && !to.bold) || (cur.dim && !to.dim);
        if off {
            out.extend_from_slice(b";22");
        }
        if to.bold && (off || !cur.bold) {
            out.extend_from_slice(b";1");
        }
        if to.dim && (off || !cur.dim) {
            out.extend_from_slice(b";2");
        }
        for (was, ink, bg) in [(cur.fg, to.fg, false), (cur.bg, to.bg, true)] {
            if was == ink {
                continue;
            }
            if ink == EmitInk::Default {
                out.extend_from_slice(if bg { b";49" } else { b";39" });
            } else {
                Self::emit_ink_sgr(out, ink, bg);
            }
        }
        if out.len() > at {
            // '[' in place of the first ';'
            out[at] = b'[';
            out.push(b'm');
        } else {
            out.pop();
        }
    }

    /// Emit changed cells and swap, as one synchronized update (mode 2026:
    /// a terminal that knows it shows the frame whole). Returns bytes written.
    pub fn flush(&mut self, w: &mut dyn Write) -> usize {
        let mut o = std::mem::take(&mut self.out);
        o.clear();
        let full = self.full;
        o.extend_from_slice(SYNC_ON);
        let empty = o.len();
        if full {
            o.extend_from_slice(b"\x1b[0m\x1b[2J");
        }
        let truecolor = TRUECOLOR.load(Ordering::Relaxed);
        let low_color = LOW_COLOR.load(Ordering::Relaxed);
        let no_color = NO_COLOR.load(Ordering::Relaxed);
        // every frame ends with a reset, so each starts plain
        let mut cur = EmitStyle::PLAIN;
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
                // a blank shows its background only; quantize to the active
                // colour mode before diffing so 256/16-colour gradients never
                // re-emit identical SGR codes on consecutive cells
                let st = if b.ch == ' ' {
                    EmitStyle { bg: quantize_ink(b.st.bg, truecolor, low_color, no_color), ..cur }
                } else {
                    EmitStyle {
                        fg: quantize_ink(b.st.fg, truecolor, low_color, no_color),
                        bg: quantize_ink(b.st.bg, truecolor, low_color, no_color),
                        bold: b.st.bold,
                        dim: b.st.dim,
                    }
                };
                if cur != st {
                    Self::sgr_diff(&mut o, cur, st);
                    cur = st;
                }
                if b.ch == ' ' && WIN_FILL && st.bg != EmitInk::Default {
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
        let (n, ok) = if o.len() == empty {
            (0, true)
        } else {
            if cur != EmitStyle::PLAIN {
                o.extend_from_slice(b"\x1b[0m");
            }
            o.extend_from_slice(SYNC_OFF);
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

/// What each combining mark makes of the letters before it, as pairs of
/// letter and composed letter: the marks of Latin names.
const COMPOSED: [(char, &str); 13] = [
    ('\u{300}', "AÀEÈIÌOÒUÙNǸWẀYỲaàeèiìoòuùnǹwẁyỳÂẦâầÊỀêềÔỒôồĂẰăằƠỜơờƯỪưừÜǛüǜ"),
    ('\u{301}', "AÁEÉIÍOÓUÚYÝCĆLĹNŃRŔSŚZŹGǴKḰMḾPṔWẂaáeéiíoóuúyýcćlĺnńrŕsśzźgǵkḱmḿpṕwẃÂẤâấÊẾêếÔỐôốĂẮăắƠỚơớƯỨưứÜǗüǘ"),
    ('\u{302}', "AÂEÊIÎOÔUÛCĈGĜHĤJĴSŜWŴYŶZẐaâeêiîoôuûcĉgĝhĥjĵsŝwŵyŷzẑẠẬạậẸỆẹệỌỘọộ"),
    ('\u{303}', "AÃNÑOÕIĨUŨEẼYỸVṼaãnñoõiĩuũeẽyỹvṽÂẪâẫÊỄêễÔỖôỗĂẴăẵƠỠơỡƯỮưữ"),
    ('\u{304}', "AĀEĒIĪOŌUŪYȲGḠaāeēiīoōuūyȳgḡÜǕüǖ"),
    ('\u{306}', "AĂEĔGĞIĬOŎUŬaăeĕgğiĭoŏuŭẠẶạặИЙийУЎуў"),
    ('\u{307}', "CĊEĖGĠIİZŻAȦBḂDḊFḞHḢMṀNṄOȮPṖRṘSṠTṪWẆXẊYẎcċeėgġzżaȧbḃdḋfḟhḣmṁnṅoȯpṗrṙsṡtṫwẇxẋyẏ"),
    ('\u{308}', "AÄEËIÏOÖUÜYŸHḦWẄXẌaäeëiïoöuüyÿhḧwẅxẍtẗЕЁеёІЇії"),
    ('\u{309}', "AẢEẺIỈOỎUỦYỶaảeẻiỉoỏuủyỷÂẨâẩÊỂêểÔỔôổĂẲăẳƠỞơởƯỬưử"),
    ('\u{30a}', "AÅUŮaåuůwẘyẙ"),
    ('\u{30b}', "OŐUŰoőuű"),
    ('\u{30c}', "CČDĎEĚNŇRŘSŠTŤZŽAǍIǏOǑUǓGǦKǨLĽHȞcčdďeěnňrřsštťzžaǎiǐoǒuǔgǧjǰkǩlľhȟÜǙüǚ"),
    ('\u{323}', "AẠEẸIỊOỌUỤYỴBḄDḌHḤKḲLḶMṂNṆRṚSṢTṬVṾWẈZẒaạeẹiịoọuụyỵbḅdḍhḥkḳlḷmṃnṇrṛsṣtṭvṿwẉzẓƠỢơợƯỰưự"),
];
/// Marks below the letter, and the horn.
const COMPOSED_LOW: [(char, &str); 4] =
    [('\u{31b}', "OƠUƯoơuư"), ('\u{326}', "SȘTȚsștț"), ('\u{327}', "CÇSŞTŢGĢKĶLĻNŅRŖEȨDḐHḨcçsştţgģkķlļnņrŗeȩdḑhḩ"), ('\u{328}', "AĄEĘIĮUŲOǪaąeęiįuųoǫ")];

/// The one character for `base` followed by the combining `mark`: Latin and
/// Cyrillic letters, Japanese voiced kana and Korean syllables. macOS stores
/// file names decomposed, so program names arrive in this form.
fn compose(base: char, mark: char) -> Option<char> {
    let (b, m) = (base as u32, mark as u32);
    match m {
        // kana: the voiced form follows the plain one
        0x3099 => match b {
            0x3046 => Some('\u{3094}'),
            0x30a6 => Some('\u{30f4}'),
            _ => {
                let k = b.checked_sub(if b >= 0x30a0 { 0x30a0 } else { 0x3040 })?;
                let voiced = (0x0b..=0x21).contains(&k) && k % 2 == 1 || [0x24, 0x26, 0x28].contains(&k) || (0x2f..=0x3b).contains(&k) && k % 3 == 2;
                char::from_u32(b + 1).filter(|_| voiced)
            }
        },
        0x309a => {
            let k = b.checked_sub(if b >= 0x30a0 { 0x30a0 } else { 0x3040 })?;
            char::from_u32(b + 2).filter(|_| (0x2f..=0x3b).contains(&k) && k % 3 == 2)
        }
        // Hangul: a leading consonant and a vowel, then a final consonant
        0x1161..=0x1175 if (0x1100..=0x1112).contains(&b) => char::from_u32(0xac00 + ((b - 0x1100) * 21 + (m - 0x1161)) * 28),
        0x11a8..=0x11c2 if (0xac00..=0xd7a3).contains(&b) && (b - 0xac00).is_multiple_of(28) => char::from_u32(b + (m - 0x11a7)),
        _ => {
            let (_, pairs) = COMPOSED.iter().chain(&COMPOSED_LOW).find(|(c, _)| *c == mark)?;
            let mut it = pairs.chars();
            while let (Some(from), Some(to)) = (it.next(), it.next()) {
                if from == base {
                    return Some(to);
                }
            }
            None
        }
    }
}

pub use crate::textfmt::{char_width, str_width};

/// Painted blanks as no-break spaces (see `flush`).
const WIN_FILL: bool = crate::sys::IS_WINDOWS;

/// Characters every terminal draws one column wide: ASCII, Latin-1, box
/// drawing, block elements and braille (the graphs). Others are placed
/// one by one.
fn narrow_everywhere(c: char) -> bool {
    matches!(c as u32, 0x20..=0x7e | 0xa0..=0x24f | 0x2500..=0x259f | 0x2800..=0x28ff)
}

mod mode;
pub use mode::*;

#[cfg(test)]
impl Screen {
    pub(crate) fn row_text(&self, y: usize) -> String {
        self.back[y * self.w..(y + 1) * self.w].iter().map(|c| c.ch).collect()
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        (0..self.h).map(|y| self.row_text(y)).collect()
    }

    pub(crate) fn frame_text(&self) -> String {
        self.lines().join("\n")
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
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{MOUSE_ON}{PASTE_ON}{APPEAR_ON}"));
        tm.leave();
        let off = read_pipe(fds[0]);
        assert_eq!(off, format!("{MOUSE_OFF}{APPEAR_OFF}{PASTE_OFF}{SCREEN_OFF}"));
        for m in ["\x1b[?1000l", "\x1b[?1002l", "\x1b[?1003l", "\x1b[?1006l"] {
            assert!(off.contains(m));
        }
        // a second leave (signal path, then the normal exit) writes nothing
        tm.leave();
        tm.enter_tty(true); // SIGCONT: the same sequences again
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{MOUSE_ON}{PASTE_ON}{APPEAR_ON}"));
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{MOUSE_OFF}{APPEAR_OFF}{PASTE_OFF}{SCREEN_OFF}"));
        // not a terminal, or --no-mouse: never enabled, so not disabled either
        tm.enter_tty(false);
        tm.leave();
        assert_eq!(read_pipe(fds[0]), format!("{SCREEN_ON}{SCREEN_OFF}"));
        let tm = Term { fd_in: -1, fd_out: fds[1], mouse: false, ..Term::default() };
        tm.enter_tty(true);
        assert!(!tm.mouse_active.load(Ordering::SeqCst));
        tm.leave();
        let no_mouse = read_pipe(fds[0]);
        assert_eq!(no_mouse, format!("{SCREEN_ON}{PASTE_ON}{APPEAR_ON}{APPEAR_OFF}{PASTE_OFF}{SCREEN_OFF}"));
        assert!(!no_mouse.contains("1003"));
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
        // a process name from a remote daemon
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
        // the ESCs are ours: the update's start and end, the clear (two) and
        // two cursor moves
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
        assert!(t.contains("\x1b[1;2H zy "), "{t:?}");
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
        assert!(t.starts_with("\x1b[?2026h\x1b[0m\x1b[2J") && t.contains("hello"), "{t:?}");
        assert_eq!(flushed(&mut s), "");
    }

    #[test]
    fn autowrap_is_off_on_the_alternate_screen() {
        assert!(SCREEN_ON.contains("\x1b[?7l") && SCREEN_OFF.contains("\x1b[?7h"));
        // the fixed buffers in enter_tty and leave hold every sequence
        assert!(SCREEN_ON.len() + MOUSE_ON.len() + PASTE_ON.len() + APPEAR_ON.len() <= MODES_MAX);
        assert!(MOUSE_OFF.len() + APPEAR_OFF.len() + PASTE_OFF.len() + SCREEN_OFF.len() <= MODES_MAX);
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
        s.put(9, 1, '\u{2588}', Style::fg(Color::Yellow));
        let third = s.flush(&mut sink);
        assert!(third > 0 && third < 45);
    }

    /// What a terminal shows after `t`: each cell's character and style,
    /// from the sequences `flush` writes (RGB inks, cursor moves).
    fn replay(t: &str, cells: &mut [(char, Style)], w: usize) {
        let mut st = Style::PLAIN;
        let mut at = 0;
        let mut it = t.chars().peekable();
        while let Some(c) = it.next() {
            if c != '\x1b' {
                cells[at] = (c, st);
                at += 1;
                continue;
            }
            assert_eq!(it.next(), Some('['));
            let mut arg = String::new();
            let end = loop {
                let c = it.next().unwrap();
                if c.is_ascii_alphabetic() {
                    break c;
                }
                arg.push(c);
            };
            match end {
                'H' => {
                    let (y, x) = arg.split_once(';').unwrap();
                    at = (y.parse::<usize>().unwrap() - 1) * w + x.parse::<usize>().unwrap() - 1;
                }
                'J' => cells.fill((' ', Style::PLAIN)),
                'm' => {
                    let v: Vec<u8> = arg.split(';').map(|p| p.parse().unwrap()).collect();
                    let mut i = 0;
                    while i < v.len() {
                        match v[i] {
                            0 => st = Style::PLAIN,
                            1 => st.bold = true,
                            2 => st.dim = true,
                            22 => (st.bold, st.dim) = (false, false),
                            39 => st.fg = Ink::Default,
                            49 => st.bg = Ink::Default,
                            k @ (38 | 48) => {
                                assert_eq!(v[i + 1], 2);
                                let ink = Ink::rgb(v[i + 2], v[i + 3], v[i + 4]);
                                if k == 38 {
                                    st.fg = ink
                                } else {
                                    st.bg = ink
                                }
                                i += 4;
                            }
                            k => panic!("SGR {k}"),
                        }
                        i += 1;
                    }
                }
                _ => assert!(arg.starts_with("?2026"), "{arg}{end}"),
            }
        }
    }

    /// TUI-3's regression: only what changes between styles is sent, and
    /// the terminal still shows every cell as drawn.
    #[test]
    fn style_changes_send_only_what_differs_and_show_the_same_cells() {
        let _g = COLOUR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = TRUECOLOR.load(Ordering::Relaxed);
        set_truecolor(true);
        let inks = [Ink::Default, Ink::rgb(1, 2, 3), Ink::rgb(200, 100, 50)];
        let mut styles = Vec::new();
        for fg in inks {
            for bg in inks {
                for (bold, dim) in [(false, false), (true, false), (false, true), (true, true)] {
                    styles.push(Style { fg, bg, bold, dim });
                }
            }
        }
        // every style after every other one
        let n = styles.len();
        let mut s = Screen::default();
        s.resize(n * 2, n);
        s.clear();
        for (y, &a) in styles.iter().enumerate() {
            for (i, &b) in styles.iter().enumerate() {
                s.put(i * 2, y, 'a', a);
                s.put(i * 2 + 1, y, if i % 5 == 0 { ' ' } else { 'b' }, b);
            }
        }
        let mut shown = vec![('x', Style::PLAIN); n * 2 * n];
        replay(&flushed(&mut s), &mut shown, n * 2);
        let same = |s: &Screen, shown: &[(char, Style)]| {
            for (c, got) in s.back.iter().zip(shown) {
                // a blank shows its background only (and is a no-break
                // space where WIN_FILL says so)
                let ch = if got.0 == '\u{a0}' { ' ' } else { got.0 };
                assert!(c.ch == ch && c.st.bg == got.1.bg && (c.ch == ' ' || c.st == got.1), "{c:?} shown as {got:?}");
            }
        };
        same(&s, &shown);
        // a few cells changed: the next frame starts from a plain style
        for i in 0..n {
            s.put(i, i, 'c', styles[n - 1 - i]);
        }
        replay(&flushed(&mut s), &mut shown, n * 2);
        same(&s, &shown);
        // one colour changes: its sequence only, no reset
        let mut s = Screen::default();
        s.resize(3, 1);
        s.clear();
        flushed(&mut s);
        let st = Style { fg: Ink::rgb(1, 2, 3), bg: Ink::rgb(4, 5, 6), bold: true, dim: false };
        s.put(0, 0, 'a', st);
        s.put(1, 0, 'b', Style { fg: Ink::rgb(7, 8, 9), ..st });
        s.put(2, 0, 'c', Style { bold: false, fg: Ink::rgb(7, 8, 9), ..st });
        let t = flushed(&mut s);
        assert_eq!(t, "\x1b[?2026h\x1b[1;1H\x1b[1;38;2;1;2;3;48;2;4;5;6ma\x1b[38;2;7;8;9mb\x1b[22mc\x1b[0m\x1b[?2026l");
        assert_eq!(flushed(&mut s), "", "nothing changed: not even the update marks");
        // NO_COLOR: bold and dim only
        set_no_color(true);
        s.invalidate();
        let t = flushed(&mut s);
        set_no_color(false);
        set_truecolor(saved);
        assert_eq!(t, "\x1b[?2026h\x1b[0m\x1b[2J\x1b[1;1H\x1b[1mab\x1b[0mc\x1b[?2026l");
    }

    #[test]
    fn combining_marks_join_their_letter() {
        let mut s = Screen::default();
        s.resize(20, 1);
        for (text, want) in [
            ("Cafe\u{301} Mu\u{308}ller", "Café Müller"),
            ("a\u{302}\u{301}n\u{303}C\u{327}", "ấñÇ"),
            // no single character for it: the letter alone, as before
            ("x\u{301}\u{200d}y", "xy"),
            ("\u{301}z", "z"),
        ] {
            s.clear();
            let n = s.text(0, 0, text, Style::PLAIN, 20);
            let row: String = s.back.iter().map(|c| c.ch).collect();
            assert_eq!(row.trim_end(), want);
            assert_eq!(n, want.chars().count());
        }
        // kana and Hangul take two cells
        for (text, want) in [("\u{304b}\u{3099}\u{30cf}\u{309a}\u{30c4}\u{3099}", "がパヅ"), ("\u{1112}\u{1161}\u{11ab}\u{1100}\u{1173}\u{11af}", "한글")]
        {
            s.clear();
            assert_eq!(s.text(0, 0, text, Style::PLAIN, 20), want.chars().count() * 2);
            assert_eq!(str_width(text), want.chars().count() * 2);
            let row: String = s.back.iter().map(|c| c.ch).filter(|&c| c != WIDE_TAIL).collect();
            assert_eq!(row.trim_end(), want);
        }
        assert_eq!(compose('\u{30c3}', '\u{3099}'), None, "small tsu has no voiced form");
        // TUI-096: trailing combining marks still compose when maxw equals exact display width
        for (text, maxw, want) in [("Cafe\u{301}", 4, "Café"), ("\u{304b}\u{3099}", 2, "が"), ("\u{1112}\u{1161}\u{11ab}", 2, "한")] {
            s.clear();
            assert_eq!(s.text(0, 0, text, Style::PLAIN, maxw), maxw);
            let row: String = s.back.iter().map(|c| c.ch).filter(|&c| c != WIDE_TAIL).collect();
            assert_eq!(row.trim_end(), want, "{text:?} at maxw={maxw}");
        }
        for (_, pairs) in COMPOSED.iter().chain(&COMPOSED_LOW) {
            assert_eq!(pairs.chars().count() % 2, 0, "{pairs}");
            assert!(pairs.chars().all(|c| char_width(c) == 1), "{pairs}");
        }
    }

    /// Tests that set the process-wide colour mode.
    static COLOUR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn colour_256_mapping_and_sgr() {
        let _g = COLOUR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        assert_eq!(sgr(Style { fg: Ink::rgb(1, 2, 3), bg: Ink::Ansi(Color::Cyan), bold: true, dim: false }), "\x1b[0;1;38;2;1;2;3;46m");
        let longest = sgr(Style { fg: Ink::rgb(255, 255, 255), bg: Ink::rgb(255, 255, 255), bold: true, dim: true });
        assert!(longest.len() <= Screen::MAX_SGR);
        set_truecolor(false);
        assert_eq!(sgr(Style::ink(Ink::rgb(255, 0, 0))), "\x1b[0;38;5;196m");
        assert_eq!(sgr(Style::fg(Color::Yellow)), "\x1b[0;33m");
        set_low_color(true);
        assert_eq!(to16(0, 0, 0), 0);
        assert_eq!(to16(255, 255, 255), 15);
        assert_eq!(sgr(Style::ink(Ink::rgb(255, 85, 85))), "\x1b[0;91m");
        assert_eq!(sgr(Style { fg: Ink::rgb(0, 170, 0), bg: Ink::rgb(0, 0, 0), bold: false, dim: false }), "\x1b[0;32;40m");
        set_low_color(false);
        set_truecolor(saved);
    }

    #[test]
    fn flush_deduplicates_quantized_sgr_in_256_and_16_color_modes() {
        let _g = COLOUR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_tc = TRUECOLOR.load(Ordering::Relaxed);
        let saved_lc = LOW_COLOR.load(Ordering::Relaxed);
        let saved_nc = NO_COLOR.load(Ordering::Relaxed);
        set_no_color(false);

        // 256-color mode: distinct RGBs mapping to the same 256 index emit SGR once.
        assert_eq!(to256(250, 0, 0), 196);
        assert_eq!(to256(255, 0, 0), 196);
        assert_eq!(to256(0, 250, 0), 46);
        set_truecolor(false);
        set_low_color(false);
        let mut s = Screen::default();
        s.resize(5, 1);
        s.clear();
        flushed(&mut s);
        s.put(0, 0, 'a', Style { fg: Ink::rgb(250, 0, 0), bg: Ink::rgb(250, 0, 0), bold: false, dim: false });
        s.put(1, 0, 'b', Style { fg: Ink::rgb(255, 0, 0), bg: Ink::rgb(255, 0, 0), bold: false, dim: false });
        s.put(2, 0, ' ', Style { fg: Ink::rgb(0, 250, 0), bg: Ink::rgb(252, 0, 0), bold: true, dim: false });
        s.put(3, 0, 'c', Style { fg: Ink::rgb(0, 250, 0), bg: Ink::rgb(255, 0, 0), bold: false, dim: false });
        s.put(4, 0, 'd', Style { fg: Ink::Ansi(Color::Default), bg: Ink::Default, bold: false, dim: false });
        let out256 = flushed(&mut s);
        assert_eq!(out256.matches("38;5;196").count(), 1, "256-color fg emitted once: {out256:?}");
        assert_eq!(out256.matches("48;5;196").count(), 1, "256-color bg emitted once across cells & blank: {out256:?}");
        assert_eq!(out256.matches("38;5;46").count(), 1, "new 256-color fg emitted once: {out256:?}");
        assert!(out256.contains("\x1b[0md"), "Color::Default resets cleanly: {out256:?}");

        // 16-color mode: distinct RGBs and matching Ink::Ansi quantize to the same ANSI-16 SGR.
        assert_eq!(to16(170, 170, 0), 3);
        assert_eq!(to16(165, 165, 5), 3);
        set_low_color(true);
        s.clear();
        s.invalidate();
        s.put(0, 0, 'a', Style::ink(Ink::rgb(170, 170, 0)));
        s.put(1, 0, 'b', Style::ink(Ink::rgb(165, 165, 5)));
        s.put(2, 0, 'c', Style::fg(Color::Yellow));
        s.put(3, 0, 'd', Style::ink(Ink::rgb(255, 85, 85)));
        s.put(4, 0, 'e', Style::ink(Ink::rgb(250, 80, 80)));
        let out16 = flushed(&mut s);
        assert_eq!(out16.matches("\x1b[33m").count(), 1, "16-color yellow deduplicated across RGB and Ansi: {out16:?}");
        assert_eq!(out16.matches("\x1b[91m").count(), 1, "16-color bright red deduplicated: {out16:?}");
        assert!(out16.contains("\x1b[33mabc\x1b[91mde"), "{out16:?}");

        // Truecolor mode: distinct RGBs stay distinct (exact byte parity).
        set_low_color(false);
        set_truecolor(true);
        s.clear();
        s.invalidate();
        s.put(0, 0, 'a', Style::ink(Ink::rgb(250, 0, 0)));
        s.put(1, 0, 'b', Style::ink(Ink::rgb(255, 0, 0)));
        let out_tc = flushed(&mut s);
        assert!(out_tc.contains("\x1b[38;2;250;0;0ma\x1b[38;2;255;0;0mb"), "{out_tc:?}");

        set_no_color(saved_nc);
        set_low_color(saved_lc);
        set_truecolor(saved_tc);
    }
}

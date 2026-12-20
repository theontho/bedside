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
    /// left; a combining mark joins the character before it when Unicode has
    /// the two as one (`compose`), other zero-width ones are dropped.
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
                0 => {
                    if n > 0 {
                        self.combine(x + n - 1, y, ch);
                    }
                }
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

    /// The SGR sequence from style `cur` to `to`: only what differs.
    fn sgr_diff(out: &mut Vec<u8>, cur: Style, to: Style, truecolor: bool, low_color: bool) {
        if to == Style::PLAIN {
            out.extend_from_slice(b"\x1b[0m");
            return;
        }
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
            if ink.is_default() {
                out.extend_from_slice(if bg { b";49" } else { b";39" });
            } else {
                Self::ink_sgr(out, ink, bg, truecolor, low_color);
            }
        }
        if out.len() > at {
            // "\x1b[" in place of the first ';'
            out[at] = b'[';
            out.insert(at, 0x1b);
            out.push(b'm');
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
        let mut cur = Style::PLAIN;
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
                let mut st = b.st;
                if no_color {
                    (st.fg, st.bg) = (Ink::Default, Ink::Default);
                }
                // a blank shows its background only
                if b.ch == ' ' {
                    st = Style { bg: st.bg, ..cur };
                }
                if cur != st {
                    Self::sgr_diff(&mut o, cur, st, truecolor, low_color);
                    cur = st;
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
        let (n, ok) = if o.len() == empty {
            (0, true)
        } else {
            if cur != Style::PLAIN {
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

// ---------------------------------------------------------------- terminal mode

/// Mouse reporting: button presses and releases (1000), motion while a
/// button is held (1002, touch drags), any-event motion (1003, graph hover),
/// SGR coordinates (1006: no 223-column limit, releases say which button).
/// Wheel and swipe arrive as buttons 64/65.
pub const MOUSE_ON: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h";
pub const MOUSE_OFF: &str = "\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
/// Alternate screen, cursor hidden, autowrap off: a glyph in the last
/// column (a wide one, or one the terminal draws wider than we think)
/// must not wrap and scroll the whole screen.
const SCREEN_ON: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l";
const SCREEN_OFF: &str = "\x1b[?2026l\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l";
/// Bracketed paste (mode 2004): pasted text arrives between `ESC[200~` and
/// `ESC[201~`, so it is never taken for key presses.
pub const PASTE_ON: &str = "\x1b[?2004h";
pub const PASTE_OFF: &str = "\x1b[?2004l";
/// Synchronized output around each frame.
const SYNC_ON: &[u8] = b"\x1b[?2026h";
const SYNC_OFF: &[u8] = b"\x1b[?2026l";
/// Colour-scheme reports on (mode 2031: the terminal says when it turns
/// light or dark) and queries for the scheme now (DSR 996) and the
/// background colour (OSC 11), so `preset = "auto"` can follow the terminal.
pub const APPEAR_ON: &str = "\x1b[?2031h\x1b[?996n\x1b]11;?\x1b\\";
const APPEAR_OFF: &str = "\x1b[?2031l";
/// Ask again for the colour scheme and background (for terminals that do
/// not report a change by themselves).
pub const BG_QUERY: &str = "\x1b[?996n\x1b]11;?\x1b\\";

/// The largest screen drawn: a terminal can report up to 65535 by 65535, and
/// the cells are allocated. What lies beyond stays blank.
pub const MAX_COLS: usize = 900;
pub const MAX_ROWS: usize = 1000;

/// Room for the mode sequences enter_tty or leave writes at once.
const MODES_MAX: usize = 128;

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
    /// colour-scheme reports and bracketed paste are on (leave turns them off)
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
            // no flow control: a stray ^S must not freeze the screen
            tio.c_iflag &= !libc::IXON;
            tio.c_cc[libc::VMIN] = 1;
            tio.c_cc[libc::VTIME] = 0;
            // SAFETY: tio is a valid termios derived from the saved one.
            unsafe { libc::tcsetattr(self.fd_in, libc::TCSAFLUSH, &tio) };
        }
        let mut b = [0u8; MODES_MAX];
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
            b[n..n + PASTE_ON.len()].copy_from_slice(PASTE_ON.as_bytes());
            n += PASTE_ON.len();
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
        let mut b = [0u8; MODES_MAX];
        let mut n = 0;
        if self.mouse_active.swap(false, Ordering::SeqCst) {
            b[..MOUSE_OFF.len()].copy_from_slice(MOUSE_OFF.as_bytes());
            n = MOUSE_OFF.len();
        }
        if self.appear_active.swap(false, Ordering::SeqCst) {
            b[n..n + APPEAR_OFF.len()].copy_from_slice(APPEAR_OFF.as_bytes());
            n += APPEAR_OFF.len();
            b[n..n + PASTE_OFF.len()].copy_from_slice(PASTE_OFF.as_bytes());
            n += PASTE_OFF.len();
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

    /// (columns, rows) of the terminal on stdout, 80x24 if unknown, at most
    /// `MAX_COLS` by `MAX_ROWS`.
    pub fn size(&self) -> (usize, usize) {
        let (w, h) = Self::tty_size();
        (w.min(MAX_COLS), h.min(MAX_ROWS))
    }

    fn tty_size() -> (usize, usize) {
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
    set_handler_flags(sig, h, 0);
}

#[cfg(unix)]
fn set_handler_flags(sig: libc::c_int, h: libc::sighandler_t, flags: libc::c_int) {
    // SAFETY: a zeroed sigaction with a plain handler (or SIG_DFL) is valid.
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = h;
        act.sa_flags = flags;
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

/// A stack for the crash handlers: a stack overflow leaves no room on the
/// normal one. Rust's runtime gives the main thread one, kept when it is there.
#[cfg(unix)]
fn crash_stack() {
    const SIZE: usize = 64 * 1024;
    // SAFETY: sigaltstack reads and writes the local structs only; the new
    // stack is leaked, so it outlives every signal.
    unsafe {
        let mut old: libc::stack_t = std::mem::zeroed();
        if libc::sigaltstack(std::ptr::null(), &mut old) == 0 && old.ss_flags & libc::SS_DISABLE == 0 {
            return;
        }
        let mut st: libc::stack_t = std::mem::zeroed();
        st.ss_sp = Box::leak(vec![0u8; SIZE].into_boxed_slice()).as_mut_ptr().cast();
        st.ss_size = SIZE;
        libc::sigaltstack(&st, std::ptr::null_mut());
    }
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
    crash_stack();
    let c = on_crash as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for sg in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT] {
        set_handler_flags(sg, c, libc::SA_ONSTACK);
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
}

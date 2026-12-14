//! Braille graphs and gradient meters for the TUI. A braille cell holds 2×4
//! dots, so a graph of w×h cells shows 2w samples at 4h levels. Graphs fill
//! the area under the curve (up) or above it (down, for mirrored graphs) and
//! colour each cell from a three-stop gradient, either by its height in the
//! graph or by the value in its column.
use super::Src;
use super::term::{Ink, Screen, Style};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    Up,
    Down,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorBy {
    Height,
    Value,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Symbol {
    #[default]
    Braille,
    Block,
    Tty,
}

impl Symbol {
    pub fn as_str(self) -> &'static str {
        match self {
            Symbol::Braille => "braille",
            Symbol::Block => "block",
            Symbol::Tty => "tty",
        }
    }
    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "braille" | "default" => Some(Symbol::Braille),
            "block" => Some(Symbol::Block),
            "tty" | "ascii" => Some(Symbol::Tty),
            _ => None,
        }
    }
    pub fn next(self) -> Self {
        match self {
            Symbol::Braille => Symbol::Block,
            Symbol::Block => Symbol::Tty,
            Symbol::Tty => Symbol::Braille,
        }
    }
    pub fn cols(self) -> usize {
        match self {
            Symbol::Braille => 2,
            Symbol::Block | Symbol::Tty => 1,
        }
    }
}

/// A three-stop colour gradient (start → mid → end), as in btop themes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Grad {
    pub s: Ink,
    pub m: Ink,
    pub e: Ink,
}

impl Grad {
    /// Colour at frac (0..1), quantized to 1/200 steps so neighbouring cells
    /// usually share a style and the diffed output stays small.
    pub fn at(&self, frac: f64) -> Ink {
        let f = (frac.clamp(0.0, 1.0) * 200.0).round() / 200.0;
        let (a, b, k) = if f < 0.5 { (self.s, self.m, f * 2.0) } else { (self.m, self.e, (f - 0.5) * 2.0) };
        let (ar, ag, ab) = a.rgb8();
        let (br, bg, bb) = b.rgb8();
        Ink::rgb(mix(ar, br, k), mix(ag, bg, k), mix(ab, bb, k))
    }
}

fn mix(a: u8, b: u8, k: f64) -> u8 {
    let v = a as f64 + (b as f64 - a as f64) * k;
    v.clamp(0.0, 255.0).round() as u8
}

/// btop's default cpu gradient: green → yellow → red.
pub const DEFAULT_GRAD: Grad = Grad { s: Ink::rgb(0x77, 0xca, 0x9b), m: Ink::rgb(0xcb, 0xc0, 0x6c), e: Ink::rgb(0xdc, 0x4c, 0x4c) };

#[cfg(test)]
pub fn gradient(frac: f64) -> Ink {
    DEFAULT_GRAD.at(frac)
}

/// Background of graph areas (opt-in): a dim grey.
pub const BG: Ink = Ink::rgb(0x24, 0x26, 0x2b);
/// Unfilled meter cells (btop's default meter_bg).
pub const METER_BG: Ink = Ink::rgb(0x40, 0x40, 0x40);

const UP_LEFT: [u8; 4] = [6, 2, 1, 0]; // dot bits from the bottom up
const UP_RIGHT: [u8; 4] = [7, 5, 4, 3];

const fn build_braille(up: bool) -> [[char; 5]; 5] {
    let mut t = [['\u{2800}'; 5]; 5];
    let mut l = 0usize;
    while l < 5 {
        let mut r = 0usize;
        while r < 5 {
            let mut bits: u32 = 0;
            let mut k = 0;
            while k < l {
                bits |= 1 << if up { UP_LEFT[k] } else { UP_LEFT[3 - k] };
                k += 1;
            }
            let mut k = 0;
            while k < r {
                bits |= 1 << if up { UP_RIGHT[k] } else { UP_RIGHT[3 - k] };
                k += 1;
            }
            t[l][r] = char::from_u32(0x2800 + bits).unwrap();
            r += 1;
        }
        l += 1;
    }
    t
}

static BRAILLE_UP: [[char; 5]; 5] = build_braille(true);
static BRAILLE_DOWN: [[char; 5]; 5] = build_braille(false);

/// Braille cell with the bottom `l` dots of the left column and `r` of the
/// right one filled (Up), or the top ones (Down). l, r in 0..4.
#[inline]
pub fn cell(l: u8, r: u8, dir: Dir) -> char {
    let (l, r) = (l.min(4) as usize, r.min(4) as usize);
    if dir == Dir::Up { BRAILLE_UP[l][r] } else { BRAILLE_DOWN[l][r] }
}

/// x > 0 (false for NaN).
pub fn positive(x: f64) -> bool {
    x > 0.0
}

/// Dots (0 .. 4h) for value v on a scale of `top`; any positive value shows.
pub fn level(v: Option<f32>, top: f64, h: usize) -> usize {
    let Some(x) = v else { return 0 };
    if !positive(top) || !positive(x as f64) {
        return 0;
    }
    let dots = (h * 4) as f64;
    let lv = ((x as f64 / top).clamp(0.0, 1.0) * dots).round() as usize;
    lv.max(1)
}

#[derive(Clone, Copy)]
pub struct Opts {
    pub top: f64,
    pub dir: Dir,
    /// Height: each row takes the gradient at its height (btop's main
    /// graphs); Value: each column takes it at its value (mini graphs).
    pub color: ColorBy,
    pub grad: Grad,
    /// Fill empty cells with the dim background.
    pub background: bool,
    /// Draw empty columns of a one-row graph as a dim baseline (⣀).
    pub baseline: Option<Ink>,
    /// Glyph style: 2×4 braille (default), 8-level block, or pure-ASCII tty.
    pub symbol: Symbol,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { top: 100.0, dir: Dir::Up, color: ColorBy::Height, grad: DEFAULT_GRAD, background: false, baseline: None, symbol: Symbol::Braille }
    }
}

const BLOCK_UP: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
const BLOCK_DN: [char; 5] = [' ', '▔', '▀', '▀', '█'];
const TTY_UP: [char; 5] = [' ', '.', ':', '=', '#'];
const TTY_DN: [char; 5] = [' ', '\'', ':', '=', '#'];

fn level_n(v: Option<f32>, top: f64, levels: usize) -> usize {
    let Some(x) = v else { return 0 };
    if !positive(top) || !positive(x as f64) {
        return 0;
    }
    let lv = ((x as f64 / top).clamp(0.0, 1.0) * levels as f64).round() as usize;
    lv.max(1)
}

/// Draw the last `w * symbol.cols()` samples of `src` (i = 0 oldest) into the
/// w×h cells at (x, y).
pub fn draw(s: &mut Screen, x: usize, y: usize, w: usize, h: usize, src: &dyn Src, o: Opts) {
    if w == 0 || h == 0 {
        return;
    }
    let empty_bg = if o.background { BG } else { Ink::Default };
    let empty_st = Style { bg: empty_bg, ..Style::PLAIN };
    let base_row_idx = if o.dir == Dir::Up { h - 1 } else { 0 };
    // Precompute row colours once when colouring by height (avoids h*w gradient calls).
    let mut row_fg = [Ink::Default; 64];
    if o.color == ColorBy::Height {
        for r in 0..h.min(row_fg.len()) {
            let frac = (if o.dir == Dir::Up { h - r } else { r + 1 }) as f64 / h as f64;
            row_fg[r] = o.grad.at(frac);
        }
    }
    if o.symbol != Symbol::Braille {
        let per_row = if o.symbol == Symbol::Block && o.dir == Dir::Up { 8 } else { 4 };
        let base_ch = match (o.symbol, o.dir) {
            (Symbol::Block, Dir::Up) => '▁',
            (Symbol::Block, Dir::Down) => '▔',
            (Symbol::Tty, Dir::Up) => '.',
            (Symbol::Tty, Dir::Down) => '\'',
            _ => ' ',
        };
        for cx in 0..w {
            let v = src.at(w, cx);
            let lv = level_n(v, o.top, h * per_row);
            let val_fg =
                if o.color == ColorBy::Value && lv > 0 { o.grad.at(if o.top > 0.0 { v.unwrap_or(0.0) as f64 / o.top } else { 0.0 }) } else { Ink::Default };
            for r in 0..h {
                let base = if o.dir == Dir::Up { (h - 1 - r) * per_row } else { r * per_row };
                let f = lv.saturating_sub(base).min(per_row);
                if f == 0 {
                    if let Some(bl) = o.baseline
                        && r == base_row_idx
                    {
                        s.put(x + cx, y + r, base_ch, Style::ink(bl));
                        continue;
                    }
                    s.put(x + cx, y + r, ' ', empty_st);
                    continue;
                }
                let ch = match (o.symbol, o.dir) {
                    (Symbol::Block, Dir::Up) => BLOCK_UP[f],
                    (Symbol::Block, Dir::Down) => BLOCK_DN[f],
                    (Symbol::Tty, Dir::Up) => TTY_UP[f],
                    (Symbol::Tty, Dir::Down) => TTY_DN[f],
                    _ => ' ',
                };
                let fg = if o.color == ColorBy::Height {
                    if r < row_fg.len() { row_fg[r] } else { o.grad.at((if o.dir == Dir::Up { h - r } else { r + 1 }) as f64 / h as f64) }
                } else {
                    val_fg
                };
                s.put(x + cx, y + r, ch, Style { fg, bg: empty_bg, ..Style::PLAIN });
            }
        }
        return;
    }
    let n = 2 * w;
    let base_ch = cell(1, 1, o.dir);
    for cx in 0..w {
        let vl = src.at(n, 2 * cx);
        let vr = src.at(n, 2 * cx + 1);
        let ll = level(vl, o.top, h);
        let lr = level(vr, o.top, h);
        let val_fg = if o.color == ColorBy::Value && (ll > 0 || lr > 0) {
            let vmax = (vl.unwrap_or(0.0) as f64).max(vr.unwrap_or(0.0) as f64);
            o.grad.at(if o.top > 0.0 { vmax / o.top } else { 0.0 })
        } else {
            Ink::Default
        };
        for r in 0..h {
            // dots below (up) or above (down) this row
            let base = if o.dir == Dir::Up { (h - 1 - r) * 4 } else { r * 4 };
            let fl = ll.saturating_sub(base).min(4) as u8;
            let fr = lr.saturating_sub(base).min(4) as u8;
            if fl == 0 && fr == 0 {
                if let Some(bl) = o.baseline
                    && r == base_row_idx
                {
                    s.put(x + cx, y + r, base_ch, Style::ink(bl));
                    continue;
                }
                s.put(x + cx, y + r, ' ', empty_st);
                continue;
            }
            let fg = if o.color == ColorBy::Height {
                if r < row_fg.len() { row_fg[r] } else { o.grad.at((if o.dir == Dir::Up { h - r } else { r + 1 }) as f64 / h as f64) }
            } else {
                val_fg
            };
            s.put(x + cx, y + r, cell(fl, fr, o.dir), Style { fg, bg: empty_bg, ..Style::PLAIN });
        }
    }
}

/// Draw a single-column vertical crosshair at column `col` over a drawn graph
/// region starting at `(gx, gy)` of height `h`.
///
/// Empty cells get a vertical dashed line (`┆`, or `|` in ASCII/TTY mode) in
/// `hi_fg`; filled graph cells keep their glyph and are highlighted in bold
/// `hi_fg`. Horizontal split dividers (`─`) become `┼` (or `+` in TTY mode).
pub fn draw_crosshair(s: &mut Screen, gx: usize, gy: usize, h: usize, col: usize, hi_fg: Ink, sym: Symbol) {
    let x = gx + col;
    if x >= s.w {
        return;
    }
    let line_ch = if sym == Symbol::Tty { '|' } else { '┆' };
    let cross_ch = if sym == Symbol::Tty { '+' } else { '┼' };
    for r in 0..h {
        let y = gy + r;
        if y >= s.h {
            break;
        }
        let cell = s.back[y * s.w + x];
        let (ch, bold) = match cell.ch {
            ' ' | '\u{2800}' => (line_ch, false),
            '─' => (cross_ch, false),
            c => (c, true),
        };
        s.put(x, y, ch, Style { fg: hi_fg, bg: cell.st.bg, bold, dim: false });
    }
}

#[derive(Clone, Copy)]
pub struct MeterOpts {
    pub grad: Grad,
    pub empty: Ink,
    /// Colour along the length end → start (battery: full is the good end).
    pub reverse: bool,
}

impl Default for MeterOpts {
    fn default() -> Self {
        MeterOpts { grad: DEFAULT_GRAD, empty: METER_BG, reverse: false }
    }
}

/// A one-row gradient meter of w cells for pct (0..100): filled cell i takes
/// the gradient colour at (i+1)/w along its length, the rest are `empty`.
pub fn meter(s: &mut Screen, x: usize, y: usize, w: usize, pct: Option<f64>, o: MeterOpts) {
    let Some(v) = pct else {
        s.repeat(x, y, '■', w, Style::ink(o.empty));
        return;
    };
    let fw = w as f64;
    let n = (v.clamp(0.0, 100.0) / 100.0 * fw).round() as usize;
    for i in 0..w {
        let pos = (i as f64 + 1.0) / fw;
        if i < n {
            s.put(x + i, y, '■', Style::ink(o.grad.at(if o.reverse { 1.0 - pos + 1.0 / fw } else { pos })));
        } else {
            s.put(x + i, y, '■', Style::ink(o.empty));
        }
    }
}

/// Round a positive maximum up to 1, 2 or 5 × 10^k (scales of auto-scaled
/// graphs, so the labels stay readable and the scale changes rarely).
pub fn nice_top(max: f64) -> f64 {
    if !positive(max) {
        return 1.0;
    }
    let exp = max.log10().floor() as i32;
    let p = if exp >= -308 { 10f64.powi(exp) } else { 10f64.powf(exp as f64) };
    for m in [1.0, 2.0, 5.0] {
        if m * p >= max * (1.0 - 1e-12) {
            return m * p;
        }
    }
    if exp >= -309 { 10f64.powi(exp + 1) } else { 10.0 * p }
}

#[cfg(test)]
mod tests {
    use super::super::ZSrc;
    use super::*;

    #[test]
    fn braille_cells() {
        assert_eq!(cell(0, 0, Dir::Up), '\u{2800}');
        assert_eq!(cell(4, 4, Dir::Up), '\u{28FF}');
        assert_eq!(cell(4, 4, Dir::Down), '\u{28FF}');
        assert_eq!(cell(1, 0, Dir::Up), '\u{2840}');
        assert_eq!(cell(0, 1, Dir::Up), '\u{2880}');
        assert_eq!(cell(1, 1, Dir::Up), '\u{28C0}');
        assert_eq!(cell(1, 1, Dir::Down), '\u{2809}');
        assert_eq!(cell(4, 0, Dir::Up), '\u{2847}');
        assert_eq!(cell(2, 3, Dir::Up), '\u{28F4}');
    }

    #[test]
    fn levels_and_scaling() {
        assert_eq!(level(None, 100.0, 2), 0);
        assert_eq!(level(Some(0.0), 100.0, 2), 0);
        assert_eq!(level(Some(0.1), 100.0, 2), 1);
        assert_eq!(level(Some(50.0), 100.0, 2), 4);
        assert_eq!(level(Some(250.0), 100.0, 2), 8);
        assert_eq!(nice_top(0.0), 1.0);
        assert_eq!(nice_top(1.0), 1.0);
        assert_eq!(nice_top(1001.0), 2000.0);
        assert_eq!(nice_top(3.3e6), 5e6);
        assert_eq!(nice_top(0.31), 0.5);
        assert_eq!(nice_top(0.65), 1.0);
        assert_eq!(nice_top(650.0 / 1024.0), 1.0);
    }

    #[test]
    fn gradient_endpoints_and_quantization() {
        let (r0, g0, _) = gradient(0.0).rgb8();
        let (r1, g1, _) = gradient(1.0).rgb8();
        assert!(g0 > r0 && r1 > g1);
        let (r, g, _) = gradient(0.5).rgb8();
        assert!(r > 0xc0 && g >= 0xc0);
        assert_eq!(gradient(0.5001), gradient(0.5));
        assert_eq!(gradient(0.0), Ink::rgb(0x77, 0xca, 0x9b));
        assert_eq!(gradient(0.5), Ink::rgb(0xcb, 0xc0, 0x6c));
        assert_eq!(gradient(-3.0), gradient(0.0));
        assert_eq!(gradient(7.0), gradient(1.0));
    }

    #[test]
    fn graph_draws_inside_its_box_up_and_down() {
        let mut s = Screen::default();
        s.resize(10, 6);
        s.clear();
        let vals = [0.0, 25.0, 50.0, 100.0, f32::NAN, 75.0];
        draw(&mut s, 2, 1, 3, 2, &ZSrc(&vals), Opts::default());
        draw(&mut s, 2, 3, 3, 2, &ZSrc(&vals), Opts { dir: Dir::Down, color: ColorBy::Value, ..Opts::default() });
        assert_eq!(s.clipped, 0);
        assert_eq!(s.back[2 * 10 + 2].ch, cell(0, 2, Dir::Up));
        assert_eq!(s.back[10 + 2].ch, ' ');
        assert_eq!(s.back[2 * 10 + 3].ch, cell(4, 4, Dir::Up));
        assert_eq!(s.back[10 + 3].ch, cell(0, 4, Dir::Up));
        assert_eq!(s.back[3 * 10 + 2].ch, cell(0, 2, Dir::Down));
        assert_eq!(s.back[0].ch, ' ');
        assert_eq!(s.back[10 + 5].ch, ' ');
        meter(&mut s, 0, 5, 10, Some(40.0), MeterOpts::default());
        assert_eq!(s.clipped, 0);
        assert!(matches!(s.back[5 * 10 + 3].st.fg, Ink::Rgb(..)));
    }

    #[test]
    fn block_and_tty_graph_symbols() {
        let mut s = Screen::default();
        s.resize(8, 4);
        s.clear();
        let vals = [0.0, 50.0, 100.0];
        draw(&mut s, 0, 0, 3, 2, &ZSrc(&vals), Opts { symbol: Symbol::Block, ..Opts::default() });
        assert_eq!(s.back[8].ch, ' ');
        assert_eq!(s.back[8 + 1].ch, '█');
        assert_eq!(s.back[1].ch, ' ');
        assert_eq!(s.back[2].ch, '█');
        assert_eq!(s.back[8 + 2].ch, '█');

        s.clear();
        draw(&mut s, 0, 0, 3, 2, &ZSrc(&vals), Opts { symbol: Symbol::Tty, ..Opts::default() });
        assert_eq!(s.back[8 + 1].ch, '#');
        assert_eq!(s.back[2].ch, '#');
        assert!(s.back.iter().all(|c| c.ch.is_ascii()));
    }

    #[test]
    fn crosshair_highlights_braille_empty_divider_and_tty() {
        let mut s = Screen::default();
        s.resize(6, 5);
        s.clear();
        let vals = [0.0, 25.0, 50.0, 100.0, 25.0, 50.0];
        draw(&mut s, 1, 0, 3, 2, &ZSrc(&vals), Opts::default());
        for x in 1..4 {
            s.put(x, 2, '─', Style::PLAIN);
        }
        draw(&mut s, 1, 3, 3, 2, &ZSrc(&vals), Opts { dir: Dir::Down, ..Opts::default() });
        let hi = Ink::rgb(0xff, 0xaa, 0x00);
        // Column 0: row 0 is empty (' '), row 1 has braille, row 2 is '─', row 3 has braille, row 4 is empty
        let before_r1 = s.back[6 + 1].ch;
        draw_crosshair(&mut s, 1, 0, 5, 0, hi, Symbol::Braille);
        assert_eq!(s.back[1].ch, '┆');
        assert_eq!(s.back[1].st.fg, hi);
        assert!(!s.back[1].st.bold);
        assert_eq!(s.back[6 + 1].ch, before_r1);
        assert_eq!(s.back[6 + 1].st.fg, hi);
        assert!(s.back[6 + 1].st.bold);
        assert_eq!(s.back[2 * 6 + 1].ch, '┼');
        assert_eq!(s.back[2 * 6 + 1].st.fg, hi);
        assert_eq!(s.back[4 * 6 + 1].ch, '┆');
        // TTY mode stays pure ASCII
        s.clear();
        draw(&mut s, 0, 0, 3, 2, &ZSrc(&[0.0, 50.0, 100.0]), Opts { symbol: Symbol::Tty, ..Opts::default() });
        s.put(1, 2, '─', Style::PLAIN);
        draw_crosshair(&mut s, 0, 0, 3, 1, hi, Symbol::Tty);
        assert_eq!(s.back[1].ch, '|');
        assert_eq!(s.back[6 + 1].ch, '#');
        assert!(s.back[6 + 1].st.bold);
        assert_eq!(s.back[2 * 6 + 1].ch, '+');
        assert!(s.back.iter().all(|c| c.ch.is_ascii()));
    }
}

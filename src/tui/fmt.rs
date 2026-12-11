//! Text formatting: stack strings (`SBuf`), sizes, temperatures, watts, cell widths.

use super::*;
use std::fmt;

/// Fixed-capacity string formatted on the stack (output is cut at a char
/// boundary when it does not fit).
pub(crate) struct SBuf<const N: usize> {
    b: [u8; N],
    pub(super) n: usize,
}

impl<const N: usize> SBuf<N> {
    pub fn new() -> Self {
        SBuf { b: [0; N], n: 0 }
    }
}

impl<const N: usize> fmt::Write for SBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = N - self.n;
        let mut k = s.len().min(room);
        while !s.is_char_boundary(k) {
            k -= 1;
        }
        self.b[self.n..self.n + k].copy_from_slice(&s.as_bytes()[..k]);
        self.n += k;
        if k < s.len() { Err(fmt::Error) } else { Ok(()) }
    }
}

impl<const N: usize> Deref for SBuf<N> {
    type Target = str;
    fn deref(&self) -> &str {
        // only whole UTF-8 sequences are ever copied in
        std::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }
}

impl<const N: usize> fmt::Display for SBuf<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self)
    }
}

/// Bytes kept of a status line message: a longer one keeps its first
/// STATUS_MAX - 3 bytes (cut on a character boundary) and "…" (set_status).
pub(crate) const STATUS_MAX: usize = 512;

/// `args` formatted for a buffer of `max` bytes: text
/// that does not fit is cut rather than dropped, to the longest prefix that
/// ends on a character boundary and leaves room for "…" (3 bytes), then "…".
/// Under 3 bytes only the cut prefix is kept.
pub(crate) fn fmt_cut(max: usize, args: fmt::Arguments) -> String {
    let mut t = String::new();
    let _ = t.write_fmt(args);
    if t.len() <= max {
        return t;
    }
    const ELL: &str = "\u{2026}";
    if max < ELL.len() {
        let n = sys::str_prefix(&t, max.saturating_sub(1)).len();
        t.truncate(n);
        return t;
    }
    let n = sys::str_prefix(&t, max - ELL.len()).len();
    t.truncate(n);
    t.push_str(ELL);
    t
}

/// `sf!(N, "fmt", args..)` -> `SBuf<N>`.
macro_rules! sf {
    ($n:literal, $($a:tt)*) => {{
        let mut b = $crate::tui::SBuf::<$n>::new();
        let _ = ::std::fmt::Write::write_fmt(&mut b, format_args!($($a)*));
        b
    }};
}

pub(crate) use sf;

pub(crate) fn pct_color(p: Option<f64>) -> Style {
    match p {
        None => Style::DIM,
        Some(v) if v >= 85.0 => Style::fg(Color::Red),
        Some(v) if v >= 60.0 => Style::fg(Color::Yellow),
        Some(_) => Style::fg(Color::Green),
    }
}

/// Compact size in binary units (1024), as outside the TUI. The TUI follows
/// `base_10_sizes` (`Ctx::human`).
pub(crate) fn human(n: f64, suffix: &str) -> SBuf<24> {
    human_in(false, n, suffix)
}

/// Compact size: binary (1024), or SI (1000) when `dec`.
pub(crate) fn human_in(dec: bool, mut n: f64, suffix: &str) -> SBuf<24> {
    let base = if dec { 1000.0 } else { 1024.0 };
    let units = if dec { ["B", "k", "M", "G", "T"] } else { ["B", "K", "M", "G", "T"] };
    for (i, u) in units.iter().enumerate() {
        if n.abs() < 1000.0 || i == units.len() - 1 {
            return match i {
                0 => sf!(24, "{n:.0}B{suffix}"),
                _ if n.abs() < 100.0 => sf!(24, "{n:.1}{u}{suffix}"),
                _ => sf!(24, "{n:.0}{u}{suffix}"),
            };
        }
        n /= base;
    }
    unreachable!()
}

/// Format a temperature in °C according to `[btop] temp_scale`.
pub(crate) fn fmt_temp(c: f64, scale: btheme::TempScale) -> SBuf<16> {
    match scale {
        btheme::TempScale::Celsius => sf!(16, "{:.0}°C", c),
        btheme::TempScale::Fahrenheit => sf!(16, "{:.0}°F", c * 9.0 / 5.0 + 32.0),
        btheme::TempScale::Kelvin => sf!(16, "{:.0}K", c + 273.15),
    }
}

/// macOS memory pressure worth a warning line: "warn" (2) or "critical" (4).
pub(crate) fn mem_press_word(level: Option<f64>) -> Option<&'static str> {
    match level? as i64 {
        2 => Some("warn"),
        4 => Some("critical"),
        _ => None,
    }
}

/// macOS memory pressure label for the TUI memory box: percentage from
/// `mem.press.pct` plus the band word when warn/critical. Returns
/// `(label, warn_style)`.
pub(crate) fn mem_press_label(pct: Option<f64>, level: Option<f64>) -> Option<(SBuf<32>, bool)> {
    let p = pct?;
    Some(match mem_press_word(level) {
        Some(w) => (sf!(32, "{p:.0}% {w}"), true),
        None => (sf!(32, "{p:.0}%"), p >= 50.0),
    })
}

pub(crate) fn watts_str(w: f64) -> SBuf<16> {
    if w < 10.0 { sf!(16, "{w:.1}W") } else { sf!(16, "{w:.0}W") }
}

/// Terminal cells `s` takes (wide glyphs two, combining marks none).
pub(crate) fn ulen(s: &str) -> usize {
    term::str_width(s)
}

/// The first `n` codepoints of `s` (labels cut to a column width).
/// The longest prefix of `s` that takes at most `n` terminal cells.
pub(super) fn cut(s: &str, n: usize) -> &str {
    if s.is_ascii() {
        return &s[..s.len().min(n)];
    }
    let mut w = 0;
    for (i, c) in s.char_indices() {
        w += term::char_width(c);
        if w > n {
            return &s[..i];
        }
    }
    s
}

/// Where compact per-core numbers go ("51 50 │ 72 53 ..."): a space
/// between numbers, "│ " before core `brk` (the E|P cluster break), and a
/// new row when the next one does not fit in `w` cells. The classic panel,
/// the btop CPU box and its height measurement all wrap with this.
pub(super) struct CoreWrap {
    w: usize,
    brk: Option<usize>,
    x: usize,
    /// the row of the last number placed
    pub(super) row: usize,
}

impl CoreWrap {
    pub(super) fn new(w: usize, brk: Option<usize>) -> Self {
        CoreWrap { w, brk, x: 0, row: 0 }
    }

    /// Place core `i`'s number, `len` cells wide: (whether it starts a new
    /// row, the separator's column if one goes before it, its column).
    pub(super) fn place(&mut self, i: usize, len: usize) -> (bool, Option<usize>, usize) {
        let sep = self.brk == Some(i) && i > 0;
        let need = usize::from(self.x > 0) + if sep { 2 } else { 0 } + len;
        let wrap = self.x > 0 && self.x + need > self.w;
        if wrap {
            self.row += 1;
            self.x = 0;
        }
        if self.x > 0 {
            self.x += 1;
        }
        let sep_x = sep.then(|| {
            self.x += 2;
            self.x - 2
        });
        let x = self.x;
        self.x += len;
        (wrap, sep_x, x)
    }
}

//! Text formatting: stack strings (`SBuf`), sizes, temperatures, watts, cell widths.

use super::*;
use std::fmt;

pub(crate) use crate::textfmt::{SBuf, human_in, sf};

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

/// Watts formatted with a leading `≈` when the reading comes from a software
/// power model rather than a hardware meter.
pub(crate) fn watts_est_str(w: f64, est: bool) -> SBuf<16> {
    if !est {
        return watts_str(w);
    }
    if w < 10.0 { sf!(16, "≈{w:.1}W") } else { sf!(16, "≈{w:.0}W") }
}

/// Format a live graph's visible timespan from milliseconds: `"<1s"`, `"23s"`,
/// `"1m30s"`, `"2m"`, `"1h15m"`, etc.
pub(crate) fn live_span_str(ms: u64) -> SBuf<24> {
    if ms < 1000 {
        return sf!(24, "<1s");
    }
    let secs = ms.saturating_add(500) / 1000;
    if secs < 60 {
        return sf!(24, "{secs}s");
    }
    if secs < 3600 {
        let (m, s) = (secs / 60, secs % 60);
        return if s == 0 { sf!(24, "{m}m") } else { sf!(24, "{m}m{s}s") };
    }
    let (h, rem) = (secs / 3600, secs % 3600);
    let (m, s) = (rem / 60, rem % 60);
    match (m, s) {
        (0, 0) => sf!(24, "{h}h"),
        (m, 0) => sf!(24, "{h}h{m}m"),
        (0, s) => sf!(24, "{h}h{s}s"),
        (m, s) => sf!(24, "{h}h{m}m{s}s"),
    }
}

/// Puts the bytes of typed keys together into characters (UTF-8).
#[derive(Clone, Copy, Default)]
pub(crate) struct Typed {
    buf: [u8; 4],
    n: usize,
}

impl Typed {
    /// The character key byte `k` is or completes; None: a control byte,
    /// more bytes to come, or not UTF-8 (dropped).
    pub(crate) fn push(&mut self, k: u8) -> Option<char> {
        // anything but a continuation byte starts anew
        if k & 0xc0 != 0x80 {
            self.n = 0;
        } else if self.n == 0 {
            return None;
        }
        self.buf[self.n] = k;
        self.n += 1;
        let c = match std::str::from_utf8(&self.buf[..self.n]) {
            Ok(s) => s.chars().next(),
            Err(e) if e.error_len().is_none() => return None,
            Err(_) => None,
        };
        self.n = 0;
        c.filter(|c| !c.is_control())
    }
}

/// Terminal cells `s` takes (wide glyphs two, combining marks none).
pub(crate) fn ulen(s: &str) -> usize {
    term::str_width(s)
}

/// Human-readable positive scrollback offset (`-30s`, `-30m`, `-1h30m`, `-2h`).
pub(crate) fn fmt_offset(off: i64) -> SBuf<16> {
    if off < 60 {
        sf!(16, "-{off}s")
    } else if off < 3600 {
        sf!(16, "-{}m", off / 60)
    } else {
        let h = off / 3600;
        let m = (off % 3600) / 60;
        if m == 0 { sf!(16, "-{h}h") } else { sf!(16, "-{h}h{m}m") }
    }
}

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

/// Where compact per-core numbers go ("51 50 │ 72 53 ...", or with cluster
/// tags "E 4 4 1 │ S 3 2 │ P 0 0"): a space between numbers, optional cluster
/// break ("│ ") and cluster tag ("E "/"S "/"P ") before the first core of a
/// tier, and a new row when the next item does not fit in `w` cells. The btop
/// CPU box and its height measurement both wrap with this.
pub(super) struct CoreWrap {
    w: usize,
    /// `(core_index, tag)` for up to 4 tiers (e.g. E/S/P or P/E); `tag` is `Some('E'|'S'|'P')`.
    tiers: [(usize, Option<char>); 4],
    ntiers: usize,
    x: usize,
    /// the row of the last number placed
    pub(super) row: usize,
}

impl CoreWrap {
    pub(super) fn new(w: usize, tiers: &[(usize, Option<char>)]) -> Self {
        let mut arr = [(0, None); 4];
        let n = tiers.len().min(4);
        arr[..n].copy_from_slice(&tiers[..n]);
        CoreWrap { w, tiers: arr, ntiers: n, x: 0, row: 0 }
    }

    /// Place core `i`'s number, `len` cells wide: (whether it starts a new
    /// row, the separator's column if one goes before it, optional `(col, tag)`
    /// for the cluster letter, and the number's column).
    pub(super) fn place(&mut self, i: usize, len: usize) -> (bool, Option<usize>, Option<(usize, char)>, usize) {
        let tier = self.tiers[..self.ntiers].iter().find(|&&(idx, _)| idx == i);
        let sep = tier.is_some() && i > 0;
        let tag = tier.and_then(|&(_, t)| t);
        let need = usize::from(self.x > 0) + if sep { 2 } else { 0 } + if tag.is_some() { 2 } else { 0 } + len;
        let wrap = self.x > 0 && self.x + need > self.w;
        if wrap {
            self.row += 1;
            self.x = 0;
        }
        if self.x > 0 {
            self.x += 1;
        }
        let sep_x = (sep && !wrap && self.x > 0).then(|| {
            self.x += 2;
            self.x - 2
        });
        let tag_pos = tag.map(|ch| {
            let tx = self.x;
            self.x += 2;
            (tx, ch)
        });
        let x = self.x;
        self.x += len;
        (wrap, sep_x, tag_pos, x)
    }
}

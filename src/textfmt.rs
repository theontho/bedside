//! Text formatting shared by the TUI and reports: stack strings
//! (`SBuf`, `sf!`), byte sizes, durations, retention labels and terminal
//! display widths. The one home of the size and duration formatters.

use std::fmt;
use std::ops::Deref;

/// Fixed-capacity string formatted on the stack (output is cut at a char
/// boundary when it does not fit).
pub(crate) struct SBuf<const N: usize> {
    b: [u8; N],
    pub(crate) n: usize,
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

/// `sf!(N, "fmt", args..)` -> `SBuf<N>`.
macro_rules! sf {
    ($n:literal, $($a:tt)*) => {{
        let mut b = $crate::textfmt::SBuf::<$n>::new();
        let _ = ::std::fmt::Write::write_fmt(&mut b, format_args!($($a)*));
        b
    }};
}

pub(crate) use sf;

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

/// "1.5 KiB" style sizes (binary units), for reports and messages.
pub fn human_bytes(n: f64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n;
    let mut i = 0;
    while v.abs() >= 1024.0 && i + 1 < units.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{v:.0} B") } else { format!("{v:.1} {}", units[i]) }
}

/// A duration for messages, as short as it is exact enough: "45s", "90s",
/// "12m", "2h", "1h30m", "3d", "2d6h" (negative counts as 0).
pub fn span(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 || (s < 600 && s % 60 != 0) => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s < 86400 => format!("{}h{}m", s / 3600, s % 3600 / 60),
        s if s % 86400 < 3600 => format!("{}d", s / 86400),
        s => format!("{}d{}h", s / 86400, s % 86400 / 3600),
    }
}

/// "1.5" or "2" years of 365 days.
fn years(days: f64) -> String {
    let t = format!("{:.1}", days / 365.0);
    t.strip_suffix(".0").map(str::to_string).unwrap_or(t)
}

/// "12 d", "1.5 y", "6 h" for a history length in days (whole units,
/// rounded down: what is there).
pub fn fmt_days(d: f64) -> String {
    if d >= 365.0 {
        format!("{} y", years(d))
    } else if d >= 1.0 {
        format!("{} d", d.floor() as i64)
    } else {
        format!("{} h", (d * 24.0).floor().max(0.0) as i64)
    }
}

/// "14 days", "2 years", "1.5 years", "12 hours": how far back a row of
/// the storage page goes (in words, rounded to the nearest).
pub fn goes_back_text(days: f64) -> String {
    let unit = |n: &str, one: &str| format!("{n} {one}{}", if n == "1" { "" } else { "s" });
    let days = days.max(0.0);
    if days >= 365.0 - 0.5 {
        unit(&years(days), "year")
    } else if days >= 1.0 - 0.5 / 24.0 {
        unit(&(days.round() as i64).to_string(), "day")
    } else {
        unit(&((days * 24.0).round() as i64).to_string(), "hour")
    }
}

/// "30 d", "2 y", "1.1 y", "90 m" for a retention in seconds.
pub fn fmt_ret(secs: i64) -> String {
    const DAY: i64 = 86400;
    if secs % DAY != 0 {
        return format!("{} m", secs / 60);
    }
    let d = secs / DAY;
    if d >= 365 && d % 365 == 0 { format!("{} y", d / 365) } else { fmt_days(d as f64) }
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
        // Hangul vowels and finals, kana voicing marks
        0x1160..=0x11ff | 0x3099..=0x309a => 0,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_durations() {
        assert_eq!((human_bytes(512.0), human_bytes(1536.0), human_bytes(3.0 * 1048576.0)), ("512 B".into(), "1.5 KiB".into(), "3.0 MiB".into()));
        assert_eq!(&*human_in(false, 1536.0, ""), "1.5K");
        let spans: Vec<String> = [-5, 45, 90, 600, 7200, 5400, 86400, 86400 + 1800, 2 * 86400 + 6 * 3600].into_iter().map(span).collect();
        assert_eq!(spans, ["0s", "45s", "90s", "10m", "2h", "1h30m", "1d", "1d", "2d6h"]);
        assert_eq!((fmt_days(12.7), fmt_ret(730 * 86400), fmt_ret(5400)), ("12 d".into(), "2 y".into(), "90 m".into()));
        // COR-092: goes_back_text singular/plural, near-day rounding, and negative clamping.
        assert_eq!(goes_back_text(-2.0), "0 hours");
        assert_eq!(goes_back_text(0.0), "0 hours");
        assert_eq!(goes_back_text(1.0 / 24.0), "1 hour");
        assert_eq!(goes_back_text(2.0 / 24.0), "2 hours");
        assert_eq!(goes_back_text(23.4 / 24.0), "23 hours");
        assert_eq!(goes_back_text(23.8 / 24.0), "1 day");
        assert_eq!(goes_back_text(1.0), "1 day");
        assert_eq!(goes_back_text(364.6), "1 year");
    }
}

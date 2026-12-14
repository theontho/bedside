//! Text formatting shared by the TUI and reports: stack strings
//! (`SBuf`, `sf!`), sizes and counts, money, durations, repository and
//! model labels. The one home of the size and duration formatters.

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

/// "12 d", "1.5 y", "6 h" for a history length in days.
pub fn fmt_days(d: f64) -> String {
    if d >= 365.0 {
        format!("{:.1} y", d / 365.0).replace(".0 ", " ")
    } else if d >= 1.0 {
        format!("{} d", d.floor() as i64)
    } else {
        format!("{} h", (d * 24.0).floor().max(0.0) as i64)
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
    }
}

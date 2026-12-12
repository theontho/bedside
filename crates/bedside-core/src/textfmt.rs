//! Text formatting shared by the TUI, reports and agents: stack strings
//! (`SBuf`, `sf!`), compact sizes and counts, money, ages, repository and
//! model labels.

use std::fmt;
use std::ops::Deref;

/// Fixed-capacity string formatted on the stack (output is cut at a char
/// boundary when it does not fit).
pub struct SBuf<const N: usize> {
    b: [u8; N],
    pub n: usize,
}

impl<const N: usize> SBuf<N> {
    #[allow(clippy::new_without_default)]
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
#[macro_export]
macro_rules! sf {
    ($n:literal, $($a:tt)*) => {{
        let mut b = $crate::textfmt::SBuf::<$n>::new();
        let _ = ::std::fmt::Write::write_fmt(&mut b, format_args!($($a)*));
        b
    }};
}

pub use crate::sf;

/// Compact size in binary units (1024), as outside the TUI. The TUI follows
/// `base_10_sizes` (`Ctx::human`).
pub fn human(n: f64, suffix: &str) -> SBuf<24> {
    human_in(false, n, suffix)
}

/// Compact size: binary (1024), or SI (1000) when `dec`.
pub fn human_in(dec: bool, mut n: f64, suffix: &str) -> SBuf<24> {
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

/// 1234 -> "1.2k", 5_600_000 -> "5.6M".
pub fn count(v: f64) -> String {
    let a = v.abs();
    let (d, s) = if a >= 1e9 {
        (1e9, "G")
    } else if a >= 1e6 {
        (1e6, "M")
    } else if a >= 1e3 {
        (1e3, "k")
    } else {
        return format!("{:.0}", v);
    };
    let x = v / d;
    if x.abs() >= 100.0 { format!("{:.0}{s}", x) } else { format!("{:.1}{s}", x) }
}

pub fn money(c: Option<f64>) -> String {
    match c {
        Some(c) if c >= 100.0 => format!("${:.0}", c),
        Some(c) => format!("${:.2}", c),
        None => "-".into(),
    }
}

/// "3m", "2h05m", "4d02h".
pub fn age(s: i64) -> crate::sys::Dur {
    crate::sys::Dur { s: s.max(0) as u64, secs: false, days_from: 86400 }
}

/// The last path component ("" stays "").
pub fn base(p: &str) -> &str {
    let t = p.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or(t)
}

/// The repository column: its last component, with the worktree.
pub fn repo_label(repo: &str, wt: &str) -> String {
    let b = base(repo);
    match (b.is_empty(), wt.is_empty()) {
        (true, _) => "-".into(),
        (false, true) => b.to_string(),
        (false, false) => format!("{b} ({wt})"),
    }
}

/// Model names without the vendor prefix ("claude-opus-5-5" -> "opus-5-5").
pub fn short_model(m: &str) -> &str {
    m.strip_prefix("claude-").unwrap_or(m)
}

//! `bedside` TUI. Two looks: the btop-style view (the default; see
//! `btop.rs`) and the classic view (one column on a narrow terminal, two on a
//! wide one, graphs that grow with the space). Both have history zoom and
//! scrollback from the daemon's rollups, a jobs view, host switching with a
//! per-host cache, a fleet view of every host and a power/cost line. Falls
//! back to sampling locally when no daemon runs on the local socket, and
//! reconnects by itself when the daemon connection drops.
//!
//! Rendering does not allocate in the steady state: text is formatted into
//! fixed stack buffers (`SBuf`), history lives in fixed rings, and the
//! screen's cell and output buffers change only on resize.
use crate::collect::Collector;
use crate::config::{Config, Host};
use crate::proto::{self, Conn, ConnError, resp};
use crate::series::{MISSING, Registry, Sample};
use crate::sys;
use crate::sys::{AsRawFd, LocalStream};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::io::{self, Write as _};
use std::ops::Deref;
use std::sync::atomic::Ordering;
use term::{Color, Screen, Style};

pub mod agentsview;
pub mod btheme;
pub mod btop;
pub mod fleet;
pub mod graph;
pub mod input;
pub mod jobsview;
pub mod panels;
pub mod storageview;
pub mod term;

use input::{Act, Ev, Hint, Hits, Key, Mouse, Nav};

/// `--dump WxH [--zoom N] [--jobs]`: render one frame as text.
#[derive(Clone, Debug, Default)]
pub struct Dump {
    pub spec: String,
    pub zoom: u8,
    pub jobs: bool,
    /// --agents: the agents view
    pub agents: bool,
    /// --dump-ansi: keep the colours (truecolor SGR per style change).
    pub ansi: bool,
    /// --keys: key presses (and mouse reports) applied before the frame.
    pub keys: Option<Vec<u8>>,
    /// --scroll N: card rows in the fleet view, rows of a host view page.
    pub scroll: usize,
}

thread_local! {
    /// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names
    /// and IP addresses ("host 2", tab number); 2 also hides hardware and OS
    /// identity: CPU/GPU models, interface, disk and volume names.
    static PRIVACY: Cell<u8> = const { Cell::new(0) };
}

pub(crate) fn privacy() -> u8 {
    PRIVACY.with(Cell::get)
}

pub(crate) fn set_privacy(level: u8) {
    PRIVACY.with(|c| c.set(level.min(2)));
}

/// The label of the tailnet interface's traffic: "vpn" at privacy 2, which
/// hides interface names (and so the VPN product).
pub(crate) fn vpn_label() -> &'static str {
    if privacy() >= 2 { "vpn" } else { "tailscale" }
}

/// `real`, or "prefix N" when privacy is at least `level`.
pub(crate) fn masked<'a>(level: u8, prefix: &str, n: usize, real: &'a str) -> Cow<'a, str> {
    if privacy() < level { Cow::Borrowed(real) } else { Cow::Owned(format!("{prefix}{n}")) }
}

/// TUI options from the command line.
#[derive(Clone, Debug, Default)]
pub struct Opts {
    /// --style btop|classic (over the config's `style`).
    pub style: Option<String>,
    /// --fleet: start in the fleet view.
    pub fleet: bool,
    /// --privacy 1|2 (p cycles it).
    pub privacy: u8,
    /// --no-mouse: no mouse reporting (config `mouse = false` too).
    pub no_mouse: bool,
}

const HIST: usize = 600;
const ZMAX: usize = 2048;
const MAX_GPUS: usize = 4;
const MAX_CACHED: usize = 10;
pub(crate) const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

// ---------------------------------------------------------------- formatting

/// Fixed-capacity string formatted on the stack (output is cut at a char
/// boundary when it does not fit).
pub(crate) struct SBuf<const N: usize> {
    b: [u8; N],
    n: usize,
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

/// Compact size: binary (1024) by default, or SI (1000) when `base_10_sizes`.
pub(crate) fn human(mut n: f64, suffix: &str) -> SBuf<24> {
    let dec = btheme::opts().base_10_sizes;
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
pub(crate) fn fmt_temp(c: f64) -> SBuf<16> {
    match btheme::opts().temp_scale {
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

// ---------------------------------------------------------------- history

/// Source of graph values: the i-th of the last n (0 = oldest), None = gap.
pub(crate) trait Src {
    fn at(&self, n: usize, i: usize) -> Option<f32>;
    fn max(&self, n: usize) -> f32 {
        (0..n).filter_map(|i| self.at(n, i)).fold(0.0, f32::max)
    }
}

/// Ring of the last HIST live values (NaN = missing).
#[derive(Clone)]
pub(crate) struct Hist {
    v: [f32; HIST],
    head: usize,
    len: usize,
}

impl Default for Hist {
    fn default() -> Self {
        Hist { v: [f32::NAN; HIST], head: 0, len: 0 }
    }
}

impl Hist {
    fn push(&mut self, x: Option<f64>) {
        self.v[self.head] = x.map_or(f32::NAN, |y| y as f32);
        self.head = (self.head + 1) % HIST;
        self.len = (self.len + 1).min(HIST);
    }
    fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
    }
}

impl Src for Hist {
    #[inline]
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        if n > self.len {
            let pad = n - self.len;
            return if i < pad { None } else { self.at(self.len, i - pad) };
        }
        let raw = self.head + HIST - n + i;
        let idx = if raw < HIST {
            raw
        } else if raw < 2 * HIST {
            raw - HIST
        } else {
            raw % HIST
        };
        let x = self.v[idx];
        (!x.is_nan()).then_some(x)
    }
    fn max(&self, n: usize) -> f32 {
        let k = n.min(self.len);
        (0..k).filter_map(|i| self.at(k, i)).fold(0.0, f32::max)
    }
}

/// A slice of zoom buckets, right-aligned in the graph.
pub(crate) struct ZSrc<'a>(pub &'a [f32]);

impl Src for ZSrc<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        let len = self.0.len();
        if n > len {
            return if i < n - len { None } else { self.at(len, i - (n - len)) };
        }
        let x = self.0[len - n + i];
        (!x.is_nan()).then_some(x)
    }
    fn max(&self, n: usize) -> f32 {
        let k = n.min(self.0.len());
        self.0[self.0.len() - k..].iter().filter(|x| !x.is_nan()).fold(0.0, |m, &x| m.max(x))
    }
}

fn last_z(v: &[f32]) -> Option<f64> {
    v.iter().rev().find(|x| !x.is_nan()).map(|&x| x as f64)
}

/// Per-series history for the btop view (cores, memory parts, disk busy,
/// temperatures, GPU memory): a live ring and zoom buckets for each wanted
/// directory name. The directory only grows, so tracks are only appended
/// (cleared on host switch).
#[derive(Default)]
pub(crate) struct Tracks {
    names: Vec<String>,
    hist: Vec<Hist>,
    z: Vec<Vec<f32>>,
    /// Cached index in `Dir.vals` for each track (updated by `sync`).
    dir_idx: Vec<Option<usize>>,
    map: HashMap<String, usize, sys::FastBuildHasher>,
}

impl Tracks {
    fn clear(&mut self) {
        self.names.clear();
        self.hist.clear();
        self.z.clear();
        self.dir_idx.clear();
        self.map.clear();
    }
    fn wanted(name: &str) -> bool {
        let b = name.as_bytes();
        if name.starts_with("c.") && b.len() > 2 && b[2].is_ascii_digit() {
            return true;
        }
        if name.starts_with("d.") && (name.ends_with(".u") || name.ends_with(".r") || name.ends_with(".w")) {
            return true;
        }
        if name.starts_with("n.") && (name.ends_with(".rx") || name.ends_with(".tx")) {
            return true;
        }
        // temperatures (btop sparklines): CPU, per core, GPU
        if name.starts_with("t.c.") || name == "t.cpu" {
            return true;
        }
        if b.len() > 2 && matches!(b[0], b'g' | b'a' | b'm' | b'v') && b[1].is_ascii_digit() && name.ends_with(".t") {
            return true;
        }
        if name == "t.agpu" {
            return true;
        }
        // GPU memory in use (VRAM/GMEM/SHRD history) and board power (GPU box)
        if b.len() > 2
            && matches!(b[0], b'g' | b'a' | b'm' | b'v')
            && b[1].is_ascii_digit()
            && (name.ends_with(".mem") || name.ends_with(".vram") || name.ends_with(".gtt") || name.ends_with(".pw"))
        {
            return true;
        }
        if name.starts_with("tok.") && (name.ends_with(".in") || name.ends_with(".out") || name.ends_with(".cache_r") || name.ends_with(".cache_w")) {
            return true;
        }
        matches!(
            name,
            "cpu.usr"
                | "cpu.sys"
                | "cpu.iow"
                | "mem.used"
                | "mem.avail"
                | "mem.cache"
                | "mem.free"
                | "mem.app"
                | "mem.wired"
                | "mem.comp"
                | "zram.mem"
                | "swap.used"
                | "arc.size"
                | "mem.press.pct"
                | "psi.mem"
                | "p.gpu"
                | "p.apu.gfx"
        )
    }

    /// Sum zoomed token-rate buckets across `in`/`out`/`cache_r`/`cache_w`
    /// for all kinds (`kind == None`) or one kind (`Some("claude")`).
    /// Into `out` (a buffer reused across rows); false when no series has data.
    pub(crate) fn tok_zoom(&self, kind: Option<&str>, n: usize, out: &mut Vec<f64>) -> bool {
        out.clear();
        if n == 0 {
            return false;
        }
        out.resize(n, 0.0);
        let mut any = false;
        // the token kinds the rates count (`i` in the agents view)
        let skip = btheme::opts().rate_skip;
        for (suf, bit) in [
            ("in", proto::AGENTS_SKIP_INPUT),
            ("cache_w", proto::AGENTS_SKIP_INPUT),
            ("out", proto::AGENTS_SKIP_OUTPUT),
            ("cache_r", proto::AGENTS_SKIP_CACHED),
        ] {
            if skip & bit != 0 {
                continue;
            }
            let key = match kind {
                Some(k) => sf!(40, "tok.{k}.{suf}"),
                None => sf!(40, "tok.{suf}"),
            };
            let Some(ti) = self.find(&key) else { continue };
            let src = &self.z[ti];
            for (o, &v) in out.iter_mut().zip(src.iter()) {
                if !v.is_nan() {
                    *o += f64::from(v);
                    any = true;
                }
            }
        }
        any
    }
    /// Add tracks for wanted names new in the directory and refresh cached indices.
    fn sync(&mut self, names: &[String]) {
        self.dir_idx.fill(None);
        for (di, name) in names.iter().enumerate() {
            if let Some(&ti) = self.map.get(name) {
                self.dir_idx[ti] = Some(di);
                continue;
            }
            if !Self::wanted(name) {
                continue;
            }
            let ti = self.names.len();
            self.map.insert(name.clone(), ti);
            self.names.push(name.clone());
            self.hist.push(Hist::default());
            self.z.push(Vec::new());
            self.dir_idx.push(Some(di));
        }
    }
    fn push(&mut self, look: Look) {
        for (n, h) in self.names.iter().zip(self.hist.iter_mut()) {
            h.push(look(n));
        }
    }
    fn push_dir(&mut self, dir: &Dir) {
        for (idx, h) in self.dir_idx.iter().zip(self.hist.iter_mut()) {
            h.push(idx.and_then(|di| dir.val_at(di)));
        }
    }
    #[inline]
    fn find(&self, name: &str) -> Option<usize> {
        self.map.get(name).copied()
    }
}

// ---------------------------------------------------------------- data model

/// The current series directory with the latest value of each.
#[derive(Default)]
pub(crate) struct Dir {
    names: Vec<String>,
    scales: Vec<u32>,
    vals: Vec<i64>,
    map: HashMap<String, usize, sys::FastBuildHasher>,
}

impl Dir {
    fn set_all<'a>(&mut self, list: impl Iterator<Item = (&'a str, u32)>) {
        self.names.clear();
        self.scales.clear();
        self.map.clear();
        for (i, (name, scale)) in list.enumerate() {
            self.names.push(name.to_string());
            self.scales.push(scale.max(1));
            self.map.insert(name.to_string(), i);
        }
        self.vals.clear();
        self.vals.resize(self.names.len(), MISSING);
    }

    fn clear(&mut self) {
        self.set_all(std::iter::empty());
    }

    /// Apply a 'D' frame: u32 generation, u16 count, (str16 name, u32 scale)*.
    /// The same directory again (resubscribe, restored host) keeps the values.
    fn on_directory(&mut self, p: &[u8]) -> Result<(), crate::codec::Corrupt> {
        let mut r = crate::codec::Reader::new(p);
        r.u32le()?;
        let n = r.u16le()?;
        let mut list = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let name = proto::read_str16(&mut r)?;
            list.push((name, r.u32le()?));
        }
        let same = n > 0
            && list.len() == self.names.len()
            && list.iter().zip(self.names.iter().zip(&self.scales)).all(|((a, sa), (b, sb))| a == b && (*sa).max(1) == *sb);
        if !same {
            self.set_all(list.into_iter());
        }
        Ok(())
    }

    /// Apply an 'L' frame: i64 time, u16 count, i32 values. Returns the time.
    fn on_live(&mut self, p: &[u8]) -> Result<i64, crate::codec::Corrupt> {
        let mut r = crate::codec::Reader::new(p);
        let t = r.i64le()?;
        let n = r.u16le()?;
        for i in 0..n as usize {
            let v = r.i32le()?;
            if let Some(slot) = self.vals.get_mut(i) {
                *slot = if v == proto::NONE { MISSING } else { v as i64 };
            }
        }
        Ok(t)
    }

    #[inline]
    fn val_at(&self, i: usize) -> Option<f64> {
        let v = *self.vals.get(i)?;
        (v != MISSING).then(|| v as f64 / self.scales[i] as f64)
    }

    #[inline]
    fn get(&self, name: &str) -> Option<f64> {
        let &i = self.map.get(name)?;
        let v = self.vals[i];
        (v != MISSING).then(|| v as f64 / self.scales[i] as f64)
    }

    #[inline]
    fn has(&self, name: &str) -> bool {
        self.map.contains_key(name)
    }
}

/// Info text (key=value lines) from the daemon or the local collector.
/// Pre-indexes `(line_start, eq_pos, line_end)` offsets on `set()` so per-frame
/// lookups compare lengths before touching bytes and avoid rescanning lines.
#[derive(Default, Clone)]
pub(crate) struct Info {
    text: String,
    kv: Vec<(u16, u16, u16)>,
    linux: bool,
}

impl Info {
    pub(crate) fn as_str(&self) -> &str {
        &self.text
    }
    fn set(&mut self, text: &[u8]) {
        self.text.clear();
        self.text.push_str(&String::from_utf8_lossy(&text[..text.len().min(16384)]));
        self.kv.clear();
        self.linux = false;
        let b = self.text.as_bytes();
        let mut pos = 0usize;
        while pos < b.len() {
            let end = b[pos..].iter().position(|&c| c == b'\n').map_or(b.len(), |i| pos + i);
            let line_end = if end > pos && b[end - 1] == b'\r' { end - 1 } else { end };
            if let Some(rel) = b[pos..line_end].iter().position(|&c| c == b'=') {
                let eq = pos + rel;
                if let (Ok(s), Ok(e), Ok(le)) = (u16::try_from(pos), u16::try_from(eq), u16::try_from(line_end)) {
                    self.kv.push((s, e, le));
                    if &b[pos..eq] == b"os" && &b[eq + 1..line_end] == b"linux" {
                        self.linux = true;
                    }
                }
            }
            pos = if end < b.len() { end + 1 } else { b.len() };
        }
    }
    /// Value of `{prefix}{key}`.
    #[inline]
    fn get2(&self, prefix: &str, key: &str) -> Option<&str> {
        let want = prefix.len() + key.len();
        for &(s, eq, le) in &self.kv {
            let (s, eq, le) = (s as usize, eq as usize, le as usize);
            if eq - s == want {
                let k = &self.text[s..eq];
                if k.starts_with(prefix) && k.ends_with(key) {
                    return Some(&self.text[eq + 1..le]);
                }
            }
        }
        None
    }
    #[inline]
    fn get(&self, key: &str) -> Option<&str> {
        let want = key.len();
        for &(s, eq, le) in &self.kv {
            let (s, eq, le) = (s as usize, eq as usize, le as usize);
            if eq - s == want && &self.text[s..eq] == key {
                return Some(&self.text[eq + 1..le]);
            }
        }
        None
    }
    fn num(&self, key: &str) -> Option<f64> {
        // remote text: non-finite values are treated as absent
        self.get(key)?.trim().parse().ok().filter(|v: &f64| v.is_finite())
    }
    #[inline]
    fn is_linux(&self) -> bool {
        self.linux
    }
}

/// Values used by panels and graphs, from any name lookup.
#[derive(Default, Clone, Copy)]
pub(crate) struct Derived {
    cpu: Option<f64>,
    gpu: [Option<f64>; MAX_GPUS],
    watts: Option<f64>,
    ram: Option<f64>, // % of memory used
    rx: Option<f64>,  // bytes/s, physical interfaces
    tx: Option<f64>,
}

#[derive(Clone, Copy)]
pub(crate) struct PowerPart {
    label: &'static str,
    w: Option<f64>,
    limit: Option<f64>,
}

#[derive(Default)]
pub(crate) struct Power<'a> {
    total: Option<f64>,
    label: &'static str,
    parts: Vec<PowerPart>,
    note: &'a str,
}

impl Power<'_> {
    fn add(&mut self, label: &'static str, w: Option<f64>, limit: Option<f64>) {
        self.parts.push(PowerPart { label, w, limit });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum GpuKind {
    Nvidia,
    Amd,
    Apple,
    /// Any other GPU (e.g. Raspberry Pi V3D, `gpu.v0`): utilization only,
    /// plus whatever generic `.mem`/`.memt`/`.t`/`.pw` series it has.
    Other,
}

#[derive(Clone, Copy)]
pub(crate) struct Gpu<'a> {
    prefix: &'a str,
    kind: GpuKind,
    name: &'a str,
}

pub(crate) type Look<'a> = &'a dyn Fn(&str) -> Option<f64>;

/// Download and upload in B/s summed over the physical interfaces (ether,
/// wifi) among `names`, or None when none of them has a value.
pub(crate) fn phys_net(info: &Info, names: &[String], look: Look) -> Option<(f64, f64)> {
    let (mut rx, mut tx, mut any) = (0.0, 0.0, false);
    for name in names {
        let Some(rest) = name.strip_prefix("n.") else { continue };
        let (ifname, is_rx) = match (rest.strip_suffix(".rx"), rest.strip_suffix(".tx")) {
            (Some(i), _) => (i, true),
            (_, Some(i)) => (i, false),
            _ => continue,
        };
        if !matches!(info.get2("if.", ifname).unwrap_or(""), "ether" | "wifi") {
            continue;
        }
        let Some(v) = look(name) else { continue };
        any = true;
        if is_rx {
            rx += v * 1024.0;
        } else {
            tx += v * 1024.0;
        }
    }
    any.then_some((rx, tx))
}

/// GPUs from the info `gpu.PREFIX=name` lines (at most MAX_GPUS).
pub(crate) fn gpus_of(info: &Info) -> impl Iterator<Item = Gpu<'_>> {
    info.as_str()
        .lines()
        .filter_map(|line| {
            let (k, name) = line.strip_prefix("gpu.")?.split_once('=')?;
            let kind = match k.as_bytes().first()? {
                b'g' => GpuKind::Nvidia,
                b'a' => GpuKind::Amd,
                b'm' => GpuKind::Apple,
                _ => GpuKind::Other,
            };
            Some(Gpu { prefix: k, kind, name })
        })
        .take(MAX_GPUS)
}

/// Power breakdown from a host's info and a value lookup (the fleet view
/// keeps one Info and Dir per host).
pub(crate) fn power_of<'a>(info: &'a Info, look: Look) -> Power<'a> {
    let mut p = Power::default();
    if let Some(sysw) = look("p.sys") {
        // macOS: whole machine from the battery controller
        p.add("CPU", look("p.cpu"), None);
        p.add("GPU", look("p.gpu"), None);
        if let Some(a) = look("p.ane").filter(|&a| a > 0.05) {
            p.add("ANE", Some(a), None);
        }
        if let Some(a) = look("p.dram") {
            p.add("DRAM", Some(a), None);
        }
        if let Some(a) = look("p.display").filter(|&a| a > 0.05) {
            p.add("Display", Some(a), None);
        }
        let known: f64 = p.parts.iter().filter_map(|x| x.w).sum();
        if sysw - known > 0.05 {
            p.add("Other", Some(sysw - known), None);
        }
        p.total = Some(sysw);
        p.label = "whole Mac";
        return p;
    }
    if let Some(apu) = look("p.apu") {
        p.add("CPU", look("p.apu.cpu"), None);
        if let Some(g) = look("p.apu.gfx") {
            p.add("GPU", Some(g), None);
            p.add("SoC", look("p.apu.soc"), None);
        } else {
            p.add("GPU+SoC", look("p.apu.soc"), None);
        }
        p.total = Some(apu);
        p.label = "chip";
        return p;
    }
    if let Some(cpuw) = look("p.cpu") {
        p.add("CPU", Some(cpuw), None);
        p.add("GPU", look("p.gpu"), None);
        p.total = Some(cpuw + look("p.gpu").unwrap_or(0.0) + look("p.ane").unwrap_or(0.0));
        p.label = "chip";
        return p;
    }
    let pkg = look("p.pkg");
    p.add("CPU", pkg, None);
    let (mut gsum, mut ng) = (0.0, 0);
    for g in gpus_of(info) {
        let w = look(&sf!(32, "{}.pw", g.prefix));
        p.add("GPU", w, look(&sf!(32, "{}.pl", g.prefix)));
        if let Some(x) = w {
            gsum += x;
            ng += 1;
        }
    }
    match (pkg, ng > 0) {
        (Some(x), true) => {
            p.total = Some(x + gsum);
            p.label = "CPU+GPU";
        }
        (None, true) => {
            p.total = Some(gsum);
            p.label = "GPU only";
            p.note = info.get("note.rapl").unwrap_or("CPU power: RAPL is root-only (install bedside-rapl)");
        }
        (Some(x), false) => {
            p.total = Some(x);
            p.label = "CPU";
        }
        (None, false) => {}
    }
    p
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Live,
    H1,
    D1,
    W1,
    Mo1,
}

impl Mode {
    const ALL: [Mode; 5] = [Mode::Live, Mode::H1, Mode::D1, Mode::W1, Mode::Mo1];
    fn span(self) -> i64 {
        [0, 3600, 86400, 7 * 86400, 30 * 86400][self as usize]
    }
    fn name(self) -> &'static str {
        ["live", "1h", "1d", "1w", "1mo"][self as usize]
    }
    fn step(self, d: i32) -> Mode {
        Mode::ALL[(self as i32 + d).clamp(0, 4) as usize]
    }
}

/// TUI look.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ViewStyle {
    Classic,
    Btop,
}

/// Bucketed history for a zoomed view (NaN = no data).
pub(crate) struct Zoom {
    n: usize,
    cpu: Vec<f32>,
    gpu: [Vec<f32>; MAX_GPUS],
    watts: Vec<f32>,
    ram: Vec<f32>,
    rx: Vec<f32>,
    tx: Vec<f32>,
    kwh: f64,
    start: i64,
    end: i64,
    tier: String,
}

impl Default for Zoom {
    fn default() -> Self {
        let v = || vec![f32::NAN; ZMAX];
        Zoom { n: 0, cpu: v(), gpu: [v(), v(), v(), v()], watts: v(), ram: v(), rx: v(), tx: v(), kwh: 0.0, start: 0, end: 0, tier: String::new() }
    }
}

struct Local {
    reg: Registry,
    col: Collector,
    sample: Sample,
    procs: crate::procs::Scanner,
    /// CPU package power since the last process scan (energy split)
    procs_w: crate::procs::PowerMean,
}

/// A left-button press: a click on release if it did not move, a drag
/// (touch scrolling) if it did.
#[derive(Clone, Copy, Debug)]
struct Press {
    last_y: usize,
    moved: bool,
    acc: isize,
    target: Option<Act>,
}

/// What a cached layout depends on; any change re-plans from scratch.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
struct LayoutKey {
    w: usize,
    h: usize,
    host: usize,
    np: usize,
    ng: usize,
    style: u8,
}

/// Sticky panel layout (classic view): graph height `gh` and the column of
/// each panel are chosen once per key (size, host, panel set, style). A panel
/// whose height changes by a line never moves to the other column: when the
/// cached layout no longer fits, `gh` shrinks first, and only if even gh = 0
/// does not fit are panels reassigned.
#[derive(Default)]
struct Layout {
    valid: bool,
    key: LayoutKey,
    gh: usize,
    side: [u8; 16],
}

impl Layout {
    /// `measure(gh, heights)` fills panel heights for a graph height and
    /// returns the panel count. Returns the panel count; heights are left for
    /// the chosen `gh`.
    fn plan(&mut self, key: LayoutKey, rows: usize, ncol: usize, measure: &mut dyn FnMut(usize, &mut [usize]) -> usize, heights: &mut [usize]) -> usize {
        if self.valid && self.key == key {
            let mut gh = self.gh;
            loop {
                let np = measure(gh, heights);
                if np != key.np {
                    break;
                }
                if self.body(&heights[..np], ncol) + 2 <= rows {
                    self.gh = gh;
                    return np;
                }
                if gh == 0 {
                    break;
                }
                gh -= 1;
            }
        }
        let mut gh = (rows / 3).clamp(8, 30);
        let np = loop {
            let np = measure(gh, heights);
            let b = if ncol == 1 { heights[..np].iter().sum() } else { two_col_height(&heights[..np]) };
            if b + 2 <= rows || gh == 0 {
                break np;
            }
            gh -= 1;
        };
        let (mut hl, mut hr) = (0, 0);
        for (i, &x) in heights[..np].iter().enumerate() {
            if ncol == 1 || hl <= hr {
                self.side[i] = 0;
                hl += x;
            } else {
                self.side[i] = 1;
                hr += x;
            }
        }
        self.gh = gh;
        self.key = key;
        self.valid = true;
        np
    }

    fn body(&self, h: &[usize], ncol: usize) -> usize {
        let mut t = [0, 0];
        for (i, &x) in h.iter().enumerate() {
            t[if ncol == 1 { 0 } else { self.side[i] as usize }] += x;
        }
        t[0].max(t[1])
    }
}

/// State of a host switched away from, restored on return within the TTL.
struct HostCache {
    saved: i64,
    last_t: i64,
    interval_s: u32,
    dir: Dir,
    info: Info,
    tracks: Tracks,
    h_cpu: Hist,
    h_gpu: [Hist; MAX_GPUS],
    h_watts: Hist,
    h_ram: Hist,
    h_rx: Hist,
    h_tx: Hist,
    jobs: jobsview::Feed,
    agents: Vec<u8>,
    panels: panels::PanelData,
}

/// Everything but the screen, so drawing can borrow state and screen apart.
pub(crate) struct State<'c> {
    cfg: &'c Config,
    dir: Dir,
    info: Info,
    local: Option<Box<Local>>,
    conn: Option<Conn>,
    hosts: Vec<Host>,
    host_i: usize,
    h_cpu: Hist,
    h_gpu: [Hist; MAX_GPUS],
    h_watts: Hist,
    h_ram: Hist,
    h_rx: Hist,
    h_tx: Hist,
    tracks: Tracks,
    mode: Mode,
    offset: i64, // seconds back from now (scrollback)
    z: Box<Zoom>,
    z_dirty: bool,
    z_last_ns: u64,
    last_t: i64,
    status: String,
    show_jobs: bool,
    jobs: jobsview::View,
    show_agents: bool,
    agents: agentsview::View,
    interval_s: u32,
    quit: bool,
    style: ViewStyle,
    /// btop memory box: one graph per kind instead of the stacked one.
    mem_split: bool,
    /// btop net graph: one scale for download and upload ("sync").
    net_sync: bool,
    /// btop net box: pinned single interface (`i` cycles), or None for summed physical NICs.
    net_iface: Option<String>,
    /// btop disks box: mirrored Read/Write throughput graphs (`I` toggles).
    disk_io_mode: bool,
    /// `?` Help, live options & layout presets overlay.
    show_help: bool,
    help_sel: usize,
    /// the storage page (opened with `S` in the `?` overlay)
    show_storage: bool,
    /// `D` in the agents or jobs view: typing a custom period in days
    /// (true: the agents view's, false: the jobs view's)
    days_prompt: Option<(bool, String)>,
    storage: storageview::View,
    /// Full-screen big-button touch menu (opened by tapping `≡ MENU` on mobile).
    show_menu: bool,
    menu_scroll: usize,
    menu_vmax: usize,
    menu_page: usize,
    /// Config path to auto-persist `[btop]`/`[theme]` changes to (None in tests/--dump).
    persist_cfg: Option<std::path::PathBuf>,
    /// Single-column (narrow) classic layout this frame: compact per-core numbers.
    narrow: bool,
    layout: Layout,
    cache: Vec<Option<Box<HostCache>>>,
    /// Host whose state is loaded (None before the first connect).
    loaded: Option<usize>,
    cache_ttl: i64,
    /// Values for the loaded host have arrived (live frame, prefill, cache
    /// or local sample). Until then panels say loading, never n/a or 0.
    have_data: bool,
    /// Shown values come from the host cache, saved at this time (0: fresh).
    cached_at: i64,
    /// A connection attempt is in progress (painted as "connecting to …").
    connecting: bool,
    /// After a switch to a host with nothing cached: frames are drawn but
    /// not shown until the screen is complete or this time (monotonic ns)
    /// passes, so a host that answers within `SETTLE_NS` shows no
    /// "connecting"/"loading" frame and no box layout that then changes.
    settle_until_ns: u64,
    /// The boxes the screen showed before switching to a host whose own are
    /// not known yet: the placeholder keeps them instead of a bare layout.
    layout_hint: Option<btop::Opts>,
    connect_ns: u64,
    // automatic reconnection: when the daemon connection drops, goes silent
    // or cannot be made, retry with backoff (1 s doubling to 10 s); while the
    // local daemon is down, sample locally and keep retrying
    reconnect_at_ns: u64,
    backoff_ms: u64,
    last_frame_ns: u64,
    /// The terminal is set up (connect progress can be painted).
    tty: bool,
    slow_painted: bool,
    /// Live frame received while waiting for the prefill result; applied
    /// after the history so it stays in time order.
    pend_live: Vec<u8>,
    /// history being filled in after connecting (see `start_prefill`)
    prefill: Option<Prefill>,
    /// Fleet view (f): every host at once over its own connections.
    fleet: Option<Box<fleet::Fleet>>,
    show_fleet: bool,
    /// A key asked to (re)connect the current host.
    want_connect: bool,
    /// The current host refused our token (or wants one we do not have):
    /// shown instead of "loading", not retried until `r` or a host switch.
    auth_err: Option<String>,
    /// How long the history fill-in may take (PREFILL_NS; short in tests).
    prefill_ns: u64,
    /// Live samples shown so far (`--dump` waits for two).
    live_n: u32,
    /// an escape sequence cut at the end of a read, and when a lone ESC
    /// at the end of a read was held back
    key_pend: Vec<u8>,
    key_pend_ns: u64,
    /// the terminal answered the background-colour query (OSC 11)
    bg_known: bool,
    /// the terminal answered the colour-scheme query (DSR 996)
    scheme_reports: bool,
    /// local on macOS: the system appearance stands in for a terminal that
    /// does not tell its background colour (OSC 11)
    os_scheme: bool,
    /// The status line says "reconnected; waiting for data" until a live
    /// frame arrives.
    await_live: bool,
    /// process and sensors boxes (btop view): answers and key state
    pv: panels::PanelState,
    /// `o`: the process/sensors boxes off where they are on by default
    /// (wide, narrow, strip) and on where they are off (medium)
    panel_show: [Option<bool>; btop::BOX_COUNT],
    /// clickable areas of the last frame
    hits: Hits,
    /// host view page taller than the window (narrow btop layouts that
    /// would drop or squeeze boxes): first row shown, the largest first row
    /// (0: the page fits), rows shown
    vscroll: usize,
    vmax: usize,
    vpage: usize,
    /// the tall page is drawn here, then its visible rows are copied
    vscr: Screen,
    /// the process box has rows on screen this frame
    procs_on_screen: bool,
    press: Option<Press>,
    /// the screen size of the last frame
    scr_w: usize,
    scr_h: usize,
    /// reusable buffer for incoming daemon frames (avoids a Vec alloc per tick)
    frame_buf: Vec<u8>,
}

pub struct App<'c> {
    scr: Screen,
    st: State<'c>,
    frames: u64,
    bytes_out: u64,
    /// mouse reporting while the TUI runs (config `mouse`, --no-mouse)
    mouse: bool,
    /// a connection being opened on a thread: (host index, retry, cache
    /// time, the thread's answer); a newer switch replaces it
    opening: Option<Opening>,
    /// written by a connect thread when it is done, to wake the loop
    wake: Option<LocalStream>,
}

struct Opening {
    host_i: usize,
    retry: bool,
    since: Option<i64>,
    rx: std::sync::mpsc::Receiver<Result<Conn, ConnError>>,
}

impl<'c> State<'c> {
    fn new(cfg: &'c Config) -> Self {
        State {
            cfg,
            dir: Dir::default(),
            info: Info::default(),
            local: None,
            conn: None,
            hosts: Vec::new(),
            host_i: 0,
            h_cpu: Hist::default(),
            h_gpu: Default::default(),
            h_watts: Hist::default(),
            h_ram: Hist::default(),
            h_rx: Hist::default(),
            h_tx: Hist::default(),
            tracks: Tracks::default(),
            mode: Mode::Live,
            offset: 0,
            z: Box::default(),
            z_dirty: true,
            z_last_ns: 0,
            last_t: 0,
            status: String::new(),
            show_jobs: false,
            jobs: jobsview::View::default(),
            show_agents: false,
            agents: agentsview::View::default(),
            interval_s: 1,
            quit: false,
            style: if cfg.style == "classic" { ViewStyle::Classic } else { ViewStyle::Btop },
            mem_split: cfg.mem_graphs == "split",
            net_sync: false,
            net_iface: None,
            disk_io_mode: false,
            show_help: false,
            help_sel: 0,
            show_storage: false,
            days_prompt: None,
            storage: storageview::View::default(),
            show_menu: false,
            menu_scroll: 0,
            menu_vmax: 0,
            menu_page: 0,
            persist_cfg: None,
            narrow: false,
            layout: Layout::default(),
            cache: (0..MAX_CACHED).map(|_| None).collect(),
            loaded: None,
            cache_ttl: cfg.cache_ttl,
            have_data: false,
            cached_at: 0,
            connecting: false,
            settle_until_ns: 0,
            layout_hint: None,
            connect_ns: 0,
            reconnect_at_ns: 0,
            backoff_ms: 0,
            last_frame_ns: 0,
            tty: false,
            slow_painted: false,
            pend_live: Vec::new(),
            prefill: None,
            fleet: None,
            show_fleet: false,
            want_connect: false,
            auth_err: None,
            prefill_ns: PREFILL_NS,
            live_n: 0,
            key_pend: Vec::with_capacity(input::KEY_PEND_MAX),
            key_pend_ns: 0,
            bg_known: false,
            scheme_reports: false,
            os_scheme: false,
            await_live: false,
            pv: panels::PanelState::new(),
            panel_show: [None; btop::BOX_COUNT],
            hits: Hits::default(),
            vscroll: 0,
            vmax: 0,
            vpage: 0,
            vscr: Screen::default(),
            procs_on_screen: false,
            press: None,
            scr_w: 0,
            scr_h: 0,
            frame_buf: Vec::new(),
        }
    }

    fn set_status(&mut self, args: fmt::Arguments) {
        // cut with "…" past STATUS_MAX bytes, so a long path cannot flood the line
        self.status = fmt_cut(STATUS_MAX, args);
    }

    // ------------------------------------------------------------ host cache

    /// Move the loaded host's state (directory, values, info, histories)
    /// into the cache, leaving the state empty.
    fn save_host(&mut self) {
        let Some(i) = self.loaded.take() else { return };
        if i >= MAX_CACHED || self.dir.names.is_empty() {
            return;
        }
        self.cache[i] = Some(Box::new(HostCache {
            saved: sys::now(),
            last_t: self.last_t,
            interval_s: self.interval_s,
            dir: std::mem::take(&mut self.dir),
            info: self.info.clone(),
            tracks: std::mem::take(&mut self.tracks),
            h_cpu: self.h_cpu.clone(),
            h_gpu: self.h_gpu.clone(),
            h_watts: self.h_watts.clone(),
            h_ram: self.h_ram.clone(),
            h_rx: self.h_rx.clone(),
            h_tx: self.h_tx.clone(),
            jobs: std::mem::take(&mut self.jobs.feed),
            agents: std::mem::take(&mut self.agents.raw),
            panels: self.pv.take_data(),
        }));
    }

    /// Restore host `i` from the cache if it is younger than the TTL;
    /// returns when it was saved (the start of the gap to prefill).
    fn restore_host(&mut self, i: usize) -> Option<i64> {
        let hc = self.cache.get_mut(i)?.take()?;
        if sys::now() - hc.saved > self.cache_ttl {
            return None;
        }
        let hc = *hc;
        self.dir = hc.dir;
        self.tracks = hc.tracks;
        self.info = hc.info;
        self.last_t = hc.last_t;
        self.interval_s = hc.interval_s;
        self.h_cpu = hc.h_cpu;
        self.h_gpu = hc.h_gpu;
        self.h_watts = hc.h_watts;
        self.h_ram = hc.h_ram;
        self.h_rx = hc.h_rx;
        self.h_tx = hc.h_tx;
        if hc.jobs.have() {
            self.jobs.restore(hc.jobs, hc.saved);
        }
        if !hc.agents.is_empty() {
            self.agents.restore(&hc.agents, hc.saved);
        }
        self.pv.restore_data(hc.panels);
        Some(hc.saved)
    }

    /// Swap the shown state to host_i: save the old host's, then restore the
    /// new one's from the cache (marked cached) or start empty (loading).
    /// Nothing of the previous host stays on screen. Returns the restored
    /// snapshot's time, if any.
    fn switch_state(&mut self) -> Option<i64> {
        let shown = self.info.get("host").is_some().then(|| self.box_opts(self.has_power()));
        self.save_host();
        self.jobs.reset();
        self.agents.reset();
        self.pv.reset();
        let since = self.restore_host(self.host_i);
        self.cached_at = since.unwrap_or(0);
        if since.is_none() {
            self.h_cpu.clear();
            self.h_gpu.iter_mut().for_each(Hist::clear);
            self.h_watts.clear();
            self.h_rx.clear();
            self.h_tx.clear();
            self.h_ram.clear();
            self.tracks.clear();
            // a fresh directory comes with the subscription
            self.dir.clear();
            self.info.set(b"");
            self.last_t = 0;
        }
        self.loaded = Some(self.host_i);
        self.z_dirty = true;
        self.have_data = since.is_some();
        self.connect_ns = sys::mono_ns();
        if since.is_none() {
            self.layout_hint = shown.or(self.layout_hint);
        }
        self.settle_until_ns = if since.is_none() { self.connect_ns + SETTLE_NS } else { 0 };
        self.slow_painted = false;
        self.status.clear();
        since
    }

    // ------------------------------------------------------------ connection

    /// Arm the next reconnection attempt; returns the wait in seconds.
    fn schedule_reconnect(&mut self) -> u64 {
        self.backoff_ms = if self.backoff_ms == 0 { 1000 } else { (self.backoff_ms * 2).min(10_000) };
        self.reconnect_at_ns = sys::mono_ns() + self.backoff_ms * 1_000_000;
        self.backoff_ms / 1000
    }

    fn conn_lost(&mut self, why: &str) {
        self.conn = None;
        let wait = self.schedule_reconnect();
        self.set_status(format_args!("daemon connection {why}; reconnecting in {wait}s (r now)"));
    }

    /// A connection attempt failed.
    fn connect_failed(&mut self) {
        let wait = self.schedule_reconnect();
        let h = self.hosts[self.host_i].clone();
        if self.host_i == 0 {
            self.start_local();
            let addr = if privacy() >= 1 { "this host" } else { &h.addr };
            self.set_status(format_args!("no daemon on {addr}: sampling locally, retrying in {wait}s"));
        } else if privacy() >= 1 {
            let name = self.host_name().into_owned();
            self.set_status(format_args!("cannot connect to {name}; retrying in {wait}s (r now)"));
        } else {
            self.set_status(format_args!("cannot connect to {} ({}); retrying in {wait}s (r now)", h.name, h.addr));
            if !self.have_data {
                self.info.set(b"");
                self.dir.clear();
            }
        }
    }

    /// The daemon refused to authenticate us: no automatic retries (they
    /// would only run into its rate limit); `r` tries again.
    fn auth_failed(&mut self, why: String) {
        self.conn = None;
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        let name = self.host_name().into_owned();
        self.set_status(format_args!("auth failed for {name}: {why} (r retries)"));
        if !self.have_data {
            self.info.set(b"");
            self.dir.clear();
        }
        self.auth_err = Some(why);
    }

    /// A retry after a lost or failed connection (the status line says so):
    /// keep saying it until data arrives, not a plain "loading…".
    fn is_retry(&self) -> bool {
        !self.status.is_empty() && self.loaded == Some(self.host_i)
    }

    /// Subscribe on a fresh connection.
    fn connected(&mut self, mut cn: Conn, retry: bool) {
        self.auth_err = None;
        self.reconnect_at_ns = 0;
        self.backoff_ms = 0;
        self.last_frame_ns = sys::mono_ns();
        self.local = None;
        let mut b = Vec::with_capacity(16);
        proto::simple(&mut b, proto::req::INFO);
        proto::simple(&mut b, proto::req::SUBSCRIBE);
        let _ = cn.send(&b);
        self.conn = Some(cn);
        self.status.clear();
        self.await_live = retry;
        if retry {
            let host = self.host_name().into_owned();
            self.set_status(format_args!("reconnected; waiting for data from {host}…"));
        }
        self.pend_live.clear();
    }

    /// Without a terminal (dump, tests): the whole connect sequence.
    fn connect_host(&mut self) {
        self.conn = None;
        let retry = self.is_retry();
        let since = self.switch_state();
        let (addr, token) = (self.hosts[self.host_i].addr.clone(), self.hosts[self.host_i].token.clone());
        self.auth_err = None;
        match crate::auth::open(&addr, &token, 3000) {
            Ok(cn) => {
                self.connected(cn, retry);
                self.start_prefill(since);
                // without a terminal nothing else runs meanwhile: wait for it
                let until = sys::mono_ns() + self.prefill_ns;
                while self.prefill.is_some() && sys::mono_ns() < until {
                    let Some(cn) = self.conn.as_mut() else { break };
                    match cn.fill(100) {
                        Ok(true) => {
                            self.drain_frames();
                        }
                        Ok(false) | Err(ConnError::Io(_)) | Err(ConnError::Corrupt) => break,
                        Err(_) => {}
                    }
                }
                self.end_prefill();
            }
            Err(ConnError::Auth(why)) => self.auth_failed(why),
            Err(_) => self.connect_failed(),
        }
    }

    fn apply_pend_live(&mut self) {
        if !self.pend_live.is_empty() {
            let p = std::mem::take(&mut self.pend_live);
            self.on_live(&p);
        }
    }

    fn start_local(&mut self) {
        if self.local.is_some() {
            return;
        }
        let mut reg = Registry::new();
        let Ok(col) = Collector::new(&mut reg) else { return };
        let mut l = Box::new(Local { reg, col, sample: Sample::new(), procs: crate::procs::Scanner::new(), procs_w: Default::default() });
        self.interval_s = self.cfg.interval;
        let mut ib = format!("host={}\nsource=local\n", sys::hostname());
        l.sample.reset(l.reg.count(), sys::now());
        l.col.sample(&mut l.reg, &mut l.sample);
        l.col.info(&mut ib);
        let _ = writeln!(ib, "procs={}", l.procs.keys_text());
        if let Some(p) = self.cfg.price_per_kwh {
            let _ = write!(ib, "price_per_kwh={p}\ncurrency={}\n", self.cfg.currency);
        }
        let _ = write!(ib, "baseline_watts={}\npsu_efficiency={}\n", self.cfg.baseline_watts, self.cfg.psu_efficiency);
        self.info.set(ib.as_bytes());
        self.local = Some(l);
    }

    fn local_sample(&mut self) {
        let Some(l) = self.local.as_mut() else { return };
        l.sample.reset(l.reg.count(), sys::now());
        l.col.sample(&mut l.reg, &mut l.sample);
        if self.dir.names.len() != l.reg.count() {
            self.dir.set_all(l.reg.list.iter().map(|s| (s.name.as_str(), s.scale)));
            self.tracks.sync(&self.dir.names);
        }
        for (slot, &v) in self.dir.vals.iter_mut().zip(&l.sample.vals) {
            *slot = v;
        }
        self.have_data = true;
        self.last_t = l.sample.t;
        self.live_n += 1;
        self.push_hist();
        self.local_panels();
    }

    /// Standalone mode: the process and sensors boxes from in-process readers.
    fn local_panels(&mut self) {
        let Some(l) = self.local.as_mut() else { return };
        if !self.pv.want_procs && !self.pv.want_sensors {
            return;
        }
        let cpu_w = self.dir.get("p.pkg").or_else(|| self.dir.get("p.apu.cpu"));
        let l = &mut **l;
        if self.pv.want_procs {
            l.procs_w.add(cpu_w);
        }
        self.pv.local_refresh(&mut l.procs, &mut l.procs_w, &mut l.col, &l.reg, &l.sample, cpu_w);
    }

    /// Whether the current host's directory advertises any power series.
    fn has_power(&self) -> bool {
        self.dir.names.iter().any(|n| {
            let b = n.as_bytes();
            n.starts_with("p.") || (b.len() > 3 && b[1].is_ascii_digit() && n.ends_with(".pw"))
        })
    }

    /// Which boxes the btop layout has for this host.
    fn box_opts(&self, has_power: bool) -> btop::Opts {
        btop::Opts {
            has_gpu: self.gpus().next().is_some(),
            has_power,
            procs: panels::supports_procs(&self.info),
            sensors: panels::supports_sensors(&self.info),
            show: self.panel_show,
        }
    }

    /// The boxes a placeholder ("connecting", "loading") is drawn with: the
    /// host's own once its info is known, else those shown before the
    /// switch, so the layout does not change when the data arrives.
    fn loading_layout(&self) -> btop::Opts {
        if self.info.get("host").is_some() {
            return self.box_opts(self.has_power());
        }
        let mut o = self.layout_hint.unwrap_or_default();
        o.show = self.panel_show;
        o
    }

    /// Whether the frame just drawn is complete: data, and the process and
    /// sensor rows of the boxes it shows; or a failure to report.
    fn settled(&self) -> bool {
        if self.local.is_some() || self.conn.is_none() && !self.connecting {
            return true;
        }
        self.have_data && (!self.pv.want_procs || self.pv.have_procs) && (!self.pv.want_sensors || self.pv.have_sensors)
    }

    /// Frames are being held back after a switch (see `settle_until_ns`).
    fn settling(&mut self) -> bool {
        if self.settle_until_ns != 0 && (sys::mono_ns() >= self.settle_until_ns || self.settled()) {
            self.settle_until_ns = 0;
        }
        self.settle_until_ns != 0
    }

    /// Toggle one of the 8 numbered btop boxes (`1`–`8`), keeping at least
    /// one box visible. Returns true when visibility changed.
    fn toggle_panel(&mut self, idx: usize) -> bool {
        if idx >= btop::BOX_COUNT || self.style != ViewStyle::Btop || self.show_jobs || self.show_agents || self.show_fleet {
            return false;
        }
        let kind = btop::kind_of(self.scr_w, self.scr_h);
        if kind == btop::Kind::Ticker {
            return false;
        }
        let o = self.box_opts(self.has_power());
        if !o.avail()[idx] {
            return false;
        }
        let vis = o.visible(kind);
        if vis[idx] {
            if vis.iter().filter(|&&v| v).count() <= 1 {
                return false;
            }
            self.panel_show[idx] = Some(false);
        } else {
            self.panel_show[idx] = Some(true);
        }
        if idx == btop::BOX_PROCS {
            self.pv.scroll = 0;
        }
        true
    }

    /// Fill in the history since the cached snapshot (or the whole graph
    /// width) once the host's info and directory have arrived: no waiting,
    /// the steps run as their frames come in (`drain_frames`). Live samples
    /// meanwhile are held so the history stays in time order.
    fn start_prefill(&mut self, since: Option<i64>) {
        self.prefill = Some(Prefill { since, sent: false, info: false, at_ns: sys::mono_ns() });
    }

    /// Send the history query once info and directory are in.
    fn prefill_step(&mut self) {
        let Some(pf) = self.prefill.as_ref() else { return };
        if pf.sent || !pf.info || self.dir.names.is_empty() {
            return;
        }
        let since = pf.since;
        let now = sys::now();
        let iv = self.interval_s as i64;
        let mut start = now - HIST as i64 * iv;
        if let Some(s0) = since {
            if now - s0 < iv {
                return self.end_prefill();
            }
            start = start.max(s0);
        }
        let mut b = Vec::new();
        proto::encode_query(&mut b, start, now, iv as u32, &self.graph_names());
        if self.conn.as_mut().is_none_or(|c| c.send(&b).is_err()) {
            return self.end_prefill();
        }
        if let Some(pf) = self.prefill.as_mut() {
            pf.sent = true;
        }
    }

    /// The history query's answer.
    fn prefill_answer(&mut self, ty: u8, payload: &[u8]) {
        if let Ok(f) = proto::decode_any(ty, payload) {
            for i in 0..f.nb as usize {
                let look = f.at(i);
                let d = self.derive(&look);
                self.push_derived(d);
                self.tracks.push(&look);
            }
            for di in 0..self.dir.names.len() {
                if self.dir.vals[di] != MISSING {
                    continue;
                }
                let Some(sr) = f.find(&self.dir.names[di]) else { continue };
                if let Some(v) = (0..f.nb as usize).rev().find_map(|k| sr.avg(k)) {
                    self.dir.vals[di] = (v * self.dir.scales[di] as f64).round() as i64;
                    self.have_data = true;
                }
            }
        }
        self.end_prefill();
    }

    /// Done (or given up): the held live sample follows the history.
    fn end_prefill(&mut self) {
        self.prefill = None;
        self.apply_pend_live();
    }

    fn drain_frames(&mut self) -> bool {
        let mut p = std::mem::take(&mut self.frame_buf);
        let mut now = false;
        while let Some(cn) = self.conn.as_mut() {
            let Ok(Some(ty)) = cn.poll_frame_into(&mut p) else { break };
            now |= ty != resp::LIVE || !self.have_data;
            match ty {
                resp::DIRECTORY => {
                    self.on_directory(&p);
                    self.prefill_step();
                }
                resp::LIVE if self.prefill.is_some() => self.pend_live = p.clone(),
                resp::LIVE => self.on_live(&p),
                resp::INFO => {
                    self.info.set(&p);
                    if let Some(pf) = self.prefill.as_mut() {
                        pf.info = true;
                        self.interval_s = self.info.num("interval").unwrap_or(1.0).clamp(1.0, 3600.0) as u32;
                        self.prefill_step();
                    }
                }
                resp::JOBS => self.jobs.on_jobs(&p),
                resp::AGENTS => self.agents.on_agents(&p),
                resp::RESULT | resp::COMPACT if self.prefill.as_ref().is_some_and(|pf| pf.sent) => self.prefill_answer(ty, &p),
                resp::RESULT | resp::COMPACT => self.on_result(ty, &p),
                // the history query failed: go on without it
                resp::ERR if self.prefill.as_ref().is_some_and(|pf| pf.sent) => self.end_prefill(),
                proto::resp::PROCS => self.pv.on_procs(&p),
                proto::resp::SENSORS => self.pv.on_sensors(&p),
                _ => {}
            }
        }
        self.frame_buf = p;
        now
    }

    fn on_directory(&mut self, p: &[u8]) {
        let _ = self.dir.on_directory(p);
        self.tracks.sync(&self.dir.names);
    }

    fn on_live(&mut self, p: &[u8]) {
        if let Ok(t) = self.dir.on_live(p) {
            self.last_t = t;
            self.have_data = true;
            self.live_n += 1;
            self.cached_at = 0;
            if self.await_live {
                self.await_live = false;
                self.status.clear();
            }
            self.push_hist();
        }
    }

    fn push_hist(&mut self) {
        let look = |n: &str| self.dir.get(n);
        let d = self.derive(&look);
        self.push_derived(d);
        self.tracks.push_dir(&self.dir);
    }

    fn push_derived(&mut self, d: Derived) {
        self.h_cpu.push(d.cpu);
        for (h, g) in self.h_gpu.iter_mut().zip(d.gpu) {
            h.push(g);
        }
        self.h_watts.push(d.watts);
        self.h_ram.push(d.ram);
        self.h_rx.push(d.rx);
        self.h_tx.push(d.tx);
    }

    // ------------------------------------------------------------ derivations

    fn gpus(&self) -> impl Iterator<Item = Gpu<'_>> {
        gpus_of(&self.info)
    }

    fn iface_kind(&self, ifname: &str) -> &str {
        self.info.get2("if.", ifname).unwrap_or("")
    }

    /// Series needed for graphs (history queries).
    fn graph_names(&self) -> Vec<&str> {
        const FIXED: [&str; 16] = [
            "cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram",
            "p.display", "p.wall",
        ];
        const MAX: usize = 512;
        let mut v: Vec<&str> = FIXED.to_vec();
        for name in &self.dir.names {
            if v.len() >= MAX {
                break;
            }
            let b = name.as_bytes();
            let is_gpu = b.len() > 2 && matches!(b[0], b'g' | b'a' | b'm' | b'v') && b[1].is_ascii_digit() && (name.ends_with(".u") || name.ends_with(".pw"));
            let is_net = name.starts_with("n.") && (name.ends_with(".rx") || name.ends_with(".tx"));
            if is_gpu || is_net {
                v.push(name);
            }
        }
        for name in &self.tracks.names {
            if v.len() >= MAX {
                break;
            }
            v.push(name);
        }
        v
    }

    /// Derived values from a lookup (current values or one history bucket).
    fn derive(&self, look: Look) -> Derived {
        let mut d = Derived { cpu: look("cpu"), ..Derived::default() };
        if let (Some(u), Some(t)) = (look("mem.used"), look("mem.total"))
            && t > 0.0
        {
            d.ram = Some(100.0 * u / t);
        }
        for (i, g) in self.gpus().enumerate() {
            d.gpu[i] = look(&sf!(32, "{}.u", g.prefix));
        }
        d.watts = self.power(look).total;
        if let Some((rx, tx)) = phys_net(&self.info, &self.dir.names, look) {
            d.rx = Some(rx);
            d.tx = Some(tx);
        }
        d
    }

    /// Traffic of the tailnet interfaces in B/s (down, up), None without one.
    fn vpn_rates(&self) -> Option<(f64, f64)> {
        let (mut rx, mut tx) = (None::<f64>, None::<f64>);
        for name in &self.dir.names {
            if !name.starts_with("n.") || name.len() < 6 {
                continue;
            }
            let is_rx = name.ends_with(".rx");
            if !is_rx && !name.ends_with(".tx") {
                continue;
            }
            if self.iface_kind(&name[2..name.len() - 3]) != "tailscale" {
                continue;
            }
            let v = self.dir.get(name).unwrap_or(0.0) * 1024.0;
            let sum = if is_rx { &mut rx } else { &mut tx };
            *sum = Some(sum.unwrap_or(0.0) + v);
        }
        (rx.is_some() || tx.is_some()).then(|| (rx.unwrap_or(0.0), tx.unwrap_or(0.0)))
    }

    /// The cost line under the power parts: the zoom window's energy and
    /// cost, or the cost per hour and day at the wall (a smart plug, the
    /// whole Mac, or estimated from the total). None without a price.
    fn cost_line(&self, pw: &Power) -> Option<SBuf<128>> {
        let price = self.info.num("price_per_kwh")?;
        let cur = self.info.get("currency").unwrap_or("$");
        if self.zoomed() {
            let kwh = self.z.kwh;
            return Some(sf!(128, "{} window: {kwh:.2} kWh = {cur}{:.2} ({cur}{price:.2}/kWh)", self.mode.name(), kwh * price));
        }
        let t = pw.total?;
        let plug = self.dir.get("p.wall");
        let whole = pw.label == "whole Mac";
        let base = self.info.num("baseline_watts").unwrap_or(30.0);
        let eff = self.info.num("psu_efficiency").unwrap_or(0.9);
        let wall = plug.unwrap_or(if whole { t } else { (t + base) / eff });
        let approx = if plug.is_some() || whole { "" } else { "≈" };
        let tag = if plug.is_some() {
            " wall"
        } else if whole {
            ""
        } else {
            " wall est."
        };
        Some(sf!(128, "{cur}{:.3}/h · {cur}{:.2}/day at {approx}{wall:.0}W{tag}", wall / 1000.0 * price, wall * 24.0 / 1000.0 * price))
    }

    fn power(&self, look: Look) -> Power<'_> {
        power_of(&self.info, look)
    }

    // ------------------------------------------------------------ zoom queries

    fn refresh_zoom(&mut self, width: usize, scr_w: usize) {
        self.z_dirty = false;
        self.z_last_ns = sys::mono_ns();
        if self.conn.is_none() {
            self.z.n = 0;
            self.set_status(format_args!("history needs the daemon (bedside daemon)"));
            return;
        }
        let span = self.mode.span();
        let end = sys::now() - self.offset;
        // braille graphs show two samples per cell
        let want = if self.style == ViewStyle::Btop { 2 * scr_w } else { width };
        let nb = want.clamp(8, ZMAX) as i64;
        let step = (span / nb).max(1) as u32;
        let mut b = Vec::new();
        proto::encode_query(&mut b, end - span, end, step, &self.graph_names());
        // the answer arrives through drain_frames -> on_result
        if let Some(cn) = self.conn.as_mut() {
            let _ = cn.send(&b);
        }
    }

    fn on_result(&mut self, ty: u8, payload: &[u8]) {
        let Ok(f) = proto::decode_any(ty, payload) else { return };
        let mut z = std::mem::take(&mut self.z);
        let n = (f.nb as usize).min(ZMAX);
        z.n = n;
        z.start = f.start;
        z.end = f.start.saturating_add((f.nb as i64).saturating_mul(f.step as i64));
        z.tier.clear();
        z.tier.push_str(&f.tier);
        let to = |x: Option<f64>| x.map_or(f32::NAN, |v| v as f32);
        let mut kwh = 0.0;
        for i in 0..n {
            let d = self.derive(&f.at(i));
            z.cpu[i] = to(d.cpu);
            for g in 0..MAX_GPUS {
                z.gpu[g][i] = to(d.gpu[g]);
            }
            z.watts[i] = to(d.watts);
            z.ram[i] = to(d.ram);
            z.rx[i] = to(d.rx);
            z.tx[i] = to(d.tx);
            if let Some(w) = d.watts {
                kwh += w * f.step as f64 / 3.6e6;
            }
        }
        z.kwh = kwh;
        self.z = z;
        for (name, zv) in self.tracks.names.iter().zip(self.tracks.z.iter_mut()) {
            zv.clear();
            let Some(sr) = f.find(name) else { continue };
            zv.extend((0..n).map(|i| to(sr.avg(i))));
        }
    }

    fn zoomed(&self) -> bool {
        self.mode != Mode::Live && self.z.n > 0
    }

    // ------------------------------------------------------------ keys

    fn is_local_host(&self) -> bool {
        self.local.is_some() || self.hosts.get(self.host_i).is_some_and(|h| sys::is_socket_path(&h.addr))
    }

    fn cycle_net_iface(&mut self) {
        let mut ifaces: Vec<String> = Vec::new();
        for kind_pass in 0..2 {
            for name in &self.dir.names {
                let Some(ifn) = name.strip_prefix("n.").and_then(|x| x.strip_suffix(".rx")) else { continue };
                let k = self.iface_kind(ifn);
                let ok = if kind_pass == 0 { matches!(k, "ether" | "wifi") } else { k == "tailscale" };
                if ok && !ifaces.iter().any(|x| x == ifn) {
                    ifaces.push(ifn.to_string());
                }
            }
        }
        if ifaces.is_empty() {
            self.net_iface = None;
            return;
        }
        self.net_iface = match self.net_iface.as_deref() {
            None => Some(ifaces[0].clone()),
            Some(cur) => match ifaces.iter().position(|x| x == cur) {
                Some(i) if i + 1 < ifaces.len() => Some(ifaces[i + 1].clone()),
                _ => None,
            },
        };
    }

    fn apply_preset(&mut self, p: u8) {
        self.panel_show = match p {
            0 => [None; btop::BOX_COUNT],
            1 => [Some(true), Some(false), Some(false), Some(false), Some(false), Some(true), Some(false), Some(false)],
            _ => [Some(true), Some(true), Some(true), Some(true), Some(true), Some(false), Some(false), Some(true)],
        };
        self.vscroll = 0;
    }

    fn toggle_help_opt(&mut self) {
        match self.help_sel {
            0 => btheme::update_opts(|o| o.graph_symbol = o.graph_symbol.next()),
            1 => btheme::update_opts(|o| o.low_color = !o.low_color),
            2 => btheme::update_opts(|o| o.temp_scale = o.temp_scale.next()),
            3 => btheme::update_opts(|o| o.base_10_sizes = !o.base_10_sizes),
            4 => btheme::update_opts(|o| o.rounded = !o.rounded),
            5 => btheme::update_opts(|o| o.background = !o.background),
            6 => btheme::update_opts(|o| o.cpu_upper = o.cpu_upper.next()),
            7 => btheme::update_opts(|o| o.cpu_lower = o.cpu_lower.next()),
            8 => btheme::update_opts(|o| o.single_graph = !o.single_graph),
            9 => {
                self.disk_io_mode = !self.disk_io_mode;
                let on = self.disk_io_mode;
                btheme::update_opts(|o| o.io_mode = on);
            }
            10 => btheme::update_opts(|o| o.vim_keys = !o.vim_keys),
            11 => btheme::update_opts(|o| o.update_ms = btheme::next_update_ms(o.update_ms)),
            // picking a palette stops following btop's: the palette and the
            // flag are saved as they are after the switch
            12 => {
                btheme::next_preset();
                self.sync_btop_opts();
            }
            13 => btheme::update_opts(|o| o.proc_per_core = !o.proc_per_core),
            14 => {
                btheme::set_follow(!btheme::following());
                self.sync_btop_opts();
            }
            15 => {
                btheme::update_opts(|o| o.rate_skip = btheme::next_rate_skip(o.rate_skip));
                self.agents.last_req_ns = 0;
            }
            _ => return,
        }
        self.persist_btop_opts();
    }

    /// The options `State` keeps its own copy of, after the options were
    /// reloaded (following btop turned on or off, btop.conf edited).
    fn sync_btop_opts(&mut self) {
        let o = btheme::opts();
        self.net_sync = o.net_sync;
        self.disk_io_mode = o.io_mode;
        self.net_iface = btheme::with_text(|t| (!t.net_iface.is_empty()).then(|| t.net_iface.clone()));
        self.layout.valid = false;
    }

    /// `C`: process CPU% of one core (can exceed 100) or of the whole machine.
    fn toggle_proc_per_core(&mut self) {
        btheme::update_opts(|o| o.proc_per_core = !o.proc_per_core);
        self.persist_btop_opts();
        self.set_status(format_args!("process CPU%: {}", if btheme::opts().proc_per_core { "of one core" } else { "of all cores" }));
    }

    fn persist_btop_opts(&mut self) {
        let Some(dst) = self.persist_cfg.as_ref() else { return };
        if let Err(e) = btheme::save_current(dst) {
            self.set_status(format_args!("save failed: {e}"));
        }
    }

    fn save_btop_config(&mut self) {
        let dst = self.persist_cfg.clone().unwrap_or_else(crate::config::default_path);
        match btheme::save_current(&dst) {
            Ok(()) => self.set_status(format_args!("saved [btop] and [theme] to {}", dst.display())),
            Err(e) => self.set_status(format_args!("save failed: {e}")),
        }
    }

    /// A key while typing a custom period (`D`).
    fn on_days_key(&mut self, k: u8) {
        let Some((agents, buf)) = self.days_prompt.as_mut() else { return };
        let agents = *agents;
        match k {
            b'0'..=b'9' if buf.len() < 4 => buf.push(k as char),
            8 | 127 => {
                buf.pop();
            }
            b'\r' | b'\n' => {
                let days = buf.parse::<u16>().unwrap_or(0);
                self.days_prompt = None;
                if !(1..=btheme::MAX_DAYS).contains(&days) {
                    self.set_status(format_args!("a period of 1 to {} days", btheme::MAX_DAYS));
                    return;
                }
                if agents {
                    btheme::update_opts(|o| o.agent_days = days);
                    self.agents.want_custom();
                    self.agents.last_req_ns = 0;
                    if let Some(f) = self.fleet.as_mut() {
                        f.agents.want_custom();
                        f.ask_sub_now();
                    }
                } else {
                    btheme::update_opts(|o| o.job_days = days);
                    self.jobs.want_custom();
                    self.jobs.last_req_ns = 0;
                    if let Some(f) = self.fleet.as_mut() {
                        f.jobs.want_custom();
                        f.ask_sub_now();
                    }
                }
                self.persist_btop_opts();
                self.set_status(format_args!("{} over the last {days} days", if agents { "agent totals" } else { "jobs" }));
            }
            0x1b => self.days_prompt = None,
            _ => {}
        }
    }

    /// The config file the storage page edits: the one this TUI loaded.
    fn storage_cfg_path(&self) -> Option<std::path::PathBuf> {
        self.persist_cfg.clone()
    }

    /// Open the storage page: on the local host, with the settings in the
    /// config file now, and figures measured here if the daemon sends none.
    fn open_storage(&mut self) {
        self.show_help = false;
        self.show_storage = true;
        let mut v = storageview::View { sel: self.storage.sel, ..storageview::View::default() };
        if self.is_local_host() {
            let st = match self.storage_cfg_path() {
                Some(p) if p.exists() => match crate::config::load_storage(&p) {
                    Ok(st) => Some(st),
                    Err(e) => {
                        v.msg = format!("cannot edit: {e}");
                        None
                    }
                },
                Some(_) => Some(crate::config::Storage::of(&Config::default())),
                None => {
                    v.msg = "no config file to edit (read-only)".into();
                    None
                }
            };
            v.base = st;
            v.edit = st;
            if storageview::from_info(|k| self.info.get(k).map(str::to_string)).is_none() {
                let c = self.cfg;
                v.local_use = Some(crate::budget::usage(&c.data_dir, &c.tiers, c.jobs_retention, &c.budgets, sys::now()));
            }
        }
        self.storage = v;
        self.info_refresh_soon();
    }

    /// Ask the connected daemon for its info again (the storage figures).
    fn info_refresh_soon(&mut self) {
        if let Some(c) = self.conn.as_mut() {
            let mut b = Vec::with_capacity(8);
            proto::simple(&mut b, proto::req::INFO);
            let _ = c.send(&b);
        }
    }

    fn storage_step(&mut self, dir: i32) {
        if !self.is_local_host() {
            self.storage.msg = "read-only: remote hosts are set in their own config".into();
            return;
        }
        if self.storage.step(dir) {
            self.storage.msg.clear();
        }
    }

    /// Write the changed settings into the config file and ask the local
    /// daemon to reload them (local socket or pipe only).
    fn storage_save(&mut self) {
        let (Some(base), Some(edit), Some(path)) = (self.storage.base, self.storage.edit, self.storage_cfg_path()) else { return };
        if !self.is_local_host() || base == edit {
            return;
        }
        if let Err(e) = crate::config::save_storage(&path, &base, &edit) {
            self.storage.msg = format!("save failed: {e}");
            return;
        }
        self.storage.base = Some(edit);
        let addr = match self.hosts.get(self.host_i) {
            Some(h) if sys::is_socket_path(&h.addr) => h.addr.clone(),
            _ => self.cfg.socket.clone(),
        };
        let mut b = Vec::new();
        proto::simple(&mut b, proto::req::RELOAD);
        let r = Conn::open(&addr).map_err(ConnError::Io).and_then(|mut c| c.request(&b, resp::RELOADED, 3000));
        self.storage.msg = match r {
            Ok(_) => format!("saved to {}; the daemon reloaded it", path.display()),
            Err(e) => format!("saved to {}; daemon not reached ({e}): applies when it starts", path.display()),
        };
        // the daemon's info has the new figures within a minute; ask now
        self.info_refresh_soon();
    }

    fn on_esc(&mut self) -> bool {
        if self.days_prompt.take().is_some() {
            return true;
        }
        if self.show_menu {
            self.show_menu = false;
            return true;
        }
        if self.show_storage {
            self.show_storage = false;
            return true;
        }
        if self.show_help {
            self.show_help = false;
            return true;
        }
        if self.pv.want_procs && !self.show_jobs && !self.show_agents && !self.show_fleet {
            return self.pv.on_esc();
        }
        false
    }

    /// A lone ESC held longer than a sequence takes to arrive was typed:
    /// act on it now. True when the screen needs a redraw.
    fn take_lone_esc(&mut self) -> bool {
        if self.key_pend == [0x1b] && sys::mono_ns().saturating_sub(self.key_pend_ns) > input::ESC_JOIN_NS {
            self.key_pend.clear();
            return self.on_esc();
        }
        false
    }

    /// Returns true when the screen needs a redraw.
    fn on_keys(&mut self, keys_in: &[u8]) -> bool {
        // a lone ESC held from a read long ago was typed: drop it, so the
        // next key is not read as alt+key
        let mut changed = self.take_lone_esc();
        // a sequence cut by the previous read comes first
        let joined: Vec<u8>;
        let keys: &[u8] = if self.key_pend.is_empty() {
            keys_in
        } else {
            let n = keys_in.len().min(input::KEY_PEND_MAX + input::READ_MAX - self.key_pend.len());
            let mut j = std::mem::take(&mut self.key_pend);
            j.extend_from_slice(&keys_in[..n]);
            joined = j;
            self.key_pend = Vec::with_capacity(input::KEY_PEND_MAX);
            &joined
        };
        let mut i = 0;
        while i < keys.len() {
            // a read that ends in ESC may have cut a sequence (a burst of
            // wheel reports): keep the ESC for the next read, which joins it
            // if it comes at once (a typed ESC does nothing either way)
            if keys[i] == 0x1b && i + 1 == keys.len() {
                self.key_pend.clear();
                self.key_pend.push(0x1b);
                self.key_pend_ns = sys::mono_ns();
                break;
            }
            let (pk, len) = input::parse_key(&keys[i..]);
            let k = match pk {
                Key::Byte(b) => b,
                Key::Mouse(m) => {
                    i += len;
                    changed |= self.on_mouse(m);
                    continue;
                }
                Key::Incomplete => {
                    // wait for the rest (terminals write a sequence at once,
                    // so this is a read boundary, not a typed ESC)
                    if len <= input::KEY_PEND_MAX {
                        self.key_pend.clear();
                        self.key_pend.extend_from_slice(&keys[i..i + len]);
                        break;
                    }
                    // longer than any sequence or reply a terminal sends:
                    // a stray ESC [, ESC O or ESC ] (alt+[) before typed
                    // keys. Drop the introducer, not the keys after it.
                    i += 2;
                    continue;
                }
                Key::Ignored => {
                    i += len;
                    continue;
                }
                Key::Osc(p) => {
                    i += len;
                    if let Some(light) = btheme::osc11_light(p) {
                        self.bg_known = true;
                        changed |= btheme::set_light(light);
                    }
                    continue;
                }
                Key::Csi { params, fin } if btheme::scheme_report_light(params, fin).is_some() => {
                    i += len;
                    self.scheme_reports = true;
                    // a terminal that hides its background (Rex) may call
                    // itself dark while it draws light: macOS knows better
                    if !(self.os_scheme && !self.bg_known) {
                        changed |= btheme::scheme_report_light(params, fin).is_some_and(btheme::set_light);
                    }
                    continue;
                }
                Key::Csi { .. } | Key::Ss3(_) => {
                    i += len;
                    changed |= self.on_sequence(pk);
                    continue;
                }
            };
            i += len;
            // the storage page captures keys while open
            if self.show_storage {
                match k {
                    b'q' | b'Q' | b'S' | b'?' => self.show_storage = false,
                    3 => self.quit = true,
                    b'j' => self.storage.select(1),
                    b'k' => self.storage.select(-1),
                    b'+' | b'=' | b'l' | b' ' => self.storage_step(1),
                    b'-' | b'_' | b'h' => self.storage_step(-1),
                    b'\r' | b'\n' | b'w' | b'W' => self.storage_save(),
                    _ => continue,
                }
                changed = true;
                continue;
            }
            // `?` help & live options modal captures keys while open
            if self.show_help {
                match k {
                    b'?' | b'q' | b'Q' => self.show_help = false,
                    3 => self.quit = true,
                    b'j' => self.help_sel = (self.help_sel + 1) % btop::HELP_OPT_COUNT,
                    b'k' => self.help_sel = (self.help_sel + btop::HELP_OPT_COUNT - 1) % btop::HELP_OPT_COUNT,
                    b'\r' | b'\n' | b' ' => self.toggle_help_opt(),
                    b'0' => self.apply_preset(0),
                    b'1' => self.apply_preset(1),
                    b'2' => self.apply_preset(2),
                    b'b' | b'B' => {
                        self.style = if self.style == ViewStyle::Classic { ViewStyle::Btop } else { ViewStyle::Classic };
                        self.layout.valid = false;
                        self.show_help = false;
                    }
                    b'p' | b'P' => {
                        set_privacy((privacy() + 1) % 3);
                        self.layout.valid = false;
                    }
                    b'W' | b'w' => self.save_btop_config(),
                    b'S' => self.open_storage(),
                    _ => continue,
                }
                changed = true;
                continue;
            }
            if self.show_menu && matches!(k, b'f' | b'F' | b'\t' | b'j' | b'J' | b'a' | b'A' | b'b' | b'B' | b'?' | b'L') {
                self.show_menu = false;
            }
            // typing a custom period: digits, backspace, Enter, Esc
            if self.days_prompt.is_some() {
                self.on_days_key(k);
                changed = true;
                continue;
            }
            // D: a custom period of the agents' totals or the jobs' history
            if k == b'D' && (self.show_agents || self.show_jobs) && !self.show_help && !self.show_storage {
                let o = btheme::opts();
                let d = if self.show_agents { o.agent_days } else { o.job_days };
                self.days_prompt = Some((self.show_agents, if d > 0 { d.to_string() } else { String::new() }));
                changed = true;
                continue;
            }
            // i: which token kinds the agents' rates count (saved like the
            // other options; asked for again at once)
            if self.show_agents && k == b'i' {
                btheme::update_opts(|o| o.rate_skip = btheme::next_rate_skip(o.rate_skip));
                self.persist_btop_opts();
                self.agents.last_req_ns = 0;
                if let Some(f) = self.fleet.as_mut() {
                    f.ask_sub_now();
                }
                self.set_status(format_args!("tokens/min counts: {}", btheme::rate_kinds(btheme::opts().rate_skip).replace(',', ", ")));
                changed = true;
                continue;
            }
            // d: the jobs view's period (24 h of jobs, totals by label)
            if self.show_jobs && !self.show_help && !self.show_storage {
                if !self.show_fleet && self.jobs.on_key(k) {
                    changed = true;
                    continue;
                }
                if self.show_fleet
                    && let Some(f) = self.fleet.as_mut()
                    && f.jobs.on_key(k)
                {
                    f.ask_sub_now();
                    changed = true;
                    continue;
                }
            }
            // process box interactive keys (only while shown and not in overlay)
            if self.show_agents && !self.show_fleet && self.agents.on_key(k) {
                changed = true;
                continue;
            }
            if self.show_agents
                && self.show_fleet
                && let Some(f) = self.fleet.as_mut()
                && f.agents.on_key(k)
            {
                changed = true;
                continue;
            }
            if self.pv.want_procs && !self.show_jobs && !self.show_agents && !self.show_fleet {
                // step 2 of a process action: y runs it, any other key cancels
                if let Some((kpid, act)) = self.pv.kill_confirm {
                    self.pv.kill_confirm = None;
                    if (k == b'y' || k == b'Y') && self.is_local_host() && kpid > 1 {
                        match crate::procs::act(kpid, act) {
                            Ok(m) | Err(m) => self.set_status(format_args!("{m}")),
                        }
                        self.pv.p_req_ns = 0;
                        self.pv.insp = None;
                    }
                    changed = true;
                    continue;
                }
                // step 1 from the signal menu: pick a signal (1-6) or renice (+/-)
                if let Some(mpid) = self.pv.sig_menu {
                    self.pv.sig_menu = None;
                    if let Some(act) = crate::procs::PAction::from_menu_key(k)
                        && self.is_local_host()
                    {
                        self.pv.kill_confirm = Some((mpid, act));
                    }
                    changed = true;
                    continue;
                }
                if (k == b'K' || k == b'X') && !self.pv.filter_edit {
                    if let Some(pid) = self.pv.selected_pid {
                        if self.is_local_host() {
                            if k == b'K' {
                                self.pv.kill_confirm = Some((pid, crate::procs::PAction::Signal(crate::procs::TERM.0, crate::procs::TERM.1)));
                            } else {
                                self.pv.sig_menu = Some(pid);
                            }
                        } else {
                            self.set_status(format_args!("signals are local-host only (remote hosts are read-only)"));
                        }
                        changed = true;
                        continue;
                    }
                }
                if k == b'C' && !self.pv.filter_edit {
                    self.toggle_proc_per_core();
                    changed = true;
                    continue;
                }
                if btheme::opts().vim_keys && !self.pv.filter_edit && self.procs_on_screen && matches!(k, b'j' | b'k') {
                    changed |= self.nav(if k == b'k' { Nav::Up } else { Nav::Down }, false);
                    continue;
                }
                if self.pv.on_key(k, &self.info) {
                    changed = true;
                    continue;
                }
            }
            match k {
                b'?' => self.show_help = true,
                b'q' | b'Q' | 3 => self.quit = true,
                b'\t' => self.next_host(),
                // + zooms in (shorter span), - zooms out (longer span)
                b'+' | b'=' | b'z' => self.zoom(-1),
                b'-' | b'_' | b'Z' => self.zoom(1),
                b'h' => self.scroll(1),
                b'l' => self.scroll(-1),
                b'L' | b'g' => {
                    self.mode = Mode::Live;
                    self.offset = 0;
                }
                b'j' | b'J' => {
                    self.show_jobs = !self.show_jobs;
                    self.show_agents = false;
                    self.jobs.last_req_ns = 0;
                }
                b'a' | b'A' => {
                    self.show_agents = !self.show_agents;
                    self.show_jobs = false;
                    self.agents.last_req_ns = 0;
                }
                b'r' => {
                    self.backoff_ms = 0;
                    self.reconnect_at_ns = 0;
                    self.want_connect = true;
                }
                b'b' | b'B' => {
                    self.style = if self.style == ViewStyle::Classic { ViewStyle::Btop } else { ViewStyle::Classic };
                    self.layout.valid = false;
                    if self.mode != Mode::Live {
                        self.z_dirty = true;
                    }
                }
                b's' | b'S' => {
                    self.net_sync = !self.net_sync;
                    let on = self.net_sync;
                    btheme::update_opts(|o| o.net_sync = on);
                    self.persist_btop_opts();
                }
                b'i' => self.cycle_net_iface(),
                b'I' => {
                    self.disk_io_mode = !self.disk_io_mode;
                    let on = self.disk_io_mode;
                    btheme::update_opts(|o| o.io_mode = on);
                    self.persist_btop_opts();
                }
                b'f' | b'F' => self.toggle_fleet(),
                b'p' | b'P' => {
                    set_privacy((privacy() + 1) % 3);
                    self.layout.valid = false;
                }
                b'0' if self.show_menu => self.apply_preset(0),
                b'1'..=b'9' => {
                    let idx = (k - b'1') as usize;
                    if self.show_fleet {
                        if idx < self.hosts.len() {
                            self.toggle_fleet();
                            if idx != self.host_i {
                                self.host_i = idx;
                                self.want_connect = true;
                            }
                        } else {
                            continue;
                        }
                    } else if !self.toggle_panel(idx) {
                        continue;
                    }
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }

    /// Arrows, shift-tab, page keys and Home/End; every other complete
    /// sequence (F1, F2, modified arrows, ...) is ignored rather than read
    /// as its bytes.
    fn on_sequence(&mut self, key: Key) -> bool {
        let (a, params, csi): (u8, &[u8], bool) = match key {
            Key::Csi { params, fin } => (fin, params, true),
            Key::Ss3(f) => (f, b"", false), // application cursor keys: ESC O C
            _ => return false,
        };
        if params.is_empty() {
            if self.show_storage {
                match a {
                    b'A' => self.storage.select(-1),
                    b'B' => self.storage.select(1),
                    b'C' => self.storage_step(1),
                    b'D' => self.storage_step(-1),
                    _ => return false,
                }
                return true;
            }
            if self.show_help {
                match a {
                    b'A' => self.help_sel = (self.help_sel + btop::HELP_OPT_COUNT - 1) % btop::HELP_OPT_COUNT,
                    b'B' => self.help_sel = (self.help_sel + 1) % btop::HELP_OPT_COUNT,
                    b'C' | b'D' => self.toggle_help_opt(),
                    _ => return false,
                }
                return true;
            }
            match a {
                b'D' => self.scroll(1),
                b'C' => self.scroll(-1),
                b'Z' if csi => self.prev_host(),
                b'A' => return self.nav(Nav::Up, false),
                b'B' => return self.nav(Nav::Down, false),
                b'H' => return self.nav(Nav::Home, true),
                b'F' => return self.nav(Nav::End, true),
                _ => return false,
            }
            return true;
        }
        if !csi {
            return false;
        }
        // shift+arrows and shift+PgUp/PgDn: the page, never the process list
        if params == b"1;2" && (a == b'A' || a == b'B') {
            return self.nav(if a == b'A' { Nav::Up } else { Nav::Down }, true);
        }
        if a != b'~' {
            return false;
        }
        match params {
            b"5" => self.nav(Nav::PageUp, false),
            b"6" => self.nav(Nav::PageDown, false),
            b"5;2" => self.nav(Nav::PageUp, true),
            b"6;2" => self.nav(Nav::PageDown, true),
            b"1" | b"7" => self.nav(Nav::Home, true),
            b"4" | b"8" => self.nav(Nav::End, true),
            _ => false,
        }
    }

    /// Scrolling by keys, wheel, swipe or a "more" count. The fleet view
    /// scrolls by card rows. The host view: the process list when its box is
    /// on screen (unless `page`), else the page when it is taller than the
    /// window; at either end of the list, the page goes on (as nested scroll
    /// areas do in a browser). True when something moved.
    fn nav(&mut self, n: Nav, page: bool) -> bool {
        if self.show_menu {
            if self.menu_vmax == 0 {
                return false;
            }
            let step = match n {
                Nav::Up | Nav::Down => 1,
                Nav::PageUp | Nav::PageDown => self.menu_page.saturating_sub(2).max(3),
                Nav::Home | Nav::End => self.menu_vmax,
            };
            let old = self.menu_scroll;
            self.menu_scroll = match n {
                Nav::Up | Nav::PageUp | Nav::Home => self.menu_scroll.saturating_sub(step),
                Nav::Down | Nav::PageDown | Nav::End => (self.menu_scroll + step).min(self.menu_vmax),
            };
            return self.menu_scroll != old;
        }
        if self.show_jobs || self.show_agents {
            let fleet = if self.show_fleet { self.fleet.as_deref_mut() } else { None };
            return match fleet {
                Some(f) if self.show_agents => f.agents.scroll.nav(n),
                Some(f) => f.jobs.scroll.nav(n),
                None if self.show_agents => self.agents.scroll.nav(n),
                None => self.jobs.scroll.nav(n),
            };
        }
        if self.show_fleet {
            let Some(f) = self.fleet.as_mut() else { return false };
            let g = f.grid;
            if !g.scrolls() {
                return false;
            }
            let step = match n {
                Nav::Up | Nav::Down => 1,
                Nav::PageUp | Nav::PageDown => g.vis.max(2) - 1,
                Nav::Home | Nav::End => g.rows,
            };
            let old = f.scroll;
            f.scroll = match n {
                Nav::Up | Nav::PageUp | Nav::Home => f.scroll.saturating_sub(step),
                Nav::Down | Nav::PageDown | Nav::End => (f.scroll + step).min(g.max_first()),
            };
            return f.scroll != old;
        }
        if !page && self.pv.want_procs && self.procs_on_screen && n != Nav::Home && n != Nav::End {
            let before = self.pv.scroll;
            let pstep: isize = match n {
                Nav::Up | Nav::Down => 1,
                _ => (self.pv.visible.max(2) - 1) as isize,
            };
            self.pv.scroll_by(if n == Nav::Up || n == Nav::PageUp { -pstep } else { pstep });
            if self.pv.scroll != before || self.vmax == 0 {
                return true;
            }
        }
        if self.vmax == 0 {
            return false;
        }
        let step = match n {
            Nav::Up | Nav::Down => 1,
            Nav::PageUp | Nav::PageDown => self.vpage.max(2) - 1,
            Nav::Home | Nav::End => self.vmax,
        };
        let old = self.vscroll;
        self.vscroll = match n {
            Nav::Up | Nav::PageUp | Nav::Home => self.vscroll.saturating_sub(step),
            Nav::Down | Nav::PageDown | Nav::End => (self.vscroll + step).min(self.vmax),
        };
        self.vscroll != old
    }

    /// Wheel (and phone swipes, which arrive as wheel events): over the
    /// process list it scrolls the list, elsewhere the page or the fleet. A
    /// left click acts on release where it was pressed; a press that moves
    /// is a drag, which scrolls like a swipe (finger up = down).
    fn on_mouse(&mut self, m: Mouse) -> bool {
        match m.ev {
            Ev::WheelUp | Ev::WheelDown => {
                let up = m.ev == Ev::WheelUp;
                let dir = if up { Nav::Up } else { Nav::Down };
                if self.show_fleet {
                    return self.nav(dir, false);
                }
                let on_procs = matches!(self.hits.at(m.x, m.y), Some(Act::Procs | Act::ProcRow(_)));
                let mut moved = false;
                for _ in 0..input::WHEEL_LINES {
                    moved |= self.nav(dir, !on_procs);
                }
                moved
            }
            Ev::Press => {
                if m.button != 0 {
                    return false;
                }
                self.press = Some(Press { last_y: m.y, moved: false, acc: 0, target: self.hits.at(m.x, m.y) });
                false
            }
            Ev::Drag => {
                let Some(mut p) = self.press else { return false };
                if m.button != 0 || m.y == p.last_y {
                    return false;
                }
                let d = p.last_y as isize - m.y as isize;
                p.last_y = m.y;
                p.moved = true;
                let r = self.drag_by(d, &mut p);
                self.press = Some(p);
                r
            }
            Ev::Release => {
                let Some(p) = self.press.take() else { return false };
                if p.moved {
                    return false;
                }
                // a click: pressed and released on the same target
                let Some(t) = p.target else { return false };
                if self.hits.at(m.x, m.y) != Some(t) {
                    return false;
                }
                self.act(t)
            }
            Ev::Move | Ev::Other => false,
        }
    }

    /// Drag scrolling: the fleet by whole card rows, the page or the process
    /// list (when the drag started on it) by lines.
    fn drag_by(&mut self, d: isize, p: &mut Press) -> bool {
        if self.show_fleet {
            let Some(f) = self.fleet.as_ref() else { return false };
            p.acc += d;
            let rh = f.grid.row_h(0).max(1) as isize;
            let mut moved = false;
            while p.acc >= rh {
                moved = self.nav(Nav::Down, false) || moved;
                p.acc -= rh;
            }
            while p.acc <= -rh {
                moved = self.nav(Nav::Up, false) || moved;
                p.acc += rh;
            }
            return moved;
        }
        let on_procs = matches!(p.target, Some(Act::Procs | Act::ProcRow(_)));
        let mut moved = false;
        for _ in 0..d.unsigned_abs() {
            moved = self.nav(if d > 0 { Nav::Down } else { Nav::Up }, !on_procs) || moved;
        }
        moved
    }

    /// A click on a target: the key it stands for, the host, or scrolling.
    fn act(&mut self, a: Act) -> bool {
        match a {
            Act::Key(k) => self.on_keys(&[k]),
            Act::Host(idx) => {
                if idx >= self.hosts.len() {
                    return false;
                }
                // as its number key does in the fleet view
                if self.show_fleet {
                    self.toggle_fleet();
                }
                if idx != self.host_i {
                    self.host_i = idx;
                    self.want_connect = true;
                }
                true
            }
            Act::Nav(n) => self.nav(n, true),
            Act::Procs => false,
            Act::ProcRow(pid) => {
                self.pv.select_pid(pid);
                true
            }
            Act::HelpOpt(idx) => {
                if idx < btop::HELP_OPT_COUNT {
                    self.help_sel = idx;
                    self.toggle_help_opt();
                    true
                } else {
                    false
                }
            }
            Act::HelpPanel(idx) => self.toggle_panel(idx),
            Act::StorageRow(idx) => {
                if !self.show_storage || idx >= storageview::ROWS {
                    return false;
                }
                if self.storage.sel == idx {
                    self.storage_step(1);
                } else {
                    self.storage.sel = idx;
                }
                true
            }
            Act::Quit => {
                self.quit = true;
                true
            }
            Act::TouchMenu => {
                self.show_menu = !self.show_menu;
                if self.show_menu {
                    self.show_help = false;
                    self.menu_scroll = 0;
                }
                true
            }
            Act::MenuDo(k) => {
                self.show_menu = false;
                if k == b'f' {
                    self.show_jobs = false;
                    self.show_agents = false;
                } else if matches!(k, b'\t' | b'b' | b'?') && self.show_fleet {
                    self.toggle_fleet();
                }
                self.on_keys(&[k])
            }
        }
    }

    /// What the fleet view shows: its cards, or every host's agents or jobs.
    fn fleet_sub(&self) -> fleet::Sub {
        match (self.show_fleet, self.show_agents, self.show_jobs) {
            (true, true, _) => fleet::Sub::Agents,
            (true, _, true) => fleet::Sub::Jobs,
            _ => fleet::Sub::Cards,
        }
    }

    /// Show or leave the fleet view; its connections are open only while
    /// it is shown.
    fn toggle_fleet(&mut self) {
        if self.show_fleet {
            self.show_fleet = false;
            if let Some(f) = self.fleet.as_mut() {
                f.close();
            }
            self.layout.valid = false;
            return;
        }
        let f = self.fleet.get_or_insert_with(|| Box::new(fleet::Fleet::new(&self.hosts)));
        f.open();
        self.show_fleet = true;
    }

    fn next_host(&mut self) {
        if self.hosts.len() >= 2 {
            self.host_i = (self.host_i + 1) % self.hosts.len();
            self.want_connect = true;
        }
    }

    fn prev_host(&mut self) {
        if self.hosts.len() >= 2 {
            self.host_i = (self.host_i + self.hosts.len() - 1) % self.hosts.len();
            self.want_connect = true;
        }
    }

    fn zoom(&mut self, dir: i32) {
        self.mode = self.mode.step(dir);
        if self.mode == Mode::Live {
            self.offset = 0;
        }
        self.z_dirty = true;
    }

    fn scroll(&mut self, dir: i64) {
        if self.mode == Mode::Live {
            if dir > 0 {
                self.mode = Mode::H1;
                self.offset = 0;
                self.z_dirty = true;
            }
            return;
        }
        // no further back than the longest retention (the 15m tier: 10 years
        // by default): beyond it there is never data
        let t = &self.cfg.tiers;
        let oldest = t.m15.retention.max(t.m1.retention).max(t.raw.retention).max(0);
        self.offset = self.offset.saturating_add(self.mode.span() / 2 * dir).clamp(0, oldest);
        self.z_dirty = true;
    }

    fn host_name(&self) -> Cow<'_, str> {
        masked(1, "host ", self.host_i + 1, self.info.get("host").unwrap_or(&self.hosts[self.host_i].name))
    }

    /// The CPU model, or `[btop] custom_cpu_name`, or "CPU" at privacy 2.
    fn cpu_model(&self) -> Cow<'_, str> {
        if privacy() >= 2 {
            return Cow::Borrowed("CPU");
        }
        let custom = btheme::with_text(|t| t.custom_cpu_name.clone());
        if !custom.is_empty() {
            return Cow::Owned(custom);
        }
        Cow::Borrowed(self.info.get("cpu").unwrap_or("CPU"))
    }

    /// What panels show while the loaded host has no data yet, or None.
    fn loading_msg(&self) -> Option<SBuf<96>> {
        if self.have_data || self.local.is_some() {
            return None;
        }
        let host = masked(1, "host ", self.host_i + 1, &self.hosts[self.host_i].name);
        if self.connecting {
            return Some(sf!(96, "connecting to {host}…"));
        }
        if self.auth_err.is_some() {
            return Some(sf!(96, "auth failed for {host} (see the status line; r retries)"));
        }
        self.conn.as_ref()?; // failed: the status line explains
        if sys::mono_ns().saturating_sub(self.connect_ns) > 10_000_000_000 {
            return Some(sf!(96, "still waiting for data from {host}…"));
        }
        Some(sf!(96, "loading…"))
    }

    /// " · cached 12s ago" while the shown values come from the host cache.
    fn cached_label(&self) -> SBuf<48> {
        if self.cached_at == 0 {
            return SBuf::new();
        }
        sf!(48, " · cached {}s ago", (sys::now() - self.cached_at).max(0))
    }
}

// ---------------------------------------------------------------- drawing

/// A sub-view's list scrolled by arrows, PgUp/PgDn, Home/End, the wheel:
/// the first item shown, and the limit and page size the last frame found
/// (drawing takes `&self`, hence the cells).
#[derive(Default)]
pub(crate) struct ListScroll {
    pub first: usize,
    max: Cell<usize>,
    page: Cell<usize>,
}

impl ListScroll {
    /// The first item to draw for `items` items, `room` of them fitting;
    /// remembered for nav().
    pub fn layout(&self, items: usize, room: usize) -> usize {
        let max = items.saturating_sub(room);
        self.max.set(max);
        self.page.set(room.max(1));
        self.first.min(max)
    }

    pub fn nav(&mut self, n: Nav) -> bool {
        let (max, page) = (self.max.get(), self.page.get());
        let old = self.first.min(max);
        self.first = match n {
            Nav::Up => old.saturating_sub(1),
            Nav::Down => (old + 1).min(max),
            Nav::PageUp => old.saturating_sub(page),
            Nav::PageDown => (old + page).min(max),
            Nav::Home => 0,
            Nav::End => max,
        };
        self.first != old
    }
}

/// " ▲ 3 ▼ 12 more ": items above and below the shown ones ("" when all fit).
pub(crate) fn more_tag(first: usize, shown: usize, items: usize) -> SBuf<40> {
    let below = items.saturating_sub(first + shown);
    match (first, below) {
        (0, 0) => sf!(40, ""),
        (a, 0) => sf!(40, " ▲ {a} more "),
        (0, b) => sf!(40, " ▼ {b} more "),
        (a, b) => sf!(40, " ▲ {a} ▼ {b} more "),
    }
}

/// The way back from a sub-view: the touch dock on a phone, else the
/// footer's "j back".
fn subview_back(s: &mut Screen, back: u8, hits: &mut Hits) {
    if s.w < btop::BARE_BELOW && s.h >= 16 {
        let lbl = [back];
        btop::draw_subview_dock(s, std::str::from_utf8(&lbl).unwrap_or("?"), "BACK", back, hits);
    } else if s.w >= 6 && s.back[(s.h - 1) * s.w..][..6].iter().map(|c| c.ch).eq(std::iter::once(back as char).chain(" back".chars())) {
        hits.add(0, s.h - 1, 6, 1, Act::Key(back));
    }
}

/// A sub-view's title line: "host · jobs", and " · cached 12s ago" while
/// it shows a cached answer (`cached_at` != 0). Returns the columns used.
pub(crate) fn view_title(s: &mut Screen, host: &str, view: &str, cached_at: i64) -> usize {
    let w = s.w;
    let hl = s.text(0, 0, host, Style::BOLD, w);
    let mut x = hl + s.text(hl, 0, view, Style::DIM, w.saturating_sub(hl));
    if cached_at != 0 {
        let a = (sys::now() - cached_at).max(0);
        x += s.text(x, 0, &sf!(48, " · cached {a}s ago"), Style::DIM, w.saturating_sub(x));
    }
    x
}

/// A rule across the screen on row y with a bold title: "── running 2 ───".
pub(crate) fn section_rule(s: &mut Screen, y: usize, title: &str) {
    let w = s.w;
    s.repeat(0, y, '─', w, Style::DIM);
    s.text(2.min(w), y, title, Style::BOLD, w.saturating_sub(2));
}

fn graph_width(cols: usize) -> usize {
    if cols < 84 { cols.min(72) } else { (cols - 3) / 2 }
}

/// A panel being laid out: a column of the screen starting at row `y`.
/// In a dry run nothing is drawn; only `lines` is counted.
struct P<'s> {
    scr: &'s mut Screen,
    x: usize,
    w: usize,
    y: usize,
    dry: bool,
    lines: usize,
}

impl P<'_> {
    fn row(&self) -> usize {
        self.y + self.lines
    }
    fn nl(&mut self) {
        self.lines += 1;
    }
    fn txt(&mut self, col: usize, s: &str, st: Style) -> usize {
        if self.dry || col >= self.w {
            return ulen(s);
        }
        let row = self.row();
        self.scr.text(self.x + col, row, s, st, self.w - col)
    }
    fn rep(&mut self, col: usize, ch: char, n: usize, st: Style) {
        if self.dry {
            return;
        }
        let row = self.row();
        for i in 0..n.min(self.w.saturating_sub(col)) {
            self.scr.put(self.x + col + i, row, ch, st);
        }
    }
    fn put(&mut self, col: usize, ch: char, st: Style) {
        if !self.dry && col < self.w {
            let row = self.row();
            self.scr.put(self.x + col, row, ch, st);
        }
    }

    fn section(&mut self, title: &str) {
        let mut x = self.txt(0, "─ ", Style::DIM);
        x += self.txt(x, title, Style::BOLD);
        x += self.txt(x, " ", Style::PLAIN);
        if x < self.w {
            self.rep(x, '─', self.w - x, Style::DIM);
        }
        self.nl();
    }

    fn bar(&mut self, col: usize, pct: Option<f64>, bw: usize) {
        let Some(v) = pct else {
            self.rep(col, '·', bw, Style::DIM);
            return;
        };
        let n = (v.clamp(0.0, 100.0) / 100.0 * bw as f64).round() as usize;
        self.rep(col, '█', n, pct_color(pct));
        self.rep(col + n, '░', bw - n, Style::DIM);
    }

    /// `LABEL ████░░░ 42% right` (the bar takes the width left over).
    fn bar_line(&mut self, label: &str, pct: Option<f64>, right: &str, rw: usize, value: Option<&str>, lw: usize) {
        let vb = match pct {
            Some(v) => sf!(16, "{v:3.0}%"),
            None => sf!(16, " n/a"),
        };
        let value = value.unwrap_or(&vb);
        let vw = ulen(value).max(4);
        let need = lw + 1 + 1 + vw + 1 + rw;
        let bw = if self.w > need + 4 { self.w - need } else { 4 };
        self.txt(0, label, Style::BOLD);
        let mut x = lw + 1;
        self.bar(x, pct, bw);
        x += bw + 1;
        x += vw - ulen(value);
        x += self.txt(x, value, pct_color(pct));
        x += 1;
        x += rw.saturating_sub(ulen(right));
        self.txt(x, right, Style::PLAIN);
        self.nl();
    }

    /// Block graph of the last `w` values, `h` rows tall.
    fn graph(&mut self, src: &dyn Src, h: usize, top: f64, tint: Option<Style>) {
        let w = self.w;
        for r in (0..h).rev() {
            if !self.dry {
                for i in 0..w {
                    let v = src.at(w, i);
                    let mut lv = 0;
                    if let Some(x) = v {
                        let frac = if top > 0.0 { (x as f64).max(0.0) / top } else { 0.0 };
                        lv = (frac.min(1.0) * (h * 8) as f64).round() as usize;
                        if x > 0.0 && lv == 0 {
                            lv = 1;
                        }
                    }
                    let cell = if lv > r * 8 { (lv - r * 8).min(8) } else { 0 };
                    if cell > 0 {
                        let st = tint.unwrap_or_else(|| if top == 100.0 { pct_color(v.map(f64::from)) } else { Style::DIM });
                        self.put(i, BLOCKS[cell], st);
                    } else if r == 0 {
                        self.put(i, '▁', Style::DIM);
                    }
                }
            }
            self.nl();
        }
    }

    /// RAM split as Activity Monitor shows it: app, wired, compressed,
    /// cached files and free, as one stacked bar plus a legend line. macOS
    /// reports the split directly; on Linux wired is unreclaimable kernel
    /// memory, compressed is zram and app the rest of used.
    fn ram_stacked(&mut self, d: &Dir, mt: f64, right: &str, rw: usize, linux: bool) {
        let app = d.get("mem.app").unwrap_or(0.0);
        let wired = d.get("mem.wired").unwrap_or(0.0);
        let comp_v = d.get("mem.comp").or_else(|| d.get("zram.mem"));
        let comp = comp_v.unwrap_or(0.0);
        let free = d.get("mem.free").unwrap_or(0.0);
        let rest = (mt - app - wired - comp - free).max(0.0);
        let cache = d.get("mem.cache").unwrap_or(rest).min(rest);
        let all = [
            (if linux { "used" } else { "app" }, app, Style::fg(Color::Yellow)),
            (if linux { "kernel" } else { "wired" }, wired, Style::fg(Color::Red)),
            (if linux { "zram" } else { "comp" }, comp, Style::fg(Color::Magenta)),
            ("cache", cache, Style::fg(Color::Cyan)),
        ];
        let segs: Vec<_> = all.iter().enumerate().filter(|(i, _)| *i != 2 || comp_v.is_some()).map(|(_, s)| *s).collect();
        let used = app + wired + comp;
        let pct = 100.0 * used / mt;
        let value = sf!(16, "{pct:3.0}%");
        let vw = ulen(&value).max(4);
        let need = 4 + 1 + 1 + vw + 1 + rw;
        let bw = if self.w > need + 4 { self.w - need } else { 4 };
        self.txt(0, "RAM", Style::BOLD);
        let mut x = 5;
        let (mut acc, mut drawn) = (0.0, 0);
        for &(_, v, st) in &segs {
            acc += v;
            let upto = ((acc / mt).clamp(0.0, 1.0) * bw as f64).round() as usize;
            if upto > drawn {
                self.rep(x + drawn, '█', upto - drawn, st);
                drawn = upto;
            }
        }
        if bw > drawn {
            self.rep(x + drawn, '░', bw - drawn, Style::DIM);
        }
        x += bw + 1;
        x += vw - ulen(&value);
        x += self.txt(x, &value, pct_color(Some(pct)));
        x += 1;
        x += rw.saturating_sub(ulen(right));
        self.txt(x, right, Style::PLAIN);
        self.nl();
        // legend: ■app ■wired ■comp ■cache free (trailing items dropped when narrow)
        let mut lx = 4;
        let mut all_fit = true;
        for &(name, v, st) in &segs {
            let t = sf!(32, "{name} {}", human(v * 1048576.0, ""));
            if lx > 5 {
                lx += 1;
            }
            if lx + 1 + ulen(&t) > self.w {
                all_fit = false;
                break;
            }
            lx += self.txt(lx, "■", st);
            lx += self.txt(lx, &t, Style::DIM);
            lx += 1;
        }
        if all_fit {
            let t = sf!(32, "free {}", human(free * 1048576.0, ""));
            if lx > 5 {
                lx += 1;
            }
            if lx + ulen(&t) <= self.w {
                self.txt(lx, &t, Style::DIM);
            }
        }
        self.nl();
    }

    /// Narrow layouts: per-core percentages only, as compact numbers that
    /// wrap ("51 50 │ 72 53 ..."), with the E|P separator before core `brk`.
    fn core_numbers(&mut self, cores: &[f64], brk: Option<usize>) {
        let mut x = 0;
        for (i, &v) in cores.iter().enumerate() {
            let t = sf!(8, "{}", v.clamp(0.0, 100.0).round() as u32);
            let sep = brk == Some(i) && i > 0;
            let need = usize::from(x > 0) + if sep { 2 } else { 0 } + t.len();
            if x > 0 && x + need > self.w {
                self.nl();
                x = 0;
            }
            if x > 0 {
                x += 1;
            }
            if sep {
                self.put(x, '│', Style::DIM);
                x += 2;
            }
            x += self.txt(x, &t, pct_color(Some(v)));
        }
        self.nl();
    }

    /// Per-core bars `h` rows tall with a percentage row under them; `brk`
    /// puts a divider before that core (E/P clusters).
    fn core_strip(&mut self, cores: &[f64], h: usize, e_cores: Option<usize>) {
        let n = cores.len();
        if n == 0 {
            return;
        }
        let w = self.w;
        let gap = usize::from(2 * n - 1 <= w);
        let room = w - usize::from(e_cores.is_some());
        let cw = ((room + gap) / n).saturating_sub(gap).clamp(1, 5);
        let per_line = ((w + gap) / (cw + gap)).max(1);
        let brk = e_cores.filter(|_| gap == 1 && n * (cw + gap) < w);
        for (ci, chunk) in cores.chunks(per_line).enumerate() {
            let start = ci * per_line;
            // walk the columns of this line: (x, value) per core
            let cols = |f: &mut dyn FnMut(usize, f64)| {
                let mut x = 0;
                for (i, &v) in chunk.iter().enumerate() {
                    if brk == Some(start + i) {
                        x += 1;
                    }
                    f(x, v);
                    x += cw;
                    if gap == 1 && i + 1 < chunk.len() {
                        x += 1;
                    }
                }
            };
            let divider = brk.filter(|&b| b >= start && b < start + chunk.len()).map(|b| {
                let mut x = 0;
                for i in 0..b - start {
                    x += cw + if gap == 1 && i + 1 < chunk.len() { 1 } else { 0 };
                }
                x
            });
            for r in (0..h).rev() {
                if let Some(dx) = divider {
                    self.put(dx, '│', Style::DIM);
                }
                cols(&mut |x, v| {
                    let mut lv = (v.clamp(0.0, 100.0) / 100.0 * (h * 8) as f64).round() as usize;
                    if v >= 1.0 && lv == 0 {
                        lv = 1;
                    }
                    let cell = if lv > r * 8 { (lv - r * 8).min(8) } else { 0 };
                    if cell > 0 {
                        self.rep(x, BLOCKS[cell], cw, pct_color(Some(v)));
                    } else if r == 0 {
                        self.rep(x, '▁', cw, Style::DIM);
                    }
                });
                self.nl();
            }
            // per-core percentage under each column (needs 2+ cells per core)
            if cw >= 2 {
                if let Some(dx) = divider {
                    self.put(dx, '│', Style::DIM);
                }
                cols(&mut |x, v| {
                    let pct = v.clamp(0.0, 100.0).round() as u32;
                    let t = if cw >= 4 { sf!(8, "{pct}%") } else { sf!(8, "{}", pct.min(if cw >= 3 { 100 } else { 99 })) };
                    self.txt(x + cw.saturating_sub(t.len()), &t, pct_color(Some(v)));
                });
                self.nl();
            }
        }
    }
}

/// `--dump WxH`: None when it is not two numbers or larger than a terminal
/// (over 900 columns or 1000 rows).
pub fn dump_size(spec: &str) -> Option<(usize, usize)> {
    let (w, h) = spec.split_once('x')?;
    let (w, h): (usize, usize) = (w.parse().ok()?, h.parse().ok()?);
    if w > 900 || h > 1000 {
        return None;
    }
    Some((w, h))
}

/// The first `n` codepoints of `s` (labels cut to a column width).
/// The longest prefix of `s` that takes at most `n` terminal cells.
fn cut(s: &str, n: usize) -> &str {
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

fn right_width(w: usize) -> usize {
    (w / 3).clamp(6, 13)
}

impl State<'_> {
    fn draw(&mut self, s: &mut Screen) {
        // `?` over whichever view is shown (not over the touch menu, nor a
        // window too small for any view)
        let full = self.draw_view(s);
        // the storage page captures keys, so it shows even over "too small"
        if (full && self.show_help) || (self.show_storage && (full || !self.show_menu)) {
            self.draw_overlays(s);
        }
        if let Some((agents, buf)) = &self.days_prompt
            && s.h > 1
        {
            let y = s.h - 1;
            for x in 0..s.w {
                s.put(x, y, ' ', Style::PLAIN);
            }
            let what = if *agents { "agent totals" } else { "jobs" };
            let line = format!("{what} over the last {buf}\u{2588} days · Enter sets · Esc cancels (1-{})", btheme::MAX_DAYS);
            s.text(0, y, &line, Style::BOLD, s.w);
        }
        // after every overlay, dock and menu: no cell keeps the terminal's
        // own colours while the theme paints the rest (classic draws plain)
        if self.style == ViewStyle::Btop || self.show_fleet || self.show_menu {
            btop::paint_theme(s);
        }
    }

    /// Draw the view; false when the window is too small for it or the
    /// touch menu is shown (nothing to put the help over).
    fn draw_view(&mut self, s: &mut Screen) -> bool {
        s.clear();
        self.scr_w = s.w;
        self.scr_h = s.h;
        self.hits.clear();
        // only the btop host view has a page taller than the window
        self.vmax = 0;
        self.vpage = 0;
        self.procs_on_screen = false;
        // the boxes drawn below ask again: none shown (classic, jobs, fleet,
        // `o`, too small) means no process or sensor requests
        self.pv.want_procs = false;
        self.pv.want_sensors = false;
        let tiny = if self.style == ViewStyle::Btop && !self.show_jobs && !self.show_agents { s.w < 16 || s.h < 2 } else { s.w < 20 || s.h < 5 };
        if tiny {
            s.text(0, 0, "bedside: too small", Style::DIM, s.w);
            return false;
        }
        if self.show_menu {
            btop::draw_touch_menu(self, s);
            return false;
        }
        if self.show_fleet
            && (self.show_agents || self.show_jobs)
            && let Some(f) = self.fleet.as_mut()
        {
            // every host's agents or jobs
            fleet::draw_sub(f, s);
            subview_back(s, if self.show_agents { b'a' } else { b'j' }, &mut self.hits);
            return true;
        }
        if self.show_fleet
            && let Some(f) = self.fleet.as_mut()
        {
            fleet::draw(f, s, &self.status, Some(&mut self.hits));
            if s.w < btop::BARE_BELOW && s.h >= 16 {
                btop::draw_subview_dock(s, "f", "HOST", b'f', &mut self.hits);
            }
            return true;
        }
        if self.show_agents || self.show_jobs {
            if let Some(lm) = self.loading_msg().filter(|_| self.connecting) {
                s.text(0, 0, &self.host_name(), Style::BOLD, s.w);
                s.text(0, 2, &lm, Style::DIM, s.w);
                return true;
            }
            let back = if self.show_agents {
                // the daemon answers `g` when its info has `agents=`
                let supported = self.info.get("host").map(|_| self.info.get("agents").is_some());
                let zm = agentsview::Zoom {
                    mode: self.mode,
                    offset: self.offset,
                    tracks: if self.zoomed() && self.z.n > 0 { Some((&self.tracks, self.z.n)) } else { None },
                };
                self.agents.draw(s, &self.host_name(), self.conn.is_some(), supported, &zm);
                b'a'
            } else {
                // the daemon advertises job tracking with jobs=1, jobs=0 when
                // it is off in its config; only judge once the host's info
                // has arrived
                let tracked = self.info.get("host").map(|_| self.info.get("jobs") == Some("1"));
                let macos = self.info.get("os") == Some("macos");
                let cur = self.info.get("currency").unwrap_or("$");
                self.jobs.groups_supported = self.info.get("job_groups") == Some("1");
                self.jobs.draw(s, &self.host_name(), self.conn.is_some(), tracked, self.info.num("price_per_kwh"), cur, macos);
                b'j'
            };
            subview_back(s, back, &mut self.hits);
            return true;
        }
        if self.style == ViewStyle::Btop && btop::fits(s.w, s.h) {
            btop::draw(self, s);
            return true;
        }
        if let Some(lm) = self.loading_msg() {
            // classic has no frames to keep: host line, message, footer
            s.text(0, 0, &self.host_name(), Style::BOLD, s.w);
            s.text(s.w.saturating_sub(ulen(&lm)) / 2, s.h / 2, &lm, Style::DIM, s.w);
            self.footer(s, s.h - 1, s.w);
            return true;
        }
        let (cols, rows) = (s.w, s.h);
        let two = cols >= 84;
        let colw = graph_width(cols);
        self.narrow = !two;
        let mut heights = [0usize; 16];
        let mut layout = std::mem::take(&mut self.layout);
        let np = {
            let me: &Self = self;
            let mut measure = |gh: usize, out: &mut [usize]| {
                let mut np = 0;
                while np < out.len() {
                    match me.panel(np, &mut P { scr: s, x: 0, w: colw, y: 0, dry: true, lines: 0 }, gh) {
                        Some(h) => out[np] = h,
                        None => break,
                    }
                    np += 1;
                }
                np
            };
            let key = LayoutKey { w: cols, h: rows, host: me.host_i, np: me.panel_count(heights.len()), ng: me.gpus().count(), style: 0 };
            layout.plan(key, rows, if two { 2 } else { 1 }, &mut measure, &mut heights)
        };
        let gh = layout.gh;
        let side = layout.side;
        self.layout = layout;
        let d = self.derive(&|n| self.dir.get(n));
        self.header(s, d, if two { cols } else { colw });
        if !two {
            let mut y = 1;
            for (pi, &h) in heights[..np].iter().enumerate() {
                self.panel(pi, &mut P { scr: s, x: 0, w: colw, y, dry: false, lines: 0 }, gh);
                y += h;
            }
            self.footer(s, y, colw);
        } else {
            let (mut yl, mut yr) = (1, 1);
            for (pi, &h) in heights[..np].iter().enumerate() {
                if side[pi] == 0 {
                    self.panel(pi, &mut P { scr: s, x: 0, w: colw, y: yl, dry: false, lines: 0 }, gh);
                    yl += h;
                } else {
                    self.panel(pi, &mut P { scr: s, x: colw + 3, w: colw, y: yr, dry: false, lines: 0 }, gh);
                    yr += h;
                }
            }
            let bottom = yl.max(yr);
            for y in 1..bottom.min(rows) {
                s.put(colw + 1, y, '│', Style::DIM);
            }
            self.footer(s, bottom, cols);
        }
        true
    }

    /// The `?` overlay or the storage page, over whichever view is shown.
    fn draw_overlays(&mut self, s: &mut Screen) {
        let mut hits = std::mem::take(&mut self.hits);
        if self.show_storage {
            let figs = storageview::from_info(|k| self.info.get(k).map(str::to_string));
            let local = self.is_local_host() && self.storage.edit.is_some();
            storageview::draw(&self.storage, s, &mut hits, &self.host_name(), local, figs);
        } else if self.show_help {
            btop::draw_help_overlay(self, s, &mut hits);
        }
        self.hits = hits;
    }

    fn header(&self, s: &mut Screen, d: Derived, w: usize) {
        let host = self.host_name();
        let host = host.as_ref();
        let tm = sys::local_tm(if self.last_t > 0 { self.last_t } else { sys::now() });
        let clock = sf!(16, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec);
        let pw = match d.watts {
            Some(x) => sf!(32, "↯{}", watts_str(x)),
            None => SBuf::new(),
        };
        let used = ulen(host) + clock.len() + ulen(&pw);
        let gap = if w > used { w - used } else { 1 };
        let mut x = s.text(0, 0, host, Style::BOLD, w);
        let cl = self.cached_label();
        if !cl.is_empty() && x + ulen(&cl) + 2 < gap / 2 + x {
            x += s.text(x, 0, &cl, Style::DIM, w - x);
        }
        x += gap / 2;
        x += s.text(x, 0, &pw, Style::fg(Color::Yellow), w.saturating_sub(x));
        x += gap - gap / 2;
        s.text(x, 0, &clock, Style::DIM, w.saturating_sub(x));
    }

    fn footer(&mut self, s: &mut Screen, y: usize, w: usize) {
        if y >= s.h {
            return;
        }
        // Narrow mobile screens with a 3-row dock reserved get giant thumb buttons
        if w < btop::BARE_BELOW && s.h.saturating_sub(y) >= 3 {
            let mut hits = std::mem::take(&mut self.hits);
            btop::draw_touch_dock(self, s, y, w, &mut hits);
            self.hits = hits;
            return;
        }
        // a page taller than the window: rows above and below, kept in view
        let up = if self.vscroll > 0 { sf!(24, "▲ {} rows", self.vscroll) } else { SBuf::new() };
        let down = if self.vscroll < self.vmax { sf!(24, "▼ {} rows", self.vmax - self.vscroll) } else { SBuf::new() };
        if !self.status.is_empty() {
            let segs =
                [Hint::new(&self.status).styled(Style::fg(Color::Yellow)), Hint::act(&up, Act::Nav(Nav::PageUp)), Hint::act(&down, Act::Nav(Nav::PageDown))];
            input::hint_line(s, y, w, &segs, 1, Some(&mut self.hits));
            return;
        }
        if w < 72 {
            // Compact touch/phone footer: every key view and control fits in
            // ~45 columns with generous tap targets so no keyboard is needed.
            let up_m = if self.vscroll > 0 { sf!(16, "▲{}", self.vscroll) } else { SBuf::new() };
            let dn_m = if self.vscroll < self.vmax { sf!(16, "▼{}", self.vmax - self.vscroll) } else { SBuf::new() };
            let segs = [
                Hint::act(if self.hosts.len() > 1 { "flt" } else { "" }, Act::Key(b'f')),
                Hint::act(if self.hosts.len() > 1 { " host" } else { "" }, Act::Key(b'\t')).joined(),
                Hint::act(if self.hosts.len() > 1 { " job" } else { "job" }, Act::Key(b'j')).joined(),
                Hint::act(" ag", Act::Key(b'a')).joined(),
                Hint::act(" +", Act::Key(b'+')).joined(),
                Hint::act(" -", Act::Key(b'-')).joined(),
                Hint::act(" ←", Act::Key(b'h')).joined(),
                Hint::act(" →", Act::Key(b'l')).joined(),
                Hint::act(if self.mode != Mode::Live { " live" } else { "" }, Act::Key(b'L')).joined(),
                Hint::act(" ?", Act::Key(b'?')).joined(),
                Hint::act(&up_m, Act::Nav(Nav::PageUp)),
                Hint::act(&dn_m, Act::Nav(Nav::PageDown)),
            ];
            input::hint_line(s, y, w, &segs, segs.len() - 2, Some(&mut self.hits));
            return;
        }
        let m = self.mode.name();
        let mode = if self.offset > 0 { sf!(32, "{m} -{}h", self.offset.div_euclid(3600)) } else { sf!(32, "{m}") };
        let ivl = if btheme::opts().update_ms > 0 { btheme::rate_label(btheme::opts().update_ms, self.interval_s) } else { sf!(32, "{}s", self.interval_s) };
        let btop_ = self.style == ViewStyle::Btop;
        let sync = match (btop_, self.net_sync) {
            (false, _) => "",
            (true, true) => "s unsync",
            (true, false) => "s sync",
        };
        let panels_hint = if btop_ && btop::kind_of(self.scr_w, self.scr_h) != btop::Kind::Ticker { "1-8 panels" } else { "" };
        let pv = match privacy() {
            0 => "p privacy",
            1 => "p privacy:names",
            _ => "p privacy:all",
        };
        let segs = [
            Hint::new("q quits"),
            Hint::new(&mode),
            Hint::act("+", Act::Key(b'+')),
            Hint::new("/").joined(),
            Hint::act("-", Act::Key(b'-')).joined(),
            Hint::new(" zoom").joined(),
            Hint::act("←", Act::Key(b'h')),
            Hint::act("→", Act::Key(b'l')).joined(),
            Hint::new(" scroll").joined(),
            Hint::act(if btop_ { "b classic" } else { "b btop" }, Act::Key(b'b')),
            Hint::act(sync, Act::Key(b's')),
            Hint::new(panels_hint),
            Hint::act(if self.hosts.len() > 1 { "tab host" } else { "" }, Act::Key(b'\t')),
            Hint::act(if self.hosts.len() > 1 { "f fleet" } else { "" }, Act::Key(b'f')),
            Hint::act("j jobs", Act::Key(b'j')),
            Hint::act("a agents", Act::Key(b'a')),
            Hint::act(pv, Act::Key(b'p')),
            Hint::act("? help", Act::Key(b'?')),
            Hint::new(&ivl),
            Hint::act(&up, Act::Nav(Nav::PageUp)),
            Hint::act(&down, Act::Nav(Nav::PageDown)),
        ];
        input::hint_line(s, y, w, &segs, segs.len() - 2, Some(&mut self.hits));
    }

    /// How many panels `panel` lays out: cpu, each gpu, power, network and
    /// disk when there is one (what a dry measure of them all would count).
    fn panel_count(&self, max: usize) -> usize {
        (self.gpus().count() + 3 + usize::from(self.has_disk_panel())).min(max)
    }

    /// Lay out the k-th panel (cpu, each gpu, power, network, disk); None past the end.
    fn panel(&self, k: usize, p: &mut P, gh: usize) -> Option<usize> {
        let ng = self.gpus().count();
        match k {
            0 => self.cpu_panel(p, gh),
            k if k <= ng => self.gpu_panel(p, gh, self.gpus().nth(k - 1)?, k - 1),
            k if k == ng + 1 => self.power_panel(p, gh),
            k if k == ng + 2 => self.net_panel(p, gh),
            k if k == ng + 3 => {
                if !self.disk_panel(p) {
                    return None;
                }
            }
            _ => return None,
        }
        Some(p.lines)
    }

    fn cpu_panel(&self, p: &mut P, gh: usize) {
        let d = &self.dir;
        let model = self.cpu_model();
        p.section(&model);
        let rw = right_width(p.w);
        let temp = d.get("t.cpu").map_or_else(SBuf::new, fmt_temp);
        let z = &self.z;
        let cpu = if self.zoomed() { last_z(&z.cpu[..z.n]) } else { d.get("cpu") };
        p.bar_line("CPU", cpu, &temp, rw, None, 4);
        if gh > 0 {
            if self.zoomed() {
                p.graph(&ZSrc(&z.cpu[..z.n]), gh, 100.0, None);
            } else {
                p.graph(&self.h_cpu, gh, 100.0, None);
            }
        }
        let mut cores = [0f64; 256];
        let mut nc = 0;
        while nc < cores.len() {
            let key = sf!(16, "c.{nc}");
            match d.get(&key) {
                Some(v) => cores[nc] = v,
                None if d.map.contains_key(&*key) => cores[nc] = 0.0,
                None => break,
            }
            nc += 1;
        }
        let cores = &cores[..nc];
        if nc > 0 {
            let ch = match gh {
                0 => 1,
                1..=4 => 2,
                _ => 3,
            };
            // cores.e comes from the daemon: never more than the cores shown
            let e_cores = self.info.num("cores.e").map(|e| (e.max(0.0) as usize).min(cores.len()));
            if self.narrow {
                p.core_numbers(cores, e_cores);
            } else {
                p.core_strip(cores, ch, e_cores);
            }
            let mut top = 0;
            for (i, &v) in cores.iter().enumerate() {
                if v > cores[top] {
                    top = i;
                }
            }
            let hot = cores.iter().filter(|&&v| v >= 90.0).count();
            let detail = match (d.get("cpu.e"), d.get("cpu.p")) {
                (Some(e), Some(pp)) => sf!(48, "E {e:.0}%  P {pp:.0}%  ·  "),
                _ => SBuf::new(),
            };
            let line = if hot > 0 {
                sf!(160, "{detail}max c{top} {:.0}%  ·  {hot} of {nc} ≥90%", cores[top])
            } else {
                sf!(160, "{detail}max c{top} {:.0}%  ·  {nc} cores", cores[top])
            };
            p.txt(0, &line, Style::DIM);
            p.nl();
        }
        // RAM / swap (MiB series)
        if let Some(mt) = d.get("mem.total") {
            let mu = d.get("mem.used").unwrap_or(0.0);
            let right = sf!(40, "{}/{}", human(mu * 1048576.0, ""), human(mt * 1048576.0, ""));
            if d.get("mem.app").is_some() && mt > 0.0 {
                p.ram_stacked(d, mt, &right, rw, self.info.is_linux());
            } else {
                p.bar_line("RAM", (mt > 0.0).then(|| 100.0 * mu / mt), &right, rw, None, 4);
            }
            if gh > 0 {
                let rh = (gh / 2).max(1);
                if self.zoomed() {
                    p.graph(&ZSrc(&z.ram[..z.n]), rh, 100.0, None);
                } else {
                    p.graph(&self.h_ram, rh, 100.0, None);
                }
            }
        }
        if let Some(st) = d.get("swap.total").filter(|&st| st > 0.0) {
            let su = d.get("swap.used").unwrap_or(0.0);
            let right = sf!(40, "{}/{}", human(su * 1048576.0, ""), human(st * 1048576.0, ""));
            p.bar_line("SWAP", Some(100.0 * su / st), &right, rw, None, 4);
        }
        if let Some(pm) = d.get("psi.mem").filter(|&pm| pm >= 1.0) {
            p.txt(0, &sf!(96, "memory pressure {pm:.0}% stalled  io {:.0}%", d.get("psi.io").unwrap_or(0.0)), Style::fg(Color::Yellow));
            p.nl();
        } else if let Some((lbl, warn)) = mem_press_label(d.get("mem.press.pct"), d.get("mem.press")) {
            let st = if warn { Style::fg(Color::Yellow) } else { Style::DIM };
            p.txt(0, &sf!(96, "memory pressure {lbl}"), st);
            p.nl();
        }
    }

    fn gpu_panel(&self, p: &mut P, gh: usize, g: Gpu, gi: usize) {
        let d = &self.dir;
        let pre = g.prefix;
        p.section(if privacy() >= 2 { "GPU" } else { g.name });
        let rw = right_width(p.w);
        let tkey = if g.kind == GpuKind::Amd { sf!(32, "t.agpu") } else { sf!(32, "{pre}.t") };
        let temp = d.get(&tkey).map_or_else(SBuf::new, fmt_temp);
        let z = &self.z;
        let util = if self.zoomed() { last_z(&z.gpu[gi][..z.n]) } else { d.get(&sf!(32, "{pre}.u")) };
        p.bar_line("GPU", util, &temp, rw, None, 4);
        if gh > 0 {
            if self.zoomed() {
                p.graph(&ZSrc(&z.gpu[gi][..z.n]), gh, 100.0, None);
            } else {
                p.graph(&self.h_gpu[gi], gh, 100.0, None);
            }
        }
        let mems: &[(&str, &str, &str)] = match g.kind {
            GpuKind::Nvidia => &[("VRAM", "mem", "memt")],
            GpuKind::Amd => &[("VRAM", "vram", "vramt"), ("SHRD", "gtt", "gttt")],
            GpuKind::Apple => &[("GMEM", "mem", "memt")],
            GpuKind::Other => &[("MEM", "mem", "memt")],
        };
        for &(label, used_k, total_k) in mems {
            let (Some(used), Some(total)) = (d.get(&sf!(32, "{pre}.{used_k}")), d.get(&sf!(32, "{pre}.{total_k}"))) else { continue };
            if total <= 0.0 {
                continue;
            }
            let right = sf!(40, "{}/{}", human(used * 1048576.0, ""), human(total * 1048576.0, ""));
            p.bar_line(label, Some(100.0 * used / total), &right, rw, None, 4);
        }
        if g.kind == GpuKind::Nvidia
            && let Some(clk) = d.get(&sf!(32, "{pre}.sm"))
        {
            let why = btop::gpu_throttle(d.get(&sf!(32, "{pre}.thr")));
            let sep = if why.is_some() { "  " } else { "" };
            p.txt(0, &sf!(96, "{clk:.0} MHz{sep}{}", why.unwrap_or("")), if why.is_none() { Style::DIM } else { Style::fg(Color::Yellow) });
            p.nl();
        }
    }

    fn power_panel(&self, p: &mut P, gh: usize) {
        let look = |n: &str| self.dir.get(n);
        let pw = self.power(&look);
        p.section("Power");
        let mut x = p.txt(0, "↯ ", Style::fg(Color::Yellow));
        if let Some(t) = pw.total {
            x += p.txt(x, &watts_str(t), Style::BOLD);
            x += p.txt(x, &sf!(96, " total · {}", pw.label), Style::DIM);
        } else {
            x += p.txt(x, "total n/a", Style::DIM);
        }
        // extras (right aligned)
        if let Some(b) = self.dir.get("batt") {
            let ac = if self.dir.get("ac").unwrap_or(0.0) > 0.0 { " AC" } else { "" };
            let extra = sf!(96, "batt {b:.0}%{ac}");
            let el = ulen(&extra);
            if x + 2 + el <= p.w {
                p.txt(p.w - el, &extra, Style::DIM);
            }
        }
        p.nl();
        let yellow = Some(Style::fg(Color::Yellow));
        if gh > 0 {
            let z = &self.z;
            if self.zoomed() {
                let zs = ZSrc(&z.watts[..z.n]);
                let top = (zs.max(p.w) as f64).max(1.0);
                p.graph(&zs, (gh / 2).max(1), top, yellow);
            } else if self.h_watts.max(p.w) > 0.0 {
                let limits: f64 = pw.parts.iter().filter_map(|x| x.limit).sum();
                let top = (self.h_watts.max(p.w) as f64).max(limits).max(1.0);
                p.graph(&self.h_watts, (gh / 2).max(1), top, yellow);
            }
        }
        let reference = pw.parts.iter().filter_map(|x| x.w).fold(pw.total.unwrap_or(1.0), f64::max);
        let lw = pw.parts.iter().map(|x| x.label.len()).fold(4, usize::max);
        let rw = right_width(p.w);
        for pt in &pw.parts {
            let Some(w) = pt.w else {
                p.bar_line(pt.label, None, "", rw, Some("n/a"), lw);
                continue;
            };
            let right = match (pt.limit, pw.total) {
                (Some(l), _) => sf!(32, "of {l:.0}W"),
                (None, Some(_)) => sf!(32, "{:.0}% of total", 100.0 * w / reference),
                _ => SBuf::new(),
            };
            p.bar_line(pt.label, Some(100.0 * w / pt.limit.unwrap_or(reference)), &right, rw, Some(&watts_str(w)), lw);
        }
        if let Some(line) = self.cost_line(&pw) {
            p.txt(0, &line, Style::DIM);
            p.nl();
        }
        if !pw.note.is_empty() {
            p.txt(0, pw.note, Style::DIM);
            p.nl();
        }
    }

    /// Disks: read/write rates and busy % per physical disk, then space per
    /// filesystem. Returns false when the host reports neither.
    fn has_disk_panel(&self) -> bool {
        self.dir.names.iter().any(|n| n.starts_with("d.") || n.starts_with("fs."))
    }

    fn disk_panel(&self, p: &mut P) -> bool {
        let d = &self.dir;
        if !self.has_disk_panel() {
            return false;
        }
        p.section("Disk");
        let rw = right_width(p.w);
        let busy = |n: &&String| n.starts_with("d.") && n.ends_with(".u");
        let lw = d.names.iter().filter(busy).map(|n| (ulen(n).saturating_sub(4)).min(10)).fold(4, usize::max);
        // "d.u" (3 bytes) names no disk
        for (di, name) in d.names.iter().filter(busy).filter(|n| n.len() >= 4).enumerate() {
            // rates are looked up by the real device; privacy masks the label only
            let real = &name[2..name.len() - 2];
            let r = d.get(&sf!(64, "d.{real}.r")).unwrap_or(0.0);
            let w = d.get(&sf!(64, "d.{real}.w")).unwrap_or(0.0);
            let dn = masked(2, "disk", di + 1, real);
            let dn = dn.as_ref();
            let right = sf!(48, "▼{} ▲{}", human(r * 1024.0, ""), human(w * 1024.0, ""));
            p.bar_line(cut(dn, lw), d.get(name), &right, rw.max(ulen(&right)), None, lw);
        }
        let mut vol_i = 0;
        for name in &d.names {
            let Some(lbl) = name.strip_prefix("fs.").and_then(|x| x.strip_suffix(".size")) else { continue };
            let Some(size) = d.get(name) else { continue };
            let Some(used) = d.get(&sf!(64, "fs.{lbl}.used")) else { continue };
            vol_i += 1;
            let lbl = masked(2, "vol", vol_i, lbl);
            let lbl = lbl.as_ref();
            let right = sf!(40, "{}/{}", human(used * 1048576.0, ""), human(size * 1048576.0, ""));
            p.bar_line(cut(lbl, lw), (size > 0.0).then(|| 100.0 * used / size), &right, rw.max(ulen(&right)), None, lw);
        }
        true
    }

    fn net_panel(&self, p: &mut P, gh: usize) {
        p.section("Network");
        let d = self.derive(&|n| self.dir.get(n));
        let half = p.w / 2;
        let x = p.txt(0, "▼ ", Style::fg(Color::Cyan));
        p.txt(x, &human(d.rx.unwrap_or(0.0), "/s"), Style::BOLD);
        let x = half + p.txt(half, "▲ ", Style::fg(Color::Magenta));
        p.txt(x, &human(d.tx.unwrap_or(0.0), "/s"), Style::BOLD);
        p.nl();
        let nh = if gh > 0 { (gh / 2).max(1) } else { 1 };
        let (cyan, magenta) = (Some(Style::fg(Color::Cyan)), Some(Style::fg(Color::Magenta)));
        let top;
        if self.zoomed() {
            let z = &self.z;
            let (zr, zt) = (ZSrc(&z.rx[..z.n]), ZSrc(&z.tx[..z.n]));
            top = (zr.max(p.w).max(zt.max(p.w)) as f64).max(1.0);
            p.graph(&zr, nh, top, cyan);
            p.graph(&zt, nh, top, magenta);
        } else {
            top = (self.h_rx.max(p.w).max(self.h_tx.max(p.w)) as f64).max(1.0);
            p.graph(&self.h_rx, nh, top, cyan);
            p.graph(&self.h_tx, nh, top, magenta);
        }
        let mut line = sf!(192, "peak {}", human(top, "/s"));
        // tailscale separately
        if let Some((ts_rx, ts_tx)) = self.vpn_rates() {
            let _ = write!(line, "  ·  {} ▼{} ▲{}", vpn_label(), human(ts_rx, "/s"), human(ts_tx, "/s"));
        }
        if self.zoomed() {
            let (a, b) = (sys::fmt_local(self.z.start), sys::fmt_local(self.z.end));
            let _ = write!(line, "  ·  {} → {} ({})", a.get(5..).unwrap_or(""), b.get(5..).unwrap_or(""), self.z.tier);
        }
        p.txt(0, &line, Style::DIM);
        p.nl();
    }
}

fn two_col_height(h: &[usize]) -> usize {
    let (mut hl, mut hr) = (0, 0);
    for &x in h {
        if hl <= hr {
            hl += x;
        } else {
            hr += x;
        }
    }
    hl.max(hr)
}

// ---------------------------------------------------------------- main loop

/// poll(2) over `fds`; negative fds are skipped by the kernel.
fn poll_fds(fds: &mut [crate::sys::PollFd], timeout_ms: i32) {
    crate::sys::poll(fds, timeout_ms);
}

fn pfd(fd: crate::sys::RawFd) -> crate::sys::PollFd {
    crate::sys::pollfd(fd, crate::sys::POLLIN)
}

impl App<'_> {
    /// (Re)connect the current host. The connection is opened on a thread
    /// and the loop goes on (keys, drawing): a cached host shows at once,
    /// and holding Tab never waits for the network. `finish_connect` takes
    /// the connection when the thread is done.
    fn connect_host(&mut self) {
        if !self.st.tty {
            return self.st.connect_host();
        }
        self.st.conn = None;
        self.st.prefill = None;
        let retry = self.st.is_retry();
        let since = self.st.switch_state();
        self.st.connecting = true;
        let (addr, token) = (self.st.hosts[self.st.host_i].addr.clone(), self.st.hosts[self.st.host_i].token.clone());
        self.st.auth_err = None;
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = self.wake.as_ref().and_then(|w| w.try_clone().ok());
        std::thread::spawn(move || {
            // after a newer switch nobody listens: the connection is dropped
            if tx.send(crate::auth::open(&addr, &token, 3000)).is_ok()
                && let Some(mut w) = wake
            {
                let _ = io::Write::write(&mut w, b"c");
            }
        });
        self.opening = Some(Opening { host_i: self.st.host_i, retry, since, rx });
    }

    /// Take the connection the thread opened, if it is done. True when it was.
    fn finish_connect(&mut self) -> bool {
        let Some(op) = self.opening.as_ref() else { return false };
        let res = match op.rx.try_recv() {
            Ok(r) => r,
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(ConnError::Closed),
        };
        let Some(op) = self.opening.take() else { return false };
        if op.host_i != self.st.host_i {
            return false;
        }
        self.st.connecting = false;
        match res {
            Ok(cn) => {
                self.st.connected(cn, op.retry);
                self.st.start_prefill(op.since);
            }
            Err(ConnError::Auth(why)) => self.st.auth_failed(why),
            Err(_) => self.st.connect_failed(),
        }
        true
    }

    fn run(&mut self) -> io::Result<()> {
        let mut t = term::Term::default();
        t.mouse = self.mouse;
        // a first guess at light or dark until the terminal answers
        if let Some(light) = std::env::var("COLORFGBG").ok().and_then(|v| btheme::colorfgbg_light(&v)) {
            btheme::set_light(light);
        }
        if btheme::is_auto()
            && let Some(light) = os_light()
        {
            self.st.os_scheme = true;
            btheme::set_light(light);
        }
        t.enter();
        self.st.tty = true;
        term::set_active(Some(&t));
        let r = self.run_loop(&t);
        term::set_active(None);
        t.leave();
        r
    }

    fn run_loop(&mut self, t: &term::Term) -> io::Result<()> {
        let (wake_r, wake_w) = LocalStream::pair()?;
        wake_r.set_nonblocking(true)?;
        wake_w.set_nonblocking(true)?;
        term::install_signals(wake_w.as_raw_fd());
        self.wake = wake_w.try_clone().ok();
        self.connect_host();
        let mut next_local_ns = sys::mono_ns() + 300_000_000;
        let mut dirty = true;
        let mut last_draw_ns = 0u64;
        // a live sample held back by the update_ms limit, drawn at this time
        let mut held_ns = 0u64;
        let mut last_age_s = 0;
        let mut stdout = io::stdout();
        let mut kb = [0u8; input::READ_MAX];
        let mut pfds: Vec<crate::sys::PollFd> = Vec::with_capacity(3 + fleet::MAX_HOSTS);
        let mut next_bg_query_ns = sys::mono_ns() + BG_QUERY_NS;
        let mut next_btop_poll_ns = sys::mono_ns() + BTOP_POLL_NS;
        while !self.st.quit && !term::QUIT.load(Ordering::Relaxed) {
            // follow_btop: a theme switch (Omarchy's) or an edit to btop.conf
            if sys::mono_ns() >= next_btop_poll_ns {
                next_btop_poll_ns = sys::mono_ns() + BTOP_POLL_NS;
                if btheme::poll_btop() {
                    self.st.sync_btop_opts();
                    dirty = true;
                }
            }
            // auto theme: ask a terminal that answered before again now and
            // then, since not every one reports a change by itself
            if sys::mono_ns() >= next_bg_query_ns {
                next_bg_query_ns = sys::mono_ns() + BG_QUERY_NS;
                if btheme::is_auto() && (self.st.bg_known || self.st.scheme_reports) {
                    let _ = stdout.write_all(term::BG_QUERY.as_bytes());
                    let _ = stdout.flush();
                }
                if btheme::is_auto()
                    && self.st.os_scheme
                    && !self.st.bg_known
                    && let Some(light) = os_light()
                {
                    dirty |= btheme::set_light(light);
                }
            }
            let (w, h) = t.size();
            if w != self.scr.w || h != self.scr.h {
                self.scr.resize(w, h);
                dirty = true;
                if self.st.mode != Mode::Live {
                    self.st.z_dirty = true;
                }
            }
            // after the history fill-in: its answer is the next result frame
            if self.st.mode != Mode::Live && self.st.prefill.is_none() && (self.st.z_dirty || sys::mono_ns() - self.st.z_last_ns > 30_000_000_000) {
                self.st.refresh_zoom(graph_width(self.scr.w), self.scr.w);
            }
            if !self.st.have_data && self.st.conn.is_some() && !self.st.slow_painted && sys::mono_ns().saturating_sub(self.st.connect_ns) > 10_000_000_000 {
                self.st.slow_painted = true; // "still waiting for data from …"
                dirty = true;
            }
            if (self.st.cached_at != 0 || self.st.jobs.cached_at != 0 || self.st.agents.cached_at != 0 || self.st.show_fleet) && sys::now() != last_age_s {
                last_age_s = sys::now(); // the "cached Ns ago" label ticks
                dirty = true;
            }
            if term::REDRAW_ALL.swap(false, Ordering::Relaxed) {
                // back from ^Z: the terminal was in another state meanwhile
                self.scr.invalidate();
                dirty = true;
            }
            if dirty {
                self.st.draw(&mut self.scr);
                // drawn either way: the drawing decides what is asked for below
                if !self.st.settling() {
                    self.bytes_out += self.scr.flush(&mut stdout) as u64;
                    self.frames += 1;
                    last_draw_ns = sys::mono_ns();
                    held_ns = 0;
                }
                dirty = false;
            }
            // ask for what the frame just drawn shows (the drawing decides
            // which boxes are on screen) before waiting: right after connecting
            // the daemon's cached process scan and sensors then arrive at
            // once instead of after the next live sample, up to a second later
            if self.st.show_jobs
                && let Some(cn) = self.st.conn.as_mut()
            {
                let groups = self.st.info.get("job_groups") == Some("1");
                self.st.jobs.maybe_request(cn, groups);
            }
            if self.st.show_agents
                && let Some(cn) = self.st.conn.as_mut()
            {
                self.st.agents.maybe_request(cn);
            }
            if !self.st.show_jobs
                && !self.st.show_agents
                && !self.st.show_fleet
                && let Some(cn) = self.st.conn.as_mut()
            {
                let eff_s = if btheme::opts().update_ms > 0 { self.st.interval_s.max((btheme::opts().update_ms / 1000).max(1)) } else { self.st.interval_s };
                self.st.pv.maybe_request(cn, &self.st.info, eff_s);
            }
            // stdin, wake pipe, the main connection (fd -1 when there is
            // none: poll skips it), then the fleet view's connections
            pfds.clear();
            pfds.push(pfd(term::input_fd()));
            pfds.push(pfd(wake_r.as_raw_fd()));
            pfds.push(pfd(self.st.conn.as_ref().map_or(-1, Conn::fd)));
            let mut timeout: i32 = 1000;
            let sub = self.st.fleet_sub();
            if let Some(f) = self.st.fleet.as_mut() {
                f.set_sub(sub);
                f.fds(&mut pfds);
                timeout = timeout.min(f.timeout_ms());
            }
            if self.st.local.is_some() {
                let now = sys::mono_ns();
                timeout = if next_local_ns > now { ((next_local_ns - now) / 1_000_000 + 1) as i32 } else { 0 };
            }
            if self.st.reconnect_at_ns != 0 {
                let now = sys::mono_ns();
                let until = if self.st.reconnect_at_ns > now { ((self.st.reconnect_at_ns - now) / 1_000_000 + 1) as i32 } else { 0 };
                timeout = timeout.min(until);
            }
            if held_ns != 0 {
                timeout = timeout.min((held_ns.saturating_sub(sys::mono_ns()) / 1_000_000) as i32 + 1);
            }
            if self.st.settle_until_ns != 0 {
                timeout = timeout.min((self.st.settle_until_ns.saturating_sub(sys::mono_ns()) / 1_000_000) as i32 + 1);
            }
            // a held lone ESC is a typed Escape once no sequence follows:
            // wake for it instead of waiting for the next key
            if self.st.key_pend.len() == 1 {
                let left = (self.st.key_pend_ns + input::ESC_JOIN_NS).saturating_sub(sys::mono_ns());
                timeout = timeout.min((left / 1_000_000) as i32 + 1);
            }
            poll_fds(&mut pfds, timeout);
            if self.finish_connect() {
                dirty = true;
            }
            if self.st.prefill.as_ref().is_some_and(|pf| sys::mono_ns().saturating_sub(pf.at_ns) > self.st.prefill_ns) {
                self.st.end_prefill();
                dirty = true;
            }
            if self.st.take_lone_esc() {
                dirty = true;
            }
            if held_ns != 0 && sys::mono_ns() >= held_ns {
                dirty = true;
            }
            // held back after a switch: show what there is once the wait ends
            if self.st.settle_until_ns != 0 && sys::mono_ns() >= self.st.settle_until_ns {
                dirty = true;
            }
            let rev = |i: usize| pfds[i].revents;
            // the terminal went away (hangup, closed or invalid fd): leave
            // instead of spinning on a poll that returns at once
            if rev(0) & (crate::sys::POLLHUP | crate::sys::POLLERR | crate::sys::POLLNVAL) != 0 && rev(0) & crate::sys::POLLIN == 0 {
                break;
            }
            if rev(0) & crate::sys::POLLIN != 0 {
                let n = term::read_fd(term::input_fd(), &mut kb);
                if n < 0 && matches!(io::Error::last_os_error().kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                    continue; // ^Z and back, a resize
                }
                if n <= 0 {
                    break;
                }
                dirty |= self.st.on_keys(&kb[..n as usize]);
                if std::mem::take(&mut self.st.want_connect) {
                    self.connect_host();
                }
            }
            if rev(1) & crate::sys::POLLIN != 0 {
                let _ = io::Read::read(&mut &wake_r, &mut kb);
                dirty = true;
            }
            let net = rev(2);
            let show_fleet = self.st.show_fleet;
            if let Some(f) = self.st.fleet.as_mut() {
                if f.handle(&pfds[3..]) && show_fleet {
                    dirty = true;
                }
                if f.tick() && show_fleet {
                    dirty = true;
                }
            }
            if net & (crate::sys::POLLIN | crate::sys::POLLHUP) != 0
                && let Some(cn) = self.st.conn.as_mut()
            {
                // timeout/interrupt: nothing new yet, the liveness check decides
                let mut closed = false;
                let mut at_once = false;
                match cn.fill(0) {
                    Ok(true) => {
                        self.st.last_frame_ns = sys::mono_ns();
                        at_once = self.st.drain_frames();
                    }
                    Ok(false) | Err(ConnError::Io(_)) | Err(ConnError::Corrupt) => {
                        self.st.conn_lost("closed");
                        closed = true;
                    }
                    Err(_) => {}
                }
                let min_ns = btheme::opts().update_ms as u64 * 1_000_000;
                if closed || at_once || min_ns == 0 || sys::mono_ns().saturating_sub(last_draw_ns) >= min_ns {
                    dirty = true;
                } else {
                    // a live sample inside the limit: draw it when the limit
                    // ends, not at the next sample (which would skip a beat)
                    held_ns = last_draw_ns + min_ns;
                }
            }
            // a connection that silently died (network change, sleep) sends
            // nothing: live frames arrive every interval, so give up after 3
            // intervals or 10 s, whichever is longer
            if self.st.conn.is_some() {
                let quiet = (3 * self.st.interval_s as u64 * 1_000_000_000).max(10_000_000_000);
                if sys::mono_ns().saturating_sub(self.st.last_frame_ns) > quiet {
                    self.st.conn_lost("went silent");
                    dirty = true;
                }
            }
            if self.st.reconnect_at_ns != 0 && sys::mono_ns() >= self.st.reconnect_at_ns {
                self.st.reconnect_at_ns = 0;
                self.connect_host();
                dirty = true;
            }
            if self.st.local.is_some() && sys::mono_ns() >= next_local_ns {
                self.st.local_sample();
                let step_ns =
                    if btheme::opts().update_ms > 0 { btheme::opts().update_ms as u64 * 1_000_000 } else { self.st.interval_s as u64 * 1_000_000_000 };
                next_local_ns = sys::mono_ns() + step_ns;
                dirty = true;
            }
        }
        Ok(())
    }

    /// Render one frame as text (tests and screenshots).
    fn dump(&mut self, spec: &str, ansi: bool, keys: Option<&[u8]>, scroll: usize) -> io::Result<()> {
        let (w, h) = dump_size(spec).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("bad --dump size '{spec}' (want WxH)")))?;
        self.scr.resize(w, h);
        let st = &mut self.st;
        if st.show_fleet {
            // one live frame from every host, at most 3 s, then the agents or
            // jobs shown, at most 3 s more
            let sub = st.fleet_sub();
            if let Some(f) = st.fleet.as_mut() {
                f.gather(3000);
                if sub != fleet::Sub::Cards {
                    f.gather_sub(sub, 3000);
                }
            }
        } else {
            let n0 = st.live_n;
            st.connect_host();
            // gather 2 samples, at most 2.5 s; the jobs and agents views
            // take the whole time (their answers and totals come later)
            let until = sys::mono_ns() + 2_500_000_000;
            let lists = st.show_jobs || st.show_agents;
            while sys::mono_ns() < until && !(st.live_n - n0 >= 2 && !lists) {
                if st.local.is_some() {
                    st.local_sample();
                    if st.live_n - n0 < 2 || lists {
                        std::thread::sleep(std::time::Duration::from_secs(st.interval_s as u64));
                    }
                } else if let Some(cn) = st.conn.as_mut() {
                    if st.show_jobs {
                        st.jobs.maybe_request(cn, st.info.get("job_groups") == Some("1"));
                    }
                    if st.show_agents {
                        st.agents.maybe_request(cn);
                    }
                    let gone = matches!(cn.fill(200), Ok(false) | Err(ConnError::Io(_)) | Err(ConnError::Corrupt));
                    st.drain_frames();
                    if gone {
                        break;
                    }
                } else {
                    // auth failed or no connection: nothing more comes
                    break;
                }
            }
        }
        if st.mode != Mode::Live {
            st.refresh_zoom(graph_width(w), w);
            let t_end = sys::mono_ns() + 3_000_000_000;
            while st.z.n == 0 && sys::mono_ns() < t_end {
                let Some(cn) = st.conn.as_mut() else { break };
                let _ = cn.fill(200);
                st.drain_frames();
            }
        }
        st.draw(&mut self.scr);
        // --scroll N: card rows (fleet) or page rows (host view) scrolled
        if scroll > 0 {
            if st.show_fleet {
                if let Some(f) = st.fleet.as_mut() {
                    f.scroll = scroll;
                }
            } else {
                st.vscroll = scroll;
            }
            st.draw(&mut self.scr);
        }
        // --keys: keys pressed before the screenshot (o, sort keys, arrows,
        // mouse reports such as "\e[<65;10;5M" for a wheel step down)
        if let Some(ks) = keys {
            let mut i = 0;
            while i < ks.len() {
                let n = input::parse_key(&ks[i..]).1.max(1).min(ks.len() - i);
                st.on_keys(&ks[i..i + n]);
                if std::mem::take(&mut st.want_connect) {
                    st.connect_host();
                }
                st.draw(&mut self.scr);
                i += n;
            }
        }
        // the process and sensors boxes ask once they are on screen
        if !st.show_fleet && !st.show_jobs && !st.show_agents && (st.pv.want_procs || st.pv.want_sensors) {
            if st.local.is_some() {
                st.local_panels();
                if st.pv.want_procs {
                    std::thread::sleep(std::time::Duration::from_secs(1)); // a second scan: rates
                    st.local_panels();
                }
            } else if let Some(cn) = st.conn.as_mut() {
                st.pv.maybe_request(cn, &st.info, st.interval_s);
                let t_end = sys::mono_ns() + 4_000_000_000;
                loop {
                    let pv = &st.pv;
                    let waiting = (pv.want_procs && panels::supports_procs(&st.info) && (!pv.have_procs || pv.hdr.window == 0.0))
                        || (pv.want_sensors && panels::supports_sensors(&st.info) && !pv.have_sensors);
                    if !waiting || sys::mono_ns() >= t_end {
                        break;
                    }
                    let Some(cn) = st.conn.as_mut() else { break };
                    match cn.fill(200) {
                        Ok(false) | Err(ConnError::Io(_)) | Err(ConnError::Corrupt) => break,
                        _ => {}
                    }
                    st.drain_frames();
                    let Some(cn) = st.conn.as_mut() else { break };
                    st.pv.maybe_request(cn, &st.info, st.interval_s); // rates: a second answer
                }
            }
            st.draw(&mut self.scr);
        }
        let mut out = io::BufWriter::new(io::stdout().lock());
        let mut line: Vec<u8> = Vec::with_capacity(w * 64);
        for y in 0..h {
            line.clear();
            let mut cur: Option<Style> = None;
            for c in &self.scr.back[y * w..(y + 1) * w] {
                if c.ch == term::WIDE_TAIL {
                    continue;
                }
                if ansi && cur != Some(c.st) {
                    Screen::sgr(&mut line, c.st);
                    cur = Some(c.st);
                }
                let mut tmp = [0u8; 4];
                line.extend_from_slice(c.ch.encode_utf8(&mut tmp).as_bytes());
            }
            if ansi {
                line.extend_from_slice(b"\x1b[0m");
            } else {
                while line.last() == Some(&b' ') {
                    line.pop();
                }
            }
            out.write_all(&line)?;
            out.write_all(b"\n")?;
        }
        writeln!(out, "----")?;
        out.flush()
    }
}

/// macOS's appearance (light or dark) when bedside runs on this Mac, not
/// over SSH: `defaults` prints "Dark" in dark mode and fails in light mode.
fn os_light() -> Option<bool> {
    if !cfg!(target_os = "macos") || std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return None;
    }
    os_dark().map(|dark| !dark)
}

/// What `defaults read -g AppleInterfaceStyle` reads, read in process:
/// running `defaults` (asked every 5 s while the terminal does not report
/// its colours) cost about 10 ms of CPU a time.
#[cfg(target_os = "macos")]
fn os_dark() -> Option<bool> {
    use crate::collect::darwin as d;
    let key = d::cfstr("AppleInterfaceStyle");
    // SAFETY: key is a CFString and the domain constants are CoreFoundation's;
    // the result follows the Create rule (owned by Cf).
    let v =
        d::Cf::new(unsafe { d::CFPreferencesCopyValue(key.ptr(), d::kCFPreferencesAnyApplication, d::kCFPreferencesCurrentUser, d::kCFPreferencesAnyHost) });
    Some(v.is_some_and(|v| d::to_string(v.ptr()).trim().eq_ignore_ascii_case("dark")))
}

#[cfg(not(target_os = "macos"))]
fn os_dark() -> Option<bool> {
    None
}

/// How often the auto theme re-asks the terminal for its colour scheme.
const BG_QUERY_NS: u64 = 5_000_000_000;

/// How often `follow_btop` looks at btop's config and theme for changes.
const BTOP_POLL_NS: u64 = 2_000_000_000;
/// How long the history fill-in after connecting may take before it is
/// given up (live samples are held meanwhile).
const PREFILL_NS: u64 = 5_000_000_000;

struct Prefill {
    since: Option<i64>,
    /// the host's info has arrived
    info: bool,
    /// the query is sent; the next `R`/`C` is its answer
    sent: bool,
    at_ns: u64,
}

/// After a switch, how long frames wait for the host's data before an
/// incomplete one ("connecting", "loading") is shown: a host that answers
/// sooner goes straight from the previous screen to its full one.
const SETTLE_NS: u64 = 100_000_000;

/// Zoom levels `--zoom` accepts (0 = live .. 4 = 1 month).
pub const ZOOM_LEVELS: usize = Mode::ALL.len();

pub fn main(cfg: &Config, host: Option<&str>, dump: Option<Dump>, opts: Opts) -> io::Result<()> {
    term::set_truecolor(dump.as_ref().is_some_and(|d| d.ansi) || term::detect_truecolor());
    btheme::apply_config(cfg.btop_opts, cfg.btop_text.clone(), &cfg.theme_entries);
    let mut st = State::new(cfg);
    if dump.is_none() && !cfg.config_path.as_os_str().is_empty() {
        st.persist_cfg = Some(cfg.config_path.clone());
    }
    // from the resolved options: btop.conf's when following it
    st.sync_btop_opts();
    set_privacy(opts.privacy);
    if let Some(s) = &opts.style {
        st.style = if s == "classic" { ViewStyle::Classic } else { ViewStyle::Btop };
    }
    st.hosts.push(Host { name: "local".into(), addr: cfg.socket.clone(), token: String::new() });
    // a hosts entry for this machine (its tailnet address) would be a second
    // tab of the same host: the local socket already is it
    let mut self_name = None;
    for h in &cfg.hosts {
        if sys::is_local_addr(&h.addr) {
            self_name = Some(h.name.as_str());
            continue;
        }
        st.hosts.push(h.clone());
    }
    if let Some(h) = host
        && self_name != Some(h)
    {
        match st.hosts.iter().position(|x| x.name == h) {
            Some(i) => st.host_i = i,
            None => {
                st.hosts.push(Host { name: h.into(), addr: h.into(), token: String::new() });
                st.host_i = st.hosts.len() - 1;
            }
        }
    }
    if opts.fleet {
        st.toggle_fleet();
    }
    let mut app = App { scr: Screen::default(), st, frames: 0, bytes_out: 0, mouse: cfg.mouse && !opts.no_mouse, opening: None, wake: None };
    if let Some(d) = dump {
        if d.zoom > 0 {
            app.st.mode = Mode::ALL[(d.zoom as usize).min(4)];
        }
        app.st.show_jobs = d.jobs;
        app.st.show_agents = d.agents && !d.jobs;
        return app.dump(&d.spec, d.ansi, d.keys.as_deref(), d.scroll);
    }
    let t0 = sys::mono_ns();
    app.run()?;
    if sys::getenv("BEDSIDE_STATS").is_some() {
        let (cpu_us, rss_kib) = crate::sys::rusage();
        let wall_s = (sys::mono_ns() - t0) as f64 / 1e9;
        eprintln!(
            "tui: {wall_s:.1}s wall, {} ms CPU ({:.3}% of a core), max RSS {rss_kib} KiB, {} frames, {} bytes out",
            cpu_us / 1000,
            cpu_us as f64 / 1e4 / wall_s,
            app.frames,
            app.bytes_out
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn os_dark_reads_what_defaults_prints() {
        let out =
            std::process::Command::new("/usr/bin/defaults").args(["read", "-g", "AppleInterfaceStyle"]).stderr(std::process::Stdio::null()).output().unwrap();
        let dark = out.status.success() && String::from_utf8_lossy(&out.stdout).trim().eq_ignore_ascii_case("dark");
        assert_eq!(os_dark(), Some(dark));
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(&*human(660.0, ""), "660B");
        assert_eq!(&*human(7.1 * 1024.0 * 1024.0 * 1024.0, ""), "7.1G");
        assert_eq!(&*human(512.0 * 1048576.0, "/s"), "512M/s");
        assert_eq!(&*watts_str(4.25), "4.2W");
        assert_eq!(&*watts_str(142.0), "142W");
        let s = sf!(4, "héllo");
        assert_eq!(&*s, "hél");
        assert_eq!(Mode::Live.step(-1), Mode::Live);
        assert_eq!(Mode::H1.step(1), Mode::D1);
    }

    #[test]
    fn hist_ring_pads_left() {
        let mut h = Hist::default();
        h.push(Some(1.0));
        h.push(None);
        h.push(Some(3.0));
        assert_eq!(h.at(5, 0), None);
        assert_eq!(h.at(5, 2), Some(1.0));
        assert_eq!(h.at(5, 3), None);
        assert_eq!(h.at(5, 4), Some(3.0));
        assert_eq!(h.max(5), 3.0);
        assert_eq!(ZSrc(&[1.0, f32::NAN, 2.0]).at(4, 3), Some(2.0));
    }

    #[test]
    fn keys_zoom_direction() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.hosts.push(Host { name: "local".into(), addr: String::new(), token: String::new() });
        st.on_keys(b"-");
        assert_eq!(st.mode, Mode::H1);
        st.on_keys(b"--+");
        assert_eq!(st.mode, Mode::D1);
        st.on_keys(b"\x1b[D");
        assert_eq!(st.offset, 43200);
        st.on_keys(b"g");
        assert_eq!((st.mode, st.offset), (Mode::Live, 0));
        st.on_keys(b"b");
        assert_eq!(st.style, ViewStyle::Classic);
        st.on_keys(b"r");
        assert!(st.want_connect);
    }

    /// `S` in the `?` overlay opens the storage page: it draws inside the
    /// screen at every size; on the local host a change is written into the
    /// config file (nothing else in it changes); remote hosts are read-only.
    #[test]
    fn classic_panel_count_matches_a_dry_measure() {
        let cfg = Config::default();
        for case in 0..3 {
            let mut st = fake_state(&cfg, case == 1);
            if case == 2 {
                // no GPU, no disks
                st.dir.set_all([("cpu", 1), ("n.eno1.rx", 1)].into_iter());
            }
            let mut s = Screen::default();
            s.resize(100, 40);
            let mut np = 0;
            while st.panel(np, &mut P { scr: &mut s, x: 0, w: 60, y: 0, dry: true, lines: 0 }, 0).is_some() {
                np += 1;
            }
            assert_eq!(st.panel_count(16), np, "case {case}");
            assert!(np >= if case == 2 { 3 } else { 5 }, "case {case}: {np}");
        }
    }

    #[test]
    fn storage_page_too_small_says_so_and_still_closes() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        let mut s = Screen::default();
        for (w, h) in [(23, 30), (80, 7), (20, 6), (12, 1)] {
            st.open_storage();
            s.resize(w, h);
            st.draw(&mut s);
            assert!(screen_has(&s, "storage: too"), "{w}x{h}");
            assert_eq!(s.clipped, 0, "{w}x{h}");
            assert!(st.on_keys(b"q") && !st.show_storage);
            st.draw(&mut s);
            assert!(!screen_has(&s, "storage: too"), "{w}x{h}");
        }
    }

    #[test]
    fn storage_page_edits_the_local_config_and_stays_inside() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        let mut info = st.info.as_str().to_string();
        info.push_str("store.raw=9646899,2306867,2592000,,102\nstore.1m=2306867,207564,63072000,,31\nstore.15m=239718,6553,315360000,,6\nstore.jobs=223129,42803,15552000,,5\nstore.total=12416613,2563787,,,144\n");
        st.info.set(info.as_bytes());
        let dir = crate::store::TmpDir::new("tui-storage");
        let file = dir.0.join("config.toml");
        std::fs::write(&file, "# mine\nstyle = \"btop\"\n[retention]\nraw = 30   # a month\n").unwrap();
        st.persist_cfg = Some(file.clone());
        assert!(st.on_keys(b"?S"));
        assert!(st.show_storage && !st.show_help);
        let mut s = Screen::default();
        let sizes = [(24, 8), (30, 10), (38, 12), (45, 49), (60, 20), (70, 9), (80, 24), (120, 40), (200, 60)];
        // the page adds no write outside the screen to what the view below makes
        let inside = |st: &mut State, s: &mut Screen, what: &str| {
            for style in [ViewStyle::Btop, ViewStyle::Classic] {
                st.style = style;
                for (w, h) in sizes {
                    s.resize(w, h);
                    st.show_storage = false;
                    s.clear();
                    s.clipped = 0;
                    st.draw(s);
                    let below = s.clipped;
                    st.show_storage = true;
                    s.clear();
                    s.clipped = 0;
                    st.draw(s);
                    assert_eq!(s.clipped, below, "{what} {style:?} {w}x{h}");
                }
            }
            st.style = ViewStyle::Btop;
        };
        inside(&mut st, &mut s, "local");
        s.resize(100, 30);
        s.clear();
        st.draw(&mut s);
        assert!(screen_has(&s, "storage") && screen_has(&s, "9.2 MiB") && screen_has(&s, "‹30 d›"), "local, raw retention selected");
        assert!(st.hits.has(Act::StorageRow(1)));
        // raw retention 30 -> 60 d, raw budget off -> 10 MiB -> 25 MiB
        assert!(st.on_keys(b"+j++"));
        assert!(st.storage.dirty());
        s.clear();
        st.draw(&mut s);
        assert!(screen_has(&s, "60 d*") && screen_has(&s, "unsaved"));
        assert!(st.on_keys(b"\r"));
        assert!(!st.storage.dirty() && st.storage.msg.starts_with("saved to"), "{}", st.storage.msg);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "# mine\nstyle = \"btop\"\n[retention]\nraw = 60   # a month\n\n[budget]\nraw = \"25M\"\n");
        // tap: select the total budget, tap again to step it
        assert!(st.act(Act::StorageRow(8)));
        assert_eq!(st.storage.sel, 8);
        assert!(st.act(Act::StorageRow(8)));
        assert_eq!(st.storage.edit.unwrap().budgets.total, Some(10 << 20));
        assert!(st.on_keys(b"q") && !st.show_storage);
        // a remote host: read-only, nothing written
        st.hosts.push(Host { name: "nas".into(), addr: "192.0.2.9:7777".into(), token: String::new() });
        st.host_i = 1;
        let before = std::fs::read_to_string(&file).unwrap();
        assert!(st.on_keys(b"?S"));
        assert!(st.storage.edit.is_none());
        assert!(st.on_keys(b"+\r"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        inside(&mut st, &mut s, "remote");
        s.resize(100, 30);
        s.clear();
        st.draw(&mut s);
        assert!(screen_has(&s, "read-only") && !screen_has(&s, "‹"));
        // a host whose daemon sends no storage figures says so
        st.info.set(b"host=nas\n");
        s.clear();
        st.draw(&mut s);
        assert!(screen_has(&s, "does not report storage"));
    }

    #[test]
    fn layout_stays_put_when_panel_heights_fluctuate() {
        // Greedy assignment flips between these two height sets (L R L R vs
        // L R R L); the sticky layout must not.
        let frame = std::cell::Cell::new(0usize);
        let mut measure = |gh: usize, out: &mut [usize]| {
            let src = if frame.get().is_multiple_of(2) { [10, 10, 5, 5] } else { [10, 9, 5, 5] };
            for (o, x) in out.iter_mut().zip(src) {
                *o = x + gh;
            }
            4
        };
        let mut h = [0usize; 16];
        let key = LayoutKey { w: 160, h: 50, np: 4, ..LayoutKey::default() };
        let mut l = Layout::default();
        l.plan(key, 50, 2, &mut measure, &mut h);
        let (side0, gh0) = (l.side, l.gh);
        frame.set(1);
        let mut fresh = Layout::default();
        fresh.plan(key, 50, 2, &mut measure, &mut h);
        assert_ne!(side0[..4], fresh.side[..4]);
        for i in 0..20 {
            frame.set(i);
            l.plan(key, 50, 2, &mut measure, &mut h);
            assert_eq!(side0[..4], l.side[..4]);
            assert_eq!(gh0, l.gh);
        }
        // too tight for the cached gh: shrink gh, keep the columns
        l.plan(key, 2 + 15 + 2 * gh0 - 2, 2, &mut measure, &mut h);
        assert_eq!(side0[..4], l.side[..4]);
        assert!(l.gh < gh0);
        // a new terminal size re-plans
        l.plan(LayoutKey { w: 100, h: 50, np: 4, ..LayoutKey::default() }, 50, 2, &mut measure, &mut h);
        assert_eq!(l.key.w, 100);
    }

    /// Draw from a synthetic directory (no daemon) and check the layout.
    #[test]
    fn render_two_columns() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.style = ViewStyle::Classic;
        st.have_data = true;
        st.hosts.push(Host { name: "local".into(), addr: String::new(), token: String::new() });
        st.info.set(b"host=testbox\ncpu=Test CPU\ngpu.g0=Test GPU\nif.eth0=ether\nprice_per_kwh=0.5\ninterval=1\n");
        let names =
            ["cpu", "c.0", "c.1", "c.2", "c.3", "mem.used", "mem.total", "p.pkg", "g0.u", "g0.pw", "g0.pl", "g0.mem", "g0.memt", "n.eth0.rx", "n.eth0.tx"];
        st.dir.set_all(names.iter().map(|&n| (n, 1)));
        let vals = [42, 10, 95, 50, 70, 4096, 16384, 60, 80, 200, 300, 1000, 8000, 100, 50];
        st.dir.vals.copy_from_slice(&vals.map(|v| v as i64));
        st.interval_s = 1;
        for _ in 0..5 {
            st.push_hist();
        }
        let mut s = Screen::default();
        s.resize(120, 40);
        st.draw(&mut s);
        let row = |y: usize| s.back[y * 120..(y + 1) * 120].iter().map(|c| c.ch).collect::<String>().trim_end().to_string();
        let all = (0..40).map(row).collect::<Vec<_>>().join("\n");
        assert!(row(0).starts_with("testbox") && row(0).contains("↯260W"), "{all}");
        assert!(row(1).starts_with("─ Test CPU ─"), "{all}");
        assert!(all.contains("─ Test GPU ─"), "{all}");
        assert!(all.contains("─ Power ─") && all.contains("260W total · CPU+GPU"), "{all}");
        assert!(all.contains("max c1 95%  ·  1 of 4 ≥90%"), "{all}");
        assert!(all.contains("95%") && all.contains(" 10%"), "{all}");
        assert!(all.contains("▼ 100K/s"), "{all}");
        assert!(all.contains("≈"), "{all}"); // estimated wall cost
        assert!(all.contains("q quits · live · +/- zoom"), "{all}");
    }

    /// Regressions (hostile-daemon `extremes`): `boot=-1e300` overflowed the
    /// uptime subtraction; `d.u`, `n.rx`, `n.tx` and `fs.size` sliced past
    /// their ends; a result frame near i64::MAX overflowed the zoom end.
    #[test]
    fn hostile_names_and_info_draw_without_panicking() {
        let cfg = Config::default();
        for boot in ["-1e300", "1e300", "-9223372036854775808", "nan"] {
            let mut st = btop::tests::fake_state(&cfg, false);
            let mut names: Vec<String> = st.dir.names.clone();
            names.extend(["n.rx", "n.tx", "d.u", "fs.size", "n.rxtot", "fs..size", "d..u"].map(String::from));
            st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
            for v in st.dir.vals.iter_mut() {
                *v = 50;
            }
            st.tracks.sync(&st.dir.names);
            st.info.set(format!("host=x\nos=linux\ncpu=C\nboot={boot}\ngpu.=x\nif.=ether\nif.n=ether\n").as_bytes());
            let mut s = Screen::default();
            for style in [ViewStyle::Btop, ViewStyle::Classic] {
                st.style = style;
                for (w, h) in [(160, 50), (80, 24), (40, 12)] {
                    s.resize(w, h);
                    s.clear();
                    st.draw(&mut s);
                }
            }
        }
    }

    /// Regression R4: at privacy 2 the classic disk panel looked up the
    /// rates of the masked name (`d.disk1.r`) and showed 0 B.
    #[test]
    fn classic_disk_rates_use_the_real_device_at_privacy_2() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.style = ViewStyle::Classic;
        st.have_data = true;
        st.hosts.push(Host { name: "local".into(), addr: String::new(), token: String::new() });
        st.info.set(b"host=testbox\ncpu=Test CPU\ninterval=1\n");
        let names = ["cpu", "mem.used", "mem.total", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w"];
        st.dir.set_all(names.iter().map(|&n| (n, 1)));
        st.dir.vals.copy_from_slice(&[42, 4096, 16384, 30, 4096, 8192]);
        st.interval_s = 1;
        st.push_hist();
        set_privacy(2);
        let mut s = Screen::default();
        s.resize(160, 50);
        st.draw(&mut s);
        set_privacy(0);
        let all = (0..50).map(|y| s.back[y * 160..(y + 1) * 160].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n");
        assert!(all.contains("disk1"), "{all}");
        assert!(!all.contains("nvme0n1"), "{all}");
        assert!(all.contains("▼4.0M ▲8.0M"), "{all}");
    }

    // ------------------------------------------------ keys, mouse, scrolling

    use btop::tests::{fake_panels, fake_state, screen_has};

    fn screen_row(s: &Screen, y: usize) -> String {
        s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect()
    }

    fn click(st: &mut State, s: &mut Screen, x: usize, y: usize) -> bool {
        let mut changed = st.on_keys(format!("\x1b[<0;{};{}M", x + 1, y + 1).as_bytes());
        changed = st.on_keys(format!("\x1b[<0;{};{}m", x + 1, y + 1).as_bytes()) || changed;
        st.draw(s);
        changed
    }

    fn hit_of(st: &State, a: Act) -> Option<input::Hit> {
        st.hits.items.iter().copied().find(|h| h.act == a)
    }

    struct PrivacyGuard(u8);
    impl Drop for PrivacyGuard {
        fn drop(&mut self) {
            set_privacy(self.0);
        }
    }

    #[test]
    fn escape_sequences_are_parsed_whole() {
        use input::parse_key;
        assert!(matches!(parse_key(b"\x1bOQ").0, Key::Ss3(b'Q')));
        assert_eq!(parse_key(b"\x1bOQq").1, 3);
        let (k, n) = parse_key(b"\x1b[1;2Cx");
        assert_eq!(n, 6);
        assert!(matches!(k, Key::Csi { params: b"1;2", fin: b'C' }));
        assert_eq!(parse_key(b"\x1b[15~").1, 5);
        assert!(matches!(parse_key(b"\x1b[1;").0, Key::Incomplete));
        assert!(matches!(parse_key(b"\x1bO").0, Key::Incomplete));
        assert_eq!(parse_key(b"\x1bq").1, 2); // alt+q: not q
        assert_eq!(parse_key(b"\x1b\x1b[C").1, 1);
        assert!(matches!(parse_key(b"q").0, Key::Byte(b'q')));
    }

    #[test]
    fn f1_f2_and_modified_arrows_are_not_read_as_their_bytes() {
        // regression: F1 (ESC O P) cycled privacy, F2 (ESC O Q) quit and
        // shift+right (ESC [ 1 ; 2 C) switched to host 2
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        st.hosts.push(Host { name: "two".into(), addr: "/nonexistent-2".into(), token: String::new() });
        st.hosts.push(Host { name: "five".into(), addr: "/nonexistent-5".into(), token: String::new() });
        let priv0 = privacy();
        let _g = PrivacyGuard(priv0);
        for seq in [&b"\x1bOP"[..], b"\x1bOQ", b"\x1bOS", b"\x1b[1;2C", b"\x1b[1;5C", b"\x1b[15~", b"\x1b[2~", b"\x1b[1;2D"] {
            st.on_keys(seq);
            assert_eq!(privacy(), priv0);
            assert!(!st.quit);
            assert_eq!(st.host_i, 0);
            assert_eq!(st.mode, Mode::Live);
            assert!(!st.net_sync);
        }
        // a sequence split across two reads is still one key
        st.on_keys(b"\x1b[1;");
        st.on_keys(b"2Q");
        assert!(!st.quit);
        assert_eq!(privacy(), priv0);
        // plain arrows still work (left scrolls back), also in application mode
        st.on_keys(b"\x1b[D");
        assert_eq!(st.mode, Mode::H1);
        st.mode = Mode::Live;
        st.on_keys(b"\x1bOD");
        assert_eq!(st.mode, Mode::H1);
        st.on_keys(b"q");
        assert!(st.quit);
    }

    #[test]
    #[cfg(unix)]
    fn after_a_reconnect_the_status_says_so_until_data_arrives() {
        // regression: the status line was cleared on reconnect, so a stalled
        // daemon showed a plain "loading…"
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        // a daemon that accepts and never answers
        let path = format!("/tmp/bedside-test-stall-{}.sock", std::process::id());
        let _ = std::fs::remove_file(&path);
        let _l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        st.hosts[0].addr = path.clone();
        st.loaded = Some(0);
        st.have_data = true;
        st.conn_lost("went silent");
        st.connect_host();
        assert!(st.conn.is_some());
        assert!(st.status.contains("waiting for data"), "{}", st.status);
        // the first live frame clears it
        let mut lb = [0u8; 10];
        lb[..8].copy_from_slice(&1_800_000_000i64.to_le_bytes());
        st.on_live(&lb);
        assert!(st.status.is_empty());
        // a host switch (not a retry) starts with an empty status line
        st.set_status(format_args!("x"));
        st.loaded = Some(1);
        st.connect_host();
        assert!(st.status.is_empty(), "{}", st.status);
        st.conn = None;
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fmt_cut_keeps_what_fits_and_ends_a_cut_text_with_an_ellipsis() {
        assert_eq!(fmt_cut(10, format_args!("{} {}", "abc", 12)), "abc 12");
        assert_eq!(fmt_cut(10, format_args!("0123456789")), "0123456789"); // exactly full
        assert_eq!(fmt_cut(10, format_args!("0123456789a")), "0123456\u{2026}");
        // never inside a character: "é" (2 bytes) would straddle byte 7
        assert_eq!(fmt_cut(10, format_args!("abcdef{}", "ééé")), "abcdef\u{2026}");
        assert_eq!(fmt_cut(10, format_args!("€€€€")), "€€\u{2026}");
        assert_eq!(fmt_cut(2, format_args!("abc")), "a");
    }

    #[test]
    fn mac_memory_pressure_warns_from_level_2() {
        assert_eq!(mem_press_word(None), None);
        assert_eq!(mem_press_word(Some(1.0)), None);
        assert_eq!(mem_press_word(Some(2.0)), Some("warn"));
        assert_eq!(mem_press_word(Some(4.0)), Some("critical"));
        assert!(mem_press_label(None, None).is_none());
        assert!(mem_press_label(None, Some(1.0)).is_none());
        assert_eq!(mem_press_label(Some(25.0), Some(1.0)).map(|(s, w)| (s.to_string(), w)), Some(("25%".into(), false)));
        assert_eq!(mem_press_label(Some(55.0), Some(1.0)).map(|(s, w)| (s.to_string(), w)), Some(("55%".into(), true)));
        assert_eq!(mem_press_label(Some(68.0), Some(2.0)).map(|(s, w)| (s.to_string(), w)), Some(("68% warn".into(), true)));
        assert_eq!(mem_press_label(Some(91.0), Some(4.0)).map(|(s, w)| (s.to_string(), w)), Some(("91% critical".into(), true)));
        assert!(mem_press_label(None, Some(2.0)).is_none());
    }

    #[test]
    fn a_status_message_too_long_for_its_buffer_is_cut_with_an_ellipsis() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        let addr = format!("/private/var/folders/xy/{}/T/bedside-test/host-unknown/bedside.sock", "d".repeat(120));
        st.set_status(format_args!("cannot connect to {} ({}); retrying in {}s (r now)", "nope", addr, 1));
        assert!(st.status.starts_with("cannot connect to nope (/private"));
        assert!(st.status.ends_with("retrying in 1s (r now)")); // 191 bytes: fits
        let long = "€".repeat(300);
        st.set_status(format_args!("cannot connect to {long}"));
        assert!(st.status.len() <= STATUS_MAX && st.status.len() > STATUS_MAX - 6);
        assert!(st.status.ends_with("€\u{2026}"));
    }

    #[test]
    fn scrolling_back_stops_at_the_longest_retention() {
        // regression: h / left moved the window back without bound
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        st.mode = Mode::Mo1;
        for _ in 0..1000 {
            st.scroll(1);
        }
        assert_eq!(st.offset, cfg.tiers.m15.retention);
        st.scroll(-1);
        assert!(st.offset < cfg.tiers.m15.retention);
        for _ in 0..1000 {
            st.scroll(-1);
        }
        assert_eq!(st.offset, 0);
    }

    #[test]
    fn mouse_reports_sgr_and_legacy_releases_big_coordinates_split_reads() {
        use input::parse_key;
        let m = |b: &[u8]| match parse_key(b).0 {
            Key::Mouse(m) => m,
            k => panic!("{k:?}"),
        };
        // SGR press, release (final m), wheel, drag; 1-based in, 0-based out
        let (k, n) = parse_key(b"\x1b[<0;12;5Mq");
        assert_eq!(n, 10);
        assert!(matches!(k, Key::Mouse(Mouse { ev: Ev::Press, button: 0, x: 11, y: 4 })));
        assert_eq!(m(b"\x1b[<0;12;5m"), Mouse { ev: Ev::Release, button: 0, x: 11, y: 4 });
        assert_eq!(m(b"\x1b[<64;1;1M").ev, Ev::WheelUp);
        assert_eq!(m(b"\x1b[<65;1;1M").ev, Ev::WheelDown);
        assert_eq!(m(b"\x1b[<69;1;1M").ev, Ev::WheelDown); // with shift
        assert_eq!(m(b"\x1b[<32;3;8M"), Mouse { ev: Ev::Drag, button: 0, x: 2, y: 7 });
        assert_eq!(m(b"\x1b[<2;3;8m").ev, Ev::Release); // right button
        // coordinates past 223 (where legacy reports end)
        assert_eq!(m(b"\x1b[<0;300;250M"), Mouse { ev: Ev::Press, button: 0, x: 299, y: 249 });
        // malformed reports are dropped whole, never typed
        for b in [&b"\x1b[<0;1M"[..], b"\x1b[<0;1;2;3M", b"\x1b[<;1;1M", b"\x1b[<99999999999;1;1M"] {
            let (k, n) = parse_key(b);
            assert!(matches!(k, Key::Ignored));
            assert_eq!(n, b.len());
        }
        assert!(matches!(parse_key(b"\x1b[<0;12").0, Key::Incomplete));
        // legacy (X10): ESC [ M and three bytes + 32; release is button 3
        let (k, n) = parse_key(&[0x1b, b'[', b'M', 32, 32 + 10, 32 + 5, b'z']);
        assert_eq!(n, 6);
        assert!(matches!(k, Key::Mouse(Mouse { ev: Ev::Press, button: 0, x: 9, y: 4 })));
        assert_eq!(m(&[0x1b, b'[', b'M', 35, 33, 33]).ev, Ev::Release);
        assert_eq!(m(&[0x1b, b'[', b'M', 97, 33, 33]).ev, Ev::WheelDown);
        assert!(matches!(parse_key(&[0x1b, b'[', b'M', 32]).0, Key::Incomplete));
        assert!(matches!(parse_key(b"\x1b[M").0, Key::Incomplete));
    }

    #[test]
    fn mouse_reports_never_act_as_keys_split_or_in_bursts() {
        // coordinates are digits ('1'-'9' open hosts), 'q', 'p', ...: a report
        // cut by a read or a whole burst of them must not type any of it
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        st.hosts.push(Host { name: "two".into(), addr: "/nonexistent-2".into(), token: String::new() });
        let priv0 = privacy();
        let _g = PrivacyGuard(priv0);
        let mut s = Screen::default();
        s.resize(120, 40);
        st.draw(&mut s);
        // split anywhere inside an SGR report
        let rep = b"\x1b[<65;21;13M";
        for cut in 1..rep.len() {
            st.on_keys(&rep[..cut]);
            st.on_keys(&rep[cut..]);
            assert_eq!(st.key_pend.len(), 0);
        }
        // legacy report whose bytes are 'q', '2' and 'p'
        let leg = [0x1b, b'[', b'M', b'q', b'2', b'p'];
        for cut in 1..leg.len() {
            st.on_keys(&leg[..cut]);
            st.on_keys(&leg[cut..]);
        }
        // a burst cut by a full read right after an ESC
        let mut burst = vec![b'x'; input::READ_MAX]; // filler that does nothing
        let mut n = 0;
        while n + rep.len() <= burst.len() {
            burst[n..n + rep.len()].copy_from_slice(rep);
            n += rep.len();
        }
        *burst.last_mut().unwrap() = 0x1b;
        st.on_keys(&burst);
        assert_eq!(st.key_pend.len(), 1);
        st.on_keys(&rep[1..]);
        assert_eq!(st.key_pend.len(), 0);
        assert!(!st.quit);
        assert_eq!(privacy(), priv0);
        assert_eq!(st.host_i, 0);
        // one typed Escape closes an overlay by itself once no sequence
        // follows (the loop wakes for it), without a second key
        st.show_help = true;
        st.on_keys(b"\x1b");
        assert!(st.show_help && !st.take_lone_esc(), "not before the join window");
        st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
        assert!(st.take_lone_esc());
        assert!(!st.show_help && st.key_pend.is_empty());
        // a typed ESC is dropped when the next key comes later: that key works
        st.on_keys(b"\x1b");
        assert_eq!(st.key_pend.len(), 1);
        st.key_pend_ns = st.key_pend_ns.saturating_sub(2 * input::ESC_JOIN_NS);
        st.on_keys(b"p");
        assert_eq!(privacy(), (priv0 + 1) % 3);
        // an unfinished sequence longer than any reply is not waited for:
        // the keys after its introducer still work, nothing stays pending
        for intro in [&b"\x1b]"[..], b"\x1b[", b"\x1bO"] {
            st.show_help = false;
            let mut k = intro.to_vec();
            k.extend_from_slice(&[b'x'; input::KEY_PEND_MAX]);
            k.push(b'?');
            st.on_keys(&k);
            assert!(st.show_help && st.key_pend.is_empty(), "{intro:?}");
        }
        st.show_help = false;
    }

    #[test]
    fn clicks_sort_tags_footer_keys_nothing_else_drags_do_not_click() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, true);
        fake_panels(&mut st);
        let priv0 = privacy();
        let _g = PrivacyGuard(priv0);
        let mut s = Screen::default();
        s.resize(200, 55);
        st.draw(&mut s);
        // sort tags in the process box's border: a click sorts as the key does
        let m = hit_of(&st, Act::Key(b'm')).expect("sort tag");
        assert!(m.y < s.h - 1);
        assert!(click(&mut st, &mut s, m.x + 1, m.y));
        assert_eq!(st.pv.key, crate::procs::Key::Mem);
        // footer hints: privacy, then the btop/classic switch
        let ph = hit_of(&st, Act::Key(b'p')).expect("privacy hint");
        assert_eq!(ph.y, s.h - 1);
        assert!(click(&mut st, &mut s, ph.x, ph.y));
        assert_eq!(privacy(), (priv0 + 1) % 3);
        // a drag that starts on a hint is not a click
        let bh = hit_of(&st, Act::Key(b'b')).expect("style hint");
        st.on_keys(b"\x1b[<0;1;1M");
        st.on_keys(format!("\x1b[<0;{};{}M\x1b[<32;{};{}M\x1b[<0;{};{}m", bh.x + 1, bh.y + 1, bh.x + 1, bh.y, bh.x + 1, bh.y + 1).as_bytes());
        assert_eq!(st.style, ViewStyle::Btop);
        // pressed on one hint, released on another: nothing
        st.on_keys(format!("\x1b[<0;{};{}M\x1b[<0;{};{}m", bh.x + 1, bh.y + 1, ph.x + 1, ph.y + 1).as_bytes());
        assert_eq!(st.style, ViewStyle::Btop);
        assert!(click(&mut st, &mut s, bh.x, bh.y));
        assert_eq!(st.style, ViewStyle::Classic);
        // "q quits" and plain text are not click targets; right clicks do nothing
        assert!(!click(&mut st, &mut s, 0, 54));
        assert!(!st.quit);
        assert!(!click(&mut st, &mut s, 100, 27));
        let bh2 = hit_of(&st, Act::Key(b'b')).expect("style hint");
        st.on_keys(format!("\x1b[<2;{};{}M\x1b[<2;{};{}m", bh2.x + 1, bh2.y + 1, bh2.x + 1, bh2.y + 1).as_bytes());
        assert_eq!(st.style, ViewStyle::Classic);
    }

    #[test]
    fn fleet_a_click_on_a_card_opens_that_host_wheel_and_keys_scroll_by_rows() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        for i in 1..30 {
            st.hosts.push(Host { name: format!("h{i}"), addr: "/nonexistent-h".into(), token: String::new() });
        }
        st.fleet = Some(Box::new(fleet::Fleet::new(&st.hosts)));
        st.show_fleet = true;
        let mut s = Screen::default();
        s.resize(80, 24);
        st.draw(&mut s);
        let f = |st: &State| -> (usize, fleet::Grid) {
            let f = st.fleet.as_ref().unwrap();
            (f.scroll, f.grid)
        };
        let (sc, g) = f(&st);
        assert!(g.scrolls());
        assert_eq!(sc, 0);
        // wheel down: one card row; ↓ one more; PgDn a page; End; Home
        st.on_keys(b"\x1b[<65;10;10M");
        assert_eq!(f(&st).0, 1);
        st.on_keys(b"\x1b[B");
        assert_eq!(f(&st).0, 2);
        st.on_keys(b"\x1b[6~");
        assert_eq!(f(&st).0, 2 + g.vis - 1);
        st.on_keys(b"\x1b[F");
        assert_eq!(f(&st).0, g.max_first());
        assert!(!st.on_keys(b"\x1b[<65;10;10M")); // at the end: nothing moves
        st.on_keys(b"\x1b[H");
        assert_eq!(f(&st).0, 0);
        // a drag up of a card row's height scrolls one row (a finger swipe)
        let rh = g.row_h(0);
        st.on_keys(format!("\x1b[<0;5;{}M\x1b[<32;5;{}M\x1b[<0;5;{}m", rh + 2, 2, 2).as_bytes());
        assert_eq!(f(&st).0, 1);
        assert!(st.show_fleet); // the drag did not open a card
        // the "▼ N more" count pages down
        st.draw(&mut s);
        let more = hit_of(&st, Act::Nav(Nav::PageDown)).expect("more count");
        assert!(click(&mut st, &mut s, more.x, more.y));
        assert_eq!(f(&st).0, 1 + g.vis - 1);
        // a click on the last card opens that host (past 9: no number key)
        st.on_keys(b"\x1b[F");
        st.draw(&mut s);
        let last = st.hosts.len() - 1;
        let card = hit_of(&st, Act::Host(last)).expect("card");
        assert!(click(&mut st, &mut s, card.x + 2, card.y + 1));
        assert!(!st.show_fleet);
        assert_eq!(st.host_i, last);
    }

    #[test]
    fn host_view_a_narrow_window_too_short_for_every_box_scrolls_the_page() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, true);
        fake_panels(&mut st);
        let mut s = Screen::default();
        // everything fits: the page does not scroll, keys behave as before
        for (w, h) in [(40, 80), (50, 100), (200, 55), (120, 40), (100, 30)] {
            s.resize(w, h);
            st.draw(&mut s);
            assert_eq!(st.vmax, 0, "{w}x{h}");
            assert!(!st.on_keys(b"\x1b[H"));
            assert!(!st.on_keys(b"\x1b[1;2B"));
        }
        // phone portrait, short: a page taller than the window (3-row touch dock at bottom)
        s.resize(60, 40);
        st.vscroll = 0;
        st.draw(&mut s);
        assert!(st.vmax > 0);
        assert_eq!(st.vpage, 37);
        let foot = screen_row(&s, 38);
        assert!(foot.contains('▼') && !foot.contains('▲'), "{foot}");
        // the wheel outside the process box scrolls the page by 3 rows
        assert!(st.on_keys(b"\x1b[<65;5;3M"));
        assert_eq!(st.vscroll, 3);
        assert!(st.on_keys(b"\x1b[<64;5;3M"));
        assert_eq!(st.vscroll, 0);
        assert!(!st.on_keys(b"\x1b[<64;5;3M")); // at the top: nothing
        // End / Home, shift+arrows, shift+PgDn
        st.on_keys(b"\x1b[F");
        assert_eq!(st.vscroll, st.vmax);
        st.draw(&mut s);
        let foot2 = screen_row(&s, 38);
        assert!(foot2.contains('▲') && !foot2.contains('▼'), "{foot2}");
        st.on_keys(b"\x1b[H");
        assert_eq!(st.vscroll, 0);
        st.on_keys(b"\x1b[1;2B");
        assert_eq!(st.vscroll, 1);
        st.on_keys(b"\x1b[6;2~");
        assert_eq!(st.vscroll, (1 + 36).min(st.vmax));
        st.on_keys(b"\x1b[H");
        st.draw(&mut s);
        // the process box is off screen: ↓ and PgDn scroll the page
        assert!(!st.procs_on_screen);
        st.on_keys(b"\x1b[B");
        assert_eq!(st.vscroll, 1);
        assert_eq!(st.pv.scroll, 0);
        // scrolled to it: the wheel over the box scrolls the list, ↓ too
        st.on_keys(b"\x1b[F");
        st.draw(&mut s);
        assert!(st.procs_on_screen);
        let pr = hit_of(&st, Act::Procs).expect("process box");
        assert!(st.on_keys(format!("\x1b[<65;{};{}M", pr.x + 3, pr.y + 2).as_bytes()));
        assert_eq!(st.pv.scroll, 3);
        assert_eq!(st.vscroll, st.vmax);
        st.on_keys(b"\x1b[B");
        assert_eq!(st.pv.scroll, 4);
        // at the top of the list, ↑ goes on to the page
        st.on_keys(b"\x1b[A\x1b[A\x1b[A\x1b[A");
        assert_eq!(st.pv.scroll, 0);
        assert_eq!(st.vscroll, st.vmax);
        st.on_keys(b"\x1b[A");
        assert_eq!(st.vscroll, st.vmax - 1);
        // sort tags scrolled out of view are not clickable
        st.on_keys(b"\x1b[H");
        st.draw(&mut s);
        assert!(hit_of(&st, Act::Key(b'm')).is_none());
        assert!(screen_has(&s, "cpu"));
    }

    #[test]
    #[cfg(unix)]
    fn signal_menu_and_renice_act_on_a_local_child_after_confirmation() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        st.pv.want_procs = true;
        assert!(st.is_local_host());
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        st.pv.selected_pid = Some(pid);
        // renice: X, +, then y
        st.on_keys(b"X");
        assert_eq!(st.pv.sig_menu, Some(pid));
        st.on_keys(b"+");
        assert_eq!(st.pv.sig_menu, None);
        assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Renice(crate::procs::RENICE_STEP))));
        let n0 = crate::procs::nice_of(pid).unwrap();
        st.on_keys(b"y");
        assert_eq!(crate::procs::nice_of(pid), Some((n0 + crate::procs::RENICE_STEP).min(19)));
        // any key but y cancels; Esc closes the menu
        st.on_keys(b"X2n");
        assert!(st.pv.kill_confirm.is_none() && st.pv.sig_menu.is_none());
        st.on_keys(b"X");
        assert!(st.pv.on_esc());
        assert!(st.pv.sig_menu.is_none());
        assert!(child.try_wait().unwrap().is_none(), "nothing was sent without y");
        // SIGKILL: X, 2, y
        st.on_keys(b"X2");
        assert_eq!(st.pv.kill_confirm, Some((pid, crate::procs::PAction::Signal(crate::procs::sig::SIGKILL, "KILL"))));
        st.on_keys(b"y");
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(st.status.contains("SIGKILL"), "{}", st.status);
    }

    #[test]
    fn detail_card_shows_totals_inspector_and_prompts() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        let mut s = Screen::default();
        s.resize(200, 55);
        st.draw(&mut s);
        let me = std::process::id() as i32;
        st.pv.rows[0].pid = me;
        st.pv.rows[0].time = Some(83.5);
        st.pv.selected_pid = Some(me);
        st.pv.detail = true;
        st.draw(&mut s);
        let dump = |s: &Screen| (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n");
        assert!(screen_has(&s, "TIME+ 1:23.50"), "{}", dump(&s));
        assert!(screen_has(&s, if sys::IS_WINDOWS { " handles" } else { "fds (" }), "{}", dump(&s));
        assert!(hit_of(&st, Act::Key(b'X')).is_some());
        st.on_keys(b"X");
        st.draw(&mut s);
        assert!(screen_has(&s, if sys::IS_WINDOWS { "1end 2suspend" } else { "1term 2kill" }));
        let k2 = hit_of(&st, Act::Key(b'2')).expect("menu entry hit");
        assert!(click(&mut st, &mut s, k2.x, k2.y));
        assert!(screen_has(&s, if sys::IS_WINDOWS { "suspend " } else { "SIGKILL" }));
        assert!(hit_of(&st, Act::Key(b'y')).is_some());
        let n = hit_of(&st, Act::Key(b'n')).expect("cancel hit");
        assert!(click(&mut st, &mut s, n.x, n.y));
        assert!(st.pv.kill_confirm.is_none());
        // a remote host: no inspector, no signal hit
        st.hosts[0].addr = "gpu-box:7777".into();
        st.draw(&mut s);
        assert!(screen_has(&s, "local host only"));
        assert!(hit_of(&st, Act::Key(b'X')).is_none());
    }

    #[test]
    fn signals_are_refused_on_remote_hosts_and_per_core_toggles() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        st.pv.want_procs = true;
        st.hosts[0].addr = "gpu-box:7777".into();
        assert!(!st.is_local_host());
        st.pv.selected_pid = Some(1001);
        st.on_keys(b"X");
        assert!(st.pv.sig_menu.is_none());
        st.on_keys(b"K");
        assert!(st.pv.kill_confirm.is_none());
        assert!(st.status.contains("local-host only"));
        let o0 = btheme::opts();
        st.on_keys(b"C");
        assert_eq!(btheme::opts().proc_per_core, !o0.proc_per_core);
        st.on_keys(b"C");
        assert_eq!(btheme::opts().proc_per_core, o0.proc_per_core);
    }
}

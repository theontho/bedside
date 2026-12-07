//! `vitals-rs` TUI: one column on a narrow terminal, two on a wide one, graphs
//! that grow with the space, history zoom and scrollback from the daemon's
//! rollups, a jobs view, host switching and a power/cost line. Falls back to
//! sampling locally when no daemon runs on the local socket.
//!
//! Rendering does not allocate in the steady state: text is formatted into
//! fixed stack buffers (`SBuf`), history lives in fixed rings, and the
//! screen's cell and output buffers change only on resize.
use crate::collect::Collector;
use crate::config::{Config, Host};
use crate::proto::{self, Conn, ConnError, resp};
use crate::series::{MISSING, Registry, Sample};
use crate::sys;
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::io::{self, Write as _};
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::Ordering;
use term::{Color, Screen, Style};

pub mod jobsview;
pub mod term;

/// `--dump WxH [--zoom N] [--jobs]`: render one frame as text.
#[derive(Clone, Debug, Default)]
pub struct Dump {
    pub spec: String,
    pub zoom: u8,
    pub jobs: bool,
}

const HIST: usize = 600;
const ZMAX: usize = 2048;
const MAX_GPUS: usize = 4;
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

/// Compact binary size: 7.1G, 512M, 660B.
pub(crate) fn human(mut n: f64, suffix: &str) -> SBuf<24> {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    for (i, u) in UNITS.iter().enumerate() {
        if n.abs() < 1000.0 || i == UNITS.len() - 1 {
            return match i {
                0 => sf!(24, "{n:.0}B{suffix}"),
                _ if n.abs() < 100.0 => sf!(24, "{n:.1}{u}{suffix}"),
                _ => sf!(24, "{n:.0}{u}{suffix}"),
            };
        }
        n /= 1024.0;
    }
    unreachable!()
}

pub(crate) fn watts_str(w: f64) -> SBuf<16> {
    if w < 10.0 { sf!(16, "{w:.1}W") } else { sf!(16, "{w:.0}W") }
}

fn ulen(s: &str) -> usize {
    s.chars().count()
}

// ---------------------------------------------------------------- history

/// Source of graph values: the i-th of the last n (0 = oldest), None = gap.
trait Src {
    fn at(&self, n: usize, i: usize) -> Option<f32>;
    fn max(&self, n: usize) -> f32;
}

/// Ring of the last HIST live values (NaN = missing).
struct Hist {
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
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        if n > self.len {
            let pad = n - self.len;
            return if i < pad { None } else { self.at(self.len, i - pad) };
        }
        let x = self.v[(self.head + HIST - n + i) % HIST];
        (!x.is_nan()).then_some(x)
    }
    fn max(&self, n: usize) -> f32 {
        let k = n.min(self.len);
        (0..k).filter_map(|i| self.at(k, i)).fold(0.0, f32::max)
    }
}

/// A slice of zoom buckets, right-aligned in the graph.
struct ZSrc<'a>(&'a [f32]);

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

// ---------------------------------------------------------------- data model

/// The current series directory with the latest value of each.
#[derive(Default)]
struct Dir {
    names: Vec<String>,
    scales: Vec<u32>,
    vals: Vec<i64>,
    map: HashMap<String, usize>,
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
    fn on_directory(&mut self, p: &[u8]) -> Result<(), crate::codec::Corrupt> {
        let mut r = crate::codec::Reader::new(p);
        r.u32le()?;
        let n = r.u16le()?;
        let mut list = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let name = proto::read_str16(&mut r)?;
            list.push((name, r.u32le()?));
        }
        self.set_all(list.into_iter());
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

    fn get(&self, name: &str) -> Option<f64> {
        let &i = self.map.get(name)?;
        let v = self.vals[i];
        (v != MISSING).then(|| v as f64 / self.scales[i] as f64)
    }
}

/// Info text (key=value lines) from the daemon or the local collector.
#[derive(Default)]
struct Info(String);

impl Info {
    fn set(&mut self, text: &[u8]) {
        self.0.clear();
        self.0.push_str(&String::from_utf8_lossy(&text[..text.len().min(8192)]));
    }
    /// Value of `{prefix}{key}`.
    fn get2(&self, prefix: &str, key: &str) -> Option<&str> {
        self.0.lines().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.len() == prefix.len() + key.len() && k.starts_with(prefix) && k.ends_with(key)).then_some(v)
        })
    }
    fn get(&self, key: &str) -> Option<&str> {
        self.get2("", key)
    }
    fn num(&self, key: &str) -> Option<f64> {
        self.get(key)?.trim().parse().ok()
    }
}

/// Values used by panels and graphs, from any name lookup.
#[derive(Default, Clone, Copy)]
struct Derived {
    cpu: Option<f64>,
    gpu: [Option<f64>; MAX_GPUS],
    watts: Option<f64>,
    rx: Option<f64>, // bytes/s, physical interfaces
    tx: Option<f64>,
}

#[derive(Clone, Copy)]
struct PowerPart {
    label: &'static str,
    w: Option<f64>,
    limit: Option<f64>,
}

#[derive(Default)]
struct Power<'a> {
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
enum GpuKind {
    Nvidia,
    Amd,
    Apple,
}

#[derive(Clone, Copy)]
struct Gpu<'a> {
    prefix: &'a str,
    kind: GpuKind,
    name: &'a str,
}

type Look<'a> = &'a dyn Fn(&str) -> Option<f64>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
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

/// Bucketed history for a zoomed view (NaN = no data).
struct Zoom {
    n: usize,
    cpu: Vec<f32>,
    gpu: [Vec<f32>; MAX_GPUS],
    watts: Vec<f32>,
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
        Zoom { n: 0, cpu: v(), gpu: [v(), v(), v(), v()], watts: v(), rx: v(), tx: v(), kwh: 0.0, start: 0, end: 0, tier: String::new() }
    }
}

struct Local {
    reg: Registry,
    col: Collector,
    sample: Sample,
}

/// Everything but the screen, so drawing can borrow state and screen apart.
struct State<'c> {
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
    h_rx: Hist,
    h_tx: Hist,
    mode: Mode,
    offset: i64, // seconds back from now (scrollback)
    z: Box<Zoom>,
    z_dirty: bool,
    z_last_ns: u64,
    last_t: i64,
    status: String,
    show_jobs: bool,
    jobs: jobsview::View,
    interval_s: u32,
    quit: bool,
}

pub struct App<'c> {
    scr: Screen,
    st: State<'c>,
    frames: u64,
    bytes_out: u64,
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
            h_rx: Hist::default(),
            h_tx: Hist::default(),
            mode: Mode::Live,
            offset: 0,
            z: Box::default(),
            z_dirty: true,
            z_last_ns: 0,
            last_t: 0,
            status: String::new(),
            show_jobs: false,
            jobs: jobsview::View::default(),
            interval_s: 1,
            quit: false,
        }
    }

    fn set_status(&mut self, args: fmt::Arguments) {
        self.status.clear();
        let _ = self.status.write_fmt(args);
    }

    // ------------------------------------------------------------ connection

    fn connect_host(&mut self) {
        self.conn = None;
        self.h_cpu.clear();
        self.h_gpu.iter_mut().for_each(Hist::clear);
        self.h_watts.clear();
        self.h_rx.clear();
        self.h_tx.clear();
        self.z_dirty = true;
        let h = self.hosts[self.host_i].clone();
        let mut cn = match Conn::open(&h.addr) {
            Ok(c) => c,
            Err(_) => {
                if self.host_i == 0 {
                    self.start_local();
                    self.set_status(format_args!("no daemon on {}: sampling locally", h.addr));
                } else {
                    self.set_status(format_args!("cannot connect to {} ({})", h.name, h.addr));
                    self.info.set(b"");
                    self.dir.clear();
                }
                return;
            }
        };
        self.local = None;
        let mut b = Vec::with_capacity(16);
        proto::simple(&mut b, proto::req::INFO);
        proto::simple(&mut b, proto::req::SUBSCRIBE);
        let _ = cn.send(&b);
        self.conn = Some(cn);
        self.status.clear();
        self.prefill();
    }

    fn start_local(&mut self) {
        if self.local.is_some() {
            return;
        }
        let mut reg = Registry::new();
        let Ok(col) = Collector::new(&mut reg) else { return };
        let mut l = Box::new(Local { reg, col, sample: Sample::new() });
        self.interval_s = self.cfg.interval;
        let mut ib = format!("host={}\nsource=local\n", sys::hostname());
        l.sample.reset(l.reg.count(), sys::now());
        l.col.sample(&mut l.reg, &mut l.sample);
        l.col.info(&mut ib);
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
        }
        for (slot, &v) in self.dir.vals.iter_mut().zip(&l.sample.vals) {
            *slot = v;
        }
        self.last_t = l.sample.t;
        self.push_hist();
    }

    /// Fill the live rings from the daemon's recent raw history. Waits for
    /// info and the directory first (the query names depend on both).
    fn prefill(&mut self) {
        let Ok(info) = self.await_frame(resp::INFO, 3000) else { return };
        self.info.set(&info);
        self.interval_s = self.info.num("interval").unwrap_or(1.0).max(1.0) as u32;
        if self.dir.names.is_empty() {
            let Ok(d) = self.await_frame(resp::DIRECTORY, 3000) else { return };
            let _ = self.dir.on_directory(&d);
        }
        let now = sys::now();
        let iv = self.interval_s as i64;
        let mut b = Vec::new();
        proto::encode_query(&mut b, now - HIST as i64 * iv, now, iv as u32, &self.graph_names());
        if self.conn.as_mut().is_none_or(|c| c.send(&b).is_err()) {
            return;
        }
        let Ok(payload) = self.await_frame(resp::RESULT, 5000) else { return };
        let Ok(f) = proto::decode_result(&payload) else { return };
        for i in 0..f.nb as usize {
            let d = self.derive(&f.at(i));
            self.push_derived(d);
        }
    }

    /// Wait for one frame of type `want`. Directory, info and jobs frames
    /// that arrive meanwhile are applied; live samples are skipped so history
    /// pushed afterwards stays in time order.
    fn await_frame(&mut self, want: u8, timeout_ms: i32) -> Result<Vec<u8>, ConnError> {
        let cn = self.conn.as_mut().ok_or(ConnError::Closed)?;
        loop {
            while let Some((ty, p)) = cn.poll_frame()? {
                match ty {
                    t if t == want => return Ok(p),
                    resp::DIRECTORY => {
                        let _ = self.dir.on_directory(&p);
                    }
                    resp::INFO => self.info.set(&p),
                    resp::JOBS => self.jobs.on_jobs(&p),
                    resp::ERR => return Err(ConnError::Server(String::from_utf8_lossy(&p).into())),
                    _ => {}
                }
            }
            if !cn.fill(timeout_ms)? {
                return Err(ConnError::Closed);
            }
        }
    }

    /// Process every buffered frame from the daemon.
    fn drain_frames(&mut self) {
        loop {
            let Some(cn) = self.conn.as_mut() else { return };
            let Ok(Some((ty, p))) = cn.poll_frame() else { return };
            match ty {
                resp::DIRECTORY => {
                    let _ = self.dir.on_directory(&p);
                }
                resp::LIVE => {
                    if let Ok(t) = self.dir.on_live(&p) {
                        self.last_t = t;
                        self.push_hist();
                    }
                }
                resp::INFO => self.info.set(&p),
                resp::JOBS => self.jobs.on_jobs(&p),
                resp::RESULT => self.on_result(&p),
                _ => {}
            }
        }
    }

    fn push_hist(&mut self) {
        let d = self.derive(&|n| self.dir.get(n));
        self.push_derived(d);
    }

    fn push_derived(&mut self, d: Derived) {
        self.h_cpu.push(d.cpu);
        for (h, g) in self.h_gpu.iter_mut().zip(d.gpu) {
            h.push(g);
        }
        self.h_watts.push(d.watts);
        self.h_rx.push(d.rx);
        self.h_tx.push(d.tx);
    }

    // ------------------------------------------------------------ derivations

    /// GPUs from the info `gpu.PREFIX=name` lines (at most MAX_GPUS).
    fn gpus(&self) -> impl Iterator<Item = Gpu<'_>> {
        self.info
            .0
            .lines()
            .filter_map(|line| {
                let (k, name) = line.strip_prefix("gpu.")?.split_once('=')?;
                let kind = match k.as_bytes().first()? {
                    b'g' => GpuKind::Nvidia,
                    b'a' => GpuKind::Amd,
                    _ => GpuKind::Apple,
                };
                Some(Gpu { prefix: k, kind, name })
            })
            .take(MAX_GPUS)
    }

    fn iface_kind(&self, ifname: &str) -> &str {
        self.info.get2("if.", ifname).unwrap_or("")
    }

    /// Series needed for graphs (history queries).
    fn graph_names(&self) -> Vec<&str> {
        const FIXED: [&str; 13] = ["cpu", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.wall"];
        let mut v: Vec<&str> = FIXED.to_vec();
        for name in &self.dir.names {
            if v.len() + 1 >= 64 {
                break;
            }
            let b = name.as_bytes();
            let is_gpu = b.len() > 2 && matches!(b[0], b'g' | b'a' | b'm') && b[1].is_ascii_digit() && (name.ends_with(".u") || name.ends_with(".pw"));
            let is_net = name.starts_with("n.") && (name.ends_with(".rx") || name.ends_with(".tx"));
            if is_gpu || is_net {
                v.push(name);
            }
        }
        v
    }

    /// Derived values from a lookup (current values or one history bucket).
    fn derive(&self, look: Look) -> Derived {
        let mut d = Derived { cpu: look("cpu"), ..Derived::default() };
        for (i, g) in self.gpus().enumerate() {
            d.gpu[i] = look(&sf!(32, "{}.u", g.prefix));
        }
        d.watts = self.power(look).total;
        let (mut rx, mut tx, mut any) = (0.0, 0.0, false);
        for name in &self.dir.names {
            let Some(rest) = name.strip_prefix("n.") else { continue };
            let (ifname, is_rx) = match (rest.strip_suffix(".rx"), rest.strip_suffix(".tx")) {
                (Some(i), _) => (i, true),
                (_, Some(i)) => (i, false),
                _ => continue,
            };
            if !matches!(self.iface_kind(ifname), "ether" | "wifi") {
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
        if any {
            d.rx = Some(rx);
            d.tx = Some(tx);
        }
        d
    }

    fn power(&self, look: Look) -> Power<'_> {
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
        for g in self.gpus() {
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
                p.note = self.info.get("note.rapl").unwrap_or("CPU power: RAPL is root-only (install vitals-rapl)");
            }
            (Some(x), false) => {
                p.total = Some(x);
                p.label = "CPU";
            }
            (None, false) => {}
        }
        p
    }

    // ------------------------------------------------------------ zoom queries

    fn refresh_zoom(&mut self, width: usize) {
        self.z_dirty = false;
        self.z_last_ns = sys::mono_ns();
        if self.conn.is_none() {
            self.z.n = 0;
            self.set_status(format_args!("history needs the daemon (vitals-rs daemon)"));
            return;
        }
        let span = self.mode.span();
        let end = sys::now() - self.offset;
        let nb = width.clamp(8, ZMAX) as i64;
        let step = (span / nb).max(1) as u32;
        let mut b = Vec::new();
        proto::encode_query(&mut b, end - span, end, step, &self.graph_names());
        // the answer arrives through drain_frames -> on_result
        if let Some(cn) = self.conn.as_mut() {
            let _ = cn.send(&b);
        }
    }

    fn on_result(&mut self, payload: &[u8]) {
        let Ok(f) = proto::decode_result(payload) else { return };
        let mut z = std::mem::take(&mut self.z);
        let n = (f.nb as usize).min(ZMAX);
        z.n = n;
        z.start = f.start;
        z.end = f.start + f.nb as i64 * f.step as i64;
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
            z.rx[i] = to(d.rx);
            z.tx[i] = to(d.tx);
            if let Some(w) = d.watts {
                kwh += w * f.step as f64 / 3.6e6;
            }
        }
        z.kwh = kwh;
        self.z = z;
    }

    fn zoomed(&self) -> bool {
        self.mode != Mode::Live && self.z.n > 0
    }

    // ------------------------------------------------------------ keys

    /// Returns true when the screen needs a redraw.
    fn on_keys(&mut self, keys: &[u8]) -> bool {
        let mut changed = false;
        let mut i = 0;
        while i < keys.len() {
            let k = keys[i];
            i += 1;
            if k == 0x1b && i + 1 < keys.len() && keys[i] == b'[' {
                let a = keys[i + 1];
                i += 2;
                match a {
                    b'D' => self.scroll(1),
                    b'C' => self.scroll(-1),
                    b'Z' => self.prev_host(),
                    _ => continue,
                }
                changed = true;
                continue;
            }
            match k {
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
                    self.jobs.last_req_ns = 0;
                }
                b'r' => self.connect_host(),
                b'1'..=b'9' => {
                    let idx = (k - b'1') as usize;
                    if idx < self.hosts.len() && idx != self.host_i {
                        self.host_i = idx;
                        self.connect_host();
                    }
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }

    fn next_host(&mut self) {
        if self.hosts.len() >= 2 {
            self.host_i = (self.host_i + 1) % self.hosts.len();
            self.connect_host();
        }
    }

    fn prev_host(&mut self) {
        if self.hosts.len() >= 2 {
            self.host_i = (self.host_i + self.hosts.len() - 1) % self.hosts.len();
            self.connect_host();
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
        self.offset = (self.offset + self.mode.span() / 2 * dir).max(0);
        self.z_dirty = true;
    }

    fn host_name(&self) -> &str {
        self.info.get("host").unwrap_or(&self.hosts[self.host_i].name)
    }
}

// ---------------------------------------------------------------- drawing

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

fn right_width(w: usize) -> usize {
    (w / 3).clamp(6, 13)
}

impl State<'_> {
    fn draw(&self, s: &mut Screen) {
        s.clear();
        if s.w < 20 || s.h < 5 {
            s.text(0, 0, "vitals-rs: too small", Style::DIM, s.w);
            return;
        }
        if self.show_jobs {
            let cur = self.info.get("currency").unwrap_or("$");
            self.jobs.draw(s, self.host_name(), self.conn.is_some(), self.info.num("price_per_kwh"), cur);
            return;
        }
        let (cols, rows) = (s.w, s.h);
        let two = cols >= 84;
        let colw = graph_width(cols);
        // graphs grow with the space: the tallest that still fits
        let mut gh = (rows / 3).clamp(8, 30);
        let mut heights = [0usize; 2 + MAX_GPUS + 2];
        let np = loop {
            let mut np = 0;
            while let Some(h) = self.panel(np, &mut P { scr: s, x: 0, w: colw, y: 0, dry: true, lines: 0 }, gh) {
                heights[np] = h;
                np += 1;
            }
            let body = if two { two_col_height(&heights[..np]) } else { heights[..np].iter().sum() };
            if body + 2 <= rows || gh == 0 {
                break np;
            }
            gh -= 1;
        };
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
                if yl <= yr {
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
    }

    fn header(&self, s: &mut Screen, d: Derived, w: usize) {
        let host = self.host_name();
        let tm = sys::local_tm(if self.last_t > 0 { self.last_t } else { sys::now() });
        let clock = sf!(16, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec);
        let pw = match d.watts {
            Some(x) => sf!(32, "↯{}", watts_str(x)),
            None => SBuf::new(),
        };
        let used = ulen(host) + clock.len() + ulen(&pw);
        let gap = if w > used { w - used } else { 1 };
        let mut x = s.text(0, 0, host, Style::BOLD, w);
        x += gap / 2;
        x += s.text(x, 0, &pw, Style::fg(Color::Yellow), w.saturating_sub(x));
        x += gap - gap / 2;
        s.text(x, 0, &clock, Style::DIM, w.saturating_sub(x));
    }

    fn footer(&self, s: &mut Screen, y: usize, w: usize) {
        if y >= s.h {
            return;
        }
        if !self.status.is_empty() {
            s.text(0, y, &self.status, Style::fg(Color::Yellow), w);
            return;
        }
        let off = if self.offset > 0 { sf!(32, " -{}h", self.offset.div_euclid(3600)) } else { SBuf::new() };
        let hint = if self.hosts.len() > 1 { " · tab host" } else { "" };
        let txt = sf!(256, "q quits · {}{off} · +/- zoom · ←→ scroll · j jobs{hint} · {}s", self.mode.name(), self.interval_s);
        s.text(0, y, &txt, Style::DIM, w);
    }

    /// Lay out the k-th panel (cpu, each gpu, power, network); None past the end.
    fn panel(&self, k: usize, p: &mut P, gh: usize) -> Option<usize> {
        let ng = self.gpus().count();
        match k {
            0 => self.cpu_panel(p, gh),
            k if k <= ng => self.gpu_panel(p, gh, self.gpus().nth(k - 1)?, k - 1),
            k if k == ng + 1 => self.power_panel(p, gh),
            k if k == ng + 2 => self.net_panel(p, gh),
            _ => return None,
        }
        Some(p.lines)
    }

    fn cpu_panel(&self, p: &mut P, gh: usize) {
        let d = &self.dir;
        p.section(self.info.get("cpu").unwrap_or("CPU"));
        let rw = right_width(p.w);
        let temp = d.get("t.cpu").map_or_else(SBuf::new, |t| sf!(16, "{t:.0}°C"));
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
            let e_cores = self.info.num("cores.e").map(|e| e.max(0.0) as usize);
            p.core_strip(cores, ch, e_cores);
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
            p.bar_line("RAM", (mt > 0.0).then(|| 100.0 * mu / mt), &right, rw, None, 4);
        }
        if let Some(st) = d.get("swap.total").filter(|&st| st > 0.0) {
            let su = d.get("swap.used").unwrap_or(0.0);
            let right = sf!(40, "{}/{}", human(su * 1048576.0, ""), human(st * 1048576.0, ""));
            p.bar_line("SWAP", Some(100.0 * su / st), &right, rw, None, 4);
        }
        if let Some(pm) = d.get("psi.mem").filter(|&pm| pm >= 1.0) {
            p.txt(0, &sf!(96, "memory pressure {pm:.0}% stalled  io {:.0}%", d.get("psi.io").unwrap_or(0.0)), Style::fg(Color::Yellow));
            p.nl();
        }
    }

    fn gpu_panel(&self, p: &mut P, gh: usize, g: Gpu, gi: usize) {
        let d = &self.dir;
        let pre = g.prefix;
        p.section(g.name);
        let rw = right_width(p.w);
        let tkey = if g.kind == GpuKind::Amd { sf!(32, "t.agpu") } else { sf!(32, "{pre}.t") };
        let temp = d.get(&tkey).map_or_else(SBuf::new, |t| sf!(16, "{t:.0}°C"));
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
        };
        for &(label, used_k, total_k) in mems {
            let (Some(used), Some(total)) = (d.get(&sf!(32, "{pre}.{used_k}")), d.get(&sf!(32, "{pre}.{total_k}"))) else { continue };
            if total <= 0.0 {
                continue;
            }
            let right = sf!(40, "{}/{}", human(used * 1048576.0, ""), human(total * 1048576.0, ""));
            p.bar_line(label, Some(100.0 * used / total), &right, rw, None, 4);
        }
        if g.kind == GpuKind::Nvidia {
            if let Some(clk) = d.get(&sf!(32, "{pre}.sm")) {
                let t = d.get(&sf!(32, "{pre}.thr")).map_or(0, |x| x as u32);
                let why = if t & 0x60 != 0 {
                    "  thermal throttle"
                } else if t & 0x4 != 0 {
                    "  power cap"
                } else {
                    ""
                };
                p.txt(0, &sf!(96, "{clk:.0} MHz{why}"), if why.is_empty() { Style::DIM } else { Style::fg(Color::Yellow) });
                p.nl();
            }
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
        // cost line
        if let Some(price) = self.info.num("price_per_kwh") {
            let cur = self.info.get("currency").unwrap_or("$");
            if self.zoomed() {
                let kwh = self.z.kwh;
                p.txt(0, &sf!(128, "{} window: {kwh:.2} kWh = {cur}{:.2} ({cur}{price:.2}/kWh)", self.mode.name(), kwh * price), Style::DIM);
                p.nl();
            } else if let Some(t) = pw.total {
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
                let line = sf!(128, "{cur}{:.3}/h · {cur}{:.2}/day at {approx}{wall:.0}W{tag}", wall / 1000.0 * price, wall * 24.0 / 1000.0 * price);
                p.txt(0, &line, Style::DIM);
                p.nl();
            }
        }
        if !pw.note.is_empty() {
            p.txt(0, pw.note, Style::DIM);
            p.nl();
        }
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
        let (mut ts_rx, mut ts_tx) = (None::<f64>, None::<f64>);
        for name in &self.dir.names {
            if !name.starts_with("n.") || name.len() < 6 || self.iface_kind(&name[2..name.len() - 3]) != "tailscale" {
                continue;
            }
            let v = self.dir.get(name).unwrap_or(0.0) * 1024.0;
            if name.ends_with(".rx") {
                ts_rx = Some(ts_rx.unwrap_or(0.0) + v);
            }
            if name.ends_with(".tx") {
                ts_tx = Some(ts_tx.unwrap_or(0.0) + v);
            }
        }
        if ts_rx.is_some() || ts_tx.is_some() {
            let _ = write!(line, "  ·  tailscale ▼{} ▲{}", human(ts_rx.unwrap_or(0.0), "/s"), human(ts_tx.unwrap_or(0.0), "/s"));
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

impl App<'_> {
    fn run(&mut self) -> io::Result<()> {
        let mut t = term::Term::default();
        t.enter();
        let r = self.run_loop(&t);
        t.leave();
        r
    }

    fn run_loop(&mut self, t: &term::Term) -> io::Result<()> {
        let (wake_r, wake_w) = UnixStream::pair()?;
        wake_r.set_nonblocking(true)?;
        wake_w.set_nonblocking(true)?;
        term::install_signals(wake_w.as_raw_fd());
        self.st.connect_host();
        let mut next_local_ns = sys::mono_ns() + 300_000_000;
        let mut dirty = true;
        let mut stdout = io::stdout();
        let mut kb = [0u8; 64];
        while !self.st.quit && !term::QUIT.load(Ordering::Relaxed) {
            let (w, h) = t.size();
            if w != self.scr.w || h != self.scr.h {
                self.scr.resize(w, h);
                dirty = true;
                if self.st.mode != Mode::Live {
                    self.st.z_dirty = true;
                }
            }
            if self.st.mode != Mode::Live && (self.st.z_dirty || sys::mono_ns() - self.st.z_last_ns > 30_000_000_000) {
                self.st.refresh_zoom(graph_width(self.scr.w));
            }
            if dirty {
                self.st.draw(&mut self.scr);
                self.bytes_out += self.scr.flush(&mut stdout) as u64;
                self.frames += 1;
                dirty = false;
            }
            let timeout = if self.st.local.is_some() {
                let now = sys::mono_ns();
                if next_local_ns > now { ((next_local_ns - now) / 1_000_000 + 1) as i32 } else { 0 }
            } else {
                1000
            };
            let conn_fd = self.st.conn.as_ref().map_or(-1, Conn::fd);
            let [key, wake, net] = term::poll_in([0, wake_r.as_raw_fd(), conn_fd], timeout);
            if key {
                let n = term::read_fd(0, &mut kb);
                if n <= 0 {
                    break;
                }
                dirty |= self.st.on_keys(&kb[..n as usize]);
            }
            if wake {
                let _ = io::Read::read(&mut &wake_r, &mut kb);
                dirty = true;
            }
            if net {
                if let Some(cn) = self.st.conn.as_mut() {
                    if matches!(cn.fill(0), Ok(false) | Err(ConnError::Io(_)) | Err(ConnError::Corrupt)) {
                        self.st.set_status(format_args!("daemon connection closed; press r to reconnect"));
                        self.st.conn = None;
                    } else {
                        self.st.drain_frames();
                    }
                }
                dirty = true;
            }
            if self.st.local.is_some() && sys::mono_ns() >= next_local_ns {
                self.st.local_sample();
                next_local_ns = sys::mono_ns() + self.st.interval_s as u64 * 1_000_000_000;
                dirty = true;
            }
            if self.st.show_jobs {
                if let Some(cn) = self.st.conn.as_mut() {
                    self.st.jobs.maybe_request(cn);
                }
            }
        }
        Ok(())
    }

    /// Render one frame as plain text (tests and screenshots).
    fn dump(&mut self, spec: &str) -> io::Result<()> {
        let bad = || io::Error::new(io::ErrorKind::InvalidInput, format!("bad --dump size '{spec}' (want WxH)"));
        let (w, h) = spec.split_once('x').ok_or_else(bad)?;
        let (w, h): (usize, usize) = (w.parse().map_err(|_| bad())?, h.parse().map_err(|_| bad())?);
        self.scr.resize(w, h);
        let st = &mut self.st;
        st.connect_host();
        // gather ~2 samples
        let until = sys::mono_ns() + 2_500_000_000;
        while sys::mono_ns() < until {
            if st.local.is_some() {
                st.local_sample();
                std::thread::sleep(std::time::Duration::from_secs(st.interval_s as u64));
            } else if let Some(cn) = st.conn.as_mut() {
                if st.show_jobs {
                    st.jobs.maybe_request(cn);
                }
                let _ = cn.fill(200);
                st.drain_frames();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        if st.mode != Mode::Live {
            st.refresh_zoom(graph_width(w));
            let t_end = sys::mono_ns() + 3_000_000_000;
            while st.z.n == 0 && sys::mono_ns() < t_end {
                let Some(cn) = st.conn.as_mut() else { break };
                let _ = cn.fill(200);
                st.drain_frames();
            }
        }
        st.draw(&mut self.scr);
        let mut out = io::BufWriter::new(io::stdout().lock());
        let mut line = String::with_capacity(w * 4);
        for y in 0..h {
            line.clear();
            line.extend(self.scr.back[y * w..(y + 1) * w].iter().map(|c| c.ch));
            writeln!(out, "{}", line.trim_end_matches(' '))?;
        }
        writeln!(out, "----")?;
        out.flush()
    }
}

pub fn main(cfg: &Config, host: Option<&str>, dump: Option<Dump>) -> io::Result<()> {
    let mut st = State::new(cfg);
    st.hosts.push(Host { name: "local".into(), addr: cfg.socket.clone() });
    st.hosts.extend(cfg.hosts.iter().cloned());
    if let Some(h) = host {
        match st.hosts.iter().position(|x| x.name == h) {
            Some(i) => st.host_i = i,
            None => {
                st.hosts.push(Host { name: h.into(), addr: h.into() });
                st.host_i = st.hosts.len() - 1;
            }
        }
    }
    let mut app = App { scr: Screen::default(), st, frames: 0, bytes_out: 0 };
    if let Some(d) = dump {
        if d.zoom > 0 {
            app.st.mode = Mode::ALL[(d.zoom as usize).min(4)];
        }
        app.st.show_jobs = d.jobs;
        return app.dump(&d.spec);
    }
    let t0 = sys::mono_ns();
    app.run()?;
    if sys::getenv("VITALS_STATS").is_some() {
        let (cpu_us, rss_kib) = term::rusage();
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
        st.hosts.push(Host { name: "local".into(), addr: String::new() });
        st.on_keys(b"-");
        assert_eq!(st.mode, Mode::H1);
        st.on_keys(b"--+");
        assert_eq!(st.mode, Mode::D1);
        st.on_keys(b"\x1b[D");
        assert_eq!(st.offset, 43200);
        st.on_keys(b"g");
        assert_eq!((st.mode, st.offset), (Mode::Live, 0));
    }

    /// Draw from a synthetic directory (no daemon) and check the layout.
    #[test]
    fn render_two_columns() {
        let cfg = Config::default();
        let mut st = State::new(&cfg);
        st.hosts.push(Host { name: "local".into(), addr: String::new() });
        st.info.set(b"host=testbox\ncpu=Test CPU\ngpu.g0=Test GPU\nif.eth0=ether\nprice_per_kwh=0.5\ninterval=1\n");
        let names = ["cpu", "c.0", "c.1", "c.2", "c.3", "mem.used", "mem.total", "p.pkg", "g0.u", "g0.pw", "g0.pl", "g0.mem", "g0.memt", "n.eth0.rx", "n.eth0.tx"];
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
}

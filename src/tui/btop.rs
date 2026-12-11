//! btop-style view of the TUI (the default; `b` toggles it, `--style btop`,
//! config `style = "btop"`): rounded boxes with titles in the border, a large
//! braille CPU graph beside per-core rows, memory parts with their own
//! graphs, disks with I/O sparklines and used bars, and a mirrored network
//! graph. The look follows btop's; the code is written for bedside' data.
//!
//! Layout depends on the terminal size only (never on content), so boxes do
//! not move between frames: wide (CPU on top, mem | disks | net below),
//! medium (CPU on top, mem over disks beside net), narrow (stacked, also the
//! thin sidebar), strip (short and wide: boxes side by side) and ticker
//! (under 6 rows: unboxed lines).
use super::graph::{self, ColorBy, Grad};
use super::input::{Act, Hits};
use super::term::{Ink, Screen, Style};
use super::{GpuKind, Hist, Power, Src, State, btheme, cut, fmt_temp, human, sf, sys, ulen, watts_str};
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt::Write as _;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Wide,
    Medium,
    Narrow,
    Strip,
    Ticker,
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub kind: Kind,
    pub cpu: Rect,
    pub mem: Rect,
    pub disks: Rect,
    pub net: Rect,
    /// h = 0 when absent (no GPU / no power data, or no room when narrow)
    pub gpu: Rect,
    pub power: Rect,
    /// process and sensors boxes (h = 0 when absent or toggled off)
    pub procs: Rect,
    pub sensors: Rect,
    pub footer_y: usize,
}

/// The eight btop boxes, numbered 1–8 (btop's 1–7 plus a dedicated GPU box).
pub const BOX_COUNT: usize = 8;
pub const BOX_CPU: usize = 0;
pub const BOX_MEM: usize = 1;
pub const BOX_DISKS: usize = 2;
pub const BOX_NET: usize = 3;
pub const BOX_POWER: usize = 4;
pub const BOX_PROCS: usize = 5;
pub const BOX_SENSORS: usize = 6;
/// Dedicated GPU box (`8`). Off by default, like btop's gpu boxes: the GPU
/// summary rows live in the CPU box until this box is toggled on, and then
/// move here.
pub const BOX_GPU: usize = 7;

const BOX_SUP: [&str; BOX_COUNT] = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸"];

/// Which boxes exist on the host and any user visibility overrides (`1`–`8`).
/// `show[i] == None` uses the layout's default (all available boxes on but
/// `8 gpu`; on medium terminals `6 proc` and `7 sensors` start off until
/// toggled on).
#[derive(Clone, Copy, Debug, Default)]
pub struct Opts {
    pub has_gpu: bool,
    pub has_power: bool,
    pub procs: bool,
    pub sensors: bool,
    pub show: [Option<bool>; BOX_COUNT],
}

impl Opts {
    /// Which of the 8 numbered boxes the host can show.
    pub fn avail(&self) -> [bool; BOX_COUNT] {
        [true, true, true, true, self.has_power, self.procs, self.sensors, self.has_gpu]
    }

    /// Resolved visibility for each of the 8 numbered boxes at `kind`.
    /// Never turns every box off (keeps `cpu` if nothing else is visible).
    pub fn visible(&self, kind: Kind) -> [bool; BOX_COUNT] {
        let av = self.avail();
        let mut vis = [false; BOX_COUNT];
        for i in 0..BOX_COUNT {
            if !av[i] {
                continue;
            }
            let def = match i {
                BOX_PROCS | BOX_SENSORS => kind != Kind::Medium,
                BOX_GPU => false,
                _ => true,
            };
            vis[i] = self.show[i].unwrap_or(def);
        }
        if !vis.iter().any(|&v| v) {
            vis[BOX_CPU] = true;
        }
        vis
    }
}

/// Smallest terminal the btop view draws on; smaller ones use classic.
pub fn fits(w: usize, h: usize) -> bool {
    w >= 16 && h >= 2
}

/// Box placement from the terminal size and which boxes exist, never from
/// their content: a value that adds or drops a line moves nothing, so the
/// layout is sticky by construction. `has_gpu` here also shows the GPU box.
#[cfg(test)]
pub fn plan(w: usize, h: usize, has_gpu: bool, has_power: bool) -> Plan {
    let mut show = [None; BOX_COUNT];
    show[BOX_GPU] = Some(has_gpu);
    plan_with(w, h, Opts { has_gpu, has_power, show, ..Opts::default() })
}

/// The kind of layout a size gets.
pub fn kind_of(w: usize, h: usize) -> Kind {
    if h < 6 {
        Kind::Ticker
    } else if h < 24 && w >= BARE_BELOW {
        Kind::Strip
    } else if w >= 150 {
        Kind::Wide
    } else if w >= 100 {
        Kind::Medium
    } else if h < 12 {
        Kind::Strip
    } else {
        Kind::Narrow
    }
}

fn empty_plan(kind: Kind, footer_y: usize) -> Plan {
    let r0 = Rect::default();
    Plan { kind, cpu: r0, mem: r0, disks: r0, net: r0, gpu: r0, power: r0, procs: r0, sensors: r0, footer_y }
}

pub fn plan_with(w: usize, h: usize, o: Opts) -> Plan {
    let kind = kind_of(w, h);
    if kind == Kind::Ticker {
        return empty_plan(Kind::Ticker, h);
    }
    // short panes give the footer row to the boxes; narrow phone screens
    // (< BARE_BELOW cols, >= 16 rows — including when the phone keyboard is up)
    // reserve 3 rows for a fat thumb dock
    let footer_h = if h < 12 {
        0
    } else if kind == Kind::Narrow && w < BARE_BELOW && h >= 16 {
        3
    } else {
        1
    };
    let avail = h - footer_h;
    let vis = o.visible(kind);
    if kind == Kind::Strip {
        return strip_plan(w, avail, vis);
    }
    if matches!(kind, Kind::Wide | Kind::Medium) {
        return grid_plan(w, avail, kind, vis);
    }
    // narrow: stacked; boxes join in priority order while their minimum
    // heights fit, then the rest is shared by weight
    const ORDER: [usize; 8] = [0, 1, 3, 4, 5, 2, 6, 7]; // cpu mem net gpu power disks procs sensors
    const MINS: [usize; 8] = [8, 4, 4, 5, 5, 5, 6, 5]; // cpu mem disks net gpu power procs sensors
    const WEIGHTS: [usize; 8] = [30, 14, 12, 14, 15, 15, 24, 14];
    let present = [vis[BOX_CPU], vis[BOX_MEM], vis[BOX_DISKS], vis[BOX_NET], vis[BOX_GPU], vis[BOX_POWER], vis[BOX_PROCS], vis[BOX_SENSORS]];
    let mut on = [false; 8];
    let mut used = 0;
    for i in ORDER {
        if !present[i] || (used > 0 && used + MINS[i] > avail) {
            continue;
        }
        on[i] = true;
        used += MINS[i].min(avail);
    }
    let wsum: usize = (0..8).filter(|&i| on[i]).map(|i| WEIGHTS[i]).sum();
    let spare = avail.saturating_sub(used);
    let mut hs = [0usize; 8];
    let mut left = spare;
    let mut first_on = None;
    for i in 0..8 {
        if on[i] {
            if first_on.is_none() {
                first_on = Some(i);
            }
            let extra = (spare * WEIGHTS[i]).checked_div(wsum).unwrap_or(0);
            hs[i] = MINS[i].min(avail) + extra;
            left -= extra;
        }
    }
    if let Some(fi) = first_on {
        hs[fi] += left;
    }
    let mut rects = [Rect::default(); 8];
    let mut y = 0;
    for i in 0..8 {
        rects[i] = Rect { x: 0, y, w: if on[i] { w } else { 0 }, h: hs[i] };
        y += hs[i];
    }
    Plan {
        kind: Kind::Narrow,
        cpu: rects[0],
        mem: rects[1],
        disks: rects[2],
        net: rects[3],
        gpu: rects[4],
        power: rects[5],
        procs: rects[6],
        sensors: rects[7],
        footer_y: avail,
    }
}

/// Split width `total` across `weights`, returning a width for every entry
/// (0 where weight == 0) that sums to `total`.
fn split_weights<const N: usize>(total: usize, weights: [usize; N]) -> [usize; N] {
    let mut out = [0usize; N];
    let sum: usize = weights.iter().sum();
    if sum == 0 || total == 0 {
        return out;
    }
    let mut used = 0;
    let mut last = 0;
    for i in 0..N {
        if weights[i] > 0 {
            out[i] = total * weights[i] / sum;
            used += out[i];
            last = i;
        }
    }
    out[last] += total - used;
    out
}

/// Wide (`w >= 150`) and Medium (`100 <= w < 150`) grid layout supporting
/// arbitrary subsets of visible panels (`1`–`8`): CPU across the top,
/// processes on the right at full body height, mem/disks/net in the middle
/// left band and gpu/power/sensors in the bottom left band. Hidden panels
/// give their space to the remaining visible boxes.
fn grid_plan(w: usize, avail: usize, kind: Kind, vis: [bool; BOX_COUNT]) -> Plan {
    let has_gpu = vis[BOX_GPU];
    let wide = kind == Kind::Wide;
    let has_top = vis[BOX_CPU];
    let has_mid = vis[BOX_MEM] || vis[BOX_DISKS] || vis[BOX_NET];
    let has_bot = has_gpu || vis[BOX_POWER] || vis[BOX_SENSORS];
    let has_left = has_mid || has_bot;
    let has_right = vis[BOX_PROCS];
    let has_body = has_left || has_right;
    let stacked_mid = !wide && vis[BOX_MEM] && vis[BOX_DISKS] && vis[BOX_NET];

    let min_body = match (has_mid, has_bot) {
        (true, true) => {
            if stacked_mid {
                9
            } else {
                6
            }
        }
        (true, false) if stacked_mid => 6,
        _ => 3,
    };
    let ch = if !has_top {
        0
    } else if !has_body {
        avail
    } else {
        let max_ch = avail.saturating_sub(min_body).max(3);
        let want = if has_bot { (avail * if wide { 34 } else { 32 } / 100).max(10) } else { (avail * 45 / 100).max(10) };
        want.min(max_ch)
    };
    let rest = avail - ch;
    let mut p = empty_plan(kind, avail);
    if has_top {
        p.cpu = Rect { x: 0, y: 0, w, h: ch };
    }
    if !has_body {
        return p;
    }

    let pw = if !has_right {
        0
    } else if !has_left {
        w
    } else {
        // 40%: wide enough at 160 columns for every sort key and `own tree`
        (w * 40 / 100).clamp(24, w.saturating_sub(24))
    };
    let lw = w - pw;
    if has_right {
        p.procs = Rect { x: lw, y: ch, w: pw, h: rest };
    }
    if !has_left {
        return p;
    }

    let (mh, bh) = match (has_mid, has_bot) {
        (true, false) => (rest, 0),
        (false, true) => (0, rest),
        (true, true) => {
            let min_m = if stacked_mid { 6 } else { 3 };
            let pct = if stacked_mid {
                52
            } else if has_right || vis[BOX_SENSORS] {
                48
            } else {
                52
            };
            let m = (rest * pct / 100).clamp(min_m, rest.saturating_sub(3));
            (m, rest - m)
        }
        (false, false) => (0, 0),
    };

    if has_mid {
        if stacked_mid {
            let lcol = lw * 45 / 100;
            let dh = mh / 2;
            p.mem = Rect { x: 0, y: ch, w: lcol, h: mh - dh };
            p.disks = Rect { x: 0, y: ch + mh - dh, w: lcol, h: dh };
            p.net = Rect { x: lcol, y: ch, w: lw - lcol, h: mh };
        } else {
            let mw_w = if has_right { [32, 32, 36] } else { [27, 30, 43] };
            let ws =
                split_weights(lw, [if vis[BOX_MEM] { mw_w[0] } else { 0 }, if vis[BOX_DISKS] { mw_w[1] } else { 0 }, if vis[BOX_NET] { mw_w[2] } else { 0 }]);
            let mut x = 0;
            if ws[0] > 0 {
                p.mem = Rect { x, y: ch, w: ws[0], h: mh };
                x += ws[0];
            }
            if ws[1] > 0 {
                p.disks = Rect { x, y: ch, w: ws[1], h: mh };
                x += ws[1];
            }
            if ws[2] > 0 {
                p.net = Rect { x, y: ch, w: ws[2], h: mh };
            }
        }
    }

    if has_bot {
        let by = ch + mh;
        let ws = split_weights(
            lw,
            [if has_gpu { 55 } else { 0 }, if vis[BOX_POWER] { if has_gpu { 45 } else { 38 } } else { 0 }, if vis[BOX_SENSORS] { 62 } else { 0 }],
        );
        let mut x = 0;
        if ws[0] > 0 {
            p.gpu = Rect { x, y: by, w: ws[0], h: bh };
            x += ws[0];
        }
        if ws[1] > 0 {
            p.power = Rect { x, y: by, w: ws[1], h: bh };
            x += ws[1];
        }
        if ws[2] > 0 {
            p.sensors = Rect { x, y: by, w: ws[2], h: bh };
        }
    }
    p
}

/// One row of boxes, full height: cpu, mem, disks, net, power, procs,
/// sensors, gpu. Boxes join in priority order while their minimum widths
/// fit; the spare width is shared by weight.
fn strip_plan(w: usize, avail: usize, vis: [bool; BOX_COUNT]) -> Plan {
    const MINS: [usize; 8] = [30, 22, 22, 22, 24, 44, 28, 26]; // cpu mem disks net power procs sensors gpu
    const WEIGHTS: [usize; 8] = [60, 16, 12, 14, 14, 40, 18, 18];
    const ORDER: [usize; 8] = [0, 1, 3, 7, 4, 2, 5, 6];
    let mut on = [false; 8];
    let mut used = 0;
    for i in ORDER {
        if !vis[i] || (used > 0 && used + MINS[i] > w) {
            continue;
        }
        on[i] = true;
        used += MINS[i].min(w);
    }
    let wsum: usize = (0..8).filter(|&i| on[i]).map(|i| WEIGHTS[i]).sum();
    let spare = w.saturating_sub(used);
    let mut ws = [0usize; 8];
    let mut left = spare;
    let mut first_on = None;
    for i in 0..8 {
        if on[i] {
            if first_on.is_none() {
                first_on = Some(i);
            }
            let extra = (spare * WEIGHTS[i]).checked_div(wsum).unwrap_or(0);
            ws[i] = MINS[i].min(w) + extra;
            left -= extra;
        }
    }
    if let Some(fi) = first_on {
        ws[fi] += left;
    }
    // drawn left to right in box order, with the GPU after the network
    const XORDER: [usize; 8] = [0, 1, 2, 3, 7, 4, 5, 6];
    let mut rects = [Rect::default(); 8];
    let mut x = 0;
    for i in XORDER {
        rects[i] = Rect { x, y: 0, w: ws[i], h: if on[i] { avail } else { 0 } };
        x += ws[i];
    }
    Plan {
        kind: Kind::Strip,
        cpu: rects[0],
        mem: rects[1],
        disks: rects[2],
        net: rects[3],
        gpu: rects[7],
        power: rects[4],
        procs: rects[5],
        sensors: rects[6],
        footer_y: avail,
    }
}

/// Under 6 rows: no boxes, one line each for CPU, GPUs, RAM and net/power,
/// as many as fit.
fn draw_ticker(st: &State, s: &mut Screen) {
    let g = Reg { r: Rect { x: 0, y: 0, w: s.w, h: s.h } };
    let dv = st.derive(&|n| st.dir.get(n));
    // line 0: host (cache age) and the totals the other lines may not reach
    {
        let cl = st.cached_label();
        let mut x = g.text(s, 0, 0, &st.host_name(), title_st());
        if !cl.is_empty() {
            x += g.text(s, x, 0, &cl, gtext());
        }
        let pw = st.power(&|n| st.dir.get(n));
        let pws = match pw.total {
            Some(t) => sf!(24, "↯{} ", watts_str(t)),
            None => sf!(24, ""),
        };
        let right = sf!(64, "{pws}▼{} ▲{}", dv.rx.map_or(sf!(24, "-"), mbps), dv.tx.map_or(sf!(24, "-"), mbps));
        if x + 2 + ulen(&right) <= s.w {
            g.text_r(s, s.w, 0, &right, PLAIN);
        }
    }
    let mut y = 1;
    if y < s.h {
        cpu_line(st, s, g.sub(0, y, s.w, 1));
        y += 1;
    }
    let rows = gpu_rows(st);
    if y < s.h
        && let Some(ram) = dv.ram
    {
        let tot = st.dir.get("mem.total").unwrap_or(0.0);
        let right = sf!(40, "{}/{}", mib(tot * ram / 100.0), mib(tot));
        meter_line(s, g.sub(0, y, s.w, 1), "RAM", dv.ram, &BSrc::None, 100.0, &right);
        y += 1;
    }
    for r in &rows {
        if y >= s.h {
            break;
        }
        gpu_line(st, s, g.sub(0, y, s.w, 1), r);
        y += 1;
    }
    if y < s.h && !st.status.is_empty() {
        g.text(s, 0, y, &st.status, warn_st());
    }
    paint_theme(s);
}

// ---------------------------------------------------------------- colours

/// The theme in use (btheme::load reads the user's btop.conf and theme).
pub(crate) fn t() -> btheme::Theme {
    btheme::cur()
}
pub(crate) fn st_(k: Ink) -> Style {
    Style::ink(k)
}
/// Default fg/bg are painted with main_fg/main_bg after the frame is drawn,
/// so `PLAIN` is the theme's main text colour.
pub(crate) const PLAIN: Style = Style::PLAIN;
const BOLD: Style = Style::BOLD;
pub(crate) fn title_st() -> Style {
    Style { fg: t().title, bold: true, ..PLAIN }
}
pub(crate) fn hi_st() -> Style {
    Style { fg: t().hi_fg, bold: true, ..PLAIN }
}
pub(crate) fn gtext() -> Style {
    st_(t().graph_text)
}
fn div_st() -> Style {
    st_(t().div_line)
}
pub(crate) fn inactive() -> Style {
    st_(t().inactive_fg)
}
pub(crate) fn warn_st() -> Style {
    st_(t().available.e)
}
/// Number coloured by value on the cpu gradient (btop colours percentages so).
pub(crate) fn pct_style(p: Option<f64>) -> Style {
    match p {
        Some(v) => st_(t().cpu.at(v / 100.0)),
        None => inactive(),
    }
}
pub(crate) fn temp_style(c: f64) -> Style {
    st_(t().temp.at(c / 100.0))
}
/// The battery tag's symbol: full on AC, charging, or discharging.
pub(crate) fn batt_sym(pct: f64, charging: bool) -> &'static str {
    if pct >= 99.5 && charging {
        "■"
    } else if charging {
        "▲"
    } else {
        "▼"
    }
}

/// Why an NVIDIA GPU runs slower (`{gpu}.thr` reason bits), if it does.
pub(crate) fn gpu_throttle(thr: Option<f64>) -> Option<&'static str> {
    let thr = thr.map_or(0, |v| v.max(0.0) as u32);
    if thr & 0x60 != 0 {
        Some("thermal throttle")
    } else if thr & 0x4 != 0 {
        Some("power cap")
    } else {
        None
    }
}

/// "42%" (no decimals), or `none` without a value.
pub(crate) fn pct_txt(p: Option<f64>, none: &str) -> super::SBuf<8> {
    match p {
        Some(p) => sf!(8, "{p:.0}%"),
        None => sf!(8, "{none}"),
    }
}
fn blend(a: Ink, b: Ink) -> Ink {
    let (a, b) = (a.rgb8(), b.rgb8());
    Ink::rgb(((a.0 as u16 + b.0 as u16) / 2) as u8, ((a.1 as u16 + b.1 as u16) / 2) as u8, ((a.2 as u16 + b.2 as u16) / 2) as u8)
}
/// The power box has no btop theme key: a blend of mem_box and proc_box.
fn pwr_box_ink() -> Ink {
    blend(t().mem_box, t().proc_box)
}

/// Fill default colours with the theme's: main_fg for text, main_bg for the
/// background when theme_background is on.
pub(crate) fn paint_theme(s: &mut Screen) {
    paint_theme_cells(&mut s.back);
}

fn paint_theme_cells(cells: &mut [super::term::Cell]) {
    let th = t();
    let paint_bg = btheme::opts().background && !th.main_bg.is_default();
    let paint_fg = !th.main_fg.is_default();
    if !paint_fg && !paint_bg {
        return;
    }
    for c in cells {
        if paint_fg && c.st.fg.is_default() {
            c.st.fg = th.main_fg;
        }
        if paint_bg && c.st.bg.is_default() {
            c.st.bg = th.main_bg;
        }
    }
}

// ---------------------------------------------------------------- region writer

/// Writes clipped to a rectangle; a write that starts outside it counts in
/// Screen::clipped (layout tests require none).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reg {
    pub r: Rect,
}

impl Reg {
    pub fn put(self, s: &mut Screen, x: usize, y: usize, ch: char, sty: Style) {
        if x >= self.r.w || y >= self.r.h {
            s.clipped += 1;
            return;
        }
        s.put(self.r.x + x, self.r.y + y, ch, sty);
    }
    /// Text at (x, y), cut at the region's right edge; returns cells used.
    pub fn text(self, s: &mut Screen, x: usize, y: usize, str: &str, sty: Style) -> usize {
        if str.is_empty() {
            return 0;
        }
        if x >= self.r.w || y >= self.r.h {
            s.clipped += 1;
            return 0;
        }
        s.text(self.r.x + x, self.r.y + y, str, sty, self.r.w - x)
    }
    /// Right-aligned text ending at column `end` (exclusive).
    pub fn text_r(self, s: &mut Screen, end: usize, y: usize, str: &str, sty: Style) {
        let n = ulen(str);
        if n > end {
            return;
        }
        self.text(s, end - n, y, str, sty);
    }
    /// Text in the middle of the region (a loading or waiting message).
    pub fn text_mid(self, s: &mut Screen, str: &str, sty: Style) {
        let m = cut(str, self.r.w);
        self.text(s, (self.r.w - ulen(m)) / 2, self.r.h / 2, m, sty);
    }
    pub fn sub(self, x: usize, y: usize, w: usize, h: usize) -> Reg {
        let cx = x.min(self.r.w);
        let cy = y.min(self.r.h);
        Reg { r: Rect { x: self.r.x + cx, y: self.r.y + cy, w: w.min(self.r.w - cx), h: h.min(self.r.h - cy) } }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn graph_at(self, s: &mut Screen, x: usize, y: usize, w: usize, h: usize, src: &dyn Src, mut o: graph::Opts) {
        if w == 0 || h == 0 {
            return;
        }
        if x + w > self.r.w || y + h > self.r.h {
            s.clipped += 1;
            return;
        }
        o.symbol = btheme::opts().graph_symbol;
        graph::draw(s, self.r.x + x, self.r.y + y, w, h, src, o);
    }
    fn meter_at(self, s: &mut Screen, x: usize, y: usize, w: usize, pct: Option<f64>) {
        self.meter_g(s, x, y, w, pct, t().cpu);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn meter_g(self, s: &mut Screen, x: usize, y: usize, w: usize, pct: Option<f64>, grad: Grad) {
        if w == 0 {
            return;
        }
        if x + w > self.r.w || y >= self.r.h {
            s.clipped += 1;
            return;
        }
        graph::meter(s, self.r.x + x, self.r.y + y, w, pct, graph::MeterOpts { grad, empty: t().meter_bg, reverse: false });
    }
}

thread_local! {
    /// Narrow / phone terminals (under 64 columns): boxes keep only their top
    /// rule with its tags; no sides or bottom, so the content gets the full
    /// edge-to-edge width and one more row per box.
    static BARE: Cell<bool> = const { Cell::new(false) };
}
pub const BARE_BELOW: usize = 64;

pub(crate) fn bare() -> bool {
    BARE.with(Cell::get)
}

pub(crate) fn set_bare(b: bool) {
    BARE.with(|c| c.set(b));
}

/// Box frame in `col` (rounded corners unless btop.conf says otherwise).
pub(crate) fn frame(s: &mut Screen, r: Rect, col: Ink) {
    let g = Reg { r };
    if r.w < 2 || r.h < 2 {
        return;
    }
    let b = st_(col);
    if bare() {
        for x in 0..r.w {
            g.put(s, x, 0, '─', b);
        }
        return;
    }
    let rd = btheme::opts().rounded;
    g.put(s, 0, 0, if rd { '╭' } else { '┌' }, b);
    g.put(s, r.w - 1, 0, if rd { '╮' } else { '┐' }, b);
    g.put(s, 0, r.h - 1, if rd { '╰' } else { '└' }, b);
    g.put(s, r.w - 1, r.h - 1, if rd { '╯' } else { '┘' }, b);
    for x in 1..r.w - 1 {
        g.put(s, x, 0, '─', b);
        g.put(s, x, r.h - 1, '─', b);
    }
    for y in 1..r.h - 1 {
        g.put(s, 0, y, '│', b);
        g.put(s, r.w - 1, y, '│', b);
    }
}

/// btop's box: frame plus "─┐¹cpu┌─" (superscript highlighted, title bold);
/// returns the inner region.
pub(crate) fn box_(s: &mut Screen, r: Rect, col: Ink, num: usize, title: &str) -> Reg {
    let g = Reg { r };
    if r.w < 4 || r.h < 2 {
        return g.sub(0, 0, 0, 0);
    }
    frame(s, r, col);
    if let Some(&sup) = BOX_SUP.get(num) {
        tag(s, r, 2, 0, col, &[(sup, hi_st()), (title, title_st())], false);
    } else {
        tag(s, r, 2, 0, col, &[(title, title_st())], false);
    }
    if bare() {
        return g.sub(0, 1, r.w, r.h - 1);
    }
    g.sub(1, 1, r.w - 2, r.h - 2)
}

/// A piece of a border tag: text and its style.
pub(crate) type Seg<'a> = (&'a str, Style);

pub(crate) fn tag_width(segs: &[Seg]) -> usize {
    2 + segs.iter().map(|(t, _)| ulen(t)).sum::<usize>()
}

/// "┐text┌" set into the top border (or "┘text└" into the bottom one) of r
/// at column x; skipped when it does not fit. Returns its width (0 if not).
pub(crate) fn tag(s: &mut Screen, r: Rect, x: usize, y: usize, col: Ink, segs: &[Seg], bottom: bool) -> usize {
    let w = tag_width(segs);
    if x < 1 || x + w + 1 > r.w || w == 2 {
        return 0;
    }
    let g = Reg { r };
    g.put(s, x, y, if bottom { '┘' } else { '┐' }, st_(col));
    let mut cx = x + 1;
    for &(t, sty) in segs {
        cx += g.text(s, cx, y, t, sty);
    }
    g.put(s, cx, y, if bottom { '└' } else { '┌' }, st_(col));
    w
}

/// A tag right-aligned to end before column `end`.
pub(crate) fn tag_r(s: &mut Screen, r: Rect, end: usize, y: usize, col: Ink, segs: &[Seg], bottom: bool) -> usize {
    let w = tag_width(segs);
    if end < w + 1 {
        return 0;
    }
    tag(s, r, end - w, y, col, segs, bottom)
}

/// Text set into a border row of `r` at column x (skipped if it won't fit).
fn border_text(s: &mut Screen, r: Rect, x: usize, y: usize, str: &str, sty: Style) {
    let n = ulen(str);
    if x < 1 || x + n + 1 > r.w {
        return;
    }
    Reg { r }.text(s, x, y, str, sty);
}

// ---------------------------------------------------------------- sources

/// A graph source: the live ring, or zoom buckets resampled to the graph
/// width so every graph spans the whole zoom window.
#[derive(Clone, Copy)]
pub(crate) enum BSrc<'a> {
    Hist(&'a Hist),
    Zoom(&'a [f32]),
    None,
}

impl Src for BSrc<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        match *self {
            BSrc::Hist(h) => h.at(n, i),
            BSrc::Zoom(z) => {
                if z.is_empty() || n == 0 {
                    return None;
                }
                let lo = i * z.len() / n;
                let hi = (lo + 1).max((i + 1) * z.len() / n);
                z[lo..hi.min(z.len())].iter().filter(|x| !x.is_nan()).fold(None, |m: Option<f32>, &x| Some(m.map_or(x, |y| x.max(y))))
            }
            BSrc::None => None,
        }
    }
    fn max(&self, n: usize) -> f32 {
        (0..n).filter_map(|i| self.at(n, i)).fold(0.0, f32::max)
    }
}

/// Max over several sources (a filesystem on several disks or multiple GPUs),
/// stored inline to avoid per-frame heap allocations.
struct MaxSrc<'a> {
    srcs: [BSrc<'a>; 8],
    len: usize,
}

impl Default for MaxSrc<'_> {
    fn default() -> Self {
        MaxSrc { srcs: [BSrc::None; 8], len: 0 }
    }
}

impl<'a> MaxSrc<'a> {
    fn push(&mut self, s: BSrc<'a>) {
        if self.len < self.srcs.len() {
            self.srcs[self.len] = s;
            self.len += 1;
        }
    }
    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Src for MaxSrc<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        self.srcs[..self.len].iter().filter_map(|s| s.at(n, i)).fold(None, |m: Option<f32>, x| Some(m.map_or(x, |y| x.max(y))))
    }
}

/// Scale every sample of a `Src` by a constant (e.g. KiB/s -> B/s).
struct ScaleSrc<S>(S, f32);

impl<S: Src> Src for ScaleSrc<S> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        self.0.at(n, i).map(|v| v * self.1)
    }
    fn max(&self, n: usize) -> f32 {
        self.0.max(n) * self.1
    }
}

fn pick<'a>(st: &'a State, h: &'a Hist, z: &'a [f32]) -> BSrc<'a> {
    if st.zoomed() { BSrc::Zoom(z) } else { BSrc::Hist(h) }
}

fn track<'a>(st: &'a State, name: &str) -> BSrc<'a> {
    let Some(i) = st.tracks.find(name) else { return BSrc::None };
    if st.zoomed() {
        return BSrc::Zoom(&st.tracks.z[i]);
    }
    BSrc::Hist(&st.tracks.hist[i])
}

// ---------------------------------------------------------------- formatting

/// Byte rate with binary (KiB/s) or SI (kB/s, when `base_10_sizes`) units.
pub fn rate_str(bps: f64) -> super::SBuf<24> {
    let dec = btheme::opts().base_10_sizes;
    let base = if dec { 1000.0 } else { 1024.0 };
    let units = if dec { ["B/s", "kB/s", "MB/s", "GB/s"] } else { ["B/s", "KiB/s", "MiB/s", "GiB/s"] };
    let mut v = bps;
    let mut i = 0;
    while v >= base && i < units.len() - 1 {
        v /= base;
        i += 1;
    }
    if i == 0 {
        sf!(24, "{v:.0} {}", units[0])
    } else if v < 10.0 {
        sf!(24, "{v:.2} {}", units[i])
    } else if v < 100.0 {
        sf!(24, "{v:.1} {}", units[i])
    } else {
        sf!(24, "{v:.0} {}", units[i])
    }
}

/// Graph scale for a byte rate: 1, 2 or 5 × 10^k of the unit it is shown in.
pub fn nice_rate(max: f64) -> f64 {
    let base = if btheme::opts().base_10_sizes { 1000.0 } else { 1024.0 };
    let mut unit = base;
    while max >= unit * (base * 0.5) && unit < (1u64 << 40) as f64 {
        unit *= base;
    }
    graph::nice_top(max.max(base) / unit) * unit
}

fn mbps(bps: f64) -> super::SBuf<24> {
    let m = bps * 8.0 / 1e6;
    if m < 10.0 {
        sf!(24, "{m:.2} Mbps")
    } else if m < 1000.0 {
        sf!(24, "{m:.1} Mbps")
    } else {
        sf!(24, "{:.2} Gbps", m / 1000.0)
    }
}

fn mib(v: f64) -> super::SBuf<24> {
    human(v * 1048576.0, "")
}

pub fn uptime_str(secs: i64) -> super::SBuf<32> {
    if secs < 0 {
        return sf!(32, "");
    }
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 { sf!(32, "up {d}d {h:02}:{m:02}") } else { sf!(32, "up {h:02}:{m:02}") }
}

// ---------------------------------------------------------------- frame

pub(crate) fn draw(st: &mut State, s: &mut Screen) {
    // a page taller than the window only where draw_paged says so
    st.vmax = 0;
    st.vpage = 0;
    if let Some(lm) = st.loading_msg() {
        return draw_loading(st, s, &lm);
    }
    // presence from the series directory, not from this sample's values
    let has_power = st.has_power();
    // the GPU lives in the CPU box (mirrored graph, GPU row and detail line)
    // unless its own box (`8`) is on
    let o = st.box_opts(has_power);
    let p = plan_with(s.w, s.h, o);
    st.pv.want_procs = false;
    st.pv.want_sensors = false;
    BARE.with(|b| b.set(s.w < BARE_BELOW && p.kind == Kind::Narrow));
    if p.kind == Kind::Ticker {
        return draw_ticker(st, s);
    }
    if p.kind == Kind::Narrow
        && let Some(tp) = tall_plan(s.w, p.footer_y, o)
    {
        return draw_paged(st, s, tp, p.footer_y);
    }
    st.vscroll = 0;
    draw_boxes(st, s, p);
    st.footer(s, p.footer_y, s.w);
    paint_theme(s);
}

fn draw_boxes(st: &mut State, s: &mut Screen, p: Plan) {
    let mut hits = std::mem::take(&mut st.hits);
    {
        let st: &State = st;
        let pw = st.power(&|n| st.dir.get(n));
        if p.cpu.h > 0 {
            cpu_box(st, s, p.cpu, p.kind == Kind::Narrow || (p.kind == Kind::Strip && p.cpu.w < 90), p.gpu.h == 0, &mut hits);
        }
        if p.mem.h > 0 {
            mem_box(st, s, p.mem);
        }
        if p.disks.h > 0 {
            disk_box(st, s, p.disks, &mut hits);
        }
        if p.net.h > 0 {
            net_box(st, s, p.net, &mut hits);
        }
        if p.gpu.h > 0 {
            gpu_box(st, s, p.gpu);
        }
        if p.power.h > 0 {
            power_box(st, s, p.power, &pw);
        }
    }
    st.hits = hits;
    if p.procs.h > 0 {
        super::panels::proc_box(st, s, p.procs);
    }
    if p.sensors.h > 0 {
        super::panels::sensors_box(st, s, p.sensors);
    }
}

/// Heights a stacked box needs to be readable (cpu mem disks net gpu power
/// procs sensors). A narrow window that cannot give every present box this
/// much (a phone in portrait, a short split) gets a page this tall that
/// scrolls, instead of dropping or squeezing boxes.
const TALL_H: [usize; 8] = [14, 8, 7, 8, 9, 9, 14, 9];

/// The narrow plan as a page taller than `avail` rows, or None when the
/// boxes fit (the normal narrow plan is used). Depends on the size and the
/// boxes present only, like every plan.
pub fn tall_plan(w: usize, avail: usize, o: Opts) -> Option<Plan> {
    let vis = o.visible(Kind::Narrow);
    let present = [vis[BOX_CPU], vis[BOX_MEM], vis[BOX_DISKS], vis[BOX_NET], vis[BOX_GPU], vis[BOX_POWER], vis[BOX_PROCS], vis[BOX_SENSORS]];
    let total: usize = present.iter().zip(TALL_H).map(|(&on, th)| if on { th } else { 0 }).sum();
    if total <= avail {
        return None;
    }
    let mut rects = [Rect::default(); 8];
    let mut y = 0;
    for i in 0..8 {
        let hh = if present[i] { TALL_H[i] } else { 0 };
        rects[i] = Rect { x: 0, y, w: if present[i] { w } else { 0 }, h: hh };
        y += hh;
    }
    Some(Plan {
        kind: Kind::Narrow,
        cpu: rects[0],
        mem: rects[1],
        disks: rects[2],
        net: rects[3],
        gpu: rects[4],
        power: rects[5],
        procs: rects[6],
        sensors: rects[7],
        footer_y: total,
    })
}

/// Draw the tall page off screen, then show its rows from st.vscroll.
fn draw_paged(st: &mut State, s: &mut Screen, tp: Plan, avail: usize) {
    let w = s.w;
    let total = tp.footer_y;
    let mut v = std::mem::take(&mut st.vscr);
    v.resize_grid(w, total);
    st.vmax = total - avail;
    st.vpage = avail;
    st.vscroll = st.vscroll.min(st.vmax);
    v.clear();
    v.clipped = 0;
    st.hits.dy = st.vscroll;
    st.hits.clip_h = avail;
    draw_boxes(st, &mut v, tp);
    paint_theme(&mut v);
    st.hits.dy = 0;
    st.hits.clip_h = usize::MAX;
    s.clipped += v.clipped;
    let from = st.vscroll * w;
    s.back[..avail * w].copy_from_slice(&v.back[from..from + avail * w]);
    st.vscr = v;
    st.footer(s, avail, w);
    if avail < s.h {
        paint_theme_cells(&mut s.back[avail * w..]);
    }
}

/// Box frames with the message in each body until the host's data arrives.
fn draw_loading(st: &mut State, s: &mut Screen, msg: &str) {
    // the boxes the host will have (or the screen had), so nothing moves
    // when the data arrives
    let p = plan_with(s.w, s.h, st.loading_layout());
    BARE.with(|b| b.set(s.w < BARE_BELOW && p.kind == Kind::Narrow));
    if p.kind == Kind::Ticker {
        s.text(0, 0, &st.host_name(), title_st(), s.w);
        if s.h > 1 {
            s.text(0, 1, msg, PLAIN, s.w);
        }
        return paint_theme(s);
    }
    let th = t();
    let boxes = [
        (p.cpu, th.cpu_box, BOX_CPU, "cpu"),
        (p.mem, th.mem_box, BOX_MEM, "mem"),
        (p.disks, th.mem_box, BOX_DISKS, "disks"),
        (p.net, th.net_box, BOX_NET, "net"),
        (p.gpu, th.cpu_box, BOX_GPU, "gpu"),
        (p.power, pwr_box_ink(), BOX_POWER, "power"),
        (p.procs, th.proc_box, BOX_PROCS, "proc"),
        (p.sensors, th.cpu_box, BOX_SENSORS, "sensors"),
    ];
    for (r, col, num, title) in boxes {
        if r.h == 0 {
            continue;
        }
        let in_ = box_(s, r, col, num, title);
        if in_.r.w == 0 || in_.r.h == 0 {
            continue;
        }
        in_.text_mid(s, msg, PLAIN);
    }
    tag(s, p.cpu, 9, 0, th.cpu_box, &[(&st.host_name(), title_st())], false);
    st.footer(s, p.footer_y, s.w);
    paint_theme(s);
}

/// "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history (top = `top`).
fn meter_line(s: &mut Screen, g: Reg, label: &str, pct: Option<f64>, hist: &BSrc, top: f64, right: &str) {
    let w = g.r.w;
    g.text(s, 0, 0, label, BOLD);
    let lw = ulen(label) + 1;
    let rw = ulen(right);
    let room = w.saturating_sub(lw + 5 + 1 + rw);
    let spark = if !matches!(hist, BSrc::None) && room >= 20 { room / 3 } else { 0 };
    let mw = room.saturating_sub(if spark > 0 { spark + 1 } else { 0 });
    if mw > 0 {
        g.meter_g(s, lw, 0, mw, pct, t().used);
    }
    let pt = pct_txt(pct, "n/a");
    g.text_r(s, lw + mw + 5, 0, &pt, pct_style(pct));
    if spark > 0 {
        g.graph_at(
            s,
            lw + mw + 6,
            0,
            spark,
            1,
            hist,
            graph::Opts { top, color: ColorBy::Value, grad: t().used, baseline: Some(t().inactive_fg), ..graph::Opts::default() },
        );
    }
    g.text_r(s, w, 0, right, PLAIN);
}

// ---------------------------------------------------------------- power

/// Battery time remaining from `batt.min` as "H:MM", and whether it is the
/// time to full (on AC) rather than to empty.
fn batt_eta(d: &super::Dir) -> Option<(super::SBuf<16>, bool)> {
    let m = d.get("batt.min").filter(|&m| m > 0.0 && m < 100_000.0)?.round() as u64;
    Some((sf!(16, "{}:{:02}", m / 60, m % 60), d.get("ac").unwrap_or(0.0) > 0.0))
}

/// Total watts and its source, battery, a braille history, the per-part
/// bars, the cost line (or the zoom window's kWh and cost) and any note.
fn power_box(st: &State, s: &mut Screen, r: Rect, pw: &Power) {
    let in_ = box_(s, r, pwr_box_ink(), BOX_POWER, "power");
    if in_.r.w < 12 || in_.r.h < 1 {
        return;
    }
    let d = &st.dir;
    let mut x = in_.text(s, 0, 0, "↯ ", warn_st());
    if let Some(tot) = pw.total {
        x += in_.text(s, x, 0, &watts_str(tot), BOLD);
        x += in_.text(s, x, 0, &sf!(96, " total · {}", pw.label), PLAIN);
    } else {
        x += in_.text(s, x, 0, "total n/a", PLAIN);
    }
    if let Some(b) = d.get("batt") {
        let ac = if d.get("ac").unwrap_or(0.0) > 0.0 { " AC" } else { "" };
        let e = sf!(32, "batt {b:.0}%{ac}");
        // "batt 80% 3:08 left" / "batt 60% AC 1:10 to full", else without the time
        let long = batt_eta(d).map(|(eta, full)| sf!(48, "{e} {eta} {}", if full { "to full" } else { "left" }));
        match long {
            Some(l) if x + 2 + ulen(&l) <= in_.r.w => {
                in_.text_r(s, in_.r.w, 0, &l, PLAIN);
            }
            _ if x + 2 + ulen(&e) <= in_.r.w => {
                in_.text_r(s, in_.r.w, 0, &e, PLAIN);
            }
            _ => {}
        }
    }
    // bottom-up: note, cost, parts; the graph takes what is left
    let cost = st.cost_line(pw);
    let has_cost = cost.is_some();
    let has_note = !pw.note.is_empty();
    let tail = usize::from(has_cost) + usize::from(has_note);
    let parts_rows = pw.parts.len().min(in_.r.h.saturating_sub(1 + tail));
    let gh = in_.r.h.saturating_sub(1 + parts_rows + tail);
    let mut y = 1;
    if gh > 0 {
        let z = &st.z;
        let src = pick(st, &st.h_watts, &z.watts[..z.n]);
        let limits: f64 = pw.parts.iter().filter_map(|p| p.limit).sum();
        let top = graph::nice_top((src.max(2 * in_.r.w) as f64).max(limits).max(1.0));
        in_.graph_at(s, 0, y, in_.r.w, gh, &src, graph::Opts { top, grad: t().cpu, ..graph::Opts::default() });
        if in_.r.w > 10 {
            in_.text(s, 0, y, &watts_str(top), PLAIN);
        }
        y += gh;
    }
    let mut reference = pw.total.unwrap_or(1.0);
    let mut lw = 4;
    for pt in &pw.parts {
        reference = reference.max(pt.w.unwrap_or(0.0));
        lw = lw.max(pt.label.len());
    }
    for pt in &pw.parts[..parts_rows] {
        let g = in_.sub(0, y, in_.r.w, 1);
        y += 1;
        g.text(s, 0, 0, pt.label, BOLD);
        let Some(w) = pt.w else {
            g.text_r(s, g.r.w, 0, "n/a", PLAIN);
            continue;
        };
        let share = match (pt.limit, pw.total) {
            (Some(l), _) => sf!(40, "{} of {l:.0}W", watts_str(w)),
            (None, Some(_)) => sf!(40, "{} {:3.0}%", watts_str(w), 100.0 * w / reference),
            _ => sf!(40, "{}", watts_str(w)),
        };
        let rw = ulen(&share);
        if g.r.w > lw + 1 + rw + 2 {
            g.meter_at(s, lw + 1, 0, g.r.w - lw - 1 - rw - 1, Some(100.0 * w / pt.limit.unwrap_or(reference)));
        }
        g.text_r(s, g.r.w, 0, &share, PLAIN);
    }
    if let Some(line) = cost
        && y < in_.r.h
    {
        in_.text(s, 0, y, &line, PLAIN);
        y += 1;
    }
    if has_note && y < in_.r.h {
        in_.text(s, 0, y, pw.note, PLAIN);
    }
}

/// "E 36% P 27% · max c2 57% · 3 of 12 ≥90%" (the classic CPU detail line).
fn core_summary(st: &State, nc: usize) -> super::SBuf<128> {
    if nc == 0 {
        return sf!(128, "");
    }
    let d = &st.dir;
    let (mut top, mut topv, mut hot) = (0, -1.0, 0);
    for i in 0..nc {
        let v = d.get(&sf!(16, "c.{i}")).unwrap_or(0.0);
        if v > topv {
            topv = v;
            top = i;
        }
        if v >= 90.0 {
            hot += 1;
        }
    }
    let ep = match (d.get("cpu.e"), d.get("cpu.p")) {
        (Some(e), Some(p)) => sf!(40, "E {e:.0}% P {p:.0}% · "),
        _ => sf!(40, ""),
    };
    if let Some(mx) = d.get("cpu.max") {
        topv = mx;
    }
    let hots = if hot > 0 { sf!(32, " · {hot} of {nc} ≥90%") } else { sf!(32, "") };
    sf!(128, "{ep}max c{top} {topv:.0}%{hots}")
}

fn count_cores(st: &State) -> usize {
    (0..512).take_while(|n| st.dir.has(&sf!(16, "c.{n}"))).count()
}

fn cpu_watts(st: &State) -> Option<f64> {
    let d = &st.dir;
    d.get("p.pkg").or_else(|| d.get("p.apu.cpu")).or_else(|| if d.get("p.sys").is_some() || d.get("p.gpu").is_some() { d.get("p.cpu") } else { None })
}

struct GpuRow<'a> {
    label: super::SBuf<8>,
    prefix: &'a str,
    util: Option<f64>,
    used: Option<f64>,
    total: Option<f64>,
    temp: Option<f64>,
    watts: Option<f64>,
    gi: usize,
    kind: GpuKind,
}

fn gpu_rows<'a>(st: &'a State<'_>) -> Vec<GpuRow<'a>> {
    let d = &st.dir;
    let ng = st.gpus().count();
    st.gpus()
        .enumerate()
        .map(|(gi, g)| {
            let pre = g.prefix;
            let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
            let (used, total, temp, watts) = match g.kind {
                GpuKind::Nvidia => (k("mem"), k("memt"), k("t"), k("pw")),
                GpuKind::Amd => (k("vram"), k("vramt"), d.get("t.agpu").or_else(|| k("t")), d.get("p.apu.gfx").or_else(|| k("pw"))),
                GpuKind::Apple => (k("mem"), k("memt"), k("t"), d.get("p.gpu")),
                GpuKind::Other => (k("mem"), k("memt"), k("t"), k("pw")),
            };
            GpuRow { label: if ng > 1 { sf!(8, "GPU{gi}") } else { sf!(8, "GPU") }, prefix: pre, util: k("u"), used, total, temp, watts, gi, kind: g.kind }
        })
        .collect()
}

/// `with_gpu`: the GPU rows, detail lines and the mirrored GPU graph are
/// drawn here (false when the dedicated GPU box is on).
fn cpu_box(st: &State, s: &mut Screen, r: Rect, narrow: bool, with_gpu: bool, hits: &mut Hits) {
    let d = &st.dir;
    let th = t();
    let col = th.cpu_box;
    let in_ = box_(s, r, col, BOX_CPU, "cpu");
    if in_.r.w == 0 || in_.r.h == 0 {
        return;
    }
    // top border: host (and cache age), clock, then from the right the
    // interval/zoom control, battery and total power
    {
        let hx = 9;
        let cl = st.cached_label();
        let host = st.host_name();
        let host_w = tag_width(&[(&host, PLAIN), (&cl, PLAIN)]);
        // the right-hand tags may squeeze the host name down to 6 columns
        let mut x = hx + host_w.min(6);
        // right to left by priority: interval, battery (its meter goes
        // first when short of room), power; the centred clock only takes
        // what is left, so narrow windows keep the battery. The interval
        // shows live ("2s") or the zoom window ("zoom 1h"); +/- zoom here,
        // unlike btop where they set the interval, so no -/+ marks.
        let zl = if st.zoomed() {
            sf!(24, "zoom {}", st.mode.name())
        } else if btheme::opts().update_ms > 0 {
            sf!(24, "{}", btheme::update_ms_label(btheme::opts().update_ms))
        } else {
            sf!(24, "{}s", st.interval_s)
        };
        let mut end = r.w - 1;
        let zw = tag_r(s, r, end, 0, col, &[(&zl, title_st())], false);
        if zw > 0 {
            hits.add(r.x + end - zw, r.y, zw, 1, if st.zoomed() { Act::Key(b'L') } else { Act::HelpOpt(11) });
        }
        end = end.saturating_sub(zw);
        if btheme::opts().battery
            && let Some(b) = d.get("batt")
        {
            let sym = batt_sym(b, d.get("ac").unwrap_or(0.0) > 0.0);
            // with the time left (or to full) when the daemon reports it:
            // "BAT▼ 80% 3:08 ■■■■■■■■■■", dropping the meter, then the time
            let bt = match batt_eta(d) {
                Some((eta, _)) => sf!(32, "BAT{sym} {b:.0}% {eta} "),
                None => sf!(32, "BAT{sym} {b:.0}% "),
            };
            let bt_short = &bt[..bt.len() - 1];
            let bt_pct = sf!(24, "BAT{sym} {b:.0}%");
            let mw = 10;
            let full = tag_width(&[(&bt, PLAIN)]) + mw;
            let short = tag_width(&[(bt_short, PLAIN)]);
            let pct_only = tag_width(&[(&bt_pct, PLAIN)]);
            if end > x + full + 1 {
                let bx = end - full;
                tag(s, r, bx, 0, col, &[(&bt, title_st())], false);
                // the meter sits inside the tag, before its closing corner
                let mx = bx + 1 + ulen(&bt);
                Reg { r }.put(s, mx + mw, 0, '┌', st_(col));
                graph::meter(s, r.x + mx, r.y, mw, Some(b), graph::MeterOpts { grad: th.cpu, empty: th.meter_bg, reverse: true });
                end = bx;
            } else if end > x + short + 1 {
                end = end.saturating_sub(tag_r(s, r, end, 0, col, &[(bt_short, title_st())], false));
            } else if pct_only < short && end > x + pct_only + 1 {
                end = end.saturating_sub(tag_r(s, r, end, 0, col, &[(&bt_pct, title_st())], false));
            } else {
                // skinny: "■100%"
                let tiny = sf!(16, "{sym}{b:.0}%");
                if end > x + ulen(&tiny) + 3 {
                    end = end.saturating_sub(tag_r(s, r, end, 0, col, &[(&tiny, title_st())], false));
                }
            }
        }
        if let Some(w) = st.power(&|n| d.get(n)).total {
            let tx = sf!(24, "↯{}", watts_str(w));
            // power does not squeeze the host name (only the battery may)
            if end > hx + host_w + ulen(&tx) + 3 {
                end = end.saturating_sub(tag_r(s, r, end, 0, col, &[(&tx, warn_st())], false));
            }
        }
        // host, truncated to the room the right-hand tags left (tappable -> next host)
        {
            let room = end.saturating_sub(hx + 1);
            x = hx;
            let tw = if host_w <= room {
                tag(s, r, hx, 0, col, &[(&host, title_st()), (&cl, gtext())], false)
            } else if room >= 5 {
                tag(s, r, hx, 0, col, &[(cut(&host, room - 2), title_st())], false)
            } else {
                0
            };
            if tw > 0 && st.hosts.len() > 1 {
                hits.add(r.x + hx, r.y, tw, 1, Act::Key(b'\t'));
            }
            x += tw;
        }
        let tm = sys::local_tm(if st.last_t > 0 { st.last_t } else { sys::now() });
        let clock = sf!(16, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec);
        let cw = ulen(&clock) + 2;
        let cx = r.w.saturating_sub(cw) / 2;
        if cx > x + 1 && cx + cw + 1 < end {
            tag(s, r, cx, 0, col, &[(&clock, title_st())], false);
        }
    }
    if st.zoomed() && !bare() {
        let (a, b) = (sys::fmt_local(st.z.start), sys::fmt_local(st.z.end));
        let zl = sf!(80, "{} → {} ({})", a.get(5..).unwrap_or(""), b.get(5..).unwrap_or(""), st.z.tier);
        tag(s, r, 2, r.h - 1, col, &[(&zl, warn_st())], true);
    }
    let nc = count_cores(st);
    let gr = if with_gpu { gpu_rows(st) } else { Vec::new() };
    let ng = gr.len();
    let has_load = d.has("load1");

    if narrow {
        // graph on top, then the CPU line, compact per-core numbers, GPUs, load
        let w = in_.r.w;
        let num_rows = core_number_rows(st, nc, w);
        let nd = gr.iter().filter(|g| has_detail(st, g)).count();
        let ndet = usize::from(nd > 0 && in_.r.h >= 1 + num_rows + ng + nd + usize::from(has_load) + 4);
        let mut lines = 1 + num_rows + ng + ndet * nd + usize::from(has_load);
        let summary_on = nc > 0 && in_.r.h >= lines + 4;
        if summary_on {
            lines += 1;
        }
        let gh = if in_.r.h > lines + 1 { in_.r.h - lines } else { 1 };
        cpu_graph(st, s, in_.sub(0, 0, w, gh), ng, true);
        let mut y = gh;
        if y < in_.r.h {
            cpu_line(st, s, in_.sub(0, y, w, 1));
            y += 1;
        }
        if y < in_.r.h {
            y += core_numbers(st, s, in_.sub(0, y, w, in_.r.h - y), nc);
        }
        if summary_on && y < in_.r.h {
            in_.text(s, 0, y, &core_summary(st, nc), gtext());
            y += 1;
        }
        for g in &gr {
            if y >= in_.r.h {
                break;
            }
            gpu_line(st, s, in_.sub(0, y, w, 1), g);
            y += 1;
            if ndet == 1 && y < in_.r.h && gpu_detail(st, s, in_.sub(0, y, w, 1), g) {
                y += 1;
            }
        }
        if has_load && y < in_.r.h {
            load_line(st, s, in_.sub(0, y, w, 1), false);
        }
        return;
    }

    // inner info box on the right, sized to its content and centred
    let lw = ulen(&sf!(8, "C{}", nc.saturating_sub(1))).max(3);
    // the GPU detail line is optional: only when the cores still fit in two
    // columns with it
    let base_rows = 1 + ng + usize::from(has_load);
    let ndet_rows = gr.iter().filter(|g| has_detail(st, g)).count();
    let det = usize::from(ndet_rows > 0 && in_.r.h >= 2 + base_rows + ndet_rows + nc.div_ceil(2));
    let fixed_rows = base_rows + det * ndet_rows;
    let avail_rows = in_.r.h.saturating_sub(2 + fixed_rows);
    let mut cols: usize = if nc >= 4 { 2 } else { 1 };
    while avail_rows > 0 && cols * avail_rows < nc {
        cols += 1;
    }
    let core_rows = if nc == 0 { 0 } else { avail_rows.min(nc.div_ceil(cols)) };
    // per-core temperatures only where the host reports them
    let temp_on = btheme::opts().coretemp && d.has("t.c.0");
    let max_panel = in_.r.w * 48 / 100;
    // entry: "C0  ⣀⣀⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣀⣤  56°C"
    let temp_w = if temp_on { 1 + 5 + 6 } else { 0 };
    let mut gw: usize = if temp_on { 10 } else { 16 };
    let mut panel_w;
    loop {
        let ew = lw + 1 + gw + 5 + temp_w;
        panel_w = cols * ew + (cols - 1) + 2;
        if panel_w <= max_panel || gw == 0 {
            break;
        }
        gw -= 1;
    }
    panel_w = max_panel.min(panel_w.max(44));
    let ew = (panel_w - 2 - (cols - 1)) / cols;
    let gw = ew.saturating_sub(lw + 1 + 5 + temp_w);
    let panel_h = in_.r.h.min(2 + core_rows + fixed_rows);
    let graph_w = in_.r.w - panel_w;
    cpu_graph(st, s, in_.sub(0, 0, graph_w, in_.r.h), ng, false);
    let pr = Rect { x: in_.r.x + graph_w, y: in_.r.y + (in_.r.h - panel_h) / 2, w: panel_w, h: panel_h };
    frame(s, pr, th.div_line);
    let pin = Reg { r: pr }.sub(1, 1, pr.w.saturating_sub(2), pr.h.saturating_sub(2));
    {
        let model = st.cpu_model();
        let freq = match d.get("cpu.mhz").filter(|_| btheme::opts().cpu_freq) {
            Some(m) if m >= 1000.0 => sf!(24, "{:.1} GHz", m / 1000.0),
            Some(m) => sf!(24, "{m:.0} MHz"),
            None => sf!(24, ""),
        };
        let fw = if freq.is_empty() { 0 } else { ulen(&freq) + 3 };
        let mlen = model.len().min(pr.w.saturating_sub(fw + 6));
        tag(s, pr, 2, 0, th.div_line, &[(cut(&model, mlen), title_st())], false);
        if !freq.is_empty() {
            tag_r(s, pr, pr.w - 1, 0, th.div_line, &[(&freq, title_st())], false);
        }
        let sum = core_summary(st, nc);
        if !sum.is_empty() && pr.h > 2 {
            tag(s, pr, 2, pr.h - 1, th.div_line, &[(&sum, gtext())], true);
        }
    }
    if pin.r.w == 0 || pin.r.h == 0 {
        return;
    }
    let mut y = 0;
    cpu_line(st, s, pin.sub(0, y, pin.r.w, 1));
    y += 1;
    {
        for i in 0..nc {
            let (Some(c), Some(row)) = (i.checked_div(core_rows), i.checked_rem(core_rows)) else { break };
            if c >= cols || y + row >= pin.r.h {
                continue;
            }
            let x0 = c * (ew + 1);
            if c > 0 {
                pin.put(s, x0 - 1, y + row, '│', div_st());
            }
            core_entry(st, s, pin.sub(x0, y + row, ew, 1), i, lw, gw, temp_on);
        }
        y += core_rows;
    }
    if has_load && y < pin.r.h {
        load_line(st, s, pin.sub(0, y, pin.r.w, 1), true);
        y += 1;
    }
    for g in &gr {
        if y >= pin.r.h {
            break;
        }
        gpu_line(st, s, pin.sub(0, y, pin.r.w, 1), g);
        y += 1;
        if det == 1 && y < pin.r.h && gpu_detail(st, s, pin.sub(0, y, pin.r.w, 1), g) {
            y += 1;
        }
    }
}

/// The GPU details as one dim line under the GPU row: SM clock and throttle
/// reason (NVIDIA), power against its limit, and the shared-memory pool (AMD
/// GTT). False when there is nothing.
fn has_detail(st: &State, row: &GpuRow) -> bool {
    let d = &st.dir;
    let pre = &row.prefix;
    let has = |suf: &str| d.has(&sf!(32, "{pre}.{suf}"));
    match row.kind {
        GpuKind::Nvidia => has("sm") || has("pl"),
        GpuKind::Amd => has("gttt") || has("pl"),
        GpuKind::Apple | GpuKind::Other => has("pl"),
    }
}

fn gpu_detail(st: &State, s: &mut Screen, g: Reg, row: &GpuRow) -> bool {
    let d = &st.dir;
    let pre = &row.prefix;
    let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
    let mut parts: Vec<super::SBuf<48>> = Vec::new();
    let mut warn = false;
    if row.kind == GpuKind::Nvidia
        && let Some(clk) = k("sm")
    {
        let why = gpu_throttle(k("thr"));
        warn = why.is_some();
        let sep = if warn { " · " } else { "" };
        parts.push(sf!(48, "{clk:.0} MHz{sep}{}", why.unwrap_or("")));
    }
    if let (Some(w), Some(l)) = (row.watts, k("pl"))
        && l > 0.0
    {
        parts.push(sf!(48, "{} of {l:.0}W ({:.0}%)", watts_str(w), 100.0 * w / l));
    }
    if row.kind == GpuKind::Amd
        && let (Some(u), Some(tt)) = (k("gtt"), k("gttt"))
        && tt > 0.0
    {
        parts.push(sf!(48, "shared {}/{}", mib(u), mib(tt)));
    }
    if parts.is_empty() {
        return false;
    }
    dot_parts(s, g, 4, 0, parts.iter().enumerate().map(|(i, p)| (&**p, if warn && i == 0 { warn_st() } else { gtext() })));
    true
}

/// Parts joined by " · " from column x of row y, up to the first that does
/// not fit.
fn dot_parts<'p>(s: &mut Screen, g: Reg, mut x: usize, y: usize, parts: impl Iterator<Item = (&'p str, Style)>) {
    for (i, (p, sty)) in parts.enumerate() {
        let sep = if i > 0 { 3 } else { 0 };
        if x + sep + ulen(p) > g.r.w {
            break;
        }
        if i > 0 {
            x += g.text(s, x, y, " · ", gtext());
        }
        x += g.text(s, x, y, p, sty);
    }
}

// ---------------------------------------------------------------- gpu

/// Box `8`, the dedicated GPU box: one section per GPU. A section is a
/// title row (name, utilization, temperature, power), the utilization
/// history graph, a memory meter with its history and a dim line of clocks,
/// fan, encoder/decoder, power against its limit and P-state. Lines a GPU
/// has no data for are left out (a Raspberry Pi V3D has utilization only).
/// When the box is too short to give every GPU a graph, each GPU gets its
/// one-line row instead.
fn gpu_box(st: &State, s: &mut Screen, r: Rect) {
    let in_ = box_(s, r, t().cpu_box, BOX_GPU, "gpu");
    if in_.r.w < 8 || in_.r.h < 1 {
        return;
    }
    let rows = gpu_rows(st);
    let ng = rows.len();
    if ng == 0 {
        return;
    }
    let per = in_.r.h / ng;
    if per < 3 {
        for (i, g) in rows.iter().enumerate().take(in_.r.h) {
            gpu_line(st, s, in_.sub(0, i, in_.r.w, 1), g);
        }
        return;
    }
    let mut y = 0;
    for (i, g) in rows.iter().enumerate() {
        let hh = if i + 1 == ng { in_.r.h - y } else { per };
        gpu_section(st, s, in_.sub(0, y, in_.r.w, hh), g);
        y += hh;
    }
}

/// Memory series of a GPU: (label, used suffix, total suffix).
fn gpu_mem_keys(kind: GpuKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        GpuKind::Amd => ("VRAM", "vram", "vramt"),
        GpuKind::Apple => ("GMEM", "mem", "memt"),
        GpuKind::Nvidia => ("VRAM", "mem", "memt"),
        GpuKind::Other => ("MEM", "mem", "memt"),
    }
}

/// The dim detail parts of a GPU section, most useful first, each with
/// whether it is a warning (throttling).
fn gpu_info_parts(st: &State, row: &GpuRow) -> Vec<(super::SBuf<40>, bool)> {
    let d = &st.dir;
    let pre = row.prefix;
    let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
    let mut parts = Vec::new();
    if let Some(clk) = k("sm") {
        parts.push((sf!(40, "core {:.0}MHz", clk), false));
    }
    if row.kind == GpuKind::Nvidia
        && let Some(why) = gpu_throttle(k("thr"))
    {
        parts.push((sf!(40, "{why}"), true));
    }
    if let Some(clk) = k("mclk") {
        parts.push((sf!(40, "mem {:.0}MHz", clk), false));
    }
    if let Some(f) = k("fan") {
        parts.push((sf!(40, "fan {:.0}%", f), false));
    }
    if let Some(e) = k("enc") {
        parts.push((sf!(40, "enc {:.0}%", e), false));
    }
    if let Some(e) = k("dec") {
        parts.push((sf!(40, "dec {:.0}%", e), false));
    }
    if let (Some(w), Some(l)) = (row.watts, k("pl"))
        && l > 0.0
    {
        parts.push((sf!(40, "{} of {:.0}W", watts_str(w), l), false));
    }
    if row.kind == GpuKind::Amd
        && let (Some(u), Some(tt)) = (k("gtt"), k("gttt"))
        && tt > 0.0
    {
        parts.push((sf!(40, "shared {}/{}", mib(u), mib(tt)), false));
    }
    if let Some(p) = k("ps") {
        parts.push((sf!(40, "P{:.0}", p), false));
    }
    parts
}

/// One GPU's section of the GPU box (see gpu_box).
fn gpu_section(st: &State, s: &mut Screen, g: Reg, row: &GpuRow) {
    let (w, h) = (g.r.w, g.r.h);
    if w == 0 || h == 0 {
        return;
    }
    if h < 2 {
        return gpu_line(st, s, g, row);
    }
    let d = &st.dir;
    let pre = row.prefix;
    // title: name, then "37% 61°C 182W" on the right
    let name = match st.gpus().nth(row.gi) {
        Some(gp) if super::privacy() < 2 => sf!(48, "{}", gp.name),
        _ => sf!(48, "{}", &*row.label),
    };
    let util = if st.zoomed() { super::last_z(&st.z.gpu[row.gi][..st.z.n]) } else { row.util };
    let pct = pct_txt(util, "-");
    let temp = row.temp.map_or(sf!(16, ""), fmt_temp);
    let watts = row.watts.map_or(sf!(16, ""), watts_str);
    let mut rw = ulen(&pct);
    for part in [&temp, &watts] {
        if !part.is_empty() {
            rw += 1 + ulen(part);
        }
    }
    let nw = w.saturating_sub(rw + 1);
    if nw > 0 {
        g.text(s, 0, 0, cut(&name, nw), BOLD);
    }
    if rw <= w {
        let mut x = w - rw;
        x += g.text(s, x, 0, &pct, pct_style(util));
        if !temp.is_empty() {
            x += 1 + g.text(s, x + 1, 0, &temp, temp_style(row.temp.unwrap_or(0.0)));
        }
        if !watts.is_empty() {
            g.text(s, x + 1, 0, &watts, PLAIN);
        }
    }

    // optional rows under the graph: memory meter, then details
    let (mlabel, mused, mtotal) = gpu_mem_keys(row.kind);
    let mem = match (d.get(&sf!(32, "{pre}.{mused}")), d.get(&sf!(32, "{pre}.{mtotal}"))) {
        (Some(u), Some(tt)) if tt > 0.0 => Some((u, tt)),
        _ => None,
    };
    let info = gpu_info_parts(st, row);
    let mut mem_on = mem.is_some();
    let mut info_on = !info.is_empty();
    let body = h - 1;
    // the graph keeps at least one row: details go first, then memory
    if body < 1 + usize::from(mem_on) + usize::from(info_on) {
        info_on = false;
    }
    if body < 1 + usize::from(mem_on) {
        mem_on = false;
    }
    let gh = body - usize::from(mem_on) - usize::from(info_on);
    let z = &st.z;
    g.graph_at(s, 0, 1, w, gh, &pick(st, &st.h_gpu[row.gi], &z.gpu[row.gi][..z.n]), graph::Opts { grad: t().cpu, ..graph::Opts::default() });
    let mut y = 1 + gh;
    if mem_on && let Some((u, tt)) = mem {
        let right = sf!(40, "{}/{}", mib(u), mib(tt));
        meter_line(s, g.sub(0, y, w, 1), mlabel, Some(100.0 * u / tt), &track(st, &sf!(32, "{pre}.{mused}")), tt, &right);
        y += 1;
    }
    if info_on && y < h {
        dot_parts(s, g, 0, y, info.iter().map(|(p, warn)| (&**p, if *warn { warn_st() } else { gtext() })));
    }
}

/// btop's CPU graph: total CPU upward; the lower half shows the GPU total
/// downward on GPU hosts (labelled "total ▲▼ gpu-totals"), or the CPU again
/// inverted (cpu_invert_lower), or nothing with cpu_single_graph.
/// `chip`: also name the CPU model at the right of the uptime line (the
/// narrow layout, which has no core panel titled with it).
fn cpu_graph(st: &State, s: &mut Screen, g: Reg, ng: usize, chip: bool) {
    let (w, h) = (g.r.w, g.r.h);
    if w == 0 || h == 0 {
        return;
    }
    cpu_graph_body(st, s, g, ng);
    let mut used = 0;
    if btheme::opts().uptime
        && let Some(boot) = st.info.num("boot")
    {
        let now = if st.last_t > 0 { st.last_t } else { sys::now() };
        // boot comes from the daemon: 1e300 or -1e300 must not overflow
        let u = sf!(40, " {}", uptime_str(now.saturating_sub(boot as i64)));
        if h >= 3 && w > ulen(&u) + 2 {
            used = g.text(s, 0, h - 1, &u, gtext());
        }
    }
    let model = st.cpu_model();
    if chip && h >= 3 && st.info.get("cpu").is_some() && model != "CPU" {
        let mw = ulen(&model);
        if w >= used + mw + 3 {
            g.text(s, w - mw - 1, h - 1, &model, gtext());
        }
    }
}

fn cpu_stat_src<'a>(st: &'a State, which: btheme::CpuStat) -> BSrc<'a> {
    let z = &st.z;
    match which {
        btheme::CpuStat::Total => pick(st, &st.h_cpu, &z.cpu[..z.n]),
        btheme::CpuStat::User => track(st, "cpu.usr"),
        btheme::CpuStat::System => track(st, "cpu.sys"),
        btheme::CpuStat::Iowait => track(st, "cpu.iow"),
    }
}

fn cpu_graph_body(st: &State, s: &mut Screen, g: Reg, ng: usize) {
    let (w, h) = (g.r.w, g.r.h);
    let bo = btheme::opts();
    let up_src = cpu_stat_src(st, bo.cpu_upper);
    let grad = t().cpu;
    let o = graph::Opts { grad, ..graph::Opts::default() };
    let lower_dir = if bo.invert_lower { graph::Dir::Down } else { graph::Dir::Up };
    if bo.single_graph || h < 4 {
        g.graph_at(s, 0, 0, w, h, &up_src, o);
        return;
    }
    let z = &st.z;
    let mut gpu_ms = MaxSrc::default();
    for gi in 0..ng.min(super::MAX_GPUS) {
        gpu_ms.push(pick(st, &st.h_gpu[gi], &z.gpu[gi][..z.n]));
    }
    let draw_split = |s: &mut Screen, lbl: &str, dn_src: &dyn Src| {
        let up = (h - 1) / 2;
        let dn = h - 1 - up;
        g.graph_at(s, 0, 0, w, up, &up_src, o);
        for x in 0..w {
            g.put(s, x, up, '─', div_st());
        }
        let lx = w.saturating_sub(ulen(lbl)) / 2;
        if w > ulen(lbl) + 2 {
            g.text(s, lx, up, lbl, gtext());
        }
        g.graph_at(s, 0, up + 1, w, dn, dn_src, graph::Opts { dir: lower_dir, ..o });
    };
    match bo.cpu_lower {
        btheme::CpuLower::Auto => {
            if !gpu_ms.is_empty() {
                let lbl = sf!(40, "{} ▲▼ gpu-totals", bo.cpu_upper.as_str());
                draw_split(s, &lbl, &gpu_ms);
                return;
            }
            if bo.cpu_upper != btheme::CpuStat::Total {
                let lbl = sf!(40, "{} ▲▼ {}", bo.cpu_upper.as_str(), bo.cpu_upper.as_str());
                draw_split(s, &lbl, &up_src);
                return;
            }
        }
        btheme::CpuLower::Gpu => {
            let lbl = sf!(40, "{} ▲▼ gpu-totals", bo.cpu_upper.as_str());
            draw_split(s, &lbl, &gpu_ms);
            return;
        }
        other => {
            let dn_stat = match other {
                btheme::CpuLower::Total => btheme::CpuStat::Total,
                btheme::CpuLower::User => btheme::CpuStat::User,
                btheme::CpuLower::System => btheme::CpuStat::System,
                btheme::CpuLower::Iowait => btheme::CpuStat::Iowait,
                _ => btheme::CpuStat::Total,
            };
            let dn_src = cpu_stat_src(st, dn_stat);
            let lbl = sf!(40, "{} ▲▼ {}", bo.cpu_upper.as_str(), dn_stat.as_str());
            draw_split(s, &lbl, &dn_src);
            return;
        }
    }
    let up = h.div_ceil(2);
    g.graph_at(s, 0, 0, w, up, &up_src, o);
    g.graph_at(s, 0, up, w, h - up, &up_src, graph::Opts { dir: lower_dir, ..o });
}

fn spark_opts(grad: Grad) -> graph::Opts {
    graph::Opts { grad, color: ColorBy::Value, baseline: Some(t().inactive_fg), ..graph::Opts::default() }
}

/// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W": meter, %, temperature history and
/// temperature, package power.
fn cpu_line(st: &State, s: &mut Screen, g: Reg) {
    let d = &st.dir;
    let w = g.r.w;
    let cpu = d.get("cpu");
    let temp = d.get("t.cpu");
    let ttxt = temp.map_or(sf!(16, ""), fmt_temp);
    let watts = cpu_watts(st).map_or(sf!(16, ""), watts_str);
    let mut right = 5; // " 100%"
    if !ttxt.is_empty() {
        right += 1 + ulen(&ttxt);
    }
    if !watts.is_empty() {
        right += 1 + ulen(&watts);
    }
    let spark = if temp.is_some() && w >= 4 + right + 16 { 5 } else { 0 };
    let mw = w.saturating_sub(4 + right + if spark > 0 { spark + 1 } else { 0 });
    g.text(s, 0, 0, "CPU", BOLD);
    if mw > 0 {
        g.meter_at(s, 4, 0, mw, cpu);
    }
    let mut x = 4 + mw;
    let pt = pct_txt(cpu, "");
    g.text_r(s, x + 5, 0, &pt, pct_style(cpu));
    x += 5;
    if spark > 0 {
        g.graph_at(s, x + 1, 0, spark, 1, &track(st, "t.cpu"), spark_opts(t().temp));
        x += spark + 1;
    }
    if let Some(c) = temp {
        x += 1;
        x += g.text(s, x, 0, &ttxt, temp_style(c));
    }
    if !watts.is_empty() && x + 1 + ulen(&watts) <= w {
        g.text(s, x + 1, 0, &watts, PLAIN);
    }
}

/// "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
#[allow(clippy::too_many_arguments)]
fn core_entry(st: &State, s: &mut Screen, g: Reg, i: usize, lw: usize, gw: usize, temp_on: bool) {
    g.text(s, 0, 0, &sf!(8, "C{i}"), BOLD);
    let mut x = lw + 1;
    let name = sf!(16, "c.{i}");
    if gw > 0 {
        g.graph_at(s, x, 0, gw, 1, &track(st, &name), spark_opts(t().cpu));
        x += gw;
    }
    let v = st.dir.get(&name);
    g.text_r(s, x + 5, 0, &pct_txt(v, ""), pct_style(v));
    x += 5;
    if temp_on {
        let tname = sf!(16, "t.c.{i}");
        if x + 6 <= g.r.w {
            g.graph_at(s, x + 1, 0, 5, 1, &track(st, &tname), spark_opts(t().temp));
        }
        x += 6;
        if let Some(c) = st.dir.get(&tname) {
            g.text_r(s, g.r.w.min(x + 6), 0, &fmt_temp(c), temp_style(c));
        }
    }
}

fn e_break(st: &State) -> Option<usize> {
    st.info.num("cores.e").map(|e| e.max(0.0) as usize)
}

/// Rows of the compact per-core numbers ("51 50 │ 72 53 ...") at width w.
fn core_number_rows(st: &State, nc: usize, w: usize) -> usize {
    if nc == 0 {
        return 0;
    }
    let brk = e_break(st);
    let (mut rows, mut x) = (1, 0);
    for i in 0..nc {
        let v = st.dir.get(&sf!(16, "c.{i}")).unwrap_or(0.0);
        let len = if v >= 99.5 {
            3
        } else if v >= 9.5 {
            2
        } else {
            1
        };
        let need = usize::from(x > 0) + if brk == Some(i) && i > 0 { 2 } else { 0 } + len;
        if x > 0 && x + need > w {
            rows += 1;
            x = 0;
        }
        x += need;
    }
    rows
}

fn core_numbers(st: &State, s: &mut Screen, g: Reg, nc: usize) -> usize {
    if nc == 0 {
        return 0;
    }
    let brk = e_break(st);
    let (mut x, mut y) = (0, 0);
    for i in 0..nc {
        let v = st.dir.get(&sf!(16, "c.{i}"));
        let txt = sf!(8, "{:.0}", v.unwrap_or(0.0).clamp(0.0, 100.0));
        let sep = brk == Some(i) && i > 0;
        let need = usize::from(x > 0) + if sep { 2 } else { 0 } + txt.len();
        if x > 0 && x + need > g.r.w {
            y += 1;
            x = 0;
        }
        if y >= g.r.h {
            return y;
        }
        if x > 0 {
            x += 1;
        }
        if sep {
            g.put(s, x, y, '│', PLAIN);
            x += 2;
        }
        x += g.text(s, x, y, &txt, pct_style(v));
    }
    y + 1
}

/// "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W": meter, %, utilization
/// history, memory, temperature history and temperature, power; fields go
/// from the right when narrow.
fn gpu_line(st: &State, s: &mut Screen, g: Reg, row: &GpuRow) {
    let w = g.r.w;
    let mem = match (row.used, row.total) {
        (Some(u), Some(tt)) => sf!(32, "{}/{}", mib(u), mib(tt)),
        _ => sf!(32, ""),
    };
    let temp = row.temp.map_or(sf!(16, ""), fmt_temp);
    let watts = row.watts.map_or(sf!(16, ""), watts_str);
    let lw = (ulen(&row.label) + 1).max(4);
    // optional parts, dropped from the right: watts, temp, temp history,
    // memory, util history
    let mut lens = [6, ulen(&mem), 6, ulen(&temp), ulen(&watts)];
    if mem.is_empty() {
        lens[1] = 0;
    }
    if row.temp.is_none() {
        lens[2] = 0;
    }
    let mut right = 5 + lens.iter().filter(|&&l| l > 0).map(|l| 1 + l).sum::<usize>();
    let mut k = lens.len();
    while k > 0 && lw + 8 + right > w {
        k -= 1;
        if lens[k] > 0 {
            right -= 1 + lens[k];
        }
        lens[k] = 0;
    }
    let mw = w.saturating_sub(lw + right);
    g.text(s, 0, 0, &row.label, BOLD);
    if mw > 0 {
        g.meter_at(s, lw, 0, mw, row.util);
    }
    let mut x = lw + mw;
    g.text_r(s, x + 5, 0, &pct_txt(row.util, ""), pct_style(row.util));
    x += 5;
    if lens[0] > 0 {
        let z = &st.z;
        g.graph_at(s, x + 1, 0, 5, 1, &pick(st, &st.h_gpu[row.gi], &z.gpu[row.gi][..z.n]), spark_opts(t().cpu));
        x += 6;
    }
    if lens[1] > 0 {
        x += 1;
        x += g.text(s, x, 0, &mem, PLAIN);
    }
    if lens[2] > 0 {
        g.graph_at(s, x + 1, 0, 5, 1, &track(st, &sf!(32, "{}.t", row.prefix)), spark_opts(t().temp));
        x += 6;
    }
    if lens[3] > 0 {
        x += 1;
        x += g.text(s, x, 0, &temp, temp_style(row.temp.unwrap_or(0.0)));
    }
    if lens[4] > 0 {
        x += 1;
        g.text(s, x, 0, &watts, PLAIN);
    }
}

/// "Load avg: 9.32 9.42 9.36", right-aligned in the info box.
fn load_line(st: &State, s: &mut Screen, g: Reg, right: bool) {
    let d = &st.dir;
    let Some(l1) = d.get("load1") else { return };
    let txt = match d.get("load5") {
        Some(l5) => sf!(64, "{l1:.2} {l5:.2} {:.2}", d.get("load15").unwrap_or(0.0)),
        None => sf!(64, "{l1:.2}"),
    };
    let nc = st.info.num("cores").unwrap_or(1.0);
    let x0 = if right { g.r.w.saturating_sub(10 + ulen(&txt)) } else { 0 };
    let x = x0 + g.text(s, x0, 0, "Load avg: ", PLAIN);
    g.text(s, x, 0, &txt, pct_style(Some(100.0 * l1 / nc.max(1.0))));
}

// ---------------------------------------------------------------- memory

/// bedside' four memory kinds in the theme's hues: app = used, wired =
/// available, comp = a blend of used and cached, cache = cached.
pub(crate) fn mem_inks() -> [Ink; 4] {
    let th = t();
    [th.used.e, th.available.e, blend(th.used.e, th.cached.e), th.cached.m]
}

/// Memory in MiB as the four segments app, wired, comp (mem.comp, else
/// zram) and cache (at most what the others and free leave), and free.
pub(crate) struct MemParts {
    pub v: [f64; 4],
    pub free: f64,
    /// the series comp comes from (None: the host has neither)
    pub comp: Option<&'static str>,
}

/// `used_as_app`: a host without the split counts everything used as app.
pub(crate) fn mem_parts(d: &super::Dir, total: f64, used_as_app: bool) -> MemParts {
    let comp = if d.has("mem.comp") {
        Some("mem.comp")
    } else if d.has("zram.mem") {
        Some("zram.mem")
    } else {
        None
    };
    let mut v = [d.get("mem.app").unwrap_or(0.0), d.get("mem.wired").unwrap_or(0.0), comp.and_then(|c| d.get(c)).unwrap_or(0.0), 0.0];
    if used_as_app && v[0] == 0.0 && v[1] == 0.0 {
        v[0] = d.get("mem.used").unwrap_or(0.0);
    }
    let free = d.get("mem.free").unwrap_or(0.0);
    let rest = (total - v[0] - v[1] - v[2] - free).max(0.0);
    v[3] = d.get("mem.cache").unwrap_or(rest).min(rest);
    MemParts { v, free, comp }
}

/// The segments stacked in one "■" meter `bw` cells wide from column x.
pub(crate) fn mem_meter(s: &mut Screen, g: Reg, x: usize, bw: usize, v: &[f64; 4], total: f64) {
    let inks = mem_inks();
    let (mut acc, mut drawn) = (0.0, 0);
    for k in 0..4 {
        acc += v[k];
        let upto = ((acc / total).clamp(0.0, 1.0) * bw as f64).round() as usize;
        while drawn < upto {
            g.put(s, x + drawn, 0, '■', st_(inks[k]));
            drawn += 1;
        }
    }
    while drawn < bw {
        g.put(s, x + drawn, 0, '■', st_(t().meter_bg));
        drawn += 1;
    }
}

/// Segment names as each OS reports them: macOS's Activity Monitor terms,
/// and on Linux used (anonymous/app), kernel (unreclaimable slab, stacks,
/// page tables), zram and buffers/cache.
const MEM_NAMES_MAC: [&str; 4] = ["app", "wired", "comp", "cache"];
const MEM_NAMES_LINUX: [&str; 4] = ["used", "kernel", "zram", "cache"];

fn mem_box(st: &State, s: &mut Screen, r: Rect) {
    let d = &st.dir;
    let in_ = box_(s, r, t().mem_box, BOX_MEM, "mem");
    if in_.r.w < 8 || in_.r.h == 0 {
        return;
    }
    if let Some(pm) = d.get("psi.mem").filter(|&pm| pm >= 1.0) {
        if bare() {
            tag_r(s, r, r.w - 1, 0, t().mem_box, &[(&sf!(24, "psi {pm:.0}%"), warn_st())], false);
        } else {
            border_text(s, r, 2, r.h - 1, &sf!(64, " memory pressure {pm:.0}% stalled · io {:.0}% ", d.get("psi.io").unwrap_or(0.0)), warn_st());
        }
    } else if let Some((lbl, warn)) = super::mem_press_label(d.get("mem.press.pct"), d.get("mem.press")) {
        let pst = if warn { warn_st() } else { gtext() };
        if bare() {
            tag_r(s, r, r.w - 1, 0, t().mem_box, &[(&sf!(24, "press {lbl}"), pst)], false);
        } else {
            border_text(s, r, 2, r.h - 1, &sf!(64, " memory pressure {lbl} "), pst);
        }
    }
    let Some(total) = d.get("mem.total") else {
        in_.text(s, 0, 0, "no memory data", PLAIN);
        return;
    };
    if st.mem_split {
        return mem_split(st, s, in_, total);
    }
    let inks = mem_inks();
    let MemParts { mut v, free, comp: comp_name } = mem_parts(d, total, false);
    // ZFS ARC counts as used on Linux (it is outside MemAvailable); btop's
    // zfs_arc_cached moves it to the cached segment, as it can be evicted
    let arc = d.get("arc.size");
    let arc_cached = btheme::opts().zfs_arc_cached;
    if arc_cached && let Some(a) = arc {
        let moved = a.min(v[0]).max(0.0);
        v[0] -= moved;
        v[3] += moved;
    }
    let used = v[0] + v[1] + v[2];
    let pct = 100.0 * used / total.max(1.0);
    // row 0: RAM ■■■■■■■■■■ 38% 23.5G/62.7G (narrow boxes: used only, so
    // the meter keeps at least 6 cells)
    let full = sf!(40, "{}/{}", mib(used), mib(total));
    let right = if in_.r.w > 4 + 6 + 5 + ulen(&full) { full } else { sf!(40, "{}", mib(used)) };
    in_.text(s, 0, 0, "RAM", BOLD);
    let bw = in_.r.w.saturating_sub(4 + 5 + ulen(&right) + 1);
    mem_meter(s, in_, 4, bw, &v, total);
    in_.text_r(s, 4 + bw + 5, 0, &sf!(8, "{pct:.0}%"), pct_style(Some(pct)));
    in_.text_r(s, in_.r.w, 0, &right, PLAIN);
    if in_.r.h < 2 {
        return;
    }
    // legend, wrapped onto a second row when the box is narrow:
    // ■app 18.6G ■wired 1.5G ■comp 3.4G ■cache 37.6G free 1.5G
    let (mut x, mut ly) = (0, 1);
    let linux = st.info.is_linux();
    let names = if linux { &MEM_NAMES_LINUX } else { &MEM_NAMES_MAC };
    let avail = d.get("mem.avail");
    for k in 0..7 {
        if k == 2 && comp_name.is_none() {
            continue;
        }
        if k == 5 && (!linux || avail.is_none()) {
            continue;
        }
        if k == 6 && arc.is_none() {
            continue;
        }
        let txt = match k {
            0..4 => sf!(32, "{} {}", names[k], mib(v[k])),
            4 => sf!(32, "free {}", mib(free)),
            5 => sf!(32, "avail {}", mib(avail.unwrap_or(0.0))),
            _ => match d.get("arc.hit") {
                Some(h) => sf!(32, "arc {} {h:.0}%hit", mib(arc.unwrap_or(0.0))),
                None => sf!(32, "arc {}", mib(arc.unwrap_or(0.0))),
            },
        };
        let tst = match k {
            0..4 => PLAIN,
            6 => gtext(),
            _ => st_(t().free.m),
        };
        let need = ulen(&txt) + usize::from(k < 4);
        if x > 0 && x + need > in_.r.w {
            if ly + 1 >= in_.r.h.saturating_sub(1) {
                break;
            }
            ly += 1;
            x = 0;
        }
        if k < 4 {
            x += in_.text(s, x, ly, "■", st_(inks[k]));
        }
        x += in_.text(s, x, ly, &txt, tst) + 1;
    }
    if in_.r.h < ly + 2 {
        return;
    }
    // the rest: the same stack over time, as a braille area chart, with a
    // memory pressure timeline under it when there is room
    let mut gh = in_.r.h - ly - 1;
    let press = mem_press_src(st);
    let ph = match press {
        Some(_) if gh >= 12 => 2,
        Some(_) if gh >= 5 => 1,
        _ => 0,
    };
    gh -= ph;
    let (app, cache) = (track(st, "mem.app"), track(st, "mem.cache"));
    let arc_src = if arc_cached && arc.is_some() { track(st, "arc.size") } else { BSrc::None };
    let app_s = ArcShift { base: app, app, arc: arc_src, add: false };
    let cache_s = ArcShift { base: cache, app, arc: arc_src, add: true };
    let (wired, comp) = (track(st, "mem.wired"), comp_name.map_or(BSrc::None, |c| track(st, c)));
    stacked_graph(s, in_.sub(0, ly + 1, in_.r.w, gh), &[&app_s, &wired, &comp, &cache_s], &inks, total);
    if let Some((src, top, label)) = press
        && ph > 0
    {
        let y = ly + 1 + gh;
        let top = top.unwrap_or_else(|| graph::nice_top((src.max(2 * in_.r.w) as f64).max(10.0)));
        in_.graph_at(
            s,
            0,
            y,
            in_.r.w,
            ph,
            &src,
            graph::Opts { top, color: ColorBy::Value, grad: t().cpu, baseline: Some(t().meter_bg), ..graph::Opts::default() },
        );
        if in_.r.w > 14 {
            in_.text(s, 0, y, label, gtext());
        }
    }
}

/// Memory pressure history for the ²mem timeline: macOS's pressure % (0 to
/// 100, Activity Monitor's green/yellow/red graph) or Linux PSI memory
/// stall % (scaled to its peak, at least 10%).
fn mem_press_src<'a>(st: &'a State) -> Option<(BSrc<'a>, Option<f64>, &'static str)> {
    if st.dir.has("mem.press.pct") {
        return Some((track(st, "mem.press.pct"), Some(100.0), "pressure"));
    }
    // the series is always registered on Linux; kernels with PSI off
    // (Raspberry Pi OS without psi=1) never give it a value
    if st.dir.get("psi.mem").is_some() {
        return Some((track(st, "psi.mem"), None, "mem stall"));
    }
    None
}

/// A memory segment with ZFS ARC moved from app (used) to cache, sample by
/// sample (`zfs_arc_cached`): app - min(arc, app), or cache + min(arc, app).
struct ArcShift<'a> {
    base: BSrc<'a>,
    app: BSrc<'a>,
    arc: BSrc<'a>,
    add: bool,
}

impl Src for ArcShift<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        let b = self.base.at(n, i)?;
        let moved = match (self.arc.at(n, i), self.app.at(n, i)) {
            (Some(a), Some(p)) => a.min(p).max(0.0),
            _ => 0.0,
        };
        Some(if self.add { b + moved } else { (b - moved).max(0.0) })
    }
}

/// Stacked area chart: each sample stacks srcs[0..] from the bottom; a cell
/// takes the colour of the segment covering most of its vertical sub-levels.
/// Honours `btheme::opts().graph_symbol` (`braille`, `block`, `tty`).
fn stacked_graph(s: &mut Screen, g: Reg, srcs: &[&dyn Src], inks: &[Ink], top: f64) {
    let (w, h) = (g.r.w, g.r.h);
    if w == 0 || h == 0 || !graph::positive(top) {
        return;
    }
    let sym = btheme::opts().graph_symbol;
    let ns = srcs.len();
    if sym != graph::Symbol::Braille {
        const BLOCK_UP: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        const TTY_UP: [char; 5] = [' ', '.', ':', '=', '#'];
        let per_row = if sym == graph::Symbol::Block { 8usize } else { 4usize };
        let levels = (h * per_row) as f64;
        let mut cum = [0usize; 5];
        for cx in 0..w {
            let mut acc = 0.0;
            cum[0] = 0;
            for (k, src) in srcs.iter().enumerate() {
                acc += src.at(w, cx).unwrap_or(0.0) as f64;
                cum[k + 1] = ((acc / top).clamp(0.0, 1.0) * levels).round() as usize;
            }
            for row in 0..h {
                let base = (h - 1 - row) * per_row;
                let f = cum[ns].saturating_sub(base).min(per_row);
                if f == 0 {
                    g.put(s, cx, row, ' ', PLAIN);
                    continue;
                }
                let (mut best, mut best_n) = (0, 0);
                for k in 0..ns {
                    let lo = cum[k].max(base);
                    let hi = cum[k + 1].min(base + per_row);
                    let cnt = hi.saturating_sub(lo);
                    if cnt > best_n {
                        best_n = cnt;
                        best = k;
                    }
                }
                let ch = if sym == graph::Symbol::Block { BLOCK_UP[f] } else { TTY_UP[f] };
                g.put(s, cx, row, ch, st_(inks[best]));
            }
        }
        return;
    }
    let n = 2 * w;
    let dots = (h * 4) as f64;
    let mut cum = [[0usize; 5]; 2];
    for cx in 0..w {
        for (sub, c) in cum.iter_mut().enumerate() {
            let mut acc = 0.0;
            c[0] = 0;
            for (k, src) in srcs.iter().enumerate() {
                acc += src.at(n, 2 * cx + sub).unwrap_or(0.0) as f64;
                c[k + 1] = ((acc / top).clamp(0.0, 1.0) * dots).round() as usize;
            }
        }
        for row in 0..h {
            let base = (h - 1 - row) * 4; // dots below this row
            let fl = cum[0][ns].saturating_sub(base).min(4) as u8;
            let fr = cum[1][ns].saturating_sub(base).min(4) as u8;
            if fl == 0 && fr == 0 {
                g.put(s, cx, row, ' ', PLAIN);
                continue;
            }
            let (mut best, mut best_n) = (0, 0);
            for k in 0..ns {
                let cnt: usize = (0..2)
                    .map(|sub| {
                        let lo = cum[sub][k].max(base);
                        let hi = cum[sub][k + 1].min(base + 4);
                        hi.saturating_sub(lo)
                    })
                    .sum();
                if cnt > best_n {
                    best_n = cnt;
                    best = k;
                }
            }
            g.put(s, cx, row, graph::cell(fl, fr, graph::Dir::Up), st_(inks[best]));
        }
    }
}

/// btop's gradient for a memory kind (split view).
fn mem_grad(series: &str) -> Grad {
    let th = t();
    if series.ends_with(".avail") {
        th.available
    } else if series.ends_with(".cache") {
        th.cached
    } else if series.ends_with(".free") {
        th.free
    } else {
        th.used
    }
}

/// mem_graphs = "split": one labelled history per kind.
fn mem_split(st: &State, s: &mut Screen, in_: Reg, total: f64) {
    let d = &st.dir;
    let mac = st.info.get("os") == Some("macos");
    let items: &[(&str, &str)] = if mac {
        &[("App", "mem.app"), ("Wired", "mem.wired"), ("Compressed", "mem.comp"), ("Cached", "mem.cache"), ("Free", "mem.free")]
    } else {
        &[("Used", "mem.app"), ("Kernel", "mem.wired"), ("Zram", "zram.mem"), ("Cached", "mem.cache"), ("Free", "mem.free"), ("Available", "mem.avail")]
    };
    in_.text(s, 0, 0, "Total:", BOLD);
    in_.text_r(s, in_.r.w, 0, &mib(total), BOLD);
    let rows = in_.r.h - 1;
    let per = rows / items.len();
    for (i, &(label, series)) in items.iter().enumerate() {
        let v = d.get(series);
        let pct = v.map(|x| 100.0 * x / total.max(1.0));
        let val = v.map_or(sf!(24, "-"), mib);
        let ptxt = pct_txt(pct, "");
        let src = track(st, series);
        if per >= 2 {
            // "Used:      42%      13.3G" then its history below
            let y = 1 + i * per;
            let x = in_.text(s, 0, y, &sf!(16, "{label}:"), PLAIN);
            in_.text_r(s, (x + 5).max(16), y, &ptxt, pct_style(pct));
            in_.text_r(s, in_.r.w, y, &val, PLAIN);
            in_.graph_at(s, 0, y + 1, in_.r.w, per - 1, &src, graph::Opts { top: total, grad: mem_grad(series), ..graph::Opts::default() });
        } else {
            let y = 1 + i;
            if y >= in_.r.h {
                break;
            }
            let lw = if in_.r.w >= 30 { 12 } else { 6 };
            in_.text(s, 0, y, &sf!(16, "{}:", cut(label, lw - 1)), PLAIN);
            in_.text_r(s, lw + 4, y, &ptxt, pct_style(pct));
            let vw = ulen(&val);
            let gx = lw + 5;
            if in_.r.w > gx + vw + 2 {
                in_.graph_at(
                    s,
                    gx,
                    y,
                    in_.r.w - gx - vw - 1,
                    1,
                    &src,
                    graph::Opts { top: total, color: ColorBy::Value, grad: mem_grad(series), ..graph::Opts::default() },
                );
            }
            in_.text_r(s, in_.r.w, y, &val, PLAIN);
        }
    }
}

// ---------------------------------------------------------------- disks

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiskKind {
    Fs,
    Swap,
    Bare,
}

struct DiskEnt<'a> {
    label: Cow<'a, str>,
    kind: DiskKind,
    size: f64,
    used: f64,
    ms: MaxSrc<'a>,
    has_io: bool,
    rd: f64,
    wr: f64,
    util: Option<f64>,
}

impl<'a> DiskEnt<'a> {
    fn new(label: &'a str, kind: DiskKind) -> Self {
        DiskEnt { label: Cow::Borrowed(label), kind, size: 0.0, used: 0.0, ms: MaxSrc::default(), has_io: false, rd: 0.0, wr: 0.0, util: None }
    }
    /// Rows this entry takes in layout mode m (4: name, IO, Used, Free;
    /// 3: no Free; 2: name with rates, Used; 1: one line).
    fn rows(&self, m: usize) -> usize {
        match self.kind {
            DiskKind::Fs => m,
            DiskKind::Swap => {
                if m == 4 {
                    3
                } else if m >= 2 {
                    2
                } else {
                    1
                }
            }
            DiskKind::Bare => {
                if m >= 2 {
                    2
                } else {
                    1
                }
            }
        }
    }
}

fn dev_list<'a>(st: &'a State, label: &str) -> Option<&'a str> {
    st.info.get2("fs.", &sf!(96, "{label}.dev"))
}

fn disks_filter_allows(filter: &str, label: &str) -> bool {
    let f = filter.trim();
    if f.is_empty() {
        return true;
    }
    let (exclude, rest) = match f.strip_prefix("exclude=") {
        Some(r) => (true, r),
        None => (false, f),
    };
    let mut any = false;
    let mut matched = false;
    for tok in rest.split_whitespace() {
        any = true;
        let t = tok.trim_end_matches('/');
        let norm_tok = if t.is_empty() { "/" } else { t };
        let norm_lbl = if label == "root" { "/" } else { label };
        if label == tok || norm_lbl == norm_tok || (norm_tok == "/" && label == "root") {
            matched = true;
            break;
        }
    }
    if !any {
        return true;
    }
    if exclude { !matched } else { matched }
}

fn disk_box(st: &State, s: &mut Screen, r: Rect, hits: &mut Hits) {
    let d = &st.dir;
    let col = t().mem_box;
    let in_ = box_(s, r, col, BOX_DISKS, "disks");
    if in_.r.w < 12 || in_.r.h == 0 {
        return;
    }
    // top-right `Io` toggle tag (clickable -> 'I')
    let io_st = if st.disk_io_mode { title_st() } else { inactive() };
    let tw = tag_r(s, r, r.w - 1, 0, col, &[("I", hi_st()), ("o", io_st)], false);
    if tw > 0 {
        hits.add(r.x + r.w - 1 - tw, r.y, tw, 1, Act::Key(b'I'));
    }
    // all disks present in series directory
    let disks: Vec<&str> = d.names.iter().filter(|n| n.starts_with("d.") && n.ends_with(".u") && n.len() >= 4).map(|n| &n[2..n.len() - 2]).collect();
    if st.disk_io_mode && !disks.is_empty() {
        disk_io_graphs(st, s, in_, &disks);
        return;
    }
    const MAX_ENTS: usize = 24;
    let mut ents: Vec<DiskEnt> = Vec::new();
    let only_disk = if disks.len() == 1 { Some(disks[0]) } else { None };
    let filter = btheme::with_text(|t| t.disks_filter.clone());
    for name in &d.names {
        if ents.len() + 2 >= MAX_ENTS {
            break;
        }
        let Some(label) = name.strip_prefix("fs.").and_then(|x| x.strip_suffix(".size")) else { continue };
        if !disks_filter_allows(&filter, label) {
            continue;
        }
        let mut e = DiskEnt::new(label, DiskKind::Fs);
        e.size = d.get(name).unwrap_or(0.0);
        e.used = d.get(&sf!(96, "fs.{label}.used")).unwrap_or(0.0);
        for dev in dev_list(st, label).or(only_disk).unwrap_or("").split(',') {
            if dev.is_empty() {
                continue;
            }
            let src = track(st, &sf!(96, "d.{dev}.u"));
            if matches!(src, BSrc::None) {
                continue;
            }
            e.ms.push(src);
            e.has_io = true;
            e.rd += d.get(&sf!(96, "d.{dev}.r")).unwrap_or(0.0);
            e.wr += d.get(&sf!(96, "d.{dev}.w")).unwrap_or(0.0);
        }
        ents.push(e);
    }
    let swap_total = d.get("swap.total").unwrap_or(0.0);
    if btheme::opts().swap_disk && swap_total > 0.0 {
        let mut e = DiskEnt::new("swap", DiskKind::Swap);
        e.size = swap_total;
        e.used = d.get("swap.used").unwrap_or(0.0);
        ents.push(e);
    }
    // disks under no listed filesystem get an I/O entry (as classic shows)
    if only_disk.is_none() {
        for &dev in &disks {
            if ents.len() == MAX_ENTS {
                break;
            }
            let claimed = ents.iter().any(|e| e.kind == DiskKind::Fs && dev_list(st, &e.label).unwrap_or("").split(',').any(|x| x == dev));
            if claimed {
                continue;
            }
            let mut e = DiskEnt::new(dev, DiskKind::Bare);
            e.has_io = true;
            e.ms.push(track(st, &sf!(96, "d.{dev}.u")));
            e.rd = d.get(&sf!(96, "d.{dev}.r")).unwrap_or(0.0);
            e.wr = d.get(&sf!(96, "d.{dev}.w")).unwrap_or(0.0);
            e.util = d.get(&sf!(96, "d.{dev}.u"));
            ents.push(e);
        }
    }
    if ents.is_empty() {
        in_.text(s, 0, 0, "no filesystems", PLAIN);
        return;
    }
    // the most detailed mode that fits every entry
    let mut mode = 4;
    while mode > 1 {
        if ents.iter().map(|e| e.rows(mode)).sum::<usize>() <= in_.r.h {
            break;
        }
        mode -= 1;
    }
    let mut y = 0;
    for (ei, e) in ents.iter_mut().enumerate() {
        if y >= in_.r.h {
            break;
        }
        if e.kind != DiskKind::Swap
            && let Cow::Owned(m) = super::masked(2, "disk", ei + 1, &e.label)
        {
            e.label = Cow::Owned(m);
        }
        let g = in_.sub(0, y, in_.r.w, e.rows(mode));
        y += e.rows(mode);
        disk_entry(s, g, e, mode);
    }
}

fn disk_entry(s: &mut Screen, g: Reg, e: &DiskEnt, mode: usize) {
    let w = g.r.w;
    let lw = ulen(&e.label).clamp(4, 12);
    let pct = (e.size > 0.0).then(|| 100.0 * e.used / e.size);
    let pt = pct_txt(pct, "");
    let label = cut(&e.label, lw);
    if mode == 1 {
        // name ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
        g.text(s, 0, 0, label, title_st());
        if e.kind == DiskKind::Bare {
            return io_line(s, g, lw + 1, e, true);
        }
        let tail = sf!(40, "{}/{}", mib(e.used), mib(e.size));
        let mx = lw + 1;
        let room = w.saturating_sub(mx + 5 + ulen(&tail) + 1);
        if room > 0 {
            g.meter_g(s, mx, 0, room, pct, t().used);
        }
        g.text_r(s, mx + room + 5, 0, &pt, pct_style(pct));
        g.text_r(s, w, 0, &tail, PLAIN);
        return;
    }
    // header: "name ───── ▼1.2M ▲300K ── 1.81T"
    g.text(s, 0, 0, label, title_st());
    let size_s = if e.kind == DiskKind::Bare { sf!(24, "") } else { mib(e.size) };
    let mut x = e.label.len().min(lw);
    let end = w.saturating_sub(ulen(&size_s) + 1);
    let rates = if e.has_io && btheme::opts().io_stat { sf!(48, " ▼{} ▲{} ", human(e.rd * 1024.0, ""), human(e.wr * 1024.0, "")) } else { sf!(48, "") };
    let rx = end.saturating_sub(ulen(&rates));
    while x < w.saturating_sub(ulen(&size_s)) {
        g.put(s, x, 0, '─', div_st());
        x += 1;
    }
    if !rates.is_empty() && rx > lw + 2 {
        g.text(s, rx, 0, &rates, PLAIN);
    }
    if !size_s.is_empty() {
        g.text_r(s, w, 0, &size_s, PLAIN);
    }
    let mut y = 1;
    // IO row (modes 3 and 4)
    if (mode >= 3 || e.kind == DiskKind::Bare) && e.has_io && y < g.r.h {
        io_line(s, g.sub(0, y, w, 1), 0, e, false);
        y += 1;
    }
    if e.kind == DiskKind::Bare {
        return;
    }
    // Used / Free
    let rows_left = g.r.h.saturating_sub(y);
    let th = t();
    let fields = [("Used:", e.used, th.used), ("Free:", (e.size - e.used).max(0.0), th.free)];
    for &(l, v, grad) in &fields[..rows_left.min(2)] {
        let fp = (e.size > 0.0).then(|| 100.0 * v / e.size);
        let vs = mib(v);
        g.text(s, 1, y, l, PLAIN);
        g.text_r(s, 11, y, &pct_txt(fp, ""), pct_style(fp));
        let mx = 12;
        if w > mx + ulen(&vs) + 2 {
            g.meter_g(s, mx, y, w - mx - ulen(&vs) - 1, fp, grad);
        }
        g.text_r(s, w, y, &vs, PLAIN);
        y += 1;
    }
}

/// " IO% ⣀⣀⣤⣶" (and with `rates`: "▼1M ▲2M 12%" at the end).
fn io_line(s: &mut Screen, g: Reg, x0: usize, e: &DiskEnt, rates: bool) {
    let w = g.r.w;
    let tail = if rates {
        let u = e.util.map_or(sf!(8, ""), |v| sf!(8, "{v:3.0}%"));
        sf!(48, "▼{} ▲{} {u}", human(e.rd * 1024.0, ""), human(e.wr * 1024.0, ""))
    } else {
        sf!(48, "")
    };
    let tx = w.saturating_sub(ulen(&tail));
    if !tail.is_empty() && tx > x0 + 1 {
        g.text_r(s, w, 0, &tail, PLAIN);
    }
    g.text(s, x0 + 1, 0, "IO%", PLAIN);
    let gx = x0 + 5;
    let gend = if tail.is_empty() { w.saturating_sub(1) } else { tx.saturating_sub(1) };
    if gend > gx + 2 {
        g.graph_at(s, gx, 0, gend - gx, 1, &e.ms, spark_opts(t().cpu));
    }
}

/// Mirrored Read ▲ / Write ▼ throughput graphs per disk (`I` toggle / `io_mode`).
fn disk_io_graphs(st: &State, s: &mut Screen, in_: Reg, disks: &[&str]) {
    let d = &st.dir;
    let th = t();
    let max_show = (in_.r.h / 2).max(1).min(disks.len());
    let per = (in_.r.h / max_show).max(1);
    let cols = btheme::opts().graph_symbol.cols();
    let mut y = 0;
    for (di, &dev) in disks.iter().take(max_show).enumerate() {
        let h = if di + 1 == max_show { in_.r.h.saturating_sub(y) } else { per };
        if h == 0 || y >= in_.r.h {
            break;
        }
        let g = in_.sub(0, y, in_.r.w, h);
        y += h;
        let lbl = super::masked(2, "disk", di + 1, dev);
        let rd = d.get(&sf!(96, "d.{dev}.r")).unwrap_or(0.0) * 1024.0;
        let wr = d.get(&sf!(96, "d.{dev}.w")).unwrap_or(0.0) * 1024.0;
        let util = d.get(&sf!(96, "d.{dev}.u"));
        let u_s = util.map_or(sf!(8, ""), |u| sf!(8, " {u:.0}%"));
        let rates = sf!(64, " ▲{} ▼{}{u_s}", rate_str(rd), rate_str(wr));
        let lw = ulen(&lbl).min(g.r.w.saturating_sub(ulen(&rates) + 1));
        g.text(s, 0, 0, cut(&lbl, lw), title_st());
        for x in lw..g.r.w.saturating_sub(ulen(&rates)) {
            g.put(s, x, 0, '─', div_st());
        }
        g.text_r(s, g.r.w, 0, &rates, PLAIN);
        if h <= 1 {
            continue;
        }
        let gh = h - 1;
        let up_h = gh.div_ceil(2);
        let dn_h = gh - up_h;
        let rd_src = ScaleSrc(track(st, &sf!(96, "d.{dev}.r")), 1024.0);
        let wr_src = ScaleSrc(track(st, &sf!(96, "d.{dev}.w")), 1024.0);
        let n = g.r.w * cols;
        let top = nice_rate((rd_src.max(n) as f64).max(wr_src.max(n) as f64));
        g.graph_at(s, 0, 1, g.r.w, up_h, &rd_src, graph::Opts { top, dir: graph::Dir::Up, grad: th.available, ..graph::Opts::default() });
        if dn_h > 0 {
            g.graph_at(s, 0, 1 + up_h, g.r.w, dn_h, &wr_src, graph::Opts { top, dir: graph::Dir::Down, grad: th.used, ..graph::Opts::default() });
        }
        if g.r.w > 8 {
            g.text(s, 0, 1, &human(top, "/s"), gtext());
        }
    }
}

// ---------------------------------------------------------------- network

fn net_box(st: &State, s: &mut Screen, r: Rect, hits: &mut Hits) {
    let d = &st.dir;
    let th = t();
    let col = th.net_box;
    let in_ = box_(s, r, col, BOX_NET, "net");
    if in_.r.w < 10 || in_.r.h < 2 {
        return;
    }
    // pinned interface (`i` key / `[btop] net_iface`), or summed physical interfaces
    let pinned = st.net_iface.as_deref().filter(|ifn| d.has(&sf!(96, "n.{ifn}.rx")));
    let mut best = pinned.unwrap_or("");
    let mut best_tot = -1.0;
    let (mut rx_tot, mut tx_tot) = (None::<f64>, None::<f64>);
    if let Some(ifn) = pinned {
        rx_tot = d.get(&sf!(96, "n.{ifn}.rxtot"));
        tx_tot = d.get(&sf!(96, "n.{ifn}.txtot"));
    } else {
        for name in &d.names {
            let Some(ifn) = name.strip_prefix("n.").and_then(|x| x.strip_suffix(".rxtot")) else { continue };
            if !matches!(st.iface_kind(ifn), "ether" | "wifi") {
                continue;
            }
            let rt = d.get(name).unwrap_or(0.0);
            let tt = d.get(&sf!(96, "n.{ifn}.txtot")).unwrap_or(0.0);
            rx_tot = Some(rx_tot.unwrap_or(0.0) + rt);
            tx_tot = Some(tx_tot.unwrap_or(0.0) + tt);
            if rt + tt > best_tot {
                best_tot = rt + tt;
                best = ifn;
            }
        }
    }
    // title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐en0┌"
    {
        let mut x = 2 + tag_width(&[("⁴", PLAIN), ("net", PLAIN)]);
        let ip = if best.is_empty() || super::privacy() > 0 { "" } else { st.info.get2("addr.", best).unwrap_or("") };
        x += tag(s, r, x, 0, col, &[(ip, title_st())], false);
        let mut end = r.w - 1;
        if super::privacy() < 2 && !best.is_empty() {
            let if_st = if pinned.is_some() { hi_st() } else { title_st() };
            let tw = tag_r(s, r, end, 0, col, &[(best, if_st)], false);
            if tw > 0 {
                hits.add(r.x + end - tw, r.y, tw, 1, Act::Key(b'i'));
                end = end.saturating_sub(tw);
            }
        }
        let sync_st = if st.net_sync { title_st() } else { inactive() };
        if end > x + 8 {
            let tw = tag_r(s, r, end, 0, col, &[("s", hi_st()), ("ync", sync_st)], false);
            if tw > 0 {
                hits.add(r.x + end - tw, r.y, tw, 1, Act::Key(b's'));
            }
        }
    }
    {
        let mut ts_w = 0;
        if let Some((ts_rx, ts_tx)) = st.vpn_rates()
            && !bare()
        {
            let tl = sf!(80, "{} ▼{} ▲{}", super::vpn_label(), rate_str(ts_rx), rate_str(ts_tx));
            ts_w = tag_r(s, r, r.w - 1, r.h - 1, col, &[(&tl, gtext())], true);
        }
        // Wi-Fi PHY on the bottom border when the shown interface is Wi-Fi:
        // "-54dBm snr 38 · 866Mb/s", the signal coloured by quality
        if !bare()
            && st.iface_kind(best) == "wifi"
            && let Some(rssi) = d.get("wifi.rssi")
        {
            let sig = sf!(24, "{rssi:.0}dBm");
            let sig_st = if rssi >= -60.0 {
                st_(t().cpu.s)
            } else if rssi >= -70.0 {
                st_(t().cpu.m)
            } else {
                warn_st()
            };
            let mut rest = super::SBuf::<48>::new();
            if let Some(n) = d.get("wifi.noise") {
                let _ = write!(rest, " snr {:.0}", rssi - n);
            }
            if let Some(rate) = d.get("wifi.rate").filter(|&x| x > 0.0) {
                let _ = write!(rest, " · {:.0}Mb/s", rate);
            }
            let parts = [(&*sig, sig_st), (&*rest, gtext())];
            let full_w = tag_width(&parts);
            if 2 + full_w + ts_w + 1 < r.w {
                tag(s, r, 2, r.h - 1, col, &parts, true);
            } else if 2 + tag_width(&parts[..1]) + ts_w + 1 < r.w {
                tag(s, r, 2, r.h - 1, col, &parts[..1], true);
            }
        }
    }
    let der = st.derive(&|n| d.get(n));
    let zoomed = st.zoomed();
    let z = &st.z;
    let rx_all = pick(st, &st.h_rx, &z.rx[..z.n]);
    let tx_all = pick(st, &st.h_tx, &z.tx[..z.n]);
    let rx_one = pinned.map(|ifn| ScaleSrc(track(st, &sf!(96, "n.{ifn}.rx")), 1024.0));
    let tx_one = pinned.map(|ifn| ScaleSrc(track(st, &sf!(96, "n.{ifn}.tx")), 1024.0));
    let rx_src: &dyn Src = match &rx_one {
        Some(o) => o,
        None => &rx_all,
    };
    let tx_src: &dyn Src = match &tx_one {
        Some(o) => o,
        None => &tx_all,
    };
    // rates box on the right when there is room, else two lines below
    let ib_w = 27;
    let side = in_.r.w >= ib_w + 20 && in_.r.h >= 6;
    let info_rows = if side { 0 } else { in_.r.h.saturating_sub(2).min(2) };
    let gw = if side { in_.r.w - ib_w } else { in_.r.w };
    let gh_total = in_.r.h - info_rows;
    let up_h = gh_total.div_ceil(2);
    let dn_h = gh_total - up_h;
    let n = gw * btheme::opts().graph_symbol.cols();
    let rx_max = rx_src.max(n) as f64;
    let tx_max = tx_src.max(n) as f64;
    let bo = btheme::opts();
    let mut rtop = if !bo.net_auto && bo.net_download_mbit > 0 { bo.net_download_mbit as f64 * 125_000.0 } else { nice_rate(rx_max) };
    let mut ttop = if !bo.net_auto && bo.net_upload_mbit > 0 { bo.net_upload_mbit as f64 * 125_000.0 } else { nice_rate(tx_max) };
    if st.net_sync {
        rtop = rtop.max(ttop);
        ttop = rtop;
    }
    in_.graph_at(s, 0, 0, gw, up_h, rx_src, graph::Opts { top: rtop, dir: graph::Dir::Up, grad: th.download, ..graph::Opts::default() });
    in_.graph_at(s, 0, up_h, gw, dn_h, tx_src, graph::Opts { top: ttop, dir: graph::Dir::Down, grad: th.upload, ..graph::Opts::default() });
    // scale labels: top-left and bottom-left
    if gw > 8 {
        in_.text(s, 0, 0, &human(rtop, ""), gtext());
        if dn_h > 0 {
            in_.text(s, 0, gh_total - 1, &human(ttop, ""), gtext());
        }
    }
    let rx = pinned.map_or_else(|| der.rx.unwrap_or(0.0), |ifn| d.get(&sf!(96, "n.{ifn}.rx")).unwrap_or(0.0) * 1024.0);
    let tx = pinned.map_or_else(|| der.tx.unwrap_or(0.0), |ifn| d.get(&sf!(96, "n.{ifn}.tx")).unwrap_or(0.0) * 1024.0);
    if side {
        // "▼ 5.97 KiB/s (0.05 Mbps)" / "▼ Top: …" / "▼ Total: …", then ▲
        let per = if in_.r.h >= 10 {
            3
        } else if in_.r.h >= 8 {
            2
        } else {
            1
        };
        let gap = usize::from(in_.r.h >= 2 * per + 3);
        let bh = 2 * per + gap + 2;
        let br = Rect { x: in_.r.x + gw, y: in_.r.y + in_.r.h.saturating_sub(bh) / 2, w: ib_w, h: bh.min(in_.r.h) };
        frame(s, br, th.div_line);
        tag(s, br, 2, 0, th.div_line, &[("download", title_st())], false);
        tag(s, br, 2, br.h - 1, th.div_line, &[("upload", title_st())], true);
        let g = Reg { r: br }.sub(1, 1, br.w - 2, br.h.saturating_sub(2));
        net_info(s, g, 0, per, "▼", th.download.e, rx, rx_max, rx_tot, zoomed);
        net_info(s, g, per + gap, per, "▲", th.upload.e, tx, tx_max, tx_tot, zoomed);
    } else if info_rows > 0 {
        let y0 = gh_total;
        in_.text(s, 0, y0, &sf!(96, "▼ {}  ▲ {}", rate_str(rx), rate_str(tx)), PLAIN);
        if info_rows > 1 {
            let t2 = match rx_tot {
                Some(rt) => sf!(96, "Total ▼ {} ▲ {}", mib(rt), mib(tx_tot.unwrap_or(0.0))),
                None => sf!(96, "Top ▼ {} ▲ {}", rate_str(rx_max), rate_str(tx_max)),
            };
            in_.text(s, 0, y0 + 1, &t2, PLAIN);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn net_info(s: &mut Screen, g: Reg, y: usize, rows: usize, arrow: &str, col: Ink, now: f64, top: f64, total: Option<f64>, zoomed: bool) {
    if rows == 0 || y >= g.r.h {
        return;
    }
    g.text(s, 0, y, arrow, st_(col));
    g.text(s, 2, y, &sf!(64, "{} ({})", rate_str(now), mbps(now)), PLAIN);
    if rows > 1 && y + 1 < g.r.h {
        g.text(s, 0, y + 1, arrow, st_(col));
        g.text(s, 2, y + 1, if zoomed { "Peak:" } else { "Top:" }, PLAIN);
        g.text_r(s, g.r.w, y + 1, &rate_str(top), PLAIN);
    }
    if rows > 2
        && y + 2 < g.r.h
        && let Some(tt) = total
    {
        g.text(s, 0, y + 2, arrow, st_(col));
        g.text(s, 2, y + 2, "Total:", PLAIN);
        g.text_r(s, g.r.w, y + 2, &mib(tt), PLAIN);
    }
}

// ---------------------------------------------------------------- help & options overlay

pub(crate) const HELP_OPT_COUNT: usize = 16;

/// The keys the `?` overlay lists: those of the view under it.
fn help_keys(st: &State) -> Vec<(&'static str, &'static str)> {
    let common = [("p  r  q", "privacy · reconnect · quit"), ("?  Esc", "close this help")];
    let mut k: Vec<(&str, &str)> = if st.show_agents {
        vec![
            ("t c m n", "sort: tokens/min · CPU · memory · most recent"),
            ("d", "totals: today · yesterday · last 7 · last 30 days"),
            ("i", "tokens/min counts: all · input+output · output · ..."),
            ("↑↓ PgUp/Dn", "scroll the sessions · Home/End"),
            ("+/-  h/l", "zoom the history · scroll back/fwd · L live"),
            ("a  j", "back · jobs view"),
            ("f  1-9", if st.show_fleet { "this host's view · open a host" } else { "every host's agents (fleet)" }),
        ]
    } else if st.show_jobs {
        vec![
            ("↑↓ PgUp/Dn", "scroll the jobs · Home/End"),
            ("j  a", "back · agents view"),
            ("f  1-9", if st.show_fleet { "this host's view · open a host" } else { "every host's jobs (fleet)" }),
        ]
    } else if st.show_fleet {
        vec![("1-9", "open a host"), ("a  j", "every host's agents · jobs"), ("f  Tab", "host view · next host"), ("↑↓ PgUp/Dn", "scroll the hosts")]
    } else {
        vec![
            ("1-8", "toggle boxes (cpu mem disk net pwr proc sens gpu)"),
            ("+/-  h/l", "zoom history · scroll back/fwd · L live"),
            ("Tab  f", "next host · fleet overview"),
            ("j  a  b", "jobs · agents · btop/classic view"),
            ("s  i  I", "net sync · cycle net NIC · disk I/O graph"),
            ("/  t  x", "proc filter · tree · collapse children"),
            ("Enter  K", if crate::sys::IS_WINDOWS { "proc detail+graph · end it (local only)" } else { "proc detail+graph · SIGTERM (local only)" }),
            ("X", if crate::sys::IS_WINDOWS { "proc menu: end · suspend · resume · priority" } else { "proc signal menu: KILL HUP STOP CONT… · renice" }),
            ("Space v u", "proc pause · reverse · lazy sort · % mem"),
            ("o  C  T", "proc scope mine · CPU% 1/all cores · TIME+"),
            ("c m d n e", "proc sort: cpu · mem · io · net · watts"),
        ]
    };
    k.extend(common);
    k
}

/// Draw the centered `?` Help, Live Options, Panels & Layout Presets modal
/// over `s`, registering tap/click hits for every option, panel and action so
/// phone/Rex users never need a keyboard.
pub(crate) fn draw_help_overlay(st: &State, s: &mut Screen, hits: &mut Hits) {
    hits.clear();
    if s.w < 24 || s.h < 10 {
        return;
    }
    let th = t();
    let mw = s.w.saturating_sub(if s.w < 56 { 2 } else { 4 }).min(110);
    // title, every option, divider, panels row (host view), actions row
    let host_view = !st.show_agents && !st.show_jobs && !st.show_fleet;
    let want_h = HELP_OPT_COUNT + 1 + 3 + 2 - usize::from(!host_view);
    let mh = s.h.saturating_sub(2).min(want_h);
    let r = Rect { x: (s.w - mw) / 2, y: (s.h - mh) / 2, w: mw, h: mh };
    let bg = bg_ink();
    let fill = Style { fg: th.main_fg, bg, bold: false, dim: false };
    panel(s, r, th.cpu_box, fill);
    tag(s, r, 2, 0, th.cpu_box, &[("?", hi_st()), (" help & options", title_st())], false);
    let cw = tag_r(s, r, r.w - 1, 0, th.cpu_box, &[("×", hi_st()), (" close", gtext())], false);
    if cw > 0 {
        hits.add(r.x + r.w - 1 - cw, r.y, cw, 1, Act::Key(b'?'));
    }
    let in_ = Reg { r }.sub(1, 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
    if in_.r.w < 10 || in_.r.h < 4 {
        return;
    }
    let bo = btheme::opts();
    let onoff = |b: bool| if b { "on" } else { "off" };
    let rate_lbl = btheme::rate_label(bo.update_ms, st.interval_s);
    let tok_lbl = btheme::rate_label_tok(bo.rate_skip);
    let opts: [(&str, &str); HELP_OPT_COUNT] = [
        ("Graph symbol", bo.graph_symbol.as_str()),
        ("16-color TTY", onoff(bo.low_color)),
        ("Temp scale", bo.temp_scale.as_str()),
        ("Base-10 sizes", onoff(bo.base_10_sizes)),
        ("Rounded boxes", onoff(bo.rounded)),
        ("Theme bg", onoff(bo.background)),
        ("CPU upper", bo.cpu_upper.as_str()),
        ("CPU lower", bo.cpu_lower.as_str()),
        ("CPU single", onoff(bo.single_graph)),
        ("Disk I/O mode", onoff(st.disk_io_mode)),
        ("Vim keys j/k", onoff(bo.vim_keys)),
        ("Sample rate", &rate_lbl),
        ("Theme", btheme::theme_name()),
        ("Proc CPU%", if bo.proc_per_core { "1 core" } else { "all cores" }),
        ("Follow btop", onoff(btheme::following())),
        ("Agent tok/min", &tok_lbl),
    ];
    // Reserve bottom 4 rows when room: divider, tappable Panels row, Presets/Actions row
    let show_panels_row = host_view && in_.r.h >= 15;
    let footer_rows = if show_panels_row { 3 } else { 2 };
    let body_h = in_.r.h.saturating_sub(footer_rows);
    let split = in_.r.w >= 64;
    if split {
        // the options need about 40 columns; the keys get the rest
        let rw = (in_.r.w / 2).min(44);
        let lw = in_.r.w - rw - 1;
        for y in 0..body_h {
            in_.put(s, lw, y, '│', div_st());
        }
        let keys = help_keys(st);
        let dx = (keys.iter().map(|(k, _)| ulen(k)).max().unwrap_or(9) + 1).min(lw / 3).max(1);
        in_.text(s, 0, 0, "Keys", title_st());
        for (idx, &(k, desc)) in keys.iter().enumerate() {
            let y = 1 + idx;
            if y >= body_h {
                break;
            }
            in_.text(s, 0, y, k, hi_st());
            if lw > dx {
                in_.text(s, dx, y, cut(desc, lw - dx), fill);
            }
        }
        let rg = in_.sub(lw + 2, 0, rw.saturating_sub(1), body_h);
        rg.text(s, 0, 0, "Options (auto-saved on change)", title_st());
        // a short window scrolls the list to keep the selected one shown
        let first = st.help_sel.saturating_sub(rg.r.h.saturating_sub(2));
        for (idx, &(name, val)) in opts.iter().enumerate().skip(first) {
            let y = 1 + idx - first;
            if y >= rg.r.h {
                break;
            }
            let sel = idx == st.help_sel;
            let nst = if sel { Style { fg: th.hi_fg, bg, bold: true, dim: false } } else { fill };
            let vst = if sel { Style { fg: th.title, bg, bold: true, dim: false } } else { Style { fg: th.graph_text, bg, bold: false, dim: false } };
            rg.text(s, 0, y, if sel { "▸ " } else { "  " }, nst);
            rg.text(s, 2, y, name, nst);
            rg.text_r(s, rg.r.w, y, val, vst);
            hits.add(rg.r.x, rg.r.y + y, rg.r.w, 1, Act::HelpOpt(idx));
        }
    } else {
        in_.text(s, 0, 0, "Options (tap; auto-saved)", title_st());
        let first = st.help_sel.saturating_sub(body_h.saturating_sub(2));
        for (idx, &(name, val)) in opts.iter().enumerate().skip(first) {
            let y = 1 + idx - first;
            if y >= body_h {
                break;
            }
            let sel = idx == st.help_sel;
            let nst = if sel { hi_st() } else { fill };
            in_.text(s, 0, y, if sel { "▸ " } else { "  " }, nst);
            in_.text(s, 2, y, name, nst);
            in_.text_r(s, in_.r.w, y, val, if sel { title_st() } else { gtext() });
            hits.add(in_.r.x, in_.r.y + y, in_.r.w, 1, Act::HelpOpt(idx));
        }
    }
    // Divider
    let py = body_h;
    if py < in_.r.h {
        for x in 0..in_.r.w {
            in_.put(s, x, py, '─', div_st());
        }
    }
    // Tappable panels row: "1cpu 2mem 3dsk 4net 5pwr 6prc 7sns 8gpu"
    if show_panels_row && py + 1 < in_.r.h {
        let pnames = ["cpu", "mem", "dsk", "net", "pwr", "prc", "sns", "gpu"];
        let bo = st.box_opts(st.has_power());
        let vis = bo.visible(kind_of(s.w, s.h));
        let av = bo.avail();
        let mut x = 0;
        for (i, nm) in pnames.iter().enumerate() {
            if i == BOX_GPU && !av[i] {
                continue;
            }
            let tag_s = sf!(8, "{}{nm}", i + 1);
            let tw = ulen(&tag_s);
            if x + tw > in_.r.w {
                break;
            }
            let st_on = if vis[i] { title_st() } else { inactive() };
            in_.text(s, x, py + 1, &sf!(4, "{}", i + 1), if vis[i] { hi_st() } else { inactive() });
            in_.text(s, x + 1, py + 1, nm, st_on);
            hits.add(in_.r.x + x, in_.r.y + py + 1, tw, 1, Act::HelpPanel(i));
            x += tw + 1;
        }
    }
    // Bottom presets & actions row (every item clickable)
    let fy = in_.r.h - 1;
    let mut x = 0;
    let items: [(&str, &str, Act); 7] = if in_.r.w >= 66 {
        [
            ("0", " def  ", Act::Key(b'0')),
            ("1", " cpu+proc  ", Act::Key(b'1')),
            ("2", " sys  ", Act::Key(b'2')),
            ("b", " view  ", Act::Key(b'b')),
            ("p", " priv  ", Act::Key(b'p')),
            ("S", " storage  ", Act::Key(b'S')),
            ("q", " quit", Act::Quit),
        ]
    } else {
        [
            ("0", "def ", Act::Key(b'0')),
            ("1", "c+p ", Act::Key(b'1')),
            ("2", "sys ", Act::Key(b'2')),
            ("", "view ", Act::Key(b'b')),
            ("", "priv ", Act::Key(b'p')),
            ("S", "disk ", Act::Key(b'S')),
            ("", "quit", Act::Quit),
        ]
    };
    for &(k, lbl, act) in &items {
        let tw = ulen(k) + ulen(lbl);
        if x + tw > in_.r.w {
            break;
        }
        let x0 = x;
        x += in_.text(s, x, fy, k, hi_st());
        x += in_.text(s, x, fy, lbl, fill);
        hits.add(in_.r.x + x0, in_.r.y + fy, (x - x0).saturating_sub(1).max(2), 1, act);
    }
}

// ---------------------------------------------------------------- mobile touch dock & full-screen menu

/// The theme's background, or the terminal's own with theme_background off.
pub(crate) fn bg_ink() -> Ink {
    if btheme::opts().background { t().main_bg } else { Ink::Default }
}

/// An opaque framed panel over whatever is below (overlays and tiles keep
/// their sides on bare narrow screens too).
pub(crate) fn panel(s: &mut Screen, r: Rect, border: Ink, fill: Style) {
    for y in r.y..r.y + r.h {
        s.repeat(r.x, y, ' ', r.w, fill);
    }
    let was_bare = bare();
    set_bare(false);
    frame(s, r, border);
    set_bare(was_bare);
}

/// Draw one framed big button tile (`r.h >= 3`) with optional highlighted
/// keyboard shortcut prefix, centered label/subtitle, and full-tile tap hit.
#[allow(clippy::too_many_arguments)]
fn touch_tile(s: &mut Screen, hits: &mut Hits, r: Rect, key: &str, label: &str, sub: Option<&str>, border: Ink, text_st: Style, act: Option<Act>) {
    if r.w < 4 || r.h < 3 {
        return;
    }
    let th = t();
    let bg = bg_ink();
    panel(s, r, border, Style { fg: th.main_fg, bg, bold: false, dim: false });
    let inner_w = r.w.saturating_sub(2);
    let tst = Style { bg, ..text_st };
    let kst = Style { bg, ..hi_st() };
    // the key, a gap and the label, centred on row cy
    let draw_line = |s: &mut Screen, cy: usize, label: &str| {
        if key.is_empty() {
            let l = cut(label, inner_w);
            s.text(r.x + 1 + inner_w.saturating_sub(ulen(l)) / 2, cy, l, tst, inner_w);
        } else {
            let kw = ulen(key);
            let gap = usize::from(!label.is_empty());
            let lw = ulen(label).min(inner_w.saturating_sub(kw + gap));
            let tot = kw + gap + lw;
            let x0 = r.x + 1 + inner_w.saturating_sub(tot) / 2;
            let k_cut = cut(key, inner_w);
            let used = s.text(x0, cy, k_cut, kst, inner_w);
            if lw > 0 {
                s.text(x0 + used + gap, cy, cut(label, lw), tst, inner_w.saturating_sub(used + gap));
            }
        }
    };
    if let Some(sub_s) = sub {
        if r.h >= 4 {
            let cy = r.y + (r.h - 2) / 2;
            draw_line(s, cy, label);
            let l2 = cut(sub_s, inner_w);
            s.text(r.x + 1 + inner_w.saturating_sub(ulen(l2)) / 2, cy + 1, l2, Style { fg: th.graph_text, bg, bold: false, dim: false }, inner_w);
        } else {
            draw_line(s, r.y + r.h / 2, &sf!(48, "{label}: {sub_s}"));
        }
    } else {
        draw_line(s, r.y + r.h / 2, label);
    }
    if let Some(a) = act {
        hits.add(r.x, r.y, r.w, r.h, a);
    }
}

/// 3-row thumb-friendly bottom dock for narrow phone screens (`w < BARE_BELOW`).
/// Left = `f FLEET` (or `j JOBS`), Center = `≡ MENU`, Right = `Tab NEXT` (or `a AGENTS`).
pub(crate) fn draw_touch_dock(st: &State, s: &mut Screen, y: usize, w: usize, hits: &mut Hits) {
    let h = s.h.saturating_sub(y);
    if h < 3 || w < 16 {
        return;
    }
    let th = t();
    let lw = (w * 28 / 100).max(7);
    let rw = (w * 28 / 100).max(7);
    let cw = w.saturating_sub(lw + rw);
    let lr = Rect { x: 0, y, w: lw, h: 3 };
    let cr = Rect { x: lw, y, w: cw, h: 3 };
    let rr = Rect { x: lw + cw, y, w: rw, h: 3 };
    if st.hosts.len() > 1 {
        touch_tile(s, hits, lr, "f", "FLEET", None, th.net_box, title_st(), Some(Act::Key(b'f')));
    } else {
        touch_tile(s, hits, lr, "j", "JOBS", None, th.net_box, title_st(), Some(Act::Key(b'j')));
    }
    let scroll_ind = match (st.vscroll > 0, st.vscroll < st.vmax) {
        (true, true) => " ▲▼",
        (true, false) => " ▲",
        (false, true) => " ▼",
        _ => "",
    };
    let menu_lbl = if !st.status.is_empty() {
        sf!(48, "≡ {}", cut(&st.status, cw.saturating_sub(4)))
    } else if st.mode != super::Mode::Live {
        sf!(48, "≡ MENU {}{scroll_ind}", st.mode.name())
    } else if !scroll_ind.is_empty() {
        sf!(48, "≡ MENU{scroll_ind}")
    } else {
        sf!(48, "≡  MENU")
    };
    touch_tile(s, hits, cr, "", &menu_lbl, None, th.cpu_box, hi_st(), Some(Act::TouchMenu));
    if st.hosts.len() > 1 {
        touch_tile(s, hits, rr, "Tab", "NEXT", None, th.net_box, title_st(), Some(Act::Key(b'\t')));
    } else {
        touch_tile(s, hits, rr, "a", "AGENTS", None, th.net_box, title_st(), Some(Act::Key(b'a')));
    }
}

/// 3-row bottom dock for sub-views (`jobs`, `agents`, `fleet`) on mobile.
pub(crate) fn draw_subview_dock(s: &mut Screen, back_key_lbl: &str, back_label: &str, back_key: u8, hits: &mut Hits) {
    if s.h < 6 || s.w < 16 {
        return;
    }
    let y = s.h - 3;
    let th = t();
    let lw = s.w / 2;
    let rw = s.w - lw;
    touch_tile(s, hits, Rect { x: 0, y, w: lw, h: 3 }, back_key_lbl, back_label, None, th.net_box, title_st(), Some(Act::Key(back_key)));
    touch_tile(s, hits, Rect { x: lw, y, w: rw, h: 3 }, "", "≡  MENU", None, th.cpu_box, hi_st(), Some(Act::TouchMenu));
}

/// Full-screen big-button touch menu panel opened by tapping `≡ MENU` on mobile.
/// Scrollable via swipe/drag/wheel, arrows, or the pinned ▲/▼ dock buttons so
/// every tile stays reachable even when an on-screen phone keyboard halves the
/// terminal height.
pub(crate) fn draw_touch_menu(st: &mut State, s: &mut Screen) {
    st.hits.clear();
    st.menu_vmax = 0;
    st.menu_page = 0;
    if s.w < 20 || s.h < 10 {
        return;
    }
    let th = t();
    let bg = bg_ink();
    let fill = super::term::Cell { ch: ' ', st: Style { fg: th.main_fg, bg, bold: false, dim: false } };
    s.back.fill(fill);
    let w = s.w;
    let h = s.h;
    // one line of text each: single height like every one-line tile
    let bot_h = 3;
    let body_y = 1usize;
    let bot_y = h.saturating_sub(bot_h);
    let body_h = bot_y.saturating_sub(body_y);
    if body_h < 3 {
        return;
    }

    // Virtual menu body height: keep 4-row tiles for all subtitle cards (menu scrolls cleanly)
    let row_h = 4usize;
    let sm_h = 3usize;
    // 4 section labels + 13 row_h tile rows (2 views + 11 settings) + 3 sm_h tile rows
    let total_h = 4 + 13 * row_h + 3 * sm_h;

    st.menu_vmax = total_h.saturating_sub(body_h);
    st.menu_page = body_h;
    st.menu_scroll = st.menu_scroll.min(st.menu_vmax);

    // Draw all menu tiles into off-screen `vscr` (zero clipping), then blit
    // the visible slice [menu_scroll .. menu_scroll + body_h] into `s`.
    let mut v = std::mem::take(&mut st.vscr);
    v.resize_grid(w, total_h);
    v.back.fill(fill);
    v.clipped = 0;

    let mut hits = std::mem::take(&mut st.hits);
    hits.dy = st.menu_scroll;
    hits.clip_h = body_h;

    let host = st.host_name().into_owned();
    let half = w / 2;
    let r_w = w - half;
    let mut y = 0usize;
    let sec = |v: &mut Screen, y: &mut usize, title: &str| {
        v.text(1, *y, cut(title, w.saturating_sub(2)), Style { fg: th.graph_text, bg, bold: true, dim: false }, w.saturating_sub(1));
        *y += 1;
    };

    // 1. Views & Host switching
    sec(&mut v, &mut y, "VIEWS & HOSTS");
    {
        let fl_sub = if st.show_fleet { Some("active") } else { Some("all hosts") };
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "f",
            "FLEET VIEW",
            fl_sub,
            if st.show_fleet { th.hi_fg } else { th.net_box },
            title_st(),
            Some(Act::MenuDo(b'f')),
        );
        let h_sub = sf!(24, "{}/{} {}", st.host_i + 1, st.hosts.len().max(1), cut(&host, 12));
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "Tab",
            "NEXT HOST",
            Some(&h_sub),
            th.net_box,
            title_st(),
            Some(Act::MenuDo(b'\t')),
        );
        y += row_h;
    }
    {
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "j",
            "JOBS",
            if st.show_jobs { Some("active") } else { Some("agent-coord") },
            if st.show_jobs { th.hi_fg } else { th.mem_box },
            title_st(),
            Some(Act::MenuDo(b'j')),
        );
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "a",
            "AGENTS",
            if st.show_agents { Some("active") } else { Some("tokens & cost") },
            if st.show_agents { th.hi_fg } else { th.mem_box },
            title_st(),
            Some(Act::MenuDo(b'a')),
        );
        y += row_h;
    }

    // 2. History Zoom & Scroll
    let hist_hdr =
        if st.offset > 0 { sf!(40, "HISTORY · {} -{}h", st.mode.name(), st.offset.div_euclid(3600)) } else { sf!(40, "HISTORY · {}", st.mode.name()) };
    sec(&mut v, &mut y, &hist_hdr);
    {
        let q = w / 4;
        let q4 = w - 3 * q;
        touch_tile(&mut v, &mut hits, Rect { x: 0, y, w: q, h: sm_h }, "+", "ZOOM", None, th.cpu_box, title_st(), Some(Act::Key(b'+')));
        touch_tile(&mut v, &mut hits, Rect { x: q, y, w: q, h: sm_h }, "-", "ZOOM", None, th.cpu_box, title_st(), Some(Act::Key(b'-')));
        touch_tile(&mut v, &mut hits, Rect { x: 2 * q, y, w: q, h: sm_h }, "h", "◀", None, th.cpu_box, title_st(), Some(Act::Key(b'h')));
        if st.mode != super::Mode::Live && st.offset == 0 {
            touch_tile(&mut v, &mut hits, Rect { x: 3 * q, y, w: q4, h: sm_h }, "L", "LIVE", None, th.hi_fg, title_st(), Some(Act::MenuDo(b'L')));
        } else {
            touch_tile(&mut v, &mut hits, Rect { x: 3 * q, y, w: q4, h: sm_h }, "l", "▶", None, th.cpu_box, title_st(), Some(Act::Key(b'l')));
        }
        y += sm_h;
    }

    // 3. All Settings (every option directly settable & auto-saved to config.toml)
    sec(&mut v, &mut y, "SETTINGS (auto-saved)");
    let bo = btheme::opts();
    let onoff = |b: bool| if b { "on" } else { "off" };
    {
        let rate_sub = btheme::rate_label(bo.update_ms, st.interval_s);
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "",
            "SAMPLE RATE",
            Some(&rate_sub),
            if bo.update_ms > 0 { th.hi_fg } else { th.cpu_box },
            title_st(),
            Some(Act::HelpOpt(11)),
        );
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "",
            "GRAPH STYLE",
            Some(bo.graph_symbol.as_str()),
            th.mem_box,
            title_st(),
            Some(Act::HelpOpt(0)),
        );
        y += row_h;
    }
    {
        let d_sub = if st.disk_io_mode { "I/O graphs" } else { "space bars" };
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "I",
            "DISKS MODE",
            Some(d_sub),
            if st.disk_io_mode { th.hi_fg } else { th.mem_box },
            title_st(),
            Some(Act::Key(b'I')),
        );
        let n_sub = st.net_iface.as_deref().unwrap_or("all NICs");
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "i",
            "NET IFACE",
            Some(n_sub),
            if st.net_iface.is_some() { th.hi_fg } else { th.net_box },
            title_st(),
            Some(Act::Key(b'i')),
        );
        y += row_h;
    }
    {
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "s",
            "NET SYNC",
            Some(onoff(st.net_sync)),
            if st.net_sync { th.hi_fg } else { th.net_box },
            title_st(),
            Some(Act::Key(b's')),
        );
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "",
            "TEMP UNIT",
            Some(bo.temp_scale.as_str()),
            th.net_box,
            title_st(),
            Some(Act::HelpOpt(2)),
        );
        y += row_h;
    }
    {
        let sz_sub = if bo.base_10_sizes { "base-10 (kB)" } else { "base-2 (KiB)" };
        touch_tile(&mut v, &mut hits, Rect { x: 0, y, w: half, h: row_h }, "", "SIZE UNITS", Some(sz_sub), th.net_box, title_st(), Some(Act::HelpOpt(3)));
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "",
            "CPU UPPER",
            Some(bo.cpu_upper.as_str()),
            th.cpu_box,
            title_st(),
            Some(Act::HelpOpt(6)),
        );
        y += row_h;
    }
    {
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "",
            "CPU LOWER",
            Some(bo.cpu_lower.as_str()),
            th.cpu_box,
            title_st(),
            Some(Act::HelpOpt(7)),
        );
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "",
            "CPU SINGLE",
            Some(onoff(bo.single_graph)),
            if bo.single_graph { th.hi_fg } else { th.cpu_box },
            title_st(),
            Some(Act::HelpOpt(8)),
        );
        y += row_h;
    }
    {
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "",
            "16-COLOR TTY",
            Some(onoff(bo.low_color)),
            if bo.low_color { th.hi_fg } else { th.div_line },
            title_st(),
            Some(Act::HelpOpt(1)),
        );
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "",
            "ROUNDED BOX",
            Some(onoff(bo.rounded)),
            th.div_line,
            title_st(),
            Some(Act::HelpOpt(4)),
        );
        y += row_h;
    }
    {
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "",
            "THEME",
            Some(btheme::theme_name()),
            th.hi_fg,
            title_st(),
            Some(Act::HelpOpt(12)),
        );
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "",
            "THEME BG",
            Some(onoff(bo.background)),
            th.div_line,
            title_st(),
            Some(Act::HelpOpt(5)),
        );
        y += row_h;
    }
    {
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "",
            "VIM KEYS j/k",
            Some(onoff(bo.vim_keys)),
            if bo.vim_keys { th.hi_fg } else { th.div_line },
            title_st(),
            Some(Act::HelpOpt(10)),
        );
        y += row_h;
    }
    {
        let pc_sub = if bo.proc_per_core { "of one core" } else { "of all cores" };
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "C",
            "PROC CPU%",
            Some(pc_sub),
            if bo.proc_per_core { th.proc_box } else { th.hi_fg },
            title_st(),
            Some(Act::HelpOpt(13)),
        );
        let sc_sub = if st.pv.scope_mine { "my processes" } else { "all users" };
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "o",
            "PROC SCOPE",
            Some(sc_sub),
            if st.pv.scope_mine { th.hi_fg } else { th.proc_box },
            title_st(),
            Some(Act::Key(b'o')),
        );
        y += row_h;
    }
    {
        let pv_sub = match super::privacy() {
            0 => "off",
            1 => "hide names",
            _ => "hide all",
        };
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "p",
            "PRIVACY",
            Some(pv_sub),
            if super::privacy() > 0 { th.hi_fg } else { th.div_line },
            title_st(),
            Some(Act::Key(b'p')),
        );
        let v_sub = if st.style == super::ViewStyle::Btop { "btop" } else { "classic" };
        touch_tile(&mut v, &mut hits, Rect { x: half, y, w: r_w, h: row_h }, "b", "VIEW STYLE", Some(v_sub), th.div_line, title_st(), Some(Act::MenuDo(b'b')));
        y += row_h;
    }
    {
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 0, y, w: half, h: row_h },
            "r",
            "RECONNECT",
            Some("refresh daemon"),
            th.div_line,
            title_st(),
            Some(Act::MenuDo(b'r')),
        );
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: half, y, w: r_w, h: row_h },
            "0",
            "RESET PANELS",
            Some("show defaults"),
            th.div_line,
            title_st(),
            Some(Act::Key(b'0')),
        );
        y += row_h;
    }

    // 4. Panels 1-8 (GPU on GPU hosts, else All)
    let bo = st.box_opts(st.has_power());
    sec(&mut v, &mut y, if bo.has_gpu { "PANELS (keys 1-8)" } else { "PANELS (keys 1-7)" });
    let vis = bo.visible(kind_of(w, h));
    let q = w / 4;
    let q4 = w - 3 * q;
    let row1 = [(0, "1", "CPU"), (1, "2", "MEM"), (2, "3", "DISK"), (3, "4", "NET")];
    for (col_i, (bi, k, nm)) in row1.into_iter().enumerate() {
        let tw = if col_i == 3 { q4 } else { q };
        let on = vis[bi];
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: col_i * q, y, w: tw, h: sm_h },
            k,
            nm,
            None,
            if on { th.cpu_box } else { th.div_line },
            if on { title_st() } else { inactive() },
            Some(Act::HelpPanel(bi)),
        );
    }
    y += sm_h;
    let row2 = [(4, "5", "PWR"), (5, "6", "PROC"), (6, "7", "SENS")];
    for (col_i, (bi, k, nm)) in row2.into_iter().enumerate() {
        let on = vis[bi];
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: col_i * q, y, w: q, h: sm_h },
            k,
            nm,
            None,
            if on { th.cpu_box } else { th.div_line },
            if on { title_st() } else { inactive() },
            Some(Act::HelpPanel(bi)),
        );
    }
    if bo.has_gpu {
        let on = vis[BOX_GPU];
        touch_tile(
            &mut v,
            &mut hits,
            Rect { x: 3 * q, y, w: q4, h: sm_h },
            "8",
            "GPU",
            None,
            if on { th.cpu_box } else { th.div_line },
            if on { title_st() } else { inactive() },
            Some(Act::HelpPanel(BOX_GPU)),
        );
    } else {
        touch_tile(&mut v, &mut hits, Rect { x: 3 * q, y, w: q4, h: sm_h }, "0", "ALL", None, th.div_line, title_st(), Some(Act::Key(b'0')));
    }

    // Shift body hits down by body_y and reset clip window for pinned dock
    for item in &mut hits.items {
        item.y += body_y;
    }
    hits.dy = 0;
    hits.clip_h = usize::MAX;
    s.clipped += v.clipped;

    // Blit visible body rows into s
    let copy_h = body_h.min(total_h.saturating_sub(st.menu_scroll));
    let src_off = st.menu_scroll * w;
    let dst_off = body_y * w;
    s.back[dst_off..dst_off + copy_h * w].copy_from_slice(&v.back[src_off..src_off + copy_h * w]);
    st.vscr = v;

    // Pinned Header (row 0)
    let hdr = sf!(64, " ≡ MENU · {} · {}", host, st.mode.name());
    s.text(0, 0, cut(&hdr, w), Style { fg: th.title, bg, bold: true, dim: false }, w);
    if st.menu_vmax > 0 {
        let ind = match (st.menu_scroll > 0, st.menu_scroll < st.menu_vmax) {
            (true, true) => "▲▼ ",
            (true, false) => "▲ ",
            (false, true) => "▼ ",
            _ => "",
        };
        if !ind.is_empty() && w > ulen(ind) + 8 {
            s.text(w - ulen(ind), 0, ind, Style { fg: th.hi_fg, bg, bold: true, dim: false }, ulen(ind));
        }
    }

    // Pinned Bottom bar: giant CLOSE MENU (2/3) + QUIT (1/3); body scrolls via swipe/wheel
    let close_w = (w * 2) / 3;
    touch_tile(s, &mut hits, Rect { x: 0, y: bot_y, w: close_w, h: bot_h }, "Esc", "CLOSE MENU", None, th.cpu_box, title_st(), Some(Act::TouchMenu));
    touch_tile(s, &mut hits, Rect { x: close_w, y: bot_y, w: w - close_w, h: bot_h }, "q", "QUIT", None, th.proc_box, warn_st(), Some(Act::Quit));
    st.hits = hits;
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
pub(crate) mod tests {
    use super::super::{Dir, Mode, ViewStyle, jobsview};
    use super::*;
    use crate::config::{Config, Host};
    use crate::proto::{Conn, Stream};
    use crate::sys::LocalStream;

    #[test]
    fn plan_boxes_tile_the_screen_at_every_size() {
        for (w, h) in [(200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (40, 24)] {
            for (hg, hp) in [(true, true), (false, true), (false, false)] {
                let p = plan(w, h, hg, hp);
                let mut cover = vec![0u8; 200 * 60];
                for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power] {
                    if r.h == 0 {
                        continue;
                    }
                    assert!(r.w >= 4 && r.h >= 3);
                    assert!(r.x + r.w <= w && r.y + r.h <= p.footer_y);
                    for y in r.y..r.y + r.h {
                        for x in r.x..r.x + r.w {
                            cover[y * 200 + x] += 1;
                        }
                    }
                }
                for y in 0..p.footer_y {
                    for x in 0..w {
                        assert_eq!(cover[y * 200 + x], 1, "{w}x{h} at {x},{y}");
                    }
                }
                if w >= 100 {
                    assert!(p.disks.h > 0 && (p.gpu.h > 0) == hg && (p.power.h > 0) == hp);
                }
            }
            // with the process and sensors boxes, including independent panel toggles
            let opts = [
                Opts { has_power: true, procs: true, sensors: true, ..Opts::default() },
                Opts { procs: true, ..Opts::default() },
                Opts { has_power: true, sensors: true, ..Opts::default() },
                // hide procs only (sensors stays on)
                Opts { has_power: true, procs: true, sensors: true, show: [None, None, None, None, None, Some(false), Some(true), None], ..Opts::default() },
                // hide cpu + disks + net (only mem, power, procs, sensors)
                Opts {
                    has_power: true,
                    procs: true,
                    sensors: true,
                    show: [Some(false), Some(true), Some(false), Some(false), Some(true), Some(true), Some(true), None],
                    ..Opts::default()
                },
                // single fullscreen procs
                Opts {
                    has_power: true,
                    procs: true,
                    sensors: true,
                    show: [Some(false), Some(false), Some(false), Some(false), Some(false), Some(true), Some(false), None],
                    ..Opts::default()
                },
                // single fullscreen cpu
                Opts {
                    has_power: true,
                    procs: true,
                    sensors: true,
                    show: [Some(true), Some(false), Some(false), Some(false), Some(false), Some(false), Some(false), None],
                    ..Opts::default()
                },
            ];
            for o in opts {
                let p = plan_with(w, h, o);
                let mut cover = vec![0u8; 200 * 60];
                for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors] {
                    if r.h == 0 || r.w == 0 {
                        continue;
                    }
                    assert!(r.w >= 4 && r.h >= 3, "{w}x{h} {o:?}");
                    assert!(r.x + r.w <= w && r.y + r.h <= p.footer_y);
                    for y in r.y..r.y + r.h {
                        for x in r.x..r.x + r.w {
                            cover[y * 200 + x] += 1;
                        }
                    }
                }
                for y in 0..p.footer_y {
                    for x in 0..w {
                        assert_eq!(cover[y * 200 + x], 1, "{w}x{h} {o:?} at {x},{y}");
                    }
                }
            }
            // default visibility: wide shows procs/sensors, medium hides them until toggled
            let def_o = Opts { has_power: true, procs: true, sensors: true, ..Opts::default() };
            let dp = plan_with(w, h, def_o);
            match dp.kind {
                Kind::Wide => assert!(dp.procs.h > 0 && dp.sensors.h > 0),
                Kind::Medium => assert!(dp.procs.h == 0 && dp.sensors.h == 0),
                _ => {}
            }
        }
        // narrow 60x40 has room for the process box after the others
        assert!(plan_with(60, 40, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() }).procs.h >= 6);
        // a strip 200 wide takes both
        let sp = plan_with(200, 14, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() });
        assert!(sp.procs.h > 0 && sp.sensors.h > 0);
        assert_eq!(plan(200, 55, true, true).kind, Kind::Wide);
        assert_eq!(plan(160, 50, true, true).kind, Kind::Wide);
        assert_eq!(plan(120, 40, true, true).kind, Kind::Medium);
        assert_eq!(plan(80, 30, true, true).kind, Kind::Narrow);
        let n = plan(60, 40, true, true);
        assert!(n.gpu.h > 0 && n.power.h > 0 && n.disks.h > 0);
    }

    #[test]
    fn formatting() {
        assert_eq!(&*rate_str(1.21 * 1048576.0), "1.21 MiB/s");
        assert_eq!(&*rate_str(512.0), "512 B/s");
        assert_eq!(&*mbps(1.25e6), "10.0 Mbps");
        assert_eq!(&*uptime_str(7 * 86400 + 15 * 3600 + 28 * 60 + 5), "up 7d 15:28");
        assert_eq!(&*uptime_str(300), "up 00:05");
        assert_eq!(&*rate_str(nice_rate(9.54 * 1048576.0)), "10.0 MiB/s");
        assert_eq!(&*rate_str(nice_rate(0.0)), "1.00 KiB/s");
        assert_eq!(&*rate_str(nice_rate(300.0 * 1024.0)), "500 KiB/s");
        assert_eq!(&*rate_str(nice_rate(650.0 * 1024.0)), "1.00 MiB/s");
    }

    #[test]
    fn zoom_source_resamples_the_whole_window() {
        let z = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let src = BSrc::Zoom(&z);
        assert_eq!(src.at(4, 0), Some(2.0));
        assert_eq!(src.at(4, 3), Some(8.0));
        assert_eq!(src.at(16, 0), Some(1.0));
        assert_eq!(src.at(16, 15), Some(8.0));
    }

    pub(crate) fn fake_state(cfg: &Config, mac: bool) -> State<'_> {
        let mut st = State::new(cfg);
        st.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), token: String::new() });
        let ncores = if mac { 10 } else { 12 };
        let fixed = [
            "cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired",
            "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w",
            "d.sda.u", "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx", "n.eno1.rxtot",
            "n.eno1.txtot",
        ];
        let mut names: Vec<String> = fixed.iter().map(|s| s.to_string()).collect();
        names.extend((0..ncores).map(|i| format!("c.{i}")));
        st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
        for (i, v) in st.dir.vals.iter_mut().enumerate() {
            *v = (10 + (i * 37) % 90) as i64;
        }
        st.tracks.sync(&st.dir.names);
        st.info.set(if mac {
            b"host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
        } else {
            b"host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n"
        });
        for i in 0..700usize {
            st.h_cpu.push(Some((i % 100) as f64));
            st.h_rx.push(Some(((i * 7919) % 5_000_000) as f64));
            st.h_tx.push(Some(((i * 104729) % 800_000) as f64));
            let dir = &st.dir;
            st.tracks.push(&|n| dir.get(n));
        }
        st.style = ViewStyle::Btop;
        st.have_data = true;
        st
    }

    /// A host that offers processes and sensors, with answers in hand.
    pub(crate) fn fake_panels(st: &mut State) {
        let cur = st.info.as_str().to_string();
        st.info.set(format!("{cur}procs=cpu,mem,disk,energy\nsensors=1\n").as_bytes());
        let mut pb = String::from("sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n");
        for i in 0..60usize {
            pb.push_str(&format!(
                "{}\tsecretuser\t{}.5\t{}\t{}\t{}\t-\t-\t{}.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n",
                1000 + i,
                99 - i,
                (60 - i) * 1048576,
                i * 4096,
                i * 512,
                i % 7
            ));
        }
        st.pv.on_procs(pb.as_bytes());
        let sens = "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n\
                    board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n\
                    battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n";
        st.pv.on_sensors(sens.as_bytes());
    }

    /// fake_state plus the metrics of issue #17: memory pressure (macOS) or
    /// PSI and ZFS ARC (Linux), Wi-Fi PHY on the shown interface, battery
    /// with time left.
    fn fake_state_extras(cfg: &Config, mac: bool) -> State<'_> {
        let mut st = fake_state(cfg, mac);
        let mut names: Vec<String> = st.dir.names.clone();
        let extra: &[(&str, i64)] = if mac {
            &[("mem.press.pct", 64), ("mem.press", 2), ("wifi.rssi", -58), ("wifi.noise", -92), ("wifi.rate", 866), ("batt", 80), ("ac", 0), ("batt.min", 188)]
        } else {
            &[("psi.mem", 3), ("arc.size", 8000), ("arc.hit", 97), ("wifi.rssi", -72), ("wifi.noise", -95), ("batt", 60), ("ac", 1), ("batt.min", 70)]
        };
        names.extend(extra.iter().map(|(n, _)| n.to_string()));
        let old: Vec<i64> = st.dir.vals.clone();
        st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
        st.dir.vals[..old.len()].copy_from_slice(&old);
        for (k, (_, v)) in extra.iter().enumerate() {
            st.dir.vals[old.len() + k] = *v;
        }
        let info = st.info.as_str().replace("if.eno1=ether", "if.eno1=wifi");
        st.info.set(info.as_bytes());
        st.tracks.sync(&st.dir.names);
        for _ in 0..700 {
            let dir = &st.dir;
            st.tracks.push(&|n| dir.get(n));
        }
        st
    }

    #[test]
    fn issue17_metrics_render_inside_boxes() {
        let cfg = Config::default();
        for mac in [false, true] {
            let mut st = fake_state_extras(&cfg, mac);
            let mut s = Screen::default();
            for (w, h) in [(200, 55), (160, 50), (120, 40), (80, 30), (60, 40), (100, 24), (40, 60), (30, 12), (200, 10)] {
                s.resize(w, h);
                st.vscroll = 0;
                s.clear();
                s.clipped = 0;
                st.draw(&mut s);
                assert_eq!(s.clipped, 0, "clipped writes at {w}x{h} mac={mac}");
            }
            s.resize(160, 50);
            s.clear();
            st.draw(&mut s);
            if mac {
                assert!(screen_has(&s, "BAT▼ 80% 3:08"), "battery time left in the cpu box");
                assert!(screen_has(&s, "-58dBm snr 34 · 866Mb/s"), "Wi-Fi PHY in the net box");
                assert!(screen_has(&s, "pressure"), "memory pressure timeline");
            } else {
                assert!(screen_has(&s, "BAT▲ 60% 1:10"), "battery time to full in the cpu box");
                assert!(screen_has(&s, "-72dBm snr 23"), "Wi-Fi PHY in the net box");
                assert!(screen_has(&s, "mem stall"), "PSI memory stall timeline");
                assert!(screen_has(&s, "97%hit"), "ZFS ARC in the mem legend");
            }
        }
    }

    #[test]
    fn arc_shift_moves_arc_from_app_to_cache() {
        let (app, cache, arc) = ([10.0f32, 3.0], [5.0f32, 5.0], [4.0f32, 8.0]);
        let a = ArcShift { base: BSrc::Zoom(&app), app: BSrc::Zoom(&app), arc: BSrc::Zoom(&arc), add: false };
        let c = ArcShift { base: BSrc::Zoom(&cache), app: BSrc::Zoom(&app), arc: BSrc::Zoom(&arc), add: true };
        assert_eq!((a.at(2, 0), c.at(2, 0)), (Some(6.0), Some(9.0)));
        // never more than app itself moves
        assert_eq!((a.at(2, 1), c.at(2, 1)), (Some(0.0), Some(8.0)));
        let none = ArcShift { base: BSrc::Zoom(&app), app: BSrc::Zoom(&app), arc: BSrc::None, add: false };
        assert_eq!(none.at(2, 0), Some(10.0));
    }

    #[test]
    fn btop_layout_writes_stay_inside_their_boxes_at_every_size() {
        let cfg = Config::default();
        let sizes = [
            (200, 55),
            (160, 50),
            (120, 40),
            (80, 30),
            (40, 60),
            (60, 40),
            (100, 24),
            (150, 24),
            // strip (bottom pane), sidebar, ticker and in-between sizes
            (200, 10),
            (160, 12),
            (120, 16),
            (100, 8),
            (60, 20),
            (48, 6),
            (24, 50),
            (34, 40),
            (16, 30),
            (30, 12),
            (120, 4),
            (80, 3),
            (20, 2),
        ];
        for mac in [false, true] {
            // 0: no panels (the info has not offered them); 1: panels as default; 2: procs hidden, sensors shown;
            // 3: panels and the GPU box on
            for pmode in 0..4 {
                let mut st = fake_state(&cfg, mac);
                if pmode > 0 {
                    fake_panels(&mut st);
                }
                if pmode == 2 {
                    st.panel_show[BOX_PROCS] = Some(false);
                    st.panel_show[BOX_SENSORS] = Some(true);
                }
                if pmode == 3 {
                    st.panel_show[BOX_GPU] = Some(true);
                }
                let mut s = Screen::default();
                for (w, h) in sizes {
                    s.resize(w, h);
                    // a page taller than the window is checked at every position
                    st.vscroll = 0;
                    let mut seen_procs = false;
                    let mut seen_sensors = false;
                    loop {
                        s.clear();
                        s.clipped = 0;
                        st.draw(&mut s);
                        assert_eq!(s.clipped, 0, "clipped writes at {w}x{h} mac={mac} panels={pmode} scroll={}", st.vscroll);
                        // the CPU box has its rounded corner and the last row is used
                        // (footer, or a box bottom in short panes); the ticker is unboxed
                        let want = if w < BARE_BELOW && h >= 6 && plan(w, h, false, true).kind == Kind::Narrow { '─' } else { '╭' };
                        if h >= 6 && st.vscroll == 0 {
                            assert_eq!(s.back[0].ch, want, "{w}x{h}");
                        }
                        if h >= 6 && w >= BARE_BELOW {
                            assert_ne!(s.back[(h - 1) * w].ch, ' ', "{w}x{h}");
                        }
                        seen_procs |= screen_has(&s, "sshd-session");
                        seen_sensors |= screen_has(&s, "cpu");
                        if st.vscroll >= st.vmax {
                            break;
                        }
                        st.vscroll = (st.vscroll + 3).min(st.vmax);
                    }
                    // the boxes show their rows wherever the layout gave them room
                    let p = plan_with(w, h, st.box_opts(true));
                    if p.procs.h >= 4 && p.procs.w >= 30 {
                        assert!(seen_procs, "no process rows at {w}x{h} mac={mac} panels={pmode}");
                    }
                    if p.sensors.h >= 3 && p.sensors.w >= 24 {
                        assert!(seen_sensors, "no sensors at {w}x{h} mac={mac} panels={pmode}");
                    }
                }
            }
        }
    }

    #[test]
    fn process_box_sort_keys_scrolling_only_offered_keys_shown() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        let mut s = Screen::default();
        s.resize(200, 55);
        s.clear();
        st.draw(&mut s);
        assert!(st.pv.want_procs && st.pv.want_sensors);
        assert!(screen_has(&s, "┐cpu▼┌"), "the active key, its letter lit");
        assert!(screen_has(&s, "┐energy┌"));
        assert!(!screen_has(&s, "┐net┌")); // not offered by this host
        assert!(screen_has(&s, "W est"));
        assert!(screen_has(&s, "37 other users"));
        assert!(screen_has(&s, "↑↓ 1-"));
        // keys: m sorts by memory, n (not offered) does nothing, ↓ scrolls
        assert!(st.pv.on_key(b'm', &st.info));
        assert!(!st.pv.on_key(b'n', &st.info));
        assert_eq!(st.pv.key, crate::procs::Key::Mem);
        st.pv.scroll_by(5);
        assert_eq!(st.pv.scroll, 5);
        st.pv.scroll_by(-100);
        assert_eq!(st.pv.scroll, 0);
        st.pv.scroll_by(10_000); // clamped to the last page
        assert!(st.pv.scroll + st.pv.visible <= 412);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
    }

    #[test]
    fn classic_and_fleet_views_do_not_ask_for_processes_or_sensors() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, true);
        fake_panels(&mut st);
        st.style = ViewStyle::Classic;
        let mut s = Screen::default();
        s.resize(200, 55);
        st.pv.want_procs = false;
        st.pv.want_sensors = false;
        s.clear();
        st.draw(&mut s);
        assert!(!st.pv.want_procs && !st.pv.want_sensors);
    }

    /// Switching to a host with nothing cached: frames are held back until
    /// its screen is complete (or SETTLE_NS passes), and a placeholder keeps
    /// the boxes the screen had instead of the bare four.
    #[test]
    fn a_first_switch_holds_frames_and_keeps_the_box_layout() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        st.hosts.push(Host { name: "other".into(), addr: "/nonexistent2".into(), token: String::new() });
        let mut s = Screen::default();
        s.resize(200, 55);
        st.draw(&mut s);
        let titles = |s: &Screen| -> Vec<&str> {
            let text: String = s.back.iter().map(|c| c.ch).collect();
            ["cpu", "mem", "disks", "net", "gpu", "power", "proc", "sensors"].into_iter().filter(|t| text.contains(&format!("{t}┌"))).collect()
        };
        let shown = titles(&s);
        assert!(shown.len() >= 6, "{shown:?}");
        let before = st.box_opts(st.has_power());
        assert!(before.has_gpu && before.procs && before.sensors);
        st.host_i = 1;
        assert!(st.switch_state().is_none(), "nothing cached");
        st.connecting = true;
        assert!(st.settling(), "no data yet: held back");
        // the placeholder: same boxes as before the switch
        let o = st.loading_layout();
        assert_eq!((o.has_gpu, o.has_power, o.procs, o.sensors), (before.has_gpu, before.has_power, before.procs, before.sensors));
        s.clear();
        st.draw(&mut s);
        assert_eq!(titles(&s), shown, "the same boxes");
        let text: String = s.back.iter().map(|c| c.ch).collect();
        assert!(text.contains("connecting"));
        // data without the process rows the screen shows: still held
        st.connecting = false;
        st.have_data = true;
        st.pv.want_procs = true;
        st.pv.have_procs = false;
        st.conn = Some(crate::proto::Conn::new(crate::proto::Stream::Local(crate::sys::LocalStream::pair().unwrap().0)));
        assert!(st.settling());
        st.pv.have_procs = true;
        st.pv.want_sensors = false;
        assert!(!st.settling(), "complete: shown at once");
        // the wait ends after SETTLE_NS even when incomplete
        st.settle_until_ns = 1;
        st.pv.have_procs = false;
        assert!(!st.settling());
        st.conn = None;
    }

    #[test]
    fn leaving_the_btop_view_stops_the_process_and_sensor_requests() {
        // regression: want_procs was reset only when the btop view drew,
        // so after `b` (classic) or `j` (jobs) the TUI kept asking every
        // interval; here a loading screen kept the last frame's flags
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        let mut s = Screen::default();
        s.resize(200, 55);
        st.draw(&mut s);
        assert!(st.pv.want_procs && st.pv.want_sensors);
        st.style = ViewStyle::Classic;
        st.draw(&mut s);
        assert!(!st.pv.want_procs && !st.pv.want_sensors);
        // the sort keys do nothing in the classic view
        let key = st.pv.key;
        st.on_keys(b"m");
        assert_eq!(st.pv.key, key);
        st.style = ViewStyle::Btop;
        st.draw(&mut s);
        assert!(st.pv.want_procs);
        st.show_jobs = true;
        st.draw(&mut s);
        assert!(!st.pv.want_procs && !st.pv.want_sensors);
        st.show_jobs = false;
        // `6` hides procs independently while `7` sensors stays on
        assert!(st.on_keys(b"6"));
        st.draw(&mut s);
        assert!(!st.pv.want_procs && st.pv.want_sensors);
        assert!(st.on_keys(b"7"));
        st.draw(&mut s);
        assert!(!st.pv.want_procs && !st.pv.want_sensors);
        assert!(st.on_keys(b"6"));
        st.draw(&mut s);
        assert!(st.pv.want_procs && !st.pv.want_sensors);
        assert!(st.on_keys(b"7"));
        st.draw(&mut s);
        assert!(st.pv.want_procs && st.pv.want_sensors);
        // too small to draw anything
        s.resize(10, 1);
        st.draw(&mut s);
        assert!(!st.pv.want_procs && !st.pv.want_sensors);
    }

    #[test]
    fn number_keys_toggle_btop_panels_and_do_not_switch_hosts() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        st.hosts.push(Host { name: "second".into(), addr: "/nonexistent2".into(), token: String::new() });
        fake_panels(&mut st);
        let mut s = Screen::default();
        s.resize(200, 55);
        st.draw(&mut s);
        assert!(screen_has(&s, "¹cpu"));
        assert!(screen_has(&s, "²mem"));
        assert!(screen_has(&s, "³disks"));
        assert!(screen_has(&s, "⁴net"));
        assert!(screen_has(&s, "⁵power"));
        assert!(screen_has(&s, "⁶proc"));
        assert!(screen_has(&s, "⁷sensors"));
        // pressing 2 in host view toggles mem, does NOT switch to host 2
        assert_eq!(st.host_i, 0);
        assert!(st.on_keys(b"2"));
        assert_eq!(st.host_i, 0);
        assert_eq!(st.panel_show[BOX_MEM], Some(false));
        s.clear();
        st.draw(&mut s);
        assert!(!screen_has(&s, "²mem") && screen_has(&s, "¹cpu"));
        // pressing 6 hides procs without hiding sensors
        assert!(st.on_keys(b"6"));
        s.clear();
        st.draw(&mut s);
        assert!(!screen_has(&s, "⁶proc") && screen_has(&s, "⁷sensors"));
        // hiding every remaining box except one keeps the last box visible
        for k in *b"1345" {
            assert!(st.on_keys(&[k]));
        }
        assert!(!st.on_keys(b"7")); // cannot hide the last remaining panel (sensors)
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(screen_has(&s, "⁷sensors"));
        // tab switches hosts; fleet view `f` + `2` opens host 2
        st.on_keys(b"\t");
        assert_eq!(st.host_i, 1);
        st.show_fleet = true;
        assert!(st.on_keys(b"1"));
        assert!(!st.show_fleet);
        assert_eq!(st.host_i, 0);
    }

    /// gpu-box plus a utilization-only GPU (a Raspberry Pi's V3D).
    fn fake_two_gpus(st: &mut State) {
        let mut names = st.dir.names.clone();
        names.extend(["g0.sm", "g0.mclk", "g0.fan", "g0.enc", "g0.dec", "g0.pl", "g0.ps", "v0.u"].map(String::from));
        st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
        for (i, v) in st.dir.vals.iter_mut().enumerate() {
            *v = (10 + (i * 37) % 90) as i64;
        }
        if let Some(i) = st.dir.names.iter().position(|n| n == "g0.memt") {
            st.dir.vals[i] = 24576;
        }
        if let Some(i) = st.dir.names.iter().position(|n| n == "g0.pl") {
            st.dir.vals[i] = 350;
        }
        st.tracks.sync(&st.dir.names);
        let cur = st.info.as_str().to_string();
        st.info.set(format!("{cur}gpu.v0=V3D\n").as_bytes());
        for i in 0..200usize {
            for (g, h) in st.h_gpu.iter_mut().enumerate().take(2) {
                h.push(Some(((i * (g + 3)) % 100) as f64));
            }
            let dir = &st.dir;
            st.tracks.push(&|n| dir.get(n));
        }
    }

    #[test]
    fn gpu_box_is_off_by_default_and_key_8_shows_it() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        fake_two_gpus(&mut st);
        let mut s = Screen::default();
        s.resize(200, 55);
        st.draw(&mut s);
        assert!(!screen_has(&s, "⁸gpu"));
        assert!(screen_has(&s, "gpu-totals"), "the CPU box mirrors the GPUs while the GPU box is off");
        assert!(st.on_keys(b"8"));
        assert_eq!(st.panel_show[BOX_GPU], Some(true));
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(screen_has(&s, "⁸gpu"));
        let p = plan_with(200, 55, st.box_opts(true));
        assert!(p.gpu.h > 0 && p.gpu.w > 0);
        // both GPUs have a section: the NVIDIA one with memory and details,
        // the V3D with its name and graph only
        let text: String =
            (p.gpu.y..p.gpu.y + p.gpu.h).map(|y| (p.gpu.x..p.gpu.x + p.gpu.w).map(|x| s.back[y * 200 + x].ch).collect::<String>() + "\n").collect();
        assert!(text.contains("RTX 3090"), "{text}");
        assert!(text.contains("V3D"), "{text}");
        assert!(text.contains("VRAM"), "{text}");
        assert!(text.contains("core ") && text.contains("fan "), "{text}");
        // details that do not fit the width are dropped from the right
        let rows = gpu_rows(&st);
        let parts: Vec<String> = gpu_info_parts(&st, &rows[0]).iter().map(|(p, _)| p.to_string()).collect();
        for want in ["enc ", "dec ", "of 350W", "P"] {
            assert!(parts.iter().any(|p| p.starts_with(want) || p.contains(want)), "{want} in {parts:?}");
        }
        assert!(gpu_info_parts(&st, &rows[1]).is_empty(), "V3D has utilization only");
        // the GPU rows left the CPU box
        assert!(!screen_has(&s, "gpu-totals"));
        // and 8 again hides it
        assert!(st.on_keys(b"8"));
        s.clear();
        st.draw(&mut s);
        assert!(!screen_has(&s, "⁸gpu"));
    }

    #[test]
    fn gpu_box_stays_inside_at_every_size_and_is_not_offered_without_a_gpu() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_two_gpus(&mut st);
        st.panel_show[BOX_GPU] = Some(true);
        let mut s = Screen::default();
        for (w, h) in [(200, 55), (160, 30), (120, 40), (100, 24), (80, 30), (60, 40), (40, 60), (200, 10), (150, 14), (30, 12), (24, 50)] {
            s.resize(w, h);
            st.vscroll = 0;
            loop {
                s.clear();
                s.clipped = 0;
                st.draw(&mut s);
                assert_eq!(s.clipped, 0, "clipped writes at {w}x{h} scroll={}", st.vscroll);
                if st.vscroll >= st.vmax {
                    break;
                }
                st.vscroll = (st.vscroll + 3).min(st.vmax);
            }
        }
        // the strip layout gives the GPU its own column
        let p = plan_with(200, 10, st.box_opts(false));
        assert!(p.gpu.h > 0 && p.gpu.w >= 26);
        // a host without GPUs: no box 8, the key does nothing
        let mut st = fake_state(&cfg, false);
        st.info.set(b"host=pi\nos=linux\ncores=4\n");
        s.resize(200, 55);
        assert!(!st.box_opts(true).avail()[BOX_GPU]);
        assert!(!st.on_keys(b"8"));
    }

    #[test]
    fn process_box_below_35_columns_the_header_lines_up_with_the_rows() {
        // regression: without the pid column the header
        // drew its titles from x = 0 and then wrote "Program" over them
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        fake_panels(&mut st);
        let mut s = Screen::default();
        for w in [22, 28, 30, 34, 36, 40, 60] {
            s.resize(w, 12);
            s.clear();
            super::super::panels::proc_box(&mut st, &mut s, Rect { x: 0, y: 0, w, h: 12 });
            let row = |y: usize| -> String { s.back[y * s.w..(y + 1) * s.w].iter().map(|c| if c.ch.is_ascii() { c.ch } else { '?' }).collect() };
            let (head, first) = (row(1), row(2));
            // fake_panels' first row: cpu 99.5, name sshd-session
            assert_eq!(head.find("Cpu%"), first.find("99.5"), "width {w}: {head:?} / {first:?}");
            assert!(head.find("Cpu%").is_some());
            assert_eq!(head.find("Program"), first.find("sshd-session"), "width {w}: {head:?} / {first:?}");
            assert!(head.find("Program").is_some());
        }
    }

    #[test]
    fn btop_boxes_do_not_move_when_values_change() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        let mut s = Screen::default();
        s.resize(160, 50);
        let mut first = vec![false; 160 * 50];
        for fr in 0..12 {
            for (i, v) in st.dir.vals.iter_mut().enumerate() {
                *v = if (i + fr) % 5 == 0 { crate::series::MISSING } else { (5 + (i * 13 + fr * 29) % 95) as i64 };
            }
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0);
            for (i, c) in s.back.iter().enumerate() {
                let corner = c.ch == '╭' || c.ch == '╯';
                if fr == 0 {
                    first[i] = corner;
                } else {
                    assert_eq!(first[i], corner);
                }
            }
        }
    }

    #[test]
    fn stacked_braille_graph_colours_cells_by_the_segment_with_most_dots() {
        let mut s = Screen::default();
        s.resize(4, 2);
        s.clear();
        let a = [10.0f32; 8];
        let b = [40.0f32; 8];
        let c = [50.0f32; 8];
        let inks = [Ink::rgb(1, 0, 0), Ink::rgb(2, 0, 0), Ink::rgb(3, 0, 0)];
        let g = Reg { r: Rect { x: 0, y: 0, w: 4, h: 2 } };
        stacked_graph(&mut s, g, &[&BSrc::Zoom(&a), &BSrc::Zoom(&b), &BSrc::Zoom(&c)], &inks, 100.0);
        assert_eq!(s.clipped, 0);
        assert_eq!(s.back[4].st.fg, inks[1]);
        assert_eq!(s.back[0].st.fg, inks[2]);
        assert_eq!(s.back[0].ch, graph::cell(4, 4, graph::Dir::Up));

        let saved = btheme::opts();
        btheme::set_opts(btheme::Opts { graph_symbol: graph::Symbol::Block, ..saved });
        s.clear();
        stacked_graph(&mut s, g, &[&BSrc::Zoom(&a), &BSrc::Zoom(&b), &BSrc::Zoom(&c)], &inks, 100.0);
        assert_eq!(s.back[0].ch, '█');
        assert_eq!(s.back[0].st.fg, inks[2]);
        assert_eq!(s.back[4].st.fg, inks[1]);

        btheme::set_opts(btheme::Opts { graph_symbol: graph::Symbol::Tty, ..saved });
        s.clear();
        stacked_graph(&mut s, g, &[&BSrc::Zoom(&a), &BSrc::Zoom(&b), &BSrc::Zoom(&c)], &inks, 100.0);
        assert_eq!(s.back[0].ch, '#');
        assert!(s.back.iter().all(|c| c.ch.is_ascii()));
        btheme::set_opts(saved);
    }

    pub(crate) fn screen_has(s: &Screen, needle: &str) -> bool {
        (0..s.h).any(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().contains(needle))
    }

    fn dummy_conn() -> Conn {
        let (a, _b) = LocalStream::pair().unwrap();
        Conn::new(Stream::Local(a))
    }

    #[test]
    fn before_data_arrives_every_view_says_loading() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        let mut s = Screen::default();
        s.resize(120, 40);
        st.have_data = false;
        for sty in [ViewStyle::Btop, ViewStyle::Classic] {
            for jobs in [false, true] {
                for conning in [true, false] {
                    st.style = sty;
                    st.show_jobs = jobs;
                    st.connecting = conning;
                    // waiting for the first frame on an open connection
                    st.conn = if conning { None } else { Some(dummy_conn()) };
                    st.jobs = jobsview::View::default();
                    st.connect_ns = sys::mono_ns();
                    s.clear();
                    s.clipped = 0;
                    st.draw(&mut s);
                    assert_eq!(s.clipped, 0);
                    assert!(screen_has(&s, if conning { "connecting to local" } else { "loading…" }), "{sty:?} jobs={jobs} conning={conning}");
                    assert!(!screen_has(&s, "no agent-coord jobs running"));
                    assert!(!screen_has(&s, "n/a"));
                    st.conn = None;
                }
            }
        }
        // after 10 s without data it says so
        st.conn = Some(dummy_conn());
        st.connecting = false;
        st.show_jobs = false;
        st.connect_ns = sys::mono_ns().saturating_sub(11_000_000_000);
        s.clear();
        st.draw(&mut s);
        assert!(screen_has(&s, "still waiting for data from local"));
    }

    /// Back on a cached host, its process list and sensors show at once
    /// instead of "loading" until the next answers; another host never
    /// shows them.
    #[test]
    fn host_switch_keeps_each_hosts_processes_and_sensors() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        st.hosts.push(Host { name: "nas".into(), addr: "/nonexistent".into(), token: String::new() });
        st.loaded = Some(0);
        st.pv.on_procs(b"sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n");
        st.pv.on_sensors(b"t=1\n\nfans\tFan 1\trpm\t1200\t5000\n");
        assert!(st.pv.have_procs && st.pv.have_sensors);
        st.host_i = 1;
        assert!(st.switch_state().is_none());
        assert!(!st.pv.have_procs && st.pv.rows.is_empty() && st.pv.ents.is_empty());
        st.loaded = Some(1);
        st.host_i = 0;
        assert!(st.switch_state().is_some());
        assert!(st.pv.have_procs && st.pv.have_sensors);
        assert_eq!(st.pv.rows[0].pid, 7);
        assert_eq!(st.pv.ents.len(), 1);
        // and fresh answers are asked for at once
        assert_eq!((st.pv.p_req_ns, st.pv.s_req_ns), (0, 0));
    }

    #[test]
    fn host_switch_a_b_a_never_shows_a_under_b() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        st.hosts.push(Host { name: "nas".into(), addr: "/nonexistent".into(), token: String::new() });
        let mut s = Screen::default();
        s.resize(160, 50);
        st.loaded = Some(0);
        // A's distinctive state: a job and the host name in info
        st.jobs.on_jobs(br#"{"live":[{"label":"train-on-A","lease":"L1"}],"done":[]}"#);
        st.conn = Some(dummy_conn()); // connected, frames pending
        for sty in [ViewStyle::Btop, ViewStyle::Classic] {
            for jobs in [false, true] {
                st.style = sty;
                st.show_jobs = jobs;
                // A -> B: B's data is delayed (no frames delivered)
                st.host_i = 1;
                assert!(st.switch_state().is_none());
                s.clear();
                st.draw(&mut s);
                assert!(!screen_has(&s, "gpu-box"));
                assert!(!screen_has(&s, "train-on-A"));
                assert!(!screen_has(&s, "Ryzen"));
                assert!(screen_has(&s, "loading…"));
                assert!(screen_has(&s, "nas"));
                // B -> A within the TTL: A's own snapshot, marked cached with age
                st.host_i = 0;
                assert!(st.switch_state().is_some());
                s.clear();
                st.draw(&mut s);
                assert!(screen_has(&s, "gpu-box"));
                assert!(screen_has(&s, "cached 0s ago"), "{sty:?} jobs={jobs}");
                if jobs {
                    assert!(screen_has(&s, "train-on-A"));
                }
                // a fresh live frame (and jobs answer) drops the label
                let mut b = Vec::new();
                b.extend_from_slice(&sys::now().to_le_bytes());
                b.extend_from_slice(&(st.dir.vals.len() as u16).to_le_bytes());
                for &v in &st.dir.vals {
                    b.extend_from_slice(&(v as i32).to_le_bytes());
                }
                st.on_live(&b);
                st.jobs.on_jobs(br#"{"live":[{"label":"train-on-A","lease":"L1"}],"done":[]}"#);
                s.clear();
                st.draw(&mut s);
                assert!(!screen_has(&s, "cached"));
            }
        }
    }

    #[test]
    fn privacy_2_shows_the_tailnet_traffic_as_vpn() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        // add a tailnet interface beside eno1
        let mut names: Vec<String> = st.dir.names.clone();
        names.push("n.tailscale0.rx".into());
        names.push("n.tailscale0.tx".into());
        st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
        for (i, v) in st.dir.vals.iter_mut().enumerate() {
            *v = (10 + (i * 37) % 90) as i64;
        }
        let cur = st.info.as_str().to_owned();
        st.info.set(format!("{cur}if.tailscale0=tailscale\n").as_bytes());
        let mut s = Screen::default();
        s.resize(200, 55);
        for sty in [ViewStyle::Btop, ViewStyle::Classic] {
            st.style = sty;
            for lvl in 0..3 {
                super::super::set_privacy(lvl);
                s.clear();
                st.draw(&mut s);
                assert_eq!(screen_has(&s, "tailscale"), lvl < 2, "{sty:?} {lvl}");
                assert_eq!(screen_has(&s, "vpn ▼"), lvl >= 2, "{sty:?} {lvl}");
            }
        }
        super::super::set_privacy(0);
    }

    #[test]
    fn privacy_modes_hide_names_then_hardware() {
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        let mut s = Screen::default();
        for sty in [ViewStyle::Btop, ViewStyle::Classic] {
            st.style = sty;
            for (w, h) in [(200, 55), (120, 40), (60, 40), (160, 12)] {
                s.resize(w, h);
                for lvl in 0..3 {
                    super::super::set_privacy(lvl);
                    s.clear();
                    st.draw(&mut s);
                    // the names are there to hide in the first place
                    if lvl == 0 && sty == ViewStyle::Btop && w == 200 {
                        assert!(screen_has(&s, "gpu-box") && screen_has(&s, "Ryzen"));
                    }
                    if lvl >= 1 {
                        assert!(!screen_has(&s, "gpu-box") && !screen_has(&s, "192.168"), "{sty:?} {w}x{h} {lvl}");
                    }
                    if lvl >= 2 {
                        for bad in ["Ryzen", "RTX", "models", "nvme"] {
                            assert!(!screen_has(&s, bad), "{bad} at {sty:?} {w}x{h}");
                        }
                    }
                }
            }
        }
        super::super::set_privacy(0);
    }

    #[test]
    fn dir_and_mode_helpers() {
        let mut d = Dir::default();
        d.set_all([("a", 1), ("b", 10)].into_iter());
        assert!(d.has("a") && !d.has("c"));
        assert_eq!(Mode::H1.name(), "1h");
    }

    #[test]
    fn help_overlay_options_presets_disk_io_net_iface_temp_scale_and_base10() {
        let saved = btheme::opts();
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        let mut s = Screen::default();
        s.resize(160, 48);

        // 1. Open `?` help overlay and verify zero clipping
        assert!(st.on_keys(b"?"));
        assert!(st.show_help);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(screen_has(&s, "help & options"));
        assert!(screen_has(&s, "Graph symbol") && screen_has(&s, "Theme") && screen_has(&s, "Sample rate"));

        // 2. Toggle Graph symbol -> block, Temp scale -> fahrenheit, Base-10 -> on
        assert!(st.on_keys(b" ")); // opt 0: graph_symbol -> block
        assert_eq!(btheme::opts().graph_symbol, graph::Symbol::Block);
        assert!(st.on_keys(b"jj ")); // opt 2: temp_scale -> fahrenheit
        assert_eq!(btheme::opts().temp_scale, btheme::TempScale::Fahrenheit);
        assert!(st.on_keys(b"j ")); // opt 3: base_10_sizes -> on
        assert!(btheme::opts().base_10_sizes);
        assert_eq!(&*super::super::fmt_temp(0.0), "32°F");
        assert_eq!(&*rate_str(1000.0), "1.00 kB/s");

        // 3. Presets inside `?`: preset 1 = CPU+Procs, preset 0 = default
        assert!(st.on_keys(b"1"));
        assert_eq!(st.panel_show[BOX_CPU], Some(true));
        assert_eq!(st.panel_show[BOX_MEM], Some(false));
        assert_eq!(st.panel_show[BOX_PROCS], Some(true));
        assert!(st.on_keys(b"0"));
        assert!(st.panel_show.iter().all(Option::is_none));

        // 4. Close overlay with '?'
        assert!(st.on_keys(b"?"));
        assert!(!st.show_help);

        // 5. Disk I/O graph mode (`I`) and net interface cycling (`i`)
        assert!(st.on_keys(b"I"));
        assert!(st.disk_io_mode);
        assert!(st.on_keys(b"i"));
        assert!(st.net_iface.is_some());
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(screen_has(&s, "°F"));

        // 6. disks_filter matching
        assert!(disks_filter_allows("", "root"));
        assert!(disks_filter_allows("/ /home", "root"));
        assert!(!disks_filter_allows("/ /home", "/var"));
        assert!(!disks_filter_allows("exclude=/boot", "/boot"));
        assert!(disks_filter_allows("exclude=/boot", "root"));

        // Restore thread-local opts so other tests in this thread see defaults
        btheme::set_opts(saved);
    }

    #[test]
    fn mobile_bare_layout_and_keyboard_free_tap_targets() {
        let saved = btheme::opts();
        let cfg = Config::default();
        let mut st = fake_state(&cfg, false);
        st.hosts.push(Host { name: "nas".into(), addr: "/nonexistent".into(), token: String::new() });
        let mut s = Screen::default();
        for (w, h) in [(45, 49), (49, 45)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "{w}x{h}");
            // Borderless bare mode: top rule starts with '─', no side '│'
            assert_eq!(s.back[0].ch, '─', "{w}x{h}");
            assert_ne!(s.back[w].ch, '│', "{w}x{h}");
            // 3-row bottom dock exposes FLEET, MENU, and NEXT host tap zones
            let menu_hit = st.hits.items.iter().find(|t| t.act == Act::TouchMenu).expect("TouchMenu hit");
            assert!(menu_hit.w >= 15 && menu_hit.h == 3, "{w}x{h} {menu_hit:?}");
            assert!(st.hits.has(Act::Key(b'f')) && st.hits.has(Act::Key(b'\t')));
        }
        // Tap MENU -> full-screen big-button touch deck (zero clipping)
        assert!(st.act(Act::TouchMenu));
        assert!(st.show_menu);
        s.resize(45, 49);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(screen_has(&s, "FLEET VIEW") && screen_has(&s, "CLOSE"));
        assert!(!screen_has(&s, "ALL OPTIONS"));
        let fleet_hit = st.hits.items.iter().find(|t| t.act == Act::MenuDo(b'f')).expect("fleet tile");
        assert!(fleet_hit.w >= 18 && fleet_hit.h >= 3, "{fleet_hit:?}");
        assert!(st.hits.has(Act::HelpOpt(0)) && st.hits.has(Act::HelpOpt(6)) && st.hits.has(Act::Quit));
        // Tap GRAPH STYLE inside touch menu -> auto-persists to config.toml!
        let dir = crate::store::TmpDir::new("tui-save");
        let cfg_file = dir.0.join("config.toml");
        std::fs::write(&cfg_file, "interval = 2\n").unwrap();
        st.persist_cfg = Some(cfg_file.clone());
        assert!(st.act(Act::HelpOpt(0)));
        assert_eq!(btheme::opts().graph_symbol, graph::Symbol::Block);
        let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
        assert_eq!(loaded.btop_opts.graph_symbol, graph::Symbol::Block);
        assert_eq!(loaded.interval, 2);
        // Tap THEME -> next built-in palette, applied live and saved by name
        let saved_theme = btheme::cur();
        assert!(st.hits.has(Act::HelpOpt(12)));
        assert!(st.act(Act::HelpOpt(12)));
        assert_eq!(btheme::theme_name(), "dark");
        assert_eq!(t().main_bg, btheme::DARK_THEME.main_bg);
        let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
        assert_eq!(btheme::resolve_theme(&loaded.theme_entries), btheme::DARK_THEME);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        btheme::apply_config(btheme::opts(), btheme::text_opts(), &[("preset".to_string(), btheme::preset_of(&saved_theme).unwrap_or("default").to_string())]);
        // Tap FLEET VIEW -> closes menu and opens fleet view
        assert!(st.act(Act::MenuDo(b'f')));
        assert!(!st.show_menu && st.show_fleet);
        // Short phone viewport when on-screen keyboard pops up (45x20, 49x22):
        // stays Narrow with dock, and menu scrolls smoothly to reach all tiles!
        st.show_fleet = false;
        st.show_menu = true;
        st.menu_scroll = 0;
        s.resize(45, 20);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(st.menu_vmax > 0);
        // Scroll down to bottom via swipe/wheel/PageDown nav
        while st.menu_scroll < st.menu_vmax {
            assert!(st.act(Act::Nav(super::super::Nav::PageDown)));
        }
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(screen_has(&s, "PANELS") && st.hits.has(Act::HelpPanel(BOX_PROCS)));
        btheme::set_opts(saved);
    }
}

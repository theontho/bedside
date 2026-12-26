//! Box layouts: where the boxes the user has on go, and the page that
//! scrolls when they need more rows than the window has.

use super::*;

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
    /// h = 0 when absent (no GPU box, no power data, or toggled off)
    pub gpu: Rect,
    pub power: Rect,
    /// process and sensors boxes (h = 0 when absent or toggled off)
    pub procs: Rect,
    pub sensors: Rect,
    /// the footer's row: the rows above it show the page
    pub footer_y: usize,
    /// the height of the page the boxes are laid out on; taller than
    /// `footer_y` when the boxes need more rows than the window has, and
    /// the page then scrolls
    pub page_h: usize,
}

impl Plan {
    /// The boxes with their numbers (`BOX_*`), absent ones with h = 0.
    pub fn boxes(&self) -> [(usize, Rect); BOX_COUNT] {
        [
            (BOX_CPU, self.cpu),
            (BOX_MEM, self.mem),
            (BOX_DISKS, self.disks),
            (BOX_NET, self.net),
            (BOX_POWER, self.power),
            (BOX_PROCS, self.procs),
            (BOX_SENSORS, self.sensors),
            (BOX_GPU, self.gpu),
        ]
    }

    /// Set box `idx`'s rect.
    pub fn set_box(&mut self, idx: usize, r: Rect) {
        match idx {
            BOX_CPU => self.cpu = r,
            BOX_MEM => self.mem = r,
            BOX_DISKS => self.disks = r,
            BOX_NET => self.net = r,
            BOX_POWER => self.power = r,
            BOX_PROCS => self.procs = r,
            BOX_SENSORS => self.sensors = r,
            BOX_GPU => self.gpu = r,
            _ => {}
        }
    }
}

/// Full-screen solo plan giving one panel (`BOX_CPU`..`BOX_GPU`) the entire
/// viewport above the footer (or above the 3-row touch dock on phones).
pub fn plan_solo(w: usize, h: usize, focus: usize) -> Plan {
    let kind = kind_of(w, h);
    if kind == Kind::Ticker {
        return empty_plan(Kind::Ticker, h);
    }
    let avail = if touch_dock(w, h) { h - 3 } else { h.saturating_sub(1).max(1) };
    let mut p = empty_plan(kind, avail);
    p.page_h = avail;
    p.set_box(focus, Rect { x: 0, y: 0, w, h: avail });
    p
}

/// At most this many rows: no boxes, the unboxed summary lines (the ticker).
pub const TICKER_MAX_ROWS: usize = 5;

/// Narrower than this: no boxes either (a box needs its border, its title
/// and some content beside them), the ticker's lines instead.
pub const BOX_MIN_W: usize = 16;

/// The eight btop boxes, numbered 1–8 (btop's 1–7 plus a dedicated GPU box).
pub const BOX_COUNT: usize = btheme::PANEL_COUNT;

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

pub(super) const BOX_SUP: [&str; BOX_COUNT] = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸"];

pub(crate) const BOX_NAMES: [&str; BOX_COUNT] = ["cpu", "mem", "disks", "net", "power", "proc", "sensors", "gpu"];

/// Which boxes exist on the host and the user's visibility choices (`1`–`8`,
/// `panels` in `[btop]`). `show[i] == None` uses the default: every
/// available box on but `8 gpu`. The terminal's size never hides a box: a
/// page that does not fit scrolls.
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

    /// Resolved visibility for each of the 8 numbered boxes: the user's
    /// choice, never the size. Never turns every box off (keeps `cpu` if
    /// nothing else is visible).
    pub fn visible(&self) -> [bool; BOX_COUNT] {
        let av = self.avail();
        let mut vis = [false; BOX_COUNT];
        for i in 0..BOX_COUNT {
            if !av[i] {
                continue;
            }
            vis[i] = self.show[i].unwrap_or_else(|| btheme::panel_default(i));
        }
        if !vis.iter().any(|&v| v) {
            vis[BOX_CPU] = true;
        }
        vis
    }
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

/// The kind of layout a size gets. Only the ticker leaves boxes out, and
/// only when no box can be drawn: at most `TICKER_MAX_ROWS` rows, or
/// narrower than `BOX_MIN_W` columns. Every other kind shows every box the
/// user has on, scrolling when they need more rows than the window has.
pub fn kind_of(w: usize, h: usize) -> Kind {
    if h <= TICKER_MAX_ROWS || w < BOX_MIN_W {
        Kind::Ticker
    } else if h < 24 && w >= BARE_BELOW {
        Kind::Strip
    } else if w >= 150 {
        Kind::Wide
    } else if w >= 100 {
        Kind::Medium
    } else {
        Kind::Narrow
    }
}

fn empty_plan(kind: Kind, footer_y: usize) -> Plan {
    let r0 = Rect::default();
    Plan { kind, cpu: r0, mem: r0, disks: r0, net: r0, gpu: r0, power: r0, procs: r0, sensors: r0, footer_y, page_h: footer_y }
}

/// A narrow phone screen (under `BARE_BELOW` columns, 16 rows or more,
/// including when the phone keyboard is up) has a 3-row thumb dock below
/// the boxes instead of the one-line footer.
pub fn touch_dock(w: usize, h: usize) -> bool {
    w < BARE_BELOW && h >= 16 && kind_of(w, h) == Kind::Narrow
}

pub fn plan_with(w: usize, h: usize, o: Opts) -> Plan {
    let kind = kind_of(w, h);
    if kind == Kind::Ticker {
        return empty_plan(Kind::Ticker, h);
    }
    let vis = o.visible();
    let mobile = w < BARE_BELOW;
    let lay = |avail: usize| layout_for(w, avail, kind, vis, mobile);
    // short panes give the footer row to the boxes, unless the page
    // scrolls: then the footer shows how much is above and below
    if touch_dock(w, h) {
        return lay(h - 3);
    }
    if h < 12 {
        let p = lay(h);
        if p.page_h <= p.footer_y {
            return p;
        }
    }
    lay(h - 1)
}

/// Re-lay out an already-chosen `Plan` into a narrower content width (e.g.
/// `w - 1` when reserving a dedicated right-hand scrollbar column), preserving
/// the layout `Kind`, footer row, and narrow/mobile height rules of the full
/// terminal width so boundary sizes like `w = 64` or `w = 100` never flip mode.
pub(super) fn plan_in_width(content_w: usize, p: Plan, o: Opts, mobile: bool) -> Plan {
    if p.kind == Kind::Ticker {
        return p;
    }
    layout_for(content_w, p.footer_y, p.kind, o.visible(), mobile)
}

fn layout_for(w: usize, avail: usize, kind: Kind, vis: [bool; BOX_COUNT], mobile: bool) -> Plan {
    match kind {
        Kind::Strip => strip_plan(w, avail, vis),
        Kind::Wide | Kind::Medium => grid_plan(w, avail, kind, vis),
        _ => narrow_plan(w, avail, vis, mobile),
    }
}

/// Stacked boxes, full width (narrow windows, phones in portrait): cpu mem
/// disks net gpu power procs sensors from the top. When every box gets the
/// height it needs to be readable (`TALL_H`), the window is shared by
/// weight; otherwise the boxes get those heights on a taller page that
/// scrolls, so no box is dropped or squeezed.
fn narrow_plan(w: usize, avail: usize, vis: [bool; BOX_COUNT], mobile: bool) -> Plan {
    const WEIGHTS: [usize; 8] = [42, 14, 10, 14, 20, 16, 24, 14];
    let present = [vis[BOX_CPU], vis[BOX_MEM], vis[BOX_DISKS], vis[BOX_NET], vis[BOX_GPU], vis[BOX_POWER], vis[BOX_PROCS], vis[BOX_SENSORS]];
    let tall_h = if mobile { MOBILE_TALL_H } else { TALL_H };
    let tall: usize = present.iter().zip(tall_h).map(|(&on, th)| if on { th } else { 0 }).sum();
    let mut hs = [0usize; 8];
    let page_h = if tall > avail {
        for i in 0..8 {
            hs[i] = if present[i] { tall_h[i] } else { 0 };
        }
        tall
    } else {
        let wsum: usize = (0..8).filter(|&i| present[i]).map(|i| WEIGHTS[i]).sum();
        let spare = avail - tall;
        let mut left = spare;
        let mut first_on = None;
        for i in 0..8 {
            if present[i] {
                first_on.get_or_insert(i);
                let extra = (spare * WEIGHTS[i]).checked_div(wsum).unwrap_or(0);
                hs[i] = tall_h[i] + extra;
                left -= extra;
            }
        }
        if let Some(fi) = first_on {
            hs[fi] += left;
        }
        avail
    };
    let mut rects = [Rect::default(); 8];
    let mut y = 0;
    for i in 0..8 {
        rects[i] = Rect { x: 0, y, w: if present[i] { w } else { 0 }, h: hs[i] };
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
        page_h,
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

/// The grid's minimum heights: the CPU box, the mem/disks/net band (mem
/// over disks when stacked), the gpu/power/sensors band and the process
/// column. A window shorter than they need gets a page this tall.
const GRID_CPU_MIN: usize = 7;
const GRID_MID_MIN: usize = 6;
const GRID_STACKED_MID_MIN: usize = 10;
const GRID_BOT_MIN: usize = 6;
const GRID_PROCS_MIN: usize = 10;

/// Wide (`w >= 150`) and Medium (`100 <= w < 150`) grid layout supporting
/// arbitrary subsets of visible panels (`1`–`8`): CPU across the top,
/// processes on the right at full body height, mem/disks/net in the middle
/// left band and gpu/power/sensors in the bottom left band. Hidden panels
/// give their space to the remaining visible boxes. When `avail` rows are
/// fewer than the boxes' minimums, the grid is laid out on a page that tall.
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

    let mid_min = match (has_mid, stacked_mid) {
        (false, _) => 0,
        (true, true) => GRID_STACKED_MID_MIN,
        (true, false) => GRID_MID_MIN,
    };
    let bot_min = if has_bot { GRID_BOT_MIN } else { 0 };
    let min_body = (mid_min + bot_min).max(if has_right { GRID_PROCS_MIN } else { 0 });
    let cpu_min = if has_top { GRID_CPU_MIN } else { 0 };
    let page_h = avail.max(cpu_min + min_body);
    let ch = if !has_top {
        0
    } else if !has_body {
        page_h
    } else {
        let want = if has_bot { (page_h * if wide { 34 } else { 32 } / 100).max(10) } else { (page_h * 45 / 100).max(10) };
        want.min(page_h - min_body)
    };
    let rest = page_h - ch;
    let mut p = empty_plan(kind, avail);
    p.page_h = page_h;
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
            let pct = if stacked_mid {
                52
            } else if has_right || vis[BOX_SENSORS] {
                48
            } else {
                52
            };
            let m = (rest * pct / 100).clamp(mid_min, rest - bot_min);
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

/// Rows of boxes side by side (short, wide panes): cpu, mem, disks, net,
/// power, procs, sensors, gpu. Boxes fill a row in priority order while
/// their minimum widths fit, then start the next row; each row shares its
/// spare width by weight. One row takes the whole height. More rows share
/// it when each gets `STRIP_ROW_H` rows or more, else they are that tall
/// (or the window's height, if less) on a page that scrolls.
fn strip_plan(w: usize, avail: usize, vis: [bool; BOX_COUNT]) -> Plan {
    const MINS: [usize; 8] = [30, 22, 22, 22, 24, 44, 28, 26]; // cpu mem disks net power procs sensors gpu
    const WEIGHTS: [usize; 8] = [60, 16, 12, 14, 14, 40, 18, 18];
    // the fewest rows each box needs (the process box: a header and 3 rows)
    const HMIN: [usize; 8] = [5, 5, 5, 5, 5, 6, 5, 5];
    const ORDER: [usize; 8] = [0, 1, 3, 7, 4, 2, 5, 6];
    // drawn left to right in box order, with the GPU after the network
    const XORDER: [usize; 8] = [0, 1, 2, 3, 7, 4, 5, 6];
    const STRIP_ROW_H: usize = 9;
    const STRIP_PAGE_ROW_H: usize = 12;
    let mut row = [usize::MAX; 8];
    let mut nrows = 0;
    let mut used = 0;
    for i in ORDER {
        if !vis[i] {
            continue;
        }
        let m = MINS[i].min(w);
        if used > 0 && used + m > w {
            nrows += 1;
            used = 0;
        }
        row[i] = nrows;
        used += m;
    }
    nrows += 1;
    // widths, row by row
    let mut ws = [0usize; 8];
    for r in 0..nrows {
        let on = |i: usize| row[i] == r;
        let used: usize = (0..8).filter(|&i| on(i)).map(|i| MINS[i].min(w)).sum();
        let wsum: usize = (0..8).filter(|&i| on(i)).map(|i| WEIGHTS[i]).sum();
        let spare = w.saturating_sub(used);
        let mut left = spare;
        let mut first_on = None;
        for i in 0..8 {
            if on(i) {
                first_on.get_or_insert(i);
                let extra = (spare * WEIGHTS[i]).checked_div(wsum).unwrap_or(0);
                ws[i] = MINS[i].min(w) + extra;
                left -= extra;
            }
        }
        if let Some(fi) = first_on {
            ws[fi] += left;
        }
    }
    // heights, row by row
    let mut row_min = [0usize; 8];
    for i in 0..8 {
        if row[i] < nrows {
            row_min[row[i]] = row_min[row[i]].max(HMIN[i]);
        }
    }
    let mut rh = [0usize; 8];
    if nrows == 1 {
        rh[0] = avail.max(row_min[0]);
    } else if nrows * STRIP_ROW_H <= avail {
        for (r, h) in rh.iter_mut().enumerate().take(nrows) {
            *h = avail / nrows + usize::from(r < avail % nrows);
        }
    } else {
        for r in 0..nrows {
            rh[r] = row_min[r].max(avail.min(STRIP_PAGE_ROW_H));
        }
    }
    let mut ry = [0usize; 8];
    for r in 1..nrows {
        ry[r] = ry[r - 1] + rh[r - 1];
    }
    let page_h = ry[nrows - 1] + rh[nrows - 1];
    let mut rects = [Rect::default(); 8];
    let mut x = [0usize; 8];
    for i in XORDER {
        if row[i] < nrows {
            let r = row[i];
            rects[i] = Rect { x: x[r], y: ry[r], w: ws[i], h: rh[r] };
            x[r] += ws[i];
        }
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
        page_h,
    }
}

/// Heights a stacked box needs to be readable (cpu mem disks net gpu power
/// procs sensors). A narrow window that cannot give every present box this
/// much (a phone in portrait, a short split) gets a page this tall that
/// scrolls, instead of dropping or squeezing boxes.
const TALL_H: [usize; 8] = [14, 8, 7, 8, 9, 9, 14, 9];

/// Taller defaults for phone screens (`w < BARE_BELOW`), where the CPU
/// and GPU graphs need extra rows to stay legible (sum without `8 gpu`
/// is 77, fitting a 40x80 portrait screen above the 3-row touch dock).
const MOBILE_TALL_H: [usize; 8] = [20, 9, 7, 8, 12, 10, 14, 9];

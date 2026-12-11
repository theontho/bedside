//! Box layouts: which boxes fit, where they go, the tall paged layout.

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

pub(super) const BOX_SUP: [&str; BOX_COUNT] = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸"];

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

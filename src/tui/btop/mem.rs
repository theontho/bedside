//! The memory box.

use super::*;

/// bedside' four memory kinds in the theme's hues: app = used, wired =
/// available, comp = a blend of used and cached, cache = cached.
pub(crate) fn mem_inks(cx: &Ctx) -> [Ink; 4] {
    let th = cx.th;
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
pub(crate) fn mem_parts(d: &crate::tui::Dir, total: f64, used_as_app: bool) -> MemParts {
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
    let cx = g.cx;
    let inks = mem_inks(cx);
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
        g.put(s, x + drawn, 0, '■', st_(cx.th.meter_bg));
        drawn += 1;
    }
}

/// Segment names as each OS reports them: macOS's Activity Monitor terms,
/// and on Linux used (anonymous/app), kernel (unreclaimable slab, stacks,
/// page tables), zram and buffers/cache.
const MEM_NAMES_MAC: [&str; 4] = ["app", "wired", "comp", "cache"];

const MEM_NAMES_LINUX: [&str; 4] = ["used", "kernel", "zram", "cache"];

pub(super) fn mem_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, hits: &mut Hits, graphs: &mut GraphZones) {
    let d = &st.dir;
    let in_ = box_(cx, s, r, cx.th.mem_box, BOX_MEM, "mem");
    if in_.r.w < 8 || in_.r.h == 0 {
        return;
    }
    if let Some(bw) = d.get("mem.bw").filter(|&bw| bw >= 0.0) {
        let txt = if bw >= 100.0 { sf!(24, "{bw:.0} GB/s") } else { sf!(24, "{bw:.1} GB/s") };
        if !cx.bare && r.w >= ulen(&txt) + 12 {
            tag_r(cx, s, r, r.w - 1, 0, cx.th.mem_box, &[(&txt, cx.gtext())], false);
        }
    }
    if let Some(pm) = d.get("psi.mem").filter(|&pm| pm >= 1.0) {
        if cx.bare {
            tag_r(cx, s, r, r.w - 1, 0, cx.th.mem_box, &[(&sf!(24, "psi {pm:.0}%"), cx.warn_st())], false);
        } else {
            let txt = match d.get("psi.io") {
                Some(io) => sf!(64, " memory pressure {pm:.0}% stalled · io {io:.0}% "),
                None => sf!(64, " memory pressure {pm:.0}% stalled "),
            };
            border_text(cx, s, r, 2, r.h - 1, &txt, cx.warn_st());
        }
    } else if let Some((lbl, warn)) = crate::tui::mem_press_label(d.get("mem.press.pct"), d.get("mem.press")) {
        let pst = if warn { cx.warn_st() } else { cx.gtext() };
        if cx.bare {
            tag_r(cx, s, r, r.w - 1, 0, cx.th.mem_box, &[(&sf!(24, "press {lbl}"), pst)], false);
        } else {
            border_text(cx, s, r, 2, r.h - 1, &sf!(64, " memory pressure {lbl} "), pst);
        }
    }
    let Some(total) = d.get("mem.total") else {
        in_.text(s, 0, 0, "no memory data", PLAIN);
        return;
    };
    if st.mem_split {
        return mem_split(st, s, r, in_, total, hits, graphs);
    }
    let inks = mem_inks(cx);
    let MemParts { mut v, free, comp: comp_name } = mem_parts(d, total, false);
    // ZFS ARC counts as used on Linux (it is outside MemAvailable); btop's
    // zfs_arc_cached moves it to the cached segment, as it can be evicted
    let arc = d.get("arc.size");
    let arc_cached = cx.o.zfs_arc_cached;
    if arc_cached && let Some(a) = arc {
        let moved = a.min(v[0]).max(0.0);
        v[0] -= moved;
        v[3] += moved;
    }
    let used = v[0] + v[1] + v[2];
    let pct = 100.0 * used / total.max(1.0);
    // row 0: RAM ■■■■■■■■■■ 38% 23.5G/62.7G (narrow boxes: used only, so
    // the meter keeps at least 6 cells)
    let full = sf!(40, "{}/{}", cx.mib(used), cx.mib(total));
    let right = if in_.r.w > 4 + 6 + 5 + ulen(&full) { full } else { sf!(40, "{}", cx.mib(used)) };
    in_.text(s, 0, 0, "RAM", BOLD);
    let bw = in_.r.w.saturating_sub(4 + 5 + ulen(&right) + 1);
    mem_meter(s, in_, 4, bw, &v, total);
    in_.text_r(s, 4 + bw + 5, 0, &sf!(8, "{pct:.0}%"), cx.pct_style(Some(pct)));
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
            0..4 => sf!(32, "{} {}", names[k], cx.mib(v[k])),
            4 => sf!(32, "free {}", cx.mib(free)),
            5 => sf!(32, "avail {}", cx.mib(avail.unwrap_or(0.0))),
            _ => match d.get("arc.hit") {
                Some(h) => sf!(32, "arc {} {h:.0}%hit", cx.mib(arc.unwrap_or(0.0))),
                None => sf!(32, "arc {}", cx.mib(arc.unwrap_or(0.0))),
            },
        };
        let tst = match k {
            0..4 => PLAIN,
            6 => cx.gtext(),
            _ => st_(cx.th.free.m),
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
    // paging under the legend while the graph keeps 3 rows, on a second
    // row what does not fit on the first while it keeps 8
    let paging = paging_parts(st, cx);
    if !paging.is_empty() && in_.r.h >= ly + 2 + 3 {
        ly += 1;
        let n = draw_parts(s, in_.sub(0, ly, in_.r.w, 1), &paging, 2, false);
        if n > 0 && n < paging.len() && in_.r.h >= ly + 2 + 8 {
            ly += 1;
            draw_parts(s, in_.sub(0, ly, in_.r.w, 1), &paging[n..], 2, false);
        }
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
    let mg = in_.sub(0, ly + 1, in_.r.w, gh);
    stacked_graph(s, mg, &[&app_s, &wired, &comp, &cache_s], &inks, total);
    graphs.add(mg.r.x, mg.r.y, mg.r.w, mg.r.h, GraphKind::Mem);
    if let Some(col) = st.hover_col(GraphKind::Mem, mg.r.w) {
        graph::draw_crosshair(s, mg.r.x, mg.r.y, mg.r.h, col, cx.th.hi_fg, cx.o.graph_symbol);
        draw_mem_stacked_hover(&mut HoverCtx { st, cx, s, r, w: mg.r.w, col, hits, graphs }, [&app_s, &wired, &comp, &cache_s], total);
    }
    if let Some((src, top, label)) = press
        && ph > 0
    {
        let y = ly + 1 + gh;
        let top = top.unwrap_or_else(|| graph::nice_top((src.max(in_.r.w * cx.o.graph_symbol.cols()) as f64).max(10.0)));
        in_.graph_at(
            s,
            0,
            y,
            in_.r.w,
            ph,
            &src,
            graph::Opts { top, color: ColorBy::Value, grad: cx.th.cpu, baseline: Some(cx.th.meter_bg), ..graph::Opts::default() },
        );
        if in_.r.w > 14 {
            in_.text(s, 0, y, label, cx.gtext());
        }
        graphs.add(in_.r.x, in_.r.y + y, in_.r.w, ph, GraphKind::MemPress);
        if let Some(col) = st.hover_col(GraphKind::MemPress, in_.r.w) {
            graph::draw_crosshair(s, in_.r.x, in_.r.y + y, ph, col, cx.th.hi_fg, cx.o.graph_symbol);
            let target = HoverTarget::Box { r, col: cx.th.mem_box, bottom_left_keep: 0, bare_left_keep: 8 };
            draw_pct_hover(SparkHoverCtx { st, cx, s, target, w: in_.r.w, col, hits: Some(hits), graphs: Some(graphs) }, label, &src);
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
pub(super) struct ArcShift<'a> {
    pub(super) base: BSrc<'a>,
    pub(super) app: BSrc<'a>,
    pub(super) arc: BSrc<'a>,
    pub(super) add: bool,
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
    fn zoom_at(&self, bucket: usize) -> Option<f32> {
        let b = self.base.zoom_at(bucket)?;
        let moved = match (self.arc.zoom_at(bucket), self.app.zoom_at(bucket)) {
            (Some(a), Some(p)) => a.min(p).max(0.0),
            _ => 0.0,
        };
        Some(if self.add { b + moved } else { (b - moved).max(0.0) })
    }
}

/// Stacked area chart: each sample stacks srcs[0..] from the bottom; a cell
/// takes the colour of the segment covering most of its vertical sub-levels.
/// Honours `cx.o.graph_symbol` (`braille`, `block`, `tty`).
pub(super) fn stacked_graph(s: &mut Screen, g: Reg, srcs: &[&dyn Src], inks: &[Ink], top: f64) {
    let cx = g.cx;
    let (w, h) = (g.r.w, g.r.h);
    if w == 0 || h == 0 || !graph::positive(top) {
        return;
    }
    let sym = cx.o.graph_symbol;
    let ns = srcs.len();
    if sym != graph::Symbol::Braille {
        const BLOCK_UP: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        const TTY_UP: [char; 5] = [' ', '.', ':', '=', '#'];
        let per_row = if sym == graph::Symbol::Block { 8usize } else { 4usize };
        let levels = (h * per_row) as f64;
        let mut cum = [0usize; 5];
        for ci in 0..w {
            let mut acc = 0.0;
            cum[0] = 0;
            for (k, src) in srcs.iter().enumerate() {
                acc += src.at(w, ci).unwrap_or(0.0) as f64;
                cum[k + 1] = ((acc / top).clamp(0.0, 1.0) * levels).round() as usize;
            }
            for row in 0..h {
                let base = (h - 1 - row) * per_row;
                let f = cum[ns].saturating_sub(base).min(per_row);
                if f == 0 {
                    g.put(s, ci, row, ' ', PLAIN);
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
                g.put(s, ci, row, ch, st_(inks[best]));
            }
        }
        return;
    }
    let n = 2 * w;
    let dots = (h * 4) as f64;
    let mut cum = [[0usize; 5]; 2];
    for ci in 0..w {
        for (sub, c) in cum.iter_mut().enumerate() {
            let mut acc = 0.0;
            c[0] = 0;
            for (k, src) in srcs.iter().enumerate() {
                acc += src.at(n, 2 * ci + sub).unwrap_or(0.0) as f64;
                c[k + 1] = ((acc / top).clamp(0.0, 1.0) * dots).round() as usize;
            }
        }
        for row in 0..h {
            let base = (h - 1 - row) * 4; // dots below this row
            let fl = cum[0][ns].saturating_sub(base).min(4) as u8;
            let fr = cum[1][ns].saturating_sub(base).min(4) as u8;
            if fl == 0 && fr == 0 {
                g.put(s, ci, row, ' ', PLAIN);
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
            g.put(s, ci, row, graph::cell(fl, fr, graph::Dir::Up), st_(inks[best]));
        }
    }
}

/// btop's gradient for a memory kind (split view).
fn mem_grad(cx: &Ctx, series: &str) -> Grad {
    let th = cx.th;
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
fn mem_split(st: &State, s: &mut Screen, box_r: Rect, in_: Reg, total: f64, hits: &mut Hits, graphs: &mut GraphZones) {
    let cx = in_.cx;
    let d = &st.dir;
    let mac = st.info.get("os") == Some("macos");
    let has_comp = st.info.get("os") == Some("windows") || (d.has("mem.comp") && !d.has("zram.mem"));
    let items: &[(&str, &str)] = if mac {
        &[("App", "mem.app"), ("Wired", "mem.wired"), ("Compressed", "mem.comp"), ("Cached", "mem.cache"), ("Free", "mem.free")]
    } else if has_comp {
        &[("Used", "mem.app"), ("Kernel", "mem.wired"), ("Compressed", "mem.comp"), ("Cached", "mem.cache"), ("Free", "mem.free"), ("Available", "mem.avail")]
    } else {
        &[("Used", "mem.app"), ("Kernel", "mem.wired"), ("Zram", "zram.mem"), ("Cached", "mem.cache"), ("Free", "mem.free"), ("Available", "mem.avail")]
    };
    in_.text(s, 0, 0, "Total:", BOLD);
    in_.text_r(s, in_.r.w, 0, &cx.mib(total), BOLD);
    let rows = in_.r.h - 1;
    let per = rows / items.len();
    for (i, &(label, series)) in items.iter().enumerate() {
        let v = d.get(series);
        let pct = v.map(|x| 100.0 * x / total.max(1.0));
        let val = v.map_or_else(|| sf!(24, "-"), |v| cx.mib(v));
        let ptxt = pct_txt(pct, "");
        let src = track(st, series);
        if per >= 2 {
            // "Used:      42%      13.3G" then its history below
            let y = 1 + i * per;
            let x = in_.text(s, 0, y, &sf!(16, "{label}:"), PLAIN);
            in_.text_r(s, (x + 5).max(16), y, &ptxt, cx.pct_style(pct));
            in_.text_r(s, in_.r.w, y, &val, PLAIN);
            in_.graph_at(s, 0, y + 1, in_.r.w, per - 1, &src, graph::Opts { top: total, grad: mem_grad(cx, series), ..graph::Opts::default() });
            let kind = GraphKind::MemSplit(i);
            graphs.add(in_.r.x, in_.r.y + y + 1, in_.r.w, per - 1, kind);
            if let Some(col) = st.hover_col(kind, in_.r.w) {
                graph::draw_crosshair(s, in_.r.x, in_.r.y + y + 1, per - 1, col, cx.th.hi_fg, cx.o.graph_symbol);
                draw_mem_split_hover(&mut HoverCtx { st, cx, s, r: box_r, w: in_.r.w, col, hits, graphs }, label, &src, total);
            }
        } else {
            let y = 1 + i;
            if y >= in_.r.h {
                break;
            }
            let lw = if in_.r.w >= 30 { 12 } else { 6 };
            in_.text(s, 0, y, &sf!(16, "{}:", cut(label, lw - 1)), PLAIN);
            in_.text_r(s, lw + 4, y, &ptxt, cx.pct_style(pct));
            let vw = ulen(&val);
            let gx = lw + 5;
            if in_.r.w > gx + vw + 2 {
                let gw = in_.r.w - gx - vw - 1;
                in_.graph_at(s, gx, y, gw, 1, &src, graph::Opts { top: total, color: ColorBy::Value, grad: mem_grad(cx, series), ..graph::Opts::default() });
                let kind = GraphKind::MemSplit(i);
                graphs.add(in_.r.x + gx, in_.r.y + y, gw, 1, kind);
                if let Some(col) = st.hover_col(kind, gw) {
                    graph::draw_crosshair(s, in_.r.x + gx, in_.r.y + y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
                    draw_mem_split_hover(&mut HoverCtx { st, cx, s, r: box_r, w: gw, col, hits, graphs }, label, &src, total);
                }
            }
            in_.text_r(s, in_.r.w, y, &val, PLAIN);
        }
    }
}

/// A rate for a line of parts: "0", "0.5", "37", "1.2k", "48k", "3.1M".
pub(super) fn rate_n(v: f64) -> crate::tui::SBuf<16> {
    let a = v.abs();
    if a >= 1e6 {
        sf!(16, "{:.1}M", v / 1e6)
    } else if a >= 1e4 {
        sf!(16, "{:.0}k", v / 1e3)
    } else if a >= 1e3 {
        sf!(16, "{:.1}k", v / 1e3)
    } else if a > 0.0 && a < 10.0 && v.fract() != 0.0 {
        sf!(16, "{v:.1}")
    } else {
        sf!(16, "{v:.0}")
    }
}

/// The memory box's paging line, most useful first: "swap in 0/s out 0/s"
/// (pages a second), "faults 12/s" (major faults; macOS page-ins), the
/// compressor against what it holds ("comp 6.7G (15G, 2.2×)"; Linux
/// zram) and macOS decompressions ("dcmp 120/s"). Empty without any.
pub(super) fn paging_parts(st: &State, cx: &Ctx) -> Vec<Part> {
    let d = &st.dir;
    let mut parts: Vec<Part> = Vec::new();
    match (d.get("swap.in"), d.get("swap.out")) {
        (Some(i), Some(o)) => parts.push((sf!(40, "swap in {}/s out {}/s", rate_n(i), rate_n(o)), if i + o > 0.0 { cx.warn_st() } else { PLAIN })),
        (Some(i), None) => parts.push((sf!(40, "swap in {}/s", rate_n(i)), PLAIN)),
        (None, Some(o)) => parts.push((sf!(40, "swap out {}/s", rate_n(o)), if o > 0.0 { cx.warn_st() } else { PLAIN })),
        _ => {}
    }
    if let Some(f) = d.get("majflt") {
        parts.push((sf!(40, "faults {}/s", rate_n(f)), PLAIN));
    }
    let comp = [("comp", "mem.comp", "mem.comp.orig"), ("zram", "zram.mem", "zram.orig")].into_iter().find_map(|(n, c, o)| Some((n, d.get(c)?, d.get(o)?)));
    if let Some((n, c, o)) = comp
        && c > 0.0
        && o > 0.0
    {
        parts.push((sf!(40, "{n} {} ({}, {:.1}×)", cx.mib(c), cx.mib(o), o / c), cx.gtext()));
    }
    if let Some(v) = d.get("mem.dcmp") {
        parts.push((sf!(40, "dcmp {}/s", rate_n(v)), cx.gtext()));
    }
    parts
}

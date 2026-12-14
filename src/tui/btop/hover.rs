//! Mouse-hover graph inspection: exact column → sample lookup, live/zoomed
//! timestamp formatting, and non-jittery border readouts across all btop graphs.

use super::*;

/// Sample space size and index `(n, idx)` for terminal column `col` (`0..w`)
/// under `sym` (`Braille` = 2 subcols/cell, `Block`/`Tty` = 1 col/cell).
///
/// In Braille mode, prefers the right (newer) subcolumn `2 * col + 1` so the
/// rightmost column maps to the latest sample (`now` / `0s ago`), falling back
/// to the left subcolumn `2 * col` when only the left dot has a value.
pub(crate) fn col_sample_idx(srcs: &[&dyn Src], w: usize, col: usize, sym: graph::Symbol) -> (usize, usize) {
    let cols = sym.cols();
    let n = w * cols;
    if n == 0 {
        return (0, 0);
    }
    if cols == 1 {
        return (n, col.min(n - 1));
    }
    let right = (2 * col + 1).min(n - 1);
    if srcs.iter().any(|s| s.at(n, right).is_some()) {
        return (n, right);
    }
    let left = (2 * col).min(n - 1);
    if srcs.iter().any(|s| s.at(n, left).is_some()) { (n, left) } else { (n, right) }
}

/// Timestamp or relative age for sample `idx` of `n` (`0 = oldest`, `n - 1 = newest`).
pub(crate) fn sample_time_label(st: &State, cx: &Ctx, n: usize, idx: usize, compact: bool) -> crate::tui::SBuf<32> {
    if st.zoomed() {
        let span = (st.z.end - st.z.start).max(0);
        let t = if n <= 1 { st.z.end } else { st.z.start + (span as i128 * (2 * idx as i128 + 1) / (2 * n as i128)) as i64 };
        let tm = sys::local_tm(t);
        if span > 40 * 86400 {
            return if compact { sf!(32, "{:02}-{:02}", tm.mon, tm.mday) } else { sf!(32, "{:04}-{:02}-{:02}", tm.year, tm.mon, tm.mday) };
        }
        if span > 2 * 3600 {
            return if compact { sf!(32, "{:02}:{:02}", tm.hour, tm.min) } else { sf!(32, "{:02}-{:02} {:02}:{:02}", tm.mon, tm.mday, tm.hour, tm.min) };
        }
        return if compact { sf!(32, "{:02}:{:02}", tm.hour, tm.min) } else { sf!(32, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec) };
    }
    let steps_ago = n.saturating_sub(1).saturating_sub(idx);
    let age_ms = (steps_ago as u64).saturating_mul(live_interval_ms(st, cx));
    let rel = if age_ms < 500 { sf!(24, "now") } else { crate::tui::live_span_str(age_ms) };
    if st.last_t > 0 {
        let sample_t = st.last_t.saturating_sub(((age_ms + 500) / 1000) as i64);
        let tm = sys::local_tm(sample_t);
        if compact {
            return if age_ms < 500 { sf!(32, "now") } else { sf!(32, "-{rel}") };
        }
        return if age_ms < 500 {
            sf!(32, "{:02}:{:02}:{:02} now", tm.hour, tm.min, tm.sec)
        } else {
            sf!(32, "{:02}:{:02}:{:02} -{rel}", tm.hour, tm.min, tm.sec)
        };
    }
    if age_ms < 500 {
        sf!(32, "now")
    } else if compact {
        sf!(32, "-{rel}")
    } else {
        sf!(32, "{rel} ago")
    }
}

/// Clear horizontal border cells `x0..x1` on row `y` of box `r` back to `'─'`.
fn clear_border_span(cx: &Ctx, s: &mut Screen, r: Rect, x0: usize, x1: usize, y: usize, col: Ink) {
    let g = cx.reg(r);
    let b = st_(col);
    for x in x0..x1.min(r.w) {
        g.put(s, x, y, '─', b);
    }
}

/// Concatenate segments into a plain fallback string, truncated to `max_w` cells.
fn fallback_plain(segs: &[Seg], max_w: usize) -> crate::tui::SBuf<96> {
    let mut buf = crate::tui::SBuf::<96>::new();
    for &(t, _) in segs {
        let _ = write!(buf, "{t}");
    }
    if ulen(&buf) <= max_w {
        return buf;
    }
    let clipped = cut(&buf, max_w);
    sf!(96, "{clipped}")
}

/// Draw a non-jittery hover readout tag in box `r`'s bottom border (when
/// `!cx.bare`) or right-aligned in its top border (when `cx.bare`).
///
/// Tries each candidate slice in `tiers` from richest to most compact, falling
/// back to a truncated single-segment rendering of the last tier so it never
/// clips even on tiny boxes.
///
/// `bottom_left_keep` is the width of an existing left-side bottom-border tag
/// to preserve when room permits (e.g. zoomed window range on `cpu_box`).
/// `bare_left_keep` is the top-border title width preserved in `cx.bare` mode.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_hover_tag<'a>(cx: &Ctx, s: &mut Screen, r: Rect, col: Ink, tiers: &[&[Seg<'a>]], bottom_left_keep: usize, bare_left_keep: usize) {
    if r.w < 8 || r.h < 2 || tiers.is_empty() {
        return;
    }
    let pfx: &str = if cx.o.graph_symbol == graph::Symbol::Tty { "| " } else { "┆ " };
    let pfx_seg: Seg<'a> = (pfx, cx.hi_st());

    let fit_tier = |avail: usize| -> Option<usize> {
        tiers.iter().position(|segs| {
            let w = 2 + ulen(pfx) + segs.iter().map(|(t, _)| ulen(t)).sum::<usize>();
            w <= avail
        })
    };
    let build = |segs: &[Seg<'a>], buf: &mut [Seg<'a>; 12]| -> usize {
        buf[0] = pfx_seg;
        let n = segs.len().min(buf.len() - 1);
        buf[1..1 + n].copy_from_slice(&segs[..n]);
        1 + n
    };
    let mut buf: [Seg<'a>; 12] = [("", PLAIN); 12];

    if cx.bare {
        // Mobile bare box: only row 0 has a rule; preserve title on the left.
        let keep = bare_left_keep.max(8);
        let avail = r.w.saturating_sub(keep + 2);
        if avail < 6 {
            return;
        }
        let end = r.w - 1;
        clear_border_span(cx, s, r, keep, end, 0, col);
        if let Some(ti) = fit_tier(avail) {
            let n = build(tiers[ti], &mut buf);
            tag_r(cx, s, r, end, 0, col, &buf[..n], false);
        } else {
            let max_txt = avail.saturating_sub(2 + ulen(pfx));
            if max_txt >= 2 {
                let fb = fallback_plain(tiers[tiers.len() - 1], max_txt);
                tag_r(cx, s, r, end, 0, col, &[pfx_seg, (&fb, cx.title_st())], false);
            }
        }
        return;
    }

    let y = r.h - 1;
    // If a left-side bottom tag (e.g. zoom window range) is present and both fit side by side,
    // keep it on the left and right-align the hover readout.
    if bottom_left_keep > 0 {
        let right_avail = r.w.saturating_sub(2 + bottom_left_keep + 2);
        if let Some(ti) = fit_tier(right_avail) {
            let n = build(tiers[ti], &mut buf);
            tag_r(cx, s, r, r.w - 1, y, col, &buf[..n], true);
            return;
        }
    }

    // Occupy the bottom border cleanly from x = 2.
    clear_border_span(cx, s, r, 1, r.w - 1, y, col);
    let avail = r.w.saturating_sub(3);
    if let Some(ti) = fit_tier(avail) {
        let n = build(tiers[ti], &mut buf);
        tag(cx, s, r, 2, y, col, &buf[..n], true);
    } else {
        let max_txt = avail.saturating_sub(2 + ulen(pfx));
        if max_txt >= 2 {
            let fb = fallback_plain(tiers[tiers.len() - 1], max_txt);
            tag(cx, s, r, 2, y, col, &[pfx_seg, (&fb, cx.title_st())], true);
        }
    }
}

/// Format an optional percentage (`"42%"` or `"-"`).
pub(super) fn fmt_pct_opt(v: Option<f64>) -> crate::tui::SBuf<8> {
    match v {
        Some(x) => sf!(8, "{x:.0}%"),
        None => sf!(8, "-"),
    }
}

/// Draw the hover readout for the CPU (or CPU/GPU split) graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_cpu_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    up_lbl: &str,
    up_src: &dyn Src,
    dn: Option<(&str, &dyn Src)>,
    bottom_left_keep: usize,
) {
    let (n, idx) = match dn {
        Some((_, dn_src)) => col_sample_idx(&[up_src, dn_src], w, col, cx.o.graph_symbol),
        None => col_sample_idx(&[up_src], w, col, cx.o.graph_symbol),
    };
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let up_v = up_src.at(n, idx).map(f64::from);
    let up_s = fmt_pct_opt(up_v);
    let up_st = cx.pct_style(up_v);
    let up_tag = sf!(16, "{up_lbl} ");
    let th = cx.th;

    if let Some((dn_lbl, dn_src)) = dn {
        let dn_v = dn_src.at(n, idx).map(f64::from);
        let dn_s = fmt_pct_opt(dn_v);
        let dn_st = cx.pct_style(dn_v);
        let dn_tag = sf!(16, "{dn_lbl} ");
        let full: [Seg; 7] =
            [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st), (" · ", cx.gtext()), (&dn_tag, PLAIN), (&dn_s, dn_st)];
        let mid: [Seg; 7] =
            [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st), (" · ", cx.gtext()), (&dn_tag, PLAIN), (&dn_s, dn_st)];
        let comp: [Seg; 6] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st), (" ", cx.gtext()), (&dn_s, dn_st)];
        draw_hover_tag(cx, s, r, th.cpu_box, &[&full, &mid, &comp], bottom_left_keep, 9);
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st)];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&up_s, up_st)];
        draw_hover_tag(cx, s, r, th.cpu_box, &[&full, &comp], bottom_left_keep, 9);
    }
}

/// Draw the hover readout for a dedicated GPU box graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_gpu_hover(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, w: usize, col: usize, label: &str, src: &dyn Src) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let v = src.at(n, idx).map(f64::from);
    let vs = fmt_pct_opt(v);
    let lbl = sf!(16, "{label} ");
    let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
    let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, cx.pct_style(v))];
    draw_hover_tag(cx, s, r, cx.th.cpu_box, &[&full, &comp], 0, 8);
}

/// Draw the hover readout for the stacked Memory graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_mem_stacked_hover(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, w: usize, col: usize, srcs: [&dyn Src; 4], total: f64) {
    let fallback_ram = pick(st, &st.h_ram, &st.z.ram[..st.z.n]);
    let (n, idx) = col_sample_idx(&[srcs[0], srcs[1], srcs[2], srcs[3], &fallback_ram], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let vals = [srcs[0].at(n, idx), srcs[1].at(n, idx), srcs[2].at(n, idx), srcs[3].at(n, idx)];
    let any_part = vals.iter().any(Option::is_some);
    let inks = mem_inks(cx);
    if any_part {
        let used = vals[0].unwrap_or(0.0) as f64 + vals[1].unwrap_or(0.0) as f64 + vals[2].unwrap_or(0.0) as f64;
        let pct = 100.0 * used / total.max(1.0);
        let used_s = sf!(32, "{} ({pct:.0}%)", cx.mib(used));
        let comp_used = sf!(24, "{} {pct:.0}%", cx.mib(used));
        if let Some(cache) = vals[3] {
            let cache_s = cx.mib(cache as f64);
            let full: [Seg; 7] = [
                (&t_full, cx.title_st()),
                (" · ", cx.gtext()),
                ("used ", st_(inks[0])),
                (&used_s, PLAIN),
                (" · ", cx.gtext()),
                ("cache ", st_(inks[3])),
                (&cache_s, PLAIN),
            ];
            let mid: [Seg; 7] = [
                (&t_comp, cx.title_st()),
                (" · ", cx.gtext()),
                ("used ", st_(inks[0])),
                (&used_s, PLAIN),
                (" · ", cx.gtext()),
                ("cache ", st_(inks[3])),
                (&cache_s, PLAIN),
            ];
            let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("used ", st_(inks[0])), (&comp_used, PLAIN)];
            draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 8);
        } else {
            let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("used ", st_(inks[0])), (&used_s, PLAIN)];
            let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&comp_used, PLAIN)];
            draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8);
        }
    } else if let Some(ram_pct) = fallback_ram.at(n, idx).map(f64::from) {
        let used_mib = total * ram_pct / 100.0;
        let used_s = sf!(32, "{} ({ram_pct:.0}%)", cx.mib(used_mib));
        let comp_s = sf!(16, "{ram_pct:.0}%");
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("used ", st_(inks[0])), (&used_s, PLAIN)];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&comp_s, cx.pct_style(Some(ram_pct)))];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8);
    } else {
        let full: [Seg; 3] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("-", cx.inactive())];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("-", cx.inactive())];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8);
    }
}

/// Draw the hover readout for a single split memory graph (`mem_graphs = "split"`).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_mem_split_hover(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, w: usize, col: usize, label: &str, src: &dyn Src, total: f64) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let lbl = sf!(24, "{label} ");
    if let Some(v) = src.at(n, idx).map(f64::from) {
        let pct = 100.0 * v / total.max(1.0);
        let vs = sf!(32, "{} ({pct:.0}%)", cx.mib(v));
        let vc = cx.mib(v);
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(Some(pct)))];
        let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(Some(pct)))];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vc, PLAIN)];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 8);
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), ("-", cx.inactive())];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("-", cx.inactive())];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8);
    }
}

/// Draw the hover readout for the Memory pressure / PSI stall timeline graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_mem_press_hover(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, w: usize, col: usize, label: &str, src: &dyn Src) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let v = src.at(n, idx).map(f64::from);
    let vs = fmt_pct_opt(v);
    let lbl = sf!(24, "{label} ");
    let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
    let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, cx.pct_style(v))];
    draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8);
}

/// Draw the hover readout for the Network mirrored download/upload graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_net_hover(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, w: usize, col: usize, rx_src: &dyn Src, tx_src: &dyn Src) {
    let (n, idx) = col_sample_idx(&[rx_src, tx_src], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let rx = rx_src.at(n, idx).map(f64::from);
    let tx = tx_src.at(n, idx).map(f64::from);
    let rx_s = rx.map_or(sf!(24, "-"), |v| cx.rate(v));
    let tx_s = tx.map_or(sf!(24, "-"), |v| cx.rate(v));
    let rx_c = rx.map_or(sf!(24, "-"), |v| cx.human(v, ""));
    let tx_c = tx.map_or(sf!(24, "-"), |v| cx.human(v, ""));
    let dn_st = st_(cx.th.download.e);
    let up_st = st_(cx.th.upload.e);
    let full: [Seg; 7] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("▼", dn_st), (&rx_s, PLAIN), (" ", cx.gtext()), ("▲", up_st), (&tx_s, PLAIN)];
    let mid: [Seg; 7] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), ("▼", dn_st), (&rx_s, PLAIN), (" ", cx.gtext()), ("▲", up_st), (&tx_s, PLAIN)];
    let comp: [Seg; 7] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("▼", dn_st), (&rx_c, PLAIN), (" ", cx.gtext()), ("▲", up_st), (&tx_c, PLAIN)];
    draw_hover_tag(cx, s, r, cx.th.net_box, &[&full, &mid, &comp], 0, 8);
}

/// Draw the hover readout for the Disks mirrored Read/Write graph (`I` mode).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_disk_io_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    label: &str,
    rd_src: &dyn Src,
    wr_src: &dyn Src,
    util_src: &dyn Src,
) {
    let (n, idx) = col_sample_idx(&[rd_src, wr_src, util_src], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let rd = rd_src.at(n, idx).map(f64::from);
    let wr = wr_src.at(n, idx).map(f64::from);
    let util = util_src.at(n, idx).map(f64::from);
    let rd_s = rd.map_or(sf!(24, "-"), |v| cx.rate(v));
    let wr_s = wr.map_or(sf!(24, "-"), |v| cx.rate(v));
    let rd_c = rd.map_or(sf!(24, "-"), |v| cx.human(v, ""));
    let wr_c = wr.map_or(sf!(24, "-"), |v| cx.human(v, ""));
    let u_s = util.map_or(sf!(12, ""), |u| sf!(12, " {u:.0}%"));
    let lbl = sf!(24, "{label} ");
    let r_st = st_(cx.th.available.e);
    let w_st = st_(cx.th.used.e);
    let full: [Seg; 9] = [
        (&t_full, cx.title_st()),
        (" · ", cx.gtext()),
        (&lbl, cx.title_st()),
        ("▲", r_st),
        (&rd_s, PLAIN),
        (" ", cx.gtext()),
        ("▼", w_st),
        (&wr_s, PLAIN),
        (&u_s, cx.pct_style(util)),
    ];
    let mid: [Seg; 8] =
        [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&lbl, cx.title_st()), ("▲", r_st), (&rd_s, PLAIN), (" ", cx.gtext()), ("▼", w_st), (&wr_s, PLAIN)];
    let comp: [Seg; 7] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("▲", r_st), (&rd_c, PLAIN), (" ", cx.gtext()), ("▼", w_st), (&wr_c, PLAIN)];
    draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 10);
}

/// Draw the hover readout for a Disks `IO%` sparkline (default mode).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_disk_util_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    label: &str,
    util_src: &dyn Src,
    rd_src: Option<&dyn Src>,
    wr_src: Option<&dyn Src>,
) {
    let (n, idx) = col_sample_idx(&[util_src], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let u = util_src.at(n, idx).map(f64::from);
    let us = fmt_pct_opt(u);
    let lbl = sf!(24, "{label} IO ");
    let rd = rd_src.and_then(|s| s.at(n, idx)).map(f64::from);
    let wr = wr_src.and_then(|s| s.at(n, idx)).map(f64::from);
    if rd.is_some() || wr.is_some() {
        let rd_s = rd.map_or(sf!(24, "-"), |v| cx.human(v, "/s"));
        let wr_s = wr.map_or(sf!(24, "-"), |v| cx.human(v, "/s"));
        let r_st = st_(cx.th.available.e);
        let w_st = st_(cx.th.used.e);
        let full: [Seg; 9] = [
            (&t_full, cx.title_st()),
            (" · ", cx.gtext()),
            (&lbl, PLAIN),
            (&us, cx.pct_style(u)),
            (" ", cx.gtext()),
            ("▲", r_st),
            (&rd_s, PLAIN),
            (" ▼", w_st),
            (&wr_s, PLAIN),
        ];
        let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&us, cx.pct_style(u))];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("IO ", PLAIN), (&us, cx.pct_style(u))];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 10);
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&us, cx.pct_style(u))];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("IO ", PLAIN), (&us, cx.pct_style(u))];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 10);
    }
}

/// Draw the hover readout for the Power total watts graph (+ per-part breakdown).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_power_hover(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, w: usize, col: usize, total_src: &dyn Src) {
    let (n, idx) = col_sample_idx(&[total_src], w, col, cx.o.graph_symbol);
    let t_full = sample_time_label(st, cx, n, idx, false);
    let t_comp = sample_time_label(st, cx, n, idx, true);
    let hist_pw = st.power(&|name| track(st, name).at(n, idx).map(f64::from));
    let tot = total_src.at(n, idx).map(f64::from).or(hist_pw.total);
    let tot_s = tot.map_or(sf!(16, "-"), watts_str);

    // Format up to 3 non-empty power parts (e.g. "CPU 22W GPU 15W") when tracked.
    let mut parts_buf = crate::tui::SBuf::<64>::new();
    let mut shown = 0usize;
    for pt in &hist_pw.parts {
        if shown >= 3 {
            break;
        }
        if let Some(w_val) = pt.w {
            if shown > 0 {
                let _ = write!(parts_buf, " ");
            }
            let _ = write!(parts_buf, "{} {}", pt.label, watts_str(w_val));
            shown += 1;
        }
    }
    let pcol = cx.pwr_box_ink();
    if !parts_buf.is_empty() {
        let full: [Seg; 6] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD), (" · ", cx.gtext()), (&parts_buf, PLAIN)];
        let mid: [Seg; 6] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD), (" · ", cx.gtext()), (&parts_buf, PLAIN)];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD)];
        draw_hover_tag(cx, s, r, pcol, &[&full, &mid, &comp], 0, 10);
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD)];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD)];
        draw_hover_tag(cx, s, r, pcol, &[&full, &comp], 0, 10);
    }
}

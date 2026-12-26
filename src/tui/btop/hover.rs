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

/// Bucket range `[lo..hi)` of `st.z` covered by screen subcolumn `(n, idx)`.
fn zoom_bucket_range(st: &State, n: usize, idx: usize) -> Option<(usize, usize)> {
    if !st.zoomed() || st.z.n == 0 || n == 0 {
        return None;
    }
    let z_len = st.z.n;
    let lo = idx * z_len / n;
    let hi = (lo + 1).max((idx + 1) * z_len / n).min(z_len);
    (lo < hi).then_some((lo, hi))
}

/// When zoomed, select the exact underlying history bucket `k` in `[lo..hi)`
/// that produced the peak displayed value across `srcs` (checking `srcs[0]`
/// first, then fallbacks if it is all gaps).
pub(crate) fn zoom_bucket_at(st: &State, srcs: &[&dyn Src], n: usize, idx: usize) -> Option<usize> {
    let (lo, hi) = zoom_bucket_range(st, n, idx)?;
    for src in srcs {
        let mut best: Option<(usize, f32)> = None;
        for k in lo..hi {
            if let Some(v) = src.zoom_at(k)
                && best.is_none_or(|(_, bv)| v > bv)
            {
                best = Some((k, v));
            }
        }
        if let Some((k, _)) = best {
            return Some(k);
        }
    }
    None
}

/// When zoomed, select the underlying bucket maximizing the sum of `srcs`
/// (used for stacked memory graphs so all segments and timestamp share one bucket).
fn zoom_bucket_sum(st: &State, srcs: &[&dyn Src], fallback: &dyn Src, n: usize, idx: usize) -> Option<usize> {
    let (lo, hi) = zoom_bucket_range(st, n, idx)?;
    let mut best: Option<(usize, f64)> = None;
    for k in lo..hi {
        let mut any = false;
        let mut sum = 0.0;
        for src in srcs {
            if let Some(v) = src.zoom_at(k) {
                any = true;
                sum += f64::from(v);
            }
        }
        if any && best.is_none_or(|(_, bv)| sum > bv) {
            best = Some((k, sum));
        }
    }
    if let Some((k, _)) = best {
        return Some(k);
    }
    zoom_bucket_at(st, &[fallback], n, idx)
}

#[inline]
fn read_src(src: &dyn Src, n: usize, idx: usize, z_bucket: Option<usize>) -> Option<f64> {
    match z_bucket {
        Some(k) => src.zoom_at(k).map(f64::from),
        None => src.at(n, idx).map(f64::from),
    }
}

/// Format a live timestamp/age label for sample `idx` of `n` (`0 = oldest`,
/// `n - 1 = newest`) given the host's newest timestamp `last_t` (Unix seconds,
/// `0` if unknown) and sample interval `interval_ms`.
///
/// The absolute clock time stays anchored to `last_t` minus the ring offset
/// while the relative age also includes any staleness elapsed since `last_t`
/// (so cached, disconnected, or collector-copy hosts are never mislabelled `"now"`).
pub(crate) fn live_time_label(last_t: i64, interval_ms: u64, n: usize, idx: usize, compact: bool) -> crate::tui::SBuf<32> {
    let steps_ago = n.saturating_sub(1).saturating_sub(idx);
    let ring_age_ms = (steps_ago as u64).saturating_mul(interval_ms.max(1));
    if last_t > 0 {
        let sample_t = last_t.saturating_sub(((ring_age_ms + 500) / 1000) as i64);
        let tm = sys::local_tm(sample_t);
        let stale_ms = ((sys::now() - last_t).max(0) as u64).saturating_mul(1000);
        let display_age_ms = ring_age_ms.saturating_add(stale_ms);
        let rel = if display_age_ms < 1000 { sf!(24, "now") } else { crate::tui::live_span_str(display_age_ms) };
        if compact {
            return if display_age_ms < 1000 { sf!(32, "now") } else { sf!(32, "-{rel}") };
        }
        return if display_age_ms < 1000 {
            sf!(32, "{:02}:{:02}:{:02} now", tm.hour, tm.min, tm.sec)
        } else {
            sf!(32, "{:02}:{:02}:{:02} -{rel}", tm.hour, tm.min, tm.sec)
        };
    }
    let rel = if ring_age_ms < 500 { sf!(24, "now") } else { crate::tui::live_span_str(ring_age_ms) };
    if ring_age_ms < 500 {
        sf!(32, "now")
    } else if compact {
        sf!(32, "-{rel}")
    } else {
        sf!(32, "{rel} ago")
    }
}

/// Timestamp or relative age for sample `idx` of `n` (`0 = oldest`, `n - 1 = newest`),
/// anchored to `z_bucket` when a specific zoomed source bucket was selected.
pub(crate) fn sample_time_label(st: &State, cx: &Ctx, n: usize, idx: usize, z_bucket: Option<usize>, compact: bool) -> crate::tui::SBuf<32> {
    if st.zoomed() {
        let span = (st.z.end - st.z.start).max(0);
        let (denom, num_idx) = match z_bucket {
            Some(k) if st.z.n > 0 => (st.z.n, k),
            _ => (n, idx),
        };
        let t = if denom <= 1 { st.z.end } else { st.z.start + (span as i128 * (2 * num_idx as i128 + 1) / (2 * denom as i128)) as i64 };
        let tm = sys::local_tm(t);
        if span > 40 * 86400 {
            return if compact { sf!(32, "{:02}-{:02}", tm.mon, tm.mday) } else { sf!(32, "{:04}-{:02}-{:02}", tm.year, tm.mon, tm.mday) };
        }
        if span > 2 * 3600 {
            return if compact { sf!(32, "{:02}:{:02}", tm.hour, tm.min) } else { sf!(32, "{:02}-{:02} {:02}:{:02}", tm.mon, tm.mday, tm.hour, tm.min) };
        }
        return if compact { sf!(32, "{:02}:{:02}", tm.hour, tm.min) } else { sf!(32, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec) };
    }
    live_time_label(st.last_t, live_interval_ms(st, cx), n, idx, compact)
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
/// Accounts for the visible viewport (`graphs.dy..graphs.dy+graphs.clip_h`) so
/// scrolled pages keep the readout visible inside the cropped window, and
/// removes any overwritten hit targets when clearing bare-mode header tags.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_hover_tag<'a>(
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    col: Ink,
    tiers: &[&[Seg<'a>]],
    bottom_left_keep: usize,
    bare_left_keep: usize,
    hits: Option<&mut Hits>,
    graphs: Option<&GraphZones>,
) {
    if r.w < 8 || r.h < 2 || tiers.is_empty() {
        return;
    }
    let (vis_top, vis_bot) = match graphs {
        Some(gz) => (gz.dy, gz.dy.saturating_add(gz.clip_h).min(s.h)),
        None => (0, s.h),
    };
    let box_vis_top = r.y.max(vis_top);
    let box_vis_bot = (r.y + r.h).min(vis_bot);
    if box_vis_bot <= box_vis_top {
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
        let on_top_border = r.y >= vis_top && r.y < vis_bot;
        let y = if on_top_border { 0 } else { box_vis_top - r.y };
        let keep = if on_top_border { bare_left_keep.max(8) } else { 1 };
        let avail = r.w.saturating_sub(keep + 2);
        if avail < 6 {
            return;
        }
        let end = r.w - 1;
        if on_top_border {
            clear_border_span(cx, s, r, keep, end, 0, col);
            if let Some(ht) = hits {
                ht.clear_row_span(r.y, r.x + keep, r.x + end);
            }
        }
        if let Some(ti) = fit_tier(avail) {
            let n = build(tiers[ti], &mut buf);
            tag_r(cx, s, r, end, y, col, &buf[..n], false);
        } else {
            let max_txt = avail.saturating_sub(2 + ulen(pfx));
            if max_txt >= 2 {
                let fb = fallback_plain(tiers[tiers.len() - 1], max_txt);
                tag_r(cx, s, r, end, y, col, &[pfx_seg, (&fb, cx.title_st())], false);
            }
        }
        return;
    }

    let bot_abs = r.y + r.h - 1;
    let on_bottom_border = bot_abs >= vis_top && bot_abs < vis_bot;
    let y = if on_bottom_border { r.h - 1 } else { (box_vis_bot - 1) - r.y };
    // If a left-side bottom tag (e.g. zoom window range) is present and both fit side by side,
    // keep it on the left and right-align the hover readout.
    if on_bottom_border && bottom_left_keep > 0 {
        let right_avail = r.w.saturating_sub(2 + bottom_left_keep + 2);
        if let Some(ti) = fit_tier(right_avail) {
            let n = build(tiers[ti], &mut buf);
            tag_r(cx, s, r, r.w - 1, y, col, &buf[..n], true);
            return;
        }
    }

    if on_bottom_border {
        clear_border_span(cx, s, r, 1, r.w - 1, y, col);
    }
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

/// Draw a tiered hover readout inline inside a 1-row region `[x..x+avail)` on
/// row `y`, optionally right-aligned (used for unboxed views such as Fleet
/// table's `cpu history` header and Ticker mode's top row). Never clips.
pub(crate) fn draw_hover_inline<'a>(cx: &Ctx, s: &mut Screen, x: usize, y: usize, avail: usize, right_align: bool, tiers: &[&[Seg<'a>]]) {
    if y >= s.h || avail < 4 || tiers.is_empty() {
        return;
    }
    let avail = avail.min(s.w.saturating_sub(x));
    if avail < 4 {
        return;
    }
    let pfx: &str = if cx.o.graph_symbol == graph::Symbol::Tty { "| " } else { "┆ " };
    let pfx_w = ulen(pfx);
    let pfx_seg: Seg<'a> = (pfx, cx.hi_st());
    let seg_w = |segs: &[Seg<'a>]| pfx_w + segs.iter().map(|(t, _)| ulen(t)).sum::<usize>();

    s.repeat(x, y, ' ', avail, PLAIN);
    if let Some(segs) = tiers.iter().copied().find(|segs| seg_w(segs) <= avail) {
        let total = seg_w(segs);
        let mut cx0 = if right_align { x + avail - total } else { x };
        cx0 += s.text(cx0, y, pfx_seg.0, pfx_seg.1, x + avail - cx0);
        for &(t, st) in segs {
            cx0 += s.text(cx0, y, t, st, x + avail - cx0);
        }
    } else {
        let max_txt = avail.saturating_sub(pfx_w);
        if max_txt >= 2 {
            let fb = fallback_plain(tiers[tiers.len() - 1], max_txt);
            let total = pfx_w + ulen(&fb);
            let mut cx0 = if right_align { x + avail - total } else { x };
            cx0 += s.text(cx0, y, pfx_seg.0, pfx_seg.1, x + avail - cx0);
            s.text(cx0, y, &fb, cx.title_st(), x + avail - cx0);
        }
    }
}

/// Where a sparkline hover readout is rendered: in an enclosing box border,
/// or inline in an unboxed row (e.g. Ticker mode row 0).
#[derive(Clone, Copy)]
pub(super) enum HoverTarget {
    Box { r: Rect, col: Ink, bottom_left_keep: usize, bare_left_keep: usize },
    Inline { x: usize, y: usize, avail: usize, right_align: bool },
}

fn draw_hover_at<'a>(cx: &Ctx, s: &mut Screen, target: HoverTarget, tiers: &[&[Seg<'a>]], hits: Option<&mut Hits>, graphs: Option<&GraphZones>) {
    match target {
        HoverTarget::Box { r, col, bottom_left_keep, bare_left_keep } => {
            draw_hover_tag(cx, s, r, col, tiers, bottom_left_keep, bare_left_keep, hits, graphs);
        }
        HoverTarget::Inline { x, y, avail, right_align } => {
            draw_hover_inline(cx, s, x, y, avail, right_align, tiers);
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
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = match dn {
        Some((_, dn_src)) => col_sample_idx(&[up_src, dn_src], w, col, cx.o.graph_symbol),
        None => col_sample_idx(&[up_src], w, col, cx.o.graph_symbol),
    };
    let z_bucket = match dn {
        Some((_, dn_src)) => zoom_bucket_at(st, &[up_src, dn_src], n, idx),
        None => zoom_bucket_at(st, &[up_src], n, idx),
    };
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let up_v = read_src(up_src, n, idx, z_bucket);
    let up_s = fmt_pct_opt(up_v);
    let up_st = cx.pct_style(up_v);
    let up_tag = sf!(16, "{up_lbl} ");
    let th = cx.th;

    if let Some((dn_lbl, dn_src)) = dn {
        let dn_v = read_src(dn_src, n, idx, z_bucket);
        let dn_s = fmt_pct_opt(dn_v);
        let dn_st = cx.pct_style(dn_v);
        let dn_tag = sf!(16, "{dn_lbl} ");
        let full: [Seg; 7] =
            [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st), (" · ", cx.gtext()), (&dn_tag, PLAIN), (&dn_s, dn_st)];
        let mid: [Seg; 7] =
            [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st), (" · ", cx.gtext()), (&dn_tag, PLAIN), (&dn_s, dn_st)];
        let comp: [Seg; 6] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st), (" ", cx.gtext()), (&dn_s, dn_st)];
        draw_hover_tag(cx, s, r, th.cpu_box, &[&full, &mid, &comp], bottom_left_keep, 9, Some(hits), Some(graphs));
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st)];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&up_s, up_st)];
        draw_hover_tag(cx, s, r, th.cpu_box, &[&full, &comp], bottom_left_keep, 9, Some(hits), Some(graphs));
    }
}

/// Draw the hover readout for a dedicated GPU box graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_gpu_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    label: &str,
    src: &dyn Src,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let v = read_src(src, n, idx, z_bucket);
    let vs = fmt_pct_opt(v);
    let lbl = sf!(16, "{label} ");
    let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
    let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, cx.pct_style(v))];
    draw_hover_tag(cx, s, r, cx.th.cpu_box, &[&full, &comp], 0, 8, Some(hits), Some(graphs));
}

/// Draw the hover readout for the stacked Memory graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_mem_stacked_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    srcs: [&dyn Src; 4],
    total: f64,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let fallback_ram = pick(st, &st.h_ram, &st.z.ram[..st.z.n]);
    let (n, idx) = col_sample_idx(&[srcs[0], srcs[1], srcs[2], srcs[3], &fallback_ram], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_sum(st, &srcs, &fallback_ram, n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let vals =
        [read_src(srcs[0], n, idx, z_bucket), read_src(srcs[1], n, idx, z_bucket), read_src(srcs[2], n, idx, z_bucket), read_src(srcs[3], n, idx, z_bucket)];
    let any_part = vals.iter().any(Option::is_some);
    let inks = mem_inks(cx);
    if any_part {
        let used = vals[0].unwrap_or(0.0) + vals[1].unwrap_or(0.0) + vals[2].unwrap_or(0.0);
        let pct = 100.0 * used / total.max(1.0);
        let used_s = sf!(32, "{} ({pct:.0}%)", cx.mib(used));
        let comp_used = sf!(24, "{} {pct:.0}%", cx.mib(used));
        if let Some(cache) = vals[3] {
            let cache_s = cx.mib(cache);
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
            draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 8, Some(hits), Some(graphs));
        } else {
            let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("used ", st_(inks[0])), (&used_s, PLAIN)];
            let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&comp_used, PLAIN)];
            draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8, Some(hits), Some(graphs));
        }
    } else if let Some(ram_pct) = read_src(&fallback_ram, n, idx, z_bucket) {
        let used_mib = total * ram_pct / 100.0;
        let used_s = sf!(32, "{} ({ram_pct:.0}%)", cx.mib(used_mib));
        let comp_s = sf!(16, "{ram_pct:.0}%");
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("used ", st_(inks[0])), (&used_s, PLAIN)];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&comp_s, cx.pct_style(Some(ram_pct)))];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8, Some(hits), Some(graphs));
    } else {
        let full: [Seg; 3] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("-", cx.inactive())];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("-", cx.inactive())];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8, Some(hits), Some(graphs));
    }
}

/// Draw the hover readout for a single split memory graph (`mem_graphs = "split"`).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_mem_split_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    label: &str,
    src: &dyn Src,
    total: f64,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let lbl = sf!(24, "{label} ");
    if let Some(v) = read_src(src, n, idx, z_bucket) {
        let pct = 100.0 * v / total.max(1.0);
        let vs = sf!(32, "{} ({pct:.0}%)", cx.mib(v));
        let vc = cx.mib(v);
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(Some(pct)))];
        let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(Some(pct)))];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vc, PLAIN)];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 8, Some(hits), Some(graphs));
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), ("-", cx.inactive())];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("-", cx.inactive())];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8, Some(hits), Some(graphs));
    }
}

/// Draw the hover readout for the Memory pressure / PSI stall timeline graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_mem_press_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    label: &str,
    src: &dyn Src,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let v = read_src(src, n, idx, z_bucket);
    let vs = fmt_pct_opt(v);
    let lbl = sf!(24, "{label} ");
    let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
    let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, cx.pct_style(v))];
    draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 8, Some(hits), Some(graphs));
}

/// Draw the hover readout for the Network mirrored download/upload graph.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_net_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    rx_src: &dyn Src,
    tx_src: &dyn Src,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[rx_src, tx_src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[rx_src, tx_src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let rx = read_src(rx_src, n, idx, z_bucket);
    let tx = read_src(tx_src, n, idx, z_bucket);
    let rx_s = rx.map_or_else(|| sf!(24, "-"), |v| cx.rate(v));
    let tx_s = tx.map_or_else(|| sf!(24, "-"), |v| cx.rate(v));
    let rx_c = rx.map_or_else(|| sf!(24, "-"), |v| cx.human(v, ""));
    let tx_c = tx.map_or_else(|| sf!(24, "-"), |v| cx.human(v, ""));
    let dn_st = st_(cx.th.download.e);
    let up_st = st_(cx.th.upload.e);
    let full: [Seg; 7] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("▼", dn_st), (&rx_s, PLAIN), (" ", cx.gtext()), ("▲", up_st), (&tx_s, PLAIN)];
    let mid: [Seg; 7] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), ("▼", dn_st), (&rx_s, PLAIN), (" ", cx.gtext()), ("▲", up_st), (&tx_s, PLAIN)];
    let comp: [Seg; 7] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("▼", dn_st), (&rx_c, PLAIN), (" ", cx.gtext()), ("▲", up_st), (&tx_c, PLAIN)];
    draw_hover_tag(cx, s, r, cx.th.net_box, &[&full, &mid, &comp], 0, 8, Some(hits), Some(graphs));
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
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[rd_src, wr_src, util_src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[rd_src, wr_src, util_src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let rd = read_src(rd_src, n, idx, z_bucket);
    let wr = read_src(wr_src, n, idx, z_bucket);
    let util = read_src(util_src, n, idx, z_bucket);
    let rd_s = rd.map_or_else(|| sf!(24, "-"), |v| cx.rate(v));
    let wr_s = wr.map_or_else(|| sf!(24, "-"), |v| cx.rate(v));
    let rd_c = rd.map_or_else(|| sf!(24, "-"), |v| cx.human(v, ""));
    let wr_c = wr.map_or_else(|| sf!(24, "-"), |v| cx.human(v, ""));
    let u_s = util.map_or_else(|| sf!(12, ""), |u| sf!(12, " {u:.0}%"));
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
    draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 10, Some(hits), Some(graphs));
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
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[util_src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[util_src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let u = read_src(util_src, n, idx, z_bucket);
    let us = fmt_pct_opt(u);
    let lbl = sf!(24, "{label} IO ");
    let rd = rd_src.and_then(|s| read_src(s, n, idx, z_bucket));
    let wr = wr_src.and_then(|s| read_src(s, n, idx, z_bucket));
    if rd.is_some() || wr.is_some() {
        let rd_s = rd.map_or_else(|| sf!(24, "-"), |v| cx.human(v, "/s"));
        let wr_s = wr.map_or_else(|| sf!(24, "-"), |v| cx.human(v, "/s"));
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
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &mid, &comp], 0, 10, Some(hits), Some(graphs));
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&us, cx.pct_style(u))];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("IO ", PLAIN), (&us, cx.pct_style(u))];
        draw_hover_tag(cx, s, r, cx.th.mem_box, &[&full, &comp], 0, 10, Some(hits), Some(graphs));
    }
}

/// Draw the hover readout for the Power total watts graph (+ per-part breakdown).
///
/// In zoomed mode, selects the exact underlying bucket `k` that produced the
/// displayed peak total and reads every power component from that same bucket
/// so the breakdown is always physically consistent with the total.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_power_hover(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, w: usize, col: usize, total_src: &dyn Src, hits: &mut Hits, graphs: &GraphZones) {
    let (n, idx) = col_sample_idx(&[total_src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[total_src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let hist_pw = st.power(&|name| {
        if name == "cpu" { read_src(&pick(st, &st.h_cpu, &st.z.cpu[..st.z.n]), n, idx, z_bucket) } else { read_src(&track(st, name), n, idx, z_bucket) }
    });
    let tot = read_src(total_src, n, idx, z_bucket).or(hist_pw.total);
    let tot_s =
        tot.map_or_else(|| sf!(16, "-"), |w| if hist_pw.label == "charging" { sf!(16, "+{}", watts_str(w)) } else { watts_est_str(w, hist_pw.estimated) });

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
            let _ = write!(parts_buf, "{} {}", pt.label, watts_est_str(w_val, hist_pw.estimated));
            shown += 1;
        }
    }
    let pcol = cx.pwr_box_ink();
    if !parts_buf.is_empty() {
        let full: [Seg; 6] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD), (" · ", cx.gtext()), (&parts_buf, PLAIN)];
        let mid: [Seg; 6] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD), (" · ", cx.gtext()), (&parts_buf, PLAIN)];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD)];
        draw_hover_tag(cx, s, r, pcol, &[&full, &mid, &comp], 0, 10, Some(hits), Some(graphs));
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD)];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("↯", cx.warn_st()), (&tot_s, BOLD)];
        draw_hover_tag(cx, s, r, pcol, &[&full, &comp], 0, 10, Some(hits), Some(graphs));
    }
}

/// Draw the hover readout for a temperature sparkline (`t.cpu`, `t.c.{i}`, or `{gpu}.t`).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_temp_spark_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    target: HoverTarget,
    w: usize,
    col: usize,
    label: &str,
    src: &dyn Src,
    hits: Option<&mut Hits>,
    graphs: Option<&GraphZones>,
) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let v = read_src(src, n, idx, z_bucket);
    let (vs, vst) = match v {
        Some(c) => (cx.temp(c), cx.temp_style(c)),
        None => (sf!(16, "-"), cx.inactive()),
    };
    let lbl = sf!(24, "{label} ");
    let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, vst)];
    let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, vst)];
    let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, vst)];
    draw_hover_at(cx, s, target, &[&full, &mid, &comp], hits, graphs);
}

/// Draw the hover readout for a per-core CPU% sparkline (`c.{core_i}`), also showing
/// that core's temperature at the same sample when tracked.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_core_cpu_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    core_lbl: &str,
    src: &dyn Src,
    temp_src: Option<&dyn Src>,
    bottom_left_keep: usize,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let v = read_src(src, n, idx, z_bucket);
    let vs = fmt_pct_opt(v);
    let lbl = sf!(16, "{core_lbl} ");
    if let Some(c) = temp_src.and_then(|ts| read_src(ts, n, idx, z_bucket)) {
        let ts = cx.temp(c);
        let tst = cx.temp_style(c);
        let full: [Seg; 6] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v)), (" · ", cx.gtext()), (&ts, tst)];
        let mid: [Seg; 6] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v)), (" · ", cx.gtext()), (&ts, tst)];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
        draw_hover_tag(cx, s, r, cx.th.cpu_box, &[&full, &mid, &comp], bottom_left_keep, 9, Some(hits), Some(graphs));
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
        let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
        let tiny: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, cx.pct_style(v))];
        draw_hover_tag(cx, s, r, cx.th.cpu_box, &[&full, &comp, &tiny], bottom_left_keep, 9, Some(hits), Some(graphs));
    }
}

/// Draw the hover readout for a GPU row utilization sparkline (`gpu_line`).
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_gpu_util_spark_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    target: HoverTarget,
    w: usize,
    col: usize,
    label: &str,
    src: &dyn Src,
    hits: Option<&mut Hits>,
    graphs: Option<&GraphZones>,
) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let v = read_src(src, n, idx, z_bucket);
    let vs = fmt_pct_opt(v);
    let lbl = sf!(16, "{label} ");
    let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
    let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&lbl, PLAIN), (&vs, cx.pct_style(v))];
    let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, cx.pct_style(v))];
    draw_hover_at(cx, s, target, &[&full, &mid, &comp], hits, graphs);
}

/// Draw the hover readout for a dedicated GPU box VRAM / memory history sparkline.
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_gpu_mem_hover(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    w: usize,
    col: usize,
    gpu_label: &str,
    mem_label: &str,
    src: &dyn Src,
    total_mib: f64,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let (n, idx) = col_sample_idx(&[src], w, col, cx.o.graph_symbol);
    let z_bucket = zoom_bucket_at(st, &[src], n, idx);
    let t_full = sample_time_label(st, cx, n, idx, z_bucket, false);
    let t_comp = sample_time_label(st, cx, n, idx, z_bucket, true);
    let full_lbl = sf!(24, "{gpu_label} {mem_label} ");
    let short_lbl = sf!(16, "{mem_label} ");
    if let Some(v) = read_src(src, n, idx, z_bucket) {
        let pct = 100.0 * v / total_mib.max(1.0);
        let vs = sf!(32, "{} ({pct:.0}%)", cx.mib(v));
        let vc = cx.mib(v);
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&full_lbl, PLAIN), (&vs, cx.pct_style(Some(pct)))];
        let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&short_lbl, PLAIN), (&vs, cx.pct_style(Some(pct)))];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vc, PLAIN)];
        draw_hover_tag(cx, s, r, cx.th.cpu_box, &[&full, &mid, &comp], 0, 8, Some(hits), Some(graphs));
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&full_lbl, PLAIN), ("-", cx.inactive())];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("-", cx.inactive())];
        draw_hover_tag(cx, s, r, cx.th.cpu_box, &[&full, &comp], 0, 8, Some(hits), Some(graphs));
    }
}

/// Draw the hover readout for the Process detail panel's per-process CPU% sparkline
/// using the hovered sample's own recorded Unix timestamp `sample_ts`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_proc_hist_hover(
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    sample_ts: i64,
    cpu_pct: f64,
    bottom_left_keep: usize,
    hits: &mut Hits,
    graphs: &GraphZones,
) {
    let t_full = live_time_label(sample_ts, 1000, 1, 0, false);
    let t_comp = live_time_label(sample_ts, 1000, 1, 0, true);
    let vs = sf!(16, "{cpu_pct:.1}%");
    let vst = cx.pct_style(Some(cpu_pct.min(100.0)));
    let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("CPU ", PLAIN), (&vs, vst)];
    let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), ("CPU ", PLAIN), (&vs, vst)];
    let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, vst)];
    draw_hover_tag(cx, s, r, cx.th.proc_box, &[&full, &mid, &comp], bottom_left_keep, 10, Some(hits), Some(graphs));
}

/// Draw the hover readout for a Fleet host card graph or sparkline (CPU,
/// mirrored CPU/GPU, collector copy CPU, or GPU meter-row sparkline).
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_fleet_card_hover(
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    box_col: Ink,
    w: usize,
    col: usize,
    last_t: i64,
    interval_ms: u64,
    up_lbl: &str,
    up_src: &dyn Src,
    dn: Option<(&str, &dyn Src)>,
    hits: Option<&mut Hits>,
    graphs: Option<&GraphZones>,
) {
    let (n, idx) = match dn {
        Some((_, dn_src)) => col_sample_idx(&[up_src, dn_src], w, col, cx.o.graph_symbol),
        None => col_sample_idx(&[up_src], w, col, cx.o.graph_symbol),
    };
    let t_full = live_time_label(last_t, interval_ms, n, idx, false);
    let t_comp = live_time_label(last_t, interval_ms, n, idx, true);
    let up_v = up_src.at(n, idx).map(f64::from);
    let up_s = fmt_pct_opt(up_v);
    let up_st = cx.pct_style(up_v);
    let up_tag = sf!(16, "{up_lbl} ");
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
        let tiny: [Seg; 5] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&up_s, up_st), ("/", cx.gtext()), (&dn_s, dn_st)];
        draw_hover_tag(cx, s, r, box_col, &[&full, &mid, &comp, &tiny], 0, 8, hits, graphs);
    } else {
        let full: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st)];
        let mid: [Seg; 4] = [(&t_comp, cx.title_st()), (" · ", cx.gtext()), (&up_tag, PLAIN), (&up_s, up_st)];
        let comp: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&up_s, up_st)];
        draw_hover_tag(cx, s, r, box_col, &[&full, &mid, &comp], 0, 8, hits, graphs);
    }
}

/// Draw the hover readout for a Fleet table CPU history sparkline in row 0
/// above the `cpu history` column (`[x..x+avail)`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_fleet_table_hover(
    cx: &Ctx,
    s: &mut Screen,
    x: usize,
    avail: usize,
    sw: usize,
    col: usize,
    host_label: &str,
    last_t: i64,
    interval_ms: u64,
    src: &dyn Src,
) {
    let (n, idx) = col_sample_idx(&[src], sw, col, cx.o.graph_symbol);
    let t_full = live_time_label(last_t, interval_ms, n, idx, false);
    let t_comp = live_time_label(last_t, interval_ms, n, idx, true);
    let v = src.at(n, idx).map(f64::from);
    let vs = fmt_pct_opt(v);
    let vst = cx.pct_style(v);
    let full: [Seg; 6] = [(host_label, cx.title_st()), (" · ", cx.gtext()), (&t_full, cx.title_st()), (" · ", cx.gtext()), ("CPU ", PLAIN), (&vs, vst)];
    let mid: [Seg; 4] = [(&t_full, cx.title_st()), (" · ", cx.gtext()), ("CPU ", PLAIN), (&vs, vst)];
    let comp: [Seg; 4] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), ("CPU ", PLAIN), (&vs, vst)];
    let tiny: [Seg; 3] = [(&t_comp, cx.title_st()), (" ", cx.gtext()), (&vs, vst)];
    draw_hover_inline(cx, s, x, 0, avail, false, &[&full, &mid, &comp, &tiny]);
}

use super::*;

pub(super) struct CardLayout {
    pub(super) ram_on: bool,
    pub(super) info_on: bool,
    pub(super) want_gpu: usize,
    pub(super) graph_h: usize,
    pub(super) graph_w: usize,
}

impl CardLayout {
    pub(super) fn for_live(h: &FHost, in_w: usize, in_h: usize, cx: &Ctx) -> Self {
        let d = &h.dir;
        let ng_all = gpus_of(&h.info).count();
        // rows by priority: CPU, RAM, info, first GPU, more GPUs
        let has_ram = d.has("mem.total");
        let mut left = in_h.saturating_sub(1); // cpu
        let ram_on = has_ram && left > 0;
        if ram_on {
            left -= 1;
        }
        let info_on = left > 0;
        if info_on {
            left -= 1;
        }
        let want_gpu = ng_all.min(MAX_GPU_ROWS).min(left);
        left -= want_gpu;
        let graph_h = if left >= 2 { left } else { 0 };
        let graph_w = if graph_h > 0 {
            in_w
        } else {
            let right = d.get("t.cpu").map_or_else(|| sf!(16, ""), |c| cx.temp(c));
            meter_row_spark_width(in_w, "CPU", &right)
        };
        CardLayout { ram_on, info_on, want_gpu, graph_h, graph_w }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn host_box(
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    h: &FHost,
    sibling: Option<&str>,
    meta: GroupMeta,
    picked: bool,
    hover: Option<GraphHover>,
    hits: Option<&mut Hits>,
    graphs: Option<&mut GraphZones>,
) -> Option<(usize, usize)> {
    if r.w < 4 || r.h < 2 {
        return None;
    }
    let mut alert_span: Option<(usize, usize)> = None;
    let col = if picked { cx.th.hi_fg } else { box_ink(cx, meta.color_slot) };
    btop::frame(cx, s, r, col);
    let in_ = cx.reg(r).sub(1, 1, r.w - 2, r.h - 2);
    let num = sf!(16, "{}{}", if picked { "▶" } else { "" }, SUPERSCRIPT.get(h.idx).copied().unwrap_or(""));
    let num: &str = &num;
    let full_name = h.label(cx.privacy);
    let num_w = ulen(num);
    // Reserve at most 12 columns for the left host tag when placing right-hand
    // tags (matching `cpu_box`), so long runner/FQDN hostnames truncate cleanly
    // rather than squeezing out `live <span...>`, battery, or power.
    let x = 2 + (2 + num_w + ulen(&full_name)).min(12);
    let (sl, warn) = state_label(h, sibling);
    let fresh_live = !warn && &*sl == "live";
    // beside the name: without the reason when that does not fit
    let sl_tag = if r.w >= x + ulen(&sl) + 4 { &*sl } else { sl.split(':').next().unwrap_or("") };
    let span_ms = h.card_span_ms(in_.r.w, in_.r.h, cx);
    // the last live values of a host shown from its copy are stale
    let live = h.have && !h.copy_shown();
    let pw = if live { crate::tui::power_badge(&power_of(&h.info, &|n| h.dir.get(n))) } else { None };
    let mut end = r.w - 1;
    // Place power first so narrow cards never crowd out power for a health tag;
    // the health tag falls back to its compact form and omits cleanly if tight.
    if let Some(txt) = pw
        && end > x + ulen(&txt) + 4
    {
        end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&txt, cx.warn_st())], false));
    }
    if let Some((badge, short)) = health_alert(h) {
        let pick = if end > x + ulen(badge) + 3 {
            Some(badge)
        } else if end > x + ulen(short) + 3 {
            Some(short)
        } else {
            None
        };
        if let Some(tag_txt) = pick {
            let tw = tag_r(cx, s, r, end, 0, col, &[(tag_txt, cx.warn_st())], false);
            end = end.saturating_sub(tw);
            if tw > 0 {
                alert_span = Some((r.x + end, tw));
            }
        }
    }
    // battery, as the host view shows it: BAT▼ 82% with a short meter
    if live && let Some(bp) = h.dir.get("batt") {
        let charging = h.dir.get("ac").unwrap_or(0.0) > 0.0;
        let sym = btop::batt_sym(bp, charging);
        let bt = sf!(24, "BAT{sym} {bp:.0}%");
        let bst = if bp < 20.0 && !charging { cx.warn_st() } else { cx.title_st() };
        let mw = 8;
        if end > x + ulen(&bt) + mw + 3 + 12 {
            let w = ulen(&bt) + 1 + mw + 2;
            let bx = end - w;
            tag(cx, s, r, bx, 0, col, &[(&bt, bst)], false);
            let mx = bx + 1 + ulen(&bt);
            // the meter sits inside the tag, before its closing corner
            s.put(r.x + mx, r.y, ' ', Style::PLAIN);
            graph::meter(s, r.x + mx + 1, r.y, mw, Some(bp), graph::MeterOpts { grad: cx.th.cpu, empty: cx.th.meter_bg, reverse: true });
            s.put(r.x + mx + 1 + mw, r.y, '┌', st_(col));
            end = bx;
        } else if end > x + ulen(&bt) + 4 + 12 {
            end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&bt, bst)], false));
        }
    }
    if fresh_live && let Some(ms) = span_ms {
        let span = super::super::live_span_str(ms);
        let full = sf!(24, "live {span}");
        if end >= x + ulen(&full) + 3 {
            end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&full, cx.title_st())], false));
        } else if end >= x + ulen(&span) + 3 {
            end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&span, cx.title_st())], false));
        }
    } else if !sl_tag.is_empty() && end >= x + ulen(sl_tag) + 3 {
        let tw = tag_r(cx, s, r, end, 0, col, &[(sl_tag, if warn { cx.warn_st() } else { cx.gtext() })], false);
        end = end.saturating_sub(tw);
        if warn && alert_span.is_none() && tw > 0 {
            alert_span = Some((r.x + end, tw));
        }
    }
    let name = super::super::cut(&full_name, end.saturating_sub(5 + num_w));
    let mut left_end = 2;
    if !num.is_empty() || !name.is_empty() {
        left_end += tag(cx, s, r, 2, 0, col, &[(num, cx.hi_st()), (name, cx.title_st())], false);
    }
    // Multi-boot badge in the spare top-border gap between the host name and
    // right-hand telemetry badges (never stealing space from live/power/alerts).
    let badge_room = end.saturating_sub(left_end + 2);
    if let Some(mb) = card_group_badge(cx.privacy, &h.machine, meta, badge_room) {
        tag(cx, s, r, left_end, 0, col, &[(&mb, cx.gtext())], false);
    }
    // bottom border: graph span on non-live / collector-copy cards, and CPU/GPU models
    if r.h > 2 {
        let span_w = if !fresh_live && let Some(ms) = span_ms {
            let sp = super::super::live_span_str(ms);
            tag_r(cx, s, r, r.w - 1, r.h - 1, col, &[(&sp, cx.title_st())], true)
        } else {
            0
        };
        let model_room = if span_w > 0 { r.w.saturating_sub(span_w + 6) } else { r.w.saturating_sub(8) };
        if cx.privacy < 2
            && let Some(model) = models_label(&h.info, model_room)
        {
            let ml = ulen(&model).min(model_room);
            if ml > 4 {
                tag(cx, s, r, 2, r.h - 1, col, &[(super::super::cut(&model, ml), cx.gtext())], true);
            }
        }
    }
    if in_.r.w == 0 || in_.r.h == 0 {
        return alert_span;
    }
    if let Some(c) = h.copy.as_deref().filter(|_| h.copy_shown()) {
        copy_body(s, r, col, in_, h, c, hover, hits, graphs);
        return alert_span;
    }
    if !h.have {
        let msg = if sl.is_empty() {
            "waiting…"
        } else if ulen(&sl) <= in_.r.w {
            &sl
        } else {
            sl.split(':').next().unwrap_or("")
        };
        in_.text_mid(s, msg, if warn { cx.warn_st() } else { cx.gtext() });
        return alert_span;
    }
    body(s, r, col, in_, h, hover, hits, graphs);
    alert_span
}

/// "Ryzen 5 5600X 6-Core · RTX 3090", "Apple M1 Pro · M1 Pro GPU": the
/// CPU model, then the GPUs' without vendor words, or the CPU's alone when
/// that does not fit in `room` (cut to fit by the caller).
pub(super) fn models_label(info: &Info, room: usize) -> Option<String> {
    let cpu = info.get("cpu").map(str::trim).filter(|c| !c.is_empty());
    let gpus = gpus_of(info).map(|g| short_gpu_name(g.name)).filter(|n| !n.is_empty()).collect::<Vec<_>>().join(", ");
    match cpu {
        _ if gpus.is_empty() => cpu.map(str::to_string),
        None => Some(gpus),
        Some(c) if ulen(c) + 3 + ulen(&gpus) <= room => Some(format!("{c} · {gpus}")),
        Some(c) => Some(c.to_string()),
    }
}

/// A host that does not answer, from the collector's copy: when it was
/// pulled, then the CPU history of the copy's last hours.
#[allow(clippy::too_many_arguments)]
pub(super) fn copy_body(
    s: &mut Screen,
    box_r: Rect,
    box_col: Ink,
    in_: Reg,
    h: &FHost,
    c: &CopyView,
    hover: Option<GraphHover>,
    hits: Option<&mut Hits>,
    mut graphs: Option<&mut GraphZones>,
) {
    let cx = in_.cx;
    let now = sys::now();
    let ago = |t: i64| if t > 0 { crate::textfmt::span(now - t) } else { "-".into() };
    let line = sf!(96, "collector copy · pulled {} ago · data to {} ago", ago(c.pulled), ago(c.until));
    in_.text(s, 0, 0, &line, cx.gtext());
    let gh = in_.r.h.saturating_sub(1);
    if gh >= 1 {
        let o = graph::Opts { grad: cx.th.cpu, ..graph::Opts::default() };
        in_.graph_at(s, 0, 1, in_.r.w, gh, &h.h_cpu, o);
        in_.text(s, 0, 1, "cpu", cx.gtext());
        let kind = GraphKind::FleetCard(h.idx);
        if let Some(gz) = graphs.as_deref_mut() {
            gz.add(in_.r.x, in_.r.y + 1, in_.r.w, gh, kind);
        }
        if let Some(hcol) = hover.and_then(|hv| hv.col_for(kind, in_.r.w)) {
            graph::draw_crosshair(s, in_.r.x, in_.r.y + 1, gh, hcol, cx.th.hi_fg, cx.o.graph_symbol);
            let (last_t, iv_ms) = h.hover_time_anchor();
            btop::hover::draw_fleet_card_hover(cx, s, box_r, box_col, in_.r.w, hcol, last_t, iv_ms, "CPU", &h.h_cpu, None, hits, graphs.as_deref());
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn body(
    s: &mut Screen,
    box_r: Rect,
    box_col: Ink,
    in_: Reg,
    h: &FHost,
    hover: Option<GraphHover>,
    mut hits: Option<&mut Hits>,
    mut graphs: Option<&mut GraphZones>,
) {
    let cx = in_.cx;
    let d = &h.dir;
    let gpus: Vec<_> = gpus_of(&h.info).collect();
    let ng_all = gpus.len();
    let CardLayout { ram_on, info_on, want_gpu, graph_h, .. } = CardLayout::for_live(h, in_.r.w, in_.r.h, cx);
    let mut y = 0;
    let (last_t, iv_ms) = h.hover_time_anchor();
    // spare rows: CPU history above the meters, GPU mirrored below it
    if graph_h > 0 {
        let gh = graph_h;
        let w = in_.r.w;
        let mirror = want_gpu > 0 && gh >= 4;
        // a divider row between CPU (growing up) and GPU (growing down) when
        // there is room, so an idle GPU half does not read as empty CPU space
        let up_h = if mirror { (gh - 1) - (gh - 1) / 2 } else { gh };
        let o = graph::Opts { grad: cx.th.cpu, ..graph::Opts::default() };
        in_.graph_at(s, 0, 0, w, up_h, &h.h_cpu, o);
        if mirror {
            let down_y = up_h + 1;
            in_.graph_at(s, 0, down_y, w, gh - down_y, &h.h_gpu[0], graph::Opts { dir: graph::Dir::Down, ..o });
            for x in 0..w {
                in_.put(s, x, up_h, '─', st_(cx.th.div_line));
            }
            in_.text(s, 1, up_h, " ▲ cpu ", cx.gtext());
            if w >= 20 {
                in_.text(s, w - 8, up_h, " gpu ▼ ", cx.gtext());
            }
        } else {
            // label over the graph's left edge
            in_.text(s, 0, 0, "cpu", cx.gtext());
        }
        let kind = GraphKind::FleetCard(h.idx);
        if let Some(gz) = graphs.as_deref_mut() {
            gz.add(in_.r.x, in_.r.y, w, gh, kind);
        }
        if let Some(hcol) = hover.and_then(|hv| hv.col_for(kind, w)) {
            graph::draw_crosshair(s, in_.r.x, in_.r.y, gh, hcol, cx.th.hi_fg, cx.o.graph_symbol);
            let dn = mirror.then(|| ("GPU", &h.h_gpu[0] as &dyn super::super::Src));
            btop::hover::draw_fleet_card_hover(cx, s, box_r, box_col, w, hcol, last_t, iv_ms, "CPU", &h.h_cpu, dn, hits.as_deref_mut(), graphs.as_deref());
        }
        y = gh;
    }
    // CPU ■■■■■■ 42% ⣀⣤⣶ 66°C
    {
        let right = d.get("t.cpu").map_or_else(|| sf!(16, ""), |c| cx.temp(c));
        let row_g = in_.sub(0, y, in_.r.w, 1);
        if let Some((sx, sw)) = meter_row(s, row_g, "CPU", d.get("cpu"), &h.h_cpu, &right, cx.th.cpu) {
            let kind = GraphKind::FleetCpuSpark(h.idx);
            if let Some(gz) = graphs.as_deref_mut() {
                gz.add(row_g.r.x + sx, row_g.r.y, sw, 1, kind);
            }
            if let Some(hcol) = hover.and_then(|hv| hv.col_for(kind, sw)) {
                graph::draw_crosshair(s, row_g.r.x + sx, row_g.r.y, 1, hcol, cx.th.hi_fg, cx.o.graph_symbol);
                btop::hover::draw_fleet_card_hover(
                    cx,
                    s,
                    box_r,
                    box_col,
                    sw,
                    hcol,
                    last_t,
                    iv_ms,
                    "CPU",
                    &h.h_cpu,
                    None,
                    hits.as_deref_mut(),
                    graphs.as_deref(),
                );
            }
        }
        y += 1;
    }
    for (gi, g) in gpus.iter().take(want_gpu).enumerate() {
        let pre = g.prefix;
        let amd = g.kind == GpuKind::Amd;
        let used = d.get(&sf!(32, "{pre}.{}", if amd { "vram" } else { "mem" }));
        let total = d.get(&sf!(32, "{pre}.{}", if amd { "vramt" } else { "memt" }));
        let right = match (used, total) {
            (Some(u), Some(tt)) if tt > 0.0 => sf!(40, "{}/{}", cx.human(u * 1048576.0, ""), cx.human(tt * 1048576.0, "")),
            _ => sf!(40, ""),
        };
        let label = if ng_all > 1 { sf!(8, "GPU{gi}") } else { sf!(8, "GPU") };
        let row_g = in_.sub(0, y, in_.r.w, 1);
        if let Some((sx, sw)) = meter_row(s, row_g, &label, d.get(&sf!(32, "{pre}.u")), &h.h_gpu[gi], &right, cx.th.cpu) {
            let kind = GraphKind::FleetGpuSpark(h.idx, gi);
            if let Some(gz) = graphs.as_deref_mut() {
                gz.add(row_g.r.x + sx, row_g.r.y, sw, 1, kind);
            }
            if let Some(hcol) = hover.and_then(|hv| hv.col_for(kind, sw)) {
                graph::draw_crosshair(s, row_g.r.x + sx, row_g.r.y, 1, hcol, cx.th.hi_fg, cx.o.graph_symbol);
                btop::hover::draw_fleet_card_hover(
                    cx,
                    s,
                    box_r,
                    box_col,
                    sw,
                    hcol,
                    last_t,
                    iv_ms,
                    &label,
                    &h.h_gpu[gi],
                    None,
                    hits.as_deref_mut(),
                    graphs.as_deref(),
                );
            }
        }
        y += 1;
    }
    if ram_on {
        ram_row(s, in_.sub(0, y, in_.r.w, 1), d);
        y += 1;
    }
    if info_on {
        info_row(s, in_.sub(0, y, in_.r.w, 1), h);
    }
}

pub(super) fn meter_row_spark_width(w: usize, label: &str, right_in: &str) -> usize {
    let lw = ulen(label).max(3) + 1;
    if w < lw + 5 {
        return 0;
    }
    let right = if w < lw + 5 + 4 + ulen(right_in) + 1 { "" } else { right_in };
    let rw = if right.is_empty() { 0 } else { ulen(right) + 1 };
    let room = w - lw - 5 - rw;
    if room >= 24 { room / 3 } else { 0 }
}

/// "LBL ■■■■■■ 42% ⣀⣤⣶ right": label, meter, %, optional history, right text
/// (dropped first when narrow). Returns the sparkline's `(x, w)` within `g` when drawn.
pub(super) fn meter_row(s: &mut Screen, g: Reg, label: &str, pct: Option<f64>, hist: &Hist, right_in: &str, grad: Grad) -> Option<(usize, usize)> {
    let cx = g.cx;
    let w = g.r.w;
    let lw = ulen(label).max(3) + 1;
    let pt = btop::pct_txt(pct, "n/a");
    if w < lw + 5 {
        g.text(s, 0, 0, label, Style::BOLD);
        g.text_r(s, w, 0, &pt, cx.pct_style(pct));
        return None;
    }
    let right = if w < lw + 5 + 4 + ulen(right_in) + 1 { "" } else { right_in };
    let rw = if right.is_empty() { 0 } else { ulen(right) + 1 };
    let room = w - lw - 5 - rw;
    let spark = meter_row_spark_width(w, label, right_in);
    let mw = room.saturating_sub(if spark > 0 { spark + 1 } else { 0 });
    g.text(s, 0, 0, label, Style::BOLD);
    if mw > 0 {
        g.meter_g(s, lw, 0, mw, pct, grad);
    }
    g.text_r(s, lw + mw + 5, 0, &pt, cx.pct_style(pct));
    let spark_rect = if spark > 0 {
        let sx = lw + mw + 6;
        g.graph_at(
            s,
            sx,
            0,
            spark,
            1,
            hist,
            graph::Opts { top: 100.0, color: ColorBy::Value, grad, baseline: Some(cx.th.inactive_fg), ..graph::Opts::default() },
        );
        Some((sx, spark))
    } else {
        None
    };
    if !right.is_empty() {
        g.text_r(s, w, 0, right, Style::PLAIN);
    }
    spark_rect
}

/// RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked.
pub(super) fn ram_row(s: &mut Screen, g: Reg, d: &Dir) {
    let cx = g.cx;
    let Some(total) = d.get("mem.total") else { return };
    // hosts without the split: everything used is "app"
    let v = btop::mem_parts(d, total, true).v;
    let used = v[0] + v[1] + v[2];
    let pct = 100.0 * used / total.max(1.0);
    let w = g.r.w;
    let mut right = sf!(40, "{}/{}", cx.human(used * 1048576.0, ""), cx.human(total * 1048576.0, ""));
    if w < 4 + 5 + 4 + ulen(&right) + 1 {
        right = sf!(40, "");
    }
    let rw = if right.is_empty() { 0 } else { ulen(&right) + 1 };
    g.text(s, 0, 0, "RAM", Style::BOLD);
    let bw = w.saturating_sub(4 + 5 + rw);
    btop::mem_meter(s, g, 4, bw, &v, total);
    if w >= 4 + bw + 5 {
        g.text_r(s, 4 + bw + 5, 0, &sf!(8, "{pct:.0}%"), cx.pct_style(Some(pct)));
    }
    if !right.is_empty() {
        g.text_r(s, w, 0, &right, Style::PLAIN);
    }
}

/// "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8", parts that do not
/// fit are left out. Near-full filesystems (`>= 95%`) surface `fs 96%` and
/// saturated disk I/O (`>= 95%`) highlights `disk 96%` with `pct_style`,
/// prioritized ahead of routine stats on narrow cards.
pub(super) fn info_row(s: &mut Screen, g: Reg, h: &FHost) {
    let cx = g.cx;
    let d = &h.dir;
    let mut parts: Vec<(super::super::SBuf<48>, Style, bool)> = Vec::with_capacity(6);
    let mut disk: Option<f64> = None;
    let mut tmax: Option<f64> = None;
    for name in &d.names {
        let b = name.as_bytes();
        if name.starts_with("d.") && name.ends_with(".u") {
            if let Some(u) = d.get(name) {
                disk = Some(disk.unwrap_or(0.0).max(u));
            }
        } else if (name.starts_with("t.") || (b.len() > 3 && b[1].is_ascii_digit() && name.ends_with(".t")))
            && let Some(c) = d.get(name).filter(|&c| c > 0.0 && c < 150.0)
        {
            tmax = Some(tmax.unwrap_or(0.0).max(c));
        }
    }
    // network: physical interfaces only (as the main view's totals)
    if let Some((rx, tx)) = super::super::phys_net(&h.info, &d.names, &|n| d.get(n)) {
        parts.push((sf!(48, "▼{} ▲{}", cx.human(rx, "/s"), cx.human(tx, "/s")), Style::PLAIN, false));
    }
    if let Some(fp) = max_fs_usage_pct(d).filter(|&p| p >= DISK_WARN_PCT) {
        parts.push((sf!(48, "fs {fp:.0}%"), cx.pct_style(Some(fp)), true));
    }
    if let Some(u) = disk {
        let high = u >= DISK_WARN_PCT;
        let st = if high { cx.pct_style(Some(u)) } else { Style::PLAIN };
        parts.push((sf!(48, "disk {u:.0}%"), st, high));
    }
    if let Some(c) = tmax {
        parts.push((sf!(48, "max {}", cx.temp(c)), Style::PLAIN, false));
    }
    if let Some(l) = d.get("load1") {
        parts.push((sf!(48, "load {l:.1}"), Style::PLAIN, false));
    }
    // the busiest process (its name hidden at privacy 2)
    if !h.top_name.is_empty()
        && let Some(cpu) = h.top_cpu
    {
        parts.push((
            if cx.privacy >= 2 {
                sf!(48, "top {:.0}%", cpu)
            } else {
                sf!(48, "top {} {:.0}%", cx.program(&h.top_name, if h.top_home { "~/" } else { "" }), cpu)
            },
            Style::PLAIN,
            false,
        ));
    }
    // Keep natural order when everything fits; on narrow cards, reserve room
    // for high-disk warnings before routine network/sensor/load stats.
    let mut keep = [false; 6];
    let mut used = 0;
    for pass in [true, false] {
        for (i, (p, _, is_warn)) in parts.iter().enumerate() {
            if *is_warn != pass {
                continue;
            }
            let need = ulen(p) + if used > 0 { 3 } else { 0 };
            if used + need <= g.r.w {
                keep[i] = true;
                used += need;
            }
        }
    }
    let mut x = 0;
    for (i, (p, st, _)) in parts.iter().enumerate() {
        if !keep[i] {
            continue;
        }
        if x > 0 {
            x += g.text(s, x, 0, " · ", cx.gtext());
        }
        x += g.text(s, x, 0, p, *st);
    }
}

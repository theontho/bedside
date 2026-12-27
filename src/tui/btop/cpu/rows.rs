use super::*;

/// The GPU details as one dim line under the GPU row: SM clock and throttle
/// reason (NVIDIA), power against its limit, Apple Silicon ANE/media engines,
/// and the shared-memory pool (AMD GTT). False when there is nothing.
pub(in crate::tui::btop) fn has_detail(st: &State, row: &GpuRow) -> bool {
    let d = &st.dir;
    let pre = &row.prefix;
    let has = |suf: &str| d.has(&sf!(32, "{pre}.{suf}"));
    match row.kind {
        GpuKind::Nvidia => has("sm") || has("pl") || has("enc") || has("dec"),
        GpuKind::Amd => has("gttt") || has("pl") || has("enc") || has("dec"),
        GpuKind::Apple => has("clk") || has("pl") || d.has("ane.u") || d.has("media.enc") || d.has("media.dec"),
        GpuKind::Other => has("sm") || has("pl") || has("enc") || has("dec") || d.has("media.enc") || d.has("media.dec"),
    }
}

pub(in crate::tui::btop) fn gpu_detail(st: &State, s: &mut Screen, g: Reg, row: &GpuRow) -> bool {
    let cx = g.cx;
    let d = &st.dir;
    let pre = &row.prefix;
    let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
    let mut parts: Vec<crate::tui::SBuf<48>> = Vec::new();
    let mut warn = false;
    if matches!(row.kind, GpuKind::Nvidia | GpuKind::Other)
        && let Some(clk) = k("sm")
    {
        let why = if row.kind == GpuKind::Nvidia { gpu_throttle(k("thr")) } else { None };
        warn = why.is_some();
        let sep = if warn { " · " } else { "" };
        parts.push(sf!(48, "{clk:.0} MHz{sep}{}", why.unwrap_or("")));
    }
    if row.kind == GpuKind::Apple {
        if let Some(clk) = k("clk") {
            parts.push(sf!(48, "{clk:.0} MHz"));
        }
        if let Some(u) = d.get("ane.u") {
            match d.get("p.ane").filter(|&w| w > 0.05) {
                Some(w) => parts.push(sf!(48, "ANE {u:.0}% {}", watts_str(w))),
                None => parts.push(sf!(48, "ANE {u:.0}%")),
            }
        }
    }
    let enc = k("enc").or_else(|| matches!(row.kind, GpuKind::Apple | GpuKind::Other).then(|| d.get("media.enc")).flatten());
    let dec = k("dec").or_else(|| matches!(row.kind, GpuKind::Apple | GpuKind::Other).then(|| d.get("media.dec")).flatten());
    match (enc, dec) {
        (Some(e), Some(dc)) => parts.push(sf!(48, "enc {e:.0}% dec {dc:.0}%")),
        (Some(e), None) => parts.push(sf!(48, "enc {e:.0}%")),
        (None, Some(dc)) => parts.push(sf!(48, "dec {dc:.0}%")),
        (None, None) => {}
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
        parts.push(sf!(48, "shared {}/{}", cx.mib(u), cx.mib(tt)));
    }
    if parts.is_empty() {
        return false;
    }
    dot_parts(s, g, 4, 0, parts.iter().enumerate().map(|(i, p)| (&**p, if warn && i == 0 { cx.warn_st() } else { cx.gtext() })));
    true
}

/// Parts joined by " · " from column x of row y, up to the first that does
/// not fit.
pub(in crate::tui::btop) fn dot_parts<'p>(s: &mut Screen, g: Reg, mut x: usize, y: usize, parts: impl Iterator<Item = (&'p str, Style)>) {
    let cx = g.cx;
    for (i, (p, sty)) in parts.enumerate() {
        let sep = if i > 0 { 3 } else { 0 };
        if x + sep + ulen(p) > g.r.w {
            break;
        }
        if i > 0 {
            x += g.text(s, x, y, " · ", cx.gtext());
        }
        x += g.text(s, x, y, p, sty);
    }
}

/// Box `8`, the dedicated GPU box: one section per GPU. A section is a
/// title row (name, utilization, temperature, power), the utilization
/// history graph, a memory meter with its history and a dim line of clocks,
/// fan, encoder/decoder, power against its limit and P-state. Lines a GPU
/// has no data for are left out (a Raspberry Pi V3D has utilization only).
/// When the box is too short to give every GPU a graph, each GPU gets its
/// one-line row instead.
pub(in crate::tui::btop) fn gpu_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, hits: &mut Hits, graphs: &mut GraphZones) {
    let in_ = box_(cx, s, r, cx.th.cpu_box, BOX_GPU, "gpu");
    tag_r(cx, s, r, r.w.saturating_sub(1), 0, cx.th.cpu_box, &[(&more_gpus(st), cx.gtext())], false);
    if in_.r.w < 8 || in_.r.h < 1 {
        return;
    }
    let mut rows = gpu_rows(st);
    let ng = rows.len();
    if ng == 0 {
        return;
    }
    let gpu_target = HoverTarget::Box { r, col: cx.th.cpu_box, bottom_left_keep: 0, bare_left_keep: 8 };
    let per = in_.r.h / ng;
    if per < 3 {
        fit_gpu_labels(cx, &mut rows, in_.r.w);
        for (i, g) in rows.iter().enumerate().take(in_.r.h) {
            gpu_line(st, s, in_.sub(0, i, in_.r.w, 1), g, gpu_target, Some(hits), graphs);
        }
        return;
    }
    let mut y = 0;
    for (i, g) in rows.iter().enumerate() {
        let hh = if i + 1 == ng { in_.r.h - y } else { per };
        gpu_section(st, s, r, in_.sub(0, y, in_.r.w, hh), g, hits, graphs);
        y += hh;
    }
}

/// The dim detail parts of a GPU section, most useful first, each with
/// whether it is a warning (throttling).
pub(in crate::tui::btop) fn gpu_info_parts(st: &State, cx: &Ctx, row: &GpuRow) -> Vec<(crate::tui::SBuf<40>, bool)> {
    let d = &st.dir;
    let pre = row.prefix;
    let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
    let mut parts = Vec::new();
    if let Some(clk) = k("sm").or_else(|| k("clk")) {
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
    if let Some(e) = k("enc").or_else(|| matches!(row.kind, GpuKind::Apple | GpuKind::Other).then(|| d.get("media.enc")).flatten()) {
        parts.push((sf!(40, "enc {:.0}%", e), false));
    }
    if let Some(e) = k("dec").or_else(|| matches!(row.kind, GpuKind::Apple | GpuKind::Other).then(|| d.get("media.dec")).flatten()) {
        parts.push((sf!(40, "dec {:.0}%", e), false));
    }
    if row.kind == GpuKind::Apple
        && let Some(u) = d.get("ane.u")
    {
        match d.get("p.ane").filter(|&w| w > 0.05) {
            Some(w) => parts.push((sf!(40, "ANE {u:.0}% {}", watts_str(w)), false)),
            None => parts.push((sf!(40, "ANE {u:.0}%"), false)),
        }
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
        parts.push((sf!(40, "shared {}/{}", cx.mib(u), cx.mib(tt)), false));
    }
    if let Some(p) = k("ps") {
        parts.push((sf!(40, "P{:.0}", p), false));
    }
    parts
}

/// One GPU's section of the GPU box (see gpu_box).
pub(in crate::tui::btop) fn gpu_section(st: &State, s: &mut Screen, box_r: Rect, g: Reg, row: &GpuRow, hits: &mut Hits, graphs: &mut GraphZones) {
    let cx = g.cx;
    let (w, h) = (g.r.w, g.r.h);
    if w == 0 || h == 0 {
        return;
    }
    if h < 2 {
        let target = HoverTarget::Box { r: box_r, col: cx.th.cpu_box, bottom_left_keep: 0, bare_left_keep: 8 };
        return gpu_line(st, s, g, row, target, Some(hits), graphs);
    }
    let d = &st.dir;
    let pre = row.prefix;
    // title: model (without vendor words when tight), then "37% 61°C
    // 182W" on the right
    let util = if st.zoomed() { crate::tui::last_z(&st.z.gpu[row.gi][..st.z.n]) } else { row.util };
    let pct = pct_txt(util, "-");
    let temp = row.temp.map_or_else(|| sf!(16, ""), |c| cx.temp(c));
    let watts = row.watts.map_or_else(|| sf!(16, ""), watts_str);
    let mut rw = ulen(&pct);
    for part in [&temp, &watts] {
        if !part.is_empty() {
            rw += 1 + ulen(part);
        }
    }
    let nw = w.saturating_sub(rw + 1);
    if nw > 0 {
        let name = row.name_at(0);
        let name = if ulen(&name) <= nw { name } else { row.name_at(1) };
        g.text(s, 0, 0, cut(&name, nw), BOLD);
    }
    if rw <= w {
        let mut x = w - rw;
        x += g.text(s, x, 0, &pct, cx.pct_style(util));
        if !temp.is_empty() {
            x += 1 + g.text(s, x + 1, 0, &temp, cx.temp_style(row.temp.unwrap_or(0.0)));
        }
        if !watts.is_empty() {
            g.text(s, x + 1, 0, &watts, PLAIN);
        }
    }

    // optional rows under the graph: memory meter, then details
    let (mlabel, mused, mtotal) = row.kind.mem_keys();
    let mem = match (d.get(&sf!(32, "{pre}.{mused}")), d.get(&sf!(32, "{pre}.{mtotal}"))) {
        (Some(u), Some(tt)) if tt > 0.0 => Some((u, tt)),
        _ => None,
    };
    let info = gpu_info_parts(st, cx, row);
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
    let src = pick(st, &st.h_gpu[row.gi], &z.gpu[row.gi][..z.n]);
    g.graph_at(s, 0, 1, w, gh, &src, graph::Opts { grad: cx.th.cpu, ..graph::Opts::default() });
    let kind = GraphKind::Gpu(row.gi);
    graphs.add(g.r.x, g.r.y + 1, w, gh, kind);
    if let Some(col) = st.hover_col(kind, w) {
        graph::draw_crosshair(s, g.r.x, g.r.y + 1, gh, col, cx.th.hi_fg, cx.o.graph_symbol);
        let target = HoverTarget::Box { r: box_r, col: cx.th.cpu_box, bottom_left_keep: 0, bare_left_keep: 8 };
        draw_pct_hover(SparkHoverCtx { st, cx, s, target, w, col, hits: Some(hits), graphs: Some(graphs) }, &row.generic, &src);
    }
    let mut y = 1 + gh;
    if mem_on && let Some((u, tt)) = mem {
        let right = sf!(40, "{}/{}", cx.mib(u), cx.mib(tt));
        let msrc = track(st, &sf!(32, "{pre}.{mused}"));
        if let Some((sx, sw)) = meter_line(s, g.sub(0, y, w, 1), mlabel, Some(100.0 * u / tt), &msrc, tt, &right) {
            let mkind = GraphKind::GpuMem(row.gi);
            graphs.add(g.r.x + sx, g.r.y + y, sw, 1, mkind);
            if let Some(col) = st.hover_col(mkind, sw) {
                graph::draw_crosshair(s, g.r.x + sx, g.r.y + y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
                draw_gpu_mem_hover(&mut HoverCtx { st, cx, s, r: box_r, w: sw, col, hits, graphs }, &row.generic, mlabel, &msrc, tt);
            }
        }
        y += 1;
    }
    if info_on && y < h {
        dot_parts(s, g, 0, y, info.iter().map(|(p, warn)| (&**p, if *warn { cx.warn_st() } else { cx.gtext() })));
    }
}

/// btop's CPU graph: total CPU upward; the lower half shows the GPU total
/// downward on GPU hosts (labelled "total ▲▼ gpu-totals"), or the CPU again
/// inverted (cpu_invert_lower), or nothing with cpu_single_graph.
/// `chip`: also name the CPU model at the right of the uptime line (the
/// narrow layout, which has no core panel titled with it).
#[allow(clippy::too_many_arguments)]
pub(in crate::tui::btop) fn cpu_graph(
    st: &State,
    s: &mut Screen,
    box_r: Rect,
    g: Reg,
    ng: usize,
    chip: bool,
    left_keep: usize,
    hits: &mut Hits,
    graphs: &mut GraphZones,
) {
    let cx = g.cx;
    let (w, h) = (g.r.w, g.r.h);
    if w == 0 || h == 0 {
        return;
    }
    cpu_graph_body(st, s, box_r, g, ng, left_keep, hits, graphs);
    draw_marks(st, s, g);
    let mut used = 0;
    if cx.o.uptime
        && let Some(boot) = st.info.num("boot")
    {
        let now = if st.last_t > 0 { st.last_t } else { sys::now() };
        // boot comes from the daemon: 1e300 or -1e300 must not overflow
        let u = sf!(40, " {}", uptime_str(now.saturating_sub(boot as i64)));
        if h >= 3 && w > ulen(&u) + 2 {
            used = g.text(s, 0, h - 1, &u, cx.gtext());
        }
    }
    let model = st.cpu_model();
    if chip && h >= 3 && st.info.get("cpu").is_some() && model != "CPU" {
        let mw = ulen(model);
        if w >= used + mw + 3 {
            g.text(s, w - mw - 1, h - 1, model, cx.gtext());
        }
    }
}

/// The marks of the zoomed window: a tick on the graph's top row for each,
/// and under the crosshair what it says.
pub(in crate::tui::btop) fn draw_marks(st: &State, s: &mut Screen, g: Reg) {
    let (cx, w) = (g.cx, g.r.w);
    if st.marks.is_empty() || !st.zoomed() || g.r.h < 3 || w == 0 {
        return;
    }
    let winners = st.mark_columns(w);
    if winners.is_empty() {
        return;
    }
    let tick = if cx.o.graph_symbol == graph::Symbol::Tty { 'v' } else { '▾' };
    for (col, slot) in winners.iter().enumerate() {
        if let Some(nz) = slot {
            let m = &st.marks[nz.get() - 1];
            g.put(s, col, 0, tick, if m.kind == MarkKind::Note { cx.hi_st() } else { cx.gtext() });
        }
    }
    let Some((col, m)) = st.hover_col(GraphKind::Cpu, w).and_then(|c| winners.get(c).copied().flatten().map(|nz| (c, &st.marks[nz.get() - 1]))) else {
        return;
    };
    let mut text = match (&m.kind, &*m.text) {
        // the user's own words can name anything
        (MarkKind::Note, _) if st.privacy >= 1 => "note".into(),
        (MarkKind::Note, t) => t.to_string(),
        (k, "") => k.name().to_string(),
        (k, t) => format!("{}: {t}", k.name()),
    };
    if let Some(e) = m.end {
        text += &format!(" ({})", crate::textfmt::span(e.saturating_sub(m.t).max(0)));
    }
    let text = cx.scrub(&text);
    let text = crate::tui::cut(&text, w.saturating_sub(2).min(60));
    let n = ulen(text);
    // beside the crosshair, on the side with room
    let x = if col + 2 + n <= w { col + 2 } else { col.saturating_sub(n + 1) };
    g.text(s, x, 0, text, cx.title_st());
}

pub(in crate::tui::btop) fn cpu_stat_src<'a>(st: &'a State, which: btheme::CpuStat) -> BSrc<'a> {
    let z = &st.z;
    match which {
        btheme::CpuStat::Total => pick(st, &st.h_cpu, &z.cpu[..z.n]),
        btheme::CpuStat::User => track(st, "cpu.usr"),
        btheme::CpuStat::System => track(st, "cpu.sys"),
        btheme::CpuStat::Nice => track(st, "cpu.nice"),
        btheme::CpuStat::Iowait => track(st, "cpu.iow"),
        btheme::CpuStat::Irq => track(st, "cpu.irq"),
    }
}

pub(in crate::tui::btop) fn cpu_stat_short(which: btheme::CpuStat) -> &'static str {
    match which {
        btheme::CpuStat::Total => "CPU",
        btheme::CpuStat::User => "usr",
        btheme::CpuStat::System => "sys",
        btheme::CpuStat::Nice => "nice",
        btheme::CpuStat::Iowait => "iow",
        btheme::CpuStat::Irq => "irq",
    }
}

#[allow(clippy::too_many_arguments)]
pub(in crate::tui::btop) fn cpu_graph_body(
    st: &State,
    s: &mut Screen,
    box_r: Rect,
    g: Reg,
    ng: usize,
    left_keep: usize,
    hits: &mut Hits,
    graphs: &mut GraphZones,
) {
    let cx = g.cx;
    let (w, h) = (g.r.w, g.r.h);
    let bo = cx.o;
    let up_src = cpu_stat_src(st, bo.cpu_upper);
    let up_lbl = cpu_stat_short(bo.cpu_upper);
    let grad = cx.th.cpu;
    let o = graph::Opts { grad, ..graph::Opts::default() };
    let lower_dir = if bo.invert_lower { graph::Dir::Down } else { graph::Dir::Up };
    graphs.add(g.r.x, g.r.y, w, h, GraphKind::Cpu);
    let hover = st.hover_col(GraphKind::Cpu, w);
    if bo.single_graph || h < 4 {
        g.graph_at(s, 0, 0, w, h, &up_src, o);
        if let Some(col) = hover {
            graph::draw_crosshair(s, g.r.x, g.r.y, h, col, cx.th.hi_fg, cx.o.graph_symbol);
            draw_cpu_hover(&mut HoverCtx { st, cx, s, r: box_r, w, col, hits, graphs }, up_lbl, &up_src, None, left_keep);
        }
        return;
    }
    let z = &st.z;
    let mut gpu_ms = MaxSrc::default();
    for gi in 0..ng.min(crate::tui::MAX_GPUS) {
        gpu_ms.push(pick(st, &st.h_gpu[gi], &z.gpu[gi][..z.n]));
    }
    let draw_split = |s: &mut Screen, hits: &mut Hits, lbl: &str, dn_lbl: &str, dn_src: &dyn Src| {
        let up = (h - 1) / 2;
        let dn = h - 1 - up;
        g.graph_at(s, 0, 0, w, up, &up_src, o);
        for x in 0..w {
            g.put(s, x, up, '─', cx.div_st());
        }
        let lx = w.saturating_sub(ulen(lbl)) / 2;
        if w > ulen(lbl) + 2 {
            g.text(s, lx, up, lbl, cx.gtext());
        }
        g.graph_at(s, 0, up + 1, w, dn, dn_src, graph::Opts { dir: lower_dir, ..o });
        if let Some(col) = hover {
            graph::draw_crosshair(s, g.r.x, g.r.y, h, col, cx.th.hi_fg, cx.o.graph_symbol);
            draw_cpu_hover(&mut HoverCtx { st, cx, s, r: box_r, w, col, hits, graphs }, up_lbl, &up_src, Some((dn_lbl, dn_src)), left_keep);
        }
    };
    let dn_stat = match bo.cpu_lower {
        btheme::CpuLower::Auto => {
            if !gpu_ms.is_empty() {
                draw_split(s, hits, &gpu_split_label(st, ng, w, bo.cpu_upper.as_str()), "GPU", &gpu_ms);
                return;
            }
            if bo.cpu_upper != btheme::CpuStat::Total {
                let lbl = sf!(40, "{} ▲▼ {}", bo.cpu_upper.as_str(), bo.cpu_upper.as_str());
                draw_split(s, hits, &lbl, up_lbl, &up_src);
                return;
            }
            None
        }
        btheme::CpuLower::Gpu => {
            draw_split(s, hits, &gpu_split_label(st, ng, w, bo.cpu_upper.as_str()), "GPU", &gpu_ms);
            return;
        }
        btheme::CpuLower::Total => Some(btheme::CpuStat::Total),
        btheme::CpuLower::User => Some(btheme::CpuStat::User),
        btheme::CpuLower::System => Some(btheme::CpuStat::System),
        btheme::CpuLower::Nice => Some(btheme::CpuStat::Nice),
        btheme::CpuLower::Iowait => Some(btheme::CpuStat::Iowait),
        btheme::CpuLower::Irq => Some(btheme::CpuStat::Irq),
    };
    if let Some(dn_stat) = dn_stat {
        let dn_src = cpu_stat_src(st, dn_stat);
        let lbl = sf!(40, "{} ▲▼ {}", bo.cpu_upper.as_str(), dn_stat.as_str());
        draw_split(s, hits, &lbl, cpu_stat_short(dn_stat), &dn_src);
        return;
    }
    let up = h.div_ceil(2);
    g.graph_at(s, 0, 0, w, up, &up_src, o);
    g.graph_at(s, 0, up, w, h - up, &up_src, graph::Opts { dir: lower_dir, ..o });
    if let Some(col) = hover {
        graph::draw_crosshair(s, g.r.x, g.r.y, h, col, cx.th.hi_fg, cx.o.graph_symbol);
        draw_cpu_hover(&mut HoverCtx { st, cx, s, r: box_r, w, col, hits, graphs }, up_lbl, &up_src, None, left_keep);
    }
}

/// The divider label over the GPU half of the CPU graph: "total ▲▼ RTX
/// 3090" naming a lone GPU as the core panel names the CPU (without vendor
/// words when tight), else "total ▲▼ gpu-totals" (several GPUs, privacy 2).
pub(in crate::tui::btop) fn gpu_split_label(st: &State, ng: usize, w: usize, upper: &str) -> crate::tui::SBuf<96> {
    if ng == 1
        && let Some(n) = st.gpu_name(0)
    {
        for cand in [n, short_gpu_name(n)] {
            let lbl = sf!(96, "{upper} ▲▼ {cand}");
            if w > ulen(&lbl) + 2 {
                return lbl;
            }
        }
    }
    sf!(96, "{upper} ▲▼ gpu-totals")
}

pub(in crate::tui::btop) fn spark_opts(cx: &Ctx, grad: Grad) -> graph::Opts {
    graph::Opts { grad, color: ColorBy::Value, baseline: Some(cx.th.inactive_fg), ..graph::Opts::default() }
}

/// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W": meter, %, temperature history and
/// temperature, package power.
pub(in crate::tui::btop) fn cpu_line(st: &State, s: &mut Screen, g: Reg, target: HoverTarget, hits: Option<&mut Hits>, graphs: &mut GraphZones) {
    let cx = g.cx;
    let d = &st.dir;
    let w = g.r.w;
    let cpu = d.get("cpu");
    let temp = d.get("t.cpu");
    let ttxt = temp.map_or_else(|| sf!(16, ""), |c| cx.temp(c));
    let est = st.info.get("power_method") == Some("model");
    let watts = cpu_watts(st).map_or_else(|| sf!(16, ""), |w| watts_est_str(w, est));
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
    g.text_r(s, (x + 5).min(w), 0, &pt, cx.pct_style(cpu));
    x += 5;
    if spark > 0 {
        let src = track(st, "t.cpu");
        g.graph_at(s, x + 1, 0, spark, 1, &src, spark_opts(cx, cx.th.temp));
        graphs.add(g.r.x + x + 1, g.r.y, spark, 1, GraphKind::CpuTemp);
        if let Some(col) = st.hover_col(GraphKind::CpuTemp, spark) {
            graph::draw_crosshair(s, g.r.x + x + 1, g.r.y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            draw_temp_spark_hover(SparkHoverCtx { st, cx, s, target, w: spark, col, hits, graphs: Some(graphs) }, "CPU", &src);
        }
        x += spark + 1;
    }
    // (a ticker 8 columns wide has room for "CPU" and the % only)
    if let Some(c) = temp
        && x + 1 < w
    {
        x += 1;
        x += g.text(s, x, 0, &ttxt, cx.temp_style(c));
    }
    if !watts.is_empty() && x + 1 + ulen(&watts) <= w {
        g.text(s, x + 1, 0, &watts, PLAIN);
    }
}

/// "E0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C" (or "P6", "S12", "C0")
#[allow(clippy::too_many_arguments)]
pub(in crate::tui::btop) fn core_entry(
    st: &State,
    s: &mut Screen,
    box_r: Rect,
    g: Reg,
    i: usize,
    lw: usize,
    gw: usize,
    temp_on: bool,
    bottom_left_keep: usize,
    hits: &mut Hits,
    graphs: &mut GraphZones,
) {
    let cx = g.cx;
    let lbl = core_label(st, i);
    g.text(s, 0, 0, &lbl, BOLD);
    let mut x = lw + 1;
    let name = sf!(16, "c.{i}");
    let tname = sf!(16, "t.c.{i}");
    if gw > 0 {
        let src = track(st, &name);
        g.graph_at(s, x, 0, gw, 1, &src, spark_opts(cx, cx.th.cpu));
        let kind = GraphKind::CoreCpu(i);
        graphs.add(g.r.x + x, g.r.y, gw, 1, kind);
        if let Some(col) = st.hover_col(kind, gw) {
            graph::draw_crosshair(s, g.r.x + x, g.r.y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            let tsrc = track(st, &tname);
            let t_opt = (!matches!(tsrc, BSrc::None)).then_some(&tsrc as &dyn Src);
            draw_core_cpu_hover(&mut HoverCtx { st, cx, s, r: box_r, w: gw, col, hits, graphs }, &lbl, &src, t_opt, bottom_left_keep);
        }
        x += gw;
    }
    let v = st.dir.get(&name);
    g.text_r(s, x + 5, 0, &pct_txt(v, ""), cx.pct_style(v));
    x += 5;
    if temp_on {
        if x + 6 <= g.r.w {
            let tsrc = track(st, &tname);
            g.graph_at(s, x + 1, 0, 5, 1, &tsrc, spark_opts(cx, cx.th.temp));
            let kind = GraphKind::CoreTemp(i);
            graphs.add(g.r.x + x + 1, g.r.y, 5, 1, kind);
            if let Some(col) = st.hover_col(kind, 5) {
                graph::draw_crosshair(s, g.r.x + x + 1, g.r.y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
                let target = HoverTarget::Box { r: box_r, col: cx.th.cpu_box, bottom_left_keep, bare_left_keep: 9 };
                draw_temp_spark_hover(SparkHoverCtx { st, cx, s, target, w: 5, col, hits: Some(hits), graphs: Some(graphs) }, &lbl, &tsrc);
            }
        }
        x += 6;
        if let Some(c) = st.dir.get(&tname) {
            g.text_r(s, g.r.w.min(x + 6), 0, &cx.temp(c), cx.temp_style(c));
        }
    }
}

pub(in crate::tui::btop) fn core_tiers(st: &State, nc: usize) -> ([(usize, Option<char>); 4], usize) {
    let mut out = [(0, None); 4];
    let mut n = 0;
    let mut prev = 'C';
    for i in 0..nc {
        let k = core_kind(st, i, nc);
        if k != 'C' && (n == 0 || k != prev) {
            if n < out.len() {
                out[n] = (i, Some(k));
                n += 1;
            }
            prev = k;
        }
    }
    (out, n)
}

/// Core `i`'s compact number and its value.
pub(in crate::tui::btop) fn core_number(st: &State, i: usize) -> (Option<f64>, crate::tui::SBuf<8>) {
    let v = st.dir.get(&sf!(16, "c.{i}"));
    let s = match v {
        Some(x) => sf!(8, "{:.0}", x.clamp(0.0, 100.0)),
        None => sf!(8, "-"),
    };
    (v, s)
}

/// Rows of the compact per-core numbers ("E 51 50 │ P 72 53 ..." or
/// "51 50 72 53 ...") at width w.
pub(in crate::tui::btop) fn core_number_rows(st: &State, nc: usize, w: usize) -> usize {
    if nc == 0 {
        return 0;
    }
    let (tiers, n) = core_tiers(st, nc);
    let mut wr = CoreWrap::new(w, &tiers[..n]);
    for i in 0..nc {
        wr.place(i, core_number(st, i).1.len());
    }
    wr.row + 1
}

pub(in crate::tui::btop) fn core_numbers(st: &State, s: &mut Screen, g: Reg, nc: usize) -> usize {
    let cx = g.cx;
    if nc == 0 {
        return 0;
    }
    let (tiers, n) = core_tiers(st, nc);
    let mut wr = CoreWrap::new(g.r.w, &tiers[..n]);
    for i in 0..nc {
        let (v, txt) = core_number(st, i);
        let (_, sep_x, tag_pos, x) = wr.place(i, txt.len());
        if wr.row >= g.r.h {
            return wr.row;
        }
        if let Some(sx) = sep_x {
            g.put(s, sx, wr.row, '│', PLAIN);
        }
        if let Some((tx, ch)) = tag_pos {
            g.put(s, tx, wr.row, ch, cx.gtext());
        }
        g.text(s, x, wr.row, &txt, cx.pct_style(v));
    }
    wr.row + 1
}

pub(in crate::tui::btop) type GpuLineParts = (crate::tui::SBuf<32>, crate::tui::SBuf<16>, crate::tui::SBuf<16>, [usize; 5]);

/// A GPU row's memory, temperature and power texts, and the widths of its
/// optional parts (util history, memory, temperature history, temperature,
/// watts; 0 for those it has no data for).
pub(in crate::tui::btop) fn gpu_line_parts(cx: &Ctx, row: &GpuRow) -> GpuLineParts {
    let mem = match (row.used, row.total) {
        (Some(u), Some(tt)) => sf!(32, "{}/{}", cx.mib(u), cx.mib(tt)),
        _ => sf!(32, ""),
    };
    let temp = row.temp.map_or_else(|| sf!(16, ""), |c| cx.temp(c));
    let watts = row.watts.map_or_else(|| sf!(16, ""), watts_str);
    let mut lens = [5, ulen(&mem), 5, ulen(&temp), ulen(&watts)];
    if row.temp.is_none() {
        lens[2] = 0;
    }
    (mem, temp, watts, lens)
}

/// The width of a GPU row's %, and with `all` its memory, temperature and
/// power too (not the histories).
pub(in crate::tui::btop) fn gpu_right_w(cx: &Ctx, row: &GpuRow, all: bool) -> usize {
    let lens = gpu_line_parts(cx, row).3;
    let parts = if all { &[lens[1], lens[3], lens[4]][..] } else { &[] };
    5 + parts.iter().filter(|&&l| l > 0).map(|l| 1 + l).sum::<usize>()
}

/// "RTX 3090 ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W": model (or "GPU", see
/// fit_gpu_labels), meter, %, utilization
/// history, memory, temperature history and temperature, power; fields go
/// from the right when narrow.
pub(in crate::tui::btop) fn gpu_line(
    st: &State,
    s: &mut Screen,
    g: Reg,
    row: &GpuRow,
    target: HoverTarget,
    mut hits: Option<&mut Hits>,
    graphs: &mut GraphZones,
) {
    let cx = g.cx;
    let w = g.r.w;
    let (mem, temp, watts, mut lens) = gpu_line_parts(cx, row);
    let lw = row.lw;
    let mut right = 5 + lens.iter().filter(|&&l| l > 0).map(|l| 1 + l).sum::<usize>();
    // a row labelled with its model gives up the histories first
    let order: [usize; 5] = if row.named() { [0, 2, 4, 3, 1] } else { [4, 3, 2, 1, 0] };
    for k in order {
        if lw + 6 + right <= w {
            break;
        }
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
    g.text_r(s, (x + 5).min(w), 0, &pct_txt(row.util, ""), cx.pct_style(row.util));
    x += 5;
    if lens[0] > 0 {
        let z = &st.z;
        let src = pick(st, &st.h_gpu[row.gi], &z.gpu[row.gi][..z.n]);
        g.graph_at(s, x + 1, 0, 5, 1, &src, spark_opts(cx, cx.th.cpu));
        let kind = GraphKind::GpuUtilSpark(row.gi);
        graphs.add(g.r.x + x + 1, g.r.y, 5, 1, kind);
        if let Some(col) = st.hover_col(kind, 5) {
            graph::draw_crosshair(s, g.r.x + x + 1, g.r.y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            draw_pct_hover(SparkHoverCtx { st, cx, s, target, w: 5, col, hits: hits.as_deref_mut(), graphs: Some(graphs) }, &row.generic, &src);
        }
        x += 6;
    }
    if lens[1] > 0 {
        x += 1;
        x += g.text(s, x, 0, &mem, PLAIN);
    }
    if lens[2] > 0 {
        let tsrc = track(st, &sf!(32, "{}.t", row.prefix));
        g.graph_at(s, x + 1, 0, 5, 1, &tsrc, spark_opts(cx, cx.th.temp));
        let kind = GraphKind::GpuTempSpark(row.gi);
        graphs.add(g.r.x + x + 1, g.r.y, 5, 1, kind);
        if let Some(col) = st.hover_col(kind, 5) {
            graph::draw_crosshair(s, g.r.x + x + 1, g.r.y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            draw_temp_spark_hover(SparkHoverCtx { st, cx, s, target, w: 5, col, hits, graphs: Some(graphs) }, &row.generic, &tsrc);
        }
        x += 6;
    }
    if lens[3] > 0 {
        x += 1;
        x += g.text(s, x, 0, &temp, cx.temp_style(row.temp.unwrap_or(0.0)));
    }
    if lens[4] > 0 {
        x += 1;
        g.text(s, x, 0, &watts, PLAIN);
    }
}

/// "Load avg: 9.32 9.42 9.36  run 45 blk 1", right-aligned in the info box.
pub(in crate::tui::btop) fn load_line(st: &State, s: &mut Screen, g: Reg, right: bool) {
    let cx = g.cx;
    let Some((txt, procs)) = load_text(st, g.r.w) else { return };
    let l1 = st.dir.get("load1").unwrap_or(0.0);
    let nc = st.info.num("cores").unwrap_or(1.0);
    let x0 = if right { g.r.w.saturating_sub(10 + ulen(&txt) + ulen(&procs)) } else { 0 };
    let x = x0 + g.text(s, x0, 0, "Load avg: ", PLAIN);
    let x = x + g.text(s, x, 0, &txt, cx.pct_style(Some(100.0 * l1 / nc.max(1.0))));
    if !procs.is_empty() {
        g.text(s, x, 0, &procs, cx.gtext());
    }
}

/// "Load avg: 9.32 9.42 9.36  run 45 blk 1": the load line with the
/// runnable and blocked tasks (Linux) when they fit in `w`.
pub(in crate::tui::btop) fn load_text(st: &State, w: usize) -> Option<(crate::tui::SBuf<64>, crate::tui::SBuf<32>)> {
    let d = &st.dir;
    let l1 = d.get("load1")?;
    let txt = match d.get("load5") {
        Some(l5) => sf!(64, "{l1:.2} {l5:.2} {:.2}", d.get("load15").unwrap_or(0.0)),
        None => sf!(64, "{l1:.2}"),
    };
    let procs = match (d.get("procs.run"), d.get("procs.blk")) {
        (Some(r), Some(b)) => sf!(32, "  run {r:.0} blk {b:.0}"),
        (Some(r), None) => sf!(32, "  run {r:.0}"),
        _ => sf!(32, ""),
    };
    let procs = if 10 + ulen(&txt) + ulen(&procs) <= w { procs } else { sf!(32, "") };
    Some((txt, procs))
}

/// One part of a line of parts: its text and style.
pub(in crate::tui::btop) type Part = (crate::tui::SBuf<40>, Style);

/// Draw `parts` (each after a gap of `gap` cells) up to the first that does
/// not fit, left-aligned or right-aligned in `g`'s row 0. How many it drew.
pub(in crate::tui::btop) fn draw_parts(s: &mut Screen, g: Reg, parts: &[Part], gap: usize, right: bool) -> usize {
    let mut n = 0;
    let mut used = 0;
    for (i, (p, _)) in parts.iter().enumerate() {
        let need = ulen(p) + if i > 0 { gap } else { 0 };
        if used + need > g.r.w {
            break;
        }
        used += need;
        n += 1;
    }
    let mut x = if right { g.r.w - used } else { 0 };
    for (i, (p, sty)) in parts[..n].iter().enumerate() {
        if i > 0 {
            x += gap;
        }
        x += g.text(s, x, 0, p, *sty);
    }
    n
}

/// Whether the host reports PSI (Linux with pressure stall information):
/// hosts without it (macOS, kernels with psi=0) get no pressure line.
pub(in crate::tui::btop) fn has_psi(st: &State) -> bool {
    let d = &st.dir;
    d.get("psi.cpu").is_some() || d.get("psi.mem").is_some() || d.get("psi.io").is_some()
}

/// The pressure line's parts, most useful first: "pressure", "cpu 2%",
/// "mem 0%", "io 0%", the largest stall "stall cpu 2ms/s", then the "full"
/// shares (every task stalled) that are not zero.
pub(in crate::tui::btop) fn pressure_parts(st: &State, cx: &Ctx) -> Vec<Part> {
    let d = &st.dir;
    let mut parts: Vec<Part> = Vec::new();
    if !has_psi(st) {
        return parts;
    }
    parts.push((sf!(40, "pressure"), PLAIN));
    // the summary's default thresholds (psi.mem 10%, psi.io 20%); CPU
    // stalls are routine on a busy host, worth a colour from half the time
    let res = [("cpu", "psi.cpu", 50.0), ("mem", "psi.mem", 10.0), ("io", "psi.io", 20.0)];
    for (name, key, warn) in res {
        if let Some(v) = d.get(key) {
            parts.push((sf!(40, "{name} {v:.0}%"), if v >= warn { cx.warn_st() } else { PLAIN }));
        }
    }
    let stall = [("cpu", "stall.cpu"), ("mem", "stall.mem"), ("io", "stall.io")]
        .iter()
        .filter_map(|(n, k)| d.get(k).map(|v| (*n, v)))
        .fold(None, |a: Option<(&str, f64)>, b| if a.is_some_and(|a| a.1 >= b.1) { a } else { Some(b) });
    if let Some((n, v)) = stall {
        parts.push((sf!(40, "stall {n} {v:.0}ms/s"), cx.gtext()));
    }
    let mut full = sf!(40, "full");
    for (name, key) in [("cpu", "psi.cpu.f"), ("mem", "psi.mem.f"), ("io", "psi.io.f")] {
        if let Some(v) = d.get(key).filter(|&v| v >= 1.0) {
            let _ = write!(full, " {name} {v:.0}%");
        }
    }
    if &*full != "full" {
        parts.push((full, cx.gtext()));
    }
    parts
}

/// "pressure  cpu 2%  mem 0%  io 0%  stall cpu 2ms/s  full mem 1%"
/// (Linux PSI), parts dropped from the right when narrow. False (nothing
/// drawn) on hosts without PSI.
pub(in crate::tui::btop) fn pressure_line(st: &State, s: &mut Screen, g: Reg, right: bool) -> bool {
    let parts = pressure_parts(st, g.cx);
    if parts.len() < 2 {
        return false;
    }
    draw_parts(s, g, &parts, 2, right);
    true
}

/// The CPU time split: "usr 5%  sys 22%  nice 63%  iow 1%  irq 1%" (what the
/// graph's `user`, `system`, `nice`, `iowait` and `irq` choices draw). Empty
/// without the split.
pub(in crate::tui::btop) fn split_parts(st: &State, cx: &Ctx) -> Vec<Part> {
    let d = &st.dir;
    let mut parts: Vec<Part> = Vec::new();
    for (name, key) in [("usr", "cpu.usr"), ("sys", "cpu.sys"), ("nice", "cpu.nice"), ("iow", "cpu.iow"), ("irq", "cpu.irq")] {
        if let Some(v) = d.get(key) {
            parts.push((sf!(40, "{name} {v:.0}%"), cx.pct_style(Some(v))));
        }
    }
    parts
}

pub(in crate::tui::btop) fn split_line(st: &State, s: &mut Screen, g: Reg, right: bool) -> bool {
    let parts = split_parts(st, g.cx);
    if parts.len() < 2 {
        return false;
    }
    draw_parts(s, g, &parts, 2, right);
    true
}

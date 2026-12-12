//! The CPU box and the GPU rows and box.

use super::*;

/// "E 36% P 27% · max c2 57% · 3 of 12 ≥90%".
fn core_summary(st: &State, nc: usize) -> crate::tui::SBuf<128> {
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

pub(super) struct GpuRow<'a> {
    label: crate::tui::SBuf<8>,
    prefix: &'a str,
    util: Option<f64>,
    used: Option<f64>,
    total: Option<f64>,
    temp: Option<f64>,
    watts: Option<f64>,
    gi: usize,
    kind: GpuKind,
}

pub(super) fn gpu_rows<'a>(st: &'a State<'_>) -> Vec<GpuRow<'a>> {
    let d = &st.dir;
    let ng = st.gpus().count();
    st.gpus()
        .enumerate()
        .map(|(gi, g)| {
            let pre = g.prefix;
            let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
            let (_, used, total) = g.kind.mem_keys();
            let temp = d.gpu_temp(g.kind, pre);
            let watts = match g.kind {
                GpuKind::Nvidia | GpuKind::Other => k("pw"),
                GpuKind::Amd => d.get("p.apu.gfx").or_else(|| k("pw")),
                GpuKind::Apple => d.get("p.gpu"),
            };
            GpuRow {
                label: if ng > 1 { sf!(8, "GPU{gi}") } else { sf!(8, "GPU") },
                prefix: pre,
                util: k("u"),
                used: k(used),
                total: k(total),
                temp,
                watts,
                gi,
                kind: g.kind,
            }
        })
        .collect()
}

/// `with_gpu`: the GPU rows, detail lines and the mirrored GPU graph are
/// drawn here (false when the dedicated GPU box is on).
pub(super) fn cpu_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, narrow: bool, with_gpu: bool, hits: &mut Hits) {
    let d = &st.dir;
    let th = cx.th;
    let col = th.cpu_box;
    let in_ = box_(cx, s, r, col, BOX_CPU, "cpu");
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
        } else if cx.o.update_ms > 0 {
            sf!(24, "{}", btheme::update_ms_label(cx.o.update_ms))
        } else {
            sf!(24, "{}s", st.interval_s)
        };
        let mut end = r.w - 1;
        let zw = tag_r(cx, s, r, end, 0, col, &[(&zl, cx.title_st())], false);
        if zw > 0 {
            hits.add(r.x + end - zw, r.y, zw, 1, if st.zoomed() { Act::Key(b'L') } else { Act::HelpOpt(11) });
        }
        end = end.saturating_sub(zw);
        if cx.o.battery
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
                tag(cx, s, r, bx, 0, col, &[(&bt, cx.title_st())], false);
                // the meter sits inside the tag, before its closing corner
                let mx = bx + 1 + ulen(&bt);
                cx.reg(r).put(s, mx + mw, 0, '┌', st_(col));
                graph::meter(s, r.x + mx, r.y, mw, Some(b), graph::MeterOpts { grad: th.cpu, empty: th.meter_bg, reverse: true });
                end = bx;
            } else if end > x + short + 1 {
                end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(bt_short, cx.title_st())], false));
            } else if pct_only < short && end > x + pct_only + 1 {
                end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&bt_pct, cx.title_st())], false));
            } else {
                // skinny: "■100%"
                let tiny = sf!(16, "{sym}{b:.0}%");
                if end > x + ulen(&tiny) + 3 {
                    end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&tiny, cx.title_st())], false));
                }
            }
        }
        if let Some(w) = st.power(&|n| d.get(n)).total {
            let tx = sf!(24, "↯{}", watts_str(w));
            // power does not squeeze the host name (only the battery may)
            if end > hx + host_w + ulen(&tx) + 3 {
                end = end.saturating_sub(tag_r(cx, s, r, end, 0, col, &[(&tx, cx.warn_st())], false));
            }
        }
        // host, truncated to the room the right-hand tags left (tappable -> next host)
        {
            let room = end.saturating_sub(hx + 1);
            x = hx;
            let tw = if host_w <= room {
                tag(cx, s, r, hx, 0, col, &[(&host, cx.title_st()), (&cl, cx.gtext())], false)
            } else if room >= 5 {
                tag(cx, s, r, hx, 0, col, &[(cut(&host, room - 2), cx.title_st())], false)
            } else {
                0
            };
            if tw > 0 && st.hosts.len() > 1 {
                hits.add(r.x + hx, r.y, tw, 1, Act::Key(b'\t'));
            }
            x += tw;
        }
        // active alerts (a daemon with alert rules): `!` lists them
        if let Some(m) = super::super::alertsview::mark(&st.alerts)
            && end > x + ulen(&m) + 3
        {
            let mw = tag(cx, s, r, x, 0, col, &[(&m, cx.warn_st())], false);
            hits.add(r.x + x, r.y, mw, 1, Act::Key(b'!'));
            x += mw;
        }
        let tm = sys::local_tm(if st.last_t > 0 { st.last_t } else { sys::now() });
        let clock = sf!(16, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec);
        let cw = ulen(&clock) + 2;
        let clk_x = r.w.saturating_sub(cw) / 2;
        if clk_x > x + 1 && clk_x + cw + 1 < end {
            tag(cx, s, r, clk_x, 0, col, &[(&clock, cx.title_st())], false);
        }
    }
    if st.zoomed() && !cx.bare {
        let (a, b) = (sys::fmt_local(st.z.start), sys::fmt_local(st.z.end));
        let zl = sf!(80, "{} → {} ({})", a.get(5..).unwrap_or(""), b.get(5..).unwrap_or(""), st.z.tier);
        tag(cx, s, r, 2, r.h - 1, col, &[(&zl, cx.warn_st())], true);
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
            in_.text(s, 0, y, &core_summary(st, nc), cx.gtext());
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
    // per-core temperatures only where the host reports them
    let temp_on = cx.o.coretemp && d.has("t.c.0");
    let max_panel = in_.r.w * 48 / 100;
    // no more columns than the panel has room for, each with its name and
    // % (a short box shows the first cores rather than none legibly)
    let min_ew = lw + 1 + 5 + if temp_on { 1 + 5 + 6 } else { 0 };
    cols = cols.min((max_panel.saturating_sub(1) / (min_ew + 1)).max(1));
    let core_rows = if nc == 0 { 0 } else { avail_rows.min(nc.div_ceil(cols)) };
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
    frame(cx, s, pr, th.div_line);
    let pin = cx.reg(pr).sub(1, 1, pr.w.saturating_sub(2), pr.h.saturating_sub(2));
    {
        let model = st.cpu_model();
        let freq = match d.get("cpu.mhz").filter(|_| cx.o.cpu_freq) {
            Some(m) if m >= 1000.0 => sf!(24, "{:.1} GHz", m / 1000.0),
            Some(m) => sf!(24, "{m:.0} MHz"),
            None => sf!(24, ""),
        };
        let fw = if freq.is_empty() { 0 } else { ulen(&freq) + 3 };
        let mlen = model.len().min(pr.w.saturating_sub(fw + 6));
        tag(cx, s, pr, 2, 0, th.div_line, &[(cut(&model, mlen), cx.title_st())], false);
        if !freq.is_empty() {
            tag_r(cx, s, pr, pr.w - 1, 0, th.div_line, &[(&freq, cx.title_st())], false);
        }
        let sum = core_summary(st, nc);
        if !sum.is_empty() && pr.h > 2 {
            tag(cx, s, pr, 2, pr.h - 1, th.div_line, &[(&sum, cx.gtext())], true);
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
                pin.put(s, x0 - 1, y + row, '│', cx.div_st());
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
    let cx = g.cx;
    let d = &st.dir;
    let pre = &row.prefix;
    let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
    let mut parts: Vec<crate::tui::SBuf<48>> = Vec::new();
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
fn dot_parts<'p>(s: &mut Screen, g: Reg, mut x: usize, y: usize, parts: impl Iterator<Item = (&'p str, Style)>) {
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
pub(super) fn gpu_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect) {
    let in_ = box_(cx, s, r, cx.th.cpu_box, BOX_GPU, "gpu");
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

/// The dim detail parts of a GPU section, most useful first, each with
/// whether it is a warning (throttling).
pub(super) fn gpu_info_parts(st: &State, cx: &Ctx, row: &GpuRow) -> Vec<(crate::tui::SBuf<40>, bool)> {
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
        parts.push((sf!(40, "shared {}/{}", cx.mib(u), cx.mib(tt)), false));
    }
    if let Some(p) = k("ps") {
        parts.push((sf!(40, "P{:.0}", p), false));
    }
    parts
}

/// One GPU's section of the GPU box (see gpu_box).
fn gpu_section(st: &State, s: &mut Screen, g: Reg, row: &GpuRow) {
    let cx = g.cx;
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
        Some(gp) if cx.privacy < 2 => sf!(48, "{}", gp.name),
        _ => sf!(48, "{}", &*row.label),
    };
    let util = if st.zoomed() { crate::tui::last_z(&st.z.gpu[row.gi][..st.z.n]) } else { row.util };
    let pct = pct_txt(util, "-");
    let temp = row.temp.map_or(sf!(16, ""), |c| cx.temp(c));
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
    g.graph_at(s, 0, 1, w, gh, &pick(st, &st.h_gpu[row.gi], &z.gpu[row.gi][..z.n]), graph::Opts { grad: cx.th.cpu, ..graph::Opts::default() });
    let mut y = 1 + gh;
    if mem_on && let Some((u, tt)) = mem {
        let right = sf!(40, "{}/{}", cx.mib(u), cx.mib(tt));
        meter_line(s, g.sub(0, y, w, 1), mlabel, Some(100.0 * u / tt), &track(st, &sf!(32, "{pre}.{mused}")), tt, &right);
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
fn cpu_graph(st: &State, s: &mut Screen, g: Reg, ng: usize, chip: bool) {
    let cx = g.cx;
    let (w, h) = (g.r.w, g.r.h);
    if w == 0 || h == 0 {
        return;
    }
    cpu_graph_body(st, s, g, ng);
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
        let mw = ulen(&model);
        if w >= used + mw + 3 {
            g.text(s, w - mw - 1, h - 1, &model, cx.gtext());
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
    let cx = g.cx;
    let (w, h) = (g.r.w, g.r.h);
    let bo = cx.o;
    let up_src = cpu_stat_src(st, bo.cpu_upper);
    let grad = cx.th.cpu;
    let o = graph::Opts { grad, ..graph::Opts::default() };
    let lower_dir = if bo.invert_lower { graph::Dir::Down } else { graph::Dir::Up };
    if bo.single_graph || h < 4 {
        g.graph_at(s, 0, 0, w, h, &up_src, o);
        return;
    }
    let z = &st.z;
    let mut gpu_ms = MaxSrc::default();
    for gi in 0..ng.min(crate::tui::MAX_GPUS) {
        gpu_ms.push(pick(st, &st.h_gpu[gi], &z.gpu[gi][..z.n]));
    }
    let draw_split = |s: &mut Screen, lbl: &str, dn_src: &dyn Src| {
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

pub(super) fn spark_opts(cx: &Ctx, grad: Grad) -> graph::Opts {
    graph::Opts { grad, color: ColorBy::Value, baseline: Some(cx.th.inactive_fg), ..graph::Opts::default() }
}

/// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W": meter, %, temperature history and
/// temperature, package power.
pub(super) fn cpu_line(st: &State, s: &mut Screen, g: Reg) {
    let cx = g.cx;
    let d = &st.dir;
    let w = g.r.w;
    let cpu = d.get("cpu");
    let temp = d.get("t.cpu");
    let ttxt = temp.map_or(sf!(16, ""), |c| cx.temp(c));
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
    g.text_r(s, (x + 5).min(w), 0, &pt, cx.pct_style(cpu));
    x += 5;
    if spark > 0 {
        g.graph_at(s, x + 1, 0, spark, 1, &track(st, "t.cpu"), spark_opts(cx, cx.th.temp));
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

/// "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
#[allow(clippy::too_many_arguments)]
fn core_entry(st: &State, s: &mut Screen, g: Reg, i: usize, lw: usize, gw: usize, temp_on: bool) {
    let cx = g.cx;
    g.text(s, 0, 0, &sf!(8, "C{i}"), BOLD);
    let mut x = lw + 1;
    let name = sf!(16, "c.{i}");
    if gw > 0 {
        g.graph_at(s, x, 0, gw, 1, &track(st, &name), spark_opts(cx, cx.th.cpu));
        x += gw;
    }
    let v = st.dir.get(&name);
    g.text_r(s, x + 5, 0, &pct_txt(v, ""), cx.pct_style(v));
    x += 5;
    if temp_on {
        let tname = sf!(16, "t.c.{i}");
        if x + 6 <= g.r.w {
            g.graph_at(s, x + 1, 0, 5, 1, &track(st, &tname), spark_opts(cx, cx.th.temp));
        }
        x += 6;
        if let Some(c) = st.dir.get(&tname) {
            g.text_r(s, g.r.w.min(x + 6), 0, &cx.temp(c), cx.temp_style(c));
        }
    }
}

fn e_break(st: &State) -> Option<usize> {
    st.info.num("cores.e").map(|e| e.max(0.0) as usize)
}

/// Core `i`'s compact number and its value.
fn core_number(st: &State, i: usize) -> (Option<f64>, crate::tui::SBuf<8>) {
    let v = st.dir.get(&sf!(16, "c.{i}"));
    (v, sf!(8, "{:.0}", v.unwrap_or(0.0).clamp(0.0, 100.0)))
}

/// Rows of the compact per-core numbers ("51 50 │ 72 53 ...") at width w.
fn core_number_rows(st: &State, nc: usize, w: usize) -> usize {
    if nc == 0 {
        return 0;
    }
    let mut wr = CoreWrap::new(w, e_break(st));
    for i in 0..nc {
        wr.place(i, core_number(st, i).1.len());
    }
    wr.row + 1
}

fn core_numbers(st: &State, s: &mut Screen, g: Reg, nc: usize) -> usize {
    let cx = g.cx;
    if nc == 0 {
        return 0;
    }
    let mut wr = CoreWrap::new(g.r.w, e_break(st));
    for i in 0..nc {
        let (v, txt) = core_number(st, i);
        let (_, sep_x, x) = wr.place(i, txt.len());
        if wr.row >= g.r.h {
            return wr.row;
        }
        if let Some(sx) = sep_x {
            g.put(s, sx, wr.row, '│', PLAIN);
        }
        g.text(s, x, wr.row, &txt, cx.pct_style(v));
    }
    wr.row + 1
}

/// "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W": meter, %, utilization
/// history, memory, temperature history and temperature, power; fields go
/// from the right when narrow.
pub(super) fn gpu_line(st: &State, s: &mut Screen, g: Reg, row: &GpuRow) {
    let cx = g.cx;
    let w = g.r.w;
    let mem = match (row.used, row.total) {
        (Some(u), Some(tt)) => sf!(32, "{}/{}", cx.mib(u), cx.mib(tt)),
        _ => sf!(32, ""),
    };
    let temp = row.temp.map_or(sf!(16, ""), |c| cx.temp(c));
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
    g.text_r(s, (x + 5).min(w), 0, &pct_txt(row.util, ""), cx.pct_style(row.util));
    x += 5;
    if lens[0] > 0 {
        let z = &st.z;
        g.graph_at(s, x + 1, 0, 5, 1, &pick(st, &st.h_gpu[row.gi], &z.gpu[row.gi][..z.n]), spark_opts(cx, cx.th.cpu));
        x += 6;
    }
    if lens[1] > 0 {
        x += 1;
        x += g.text(s, x, 0, &mem, PLAIN);
    }
    if lens[2] > 0 {
        g.graph_at(s, x + 1, 0, 5, 1, &track(st, &sf!(32, "{}.t", row.prefix)), spark_opts(cx, cx.th.temp));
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

/// "Load avg: 9.32 9.42 9.36", right-aligned in the info box.
fn load_line(st: &State, s: &mut Screen, g: Reg, right: bool) {
    let cx = g.cx;
    let d = &st.dir;
    let Some(l1) = d.get("load1") else { return };
    let txt = match d.get("load5") {
        Some(l5) => sf!(64, "{l1:.2} {l5:.2} {:.2}", d.get("load15").unwrap_or(0.0)),
        None => sf!(64, "{l1:.2}"),
    };
    let nc = st.info.num("cores").unwrap_or(1.0);
    let x0 = if right { g.r.w.saturating_sub(10 + ulen(&txt)) } else { 0 };
    let x = x0 + g.text(s, x0, 0, "Load avg: ", PLAIN);
    g.text(s, x, 0, &txt, cx.pct_style(Some(100.0 * l1 / nc.max(1.0))));
}

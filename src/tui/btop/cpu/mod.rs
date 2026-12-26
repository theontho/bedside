//! The CPU box and the GPU rows and box.

use super::*;
use crate::proto::marks::MarkKind;

/// Core cluster letter for logical CPU `i` out of `nc`:
/// - `'E'` (efficiency), `'S'` (super), or `'P'` (performance) when the host
///   advertises heterogeneous core clusters;
/// - `'C'` on homogeneous hosts or when no valid cluster layout is advertised.
///
/// Reads `cores.types` (one char per logical CPU: `E`/`P`/`S`/`C`, supporting
/// any cluster count or ordering such as P-first Intel Hybrid or Snapdragon X2),
/// then `cores.e`/`cores.s` prefix counts (Apple Silicon M1–M6: `E`, `S`, `P`).
pub(super) fn core_kind(st: &State, i: usize, nc: usize) -> char {
    if i >= nc {
        return 'C';
    }
    if let Some(types) = st.info.get("cores.types") {
        let b = types.trim().as_bytes();
        if b.len() >= nc {
            return match b[i].to_ascii_uppercase() {
                b'E' => 'E',
                b'P' => 'P',
                b'S' => 'S',
                _ => 'C',
            };
        }
    }
    let e = st.info.num("cores.e").map_or(0, |v| v.max(0.0) as usize);
    if e == 0 || e >= nc {
        return 'C';
    }
    if i < e {
        return 'E';
    }
    let s = st.info.num("cores.s").map_or(0, |v| v.max(0.0) as usize);
    if s > 0 && e.checked_add(s).is_some_and(|es| es <= nc && i < es) {
        return 'S';
    }
    'P'
}

/// Short label for logical CPU `i`: `"E0"`, `"S6"`, `"P8"` on hybrid CPUs,
/// or `"C0"`, `"C1"`, ... on homogeneous CPUs.
pub(super) fn core_label(st: &State, i: usize) -> crate::tui::SBuf<8> {
    let nc = st.info.num("cores").map_or(usize::MAX, |n| n.max(0.0) as usize);
    sf!(8, "{}{i}", core_kind(st, i, nc))
}

/// Whether any logical CPU currently has a live per-core temperature (`t.c.N`).
fn has_core_temps(d: &crate::tui::Dir, nc: usize) -> bool {
    (0..nc.min(512)).any(|i| d.get(&sf!(16, "t.c.{i}")).is_some())
}

/// Styled segments of the CPU core summary line (inner CPU panel bottom border
/// and narrow-mode summary row). Cluster temperatures (`t.cpu.{e,s,p}`) are
/// included and color-coded only when per-core `t.c.N` sensors are absent.
struct CoreSummary {
    parts: [crate::tui::SBuf<40>; 10],
    styles: [Style; 10],
    len: usize,
}

impl CoreSummary {
    fn new() -> Self {
        Self { parts: std::array::from_fn(|_| crate::tui::SBuf::new()), styles: [PLAIN; 10], len: 0 }
    }

    fn push(&mut self, text: crate::tui::SBuf<40>, style: Style) {
        if !text.is_empty() && self.len < self.parts.len() {
            self.parts[self.len] = text;
            self.styles[self.len] = style;
            self.len += 1;
        }
    }

    fn width(&self) -> usize {
        self.parts[..self.len].iter().map(|p| ulen(p)).sum()
    }
}

fn build_core_summary(st: &State, cx: &Ctx, nc: usize, max_w: Option<usize>) -> CoreSummary {
    if nc == 0 {
        return CoreSummary::new();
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
    if let Some(mx) = d.get("cpu.max") {
        topv = mx;
    }
    let top_k = core_kind(st, top, nc);
    let top_ch = if top_k == 'C' { 'c' } else { top_k };
    let show_temps = cx.o.coretemp && !has_core_temps(d, nc);
    let tiers: [(&str, Option<f64>, Option<f64>); 3] = [
        ("E", d.get("cpu.e"), show_temps.then(|| d.get("t.cpu.e")).flatten()),
        ("S", d.get("cpu.s"), show_temps.then(|| d.get("t.cpu.s")).flatten()),
        ("P", d.get("cpu.p"), show_temps.then(|| d.get("t.cpu.p")).flatten()),
    ];
    let n_usage = tiers.iter().filter(|(_, u, _)| u.is_some()).count();
    let n_active = tiers.iter().filter(|(_, u, t)| u.is_some() || t.is_some()).count();
    let has_temps = tiers.iter().any(|(_, _, t)| t.is_some());
    let has_usage = n_usage >= 2 || (has_temps && n_active >= 2);
    let dim = cx.gtext();

    let compose = |with_usage: bool, with_temps: bool, with_max: bool, with_hot: bool| -> CoreSummary {
        let mut out = CoreSummary::new();
        let mut wrote_cluster = false;
        if with_usage || with_temps {
            let mut buf = crate::tui::SBuf::<40>::new();
            for &(lbl, u, t) in &tiers {
                let u = with_usage.then_some(u).flatten();
                let t = with_temps.then_some(t).flatten();
                if u.is_none() && t.is_none() {
                    continue;
                }
                if wrote_cluster {
                    let _ = write!(buf, " ");
                }
                match (u, t) {
                    (Some(u), Some(tc)) => {
                        let _ = write!(buf, "{lbl} {u:.0}% ");
                        out.push(buf, dim);
                        buf = crate::tui::SBuf::new();
                        out.push(sf!(40, "{}", cx.temp(tc)), cx.temp_style(tc));
                    }
                    (Some(u), None) => {
                        let _ = write!(buf, "{lbl} {u:.0}%");
                    }
                    (None, Some(tc)) => {
                        let _ = write!(buf, "{lbl} ");
                        out.push(buf, dim);
                        buf = crate::tui::SBuf::new();
                        out.push(sf!(40, "{}", cx.temp(tc)), cx.temp_style(tc));
                    }
                    (None, None) => {}
                }
                wrote_cluster = true;
            }
            if !buf.is_empty() {
                out.push(buf, dim);
            }
        }
        if with_max {
            let sep = if wrote_cluster { " · " } else { "" };
            out.push(sf!(40, "{sep}max {top_ch}{top} {topv:.0}%"), dim);
            if with_hot && hot > 0 {
                out.push(sf!(40, " · {hot} of {nc} ≥90%"), dim);
            }
        }
        out
    };

    let fits = |cs: &CoreSummary| max_w.is_none_or(|w| cs.width() <= w);
    if hot > 0 {
        let full = compose(has_usage, has_temps, true, true);
        if fits(&full) {
            return full;
        }
    }
    let base = compose(has_usage, has_temps, true, false);
    if fits(&base) {
        return base;
    }
    if has_temps {
        // Keep color-coded cluster temps when width is tight (individual core % is already visible).
        if has_usage {
            let clusters_only = compose(true, true, false, false);
            if fits(&clusters_only) {
                return clusters_only;
            }
        }
        let temps_only = compose(false, true, false, false);
        if fits(&temps_only) {
            return temps_only;
        }
        if n_usage >= 2 {
            let usage_max = compose(true, false, true, false);
            if fits(&usage_max) {
                return usage_max;
            }
        }
    }
    compose(false, false, true, false)
}

/// Plain-text core summary from [`build_core_summary`], used by unit tests.
#[cfg(test)]
pub(super) fn core_summary_fit(st: &State, nc: usize, w: usize) -> crate::tui::SBuf<128> {
    let cs = build_core_summary(st, &Ctx::DEFAULT, nc, Some(w));
    let mut out = crate::tui::SBuf::<128>::new();
    for part in &cs.parts[..cs.len] {
        let _ = write!(out, "{part}");
    }
    out
}

fn count_cores(st: &State) -> usize {
    (0..512).take_while(|n| st.dir.has(&sf!(16, "c.{n}"))).count()
}

fn cpu_watts(st: &State) -> Option<f64> {
    let d = &st.dir;
    d.get("p.pkg").or_else(|| d.get("p.apu.cpu")).or_else(|| d.get("p.cpu"))
}

pub(super) struct GpuRow<'a> {
    /// What the row is labelled with: the model when there is room (see
    /// fit_gpu_labels), else "GPU" or "GPU0".
    label: crate::tui::SBuf<48>,
    /// The label column's width, shared by the rows so their meters line up.
    lw: usize,
    generic: crate::tui::SBuf<8>,
    /// The model (None at privacy 2), and whether another GPU has the same
    /// (as shortened: "NVIDIA GeForce RTX 3090" and "RTX 3090" are the same).
    name: Option<&'a str>,
    dup: bool,
    prefix: &'a str,
    util: Option<f64>,
    used: Option<f64>,
    total: Option<f64>,
    temp: Option<f64>,
    watts: Option<f64>,
    gi: usize,
    kind: GpuKind,
}

impl GpuRow<'_> {
    fn named(&self) -> bool {
        *self.label != *self.generic
    }

    /// The model at tier 0 (as named) or 1 (vendor words dropped), with
    /// "#1" after it when another GPU has the same model; the generic label
    /// at tier 2 or without a model.
    pub(super) fn name_at(&self, tier: u8) -> crate::tui::SBuf<48> {
        match self.name {
            Some(n) if tier < 2 => {
                let n = if tier == 0 { n } else { short_gpu_name(n) };
                if self.dup {
                    // a long model gives way to the number, which tells the rows apart
                    let num = sf!(8, " #{}", self.gi);
                    sf!(48, "{}{num}", sys::str_prefix(n, 48 - num.len()))
                } else {
                    sf!(48, "{n}")
                }
            }
            _ => sf!(48, "{}", &*self.generic),
        }
    }
}

pub(super) fn gpu_rows<'a>(st: &'a State<'_>) -> Vec<GpuRow<'a>> {
    let d = &st.dir;
    let ng = st.gpus().count();
    let names: Vec<Option<&str>> = (0..ng).map(|gi| st.gpu_name(gi)).collect();
    st.gpus()
        .enumerate()
        .map(|(gi, g)| {
            let pre = g.prefix;
            let k = |suf: &str| d.get(&sf!(32, "{pre}.{suf}"));
            let (_, used, total) = g.kind.mem_keys();
            let temp = d.gpu_temp(g.kind, pre);
            let watts = match g.kind {
                GpuKind::Nvidia | GpuKind::Other => k("pw").or_else(|| (ng == 1).then(|| d.get("p.gpu")).flatten()),
                GpuKind::Amd => d.get("p.apu.gfx").or_else(|| k("pw")).or_else(|| (ng == 1).then(|| d.get("p.gpu")).flatten()),
                GpuKind::Apple => d.get("p.gpu"),
            };
            let generic = if ng > 1 { sf!(8, "GPU{gi}") } else { sf!(8, "GPU") };
            let name = names[gi];
            GpuRow {
                label: sf!(48, "{}", &*generic),
                lw: (ulen(&generic) + 1).max(4),
                generic,
                name,
                dup: name.is_some_and(|a| names.iter().flatten().filter(|b| short_gpu_name(b) == short_gpu_name(a)).count() > 1),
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

/// Label the GPU rows with their models where a row `w` wide still has
/// room for a meter, the %, memory, temperature and power (the model takes
/// the place of the histories): as named, then without vendor words ("RTX
/// 3090", "M1 Pro GPU"), then that with a meter and the % (the other parts
/// as they fit, memory last to go), else "GPU"/"GPU0". All rows take the
/// same form and label width, so their meters line up.
pub(super) fn fit_gpu_labels(cx: &Ctx, rows: &mut [GpuRow], w: usize) {
    for (tier, all) in [(0u8, true), (1, true), (1, false), (2, false)] {
        let lw = rows.iter().map(|r| ulen(&r.name_at(tier)) + 1).max().unwrap_or(0).max(4);
        if tier == 2 || rows.iter().all(|r| lw + 8 + gpu_right_w(cx, r, all) <= w) {
            for r in rows.iter_mut() {
                r.label = r.name_at(tier);
                r.lw = lw;
            }
            return;
        }
    }
}

#[derive(Clone, Copy)]
struct CpuPanelLayout {
    graph_w: usize,
    panel_w: usize,
    panel_h: usize,
    cols: usize,
    core_rows: usize,
    lw: usize,
    ew: usize,
    gw: usize,
    temp_on: bool,
    det: usize,
    press_on: bool,
    split_on: bool,
}

#[allow(clippy::too_many_arguments)]
fn cpu_panel_layout(st: &State, cx: &Ctx, in_r: Rect, nc: usize, gr: &[GpuRow], has_load: bool, has_npu: bool, solo: bool) -> CpuPanelLayout {
    let d = &st.dir;
    let ng = gr.len();
    let lw = (0..nc).map(|i| ulen(&core_label(st, i))).max().unwrap_or(2).max(3);
    // the GPU detail line is optional: only when the cores still fit in two
    // columns with it
    let base_rows = 1 + ng + usize::from(has_load) + usize::from(has_npu);
    let ndet_rows = gr.iter().filter(|g| has_detail(st, g)).count();
    let det = usize::from(ndet_rows > 0 && in_r.h >= 2 + base_rows + ndet_rows + nc.div_ceil(2));
    let fixed_rows = base_rows + det * ndet_rows;
    let avail_rows = in_r.h.saturating_sub(2 + fixed_rows);
    let mut cols: usize = if nc >= 4 { 2 } else { 1 };
    while avail_rows > 0 && cols * avail_rows < nc {
        cols += 1;
    }
    // per-core temperatures only where the host reports them
    let temp_on = cx.o.coretemp && has_core_temps(d, nc);
    let max_panel = in_r.w * if solo { 54 } else { 48 } / 100;
    // no more columns than the panel has room for, each with its name and
    // % (a short box shows the first cores rather than none legibly)
    let min_ew = lw + 1 + 5 + if temp_on { 1 + 5 + 6 } else { 0 };
    cols = cols.min((max_panel.saturating_sub(1) / (min_ew + 1)).max(1));
    let core_rows = if nc == 0 { 0 } else { avail_rows.min(nc.div_ceil(cols)) };
    // rows the cores leave go to the pressure line, then the CPU split
    let mut spare = in_r.h.saturating_sub(2 + core_rows + fixed_rows);
    let press_on = spare > 0 && has_psi(st);
    spare -= usize::from(press_on);
    let split_on = spare > 0 && split_parts(st, cx).len() > 1;
    let extra_rows = usize::from(press_on) + usize::from(split_on);
    // entry: "C0  ⣀⣀⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣀⣤  56°C"
    let temp_w = if temp_on { 1 + 5 + 6 } else { 0 };
    let mut gw: usize = match (solo, temp_on) {
        (true, true) => 16,
        (true, false) => 22,
        (false, true) => 10,
        (false, false) => 16,
    };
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
    let panel_h = in_r.h.min(2 + core_rows + fixed_rows + extra_rows);
    let graph_w = in_r.w - panel_w;
    CpuPanelLayout { graph_w, panel_w, panel_h, cols, core_rows, lw, ew, gw, temp_on, det, press_on, split_on }
}

pub(super) fn live_interval_ms(st: &State, cx: &Ctx) -> u64 {
    if st.local.is_some() {
        return if cx.o.update_ms > 0 { u64::from(cx.o.update_ms) } else { u64::from(st.interval_s.max(1)) * 1000 };
    }
    if let Some(secs) = st.info.num("interval").filter(|&v| v > 0.0) {
        return ((secs * 1000.0).round() as u64).clamp(1000, 3_600_000);
    }
    if st.interval_s > 0 {
        return u64::from(st.interval_s) * 1000;
    }
    u64::from(st.cfg.interval.max(1)) * 1000
}

fn cpu_top_right_tag(st: &State, cx: &Ctx, graph_w: usize, avail_w: usize) -> crate::tui::SBuf<24> {
    let fits = |s: &str| tag_width(&[(s, PLAIN)]) <= avail_w;
    if st.zoomed() {
        let full = st.zoom_label();
        if fits(&full) {
            return full;
        }
        let short = sf!(24, "{}", st.mode.name());
        return if fits(&short) { short } else { sf!(24, "") };
    }
    let samples = graph_w * cx.o.graph_symbol.cols();
    if samples > 0 {
        let span = crate::tui::live_span_str((samples as u64).saturating_mul(live_interval_ms(st, cx)));
        let full = sf!(24, "live {span}");
        if fits(&full) {
            return full;
        }
        if fits(&span) {
            return span;
        }
    }
    if fits("live") { sf!(24, "live") } else { sf!(24, "") }
}

/// "+2 GPUs": those the TUI has no room for (it shows MAX_GPUS).
fn more_gpus(st: &State) -> crate::tui::SBuf<16> {
    let n = st.info.as_str().lines().filter(|l| l.starts_with("gpu.") && l.contains('=')).count().saturating_sub(crate::tui::MAX_GPUS);
    if n == 0 { crate::tui::SBuf::new() } else { sf!(16, "+{n} GPU{}", if n == 1 { "" } else { "s" }) }
}

/// `with_gpu`: the GPU rows, detail lines and the mirrored GPU graph are
#[allow(clippy::too_many_arguments)]
fn draw_cpu_border_tags(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, col: Ink, graph_w: usize, with_gpu: bool, hits: &mut Hits) {
    let d = &st.dir;
    let th = cx.th;
    let hx = 9;
    let cl = st.cached_label();
    let host = st.host_name();
    let host_w = tag_width(&[(&host, PLAIN), (&cl, PLAIN)]);
    // the right-hand tags may squeeze the host name down to 6 columns (12 on mobile)
    let mut x = hx + host_w.min(if cx.bare { 12 } else { 6 });
    // right to left by priority: live span / zoom window, battery (its meter goes
    // first when short of room), power; the centred clock only takes
    // what is left, so narrow windows keep the battery. In live mode it
    // shows the visible graph timespan ("live 2m16s") and opens sample rate;
    // when zoomed it shows "zoom 1h" and returns to live.
    let mut end = r.w - 1;
    let zl = cpu_top_right_tag(st, cx, graph_w, end.saturating_sub(hx));
    let zw = if zl.is_empty() { 0 } else { tag_r(cx, s, r, end, 0, col, &[(&zl, cx.title_st())], false) };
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
        if !cx.bare && end > x + full + 1 {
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
    if let Some(tx) = crate::tui::power_badge(&st.power(&|n| d.get(n))) {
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
    let more = if with_gpu { more_gpus(st) } else { crate::tui::SBuf::new() };
    if x + ulen(&more) + 3 < end {
        x += tag(cx, s, r, x, 0, col, &[(&more, cx.gtext())], false);
    }
    let tm = sys::local_tm(if st.last_t > 0 { st.last_t } else { sys::now() });
    let clock = sf!(16, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec);
    let cw = ulen(&clock) + 2;
    let clk_x = r.w.saturating_sub(cw) / 2;
    if clk_x > x + 1 && clk_x + cw + 1 < end {
        tag(cx, s, r, clk_x, 0, col, &[(&clock, cx.title_st())], false);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cpu_narrow(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    in_: Reg,
    nc: usize,
    gr: &mut [GpuRow<'_>],
    has_npu: bool,
    has_load: bool,
    hover_left_keep: usize,
    cpu_target: HoverTarget,
    hits: &mut Hits,
    graphs: &mut GraphZones,
) {
    let w = in_.r.w;
    let ng = gr.len();
    fit_gpu_labels(cx, gr, w);
    let num_rows = core_number_rows(st, nc, w);
    let split_graph = !cx.o.single_graph && (ng > 0 || cx.o.cpu_lower != btheme::CpuLower::Auto || cx.o.cpu_upper != btheme::CpuStat::Total);
    let min_gh = if split_graph { 7 } else { 4 };
    let nd = gr.iter().filter(|g| has_detail(st, g)).count();
    let ndet = usize::from(nd > 0 && in_.r.h >= 1 + num_rows + ng + nd + usize::from(has_npu) + usize::from(has_load) + min_gh);
    let mut lines = 1 + num_rows + ng + ndet * nd + usize::from(has_npu) + usize::from(has_load);
    let summary_on = nc > 0 && in_.r.h > lines + min_gh;
    if summary_on {
        lines += 1;
    }
    // the pressure line, then the CPU split, while the graph keeps `min_gh` rows
    let press_on = has_psi(st) && in_.r.h > lines + min_gh;
    lines += usize::from(press_on);
    let split_on = split_parts(st, cx).len() > 1 && in_.r.h > lines + min_gh;
    lines += usize::from(split_on);
    let gh = if in_.r.h > lines + 1 { in_.r.h - lines } else { 1 };
    cpu_graph(st, s, r, in_.sub(0, 0, w, gh), ng, true, hover_left_keep, hits, graphs);
    let mut y = gh;
    if y < in_.r.h {
        cpu_line(st, s, in_.sub(0, y, w, 1), cpu_target, Some(hits), graphs);
        y += 1;
    }
    if split_on && y < in_.r.h && split_line(st, s, in_.sub(0, y, w, 1), false) {
        y += 1;
    }
    if y < in_.r.h {
        y += core_numbers(st, s, in_.sub(0, y, w, in_.r.h - y), nc);
    }
    if summary_on && y < in_.r.h {
        let cs = build_core_summary(st, cx, nc, Some(w));
        let mut sx = 0;
        for i in 0..cs.len {
            if sx >= w {
                break;
            }
            sx += in_.text(s, sx, y, cut(&cs.parts[i], w - sx), cs.styles[i]);
        }
        y += 1;
    }
    for g in gr.iter() {
        if y >= in_.r.h {
            break;
        }
        gpu_line(st, s, in_.sub(0, y, w, 1), g, cpu_target, Some(hits), graphs);
        y += 1;
        if ndet == 1 && y < in_.r.h && gpu_detail(st, s, in_.sub(0, y, w, 1), g) {
            y += 1;
        }
    }
    if has_npu && y < in_.r.h {
        npu_line(st, s, in_.sub(0, y, w, 1), gr.first().map_or(4, |g| g.lw), cpu_target, Some(hits), graphs);
        y += 1;
    }
    if has_load && y < in_.r.h {
        load_line(st, s, in_.sub(0, y, w, 1), false);
        y += 1;
    }
    if press_on && y < in_.r.h {
        pressure_line(st, s, in_.sub(0, y, w, 1), false);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_cpu_wide_panel(
    st: &State,
    cx: &Ctx,
    s: &mut Screen,
    r: Rect,
    main_in: Reg,
    nc: usize,
    gr: &mut [GpuRow<'_>],
    has_npu: bool,
    has_load: bool,
    panel: CpuPanelLayout,
    hover_left_keep: usize,
    cpu_target: HoverTarget,
    hits: &mut Hits,
    graphs: &mut GraphZones,
) {
    let d = &st.dir;
    let th = cx.th;
    let ng = gr.len();
    let CpuPanelLayout { graph_w, panel_w, panel_h, cols, core_rows, lw, ew, gw, temp_on, det, press_on, split_on } = panel;
    cpu_graph(st, s, r, main_in.sub(0, 0, graph_w, main_in.r.h), ng, false, hover_left_keep, hits, graphs);
    let pr = Rect { x: main_in.r.x + graph_w, y: main_in.r.y + (main_in.r.h - panel_h) / 2, w: panel_w, h: panel_h };
    frame(cx, s, pr, th.div_line);
    let pin = cx.reg(pr).sub(1, 1, pr.w.saturating_sub(2), pr.h.saturating_sub(2));
    {
        let model = st.cpu_model();
        let freq = cpu_freq_tag(d, cx.o.cpu_freq, pr.w, model.len());
        let fw = if freq.is_empty() { 0 } else { ulen(&freq) + 3 };
        let mlen = model.len().min(pr.w.saturating_sub(fw + 6));
        tag(cx, s, pr, 2, 0, th.div_line, &[(cut(&model, mlen), cx.title_st())], false);
        if !freq.is_empty() {
            tag_r(cx, s, pr, pr.w - 1, 0, th.div_line, &[(&freq, cx.title_st())], false);
        }
        if pr.h > 2 && pr.w > 5 {
            let cs = build_core_summary(st, cx, nc, Some(pr.w - 5));
            if cs.len > 0 {
                let mut segs: [Seg<'_>; 10] = [("", PLAIN); 10];
                for (slot, (part, &sty)) in segs.iter_mut().zip(cs.parts.iter().zip(&cs.styles)).take(cs.len) {
                    *slot = (part, sty);
                }
                tag(cx, s, pr, 2, pr.h - 1, th.div_line, &segs[..cs.len], true);
            }
        }
    }
    if pin.r.w == 0 || pin.r.h == 0 {
        return;
    }
    let mut y = 0;
    cpu_line(st, s, pin.sub(0, y, pin.r.w, 1), cpu_target, Some(hits), graphs);
    y += 1;
    if split_on && y < pin.r.h && split_line(st, s, pin.sub(0, y, pin.r.w, 1), true) {
        y += 1;
    }
    for i in 0..nc {
        let (Some(c), Some(row)) = (i.checked_div(core_rows), i.checked_rem(core_rows)) else { break };
        if c >= cols || y + row >= pin.r.h {
            continue;
        }
        let x0 = c * (ew + 1);
        if c > 0 {
            pin.put(s, x0 - 1, y + row, '│', cx.div_st());
        }
        core_entry(st, s, r, pin.sub(x0, y + row, ew, 1), nc, i, lw, gw, temp_on, hover_left_keep, hits, graphs);
    }
    y += core_rows;
    if has_load && y < pin.r.h {
        load_line(st, s, pin.sub(0, y, pin.r.w, 1), true);
        y += 1;
    }
    if press_on && y < pin.r.h && pressure_line(st, s, pin.sub(0, y, pin.r.w, 1), true) {
        y += 1;
    }
    fit_gpu_labels(cx, gr, pin.r.w);
    for g in gr.iter() {
        if y >= pin.r.h {
            break;
        }
        gpu_line(st, s, pin.sub(0, y, pin.r.w, 1), g, cpu_target, Some(hits), graphs);
        y += 1;
        if det == 1 && y < pin.r.h && gpu_detail(st, s, pin.sub(0, y, pin.r.w, 1), g) {
            y += 1;
        }
    }
    if has_npu && y < pin.r.h {
        npu_line(st, s, pin.sub(0, y, pin.r.w, 1), gr.first().map_or(4, |g| g.lw), cpu_target, Some(hits), graphs);
    }
}

/// drawn here (false when the dedicated GPU box is on).
#[allow(clippy::too_many_arguments)]
pub(super) fn cpu_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, narrow: bool, with_gpu: bool, solo: bool, hits: &mut Hits, graphs: &mut GraphZones) {
    let d = &st.dir;
    let th = cx.th;
    let col = th.cpu_box;
    let in_ = box_(cx, s, r, col, BOX_CPU, "cpu");
    if in_.r.w == 0 || in_.r.h == 0 {
        return;
    }
    let solo_telem_h = if solo && !narrow && !cx.bare && in_.r.w >= 70 && in_.r.h >= 16 { 3 } else { 0 };
    let main_in = in_.sub(0, 0, in_.r.w, in_.r.h.saturating_sub(solo_telem_h));
    let nc = count_cores(st);
    let mut gr = if with_gpu { gpu_rows(st) } else { Vec::new() };
    let has_npu = d.has("npu.u");
    let has_load = d.has("load1");
    let panel = (!narrow).then(|| cpu_panel_layout(st, cx, main_in.r, nc, &gr, has_load, has_npu, solo));
    let graph_w = panel.as_ref().map_or(main_in.r.w, |p| p.graph_w);
    draw_cpu_border_tags(st, cx, s, r, col, graph_w, with_gpu, hits);
    let zoom_tag_w = if st.zoomed() && !cx.bare {
        let (a, b) = (sys::fmt_local(st.z.start), sys::fmt_local(st.z.end));
        // a window of months: the dates with the year, without the times
        let (a, b) = if st.z.end - st.z.start > 40 * 86400 { (a.get(..10), b.get(..10)) } else { (a.get(5..), b.get(5..)) };
        let since = st.zoom_since().map_or_else(|| sf!(32, ""), |s| sf!(32, " · {s}"));
        let zl = sf!(96, "{} → {} ({}{since})", a.unwrap_or(""), b.unwrap_or(""), st.z.tier);
        tag(cx, s, r, 2, r.h - 1, col, &[(&zl, cx.warn_st())], true)
    } else {
        0
    };
    let hover_left_keep = zoom_tag_w;
    let cpu_target = HoverTarget::Box { r, col: th.cpu_box, bottom_left_keep: hover_left_keep, bare_left_keep: 9 };

    if narrow {
        draw_cpu_narrow(st, cx, s, r, in_, nc, &mut gr, has_npu, has_load, hover_left_keep, cpu_target, hits, graphs);
        return;
    }
    let panel = panel.expect("non-narrow layout");
    draw_cpu_wide_panel(st, cx, s, r, main_in, nc, &mut gr, has_npu, has_load, panel, hover_left_keep, cpu_target, hits, graphs);
    if solo_telem_h > 0 {
        let strip = in_.sub(0, in_.r.h - solo_telem_h, in_.r.w, solo_telem_h);
        draw_solo_cpu_telemetry(st, cx, s, strip, nc);
    }
}

/// Compact 3-row telemetry strip at the bottom of full-screen solo `¹cpu`:
/// per-cluster usage + clocks, SoC/CPU power rails, thermal pressure, procs/threads, and load.
fn draw_solo_cpu_telemetry(st: &State, cx: &Ctx, s: &mut Screen, strip: Reg, nc: usize) {
    let d = &st.dir;
    let w = strip.r.w;
    if strip.r.h < 3 || w < 40 {
        return;
    }
    let hdr = "── CPU Telemetry ";
    let used = strip.text(s, 0, 0, cut(hdr, w), cx.title_st());
    for x in used..w {
        strip.put(s, x, 0, '─', st_(cx.th.div_line));
    }
    let fmt_clk = |mhz: f64| -> crate::tui::SBuf<16> { if mhz >= 1000.0 { sf!(16, "{:.2} GHz", mhz / 1000.0) } else { sf!(16, "{:.0} MHz", mhz) } };
    // Row 1: cluster breakdown, clocks, cluster temps (when per-core t.c.N absent),
    // package temp, thermal state
    type SoloPart = (crate::tui::SBuf<48>, Style, Option<(crate::tui::SBuf<16>, Style)>);
    let show_cluster_temps = cx.o.coretemp && !has_core_temps(d, nc);
    let build_r1 = |with_cluster_temps: bool| -> (Vec<SoloPart>, Option<usize>) {
        let mut items: Vec<SoloPart> = Vec::new();
        for (lbl, u_key, f_key, t_key) in
            [("E-cores", "cpu.e", "cpu.e.mhz", "t.cpu.e"), ("S-cores", "cpu.s", "cpu.s.mhz", "t.cpu.s"), ("P-cores", "cpu.p", "cpu.p.mhz", "t.cpu.p")]
        {
            let u = d.get(u_key);
            let f = d.get(f_key).filter(|&v| v > 0.0);
            let extra = with_cluster_temps.then(|| d.get(t_key)).flatten().map(|t| (cx.temp(t), cx.temp_style(t)));
            match (u, f, extra) {
                (Some(u), Some(f), Some(ex)) => items.push((sf!(48, "{lbl} {u:.0}% {}", fmt_clk(f)), PLAIN, Some(ex))),
                (Some(u), Some(f), None) => items.push((sf!(48, "{lbl} {u:.0}% · {}", fmt_clk(f)), PLAIN, None)),
                (Some(u), None, ex) => items.push((sf!(48, "{lbl} {u:.0}%"), PLAIN, ex)),
                (None, Some(f), ex) => items.push((sf!(48, "{lbl} {}", fmt_clk(f)), PLAIN, ex)),
                (None, None, Some(ex)) => items.push((sf!(48, "{lbl}"), PLAIN, Some(ex))),
                (None, None, None) => {}
            }
        }
        if items.is_empty()
            && let Some(mhz) = d.get("cpu.mhz").filter(|&v| v > 0.0)
        {
            items.push((sf!(48, "Clock {}", fmt_clk(mhz)), PLAIN, None));
        }
        if let Some(t) = d.get("t.cpu") {
            items.push((sf!(48, "Temp {}", cx.temp(t)), cx.temp_style(t), None));
        }
        let mut warn_idx = None;
        if let Some(th) = d.get("thermal") {
            let lvl = th.round() as i64;
            let (lbl, st_) = match lvl {
                0 => ("Thermal nominal", cx.gtext()),
                1 => ("Thermal fair", cx.warn_st()),
                2 => ("Thermal serious", cx.warn_st()),
                _ => ("Thermal critical", cx.warn_st()),
            };
            if lvl >= 1 {
                warn_idx = Some(items.len());
            }
            items.push((sf!(48, "{lbl}"), st_, None));
        }
        if let Some(nb) = d.get("cpu.nbusy") {
            items.push((sf!(48, "Busy {nb:.0}/{nc} cores"), cx.gtext(), None));
        }
        (items, warn_idx)
    };
    let width_upto = |items: &[SoloPart], end: usize| -> usize {
        items[..=end].iter().enumerate().map(|(i, (m, _, ex))| (if i > 0 { 3 } else { 0 }) + ulen(m) + ex.as_ref().map_or(0, |(t, _)| 1 + ulen(t))).sum()
    };
    let (mut r1, warn_idx) = build_r1(show_cluster_temps);
    if show_cluster_temps
        && let Some(wi) = warn_idx
        && width_upto(&r1, wi) > w
    {
        let (compact, cwi) = build_r1(false);
        if cwi.is_some_and(|idx| width_upto(&compact, idx) <= w) {
            r1 = compact;
        }
    }
    let mut x = 0;
    for (i, (main_txt, main_sty, extra)) in r1.iter().enumerate() {
        let sep = if i > 0 { 3 } else { 0 };
        let extra_w = extra.as_ref().map_or(0, |(t, _)| 1 + ulen(t));
        if x + sep + ulen(main_txt) + extra_w > w {
            break;
        }
        if i > 0 {
            x += strip.text(s, x, 1, " · ", cx.gtext());
        }
        x += strip.text(s, x, 1, main_txt, *main_sty);
        if let Some((et, esty)) = extra {
            x += 1 + strip.text(s, x + 1, 1, et, *esty);
        }
    }

    // Row 2: power rails, procs/threads, load averages
    let mut r2: Vec<(crate::tui::SBuf<48>, Style)> = Vec::new();
    for (lbl, key) in [("CPU", "p.cpu"), ("GPU", "p.gpu"), ("ANE", "p.ane"), ("DRAM", "p.dram"), ("Sys", "p.sys")] {
        if let Some(pw) = d.get(key).filter(|&v| v > 0.05) {
            r2.push((sf!(48, "{lbl} {}", watts_str(pw)), PLAIN));
        }
    }
    match (d.get("procs"), d.get("procs.threads")) {
        (Some(p), Some(t)) => r2.push((sf!(48, "Procs {p:.0} · Threads {t:.0}"), cx.gtext())),
        (Some(p), None) => r2.push((sf!(48, "Procs {p:.0}"), cx.gtext())),
        _ => {}
    }
    if let (Some(l1), Some(l5), Some(l15)) = (d.get("load1"), d.get("load5"), d.get("load15")) {
        r2.push((sf!(48, "Load {l1:.2} {l5:.2} {l15:.2}"), cx.gtext()));
    }
    if !r2.is_empty() {
        dot_parts(s, strip, 0, 2, r2.iter().map(|(b, st_)| (&**b, *st_)));
    }
}

/// "NPU ■■■  12% ⣀⣤ 474M/7.8G 36°C 1.2W": utilization, sparkline, memory, temp, power.
fn npu_line(st: &State, s: &mut Screen, g: Reg, lw: usize, target: HoverTarget, hits: Option<&mut Hits>, graphs: &mut GraphZones) {
    let cx = g.cx;
    let d = &st.dir;
    let w = g.r.w;
    let util = if st.zoomed() {
        st.tracks.find("npu.u").and_then(|ti| crate::tui::last_z(&st.tracks.z[ti][..st.z.n.min(st.tracks.z[ti].len())])).or_else(|| d.get("npu.u"))
    } else {
        d.get("npu.u")
    };
    let mem = match (d.get("npu.mem"), d.get("npu.memt")) {
        (Some(u), Some(tt)) if tt > 0.0 => sf!(32, "{}/{}", cx.mib(u), cx.mib(tt)),
        _ => sf!(32, ""),
    };
    let temp = d.get("t.npu");
    let ttxt = temp.map_or_else(|| sf!(16, ""), |c| cx.temp(c));
    let watts = d.get("p.npu").filter(|&v| v > 0.05).map_or_else(|| sf!(16, ""), watts_str);
    let lw = lw.max(4).min(w.saturating_sub(5).max(4));
    let mut lens = [5usize, ulen(&mem), ulen(&ttxt), ulen(&watts)];
    let mut right = 5 + lens.iter().filter(|&&l| l > 0).map(|l| 1 + l).sum::<usize>();
    for k in [3, 2, 1, 0] {
        if lw + 8 + right <= w {
            break;
        }
        if lens[k] > 0 {
            right -= 1 + lens[k];
        }
        lens[k] = 0;
    }
    let mw = w.saturating_sub(lw + right);
    g.text(s, 0, 0, "NPU", BOLD);
    if mw > 0 && lw + mw <= w {
        g.meter_at(s, lw, 0, mw, util);
    }
    let mut x = lw + mw;
    if x + 5 <= w {
        g.text_r(s, x + 5, 0, &pct_txt(util, ""), cx.pct_style(util));
    } else if w >= 5 {
        g.text_r(s, w, 0, &pct_txt(util, ""), cx.pct_style(util));
    }
    x += 5;
    if lens[0] > 0 && x + 6 <= w {
        let src = track(st, "npu.u");
        g.graph_at(s, x + 1, 0, 5, 1, &src, spark_opts(cx, cx.th.cpu));
        let kind = GraphKind::NpuUtilSpark;
        graphs.add(g.r.x + x + 1, g.r.y, 5, 1, kind);
        if let Some(col) = st.hover_col(kind, 5) {
            graph::draw_crosshair(s, g.r.x + x + 1, g.r.y, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            draw_gpu_util_spark_hover(SparkHoverCtx { st, cx, s, target, w: 5, col, hits, graphs: Some(graphs) }, "NPU", &src);
        }
        x += 6;
    }
    if lens[1] > 0 && x + 1 + lens[1] <= w {
        x += 1;
        x += g.text(s, x, 0, &mem, PLAIN);
    }
    if lens[2] > 0 && x + 1 + lens[2] <= w {
        x += 1;
        x += g.text(s, x, 0, &ttxt, cx.temp_style(temp.unwrap_or(0.0)));
    }
    if lens[3] > 0 && x + 1 + lens[3] <= w {
        g.text(s, x + 1, 0, &watts, PLAIN);
    }
}

/// CPU header frequency tag: per-tier Apple Silicon clocks (`E 1.0 S 3.2 P 2.4 GHz`)
/// when active and fitting alongside the CPU model, else the single mean `cpu.mhz`.
pub(super) fn cpu_freq_tag(d: &crate::tui::Dir, enabled: bool, panel_w: usize, model_len: usize) -> crate::tui::SBuf<32> {
    if !enabled {
        return sf!(32, "");
    }
    let tiers =
        [("E", d.get("cpu.e.mhz").filter(|&m| m > 0.0)), ("S", d.get("cpu.s.mhz").filter(|&m| m > 0.0)), ("P", d.get("cpu.p.mhz").filter(|&m| m > 0.0))];
    let n_active = tiers.iter().filter(|(_, v)| v.is_some()).count();
    if n_active >= 2 {
        let mut s = crate::tui::SBuf::<32>::new();
        for (lbl, v) in tiers {
            let Some(m) = v else { continue };
            if !s.is_empty() {
                let _ = write!(s, " ");
            }
            let _ = write!(s, "{lbl} {:.1}", m / 1000.0);
        }
        let _ = write!(s, " GHz");
        if panel_w >= model_len.min(12) + ulen(&s) + 8 {
            return s;
        }
    }
    match d.get("cpu.mhz") {
        Some(m) if m >= 1000.0 => sf!(32, "{:.1} GHz", m / 1000.0),
        Some(m) => sf!(32, "{m:.0} MHz"),
        None => sf!(32, ""),
    }
}

mod rows;
pub(super) use rows::*;

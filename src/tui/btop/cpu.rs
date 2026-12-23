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
    let ng = gr.len();
    let has_npu = d.has("npu.u");
    let has_load = d.has("load1");
    let panel = (!narrow).then(|| cpu_panel_layout(st, cx, main_in.r, nc, &gr, has_load, has_npu, solo));
    let graph_w = panel.as_ref().map_or(main_in.r.w, |p| p.graph_w);
    // top border: host (and cache age), clock, then from the right the
    // live span / zoom window, battery and total power
    {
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
    let zoom_tag_w = if st.zoomed() && !cx.bare {
        let (a, b) = (sys::fmt_local(st.z.start), sys::fmt_local(st.z.end));
        // a window of months: the dates with the year, without the times
        let (a, b) = if st.z.end - st.z.start > 40 * 86400 { (a.get(..10), b.get(..10)) } else { (a.get(5..), b.get(5..)) };
        let since = st.zoom_since().map_or(sf!(32, ""), |s| sf!(32, " · {s}"));
        let zl = sf!(96, "{} → {} ({}{since})", a.unwrap_or(""), b.unwrap_or(""), st.z.tier);
        tag(cx, s, r, 2, r.h - 1, col, &[(&zl, cx.warn_st())], true)
    } else {
        0
    };
    let hover_left_keep = zoom_tag_w;
    let cpu_target = HoverTarget::Box { r, col: th.cpu_box, bottom_left_keep: hover_left_keep, bare_left_keep: 9 };

    if narrow {
        // graph on top, then the CPU line, compact per-core numbers, GPUs, load
        let w = in_.r.w;
        fit_gpu_labels(cx, &mut gr, w);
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
        for g in &gr {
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
        return;
    }

    // inner info box on the right, sized to its content and centred
    let CpuPanelLayout { graph_w, panel_w, panel_h, cols, core_rows, lw, ew, gw, temp_on, det, press_on, split_on } = panel.expect("non-narrow layout");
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
    if pin.r.w > 0 && pin.r.h > 0 {
        let mut y = 0;
        cpu_line(st, s, pin.sub(0, y, pin.r.w, 1), cpu_target, Some(hits), graphs);
        y += 1;
        if split_on && y < pin.r.h && split_line(st, s, pin.sub(0, y, pin.r.w, 1), true) {
            y += 1;
        }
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
                core_entry(st, s, r, pin.sub(x0, y + row, ew, 1), nc, i, lw, gw, temp_on, hover_left_keep, hits, graphs);
            }
            y += core_rows;
        }
        if has_load && y < pin.r.h {
            load_line(st, s, pin.sub(0, y, pin.r.w, 1), true);
            y += 1;
        }
        if press_on && y < pin.r.h && pressure_line(st, s, pin.sub(0, y, pin.r.w, 1), true) {
            y += 1;
        }
        fit_gpu_labels(cx, &mut gr, pin.r.w);
        for g in &gr {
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
    let ttxt = temp.map_or(sf!(16, ""), |c| cx.temp(c));
    let watts = d.get("p.npu").filter(|&v| v > 0.05).map_or(sf!(16, ""), watts_str);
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
            draw_gpu_util_spark_hover(st, cx, s, target, 5, col, "NPU", &src, hits, Some(graphs));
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

/// The GPU details as one dim line under the GPU row: SM clock and throttle
/// reason (NVIDIA), power against its limit, Apple Silicon ANE/media engines,
/// and the shared-memory pool (AMD GTT). False when there is nothing.
fn has_detail(st: &State, row: &GpuRow) -> bool {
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

fn gpu_detail(st: &State, s: &mut Screen, g: Reg, row: &GpuRow) -> bool {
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
pub(super) fn gpu_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, hits: &mut Hits, graphs: &mut GraphZones) {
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
pub(super) fn gpu_info_parts(st: &State, cx: &Ctx, row: &GpuRow) -> Vec<(crate::tui::SBuf<40>, bool)> {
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
fn gpu_section(st: &State, s: &mut Screen, box_r: Rect, g: Reg, row: &GpuRow, hits: &mut Hits, graphs: &mut GraphZones) {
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
        draw_gpu_hover(st, cx, s, box_r, w, col, &row.generic, &src, hits, graphs);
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
                draw_gpu_mem_hover(st, cx, s, box_r, sw, col, &row.generic, mlabel, &msrc, tt, hits, graphs);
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
fn cpu_graph(st: &State, s: &mut Screen, box_r: Rect, g: Reg, ng: usize, chip: bool, left_keep: usize, hits: &mut Hits, graphs: &mut GraphZones) {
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
        let mw = ulen(&model);
        if w >= used + mw + 3 {
            g.text(s, w - mw - 1, h - 1, &model, cx.gtext());
        }
    }
}

/// The marks of the zoomed window: a tick on the graph's top row for each,
/// and under the crosshair what it says.
fn draw_marks(st: &State, s: &mut Screen, g: Reg) {
    let (cx, w) = (g.cx, g.r.w);
    if st.marks.is_empty() || !st.zoomed() || g.r.h < 3 {
        return;
    }
    let tick = if cx.o.graph_symbol == graph::Symbol::Tty { 'v' } else { '▾' };
    for col in 0..w {
        if let Some(m) = st.mark_at(col, w) {
            g.put(s, col, 0, tick, if m.kind == MarkKind::Note { cx.hi_st() } else { cx.gtext() });
        }
    }
    let Some((col, m)) = st.hover_col(GraphKind::Cpu, w).and_then(|c| Some((c, st.mark_at(c, w)?))) else { return };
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

fn cpu_stat_src<'a>(st: &'a State, which: btheme::CpuStat) -> BSrc<'a> {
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

fn cpu_stat_short(which: btheme::CpuStat) -> &'static str {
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
fn cpu_graph_body(st: &State, s: &mut Screen, box_r: Rect, g: Reg, ng: usize, left_keep: usize, hits: &mut Hits, graphs: &mut GraphZones) {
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
            draw_cpu_hover(st, cx, s, box_r, w, col, up_lbl, &up_src, None, left_keep, hits, graphs);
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
            draw_cpu_hover(st, cx, s, box_r, w, col, up_lbl, &up_src, Some((dn_lbl, dn_src)), left_keep, hits, graphs);
        }
    };
    match bo.cpu_lower {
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
        }
        btheme::CpuLower::Gpu => {
            draw_split(s, hits, &gpu_split_label(st, ng, w, bo.cpu_upper.as_str()), "GPU", &gpu_ms);
            return;
        }
        other => {
            let dn_stat = match other {
                btheme::CpuLower::Total => btheme::CpuStat::Total,
                btheme::CpuLower::User => btheme::CpuStat::User,
                btheme::CpuLower::System => btheme::CpuStat::System,
                btheme::CpuLower::Nice => btheme::CpuStat::Nice,
                btheme::CpuLower::Iowait => btheme::CpuStat::Iowait,
                btheme::CpuLower::Irq => btheme::CpuStat::Irq,
                _ => btheme::CpuStat::Total,
            };
            let dn_src = cpu_stat_src(st, dn_stat);
            let lbl = sf!(40, "{} ▲▼ {}", bo.cpu_upper.as_str(), dn_stat.as_str());
            draw_split(s, hits, &lbl, cpu_stat_short(dn_stat), &dn_src);
            return;
        }
    }
    let up = h.div_ceil(2);
    g.graph_at(s, 0, 0, w, up, &up_src, o);
    g.graph_at(s, 0, up, w, h - up, &up_src, graph::Opts { dir: lower_dir, ..o });
    if let Some(col) = hover {
        graph::draw_crosshair(s, g.r.x, g.r.y, h, col, cx.th.hi_fg, cx.o.graph_symbol);
        draw_cpu_hover(st, cx, s, box_r, w, col, up_lbl, &up_src, None, left_keep, hits, graphs);
    }
}

/// The divider label over the GPU half of the CPU graph: "total ▲▼ RTX
/// 3090" naming a lone GPU as the core panel names the CPU (without vendor
/// words when tight), else "total ▲▼ gpu-totals" (several GPUs, privacy 2).
fn gpu_split_label(st: &State, ng: usize, w: usize, upper: &str) -> crate::tui::SBuf<96> {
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

pub(super) fn spark_opts(cx: &Ctx, grad: Grad) -> graph::Opts {
    graph::Opts { grad, color: ColorBy::Value, baseline: Some(cx.th.inactive_fg), ..graph::Opts::default() }
}

/// "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W": meter, %, temperature history and
/// temperature, package power.
pub(super) fn cpu_line(st: &State, s: &mut Screen, g: Reg, target: HoverTarget, hits: Option<&mut Hits>, graphs: &mut GraphZones) {
    let cx = g.cx;
    let d = &st.dir;
    let w = g.r.w;
    let cpu = d.get("cpu");
    let temp = d.get("t.cpu");
    let ttxt = temp.map_or(sf!(16, ""), |c| cx.temp(c));
    let est = st.info.get("power_method") == Some("model");
    let watts = cpu_watts(st).map_or(sf!(16, ""), |w| watts_est_str(w, est));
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
            draw_temp_spark_hover(st, cx, s, target, spark, col, "CPU", &src, hits, Some(graphs));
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
fn core_entry(
    st: &State,
    s: &mut Screen,
    box_r: Rect,
    g: Reg,
    _nc: usize,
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
            draw_core_cpu_hover(st, cx, s, box_r, gw, col, &lbl, &src, t_opt, bottom_left_keep, hits, graphs);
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
                draw_temp_spark_hover(st, cx, s, target, 5, col, &lbl, &tsrc, Some(hits), Some(graphs));
            }
        }
        x += 6;
        if let Some(c) = st.dir.get(&tname) {
            g.text_r(s, g.r.w.min(x + 6), 0, &cx.temp(c), cx.temp_style(c));
        }
    }
}

fn core_tiers(st: &State, nc: usize) -> ([(usize, Option<char>); 4], usize) {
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
fn core_number(st: &State, i: usize) -> (Option<f64>, crate::tui::SBuf<8>) {
    let v = st.dir.get(&sf!(16, "c.{i}"));
    (v, sf!(8, "{:.0}", v.unwrap_or(0.0).clamp(0.0, 100.0)))
}

/// Rows of the compact per-core numbers ("E 51 50 │ P 72 53 ..." or
/// "51 50 72 53 ...") at width w.
fn core_number_rows(st: &State, nc: usize, w: usize) -> usize {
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

fn core_numbers(st: &State, s: &mut Screen, g: Reg, nc: usize) -> usize {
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

type GpuLineParts = (crate::tui::SBuf<32>, crate::tui::SBuf<16>, crate::tui::SBuf<16>, [usize; 5]);

/// A GPU row's memory, temperature and power texts, and the widths of its
/// optional parts (util history, memory, temperature history, temperature,
/// watts; 0 for those it has no data for).
fn gpu_line_parts(cx: &Ctx, row: &GpuRow) -> GpuLineParts {
    let mem = match (row.used, row.total) {
        (Some(u), Some(tt)) => sf!(32, "{}/{}", cx.mib(u), cx.mib(tt)),
        _ => sf!(32, ""),
    };
    let temp = row.temp.map_or(sf!(16, ""), |c| cx.temp(c));
    let watts = row.watts.map_or(sf!(16, ""), watts_str);
    let mut lens = [5, ulen(&mem), 5, ulen(&temp), ulen(&watts)];
    if row.temp.is_none() {
        lens[2] = 0;
    }
    (mem, temp, watts, lens)
}

/// The width of a GPU row's %, and with `all` its memory, temperature and
/// power too (not the histories).
fn gpu_right_w(cx: &Ctx, row: &GpuRow, all: bool) -> usize {
    let lens = gpu_line_parts(cx, row).3;
    let parts = if all { &[lens[1], lens[3], lens[4]][..] } else { &[] };
    5 + parts.iter().filter(|&&l| l > 0).map(|l| 1 + l).sum::<usize>()
}

/// "RTX 3090 ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W": model (or "GPU", see
/// fit_gpu_labels), meter, %, utilization
/// history, memory, temperature history and temperature, power; fields go
/// from the right when narrow.
pub(super) fn gpu_line(st: &State, s: &mut Screen, g: Reg, row: &GpuRow, target: HoverTarget, mut hits: Option<&mut Hits>, graphs: &mut GraphZones) {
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
            draw_gpu_util_spark_hover(st, cx, s, target, 5, col, &row.generic, &src, hits.as_deref_mut(), Some(graphs));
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
            draw_temp_spark_hover(st, cx, s, target, 5, col, &row.generic, &tsrc, hits, Some(graphs));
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
fn load_line(st: &State, s: &mut Screen, g: Reg, right: bool) {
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
fn load_text(st: &State, w: usize) -> Option<(crate::tui::SBuf<64>, crate::tui::SBuf<32>)> {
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
pub(super) type Part = (crate::tui::SBuf<40>, Style);

/// Draw `parts` (each after a gap of `gap` cells) up to the first that does
/// not fit, left-aligned or right-aligned in `g`'s row 0. How many it drew.
pub(super) fn draw_parts(s: &mut Screen, g: Reg, parts: &[Part], gap: usize, right: bool) -> usize {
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
pub(super) fn has_psi(st: &State) -> bool {
    let d = &st.dir;
    d.get("psi.cpu").is_some() || d.get("psi.mem").is_some() || d.get("psi.io").is_some()
}

/// The pressure line's parts, most useful first: "pressure", "cpu 2%",
/// "mem 0%", "io 0%", the largest stall "stall cpu 2ms/s", then the "full"
/// shares (every task stalled) that are not zero.
pub(super) fn pressure_parts(st: &State, cx: &Ctx) -> Vec<Part> {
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
fn pressure_line(st: &State, s: &mut Screen, g: Reg, right: bool) -> bool {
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
pub(super) fn split_parts(st: &State, cx: &Ctx) -> Vec<Part> {
    let d = &st.dir;
    let mut parts: Vec<Part> = Vec::new();
    for (name, key) in [("usr", "cpu.usr"), ("sys", "cpu.sys"), ("nice", "cpu.nice"), ("iow", "cpu.iow"), ("irq", "cpu.irq")] {
        if let Some(v) = d.get(key) {
            parts.push((sf!(40, "{name} {v:.0}%"), cx.pct_style(Some(v))));
        }
    }
    parts
}

fn split_line(st: &State, s: &mut Screen, g: Reg, right: bool) -> bool {
    let parts = split_parts(st, g.cx);
    if parts.len() < 2 {
        return false;
    }
    draw_parts(s, g, &parts, 2, right);
    true
}

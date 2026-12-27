//! The btop view's sensors box (compact multi-column summary and full-screen
//! interactive solo `⁷sensors` table).
use super::SensorSort;
use crate::proto::sensors::{Reading, Unit};
use crate::sys;
use crate::tui::btop::{self, PLAIN, Rect, Reg, Seg};
use crate::tui::input::Act;
use crate::tui::term::{Ink, Screen, Style};
use crate::tui::{State, cut, fmt_cut, sf, ulen};
use std::collections::HashMap;

fn unit_text(cx: &btop::Ctx, e: &Reading) -> crate::tui::SBuf<24> {
    let Some(v) = e.number() else {
        return match e.text() {
            Some(t) if !t.is_empty() => sf!(24, "{}", t),
            _ => sf!(24, "-"),
        };
    };
    match e.unit.name() {
        "C" => sf!(24, "{}", cx.temp(v)),
        "rpm" => sf!(24, "{:.0}rpm", v),
        "V" => sf!(24, "{:.2}V", v),
        "A" => sf!(24, "{:.2}A", v),
        "W" if v.abs() < 10.0 => sf!(24, "{:.2}W", v),
        "W" => sf!(24, "{:.1}W", v),
        "%" => sf!(24, "{:.0}%", v),
        "min" => {
            let m = v.max(0.0) as u64;
            sf!(24, "{}h{:02}m", m / 60, m % 60)
        }
        "mAh" => sf!(24, "{:.0}mAh", v),
        "Wh" => sf!(24, "{:.1}Wh", v),
        "h" => sf!(24, "{:.0}h", v),
        // seconds since an alarm was last seen, 0 while it is on
        "ago" => match v.max(0.0) as u64 {
            0 => sf!(24, "now"),
            s @ ..60 => sf!(24, "{s}s ago"),
            s @ ..3600 => sf!(24, "{}m ago", s / 60),
            s @ ..86400 => sf!(24, "{}h ago", s / 3600),
            s => sf!(24, "{}d ago", s / 86400),
        },
        _ => sf!(24, "{:.0}", v),
    }
}

fn is_drive_warn(txt: &str) -> bool {
    txt.starts_with("warn") || matches!(txt, "DEGRADED" | "FAULTED" | "OFFLINE" | "UNAVAIL" | "degraded" | "inactive")
}

fn value_style(cx: &btop::Ctx, e: &Reading) -> Style {
    if let Some(txt) = e.text()
        && is_drive_warn(txt)
    {
        return cx.warn_st();
    }
    let Some(v) = e.number() else { return cx.inactive() };
    if e.unit == Unit::Celsius {
        return cx.temp_style(v);
    }
    if e.unit == Unit::SecondsAgo && v <= 0.0 {
        return cx.warn_st();
    }
    if let Some(m) = e.max
        && m > 0.0
    {
        return cx.pct_style(Some(100.0 * v / m));
    }
    PLAIN
}

fn first_unit_positions(group: &[Reading]) -> HashMap<&Unit, usize, sys::FastBuildHasher> {
    let mut first = HashMap::default();
    for (i, o) in group.iter().enumerate() {
        first.entry(&o.unit).or_insert(i);
    }
    first
}

/// What a group's reading is sorted by when not all fit, the one to show
/// first highest: an alarm now, temperatures, then readings with a limit
/// by how near they are to it, and the others, unit by unit in the order
/// they came (volts do not compare with watts).
fn urgency<'a>(group: &'a [Reading], first_units: &mut Option<HashMap<&'a Unit, usize, sys::FastBuildHasher>>, e: &Reading) -> (u8, isize, f64) {
    if let Some(txt) = e.text()
        && is_drive_warn(txt)
    {
        return (4, 0, 0.0);
    }
    let Some(v) = e.number() else { return (0, 0, 0.0) };
    if e.unit == Unit::SecondsAgo && v <= 0.0 {
        return (4, 0, 0.0);
    }
    if e.unit == Unit::Celsius {
        return (3, 0, v);
    }
    if let Some(m) = e.max.filter(|&m| m > 0.0) {
        return (2, 0, v / m);
    }
    if e.unit == Unit::Percent {
        return (2, 0, v / 100.0);
    }
    let map = first_units.get_or_insert_with(|| first_unit_positions(group));
    let first = map.get(&e.unit).copied().unwrap_or(0) as isize;
    // of past alarms the latest
    (1, -first, if e.unit == Unit::SecondsAgo { -v } else { v })
}

/// A group's readings by [`urgency`], as indexes into it.
pub(super) fn by_urgency(group: &[Reading]) -> Vec<usize> {
    let mut first_units = None;
    let key: Vec<_> = group.iter().map(|e| urgency(group, &mut first_units, e)).collect();
    let mut v: Vec<usize> = (0..group.len()).collect();
    v.sort_by(|&a, &b| key[b].partial_cmp(&key[a]).unwrap_or(std::cmp::Ordering::Equal));
    v
}

struct GroupSpan<'a> {
    name: &'a str,
    first: usize,
    n: usize,
    shown: usize,
    max: Option<f64>,
    temps: bool,
}

fn collect_sensor_spans(ents: &[Reading]) -> Vec<GroupSpan<'_>> {
    let mut spans: Vec<GroupSpan> = Vec::with_capacity(12);
    for (i, ent) in ents.iter().enumerate() {
        let g = ent.group.name();
        if spans.last().is_none_or(|sp| sp.name != g) {
            if spans.len() == 32 {
                break;
            }
            spans.push(GroupSpan { name: g, first: i, n: 0, shown: 0, max: None, temps: false });
        }
        if let Some(sp) = spans.last_mut() {
            sp.n += 1;
            if let Some(v) = ent.number()
                && ent.unit == Unit::Celsius
            {
                sp.temps = true;
                sp.max = Some(sp.max.map_or(v, |m| m.max(v)));
            }
        }
    }
    spans
}

fn draw_sensors_compact(s: &mut Screen, r: Rect, in_: Reg, ents: &[Reading], spans: &[GroupSpan<'_>], ncols: usize, cw: usize) {
    let cx = in_.cx;
    let col = cx.th.cpu_box;
    let col_reg = |col_i: usize| {
        let x0 = col_i * cw;
        let w = if col_i + 1 == ncols { in_.r.w.saturating_sub(x0) } else { cw.saturating_sub(1) };
        in_.sub(x0, 0, w, in_.r.h)
    };
    let ns = spans.len();
    let shown_groups = ns.min(ncols * in_.r.h);
    for (gi, sp) in spans.iter().take(shown_groups).enumerate() {
        let col_i = gi / in_.r.h;
        let g = col_reg(col_i);
        let y = gi % in_.r.h;
        let best = by_urgency(&ents[sp.first..sp.first + sp.n])
            .into_iter()
            .map(|i| sp.first + i)
            .find(|&e| ents[e].number().is_some() || ents[e].text().is_some_and(is_drive_warn));
        let val = best.map(|e| (unit_text(cx, &ents[e]), value_style(cx, &ents[e])));
        let vw = val.as_ref().map_or(0, |(v, _)| ulen(v).min(g.r.w));
        let name_room = g.r.w.saturating_sub(vw + usize::from(vw > 0));
        let nw = g.text(s, 0, y, cut(sp.name, name_room), cx.title_st());
        let cnt = sf!(16, " {}", sp.n);
        if nw + ulen(&cnt) + usize::from(vw > 0) + vw <= g.r.w {
            g.text(s, nw, y, &cnt, cx.inactive());
        }
        if let Some((v, vst)) = val {
            g.text_r(s, g.r.w, y, cut(&v, g.r.w), vst);
        }
    }
    if ns > shown_groups {
        let tag_s = sf!(24, "+{} more", ns - shown_groups);
        let segs = [(&*tag_s, cx.inactive())];
        if r.w > 13 + btop::tag_width(&segs) {
            btop::tag_r(cx, s, r, r.w.saturating_sub(1), 0, col, &segs, false);
        }
    }
}

/// The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
/// board, power, other, voltage, current) flowing down columns. When not
/// every reading fits, each group shows its hottest (largest) readings and
/// how many more it has. In full-screen solo mode (`solo == true`), shows a
/// scrollable, filterable, sortable table of every single sensor reading.
pub(crate) fn sensors_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, solo: bool) {
    if solo {
        return sensors_box_solo(st, cx, s, r);
    }
    let loading = st.loading_msg();
    st.pv.want_sensors = true;
    let pv = &st.pv;
    let col = cx.th.cpu_box;
    let in_ = btop::box_(cx, s, r, col, btop::BOX_SENSORS, "sensors");
    if in_.r.w < 12 || in_.r.h < 1 {
        return;
    }
    if !pv.have_sensors {
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text_mid(s, m, PLAIN);
        return;
    }
    if pv.ents.is_empty() {
        in_.text(s, 0, 0, "no sensors readable on this host", cx.inactive());
        return;
    }
    let ents = &pv.ents;
    let mut spans = collect_sensor_spans(ents);
    let ns = spans.len();
    const CW_MIN: usize = 24;
    let ncols = (in_.r.w / CW_MIN).clamp(1, 6);
    let cw = in_.r.w / ncols;
    let budget = ncols * in_.r.h;
    if budget < 2 * ns {
        draw_sensors_compact(s, r, in_, ents, &spans, ncols, cw);
        return;
    }
    let col_reg = |col_i: usize| {
        let x0 = col_i * cw;
        let w = if col_i + 1 == ncols { in_.r.w.saturating_sub(x0) } else { cw.saturating_sub(1) };
        in_.sub(x0, 0, w, in_.r.h)
    };
    // one header line per group, then entries round-robin across groups
    let mut left = budget.saturating_sub(ns);
    let mut progress = true;
    while left > 0 && progress {
        progress = false;
        for sp in spans.iter_mut() {
            if left == 0 {
                break;
            }
            if sp.shown < sp.n {
                sp.shown += 1;
                left -= 1;
                progress = true;
            }
        }
    }
    // a group whose header alone would end a column moves to the next one
    let mut col_i = 0;
    let mut cy = 0;
    let mut drawn_groups = 0usize;
    for sp in &spans {
        if col_i >= ncols {
            break;
        }
        if cy + 1 >= in_.r.h && sp.shown > 0 && cy > 0 {
            col_i += 1;
            cy = 0;
            if col_i >= ncols {
                break;
            }
        }
        drawn_groups += 1;
        let g = col_reg(col_i);
        g.text(s, 0, cy, cut(sp.name, g.r.w), cx.title_st());
        if sp.shown < sp.n {
            let more = match sp.max {
                Some(m) if sp.temps => sf!(32, "+{} max {}", sp.n - sp.shown, cx.temp(m)),
                _ => sf!(32, "+{}", sp.n - sp.shown),
            };
            let short = sf!(16, "+{}", sp.n - sp.shown);
            if ulen(sp.name) + 1 + ulen(&more) <= g.r.w {
                g.text_r(s, g.r.w, cy, &more, cx.inactive());
            } else if ulen(sp.name) + 1 + ulen(&short) <= g.r.w {
                g.text_r(s, g.r.w, cy, &short, cx.inactive());
            }
        }
        cy += 1;
        let sorted = if sp.shown < sp.n { by_urgency(&ents[sp.first..sp.first + sp.n]) } else { Vec::new() };
        for (shown, k) in (0..sp.n).enumerate() {
            if shown == sp.shown {
                break;
            }
            let e = sp.first + sorted.get(k).copied().unwrap_or(k);
            if cy >= in_.r.h {
                col_i += 1;
                cy = 0;
                if col_i >= ncols {
                    break;
                }
            }
            let gg = col_reg(col_i);
            let ent = &ents[e];
            let val = unit_text(cx, ent);
            let masked;
            let label: &str = if cx.privacy >= 2 {
                masked = fmt_cut(32, format_args!("{} {}", sp.name, e - sp.first + 1));
                &masked
            } else {
                &ent.label
            };
            let vw = ulen(&val).min(gg.r.w);
            let room = gg.r.w.saturating_sub(vw + 1);
            if room > 0 {
                gg.text(s, 0, cy, cut(label, room), PLAIN);
            }
            gg.text_r(s, gg.r.w, cy, cut(&val, gg.r.w), value_style(cx, ent));
            cy += 1;
        }
    }
    if ns > drawn_groups {
        let tag_s = sf!(24, "+{} more", ns - drawn_groups);
        let segs = [(&*tag_s, cx.inactive())];
        if r.w > 13 + btop::tag_width(&segs) {
            btop::tag_r(cx, s, r, r.w.saturating_sub(1), 0, col, &segs, false);
        }
    }
}

enum SensorLine<'a> {
    GroupHeader { name: &'a str, count: usize, max_temp: Option<f64> },
    Row { idx: usize, group_name: &'a str, group_ord: usize },
}

/// Whether a sensor reading is a repetitive low-level board/PMU/zone/rail
/// entry hidden in solo `⁷sensors` Simple mode (shown with `d` All or when
/// matching an active `/` search).
pub(crate) fn is_detailed_only_sensor(ent: &Reading) -> bool {
    let l = ent.label.as_str();
    let trailing_num = |prefix: &str| l.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
    trailing_num("Power Manager ")
        || trailing_num("Aux Power Manager ")
        || trailing_num("Display Zone ")
        || trailing_num("SoC Virtual ")
        || trailing_num("Power Zone ")
        || l.starts_with("Power Manager Buck")
        || l.starts_with("Power Manager LDO")
        || l.starts_with("Power Manager Switch")
        || l.starts_with("Aux Power Rail")
        || l.starts_with("Aux Power LDO")
        || l.starts_with("Aux Power Switch")
        || l.starts_with("Battery Rail")
        || l.starts_with("CPU Core Rail")
        || l.starts_with("GPU Rail")
        || l.starts_with("SoC Rail")
        || l.starts_with("PMU Die")
}

fn sensor_group_short(name: &str) -> &str {
    match name {
        "memory" => "mem",
        "battery" => "batt",
        "voltage" => "volt",
        "current" => "curr",
        other => other,
    }
}

/// Allocation-free case-insensitive comparison on the common ASCII path.
fn cmp_label_ci(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

/// Filter and order sensor readings into solo-view display lines (with group
/// headers in `SensorSort::Group` mode).
fn build_solo_sensor_lines<'a>(
    ents: &'a [Reading],
    active_group: Option<&str>,
    needle: &str,
    show_all: bool,
    sort: SensorSort,
    privacy: u8,
) -> (Vec<SensorLine<'a>>, usize) {
    let mut group_counts: HashMap<&str, usize, sys::FastBuildHasher> = HashMap::default();
    let mut matched: Vec<(usize, &str, usize)> = Vec::with_capacity(ents.len());
    for (idx, ent) in ents.iter().enumerate() {
        let gname = ent.group.name();
        let ord = {
            let c = group_counts.entry(gname).or_insert(0);
            *c += 1;
            *c
        };
        if !show_all && is_detailed_only_sensor(ent) {
            continue;
        }
        if let Some(ag) = active_group
            && gname != ag
        {
            continue;
        }
        if !needle.is_empty() {
            let label_lc = if privacy >= 2 { format!("{gname} {ord}") } else { ent.label.to_lowercase() };
            if !gname.to_lowercase().contains(needle) && !label_lc.contains(needle) {
                continue;
            }
        }
        matched.push((idx, gname, ord));
    }
    let total_matched = matched.len();
    let mut lines: Vec<SensorLine<'_>> = Vec::with_capacity(total_matched + 16);
    match sort {
        SensorSort::Group => {
            let mut gi = 0;
            while gi < matched.len() {
                let gname = matched[gi].1;
                let start = gi;
                let mut max_temp: Option<f64> = None;
                while gi < matched.len() && matched[gi].1 == gname {
                    let e = &ents[matched[gi].0];
                    if e.unit == Unit::Celsius
                        && let Some(v) = e.number()
                    {
                        max_temp = Some(max_temp.map_or(v, |m| m.max(v)));
                    }
                    gi += 1;
                }
                lines.push(SensorLine::GroupHeader { name: gname, count: gi - start, max_temp });
                for &(idx, gn, ord) in &matched[start..gi] {
                    lines.push(SensorLine::Row { idx, group_name: gn, group_ord: ord });
                }
            }
        }
        SensorSort::Value => {
            let mut first_units = None;
            let keys: Vec<_> = matched.iter().map(|&(idx, _, _)| urgency(ents, &mut first_units, &ents[idx])).collect();
            let mut order: Vec<usize> = (0..matched.len()).collect();
            order.sort_by(|&a, &b| keys[b].partial_cmp(&keys[a]).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(&b)));
            for oi in order {
                let (idx, gn, ord) = matched[oi];
                lines.push(SensorLine::Row { idx, group_name: gn, group_ord: ord });
            }
        }
        SensorSort::Name => {
            let mut order: Vec<usize> = (0..matched.len()).collect();
            order.sort_by(|&a, &b| {
                let (ia, ga, oa) = matched[a];
                let (ib, gb, ob) = matched[b];
                if privacy >= 2 { ga.cmp(gb).then(oa.cmp(&ob)) } else { cmp_label_ci(&ents[ia].label, &ents[ib].label).then(ga.cmp(gb)) }
            });
            for oi in order {
                let (idx, gn, ord) = matched[oi];
                lines.push(SensorLine::Row { idx, group_name: gn, group_ord: ord });
            }
        }
    }
    (lines, total_matched)
}

/// Top-right border tags for solo `⁷sensors`: active filter, clickable sort,
/// clickable Simple/All toggle, and matched/total count.
#[allow(clippy::too_many_arguments)]
fn draw_solo_sensor_border_tags(
    cx: &btop::Ctx,
    s: &mut Screen,
    r: Rect,
    col: Ink,
    hits: &mut crate::tui::input::Hits,
    filter: &str,
    sort: SensorSort,
    detailed: bool,
    hidden_detailed: usize,
    total_matched: usize,
    total_all: usize,
) {
    let mut end = r.w.saturating_sub(1);
    let min_x = 14usize;
    if !filter.is_empty() {
        let fl = sf!(40, "/{}", cut(filter, 18));
        if end > min_x + ulen(&fl) + 3 {
            end = end.saturating_sub(btop::tag_r(cx, s, r, end, 0, col, &[(&fl, cx.hi_st())], false));
        }
    }
    let sort_lbl = sf!(24, "sort:{}", sort.as_str());
    let sort_segs: [Seg; 2] = [("s", cx.hi_st()), (&sf!(24, " {sort_lbl}"), cx.gtext())];
    let sort_w = btop::tag_width(&sort_segs);
    if end > min_x + sort_w {
        let w_drawn = btop::tag_r(cx, s, r, end, 0, col, &sort_segs, false);
        if w_drawn > 0 {
            hits.add(r.x + end - w_drawn, r.y, w_drawn, 1, Act::Key(b's'));
            end = end.saturating_sub(w_drawn);
        }
    }
    if hidden_detailed > 0 {
        let mode_lbl = if detailed { " all" } else { " simple" };
        let det_segs: [Seg; 2] = [("d", cx.hi_st()), (mode_lbl, if detailed { cx.title_st() } else { cx.gtext() })];
        let det_w = btop::tag_width(&det_segs);
        if end > min_x + det_w {
            let w_drawn = btop::tag_r(cx, s, r, end, 0, col, &det_segs, false);
            if w_drawn > 0 {
                hits.add(r.x + end - w_drawn, r.y, w_drawn, 1, Act::Key(b'd'));
                end = end.saturating_sub(w_drawn);
            }
        }
    }
    let cnt_lbl = if total_matched != total_all { sf!(32, "{total_matched}/{total_all}") } else { sf!(32, "{total_all} sensors") };
    if end > min_x + ulen(&cnt_lbl) + 3 {
        btop::tag_r(cx, s, r, end, 0, col, &[(&cnt_lbl, cx.gtext())], false);
    }
}

/// Clickable group filter pill bar (`[all]`, `cpu`, `gpu`, …) on row 0 of solo `⁷sensors`.
fn draw_solo_sensor_pills(
    cx: &btop::Ctx,
    s: &mut Screen,
    in_: Reg,
    hits: &mut crate::tui::input::Hits,
    group_pills: &[(String, usize)],
    visible_total: usize,
    active_group: Option<&str>,
) {
    let mut px = 0usize;
    let max_w = in_.r.w;
    // Build pill list `(act_idx, label, count, is_selected)`: `0` = all, `1 + i` = group_pills[i].
    // On narrow screens put the active group right after `all` so it is always visible.
    let mut ordered: Vec<(usize, &str, usize, bool)> = Vec::with_capacity(group_pills.len() + 1);
    ordered.push((0, "all", visible_total, active_group.is_none()));
    if max_w < 72
        && let Some(ag) = active_group
        && let Some((gi, (gn, cnt))) = group_pills.iter().enumerate().find(|(_, (g, _))| g == ag)
    {
        ordered.push((gi + 1, sensor_group_short(gn), *cnt, true));
    }
    for (gi, (gn, cnt)) in group_pills.iter().enumerate() {
        if !ordered.iter().any(|(ai, _, _, _)| *ai == gi + 1) {
            ordered.push((gi + 1, sensor_group_short(gn), *cnt, active_group == Some(gn.as_str())));
        }
    }
    let show_counts = max_w >= 90;
    for (act_idx, name, cnt, is_sel) in ordered {
        let txt = match (is_sel, show_counts) {
            (true, true) => sf!(24, "[{name}:{cnt}]"),
            (true, false) => sf!(24, "[{name}]"),
            (false, true) => sf!(24, "{name}:{cnt}"),
            (false, false) => sf!(24, "{name}"),
        };
        let tw = ulen(&txt);
        if px + tw > max_w {
            break;
        }
        let sty = if is_sel { cx.hi_st() } else { cx.gtext() };
        let used = in_.text(s, px, 0, &txt, sty);
        if used > 0 {
            hits.add(in_.r.x + px, in_.r.y, used, 1, Act::SensorGroup(act_idx));
        }
        px += used + 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_solo_sensor_table(
    cx: &btop::Ctx,
    s: &mut Screen,
    in_: Reg,
    ents: &[Reading],
    lines: &[SensorLine<'_>],
    scroll: usize,
    head: bool,
    head_y: usize,
    body_y: usize,
    body_h: usize,
    content_w: usize,
    filter: &str,
    detailed: bool,
    hidden_detailed: usize,
) {
    let show_group = content_w >= 34;
    let group_w = if show_group { 10 } else { 0 };
    let val_w = 12usize.min(content_w / 3).max(8);
    let bar_w = if content_w >= 58 { (content_w / 5).clamp(10, 22) } else { 0 };
    let bar_gap = usize::from(bar_w > 0);
    let grp_gap = usize::from(show_group);
    let label_w = content_w.saturating_sub(group_w + grp_gap + val_w + 1 + bar_w + bar_gap).max(6);
    let x_grp = 0;
    let x_lbl = if show_group { group_w + 1 } else { 0 };
    let x_val_end = x_lbl + label_w + 1 + val_w;
    let x_bar = x_val_end + 1;

    if head {
        let hst = cx.gtext();
        if show_group {
            in_.text(s, x_grp, head_y, cut("GROUP", group_w), hst);
        }
        in_.text(s, x_lbl, head_y, cut("SENSOR", label_w), hst);
        in_.text_r(s, x_val_end.min(content_w), head_y, "VALUE", hst);
        if bar_w > 0 && x_bar < content_w {
            in_.text(s, x_bar, head_y, cut("LEVEL", bar_w), hst);
        }
    }

    if lines.is_empty() && body_h > 0 {
        let msg = if filter.is_empty() && !detailed && hidden_detailed > 0 {
            sf!(64, "all sensors hidden in simple mode (press d for all)")
        } else {
            sf!(64, "no sensor matches \"{}\"", cut(filter, 32))
        };
        in_.text(s, 0, body_y, &msg, cx.inactive());
    }

    for (k, line) in lines.iter().skip(scroll).take(body_h).enumerate() {
        let y = body_y + k;
        match *line {
            SensorLine::GroupHeader { name, count, max_temp } => {
                let hdr = match max_temp {
                    Some(m) => sf!(64, "── {name} ({count}) · max {} ", cx.temp(m)),
                    None => sf!(64, "── {name} ({count}) "),
                };
                let used = in_.text(s, 0, y, cut(&hdr, content_w), cx.title_st());
                for x in used..content_w {
                    in_.put(s, x, y, '─', btop::st_(cx.th.div_line));
                }
            }
            SensorLine::Row { idx, group_name, group_ord } => {
                let ent = &ents[idx];
                if show_group {
                    in_.text(s, x_grp, y, cut(group_name, group_w), cx.gtext());
                }
                let masked;
                let label: &str = if cx.privacy >= 2 {
                    masked = fmt_cut(40, format_args!("{group_name} {group_ord}"));
                    &masked
                } else {
                    &ent.label
                };
                in_.text(s, x_lbl, y, cut(label, label_w), PLAIN);
                let val = unit_text(cx, ent);
                in_.text_r(s, x_val_end.min(content_w), y, cut(&val, val_w), value_style(cx, ent));
                if bar_w > 0 && x_bar + bar_w <= content_w {
                    let pct = if ent.unit == Unit::Celsius {
                        ent.number().map(|c| c.clamp(0.0, 100.0))
                    } else if ent.unit == Unit::Percent {
                        ent.number().map(|p| p.clamp(0.0, 100.0))
                    } else if let Some(m) = ent.max.filter(|&m| m > 0.0) {
                        ent.number().map(|v| (100.0 * v / m).clamp(0.0, 100.0))
                    } else {
                        None
                    };
                    if let Some(p) = pct {
                        let grad = if ent.unit == Unit::Celsius { cx.th.temp } else { cx.th.cpu };
                        in_.meter_g(s, x_bar, y, bar_w, Some(p), grad);
                    }
                }
            }
        }
    }
}

/// Full-screen interactive solo `⁷sensors` view: shows every sensor reading in
/// a scrollable table with clickable group tabs (`g`/`G`), Simple/All mode
/// (`d`), `/` live filtering, `s` sort (`group` / `hot` / `name`), temperature
/// heat meters, and a scrollbar + range indicator.
fn sensors_box_solo(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect) {
    let loading = st.loading_msg();
    st.pv.want_sensors = true;
    let col = cx.th.cpu_box;
    let in_ = btop::box_(cx, s, r, col, btop::BOX_SENSORS, "sensors");
    if in_.r.w < 12 || in_.r.h < 1 {
        st.pv.sensor_visible = 0;
        st.pv.sensor_total = 0;
        return;
    }
    if !st.pv.have_sensors {
        st.pv.sensor_visible = in_.r.h;
        st.pv.sensor_total = 0;
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text_mid(s, m, PLAIN);
        return;
    }
    if st.pv.ents.is_empty() {
        st.pv.sensor_visible = in_.r.h;
        st.pv.sensor_total = 0;
        in_.text(s, 0, 0, "no sensors readable on this host", cx.inactive());
        return;
    }

    let needle = st.pv.sensor_filter.to_lowercase();
    let sort = st.pv.sensor_sort;
    let detailed = st.pv.sensor_detailed;
    let show_all = detailed || !needle.is_empty();
    let hidden_detailed = st.pv.ents.iter().filter(|e| is_detailed_only_sensor(e)).count();

    let mut group_pills: Vec<(String, usize)> = Vec::new();
    let mut visible_total = 0usize;
    for ent in &st.pv.ents {
        if !show_all && is_detailed_only_sensor(ent) {
            continue;
        }
        visible_total += 1;
        let gn = ent.group.name();
        if let Some(slot) = group_pills.iter_mut().find(|(g, _)| g == gn) {
            slot.1 += 1;
        } else {
            group_pills.push((gn.to_owned(), 1));
        }
    }
    st.pv.sensor_groups = group_pills.iter().map(|(g, _)| g.clone()).collect();
    st.pv.sensor_group = st.pv.sensor_group.take().filter(|g| group_pills.iter().any(|(pg, _)| pg == g));
    let ents = &st.pv.ents;
    let total_all = ents.len();
    let (lines, total_matched) = build_solo_sensor_lines(ents, st.pv.sensor_group.as_deref(), &needle, show_all, sort, cx.privacy);

    draw_solo_sensor_border_tags(cx, s, r, col, &mut st.hits, &st.pv.sensor_filter, sort, detailed, hidden_detailed, total_matched, total_all);

    let show_pills = group_pills.len() > 1 && in_.r.h >= 4;
    if show_pills {
        draw_solo_sensor_pills(cx, s, in_, &mut st.hits, &group_pills, visible_total, st.pv.sensor_group.as_deref());
    }

    let pill_h = usize::from(show_pills);
    let head = in_.r.h >= pill_h + 3;
    let head_y = pill_h;
    let body_y = pill_h + usize::from(head);
    let body_h = in_.r.h.saturating_sub(body_y);
    st.pv.sensor_visible = body_h;
    st.pv.sensor_total = lines.len();
    let max_scroll = lines.len().saturating_sub(body_h);
    st.pv.sensor_scroll = st.pv.sensor_scroll.min(max_scroll);
    let scroll = st.pv.sensor_scroll;

    let has_sb = lines.len() > body_h && body_h >= 2 && in_.r.w >= 20;
    let content_w = in_.r.w.saturating_sub(usize::from(has_sb) * 2);

    draw_solo_sensor_table(cx, s, in_, ents, &lines, scroll, head, head_y, body_y, body_h, content_w, &st.pv.sensor_filter, detailed, hidden_detailed);

    if has_sb {
        let sx = in_.r.w - 1;
        let thumb = (body_h * body_h).div_ceil(lines.len()).clamp(1, body_h);
        let top = (scroll * (body_h - thumb)).div_ceil(max_scroll.max(1));
        for y in 0..body_h {
            let (ch, sty) = if y >= top && y < top + thumb { ('┃', cx.hi_st()) } else { ('│', cx.div_st()) };
            in_.put(s, sx, body_y + y, ch, sty);
        }
    }
    if lines.len() > body_h && r.h >= 3 && !cx.bare {
        let range = sf!(24, "{}-{}/{}", scroll + 1, (scroll + body_h).min(lines.len()), lines.len());
        if r.w > ulen(&range) + 6 {
            btop::tag_r(cx, s, r, r.w.saturating_sub(1), r.h - 1, col, &[(&range, cx.gtext())], true);
        }
    }
}

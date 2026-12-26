//! btop-style view of the TUI (its only look): rounded boxes with
//! titles in the border, a large braille CPU graph beside per-core rows,
//! memory parts with their own graphs, disks with I/O sparklines and used
//! bars, and a mirrored network graph. The look follows btop's; the code is written for bedside' data.
//!
//! Layout depends on the terminal size and the boxes the user has on only
//! (never on content), so boxes do not move between frames: wide (CPU on
//! top, mem | disks | net below), medium (CPU on top, mem over disks beside
//! net), narrow (stacked, also the thin sidebar), strip (short and wide:
//! rows of boxes side by side) and ticker (5 rows or fewer, or under 16
//! columns: unboxed lines). The size never hides a box: when the boxes need
//! more rows than the window has, the page scrolls.
use super::graph::{self, ColorBy, Grad};
use super::input::{Act, GraphKind, GraphZones, Hits};
use super::term::{Ink, Screen, Style};
use super::{CoreWrap, GpuKind, Hist, Power, Src, State, View, btheme, cut, sf, short_gpu_name, sys, ulen, watts_est_str, watts_str};
use std::borrow::Cow;
use std::fmt::Write as _;

mod cpu;
mod help;
pub(crate) mod hover;
mod io;
mod layout;
mod mem;
#[cfg(test)]
pub(crate) mod tests;
mod touch;
mod widgets;

use cpu::*;
pub(crate) use help::*;
use hover::*;
use io::*;
pub(crate) use layout::*;
pub(crate) use mem::*;
pub(crate) use touch::*;
pub(crate) use widgets::*;

/// 5 rows or fewer, or under 16 columns: no boxes, one line each for CPU, GPUs, RAM and net/power,
/// as many as fit.
fn draw_ticker(st: &mut State, cx: &Ctx, s: &mut Screen) {
    let mut graphs = std::mem::take(&mut st.graphs);
    {
        let st: &State = st;
        let g = cx.reg(Rect { x: 0, y: 0, w: s.w, h: s.h });
        let dv = st.derive(&|n| st.dir.get(n));
        // line 0: host (cache age) and the totals the other lines may not reach
        let title_end = {
            let cl = st.cached_label();
            let mut x = g.text(s, 0, 0, &st.host_name(), cx.title_st());
            if !cl.is_empty() {
                x += g.text(s, x, 0, &cl, cx.gtext());
            }
            let pw = st.power(&|n| st.dir.get(n));
            let pws = match crate::tui::power_badge(&pw) {
                Some(b) => sf!(24, "{b} "),
                None => sf!(24, ""),
            };
            let right = sf!(64, "{pws}▼{} ▲{}", dv.rx.map_or_else(|| sf!(24, "-"), mbps), dv.tx.map_or_else(|| sf!(24, "-"), mbps));
            if x + 2 + ulen(&right) <= s.w {
                g.text_r(s, s.w, 0, &right, PLAIN);
            }
            x
        };
        let target = HoverTarget::Inline { x: title_end + 1, y: 0, avail: s.w.saturating_sub(title_end + 1), right_align: true };
        let mut y = 1;
        if y < s.h {
            cpu_line(st, s, g.sub(0, y, s.w, 1), target, None, &mut graphs);
            y += 1;
        }
        let mut rows = gpu_rows(st);
        fit_gpu_labels(cx, &mut rows, s.w);
        if y < s.h
            && let Some(ram) = dv.ram
        {
            let tot = st.dir.get("mem.total").unwrap_or(0.0);
            let right = sf!(40, "{}/{}", cx.mib(tot * ram / 100.0), cx.mib(tot));
            meter_line(s, g.sub(0, y, s.w, 1), "RAM", dv.ram, &BSrc::None, 100.0, &right);
            y += 1;
        }
        for r in &rows {
            if y >= s.h {
                break;
            }
            gpu_line(st, s, g.sub(0, y, s.w, 1), r, target, None, &mut graphs);
            y += 1;
        }
        if y < s.h && !st.status.is_empty() {
            g.text(s, 0, y, &cx.scrub(&st.status), cx.warn_st());
        }
    }
    st.graphs = graphs;
}

pub(crate) fn draw(st: &mut State, cx: &Ctx, s: &mut Screen) {
    // a page taller than the window only where paged() says so
    st.vmax = 0;
    st.vpage = 0;
    st.vbelow = 0;
    if let Some(lm) = st.loading_msg() {
        return draw_loading(st, cx, s, &lm);
    }
    // presence from the series directory, not from this sample's values
    let has_power = st.has_power();
    // the GPU lives in the CPU box (mirrored graph, GPU row and detail line)
    // unless its own box (`8`) is on
    let o = st.box_opts(has_power);
    let solo = st.active_focus_panel(has_power);
    let p = match solo {
        Some(idx) => plan_solo(s.w, s.h, idx),
        None => plan_with(s.w, s.h, o),
    };
    st.pv.want_procs = false;
    st.pv.want_sensors = false;
    let cx = &Ctx { bare: s.w < BARE_BELOW && p.kind == Kind::Narrow, ..*cx };
    if p.kind == Kind::Ticker {
        st.vscroll = 0;
        return draw_ticker(st, cx, s);
    }
    let (p, scrollbar) = if solo.is_some() { (p, false) } else { paged_plan(s.w, s.h, o, p, cx.bare) };
    paged(st, cx, s, p, scrollbar, |st, cx, v| draw_boxes(st, cx, v, p, solo));
    st.footer(cx, s, p.footer_y, s.w);
}

fn draw_boxes(st: &mut State, cx: &Ctx, s: &mut Screen, p: Plan, solo: Option<usize>) {
    let mut hits = std::mem::take(&mut st.hits);
    let mut graphs = std::mem::take(&mut st.graphs);
    // Register a clickable hit on each drawn box's top-left title tag (`¹cpu`,
    // `⁷sensors`, etc.) so clicking any panel title zooms it full-screen (and
    // clicking it again exits).
    let add_title_hit = |hits: &mut Hits, num: usize, r: Rect| {
        if r.w >= 6 && r.h >= 2 {
            // `┐¹title┌`: 2 corners + 1 superscript + title length
            let tw = 3 + ulen(BOX_NAMES[num]);
            if 2 + tw < r.w {
                hits.add(r.x + 2, r.y, tw, 1, Act::FocusPanel(num));
            }
        }
    };
    {
        let st: &State = st;
        let pw = st.power(&|n| st.dir.get(n));
        if p.cpu.h > 0 {
            add_title_hit(&mut hits, BOX_CPU, p.cpu);
            cpu_box(
                st,
                cx,
                s,
                p.cpu,
                p.kind == Kind::Narrow || (p.kind == Kind::Strip && p.cpu.w < 90),
                p.gpu.h == 0,
                solo == Some(BOX_CPU),
                &mut hits,
                &mut graphs,
            );
        }
        if p.mem.h > 0 {
            add_title_hit(&mut hits, BOX_MEM, p.mem);
            mem_box(st, cx, s, p.mem, &mut hits, &mut graphs);
        }
        if p.disks.h > 0 {
            add_title_hit(&mut hits, BOX_DISKS, p.disks);
            disk_box(st, cx, s, p.disks, &mut hits, &mut graphs);
        }
        if p.net.h > 0 {
            add_title_hit(&mut hits, BOX_NET, p.net);
            net_box(st, cx, s, p.net, solo == Some(BOX_NET), &mut hits, &mut graphs);
        }
        if p.gpu.h > 0 {
            add_title_hit(&mut hits, BOX_GPU, p.gpu);
            gpu_box(st, cx, s, p.gpu, &mut hits, &mut graphs);
        }
        if p.power.h > 0 {
            add_title_hit(&mut hits, BOX_POWER, p.power);
            power_box(st, cx, s, p.power, &pw, &mut hits, &mut graphs);
        }
    }
    st.hits = hits;
    st.graphs = graphs;
    if p.procs.h > 0 {
        super::panels::proc_box(st, cx, s, p.procs, solo == Some(BOX_PROCS));
        add_title_hit(&mut st.hits, BOX_PROCS, p.procs);
    }
    if p.sensors.h > 0 {
        super::panels::sensors_box(st, cx, s, p.sensors, solo == Some(BOX_SENSORS));
        add_title_hit(&mut st.hits, BOX_SENSORS, p.sensors);
    }
}

/// Reserve a dedicated rightmost column for the vertical scrollbar when a
/// boxed page scrolls, so the thumb sits cleanly beside the boxes instead of
/// overwriting their right borders, corners, or tags.
fn paged_plan(w: usize, h: usize, o: Opts, p: Plan, bare: bool) -> (Plan, bool) {
    let avail = p.footer_y.min(h);
    if p.page_h > avail && !bare && avail >= 3 && w > BOX_MIN_W { (plan_in_width(w - 1, p, o, w < BARE_BELOW), true) } else { (p, false) }
}

/// Draw the boxes with `body`: straight onto the screen when the page fits
/// the window, else onto a page `p.page_h` rows tall off screen, showing
/// its rows from st.vscroll, with a scrollbar in its own rightmost column.
fn paged(st: &mut State, cx: &Ctx, s: &mut Screen, p: Plan, scrollbar: bool, body: impl FnOnce(&mut State, &Ctx, &mut Screen)) {
    let avail = p.footer_y.min(s.h);
    if p.page_h <= avail {
        st.vscroll = 0;
        return body(st, cx, s);
    }
    let w = s.w;
    let cw = if scrollbar { w - 1 } else { w };
    let total = p.page_h;
    let mut v = std::mem::take(&mut st.vscr);
    v.resize_grid(cw, total);
    st.vmax = total - avail;
    st.vpage = avail;
    st.vscroll = st.vscroll.min(st.vmax);
    // boxes wholly below the window, for the footer's "▼ N rows, M panels"
    st.vbelow = p.boxes().iter().filter(|(_, r)| r.h > 0 && r.y >= st.vscroll + avail).count();
    v.clear();
    v.clipped = 0;
    st.hits.dy = st.vscroll;
    st.hits.clip_h = avail;
    st.graphs.dy = st.vscroll;
    st.graphs.clip_h = avail;
    body(st, cx, &mut v);
    st.hits.dy = 0;
    st.hits.clip_h = usize::MAX;
    st.graphs.dy = 0;
    st.graphs.clip_h = usize::MAX;
    s.clipped += v.clipped;
    if cw == w {
        let from = st.vscroll * w;
        s.back[..avail * w].copy_from_slice(&v.back[from..from + avail * w]);
    } else {
        for y in 0..avail {
            let src = (st.vscroll + y) * cw;
            let dst = y * w;
            s.back[dst..dst + cw].copy_from_slice(&v.back[src..src + cw]);
            s.back[dst + cw] = super::term::Cell::default();
        }
    }
    st.vscr = v;
    // the thumb in its dedicated rightmost column: where the window is on the
    // page (bare boxes have no scrollbar column, and the touch dock shows counts)
    if scrollbar {
        let thumb = (avail * avail).div_ceil(total).clamp(1, avail);
        let top = (st.vscroll * (avail - thumb)).div_ceil(st.vmax.max(1));
        for y in top..top + thumb {
            s.put(w - 1, y, '┃', cx.hi_st());
        }
    }
}

/// Box frames with the message in each body until the host's data arrives.
fn draw_loading(st: &mut State, cx: &Ctx, s: &mut Screen, msg: &str) {
    // the boxes the host will have (or the screen had), so nothing moves
    // when the data arrives
    let o = st.loading_layout();
    let p = plan_with(s.w, s.h, o);
    let cx = &Ctx { bare: s.w < BARE_BELOW && p.kind == Kind::Narrow, ..*cx };
    if p.kind == Kind::Ticker {
        s.text(0, 0, &st.host_name(), cx.title_st(), s.w);
        if s.h > 1 {
            s.text(0, 1, msg, PLAIN, s.w);
        }
        return;
    }
    let (p, scrollbar) = paged_plan(s.w, s.h, o, p, cx.bare);
    paged(st, cx, s, p, scrollbar, |st, cx, v| {
        let th = cx.th;
        let boxes = [
            (p.cpu, th.cpu_box, BOX_CPU, "cpu"),
            (p.mem, th.mem_box, BOX_MEM, "mem"),
            (p.disks, th.mem_box, BOX_DISKS, "disks"),
            (p.net, th.net_box, BOX_NET, "net"),
            (p.gpu, th.cpu_box, BOX_GPU, "gpu"),
            (p.power, cx.pwr_box_ink(), BOX_POWER, "power"),
            (p.procs, th.proc_box, BOX_PROCS, "proc"),
            (p.sensors, th.cpu_box, BOX_SENSORS, "sensors"),
        ];
        for (r, col, num, title) in boxes {
            if r.h == 0 {
                continue;
            }
            let in_ = box_(cx, v, r, col, num, title);
            if in_.r.w == 0 || in_.r.h == 0 {
                continue;
            }
            in_.text_mid(v, msg, PLAIN);
        }
        tag(cx, v, p.cpu, 9, 0, th.cpu_box, &[(&st.host_name(), cx.title_st())], false);
    });
    st.footer(cx, s, p.footer_y, s.w);
}

/// Battery time remaining from `batt.min` as "H:MM", and whether it is the
/// time to full (on AC) rather than to empty.
fn batt_eta(d: &super::Dir) -> Option<(super::SBuf<16>, bool)> {
    let m = d.get("batt.min").filter(|&m| m > 0.0 && m < 100_000.0)?.round() as u64;
    Some((sf!(16, "{}:{:02}", m / 60, m % 60), d.get("ac").unwrap_or(0.0) > 0.0))
}

/// Total watts and its source, battery, a braille history, the per-part
/// bars, the cost line (or the zoom window's kWh and cost) and any note.
fn power_box(st: &State, cx: &Ctx, s: &mut Screen, r: Rect, pw: &Power, hits: &mut Hits, graphs: &mut GraphZones) {
    let in_ = box_(cx, s, r, cx.pwr_box_ink(), BOX_POWER, "power");
    if in_.r.w < 12 || in_.r.h < 1 {
        return;
    }
    let d = &st.dir;
    let mut x = in_.text(s, 0, 0, "↯ ", cx.warn_st());
    if let Some(tot) = pw.total {
        if pw.label == "charging" {
            x += in_.text(s, x, 0, &sf!(24, "+{}", watts_str(tot)), BOLD);
            x += in_.text(s, x, 0, " · charging", PLAIN);
        } else {
            x += in_.text(s, x, 0, &watts_est_str(tot, pw.estimated), BOLD);
            x += in_.text(s, x, 0, &sf!(96, " total · {}", pw.label), PLAIN);
        }
    } else if pw.note.starts_with("on AC") {
        x += in_.text(s, x, 0, "on AC", PLAIN);
    } else {
        x += in_.text(s, x, 0, "total n/a", PLAIN);
    }
    if let Some(e) = d.batt_label() {
        // "batt 80% 3:08 left" / "batt 60% AC 1:10 to full", else without the time
        let long = batt_eta(d).map(|(eta, full)| sf!(48, "{e} {eta} {}", if full { "to full" } else { "left" }));
        match long {
            Some(l) if x + 2 + ulen(&l) <= in_.r.w => {
                in_.text_r(s, in_.r.w, 0, &l, PLAIN);
            }
            _ if x + 2 + ulen(&e) <= in_.r.w => {
                in_.text_r(s, in_.r.w, 0, &e, PLAIN);
            }
            _ => {}
        }
    }
    // bottom-up: note, cost, parts; the graph takes what is left
    let cost = st.cost_line(pw);
    let has_cost = cost.is_some();
    let has_note = !pw.note.is_empty();
    let tail = usize::from(has_cost) + usize::from(has_note);
    let parts_rows = pw.parts.len().min(in_.r.h.saturating_sub(1 + tail));
    let gh = in_.r.h.saturating_sub(1 + parts_rows + tail);
    let mut y = 1;
    if gh > 0 {
        let z = &st.z;
        let src = pick(st, &st.h_watts, &z.watts[..z.n]);
        let limits: f64 = pw.parts.iter().filter_map(|p| p.limit).sum();
        let top = graph::nice_top((src.max(2 * in_.r.w) as f64).max(limits).max(1.0));
        in_.graph_at(s, 0, y, in_.r.w, gh, &src, graph::Opts { top, grad: cx.th.cpu, ..graph::Opts::default() });
        if in_.r.w > 10 {
            in_.text(s, 0, y, &watts_str(top), PLAIN);
        }
        graphs.add(in_.r.x, in_.r.y + y, in_.r.w, gh, GraphKind::Power);
        if let Some(col) = st.hover_col(GraphKind::Power, in_.r.w) {
            graph::draw_crosshair(s, in_.r.x, in_.r.y + y, gh, col, cx.th.hi_fg, cx.o.graph_symbol);
            draw_power_hover(&mut HoverCtx { st, cx, s, r, w: in_.r.w, col, hits, graphs }, &src);
        }
        y += gh;
    }
    let mut reference = pw.total.unwrap_or(0.0);
    let mut lw = 4;
    for pt in &pw.parts {
        reference = reference.max(pt.w.unwrap_or(0.0));
        lw = lw.max(pt.label.len());
    }
    for pt in &pw.parts[..parts_rows] {
        let g = in_.sub(0, y, in_.r.w, 1);
        y += 1;
        g.text(s, 0, 0, pt.label, BOLD);
        let Some(w) = pt.w else {
            g.text_r(s, g.r.w, 0, "n/a", PLAIN);
            continue;
        };
        let share = match (pt.limit, pw.total) {
            (Some(l), _) if l > 0.0 => sf!(40, "{} of {l:.0}W", watts_est_str(w, pw.estimated)),
            (None, Some(_)) if reference > 0.0 => sf!(40, "{} {:3.0}%", watts_est_str(w, pw.estimated), 100.0 * w / reference),
            _ => sf!(40, "{}", watts_est_str(w, pw.estimated)),
        };
        let rw = ulen(&share);
        let denom = pt.limit.filter(|&l| l > 0.0).unwrap_or(reference);
        if g.r.w > lw + 1 + rw + 2 {
            let pct = (denom > 0.0).then(|| (100.0 * w / denom).clamp(0.0, 100.0));
            g.meter_at(s, lw + 1, 0, g.r.w - lw - 1 - rw - 1, pct);
        }
        g.text_r(s, g.r.w, 0, &share, PLAIN);
    }
    if let Some(line) = cost
        && y < in_.r.h
    {
        in_.text(s, 0, y, &line, PLAIN);
        y += 1;
    }
    if has_note && y < in_.r.h {
        in_.text(s, 0, y, pw.note, PLAIN);
    }
}

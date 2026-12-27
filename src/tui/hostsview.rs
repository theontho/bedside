//! Hosts settings overlay (`H` in `?` help or fleet view): inspect every
//! configured host's state and disconnect or manually reconnect remote hosts
//! (auto-saved as `disconnected = true` in `config.toml`).

use super::btop::{Ctx, Rect, Reg, Seg, panel, tag, tag_r, tag_width};
use super::draw::ListScroll;
use super::input::{Act, Hits, Nav};
use super::term::{Screen, Style};
use super::{cut, sf, ulen};
use crate::sys;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct View {
    pub sel: usize,
    /// Underlying `State::hosts` index of the selected row, so background
    /// liveness changes that reorder a multi-boot cluster never silently shift
    /// selection or actions onto a different host before redraw.
    pub sel_host: Option<usize>,
    /// Visual-row-to-`State::hosts`-index map from the last `sync_sel` / draw,
    /// so keyboard/wheel navigation moves selection in O(1) without rebuilding
    /// all `RowInfo` strings on every keypress.
    last_row_idxs: Vec<usize>,
    /// Ordering fingerprint for `last_row_idxs` (hosts count, disconnect/live
    /// state, and machine groups) so background liveness changes or toggles
    /// never navigate along a stale pre-reorder visual list.
    last_order_sig: u64,
    pub scroll: ListScroll,
    pub msg: String,
    /// Active inline `machine` group editor: `(host_idx, draft_text)`.
    pub edit_machine: Option<(usize, String)>,
    /// UTF-8 byte collector while typing into `edit_machine`.
    pub typed: super::fmt::Typed,
}

impl View {
    pub(crate) fn is_editing(&self) -> bool {
        self.edit_machine.is_some()
    }

    pub(crate) fn cancel_edit(&mut self) {
        self.edit_machine = None;
        self.typed = Default::default();
    }

    pub(crate) fn last_row_count(&self) -> usize {
        self.last_row_idxs.len()
    }

    pub(crate) fn invalidate_rows(&mut self) {
        self.last_row_idxs.clear();
        self.last_order_sig = 0;
    }

    pub(crate) fn order_sig(&self) -> u64 {
        self.last_order_sig
    }

    pub(crate) fn set_order_sig(&mut self, sig: u64) {
        self.last_order_sig = sig;
    }

    /// Reconcile visual index `sel` to match `sel_host` against `rows` (if set
    /// and present), clamping `sel` and refreshing `sel_host`.
    pub(crate) fn sync_sel(&mut self, rows: &[RowInfo]) {
        self.last_row_idxs.clear();
        self.last_row_idxs.extend(rows.iter().map(|r| r.idx));
        if rows.is_empty() {
            self.sel = 0;
            self.sel_host = None;
            return;
        }
        if let Some(hid) = self.sel_host
            && let Some(pos) = rows.iter().position(|r| r.idx == hid)
        {
            self.sel = pos;
            return;
        }
        self.sel = self.sel.min(rows.len() - 1);
        self.sel_host = Some(rows[self.sel].idx);
    }

    fn sync_sel_cached(&mut self) {
        if self.last_row_idxs.is_empty() {
            self.sel = 0;
            self.sel_host = None;
            return;
        }
        if let Some(hid) = self.sel_host {
            if self.last_row_idxs.get(self.sel) == Some(&hid) {
                return;
            }
            if let Some(pos) = self.last_row_idxs.iter().position(|&idx| idx == hid) {
                self.sel = pos;
                return;
            }
        }
        self.sel = self.sel.min(self.last_row_idxs.len() - 1);
        self.sel_host = Some(self.last_row_idxs[self.sel]);
    }

    fn sync_scroll(&mut self, len: usize) {
        let room = self.scroll.room();
        if room == 0 {
            return;
        }
        let max = len.saturating_sub(room);
        let mut first = self.scroll.first.min(max);
        if self.sel < first {
            first = self.sel;
        } else if self.sel >= first + room {
            first = self.sel + 1 - room;
        }
        self.scroll.first = first;
    }

    pub(crate) fn select_cached(&mut self, delta: isize) {
        if self.last_row_idxs.is_empty() {
            self.sel = 0;
            self.sel_host = None;
            return;
        }
        self.sync_sel_cached();
        let len = self.last_row_idxs.len();
        self.sel = (self.sel as isize + delta).rem_euclid(len as isize) as usize;
        self.sel_host = Some(self.last_row_idxs[self.sel]);
        self.sync_scroll(len);
    }

    pub(crate) fn nav_cached(&mut self, n: Nav) -> bool {
        if self.last_row_idxs.is_empty() {
            return false;
        }
        self.sync_sel_cached();
        let len = self.last_row_idxs.len();
        let old = self.sel;
        let page = self.scroll.room().max(1);
        self.sel = match n {
            Nav::Up => old.saturating_sub(1),
            Nav::Down => (old + 1).min(len - 1),
            Nav::PageUp => old.saturating_sub(page),
            Nav::PageDown => (old + page).min(len - 1),
            Nav::Home => 0,
            Nav::End => len - 1,
        };
        self.sel_host = Some(self.last_row_idxs[self.sel]);
        self.sync_scroll(len);
        self.sel != old
    }

    #[cfg(test)]
    pub(crate) fn select(&mut self, delta: isize, rows: &[RowInfo]) {
        self.sync_sel(rows);
        self.select_cached(delta);
    }
}

/// Position of a row within a contiguous multi-boot cluster of 2+ hosts
/// sharing the same non-empty `machine` group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ClusterPos {
    #[default]
    None,
    First,
    Mid,
    Last,
}

pub(crate) struct RowInfo {
    pub idx: usize,
    pub name: String,
    pub addr: String,
    pub machine: String,
    pub status: String,
    pub disconnected: bool,
    pub is_local: bool,
    pub live: bool,
    pub warn: bool,
    pub cluster: ClusterPos,
    pub cluster_len: usize,
}

/// Group rows that share a non-empty `machine` name (when 2 or more rows share
/// it) directly beside each other, anchored at the group's first occurrence.
/// Within each cluster, local stays first, then live host(s), then standby /
/// other, then disconnected (preserving config order as tie-breaker).
/// Singletons (empty `machine` or only 1 host with that `machine`) stay in
/// place with `ClusterPos::None` and `cluster_len = 0` so no dangling bracket
/// is ever drawn.
pub(crate) fn cluster_rows(rows: Vec<RowInfo>) -> Vec<RowInfo> {
    let n = rows.len();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    {
        let mut by_machine: HashMap<&str, usize, sys::FastBuildHasher> = HashMap::default();
        for (i, r) in rows.iter().enumerate() {
            if r.machine.is_empty() {
                continue;
            }
            if let Some(&gi) = by_machine.get(r.machine.as_str()) {
                groups[gi].push(i);
            } else {
                let gi = groups.len();
                by_machine.insert(r.machine.as_str(), gi);
                groups.push(vec![i]);
            }
        }
    }
    let mut anchor_group: Vec<Option<usize>> = vec![None; n];
    for (gi, idxs) in groups.iter().enumerate() {
        if idxs.len() >= 2 {
            anchor_group[idxs[0]] = Some(gi);
        }
    }
    let mut slots: Vec<Option<RowInfo>> = rows.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        if let Some(gi) = anchor_group[i] {
            let idxs = &groups[gi];
            let mut group: Vec<RowInfo> = Vec::with_capacity(idxs.len());
            for &idx in idxs {
                if let Some(r) = slots[idx].take() {
                    group.push(r);
                }
            }
            group.sort_by_key(|r| {
                let prio: u8 = if r.is_local {
                    0
                } else if r.live {
                    1
                } else if !r.disconnected {
                    2
                } else {
                    3
                };
                (prio, r.idx)
            });
            let len = group.len();
            for (pos, mut r) in group.into_iter().enumerate() {
                r.cluster_len = len;
                r.cluster = if pos == 0 {
                    ClusterPos::First
                } else if pos + 1 == len {
                    ClusterPos::Last
                } else {
                    ClusterPos::Mid
                };
                out.push(r);
            }
        } else if let Some(r) = slots[i].take() {
            out.push(RowInfo { cluster: ClusterPos::None, cluster_len: 0, ..r });
        }
    }
    out
}

/// Format a compact multi-boot group badge that fits within `room` columns,
/// never leaking raw `machine` names at `privacy >= 1`.
pub(crate) fn cluster_badge(privacy: u8, machine: &str, len: usize, room: usize) -> Option<String> {
    if len < 2 || room < 5 {
        return None;
    }
    let candidates: [Option<String>; 3] = if privacy == 0 && !machine.is_empty() {
        [Some(format!(" [{machine} · {len} OS]")), Some(format!(" [{machine}]")), Some(format!(" [{len} OS]"))]
    } else {
        [Some(format!(" [multi-boot · {len} OS]")), Some(format!(" [{len} OS]")), None]
    };
    candidates.into_iter().flatten().find(|c| ulen(c) <= room)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cols {
    show_addr: bool,
    host_w: usize,
    addr_w: usize,
    status_w: usize,
    act_w: usize,
    x_host: usize,
    x_addr: usize,
    x_status: usize,
    x_act: usize,
}

/// Compute non-overlapping column widths and x-offsets for the `H` Hosts modal.
///
/// Widens `status_w` up to 24 cols when space allows so multi-boot status labels
/// like `"standby (win-minipc)"` and `"standby (lin-minipc)"` render unclipped
/// without squeezing `Host` or `Address` below readable minimums.
fn layout_cols(w: usize, privacy: u8) -> Cols {
    let act_w = if w >= 35 { 12 } else { (w / 3).clamp(6, 12) };
    // Require enough room for readable Host (>=15), Address (>=14), and full
    // multi-boot standby status (>=22) plus 2-col marker, 3 gaps, and Action (12).
    let show_addr = privacy == 0 && w >= 68;
    let (host_w, addr_w, status_w) = if show_addr {
        let avail = w.saturating_sub(5 + act_w);
        let status_w = avail.saturating_sub(34).clamp(22, 24);
        let rem = avail.saturating_sub(status_w);
        let addr_w = (rem / 2).clamp(14, 22);
        let host_w = rem.saturating_sub(addr_w);
        (host_w, addr_w, status_w)
    } else if w >= 35 {
        let avail = w.saturating_sub(4 + act_w);
        let status_w = avail.saturating_sub(14).clamp(11, 24);
        let host_w = avail.saturating_sub(status_w);
        (host_w, 0, status_w)
    } else {
        let avail = w.saturating_sub(4 + act_w);
        let status_w = (avail / 2).min(11);
        let host_w = avail.saturating_sub(status_w);
        (host_w, 0, status_w)
    };
    let x_host = 2;
    let x_addr = if show_addr { x_host + host_w + 1 } else { 0 };
    let x_status = if show_addr { x_addr + addr_w + 1 } else { x_host + host_w + 1 };
    let x_act = w.saturating_sub(act_w);
    Cols { show_addr, host_w, addr_w, status_w, act_w, x_host, x_addr, x_status, x_act }
}

/// Draw the centered `H` Hosts settings modal over `s`, registering click/tap
/// hit targets on every remote host row so desktop and phone/Rex users can
/// disconnect or reconnect with one click/tap.
pub(crate) fn draw(v: &mut View, rows: &[RowInfo], cx: &Ctx, s: &mut Screen, hits: &mut Hits) {
    hits.clear();
    if s.w < 24 || s.h < 8 {
        return;
    }
    let th = cx.th;
    let mw = s.w.saturating_sub(if s.w < 56 { 2 } else { 4 }).min(104);
    let has_msg = !v.msg.is_empty();
    let has_edit = v.edit_machine.is_some();
    let want_h = rows.len().max(1) + 5 + usize::from(has_msg) + usize::from(has_edit);
    let mh = s.h.saturating_sub(2).min(want_h).max(7);
    let r = Rect { x: (s.w - mw) / 2, y: (s.h - mh) / 2, w: mw, h: mh };
    let bg = cx.bg_ink();
    let fill = Style { fg: th.main_fg, bg, bold: false, dim: false };
    panel(cx, s, r, th.net_box, fill);

    let close_segs: &[Seg] = if r.w >= 28 { &[("×", cx.hi_st()), (" close", cx.gtext())] } else { &[("×", cx.hi_st())] };
    let cw = tag_r(cx, s, r, r.w - 1, 0, th.net_box, close_segs, false);
    if cw > 0 {
        hits.add(r.x + r.w - 1 - cw, r.y, cw, 1, Act::Key(if has_edit { 0x1b } else { b'H' }));
    }
    let full_title: [Seg; 2] = [("H", cx.hi_st()), (" hosts · disconnect / reconnect", cx.title_st())];
    let short_title: [Seg; 2] = [("H", cx.hi_st()), (" hosts", cx.title_st())];
    let title_segs: &[Seg] = if 2 + tag_width(&full_title) < r.w.saturating_sub(1 + cw) { &full_title } else { &short_title };
    tag(cx, s, r, 2, 0, th.net_box, title_segs, false);

    let in_ = cx.reg(r).sub(1, 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
    if in_.r.w < 16 || in_.r.h < 4 {
        return;
    }
    let footer_rows = 2 + usize::from(has_msg) + usize::from(has_edit);
    let head = in_.r.h >= footer_rows + 2;
    let y0 = usize::from(head);
    let list_h = in_.r.h.saturating_sub(y0 + footer_rows);
    let w = in_.r.w;

    // Column layout: host, optional addr (only at privacy 0 when wide), status, action
    let cols = layout_cols(w, cx.privacy);
    let Cols { show_addr, host_w, addr_w, status_w, act_w, x_host, x_addr, x_status, .. } = cols;

    if head {
        let hst = Style { bg, ..cx.gtext() };
        in_.text(s, x_host, 0, cut("Host", host_w), hst);
        if show_addr {
            in_.text(s, x_addr, 0, cut("Address", addr_w), hst);
        }
        in_.text(s, x_status, 0, cut("Status", status_w), hst);
        in_.text_r(s, w, 0, cut("Action", act_w), hst);
    }

    let sel = if rows.is_empty() { 0 } else { v.sel.min(rows.len() - 1) };
    let mut first = v.scroll.layout(rows.len(), list_h);
    if sel < first {
        first = sel;
    } else if list_h > 0 && sel >= first + list_h {
        first = sel + 1 - list_h;
    }
    v.scroll.first = first;

    if rows.is_empty() && list_h > 0 {
        in_.text(s, 2, y0, "no remote hosts configured in [hosts]", Style { bg, ..cx.gtext() });
    }
    for (k, row) in rows.iter().enumerate().skip(first).take(list_h) {
        draw_host_row(row, k == sel, k == first, y0 + k - first, has_edit, cols, cx, fill, in_, s, hits);
    }

    let mut fy = y0 + list_h;
    if let Some((eidx, ref draft)) = v.edit_machine
        && fy < in_.r.h
    {
        draw_machine_editor(rows, eidx, draft, fy, cx, in_, s);
        fy += 1;
    }
    if has_msg && fy < in_.r.h {
        in_.text(s, 0, fy, cut(&cx.scrub(&v.msg), w), Style { bg, ..cx.hi_st() });
        fy += 1;
    }
    if fy < in_.r.h {
        for x in 0..w {
            in_.put(s, x, fy, '─', cx.div_st());
        }
        fy += 1;
    }
    if fy < in_.r.h {
        draw_hosts_footer(has_edit, fy, cx, fill, in_, s, hits);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_host_row(
    row: &RowInfo,
    picked: bool,
    is_first_visible: bool,
    y: usize,
    has_edit: bool,
    cols: Cols,
    cx: &Ctx,
    fill: Style,
    in_: Reg,
    s: &mut Screen,
    hits: &mut Hits,
) {
    let th = cx.th;
    let bg = cx.bg_ink();
    let w = in_.r.w;
    let Cols { show_addr, host_w, addr_w, status_w, x_host, x_addr, x_status, x_act, .. } = cols;
    let tree_st = Style { fg: th.net_box, bg, bold: false, dim: false };
    let mark_st = if picked { Style { fg: th.hi_fg, bg, bold: true, dim: false } } else { fill };
    let name_st = if picked {
        Style { fg: th.hi_fg, bg, bold: true, dim: false }
    } else if row.disconnected {
        Style { fg: th.graph_text, bg, bold: false, dim: true }
    } else {
        Style { fg: th.title, bg, bold: false, dim: false }
    };
    let stat_st = if row.warn {
        Style { bg, ..cx.warn_st() }
    } else if row.live {
        Style { bg, ..cx.pct_style(Some(0.0)) }
    } else {
        Style { fg: th.graph_text, bg, bold: false, dim: row.disconnected }
    };
    in_.text(s, 0, y, if picked { "▸ " } else { "  " }, mark_st);
    let (glyph, prefix_w) = match row.cluster {
        ClusterPos::None => ("", 0),
        ClusterPos::First => {
            if host_w >= 12 {
                ("┌ ", 2)
            } else {
                ("┌", 1)
            }
        }
        ClusterPos::Mid => {
            if host_w >= 12 {
                ("├ ", 2)
            } else {
                ("├", 1)
            }
        }
        ClusterPos::Last => {
            if host_w >= 12 {
                ("└ ", 2)
            } else {
                ("└", 1)
            }
        }
    };
    if prefix_w > 0 {
        in_.text(s, x_host, y, glyph, tree_st);
    }
    let name_x = x_host + prefix_w;
    let name_room = host_w.saturating_sub(prefix_w);
    if row.cluster != ClusterPos::None {
        let show_badge = row.cluster == ClusterPos::First || is_first_visible;
        let nw = in_.text(s, name_x, y, cut(&row.name, name_room), name_st);
        if show_badge {
            let rem = name_room.saturating_sub(nw);
            if let Some(badge) = cluster_badge(cx.privacy, &row.machine, row.cluster_len, rem) {
                let badge_st = Style { fg: th.graph_text, bg, bold: false, dim: row.disconnected };
                in_.text(s, name_x + nw, y, cut(&badge, rem), badge_st);
            }
        }
    } else {
        let disp_name = if cx.privacy == 0 && !row.machine.is_empty() && ulen(&row.name) + ulen(&row.machine) + 3 <= name_room {
            sf!(64, "{} ({})", row.name, row.machine)
        } else {
            sf!(64, "{}", row.name)
        };
        in_.text(s, name_x, y, cut(&disp_name, name_room), name_st);
    }
    if show_addr {
        in_.text(s, x_addr, y, cut(&row.addr, addr_w), Style { fg: th.graph_text, bg, bold: false, dim: row.disconnected });
    }
    in_.text(s, x_status, y, fit_status(&row.status, status_w), stat_st);

    let (act_txt, act_st) = if row.is_local {
        ("(local)", Style { fg: th.graph_text, bg, bold: false, dim: true })
    } else if row.disconnected {
        ("[Reconnect]", Style { fg: th.hi_fg, bg, bold: true, dim: false })
    } else if picked {
        ("[Disconnect]", Style { fg: th.title, bg, bold: true, dim: false })
    } else {
        ("[Disconnect]", Style { fg: th.graph_text, bg, bold: false, dim: false })
    };
    if x_act < w {
        in_.text_r(s, w, y, cut(act_txt, w.saturating_sub(x_act)), act_st);
    }
    if !row.is_local && !has_edit {
        hits.add(in_.r.x, in_.r.y + y, w, 1, Act::HostToggle(row.idx));
    }
}

fn tail_fit(text: &str, room: usize) -> &str {
    if ulen(text) <= room {
        return text;
    }
    let mut start = text.len();
    let mut acc = 0;
    for (idx, ch) in text.char_indices().rev() {
        let cw = super::term::char_width(ch);
        if acc + cw > room {
            break;
        }
        acc += cw;
        start = idx;
    }
    while start < text.len() && text[start..].chars().next().is_some_and(|c| super::term::char_width(c) == 0) {
        start += text[start..].chars().next().map_or(1, char::len_utf8);
    }
    &text[start..]
}

fn draw_machine_editor(rows: &[RowInfo], eidx: usize, draft: &str, fy: usize, cx: &Ctx, in_: Reg, s: &mut Screen) {
    let bg = cx.bg_ink();
    let w = in_.r.w;
    if cx.privacy >= 1 {
        in_.text(s, 0, fy, cut("machine group: [hidden in privacy mode]", w), Style { bg, ..cx.hi_st() });
        return;
    }
    let host_lbl = rows.iter().find(|r| r.idx == eidx).map(|r| r.name.as_str()).unwrap_or("host");
    // Reserve room for the draft + `▏` cursor so long hostnames on narrow
    // terminals never push the typed input off-screen.
    let min_input = (w / 2).clamp(8, 24).min(w.saturating_sub(2));
    let max_prefix = w.saturating_sub(min_input);
    let prefix = if max_prefix >= 12 {
        let host_room = max_prefix - 10;
        sf!(64, "group ({}): ", cut(host_lbl, host_room))
    } else if max_prefix >= 7 {
        sf!(64, "group: ")
    } else {
        sf!(64, "> ")
    };
    let mut x = in_.text(s, 0, fy, cut(&prefix, max_prefix), Style { bg, ..cx.gtext() });
    if x < w {
        let room = w.saturating_sub(x).saturating_sub(1);
        x += in_.text(s, x, fy, cut(tail_fit(draft, room), room), Style { bg, ..cx.hi_st() });
        if x < w {
            in_.text(s, x, fy, "▏", Style { bg, ..cx.hi_st() });
        }
    }
}

fn draw_hosts_footer(has_edit: bool, fy: usize, cx: &Ctx, fill: Style, in_: Reg, s: &mut Screen, hits: &mut Hits) {
    let bg = cx.bg_ink();
    let w = in_.r.w;
    let mut x = 0;
    let items: [(&str, &str, Option<Act>); 5] = if has_edit {
        if w >= 52 {
            [
                ("Enter", " save (empty clears)  ", Some(Act::Key(b'\r'))),
                ("Ctrl+U", " clear  ", Some(Act::Key(21))),
                ("Esc", " cancel", Some(Act::Key(0x1b))),
                ("", "", None),
                ("", "", None),
            ]
        } else {
            [("Enter", " save  ", Some(Act::Key(b'\r'))), ("Esc", " cancel", Some(Act::Key(0x1b))), ("", "", None), ("", "", None), ("", "", None)]
        }
    } else if w >= 68 {
        [
            ("Enter", " disconnect/reconnect  ", Some(Act::Key(b'\r'))),
            ("m", " group  ", Some(Act::Key(b'm'))),
            ("r", " retry offline  ", Some(Act::Key(b'r'))),
            ("↑↓", " select  ", None),
            ("Esc", " close", Some(Act::Key(b'H'))),
        ]
    } else if w >= 42 {
        [
            ("Enter", " toggle ", Some(Act::Key(b'\r'))),
            ("m", " group ", Some(Act::Key(b'm'))),
            ("r", " retry ", Some(Act::Key(b'r'))),
            ("", "", None),
            ("Esc", " back", Some(Act::Key(b'H'))),
        ]
    } else {
        [
            ("Enter", " toggle ", Some(Act::Key(b'\r'))),
            ("r", " retry ", Some(Act::Key(b'r'))),
            ("", "", None),
            ("", "", None),
            ("Esc", " back", Some(Act::Key(b'H'))),
        ]
    };
    for &(k, lbl, act) in &items {
        let tw = ulen(k) + ulen(lbl);
        if tw == 0 || x + tw > w {
            continue;
        }
        let x0 = x;
        x += in_.text(s, x, fy, k, Style { bg, ..cx.hi_st() });
        x += in_.text(s, x, fy, lbl, fill);
        if let Some(a) = act {
            hits.add(in_.r.x + x0, in_.r.y + fy, (ulen(k) + ulen(lbl.trim_end())).max(2), 1, a);
        }
    }
}

/// Fit a status string into `room` columns, preserving any `(!BADGE)` health
/// alert suffix (e.g. `live (!DISK)` / `local (!DISK)` -> `!DISK`) when narrow
/// modals would otherwise truncate the status before the warning badge.
fn fit_status(status: &str, room: usize) -> &str {
    if ulen(status) <= room {
        return status;
    }
    if let Some(badge) = status.split_once(" (!").and_then(|(_, rest)| rest.strip_suffix(')')) {
        let tag = &status[status.len() - badge.len() - 2..status.len() - 1];
        if ulen(tag) <= room {
            return tag;
        }
        let compact = match tag {
            "!SMART" => "!SMRT",
            "!DISK" => "!DSK",
            "!HELPER" => "!HLPR",
            _ => tag,
        };
        return cut(compact, room);
    }
    cut(status, room)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn row(idx: usize, name: &str, addr: &str, machine: &str, status: &str, disconnected: bool, is_local: bool, live: bool) -> RowInfo {
        RowInfo {
            idx,
            name: name.into(),
            addr: addr.into(),
            machine: machine.into(),
            status: status.into(),
            disconnected,
            is_local,
            live,
            warn: false,
            cluster: ClusterPos::None,
            cluster_len: 0,
        }
    }

    fn sample_rows() -> Vec<RowInfo> {
        cluster_rows(vec![
            row(0, "local", "/tmp/bedside.sock", "", "local", false, true, true),
            row(1, "lin-minipc", "100.86.204.19:7777", "minipc", "standby (win-minipc)", false, false, false),
            row(2, "win-minipc", "100.77.201.81:7777", "minipc", "standby (lin-minipc)", false, false, false),
            row(3, "mac-mini-m6", "100.101.111.42:7777", "", "live", false, false, true),
            row(4, "rpi4-hermes", "100.121.233.80:7777", "", "disconnected", true, false, false),
        ])
    }

    #[test]
    fn layout_cols_no_overlap_across_all_widths() {
        for privacy in [0u8, 1, 2] {
            for w in 16..=120 {
                let c = layout_cols(w, privacy);
                assert_eq!(c.x_host, 2, "w={w} privacy={privacy}");
                assert!(c.host_w > 0, "w={w} privacy={privacy}");
                assert!(c.status_w > 0, "w={w} privacy={privacy}");
                assert!(c.act_w >= 6, "w={w} privacy={privacy}");
                assert_eq!(c.x_act + c.act_w, w, "w={w} privacy={privacy}");
                if c.show_addr {
                    assert_eq!(privacy, 0, "w={w}");
                    assert!(c.host_w >= 14, "w={w}: host_w={}", c.host_w);
                    assert!(c.addr_w >= 14, "w={w}: addr_w={}", c.addr_w);
                    assert!(c.status_w >= 22, "w={w}: status_w={}", c.status_w);
                    assert_eq!(c.x_addr, c.x_host + c.host_w + 1, "w={w}");
                    assert_eq!(c.x_status, c.x_addr + c.addr_w + 1, "w={w}");
                } else {
                    assert_eq!(c.addr_w, 0, "w={w} privacy={privacy}");
                    assert_eq!(c.x_status, c.x_host + c.host_w + 1, "w={w} privacy={privacy}");
                }
                assert!(c.x_status + c.status_w < c.x_act, "overlap at w={w} privacy={privacy}: {c:?}");
            }
        }
    }

    #[test]
    fn cluster_rows_groups_2_and_3_boot_live_first_and_leaves_singletons_unbracketed() {
        // Separated 2-boot ("minipc") and 3-boot ("workstation") plus single-host machine ("solo")
        let raw = vec![
            row(0, "local", "/tmp/s", "", "local", false, true, true),
            row(1, "lin-minipc", "100.86.204.19:7777", "minipc", "standby (win-minipc)", false, false, false),
            row(2, "lin-nas", "100.109.19.22:7777", "", "live", false, false, true),
            row(3, "arch-ws", "100.64.0.10:7777", "workstation", "standby (ubu-ws)", false, false, false),
            row(4, "solo-box", "100.64.0.50:7777", "solo", "live", false, false, true),
            row(5, "win-ws", "100.64.0.11:7777", "workstation", "disconnected", true, false, false),
            row(6, "win-minipc", "100.77.201.81:7777", "minipc", "live", false, false, true),
            row(7, "ubu-ws", "100.64.0.12:7777", "workstation", "live", false, false, true),
        ];
        let out = cluster_rows(raw);
        let summary: Vec<(&str, usize, ClusterPos, usize)> = out.iter().map(|r| (r.name.as_str(), r.idx, r.cluster, r.cluster_len)).collect();
        assert_eq!(
            summary,
            vec![
                ("local", 0, ClusterPos::None, 0),
                ("win-minipc", 6, ClusterPos::First, 2),
                ("lin-minipc", 1, ClusterPos::Last, 2),
                ("lin-nas", 2, ClusterPos::None, 0),
                ("ubu-ws", 7, ClusterPos::First, 3),
                ("arch-ws", 3, ClusterPos::Mid, 3),
                ("win-ws", 5, ClusterPos::Last, 3),
                ("solo-box", 4, ClusterPos::None, 0),
            ]
        );

        // If local itself shares a machine group, local stays at row 0 and pulls its sibling right under it.
        let local_shared = cluster_rows(vec![
            row(0, "local", "/tmp/s", "mybox", "local", false, true, true),
            row(1, "nas", "100.64.0.2:7777", "", "live", false, false, true),
            row(2, "win-mybox", "100.64.0.3:7777", "mybox", "standby (local)", false, false, false),
        ]);
        assert_eq!(local_shared[0].idx, 0);
        assert_eq!(local_shared[0].cluster, ClusterPos::First);
        assert_eq!(local_shared[1].idx, 2);
        assert_eq!(local_shared[1].cluster, ClusterPos::Last);
        assert_eq!(local_shared[2].idx, 1);
        assert_eq!(local_shared[2].cluster, ClusterPos::None);
    }

    #[test]
    fn standby_status_renders_unclipped_on_wide_and_medium_widths() {
        let mut v = View::default();
        let rows = sample_rows();
        let cx = Ctx::DEFAULT;

        // Wide (100x24 and 120x24): clustered brackets, group badge, full address, full standby status, full action.
        for (sw, sh) in [(100, 24), (120, 24)] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&mut v, &rows, &cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = s.frame_text();
            assert!(out.contains("Address"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("┌ lin-minipc [minipc · 2 OS]"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("└ win-minipc"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("100.86.204.19:7777"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (win-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (lin-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("[Disconnect]"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("[Reconnect]"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("(local)"), "{sw}x{sh}:\n{out}");
        }

        // Standard 80-col terminal: address still visible, brackets intact, standby status unclipped.
        {
            let mut s = Screen::default();
            s.resize(80, 24);
            let mut hits = Hits::default();
            draw(&mut v, &rows, &cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "80x24");
            let out = s.frame_text();
            assert!(out.contains("Address"), "80x24:\n{out}");
            assert!(out.contains("┌ lin-minipc"), "80x24:\n{out}");
            assert!(out.contains("└ win-minipc"), "80x24:\n{out}");
            assert!(out.contains("standby (win-minipc) "), "80x24:\n{out}");
            assert!(out.contains("standby (lin-minipc) "), "80x24:\n{out}");
            assert!(out.contains("[Disconnect]"), "80x24:\n{out}");
        }

        // Medium (60x24 and 64x24): Address hidden so brackets, badge, and standby status render completely unclipped.
        for (sw, sh) in [(60, 24), (64, 24)] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&mut v, &rows, &cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = s.frame_text();
            assert!(!out.contains("Address"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("┌ lin-minipc"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("└ win-minipc"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (win-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("standby (lin-minipc) "), "{sw}x{sh}:\n{out}");
            assert!(out.contains("[Disconnect]"), "{sw}x{sh}:\n{out}");
        }
    }

    #[test]
    fn three_boot_brackets_scroll_boundary_single_machine_and_privacy() {
        let rows = cluster_rows(vec![
            row(0, "local", "/tmp/bedside.sock", "", "local", false, true, true),
            row(1, "arch-box", "100.64.0.10:7777", "ws", "standby (ubu-box)", false, false, false),
            row(2, "nas", "100.64.0.20:7777", "", "live", false, false, true),
            row(3, "win-box", "100.64.0.11:7777", "ws", "disconnected", true, false, false),
            row(4, "ubu-box", "100.64.0.12:7777", "ws", "live", false, false, true),
            row(5, "solo", "100.64.0.30:7777", "lone-hw", "live", false, false, true),
        ]);

        // Full 3-boot rendering at wide width shows ┌ / ├ / └ and [ws · 3 OS], while solo has no bracket.
        let mut s = Screen::default();
        s.resize(104, 24);
        let mut hits = Hits::default();
        draw(&mut View { sel: 1, ..View::default() }, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
        assert_eq!(s.clipped, 0);
        let out = s.frame_text();
        assert!(out.contains("┌ ubu-box [ws · 3 OS]"), "{out}");
        assert!(out.contains("├ arch-box"), "{out}");
        assert!(out.contains("└ win-box"), "{out}");
        assert!(out.contains("solo (lone-hw)"), "{out}");
        assert!(!out.contains("┌ solo") && !out.contains("└ solo"), "{out}");

        // Scrolled mid-cluster (short modal height showing only 2 list rows, scrolled to arch-box & win-box):
        // top visible row of a split cluster still displays the group badge!
        let mut v_scroll = View { sel: 3, ..View::default() };
        v_scroll.scroll.first = 2;
        s.resize(100, 9);
        s.clear();
        draw(&mut v_scroll, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
        assert_eq!(s.clipped, 0);
        let scrolled = s.frame_text();
        assert!(scrolled.contains("├ arch-box [ws · 3 OS]"), "scrolled split cluster keeps badge:\n{scrolled}");
        assert!(scrolled.contains("└ win-box"), "{scrolled}");

        // Privacy >= 1 hides raw machine name ("ws", "lone-hw") while keeping brackets & generic multi-boot indicator.
        let priv_rows = cluster_rows(vec![
            row(0, "host 1", "", "", "local", false, true, true),
            row(1, "host 2", "", "ws", "standby (host 5)", false, false, false),
            row(2, "host 3", "", "", "live", false, false, true),
            row(3, "host 4", "", "ws", "disconnected", true, false, false),
            row(4, "host 5", "", "ws", "live", false, false, true),
            row(5, "host 6", "", "lone-hw", "live", false, false, true),
        ]);
        for privacy in [1u8, 2] {
            s.resize(100, 24);
            s.clear();
            let priv_cx = Ctx { privacy, ..Ctx::DEFAULT };
            draw(&mut View::default(), &priv_rows, &priv_cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0);
            let pout = s.frame_text();
            assert!(!pout.contains("ws") && !pout.contains("lone-hw") && !pout.contains("Address"), "privacy {privacy} leaked:\n{pout}");
            assert!(pout.contains("┌ host 5 [multi-boot · 3 OS]"), "privacy {privacy}:\n{pout}");
            assert!(pout.contains("├ host 2"), "privacy {privacy}:\n{pout}");
            assert!(pout.contains("└ host 4"), "privacy {privacy}:\n{pout}");
            assert!(pout.contains("standby (host 5)"), "privacy {privacy}:\n{pout}");
        }
    }

    #[test]
    fn narrow_and_privacy_layouts_do_not_overlap() {
        let mut v = View::default();
        let rows = sample_rows();

        // Narrow/mobile widths stay clean, clipped == 0, and preserve column separation.
        for (sw, sh) in [(44, 16), (36, 16), (24, 12)] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&mut v, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = s.frame_text();
            assert!(out.contains("Host"), "{sw}x{sh}:\n{out}");
            assert!(!out.contains("Address"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("┌"), "{sw}x{sh}:\n{out}");
            assert!(out.contains("└"), "{sw}x{sh}:\n{out}");
        }

        // Privacy >= 1 hides Address and raw machine name while keeping bracket and generic badge.
        let mut s = Screen::default();
        s.resize(100, 24);
        let mut hits = Hits::default();
        let priv_cx = Ctx { privacy: 1, ..Ctx::DEFAULT };
        draw(&mut v, &rows, &priv_cx, &mut s, &mut hits);
        assert_eq!(s.clipped, 0);
        let out = s.frame_text();
        assert!(!out.contains("Address"), "{out}");
        assert!(!out.contains("[minipc"), "{out}");
        assert!(out.contains("multi-boot · 2 OS"), "{out}");
        assert!(out.contains("standby (win-minipc) "), "{out}");
        assert!(out.contains("[Disconnect]"), "{out}");
    }

    #[test]
    fn footer_m_group_edit_prompt_privacy_and_live_health_warnings() {
        let mut rows = sample_rows();
        // Give live mac-mini-m6 a degraded helper warning while keeping live = true.
        if let Some(mac) = rows.iter_mut().find(|r| r.name == "mac-mini-m6") {
            mac.status = "live (!HELPER)".into();
            mac.warn = true;
        }
        let mut v = View::default();

        // Wide & medium widths show `m group` footer hint and render `live (!HELPER)` unclipped.
        for (sw, sh) in [(100, 24), (56, 20)] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&mut v, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = s.frame_text();
            assert!(out.contains("m group"), "missing m group footer at {sw}x{sh}:\n{out}");
            assert!(hits.has(Act::Key(b'm')), "m group should be clickable at {sw}x{sh}");
            assert!(out.contains("live (!HELPER)"), "missing health warning at {sw}x{sh}:\n{out}");
            assert!(out.contains("standby (win-minipc)"), "standby intact at {sw}x{sh}:\n{out}");
        }

        // Very narrow width gracefully omits `m group` without clipping.
        {
            let mut s = Screen::default();
            s.resize(36, 16);
            let mut hits = Hits::default();
            draw(&mut v, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
            assert_eq!(s.clipped, 0);
            let out = s.frame_text();
            assert!(!out.contains("m group"), "very narrow footer omits m group:\n{out}");
        }

        // Edit mode draws inline prompt + edit footer, disables row toggle hits, and hides raw draft at privacy >= 1.
        let mut v_edit = View { sel: 1, sel_host: Some(1), edit_machine: Some((1, "secret-box".into())), ..View::default() };
        let mut s = Screen::default();
        s.resize(84, 20);
        let mut hits = Hits::default();
        draw(&mut v_edit, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
        assert_eq!(s.clipped, 0);
        let edit_out = s.frame_text();
        assert!(edit_out.contains("group (lin-minipc): secret-box▏"), "{edit_out}");
        assert!(edit_out.contains("Enter save (empty clears)") && edit_out.contains("Esc cancel"), "{edit_out}");
        assert!(!hits.has(Act::HostToggle(1)), "row toggle hits disabled while editing");

        s.clear();
        hits.clear();
        draw(&mut v_edit, &rows, &Ctx { privacy: 1, ..Ctx::DEFAULT }, &mut s, &mut hits);
        assert_eq!(s.clipped, 0);
        let priv_edit = s.frame_text();
        assert!(!priv_edit.contains("secret-box"), "privacy >= 1 must never render raw draft:\n{priv_edit}");
        assert!(priv_edit.contains("hidden in privacy mode"), "{priv_edit}");

        // Narrow 36-col terminal with a long hostname still reserves room for the draft and `▏` cursor.
        let long_rows = vec![
            row(0, "local", "/tmp/bedside.sock", "", "local", false, true, true),
            row(1, "production-windows-workstation", "100.64.0.10:7777", "", "live", false, false, true),
        ];
        let mut v_long = View { sel: 1, sel_host: Some(1), edit_machine: Some((1, "gpu-box".into())), ..View::default() };
        for (sw, sh) in [(36, 16), (24, 14)] {
            let mut ns = Screen::default();
            ns.resize(sw, sh);
            let mut nhits = Hits::default();
            draw(&mut v_long, &long_rows, &Ctx::DEFAULT, &mut ns, &mut nhits);
            assert_eq!(ns.clipped, 0, "{sw}x{sh}");
            let nout = ns.frame_text();
            assert!(nout.contains("gpu-box▏"), "draft + cursor must stay visible with long hostname at {sw}x{sh}:\n{nout}");
        }
    }

    #[test]
    fn live_disk_warning_renders_in_warn_style_and_preserves_cluster_live_sort() {
        let mut local_disk = row(0, "local", "/tmp/bedside.sock", "", "local (!DISK)", false, true, true);
        local_disk.warn = true;
        let mut live_disk = row(2, "win-minipc", "100.77.201.81:7777", "minipc", "live (!DISK)", false, false, true);
        live_disk.warn = true;
        let rows = cluster_rows(vec![
            local_disk,
            row(1, "lin-minipc", "100.86.204.19:7777", "minipc", "standby (win-minipc)", false, false, false),
            live_disk,
            row(3, "lin-nas", "100.109.19.22:7777", "", "live", false, false, true),
        ]);
        // live (!DISK) keeps live=true so it sorts first in its multi-boot cluster ahead of standby.
        assert_eq!(rows[1].name, "win-minipc");
        assert_eq!(rows[1].cluster, ClusterPos::First);
        assert_eq!(rows[2].name, "lin-minipc");
        assert_eq!(rows[2].cluster, ClusterPos::Last);

        let cx = Ctx::DEFAULT;
        let mut v = View::default();
        for (sw, sh, expect) in [(100, 24, "live (!DISK)"), (56, 20, "live (!DISK)"), (32, 16, "!DISK"), (24, 12, "!DISK")] {
            let mut s = Screen::default();
            s.resize(sw, sh);
            let mut hits = Hits::default();
            draw(&mut v, &rows, &cx, &mut s, &mut hits);
            assert_eq!(s.clipped, 0, "{sw}x{sh}");
            let out = s.frame_text();
            assert!(out.contains(expect), "missing {expect} at {sw}x{sh}:\n{out}");
            if sw >= 56 {
                assert!(out.contains("local (!DISK)"), "missing local (!DISK) at {sw}x{sh}:\n{out}");
            }
            // Verify the status badge is painted in warn_st (fg == th.available.e).
            let needle: Vec<char> = expect.chars().collect();
            let mut count_warn = 0;
            for y in 0..s.h {
                let line = &s.back[y * s.w..(y + 1) * s.w];
                for x in 0..=s.w.saturating_sub(needle.len()) {
                    if line[x..x + needle.len()].iter().map(|c| c.ch).eq(needle.iter().copied()) {
                        assert_eq!(line[x].st.fg, cx.warn_st().fg, "{expect} must use warn style at {sw}x{sh}");
                        count_warn += 1;
                    }
                }
            }
            assert!(count_warn >= 1, "failed to locate {expect} cells at {sw}x{sh}");
            if sw <= 32 {
                assert!(count_warn >= 2, "both local (!DISK) and live (!DISK) should stay readable at {sw}x{sh}:\n{out}");
            }
        }
    }

    #[test]
    fn tail_fit_handles_ascii_multibyte_and_wide_cjk() {
        assert_eq!(tail_fit("abcdef", 10), "abcdef");
        assert_eq!(tail_fit("abcdef", 4), "cdef");
        assert_eq!(tail_fit("abcdef", 0), "");

        // Multibyte non-ASCII (each 1 display column) never splits a UTF-8 codepoint.
        assert_eq!(tail_fit("αβγδε", 3), "γδε");
        assert_eq!(tail_fit("café-box", 5), "é-box");

        // Wide CJK characters (2 display columns each): must stay within `room`.
        let cjk = "主机名-lab"; // widths: 2 + 2 + 2 + 1 + 1 + 1 + 1 = 10
        assert_eq!(tail_fit(cjk, 10), cjk);
        assert_eq!(tail_fit(cjk, 4), "-lab");
        assert_eq!(tail_fit(cjk, 5), "-lab"); // adding '名' (width 2) would exceed 5
        assert_eq!(tail_fit(cjk, 6), "名-lab");
        assert_eq!(tail_fit(cjk, 7), "名-lab");
        assert_eq!(tail_fit(cjk, 8), "机名-lab");
        for room in 0..=12 {
            let s = tail_fit(cjk, room);
            assert!(ulen(s) <= room, "room={room} produced {s:?} (width {})", ulen(s));
        }
        // TUI-059: combining marks stay attached to their base character and never orphan at start
        assert_eq!(tail_fit("ae\u{0301}", 1), "e\u{0301}");
        assert_eq!(tail_fit("ae\u{0301}x", 1), "x");
        assert_eq!(tail_fit("ae\u{0301}x", 2), "e\u{0301}x");
    }

    #[test]
    fn hosts_scroll_first_persists_when_stepping_up() {
        // TUI-057: scrolling past list_h updates scroll.first so pressing Up keeps the viewport steady
        let rows: Vec<RowInfo> = (0..12).map(|i| row(i, &format!("h{i}"), "10.0.0.1:7777", "", "live", false, i == 0, true)).collect();
        let mut v = View::default();
        let mut s = Screen::default();
        s.resize(80, 10); // list_h = 3
        let mut hits = Hits::default();
        draw(&mut v, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
        for _ in 0..6 {
            v.select(1, &rows);
            draw(&mut v, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
        }
        assert_eq!(v.sel, 6);
        let first_at_6 = v.scroll.first;
        assert!(first_at_6 > 0);
        // Stepping up by 1 must keep the viewport anchored instead of jumping upward with sel
        v.select(-1, &rows);
        draw(&mut v, &rows, &Ctx::DEFAULT, &mut s, &mut hits);
        assert_eq!(v.sel, 5);
        assert_eq!(v.scroll.first, first_at_6);
    }

    #[test]
    fn cluster_rows_linear_ordering_and_cached_navigation() {
        let input = vec![
            row(0, "local", "/tmp/s", "", "local", false, true, true),
            row(1, "ws-disc", "10.0.0.1:7777", "ws", "disconnected", true, false, false),
            row(2, "solo", "10.0.0.2:7777", "lone", "live", false, false, true),
            row(3, "box-off", "10.0.0.3:7777", "box", "standby (box-live)", false, false, false),
            row(4, "ws-live", "10.0.0.4:7777", "ws", "live", false, false, true),
            row(5, "nas", "10.0.0.5:7777", "", "live", false, false, true),
            row(6, "ws-stby", "10.0.0.6:7777", "ws", "standby (ws-live)", false, false, false),
            row(7, "box-live", "10.0.0.7:7777", "box", "live", false, false, true),
        ];
        let rows = cluster_rows(input);
        let summary: Vec<(usize, ClusterPos, usize)> = rows.iter().map(|r| (r.idx, r.cluster, r.cluster_len)).collect();
        assert_eq!(
            summary,
            vec![
                (0, ClusterPos::None, 0),
                (4, ClusterPos::First, 3),
                (6, ClusterPos::Mid, 3),
                (1, ClusterPos::Last, 3),
                (2, ClusterPos::None, 0),
                (7, ClusterPos::First, 2),
                (3, ClusterPos::Last, 2),
                (5, ClusterPos::None, 0),
            ]
        );

        let mut v = View::default();
        v.sync_sel(&rows);
        assert_eq!(v.last_row_count(), rows.len());
        assert_eq!((v.sel, v.sel_host), (0, Some(0)));

        // Stepping forward/backward and Home/End follow clustered visual order via cached indices.
        v.select_cached(1);
        assert_eq!((v.sel, v.sel_host), (1, Some(4)));
        v.select_cached(2);
        assert_eq!((v.sel, v.sel_host), (3, Some(1)));
        assert!(v.nav_cached(Nav::End));
        assert_eq!((v.sel, v.sel_host), (7, Some(5)));
        v.select_cached(1); // wraps to 0
        assert_eq!((v.sel, v.sel_host), (0, Some(0)));
        v.select_cached(-1); // wraps to end
        assert_eq!((v.sel, v.sel_host), (7, Some(5)));
        assert!(v.nav_cached(Nav::Home));
        assert_eq!((v.sel, v.sel_host), (0, Some(0)));
    }
}

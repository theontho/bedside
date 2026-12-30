use super::super::SBuf;
use super::*;

// ---------------------------------------------------------------- drawing

pub(super) fn box_ink(cx: &Ctx, i: usize) -> Ink {
    let th = cx.th;
    match i % 4 {
        0 => th.cpu_box,
        1 => th.mem_box,
        2 => th.net_box,
        _ => th.proc_box,
    }
}

pub(super) const SUPERSCRIPT: [&str; 9] = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"];

/// Smallest card that shows CPU, RAM and the info line (border included):
/// below it the view scrolls instead of squeezing the cards.
pub const CARD_MIN: usize = 5;

/// Minimum card height on narrow mobile viewports (border included):
/// 2 border rows + 4 meter/info rows (CPU, GPU, RAM, info) + 6 graph rows
/// (3 CPU + 1 divider + 2 GPU), so cards never smush vertically on phones
/// and instead start scrolling when hosts overflow.
pub const MOBILE_CARD_MIN: usize = 12;

/// True for narrow mobile fleet viewports (below `BARE_BELOW` columns and
/// tall enough to show mobile cards above the touch dock, excluding very
/// short panes like 40×12 where compact rows or the table fit better).
pub(crate) fn mobile_cards(w: usize, h: usize) -> bool {
    w < btop::BARE_BELOW && h >= 16
}

/// Minimum card height for a fleet viewport of size `w` × `h`.
pub fn card_min(w: usize, h: usize) -> usize {
    if mobile_cards(w, h) { MOBILE_CARD_MIN } else { CARD_MIN }
}

/// Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
/// screen from row `first`; `avail` rows for the cards (the rest is the
/// footer). Scrolls when every row does not fit at the minimum card height.
/// On narrow mobile viewports (`w < BARE_BELOW`), overflow switches to
/// `line_mode` so finger swipes and drags scroll smoothly line by line rather
/// than jumping card by card.
#[derive(Clone, Copy, Debug, Default)]
pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    pub vis: usize,
    pub first: usize,
    pub avail: usize,
    pub footer: bool,
    /// True on mobile card viewports when cards overflow: scroll counts
    /// terminal rows (`0..=max_scroll()`), each card row has uniform height
    /// `card_h`, and `first` is the top visible card row (`line_scroll / card_h`).
    pub line_mode: bool,
    /// Uniform height of each card row in `line_mode` (0 otherwise).
    pub card_h: usize,
    /// First terminal row shown in `line_mode` (0 otherwise).
    pub line_scroll: usize,
}

impl Grid {
    pub fn scrolls(&self) -> bool {
        self.vis < self.rows
    }
    pub fn max_first(&self) -> usize {
        self.rows - self.vis
    }
    /// Maximum scroll offset in the active scroll unit (terminal lines in
    /// `line_mode`, card rows otherwise).
    pub fn max_scroll(&self) -> usize {
        if self.line_mode { (self.rows * self.card_h).saturating_sub(self.avail) } else { self.max_first() }
    }
    /// Current clamped scroll offset in the active scroll unit.
    pub fn scroll_val(&self) -> usize {
        if self.line_mode { self.line_scroll } else { self.first }
    }
    /// Height of visible row `ri` (rows share the space, the first ones get
    /// the remainder; uniform `card_h` in `line_mode`).
    pub fn row_h(&self, ri: usize) -> usize {
        if self.line_mode {
            return self.card_h;
        }
        if self.vis == 0 {
            return 0;
        }
        self.avail / self.vis + usize::from(ri < self.avail % self.vis)
    }
    /// Hosts wholly above the visible viewport.
    pub fn above(&self) -> usize {
        self.first * self.cols
    }
    /// Hosts wholly below the visible viewport.
    pub fn below(&self, n: usize) -> usize {
        if self.line_mode {
            let shown_rows = (self.line_scroll + self.avail).div_ceil(self.card_h.max(1));
            n.saturating_sub(shown_rows * self.cols)
        } else {
            n.saturating_sub((self.first + self.vis) * self.cols)
        }
    }
    /// True when content exists above the current scroll offset.
    #[cfg(test)]
    pub fn has_above(&self) -> bool {
        if self.line_mode { self.line_scroll > 0 } else { self.above() > 0 }
    }
    /// True when content exists below the current scroll offset.
    #[cfg(test)]
    pub fn has_below(&self, n: usize) -> bool {
        if self.line_mode { self.line_scroll < self.max_scroll() } else { self.below(n) > 0 }
    }
}

pub fn grid_for(w: usize, h: usize, n: usize, scroll: usize) -> Grid {
    grid_for_min(w, h, n, scroll, card_min(w, h))
}

pub(crate) fn grid_for_min(w: usize, h: usize, n: usize, scroll: usize, min_h: usize) -> Grid {
    // columns: in a short pane (under 24 rows) the hosts sit side by side,
    // as many as get 32 columns each, like the host view's strip; otherwise
    // two on wide screens, or when one column would leave boxes shorter
    // than their content
    let mut g = Grid { footer: h >= 12, ..Grid::default() };
    g.avail = if g.footer { h - 1 } else { h };
    g.cols = if n == 0 {
        1
    } else if h < 24 {
        (w / 32).clamp(1, n)
    } else if n >= 2 && (w >= 160 || (w >= 100 && g.avail / n < 6)) {
        2
    } else {
        1
    };
    g.rows = n.div_ceil(g.cols);
    g.vis = g.rows;
    if g.rows > 0 && g.avail / g.rows < min_h {
        // a short pane that scrolls gets a footer row for the "more" counts
        if !g.footer && h >= 4 {
            g.footer = true;
            g.avail = h - 1;
        }
        g.vis = (g.avail / min_h).clamp(1, g.rows);
    }
    if w < btop::BARE_BELOW && g.scrolls() {
        g.line_mode = true;
        g.card_h = min_h.min(g.avail).max(1);
        let max_line = (g.rows * g.card_h).saturating_sub(g.avail);
        g.line_scroll = scroll.min(max_line);
        g.first = g.line_scroll / g.card_h;
    } else {
        g.first = scroll.min(g.rows - g.vis);
    }
    g
}

/// Per-slot multi-boot cluster metadata for an ordered slice of visible fleet
/// hosts (shared by Fleet cards, Fleet table, and Period view).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GroupMeta {
    /// Position in a contiguous visible multi-boot cluster of >= 2 rows.
    pub vis_pos: super::super::hostsview::ClusterPos,
    /// Number of visible rows in this contiguous cluster (0 if not visibly clustered).
    pub vis_len: usize,
    /// 1-based ordinal within the visible cluster (1..=vis_len), or 0 if not clustered.
    pub vis_ord: usize,
    /// Total non-dup hosts sharing this `machine` group (0 if < 2).
    pub group_len: usize,
    /// Stable color-slot index shared by all visible members of a cluster.
    pub color_slot: usize,
}

/// Compute per-row multi-boot cluster metadata for an already-clustered `order`.
pub(super) fn group_meta(f: &Fleet, order: &[usize]) -> Vec<GroupMeta> {
    use super::super::hostsview::ClusterPos;
    let mut out: Vec<GroupMeta> = order
        .iter()
        .enumerate()
        .map(|(slot, &hi)| {
            let gl = f.machine_group_len(hi);
            GroupMeta { vis_pos: ClusterPos::None, vis_len: 0, vis_ord: 0, group_len: if gl >= 2 { gl } else { 0 }, color_slot: slot }
        })
        .collect();
    let mut i = 0;
    while i < order.len() {
        let m = f.hosts[order[i]].machine.as_str();
        if m.is_empty() {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < order.len() && f.hosts[order[j]].machine == m {
            j += 1;
        }
        let run = j - i;
        if run >= 2 {
            for (p, meta) in out[i..j].iter_mut().enumerate() {
                meta.vis_len = run;
                meta.vis_ord = p + 1;
                meta.vis_pos = if p == 0 {
                    ClusterPos::First
                } else if p + 1 == run {
                    ClusterPos::Last
                } else {
                    ClusterPos::Mid
                };
                meta.color_slot = i;
            }
        }
        i = j;
    }
    out
}

/// Compact top-border multi-boot badge for a Fleet card, never leaking raw
/// `machine` names at `privacy >= 1`.
pub(super) fn card_group_badge(privacy: u8, machine: &str, meta: GroupMeta, room: usize) -> Option<SBuf<64>> {
    if meta.group_len < 2 || room < 3 {
        return None;
    }
    let candidates: [Option<SBuf<64>>; 3] = if meta.vis_len >= 2 {
        let (ord, tot) = (meta.vis_ord, meta.group_len.max(meta.vis_len));
        if privacy == 0 && !machine.is_empty() {
            [Some(sf!(64, "{machine} {ord}/{tot}")), Some(sf!(64, "{ord}/{tot} OS")), Some(sf!(64, "{ord}/{tot}"))]
        } else {
            [Some(sf!(64, "multi-boot {ord}/{tot}")), Some(sf!(64, "{ord}/{tot} OS")), Some(sf!(64, "{ord}/{tot}"))]
        }
    } else if privacy == 0 && !machine.is_empty() {
        [Some(sf!(64, "{machine} · {} OS", meta.group_len)), Some(sf!(64, "{machine}")), Some(sf!(64, "{} OS", meta.group_len))]
    } else {
        [Some(sf!(64, "multi-boot · {} OS", meta.group_len)), Some(sf!(64, "{} OS", meta.group_len)), None]
    };
    candidates.into_iter().flatten().find(|c| ulen(c) <= room)
}

/// The whole fleet view: boxes in a grid, then the footer (or `status`).
/// Clickable things (cards, the footer's keys and "more" counts) go to `hits`;
/// graph regions for mouse hover go to `graphs`.
pub(crate) fn draw(
    f: &mut Fleet,
    cx: &Ctx,
    s: &mut Screen,
    status: &str,
    mut hits: Option<&mut Hits>,
    hover: Option<GraphHover>,
    mut graphs: Option<&mut GraphZones>,
) {
    if !f.period_on {
        f.refresh_copies(None);
    }
    if f.period_on {
        f.table_on = false;
        table::draw_period(f, cx, s, status, hits);
        return;
    }
    // the hosts shown (filtered, with folded offline hosts in the compact strip),
    // in the order picked
    let folded = f.folded_hosts();
    let order = table::order(f, cx.privacy);
    f.table_on = table::use_table(f.layout, s.w, s.h, order.len());
    if f.table_on {
        table::draw_table(f, cx, s, status, hits, hover, graphs, &order, &folded);
        return;
    }
    let nv = order.len();
    f.shown.clone_from(&order);
    let has_strip = !folded.is_empty() && s.h >= 6;
    let card_h = s.h.saturating_sub(usize::from(has_strip));
    let prev_g = f.grid;
    let probe = grid_for(s.w, card_h, nv, 0);
    // When resizing between mobile line-scroll mode and desktop card-row mode
    // (or changing mobile card height), convert the scroll offset so the same
    // top host stays in view.
    if prev_g.rows > 0 && (prev_g.line_mode != probe.line_mode || prev_g.card_h != probe.card_h) {
        let top_row = if prev_g.line_mode { f.scroll / prev_g.card_h.max(1) } else { f.scroll };
        let top_host = top_row.saturating_mul(prev_g.cols.max(1));
        let new_row = top_host / probe.cols.max(1);
        f.scroll = if probe.line_mode { new_row.saturating_mul(probe.card_h) } else { new_row };
    }
    let g = grid_for(s.w, card_h, nv, f.scroll);
    f.grid = g;
    f.scroll = g.scroll_val();
    let metas = group_meta(f, &order);
    if g.line_mode {
        let first_ri = g.line_scroll / g.card_h;
        let end_ri = (g.line_scroll + g.avail).div_ceil(g.card_h).min(g.rows);
        let slice_h = (end_ri - first_ri) * g.card_h;
        let offset = g.line_scroll - first_ri * g.card_h;
        let mut v = std::mem::take(&mut f.vscr);
        v.resize_grid(s.w, slice_h);
        v.clear();
        v.clipped = 0;
        if let Some(ht) = hits.as_deref_mut() {
            ht.dy = offset;
            ht.clip_h = g.avail;
        }
        if let Some(gz) = graphs.as_deref_mut() {
            gz.dy = offset;
            gz.clip_h = g.avail;
        }
        for ri in first_ri..end_ri {
            let y = (ri - first_ri) * g.card_h;
            let first = ri * g.cols;
            let in_row = g.cols.min(nv - first);
            let mut x = 0;
            for ci in 0..in_row {
                let bw = s.w / in_row + usize::from(ci < s.w % in_row);
                let slot = first + ci;
                let hi = order[slot];
                let h = &f.hosts[hi];
                let sib = (h.state != HostState::Live).then(|| f.live_sibling_idx(hi)).flatten().map(|si| f.hosts[si].label(cx.privacy));
                let alert_span = host_box(
                    cx,
                    &mut v,
                    Rect { x, y, w: bw, h: g.card_h },
                    h,
                    sib.as_deref(),
                    metas[slot],
                    f.cursor == Some(h.idx),
                    hover,
                    hits.as_deref_mut(),
                    graphs.as_deref_mut(),
                );
                if let Some(ht) = hits.as_deref_mut() {
                    ht.add(x, y, bw, g.card_h, Act::Host(h.idx));
                    if let Some((ax, aw)) = alert_span {
                        ht.add(ax, y, aw, 1, Act::Alert(h.idx));
                    }
                }
                x += bw;
            }
        }
        if let Some(ht) = hits.as_deref_mut() {
            ht.dy = 0;
            ht.clip_h = usize::MAX;
        }
        if let Some(gz) = graphs.as_deref_mut() {
            gz.dy = 0;
            gz.clip_h = usize::MAX;
        }
        s.clipped += v.clipped;
        let copy_rows = g.avail.min(slice_h.saturating_sub(offset));
        let from = offset * s.w;
        s.back[..copy_rows * s.w].copy_from_slice(&v.back[from..from + copy_rows * s.w]);
        f.vscr = v;
    } else {
        let mut y = 0;
        for vi in 0..g.vis {
            let ri = g.first + vi;
            let bh = g.row_h(vi);
            let first = ri * g.cols;
            let in_row = g.cols.min(nv - first);
            let mut x = 0;
            for ci in 0..in_row {
                let bw = s.w / in_row + usize::from(ci < s.w % in_row);
                let slot = first + ci;
                let hi = order[slot];
                let h = &f.hosts[hi];
                let sib = (h.state != HostState::Live).then(|| f.live_sibling_idx(hi)).flatten().map(|si| f.hosts[si].label(cx.privacy));
                let alert_span = host_box(
                    cx,
                    s,
                    Rect { x, y, w: bw, h: bh },
                    h,
                    sib.as_deref(),
                    metas[slot],
                    f.cursor == Some(h.idx),
                    hover,
                    hits.as_deref_mut(),
                    graphs.as_deref_mut(),
                );
                if let Some(ht) = hits.as_deref_mut() {
                    ht.add(x, y, bw, bh, Act::Host(h.idx));
                    if let Some((ax, aw)) = alert_span {
                        ht.add(ax, y, aw, 1, Act::Alert(h.idx));
                    }
                }
                x += bw;
            }
            y += bh;
        }
    }
    if has_strip {
        let sy = if g.footer { s.h - 2 } else { s.h - 1 };
        draw_offline_strip(f, &folded, cx, s, sy, hits.as_deref_mut());
    }
    if g.footer {
        let fy = s.h - 1;
        // only while there is something to scroll to; kept in view (the
        // other hints, or a status message, give way to them)
        let ab = if g.line_mode {
            if g.line_scroll > 0 { sf!(24, "▲ {} rows", g.line_scroll) } else { sf!(24, "") }
        } else {
            let up = g.above();
            if up > 0 { sf!(24, "▲ {up} more") } else { sf!(24, "") }
        };
        let bb = if g.line_mode {
            let rem = g.max_scroll().saturating_sub(g.line_scroll);
            if rem > 0 { sf!(24, "▼ {rem} rows") } else { sf!(24, "") }
        } else {
            let down = g.below(nv);
            if down > 0 { sf!(24, "▼ {down} more") } else { sf!(24, "") }
        };
        let more = [Hint::act(&ab, Act::Nav(Nav::PageUp)), Hint::act(&bb, Act::Nav(Nav::PageDown))];
        if let Some(fl) = table::filter_hint(f) {
            let segs = [Hint::new(&fl).styled(cx.hi_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, s.w, &segs, 1, hits);
        } else if !status.is_empty() {
            let segs = [Hint::new(status).styled(cx.warn_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, s.w, &segs, 1, hits);
        } else {
            let nb = sf!(32, "1-{} or Enter opens a host", f.hosts.len().clamp(1, 9));
            let hb = table::count_hint(f, nv);
            // past the fleet's MAX_HOSTS: counted, never shown
            let mb = if f.extra > 0 { sf!(32, "+{} not shown", f.extra) } else { sf!(32, "") };
            let sb = table::sort_hint(f);
            let off_n = f.offline_count();
            let ob = if !folded.is_empty() {
                sf!(24, "o offline ({})", folded.len())
            } else if f.show_offline && off_n > 0 {
                sf!(24, "o hide offline")
            } else {
                sf!(24, "")
            };
            let segs = [
                Hint::new("q quits"),
                Hint::new(if f.filter.is_empty() { "" } else { &hb }).styled(cx.hi_st()),
                Hint::act("f host view", Act::Key(b'f')),
                Hint::act("e periods", Act::Key(b'e')),
                Hint::act(if f.layout == table::Layout::Auto { "v table" } else { "v auto" }, Act::Key(b'v')),
                Hint::act(&ob, Act::Key(b'o')),
                Hint::act("H hosts", Act::Key(b'H')),
                Hint::act("/ filter", Act::Key(b'/')),
                Hint::new(&nb),
                Hint::new(if f.filter.is_empty() { &hb } else { "" }),
                Hint::new(&mb),
                Hint::new(&sb),
                more[0],
                more[1],
            ];
            super::super::input::hint_line(s, fy, s.w, &segs, segs.len() - 2, hits);
        }
    }
}

/// Compact 1-row summary strip for folded offline, disconnected, and multi-boot
/// standby hosts above the footer. Groups N-1 standby siblings of the same live
/// multi-boot host cleanly (e.g. `arch-box, ubu-box (win-box on)`). Clicking
/// the strip expands (`o`); clicking `H hosts` opens the Hosts settings modal.
pub(super) fn draw_offline_strip(f: &Fleet, folded: &[usize], cx: &Ctx, s: &mut Screen, y: usize, mut hits: Option<&mut Hits>) {
    if folded.is_empty() || y >= s.h || s.w < 12 {
        return;
    }
    let w = s.w;
    let right_o = "o show";
    let right_h = "H hosts";
    let right_w = if w >= 36 { ulen(right_o) + 3 + ulen(right_h) } else { ulen(right_o) };
    let left_room = w.saturating_sub(right_w + 2);
    let mut x = s.text(0, y, &sf!(24, "offline ({}): ", folded.len()), Style::DIM, left_room);

    // Build strip items, grouping non-disconnected standby siblings that share
    // the same live sibling into one compact entry (`a, b (live on)`).
    use std::fmt::Write as _;
    let mut consumed = vec![false; folded.len()];
    let mut items: Vec<(usize, SBuf<96>)> = Vec::new();
    for (k, &hi) in folded.iter().enumerate() {
        if consumed[k] {
            continue;
        }
        let h = &f.hosts[hi];
        if h.is_disconnected() {
            consumed[k] = true;
            items.push((1, sf!(96, "{} (disconnected)", h.label(cx.privacy))));
        } else if let Some(si) = (h.state != HostState::Live).then(|| f.live_sibling_idx(hi)).flatten() {
            let mut buf = sf!(96, "{}", h.label(cx.privacy));
            let mut cnt = 1usize;
            consumed[k] = true;
            for (j, &hj) in folded.iter().enumerate().skip(k + 1) {
                if !consumed[j] && !f.hosts[hj].is_disconnected() && f.hosts[hj].state != HostState::Live && f.live_sibling_idx(hj) == Some(si) {
                    consumed[j] = true;
                    cnt += 1;
                    let _ = write!(buf, ", {}", f.hosts[hj].label(cx.privacy));
                }
            }
            let _ = write!(buf, " ({} on)", f.hosts[si].label(cx.privacy));
            items.push((cnt, buf));
        } else {
            consumed[k] = true;
            items.push((1, sf!(96, "{}", h.label(cx.privacy))));
        }
    }

    let mut shown_hosts = 0;
    for (idx, (cnt, text)) in items.iter().enumerate() {
        let sep = if idx > 0 { " · " } else { "" };
        let seg_w = ulen(sep) + ulen(text);
        if x + seg_w > left_room {
            let rem = folded.len().saturating_sub(shown_hosts);
            let tail = sf!(16, " +{rem}");
            if rem > 0 && x + ulen(&tail) <= left_room {
                s.text(x, y, &tail, Style::DIM, left_room.saturating_sub(x));
            }
            break;
        }
        if !sep.is_empty() {
            x += s.text(x, y, sep, cx.gtext(), left_room.saturating_sub(x));
        }
        x += s.text(x, y, text, cx.gtext(), left_room.saturating_sub(x));
        shown_hosts += cnt;
    }
    if let Some(ht) = hits.as_deref_mut() {
        ht.add(0, y, left_room.max(1), 1, Act::Key(b'o'));
    }
    let mut rx = w.saturating_sub(right_w);
    let ow = s.text(rx, y, right_o, cx.hi_st(), w.saturating_sub(rx));
    if let Some(ht) = hits.as_deref_mut() {
        ht.add(rx, y, ow, 1, Act::Key(b'o'));
    }
    rx += ow;
    if w >= 36 {
        rx += s.text(rx, y, " · ", Style::DIM, w.saturating_sub(rx));
        let hw = s.text(rx, y, right_h, cx.hi_st(), w.saturating_sub(rx));
        if let Some(ht) = hits {
            ht.add(rx, y, hw, 1, Act::Key(b'H'));
        }
    }
}

/// True when `info` reports a missing, stale, denied, or stopped privileged
/// telemetry helper (macOS `note.helper`, Windows `note.power` PerfLib denied,
/// Linux `note.rapl`/`note.vcio`/`note.qcom`/`note.smart`). Ignores normal
/// hardware-absence or informational notes (`note.cgroup`, `no RAPL ...`,
/// `IOReport unavailable`).
pub(crate) fn helper_degraded(info: &Info) -> bool {
    info.iter().any(|(k, v)| {
        let v = v.trim();
        if v.is_empty() {
            return false;
        }
        match k {
            "note.helper" => true,
            "note.rapl" => !v.to_ascii_lowercase().starts_with("no rapl"),
            "note.vcio" | "note.qcom" | "note.smart" => true,
            "note.power" => {
                let low = v.to_ascii_lowercase();
                low.contains("helper") || low.contains("denied") || low.contains("stale") || low.contains("stopped")
            }
            _ => false,
        }
    })
}

/// Filesystem capacity usage threshold (%) that triggers the `!DISK` / `!DSK`
/// health alert across Fleet cards, Fleet table, and `H` Hosts modal.
pub(crate) const DISK_WARN_PCT: f64 = 95.0;

/// Highest reported filesystem capacity usage percentage (`fs.<label>.used` /
/// `fs.<label>.size`), or `None` when no valid filesystem series exist.
pub(crate) fn max_fs_usage_pct(dir: &Dir) -> Option<f64> {
    let mut max_pct: Option<f64> = None;
    for name in &dir.names {
        let Some(label) = name.strip_prefix("fs.").and_then(|x| x.strip_suffix(".size")) else {
            continue;
        };
        if label.is_empty() {
            continue;
        }
        let Some(size) = dir.get(name).filter(|&v| v.is_finite() && v > 0.0) else {
            continue;
        };
        let used = if label.len() <= 120 { dir.get(&sf!(128, "fs.{label}.used")) } else { dir.get(&format!("fs.{label}.used")) };
        let Some(used) = used.filter(|&v| v.is_finite() && v >= 0.0) else {
            continue;
        };
        let pct = (100.0 * used / size).clamp(0.0, 100.0);
        max_pct = Some(max_pct.map_or(pct, |cur| cur.max(pct)));
    }
    max_pct
}

/// Compact hardware/storage/power/helper health anomaly badge from a live
/// host's `info` and `dir`: `(card_badge, table_state_badge)`. Returns `None`
/// when healthy.
pub(crate) fn health_alert_of(info: &Info, dir: &Dir) -> Option<(&'static str, &'static str)> {
    if info.iter().any(|(k, v)| k.starts_with("zfs.") && !v.eq_ignore_ascii_case("ONLINE")) {
        return Some(("!ZFS", "!ZFS"));
    }
    if info.iter().any(|(k, v)| k.starts_with("md.") && (v.contains("degraded") || v.contains("inactive") || v.contains("FAILED")))
        || dir.names.iter().any(|n| n.starts_with("md.") && n.ends_with(".degraded") && dir.get(n).is_some_and(|v| v > 0.0))
    {
        return Some(("!RAID", "!RAID"));
    }
    if info.iter().any(|(k, v)| {
        k.starts_with("smart.") && {
            let v = v.trim();
            !v.is_empty() && !v.eq_ignore_ascii_case("ok")
        }
    }) || dir.names.iter().any(|n| n.starts_with("d.") && n.ends_with(".health") && dir.get(n).is_some_and(|v| v > 0.0))
    {
        return Some(("!SMART", "!SMRT"));
    }
    if dir.get("pi.uv").is_some_and(|v| v > 0.0) {
        return Some(("!UV", "!UV"));
    }
    if dir.get("thermal").is_some_and(|v| v >= 2.0) {
        return Some(("!THRM", "!THRM"));
    }
    if max_fs_usage_pct(dir).is_some_and(|p| p >= DISK_WARN_PCT) {
        return Some(("!DISK", "!DSK"));
    }
    if helper_degraded(info) {
        return Some(("!HELPER", "!HLPR"));
    }
    None
}

/// One active warning/error on a host, for the top alert bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AlertDetail {
    /// Compact badge label (e.g. `"!DISK"`, `"!SMART"`, `"!AUTH"`).
    pub badge: &'static str,
    /// Concise 1-line explanation of why the alert triggered (privacy-scrubbed).
    pub reason: String,
}

/// All active hardware/storage/power/helper health alerts on a live host,
/// ordered from highest to lowest severity (matching `health_alert_of`).
pub(crate) fn health_alerts_of(info: &Info, dir: &Dir, privacy: u8, base_10: bool, temp_scale: btheme::TempScale) -> Vec<AlertDetail> {
    let mut out = Vec::new();

    // 1. !ZFS
    let zfs_bad: Vec<(&str, &str)> =
        info.iter().filter_map(|(k, v)| k.strip_prefix("zfs.").filter(|_| !v.eq_ignore_ascii_case("ONLINE")).map(|p| (p, v.trim()))).collect();
    if !zfs_bad.is_empty() {
        let reason = if privacy > 0 {
            format!("ZFS pool degraded ({})", zfs_bad[0].1)
        } else if zfs_bad.len() == 1 {
            format!("ZFS pool '{}' is {}", zfs_bad[0].0, zfs_bad[0].1)
        } else {
            format!("ZFS pool '{}' is {} (+{} more)", zfs_bad[0].0, zfs_bad[0].1, zfs_bad.len() - 1)
        };
        out.push(AlertDetail { badge: "!ZFS", reason });
    }

    // 2. !RAID
    let mut raid_bad: Vec<String> = info
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix("md.").filter(|_| v.contains("degraded") || v.contains("inactive") || v.contains("FAILED")).map(|a| format!("{a}: {}", v.trim()))
        })
        .collect();
    for n in &dir.names {
        if let Some(arr) = n.strip_prefix("md.").and_then(|x| x.strip_suffix(".degraded"))
            && dir.get(n).is_some_and(|v| v > 0.0)
            && !raid_bad.iter().any(|s| s.starts_with(arr))
        {
            raid_bad.push(format!("{arr}: degraded"));
        }
    }
    if !raid_bad.is_empty() {
        let reason = if privacy > 0 {
            "RAID array degraded".into()
        } else if raid_bad.len() == 1 {
            format!("RAID {}", raid_bad[0])
        } else {
            format!("RAID {} (+{} more)", raid_bad[0], raid_bad.len() - 1)
        };
        out.push(AlertDetail { badge: "!RAID", reason });
    }

    // 3. !SMART
    let mut smart_bad: Vec<String> = info
        .iter()
        .filter_map(|(k, v)| {
            let dev = k.strip_prefix("smart.")?;
            let v = v.trim();
            (!v.is_empty() && !v.eq_ignore_ascii_case("ok")).then(|| format!("{dev}: {v}"))
        })
        .collect();
    for n in &dir.names {
        if let Some(dev) = n.strip_prefix("d.").and_then(|x| x.strip_suffix(".health"))
            && dir.get(n).is_some_and(|v| v > 0.0)
            && !smart_bad.iter().any(|s| s.starts_with(dev))
        {
            smart_bad.push(format!("{dev}: health flag"));
        }
    }
    if !smart_bad.is_empty() {
        let reason = if privacy > 0 {
            "SMART health warning on disk".into()
        } else if smart_bad.len() == 1 {
            format!("SMART {}", smart_bad[0])
        } else {
            format!("SMART {} (+{} more)", smart_bad[0], smart_bad.len() - 1)
        };
        out.push(AlertDetail { badge: "!SMART", reason });
    }

    // 4. !UV
    if dir.get("pi.uv").is_some_and(|v| v > 0.0) {
        out.push(AlertDetail { badge: "!UV", reason: "Raspberry Pi undervoltage / power throttling detected".into() });
    }

    // 5. !THRM
    if let Some(lvl) = dir.get("thermal").filter(|&v| v >= 2.0) {
        let desc = match lvl.round() as i64 {
            2 => "serious",
            n if n >= 3 => "critical",
            _ => "high",
        };
        let temp_part = dir.get("t.cpu").map(|c| format!(" · CPU {}", super::super::fmt_temp(c, temp_scale))).unwrap_or_default();
        out.push(AlertDetail { badge: "!THRM", reason: format!("thermal pressure {desc} (level {:.0}{temp_part})", lvl) });
    }

    // 6. !DISK
    let mut full_fs: Vec<(f64, String, f64, f64, f64)> = Vec::new();
    for name in &dir.names {
        let Some(label) = name.strip_prefix("fs.").and_then(|x| x.strip_suffix(".size")) else {
            continue;
        };
        if label.is_empty() {
            continue;
        }
        let Some(size) = dir.get(name).filter(|&v| v.is_finite() && v > 0.0) else {
            continue;
        };
        let used = if label.len() <= 120 { dir.get(&sf!(128, "fs.{label}.used")) } else { dir.get(&format!("fs.{label}.used")) };
        let Some(used) = used.filter(|&v| v.is_finite() && v >= 0.0) else {
            continue;
        };
        let pct = (100.0 * used / size).clamp(0.0, 100.0);
        if pct >= DISK_WARN_PCT {
            let avail_k = if label.len() <= 120 { sf!(128, "fs.{label}.avail").to_string() } else { format!("fs.{label}.avail") };
            let avail = dir.get(&avail_k).filter(|&v| v.is_finite() && v >= 0.0).unwrap_or_else(|| (size - used).max(0.0));
            let mount = info.get(&format!("fs.{label}")).unwrap_or(label).to_string();
            full_fs.push((pct, mount, used, size, avail));
        }
    }
    if !full_fs.is_empty() {
        full_fs.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let (pct, ref mount, used, size, avail) = full_fs[0];
        let fmt_mib = |m: f64| super::super::human_in(base_10, m * 1_048_576.0, "");
        let target = if privacy > 0 { "disk" } else { mount.as_str() };
        let extra = if full_fs.len() > 1 { format!(", +{} more", full_fs.len() - 1) } else { String::new() };
        let reason = format!("{target} {pct:.1}% full ({}/{}, {} free; ≥95%){extra}", fmt_mib(used), fmt_mib(size), fmt_mib(avail));
        out.push(AlertDetail { badge: "!DISK", reason });
    }

    // 7. !HELPER
    let helper_notes: Vec<(&str, &str)> = info
        .iter()
        .filter_map(|(k, v)| {
            let v = v.trim();
            if v.is_empty() {
                return None;
            }
            let degraded = match k {
                "note.helper" | "note.vcio" | "note.qcom" | "note.smart" => true,
                "note.rapl" => !v.to_ascii_lowercase().starts_with("no rapl"),
                "note.power" => {
                    let low = v.to_ascii_lowercase();
                    low.contains("helper") || low.contains("denied") || low.contains("stale") || low.contains("stopped")
                }
                _ => false,
            };
            degraded.then_some((k.strip_prefix("note.").unwrap_or(k), v))
        })
        .collect();
    if !helper_notes.is_empty() {
        let reason = if privacy > 0 {
            "privileged telemetry helper unavailable or stale".into()
        } else if helper_notes.len() == 1 {
            format!("{}: {}", helper_notes[0].0, helper_notes[0].1)
        } else {
            format!("{}: {} (+{} more)", helper_notes[0].0, helper_notes[0].1, helper_notes.len() - 1)
        };
        out.push(AlertDetail { badge: "!HELPER", reason });
    }

    out
}

/// Active alerts for a Fleet host, including live health alerts and error
/// connection states (`AuthFailed`, `Version`, `Down`, stale live stream).
///
/// Expected-offline hosts (manually `disconnected = true`, or a multi-boot
/// standby sibling while another OS on the same physical `machine` is live or
/// still connecting) never produce `!DOWN` or connection-error alerts.
pub(crate) fn host_alerts_for(
    h: &FHost,
    sibling_live: bool,
    sibling_connecting: bool,
    privacy: u8,
    base_10: bool,
    temp_scale: btheme::TempScale,
) -> Vec<AlertDetail> {
    if h.is_disconnected() || (h.state != HostState::Live && sibling_live) {
        return Vec::new();
    }
    if h.is_live() {
        let mut alerts = health_alerts_of(&h.info, &h.dir, privacy, base_10, temp_scale);
        let now = sys::mono_ns();
        if h.have && h.live_seen {
            let age = now.saturating_sub(h.last_frame_ns) / 1_000_000_000;
            let iv_s = (h.live_interval_ms() / 1000).max(1);
            if age > 2 * iv_s {
                alerts.insert(0, AlertDetail { badge: "!STALE", reason: format!("no live sample for {age}s") });
            }
        }
        return alerts;
    }
    match h.state {
        HostState::AuthFailed => {
            let reason = if privacy > 0 || h.why.is_empty() { "authentication failed (check [api] tokens)".into() } else { format!("auth failed: {}", h.why) };
            vec![AlertDetail { badge: "!AUTH", reason }]
        }
        HostState::Version(v) => {
            let reason = if v < proto::VERSION { format!("protocol v{v} (upgrade bedside on host)") } else { format!("protocol v{v} (upgrade bedside here)") };
            vec![AlertDetail { badge: "!VERS", reason }]
        }
        HostState::Down => {
            if sibling_connecting {
                return Vec::new();
            }
            let (sl, warn) = state_label(h, None);
            if !warn {
                return Vec::new();
            }
            let reason = if privacy > 0 { "host unreachable or connection lost".into() } else { sl.to_string() };
            vec![AlertDetail { badge: "!DOWN", reason }]
        }
        _ => Vec::new(),
    }
}

/// Compact hardware/storage/power/helper health anomaly badge for a live Fleet
/// host: `(card_badge, table_state_badge)`. Returns `None` when healthy or
/// offline.
pub(super) fn health_alert(h: &FHost) -> Option<(&'static str, &'static str)> {
    if !h.is_live() {
        return None;
    }
    health_alert_of(&h.info, &h.dir)
}

pub(super) fn fmt_retry_wait(secs: u64) -> super::super::SBuf<16> {
    if secs >= 60 { sf!(16, "{}m", secs.div_ceil(60)) } else { sf!(16, "{secs}s") }
}

pub(super) fn state_label(h: &FHost, sibling: Option<&str>) -> (super::super::SBuf<64>, bool) {
    let now = sys::mono_ns();
    if h.is_disconnected() {
        return (sf!(64, "disconnected"), false);
    }
    if let Some(sib) = sibling {
        return (sf!(64, "standby · {sib} on"), false);
    }
    match h.state {
        HostState::Live if h.have && h.live_seen => {
            let age = now.saturating_sub(h.last_frame_ns) / 1_000_000_000;
            let iv_s = (h.live_interval_ms() / 1000).max(1);
            if age > 2 * iv_s { (sf!(64, "{age}s ago"), true) } else { (sf!(64, "live"), false) }
        }
        HostState::Live if h.have => (sf!(64, "reconnected · waiting…"), true),
        HostState::Live => (sf!(64, "loading…"), false),
        HostState::Connecting => (sf!(64, "connecting…"), false),
        HostState::AuthFailed if h.why.is_empty() => (sf!(64, "auth failed"), true),
        // the first words of the reason: "token rejected (unknown name, …)"
        HostState::AuthFailed => (sf!(64, "auth failed: {}", h.why.split(['(', ':', ';']).next().unwrap_or("").trim_end()), true),
        HostState::Version(v) if v < proto::VERSION => (sf!(64, "protocol {v}: upgrade bedside there"), true),
        HostState::Version(v) => (sf!(64, "protocol {v}: upgrade bedside here"), true),
        HostState::Idle => (if h.have { sf!(64, "paused") } else { sf!(64, "") }, false),
        HostState::Disconnected => (sf!(64, "disconnected"), false),
        HostState::Down => {
            if h.reconnect_at_ns == 0 {
                if !h.why.is_empty() {
                    return (sf!(64, "refused: {}", h.why), true);
                }
                return (if h.have { sf!(64, "offline") } else { sf!(64, "unreachable") }, true);
            }
            let secs = h.reconnect_at_ns.saturating_sub(now).div_ceil(1_000_000_000).max(1);
            let wait = fmt_retry_wait(secs);
            if !h.why.is_empty() {
                return (sf!(64, "refused, retrying in {wait}: {}", h.why), true);
            }
            if !h.have && h.backoff_ms >= FLEET_OFFLINE_FOLD_MS {
                return (sf!(64, "offline · next check {wait}"), false);
            }
            (if h.have { sf!(64, "lost · retrying in {wait}") } else { sf!(64, "unreachable, retrying in {wait}") }, true)
        }
    }
}

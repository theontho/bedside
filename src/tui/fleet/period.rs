use super::table::*;
use super::*;
use crate::tui::SBuf;

// ------------------------------------------------------------- the period view

/// One host's values over the period.
#[derive(Clone, Default, Debug)]
pub(super) struct PRow {
    pub kwh: Option<f64>,
    pub watts: Option<f64>,
    pub watts_est: bool,
    pub gpu_only: bool,
    pub cost: Option<f64>,
    pub cur: String,
    pub hours: Option<f64>,
}

pub(super) fn prow(h: &FHost, start: i64) -> PRow {
    let mut r = PRow { cur: h.info.get("currency").unwrap_or("$").to_string(), watts_est: h.info.get("power_method") == Some("model"), ..PRow::default() };
    if let Some(e) = h.energy.filter(|e| e.start == start) {
        r.kwh = (e.covered_s > 0.0).then_some(e.wh / 1000.0);
        r.hours = (e.covered_s > 0.0).then_some(e.covered_s / 3600.0);
        r.watts = (e.covered_s > 0.0).then(|| e.wh * 3600.0 / e.covered_s);
        r.gpu_only = e.gpu_only;
        if e.gpu_only {
            r.watts_est = false;
            r.cost = None;
        } else {
            r.watts_est |= e.estimated;
            r.cost = r.kwh.and_then(|k| h.info.num("price_per_kwh").map(|p| k * p));
        }
    }
    r
}

pub(super) fn gpu_kwh_str(k: f64) -> SBuf<24> {
    if k < 10.0 {
        sf!(24, "GPU {k:.2}")
    } else if k < 100.0 {
        sf!(24, "GPU {k:.1}")
    } else {
        sf!(24, "GPU {k:.0}")
    }
}

pub(super) fn kwh_str(k: f64) -> SBuf<24> {
    if k < 1.0 {
        sf!(24, "{k:.3}")
    } else if k < 10.0 {
        sf!(24, "{k:.2}")
    } else if k < 100.0 {
        sf!(24, "{k:.1}")
    } else {
        sf!(24, "{k:.0}")
    }
}

pub(super) fn cur_str(cur: &str, v: f64) -> SBuf<24> {
    if v >= 100.0 { sf!(24, "{cur}{v:.0}") } else { sf!(24, "{cur}{v:.2}") }
}

/// One displayed row in the Fleet period view (`e`): either a configured host
/// or a physical-machine subtotal row immediately following a multi-boot group
/// with `>= 2` visible hosts.
pub(super) enum PeriodItem {
    Host { hi: usize, row: PRow, meta: GroupMeta },
    Rollup { machine: String, group_ord: usize, member_count: usize, row: PRow, mixed_cur: bool, pending: u8 },
}

/// Compute the physical-machine energy/cost rollup across the visible OS
/// profiles of one multi-boot `machine` group.
///
/// - Whole-host energy (`kwh`), cost (`cost`), and covered time (`hours`) are
///   summed across non-`gpu_only` members (never mixing GPU-only board energy
///   into whole-host totals).
/// - Average watts (`watts`) is the time-weighted physical average
///   `total_kwh * 1000.0 / total_hours`, matching a single physical box running
///   mutually exclusive OSes over the period rather than summing each OS's
///   individual average draw.
/// - When every member with data is `gpu_only`, produces a GPU-only rollup
///   with `cost = None`.
/// - Returns `(rollup_row, mixed_currency)`.
pub(super) fn period_rollup(members: &[&PRow]) -> (PRow, bool) {
    let full: Vec<&PRow> = members.iter().copied().filter(|r| !r.gpu_only && r.kwh.is_some()).collect();
    if !full.is_empty() {
        let kwh: f64 = full.iter().filter_map(|r| r.kwh).sum();
        let hours: f64 = full.iter().filter_map(|r| r.hours).sum();
        let watts = (hours > 0.0).then(|| kwh * 1000.0 / hours);
        let watts_est = full.iter().any(|r| r.watts_est);
        let curs: Vec<&str> = full.iter().filter(|r| r.cost.is_some()).map(|r| r.cur.as_str()).collect();
        let one_cur = curs.windows(2).all(|p| p[0] == p[1]);
        let cost = if one_cur { full.iter().filter_map(|r| r.cost).reduce(|a, b| a + b) } else { None };
        let cur = curs.first().copied().unwrap_or("$").to_string();
        return (PRow { kwh: Some(kwh), watts, watts_est, gpu_only: false, cost, cur, hours: (hours > 0.0).then_some(hours) }, !one_cur);
    }
    let gpu: Vec<&PRow> = members.iter().copied().filter(|r| r.gpu_only && r.kwh.is_some()).collect();
    if !gpu.is_empty() {
        let kwh: f64 = gpu.iter().filter_map(|r| r.kwh).sum();
        let hours: f64 = gpu.iter().filter_map(|r| r.hours).sum();
        let watts = (hours > 0.0).then(|| kwh * 1000.0 / hours);
        return (PRow { kwh: Some(kwh), watts, watts_est: false, gpu_only: true, cost: None, cur: "$".into(), hours: (hours > 0.0).then_some(hours) }, false);
    }
    (PRow::default(), false)
}

/// Build the display rows for the Fleet period view (`e`), inserting a
/// physical-machine subtotal row right after each contiguous multi-boot group
/// with `>= 2` visible hosts.
pub(super) fn period_items(f: &Fleet, rows: &[(usize, PRow)]) -> Vec<PeriodItem> {
    use super::super::hostsview::ClusterPos;
    let porder_idx: Vec<usize> = rows.iter().map(|&(i, _)| i).collect();
    let metas = super::group_meta(f, &porder_idx);
    let mut items = Vec::with_capacity(rows.len());
    let mut group_ord = 0usize;
    let mut i = 0;
    while i < rows.len() {
        let run = metas[i].vis_len;
        if run >= 2 {
            group_ord += 1;
            let machine = f.hosts[rows[i].0].machine.clone();
            let mut member_rows: Vec<&PRow> = Vec::with_capacity(run);
            let mut pending = 0u8;
            for p in 0..run {
                let (hi, ref r) = rows[i + p];
                let mut meta = metas[i + p];
                // Keep the tree connector open (`├`) on the last OS row so the
                // subtotal row closes the cluster with `└`.
                meta.vis_pos = if p == 0 { ClusterPos::First } else { ClusterPos::Mid };
                member_rows.push(r);
                pending |= f.hosts[hi].pending | if f.hosts[hi].copy_loading_period().is_some() { PEND_ENERGY } else { 0 };
                items.push(PeriodItem::Host { hi, row: r.clone(), meta });
            }
            let (rollup_row, mixed_cur) = period_rollup(&member_rows);
            items.push(PeriodItem::Rollup { machine, group_ord, member_count: run, row: rollup_row, mixed_cur, pending });
            i += run;
        } else {
            let (hi, ref r) = rows[i];
            items.push(PeriodItem::Host { hi, row: r.clone(), meta: metas[i] });
            i += 1;
        }
    }
    items
}

/// Compute the Fleet grand total row strictly from the actual host `rows`
/// (NEVER over `PeriodItem::Rollup` rows, guaranteeing zero double-counting).
///
/// Whole-host `kWh` and `cost` sum over all non-`gpu_only` host rows.
/// Fleet `avg W` sums standalone hosts' average watts plus each multi-boot
/// physical machine's time-weighted average watts (so two mutually-exclusive
/// OSes on one computer contribute one physical machine's power draw rather
/// than double-counting simultaneous watts).
///
/// Returns `(total_row, full_host_count, one_currency)`.
pub(super) fn fleet_period_total(f: &Fleet, rows: &[(usize, PRow)]) -> (PRow, usize, bool) {
    let full_entries: Vec<(usize, &PRow)> = rows.iter().filter(|(_, r)| !r.gpu_only).map(|(i, r)| (*i, r)).collect();
    let n_host = full_entries.len();
    let kwh = full_entries.iter().filter_map(|(_, r)| r.kwh).reduce(|a, b| a + b);
    let curs: Vec<&str> = full_entries.iter().filter(|(_, r)| r.cost.is_some()).map(|(_, r)| r.cur.as_str()).collect();
    let one_cur = curs.windows(2).all(|p| p[0] == p[1]);
    let cost = if one_cur { full_entries.iter().filter_map(|(_, r)| r.cost).reduce(|a, b| a + b) } else { None };
    let cur = curs.first().copied().unwrap_or("$").to_string();

    // Physical-machine average watts: group non-empty `machine` siblings so a
    // single multi-boot computer contributes its time-weighted average watts
    // (`sum_kwh * 1000 / sum_hours`) instead of summing OS averages.
    let mut watts_sum: Option<f64> = None;
    let mut add_w = |w: f64| {
        watts_sum = Some(watts_sum.unwrap_or(0.0) + w);
    };
    let mut by_machine: std::collections::HashMap<&str, Vec<&PRow>> = std::collections::HashMap::new();
    for &(hi, r) in &full_entries {
        let m = f.hosts[hi].machine.as_str();
        if m.is_empty() {
            if let Some(w) = r.watts {
                add_w(w);
            }
        } else {
            by_machine.entry(m).or_default().push(r);
        }
    }
    for members in by_machine.values() {
        if members.len() >= 2 {
            let (rollup, _) = period_rollup(members);
            if let Some(w) = rollup.watts {
                add_w(w);
            }
        } else if let Some(w) = members[0].watts {
            add_w(w);
        }
    }

    let watts_est = full_entries.iter().any(|(_, r)| r.watts_est);
    (PRow { kwh, watts: watts_sum, watts_est, gpu_only: false, cost, cur, hours: None }, n_host, one_cur)
}

/// Desired width of a multi-boot rollup row's label in the host column.
pub(super) fn rollup_cell_want(machine: &str, group_ord: usize, member_count: usize, privacy: u8) -> usize {
    let label =
        if privacy == 0 && !machine.is_empty() { sf!(64, "Σ {machine} ({member_count} OS)") } else { sf!(64, "Σ machine {group_ord} ({member_count} OS)") };
    4 + ulen(&label)
}

/// Format a physical-machine rollup label that fits in `room`, never leaking
/// raw `machine` names when `privacy >= 1`.
pub(super) fn rollup_label(privacy: u8, machine: &str, group_ord: usize, member_count: usize, room: usize) -> Option<SBuf<64>> {
    if room == 0 {
        return None;
    }
    let candidates: [Option<SBuf<64>>; 4] = if privacy == 0 && !machine.is_empty() {
        [Some(sf!(64, "Σ {machine} ({member_count} OS)")), Some(sf!(64, "Σ {machine}")), Some(sf!(64, "Σ {member_count} OS")), Some(sf!(64, "Σ"))]
    } else {
        [
            Some(sf!(64, "Σ machine {group_ord} ({member_count} OS)")),
            Some(sf!(64, "Σ machine {group_ord}")),
            Some(sf!(64, "Σ {member_count} OS")),
            Some(sf!(64, "Σ")),
        ]
    };
    candidates.into_iter().flatten().find(|c| ulen(c) <= room)
}

/// The period view: a title with the period, a heading, a line per host (with
/// physical-machine rollup rows for multi-boot groups), the fleet's totals and
/// the footer.
pub(super) fn draw_period(f: &mut Fleet, cx: &Ctx, s: &mut Screen, status: &str, mut hits: Option<&mut Hits>) {
    let (w, hh) = (s.w, s.h);
    if w < 8 || hh == 0 {
        return;
    }
    let days = f.period_days();
    let now = sys::now();
    f.refresh_copies(Some(days));
    let rows = porder(f, cx.privacy, days, now);
    let items = period_items(f, &rows);
    let tx = super::super::view_title(s, "fleet", " · energy, cost · ");
    s.text(tx, 0, &period_label(days), cx.hi_st(), w.saturating_sub(tx));
    let footer = hh >= 4;
    let head = hh >= 3;
    let total = hh >= 6 && rows.len() > 1;
    let y0 = 1 + usize::from(head);
    let room = hh.saturating_sub(y0 + usize::from(footer) + usize::from(total));
    let has_group = items.iter().any(|it| matches!(it, PeriodItem::Rollup { .. }) || matches!(it, PeriodItem::Host { meta, .. } if meta.group_len >= 2));
    let host_cap = if has_group { 34 } else { 28 };
    let host_want = items
        .iter()
        .map(|it| match it {
            PeriodItem::Host { hi, meta, .. } => host_cell_want(&f.hosts[*hi], *meta, cx.privacy),
            PeriodItem::Rollup { machine, group_ord, member_count, .. } => rollup_cell_want(machine, *group_ord, *member_count, cx.privacy),
        })
        .max()
        .unwrap_or(4)
        .clamp(4, host_cap)
        + 3;
    let (cols, _) = fit(w, host_want, &PCol::PRIORITY, &PCol::ALL, PCol::width, PCol::Host);
    if head {
        for &(c, x, cw) in &cols {
            let i = PCol::ALL.iter().position(|&k| k == c).unwrap_or(0);
            heading(cx, s, 1, x, cw, c.title(), (f.psort == Some(c)).then_some(f.psort_rev), c == PCol::Host, i, &mut hits);
        }
    }
    f.shown.clear();
    f.p_host_row.clear();
    for (row_idx, it) in items.iter().enumerate() {
        if let PeriodItem::Host { hi, .. } = it {
            f.shown.push(*hi);
            f.p_host_row.push(row_idx);
        }
    }
    let first = f.pscroll.layout(items.len(), room);
    let shown = room.min(items.len() - first);
    if rows.is_empty() && room > 0 {
        let m = if f.filter.is_empty() { sf!(64, "no hosts") } else { sf!(64, "no host matches \"{}\"", f.filter) };
        s.text(0, y0, &m, Style::DIM, w);
    }
    let cell = |s: &mut Screen, c: PCol, x: usize, y: usize, cw: usize, r: &PRow, pend: u8| {
        let wait = |bit: u8| if pend & bit != 0 { sf!(24, "…") } else { sf!(24, "-") };
        let (txt, st): (SBuf<24>, Style) = match c {
            PCol::Host => return,
            PCol::Kwh => match r.kwh {
                Some(k) if r.gpu_only => (gpu_kwh_str(k), cx.gtext()),
                Some(k) if r.watts_est => (sf!(24, "≈{}", kwh_str(k)), cx.warn_st()),
                Some(k) => (kwh_str(k), cx.warn_st()),
                None => (wait(PEND_ENERGY), cx.warn_st()),
            },
            PCol::Watts => match r.watts {
                Some(v) if r.gpu_only => (sf!(24, "GPU {}", super::super::watts_str(v)), cx.gtext()),
                Some(v) => (sf!(24, "{}", watts_est_str(v, r.watts_est)), Style::PLAIN),
                None => (wait(PEND_ENERGY), Style::PLAIN),
            },
            PCol::Hours => (r.hours.map_or_else(|| wait(PEND_ENERGY), |v| if v < 10.0 { sf!(24, "{v:.1}h") } else { sf!(24, "{v:.0}h") }), cx.gtext()),
            PCol::Cost => (
                r.cost.map_or_else(
                    || if r.kwh.is_some() { sf!(24, "-") } else { wait(PEND_ENERGY) },
                    |v| {
                        if r.watts_est { sf!(24, "≈{}", cur_str(&r.cur, v)) } else { cur_str(&r.cur, v) }
                    },
                ),
                Style::PLAIN,
            ),
        };
        let st = if &*txt == "-" || &*txt == "…" { Style::DIM } else { st };
        value_cell(s, x, y, cw, &txt, st);
    };
    for (k, item) in items[first..first + shown].iter().enumerate() {
        let y = y0 + k;
        match item {
            PeriodItem::Host { hi, row: r, meta } => {
                let h = &f.hosts[*hi];
                let sibling_live =
                    h.state != HostState::Live && (f.live_sibling_idx(*hi).is_some() || (h.state == HostState::Down && f.has_connecting_sibling(*hi)));
                for &(c, x, cw) in &cols {
                    if c == PCol::Host {
                        host_cell(cx, s, y, cw, h, sibling_live, f.cursor == Some(h.idx), *meta, k == 0);
                    } else {
                        let start = host_period_start(h.zone.as_ref(), days, now);
                        let pend = h.pending | if h.copy_loading_period() == Some(start) { PEND_ENERGY } else { 0 };
                        cell(s, c, x, y, cw, r, pend);
                    }
                }
                if let Some(ht) = hits.as_deref_mut() {
                    ht.add(0, y, w, 1, Act::Host(h.idx));
                }
            }
            PeriodItem::Rollup { machine, group_ord, member_count, row: r, mixed_cur, pending } => {
                for &(c, x, cw) in &cols {
                    if c == PCol::Host {
                        let (glyph, prefix_w) = if cw >= 12 { ("└ ", 2) } else { ("└", 1) };
                        if cw > 2 {
                            s.text(2, y, glyph, st_(cx.th.net_box), cw.saturating_sub(2));
                        }
                        let lbl_x = 2 + prefix_w;
                        let lbl_room = cw.saturating_sub(lbl_x);
                        if let Some(lbl) = rollup_label(cx.privacy, machine, *group_ord, *member_count, lbl_room) {
                            s.text(lbl_x, y, &lbl, Style { bold: true, ..cx.gtext() }, lbl_room);
                        }
                    } else if c == PCol::Cost && *mixed_cur {
                        s.text(x + cw.saturating_sub(5), y, "mixed", Style::DIM, cw.min(5));
                    } else {
                        cell(s, c, x, y, cw, r, *pending);
                    }
                }
            }
        }
    }
    if total {
        let y = hh - 1 - usize::from(footer);
        let (t, n_host, one_cur) = fleet_period_total(f, &rows);
        for &(c, x, cw) in &cols {
            if c == PCol::Host {
                let l = if n_host < rows.len() { sf!(32, "Σ {n_host}/{} hosts", rows.len()) } else { sf!(32, "Σ {} hosts", rows.len()) };
                let l = if ulen(&l) <= cw { l } else { sf!(32, "Σ {n_host}") };
                s.text(0, y, &l, Style::BOLD, cw);
            } else if c == PCol::Cost && !one_cur {
                s.text(x + cw.saturating_sub(5), y, "mixed", Style::DIM, cw.min(5));
            } else if c != PCol::Hours {
                cell(s, c, x, y, cw, &t, 0);
            }
        }
    }
    if footer {
        let fy = hh - 1;
        let (ab, bb) = more_counts(first, shown, items.len());
        let more = [Hint::act(&ab, Act::Nav(Nav::PageUp)), Hint::act(&bb, Act::Nav(Nav::PageDown))];
        if let Some(fl) = filter_hint(f) {
            let segs = [Hint::new(&fl).styled(cx.hi_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else if !status.is_empty() {
            let segs = [Hint::new(status).styled(cx.warn_st()), more[0], more[1]];
            super::super::input::hint_line(s, fy, w, &segs, 1, hits);
        } else {
            let by = match f.psort {
                Some(c) => sf!(24, "{}{}", c.title(), if f.psort_rev { "▲" } else { "▼" }),
                None => sf!(24, "as listed"),
            };
            let sb = sf!(64, "sort {by} (n w c < >)");
            let hb = if f.filter.is_empty() { sf!(64, "{} hosts", rows.len()) } else { count_hint(f, rows.len()) };
            let segs = [
                Hint::act("e back", Act::Key(b'e')),
                Hint::new(if f.filter.is_empty() { "" } else { &hb }).styled(cx.hi_st()),
                Hint::new("q quits"),
                Hint::act("d period", Act::Key(b'd')),
                Hint::act("/ filter", Act::Key(b'/')),
                Hint::new(&sb),
                Hint::new(if f.filter.is_empty() { &hb } else { "" }),
                more[0],
                more[1],
            ];
            super::super::input::hint_line(s, fy, w, &segs, segs.len() - 2, hits);
        }
    }
}

// ------------------------------------------------------------- keys

impl Fleet {
    /// A key in the fleet's cards, table or period view; false when it is
    /// not one of theirs (the caller goes on with it).
    pub fn on_key(&mut self, k: u8) -> bool {
        if self.filter_edit {
            match k {
                3 => return false,
                8 | 127 => {
                    self.filter.pop();
                }
                b'\r' | b'\n' => self.filter_edit = false,
                0x1b => {
                    self.end_filter();
                }
                _ => {
                    if let Some(c) = self.typed.push(k).filter(|_| self.filter.len() < FILTER_MAX) {
                        self.filter.push(c);
                    }
                }
            }
            self.tscroll = Default::default();
            self.pscroll = Default::default();
            self.scroll = 0;
            return true;
        }
        match k {
            b'/' => {
                self.filter_edit = true;
                true
            }
            b'e' => {
                self.period_on = !self.period_on;
                true
            }
            b'd' if self.period_on => {
                self.pperiod = (self.pperiod + 1) % 3;
                self.pscroll = Default::default();
                true
            }
            b'v' if !self.period_on => {
                self.layout = match self.layout {
                    Layout::Auto if self.table_on => Layout::Cards,
                    Layout::Auto => Layout::Table,
                    _ => Layout::Auto,
                };
                true
            }
            b'o' if !self.period_on => {
                self.show_offline = !self.show_offline;
                self.scroll = 0;
                self.tscroll = Default::default();
                true
            }
            b'<' | b'>' => {
                let back = k == b'<';
                if self.period_on {
                    self.psort = step_col(self.psort, &PCol::ALL, back);
                    self.psort_rev = false;
                } else {
                    self.sort = step_col(self.sort, &Col::ALL, back);
                    self.sort_rev = false;
                }
                true
            }
            _ => {
                let i = if self.period_on { PCol::ALL.iter().position(|c| c.key() == Some(k)) } else { Col::ALL.iter().position(|c| c.key() == Some(k)) };
                match i {
                    Some(i) => self.sort_col(i as u8),
                    None => false,
                }
            }
        }
    }

    /// Stop typing the filter and drop it (Esc).
    pub fn end_filter(&mut self) -> bool {
        let had = self.filter_edit || !self.filter.is_empty();
        self.filter_edit = false;
        self.filter.clear();
        had
    }

    /// The arrow keys: move the cursor to the host that way, scrolling as
    /// needed; the first press puts it on the first host in view. Left and
    /// right work between cards side by side.
    pub fn move_cursor(&mut self, (dx, dy): (isize, isize)) -> bool {
        let n = self.shown.len();
        if n == 0 {
            return false;
        }
        let list = self.period_on || self.table_on;
        let line_mode = !list && self.grid.line_mode;
        let scroll = self.scroll.min(self.grid.max_scroll());
        let (cols, first, rows_on) = if list {
            let sc = if self.period_on { &self.pscroll } else { &self.tscroll };
            (1, sc.shown_first(), sc.room())
        } else {
            let first = if line_mode { scroll / self.grid.card_h.max(1) } else { scroll };
            (self.grid.cols.max(1), first, self.grid.vis)
        };
        if list && dx != 0 {
            return false;
        }
        let row_of = |p: usize| -> usize { if self.period_on { self.p_host_row.get(p).copied().unwrap_or(p) } else { p / cols } };
        let in_view = |p: usize| {
            let r = row_of(p);
            if line_mode {
                let y0 = r * self.grid.card_h;
                let y1 = y0 + self.grid.card_h;
                y1 > scroll && y0 < scroll + self.grid.avail
            } else {
                (first..first + rows_on.max(1)).contains(&r)
            }
        };
        let at = self.cursor.and_then(|c| self.shown.iter().position(|&i| i == c));
        let to = match at.filter(|&p| in_view(p)) {
            None => {
                if self.period_on {
                    (0..n).find(|&p| row_of(p) >= first).unwrap_or(n - 1)
                } else {
                    (first * cols).min(n - 1)
                }
            }
            Some(p) => {
                let d = dx + dy * cols as isize;
                match p.checked_add_signed(d) {
                    Some(q) if q < n => q,
                    // down from above a last row that is not full
                    Some(_) if dy > 0 && p / cols < (n - 1) / cols => n - 1,
                    _ => return false,
                }
            }
        };
        self.cursor = Some(self.shown[to]);
        let row = row_of(to);
        if self.period_on {
            let top = if row < first {
                row
            } else if row >= first + rows_on.max(1) {
                row + 1 - rows_on.max(1)
            } else {
                first
            };
            self.pscroll.first = top;
        } else if self.table_on {
            let top = if row < first {
                row
            } else if row >= first + rows_on.max(1) {
                row + 1 - rows_on.max(1)
            } else {
                first
            };
            self.tscroll.first = top;
        } else if line_mode {
            let y0 = row * self.grid.card_h;
            let y1 = y0 + self.grid.card_h;
            if y0 < self.scroll {
                self.scroll = y0;
            } else if y1 > self.scroll + self.grid.avail {
                self.scroll = y1.saturating_sub(self.grid.avail).min(self.grid.max_scroll());
            }
        } else {
            let top = if row < first {
                row
            } else if row >= first + rows_on.max(1) {
                row + 1 - rows_on.max(1)
            } else {
                first
            };
            self.scroll = top;
        }
        true
    }

    /// Enter: the host to open, the cursor's or the only one shown.
    pub fn picked(&self) -> Option<usize> {
        match self.shown[..] {
            [only] => Some(only),
            _ => self.cursor.filter(|c| self.shown.contains(c)),
        }
    }

    /// Esc: drop the cursor.
    pub fn drop_cursor(&mut self) -> bool {
        self.cursor.take().is_some()
    }

    /// Sort by column `i` of the view shown; the same column again turns
    /// the order around.
    pub fn sort_col(&mut self, i: u8) -> bool {
        let i = i as usize;
        if self.period_on {
            let Some(&c) = PCol::ALL.get(i) else { return false };
            if self.psort == Some(c) {
                self.psort_rev = !self.psort_rev;
            } else {
                self.psort = Some(c);
                self.psort_rev = false;
            }
        } else {
            let Some(&c) = Col::ALL.get(i) else { return false };
            if self.sort == Some(c) {
                self.sort_rev = !self.sort_rev;
            } else {
                self.sort = Some(c);
                self.sort_rev = false;
            }
        }
        true
    }

    /// Scroll the cards (by terminal lines on mobile, card rows on desktop),
    /// the table, or the period view.
    pub fn nav(&mut self, n: Nav) -> bool {
        if self.period_on {
            return self.pscroll.nav(n);
        }
        if self.table_on {
            return self.tscroll.nav(n);
        }
        let g = self.grid;
        if !g.scrolls() {
            return false;
        }
        let step = if g.line_mode {
            match n {
                Nav::Up | Nav::Down => 1,
                Nav::PageUp | Nav::PageDown => g.avail.max(2) - 1,
                Nav::Home | Nav::End => g.max_scroll(),
            }
        } else {
            match n {
                Nav::Up | Nav::Down => 1,
                Nav::PageUp | Nav::PageDown => g.vis.max(2) - 1,
                Nav::Home | Nav::End => g.rows,
            }
        };
        let old = self.scroll;
        self.scroll = match n {
            Nav::Up | Nav::PageUp | Nav::Home => self.scroll.saturating_sub(step),
            Nav::Down | Nav::PageDown | Nav::End => (self.scroll + step).min(g.max_scroll()),
        };
        self.scroll != old
    }

    /// The rows a drag moves by one step: a line on mobile/table/period, or a card row on desktop.
    pub fn drag_row_h(&self) -> usize {
        if self.period_on || self.table_on || self.grid.line_mode { 1 } else { self.grid.row_h(0).max(1) }
    }

    /// The layout picked, for the help.
    pub fn layout_name(&self) -> &'static str {
        self.layout.name()
    }
}

/// The next (or previous) column to sort by, through "as listed" (None).
pub(super) fn step_col<C: Copy + PartialEq>(cur: Option<C>, all: &[C], back: bool) -> Option<C> {
    let n = all.len() + 1;
    let i = cur.and_then(|c| all.iter().position(|&x| x == c)).map_or(0, |i| i + 1);
    let j = if back { (i + n - 1) % n } else { (i + 1) % n };
    (j > 0).then(|| all[j - 1])
}

//! Drawing shared by every view: the frame, its overlays and footer, and
//! the sub-views' list scrolling and titles.

use super::*;

/// A sub-view's list scrolled by arrows, PgUp/PgDn, Home/End, the wheel:
/// the first item shown, and the limit and page size the last frame found
/// (drawing takes `&self`, hence the cells).
#[derive(Default)]
pub(crate) struct ListScroll {
    pub first: usize,
    max: Cell<usize>,
    page: Cell<usize>,
}

impl ListScroll {
    /// The first item to draw for `items` items, `room` of them fitting;
    /// remembered for nav().
    pub fn layout(&self, items: usize, room: usize) -> usize {
        let max = items.saturating_sub(room);
        self.max.set(max);
        self.page.set(room.max(1));
        self.first.min(max)
    }

    /// The first item and the room the last frame had.
    pub fn shown_first(&self) -> usize {
        self.first.min(self.max.get())
    }

    pub fn room(&self) -> usize {
        self.page.get()
    }

    pub fn nav(&mut self, n: Nav) -> bool {
        let (max, page) = (self.max.get(), self.page.get());
        let old = self.first.min(max);
        self.first = match n {
            Nav::Up => old.saturating_sub(1),
            Nav::Down => (old + 1).min(max),
            Nav::PageUp => old.saturating_sub(page),
            Nav::PageDown => (old + page).min(max),
            Nav::Home => 0,
            Nav::End => max,
        };
        self.first != old
    }
}

/// " ▲ 3 ▼ 12 more ": items above and below the shown ones ("" when all fit).
pub(crate) fn more_tag(first: usize, shown: usize, items: usize) -> SBuf<40> {
    let below = items.saturating_sub(first + shown);
    match (first, below) {
        (0, 0) => sf!(40, ""),
        (a, 0) => sf!(40, " ▲ {a} more "),
        (0, b) => sf!(40, " ▼ {b} more "),
        (a, b) => sf!(40, " ▲ {a} ▼ {b} more "),
    }
}

/// A phone-sized screen: the ports and fleet views end 3 rows
/// higher, above the touch dock drawn there.
pub(crate) fn sub_dock(s: &Screen) -> bool {
    s.w < btop::BARE_BELOW && s.w >= 16 && s.h >= 16
}

/// Draw a view on the rows above the touch dock (all rows without one),
/// so the dock covers none of it.
fn above_dock<R>(s: &mut Screen, f: impl FnOnce(&mut Screen) -> R) -> R {
    let h = s.h;
    if sub_dock(s) {
        s.h = h - 3;
    }
    let r = f(s);
    s.h = h;
    r
}

/// A sub-view's title line: "host · ports". Returns the columns used.
pub(crate) fn view_title(s: &mut Screen, host: &str, view: &str) -> usize {
    let w = s.w;
    let hl = s.text(0, 0, host, Style::BOLD, w);
    hl + s.text(hl, 0, view, Style::DIM, w.saturating_sub(hl))
}

/// The shortest window that still gets the dev bar: below it every row
/// goes to the view.
const DEV_BAR_MIN_H: usize = 6;

/// A development build's bar over the top row (`branch - commit · local time (age)`,
/// amber like Sheprd's worktree strip): moves the drawn frame and its
/// click targets down a row, then writes the bar into row 0.
fn dev_bar(s: &mut Screen, text: &str, hits: &mut Hits, graphs: &mut GraphZones) {
    let (w, h) = (s.w, s.h);
    s.back.copy_within(0..(h - 1) * w, w);
    for hit in &mut hits.items {
        hit.y += 1;
    }
    for gz in &mut graphs.items {
        gz.y += 1;
    }
    let st = Style { fg: term::Ink::rgb(0x40, 0x2b, 0x08), bg: term::Ink::rgb(0xf6, 0xc4, 0x53), bold: false, dim: false };
    s.repeat(0, 0, ' ', w, st);
    let x = 1 + s.text(1, 0, "DEV", Style { bold: true, ..st }, w.saturating_sub(1)) + 2;
    s.text(x.min(w), 0, text, st, w.saturating_sub(x));
}

struct AlertBarView {
    badge: &'static str,
    text: String,
    idx: usize,
    total: usize,
}

/// Top warning/error explanation bar (crimson, directly under `dev_bar` on dev
/// builds or on row 0 on release builds): shifts the view and its click/graph
/// zones down by one row, renders the explanation, and registers clickable
/// cycle (`Act::AlertNext`) and close (`Act::AlertDismiss`) hits.
fn alert_bar(s: &mut Screen, ab: &AlertBarView, hits: &mut Hits, graphs: &mut GraphZones) {
    let (w, h) = (s.w, s.h);
    s.back.copy_within(0..(h - 1) * w, w);
    for hit in &mut hits.items {
        hit.y += 1;
    }
    for gz in &mut graphs.items {
        gz.y += 1;
    }
    let st = Style { fg: term::Ink::rgb(0xff, 0xf7, 0xf5), bg: term::Ink::rgb(0xb4, 0x23, 0x18), bold: false, dim: false };
    let bold_st = Style { bold: true, ..st };
    s.repeat(0, 0, ' ', w, st);
    // Right controls: optional `1/N ! ▸` / `1/N ▸` (when multiple alerts) +
    // `Esc ×` (when room) or `×` (tiny) dismiss button.
    let close_txt = if w >= 40 { " Esc × " } else { " × " };
    let close_w = ulen(close_txt);
    let close_x = w.saturating_sub(close_w);
    let mut right_x = close_x;
    if close_w <= w {
        s.text(close_x, 0, close_txt, bold_st, w.saturating_sub(close_x));
        hits.add(close_x, 0, close_w, 1, Act::AlertDismiss);
    }
    let nav_txt = if ab.total > 1 {
        if w >= 64 { sf!(24, " {}/{} ! ▸", ab.idx + 1, ab.total) } else { sf!(24, " {}/{} ▸", ab.idx + 1, ab.total) }
    } else {
        SBuf::new()
    };
    let nav_w = ulen(&nav_txt);
    if nav_w > 0 && right_x >= nav_w + 8 {
        right_x -= nav_w;
        s.text(right_x, 0, &nav_txt, bold_st, nav_w);
        hits.add(right_x, 0, nav_w, 1, Act::AlertNext);
    }
    // Left badge + explanation text (truncated cleanly with ellipsis).
    let bw = s.text(1, 0, ab.badge, bold_st, right_x.saturating_sub(1));
    let tx = (1 + bw + 2).min(right_x);
    let room = right_x.saturating_sub(tx);
    if room > 0 {
        let fitted = sys::fit_ellipsis(&ab.text, room);
        s.text(tx, 0, &fitted, st, room);
    }
    if ab.total > 1 && right_x > 0 {
        hits.add(0, 0, right_x, 1, Act::AlertNext);
    }
}

impl State<'_> {
    /// Active alerts for the current Host view (connection-error states
    /// `!AUTH`/`!VERS`, stale live stream `!STALE`, and hardware/storage/power
    /// health alerts), excluding intentional disconnected or standby states.
    fn host_view_alerts(&self) -> Vec<fleet::AlertDetail> {
        let o = self.look.opts();
        if self.host_i > 0 && (self.hosts.get(self.host_i).is_some_and(|h| h.disconnected) || self.standby_sibling(self.host_i).is_some()) {
            return Vec::new();
        }
        let mut alerts = Vec::new();
        if let Some(ref why) = self.auth_err {
            let reason = if self.privacy > 0 || why.is_empty() { "authentication failed (check [api] tokens)".into() } else { format!("auth failed: {why}") };
            alerts.push(fleet::AlertDetail { badge: "!AUTH", reason });
        } else if let Some(v) = self.version_err {
            let reason = if v < proto::VERSION { format!("protocol v{v} (upgrade bedside on host)") } else { format!("protocol v{v} (upgrade bedside here)") };
            alerts.push(fleet::AlertDetail { badge: "!VERS", reason });
        }
        if self.have_data {
            if self.conn.is_some() && self.local.is_none() && self.cached_at == 0 && self.last_frame_ns > 0 {
                let age = sys::mono_ns().saturating_sub(self.last_frame_ns) / 1_000_000_000;
                let iv_s = u64::from(self.interval_s.max(1));
                if age > 2 * iv_s {
                    alerts.push(fleet::AlertDetail { badge: "!STALE", reason: format!("no live sample for {age}s") });
                }
            }
            alerts.extend(fleet::health_alerts_of(&self.info, &self.dir, self.privacy, o.base_10_sizes, o.temp_scale));
        }
        alerts
    }

    /// Collect all active `(host_idx, host_label, AlertDetail)` entries for the
    /// active view (Fleet across visible hosts, or current host in Host view).
    pub(super) fn collect_alerts(&self) -> Vec<(usize, String, fleet::AlertDetail)> {
        let o = self.look.opts();
        if self.view == View::Fleet {
            if let Some(f) = self.fleet.as_ref() {
                return f.all_alerts(self.privacy, o.base_10_sizes, o.temp_scale);
            }
            return Vec::new();
        }
        let lbl = self.host_name().into_owned();
        self.host_view_alerts().into_iter().map(|a| (self.host_i, lbl.clone(), a)).collect()
    }

    fn alert_fingerprint(&self, items: &[(usize, String, fleet::AlertDetail)]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut canon: Vec<(usize, &'static str)> = items.iter().map(|(hi, _, a)| (*hi, a.badge)).collect();
        canon.sort_unstable();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.view == View::Fleet).hash(&mut h);
        canon.hash(&mut h);
        h.finish()
    }

    /// Reset a prior dismissal once its alert set clears or changes so an alert
    /// that resolves and later recurs will show automatically again.
    fn reconcile_alert_bar(&mut self, items: &[(usize, String, fleet::AlertDetail)]) {
        if let AlertBar::Dismissed(fp) = self.alert_bar
            && (items.is_empty() || self.alert_fingerprint(items) != fp)
        {
            self.alert_bar = AlertBar::Auto;
        }
    }

    fn active_alert_bar_for(&self, items: &[(usize, String, fleet::AlertDetail)]) -> Option<AlertBarView> {
        let o = self.look.opts();
        let (hi, lbl, alert, idx, total) = match self.alert_bar {
            AlertBar::Dismissed(fp) => {
                if items.is_empty() || self.alert_fingerprint(items) == fp {
                    return None;
                }
                let (hi, lbl, a) = items[0].clone();
                (hi, lbl, a, 0, items.len())
            }
            AlertBar::Auto => {
                let (hi, lbl, a) = items.first()?.clone();
                (hi, lbl, a, 0, items.len())
            }
            AlertBar::Pinned { host_idx, alert_idx } => {
                let matching: Vec<usize> = items.iter().enumerate().filter_map(|(i, (h, _, _))| (*h == host_idx).then_some(i)).collect();
                if !matching.is_empty() {
                    let pos = matching[alert_idx % matching.len()];
                    let (hi, lbl, a) = items[pos].clone();
                    (hi, lbl, a, pos, items.len())
                } else {
                    let pinned = (self.view == View::Fleet)
                        .then_some(self.fleet.as_ref())
                        .flatten()
                        .map(|f| f.host_alerts(host_idx, self.privacy, o.base_10_sizes, o.temp_scale))
                        .filter(|ha| !ha.is_empty());
                    if let Some(ha) = pinned {
                        let pos = alert_idx % ha.len();
                        let lbl = self.hosts.get(host_idx).map(|h| masked(self.privacy, 1, "host ", host_idx + 1, &h.name).into_owned()).unwrap_or_default();
                        (host_idx, lbl, ha[pos].clone(), pos, ha.len())
                    } else if let Some((hi, lbl, a)) = items.first().cloned() {
                        (hi, lbl, a, 0, items.len())
                    } else {
                        return None;
                    }
                }
            }
        };
        let _ = hi;
        let text = if self.view == View::Fleet && !lbl.is_empty() { format!("{lbl}: {}", alert.reason) } else { alert.reason };
        Some(AlertBarView { badge: alert.badge, text, idx, total })
    }

    /// Select a specific host's warning/error badge into the top alert bar.
    /// Repeated clicks on the same host cycle through its alerts (if >1).
    pub(super) fn select_alert(&mut self, host_idx: usize) -> bool {
        let o = self.look.opts();
        let host_alerts = if self.view == View::Fleet {
            self.fleet.as_ref().map_or_else(Vec::new, |f| f.host_alerts(host_idx, self.privacy, o.base_10_sizes, o.temp_scale))
        } else if host_idx == self.host_i {
            self.host_view_alerts()
        } else {
            Vec::new()
        };
        if host_alerts.is_empty() {
            return false;
        }
        let next_idx = match self.alert_bar {
            AlertBar::Pinned { host_idx: cur, alert_idx } if cur == host_idx => (alert_idx + 1) % host_alerts.len(),
            _ => 0,
        };
        self.alert_bar = AlertBar::Pinned { host_idx, alert_idx: next_idx };
        true
    }

    /// Cycle through active alerts in the top alert bar (`!` key or clicking
    /// the bar counter). If dismissed, re-opens; if only 1 alert is already
    /// visible, toggles it dismissed.
    pub(super) fn cycle_alert(&mut self) -> bool {
        let items = self.collect_alerts();
        self.reconcile_alert_bar(&items);
        if items.is_empty() {
            return false;
        }
        let fp = self.alert_fingerprint(&items);
        let showing = self.active_alert_bar_for(&items);
        match showing {
            None => {
                // Re-open (prefer cursor host in Fleet if it has an alert).
                let start = if self.view == View::Fleet
                    && let Some(cur) = self.fleet.as_ref().and_then(|f| f.picked())
                    && let Some(pos) = items.iter().position(|(h, _, _)| *h == cur)
                {
                    pos
                } else {
                    0
                };
                let host_idx = items[start].0;
                let alert_idx = items[..start].iter().filter(|(h, _, _)| *h == host_idx).count();
                self.alert_bar = AlertBar::Pinned { host_idx, alert_idx };
                true
            }
            Some(ab) if ab.total <= 1 => {
                self.alert_bar = AlertBar::Dismissed(fp);
                true
            }
            Some(ab) => {
                let next = (ab.idx + 1) % items.len();
                let host_idx = items[next].0;
                let alert_idx = items[..next].iter().filter(|(h, _, _)| *h == host_idx).count();
                self.alert_bar = AlertBar::Pinned { host_idx, alert_idx };
                true
            }
        }
    }

    /// Dismiss the top alert bar for the current alert set (`×` or `Esc`).
    pub(super) fn dismiss_alert(&mut self) -> bool {
        let items = self.collect_alerts();
        self.reconcile_alert_bar(&items);
        if self.active_alert_bar_for(&items).is_none() {
            return false;
        }
        let fp = self.alert_fingerprint(&items);
        self.alert_bar = AlertBar::Dismissed(fp);
        true
    }

    pub(super) fn draw(&mut self, s: &mut Screen) {
        // a development build gives its top row to the dev bar, and active
        // warnings/errors show a 1-line explanation bar directly beneath it
        // (both move the view, hits and graph zones down cleanly)
        let max_w = s.w.saturating_sub(6);
        let dev = if self.build.dev && s.h >= DEV_BAR_MIN_H && s.w >= 8 {
            if self.privacy > 0 { Some(sys::fit_ellipsis("development build", max_w)) } else { self.build.bar_for(max_w) }
        } else {
            None
        };
        let avail_after_dev = s.h.saturating_sub(usize::from(dev.is_some()));
        let items = self.collect_alerts();
        self.reconcile_alert_bar(&items);
        let alert = if avail_after_dev >= DEV_BAR_MIN_H && s.w >= 16 { self.active_alert_bar_for(&items) } else { None };
        let top_rows = usize::from(dev.is_some()) + usize::from(alert.is_some());
        s.h -= top_rows;
        self.draw_frame(s);
        if let Some(ref ab) = alert {
            s.h += 1;
            alert_bar(s, ab, &mut self.hits, &mut self.graphs);
        }
        if let Some(ref text) = dev {
            s.h += 1;
            dev_bar(s, text, &mut self.hits, &mut self.graphs);
        }
    }

    fn draw_frame(&mut self, s: &mut Screen) {
        // the palette and options this frame is drawn with: copied once, so
        // drawing borrows them while it changes the rest of the state
        let (th, o) = (*self.look.theme(), *self.look.opts());
        let anon = self.anon.clone();
        let cx = &btop::Ctx::new(&th, &o, self.privacy, &anon);
        // `?` over whichever view is shown (not over the touch menu, nor a
        // window too small for any view)
        let full = self.draw_view(cx, s);
        // the storage, hosts and proc overlays capture keys, so show even over "too small"
        if (full && self.overlay == Overlay::Help) || matches!(self.overlay, Overlay::Storage | Overlay::Hosts | Overlay::Proc) {
            self.draw_overlays(cx, s);
        }
        if let Some(text) = self.goto.as_deref() {
            // over the footer (or the touch dock's last row) of any layout
            let y = s.h - 1;
            s.repeat(0, y, ' ', s.w, Style::PLAIN);
            let typed = sf!(48, "go to: {text}▏");
            // what was wrong with the last try, else what it takes
            let help = if self.status_kind == StatusKind::ZoomNotice { cx.scrub(&self.status) } else { "2026-12-01 · 2026-12-01 14:30 · 14:30 · 3h".into() };
            let segs = [Hint::new(&typed).styled(cx.hi_st()), Hint::new("Enter shows it"), Hint::new("Esc cancels"), Hint::new(&help)];
            input::hint_line(s, y, s.w, &segs, 0, None);
        }
        // after every overlay, dock and menu: no cell keeps the terminal's
        // own colours while the theme paints the rest
        btop::paint_theme(cx, s);
    }

    /// Draw the view; false when the window is too small for it or the
    /// touch menu is shown (nothing to put the help over).
    fn draw_view(&mut self, cx: &btop::Ctx, s: &mut Screen) -> bool {
        s.clear();
        self.scr_w = s.w;
        self.scr_h = s.h;
        self.hits.clear();
        self.graphs.clear();
        // only the btop host view has a page taller than the window
        self.vmax = 0;
        self.vpage = 0;
        self.procs_on_screen = false;
        // the boxes drawn below ask again: none shown (ports, fleet,
        // `o`, too small) means no process or sensor requests
        self.pv.want_procs = false;
        self.pv.want_sensors = false;
        // the host view's ticker lines still fit 8 columns (btop::kind_of
        // gives it under BOX_MIN_W columns or TICKER_MAX_ROWS rows)
        let (min_w, min_h) = match self.view {
            View::Ports => (20, 5),
            View::Fleet => (16, 2),
            View::Host => (8, 2),
        };
        if s.w < min_w || s.h < min_h {
            s.text(0, 0, "bedside: too small", Style::DIM, s.w);
            return false;
        }
        if self.overlay == Overlay::Menu {
            btop::draw_touch_menu(self, cx, s);
            return false;
        }
        if self.view == View::Fleet
            && let Some(f) = self.fleet.as_mut()
        {
            let status = cx.scrub(&self.status);
            let hover = self.hover;
            let hits = &mut self.hits;
            let graphs = &mut self.graphs;
            above_dock(s, |s| fleet::draw(f, cx, s, &status, Some(hits), hover, Some(graphs)));
            if sub_dock(s) {
                btop::draw_subview_dock(cx, s, "f", "HOST", b'f', &mut self.hits);
            }
            return true;
        }
        if self.view == View::Ports {
            if let Some(lm) = self.loading_msg().filter(|_| self.connecting) {
                s.text(0, 0, &self.host_name(), Style::BOLD, s.w);
                s.text(0, 2, &lm, Style::DIM, s.w);
                return true;
            }
            let host = self.host_name().into_owned();
            let conn = self.conn.is_some() || self.local.is_some();
            above_dock(s, |s| self.ports.draw(cx, s, &host, conn));
            if sub_dock(s) {
                btop::draw_subview_dock(cx, s, "b", "BACK", b'b', &mut self.hits);
            } else if s.w >= 6 && s.back[(s.h - 1) * s.w..][..6].iter().map(|c| c.ch).eq("b back".chars()) {
                self.hits.add(0, s.h - 1, 6, 1, Act::Key(b'b'));
            }
            return true;
        }
        btop::draw(self, cx, s);
        true
    }

    /// The `?` overlay, the storage or the process page, over whichever view is shown.
    fn draw_overlays(&mut self, cx: &btop::Ctx, s: &mut Screen) {
        self.graphs.clear();
        let mut hits = std::mem::take(&mut self.hits);
        if self.overlay == Overlay::Storage {
            // the info may say so only after the page opened: then nothing
            // stays editable
            if let Some(h) = self.live_only_storage() {
                self.storage.memory = Some(h);
                self.storage.choice = None;
                self.storage.input = None;
            }
            let figs = storageview::from_info(|k| self.info.get(k).map(str::to_string));
            storageview::draw(&self.storage, cx, s, &mut hits, &self.host_name(), figs, sys::now());
        } else if self.overlay == Overlay::Hosts {
            let rows = self.hosts_rows(cx.privacy);
            self.sync_hosts_view(&rows);
            hostsview::draw(&mut self.hosts_view, &rows, cx, s, &mut hits);
        } else if self.overlay == Overlay::Help {
            self.help_rows = btop::draw_help_overlay(self, cx, s, &mut hits);
        } else if let Some(p) = self.proc_page.as_ref().filter(|_| cx.privacy == 0) {
            p.draw(cx, s, &mut hits);
        }
        self.hits = hits;
    }

    pub(super) fn footer(&mut self, cx: &btop::Ctx, s: &mut Screen, y: usize, w: usize) {
        if y >= s.h {
            return;
        }
        let active_focus = self.active_focus_panel(self.has_power());
        // Keep the live solo-sensors filter prompt visible even on narrow phone
        // screens where the 3-row touch dock normally replaces the footer.
        if active_focus == Some(btop::BOX_SENSORS) && self.pv.sensor_filter_edit {
            let fl = sf!(96, "/{}▏ Enter keeps · Esc clears", self.pv.sensor_filter);
            let segs = [Hint::new(&fl).styled(cx.hi_st())];
            input::hint_line(s, y, w, &segs, 0, Some(&mut self.hits));
            return;
        }
        // Narrow mobile screens with a 3-row dock reserved get giant thumb buttons
        if w < btop::BARE_BELOW && s.h.saturating_sub(y) >= 3 {
            let mut hits = std::mem::take(&mut self.hits);
            btop::draw_touch_dock(self, cx, s, y, w, &mut hits);
            self.hits = hits;
            return;
        }
        // a page taller than the window: rows above and below, kept in view
        let up = if self.vscroll > 0 { sf!(24, "▲ {} rows", self.vscroll) } else { SBuf::new() };
        let down = match (self.vmax - self.vscroll.min(self.vmax), self.vbelow) {
            (0, _) => SBuf::new(),
            (n, 0) => sf!(24, "▼ {n} rows"),
            (n, 1) => sf!(24, "▼ {n} rows, 1 panel"),
            (n, p) => sf!(24, "▼ {n} rows, {p} panels"),
        };
        if !self.status.is_empty() {
            let status = cx.scrub(&self.status);
            let segs = [Hint::new(&status).styled(Style::fg(Color::Yellow)), Hint::act(&up, Act::Nav(Nav::PageUp)), Hint::act(&down, Act::Nav(Nav::PageDown))];
            input::hint_line(s, y, w, &segs, 1, Some(&mut self.hits));
            return;
        }
        // Full-screen solo panel footer (`M`, `[`/`]`, or clicking a box title)
        if let Some(focus) = active_focus {
            let pname = btop::BOX_NAMES[focus];
            let badge = sf!(24, "solo: {pname}");
            let extra1 = match focus {
                btop::BOX_SENSORS => Hint::act("/ filter", Act::Key(b'/')),
                btop::BOX_NET => Hint::act(if self.net_sync { "s unsync" } else { "s sync" }, Act::Key(b's')),
                btop::BOX_DISKS => Hint::act("I io", Act::Key(b'I')),
                btop::BOX_PROCS => Hint::act("/ filter", Act::Key(b'/')),
                _ => Hint::act("+", Act::Key(b'+')),
            };
            let extra2 = match focus {
                btop::BOX_SENSORS => Hint::act("g group", Act::Key(b'g')),
                btop::BOX_NET => Hint::act("i iface", Act::Key(b'i')),
                btop::BOX_PROCS => Hint::act("t tree", Act::Key(b't')),
                btop::BOX_DISKS => Hint::new(""),
                _ => Hint::act("- zoom", Act::Key(b'-')),
            };
            let extra3 = match focus {
                btop::BOX_SENSORS => Hint::act(if self.pv.sensor_detailed { "d simple" } else { "d all" }, Act::Key(b'd')),
                btop::BOX_PROCS => Hint::act("G group", Act::Key(b'G')),
                _ => Hint::new(""),
            };
            let extra4 = match focus {
                btop::BOX_SENSORS => Hint::act("s sort", Act::Key(b's')),
                _ => Hint::new(""),
            };
            let segs = [
                Hint::act("Esc back", Act::UnfocusPanel).styled(cx.hi_st()),
                Hint::new(&badge),
                Hint::act("[", Act::Key(b'[')),
                Hint::new("/").joined(),
                Hint::act("]", Act::Key(b']')).joined(),
                Hint::new(" panel").joined(),
                Hint::new("1-8 switch"),
                extra1,
                extra2,
                extra3,
                extra4,
                Hint::act("? help", Act::Key(b'?')),
            ];
            input::hint_line(s, y, w, &segs, 0, Some(&mut self.hits));
            return;
        }
        if w < 72 {
            // Compact touch/phone footer: every key view and control fits in
            // ~45 columns with generous tap targets so no keyboard is needed.
            let up_m = if self.vscroll > 0 { sf!(16, "▲{}", self.vscroll) } else { SBuf::new() };
            let dn_m = if self.vscroll < self.vmax { sf!(16, "▼{}", self.vmax - self.vscroll) } else { SBuf::new() };
            let segs = [
                Hint::act(if self.hosts.len() > 1 { "flt" } else { "" }, Act::Key(b'f')),
                Hint::act(if self.hosts.len() > 1 { " host" } else { "" }, Act::Key(b'\t')).joined(),
                Hint::act(if self.hosts.len() > 1 { " port" } else { "port" }, Act::Key(b'b')).joined(),
                Hint::act(" +", Act::Key(b'+')).joined(),
                Hint::act(" -", Act::Key(b'-')).joined(),
                Hint::act(" ←", Act::Key(b'h')).joined(),
                Hint::act(" →", Act::Key(b'l')).joined(),
                Hint::act(if self.mode != Mode::Live { " live" } else { "" }, Act::Key(b'L')).joined(),
                Hint::act(" ?", Act::Key(b'?')).joined(),
                Hint::act(&up_m, Act::Nav(Nav::PageUp)),
                Hint::act(&dn_m, Act::Nav(Nav::PageDown)),
            ];
            input::hint_line(s, y, w, &segs, segs.len() - 2, Some(&mut self.hits));
            return;
        }
        let m = self.mode.name();
        let mode = if self.offset > 0 { sf!(32, "{m} {}", fmt_offset(self.offset)) } else { sf!(32, "{m}") };
        let ivl = if cx.o.update_ms > 0 { btheme::rate_label(cx.o.update_ms, self.interval_s) } else { sf!(32, "{}s", self.interval_s) };
        let sync = if self.net_sync { "s unsync" } else { "s sync" };
        let panels_hint = if btop::kind_of(self.scr_w, self.scr_h) != btop::Kind::Ticker { "1-8 panels" } else { "" };
        let pv = match cx.privacy {
            0 => "p privacy",
            1 => "p privacy:names",
            _ => "p privacy:all",
        };
        let segs = [
            Hint::new("q quits"),
            Hint::new(&mode),
            Hint::act("+", Act::Key(b'+')),
            Hint::new("/").joined(),
            Hint::act("-", Act::Key(b'-')).joined(),
            Hint::new(" zoom").joined(),
            Hint::act("←", Act::Key(b'h')),
            Hint::act("→", Act::Key(b'l')).joined(),
            Hint::new(" scroll").joined(),
            Hint::act(if self.mode != Mode::Live { "@ go to" } else { "" }, Act::Key(b'@')),
            Hint::act(sync, Act::Key(b's')),
            Hint::new(panels_hint),
            Hint::act("M solo", Act::Key(b'M')),
            Hint::act(if self.hosts.len() > 1 { "tab host" } else { "" }, Act::Key(b'\t')),
            Hint::act(if self.hosts.len() > 1 { "f fleet" } else { "" }, Act::Key(b'f')),
            Hint::act("b ports", Act::Key(b'b')),
            Hint::act(pv, Act::Key(b'p')),
            Hint::act("? help", Act::Key(b'?')),
            Hint::new(&ivl),
            Hint::act(&up, Act::Nav(Nav::PageUp)),
            Hint::act(&down, Act::Nav(Nav::PageDown)),
        ];
        input::hint_line(s, y, w, &segs, segs.len() - 2, Some(&mut self.hits));
    }
}

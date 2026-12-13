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

    /// Items the last frame had room for.
    pub fn page(&self) -> usize {
        self.page.get().max(1)
    }

    /// Scroll so that item `i` is in view; true when it moved.
    pub fn follow(&mut self, i: usize) -> bool {
        let old = self.first.min(self.max.get());
        let page = self.page();
        self.first = if i < old {
            i
        } else if i >= old + page {
            i + 1 - page
        } else {
            old
        };
        self.first != old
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

/// A phone-sized screen: the jobs, agents and fleet views end 3 rows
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

/// The way back from a sub-view: the touch dock on a phone, else the
/// footer's "j back".
fn subview_back(cx: &btop::Ctx, s: &mut Screen, back: u8, hits: &mut Hits) {
    if sub_dock(s) {
        let lbl = [back];
        btop::draw_subview_dock(cx, s, std::str::from_utf8(&lbl).unwrap_or("?"), "BACK", back, hits);
    } else if s.w >= 6 && s.back[(s.h - 1) * s.w..][..6].iter().map(|c| c.ch).eq(std::iter::once(back as char).chain(" back".chars())) {
        hits.add(0, s.h - 1, 6, 1, Act::Key(back));
    }
}

/// A sub-view's title line: "host · jobs", and " · cached 12s ago" while
/// it shows a cached answer (`cached_at` != 0). Returns the columns used.
pub(crate) fn view_title(s: &mut Screen, host: &str, view: &str, cached_at: i64) -> usize {
    let w = s.w;
    let hl = s.text(0, 0, host, Style::BOLD, w);
    let mut x = hl + s.text(hl, 0, view, Style::DIM, w.saturating_sub(hl));
    if cached_at != 0 {
        let a = (sys::now() - cached_at).max(0);
        x += s.text(x, 0, &sf!(48, " · cached {a}s ago"), Style::DIM, w.saturating_sub(x));
    }
    x
}

/// A rule across the screen on row y with a bold title: "── running 2 ───".
/// The shortest window that still gets the dev bar: below it every row
/// goes to the view.
const DEV_BAR_MIN_H: usize = 6;

/// A development build's bar over the top row (`branch - commit - time`,
/// amber like Sheprd's worktree strip): moves the drawn frame and its
/// click targets down a row, then writes the bar into row 0.
fn dev_bar(s: &mut Screen, text: &str, hits: &mut Hits) {
    let (w, h) = (s.w, s.h);
    s.back.copy_within(0..(h - 1) * w, w);
    for hit in &mut hits.items {
        hit.y += 1;
    }
    let st = Style { fg: term::Ink::rgb(0x40, 0x2b, 0x08), bg: term::Ink::rgb(0xf6, 0xc4, 0x53), bold: false, dim: false };
    s.repeat(0, 0, ' ', w, st);
    let x = 1 + s.text(1, 0, "DEV", Style { bold: true, ..st }, w.saturating_sub(1)) + 2;
    s.text(x.min(w), 0, text, st, w.saturating_sub(x));
}

pub(crate) fn section_rule(s: &mut Screen, y: usize, title: &str) {
    let w = s.w;
    s.repeat(0, y, '─', w, Style::DIM);
    s.text(2.min(w), y, title, Style::BOLD, w.saturating_sub(2));
}

impl State<'_> {
    pub(super) fn draw(&mut self, s: &mut Screen) {
        // a development build gives its top row to the dev bar: the view is
        // drawn a row shorter, then moved down under it
        // (its branch can name the work: not at privacy 1 and above)
        let bar = self.build.bar().filter(|_| s.h >= DEV_BAR_MIN_H && s.w >= 8).map(|b| if self.privacy > 0 { "development build" } else { b });
        if bar.is_some() {
            s.h -= 1;
        }
        self.draw_frame(s);
        if let Some(text) = bar {
            s.h += 1;
            dev_bar(s, text, &mut self.hits);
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
        // the storage page captures keys, so it shows even over "too small"
        if (full && (self.show_help || self.show_alerts)) || (self.show_storage && (full || !self.show_menu)) {
            self.draw_overlays(cx, s);
        }
        if let Some((agents, buf)) = &self.days_prompt
            && s.h > 1
        {
            let y = s.h - 1;
            for x in 0..s.w {
                s.put(x, y, ' ', Style::PLAIN);
            }
            let fleet_period = self.show_fleet && !self.show_agents && !self.show_jobs && self.fleet.as_ref().is_some_and(|f| f.period_on);
            let what = if fleet_period {
                "the fleet's totals"
            } else if *agents {
                "agent totals"
            } else {
                "jobs"
            };
            let line = format!("{what} over the last {buf}\u{2588} days · Enter sets · Esc cancels (1-{})", btheme::MAX_DAYS);
            s.text(0, y, &line, Style::BOLD, s.w);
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
        // only the btop host view has a page taller than the window
        self.vmax = 0;
        self.vpage = 0;
        self.procs_on_screen = false;
        // the boxes drawn below ask again: none shown (jobs, fleet,
        // `o`, too small) means no process or sensor requests
        self.pv.want_procs = false;
        self.pv.want_sensors = false;
        // the host view's ticker lines still fit 8 columns (btop::kind_of
        // gives it under BOX_MIN_W columns or TICKER_MAX_ROWS rows)
        let tiny = if self.sub_view() {
            s.w < 20 || s.h < 5
        } else if self.show_fleet {
            s.w < 16 || s.h < 2
        } else {
            s.w < 8 || s.h < 2
        };
        if tiny {
            s.text(0, 0, "bedside: too small", Style::DIM, s.w);
            return false;
        }
        if self.show_menu {
            btop::draw_touch_menu(self, cx, s);
            return false;
        }
        if self.show_fleet
            && (self.show_agents || self.show_jobs)
            && let Some(f) = self.fleet.as_mut()
        {
            // every host's agents or jobs
            let dock = sub_dock(s);
            f.agents.has_dock = dock;
            f.jobs.has_dock = dock;
            above_dock(s, |s| fleet::draw_sub(f, cx, s));
            subview_back(cx, s, if self.show_agents { b'a' } else { b'j' }, &mut self.hits);
            return true;
        }
        if self.show_fleet
            && let Some(f) = self.fleet.as_mut()
        {
            let status = cx.scrub(&self.status);
            above_dock(s, |s| fleet::draw(f, cx, s, &status, Some(&mut self.hits)));
            if sub_dock(s) {
                btop::draw_subview_dock(cx, s, "f", "HOST", b'f', &mut self.hits);
            }
            return true;
        }
        if self.show_ports {
            if let Some(lm) = self.loading_msg().filter(|_| self.connecting) {
                s.text(0, 0, &self.host_name(), Style::BOLD, s.w);
                s.text(0, 2, &lm, Style::DIM, s.w);
                return true;
            }
            let (host, conn) = (self.host_name(), self.conn.is_some() || self.local.is_some());
            above_dock(s, |s| self.ports.draw(cx, s, &host, conn));
            subview_back(cx, s, b'b', &mut self.hits);
            return true;
        }
        if self.show_agents || self.show_jobs {
            if let Some(lm) = self.loading_msg().filter(|_| self.connecting) {
                s.text(0, 0, &self.host_name(), Style::BOLD, s.w);
                s.text(0, 2, &lm, Style::DIM, s.w);
                return true;
            }
            let back = if self.show_agents {
                // the daemon answers `g` when its info has `agents=`
                let supported = self.info.get("host").map(|_| self.info.get("agents").is_some());
                let zm = agentsview::Zoom {
                    mode: self.mode,
                    offset: self.offset,
                    tracks: if self.zoomed() && self.z.n > 0 { Some((&self.tracks, self.z.n)) } else { None },
                };
                self.agents.has_dock = sub_dock(s);
                let (host, conn) = (self.host_name(), self.conn.is_some());
                above_dock(s, |s| self.agents.draw(cx, s, &host, conn, supported, &zm));
                b'a'
            } else {
                // the daemon advertises job tracking with jobs=1, jobs=0 when
                // it is off in its config; only judge once the host's info
                // has arrived
                let tracked = self.info.get("host").map(|_| self.info.get("jobs") == Some("1"));
                let macos = self.info.get("os") == Some("macos");
                let cur = self.info.get("currency").unwrap_or("$");
                self.jobs.groups_supported = self.info.get("jobs") == Some("1");
                self.jobs.has_dock = sub_dock(s);
                let (host, conn, price) = (self.host_name(), self.conn.is_some(), self.info.num("price_per_kwh"));
                above_dock(s, |s| self.jobs.draw(cx, s, &host, conn, tracked, price, cur, macos));
                b'j'
            };
            subview_back(cx, s, back, &mut self.hits);
            return true;
        }
        btop::draw(self, cx, s);
        true
    }

    /// The `?` overlay or the storage page, over whichever view is shown.
    fn draw_overlays(&mut self, cx: &btop::Ctx, s: &mut Screen) {
        let mut hits = std::mem::take(&mut self.hits);
        if self.show_storage {
            // the info may say so only after the page opened: then nothing
            // stays editable
            if let Some(h) = self.live_only_storage() {
                self.storage.memory = Some(h);
                self.storage.base = None;
                self.storage.choice = None;
                self.storage.input = None;
            }
            let figs = storageview::from_info(|k| self.info.get(k).map(str::to_string));
            storageview::draw(&self.storage, cx, s, &mut hits, &self.host_name(), figs, sys::now());
        } else if self.show_alerts {
            alertsview::draw(&self.alerts, cx, s, &mut hits, &self.host_name(), alertsview::served(&self.info));
        } else if self.show_help {
            btop::draw_help_overlay(self, cx, s, &mut hits);
        }
        self.hits = hits;
    }

    pub(super) fn footer(&mut self, cx: &btop::Ctx, s: &mut Screen, y: usize, w: usize) {
        if y >= s.h {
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
        if w < 72 {
            // Compact touch/phone footer: every key view and control fits in
            // ~45 columns with generous tap targets so no keyboard is needed.
            let up_m = if self.vscroll > 0 { sf!(16, "▲{}", self.vscroll) } else { SBuf::new() };
            let dn_m = if self.vscroll < self.vmax { sf!(16, "▼{}", self.vmax - self.vscroll) } else { SBuf::new() };
            let segs = [
                Hint::act(if self.hosts.len() > 1 { "flt" } else { "" }, Act::Key(b'f')),
                Hint::act(if self.hosts.len() > 1 { " host" } else { "" }, Act::Key(b'\t')).joined(),
                Hint::act(if self.hosts.len() > 1 { " job" } else { "job" }, Act::Key(b'j')).joined(),
                Hint::act(" ag", Act::Key(b'a')).joined(),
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
        let mode = if self.offset > 0 { sf!(32, "{m} -{}h", self.offset.div_euclid(3600)) } else { sf!(32, "{m}") };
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
            Hint::act(sync, Act::Key(b's')),
            Hint::new(panels_hint),
            Hint::act(if self.hosts.len() > 1 { "tab host" } else { "" }, Act::Key(b'\t')),
            Hint::act(if self.hosts.len() > 1 { "f fleet" } else { "" }, Act::Key(b'f')),
            Hint::act("j jobs", Act::Key(b'j')),
            Hint::act("a agents", Act::Key(b'a')),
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

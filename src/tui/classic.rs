//! The classic view (`P`, its panels) and drawing shared by every view.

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

/// The way back from a sub-view: the touch dock on a phone, else the
/// footer's "j back".
fn subview_back(s: &mut Screen, back: u8, hits: &mut Hits) {
    if s.w < btop::BARE_BELOW && s.h >= 16 {
        let lbl = [back];
        btop::draw_subview_dock(s, std::str::from_utf8(&lbl).unwrap_or("?"), "BACK", back, hits);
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
pub(crate) fn section_rule(s: &mut Screen, y: usize, title: &str) {
    let w = s.w;
    s.repeat(0, y, '─', w, Style::DIM);
    s.text(2.min(w), y, title, Style::BOLD, w.saturating_sub(2));
}

pub(super) fn graph_width(cols: usize) -> usize {
    if cols < 84 { cols.min(72) } else { (cols - 3) / 2 }
}

/// A panel being laid out: a column of the screen starting at row `y`.
/// In a dry run nothing is drawn; only `lines` is counted.
pub(super) struct P<'s> {
    pub(super) scr: &'s mut Screen,
    pub(super) x: usize,
    pub(super) w: usize,
    pub(super) y: usize,
    pub(super) dry: bool,
    pub(super) lines: usize,
}

impl P<'_> {
    fn row(&self) -> usize {
        self.y + self.lines
    }
    fn nl(&mut self) {
        self.lines += 1;
    }
    fn txt(&mut self, col: usize, s: &str, st: Style) -> usize {
        if self.dry || col >= self.w {
            return ulen(s);
        }
        let row = self.row();
        self.scr.text(self.x + col, row, s, st, self.w - col)
    }
    fn rep(&mut self, col: usize, ch: char, n: usize, st: Style) {
        if self.dry {
            return;
        }
        let row = self.row();
        for i in 0..n.min(self.w.saturating_sub(col)) {
            self.scr.put(self.x + col + i, row, ch, st);
        }
    }
    fn put(&mut self, col: usize, ch: char, st: Style) {
        if !self.dry && col < self.w {
            let row = self.row();
            self.scr.put(self.x + col, row, ch, st);
        }
    }

    fn section(&mut self, title: &str) {
        let mut x = self.txt(0, "─ ", Style::DIM);
        x += self.txt(x, title, Style::BOLD);
        x += self.txt(x, " ", Style::PLAIN);
        if x < self.w {
            self.rep(x, '─', self.w - x, Style::DIM);
        }
        self.nl();
    }

    fn bar(&mut self, col: usize, pct: Option<f64>, bw: usize) {
        let Some(v) = pct else {
            self.rep(col, '·', bw, Style::DIM);
            return;
        };
        let n = (v.clamp(0.0, 100.0) / 100.0 * bw as f64).round() as usize;
        self.rep(col, '█', n, pct_color(pct));
        self.rep(col + n, '░', bw - n, Style::DIM);
    }

    /// `LABEL ████░░░ 42% right` (the bar takes the width left over).
    fn bar_line(&mut self, label: &str, pct: Option<f64>, right: &str, rw: usize, value: Option<&str>, lw: usize) {
        let vb = match pct {
            Some(v) => sf!(16, "{v:3.0}%"),
            None => sf!(16, " n/a"),
        };
        let value = value.unwrap_or(&vb);
        let vw = ulen(value).max(4);
        let need = lw + 1 + 1 + vw + 1 + rw;
        let bw = if self.w > need + 4 { self.w - need } else { 4 };
        self.txt(0, label, Style::BOLD);
        let mut x = lw + 1;
        self.bar(x, pct, bw);
        x += bw + 1;
        x += vw - ulen(value);
        x += self.txt(x, value, pct_color(pct));
        x += 1;
        x += rw.saturating_sub(ulen(right));
        self.txt(x, right, Style::PLAIN);
        self.nl();
    }

    /// Block graph of the last `w` values, `h` rows tall.
    fn graph(&mut self, src: &dyn Src, h: usize, top: f64, tint: Option<Style>) {
        let w = self.w;
        for r in (0..h).rev() {
            if !self.dry {
                for i in 0..w {
                    let v = src.at(w, i);
                    let mut lv = 0;
                    if let Some(x) = v {
                        let frac = if top > 0.0 { (x as f64).max(0.0) / top } else { 0.0 };
                        lv = (frac.min(1.0) * (h * 8) as f64).round() as usize;
                        if x > 0.0 && lv == 0 {
                            lv = 1;
                        }
                    }
                    let cell = if lv > r * 8 { (lv - r * 8).min(8) } else { 0 };
                    if cell > 0 {
                        let st = tint.unwrap_or_else(|| if top == 100.0 { pct_color(v.map(f64::from)) } else { Style::DIM });
                        self.put(i, BLOCKS[cell], st);
                    } else if r == 0 {
                        self.put(i, '▁', Style::DIM);
                    }
                }
            }
            self.nl();
        }
    }

    /// RAM split as Activity Monitor shows it: app, wired, compressed,
    /// cached files and free, as one stacked bar plus a legend line. macOS
    /// reports the split directly; on Linux wired is unreclaimable kernel
    /// memory, compressed is zram and app the rest of used.
    fn ram_stacked(&mut self, d: &Dir, mt: f64, right: &str, rw: usize, linux: bool) {
        let app = d.get("mem.app").unwrap_or(0.0);
        let wired = d.get("mem.wired").unwrap_or(0.0);
        let comp_v = d.get("mem.comp").or_else(|| d.get("zram.mem"));
        let comp = comp_v.unwrap_or(0.0);
        let free = d.get("mem.free").unwrap_or(0.0);
        let rest = (mt - app - wired - comp - free).max(0.0);
        let cache = d.get("mem.cache").unwrap_or(rest).min(rest);
        let all = [
            (if linux { "used" } else { "app" }, app, Style::fg(Color::Yellow)),
            (if linux { "kernel" } else { "wired" }, wired, Style::fg(Color::Red)),
            (if linux { "zram" } else { "comp" }, comp, Style::fg(Color::Magenta)),
            ("cache", cache, Style::fg(Color::Cyan)),
        ];
        let segs: Vec<_> = all.iter().enumerate().filter(|(i, _)| *i != 2 || comp_v.is_some()).map(|(_, s)| *s).collect();
        let used = app + wired + comp;
        let pct = 100.0 * used / mt;
        let value = sf!(16, "{pct:3.0}%");
        let vw = ulen(&value).max(4);
        let need = 4 + 1 + 1 + vw + 1 + rw;
        let bw = if self.w > need + 4 { self.w - need } else { 4 };
        self.txt(0, "RAM", Style::BOLD);
        let mut x = 5;
        let (mut acc, mut drawn) = (0.0, 0);
        for &(_, v, st) in &segs {
            acc += v;
            let upto = ((acc / mt).clamp(0.0, 1.0) * bw as f64).round() as usize;
            if upto > drawn {
                self.rep(x + drawn, '█', upto - drawn, st);
                drawn = upto;
            }
        }
        if bw > drawn {
            self.rep(x + drawn, '░', bw - drawn, Style::DIM);
        }
        x += bw + 1;
        x += vw - ulen(&value);
        x += self.txt(x, &value, pct_color(Some(pct)));
        x += 1;
        x += rw.saturating_sub(ulen(right));
        self.txt(x, right, Style::PLAIN);
        self.nl();
        // legend: ■app ■wired ■comp ■cache free (trailing items dropped when narrow)
        let mut lx = 4;
        let mut all_fit = true;
        for &(name, v, st) in &segs {
            let t = sf!(32, "{name} {}", human(v * 1048576.0, ""));
            if lx > 5 {
                lx += 1;
            }
            if lx + 1 + ulen(&t) > self.w {
                all_fit = false;
                break;
            }
            lx += self.txt(lx, "■", st);
            lx += self.txt(lx, &t, Style::DIM);
            lx += 1;
        }
        if all_fit {
            let t = sf!(32, "free {}", human(free * 1048576.0, ""));
            if lx > 5 {
                lx += 1;
            }
            if lx + ulen(&t) <= self.w {
                self.txt(lx, &t, Style::DIM);
            }
        }
        self.nl();
    }

    /// Narrow layouts: per-core percentages only, as compact numbers that
    /// wrap ("51 50 │ 72 53 ..."), with the E|P separator before core `brk`.
    fn core_numbers(&mut self, cores: &[f64], brk: Option<usize>) {
        let mut x = 0;
        for (i, &v) in cores.iter().enumerate() {
            let t = sf!(8, "{}", v.clamp(0.0, 100.0).round() as u32);
            let sep = brk == Some(i) && i > 0;
            let need = usize::from(x > 0) + if sep { 2 } else { 0 } + t.len();
            if x > 0 && x + need > self.w {
                self.nl();
                x = 0;
            }
            if x > 0 {
                x += 1;
            }
            if sep {
                self.put(x, '│', Style::DIM);
                x += 2;
            }
            x += self.txt(x, &t, pct_color(Some(v)));
        }
        self.nl();
    }

    /// Per-core bars `h` rows tall with a percentage row under them; `brk`
    /// puts a divider before that core (E/P clusters).
    fn core_strip(&mut self, cores: &[f64], h: usize, e_cores: Option<usize>) {
        let n = cores.len();
        if n == 0 {
            return;
        }
        let w = self.w;
        let gap = usize::from(2 * n - 1 <= w);
        let room = w - usize::from(e_cores.is_some());
        let cw = ((room + gap) / n).saturating_sub(gap).clamp(1, 5);
        let per_line = ((w + gap) / (cw + gap)).max(1);
        let brk = e_cores.filter(|_| gap == 1 && n * (cw + gap) < w);
        for (ci, chunk) in cores.chunks(per_line).enumerate() {
            let start = ci * per_line;
            // walk the columns of this line: (x, value) per core
            let cols = |f: &mut dyn FnMut(usize, f64)| {
                let mut x = 0;
                for (i, &v) in chunk.iter().enumerate() {
                    if brk == Some(start + i) {
                        x += 1;
                    }
                    f(x, v);
                    x += cw;
                    if gap == 1 && i + 1 < chunk.len() {
                        x += 1;
                    }
                }
            };
            let divider = brk.filter(|&b| b >= start && b < start + chunk.len()).map(|b| {
                let mut x = 0;
                for i in 0..b - start {
                    x += cw + if gap == 1 && i + 1 < chunk.len() { 1 } else { 0 };
                }
                x
            });
            for r in (0..h).rev() {
                if let Some(dx) = divider {
                    self.put(dx, '│', Style::DIM);
                }
                cols(&mut |x, v| {
                    let mut lv = (v.clamp(0.0, 100.0) / 100.0 * (h * 8) as f64).round() as usize;
                    if v >= 1.0 && lv == 0 {
                        lv = 1;
                    }
                    let cell = if lv > r * 8 { (lv - r * 8).min(8) } else { 0 };
                    if cell > 0 {
                        self.rep(x, BLOCKS[cell], cw, pct_color(Some(v)));
                    } else if r == 0 {
                        self.rep(x, '▁', cw, Style::DIM);
                    }
                });
                self.nl();
            }
            // per-core percentage under each column (needs 2+ cells per core)
            if cw >= 2 {
                if let Some(dx) = divider {
                    self.put(dx, '│', Style::DIM);
                }
                cols(&mut |x, v| {
                    let pct = v.clamp(0.0, 100.0).round() as u32;
                    let t = if cw >= 4 { sf!(8, "{pct}%") } else { sf!(8, "{}", pct.min(if cw >= 3 { 100 } else { 99 })) };
                    self.txt(x + cw.saturating_sub(t.len()), &t, pct_color(Some(v)));
                });
                self.nl();
            }
        }
    }
}

fn right_width(w: usize) -> usize {
    (w / 3).clamp(6, 13)
}

impl State<'_> {
    pub(super) fn draw(&mut self, s: &mut Screen) {
        // `?` over whichever view is shown (not over the touch menu, nor a
        // window too small for any view)
        let full = self.draw_view(s);
        // the storage page captures keys, so it shows even over "too small"
        if (full && self.show_help) || (self.show_storage && (full || !self.show_menu)) {
            self.draw_overlays(s);
        }
        if let Some((agents, buf)) = &self.days_prompt
            && s.h > 1
        {
            let y = s.h - 1;
            for x in 0..s.w {
                s.put(x, y, ' ', Style::PLAIN);
            }
            let what = if *agents { "agent totals" } else { "jobs" };
            let line = format!("{what} over the last {buf}\u{2588} days · Enter sets · Esc cancels (1-{})", btheme::MAX_DAYS);
            s.text(0, y, &line, Style::BOLD, s.w);
        }
        // after every overlay, dock and menu: no cell keeps the terminal's
        // own colours while the theme paints the rest (classic draws plain)
        if self.style == ViewStyle::Btop || self.show_fleet || self.show_menu {
            btop::paint_theme(s);
        }
    }

    /// Draw the view; false when the window is too small for it or the
    /// touch menu is shown (nothing to put the help over).
    fn draw_view(&mut self, s: &mut Screen) -> bool {
        s.clear();
        self.scr_w = s.w;
        self.scr_h = s.h;
        self.hits.clear();
        // only the btop host view has a page taller than the window
        self.vmax = 0;
        self.vpage = 0;
        self.procs_on_screen = false;
        // the boxes drawn below ask again: none shown (classic, jobs, fleet,
        // `o`, too small) means no process or sensor requests
        self.pv.want_procs = false;
        self.pv.want_sensors = false;
        let tiny = if self.style == ViewStyle::Btop && !self.show_jobs && !self.show_agents { s.w < 16 || s.h < 2 } else { s.w < 20 || s.h < 5 };
        if tiny {
            s.text(0, 0, "bedside: too small", Style::DIM, s.w);
            return false;
        }
        if self.show_menu {
            btop::draw_touch_menu(self, s);
            return false;
        }
        if self.show_fleet
            && (self.show_agents || self.show_jobs)
            && let Some(f) = self.fleet.as_mut()
        {
            // every host's agents or jobs
            fleet::draw_sub(f, s);
            subview_back(s, if self.show_agents { b'a' } else { b'j' }, &mut self.hits);
            return true;
        }
        if self.show_fleet
            && let Some(f) = self.fleet.as_mut()
        {
            fleet::draw(f, s, &self.status, Some(&mut self.hits));
            if s.w < btop::BARE_BELOW && s.h >= 16 {
                btop::draw_subview_dock(s, "f", "HOST", b'f', &mut self.hits);
            }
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
                self.agents.draw(s, &self.host_name(), self.conn.is_some(), supported, &zm);
                b'a'
            } else {
                // the daemon advertises job tracking with jobs=1, jobs=0 when
                // it is off in its config; only judge once the host's info
                // has arrived
                let tracked = self.info.get("host").map(|_| self.info.get("jobs") == Some("1"));
                let macos = self.info.get("os") == Some("macos");
                let cur = self.info.get("currency").unwrap_or("$");
                self.jobs.groups_supported = self.info.get("job_groups") == Some("1");
                self.jobs.draw(s, &self.host_name(), self.conn.is_some(), tracked, self.info.num("price_per_kwh"), cur, macos);
                b'j'
            };
            subview_back(s, back, &mut self.hits);
            return true;
        }
        if self.style == ViewStyle::Btop && btop::fits(s.w, s.h) {
            btop::draw(self, s);
            return true;
        }
        if let Some(lm) = self.loading_msg() {
            // classic has no frames to keep: host line, message, footer
            s.text(0, 0, &self.host_name(), Style::BOLD, s.w);
            s.text(s.w.saturating_sub(ulen(&lm)) / 2, s.h / 2, &lm, Style::DIM, s.w);
            self.footer(s, s.h - 1, s.w);
            return true;
        }
        let (cols, rows) = (s.w, s.h);
        let two = cols >= 84;
        let colw = graph_width(cols);
        self.narrow = !two;
        let mut heights = [0usize; 16];
        let mut layout = std::mem::take(&mut self.layout);
        let np = {
            let me: &Self = self;
            let mut measure = |gh: usize, out: &mut [usize]| {
                let mut np = 0;
                while np < out.len() {
                    match me.panel(np, &mut P { scr: s, x: 0, w: colw, y: 0, dry: true, lines: 0 }, gh) {
                        Some(h) => out[np] = h,
                        None => break,
                    }
                    np += 1;
                }
                np
            };
            let key = LayoutKey { w: cols, h: rows, host: me.host_i, np: me.panel_count(heights.len()), ng: me.gpus().count(), style: 0 };
            layout.plan(key, rows, if two { 2 } else { 1 }, &mut measure, &mut heights)
        };
        let gh = layout.gh;
        let side = layout.side;
        self.layout = layout;
        let d = self.derive(&|n| self.dir.get(n));
        self.header(s, d, if two { cols } else { colw });
        if !two {
            let mut y = 1;
            for (pi, &h) in heights[..np].iter().enumerate() {
                self.panel(pi, &mut P { scr: s, x: 0, w: colw, y, dry: false, lines: 0 }, gh);
                y += h;
            }
            self.footer(s, y, colw);
        } else {
            let (mut yl, mut yr) = (1, 1);
            for (pi, &h) in heights[..np].iter().enumerate() {
                if side[pi] == 0 {
                    self.panel(pi, &mut P { scr: s, x: 0, w: colw, y: yl, dry: false, lines: 0 }, gh);
                    yl += h;
                } else {
                    self.panel(pi, &mut P { scr: s, x: colw + 3, w: colw, y: yr, dry: false, lines: 0 }, gh);
                    yr += h;
                }
            }
            let bottom = yl.max(yr);
            for y in 1..bottom.min(rows) {
                s.put(colw + 1, y, '│', Style::DIM);
            }
            self.footer(s, bottom, cols);
        }
        true
    }

    /// The `?` overlay or the storage page, over whichever view is shown.
    fn draw_overlays(&mut self, s: &mut Screen) {
        let mut hits = std::mem::take(&mut self.hits);
        if self.show_storage {
            let figs = storageview::from_info(|k| self.info.get(k).map(str::to_string));
            let local = self.is_local_host() && self.storage.edit.is_some();
            storageview::draw(&self.storage, s, &mut hits, &self.host_name(), local, figs);
        } else if self.show_help {
            btop::draw_help_overlay(self, s, &mut hits);
        }
        self.hits = hits;
    }

    fn header(&self, s: &mut Screen, d: Derived, w: usize) {
        let host = self.host_name();
        let host = host.as_ref();
        let tm = sys::local_tm(if self.last_t > 0 { self.last_t } else { sys::now() });
        let clock = sf!(16, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec);
        let pw = match d.watts {
            Some(x) => sf!(32, "↯{}", watts_str(x)),
            None => SBuf::new(),
        };
        let used = ulen(host) + clock.len() + ulen(&pw);
        let gap = if w > used { w - used } else { 1 };
        let mut x = s.text(0, 0, host, Style::BOLD, w);
        let cl = self.cached_label();
        if !cl.is_empty() && x + ulen(&cl) + 2 < gap / 2 + x {
            x += s.text(x, 0, &cl, Style::DIM, w - x);
        }
        x += gap / 2;
        x += s.text(x, 0, &pw, Style::fg(Color::Yellow), w.saturating_sub(x));
        x += gap - gap / 2;
        s.text(x, 0, &clock, Style::DIM, w.saturating_sub(x));
    }

    pub(super) fn footer(&mut self, s: &mut Screen, y: usize, w: usize) {
        if y >= s.h {
            return;
        }
        // Narrow mobile screens with a 3-row dock reserved get giant thumb buttons
        if w < btop::BARE_BELOW && s.h.saturating_sub(y) >= 3 {
            let mut hits = std::mem::take(&mut self.hits);
            btop::draw_touch_dock(self, s, y, w, &mut hits);
            self.hits = hits;
            return;
        }
        // a page taller than the window: rows above and below, kept in view
        let up = if self.vscroll > 0 { sf!(24, "▲ {} rows", self.vscroll) } else { SBuf::new() };
        let down = if self.vscroll < self.vmax { sf!(24, "▼ {} rows", self.vmax - self.vscroll) } else { SBuf::new() };
        if !self.status.is_empty() {
            let segs =
                [Hint::new(&self.status).styled(Style::fg(Color::Yellow)), Hint::act(&up, Act::Nav(Nav::PageUp)), Hint::act(&down, Act::Nav(Nav::PageDown))];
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
        let ivl = if btheme::opts().update_ms > 0 { btheme::rate_label(btheme::opts().update_ms, self.interval_s) } else { sf!(32, "{}s", self.interval_s) };
        let btop_ = self.style == ViewStyle::Btop;
        let sync = match (btop_, self.net_sync) {
            (false, _) => "",
            (true, true) => "s unsync",
            (true, false) => "s sync",
        };
        let panels_hint = if btop_ && btop::kind_of(self.scr_w, self.scr_h) != btop::Kind::Ticker { "1-8 panels" } else { "" };
        let pv = match privacy() {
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
            Hint::act(if btop_ { "b classic" } else { "b btop" }, Act::Key(b'b')),
            Hint::act(sync, Act::Key(b's')),
            Hint::new(panels_hint),
            Hint::act(if self.hosts.len() > 1 { "tab host" } else { "" }, Act::Key(b'\t')),
            Hint::act(if self.hosts.len() > 1 { "f fleet" } else { "" }, Act::Key(b'f')),
            Hint::act("j jobs", Act::Key(b'j')),
            Hint::act("a agents", Act::Key(b'a')),
            Hint::act(pv, Act::Key(b'p')),
            Hint::act("? help", Act::Key(b'?')),
            Hint::new(&ivl),
            Hint::act(&up, Act::Nav(Nav::PageUp)),
            Hint::act(&down, Act::Nav(Nav::PageDown)),
        ];
        input::hint_line(s, y, w, &segs, segs.len() - 2, Some(&mut self.hits));
    }

    /// How many panels `panel` lays out: cpu, each gpu, power, network and
    /// disk when there is one (what a dry measure of them all would count).
    pub(super) fn panel_count(&self, max: usize) -> usize {
        (self.gpus().count() + 3 + usize::from(self.has_disk_panel())).min(max)
    }

    /// Lay out the k-th panel (cpu, each gpu, power, network, disk); None past the end.
    pub(super) fn panel(&self, k: usize, p: &mut P, gh: usize) -> Option<usize> {
        let ng = self.gpus().count();
        match k {
            0 => self.cpu_panel(p, gh),
            k if k <= ng => self.gpu_panel(p, gh, self.gpus().nth(k - 1)?, k - 1),
            k if k == ng + 1 => self.power_panel(p, gh),
            k if k == ng + 2 => self.net_panel(p, gh),
            k if k == ng + 3 => {
                if !self.disk_panel(p) {
                    return None;
                }
            }
            _ => return None,
        }
        Some(p.lines)
    }

    fn cpu_panel(&self, p: &mut P, gh: usize) {
        let d = &self.dir;
        let model = self.cpu_model();
        p.section(&model);
        let rw = right_width(p.w);
        let temp = d.get("t.cpu").map_or_else(SBuf::new, fmt_temp);
        let z = &self.z;
        let cpu = if self.zoomed() { last_z(&z.cpu[..z.n]) } else { d.get("cpu") };
        p.bar_line("CPU", cpu, &temp, rw, None, 4);
        if gh > 0 {
            if self.zoomed() {
                p.graph(&ZSrc(&z.cpu[..z.n]), gh, 100.0, None);
            } else {
                p.graph(&self.h_cpu, gh, 100.0, None);
            }
        }
        let mut cores = [0f64; 256];
        let mut nc = 0;
        while nc < cores.len() {
            let key = sf!(16, "c.{nc}");
            match d.get(&key) {
                Some(v) => cores[nc] = v,
                None if d.map.contains_key(&*key) => cores[nc] = 0.0,
                None => break,
            }
            nc += 1;
        }
        let cores = &cores[..nc];
        if nc > 0 {
            let ch = match gh {
                0 => 1,
                1..=4 => 2,
                _ => 3,
            };
            // cores.e comes from the daemon: never more than the cores shown
            let e_cores = self.info.num("cores.e").map(|e| (e.max(0.0) as usize).min(cores.len()));
            if self.narrow {
                p.core_numbers(cores, e_cores);
            } else {
                p.core_strip(cores, ch, e_cores);
            }
            let mut top = 0;
            for (i, &v) in cores.iter().enumerate() {
                if v > cores[top] {
                    top = i;
                }
            }
            let hot = cores.iter().filter(|&&v| v >= 90.0).count();
            let detail = match (d.get("cpu.e"), d.get("cpu.p")) {
                (Some(e), Some(pp)) => sf!(48, "E {e:.0}%  P {pp:.0}%  ·  "),
                _ => SBuf::new(),
            };
            let line = if hot > 0 {
                sf!(160, "{detail}max c{top} {:.0}%  ·  {hot} of {nc} ≥90%", cores[top])
            } else {
                sf!(160, "{detail}max c{top} {:.0}%  ·  {nc} cores", cores[top])
            };
            p.txt(0, &line, Style::DIM);
            p.nl();
        }
        // RAM / swap (MiB series)
        if let Some(mt) = d.get("mem.total") {
            let mu = d.get("mem.used").unwrap_or(0.0);
            let right = sf!(40, "{}/{}", human(mu * 1048576.0, ""), human(mt * 1048576.0, ""));
            if d.get("mem.app").is_some() && mt > 0.0 {
                p.ram_stacked(d, mt, &right, rw, self.info.is_linux());
            } else {
                p.bar_line("RAM", (mt > 0.0).then(|| 100.0 * mu / mt), &right, rw, None, 4);
            }
            if gh > 0 {
                let rh = (gh / 2).max(1);
                if self.zoomed() {
                    p.graph(&ZSrc(&z.ram[..z.n]), rh, 100.0, None);
                } else {
                    p.graph(&self.h_ram, rh, 100.0, None);
                }
            }
        }
        if let Some(st) = d.get("swap.total").filter(|&st| st > 0.0) {
            let su = d.get("swap.used").unwrap_or(0.0);
            let right = sf!(40, "{}/{}", human(su * 1048576.0, ""), human(st * 1048576.0, ""));
            p.bar_line("SWAP", Some(100.0 * su / st), &right, rw, None, 4);
        }
        if let Some(pm) = d.get("psi.mem").filter(|&pm| pm >= 1.0) {
            p.txt(0, &sf!(96, "memory pressure {pm:.0}% stalled  io {:.0}%", d.get("psi.io").unwrap_or(0.0)), Style::fg(Color::Yellow));
            p.nl();
        } else if let Some((lbl, warn)) = mem_press_label(d.get("mem.press.pct"), d.get("mem.press")) {
            let st = if warn { Style::fg(Color::Yellow) } else { Style::DIM };
            p.txt(0, &sf!(96, "memory pressure {lbl}"), st);
            p.nl();
        }
    }

    fn gpu_panel(&self, p: &mut P, gh: usize, g: Gpu, gi: usize) {
        let d = &self.dir;
        let pre = g.prefix;
        p.section(if privacy() >= 2 { "GPU" } else { g.name });
        let rw = right_width(p.w);
        let tkey = if g.kind == GpuKind::Amd { sf!(32, "t.agpu") } else { sf!(32, "{pre}.t") };
        let temp = d.get(&tkey).map_or_else(SBuf::new, fmt_temp);
        let z = &self.z;
        let util = if self.zoomed() { last_z(&z.gpu[gi][..z.n]) } else { d.get(&sf!(32, "{pre}.u")) };
        p.bar_line("GPU", util, &temp, rw, None, 4);
        if gh > 0 {
            if self.zoomed() {
                p.graph(&ZSrc(&z.gpu[gi][..z.n]), gh, 100.0, None);
            } else {
                p.graph(&self.h_gpu[gi], gh, 100.0, None);
            }
        }
        let mems: &[(&str, &str, &str)] = match g.kind {
            GpuKind::Nvidia => &[("VRAM", "mem", "memt")],
            GpuKind::Amd => &[("VRAM", "vram", "vramt"), ("SHRD", "gtt", "gttt")],
            GpuKind::Apple => &[("GMEM", "mem", "memt")],
            GpuKind::Other => &[("MEM", "mem", "memt")],
        };
        for &(label, used_k, total_k) in mems {
            let (Some(used), Some(total)) = (d.get(&sf!(32, "{pre}.{used_k}")), d.get(&sf!(32, "{pre}.{total_k}"))) else { continue };
            if total <= 0.0 {
                continue;
            }
            let right = sf!(40, "{}/{}", human(used * 1048576.0, ""), human(total * 1048576.0, ""));
            p.bar_line(label, Some(100.0 * used / total), &right, rw, None, 4);
        }
        if g.kind == GpuKind::Nvidia
            && let Some(clk) = d.get(&sf!(32, "{pre}.sm"))
        {
            let why = btop::gpu_throttle(d.get(&sf!(32, "{pre}.thr")));
            let sep = if why.is_some() { "  " } else { "" };
            p.txt(0, &sf!(96, "{clk:.0} MHz{sep}{}", why.unwrap_or("")), if why.is_none() { Style::DIM } else { Style::fg(Color::Yellow) });
            p.nl();
        }
    }

    fn power_panel(&self, p: &mut P, gh: usize) {
        let look = |n: &str| self.dir.get(n);
        let pw = self.power(&look);
        p.section("Power");
        let mut x = p.txt(0, "↯ ", Style::fg(Color::Yellow));
        if let Some(t) = pw.total {
            x += p.txt(x, &watts_str(t), Style::BOLD);
            x += p.txt(x, &sf!(96, " total · {}", pw.label), Style::DIM);
        } else {
            x += p.txt(x, "total n/a", Style::DIM);
        }
        // extras (right aligned)
        if let Some(b) = self.dir.get("batt") {
            let ac = if self.dir.get("ac").unwrap_or(0.0) > 0.0 { " AC" } else { "" };
            let extra = sf!(96, "batt {b:.0}%{ac}");
            let el = ulen(&extra);
            if x + 2 + el <= p.w {
                p.txt(p.w - el, &extra, Style::DIM);
            }
        }
        p.nl();
        let yellow = Some(Style::fg(Color::Yellow));
        if gh > 0 {
            let z = &self.z;
            if self.zoomed() {
                let zs = ZSrc(&z.watts[..z.n]);
                let top = (zs.max(p.w) as f64).max(1.0);
                p.graph(&zs, (gh / 2).max(1), top, yellow);
            } else if self.h_watts.max(p.w) > 0.0 {
                let limits: f64 = pw.parts.iter().filter_map(|x| x.limit).sum();
                let top = (self.h_watts.max(p.w) as f64).max(limits).max(1.0);
                p.graph(&self.h_watts, (gh / 2).max(1), top, yellow);
            }
        }
        let reference = pw.parts.iter().filter_map(|x| x.w).fold(pw.total.unwrap_or(1.0), f64::max);
        let lw = pw.parts.iter().map(|x| x.label.len()).fold(4, usize::max);
        let rw = right_width(p.w);
        for pt in &pw.parts {
            let Some(w) = pt.w else {
                p.bar_line(pt.label, None, "", rw, Some("n/a"), lw);
                continue;
            };
            let right = match (pt.limit, pw.total) {
                (Some(l), _) => sf!(32, "of {l:.0}W"),
                (None, Some(_)) => sf!(32, "{:.0}% of total", 100.0 * w / reference),
                _ => SBuf::new(),
            };
            p.bar_line(pt.label, Some(100.0 * w / pt.limit.unwrap_or(reference)), &right, rw, Some(&watts_str(w)), lw);
        }
        if let Some(line) = self.cost_line(&pw) {
            p.txt(0, &line, Style::DIM);
            p.nl();
        }
        if !pw.note.is_empty() {
            p.txt(0, pw.note, Style::DIM);
            p.nl();
        }
    }

    /// Disks: read/write rates and busy % per physical disk, then space per
    /// filesystem. Returns false when the host reports neither.
    fn has_disk_panel(&self) -> bool {
        self.dir.names.iter().any(|n| n.starts_with("d.") || n.starts_with("fs."))
    }

    fn disk_panel(&self, p: &mut P) -> bool {
        let d = &self.dir;
        if !self.has_disk_panel() {
            return false;
        }
        p.section("Disk");
        let rw = right_width(p.w);
        let busy = |n: &&String| n.starts_with("d.") && n.ends_with(".u");
        let lw = d.names.iter().filter(busy).map(|n| (ulen(n).saturating_sub(4)).min(10)).fold(4, usize::max);
        // "d.u" (3 bytes) names no disk
        for (di, name) in d.names.iter().filter(busy).filter(|n| n.len() >= 4).enumerate() {
            // rates are looked up by the real device; privacy masks the label only
            let real = &name[2..name.len() - 2];
            let r = d.get(&sf!(64, "d.{real}.r")).unwrap_or(0.0);
            let w = d.get(&sf!(64, "d.{real}.w")).unwrap_or(0.0);
            let dn = masked(2, "disk", di + 1, real);
            let dn = dn.as_ref();
            let right = sf!(48, "▼{} ▲{}", human(r * 1024.0, ""), human(w * 1024.0, ""));
            p.bar_line(cut(dn, lw), d.get(name), &right, rw.max(ulen(&right)), None, lw);
        }
        let mut vol_i = 0;
        for name in &d.names {
            let Some(lbl) = name.strip_prefix("fs.").and_then(|x| x.strip_suffix(".size")) else { continue };
            let Some(size) = d.get(name) else { continue };
            let Some(used) = d.get(&sf!(64, "fs.{lbl}.used")) else { continue };
            vol_i += 1;
            let lbl = masked(2, "vol", vol_i, lbl);
            let lbl = lbl.as_ref();
            let right = sf!(40, "{}/{}", human(used * 1048576.0, ""), human(size * 1048576.0, ""));
            p.bar_line(cut(lbl, lw), (size > 0.0).then(|| 100.0 * used / size), &right, rw.max(ulen(&right)), None, lw);
        }
        true
    }

    fn net_panel(&self, p: &mut P, gh: usize) {
        p.section("Network");
        let d = self.derive(&|n| self.dir.get(n));
        let half = p.w / 2;
        let x = p.txt(0, "▼ ", Style::fg(Color::Cyan));
        p.txt(x, &human(d.rx.unwrap_or(0.0), "/s"), Style::BOLD);
        let x = half + p.txt(half, "▲ ", Style::fg(Color::Magenta));
        p.txt(x, &human(d.tx.unwrap_or(0.0), "/s"), Style::BOLD);
        p.nl();
        let nh = if gh > 0 { (gh / 2).max(1) } else { 1 };
        let (cyan, magenta) = (Some(Style::fg(Color::Cyan)), Some(Style::fg(Color::Magenta)));
        let top;
        if self.zoomed() {
            let z = &self.z;
            let (zr, zt) = (ZSrc(&z.rx[..z.n]), ZSrc(&z.tx[..z.n]));
            top = (zr.max(p.w).max(zt.max(p.w)) as f64).max(1.0);
            p.graph(&zr, nh, top, cyan);
            p.graph(&zt, nh, top, magenta);
        } else {
            top = (self.h_rx.max(p.w).max(self.h_tx.max(p.w)) as f64).max(1.0);
            p.graph(&self.h_rx, nh, top, cyan);
            p.graph(&self.h_tx, nh, top, magenta);
        }
        let mut line = sf!(192, "peak {}", human(top, "/s"));
        // tailscale separately
        if let Some((ts_rx, ts_tx)) = self.vpn_rates() {
            let _ = write!(line, "  ·  {} ▼{} ▲{}", vpn_label(), human(ts_rx, "/s"), human(ts_tx, "/s"));
        }
        if self.zoomed() {
            let (a, b) = (sys::fmt_local(self.z.start), sys::fmt_local(self.z.end));
            let _ = write!(line, "  ·  {} → {} ({})", a.get(5..).unwrap_or(""), b.get(5..).unwrap_or(""), self.z.tier);
        }
        p.txt(0, &line, Style::DIM);
        p.nl();
    }
}

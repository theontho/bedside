//! History zoom: levels, the bucketed history and its queries, scrollback.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Live,
    H1,
    D1,
    W1,
    Mo1,
    Mo3,
    Y1,
}

impl Mode {
    pub(super) const ALL: [Mode; 7] = [Mode::Live, Mode::H1, Mode::D1, Mode::W1, Mode::Mo1, Mode::Mo3, Mode::Y1];
    pub(super) fn span(self) -> i64 {
        [0, 3600, 86400, 7 * 86400, 30 * 86400, 90 * 86400, 365 * 86400][self as usize]
    }
    pub(super) fn name(self) -> &'static str {
        ["live", "1h", "1d", "1w", "1mo", "3mo", "1y"][self as usize]
    }
    pub(super) fn step(self, d: i32) -> Mode {
        Mode::ALL[(self as i32 + d).clamp(0, Mode::ALL.len() as i32 - 1) as usize]
    }
}

/// Bucketed history for a zoomed view (NaN = no data).
pub(crate) struct Zoom {
    pub(super) n: usize,
    pub(super) cpu: Vec<f32>,
    pub(super) gpu: [Vec<f32>; MAX_GPUS],
    pub(super) watts: Vec<f32>,
    pub(super) ram: Vec<f32>,
    pub(super) rx: Vec<f32>,
    pub(super) tx: Vec<f32>,
    pub(super) kwh: f64,
    pub(super) kwh_charging_only: bool,
    pub(super) kwh_est: bool,
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) tier: String,
}

impl Default for Zoom {
    fn default() -> Self {
        let v = || vec![f32::NAN; ZMAX];
        Zoom {
            n: 0,
            cpu: v(),
            gpu: [v(), v(), v(), v()],
            watts: v(),
            ram: v(),
            rx: v(),
            tx: v(),
            kwh: 0.0,
            kwh_charging_only: false,
            kwh_est: false,
            start: 0,
            end: 0,
            tier: String::new(),
        }
    }
}

impl<'c> State<'c> {
    pub(super) fn set_top_hist(&mut self, snaps: Vec<proto::top_procs::TopSnapshot>) {
        self.top_hist = snaps;
        self.top_hist_cache.clear();
        self.top_hist_out = self.top_hist_out.saturating_sub(1);
    }

    pub(super) fn clear_top_hist(&mut self) -> bool {
        let freed = self.top_hist.capacity() > 0;
        self.top_hist = Vec::new();
        self.top_hist_cache.clear();
        freed
    }

    /// True when the zoomed view currently displays recorded `top_procs`
    /// history (`BOX_PROCS` is visible in `View::Host`, not in `units_mode`,
    /// and the daemon advertises `top-procs`).
    pub(super) fn wants_top_procs(&self) -> bool {
        if self.mode == Mode::Live || !self.info.serves_top_procs() || self.pv.units_mode || self.view != View::Host {
            return false;
        }
        let has_power = self.has_power();
        if let Some(solo) = self.active_focus_panel(has_power) {
            return solo == btop::BOX_PROCS;
        }
        self.box_opts(has_power).visible()[btop::BOX_PROCS]
    }

    /// Fetch recorded `top_procs` on demand when zoomed and `BOX_PROCS` just
    /// became visible (unhiding `6`, exiting solo/units) without having asked
    /// for `top_procs` for the current zoom window.
    pub(super) fn maybe_fetch_top_procs(&mut self) {
        if self.top_hist_asked || self.z_dirty || self.prefill.is_some() || !self.wants_top_procs() {
            return;
        }
        let (start, end) = self.z_req_window;
        if end <= start {
            return;
        }
        let mut b = Vec::new();
        proto::top_procs::request_frame(&mut b, start, end);
        if let Some(cn) = self.conn.as_mut()
            && cn.send(&b).is_ok()
        {
            self.top_hist_asked = true;
            self.top_hist_out = self.top_hist_out.saturating_add(1);
        }
    }

    /// Return to `Mode::Live` and release zoom-only allocations (`tracks.z`,
    /// `top_hist`, `marks`, and any oversized `frame_buf`).
    pub(super) fn leave_zoom(&mut self) {
        const LIVE_FRAME_BUF_KEEP: usize = 64 * 1024;
        self.mode = Mode::Live;
        self.offset = 0;
        self.z.n = 0;
        self.z_stale = false;
        self.z_dirty = true;
        self.top_hist_asked = false;
        self.top_hist_out = 0;
        self.z_req_window = (0, 0);
        let mut freed = self.tracks.clear_zoom();
        freed |= self.clear_top_hist();
        if self.marks.capacity() > 0 {
            self.marks = Vec::new();
            freed = true;
        }
        if self.frame_buf.capacity() > LIVE_FRAME_BUF_KEEP {
            self.frame_buf = Vec::new();
            freed = true;
        }
        if freed {
            sys::release_heap();
        }
    }

    pub(super) fn refresh_zoom(&mut self, scr_w: usize) {
        self.z_dirty = false;
        self.z_last_ns = sys::mono_ns();
        if self.conn.is_none() {
            self.z.n = 0;
            (self.z_out, self.z_stale) = (0, false);
            self.set_zoom_status(format_args!("history needs the daemon (bedside daemon)"));
            return;
        }
        // the first time zoomed on this connection: how far back the
        // daemon's history goes (its oldest chunk), for the zoom levels
        // and the window's label. Not while the history fill-in waits for
        // its answer: an older daemon answers `E`, which would end it.
        if !self.hist_asked && self.prefill.is_none() {
            let mut b = Vec::new();
            proto::changes::request_frame(&mut b, &proto::changes::Cursor::NONE);
            if let Some(cn) = self.conn.as_mut()
                && cn.send(&b).is_ok()
            {
                self.hist_asked = true;
            }
        }
        let span = self.mode.span();
        let end = sys::now() - self.offset;
        let start = end - span;
        self.z_req_window = (start, end);
        // braille graphs show two samples per cell
        let want = 2 * scr_w;
        let nb = want.clamp(8, ZMAX) as i64;
        let step = (span / nb).max(1) as u32;
        let mut b = Vec::new();
        proto::query_frame(&mut b, start, end, step, &self.graph_names());
        if self.info.get("caps").is_some_and(|c| c.split(',').any(|c| c.trim() == proto::info::CAP_MARKS)) {
            proto::marks::request_frame(&mut b, start, end);
        }
        let want_tp = self.wants_top_procs();
        if want_tp {
            proto::top_procs::request_frame(&mut b, start, end);
        } else if self.clear_top_hist() {
            sys::release_heap();
        }
        // the answer arrives through drain_frames -> on_result
        if let Some(cn) = self.conn.as_mut()
            && cn.send(&b).is_ok()
        {
            self.z_out = self.z_out.saturating_add(1);
            self.top_hist_asked = want_tp;
            if want_tp {
                self.top_hist_out = self.top_hist_out.saturating_add(1);
            }
        }
    }

    /// A zoom query was answered (or refused). Answers come in the order
    /// asked: the last one out is the window picked.
    pub(super) fn zoom_answered(&mut self) {
        self.z_out = self.z_out.saturating_sub(1);
        if self.z_out == 0 && !self.z_dirty {
            self.z_stale = false;
        }
    }

    /// Another window was picked: what is drawn until its answer is not it.
    fn window_changed(&mut self) {
        self.z_dirty = true;
        self.z_stale = true;
    }

    /// The label of the zoomed graphs: "zoom 1d", or "loading 1d…" while
    /// they still show another window.
    pub(super) fn zoom_label(&self) -> SBuf<24> {
        if self.z_stale { sf!(24, "loading {}…", self.mode.name()) } else { sf!(24, "zoom {}", self.mode.name()) }
    }

    pub(super) fn on_result(&mut self, payload: &[u8]) {
        self.zoom_answered();
        let Ok(f) = proto::decode_history(payload) else { return };
        let mut z = std::mem::take(&mut self.z);
        let n = (f.nb as usize).min(ZMAX);
        z.n = n;
        z.start = f.start;
        z.end = f.start.saturating_add((f.nb as i64).saturating_mul(f.step as i64));
        z.tier.clear();
        z.tier.push_str(&f.tier);
        let idx = f.index();
        let net_series = self.phys_net_series(&idx);
        let pwr_series = crate::energy::power_series(&f);
        let to = |x: Option<f64>| x.map_or(f32::NAN, |v| v as f32);
        let mut kwh = 0.0;
        let (mut any_draw, mut any_charging, mut any_est) = (false, false, false);
        for i in 0..n {
            let d = self.derive_with_net(&idx.at(i), phys_net_at(&net_series, i));
            z.cpu[i] = to(d.cpu);
            for g in 0..MAX_GPUS {
                z.gpu[g][i] = to(d.gpu[g]);
            }
            z.watts[i] = to(d.watts);
            z.ram[i] = to(d.ram);
            z.rx[i] = to(d.rx);
            z.tx[i] = to(d.tx);
            if d.watts_charging {
                any_charging = true;
            }
            if let Some(w) = d.draw_watts {
                let secs = crate::energy::answer_secs_of(&pwr_series, i, self.interval_s, f.step);
                if secs > 0.0 {
                    kwh += w * secs / 3.6e6;
                    any_draw = true;
                    any_est |= d.watts_est;
                }
            }
        }
        z.kwh = kwh;
        z.kwh_charging_only = any_charging && !any_draw;
        z.kwh_est = any_est;
        self.z = z;
        for (name, zv) in self.tracks.names.iter().zip(self.tracks.z.iter_mut()) {
            zv.clear();
            let Some(sr) = idx.find(name) else { continue };
            zv.reserve(n);
            zv.extend((0..n).map(|i| to(sr.avg(i))));
        }
        self.tracks.bump_z_rev();
    }

    pub(super) fn zoomed(&self) -> bool {
        self.mode != Mode::Live && self.z.n > 0
    }

    /// Store marks received from the daemon, stably sorted by timestamp so
    /// [`Self::mark_at`] can narrow to a single column in O(log M + k).
    pub(super) fn set_marks(&mut self, mut marks: Vec<proto::marks::Mark>) {
        if !marks.is_sorted_by_key(|m| m.t) {
            marks.sort_by_key(|m| m.t);
        }
        self.marks = marks;
    }

    /// Map a mark timestamp `t` to its column in `[0, w)` for `[start, start + span)`.
    #[inline]
    fn mark_col(t: i64, start: i64, span: i64, w: usize) -> Option<usize> {
        let d = t.checked_sub(start)?;
        if d < 0 || d >= span {
            return None;
        }
        let col = match (d as u64).checked_mul(w as u64) {
            Some(prod) => (prod / span as u64) as usize,
            None => (d as u128 * w as u128 / span as u128) as usize,
        };
        Some(col)
    }

    /// Winning mark index (`1`-based via `NonZeroUsize`) for every column in
    /// `0..w` of the zoomed window in a single O(M) pass, with the same
    /// priority as [`Self::mark_at`]: notes beat daemon marks, and later
    /// marks win ties.
    pub(super) fn mark_columns(&self, w: usize) -> Vec<Option<std::num::NonZeroUsize>> {
        let span = self.z.end.saturating_sub(self.z.start);
        if !self.zoomed() || span <= 0 || w == 0 || self.marks.is_empty() {
            return Vec::new();
        }
        let mut winners: Vec<Option<std::num::NonZeroUsize>> = vec![None; w];
        let start = self.z.start;
        for (i, m) in self.marks.iter().enumerate() {
            let Some(col) = Self::mark_col(m.t, start, span, w) else { continue };
            let key = (m.kind == proto::marks::MarkKind::Note, m.t);
            let replace = match winners[col] {
                None => true,
                Some(prev_nz) => {
                    let prev = &self.marks[prev_nz.get() - 1];
                    key >= (prev.kind == proto::marks::MarkKind::Note, prev.t)
                }
            };
            if replace {
                winners[col] = std::num::NonZeroUsize::new(i + 1);
            }
        }
        winners
    }

    /// The mark to show in column `col` of a zoomed graph `w` wide: a note
    /// before the daemon's own, else the last one that starts there.
    #[cfg(test)]
    pub(super) fn mark_at(&self, col: usize, w: usize) -> Option<&proto::marks::Mark> {
        let span = self.z.end.saturating_sub(self.z.start);
        if !self.zoomed() || span <= 0 || w == 0 || col >= w || self.marks.is_empty() {
            return None;
        }
        let span_u = span as u128;
        let w_u = w as u128;
        let d_lo = ((col as u128) * span_u).div_ceil(w_u);
        if d_lo >= span_u {
            return None;
        }
        let d_hi = (((col as u128) + 1) * span_u).div_ceil(w_u).min(span_u);
        if d_lo >= d_hi {
            return None;
        }
        let t_lo = self.z.start.checked_add(d_lo as i64)?;
        let lo = self.marks.partition_point(|m| m.t < t_lo);
        let hi = match self.z.start.checked_add(d_hi as i64) {
            Some(t_hi) => lo + self.marks[lo..].partition_point(|m| m.t < t_hi),
            None => self.marks.len(),
        };
        self.marks[lo..hi].iter().max_by_key(|m| (m.kind == proto::marks::MarkKind::Note, m.t))
    }

    /// The daemon's answer to the changes request: the first time its
    /// history holds (the oldest of its tiers).
    pub(super) fn on_changes(&mut self, payload: &[u8]) {
        // a malformed answer says nothing: the retention stands in
        let Ok(c) = proto::changes::parse(payload) else { return };
        self.hist_oldest = c.history_oldest.iter().flatten().min().copied();
    }

    /// Seconds of history the host can have: from its oldest data when
    /// the daemon said (`on_changes`), else the longest retention.
    pub(super) fn history_reach(&self) -> i64 {
        if let Some(o) = self.hist_oldest {
            return sys::now().saturating_sub(o).max(0);
        }
        self.retention_reach()
    }

    /// The longest retention (the 15m tier: 10 years by default, up to 50
    /// when the daemon's storage planner has room for it: its `store.*`
    /// info): beyond it there is never data.
    fn retention_reach(&self) -> i64 {
        let t = &self.cfg.tiers;
        let reported = ["store.raw", "store.1m", "store.15m"]
            .iter()
            .filter_map(|k| self.info.get(k).and_then(crate::budget::parse_info))
            .map(|u| u.retention)
            .max()
            .unwrap_or(0);
        t.m15.retention.max(t.m1.retention).max(t.raw.retention).max(reported).max(0)
    }

    /// The zoomed window starts before the host's data: "since 11-04"
    /// for the window's label. The first time the daemon holds (its
    /// changes answer), else, from an older daemon, the window's first
    /// bucket with data (None: data from the window's start).
    pub(super) fn zoom_since(&self) -> Option<crate::tui::SBuf<24>> {
        if !self.zoomed() {
            return None;
        }
        let first = match self.hist_oldest {
            Some(o) => o,
            None => {
                let n = self.z.n;
                let i = self.z.cpu[..n].iter().position(|v| !v.is_nan())?;
                self.z.start + (self.z.end - self.z.start) * i as i64 / n as i64
            }
        };
        if first <= self.z.start {
            return None;
        }
        let f = sys::fmt_local(first);
        Some(sf!(24, "since {}", f.get(5..10).unwrap_or("")))
    }

    pub(super) fn zoom(&mut self, dir: i32) {
        // zooming out past a level that already shows all the history
        // would only add empty space: stay, and say how far it goes
        if dir > 0 && self.mode != Mode::Live && self.mode.step(dir) != self.mode {
            let reach = self.history_reach();
            if self.mode.span() >= reach {
                let days = reach / 86400;
                let mode = self.mode.name();
                match self.hist_oldest {
                    Some(o) => {
                        let since = sys::fmt_local(o);
                        self.set_zoom_status(format_args!("history starts {} ({days}d): {mode} shows all of it", since.get(..10).unwrap_or("")));
                    }
                    None => self.set_zoom_status(format_args!("history is kept {days}d: {mode} shows all of it")),
                }
                return;
            }
        }
        let next = self.mode.step(dir);
        if next != self.mode {
            self.hover = None;
            self.clear_zoom_notice();
        }
        if next == Mode::Live {
            self.leave_zoom();
            return;
        }
        self.mode = next;
        self.window_changed();
    }

    /// How far back the window may end: its start at the oldest data (else
    /// the longest retention); further back there is never data.
    fn max_offset(&self) -> i64 {
        (self.history_reach() - self.mode.span()).max(0)
    }

    /// Show `mode` with `t` in the middle of the window, as far as the
    /// history and the present allow.
    fn zoom_about(&mut self, mode: Mode, t: i64) {
        self.mode = mode;
        self.offset = sys::now().saturating_sub(t).saturating_sub(mode.span() / 2).clamp(0, self.max_offset());
        self.hover = None;
        self.clear_zoom_notice();
        self.window_changed();
    }

    /// The time under the crosshair of a zoomed graph.
    fn hover_time(&self) -> Option<i64> {
        let hv = self.hover.filter(|_| self.zoomed())?;
        // a process's own history is never zoomed
        if matches!(hv.kind, GraphKind::ProcHist(_)) {
            return None;
        }
        let w = self.graphs.items.iter().find(|g| g.kind == hv.kind)?.w as i64;
        let span = (self.z.end - self.z.start).max(0);
        Some(self.z.start + span * (2 * hv.col as i64 + 1) / (2 * w.max(1)))
    }

    /// Zoom in one level on the time under the crosshair (at 1 hour: centre
    /// on it). False without one.
    pub(super) fn zoom_to_hover(&mut self) -> bool {
        let Some(t) = self.hover_time() else { return false };
        let mode = if self.mode == Mode::H1 { Mode::H1 } else { self.mode.step(-1) };
        self.zoom_about(mode, t);
        true
    }

    /// A key while the go-to-time prompt is open.
    pub(super) fn goto_key(&mut self, k: u8) {
        let Some(text) = self.goto.as_mut() else { return };
        match k {
            8 | 127 => {
                text.pop();
            }
            b'\r' | b'\n' => self.goto_enter(),
            3 => self.quit = true,
            0x20..=0x7e if text.len() < GOTO_MAX => text.push(k as char),
            _ => {}
        }
    }

    /// Enter in the prompt: show that time, or say what is wrong and keep
    /// the text.
    fn goto_enter(&mut self) {
        let Some(text) = self.goto.clone() else { return };
        if text.trim().is_empty() {
            self.goto = None;
            return;
        }
        let now = sys::now();
        let at @ (t, day) = match parse_at(&text) {
            Ok(at) => at,
            Err(e) => return self.set_zoom_status(format_args!("{e}")),
        };
        if self.history_reach() < now - t - if day { 86400 } else { 0 } {
            let oldest = sys::fmt_local(now - self.history_reach());
            self.set_zoom_status(format_args!("no history at {text}: it starts {oldest}"));
            return;
        }
        self.goto = None;
        self.show_at(at, false);
    }

    /// Show a time `parse_at` read, in the middle of the window: a day as a
    /// day (or, to `keep` the zoom level, in that), a time in the level
    /// shown, from live 1 hour.
    pub(super) fn show_at(&mut self, (t, day): (i64, bool), keep: bool) {
        let mode = match self.mode {
            Mode::Live if !day => Mode::H1,
            m if !day || keep && m != Mode::Live => m,
            _ => Mode::D1,
        };
        self.zoom_about(mode, if day { t + 43200 } else { t });
    }

    pub(super) fn scroll(&mut self, dir: i64) {
        if self.mode == Mode::Live {
            if dir > 0 {
                self.mode = Mode::H1;
                self.offset = 0;
                self.hover = None;
                self.window_changed();
                self.clear_zoom_notice();
            }
            return;
        }
        let next_off = self.offset.saturating_add(self.mode.span() / 2 * dir).clamp(0, self.max_offset());
        if next_off != self.offset {
            self.hover = None;
            self.clear_zoom_notice();
        }
        if next_off == self.offset {
            self.z_dirty = true; // the same window, up to date
            return;
        }
        self.offset = next_off;
        self.window_changed();
    }
}

/// The longest text the go-to prompt takes.
const GOTO_MAX: usize = 24;

/// The time the go-to prompt and `--at` name (and whether it is a whole
/// day), or what is wrong with it.
pub fn parse_at(text: &str) -> Result<(i64, bool), String> {
    let now = sys::now();
    match parse_goto(text.trim(), &crate::tz::Zone::Local, now) {
        None => Err(format!("not a time: {text}")),
        Some((t, _)) if t > now => Err(format!("{text} is still to come")),
        Some(at) => Ok(at),
    }
}

/// What the go-to prompt takes: a date ("2026-12-01", true: the whole day)
/// with or without a time, a time today ("14:05"; yesterday's when that is
/// still to come), or how long ago ("3h", "2d").
fn parse_goto(s: &str, z: &crate::tz::Zone, now: i64) -> Option<(i64, bool)> {
    if let Some(t) = z.parse_local(s) {
        return Some((t, s.len() == 10));
    }
    if s.as_bytes().last().is_some_and(u8::is_ascii_alphabetic) {
        return sys::parse_duration(s).map(|d| (now.saturating_sub(d), false));
    }
    let at = |day: i64| {
        let d = z.civil(day);
        z.parse_local(&format!("{:04}-{:02}-{:02} {s:0>5}", d.year, d.mon, d.mday))
    };
    let t = at(now)?;
    Some((if t > now { at(z.day_start_add(now, -1))? } else { t }, false))
}

#[test]
fn the_go_to_prompt_reads_dates_times_and_ages() {
    let z = crate::tz::Zone::Fixed(3600);
    let now = z.parse_local("2026-12-16 12:00").unwrap();
    let t = |s: &str| z.parse_local(s).unwrap();
    for (text, want) in [
        ("2026-12-01", (t("2026-12-01"), true)),
        ("2026-12-01 08:30", (t("2026-12-01 08:30"), false)),
        ("2026-12-01T08:30:10", (t("2026-12-01 08:30:10"), false)),
        ("11:59", (t("2026-12-16 11:59"), false)),
        ("8:05", (t("2026-12-16 08:05"), false)),
        ("23:10", (t("2026-12-15 23:10"), false)),
        ("3h", (now - 3 * 3600, false)),
        ("2d", (now - 2 * 86400, false)),
    ] {
        assert_eq!(parse_goto(text, &z, now), Some(want), "{text}");
    }
    for bad in ["", "x", "2026-13-01", "25:00", "12", "-3h", "12:00 pm", "2026-12-01 8", "99999999999999999999d"] {
        assert_eq!(parse_goto(bad, &z, now), None, "{bad}");
    }
}

#[test]
fn mark_columns_and_mark_at_match_naive_across_4096_marks_and_edges() {
    use crate::proto::marks::{Mark, MarkKind};

    fn naive_mark_at<'a>(st: &'a State, col: usize, w: usize) -> Option<&'a proto::marks::Mark> {
        let span = st.z.end.saturating_sub(st.z.start);
        if !st.zoomed() || span <= 0 || w == 0 {
            return None;
        }
        let col_of = |t: i64| t.checked_sub(st.z.start).filter(|d| (0..span).contains(d)).map(|d| (d as i128 * w as i128 / span as i128) as usize);
        st.marks.iter().filter(|m| col_of(m.t) == Some(col)).max_by_key(|m| (m.kind == proto::marks::MarkKind::Note, m.t))
    }

    let cfg = crate::config::Config::default();
    let mut st = State::new(&cfg);
    st.mode = Mode::W1;
    st.z.n = 100;
    st.z.start = 1_700_000_000;
    let span = 7 * 86400i64;
    st.z.end = st.z.start + span;

    // 4,096 marks including ties on identical timestamps, Notes vs Start/Stop,
    // out-of-window boundaries (before start, at start, at end-1, at end), given unsorted.
    let mut marks = Vec::with_capacity(4096);
    marks.push(Mark::new(st.z.start - 10, MarkKind::Note).with_text("before"));
    marks.push(Mark::new(st.z.end, MarkKind::Note).with_text("at_end"));
    marks.push(Mark::new(st.z.start, MarkKind::Start).with_text("at_start_daemon"));
    marks.push(Mark::new(st.z.start, MarkKind::Note).with_text("at_start_note_1"));
    marks.push(Mark::new(st.z.start, MarkKind::Note).with_text("at_start_note_2"));
    marks.push(Mark::new(st.z.end - 1, MarkKind::Start).with_text("last_sec"));
    for i in 0..4090usize {
        let idx = (i * 1009) % 4090; // scrambled arrival order
        let t = st.z.start + (idx as i64 * span / 4090);
        let kind = if idx % 17 == 0 { MarkKind::Note } else { MarkKind::Start };
        marks.push(Mark::new(t, kind).with_text(&format!("m{idx}")));
    }
    st.set_marks(marks);
    assert!(st.marks.is_sorted_by_key(|m| m.t));

    for w in [1usize, 17, 80, 238, 400] {
        let cols = st.mark_columns(w);
        assert_eq!(cols.len(), w);
        for (col, slot) in cols.iter().enumerate() {
            let want = naive_mark_at(&st, col, w).map(|m| (&m.kind, m.t, m.text.as_str()));
            let got_col = slot.map(|nz| &st.marks[nz.get() - 1]).map(|m| (&m.kind, m.t, m.text.as_str()));
            let got_at = st.mark_at(col, w).map(|m| (&m.kind, m.t, m.text.as_str()));
            assert_eq!(got_col, want, "mark_columns mismatch at w={w} col={col}");
            assert_eq!(got_at, want, "mark_at mismatch at w={w} col={col}");
        }
        assert!(st.mark_at(w, w).is_none(), "out-of-bounds col must be None");
    }
    // Tie at z.start (at w=400, col 0 covers < 1512s so m17 falls in col 1):
    // m0 (idx=0, Note at z.start pushed after at_start_note_2) wins the exact-timestamp tie.
    assert_eq!(st.mark_at(0, 400).map(|m| m.text.as_str()), Some("m0"));

    // Narrow span where w > span (many empty column buckets).
    st.z.end = st.z.start + 10;
    st.set_marks(vec![Mark::new(st.z.start + 2, MarkKind::Start).with_text("s2"), Mark::new(st.z.start + 7, MarkKind::Note).with_text("n7")]);
    let cols = st.mark_columns(50);
    for (col, slot) in cols.iter().enumerate() {
        let want = naive_mark_at(&st, col, 50).map(|m| m.text.as_str());
        assert_eq!(slot.map(|nz| st.marks[nz.get() - 1].text.as_str()), want, "w>span col={col}");
        assert_eq!(st.mark_at(col, 50).map(|m| m.text.as_str()), want, "w>span mark_at col={col}");
    }

    // Zero span, zero width, empty marks, and Live mode all return empty/None.
    assert!(st.mark_columns(0).is_empty());
    assert!(st.mark_at(0, 0).is_none());
    st.z.end = st.z.start;
    assert!(st.mark_columns(80).is_empty());
    assert!(st.mark_at(0, 80).is_none());
    st.z.end = st.z.start + 100;
    st.mode = Mode::Live;
    assert!(st.mark_columns(80).is_empty());
    assert!(st.mark_at(0, 80).is_none());
}

#[test]
fn zoom_gates_top_procs_when_proc_panel_hidden_and_fetches_on_unhide() {
    use std::io::Read as _;
    let cfg = crate::config::Config::default();
    let mut st = State::new(&cfg);
    st.scr_w = 120;
    st.scr_h = 40;
    st.info.set(b"host=h\nos=linux\ncores=4\nprocs=cpu,mem\ncaps=marks,top-procs\n");
    st.dir.set_all([("cpu", 10)].into_iter());
    st.tracks.sync(&st.dir.names);
    st.hist_asked = true;

    let (a, mut b) = sys::LocalStream::pair().unwrap();
    st.conn = Some(Conn::new(proto::Stream::Local(a)));
    b.set_read_timeout(Some(std::time::Duration::from_millis(50))).unwrap();

    // Hide BOX_PROCS (`6`) before zooming: refresh_zoom must NOT send 'j' (TOP_PROCS).
    assert!(st.toggle_panel(btop::BOX_PROCS));
    assert!(!st.wants_top_procs());
    st.mode = Mode::H1;
    st.refresh_zoom(120);

    let mut wire = Vec::new();
    let mut tmp = [0u8; 4096];
    while let Ok(n) = b.read(&mut tmp) {
        if n == 0 {
            break;
        }
        wire.extend_from_slice(&tmp[..n]);
    }
    let mut types = Vec::new();
    let mut pos = 0;
    while pos + 5 <= wire.len() {
        let flen = u32::from_le_bytes(wire[pos..pos + 4].try_into().unwrap()) as usize;
        types.push(wire[pos + 4]);
        pos += 4 + flen;
    }
    assert!(types.contains(&proto::req::QUERY), "expected QUERY frame, got {types:?}");
    assert!(!types.contains(&proto::req::TOP_PROCS), "TOP_PROCS must be skipped when BOX_PROCS is hidden: {types:?}");
    assert!(!st.top_hist_asked);

    // Unhiding BOX_PROCS (`6`) triggers an on-demand TOP_PROCS fetch immediately.
    assert!(st.toggle_panel(btop::BOX_PROCS));
    assert!(st.top_hist_asked && st.top_hist_out == 1);
    let n = b.read(&mut tmp).unwrap();
    assert!(n >= 5 && tmp[4] == proto::req::TOP_PROCS, "unhiding BOX_PROCS must send TOP_PROCS");
}

#[test]
fn leave_zoom_releases_zoom_buffers_and_oversized_frame_buf() {
    let cfg = crate::config::Config::default();
    let mut st = State::new(&cfg);
    st.dir.set_all([("cpu", 10), ("c.0", 10), ("c.1", 10)].into_iter());
    st.tracks.sync(&st.dir.names);
    st.mode = Mode::D1;
    st.z.n = 200;
    for zv in &mut st.tracks.z {
        zv.resize(200, 1.0);
    }
    st.top_hist.push(proto::top_procs::TopSnapshot::new(1_700_000_000, vec![proto::top_procs::TopProc::new(1, "u", "p")]));
    st.marks = proto::marks::parse(b"t=1700000000\n\n1700000000\tnote\tm\n").unwrap().marks;
    st.frame_buf = Vec::with_capacity(512 * 1024);

    st.leave_zoom();
    assert_eq!((st.mode, st.offset, st.z.n), (Mode::Live, 0, 0));
    assert!(st.tracks.z.iter().all(|v| v.capacity() == 0), "tracks.z capacity must be released");
    assert_eq!(st.top_hist.capacity(), 0);
    assert_eq!(st.marks.capacity(), 0);
    assert!(st.frame_buf.capacity() <= 64 * 1024);
}

#[test]
fn rapid_zoom_changes_keep_top_hist_out_loading_until_latest_reply() {
    let cfg = crate::config::Config::default();
    let mut st = State::new(&cfg);
    st.scr_w = 120;
    st.scr_h = 40;
    st.info.set(b"host=h\nos=linux\ncores=4\nprocs=cpu,mem\ncaps=marks,top-procs\n");
    st.dir.set_all([("cpu", 10)].into_iter());
    let (a, _b) = sys::LocalStream::pair().unwrap();
    st.conn = Some(Conn::new(proto::Stream::Local(a)));
    st.mode = Mode::H1;
    st.refresh_zoom(120);
    assert_eq!(st.top_hist_out, 1);
    st.mode = Mode::D1;
    st.refresh_zoom(120);
    assert_eq!(st.top_hist_out, 2);
    // First (stale) reply arrives empty -> second request is still in flight.
    st.set_top_hist(Vec::new());
    assert_eq!(st.top_hist_out, 1);
    // Second reply arrives -> counter reaches 0.
    st.set_top_hist(Vec::new());
    assert_eq!(st.top_hist_out, 0);
}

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
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) tier: String,
}

impl Default for Zoom {
    fn default() -> Self {
        let v = || vec![f32::NAN; ZMAX];
        Zoom { n: 0, cpu: v(), gpu: [v(), v(), v(), v()], watts: v(), ram: v(), rx: v(), tx: v(), kwh: 0.0, start: 0, end: 0, tier: String::new() }
    }
}

impl<'c> State<'c> {
    pub(super) fn refresh_zoom(&mut self, scr_w: usize) {
        self.z_dirty = false;
        self.z_last_ns = sys::mono_ns();
        if self.conn.is_none() {
            self.z.n = 0;
            self.set_zoom_status(format_args!("history needs the daemon (bedside daemon)"));
            return;
        }
        // the first time zoomed on this connection: how far back the
        // daemon's history goes (its oldest chunk), for the zoom levels
        // and the window's label. Not while the history fill-in waits for
        // its answer: an older daemon answers `E`, which would end it.
        if !self.hist_asked && self.prefill.is_none() {
            self.hist_asked = true;
            let mut b = Vec::new();
            proto::changes::request_frame(&mut b, &proto::changes::Cursor::NONE);
            if let Some(cn) = self.conn.as_mut() {
                let _ = cn.send(&b);
            }
        }
        let span = self.mode.span();
        let end = sys::now() - self.offset;
        // braille graphs show two samples per cell
        let want = 2 * scr_w;
        let nb = want.clamp(8, ZMAX) as i64;
        let step = (span / nb).max(1) as u32;
        let mut b = Vec::new();
        proto::query_frame(&mut b, end - span, end, step, &self.graph_names());
        // the answer arrives through drain_frames -> on_result
        if let Some(cn) = self.conn.as_mut() {
            let _ = cn.send(&b);
        }
    }

    pub(super) fn on_result(&mut self, payload: &[u8]) {
        let Ok(f) = proto::decode_history(payload) else { return };
        let mut z = std::mem::take(&mut self.z);
        let n = (f.nb as usize).min(ZMAX);
        z.n = n;
        z.start = f.start;
        z.end = f.start.saturating_add((f.nb as i64).saturating_mul(f.step as i64));
        z.tier.clear();
        z.tier.push_str(&f.tier);
        let to = |x: Option<f64>| x.map_or(f32::NAN, |v| v as f32);
        let mut kwh = 0.0;
        for i in 0..n {
            let d = self.derive(&f.at(i));
            z.cpu[i] = to(d.cpu);
            for g in 0..MAX_GPUS {
                z.gpu[g][i] = to(d.gpu[g]);
            }
            z.watts[i] = to(d.watts);
            z.ram[i] = to(d.ram);
            z.rx[i] = to(d.rx);
            z.tx[i] = to(d.tx);
            if let Some(w) = d.watts {
                kwh += w * f.step as f64 / 3.6e6;
            }
        }
        z.kwh = kwh;
        self.z = z;
        for (name, zv) in self.tracks.names.iter().zip(self.tracks.z.iter_mut()) {
            zv.clear();
            let Some(sr) = f.find(name) else { continue };
            zv.extend((0..n).map(|i| to(sr.avg(i))));
        }
    }

    pub(super) fn zoomed(&self) -> bool {
        self.mode != Mode::Live && self.z.n > 0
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
            return (sys::now() - o).max(0);
        }
        self.retention_reach()
    }

    /// The longest retention (the 15m tier: 10 years by default, up to 50
    /// when the daemon's storage planner has room for it: its `store.*`
    /// info): beyond it there is never data.
    fn retention_reach(&self) -> i64 {
        let t = &self.cfg.tiers;
        let reported = ["raw", "1m", "15m"]
            .iter()
            .filter_map(|n| self.info.get(&format!("store.{n}")).and_then(crate::budget::parse_info))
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
        self.mode = next;
        if self.mode == Mode::Live {
            self.offset = 0;
        }
        self.z_dirty = true;
    }

    pub(super) fn scroll(&mut self, dir: i64) {
        if self.mode == Mode::Live {
            if dir > 0 {
                self.mode = Mode::H1;
                self.offset = 0;
                self.hover = None;
                self.z_dirty = true;
                self.clear_zoom_notice();
            }
            return;
        }
        // no further back than the window's start reaching the oldest data
        // (else the longest retention): further back there is never data
        let oldest = (self.history_reach() - self.mode.span()).max(0);
        let next_off = self.offset.saturating_add(self.mode.span() / 2 * dir).clamp(0, oldest);
        if next_off != self.offset {
            self.hover = None;
            self.clear_zoom_notice();
        }
        self.offset = next_off;
        self.z_dirty = true;
    }
}

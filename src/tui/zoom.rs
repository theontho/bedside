//! History zoom: levels, the bucketed history and its queries, scrollback.

use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Live,
    H1,
    D1,
    W1,
    Mo1,
}

impl Mode {
    pub(super) const ALL: [Mode; 5] = [Mode::Live, Mode::H1, Mode::D1, Mode::W1, Mode::Mo1];
    fn span(self) -> i64 {
        [0, 3600, 86400, 7 * 86400, 30 * 86400][self as usize]
    }
    pub(super) fn name(self) -> &'static str {
        ["live", "1h", "1d", "1w", "1mo"][self as usize]
    }
    pub(super) fn step(self, d: i32) -> Mode {
        Mode::ALL[(self as i32 + d).clamp(0, 4) as usize]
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
    pub(super) fn refresh_zoom(&mut self, width: usize, scr_w: usize) {
        self.z_dirty = false;
        self.z_last_ns = sys::mono_ns();
        if self.conn.is_none() {
            self.z.n = 0;
            self.set_status(format_args!("history needs the daemon (bedside daemon)"));
            return;
        }
        let span = self.mode.span();
        let end = sys::now() - self.offset;
        // braille graphs show two samples per cell
        let want = if self.style == ViewStyle::Btop { 2 * scr_w } else { width };
        let nb = want.clamp(8, ZMAX) as i64;
        let step = (span / nb).max(1) as u32;
        let mut b = Vec::new();
        proto::encode_query(&mut b, end - span, end, step, &self.graph_names());
        // the answer arrives through drain_frames -> on_result
        if let Some(cn) = self.conn.as_mut() {
            let _ = cn.send(&b);
        }
    }

    pub(super) fn on_result(&mut self, ty: u8, payload: &[u8]) {
        let Ok(f) = proto::decode_any(ty, payload) else { return };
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

    pub(super) fn zoom(&mut self, dir: i32) {
        self.mode = self.mode.step(dir);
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
                self.z_dirty = true;
            }
            return;
        }
        // no further back than the longest retention (the 15m tier: 10 years
        // by default): beyond it there is never data
        let t = &self.cfg.tiers;
        let oldest = t.m15.retention.max(t.m1.retention).max(t.raw.retention).max(0);
        self.offset = self.offset.saturating_add(self.mode.span() / 2 * dir).clamp(0, oldest);
        self.z_dirty = true;
    }
}

//! Drawing pieces shared by the boxes (and the panels and fleet views):
//! theme colours, the region writer `Reg`, frames, border tags, graph
//! sources, rate and size formatting, meters.

use super::*;

pub(crate) fn st_(k: Ink) -> Style {
    Style::ink(k)
}

/// Default fg/bg are painted with main_fg/main_bg after the frame is drawn,
/// so `PLAIN` is the theme's main text colour.
pub(crate) const PLAIN: Style = Style::PLAIN;

pub(super) const BOLD: Style = Style::BOLD;

/// The battery tag's symbol: full on AC, charging, or discharging.
pub(crate) fn batt_sym(pct: f64, charging: bool) -> &'static str {
    if pct >= 99.5 && charging {
        "■"
    } else if charging {
        "▲"
    } else {
        "▼"
    }
}

/// Why an NVIDIA GPU runs slower (`{gpu}.thr` reason bits), if it does.
pub(crate) fn gpu_throttle(thr: Option<f64>) -> Option<&'static str> {
    let thr = thr.map_or(0, |v| v.max(0.0) as u32);
    if thr & 0x60 != 0 {
        Some("thermal throttle")
    } else if thr & 0x4 != 0 {
        Some("power cap")
    } else {
        None
    }
}

/// "42%" (no decimals), or `none` without a value.
pub(crate) fn pct_txt(p: Option<f64>, none: &str) -> crate::tui::SBuf<8> {
    match p {
        Some(p) => sf!(8, "{p:.0}%"),
        None => sf!(8, "{none}"),
    }
}

pub(super) fn blend(a: Ink, b: Ink) -> Ink {
    let (a, b) = (a.rgb8(), b.rgb8());
    Ink::rgb(((a.0 as u16 + b.0 as u16) / 2) as u8, ((a.1 as u16 + b.1 as u16) / 2) as u8, ((a.2 as u16 + b.2 as u16) / 2) as u8)
}

/// What drawing needs besides the screen and the data: the palette and
/// options in use (borrowed from the frame's copy), and how boxes are drawn.
/// The view being drawn makes it once per frame and passes it down; `Reg`
/// carries it into the boxes' rows.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ctx<'a> {
    pub th: &'a btheme::Theme,
    pub o: &'a btheme::Opts,
    /// Narrow / phone terminals (under 64 columns) in the btop host view:
    /// boxes keep only their top rule with its tags; no sides or bottom, so
    /// the content gets the full edge-to-edge width and one more row per box.
    pub bare: bool,
    /// Screenshot privacy (`State::privacy`): 1 hides host names and
    /// addresses; 2 also hides hardware and OS identity.
    pub privacy: u8,
    /// the numbers of those labels, kept while the TUI runs
    pub anon: &'a crate::tui::anon::Anon,
}

pub const BARE_BELOW: usize = 64;

impl Ctx<'static> {
    /// btop's default palette and options, not bare (tests).
    #[cfg(test)]
    pub const DEFAULT: Ctx<'static> = Ctx { th: &btheme::DEFAULT_THEME, o: &btheme::Opts::DEFAULT, bare: false, privacy: 0, anon: &crate::tui::anon::SHARED };
}

impl<'a> Ctx<'a> {
    pub fn new(th: &'a btheme::Theme, o: &'a btheme::Opts, privacy: u8, anon: &'a crate::tui::anon::Anon) -> Self {
        Ctx { th, o, bare: false, privacy, anon }
    }

    /// A program's name as this privacy level shows it (`args`: its
    /// command line, which says where it was started from).
    pub fn program<'s>(&self, name: &'s str, args: &str) -> std::borrow::Cow<'s, str> {
        self.anon.program(self.privacy, name, args)
    }

    /// A process cgroup/unit label as this privacy level shows it.
    pub fn cgroup<'s>(&self, label: &'s str) -> std::borrow::Cow<'s, str> {
        self.anon.cgroup(self.privacy, label)
    }

    /// A message with the paths in home directories hidden at privacy 1
    /// and above.
    pub fn scrub<'s>(&self, text: &'s str) -> std::borrow::Cow<'s, str> {
        self.anon.scrub(self.privacy, text)
    }

    /// A region of the screen to draw in with this context.
    pub fn reg(&'a self, r: Rect) -> Reg<'a> {
        Reg { r, cx: self }
    }

    pub fn title_st(&self) -> Style {
        Style { fg: self.th.title, bold: true, ..PLAIN }
    }

    pub fn hi_st(&self) -> Style {
        Style { fg: self.th.hi_fg, bold: true, ..PLAIN }
    }

    pub fn gtext(&self) -> Style {
        st_(self.th.graph_text)
    }

    pub fn div_st(&self) -> Style {
        st_(self.th.div_line)
    }

    pub fn inactive(&self) -> Style {
        st_(self.th.inactive_fg)
    }

    pub fn warn_st(&self) -> Style {
        st_(self.th.available.e)
    }

    /// Number coloured by value on the cpu gradient (btop colours percentages so).
    pub fn pct_style(&self, p: Option<f64>) -> Style {
        match p {
            Some(v) => st_(self.th.cpu.at(v / 100.0)),
            None => self.inactive(),
        }
    }

    pub fn temp_style(&self, c: f64) -> Style {
        st_(self.th.temp.at(c / 100.0))
    }

    /// The power box has no btop theme key: a blend of mem_box and proc_box.
    pub fn pwr_box_ink(&self) -> Ink {
        blend(self.th.mem_box, self.th.proc_box)
    }

    /// The theme's background, or the terminal's own with theme_background off.
    pub fn bg_ink(&self) -> Ink {
        if self.o.background { self.th.main_bg } else { Ink::Default }
    }

    /// Compact size, in SI units when `base_10_sizes`.
    pub fn human(&self, n: f64, suffix: &str) -> crate::tui::SBuf<24> {
        crate::tui::human_in(self.o.base_10_sizes, n, suffix)
    }

    /// A size given in MiB.
    pub fn mib(&self, v: f64) -> crate::tui::SBuf<24> {
        self.human(v * 1048576.0, "")
    }

    /// A temperature in °C, shown in the `temp_scale` chosen.
    pub fn temp(&self, c: f64) -> crate::tui::SBuf<16> {
        crate::tui::fmt_temp(c, self.o.temp_scale)
    }

    /// A byte rate in the units `base_10_sizes` picks.
    pub fn rate(&self, bps: f64) -> crate::tui::SBuf<24> {
        rate_str(bps, self.o.base_10_sizes)
    }

    /// Graph scale for a byte rate in the units `base_10_sizes` picks.
    pub fn nice_rate(&self, max: f64) -> f64 {
        nice_rate(max, self.o.base_10_sizes)
    }
}

/// Fill default colours with the theme's: main_fg for text, main_bg for the
/// background when theme_background is on. `State::draw` does this once
/// per frame, after every overlay; the views themselves do not.
pub(crate) fn paint_theme(cx: &Ctx, s: &mut Screen) {
    paint_theme_cells(cx, &mut s.back);
}

fn paint_theme_cells(cx: &Ctx, cells: &mut [crate::tui::term::Cell]) {
    let th = cx.th;
    let paint_bg = cx.o.background && !th.main_bg.is_default();
    let paint_fg = !th.main_fg.is_default();
    if !paint_fg && !paint_bg {
        return;
    }
    for c in cells {
        if paint_fg && c.st.fg.is_default() {
            c.st.fg = th.main_fg;
        }
        if paint_bg && c.st.bg.is_default() {
            c.st.bg = th.main_bg;
        }
    }
}

/// Writes clipped to a rectangle; a write that starts outside it counts in
/// Screen::clipped (layout tests require none).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reg<'a> {
    pub r: Rect,
    pub cx: &'a Ctx<'a>,
}

impl<'a> Reg<'a> {
    pub fn put(self, s: &mut Screen, x: usize, y: usize, ch: char, sty: Style) {
        if x >= self.r.w || y >= self.r.h {
            s.clipped += 1;
            return;
        }
        s.put(self.r.x + x, self.r.y + y, ch, sty);
    }
    /// Text at (x, y), cut at the region's right edge; returns cells used.
    pub fn text(self, s: &mut Screen, x: usize, y: usize, str: &str, sty: Style) -> usize {
        if str.is_empty() {
            return 0;
        }
        if x >= self.r.w || y >= self.r.h {
            s.clipped += 1;
            return 0;
        }
        s.text(self.r.x + x, self.r.y + y, str, sty, self.r.w - x)
    }
    /// Right-aligned text ending at column `end` (exclusive).
    pub fn text_r(self, s: &mut Screen, end: usize, y: usize, str: &str, sty: Style) {
        let n = ulen(str);
        if n > end {
            return;
        }
        self.text(s, end - n, y, str, sty);
    }
    /// Text in the middle of the region (a loading or waiting message).
    pub fn text_mid(self, s: &mut Screen, str: &str, sty: Style) {
        let m = cut(str, self.r.w);
        self.text(s, (self.r.w - ulen(m)) / 2, self.r.h / 2, m, sty);
    }
    pub fn sub(self, x: usize, y: usize, w: usize, h: usize) -> Reg<'a> {
        let cx = x.min(self.r.w);
        let cy = y.min(self.r.h);
        Reg { r: Rect { x: self.r.x + cx, y: self.r.y + cy, w: w.min(self.r.w - cx), h: h.min(self.r.h - cy) }, cx: self.cx }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn graph_at(self, s: &mut Screen, x: usize, y: usize, w: usize, h: usize, src: &dyn Src, mut o: graph::Opts) {
        if w == 0 || h == 0 {
            return;
        }
        if x + w > self.r.w || y + h > self.r.h {
            s.clipped += 1;
            return;
        }
        o.symbol = self.cx.o.graph_symbol;
        graph::draw(s, self.r.x + x, self.r.y + y, w, h, src, o);
    }
    pub(super) fn meter_at(self, s: &mut Screen, x: usize, y: usize, w: usize, pct: Option<f64>) {
        self.meter_g(s, x, y, w, pct, self.cx.th.cpu);
    }
    #[allow(clippy::too_many_arguments)]
    pub fn meter_g(self, s: &mut Screen, x: usize, y: usize, w: usize, pct: Option<f64>, grad: Grad) {
        if w == 0 {
            return;
        }
        if x + w > self.r.w || y >= self.r.h {
            s.clipped += 1;
            return;
        }
        graph::meter(s, self.r.x + x, self.r.y + y, w, pct, graph::MeterOpts { grad, empty: self.cx.th.meter_bg, reverse: false });
    }
}

/// Box frame in `col` (rounded corners unless btop.conf says otherwise).
pub(crate) fn frame(cx: &Ctx, s: &mut Screen, r: Rect, col: Ink) {
    let g = cx.reg(r);
    if r.w < 2 || r.h < 2 {
        return;
    }
    let b = st_(col);
    if cx.bare {
        for x in 0..r.w {
            g.put(s, x, 0, '─', b);
        }
        return;
    }
    let rd = cx.o.rounded;
    g.put(s, 0, 0, if rd { '╭' } else { '┌' }, b);
    g.put(s, r.w - 1, 0, if rd { '╮' } else { '┐' }, b);
    g.put(s, 0, r.h - 1, if rd { '╰' } else { '└' }, b);
    g.put(s, r.w - 1, r.h - 1, if rd { '╯' } else { '┘' }, b);
    for x in 1..r.w - 1 {
        g.put(s, x, 0, '─', b);
        g.put(s, x, r.h - 1, '─', b);
    }
    for y in 1..r.h - 1 {
        g.put(s, 0, y, '│', b);
        g.put(s, r.w - 1, y, '│', b);
    }
}

/// btop's box: frame plus "─┐¹cpu┌─" (superscript highlighted, title bold);
/// returns the inner region.
pub(crate) fn box_<'a>(cx: &'a Ctx<'a>, s: &mut Screen, r: Rect, col: Ink, num: usize, title: &str) -> Reg<'a> {
    let g = cx.reg(r);
    if r.w < 4 || r.h < 2 {
        return g.sub(0, 0, 0, 0);
    }
    frame(cx, s, r, col);
    if let Some(&sup) = BOX_SUP.get(num) {
        tag(cx, s, r, 2, 0, col, &[(sup, cx.hi_st()), (title, cx.title_st())], false);
    } else {
        tag(cx, s, r, 2, 0, col, &[(title, cx.title_st())], false);
    }
    if cx.bare {
        return g.sub(0, 1, r.w, r.h - 1);
    }
    g.sub(1, 1, r.w - 2, r.h - 2)
}

/// A piece of a border tag: text and its style.
pub(crate) type Seg<'a> = (&'a str, Style);

pub(crate) fn tag_width(segs: &[Seg]) -> usize {
    2 + segs.iter().map(|(t, _)| ulen(t)).sum::<usize>()
}

/// "┐text┌" set into the top border (or "┘text└" into the bottom one) of r
/// at column x; skipped when it does not fit. Returns its width (0 if not).
#[allow(clippy::too_many_arguments)]
pub(crate) fn tag(cx: &Ctx, s: &mut Screen, r: Rect, x: usize, y: usize, col: Ink, segs: &[Seg], bottom: bool) -> usize {
    let w = tag_width(segs);
    if x < 1 || x + w + 1 > r.w || w == 2 {
        return 0;
    }
    let g = cx.reg(r);
    g.put(s, x, y, if bottom { '┘' } else { '┐' }, st_(col));
    let mut cx = x + 1;
    for &(t, sty) in segs {
        cx += g.text(s, cx, y, t, sty);
    }
    g.put(s, cx, y, if bottom { '└' } else { '┌' }, st_(col));
    w
}

/// A tag right-aligned to end before column `end`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn tag_r(cx: &Ctx, s: &mut Screen, r: Rect, end: usize, y: usize, col: Ink, segs: &[Seg], bottom: bool) -> usize {
    let w = tag_width(segs);
    if end < w + 1 {
        return 0;
    }
    tag(cx, s, r, end - w, y, col, segs, bottom)
}

/// Text set into a border row of `r` at column x (skipped if it won't fit).
pub(super) fn border_text(cx: &Ctx, s: &mut Screen, r: Rect, x: usize, y: usize, str: &str, sty: Style) {
    let n = ulen(str);
    if x < 1 || x + n + 1 > r.w {
        return;
    }
    cx.reg(r).text(s, x, y, str, sty);
}

/// A graph source: the live ring, or zoom buckets resampled to the graph
/// width so every graph spans the whole zoom window.
#[derive(Clone, Copy)]
pub(crate) enum BSrc<'a> {
    Hist(&'a Hist),
    Zoom(&'a [f32]),
    None,
}

impl Src for BSrc<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        match *self {
            BSrc::Hist(h) => h.at(n, i),
            BSrc::Zoom(z) => {
                if z.is_empty() || n == 0 {
                    return None;
                }
                let lo = i * z.len() / n;
                let hi = (lo + 1).max((i + 1) * z.len() / n);
                z[lo..hi.min(z.len())].iter().filter(|x| !x.is_nan()).fold(None, |m: Option<f32>, &x| Some(m.map_or(x, |y| x.max(y))))
            }
            BSrc::None => None,
        }
    }
    fn zoom_at(&self, bucket: usize) -> Option<f32> {
        match *self {
            BSrc::Zoom(z) => z.get(bucket).copied().filter(|x| !x.is_nan()),
            BSrc::Hist(_) | BSrc::None => None,
        }
    }
    fn max(&self, n: usize) -> f32 {
        (0..n).filter_map(|i| self.at(n, i)).fold(0.0, f32::max)
    }
}

/// Max over several sources (a filesystem on several disks or multiple GPUs),
/// storing up to 8 inline and any overflow in a Vec (zero allocation for <= 8).
pub(super) struct MaxSrc<'a> {
    srcs: [BSrc<'a>; 8],
    len: usize,
    extra: Vec<BSrc<'a>>,
}

impl Default for MaxSrc<'_> {
    fn default() -> Self {
        MaxSrc { srcs: [BSrc::None; 8], len: 0, extra: Vec::new() }
    }
}

impl<'a> MaxSrc<'a> {
    pub(super) fn push(&mut self, s: BSrc<'a>) {
        if self.len < self.srcs.len() {
            self.srcs[self.len] = s;
            self.len += 1;
        } else {
            self.extra.push(s);
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = BSrc<'a>> + '_ {
        self.srcs[..self.len].iter().copied().chain(self.extra.iter().copied())
    }
}

impl Src for MaxSrc<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        self.iter().filter_map(|s| s.at(n, i)).fold(None, |m: Option<f32>, x| Some(m.map_or(x, |y| x.max(y))))
    }
    fn zoom_at(&self, bucket: usize) -> Option<f32> {
        self.iter().filter_map(|s| s.zoom_at(bucket)).fold(None, |m: Option<f32>, x| Some(m.map_or(x, |y| x.max(y))))
    }
}

/// Sum over several sources (e.g. disk read/write rates across a filesystem's
/// backing devices), storing up to 8 inline and any overflow in a Vec.
pub(super) struct SumSrc<'a> {
    srcs: [BSrc<'a>; 8],
    len: usize,
    extra: Vec<BSrc<'a>>,
}

impl Default for SumSrc<'_> {
    fn default() -> Self {
        SumSrc { srcs: [BSrc::None; 8], len: 0, extra: Vec::new() }
    }
}

impl<'a> SumSrc<'a> {
    pub(super) fn push(&mut self, s: BSrc<'a>) {
        if self.len < self.srcs.len() {
            self.srcs[self.len] = s;
            self.len += 1;
        } else {
            self.extra.push(s);
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = BSrc<'a>> + '_ {
        self.srcs[..self.len].iter().copied().chain(self.extra.iter().copied())
    }
}

impl Src for SumSrc<'_> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        self.iter().filter_map(|s| s.at(n, i)).fold(None, |m: Option<f32>, x| Some(m.map_or(x, |y| y + x)))
    }
    fn zoom_at(&self, bucket: usize) -> Option<f32> {
        self.iter().filter_map(|s| s.zoom_at(bucket)).fold(None, |m: Option<f32>, x| Some(m.map_or(x, |y| y + x)))
    }
}

/// Scale every sample of a `Src` by a constant (e.g. KiB/s -> B/s).
pub(super) struct ScaleSrc<S>(pub(super) S, pub(super) f32);

impl<S: Src> Src for ScaleSrc<S> {
    fn at(&self, n: usize, i: usize) -> Option<f32> {
        self.0.at(n, i).map(|v| v * self.1)
    }
    fn zoom_at(&self, bucket: usize) -> Option<f32> {
        self.0.zoom_at(bucket).map(|v| v * self.1)
    }
    fn max(&self, n: usize) -> f32 {
        self.0.max(n) * self.1
    }
}

pub(super) fn pick<'a>(st: &'a State, h: &'a Hist, z: &'a [f32]) -> BSrc<'a> {
    if st.zoomed() { BSrc::Zoom(z) } else { BSrc::Hist(h) }
}

pub(super) fn track<'a>(st: &'a State, name: &str) -> BSrc<'a> {
    let Some(i) = st.tracks.find(name) else { return BSrc::None };
    if st.zoomed() {
        return BSrc::Zoom(&st.tracks.z[i]);
    }
    BSrc::Hist(&st.tracks.hist[i])
}

/// Byte rate with binary (KiB/s) or SI (kB/s, when `base_10_sizes`) units.
pub fn rate_str(bps: f64, dec: bool) -> crate::tui::SBuf<24> {
    let base = if dec { 1000.0 } else { 1024.0 };
    let units = if dec { ["B/s", "kB/s", "MB/s", "GB/s"] } else { ["B/s", "KiB/s", "MiB/s", "GiB/s"] };
    let mut v = bps;
    let mut i = 0;
    while v >= base && i < units.len() - 1 {
        v /= base;
        i += 1;
    }
    if i == 0 {
        sf!(24, "{v:.0} {}", units[0])
    } else if v < 10.0 {
        sf!(24, "{v:.2} {}", units[i])
    } else if v < 100.0 {
        sf!(24, "{v:.1} {}", units[i])
    } else {
        sf!(24, "{v:.0} {}", units[i])
    }
}

/// Graph scale for a byte rate: 1, 2 or 5 × 10^k of the unit it is shown in.
pub fn nice_rate(max: f64, dec: bool) -> f64 {
    let base = if dec { 1000.0 } else { 1024.0 };
    let mut unit = base;
    while max >= unit * (base * 0.5) && unit < (1u64 << 40) as f64 {
        unit *= base;
    }
    graph::nice_top(max.max(base) / unit) * unit
}

pub(super) fn mbps(bps: f64) -> crate::tui::SBuf<24> {
    let m = bps * 8.0 / 1e6;
    if m < 10.0 {
        sf!(24, "{m:.2} Mbps")
    } else if m < 1000.0 {
        sf!(24, "{m:.1} Mbps")
    } else {
        sf!(24, "{:.2} Gbps", m / 1000.0)
    }
}

pub fn uptime_str(secs: i64) -> crate::tui::SBuf<32> {
    if secs < 0 {
        return sf!(32, "");
    }
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 { sf!(32, "up {d}d {h:02}:{m:02}") } else { sf!(32, "up {h:02}:{m:02}") }
}

/// "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history (top = `top`).
/// Returns the sparkline's `(x, w)` within `g` when one was drawn.
pub(super) fn meter_line(s: &mut Screen, g: Reg, label: &str, pct: Option<f64>, hist: &BSrc, top: f64, right: &str) -> Option<(usize, usize)> {
    let w = g.r.w;
    g.text(s, 0, 0, label, BOLD);
    let lw = ulen(label) + 1;
    let rw = ulen(right);
    let room = w.saturating_sub(lw + 5 + 1 + rw);
    let spark = if !matches!(hist, BSrc::None) && room >= 20 { room / 3 } else { 0 };
    let mw = room.saturating_sub(if spark > 0 { spark + 1 } else { 0 });
    if mw > 0 {
        g.meter_g(s, lw, 0, mw, pct, g.cx.th.used);
    }
    let pt = pct_txt(pct, "n/a");
    g.text_r(s, (lw + mw + 5).min(w), 0, &pt, g.cx.pct_style(pct));
    let spark_rect = if spark > 0 {
        let sx = lw + mw + 6;
        g.graph_at(
            s,
            sx,
            0,
            spark,
            1,
            hist,
            graph::Opts { top, color: ColorBy::Value, grad: g.cx.th.used, baseline: Some(g.cx.th.inactive_fg), ..graph::Opts::default() },
        );
        Some((sx, spark))
    } else {
        None
    };
    // too narrow for it (a ticker under 16 columns): label and % only
    if lw + 6 + rw <= w {
        g.text_r(s, w, 0, right, PLAIN);
    }
    spark_rect
}

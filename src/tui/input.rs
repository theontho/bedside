//! Terminal input and click targets: keys and escape sequences parsed whole
//! (so F2 is not ESC, O, Q), SGR and legacy mouse reports, the clickable
//! areas of the last frame and the footer's hint line.
use super::term::{Screen, Style};
use super::ulen;

/// Bytes kept from a sequence cut at the end of a read.
pub const KEY_PEND_MAX: usize = 32;
/// Bytes per read of the terminal (a burst of wheel reports is ~16 each).
pub const READ_MAX: usize = 1024;
/// Lines a wheel step (or a phone swipe's step) scrolls the host view.
pub const WHEEL_LINES: usize = 3;
/// A lone ESC and the read after it are one sequence within this time.
pub const ESC_JOIN_NS: u64 = 50_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key<'a> {
    Byte(u8),
    /// ESC [ params final
    Csi {
        params: &'a [u8],
        fin: u8,
    },
    /// ESC O final (F1-F4, application-mode arrows); 0 when modified
    Ss3(u8),
    /// a mouse report (SGR ESC [ < b ; x ; y M/m, or legacy ESC [ M b x y)
    Mouse(Mouse),
    /// ESC ] payload, ended by BEL or ESC \\ (a terminal's reply, such as
    /// the background colour)
    Osc(&'a [u8]),
    /// alt+key, a lone ESC, a malformed sequence: skipped
    Ignored,
    /// ESC [ or ESC O whose end is not in this read
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ev {
    Press,
    Release,
    Drag,
    Move,
    WheelUp,
    WheelDown,
    Other,
}

/// A mouse report. Coordinates are 0-based cells; wheel events (and the
/// swipes of phone terminals, which arrive as wheel events) have no release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub ev: Ev,
    /// 0 left, 1 middle, 2 right (press, release, drag)
    pub button: u8,
    pub x: usize,
    pub y: usize,
}

impl Mouse {
    /// From the button byte (`cb`, already minus 32 in legacy reports),
    /// 1-based coordinates and, for SGR, whether the final was 'm'.
    pub fn decode(cb: u32, x1: usize, y1: usize, released: bool) -> Mouse {
        let x = x1.saturating_sub(1);
        let y = y1.saturating_sub(1);
        let btn = (cb & 3) as u8;
        let m = |ev, button| Mouse { ev, button, x, y };
        if cb & 64 != 0 && cb & 128 == 0 {
            return m(
                match btn {
                    0 => Ev::WheelUp,
                    1 => Ev::WheelDown,
                    _ => Ev::Other, // horizontal wheel
                },
                0,
            );
        }
        if cb & 128 != 0 {
            return m(Ev::Other, 0); // buttons 8-11
        }
        if cb & 32 != 0 {
            return m(if btn == 3 { Ev::Move } else { Ev::Drag }, btn);
        }
        if released {
            return m(Ev::Release, btn);
        }
        // legacy reports say "released" with button 3, not which one
        if btn == 3 {
            return m(Ev::Release, 0);
        }
        m(Ev::Press, btn)
    }
}

fn parse_u32(b: &[u8]) -> Option<u32> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(b).ok()?.parse().ok()
}

/// "<b;x;y" with final M (press, drag, wheel) or m (release).
fn parse_sgr_mouse(params: &[u8], fin: u8) -> Option<Mouse> {
    if params.len() < 2 || params[0] != b'<' {
        return None;
    }
    let mut it = params[1..].split(|&c| c == b';');
    let mut v = [0u32; 3];
    for x in &mut v {
        *x = parse_u32(it.next()?)?;
    }
    if it.next().is_some() {
        return None;
    }
    Some(Mouse::decode(v[0], v[1] as usize, v[2] as usize, fin == b'm'))
}

/// How a batch of terminal input bytes may be frame-paced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPace {
    /// Mouse moves only (graph hover crosshair): pace at `HOVER_NS` (33 ms).
    Hover,
    /// Pure scroll/navigation events (wheel, drag, arrows, PgUp/PgDn, or
    /// moves): the first event draws immediately; consecutive burst events
    /// coalesce onto the next `SCROLL_NS` (16 ms) tick.
    Scroll,
    /// Any action key, click, quit, Escape, or incomplete/other byte: draw
    /// immediately with zero delay.
    Immediate,
}

/// True when `k` is a pure scroll/navigation event (never a quit, Escape,
/// click, or typed character).
fn is_scroll_key(k: Key<'_>) -> bool {
    matches!(
        k,
        Key::Mouse(Mouse { ev: Ev::WheelUp | Ev::WheelDown | Ev::Drag | Ev::Move, .. })
            | Key::Csi { params: b"", fin: b'A' | b'B' | b'C' | b'D' }
            | Key::Csi { params: b"1;2", fin: b'A' | b'B' }
            | Key::Csi { params: b"5" | b"6" | b"5;2" | b"6;2", fin: b'~' }
            | Key::Ss3(b'A' | b'B' | b'C' | b'D')
    )
}

/// Classify a complete slice of input bytes for redraw pacing.
pub fn pace_of(mut b: &[u8]) -> InputPace {
    if b.is_empty() {
        return InputPace::Immediate;
    }
    let mut all_moves = true;
    while !b.is_empty() {
        let (k, n) = parse_key(b);
        if !matches!(k, Key::Mouse(Mouse { ev: Ev::Move, .. })) {
            all_moves = false;
            if !is_scroll_key(k) {
                return InputPace::Immediate;
            }
        }
        b = &b[n..];
    }
    if all_moves { InputPace::Hover } else { InputPace::Scroll }
}

/// True when the bytes are mouse moves only, no button, wheel or key: such
/// a redraw (the graph crosshair) can wait a few milliseconds.
#[cfg(test)]
pub fn only_moves(b: &[u8]) -> bool {
    pace_of(b) == InputPace::Hover
}

/// The next key in `b` (non-empty) and its length in bytes. Complete CSI and
/// SS3 sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse
/// reports are one key, so their coordinates are never read as keys.
pub fn parse_key(b: &[u8]) -> (Key<'_>, usize) {
    if b[0] != 0x1b {
        return (Key::Byte(b[0]), 1);
    }
    if b.len() == 1 {
        return (Key::Ignored, 1);
    }
    match b[1] {
        b'[' => {
            // legacy (X10) mouse: ESC [ M and three bytes, each value + 32
            if b.len() >= 3 && b[2] == b'M' {
                if b.len() < 6 {
                    return (Key::Incomplete, b.len());
                }
                if b[3] < 32 || b[4] <= 32 || b[5] <= 32 {
                    return (Key::Ignored, 6);
                }
                return (Key::Mouse(Mouse::decode((b[3] - 32) as u32, (b[4] - 32) as usize, (b[5] - 32) as usize, false)), 6);
            }
            let mut i = 2;
            while i < b.len() && (0x30..=0x3f).contains(&b[i]) {
                i += 1; // parameters
            }
            let pend = i;
            while i < b.len() && (0x20..=0x2f).contains(&b[i]) {
                i += 1; // intermediates
            }
            if i == b.len() {
                return (Key::Incomplete, b.len());
            }
            if (0x40..=0x7e).contains(&b[i]) {
                let params = &b[2..pend];
                if !params.is_empty() && params[0] == b'<' && (b[i] == b'M' || b[i] == b'm') {
                    // a malformed report is dropped whole, never typed
                    return match parse_sgr_mouse(params, b[i]) {
                        Some(m) => (Key::Mouse(m), i + 1),
                        None => (Key::Ignored, i + 1),
                    };
                }
                return (Key::Csi { params, fin: b[i] }, i + 1);
            }
            (Key::Ignored, i) // broken: drop what was read
        }
        b'O' => {
            let mut i = 2;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b';') {
                i += 1; // modifiers
            }
            if i == b.len() {
                return (Key::Incomplete, b.len());
            }
            if (0x40..=0x7e).contains(&b[i]) {
                return (Key::Ss3(if i == 2 { b[i] } else { 0 }), i + 1);
            }
            (Key::Ignored, i)
        }
        b']' => {
            // a reply is never typed: read it whole up to its terminator
            let mut i = 2;
            while i < b.len() {
                match b[i] {
                    0x07 => return (Key::Osc(&b[2..i]), i + 1),
                    0x1b if i + 1 < b.len() => {
                        if b[i + 1] == b'\\' {
                            return (Key::Osc(&b[2..i]), i + 2);
                        }
                        return (Key::Ignored, i);
                    }
                    0x1b => break,
                    _ => i += 1,
                }
            }
            (Key::Incomplete, b.len())
        }
        // ESC ESC [ C (alt+arrow): the second ESC starts the sequence
        0x1b => (Key::Ignored, 1),
        _ => (Key::Ignored, 2), // alt+key
    }
}

// ---------------------------------------------------------------- clicks

/// Scrolling that keys, the wheel, swipes and the "more" counts share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// What a click does. Every target is something on screen with a key
/// equivalent: a key, a host (its number key or tab), or scrolling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Key(u8),
    Host(usize),
    Nav(Nav),
    /// the process list: the wheel scrolls it; a click does nothing
    Procs,
    /// one row in the process list: click selects; wheel scrolls the list
    ProcRow(i32),
    /// one group header row in grouped process view: click selects / toggles detail
    ProcGroup(usize),
    /// an option row inside the `?` help & options overlay: tap toggles/cycles it
    HelpOpt(usize),
    /// a panel toggle inside the `?` overlay (0..7)
    HelpPanel(usize),
    /// quit the TUI (tappable `quit` inside `?` / touch menu)
    Quit,
    /// open or close the full-screen big-button touch menu (mobile)
    TouchMenu,
    /// close the touch menu and perform key action `u8`
    MenuDo(u8),
    /// a setting on the storage page: select it, or step it when selected
    StorageRow(usize),
    /// a notch of the storage page's slider (a click or a drag along it)
    StorageNotch(usize),
    /// a column heading of the fleet's table or period view: sort by it
    /// (again: the other way round)
    FleetSort(u8),
    /// toggle disconnect/reconnect for a host in the Hosts settings overlay
    HostToggle(usize),
    /// toggle full-screen solo view for one host panel (`BOX_CPU`..`BOX_GPU`)
    FocusPanel(usize),
    /// exit full-screen solo panel view back to the multi-panel dashboard
    UnfocusPanel,
    /// filter solo `⁷sensors` to one group (`0` = all groups, `1 + i` = `pv.sensor_groups[i]`)
    SensorGroup(usize),
    /// pin or unpin one network interface row in solo `⁴net`
    NetIface(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hit {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    pub act: Act,
}

/// The clickable areas of the last frame, in screen cells. A page taller
/// than the window is drawn with `dy` rows scrolled away and `clip_h` rows
/// shown: areas are moved and cut to what is on screen.
#[derive(Clone, Debug)]
pub struct Hits {
    pub items: Vec<Hit>,
    pub dy: usize,
    pub clip_h: usize,
}

impl Default for Hits {
    fn default() -> Self {
        Hits { items: Vec::with_capacity(Self::MAX), dy: 0, clip_h: usize::MAX }
    }
}

impl Hits {
    pub const MAX: usize = 320;

    pub fn clear(&mut self) {
        self.items.clear();
        self.dy = 0;
        self.clip_h = usize::MAX;
    }

    /// Returns whether any of it is on screen.
    pub fn add(&mut self, x: usize, y: usize, w: usize, hh: usize, act: Act) -> bool {
        if w == 0 || hh == 0 || self.items.len() == Self::MAX {
            return false;
        }
        let top = y.max(self.dy);
        let bot = (y + hh).min(self.dy.saturating_add(self.clip_h));
        if bot <= top {
            return false;
        }
        self.items.push(Hit { x, y: top - self.dy, w, h: bot - top, act });
        true
    }

    /// Remove any hit target overlapping row `y` (in page coordinates) within `[x0, x1)`.
    pub fn clear_row_span(&mut self, y: usize, x0: usize, x1: usize) {
        if y < self.dy || y >= self.dy.saturating_add(self.clip_h) {
            return;
        }
        let sy = y - self.dy;
        self.items.retain(|t| {
            let row_hit = sy >= t.y && sy < t.y + t.h;
            let col_hit = t.x < x1 && t.x + t.w > x0;
            !(row_hit && col_hit)
        });
    }

    /// The topmost area at (x, y): later areas (tags in a border) are on top
    /// of earlier ones (the box).
    pub fn at(&self, x: usize, y: usize) -> Option<Act> {
        self.items.iter().rev().find(|t| x >= t.x && x < t.x + t.w && y >= t.y && y < t.y + t.h).map(|t| t.act)
    }

    #[cfg(test)]
    pub fn has(&self, act: Act) -> bool {
        self.items.iter().any(|t| t.act == act)
    }
}

/// Which graph a screen region belongs to, for mouse-hover crosshair & readout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphKind {
    /// CPU box main graph (single or split CPU/GPU / CPU stat).
    Cpu,
    /// CPU box (or ticker) CPU temperature sparkline (`t.cpu`).
    CpuTemp,
    /// CPU box per-core utilization sparkline (`c.{core}`).
    CoreCpu(usize),
    /// CPU box per-core temperature sparkline (`t.c.{core}`).
    CoreTemp(usize),
    /// Dedicated GPU box (`8 gpu`), GPU index `0..MAX_GPUS`.
    Gpu(usize),
    /// GPU row utilization sparkline (CPU box, compact GPU box, or ticker).
    GpuUtilSpark(usize),
    /// GPU row temperature sparkline (CPU box, compact GPU box, or ticker).
    GpuTempSpark(usize),
    /// CPU box NPU utilization sparkline (`npu.u`).
    NpuUtilSpark,
    /// Dedicated GPU box VRAM / memory history sparkline for GPU index `gi`.
    GpuMem(usize),
    /// Memory box stacked area graph.
    Mem,
    /// Memory box split graph (`mem_graphs = "split"`), item index `0..6`.
    MemSplit(usize),
    /// Memory box pressure / PSI stall timeline.
    MemPress,
    /// Disks box `IO%` sparkline for entry index `ei`.
    DiskUtil(usize),
    /// Disks box mirrored Read/Write throughput graph (`I` mode) for disk index `di`.
    DiskIo(usize),
    /// Network box mirrored download/upload graph.
    Net,
    /// Power box total watts history graph.
    Power,
    /// Process detail panel per-process CPU% sparkline for `pid`.
    ProcHist(i32),
    /// Fleet card main graph (CPU, mirrored CPU/GPU0, or collector copy CPU) for host `h.idx`.
    FleetCard(usize),
    /// Fleet card CPU meter-row sparkline for host `h.idx`.
    FleetCpuSpark(usize),
    /// Fleet card GPU meter-row sparkline for host `h.idx` and GPU `gi`.
    FleetGpuSpark(usize, usize),
    /// Fleet table view CPU history sparkline for host `h.idx`.
    FleetTableCpu(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphZone {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    pub kind: GraphKind,
}

/// Active graph hover state (logical graph + 0-based column within the graph).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphHover {
    pub kind: GraphKind,
    pub col: usize,
}

impl GraphHover {
    /// Column index (`0..w`) if this hover targets `kind` and falls within `w`.
    pub fn col_for(self, kind: GraphKind, w: usize) -> Option<usize> {
        (self.kind == kind && self.col < w).then_some(self.col)
    }
}

/// Graph regions of the last frame, in screen cells (adjusted for page scroll
/// and the dev bar just like `Hits`).
#[derive(Clone, Debug)]
pub struct GraphZones {
    pub items: Vec<GraphZone>,
    pub dy: usize,
    pub clip_h: usize,
}

impl Default for GraphZones {
    fn default() -> Self {
        GraphZones { items: Vec::with_capacity(64), dy: 0, clip_h: usize::MAX }
    }
}

impl GraphZones {
    pub const MAX: usize = 1024;

    pub fn clear(&mut self) {
        self.items.clear();
        self.dy = 0;
        self.clip_h = usize::MAX;
    }

    /// Record a graph region in page coordinates; clipped to the visible viewport.
    pub fn add(&mut self, x: usize, y: usize, w: usize, hh: usize, kind: GraphKind) -> bool {
        if w == 0 || hh == 0 || self.items.len() == Self::MAX {
            return false;
        }
        let top = y.max(self.dy);
        let bot = (y + hh).min(self.dy.saturating_add(self.clip_h));
        if bot <= top {
            return false;
        }
        self.items.push(GraphZone { x, y: top - self.dy, w, h: bot - top, kind });
        true
    }

    /// The graph and 0-based column (`0..w`) at screen cell `(x, y)`.
    pub fn at(&self, x: usize, y: usize) -> Option<(GraphKind, usize)> {
        self.items.iter().rev().find(|z| x >= z.x && x < z.x + z.w && y >= z.y && y < z.y + z.h).map(|z| (z.kind, x - z.x))
    }
}

/// A footer hint ("b ports"); with an action it is clickable. `join`: no
/// " · " before it ("+/- zoom" is "+", "/", "-", " zoom").
#[derive(Clone, Copy)]
pub struct Hint<'a> {
    pub t: &'a str,
    pub act: Option<Act>,
    pub join: bool,
    pub st: Style,
}

impl<'a> Hint<'a> {
    pub fn new(t: &'a str) -> Self {
        Hint { t, act: None, join: false, st: Style::DIM }
    }
    pub fn act(t: &'a str, a: Act) -> Self {
        Hint { act: Some(a), ..Hint::new(t) }
    }
    pub fn joined(mut self) -> Self {
        self.join = true;
        self
    }
    pub fn styled(mut self, st: Style) -> Self {
        self.st = st;
        self
    }
}

/// Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
/// kept in view: when the line is too long they are right-aligned and the
/// others are cut before them.
pub fn hint_line(s: &mut Screen, y: usize, w: usize, segs: &[Hint], pin: usize, mut hits: Option<&mut Hits>) {
    if y >= s.h || w == 0 {
        return;
    }
    const SEP: &str = " · ";
    let mut total = 0;
    let mut pinned = 0;
    let mut any = false;
    for (i, sg) in segs.iter().enumerate() {
        if sg.t.is_empty() {
            continue;
        }
        total += ulen(sg.t) + if any && !sg.join { 3 } else { 0 };
        if i >= pin {
            pinned += ulen(sg.t) + 3;
        }
        any = true;
    }
    let split = total > w && pinned > 0 && pinned < w;
    let mut x = 0;
    let mut first = true;
    // out of room: nothing more before the pinned part (no hint after a gap,
    // no "→" without its "←")
    let mut full = false;
    for (i, sg) in segs.iter().enumerate() {
        if sg.t.is_empty() {
            continue;
        }
        if split && i >= pin && x < w - pinned + 3 {
            // the pinned part starts at its right-aligned place
            x = w - pinned + 3;
            first = true;
            full = false;
        }
        if full {
            continue;
        }
        let lim = if split && i < pin { w - pinned } else { w };
        if !first && !sg.join {
            // no separator without some of the hint after it
            if x + 3 >= lim {
                full = true;
                continue;
            }
            x += s.text(x, y, SEP, Style::DIM, lim - x);
        }
        first = false;
        if x >= lim {
            full = true;
            continue;
        }
        let n = s.text(x, y, sg.t, sg.st, lim - x);
        if let (Some(a), Some(h)) = (sg.act, hits.as_deref_mut())
            && n == ulen(sg.t)
        {
            h.add(x, y, n, 1, a);
        }
        x += n;
        if n < ulen(sg.t) {
            full = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn csi(k: Key<'_>) -> (&[u8], u8) {
        match k {
            Key::Csi { params, fin } => (params, fin),
            other => panic!("not a CSI: {other:?}"),
        }
    }

    fn mouse(b: &[u8]) -> Mouse {
        match parse_key(b).0 {
            Key::Mouse(m) => m,
            other => panic!("not a mouse report: {other:?}"),
        }
    }

    #[test]
    fn osc_replies_are_one_key() {
        let (k, n) = parse_key(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\q");
        assert_eq!(k, Key::Osc(b"11;rgb:ffff/ffff/ffff"));
        assert_eq!(n, 25);
        let (k, n) = parse_key(b"\x1b]11;rgb:00/00/00\x07");
        assert_eq!((k, n), (Key::Osc(b"11;rgb:00/00/00"), 18));
        assert_eq!(parse_key(b"\x1b]11;rgb:ff").0, Key::Incomplete);
        assert_eq!(parse_key(b"\x1b]11;rgb:ff\x1b").0, Key::Incomplete);
    }

    #[test]
    fn escape_sequences_are_parsed_whole() {
        assert_eq!(parse_key(b"\x1bOQ").0, Key::Ss3(b'Q'));
        assert_eq!(parse_key(b"\x1bOQq").1, 3);
        let (k, n) = parse_key(b"\x1b[1;2Cx");
        assert_eq!(n, 6);
        assert_eq!(csi(k), (&b"1;2"[..], b'C'));
        assert_eq!(parse_key(b"\x1b[15~").1, 5);
        assert_eq!(parse_key(b"\x1b[1;").0, Key::Incomplete);
        assert_eq!(parse_key(b"\x1bO").0, Key::Incomplete);
        assert_eq!(parse_key(b"\x1bq").1, 2); // alt+q: not q
        assert_eq!(parse_key(b"\x1b\x1b[C").1, 1);
        assert_eq!(parse_key(b"q").0, Key::Byte(b'q'));
    }

    #[test]
    fn mouse_reports_sgr_and_legacy_releases_big_coordinates_split_reads() {
        // SGR press, release (final m), wheel, drag; 1-based in, 0-based out
        let (k, n) = parse_key(b"\x1b[<0;12;5Mq");
        assert_eq!(n, 10);
        assert_eq!(k, Key::Mouse(Mouse { ev: Ev::Press, button: 0, x: 11, y: 4 }));
        assert_eq!(mouse(b"\x1b[<0;12;5m"), Mouse { ev: Ev::Release, button: 0, x: 11, y: 4 });
        assert_eq!(mouse(b"\x1b[<64;1;1M").ev, Ev::WheelUp);
        assert_eq!(mouse(b"\x1b[<65;1;1M").ev, Ev::WheelDown);
        assert_eq!(mouse(b"\x1b[<69;1;1M").ev, Ev::WheelDown); // with shift
        assert_eq!(mouse(b"\x1b[<32;3;8M"), Mouse { ev: Ev::Drag, button: 0, x: 2, y: 7 });
        assert_eq!(mouse(b"\x1b[<35;12;5M"), Mouse { ev: Ev::Move, button: 3, x: 11, y: 4 });
        assert_eq!(mouse(b"\x1b[<39;12;5M"), Mouse { ev: Ev::Move, button: 3, x: 11, y: 4 }); // with shift
        assert!(only_moves(b"\x1b[<35;12;5M\x1b[<35;13;5M"));
        for other in [&b""[..], b"q", b"\x1b[<35;12;5Mq", b"\x1b[<0;12;5M", b"\x1b[<35;12"] {
            assert!(!only_moves(other), "{other:?}");
        }
        assert_eq!(pace_of(b"\x1b[<35;12;5M\x1b[<35;13;5M"), InputPace::Hover);
        for scroll in [
            &b"\x1b[<65;10;5M"[..],
            b"\x1b[<64;10;5M\x1b[<65;10;5M",
            b"\x1b[<35;10;5M\x1b[<65;10;5M",
            b"\x1b[<32;3;8M",
            b"\x1b[A\x1b[B\x1b[C\x1b[D",
            b"\x1b[1;2A\x1b[1;2B",
            b"\x1b[5~\x1b[6~\x1b[5;2~\x1b[6;2~",
            b"\x1bOA\x1bOB",
        ] {
            assert_eq!(pace_of(scroll), InputPace::Scroll, "{scroll:?}");
        }
        for imm in [
            &b""[..],
            b"q",
            b"\x1b",
            b"\x03",
            b"\r",
            b"j",
            b"\x1b[H",
            b"\x1b[F",
            b"\x1b[<65;10;5Mq",
            b"\x1b[B\x1b",
            b"\x1b[B\x03",
            b"\x1b[<0;10;5M",
            b"\x1b[<65;10",
        ] {
            assert_eq!(pace_of(imm), InputPace::Immediate, "{imm:?}");
        }
        assert_eq!(mouse(b"\x1b[<2;3;8m").ev, Ev::Release); // right button
        // coordinates past 223 (where legacy reports end)
        assert_eq!(mouse(b"\x1b[<0;300;250M"), Mouse { ev: Ev::Press, button: 0, x: 299, y: 249 });
        // malformed reports are dropped whole, never typed
        for b in [&b"\x1b[<0;1M"[..], b"\x1b[<0;1;2;3M", b"\x1b[<;1;1M", b"\x1b[<99999999999;1;1M"] {
            assert_eq!(parse_key(b), (Key::Ignored, b.len()));
        }
        assert_eq!(parse_key(b"\x1b[<0;12").0, Key::Incomplete);
        // legacy (X10): ESC [ M and three bytes + 32; release is button 3
        let (k, n) = parse_key(&[0x1b, b'[', b'M', 32, 32 + 10, 32 + 5, b'z']);
        assert_eq!(n, 6);
        assert_eq!(k, Key::Mouse(Mouse { ev: Ev::Press, button: 0, x: 9, y: 4 }));
        assert_eq!(mouse(&[0x1b, b'[', b'M', 35, 33, 33]).ev, Ev::Release);
        assert_eq!(mouse(&[0x1b, b'[', b'M', 97, 33, 33]).ev, Ev::WheelDown);
        assert_eq!(parse_key(&[0x1b, b'[', b'M', 32]).0, Key::Incomplete);
        assert_eq!(parse_key(b"\x1b[M").0, Key::Incomplete);
    }

    #[test]
    fn hint_line_clickable_hints_pinned_scroll_counts() {
        let mut s = Screen::default();
        s.resize(30, 1);
        s.clear();
        let mut hits = Hits::default();
        let segs = [
            Hint::new("q quits"),
            Hint::act("b ports", Act::Key(b'b')),
            Hint::act("p privacy", Act::Key(b'p')),
            Hint::act("▼ 5 more", Act::Nav(Nav::PageDown)),
        ];
        hint_line(&mut s, 0, 30, &segs, 3, Some(&mut hits));
        let line: String = s.back[..30].iter().map(|c| c.ch).collect();
        // too long: "p privacy" is cut, "▼ 5 more" stays at the right edge
        assert!(line.ends_with("▼ 5 more"), "{line}");
        assert!(line.starts_with("q quits · b ports     ▼"), "{line}");
        // the cut hint is not clickable; whole ones are, where they are drawn
        assert!(!hits.has(Act::Key(b'p')));
        assert_eq!(hits.at(10, 0), Some(Act::Key(b'b')));
        assert_eq!(hits.at(29, 0), Some(Act::Nav(Nav::PageDown)));
        assert_eq!(hits.at(0, 0), None); // q quits: not a click target
        // areas moved and cut to the window of a scrolled page
        let mut h2 = Hits { dy: 10, clip_h: 5, ..Hits::default() };
        assert!(h2.add(0, 8, 10, 4, Act::Procs)); // rows 8-11: 10 and 11 on screen as 0 and 1
        assert!(!h2.add(0, 20, 10, 4, Act::Key(b'c'))); // below the window
        assert_eq!(h2.items.len(), 1);
        assert_eq!(h2.at(3, 1), Some(Act::Procs));
        assert_eq!(h2.at(3, 2), None);
    }

    #[test]
    fn unterminated_osc_preserves_following_escape_sequence() {
        // TUI-061: an unterminated OSC followed by CSI Up or Alt+q must not eat the next ESC
        let buf = b"\x1b]foo\x1b[A";
        let (k1, n1) = parse_key(buf);
        assert!(matches!(k1, Key::Ignored));
        assert_eq!(n1, 5);
        let (k2, n2) = parse_key(&buf[n1..]);
        assert!(matches!(k2, Key::Csi { params: b"", fin: b'A' }));
        assert_eq!(n2, 3);

        let alt_q = b"\x1b]bar\x1bq";
        let (k1, n1) = parse_key(alt_q);
        assert!(matches!(k1, Key::Ignored));
        assert_eq!(n1, 5);
        let (k2, n2) = parse_key(&alt_q[n1..]);
        assert!(matches!(k2, Key::Ignored));
        assert_eq!(n2, 2);
    }
}

//! The btop view's process and sensors boxes: request state (answers from
//! the daemon's `p` / `n` requests, or the local collector), key handling and
//! drawing. Requests are sent only while a box is on screen and only to
//! daemons that advertise them (`procs=` / `sensors=1` info keys), so older
//! daemons never see an unknown request.
use super::btop::{self, Rect, Reg, Seg, PLAIN};
use super::input::Act;
use super::term::{Screen, Style};
use super::{Info, State, human, privacy, sf, ulen, zf};
use crate::procs::{self, KEY_NAMES, Key};
use crate::proto::Conn;
use crate::sensors;
use crate::sys;

pub const MAX_ROWS: usize = 500;
pub const MAX_SENSORS: usize = 1024;

/// Hotkeys of the sort keys, in procs::Key order.
pub const SORT_KEYS: [u8; 5] = [b'c', b'm', b'd', b'n', b'e'];

#[derive(Default)]
pub struct PanelState {
    pub key: Key,
    pub scroll: usize,
    pub hdr: procs::Header,
    pub rows: Vec<procs::Row>,
    pub have_procs: bool,
    pub ents: Vec<sensors::Entry>,
    pub have_sensors: bool,
    pub p_req_ns: u64,
    pub s_req_ns: u64,
    /// set while drawing: the boxes are on screen (requests are made only then)
    pub want_procs: bool,
    pub want_sensors: bool,
    /// process rows that fit in the box (scroll paging, request size)
    pub visible: usize,
}

impl PanelState {
    pub fn new() -> Self {
        PanelState { visible: 20, ..Default::default() }
    }

    /// Another host: nothing of the previous one stays.
    pub fn reset(&mut self) {
        self.rows.clear();
        self.ents.clear();
        self.have_procs = false;
        self.have_sensors = false;
        self.p_req_ns = 0;
        self.s_req_ns = 0;
        self.scroll = 0;
        self.hdr = procs::Header::default();
    }

    pub fn on_procs(&mut self, payload: &[u8]) {
        let (h, rows) = procs::parse(payload, MAX_ROWS);
        self.hdr = h;
        self.rows = rows;
        self.have_procs = true;
    }

    pub fn on_sensors(&mut self, payload: &[u8]) {
        self.ents = sensors::parse(payload, MAX_SENSORS);
        self.ents.sort_by(|a, b| {
            let (ga, gb) = (sensors::group_rank(&a.group), sensors::group_rank(&b.group));
            ga.cmp(&gb).then_with(|| if ga == sensors::GROUPS.len() { a.group.cmp(&b.group) } else { std::cmp::Ordering::Equal })
        });
        self.have_sensors = true;
    }

    fn want_rows(&self) -> usize {
        MAX_ROWS.min(40usize.max(self.scroll + self.visible + 20))
    }

    /// Ask the daemon for what the visible boxes show: processes every
    /// sampling interval, at least 2 s and at least the daemon's scan
    /// interval (`interval=` in the P header: 4 s on hosts with many
    /// processes), sensors every 5 s. Old daemons (no info key) are never
    /// asked.
    pub fn maybe_request(&mut self, cn: &mut Conn, info: &Info, interval_s: u32) {
        let now = sys::mono_ns();
        // the first answer after a pause has no rates (window=0): ask again
        // in 1 s (the daemon rescans at most every `interval` s, so faster
        // gains nothing)
        let scan_s: u64 = if self.hdr.interval >= 1.0 && self.hdr.interval <= 60.0 { self.hdr.interval as u64 } else { 0 };
        let every = if self.have_procs && self.hdr.window == 0.0 { 1_000_000_000 } else { (interval_s as u64).max(2).max(scan_s) * 1_000_000_000 };
        if self.want_procs && supports_procs(info) && (self.p_req_ns == 0 || now.saturating_sub(self.p_req_ns) >= every) {
            self.p_req_ns = now;
            let mut b = [0u8; 8];
            b[..4].copy_from_slice(&4u32.to_le_bytes());
            b[4] = b'p';
            b[5] = self.key as u8;
            b[6..8].copy_from_slice(&(self.want_rows() as u16).to_le_bytes());
            let _ = cn.send(&b);
        }
        if self.want_sensors && supports_sensors(info) && (self.s_req_ns == 0 || now.saturating_sub(self.s_req_ns) >= 5_000_000_000) {
            self.s_req_ns = now;
            let mut b = [0u8; 5];
            b[..4].copy_from_slice(&1u32.to_le_bytes());
            b[4] = b'n';
            let _ = cn.send(&b);
        }
    }

    /// Standalone TUI: the same answers from an in-process scanner and collector.
    #[allow(clippy::too_many_arguments)]
    pub fn local_refresh(&mut self, sc: &mut procs::Scanner, pw: &mut procs::PowerMean, col: &mut crate::collect::Collector, reg: &crate::series::Registry, sample: &crate::series::Sample, cpu_w: Option<f64>) {
        let mut b = String::new();
        if self.want_procs {
            if self.key == Key::Net {
                sc.want_net(sys::mono_ns());
            }
            // every refresh on small hosts (as before); at the long period
            // on hosts with many processes, re-sorting the last scan in
            // between when the key or the scroll position changed
            let now0 = sys::mono_ns();
            let scan = sc.period_ns <= procs::PERIOD_SMALL_NS || sc.window_s == 0.0 || sc.due(now0, 100_000_000);
            if scan {
                sc.scan(now0, pw.take(cpu_w));
            }
            if scan || self.p_req_ns == 0 {
                self.p_req_ns = now0;
                sc.write(&mut b, procs::Opts { key: self.key, n: self.want_rows(), args: true });
                self.on_procs(b.as_bytes());
            }
        }
        let now = sys::mono_ns();
        if self.want_sensors && (self.s_req_ns == 0 || now.saturating_sub(self.s_req_ns) >= 5_000_000_000) {
            self.s_req_ns = now;
            b.clear();
            b.push_str("t=0\n\n");
            col.sensor_list(reg, sample, &mut b);
            self.on_sensors(b.as_bytes());
        }
    }

    /// A key for the boxes; true when handled. Sort keys the host does not
    /// offer do nothing (they are not shown either).
    pub fn on_key(&mut self, k: u8, info: &Info) -> bool {
        let Some(i) = SORT_KEYS.iter().position(|&sk| sk == k) else { return false };
        let key = procs::KEYS[i];
        if !has_key(info, key) {
            return false;
        }
        self.key = key;
        self.scroll = 0;
        self.p_req_ns = 0;
        true
    }

    /// Scroll the process list by `n` rows (negative: up).
    pub fn scroll_by(&mut self, n: isize) {
        let max = self.max_scroll() as isize;
        self.scroll = (self.scroll as isize + n).clamp(0, max) as usize;
        self.p_req_ns = 0;
    }

    fn total(&self) -> usize {
        self.hdr.procs.saturating_sub(self.hdr.unreadable).max(self.rows.len())
    }

    fn max_scroll(&self) -> usize {
        self.total().min(MAX_ROWS).saturating_sub(self.visible)
    }
}

pub fn supports_procs(info: &Info) -> bool {
    info.get("procs").is_some_and(|v| !v.is_empty())
}

pub fn supports_sensors(info: &Info) -> bool {
    info.get("sensors").is_some()
}

pub fn has_key(info: &Info, k: Key) -> bool {
    info.get("procs").unwrap_or("").split(',').any(|n| n == k.name())
}

// ---------------------------------------------------------------- drawing

fn cut(s: &str, n: usize) -> &str {
    sys::ucut(s, n)
}

/// A byte rate for a column headed "/s": "1.2M", "0".
fn rate(v: Option<f64>) -> super::SBuf<24> {
    match v {
        None => sf!(24, "-"),
        Some(x) if x < 0.5 => sf!(24, "0"),
        Some(x) => human(x, ""),
    }
}

/// The command line without what the name already says: arguments after
/// argv[0] when argv[0] is the program itself, else argv[0]'s base name and
/// the arguments.
pub fn args_tail<'a>(name: &str, args: &'a str) -> &'a str {
    // a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
    if args.starts_with('/') && !name.is_empty() {
        let mut pos = 0;
        while let Some(rel) = args[pos..].find(name) {
            let at = pos + rel;
            let end = at + name.len();
            if at > 0 && args.as_bytes()[at - 1] == b'/' && (end == args.len() || args.as_bytes()[end] == b' ') && (!args[..at].contains(' ') || args[..at].contains(".app/")) {
                return args[end..].trim_start_matches(' ');
            }
            // the next match may start inside this one (one byte further)
            pos = at + args[at..].chars().next().map_or(1, char::len_utf8);
        }
    }
    let sp = args.find(' ').unwrap_or(args.len());
    let argv0 = &args[..sp];
    let Some(slash) = argv0.rfind('/') else { return args };
    let base = &argv0[slash + 1..];
    let rest = args[sp..].trim_start_matches(' ');
    // macOS truncates p_comm to 16 bytes
    if base == name || (name.len() >= 15 && base.starts_with(name)) {
        return rest;
    }
    &args[argv0.len() - base.len()..]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Col {
    Pid,
    User,
    Cpu,
    Mem,
    Disk,
    Net,
    Energy,
}

fn is_sort_col(c: Col, k: Key) -> bool {
    matches!((k, c), (Key::Cpu, Col::Cpu) | (Key::Mem, Col::Mem) | (Key::Disk, Col::Disk) | (Key::Net, Col::Net) | (Key::Energy, Col::Energy))
}

/// The process box: a header row and one row per process, sorted by the
/// chosen key; the sort keys the host offers are tags in the top border,
/// the scroll position in the bottom one.
pub(crate) fn proc_box(st: &mut State, s: &mut Screen, r: Rect) {
    let loading = st.loading_msg();
    st.pv.want_procs = true;
    // the wheel over the box scrolls the list
    st.procs_on_screen = st.hits.add(r.x, r.y, r.w, r.h, Act::Procs);
    let col = btop::t().proc_box;
    let in_ = btop::box_(s, r, col, btop::BOX_PROCS, "proc");
    let pv = &mut st.pv;
    let info = &st.info;
    // sort keys, right-aligned in the top border: "c cpu" with the hotkey
    // lit; narrower: "c▼ m d"; narrower still: only the active key. The
    // title ("⁶proc", 9 columns with its corner) is never overwritten.
    {
        let mut full_w = 0;
        let mut short_w = 0;
        for (i, k) in procs::KEYS.iter().enumerate() {
            if !has_key(info, *k) {
                continue;
            }
            let act = usize::from(pv.key == *k);
            full_w += 2 + 2 + KEY_NAMES[i].len() + act;
            short_w += 2 + 1 + act;
        }
        const TITLE_W: usize = 10;
        let mode = if full_w + TITLE_W <= r.w {
            2
        } else if short_w + TITLE_W <= r.w {
            1
        } else {
            0
        };
        let mut end = r.w.saturating_sub(1);
        for i in (0..SORT_KEYS.len()).rev() {
            let k = procs::KEYS[i];
            if !has_key(info, k) {
                continue;
            }
            let active = pv.key == k;
            if mode == 0 && !active {
                continue;
            }
            let kb = [SORT_KEYS[i]];
            let ks = std::str::from_utf8(&kb).unwrap_or("?");
            let name = if mode == 2 {
                sf!(16, " {}{}", KEY_NAMES[i], if active { "▼" } else { "" })
            } else {
                sf!(16, "{}", if active { "▼" } else { "" })
            };
            let segs: [Seg; 2] = [(ks, btop::hi_st()), (&name, if active { btop::title_st() } else { btop::inactive() })];
            if end < TITLE_W + btop::tag_width(&segs) {
                break;
            }
            let w = btop::tag_r(s, r, end, 0, col, &segs, false);
            if w == 0 {
                break;
            }
            // a click on the tag sorts as its key does
            st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(SORT_KEYS[i]));
            end -= w;
        }
    }
    if in_.r.w < 14 || in_.r.h < 2 {
        return;
    }
    if !pv.have_procs {
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text(s, in_.r.w.saturating_sub(ulen(m)) / 2, in_.r.h / 2, cut(m, in_.r.w), PLAIN);
        return;
    }
    let w_ = in_.r.w;
    let h_ = in_.r.h;
    pv.visible = h_ - 1;
    if pv.scroll > pv.max_scroll() {
        pv.scroll = pv.max_scroll();
    }
    let hdr = pv.hdr;
    let has = |k: Key| hdr.keys[k as usize];
    // command lines come only over the Unix socket (proc_args = "local")
    let any_args = pv.rows.iter().any(|r| !r.args.is_empty());
    let net_data = pv.rows.iter().any(|r| r.rx.is_some() || r.tx.is_some());
    // columns (right to left priority: what is dropped first when narrow)
    let want: [(Col, usize, bool); 7] = [
        (Col::Pid, 8, true), // Linux pids reach 7 digits
        (Col::User, 9, privacy() == 0 && w_ >= 66),
        (Col::Cpu, 6, true),
        (Col::Mem, 7, true),
        (Col::Disk, 8, has(Key::Disk)),
        (Col::Net, 8, has(Key::Net) && (net_data || pv.key == Key::Net)),
        (Col::Energy, 7, has(Key::Energy)),
    ];
    let mut on: [bool; 7] = want.map(|x| x.2);
    const NAME_MIN: usize = 14;
    const DROP_ORDER: [Col; 6] = [Col::User, Col::Net, Col::Disk, Col::Energy, Col::Pid, Col::Mem];
    loop {
        let used: usize = want.iter().zip(on).filter(|(_, o)| *o).map(|(x, _)| x.1).sum();
        if used + NAME_MIN <= w_ {
            break;
        }
        let mut dropped = false;
        'd: for dc in DROP_ORDER {
            for (i, x) in want.iter().enumerate() {
                if x.0 == dc && on[i] && !is_sort_col(dc, pv.key) {
                    on[i] = false;
                    dropped = true;
                    break 'd;
                }
            }
        }
        if !dropped {
            break;
        }
    }
    let fixed: usize = want.iter().zip(on).filter(|(_, o)| *o).map(|(x, _)| x.1).sum();
    let name_w = w_.saturating_sub(fixed);
    // header row, laid out as the rows are: without the pid column the
    // name comes first
    {
        let mut x = 0;
        let hs = btop::title_st();
        let prog = if privacy() == 0 && any_args && name_w >= 18 { "Program  Command" } else { "Program" };
        if !on[0] {
            in_.text(s, 0, 0, prog, hs);
            x = name_w;
        }
        for (i, c) in want.iter().enumerate() {
            if !on[i] {
                continue;
            }
            if c.0 == Col::Pid {
                in_.text_r(s, x + c.1 - 1, 0, "Pid", hs);
                x += c.1;
                in_.text(s, x, 0, prog, hs);
                x += name_w;
                continue;
            }
            let label = match c.0 {
                Col::User => "User",
                Col::Cpu => "Cpu%",
                Col::Mem => "Mem",
                Col::Disk => "Disk/s",
                Col::Net => "Net/s",
                Col::Energy => {
                    if hdr.energy_est {
                        "W est"
                    } else {
                        "Watts"
                    }
                }
                Col::Pid => "",
            };
            if c.0 == Col::User {
                in_.text(s, x, 0, label, hs);
            } else {
                in_.text_r(s, x + c.1, 0, label, if is_sort_col(c.0, pv.key) { btop::hi_st() } else { hs });
            }
            x += c.1;
        }
    }
    // rows
    let mut y = 1;
    let mut ri = pv.scroll;
    while y < h_ && ri < pv.rows.len() {
        let row = &pv.rows[ri];
        let mut x = 0;
        if !on[0] {
            proc_name(s, in_, 0, y, name_w, row, ri);
            x = name_w;
        }
        for (i, c) in want.iter().enumerate() {
            if !on[i] {
                continue;
            }
            let cw = c.1;
            match c.0 {
                Col::Pid => {
                    in_.text_r(s, x + cw - 1, y, &sf!(24, "{}", row.pid), btop::gtext());
                    x += cw;
                    proc_name(s, in_, x, y, name_w, row, ri);
                    x += name_w;
                    continue;
                }
                Col::User => {
                    in_.text(s, x, y, cut(&row.user, cw - 1), btop::inactive());
                }
                Col::Cpu => {
                    let t = match row.cpu {
                        Some(v) if v >= 100.0 => sf!(24, "{:.0}", zf(v)),
                        Some(v) => sf!(24, "{:.1}", zf(v)),
                        None => sf!(24, "-"),
                    };
                    in_.text_r(s, x + cw, y, &t, btop::pct_style(row.cpu.map(|v| v.min(100.0))));
                }
                Col::Mem => {
                    let t = match row.mem {
                        Some(v) => human(v, ""),
                        None => sf!(24, "-"),
                    };
                    in_.text_r(s, x + cw, y, &t, PLAIN);
                }
                Col::Disk => {
                    let t = if row.rd.is_none() && row.wr.is_none() { sf!(24, "-") } else { rate(Some(row.rd.unwrap_or(0.0) + row.wr.unwrap_or(0.0))) };
                    in_.text_r(s, x + cw, y, &t, PLAIN);
                }
                Col::Net => {
                    let t = if row.rx.is_none() && row.tx.is_none() { sf!(24, "-") } else { rate(Some(row.rx.unwrap_or(0.0) + row.tx.unwrap_or(0.0))) };
                    in_.text_r(s, x + cw, y, &t, PLAIN);
                }
                Col::Energy => {
                    let t = match row.watts {
                        Some(v) if v >= 10.0 => sf!(24, "{:.1}", zf(v)),
                        Some(v) => sf!(24, "{:.2}", zf(v)),
                        None => sf!(24, "-"),
                    };
                    in_.text_r(s, x + cw, y, &t, PLAIN);
                }
            }
            x += cw;
        }
        y += 1;
        ri += 1;
    }
    if pv.rows.is_empty() {
        in_.text(s, 0, 1, "no readable processes", btop::inactive());
    }
    // bottom border: position and what was not readable
    if !btop::bare() && r.h >= 3 {
        let total = pv.total();
        let n = pv.rows.len();
        let first = (pv.scroll + 1).min(n);
        let last = (pv.scroll + h_ - 1).min(n);
        let pos = if total > h_ - 1 { sf!(48, "↑↓ {first}-{last}/{total}") } else { sf!(48, "{total} processes") };
        let w1 = btop::tag(s, r, 2, r.h - 1, col, &[(&pos, btop::gtext())], true);
        if hdr.unreadable > 0 {
            let t = sf!(48, "{} other users' not readable", hdr.unreadable);
            if 2 + w1 + ulen(&t) + 6 <= r.w {
                btop::tag_r(s, r, r.w.saturating_sub(1), r.h - 1, col, &[(&t, btop::inactive())], true);
            }
        }
    }
}

/// Program name, then (privacy off, room left) its command line dimmed.
/// Privacy 1 hides command lines and users, 2 also program names.
fn proc_name(s: &mut Screen, in_: Reg, x: usize, y: usize, w: usize, row: &procs::Row, i: usize) {
    if w < 2 {
        return;
    }
    let masked = sf!(32, "process {}", i + 1);
    let name: &str = if privacy() >= 2 {
        &masked
    } else if !row.name.is_empty() {
        &row.name
    } else {
        "?"
    };
    let nw = ulen(name).min(w - 1);
    in_.text(s, x, y, cut(name, nw), PLAIN);
    if privacy() > 0 || row.args.is_empty() {
        return;
    }
    let room = w.saturating_sub(nw + 2);
    if room < 6 {
        return;
    }
    let tail = args_tail(&row.name, &row.args);
    if !tail.is_empty() {
        in_.text(s, x + nw + 1, y, cut(tail, room), btop::inactive());
    }
}

// ---------------------------------------------------------------- sensors

fn unit_text(e: &sensors::Entry) -> super::SBuf<24> {
    let Some(v) = e.value else {
        return if e.text.is_empty() { sf!(24, "-") } else { sf!(24, "{}", e.text) };
    };
    match e.unit.as_str() {
        "C" => sf!(24, "{:.0}°C", zf(v)),
        "rpm" => sf!(24, "{:.0}rpm", zf(v)),
        "V" => sf!(24, "{:.2}V", zf(v)),
        "A" => sf!(24, "{:.2}A", zf(v)),
        "W" if v.abs() < 10.0 => sf!(24, "{:.2}W", zf(v)),
        "W" => sf!(24, "{:.1}W", zf(v)),
        "%" => sf!(24, "{:.0}%", zf(v)),
        "min" => {
            let m = v.max(0.0) as u64;
            sf!(24, "{}h{:02}m", m / 60, m % 60)
        }
        "mAh" => sf!(24, "{:.0}mAh", zf(v)),
        "Wh" => sf!(24, "{:.1}Wh", zf(v)),
        _ => sf!(24, "{:.0}", zf(v)),
    }
}

fn value_style(e: &sensors::Entry) -> Style {
    let Some(v) = e.value else { return btop::inactive() };
    if e.unit == "C" {
        return btop::temp_style(v);
    }
    if let Some(m) = e.max
        && m > 0.0
    {
        return btop::pct_style(Some(100.0 * v / m));
    }
    PLAIN
}

struct GroupSpan<'a> {
    name: &'a str,
    first: usize,
    n: usize,
    shown: usize,
    max: Option<f64>,
    temps: bool,
}

/// The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
/// board, power, other, voltage, current) flowing down columns. When not
/// every reading fits, each group shows its hottest (largest) readings and
/// how many more it has.
pub(crate) fn sensors_box(st: &mut State, s: &mut Screen, r: Rect) {
    let loading = st.loading_msg();
    st.pv.want_sensors = true;
    let pv = &st.pv;
    let col = btop::t().cpu_box;
    let in_ = btop::box_(s, r, col, btop::BOX_SENSORS, "sensors");
    if in_.r.w < 12 || in_.r.h < 1 {
        return;
    }
    if !pv.have_sensors {
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text(s, in_.r.w.saturating_sub(ulen(m)) / 2, in_.r.h / 2, cut(m, in_.r.w), PLAIN);
        return;
    }
    if pv.ents.is_empty() {
        in_.text(s, 0, 0, "no sensors readable on this host", btop::inactive());
        return;
    }
    let ents = &pv.ents;
    let mut spans: Vec<GroupSpan> = Vec::with_capacity(12);
    for (i, ent) in ents.iter().enumerate() {
        let g = ent.group.as_str();
        if spans.last().is_none_or(|sp| sp.name != g) {
            if spans.len() == 32 {
                break;
            }
            spans.push(GroupSpan { name: g, first: i, n: 0, shown: 0, max: None, temps: false });
        }
        let sp = spans.last_mut().unwrap();
        sp.n += 1;
        if let Some(v) = ent.value
            && ent.unit == "C"
        {
            sp.temps = true;
            sp.max = Some(sp.max.map_or(v, |m| m.max(v)));
        }
    }
    let ns = spans.len();
    const CW_MIN: usize = 24;
    let ncols = (in_.r.w / CW_MIN).clamp(1, 6).max(1);
    let ncols = ncols.min(6);
    let cw = in_.r.w / ncols;
    let budget = ncols * in_.r.h;
    // too little room for a header and a reading per group: one summary line
    // per group (its hottest or largest reading)
    if budget < 2 * ns {
        for (gi, sp) in spans.iter().enumerate() {
            let cx = gi / in_.r.h;
            if cx >= ncols {
                break;
            }
            let g = in_.sub(cx * cw, 0, cw - 1, in_.r.h);
            let y = gi % in_.r.h;
            let mut best: Option<usize> = None;
            for e in sp.first..sp.first + sp.n {
                let Some(v) = ents[e].value else { continue };
                if sp.temps && ents[e].unit != "C" {
                    continue;
                }
                if best.is_none_or(|b| v > ents[b].value.unwrap()) {
                    best = Some(e);
                }
            }
            g.text(s, 0, y, sp.name, btop::title_st());
            let cnt = sf!(16, " {}", sp.n);
            if ulen(sp.name) + ulen(&cnt) + 10 <= g.r.w {
                g.text(s, ulen(sp.name), y, &cnt, btop::inactive());
            }
            if let Some(e) = best {
                g.text_r(s, g.r.w, y, &unit_text(&ents[e]), value_style(&ents[e]));
            }
        }
        return;
    }
    // one header line per group, then entries round-robin across groups
    let mut left = budget.saturating_sub(ns);
    let mut progress = true;
    while left > 0 && progress {
        progress = false;
        for sp in spans.iter_mut() {
            if left == 0 {
                break;
            }
            if sp.shown < sp.n {
                sp.shown += 1;
                left -= 1;
                progress = true;
            }
        }
    }
    // a group whose header alone would end a column moves to the next one
    let mut cx = 0;
    let mut cy = 0;
    for sp in &spans {
        if cx >= ncols {
            break;
        }
        if cy + 1 >= in_.r.h && sp.shown > 0 && cy > 0 {
            cx += 1;
            cy = 0;
            if cx >= ncols {
                break;
            }
        }
        let g = in_.sub(cx * cw, 0, cw - 1, in_.r.h);
        // header: name, and "+N" / max temperature when entries are hidden
        g.text(s, 0, cy, sp.name, btop::title_st());
        if sp.shown < sp.n {
            let more = match sp.max {
                Some(m) if sp.temps => sf!(32, "+{} max {:.0}°C", sp.n - sp.shown, zf(m)),
                _ => sf!(32, "+{}", sp.n - sp.shown),
            };
            if ulen(sp.name) + 1 + ulen(&more) <= g.r.w {
                g.text_r(s, g.r.w, cy, &more, btop::inactive());
            }
        }
        cy += 1;
        // the shown entries: all in order, or the largest values first
        let mut sorted: Vec<usize> = Vec::new();
        if sp.shown < sp.n {
            sorted.extend(sp.first..sp.first + sp.n);
            // a stable sort, as std.mem.sort (insertion sort for small n) is
            sorted.sort_by(|&a, &b| {
                let (va, vb) = (ents[a].value.unwrap_or(-1e9), ents[b].value.unwrap_or(-1e9));
                vb.partial_cmp(&va).unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        for (shown, k) in (0..sp.n).enumerate() {
            if shown == sp.shown {
                break;
            }
            let e = if sorted.is_empty() { sp.first + k } else { sorted[k] };
            if cy >= in_.r.h {
                cx += 1;
                cy = 0;
                if cx >= ncols {
                    break;
                }
            }
            let gg = in_.sub(cx * cw, 0, cw - 1, in_.r.h);
            let ent = &ents[e];
            let val = unit_text(ent);
            let masked = super::fmt_cut(32, format_args!("{} {}", sp.name, k + 1));
            let label: &str = if privacy() >= 2 { &masked } else { &ent.label };
            let room = gg.r.w.saturating_sub(ulen(&val) + 1);
            gg.text(s, 0, cy, cut(label, room), PLAIN);
            gg.text_r(s, gg.r.w, cy, &val, value_style(ent));
            cy += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_tail_drops_the_program_path() {
        assert_eq!(args_tail("bun", "/opt/bin/bun --x 1"), "--x 1");
        assert_eq!(args_tail("corespotlightd", "/System/Library/corespotlightd"), "");
        assert_eq!(args_tail("2.1.337", "claude --flag"), "claude --flag");
        assert_eq!(args_tail("MainThread", "/usr/bin/node a.js"), "node a.js");
        assert_eq!(args_tail("identityservice", "/System/x/identityservicesd -l"), "-l");
        assert_eq!(args_tail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"), "--type=gpu");
    }

    #[test]
    fn sort_keys_only_offered_keys_respond() {
        let mut info = Info::default();
        info.set(b"host=x\nprocs=cpu,mem,disk,energy\n");
        let mut st = PanelState::new();
        assert!(st.on_key(b'm', &info));
        assert_eq!(st.key, Key::Mem);
        assert!(!st.on_key(b'n', &info)); // no per-process network here
        assert_eq!(st.key, Key::Mem);
        assert!(!st.on_key(b'x', &info));
        info.set(b"host=x\n"); // an older daemon
        assert!(!st.on_key(b'c', &info));
        assert!(!supports_procs(&info) && !supports_sensors(&info));
    }

    #[test]
    fn requests_reach_only_daemons_that_offer_them_answers_round_trip() {
        let (a, mut b) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut cn = Conn::new(crate::proto::Stream::Unix(a));
        let mut st = PanelState::new();
        st.want_procs = true;
        st.want_sensors = true;
        let mut info = Info::default();
        // an older daemon: nothing is sent
        info.set(b"host=x\nproto=1\n");
        st.maybe_request(&mut cn, &info, 1);
        b.set_read_timeout(Some(std::time::Duration::from_millis(50))).unwrap();
        let mut buf = [0u8; 64];
        assert!(std::io::Read::read(&mut b, &mut buf).is_err());
        // a new one: `p` (key, n) and `n`
        info.set(b"host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n");
        st.on_key(b'm', &info);
        st.maybe_request(&mut cn, &info, 1);
        b.set_read_timeout(Some(std::time::Duration::from_millis(500))).unwrap();
        let mut got = Vec::new();
        while got.len() < 13 {
            let n = std::io::Read::read(&mut b, &mut buf).unwrap();
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(&got[..5], &[4, 0, 0, 0, b'p']);
        assert_eq!(got[5], Key::Mem as u8);
        assert!(u16::from_le_bytes([got[6], got[7]]) >= 40);
        assert_eq!(&got[8..13], &[1, 0, 0, 0, b'n']);
        // answers
        st.on_procs(b"sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n");
        st.on_sensors(b"t=1\n\nfans\tFan 1\trpm\t1200\t5000\n");
        assert_eq!(st.rows.len(), 1);
        assert_eq!(st.rows[0].name, "init");
        assert_eq!(st.rows[0].mem, Some(4096.0));
        assert!(st.rows[0].rd.is_none());
        assert_eq!(st.ents.len(), 1);
        assert_eq!(st.ents[0].max, Some(5000.0));
        // within the interval nothing is asked again
        b.set_read_timeout(Some(std::time::Duration::from_millis(50))).unwrap();
        st.maybe_request(&mut cn, &info, 2);
        assert!(std::io::Read::read(&mut b, &mut buf).is_err());
    }
}

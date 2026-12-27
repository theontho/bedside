//! The btop view's process and sensors boxes: request state (answers from
//! the daemon's `p` / `n` requests, or the local collector), key handling and
//! drawing. Requests are sent only while a box is on screen and only to
//! daemons that advertise them (`procs=` / `sensors=1` info keys: no
//! sensors on Windows, nothing before the host's info has arrived).
use super::btop::{self, PLAIN, Rect, Reg, Seg};
use super::fmt::Typed;
use super::graph;
use super::input::{Act, GraphHover, GraphKind, GraphZones};
use super::model::Src;
use super::pattern::{Pattern, RegexScratch};
use super::term::{Ink, Screen};
use super::{BLOCKS, Info, State, btheme, cut, sf, ulen};
use crate::procs::{self, KEY_NAMES, Key};
use crate::proto::Conn;
use crate::proto::sensors::Reading;
use crate::sys;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};

pub const MAX_ROWS: usize = 500;
pub const MAX_SENSORS: usize = 1024;
const PROC_HIST_LEN: usize = 40;

/// Hotkeys of the sort keys, in procs::Key order (`T`: TIME+, as `t` is tree).
pub const SORT_KEYS: [u8; procs::KEY_COUNT] = *b"cmdneT";

/// Seconds between inspector reads while the detail card is open.
const INSPECT_EVERY_NS: u64 = 2_000_000_000;

/// Coalesce rapid filter keystrokes on partial (>MAX_ROWS) hosts before querying
/// the daemon; Enter fires immediately.
const FILTER_DEBOUNCE_NS: u64 = 150_000_000;

/// One display row derived from `PanelState::rows` after filter/sort/tree:
/// the row itself, or its copy with a collapsed subtree's totals added.
#[derive(Clone, Debug)]
struct ViewRow<'r> {
    row: Cow<'r, procs::Row>,
    /// Tree indentation prefix (empty in flat mode).
    prefix: String,
    /// Number of hidden descendants when this tree node is collapsed.
    collapsed_n: usize,
    /// Whether this node has children in the current snapshot.
    has_children: bool,
}

/// Composite identity of a process group, distinguishing Linux cgroup/unit
/// groups from program-name fallback groups even when both share the same text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupId {
    /// True when grouped by Linux cgroup/unit, false when grouped by program name.
    pub is_cgroup: bool,
    /// Canonical group key (cgroup label when `is_cgroup`, else program name).
    pub key: String,
}

/// One aggregated process group (by Linux cgroup/unit label when present,
/// falling back to program/app name on macOS, Windows, and ungrouped Linux
/// processes).
#[derive(Clone, Debug)]
pub(crate) struct GroupRollup<'r> {
    /// Composite group identity (`is_cgroup`, `key`).
    pub id: GroupId,
    /// Summed metrics across all member processes.
    pub agg: procs::Row,
    /// Number of member processes in this group.
    pub count: usize,
    /// Member processes sorted by the active sort key (descending).
    pub members: Vec<&'r procs::Row>,
}

/// One rendered line in Group mode: either a group header or an expanded member.
#[derive(Clone, Copy, Debug)]
enum GroupLine<'r> {
    Header { group_idx: usize, expanded: bool },
    Member { row: &'r procs::Row, is_last: bool },
}

/// Ordering of sensor rows in the full-screen solo `⁷sensors` view (`s`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SensorSort {
    #[default]
    Group,
    Value,
    Name,
}

impl SensorSort {
    pub fn next(self) -> Self {
        match self {
            SensorSort::Group => SensorSort::Value,
            SensorSort::Value => SensorSort::Name,
            SensorSort::Name => SensorSort::Group,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SensorSort::Group => "group",
            SensorSort::Value => "hot",
            SensorSort::Name => "name",
        }
    }
}

#[derive(Default)]
pub struct PanelState {
    pub key: Key,
    pub scroll: usize,
    pub hdr: procs::Header,
    pub rows: Vec<procs::Row>,
    pub have_procs: bool,
    pub ents: Vec<Reading>,
    pub have_sensors: bool,
    pub p_req_ns: u64,
    pub s_req_ns: u64,
    /// row count requested in the last `PROCS` fetch (prevents duplicate scroll requests in flight)
    p_req_rows: usize,
    /// deadline (monotonic ns) for a debounced filter query while typing on a partial host
    pub p_debounce_ns: u64,
    /// a filter-triggered refresh is due on the next `maybe_request` / `local_refresh`
    p_filter_req: bool,
    /// set while drawing: the boxes are on screen (requests are made only then)
    pub want_procs: bool,
    pub want_sensors: bool,
    /// process rows that fit in the box (scroll paging, request size)
    pub visible: usize,
    /// Interactive process features (#15):
    pub selected_pid: Option<i32>,
    pub detail: bool,
    pub paused: bool,
    pub reverse: bool,
    pub sticky: bool,
    pub tree: bool,
    /// group processes by Linux cgroup/unit, falling back to program name (`G`)
    pub grouped: bool,
    pub mem_pct: bool,
    pub filter: String,
    pub filter_edit: bool,
    typed: Typed,
    pub collapsed: HashSet<i32>,
    /// selected group identity in Group mode
    pub selected_group: Option<GroupId>,
    /// groups expanded inline (`x`) in Group mode
    pub expanded_groups: HashSet<GroupId>,
    /// an action waiting for y/n (local host only)
    pub kill_confirm: Option<(i32, procs::PAction)>,
    /// when the displayed process of the open prompt started (Unix ms): by
    /// the answer its pid may be another's
    pub prompt_start: Option<i64>,
    /// the signal menu (`X`) is open for this pid
    pub sig_menu: Option<i32>,
    /// `0` in that menu: the name or number of a signal, being typed
    pub sig_edit: Option<(i32, String)>,
    /// scope filter: only processes of the local user (`o`)
    pub scope_mine: bool,
    /// Linux kernel threads are left out (`H`)
    pub hide_kernel: bool,
    /// the selected process was not among the top rows of the last answer:
    /// it is asked for by its pid too
    off_top: bool,
    /// the last rows of `rows` are from below the top ones: the selected
    /// process, and what the daemon found for the filter (`find_names`)
    extra: usize,
    find_names: bool,
    /// the local user's name (for the scope filter), looked up once
    me: String,
    /// on-demand details of the selected local process: (pid, read at, data)
    pub insp: Option<(i32, u64, procs::Inspect)>,
    /// background worker running `procs::inspect` off the UI thread in interactive TUI
    inspect_worker: Option<view::InspectWorker>,
    /// idle wakeups per second from the last two inspections (macOS)
    pub wake_rate: Option<f64>,
    wake_prev: Option<(i32, u64, u64)>,
    /// Last displayed PID order (for sticky / lazy sort and selection cursor).
    pub view_pids: Vec<i32>,
    /// Monotonic counter bumped whenever `rows` is replaced or updated.
    rows_gen: u64,
    /// Cached compiled filter pattern, NFA scratch buffer, and filtered row indices.
    filter_cache: view::FilterCache,
    /// Last displayed group identities in Group mode (for sticky sort, cursor, clicks).
    pub view_groups: Vec<GroupId>,
    /// Rendered line index of each group header (parallel to `view_groups`).
    view_group_lines: Vec<usize>,
    /// Owning group identity of every rendered line (headers and expanded members).
    view_line_groups: Vec<GroupId>,
    /// Total rendered lines in the last Group mode frame (headers + expanded members).
    view_len: usize,
    /// Per-process CPU% history `(unix_ts, cpu_pct)` for the detail box graph.
    pub(crate) proc_hist: HashMap<i32, VecDeque<(i64, f32)>, sys::FastBuildHasher>,
    /// Show `[cgroups]` per-unit/cgroup historical view in the process box (`U`).
    pub units_mode: bool,
    /// Sort column in recorded history mode (`0`=cpu, `1`=mem, `2`=disk, `3`=gpu).
    pub hist_sort: u8,
    /// True when the latest `proc_box` frame rendered `top-procs` history or `units` (`view_len` owns scroll).
    custom_view_len: bool,
    /// Cached sorted cgroups rows for `U` Units mode, invalidated on directory/value/info/zoom/sort changes.
    cg_cache: history::CgCache,
    /// Full-screen solo `⁷sensors` interactive view state: scroll, sort, group, detail and filter.
    pub sensor_scroll: usize,
    pub sensor_visible: usize,
    pub sensor_total: usize,
    pub sensor_sort: SensorSort,
    pub sensor_group: Option<String>,
    pub sensor_groups: Vec<String>,
    pub sensor_detailed: bool,
    pub sensor_filter: String,
    pub sensor_filter_edit: bool,
    sensor_typed: Typed,
}

/// A host's last process list and sensor readings, kept in the host cache.
#[derive(Default)]
pub struct PanelData {
    hdr: procs::Header,
    rows: Vec<procs::Row>,
    have_procs: bool,
    ents: Vec<Reading>,
    have_sensors: bool,
    proc_hist: HashMap<i32, VecDeque<(i64, f32)>, sys::FastBuildHasher>,
}

impl PanelState {
    pub fn new() -> Self {
        PanelState { visible: 20, ..Default::default() }
    }

    /// The host's process and sensor data, moved out for the host cache.
    pub fn take_data(&mut self) -> PanelData {
        self.rows.truncate(self.top_rows());
        self.bump_rows_gen();
        PanelData {
            hdr: std::mem::take(&mut self.hdr),
            rows: std::mem::take(&mut self.rows),
            have_procs: self.have_procs,
            ents: std::mem::take(&mut self.ents),
            have_sensors: self.have_sensors,
            proc_hist: std::mem::take(&mut self.proc_hist),
        }
    }

    /// Show a cached host's process and sensor data until fresh answers
    /// arrive (after `reset`, which asks for them at once).
    pub fn restore_data(&mut self, d: PanelData) {
        self.hdr = d.hdr;
        self.rows = d.rows;
        self.bump_rows_gen();
        self.have_procs = d.have_procs;
        self.ents = d.ents;
        self.have_sensors = d.have_sensors;
        self.proc_hist = d.proc_hist;
    }

    /// Another host: nothing of the previous one stays.
    pub fn reset(&mut self) {
        self.rows.clear();
        self.bump_rows_gen();
        self.ents.clear();
        self.have_procs = false;
        self.have_sensors = false;
        self.p_req_ns = 0;
        self.s_req_ns = 0;
        self.p_req_rows = 0;
        self.p_debounce_ns = 0;
        self.p_filter_req = false;
        self.scroll = 0;
        self.hdr = procs::Header::default();
        self.selected_pid = None;
        self.detail = false;
        self.paused = false;
        self.filter_edit = false;
        self.cancel_prompt();
        self.off_top = false;
        self.extra = 0;
        self.find_names = false;
        self.insp = None;
        if let Some(w) = self.inspect_worker.as_mut() {
            w.cancel();
        }
        self.wake_prev = None;
        self.wake_rate = None;
        self.collapsed.clear();
        self.selected_group = None;
        self.expanded_groups.clear();
        self.view_pids.clear();
        self.view_groups.clear();
        self.view_group_lines.clear();
        self.view_line_groups.clear();
        self.view_len = 0;
        self.proc_hist.clear();
        self.units_mode = false;
        self.hist_sort = 0;
        self.custom_view_len = false;
        self.cg_cache.clear();
        self.sensor_scroll = 0;
        self.sensor_visible = 0;
        self.sensor_total = 0;
        self.sensor_group = None;
        self.sensor_groups.clear();
        self.sensor_filter_edit = false;
    }

    /// Key input while editing the solo `⁷sensors` `/` filter.
    pub fn on_sensor_filter_key(&mut self, k: u8) -> bool {
        match k {
            3 => return false,
            8 | 127 => {
                self.sensor_filter.pop();
                self.sensor_scroll = 0;
            }
            b'\r' | b'\n' => {
                self.sensor_filter_edit = false;
            }
            0x1b => {
                self.sensor_filter_edit = false;
                self.sensor_filter.clear();
                self.sensor_scroll = 0;
            }
            _ => {
                if let Some(c) = self.sensor_typed.push(k).filter(|_| self.sensor_filter.len() < 48) {
                    self.sensor_filter.push(c);
                    self.sensor_scroll = 0;
                }
            }
        }
        true
    }

    /// Select the active solo `⁷sensors` group by pill index (`0` = all, `1 + i` = `sensor_groups[i]`).
    pub fn select_sensor_group_idx(&mut self, idx: usize) {
        self.sensor_group = if idx == 0 { None } else { self.sensor_groups.get(idx - 1).cloned() };
        self.sensor_scroll = 0;
    }

    /// Cycle solo `⁷sensors` group filter across `all` + populated groups.
    pub fn cycle_sensor_group(&mut self, dir: isize) -> bool {
        let mut groups: Vec<Option<&str>> = vec![None];
        let show_all = self.sensor_detailed || !self.sensor_filter.is_empty();
        for ent in &self.ents {
            if !show_all && is_detailed_only_sensor(ent) {
                continue;
            }
            let g = Some(ent.group.name());
            if !groups.contains(&g) {
                groups.push(g);
            }
        }
        if groups.len() <= 2 {
            return false;
        }
        let cur = groups.iter().position(|&g| g == self.sensor_group.as_deref()).unwrap_or(0);
        let next = (cur as isize + dir).rem_euclid(groups.len() as isize) as usize;
        self.sensor_group = groups[next].map(str::to_owned);
        self.sensor_scroll = 0;
        true
    }

    /// Interactive keys for the full-screen solo `⁷sensors` view (`/` filter,
    /// `g`/`G` group filter, `d` simple/all toggle, `s` sort cycle, `j`/`k` scroll).
    pub fn on_sensor_key(&mut self, k: u8) -> bool {
        if self.sensor_filter_edit {
            return self.on_sensor_filter_key(k);
        }
        match k {
            b'/' => {
                self.sensor_filter_edit = true;
                true
            }
            b's' => {
                self.sensor_sort = self.sensor_sort.next();
                self.sensor_scroll = 0;
                true
            }
            b'd' => {
                self.sensor_detailed = !self.sensor_detailed;
                self.sensor_scroll = 0;
                true
            }
            b'g' => self.cycle_sensor_group(1),
            b'G' => self.cycle_sensor_group(-1),
            b'j' => self.sensor_nav(super::input::Nav::Down),
            b'k' => self.sensor_nav(super::input::Nav::Up),
            _ => false,
        }
    }

    /// `Esc` inside solo `⁷sensors`: clears the `/` filter first, then resets
    /// any active group filter back to `all`, before exiting solo mode.
    pub fn on_sensor_esc(&mut self) -> bool {
        if self.sensor_filter_edit || !self.sensor_filter.is_empty() {
            self.sensor_filter_edit = false;
            self.sensor_filter.clear();
            self.sensor_scroll = 0;
            return true;
        }
        if self.sensor_group.take().is_some() {
            self.sensor_scroll = 0;
            return true;
        }
        false
    }

    /// Scroll the full-screen solo `⁷sensors` list (`↑`/`↓`/`PgUp`/`PgDn`/`Home`/`End`/wheel).
    pub fn sensor_nav(&mut self, n: super::input::Nav) -> bool {
        use super::input::Nav;
        let vis = self.sensor_visible.max(1);
        let max = self.sensor_total.saturating_sub(vis);
        let old = self.sensor_scroll.min(max);
        let page = vis.saturating_sub(1).max(1);
        self.sensor_scroll = match n {
            Nav::Up => old.saturating_sub(1),
            Nav::Down => (old + 1).min(max),
            Nav::PageUp => old.saturating_sub(page),
            Nav::PageDown => (old + page).min(max),
            Nav::Home => 0,
            Nav::End => max,
        };
        self.sensor_scroll != old
    }

    pub fn on_procs(&mut self, payload: &[u8]) {
        if self.paused && self.have_procs {
            return;
        }
        let (h, mut rows) = procs::parse(payload, MAX_ROWS);
        let top = self.top_rows();
        if h.by_pid {
            // the selected process from below the top rows (gone: no row)
            rows.retain(|r| self.off_top && Some(r.pid) == self.selected_pid);
        } else if h.matches.is_some() {
            // what matches the filter there: the top ones are shown already
            rows.retain(|r| self.find_names && !self.rows[..top].iter().any(|t| t.pid == r.pid));
        }
        let sample_ts = sys::now();
        // Update per-process CPU% history for the detail box graph
        for r in &rows {
            if let Some(c) = r.cpu {
                let q = self.proc_hist.entry(r.pid).or_insert_with(|| VecDeque::with_capacity(PROC_HIST_LEN));
                if q.len() >= PROC_HIST_LEN {
                    q.pop_front();
                }
                q.push_back((sample_ts, c as f32));
            }
        }
        if h.by_pid || h.matches.is_some() {
            // in place of the rows the last such answer added
            let mut extra = self.rows.split_off(top);
            let sel = self.selected_pid;
            extra.retain(|r| if h.by_pid { !self.off_top || Some(r.pid) != sel } else { self.off_top && Some(r.pid) == sel });
            rows.retain(|r| !extra.iter().any(|e| e.pid == r.pid));
            extra.extend(rows);
            self.add_below_top(extra);
            return;
        }
        if self.proc_hist.len() > MAX_ROWS * 3 {
            let live: HashSet<i32> = rows.iter().chain(&self.rows[top..]).map(|r| r.pid).collect();
            self.proc_hist.retain(|pid, _| live.contains(pid));
        }
        self.off_top = self.selected_pid.is_some_and(|p| h.procs.saturating_sub(h.unreadable) > rows.len() && !rows.iter().any(|r| r.pid == p));
        // the last rows from below the top until the answers for them
        let new: HashSet<i32> = rows.iter().map(|r| r.pid).collect();
        let sel = self.selected_pid.filter(|_| self.off_top);
        let keep = |(i, r): &(usize, procs::Row)| !new.contains(&r.pid) && (*i >= top && self.find_names || Some(r.pid) == sel);
        let below = std::mem::take(&mut self.rows).into_iter().enumerate().filter(keep).map(|(_, r)| r).collect();
        self.hdr = h;
        self.rows = rows;
        self.add_below_top(below);
        self.have_procs = true;
    }

    /// `below`, from below the top rows, after them.
    fn add_below_top(&mut self, mut below: Vec<procs::Row>) {
        below.sort_by(|a, b| row_rank(b, self.key).partial_cmp(&row_rank(a, self.key)).unwrap_or(std::cmp::Ordering::Equal));
        self.extra = below.len();
        self.rows.extend(below);
        self.bump_rows_gen();
    }

    fn bump_rows_gen(&mut self) {
        self.rows_gen = self.rows_gen.wrapping_add(1);
        self.filter_cache.invalidate_rows();
    }

    /// Text to have the daemon look for among the processes below the top
    /// rows: the filter, unless it is an expression.
    fn names_wanted(&self) -> Option<&str> {
        (!self.filter.is_empty() && !self.filter.starts_with('!') && self.partial_total_procs().is_some()).then_some(self.filter.as_str())
    }

    pub fn on_sensors(&mut self, payload: &[u8]) {
        // an answer that is not text: none readable
        let mut got = crate::proto::sensors::parse_at_most(payload, MAX_SENSORS).unwrap_or_default();
        got.sort_by_group();
        self.ents = got.readings;
        self.have_sensors = true;
    }

    /// True when the process box is on screen and displaying the live process
    /// table (not `[cgroups]` units or zoomed recorded `top_procs` history).
    #[inline]
    pub fn wants_live_procs(&self) -> bool {
        self.want_procs && !self.custom_view_len
    }

    /// Ask the daemon for more rows only when the view genuinely needs more
    /// than what we already hold or already requested in flight.
    pub(super) fn request_if_more_rows_needed(&mut self) {
        if self.custom_view_len || self.partial_total_procs().is_none() {
            return;
        }
        let want = self.want_rows();
        if want > self.top_rows() && (self.p_req_ns == 0 || self.p_req_rows < want) {
            self.p_req_ns = 0;
        }
    }

    fn want_rows(&self) -> usize {
        if !self.filter.is_empty() || self.scope_mine || self.hide_kernel || self.tree || self.grouped || self.reverse || self.selected_pid.is_some() {
            return MAX_ROWS;
        }
        let need = 40usize.max(self.scroll + self.visible + 20);
        if self.scroll == 0 {
            MAX_ROWS.min(need)
        } else {
            // Page in 100-row chunks while scrolling so holding Down does not
            // re-fetch the entire process table on every single row step.
            MAX_ROWS.min(need.div_ceil(100) * 100)
        }
    }

    /// Ask the daemon for what the visible boxes show: processes every
    /// sampling interval, at least 2 s and at least the daemon's scan
    /// interval (`interval=` in the P header: 4 s on hosts with many
    /// processes), sensors every 5 s. A host whose info does not offer a
    /// box is never asked for it.
    pub fn maybe_request(&mut self, cn: &mut Conn, info: &Info, interval_s: u32) {
        let now = sys::mono_ns();
        if self.p_debounce_ns != 0 && now >= self.p_debounce_ns {
            self.p_debounce_ns = 0;
            self.p_filter_req = true;
        }
        // the first answer after a pause has no rates (window=0): ask again
        // in 1 s (the daemon rescans at most every `interval` s, so faster
        // gains nothing)
        let scan_s: u64 = if self.hdr.interval >= 1.0 && self.hdr.interval <= 60.0 { self.hdr.interval as u64 } else { 0 };
        let every = if self.have_procs && self.hdr.window == 0.0 { 1_000_000_000 } else { (interval_s as u64).max(2).max(scan_s) * 1_000_000_000 };
        let mut b = Vec::with_capacity(32);
        if self.wants_live_procs() && !self.paused && supports_procs(info) {
            let cap = crate::proto::info::CAP_PROC_NAME;
            let can = info.get("caps").is_some_and(|c| c.split(',').any(|c| c == cap));
            let want = self.want_rows();
            let full_due = self.p_req_ns == 0 || now.saturating_sub(self.p_req_ns) >= every;
            let filter_due = std::mem::take(&mut self.p_filter_req);
            let need_more_top = filter_due && self.partial_total_procs().is_some() && want > self.top_rows();
            if full_due || need_more_top {
                self.p_req_ns = now;
                self.p_req_rows = want;
                self.p_debounce_ns = 0;
                let key = crate::proto::procs::SortKey::from_name(self.key.name()).unwrap_or_default();
                crate::proto::procs::request_frame(&mut b, key, want as u16);
                // a selected process below the top rows is followed by its pid
                if let Some(pid) = self.selected_pid.filter(|_| self.off_top) {
                    let _ = crate::proto::procs::request_pids_frame(&mut b, key, 1, &[pid as u32]);
                }
                let name = self.names_wanted().filter(|_| can);
                self.find_names = name.is_some_and(|n| crate::proto::procs::request_named_frame(&mut b, key, MAX_ROWS as u16, n).is_some());
            } else if filter_due {
                let name = self.names_wanted().filter(|_| can);
                if let Some(n) = name {
                    let key = crate::proto::procs::SortKey::from_name(self.key.name()).unwrap_or_default();
                    self.find_names = crate::proto::procs::request_named_frame(&mut b, key, MAX_ROWS as u16, n).is_some();
                } else if self.find_names {
                    self.find_names = false;
                    let top = self.top_rows();
                    let keep_sel = self.selected_pid.filter(|_| self.off_top);
                    let mut extra = self.rows.split_off(top);
                    extra.retain(|r| Some(r.pid) == keep_sel);
                    self.add_below_top(extra);
                }
            }
        }
        if self.want_sensors && supports_sensors(info) && (self.s_req_ns == 0 || now.saturating_sub(self.s_req_ns) >= 5_000_000_000) {
            self.s_req_ns = now;
            crate::proto::empty_frame(&mut b, crate::proto::req::SENSORS);
        }
        if !b.is_empty() {
            let _ = cn.send(&b);
        }
    }

    /// Standalone TUI: the same answers from an in-process scanner and collector.
    #[allow(clippy::too_many_arguments)]
    pub fn local_refresh(
        &mut self,
        sc: &mut procs::Scanner,
        pw: &mut procs::PowerMean,
        col: &mut crate::collect::Collector,
        reg: &crate::series::Registry,
        sample: &crate::series::Sample,
        cpu_w: Option<f64>,
    ) {
        let mut b = String::new();
        if self.wants_live_procs() && !self.paused {
            if self.key == Key::Net {
                sc.want_net(sys::mono_ns());
            }
            // every refresh on small hosts (as before); at the long period
            // on hosts with many processes, re-sorting the last scan in
            // between when the key or the scroll position changed
            let now0 = sys::mono_ns();
            if self.p_debounce_ns != 0 && now0 >= self.p_debounce_ns {
                self.p_debounce_ns = 0;
                self.p_filter_req = true;
            }
            sc.tick_ledger(now0);
            let scan = sc.period_ns <= procs::PERIOD_SMALL_NS || sc.window_s == 0.0 || sc.due(now0, 100_000_000);
            if scan {
                sc.scan_with_gpu(now0, pw.take(cpu_w), col.nvml());
                #[cfg(windows)]
                sc.fill_win_gpu(col.generic_gpu(), col.npu());
            }
            let filter_due = std::mem::take(&mut self.p_filter_req);
            if scan || self.p_req_ns == 0 || filter_due {
                self.p_req_ns = now0;
                let want = self.want_rows();
                self.p_req_rows = want;
                sc.write(&mut b, procs::Opts { key: self.key, n: want, args: true });
                self.on_procs(b.as_bytes());
                if let Some(pid) = self.selected_pid.filter(|_| self.off_top) {
                    b.clear();
                    sc.write_pids(&mut b, procs::Opts { key: self.key, n: 1, args: true }, &[pid as u32]);
                    self.on_procs(b.as_bytes());
                }
                self.find_names = self.names_wanted().is_some();
                if let Some(name) = self.names_wanted() {
                    b.clear();
                    sc.write_named(&mut b, procs::Opts { key: self.key, n: MAX_ROWS, args: true }, name);
                    self.on_procs(b.as_bytes());
                }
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

    /// Clear active filter state and immediately prune any below-top rows
    /// fetched for name-filter matching (keeping the selected off-top process,
    /// if any).
    fn clear_filter_state(&mut self) {
        self.filter.clear();
        self.scroll = 0;
        self.p_debounce_ns = 0;
        self.p_filter_req = false;
        if self.find_names {
            self.find_names = false;
            let top = self.top_rows();
            let mut extra = self.rows.split_off(top);
            let sel = self.selected_pid.filter(|_| self.off_top);
            extra.retain(|r| Some(r.pid) == sel);
            self.add_below_top(extra);
        }
    }

    /// Handle key input while typing a process filter (`/`). Returns true when consumed.
    pub fn on_filter_key(&mut self, k: u8) -> bool {
        if !self.filter_edit {
            return false;
        }
        match k {
            3 => return false,
            b'\r' | b'\n' => {
                self.filter_edit = false;
                self.scroll = 0;
                self.p_debounce_ns = 0;
                if self.partial_total_procs().is_some() {
                    self.p_filter_req = true;
                }
            }
            0x1b => {
                self.filter_edit = false;
                self.clear_filter_state();
            }
            8 | 127 => {
                self.filter.pop();
                self.scroll = 0;
                if self.filter.is_empty() {
                    self.clear_filter_state();
                } else if self.partial_total_procs().is_some() {
                    self.p_debounce_ns = sys::mono_ns().saturating_add(FILTER_DEBOUNCE_NS).max(1);
                }
            }
            _ => {
                if let Some(c) = self.typed.push(k).filter(|c| self.filter.len() + c.len_utf8() <= 48) {
                    self.filter.push(c);
                    self.scroll = 0;
                    if self.partial_total_procs().is_some() {
                        self.p_debounce_ns = sys::mono_ns().saturating_add(FILTER_DEBOUNCE_NS).max(1);
                    }
                }
            }
        }
        true
    }

    /// Close the signal menu, its input or the y/n question; whether one
    /// was open.
    pub fn cancel_prompt(&mut self) -> bool {
        // all three, not only the first one open
        self.prompt_start = None;
        self.kill_confirm.take().is_some() | self.sig_menu.take().is_some() | self.sig_edit.take().is_some()
    }

    /// Keys while a signal's name is typed (`0` in the signal menu): Enter
    /// goes on to the y/n question. Some: what is wrong with the name.
    pub fn on_signal_key(&mut self, k: u8) -> Option<String> {
        let (pid, name) = self.sig_edit.as_mut()?;
        match k {
            b'\r' | b'\n' => {
                let (pid, name) = (*pid, std::mem::take(name));
                self.sig_edit = None;
                if name.is_empty() {
                    self.prompt_start = None;
                    return None;
                }
                self.kill_confirm = procs::PAction::from_signal_name(&name).map(|a| (pid, a));
                if self.kill_confirm.is_none() {
                    self.prompt_start = None;
                    return Some(format!("no signal called {name} here"));
                }
                return None;
            }
            8 | 127 => {
                name.pop();
            }
            _ if k.is_ascii_alphanumeric() && name.len() < 10 => name.push(k as char),
            _ => {}
        }
        None
    }

    /// Clear detail / filter / selection on Esc. Returns true if anything changed.
    pub fn on_esc(&mut self) -> bool {
        if self.units_mode {
            self.units_mode = false;
            self.scroll = 0;
            return true;
        }
        if self.cancel_prompt() {
            return true;
        }
        if self.filter_edit {
            self.filter_edit = false;
            self.clear_filter_state();
            return true;
        }
        if self.detail {
            self.detail = false;
            return true;
        }
        if !self.filter.is_empty() {
            self.clear_filter_state();
            return true;
        }
        if self.grouped {
            return self.selected_group.take().is_some();
        }
        self.selected_pid.take().is_some()
    }

    /// Select a PID (clicking the same PID toggles the detail box).
    /// When clicked from an expanded member row in Group mode, switches to
    /// flat view on that PID and opens its detail card.
    pub fn select_pid(&mut self, pid: i32) {
        self.cancel_prompt();
        if self.grouped {
            self.grouped = false;
            self.selected_group = None;
            self.selected_pid = Some(pid);
            self.detail = true;
            return;
        }
        if self.selected_pid == Some(pid) {
            self.detail = !self.detail;
        } else {
            self.selected_pid = Some(pid);
        }
    }

    /// Select a group by index in `view_groups` (clicking the same group
    /// toggles the group detail card).
    pub fn select_group_idx(&mut self, idx: usize) {
        let Some(key) = self.view_groups.get(idx).cloned() else { return };
        self.cancel_prompt();
        if self.selected_group.as_ref() == Some(&key) {
            self.detail = !self.detail;
        } else {
            self.selected_group = Some(key);
        }
    }
}

pub fn supports_procs(info: &Info) -> bool {
    info.get("procs").is_some_and(|v| !v.is_empty())
}

/// The daemon answers `n`: `sensors=1`, as bedside-client's
/// `Info::serves_sensors` reads it.
pub fn supports_sensors(info: &Info) -> bool {
    info.get("sensors") == Some("1")
}

pub fn has_key(info: &Info, k: Key) -> bool {
    info.get("procs").unwrap_or("").split(',').any(|n| n == k.name())
}

mod detail;
mod history;
mod proc_box;
mod sensors;
mod view;

pub(crate) use detail::*;
pub(crate) use history::TopHistCache;
use history::*;
pub use proc_box::*;

#[cfg(test)]
use sensors::by_urgency;
pub(crate) use sensors::{is_detailed_only_sensor, sensors_box};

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
    fn macos_detail_extras_gpu_energy_and_sleep_assertions() {
        let mut r = procs::Row::default();
        assert_eq!(mac_extras(&r, 43200.0), "");
        r.gpu = Some(3.25);
        r.e12 = Some(7200.0);
        r.sleep = "sys,disp".into();
        assert_eq!(mac_extras(&r, 43200.0), "GPU 3.2% · 12h energy 2.0 Wh · preventing system sleep, display sleep");
        r.e12 = Some(42.0);
        assert_eq!(mac_extras(&r, 3.5 * 3600.0), "GPU 3.2% · 3h energy 42 J · preventing system sleep, display sleep");
        // no ledger yet (the daemon just started): the energy part is left out
        r.sleep.clear();
        assert_eq!(mac_extras(&r, 0.0), "GPU 3.2%");
        // discrete GPU VRAM shown alongside GPU % (Linux/Windows NVML, Linux DRM)
        r.gpu_mem = Some(2 << 30);
        assert_eq!(mac_extras(&r, 0.0), "GPU 3.2% · VRAM 2.0 GiB");
        r.gpu = None;
        assert_eq!(mac_extras(&r, 0.0), "VRAM 2.0 GiB");
    }

    fn render_proc_box(st: &mut State, cx: &btop::Ctx, w: usize, h: usize) -> String {
        let mut s = Screen::default();
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.hits.clear();
        proc_box(st, cx, &mut s, Rect { x: 0, y: 0, w, h }, false);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h} privacy={} grouped={}", cx.privacy, st.pv.grouped);
        s.frame_text()
    }

    #[test]
    fn detail_card_renders_gpu_and_vram_extras_on_tall_panel() {
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.have_data = true;
        st.info.set(b"host=gpu0\nos=linux\ncores=8\nprocs=cpu,mem,disk,time\n");
        let payload = b"sort=cpu\nkeys=cpu,mem,time\nprocs=2\nwindow=2.00\n\n\
            100\tmac\t50.0\t209715200\t-\t-\t-\t-\t-\tpython3\tpython3 train.py\t1\tR\t4\t125.00\t-\t-\t-\t-\t42.5\t-\t-\t-\t-\t-\t2147483648\n\
            101\tmac\t1.0\t10485760\t-\t-\t-\t-\t-\tbash\tbash\t1\tS\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n";
        st.pv.on_procs(payload);
        st.pv.selected_pid = Some(100);
        st.pv.detail = true;

        // Tall panel without ports (r.h = 18 => in_.r.h = 16, dh = 7): GPU % and VRAM render.
        let out = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 80, 18);
        assert!(out.contains("GPU 42.5% · VRAM 2.0 GiB"), "expected GPU+VRAM line in:\n{out}");

        // Tall panel with both listening ports and GPU+VRAM (r.h = 19 => in_.r.h = 17, dh = 8): both render.
        st.ports.data = Some(crate::proto::listening::parse(b"t=1\n\ntcp\t0.0.0.0\t8080\t100\tpython3\tmac\t-\n").unwrap());
        let out_ports = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 80, 19);
        assert!(out_ports.contains("listens tcp :8080"), "expected ports line in:\n{out_ports}");
        assert!(out_ports.contains("GPU 42.5% · VRAM 2.0 GiB"), "expected GPU+VRAM line alongside ports in:\n{out_ports}");

        // VRAM-only (no GPU %): VRAM text still renders.
        st.pv.rows[0].gpu = None;
        let out_vram = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 80, 19);
        assert!(out_vram.contains("VRAM 2.0 GiB"), "expected VRAM-only line in:\n{out_vram}");
    }

    #[test]
    fn sort_keys_only_offered_keys_respond() {
        let mut info = Info::default();
        info.set(b"host=x\nprocs=cpu,mem,disk,energy\n");
        let mut st = PanelState::new();
        assert!(st.on_key(b'm', &info));
        assert_eq!(st.key, Key::Mem);
        assert!(!st.reverse);
        // Pressing/tapping the active sort key again flips sort order
        assert!(st.on_key(b'm', &info));
        assert!(st.reverse);
        assert!(st.on_key(b'm', &info));
        assert!(!st.reverse);
        assert!(st.on_key(b'm', &info));
        assert!(st.reverse);
        // Switching to a different sort key resets to descending
        assert!(st.on_key(b'c', &info));
        assert_eq!(st.key, Key::Cpu);
        assert!(!st.reverse);
        assert!(st.on_key(b'm', &info));
        assert_eq!(st.key, Key::Mem);
        assert!(!st.on_key(b'n', &info)); // no per-process network here
        assert_eq!(st.key, Key::Mem);
        assert!(!st.on_key(b'x', &info));
        info.set(b"host=x\n"); // no info keys: nothing is offered
        assert!(!st.on_key(b'c', &info));
        assert!(!supports_procs(&info) && !supports_sensors(&info));
    }

    #[test]
    fn requests_reach_only_daemons_that_offer_them_answers_round_trip() {
        let (a, mut b) = crate::sys::LocalStream::pair().unwrap();
        let mut cn = Conn::new(crate::proto::Stream::Local(a));
        let mut st = PanelState::new();
        st.want_procs = true;
        st.want_sensors = true;
        let mut info = Info::default();
        // the host's info has not arrived: nothing is sent
        info.set(b"");
        st.maybe_request(&mut cn, &info, 1);
        b.set_read_timeout(Some(std::time::Duration::from_millis(50))).unwrap();
        let mut buf = [0u8; 64];
        assert!(std::io::Read::read(&mut b, &mut buf).is_err());
        // the info offers both: `p` (key, n, no pids) and `n`
        info.set(b"host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n");
        st.on_key(b'm', &info);
        st.maybe_request(&mut cn, &info, 1);
        b.set_read_timeout(Some(std::time::Duration::from_millis(500))).unwrap();
        let mut got = Vec::new();
        while got.len() < 15 {
            let n = std::io::Read::read(&mut b, &mut buf).unwrap();
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(&got[..5], &[6, 0, 0, 0, b'p']);
        assert_eq!(got[5], Key::Mem as u8);
        assert!(u16::from_le_bytes([got[6], got[7]]) >= 40);
        assert_eq!(&got[8..10], &[0, 0], "no pid list");
        assert_eq!(&got[10..15], &[1, 0, 0, 0, b'n']);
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

    #[test]
    fn interactive_proc_filter_tree_collapse_detail_pause_and_reverse() {
        let mut st = PanelState::new();
        let mut info = Info::default();
        info.set(b"procs=cpu,mem,disk,energy\n");
        let payload = b"sort=cpu\nkeys=cpu,mem\nprocs=3\nwindow=2.00\n\n\
            100\tmac\t50.0\t209715200\t-\t-\t-\t-\t-\tparent\t/bin/parent --flag\t1\tR\t4\n\
            101\tmac\t20.0\t104857600\t-\t-\t-\t-\t-\tchild-a\t/bin/child-a\t100\tS\t2\n\
            102\tmac\t5.0\t52428800\t-\t-\t-\t-\t-\tother\t/bin/other\t1\tS\t1\n";
        st.on_procs(payload);
        assert_eq!(st.rows[0].ppid, 1);
        assert_eq!(st.rows[0].state, 'R');
        assert_eq!(st.rows[0].threads, 4);
        // tree view + collapse aggregates child CPU and mem onto parent
        assert!(st.on_key(b't', &info));
        let v = st.build_view();
        assert_eq!(v.len(), 3);
        assert_eq!(v[1].row.pid, 101);
        assert!(v[1].prefix.contains("└─"));
        st.selected_pid = Some(100);
        assert!(st.on_key(b'x', &info));
        let vc = st.build_view();
        assert_eq!(vc.len(), 2);
        assert_eq!(vc[0].collapsed_n, 1);
        assert_eq!(vc[0].row.cpu, Some(70.0));
        assert_eq!(vc[0].row.mem, Some(314_572_800.0));
        // exit tree, test filter + reverse + pause + mem%
        assert!(st.on_key(b't', &info));
        assert!(st.on_key(b'/', &info));
        for ch in b"child\r" {
            assert!(st.on_key(*ch, &info));
        }
        assert!(!st.filter_edit && st.filter == "child");
        assert_eq!(st.build_view().len(), 1);
        assert!(st.on_esc()); // clears filter
        assert!(st.filter.is_empty());
        assert!(!st.on_key(b'v', &info)); // no longer a key
        assert!(st.on_key(b'c', &info)); // the active sort key again: reverse
        assert_eq!(st.build_view()[0].row.pid, 102);
        assert!(st.on_key(b' ', &info)); // pause ignores new snapshots
        st.on_procs(b"sort=cpu\nkeys=cpu\nprocs=0\nwindow=2.00\n\n");
        assert_eq!(st.rows.len(), 3);
        assert!(st.on_key(b'%', &info));
        assert!(st.mem_pct);
    }

    /// The readings that do not all fit: an alarm, the hottest, the nearest
    /// to their limit; at privacy 2 a reading keeps its number.
    #[test]
    fn urgent_sensors_come_first() {
        let p = "t=1\n\nfans\tfront\trpm\t900\t3000\nfans\trear\trpm\t800\t900\nfans\tpump\trpm\t1200\n\
                 drives\tssd\tC\t71\ndrives\tssd life\t%\t99\ndrives\thours\tmin\t12000\ndrives\talarm\tago\t0\n\
                 power\t12V\tV\t12\npower\ttotal\tW\t300\npower\tcore\tV\t13\n";
        let mut st = PanelState::new();
        st.on_sensors(p.as_bytes());
        let labels = |g: &str| {
            let ents: Vec<Reading> = st.ents.iter().filter(|e| e.group.name() == g).cloned().collect();
            by_urgency(&ents).iter().map(|&i| ents[i].label.clone()).collect::<Vec<_>>()
        };
        assert_eq!(labels("fans"), ["rear", "front", "pump"]);
        assert_eq!(labels("drives"), ["alarm", "ssd", "ssd life", "hours"]);
        assert_eq!(labels("power"), ["core", "12V", "total"]);
        let cfg = crate::config::Config::default();
        let mut tui = State::new(&cfg);
        tui.hosts.push(crate::config::Host::new("h", "unix:/tmp/h.sock"));
        tui.pv = st;
        let mut s = Screen::default();
        s.resize(30, 10);
        let cx = btop::Ctx { privacy: 2, ..btop::Ctx::DEFAULT };
        sensors_box(&mut tui, &cx, &mut s, Rect { x: 0, y: 0, w: 30, h: 9 }, false);
        let all: String = s.back.chunks(30).map(|l| l.iter().map(|c| c.ch).collect::<String>() + "\n").collect();
        // 7 rows: 3 headers and 4 readings, the rear fan being the second one
        assert!(all.contains("fans 2") && all.contains("drives 4") && !all.contains("fans 1 "), "{all}");
    }

    /// Rows `(pid, ppid, name)` with 1 % CPU, 1 byte of memory, one thread,
    /// network rates, CPU time and GPU each, of `total` processes.
    fn with_rows(rows: &[(i32, i32, &str)], total: usize) -> PanelState {
        let mut st = PanelState::new();
        let mut p = format!("sort=cpu\nkeys=cpu,mem,net,time\nprocs={total}\nwindow=2.00\n\n");
        for (pid, ppid, name) in rows {
            p.push_str(&format!("{pid}\tu\t1\t1\t-\t-\t1\t1\t-\t{name}\t\t{ppid}\tS\t1\t1\n"));
        }
        st.on_procs(p.as_bytes());
        for r in &mut st.rows {
            r.gpu = Some(1.0);
            r.gpu_mem = Some(1);
        }
        st
    }

    fn pids(st: &mut PanelState) -> Vec<i32> {
        st.build_view().iter().map(|v| v.row.pid).collect()
    }

    /// The tree shows every row once: matches under a folded row, rows
    /// deeper than it draws, circles of parents; `u` keeps its order.
    #[test]
    fn the_tree_loses_no_row() {
        let mut st = with_rows(&[(10, 1, "top"), (11, 10, "mid"), (12, 11, "leaf"), (13, 10, "mid")], 4);
        st.tree = true;
        st.collapsed.insert(10);
        let v = st.build_view();
        let r = &v[0].row;
        assert_eq!((v.len(), v[0].collapsed_n), (1, 3));
        // every number that is added up for a group is for a folded row
        assert_eq!((r.cpu, r.mem, r.rx, r.tx, r.time), (Some(4.0), Some(4.0), Some(4.0), Some(4.0), Some(4.0)));
        assert_eq!((r.gpu, r.gpu_mem, r.threads), (Some(4.0), Some(4), 4));
        // a filter finds what is folded; the leaf hangs on its nearest shown ancestor
        st.filter = "leaf".into();
        assert_eq!(pids(&mut st), [12]);
        st.filter = "!^(top|leaf)$".into();
        let v = st.build_view();
        assert_eq!(v.iter().map(|v| (v.row.pid, v.prefix.as_str())).collect::<Vec<_>>(), [(10, ""), (12, "└─")]);
        // deeper than the tree is drawn
        let deep: Vec<(i32, i32, &str)> = (0..100).map(|i| (100 + i, 99 + i, "d")).collect();
        let mut st = with_rows(&deep, 100);
        st.tree = true;
        assert_eq!(pids(&mut st), (100..200).collect::<Vec<_>>());
        // a circle, one with a tail, and a process that is its own parent
        let mut st = with_rows(&[(1, 2, "a"), (2, 1, "b"), (3, 2, "c"), (4, 4, "d")], 4);
        st.tree = true;
        let mut got = pids(&mut st);
        got.sort_unstable();
        assert_eq!(got, [1, 2, 3, 4]);
        st.collapsed.extend([1, 2]);
        assert_eq!(st.build_view().iter().map(|v| 1 + v.collapsed_n).sum::<usize>(), 4);
        // lazy sort holds the order of siblings
        let mut st = with_rows(&[(5, 1, "a"), (6, 1, "b"), (7, 6, "c"), (8, 6, "d")], 4);
        st.tree = true;
        st.sticky = true;
        st.view_pids = vec![6, 8, 7, 5];
        assert_eq!(pids(&mut st), [6, 8, 7, 5]);
    }

    /// What works on the rows received says when there are more.
    #[test]
    fn a_partial_list_says_so() {
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.have_data = true;
        st.hosts.push(crate::config::Host::new("h", "unix:/tmp/h.sock"));
        st.info.set(b"procs=cpu,mem\n");
        st.pv = with_rows(&[(10, 1, "aa"), (11, 10, "ab")], 900);
        let draw = |st: &mut State, w: usize, bare: bool| {
            let mut s = Screen::default();
            s.resize(w, 14);
            let cx = btop::Ctx { bare, ..btop::Ctx::DEFAULT };
            proc_box(st, &cx, &mut s, Rect { x: 0, y: 0, w, h: 14 }, false);
            s.back.iter().map(|c| c.ch).collect::<String>()
        };
        assert!(!draw(&mut st, 90, false).contains("top 2/900"), "the plain list is the top rows");
        for k in *b"otcHG" {
            let info = st.info.clone();
            assert!(st.pv.on_key(k, &info));
            let t = draw(&mut st, 90, false);
            assert!(t.contains("top 2/900"), "{}: {t}", k as char);
            assert!(draw(&mut st, 60, true).contains("top 2/900"), "{} on a phone", k as char);
            st.pv.on_key(k, &info);
        }
        st.pv.filter = "a".into();
        assert!(draw(&mut st, 90, false).contains("2 processes (top 2/900)"));
        st.pv.filter = "zz".into();
        assert!(draw(&mut st, 90, false).contains("no match in the top 2 of 900"));
        st.pv.filter = "!(".into();
        assert!(draw(&mut st, 90, false).contains("not a regular expression"));
        // all of them received: nothing to say
        st.pv.hdr.procs = 2;
        st.pv.filter = "a".into();
        assert!(!draw(&mut st, 90, false).contains("top 2"));
    }

    /// At privacy 1 the filter sees what the screen shows, no more.
    #[test]
    fn the_filter_does_not_search_what_privacy_hides() {
        let mut st = with_rows(&[(10, 1, "python3"), (11, 1, "sshd")], 2);
        st.rows[0].args = "python3 secret.py".into();
        st.rows[0].cgroup = "docker:abc".into();
        st.rows[1].name = "/home/u/secret/tool".into();
        let n = |st: &mut PanelState, privacy: u8, f: &str| {
            st.filter = f.into();
            let cx = btop::Ctx { privacy, ..btop::Ctx::DEFAULT };
            assert_eq!(PanelState::groups_of(&st.rows, st, &cx).len(), PanelState::view_of(&st.rows, st, &cx).len());
            PanelState::view_of(&st.rows, st, &cx).len()
        };
        for (f, at0, at1, at2) in [("secret", 2, 0, 0), ("docker", 1, 0, 0), ("python", 1, 1, 0), ("!^u$", 2, 0, 0), ("11", 1, 1, 1)] {
            assert_eq!([n(&mut st, 0, f), n(&mut st, 1, f), n(&mut st, 2, f)], [at0, at1, at2], "{f}");
        }
    }

    /// `H` leaves out kthreadd and its threads, not what only has their pids.
    #[test]
    fn kernel_threads_can_be_hidden() {
        let mut st = with_rows(&[(1, 0, "systemd"), (2, 0, "kthreadd"), (3, 2, "kworker/0:1"), (4, 1, "sshd")], 4);
        for i in [1, 2] {
            st.rows[i].mem = Some(0.0);
        }
        let info = Info::default();
        assert!(st.on_key(b'H', &info));
        assert_eq!(pids(&mut st), [1, 4]);
        st.rows[1].mem = Some(4096.0); // pid 2 of a container
        assert_eq!(pids(&mut st), [1, 2, 4]);
        assert!(st.on_key(b'H', &info));
        assert_eq!(pids(&mut st).len(), 4);
    }

    /// A selected process that falls out of the top rows is asked for by
    /// its pid and stays, until it has exited.
    #[test]
    fn a_selected_process_is_followed_below_the_top_rows() {
        use crate::proto::Conn;
        let mut st = with_rows(&[(10, 1, "busy"), (11, 1, "mine")], 900);
        st.selected_pid = Some(11);
        let top = b"sort=cpu\nkeys=cpu\nprocs=900\nwindow=2.00\n\n10\tu\t9\t1\t-\t-\t-\t-\t-\tbusy\t\t1\tS\t1\n";
        st.on_procs(top);
        assert_eq!(st.rows.iter().map(|r| r.pid).collect::<Vec<_>>(), [10, 11], "its last row until the answer");
        assert_eq!((st.top_rows(), st.partial_total_procs()), (1, Some(900)));
        let (a, mut b) = sys::LocalStream::pair().unwrap();
        let mut cn = Conn::new(crate::proto::Stream::Local(a));
        let mut info = Info::default();
        info.set(b"procs=cpu\n");
        st.want_procs = true;
        st.p_req_ns = 0;
        st.maybe_request(&mut cn, &info, 2);
        let mut buf = [0u8; 64];
        let n = std::io::Read::read(&mut b, &mut buf).unwrap();
        let mut want = Vec::new();
        crate::proto::procs::request_frame(&mut want, Default::default(), MAX_ROWS as u16);
        crate::proto::procs::request_pids_frame(&mut want, Default::default(), 1, &[11]).unwrap();
        assert_eq!(&buf[..n], want);
        st.on_procs(b"sort=cpu\nkeys=cpu\nprocs=900\nwindow=2.00\npids=1\n\n11\tu\t0.5\t1\t-\t-\t-\t-\t-\tmine\t\t1\tS\t1\n");
        assert_eq!((st.rows.len(), st.rows[1].cpu, st.hdr.by_pid), (2, Some(0.5), false));
        // exited: the answer for its pid is empty
        st.on_procs(top);
        st.on_procs(b"sort=cpu\nkeys=cpu\nprocs=900\nwindow=2.00\npids=1\n\n");
        assert_eq!(st.rows.len(), 1);
        // not all that many processes: it is simply gone
        st.on_procs(b"sort=cpu\nkeys=cpu\nprocs=1\nwindow=2.00\n\n10\tu\t9\t1\t-\t-\t-\t-\t-\tbusy\t\t1\tS\t1\n");
        assert!(st.rows.len() == 1 && !st.off_top);
    }

    /// TUI-1: the filter also finds processes below the top rows, where the
    /// daemon can look for a name.
    #[test]
    fn the_filter_finds_names_below_the_top_rows() {
        use crate::proto::Conn;
        let mut st = with_rows(&[(10, 1, "busy"), (11, 1, "pgtop")], 900);
        let (a, mut b) = sys::LocalStream::pair().unwrap();
        let mut cn = Conn::new(crate::proto::Stream::Local(a));
        let mut asked = |st: &mut PanelState, info: &str| {
            let mut i = Info::default();
            i.set(info.as_bytes());
            (st.want_procs, st.p_req_ns) = (true, 0);
            st.maybe_request(&mut cn, &i, 2);
            let mut buf = [0u8; 64];
            let n = std::io::Read::read(&mut b, &mut buf).unwrap();
            buf[..n].to_vec()
        };
        let new = "procs=cpu\ncaps=changes,procs-name\n";
        let plain = |n: u16| {
            let mut w = Vec::new();
            crate::proto::procs::request_frame(&mut w, Default::default(), n);
            w
        };
        let mut named = plain(MAX_ROWS as u16);
        crate::proto::procs::request_named_frame(&mut named, Default::default(), MAX_ROWS as u16, "pg").unwrap();
        // no filter, an older daemon, an expression: the top rows only
        assert_eq!(asked(&mut st, new), plain(40));
        for (f, info) in [("pg", "procs=cpu\n"), ("!pg", new)] {
            st.filter = f.into();
            assert_eq!(asked(&mut st, info), plain(MAX_ROWS as u16), "{f}");
        }
        st.filter = "pg".into();
        assert_eq!(asked(&mut st, new), named);
        let row = |pid: i32, cpu: f32, name: &str| format!("{pid}\tu\t{cpu}\t1\t-\t-\t-\t-\t-\t{name}\t\t1\tS\t1\n");
        let head = "sort=cpu\nkeys=cpu\nprocs=900\nwindow=2.00\n";
        let top = format!("{head}\n{}{}", row(10, 9.0, "busy"), row(11, 8.0, "pgtop"));
        let found = format!("{head}matches=3\n\n{}{}{}", row(11, 8.0, "pgtop"), row(12, 0.5, "pg"), row(13, 0.2, "pgbouncer"));
        for _ in 0..2 {
            st.on_procs(top.as_bytes());
            st.on_procs(found.as_bytes());
            assert_eq!(pids(&mut st), [11, 12, 13]);
            assert_eq!((st.top_rows(), st.partial_total_procs()), (2, Some(900)));
            // one point each a round (the fixture gave the first two one)
            let n = st.proc_hist[&10].len();
            assert_eq!((st.proc_hist[&11].len(), st.proc_hist[&12].len()), (n, n - 1));
        }
        // they stay until the next answer, also with one of them selected
        st.on_procs(top.as_bytes());
        assert_eq!(pids(&mut st), [11, 12, 13]);
        st.selected_pid = Some(13);
        st.on_procs(top.as_bytes());
        assert!(st.off_top);
        st.on_procs(format!("{head}pids=1\n\n{}", row(13, 0.7, "pgbouncer")).as_bytes());
        st.on_procs(format!("{head}matches=2\n\n{}", row(12, 0.5, "pg")).as_bytes());
        assert_eq!(pids(&mut st), [11, 13, 12]);
        // without the filter they go
        st.selected_pid = None;
        st.filter.clear();
        asked(&mut st, new);
        st.on_procs(top.as_bytes());
        assert_eq!(pids(&mut st), [10, 11]);
    }

    #[test]
    fn scope_filter_time_column_and_totals() {
        let mut st = PanelState::new();
        let mut info = Info::default();
        info.set(b"procs=cpu,mem,disk,energy,time\ncores=4\n");
        st.me = "mac".into();
        let payload = b"sort=time\nkeys=cpu,mem,time\nprocs=3\nwindow=2.00\n\n\
            100\tmac\t50.0\t1024\t-\t-\t-\t-\t-\tmine\t\t1\tR\t4\t3725.50\t1048576\t2048\t-\t-\n\
            101\troot\t20.0\t1024\t-\t-\t-\t-\t-\ttheirs\t\t1\tS\t2\t61.25\t-\t-\t-\t-\n\
            102\tmac\t5.0\t1024\t-\t-\t-\t-\t-\tshort-row\t\t1\tS\t1\n";
        st.on_procs(payload);
        assert!(st.hdr.keys[Key::Time as usize]);
        assert_eq!(st.rows[0].time, Some(3725.5));
        assert_eq!(st.rows[0].rdtot, Some(1048576.0));
        assert_eq!(st.rows[1].rdtot, None);
        assert_eq!(st.rows[2].time, None); // a short row: missing columns read as -
        // T sorts by TIME+ (offered), twice reverses
        assert!(st.on_key(b'T', &info));
        assert_eq!(st.key, Key::Time);
        assert!(st.on_key(b'T', &info));
        assert!(st.reverse);
        st.reverse = false;
        // o: only the local user's processes, flat and tree
        assert!(st.on_key(b'o', &info));
        assert_eq!(st.want_rows(), MAX_ROWS);
        let v: Vec<i32> = st.build_view().iter().map(|r| r.row.pid).collect();
        assert_eq!(v, vec![100, 102]);
        st.tree = true;
        let v: Vec<i32> = st.build_view().iter().map(|r| r.row.pid).collect();
        assert_eq!(v, vec![100, 102]);
        st.tree = false;
        assert!(st.on_key(b'o', &info));
        assert_eq!(st.build_view().len(), 3);
    }

    #[test]
    fn time_format_and_inspector_line() {
        assert_eq!(&*fmt_time(0.0), "0:00.00");
        assert_eq!(&*fmt_time(83.456), "1:23.45");
        assert_eq!(&*fmt_time(3725.5), "1h02m");
        assert_eq!(&*fmt_time(400_000.0), "4d15h");
        assert_eq!(&*fmt_time(f64::NAN), "0:00.00");
        let d =
            procs::Inspect { nice: Some(5), fds: Some(10), sockets: 2, files: 6, pipes: 1, arch: Some("Intel"), idle_wakeups: Some(900), ..Default::default() };
        let l = inspect_line(&btop::Ctx::DEFAULT, &d, Some(12.4));
        #[cfg(unix)]
        assert_eq!(l, "nice 5 · 10 fds (2 sock 6 file 1 pipe) · Intel · 12 wakeups/s");
        #[cfg(windows)]
        assert_eq!(l, "priority below normal · 10 handles · Intel · 12 wakeups/s");
        let d = procs::Inspect { anon: Some(2 << 20), file: Some(1 << 20), shmem: Some(0), swap: Some(0), ctx: Some((7, 3)), ..Default::default() };
        let l = inspect_line(&btop::Ctx::DEFAULT, &d, None);
        assert!(l.starts_with("private 2") && l.contains(" shared 0") && !l.contains("swap") && l.ends_with("ctxsw 7/3"), "{l}");
    }

    #[test]
    fn group_rollup_aggregates_metrics_sorts_and_falls_back_to_program_name() {
        let mut st = PanelState::new();
        let mut info = Info::default();
        info.set(b"procs=cpu,mem,disk,net,energy,time\ncores=8\n");
        let payload = b"sort=cpu\nkeys=cpu,mem,disk,net,energy,time\nprocs=5\nwindow=2.00\n\n\
            100\troot\t30.0\t1000\t100\t200\t10\t20\t1.500\tnginx\tnginx -g off\t1\tR\t4\t10.00\t1000\t2000\t50\t60\t10.0\t-\t-\t-\t-\t-\t536870912\tdocker:a1b2c3d4e5f6\n\
            101\twww\t20.0\t2000\t50\t100\t5\t15\t0.500\tphp-fpm\tphp-fpm\t1\tS\t6\t25.00\t500\t1000\t25\t35\t15.0\t-\t-\t-\t-\t-\t1073741824\tdocker:a1b2c3d4e5f6\n\
            200\tpg\t10.0\t9000\t500\t500\t-\t-\t3.000\tpostgres\tpostgres\t1\tS\t8\t100.00\t9000\t9000\t-\t-\t-\t-\t-\t-\t-\t-\t-\tpostgresql.service\n\
            300\tmac\t40.0\t500\t-\t-\t-\t-\t0.250\trustc\trustc a.rs\t1\tR\t2\t5.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
            301\tmac\t35.0\t700\t-\t-\t-\t-\t0.250\trustc\trustc b.rs\t1\tR\t3\t6.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n";
        st.on_procs(payload);

        // Toggle Group mode with `G` (mutually exclusive with `t`)
        assert!(st.on_key(b't', &info));
        assert!(st.tree && !st.grouped);
        assert!(st.on_key(b'G', &info));
        assert!(st.grouped && !st.tree);
        assert_eq!(st.want_rows(), MAX_ROWS);

        // Default sort (CPU): rustc (75%) > docker:a1b2c3d4e5f6 (50%) > postgresql.service (10%)
        let groups = st.build_groups();
        assert_eq!(groups.len(), 3);
        assert_eq!((groups[0].id.key.as_str(), groups[0].id.is_cgroup, groups[0].count), ("rustc", false, 2));
        assert_eq!((groups[1].id.key.as_str(), groups[1].id.is_cgroup, groups[1].count), ("docker:a1b2c3d4e5f6", true, 2));
        assert_eq!((groups[2].id.key.as_str(), groups[2].id.is_cgroup, groups[2].count), ("postgresql.service", true, 1));

        // Verify full metric aggregation on the Docker container group
        let dk = &groups[1];
        assert_eq!(dk.agg.cpu, Some(50.0));
        assert_eq!(dk.agg.mem, Some(3000.0));
        assert_eq!(dk.agg.rd, Some(150.0));
        assert_eq!(dk.agg.wr, Some(300.0));
        assert_eq!(dk.agg.rx, Some(15.0));
        assert_eq!(dk.agg.tx, Some(35.0));
        assert_eq!(dk.agg.watts, Some(2.0));
        assert_eq!(dk.agg.gpu, Some(25.0));
        assert_eq!(dk.agg.gpu_mem, Some(1_610_612_736));
        assert_eq!(dk.agg.threads, 10);
        assert_eq!(dk.agg.time, Some(35.0));
        assert_eq!(dk.agg.user, "multi");
        assert_eq!(dk.members.iter().map(|m| m.pid).collect::<Vec<_>>(), vec![100, 101]);

        // Program-name fallback group (`rustc`) keeps single user
        assert_eq!(groups[0].agg.user, "mac");
        assert_eq!(groups[0].agg.threads, 5);
        assert_eq!(groups[0].agg.cpu, Some(75.0));
        assert_eq!(groups[0].agg.mem, Some(1200.0));

        // Sort by Mem -> postgresql.service (9000) first
        assert!(st.on_key(b'm', &info));
        assert_eq!(st.build_groups()[0].id.key, "postgresql.service");

        // Sort by Disk -> postgresql.service (1000) first, docker (450) second
        assert!(st.on_key(b'd', &info));
        let g = st.build_groups();
        assert_eq!((g[0].id.key.as_str(), g[1].id.key.as_str()), ("postgresql.service", "docker:a1b2c3d4e5f6"));

        // Sort by Energy -> postgresql.service (3.0W) > docker (2.0W) > rustc (0.5W)
        assert!(st.on_key(b'e', &info));
        let g = st.build_groups();
        assert_eq!(g.iter().map(|x| x.id.key.as_str()).collect::<Vec<_>>(), vec!["postgresql.service", "docker:a1b2c3d4e5f6", "rustc"]);

        // Sort by Time -> postgresql.service (100s) > docker (35s) > rustc (11s)
        assert!(st.on_key(b'T', &info));
        let g = st.build_groups();
        assert_eq!(g.iter().map(|x| x.id.key.as_str()).collect::<Vec<_>>(), vec!["postgresql.service", "docker:a1b2c3d4e5f6", "rustc"]);

        // Filter by cgroup substring
        st.filter = "docker".into();
        let gf = st.build_groups();
        assert_eq!(gf.len(), 1);
        assert_eq!((gf[0].id.key.as_str(), gf[0].count), ("docker:a1b2c3d4e5f6", 2));
        st.filter.clear();
    }

    #[test]
    fn group_view_rendering_detail_card_expansion_privacy_and_narrow_widths() {
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.have_data = true;
        st.info.set(b"host=srv0\nos=linux\ncores=8\nprocs=cpu,mem,disk,energy,time\n");
        let payload = b"sort=cpu\nkeys=cpu,mem,disk,energy,time\nprocs=4\nwindow=2.00\n\n\
            100\troot\t40.0\t209715200\t1024\t2048\t-\t-\t2.000\tpython3\tpython3 train.py\t1\tR\t4\t120.00\t4096\t8192\t-\t-\t35.0\t-\t-\t-\t-\t-\t2147483648\tdocker:a1b2c3d4e5f6\n\
            101\troot\t25.0\t104857600\t512\t512\t-\t-\t1.000\tworker\t/home/u/secret-worker\t100\tR\t2\t60.00\t1024\t1024\t-\t-\t15.0\t-\t-\t-\t-\t-\t1073741824\tdocker:a1b2c3d4e5f6\n\
            200\tpg\t12.0\t536870912\t-\t-\t-\t-\t0.500\tpostgres\tpostgres -D /var/lib/pg\t1\tS\t6\t900.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tpostgresql.service\n\
            300\tmac\t5.0\t52428800\t-\t-\t-\t-\t0.100\tsecret-app\t/home/u/secret-app\t1\tS\t1\t10.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n";
        st.pv.on_procs(payload);

        // 1. Normal mode detail card shows Linux cgroup alongside GPU/VRAM.
        st.pv.selected_pid = Some(100);
        st.pv.detail = true;
        let out_flat = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 18);
        assert!(out_flat.contains("cgroup docker:a1b2c3d4e5f6"), "expected cgroup in detail card:\n{out_flat}");
        assert!(st.hits.has(Act::Key(b'G')), "expected clickable Grp header toggle");

        // Privacy mode anonymizes cgroup in normal detail card too.
        let anon = crate::tui::anon::Anon::new();
        let cx_priv1 = btop::Ctx::new(&btheme::DEFAULT_THEME, &btheme::Opts::DEFAULT, 1, &anon);
        let out_flat_priv = render_proc_box(&mut st, &cx_priv1, 90, 18);
        assert!(!out_flat_priv.contains("docker:a1b2c3d4e5f6"), "cgroup leaked at privacy=1:\n{out_flat_priv}");
        assert!(out_flat_priv.contains("cgroup group "), "expected anonymized cgroup:\n{out_flat_priv}");

        // 2. Group mode renders header tag, member counts, and allows Enter detail + x expansion.
        assert!(st.pv.on_key(b'G', &st.info));
        let out_grp = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 18);
        assert!(out_grp.contains("docker:a1b2c3d4e5f6 (2)"), "expected docker group with count:\n{out_grp}");
        assert!(out_grp.contains("postgresql.service (1)"), "expected systemd group with count:\n{out_grp}");
        assert!(out_grp.contains("secret-app (1)"), "expected program fallback group:\n{out_grp}");
        assert!(st.hits.has(Act::ProcGroup(0)), "expected clickable group row");

        // Enter selects top group and opens group detail card with member PIDs + summed GPU/VRAM.
        assert!(st.pv.on_key(b'\r', &st.info));
        assert_eq!(st.pv.selected_group, Some(GroupId { is_cgroup: true, key: "docker:a1b2c3d4e5f6".into() }));
        assert!(st.pv.detail);
        let out_gd = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 18);
        assert!(out_gd.contains("docker:a1b2c3d4e5f6 (2 procs)"), "expected group detail header:\n{out_gd}");
        assert!(out_gd.contains("pids: 100 python3") && out_gd.contains("101 worker"), "expected member pids:\n{out_gd}");
        assert!(out_gd.contains("GPU 50.0% · VRAM 3.0 GiB"), "expected summed GPU+VRAM in group detail:\n{out_gd}");

        // `x` expands group members inline underneath the group header.
        assert!(st.pv.on_key(b'x', &st.info));
        let out_exp = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 22);
        assert!(out_exp.contains("├─ 100 python3") && out_exp.contains("└─ 101 worker"), "expected expanded members:\n{out_exp}");
        assert!(st.hits.has(Act::ProcRow(100)), "expected clickable expanded member row");

        // Clearing selection after expanding and pressing Enter at line index 3
        // (`postgresql.service` header, shifted down by the 2 expanded members)
        // resolves via `view_line_groups` to `postgresql.service`, not `view_groups[3]`.
        st.pv.detail = false;
        st.pv.selected_group = None;
        st.pv.scroll = 3;
        assert!(st.pv.on_key(b'\r', &st.info));
        assert_eq!(st.pv.selected_group, Some(GroupId { is_cgroup: true, key: "postgresql.service".into() }));
        st.pv.scroll = 0;

        // Scrolling selection moves down to next group (`secret-app`).
        st.pv.scroll_by(1);
        assert_eq!(st.pv.selected_group, Some(GroupId { is_cgroup: false, key: "secret-app".into() }));

        // Privacy mode (1 and 2) anonymizes cgroup labels, home-dir apps, and member names.
        let out_gp1 = render_proc_box(&mut st, &cx_priv1, 90, 20);
        assert!(!out_gp1.contains("docker:a1b2c3d4e5f6"), "docker cgroup leaked at privacy=1:\n{out_gp1}");
        assert!(!out_gp1.contains("postgresql.service"), "systemd unit leaked at privacy=1:\n{out_gp1}");
        assert!(!out_gp1.contains("secret-app"), "home-dir app leaked at privacy=1:\n{out_gp1}");
        assert!(!out_gp1.contains("worker"), "home-dir member leaked at privacy=1:\n{out_gp1}");
        assert!(out_gp1.contains("group 1") && out_gp1.contains("group 2"), "expected anonymized groups:\n{out_gp1}");

        // Narrow/mobile terminal widths render cleanly with zero clipping and no duplicate grp tag.
        for (w, h) in [(40, 18), (44, 24), (56, 16)] {
            let cx_bare = btop::Ctx { bare: w < btop::BARE_BELOW, ..btop::Ctx::DEFAULT };
            let out_mob = render_proc_box(&mut st, &cx_bare, w, h);
            let hdr_line = out_mob.lines().next().unwrap_or("");
            assert!(!hdr_line.contains("┐grp┌"), "no duplicate grp badge on narrow {w}x{h}: {hdr_line}");
        }
    }

    #[test]
    fn group_composite_identity_partial_rollup_and_500_member_expansion() {
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.have_data = true;
        st.info.set(b"host=srv1\nos=linux\ncores=8\nprocs=cpu,mem\n");
        // Both a custom cgroup `worker` (2 procs) and ungrouped program `worker` (2 procs)
        // plus hdr.procs = 1200 > 4 rows -> partial top-4 rollup disclosure.
        let payload = b"sort=cpu\nkeys=cpu,mem\nprocs=1200\nunreadable=0\nwindow=2.00\n\n\
            10\tu\t50.0\t2000\t-\t-\t-\t-\t-\ta\t\t1\tR\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tworker\n\
            11\tu\t10.0\t1000\t-\t-\t-\t-\t-\tb\t\t1\tS\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tworker\n\
            20\tu\t20.0\t500\t-\t-\t-\t-\t-\tworker\t\t1\tS\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
            21\tu\t15.0\t500\t-\t-\t-\t-\t-\tworker\t\t1\tS\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n";
        st.pv.on_procs(payload);
        assert!(st.pv.on_key(b'G', &st.info));

        let out = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 18);
        assert!(out.contains("top 4/1200 procs"), "expected partial rollup badge in footer:\n{out}");

        // Select the second group (ungrouped program `worker`) and expand ONLY it:
        // cgroup `worker` stays collapsed and unselected.
        st.pv.select_group_idx(1);
        assert_eq!(st.pv.selected_group, Some(GroupId { is_cgroup: false, key: "worker".into() }));
        assert!(st.pv.on_key(b'x', &st.info));
        assert!(st.pv.on_key(b'\r', &st.info));
        let out2 = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 20);
        assert!(out2.contains("app top-4"), "expected app group detail card, not cgroup:\n{out2}");
        assert!(out2.contains("├─ 20 worker") && out2.contains("└─ 21 worker"), "expected only app worker expanded:\n{out2}");
        assert!(!out2.contains("├─ 10 a"), "cgroup worker must remain collapsed:\n{out2}");

        // Expanding a 500-member group preserves all 501 lines and makes all reachable via max_scroll.
        let mut big = String::from("sort=cpu\nkeys=cpu,mem\nprocs=500\nwindow=2.00\n\n");
        for pid in 1..=500 {
            big.push_str(&format!("{pid}\tu\t1.0\t1024\t-\t-\t-\t-\t-\tw\t\t1\tS\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tdocker:abcdef123456\n"));
        }
        st.pv.on_procs(big.as_bytes());
        let id = GroupId { is_cgroup: true, key: "docker:abcdef123456".into() };
        st.pv.selected_group = Some(id.clone());
        st.pv.detail = false;
        st.pv.expanded_groups.clear();
        st.pv.expanded_groups.insert(id);
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 20);
        assert_eq!(st.pv.view_len, 501, "header + all 500 members must fit in glines");
        assert_eq!(st.pv.max_scroll(), 501 - st.pv.visible, "all 501 lines must be reachable");
    }

    #[test]
    fn mac_app_bundle_groups_helpers_and_ignores_cli_args() {
        // Verify groups_of merges main app + nested helper bundles (including hyphenated app
        // names) via `row.bundle` while keeping CLI processes with `.app/Contents/` arguments ungrouped.
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.info.set(b"host=mac\nos=macos\ncores=12\nprocs=cpu,mem\n");
        let payload = b"sort=cpu\nkeys=cpu,mem\nprocs=4\nwindow=2.00\n\n\
            100\tmac\t15.0\t2000\t-\t-\t-\t-\t-\tElectron\t/Applications/Visual Studio Code - Insiders.app/Contents/MacOS/Electron\t0\tS\t1\t10.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tVisual Studio Code - Insiders.app\n\
            101\tmac\t25.0\t3000\t-\t-\t-\t-\t-\tCode Helper\t/Applications/Visual Studio Code - Insiders.app/Contents/Frameworks/Code - Insiders Helper (Renderer).app/Contents/MacOS/Code - Insiders Helper (Renderer)\t0\tS\t1\t20.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tVisual Studio Code - Insiders.app\n\
            102\tmac\t10.0\t1000\t-\t-\t-\t-\t-\tcat\t/bin/cat Applications/Foo.app/Contents/Resources/config.json\t0\tS\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
            103\tmac\t5.0\t1000\t-\t-\t-\t-\t-\tzsh\t/bin/zsh\t0\tS\t1\t1.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n";
        st.pv.on_procs(payload);
        let groups = PanelState::groups_of(&st.pv.rows, &st.pv, &btop::Ctx::DEFAULT);
        assert_eq!(groups.len(), 3);
        assert_eq!((groups[0].id.key.as_str(), groups[0].id.is_cgroup, groups[0].count), ("Visual Studio Code - Insiders.app", false, 2));
        assert_eq!(groups[0].agg.cpu, Some(40.0));
        assert_eq!(groups[0].agg.mem, Some(5000.0));
        assert_eq!((groups[1].id.key.as_str(), groups[1].id.is_cgroup, groups[1].count), ("cat", false, 1));
        assert_eq!((groups[2].id.key.as_str(), groups[2].id.is_cgroup, groups[2].count), ("zsh", false, 1));
    }

    #[test]
    fn inspect_line_renders_macos_threads_and_csw() {
        let ins = procs::Inspect {
            nice: Some(0),
            fds: Some(12),
            sockets: 3,
            files: 7,
            pipes: 2,
            arch: Some("Apple"),
            threads: Some(9),
            idle_wakeups: Some(500),
            csw: Some(4200),
            ..Default::default()
        };
        let line = inspect_line(&btop::Ctx::DEFAULT, &ins, Some(15.0));
        assert!(line.contains("Apple · 9 thr · 15 wakeups/s"), "unexpected inspect line: {line}");
        assert!(line.ends_with(" · ctxsw 4200"), "expected ctxsw in inspect line: {line}");
    }

    /// TUI-076: narrow history snapshot, history aggregate, and cgroups tables drop optional
    /// columns cleanly instead of overflowing fixed column widths and clipping.
    #[test]
    fn history_and_cgroups_tables_do_not_clip_at_narrow_widths() {
        let cfg = crate::config::Config::default();
        let mut st = btop::tests::fake_state(&cfg, false);
        st.info.set(b"host=narrow\nos=linux\ncores=4\ncaps=top-procs\ncg.docker=/system.slice/docker.service\n");
        st.dir.set("cg.docker.cpu", 10, 420);
        st.dir.set("cg.docker.mem", 1, 512);
        st.tracks.sync(&st.dir.names);
        st.mode = crate::tui::Mode::H1;
        st.z.start = 1_700_000_000;
        st.z.end = 1_700_003_600;
        st.z.n = 10;
        st.top_hist = vec![crate::proto::top_procs::TopSnapshot::new(
            1_700_001_800,
            vec![
                crate::proto::top_procs::TopProc::new(4242, "alice", "very-long-worker-process")
                    .with_cpu(88.5)
                    .with_mem(256 * 1024 * 1024)
                    .with_rd(4096)
                    .with_wr(2048)
                    .with_gpu(12.5),
            ],
        )];

        // Aggregate history view across narrow widths (inner w = 16..38)
        for w in [18usize, 22, 26, 30, 34, 40] {
            let out = render_proc_box(&mut st, &btop::Ctx::DEFAULT, w, 8);
            assert!(out.contains("Cpu%"), "aggregate history missing Cpu% at w={w}:\n{out}");
        }

        // Snapshot history view (hovered timestamp selects nearest snapshot) across narrow widths
        st.graphs.items.push(crate::tui::input::GraphZone { x: 0, y: 0, w: 20, h: 4, kind: GraphKind::Cpu });
        st.hover = Some(GraphHover { kind: GraphKind::Cpu, col: 10 });
        for w in [18usize, 22, 26, 30, 34, 40] {
            let out = render_proc_box(&mut st, &btop::Ctx::DEFAULT, w, 8);
            assert!(out.contains("Cpu%"), "snapshot history missing Cpu% at w={w}:\n{out}");
        }
        st.hover = None;

        // Cgroups / Units table across narrow widths
        st.pv.units_mode = true;
        for w in [18usize, 22, 26, 30, 34, 40] {
            let out = render_proc_box(&mut st, &btop::Ctx::DEFAULT, w, 8);
            assert!(out.contains("Cpu%"), "cgroups table missing Cpu% at w={w}:\n{out}");
        }
    }

    /// TUI-079: cgroups sparkline scales across all 9 `BLOCKS` entries so peak values reach `'█'`.
    #[test]
    fn cgroups_sparkline_reaches_full_block_at_peak() {
        let cfg = crate::config::Config::default();
        let mut st = btop::tests::fake_state(&cfg, false);
        st.dir.set("cg.docker.cpu", 10, 1000);
        st.dir.set("cg.docker.mem", 1, 256);
        st.tracks.sync(&st.dir.names);
        let dir = &st.dir;
        for _ in 0..8 {
            st.tracks.push(&|n| dir.get(n));
        }
        st.pv.units_mode = true;
        let out = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 60, 8);
        let row = out.lines().find(|l| l.contains("docker")).expect("docker cgroup row");
        assert!(row.contains('█'), "peak cgroup sparkline should reach full block '█':\n{row}");
    }

    /// TUI-082: wide CJK characters in process filter edit fit inside narrow box without vanishing.
    #[test]
    fn cjk_proc_filter_badge_fits_narrow_box() {
        let cfg = crate::config::Config::default();
        let mut st = btop::tests::fake_state(&cfg, false);
        st.pv.filter_edit = true;
        st.pv.filter = "日本語テスト".into();
        let out = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 24, 12);
        let top_row = out.lines().next().unwrap_or("");
        assert!(top_row.contains("/…") && top_row.contains('_'), "CJK filter badge vanished:\n{top_row}");
    }

    /// TUI-084: opening proc detail pane clamps scroll using the shrunk table height on the same frame.
    #[test]
    fn opening_proc_detail_clamps_scroll_for_shrunk_table() {
        let cfg = crate::config::Config::default();
        let mut st = btop::tests::fake_state(&cfg, false);
        let mut payload = String::from("sort=cpu\nkeys=cpu,mem\n\n");
        for i in 1..=20 {
            let _ = std::fmt::Write::write_fmt(&mut payload, format_args!("{i}\tu\t{:.1}\t1000\t0\t0\t-\t-\t1\tproc{i}\tproc{i}\n", 21.0 - i as f64));
        }
        st.pv.on_procs(payload.as_bytes());
        st.pv.visible = 15; // stale previous-frame visible count before detail pane opens
        st.pv.scroll = 0;
        st.pv.selected_pid = Some(13); // row index 12 (off-screen once detail shrinks table)
        st.pv.detail = true;
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 80, 17);
        assert!(st.pv.scroll + st.pv.visible > 12, "selected row 12 off-screen: scroll={} visible={}", st.pv.scroll, st.pv.visible);
    }

    #[test]
    fn filter_cache_reuses_across_redraws_and_invalidates_on_every_mutation() {
        let cfg = crate::config::Config::default();
        let mut st = State::new(&cfg);
        st.have_data = true;
        st.info.set(b"host=srv\nos=linux\ncores=8\nprocs=cpu,mem\n");
        st.pv.me = "alice".into();
        let p1 = b"sort=cpu\nkeys=cpu,mem\nprocs=4\nwindow=2.00\n\n\
            10\talice\t50.0\t2048\t-\t-\t-\t-\t-\tpython3\tpython3 /home/alice/secret.py\t1\tR\t2\t10.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tapp.service\n\
            11\tbob\t30.0\t1024\t-\t-\t-\t-\t-\tworker\t/usr/bin/worker --prod\t1\tS\t1\t5.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\tworker.service\n\
            2\troot\t0.1\t0\t-\t-\t-\t-\t-\tkthreadd\t\t0\tS\t1\t0.10\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n\
            12\talice\t10.0\t4096\t-\t-\t-\t-\t-\tnode\t/usr/bin/node server.js\t1\tS\t1\t2.00\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\n";
        st.pv.on_procs(p1);
        st.pv.filter = "!python|node".into();

        // First draw compiles pattern and builds matched rows once.
        let out1 = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out1.contains("python3") && out1.contains("node") && !out1.contains("worker"));
        let (c0, r0) = (st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds);
        assert_eq!((c0, r0), (1, 1));

        // Repeated redraws (scrolling, reverse, tree, grouped, sort key) reuse BOTH pattern and matched cache.
        st.pv.scroll_by(1);
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        let info = st.info.clone();
        assert!(st.pv.on_key(b't', &info));
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(st.pv.on_key(b'G', &info));
        let out_g = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out_g.contains("app.service") && out_g.contains("node") && !out_g.contains("worker"));
        assert!(st.pv.on_key(b'G', &info));
        assert!(st.pv.on_key(b'm', &info));
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert_eq!((st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds), (1, 1), "redraws/view toggles must not recompile or re-filter");

        // Filter edit invalidates both pattern and matched cache.
        st.pv.filter = "!worker|kthreadd".into();
        let out2 = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out2.contains("worker") && out2.contains("kthreadd") && !out2.contains("python3"));
        assert_eq!((st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds), (2, 2));

        // hide_kernel invalidates matched cache without recompiling pattern.
        assert!(st.pv.on_key(b'H', &info));
        let out_hk = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out_hk.contains("worker") && st.pv.view_pids == [11], "kthreadd must be hidden: pids={:?}", st.pv.view_pids);
        assert_eq!((st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds), (2, 3));
        assert!(st.pv.on_key(b'H', &info));

        // scope_mine invalidates matched cache without recompiling pattern.
        assert!(st.pv.on_key(b'o', &info));
        let out_mine = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out_mine.contains("no matching processes"));
        assert_eq!((st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds), (2, 4));
        assert!(st.pv.on_key(b'o', &info));

        // Privacy change invalidates matched cache without recompiling pattern.
        st.pv.filter = "secret".into();
        let out_p0 = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out_p0.contains("python3"));
        let (cp, rp) = (st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds);
        let anon = crate::tui::anon::Anon::new();
        let cx_priv1 = btop::Ctx::new(&btheme::DEFAULT_THEME, &btheme::Opts::DEFAULT, 1, &anon);
        let out_p1 = render_proc_box(&mut st, &cx_priv1, 100, 14);
        assert!(out_p1.contains("no matching processes"), "privacy=1 must hide args match:\n{out_p1}");
        assert_eq!((st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds), (cp, rp + 1));

        // Bad regex compiles once and nothing_shown() reuses cached Bad state without recompiling.
        st.pv.filter = "!(".into();
        let out_bad = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out_bad.contains("not a regular expression"));
        let (cb, rb) = (st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds);
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert_eq!((st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds), (cb, rb));

        // New on_procs snapshot invalidates matched cache without recompiling pattern.
        st.pv.filter = "fresh".into();
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        let (cn, rn) = (st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds);
        let p2 = b"sort=cpu\nkeys=cpu,mem\nprocs=1\nwindow=2.00\n\n99\talice\t12.0\t1024\t-\t-\t-\t-\t-\tfreshproc\tfreshproc\t1\tR\t1\n";
        st.pv.on_procs(p2);
        let out_new = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out_new.contains("freshproc"));
        assert_eq!((st.pv.filter_cache.pat_compiles, st.pv.filter_cache.filter_rebuilds), (cn, rn + 1));

        // take_data / restore_data / reset invalidate matched cache cleanly.
        let saved = st.pv.take_data();
        st.pv.reset();
        st.pv.restore_data(saved);
        let out_restored = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 100, 14);
        assert!(out_restored.contains("freshproc"));
        assert_eq!(st.pv.filter_cache.filter_rebuilds, rn + 2);
    }

    #[test]
    fn urgent_sensors_with_1024_distinct_units_preserves_first_seen_order() {
        let mut p = String::from("t=1\n\n");
        for i in 0..1024 {
            p.push_str(&format!("board\ts_{i:04}\tu{i}\t{}.0\t\n", 10 + (i % 50)));
        }
        let mut st = PanelState::new();
        st.on_sensors(p.as_bytes());
        assert_eq!(st.ents.len(), 1024);
        let ord = by_urgency(&st.ents);
        // Every reading has a unique tier-1 unit, so first-seen unit index dominates -> exact 0..1024 order.
        assert_eq!(ord, (0..1024).collect::<Vec<_>>());
    }

    #[test]
    fn cgroups_cache_reuses_rows_across_scrolls_and_invalidates_on_mutations() {
        let cfg = crate::config::Config::default();
        let mut st = btop::tests::fake_state(&cfg, false);
        st.info.set(
            b"host=cgbox\nos=linux\ncores=8\n\
              cg.alpha=/system.slice/alpha.service\n\
              cg.beta=/system.slice/beta.service\n\
              cg.gamma=/system.slice/gamma.service\n",
        );
        st.dir.set("cg.alpha.cpu", 10, 300);
        st.dir.set("cg.alpha.mem", 1, 100);
        st.dir.set("cg.alpha.r", 1, 50);
        st.dir.set("cg.alpha.w", 1, 10);
        st.dir.set("cg.beta.cpu", 10, 800);
        st.dir.set("cg.beta.mem", 1, 900);
        st.dir.set("cg.beta.r", 1, 10);
        st.dir.set("cg.beta.w", 1, 5);
        st.dir.set("cg.gamma.cpu", 10, 100);
        st.dir.set("cg.gamma.mem", 1, 400);
        st.dir.set("cg.gamma.r", 1, 500);
        st.dir.set("cg.gamma.w", 1, 500);
        st.tracks.sync(&st.dir.names);
        st.pv.units_mode = true;

        // First draw builds the cache once; scrolling/redrawing reuses it without rebuilding.
        let out0 = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 5);
        assert_eq!(st.pv.cg_cache.builds, 1);
        assert!(out0.contains("beta") && out0.contains("/system.slice/beta.service"), "{out0}");
        st.pv.scroll = 1;
        let out1 = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 5);
        st.pv.scroll = 2;
        let out2 = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 5);
        assert_eq!(st.pv.cg_cache.builds, 1, "scrolling must not rebuild cgroups cache");
        assert!(out1.contains("alpha"), "{out1}");
        assert!(out2.contains("gamma"), "{out2}");

        // Sort change rebuilds and reorders (sort=2 is Disk/s -> gamma leads).
        st.pv.scroll = 0;
        st.pv.hist_sort = 2;
        let out_disk = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 8);
        assert_eq!(st.pv.cg_cache.builds, 2);
        assert!(out_disk.find("gamma").unwrap() < out_disk.find("beta").unwrap(), "{out_disk}");

        // Live value update bumps val_gen and invalidates cache.
        st.pv.hist_sort = 0;
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 8);
        assert_eq!(st.pv.cg_cache.builds, 3);
        st.dir.set("cg.gamma.cpu", 10, 999);
        let out_val = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 8);
        assert_eq!(st.pv.cg_cache.builds, 4);
        assert!(out_val.find("gamma").unwrap() < out_val.find("beta").unwrap(), "{out_val}");

        // Info update bumps info_gen and refreshes cgroup path.
        let updated_info = st.info.as_str().replace("/system.slice/gamma.service", "/system.slice/gamma-v2.svc");
        st.info.set(updated_info.as_bytes());
        let out_info = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 110, 8);
        assert_eq!(st.pv.cg_cache.builds, 5);
        assert!(out_info.contains("gamma-v2.svc"), "{out_info}");

        // Zoom transition and zoom track updates invalidate cache; scrolling while zoomed reuses it.
        st.mode = crate::tui::Mode::H1;
        st.z.start = 1_700_000_000;
        st.z.end = 1_700_003_600;
        st.z.n = 4;
        if let Some(ti) = st.tracks.find("cg.alpha.cpu") {
            st.tracks.z[ti] = vec![95.0; 4];
        }
        if let Some(ti) = st.tracks.find("cg.gamma.cpu") {
            st.tracks.z[ti] = vec![5.0; 4];
        }
        st.tracks.bump_z_rev();
        let out_z = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 8);
        assert_eq!(st.pv.cg_cache.builds, 6);
        assert!(out_z.find("alpha").unwrap() < out_z.find("gamma").unwrap(), "{out_z}");
        st.pv.scroll = 1;
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 90, 5);
        assert_eq!(st.pv.cg_cache.builds, 6, "scrolling while zoomed must reuse cgroups cache");
    }

    #[test]
    fn scroll_and_filter_skip_redundant_procs_requests_and_page_partial_hosts() {
        let mut info = Info::default();
        info.set(b"procs=cpu,mem\ncaps=procs-name\n");
        let (a, mut b) = sys::LocalStream::pair().unwrap();
        let mut cn = Conn::new(crate::proto::Stream::Local(a));
        b.set_read_timeout(Some(std::time::Duration::from_millis(30))).unwrap();
        let mut buf = [0u8; 256];

        // 1. Full list (all 80 readable procs already loaded): scrolling & filter typing send 0 requests.
        let full_rows: Vec<(i32, i32, &str)> = (1..=80).map(|i| (i, 1, "worker")).collect();
        let mut pv = with_rows(&full_rows, 80);
        pv.want_procs = true;
        pv.visible = 20;
        pv.maybe_request(&mut cn, &info, 2);
        let n0 = std::io::Read::read(&mut b, &mut buf).unwrap();
        assert!(n0 > 0, "initial request sent");

        for _ in 0..40 {
            pv.scroll_by(1);
            pv.maybe_request(&mut cn, &info, 2);
        }
        assert!(std::io::Read::read(&mut b, &mut buf).is_err(), "scrolling full list must not send PROCS requests");

        assert!(pv.on_key(b'/', &info));
        for ch in b"worker\r" {
            assert!(pv.on_key(*ch, &info));
            pv.maybe_request(&mut cn, &info, 2);
        }
        assert!(std::io::Read::read(&mut b, &mut buf).is_err(), "filtering full list must not send PROCS requests");

        // 2. Partial host (1200 procs, only 40 loaded): scrolling past top_rows() pages in 100-row chunks
        // and does not spam requests while the 100-row request is already in flight.
        let partial_rows: Vec<(i32, i32, &str)> = (1..=40).map(|i| (i, 1, "worker")).collect();
        let mut pv = with_rows(&partial_rows, 1200);
        pv.want_procs = true;
        pv.visible = 20;
        pv.maybe_request(&mut cn, &info, 2);
        let _ = std::io::Read::read(&mut b, &mut buf).unwrap();

        // Down 1..20: only the first step crosses top_rows()=40 and requests 100 rows once.
        pv.scroll_by(1);
        pv.maybe_request(&mut cn, &info, 2);
        let n1 = std::io::Read::read(&mut b, &mut buf).unwrap();
        let mut want100 = Vec::new();
        crate::proto::procs::request_frame(&mut want100, Default::default(), 100);
        assert_eq!(&buf[..n1], want100, "first scroll past top_rows fetches 100-row chunk");

        for _ in 0..20 {
            pv.scroll_by(1);
            pv.maybe_request(&mut cn, &info, 2);
        }
        assert!(std::io::Read::read(&mut b, &mut buf).is_err(), "subsequent scroll steps within requested chunk must not resend");

        // 3. Partial host with 500/1200 loaded + procs-name: typing coalesces while Enter sends only named search.
        let top500: Vec<(i32, i32, &str)> = (1..=500).map(|i| (i, 1, "worker")).collect();
        let mut pv = with_rows(&top500, 1200);
        pv.want_procs = true;
        pv.visible = 20;
        pv.maybe_request(&mut cn, &info, 2);
        let _ = std::io::Read::read(&mut b, &mut buf).unwrap();

        assert!(pv.on_key(b'/', &info));
        for ch in b"worker_123" {
            assert!(pv.on_key(*ch, &info));
            pv.maybe_request(&mut cn, &info, 2);
        }
        assert!(std::io::Read::read(&mut b, &mut buf).is_err(), "rapid filter typing must be debounced");
        assert!(pv.on_key(b'\r', &info));
        pv.maybe_request(&mut cn, &info, 2);
        let nf = std::io::Read::read(&mut b, &mut buf).unwrap();
        let mut want_named = Vec::new();
        crate::proto::procs::request_named_frame(&mut want_named, Default::default(), MAX_ROWS as u16, "worker_123").unwrap();
        assert_eq!(&buf[..nf], want_named, "Enter sends only compact named query when top 500 are already loaded");
    }

    #[test]
    fn proc_box_in_zoomed_history_and_units_mode_suppresses_live_procs_requests() {
        let cfg = crate::config::Config::default();
        let mut st = btop::tests::fake_state(&cfg, false);
        st.info.set(b"host=z\nos=linux\ncores=4\nprocs=cpu,mem\ncaps=top-procs\ncg.svc=/system.slice/svc.service\n");
        st.dir.set("cg.svc.cpu", 10, 100);
        st.tracks.sync(&st.dir.names);
        st.pv.on_procs(b"sort=cpu\nkeys=cpu,mem\nprocs=1200\nwindow=2.00\n\n10\tu\t5.0\t1000\t-\t-\t-\t-\t-\ta\t\t1\tS\t1\n");

        // Zoomed history view sets want_procs (for keys/scroll) but suppresses live PROCS requests.
        st.mode = crate::tui::Mode::H1;
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 80, 14);
        assert!(st.pv.want_procs);
        assert!(!st.pv.wants_live_procs(), "zoomed top_procs view must not request live PROCS");

        let (a, mut b) = sys::LocalStream::pair().unwrap();
        let mut cn = Conn::new(crate::proto::Stream::Local(a));
        b.set_read_timeout(Some(std::time::Duration::from_millis(30))).unwrap();
        st.pv.p_req_ns = 0;
        st.pv.scroll_by(1);
        st.pv.maybe_request(&mut cn, &st.info, 2);
        let mut buf = [0u8; 64];
        assert!(std::io::Read::read(&mut b, &mut buf).is_err(), "no live PROCS request while zoomed");

        // Units mode in Live view also suppresses live PROCS requests.
        st.mode = crate::tui::Mode::Live;
        st.pv.units_mode = true;
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 80, 14);
        assert!(st.pv.want_procs);
        assert!(!st.pv.wants_live_procs(), "units view must not request live PROCS");
        st.pv.p_req_ns = 0;
        st.pv.maybe_request(&mut cn, &st.info, 2);
        assert!(std::io::Read::read(&mut b, &mut buf).is_err(), "no live PROCS request in units mode");

        // Leaving units mode restores live PROCS requests.
        st.pv.units_mode = false;
        let _ = render_proc_box(&mut st, &btop::Ctx::DEFAULT, 80, 14);
        assert!(st.pv.wants_live_procs());
    }

    #[test]
    fn top_hist_cache_matches_linear_lookup_and_aggregate_across_sort_keys() {
        use crate::proto::top_procs::{TopProc, TopSnapshot};
        let snaps = vec![
            TopSnapshot::new(
                1000,
                vec![
                    TopProc::new(1, "alice", "app").with_cpu(20.0).with_mem(1000).with_rd(500).with_wr(100),
                    TopProc::new(2, "bob", "db").with_cpu(10.0).with_mem(5000).with_rd(100).with_wr(200),
                ],
            ),
            TopSnapshot::new(
                1060,
                vec![
                    TopProc::new(1, "alice", "app").with_cpu(80.0).with_mem(2000).with_rd(100).with_wr(100),
                    TopProc::new(3, "carol", "ml").with_cpu(5.0).with_mem(3000).with_gpu(75.0).with_gpu_mem(4096),
                ],
            ),
            TopSnapshot::new(1120, vec![TopProc::new(2, "bob", "db").with_cpu(15.0).with_mem(9000).with_rd(4000).with_wr(3000)]),
        ];
        let mut cache = TopHistCache::default();

        // Binary-search nearest_idx matches linear min_by_key for every timestamp including exact ties.
        for ht in [900i64, 1000, 1029, 1030, 1031, 1060, 1090, 1120, 1200] {
            let linear = snaps.iter().enumerate().min_by_key(|(_, sn)| sn.t.abs_diff(ht)).map(|(i, _)| i);
            assert_eq!(cache.nearest_idx(&snaps, ht), linear, "nearest_idx mismatch at t={ht}");
        }
        assert!(cache.has_gpu(&snaps));

        // Unsorted fallback matches linear min_by_key as well.
        let unsorted = vec![snaps[2].clone(), snaps[0].clone(), snaps[1].clone()];
        for ht in [999i64, 1030, 1060, 1120] {
            let linear = unsorted.iter().enumerate().min_by_key(|(_, sn)| sn.t.abs_diff(ht)).map(|(i, _)| i);
            assert_eq!(cache.nearest_idx(&unsorted, ht), linear, "unsorted nearest_idx mismatch at t={ht}");
        }

        // Cached aggregate matches exact peak values, peak_t, and ranking for all 4 sort keys.
        let (by_cpu, has_gpu) = cache.aggregate(&snaps, 0);
        assert!(has_gpu);
        assert_eq!(by_cpu[0].name, "app");
        assert_eq!((by_cpu[0].seen, by_cpu[0].cpu_peak, by_cpu[0].peak_t), (2, Some(80.0), 1060));

        let (by_mem, _) = cache.aggregate(&snaps, 1);
        assert_eq!(by_mem[0].name, "db");
        assert_eq!((by_mem[0].seen, by_mem[0].mem_peak, by_mem[0].peak_t), (2, Some(9000), 1120));

        let (by_disk, _) = cache.aggregate(&snaps, 2);
        assert_eq!(by_disk[0].name, "db");
        assert_eq!((by_disk[0].disk_peak, by_disk[0].peak_t), (Some(7000), 1120));

        let (by_gpu, _) = cache.aggregate(&snaps, 3);
        assert_eq!(by_gpu[0].name, "ml");
        assert_eq!((by_gpu[0].gpu_peak, by_gpu[0].peak_t), (Some(75.0), 1060));
    }

    #[test]
    fn esc_clears_find_names_and_prunes_below_top_named_rows_immediately() {
        let mut pv = PanelState::new();
        // Top-N response with 2 top rows on a partial host (procs=50).
        let top_payload = b"sort=cpu\nkeys=cpu,mem\nprocs=50\nwindow=2.00\n\n\
            1\troot\t40.0\t100\t-\t-\t-\t-\t-\ttop1\ttop1\n\
            2\troot\t20.0\t100\t-\t-\t-\t-\t-\ttop2\ttop2\n";
        pv.on_procs(top_payload);
        assert_eq!(pv.rows.len(), 2);

        // User filters for a below-top process ("nginx") and receives named matches.
        pv.filter = "nginx".into();
        pv.find_names = true;
        let named_payload = b"sort=cpu\nkeys=cpu,mem\nprocs=50\nmatches=2\nwindow=2.00\n\n\
            30\twww\t1.0\t50\t-\t-\t-\t-\t-\tnginx\tnginx\n\
            31\twww\t0.5\t50\t-\t-\t-\t-\t-\tnginx-w\tnginx-w\n";
        pv.on_procs(named_payload);
        assert_eq!(pv.rows.len(), 4);
        assert_eq!(pv.extra, 2);

        // Pressing Esc clears filter, resets find_names, and prunes below-top named rows immediately.
        assert!(pv.on_esc());
        assert!(pv.filter.is_empty());
        assert!(!pv.find_names);
        assert_eq!(pv.rows.len(), 2, "below-top named rows must be pruned immediately on Esc");
        assert_eq!(pv.extra, 0);

        // Same when cancelling filter edit mode via Esc in on_filter_key.
        pv.filter_edit = true;
        pv.filter = "nginx".into();
        pv.find_names = true;
        pv.on_procs(named_payload);
        assert_eq!(pv.rows.len(), 4);
        assert!(pv.on_filter_key(0x1b));
        assert!(!pv.filter_edit && pv.filter.is_empty() && !pv.find_names);
        assert_eq!(pv.rows.len(), 2);
        assert_eq!(pv.extra, 0);
    }
}

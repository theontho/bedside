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
use super::pattern::Pattern;
use super::term::{Ink, Screen, Style};
use super::{BLOCKS, Info, State, btheme, cut, sf, ulen};
use crate::procs::{self, KEY_NAMES, Key};
use crate::proto::Conn;
use crate::proto::sensors::{Reading, Unit};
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
    /// idle wakeups per second from the last two inspections (macOS)
    pub wake_rate: Option<f64>,
    wake_prev: Option<(i32, u64, u64)>,
    /// Last displayed PID order (for sticky / lazy sort and selection cursor).
    pub view_pids: Vec<i32>,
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
        self.have_procs = d.have_procs;
        self.ents = d.ents;
        self.have_sensors = d.have_sensors;
        self.proc_hist = d.proc_hist;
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
        self.selected_pid = None;
        self.detail = false;
        self.paused = false;
        self.filter_edit = false;
        self.cancel_prompt();
        self.off_top = false;
        self.extra = 0;
        self.find_names = false;
        self.insp = None;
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

    fn want_rows(&self) -> usize {
        if !self.filter.is_empty() || self.scope_mine || self.hide_kernel || self.tree || self.grouped || self.reverse || self.selected_pid.is_some() {
            return MAX_ROWS;
        }
        MAX_ROWS.min(40usize.max(self.scroll + self.visible + 20))
    }

    /// Ask the daemon for what the visible boxes show: processes every
    /// sampling interval, at least 2 s and at least the daemon's scan
    /// interval (`interval=` in the P header: 4 s on hosts with many
    /// processes), sensors every 5 s. A host whose info does not offer a
    /// box is never asked for it.
    pub fn maybe_request(&mut self, cn: &mut Conn, info: &Info, interval_s: u32) {
        let now = sys::mono_ns();
        // the first answer after a pause has no rates (window=0): ask again
        // in 1 s (the daemon rescans at most every `interval` s, so faster
        // gains nothing)
        let scan_s: u64 = if self.hdr.interval >= 1.0 && self.hdr.interval <= 60.0 { self.hdr.interval as u64 } else { 0 };
        let every = if self.have_procs && self.hdr.window == 0.0 { 1_000_000_000 } else { (interval_s as u64).max(2).max(scan_s) * 1_000_000_000 };
        let mut b = Vec::with_capacity(32);
        if self.want_procs && !self.paused && supports_procs(info) && (self.p_req_ns == 0 || now.saturating_sub(self.p_req_ns) >= every) {
            self.p_req_ns = now;
            let key = crate::proto::procs::SortKey::from_name(self.key.name()).unwrap_or_default();
            crate::proto::procs::request_frame(&mut b, key, self.want_rows() as u16);
            // a selected process below the top rows is followed by its pid
            if let Some(pid) = self.selected_pid.filter(|_| self.off_top) {
                let _ = crate::proto::procs::request_pids_frame(&mut b, key, 1, &[pid as u32]);
            }
            let cap = crate::proto::info::CAP_PROC_NAME;
            let can = info.get("caps").is_some_and(|c| c.split(',').any(|c| c == cap));
            let name = self.names_wanted().filter(|_| can);
            self.find_names = name.is_some_and(|n| crate::proto::procs::request_named_frame(&mut b, key, MAX_ROWS as u16, n).is_some());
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
        if self.want_procs && !self.paused {
            if self.key == Key::Net {
                sc.want_net(sys::mono_ns());
            }
            // every refresh on small hosts (as before); at the long period
            // on hosts with many processes, re-sorting the last scan in
            // between when the key or the scroll position changed
            let now0 = sys::mono_ns();
            sc.tick_ledger(now0);
            let scan = sc.period_ns <= procs::PERIOD_SMALL_NS || sc.window_s == 0.0 || sc.due(now0, 100_000_000);
            if scan {
                sc.scan_with_gpu(now0, pw.take(cpu_w), col.nvml());
                #[cfg(windows)]
                sc.fill_win_gpu(col.generic_gpu(), col.npu());
            }
            if scan || self.p_req_ns == 0 {
                self.p_req_ns = now0;
                sc.write(&mut b, procs::Opts { key: self.key, n: self.want_rows(), args: true });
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

    /// Handle key input while typing a process filter (`/`). Returns true when consumed.
    pub fn on_filter_key(&mut self, k: u8) -> bool {
        if !self.filter_edit {
            return false;
        }
        match k {
            b'\r' | b'\n' => {
                self.filter_edit = false;
                self.scroll = 0;
                self.p_req_ns = 0;
            }
            0x1b => {
                self.filter_edit = false;
                self.filter.clear();
                self.scroll = 0;
            }
            8 | 127 => {
                self.filter.pop();
                self.scroll = 0;
                self.p_req_ns = 0;
            }
            _ => {
                if let Some(c) = self.typed.push(k).filter(|c| self.filter.len() + c.len_utf8() <= 48) {
                    self.filter.push(c);
                    self.scroll = 0;
                    self.p_req_ns = 0;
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
            self.filter.clear();
            self.scroll = 0;
            return true;
        }
        if self.detail {
            self.detail = false;
            return true;
        }
        if !self.filter.is_empty() {
            self.filter.clear();
            self.scroll = 0;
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

    /// A key for the boxes; true when handled. Sort keys the host does not
    /// offer do nothing (they are not shown either).
    pub fn on_key(&mut self, k: u8, info: &Info) -> bool {
        if self.filter_edit {
            return self.on_filter_key(k);
        }
        if k == b'U' {
            self.units_mode = !self.units_mode;
            self.scroll = 0;
            if self.units_mode {
                self.detail = false;
                self.cancel_prompt();
            }
            return true;
        }
        if k == b'V' {
            self.hist_sort = 3;
            self.scroll = 0;
            return true;
        }
        if let Some(i) = SORT_KEYS.iter().position(|&sk| sk == k) {
            let key = procs::KEYS[i];
            match key {
                Key::Cpu => self.hist_sort = 0,
                Key::Mem => self.hist_sort = 1,
                Key::Disk => self.hist_sort = 2,
                _ => {}
            }
            if !has_key(info, key) {
                return false;
            }
            if self.key == key {
                self.reverse = !self.reverse;
            } else {
                self.key = key;
                self.reverse = false;
            }
            self.scroll = 0;
            self.p_req_ns = 0;
            return true;
        }
        match k {
            b'/' => {
                self.filter_edit = true;
                self.cancel_prompt();
                self.p_req_ns = 0;
                true
            }
            b' ' => {
                self.paused = !self.paused;
                if !self.paused {
                    self.p_req_ns = 0;
                }
                true
            }
            b'u' => {
                self.sticky = !self.sticky;
                true
            }
            b't' => {
                self.tree = !self.tree;
                if self.tree {
                    self.grouped = false;
                    self.selected_group = None;
                }
                self.scroll = 0;
                self.p_req_ns = 0;
                true
            }
            b'G' => {
                self.grouped = !self.grouped;
                if self.grouped {
                    self.tree = false;
                    self.selected_pid = None;
                    self.cancel_prompt();
                } else {
                    self.selected_group = None;
                }
                self.detail = false;
                self.scroll = 0;
                self.p_req_ns = 0;
                true
            }
            b'%' => {
                self.mem_pct = !self.mem_pct;
                true
            }
            b'o' => {
                self.scope_mine = !self.scope_mine;
                self.scroll = 0;
                self.p_req_ns = 0;
                true
            }
            b'H' => {
                self.hide_kernel = !self.hide_kernel;
                self.scroll = 0;
                self.p_req_ns = 0;
                true
            }
            b'x' => {
                if self.grouped
                    && let Some(ref g) = self.selected_group
                {
                    if !self.expanded_groups.remove(g) {
                        self.expanded_groups.insert(g.clone());
                    }
                    return true;
                }
                if self.tree
                    && let Some(pid) = self.selected_pid
                {
                    if !self.collapsed.remove(&pid) {
                        self.collapsed.insert(pid);
                    }
                    return true;
                }
                false
            }
            b'\r' | b'\n' => {
                if self.grouped {
                    if self.selected_group.is_none() {
                        if let Some(g) = self.view_line_groups.get(self.scroll).or_else(|| self.view_groups.first()) {
                            self.selected_group = Some(g.clone());
                            self.detail = true;
                            return true;
                        }
                        return false;
                    }
                    self.detail = !self.detail;
                    return true;
                }
                if self.selected_pid.is_none() {
                    if let Some(&pid) = self.view_pids.get(self.scroll).or_else(|| self.view_pids.first()) {
                        self.selected_pid = Some(pid);
                        self.detail = true;
                        return true;
                    }
                    return false;
                }
                self.detail = !self.detail;
                true
            }
            _ => false,
        }
    }

    /// Move selection cursor if a row is selected, else scroll the list by `n`.
    pub fn scroll_by(&mut self, n: isize) {
        if self.grouped {
            if let Some(ref sg) = self.selected_group
                && !self.view_groups.is_empty()
            {
                let cur = self.view_groups.iter().position(|g| g == sg).unwrap_or(0);
                let next = (cur as isize + n).clamp(0, (self.view_groups.len() - 1) as isize) as usize;
                self.selected_group = Some(self.view_groups[next].clone());
                let line = self.view_group_lines.get(next).copied().unwrap_or(next);
                if line < self.scroll {
                    self.scroll = line;
                } else if self.visible > 0 && line >= self.scroll + self.visible {
                    self.scroll = line + 1 - self.visible;
                }
                return;
            }
            let max = self.max_scroll() as isize;
            self.scroll = (self.scroll as isize + n).clamp(0, max) as usize;
            self.p_req_ns = 0;
            return;
        }
        if let Some(pid) = self.selected_pid
            && !self.view_pids.is_empty()
        {
            let cur = self.view_pids.iter().position(|&p| p == pid).unwrap_or(self.scroll.min(self.view_pids.len() - 1));
            let next = (cur as isize + n).clamp(0, (self.view_pids.len() - 1) as isize) as usize;
            self.selected_pid = Some(self.view_pids[next]);
            if next < self.scroll {
                self.scroll = next;
            } else if self.visible > 0 && next >= self.scroll + self.visible {
                self.scroll = next + 1 - self.visible;
            }
            return;
        }
        let max = self.max_scroll() as isize;
        self.scroll = (self.scroll as isize + n).clamp(0, max) as usize;
        self.p_req_ns = 0;
    }

    fn total(&self) -> usize {
        if self.grouped || self.custom_view_len {
            return self.view_len;
        }
        if self.narrowed() || self.tree {
            return self.view_pids.len();
        }
        self.hdr.procs.saturating_sub(self.hdr.unreadable).max(self.rows.len())
    }

    fn max_scroll(&self) -> usize {
        if self.grouped || self.custom_view_len {
            return self.total().saturating_sub(self.visible);
        }
        self.total().min(self.rows.len().max(MAX_ROWS)).saturating_sub(self.visible)
    }

    /// The open question or menu about the selected process, in at most `w`
    /// columns where a shorter form does.
    fn prompt(&self, w: usize) -> Option<super::SBuf<64>> {
        if let Some((pid, act)) = self.kill_confirm {
            return Some(sf!(64, "{} {pid}? y/n", act.label()));
        }
        if let Some((pid, name)) = &self.sig_edit {
            let full = sf!(64, "{pid}: signal (name or number): {name}_");
            return Some(if ulen(&full) <= w { full } else { sf!(64, "{pid}: signal {name}_") });
        }
        let pid = self.sig_menu?;
        let full = sf!(64, "{pid}: {}", procs::MENU.0);
        #[cfg(not(windows))]
        let short = [procs::MENU.0, "1trm 2kil 3hup 4int 5stp 6cnt 0oth +/-n"];
        #[cfg(windows)]
        let short = [procs::MENU.0];
        #[cfg(not(windows))]
        let least = "1trm 2kil 3hup 4int 5stp 6cnt +/-n";
        #[cfg(windows)]
        let least = "1end 2susp 3res +/-pri";
        if ulen(&full) <= w {
            return Some(full);
        }
        Some(sf!(64, "{}", short.into_iter().find(|m| ulen(m) <= w).unwrap_or(least)))
    }

    /// Why the list is empty.
    fn nothing_shown(&self) -> super::SBuf<64> {
        if Pattern::new(&self.filter).is_bad() {
            return sf!(64, "not a regular expression: {}", cut(&self.filter, 36));
        }
        match self.partial_total_procs() {
            _ if !self.narrowed() => sf!(64, "no readable processes"),
            Some(tot) if self.find_names => sf!(64, "no match in the names of {tot} processes"),
            Some(tot) => sf!(64, "no match in the top {} of {tot} processes", self.top_rows()),
            None => sf!(64, "no matching processes"),
        }
    }

    /// What is shown depends on rows that may not have been received.
    fn selects(&self) -> bool {
        self.narrowed() || self.tree || self.reverse || self.grouped
    }

    /// The top rows received (without those from below them).
    fn top_rows(&self) -> usize {
        self.rows.len().saturating_sub(self.extra)
    }

    /// Only some of the rows are shown: a filter, or a kind left out.
    fn narrowed(&self) -> bool {
        !self.filter.is_empty() || self.scope_mine || self.hide_kernel
    }

    /// Readable processes reported by the daemon when strictly greater than
    /// the rows received: a filter, the tree, the reversed order and the
    /// groups then work on the top rows only, and the box says so.
    fn partial_total_procs(&self) -> Option<usize> {
        let readable = self.hdr.procs.saturating_sub(self.hdr.unreadable);
        (!self.rows.is_empty() && readable > self.top_rows()).then_some(readable)
    }

    /// The local user's name (the scope filter compares row users to it).
    fn me(&mut self) -> &str {
        if self.me.is_empty() {
            self.me = procs::my_user();
        }
        &self.me
    }

    /// The inspector refresh for the detail card: local host only, every
    /// 2 s while the card is open; dropped otherwise.
    pub fn refresh_inspect(&mut self, local: bool) {
        if self.grouped {
            self.insp = None;
            return;
        }
        let pid = match self.selected_pid {
            Some(p) if self.detail && local => p,
            _ => {
                self.insp = None;
                return;
            }
        };
        let now = sys::mono_ns();
        if self.insp.as_ref().is_some_and(|(p, t, _)| *p == pid && now.saturating_sub(*t) < INSPECT_EVERY_NS) {
            return;
        }
        let d = procs::inspect(pid);
        self.wake_rate = None;
        if let Some(w) = d.idle_wakeups {
            if let Some((pp, pw, pt)) = self.wake_prev
                && pp == pid
                && now > pt
                && w >= pw
            {
                self.wake_rate = Some((w - pw) as f64 / ((now - pt) as f64 / 1e9));
            }
            self.wake_prev = Some((pid, w, now));
        }
        self.insp = Some((pid, now, d));
    }

    #[cfg(test)]
    fn build_view(&mut self) -> Vec<ViewRow<'_>> {
        if self.scope_mine {
            self.me();
        }
        Self::view_of(&self.rows, self, &btop::Ctx::DEFAULT)
    }

    #[cfg(test)]
    fn build_groups(&mut self) -> Vec<GroupRollup<'_>> {
        if self.scope_mine {
            self.me();
        }
        Self::groups_of(&self.rows, self, &btop::Ctx::DEFAULT)
    }

    /// Whether `r` is shown: the scope, `H` and the filter `pat`, which at
    /// privacy 1 and above sees only what the screen shows (else typing
    /// would tell what a hidden command line holds).
    fn shows(&self, r: &procs::Row, pat: &Pattern, cx: &btop::Ctx) -> bool {
        if self.scope_mine && r.user != self.me || self.hide_kernel && is_kernel_thread(r) {
            return false;
        }
        pat.is_empty()
            || pat.is_match(&cx.program(&r.name, &r.args))
            || cx.privacy == 0 && (pat.is_match(&r.args) || pat.is_match(&r.user))
            || !r.cgroup.is_empty() && pat.is_match(&cx.cgroup(&r.cgroup))
            || pat.is_match(&sf!(16, "{}", r.pid))
    }

    /// Roll up filtered processes by Linux cgroup/unit label when present,
    /// falling back to program/app name on macOS, Windows, and ungrouped
    /// Linux processes. Aggregates CPU, memory, disk, net, watts, GPU %,
    /// VRAM, threads, time, and totals; sorts by `pv.key` (with `reverse`
    /// and `sticky`).
    fn groups_of<'r>(rows: &'r [procs::Row], pv: &PanelState, cx: &btop::Ctx) -> Vec<GroupRollup<'r>> {
        let pat = Pattern::new(&pv.filter);
        let mut by_key: HashMap<(bool, &str), usize, sys::FastBuildHasher> = HashMap::default();
        let mut groups: Vec<GroupRollup<'r>> = Vec::new();
        let mut e12_by_name: Vec<HashMap<&str, f64, sys::FastBuildHasher>> = Vec::new();
        let mut sleep_sets: Vec<Vec<&str>> = Vec::new();

        for r in rows {
            if !pv.shows(r, &pat, cx) {
                continue;
            }
            let (is_cgroup, key_str) = if !r.cgroup.is_empty() {
                (true, r.cgroup.as_str())
            } else if !r.bundle.is_empty() {
                (false, r.bundle.as_str())
            } else if !r.name.is_empty() {
                (false, r.name.as_str())
            } else {
                (false, "?")
            };
            let gi = if let Some(&idx) = by_key.get(&(is_cgroup, key_str)) {
                idx
            } else {
                let idx = groups.len();
                by_key.insert((is_cgroup, key_str), idx);
                groups.push(GroupRollup {
                    id: GroupId { is_cgroup, key: key_str.to_string() },
                    agg: procs::Row {
                        name: key_str.to_string(),
                        cgroup: if is_cgroup { key_str.to_string() } else { String::new() },
                        args: r.args.clone(),
                        ..Default::default()
                    },
                    count: 0,
                    members: Vec::new(),
                });
                e12_by_name.push(HashMap::default());
                sleep_sets.push(Vec::new());
                idx
            };
            let g = &mut groups[gi];
            g.count += 1;
            g.members.push(r);
            let a = &mut g.agg;
            add_usage(a, r);
            if !r.user.is_empty() {
                if a.user.is_empty() {
                    a.user.push_str(&r.user);
                } else if a.user != r.user && a.user != "multi" {
                    a.user.clear();
                    a.user.push_str("multi");
                }
            }
            if let Some(e) = r.e12 {
                let slot = e12_by_name[gi].entry(r.name.as_str()).or_insert(0.0);
                if e > *slot {
                    *slot = e;
                }
            }
            if !r.sleep.is_empty() {
                for code in r.sleep.split(',') {
                    if !code.is_empty() && !sleep_sets[gi].contains(&code) {
                        sleep_sets[gi].push(code);
                    }
                }
            }
        }

        for (gi, g) in groups.iter_mut().enumerate() {
            if !e12_by_name[gi].is_empty() {
                g.agg.e12 = Some(e12_by_name[gi].values().sum());
            }
            if !sleep_sets[gi].is_empty() {
                g.agg.sleep = sleep_sets[gi].join(",");
            }
            g.members.sort_unstable_by(|a, b| {
                let (ra, rb) = (row_rank(a, pv.key), row_rank(b, pv.key));
                if ra != rb {
                    return rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal);
                }
                a.pid.cmp(&b.pid)
            });
        }

        if pv.sticky && !pv.view_groups.is_empty() {
            let pos: HashMap<&GroupId, usize, sys::FastBuildHasher> = pv.view_groups.iter().enumerate().map(|(i, id)| (id, i)).collect();
            groups.sort_by_key(|g| pos.get(&g.id).copied().unwrap_or(usize::MAX));
        } else {
            groups.sort_unstable_by(|a, b| {
                let (ra, rb) = (row_rank(&a.agg, pv.key), row_rank(&b.agg, pv.key));
                if ra != rb {
                    return rb.partial_cmp(&ra).unwrap_or(std::cmp::Ordering::Equal);
                }
                b.count.cmp(&a.count).then_with(|| a.id.key.cmp(&b.id.key)).then_with(|| b.id.is_cgroup.cmp(&a.id.is_cgroup))
            });
            if pv.reverse {
                groups.reverse();
            }
        }
        groups
    }

    /// The rows of `pv` (`rows`, borrowed apart so the view outlives other
    /// borrows of the state) after the filter, the scope (`me()` looked up
    /// before), and the tree or the order. Rows are copied only to add a
    /// collapsed subtree's totals.
    fn view_of<'r>(rows: &'r [procs::Row], pv: &PanelState, cx: &btop::Ctx) -> Vec<ViewRow<'r>> {
        let pat = Pattern::new(&pv.filter);
        // the rows shown, in order
        let mut order: Vec<usize> = (0..rows.len()).filter(|&i| pv.shows(&rows[i], &pat, cx)).collect();
        if pv.sticky && !pv.view_pids.is_empty() {
            let pos: HashMap<i32, usize, sys::FastBuildHasher> = pv.view_pids.iter().enumerate().map(|(i, &p)| (p, i)).collect();
            order.sort_by_key(|&i| pos.get(&rows[i].pid).copied().unwrap_or(usize::MAX));
        } else if pv.reverse {
            order.reverse();
        }
        if pv.tree {
            // what a filter looks for is never inside a folded row
            let none = HashSet::new();
            return Tree::view(rows, &order, if pat.is_empty() { &pv.collapsed } else { &none });
        }
        order.into_iter().map(|i| ViewRow { row: Cow::Borrowed(&rows[i]), prefix: String::new(), collapsed_n: 0, has_children: false }).collect()
    }
}

/// Deepest level drawn as a tree; what is below starts again at the left.
const TREE_DEPTH: usize = 32;

/// The process tree being laid out.
struct Tree<'r, 'a> {
    rows: &'r [procs::Row],
    /// the children of each row, in order
    kids: Vec<Vec<usize>>,
    collapsed: &'a HashSet<i32>,
    seen: Vec<bool>,
    out: Vec<ViewRow<'r>>,
}

impl<'r> Tree<'r, '_> {
    /// The rows `order` as a tree, siblings in that order. A row whose
    /// parent is not among them hangs on the nearest ancestor that is, and
    /// each row comes exactly once, also when parents form a circle (pids
    /// used again while the list was read).
    fn view(rows: &'r [procs::Row], order: &[usize], collapsed: &HashSet<i32>) -> Vec<ViewRow<'r>> {
        let by_pid: HashMap<i32, usize, sys::FastBuildHasher> = rows.iter().enumerate().map(|(i, r)| (r.pid, i)).collect();
        let mut shown = vec![false; rows.len()];
        for &i in order {
            shown[i] = true;
        }
        let parent = |i: usize| {
            let mut at = i;
            for _ in 0..rows.len() {
                at = *by_pid.get(&rows[at].ppid).filter(|&&p| p != at && p != i)?;
                if shown[at] {
                    return Some(at);
                }
            }
            None
        };
        let mut t = Tree { rows, kids: vec![Vec::new(); rows.len()], collapsed, seen: vec![false; rows.len()], out: Vec::with_capacity(order.len()) };
        let mut roots = Vec::new();
        for &i in order {
            match parent(i) {
                Some(p) => t.kids[p].push(i),
                None => roots.push(i),
            }
        }
        // then what no root reaches: below TREE_DEPTH, or in a circle
        for i in roots.into_iter().chain(order.iter().copied()) {
            if !t.seen[i] {
                t.walk(i, "", "", 0);
            }
        }
        t.out
    }

    /// Row `i` behind `prefix`, then its children behind `below`.
    fn walk(&mut self, i: usize, prefix: &str, below: &str, depth: usize) {
        self.seen[i] = true;
        let kids: Vec<usize> = self.kids[i].iter().copied().filter(|&k| !self.seen[k]).collect();
        let mut row = Cow::Borrowed(&self.rows[i]);
        let mut collapsed_n = 0;
        if !kids.is_empty() && self.collapsed.contains(&row.pid) {
            let mut todo = kids.clone();
            while let Some(k) = todo.pop() {
                if !std::mem::replace(&mut self.seen[k], true) {
                    collapsed_n += 1;
                    add_usage(row.to_mut(), &self.rows[k]);
                    todo.extend(&self.kids[k]);
                }
            }
        }
        self.out.push(ViewRow { row, prefix: prefix.to_string(), collapsed_n, has_children: !kids.is_empty() });
        if collapsed_n > 0 || depth == TREE_DEPTH {
            return;
        }
        for (n, &k) in kids.iter().enumerate() {
            // reached through a circle meanwhile
            if self.seen[k] {
                continue;
            }
            let (branch, under) = if n + 1 == kids.len() { ("└─", "  ") } else { ("├─", "│ ") };
            self.walk(k, &format!("{below}{branch}"), &format!("{below}{under}"), depth + 1);
        }
    }
}

/// Add what `r` uses to `sum`: everything a group or a folded subtree shows
/// as one number.
fn add_usage(sum: &mut procs::Row, r: &procs::Row) {
    let add = |to: &mut Option<f64>, v: Option<f64>| {
        if let Some(v) = v {
            *to = Some(to.unwrap_or(0.0) + v);
        }
    };
    add(&mut sum.cpu, r.cpu);
    add(&mut sum.mem, r.mem);
    add(&mut sum.rd, r.rd);
    add(&mut sum.wr, r.wr);
    add(&mut sum.rx, r.rx);
    add(&mut sum.tx, r.tx);
    add(&mut sum.watts, r.watts);
    add(&mut sum.time, r.time);
    add(&mut sum.rdtot, r.rdtot);
    add(&mut sum.wrtot, r.wrtot);
    add(&mut sum.rxtot, r.rxtot);
    add(&mut sum.txtot, r.txtot);
    add(&mut sum.gpu, r.gpu);
    if let Some(v) = r.gpu_mem {
        sum.gpu_mem = Some(sum.gpu_mem.unwrap_or(0).saturating_add(v));
    }
    sum.threads = sum.threads.saturating_add(r.threads);
}

/// A Linux kernel thread: kthreadd (pid 2) or a child of it. They have no
/// memory of their own, which tells them from a container's pid 2 and from
/// other systems' processes.
fn is_kernel_thread(r: &procs::Row) -> bool {
    (r.pid == 2 || r.ppid == 2) && r.mem.unwrap_or(0.0) == 0.0 && r.args.is_empty()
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

// ---------------------------------------------------------------- drawing

/// A byte rate for a column headed "/s": "1.2M", "0".
fn rate(cx: &btop::Ctx, v: Option<f64>) -> super::SBuf<24> {
    match v {
        None => sf!(24, "-"),
        Some(x) if x < 0.5 => sf!(24, "0"),
        Some(x) => cx.human(x, ""),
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
            if at > 0
                && args.as_bytes()[at - 1] == b'/'
                && (end == args.len() || args.as_bytes()[end] == b' ')
                && (!args[..at].contains(' ') || args[..at].contains(".app/"))
            {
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
    Gpu,
    Mem,
    Disk,
    Net,
    Energy,
    Threads,
    Time,
}

fn is_sort_col(c: Col, k: Key) -> bool {
    matches!(
        (k, c),
        (Key::Cpu, Col::Cpu) | (Key::Mem, Col::Mem) | (Key::Disk, Col::Disk) | (Key::Net, Col::Net) | (Key::Energy, Col::Energy) | (Key::Time, Col::Time)
    )
}

fn sum_pair(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    if a.is_none() && b.is_none() { None } else { Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)) }
}

fn row_rank(r: &procs::Row, k: Key) -> Option<f64> {
    match k {
        Key::Cpu => r.cpu,
        Key::Mem => r.mem,
        Key::Disk => sum_pair(r.rd, r.wr),
        Key::Net => sum_pair(r.rx, r.tx),
        Key::Energy => r.watts,
        Key::Time => r.time,
    }
}

fn group_display_label<'a>(cx: &btop::Ctx, g: &'a GroupRollup<'_>) -> Cow<'a, str> {
    if g.id.is_cgroup { cx.cgroup(&g.id.key) } else { cx.program(&g.id.key, &g.agg.args) }
}

/// Cumulative CPU time as top's TIME+: "1:23.45" (minutes:seconds.hundredths)
/// under an hour, then "12h05m", then "3d04h".
pub fn fmt_time(secs: f64) -> super::SBuf<16> {
    let s = if secs.is_finite() && secs > 0.0 { secs } else { 0.0 };
    let cs = (s * 100.0) as u64;
    let whole = cs / 100;
    if whole < 3600 {
        sf!(16, "{}:{:02}.{:02}", whole / 60, whole % 60, cs % 100)
    } else if whole < 100 * 3600 {
        sf!(16, "{}h{:02}m", whole / 3600, whole % 3600 / 60)
    } else {
        sf!(16, "{}d{:02}h", whole / 86400, whole % 86400 / 3600)
    }
}

/// Process CPU% as shown: of one core, or (proc_per_core off) of the whole
/// machine (`cores` logical CPUs).
fn cpu_shown(o: &btheme::Opts, v: Option<f64>, cores: f64) -> Option<f64> {
    if o.proc_per_core || cores <= 1.0 { v } else { v.map(|x| x / cores) }
}

/// The process box: a header row and one row per process, sorted by the
/// chosen key; the sort keys the host offers are tags in the top border,
/// the scroll position in the bottom one.
pub(crate) fn proc_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, solo: bool) {
    let loading = st.loading_msg();
    st.pv.want_procs = true;
    st.pv.custom_view_len = false;
    // the wheel over the box scrolls the list
    st.procs_on_screen = st.hits.add(r.x, r.y, r.w, r.h, Act::Procs);
    let col = cx.th.proc_box;
    let in_ = btop::box_(cx, s, r, col, btop::BOX_PROCS, "proc");
    let has_cgroups = st.dir.names.iter().any(|n| n.starts_with("cg."));
    if st.pv.units_mode && has_cgroups {
        draw_cgroups_box(st, cx, s, r, in_, col);
        return;
    }
    if st.mode != super::Mode::Live && st.info.serves_top_procs() {
        draw_top_history_box(st, cx, s, r, in_, col, has_cgroups);
        return;
    }
    let mem_total_bytes = st.dir.get("mem.total").map(|m| m * 1048576.0).filter(|&b| b > 0.0);
    let st_local = st.is_local_host();
    let hover = st.hover;
    st.pv.refresh_inspect(st_local);
    let pv = &mut st.pv;
    let info = &st.info;
    // active mode / filter badges right of the title ("⁶proc")
    let mut left_end = 10usize;
    if pv.filter_edit || !pv.filter.is_empty() {
        let max_f = r.w.saturating_sub(left_end + 4);
        let ftxt = if pv.filter_edit {
            let full = sf!(56, "/{}_", pv.filter);
            if ulen(&full) <= max_f {
                full
            } else if max_f >= 4 {
                // Keep the tail while typing so the user sees what they just entered.
                let keep = max_f - 3; // "/…<tail>_"
                let tail: String = pv.filter.chars().rev().take(keep).collect::<Vec<_>>().into_iter().rev().collect();
                sf!(56, "/…{tail}_")
            } else {
                sf!(56, "/_")
            }
        } else {
            let full = sf!(56, "/{}", pv.filter);
            if ulen(&full) <= max_f {
                full
            } else if max_f >= 3 {
                sf!(56, "/{}…", cut(&pv.filter, max_f - 2))
            } else {
                sf!(56, "/")
            }
        };
        let w = btop::tag(cx, s, r, left_end, 0, col, &[(&ftxt, cx.hi_st())], false);
        left_end += w;
    }
    if pv.paused {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("paused", cx.warn_st())], false);
    }
    if pv.tree && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("tree", cx.title_st())], false);
    }
    if pv.grouped && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("grp", cx.title_st())], false);
    }
    if pv.sticky {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("lazy", cx.title_st())], false);
    }
    if pv.scope_mine && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("mine", cx.title_st())], false);
    }
    if pv.hide_kernel && r.w >= btop::BARE_BELOW {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[("no kthreads", cx.title_st())], false);
    }
    // a bare box has no bottom border to say it on
    if let Some(tot) = pv.partial_total_procs().filter(|_| cx.bare && pv.selects()) {
        left_end += btop::tag(cx, s, r, left_end, 0, col, &[(&sf!(32, "top {}/{tot}", pv.top_rows()), cx.gtext())], false);
    }
    // sort keys, right-aligned in the top border: "cpu" with its hotkey
    // letter lit (TIME+ is "Time", for T), as "Io" and "sync" are;
    // narrower: "c▼ m d"; narrower still: only the active key.
    {
        let arrow = if pv.reverse { "▲" } else { "▼" };
        let mut full_w = 0;
        let mut short_w = 0;
        for (i, k) in procs::KEYS.iter().enumerate() {
            if !has_key(info, *k) {
                continue;
            }
            let act = usize::from(pv.key == *k);
            full_w += 2 + KEY_NAMES[i].len() + act;
            short_w += 2 + 1 + act;
        }
        let mode = if full_w + left_end <= r.w {
            2
        } else if short_w + left_end <= r.w {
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
            let name =
                if mode == 2 { sf!(16, "{}{}", &KEY_NAMES[i][1..], if active { arrow } else { "" }) } else { sf!(16, "{}", if active { arrow } else { "" }) };
            let segs: [Seg; 2] = [(ks, cx.hi_st()), (&name, if active { cx.title_st() } else { cx.inactive() })];
            if end < left_end + btop::tag_width(&segs) {
                break;
            }
            let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
            if w == 0 {
                break;
            }
            // a click on the tag sorts as its key does
            st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(SORT_KEYS[i]));
            end -= w;
        }
        if has_cgroups {
            let full: [Seg; 2] = [("U", cx.hi_st()), ("nits", cx.inactive())];
            let short: [Seg; 1] = [("U", cx.hi_st())];
            let segs: &[Seg] = if end > left_end + btop::tag_width(&full) {
                &full
            } else if end > left_end + btop::tag_width(&short) {
                &short
            } else {
                &[]
            };
            if !segs.is_empty() {
                let w = btop::tag_r(cx, s, r, end, 0, col, segs, false);
                if w > 0 {
                    st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'U'));
                    end -= w;
                }
            }
        }
        if st.info.serves_top_procs() {
            let full: [Seg; 2] = [("-", cx.hi_st()), ("hist", cx.inactive())];
            let short: [Seg; 1] = [("-", cx.hi_st())];
            let segs: &[Seg] = if end > left_end + btop::tag_width(&full) {
                &full
            } else if end > left_end + btop::tag_width(&short) {
                &short
            } else {
                &[]
            };
            if !segs.is_empty() {
                let w = btop::tag_r(cx, s, r, end, 0, col, segs, false);
                if w > 0 {
                    st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'-'));
                    end -= w;
                }
            }
        }
        // Tappable `Grp`, `tree` and `own` (scope) tags when room permits, lit
        // like `Io` and `sync`; only the key letter when the name won't fit.
        // (The order reverses with the active sort key, tapped again.)
        for (name, on) in [("Grp", pv.grouped), ("tree", pv.tree), ("own", pv.scope_mine)] {
            let (ks, rest) = name.split_at(1);
            let rest_st = if on { cx.title_st() } else { cx.inactive() };
            let full: [Seg; 2] = [(ks, cx.hi_st()), (rest, rest_st)];
            let short: [Seg; 1] = [(ks, if on { cx.hi_st() } else { cx.inactive() })];
            let segs: &[Seg] = if end > left_end + btop::tag_width(&full) {
                &full
            } else if end > left_end + btop::tag_width(&short) {
                &short
            } else {
                break;
            };
            let w = btop::tag_r(cx, s, r, end, 0, col, segs, false);
            if w == 0 {
                break;
            }
            st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(ks.as_bytes()[0]));
            end -= w;
        }
    }
    if in_.r.w < 14 || in_.r.h < 2 {
        return;
    }
    if !pv.have_procs {
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text_mid(s, m, PLAIN);
        return;
    }
    if pv.scope_mine {
        pv.me();
    }
    let cores = info.num("cores").unwrap_or(1.0);
    let per_core = cx.o.proc_per_core;
    let grouped = pv.grouped;
    let view = if grouped { Vec::new() } else { PanelState::view_of(&pv.rows, pv, cx) };
    let groups = if grouped { PanelState::groups_of(&pv.rows, pv, cx) } else { Vec::new() };
    let mut glines: Vec<GroupLine<'_>> = Vec::new();
    if grouped {
        pv.view_pids.clear();
        pv.view_groups.clear();
        pv.view_group_lines.clear();
        pv.view_line_groups.clear();
        for (gi, g) in groups.iter().enumerate() {
            pv.view_groups.push(g.id.clone());
            pv.view_group_lines.push(glines.len());
            let expanded = g.count > 1 && pv.expanded_groups.contains(&g.id);
            glines.push(GroupLine::Header { group_idx: gi, expanded });
            pv.view_line_groups.push(g.id.clone());
            if expanded {
                for (mi, &m) in g.members.iter().enumerate() {
                    glines.push(GroupLine::Member { row: m, is_last: mi + 1 == g.members.len() });
                    pv.view_line_groups.push(g.id.clone());
                }
            }
        }
        pv.view_len = glines.len();
        if let Some(ref sg) = pv.selected_group
            && let Some(pos) = glines.iter().position(|it| matches!(it, GroupLine::Header { group_idx, .. } if groups[*group_idx].id == *sg))
        {
            if pos < pv.scroll {
                pv.scroll = pos;
            } else if pv.visible > 0 && pos >= pv.scroll + pv.visible {
                pv.scroll = pos + 1 - pv.visible;
            }
        }
    } else {
        pv.view_pids.clear();
        pv.view_pids.extend(view.iter().map(|vr| vr.row.pid));
        pv.view_groups.clear();
        pv.view_group_lines.clear();
        pv.view_line_groups.clear();
        pv.view_len = view.len();
        // Follow selected PID across refreshes
        if let Some(spid) = pv.selected_pid
            && let Some(pos) = pv.view_pids.iter().position(|&p| p == spid)
        {
            if pos < pv.scroll {
                pv.scroll = pos;
            } else if pv.visible > 0 && pos >= pv.scroll + pv.visible {
                pv.scroll = pos + 1 - pv.visible;
            }
        }
    }
    let partial_total = pv.partial_total_procs();
    let mut table_in = in_;
    let mut proc_hover: Option<(i64, f64)> = None;
    // Optional detail sub-pane at the top of the proc box when Enter pressed
    if grouped
        && pv.detail
        && in_.r.h >= 8
        && let Some(ref sg) = pv.selected_group
        && let Some(sel_grp) = groups.iter().find(|g| g.id == *sg)
    {
        let extras = mac_extras(&sel_grp.agg, pv.hdr.e12span);
        let mut dh = if in_.r.h >= 14 { 6usize } else { 4 };
        if !extras.is_empty() && in_.r.h >= dh + 10 {
            dh += 1;
        }
        let dg = in_.sub(0, 0, in_.r.w, dh);
        let expanded = sel_grp.count > 1 && pv.expanded_groups.contains(&sel_grp.id);
        let partial = partial_total.map(|tot| (pv.top_rows(), tot));
        draw_group_detail(s, dg, sel_grp, pv.key, mem_total_bytes, cores, &extras, expanded, partial);
        st.hits.add(dg.r.x, dg.r.y, dg.r.w, 1, Act::Key(b'\r'));
        for x in 0..in_.r.w {
            in_.put(s, x, dh, '─', btop::st_(col));
        }
        table_in = in_.sub(0, dh + 1, in_.r.w, in_.r.h - dh - 1);
    } else if !grouped
        && pv.detail
        && in_.r.h >= 8
        && let Some(spid) = pv.selected_pid
        && let Some(sel) = pv.rows.iter().find(|r| r.pid == spid)
    {
        // the ports it listens on (the daemon's `t` answers)
        let ports = st.ports.data.as_ref().map(|l| super::portsview::ports_of(cx, l, spid as u32)).unwrap_or_default();
        let extras = detail_extras(cx, sel, pv.hdr.e12span);
        // two more lines (totals, inspector) when the box is tall enough,
        // plus one each for ports and GPU/energy/cgroup extras on taller boxes
        let mut dh = if in_.r.h >= 14 { 6usize } else { 4 };
        if !ports.is_empty() && in_.r.h >= dh + 10 {
            dh += 1;
        }
        if !extras.is_empty() && in_.r.h >= dh + 10 {
            dh += 1;
        }
        let dg = in_.sub(0, 0, in_.r.w, dh);
        let insp = pv.insp.as_ref().filter(|(p, _, _)| *p == spid).map(|(_, _, d)| d);
        let dd = Detail {
            mem_total: mem_total_bytes,
            hist: pv.proc_hist.get(&spid),
            confirm: pv.kill_confirm,
            menu: pv.sig_menu,
            insp,
            wake_rate: pv.wake_rate,
            local: st_local,
            cores,
            extras: &extras,
            ports: &ports,
        };
        proc_hover = draw_detail(s, dg, sel, &dd, hover, &mut st.graphs);
        // Tapping the detail header closes it without needing Enter/Esc
        st.hits.add(dg.r.x, dg.r.y, dg.r.w, 1, Act::Key(b'\r'));
        // the hint line's "X signal" opens the signal menu (touch users)
        if st_local && dg.r.w >= 10 {
            st.hits.add(dg.r.x, dg.r.y + dh - 1, 8, 1, Act::Key(b'X'));
        }
        for x in 0..in_.r.w {
            in_.put(s, x, dh, '─', btop::st_(col));
        }
        table_in = in_.sub(0, dh + 1, in_.r.w, in_.r.h - dh - 1);
    }
    let prompt_in = table_in;
    let has_prompt = pv.kill_confirm.is_some() || pv.sig_menu.is_some() || pv.sig_edit.is_some();
    let bare_prompt = cx.bare && has_prompt && table_in.r.h >= 3;
    let prompt_y = prompt_in.r.h.saturating_sub(1);
    if bare_prompt {
        table_in = table_in.sub(0, 0, table_in.r.w, table_in.r.h - 1);
    }
    let w_ = table_in.r.w;
    let h_ = table_in.r.h;
    if h_ < 2 {
        return;
    }
    pv.visible = h_ - 1;
    if pv.scroll > pv.max_scroll() {
        pv.scroll = pv.max_scroll();
    }
    let hdr = pv.hdr;
    let has = |k: Key| hdr.keys[k as usize];
    // command lines come only where the daemon's proc_args allows
    let any_args = pv.rows.iter().any(|r| !r.args.is_empty());
    let net_data = pv.rows.iter().any(|r| r.rx.is_some() || r.tx.is_some());
    let gpu_data = pv.rows.iter().any(|r| r.gpu.is_some());
    let thr_data = pv.rows.iter().any(|r| r.threads > 0);
    // columns (right to left priority: what is dropped first when narrow).
    // Full-screen solo `⁶proc` reveals Gpu% and Thr columns when width allows.
    let want: [(Col, usize, bool); 10] = [
        (Col::Pid, 8, !grouped), // Linux pids reach 7 digits; omitted in Group mode
        (Col::User, 9, cx.privacy == 0 && w_ >= 66),
        (Col::Cpu, 6, true),
        (Col::Gpu, 6, solo && gpu_data && w_ >= 88),
        (Col::Mem, 7, true),
        (Col::Disk, 8, has(Key::Disk)),
        (Col::Net, 8, has(Key::Net) && (net_data || pv.key == Key::Net)),
        (Col::Energy, 7, has(Key::Energy)),
        (Col::Threads, 5, solo && !grouped && thr_data && w_ >= 104),
        // TIME+ only when sorting by it or on wide boxes (earlier in solo)
        (Col::Time, 10, has(Key::Time) && (pv.key == Key::Time || w_ >= if solo { 86 } else { 100 })),
    ];
    let mut on: [bool; 10] = want.map(|x| x.2);
    const NAME_MIN: usize = 14;
    const DROP_ORDER: [Col; 9] = [Col::Threads, Col::Gpu, Col::Time, Col::User, Col::Net, Col::Disk, Col::Energy, Col::Pid, Col::Mem];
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
        let hs = cx.title_st();
        let prog = if grouped {
            "Group"
        } else if cx.privacy == 0 && any_args && name_w >= 18 {
            "Program  Command"
        } else {
            "Program"
        };
        if !on[0] {
            table_in.text(s, 0, 0, prog, hs);
            x = name_w;
        }
        for (i, c) in want.iter().enumerate() {
            if !on[i] {
                continue;
            }
            if c.0 == Col::Pid {
                table_in.text_r(s, x + c.1 - 1, 0, "Pid", hs);
                x += c.1;
                table_in.text(s, x, 0, prog, hs);
                x += name_w;
                continue;
            }
            let label = match c.0 {
                Col::User => "User",
                Col::Cpu => {
                    if per_core {
                        "Cpu%"
                    } else {
                        "Cpu%Σ"
                    }
                }
                Col::Gpu => "Gpu%",
                Col::Threads => "Thr",
                Col::Time => "TIME+",
                Col::Mem => {
                    if pv.mem_pct {
                        "Mem%"
                    } else {
                        "Mem"
                    }
                }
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
                table_in.text(s, x, 0, label, hs);
            } else {
                table_in.text_r(s, x + c.1, 0, label, if is_sort_col(c.0, pv.key) { cx.hi_st() } else { hs });
            }
            x += c.1;
        }
    }
    // rows
    let mut y = 1;
    let mut ri = pv.scroll;
    if grouped {
        while y < h_ && ri < glines.len() {
            match glines[ri] {
                GroupLine::Header { group_idx, expanded } => {
                    let grp = &groups[group_idx];
                    let selected = pv.selected_group.as_ref() == Some(&grp.id);
                    st.hits.add(table_in.r.x, table_in.r.y + y, table_in.r.w, 1, Act::ProcGroup(group_idx));
                    group_row_name(s, table_in, 0, y, name_w, grp, selected, expanded);
                    draw_metric_cols(s, table_in, &want, &on, name_w, y, &grp.agg, pv, cores, mem_total_bytes, selected);
                }
                GroupLine::Member { row, is_last } => {
                    st.hits.add(table_in.r.x, table_in.r.y + y, table_in.r.w, 1, Act::ProcRow(row.pid));
                    group_member_name(s, table_in, 0, y, name_w, row, is_last);
                    draw_metric_cols(s, table_in, &want, &on, name_w, y, row, pv, cores, mem_total_bytes, false);
                }
            }
            y += 1;
            ri += 1;
        }
        if glines.is_empty() {
            table_in.text(s, 0, 1, cut(&pv.nothing_shown(), w_), cx.inactive());
        }
    } else {
        while y < h_ && ri < view.len() {
            let vr = &view[ri];
            let row = &vr.row;
            let selected = pv.selected_pid == Some(row.pid);
            st.hits.add(table_in.r.x, table_in.r.y + y, table_in.r.w, 1, Act::ProcRow(row.pid));
            let mut x = 0;
            if !on[0] {
                proc_name(s, table_in, 0, y, name_w, vr, selected);
                x = name_w;
            } else {
                let cw = want[0].1;
                table_in.text_r(s, cw - 1, y, &sf!(24, "{}", row.pid), if selected { cx.hi_st() } else { cx.gtext() });
                x += cw;
                proc_name(s, table_in, x, y, name_w, vr, selected);
                x += name_w;
            }
            draw_metric_cols(s, table_in, &want, &on, x, y, row, pv, cores, mem_total_bytes, selected);
            y += 1;
            ri += 1;
        }
        if view.is_empty() {
            table_in.text(s, 0, 1, cut(&pv.nothing_shown(), w_), cx.inactive());
        }
    }
    // bottom border (or inline bar on bare phone screens when a prompt is open):
    // position, interactive hint / kill prompt, and unreadable count
    let mut bottom_left_keep = 0usize;
    if bare_prompt {
        let pos = pv.prompt(prompt_in.r.w).unwrap_or_else(super::SBuf::new);
        prompt_in.text(s, 0, prompt_y, cut(&pos, prompt_in.r.w), cx.warn_st());
        prompt_hits(&mut st.hits, &pos, pv.sig_menu.is_some(), prompt_in.r.x, prompt_in.r.y + prompt_y, prompt_in.r.w);
    } else if !cx.bare && r.h >= 3 {
        let total = pv.total();
        let n = if grouped { glines.len() } else { view.len() };
        let first = (pv.scroll + 1).min(n);
        let last = (pv.scroll + h_ - 1).min(n);
        let pos = if let Some(p) = pv.prompt(usize::MAX) {
            p
        } else if grouped {
            let n_grp = groups.len();
            let n_prc: usize = groups.iter().map(|g| g.count).sum();
            match (total > h_ - 1, partial_total) {
                (true, Some(tot)) => sf!(64, "↑↓ {first}-{last}/{total} (top {}/{tot})", pv.top_rows()),
                (false, Some(tot)) => sf!(64, "{n_grp} groups (top {}/{tot} procs)", pv.top_rows()),
                (true, None) => sf!(64, "↑↓ {first}-{last}/{total} ({n_grp} grp)"),
                (false, None) => sf!(64, "{n_grp} groups ({n_prc} procs)"),
            }
        } else {
            let top = match partial_total {
                Some(tot) if pv.selects() => sf!(32, " (top {}/{tot})", pv.top_rows()),
                _ => super::SBuf::new(),
            };
            if total > h_ - 1 { sf!(64, "↑↓ {first}-{last}/{total}{top}") } else { sf!(64, "{total} processes{top}") }
        };
        let prompt = has_prompt;
        let psty = if prompt { cx.warn_st() } else { cx.gtext() };
        let w1 = btop::tag(cx, s, r, 2, r.h - 1, col, &[(&pos, psty)], true);
        bottom_left_keep = w1;
        // touch: each menu entry / y / n of the prompt is tappable
        if prompt && w1 > 0 {
            // tag: corner, bracket, then the text
            prompt_hits(&mut st.hits, &pos, pv.sig_menu.is_some(), r.x + 3, r.y + r.h - 1, usize::MAX);
        }
        if hdr.unreadable > 0 {
            let t = sf!(48, "{} other users' not readable", hdr.unreadable);
            if 2 + w1 + ulen(&t) + 6 <= r.w {
                btop::tag_r(cx, s, r, r.w.saturating_sub(1), r.h - 1, col, &[(&t, cx.inactive())], true);
            }
        }
    }
    if let Some((sample_ts, cpu_pct)) = proc_hover
        && !has_prompt
    {
        let _ = (prompt_in, prompt_y);
        btop::hover::draw_proc_hist_hover(cx, s, r, sample_ts, cpu_pct, bottom_left_keep, &mut st.hits, &st.graphs);
    }
}

fn hovered_history_ts(st: &State) -> Option<i64> {
    let GraphHover { kind, col } = st.hover?;
    if st.z.end <= st.z.start {
        return None;
    }
    let z = st.graphs.items.iter().find(|z| z.kind == kind && z.w > 0)?;
    let span = st.z.end - st.z.start;
    let c = col.min(z.w - 1) as i64;
    Some(st.z.start + span.saturating_mul(c) / z.w as i64)
}

fn top_proc_score(sort: u8, p: &crate::proto::top_procs::TopProc) -> f64 {
    match sort {
        1 => p.mem.unwrap_or(0) as f64,
        2 => p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0)) as f64,
        3 => f64::from(p.gpu.unwrap_or(0.0)) * 1e6 + p.gpu_mem.unwrap_or(0) as f64,
        _ => f64::from(p.cpu.unwrap_or(0.0)),
    }
}

fn fmt_hhmm(t: i64) -> super::SBuf<8> {
    let tm = crate::tz::Zone::Local.civil(t);
    sf!(8, "{:02}:{:02}", tm.hour, tm.min)
}

fn draw_hist_top_border(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, col: Ink, left_tag: &str, has_cgroups: bool) {
    let mut left_end = 10usize;
    left_end += btop::tag(cx, s, r, left_end, 0, col, &[(left_tag, cx.title_st())], false);
    let mut end = r.w.saturating_sub(1);
    for (label, key, active) in
        [("Vgpu", b'V', st.pv.hist_sort == 3), ("disk", b'd', st.pv.hist_sort == 2), ("mem", b'm', st.pv.hist_sort == 1), ("cpu", b'c', st.pv.hist_sort == 0)]
    {
        let (ks, rest) = label.split_at(1);
        let arrow = if active { "▼" } else { "" };
        let rtxt = sf!(12, "{rest}{arrow}");
        let segs: [Seg; 2] = [(ks, cx.hi_st()), (&rtxt, if active { cx.title_st() } else { cx.inactive() })];
        if end < left_end + btop::tag_width(&segs) {
            break;
        }
        let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
        if w == 0 {
            break;
        }
        st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(key));
        end -= w;
    }
    if has_cgroups {
        let segs: [Seg; 2] = [("U", cx.hi_st()), ("nits", cx.inactive())];
        if end > left_end + btop::tag_width(&segs) {
            let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
            if w > 0 {
                st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'U'));
                end -= w;
            }
        }
    }
    let live_segs: [Seg; 2] = [("L", cx.hi_st()), ("ive", cx.inactive())];
    if end > left_end + btop::tag_width(&live_segs) {
        let w = btop::tag_r(cx, s, r, end, 0, col, &live_segs, false);
        if w > 0 {
            st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'L'));
        }
    }
}

/// F-1: Render recorded top processes in the process box whenever history zoom is active.
fn draw_top_history_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, in_: Reg, col: Ink, has_cgroups: bool) {
    let hover_t = hovered_history_ts(st);
    let nearest_idx = hover_t.and_then(|ht| st.top_hist.iter().enumerate().min_by_key(|(_, snap)| snap.t.abs_diff(ht)).map(|(i, _)| i));
    let left_tag =
        if let Some(ni) = nearest_idx { sf!(32, "hist {}", fmt_hhmm(st.top_hist[ni].t)) } else { sf!(32, "hist {} ({})", st.mode.name(), st.top_hist.len()) };
    draw_hist_top_border(st, cx, s, r, col, &left_tag, has_cgroups);

    if in_.r.w < 14 || in_.r.h < 2 {
        return;
    }
    st.pv.custom_view_len = true;
    st.pv.visible = in_.r.h - 1;

    if st.top_hist.is_empty() {
        st.pv.view_len = 0;
        st.pv.scroll = 0;
        let msg = if st.z_stale { "loading recorded process history…" } else { "no recorded process snapshots in this window" };
        in_.text_mid(s, msg, cx.inactive());
        return;
    }

    let w_ = in_.r.w;
    let h_ = in_.r.h - 1;
    let cores = st.info.num("cores").unwrap_or(1.0);
    let per_core = cx.o.proc_per_core;
    let cpu_adj = |c: Option<f32>| c.map(|v| if per_core || cores <= 1.0 { f64::from(v) } else { f64::from(v) / cores });

    if let Some(ni) = nearest_idx {
        let mut rows = st.top_hist[ni].procs.clone();
        rows.sort_by(|a, b| top_proc_score(st.pv.hist_sort, b).total_cmp(&top_proc_score(st.pv.hist_sort, a)));
        st.pv.view_len = rows.len();
        if st.pv.scroll > st.pv.max_scroll() {
            st.pv.scroll = st.pv.max_scroll();
        }
        let show_user = cx.privacy == 0 && w_ >= 64;
        let show_gpu = w_ >= 48 && (st.pv.hist_sort == 3 || st.top_hist.iter().any(|sn| sn.procs.iter().any(|p| p.gpu.is_some())));
        let show_disk = w_ >= 44;
        let fixed = 8 + usize::from(show_user) * 10 + 7 + 8 + usize::from(show_disk) * 8 + usize::from(show_gpu) * 7;
        let nw = w_.saturating_sub(fixed).max(8);

        let mut x = 0;
        in_.text(s, x, 0, "Pid", cx.title_st());
        x += 8;
        if show_user {
            in_.text(s, x, 0, "User", cx.title_st());
            x += 10;
        }
        in_.text(s, x, 0, "Command", cx.title_st());
        x += nw;
        if show_gpu {
            in_.text_r(s, x + 7, 0, "Gpu%", cx.title_st());
            x += 7;
        }
        if show_disk {
            in_.text_r(s, x + 8, 0, "Disk/s", cx.title_st());
            x += 8;
        }
        in_.text_r(s, x + 8, 0, "Mem", cx.title_st());
        in_.text_r(s, x + 15, 0, "Cpu%", cx.title_st());

        for (ri, p) in rows.iter().skip(st.pv.scroll).take(h_).enumerate() {
            let y = 1 + ri;
            let mut rx = 0;
            in_.text(s, rx, y, &sf!(12, "{}", p.pid), cx.inactive());
            rx += 8;
            if show_user {
                let u = if p.user.is_empty() { "-" } else { &p.user };
                in_.text(s, rx, y, cut(u, 9), PLAIN);
                rx += 10;
            }
            let pname = cx.program(if p.name.is_empty() { "?" } else { &p.name }, "");
            in_.text(s, rx, y, cut(&pname, nw.saturating_sub(1)), PLAIN);
            rx += nw;
            if show_gpu {
                let gt = p.gpu.map_or_else(|| sf!(10, "-"), |g| sf!(10, "{g:.1}"));
                in_.text_r(s, rx + 7, y, &gt, PLAIN);
                rx += 7;
            }
            if show_disk {
                let dt = if p.rd.is_none() && p.wr.is_none() { sf!(24, "-") } else { rate(cx, Some((p.rd.unwrap_or(0) + p.wr.unwrap_or(0)) as f64)) };
                in_.text_r(s, rx + 8, y, &dt, PLAIN);
                rx += 8;
            }
            let mt = p.mem.map_or_else(|| sf!(24, "-"), |m| cx.human(m as f64, ""));
            in_.text_r(s, rx + 8, y, &mt, PLAIN);
            let ct = cpu_adj(p.cpu).map_or_else(|| sf!(10, "-"), |c| sf!(10, "{c:.1}"));
            in_.text_r(s, rx + 15, y, &ct, cx.pct_style(cpu_adj(p.cpu)));
        }
        return;
    }

    struct AggHist {
        user: String,
        name: String,
        seen: usize,
        cpu_peak: Option<f32>,
        mem_peak: Option<u64>,
        disk_peak: Option<u64>,
        gpu_peak: Option<f32>,
        score: f64,
        peak_t: i64,
    }
    let mut map: HashMap<(String, String), AggHist, sys::FastBuildHasher> = HashMap::default();
    for snap in &st.top_hist {
        for p in &snap.procs {
            let key = (p.user.clone(), p.name.clone());
            let sc = top_proc_score(st.pv.hist_sort, p);
            let e = map.entry(key).or_insert_with(|| AggHist {
                user: p.user.clone(),
                name: p.name.clone(),
                seen: 0,
                cpu_peak: None,
                mem_peak: None,
                disk_peak: None,
                gpu_peak: None,
                score: -1.0,
                peak_t: snap.t,
            });
            e.seen += 1;
            if let Some(c) = p.cpu {
                e.cpu_peak = Some(e.cpu_peak.map_or(c, |m| m.max(c)));
            }
            if let Some(m) = p.mem {
                e.mem_peak = Some(e.mem_peak.map_or(m, |cur| cur.max(m)));
            }
            if p.rd.is_some() || p.wr.is_some() {
                let d = p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0));
                e.disk_peak = Some(e.disk_peak.map_or(d, |cur| cur.max(d)));
            }
            if let Some(g) = p.gpu {
                e.gpu_peak = Some(e.gpu_peak.map_or(g, |cur| cur.max(g)));
            }
            if sc > e.score {
                e.score = sc;
                e.peak_t = snap.t;
            }
        }
    }
    let mut rows: Vec<AggHist> = map.into_values().collect();
    rows.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.seen.cmp(&a.seen)));
    st.pv.view_len = rows.len();
    if st.pv.scroll > st.pv.max_scroll() {
        st.pv.scroll = st.pv.max_scroll();
    }

    let show_user = cx.privacy == 0 && w_ >= 74;
    let show_seen = w_ >= 60;
    let show_gpu = w_ >= 50 && (st.pv.hist_sort == 3 || st.top_hist.iter().any(|sn| sn.procs.iter().any(|p| p.gpu.is_some())));
    let show_disk = w_ >= 44;
    let show_at = w_ >= 38;
    let fixed =
        usize::from(show_user) * 10 + usize::from(show_seen) * 5 + usize::from(show_gpu) * 7 + usize::from(show_disk) * 8 + 8 + 7 + usize::from(show_at) * 6;
    let nw = w_.saturating_sub(fixed).max(8);

    let mut x = 0;
    if show_user {
        in_.text(s, x, 0, "User", cx.title_st());
        x += 10;
    }
    in_.text(s, x, 0, "Command (peak)", cx.title_st());
    x += nw;
    if show_seen {
        in_.text_r(s, x + 5, 0, "Seen", cx.title_st());
        x += 5;
    }
    if show_gpu {
        in_.text_r(s, x + 7, 0, "Gpu%", cx.title_st());
        x += 7;
    }
    if show_disk {
        in_.text_r(s, x + 8, 0, "Disk/s", cx.title_st());
        x += 8;
    }
    in_.text_r(s, x + 8, 0, "Mem", cx.title_st());
    x += 8;
    in_.text_r(s, x + 7, 0, "Cpu%", cx.title_st());
    x += 7;
    if show_at {
        in_.text_r(s, x + 6, 0, "At", cx.title_st());
    }

    for (ri, rrow) in rows.iter().skip(st.pv.scroll).take(h_).enumerate() {
        let y = 1 + ri;
        let mut rx = 0;
        if show_user {
            let u = if rrow.user.is_empty() { "-" } else { &rrow.user };
            in_.text(s, rx, y, cut(u, 9), PLAIN);
            rx += 10;
        }
        let pname = cx.program(if rrow.name.is_empty() { "?" } else { &rrow.name }, "");
        in_.text(s, rx, y, cut(&pname, nw.saturating_sub(1)), PLAIN);
        rx += nw;
        if show_seen {
            in_.text_r(s, rx + 5, y, &sf!(8, "{}", rrow.seen), cx.inactive());
            rx += 5;
        }
        if show_gpu {
            let gt = rrow.gpu_peak.map_or_else(|| sf!(10, "-"), |g| sf!(10, "{g:.1}"));
            in_.text_r(s, rx + 7, y, &gt, PLAIN);
            rx += 7;
        }
        if show_disk {
            let dt = rrow.disk_peak.map_or_else(|| sf!(24, "-"), |d| rate(cx, Some(d as f64)));
            in_.text_r(s, rx + 8, y, &dt, PLAIN);
            rx += 8;
        }
        let mt = rrow.mem_peak.map_or_else(|| sf!(24, "-"), |m| cx.human(m as f64, ""));
        in_.text_r(s, rx + 8, y, &mt, PLAIN);
        rx += 8;
        let ct = cpu_adj(rrow.cpu_peak).map_or_else(|| sf!(10, "-"), |c| sf!(10, "{c:.1}"));
        in_.text_r(s, rx + 7, y, &ct, cx.pct_style(cpu_adj(rrow.cpu_peak)));
        rx += 7;
        if show_at {
            in_.text_r(s, rx + 6, y, &fmt_hhmm(rrow.peak_t), cx.inactive());
        }
    }
}

/// F-6: Render `[cgroups]` per-unit/per-cgroup historical series inside the process box.
fn draw_cgroups_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, in_: Reg, col: Ink) {
    let mut left_end = 10usize;
    let ltag = if st.zoomed() { sf!(24, "units {}", st.mode.name()) } else { sf!(24, "units") };
    left_end += btop::tag(cx, s, r, left_end, 0, col, &[(&ltag, cx.title_st())], false);
    let mut end = r.w.saturating_sub(1);
    for (label, key, active) in
        [("disk", b'd', st.pv.hist_sort == 2), ("mem", b'm', st.pv.hist_sort == 1), ("cpu", b'c', st.pv.hist_sort == 0 || st.pv.hist_sort == 3)]
    {
        let (ks, rest) = label.split_at(1);
        let arrow = if active { "▼" } else { "" };
        let rtxt = sf!(12, "{rest}{arrow}");
        let segs: [Seg; 2] = [(ks, cx.hi_st()), (&rtxt, if active { cx.title_st() } else { cx.inactive() })];
        if end < left_end + btop::tag_width(&segs) {
            break;
        }
        let w = btop::tag_r(cx, s, r, end, 0, col, &segs, false);
        if w == 0 {
            break;
        }
        st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(key));
        end -= w;
    }
    let usegs: [Seg; 2] = [("U", cx.hi_st()), ("nits", cx.title_st())];
    if end > left_end + btop::tag_width(&usegs) {
        let w = btop::tag_r(cx, s, r, end, 0, col, &usegs, false);
        if w > 0 {
            st.hits.add(r.x + end - w, r.y, w, 1, Act::Key(b'U'));
        }
    }

    if in_.r.w < 14 || in_.r.h < 2 {
        return;
    }
    let mut labels: Vec<&str> = Vec::new();
    for name in &st.dir.names {
        let Some(rest) = name.strip_prefix("cg.") else { continue };
        let Some((lbl, _)) = rest.rsplit_once('.') else { continue };
        if !labels.contains(&lbl) {
            labels.push(lbl);
        }
    }

    struct CgRow {
        label: String,
        cpu: Option<f64>,
        mem: Option<f64>,
        disk: Option<f64>,
        path: String,
    }
    let zoomed = st.zoomed();
    let mut rows: Vec<CgRow> = labels
        .into_iter()
        .map(|label| {
            let val_of = |suffix: &str| -> Option<f64> {
                let sname = sf!(64, "cg.{label}.{suffix}");
                if zoomed { st.tracks.find(&sname).and_then(|ti| super::last_z(&st.tracks.z[ti])) } else { st.dir.get(&sname) }
            };
            let cpu = val_of("cpu");
            let mem = val_of("mem");
            let rd = val_of("r");
            let wr = val_of("w");
            let disk = if rd.is_some() || wr.is_some() { Some(rd.unwrap_or(0.0) + wr.unwrap_or(0.0)) } else { None };
            let path = st.info.get2("cg.", label).unwrap_or("").to_string();
            CgRow { label: label.to_string(), cpu, mem, disk, path }
        })
        .collect();

    rows.sort_by(|a, b| {
        let key_val = |r: &CgRow| match st.pv.hist_sort {
            1 => r.mem.unwrap_or(-1.0),
            2 => r.disk.unwrap_or(-1.0),
            _ => r.cpu.unwrap_or(-1.0),
        };
        key_val(b).total_cmp(&key_val(a)).then_with(|| a.label.cmp(&b.label))
    });

    st.pv.custom_view_len = true;
    st.pv.visible = in_.r.h - 1;
    st.pv.view_len = rows.len();
    if st.pv.scroll > st.pv.max_scroll() {
        st.pv.scroll = st.pv.max_scroll();
    }
    if rows.is_empty() {
        in_.text_mid(s, "no cgroup series recorded", cx.inactive());
        return;
    }

    let w_ = in_.r.w;
    let h_ = in_.r.h - 1;
    let show_spark = w_ >= 44;
    let show_disk = w_ >= 38;
    let show_path = cx.privacy < 2 && w_ >= 64;
    let path_w = if show_path { (w_ / 3).min(28) } else { 0 };
    let spark_w = if show_spark { 8 } else { 0 };
    let fixed = usize::from(show_spark) * (spark_w + 1) + usize::from(show_disk) * 9 + 8 + 7 + path_w;
    let lw = w_.saturating_sub(fixed).max(8);

    let mut x = 0;
    in_.text(s, x, 0, "Unit / Cgroup", cx.title_st());
    x += lw;
    if show_spark {
        in_.text(s, x, 0, "History", cx.title_st());
        x += spark_w + 1;
    }
    if show_disk {
        in_.text_r(s, x + 9, 0, "Disk/s", cx.title_st());
        x += 9;
    }
    in_.text_r(s, x + 8, 0, "Mem", cx.title_st());
    x += 8;
    in_.text_r(s, x + 7, 0, "Cpu%", cx.title_st());
    x += 7;
    if show_path {
        in_.text(s, x + 1, 0, "Path", cx.title_st());
    }

    let z_len = st.z.n;
    for (ri, rrow) in rows.iter().skip(st.pv.scroll).take(h_).enumerate() {
        let y = 1 + ri;
        let mut rx = 0;
        let lbl = cx.cgroup(&rrow.label);
        in_.text(s, rx, y, cut(&lbl, lw.saturating_sub(1)), PLAIN);
        rx += lw;
        if show_spark {
            let src = btop::track(st, &sf!(64, "cg.{}.cpu", rrow.label));
            let n = if st.zoomed() { z_len.max(spark_w) } else { spark_w };
            let top = src.max(n).max(100.0);
            for c in 0..spark_w {
                let sample_i = if n <= spark_w { c } else { c * n / spark_w };
                let ch = src.at(n, sample_i).map_or(' ', |v| super::BLOCKS[((v / top).clamp(0.0, 1.0) * 7.0).round() as usize]);
                in_.put(s, rx + c, y, ch, cx.pct_style(rrow.cpu));
            }
            rx += spark_w + 1;
        }
        if show_disk {
            let dt = rrow.disk.map_or_else(|| sf!(24, "-"), |d| rate(cx, Some(d * 1024.0)));
            in_.text_r(s, rx + 9, y, &dt, PLAIN);
            rx += 9;
        }
        let mt = rrow.mem.map_or_else(|| sf!(24, "-"), |m| cx.mib(m));
        in_.text_r(s, rx + 8, y, &mt, PLAIN);
        rx += 8;
        let ct = rrow.cpu.map_or_else(|| sf!(10, "-"), |c| sf!(10, "{c:.1}"));
        in_.text_r(s, rx + 7, y, &ct, cx.pct_style(rrow.cpu));
        rx += 7;
        if show_path && !rrow.path.is_empty() {
            in_.text(s, rx + 1, y, cut(&rrow.path, path_w.saturating_sub(1)), cx.inactive());
        }
    }
}

/// Click targets of the prompt `pos` drawn at (`x0`, `y`), as far as `w`
/// columns: the signal menu's entries ("2kill": a digit and its name, so the
/// pid in front is none), `y` and `n`, `+` and `-`.
fn prompt_hits(hits: &mut super::input::Hits, pos: &str, menu: bool, x0: usize, y: usize, w: usize) {
    let mut bx = 0usize;
    for word in pos.split(' ') {
        let ww = ulen(word);
        if bx + ww > w {
            break;
        }
        match *word.as_bytes() {
            [k, c, ..] if menu && c.is_ascii_alphabetic() && (k == b'0' || procs::PAction::from_menu_key(k).is_some()) => {
                hits.add(x0 + bx, y, ww, 1, Act::Key(k));
            }
            [a, b'/', c, ..] if word == "y/n" || menu && a == b'+' => {
                hits.add(x0 + bx, y, 1, 1, Act::Key(a));
                hits.add(x0 + bx + 2, y, 1, 1, Act::Key(c));
            }
            _ => {}
        }
        bx += ww + 1;
    }
}

/// What the detail card shows besides the row.
struct Detail<'a> {
    mem_total: Option<f64>,
    hist: Option<&'a VecDeque<(i64, f32)>>,
    confirm: Option<(i32, procs::PAction)>,
    menu: Option<i32>,
    insp: Option<&'a procs::Inspect>,
    wake_rate: Option<f64>,
    local: bool,
    cores: f64,
    /// macOS GPU %, 12-hour energy and sleep assertions ("" elsewhere)
    extras: &'a str,
    /// the ports it listens on ("tcp :80 · udp :53"; "" for none)
    ports: &'a str,
}

/// Bytes for the detail card: "1.2G", "-".
fn bytes(cx: &btop::Ctx, v: Option<f64>) -> super::SBuf<24> {
    match v {
        Some(x) if x >= 0.5 => cx.human(x, ""),
        Some(_) => sf!(24, "0"),
        None => sf!(24, "-"),
    }
}

/// The inspector line: nice, descriptors, architecture, wakeups, memory split.
fn inspect_line(cx: &btop::Ctx, d: &procs::Inspect, wake_rate: Option<f64>) -> String {
    use std::fmt::Write as _;
    let mut l = String::with_capacity(128);
    if let Some(n) = d.nice {
        #[cfg(windows)]
        let _ = write!(l, "priority {}", crate::win::procs::priority_name(n));
        #[cfg(unix)]
        let _ = write!(l, "nice {n}");
    }
    let sep = |l: &mut String| {
        if !l.is_empty() {
            l.push_str(" · ");
        }
    };
    if let Some(n) = d.fds {
        sep(&mut l);
        if sys::IS_WINDOWS {
            let _ = write!(l, "{n} handles");
        } else {
            let _ = write!(l, "{n} fds ({} sock {} file {} pipe)", d.sockets, d.files, d.pipes);
        }
    }
    if let Some(a) = d.arch {
        sep(&mut l);
        l.push_str(a);
    }
    if let Some(t) = d.threads {
        sep(&mut l);
        let _ = write!(l, "{t} thr");
    }
    if let Some(w) = d.idle_wakeups {
        sep(&mut l);
        match wake_rate {
            Some(r) => {
                let _ = write!(l, "{:.0} wakeups/s", r);
            }
            None => {
                let _ = write!(l, "{w} wakeups");
            }
        }
    }
    if let (Some(res), Some(fp)) = (d.resident, d.footprint) {
        sep(&mut l);
        let _ = write!(l, "res {} footprint {}", cx.human(res as f64, ""), cx.human(fp as f64, ""));
    } else if let Some(a) = d.anon {
        sep(&mut l);
        let _ = write!(l, "private {}", cx.human(a as f64, ""));
        if let Some(f) = d.file {
            let _ = write!(l, " file {}", cx.human(f as f64, ""));
        }
        if let Some(sh) = d.shmem {
            let _ = write!(l, " shared {}", cx.human(sh as f64, ""));
        }
        if let Some(sw) = d.swap.filter(|&x| x > 0) {
            sep(&mut l);
            let _ = write!(l, "swap {}", cx.human(sw as f64, ""));
        }
        if let Some(cm) = d.commit.filter(|&x| x > 0) {
            sep(&mut l);
            let _ = write!(l, "commit {}", cx.human(cm as f64, ""));
        }
        if let Some(res) = d.resident.filter(|&r| r > a) {
            sep(&mut l);
            let _ = write!(l, "res {}", cx.human(res as f64, ""));
        }
    }
    if let Some((v, i)) = d.ctx {
        sep(&mut l);
        let _ = write!(l, "ctxsw {v}/{i}");
    } else if let Some(c) = d.csw {
        sep(&mut l);
        let _ = write!(l, "ctxsw {c}");
    }
    l
}

/// Join `parts` with `sep`, keeping only complete non-empty parts that fit in
/// `w` cells (falling back to truncating the first part with `…` if it alone
/// exceeds `w`).
fn join_fit(parts: &[&str], sep: &str, w: usize) -> String {
    let mut out = String::new();
    let sep_w = ulen(sep);
    let mut cur_w = 0usize;
    for &p in parts {
        if p.is_empty() {
            continue;
        }
        let pw = ulen(p);
        if out.is_empty() {
            if pw <= w {
                out.push_str(p);
                cur_w = pw;
            } else if w >= 2 {
                out.push_str(cut(p, w - 1));
                out.push('…');
                break;
            } else {
                out.push_str(cut(p, w));
                break;
            }
        } else if cur_w + sep_w + pw <= w {
            out.push_str(sep);
            out.push_str(p);
            cur_w += sep_w + pw;
        } else {
            break;
        }
    }
    out
}

/// Cut `text` to `w` cells, appending `…` when truncated and `w >= 2`.
fn cut_ellip(text: &str, w: usize) -> Cow<'_, str> {
    if ulen(text) <= w {
        Cow::Borrowed(text)
    } else if w >= 2 {
        Cow::Owned(format!("{}…", cut(text, w - 1)))
    } else {
        Cow::Borrowed(cut(text, w))
    }
}

/// Compact selected-process detail box: identity, state, threads, CPU graph,
/// memory bytes + %, I/O, energy and full command line; on taller boxes
/// cumulative totals (TIME+, disk and network bytes) and the inspector line
/// (local host: nice, open files and sockets, architecture, wakeups, memory
/// split).
fn draw_detail(s: &mut Screen, g: Reg, row: &procs::Row, d: &Detail, hover: Option<GraphHover>, graphs: &mut GraphZones) -> Option<(i64, f64)> {
    let cx = g.cx;
    let w = g.r.w;
    if w < 12 || g.r.h < 3 {
        return None;
    }
    let st_ch = if row.state != '\0' { row.state } else { '-' };
    let shown = cx.program(&row.name, &row.args);
    let name: &str = &shown;
    // Reserve the right-hand prompt / close badge first so line 0 never overlaps it.
    let (right_txt, right_sty) = if let Some((kpid, act)) = d.confirm {
        let kp = sf!(64, " {} {kpid}? y/n ", act.label());
        if ulen(&kp) + 4 <= w { (Some(kp), cx.warn_st()) } else { (None, PLAIN) }
    } else if d.menu.is_some() {
        let kp = procs::MENU.1;
        if ulen(kp) + 8 <= w { (Some(sf!(64, "{kp}")), cx.warn_st()) } else { (None, PLAIN) }
    } else if w >= 16 {
        (Some(sf!(64, " ×")), cx.hi_st())
    } else {
        (None, PLAIN)
    };
    let right_w = right_txt.as_ref().map_or(0, |t| ulen(t));
    let left_w = w.saturating_sub(right_w);
    let id_part = sf!(64, "{} pid {}", name, row.pid);
    let st_part = sf!(16, "state {st_ch}");
    let ppid_part = if row.ppid > 0 { sf!(16, "ppid {}", row.ppid) } else { sf!(16, "") };
    let thr_part = if row.threads > 0 { sf!(16, "thr {}", row.threads) } else { sf!(16, "") };
    let user_part = if cx.privacy == 0 && !row.user.is_empty() { sf!(24, "{}", row.user) } else { sf!(24, "") };
    let cg_part = if g.r.h < 6 && !row.cgroup.is_empty() {
        let shown = cx.cgroup(&row.cgroup);
        if let Some(svc) = shown.strip_prefix("svc:") { sf!(64, "service {svc}") } else { sf!(64, "cgroup {shown}") }
    } else {
        sf!(64, "")
    };
    let l0 = if w >= 56 {
        join_fit(&[&id_part, &ppid_part, &st_part, &thr_part, &user_part, &cg_part], " ", left_w)
    } else {
        join_fit(&[&id_part, &st_part, &ppid_part, &thr_part, &user_part, &cg_part], " ", left_w)
    };
    g.text(s, 0, 0, &l0, cx.title_st());
    if let Some(rt) = right_txt {
        g.text_r(s, w, 0, &rt, right_sty);
    }
    // Line 1: metrics + per-process CPU% sparkline (parts dropped cleanly when narrow)
    let mem_s = match (row.mem, d.mem_total) {
        (Some(m), Some(tot)) => sf!(32, "{} ({:.1}%)", cx.human(m, ""), m / tot * 100.0),
        (Some(m), None) => sf!(32, "{}", cx.human(m, "")),
        _ => sf!(32, "-"),
    };
    let cpu_s = cpu_shown(cx.o, row.cpu, d.cores).map_or_else(|| sf!(16, "-"), |c| sf!(16, "{:.1}%", c));
    let p_cpu = sf!(24, "CPU {cpu_s}");
    let p_mem = sf!(40, "MEM {mem_s}");
    let p_io = if row.rd.is_some() || row.wr.is_some() { sf!(32, "io {}/{}", rate(cx, row.rd), rate(cx, row.wr)) } else { sf!(32, "") };
    let p_w = row.watts.map_or_else(|| sf!(16, ""), |wt| sf!(16, "{:.2}W", wt));
    // short cards have no totals line: TIME+ goes here when it fits
    let p_t = match row.time {
        Some(t) if g.r.h < 6 => sf!(24, "time {}", fmt_time(t)),
        _ => sf!(24, ""),
    };
    let l1 = if w >= 56 {
        let head = sf!(64, "{p_cpu}  {p_mem}");
        join_fit(&[&head, &p_io, &p_w, &p_t], " ", w)
    } else {
        join_fit(&[&p_cpu, &p_mem, &p_io, &p_w, &p_t], " ", w)
    };
    let x1 = g.text(s, 0, 1, &l1, PLAIN);
    let mut hovered: Option<(i64, f64)> = None;
    if let Some(h) = d.hist
        && !h.is_empty()
        && w > x1 + 6
    {
        let sw = (w - x1 - 2).min(h.len()).min(24);
        let start = h.len() - sw;
        let top = h.iter().skip(start).fold(10.0f32, |m, &(_, x)| m.max(x));
        let x0 = w - sw;
        for i in 0..sw {
            let v = h[start + i].1;
            let lvl = if v > 0.0 { ((v / top * 8.0).round() as usize).clamp(1, 8) } else { 0 };
            g.put(s, x0 + i, 1, BLOCKS[lvl], cx.pct_style(Some(v.min(100.0) as f64)));
        }
        let kind = GraphKind::ProcHist(row.pid);
        graphs.add(g.r.x + x0, g.r.y + 1, sw, 1, kind);
        if let Some(col) = hover.and_then(|hv| hv.col_for(kind, sw)) {
            graph::draw_crosshair(s, g.r.x + x0, g.r.y + 1, 1, col, cx.th.hi_fg, cx.o.graph_symbol);
            let (sample_ts, raw_f32) = h[start + col];
            let raw = f64::from(raw_f32);
            let shown = cpu_shown(cx.o, Some(raw), d.cores).unwrap_or(raw);
            hovered = Some((sample_ts, shown));
        }
    }
    // Line 2: full command line (when privacy == 0)
    if g.r.h >= 3 {
        let hidden;
        let cmd = if cx.privacy > 0 {
            hidden = format!("{name} (arguments hidden by privacy mode)");
            &hidden
        } else if !row.args.is_empty() {
            &row.args
        } else {
            name
        };
        g.text(s, 0, 2, &cut_ellip(cmd, w), cx.inactive());
    }
    let mut y = 3;
    if g.r.h >= 6 {
        // totals since the process started
        let p_time = sf!(24, "TIME+ {}", row.time.map_or_else(|| sf!(16, "-"), fmt_time));
        let p_rd = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "read {}", bytes(cx, row.rdtot)) } else { sf!(32, "") };
        let p_wr = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "written {}", bytes(cx, row.wrtot)) } else { sf!(32, "") };
        let p_net =
            if row.rxtot.is_some() || row.txtot.is_some() { sf!(40, "net rx {} tx {}", bytes(cx, row.rxtot), bytes(cx, row.txtot)) } else { sf!(40, "") };
        let sep = if w >= 56 { "  " } else { " " };
        let l = join_fit(&[&p_time, &p_rd, &p_wr, &p_net], sep, w);
        g.text(s, 0, y, &l, PLAIN);
        y += 1;
        let il = match d.insp {
            Some(ins) => inspect_line(cx, ins, d.wake_rate),
            None if d.local => "reading…".to_string(),
            None if sys::IS_WINDOWS => "handles and priority: local host only".to_string(),
            None => "open files, sockets and nice: local host only".to_string(),
        };
        let il_parts: Vec<&str> = il.split(" · ").collect();
        let il_fit = if il_parts.len() > 1 { join_fit(&il_parts, " · ", w) } else { cut_ellip(&il, w).into_owned() };
        g.text(s, 0, y, &il_fit, cx.gtext());
        y += 1;
    }
    if g.r.h > y + 1 && !d.ports.is_empty() {
        g.text(s, 0, y, &cut_ellip(&format!("listens {}", d.ports), w), cx.title_st());
        y += 1;
    }
    if g.r.h > y + 1 && !d.extras.is_empty() {
        // GPU %, VRAM, and macOS Activity Monitor fields: 12-hour energy, sleep assertions
        let parts: Vec<&str> = d.extras.split(" · ").collect();
        let fit = if parts.len() > 1 { join_fit(&parts, " · ", w) } else { cut_ellip(d.extras, w).into_owned() };
        g.text(s, 0, y, &fit, PLAIN);
        y += 1;
    }
    if g.r.h > y {
        let hints: &[&str] = if d.local && sys::IS_WINDOWS {
            &["X menu", "K end", "Enter close", "/ filter", "G grp", "t tree", "x fold", "o mine", "C cpu%", "T time", "u lazy", "Space pause", "% mem"]
        } else if d.local {
            &[
                "X signal", "K term", "Enter close", "O threads, files", "/ filter", "G grp", "t tree", "x fold", "o mine", "C cpu%", "T time", "u lazy",
                "Space pause", "% mem",
            ]
        } else {
            &["Enter close", "/ filter", "G grp", "t tree", "x fold", "o mine", "C cpu%", "T time", "u lazy", "Space pause", "% mem"]
        };
        g.text(s, 0, y, &join_fit(hints, " · ", w), cx.gtext());
    }
    hovered
}

/// Detail card for a selected process group in Group mode: group identity,
/// member count, threads, summed CPU/mem/disk/net/watts/GPU/VRAM, cumulative
/// totals, and top member PIDs.
#[allow(clippy::too_many_arguments)]
fn draw_group_detail(
    s: &mut Screen,
    g: Reg,
    grp: &GroupRollup<'_>,
    sort_key: Key,
    mem_total: Option<f64>,
    cores: f64,
    extras: &str,
    expanded: bool,
    partial: Option<(usize, usize)>,
) {
    let cx = g.cx;
    let w = g.r.w;
    if w < 12 || g.r.h < 3 {
        return;
    }
    let row = &grp.agg;
    let shown = group_display_label(cx, grp);
    let right_txt = (w >= 16).then_some(" ×");
    let left_w = w.saturating_sub(right_txt.map_or(0, ulen));
    let id_part = if grp.count == 1 { sf!(80, "{} (1 proc)", shown) } else { sf!(80, "{} ({} procs)", shown, grp.count) };
    let thr_part = if row.threads > 0 { sf!(16, "thr {}", row.threads) } else { sf!(16, "") };
    let user_part = if cx.privacy == 0 && !row.user.is_empty() { sf!(24, "{}", row.user) } else { sf!(24, "") };
    let kind_part = match (grp.id.is_cgroup, partial) {
        (true, Some((n, _))) => sf!(24, "cgroup top-{n}"),
        (false, Some((n, _))) => sf!(24, "app top-{n}"),
        (true, None) => sf!(24, "cgroup"),
        (false, None) => sf!(24, "app"),
    };
    let l0 = join_fit(&[&id_part, &thr_part, &user_part, &kind_part], " ", left_w);
    g.text(s, 0, 0, &l0, cx.title_st());
    if let Some(rt) = right_txt {
        g.text_r(s, w, 0, rt, cx.hi_st());
    }
    // Line 1: summed live metrics
    let mem_s = match (row.mem, mem_total) {
        (Some(m), Some(tot)) => sf!(32, "{} ({:.1}%)", cx.human(m, ""), m / tot * 100.0),
        (Some(m), None) => sf!(32, "{}", cx.human(m, "")),
        _ => sf!(32, "-"),
    };
    let cpu_s = cpu_shown(cx.o, row.cpu, cores).map_or_else(|| sf!(16, "-"), |c| sf!(16, "{:.1}%", c));
    let p_cpu = sf!(24, "CPU {cpu_s}");
    let p_mem = sf!(40, "MEM {mem_s}");
    let p_io = if row.rd.is_some() || row.wr.is_some() { sf!(32, "io {}/{}", rate(cx, row.rd), rate(cx, row.wr)) } else { sf!(32, "") };
    let p_net = if row.rx.is_some() || row.tx.is_some() { sf!(32, "net {}/{}", rate(cx, row.rx), rate(cx, row.tx)) } else { sf!(32, "") };
    let p_w = row.watts.map_or_else(|| sf!(16, ""), |wt| sf!(16, "{:.2}W", wt));
    let p_t = match row.time {
        Some(t) if g.r.h < 6 => sf!(24, "time {}", fmt_time(t)),
        _ => sf!(24, ""),
    };
    let l1 = if w >= 56 {
        let head = sf!(64, "{p_cpu}  {p_mem}");
        join_fit(&[&head, &p_io, &p_net, &p_w, &p_t], " ", w)
    } else {
        join_fit(&[&p_cpu, &p_mem, &p_io, &p_net, &p_w, &p_t], " ", w)
    };
    g.text(s, 0, 1, &l1, PLAIN);

    // Format a member PID snippet ("1001 python3 45.0%") respecting privacy.
    let fmt_member = |m: &procs::Row| -> String {
        let mn = cx.program(&m.name, &m.args);
        let metric = match sort_key {
            Key::Mem => m.mem.map(|v| cx.human(v, "").to_string()),
            Key::Disk => sum_pair(m.rd, m.wr).map(|v| format!("{}/s", rate(cx, Some(v)))),
            Key::Net => sum_pair(m.rx, m.tx).map(|v| format!("{}/s", rate(cx, Some(v)))),
            Key::Energy => m.watts.map(|v| format!("{v:.2}W")),
            Key::Time => m.time.map(|v| fmt_time(v).to_string()),
            Key::Cpu => cpu_shown(cx.o, m.cpu, cores).map(|v| format!("{v:.1}%")),
        };
        match metric {
            Some(met) => format!("{} {} {}", m.pid, mn, met),
            None => format!("{} {}", m.pid, mn),
        }
    };
    let format_members_line = |prefix: &str, slice: &[&procs::Row], total_remaining_after: usize| -> (String, usize) {
        let mut out = String::from(prefix);
        let mut cur_w = ulen(prefix);
        let mut shown_cnt = 0usize;
        for (i, m) in slice.iter().enumerate() {
            let item = fmt_member(m);
            let left_after = slice.len().saturating_sub(i + 1) + total_remaining_after;
            let more_tag = if left_after > 0 { sf!(16, " (+{left_after})") } else { sf!(16, "") };
            let more_w = ulen(&more_tag);
            let sep = if shown_cnt > 0 { " · " } else { "" };
            let need = ulen(sep) + ulen(&item);
            if shown_cnt == 0 {
                let budget = w.saturating_sub(cur_w + more_w);
                if ulen(&item) <= budget {
                    out.push_str(&item);
                    cur_w += ulen(&item);
                } else {
                    let cut_it = cut_ellip(&item, w.saturating_sub(cur_w));
                    out.push_str(&cut_it);
                    shown_cnt += 1;
                    break;
                }
                shown_cnt += 1;
            } else if cur_w + need + more_w <= w {
                out.push_str(sep);
                out.push_str(&item);
                cur_w += need;
                shown_cnt += 1;
            } else {
                break;
            }
        }
        let hidden = slice.len().saturating_sub(shown_cnt) + total_remaining_after;
        if hidden > 0 {
            let more = sf!(16, " (+{hidden})");
            if cur_w + ulen(&more) <= w {
                out.push_str(&more);
            }
        }
        (out, shown_cnt)
    };

    // Line 2: top member PIDs
    let mut members_shown = 0usize;
    if g.r.h >= 3 {
        let (line, n) = format_members_line("pids: ", &grp.members, 0);
        members_shown = n;
        g.text(s, 0, 2, &cut_ellip(&line, w), cx.inactive());
    }
    let mut y = 3;
    if g.r.h >= 6 {
        let p_time = sf!(24, "TIME+ {}", row.time.map_or_else(|| sf!(16, "-"), fmt_time));
        let p_rd = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "read {}", bytes(cx, row.rdtot)) } else { sf!(32, "") };
        let p_wr = if row.rdtot.is_some() || row.wrtot.is_some() { sf!(32, "written {}", bytes(cx, row.wrtot)) } else { sf!(32, "") };
        let p_net =
            if row.rxtot.is_some() || row.txtot.is_some() { sf!(40, "net rx {} tx {}", bytes(cx, row.rxtot), bytes(cx, row.txtot)) } else { sf!(40, "") };
        let sep = if w >= 56 { "  " } else { " " };
        let l = join_fit(&[&p_time, &p_rd, &p_wr, &p_net], sep, w);
        g.text(s, 0, y, &l, PLAIN);
        y += 1;
        if members_shown < grp.members.len() {
            let (line, _) = format_members_line("more: ", &grp.members[members_shown..], 0);
            g.text(s, 0, y, &cut_ellip(&line, w), cx.gtext());
        } else {
            let kind = if grp.id.is_cgroup { "cgroup" } else { "program" };
            let summary = match partial {
                Some((n, tot)) => sf!(80, "{kind} rollup (top {n}/{tot} procs) · {} threads", row.threads),
                None => sf!(80, "{kind} rollup · {} processes · {} threads", grp.count, row.threads),
            };
            g.text(s, 0, y, &cut_ellip(&summary, w), cx.gtext());
        }
        y += 1;
    }
    if g.r.h > y + 1 && !extras.is_empty() {
        let parts: Vec<&str> = extras.split(" · ").collect();
        let fit = if parts.len() > 1 { join_fit(&parts, " · ", w) } else { cut_ellip(extras, w).into_owned() };
        g.text(s, 0, y, &fit, PLAIN);
        y += 1;
    }
    if g.r.h > y {
        let fold = if expanded { "x fold" } else { "x expand" };
        let hints: &[&str] = &[fold, "Enter close", "G flat", "/ filter", "o mine", "C cpu%", "T time", "u lazy", "Space pause", "% mem"];
        g.text(s, 0, y, &join_fit(hints, " · ", w), cx.gtext());
    }
}

/// Process detail card extras line: GPU %, VRAM, macOS 12h energy / sleep
/// assertions, and (on Linux) the process's normalized cgroup / systemd unit.
fn detail_extras(cx: &btop::Ctx, row: &procs::Row, e12span: f64) -> String {
    let mut parts = mac_extras(row, e12span);
    if !row.cgroup.is_empty() {
        let shown = cx.cgroup(&row.cgroup);
        if !parts.is_empty() {
            parts.push_str(" · ");
        }
        if let Some(svc) = shown.strip_prefix("svc:") {
            parts.push_str("service ");
            parts.push_str(svc);
        } else {
            parts.push_str("cgroup ");
            parts.push_str(&shown);
        }
    }
    parts
}

/// Metric columns shared between flat/tree process rows and group/member rows
/// (starts at `x0` right after the Pid+Name columns).
#[allow(clippy::too_many_arguments)]
fn draw_metric_cols(
    s: &mut Screen,
    table_in: Reg,
    want: &[(Col, usize, bool); 10],
    on: &[bool; 10],
    x0: usize,
    y: usize,
    row: &procs::Row,
    pv: &PanelState,
    cores: f64,
    mem_total_bytes: Option<f64>,
    selected: bool,
) {
    let cx = table_in.cx;
    let mut x = x0;
    for (i, c) in want.iter().enumerate() {
        if !on[i] || c.0 == Col::Pid {
            continue;
        }
        let cw = c.1;
        match c.0 {
            Col::User => {
                table_in.text(s, x, y, cut(&row.user, cw - 1), cx.inactive());
            }
            Col::Cpu => {
                let c = cpu_shown(cx.o, row.cpu, cores);
                let t = match c {
                    Some(v) if v >= 100.0 => sf!(24, "{:.0}", v),
                    Some(v) => sf!(24, "{:.1}", v),
                    None => sf!(24, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, cx.pct_style(c.map(|v| v.min(100.0))));
            }
            Col::Gpu => {
                let t = match row.gpu {
                    Some(v) if v >= 100.0 => sf!(16, "{:.0}", v),
                    Some(v) => sf!(16, "{:.1}", v),
                    None => sf!(16, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, cx.pct_style(row.gpu.map(|v| v.min(100.0))));
            }
            Col::Threads => {
                let t = if row.threads > 0 { sf!(16, "{}", row.threads) } else { sf!(16, "-") };
                table_in.text_r(s, x + cw, y, &t, cx.gtext());
            }
            Col::Time => {
                let t = row.time.map_or_else(|| sf!(16, "-"), fmt_time);
                table_in.text_r(s, x + cw, y, &t, if is_sort_col(Col::Time, pv.key) { cx.title_st() } else { PLAIN });
            }
            Col::Mem => {
                let t = match row.mem {
                    Some(v) if pv.mem_pct => match mem_total_bytes {
                        Some(tot) => sf!(24, "{:.1}%", v / tot * 100.0),
                        None => cx.human(v, ""),
                    },
                    Some(v) => cx.human(v, ""),
                    None => sf!(24, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, if selected { cx.title_st() } else { PLAIN });
            }
            Col::Disk => {
                let t = if row.rd.is_none() && row.wr.is_none() { sf!(24, "-") } else { rate(cx, Some(row.rd.unwrap_or(0.0) + row.wr.unwrap_or(0.0))) };
                table_in.text_r(s, x + cw, y, &t, PLAIN);
            }
            Col::Net => {
                let t = if row.rx.is_none() && row.tx.is_none() { sf!(24, "-") } else { rate(cx, Some(row.rx.unwrap_or(0.0) + row.tx.unwrap_or(0.0))) };
                table_in.text_r(s, x + cw, y, &t, PLAIN);
            }
            Col::Energy => {
                let t = match row.watts {
                    Some(v) if v >= 10.0 => sf!(24, "{:.1}", v),
                    Some(v) => sf!(24, "{:.2}", v),
                    None => sf!(24, "-"),
                };
                table_in.text_r(s, x + cw, y, &t, PLAIN);
            }
            Col::Pid => {}
        }
        x += cw;
    }
}

/// Group header row name cell: `[▸][+/-]<label> (<count>) [<extra>]`.
#[allow(clippy::too_many_arguments)]
fn group_row_name(s: &mut Screen, in_: Reg, x: usize, y: usize, w: usize, grp: &GroupRollup<'_>, selected: bool, expanded: bool) {
    let cx = in_.cx;
    if w < 2 {
        return;
    }
    let mut nx = x;
    let mut avail = w;
    if selected && avail >= 2 {
        in_.put(s, nx, y, '▸', cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    if grp.count > 1 && avail >= 4 {
        in_.put(s, nx, y, if expanded { '-' } else { '+' }, cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    let shown = group_display_label(cx, grp);
    let cnt = sf!(16, " ({})", grp.count);
    let cnt_w = ulen(&cnt);
    let name_sty = if selected { cx.hi_st() } else { PLAIN };
    if avail > cnt_w + 2 {
        let label_budget = avail.saturating_sub(cnt_w + 1);
        let label = cut_ellip(&shown, label_budget);
        let nw = in_.text(s, nx, y, &label, name_sty);
        let cw = in_.text(s, nx + nw, y, &cnt, cx.title_st());
        let used = nw + cw;
        let room = avail.saturating_sub(used + 2);
        if room >= 6 {
            let extra = if let Some(vram) = grp.agg.gpu_mem {
                match grp.agg.gpu {
                    Some(g) => sf!(32, "gpu {:.0}% {}", g, cx.human(vram as f64, "")),
                    None => sf!(32, "vram {}", cx.human(vram as f64, "")),
                }
            } else if let Some(g) = grp.agg.gpu.filter(|&g| g >= 0.5) {
                sf!(32, "gpu {:.0}%", g)
            } else if grp.agg.threads > 0 {
                sf!(32, "{} thr", grp.agg.threads)
            } else {
                sf!(32, "")
            };
            if !extra.is_empty() {
                in_.text(s, nx + used + 1, y, cut(&extra, room), cx.inactive());
            }
        }
    } else {
        let label = cut_ellip(&shown, avail.saturating_sub(1).max(1));
        in_.text(s, nx, y, &label, name_sty);
    }
}

/// Expanded member row name cell under a group header: `  ├─ <pid> <name>`.
fn group_member_name(s: &mut Screen, in_: Reg, x: usize, y: usize, w: usize, row: &procs::Row, is_last: bool) {
    let cx = in_.cx;
    if w < 4 {
        return;
    }
    let pfx = if is_last { " └─ " } else { " ├─ " };
    let pw = in_.text(s, x, y, cut(pfx, w), cx.gtext());
    let mut nx = x + pw;
    let mut avail = w.saturating_sub(pw);
    if avail < 2 {
        return;
    }
    let pid_s = sf!(16, "{} ", row.pid);
    if ulen(&pid_s) + 2 < avail {
        let dw = in_.text(s, nx, y, &pid_s, cx.gtext());
        nx += dw;
        avail = avail.saturating_sub(dw);
    }
    let shown = cx.program(&row.name, &row.args);
    let name: &str = if row.name.is_empty() { "?" } else { &shown };
    in_.text(s, nx, y, cut(name, avail.saturating_sub(1).max(1)), cx.inactive());
}

/// Per-process GPU (all platforms) and macOS Activity Monitor fields for the
/// detail card: GPU %, VRAM, energy over the daemon's 12-hour ledger ("12h",
/// or the shorter time it has run), and what sleep its power assertions prevent.
pub(crate) fn mac_extras(row: &procs::Row, e12span: f64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(g) = row.gpu {
        parts.push(format!("GPU {:.1}%", g));
    }
    if let Some(v) = row.gpu_mem {
        parts.push(format!("VRAM {}", crate::textfmt::human_bytes(v as f64)));
    }
    if let Some(j) = row.e12
        && e12span > 0.0
    {
        let span = if e12span >= 12.0 * 3600.0 - 60.0 {
            "12h".to_string()
        } else if e12span >= 3600.0 {
            format!("{:.0}h", (e12span / 3600.0).floor())
        } else {
            format!("{:.0}m", (e12span / 60.0).max(1.0).floor())
        };
        let wh = j / 3600.0;
        let e = if wh >= 0.1 { format!("{:.1} Wh", wh) } else { format!("{:.0} J", j) };
        parts.push(format!("{span} energy {e}"));
    }
    if !row.sleep.is_empty() {
        parts.push(format!("preventing {}", crate::appenergy::describe_codes(&row.sleep)));
    }
    parts.join(" · ")
}

/// Program name, then (privacy off, room left) its command line dimmed.
/// Privacy 1 hides command lines and users and keeps the last part of a
/// program's path ("process 3" for one in a home directory), 2 numbers
/// every program ("process 3", the same number while the TUI runs).
#[allow(clippy::too_many_arguments)]
fn proc_name(s: &mut Screen, in_: Reg, x: usize, y: usize, w: usize, vr: &ViewRow<'_>, selected: bool) {
    let cx = in_.cx;
    if w < 2 {
        return;
    }
    let row = &vr.row;
    let mut nx = x;
    let mut avail = w;
    if selected && avail >= 2 {
        in_.put(s, nx, y, '▸', cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    if !vr.prefix.is_empty() {
        let pw = ulen(&vr.prefix).min(avail.saturating_sub(2));
        if pw > 0 {
            in_.text(s, nx, y, cut(&vr.prefix, pw), cx.gtext());
            nx += pw;
            avail = avail.saturating_sub(pw);
        }
    }
    if vr.has_children && avail >= 3 {
        let mark = if vr.collapsed_n > 0 { '+' } else { '-' };
        in_.put(s, nx, y, mark, cx.hi_st());
        nx += 1;
        avail -= 1;
    }
    let shown = cx.program(&row.name, &row.args);
    let name: &str = if row.name.is_empty() { "?" } else { &shown };
    let nw = ulen(name).min(avail.saturating_sub(1));
    in_.text(s, nx, y, cut(name, nw), if selected { cx.hi_st() } else { PLAIN });
    if vr.collapsed_n > 0 {
        let tag = sf!(16, " [+{}]", vr.collapsed_n);
        let tw = ulen(&tag);
        if nw + tw < avail {
            in_.text(s, nx + nw, y, &tag, cx.title_st());
        }
        return;
    }
    if cx.privacy > 0 || row.args.is_empty() {
        return;
    }
    let room = avail.saturating_sub(nw + 2);
    if room < 6 {
        return;
    }
    let tail = args_tail(&row.name, &row.args);
    if !tail.is_empty() {
        in_.text(s, nx + nw + 1, y, cut(tail, room), cx.inactive());
    }
}

// ---------------------------------------------------------------- sensors

fn unit_text(cx: &btop::Ctx, e: &Reading) -> super::SBuf<24> {
    let Some(v) = e.number() else {
        return match e.text() {
            Some(t) if !t.is_empty() => sf!(24, "{}", t),
            _ => sf!(24, "-"),
        };
    };
    match e.unit.name() {
        "C" => sf!(24, "{}", cx.temp(v)),
        "rpm" => sf!(24, "{:.0}rpm", v),
        "V" => sf!(24, "{:.2}V", v),
        "A" => sf!(24, "{:.2}A", v),
        "W" if v.abs() < 10.0 => sf!(24, "{:.2}W", v),
        "W" => sf!(24, "{:.1}W", v),
        "%" => sf!(24, "{:.0}%", v),
        "min" => {
            let m = v.max(0.0) as u64;
            sf!(24, "{}h{:02}m", m / 60, m % 60)
        }
        "mAh" => sf!(24, "{:.0}mAh", v),
        "Wh" => sf!(24, "{:.1}Wh", v),
        "h" => sf!(24, "{:.0}h", v),
        // seconds since an alarm was last seen, 0 while it is on
        "ago" => match v.max(0.0) as u64 {
            0 => sf!(24, "now"),
            s @ ..60 => sf!(24, "{s}s ago"),
            s @ ..3600 => sf!(24, "{}m ago", s / 60),
            s @ ..86400 => sf!(24, "{}h ago", s / 3600),
            s => sf!(24, "{}d ago", s / 86400),
        },
        _ => sf!(24, "{:.0}", v),
    }
}

fn is_drive_warn(txt: &str) -> bool {
    txt.starts_with("warn") || matches!(txt, "DEGRADED" | "FAULTED" | "OFFLINE" | "UNAVAIL" | "degraded" | "inactive")
}

fn value_style(cx: &btop::Ctx, e: &Reading) -> Style {
    if let Some(txt) = e.text()
        && is_drive_warn(txt)
    {
        return cx.warn_st();
    }
    let Some(v) = e.number() else { return cx.inactive() };
    if e.unit == Unit::Celsius {
        return cx.temp_style(v);
    }
    if e.unit == Unit::SecondsAgo && v <= 0.0 {
        return cx.warn_st();
    }
    if let Some(m) = e.max
        && m > 0.0
    {
        return cx.pct_style(Some(100.0 * v / m));
    }
    PLAIN
}

/// What a group's reading is sorted by when not all fit, the one to show
/// first highest: an alarm now, temperatures, then readings with a limit
/// by how near they are to it, and the others, unit by unit in the order
/// they came (volts do not compare with watts).
fn urgency(group: &[Reading], e: &Reading) -> (u8, isize, f64) {
    if let Some(txt) = e.text()
        && is_drive_warn(txt)
    {
        return (4, 0, 0.0);
    }
    let Some(v) = e.number() else { return (0, 0, 0.0) };
    if e.unit == Unit::SecondsAgo && v <= 0.0 {
        return (4, 0, 0.0);
    }
    if e.unit == Unit::Celsius {
        return (3, 0, v);
    }
    if let Some(m) = e.max.filter(|&m| m > 0.0) {
        return (2, 0, v / m);
    }
    if e.unit == Unit::Percent {
        return (2, 0, v / 100.0);
    }
    let first = group.iter().position(|o| o.unit == e.unit).unwrap_or(0) as isize;
    // of past alarms the latest
    (1, -first, if e.unit == Unit::SecondsAgo { -v } else { v })
}

/// A group's readings by [`urgency`], as indexes into it.
fn by_urgency(group: &[Reading]) -> Vec<usize> {
    let key: Vec<_> = group.iter().map(|e| urgency(group, e)).collect();
    let mut v: Vec<usize> = (0..group.len()).collect();
    v.sort_by(|&a, &b| key[b].partial_cmp(&key[a]).unwrap_or(std::cmp::Ordering::Equal));
    v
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
/// how many more it has. In full-screen solo mode (`solo == true`), shows a
/// scrollable, filterable, sortable table of every single sensor reading.
pub(crate) fn sensors_box(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect, solo: bool) {
    if solo {
        return sensors_box_solo(st, cx, s, r);
    }
    let loading = st.loading_msg();
    st.pv.want_sensors = true;
    let pv = &st.pv;
    let col = cx.th.cpu_box;
    let in_ = btop::box_(cx, s, r, col, btop::BOX_SENSORS, "sensors");
    if in_.r.w < 12 || in_.r.h < 1 {
        return;
    }
    if !pv.have_sensors {
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text_mid(s, m, PLAIN);
        return;
    }
    if pv.ents.is_empty() {
        in_.text(s, 0, 0, "no sensors readable on this host", cx.inactive());
        return;
    }
    let ents = &pv.ents;
    let mut spans: Vec<GroupSpan> = Vec::with_capacity(12);
    for (i, ent) in ents.iter().enumerate() {
        let g = ent.group.name();
        if spans.last().is_none_or(|sp| sp.name != g) {
            if spans.len() == 32 {
                break;
            }
            spans.push(GroupSpan { name: g, first: i, n: 0, shown: 0, max: None, temps: false });
        }
        let sp = spans.last_mut().unwrap();
        sp.n += 1;
        if let Some(v) = ent.number()
            && ent.unit == Unit::Celsius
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
    let col_reg = |col_i: usize| {
        let x0 = col_i * cw;
        let w = if col_i + 1 == ncols { in_.r.w.saturating_sub(x0) } else { cw.saturating_sub(1) };
        in_.sub(x0, 0, w, in_.r.h)
    };
    // too little room for a header and a reading per group: one summary line
    // per group (its hottest or largest reading)
    if budget < 2 * ns {
        let shown_groups = ns.min(budget);
        for (gi, sp) in spans.iter().take(shown_groups).enumerate() {
            let col_i = gi / in_.r.h;
            let g = col_reg(col_i);
            let y = gi % in_.r.h;
            let best = by_urgency(&ents[sp.first..sp.first + sp.n]).first().map(|i| sp.first + i).filter(|&e| ents[e].number().is_some());
            let val = best.map(|e| (unit_text(cx, &ents[e]), value_style(cx, &ents[e])));
            let vw = val.as_ref().map_or(0, |(v, _)| ulen(v).min(g.r.w));
            let name_room = g.r.w.saturating_sub(vw + usize::from(vw > 0));
            let nw = g.text(s, 0, y, cut(sp.name, name_room), cx.title_st());
            let cnt = sf!(16, " {}", sp.n);
            if nw + ulen(&cnt) + usize::from(vw > 0) + vw <= g.r.w {
                g.text(s, nw, y, &cnt, cx.inactive());
            }
            if let Some((v, vst)) = val {
                g.text_r(s, g.r.w, y, cut(&v, g.r.w), vst);
            }
        }
        if ns > shown_groups {
            let tag_s = sf!(24, "+{} more", ns - shown_groups);
            let segs = [(&*tag_s, cx.inactive())];
            if r.w > 13 + btop::tag_width(&segs) {
                btop::tag_r(cx, s, r, r.w.saturating_sub(1), 0, col, &segs, false);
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
    let mut col_i = 0;
    let mut cy = 0;
    let mut drawn_groups = 0usize;
    for sp in &spans {
        if col_i >= ncols {
            break;
        }
        if cy + 1 >= in_.r.h && sp.shown > 0 && cy > 0 {
            col_i += 1;
            cy = 0;
            if col_i >= ncols {
                break;
            }
        }
        drawn_groups += 1;
        let g = col_reg(col_i);
        // header: name, and "+N" / max temperature when entries are hidden
        g.text(s, 0, cy, cut(sp.name, g.r.w), cx.title_st());
        if sp.shown < sp.n {
            let more = match sp.max {
                Some(m) if sp.temps => sf!(32, "+{} max {}", sp.n - sp.shown, cx.temp(m)),
                _ => sf!(32, "+{}", sp.n - sp.shown),
            };
            let short = sf!(16, "+{}", sp.n - sp.shown);
            if ulen(sp.name) + 1 + ulen(&more) <= g.r.w {
                g.text_r(s, g.r.w, cy, &more, cx.inactive());
            } else if ulen(sp.name) + 1 + ulen(&short) <= g.r.w {
                g.text_r(s, g.r.w, cy, &short, cx.inactive());
            }
        }
        cy += 1;
        // the shown entries: all in order, or the most urgent first
        let sorted = if sp.shown < sp.n { by_urgency(&ents[sp.first..sp.first + sp.n]) } else { Vec::new() };
        for (shown, k) in (0..sp.n).enumerate() {
            if shown == sp.shown {
                break;
            }
            let e = sp.first + sorted.get(k).copied().unwrap_or(k);
            if cy >= in_.r.h {
                col_i += 1;
                cy = 0;
                if col_i >= ncols {
                    break;
                }
            }
            let gg = col_reg(col_i);
            let ent = &ents[e];
            let val = unit_text(cx, ent);
            let masked;
            let label: &str = if cx.privacy >= 2 {
                masked = super::fmt_cut(32, format_args!("{} {}", sp.name, e - sp.first + 1));
                &masked
            } else {
                &ent.label
            };
            let vw = ulen(&val).min(gg.r.w);
            let room = gg.r.w.saturating_sub(vw + 1);
            if room > 0 {
                gg.text(s, 0, cy, cut(label, room), PLAIN);
            }
            gg.text_r(s, gg.r.w, cy, cut(&val, gg.r.w), value_style(cx, ent));
            cy += 1;
        }
    }
    if ns > drawn_groups {
        let tag_s = sf!(24, "+{} more", ns - drawn_groups);
        let segs = [(&*tag_s, cx.inactive())];
        if r.w > 13 + btop::tag_width(&segs) {
            btop::tag_r(cx, s, r, r.w.saturating_sub(1), 0, col, &segs, false);
        }
    }
}

enum SensorLine<'a> {
    GroupHeader { name: &'a str, count: usize, max_temp: Option<f64> },
    Row { idx: usize, group_name: &'a str, group_ord: usize },
}

/// Whether a sensor reading is a repetitive low-level board/PMU/zone/rail
/// entry hidden in solo `⁷sensors` Simple mode (shown with `d` All or when
/// matching an active `/` search).
pub(crate) fn is_detailed_only_sensor(ent: &Reading) -> bool {
    let l = ent.label.as_str();
    let trailing_num = |prefix: &str| l.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
    trailing_num("Power Manager ")
        || trailing_num("Aux Power Manager ")
        || trailing_num("Display Zone ")
        || trailing_num("SoC Virtual ")
        || trailing_num("Power Zone ")
        || l.starts_with("Power Manager Buck")
        || l.starts_with("Power Manager LDO")
        || l.starts_with("Power Manager Switch")
        || l.starts_with("Aux Power Rail")
        || l.starts_with("Aux Power LDO")
        || l.starts_with("Aux Power Switch")
        || l.starts_with("Battery Rail")
        || l.starts_with("CPU Core Rail")
        || l.starts_with("GPU Rail")
        || l.starts_with("SoC Rail")
        || l.starts_with("PMU Die")
}

fn sensor_group_short(name: &str) -> &str {
    match name {
        "memory" => "mem",
        "battery" => "batt",
        "voltage" => "volt",
        "current" => "curr",
        other => other,
    }
}

/// Full-screen interactive solo `⁷sensors` view: shows every sensor reading in
/// a scrollable table with clickable group tabs (`g`/`G`), Simple/All mode
/// (`d`), `/` live filtering, `s` sort (`group` / `hot` / `name`), temperature
/// heat meters, and a scrollbar + range indicator.
fn sensors_box_solo(st: &mut State, cx: &btop::Ctx, s: &mut Screen, r: Rect) {
    let loading = st.loading_msg();
    st.pv.want_sensors = true;
    let col = cx.th.cpu_box;
    let in_ = btop::box_(cx, s, r, col, btop::BOX_SENSORS, "sensors");
    if in_.r.w < 12 || in_.r.h < 1 {
        st.pv.sensor_visible = 0;
        st.pv.sensor_total = 0;
        return;
    }
    if !st.pv.have_sensors {
        st.pv.sensor_visible = in_.r.h;
        st.pv.sensor_total = 0;
        let m = loading.as_deref().unwrap_or("loading…");
        in_.text_mid(s, m, PLAIN);
        return;
    }
    if st.pv.ents.is_empty() {
        st.pv.sensor_visible = in_.r.h;
        st.pv.sensor_total = 0;
        in_.text(s, 0, 0, "no sensors readable on this host", cx.inactive());
        return;
    }

    let needle = st.pv.sensor_filter.to_lowercase();
    let sort = st.pv.sensor_sort;
    let detailed = st.pv.sensor_detailed;
    // Active `/` search always scans all sensors so users can find buck/zone rails without toggling `d`.
    let show_all = detailed || !needle.is_empty();
    let hidden_detailed = st.pv.ents.iter().filter(|e| is_detailed_only_sensor(e)).count();

    // Tally visible groups (before active group filter) for the clickable pill bar.
    let mut group_pills: Vec<(String, usize)> = Vec::new();
    let mut visible_total = 0usize;
    for ent in &st.pv.ents {
        if !show_all && is_detailed_only_sensor(ent) {
            continue;
        }
        visible_total += 1;
        let gn = ent.group.name();
        if let Some(slot) = group_pills.iter_mut().find(|(g, _)| g == gn) {
            slot.1 += 1;
        } else {
            group_pills.push((gn.to_owned(), 1));
        }
    }
    st.pv.sensor_groups = group_pills.iter().map(|(g, _)| g.clone()).collect();
    // If the previously selected group is no longer present, fall back to `all`.
    let active_group = st.pv.sensor_group.clone().filter(|g| group_pills.iter().any(|(pg, _)| pg == g));
    st.pv.sensor_group = active_group.clone();
    let ents = &st.pv.ents;

    // Assign per-group 1-based ordinal for privacy >= 2 masking
    let mut group_counts: HashMap<&str, usize> = HashMap::new();
    let mut matched: Vec<(usize, &str, usize)> = Vec::with_capacity(ents.len());
    for (idx, ent) in ents.iter().enumerate() {
        let gname = ent.group.name();
        let ord = {
            let c = group_counts.entry(gname).or_insert(0);
            *c += 1;
            *c
        };
        if !show_all && is_detailed_only_sensor(ent) {
            continue;
        }
        if let Some(ref ag) = active_group
            && gname != ag
        {
            continue;
        }
        if !needle.is_empty() {
            let label_lc = if cx.privacy >= 2 { format!("{gname} {ord}") } else { ent.label.to_lowercase() };
            if !gname.to_lowercase().contains(&needle) && !label_lc.contains(&needle) {
                continue;
            }
        }
        matched.push((idx, gname, ord));
    }

    let total_all = ents.len();
    let total_matched = matched.len();
    let mut lines: Vec<SensorLine<'_>> = Vec::with_capacity(total_matched + 16);
    match sort {
        SensorSort::Group => {
            let mut gi = 0;
            while gi < matched.len() {
                let gname = matched[gi].1;
                let start = gi;
                let mut max_temp: Option<f64> = None;
                while gi < matched.len() && matched[gi].1 == gname {
                    let e = &ents[matched[gi].0];
                    if e.unit == Unit::Celsius
                        && let Some(v) = e.number()
                    {
                        max_temp = Some(max_temp.map_or(v, |m| m.max(v)));
                    }
                    gi += 1;
                }
                lines.push(SensorLine::GroupHeader { name: gname, count: gi - start, max_temp });
                for &(idx, gn, ord) in &matched[start..gi] {
                    lines.push(SensorLine::Row { idx, group_name: gn, group_ord: ord });
                }
            }
        }
        SensorSort::Value => {
            let keys: Vec<_> = matched.iter().map(|&(idx, _, _)| urgency(ents, &ents[idx])).collect();
            let mut order: Vec<usize> = (0..matched.len()).collect();
            order.sort_by(|&a, &b| keys[b].partial_cmp(&keys[a]).unwrap_or(std::cmp::Ordering::Equal).then(a.cmp(&b)));
            for oi in order {
                let (idx, gn, ord) = matched[oi];
                lines.push(SensorLine::Row { idx, group_name: gn, group_ord: ord });
            }
        }
        SensorSort::Name => {
            let mut order: Vec<usize> = (0..matched.len()).collect();
            order.sort_by(|&a, &b| {
                let (ia, ga, oa) = matched[a];
                let (ib, gb, ob) = matched[b];
                if cx.privacy >= 2 { ga.cmp(gb).then(oa.cmp(&ob)) } else { ents[ia].label.to_lowercase().cmp(&ents[ib].label.to_lowercase()).then(ga.cmp(gb)) }
            });
            for oi in order {
                let (idx, gn, ord) = matched[oi];
                lines.push(SensorLine::Row { idx, group_name: gn, group_ord: ord });
            }
        }
    }

    // Top-right border tags: filter badge first (so active filters stay visible
    // even on narrow phones), then sort (clickable), then Simple/All toggle
    // (clickable when detailed sensors exist), then count.
    let mut end = r.w.saturating_sub(1);
    let min_x = 14usize;
    if !needle.is_empty() {
        let fl = sf!(40, "/{}", cut(&st.pv.sensor_filter, 18));
        if end > min_x + ulen(&fl) + 3 {
            end = end.saturating_sub(btop::tag_r(cx, s, r, end, 0, col, &[(&fl, cx.hi_st())], false));
        }
    }
    let sort_lbl = sf!(24, "sort:{}", sort.as_str());
    let sort_segs: [Seg; 2] = [("s", cx.hi_st()), (&sf!(24, " {sort_lbl}"), cx.gtext())];
    let sort_w = btop::tag_width(&sort_segs);
    if end > min_x + sort_w {
        let w_drawn = btop::tag_r(cx, s, r, end, 0, col, &sort_segs, false);
        if w_drawn > 0 {
            st.hits.add(r.x + end - w_drawn, r.y, w_drawn, 1, Act::Key(b's'));
            end = end.saturating_sub(w_drawn);
        }
    }
    if hidden_detailed > 0 {
        let mode_lbl = if detailed { " all" } else { " simple" };
        let det_segs: [Seg; 2] = [("d", cx.hi_st()), (mode_lbl, if detailed { cx.title_st() } else { cx.gtext() })];
        let det_w = btop::tag_width(&det_segs);
        if end > min_x + det_w {
            let w_drawn = btop::tag_r(cx, s, r, end, 0, col, &det_segs, false);
            if w_drawn > 0 {
                st.hits.add(r.x + end - w_drawn, r.y, w_drawn, 1, Act::Key(b'd'));
                end = end.saturating_sub(w_drawn);
            }
        }
    }
    let cnt_lbl = if total_matched != total_all { sf!(32, "{total_matched}/{total_all}") } else { sf!(32, "{total_all} sensors") };
    if end > min_x + ulen(&cnt_lbl) + 3 {
        btop::tag_r(cx, s, r, end, 0, col, &[(&cnt_lbl, cx.gtext())], false);
    }

    // 1-row clickable group pill bar when multiple groups exist and height allows.
    let show_pills = group_pills.len() > 1 && in_.r.h >= 4;
    if show_pills {
        let mut px = 0usize;
        let max_w = in_.r.w;
        // Build pill list `(act_idx, label, count, is_selected)`: `0` = all, `1 + i` = group_pills[i].
        // On narrow screens put the active group right after `all` so it is always visible.
        let mut ordered: Vec<(usize, &str, usize, bool)> = Vec::with_capacity(group_pills.len() + 1);
        ordered.push((0, "all", visible_total, active_group.is_none()));
        if max_w < 72
            && let Some(ref ag) = active_group
            && let Some((gi, (gn, cnt))) = group_pills.iter().enumerate().find(|(_, (g, _))| g == ag)
        {
            ordered.push((gi + 1, sensor_group_short(gn), *cnt, true));
        }
        for (gi, (gn, cnt)) in group_pills.iter().enumerate() {
            if !ordered.iter().any(|(ai, _, _, _)| *ai == gi + 1) {
                ordered.push((gi + 1, sensor_group_short(gn), *cnt, active_group.as_deref() == Some(gn.as_str())));
            }
        }
        let show_counts = max_w >= 90;
        for (act_idx, name, cnt, is_sel) in ordered {
            let txt = match (is_sel, show_counts) {
                (true, true) => sf!(24, "[{name}:{cnt}]"),
                (true, false) => sf!(24, "[{name}]"),
                (false, true) => sf!(24, "{name}:{cnt}"),
                (false, false) => sf!(24, "{name}"),
            };
            let tw = ulen(&txt);
            if px + tw > max_w {
                break;
            }
            let sty = if is_sel { cx.hi_st() } else { cx.gtext() };
            let used = in_.text(s, px, 0, &txt, sty);
            if used > 0 {
                st.hits.add(in_.r.x + px, in_.r.y, used, 1, Act::SensorGroup(act_idx));
            }
            px += used + 1;
        }
    }

    let pill_h = usize::from(show_pills);
    let head = in_.r.h >= pill_h + 3;
    let head_y = pill_h;
    let body_y = pill_h + usize::from(head);
    let body_h = in_.r.h.saturating_sub(body_y);
    st.pv.sensor_visible = body_h;
    st.pv.sensor_total = lines.len();
    let max_scroll = lines.len().saturating_sub(body_h);
    st.pv.sensor_scroll = st.pv.sensor_scroll.min(max_scroll);
    let scroll = st.pv.sensor_scroll;

    let has_sb = lines.len() > body_h && body_h >= 2 && in_.r.w >= 20;
    let content_w = in_.r.w.saturating_sub(usize::from(has_sb) * 2);

    // Columns: GROUP | SENSOR | VALUE | optional BAR (for temps & % / max-bounded sensors)
    let show_group = content_w >= 34;
    let group_w = if show_group { 10 } else { 0 };
    let val_w = 12usize.min(content_w / 3).max(8);
    let bar_w = if content_w >= 58 { (content_w / 5).clamp(10, 22) } else { 0 };
    let bar_gap = usize::from(bar_w > 0);
    let grp_gap = usize::from(show_group);
    let label_w = content_w.saturating_sub(group_w + grp_gap + val_w + 1 + bar_w + bar_gap).max(6);
    let x_grp = 0;
    let x_lbl = if show_group { group_w + 1 } else { 0 };
    let x_val_end = x_lbl + label_w + 1 + val_w;
    let x_bar = x_val_end + 1;

    if head {
        let hst = cx.gtext();
        if show_group {
            in_.text(s, x_grp, head_y, cut("GROUP", group_w), hst);
        }
        in_.text(s, x_lbl, head_y, cut("SENSOR", label_w), hst);
        in_.text_r(s, x_val_end.min(content_w), head_y, "VALUE", hst);
        if bar_w > 0 && x_bar < content_w {
            in_.text(s, x_bar, head_y, cut("LEVEL", bar_w), hst);
        }
    }

    if lines.is_empty() && body_h > 0 {
        let msg = if st.pv.sensor_filter.is_empty() && !detailed && hidden_detailed > 0 {
            sf!(64, "all sensors hidden in simple mode (press d for all)")
        } else {
            sf!(64, "no sensor matches \"{}\"", cut(&st.pv.sensor_filter, 32))
        };
        in_.text(s, 0, body_y, &msg, cx.inactive());
    }

    for (k, line) in lines.iter().skip(scroll).take(body_h).enumerate() {
        let y = body_y + k;
        match *line {
            SensorLine::GroupHeader { name, count, max_temp } => {
                let hdr = match max_temp {
                    Some(m) => sf!(64, "── {name} ({count}) · max {} ", cx.temp(m)),
                    None => sf!(64, "── {name} ({count}) "),
                };
                let used = in_.text(s, 0, y, cut(&hdr, content_w), cx.title_st());
                for x in used..content_w {
                    in_.put(s, x, y, '─', btop::st_(cx.th.div_line));
                }
            }
            SensorLine::Row { idx, group_name, group_ord } => {
                let ent = &ents[idx];
                if show_group {
                    in_.text(s, x_grp, y, cut(group_name, group_w), cx.gtext());
                }
                let masked;
                let label: &str = if cx.privacy >= 2 {
                    masked = super::fmt_cut(40, format_args!("{group_name} {group_ord}"));
                    &masked
                } else {
                    &ent.label
                };
                in_.text(s, x_lbl, y, cut(label, label_w), PLAIN);
                let val = unit_text(cx, ent);
                in_.text_r(s, x_val_end.min(content_w), y, cut(&val, val_w), value_style(cx, ent));
                if bar_w > 0 && x_bar + bar_w <= content_w {
                    let pct = if ent.unit == Unit::Celsius {
                        ent.number().map(|c| c.clamp(0.0, 100.0))
                    } else if ent.unit == Unit::Percent {
                        ent.number().map(|p| p.clamp(0.0, 100.0))
                    } else if let Some(m) = ent.max.filter(|&m| m > 0.0) {
                        ent.number().map(|v| (100.0 * v / m).clamp(0.0, 100.0))
                    } else {
                        None
                    };
                    if let Some(p) = pct {
                        let grad = if ent.unit == Unit::Celsius { cx.th.temp } else { cx.th.cpu };
                        in_.meter_g(s, x_bar, y, bar_w, Some(p), grad);
                    }
                }
            }
        }
    }

    // Vertical scrollbar + bottom-right range indicator when list exceeds height
    if has_sb {
        let sx = in_.r.w - 1;
        let thumb = (body_h * body_h).div_ceil(lines.len()).clamp(1, body_h);
        let top = (scroll * (body_h - thumb)).div_ceil(max_scroll.max(1));
        for y in 0..body_h {
            let (ch, sty) = if y >= top && y < top + thumb { ('┃', cx.hi_st()) } else { ('│', cx.div_st()) };
            in_.put(s, sx, body_y + y, ch, sty);
        }
    }
    if lines.len() > body_h && r.h >= 3 && !cx.bare {
        let range = sf!(24, "{}-{}/{}", scroll + 1, (scroll + body_h).min(lines.len()), lines.len());
        if r.w > ulen(&range) + 6 {
            btop::tag_r(cx, s, r, r.w.saturating_sub(1), r.h - 1, col, &[(&range, cx.gtext())], true);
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

        let render = |st: &mut State, w: usize, h: usize| -> String {
            let mut s = Screen::default();
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            proc_box(st, &btop::Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w, h }, false);
            assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
            (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
        };

        // Tall panel without ports (r.h = 18 => in_.r.h = 16, dh = 7): GPU % and VRAM render.
        let out = render(&mut st, 80, 18);
        assert!(out.contains("GPU 42.5% · VRAM 2.0 GiB"), "expected GPU+VRAM line in:\n{out}");

        // Tall panel with both listening ports and GPU+VRAM (r.h = 19 => in_.r.h = 17, dh = 8): both render.
        st.ports.data = Some(crate::proto::listening::parse(b"t=1\n\ntcp\t0.0.0.0\t8080\t100\tpython3\tmac\t-\n").unwrap());
        let out_ports = render(&mut st, 80, 19);
        assert!(out_ports.contains("listens tcp :8080"), "expected ports line in:\n{out_ports}");
        assert!(out_ports.contains("GPU 42.5% · VRAM 2.0 GiB"), "expected GPU+VRAM line alongside ports in:\n{out_ports}");

        // VRAM-only (no GPU %): VRAM text still renders.
        st.pv.rows[0].gpu = None;
        let out_vram = render(&mut st, 80, 19);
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

        let render = |st: &mut State, cx: &btop::Ctx, w: usize, h: usize| -> String {
            let mut s = Screen::default();
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            st.hits.clear();
            proc_box(st, cx, &mut s, Rect { x: 0, y: 0, w, h }, false);
            assert_eq!(s.clipped, 0, "clipped at {w}x{h} privacy={} grouped={}", cx.privacy, st.pv.grouped);
            (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
        };

        // 1. Normal mode detail card shows Linux cgroup alongside GPU/VRAM.
        st.pv.selected_pid = Some(100);
        st.pv.detail = true;
        let out_flat = render(&mut st, &btop::Ctx::DEFAULT, 90, 18);
        assert!(out_flat.contains("cgroup docker:a1b2c3d4e5f6"), "expected cgroup in detail card:\n{out_flat}");
        assert!(st.hits.has(Act::Key(b'G')), "expected clickable Grp header toggle");

        // Privacy mode anonymizes cgroup in normal detail card too.
        let anon = crate::tui::anon::Anon::new();
        let cx_priv1 = btop::Ctx::new(&btheme::DEFAULT_THEME, &btheme::Opts::DEFAULT, 1, &anon);
        let out_flat_priv = render(&mut st, &cx_priv1, 90, 18);
        assert!(!out_flat_priv.contains("docker:a1b2c3d4e5f6"), "cgroup leaked at privacy=1:\n{out_flat_priv}");
        assert!(out_flat_priv.contains("cgroup group "), "expected anonymized cgroup:\n{out_flat_priv}");

        // 2. Group mode renders header tag, member counts, and allows Enter detail + x expansion.
        assert!(st.pv.on_key(b'G', &st.info));
        let out_grp = render(&mut st, &btop::Ctx::DEFAULT, 90, 18);
        assert!(out_grp.contains("docker:a1b2c3d4e5f6 (2)"), "expected docker group with count:\n{out_grp}");
        assert!(out_grp.contains("postgresql.service (1)"), "expected systemd group with count:\n{out_grp}");
        assert!(out_grp.contains("secret-app (1)"), "expected program fallback group:\n{out_grp}");
        assert!(st.hits.has(Act::ProcGroup(0)), "expected clickable group row");

        // Enter selects top group and opens group detail card with member PIDs + summed GPU/VRAM.
        assert!(st.pv.on_key(b'\r', &st.info));
        assert_eq!(st.pv.selected_group, Some(GroupId { is_cgroup: true, key: "docker:a1b2c3d4e5f6".into() }));
        assert!(st.pv.detail);
        let out_gd = render(&mut st, &btop::Ctx::DEFAULT, 90, 18);
        assert!(out_gd.contains("docker:a1b2c3d4e5f6 (2 procs)"), "expected group detail header:\n{out_gd}");
        assert!(out_gd.contains("pids: 100 python3") && out_gd.contains("101 worker"), "expected member pids:\n{out_gd}");
        assert!(out_gd.contains("GPU 50.0% · VRAM 3.0 GiB"), "expected summed GPU+VRAM in group detail:\n{out_gd}");

        // `x` expands group members inline underneath the group header.
        assert!(st.pv.on_key(b'x', &st.info));
        let out_exp = render(&mut st, &btop::Ctx::DEFAULT, 90, 22);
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
        let out_gp1 = render(&mut st, &cx_priv1, 90, 20);
        assert!(!out_gp1.contains("docker:a1b2c3d4e5f6"), "docker cgroup leaked at privacy=1:\n{out_gp1}");
        assert!(!out_gp1.contains("postgresql.service"), "systemd unit leaked at privacy=1:\n{out_gp1}");
        assert!(!out_gp1.contains("secret-app"), "home-dir app leaked at privacy=1:\n{out_gp1}");
        assert!(!out_gp1.contains("worker"), "home-dir member leaked at privacy=1:\n{out_gp1}");
        assert!(out_gp1.contains("group 1") && out_gp1.contains("group 2"), "expected anonymized groups:\n{out_gp1}");

        // Narrow/mobile terminal widths render cleanly with zero clipping and no duplicate grp tag.
        for (w, h) in [(40, 18), (44, 24), (56, 16)] {
            let cx_bare = btop::Ctx { bare: w < btop::BARE_BELOW, ..btop::Ctx::DEFAULT };
            let out_mob = render(&mut st, &cx_bare, w, h);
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

        let render = |st: &mut State, w: usize, h: usize| -> String {
            let mut s = Screen::default();
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            st.hits.clear();
            proc_box(st, &btop::Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w, h }, false);
            assert_eq!(s.clipped, 0);
            (0..h).map(|y| s.back[y * w..(y + 1) * w].iter().map(|c| c.ch).collect::<String>()).collect::<Vec<_>>().join("\n")
        };

        let out = render(&mut st, 90, 18);
        assert!(out.contains("top 4/1200 procs"), "expected partial rollup badge in footer:\n{out}");

        // Select the second group (ungrouped program `worker`) and expand ONLY it:
        // cgroup `worker` stays collapsed and unselected.
        st.pv.select_group_idx(1);
        assert_eq!(st.pv.selected_group, Some(GroupId { is_cgroup: false, key: "worker".into() }));
        assert!(st.pv.on_key(b'x', &st.info));
        assert!(st.pv.on_key(b'\r', &st.info));
        let out2 = render(&mut st, 90, 20);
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
        let _ = render(&mut st, 90, 20);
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
}

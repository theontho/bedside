//! TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
//! power, energy) plus jobs that ended in the last 24 h. Data comes from the
//! daemon's 'j' request every 2 s: the first asks for the whole day, later
//! ones only for what ended since the newest end held (`Feed`), merged into
//! the list. In the fleet view (`f`, then `j`) it
//! lists every host's jobs at once, each tagged with its host and priced at
//! its host's price per kWh.
use super::anon::Kind;
use super::btop::Ctx;
use super::term::{Color, Screen, Style};
use super::{BLOCKS, ListScroll, SBuf, more_tag, pct_color, sf, ulen, watts_str};
use crate::proto::Conn;
use crate::proto::jobs::{Job, JobGroup};
use crate::sys;

const MAX_ROWS: usize = 48;
/// Jobs kept from all hosts together in the fleet view (each list).
const MAX_FLEET_ROWS: usize = 192;
/// Ended jobs one host's list keeps (the newest).
const MAX_DONE: usize = 2000;
/// Seconds an incremental ask reaches back before the newest end held, for
/// jobs whose summary is written a moment after a later one's.
const OVERLAP_S: i64 = 120;
const DAY: i64 = 86400;
/// The series of a job (`k` answers, `now` in `j` answers), as the daemon
/// names them (src/jobs.rs): cores, system cores, MiB, KiB/s read and
/// written, % stalled on CPU, memory and I/O, VRAM MiB, GPU busy %, watts.
const SERIES: [&str; NSER] = ["cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"];
const NSER: usize = 11;
const S_CPU: usize = 0;
const S_MEM: usize = 2;
const S_PSI: usize = 5;
const S_VRAM: usize = 8;
const S_SM: usize = 9;
const S_W: usize = 10;
/// Seconds between asks for a running job's series while its detail is
/// shown (the `j` answers' latest values fill in between).
const SERIES_EVERY_NS: u64 = 10_000_000_000;
/// Buckets a job's series keeps (the daemon sends at most ~4000).
const MAX_BUCKETS: usize = 8192;

#[derive(Default, Clone)]
struct Row {
    /// the host it runs on (its label as shown), its price per kWh and
    /// currency, the index of its host in the fleet and whether that host
    /// runs macOS (fleet view)
    host: String,
    price: Option<f64>,
    cur: String,
    hidx: usize,
    macos: bool,
    lease: String,
    unit: String,
    start: f64,
    label: String,
    who: String,
    agent_kind: String,
    agent_session: String,
    wall: f64,
    res_cores: f64,
    res_mem: f64, // bytes (agent-coord "mem")
    cores_now: Option<f64>,
    cores_avg: f64,
    cores_p95: f64,
    mem_now: Option<f64>, // MiB
    mem_peak: f64,        // bytes
    vram: Option<f64>,    // MiB
    vram_peak: f64,
    sm: Option<f64>,
    /// a finished job's seconds with GPU work (null: not measured)
    gpu_s: f64,
    watts: Option<f64>,
    e_wh: f64,
    end: f64,
    spark: Vec<Option<f32>>, // last 60 core counts, oldest first
    // what the drill-down shows besides (Detail)
    repo: String,
    locks: String,
    user_s: f64,
    sys_s: f64,
    cores_max: f64,
    mem_avg: f64, // bytes
    io_r: f64,    // bytes
    io_w: f64,
    /// seconds stalled on CPU, memory and I/O (null: not measured, macOS)
    psi_s: [Option<f64>; 3],
    e_cpu_wh: f64,
    e_gpu_wh: f64,
    sm_avg: Option<f64>,
    /// a running job's latest value of each series (`now`), in the order
    /// of SERIES
    now: [Option<f64>; NSER],
}

impl Row {
    fn from_job(o: &Job) -> Row {
        let mut r = Row {
            lease: o.lease.clone(),
            unit: o.unit.clone(),
            start: o.start as f64,
            label: o.label.clone(),
            who: o.requester.clone(),
            agent_kind: o.agent_kind.clone().unwrap_or_default(),
            agent_session: o.agent_session.clone().unwrap_or_default(),
            wall: o.wall,
            res_cores: o.res_cores,
            res_mem: o.res_mem as f64,
            cores_avg: o.cores_avg,
            cores_p95: o.cores_p95,
            mem_peak: o.mem_peak as f64,
            vram_peak: o.vram_peak.unwrap_or(0) as f64,
            gpu_s: o.gpu_active_s.unwrap_or(0.0),
            e_wh: o.e_wh,
            end: o.end.unwrap_or(0) as f64,
            spark: vec![None; 60],
            repo: o.repo.clone(),
            locks: o.locks.join(","),
            user_s: o.cpu_user_s,
            sys_s: o.cpu_sys_s,
            cores_max: o.cores_max,
            mem_avg: o.mem_avg as f64,
            io_r: o.io_r as f64,
            io_w: o.io_w as f64,
            psi_s: [o.psi_cpu_s, o.psi_mem_s, o.psi_io_s],
            e_cpu_wh: o.e_cpu_wh,
            e_gpu_wh: o.e_gpu_wh,
            sm_avg: o.sm_avg,
            ..Row::default()
        };
        r.cores_now = o.now("cpu");
        r.mem_now = o.now("mem");
        r.vram = o.now("vram");
        r.sm = o.now("sm");
        r.watts = o.now("w");
        for (slot, name) in r.now.iter_mut().zip(SERIES) {
            *slot = o.now(name);
        }
        for (slot, e) in r.spark.iter_mut().zip(&o.spark) {
            *slot = e.map(|f| f as f32);
        }
        r
    }

    /// The label, or the lease without one: "job 3" at privacy 1 and
    /// above (a lease is a number: it stays).
    fn name(&self, cx: &Ctx) -> std::borrow::Cow<'_, str> {
        if self.label.is_empty() { std::borrow::Cow::Borrowed(&self.lease) } else { cx.work(Kind::Job, &self.label) }
    }

    fn same_job(&self, o: &Row) -> bool {
        self.same_run(o) && self.end == o.end
    }

    /// The same run, running or ended (`end` is set once it ends), on the
    /// same host (fleet view).
    fn same_run(&self, o: &Row) -> bool {
        self.hidx == o.hidx && self.lease == o.lease && self.unit == o.unit && self.start == o.start
    }

    /// The key to ask `k` with: a Linux unit names the lease and the run
    /// (`agent-coord-L42-1234.scope`); a lease id alone is shorter but may
    /// repeat, and a macOS "unit" (`pid-123`) repeats sooner.
    fn series_key(&self) -> &str {
        if self.unit.is_empty() || !self.lease.is_empty() && !self.unit.contains(&self.lease) { &self.lease } else { &self.unit }
    }
}

/// A job's series over its lifetime (a `k` answer), one column per SERIES
/// entry (NaN: no data), bucket i at `start + i * step`.
#[derive(Default, Clone)]
struct Series {
    start: i64,
    step: i64,
    cols: Vec<Vec<f32>>,
}

impl Series {
    fn from_history(f: &crate::proto::RFrame) -> Series {
        let n = (f.nb as usize).min(MAX_BUCKETS);
        let cols = SERIES
            .iter()
            .map(|name| match f.find(name) {
                Some(sr) => (0..n).map(|i| sr.avg(i).map_or(f32::NAN, |v| v as f32)).collect(),
                None => vec![f32::NAN; n],
            })
            .collect();
        Series { start: f.start, step: (f.step as i64).max(1), cols }
    }

    /// Put the latest values (`now` of a `j` answer) at time `t`.
    fn put(&mut self, t: i64, now: &[Option<f64>; NSER]) {
        if t < self.start {
            return;
        }
        let i = ((t - self.start) / self.step) as usize;
        if i >= MAX_BUCKETS {
            return;
        }
        for (col, v) in self.cols.iter_mut().zip(now) {
            if col.len() <= i {
                col.resize(i + 1, f32::NAN);
            }
            if let Some(v) = v {
                col[i] = *v as f32;
            }
        }
    }

    /// Column `c` from time `from` up to `to`.
    fn span(&self, c: usize, from: i64, to: i64) -> &[f32] {
        let col = &self.cols[c];
        let i0 = ((from - self.start).max(0) / self.step) as usize;
        let i1 = ((to - self.start).max(0) / self.step) as usize + 1;
        &col[i0.min(col.len())..i1.min(col.len())]
    }
}

/// The drill-down of one job (Enter in the jobs view): its row as the
/// latest answers have it and its series over its lifetime.
#[derive(Clone)]
pub struct Detail {
    row: Row,
    running: bool,
    series: Option<Series>,
    /// when `k` was last asked (0: to ask now)
    req_ns: u64,
    /// the daemon keeps no series for jobs (`E NoJobs`)
    no_series: bool,
}

/// One host's jobs, merged from its answers: running jobs as of the last
/// answer, and the jobs that ended in the last 24 h (newest first).
/// Finished jobs of one label over a long period (a `groups` answer).
#[derive(Default, Clone)]
struct Group {
    host: String,
    price: Option<f64>,
    cur: String,
    label: String,
    jobs: f64,
    wall: f64,
    used_core_h: f64,
    res_core_h: f64,
    p95: f64,
    mem_peak: f64,
    vram_peak: f64,
    gpu_h: f64,
    wh: f64,
}

impl Group {
    fn from_group(o: &JobGroup) -> Group {
        Group {
            label: o.label.clone(),
            jobs: o.jobs as f64,
            wall: o.wall_s,
            used_core_h: o.used_core_h,
            res_core_h: o.res_core_h,
            p95: o.cores_p95_max,
            mem_peak: o.mem_peak as f64,
            vram_peak: o.vram_peak as f64,
            gpu_h: o.gpu_h,
            wh: o.wh,
            ..Group::default()
        }
    }
}

/// A host's jobs totals over a period (`Feed::group_totals`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroupTotals {
    /// the start they count from
    pub from: i64,
    pub jobs: f64,
    pub wh: f64,
    /// the daemon left some labels out (the least energy): the totals are
    /// lower bounds
    pub partial: bool,
}

#[derive(Default, Clone)]
pub struct Feed {
    live: Vec<Row>,
    /// running jobs in the last answer (`live` keeps at most MAX_ROWS)
    live_n: usize,
    done: Vec<Row>,
    /// totals by label of the jobs that ended since `groups_from` (a
    /// `JOBS_GROUPS` answer; `groups_from` 0: none came)
    groups: Vec<Group>,
    groups_from: i64,
    /// labels left out of `groups` (the least energy)
    groups_more: f64,
    /// the end of the oldest finished job kept, when later than asked
    oldest: i64,
    /// an answer came
    have: bool,
    /// the last answer says agent-coord's state.json is missing
    /// (`agent_coord` false)
    no_agent_coord: bool,
}

impl Feed {
    pub fn have(&self) -> bool {
        self.have
    }

    /// Running jobs as of the last answer (all of them, not only the
    /// `MAX_ROWS` kept to show).
    pub fn running(&self) -> usize {
        self.live_n
    }

    /// The totals by label held, summed; None before a `JOBS_GROUPS`
    /// answer.
    pub fn group_totals(&self) -> Option<GroupTotals> {
        // (0.0 + : an empty sum is -0.0)
        (self.groups_from != 0).then(|| GroupTotals {
            from: self.groups_from,
            jobs: 0.0 + self.groups.iter().map(|g| g.jobs).sum::<f64>(),
            wh: 0.0 + self.groups.iter().map(|g| g.wh).sum::<f64>(),
            partial: self.groups_more > 0.0,
        })
    }

    /// The `since` to ask with: the whole day until an answer came, then
    /// from shortly before the newest end held. (An answer covering more,
    /// as from a daemon that ignores it, is merged all the same.)
    pub fn since(&self, now: i64) -> i64 {
        let day = now - DAY;
        match self.done.first() {
            Some(r) if self.have => day.max(r.end as i64 - OVERLAP_S),
            _ => day,
        }
    }

    /// Whether the totals held are for about the last `days` days.
    fn groups_for(&self, days: u16, now: i64) -> bool {
        self.groups_from != 0 && (self.groups_from - (now - days as i64 * DAY)).abs() < DAY / 2
    }

    /// Merge a jobs answer at `now`: running jobs are replaced, ended ones
    /// added (a job already held is kept once), those older than 24 h
    /// dropped. False when the answer does not parse (nothing changes).
    pub fn merge(&mut self, payload: &[u8], now: i64) -> bool {
        let Ok(val) = crate::proto::jobs::parse(payload) else {
            return false;
        };
        self.no_agent_coord = !val.agent_coord;
        // a `JOBS_GROUPS` answer: the running jobs and the totals by label
        if let Some(g) = &val.groups {
            self.groups = g.iter().map(Group::from_group).collect();
            self.groups_from = val.from.unwrap_or(1);
            self.groups_more = val.groups_more as f64;
            self.oldest = val.oldest.unwrap_or(0);
        }
        self.live_n = val.live.len();
        self.live = val.live.iter().take(MAX_ROWS).map(Row::from_job).collect();
        self.live.sort_by(|x, y| y.watts.unwrap_or(0.0).total_cmp(&x.watts.unwrap_or(0.0)));
        self.done.extend(val.done.iter().map(Row::from_job));
        let cutoff = (now - DAY) as f64;
        self.done.retain(|r| r.end >= cutoff);
        self.done.sort_by(|x, y| {
            y.end.total_cmp(&x.end).then_with(|| x.lease.cmp(&y.lease)).then_with(|| x.unit.cmp(&y.unit)).then_with(|| x.start.total_cmp(&y.start))
        });
        self.done.dedup_by(|a, b| a.same_job(b));
        self.done.truncate(MAX_DONE);
        self.have = true;
        true
    }
}

#[derive(Default)]
pub struct View {
    pub last_req_ns: u64,
    /// True when the caller drew the touch dock directly below this view.
    pub(crate) has_dock: bool,
    /// The jobs shown: the host's merged answers (the per-host cache keeps
    /// them), or the fleet's hosts together.
    pub feed: Feed,
    /// When the shown list was cached (restored from the host cache), or 0
    /// when it is fresh from the daemon.
    pub cached_at: i64,
    /// merged from the fleet's hosts (host tags, fleet footer)
    fleet: bool,
    /// jobs scrolled past, running ones first (arrows, PgUp/PgDn, wheel)
    pub scroll: ListScroll,
    /// the period shown (`d`): 24 h of jobs, or totals by label over 7,
    /// 30 or `job_days` days (`D`)
    pub period: usize,
    /// when the totals by label were last asked for
    pub groups_req_ns: u64,
    /// a daemon shown tracks jobs (`jobs=1`), and so keeps totals by
    /// label; set before drawing
    pub groups_supported: bool,
    /// the job selected (running ones first, then those that ended), and
    /// its drill-down while open
    pub sel: usize,
    pub detail: Option<Box<Detail>>,
    /// the series keys asked with `k` (with the fleet index of the host
    /// asked, 0 in a host's view), oldest first: each daemon answers in
    /// order, so each answer (or `E NoJobs`) is for the oldest one asked of
    /// its host, and is dropped when the drill-down now shows another job
    series_asked: std::collections::VecDeque<(usize, String)>,
    /// the fleet's host names as shown now (privacy), by fleet index: the
    /// drill-down's title names its job's host by them, also once the job
    /// left the list
    pub host_labels: Vec<String>,
}

/// One host's jobs for the fleet view (`View::set_fleet`).
pub struct FleetFeed<'a> {
    /// the host's index in the fleet (its connection answers `k`)
    pub idx: usize,
    /// its name as shown (privacy: "host N")
    pub label: String,
    pub feed: &'a Feed,
    /// price per kWh and currency
    pub price: Option<f64>,
    pub cur: String,
    pub macos: bool,
}

/// Seconds between asks for the totals by label (they change slowly; the
/// daemon caches them as long).
const GROUPS_EVERY_NS: u64 = 60_000_000_000;

/// The periods `d` cycles through, in days: 1 (each job of the last 24 h),
/// 7, 30 and the custom one (`job_days`, `D`).
pub fn periods(c: u16) -> Vec<u16> {
    let mut p = vec![1, 7, 30];
    if c > 0 && !p.contains(&c) {
        p.push(c);
    }
    p
}

/// The jobs request: live jobs and those that ended at or after `since`
/// (`Feed::since`).
pub fn request_frame(b: &mut Vec<u8>, since: i64) {
    crate::proto::jobs_frame(b, since, 0);
}

fn dur(s: f64) -> SBuf<24> {
    sf!(24, "{}", crate::textfmt::Dur { s: s.max(0.0) as u64, secs: true, days_from: 86400 })
}

/// The request for one job's series (`k`): its lease id or unit.
pub fn series_request_frame(b: &mut Vec<u8>, key: &str) {
    crate::proto::job_series_frame(b, key);
}

/// The request for the totals by label of the last `days` days.
pub fn groups_request_frame(b: &mut Vec<u8>, days: u16, now: i64) {
    crate::proto::jobs_frame(b, now - days as i64 * DAY, crate::proto::JOBS_GROUPS);
}

/// Whether to ask a host for its totals by label now: a long period is
/// shown and they are missing, for another period, or a minute old.
pub fn groups_due(feed: &Feed, days: u16, req_ns: u64, now_ns: u64) -> bool {
    if days <= 1 {
        return false;
    }
    let since = now_ns.saturating_sub(req_ns);
    req_ns == 0 || since >= GROUPS_EVERY_NS || (!feed.groups_for(days, sys::now()) && since >= 2_000_000_000)
}

impl View {
    /// The period shown, in days (1: each job of the last 24 h), with
    /// `job_days` the custom one.
    pub fn days(&self, job_days: u16) -> u16 {
        let p = periods(job_days);
        p[self.period.min(p.len() - 1)]
    }

    /// `d`: the next period.
    pub fn on_key(&mut self, k: u8, job_days: u16) -> bool {
        if k != b'd' || self.detail.is_some() {
            return false;
        }
        self.period = (self.period + 1) % periods(job_days).len();
        self.groups_req_ns = 0;
        self.scroll = ListScroll::default();
        true
    }

    /// Show the custom period (`job_days`, just set).
    pub fn want_custom(&mut self, c: u16) {
        self.period = periods(c).iter().position(|&d| d == c).unwrap_or(0);
        self.groups_req_ns = 0;
        self.scroll = ListScroll::default();
    }

    /// Ask for the jobs list at most every 2 s, and for the totals by label
    /// of a long period when due (`groups`: the daemon tracks jobs,
    /// `jobs=1` in its info).
    pub fn maybe_request(&mut self, cn: &mut Conn, groups: bool, job_days: u16) {
        let now = sys::mono_ns();
        let days = self.days(job_days);
        if groups && groups_due(&self.feed, days, self.groups_req_ns, now) {
            self.groups_req_ns = now;
            let mut b = Vec::with_capacity(16);
            groups_request_frame(&mut b, days, sys::now());
            let _ = cn.send(&b);
        }
        self.ask_series(cn, now);
        if self.last_req_ns != 0 && now - self.last_req_ns < 2_000_000_000 {
            return;
        }
        self.last_req_ns = now;
        let mut b = Vec::with_capacity(13);
        request_frame(&mut b, self.feed.since(sys::now()));
        let _ = cn.send(&b);
    }

    /// Ask for the drill-down's series over `cn` (its host's connection):
    /// once, and a running job's again now and then.
    pub fn ask_series(&mut self, cn: &mut Conn, now: u64) {
        if let Some(d) = self.detail.as_mut()
            && !d.no_series
            && (d.req_ns == 0 || d.running && now.saturating_sub(d.req_ns) >= SERIES_EVERY_NS)
        {
            d.req_ns = now;
            let mut b = Vec::with_capacity(64);
            series_request_frame(&mut b, d.row.series_key());
            if cn.send(&b).is_ok() {
                self.series_asked.push_back((d.row.hidx, d.row.series_key().to_string()));
            }
        }
    }

    /// The fleet's host `hidx` connected anew: what was asked of it on its
    /// old connection never comes; the drill-down of one of its jobs asks
    /// again (a running job's, or an ended one's final ask).
    pub fn host_reconnected(&mut self, hidx: usize) {
        self.series_asked.retain(|(h, _)| *h != hidx);
        if let Some(d) = self.detail.as_mut().filter(|d| d.row.hidx == hidx) {
            // (its daemon may have changed: a `NoJobs` is asked again too)
            d.req_ns = 0;
            d.no_series = false;
        }
    }

    /// The fleet index of the host whose job the drill-down shows (fleet
    /// view).
    pub fn detail_host(&self) -> Option<usize> {
        self.detail.as_ref().map(|d| d.row.hidx)
    }

    /// A jobs answer from the daemon: fresh, merged into the list.
    pub fn on_jobs(&mut self, payload: &[u8]) {
        self.on_jobs_at(payload, sys::now());
    }

    /// on_jobs at `now` (tests: answers captured on another day). The
    /// selection stays on its job as the list re-sorts and grows.
    pub fn on_jobs_at(&mut self, payload: &[u8], now: i64) {
        let selected = self.shown_row();
        if self.feed.merge(payload, now) {
            self.fleet = false;
            self.cached_at = 0;
            self.reselect(selected);
        }
    }

    /// The job the selection (or the drill-down, while open) is on: the
    /// one to keep selected as the list changes.
    fn shown_row(&self) -> Option<Row> {
        match self.detail.as_ref() {
            Some(d) => Some(d.row.clone()),
            // the totals by label (a long period: not index 0) scroll, and
            // keep no job selected
            None if self.period == 0 => self.row_at(self.sel).map(|(r, _)| r.clone()),
            None => None,
        }
    }

    /// After the list changed: the selection back on its job `r` (by
    /// host, lease and run, wherever it moved: re-sorted, or ended), and
    /// the drill-down's row updated.
    fn reselect(&mut self, r: Option<Row>) {
        if let Some(i) = r.and_then(|r| self.index_of(&r)) {
            self.sel = i;
            self.scroll.follow(i);
        }
        self.follow_detail();
    }

    /// Row `i` of the list, running ones first, and whether it runs.
    fn row_at(&self, i: usize) -> Option<(&Row, bool)> {
        let live = self.feed.live.len();
        if i < live { self.feed.live.get(i).map(|r| (r, true)) } else { self.feed.done.get(i - live).map(|r| (r, false)) }
    }

    /// Where job `r` is in the list (running ones first).
    fn index_of(&self, r: &Row) -> Option<usize> {
        let (live, done) = (&self.feed.live, &self.feed.done);
        live.iter().position(|o| o.same_run(r)).or_else(|| done.iter().position(|o| o.same_run(r)).map(|i| live.len() + i))
    }

    /// Whether a series answer (or error) from host `hidx` is for the job
    /// shown: each host answers in the order asked; one not asked for
    /// here (tests) is taken.
    fn series_is_shown(&mut self, hidx: usize) -> bool {
        let asked = self.series_asked.iter().position(|(h, _)| *h == hidx).and_then(|i| self.series_asked.remove(i));
        self.detail.as_ref().is_some_and(|d| d.row.hidx == hidx && asked.is_none_or(|(_, k)| k == d.row.series_key()))
    }

    /// The drill-down follows its job in the new answer: a running job's
    /// latest values go into its graphs; one that ended gets its final
    /// numbers and its whole series asked for once more.
    fn follow_detail(&mut self) {
        let Some(d) = self.detail.as_mut() else { return };
        if let Some(r) = self.feed.live.iter().find(|r| r.same_run(&d.row)) {
            d.row = r.clone();
            d.running = true;
            if let Some(sr) = d.series.as_mut() {
                sr.put(r.start as i64 + r.wall as i64, &r.now);
            }
        } else if let Some(r) = self.feed.done.iter().find(|r| r.same_run(&d.row)) {
            if d.running {
                d.running = false;
                d.req_ns = 0;
            }
            d.row = r.clone();
        }
    }

    /// A job's series (a `C` answer of tier `job`) for the drill-down.
    pub fn on_series(&mut self, f: &crate::proto::RFrame) {
        self.on_series_from(0, f);
    }

    /// on_series from the fleet's host `hidx`.
    pub fn on_series_from(&mut self, hidx: usize, f: &crate::proto::RFrame) {
        if !self.series_is_shown(hidx) {
            return;
        }
        if let Some(d) = self.detail.as_mut() {
            let mut sr = Series::from_history(f);
            // the latest values already shown stay until the series has them
            if d.running {
                sr.put(d.row.start as i64 + d.row.wall as i64, &d.row.now);
            }
            d.series = Some(sr);
        }
    }

    /// The daemon keeps no job series (`E NoJobs` to `k`).
    pub fn on_series_error(&mut self) {
        self.on_series_error_from(0);
    }

    /// on_series_error from the fleet's host `hidx`.
    pub fn on_series_error_from(&mut self, hidx: usize) {
        if !self.series_is_shown(hidx) {
            return;
        }
        if let Some(d) = self.detail.as_mut() {
            d.no_series = true;
        }
    }

    /// A job's row can be selected and opened: the jobs of the last 24 h
    /// (one host's or the fleet's; not the totals by label).
    fn selectable(&self, job_days: u16) -> bool {
        self.days(job_days) <= 1
    }

    fn items(&self) -> usize {
        self.feed.live.len() + self.feed.done.len()
    }

    /// Arrows, PgUp/PgDn, Home/End: move the selection (the list scrolls
    /// to keep it in view), or scroll the totals by label. In a job's
    /// drill-down they show the previous or next job of the list in its
    /// place (stopping at either end, no wrap).
    pub fn nav(&mut self, n: super::Nav, job_days: u16) -> bool {
        use super::Nav;
        let items = self.items();
        if self.detail.is_none() && (!self.selectable(job_days) || items == 0) {
            return self.scroll.nav(n);
        }
        if items == 0 {
            return false;
        }
        let page = self.scroll.page();
        // the job shown, where the list now has it (the selection when it
        // left the list)
        let shown_at = self.detail.as_ref().and_then(|d| self.index_of(&d.row));
        let old = shown_at.unwrap_or(self.sel).min(items - 1);
        let new = match n {
            Nav::Up => old.saturating_sub(1),
            Nav::Down => (old + 1).min(items - 1),
            Nav::PageUp => old.saturating_sub(page),
            Nav::PageDown => (old + page).min(items - 1),
            Nav::Home => 0,
            Nav::End => items - 1,
        };
        self.sel = new;
        let moved = self.scroll.follow(new);
        if self.detail.is_some() {
            // the same job (at an end): nothing to ask for again; a job
            // that left the list gives way to any row
            return Some(new) != shown_at && self.open_at(new);
        }
        moved || new != old
    }

    /// Enter: open the selected job's drill-down. False when there is
    /// none to open.
    pub fn open(&mut self, job_days: u16) -> bool {
        if self.detail.is_some() || !self.selectable(job_days) {
            return false;
        }
        self.open_at(self.sel.min(self.items().saturating_sub(1)))
    }

    /// Show row `i`'s drill-down (its series asked for at the next
    /// request; answers for the job shown before are dropped).
    fn open_at(&mut self, i: usize) -> bool {
        let Some((row, running)) = self.row_at(i).map(|(r, run)| (r.clone(), run)) else { return false };
        self.sel = i;
        self.detail = Some(Box::new(Detail { row, running, series: None, req_ns: 0, no_series: false }));
        true
    }

    /// The drill-down waits for its series (headless dumps wait for it).
    pub fn waiting_series(&self) -> bool {
        self.detail.as_ref().is_some_and(|d| d.series.is_none() && !d.no_series)
    }

    /// Esc: close the drill-down, the selection on the job it showed last.
    pub fn close(&mut self) -> bool {
        let Some(d) = self.detail.take() else { return false };
        if let Some(i) = self.index_of(&d.row) {
            self.sel = i;
            self.scroll.follow(i);
        }
        true
    }

    /// Show a cached list saved at `saved` (marked with its age); later
    /// answers are merged into it.
    pub fn restore(&mut self, feed: Feed, saved: i64) {
        self.feed = feed;
        self.cached_at = if self.feed.have { saved } else { 0 };
    }

    /// Forget the shown list (host switch): loading until an answer comes.
    pub fn reset(&mut self) {
        self.feed = Feed::default();
        self.cached_at = 0;
        self.last_req_ns = 0;
        self.groups_req_ns = 0;
        self.scroll = ListScroll::default();
        self.sel = 0;
        self.detail = None;
        self.series_asked.clear();
    }

    /// The fleet view: every host's list together, each row tagged with
    /// its host (label, index, price). The selection and the drill-down
    /// stay on their job.
    pub fn set_fleet(&mut self, hosts: &[FleetFeed<'_>], job_days: u16) {
        let selected = if self.fleet { self.shown_row() } else { None };
        self.fleet = true;
        self.cached_at = 0;
        let days = self.days(job_days);
        let f = &mut self.feed;
        f.live.clear();
        f.done.clear();
        f.groups.clear();
        f.groups_from = 0;
        f.groups_more = 0.0;
        f.oldest = 0;
        f.have = false;
        f.live_n = 0;
        // "no agent-coord" only when no host has it
        f.no_agent_coord = true;
        for h in hosts {
            // (the fleet sets every host's afterwards)
            if self.host_labels.len() <= h.idx {
                self.host_labels.resize(h.idx + 1, String::new());
            }
            self.host_labels[h.idx].clone_from(&h.label);
            let feed = h.feed;
            if !feed.have {
                continue;
            }
            f.have = true;
            f.live_n += feed.live_n;
            f.no_agent_coord &= feed.no_agent_coord;
            let (host, price, cur) = (&h.label, h.price, &h.cur);
            for (list, from) in [(&mut f.live, &feed.live), (&mut f.done, &feed.done)] {
                list.extend(from.iter().map(|r| Row { host: host.clone(), price, cur: cur.clone(), hidx: h.idx, macos: h.macos, ..r.clone() }));
            }
            if feed.groups_for(days, sys::now()) {
                f.groups.extend(feed.groups.iter().map(|g| Group { host: host.clone(), price, cur: cur.clone(), ..g.clone() }));
                f.groups_from = feed.groups_from;
                f.groups_more += feed.groups_more;
                f.oldest = f.oldest.max(feed.oldest);
            }
        }
        f.no_agent_coord &= f.have;
        // most recent first; busiest first
        f.done.sort_by(|x, y| y.end.total_cmp(&x.end));
        f.live.sort_by(|x, y| y.watts.unwrap_or(0.0).total_cmp(&x.watts.unwrap_or(0.0)));
        f.live.truncate(MAX_FLEET_ROWS);
        f.done.truncate(MAX_FLEET_ROWS);
        f.groups.sort_by(|x, y| y.wh.total_cmp(&x.wh).then(y.jobs.total_cmp(&x.jobs)));
        f.groups.truncate(MAX_FLEET_ROWS);
        self.reselect(selected);
    }

    /// `tracked`: None while the host's info is unknown, Some(false) when its
    /// daemon does not track agent-coord jobs (`jobs=0`: `jobs = false` in
    /// its config). `macos`: jobs are process trees (measured energy, no pressure
    /// or per-process GPU).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&self, cx: &Ctx, s: &mut Screen, host: &str, connected: bool, tracked: Option<bool>, price: Option<f64>, cur: &str, macos: bool) {
        // a fleet row carries its host's price
        let cost = |r: &Row| match r.price.or(price) {
            Some(p) => sf!(32, " {}{:.4}", if r.cur.is_empty() { cur } else { &r.cur }, r.e_wh / 1000.0 * p),
            None => SBuf::new(),
        };
        if let Some(d) = self.detail.as_deref() {
            // its place in the list ("3 of 58"); a fleet row's own host,
            // price and system
            let pos = self.index_of(&d.row).map(|i| (i + 1, self.items()));
            let fleet_host = || self.host_labels.get(d.row.hidx).map_or("host", String::as_str);
            let (host, price, cur) = if self.fleet { (fleet_host(), d.row.price, d.row.cur.as_str()) } else { (host, price, cur) };
            draw_detail(d, cx, s, host, pos, price, cur, macos || d.row.macos);
            return;
        }
        let w = s.w;
        super::view_title(s, host, " · jobs", if self.feed.have { self.cached_at } else { 0 });
        let mut y = 1;
        if !connected {
            s.text(0, y + 1, if self.fleet { "no host of the fleet is connected yet" } else { "jobs need a daemon (bedside daemon)" }, Style::DIM, w);
            return;
        }
        match tracked {
            None => {
                s.text(0, y + 1, "loading…", Style::DIM, w);
                return;
            }
            Some(false) => {
                s.text(0, y + 1, if self.fleet { "no host of the fleet tracks agent-coord jobs" } else { crate::features::jobs_off_msg() }, Style::DIM, w);
                return;
            }
            Some(true) => {}
        }
        if !self.feed.have {
            s.text(0, y + 1, "loading…", Style::DIM, w);
            return;
        }
        // a long period: totals by label in place of each finished job
        let days = self.days(cx.o.job_days);
        let long = days > 1;
        let groups_ok = long && (self.fleet || self.feed.groups_for(days, sys::now()));
        let second = if !long {
            self.feed.done.len()
        } else if groups_ok {
            self.feed.groups.len()
        } else {
            0
        };
        // running jobs take two lines, ended ones one: room for about this
        // many jobs below the title, the two rules (and the "none running"
        // line) and above the footer
        let items = self.feed.live.len() + second;
        // "none running" under its rule ("running 0" says it already): only
        // when the ended rule and a finished job still fit below it (6
        // rows), or to say why (no agent-coord)
        let none_line = self.feed.live.is_empty() && (self.feed.no_agent_coord || s.h >= 6);
        let room = {
            let lines = s.h.saturating_sub(4 + usize::from(none_line));
            let live_lines = 2 * self.feed.live.len();
            if live_lines >= lines { lines / 2 } else { self.feed.live.len() + (lines - live_lines) }
        };
        let first = self.scroll.layout(items, room);
        let (skip_live, skip_done) = (first.min(self.feed.live.len()), first.saturating_sub(self.feed.live.len()));
        let mut shown = 0;
        let narrow = w < super::btop::BARE_BELOW;
        // live jobs: two lines each
        let run_title = sf!(32, " running {} ", self.feed.live.len());
        super::section_rule(s, y, &run_title);
        y += 1;
        if none_line {
            s.text(0, y, if self.feed.no_agent_coord { crate::features::jobs_no_agent_coord_msg() } else { "no agent-coord jobs running" }, Style::DIM, w);
            y += 1;
        }
        // the rows the loops below draw: running jobs (two lines each)
        // while they fit, then a rule and one line per finished job or label
        let n_live = self.feed.live.len().saturating_sub(skip_live).min(s.h.saturating_sub(y + 1) / 2);
        let y2 = y + 2 * n_live;
        let n_second = if y2 + 2 < s.h { s.h - y2 - 2 } else { 0 };
        let compact_done = w < 58;
        // the finished jobs' columns in view, as wide as their widest
        let mut cols = if long {
            DoneCols::default()
        } else {
            DoneCols::of(self.feed.done.iter().skip(skip_done).take(n_second).map(|r| done_cells(cx, r, price, cur, compact_done)), compact_done)
        };
        let name_w = self.name_w(cx, w, (skip_live, n_live), (skip_done, n_second), long && groups_ok, cols.total(), price, cur);
        cols.fit(w.saturating_sub(name_w + 1));
        // the selected job (Enter opens it): its name highlighted
        let sel = self.selectable(cx.o.job_days).then(|| self.sel.min(self.items().saturating_sub(1)));
        let sel_st = Style { fg: cx.th.hi_fg, bg: cx.th.meter_bg, bold: true, dim: false };
        let name = |s: &mut Screen, y: usize, r: &Row, i: usize, st: Style| {
            if sel == Some(i) {
                s.repeat(0, y, ' ', name_w, sel_st);
                s.text(0, y, &r.name(cx), sel_st, name_w);
            } else {
                s.text(0, y, &r.name(cx), st, name_w);
            }
        };
        for (i, r) in self.feed.live.iter().enumerate().skip(skip_live) {
            if y + 2 >= s.h {
                break;
            }
            shown += 1;
            name(s, y, r, i, Style::BOLD);
            let wall = dur(r.wall);
            let wall_w = wall.len();
            // Reserve room for `wall` on the right so host/who/lease/agent_tag never collide with it.
            let right_lim = if w > name_w + 2 + wall_w { w - wall_w - 1 } else { w };
            let mut x = name_w + 1;
            if !r.host.is_empty() && x < right_lim {
                let hcap = if narrow { 10 } else { 64 };
                x += s.text(
                    x,
                    y,
                    &super::fmt_cut(hcap + 2, format_args!("{} ", super::cut(&r.host, hcap))),
                    Style::fg(Color::Cyan),
                    right_lim.saturating_sub(x),
                );
            }
            if x < right_lim {
                x += s.text(x, y, &super::fmt_cut(256, format_args!("{} {}", cx.work(Kind::Agent, &r.who), r.lease)), Style::DIM, right_lim.saturating_sub(x));
            }
            if !r.agent_kind.is_empty() && x + 4 < right_lim {
                s.text(x, y, &agent_tag(cx, r), Style::fg(Color::Cyan), right_lim.saturating_sub(x));
            }
            if w > name_w + 2 + wall_w {
                s.text(w - wall_w, y, &wall, Style::DIM, wall_w);
            }
            y += 1;
            // cores: used/reserved + sparkline (compact on narrow mobile screens so mem/GPU/watts fit)
            let cn = r.cores_now.unwrap_or(0.0);
            let pct = (r.res_cores > 0.0).then(|| cn / r.res_cores * 100.0);
            if w < 68 {
                let cpu_s =
                    if r.res_cores.fract().abs() < 0.05 { sf!(24, "CPU {:.1}/{:.0}", cn, r.res_cores) } else { sf!(24, "CPU {:.1}/{:.1}", cn, r.res_cores) };
                let mut x = s.text(0, y, &cpu_s, pct_color(pct), w);
                if w >= 54 && !r.spark.is_empty() && x + 8 < w {
                    x += 1;
                    let sw = (w / 6).min(10).min(r.spark.len()).min(w.saturating_sub(x));
                    let top = r.spark.iter().flatten().fold(r.res_cores.max(1.0) as f32, |m, &q| m.max(q));
                    for i in 0..sw {
                        let Some(val) = r.spark[r.spark.len() - sw + i] else { continue };
                        let lvl = (val / top * 8.0).round().clamp(0.0, 8.0) as usize;
                        let red = r.res_cores > 0.0 && val as f64 > r.res_cores * 1.05;
                        if x + i < w {
                            s.put(x + i, y, BLOCKS[lvl], Style::fg(if red { Color::Red } else { Color::Cyan }));
                        }
                    }
                    x += sw;
                }
                let pw = match r.watts {
                    Some(wt) => sf!(32, "{} {:.1}Wh", watts_str(wt), r.e_wh),
                    None => sf!(32, "{:.1}Wh", r.e_wh),
                };
                let pl = ulen(&pw);
                let mid_lim = if x + 2 + pl <= w { w - pl - 1 } else { w };
                let mem = if r.res_mem > 0.0 {
                    sf!(48, "mem {}/{}", cx.human(r.mem_now.unwrap_or(0.0) * 1048576.0, ""), cx.human(r.res_mem, ""))
                } else {
                    sf!(48, "mem {}", cx.human(r.mem_now.unwrap_or(0.0) * 1048576.0, ""))
                };
                if x + 1 + ulen(&mem) <= mid_lim {
                    x += 1;
                    x += s.text(x, y, &mem, Style::PLAIN, mid_lim.saturating_sub(x));
                } else {
                    let mem_short = sf!(32, "mem {}", cx.human(r.mem_now.unwrap_or(0.0) * 1048576.0, ""));
                    if x + 1 + ulen(&mem_short) <= mid_lim {
                        x += 1;
                        x += s.text(x, y, &mem_short, Style::PLAIN, mid_lim.saturating_sub(x));
                    }
                }
                if r.vram.is_some() || r.vram_peak > 0.0 || r.sm.is_some_and(|v| v > 0.0) {
                    let g = sf!(24, "GPU {:.0}%", r.sm.unwrap_or(0.0));
                    if x + 1 + ulen(&g) <= mid_lim {
                        x += 1;
                        x += s.text(x, y, &g, pct_color(r.sm), mid_lim.saturating_sub(x));
                    }
                }
                if x + 1 + pl <= w {
                    s.text(w - pl, y, &pw, Style::fg(Color::Yellow), pl);
                }
            } else {
                let mut x = s.text(0, y, &sf!(32, "CPU {:>5.2}/{:<4.1}", cn, r.res_cores), pct_color(pct), w) + 1;
                let sw = (w / 4).min(30).min(r.spark.len()).min(w.saturating_sub(x));
                let top = r.spark.iter().flatten().fold(r.res_cores.max(1.0) as f32, |m, &q| m.max(q));
                for i in 0..sw {
                    let Some(val) = r.spark[r.spark.len() - sw + i] else { continue };
                    let lvl = (val / top * 8.0).round().clamp(0.0, 8.0) as usize;
                    let red = r.res_cores > 0.0 && val as f64 > r.res_cores * 1.05;
                    s.put(x + i, y, BLOCKS[lvl], Style::fg(if red { Color::Red } else { Color::Cyan }));
                }
                x += sw + 2;
                let res = if r.res_mem > 0.0 { cx.human(r.res_mem, "") } else { sf!(24, "-") };
                let mem = sf!(64, "mem {} pk {}/{}", cx.human(r.mem_now.unwrap_or(0.0) * 1048576.0, ""), cx.human(r.mem_peak, ""), res);
                x += s.text(x, y, &mem, Style::PLAIN, w.saturating_sub(x)) + 2;
                // GPU busy, and VRAM where the driver has it per process (not
                // on Apple's unified memory)
                if r.vram.is_some() || r.vram_peak > 0.0 || r.sm.is_some_and(|v| v > 0.0) {
                    let g = match r.vram {
                        Some(v) => sf!(48, "GPU {:.0}% {}", r.sm.unwrap_or(0.0), cx.human(v * 1048576.0, "")),
                        None if r.vram_peak > 0.0 => sf!(48, "GPU {:.0}% pk {}", r.sm.unwrap_or(0.0), cx.human(r.vram_peak, "")),
                        None => sf!(48, "GPU {:.0}%", r.sm.unwrap_or(0.0)),
                    };
                    x += s.text(x, y, &g, pct_color(r.sm), w.saturating_sub(x)) + 2;
                }
                let pw = match r.watts {
                    Some(x) => sf!(64, "{} {:.1}Wh{}", watts_str(x), r.e_wh, cost(r)),
                    None => sf!(64, "n/a {:.1}Wh{}", r.e_wh, cost(r)),
                };
                let pl = pw.chars().count();
                if w > x + pl {
                    s.text(w - pl, y, &pw, Style::fg(Color::Yellow), pl);
                } else {
                    s.text(x, y, &pw, Style::fg(Color::Yellow), w.saturating_sub(x));
                }
            }
            y += 1;
        }
        if long {
            self.draw_groups(cx, s, &mut y, skip_done, &mut shown, name_w, groups_ok, price, cur);
        }
        // finished jobs: one line each, below their rule (scrolling shows
        // them when the running jobs leave no room for both)
        let ended_rule = !long && y + 2 < s.h;
        if ended_rule {
            super::section_rule(s, y, &sf!(32, " ended in 24h: {} ", self.feed.done.len()));
            y += 1;
        }
        let n_live = self.feed.live.len();
        for (i, r) in self.feed.done.iter().enumerate().skip(skip_done).take(if ended_rule { usize::MAX } else { 0 }) {
            if y + 1 >= s.h {
                break;
            }
            shown += 1;
            name(s, y, r, n_live + i, Style::PLAIN);
            let line = cols.line(&done_cells(cx, r, price, cur, compact_done));
            let over = r.res_cores > 0.0 && r.cores_p95 > r.res_cores * 1.1;
            s.text(name_w + 1, y, &line, if over { Style::fg(Color::Yellow) } else { Style::DIM }, w.saturating_sub(name_w + 1));
            y += 1;
        }
        let more = more_tag(first, shown, items);
        let more_w = ulen(&more);
        if more_w > 0 && w > more_w + 2 && s.h > 2 && 2 + ulen(&run_title) < w - more_w - 2 {
            s.text(w - more_w - 2, 1, &more, Style::BOLD, more_w);
        }
        if w >= super::btop::BARE_BELOW {
            let foot = if self.fleet {
                "j back · q quits · Enter details · f host view · 1-9 open a host · d period · D days"
            } else if macos {
                "j back · q quits · Enter details · d period · D days · cores used/reserved · energy measured per process · GPU busy, no VRAM"
            } else {
                "j back · q quits · Enter details · d period · D days · cores used/reserved · energy by CPU share and GPU SM"
            };
            s.text(0, s.h - 1, foot, Style::DIM, w);
        } else {
            let parts: &[&str] = if self.has_dock {
                if self.fleet { &["Enter detail", "d period", "D days", "f host"] } else { &["Enter detail", "d period", "D days", "↑↓ scroll"] }
            } else {
                &["j back", "Enter detail", "d period", "D days"]
            };
            s.text(0, s.h - 1, &join_fit(parts, " · ", w), Style::DIM, w);
        }
    }
}

impl View {
    /// The width of the name column: wide enough for the longest name in
    /// view (from the narrow default, a quarter of the window up to 28)
    /// while the rest of each row still fits; past that the finished
    /// jobs' lines drop their least telling parts (`fit`).
    #[allow(clippy::too_many_arguments)]
    fn name_w(
        &self,
        cx: &Ctx,
        w: usize,
        (skip_live, n_live): (usize, usize),
        (skip_done, n_done): (usize, usize),
        groups: bool,
        done_w: usize,
        price: Option<f64>,
        cur: &str,
    ) -> usize {
        let base = (w / 4).min(28);
        let (mut name, mut rest) = (0, 0);
        for r in self.feed.live.iter().skip(skip_live).take(n_live) {
            name = name.max(ulen(&r.name(cx)));
            let host = if r.host.is_empty() { 0 } else { ulen(&r.host) + 1 };
            let tag = ulen(&agent_tag(cx, r));
            rest = rest.max(host + ulen(&cx.work(Kind::Agent, &r.who)) + 1 + r.lease.len() + tag + 2 + dur(r.wall).len());
        }
        if groups {
            for g in self.feed.groups.iter().skip(skip_done).take(n_done) {
                name = name.max(ulen(&group_name(cx, g)));
                rest = rest.max(ulen(&group_line(cx, g, price, cur, w)));
            }
        } else if self.days(cx.o.job_days) <= 1 {
            for r in self.feed.done.iter().skip(skip_done).take(n_done) {
                name = name.max(ulen(&r.name(cx)));
            }
            rest = rest.max(done_w);
        }
        name.min(w.saturating_sub(rest + 1)).max(base)
    }

    /// The totals by label of a long period: a rule with the period's sums,
    /// then one line per label (the most energy first).
    #[allow(clippy::too_many_arguments)]
    fn draw_groups(&self, cx: &Ctx, s: &mut Screen, y: &mut usize, skip: usize, shown: &mut usize, name_w: usize, ok: bool, price: Option<f64>, cur: &str) {
        let w = s.w;
        if *y + 2 >= s.h {
            return;
        }
        let days = self.days(cx.o.job_days);
        let gs = &self.feed.groups;
        let jobs: f64 = gs.iter().map(|g| g.jobs).fold(0.0, |a, b| a + b);
        let wh: f64 = gs.iter().map(|g| g.wh).fold(0.0, |a, b| a + b);
        let title = if !ok {
            format!(" last {days} days ")
        } else if self.feed.oldest > 0 {
            let tm = sys::local_tm(self.feed.oldest);
            let full = format!(" last {days} days: {jobs:.0} jobs · {wh:.1}Wh · kept from {:04}-{:02}-{:02} ", tm.year, tm.mon, tm.mday);
            if ulen(&full) + 4 <= w { full } else { format!(" last {days} days: {jobs:.0} jobs · {wh:.1}Wh ") }
        } else {
            format!(" last {days} days: {jobs:.0} jobs · {wh:.1}Wh ")
        };
        super::section_rule(s, *y, &title);
        *y += 1;
        if !ok {
            let msg = if self.groups_supported { "loading…" } else { "this host does not track jobs" };
            s.text(0, *y, msg, Style::DIM, w);
            *y += 1;
            return;
        }
        if gs.is_empty() {
            s.text(0, *y, "no jobs ended in this period", Style::DIM, w);
            *y += 1;
        }
        let line_w = w.saturating_sub(name_w + 1);
        for g in gs.iter().skip(skip) {
            if *y + 1 >= s.h {
                break;
            }
            *shown += 1;
            s.text(0, *y, &group_name(cx, g), Style::PLAIN, name_w);
            s.text(name_w + 1, *y, &group_line(cx, g, price, cur, line_w), Style::DIM, line_w);
            *y += 1;
        }
        if self.feed.groups_more > 0.0 && *y + 1 < s.h {
            s.text(0, *y, &sf!(64, "and {:.0} more labels", self.feed.groups_more), Style::DIM, w);
            *y += 1;
        }
    }
}

/// Join `parts` with `sep`, keeping only complete non-empty parts that fit in
/// `w` cells (falling back to truncating the first part with `…` if needed).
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
                out.push_str(super::cut(p, w - 1));
                out.push('…');
                break;
            } else {
                out.push_str(super::cut(p, w));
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

/// A running job's coding-agent tag after its lease: " · claude 1a2b3c4d"
/// (the session's first 8 characters, or "session N" at privacy 1 and
/// above); the kind alone without a session, nothing without a kind.
fn agent_tag(cx: &Ctx, r: &Row) -> SBuf<48> {
    if r.agent_kind.is_empty() {
        SBuf::new()
    } else if r.agent_session.is_empty() {
        sf!(48, " · {}", r.agent_kind)
    } else if cx.privacy == 0 {
        sf!(48, " · {} {}", r.agent_kind, super::cut(&r.agent_session, 8))
    } else {
        sf!(48, " · {} {}", r.agent_kind, cx.work(Kind::Session, &r.agent_session))
    }
}

/// A label's name in the totals: a safe-view daemon's one group names no
/// work, and shows as it is.
fn group_name<'a>(cx: &Ctx, g: &'a Group) -> std::borrow::Cow<'a, str> {
    if g.label.is_empty() {
        std::borrow::Cow::Borrowed("-")
    } else if g.label == crate::links::ALL_JOBS {
        std::borrow::Cow::Borrowed(crate::links::ALL_JOBS)
    } else {
        cx.work(Kind::Job, &g.label)
    }
}

/// A label's totals after its name: what matters most first, for narrow
/// windows (count, time, energy, cost, GPU; then cores and memory).
fn group_line(cx: &Ctx, g: &Group, price: Option<f64>, cur: &str, max_w: usize) -> SBuf<256> {
    let cost = match g.price.or(price) {
        Some(p) => sf!(32, " {}{:.4}", if g.cur.is_empty() { cur } else { &g.cur }, g.wh / 1000.0 * p),
        None => SBuf::new(),
    };
    if max_w < 54 {
        let host = if g.host.is_empty() { sf!(16, "") } else { sf!(16, "{}", super::cut(&g.host, 10)) };
        let jobs = sf!(16, "{:.0}j", g.jobs);
        let wall = dur(g.wall);
        let wh = sf!(24, "{:.1}Wh", g.wh);
        let cost_t = cost.trim_start();
        let gpu = if g.gpu_h > 0.0 { sf!(24, "GPU {:.1}h", g.gpu_h) } else { sf!(24, "") };
        let pk = sf!(24, "pk {}", cx.human(g.mem_peak, ""));
        let joined = join_fit(&[&host, &jobs, &wall, &wh, cost_t, &gpu, &pk], " ", max_w);
        return sf!(256, "{joined}");
    }
    let host = if g.host.is_empty() { sf!(24, "") } else { sf!(24, "{} ", super::cut(&g.host, 16)) };
    let gpu = if g.gpu_h > 0.0 || g.vram_peak > 0.0 { sf!(48, "  GPU {:.1}h {}", g.gpu_h, cx.human(g.vram_peak, "")) } else { sf!(48, "") };
    sf!(
        256,
        "{}{:>4} jobs {:>7} {:>7.1}Wh{}{}  core-h {:.1}/{:.1} p95 {:.1}  pk {}",
        host,
        g.jobs,
        &*dur(g.wall),
        g.wh,
        cost,
        gpu,
        g.used_core_h,
        g.res_core_h,
        g.p95,
        cx.human(g.mem_peak, "")
    )
}

/// A finished job's columns after its name: host, end time, wall time,
/// cores used/reserved, p95, memory peak, GPU, energy, cost. Each is
/// written after its lead, and `fit` drops the least telling first (a
/// lower `DONE_KEEP`; 9: kept).
const NDONE: usize = 9;
const DONE_LEAD: [&str; NDONE] = ["", "", " ", " cores ", " p95 ", "  pk ", "  ", "  ", " "];
const DONE_LEAD_NARROW: [&str; NDONE] = ["", "", " ", " c ", " p95 ", " pk ", " ", " ", " "];
const DONE_KEEP: [u8; NDONE] = [9, 9, 6, 7, 3, 5, 4, 8, 2];
/// left-aligned (text); the others are numbers, right-aligned
const DONE_LEFT: [bool; NDONE] = [true, false, false, false, false, false, true, false, false];

/// A finished job's cells (empty: none, as a job without a GPU).
fn done_cells(cx: &Ctx, r: &Row, price: Option<f64>, cur: &str, compact: bool) -> [SBuf<48>; NDONE] {
    let tm = sys::local_tm(r.end as i64);
    let cost = match r.price.or(price) {
        Some(p) => sf!(48, "{}{:.4}", if r.cur.is_empty() { cur } else { &r.cur }, r.e_wh / 1000.0 * p),
        None => SBuf::new(),
    };
    let hcap = if compact { 10 } else { 16 };
    [
        if r.host.is_empty() { SBuf::new() } else { sf!(48, "{} ", super::cut(&r.host, hcap)) },
        sf!(48, "{:02}:{:02}", tm.hour, tm.min),
        sf!(48, "{}", &*dur(r.wall)),
        sf!(48, "{:.1}/{:.1}", r.cores_avg, r.res_cores),
        sf!(48, "{:.1}", r.cores_p95),
        sf!(48, "{}", &*cx.human(r.mem_peak, "")),
        sf!(48, "{}", gpu_tag(cx, r).trim_start()),
        sf!(48, "{:.1}Wh", r.e_wh),
        cost,
    ]
}

/// The finished jobs' columns: each as wide as its widest cell in view
/// (0: off, no cell, or dropped for room).
#[derive(Default)]
struct DoneCols {
    w: [usize; NDONE],
    compact: bool,
}

impl DoneCols {
    fn leads(&self) -> &[&'static str; NDONE] {
        if self.compact { &DONE_LEAD_NARROW } else { &DONE_LEAD }
    }

    fn of(rows: impl Iterator<Item = [SBuf<48>; NDONE]>, compact: bool) -> DoneCols {
        let mut w = [0; NDONE];
        for cells in rows {
            for (w, c) in w.iter_mut().zip(&cells) {
                *w = (*w).max(ulen(c));
            }
        }
        DoneCols { w, compact }
    }

    fn width(&self, k: usize) -> usize {
        if self.w[k] == 0 { 0 } else { self.leads()[k].len() + self.w[k] }
    }

    /// The columns' width together.
    fn total(&self) -> usize {
        (0..NDONE).map(|k| self.width(k)).sum()
    }

    /// Drop the least telling columns until the rest fit in `room`.
    fn fit(&mut self, room: usize) {
        while self.total() > room {
            let Some(k) = (0..NDONE).filter(|&k| self.w[k] > 0 && DONE_KEEP[k] < 9).min_by_key(|&k| DONE_KEEP[k]) else { break };
            self.w[k] = 0;
        }
    }

    /// One job's line: its cells under the columns kept.
    fn line(&self, cells: &[SBuf<48>; NDONE]) -> String {
        let leads = self.leads();
        let mut out = String::with_capacity(self.total());
        for (k, c) in cells.iter().enumerate() {
            let cw = self.w[k];
            if cw == 0 {
                continue;
            }
            if c.is_empty() {
                out.extend(std::iter::repeat_n(' ', leads[k].len() + cw));
                continue;
            }
            out.push_str(leads[k]);
            let pad = cw.saturating_sub(ulen(c));
            if !DONE_LEFT[k] {
                out.extend(std::iter::repeat_n(' ', pad));
            }
            out.push_str(c);
            if DONE_LEFT[k] {
                out.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out
    }
}

/// One graph of the drill-down: its series, title, unit and scale.
struct Graph {
    col: usize,
    title: &'static str,
    /// the values' real scale to the graph's (MiB to bytes for memory)
    mul: f64,
    top: f64,
    grad: super::graph::Grad,
    /// the right-hand label: latest, average or peak
    note: String,
}

/// "13:52:41" of a Unix time.
fn clock(t: f64) -> SBuf<16> {
    let tm = sys::local_tm(t as i64);
    sf!(16, "{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec)
}

/// The largest value of a column slice (0 without data).
fn top_of(v: &[f32]) -> f64 {
    v.iter().filter(|x| !x.is_nan()).fold(0.0f64, |m, &x| m.max(x as f64))
}

/// The drill-down of one job: who and when, graphs of CPU, memory, GPU
/// (when it used one) and power over its lifetime, then its totals.
#[allow(clippy::too_many_arguments)]
fn draw_detail(d: &Detail, cx: &Ctx, s: &mut Screen, host: &str, pos: Option<(usize, usize)>, price: Option<f64>, cur: &str, macos: bool) {
    let w = s.w;
    let r = &d.row;
    let start = r.start;
    // a running job's end is the time of the last answer (no clock here)
    let end = if d.running { r.start + r.wall } else { r.end };
    // title: host · jobs · name, and on the right its place in the list
    // and its state; the name takes the room they leave (at least 12
    // columns of it: then the place goes, then the state)
    let x = super::view_title(s, host, " · jobs · ", 0);
    let name = r.name(cx);
    let state = if d.running { sf!(48, "running {}", &*dur(r.wall)) } else { sf!(48, "ended {} · {}", &*clock(r.end), &*dur(r.wall)) };
    let place = pos.map_or(SBuf::new(), |(i, n)| sf!(48, "{i} of {n} · "));
    let need = ulen(&name).min(12) + 1;
    let room = w.saturating_sub(x);
    let (place, state) = if room >= need + ulen(&place) + ulen(&state) {
        (place, state)
    } else if room >= need + ulen(&state) {
        (SBuf::new(), state)
    } else {
        (SBuf::new(), SBuf::new())
    };
    let right = ulen(&place) + ulen(&state);
    let name_room = room.saturating_sub(right + usize::from(right > 0));
    if ulen(&name) > name_room && name_room >= 2 {
        let cut_name = format!("{}…", super::cut(&name, name_room - 1));
        s.text(x, 0, &cut_name, Style::BOLD, name_room);
    } else {
        s.text(x, 0, &name, Style::BOLD, name_room);
    }
    if right > 0 {
        let rx = w - right;
        s.text(rx, 0, &place, Style::DIM, ulen(&place));
        s.text(rx + ulen(&place), 0, &state, if d.running { Style::fg(Color::Green) } else { Style::DIM }, ulen(&state));
    }
    if s.h < 4 {
        return;
    }
    // who: lease, unit, agent, repository, session, locks (agent details
    // the daemon left out are empty; privacy shows them as labels)
    let mut who_parts: Vec<String> = Vec::new();
    if !r.lease.is_empty() {
        who_parts.push(r.lease.clone());
    }
    if cx.privacy == 0 && !r.unit.is_empty() && r.unit != r.lease {
        who_parts.push(r.unit.clone());
    }
    // "agent NAME" and "repo NAME"; at privacy 1 and above the label
    // names its kind already ("agent 2", not "agent agent 2")
    for (k, field, v) in [(Kind::Agent, "agent ", &r.who), (Kind::Repo, "repo ", &r.repo)] {
        if !v.is_empty() {
            let mut p = String::new();
            if cx.privacy == 0 {
                p.push_str(field);
            }
            p.push_str(&cx.work(k, v));
            who_parts.push(p);
        }
    }
    if !r.agent_kind.is_empty() {
        let mut p = r.agent_kind.clone();
        if !r.agent_session.is_empty() {
            p.push(' ');
            p.push_str(&if cx.privacy == 0 { std::borrow::Cow::Borrowed(super::cut(&r.agent_session, 8)) } else { cx.work(Kind::Session, &r.agent_session) });
        }
        who_parts.push(p);
    }
    if !r.locks.is_empty() {
        if cx.privacy == 0 {
            who_parts.push(format!("locks {}", r.locks));
        } else {
            let n = r.locks.split([',', ' ']).filter(|l| !l.is_empty()).count();
            who_parts.push(format!("{n} lock{}", if n == 1 { "" } else { "s" }));
        }
    }
    let narrow = w < super::btop::BARE_BELOW;
    let who_refs: Vec<&str> = who_parts.iter().map(String::as_str).collect();
    let who = if narrow { join_fit(&who_refs, " · ", w) } else { who_parts.join(" · ") };
    s.text(0, 1, &who, Style::DIM, w);
    let res_mem = if r.res_mem > 0.0 { cx.human(r.res_mem, "") } else { sf!(24, "-") };
    if narrow {
        let hm = |t: f64| {
            let tm = sys::local_tm(t as i64);
            sf!(8, "{:02}:{:02}", tm.hour, tm.min)
        };
        let time_part =
            if d.running { sf!(32, "start {} · {}", &*hm(start), &*dur(r.wall)) } else { sf!(32, "{}–{} ({})", &*hm(start), &*hm(r.end), &*dur(r.wall)) };
        let res_part = sf!(32, "res {:.1}c {}", r.res_cores, res_mem);
        let when = join_fit(&[&time_part, &res_part], " · ", w);
        s.text(0, 2, &when, Style::DIM, w);
    } else {
        let when = if d.running {
            sf!(160, "started {} · wall {} · reserved {:.1} cores {}", &*clock(start), &*dur(r.wall), r.res_cores, res_mem)
        } else {
            sf!(160, "started {} · ended {} · wall {} · reserved {:.1} cores {}", &*clock(start), &*clock(r.end), &*dur(r.wall), r.res_cores, res_mem)
        };
        s.text(0, 2, &when, Style::DIM, w);
    }
    // the totals, most telling first
    let mut sum: Vec<(String, Style)> = Vec::with_capacity(5);
    if narrow {
        let c1 = format!("cores avg {:.2} · p95 {:.2} · max {:.2}", r.cores_avg, r.cores_p95, r.cores_max);
        let c2 = format!("u/s {:.0}/{:.0}s", r.user_s, r.sys_s);
        sum.push((join_fit(&[&c1, &c2], " · ", w), Style::PLAIN));
        let m1 = format!("mem {} pk {}", cx.human(r.mem_avg, ""), cx.human(r.mem_peak, ""));
        let m2 = format!("io {}/{}", cx.human(r.io_r, ""), cx.human(r.io_w, ""));
        sum.push((join_fit(&[&m1, &m2], " · ", w), Style::PLAIN));
        let e1 = match price {
            Some(p) => format!("energy {:.2}Wh {cur}{:.4}", r.e_wh, r.e_wh / 1000.0 * p),
            None => format!("energy {:.2}Wh", r.e_wh),
        };
        let e2 = format!("cpu {:.2} gpu {:.2}", r.e_cpu_wh, r.e_gpu_wh);
        sum.push((join_fit(&[&e1, &e2], " · ", w), Style::fg(Color::Yellow)));
        match r.psi_s {
            [Some(c), Some(m), Some(i)] => {
                let p1 = format!("psi cpu {c:.1}s · mem {m:.1}s · io {i:.1}s");
                let p2 = if d.running && r.now[S_PSI..S_PSI + 3].iter().any(Option::is_some) {
                    let p = |v: Option<f64>| v.map_or(sf!(8, "-"), |v| sf!(8, "{v:.0}%"));
                    format!("now {}/{}/{}", p(r.now[S_PSI]), p(r.now[S_PSI + 1]), p(r.now[S_PSI + 2]))
                } else {
                    String::new()
                };
                let hot = r.wall > 0.0 && (c / r.wall > 0.05 || m / r.wall > 0.01 || i / r.wall > 0.05);
                sum.push((join_fit(&[&p1, &p2], " · ", w), if hot { Style::fg(Color::Yellow) } else { Style::PLAIN }));
            }
            _ => sum.push((if macos { "pressure: not measured on macOS" } else { "pressure: not measured" }.into(), Style::DIM)),
        }
        let gpu_used = r.gpu_s > 0.0 || r.vram_peak > 0.0 || r.sm_avg.is_some_and(|v| v > 0.0);
        if gpu_used {
            let g1 = format!("gpu {}", &*dur(r.gpu_s));
            let g2 = r.sm_avg.map_or(String::new(), |sm| format!("avg {sm:.0}%"));
            let g3 = if r.vram_peak > 0.0 { format!("vram {}", cx.human(r.vram_peak, "")) } else { String::new() };
            sum.push((join_fit(&[&g1, &g2, &g3], " · ", w), Style::PLAIN));
        }
    } else {
        sum.push((
            format!("cores avg {:.2} · p95 {:.2} · max {:.2} · cpu user {:.1}s · sys {:.1}s", r.cores_avg, r.cores_p95, r.cores_max, r.user_s, r.sys_s),
            Style::PLAIN,
        ));
        sum.push((
            format!(
                "mem avg {} · peak {} · io read {} · written {}",
                cx.human(r.mem_avg, ""),
                cx.human(r.mem_peak, ""),
                cx.human(r.io_r, ""),
                cx.human(r.io_w, "")
            ),
            Style::PLAIN,
        ));
        let cost = match price {
            Some(p) => format!(" · cost {cur}{:.4}", r.e_wh / 1000.0 * p),
            None => String::new(),
        };
        sum.push((format!("energy cpu {:.2}Wh · gpu {:.2}Wh · total {:.2}Wh{cost}", r.e_cpu_wh, r.e_gpu_wh, r.e_wh), Style::fg(Color::Yellow)));
        match r.psi_s {
            [Some(c), Some(m), Some(i)] => {
                let mut l = format!("pressure stalls cpu {c:.1}s · mem {m:.1}s · io {i:.1}s");
                if d.running && r.now[S_PSI..S_PSI + 3].iter().any(Option::is_some) {
                    let p = |v: Option<f64>| v.map_or(sf!(8, "-"), |v| sf!(8, "{v:.0}%"));
                    l.push_str(&format!(" · now cpu {} mem {} io {}", p(r.now[S_PSI]), p(r.now[S_PSI + 1]), p(r.now[S_PSI + 2])));
                }
                let hot = r.wall > 0.0 && (c / r.wall > 0.05 || m / r.wall > 0.01 || i / r.wall > 0.05);
                sum.push((l, if hot { Style::fg(Color::Yellow) } else { Style::PLAIN }));
            }
            _ => sum.push((if macos { "pressure stalls: not measured on macOS" } else { "pressure stalls: not measured" }.into(), Style::DIM)),
        }
        let gpu_used = r.gpu_s > 0.0 || r.vram_peak > 0.0 || r.sm_avg.is_some_and(|v| v > 0.0);
        if gpu_used {
            let mut l = format!("gpu busy {}", &*dur(r.gpu_s));
            if let Some(sm) = r.sm_avg {
                l.push_str(&format!(" · avg {sm:.0}%"));
            }
            if r.vram_peak > 0.0 {
                l.push_str(&format!(" · vram peak {}", cx.human(r.vram_peak, "")));
            }
            sum.push((l, Style::PLAIN));
        }
    }
    let gpu_used = r.gpu_s > 0.0 || r.vram_peak > 0.0 || r.sm_avg.is_some_and(|v| v > 0.0);
    // graphs fill what the header, totals and footer leave
    let foot_y = s.h - 1;
    let top_y = 3;
    let n_sum = sum.len().min(foot_y.saturating_sub(top_y));
    let room = foot_y.saturating_sub(top_y + n_sum);
    let sr = d.series.as_ref();
    let col = |c: usize| sr.map_or(&[][..], |sr| sr.span(c, start as i64, end as i64));
    let has = |c: usize| col(c).iter().any(|v| !v.is_nan());
    let mut graphs = vec![
        Graph {
            col: S_CPU,
            title: "cpu cores",
            mul: 1.0,
            top: super::graph::nice_top(top_of(col(S_CPU)).max(r.res_cores).max(0.5)),
            grad: cx.th.cpu,
            note: format!("max {:.2} · reserved {:.1}", top_of(col(S_CPU)), r.res_cores),
        },
        Graph {
            col: S_MEM,
            title: "memory",
            mul: 1048576.0,
            top: super::graph::nice_top((top_of(col(S_MEM)) * 1048576.0).max(r.mem_peak).max(1048576.0)),
            grad: cx.th.used,
            note: format!("peak {}", cx.human(r.mem_peak, "")),
        },
    ];
    if gpu_used || has(S_SM) {
        graphs.push(Graph {
            col: S_SM,
            title: "gpu busy %",
            mul: 1.0,
            top: 100.0,
            grad: cx.th.process,
            note: if has(S_VRAM) { format!("vram max {}", cx.mib(top_of(col(S_VRAM)))) } else { String::new() },
        });
    }
    graphs.push(Graph {
        col: S_W,
        title: "power W",
        mul: 1.0,
        top: super::graph::nice_top(top_of(col(S_W)).max(1.0)),
        grad: cx.th.temp,
        note: format!("max {:.1}W · {:.2}Wh", top_of(col(S_W)), r.e_wh),
    });
    // each graph a title rule and at least one row; the last ones go first
    // when the window is short
    while !graphs.is_empty() && graphs.len() * 2 > room {
        graphs.pop();
    }
    let mut y = top_y;
    if room > 0 && (sr.is_none() || d.no_series) {
        let msg = if d.no_series { "this host keeps no job series (job tracking is off)" } else { "loading the job's series…" };
        s.text(0, y, msg, Style::DIM, w);
    } else if room > 0 && !graphs.iter().any(|g| has(g.col)) {
        s.text(0, y, "no series kept for this job", Style::DIM, w);
    } else if !graphs.is_empty() {
        let gh = room / graphs.len() - 1;
        let extra = room - graphs.len() * (gh + 1);
        for (gi, g) in graphs.iter().enumerate() {
            let h = gh + usize::from(gi < extra);
            super::section_rule(s, y, &format!(" {} ", g.title));
            let top = if g.mul == 1.0 { sf!(24, "{}", g.top) } else { cx.human(g.top, "") };
            let note = if g.note.is_empty() { format!(" top {} ", top) } else { format!(" {} · top {} ", g.note, top) };
            let note_shown = if w > ulen(&note) + ulen(g.title) + 6 {
                Some(note)
            } else {
                let short = if !g.note.is_empty() && w > ulen(&g.note) + ulen(g.title) + 8 { format!(" {} ", g.note) } else { format!(" top {} ", top) };
                if w > ulen(&short) + ulen(g.title) + 6 { Some(short) } else { None }
            };
            if let Some(ns) = note_shown {
                s.text(w - ulen(&ns) - 1, y, &ns, Style::DIM, ulen(&ns));
            }
            // from the job's start, though its first series block may start later
            let pad = sr.map_or(0, |sr| ((sr.start - start as i64) / sr.step).max(0) as usize);
            let data: Vec<f32> =
                std::iter::repeat_n(f32::NAN, pad).chain(col(g.col).iter().map(|&v| if v.is_nan() { v } else { (v as f64 * g.mul) as f32 })).collect();
            let o = super::graph::Opts { top: g.top, grad: g.grad, symbol: cx.o.graph_symbol, ..Default::default() };
            super::graph::draw(s, 0, y + 1, w, h, &super::btop::BSrc::Zoom(&data), o);
            y += h + 1;
        }
    }
    let y = top_y + room;
    for (i, (l, st)) in sum.iter().take(n_sum).enumerate() {
        s.text(0, y + i, l, *st, w);
    }
    if narrow {
        let parts: &[&str] = if d.running { &["Esc back", "↑↓ prev/next", "live"] } else { &["Esc back", "↑↓ prev/next", "q quits"] };
        s.text(0, foot_y, &join_fit(parts, " · ", w), Style::DIM, w);
    } else {
        s.text(
            0,
            foot_y,
            if d.running { "Esc back · ↑↓ previous/next job · q quits · updates live" } else { "Esc back · ↑↓ previous/next job · q quits" },
            Style::DIM,
            w,
        );
    }
}

/// A finished job's GPU use: time with GPU work and the VRAM peak (when
/// measured), or nothing for a job that did not use the GPU.
fn gpu_tag(cx: &Ctx, r: &Row) -> SBuf<48> {
    match (r.gpu_s > 0.0, r.vram_peak > 0.0) {
        (true, true) => sf!(48, "  GPU {} {}", &*dur(r.gpu_s), cx.human(r.vram_peak, "")),
        (true, false) => sf!(48, "  GPU {}", &*dur(r.gpu_s)),
        (false, true) => sf!(48, "  VRAM {}", cx.human(r.vram_peak, "")),
        _ => SBuf::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ff<'a>(idx: usize, label: &str, feed: &'a Feed, price: Option<f64>, cur: &str) -> FleetFeed<'a> {
        FleetFeed { idx, label: label.into(), feed, price, cur: cur.into(), macos: false }
    }
    #[test]
    fn parse_and_draw_jobs() {
        let mut v = View::default();
        let now = sys::now();
        v.on_jobs(
            format!(r#"{{"live":[{{"lease":"L1","label":"build","as":"agent-a","agent_kind":"claude","agent_session":"sess123456","wall":75,"res_cores":4,"res_mem":4294967296,
                 "now":{{"cpu":3.5,"mem":1024,"w":42.5}},"e_wh":1.25,"spark":[1,2,3,null,4]}},
                 {{"lease":"L2","label":"","as":"b","now":{{"w":90}}}}],
               "done":[{{"lease":"D1","label":"old","end":{},"wall":4000,"cores_avg":1,"res_cores":2,"cores_p95":3}},
                       {{"lease":"D2","label":"new","end":{},"wall":90000}}]}}"#,
                now - 200,
                now - 100
            )
            .as_bytes(),
        );
        assert_eq!(v.feed.live.len(), 2);
        assert_eq!(v.feed.live[0].lease, "L2"); // highest watts first
        assert_eq!(v.feed.done[0].label, "new"); // most recent first
        assert_eq!(&*dur(75.0), "1m15s");
        assert_eq!(&*dur(90000.0), "1d01h");
        let mut s = Screen::default();
        s.resize(100, 12);
        v.draw(&Ctx::DEFAULT, &mut s, "box", true, Some(true), Some(0.5), "$", false);
        let row = |y: usize| s.back[y * 100..(y + 1) * 100].iter().map(|c| c.ch).collect::<String>();
        assert!(row(0).starts_with("box · jobs"));
        assert!(row(1).contains(" running 2 "));
        assert!(row(4).contains("claude sess1234"), "{}", row(4));
        assert!(row(5).contains("CPU  3.50/4.0"), "{}", row(5));
        assert!(row(6).contains(" ended in 24h: 2 "));
        assert!(row(11).starts_with("j back"));
        // the smallest jobs view (20x5) with nothing running still shows a
        // finished job, and End reaches the last one
        let mut v = View::default();
        v.on_jobs(
            format!(
                r#"{{"live":[],"done":[{{"lease":"D1","label":"old","end":{},"wall":40}},{{"lease":"D2","label":"new","end":{},"wall":90}}]}}"#,
                now - 200,
                now - 100
            )
            .as_bytes(),
        );
        s.resize(20, 5);
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "box", true, Some(true), None, "$", false);
        let row = |s: &Screen, y: usize| s.back[y * 20..(y + 1) * 20].iter().map(|c| c.ch).collect::<String>();
        assert!(row(&s, 2).contains("ended") && row(&s, 3).starts_with("new"), "{}|{}", row(&s, 2), row(&s, 3));
        assert!(v.scroll.nav(super::super::Nav::End));
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "box", true, Some(true), None, "$", false);
        assert!(row(&s, 3).starts_with("old"), "{}", row(&s, 3));
    }

    /// GPU busy shows without VRAM (Apple GPU), and a finished job's GPU
    /// time and VRAM peak show on its line.
    #[test]
    fn gpu_busy_without_vram_and_finished_gpu_time() {
        let now = sys::now();
        let mut v = View::default();
        v.on_jobs(
            format!(
                r#"{{"live":[{{"lease":"L1","label":"metal","now":{{"cpu":1,"sm":70,"w":5}}}}],
                   "done":[{{"lease":"D1","label":"train","end":{},"wall":600,"gpu_active_s":300,"vram_peak":2147483648}},
                           {{"lease":"D2","label":"cpu-only","end":{},"wall":60,"gpu_active_s":null,"vram_peak":null}}]}}"#,
                now - 100,
                now - 50
            )
            .as_bytes(),
        );
        let mut s = Screen::default();
        s.resize(160, 12);
        v.draw(&Ctx::DEFAULT, &mut s, "mac", true, Some(true), None, "$", true);
        let all: String = (0..s.h).map(|y| s.back[y * 160..(y + 1) * 160].iter().map(|c| c.ch).collect::<String>() + "\n").collect();
        assert!(all.contains("GPU 70%") && !all.contains("GPU 70% 0"), "{all}");
        assert!(all.contains("GPU 5m00s 2.0G"), "{all}");
        let cpu_only = all.lines().find(|l| l.starts_with("cpu-only")).unwrap();
        assert!(!cpu_only.contains("GPU"), "{cpu_only}");
    }

    /// `d` moves to totals by label over 7 days; an answer for another
    /// window is not shown; the fleet tags and prices each host's labels.
    #[test]
    fn long_periods_show_totals_by_label() {
        let now = sys::now();
        let ans = |from: i64| {
            format!(
                r#"{{"live":[],"from":{from},"groups":[{{"label":"train","jobs":3,"wall_s":7200,"used_core_h":1.5,"res_core_h":8,"cores_p95_max":4,"mem_peak":2147483648,"vram_peak":1073741824,"gpu_h":1.25,"wh":500}},
                   {{"label":"build","jobs":12,"wall_s":600,"used_core_h":0.5,"res_core_h":1,"cores_p95_max":2,"mem_peak":1048576,"vram_peak":0,"gpu_h":0,"wh":2}}],"groups_more":1,"agent_coord":true}}"#
            )
        };
        let mut v = View::default();
        v.on_jobs(b"{\"live\":[],\"done\":[],\"agent_coord\":true}");
        assert_eq!(v.days(0), 1);
        assert!(v.on_key(b'd', 0));
        assert_eq!(v.days(0), 7);
        assert!(groups_due(&v.feed, 7, 0, 1));
        let draw = |v: &View| {
            let mut s = Screen::default();
            s.resize(140, 14);
            v.draw(&Ctx::DEFAULT, &mut s, "box", true, Some(true), Some(0.5), "$", false);
            (0..s.h).map(|y| s.back[y * 140..(y + 1) * 140].iter().map(|c| c.ch).collect::<String>() + "\n").collect::<String>()
        };
        v.groups_supported = true;
        // the totals of a 30-day window are not the 7 days shown
        v.on_jobs(ans(now - 30 * DAY).as_bytes());
        assert!(draw(&v).contains("loading…"));
        v.on_jobs(ans(now - 7 * DAY).as_bytes());
        let all = draw(&v);
        assert!(all.contains(" last 7 days: 15 jobs · 502.0Wh "), "{all}");
        assert!(all.contains("train") && all.contains("GPU 1.2h 1.0G") && all.contains("$0.2500"), "{all}");
        assert!(all.contains("and 1 more labels"), "{all}");
        assert!(!groups_due(&v.feed, 7, sys::mono_ns(), sys::mono_ns() + 1), "fresh");
        // a host that does not track jobs says so
        let mut old = View { period: 1, ..View::default() };
        old.on_jobs(b"{\"live\":[],\"done\":[],\"agent_coord\":true}");
        assert!(draw(&old).contains("does not track jobs"));
        // fleet: each host's labels, tagged and priced
        let (mut a, mut b) = (Feed::default(), Feed::default());
        a.merge(ans(now - 7 * DAY).as_bytes(), now);
        b.merge(ans(now - 7 * DAY).as_bytes(), now);
        let mut f = View { period: 1, ..View::default() };
        f.set_fleet(&[ff(0, "mac", &a, Some(0.5), "$"), ff(1, "gpu-box", &b, Some(0.2), "€")], 0);
        let all = draw(&f);
        assert!(all.contains("gpu-box") && all.contains("€0.1000") && all.contains(" 30 jobs "), "{all}");
    }

    /// A remote daemon's safe view (`[api] agent_details` withheld): its
    /// "job N" labels show as they are at privacy 0, and at privacy 1 get
    /// the TUI's own "job N" (never "job job 3"); its one group, "all
    /// jobs", shows as it is either way.
    #[test]
    fn generic_labels_from_a_safe_view_daemon() {
        let now = sys::now();
        let jobs = format!(
            r#"{{"live":[{{"lease":"L7","unit":"","label":"job 3","as":"","repo":"","now":{{"w":5}}}}],
               "done":[{{"lease":"L5","unit":"agent-coord-L5-9.scope","label":"job 1","as":"","repo":"","end":{},"wall":60}}],"agent_coord":true}}"#,
            now - 100
        );
        let groups = format!(
            r#"{{"live":[],"from":{},"groups":[{{"label":"all jobs","jobs":4,"wall_s":600,"used_core_h":1,"res_core_h":2,"cores_p95_max":2,"mem_peak":0,"vram_peak":0,"gpu_h":0,"wh":20}}],"groups_more":0,"agent_coord":true}}"#,
            now - 7 * DAY
        );
        let anon = super::super::anon::Anon::new();
        let draw = |v: &View, privacy: u8| {
            let cx = Ctx { privacy, anon: &anon, ..Ctx::DEFAULT };
            let mut s = Screen::default();
            s.resize(140, 14);
            v.draw(&cx, &mut s, "box", true, Some(true), None, "$", false);
            (0..s.h).map(|y| s.back[y * 140..(y + 1) * 140].iter().map(|c| c.ch).collect::<String>() + "\n").collect::<String>()
        };
        let mut v = View::default();
        v.on_jobs(jobs.as_bytes());
        let open = draw(&v, 0);
        assert!(open.contains("job 3") && open.contains("job 1"), "{open}");
        let hidden = draw(&v, 1);
        assert!(!hidden.contains("job job") && hidden.contains("job 1") && hidden.contains("job 2"), "{hidden}");
        let mut v = View::default();
        v.on_jobs(b"{\"live\":[],\"done\":[],\"agent_coord\":true}");
        assert!(v.on_key(b'd', 0));
        v.groups_supported = true;
        v.on_jobs(groups.as_bytes());
        for privacy in [0, 1] {
            let all = draw(&v, privacy);
            assert!(all.contains("all jobs") && !all.contains("job job"), "{privacy}: {all}");
        }
    }

    #[test]
    fn fleet_tags_hosts_prices_each_and_scrolls() {
        let now = sys::now();
        let (mut mac, mut gpu) = (Feed::default(), Feed::default());
        mac.merge(
            format!(r#"{{"live":[{{"lease":"L1","label":"build","as":"a","now":{{"w":10}},"e_wh":1000}}],"done":[{{"lease":"D1","label":"old","end":{},"wall":60}}]}}"#, now - 60)
                .as_bytes(),
            now,
        );
        gpu.merge(br#"{"live":[{"lease":"L9","label":"train","as":"b","now":{"w":300},"e_wh":2000}],"done":[],"agent_coord":true}"#, now);
        let mut v = View::default();
        v.set_fleet(&[ff(0, "mac", &mac, Some(0.5), "$"), ff(1, "gpu-box", &gpu, Some(0.2), "€")], 0);
        assert_eq!((v.feed.live.len(), v.feed.done.len()), (2, 1));
        assert_eq!(v.feed.live[0].host, "gpu-box", "busiest first across hosts");
        assert!(!v.feed.no_agent_coord);
        let mut s = Screen::default();
        s.resize(120, 12);
        v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), None, "$", false);
        let row = |s: &Screen, y: usize| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>();
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(row(&s, 0).starts_with("fleet · jobs"), "{all}");
        assert!(row(&s, 2).contains("gpu-box b L9"), "{all}");
        assert!(row(&s, 3).contains("€0.40"), "{all}");
        assert!(row(&s, 5).contains("$0.50"), "{all}");
        assert!(row(&s, 7).contains("mac "), "{all}");
        assert!(row(&s, 11).contains("1-9 open a host"), "{all}");
        // sub-views are drawn from 20x5 up ("too small" below)
        for w in [20usize, 33, 60, 99, 200] {
            for h in [5usize, 6, 8, 30] {
                let mut s = Screen::default();
                s.resize(w, h);
                v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), None, "$", false);
                assert_eq!(s.clipped, 0, "{w}x{h}");
            }
        }
        // 3 jobs, room for 2 (one running and one ended): scrolls
        s.resize(120, 7);
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), None, "$", false);
        assert!(row(&s, 1).contains("▼"), "{}", row(&s, 1));
        assert!(v.scroll.nav(super::super::Nav::Down));
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), None, "$", false);
        assert!(row(&s, 2).contains("mac a L1"), "{}", row(&s, 2));
    }

    #[cfg(feature = "jobs")]
    #[test]
    fn untracked_host_says_so_unknown_host_says_loading() {
        let mut s = Screen::default();
        s.resize(100, 6);
        let v = View { feed: Feed { have: true, ..Feed::default() }, ..View::default() };
        let has = |s: &Screen, needle: &str| (0..s.h).any(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().contains(needle));
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "mac", true, Some(false), None, "$", false);
        assert!(has(&s, "job tracking is off on this host"));
        assert!(!has(&s, "no agent-coord jobs running"));
        let mut off = View { feed: Feed { have: true, ..Feed::default() }, ..View::default() };
        // no state.json: agent-coord is not installed (an answer without the key: found)
        off.on_jobs(br#"{"live":[],"done":[],"agent_coord":false}"#);
        s.clear();
        off.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), None, "$", false);
        assert!(has(&s, "agent-coord not found on this host"));
        assert!(!has(&s, "no agent-coord jobs running"));
        off.on_jobs(br#"{"live":[],"done":[]}"#);
        s.clear();
        off.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), None, "$", false);
        assert!(has(&s, "no agent-coord jobs running"));
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "mac", true, None, None, "$", false);
        assert!(has(&s, "loading"));
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), None, "$", false);
        assert!(has(&s, "no agent-coord jobs running"));
    }

    fn frame(v: &View, w: usize, h: usize, macos: bool) -> String {
        let mut s = Screen::default();
        s.resize(w, h);
        v.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), Some(0.55), "$", macos);
        assert_eq!(s.clipped, 0, "{w}x{h}");
        (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().trim_end().to_string() + "\n").collect()
    }

    fn series(text: &str) -> crate::proto::RFrame {
        crate::proto::decode_history(&super::super::fixtures::history(text)).unwrap()
    }

    /// gpu-box's running job (Linux: pressure, no GPU): Enter opens its
    /// drill-down with graphs and totals at 80x24; later answers move it
    /// along (its latest values go into the graphs), and when it ends it
    /// says so and asks for its whole series again. Esc goes back.
    #[test]
    fn drill_down_of_a_running_linux_job_updates_live_and_ends() {
        use super::super::fixtures::{GPU_JOBS, GPU_K_L51563, NOW};
        let mut v = View::default();
        v.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        assert!(v.open(0));
        let d = v.detail.as_ref().unwrap();
        assert!(d.running && d.row.lease == "L51563");
        assert_eq!(d.row.series_key(), "agent-coord-L51563-2166640.scope");
        assert!(v.waiting_series());
        assert!(frame(&v, 80, 24, false).contains("loading the job's series…"));
        // `d` does not change the period under it; Up at the first job
        // stays on it (no wrap)
        assert!(!v.on_key(b'd', 0));
        assert!(!v.nav(super::super::Nav::Up, 0));
        assert!(!v.nav(super::super::Nav::Home, 0));
        v.on_series(&series(GPU_K_L51563));
        assert!(!v.waiting_series());
        let all = frame(&v, 80, 24, false);
        let lines: Vec<&str> = all.lines().collect();
        assert!(lines[0].starts_with("gpu-box · jobs · gate browser") && lines[0].ends_with("running 5m36s"), "{all}");
        assert_eq!(lines[1], "L51563 · agent-coord-L51563-2166640.scope · agent acc-1212-p · repo primed-studi", "{all}");
        assert!(lines[2].contains(" · wall 5m36s · reserved 4.0 cores"), "{all}");
        for rule in ["── cpu cores ", "── memory ", "── power W "] {
            assert!(all.contains(rule), "{rule}\n{all}");
        }
        assert!(!all.contains("gpu busy"), "{all}");
        assert!(all.contains("cores avg 3.79 · p95 4.00 · max 4.02 · cpu user 1074.6s · sys 199.8s"), "{all}");
        assert!(all.contains("energy cpu 2.39Wh · gpu 0.00Wh · total 2.39Wh · cost $0.0013"), "{all}");
        assert!(all.contains("pressure stalls cpu 194.7s · mem 0.2s · io 3.1s · now cpu 52% mem 0% io 1%"), "{all}");
        assert_eq!(lines[23], "Esc back · ↑↓ previous/next job · q quits · updates live");
        // the graph has data: braille in the cpu graph's rows
        let cpu_at = lines.iter().position(|l| l.starts_with("── cpu cores")).unwrap();
        assert!(lines[cpu_at + 1..cpu_at + 3].iter().any(|l| l.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))), "{all}");
        // 10 s later: the job's latest values land in a new bucket
        let later = GPU_JOBS.replacen("\"wall\":336", "\"wall\":346", 1).replacen("\"cpu\":3.99", "\"cpu\":7.5", 1);
        v.on_jobs_at(later.as_bytes(), NOW);
        let d = v.detail.as_ref().unwrap();
        let sr = d.series.as_ref().unwrap();
        let i = ((1797131424 + 346 - sr.start) / sr.step) as usize;
        assert_eq!(sr.cols[S_CPU][i], 7.5);
        assert!(frame(&v, 80, 24, false).lines().next().unwrap().ends_with("running 5m46s"));
        // it ends: the list's ended row, the whole series asked for again
        let row = GPU_JOBS.split("\"live\":[").nth(1).unwrap().split(",\"now\"").next().unwrap().replacen("\"wall\":336", "\"wall\":350", 1);
        v.on_jobs_at(format!(r#"{{"live":[],"done":[{row},"end":1797131774}}],"agent_coord":true}}"#).as_bytes(), NOW);
        let d = v.detail.as_ref().unwrap();
        assert!(!d.running && d.req_ns == 0);
        let all = frame(&v, 80, 24, false);
        assert!(all.lines().next().unwrap().contains(" ended ") && !all.contains("updates live") && !all.contains(" · now cpu"), "{all}");
        assert!(v.close());
        assert!(frame(&v, 80, 24, false).contains(" ended in 24h: "));
        assert!(!v.close());
    }

    /// A finished job on the GPU: its GPU graph and line; arrows select
    /// it in the list first.
    #[test]
    fn drill_down_of_a_finished_gpu_job() {
        use super::super::fixtures::{GPU_JOBS, GPU_K_L51544, NOW};
        let mut v = View::default();
        v.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        frame(&v, 120, 30, false);
        assert!(v.nav(super::super::Nav::Down, 0));
        assert_eq!(v.sel, 1);
        assert!(v.open(0));
        let d = v.detail.as_ref().unwrap();
        assert!(!d.running && d.row.lease == "L51544");
        v.on_series(&series(GPU_K_L51544));
        let all = frame(&v, 120, 30, false);
        assert!(all.lines().next().unwrap().contains("train-eval moss") && all.lines().next().unwrap().ends_with(" · 5m32s"), "{all}");
        assert!(all.contains("── gpu busy % ") && all.contains("vram max 22.6G"), "{all}");
        assert!(all.contains("gpu busy 4m26s · avg 80% · vram peak 22.6G"), "{all}");
        assert!(all.contains("energy cpu 0.72Wh · gpu 21.54Wh · total 22.26Wh · cost $0.0122"), "{all}");
        assert!(all.contains("pressure stalls cpu 2.4s · mem 0.0s · io 3.3s") && !all.contains(" · now cpu"), "{all}");
        // 80x24 still has room for four graphs
        let small = frame(&v, 80, 24, false);
        assert_eq!(small.lines().filter(|l| l.starts_with("── ")).count(), 4, "{small}");
    }

    /// The Mac's job (a process tree): no pressure, said so; the lease is
    /// its key (a pid repeats).
    #[test]
    fn drill_down_of_a_mac_job_without_pressure() {
        use super::super::fixtures::{MAC_JOBS, MAC_K_L1148, NOW};
        let mut v = View::default();
        v.on_jobs_at(MAC_JOBS.as_bytes(), NOW);
        assert!(v.open(0));
        assert_eq!(v.detail.as_ref().unwrap().row.series_key(), "L1148");
        v.on_series(&series(MAC_K_L1148));
        let all = frame(&v, 100, 30, true);
        assert!(all.contains("pressure stalls: not measured on macOS"), "{all}");
        assert!(all.contains("mem avg 83.8M · peak 476M · io read 9.1M · written 465M"), "{all}");
        assert!(all.contains("L1148 · pid-39229 · agent locks · repo agent-coord"), "{all}");
        assert!(!all.contains("gpu busy"), "{all}");
    }

    /// Every size from 20x5 up stays inside; a daemon without job series
    /// and a job without any say so; privacy hides the job's work.
    #[test]
    fn drill_down_sizes_states_and_privacy() {
        use super::super::fixtures::{GPU_JOBS, GPU_K_L51544, NOW};
        let mut v = View::default();
        v.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        v.sel = 1;
        assert!(v.open(0));
        v.on_series(&series(GPU_K_L51544));
        for w in [20, 33, 40, 64, 80, 120, 250] {
            for h in [5, 6, 8, 12, 16, 24, 60] {
                frame(&v, w, h, false);
            }
        }
        // a finished Linux job with CPU pressure (its stalls in yellow)
        let mut t = View::default();
        t.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        t.sel = 2;
        assert!(t.open(0));
        t.on_series(&series(super::super::fixtures::GPU_K_L51520));
        let mut s = Screen::default();
        s.resize(80, 24);
        t.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), None, "$", false);
        let y = (0..24)
            .find(|&y| s.back[y * 80..(y + 1) * 80].iter().map(|c| c.ch).collect::<String>().starts_with("pressure stalls cpu 34.8s · mem 1.7s · io 1.8s"))
            .unwrap();
        assert_eq!(s.back[y * 80].st, Style::fg(Color::Yellow));
        let mut none = View::default();
        none.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        assert!(none.open(0));
        none.detail.as_mut().unwrap().series = Some(Series::from_history(&series("1797131240 2 150 job")));
        assert!(frame(&none, 80, 24, false).contains("no series kept for this job"));
        none.on_series_error();
        assert!(frame(&none, 80, 24, false).contains("keeps no job series"));
        let anon = super::super::anon::Anon::new();
        let cx = Ctx { privacy: 1, anon: &anon, ..Ctx::DEFAULT };
        let mut s = Screen::default();
        s.resize(200, 40);
        v.draw(&cx, &mut s, "host 1", true, Some(true), None, "$", false);
        let all: String = (0..s.h).map(|y| s.back[y * 200..(y + 1) * 200].iter().map(|c| c.ch).collect::<String>() + "\n").collect();
        assert!(!all.contains("train-eval") && !all.contains("lab") && all.contains("job 1") && all.contains("agent 1") && all.contains("repo 1"), "{all}");
        // the fields read naturally: the labels name their kind already
        assert_eq!(all.lines().nth(1).unwrap().trim_end(), "L51544 · agent 1 · repo 1", "{all}");
        let cx2 = Ctx { privacy: 2, anon: &anon, ..Ctx::DEFAULT };
        s.clear();
        v.draw(&cx2, &mut s, "host 1", true, Some(true), None, "$", false);
        let line: String = s.back[200..400].iter().map(|c| c.ch).collect();
        assert_eq!(line.trim_end(), "L51544 · agent 1 · repo 1");
    }

    /// A summary line as the daemon writes it (the fields the list uses).
    fn done_json(lease: &str, start: i64, end: i64) -> String {
        format!(r#"{{"lease":"{lease}","unit":"agent-coord-{lease}-1.scope","label":"{lease}","start":{start},"end":{end},"wall":{},"e_wh":1.5}}"#, end - start)
    }

    fn answer(done: &[String]) -> Vec<u8> {
        format!(r#"{{"live":[{{"lease":"L1","now":{{"w":5}}}}],"done":[{}],"agent_coord":true}}"#, done.join(",")).into_bytes()
    }

    #[test]
    fn feed_merges_incremental_answers_dedupes_and_expires() {
        let now = 1_800_000_000;
        let mut f = Feed::default();
        // nothing held: ask for the whole day
        assert_eq!(f.since(now), now - DAY);
        let day: Vec<String> = (0..200).map(|i| done_json(&format!("D{i}"), now - 86000 + i * 400, now - 85000 + i * 420)).collect();
        assert!(f.merge(&answer(&day), now));
        assert_eq!(f.done.len(), 200);
        assert_eq!(f.live.len(), 1);
        let newest = now - 85000 + 199 * 420;
        assert_eq!(f.done[0].end as i64, newest, "newest first");
        // then only what ended since the newest end held, with an overlap
        assert_eq!(f.since(now), newest - OVERLAP_S);
        // an incremental answer: the overlap repeats the newest, one is new;
        // running jobs are replaced
        let inc = [day[199].clone(), done_json("D200", now - 50, now - 10)];
        assert!(f.merge(br#"{"live":[],"done":[]}"#, now));
        assert!(f.live.is_empty());
        assert!(f.merge(&answer(&inc), now));
        assert_eq!(f.done.len(), 201, "the repeated job is kept once");
        assert_eq!(f.done[0].lease, "D200");
        assert_eq!(f.since(now), now - 10 - OVERLAP_S);
        // a restored cache answering the whole day again
        let mut all = day.clone();
        all.push(inc[1].clone());
        assert!(f.merge(&answer(&all), now));
        assert_eq!(f.done.len(), 201);
        // a job with the same lease id but another run is not a duplicate
        assert!(f.merge(&answer(&[done_json("D200", now - 9, now - 5)]), now));
        assert_eq!(f.done.len(), 202);
        // a day later the old ones expire, at the next answer
        let later = now + 30_000;
        assert!(f.merge(&answer(&[]), later));
        assert!(f.done.iter().all(|r| r.end as i64 >= later - DAY));
        let kept = (0..200).filter(|i| now - 85000 + i * 420 >= later - DAY).count() + 2;
        assert!(kept < 202);
        assert_eq!(f.done.len(), kept);
        // the day's ask never reaches back past 24 h
        assert_eq!(f.since(later + 2 * DAY), later + DAY);
        // a broken answer changes nothing
        let held = f.done.len();
        assert!(!f.merge(b"{\"live\":[", later));
        assert_eq!(f.done.len(), held);
    }

    #[test]
    fn view_keeps_the_merged_list_across_answers_and_restore() {
        let now = sys::now();
        let mut v = View::default();
        v.on_jobs(&answer(&[done_json("A", now - 500, now - 400), done_json("B", now - 300, now - 200)]));
        v.on_jobs(&answer(&[done_json("B", now - 300, now - 200), done_json("C", now - 100, now - 50)]));
        assert_eq!(v.feed.done.iter().map(|r| r.lease.as_str()).collect::<Vec<_>>(), ["C", "B", "A"]);
        let saved = std::mem::take(&mut v.feed);
        v.reset();
        assert_eq!(v.feed.since(now), now - DAY, "a reset list asks for the whole day");
        v.restore(saved, now - 5);
        assert_eq!(v.cached_at, now - 5);
        assert_eq!(v.feed.since(now), now - 50 - OVERLAP_S, "a restored list asks only for what is new");
        v.on_jobs(&answer(&[]));
        assert_eq!((v.cached_at, v.feed.done.len()), (0, 3));
    }

    #[test]
    fn running_counts_every_live_job_not_only_those_kept_and_groups_say_when_partial() {
        // regression: the count was of the 48 rows kept to show
        let live: Vec<String> = (0..60).map(|i| format!(r#"{{"lease":"L{i}","unit":"u{i}","start":1}}"#)).collect();
        let body = format!(r#"{{"live":[{}],"done":[]}}"#, live.join(","));
        let mut f = Feed::default();
        assert!(f.merge(body.as_bytes(), 1000));
        assert_eq!((f.running(), f.live.len()), (60, MAX_ROWS));
        let mut v = View::default();
        v.set_fleet(&[ff(0, "a", &f, None, ""), ff(1, "b", &f, None, "")], 0);
        assert_eq!(v.feed.running(), 120);
        // the daemon caps the labels: what it left out makes the totals partial
        assert_eq!(f.group_totals(), None);
        assert!(f.merge(br#"{"live":[],"from":500,"groups":[{"label":"x","jobs":2,"wh":10}],"groups_more":0}"#, 1000));
        assert_eq!(f.group_totals(), Some(GroupTotals { from: 500, jobs: 2.0, wh: 10.0, partial: false }));
        assert_eq!(f.running(), 0);
        assert!(f.merge(br#"{"live":[],"from":500,"groups":[],"groups_more":7}"#, 1000));
        assert_eq!(f.group_totals(), Some(GroupTotals { from: 500, jobs: 0.0, wh: 0.0, partial: true }));
    }

    /// The selection stays on its job as running ones re-sort by watts and
    /// one ends; a series answer for a job closed meanwhile is dropped.
    #[test]
    fn selection_follows_its_job_and_stale_series_are_dropped() {
        use super::super::fixtures::{GPU_JOBS, GPU_K_L51544, GPU_K_L51563, NOW};
        let live = |l: &str, w: f64| format!(r#"{{"lease":"{l}","unit":"u-{l}","label":"{l}","start":1797131000,"wall":60,"now":{{"w":{w}}}}}"#);
        let mut v = View::default();
        v.on_jobs_at(format!(r#"{{"live":[{},{}],"done":[],"agent_coord":true}}"#, live("A", 50.0), live("B", 10.0)).as_bytes(), NOW);
        v.sel = 1; // B
        v.on_jobs_at(format!(r#"{{"live":[{},{}],"done":[],"agent_coord":true}}"#, live("A", 5.0), live("B", 90.0)).as_bytes(), NOW);
        assert_eq!(v.feed.live[v.sel].lease, "B");
        let ended = r#"{"live":[],"done":[{"lease":"B","unit":"u-B","label":"B","start":1797131000,"wall":70,"end":1797131070}],"agent_coord":true}"#;
        v.on_jobs_at(ended.as_bytes(), NOW);
        assert_eq!(v.sel, 0);
        assert_eq!(v.feed.done[0].lease, "B");
        // job L51563 asked for, closed, L51544 opened and asked for: the
        // first answer (L51563's) is not shown as L51544's
        let mut v = View::default();
        v.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        assert!(v.open(0));
        v.series_asked.push_back((0, v.detail.as_ref().unwrap().row.series_key().to_string()));
        assert!(v.close());
        v.sel = 2;
        assert!(v.open(0));
        v.series_asked.push_back((0, v.detail.as_ref().unwrap().row.series_key().to_string()));
        v.on_series(&series(GPU_K_L51563));
        assert!(v.waiting_series());
        v.on_series(&series(GPU_K_L51544));
        assert!(!v.waiting_series());
        assert!(v.series_asked.is_empty());
    }

    /// The drill-down's arrows show the previous and next job of the list
    /// (running, then ended) in its place, stop at either end (no wrap),
    /// say where it is ("2 of 3"), drop a late series answer for the job
    /// shown before, and Esc leaves the selection on the job shown last.
    #[test]
    fn drill_down_browses_the_list_in_order_and_stops_at_its_ends() {
        use super::super::Nav;
        use super::super::fixtures::{GPU_JOBS, GPU_K_L51544, GPU_K_L51563, NOW};
        let mut v = View::default();
        v.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        frame(&v, 80, 24, false);
        assert!(v.open(0));
        let lease = |v: &View| v.detail.as_ref().unwrap().row.lease.clone();
        let title = |v: &View| frame(v, 80, 24, false).lines().next().unwrap().to_string();
        assert!(title(&v).starts_with("gpu-box · jobs · gate browser") && title(&v).ends_with("1 of 3 · running 5m36s"), "{}", title(&v));
        // the first job: Up and Home stay on it
        assert!(!v.nav(Nav::Up, 0) && !v.nav(Nav::Home, 0));
        assert_eq!(lease(&v), "L51563");
        // its series asked for, then Down before the answer came
        v.series_asked.push_back((0, v.detail.as_ref().unwrap().row.series_key().to_string()));
        assert!(v.nav(Nav::Down, 0));
        assert_eq!((lease(&v), v.sel), ("L51544".to_string(), 1));
        assert!(v.waiting_series(), "the next job's series is asked for anew");
        v.series_asked.push_back((0, v.detail.as_ref().unwrap().row.series_key().to_string()));
        v.on_series(&series(GPU_K_L51563));
        assert!(v.waiting_series(), "the late answer for the job before is dropped");
        v.on_series(&series(GPU_K_L51544));
        assert!(!v.waiting_series());
        let t = title(&v);
        assert!(t.starts_with("gpu-box · jobs · train-eval moss") && t.contains(" 2 of 3 · ended "), "{t}");
        assert!(frame(&v, 80, 24, false).contains("── gpu busy % "));
        // the last: Down and End stay on it
        assert!(v.nav(Nav::Down, 0));
        assert_eq!(lease(&v), "L51520");
        assert!(title(&v).contains(" 3 of 3 · ended "), "{}", title(&v));
        assert!(!v.nav(Nav::Down, 0) && !v.nav(Nav::End, 0));
        assert_eq!(lease(&v), "L51520");
        assert!(v.nav(Nav::Home, 0));
        assert_eq!(lease(&v), "L51563");
        assert!(v.nav(Nav::End, 0));
        assert!(v.nav(Nav::Up, 0));
        // Esc: the list, the selection on the job shown last
        assert!(v.close());
        assert_eq!(v.sel, 1);
        assert!(v.open(0));
        assert_eq!(lease(&v), "L51544");
    }

    /// While browsing, the running jobs re-sort by power and one ends: the
    /// drill-down stays on its job (by host, lease and run), its place in
    /// the list follows it, and the arrows go on from where it now is.
    #[test]
    fn drill_down_browsing_follows_re_sorts_and_a_job_that_ends() {
        use super::super::Nav;
        use super::super::fixtures::NOW;
        let live = |l: &str, w: f64| format!(r#"{{"lease":"{l}","unit":"u-{l}","label":"{l}","start":1797131000,"wall":60,"now":{{"w":{w}}}}}"#);
        let done = |l: &str, end: i64| format!(r#"{{"lease":"{l}","unit":"u-{l}","label":"{l}","start":1797130000,"wall":60,"end":{end}}}"#);
        let ans = |live: &[String], done: &[String]| format!(r#"{{"live":[{}],"done":[{}],"agent_coord":true}}"#, live.join(","), done.join(","));
        let mut v = View::default();
        v.on_jobs_at(ans(&[live("A", 50.0), live("B", 10.0), live("C", 5.0)], &[done("D", 1797131100)]).as_bytes(), NOW);
        let lease = |v: &View| v.detail.as_ref().unwrap().row.lease.clone();
        let title = |v: &View| frame(v, 80, 24, false).lines().next().unwrap().to_string();
        assert!(v.nav(Nav::Down, 0));
        assert!(v.open(0));
        assert_eq!(lease(&v), "B");
        assert!(title(&v).contains(" 2 of 4 · running "), "{}", title(&v));
        // B is now the busiest: first in the list, still shown
        v.on_jobs_at(ans(&[live("A", 50.0), live("B", 90.0), live("C", 5.0)], &[done("D", 1797131100)]).as_bytes(), NOW);
        assert_eq!(lease(&v), "B");
        assert!(title(&v).contains(" 1 of 4 · running "), "{}", title(&v));
        assert!(!v.nav(Nav::Up, 0), "B is first now");
        assert!(v.nav(Nav::Down, 0));
        assert_eq!(lease(&v), "A");
        // A ends: its ended row, after the running ones, newest first
        let a_ended = r#"{"lease":"A","unit":"u-A","label":"A","start":1797131000,"wall":70,"end":1797131070}"#.to_string();
        v.on_jobs_at(ans(&[live("B", 90.0), live("C", 5.0)], &[a_ended, done("D", 1797131100)]).as_bytes(), NOW);
        let d = v.detail.as_ref().unwrap();
        assert!(!d.running && d.req_ns == 0 && d.row.lease == "A");
        // D ended later: D, then A
        assert!(title(&v).contains(" 4 of 4 · ended "), "{}", title(&v));
        assert!(!v.nav(Nav::Down, 0));
        assert!(v.nav(Nav::Up, 0));
        assert_eq!(lease(&v), "D");
        assert!(v.nav(Nav::Up, 0));
        assert_eq!(lease(&v), "C");
        assert!(v.close());
        assert_eq!(v.sel, 1);
    }

    /// The fleet's jobs: arrows select, Enter opens the job of the host it
    /// runs on (its title names that host, its series is asked of it),
    /// and the arrows browse across hosts; the same lease on two hosts is
    /// two jobs; a series from the host shown before is dropped; labels
    /// match the list's at privacy 1 and 2.
    #[test]
    fn fleet_drill_down_browses_across_hosts() {
        use super::super::Nav;
        let now = sys::now();
        let (mut mac, mut gpu) = (Feed::default(), Feed::default());
        let mac_ans = |w: f64| {
            format!(
                r#"{{"live":[{{"lease":"L1","label":"build","as":"a","start":{},"wall":60,"now":{{"w":{w}}},"e_wh":1}}],"done":[{{"lease":"D1","label":"old","start":{},"end":{},"wall":60}}]}}"#,
                now - 60,
                now - 200,
                now - 140
            )
        };
        mac.merge(mac_ans(10.0).as_bytes(), now);
        gpu.merge(
            format!(
                r#"{{"live":[{{"lease":"L9","label":"train","as":"b","start":{},"wall":60,"now":{{"w":300}},"e_wh":2}}],"done":[{{"lease":"D1","label":"old","start":{},"end":{},"wall":60}}],"agent_coord":true}}"#,
                now - 60,
                now - 200,
                now - 100
            )
            .as_bytes(),
            now,
        );
        let mut v = View::default();
        fn hosts<'a>(mac: &'a Feed, gpu: &'a Feed, privacy: u8) -> Vec<FleetFeed<'a>> {
            let (m, g) = if privacy > 0 { ("host 1", "host 2") } else { ("mac", "gpu-box") };
            let mut a = ff(0, m, mac, Some(0.5), "$");
            a.macos = true;
            vec![a, ff(1, g, gpu, Some(0.2), "€")]
        }
        v.set_fleet(&hosts(&mac, &gpu, 0), 0);
        let draw = |v: &View, cx: &Ctx, w: usize, h: usize| {
            let mut s = Screen::default();
            s.resize(w, h);
            v.draw(cx, &mut s, "fleet", true, Some(true), None, "$", false);
            assert_eq!(s.clipped, 0, "{w}x{h}");
            (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().trim_end().to_string() + "\n").collect::<String>()
        };
        assert!(draw(&v, &Ctx::DEFAULT, 100, 24).contains("Enter details"));
        assert!(v.open(0));
        assert_eq!(v.detail_host(), Some(1));
        let all = draw(&v, &Ctx::DEFAULT, 80, 24);
        let t = all.lines().next().unwrap();
        assert!(t.starts_with("gpu-box · jobs · train") && t.ends_with("1 of 4 · running 1m00s"), "{all}");
        assert!(all.contains("cost €0.0004"), "the host's own price: {all}");
        v.series_asked.push_back((1, "L9".into()));
        // across hosts: the Mac's running job, then the two ended "D1"s
        assert!(v.nav(Nav::Down, 0));
        assert_eq!(v.detail_host(), Some(0));
        let all = draw(&v, &Ctx::DEFAULT, 80, 24);
        assert!(all.starts_with("mac · jobs · build") && all.contains("not measured on macOS") && all.contains("cost $0.0005"), "{all}");
        v.on_series_from(1, &series("1797131240 2 150 job"));
        assert!(v.waiting_series(), "gpu-box's late answer is not the Mac's job");
        v.on_series_from(0, &series("1797131240 2 150 job"));
        assert!(!v.waiting_series());
        assert!(v.nav(Nav::Down, 0));
        assert_eq!((v.detail_host(), v.detail.as_ref().unwrap().row.lease.as_str()), (Some(1), "D1"));
        assert!(v.nav(Nav::Down, 0));
        assert_eq!((v.detail_host(), v.detail.as_ref().unwrap().row.lease.as_str()), (Some(0), "D1"));
        assert!(!v.nav(Nav::Down, 0));
        // the Mac's job gets busier: the fleet's list re-sorts under the
        // drill-down, which stays on its job
        assert!(v.nav(Nav::Home, 0) && v.nav(Nav::Down, 0));
        mac.merge(mac_ans(900.0).as_bytes(), now);
        v.set_fleet(&hosts(&mac, &gpu, 0), 0);
        assert_eq!(v.detail_host(), Some(0));
        assert!(draw(&v, &Ctx::DEFAULT, 80, 24).lines().next().unwrap().ends_with("1 of 4 · running 1m00s"));
        assert!(v.close());
        assert_eq!(v.sel, 0);
        // privacy: the host and the job as the list names them
        let anon = super::super::anon::Anon::new();
        for privacy in [1, 2] {
            let cx = Ctx { privacy, anon: &anon, ..Ctx::DEFAULT };
            v.set_fleet(&hosts(&mac, &gpu, privacy), 0);
            let list = draw(&v, &cx, 120, 24);
            let row = list.lines().find(|l| l.contains("host 1 agent 1 L1")).unwrap_or_else(|| panic!("{list}"));
            let name = row.split("  ").next().unwrap().trim().to_string();
            assert!(name.starts_with("job ") && !list.contains("build"), "{list}");
            assert!(v.open(0));
            let all = draw(&v, &cx, 120, 24);
            assert!(all.starts_with(&format!("host 1 · jobs · {name} ")) && !all.contains("build") && !all.contains("mac ·"), "{all}");
            assert!(v.close());
        }
    }

    /// The name column takes the room the rest of the row leaves, up to
    /// the longest name shown; narrower, it is cut, and a finished job's
    /// line drops its cost, then p95, before its energy. The drill-down's
    /// title too.
    #[test]
    fn long_labels_take_the_spare_width() {
        let now = sys::now();
        let long = "nightly integration suite against the staging cluster";
        let mut v = View::default();
        v.on_jobs(
            format!(
                r#"{{"live":[{{"lease":"L1","label":"{long}","as":"agent-a","wall":75,"res_cores":4,"now":{{"cpu":3.5,"w":42.5}}}}],
                   "done":[{{"lease":"D1","label":"{long} 2","end":{},"wall":4000,"cores_avg":1,"res_cores":2,"cores_p95":3,"e_wh":1.5}},
                           {{"lease":"D2","label":"short","end":{},"wall":90}}]}}"#,
                now - 200,
                now - 100
            )
            .as_bytes(),
        );
        let wide = frame(&v, 200, 50, false);
        assert!(wide.lines().any(|l| l.starts_with(&format!("{long} 2 ")) && l.contains("p95 3.0") && l.ends_with("$0.0008")), "{wide}");
        assert!(wide.lines().any(|l| l.starts_with(&format!("{long} ")) && l.contains("agent-a L1")), "{wide}");
        // the columns after the name line up
        let at = |l: &str| l.find("agent-a").or_else(|| l.find(':').map(|i| i - 2)).unwrap();
        let rows: Vec<&str> = wide.lines().filter(|l| l.starts_with("nightly") || l.starts_with("short")).collect();
        assert_eq!(rows.len(), 3, "{wide}");
        assert!(rows.iter().all(|l| at(l) == at(rows[0])), "{wide}");
        // and so do the finished jobs' numbers (right-aligned)
        let ended: Vec<&str> = rows.iter().copied().filter(|l| l.contains("Wh")).collect();
        assert_eq!(ended.len(), 2);
        for col in ["Wh", " p95 "] {
            assert!(ended.iter().all(|l| l.find(col) == ended[0].find(col)), "{col}\n{wide}");
        }
        // 80 wide: the name is cut to what the rest leaves
        let narrow = frame(&v, 80, 24, false);
        assert!(!narrow.contains(long), "{narrow}");
        let line = narrow.lines().find(|l| l.starts_with("nightly") && l.contains("Wh")).unwrap();
        assert!(line.starts_with("nightly integration ") && line.ends_with("1.5Wh $0.0008"), "{narrow}");
        // 60: the name at its narrowest (a quarter), the cost and p95 go
        let narrower = frame(&v, 60, 24, false);
        let line = narrower.lines().find(|l| l.starts_with("nightly") && l.contains("Wh")).unwrap();
        assert!(line.starts_with("nightly integra ") && !line.contains('$') && !line.contains("p95") && line.ends_with("1.5Wh"), "{narrower}");
        for w in [20, 33, 60, 120] {
            frame(&v, w, 12, false);
        }
        // the drill-down's title
        assert!(v.open(0));
        let t = frame(&v, 200, 50, false).lines().next().unwrap().to_string();
        assert!(t.starts_with(&format!("gpu-box · jobs · {long} ")) && t.ends_with("1 of 3 · running 1m15s"), "{t}");
        let t = frame(&v, 80, 24, false).lines().next().unwrap().to_string();
        assert!(!t.contains(long) && t.starts_with("gpu-box · jobs · nightly") && t.ends_with("running 1m15s"), "{t}");
        for w in [20, 33, 40, 64] {
            frame(&v, w, 8, false);
        }
    }

    /// Review fixes: a fleet drill-down whose job left the list names its
    /// host as the privacy level now does; a reconnect asks an ended job's
    /// series again even with an older one shown; the totals by label keep
    /// their scroll as answers come; the columns measure every row drawn.
    #[test]
    fn drill_down_and_columns_review_fixes() {
        use super::super::Nav;
        use super::super::fixtures::{GPU_JOBS, MAC_JOBS, NOW};
        let (mut mac, mut gpu) = (Feed::default(), Feed::default());
        mac.merge(MAC_JOBS.as_bytes(), NOW);
        gpu.merge(GPU_JOBS.as_bytes(), NOW);
        let mut v = View::default();
        v.set_fleet(&[ff(0, "mac", &mac, None, "$"), ff(1, "gpu-box", &gpu, None, "$")], 0);
        // the Mac's job is the newest ended one: after gpu-box's running job
        assert!(v.nav(Nav::Down, 0) && v.open(0));
        assert_eq!(v.detail_host(), Some(0));
        // the Mac's answers stop: its job leaves the list; privacy 1 now
        v.set_fleet(&[ff(1, "host 2", &gpu, None, "$")], 0);
        v.host_labels = vec!["host 1".into(), "host 2".into()];
        let anon = super::super::anon::Anon::new();
        let cx = Ctx { privacy: 1, anon: &anon, ..Ctx::DEFAULT };
        let mut s = Screen::default();
        s.resize(100, 24);
        v.draw(&cx, &mut s, "fleet", true, Some(true), None, "$", false);
        let t: String = s.back[..100].iter().map(|c| c.ch).collect();
        assert!(t.starts_with("host 1 · jobs · job ") && !t.contains("mac"), "{t}");
        // an ended job with a series shown, asked again (its final ask):
        // the host reconnects before the answer, so it is asked anew
        let d = v.detail.as_mut().unwrap();
        d.series = Some(Series::from_history(&series("1797131240 2 150 job")));
        d.running = false;
        d.req_ns = 5;
        v.host_reconnected(0);
        assert_eq!(v.detail.as_ref().unwrap().req_ns, 0);
        // one that said `NoJobs` is asked again on a new connection
        v.on_series_error_from(0);
        assert!(v.detail.as_ref().unwrap().no_series);
        v.host_reconnected(0);
        assert!(!v.detail.as_ref().unwrap().no_series);
        // the running job shown left the list (it never came back as
        // ended): Home opens the first row still in it, not "already there"
        let mut one = View::default();
        one.on_jobs_at(GPU_JOBS.as_bytes(), NOW);
        assert!(one.open(0));
        one.on_jobs_at(br#"{"live":[],"done":[],"agent_coord":true}"#, NOW);
        assert_eq!(one.detail.as_ref().unwrap().row.lease, "L51563");
        assert!(one.nav(Nav::Home, 0));
        assert_eq!(one.detail.as_ref().unwrap().row.lease, "L51544");
        assert!(!one.nav(Nav::Home, 0), "now on it");
        // totals by label scrolled down stay so when answers come
        let now = sys::now();
        let groups: Vec<String> = (0..40).map(|i| format!(r#"{{"label":"g{i}","jobs":1,"wh":{}}}"#, 100 - i)).collect();
        let ans = format!(
            r#"{{"live":[{}],"done":[],"from":{},"groups":[{}],"agent_coord":true}}"#,
            (0..3).map(|i| format!(r#"{{"lease":"L{i}","now":{{"w":{i}}}}}"#)).collect::<Vec<_>>().join(","),
            now - 7 * DAY,
            groups.join(",")
        );
        let mut t = View::default();
        assert!(t.on_key(b'd', 0));
        t.groups_supported = true;
        t.on_jobs(ans.as_bytes());
        frame(&t, 100, 20, false);
        for _ in 0..10 {
            t.nav(Nav::Down, 0);
        }
        let first = t.scroll.first;
        assert!(first > 3);
        t.on_jobs(ans.as_bytes());
        frame(&t, 100, 20, false);
        assert_eq!(t.scroll.first, first, "an answer does not scroll back to a job");
        // ten running jobs scrolled past, then the finished ones: a GPU job
        // far down the screen still gets its column
        let live: Vec<String> = (0..10).map(|i| format!(r#"{{"lease":"L{i}","now":{{"w":{i}}}}}"#)).collect();
        let done: Vec<String> = (0..30)
            .map(|i| format!(r#"{{"lease":"D{i}","label":"d{i}","end":{},"wall":60{}}}"#, now - 100 - i, if i == 28 { r#","gpu_active_s":60"# } else { "" }))
            .collect();
        let mut g = View::default();
        g.on_jobs(format!(r#"{{"live":[{}],"done":[{}]}}"#, live.join(","), done.join(",")).as_bytes());
        frame(&g, 120, 24, false);
        assert!(g.nav(Nav::End, 0));
        let all = frame(&g, 120, 24, false);
        let row = all.lines().find(|l| l.starts_with("d28 ")).unwrap_or_else(|| panic!("{all}"));
        assert!(row.contains("GPU 1m00s"), "{all}");
    }

    /// A running job's row makes room for its coding-agent tag as it is
    /// drawn: the kind alone takes no session's width, so the label gets it.
    #[test]
    fn running_label_gets_the_room_an_absent_session_leaves() {
        let label = "a forty column label for a running job!!";
        assert_eq!(label.len(), 40);
        let ans = |session: &str| {
            format!(
                r#"{{"live":[{{"lease":"L1","label":"{label}","as":"agent-a","agent_kind":"claude","agent_session":"{session}","wall":75,"now":{{"w":1}}}}],"done":[]}}"#
            )
        };
        // name 40 + gap + "agent-a L1 · claude" (19) + 2 + "1m15s"
        let w = 40 + 1 + 19 + 2 + 5;
        let mut v = View::default();
        v.on_jobs(ans("").as_bytes());
        let all = frame(&v, w, 12, false);
        let row = all.lines().find(|l| l.contains(" L1")).unwrap();
        assert!(row.starts_with(label) && row.contains("agent-a L1 · claude") && row.ends_with("1m15s"), "{all}");
        // with a session ("claude 1a2b3c4d") the label gives way to it
        let mut v = View::default();
        v.on_jobs(ans("1a2b3c4d-0000").as_bytes());
        let all = frame(&v, w, 12, false);
        let row = all.lines().find(|l| l.contains(" L1")).unwrap();
        assert!(!row.contains(label) && row.contains("claude 1a2b3c4d") && row.ends_with("1m15s"), "{all}");
    }

    #[test]
    fn mobile_44x42_jobs_list_groups_and_detail_audit() {
        use super::super::fixtures;
        // 1. Live + finished jobs list (single-host and fleet) at 44x39 (above 3-row dock), 40x33, 50x27, desktop.
        let mut v = View::default();
        v.on_jobs_at(fixtures::GPU_JOBS.as_bytes(), fixtures::NOW);
        let mut f = View::default();
        let mut mac_feed = Feed::default();
        mac_feed.merge(fixtures::MAC_JOBS.as_bytes(), fixtures::NOW);
        f.set_fleet(&[ff(0, "lin-big-omarchy", &v.feed, Some(0.5), "$"), ff(1, "MacBookPro", &mac_feed, Some(0.5), "$")], 0);

        for (kind, view, host) in [("single", &v, "gpu-box"), ("fleet", &f, "fleet")] {
            for (w, h) in [(44, 39), (40, 33), (50, 27), (140, 24)] {
                let mut s = Screen::default();
                s.resize(w, h);
                s.clipped = 0;
                view.draw(&Ctx::DEFAULT, &mut s, host, true, Some(true), Some(0.5), "$", false);
                assert_eq!(s.clipped, 0, "jobs {kind} {w}x{h}");
                let all: String = (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>() + "\n").collect();
                if w == 44 && h == 39 {
                    // Running job line 2 keeps CPU, mem, and watts/Wh visible on 44 cols without clipping.
                    assert!(all.contains("CPU 4.0/4"), "running job CPU at 44x39:\n{all}");
                    assert!(all.contains("mem 5.0G/8.0G"), "running job mem at 44x39:\n{all}");
                    assert!(all.contains("29W 2.4Wh"), "running job watts/Wh at 44x39:\n{all}");
                    // Finished jobs use compact leads so duration, cores, and Wh fit.
                    assert!(all.contains("22.3Wh"), "finished job energy at 44x39:\n{all}");
                    let foot = all.lines().last().unwrap();
                    assert!(!foot.trim_end().ends_with('·'), "dangling separator in footer: {foot:?}");
                }
            }
        }

        // 2. 7-day groups view (loading has no `-0 jobs`, loaded formats compactly without mid-number cut).
        let mut vg = View::default();
        vg.on_jobs_at(fixtures::GPU_JOBS.as_bytes(), fixtures::NOW);
        vg.groups_supported = true;
        assert!(vg.on_key(b'd', 0));
        let mut s = Screen::default();
        s.resize(44, 39);
        s.clipped = 0;
        vg.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), Some(0.5), "$", false);
        assert_eq!(s.clipped, 0, "groups loading 44x39");
        let loading_all: String = (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>() + "\n").collect();
        assert!(!loading_all.contains("-0"), "no negative zero in loading rule:\n{loading_all}");

        let now = sys::now();
        let gjson = format!(
            r#"{{"live":[],"from":{},"groups":[{{"label":"train-eval","jobs":12,"wall_s":7200,"used_core_h":4.5,"res_core_h":8,"cores_p95_max":4,"mem_peak":2147483648,"vram_peak":1073741824,"gpu_h":1.25,"wh":500.0}}],"groups_more":0,"agent_coord":true}}"#,
            now - 7 * DAY
        );
        vg.on_jobs(gjson.as_bytes());
        for (w, h) in [(44, 39), (40, 33), (50, 27)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            vg.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), Some(0.5), "$", false);
            assert_eq!(s.clipped, 0, "groups loaded {w}x{h}");
            let all: String = (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>() + "\n").collect();
            assert!(all.contains("12j ") && all.contains("500.0Wh") && all.contains("$0.2500"), "compact group totals at {w}x{h}:\n{all}");
        }

        // 3. Job detail view (running job + finished GPU job) at 44x39, 40x33, 50x27.
        assert!(v.open(0));
        v.on_series(&series(fixtures::GPU_K_L51563));
        for (w, h) in [(44, 39), (40, 33), (50, 27)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            v.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), Some(0.5), "$", false);
            assert_eq!(s.clipped, 0, "job detail live {w}x{h}");
            let all: String = (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>() + "\n").collect();
            if w == 44 && h == 39 {
                assert!(all.contains("res 4.0c 8.0G"), "compact reserved line at 44x39:\n{all}");
                assert!(all.contains("cores avg 3.79 · p95 4.00 · max 4.02"), "clean cores summary:\n{all}");
                assert!(all.contains("energy 2.39Wh $0.0012"), "clean energy+cost summary:\n{all}");
                // CPU cores graph keeps its peak/reserved note on 44 cols.
                let cpu_rule = all.lines().find(|l| l.contains("cpu cores")).unwrap();
                assert!(cpu_rule.contains("max 4.02") || cpu_rule.contains("top "), "graph note preserved at 44x39: {cpu_rule:?}");
            }
        }
        // Step to the finished GPU job (most recent done job, right after the running job) and verify GPU graph + summary at 44x39.
        assert!(v.nav(super::super::Nav::Down, 0));
        v.on_series(&series(fixtures::GPU_K_L51544));
        s.resize(44, 39);
        s.clear();
        s.clipped = 0;
        v.draw(&Ctx::DEFAULT, &mut s, "gpu-box", true, Some(true), Some(0.5), "$", false);
        assert_eq!(s.clipped, 0, "job detail gpu 44x39");
        let all: String = (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>() + "\n").collect();
        assert!(all.contains("gpu busy %") && all.contains("energy 22.26Wh"), "gpu job detail at 44x39:\n{all}");
    }
}

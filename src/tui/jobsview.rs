//! TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
//! power, energy) plus jobs that ended in the last 24 h. Data comes from the
//! daemon's 'j' request every 2 s: the first asks for the whole day, later
//! ones only for what ended since the newest end held (`Feed`), merged into
//! the list. In the fleet view (`f`, then `j`) it
//! lists every host's jobs at once, each tagged with its host and priced at
//! its host's price per kWh.
use super::btop::Ctx;
use super::term::{Color, Screen, Style};
use super::{BLOCKS, ListScroll, SBuf, more_tag, pct_color, sf, ulen, watts_str};
use crate::json::{self, Value};
use crate::proto::{Conn, req};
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

#[derive(Default, Clone)]
struct Row {
    /// the host it runs on, its price per kWh and currency (fleet view)
    host: String,
    price: Option<f64>,
    cur: String,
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
}

impl Row {
    fn from_json(o: &Value) -> Row {
        let n = |k: &str| o.num_of(k).unwrap_or(0.0);
        let mut r = Row {
            lease: o.str_of("lease").into(),
            unit: o.str_of("unit").into(),
            start: n("start"),
            label: o.str_of("label").into(),
            who: o.str_of("as").into(),
            agent_kind: o.str_of("agent_kind").into(),
            agent_session: o.str_of("agent_session").into(),
            wall: n("wall"),
            res_cores: n("res_cores"),
            res_mem: n("res_mem"),
            cores_avg: n("cores_avg"),
            cores_p95: n("cores_p95"),
            mem_peak: n("mem_peak"),
            vram_peak: n("vram_peak"),
            gpu_s: n("gpu_active_s"),
            e_wh: n("e_wh"),
            end: n("end"),
            spark: vec![None; 60],
            ..Row::default()
        };
        if let Some(now) = o.get("now").filter(|v| matches!(v, Value::Obj(_))) {
            r.cores_now = now.num_of("cpu");
            r.mem_now = now.num_of("mem");
            r.vram = now.num_of("vram");
            r.sm = now.num_of("sm");
            r.watts = now.num_of("w");
        }
        if let Some(sp) = o.get("spark").and_then(Value::as_arr) {
            for (slot, e) in r.spark.iter_mut().zip(sp) {
                *slot = e.as_f64().map(|f| f as f32);
            }
        }
        r
    }

    fn name(&self) -> &str {
        if self.label.is_empty() { &self.lease } else { &self.label }
    }

    fn same_job(&self, o: &Row) -> bool {
        self.lease == o.lease && self.unit == o.unit && self.start == o.start && self.end == o.end
    }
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
    fn from_json(o: &Value) -> Group {
        let n = |k: &str| o.num_of(k).unwrap_or(0.0);
        Group {
            label: o.str_of("label").to_string(),
            jobs: n("jobs"),
            wall: n("wall_s"),
            used_core_h: n("used_core_h"),
            res_core_h: n("res_core_h"),
            p95: n("cores_p95_max"),
            mem_peak: n("mem_peak"),
            vram_peak: n("vram_peak"),
            gpu_h: n("gpu_h"),
            wh: n("wh"),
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
        let Some(val) = parse_obj(payload) else {
            return false;
        };
        self.no_agent_coord = matches!(val.get("agent_coord"), Some(Value::Bool(false)));
        // a `JOBS_GROUPS` answer: the running jobs and the totals by label
        if let Some(g) = val.get("groups").and_then(Value::as_arr) {
            self.groups = g.iter().filter(|o| matches!(o, Value::Obj(_))).map(Group::from_json).collect();
            self.groups_from = val.num_of("from").unwrap_or(1.0) as i64;
            self.groups_more = val.num_of("groups_more").unwrap_or(0.0);
            self.oldest = val.num_of("oldest").unwrap_or(0.0) as i64;
        }
        self.live_n = val.get("live").and_then(Value::as_arr).map_or(0, |a| a.iter().filter(|o| matches!(o, Value::Obj(_))).count());
        self.live = rows(val.get("live"), MAX_ROWS);
        self.live.sort_by(|x, y| y.watts.unwrap_or(0.0).total_cmp(&x.watts.unwrap_or(0.0)));
        self.done.extend(rows(val.get("done"), usize::MAX));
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
    /// a daemon shown keeps totals by label (`job_groups=1`); set before
    /// drawing
    pub groups_supported: bool,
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
pub fn encode_request(b: &mut Vec<u8>, since: i64) {
    b.extend_from_slice(&9u32.to_le_bytes());
    b.push(req::JOBS);
    b.extend_from_slice(&since.to_le_bytes());
}

fn rows(v: Option<&Value>, max: usize) -> Vec<Row> {
    v.and_then(Value::as_arr).unwrap_or(&[]).iter().filter(|o| matches!(o, Value::Obj(_))).take(max).map(Row::from_json).collect()
}

fn dur(s: f64) -> SBuf<24> {
    sf!(24, "{}", sys::Dur { s: s.max(0.0) as u64, secs: true, days_from: 86400 })
}

/// The request for the totals by label of the last `days` days.
pub fn encode_groups_request(b: &mut Vec<u8>, days: u16, now: i64) {
    crate::proto::encode_jobs_flags(b, now - days as i64 * DAY, crate::proto::JOBS_GROUPS);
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
        if k != b'd' {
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
    /// of a long period when due (`groups`: the daemon has them,
    /// `job_groups=1` in its info).
    pub fn maybe_request(&mut self, cn: &mut Conn, groups: bool, job_days: u16) {
        let now = sys::mono_ns();
        let days = self.days(job_days);
        if groups && groups_due(&self.feed, days, self.groups_req_ns, now) {
            self.groups_req_ns = now;
            let mut b = Vec::with_capacity(16);
            encode_groups_request(&mut b, days, sys::now());
            let _ = cn.send(&b);
        }
        if self.last_req_ns != 0 && now - self.last_req_ns < 2_000_000_000 {
            return;
        }
        self.last_req_ns = now;
        let mut b = Vec::with_capacity(13);
        encode_request(&mut b, self.feed.since(sys::now()));
        let _ = cn.send(&b);
    }

    /// A jobs answer from the daemon: fresh, merged into the list.
    pub fn on_jobs(&mut self, payload: &[u8]) {
        if self.feed.merge(payload, sys::now()) {
            self.fleet = false;
            self.cached_at = 0;
        }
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
    }

    /// The fleet view: every host's list (label, feed) together, with each
    /// host's (price per kWh, currency) in `prices`.
    pub fn set_fleet(&mut self, hosts: &[(String, &Feed)], prices: &[(Option<f64>, String)], job_days: u16) {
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
        for (i, (host, feed)) in hosts.iter().enumerate() {
            if !feed.have {
                continue;
            }
            f.have = true;
            f.live_n += feed.live_n;
            f.no_agent_coord &= feed.no_agent_coord;
            let (price, cur) = prices.get(i).cloned().unwrap_or((None, String::new()));
            for (list, from) in [(&mut f.live, &feed.live), (&mut f.done, &feed.done)] {
                list.extend(from.iter().map(|r| Row { host: host.clone(), price, cur: cur.clone(), ..r.clone() }));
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
        // live jobs: two lines each
        super::section_rule(s, y, &sf!(32, " running {} ", self.feed.live.len()));
        y += 1;
        if none_line {
            s.text(0, y, if self.feed.no_agent_coord { crate::features::jobs_no_agent_coord_msg() } else { "no agent-coord jobs running" }, Style::DIM, w);
            y += 1;
        }
        let name_w = (w / 4).min(28);
        for r in &self.feed.live[skip_live..] {
            if y + 2 >= s.h {
                break;
            }
            shown += 1;
            s.text(0, y, r.name(), Style::BOLD, name_w);
            let mut x = name_w + 1;
            if !r.host.is_empty() {
                x += s.text(x, y, &super::fmt_cut(64, format_args!("{} ", r.host)), Style::fg(Color::Cyan), w.saturating_sub(x));
            }
            x += s.text(x, y, &super::fmt_cut(256, format_args!("{} {}", r.who, r.lease)), Style::DIM, w.saturating_sub(x));
            if !r.agent_kind.is_empty() && x + 4 < w {
                let tag = if !r.agent_session.is_empty() && cx.privacy == 0 {
                    sf!(48, " · {} {}", r.agent_kind, super::cut(&r.agent_session, 8))
                } else {
                    sf!(48, " · {}", r.agent_kind)
                };
                s.text(x, y, &tag, Style::fg(Color::Cyan), w.saturating_sub(x));
            }
            let wall = dur(r.wall);
            if w > wall.len() {
                s.text(w - wall.len(), y, &wall, Style::DIM, wall.len());
            }
            y += 1;
            // cores: used/reserved + sparkline
            let cn = r.cores_now.unwrap_or(0.0);
            let pct = (r.res_cores > 0.0).then(|| cn / r.res_cores * 100.0);
            let mut x = s.text(0, y, &sf!(32, "CPU {:>5.2}/{:<4.1}", cn, r.res_cores), pct_color(pct), w) + 1;
            let sw = (w / 4).min(30).min(r.spark.len());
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
        for r in self.feed.done.iter().skip(skip_done).take(if ended_rule { usize::MAX } else { 0 }) {
            if y + 1 >= s.h {
                break;
            }
            shown += 1;
            s.text(0, y, r.name(), Style::PLAIN, name_w);
            let tm = sys::local_tm(r.end as i64);
            let host = if r.host.is_empty() { sf!(24, "") } else { sf!(24, "{} ", super::cut(&r.host, 16)) };
            let line = sf!(
                256,
                "{}{:02}:{:02} {:>7} cores {:.1}/{:.1} p95 {:.1}  pk {}{}  {:.1}Wh{}",
                host,
                tm.hour,
                tm.min,
                &*dur(r.wall),
                r.cores_avg,
                r.res_cores,
                r.cores_p95,
                cx.human(r.mem_peak, ""),
                gpu_tag(cx, r),
                r.e_wh,
                cost(r)
            );
            let over = r.res_cores > 0.0 && r.cores_p95 > r.res_cores * 1.1;
            s.text(name_w + 1, y, &line, if over { Style::fg(Color::Yellow) } else { Style::DIM }, w.saturating_sub(name_w + 1));
            y += 1;
        }
        let more = more_tag(first, shown, items);
        if !more.is_empty() && w > ulen(&more) + 2 && s.h > 2 {
            s.text(w - ulen(&more) - 2, 1, &more, Style::BOLD, ulen(&more));
        }
        let foot = if self.fleet {
            "j back · q quits · f host view · 1-9 open a host · d period · D days · ↑↓ scroll"
        } else if macos {
            "j back · q quits · d period · D days · cores used/reserved · energy measured per process · GPU busy, no VRAM"
        } else {
            "j back · q quits · d period · D days · cores used/reserved · energy by CPU share and GPU SM"
        };
        s.text(0, s.h - 1, foot, Style::DIM, w);
    }
}

impl View {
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
        let jobs: f64 = gs.iter().map(|g| g.jobs).sum();
        let wh: f64 = gs.iter().map(|g| g.wh).sum();
        let mut title = format!(" last {days} days: {jobs:.0} jobs · {wh:.1}Wh ");
        if self.feed.oldest > 0 {
            let tm = sys::local_tm(self.feed.oldest);
            title = format!(" last {days} days: {jobs:.0} jobs · {wh:.1}Wh · kept from {:04}-{:02}-{:02} ", tm.year, tm.mon, tm.mday);
        }
        super::section_rule(s, *y, &title);
        *y += 1;
        if !ok {
            let msg = if self.groups_supported { "loading…" } else { "this host's daemon has no totals by label: update bedside there" };
            s.text(0, *y, msg, Style::DIM, w);
            *y += 1;
            return;
        }
        if gs.is_empty() {
            s.text(0, *y, "no jobs ended in this period", Style::DIM, w);
            *y += 1;
        }
        for g in gs.iter().skip(skip) {
            if *y + 1 >= s.h {
                break;
            }
            *shown += 1;
            s.text(0, *y, if g.label.is_empty() { "-" } else { &g.label }, Style::PLAIN, name_w);
            let host = if g.host.is_empty() { sf!(24, "") } else { sf!(24, "{} ", super::cut(&g.host, 16)) };
            let gpu = if g.gpu_h > 0.0 || g.vram_peak > 0.0 { sf!(48, "  GPU {:.1}h {}", g.gpu_h, cx.human(g.vram_peak, "")) } else { sf!(48, "") };
            let cost = match g.price.or(price) {
                Some(p) => sf!(32, " {}{:.4}", if g.cur.is_empty() { cur } else { &g.cur }, g.wh / 1000.0 * p),
                None => SBuf::new(),
            };
            // what matters most first, for narrow windows: count, time,
            // energy, cost, GPU; then cores and memory
            let line = sf!(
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
            );
            s.text(name_w + 1, *y, &line, Style::DIM, w.saturating_sub(name_w + 1));
            *y += 1;
        }
        if self.feed.groups_more > 0.0 && *y + 1 < s.h {
            s.text(0, *y, &sf!(64, "and {:.0} more labels", self.feed.groups_more), Style::DIM, w);
            *y += 1;
        }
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

fn parse_obj(payload: &[u8]) -> Option<Value> {
    let v = json::parse(std::str::from_utf8(payload).ok()?).ok()?;
    matches!(v, Value::Obj(_)).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;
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
        // a daemon without totals by label says so
        let mut old = View { period: 1, ..View::default() };
        old.on_jobs(b"{\"live\":[],\"done\":[],\"agent_coord\":true}");
        assert!(draw(&old).contains("no totals by label"));
        // fleet: each host's labels, tagged and priced
        let (mut a, mut b) = (Feed::default(), Feed::default());
        a.merge(ans(now - 7 * DAY).as_bytes(), now);
        b.merge(ans(now - 7 * DAY).as_bytes(), now);
        let mut f = View { period: 1, ..View::default() };
        f.set_fleet(&[("mac".into(), &a), ("gpu-box".into(), &b)], &[(Some(0.5), "$".into()), (Some(0.2), "€".into())], 0);
        let all = draw(&f);
        assert!(all.contains("gpu-box") && all.contains("€0.1000") && all.contains(" 30 jobs "), "{all}");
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
        v.set_fleet(&[("mac".into(), &mac), ("gpu-box".into(), &gpu)], &[(Some(0.5), "$".into()), (Some(0.2), "€".into())], 0);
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
        // an older daemon (or a restored cache) answering the whole day again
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
        v.set_fleet(&[("a".into(), &f), ("b".into(), &f)], &[], 0);
        assert_eq!(v.feed.running(), 120);
        // the daemon caps the labels: what it left out makes the totals partial
        assert_eq!(f.group_totals(), None);
        assert!(f.merge(br#"{"live":[],"from":500,"groups":[{"label":"x","jobs":2,"wh":10}],"groups_more":0}"#, 1000));
        assert_eq!(f.group_totals(), Some(GroupTotals { from: 500, jobs: 2.0, wh: 10.0, partial: false }));
        assert_eq!(f.running(), 0);
        assert!(f.merge(br#"{"live":[],"from":500,"groups":[],"groups_more":7}"#, 1000));
        assert_eq!(f.group_totals(), Some(GroupTotals { from: 500, jobs: 0.0, wh: 0.0, partial: true }));
    }
}

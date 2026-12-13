//! TUI agents view (`a`): the live coding-agent sessions of the host
//! (kind, repository, model, state, age, CPU, memory, tokens per minute,
//! session tokens, cost), the last hour's tokens per minute, today's totals
//! per kind and plan limits. Data comes from the daemon's `g` request every
//! 2 s. Columns are dropped as the window narrows; at privacy 1 and above
//! repositories, worktrees and titles show as "repo 2 (agent 1) ·
//! session 3".
//!
//! In the fleet view (`f`, then `a`) the same view shows every host's
//! sessions at once: the fleet asks each host that tracks agents, and the
//! answers are merged here with a host column, today's totals summed per
//! kind, plan limits at their highest use and the tokens/min line summed.
use super::anon::Kind;
use super::btop::Ctx;
use super::term::{Color, Screen, Style};
use super::{BLOCKS, ListScroll, Mode, SBuf, Tracks, btheme, more_tag, sf, ulen};
use crate::proto::Conn;
use crate::proto::agents::{Agents, Session, Tokens, Usage};
use crate::sys;
use crate::textfmt::{age, count, money, repo_label, short_model};
use std::fmt::Write as _;

/// Zoom window context passed from `State` so the agents view's header and
/// per-session token-rate sparklines follow `+`/`-` zoom and `←`/`→` scroll.
#[derive(Clone, Copy)]
pub struct Zoom<'a> {
    pub mode: Mode,
    pub offset: i64,
    pub tracks: Option<(&'a Tracks, usize)>,
}

impl Default for Zoom<'_> {
    fn default() -> Self {
        Zoom { mode: Mode::Live, offset: 0, tracks: None }
    }
}

/// Resample `src` into `w` buckets (max per bucket, or nearest when upsampling)
/// and draw a 1-row block sparkline at `(x, y)`.
fn draw_spark_row(s: &mut Screen, x: usize, y: usize, w: usize, src: &[f64], sty: Style) {
    if w == 0 || src.is_empty() {
        return;
    }
    let mut vals = [0.0f64; 64];
    let n = w.min(vals.len());
    let mut top = 1.0f64;
    for (i, slot) in vals[..n].iter_mut().enumerate() {
        let lo = i * src.len() / n;
        let hi = ((i + 1) * src.len() / n).max(lo + 1).min(src.len());
        let mut m = 0.0f64;
        for &v in &src[lo..hi] {
            if v.is_finite() && v > m {
                m = v;
            }
        }
        *slot = m;
        if m > top {
            top = m;
        }
    }
    for (i, &v) in vals[..n].iter().enumerate() {
        let lvl = if v > 0.0 { ((v / top * 8.0).round() as usize).clamp(1, 8) } else { 0 };
        s.put(x + i, y, BLOCKS[lvl], sty);
    }
}

const MAX_ROWS: usize = 64;
/// Sessions kept from all hosts together in the fleet view.
const MAX_FLEET_ROWS: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Sort {
    #[default]
    TokMin,
    Cpu,
    Mem,
    Recent,
}

impl Sort {
    fn name(self) -> &'static str {
        match self {
            Sort::TokMin => "tok/min",
            Sort::Cpu => "cpu",
            Sort::Mem => "mem",
            Sort::Recent => "recent",
        }
    }
}

#[derive(Default, Clone, Debug)]
struct Row {
    /// the host it runs on (fleet view only)
    host: String,
    /// that host's clock when it answered (ages are on its clock)
    now: i64,
    kind: String,
    state: String,
    /// "repo (worktree)" as shown at privacy 0
    repo: String,
    /// the repository's path, the worktree and the session's id (privacy:
    /// each gets its own number, "repo 2 (agent 1)" · "session 3")
    repo_path: String,
    worktree: String,
    session: String,
    title: String,
    model: String,
    start: i64,
    last: i64,
    cpu: Option<f64>,
    rss: Option<f64>,
    tok_min: f64,
    /// input not read from the cache (fresh input plus cache writes), input
    /// read from the cache, output (with reasoning), and all four together
    inp: f64,
    cached: f64,
    out: f64,
    tok: f64,
    cost: Option<f64>,
    /// the session's model has no price (the daemon's `unpriced`): its full name
    unpriced: Option<String>,
    subs: f64,
    subs_active: f64,
    spark: Vec<f64>,
    jobs: Vec<String>,
    jobs_cpu_h: f64,
    jobs_mem_peak: f64,
}

#[derive(Default, Clone, Debug)]
struct Today {
    kind: String,
    tok: f64,
    inp: f64,
    cached: f64,
    out: f64,
    cost: Option<f64>,
    sessions: f64,
    /// requests to the model and minutes with activity (None: an older
    /// daemon that does not send them)
    reqs: Option<f64>,
    active_min: Option<f64>,
    /// models of this kind whose tokens have no price (newer daemons)
    unpriced: Vec<String>,
}

#[derive(Default)]
pub struct View {
    pub last_req_ns: u64,
    /// True when the caller drew the touch dock directly below this view.
    pub(crate) has_dock: bool,
    rows: Vec<Row>,
    today: Vec<Today>,
    /// totals per period (today, yesterday, 7d, 30d), from daemons that
    /// send them; `period` picks the one shown (d cycles)
    periods: Vec<(String, Vec<Today>)>,
    pub period: usize,
    /// show the custom period ("<agent_days>d") once an answer has it (`D`)
    pending_custom: bool,
    /// the oldest day any host keeps (YYYY-MM-DD; empty: not sent)
    oldest: String,
    limits: Vec<(String, f64)>,
    spark: Vec<f64>,
    now: i64,
    have: bool,
    /// merged from the fleet's hosts (host column, fleet footer)
    fleet: bool,
    /// hosts whose answer is in the fleet view
    hosts: usize,
    pub sort: Sort,
    /// sessions scrolled past (arrows, PgUp/PgDn, wheel)
    pub scroll: ListScroll,
    /// The last answer, in the zone shown (the per-host cache keeps it).
    pub answer: Option<Agents>,
    pub cached_at: i64,
}

impl View {
    /// Ask for the live list at most every 2 s, the periods in the zone
    /// shown (`--tz`). Privacy asks for the details too: repositories and
    /// sessions are shown as numbered labels, which need the real values
    /// to stay the same from one answer to the next.
    pub fn maybe_request(&mut self, cn: &mut Conn, o: &btheme::Opts) {
        let now = sys::mono_ns();
        if self.last_req_ns != 0 && now - self.last_req_ns < 2_000_000_000 {
            return;
        }
        self.last_req_ns = now;
        let mut b = Vec::new();
        crate::agentzone::encode_periods(&mut b, o.rate_skip, o.agent_days, &crate::agentzone::view(), sys::now());
        let _ = cn.send(&b);
    }

    /// `days`: the custom period (`agent_days`).
    pub fn on_agents(&mut self, payload: &[u8], days: u16) {
        // an answer that does not parse: the last one stays
        let Some(a) = parse_answer(payload) else { return };
        self.cached_at = 0;
        self.show(&a);
        self.answer = Some(a);
        self.pick_custom(days);
    }

    pub fn restore(&mut self, a: Agents, saved: i64) {
        self.show(&a);
        self.answer = Some(a);
        self.cached_at = saved;
    }

    pub fn reset(&mut self) {
        *self = View { sort: self.sort, period: self.period, pending_custom: self.pending_custom, scroll: ListScroll::default(), ..View::default() };
    }

    /// The totals shown: the picked period's (name, rows), or today's from
    /// a daemon without periods.
    fn totals(&self) -> (&str, &[Today]) {
        match self.periods.get(self.period) {
            Some((n, list)) => (n.as_str(), list.as_slice()),
            None => ("today", self.today.as_slice()),
        }
    }

    /// Show the custom period (`agent_days`) once it is in an answer.
    pub fn want_custom(&mut self, days: u16) {
        self.pending_custom = true;
        self.pick_custom(days);
    }

    fn pick_custom(&mut self, days: u16) {
        let name = format!("{days}d");
        if self.pending_custom
            && let Some(i) = self.periods.iter().position(|(n, _)| *n == name)
        {
            self.period = i;
            self.pending_custom = false;
        }
    }

    /// Sort keys of the view: t tokens/min, c CPU, m memory, n most recent;
    /// d the period of the totals (today, yesterday, 7 and 30 days).
    pub fn on_key(&mut self, k: u8) -> bool {
        if k == b'd' {
            self.period = (self.period + 1) % self.periods.len().max(1);
            return true;
        }
        self.sort = match k {
            b't' => Sort::TokMin,
            b'c' => Sort::Cpu,
            b'm' => Sort::Mem,
            b'n' => Sort::Recent,
            _ => return false,
        };
        self.sort_rows();
        true
    }

    fn sort_rows(&mut self) {
        let key = |r: &Row| -> f64 {
            match self.sort {
                Sort::TokMin => r.tok_min + if r.state == "working" { 0.5 } else { 0.0 },
                Sort::Cpu => r.cpu.unwrap_or(-1.0),
                Sort::Mem => r.rss.unwrap_or(-1.0),
                Sort::Recent => r.last as f64,
            }
        };
        self.rows.sort_by(|a, b| key(b).total_cmp(&key(a)).then(b.last.cmp(&a.last)));
    }

    fn show(&mut self, a: &Agents) {
        self.clear_data();
        self.fleet = false;
        self.add(a, "");
        self.have = true;
        self.sort_rows();
    }

    /// The fleet view: every host's last answer (label, answer), merged.
    /// Nothing to show until one came.
    pub fn set_fleet(&mut self, answers: &[(String, &Agents)], days: u16) {
        self.clear_data();
        self.fleet = true;
        self.cached_at = 0;
        for (host, a) in answers {
            self.add(a, host);
            self.hosts += 1;
        }
        self.have = self.hosts > 0;
        self.sort_rows();
        self.rows.truncate(MAX_FLEET_ROWS);
        self.pick_custom(days);
    }

    fn clear_data(&mut self) {
        self.rows.clear();
        self.today.clear();
        self.periods.clear();
        self.oldest.clear();
        self.limits.clear();
        self.spark.clear();
        self.now = 0;
        self.hosts = 0;
    }

    /// Add one host's answer: its sessions, today's totals per kind (summed
    /// with what is there), its limits (the higher use wins: hosts signed in
    /// to the same account report the same limit) and its tokens/min line
    /// (summed, aligned on the newest minute).
    fn add(&mut self, a: &Agents, host: &str) {
        let now = a.t;
        self.now = self.now.max(now);
        // the live sessions' models without a price (absent from older daemons)
        let no_price = |o: &Session| (o.cost.is_none() && a.unpriced.contains(&o.model)).then(|| o.model.clone());
        let text = |t: &Option<String>| t.clone().unwrap_or_default();
        self.rows.extend(a.live.iter().take(MAX_ROWS).map(|o| Row {
            host: host.into(),
            now,
            kind: o.kind.clone(),
            state: o.state.name().into(),
            repo: repo_label(o.repo.as_deref().unwrap_or(""), o.worktree.as_deref().unwrap_or("")),
            repo_path: text(&o.repo),
            worktree: text(&o.worktree),
            session: text(&o.session),
            title: text(&o.title),
            model: short_model(&o.model).into(),
            start: o.start,
            last: o.last,
            cpu: o.cpu,
            rss: o.rss.map(|m| m as f64),
            tok_min: o.tok_min,
            inp: fresh_in(&o.tokens),
            cached: o.tokens.cache_read as f64,
            out: o.tokens.output as f64,
            tok: o.tokens.total as f64,
            cost: o.cost,
            unpriced: no_price(o),
            subs: o.subagents as f64,
            subs_active: o.subs_active as f64,
            spark: o.spark.iter().map(|&x| x as f64).collect(),
            jobs: o.jobs.clone(),
            jobs_cpu_h: o.jobs_cpu_h.unwrap_or(0.0),
            jobs_mem_peak: o.jobs_mem_peak.unwrap_or(0) as f64,
        }));
        merge_kinds(&mut self.today, &a.today);
        if let Some(oldest) = a.oldest.as_deref().filter(|o| !o.is_empty())
            && (self.oldest.is_empty() || oldest < self.oldest.as_str())
        {
            self.oldest = oldest.to_string();
        }
        // newer daemons: today, yesterday, 7d, 30d (summed per name)
        for p in &a.periods {
            match self.periods.iter_mut().find(|(n, _)| *n == p.name) {
                Some((_, list)) => merge_kinds(list, &p.kinds),
                None => {
                    let mut list = Vec::new();
                    merge_kinds(&mut list, &p.kinds);
                    self.periods.push((p.name.clone(), list));
                }
            }
        }
        for o in &a.limits {
            let name = format!("{} {}", o.kind, o.name);
            match self.limits.iter_mut().find(|(n, _)| *n == name) {
                Some(l) => l.1 = l.1.max(o.used_pct),
                None => self.limits.push((name, o.used_pct)),
            }
        }
        let sp: Vec<f64> = a.spark.iter().map(|&x| x as f64).collect();
        if sp.len() > self.spark.len() {
            let pad = sp.len() - self.spark.len();
            self.spark.splice(0..0, std::iter::repeat_n(0.0, pad));
        }
        let off = self.spark.len() - sp.len();
        for (d, x) in self.spark[off..].iter_mut().zip(&sp) {
            *d += x;
        }
    }

    /// `supported`: None while the host's info is unknown, Some(false) when
    /// its daemon does not track agents (no `agents=` key: `agents = false`).
    pub fn draw(&self, cx: &Ctx, s: &mut Screen, host: &str, connected: bool, supported: Option<bool>, zm: &Zoom<'_>) {
        let w = s.w;
        if w == 0 || s.h == 0 {
            return;
        }
        let tx = super::view_title(s, host, " · agents", if self.have { self.cached_at } else { 0 });
        let msg = if !connected {
            Some(if self.fleet { "no host of the fleet is connected yet" } else { "agents need a daemon (bedside daemon)" })
        } else if supported.is_none() || (supported == Some(true) && !self.have) {
            Some("loading…")
        } else if supported == Some(false) {
            Some(if self.fleet { "no host of the fleet tracks agents" } else { crate::features::agents_off_msg() })
        } else {
            None
        };
        if let Some(m) = msg {
            if s.h > 2 {
                s.text(0, 2, m, Style::DIM, w);
            }
            return;
        }
        // top-right tokens/min sparkline: live 60m spark, or zoomed tok.* series
        let zoomed_hist = zm.mode != Mode::Live && !(zm.mode == Mode::H1 && zm.offset == 0);
        // one buffer for the header's and every row's zoomed series
        let mut zbuf: Vec<f64> = Vec::new();
        let hdr_zoomed = zm.mode != Mode::Live && zm.tracks.is_some_and(|(tr, zn)| tr.tok_zoom(None, cx.o.rate_skip, zn, &mut zbuf));
        let hdr_zoom: Option<&[f64]> = hdr_zoomed.then_some(&zbuf[..]);
        let hdr_src: &[f64] = hdr_zoom.unwrap_or(&self.spark);
        let max_sw = w.saturating_sub(tx + 14) / 2;
        let sw = if hdr_zoom.is_some() && !hdr_src.is_empty() { max_sw.min(60) } else { hdr_src.len().min(max_sw).min(60) };
        if sw >= 8 {
            let label = if zm.mode != Mode::Live {
                if zm.offset > 0 {
                    sf!(28, "{} -{}h ", zm.mode.name(), zm.offset.div_euclid(3600))
                } else {
                    sf!(28, "{} {}/m ", zm.mode.name(), count(*hdr_src.last().unwrap_or(&0.0)))
                }
            } else if cx.o.rate_skip != 0 {
                sf!(28, "{} {}/min ", super::btheme::rate_label_tok(cx.o.rate_skip), count(*hdr_src.last().unwrap_or(&0.0)))
            } else {
                sf!(28, "{}/min ", count(*hdr_src.last().unwrap_or(&0.0)))
            };
            let x0 = w.saturating_sub(sw + ulen(&label));
            if x0 > tx + 1 {
                s.text(x0, 0, &label, Style::DIM, ulen(&label));
                let slice = if hdr_zoom.is_some() { hdr_src } else { &hdr_src[hdr_src.len() - sw..] };
                draw_spark_row(s, w - sw, 0, sw, slice, Style::fg(Color::Cyan));
            }
        }
        // a hint above the footer when a row or total shown with that line
        // taken has no price (and the window has room for it); else the
        // full layout
        let missing = if s.h >= 8 { self.unpriced_shown(s.h - 2) } else { Vec::new() };
        let hint_y = (!missing.is_empty()).then(|| s.h - 2);
        let foot_y = hint_y.unwrap_or(s.h - 1);
        let mut y = 1;
        let working = self.rows.iter().filter(|r| r.state == "working").count();
        let rule_y = y;
        if y < foot_y {
            y += 1;
        }
        let hide = cx.privacy >= 1;
        let narrow = w < super::btop::BARE_BELOW;
        let has_jobs = self.rows.iter().any(|r| !r.jobs.is_empty());
        // columns: (title, width); dropped from the end of this priority list
        // as the window narrows; repo takes the rest
        let cols: [(&str, usize); 13] = [
            ("state", if narrow { 7 } else { 8 }),
            ("tok/min", 8),
            ("graph", 12),
            ("total", 7),
            ("cpu%", 5),
            ("cost", 8),
            ("input", 7),
            ("cached", 7),
            ("output", 7),
            ("jobs", if has_jobs { 18 } else { 0 }),
            ("age", 6),
            ("rss", 6),
            ("model", 14),
        ];
        // fleet: the host first, as wide as the longest name (4 to 16; capped at 10 on phones)
        let host_cap = if narrow { 10 } else { 16 };
        let host_w = if self.fleet { self.rows.iter().map(|r| ulen(&r.host)).max().unwrap_or(0).clamp(4, host_cap) + 1 } else { 0 };
        let kind_w = if narrow { 7 } else { 8 };
        let min_repo = if narrow { 8 } else { 10 };
        let mut used = host_w + kind_w + min_repo;
        let mut on = [false; 13];
        for (i, (_, cw)) in cols.iter().enumerate() {
            if *cw > 0 && used + cw < w {
                on[i] = true;
                used += cw + 1;
            }
        }
        let repo_w = (w.saturating_sub(used - min_repo)).max(1).min(w.saturating_sub(host_w + kind_w));
        if self.rows.is_empty() {
            if y < foot_y {
                s.text(0, y, "no agent sessions in the last 15 minutes", Style::DIM, w);
                y += 1;
            }
        } else if y < foot_y {
            // header
            if host_w > 0 {
                s.text(0, y, "host", Style::DIM, host_w.min(w));
            }
            let mut x = host_w + s.text(host_w, y, "kind", Style::DIM, kind_w.min(w.saturating_sub(host_w)));
            x = x.max(host_w + kind_w);
            s.text(x, y, "repo", Style::DIM, repo_w);
            x += repo_w;
            for (i, (name, cw)) in cols.iter().enumerate() {
                if on[i] {
                    let left = *name == "state" || *name == "model" || *name == "graph";
                    s.text(if left { x + 1 } else { x + 1 + cw - name.len().min(*cw) }, y, name, Style::DIM, *cw);
                    x += cw + 1;
                }
            }
            y += 1;
        }
        let limit_lines = usize::from(!self.limits.is_empty());
        let (pname, totals) = self.totals();
        let reserve = 1 + totals.len().clamp(1, 4) + limit_lines;
        // rows first, the totals below them; when there is no room for
        // both, the totals' lines follow the rows in one list that scrolls
        let avail = foot_y.saturating_sub(y);
        let both = avail > reserve + 1;
        let rows_room = if both { avail - reserve } else { avail };
        let tail_n = if both { 0 } else { 1 + totals.len().max(1) + limit_lines };
        let items = self.rows.len() + tail_n;
        let first = self.scroll.layout(items, rows_room);
        let rfirst = first.min(self.rows.len());
        // the totals' lines scrolled away above the window
        let skip = first - rfirst;
        let row_end = y + rows_room.min(self.rows.len() - rfirst);
        let more = more_tag(first, rows_room.min(items - first), items);
        if rule_y < foot_y {
            let hosts = if self.fleet { sf!(24, "· {} hosts ", self.hosts) } else { sf!(24, "") };
            let full = sf!(72, " sessions {} · working {working} {hosts}", self.rows.len());
            let more_w = ulen(&more);
            let title = if more_w == 0 || 2 + ulen(&full) + 1 + more_w + 2 <= w {
                full
            } else {
                let med = sf!(72, " sessions {} · {working}w ", self.rows.len());
                if 2 + ulen(&med) + 1 + more_w + 2 <= w { med } else { sf!(72, " sessions {} ", self.rows.len()) }
            };
            super::section_rule(s, rule_y, &title);
            if more_w > 0 && w > more_w + 2 && 2 + ulen(&title) < w - more_w - 2 {
                s.text(w - more_w - 2, rule_y, &more, Style::BOLD, more_w);
            }
        }
        for r in &self.rows[rfirst..] {
            if y >= row_end {
                break;
            }
            let st = if r.state == "working" { Style::fg(Color::Green) } else { Style::PLAIN };
            if host_w > 0 {
                s.text(0, y, &r.host, Style::fg(Color::Cyan), (host_w - 1).min(w));
            }
            s.text(host_w, y, &r.kind, Style::BOLD, kind_w.saturating_sub(1).min(w.saturating_sub(host_w)));
            let (repo, title) = if hide { shown_labels(cx, r) } else { (r.repo.clone(), r.title.clone()) };
            let mut name = repo.clone();
            // subagents: "+5" in all, "+2/5" while 2 of them work
            if r.subs_active > 0.0 {
                let _ = write!(name, " +{}/{}", r.subs_active, r.subs);
            } else if r.subs > 0.0 {
                let _ = write!(name, " +{}", r.subs);
            }
            if !title.is_empty() && repo_w > ulen(&name) + 12 {
                let _ = write!(name, " · {title}");
            }
            let nw = s.text(host_w + kind_w, y, &super::fmt_cut(repo_w.saturating_sub(1) * 4, format_args!("{name}")), Style::PLAIN, repo_w.saturating_sub(1));
            if !title.is_empty() && nw > ulen(&repo) {
                // the title part, dimmed
                let tx0 = host_w + kind_w + ulen(&repo);
                for i in tx0..host_w + kind_w + nw {
                    if let Some(c) = s.back.get_mut(y * s.w + i) {
                        c.st = Style::DIM;
                    }
                }
            }
            let mut x = host_w + kind_w + repo_w;
            for (i, (name, cw)) in cols.iter().enumerate() {
                if !on[i] {
                    continue;
                }
                if *name == "graph" {
                    if zoomed_hist && zm.tracks.is_some_and(|(tr, zn)| tr.tok_zoom(Some(&r.kind), cx.o.rate_skip, zn, &mut zbuf)) {
                        draw_spark_row(s, x + 1, y, *cw, &zbuf, Style::fg(Color::Cyan));
                    } else if !r.spark.is_empty() {
                        draw_spark_row(s, x + 1, y, *cw, &r.spark, Style::fg(Color::Cyan));
                    }
                    x += cw + 1;
                    continue;
                }
                let (txt, sty): (SBuf<32>, Style) = match *name {
                    "state" => (sf!(32, "{}", r.state), st),
                    "tok/min" => (sf!(32, "{}", count(r.tok_min)), if r.tok_min > 0.0 { Style::fg(Color::Cyan) } else { Style::DIM }),
                    "total" => (sf!(32, "{}", count(r.tok)), Style::PLAIN),
                    "input" => (sf!(32, "{}", count(r.inp)), Style::PLAIN),
                    "cached" => (sf!(32, "{}", count(r.cached)), Style::DIM),
                    "output" => (sf!(32, "{}", count(r.out)), Style::PLAIN),
                    "cpu%" => (r.cpu.map_or(sf!(32, "-"), |c| sf!(32, "{:.0}", c)), super::pct_color(r.cpu)),
                    "cost" => (sf!(32, "{}", money(r.cost)), Style::fg(Color::Yellow)),
                    "jobs" => {
                        if r.jobs.is_empty() {
                            (sf!(32, "-"), Style::DIM)
                        } else {
                            let tag = if r.jobs.len() == 1 {
                                sf!(32, "{} {:.1}h {}", r.jobs[0], r.jobs_cpu_h, cx.human(r.jobs_mem_peak, ""))
                            } else {
                                sf!(32, "{}j {:.1}h {}", r.jobs.len(), r.jobs_cpu_h, cx.human(r.jobs_mem_peak, ""))
                            };
                            (tag, Style::fg(Color::Cyan))
                        }
                    }
                    "age" => (if r.start > 0 { sf!(32, "{}", age(r.now - r.start)) } else { sf!(32, "-") }, Style::DIM),
                    "rss" => (r.rss.map_or(sf!(32, "-"), |m| sf!(32, "{}", &*cx.human(m, ""))), Style::PLAIN),
                    "model" => (sf!(32, "{}", r.model), Style::DIM),
                    _ => (sf!(32, ""), Style::DIM),
                };
                // no price: a dim "?" after the dash
                let mark = *name == "cost" && r.unpriced.is_some() && *cw >= 2;
                let tl = ulen(&txt).min(*cw - usize::from(mark));
                let left = *name == "state" || *name == "model";
                let tx0 = if left { x + 1 } else { x + 1 + cw - tl - usize::from(mark) };
                s.text(tx0, y, &txt, sty, tl);
                if mark {
                    s.text(tx0 + tl, y, "?", Style::DIM, 1);
                }
                x += cw + 1;
            }
            y += 1;
        }
        // the period's totals per kind; `line` counts the lines of the
        // totals so that the first `skip` (scrolled away) are not drawn
        // (in one list with the sessions, the lines come strictly in
        // order: no row is kept back for the limits)
        let mut line = 0;
        let keep = if tail_n > 0 { 0 } else { limit_lines };
        let mut cut = false;
        if y + 1 < foot_y || (tail_n > 0 && y < foot_y) {
            if skip == 0 {
                let title = period_title(pname, &self.oldest, self.now);
                super::section_rule(s, y, &title);
                y += 1;
            }
            line += 1;
            if totals.is_empty() && y < foot_y.saturating_sub(keep) {
                if line >= skip {
                    s.text(0, y, "no tokens", Style::DIM, w);
                    y += 1;
                }
                line += 1;
            }
            for t in totals {
                if y >= foot_y.saturating_sub(keep) || y >= foot_y {
                    cut = true;
                    break;
                }
                line += 1;
                if line <= skip {
                    continue;
                }
                // no price for some of its models: a dim "?" after the cost
                let mark = if t.unpriced.is_empty() { "" } else { "?" };
                if w >= 86 {
                    let head = sf!(
                        160,
                        "{:<8}{:>8} total  {:>7} input  {:>7} cached  {:>7} output  {:>w$}",
                        t.kind,
                        count(t.tok),
                        count(t.inp),
                        count(t.cached),
                        count(t.out),
                        money(t.cost),
                        w = 8 - mark.len()
                    );
                    let mut x = s.text(0, y, &head, Style::PLAIN, w);
                    x += s.text(x, y, mark, Style::DIM, w.saturating_sub(x));
                    x += s.text(x, y, &sf!(40, "  {:.0} sessions", t.sessions), Style::PLAIN, w.saturating_sub(x));
                    // requests and active hours where they fit whole (the
                    // first to go in a narrow window)
                    for (i, part) in totals_extras(t).iter().enumerate() {
                        let sep = if i == 0 { "  " } else { " · " };
                        if x + ulen(sep) + ulen(part) > w {
                            break;
                        }
                        x += s.text(x, y, sep, Style::DIM, w - x);
                        x += s.text(x, y, part, Style::PLAIN, w - x);
                    }
                } else {
                    // Narrow/mobile: prioritize kind, total tokens, cost (with unpriced `?`),
                    // sessions, then input/output/extras only when they fit whole.
                    let kw = if w >= 36 { 8 } else { 7 };
                    let kind = super::cut(&t.kind, kw);
                    let mut x = s.text(0, y, kind, Style::PLAIN, w);
                    if kw > x && x < w {
                        x += s.text(x, y, "        ", Style::PLAIN, (kw - x).min(w - x));
                    }
                    let tot = sf!(16, " {:>6}", count(t.tok));
                    if x + ulen(&tot) <= w {
                        x += s.text(x, y, &tot, Style::PLAIN, w - x);
                    }
                    let cost_s = money(t.cost);
                    let cost_pad = if w >= 40 { 8 } else { 7 };
                    let cost = sf!(24, " {:>cw$}", cost_s, cw = cost_pad - mark.len());
                    if x + ulen(&cost) + mark.len() <= w {
                        x += s.text(x, y, &cost, Style::fg(Color::Yellow), w - x);
                        if !mark.is_empty() && x < w {
                            x += s.text(x, y, mark, Style::DIM, w - x);
                        }
                    }
                    let sess_long = sf!(24, "  {:.0} sess", t.sessions);
                    let sess_short = sf!(16, " {:.0}s", t.sessions);
                    if x + ulen(&sess_long) <= w {
                        x += s.text(x, y, &sess_long, Style::DIM, w - x);
                    } else if x + ulen(&sess_short) <= w {
                        x += s.text(x, y, &sess_short, Style::DIM, w - x);
                    }
                    let inp = sf!(24, "  {} in", count(t.inp));
                    if x + ulen(&inp) <= w {
                        x += s.text(x, y, &inp, Style::DIM, w - x);
                    }
                    let out = sf!(24, "  {} out", count(t.out));
                    if x + ulen(&out) <= w {
                        x += s.text(x, y, &out, Style::DIM, w - x);
                    }
                    for part in totals_extras(t) {
                        if x + 2 + ulen(&part) > w {
                            break;
                        }
                        x += s.text(x, y, "  ", Style::DIM, w - x);
                        x += s.text(x, y, &part, Style::DIM, w - x);
                    }
                }
                y += 1;
            }
        }
        if !self.limits.is_empty() && y < foot_y && !(tail_n > 0 && cut) {
            let mut x = s.text(0, y, "limits ", Style::DIM, w);
            for (i, (name, pct)) in self.limits.iter().enumerate() {
                let t = sf!(48, "{name} {:.0}%", *pct);
                let sep = if i == 0 { "" } else { "  " };
                if i > 0 && x + sep.len() + ulen(&t) > w {
                    break;
                }
                x += s.text(x, y, sep, Style::DIM, w.saturating_sub(x));
                x += s.text(x, y, &t, super::pct_color(Some(*pct)), w.saturating_sub(x));
            }
        }
        if let (Some(hy), Some(m)) = (hint_y, missing.first()) {
            let more = if missing.len() > 1 { sf!(24, " +{} more", missing.len() - 1) } else { sf!(24, "") };
            let them = if missing.len() > 1 { "them" } else { "it" };
            let full = sf!(200, "no price for {m}{more}: add {them} to prices.toml (bedside prices)");
            if ulen(&full) <= w || w >= 72 {
                s.text(0, hy, &full, Style::fg(Color::Yellow), w);
            } else {
                let med = sf!(120, "no price: {m}{more} (bedside prices)");
                let short = sf!(120, "no price: {m}{more}");
                let shown = if ulen(&med) <= w { &*med } else { &*short };
                if ulen(shown) > w && w >= 2 {
                    let cut_s = sf!(120, "{}…", super::cut(shown, w - 1));
                    s.text(0, hy, &cut_s, Style::fg(Color::Yellow), w);
                } else {
                    s.text(0, hy, shown, Style::fg(Color::Yellow), w);
                }
            }
        }
        let foot_y = s.h - 1;
        if w >= super::btop::BARE_BELOW {
            let foot = if self.fleet {
                sf!(
                    160,
                    "a back · q quits · f host view · 1-9 open a host · sort {} (t tok/min c cpu m mem n recent) · d period · i tokens · ↑↓ scroll",
                    self.sort.name()
                )
            } else {
                sf!(160, "a back · q quits · {} · +/- zoom · d period · i tokens · sort {} (t tok/min c cpu m mem n recent)", zm.mode.name(), self.sort.name())
            };
            s.text(0, foot_y, &foot, Style::DIM, w);
        } else {
            // Compact phone footer: omit `a back` only when the caller actually draws
            // the touch dock directly below (`sub_dock(s)`), and drop whole segments.
            let sort_s = sf!(24, "sort: {}", self.sort.name());
            let parts: Vec<&str> = if self.has_dock {
                if self.fleet {
                    vec!["d period", "i tokens", &sort_s, "↑↓ scroll", "f host"]
                } else {
                    vec!["d period", "i tokens", &sort_s, "+/- zoom", "↑↓ scroll"]
                }
            } else {
                vec!["a back", "d period", "i tokens", &sort_s]
            };
            let mut out = String::new();
            let mut used = 0usize;
            for p in parts {
                let pw = ulen(p);
                if out.is_empty() {
                    out.push_str(super::cut(p, w));
                    used = pw.min(w);
                } else if used + 3 + pw <= w {
                    out.push_str(" · ");
                    out.push_str(p);
                    used += 3 + pw;
                }
            }
            s.text(0, foot_y, &out, Style::DIM, w);
        }
    }
}

impl View {
    /// The models without a price among the sessions and totals `draw`
    /// shows with the footer at `foot_y` (the same layout), in order.
    fn unpriced_shown(&self, foot_y: usize) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        // the section rule and the header (or "no agent sessions")
        let y = 1 + usize::from(foot_y > 1) + usize::from(foot_y > 2);
        let limit_lines = usize::from(!self.limits.is_empty());
        let (_, totals) = self.totals();
        let reserve = 1 + totals.len().clamp(1, 4) + limit_lines;
        // the same list as draw(): the totals follow the rows when there is
        // no room for both
        let avail = foot_y.saturating_sub(y);
        let both = avail > reserve + 1;
        let rows_room = if both { avail - reserve } else { avail };
        let tail_n = if both { 0 } else { 1 + totals.len().max(1) + limit_lines };
        let first = self.scroll.layout(self.rows.len() + tail_n, rows_room);
        let rfirst = first.min(self.rows.len());
        let skip = first - rfirst;
        let shown = rows_room.min(self.rows.len() - rfirst);
        for r in self.rows[rfirst..].iter().take(shown) {
            if let Some(m) = &r.unpriced
                && !out.contains(&m.as_str())
            {
                out.push(m);
            }
        }
        let mut y = y + shown;
        if !both {
            // the totals' lines on screen: line 0 is their rule, line i + 1 total i
            let left = foot_y.saturating_sub(y);
            for (i, t) in totals.iter().enumerate() {
                if i + 1 >= skip && i + 1 < skip + left {
                    for m in &t.unpriced {
                        if !out.contains(&m.as_str()) {
                            out.push(m);
                        }
                    }
                }
            }
        } else if y + 1 < foot_y {
            y += 1;
            let room = foot_y.saturating_sub(limit_lines).saturating_sub(y);
            for t in totals.iter().take(room) {
                for m in &t.unpriced {
                    if !out.contains(&m.as_str()) {
                        out.push(m);
                    }
                }
            }
        }
        out
    }
}

/// A session's repository and title at privacy 1 and above: "repo 2
/// (agent 1)" (its worktree numbered as an agent-coord agent, which is
/// named after its worktree) and "session 3" (by the session's id, as the
/// jobs view numbers it).
fn shown_labels(cx: &Ctx, r: &Row) -> (String, String) {
    let repo = if r.repo_path.is_empty() {
        "-".to_string()
    } else if r.worktree.is_empty() {
        cx.work(Kind::Repo, &r.repo_path).into_owned()
    } else {
        format!("{} ({})", cx.work(Kind::Repo, &r.repo_path), cx.work(Kind::Agent, &r.worktree))
    };
    let title = match (r.title.is_empty(), r.session.is_empty()) {
        (true, _) => String::new(),
        (false, false) => cx.work(Kind::Session, &r.session).into_owned(),
        (false, true) => cx.work(Kind::Session, &r.title).into_owned(),
    };
    (repo, title)
}

/// Add each `{kind, tok, in, ...}` row to the entry of its kind.
fn merge_kinds(list: &mut Vec<Today>, rows: &[Usage]) {
    for o in rows {
        let t = Today {
            kind: o.kind.clone(),
            tok: o.tokens.total as f64,
            inp: fresh_in(&o.tokens),
            cached: o.tokens.cache_read as f64,
            out: o.tokens.output as f64,
            cost: o.cost,
            sessions: o.sessions as f64,
            reqs: o.reqs.map(|r| r as f64),
            active_min: o.active_min,
            unpriced: o.unpriced.clone(),
        };
        match list.iter_mut().find(|x| x.kind == t.kind) {
            Some(x) => {
                x.tok += t.tok;
                x.inp += t.inp;
                x.cached += t.cached;
                x.out += t.out;
                x.sessions += t.sessions;
                x.reqs = add_opt(x.reqs, t.reqs);
                x.active_min = add_opt(x.active_min, t.active_min);
                for m in t.unpriced {
                    if !x.unpriced.contains(&m) {
                        x.unpriced.push(m);
                    }
                }
                x.cost = match (x.cost, t.cost) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
                };
            }
            None => list.push(t),
        }
    }
}

/// A sum of counts some rows may lack (an older daemon in the fleet):
/// unknown unless every row has it, so a partial sum is never shown as
/// the whole.
fn add_opt(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    Some(a? + b?)
}

/// "8.2k reqs", "32h active" (or "45m active") of a totals row.
fn totals_extras(t: &Today) -> Vec<SBuf<32>> {
    let mut v = Vec::new();
    if let Some(r) = t.reqs {
        v.push(sf!(32, "{} reqs", count(r)));
    }
    if let Some(m) = t.active_min.filter(|&m| m > 0.0) {
        v.push(match m {
            _ if m >= 600.0 => sf!(32, "{:.0}h active", m / 60.0),
            _ if m >= 60.0 => sf!(32, "{:.1}h active", m / 60.0),
            _ => sf!(32, "{m:.0}m active"),
        });
    }
    v
}

/// Input tokens not read from the cache: fresh input and cache writes
/// (`tok` = this + `cache_r` + `out`).
fn fresh_in(t: &Tokens) -> f64 {
    t.input as f64 + t.cache_write as f64
}

/// " last 90 days " (with " · kept from <day>" when the hosts keep less
/// than the period), " yesterday ", " today ".
fn period_title(name: &str, oldest: &str, now: i64) -> String {
    match name {
        "today" => " today ".into(),
        "yesterday" => " yesterday ".into(),
        n => match n.strip_suffix('d').and_then(|d| d.parse::<i64>().ok()) {
            Some(days) => {
                let from = crate::sys::local_tm(now - (days - 1) * 86400);
                let from = format!("{:04}-{:02}-{:02}", from.year, from.mon, from.mday);
                if !oldest.is_empty() && now > 0 && oldest > from.as_str() {
                    format!(" last {days} days · kept from {oldest} ")
                } else {
                    format!(" last {days} days ")
                }
            }
            None => format!(" {n} "),
        },
    }
}

/// An agents answer, with ranges summed for the zone shown as periods
/// (`agentzone::localize`); None when it is not one.
pub fn parse_answer(payload: &[u8]) -> Option<Agents> {
    let mut a = crate::proto::agents::parse(payload).ok()?;
    crate::agentzone::localize(&mut a, &crate::agentzone::view());
    Some(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &[u8] = br#"{"t":1796724000,"details":true,"kinds":["claude","codex"],
      "live":[{"kind":"claude","pid":42,"state":"working","model":"claude-opus-5-5","session":"s1","cwd":"/w/proj","repo":"/w/proj","worktree":"wt-a","title":"Made-up title","start":1796720000,"last":1796723990,"subagents":2,"procs":3,"cpu":12.5,"rss":314572800,"tok_min":4500,"in":10,"out":20,"cache_r":3000,"cache_w":40,"reason":0,"tok":3070,"cost":1.25,"spark":[0,0,100,400,1200,4500]},
              {"kind":"codex","pid":0,"state":"recent","model":"gpt-x","start":0,"last":1796723000,"subagents":0,"procs":0,"cpu":null,"rss":null,"tok_min":0,"tok":99,"cost":null}],
      "today":[{"kind":"claude","in":1,"out":2,"cache_r":3,"cache_w":4,"reason":0,"tok":10,"cost":0.5,"reqs":1,"sessions":1,"active_min":1}],
      "limits":[{"kind":"codex","name":"5h","used_pct":91.0,"resets_at":0,"ts":0}],
      "spark":[0,0,5,10,20,40,80,160,320,640],"days":[]}"#;

    impl View {
        /// `set_fleet` of answers as they came (one that does not parse
        /// is left out, as the fleet drops it)
        fn set_fleet_raw(&mut self, answers: &[(String, &[u8])], days: u16) {
            let parsed: Vec<(String, Agents)> = answers.iter().filter_map(|(h, p)| Some((h.clone(), parse_answer(p)?))).collect();
            let refs: Vec<(String, &Agents)> = parsed.iter().map(|(h, a)| (h.clone(), a)).collect();
            self.set_fleet(&refs, days);
        }
    }

    fn row(s: &Screen, y: usize) -> String {
        s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect()
    }

    #[test]
    fn draws_sessions_totals_and_limits_and_numbers_repos_at_privacy_1() {
        let mut v = View::default();
        v.on_agents(ANSWER, 0);
        assert_eq!(v.rows.len(), 2);
        assert_eq!(v.rows[0].kind, "claude", "busiest first");
        let mut s = Screen::default();
        s.resize(160, 12);
        v.draw(&Ctx::DEFAULT, &mut s, "box", true, Some(true), &Zoom::default());
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(row(&s, 0).starts_with("box · agents"), "{all}");
        assert!(all.contains("sessions 2 · working 1"), "{all}");
        assert!(all.contains("proj (wt-a) +2 · Made-up title"), "{all}");
        assert!(all.contains("4.5k"), "{all}");
        assert!(all.contains("$1.25"), "{all}");
        assert!(all.contains("codex 5h 91%"), "{all}");
        // per-session sparkline drawn in the graph column
        assert!(row(&s, 3).contains('█'), "missing per-session sparkline: {}", row(&s, 3));
        assert!(row(&s, 11).starts_with("a back"), "{all}");
        s.clear();
        let anon = crate::tui::anon::Anon::new();
        v.draw(&Ctx { privacy: 1, anon: &anon, ..Ctx::DEFAULT }, &mut s, "box", true, Some(true), &Zoom::default());
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(!all.contains("proj") && !all.contains("Made-up") && !all.contains("wt-a"), "{all}");
        assert!(all.contains("repo 1 (agent 1) +2 · session 1"), "{all}");
        // zoomed mode: draws zoomed tok.* series for header and per-kind rows
        let mut tr = Tracks::default();
        let names = vec!["tok.in".into(), "tok.claude.in".into(), "tok.codex.in".into()];
        tr.sync(&names);
        tr.z[0] = vec![100.0, 200.0, 400.0, 800.0];
        tr.z[1] = vec![50.0, 100.0, 200.0, 400.0];
        tr.z[2] = vec![10.0, 20.0, 30.0, 40.0];
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "box", true, Some(true), &Zoom { mode: Mode::D1, offset: 0, tracks: Some((&tr, 4)) });
        assert!(row(&s, 0).contains("1d "), "{}", row(&s, 0));
        assert!(row(&s, 4).contains('█'), "zoomed codex row missing sparkline: {}", row(&s, 4));
        // linked jobs column appears when a session owns agent-coord leases
        let mut vj = View::default();
        vj.on_agents(
            br#"{"t":1796724000,"details":true,"kinds":["claude"],
              "live":[{"kind":"claude","pid":42,"state":"working","model":"claude-opus-5-5","session":"s1","repo":"/w/proj","worktree":"wt-a","start":1796720000,"last":1796723990,"tok_min":4500,"tok":3070,"cost":1.25,"jobs":["L42"],"jobs_cpu_h":0.5,"jobs_mem_peak":1073741824}],
              "today":[],"limits":[],"spark":[],"days":[]}"#,
            0,
        );
        s.clear();
        vj.draw(&Ctx::DEFAULT, &mut s, "box", true, Some(true), &Zoom::default());
        assert!(row(&s, 2).contains("jobs"), "{}", row(&s, 2));
        assert!(row(&s, 3).contains("L42 0.5h 1.0G"), "{}", row(&s, 3));
        // sort keys
        assert!(v.on_key(b'n'));
        assert_eq!(v.rows[0].kind, "claude");
        assert!(!v.on_key(b'x'));
    }

    /// Regression (#103): a session or total whose model has no price gets
    /// a dim "?" after its cost and a hint above the footer; an older daemon
    /// (no `unpriced`) gets neither; the fleet merges the lists.
    #[test]
    fn unpriced_models_are_marked_with_a_hint() {
        let ans: &[u8] = br#"{"t":1796724000,"live":[
            {"kind":"codex","state":"working","model":"gpt-x","start":1796720000,"last":1796723990,"tok_min":900,"tok":99,"cost":null},
            {"kind":"claude","state":"idle","model":"claude-opus-5-5","start":1796720000,"last":1796723000,"tok_min":0,"tok":50,"cost":0.5}],
          "unpriced":["gpt-x"],
          "today":[{"kind":"claude","tok":50,"cost":0.5,"sessions":1},{"kind":"codex","tok":99,"cost":null,"sessions":1,"unpriced":["gpt-x","gpt-y"]}],
          "limits":[],"spark":[]}"#;
        let render = |v: &View, host: &str, w: usize, h: usize| -> (Screen, String) {
            let mut s = Screen::default();
            s.resize(w, h);
            v.draw(&Ctx::DEFAULT, &mut s, host, true, Some(true), &Zoom::default());
            let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
            (s, all)
        };
        let mut v = View::default();
        v.on_agents(ans, 0);
        assert_eq!(v.rows[0].unpriced.as_deref(), Some("gpt-x"));
        assert_eq!(v.rows[1].unpriced, None);
        let (s, all) = render(&v, "box", 160, 12);
        // the codex row: "-?" ending the cost column, the "?" dim
        let r3 = row(&s, 3);
        let q = r3.find("-?").unwrap_or_else(|| panic!("{all}"));
        assert_eq!(s.back[3 * s.w + q + 1].st, Style::DIM);
        assert!(!row(&s, 4).contains('?'), "{all}");
        let codex = (0..s.h).map(|y| row(&s, y)).find(|l| l.starts_with("codex ") && l.contains(" total ")).unwrap();
        assert!(codex.contains(" output        -?  1 sessions"), "{all}");
        assert_eq!(row(&s, 10).trim_end(), "no price for gpt-x +1 more: add them to prices.toml (bedside prices)", "{all}");
        assert!(row(&s, 11).starts_with("a back"), "{all}");
        // one model: named alone
        let one = String::from_utf8(ans.to_vec()).unwrap().replace(r#","gpt-y""#, "");
        v.on_agents(one.as_bytes(), 0);
        let (s, all) = render(&v, "box", 160, 12);
        assert_eq!(row(&s, 10).trim_end(), "no price for gpt-x: add it to prices.toml (bedside prices)", "{all}");
        // an older daemon: no marker, no hint
        let old = one.replace(r#""unpriced":["gpt-x"],"#, "").replace(r#","unpriced":["gpt-x"]"#, "");
        assert!(!old.contains("unpriced"), "{old}");
        v.on_agents(old.as_bytes(), 0);
        let (_, all) = render(&v, "box", 160, 12);
        assert!(!all.contains('?') && !all.contains("no price"), "{all}");
        // fleet: one new host, one old; the lists merge per kind
        let other: &[u8] = br#"{"t":1796724000,"live":[],"unpriced":[],
          "today":[{"kind":"codex","tok":1,"cost":null,"sessions":0,"unpriced":["gpt-z","gpt-x"]}],"limits":[],"spark":[]}"#;
        let mut f = View::default();
        f.set_fleet_raw(&[("mac".into(), ans), ("old".into(), old.as_bytes()), ("gpu".into(), other)], 0);
        let codex = f.today.iter().find(|t| t.kind == "codex").unwrap();
        assert_eq!(codex.unpriced, ["gpt-x", "gpt-y", "gpt-z"]);
        assert_eq!(f.rows.iter().filter(|r| r.unpriced.is_some()).count(), 1, "only the new host's row");
        let (s, all) = render(&f, "fleet", 200, 12);
        assert!(all.contains("no price for gpt-x +2 more"), "{all}");
        assert!(row(&s, 11).contains("1-9 open a host"), "{all}");
        // tiny windows: no hint, nothing drawn outside
        for (w, h) in [(20, 3), (40, 7), (60, 8), (5, 30)] {
            let (s, _) = render(&f, "fleet", w, h);
            assert_eq!(s.clipped, 0, "{w}x{h}");
        }
        // review of #103: 8 rows, two priced sessions, one unpriced total, no
        // limits: taking a line for the hint would push the total off, so
        // the full layout shows the total (marked) and no blank hint line
        let tight: &[u8] = br#"{"t":1796724000,"live":[
            {"kind":"claude","state":"working","model":"claude-opus-5-5","start":1796720000,"last":1796723990,"tok_min":9,"tok":50,"cost":0.5},
            {"kind":"claude","state":"idle","model":"claude-opus-5-5","start":1796720000,"last":1796723000,"tok_min":0,"tok":50,"cost":0.5}],
          "unpriced":[],
          "today":[{"kind":"codex","tok":99,"cost":null,"sessions":1,"unpriced":["gpt-x"]}],
          "limits":[],"spark":[]}"#;
        let mut t = View::default();
        t.on_agents(tight, 0);
        let (s, all) = render(&t, "box", 160, 8);
        assert!(row(&s, 6).starts_with("codex ") && row(&s, 6).contains("-?"), "{all}");
        assert!(!all.contains("no price"), "{all}");
        assert!(row(&s, 7).starts_with("a back"), "{all}");
        // one more row of room: the hint fits with the total
        let (s, all) = render(&t, "box", 160, 9);
        assert!(row(&s, 6).starts_with("codex "), "{all}");
        assert_eq!(row(&s, 7).trim_end(), "no price for gpt-x: add it to prices.toml (bedside prices)", "{all}");
        // no unpriced model visible (all priced): no hint line reserved
        let (s, _) = render(&View::default(), "box", 160, 12);
        assert!(!row(&s, 10).contains("no price"));
    }

    #[test]
    fn fleet_merges_hosts_with_a_host_column_summed_totals_and_scrolls() {
        let other: &[u8] = br#"{"t":1796724005,"kinds":["claude"],
          "live":[{"kind":"claude","state":"idle","model":"claude-sonnet-5-5","repo":"/w/other","start":1796723000,"last":1796723500,"tok_min":0,"in":5,"out":7,"cache_r":100,"cache_w":3,"tok":115,"cost":0.25}],
          "today":[{"kind":"claude","in":10,"out":20,"cache_r":30,"cache_w":40,"tok":100,"cost":1.5,"sessions":2}],
          "limits":[{"kind":"codex","name":"5h","used_pct":40.0}],
          "spark":[1,2,3]}"#;
        let mut v = View::default();
        v.set_fleet_raw(&[("mac".into(), ANSWER), ("gpu-box".into(), other), ("dead".into(), b"not json")], 0);
        assert_eq!((v.rows.len(), v.hosts), (3, 2));
        assert_eq!(v.today.len(), 1);
        let t = &v.today[0];
        // claude today: in 1 + 10, cache_w 4 + 40 -> input 55; cached 3 + 30
        assert_eq!((t.tok, t.inp, t.cached, t.out, t.sessions), (110.0, 55.0, 33.0, 22.0, 3.0));
        assert_eq!(t.cost, Some(2.0));
        assert_eq!(v.limits, vec![("codex 5h".to_string(), 91.0)], "highest use wins");
        assert_eq!(v.spark.len(), 10);
        assert_eq!(&v.spark[7..], &[161.0, 322.0, 643.0], "summed on the newest minute");
        let mut s = Screen::default();
        s.resize(200, 12);
        v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), &Zoom::default());
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(row(&s, 1).contains("sessions 3 · working 1 · 2 hosts"), "{all}");
        assert!(row(&s, 2).starts_with("host"), "{all}");
        assert!(row(&s, 2).contains("input") && row(&s, 2).contains("cached") && row(&s, 2).contains("output") && row(&s, 2).contains("total"), "{all}");
        assert!(row(&s, 3).starts_with("mac"), "{all}");
        assert!(all.contains("gpu-box claude") && all.contains("other"), "{all}");
        assert!(row(&s, 11).contains("1-9 open a host"), "{all}");
        // 3 sessions, 2 rows of room: no room for the totals beside them,
        // so their 3 lines (rule, claude, limits) follow the sessions in the
        // list that scrolls, instead of being dropped
        s.resize(200, 6);
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), &Zoom::default());
        assert!(row(&s, 1).contains("▼ 4 more"), "{}", row(&s, 1));
        assert!(v.scroll.nav(super::super::Nav::End));
        assert!(!v.scroll.nav(super::super::Nav::Down));
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), &Zoom::default());
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(row(&s, 1).contains("▲ 4 more"), "{all}");
        assert!(row(&s, 3).starts_with("claude") && row(&s, 4).starts_with("limits"), "{all}");
        // one up: the totals' rule and the first total
        assert!(v.scroll.nav(super::super::Nav::Up));
        s.clear();
        v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), &Zoom::default());
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(row(&s, 3).starts_with("── today") && row(&s, 4).starts_with("claude"), "{all}");
        for w in [1usize, 5, 12, 20, 33, 60, 99, 200] {
            for h in [1usize, 2, 3, 5, 8, 30] {
                let mut s = Screen::default();
                s.resize(w, h);
                v.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), &Zoom::default());
                assert_eq!(s.clipped, 0, "{w}x{h}");
            }
        }
        // nothing answered: loading; nobody tracks agents: says so
        let mut e = View::default();
        e.set_fleet_raw(&[], 0);
        s.clear();
        e.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(true), &Zoom::default());
        assert!(row(&s, 2).contains("loading"));
        s.clear();
        e.draw(&Ctx::DEFAULT, &mut s, "fleet", true, Some(false), &Zoom::default());
        assert!(row(&s, 2).contains("no host of the fleet tracks agents"));
    }

    #[test]
    fn d_cycles_the_period_of_the_totals() {
        let ans = br#"{"t":1796724000,"live":[],"today":[{"kind":"claude","tok":1}],
          "periods":[{"name":"today","kinds":[{"kind":"claude","tok":1}]},{"name":"yesterday","kinds":[]},
                     {"name":"7d","kinds":[{"kind":"claude","tok":7000},{"kind":"codex","tok":5}]},{"name":"30d","kinds":[{"kind":"claude","tok":30000}]}],
          "limits":[],"spark":[]}"#;
        let mut v = View::default();
        v.on_agents(ans, 0);
        let mut s = Screen::default();
        s.resize(120, 12);
        let draw = |v: &View, s: &mut Screen| {
            s.clear();
            v.draw(&Ctx::DEFAULT, s, "box", true, Some(true), &Zoom::default());
            (0..s.h).map(|y| row(s, y) + "\n").collect::<String>()
        };
        assert!(draw(&v, &mut s).contains(" today "));
        assert!(v.on_key(b'd') && v.on_key(b'd'));
        let all = draw(&v, &mut s);
        assert!(all.contains(" last 7 days ") && all.contains("7.0k") && all.contains("codex"), "{all}");
        v.on_key(b'd');
        v.on_key(b'd');
        assert!(draw(&v, &mut s).contains(" today "), "wraps");
        // fleet: periods summed by name across hosts
        let mut f = View::default();
        f.set_fleet_raw(&[("a".into(), ans), ("b".into(), ans)], 0);
        f.period = 3;
        assert!(draw(&f, &mut s).contains("60.0k"));
        // an older daemon: today only, d does nothing harmful
        let mut o = View::default();
        o.on_agents(br#"{"t":1,"live":[],"today":[{"kind":"pi","tok":3}],"limits":[],"spark":[]}"#, 0);
        o.on_key(b'd');
        assert!(draw(&o, &mut s).contains(" today "));
    }

    /// Nothing is written outside the screen at any size, and the states
    /// without data say why.
    #[cfg(feature = "agents")]
    #[test]
    fn every_size_stays_inside_and_states_say_why() {
        let mut v = View::default();
        v.on_agents(ANSWER, 0);
        for w in [1usize, 5, 12, 20, 33, 47, 60, 80, 99, 120, 200] {
            for h in [1usize, 2, 3, 5, 8, 13, 30] {
                let mut s = Screen::default();
                s.resize(w, h);
                v.draw(&Ctx::DEFAULT, &mut s, "a-host-name", true, Some(true), &Zoom::default());
                assert_eq!(s.clipped, 0, "{w}x{h}");
            }
        }
        let mut s = Screen::default();
        s.resize(90, 6);
        View::default().draw(&Ctx::DEFAULT, &mut s, "h", true, Some(false), &Zoom::default());
        assert!(row(&s, 2).contains("agent tracking is off on this host"));
        s.clear();
        View::default().draw(&Ctx::DEFAULT, &mut s, "h", false, None, &Zoom::default());
        assert!(row(&s, 2).contains("need a daemon"));
        s.clear();
        View::default().draw(&Ctx::DEFAULT, &mut s, "h", true, Some(true), &Zoom::default());
        assert!(row(&s, 2).contains("loading"));
    }

    #[test]
    fn totals_rows_show_requests_and_active_hours_where_they_fit() {
        let ans = br#"{"t":1796724000,"live":[],"today":[{"kind":"claude","tok":5600000,"cost":12.5,"sessions":4,"reqs":8200,"active_min":1920}],
          "periods":[{"name":"today","kinds":[{"kind":"claude","tok":5600000,"cost":12.5,"sessions":4,"reqs":8200,"active_min":1920}]},
                     {"name":"7d","kinds":[{"kind":"claude","tok":9000000,"sessions":9,"reqs":12000,"active_min":45},{"kind":"pi","tok":3}]}],
          "limits":[],"spark":[]}"#;
        let mut v = View::default();
        v.on_agents(ans, 0);
        let mut s = Screen::default();
        let draw = |v: &View, s: &mut Screen| {
            s.clear();
            v.draw(&Ctx::DEFAULT, s, "box", true, Some(true), &Zoom::default());
            (0..s.h).map(|y| row(s, y) + "\n").collect::<String>()
        };
        s.resize(140, 12);
        let all = draw(&v, &mut s);
        assert!(all.contains("4 sessions  8.2k reqs · 32h active"), "{all}");
        v.on_key(b'd');
        let all = draw(&v, &mut s);
        // under an hour in minutes; a kind without them (an older daemon) has none
        assert!(all.contains("9 sessions  12.0k reqs · 45m active"), "{all}");
        assert!(all.lines().any(|l| l.starts_with("pi ") && !l.contains("reqs")), "{all}");
        // narrow: the extras go first, whole
        v.on_key(b'd');
        s.resize(110, 12);
        let all = draw(&v, &mut s);
        assert!(all.contains("4 sessions  8.2k reqs") && !all.contains("active"), "{all}");
        s.resize(100, 12);
        let all = draw(&v, &mut s);
        assert!(all.contains("4 sessions") && !all.contains("reqs"), "{all}");
        // fleet: summed across hosts
        let mut f = View::default();
        f.set_fleet_raw(&[("a".into(), ans), ("b".into(), ans)], 0);
        s.resize(140, 12);
        assert!(draw(&f, &mut s).contains("8 sessions  16.4k reqs · 64h active"));
        // with a host whose daemon does not send them: unknown, not a partial sum
        let old = br#"{"t":1796724000,"live":[],"today":[{"kind":"claude","tok":5,"sessions":1}],
          "periods":[{"name":"today","kinds":[{"kind":"claude","tok":5,"sessions":1}]}],"limits":[],"spark":[]}"#;
        f.set_fleet_raw(&[("a".into(), ans), ("old".into(), old)], 0);
        let all = draw(&f, &mut s);
        assert!(all.contains("5 sessions") && !all.contains("reqs") && !all.contains("active"), "{all}");
    }

    #[test]
    fn fresh_in_does_not_overflow_u64() {
        let mut t = Tokens::default();
        t.input = u64::MAX;
        t.cache_write = 1;
        assert_eq!(fresh_in(&t), u64::MAX as f64 + 1.0);

        let ans = br#"{"t":1796724000,"live":[{"kind":"claude","state":"working","in":18446744073709551615,"cache_w":1,"tok":18446744073709551615}]}"#;
        let mut v = View::default();
        v.on_agents(ans, 0);
        assert_eq!(v.rows.len(), 1);
        assert_eq!(v.rows[0].inp, u64::MAX as f64 + 1.0);
    }

    #[test]
    fn mobile_44x42_agents_single_and_fleet_audit() {
        let mut live = Vec::new();
        for i in 0..18usize {
            live.push(format!(
                r#"{{"kind":"{}","pid":{},"state":"{}","model":"{}","session":"s{i}","repo":"/w/repo-{i}","start":1796720000,"last":{},"tok_min":{},"in":50000,"out":12000,"cache_r":900000,"cache_w":10000,"tok":{},"cost":{}}}"#,
                if i % 3 == 0 { "claude" } else if i % 3 == 1 { "codex" } else { "opencode" },
                100 + i,
                if i < 5 { "working" } else { "recent" },
                if i == 0 { "unpriced-model-v9" } else { "claude-opus-5-5" },
                1796723990 - i * 10,
                if i < 5 { (6 - i) * 4200 } else { 0 },
                (i + 1) * 1_200_000,
                if i == 0 { "null".to_string() } else { format!("{:.2}", 1.5 + i as f64) }
            ));
        }
        let ans = format!(
            r#"{{"t":1796724000,"details":true,"kinds":["claude","codex","opencode"],
              "live":[{}],
              "unpriced":["unpriced-model-v9"],
              "today":[
                {{"kind":"claude","in":10900000,"out":2100000,"cache_r":258000000,"cache_w":0,"tok":271000000,"cost":145.0,"sessions":4,"reqs":820,"active_min":190}},
                {{"kind":"codex","in":7100000,"out":1500000,"cache_r":152000000,"cache_w":0,"tok":161000000,"cost":46.13,"sessions":9,"unpriced":["unpriced-model-v9"]}}
              ],
              "limits":[{{"kind":"codex","name":"5h","used_pct":84.0}},{{"kind":"claude","name":"7d","used_pct":42.0}}],
              "spark":[100,400,1200,3200,8400,19600]}}"#,
            live.join(",")
        );
        let mut single = View::default();
        single.on_agents(ans.as_bytes(), 0);
        let mut fleet = View::default();
        fleet.set_fleet_raw(&[("MacBookPro".into(), ans.as_bytes()), ("lin-big-omarchy".into(), ans.as_bytes())], 0);

        for (name, v) in [("single", &single), ("fleet", &fleet)] {
            for (w, h) in [(44, 39), (40, 33), (50, 27), (160, 20)] {
                let mut s = Screen::default();
                s.resize(w, h);
                s.clipped = 0;
                v.draw(&Ctx::DEFAULT, &mut s, if name == "fleet" { "fleet" } else { "MacBookPro" }, true, Some(true), &Zoom::default());
                assert_eq!(s.clipped, 0, "{name} {w}x{h}");
                let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
                // Header rule must never overlap `more` indicator.
                let r1 = row(&s, 1);
                assert!(r1.contains("sessions "), "{name} {w}x{h}:\n{all}");
                if w == 44 && h == 39 {
                    // Totals rows on 44-col phone keep cost (and `?`), sessions, and total tokens intact.
                    assert!((all.contains("$145") || all.contains("$290")) && all.contains("sess"), "{name} totals missing cost/sess at 44x39:\n{all}");
                    assert!(all.contains("$46.13?") || all.contains("$92.26?"), "{name} unpriced marker missing:\n{all}");
                    assert!(all.contains("tok/min"), "{name} tok/min column must fit at 44 cols:\n{all}");
                    assert!(all.contains("no price: unpriced-model-v9"), "{name} compact unpriced hint:\n{all}");
                    // Compact phone footer above touch dock omits mid-word clipping.
                    let foot = row(&s, s.h - 1);
                    assert!(!foot.trim_end().ends_with('·'), "{name} dangling separator in footer: {foot:?}");
                    assert!(foot.contains("d period"), "{name} footer missing d period: {foot:?}");
                }
            }
        }
    }
}

//! The collector (`[collector]`, #134; docs/COLLECTOR.md): a daemon that
//! pulls other hosts' history over the ordinary protocol and keeps a copy
//! in its own store, so that a host's history outlives the host being
//! down, switched off or wiped.
//!
//! Every `every` seconds a round pulls each host, at most `concurrency`
//! at once, one connection per host: it reads the info and the directory,
//! takes the host's clock from its live sample, and asks for the
//! 1-minute and 15-minute buckets that ended since the last round (the
//! `state` file keeps where each tier got to). After an outage it catches
//! up oldest first, at most `catchup` of 1-minute history (15 times that
//! of the 15-minute tier) per host and round, one chunk's span per
//! request, with `pause_ms` between requests. The buckets go into rollup
//! chunks under `<dir>/<host>/` in the store's own format. After each
//! round the retention of every host and the `budget` of all of them
//! together are enforced.
pub mod copy;

use crate::budget::{self, Cat, DataFile};
use crate::config::{CollectorHost, Config};
use crate::store::{self, Tier};
use crate::{elog, sys};
use bedside_client::{Client, ConnError};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// The longest a request may go without a byte of its answer.
const REQ_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest a request may take in all, while its answer keeps arriving.
const REQ_LIMIT: Duration = Duration::from_secs(600);
/// The longest wait for a host's first sample. A daemon sends its newest
/// one at once, so only one that has just started has none, whatever
/// interval it reports.
const FIRST_SAMPLE_SECS: u64 = if cfg!(test) { 1 } else { 60 };
/// How far a host's clock may be from this machine's (seconds, besides the
/// age its newest sample may have).
const MAX_SKEW: i64 = 300;
/// A host that keeps failing is tried at least this often (seconds), or
/// every round when rounds are further apart.
const MAX_BACKOFF: i64 = 3600;
/// Connecting (and the handshake) may take this long.
const CONNECT_MS: u64 = 10_000;
/// The `R` size of one request at most (the daemon's limit is 16 MiB).
const MAX_ANSWER: u64 = 8 << 20;
/// The series asked for when looking for where a host's history starts.
const PROBE: [&str; 2] = ["cpu", "mem.total"];

/// How to reach a host.
#[derive(Clone, Debug, PartialEq)]
pub enum Via {
    /// TCP (with its token, the `[hosts]` entry's)
    /// or a local socket path
    Addr { addr: String, token: String },
    /// `ssh HOST bedside connect --stdio`
    Ssh {
        host: String,
        /// Remote login shell (`None`: auto-detect POSIX / Windows cmd / PowerShell).
        shell: Option<bedside_client::transport::SshShell>,
        /// Explicit remote `bedside` binary path (empty: search default locations).
        bin: String,
    },
}

/// One host the collector pulls.
#[derive(Clone, Debug)]
pub struct Target {
    pub name: String,
    pub via: Via,
    /// seconds of each tier kept (0: not pulled)
    pub m1_retention: i64,
    pub m15_retention: i64,
    /// Optional physical-machine group name from `[hosts]` (`machine = "..."`)
    /// for multi-boot siblings. Completely separate from `State::machine` (the
    /// daemon's `machine_id` used for copy safety).
    pub machine_group: String,
    /// Manually disconnected in `[hosts]` (`disconnected = true`): never dialed.
    pub disconnected: bool,
}

/// The collector's settings and hosts, from the config.
#[derive(Clone, Debug)]
pub struct Opts {
    pub dir: PathBuf,
    pub targets: Vec<Target>,
    pub every: i64,
    pub concurrency: usize,
    pub budget: Option<u64>,
    pub catchup: i64,
    pub pause_ms: u32,
    /// retention of a copy whose host is no longer configured
    pub m1_retention: i64,
    pub m15_retention: i64,
    /// how far a host's clock may be off (seconds)
    pub max_skew: i64,
}

impl Opts {
    pub fn from_config(cfg: &Config) -> Opts {
        let c = &cfg.collector;
        Opts {
            dir: cfg.collector_dir(),
            targets: targets(cfg),
            every: c.every,
            concurrency: c.concurrency.max(1) as usize,
            budget: c.budget,
            catchup: c.catchup,
            pause_ms: c.pause_ms,
            m1_retention: c.m1_retention,
            m15_retention: c.m15_retention,
            max_skew: MAX_SKEW,
        }
    }
}

/// The hosts to pull: the `hosts` list (else every `[hosts]` entry and
/// every `[collector.host.NAME]` section), each reached as its
/// `[collector.host.NAME]` says, else as its `[hosts]` entry, else by its
/// name as an address. This daemon itself is left out: its own socket,
/// and a TCP address of this machine on a port it listens on. Of two names
/// that differ only in letter case the second is left out, as their copies
/// would be one directory on a volume that ignores case.
pub fn targets(cfg: &Config) -> Vec<Target> {
    let c = &cfg.collector;
    let mut names: Vec<String> = c.hosts.clone();
    if names.is_empty() {
        names.extend(cfg.hosts.iter().map(|h| h.name.clone()));
        names.extend(c.per_host.iter().map(|h| h.name.clone()));
    }
    let mut out: Vec<Target> = Vec::new();
    for name in names {
        if let Some(t) = out.iter().find(|t| t.name.eq_ignore_ascii_case(&name)) {
            if t.name != name {
                elog!("collector: {name} is not pulled: its name differs from {} only in letter case; rename one", t.name);
            }
            continue;
        }
        let over: Option<&CollectorHost> = c.per_host.iter().find(|h| h.name == name);
        let entry = cfg.hosts.iter().find(|h| h.name == name);
        let via = match over {
            Some(o) if !o.ssh.is_empty() => Via::Ssh { host: o.ssh.clone(), shell: o.ssh_shell, bin: o.ssh_bin.clone() },
            // a token left out is the [hosts] entry's
            Some(o) if !o.addr.is_empty() => {
                let token = if o.token.is_empty() { entry.map(|h| h.token.clone()).unwrap_or_default() } else { o.token.clone() };
                Via::Addr { addr: o.addr.clone(), token }
            }
            _ => match entry {
                Some(h) => Via::Addr { addr: h.addr.clone(), token: over.filter(|o| !o.token.is_empty()).map_or(h.token.clone(), |o| o.token.clone()) },
                None => Via::Addr { addr: name.clone(), token: over.map(|o| o.token.clone()).unwrap_or_default() },
            },
        };
        if let Via::Addr { addr, .. } = &via
            && is_own(cfg, addr)
        {
            continue;
        }
        out.push(Target {
            name,
            via,
            m1_retention: over.and_then(|o| o.m1_retention).unwrap_or(c.m1_retention),
            m15_retention: over.and_then(|o| o.m15_retention).unwrap_or(c.m15_retention),
            machine_group: entry.map(|h| h.machine.clone()).or_else(|| over.map(|o| o.host_machine.clone())).unwrap_or_default(),
            disconnected: entry.map(|h| h.disconnected).or_else(|| over.map(|o| o.host_disconnected)).unwrap_or(false),
        });
    }
    out
}

/// `addr` is this daemon: its socket, or an address of this machine on a
/// port of its `[api] listen`.
fn is_own(cfg: &Config, addr: &str) -> bool {
    let path = addr.strip_prefix("unix:").unwrap_or(addr);
    if path == cfg.socket.strip_prefix("unix:").unwrap_or(&cfg.socket) {
        return true;
    }
    if path != addr || sys::is_socket_path(addr) || !sys::is_local_addr(addr) {
        return false;
    }
    let port = |a: &str| crate::proto::split_host_port(a, crate::proto::PORT_DEFAULT).1;
    cfg.listen.iter().any(|l| port(l) == port(addr))
}

/// Start the collector's thread when `[collector]` turns it on. It stops
/// with the daemon (`daemon::stopping`).
pub fn start(cfg: &Config) {
    if !cfg.collector.on() {
        return;
    }
    let opts = Opts::from_config(cfg);
    if opts.targets.is_empty() {
        elog!("collector: no hosts to pull (every [hosts] entry is this machine, or none is configured)");
        return;
    }
    elog!("collector: {} host(s) every {}, {} at once, into {}", opts.targets.len(), crate::textfmt::span(opts.every), opts.concurrency, opts.dir.display());
    let r = std::thread::Builder::new().name("collector".into()).spawn(move || run(&opts, crate::daemon::stopping));
    if let Err(e) = r {
        elog!("collector: cannot start its thread: {e}");
    }
}

/// Rounds until `stop` says so.
pub fn run(opts: &Opts, stop: fn() -> bool) {
    let rounds = Rounds::default();
    let mut first = true;
    let (mut over, mut doubted) = (false, false);
    while !stop() {
        let t0 = sys::mono_ns();
        let res = rounds.round(opts, stop);
        let ok: Vec<&Pulled> = res.iter().filter_map(|r| r.as_ref().ok()).collect();
        let behind = ok.iter().filter(|p| p.behind).count();
        // the first round, and rounds that catch up, say what they did
        if first || behind > 0 {
            let secs = sys::mono_ns().saturating_sub(t0) as f64 / 1e9;
            elog!(
                "collector: {} of {} host(s) pulled in {secs:.1}s: {} series, {} requests, {}{}",
                ok.len(),
                res.len(),
                ok.iter().map(|p| p.series).sum::<usize>(),
                ok.iter().map(|p| p.requests).sum::<u64>(),
                crate::textfmt::human_bytes(ok.iter().map(|p| p.bytes).sum::<u64>() as f64),
                if behind > 0 { format!("; {behind} still catching up") } else { String::new() }
            );
        }
        first = false;
        let now = sys::now();
        let e = enforce(opts, now);
        if e.files > 0 {
            elog!("collector: removed {} file(s) ({}) past retention or the budget", e.files, crate::textfmt::human_bytes(e.bytes as f64));
        }
        if e.doubted > 0 && !doubted {
            elog!("collector: nothing was stored for {} days before now: keeping old copies until a day of history is stored", e.doubted / 86400);
        }
        doubted = e.doubted > 0;
        // once, until the budget is met again
        if e.over > 0 && !over {
            elog!(
                "collector: the copies are {} over the budget of {}: the newest file of each host's tier is kept; raise the budget, shorten the retention or pull fewer hosts",
                crate::textfmt::human_bytes(e.over as f64),
                crate::textfmt::human_bytes(opts.budget.unwrap_or(0) as f64)
            );
        }
        over = e.over > 0;
        while !stop() && sys::mono_ns().saturating_sub(t0) < opts.every as u64 * 1_000_000_000 {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

/// What one host's pull did.
#[derive(Debug, Default, Clone)]
pub struct Pulled {
    pub requests: u64,
    /// answer bytes (the `R` size of what came)
    pub bytes: u64,
    /// series pulled
    pub series: usize,
    /// buckets with data stored
    pub buckets: u64,
    /// some tier is still behind (catch-up continues next round)
    pub behind: bool,
}

/// What the rounds remember of the hosts while the daemon runs.
#[derive(Default)]
pub struct Rounds {
    hosts: Mutex<HashMap<String, Health>>,
    /// Per non-empty `machine_group` (with >= 2 members): name of the sibling
    /// that was last successfully pulled. Cleared when that sibling fails.
    active_sibling: Mutex<HashMap<String, String>>,
}

/// How a host's last attempts went.
#[derive(Clone, Debug, Default)]
struct Health {
    /// the last error written to the log ("" after a pull that worked)
    err: String,
    /// failed attempts in a row
    fails: u32,
    /// the last attempt (`sys::mono_ns`)
    tried_ns: u64,
}

/// One schedulable unit in a round: either a standalone target or an entire
/// multi-boot `machine_group` (>= 2 targets sharing a non-empty `machine`
/// key). Keeping a multi-boot group in one unit avoids concurrent races
/// between siblings while independent hosts and groups still run in parallel.
enum WorkItem {
    Single(usize),
    MultiBoot { group: String, members: Vec<usize> },
}

/// How long after the last attempt a host is tried again when `fails`
/// attempts in a row have failed: the next round after the first, then
/// twice as long each time, up to [`MAX_BACKOFF`].
fn backoff(every: i64, fails: u32) -> i64 {
    if fails < 2 {
        return 0;
    }
    every.saturating_mul(1i64 << (fails - 1).min(20)).min(MAX_BACKOFF.max(every))
}

impl Rounds {
    /// Partition targets into standalone targets and multi-boot groups (>= 2
    /// targets sharing a non-empty `machine_group`), preserving config order.
    fn work_items(targets: &[Target]) -> Vec<WorkItem> {
        let mut group_counts: HashMap<&str, usize> = HashMap::new();
        for t in targets {
            if !t.machine_group.is_empty() {
                *group_counts.entry(t.machine_group.as_str()).or_insert(0) += 1;
            }
        }
        let mut work: Vec<WorkItem> = Vec::new();
        let mut group_slot: HashMap<&str, usize> = HashMap::new();
        for (i, t) in targets.iter().enumerate() {
            if !t.machine_group.is_empty() && group_counts.get(t.machine_group.as_str()).copied().unwrap_or(0) >= 2 {
                if let Some(&slot) = group_slot.get(t.machine_group.as_str()) {
                    if let WorkItem::MultiBoot { members, .. } = &mut work[slot] {
                        members.push(i);
                    }
                } else {
                    let slot = work.len();
                    group_slot.insert(t.machine_group.as_str(), slot);
                    work.push(WorkItem::MultiBoot { group: t.machine_group.clone(), members: vec![i] });
                }
            } else {
                work.push(WorkItem::Single(i));
            }
        }
        work
    }

    /// One round: every target that is due, at most `concurrency` at once.
    pub fn round(&self, opts: &Opts, stop: fn() -> bool) -> Vec<Result<Pulled, String>> {
        let work = Self::work_items(&opts.targets);
        let next = AtomicUsize::new(0);
        let results: Mutex<Vec<Option<Result<Pulled, String>>>> = Mutex::new(vec![None; opts.targets.len()]);
        let workers = opts.concurrency.min(work.len()).max(1);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    loop {
                        let wi = next.fetch_add(1, Ordering::Relaxed);
                        if wi >= work.len() || stop() {
                            break;
                        }
                        match &work[wi] {
                            &WorkItem::Single(i) => {
                                let r = self.host(opts, &opts.targets[i], stop);
                                if let Ok(mut v) = results.lock() {
                                    v[i] = Some(r);
                                }
                            }
                            WorkItem::MultiBoot { group, members } => {
                                let group_res = self.pull_group(opts, group, members, stop);
                                if let Ok(mut v) = results.lock() {
                                    for (i, r) in group_res {
                                        v[i] = Some(r);
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
        results.into_inner().unwrap_or_default().into_iter().map(|r| r.unwrap_or_else(|| Err("not pulled (stopping)".into()))).collect()
    }

    fn load_health(&self, opts: &Opts, t: &Target) -> Health {
        let lock = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        // (the last run's error is in the state file: not news either)
        lock.get(&t.name).cloned().unwrap_or_else(|| Health { err: State::load(&host_dir(opts, t)).err, ..Health::default() })
    }

    fn is_due(opts: &Opts, h: &Health, now: u64) -> bool {
        // half a round of slack: rounds do not start to the second
        let since = (now.saturating_sub(h.tried_ns) / 1_000_000_000) as i64 + opts.every / 2;
        since >= backoff(opts.every, h.fails)
    }

    fn record_outcome(&self, opts: &Opts, t: &Target, mut h: Health, tried_ns: u64, r: &Result<Pulled, String>) {
        h.tried_ns = tried_ns;
        record(opts, t, r);
        match r {
            Ok(_) => {
                h.fails = 0;
                h.err.clear();
            }
            Err(e) => {
                h.fails = h.fails.saturating_add(1);
                // said once per change, not every round
                if h.err != *e {
                    elog!("collector: {}: {e}", t.name);
                    h.err = e.clone();
                }
            }
        }
        let mut lock = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        lock.insert(t.name.clone(), h);
    }

    fn clear_standby_backoff(&self, name: &str) {
        let mut lock = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = lock.get_mut(name) {
            h.fails = 0;
        }
    }

    /// Pull one standalone host if it is due and not disconnected, and note how it went.
    fn host(&self, opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, String> {
        if t.disconnected {
            return Err("disconnected".into());
        }
        let h = self.load_health(opts, t);
        let now = sys::mono_ns();
        if !Self::is_due(opts, &h, now) {
            return Err(h.err);
        }
        let r = pull_host(opts, t, stop);
        self.record_outcome(opts, t, h, now, &r);
        r
    }

    /// Pull one multi-boot `machine_group` (`members.len() >= 2`).
    ///
    /// - `disconnected` members are never dialed.
    /// - When a sibling was live in the previous round, try it first; if it
    ///   succeeds, skip every other sibling (0 dials, no error or log spam).
    /// - If the active sibling fails to connect, immediately probe all other
    ///   non-disconnected siblings in this round (bypassing prior backoff) so
    ///   OS switches fail over without missing a round.
    /// - If a sibling answers the handshake (`connected == true`) and then
    ///   fails (e.g. `machine_id` copy-safety mismatch, clock skew, tier error),
    ///   record and surface its error immediately without hiding it as standby.
    fn pull_group(&self, opts: &Opts, group: &str, members: &[usize], stop: fn() -> bool) -> Vec<(usize, Result<Pulled, String>)> {
        let mut out: Vec<(usize, Result<Pulled, String>)> = Vec::with_capacity(members.len());
        let mut eligible: Vec<usize> = Vec::with_capacity(members.len());
        for &idx in members {
            if opts.targets[idx].disconnected {
                out.push((idx, Err("disconnected".into())));
            } else {
                eligible.push(idx);
            }
        }
        if eligible.is_empty() {
            self.active_sibling.lock().unwrap_or_else(|e| e.into_inner()).remove(group);
            return out;
        }

        let prev_active = self.active_sibling.lock().unwrap_or_else(|e| e.into_inner()).get(group).cloned();
        let active_pos = prev_active.as_deref().and_then(|name| eligible.iter().position(|&idx| opts.targets[idx].name == name));

        // Probe order:
        // - Known active sibling first; on failover probe remaining siblings immediately.
        // - On cold start, try the most recently pulled sibling from disk first
        //   (config order tie-break) so even round 1 after restart hits the live OS first.
        let (probe_order, is_failover_after_first) = if let Some(pos) = active_pos {
            let mut order = Vec::with_capacity(eligible.len());
            order.push(eligible[pos]);
            for (k, &idx) in eligible.iter().enumerate() {
                if k != pos {
                    order.push(idx);
                }
            }
            (order, true)
        } else {
            let mut ranked: Vec<(usize, i64, usize)> =
                eligible.iter().enumerate().map(|(pos, &idx)| (idx, State::load(&host_dir(opts, &opts.targets[idx])).ok, pos)).collect();
            ranked.sort_by_key(|&(_, ok, pos)| (std::cmp::Reverse(ok), pos));
            (ranked.into_iter().map(|(idx, _, _)| idx).collect(), false)
        };

        let mut new_active: Option<String> = None;
        let mut live_err_host: Option<String> = None;
        let mut stopped = false;
        let mut deferred_connect_fails: Vec<(usize, Health, u64, String)> = Vec::new();
        let mut backoff_skips: Vec<(usize, String)> = Vec::new();

        for (step, &idx) in probe_order.iter().enumerate() {
            if stop() {
                stopped = true;
                out.push((idx, Err("not pulled (stopping)".into())));
                continue;
            }
            if let Some(ref active) = new_active {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({active})"))));
                continue;
            }
            if let Some(ref live) = live_err_host {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({live})"))));
                continue;
            }

            let t = &opts.targets[idx];
            let h = self.load_health(opts, t);
            let now = sys::mono_ns();
            let bypass_backoff = is_failover_after_first && step > 0;
            if !bypass_backoff && !Self::is_due(opts, &h, now) {
                if is_failover_after_first && step == 0 {
                    // The known booted sibling is in backoff for a post-connect error
                    // (not unreachable): keep remaining siblings paused in standby
                    // until it is due again rather than dialing offline OSes.
                    live_err_host = Some(t.name.clone());
                    out.push((idx, Err(h.err)));
                } else {
                    backoff_skips.push((idx, h.err));
                }
                continue;
            }

            match pull_host_inner(opts, t, stop) {
                Ok(pulled) => {
                    let ok_res = Ok(pulled);
                    self.record_outcome(opts, t, h, now, &ok_res);
                    new_active = Some(t.name.clone());
                    out.push((idx, ok_res));
                }
                Err(pe) if pe.connected => {
                    let err_res = Err(pe.msg);
                    self.record_outcome(opts, t, h, now, &err_res);
                    live_err_host = Some(t.name.clone());
                    out.push((idx, err_res));
                }
                Err(pe) => {
                    if stop() {
                        stopped = true;
                    }
                    deferred_connect_fails.push((idx, h, now, pe.msg));
                }
            }
        }

        if let Some(active) = new_active {
            self.active_sibling.lock().unwrap_or_else(|e| e.into_inner()).insert(group.to_string(), active.clone());
            for (idx, _, _, _) in deferred_connect_fails {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({active})"))));
            }
            for (idx, _) in backoff_skips {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({active})"))));
            }
        } else if let Some(live) = live_err_host {
            // Keep `live` as the active sibling while it is the booted OS (even when
            // failing post-connect or backing off) so offline siblings stay quiet standby.
            self.active_sibling.lock().unwrap_or_else(|e| e.into_inner()).insert(group.to_string(), live.clone());
            for (idx, _, _, _) in deferred_connect_fails {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({live})"))));
            }
            for (idx, _) in backoff_skips {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({live})"))));
            }
        } else if stopped {
            // Shutdown cut probing/failover short: do not pollute deferred siblings'
            // state files or logs with unfinished connect failures.
            for (idx, _, _, _) in deferred_connect_fails {
                out.push((idx, Err("not pulled (stopping)".into())));
            }
            for (idx, err) in backoff_skips {
                out.push((idx, Err(err)));
            }
        } else {
            self.active_sibling.lock().unwrap_or_else(|e| e.into_inner()).remove(group);
            for (idx, h, tried_ns, msg) in deferred_connect_fails {
                let err_res = Err(msg);
                self.record_outcome(opts, &opts.targets[idx], h, tried_ns, &err_res);
                out.push((idx, err_res));
            }
            for (idx, err) in backoff_skips {
                out.push((idx, Err(err)));
            }
        }

        out
    }
}

fn host_dir(opts: &Opts, t: &Target) -> PathBuf {
    opts.dir.join(copy::dir_name(&t.name))
}

/// A host's `state` file: where each tier's pull got to and how the last
/// attempt went.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    /// the next bucket to pull of the 1-minute and 15-minute tiers (0:
    /// never pulled)
    pub next: [i64; 2],
    /// the next timestamp to pull of recorded top-process snapshots (0: never pulled)
    pub next_top: i64,
    /// the last successful pull and the last attempt (Unix seconds)
    pub ok: i64,
    pub tried: i64,
    /// the last attempt's error ("" when it worked)
    pub err: String,
    /// the name the host reports
    pub host: String,
    /// the machine the copy is of: the `machine_id` of its info ("" until a
    /// pull that had one)
    pub machine: String,
    /// answer bytes pulled in all
    pub bytes: u64,
}

impl State {
    pub fn load(dir: &Path) -> State {
        let text = sys::read_file(dir.join("state"), 1 << 16).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let num = |k: &str| copy::kv(&text, k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        State {
            next: [num("next.1m").max(0), num("next.15m").max(0)],
            next_top: num("next.top").max(0),
            ok: num("ok"),
            tried: num("tried"),
            err: copy::kv(&text, "err").unwrap_or("").to_string(),
            host: copy::kv(&text, "host").unwrap_or("").to_string(),
            machine: copy::kv(&text, "machine").unwrap_or("").to_string(),
            bytes: num("bytes").max(0) as u64,
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        sys::mkdirp(dir)?;
        let mut s = String::new();
        let one_line = |v: &str| v.replace(['\n', '\r'], " ");
        let _ = write!(
            s,
            "next.1m={}\nnext.15m={}\nnext.top={}\nok={}\ntried={}\nerr={}\nhost={}\nmachine={}\nbytes={}\n",
            self.next[0],
            self.next[1],
            self.next_top,
            self.ok,
            self.tried,
            one_line(&self.err),
            one_line(&self.host),
            one_line(&self.machine),
            self.bytes
        );
        sys::write_atomic(dir, "state", s.as_bytes())
    }
}

/// Write down how a pull went.
fn record(opts: &Opts, t: &Target, r: &Result<Pulled, String>) {
    let dir = host_dir(opts, t);
    let mut st = State::load(&dir);
    st.tried = sys::now();
    match r {
        Ok(_) => {
            st.ok = st.tried;
            st.err.clear();
        }
        Err(e) => st.err = e.clone(),
    }
    // a host never reached leaves no directory behind
    if st.ok != 0 || dir.exists() {
        let _ = st.save(&dir);
    }
}

fn connect(t: &Target) -> Result<Client, ConnError> {
    match &t.via {
        Via::Addr { addr, token } => crate::auth::open(addr, token, CONNECT_MS).map(Client::from_conn),
        Via::Ssh { host, shell, bin } => {
            // ssh's own messages would land in the daemon's log every round
            let mut opts = bedside_client::transport::SshOptions::new().connect_timeout(10).quiet_stderr(true);
            opts.shell = *shell;
            opts.binary = (!bin.is_empty()).then(|| bin.clone());
            Client::over_ssh_with(host, &opts)
        }
    }
}

fn why(e: &ConnError) -> String {
    crate::proto::conn_why(e)
}

/// Internal error from [`pull_host_inner`], distinguishing an unreachable host
/// (`connected == false`) from an error after the daemon answered the handshake
/// (`connected == true`, e.g. `machine_id` copy-safety mismatch or clock skew).
struct PullErr {
    msg: String,
    connected: bool,
}

/// Pull one host: everything that ended since its last pull, at most the
/// catch-up of each tier. What a tier got before an error stays, and the
/// other tier is pulled all the same.
pub fn pull_host(opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, String> {
    pull_host_inner(opts, t, stop).map_err(|e| e.msg)
}

fn pull_host_inner(opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, PullErr> {
    let dir = host_dir(opts, t);
    let mut st = State::load(&dir);
    let c = connect(t).map_err(|e| PullErr { msg: why(&e), connected: false })?;
    pull_connected(opts, t, &dir, &mut st, c, stop).map_err(|msg| PullErr { msg, connected: true })
}

fn pull_connected(opts: &Opts, t: &Target, dir: &Path, st: &mut State, mut c: Client, stop: fn() -> bool) -> Result<Pulled, String> {
    c.set_timeout(Some(REQ_TIMEOUT));
    let mut b = Vec::with_capacity(8);
    crate::proto::empty_frame(&mut b, crate::proto::req::INFO);
    let info_raw = c.request(&b, crate::proto::resp::INFO).map_err(|e| why(&e))?;
    // A local or stdio peer reports live slot diagnostics (including PIDs).
    // Never cache them or rewrite the copy just because the caller changed.
    let info_raw: Vec<u8> = info_raw
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| !line.starts_with(b"clients=") && !line.starts_with(b"clients.full="))
        .flatten()
        .copied()
        .collect();
    let info = String::from_utf8_lossy(&info_raw).into_owned();
    let proto_v = copy::kv(&info, "proto").unwrap_or("");
    if proto_v != crate::proto::VERSION.to_string() {
        return Err(format!("speaks protocol {proto_v:?}, not {}", crate::proto::VERSION));
    }
    let reported = copy::kv(&info, "host").unwrap_or("").to_string();
    // a name that now leads to another machine: its history does not belong
    // in this copy (a host that gives no id cannot be told apart)
    let machine = copy::kv(&info, "machine_id").unwrap_or("").trim();
    if !machine.is_empty() {
        if !st.machine.is_empty() && st.machine != machine {
            return Err(format!(
                "this is another machine than the one the copy is of (machine_id {machine}, not {}): move {} away to start a new copy, or delete its state file to go on with this one",
                st.machine,
                dir.display()
            ));
        }
        st.machine = machine.to_string();
    }
    let interval = copy::kv(&info, "interval").and_then(|v| v.parse::<f64>().ok()).map_or(1, |v| v.clamp(1.0, 3600.0) as i64);
    let mut sub = c.subscribe().map_err(|e| why(&ConnError::from(e)))?;
    // the host's clock, not ours: a bucket is complete when its time has
    // passed there
    let wait = (2 * interval as u64 + 5).min(FIRST_SAMPLE_SECS);
    let host_now = sub.latest_or_wait(Some(Duration::from_secs(wait))).map_err(|e| why(&e))?.time();
    check_clock(host_now, sys::now(), opts.max_skew.saturating_add(2 * interval))?;
    // (an older daemon may still list the series of removed features)
    let names: Vec<String> = sub.directory().series.iter().map(|(n, _)| n.clone()).filter(|n| !crate::series::removed(n)).collect();
    sys::mkdirp(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if crate::sys::read_file(dir.join("info"), 1 << 20).ok().as_deref() != Some(info_raw.as_slice()) {
        let _ = sys::write_atomic(dir, "info", &info_raw);
    }
    st.host = reported;
    let mut p = Pulled { series: names.len(), ..Pulled::default() };
    let mut scratch = crate::codec::Scratch::new();
    let mut pull_tier = |k: usize, tier: &Tier, ret: i64, catchup: i64| -> Result<(), String> {
        let iv = tier.interval as i64;
        // complete buckets only: the host's last samples of a bucket may
        // come up to an interval or two after it ends
        let done_to = (host_now - 2 * interval - 2).div_euclid(iv) * iv;
        let floor = host_now.saturating_sub(ret).div_euclid(iv) * iv;
        let mut from = st.next[k].max(floor).div_euclid(iv) * iv;
        if st.next[k] == 0 {
            from = probe(&mut sub, floor, done_to, &mut p)?.unwrap_or(done_to);
            st.next[k] = from;
        } else if from > done_to.saturating_add(MAX_SKEW + 2 * interval) {
            // saved while the host's clock was ahead, or a damaged state
            // file: nothing would be pulled until that time. What was
            // really pulled is not known, and pulling it twice is harmless
            from = done_to.saturating_sub(catchup).max(floor).div_euclid(iv) * iv;
            elog!(
                "collector: {}: its {} history was marked as pulled up to {}, which is ahead of its clock; pulling again from {}",
                t.name,
                tier.name,
                sys::fmt_local(st.next[k]),
                sys::fmt_local(from)
            );
            st.next[k] = from;
        }
        let limit = from.saturating_add(catchup);
        while from < done_to && from < limit && !stop() {
            let cstart = tier.chunk_start(from);
            let to = (cstart + tier.chunk_secs as i64).min(done_to).min(limit.div_euclid(iv) * iv).max(from + iv);
            let before = p.bytes;
            pull_span(&mut sub, dir, tier, &names, from, to, opts.pause_ms, &mut scratch, &mut p)?;
            from = to;
            st.next[k] = to;
            st.bytes = st.bytes.saturating_add(p.bytes - before);
            st.save(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        p.behind |= from < done_to;
        Ok(())
    };
    // each tier by itself: one the host cannot answer does not hold up the
    // other
    let mut errs: Vec<String> = Vec::new();
    for (k, (tier, ret, catchup)) in
        [(copy::M1, t.m1_retention, opts.catchup), (copy::M15, t.m15_retention, opts.catchup.saturating_mul(15))].into_iter().enumerate()
    {
        if ret > 0
            && let Err(e) = pull_tier(k, &tier, ret, catchup)
        {
            errs.push(format!("{} history: {e}", tier.name));
        }
    }
    let host_info = crate::proto::info::Info::parse(info.as_bytes());
    if host_info.serves_marks() && !stop() {
        let keep_ret = t.m1_retention.max(t.m15_retention);
        if keep_ret > 0 {
            let floor = host_now.saturating_sub(keep_ret.max(86400));
            let mut f = Vec::with_capacity(21);
            crate::proto::marks::request_frame(&mut f, floor, host_now.saturating_add(60));
            match sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).request(&f, crate::proto::resp::MARKS) {
                Ok(raw) => {
                    p.requests += 1;
                    p.bytes = p.bytes.saturating_add(raw.len() as u64);
                    match crate::proto::marks::parse(&raw) {
                        Ok(got) => {
                            if let Err(e) = crate::marks::merge_to_dir(dir, &got.marks, floor) {
                                errs.push(format!("marks: {e}"));
                            }
                        }
                        Err(e) => errs.push(format!("marks: {e}")),
                    }
                }
                Err(e) => errs.push(format!("marks: {e}")),
            }
        }
    }
    if host_info.serves_top_procs() && !stop() {
        let top_ret = t.m1_retention.min(30 * 86400);
        if top_ret > 0 {
            let floor = host_now.saturating_sub(top_ret);
            let mut from = if st.next_top > 0 && st.next_top <= host_now.saturating_add(MAX_SKEW + 2 * interval) {
                st.next_top.max(floor)
            } else {
                // Start an uninitialized cursor at the retention floor so full
                // history is backfilled across rounds, bounded per round by catchup.
                floor
            };
            let limit = from.saturating_add(opts.catchup).min(host_now);
            let top_dir = dir.join(crate::top_procs::DIR);
            // Pull in 4 h windows: at the minimum supported `[top_procs] every = "10s"`,
            // 4 h is at most 1,440 snapshots, safely below MAX_SNAPSHOTS (2,048) with
            // zero downsampling loss.
            const TOP_SPAN: i64 = 4 * 3600;
            while from < limit && !stop() {
                let to = from.saturating_add(TOP_SPAN).min(limit);
                let mut f = Vec::with_capacity(21);
                crate::proto::top_procs::request_frame(&mut f, from, to);
                match sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).request(&f, crate::proto::resp::TOP_PROCS) {
                    Ok(raw) => {
                        p.requests += 1;
                        p.bytes = p.bytes.saturating_add(raw.len() as u64);
                        match crate::proto::top_procs::parse(&raw) {
                            Ok(got) => match crate::top_procs::merge_snapshots(&top_dir, &got.snapshots) {
                                Ok(()) => {
                                    from = to;
                                    st.next_top = to;
                                }
                                Err(e) => {
                                    errs.push(format!("top_procs: {e}"));
                                    break;
                                }
                            },
                            Err(e) => {
                                errs.push(format!("top_procs: {e}"));
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        errs.push(format!("top_procs: {e}"));
                        break;
                    }
                }
            }
        }
    }
    st.save(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if errs.is_empty() { Ok(p) } else { Err(errs.join("; ")) }
}

/// Refuse a host whose clock is over `max` seconds from ours: its buckets
/// would go into the copy at the wrong times, and once its clock is set
/// right nothing would be pulled until the time it had reached.
fn check_clock(host: i64, ours: i64, max: i64) -> Result<(), String> {
    let off = i64::try_from(host.abs_diff(ours)).unwrap_or(i64::MAX);
    if off <= max {
        return Ok(());
    }
    // whole minutes: the same text from round to round
    let by = crate::textfmt::span(off / 60 * 60);
    Err(format!("its clock is {by} {} this machine's: not pulled until they agree", if host > ours { "ahead of" } else { "behind" }))
}

/// Where the host's history starts in `[floor, to)` (aligned to the
/// 1-minute boundaries), from a day-by-day look at a few series: None
/// when it has none there.
fn probe(sub: &mut bedside_client::Subscription, floor: i64, to: i64, p: &mut Pulled) -> Result<Option<i64>, String> {
    if to <= floor {
        return Ok(None);
    }
    let start = floor.div_euclid(86400) * 86400;
    let f = sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).history(start, to, 86400, &PROBE).map_err(|e| why(&e))?;
    p.requests += 1;
    let first = (0..f.nb as usize).find(|&i| f.series.iter().any(|s| s.buckets.get(i).is_some_and(|b| b.n > 0)));
    Ok(first.map(|i| (start + i as i64 * 86400).max(floor).div_euclid(900) * 900))
}

/// Pull `[from, to)` (within one chunk of `tier`) of every series, in as
/// many requests as the answer size needs, into the copy.
#[allow(clippy::too_many_arguments)]
fn pull_span(
    sub: &mut bedside_client::Subscription,
    dir: &Path,
    tier: &Tier,
    names: &[String],
    from: i64,
    to: i64,
    pause_ms: u32,
    scratch: &mut crate::codec::Scratch,
    p: &mut Pulled,
) -> Result<(), String> {
    let iv = tier.interval as i64;
    let nb = ((to - from) / iv).max(1) as u64;
    let cstart = tier.chunk_start(from);
    let first = ((from - cstart) / iv) as usize;
    let per = (MAX_ANSWER / (16 * nb + 64)).max(1) as usize;
    for batch in names.chunks(per) {
        let f = sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).history(from, to, tier.interval, batch).map_err(|e| why(&e))?;
        p.requests += 1;
        p.bytes += 24 + f.series.iter().map(|s| 6 + s.name.len() as u64 + 16 * s.buckets.len() as u64).sum::<u64>();
        // any other answer would leave a hole for good: the cursor stays
        if f.step != tier.interval || f.start != from || f.nb as u64 != nb || !matches!(f.tier.as_str(), "raw" | "1m" | "15m") {
            return Err(format!(
                "asked for {nb} buckets of {} s from {from}, got {} of {} s from {} (tier {:?})",
                tier.interval, f.nb, f.step, f.start, f.tier
            ));
        }
        // a 1-minute pull answered from the host's 15-minute tier (older
        // than its own 1-minute retention) would put a quarter hour into
        // one minute: the 15-minute pull has it
        if tier.interval >= 900 || f.tier != "15m" {
            let pulled: Vec<store::Pulled> = f
                .series
                .iter()
                .map(|s| store::Pulled {
                    name: s.name.as_str(),
                    scale: s.scale,
                    first,
                    b: &s.buckets[..s.buckets.len().min(nb as usize)],
                    secs: &s.secs[..s.secs.len().min(nb as usize)],
                })
                .collect();
            p.buckets += pulled.iter().map(|x| x.b.iter().filter(|b| b.n > 0).count() as u64).sum::<u64>();
            store::merge_pulled(scratch, dir, tier, cstart, &pulled).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        if pause_ms > 0 {
            std::thread::sleep(Duration::from_millis(pause_ms as u64));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- disk

/// What [`enforce`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Enforced {
    /// files removed, and their size
    pub files: usize,
    pub bytes: u64,
    /// bytes still over the budget: in files that are never deleted, or
    /// could not be
    pub over: u64,
    /// seconds by which the clock is ahead of the time retention went by
    /// (0: it is believed)
    pub doubted: i64,
}

/// Retention of every copy (its host's, or the defaults for a host no
/// longer configured; a tier at 0 is deleted), then the budget over all
/// of them (`budget::plan_cats`): while over it, the oldest file of the host
/// and tier furthest through its retention goes, never the newest file of a
/// host's tier nor one whose span reaches now.
///
/// After a jump of the clock by a week or more retention goes by the time
/// before it, as the store's does ([`store::trusted_now`], here over the
/// hours of all copies): a wrong clock must not empty every copy.
pub fn enforce(opts: &Opts, now: i64) -> Enforced {
    let mut done = Enforced::default();
    let mut cats: Vec<Cat> = Vec::new();
    let mut host_meta: Vec<(PathBuf, i64, i64)> = Vec::new();
    for d in sys::list_dir(&opts.dir) {
        let hdir = opts.dir.join(&d);
        if !hdir.is_dir() {
            continue;
        }
        let t = opts.targets.iter().find(|t| copy::dir_name(&t.name) == d);
        let m1_ret = t.map_or(opts.m1_retention, |t| t.m1_retention);
        let m15_ret = t.map_or(opts.m15_retention, |t| t.m15_retention);
        cats.extend(
            [copy::M1, copy::M15].into_iter().zip([m1_ret, m15_ret]).map(|(tier, retention)| budget::tier_cat(&hdir, &Tier { retention, ..tier }, now)),
        );
        host_meta.push((hdir, m1_ret, m15_ret));
    }
    let trusted = store::trusted_now(&last_hours(&cats, now), now);
    done.doubted = now.saturating_sub(trusted);
    let mut remove = |path: PathBuf, size: u64| {
        let gone = std::fs::remove_file(path).is_ok();
        if gone {
            done.files += 1;
            done.bytes = done.bytes.saturating_add(size);
        }
        gone
    };
    // Add top_procs daily TSVs and marks files to the same retention and budget
    // accounting pass so zero retention removes them and budget covers them.
    for (hdir, m1_ret, m15_ret) in &host_meta {
        let max_ret = (*m1_ret).max(*m15_ret);
        let marks_path = hdir.join(crate::marks::FILE);
        if max_ret <= 0 {
            if let Some(sz) = sys::file_size(&marks_path) {
                let _ = remove(marks_path, sz);
            }
        } else {
            crate::marks::expire_dir(hdir, trusted.saturating_sub(max_ret));
            if let Some(sz) = sys::file_size(&marks_path) {
                cats.push(Cat {
                    dir: hdir.clone(),
                    span: 86400,
                    retention: max_ret,
                    files: vec![DataFile { name: crate::marks::FILE.into(), start: now, end: now + 86400, size: sz, keep: true }],
                });
            }
        }
        let top_ret = (*m1_ret).min(30 * 86400);
        let top_dir = hdir.join(crate::top_procs::DIR);
        let day_files = crate::top_procs::list_day_files(&top_dir);
        if !day_files.is_empty() {
            let last_idx = day_files.len() - 1;
            let files = day_files
                .into_iter()
                .enumerate()
                .map(|(i, (day, name, size))| {
                    let start = day.saturating_mul(86400);
                    let end = start.saturating_add(86400);
                    DataFile { name, start, end, size, keep: i == last_idx || end > now }
                })
                .collect();
            cats.push(Cat { dir: top_dir, span: 86400, retention: top_ret, files });
        }
    }
    for c in &mut cats {
        // a tier kept 0 days is not kept at all
        let old = |f: &DataFile| c.retention <= 0 || f.end <= trusted.saturating_sub(c.retention);
        c.files.retain(|f| !(old(f) && remove(c.dir.join(&f.name), f.size)));
    }
    if let Some(budget) = opts.budget {
        let left = budget::plan_cats(&cats, &[], Some(budget), now, |c, f| {
            let f = &cats[c].files[f];
            remove(cats[c].dir.join(&f.name), f.size)
        });
        done.over = left.saturating_sub(budget);
    }
    done
}

/// The last hours up to `now` the files of `cats` have data for, ascending,
/// at least as many as `store::trusted_now` looks at. The files are read for
/// it, newest first: a week's file can hold a quarter of an hour.
fn last_hours(cats: &[Cat], now: i64) -> Vec<i64> {
    let mut files: Vec<(&Cat, &DataFile)> = cats.iter().flat_map(|c| c.files.iter().map(move |f| (c, f))).filter(|(_, f)| f.start <= now).collect();
    files.sort_by_key(|(_, f)| std::cmp::Reverse((f.end, f.start)));
    let mut hours = std::collections::BTreeSet::new();
    for (c, f) in files {
        if hours.len() >= store::JUMP_HOLDS {
            break;
        }
        if let Ok(data) = store::read_chunk(&c.dir, f.start) {
            hours.extend(store::hours_with_data(&data).into_iter().filter(|&h| h <= now));
        }
    }
    hours.into_iter().collect()
}

/// Disk use of every copy: (host dir name, files, bytes, the state).
pub fn usage(dir: &Path) -> Vec<(String, usize, u64, State)> {
    let mut out = Vec::new();
    for d in sys::list_dir(dir) {
        let hdir = dir.join(&d);
        if !hdir.is_dir() {
            continue;
        }
        let (mut files, mut bytes) = (0usize, 0u64);
        for t in [copy::M1, copy::M15] {
            let tdir = store::tier_dir(&hdir, t.name);
            for s in store::list_chunks(&tdir) {
                files += 1;
                bytes += sys::file_size(tdir.join(store::chunk_name(s))).unwrap_or(0);
            }
        }
        for (_, _, sz) in crate::top_procs::list_day_files(&hdir.join(crate::top_procs::DIR)) {
            files += 1;
            bytes = bytes.saturating_add(sz);
        }
        if let Some(sz) = sys::file_size(hdir.join(crate::marks::FILE)) {
            files += 1;
            bytes = bytes.saturating_add(sz);
        }
        out.push((d, files, bytes, State::load(&hdir)));
    }
    out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(all(test, unix))]
mod tests;

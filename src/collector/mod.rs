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
    /// Optional first-sample timeout override for unit tests.
    #[cfg(test)]
    pub(super) first_sample_timeout: Option<Duration>,
    /// Optional per-request timeout override for unit tests.
    #[cfg(test)]
    pub(super) req_timeout: Option<Duration>,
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
            #[cfg(test)]
            first_sample_timeout: None,
            #[cfg(test)]
            req_timeout: None,
        }
    }

    pub(super) fn req_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(t) = self.req_timeout {
            return t;
        }
        REQ_TIMEOUT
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
                Some(h) => Via::Addr { addr: h.addr.clone(), token: over.filter(|o| !o.token.is_empty()).map_or_else(|| h.token.clone(), |o| o.token.clone()) },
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
    sys::tune_collector_heap();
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
        // Return freed worker-thread arenas (history frames, chunk merge
        // buffers, decode scratch) to the OS between rounds.
        sys::release_heap();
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

    fn target_unhealthy(&self, opts: &Opts, t: &Target) -> bool {
        let lock = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = lock.get(&t.name) {
            return h.fails > 0 || !h.err.is_empty();
        }
        drop(lock);
        !State::load(&host_dir(opts, t)).err.is_empty()
    }

    /// True when every non-disconnected target in `item` failed on its last
    /// attempt, so previously-healthy hosts are pulled ahead of hosts likely
    /// to stall or time out.
    fn work_unhealthy(&self, opts: &Opts, item: &WorkItem) -> bool {
        match item {
            &WorkItem::Single(i) => {
                let t = &opts.targets[i];
                !t.disconnected && self.target_unhealthy(opts, t)
            }
            WorkItem::MultiBoot { members, .. } => {
                let mut any_eligible = false;
                for &i in members {
                    let t = &opts.targets[i];
                    if !t.disconnected {
                        any_eligible = true;
                        if !self.target_unhealthy(opts, t) {
                            return false;
                        }
                    }
                }
                any_eligible
            }
        }
    }

    /// One round: every target that is due, at most `concurrency` at once.
    pub fn round(&self, opts: &Opts, stop: fn() -> bool) -> Vec<Result<Pulled, String>> {
        let mut work = Self::work_items(&opts.targets);
        // Schedule previously-healthy hosts ahead of hosts that failed/timed
        // out in an earlier round (or prior run) while preserving config order
        // within each group.
        work.sort_by_key(|w| self.work_unhealthy(opts, w));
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

        let mut active_host: Option<String> = None;
        let mut stopped = false;
        let mut deferred_connect_fails: Vec<(usize, Health, u64, String)> = Vec::new();
        let mut backoff_skips: Vec<(usize, String)> = Vec::new();

        for (step, &idx) in probe_order.iter().enumerate() {
            if stop() {
                stopped = true;
                out.push((idx, Err("not pulled (stopping)".into())));
                continue;
            }
            if let Some(ref active) = active_host {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({active})"))));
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
                    active_host = Some(t.name.clone());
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
                    active_host = Some(t.name.clone());
                    out.push((idx, ok_res));
                }
                Err(pe) if pe.connected => {
                    let err_res = Err(pe.msg);
                    self.record_outcome(opts, t, h, now, &err_res);
                    active_host = Some(t.name.clone());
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

        if let Some(active) = active_host {
            // Keep `active` as the active sibling while it is the booted OS (even when
            // failing post-connect or backing off) so offline siblings stay quiet standby.
            self.active_sibling.lock().unwrap_or_else(|e| e.into_inner()).insert(group.to_string(), active.clone());
            for (idx, _, _, _) in deferred_connect_fails {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({active})"))));
            }
            for (idx, _) in backoff_skips {
                self.clear_standby_backoff(&opts.targets[idx].name);
                out.push((idx, Err(format!("standby ({active})"))));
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

mod disk;
mod pipeline;
mod pull;

pub use disk::*;
pub use pull::*;

#[cfg(all(test, unix))]
mod tests;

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

use crate::config::{CollectorHost, Config};
use crate::store::{self, Tier};
use crate::{elog, sys};
use bedside_client::{Client, ConnError};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// The longest a request may take to answer.
const REQ_TIMEOUT: Duration = Duration::from_secs(60);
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
        }
    }
}

/// The hosts to pull: the `hosts` list (else every `[hosts]` entry and
/// every `[collector.host.NAME]` section), each reached as its
/// `[collector.host.NAME]` says, else as its `[hosts]` entry, else by its
/// name as an address. This daemon itself is left out: its own socket,
/// and a TCP address of this machine on a port it listens on.
pub fn targets(cfg: &Config) -> Vec<Target> {
    let c = &cfg.collector;
    let mut names: Vec<String> = c.hosts.clone();
    if names.is_empty() {
        names.extend(cfg.hosts.iter().map(|h| h.name.clone()));
        names.extend(c.per_host.iter().map(|h| h.name.clone()));
    }
    let mut out: Vec<Target> = Vec::new();
    for name in names {
        if out.iter().any(|t| t.name == name) {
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
    let mut first = true;
    while !stop() {
        let t0 = sys::mono_ns();
        let res = round(opts, stop);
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
        let (n, b) = enforce(opts, now);
        if n > 0 {
            elog!("collector: removed {n} file(s) ({}) past retention or the budget", crate::textfmt::human_bytes(b as f64));
        }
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

/// One round: every target, at most `concurrency` at once.
pub fn round(opts: &Opts, stop: fn() -> bool) -> Vec<Result<Pulled, String>> {
    let next = AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<Option<Result<Pulled, String>>>> = std::sync::Mutex::new(vec![None; opts.targets.len()]);
    let workers = opts.concurrency.min(opts.targets.len()).max(1);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= opts.targets.len() || stop() {
                        break;
                    }
                    let t = &opts.targets[i];
                    let r = pull_host(opts, t, stop);
                    if let Err(e) = &r {
                        // said once per change, not every round
                        let st = State::load(&host_dir(opts, t));
                        if st.err != *e {
                            elog!("collector: {}: {e}", t.name);
                        }
                    }
                    record(opts, t, &r);
                    if let Ok(mut v) = results.lock() {
                        v[i] = Some(r);
                    }
                }
            });
        }
    });
    results.into_inner().unwrap_or_default().into_iter().map(|r| r.unwrap_or_else(|| Err("not pulled (stopping)".into()))).collect()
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
    /// the last successful pull and the last attempt (Unix seconds)
    pub ok: i64,
    pub tried: i64,
    /// the last attempt's error ("" when it worked)
    pub err: String,
    /// the name the host reports
    pub host: String,
    /// answer bytes pulled in all
    pub bytes: u64,
}

impl State {
    pub fn load(dir: &Path) -> State {
        let text = sys::read_file(dir.join("state"), 1 << 16).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let num = |k: &str| copy::kv(&text, k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        State {
            next: [num("next.1m"), num("next.15m")],
            ok: num("ok"),
            tried: num("tried"),
            err: copy::kv(&text, "err").unwrap_or("").to_string(),
            host: copy::kv(&text, "host").unwrap_or("").to_string(),
            bytes: num("bytes").max(0) as u64,
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        sys::mkdirp(dir)?;
        let mut s = String::new();
        let one_line = |v: &str| v.replace(['\n', '\r'], " ");
        let _ = write!(
            s,
            "next.1m={}\nnext.15m={}\nok={}\ntried={}\nerr={}\nhost={}\nbytes={}\n",
            self.next[0],
            self.next[1],
            self.ok,
            self.tried,
            one_line(&self.err),
            one_line(&self.host),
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
            let opts = bedside_client::transport::SshOptions {
                shell: *shell,
                binary: (!bin.is_empty()).then(|| bin.clone()),
                connect_timeout: Some(10),
                // ssh's own messages would land in the daemon's log every round
                quiet_stderr: true,
                ..Default::default()
            };
            Client::over_ssh_with(host, &opts)
        }
    }
}

fn why(e: &ConnError) -> String {
    crate::proto::conn_why(e)
}

/// Pull one host: everything that ended since its last pull, at most the
/// catch-up of each tier.
pub fn pull_host(opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, String> {
    let dir = host_dir(opts, t);
    let mut st = State::load(&dir);
    let mut c = connect(t).map_err(|e| why(&e))?;
    c.set_timeout(Some(REQ_TIMEOUT));
    let mut b = Vec::with_capacity(8);
    crate::proto::empty_frame(&mut b, crate::proto::req::INFO);
    let info_raw = c.request(&b, crate::proto::resp::INFO).map_err(|e| why(&e))?;
    let info = String::from_utf8_lossy(&info_raw).into_owned();
    let proto_v = copy::kv(&info, "proto").unwrap_or("");
    if proto_v != crate::proto::VERSION.to_string() {
        return Err(format!("speaks protocol {proto_v:?}, not {}", crate::proto::VERSION));
    }
    let reported = copy::kv(&info, "host").unwrap_or("").to_string();
    let interval = copy::kv(&info, "interval").and_then(|v| v.parse::<f64>().ok()).map_or(1, |v| v.clamp(1.0, 3600.0) as i64);
    let mut sub = c.subscribe().map_err(|e| why(&ConnError::from(e)))?;
    // the host's clock, not ours: a bucket is complete when its time has
    // passed there
    let host_now = sub.latest_or_wait(Some(Duration::from_secs(2 * interval as u64 + 5))).map_err(|e| why(&e))?.time();
    let names: Vec<String> = sub.directory().series.iter().map(|(n, _)| n.clone()).collect();
    sys::mkdirp(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if crate::sys::read_file(dir.join("info"), 1 << 20).ok().as_deref() != Some(info_raw.as_slice()) {
        let _ = sys::write_atomic(&dir, "info", &info_raw);
    }
    st.host = reported;
    let mut p = Pulled { series: names.len(), ..Pulled::default() };
    let mut scratch = crate::codec::Scratch::new();
    for (k, (tier, ret, catchup)) in
        [(copy::M1, t.m1_retention, opts.catchup), (copy::M15, t.m15_retention, opts.catchup.saturating_mul(15))].into_iter().enumerate()
    {
        if ret <= 0 {
            continue;
        }
        let iv = tier.interval as i64;
        // complete buckets only: the host's last samples of a bucket may
        // come up to an interval or two after it ends
        let done_to = (host_now - 2 * interval - 2).div_euclid(iv) * iv;
        let floor = (host_now - ret).div_euclid(iv) * iv;
        let mut from = st.next[k].max(floor);
        if st.next[k] == 0 {
            from = probe(&mut sub, floor, done_to, &mut p)?.unwrap_or(done_to);
            st.next[k] = from;
        }
        let limit = from.saturating_add(catchup);
        while from < done_to && from < limit && !stop() {
            let cstart = tier.chunk_start(from);
            let to = (cstart + tier.chunk_secs as i64).min(done_to).min(limit.div_euclid(iv) * iv).max(from + iv);
            let before = p.bytes;
            pull_span(&mut sub, &dir, &tier, k, &names, from, to, opts.pause_ms, &mut scratch, &mut p)?;
            from = to;
            st.next[k] = to;
            st.bytes = st.bytes.saturating_add(p.bytes - before);
            st.save(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        if from < done_to {
            p.behind = true;
        }
    }
    st.save(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(p)
}

/// Where the host's history starts in `[floor, to)` (aligned to the
/// 1-minute boundaries), from a day-by-day look at a few series: None
/// when it has none there.
fn probe(sub: &mut bedside_client::Subscription, floor: i64, to: i64, p: &mut Pulled) -> Result<Option<i64>, String> {
    if to <= floor {
        return Ok(None);
    }
    let start = floor.div_euclid(86400) * 86400;
    let f = sub.with_timeout(Some(REQ_TIMEOUT)).history(start, to, 86400, &PROBE).map_err(|e| why(&e))?;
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
    k: usize,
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
        let f = sub.with_timeout(Some(REQ_TIMEOUT)).history(from, to, tier.interval, batch).map_err(|e| why(&e))?;
        p.requests += 1;
        p.bytes += 24 + f.series.iter().map(|s| 6 + s.name.len() as u64 + 16 * s.buckets.len() as u64).sum::<u64>();
        // a 1-minute pull answered from the host's 15-minute tier (older
        // than its own 1-minute retention) would put a quarter hour into
        // one minute: the 15-minute pull has it
        let ok = match k {
            0 => matches!(f.tier.as_str(), "raw" | "1m"),
            _ => f.tier != "job",
        };
        if ok && f.step == tier.interval && f.start == from {
            let pulled: Vec<store::Pulled> = f
                .series
                .iter()
                .map(|s| store::Pulled { name: s.name.as_str(), scale: s.scale, first, b: &s.buckets[..s.buckets.len().min(nb as usize)] })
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

/// One file of a copy.
struct CFile {
    path: PathBuf,
    start: i64,
    span: i64,
    bytes: u64,
}

/// Every chunk of one host's tier, oldest first, and its retention.
struct CCat {
    files: Vec<CFile>,
    retention: i64,
    /// the next file that may be deleted
    at: usize,
}

/// Retention of every copy (its host's, or the defaults for a host no
/// longer configured; a tier at 0 is deleted), then the budget over all
/// of them: while over it, the oldest file of the host and tier furthest
/// through its retention goes, never the newest file of a host's tier nor
/// one whose span reaches now. Returns the files and bytes removed.
pub fn enforce(opts: &Opts, now: i64) -> (usize, u64) {
    let (mut n, mut bytes) = (0usize, 0u64);
    let mut cats: Vec<CCat> = Vec::new();
    for d in sys::list_dir(&opts.dir) {
        let hdir = opts.dir.join(&d);
        if !hdir.is_dir() {
            continue;
        }
        let t = opts.targets.iter().find(|t| copy::dir_name(&t.name) == d);
        let rets = [t.map_or(opts.m1_retention, |t| t.m1_retention), t.map_or(opts.m15_retention, |t| t.m15_retention)];
        for (tier, ret) in [copy::M1, copy::M15].into_iter().zip(rets) {
            let tdir = store::tier_dir(&hdir, tier.name);
            let span = tier.chunk_secs as i64;
            let mut files = Vec::new();
            for s in store::list_chunks(&tdir) {
                let path = tdir.join(store::chunk_name(s));
                let size = sys::file_size(&path).unwrap_or(0);
                // a tier kept 0 days is not kept at all
                let old = ret <= 0 || s.saturating_add(span) <= now.saturating_sub(ret);
                if old && std::fs::remove_file(&path).is_ok() {
                    n += 1;
                    bytes += size;
                    continue;
                }
                files.push(CFile { path, start: s, span, bytes: size });
            }
            if !files.is_empty() {
                cats.push(CCat { files, retention: ret.max(1), at: 0 });
            }
        }
    }
    let Some(budget) = opts.budget else { return (n, bytes) };
    let mut total: u64 = cats.iter().flat_map(|c| c.files.iter()).map(|f| f.bytes).sum();
    while total > budget {
        // the deletable file furthest through its retention
        let pick = cats
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let f = c.files.get(c.at)?;
                let deletable = c.at + 1 < c.files.len() && f.start + f.span <= now;
                deletable.then(|| (i, (now - f.start) as f64 / c.retention as f64))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let Some((i, _)) = pick else { break };
        let c = &mut cats[i];
        let f = &c.files[c.at];
        c.at += 1;
        // a file that cannot be removed still counts; the next one is tried
        if std::fs::remove_file(&f.path).is_ok() {
            n += 1;
            bytes += f.bytes;
            total = total.saturating_sub(f.bytes);
        }
    }
    (n, bytes)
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
        out.push((d, files, bytes, State::load(&hdir)));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[cfg(all(test, unix))]
mod tests;

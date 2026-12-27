//! `bedside daemon`: sample every interval, append to the store, serve the
//! read-only API on a Unix socket (a named pipe on Windows) and optional
//! TCP listeners.
use crate::auth::{self, Mode};
use crate::budget;
use crate::codec::{MISSING, Put};
use crate::collect::Collector;
use crate::config::Config;
#[cfg(feature = "storage")]
use crate::db::Db;
#[cfg(not(feature = "storage"))]
use crate::live::Db;
use crate::procs;
use crate::proto::{self, resp};
use crate::series::{Registry, Sample};
use crate::sys::AsRawFd;
use crate::{elog, sys};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::sync::atomic::{AtomicBool, Ordering};

mod api;
mod conn;
mod events;
#[cfg(any(test, fuzzing))]
mod fuzz;
mod listen;
mod run;

use api::auth_setup;
use conn::{Client, Listener, sweep_idle};
#[cfg(any(test, fuzzing))]
pub use fuzz::*;
use listen::{listen_local, listen_tcp};
use run::interval_text;
pub use run::main;
#[cfg(windows)]
pub use run::run_with_ready;
#[cfg(test)]
use run::sample_period_ns;

use crate::sys::VERSION;
/// Requests are not answered while more than this much output is unread;
/// one answer (at most `proto::MAX_FRAME`) may go beyond it.
const MAX_OUT: usize = 8 << 20;
/// Global pending-output budget across all connected clients. Once exceeded,
/// bulk responses wait until existing output drains so slow or stalled clients
/// cannot multiply `MAX_OUT` across `MAX_CLIENTS`.
const MAX_TOTAL_OUT: usize = 12 << 20;
/// Portion of `MAX_TOTAL_OUT` TCP clients may hold before TCP bulk requests
/// pause, preserving headroom for trusted local clients.
const MAX_TCP_OUT: usize = 8 << 20;
/// Pending-output headroom reserved for trusted local clients even when TCP
/// clients have crossed `MAX_TOTAL_OUT` (for example with one max-size frame).
const LOCAL_OUT_RESERVE: usize = 4 << 20;
/// Per-client small-response reserve: while a client's own unread output is
/// below this threshold, small control/live requests (`INFO`, `MARKS`,
/// `SUBSCRIBE`, handshake) continue to answer even when the global budget is
/// saturated.
const SMALL_OUT_RESERVE: usize = 16 << 10;
/// Cumulative freed client output capacity before asking the allocator to
/// return empty pages to the OS.
const OUT_TRIM_MIN_BYTES: usize = 1 << 20;
/// Largest request frame (type + payload), as in docs/PROTOCOL.md.
const MAX_REQ: usize = proto::MAX_REQUEST as usize;
const TEXT_BUF_KEEP: usize = 16 * 1024;

pub(super) fn clear_text_buf(buf: &mut String) {
    buf.clear();
    if buf.capacity() > TEXT_BUF_KEEP {
        buf.shrink_to(TEXT_BUF_KEEP);
    }
}
const LISTEN_RETRY_NS: u64 = 30_000_000_000;
/// How long an answer to `n` (`SENSORS`) is reused without re-scanning sensors.
const SENSORS_TTL_NS: u64 = 2_000_000_000;
/// How often the tokens file is checked for revocations while
/// authenticated clients are connected.
const TOKENS_CHECK_NS: u64 = 60_000_000_000;
/// how often the info's `store.*` disk-use lines are measured again
const STORE_INFO_NS: u64 = 300_000_000_000;
/// How often the storage planner's settings are re-evaluated (also at
/// start and on reload): the disk and the growth change slowly.
#[cfg(feature = "storage")]
const REPLAN_NS: u64 = 86_400_000_000_000;
/// How often idle entries in the query chunk cache are swept.
#[cfg(feature = "storage")]
const CACHE_SWEEP_NS: u64 = 60_000_000_000;
/// Cumulative idle cache bytes freed before asking the allocator to return
/// empty pages to the OS.
#[cfg(feature = "storage")]
const CACHE_TRIM_MIN_BYTES: usize = 1 << 20;

static STOP: AtomicBool = AtomicBool::new(false);
/// SIGHUP: re-read `[retention]` and `[budget]` (Daemon::reload)
static RELOAD: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

#[cfg(unix)]
extern "C" fn on_hup(_: libc::c_int) {
    RELOAD.store(true, Ordering::Release);
}

/// ^C, ^Break, closing the console, logoff and shutdown stop the daemon
/// cleanly (the store is synced) on Windows.
#[cfg(windows)]
pub fn install_signals() {
    crate::win::console::on_ctrl_event(|| {
        STOP.store(true, Ordering::Release);
        // the handler thread returns at once, which would end the process:
        // give the loop (it polls at least every second) time to finish
        std::thread::sleep(std::time::Duration::from_secs(5));
    });
}

#[cfg(unix)]
pub fn install_signals() {
    // SAFETY: the handler only stores to an atomic (async-signal-safe).
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_hup as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

pub fn stopping() -> bool {
    STOP.load(Ordering::Acquire)
}

#[cfg(windows)]
pub fn request_stop() {
    STOP.store(true, Ordering::Release);
}

/// Exclusive lock on <data>/lock (held for the life of the returned file).
pub fn lock_data_dir(cfg: &Config) -> io::Result<File> {
    #[cfg(all(windows, not(test)))]
    const LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
    #[cfg(all(unix, not(test)))]
    const LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);
    #[cfg(test)]
    const LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(1);

    sys::mkdirp(&cfg.data_dir)?;
    let mut o = OpenOptions::new();
    sys::private(o.read(true).write(true).create(true).truncate(false));
    // Windows: no other handle may open the file while it is held (share
    // mode 0); a second daemon fails with a sharing violation
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut o, 0);
    // A daemon that was just ended (`service enable` over a running task)
    // holds the file until Windows has torn its process down: wait a
    // moment before calling it another daemon.
    #[cfg(windows)]
    let f = {
        let mut tries = 0;
        loop {
            match o.open(cfg.data_dir.join("lock")) {
                Err(e) if e.raw_os_error() == Some(32) && tries < 20 => tries += 1,
                Err(e) if e.raw_os_error() == Some(32) => return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning")),
                r => break r?,
            }
            std::thread::sleep(LOCK_RETRY_DELAY);
        }
    };
    #[cfg(unix)]
    let f = o.open(cfg.data_dir.join("lock"))?;
    // A process forked while the lock was held (by a thread of a process that
    // has just let it go) shares the lock until it execs or exits: retry for
    // a moment before calling the holder another daemon.
    #[cfg(unix)]
    for tries in 0.. {
        // SAFETY: valid fd owned by f.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        if tries == 10 {
            return Err(io::Error::new(ErrorKind::AddrInUse, "AlreadyRunning"));
        }
        std::thread::sleep(LOCK_RETRY_DELAY);
    }
    Ok(f)
}

struct SensorsCache {
    at_ns: u64,
    sample_t: i64,
    text: std::rc::Rc<String>,
}

pub struct Daemon<'a> {
    cfg: &'a Config,
    reg: Registry,
    db: Db,
    col: Collector,
    /// the series of `[custom] dir`, when it is set
    custom: Option<crate::custom::Custom>,
    /// opt-in Linux per-cgroup/unit historical series (`[cgroups]`)
    cgroups: Option<crate::collect::cgroup_series::CgroupSeries>,
    /// periodic recorded top-process snapshots (`[top_procs]`, `bedside top`)
    top_store: Option<crate::top_procs::Store>,
    top_scanner: Option<procs::Scanner>,
    top_next_ns: u64,
    top_primed: bool,
    top_last_prune: i64,
    sample: Sample,
    /// milliseconds past `sample.t` of the sample (0 unless the interval
    /// is under a second)
    sample_ms: u16,
    /// the last sample time appended to the store (one sample a second
    /// goes there when the interval is under a second)
    stored_t: i64,
    /// which series of second `stored_t` the store has a value for, and
    /// scratch for the ones a later sample of that second adds
    stored_have: Vec<bool>,
    store_extra: Vec<i64>,
    /// what the store wrote into the past, for `y` (crate::changes)
    changes: crate::changes::Shared,
    /// notes on times of the history (crate::marks)
    marks: crate::marks::Marks,
    /// marks no event pass has sent yet
    new_marks: Vec<proto::events::EventKind>,
    /// `sys::asleep_ns` at the last sample
    asleep_ns: u64,
    listeners: Vec<Listener>,
    clients: Vec<Client>,
    diagnostic: Option<Client>,
    refusals: Vec<Client>,
    full_count: u64,
    next_full_log: u64,
    socket_path: String,
    info: Vec<u8>,
    /// the `store.*` info lines (crate::budget::info_lines), refreshed
    /// every few minutes, after a seal and after a reload
    store_info: String,
    store_info_ns: u64,
    store_sealed: u64,
    /// `[retention]` and `[budget]` as configured, and whose each is
    storage_conf: (crate::config::Storage, crate::config::StorageAuto),
    /// what the planner made of them: the settings in use
    #[cfg(feature = "storage")]
    resolved: Option<crate::storageplan::Resolved>,
    #[cfg(feature = "storage")]
    replan_ns: u64,
    #[cfg(feature = "storage")]
    cache_sweep_ns: u64,
    #[cfg(feature = "storage")]
    cache_freed: usize,
    out_freed: usize,
    host: String,
    _lock: File,
    last_info_ns: u64,
    /// the registry generation the info was built at: a new series (a GPU,
    /// filesystem, disk or interface) rebuilds it before the new
    /// directory goes out, so a client that sees the directory grow and
    /// asks for the info again finds the newcomers there
    info_gen: u32,
    /// `machine_id=` (src/machineid.rs), read once at start; added to
    /// the info per client (`api::send_machine_id`)
    machine_id: Option<String>,
    /// last seen machine time zone name, to reload libc localtime on travel
    last_zone: Option<String>,
    pub ticks: u64,
    pub sample_ns_total: u64,
    /// TCP listen addresses that failed to bind (e.g. at boot before the
    /// tailnet address exists, or port in use); retried every 30 s.
    pending_listen: Vec<String>,
    last_listen_try_ns: u64,
    /// per-process statistics, scanned only while a client asks (`p`)
    procs: procs::Scanner,
    procs_until_ns: u64,
    /// the listening sockets (`t`), read only when asked
    listening: crate::listening::Collector,
    /// cached `N` (`SENSORS`) answer, reused for `SENSORS_TTL_NS`
    sensors_cache: Option<SensorsCache>,
    /// what the event sources last held, while a subscriber asks for
    /// events (src/daemon/events.rs)
    feed: Option<events::Feed>,
    /// CPU package power over the current scan window (energy split)
    procs_w: procs::PowerMean,
    /// Self-calibrated AC system power estimator from battery discharge history
    power_est: crate::energy::PowerEst,
    power_est_last_ns: u64,
    /// Last observed `ac` state for auto-marking AC ↔ battery transitions.
    last_ac: Option<bool>,
    /// TCP authentication ([api] auth) and the tokens it checks
    mode: Mode,
    tokens: Option<auth::Tokens>,
    limiter: auth::Limiter,
    tokens_check_ns: u64,
    /// when the client being answered must let the others go on, and the
    /// client served first in the next round (`conn::serve_clients`)
    turn_ends_ns: u64,
    turn_from: usize,
    /// a local connection from another user was refused (logged once)
    #[cfg_attr(windows, allow(dead_code))]
    refused_local: bool,
    /// reusable scratch buffers (avoids per-tick / per-request allocations)
    dir_buf: Vec<u8>,
    live_buf: Vec<u8>,
    text_buf: String,
    read_buf: Vec<u8>,
    /// reusable history query bucket buffer (released on idle cache sweep)
    query_res: proto::QueryResult,
    query_res_last_ns: u64,
}

impl<'a> Daemon<'a> {
    pub fn new(cfg: &'a Config) -> io::Result<Daemon<'a>> {
        let lock = lock_data_dir(cfg)?;
        let mut db = Db::new(&cfg.data_dir, cfg.tiers)?;
        db.sync_every_ns = cfg.fsync_seconds as u64 * 1_000_000_000;
        db.budgets = cfg.budgets;
        let mut reg = Registry::new();
        let col = Collector::new(&mut reg)?;
        // a daemon without storage keeps nothing on disk: its journal
        // lives as long as it does
        let journal = cfg!(feature = "storage").then(|| cfg.data_dir.join(crate::changes::FILE));
        let marks = cfg!(feature = "storage").then(|| cfg.data_dir.join(crate::marks::FILE));
        let changes = crate::changes::Journal::open(journal, sys::now()).shared();
        db.changes = Some(changes.clone());
        let (mode, tokens) = auth_setup(cfg).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
        let top_active = cfg.top_procs.active();
        let top_store = top_active.then(|| {
            let dir = (cfg!(feature = "storage") && !cfg.data_dir.as_os_str().is_empty()).then(|| cfg.data_dir.join(crate::top_procs::DIR));
            crate::top_procs::Store::open(dir, cfg.top_procs.retention, cfg.top_procs.budget)
        });
        let top_scanner = top_active.then(procs::Scanner::new);
        #[cfg_attr(not(feature = "storage"), allow(unused_mut))]
        let mut d = Daemon {
            cfg,
            reg,
            db,
            col,
            custom: None,
            sample: Sample::new(),
            sample_ms: 0,
            stored_t: i64::MIN,
            stored_have: Vec::new(),
            store_extra: Vec::new(),
            changes,
            marks: crate::marks::Marks::open(marks),
            new_marks: Vec::new(),
            asleep_ns: sys::asleep_ns(),
            listeners: Vec::new(),
            clients: Vec::new(),
            diagnostic: None,
            refusals: Vec::new(),
            full_count: 0,
            next_full_log: 0,
            socket_path: String::new(),
            info: Vec::new(),
            store_info: String::new(),
            store_info_ns: 0,
            store_sealed: 0,
            storage_conf: (crate::config::Storage::of(cfg), cfg.storage_auto),
            #[cfg(feature = "storage")]
            resolved: None,
            #[cfg(feature = "storage")]
            replan_ns: 0,
            #[cfg(feature = "storage")]
            cache_sweep_ns: 0,
            #[cfg(feature = "storage")]
            cache_freed: 0,
            out_freed: 0,
            host: sys::hostname(),
            _lock: lock,
            last_info_ns: 0,
            info_gen: 0,
            machine_id: crate::machineid::machine_id(),
            last_zone: crate::tz::machine_zone_name(),
            ticks: 0,
            sample_ns_total: 0,
            pending_listen: Vec::new(),
            last_listen_try_ns: 0,
            procs: procs::Scanner::new(),
            procs_until_ns: 0,
            listening: crate::listening::Collector::new(),
            sensors_cache: None,
            cgroups: None,
            top_store,
            top_scanner,
            top_next_ns: 0,
            top_primed: false,
            top_last_prune: 0,
            feed: None,
            procs_w: procs::PowerMean::default(),
            power_est: crate::energy::PowerEst::default(),
            power_est_last_ns: 0,
            last_ac: None,
            mode,
            tokens,
            limiter: auth::Limiter::default(),
            tokens_check_ns: 0,
            turn_ends_ns: u64::MAX,
            turn_from: 0,
            refused_local: false,
            dir_buf: Vec::new(),
            live_buf: Vec::new(),
            text_buf: String::new(),
            read_buf: vec![0u8; 16384],
            query_res: proto::QueryResult::new(&[], 0, 0, 1, ""),
            query_res_last_ns: 0,
        };
        #[cfg(feature = "storage")]
        d.replan();
        Ok(d)
    }

    /// True when the host measures whole-machine or component power rails directly
    /// (so battery-calibrated AC estimation is unnecessary).
    pub(super) fn has_direct_power_rail(&self) -> bool {
        ["p.sys", "p.psys", "p.pkg", "p.apu", "p.module", "p.cpu"].iter().any(|n| self.reg.find(n).is_some())
            || self.reg.list.iter().any(|s| crate::energy::is_gpu_power(&s.name))
    }

    /// Seed the AC power estimator from recent battery discharge history in the store.
    fn seed_power_est(&mut self) {
        if self.reg.find("batt.w").is_none() || self.has_direct_power_rail() {
            return;
        }
        let now = sys::now();
        let gpu_u_name = self.reg.list.iter().find(|s| crate::energy::is_gpu_util(&s.name)).map(|s| s.name.clone());
        let feed_range = |db: &mut Db, reg: &Registry, est: &mut crate::energy::PowerEst, span_s: i64, step: u32| {
            let mut req_names = vec!["batt.w", "ac", "cpu"];
            if let Some(gn) = gpu_u_name.as_deref() {
                req_names.push(gn);
            }
            let res = db.query(reg, &req_names, now - span_s, now, step);
            if res.series.len() < 3 {
                return;
            }
            let sb = res.series[0].scale.max(1) as f64;
            let sa = res.series[1].scale.max(1) as f64;
            let sc = res.series[2].scale.max(1) as f64;
            let sg = res.series.get(3).map(|s| s.scale.max(1) as f64);
            for i in 0..res.nb {
                if let (Some(bw), Some(ac), Some(cpu)) =
                    (res.series[0].aggs[i].avg().map(|v| v / sb), res.series[1].aggs[i].avg().map(|v| v / sa), res.series[2].aggs[i].avg().map(|v| v / sc))
                    && ac < 0.1
                    && bw < -0.1
                {
                    let gpu = sg.and_then(|s| res.series[3].aggs[i].avg().map(|v| v / s)).unwrap_or(0.0);
                    est.push_with_gpu(cpu, gpu, -bw);
                }
            }
        };
        // Prefer 1m rollups over the last 7 days (smooths battery gauge lag);
        // fall back to 10s raw buckets over the last hour on a fresh daemon.
        feed_range(&mut self.db, &self.reg, &mut self.power_est, 7 * 86400, 60);
        if self.power_est.fit().is_none() {
            feed_range(&mut self.db, &self.reg, &mut self.power_est, 3600, 10);
        }
    }

    /// Feed a live battery discharge point into the AC estimator once a minute.
    fn update_power_est(&mut self, now_ns: u64) {
        if now_ns.saturating_sub(self.power_est_last_ns) < 60_000_000_000 || self.has_direct_power_rail() {
            return;
        }
        let (Some(bi), Some(ai), Some(ci)) = (self.reg.find("batt.w"), self.reg.find("ac"), self.reg.find("cpu")) else {
            return;
        };
        if let (Some(bw), Some(ac), Some(cpu)) = (
            crate::collect::sval(&self.reg, &self.sample, bi),
            crate::collect::sval(&self.reg, &self.sample, ai),
            crate::collect::sval(&self.reg, &self.sample, ci),
        ) && ac < 0.1
            && bw < -0.1
        {
            let gpu = self
                .reg
                .list
                .iter()
                .enumerate()
                .find(|(_, s)| crate::energy::is_gpu_util(&s.name))
                .and_then(|(id, _)| crate::collect::sval(&self.reg, &self.sample, id as u32))
                .unwrap_or(0.0);
            self.power_est.push_with_gpu(cpu, gpu, -bw);
            self.power_est_last_ns = now_ns;
        }
    }

    /// Plan the storage settings of the config (crate::storageplan::resolve)
    /// and apply them: the total ("auto": the recommendation for this
    /// machine), the planner's retention and budgets. At start, on reload
    /// and daily; a change of the total or of a retention is logged.
    #[cfg(feature = "storage")]
    fn replan(&mut self) {
        let now = sys::now();
        let (st, marks) = self.storage_conf;
        let (root, cats) = self.db.root_and_scan_cats(now);
        let r = crate::storageplan::resolve_from_cats(root, &self.cfg.config_path, &st, marks, cats, now);
        let old = self.resolved.replace(r);
        match old {
            None if !self.db.quiet => elog!("storage: total {}; retention {}", r.total_text(), r.retention_text()),
            Some(o) if o.st.budgets.total != r.st.budgets.total && !self.db.quiet => {
                elog!("storage: total {} → {}", o.total_text(), r.total_text());
            }
            _ => {}
        }
        if let Some(o) = old
            && o.st.retention != r.st.retention
            && !self.db.quiet
        {
            elog!("storage: retention {}", r.retention_text());
        }
        let t = &mut self.db.tiers;
        for (tier, ret) in [&mut t.raw, &mut t.m1, &mut t.m15].into_iter().zip(r.st.retention) {
            tier.retention = ret;
        }
        self.db.time_retention = Some(r.time);
        self.db.budgets = r.st.budgets;
        self.replan_ns = sys::mono_ns();
        self.store_info.clear();
    }

    pub fn auth_mode(&self) -> Mode {
        self.mode
    }

    pub fn series_count(&self) -> usize {
        self.reg.count()
    }

    fn build_info(&mut self) {
        use std::fmt::Write as _;
        self.info_gen = self.reg.generation;
        let c = self.cfg;
        let mut s = String::with_capacity(self.info.len().max(512));
        let _ = writeln!(s, "host={}\nversion={VERSION}\nproto={}\ninterval={}\nsource=daemon", self.host, proto::VERSION, interval_text(c));
        // a development build says so after the version (absent on a release)
        if let Some(b) = sys::BUILD.info_value() {
            let _ = writeln!(s, "build={b}");
        }
        self.col.info(&mut s);
        if let Some(cg) = &self.cgroups {
            cg.info(&mut s);
        }
        // (their values are in the sensor list)
        if self.custom.is_some() && !s.contains("\nsensors=1\n") {
            s.push_str("sensors=1\n");
        }
        if let Some(p) = c.price_per_kwh {
            let _ = writeln!(s, "price_per_kwh={p}\ncurrency={}", c.currency);
        }
        let _ = writeln!(s, "baseline_watts={}\npsu_efficiency={}", c.baseline_watts, c.psu_efficiency);
        if !self.has_direct_power_rail()
            && let Some(pe) = self.power_est.format_info()
        {
            let _ = writeln!(s, "power_est={pe}");
            if let Some(pg) = self.power_est.format_gpu_info() {
                let _ = writeln!(s, "power_est.gpu={pg}");
            }
        }
        let _ = writeln!(s, "procs={}", self.procs.keys_text());
        // the local socket answers `v` and `u` (storage settings)
        #[cfg(feature = "storage")]
        {
            s.push_str("storage_cfg=1\n");
        }
        let now = sys::now();
        let name = crate::tz::machine_zone_name();
        if name != self.last_zone {
            // libc reads the zone once: read it again
            crate::tz::reload_local();
            self.last_zone = name.clone();
            elog!("the machine's time zone is now {}", name.as_deref().unwrap_or("?"));
        }
        let offset = crate::tz::Zone::Local.offset_at(now);
        if let Some(n) = &name {
            let _ = writeln!(s, "tz={n}");
        }
        let _ = writeln!(s, "tz_offset={offset}");
        let _ = writeln!(s, "auth={}", self.mode.name());
        // protocol features beyond the requests of version 4: pushed
        // events (`s` flag 1 → `H`), the change cursor (`y` → `Y`) and the
        // names of a time range (`r` → `R`), served by every build
        let _ = write!(
            s,
            "caps={},{},{},{},{}",
            proto::info::CAP_CHANGES,
            proto::info::CAP_EVENTS,
            proto::info::CAP_NAMES,
            proto::info::CAP_MARKS,
            proto::info::CAP_PROC_NAME
        );
        if self.top_store.is_some() {
            s.push(',');
            s.push_str(proto::info::CAP_TOP_PROCS);
        }
        s.push('\n');
        let now_ns = sys::mono_ns();
        if self.store_info.is_empty() || self.db.sealed != self.store_sealed || now_ns.saturating_sub(self.store_info_ns) >= STORE_INFO_NS {
            self.store_info.clear();
            #[cfg(feature = "storage")]
            {
                let now = sys::now();
                let budgets = self.db.budgets;
                let cats = self.db.scan_cats(now);
                let u = budget::usage_of(cats, &budgets, now);
                budget::info_lines(&u, &mut self.store_info);
                // whose the total is: the planner's, none, or set
                let a = &self.storage_conf.1;
                let limit = if a.total {
                    "auto"
                } else if self.db.budgets.total.is_none() {
                    "off"
                } else {
                    "set"
                };
                let _ = writeln!(self.store_info, "store.limit={limit}");
            }
            // live only: no store.* figures, so clients hide the storage page
            #[cfg(not(feature = "storage"))]
            self.db.info_lines(&mut self.store_info);
            self.store_info_ns = now_ns;
            self.store_sealed = self.db.sealed;
        }
        s.push_str(&self.store_info);
        self.info = s.into_bytes();
    }

    /// Re-read `[retention]` and `[budget]` from the config
    /// file (SIGHUP or a local `l` request). The tiers and budgets apply
    /// from the next retention pass (the hourly seal). Every other
    /// setting needs a restart.
    pub fn reload(&mut self) -> Result<String, String> {
        let path = &self.cfg.config_path;
        let c = if path.as_os_str().is_empty() {
            Config::default()
        } else {
            match crate::config::load(Some(&path.to_string_lossy())) {
                Ok(c) => c,
                // a removed config file means the defaults
                Err(e) if e.kind() == ErrorKind::NotFound => Config::default(),
                Err(e) => return Err(e.to_string()),
            }
        };
        for (t, n) in [(&mut self.db.tiers.raw, c.tiers.raw), (&mut self.db.tiers.m1, c.tiers.m1), (&mut self.db.tiers.m15, c.tiers.m15)] {
            t.retention = n.retention;
        }
        self.db.budgets = c.budgets;
        self.storage_conf = (crate::config::Storage::of(&c), c.storage_auto);
        #[cfg(feature = "storage")]
        self.replan();
        self.sensors_cache = None;
        self.store_info.clear();
        self.build_info();
        // what is in use: the planner's settings planned
        let t = &self.db.tiers;
        let ret = [t.raw.retention, t.m1.retention, t.m15.retention];
        let (bud, marks) = (self.db.budgets, self.storage_conf.1);
        let d = |s: i64| s.div_euclid(86400);
        let b = |x: Option<u64>| x.map_or_else(|| "off".to_string(), budget::fmt_size);
        let a = |auto: bool| if auto && cfg!(feature = "storage") { " (auto)" } else { "" };
        Ok(format!(
            "reloaded {}: retention raw {} d{}, 1m {} d{}, 15m {} d{}; budget raw {}, 1m {}, 15m {}, total {}{}",
            path.display(),
            d(ret[0]),
            a(marks.retention[0]),
            d(ret[1]),
            a(marks.retention[1]),
            d(ret[2]),
            a(marks.retention[2]),
            b(bud.cat[0]),
            b(bud.cat[1]),
            b(bud.cat[2]),
            b(bud.total),
            a(marks.total)
        ))
    }

    /// What the storage planner needs (`v`): the files, their filesystem
    /// and the settings in use, with the config file's auto marks.
    #[cfg(feature = "storage")]
    pub fn storage_facts(&mut self) -> proto::storage::Facts {
        let now = sys::now();
        let t = self.db.tiers;
        let st = crate::config::Storage { retention: [t.raw.retention, t.m1.retention, t.m15.retention], budgets: self.db.budgets };
        let marks = self.storage_conf.1;
        let raw_every = crate::storageplan::raw_every(self.cfg);
        let (root, cats) = self.db.root_and_scan_cats(now);
        crate::storageplan::facts_from_cats(root, &self.cfg.config_path, &st, marks, cats, raw_every, now)
    }

    /// Write `[retention]` and `[budget]` keys into the config file (`u`),
    /// changing nothing else in it, then reload. Errors are `E` names:
    /// SaveFailed when the file cannot be read or written (or would not
    /// load), ReloadFailed as for `l`.
    #[cfg(feature = "storage")]
    pub fn set_storage(&mut self, s: &proto::storage::Settings) -> Result<String, &'static str> {
        let path = self.cfg.config_path.clone();
        if path.as_os_str().is_empty() {
            elog!("storage settings: no config file to write");
            return Err(proto::err::SAVE_FAILED);
        }
        let (old, old_auto) = crate::config::load_storage(&path).map_err(|e| {
            elog!("storage settings: {e}");
            proto::err::SAVE_FAILED
        })?;
        let (new, auto) = crate::storageplan::apply_settings(&old, old_auto, s);
        crate::config::save_storage_marked(&path, &old, &new, Some(auto)).map_err(|e| {
            elog!("storage settings: {}: {e}", path.display());
            proto::err::SAVE_FAILED
        })?;
        self.reload().map_err(|e| {
            elog!("reload failed, settings unchanged: {e}");
            proto::err::RELOAD_FAILED
        })
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        self.db.close();
        if !self.socket_path.is_empty() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::req;
    pub(super) use crate::sys::LocalStream;
    use std::io::{Read, Write};

    pub(super) fn test_daemon(cfg: &Config) -> Daemon<'_> {
        Daemon::new(cfg).unwrap()
    }

    pub(super) fn test_cfg(tag: &str) -> (crate::store::TmpDir, Config) {
        let root = crate::store::TmpDir::new(tag);
        let cfg = Config { data_dir: root.0.clone(), interval: 1, ..Config::default() };
        (root, cfg)
    }

    pub(super) fn query_bytes(start: i64, stop: i64, step: u32, names: &[&str]) -> Vec<u8> {
        let mut b = Vec::new();
        proto::query_frame(&mut b, start, stop, step, names);
        b
    }

    /// A local client past its hello (the handshake's tests send theirs:
    /// [`attach_hello`]).
    pub(super) fn attach(d: &mut Daemon) -> LocalStream {
        let a = attach_hello(d);
        d.clients.last_mut().unwrap().open();
        a
    }

    /// A local client that has sent nothing yet.
    pub(super) fn attach_hello(d: &mut Daemon) -> LocalStream {
        let (a, b) = LocalStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        d.clients.push(Client::new(proto::Stream::Local(b), false, sys::mono_ns()));
        a
    }

    /// One answer frame to client `i`, flushing the daemon's side while it
    /// is larger than the socket buffer.
    pub(super) fn read_answer_of(d: &mut Daemon, i: usize, c: &mut LocalStream) -> (u8, Vec<u8>) {
        c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        for _ in 0..500 {
            d.clients[i].flush();
            if let Ok(n) = c.read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
            }
            if got.len() >= 4 {
                let len = u32::from_le_bytes(got[..4].try_into().unwrap()) as usize;
                if got.len() >= 4 + len {
                    return (got[4], got[5..4 + len].to_vec());
                }
            }
        }
        panic!("no answer");
    }

    pub(super) fn read_answer(d: &mut Daemon, c: &mut LocalStream) -> (u8, Vec<u8>) {
        read_answer_of(d, 0, c)
    }

    #[test]
    fn subscribed_reader_drains_a_large_answer_across_ticks_but_not_an_unbounded_backlog() {
        let (_root, cfg) = test_cfg("reader-tick");
        let mut d = test_daemon(&cfg);
        let mut peer = attach(&mut d);
        let reader = &mut d.clients[0];
        reader.subscribed = true;
        reader.read_only_pipe = true;
        let answer = vec![42; 2 << 20];
        proto::frame(&mut reader.out, resp::COMPACT, &answer);
        assert!(reader.output_blocked());
        let now = sys::now();
        for t in [now, now + 1] {
            d.tick(t).unwrap();
            assert_eq!(d.clients.len(), 1);
        }
        assert_eq!(read_answer(&mut d, &mut peer), (resp::COMPACT, answer));
        assert!(!d.clients[0].output_blocked());

        let reader = &mut d.clients[0];
        reader.out.resize(reader.out_pos + (1 << 20) + proto::MAX_FRAME as usize + 1, 0);
        d.tick(now + 2).unwrap();
        assert!(d.clients.is_empty());
    }

    /// ST-4: a sample that cannot be stored still goes to the subscribers.
    #[cfg(feature = "storage")]
    #[test]
    fn a_failing_store_does_not_stop_the_live_stream() {
        let (_root, cfg) = test_cfg("dtickfail");
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        d.clients[0].subscribed = true;
        d.db.faults = vec!["append"];
        assert!(d.tick(sys::now()).is_err());
        assert_eq!(read_answer(&mut d, &mut c).0, resp::DIRECTORY);
        d.db.faults.clear();
        d.clients[0].out.clear();
        d.tick(sys::now() + 1).unwrap();
    }

    /// `l` re-reads [retention] and [budget] from the config file for a
    /// local client, and is refused over TCP; the info advertises the new
    /// figures at once.
    #[cfg(feature = "storage")]
    #[test]
    fn reload_is_local_only_and_takes_new_retention_and_budgets() {
        let (root, mut cfg) = test_cfg("dreload");
        let file = root.0.join("config.toml");
        std::fs::write(&file, "# mine\n[retention]\nraw = 30\n").unwrap();
        cfg.config_path = file.clone();
        cfg.storage_auto.retention[0] = false; // as the file says
        let mut d = test_daemon(&cfg);
        d.build_info();
        let info = String::from_utf8_lossy(&d.info).into_owned();
        // raw's retention by hand; the total is auto (no line)
        assert!(info.contains("\nstore.raw=0,,2592000,") && info.contains("\nstore.limit=auto\n"), "{info}");
        std::fs::write(&file, "# mine\n[retention]\nraw = 7\n1m = 20\n[budget]\nraw = \"1M\"\ntotal = 2G\n").unwrap();
        let mut reload = Vec::new();
        proto::empty_frame(&mut reload, req::RELOAD);
        let mut c = attach(&mut d);
        d.clients[0].tcp = true;
        c.write_all(&reload).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!((ty, String::from_utf8_lossy(&body).as_ref()), (resp::ERR, "LocalOnly"));
        assert_eq!(d.db.tiers.raw.retention, 30 * 86400, "unchanged");
        d.clients[0].tcp = false;
        c.write_all(&reload).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        let body = String::from_utf8_lossy(&body);
        assert_eq!(ty, resp::RELOADED, "{body}");
        assert!(body.contains("retention raw 7 d") && body.contains("budget raw 1M") && body.contains("total 2G"), "{body}");
        assert_eq!(
            (d.db.tiers.raw.retention, d.db.tiers.m1.retention, d.db.budgets.cat[0], d.db.budgets.total),
            (7 * 86400, 20 * 86400, Some(1 << 20), Some(2 << 30))
        );
        // under a size every row is as written: 15m has no line, its default (a time limit)
        assert_eq!((d.db.tiers.m15.retention, d.db.time_retention), (3650 * 86400, Some([7 * 86400, 20 * 86400, 3650 * 86400])));
        assert!(body.contains("15m 3650 d (auto)"), "{body}");
        let info = String::from_utf8_lossy(&d.info).into_owned();
        assert!(info.contains("\nstore.raw=0,,604800,1048576,0\n") && info.contains("\nstore.total=0,,,2147483648,0\n"), "{info}");
        assert!(info.contains("\nstore.limit=set\n"), "{info}");
        // a broken file leaves the settings as they were
        std::fs::write(&file, "[budget]\nraw = lots\n").unwrap();
        assert!(d.reload().is_err());
        assert_eq!(d.db.budgets.cat[0], Some(1 << 20));
    }

    /// `v` sends the planner's figures and `u` writes [retention] and
    /// [budget] into the daemon's own config file (nothing else in it
    /// changes) and reloads them, for local clients; both are refused over
    /// TCP, and the info says the daemon serves them.
    #[cfg(feature = "storage")]
    #[test]
    fn storage_settings_are_local_only_and_written_by_the_daemon() {
        use proto::storage;
        let (root, mut cfg) = test_cfg("dstorage");
        let file = root.0.join("config.toml");
        std::fs::write(&file, "# mine\ninterval = 2\n[budget]\n15m = \"5M\"  # by hand\n").unwrap();
        cfg.config_path = file.clone();
        // as the file says
        cfg.budgets.cat[2] = Some(5 << 20);
        cfg.storage_auto.budget[2] = false;
        let mut d = test_daemon(&cfg);
        d.build_info();
        assert!(String::from_utf8_lossy(&d.info).contains("\nstorage_cfg=1\n"));
        let mut c = attach(&mut d);
        let mut get = Vec::new();
        proto::empty_frame(&mut get, req::STORAGE);
        let mut set = storage::Settings::default();
        set.retention[0] = Some(7 * 86400);
        set.budget[0] = Some(Some(64 << 20));
        set.total = Some(Some(1 << 30));
        let mut put = Vec::new();
        storage::set_frame(&mut put, &set);
        // over TCP: neither
        d.clients[0].tcp = true;
        for f in [&get, &put] {
            c.write_all(f).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(&mut d, &mut c);
            assert_eq!((ty, String::from_utf8_lossy(&body).as_ref()), (resp::ERR, "LocalOnly"));
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "# mine\ninterval = 2\n[budget]\n15m = \"5M\"  # by hand\n");
        // locally: the figures, then the change
        d.clients[0].tcp = false;
        c.write_all(&get).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!(ty, resp::STORAGE);
        let f = storage::parse(&body);
        assert_eq!((f.config.as_str(), f.categories[2].budget), (file.to_str().unwrap(), Some(5 << 20)));
        // the planner's: the total auto, raw kept at least its default
        assert!(f.total_auto && f.retention_auto == [true; 3] && f.categories[0].retention >= 30 * 86400, "{f:?}");
        assert!(f.fs_size.is_some_and(|s| s > 0) && !f.mount.is_empty(), "{f:?}");
        c.write_all(&put).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        let body = String::from_utf8_lossy(&body);
        assert_eq!(ty, resp::RELOADED, "{body}");
        assert!(body.contains("retention raw 7 d") && body.contains("budget raw 64M") && body.contains("15m 5M") && body.contains("total 1G"), "{body}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# mine\ninterval = 2\n[budget]\n15m = \"5M\"  # by hand\nraw = \"64M\"\ntotal = \"1G\"\n\n[retention]\nraw = 7\n"
        );
        assert_eq!((d.db.tiers.raw.retention, d.db.budgets.cat[0], d.db.budgets.total), (7 * 86400, Some(64 << 20), Some(1 << 30)));
        c.write_all(&get).unwrap();
        d.read_client(0);
        let (_, body) = read_answer(&mut d, &mut c);
        // raw and 15m by hand; 1m without a line: the planner's
        let f = storage::parse(&body);
        assert_eq!((f.auto, f.retention_auto, f.total_auto), ([false, true, false], [false, true, true], false));
        // a payload that does not decode changes nothing
        let mut bad = Vec::new();
        let at = proto::begin(&mut bad, req::SET_STORAGE);
        bad.extend_from_slice(b"budget.raw=lots\n");
        proto::end(&mut bad, at);
        c.write_all(&bad).unwrap();
        d.read_client(0);
        let (ty, body) = read_answer(&mut d, &mut c);
        assert_eq!((ty, String::from_utf8_lossy(&body).as_ref()), (resp::ERR, "Corrupt"));
        drop((c, d));
        // no config file to write
        let mut none = cfg.clone();
        none.config_path = std::path::PathBuf::new();
        let mut d = test_daemon(&none);
        assert_eq!(d.set_storage(&set), Err("SaveFailed"));
    }

    /// Each edit of the storage page (a row, the limit, `a`, ★auto) as
    /// the daemon writes and applies it: what it reports afterwards is
    /// what the page showed before `y`.
    #[cfg(feature = "storage")]
    #[test]
    fn storage_edits_are_applied_as_the_page_shows() {
        use crate::storageplan::{self as sp, Choice, RowVal, Total};
        const DAY: i64 = 86400;
        let (root, mut cfg) = test_cfg("dstorage-edits");
        let file = root.0.join("config.toml");
        cfg.config_path = file.clone();
        let mut d = test_daemon(&cfg);
        let mut c = attach(&mut d);
        fn facts(d: &mut Daemon, c: &mut LocalStream) -> sp::Input {
            let mut get = Vec::new();
            proto::empty_frame(&mut get, req::STORAGE);
            c.write_all(&get).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(d, c);
            assert_eq!(ty, resp::STORAGE);
            sp::Input::from_facts(&proto::storage::parse(&body))
        }
        fn apply(d: &mut Daemon, c: &mut LocalStream, i: &sp::Input, ch: &Choice) {
            let (st, auto) = sp::plan(i, ch).storage(ch);
            let mut put = Vec::new();
            proto::storage::set_frame(&mut put, &sp::settings(&st, auto));
            c.write_all(&put).unwrap();
            d.read_client(0);
            let (ty, body) = read_answer(d, c);
            assert_eq!(ty, resp::RELOADED, "{}", String::from_utf8_lossy(&body));
        }
        // what the page shows of a plan: the limit, each row's values and whose
        let shown = |p: &sp::Plan| (p.total, p.rows.map(|r| (sp::goes_back_text(r.days), sp::uses_text(r.proj), r.set)));
        let i = facts(&mut d, &mut c);
        assert_eq!(i.raw_every, 1.0, "the raw interval for the row's name");
        assert_eq!(Choice::current(&i), Choice::auto());
        // a row edit: raw back 90 days, the limit their sum
        let mut ch = Choice::current(&i);
        ch.edit_row(&i, 0, RowVal::Days(90 * DAY));
        let want = shown(&sp::plan(&i, &ch));
        apply(&mut d, &mut c, &i, &ch);
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("\nraw = 90\n") && text.contains(&format!("total = \"{}\"", sp::size_label(want.0))), "{text}");
        let i = facts(&mut d, &mut c);
        let ch = Choice::current(&i);
        assert_eq!(shown(&sp::plan(&i, &ch)), want, "{text}");
        assert!(!sp::changes(&i, &ch));
        // a limit edit: every row scaled to 1G
        let mut ch = Choice::current(&i);
        ch.set_limit(&i, Total::Size(1 << 30));
        let want = shown(&sp::plan(&i, &ch));
        apply(&mut d, &mut c, &i, &ch);
        let i = facts(&mut d, &mut c);
        assert_eq!(shown(&sp::plan(&i, &Choice::current(&i))), want, "{}", std::fs::read_to_string(&file).unwrap());
        assert_eq!(d.db.budgets.total, Some(1 << 30));
        // `a` on raw: the planner's within the limit
        let mut ch = Choice::current(&i);
        ch.edit_row(&i, 1, RowVal::Days(365 * DAY));
        ch.row_auto(&i, 0);
        let want = shown(&sp::plan(&i, &ch));
        apply(&mut d, &mut c, &i, &ch);
        let i = facts(&mut d, &mut c);
        assert_eq!(shown(&sp::plan(&i, &Choice::current(&i))), want, "{}", std::fs::read_to_string(&file).unwrap());
        // ★auto: everything the planner's again
        let mut ch = Choice::current(&i);
        ch.set_limit(&i, Total::Auto);
        apply(&mut d, &mut c, &i, &ch);
        let i = facts(&mut d, &mut c);
        assert_eq!(Choice::current(&i), Choice::auto(), "{}", std::fs::read_to_string(&file).unwrap());
    }

    /// With no `[budget]` at all the daemon applies the auto total (the
    /// recommendation for its disk and growth) and the planner's retention:
    /// longer than the default with the room spare, a time limit only at
    /// the tier's ceiling, the rest left to the total.
    #[cfg(feature = "storage")]
    #[test]
    fn no_budget_section_applies_the_auto_total_and_retention() {
        let (root, mut cfg) = test_cfg("dauto");
        cfg.config_path = root.0.join("none.toml");
        let now = sys::now();
        let hour = now - now.rem_euclid(3600);
        let raw = root.0.join("raw");
        sys::mkdirp(&raw).unwrap();
        // a week of 4 KiB hours (96 KiB a day), and two old hours: 200 days
        // (past raw's default 30 d, inside its 1 y ceiling) and 400 days
        let mut hours: Vec<i64> = (1..=8 * 24).map(|h| hour - h * 3600).collect();
        hours.extend([hour - 200 * 86400, hour - 400 * 86400]);
        for h in &hours {
            std::fs::write(raw.join(crate::store::chunk_name(*h)), vec![0u8; 4096]).unwrap();
        }
        let mut d = test_daemon(&cfg);
        let r = d.resolved.unwrap();
        assert!(r.auto.total && r.rec.notch == 1, "{r:?}");
        assert_eq!(d.db.budgets.total, Some(16 << 20), "16M holds this need (~12 MiB) and 10%");
        assert!(d.db.tiers.raw.retention > 30 * 86400, "spare room extends raw: {} d", d.db.tiers.raw.retention / 86400);
        assert_eq!(d.db.time_retention.map(|t| t[0]), Some(365 * 86400));
        d.build_info();
        let info = String::from_utf8_lossy(&d.info).into_owned();
        assert!(info.contains("\nstore.limit=auto\n") && info.contains("\nstore.total=") && info.contains(",16777216,"), "{info}");
        // the hourly pass: the 400-day hour goes (past the ceiling); the
        // 200-day one stays, though past raw's planned retention: the
        // total has room for it
        d.db.retention(now);
        let left = crate::store::list_chunks(&raw);
        assert!(!left.contains(&(hour - 400 * 86400)) && left.contains(&(hour - 200 * 86400)), "{}", left.len());
        assert_eq!(left.len(), 8 * 24 + 1);
        // a reload with the retention by hand makes it a time limit again
        std::fs::write(&cfg.config_path, "[retention]\nraw = 30\n").unwrap();
        let msg = d.reload().unwrap();
        assert!(msg.contains("retention raw 30 d,") && msg.contains("total 16M (auto)"), "{msg}");
        d.db.retention(now);
        assert_eq!(crate::store::list_chunks(&raw).len(), 8 * 24);
    }

    /// A new series (a filesystem, a GPU) rebuilds the info in the tick
    /// that sends the grown directory, not a minute later.
    #[test]
    fn a_new_series_rebuilds_the_info() {
        let (_root, cfg) = test_cfg("dinfogen");
        let mut d = test_daemon(&cfg);
        let mut t = sys::now();
        d.tick(t).unwrap();
        assert_eq!(d.info_gen, d.reg.generation);
        // Once startup collectors and async helper probes (e.g. macOS Wi-Fi
        // poller flipping `info_dirty()`) settle, an unchanged tick must skip
        // rebuilding the cached info.
        let mut quiet = false;
        for _ in 0..8 {
            t += 1;
            d.info.clear();
            let g = d.reg.generation;
            d.tick(t).unwrap();
            if d.info.is_empty() && d.reg.generation == g {
                quiet = true;
                break;
            }
        }
        assert!(quiet, "no rebuild while nothing changed");
        d.reg.add("x.new", 1);
        d.tick(t + 1).unwrap();
        assert_eq!(d.info_gen, d.reg.generation);
        assert!(String::from_utf8_lossy(&d.info).contains("\nproto=4\n"));
    }

    /// Every frame client `i` has been sent so far.
    pub(super) fn drain(d: &mut Daemon, i: usize, c: &mut LocalStream) -> Vec<(u8, Vec<u8>)> {
        d.clients[i].flush();
        c.set_read_timeout(Some(std::time::Duration::from_millis(20))).unwrap();
        let mut got = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        while let Ok(n) = c.read(&mut buf) {
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        let mut out = Vec::new();
        let mut p = &got[..];
        while p.len() >= 5 {
            let len = u32::from_le_bytes(p[..4].try_into().unwrap()) as usize;
            out.push((p[4], p[5..4 + len].to_vec()));
            p = &p[4 + len..];
        }
        out
    }

    /// A quarter-second interval: the info says `interval=0.25`, and each
    /// `L` carries its time to the millisecond. The store keeps the first
    /// sample of each second.
    #[test]
    fn subsecond_samples_carry_milliseconds() {
        let (_root, mut cfg) = test_cfg("dsubsec");
        (cfg.interval, cfg.subsec_ms) = crate::config::parse_interval("0.25").unwrap();
        assert_eq!(sample_period_ns(&cfg), 250_000_000);
        let mut d = test_daemon(&cfg);
        d.build_info();
        assert!(String::from_utf8_lossy(&d.info).contains(
            "
interval=0.25
"
        ));
        let mut c = attach(&mut d);
        let mut s = Vec::new();
        proto::subscribe_frame(&mut s);
        c.write_all(&s).unwrap();
        d.read_client(0);
        assert!(d.clients[0].subscribed);
        let t = sys::now();
        let mut appended = Vec::new();
        for (dt, ms) in [(0, 0), (0, 250), (0, 500), (0, 750), (1, 0), (1, 250)] {
            d.sample_ms = ms;
            d.tick(t + dt).unwrap();
            appended.push(d.stored_t);
        }
        assert_eq!(appended, [t, t, t, t, t + 1, t + 1], "one sample a second to the store");
        let lives: Vec<_> = drain(&mut d, 0, &mut c).into_iter().filter(|(ty, _)| *ty == resp::LIVE).map(|(_, p)| p).collect();
        assert_eq!(lives.len(), 6);
        let mut v = Vec::new();
        let times: Vec<_> = lives.iter().map(|p| proto::decode_live(p, &mut v).unwrap()).collect();
        let ms: Vec<i64> = times.iter().map(|x| x.unix_ms() - t * 1000).collect();
        assert_eq!(ms, [0, 250, 500, 750, 1000, 1250]);
    }

    /// After a suspend, `tick` runs with the overdue scheduled timestamp `t`,
    /// but the suspend mark must use the actual resume/read wall-clock time.
    #[test]
    fn suspend_mark_uses_actual_resume_time_not_overdue_tick() {
        let (_root, cfg) = test_cfg("dsuspend");
        let mut d = test_daemon(&cfg);
        let before = sys::now();
        let overdue_t = before - 3600;
        let asleep = d.asleep_ns + 3600 * 1_000_000_000;
        d.tick_with_asleep(overdue_t, asleep).unwrap();
        let after = sys::now();
        let susp: Vec<_> = d.marks.within(0, i64::MAX).into_iter().filter(|m| m.kind == proto::marks::MarkKind::Suspend).collect();
        assert_eq!(susp.len(), 1);
        let end = susp[0].end.expect("suspend end");
        assert!(end >= before && end <= after, "end={end} not in {before}..={after} (overdue={overdue_t})");
        assert_eq!(susp[0].t, end - 3600);
    }

    /// Under a second, a reading a collector takes now and then (Linux's
    /// process count, every 30 s) may come on a later sample of the
    /// second than the first: the store takes it into that second's slot,
    /// without overwriting what the first sample stored.
    #[cfg(feature = "storage")]
    #[test]
    fn subsecond_store_keeps_sparse_readings() {
        let (_root, mut cfg) = test_cfg("dsubsparse");
        cfg.subsec_ms = 250;
        let mut d = test_daemon(&cfg);
        let (a, b) = (d.reg.add("x.a", 1), d.reg.add("x.b", 1));
        // both seconds in one hour: one WAL
        let t = sys::now();
        let t = if (t + 1).rem_euclid(3600) == 0 { t - 2 } else { t };
        let put = |d: &mut Daemon, t: i64, va: i64, vb: i64| {
            d.sample.reset(d.reg.count(), t);
            d.sample.set(a, va);
            d.sample.set(b, vb);
            d.store_sample(t).unwrap();
        };
        put(&mut d, t, 1, MISSING);
        put(&mut d, t, 2, 7);
        put(&mut d, t, 4, 8);
        put(&mut d, t + 1, 3, MISSING);
        let res = d.db.query(&d.reg, &["x.a", "x.b"], t, t + 2, 1);
        let avg = |s: usize, i: usize| res.series[s].aggs[i].avg();
        assert_eq!((avg(0, 0), avg(0, 1)), (Some(1.0), Some(3.0)), "the first sample of each second");
        assert_eq!((avg(1, 0), avg(1, 1)), (Some(7.0), None), "the sparse reading of a later sample");
        // the same after the WAL is read back
        d.db.sync();
        let (mut db, reg) = crate::db::Db::read_wal(&cfg.data_dir, cfg.tiers).expect("the WAL of the open hour");
        let res = db.query(&reg, &["x.a", "x.b"], t, t + 2, 1);
        let avg = |s: usize, i: usize| res.series[s].aggs[i].avg();
        assert_eq!((avg(0, 0), avg(0, 1), avg(1, 0), avg(1, 1)), (Some(1.0), Some(3.0), Some(7.0), None));
    }

    /// With whole-second intervals nothing changes: `interval=1` and
    /// milliseconds of 0 for clients that ask.
    #[test]
    fn whole_second_intervals_keep_their_info() {
        let (_root, cfg) = test_cfg("dwhole");
        assert_eq!((interval_text(&cfg), sample_period_ns(&cfg)), ("1".to_string(), 1_000_000_000));
        let c2 = Config { interval: 2, ..cfg.clone() };
        assert_eq!((interval_text(&c2), sample_period_ns(&c2)), ("2".to_string(), 2_000_000_000));
        for (ms, txt) in [(100, "0.1"), (125, "0.125"), (200, "0.2"), (500, "0.5")] {
            let c = Config { subsec_ms: ms, ..cfg.clone() };
            assert_eq!(interval_text(&c), txt);
        }
    }

    #[cfg(feature = "storage")]
    #[test]
    fn startup_and_storage_facts_share_one_budget_scan() {
        let (root, mut cfg) = test_cfg("dsinglescan");
        cfg.config_path = root.0.join("none.toml");
        let now = sys::now();
        let hour = now - now.rem_euclid(3600);
        let raw = root.0.join("raw");
        sys::mkdirp(&raw).unwrap();
        for h in 1..=20 {
            std::fs::write(raw.join(crate::store::chunk_name(hour - h * 3600)), vec![0u8; 4096]).unwrap();
        }
        let mut d = test_daemon(&cfg);
        assert_eq!(d.db.scan_misses, 1, "replan() did one scan");
        d.db.retention(now);
        assert_eq!(d.db.scan_misses, 1, "retention() reused the cached scan");
        d.build_info();
        assert_eq!(d.db.scan_misses, 1, "build_info() reused the cached scan");
        let f = d.storage_facts();
        assert_eq!(d.db.scan_misses, 1, "storage_facts() reused the cached scan");
        assert_eq!(f.categories[0].files, 20);
        assert_eq!(f.categories[0].bytes, 20 * 4096);
        let info = String::from_utf8_lossy(&d.info);
        let oldest = hour - 20 * 3600;
        assert!(info.contains(&format!(",{oldest}\n")), "INFO emits 6th oldest field: {info}");
    }

    pub(super) fn pair_stream() -> (LocalStream, proto::Stream) {
        let (a, b) = LocalStream::pair().unwrap();
        (a, proto::Stream::Local(b))
    }
}

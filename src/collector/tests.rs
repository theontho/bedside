//! The collector against a source that serves real chunk files: a small
//! protocol server over a Unix socket (info, directory and live sample,
//! history queries answered by the store's own query code), whose clock
//! the tests set, so days of history and outages take no waiting.
use super::*;
use crate::codec::Put;
use crate::proto::{self, req, resp};
use crate::store::{QueryResult, TmpDir};
use bedside_proto::Bucket;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64};

fn never() -> bool {
    false
}

/// One round of a collector that has just started.
fn round(o: &Opts, stop: fn() -> bool) -> Vec<Result<Pulled, String>> {
    Rounds::default().round(o, stop)
}

/// What a source does wrong ([`Source::fault`]).
const NO_1M: u64 = 1;
const SHIFTED: u64 = 2;
const SILENT: u64 = 3;
const BLACKHOLE_AFTER_LIVE: u64 = 4;
const NO_1M_AND_NO_MARKS: u64 = 5;

/// The value the source holds for series `k` at minute `t`.
fn val(k: usize, t: i64) -> i32 {
    match k {
        0 => ((t / 60) % 1000) as i32,
        _ => 16000 + ((t / 3600) % 7) as i32,
    }
}

/// (the last is of a feature bedside no longer has)
const NAMES: [(&str, u32); 3] = [("cpu", 10), ("mem.total", 1), ("tok.cost", 1)];

/// Write the source's 1m and 15m tiers for `[from, to)` (whole minutes).
fn seed(root: &Path, from: i64, to: i64) {
    let mut scratch = crate::codec::Scratch::new();
    for tier in [copy::M1, copy::M15] {
        let iv = tier.interval as i64;
        let mut t = from - from.rem_euclid(iv);
        while t < to {
            let cstart = tier.chunk_start(t);
            let cend = (cstart + tier.chunk_secs as i64).min(to);
            let first = ((t - cstart) / iv) as usize;
            let cols: Vec<Vec<Bucket>> = (0..NAMES.len())
                .map(|k| {
                    let mut v = Vec::new();
                    let mut u = t;
                    while u < cend {
                        let x = val(k, u);
                        v.push(Bucket { n: iv as i32, min: x - 1, avg: x, max: x + 1 });
                        u += iv;
                    }
                    v
                })
                .collect();
            let pulled: Vec<store::Pulled> = NAMES.iter().zip(&cols).map(|(&(name, scale), b)| store::Pulled { name, scale, first, b, secs: &[] }).collect();
            store::merge_pulled(&mut scratch, root, &tier, cstart, &pulled).unwrap();
            t = cend;
        }
    }
}

/// A source daemon: answers `i`, `s`, `c`, `m`, and `j` from the chunk files
/// under `root`, at the time in `now`.
struct Source {
    root: PathBuf,
    sock: String,
    now: Arc<AtomicI64>,
    up: Arc<AtomicBool>,
    dials: Arc<AtomicU64>,
    /// Monotonic `sys::mono_ns()` of the latest accepted dial (0 if never dialed).
    last_dial_ns: Arc<AtomicU64>,
    queries: Arc<AtomicU64>,
    top_queries: Arc<AtomicU64>,
    /// one of the faults above (0: none)
    fault: Arc<AtomicU64>,
    /// its machine_id (0: none sent)
    machine: Arc<AtomicU64>,
    /// advertise `marks=1` and `top_procs=1` in INFO and serve `m` / `j`
    serve_extras: Arc<AtomicBool>,
    /// override `m1` retention on the source (0 = use `Tiers::default()`; -1 = no 1m retention)
    m1_ret_override: Arc<AtomicI64>,
    /// optional extra series count beyond `NAMES` (for multi-batch chunk tests)
    extra_series: Arc<AtomicU64>,
    /// if > 0, return `Server(Sys)` on the Nth `req::QUERY` (1-based)
    fail_query_at: Arc<AtomicU64>,
    /// if > 0, drop the socket on the Nth `req::QUERY` (1-based)
    close_query_at: Arc<AtomicU64>,
    /// if > 0, return `Server(Sys)` on the Nth `req::TOP_PROCS` (1-based)
    fail_top_at: Arc<AtomicU64>,
    /// if true, inject extra `DIRECTORY` + `LIVE` frames before each `req::QUERY` reply
    interleave_live: Arc<AtomicBool>,
    /// if true, shrink accepted socket SO_SNDBUF / SO_RCVBUF to 4096 B (simulates
    /// macOS's 8 KiB AF_UNIX buffer to catch bidirectional send/recv deadlocks)
    small_sock_buf: Arc<AtomicBool>,
}

impl Source {
    fn start(dir: &Path, now: i64) -> Source {
        Self::start_named(dir, "src-data", now)
    }

    fn start_named(dir: &Path, sub: &str, now: i64) -> Source {
        let root = dir.join(sub);
        // short: a Unix socket path has a length limit
        static N: AtomicU64 = AtomicU64::new(0);
        let sock = format!("/tmp/bsc-{}-{}.sock", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let s = Source {
            root,
            sock,
            now: Arc::new(AtomicI64::new(now)),
            up: Arc::new(AtomicBool::new(false)),
            dials: Arc::default(),
            last_dial_ns: Arc::default(),
            queries: Arc::default(),
            top_queries: Arc::default(),
            fault: Arc::default(),
            machine: Arc::default(),
            serve_extras: Arc::default(),
            m1_ret_override: Arc::default(),
            extra_series: Arc::default(),
            fail_query_at: Arc::default(),
            close_query_at: Arc::default(),
            fail_top_at: Arc::default(),
            interleave_live: Arc::default(),
            small_sock_buf: Arc::default(),
        };
        s.listen();
        s
    }

    fn listen(&self) {
        let _ = std::fs::remove_file(&self.sock);
        let l = crate::sys::LocalListener::bind(&self.sock).unwrap();
        l.set_nonblocking(true).unwrap();
        self.up.store(true, Ordering::SeqCst);
        let (root, now, up, dials, last_dial_ns, queries, top_queries, sock) = (
            self.root.clone(),
            self.now.clone(),
            self.up.clone(),
            self.dials.clone(),
            self.last_dial_ns.clone(),
            self.queries.clone(),
            self.top_queries.clone(),
            self.sock.clone(),
        );
        let (fault, machine, serve_extras, m1_ret_override, extra_series) =
            (self.fault.clone(), self.machine.clone(), self.serve_extras.clone(), self.m1_ret_override.clone(), self.extra_series.clone());
        let (fail_query_at, close_query_at, fail_top_at, interleave_live, small_sock_buf) =
            (self.fail_query_at.clone(), self.close_query_at.clone(), self.fail_top_at.clone(), self.interleave_live.clone(), self.small_sock_buf.clone());
        std::thread::spawn(move || {
            while up.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((c, _)) => {
                        dials.fetch_add(1, Ordering::SeqCst);
                        last_dial_ns.store(sys::mono_ns(), Ordering::SeqCst);
                        let (root, now, queries, top_queries) = (root.clone(), now.clone(), queries.clone(), top_queries.clone());
                        let cfg = ServeCfg {
                            fault: fault.load(Ordering::SeqCst),
                            machine: machine.load(Ordering::SeqCst),
                            serve_extras: serve_extras.load(Ordering::SeqCst),
                            m1_ret_override: m1_ret_override.load(Ordering::SeqCst),
                            extra_series: extra_series.load(Ordering::SeqCst) as usize,
                            fail_query_at: fail_query_at.load(Ordering::SeqCst),
                            close_query_at: close_query_at.load(Ordering::SeqCst),
                            fail_top_at: fail_top_at.load(Ordering::SeqCst),
                            interleave_live: interleave_live.load(Ordering::SeqCst),
                            small_sock_buf: small_sock_buf.load(Ordering::SeqCst),
                        };
                        std::thread::spawn(move || serve(c, &root, &now, &queries, &top_queries, cfg));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            drop(l);
            let _ = std::fs::remove_file(&sock);
        });
    }

    /// The daemon stops: its socket goes away.
    fn down(&self) {
        self.up.store(false, Ordering::SeqCst);
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while std::path::Path::new(&self.sock).exists() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn set_now(&self, t: i64) {
        self.now.store(t, Ordering::SeqCst);
    }

    fn query(&self, names: &[&str], start: i64, end: i64, step: u32) -> QueryResult {
        let now = self.now.load(Ordering::SeqCst);
        let tier = store::pick_tier(&store::Tiers::default(), start, step, now);
        let mut res = QueryResult::new(names, start, end, step, tier.name);
        store::query_files(&self.root, &tier, &mut res);
        res
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.down();
    }
}

#[derive(Clone, Copy)]
struct ServeCfg {
    fault: u64,
    machine: u64,
    serve_extras: bool,
    m1_ret_override: i64,
    extra_series: usize,
    fail_query_at: u64,
    close_query_at: u64,
    fail_top_at: u64,
    interleave_live: bool,
    small_sock_buf: bool,
}

fn write_directory(out: &mut Vec<u8>, extra_series: usize) {
    let at = proto::begin(out, resp::DIRECTORY);
    out.u32le(1);
    out.u16le((NAMES.len() + extra_series) as u16);
    for (n, sc) in NAMES {
        proto::str16(out, n);
        out.u32le(sc);
    }
    for i in 0..extra_series {
        proto::str16(out, &format!("c.{i}"));
        out.u32le(10);
    }
    proto::end(out, at);
}

fn serve(mut c: crate::sys::LocalStream, root: &Path, now: &AtomicI64, queries: &AtomicU64, top_queries: &AtomicU64, cfg: ServeCfg) {
    let _ = c.set_nonblocking(false);
    if cfg.small_sock_buf {
        use std::os::unix::io::AsRawFd;
        let fd = c.as_raw_fd();
        let sz: libc::c_int = 4096;
        // SAFETY: `fd` is a valid open socket and `sz` is a valid c_int.
        unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, (&raw const sz).cast(), std::mem::size_of_val(&sz) as libc::socklen_t);
            libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, (&raw const sz).cast(), std::mem::size_of_val(&sz) as libc::socklen_t);
        }
    }
    let mut blackholed = false;
    let mut conn_queries = 0u64;
    let mut conn_top_queries = 0u64;
    loop {
        let mut hdr = [0u8; 4];
        if c.read_exact(&mut hdr).is_err() {
            return;
        }
        let mut body = vec![0u8; u32::from_le_bytes(hdr) as usize];
        if c.read_exact(&mut body).is_err() {
            return;
        }
        if blackholed {
            continue;
        }
        let t = now.load(Ordering::SeqCst);
        let mut out = Vec::new();
        match body[0] {
            proto::auth::req::HELLO => proto::auth::challenge_frame(&mut out, proto::auth::Mode::Off, None),
            req::INFO => {
                let at = proto::begin(&mut out, resp::INFO);
                out.extend_from_slice(format!("clients=1 from pid {t}\nclients.full=0\n").as_bytes());
                let interval = if cfg.fault == SILENT { 3600 } else { 1 };
                out.extend_from_slice(format!("host=src\nversion=0.4.0\nproto={}\ninterval={interval}\nbaseline_watts=30\n", proto::VERSION).as_bytes());
                if cfg.serve_extras {
                    out.extend_from_slice(b"caps=marks,top-procs\n");
                }
                if cfg.machine != 0 {
                    out.extend_from_slice(format!("machine_id=m-{}\n", cfg.machine).as_bytes());
                }
                proto::end(&mut out, at);
            }
            req::SUBSCRIBE => {
                write_directory(&mut out, cfg.extra_series);
                if cfg.fault != SILENT {
                    proto::live_frame(&mut out, t * 1000, (0..(NAMES.len() + cfg.extra_series)).map(|k| val(k, t)));
                }
            }
            req::QUERY => {
                queries.fetch_add(1, Ordering::SeqCst);
                conn_queries += 1;
                if cfg.fault == BLACKHOLE_AFTER_LIVE {
                    blackholed = true;
                    continue;
                }
                if cfg.close_query_at > 0 && conn_queries == cfg.close_query_at {
                    return;
                }
                if cfg.interleave_live {
                    write_directory(&mut out, cfg.extra_series);
                    proto::live_frame(&mut out, t * 1000, (0..(NAMES.len() + cfg.extra_series)).map(|k| val(k, t)));
                }
                let mut r = crate::codec::Reader::new(&body[1..]);
                let (start, stop, step) = (r.i64le().unwrap(), r.i64le().unwrap(), r.u32le().unwrap());
                let n = r.u16le().unwrap();
                let names: Vec<String> = (0..n).map(|_| proto::read_str16(&mut r).unwrap().to_string()).collect();
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                let mut tiers = store::Tiers::default();
                if cfg.m1_ret_override != 0 {
                    tiers.m1.retention = cfg.m1_ret_override.max(0);
                    tiers.raw.retention = 0;
                }
                let tier = store::pick_tier(&tiers, start, step, t);
                let by = if cfg.fault == SHIFTED && step < 86400 { step as i64 } else { 0 };
                let mut res = QueryResult::new(&refs, start + by, stop + by, step, tier.name);
                store::query_files(root, &tier, &mut res);
                if (matches!(cfg.fault, NO_1M | NO_1M_AND_NO_MARKS) && step == 60) || (cfg.fail_query_at > 0 && conn_queries == cfg.fail_query_at) {
                    let at = proto::begin(&mut out, resp::ERR);
                    out.extend_from_slice(b"Sys");
                    proto::end(&mut out, at);
                    let _ = c.write_all(&out);
                    continue;
                }
                proto::history_frame(&mut out, &res, None).unwrap();
            }
            req::MARKS => {
                if cfg.fault == BLACKHOLE_AFTER_LIVE {
                    blackholed = true;
                    continue;
                }
                if cfg.fault == NO_1M_AND_NO_MARKS {
                    let at = proto::begin(&mut out, resp::ERR);
                    out.extend_from_slice(b"UnknownRequest");
                    proto::end(&mut out, at);
                } else {
                    let mut text = String::new();
                    proto::marks::write(&mut text, t, &[]);
                    let at = proto::begin(&mut out, resp::MARKS);
                    out.extend_from_slice(text.as_bytes());
                    proto::end(&mut out, at);
                }
            }
            req::TOP_PROCS => {
                top_queries.fetch_add(1, Ordering::SeqCst);
                conn_top_queries += 1;
                if cfg.fault == BLACKHOLE_AFTER_LIVE {
                    blackholed = true;
                    continue;
                }
                if cfg.fail_top_at > 0 && conn_top_queries == cfg.fail_top_at {
                    let at = proto::begin(&mut out, resp::ERR);
                    out.extend_from_slice(b"Sys");
                    proto::end(&mut out, at);
                    let _ = c.write_all(&out);
                    continue;
                }
                let mut r = crate::codec::Reader::new(&body[1..]);
                let (start, end) = (r.i64le().unwrap(), r.i64le().unwrap());
                let snaps = crate::top_procs::query_dir(&root.join(crate::top_procs::DIR), start, end).unwrap_or_default();
                let mut text = String::new();
                proto::top_procs::write(&mut text, t, &snaps);
                let at = proto::begin(&mut out, resp::TOP_PROCS);
                out.extend_from_slice(text.as_bytes());
                proto::end(&mut out, at);
            }
            _ => {
                let at = proto::begin(&mut out, resp::ERR);
                out.extend_from_slice(b"UnknownRequest");
                proto::end(&mut out, at);
            }
        }
        if c.write_all(&out).is_err() {
            return;
        }
    }
}

fn target(name: &str, src: &Source, machine_group: &str, disconnected: bool) -> Target {
    Target {
        name: name.into(),
        via: Via::Addr { addr: format!("unix:{}", src.sock), token: String::new() },
        m1_retention: 30 * 86400,
        m15_retention: 365 * 86400,
        machine_group: machine_group.into(),
        disconnected,
    }
}

fn opts_for(dir: &Path, targets: Vec<Target>, concurrency: usize) -> Opts {
    Opts {
        dir: dir.join("collector"),
        targets,
        every: 60,
        concurrency,
        budget: None,
        catchup: 7 * 86400,
        pause_ms: 0,
        m1_retention: 30 * 86400,
        m15_retention: 365 * 86400,
        // the sources' clocks are the tests'
        max_skew: i64::MAX,
        first_sample_timeout: None,
        req_timeout: None,
    }
}

fn opts(dir: &Path, src: &Source) -> Opts {
    opts_for(dir, vec![target("src", src, "", false)], 2)
}

fn state(o: &Opts) -> State {
    State::load(&o.dir.join("src"))
}

/// The buckets of an answer, comparable.
fn buckets(r: &QueryResult) -> Vec<Vec<(i64, i64, i64)>> {
    r.series.iter().map(|s| s.aggs.iter().map(|a| (a.n, if a.n > 0 { a.min } else { 0 }, if a.n > 0 { a.max } else { 0 })).collect()).collect()
}

fn copy_of(o: &Opts) -> copy::Copy {
    copy::open(&o.dir, "src").expect("a copy")
}

/// A week boundary (a 15-minute chunk's start) in the past.
const T0: i64 = 1_790_000_000 - 1_790_000_000 % (7 * 86400);

#[test]
fn incremental_pulls_copy_the_history_exactly_and_ask_only_for_whats_new() {
    let td = TmpDir::new("coll-inc");
    let src = Source::start(&td.0, T0 + 3 * 86400 + 600);
    seed(&src.root, T0, T0 + 3 * 86400 + 3600);
    let o = opts(&td.0, &src);
    let r = round(&o, never);
    let p = r[0].as_ref().unwrap();
    assert!(!p.behind, "{p:?}");
    assert_eq!(p.series, 2);
    let c = copy_of(&o);
    let saved = std::fs::read_to_string(o.dir.join("src/info")).unwrap();
    assert!(!saved.contains("clients") && saved.contains("host=src"), "{saved}");
    let names = ["cpu", "mem.total"];
    let (a, b) = (T0, T0 + 3 * 86400 + 480);
    let host_now = T0 + 3 * 86400 + 600;
    // every complete minute, the same buckets as the source's
    let want = src.query(&names, a, b, 60);
    let got = c.query(&names, a, b, 60, host_now);
    assert_eq!(got.tier, "1m");
    assert_eq!(buckets(&got), buckets(&want));
    assert!(buckets(&got)[0].iter().filter(|x| x.0 > 0).count() >= 3 * 1440 - 3);
    // and the 15-minute tier, over the same span
    assert_eq!(buckets(&c.query(&names, a, b - 900, 900, host_now)), buckets(&src.query(&names, a, b - 900, 900)));
    assert_eq!(c.interval(), 1);
    assert!(c.label(sys::now()).starts_with("collector copy, pulled "));

    // an hour on: the next round asks for it only
    src.set_now(T0 + 3 * 86400 + 3600);
    let q0 = src.queries.load(Ordering::SeqCst);
    let r = round(&o, never);
    let p = r[0].as_ref().unwrap();
    // one request per tier (no probe: the cursors are set)
    assert_eq!(p.requests, 2, "{p:?}");
    assert_eq!(src.queries.load(Ordering::SeqCst) - q0, 2);
    let st = State::load(&o.dir.join("src"));
    assert_eq!(st.next[0], T0 + 3 * 86400 + 3600 - 60, "the minute still filling is left for the next round");
    assert!(st.err.is_empty() && st.ok > 0 && st.host == "src");
    let c = copy_of(&o);
    let b2 = T0 + 3 * 86400 + 3600 - 60;
    assert_eq!(buckets(&c.query(&names, a, b2, 60, b2)), buckets(&src.query(&names, a, b2, 60)));
    // nothing new: no request
    let r = round(&o, never);
    assert_eq!(r[0].as_ref().unwrap().requests, 0);
}

#[test]
fn an_outage_is_caught_up_in_bounded_rounds_and_the_copy_survives_a_wiped_host() {
    let td = TmpDir::new("coll-out");
    let src = Source::start(&td.0, T0 + 86400);
    seed(&src.root, T0, T0 + 86400);
    let mut o = opts(&td.0, &src);
    o.catchup = 2 * 86400;
    assert!(round(&o, never)[0].is_ok());
    // down for ten days
    src.down();
    let r = round(&o, never);
    let e = r[0].as_ref().unwrap_err();
    assert!(!e.is_empty());
    assert_eq!(&State::load(&o.dir.join("src")).err, e);
    seed(&src.root, T0 + 86400, T0 + 11 * 86400);
    src.set_now(T0 + 11 * 86400);
    src.listen();
    // back: at most two days of 1-minute history a round
    let mut rounds = 0;
    loop {
        rounds += 1;
        let q0 = src.queries.load(Ordering::SeqCst);
        let r = round(&o, never);
        let p = r[0].as_ref().unwrap();
        // two day chunks of 1m, at most 30 days of 15m (5 week chunks)
        assert!(src.queries.load(Ordering::SeqCst) - q0 <= 2 + 6, "{p:?}");
        if !p.behind {
            break;
        }
        assert!(rounds < 10);
    }
    assert_eq!(rounds, 5, "ten days at two a round");
    let names = ["cpu", "mem.total"];
    let end = T0 + 11 * 86400 - 120;
    assert_eq!(buckets(&copy_of(&o).query(&names, T0, end, 60, end)), buckets(&src.query(&names, T0, end, 60)));
    assert!(State::load(&o.dir.join("src")).err.is_empty());

    // the host is wiped and starts again: the copy keeps what it had
    let before = buckets(&copy_of(&o).query(&names, T0, end, 60, end));
    let _ = std::fs::remove_dir_all(&src.root);
    seed(&src.root, T0 + 11 * 86400, T0 + 11 * 86400 + 600);
    src.set_now(T0 + 11 * 86400 + 600);
    assert!(round(&o, never)[0].is_ok());
    let c = copy_of(&o);
    assert_eq!(buckets(&c.query(&names, T0, end, 60, end)), before);
    assert!(c.query(&["cpu"], T0 + 11 * 86400, T0 + 11 * 86400 + 540, 60, end).series[0].aggs.iter().all(|a| a.n == 60));
}

#[test]
fn a_new_host_is_backfilled_from_where_its_history_starts() {
    let td = TmpDir::new("coll-new");
    // history from day 40 to day 45; the collector keeps 60 days of 1m
    let src = Source::start(&td.0, T0 + 45 * 86400);
    seed(&src.root, T0 + 40 * 86400 + 3600, T0 + 45 * 86400);
    let mut o = opts(&td.0, &src);
    o.targets[0].m1_retention = 60 * 86400;
    let r = round(&o, never);
    let p = r[0].as_ref().unwrap();
    // a probe per tier, then five or six day chunks and a week or two:
    // not sixty empty days
    assert!(p.requests <= 2 + 7 + 3, "{p:?}");
    assert!(!p.behind);
    let st = State::load(&o.dir.join("src"));
    assert!(st.next[0] > T0 + 44 * 86400);
    let first = store::list_chunks(&o.dir.join("src").join("1m"));
    assert_eq!(first.first(), Some(&(T0 + 40 * 86400)));
}

#[test]
fn retention_and_the_budget_remove_the_oldest_files_but_never_a_tiers_newest() {
    let td = TmpDir::new("coll-bud");
    let src = Source::start(&td.0, T0 + 20 * 86400);
    seed(&src.root, T0, T0 + 20 * 86400);
    let mut o = opts(&td.0, &src);
    o.catchup = 30 * 86400;
    assert!(!round(&o, never)[0].as_ref().unwrap().behind);
    let m1 = o.dir.join("src").join("1m");
    assert_eq!(store::list_chunks(&m1).len(), 20);
    let now = T0 + 20 * 86400;
    // retention: 10 days of 1m
    o.targets[0].m1_retention = 10 * 86400;
    assert_eq!(enforce(&o, now).files, 10);
    assert_eq!(store::list_chunks(&m1).first(), Some(&(T0 + 10 * 86400)));
    // a budget of a third of what is left: oldest first
    let total = |o: &Opts| usage(&o.dir).iter().map(|u| u.2).sum::<u64>();
    let all = total(&o);
    o.budget = Some(all / 3);
    let e = enforce(&o, now);
    assert!(e.files > 0 && e.bytes > 0 && e.over == 0, "{e:?}");
    assert!(total(&o) <= all / 3, "{} > {}", total(&o), all / 3);
    // the newest of each tier stays
    assert_eq!(store::list_chunks(&m1).last(), Some(&(T0 + 19 * 86400)));
    assert!(!store::list_chunks(&o.dir.join("src").join("15m")).is_empty());
    // a budget of nothing keeps exactly the newest file of each tier
    // (and says by how much that is too much)
    o.budget = Some(0);
    let e = enforce(&o, now);
    assert_eq!(e.over, total(&o));
    assert!(e.over > 0);
    assert_eq!(store::list_chunks(&m1).len(), 1);
    assert_eq!(store::list_chunks(&o.dir.join("src").join("15m")).len(), 1);
    // file names at the ends of time do not overflow
    std::fs::write(m1.join(store::chunk_name(i64::MAX - 5)), b"x").unwrap();
    std::fs::write(m1.join(store::chunk_name(i64::MAX - 4)), b"x").unwrap();
    enforce(&o, now);
    enforce(&o, i64::MIN);
    // a tier at 0 is not kept
    o.targets[0].m15_retention = 0;
    enforce(&o, now);
    assert!(store::list_chunks(&o.dir.join("src").join("15m")).is_empty());
}

/// This machine's clock jumps ahead by a year: the copies stay until a day
/// of history is stored at the new time.
#[test]
fn a_jump_of_the_clock_does_not_expire_the_copies() {
    let td = TmpDir::new("coll-jump");
    let src = Source::start(&td.0, T0 + 20 * 86400);
    seed(&src.root, T0, T0 + 20 * 86400);
    let mut o = opts(&td.0, &src);
    o.catchup = 30 * 86400;
    o.targets[0].m1_retention = 30 * 86400;
    round(&o, never)[0].as_ref().unwrap();
    let m1 = o.dir.join("src").join("1m");
    assert!(!copy_of(&o).names().iter().any(|n| n == "tok.cost"), "a removed feature's series is not pulled");
    let late = T0 + 385 * 86400;
    let e = enforce(&o, late);
    assert_eq!((e.files, store::list_chunks(&m1).len()), (0, 20));
    assert!(e.doubted > 360 * 86400, "{e:?}");
    // a quarter of an hour at the new time does not confirm it, however
    // much time the files it is in span
    seed(&o.dir.join("brief"), late - 900, late);
    let e = enforce(&o, late);
    assert_eq!((e.files, store::list_chunks(&m1).len()), (0, 20));
    assert!(e.doubted > 360 * 86400, "{e:?}");
    // another host's copy of that day confirms the time for all
    seed(&o.dir.join("other"), late - 86400, late);
    let e = enforce(&o, late);
    assert_eq!(e.doubted, 0);
    assert!(store::list_chunks(&m1).is_empty());
}

/// A host whose clock is wrong is refused, and says so; a cursor saved
/// while it was ahead does not stop the collection once it is right.
#[test]
fn a_host_with_a_wrong_clock_is_refused_and_recovers() {
    assert!(check_clock(1000, 1300, 300).is_ok() && check_clock(1300, 1000, 300).is_ok());
    assert_eq!(check_clock(1000 + 7200, 1000, 300).unwrap_err(), "its clock is 2h ahead of this machine's: not pulled until they agree");
    assert!(check_clock(1000, 1000 + 7200, 300).unwrap_err().contains("2h behind"));
    assert!(check_clock(i64::MAX, i64::MIN, 300).is_err() && check_clock(i64::MIN, 5, 300).is_err());
    let td = TmpDir::new("coll-clock");
    let src = Source::start(&td.0, T0 + 3 * 86400);
    seed(&src.root, T0, T0 + 3 * 86400);
    let mut o = opts(&td.0, &src);
    o.max_skew = MAX_SKEW;
    assert!(round(&o, never)[0].as_ref().unwrap_err().contains("behind"), "the source lives in the past");
    assert!(!o.dir.join("src").exists());
    o.max_skew = i64::MAX;
    assert!(round(&o, never)[0].is_ok());
    let good = state(&o);
    // the cursors of a round with the clock a month ahead, and damaged ones
    seed(&src.root, T0 + 3 * 86400, T0 + 4 * 86400);
    src.set_now(T0 + 4 * 86400);
    for bad in [[T0 + 40 * 86400; 2], [i64::MAX; 2], [T0 + 3 * 86400 + 7, -5]] {
        let _ = std::fs::remove_dir_all(o.dir.join("src").join("1m"));
        State { next: bad, ..good.clone() }.save(&o.dir.join("src")).unwrap();
        let r = round(&o, never);
        assert!(r[0].as_ref().unwrap().requests > 0, "{bad:?}");
        assert_eq!(state(&o).next, [T0 + 4 * 86400 - 60, T0 + 4 * 86400 - 900], "{bad:?}");
        let (a, b) = (T0 + 3 * 86400 + 60, T0 + 4 * 86400 - 60);
        assert_eq!(buckets(&copy_of(&o).query(&["cpu"], a, b, 60, b)), buckets(&src.query(&["cpu"], a, b, 60)), "{bad:?}");
    }
}

/// Deleting a copy's state file pulls the host's whole history again, into
/// the copy there is.
#[test]
fn without_its_state_file_a_host_is_pulled_from_the_start() {
    let td = TmpDir::new("coll-again");
    let src = Source::start(&td.0, T0 + 2 * 86400);
    seed(&src.root, T0 + 86400, T0 + 2 * 86400);
    let o = opts(&td.0, &src);
    assert!(round(&o, never)[0].is_ok());
    // the host's past changes (a restored backup)
    seed(&src.root, T0, T0 + 86400);
    assert_eq!(round(&o, never)[0].as_ref().unwrap().requests, 0);
    std::fs::remove_file(o.dir.join("src").join("state")).unwrap();
    assert!(round(&o, never)[0].is_ok());
    let (a, b) = (T0, T0 + 2 * 86400 - 120);
    assert_eq!(buckets(&copy_of(&o).query(&["cpu"], a, b, 60, b)), buckets(&src.query(&["cpu"], a, b, 60)));
}

#[test]
fn a_tier_that_fails_does_not_hold_up_the_other() {
    let td = TmpDir::new("coll-tiers");
    let src = Source::start(&td.0, T0 + 86400);
    seed(&src.root, T0, T0 + 86400);
    let o = opts(&td.0, &src);
    src.fault.store(NO_1M, Ordering::SeqCst);
    let r = round(&o, never);
    let e = r[0].as_ref().unwrap_err();
    assert!(e.starts_with("1m history: ") && !e.contains("15m"), "{e}");
    let st = state(&o);
    assert_eq!((st.next[1], &st.err, st.ok), (T0 + 86400 - 900, e, 0));
    assert!(st.next[0] <= T0);
    src.fault.store(0, Ordering::SeqCst);
    assert!(round(&o, never)[0].is_ok());
    assert_eq!(state(&o).next[0], T0 + 86400 - 60);
}

/// An answer that is not what was asked for is an error, and the span is
/// asked for again.
#[test]
fn a_mismatched_answer_does_not_move_the_cursor() {
    let td = TmpDir::new("coll-shift");
    let src = Source::start(&td.0, T0 + 86400);
    seed(&src.root, T0, T0 + 86400);
    let o = opts(&td.0, &src);
    src.fault.store(SHIFTED, Ordering::SeqCst);
    let r = round(&o, never);
    let e = r[0].as_ref().unwrap_err();
    assert!(e.contains("asked for") && e.contains("15m history"), "{e}");
    assert!(state(&o).next.iter().all(|&n| n <= T0), "{:?}", state(&o));
    src.fault.store(0, Ordering::SeqCst);
    assert!(round(&o, never)[0].is_ok());
    let (a, b) = (T0, T0 + 86400 - 60);
    assert_eq!(buckets(&copy_of(&o).query(&["cpu"], a, b, 60, b)), buckets(&src.query(&["cpu"], a, b, 60)));
}

#[test]
fn another_machine_under_the_name_is_refused() {
    let td = TmpDir::new("coll-mach");
    let src = Source::start(&td.0, T0 + 86400);
    seed(&src.root, T0, T0 + 2 * 86400);
    let o = opts(&td.0, &src);
    let id = |n| src.machine.store(n, Ordering::SeqCst);
    // an id that comes later is taken; one that is missing says nothing
    assert!(round(&o, never)[0].is_ok());
    id(1);
    assert!(round(&o, never)[0].is_ok());
    id(0);
    assert!(round(&o, never)[0].is_ok());
    let before = state(&o);
    assert_eq!(before.machine, "m-1");
    id(2);
    src.set_now(T0 + 2 * 86400);
    let r = round(&o, never);
    let e = r[0].as_ref().unwrap_err();
    assert!(e.contains("another machine") && e.contains("m-2, not m-1"), "{e}");
    let st = state(&o);
    assert_eq!((st.next, st.machine.as_str(), &st.err), (before.next, "m-1", e));
    // as the error says
    std::fs::remove_file(o.dir.join("src").join("state")).unwrap();
    assert!(round(&o, never)[0].is_ok());
    assert_eq!(state(&o).machine, "m-2");
}

/// A host that keeps failing is tried less often, its error is told once
/// also when it has no directory, and a silent one lets its worker go.
#[test]
fn failing_hosts_back_off() {
    assert_eq!([0, 1, 2, 3, 4, 40].map(|n| backoff(900, n)), [0, 0, 1800, 3600, 3600, 3600]);
    assert_eq!((backoff(7200, 9), backoff(i64::MAX, u32::MAX)), (7200, i64::MAX));
    let td = TmpDir::new("coll-back");
    let src = Source::start(&td.0, T0 + 86400);
    seed(&src.root, T0, T0 + 86400);
    let mut o = opts(&td.0, &src);
    o.first_sample_timeout = Some(Duration::from_millis(150));
    let rounds = Rounds::default();
    let health = || rounds.hosts.lock().unwrap()["src"].clone();
    src.fault.store(SILENT, Ordering::SeqCst);
    let t0 = std::time::Instant::now();
    let e = rounds.round(&o, never)[0].clone().unwrap_err();
    assert!(t0.elapsed() < Duration::from_secs(30), "waited for its interval");
    assert!(!o.dir.join("src").exists(), "never pulled: no directory");
    assert_eq!((health().fails, &health().err), (1, &e), "remembered, so not logged again");
    assert!(rounds.round(&o, never)[0].is_err());
    assert_eq!(health().fails, 2);
    // not due: not tried, the error stands
    src.fault.store(0, Ordering::SeqCst);
    assert_eq!(rounds.round(&o, never)[0].clone().unwrap_err(), e);
    assert_eq!(health().fails, 2);
    // due again
    rounds.hosts.lock().unwrap().get_mut("src").unwrap().tried_ns = 0;
    if sys::mono_ns() > 120_000_000_000 {
        assert!(rounds.round(&o, never)[0].is_ok());
        assert_eq!((health().fails, health().err), (0, String::new()));
    }
}

#[test]
fn summary_and_export_read_the_copy_when_the_host_is_down() {
    let td = TmpDir::new("coll-read");
    let now = sys::now();
    let start = now - now.rem_euclid(86400) - 2 * 86400;
    let src = Source::start(&td.0, now);
    seed(&src.root, start, now - 60);
    let o = opts(&td.0, &src);
    assert!(round(&o, never)[0].is_ok());
    src.down();
    let mut cfg = crate::config::Config::default();
    crate::config::apply(&mut cfg, &format!("[collector]\nhosts = [\"src\"]\ndir = \"{}\"\n[hosts]\nsrc = \"unix:{}\"\n", o.dir.display(), src.sock)).unwrap();
    cfg.data_dir = td.0.join("data");
    crate::config::finish(&mut cfg);
    let mut s = crate::report::Source::open(&cfg, Some("src")).unwrap();
    assert!(s.label.starts_with("src (collector copy, pulled "), "{}", s.label);
    assert_eq!(s.slot(start + 60, 60).unwrap(), 60);
    assert_eq!(s.slot(start - 30 * 86400, 60).unwrap(), 900, "older than the 1-minute tier: 15-minute buckets");
    assert!(s.names.iter().any(|n| n == "cpu"));
    let f = s.query(&["cpu"], start, start + 3600, 60).unwrap();
    assert_eq!(f.tier, "1m");
    assert!(f.series[0].buckets.iter().all(|b| b.n == 60));
    assert_eq!(f.series[0].buckets[5].avg, val(0, start + 300));
    // without [collector] the host is just unreachable
    let mut plain = cfg.clone();
    plain.collector.enabled = Some(false);
    assert!(crate::report::Source::open(&plain, Some("src")).is_err());
}

#[test]
fn config_targets_and_this_daemon_left_out() {
    let mut cfg = crate::config::Config::default();
    let text = "[api]\nlisten = [\"127.0.0.1:7777\"]\n[hosts]\nme = \"127.0.0.1:7777\"\nnas = { addr = \"nas:7777\", token = \"env:T\" }\npi = \"pi\"\n\
                [collector]\nevery = \"5m\"\nbudget = \"500M\"\nretention_1m = 14\n\
                [collector.host.pi]\nssh = \"pi.lan\"\nretention_15m = \"0\"\n[collector.host.extra]\naddr = \"10.0.0.9:7777\"\n";
    crate::config::apply(&mut cfg, text).unwrap();
    crate::config::finish(&mut cfg);
    let c = &cfg.collector;
    assert!(c.on());
    assert_eq!((c.every, c.budget, c.m1_retention), (300, Some(500 << 20), 14 * 86400));
    let t = targets(&cfg);
    let names: Vec<&str> = t.iter().map(|t| t.name.as_str()).collect();
    let by = |n: &str| t.iter().find(|t| t.name == n).unwrap();
    // without `net` the TCP [hosts] entries are dropped from the config
    if cfg!(feature = "net") {
        assert_eq!(names, ["nas", "pi", "extra"], "this daemon's own address is left out");
        assert_eq!(by("nas").via, Via::Addr { addr: "nas:7777".into(), token: "env:T".into() });
    } else {
        assert_eq!(names, ["pi", "extra"]);
    }
    assert_eq!(by("pi").via, Via::Ssh { host: "pi.lan".into(), shell: None, bin: String::new() });
    assert_eq!((by("pi").m1_retention, by("pi").m15_retention), (14 * 86400, 0));
    assert_eq!(by("extra").via, Via::Addr { addr: "10.0.0.9:7777".into(), token: String::new() });
    // ssh_shell and ssh_bin for Unix and Windows OpenSSH remotes
    {
        use bedside_client::transport::SshShell;
        let mut cfg_ssh = crate::config::Config::default();
        crate::config::apply(
            &mut cfg_ssh,
            "[collector.host.win1]\nssh = \"mac@minipc\"\nssh_shell = \"cmd\"\nssh_bin = \"C:\\\\Tools\\\\bedside.exe\"\n\
             [collector.host.win2]\nssh = \"mac@winbox\"\nssh_bin = \"C:\\\\Program Files\\\\Bedside\\\\bedside.exe\"\nssh_shell = \"powershell\"\n\
             [collector.host.lin]\nssh = \"lin.lan\"\nssh_shell = \"auto\"\n\
             [collector.host.mac]\nssh = \"mac.lan\"\nssh_shell = \"posix\"\nssh_bin = \"/opt/100%/bedside\"\n",
        )
        .unwrap();
        let ts = targets(&cfg_ssh);
        let find = |n: &str| ts.iter().find(|t| t.name == n).unwrap();
        assert_eq!(find("win1").via, Via::Ssh { host: "mac@minipc".into(), shell: Some(SshShell::Cmd), bin: r"C:\Tools\bedside.exe".into() });
        assert_eq!(
            find("win2").via,
            Via::Ssh { host: "mac@winbox".into(), shell: Some(SshShell::PowerShell), bin: r"C:\Program Files\Bedside\bedside.exe".into() }
        );
        assert_eq!(find("lin").via, Via::Ssh { host: "lin.lan".into(), shell: None, bin: String::new() });
        assert_eq!(find("mac").via, Via::Ssh { host: "mac.lan".into(), shell: Some(SshShell::Posix), bin: "/opt/100%/bedside".into() });
    }
    // a list picks hosts; another port of this machine is another daemon;
    // an address override keeps the [hosts] entry's token
    if cfg!(feature = "net") {
        let mut cfg3 = crate::config::Config::default();
        crate::config::apply(&mut cfg3, "[hosts]\nnas = { addr = \"nas:7777\", token = \"env:T\" }\n[collector.host.nas]\naddr = \"nas.lan:7777\"\n").unwrap();
        assert_eq!(targets(&cfg3)[0].via, Via::Addr { addr: "nas.lan:7777".into(), token: "env:T".into() });
        let mut cfg2 = crate::config::Config::default();
        crate::config::apply(&mut cfg2, "[api]\nlisten = [\"127.0.0.1:7777\"]\n[hosts]\na = \"127.0.0.1:7801\"\nb = \"b\"\n[collector]\nhosts = [\"a\"]\n")
            .unwrap();
        crate::config::finish(&mut cfg2);
        assert_eq!(targets(&cfg2).iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["a"]);
    }
    // off unless configured
    let mut none = crate::config::Config::default();
    crate::config::apply(&mut none, "[hosts]\na = \"a\"\n").unwrap();
    assert!(!none.collector.on());
    let mut off = crate::config::Config::default();
    crate::config::apply(&mut off, "[collector]\nenabled = false\nhosts = [\"a\"]\n").unwrap();
    assert!(!off.collector.on());
    for bad in [
        "[collector]\nevery = \"5s\"\n",
        "[collector]\nconcurrency = 0\n",
        "[collector.host.a b]\nssh = \"x\"\n",
        "[collector]\ncatchup = \"1m\"\n",
        "[collector.host.w]\nssh = \"w\"\nssh_shell = \"fish\"\n",
        "[collector.host.w]\nssh = \"w\"\nssh_shell = \"cmd\"\nssh_bin = \"C:\\\\a\\\" & calc\"\n",
        "[collector.host.w]\nssh = \"w\"\nssh_shell = \"cmd\"\nssh_bin = \"%COMSPEC%\\\\bedside.exe\"\n",
        "[collector.host.w]\nssh = \"w\"\nssh_shell = \"powershell\"\nssh_bin = \"C:\\\\a\\\"\\\\bedside.exe\"\n",
    ] {
        assert!(crate::config::apply(&mut crate::config::Config::default(), bad).is_err(), "{bad}");
    }
    // two names that one directory would serve on some volumes
    let mut case = crate::config::Config::default();
    crate::config::apply(&mut case, "[collector.host.Pi]\nssh = \"a\"\n[collector.host.pi]\nssh = \"b\"\n[collector.host.pi2]\nssh = \"c\"\n").unwrap();
    assert_eq!(targets(&case).iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["Pi", "pi2"]);
    assert_eq!(copy::dir_name("a b/../c"), "a%20b%2F..%2Fc");
    assert_eq!(copy::dir_name(".x"), "%2Ex");
    assert_ne!(copy::dir_name("lab one"), copy::dir_name("lab_one"));
    assert_eq!(copy::dir_name("gpu-box.lan"), "gpu-box.lan");
}

/// A copy without one of its tiers is read from the other at any step and
/// any start: a 1m-only copy answers a week's 15-minute query, and a
/// 15m-only copy's finest step is 15 minutes.
#[test]
fn a_copy_without_a_tier_is_read_from_the_other() {
    let td = TmpDir::new("coll-tier");
    let now = T0 + 7 * 86400;
    let only = |tier: Tier, name: &str| {
        let dir = td.0.join(name);
        let iv = tier.interval as i64;
        let from = now - 2 * 86400;
        let mut t = from;
        while t < now {
            let cstart = tier.chunk_start(t);
            let to = (cstart + tier.chunk_secs as i64).min(now);
            let b: Vec<Bucket> = (0..(to - t) / iv).map(|_| Bucket { n: iv as i32, min: 5, avg: 5, max: 5 }).collect();
            let p = [store::Pulled { name: "cpu", scale: 1, first: ((t - cstart) / iv) as usize, b: &b, secs: &[] }];
            store::merge_pulled(&mut crate::codec::Scratch::new(), &dir, &tier, cstart, &p).unwrap();
            t = to;
        }
        copy::open(&td.0, name).unwrap()
    };
    let c1 = only(copy::M1, "m1only");
    let r = c1.query(&["cpu"], now - 7 * 86400, now, 900, now);
    assert_eq!(r.tier, "1m");
    assert_eq!(r.series[0].aggs.iter().map(|a| a.n).sum::<i64>(), 2 * 86400);
    let c15 = only(copy::M15, "m15only");
    let t = store::pick_tier(&c15.tiers(now), now - 3600, 60, now);
    assert_eq!(t.interval, 900);
    let r = c15.query(&["cpu"], now - 7 * 86400, now, 60, now);
    assert_eq!(r.series[0].aggs.iter().map(|a| a.n).sum::<i64>(), 2 * 86400);
}

#[test]
fn targets_carry_machine_group_and_disconnected_from_hosts() {
    let mut cfg = crate::config::Config::default();
    let text = "[hosts]\n\
                win = { addr = \"unix:/tmp/win.sock\", machine = \"minipc\" }\n\
                lin = { addr = \"unix:/tmp/lin.sock\", machine = \"minipc\" }\n\
                old = { addr = \"unix:/tmp/old.sock\", machine = \"minipc\", disconnected = true }\n\
                solo = { addr = \"unix:/tmp/solo.sock\", machine = \"only\" }\n\
                tcp-win = { addr = \"10.0.0.10:7777\", machine = \"desk\" }\n\
                tcp-lin = { addr = \"10.0.0.11:7777\", machine = \"desk\", disconnected = true }\n\
                [collector]\n\
                enabled = true\n\
                [collector.host.lin]\n\
                ssh = \"lin.lan\"\n\
                [collector.host.tcp-win]\n\
                ssh = \"tcp-win.lan\"\n\
                [collector.host.tcp-lin]\n\
                ssh = \"tcp-lin.lan\"\n";
    crate::config::apply(&mut cfg, text).unwrap();
    crate::config::finish(&mut cfg);
    let ts = targets(&cfg);
    let by = |n: &str| ts.iter().find(|t| t.name == n).unwrap();
    assert_eq!((by("win").machine_group.as_str(), by("win").disconnected), ("minipc", false));
    assert_eq!((by("lin").machine_group.as_str(), by("lin").disconnected), ("minipc", false));
    assert_eq!(by("lin").via, Via::Ssh { host: "lin.lan".into(), shell: None, bin: String::new() });
    assert_eq!((by("old").machine_group.as_str(), by("old").disconnected), ("minipc", true));
    assert_eq!((by("solo").machine_group.as_str(), by("solo").disconnected), ("only", false));
    // TCP [hosts] entries with SSH overrides keep machine_group & disconnected
    // even in `--no-default-features --features collector` builds (no `net`).
    assert_eq!((by("tcp-win").machine_group.as_str(), by("tcp-win").disconnected), ("desk", false));
    assert_eq!(by("tcp-win").via, Via::Ssh { host: "tcp-win.lan".into(), shell: None, bin: String::new() });
    assert_eq!((by("tcp-lin").machine_group.as_str(), by("tcp-lin").disconnected), ("desk", true));
    assert_eq!(by("tcp-lin").via, Via::Ssh { host: "tcp-lin.lan".into(), shell: None, bin: String::new() });
}

#[test]
fn multiboot_2boot_pauses_offline_sibling_and_fails_over_instantly() {
    let td = TmpDir::new("coll-mb2");
    let win = Source::start_named(&td.0, "win-data", T0 + 86400);
    let lin = Source::start_named(&td.0, "lin-data", T0 + 86400);
    seed(&win.root, T0, T0 + 86400);
    seed(&lin.root, T0, T0 + 86400);
    // Keep lin listening as a dial-catching trap while win is live:
    // if collector ever races or dials a paused standby sibling, lin.dials > 0.
    let o = opts_for(&td.0, vec![target("win-box", &win, "box", false), target("lin-box", &lin, "box", false)], 4);
    let rounds = Rounds::default();

    // Round 1: win-box is live -> lin-box is skipped with 0 dials.
    let r1 = rounds.round(&o, never);
    assert!(r1[0].is_ok(), "{r1:?}");
    assert_eq!(r1[1].as_ref().unwrap_err(), "standby (win-box)");
    assert_eq!((win.dials.load(Ordering::SeqCst), lin.dials.load(Ordering::SeqCst)), (1, 0));
    assert!(!o.dir.join("lin-box").exists());

    // Rounds 2 & 3: steady state while win-box remains live -> 0 dials to lin-box.
    for round_n in 2..=3 {
        win.set_now(T0 + 86400 + round_n * 300);
        let r = rounds.round(&o, never);
        assert!(r[0].is_ok(), "round {round_n}: {r:?}");
        assert_eq!(r[1].as_ref().unwrap_err(), "standby (win-box)");
        assert_eq!(lin.dials.load(Ordering::SeqCst), 0, "round {round_n}: standby sibling must not be dialed");
    }
    assert_eq!(win.dials.load(Ordering::SeqCst), 3);

    // Simulate stale backoff on lin-box from an earlier outage to verify failover bypasses backoff.
    rounds.hosts.lock().unwrap().insert("lin-box".into(), Health { err: "old outage".into(), fails: 5, tried_ns: sys::mono_ns() });

    // Reboot Windows -> Linux: win goes down, lin has new history.
    win.down();
    seed(&lin.root, T0 + 86400, T0 + 2 * 86400);
    lin.set_now(T0 + 2 * 86400);

    // Round 4: win-box fails to connect -> immediately probes lin-box in the same round!
    let r4 = rounds.round(&o, never);
    assert_eq!(r4[0].as_ref().unwrap_err(), "standby (lin-box)");
    assert!(r4[1].is_ok(), "instant failover must collect lin-box without missing a round: {r4:?}");
    assert_eq!(lin.dials.load(Ordering::SeqCst), 1);
    assert!(copy::open(&o.dir, "lin-box").is_some());
    // Clean OS handover leaves win-box's state file free of stale connection errors.
    let win_st = State::load(&o.dir.join("win-box"));
    assert!(win_st.ok > 0 && win_st.err.is_empty(), "{win_st:?}");

    // Bring win's socket back up as a trap while lin stays live: round 5 must not dial win!
    win.listen();
    let win_dials_before = win.dials.load(Ordering::SeqCst);
    let r5 = rounds.round(&o, never);
    assert_eq!(r5[0].as_ref().unwrap_err(), "standby (lin-box)");
    assert!(r5[1].is_ok(), "{r5:?}");
    assert_eq!(win.dials.load(Ordering::SeqCst), win_dials_before, "win-box is now paused standby");
    assert_eq!(lin.dials.load(Ordering::SeqCst), 2);
}

#[test]
fn multiboot_3boot_pauses_siblings_and_fails_over_across_all_boots() {
    let td = TmpDir::new("coll-mb3");
    let lin = Source::start_named(&td.0, "lin-data", T0 + 86400);
    let win = Source::start_named(&td.0, "win-data", T0 + 86400);
    let arch = Source::start_named(&td.0, "arch-data", T0 + 86400);
    for s in [&lin, &win, &arch] {
        seed(&s.root, T0, T0 + 86400);
    }
    let o = opts_for(&td.0, vec![target("lin-box", &lin, "tri", false), target("win-box", &win, "tri", false), target("arch-box", &arch, "tri", false)], 8);
    let rounds = Rounds::default();

    // Round 1 (cold start): lin is down, win is up, arch is a trap listener.
    lin.down();
    let r1 = rounds.round(&o, never);
    assert_eq!(r1[0].as_ref().unwrap_err(), "standby (win-box)");
    assert!(r1[1].is_ok(), "{r1:?}");
    assert_eq!(r1[2].as_ref().unwrap_err(), "standby (win-box)");
    assert_eq!((lin.dials.load(Ordering::SeqCst), win.dials.load(Ordering::SeqCst), arch.dials.load(Ordering::SeqCst)), (0, 1, 0));

    // Round 2: bring lin up as a trap too -> ONLY win-box is dialed.
    lin.listen();
    let r2 = rounds.round(&o, never);
    assert_eq!(r2[0].as_ref().unwrap_err(), "standby (win-box)");
    assert!(r2[1].is_ok(), "{r2:?}");
    assert_eq!(r2[2].as_ref().unwrap_err(), "standby (win-box)");
    assert_eq!((lin.dials.load(Ordering::SeqCst), win.dials.load(Ordering::SeqCst), arch.dials.load(Ordering::SeqCst)), (0, 2, 0));

    // Round 3: reboot win -> arch (win and lin down, arch up) -> instant failover to 3rd OS!
    win.down();
    lin.down();
    let r3 = rounds.round(&o, never);
    assert_eq!(r3[0].as_ref().unwrap_err(), "standby (arch-box)");
    assert_eq!(r3[1].as_ref().unwrap_err(), "standby (arch-box)");
    assert!(r3[2].is_ok(), "{r3:?}");
    assert_eq!(arch.dials.load(Ordering::SeqCst), 1);

    // Round 4: bring both win and lin up as traps -> ONLY arch-box is dialed.
    win.listen();
    lin.listen();
    let r4 = rounds.round(&o, never);
    assert_eq!(r4[0].as_ref().unwrap_err(), "standby (arch-box)");
    assert_eq!(r4[1].as_ref().unwrap_err(), "standby (arch-box)");
    assert!(r4[2].is_ok(), "{r4:?}");
    assert_eq!((lin.dials.load(Ordering::SeqCst), win.dials.load(Ordering::SeqCst), arch.dials.load(Ordering::SeqCst)), (0, 2, 2));

    // Fresh daemon restart (`Rounds::default()`): most recently pulled OS (arch-box) is probed first!
    let mut win_st = State::load(&o.dir.join("win-box"));
    let mut arch_st = State::load(&o.dir.join("arch-box"));
    win_st.ok = 1000;
    arch_st.ok = 2000;
    win_st.save(&o.dir.join("win-box")).unwrap();
    arch_st.save(&o.dir.join("arch-box")).unwrap();
    let restarted = Rounds::default();
    let r_restart = restarted.round(&o, never);
    assert_eq!(r_restart[0].as_ref().unwrap_err(), "standby (arch-box)");
    assert_eq!(r_restart[1].as_ref().unwrap_err(), "standby (arch-box)");
    assert!(r_restart[2].is_ok(), "{r_restart:?}");
    assert_eq!((lin.dials.load(Ordering::SeqCst), win.dials.load(Ordering::SeqCst), arch.dials.load(Ordering::SeqCst)), (0, 2, 3));

    // Whole physical machine powered off: all 3 fail and errors are recorded with normal backoff.
    lin.down();
    win.down();
    arch.down();
    let r_off1 = restarted.round(&o, never);
    assert!(r_off1.iter().all(|r| r.is_err() && !r.as_ref().unwrap_err().starts_with("standby")), "{r_off1:?}");
    let r_off2 = restarted.round(&o, never);
    assert!(r_off2.iter().all(Result::is_err));
    {
        let h = restarted.hosts.lock().unwrap();
        assert_eq!((h["lin-box"].fails, h["win-box"].fails, h["arch-box"].fails), (2, 2, 2));
    }
    // Round while in backoff: even if lin comes back, backoff holds until due.
    lin.listen();
    let r_backoff = restarted.round(&o, never);
    assert!(r_backoff.iter().all(Result::is_err));
    assert_eq!(lin.dials.load(Ordering::SeqCst), 0);
}

#[test]
fn disconnected_hosts_and_single_host_machine_group_edge_cases() {
    let td = TmpDir::new("coll-disc");
    let solo = Source::start_named(&td.0, "solo-data", T0 + 86400);
    let disc = Source::start_named(&td.0, "disc-data", T0 + 86400);
    let win = Source::start_named(&td.0, "win-data", T0 + 86400);
    let lin = Source::start_named(&td.0, "lin-data", T0 + 86400);
    let arch = Source::start_named(&td.0, "arch-data", T0 + 86400);
    for s in [&solo, &disc, &win, &lin, &arch] {
        seed(&s.root, T0, T0 + 86400);
    }

    let o = opts_for(
        &td.0,
        vec![
            target("solo", &solo, "only-one", false),
            target("disc", &disc, "", true),
            target("win", &win, "box", false),
            target("lin", &lin, "box", false),
            target("arch", &arch, "box", true),
        ],
        8,
    );
    let rounds = Rounds::default();

    // Round 1: solo (single-host machine group) and win pull normally; disc and arch get 0 dials.
    let r1 = rounds.round(&o, never);
    assert!(r1[0].is_ok(), "{r1:?}");
    assert_eq!(r1[1].as_ref().unwrap_err(), "disconnected");
    assert!(r1[2].is_ok(), "{r1:?}");
    assert_eq!(r1[3].as_ref().unwrap_err(), "standby (win)");
    assert_eq!(r1[4].as_ref().unwrap_err(), "disconnected");
    assert_eq!(
        (
            solo.dials.load(Ordering::SeqCst),
            disc.dials.load(Ordering::SeqCst),
            win.dials.load(Ordering::SeqCst),
            lin.dials.load(Ordering::SeqCst),
            arch.dials.load(Ordering::SeqCst),
        ),
        (1, 0, 1, 0, 0)
    );
    assert!(!o.dir.join("disc").exists());
    assert!(!o.dir.join("arch").exists());

    // Failover when win and lin are BOTH down while disconnected arch IS listening:
    // arch must STILL never be dialed; solo failing records error and backs off normally.
    solo.down();
    win.down();
    lin.down();
    let r2 = rounds.round(&o, never);
    assert!(r2[0].is_err() && !r2[0].as_ref().unwrap_err().starts_with("standby"));
    assert_eq!(r2[1].as_ref().unwrap_err(), "disconnected");
    assert!(r2[2].is_err() && !r2[2].as_ref().unwrap_err().starts_with("standby"));
    assert!(r2[3].is_err() && !r2[3].as_ref().unwrap_err().starts_with("standby"));
    assert_eq!(r2[4].as_ref().unwrap_err(), "disconnected");
    assert_eq!((disc.dials.load(Ordering::SeqCst), arch.dials.load(Ordering::SeqCst)), (0, 0));
    assert!(!State::load(&o.dir.join("solo")).err.is_empty());
}

#[test]
fn multiboot_keeps_machine_id_copy_safety_intact() {
    let td = TmpDir::new("coll-mb-mid");
    let win = Source::start_named(&td.0, "win-data", T0 + 86400);
    let lin = Source::start_named(&td.0, "lin-data", T0 + 86400);
    seed(&win.root, T0, T0 + 2 * 86400);
    seed(&lin.root, T0, T0 + 2 * 86400);
    win.machine.store(1, Ordering::SeqCst);
    lin.machine.store(2, Ordering::SeqCst);
    let o = opts_for(&td.0, vec![target("win-box", &win, "box", false), target("lin-box", &lin, "box", false)], 4);
    let rounds = Rounds::default();

    // Round 1: win-box pulled with machine_id = m-1.
    lin.down();
    assert!(rounds.round(&o, never)[0].is_ok());
    let win_before = State::load(&o.dir.join("win-box"));
    assert_eq!(win_before.machine, "m-1");

    // Round 2: switch to lin-box (machine_id = m-2) -> distinct copy dir, no conflict.
    win.down();
    lin.listen();
    let r2 = rounds.round(&o, never);
    assert_eq!(r2[0].as_ref().unwrap_err(), "standby (lin-box)");
    assert!(r2[1].is_ok(), "{r2:?}");
    assert_eq!(State::load(&o.dir.join("lin-box")).machine, "m-2");

    // Round 3: reboot back to win-box, but its daemon now reports a different machine_id (m-99).
    // Copy-safety error must be surfaced and recorded (never hidden as standby).
    lin.down();
    win.machine.store(99, Ordering::SeqCst);
    win.set_now(T0 + 2 * 86400);
    win.listen();
    let r3 = rounds.round(&o, never);
    let e = r3[0].as_ref().unwrap_err();
    assert!(e.contains("another machine") && e.contains("m-99, not m-1"), "{e}");
    let win_after = State::load(&o.dir.join("win-box"));
    assert_eq!((win_after.next, win_after.machine.as_str(), &win_after.err), (win_before.next, "m-1", e));
}

#[test]
fn multiboot_post_connect_error_backoff_keeps_offline_sibling_quiet() {
    let td = TmpDir::new("coll-mb-err");
    let win = Source::start_named(&td.0, "win-data", T0 + 86400);
    let lin = Source::start_named(&td.0, "lin-data", T0 + 86400);
    seed(&win.root, T0, T0 + 86400);
    seed(&lin.root, T0, T0 + 86400);
    let o = opts_for(&td.0, vec![target("win-box", &win, "box", false), target("lin-box", &lin, "box", false)], 4);
    let rounds = Rounds::default();

    // First pull lin-box so it has an existing clean state file (ok > 0, err == "").
    win.down();
    assert!(rounds.round(&o, never)[1].is_ok());
    let lin_clean = State::load(&o.dir.join("lin-box"));
    assert!(lin_clean.ok > 0 && lin_clean.err.is_empty(), "{lin_clean:?}");

    // Reboot into a fresh win-box (st.ok == 0) that fails post-connect (NO_1M).
    lin.down();
    win.fault.store(NO_1M, Ordering::SeqCst);
    win.listen();

    // Round 1 (failover): win-box answers handshake and fails 1m tier (fails = 1);
    // lin-box stays quiet standby with clean state.
    let r1 = rounds.round(&o, never);
    let e = r1[0].as_ref().unwrap_err().clone();
    assert!(e.starts_with("1m history: "), "{e}");
    assert_eq!(r1[1].as_ref().unwrap_err(), "standby (win-box)");
    assert!(State::load(&o.dir.join("lin-box")).err.is_empty());

    // Bring lin up as a trap listener while win-box keeps failing post-connect.
    lin.listen();
    let lin_dials_before = lin.dials.load(Ordering::SeqCst);

    // Round 2: win-box is still remembered as active (despite st.ok == 0) -> probed
    // first, fails again (fails = 2 -> enters backoff), lin-box gets 0 dials.
    let r2 = rounds.round(&o, never);
    assert_eq!(r2[0].as_ref().unwrap_err(), &e);
    assert_eq!(r2[1].as_ref().unwrap_err(), "standby (win-box)");
    assert_eq!(lin.dials.load(Ordering::SeqCst), lin_dials_before);
    assert_eq!(rounds.hosts.lock().unwrap()["win-box"].fails, 2);

    // Round 3: win-box is now in backoff (!is_due) -> returns its post-connect error,
    // and lin-box STILL gets 0 dials and clean state!
    let win_dials_before = win.dials.load(Ordering::SeqCst);
    let r3 = rounds.round(&o, never);
    assert_eq!(r3[0].as_ref().unwrap_err(), &e);
    assert_eq!(r3[1].as_ref().unwrap_err(), "standby (win-box)");
    assert_eq!(win.dials.load(Ordering::SeqCst), win_dials_before);
    assert_eq!(lin.dials.load(Ordering::SeqCst), lin_dials_before);
    assert!(State::load(&o.dir.join("lin-box")).err.is_empty());

    // Once win-box's backoff expires and the machine reboots to lin-box, failover works!
    win.down();
    rounds.hosts.lock().unwrap().get_mut("win-box").unwrap().tried_ns = 0;
    if sys::mono_ns() > 120_000_000_000 {
        let r4 = rounds.round(&o, never);
        assert_eq!(r4[0].as_ref().unwrap_err(), "standby (lin-box)");
        assert!(r4[1].is_ok(), "{r4:?}");
        assert_eq!(lin.dials.load(Ordering::SeqCst), lin_dials_before + 1);
    }
}

#[test]
fn multiboot_stop_mid_failover_does_not_pollute_state() {
    static STOP_NOW: AtomicBool = AtomicBool::new(false);
    fn stop_now() -> bool {
        STOP_NOW.load(Ordering::SeqCst)
    }

    let td = TmpDir::new("coll-mb-stop");
    let win = Source::start_named(&td.0, "win-data", T0 + 86400);
    let lin = Source::start_named(&td.0, "lin-data", T0 + 86400);
    seed(&win.root, T0, T0 + 86400);
    seed(&lin.root, T0, T0 + 86400);
    let o = opts_for(&td.0, vec![target("win-box", &win, "box", false), target("lin-box", &lin, "box", false)], 4);
    let rounds = Rounds::default();

    // Round 1: establish win-box as active with clean state.
    assert!(rounds.round(&o, never)[0].is_ok());
    assert!(State::load(&o.dir.join("win-box")).err.is_empty());

    // Replace win's listener with one that accepts and immediately drops the socket
    // (failing HELLO handshake -> connected == false) while flipping STOP_NOW = true
    // to deterministically simulate daemon shutdown mid-failover.
    win.down();
    STOP_NOW.store(false, Ordering::SeqCst);
    let l = crate::sys::LocalListener::bind(&win.sock).unwrap();
    let stopper = std::thread::spawn(move || {
        if let Ok((conn, _)) = l.accept() {
            STOP_NOW.store(true, Ordering::SeqCst);
            drop(conn);
        }
    });

    let r2 = rounds.round(&o, stop_now);
    stopper.join().unwrap();
    let _ = std::fs::remove_file(&win.sock);

    assert_eq!(r2[0].as_ref().unwrap_err(), "not pulled (stopping)");
    assert_eq!(r2[1].as_ref().unwrap_err(), "not pulled (stopping)");
    assert_eq!(lin.dials.load(Ordering::SeqCst), 0);
    assert!(State::load(&o.dir.join("win-box")).err.is_empty(), "shutdown mid-failover must not write a connect error into win-box/state");
}

#[test]
fn last_hours_multi_host_skip_and_gap_fill_parity() {
    let td = TmpDir::new("coll-last-hours");
    let day = T0;
    let now = day + 12 * 3600 + 1800; // 12:30 UTC -> 13 hours (0..=12) <= now

    // Host A covers hours 0..5 and 6..=12 (missing hour 5), plus full previous day.
    let ha = td.0.join("ha");
    seed(&ha, day - 86400, day + 5 * 3600);
    seed(&ha, day + 6 * 3600, day + 13 * 3600);
    // Host B covers ONLY hour 5 (fills Host A's gap!).
    let hb = td.0.join("hb");
    seed(&hb, day + 5 * 3600, day + 6 * 3600);
    // Host C covers all hours 0..=12 (once A+B cover all 13 hours, C is redundant).
    let hc = td.0.join("hc");
    seed(&hc, day, day + 13 * 3600);

    let cats: Vec<crate::budget::Cat> = [&ha, &hb, &hc].into_iter().map(|h| crate::budget::tier_cat(h, &copy::M1, now)).collect();
    let got = disk::last_hours(&cats, now);
    // Must contain all 13 hours of `day` (including hour 5 from Host B!) plus the
    // 24 hours of `day - 86400` pulled in to reach JUMP_HOLDS (24).
    for h in 0..=12 {
        assert!(got.contains(&(day + h * 3600)), "missing hour {h} in {got:?}");
    }
    assert!(got.len() >= store::JUMP_HOLDS);

    // When Host A alone already covers every hour <= now in the partial day
    // (0..=12), a duplicate Host D chunk for the same day must be skipped
    // without even needing to read it (verified with a corrupt/unreadable file).
    let hd = td.0.join("hd");
    let hd_m1 = store::tier_dir(&hd, copy::M1.name);
    crate::sys::mkdirp(&hd_m1).unwrap();
    // Write a chunk whose header claims a completely different extra hour if it
    // were ever opened, to prove Host D is skipped when Host C already covered
    // every hour in [day, day + 86400) <= now.
    let mut s = crate::codec::Scratch::new();
    let mut cw = store::ChunkWriter::new(store::Kind::Rollup, day + 20 * 3600, 60, 1440);
    let ones = vec![1i64; 1440];
    cw.add_series(&mut s, "cpu", 10, &[&ones, &ones, &ones, &ones, &ones]).unwrap();
    std::fs::write(hd_m1.join(store::chunk_name(day)), cw.finish()).unwrap();

    // Only Host C (full 0..=12) + Host D (same day filename), NO previous day:
    // Host C covers all 13 hours <= now, so Host D must be skipped completely.
    let cats_skip = vec![crate::budget::tier_cat(&hc, &copy::M1, now), crate::budget::tier_cat(&hd, &copy::M1, now)];
    let got_skip = disk::last_hours(&cats_skip, now);
    let want_skip: Vec<i64> = (0..=12).map(|h| day + h * 3600).collect();
    assert_eq!(got_skip, want_skip);

    // Boundary checks: now == day (1 hour), now == day + 3599 (still 1 hour),
    // now == day + 3600 (2 hours), and now == i64::MIN (empty).
    assert_eq!(disk::last_hours(&cats_skip, day), vec![day]);
    assert_eq!(disk::last_hours(&cats_skip, day + 3599), vec![day]);
    assert_eq!(disk::last_hours(&cats_skip, day + 3600), vec![day, day + 3600]);
    assert!(disk::last_hours(&cats_skip, i64::MIN).is_empty());
}

/// A dead/blackholed socket aborts after the FIRST request timeout instead of
/// burning 4x REQ_TIMEOUT across 1m, 15m, marks, and top_procs on the same
/// dead connection.
#[test]
fn dead_socket_aborts_after_first_timeout_without_reusing_socket() {
    let td = TmpDir::new("coll-dead");
    let src = Source::start(&td.0, T0 + 86400);
    src.serve_extras.store(true, Ordering::SeqCst);
    src.fault.store(BLACKHOLE_AFTER_LIVE, Ordering::SeqCst);
    let mut o = opts(&td.0, &src);
    o.req_timeout = Some(Duration::from_millis(200));

    let t0 = std::time::Instant::now();
    let r = round(&o, never);
    let elapsed = t0.elapsed();

    let err = r[0].as_ref().unwrap_err();
    assert!(err.contains("timed out"), "{err}");
    // Must abort after ~1x timeout (200ms), never 4x (800ms+).
    assert!(elapsed < Duration::from_millis(650), "reused dead socket across multiple timeouts: elapsed={elapsed:?}, err={err}");
    // Remaining endpoints must not have been retried after the first timeout.
    assert!(!err.contains("15m history") && !err.contains("marks") && !err.contains("top_procs"), "unexpected follow-up endpoint errors: {err}");
}

/// A protocol-level `ConnError::Server` refusal on 1m and marks keeps the
/// connection synchronized so 15m and top_procs still complete cleanly.
#[test]
fn server_refusal_continues_to_other_endpoints_and_keeps_stream_in_sync() {
    let td = TmpDir::new("coll-srv-refuse");
    let src = Source::start(&td.0, T0 + 86400);
    seed(&src.root, T0, T0 + 86400);
    src.serve_extras.store(true, Ordering::SeqCst);
    src.fault.store(NO_1M_AND_NO_MARKS, Ordering::SeqCst);

    let snap = proto::top_procs::TopSnapshot::new(T0 + 3600, vec![proto::top_procs::TopProc::new(100, "mac", "worker").with_cpu(12.5)]);
    crate::top_procs::merge_snapshots(&src.root.join(crate::top_procs::DIR), &[snap]).unwrap();

    let o = opts(&td.0, &src);
    let r = round(&o, never);
    let err = r[0].as_ref().unwrap_err();
    assert!(err.contains("1m history:") && err.contains("marks:") && !err.contains("15m") && !err.contains("top_procs"), "{err}");

    let st = state(&o);
    assert_eq!(st.next[1], T0 + 86400 - 900, "15m tier must succeed after 1m Server error");
    assert_eq!(st.next_top, T0 + 86400, "top_procs must succeed after marks Server error");
    let pulled_top = crate::top_procs::query_dir(&o.dir.join("src").join(crate::top_procs::DIR), T0, T0 + 86400).unwrap();
    assert_eq!(pulled_top.len(), 1);
    assert_eq!(pulled_top[0].t, T0 + 3600);
}

/// Previously-healthy hosts are scheduled ahead of hosts that failed/timed out
/// in an earlier round (and after a daemon restart via `state.err`), so healthy
/// hosts are not starved behind stalled peers.
#[test]
fn healthy_hosts_scheduled_ahead_of_previously_failing_hosts() {
    let td = TmpDir::new("coll-sched");
    let bad0 = Source::start_named(&td.0, "b0", T0 + 86400);
    let bad1 = Source::start_named(&td.0, "b1", T0 + 86400);
    let good0 = Source::start_named(&td.0, "g0", T0 + 86400);
    let good1 = Source::start_named(&td.0, "g1", T0 + 86400);
    for s in [&good0, &good1] {
        seed(&s.root, T0, T0 + 86400);
    }
    bad0.fault.store(BLACKHOLE_AFTER_LIVE, Ordering::SeqCst);
    bad1.fault.store(BLACKHOLE_AFTER_LIVE, Ordering::SeqCst);

    // Use concurrency=1 so each host completes before the next is dialed,
    // eliminating accept-poll timing races between parallel workers.
    let mut o = opts_for(
        &td.0,
        vec![target("bad0", &bad0, "", false), target("bad1", &bad1, "", false), target("good0", &good0, "", false), target("good1", &good1, "", false)],
        1,
    );
    o.req_timeout = Some(Duration::from_millis(120));
    let rounds = Rounds::default();

    // Round 1 (cold): bad0/bad1 fail once (fails == 1, still due in round 2).
    let r1 = rounds.round(&o, never);
    assert!(r1[0].is_err() && r1[1].is_err() && r1[2].is_ok() && r1[3].is_ok(), "{r1:?}");

    // Round 2 (in-memory Health): good0/good1 must be dialed BEFORE bad0/bad1.
    for s in [&bad0, &bad1, &good0, &good1] {
        s.last_dial_ns.store(0, Ordering::SeqCst);
    }
    let r2 = rounds.round(&o, never);
    assert!(r2[0].is_err() && r2[1].is_err() && r2[2].is_ok() && r2[3].is_ok(), "{r2:?}");
    let g_max = good0.last_dial_ns.load(Ordering::SeqCst).max(good1.last_dial_ns.load(Ordering::SeqCst));
    let b_min = bad0.last_dial_ns.load(Ordering::SeqCst).min(bad1.last_dial_ns.load(Ordering::SeqCst));
    assert!(g_max > 0 && b_min > 0 && g_max <= b_min, "healthy hosts must run ahead of previously failing hosts: g_max={g_max}, b_min={b_min}");

    // Round 3 (fresh Rounds after daemon restart, reading state.err from disk):
    // healthy hosts must STILL be scheduled first.
    let restarted = Rounds::default();
    for s in [&bad0, &bad1, &good0, &good1] {
        s.last_dial_ns.store(0, Ordering::SeqCst);
    }
    let r3 = restarted.round(&o, never);
    assert!(r3[0].is_err() && r3[1].is_err() && r3[2].is_ok() && r3[3].is_ok(), "{r3:?}");
    let g_max = good0.last_dial_ns.load(Ordering::SeqCst).max(good1.last_dial_ns.load(Ordering::SeqCst));
    let b_min = bad0.last_dial_ns.load(Ordering::SeqCst).min(bad1.last_dial_ns.load(Ordering::SeqCst));
    assert!(g_max > 0 && b_min > 0 && g_max <= b_min, "post-restart healthy hosts must run ahead of failing hosts: g_max={g_max}, b_min={b_min}");
}

/// `pull_top_procs_history` handles empty stores in 1 RTT, small stores in
/// 1 RTT, and dense (> MAX_SNAPSHOTS) stores losslessly via adaptive halving
/// (`16h` -> `8h` -> `4h`) + pipelining.
#[test]
fn top_procs_probe_empty_small_and_dense_adaptive_windowing() {
    let td = TmpDir::new("coll-top");
    let now = T0 + 30 * 86400;

    // 1. Empty store: 1 single `j` probe advances `next.top` across 30 days.
    let src_empty = Source::start_named(&td.0, "empty", now);
    src_empty.serve_extras.store(true, Ordering::SeqCst);
    let mut o_empty = opts(&td.0, &src_empty);
    o_empty.targets[0].m15_retention = 0;
    assert!(round(&o_empty, never)[0].is_ok());
    assert_eq!(src_empty.top_queries.load(Ordering::SeqCst), 1, "empty top_procs must finish in 1 RTT");
    assert_eq!(state(&o_empty).next_top, now);

    // 2. Small populated store (40 snapshots over 5 days <= 1024): 1 `j` probe merges all.
    let src_small = Source::start_named(&td.0, "small", now);
    src_small.serve_extras.store(true, Ordering::SeqCst);
    let small_snaps: Vec<proto::top_procs::TopSnapshot> = (0..40)
        .map(|i| proto::top_procs::TopSnapshot::new(now - 5 * 86400 + i * 3600, vec![proto::top_procs::TopProc::new(10 + i as i32, "u", "p").with_cpu(5.0)]))
        .collect();
    crate::top_procs::merge_snapshots(&src_small.root.join(crate::top_procs::DIR), &small_snaps).unwrap();
    let mut o_small = opts_for(&td.0, vec![target("small", &src_small, "", false)], 2);
    o_small.targets[0].m15_retention = 0;
    assert!(round(&o_small, never)[0].is_ok());
    assert_eq!(src_small.top_queries.load(Ordering::SeqCst), 1, "small top_procs must merge in 1 RTT");
    let got_small = crate::top_procs::query_dir(&o_small.dir.join("small").join(crate::top_procs::DIR), now - 30 * 86400, now).unwrap();
    assert_eq!(got_small.len(), 40);
    assert_eq!(State::load(&o_small.dir.join("small")).next_top, now);

    // 3. Dense store (2,600 snapshots at 24s cadence over ~17.3h > MAX_SNAPSHOTS=2048):
    // probe detects truncation, jumps to snapshots[0].t, halves 16h -> 8h -> 4h,
    // and pipelines remaining windows with zero snapshot loss.
    let src_dense = Source::start_named(&td.0, "dense", now);
    src_dense.serve_extras.store(true, Ordering::SeqCst);
    let dense_start = now - 20 * 3600;
    let dense_count = 2600usize;
    let dense_snaps: Vec<proto::top_procs::TopSnapshot> = (0..dense_count)
        .map(|i| proto::top_procs::TopSnapshot::new(dense_start + (i as i64) * 24, vec![proto::top_procs::TopProc::new(100, "u", "busy").with_cpu(50.0)]))
        .collect();
    crate::top_procs::merge_snapshots(&src_dense.root.join(crate::top_procs::DIR), &dense_snaps).unwrap();
    let mut o_dense = opts_for(&td.0, vec![target("dense", &src_dense, "", false)], 2);
    o_dense.targets[0].m15_retention = 0;
    assert!(round(&o_dense, never)[0].is_ok());

    // Count every distinct timestamp written to disk across the collected TSV files.
    let top_dir = o_dense.dir.join("dense").join(crate::top_procs::DIR);
    let mut collected_ts = std::collections::HashSet::new();
    for (_, fname, _) in crate::top_procs::list_day_files(&top_dir) {
        let txt = std::fs::read_to_string(top_dir.join(fname)).unwrap();
        for line in txt.lines() {
            if let Some(ts) = line.split('\t').next().and_then(|s| s.parse::<i64>().ok()) {
                collected_ts.insert(ts);
            }
        }
    }
    assert_eq!(collected_ts.len(), dense_count, "adaptive windowing must preserve 100% of snapshots without downsampling loss");
    assert!(src_dense.top_queries.load(Ordering::SeqCst) <= 12, "queries={}", src_dense.top_queries.load(Ordering::SeqCst));
}

/// When the remote host keeps less `1m` history than `15m` history, `1m` pulls
/// binary-search past `15m`-backed days in ~log2(days) tiny 1-bucket probes
/// (on cold start, on zero-1m hosts, and after long outages).
#[test]
fn one_minute_probe_binary_searches_past_15m_backed_days() {
    let td = TmpDir::new("coll-1m-bsearch");
    let now = T0 + 60 * 86400 + 3600;
    let src = Source::start(&td.0, now);
    // 60 days of 15m history, only 7 days of 1m retention on the remote host.
    let mut scratch = crate::codec::Scratch::new();
    let mut t = T0;
    while t < now {
        let cstart = copy::M15.chunk_start(t);
        let cend = (cstart + copy::M15.chunk_secs as i64).min(now);
        let first = ((t - cstart) / 900) as usize;
        let b: Vec<Bucket> = (0..(cend - t) / 900).map(|_| Bucket { n: 900, min: 10, avg: 10, max: 10 }).collect();
        let pulled = [store::Pulled { name: "cpu", scale: 10, first, b: &b, secs: &[] }];
        store::merge_pulled(&mut scratch, &src.root, &copy::M15, cstart, &pulled).unwrap();
        t = cend;
    }
    seed(&src.root, now - 7 * 86400, now);
    src.m1_ret_override.store(7 * 86400, Ordering::SeqCst);

    // 1. Cold start: 60d collector 1m retention vs 7d remote 1m retention.
    let mut o = opts(&td.0, &src);
    o.targets[0].m1_retention = 60 * 86400;
    o.targets[0].m15_retention = 0;
    o.catchup = 60 * 86400;
    let q0 = src.queries.load(Ordering::SeqCst);
    let r = round(&o, never);
    assert!(r[0].is_ok(), "{r:?}");
    let q_cold = src.queries.load(Ordering::SeqCst) - q0;
    // Shared probe (1) + binary search (~8 tiny RPCs) + ~7 actual 1m day chunks << 61.
    assert!(q_cold <= 22, "expected binary search to skip 53 15m-backed days, got {q_cold} queries");
    let chunks = store::list_chunks(&o.dir.join("src").join("1m"));
    assert!(chunks.len() >= 6 && chunks.len() <= 8, "chunks={chunks:?}");

    // 2. Host with NO 1m retention at all: skips straight to done_to in <= 4 queries.
    let src_no1m = Source::start_named(&td.0, "no1m", now);
    std::fs::create_dir_all(src_no1m.root.join("15m")).unwrap();
    for entry in std::fs::read_dir(src.root.join("15m")).unwrap() {
        let ent = entry.unwrap();
        std::fs::copy(ent.path(), src_no1m.root.join("15m").join(ent.file_name())).unwrap();
    }
    src_no1m.m1_ret_override.store(-1, Ordering::SeqCst);
    let mut o_no1m = opts_for(&td.0, vec![target("no1m", &src_no1m, "", false)], 2);
    o_no1m.targets[0].m1_retention = 60 * 86400;
    o_no1m.targets[0].m15_retention = 0;
    o_no1m.catchup = 60 * 86400;
    assert!(round(&o_no1m, never)[0].is_ok());
    assert!(src_no1m.queries.load(Ordering::SeqCst) <= 4, "zero-1m host should skip in <= 4 queries, got {}", src_no1m.queries.load(Ordering::SeqCst));
    assert!(store::list_chunks(&o_no1m.dir.join("no1m").join("1m")).is_empty());

    // 3. Warm outage catch-up: cursor 40 days behind jumps past 33 15m-backed days.
    let _ = std::fs::remove_dir_all(o.dir.join("src").join("1m"));
    let mut st = state(&o);
    st.next[0] = now - 40 * 86400;
    st.save(&o.dir.join("src")).unwrap();
    let q1 = src.queries.load(Ordering::SeqCst);
    assert!(round(&o, never)[0].is_ok());
    let q_warm = src.queries.load(Ordering::SeqCst) - q1;
    assert!(q_warm <= 22, "warm catch-up should binary-search past 15m days, got {q_warm} queries");
    assert!(store::list_chunks(&o.dir.join("src").join("1m")).len() >= 6);
}

/// Multi-batch series chunks (>363 series per 1m day) coalesce into one write
/// per chunk and pipeline cleanly across chunks with both `pause_ms = 0` and
/// `pause_ms > 0`.
#[test]
fn multi_batch_chunk_coalesces_writes_and_pipelines_catchup() {
    let td = TmpDir::new("coll-multibatch");
    let now = T0 + 2 * 86400 + 600;
    let extra = 400usize;
    let src = Source::start(&td.0, now);
    src.extra_series.store(extra as u64, Ordering::SeqCst);

    // Seed 2 days of 1m data for cpu + 400 extra series (401 valid series -> 2 batches/day).
    let mut all_names: Vec<(String, u32)> = vec![("cpu".into(), 10), ("mem.total".into(), 1)];
    for i in 0..extra {
        all_names.push((format!("c.{i}"), 10));
    }
    let mut scratch = crate::codec::Scratch::new();
    for day in 0..2 {
        let cstart = T0 + day * 86400;
        let cols: Vec<Vec<Bucket>> = (0..all_names.len())
            .map(|k| (0..1440).map(|m| Bucket { n: 60, min: (k + m) as i32, avg: (k + m) as i32, max: (k + m) as i32 }).collect())
            .collect();
        let pulled: Vec<store::Pulled> =
            all_names.iter().zip(&cols).map(|((name, scale), b)| store::Pulled { name: name.as_str(), scale: *scale, first: 0, b, secs: &[] }).collect();
        store::merge_pulled(&mut scratch, &src.root, &copy::M1, cstart, &pulled).unwrap();
    }
    // Seed cpu into 15m so the day-level probe sees history starting at T0.
    let m15_b: Vec<Bucket> = (0..(2 * 86400 / 900)).map(|_| Bucket { n: 900, min: 1, avg: 1, max: 1 }).collect();
    let m15_p = [store::Pulled { name: "cpu", scale: 10, first: 0, b: &m15_b, secs: &[] }];
    store::merge_pulled(&mut scratch, &src.root, &copy::M15, copy::M15.chunk_start(T0), &m15_p).unwrap();

    // Verify both `pause_ms = 0` (full pipeline) and `pause_ms = 5` (paced pipeline).
    for pause_ms in [0u32, 5u32] {
        let sub_td = TmpDir::new(&format!("coll-mb-p{pause_ms}"));
        let mut o = opts(&sub_td.0, &src);
        o.targets[0].m15_retention = 0;
        o.pause_ms = pause_ms;
        let r = round(&o, never);
        let p = r[0].as_ref().unwrap();
        assert_eq!(p.series, 2 + extra);
        // 2 full days (2 batches each) + 1 partial day (1 batch) + probe = at least 5 requests.
        assert!(p.requests >= 5, "{p:?}");
        let c = copy_of(&o);
        // Check series spanning batch 0 (cpu, c.360) and batch 1 (c.363, c.399).
        let check = ["cpu", "c.360", "c.363", "c.399"];
        let got = c.query(&check, T0, T0 + 2 * 86400, 60, now);
        let want = src.query(&check, T0, T0 + 2 * 86400, 60);
        assert_eq!(buckets(&got), buckets(&want), "pause_ms={pause_ms}: multi-batch chunk parity mismatch");
    }
}

/// A `ConnError::Server` error mid-pipeline drains the rest of the in-flight
/// wave cleanly so the connection stays synchronized for the next tier, and
/// `st.next` advances only through the last contiguously merged chunk (never
/// skipping the failed chunk).
#[test]
fn mid_pipeline_server_error_drains_wave_and_keeps_cursor_at_last_contiguous_chunk() {
    let td = TmpDir::new("coll-mid-srv");
    let now = T0 + 5 * 86400 + 600;
    let src = Source::start(&td.0, now);
    seed(&src.root, T0, now);
    let o = opts(&td.0, &src);

    // Query #1 = shared probe (86400s), #2 = 1m tier check at lo,
    // #3 = 1m day 0, #4 = 1m day 1, #5 = 1m day 2 (FAIL with Server(Sys)!).
    // Meanwhile days 3, 4, 5 are already pipelined in flight behind day 2.
    src.fail_query_at.store(5, Ordering::SeqCst);
    let r1 = round(&o, never);
    let err = r1[0].as_ref().unwrap_err();
    assert!(err.starts_with("1m history: ") && !err.contains("15m"), "{err}");

    let st = state(&o);
    // Days 0 and 1 merged contiguously; day 2 failed so cursor stops at T0 + 2d.
    assert_eq!(st.next[0], T0 + 2 * 86400, "cursor must stop before failed chunk 2: {st:?}");
    // Connection stayed in sync after draining in-flight 1m wave: 15m succeeded!
    assert_eq!(st.next[1], (now - 4).div_euclid(900) * 900, "15m tier must succeed after mid-pipeline 1m Server error: {st:?}");

    // Clear fault: next round resumes cleanly from day 2 with exact parity.
    src.fail_query_at.store(0, Ordering::SeqCst);
    assert!(round(&o, never)[0].is_ok());
    let end = (now - 4).div_euclid(60) * 60;
    assert_eq!(state(&o).next[0], end);
    let names = ["cpu", "mem.total"];
    assert_eq!(buckets(&copy_of(&o).query(&names, T0, end, 60, now)), buckets(&src.query(&names, T0, end, 60)));
}

/// Partial multi-batch failure and mid-pipeline socket EOF never advance
/// `st.next` past an unmerged chunk, and a mid-pipeline EOF aborts without
/// retrying subsequent tiers on the dead socket.
#[test]
fn mid_pipeline_disconnect_and_partial_batch_failure_preserve_exact_cursor() {
    let td = TmpDir::new("coll-partial-eof");
    let now = T0 + 3 * 86400 + 600;
    let extra = 400usize;
    let src = Source::start(&td.0, now);
    src.extra_series.store(extra as u64, Ordering::SeqCst);

    let mut all_names: Vec<(String, u32)> = vec![("cpu".into(), 10), ("mem.total".into(), 1)];
    for i in 0..extra {
        all_names.push((format!("c.{i}"), 10));
    }
    let mut scratch = crate::codec::Scratch::new();
    for day in 0..3 {
        let cstart = T0 + day * 86400;
        let cols: Vec<Vec<Bucket>> = (0..all_names.len())
            .map(|k| (0..1440).map(|m| Bucket { n: 60, min: (k + m) as i32, avg: (k + m) as i32, max: (k + m) as i32 }).collect())
            .collect();
        let pulled: Vec<store::Pulled> =
            all_names.iter().zip(&cols).map(|((name, scale), b)| store::Pulled { name: name.as_str(), scale: *scale, first: 0, b, secs: &[] }).collect();
        store::merge_pulled(&mut scratch, &src.root, &copy::M1, cstart, &pulled).unwrap();
    }
    let m15_b: Vec<Bucket> = (0..(3 * 86400 / 900)).map(|_| Bucket { n: 900, min: 7, avg: 7, max: 7 }).collect();
    let m15_p = [store::Pulled { name: "cpu", scale: 10, first: 0, b: &m15_b, secs: &[] }];
    store::merge_pulled(&mut scratch, &src.root, &copy::M15, copy::M15.chunk_start(T0), &m15_p).unwrap();

    // 1. Multi-batch partial failure:
    // #1 = shared probe, #2 = 1m tier check, #3/#4 = day 0 batch 0/1 (OK),
    // #5 = day 1 batch 0 (OK), #6 = day 1 batch 1 (FAIL with Server(Sys)!).
    let o = opts(&td.0, &src);
    src.fail_query_at.store(6, Ordering::SeqCst);
    let r1 = round(&o, never);
    let err = r1[0].as_ref().unwrap_err();
    assert!(err.starts_with("1m history: ") && !err.contains("15m"), "{err}");
    let st = state(&o);
    // Day 0 succeeded completely; day 1 batch 1 failed -> cursor MUST stay at T0 + 1d!
    assert_eq!(st.next[0], T0 + 86400, "partial multi-batch chunk must not advance cursor: {st:?}");
    // 15m still succeeded on the same connection.
    assert_eq!(st.next[1], (now - 4).div_euclid(900) * 900);

    // 2. Mid-pipeline EOF on a warm pull:
    // #1 = day 1 batch 0 (OK), #2 = day 1 batch 1 (OK -> advances to T0 + 2d),
    // #3 = day 2 batch 0 (socket closes!).
    src.fail_query_at.store(0, Ordering::SeqCst);
    src.close_query_at.store(3, Ordering::SeqCst);
    src.serve_extras.store(true, Ordering::SeqCst);
    let r2 = round(&o, never);
    let err2 = r2[0].as_ref().unwrap_err();
    assert!(err2.contains("1m history:") && !err2.contains("top_procs"), "EOF must abort without trying later endpoints: {err2}");
    assert_eq!(state(&o).next[0], T0 + 2 * 86400, "completed day 1 must persist before EOF on day 2");

    // 3. Clear faults -> finishes day 2 cleanly with exact parity across both batches.
    src.close_query_at.store(0, Ordering::SeqCst);
    assert!(round(&o, never)[0].is_ok());
    let check = ["cpu", "c.360", "c.363", "c.399"];
    assert_eq!(buckets(&copy_of(&o).query(&check, T0, T0 + 3 * 86400, 60, now)), buckets(&src.query(&check, T0, T0 + 3 * 86400, 60)));
}

/// Interleaved `LIVE` and `DIRECTORY` frames arriving mid-pipeline (including
/// during `wait_answer_ready` when `pause_ms > 0`) never corrupt answers or
/// desynchronize the pipelined stream.
#[test]
fn interleaved_live_and_directory_frames_during_paced_pipeline_do_not_corrupt_answers() {
    let td = TmpDir::new("coll-interleave");
    let now = T0 + 5 * 86400 + 600;
    let src = Source::start(&td.0, now);
    seed(&src.root, T0, now);
    src.interleave_live.store(true, Ordering::SeqCst);

    let mut o = opts(&td.0, &src);
    o.pause_ms = 5;
    let r = round(&o, never);
    assert!(r[0].is_ok(), "{r:?}");
    let end = (now - 4).div_euclid(60) * 60;
    let names = ["cpu", "mem.total"];
    assert_eq!(buckets(&copy_of(&o).query(&names, T0, end, 60, now)), buckets(&src.query(&names, T0, end, 60)));
}

/// `top_procs` pipelining handles both:
/// 1) a late density spike inside a pipelined 16h wave (first window sparse,
///    later window > 1024 snapshots -> drains wave, halves 16h -> 8h -> 4h,
///    preserves 100% of snapshots), and
/// 2) a mid-pipeline `Server(Sys)` error (keeps `st.next_top` strictly at the
///    last contiguously merged window and resumes cleanly on the next round).
#[test]
fn top_procs_mid_pipeline_server_error_and_late_density_spike_keep_cursor_contiguous() {
    let td = TmpDir::new("coll-top-adv");
    let now = T0 + 5 * 86400;
    let src = Source::start(&td.0, now);
    src.serve_extras.store(true, Ordering::SeqCst);

    // Day 0..1 (first 24h): sparse (1 snapshot/hour = 24 snapshots -> confirms 16h window!).
    // Day 1..2 (next 20h): dense (1 snapshot every 24s = 3,000 snapshots -> exceeds 1024 in 16h/8h!).
    let mut snaps = Vec::new();
    for h in 0..24 {
        snaps.push(proto::top_procs::TopSnapshot::new(T0 + h * 3600, vec![proto::top_procs::TopProc::new(10, "u", "idle").with_cpu(1.0)]));
    }
    let dense_start = T0 + 24 * 3600;
    for i in 0..3000 {
        snaps.push(proto::top_procs::TopSnapshot::new(dense_start + i * 24, vec![proto::top_procs::TopProc::new(20, "u", "spike").with_cpu(90.0)]));
    }
    let total_snaps = snaps.len();
    crate::top_procs::merge_snapshots(&src.root.join(crate::top_procs::DIR), &snaps).unwrap();

    // 1. Late density spike during pipelined 16h wave (start warm at T0 so Step 1
    // confirms 16h on the sparse first 16h, then Step 2 pipelines 16h windows and
    // hits the dense spike!).
    let mut o = opts(&td.0, &src);
    o.targets[0].m15_retention = 0;
    let st_init = State { next: [now, now], next_top: T0, ..State::default() };
    st_init.save(&o.dir.join("src")).unwrap();
    assert!(round(&o, never)[0].is_ok());
    let top_dir = o.dir.join("src").join(crate::top_procs::DIR);
    let count_ts = |d: &Path| {
        let mut set = std::collections::HashSet::new();
        for (_, fname, _) in crate::top_procs::list_day_files(d) {
            for line in std::fs::read_to_string(d.join(fname)).unwrap().lines() {
                if let Some(ts) = line.split('\t').next().and_then(|s| s.parse::<i64>().ok()) {
                    set.insert(ts);
                }
            }
        }
        set.len()
    };
    assert_eq!(count_ts(&top_dir), total_snaps, "late density spike in pipelined wave must remain 100% lossless");
    assert_eq!(state(&o).next_top, now);

    // 2. Mid-pipeline Server error on the 3rd `top_procs` request during a fresh warm pull:
    // #1 = [T0, T0+16h) (Step 1 confirm, OK -> next_top = T0+16h),
    // #2 = [T0+16h, T0+32h) (Step 2 wave[0], dense -> drains wave, halves to 8h? Or use sparse range!).
    let td2 = TmpDir::new("coll-top-err");
    let src2 = Source::start_named(&td2.0, "src2", now);
    src2.serve_extras.store(true, Ordering::SeqCst);
    let sparse: Vec<proto::top_procs::TopSnapshot> =
        (0..100).map(|h| proto::top_procs::TopSnapshot::new(T0 + h * 3600, vec![proto::top_procs::TopProc::new(1, "u", "p").with_cpu(2.0)])).collect();
    crate::top_procs::merge_snapshots(&src2.root.join(crate::top_procs::DIR), &sparse).unwrap();
    let mut o2 = opts_for(&td2.0, vec![target("src2", &src2, "", false)], 2);
    o2.targets[0].m15_retention = 0;
    State { next: [now, now], next_top: T0, ..State::default() }.save(&o2.dir.join("src2")).unwrap();

    // #1 = [T0, T0+16h) OK, #2 = [T0+16h, T0+32h) OK, #3 = [T0+32h, T0+48h) FAIL!
    src2.fail_top_at.store(3, Ordering::SeqCst);
    let r = round(&o2, never);
    assert!(r[0].as_ref().unwrap_err().contains("top_procs:"));
    assert_eq!(State::load(&o2.dir.join("src2")).next_top, T0 + 32 * 3600, "cursor must stop right before failed top_procs window #3");

    // Clear fault: next round resumes from T0 + 32h and finishes with all 100 snapshots!
    src2.fail_top_at.store(0, Ordering::SeqCst);
    assert!(round(&o2, never)[0].is_ok());
    assert_eq!(State::load(&o2.dir.join("src2")).next_top, now);
    assert_eq!(count_ts(&o2.dir.join("src2").join(crate::top_procs::DIR)), 100);
}

/// When a warm 1m pull starts on a 15m-backed day (`task.c_from`) and real 1m
/// history begins at the very next chunk (`task.c_to`), `find_1m_start` must
/// probe `task.c_to` and pull that day instead of silently skipping 24 hours.
#[test]
fn warm_1m_jump_does_not_skip_first_1m_day_at_c_to() {
    let td = TmpDir::new("coll-1m-cto");
    // 3 full days: Day 0 is 15m-only, Days 1 & 2 are 1m-backed (m1 retention = 2d).
    let now = T0 + 3 * 86400;
    let src = Source::start(&td.0, now);
    seed(&src.root, T0, now);
    src.m1_ret_override.store(2 * 86400, Ordering::SeqCst);

    let mut o = opts(&td.0, &src);
    o.targets[0].m1_retention = 10 * 86400;
    o.targets[0].m15_retention = 0;
    o.catchup = 10 * 86400;
    // Start warm at Day 0 (`T0`): Day 0 returns tier="15m", while `task.c_to`
    // (`T0 + 86400`, Day 1) is the very first 1m-backed day.
    State { next: [T0, 0], ..State::default() }.save(&o.dir.join("src")).unwrap();

    assert!(round(&o, never)[0].is_ok());
    let day1 = T0 + 86400;
    let day2 = T0 + 2 * 86400;
    let end = (now - 4).div_euclid(60) * 60;
    assert_eq!(state(&o).next[0], end);
    let chunks = store::list_chunks(&o.dir.join("src").join("1m"));
    assert!(chunks.contains(&day1), "Day 1 (`task.c_to`) must not be skipped on warm 1m jump: chunks={chunks:?}");
    assert!(chunks.contains(&day2), "Day 2 must be pulled: chunks={chunks:?}");
    let names = ["cpu", "mem.total"];
    assert_eq!(buckets(&copy_of(&o).query(&names, day1, end, 60, now)), buckets(&src.query(&names, day1, end, 60)));
}

/// Multi-batch pipelining over a constrained socket buffer (simulating macOS's
/// 8 KiB `AF_UNIX` default buffer) must never deadlock between blocking writes
/// and large daemon replies.
#[test]
fn small_socket_buffer_pipeline_does_not_deadlock() {
    let td = TmpDir::new("coll-small-buf");
    let now = T0 + 3 * 86400 + 600;
    let extra = 400usize;
    let src = Source::start(&td.0, now);
    src.extra_series.store(extra as u64, Ordering::SeqCst);
    src.small_sock_buf.store(true, Ordering::SeqCst);

    let mut all_names: Vec<(String, u32)> = vec![("cpu".into(), 10), ("mem.total".into(), 1)];
    for i in 0..extra {
        all_names.push((format!("c.{i}"), 10));
    }
    let mut scratch = crate::codec::Scratch::new();
    for day in 0..3 {
        let cstart = T0 + day * 86400;
        let cols: Vec<Vec<Bucket>> = (0..all_names.len())
            .map(|k| (0..1440).map(|m| Bucket { n: 60, min: (k + m) as i32, avg: (k + m) as i32, max: (k + m) as i32 }).collect())
            .collect();
        let pulled: Vec<store::Pulled> =
            all_names.iter().zip(&cols).map(|((name, scale), b)| store::Pulled { name: name.as_str(), scale: *scale, first: 0, b, secs: &[] }).collect();
        store::merge_pulled(&mut scratch, &src.root, &copy::M1, cstart, &pulled).unwrap();
    }
    let m15_b: Vec<Bucket> = (0..(3 * 86400 / 900)).map(|_| Bucket { n: 900, min: 3, avg: 3, max: 3 }).collect();
    let m15_p = [store::Pulled { name: "cpu", scale: 10, first: 0, b: &m15_b, secs: &[] }];
    store::merge_pulled(&mut scratch, &src.root, &copy::M15, copy::M15.chunk_start(T0), &m15_p).unwrap();

    let mut o = opts(&td.0, &src);
    o.targets[0].m15_retention = 0;
    o.req_timeout = Some(Duration::from_secs(5));
    let r = round(&o, never);
    assert!(r[0].is_ok(), "small socket buffer must not deadlock: {r:?}");
    let check = ["cpu", "c.360", "c.363", "c.399"];
    assert_eq!(buckets(&copy_of(&o).query(&check, T0, T0 + 3 * 86400, 60, now)), buckets(&src.query(&check, T0, T0 + 3 * 86400, 60)));
}

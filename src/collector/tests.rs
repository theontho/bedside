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

/// A source daemon: answers `i`, `s` and `c` from the chunk files under
/// `root`, at the time in `now`.
struct Source {
    root: PathBuf,
    sock: String,
    now: Arc<AtomicI64>,
    up: Arc<AtomicBool>,
    queries: Arc<AtomicU64>,
    /// one of the faults above (0: none)
    fault: Arc<AtomicU64>,
    /// its machine_id (0: none sent)
    machine: Arc<AtomicU64>,
}

impl Source {
    fn start(dir: &Path, now: i64) -> Source {
        let root = dir.join("src-data");
        // short: a Unix socket path has a length limit
        static N: AtomicU64 = AtomicU64::new(0);
        let sock = format!("/tmp/bsc-{}-{}.sock", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
        let s = Source {
            root,
            sock,
            now: Arc::new(AtomicI64::new(now)),
            up: Arc::new(AtomicBool::new(false)),
            queries: Arc::default(),
            fault: Arc::default(),
            machine: Arc::default(),
        };
        s.listen();
        s
    }

    fn listen(&self) {
        let _ = std::fs::remove_file(&self.sock);
        let l = crate::sys::LocalListener::bind(&self.sock).unwrap();
        l.set_nonblocking(true).unwrap();
        self.up.store(true, Ordering::SeqCst);
        let (root, now, up, queries, sock) = (self.root.clone(), self.now.clone(), self.up.clone(), self.queries.clone(), self.sock.clone());
        let (fault, machine) = (self.fault.clone(), self.machine.clone());
        std::thread::spawn(move || {
            while up.load(Ordering::SeqCst) {
                match l.accept() {
                    Ok((c, _)) => {
                        let (root, now, queries) = (root.clone(), now.clone(), queries.clone());
                        let (fault, machine) = (fault.load(Ordering::SeqCst), machine.load(Ordering::SeqCst));
                        std::thread::spawn(move || serve(c, &root, &now, &queries, fault, machine));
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

fn serve(mut c: crate::sys::LocalStream, root: &Path, now: &AtomicI64, queries: &AtomicU64, fault: u64, machine: u64) {
    let _ = c.set_nonblocking(false);
    loop {
        let mut hdr = [0u8; 4];
        if c.read_exact(&mut hdr).is_err() {
            return;
        }
        let mut body = vec![0u8; u32::from_le_bytes(hdr) as usize];
        if c.read_exact(&mut body).is_err() {
            return;
        }
        let t = now.load(Ordering::SeqCst);
        let mut out = Vec::new();
        match body[0] {
            proto::auth::req::HELLO => proto::auth::challenge_frame(&mut out, proto::auth::Mode::Off, None),
            req::INFO => {
                let at = proto::begin(&mut out, resp::INFO);
                out.extend_from_slice(format!("clients=1 from pid {t}\nclients.full=0\n").as_bytes());
                let interval = if fault == SILENT { 3600 } else { 1 };
                out.extend_from_slice(format!("host=src\nversion=0.4.0\nproto={}\ninterval={interval}\nbaseline_watts=30\n", proto::VERSION).as_bytes());
                if machine != 0 {
                    out.extend_from_slice(format!("machine_id=m-{machine}\n").as_bytes());
                }
                proto::end(&mut out, at);
            }
            req::SUBSCRIBE => {
                let at = proto::begin(&mut out, resp::DIRECTORY);
                out.u32le(1);
                out.u16le(NAMES.len() as u16);
                for (n, sc) in NAMES {
                    proto::str16(&mut out, n);
                    out.u32le(sc);
                }
                proto::end(&mut out, at);
                if fault != SILENT {
                    proto::live_frame(&mut out, t * 1000, (0..NAMES.len()).map(|k| val(k, t)));
                }
            }
            req::QUERY => {
                queries.fetch_add(1, Ordering::SeqCst);
                let mut r = crate::codec::Reader::new(&body[1..]);
                let (start, stop, step) = (r.i64le().unwrap(), r.i64le().unwrap(), r.u32le().unwrap());
                let n = r.u16le().unwrap();
                let names: Vec<String> = (0..n).map(|_| proto::read_str16(&mut r).unwrap().to_string()).collect();
                let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                let tier = store::pick_tier(&store::Tiers::default(), start, step, t);
                let by = if fault == SHIFTED && step < 86400 { step as i64 } else { 0 };
                let mut res = QueryResult::new(&refs, start + by, stop + by, step, tier.name);
                store::query_files(root, &tier, &mut res);
                if fault == NO_1M && step == 60 {
                    let at = proto::begin(&mut out, resp::ERR);
                    out.extend_from_slice(b"Sys");
                    proto::end(&mut out, at);
                    let _ = c.write_all(&out);
                    continue;
                }
                proto::history_frame(&mut out, &res, None).unwrap();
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

fn opts(dir: &Path, src: &Source) -> Opts {
    Opts {
        dir: dir.join("collector"),
        targets: vec![Target {
            name: "src".into(),
            via: Via::Addr { addr: format!("unix:{}", src.sock), token: String::new() },
            m1_retention: 30 * 86400,
            m15_retention: 365 * 86400,
        }],
        every: 60,
        concurrency: 2,
        budget: None,
        catchup: 7 * 86400,
        pause_ms: 0,
        m1_retention: 30 * 86400,
        m15_retention: 365 * 86400,
        // the sources' clocks are the tests'
        max_skew: i64::MAX,
    }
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
    let o = opts(&td.0, &src);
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

//! Opening a connection to a daemon off the UI thread, for the host view
//! and the fleet alike: the name lookup, the connect and the handshake run
//! on a thread, and the main loop takes the connection, ready for requests,
//! when it is there.

use crate::proto::{self, Conn, ConnError};
use crate::sys::{self, LocalStream};
use bedside_client::AuthError;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// How long an attempt may take before the host counts as not answering. Its
/// steps have limits of their own (3 s for each address, 10 s for the
/// handshake), the system's name lookup has none we can set.
const OPEN_MAX_NS: u64 = 15_000_000_000;
const HANDSHAKE_MS: u64 = 10_000;
/// Maximum concurrent connection-open worker threads shared across all
/// `Opener` instances (single-host view and up to `MAX_HOSTS` fleet hosts).
/// Bounded to avoid spawning 100+ threads / glibc allocator arenas while
/// keeping enough concurrency that a cluster of offline/blackholed hosts
/// cannot starve healthy hosts during `--dump` or interactive fleet open.
const MAX_OPEN_WORKERS: usize = 24;
/// Idle worker threads exit after this long with no queued jobs, returning
/// steady-state thread count to 1 once connects settle.
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

const JOB_QUEUED: u8 = 0;
const JOB_RUNNING: u8 = 1;
const JOB_CANCELLED: u8 = 2;

/// Whether a refused handshake is worth another try later: not a token that
/// is missing, rejected or unreadable, nor a daemon that cannot prove who it
/// is. Those stay until the setting changes.
pub(super) fn retryable(e: &AuthError) -> bool {
    !matches!(
        e,
        AuthError::Rejected
            | AuthError::Required
            | AuthError::NoToken
            | AuthError::NoRemote
            | AuthError::Key(_)
            | AuthError::NotEncrypted
            | AuthError::ServerProof
    )
}

/// The wait after a connection that was lost or not made, in ms: 1 s
/// doubling to 10 (single-host view, where the user is watching one host).
pub(super) fn lost_wait_ms(last: u64) -> u64 {
    last.saturating_mul(2).clamp(1000, 10_000)
}

/// The wait after a fleet host connection is lost or unreachable, in ms:
/// 2 s doubling up to 5 minutes so powered-off hosts do not hammer reconnects
/// forever.
pub(super) fn fleet_lost_wait_ms(last: u64) -> u64 {
    last.saturating_mul(2).clamp(2000, 300_000)
}

/// Once a fleet host's backoff reaches this threshold (16 s: after ~3 failed
/// attempts), it settles into the compact offline strip unless expanded (`o`).
pub(super) const FLEET_OFFLINE_FOLD_MS: u64 = 16_000;

/// The wait after a refusal worth retrying, in ms: 1 minute doubling to 5
/// when the daemon limits this address, else from 10 s.
pub(super) fn refused_wait_ms(last: u64, e: &AuthError) -> u64 {
    let first = if matches!(e, AuthError::RateLimited) { 60_000 } else { 10_000 };
    last.saturating_mul(2).clamp(first, 300_000)
}

/// A refusal in words.
pub(super) fn refusal(e: &AuthError) -> String {
    match e {
        AuthError::RateLimited => "too many failed attempts from this address".into(),
        e => proto::why(e),
    }
}

/// A trusted local hello may have reached only the diagnostic slot. Check
/// before either view commits a reconnect (resetting backoff and history).
/// Keep the normal INFO + subscribe pipeline unchanged, including over TCP.
fn open(addr: &str, token: &str) -> Result<Conn, ConnError> {
    let mut cn = crate::auth::authenticate(Conn::new(proto::connect(addr)?), token, HANDSHAKE_MS)?;
    if matches!(cn.stream(), proto::Stream::Local(_)) {
        let mut b = Vec::new();
        proto::empty_frame(&mut b, proto::req::INFO);
        let info = cn.request(&b, proto::resp::INFO, proto::ms(3000))?;
        if proto::diagnostic_info(&info) {
            return Err(ConnError::Server(bedside_client::ServerError::Full));
        }
    }
    // Release any small handshake buffer on this worker thread before handing
    // the connection to the UI thread, so worker allocator arenas retain no
    // long-lived buffers.
    cn.trim_empty_buf();
    Ok(cn)
}

enum JobWork {
    Connect {
        addr: String,
        token: String,
    },
    #[cfg(test)]
    Custom(Box<dyn FnOnce() -> Result<Conn, ConnError> + Send>),
}

impl JobWork {
    fn run(self) -> Result<Conn, ConnError> {
        match self {
            JobWork::Connect { addr, token } => open(&addr, &token),
            #[cfg(test)]
            JobWork::Custom(f) => f(),
        }
    }
}

struct OpenJob {
    work: JobWork,
    tx: Sender<Result<Conn, ConnError>>,
    wake: Option<LocalStream>,
    state: Arc<AtomicU8>,
}

struct PoolState {
    queue: VecDeque<OpenJob>,
    workers: usize,
    idle: usize,
}

struct OpenPool {
    state: Mutex<PoolState>,
    cv: Condvar,
    max_workers: usize,
    idle_timeout: Duration,
}

impl OpenPool {
    fn new(max_workers: usize, idle_timeout: Duration) -> Arc<OpenPool> {
        Arc::new(OpenPool {
            state: Mutex::new(PoolState { queue: VecDeque::new(), workers: 0, idle: 0 }),
            cv: Condvar::new(),
            max_workers: max_workers.max(1),
            idle_timeout,
        })
    }

    fn enqueue(self: &Arc<Self>, job: OpenJob) {
        let need_spawn = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.queue.push_back(job);
            if st.queue.len() > st.idle && st.workers < self.max_workers {
                st.workers += 1;
                true
            } else {
                self.cv.notify_one();
                false
            }
        };
        if !need_spawn {
            return;
        }
        let pool = Arc::clone(self);
        if std::thread::Builder::new().name("open".into()).stack_size(512 << 10).spawn(move || pool.worker_loop()).is_err() {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.workers -= 1;
            if st.workers == 0 {
                // No worker exists to drain the queue: drop senders so
                // callers observe ConnError::Closed immediately.
                st.queue.clear();
            } else {
                self.cv.notify_one();
            }
        }
    }

    fn worker_loop(&self) {
        loop {
            let job = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(j) = st.queue.pop_front() {
                        break Some(j);
                    }
                    st.idle += 1;
                    let (guard, wait) = self.cv.wait_timeout(st, self.idle_timeout).unwrap_or_else(|e| e.into_inner());
                    st = guard;
                    st.idle -= 1;
                    if let Some(j) = st.queue.pop_front() {
                        break Some(j);
                    }
                    if wait.timed_out() {
                        st.workers -= 1;
                        break None;
                    }
                }
            };
            let Some(job) = job else { break };
            if job.state.compare_exchange(JOB_QUEUED, JOB_RUNNING, Ordering::AcqRel, Ordering::Acquire).is_err() {
                continue;
            }
            let res = job.work.run();
            // nobody listens after a switch to another host: dropped
            if job.tx.send(res).is_ok()
                && let Some(mut w) = job.wake
            {
                let _ = std::io::Write::write(&mut w, &[WAKE]);
            }
        }
    }
}

fn shared_pool() -> &'static Arc<OpenPool> {
    static POOL: OnceLock<Arc<OpenPool>> = OnceLock::new();
    POOL.get_or_init(|| OpenPool::new(MAX_OPEN_WORKERS, WORKER_IDLE_TIMEOUT))
}

/// The attempts to open one host's connection, at most one in flight at a time,
/// serviced by the shared bounded worker pool.
#[derive(Default)]
pub(super) struct Opener {
    rx: Option<Receiver<Result<Conn, ConnError>>>,
    /// State of the current queued/running pool job (`None` for fake test openers).
    job_state: Option<Arc<AtomicU8>>,
    /// when the attempt counts as failed (0: none is waited for)
    until_ns: u64,
    /// `stop`ped: what the worker still answers is dropped
    stopped: bool,
}

impl Drop for Opener {
    fn drop(&mut self) {
        if let Some(st) = &self.job_state {
            let _ = st.compare_exchange(JOB_QUEUED, JOB_CANCELLED, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

impl Opener {
    /// Open `addr`. `wake` gets a byte once there is an answer. An attempt
    /// still out (a lookup that hangs) goes on in place of a new one, so a
    /// host holds one attempt however often it is retried.
    pub(super) fn start(&mut self, addr: &str, token: &str, wake: Option<&LocalStream>) {
        self.start_on(shared_pool(), JobWork::Connect { addr: addr.to_string(), token: token.to_string() }, wake);
    }

    fn start_on(&mut self, pool: &Arc<OpenPool>, work: JobWork, wake: Option<&LocalStream>) {
        let out = self.rx.as_ref().is_some_and(|rx| matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        self.until_ns = sys::mono_ns() + OPEN_MAX_NS;
        self.stopped = false;
        if out {
            return;
        }
        let (tx, rx) = channel();
        let state = Arc::new(AtomicU8::new(JOB_QUEUED));
        self.rx = Some(rx);
        self.job_state = Some(Arc::clone(&state));
        let wake = wake.and_then(|w| w.try_clone().ok());
        pool.enqueue(OpenJob { work, tx, wake, state });
    }

    /// The connection is not wanted any more. If the attempt has not yet been
    /// picked up by a worker, cancel it before it ever dials.
    pub(super) fn stop(&mut self) {
        self.until_ns = 0;
        self.stopped = true;
        if let Some(st) = &self.job_state
            && st.compare_exchange(JOB_QUEUED, JOB_CANCELLED, Ordering::AcqRel, Ordering::Acquire).is_ok()
        {
            self.rx = None;
            self.job_state = None;
        }
    }

    /// An attempt is waited for.
    pub(super) fn busy(&self) -> bool {
        self.until_ns != 0
    }

    /// The attempt's outcome, once. A connection that comes after the
    /// attempt was given up is taken too (in place of the retry).
    pub(super) fn poll(&mut self) -> Option<Result<Conn, ConnError>> {
        let res = match self.rx.as_ref()?.try_recv() {
            Err(TryRecvError::Empty) => {
                let late = self.busy() && sys::mono_ns() >= self.until_ns;
                return late.then(|| {
                    self.until_ns = 0;
                    if let Some(st) = &self.job_state
                        && st.compare_exchange(JOB_QUEUED, JOB_CANCELLED, Ordering::AcqRel, Ordering::Acquire).is_ok()
                    {
                        self.rx = None;
                        self.job_state = None;
                    }
                    Err(ConnError::Timeout)
                });
            }
            Err(TryRecvError::Disconnected) => Err(ConnError::Closed),
            Ok(r) => r,
        };
        self.rx = None;
        self.job_state = None;
        let waited = std::mem::take(&mut self.until_ns) != 0;
        (!self.stopped && (waited || res.is_ok())).then_some(res)
    }
}

/// The byte an answer wakes the main loop with: by itself nothing to draw.
pub(super) const WAKE: u8 = b'c';

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::proto::auth::{Mode, challenge_frame, err};
    use std::io::{Read, Write};

    impl Opener {
        /// An attempt whose thread is `rx`'s sender.
        pub(in crate::tui) fn fake(rx: Receiver<Result<Conn, ConnError>>) -> Opener {
            Opener { rx: Some(rx), job_state: None, until_ns: sys::mono_ns() + OPEN_MAX_NS, stopped: false }
        }

        pub(in crate::tui) fn expire(&mut self) {
            self.until_ns = 1;
        }
    }

    pub(in crate::tui) fn wait(o: &mut Opener) -> Result<Conn, ConnError> {
        let until = sys::mono_ns() + 10_000_000_000;
        while sys::mono_ns() < until {
            if let Some(r) = o.poll() {
                return r;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("no answer in 10 s");
    }

    /// A daemon that answers one hello with `answer`.
    #[cfg(feature = "net")]
    fn daemon(answer: Vec<u8>) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let t = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut hello = [0u8; 9];
            s.read_exact(&mut hello).unwrap();
            s.write_all(&answer).unwrap();
            // what else the client sends before it is authenticated
            s.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
            let mut more = Vec::new();
            let _ = s.read_to_end(&mut more);
            more
        });
        // a name: ::1 may come first, where nothing listens
        (format!("localhost:{port}"), t)
    }

    #[cfg(feature = "net")]
    fn refuse(what: &str) -> Vec<u8> {
        let mut b = Vec::new();
        let at = proto::begin(&mut b, proto::resp::ERR);
        b.extend_from_slice(what.as_bytes());
        proto::end(&mut b, at);
        b
    }

    /// Every address of a name is tried, the loop is woken, and nothing but
    /// the hello is sent before the handshake is done.
    #[test]
    #[cfg(feature = "net")]
    fn opens_a_connection_by_name_and_wakes_the_loop() {
        let mut ch = Vec::new();
        challenge_frame(&mut ch, Mode::Off, None);
        let (addr, t) = daemon(ch);
        let (mut r, w) = LocalStream::pair().unwrap();
        let mut o = Opener::default();
        assert!(!o.busy() && o.poll().is_none());
        o.start(&addr, "", Some(&w));
        assert!(o.busy());
        let mut b = [0u8; 1];
        r.read_exact(&mut b).unwrap();
        assert_eq!(b[0], WAKE);
        let cn = o.poll().expect("sent before the wake").unwrap();
        assert!(!o.busy() && o.poll().is_none());
        assert!(t.join().unwrap().is_empty());
        drop(cn);
    }

    #[test]
    #[cfg(feature = "net")]
    fn says_why_a_daemon_refused() {
        for (what, want) in [(err::RATE, AuthError::RateLimited), (err::FAILED, AuthError::Rejected)] {
            let (addr, t) = daemon(refuse(what));
            let mut o = Opener::default();
            o.start(&addr, "", None);
            match wait(&mut o) {
                Err(ConnError::Auth(e)) => assert_eq!(e.to_string(), want.to_string()),
                r => panic!("{what}: {:?}", r.err()),
            }
            t.join().unwrap();
        }
        assert!(retryable(&AuthError::RateLimited) && !retryable(&AuthError::Rejected));
    }

    /// NET-11: a resolver that hangs holds one thread per host, however
    /// often it is retried; its late answer is taken unless stopped.
    #[test]
    fn one_attempt_at_a_time_given_up_after_a_while() {
        let conn = || Conn::new(proto::Stream::Local(LocalStream::pair().unwrap().0));
        for stop in [false, true] {
            let (tx, rx) = channel();
            let mut o = Opener::fake(rx);
            assert!(o.poll().is_none() && o.busy());
            o.expire();
            assert!(matches!(o.poll(), Some(Err(ConnError::Timeout))));
            assert!(!o.busy() && o.poll().is_none());
            // again: the same thread, and given up again
            o.start("127.0.0.1:1", "", None);
            assert!(o.busy());
            o.expire();
            assert!(o.poll().is_some_and(|r| r.is_err()));
            if stop {
                o.stop();
            }
            tx.send(Ok(conn())).expect("the first attempt's receiver is still there");
            assert_eq!(o.poll().is_some_and(|r| r.is_ok()), !stop);
            assert!(o.rx.is_none());
        }
        // a failure after it was given up says nothing new
        let (tx, rx) = channel();
        let mut o = Opener::fake(rx);
        o.expire();
        assert!(o.poll().is_some());
        tx.send(Err(ConnError::Closed)).unwrap();
        assert!(o.poll().is_none());
        // a thread that ended without an answer is a failure
        let (tx, rx) = channel();
        let mut o = Opener::fake(rx);
        drop(tx);
        assert!(matches!(o.poll(), Some(Err(ConnError::Closed))));
    }

    #[test]
    fn bounded_pool_caps_workers_and_idle_workers_exit() {
        use std::sync::atomic::AtomicUsize;

        let pool = OpenPool::new(MAX_OPEN_WORKERS, Duration::from_millis(60));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut openers: Vec<Opener> = (0..64).map(|_| Opener::default()).collect();
        for o in &mut openers {
            let a = Arc::clone(&active);
            let p = Arc::clone(&peak);
            o.start_on(
                &pool,
                JobWork::Custom(Box::new(move || {
                    let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(4));
                    a.fetch_sub(1, Ordering::SeqCst);
                    Ok(Conn::new(proto::Stream::Local(LocalStream::pair().unwrap().0)))
                })),
                None,
            );
        }
        for o in &mut openers {
            assert!(wait(o).is_ok());
        }
        let max_seen = peak.load(Ordering::SeqCst);
        assert!((2..=MAX_OPEN_WORKERS).contains(&max_seen), "peak active workers={max_seen}, bound={MAX_OPEN_WORKERS}");
        let live_workers = pool.state.lock().unwrap().workers;
        assert!(live_workers <= MAX_OPEN_WORKERS, "spawned workers={live_workers}");

        // Idle workers exit cleanly after the idle timeout.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while pool.state.lock().unwrap().workers > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(pool.state.lock().unwrap().workers, 0, "idle workers should exit");
    }

    #[test]
    fn bounded_pool_blackholed_hosts_do_not_starve_healthy_hosts() {
        use std::sync::Barrier;

        let pool = OpenPool::new(MAX_OPEN_WORKERS, Duration::from_millis(100));
        let entered = Arc::new(Barrier::new(13)); // 12 blackholed workers + test thread
        let release = Arc::new((Mutex::new(false), Condvar::new()));

        let mut blackholed: Vec<Opener> = (0..12).map(|_| Opener::default()).collect();
        for o in &mut blackholed {
            let ent = Arc::clone(&entered);
            let rel = Arc::clone(&release);
            o.start_on(
                &pool,
                JobWork::Custom(Box::new(move || {
                    ent.wait();
                    let (m, cv) = &*rel;
                    let mut g = m.lock().unwrap();
                    while !*g {
                        g = cv.wait(g).unwrap();
                    }
                    Err(ConnError::Timeout)
                })),
                None,
            );
        }
        // Wait until all 12 blackholed jobs are actively occupying 12 worker threads.
        entered.wait();

        // Enqueue 20 healthy jobs behind the 12 blackholed ones; remaining 12 workers must serve them promptly.
        let t0 = std::time::Instant::now();
        let mut healthy: Vec<Opener> = (0..20).map(|_| Opener::default()).collect();
        for o in &mut healthy {
            o.start_on(&pool, JobWork::Custom(Box::new(|| Ok(Conn::new(proto::Stream::Local(LocalStream::pair().unwrap().0))))), None);
        }
        for o in &mut healthy {
            assert!(wait(o).is_ok());
        }
        assert!(t0.elapsed() < Duration::from_secs(2), "healthy hosts starved behind blackholed hosts: {:?}", t0.elapsed());

        // Release the 12 blackholed jobs cleanly.
        {
            let (m, cv) = &*release;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        for o in &mut blackholed {
            assert!(matches!(wait(o), Err(ConnError::Timeout)));
        }
    }

    #[test]
    fn bounded_pool_cancels_queued_jobs_on_stop_drop_and_timeout() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        let pool = OpenPool::new(1, Duration::from_millis(100));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let ran = Arc::new(AtomicUsize::new(0));

        let mut blocker = Opener::default();
        {
            let ent = Arc::clone(&entered);
            let rel = Arc::clone(&release);
            blocker.start_on(
                &pool,
                JobWork::Custom(Box::new(move || {
                    ent.wait();
                    let (m, cv) = &*rel;
                    let mut g = m.lock().unwrap();
                    while !*g {
                        g = cv.wait(g).unwrap();
                    }
                    Err(ConnError::Closed)
                })),
                None,
            );
        }
        entered.wait();

        let mut stopped = Opener::default();
        let mut dropped = Opener::default();
        let mut timed_out = Opener::default();
        let mut kept = Opener::default();
        for o in [&mut stopped, &mut dropped, &mut timed_out] {
            let c = Arc::clone(&ran);
            o.start_on(
                &pool,
                JobWork::Custom(Box::new(move || {
                    c.fetch_add(1, Ordering::SeqCst);
                    Err(ConnError::Closed)
                })),
                None,
            );
        }
        kept.start_on(&pool, JobWork::Custom(Box::new(|| Ok(Conn::new(proto::Stream::Local(LocalStream::pair().unwrap().0))))), None);

        stopped.stop();
        drop(dropped);
        timed_out.expire();
        assert!(matches!(timed_out.poll(), Some(Err(ConnError::Timeout))));
        assert!(timed_out.rx.is_none() && timed_out.job_state.is_none(), "timed-out queued job must release rx and job_state");

        {
            let (m, cv) = &*release;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        assert!(wait(&mut kept).is_ok());
        assert_eq!(ran.load(Ordering::SeqCst), 0, "stopped, dropped, and timed-out queued jobs must never dial");
        assert!(stopped.poll().is_none());
        assert!(timed_out.poll().is_none());
        assert!(wait(&mut blocker).is_err());
    }
}

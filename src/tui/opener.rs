//! Opening a connection to a daemon off the UI thread, for the host view
//! and the fleet alike: the name lookup, the connect and the handshake run
//! on a thread, and the main loop takes the connection, ready for requests,
//! when it is there.

use crate::proto::{self, Conn, ConnError};
use crate::sys::{self, LocalStream};
use bedside_client::AuthError;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// How long an attempt may take before the host counts as not answering. Its
/// steps have limits of their own (3 s for each address, 10 s for the
/// handshake), the system's name lookup has none we can set.
const OPEN_MAX_NS: u64 = 15_000_000_000;
const HANDSHAKE_MS: u64 = 10_000;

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
/// 2 s doubling up to 5 minutes so powered-off or dual-booted hosts do not
/// hammer reconnects forever.
pub(super) fn fleet_lost_wait_ms(last: u64) -> u64 {
    last.saturating_mul(2).clamp(2000, 300_000)
}

/// Calm retry interval (5 minutes) for an offline dual-boot sibling while
/// another OS profile of the same `machine` is live.
pub(super) const FLEET_SIBLING_WAIT_MS: u64 = 300_000;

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
    Ok(cn)
}

/// The attempts to open one host's connection, at most one thread at a time.
#[derive(Default)]
pub(super) struct Opener {
    rx: Option<Receiver<Result<Conn, ConnError>>>,
    /// when the attempt counts as failed (0: none is waited for)
    until_ns: u64,
    /// `stop`ped: what the thread still answers is dropped
    stopped: bool,
}

impl Opener {
    /// Open `addr`. `wake` gets a byte once there is an answer. An attempt
    /// still out (a lookup that hangs) goes on in place of a new one, so a
    /// host holds one thread however often it is retried.
    pub(super) fn start(&mut self, addr: &str, token: &str, wake: Option<&LocalStream>) {
        let out = self.rx.as_ref().is_some_and(|rx| matches!(rx.try_recv(), Err(TryRecvError::Empty)));
        self.until_ns = sys::mono_ns() + OPEN_MAX_NS;
        self.stopped = false;
        if out {
            return;
        }
        let (tx, rx) = channel();
        self.rx = Some(rx);
        let (addr, token) = (addr.to_string(), token.to_string());
        let wake = wake.and_then(|w| w.try_clone().ok());
        // (no thread: its end of the channel is gone, a failed attempt)
        let _ = std::thread::Builder::new().name("open".into()).stack_size(512 << 10).spawn(move || {
            let res = open(&addr, &token);
            // nobody listens after a switch to another host: dropped
            if tx.send(res).is_ok()
                && let Some(mut w) = wake
            {
                let _ = std::io::Write::write(&mut w, &[WAKE]);
            }
        });
    }

    /// The connection is not wanted any more.
    pub(super) fn stop(&mut self) {
        self.until_ns = 0;
        self.stopped = true;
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
                    Err(ConnError::Timeout)
                });
            }
            Err(TryRecvError::Disconnected) => Err(ConnError::Closed),
            Ok(r) => r,
        };
        self.rx = None;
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
            Opener { rx: Some(rx), until_ns: sys::mono_ns() + OPEN_MAX_NS, stopped: false }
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
}

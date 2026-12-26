use super::*;
use crate::collect::darwin as d;
use crate::sys;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const RECONNECT_NS: u64 = 4_000_000_000;
/// The longest wait before a helper that does not answer is asked again.
const HUNG_MAX_NS: u64 = 600_000_000_000;

/// Persistent reconnecting client for the optional macOS helper.
pub struct Client {
    path: String,
    stream: Option<UnixStream>,
    /// Incremented on every freshly established helper connection so
    /// callers can invalidate cached helper capabilities across reconnects.
    conn_gen: u64,
    last_try_ns: u64,
    /// how long after `last_try_ns` to connect again
    wait_ns: u64,
    active: bool,
    buf: Vec<u8>,
    /// a helper of another version was logged (once)
    version_logged: bool,
}

impl Client {
    pub fn new(path: String) -> Self {
        Client {
            path,
            stream: None,
            conn_gen: 0,
            last_try_ns: 0,
            wait_ns: RECONNECT_NS,
            active: false,
            buf: Vec::with_capacity(64 * 1024),
            version_logged: false,
        }
    }

    pub fn default_path() -> Self {
        Self::new(socket_path())
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn conn_gen(&self) -> u64 {
        self.conn_gen
    }

    fn ensure_conn(&mut self, timeout_ms: u64) -> bool {
        if self.stream.is_none() {
            let now = sys::mono_ns();
            if self.last_try_ns != 0 && now.saturating_sub(self.last_try_ns) < self.wait_ns {
                return false;
            }
            self.last_try_ns = now;
            let Ok(mut s) = UnixStream::connect(&self.path) else {
                return false;
            };
            // one version check a connection: a helper of another
            // version (installed by another bedside) is not used
            match helper_version(&mut s, timeout_ms) {
                // no answer in time: try again later
                Err(()) => {
                    self.hung();
                    return false;
                }
                Ok(Some(HELPER_VERSION)) => {}
                Ok(v) => {
                    if !self.version_logged {
                        self.version_logged = true;
                        let v = v.map_or_else(|| "no".to_string(), |v| v.to_string());
                        crate::elog!(
                            "macOS helper at {}: {v} version, not {HELPER_VERSION}; not used (copy this bedside over {}, then: sudo launchctl kickstart -k system/{})",
                            self.path,
                            crate::service::HELPER_BIN,
                            crate::service::HELPER_LABEL
                        );
                    }
                    return false;
                }
            }
            self.stream = Some(s);
            self.conn_gen = self.conn_gen.wrapping_add(1).max(1);
        }
        if let Some(s) = self.stream.as_mut() {
            let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
            let _ = s.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
            true
        } else {
            false
        }
    }

    /// The helper did not answer in time: each time this happens it is
    /// left alone for twice as long, as the caller waits on the sampling
    /// thread.
    fn hung(&mut self) {
        self.stream = None;
        self.active = false;
        self.last_try_ns = sys::mono_ns();
        self.wait_ns = (self.wait_ns * 2).min(HUNG_MAX_NS);
    }

    /// Send one request line and read response lines up to the empty line `\n\n`
    /// (or a single `\n` for an empty body). `timeout_ms` bounds each
    /// wait for more of the answer, twice that the whole of it: one that
    /// trickles in must not hold up the caller (the sampling thread).
    fn call(&mut self, req: &[u8], timeout_ms: u64) -> Option<String> {
        for attempt in 0..2 {
            if !self.ensure_conn(timeout_ms) {
                self.active = false;
                return None;
            }
            let Some(s) = self.stream.as_mut() else {
                self.active = false;
                return None;
            };
            if s.write_all(req).is_err() {
                self.stream = None;
                if attempt == 0 {
                    self.last_try_ns = 0; // immediate one-shot reconnect on broken pipe
                    continue;
                }
                self.active = false;
                return None;
            }
            self.buf.clear();
            let mut tmp = [0u8; 8192];
            let until = sys::mono_ns() + 2 * timeout_ms * 1_000_000;
            let ok = loop {
                if sys::mono_ns() >= until {
                    self.hung();
                    return None;
                }
                match s.read(&mut tmp) {
                    Ok(0) => break false,
                    Ok(n) => {
                        self.buf.extend_from_slice(&tmp[..n]);
                        if self.buf == b"\n" || self.buf.ends_with(b"\n\n") {
                            break true;
                        }
                        if self.buf.len() > MAX_RESP {
                            break false;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    // silence: asking again would only double the wait
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                        self.hung();
                        return None;
                    }
                    Err(_) => break false,
                }
            };
            if ok {
                self.active = true;
                self.wait_ns = RECONNECT_NS;
                return Some(String::from_utf8_lossy(&self.buf).into_owned());
            }
            self.stream = None;
            if attempt == 0 {
                self.last_try_ns = 0;
                continue;
            }
        }
        self.active = false;
        None
    }

    pub fn ping(&mut self) -> bool {
        self.call(b"V\n", 250).is_some_and(|r| r.starts_with("ok "))
    }

    pub fn procs(&mut self) -> Option<(Vec<ProcRow>, usize)> {
        let text = self.call(b"P\n", 400)?;
        Some(parse_procs_response(&text))
    }

    pub fn meta(&mut self, pids: &[i32], want_args: bool) -> Option<Vec<MetaRow>> {
        if pids.is_empty() {
            return Some(Vec::new());
        }
        let mut req = String::with_capacity(pids.len() * 8 + 8);
        let _ = write!(req, "M {} ", usize::from(want_args));
        for (i, &pid) in pids.iter().take(MAX_META_PIDS).enumerate() {
            if i > 0 {
                req.push(',');
            }
            let _ = write!(req, "{pid}");
        }
        req.push('\n');
        let text = self.call(req.as_bytes(), 400)?;
        Some(parse_meta_response(&text))
    }

    /// The variables `names` of each of `pids` that the helper would
    /// read: None without a helper (or from one that failed).
    pub fn env(&mut self, pids: &[i32], names: &[String]) -> Option<Envs> {
        let mut all = HashMap::new();
        for c in pids.chunks(env_chunk(names)) {
            let text = self.call(env_request(c, names).as_bytes(), 1000)?;
            all.extend(parse_env_response(&text)?);
        }
        Some(all)
    }

    /// Every process's listening sockets and the processes the helper
    /// could not read: None without a helper (or from one that failed).
    pub fn listening(&mut self) -> Option<(Vec<crate::listening::Sock>, u32)> {
        let text = self.call(b"S\n", 1000)?;
        crate::listening::parse_helper(&text)
    }

    pub fn wifi(&mut self) -> Option<WifiInfo> {
        let text = self.call(b"W\n", 1800)?;
        Some(parse_wifi_response(&text))
    }

    pub fn inspect(&mut self, pid: i32) -> Option<InspectInfo> {
        if pid <= 0 {
            return None;
        }
        let text = self.call(format!("I {pid}\n").as_bytes(), 400)?;
        parse_inspect_response(&text)
    }

    pub fn threads(&mut self, pid: i32) -> Option<Vec<ThreadRow>> {
        if pid <= 0 {
            return None;
        }
        let text = self.call(format!("H {pid}\n").as_bytes(), 800)?;
        parse_threads_response(&text)
    }

    pub fn env_all(&mut self, pid: i32) -> Option<Result<Vec<String>, String>> {
        if pid <= 0 {
            return None;
        }
        let text = self.call(format!("EA {pid}\n").as_bytes(), 800)?;
        match parse_env_all_response(&text) {
            Ok(v) => Some(Ok(v)),
            Err(Some(e)) => Some(Err(e)),
            Err(None) => None,
        }
    }
}

fn with_shared_client<T>(f: impl FnOnce(&mut Client) -> Option<T>) -> Option<T> {
    static SHARED: std::sync::OnceLock<std::sync::Mutex<Client>> = std::sync::OnceLock::new();
    let m = SHARED.get_or_init(|| {
        let mut c = Client::default_path();
        c.version_logged = true;
        std::sync::Mutex::new(c)
    });
    let mut guard = m.lock().ok()?;
    f(&mut guard)
}

/// Query numeric detail-card counters for `pid` from the optional helper.
pub fn inspect_pid(pid: i32) -> Option<InspectInfo> {
    with_shared_client(|c| c.inspect(pid))
}

/// Query thread list for `pid` from the optional helper.
pub fn pid_threads(pid: i32) -> Option<Vec<ThreadRow>> {
    with_shared_client(|c| c.threads(pid))
}

/// Query full environment of an own-UID `pid` from the optional helper
/// (`--allow-env` only). Returns `None` when no helper supports `EA`.
pub fn pid_env_all(pid: i32) -> Option<Result<Vec<String>, String>> {
    with_shared_client(|c| c.env_all(pid))
}

/// The version in the `V` answer on a fresh connection to the helper
/// (Ok(None): an answer without one, as from a helper that closes the
/// connection on `V`; Err: no answer in time).
fn helper_version(s: &mut UnixStream, timeout_ms: u64) -> Result<Option<u32>, ()> {
    let _ = s.set_read_timeout(Some(Duration::from_millis(timeout_ms)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(timeout_ms)));
    s.write_all(b"V\n").map_err(|_| ())?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 64];
    let until = sys::mono_ns() + 2 * timeout_ms * 1_000_000;
    while !buf.ends_with(b"\n\n") && buf != b"\n" && buf.len() < 256 {
        if sys::mono_ns() >= until {
            return Err(());
        }
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(()),
        }
    }
    Ok(std::str::from_utf8(&buf).ok().and_then(|t| t.trim_end().strip_prefix("ok ")?.parse().ok()))
}

/// The helper's Wi-Fi PHY readings, asked for on a thread of its own:
/// the helper runs `wdutil info` for them, which takes half a second or
/// more, and the sampling thread (the daemon's event loop, which also
/// answers clients) must never wait for it. `latest` returns at once
/// with what the thread last read; the thread starts at the first call
/// and ends when the poller is dropped.
pub struct WifiPoller {
    path: String,
    /// Initial value for `WifiShared::need_wifi` when the thread starts.
    /// Defaults to `true` so callers using `WifiPoller::new` directly poll
    /// `W\n`; `Mac::read_wifi_slow` disables `W\n` when unprivileged
    /// CoreWLAN + IOReport already supply complete Wi-Fi telemetry.
    need_wifi_init: bool,
    shared: Option<std::sync::Arc<WifiShared>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct WifiShared {
    last: std::sync::Mutex<Option<WifiInfo>>,
    /// `(captured_mono_ns, stats)` of the latest successful `T` query.
    last_tcp: std::sync::Mutex<Option<(u64, TcpInfo)>>,
    /// IEEE 802.11 channel number from CoreWLAN (`<= 0` when unassociated),
    /// used by the unprivileged IOReport CCA fallback when helper lacks `cca`.
    cca_channel: std::sync::atomic::AtomicI32,
    /// Latest unprivileged IOReport `(sampled_channel, cca_pct)` pair.
    last_cca: std::sync::Mutex<Option<(i32, i32)>>,
    /// True once unprivileged `WifiCcaReader::open()` was attempted and returned `None`.
    cca_unavailable: AtomicBool,
    /// Whether the collector needs helper `W\n` (`wdutil info`) polling.
    /// When `false`, the poller skips `W\n` (avoiding 360 root `wdutil`
    /// spawns/hour) and uses cheap `V\n` pings for connection health.
    need_wifi: AtomicBool,
    active: AtomicBool,
    probed: AtomicBool,
    stale: AtomicBool,
    stop: AtomicBool,
}

/// How often the poller thread asks the helper (which caches `wdutil`
/// for as long).
const WIFI_EVERY: Duration = Duration::from_secs(10);
/// Shorter first retry when the helper socket wasn't bound yet at boot or
/// service restart (must exceed `RECONNECT_NS`, and is skipped on a hang).
const WIFI_STARTUP_RETRY: Duration = Duration::from_secs(5);

impl WifiPoller {
    pub fn new(path: String) -> Self {
        WifiPoller { path, need_wifi_init: true, shared: None, thread: None }
    }

    pub fn default_path() -> Self {
        Self::new(socket_path())
    }

    fn ensure_started(&mut self) -> Option<&std::sync::Arc<WifiShared>> {
        if self.shared.is_none() {
            let sh = std::sync::Arc::new(WifiShared { need_wifi: AtomicBool::new(self.need_wifi_init), ..Default::default() });
            let (t, path) = (sh.clone(), self.path.clone());
            let spawned = std::thread::Builder::new().name("helper-wifi".into()).spawn(move || {
                let mut c = Client::new(path);
                let mut tick = 0u64;
                let mut cca_tried = false;
                let mut cca_reader: Option<d::WifiCcaReader> = None;
                let mut stale_logged = false;
                let mut caps_checked_gen: u64 = 0;
                while !t.stop.load(Ordering::Relaxed) {
                    let w = if t.need_wifi.load(Ordering::Relaxed) {
                        c.wifi()
                    } else {
                        let _ = c.ping();
                        None
                    };
                    let active = c.is_active();
                    t.active.store(active, Ordering::Relaxed);
                    if active && c.conn_gen() != caps_checked_gen {
                        match c.call(b"C\n", 250) {
                            Some(txt) => {
                                caps_checked_gen = c.conn_gen();
                                let stale = caps_are_stale(&txt);
                                t.stale.store(stale, Ordering::Relaxed);
                                if !stale {
                                    stale_logged = false;
                                } else if !stale_logged {
                                    stale_logged = true;
                                    if !io::IsTerminal::is_terminal(&io::stderr()) {
                                        crate::elog!(
                                            "macOS helper at {} is older than this bedside (missing newer capabilities such as TCP stats, .app bundles, or thread counts); update {} and run: sudo launchctl kickstart -k system/{}",
                                            c.path,
                                            crate::service::HELPER_BIN,
                                            crate::service::HELPER_LABEL
                                        );
                                    }
                                }
                            }
                            None => {
                                caps_checked_gen = 0;
                                t.stale.store(false, Ordering::Relaxed);
                            }
                        }
                    } else if !active {
                        caps_checked_gen = 0;
                        t.stale.store(false, Ordering::Relaxed);
                    }
                    t.probed.store(true, Ordering::Release);
                    let helper_has_cca = w.as_ref().is_some_and(|x| x.cca.is_some());
                    if let Ok(mut l) = t.last.lock() {
                        *l = w;
                    }
                    let ch = t.cca_channel.load(Ordering::Relaxed);
                    if helper_has_cca || ch <= 0 {
                        if let Ok(mut lc) = t.last_cca.lock() {
                            *lc = None;
                        }
                        if ch <= 0 {
                            t.cca_unavailable.store(false, Ordering::Relaxed);
                        }
                    } else {
                        if !cca_tried {
                            cca_tried = true;
                            cca_reader = d::WifiCcaReader::open();
                        }
                        let val = cca_reader.as_mut().and_then(|r| r.read_cca(ch)).filter(|v| (0..=100).contains(v)).map(|v| (ch, v));
                        if t.cca_channel.load(Ordering::Relaxed) == ch {
                            t.cca_unavailable.store(val.is_none(), Ordering::Relaxed);
                            if let Ok(mut lc) = t.last_cca.lock() {
                                *lc = val;
                            }
                        } else if let Ok(mut lc) = t.last_cca.lock() {
                            *lc = None;
                        }
                    }
                    // Also poll kernel TCP stats (`T`) every 30 s on the same helper connection.
                    if tick.is_multiple_of(3) {
                        let tcp = c.call(b"T\n", 400).and_then(|txt| parse_tcp_response(&txt)).map(|info| (crate::sys::mono_ns(), info));
                        if let Ok(mut lt) = t.last_tcp.lock() {
                            *lt = tcp;
                        }
                    }
                    let wait = if tick == 0 && !active && c.wait_ns == RECONNECT_NS { WIFI_STARTUP_RETRY } else { WIFI_EVERY };
                    tick = tick.wrapping_add(1);
                    std::thread::park_timeout(wait);
                }
            });
            match spawned {
                Ok(h) => {
                    self.shared = Some(sh);
                    self.thread = Some(h);
                }
                Err(_) => return None,
            }
        }
        self.shared.as_ref()
    }

    /// Control whether the poller asks the helper for `W\n` (`wdutil info`).
    /// Set to `false` when unprivileged CoreWLAN + IOReport already supply
    /// complete Wi-Fi metrics so `macos-helper` does not spawn `wdutil`.
    pub fn set_need_wifi(&mut self, need: bool) {
        self.need_wifi_init = need;
        if let Some(sh) = &self.shared {
            let prev = sh.need_wifi.swap(need, Ordering::Relaxed);
            if !prev && need {
                if let Some(h) = &self.thread {
                    h.thread().unpark();
                }
            } else if prev
                && !need
                && let Ok(mut l) = sh.last.lock()
            {
                *l = None;
            }
        }
    }

    /// True after unprivileged IOReport CCA failed to open on this host.
    pub fn cca_unavailable(&self) -> bool {
        self.shared.as_ref().is_some_and(|sh| sh.cca_unavailable.load(Ordering::Relaxed))
    }

    /// The last reading (None before the first answer or without a
    /// helper); starts the thread on the first call.
    pub fn latest(&mut self) -> Option<WifiInfo> {
        let sh = self.ensure_started()?;
        sh.last.lock().ok()?.clone()
    }

    /// Update the active Wi-Fi channel number (from unprivileged CoreWLAN)
    /// for the background IOReport CCA fallback. Invalidates any CCA cached
    /// for a different channel and unparks the poller when changing to a
    /// positive channel number.
    pub fn set_cca_channel(&mut self, ch: i32) {
        let Some(sh) = self.ensure_started() else { return };
        let prev = sh.cca_channel.swap(ch, Ordering::Relaxed);
        if prev != ch {
            sh.cca_unavailable.store(false, Ordering::Relaxed);
            if let Ok(mut lc) = sh.last_cca.lock()
                && lc.is_some_and(|(sampled_ch, _)| sampled_ch != ch)
            {
                *lc = None;
            }
            if ch > 0
                && let Some(h) = &self.thread
            {
                h.thread().unpark();
            }
        }
    }

    /// Latest unprivileged IOReport CCA % (`0..=100`) sampled for `ch`.
    pub fn latest_cca(&self, ch: i32) -> Option<i32> {
        if ch <= 0 {
            return None;
        }
        let (sampled_ch, pct) = (*self.shared.as_ref()?.last_cca.lock().ok()?)?;
        (sampled_ch == ch && (0..=100).contains(&pct)).then_some(pct)
    }

    #[cfg(test)]
    pub(super) fn seed_cca_for_test(&self, ch: i32, pct: i32) {
        if let Some(sh) = self.shared.as_ref()
            && let Ok(mut lc) = sh.last_cca.lock()
        {
            *lc = Some((ch, pct));
        }
    }

    /// The last TCP statistics reading from `T` with its monotonic capture
    /// timestamp (`None` before first answer, on poll failure, or without a
    /// helper supporting `T`).
    pub fn latest_tcp(&mut self) -> Option<(u64, TcpInfo)> {
        let sh = self.ensure_started()?;
        sh.last_tcp.lock().ok().and_then(|l| *l)
    }

    /// The helper answered the thread's last request.
    pub fn is_active(&self) -> bool {
        self.shared.as_ref().is_some_and(|sh| sh.active.load(Ordering::Relaxed))
    }

    /// The background thread has completed at least one helper probe attempt.
    pub fn has_probed(&self) -> bool {
        self.shared.as_ref().is_some_and(|sh| sh.probed.load(Ordering::Acquire))
    }

    /// The active helper is missing capabilities added after its build.
    pub fn is_stale(&self) -> bool {
        self.shared.as_ref().is_some_and(|sh| sh.active.load(Ordering::Relaxed) && sh.stale.load(Ordering::Relaxed))
    }
}

impl Drop for WifiPoller {
    fn drop(&mut self) {
        if let Some(sh) = &self.shared {
            sh.stop.store(true, Ordering::Relaxed);
        }
        if let Some(h) = self.thread.take() {
            h.thread().unpark();
        }
    }
}

/// Background poller for privileged Apple Silicon power rails (`R`),
/// matching [`WifiPoller`]: never blocks the sampling thread.
pub struct PowerPoller {
    path: String,
    shared: Option<std::sync::Arc<PowerShared>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct PowerShared {
    last: std::sync::Mutex<Option<PowerInfo>>,
    active: AtomicBool,
    stop: AtomicBool,
}

/// How often the poller thread asks the helper (matching `IOR_EVERY_NS` and
/// powermetrics' 4 s sample window).
const POWER_EVERY: Duration = Duration::from_secs(4);
/// Wait longer if an older v2 helper rejects `R` with `err unknown`.
const POWER_UNSUPPORTED_WAIT: Duration = Duration::from_secs(60);

impl PowerPoller {
    pub fn new(path: String) -> Self {
        PowerPoller { path, shared: None, thread: None }
    }

    pub fn default_path() -> Self {
        Self::new(socket_path())
    }

    /// The last privileged power reading (`None` before the first sample or
    /// without a helper); starts the polling thread on the first call.
    pub fn latest(&mut self) -> Option<PowerInfo> {
        let sh = match &self.shared {
            Some(sh) => sh,
            None => {
                let sh = std::sync::Arc::new(PowerShared::default());
                let (t, path) = (sh.clone(), self.path.clone());
                let spawned = std::thread::Builder::new().name("helper-power".into()).spawn(move || {
                    let mut c = Client::new(path);
                    while !t.stop.load(Ordering::Relaxed) {
                        let wait = match c.call(b"R\n", 400) {
                            Some(text) => {
                                t.active.store(c.is_active(), Ordering::Relaxed);
                                match parse_power_response(&text) {
                                    Some(p) => {
                                        if let Ok(mut l) = t.last.lock() {
                                            *l = (!p.is_empty()).then_some(p);
                                        }
                                        POWER_EVERY
                                    }
                                    // Older v2 helper answered `err unknown`
                                    None => {
                                        if let Ok(mut l) = t.last.lock() {
                                            *l = None;
                                        }
                                        POWER_UNSUPPORTED_WAIT
                                    }
                                }
                            }
                            None => {
                                t.active.store(false, Ordering::Relaxed);
                                if let Ok(mut l) = t.last.lock() {
                                    *l = None;
                                }
                                POWER_EVERY
                            }
                        };
                        std::thread::park_timeout(wait);
                    }
                });
                match spawned {
                    Ok(h) => {
                        self.shared = Some(sh);
                        self.thread = Some(h);
                    }
                    Err(_) => return None,
                }
                self.shared.as_ref()?
            }
        };
        sh.last.lock().ok().and_then(|l| *l)
    }

    pub fn is_active(&self) -> bool {
        self.shared.as_ref().is_some_and(|sh| sh.active.load(Ordering::Relaxed))
    }
}

impl Drop for PowerPoller {
    fn drop(&mut self) {
        if let Some(sh) = &self.shared {
            sh.stop.store(true, Ordering::Relaxed);
        }
        if let Some(h) = self.thread.take() {
            h.thread().unpark();
        }
    }
}

/// Quick one-shot check whether a helper responds on the configured socket.
pub fn probe_path(path: &str) -> bool {
    // a one-shot client: a helper of another version is logged by the
    // daemon's own client, not at every probe
    let mut c = Client::new(path.to_string());
    c.version_logged = true;
    c.ping()
}

pub fn probe_default() -> bool {
    probe_path(&socket_path())
}

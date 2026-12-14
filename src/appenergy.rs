//! macOS Activity Monitor-style accounting for the process panel:
//!
//! - per-process GPU time: each Metal client of the GPU (an AGX user client
//!   in the IORegistry, readable without root) carries `IOUserClientCreator`
//!   ("pid 432, WindowServer") and `AppUsage`, an array of dictionaries
//!   whose `accumulatedGPUTime` is GPU nanoseconds. GPU% is its delta over
//!   the scan window;
//! - power assertions (`IOPMCopyAssertionsByProcess`, what `pmset -g
//!   assertions` lists): which processes keep the Mac from sleeping;
//! - a 12-hour rolling energy ledger per app (process name), fed from
//!   `ri_energy_nj` once a minute by the daemon, in 13 hourly buckets. It
//!   costs a few hundred `proc_pid_rusage` calls a minute and at most
//!   `MAX_APPS` entries of 52 bytes plus a name; nothing is stored on disk,
//!   so it starts empty when the daemon starts (`span_s` says how much of
//!   the 12 hours it covers).
//!
//! The parsers and the ledger are plain Rust and tested on every OS; the
//! readers are macOS only.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
use crate::sys;
use std::collections::HashMap;

/// Hourly buckets: the current partial hour plus the 12 before it.
const BUCKETS: usize = 13;
const HOUR_NS: u64 = 3_600_000_000_000;
/// The ledger sweeps processes this often.
pub const SWEEP_NS: u64 = 60_000_000_000;
/// Apps kept; past it the one with the least energy is dropped.
pub const MAX_APPS: usize = 1024;

/// "pid 432, WindowServer" -> 432.
pub fn parse_creator(s: &str) -> Option<i32> {
    let rest = s.strip_prefix("pid ")?;
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok().filter(|&p| p > 0)
}

/// Short code of an IOPM assertion type that keeps the Mac (or its display)
/// awake; None for the rest (UserIsActive, ExternalMedia, ...).
pub fn assertion_code(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "PreventUserIdleSystemSleep" | "PreventSystemSleep" | "NoIdleSleepAssertion" | "DenySystemSleep" => "sys",
        "PreventUserIdleDisplaySleep" | "NoDisplaySleepAssertion" => "disp",
        "BackgroundTask" | "ApplePushServiceTask" => "bg",
        "NetworkClientActive" => "net",
        _ => return None,
    })
}

/// Add `code` to a comma-joined set kept in a fixed order (sys disp bg net).
pub fn add_code(set: &mut String, code: &str) {
    const ORDER: [&str; 4] = ["sys", "disp", "bg", "net"];
    if set.split(',').any(|c| c == code) {
        return;
    }
    let mut have: Vec<&str> = set.split(',').filter(|c| !c.is_empty()).collect();
    have.push(code);
    have.sort_by_key(|c| ORDER.iter().position(|o| o == c).unwrap_or(ORDER.len()));
    *set = have.join(",");
}

/// Words for an assertion set, for the detail card: "system, display".
pub fn describe_codes(set: &str) -> String {
    set.split(',')
        .filter_map(|c| match c {
            "sys" => Some("system sleep"),
            "disp" => Some("display sleep"),
            "bg" => Some("background task"),
            "net" => Some("network client"),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Per-app joules in hourly buckets, rolling over 12 hours.
#[derive(Default)]
pub struct Ledger {
    /// hour index (monotonic ns / 1 h) of the current bucket
    hour: u64,
    /// monotonic ns of the first sweep (0: none yet)
    start_ns: u64,
    apps: HashMap<String, [f32; BUCKETS], sys::FastBuildHasher>,
}

impl Ledger {
    /// Move the current bucket to the hour of `now_ns`, clearing the buckets
    /// of the hours in between; apps with nothing left are forgotten.
    pub fn advance(&mut self, now_ns: u64) {
        if self.start_ns == 0 {
            self.start_ns = now_ns.max(1);
        }
        let h = now_ns / HOUR_NS;
        if h <= self.hour && !self.apps.is_empty() {
            return;
        }
        let steps = h.saturating_sub(self.hour).min(BUCKETS as u64);
        for k in 1..=steps {
            let slot = ((self.hour + k) % BUCKETS as u64) as usize;
            for b in self.apps.values_mut() {
                b[slot] = 0.0;
            }
        }
        self.hour = h;
        if steps > 0 {
            self.apps.retain(|_, b| b.iter().any(|&j| j > 0.0));
        }
    }

    /// Add `joules` used by `app` in the current hour.
    pub fn add(&mut self, app: &str, joules: f64) {
        if joules.is_nan() || joules <= 0.0 || app.is_empty() {
            return;
        }
        let slot = (self.hour % BUCKETS as u64) as usize;
        if let Some(b) = self.apps.get_mut(app) {
            b[slot] += joules as f32;
            return;
        }
        if self.apps.len() >= MAX_APPS {
            // drop the app with the least energy (rare: a full table)
            let min = self.apps.iter().map(|(k, b)| (b.iter().sum::<f32>(), k)).min_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, k)| k.clone());
            if let Some(k) = min {
                self.apps.remove(&k);
            }
        }
        let mut b = [0.0f32; BUCKETS];
        b[slot] = joules as f32;
        self.apps.insert(app.to_string(), b);
    }

    /// Joules used by `app` over the window (None: never seen).
    pub fn total(&self, app: &str) -> Option<f64> {
        self.apps.get(app).map(|b| b.iter().map(|&j| f64::from(j)).sum())
    }

    /// Seconds the ledger covers, at most 12 hours (0: not started).
    pub fn span_s(&self, now_ns: u64) -> u64 {
        if self.start_ns == 0 {
            return 0;
        }
        (now_ns.saturating_sub(self.start_ns) / 1_000_000_000).min(12 * 3600)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.apps.len()
    }
}

/// What the ledger remembers about a process between sweeps.
#[derive(Clone)]
struct Seen {
    start: u64,
    energy_nj: u64,
    name: String,
}

/// The ledger plus the per-process counters it takes deltas of.
#[derive(Default)]
pub struct Tracker {
    pub ledger: Ledger,
    last_ns: u64,
    swept: bool,
    seen: HashMap<i32, Seen, sys::FastBuildHasher>,
    next: HashMap<i32, Seen, sys::FastBuildHasher>,
    pids: Vec<i32>,
}

impl Tracker {
    /// Sweep if a minute has passed since the last one.
    pub fn due(&self, now_ns: u64) -> bool {
        self.last_ns == 0 || now_ns.saturating_sub(self.last_ns) >= SWEEP_NS
    }

    /// One process's cumulative energy at a sweep. A process seen before
    /// (same start time) adds its delta; a new one, after the first sweep,
    /// adds all of its energy (it started within the last minute, or just
    /// became readable). `name` is called only when a name is needed.
    pub fn observe(&mut self, pid: i32, start: u64, energy_nj: u64, name: impl FnOnce() -> String) {
        let (delta, name) = match self.seen.remove(&pid) {
            Some(s) if s.start == start => (energy_nj.saturating_sub(s.energy_nj), s.name),
            _ => (if self.swept { energy_nj } else { 0 }, name()),
        };
        if delta > 0 {
            self.ledger.add(&name, delta as f64 / 1e9);
        }
        self.next.insert(pid, Seen { start, energy_nj, name });
    }

    /// Start a sweep at `now_ns` (call observe for each process, then end).
    pub fn begin(&mut self, now_ns: u64) {
        self.ledger.advance(now_ns);
        self.next.clear();
        self.last_ns = now_ns;
    }

    pub fn end(&mut self) {
        std::mem::swap(&mut self.seen, &mut self.next);
        self.next.clear();
        self.swept = true;
    }

    /// Feed a pre-fetched rusage snapshot (e.g. from `helper.procs()` during a
    /// `procs::Scanner` scan) into the ledger without issuing a second RPC.
    #[cfg(target_os = "macos")]
    pub fn sweep_rows(&mut self, now_ns: u64, rows: &[crate::macos_helper::ProcRow]) {
        self.begin(now_ns);
        for r in rows {
            if let Some(e) = r.energy_nj {
                self.observe(r.pid, r.start, e, || proc_name(r.pid));
            }
        }
        self.end();
    }

    /// Sweep every readable process (macOS): the root helper's rows when it
    /// runs (all users), else `RusageReader::proc_row` (v6 with v4 fallback)
    /// for the daemon's user so idle and active sweeps stay consistent.
    #[cfg(target_os = "macos")]
    pub fn sweep(&mut self, now_ns: u64, helper: &mut crate::macos_helper::Client, rusage: &mut crate::rusage::RusageReader) {
        use crate::collect::darwin as d;
        if helper.is_active()
            && let Some((rows, _)) = helper.procs()
        {
            self.sweep_rows(now_ns, &rows);
            return;
        }
        self.begin(now_ns);
        let mut pids = std::mem::take(&mut self.pids);
        // SAFETY: RusageV6 is plain old data.
        let mut ri: d::RusageV6 = unsafe { std::mem::zeroed() };
        for &pid in d::list_all_pids(&mut pids) {
            if pid <= 0 {
                continue;
            }
            let Some(r) = rusage.proc_row(pid, &mut ri) else {
                continue;
            };
            if let Some(e) = r.energy_nj {
                self.observe(r.pid, r.start, e, || proc_name(r.pid));
            }
        }
        self.pids = pids;
        self.end();
    }
}

/// A process's name (proc_name works for every user's processes).
#[cfg(target_os = "macos")]
pub fn proc_name(pid: i32) -> String {
    let mut nb = [0u8; 64];
    String::from_utf8_lossy(sys::utf8_prefix(crate::collect::darwin::name_of(pid, &mut nb), 32)).into_owned()
}

/// Sum of `accumulatedGPUTime` over an `AppUsage` array without allocating.
#[cfg(target_os = "macos")]
pub fn app_usage_ns(arr: crate::collect::darwin::CFTypeRef, k_time: &crate::collect::darwin::Cf) -> u64 {
    use crate::collect::darwin as d;
    let mut sum = 0u64;
    d::for_each_array_item(arr, |e| {
        if let Some(v) = d::dict_i64(e, k_time)
            && v > 0
        {
            sum = sum.saturating_add(v as u64);
        }
    });
    sum
}

/// Iterate the `IOService` children (user clients) of an `IOAccelerator`
/// entry, releasing each handle after `on_child` returns. Returns how many
/// child entries were visited.
#[cfg(target_os = "macos")]
pub fn walk_accelerator_clients(acc: crate::collect::darwin::io_object_t, mut on_child: impl FnMut(crate::collect::darwin::io_object_t)) -> u64 {
    use crate::collect::darwin as d;
    let mut it: d::io_object_t = 0;
    // SAFETY: acc is a live service; it is a valid out-pointer.
    if unsafe { d::IORegistryEntryGetChildIterator(acc, c"IOService".as_ptr(), &mut it) } != 0 {
        return 0;
    }
    let mut count = 0u64;
    loop {
        let ch = d::IOIteratorNext(it);
        if ch == 0 {
            break;
        }
        count += 1;
        on_child(ch);
        d::IOObjectRelease(ch);
    }
    d::IOObjectRelease(it);
    count
}

/// Pre-interned CFString keys for `gpu_times` and `assertions`.
#[cfg(target_os = "macos")]
fn cf_keys() -> &'static [crate::collect::darwin::StaticCf; 4] {
    use crate::collect::darwin::StaticCf;
    static KEYS: std::sync::OnceLock<[StaticCf; 4]> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        [StaticCf::cfstr("IOUserClientCreator"), StaticCf::cfstr("AppUsage"), StaticCf::cfstr("accumulatedGPUTime"), StaticCf::cfstr("AssertType")]
    })
}

/// Cumulative GPU nanoseconds per pid, summed over every `IOAccelerator`
/// user client's `AppUsage` (`accumulatedGPUTime`). Returns `false` when no
/// `IOAccelerator` exists (e.g. a VM). Note: `AGXDeviceUserClient` exposes
/// only `AppUsage`, `IOUserClientCreator`, and `CommandQueueCount*` — no
/// per-process GPU memory key (unified allocations are accounted in
/// `phys_footprint`).
#[cfg(target_os = "macos")]
pub fn gpu_times(out: &mut HashMap<i32, u64, sys::FastBuildHasher>) -> bool {
    use crate::collect::darwin as d;
    out.clear();
    let mut iter: d::io_object_t = 0;
    // SAFETY: the matching dictionary is consumed by the call; iter is a valid out-pointer.
    if unsafe { d::IOServiceGetMatchingServices(0, d::IOServiceMatching(c"IOAccelerator".as_ptr()), &mut iter) } != 0 {
        return false;
    }
    let keys = cf_keys();
    let (k_creator, k_usage, k_time) = (keys[0].as_cf(), keys[1].as_cf(), keys[2].as_cf());
    let mut any = false;
    let mut buf = [0u8; 256];
    loop {
        let acc = d::IOIteratorNext(iter);
        if acc == 0 {
            break;
        }
        any = true;
        walk_accelerator_clients(acc, |ch| {
            // all of the client's properties in one registry call: two
            // single-property lookups per client took ~30% more CPU
            let mut props: d::CFTypeRef = std::ptr::null();
            // SAFETY: ch is a live registry entry; props is a valid out-pointer (+1 on success).
            if unsafe { d::IORegistryEntryCreateCFProperties(ch, &mut props, std::ptr::null(), 0) } == 0
                && let Some(props) = d::Cf::new(props)
                && let Some(pid) = parse_creator(d::to_str(d::dict_get(props.ptr(), k_creator), &mut buf))
            {
                let usage = d::dict_get(props.ptr(), k_usage);
                if !usage.is_null() {
                    let ns = app_usage_ns(usage, k_time);
                    let slot = out.entry(pid).or_insert(0);
                    *slot = slot.saturating_add(ns);
                }
            }
        });
        d::IOObjectRelease(acc);
    }
    d::IOObjectRelease(iter);
    any
}

/// Processes holding power assertions that keep the Mac awake: pid -> codes
/// ("sys,disp"), see assertion_code.
#[cfg(target_os = "macos")]
pub fn assertions(out: &mut HashMap<i32, String, sys::FastBuildHasher>) {
    use crate::collect::darwin as d;
    out.clear();
    let mut dict: d::CFTypeRef = std::ptr::null();
    // SAFETY: dict is a valid out-pointer; the result is +1 (owned by Cf).
    if unsafe { d::IOPMCopyAssertionsByProcess(&mut dict) } != 0 {
        return;
    }
    let Some(dict) = d::Cf::new(dict) else { return };
    if d::type_of(dict.ptr()) != d::CFDictionaryGetTypeID() {
        return;
    }
    // SAFETY: dict is a CFDictionary.
    let n = unsafe { d::CFDictionaryGetCount(dict.ptr()) }.max(0) as usize;
    let mut keys = vec![std::ptr::null(); n];
    let mut vals = vec![std::ptr::null(); n];
    if n > 0 {
        // SAFETY: both buffers hold the dictionary's count.
        unsafe { d::CFDictionaryGetKeysAndValues(dict.ptr(), keys.as_mut_ptr(), vals.as_mut_ptr()) };
    }
    let k_type = cf_keys()[3].as_cf();
    let mut buf = [0u8; 256];
    for (k, v) in keys.into_iter().zip(vals) {
        let Some(pid) = d::to_i64(k) else { continue };
        let mut set = String::new();
        d::for_each_array_item(v, |a| {
            if let Some(code) = assertion_code(d::to_str(d::dict_get(a, k_type), &mut buf)) {
                add_code(&mut set, code);
            }
        });
        if !set.is_empty() {
            out.insert(pid as i32, set);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creator_strings_and_assertion_codes() {
        assert_eq!(parse_creator("pid 432, WindowServer"), Some(432));
        assert_eq!(parse_creator("pid 7"), Some(7));
        assert_eq!(parse_creator("pid , x"), None);
        assert_eq!(parse_creator("WindowServer"), None);
        assert_eq!(assertion_code("PreventUserIdleSystemSleep"), Some("sys"));
        assert_eq!(assertion_code("PreventUserIdleDisplaySleep"), Some("disp"));
        assert_eq!(assertion_code("UserIsActive"), None);
        let mut s = String::new();
        for c in ["bg", "disp", "sys", "disp"] {
            add_code(&mut s, c);
        }
        assert_eq!(s, "sys,disp,bg");
        assert_eq!(describe_codes(&s), "system sleep, display sleep, background task");
    }

    #[test]
    fn ledger_rolls_hourly_buckets_over_twelve_hours() {
        let mut l = Ledger::default();
        let t0 = 100 * HOUR_NS + 5;
        l.advance(t0);
        l.add("Safari", 10.0);
        l.add("Safari", 5.0);
        l.add("", 3.0);
        l.add("Mail", -1.0);
        assert_eq!(l.total("Safari"), Some(15.0));
        assert_eq!(l.total("Mail"), None);
        assert_eq!(l.span_s(t0 + 30 * 1_000_000_000), 30);
        l.advance(t0 + 3 * HOUR_NS);
        l.add("Safari", 1.0);
        assert_eq!(l.total("Safari"), Some(16.0));
        // 12 hours on, the first hour's 15 J are still in (13 buckets) ...
        l.advance(t0 + 12 * HOUR_NS);
        assert_eq!(l.total("Safari"), Some(16.0));
        // ... and gone an hour later
        l.advance(t0 + 13 * HOUR_NS);
        assert_eq!(l.total("Safari"), Some(1.0));
        assert_eq!(l.span_s(t0 + 13 * HOUR_NS), 12 * 3600);
        // a jump past the whole window clears every bucket and drops the app
        l.advance(t0 + 40 * HOUR_NS);
        assert_eq!(l.total("Safari"), None);
        assert_eq!(l.len(), 0);
    }

    #[test]
    fn ledger_is_bounded() {
        let mut l = Ledger::default();
        l.advance(HOUR_NS);
        for i in 0..MAX_APPS + 10 {
            l.add(&format!("app{i}"), 1.0 + i as f64);
        }
        assert_eq!(l.len(), MAX_APPS);
        assert!(l.total("app0").is_none());
        assert!(l.total(&format!("app{}", MAX_APPS + 9)).is_some());
    }

    #[test]
    fn tracker_counts_deltas_new_processes_and_pid_reuse() {
        let mut t = Tracker::default();
        let mut now = 5 * HOUR_NS;
        assert!(t.due(now));
        t.begin(now);
        t.observe(10, 1, 4_000_000_000, || "A".into());
        t.end();
        // the first sweep only sets the baseline
        assert_eq!(t.ledger.total("A"), None);
        assert!(!t.due(now + 1));
        now += SWEEP_NS;
        assert!(t.due(now));
        t.begin(now);
        t.observe(10, 1, 6_000_000_000, || panic!("name is cached"));
        t.observe(11, 9, 1_000_000_000, || "B".into()); // new since the last sweep
        t.end();
        assert_eq!(t.ledger.total("A"), Some(2.0));
        assert_eq!(t.ledger.total("B"), Some(1.0));
        now += SWEEP_NS;
        t.begin(now);
        t.observe(10, 2, 500_000_000, || "A".into()); // pid reused: a new process
        t.end();
        assert_eq!(t.ledger.total("A"), Some(2.5));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_gpu_clients_and_assertions_read_without_error() {
        let mut g = HashMap::default();
        if gpu_times(&mut g) {
            assert!(g.keys().all(|&p| p > 0));
        }
        let mut a = HashMap::default();
        assertions(&mut a);
        assert!(a.values().all(|s| !s.is_empty()));
    }
}

//! Fleet view: every host in the hosts table at once, one btop-style box
//! each. The view keeps its own connections (one per host, opened while it
//! is shown, separate from the main single-host connection) with the same
//! reconnect backoff as the main view, and a short in-memory history per
//! host from live frames.
//!
//! With more hosts than the cards fit, a table takes their place, and `e`
//! shows the energy and cost per host over a period (`table`).
use super::btop::{self, Ctx, Rect, Reg, st_, tag, tag_r};
use super::conn::missed;
use super::graph::{self, ColorBy, Grad};
use super::input::{Act, GraphHover, GraphKind, GraphZones, Hint, Hits, Nav};
use super::opener::{FLEET_OFFLINE_FOLD_MS, Opener, WAKE, fleet_lost_wait_ms, refusal, refused_wait_ms, retryable};
use super::term::{Ink, Screen, Style};
use super::{Dir, GpuKind, Hist, Info, gpus_of, power_of, sf, short_gpu_name, ulen, watts_est_str};
use crate::config::Host as CfgHost;
use crate::proto::{self, Conn, ConnError, Fill, resp};
use crate::sys::{self, LocalStream};
use bedside_client::AuthError;

/// Hosts the fleet view connects to and shows (more are counted in the
/// footer); the view scrolls when they do not fit.
pub const MAX_HOSTS: usize = 256;
const MAX_GPU_ROWS: usize = 2;
/// How often the fleet cards view asks each host for its busiest process.
/// Longer than the daemon's 10 s `procs_until_ns` TTL so remote daemons can
/// drop `/proc` FDs and idle proc-scanner buffers between refreshes.
const TOP_EVERY_NS: u64 = 15_000_000_000;
/// One-shot follow-up delay after a cold-daemon baseline `PROCS` reply
/// (`cpu` unknown on the first scan), after the daemon's 2 s rate scan.
const TOP_FOLLOWUP_NS: u64 = 2_500_000_000;
const PREFILL_SAMPLES: i64 = 300;
const PREFILL_NAMES: [&str; 20] = [
    "cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.npu", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx",
    "p.pkg", "p.module", "p.module.gpu_soc", "p.module.cpu_cv", "p.module.5v", "batt.w",
];

/// The fleet's sub-view: the cards (or the table), or the energy and cost
/// per host over a period (`e`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Sub {
    #[default]
    Cards,
    Period,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HostState {
    Idle,
    Connecting,
    Live,
    Down,
    /// manually disconnected in settings (`disconnected = true`): never
    /// auto-retried until manually reconnected
    Disconnected,
    /// the daemon refused our token, or wants one and we have none: not
    /// retried while the view is open (retries would hit its rate limit)
    AuthFailed,
    /// the daemon speaks another protocol version (its own): not retried
    Version(u32),
}

pub struct FHost {
    name: String,
    addr: String,
    /// `[hosts]` token spec ("" = none)
    token: String,
    /// optional multi-boot physical machine name (`machine = "..."`)
    machine: String,
    /// manually disconnected in settings (`disconnected = true`)
    disconnected: bool,
    /// App host index (the key that opens this host in the main view).
    idx: usize,
    /// the connection, past its handshake
    conn: Option<Conn>,
    /// the connection being opened. Kept while the view is closed, so a
    /// resolver that hangs holds one thread per host
    opener: Opener,
    state: HostState,
    /// why the daemon refused the last connection ("" when it did not)
    why: String,
    /// the host's own time zone, for `--tz host` (None: not asked for, or
    /// its info names none)
    zone: Option<crate::tz::Zone>,
    dir: Dir,
    info: Info,
    have: bool,
    /// a live frame arrived on the current connection (until then a
    /// reconnected host is not "live", whatever it showed before)
    live_seen: bool,
    last_t: i64,
    last_frame_ns: u64,
    reconnect_at_ns: u64,
    backoff_ms: u64,
    interval_s: u32,
    /// Same machine as an earlier entry (e.g. "local" and its tailnet
    /// address): hidden and not reconnected.
    dup: bool,
    /// history asked for since the connection opened
    prefilled: bool,
    /// ... and received
    filled: bool,
    h_cpu: Hist,
    h_gpu: [Hist; MAX_GPU_ROWS],
    h_ram: Hist,
    h_watts: Hist,
    /// busiest process (daemons with `procs=` in their info), every 15 s
    /// while the cards view is shown
    top_name: String,
    /// the busiest program was started from a home directory (privacy
    /// shows it as "process N")
    top_home: bool,
    top_cpu: Option<f64>,
    top_req_ns: u64,
    /// when `INFO` was last received/requested (60 s periodic refresh picks up
    /// dynamic keys such as calibrated `power_est`)
    info_req_ns: u64,
    /// scheduled one-shot follow-up time after a cold baseline reply (0: none)
    top_followup_at_ns: u64,
    /// true when the latest regular poll may trigger one cold-start follow-up
    top_retry_armed: bool,
    /// reusable buffer for incoming frames (avoids per-frame Vec allocation)
    frame_buf: Vec<u8>,
    /// the period view: when its answers were last asked for (every 60 s),
    /// for the period starting at `period_start`
    period_req_ns: u64,
    period_start: i64,
    /// answers asked for and not come yet (headless dumps wait for them)
    pending: u8,
    /// the energy at the wall over the period asked for last
    energy: Option<table::Energy>,
    /// the collector's copy of its history, while it does not answer
    /// (`[collector]` on this machine); checked at most once a minute
    copy: Option<Box<CopyView>>,
    copy_at_ns: u64,
    /// async collector-copy load currently in flight for this host
    #[cfg(feature = "collector")]
    copy_loading: Option<CopyInFlight>,
}

mod card;
mod cards;
mod host;

use card::*;
pub use cards::*;
pub(crate) use host::*;

pub struct Fleet {
    hosts: Vec<FHost>,
    /// pollfd index (from the first fleet fd) -> host index, as filled by fds()
    fd_host: Vec<usize>,
    open: bool,
    /// written to when a connection is open, to wake the main loop
    pub(super) wake: Option<LocalStream>,
    /// hosts in the table beyond MAX_HOSTS (named in the footer)
    pub extra: usize,
    /// first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
    pub scroll: usize,
    /// the grid of the last frame (scroll limits, drag step)
    pub grid: Grid,
    /// the sub-view shown (cards/table or period)
    sub: Sub,
    /// cards, table or either by size (`v`)
    pub layout: table::Layout,
    /// the last frame showed the table (not the cards)
    pub table_on: bool,
    /// hosts whose name holds this (case ignored) are shown (`/`)
    pub filter: String,
    /// typing the filter
    pub filter_edit: bool,
    typed: super::fmt::Typed,
    /// the table's (and the cards') order: a column, or the hosts table's
    /// order (None); `sort_rev` turns it around
    pub sort: Option<table::Col>,
    pub sort_rev: bool,
    /// table rows scrolled past
    pub tscroll: super::ListScroll,
    /// the collector's directory, when this machine runs one: hosts that
    /// do not answer show its copy of their history
    pub copies: Option<std::path::PathBuf>,
    /// the period view (`e`): shown, its period (0=today, 1=7d, 2=30d),
    /// order and scroll
    pub period_on: bool,
    pub pperiod: usize,
    pub psort: Option<table::PCol>,
    pub psort_rev: bool,
    pub pscroll: super::ListScroll,
    /// the host picked with the arrows (an index in `hosts`); Enter opens it
    cursor: Option<usize>,
    /// the hosts of the last frame, in its order (the cursor moves on them)
    shown: Vec<usize>,
    /// in the period view (`e`), the display row index of each host in `shown`
    /// (accounts for interspersed physical-machine rollup rows)
    p_host_row: Vec<usize>,
    /// `o`: show long-offline, disconnected, and multi-boot standby hosts inline
    /// instead of folding them into the compact offline strip
    pub show_offline: bool,
    /// background worker thread for offline collector-copy disk I/O (lazy)
    #[cfg(feature = "collector")]
    copy_loader: Option<CopyLoader>,
    /// monotonic request id for collector-copy jobs
    #[cfg(feature = "collector")]
    copy_req_seq: u64,
}

impl Fleet {
    pub fn new(hosts: &[CfgHost]) -> Fleet {
        let extra = hosts.len().saturating_sub(MAX_HOSTS);
        let hosts = hosts.iter().take(MAX_HOSTS).enumerate().map(|(i, h)| FHost::new(h, i)).collect();
        Fleet {
            hosts,
            fd_host: Vec::new(),
            open: false,
            wake: None,
            extra,
            scroll: 0,
            grid: Grid::default(),
            sub: Sub::Cards,
            layout: table::Layout::Auto,
            table_on: false,
            filter: String::new(),
            filter_edit: false,
            typed: Default::default(),
            sort: None,
            sort_rev: false,
            tscroll: Default::default(),
            period_on: false,
            pperiod: 0,
            psort: None,
            psort_rev: false,
            pscroll: Default::default(),
            cursor: None,
            shown: Vec::new(),
            p_host_row: Vec::new(),
            show_offline: false,
            copies: None,
            #[cfg(feature = "collector")]
            copy_loader: None,
            #[cfg(feature = "collector")]
            copy_req_seq: 0,
        }
    }

    /// Number of hosts tracked by the fleet view.
    pub(crate) fn hosts_len(&self) -> usize {
        self.hosts.len()
    }

    /// Another non-dup host with the same `machine` that is currently live
    /// (for multi-boot siblings sharing physical hardware).
    pub(crate) fn sibling_online(&self, hi: usize) -> Option<usize> {
        let m = self.hosts.get(hi)?.machine.as_str();
        if m.is_empty() {
            return None;
        }
        self.hosts.iter().enumerate().find(|&(oi, o)| oi != hi && !o.dup && o.machine == m && o.is_live()).map(|(oi, _)| oi)
    }

    /// Number of non-dup hosts sharing `hi`'s non-empty `machine` group
    /// (`0` if `machine` is empty or `hi` is out of range / dup).
    pub(crate) fn machine_group_len(&self, hi: usize) -> usize {
        let Some(h) = self.hosts.get(hi) else { return 0 };
        if h.dup || h.machine.is_empty() {
            return 0;
        }
        self.hosts.iter().filter(|o| !o.dup && o.machine == h.machine).count()
    }

    /// Once `hi` is live, cancel any pending retry timers on offline siblings
    /// in its `machine` group so they stay in quiet paused standby (0 dials).
    fn pause_standby_siblings(&mut self, hi: usize) {
        let Some(h) = self.hosts.get(hi) else { return };
        if h.dup || h.machine.is_empty() || !h.is_live() {
            return;
        }
        let m = h.machine.clone();
        for (oi, o) in self.hosts.iter_mut().enumerate() {
            if oi == hi || o.dup || o.is_disconnected() || o.machine != m || o.is_live() {
                continue;
            }
            if o.conn.is_none() && !o.opener.busy() && o.state == HostState::Down {
                o.reconnect_at_ns = 0;
                o.backoff_ms = 0;
            }
        }
    }

    /// When a live host in a multi-boot `machine` group drops (or leaves the
    /// group) and no other sibling in `machine` is live, immediately wake all
    /// non-`disconnected` offline siblings so bedside detects a rebooted OS
    /// right away.
    fn wake_standby_group(&mut self, machine: &str, exclude: Option<usize>) -> bool {
        if machine.is_empty() || !self.open {
            return false;
        }
        if self.hosts.iter().enumerate().any(|(oi, o)| Some(oi) != exclude && !o.dup && o.machine == machine && o.is_live()) {
            return false;
        }
        let mut woke = false;
        let wake = self.wake.as_ref().and_then(|w| w.try_clone().ok());
        for (oi, o) in self.hosts.iter_mut().enumerate() {
            if Some(oi) == exclude || o.dup || o.is_disconnected() || o.machine != machine {
                continue;
            }
            if o.conn.is_none() && !o.opener.busy() && matches!(o.state, HostState::Down | HostState::Idle) {
                o.backoff_ms = 0;
                o.reconnect_at_ns = 0;
                o.why.clear();
                o.start_connect(wake.as_ref());
                woke = true;
            }
        }
        woke
    }

    /// When a live host in a multi-boot `machine` group drops and no other
    /// sibling in that group is live, immediately wake all non-`disconnected`
    /// offline siblings so bedside detects a rebooted OS right away.
    fn wake_standby_siblings(&mut self, dropped_hi: usize) -> bool {
        let m = self.hosts.get(dropped_hi).map(|h| h.machine.clone()).unwrap_or_default();
        self.wake_standby_group(&m, Some(dropped_hi))
    }

    /// Update host `idx`'s `machine` multi-boot group live, immediately pausing
    /// or waking standby siblings in both the old and new groups as appropriate.
    pub fn set_machine(&mut self, idx: usize, machine: &str) {
        if idx >= self.hosts.len() {
            return;
        }
        let old_machine = std::mem::replace(&mut self.hosts[idx].machine, machine.to_string());
        if old_machine == machine {
            return;
        }
        let is_live = self.hosts[idx].is_live();
        if !old_machine.is_empty() && is_live {
            self.wake_standby_group(&old_machine, Some(idx));
        }
        if is_live {
            self.pause_standby_siblings(idx);
            return;
        }
        if self.hosts[idx].dup || self.hosts[idx].is_disconnected() {
            return;
        }
        let new_sibling_live = self.sibling_online(idx).is_some();
        let wake = self.wake.as_ref().and_then(|w| w.try_clone().ok());
        let h = &mut self.hosts[idx];
        if new_sibling_live {
            // Joining a group that already has a live sibling: settle into
            // quiet paused standby (0 background dials).
            if h.conn.is_none() && !h.opener.busy() && matches!(h.state, HostState::Down | HostState::Idle) {
                h.reconnect_at_ns = 0;
                h.backoff_ms = 0;
                h.state = HostState::Down;
            }
        } else if self.open && h.conn.is_none() && !h.opener.busy() && matches!(h.state, HostState::Down | HostState::Idle) && h.reconnect_at_ns == 0 {
            // Left a paused standby group and has no live sibling in the new
            // group: wake immediately to probe it.
            h.backoff_ms = 0;
            h.why.clear();
            h.start_connect(wake.as_ref());
        }
    }

    /// True when host `hi` belongs in the compact offline strip instead of the
    /// main card grid / table (manually disconnected, multi-boot standby with an
    /// online sibling, or persistently offline past the initial quick retries).
    pub(crate) fn is_offline_candidate(&self, hi: usize) -> bool {
        let Some(h) = self.hosts.get(hi) else { return false };
        if h.dup || h.copy_shown() {
            return false;
        }
        if h.is_disconnected() {
            return true;
        }
        if !h.is_live() && self.sibling_online(hi).is_some() {
            return true;
        }
        // Keep long-offline hosts folded during background retry attempts so
        // they do not flicker back into the grid/table every 5 minutes.
        matches!(h.state, HostState::Down | HostState::Connecting) && h.backoff_ms >= FLEET_OFFLINE_FOLD_MS
    }

    /// Hosts currently folded into the compact offline strip. Empty when `o`
    /// (`show_offline`) is on, a filter is active, or folding would leave zero
    /// visible hosts.
    pub(crate) fn folded_hosts(&self) -> Vec<usize> {
        if self.show_offline || !self.filter.is_empty() {
            return Vec::new();
        }
        let non_dup = self.hosts.iter().filter(|h| !h.dup).count();
        let folded: Vec<usize> = (0..self.hosts.len()).filter(|&i| self.is_offline_candidate(i)).collect();
        if folded.len() >= non_dup { Vec::new() } else { folded }
    }

    /// Total non-dup hosts that are disconnected, standby, or persistently offline.
    pub(crate) fn offline_count(&self) -> usize {
        (0..self.hosts.len()).filter(|&i| self.is_offline_candidate(i)).count()
    }

    /// Mark host `idx` disconnected or reconnected, dropping or opening its
    /// connection immediately.
    pub fn set_disconnected(&mut self, idx: usize, disc: bool) {
        let Some(h) = self.hosts.get_mut(idx) else { return };
        let was_live = h.is_live();
        h.disconnected = disc;
        if disc {
            h.drop_conn();
            h.opener.stop();
            h.reconnect_at_ns = 0;
            h.backoff_ms = 0;
            h.state = HostState::Disconnected;
            h.why.clear();
            if was_live {
                self.wake_standby_siblings(idx);
            }
        } else {
            h.drop_conn();
            h.opener.stop();
            h.backoff_ms = 0;
            h.reconnect_at_ns = 0;
            h.why.clear();
            h.state = HostState::Idle;
            if self.open && !h.dup {
                h.start_connect(self.wake.as_ref());
            }
        }
    }

    /// Immediately retry all non-disconnected, non-standby hosts that are down,
    /// auth-failed, or version-mismatched. Standby siblings of a currently-live
    /// multi-boot host stay paused (0 wasted dials). Returns how many hosts
    /// were retried.
    pub fn retry_now(&mut self) -> usize {
        if !self.open {
            return 0;
        }
        let mut n = 0;
        for hi in 0..self.hosts.len() {
            if self.hosts[hi].dup || self.hosts[hi].is_disconnected() || self.hosts[hi].conn.is_some() {
                continue;
            }
            if self.sibling_online(hi).is_some() {
                continue;
            }
            let h = &mut self.hosts[hi];
            if matches!(h.state, HostState::Down | HostState::AuthFailed | HostState::Version(_) | HostState::Idle) {
                h.backoff_ms = 0;
                h.reconnect_at_ns = 0;
                h.why.clear();
                h.start_connect(self.wake.as_ref());
                n += 1;
            }
        }
        n
    }

    /// Active health alert `(card_badge, table_state_badge)` for live host `idx`,
    /// or `None` when healthy or offline.
    pub(crate) fn host_health_alert(&self, idx: usize) -> Option<(&'static str, &'static str)> {
        health_alert(self.hosts.get(idx)?)
    }

    /// First live non-dup host index per non-empty `machine` group, computed in
    /// one O(N) pass so bulk status summaries avoid O(N²) `sibling_online` scans.
    pub(crate) fn live_machines(&self) -> std::collections::HashMap<&str, usize, sys::FastBuildHasher> {
        let mut map: std::collections::HashMap<&str, usize, sys::FastBuildHasher> = std::collections::HashMap::default();
        for (oi, o) in self.hosts.iter().enumerate() {
            if !o.dup && !o.machine.is_empty() && o.is_live() {
                map.entry(o.machine.as_str()).or_insert(oi);
            }
        }
        map
    }

    /// Status summary `(text, is_live, is_warn)` for the Hosts settings overlay.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn host_status_summary(&self, idx: usize, privacy: u8) -> (String, bool, bool) {
        let sib = self.hosts.get(idx).filter(|h| !h.is_disconnected() && !h.is_live()).and_then(|_| self.sibling_online(idx));
        self.host_status_summary_inner(idx, privacy, sib)
    }

    /// Status summary using a precomputed `live_machines` map (O(1) per host).
    pub(crate) fn host_is_live(&self, idx: usize) -> bool {
        self.hosts.get(idx).is_some_and(|h| h.is_live())
    }

    pub(crate) fn host_status_summary_with_live(
        &self,
        idx: usize,
        privacy: u8,
        live_machines: &std::collections::HashMap<&str, usize, sys::FastBuildHasher>,
    ) -> (String, bool, bool) {
        let sib = self.hosts.get(idx).and_then(|h| {
            if h.is_disconnected() || h.is_live() || h.machine.is_empty() {
                return None;
            }
            live_machines.get(h.machine.as_str()).copied().filter(|&si| si != idx)
        });
        self.host_status_summary_inner(idx, privacy, sib)
    }

    fn host_status_summary_inner(&self, idx: usize, privacy: u8, sibling: Option<usize>) -> (String, bool, bool) {
        let Some(h) = self.hosts.get(idx) else {
            return ("unknown".into(), false, false);
        };
        if h.is_disconnected() {
            return ("disconnected".into(), false, false);
        }
        if let Some(si) = sibling {
            let sib = self.hosts[si].config_label(privacy);
            return (format!("standby ({sib})"), false, false);
        }
        match h.state {
            HostState::Live if h.have && h.live_seen => {
                if let Some((badge, _)) = health_alert(h) {
                    (format!("live ({badge})"), true, true)
                } else {
                    ("live".into(), true, false)
                }
            }
            HostState::Live | HostState::Connecting => ("connecting…".into(), false, false),
            HostState::Down => ("offline".into(), false, true),
            HostState::AuthFailed => ("auth failed".into(), false, true),
            HostState::Version(_) => ("version err".into(), false, true),
            HostState::Idle => ("idle".into(), false, false),
            HostState::Disconnected => ("disconnected".into(), false, false),
        }
    }

    /// Drain completed background collector-copy loads into `self.hosts`.
    pub(crate) fn drain_copies(&mut self) -> bool {
        #[cfg(feature = "collector")]
        {
            let Some(loader) = self.copy_loader.as_ref() else {
                return false;
            };
            let resps = loader.drain();
            let mut changed = false;
            for resp in resps {
                if let Some(h) = self.hosts.get_mut(resp.hi) {
                    changed |= apply_copy_resp(h, resp);
                }
            }
            changed
        }
        #[cfg(not(feature = "collector"))]
        {
            false
        }
    }

    /// Headless/test helper: wait up to `ms` for any queued async copy loads
    /// to finish and apply their results.
    pub(crate) fn wait_copies(&mut self, ms: u64) {
        #[cfg(feature = "collector")]
        {
            if let Some(loader) = self.copy_loader.as_ref() {
                loader.wait_idle(ms);
            }
            self.drain_copies();
        }
        #[cfg(not(feature = "collector"))]
        let _ = ms;
    }

    /// Read the collector's copies of the hosts that do not answer (at
    /// most once a minute each, or at once for another period): their
    /// recent history for the cards, and with `period` the energy of that
    /// many days for the period view.
    ///
    /// Uses `(mtime, size, ino)` stamp caching on `<host>/state` to skip
    /// unchanged reloads completely, caches `power_inputs` and per-period
    /// `Energy` per stamp, and offloads disk I/O to a background worker
    /// whenever `self.wake` is set (interactive TUI).
    pub(crate) fn refresh_copies(&mut self, period: Option<u16>) {
        #[cfg(feature = "collector")]
        {
            self.drain_copies();
            let Some(root) = self.copies.clone() else { return };
            let now_ns = sys::mono_ns();
            let now = sys::now();
            let own_zone = matches!(crate::tz::view(), crate::tz::View::Host);
            let async_mode = self.wake.is_some();
            for hi in 0..self.hosts.len() {
                let h = &mut self.hosts[hi];
                if h.dup || !matches!(h.state, HostState::Down | HostState::AuthFailed | HostState::Version(_)) {
                    continue;
                }
                let period_start = period.map(|d| table::host_period_start(h.zone.as_ref(), d, now));
                let due = h.copy_at_ns == 0 || now_ns.saturating_sub(h.copy_at_ns) >= 60_000_000_000;

                // Decide what (if anything) must be loaded from disk.
                let (stamp, need_cards, cached_power_inputs) = if let Some(cv) = h.copy.as_mut() {
                    if due {
                        h.copy_at_ns = now_ns.max(1);
                        let stamp = state_stamp(&root, &h.name);
                        let unchanged = stamp.is_some() && cv.stamp == stamp;
                        if unchanged {
                            if let Some(start) = period_start {
                                if let Some(e) = cv.energy_for(start) {
                                    cv.period = start;
                                    h.energy = Some(e);
                                    continue;
                                }
                                (stamp, false, cv.power_inputs.clone())
                            } else {
                                continue;
                            }
                        } else {
                            (stamp, true, None)
                        }
                    } else if let Some(start) = period_start {
                        if let Some(e) = cv.energy_for(start) {
                            cv.period = start;
                            h.energy = Some(e);
                            continue;
                        }
                        (cv.stamp, false, cv.power_inputs.clone())
                    } else {
                        continue;
                    }
                } else if let Some(inf) = h.copy_loading {
                    if inf.period_days == period && (!due || inf.stamp == state_stamp(&root, &h.name)) {
                        continue;
                    }
                    let stamp = if due {
                        h.copy_at_ns = now_ns.max(1);
                        state_stamp(&root, &h.name)
                    } else {
                        inf.stamp
                    };
                    (stamp, true, None)
                } else {
                    if !due {
                        continue;
                    }
                    h.copy_at_ns = now_ns.max(1);
                    let stamp = state_stamp(&root, &h.name);
                    if stamp.is_none() && !root.join(crate::collector::copy::dir_name(&h.name)).is_dir() {
                        continue;
                    }
                    (stamp, true, None)
                };

                if let Some(inf) = h.copy_loading
                    && inf.stamp == stamp
                    && inf.period_days == period
                    && (inf.need_cards || !need_cards)
                {
                    continue;
                }

                self.copy_req_seq = self.copy_req_seq.wrapping_add(1).max(1);
                let req_id = self.copy_req_seq;
                let req = CopyReq {
                    hi,
                    req_id,
                    root: root.clone(),
                    host_name: h.name.clone(),
                    stamp,
                    need_cards,
                    period_days: period,
                    has_host_info: h.info.get("host").is_some(),
                    zone: h.zone.clone(),
                    own_zone,
                    cached_power_inputs,
                    now,
                };
                if async_mode {
                    if self.copy_loader.is_none() {
                        self.copy_loader = CopyLoader::spawn(self.wake.as_ref().and_then(|w| w.try_clone().ok()));
                    }
                    if let Some(loader) = self.copy_loader.as_ref() {
                        self.hosts[hi].copy_loading = Some(CopyInFlight { req_id, stamp, need_cards, period_days: period, period_start });
                        loader.enqueue(req);
                        continue;
                    }
                }
                let resp = compute_copy(req);
                apply_copy_resp(&mut self.hosts[hi], resp);
            }
        }
        #[cfg(not(feature = "collector"))]
        let _ = period;
    }

    /// Start connecting to every non-disconnected host (non-blocking).
    pub fn open(&mut self) {
        self.open = true;
        for h in &mut self.hosts {
            if h.is_disconnected() {
                h.state = HostState::Disconnected;
                h.reconnect_at_ns = 0;
                h.clear_top_followup();
                continue;
            }
            h.backoff_ms = 0;
            h.reconnect_at_ns = 0;
            if h.conn.is_none() && !h.dup {
                h.start_connect(self.wake.as_ref());
            }
        }
    }

    /// Close every connection (values and history stay for the next open).
    pub fn close(&mut self) {
        self.open = false;
        #[cfg(feature = "collector")]
        {
            self.copy_loader = None;
        }
        for h in &mut self.hosts {
            h.drop_conn();
            h.opener.stop();
            h.reconnect_at_ns = 0;
            #[cfg(feature = "collector")]
            {
                h.copy_loading = None;
            }
            h.state = if h.disconnected { HostState::Disconnected } else { HostState::Idle };
        }
    }

    /// Append the pollfds to wait on.
    pub fn fds(&mut self, out: &mut Vec<crate::sys::PollFd>) {
        self.fd_host.clear();
        if !self.open {
            return;
        }
        for (i, h) in self.hosts.iter().enumerate() {
            if let Some(cn) = &h.conn {
                out.push(crate::sys::pollfd(cn.fd(), crate::sys::POLLIN));
                self.fd_host.push(i);
            }
        }
    }

    /// Handle poll results for the fds() set; true when something changed.
    pub fn handle(&mut self, pfds: &[crate::sys::PollFd]) -> bool {
        let mut changed = false;
        for (k, p) in pfds.iter().enumerate().take(self.fd_host.len()) {
            if p.revents == 0 {
                continue;
            }
            changed |= self.read_host(self.fd_host[k], 0);
        }
        changed
    }

    /// Read what host `hi`'s connection has (waiting at most `ms`); true
    /// when a whole frame was in it, or the connection ended.
    fn read_host(&mut self, hi: usize, ms: u64) -> bool {
        let was_live = self.hosts[hi].is_live();
        let h = &mut self.hosts[hi];
        let Some(cn) = h.conn.as_mut() else { return false };
        match cn.fill(proto::ms(ms)) {
            Ok(Fill::Ready) => {
                h.last_frame_ns = sys::mono_ns();
                let got = drain(h);
                let changed = got.frames > 0 || h.conn.is_none();
                let now_live = h.is_live();
                // the names that tell one host from another come with info
                if got.info {
                    self.mark_dups();
                }
                if now_live {
                    self.pause_standby_siblings(hi);
                }
                changed
            }
            Ok(Fill::Eof) | Err(_) => {
                let sibling_live = self.sibling_online(hi).is_some();
                self.hosts[hi].drop_conn();
                self.hosts[hi].schedule_with_sibling(sibling_live);
                if was_live {
                    self.wake_standby_siblings(hi);
                }
                true
            }
            Ok(Fill::WouldBlock) => false,
        }
    }

    /// Whether the fleet currently displays cards (the only sub-view that shows
    /// each host's busiest process; table and period views do not).
    fn shows_top(&self) -> bool {
        !self.period_on && self.sub == Sub::Cards && !self.table_on && self.layout != table::Layout::Table
    }

    /// Connections that opened, and the timers: silent connections,
    /// reconnects that are due. True when something changed.
    pub fn tick(&mut self) -> bool {
        if !self.open {
            // what was still opening when the view closed
            for h in &mut self.hosts {
                h.opener.poll();
            }
            return false;
        }
        let now = sys::mono_ns();
        let shows_top = self.shows_top();
        let mut changed = self.drain_copies();
        for hi in 0..self.hosts.len() {
            if self.hosts[hi].dup || self.hosts[hi].is_disconnected() {
                // Drain any stopped in-flight opener so a late connection is
                // dropped and closed promptly instead of sitting in the channel.
                self.hosts[hi].opener.poll();
                self.hosts[hi].clear_top_followup();
                continue;
            }
            let sibling_live = self.sibling_online(hi).is_some();
            let mut dropped_live = false;
            {
                let h = &mut self.hosts[hi];
                changed |= h.conn.is_none() && h.finish_connect(sibling_live);
                if !shows_top || !h.can_poll_top() {
                    h.clear_top_followup();
                } else {
                    let followup = h.top_followup_at_ns != 0 && now >= h.top_followup_at_ns;
                    let regular = h.top_followup_at_ns == 0 && (h.top_req_ns == 0 || now.saturating_sub(h.top_req_ns) >= TOP_EVERY_NS);
                    if (followup || regular)
                        && let Some(cn) = h.conn.as_mut()
                    {
                        h.top_req_ns = now.max(1);
                        h.top_followup_at_ns = 0;
                        h.top_retry_armed = regular;
                        let _ = cn.send(&[6, 0, 0, 0, b'p', 0, 1, 0, 0, 0]); // cpu, n = 1, no pid list
                    }
                }
                if h.have
                    && h.state == HostState::Live
                    && h.info_req_ns != 0
                    && now.saturating_sub(h.info_req_ns) >= 60_000_000_000
                    && let Some(cn) = h.conn.as_mut()
                {
                    let mut b = Vec::with_capacity(8);
                    proto::empty_frame(&mut b, proto::req::INFO);
                    if cn.send(&b).is_ok() {
                        h.info_req_ns = now.max(1);
                    }
                }
                if h.conn.is_some() {
                    let quiet = (3 * h.interval_s as u64 * 1_000_000_000).max(10_000_000_000);
                    if now.saturating_sub(h.last_frame_ns) > quiet {
                        dropped_live = h.is_live();
                        h.drop_conn();
                        h.schedule_with_sibling(sibling_live);
                        changed = true;
                    }
                }
                if sibling_live && h.conn.is_none() && h.state == HostState::Down && h.reconnect_at_ns != 0 {
                    // A sibling came live since this retry was scheduled: cancel it and
                    // settle into quiet paused standby (0 background dials).
                    h.reconnect_at_ns = 0;
                    h.backoff_ms = 0;
                }
                if h.conn.is_none() && !sibling_live && h.reconnect_at_ns != 0 && now >= h.reconnect_at_ns {
                    h.reconnect_at_ns = 0;
                    h.start_connect(self.wake.as_ref());
                    changed = true;
                }
            }
            if dropped_live {
                changed |= self.wake_standby_siblings(hi);
            }
        }
        changed
    }

    /// Milliseconds until the next timer (capped at 1000).
    pub fn timeout_ms(&self) -> i32 {
        if !self.open {
            return 1000;
        }
        let now = sys::mono_ns();
        let shows_top = self.shows_top();
        let mut t: u64 = 1_000_000_000;
        for h in &self.hosts {
            if h.dup || h.is_disconnected() {
                continue;
            }
            if h.conn.is_none() && h.state == HostState::Down && h.reconnect_at_ns != 0 {
                t = t.min(h.reconnect_at_ns.saturating_sub(now));
            }
            if shows_top && h.can_poll_top() && h.top_followup_at_ns != 0 {
                t = t.min(h.top_followup_at_ns.saturating_sub(now));
            }
        }
        (t / 1_000_000 + 1) as i32
    }

    /// True while headless `gather` still needs to wait on host `hi`.
    fn host_gather_pending(&self, hi: usize) -> bool {
        let h = &self.hosts[hi];
        if h.dup || h.is_disconnected() || matches!(h.state, HostState::Down | HostState::Disconnected | HostState::AuthFailed | HostState::Version(_)) {
            return false;
        }
        if h.conn.is_none() && !h.opener.busy() {
            return false;
        }
        // A multi-boot sibling of an already-live host is paused standby:
        // do not stall headless dumps waiting for the inactive OS to time out.
        if !h.is_live() && h.conn.is_none() && self.sibling_online(hi).is_some() {
            return false;
        }
        !(h.live_seen && h.filled)
    }

    /// Headless: wait until every visible host has a live frame (or failed),
    /// at most `ms`.
    pub fn gather(&mut self, ms: u64) {
        let until = sys::mono_ns() + ms * 1_000_000;
        let mut pfds = Vec::new();
        while sys::mono_ns() < until {
            for hi in 0..self.hosts.len() {
                let sibling_live = self.sibling_online(hi).is_some();
                let h = &mut self.hosts[hi];
                if !h.is_disconnected() {
                    h.finish_connect(sibling_live);
                }
            }
            let mut done = true;
            let mut opening = false;
            for hi in 0..self.hosts.len() {
                if self.host_gather_pending(hi) {
                    done = false;
                    opening |= self.hosts[hi].opener.busy();
                }
            }
            if done {
                break;
            }
            pfds.clear();
            self.fds(&mut pfds);
            if pfds.is_empty() && !opening {
                break;
            }
            let left_ms = (until.saturating_sub(sys::mono_ns()) / 1_000_000).min(100) as i32;
            sys::poll(&mut pfds, if opening { left_ms.clamp(1, 5) } else { left_ms.max(1) });
            self.handle(&pfds);
        }
        let rem_ms = until.saturating_sub(sys::mono_ns()) / 1_000_000;
        self.wait_copies(rem_ms.max(1));
    }

    /// Show the cards (or table) or the period view. Called before each wait
    /// of the main loop: while the period view is shown it asks each host
    /// once a minute for its power series over the period.
    pub fn set_sub(&mut self, sub: Sub) {
        if sub != self.sub {
            for h in &mut self.hosts {
                h.period_req_ns = 0;
            }
            self.sub = sub;
        }
        if !self.open || sub != Sub::Period {
            return;
        }
        let now = sys::mono_ns();
        let pdays = self.period_days();
        for h in &mut self.hosts {
            if h.dup || h.state != HostState::Live || h.conn.is_none() {
                continue;
            }
            table::ask_period(h, pdays, now);
        }
    }

    /// The period view's period in days (`d`: 1, 7, 30).
    pub fn period_days(&self) -> u16 {
        const PERIODS: [u16; 3] = [1, 7, 30];
        PERIODS[self.pperiod.min(PERIODS.len() - 1)]
    }

    /// Headless: after gather(), ask for the period view and wait (at most
    /// `ms`) until every host has answered.
    pub fn gather_sub(&mut self, sub: Sub, ms: u64) {
        let until = sys::mono_ns() + ms * 1_000_000;
        let mut pfds = Vec::new();
        self.set_sub(sub);
        while sys::mono_ns() < until {
            let waiting = self.hosts.iter().any(|h| !h.dup && h.conn.is_some() && h.pending != 0);
            if !waiting {
                break;
            }
            pfds.clear();
            self.fds(&mut pfds);
            if pfds.is_empty() {
                break;
            }
            sys::poll(&mut pfds, 100);
            self.handle(&pfds);
            self.set_sub(sub);
        }
        let rem_ms = until.saturating_sub(sys::mono_ns()) / 1_000_000;
        self.wait_copies(rem_ms.max(1));
    }

    /// Hide every host that reports the same name as an earlier, visible
    /// one. Run over all hosts after each info, so the earlier entry wins
    /// whichever host answers first. Multi-boot siblings sharing an explicit
    /// `machine` group are exempt from deduplicating each other because two
    /// OSes on the same computer commonly share the same OS hostname.
    fn mark_dups(&mut self) {
        for i in 0..self.hosts.len() {
            if self.hosts[i].dup {
                continue;
            }
            let Some(name) = self.hosts[i].info.get("host") else { continue };
            let m = self.hosts[i].machine.as_str();
            let seen = self.hosts[..i].iter().any(|o| !o.dup && o.info.get("host") == Some(name) && (m.is_empty() || o.machine != m));
            if seen {
                let h = &mut self.hosts[i];
                // hidden for good: drop its connection, and a reconnect in
                // progress (its info is kept from the last connection)
                h.dup = true;
                h.drop_conn();
                h.opener.stop();
                h.reconnect_at_ns = 0;
                h.state = HostState::Idle;
            }
        }
    }
}

mod period;
pub(crate) mod table;

// ---------------------------------------------------------------- tests

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn fake_host(f: &mut Fleet, i: usize, kind: u8) {
        let h = &mut f.hosts[i];
        if kind == b'x' {
            h.state = HostState::Down;
            h.reconnect_at_ns = sys::mono_ns() + 4_000_000_000;
            return;
        }
        let names = [
            "cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp", "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t",
            "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx",
        ];
        h.dir.set_all(names.iter().map(|&n| (n, 1)));
        for (k, v) in h.dir.vals.iter_mut().enumerate() {
            *v = (5 + (k * 37) % 90) as i64;
        }
        h.dir.vals[3] = 64000;
        h.info.set(if kind == b'g' {
            b"host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
        } else {
            b"host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n"
        });
        h.have = true;
        h.live_seen = true;
        h.state = HostState::Live;
        h.last_frame_ns = sys::mono_ns();
        for _ in 0..300 {
            push_hist(h);
        }
    }

    fn hosts(list: &[(&str, &str)]) -> Vec<CfgHost> {
        list.iter().map(|&(n, a)| CfgHost { name: n.into(), addr: a.into(), ..Default::default() }).collect()
    }

    #[test]
    fn fleet_layout_writes_stay_inside_the_screen_at_every_size() {
        let hs = hosts(&[("local", "/nonexistent"), ("gpu-box", "127.0.0.1:1"), ("nas", "127.0.0.1:2"), ("away", "127.0.0.1:3")]);
        let mut f = Fleet::new(&hs);
        fake_host(&mut f, 0, b'g');
        fake_host(&mut f, 1, b'g');
        f.hosts[1].info.set(b"host=gpu-box2\ngpu.g0=RTX 3090\n");
        fake_host(&mut f, 2, b'n');
        fake_host(&mut f, 3, b'x');
        let mut s = Screen::default();
        for (w, h) in [(200, 55), (120, 40), (80, 24), (40, 60), (60, 40), (30, 20), (20, 5), (160, 12), (100, 10)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
            assert_eq!(s.clipped, 0, "fleet clipped at {w}x{h}");
        }
    }

    #[test]
    fn fleet_cards_name_the_gpu_after_the_cpu_and_hide_both_at_privacy_2() {
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1"), ("nas", "127.0.0.1:2")]));
        fake_host(&mut f, 0, b'g');
        fake_host(&mut f, 1, b'n');
        let mut s = Screen::default();
        s.resize(120, 40);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let all = s.frame_text();
        assert!(all.contains("┘Ryzen 5 5600X 6-Core · RTX 3090└"), "{all}");
        assert!(all.contains("┘Ryzen 3 PRO 5350GE└"), "no GPU: the CPU alone: {all}");
        s.clear();
        draw(&mut f, &Ctx { privacy: 2, ..Ctx::DEFAULT }, &mut s, "", None, None, None);
        let all = s.frame_text();
        assert!(!all.contains("RTX") && !all.contains("Ryzen"), "{all}");
        // the label: GPUs without vendor words, the CPU's alone when tight
        let mut info = Info::default();
        info.set(b"cpu=Apple M1 Pro\ngpu.m0=Apple M1 Pro GPU\n");
        assert_eq!(models_label(&info, 80).as_deref(), Some("Apple M1 Pro · M1 Pro GPU"));
        assert_eq!(models_label(&info, 20).as_deref(), Some("Apple M1 Pro"));
        info.set(b"cpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\ngpu.g1=NVIDIA GeForce RTX 3060\n");
        assert_eq!(models_label(&info, 80).as_deref(), Some("Ryzen 5 5600X 6-Core · RTX 3090, RTX 3060"));
        info.set(b"gpu.v0=V3D\n");
        assert_eq!(models_label(&info, 80).as_deref(), Some("V3D"));
        info.set(b"host=x\n");
        assert_eq!(models_label(&info, 80), None);
    }

    /// A host that does not answer shows the collector's copy: its CPU
    /// history and when it was pulled in the card, `(copy)` and its energy
    /// in the period view; a host without a copy stays "unreachable".
    #[cfg(feature = "collector")]
    #[test]
    fn fleet_shows_the_collectors_copy_of_a_host_that_does_not_answer() {
        let td = crate::store::TmpDir::new("fleet-copy");
        let now = sys::now();
        let start = now - now.rem_euclid(60) - 6 * 3600;
        let dir = td.0.join("nas");
        let b: Vec<proto::Bucket> = (0..6 * 60 + 1).map(|i| proto::Bucket { n: 60, min: 400 + i, avg: 500 + i, max: 600 + i }).collect();
        let w: Vec<proto::Bucket> = (0..6 * 60 + 1).map(|_| proto::Bucket { n: 60, min: 1200, avg: 1200, max: 1200 }).collect();
        let mut scratch = crate::codec::Scratch::new();
        let t = crate::collector::copy::M1;
        let mut from = start;
        while from < start + 6 * 3600 + 60 {
            let cstart = t.chunk_start(from);
            let to = (cstart + 86400).min(start + 6 * 3600 + 60);
            let (i0, i1) = (((from - start) / 60) as usize, ((to - start) / 60) as usize);
            let first = ((from - cstart) / 60) as usize;
            let p = [
                crate::store::Pulled { name: "cpu", scale: 10, first, b: &b[i0..i1], secs: &[] },
                crate::store::Pulled { name: "p.sys", scale: 10, first, b: &w[i0..i1], secs: &[] },
            ];
            crate::store::merge_pulled(&mut scratch, &dir, &t, cstart, &p).unwrap();
            from = to;
        }
        std::fs::write(dir.join("info"), "host=nas\ninterval=1\nprice_per_kwh=0.5\n").unwrap();
        std::fs::write(dir.join("state"), format!("next.1m={}\nok={}\n", start + 6 * 3600, now - 600)).unwrap();
        let mut f = Fleet::new(&hosts(&[("nas", "127.0.0.1:1"), ("away", "127.0.0.1:2")]));
        f.copies = Some(td.0.clone());
        // nas was live, then went down: its stale values give way to the copy
        fake_host(&mut f, 0, b'n');
        f.hosts[0].state = HostState::Down;
        f.hosts[0].reconnect_at_ns = sys::mono_ns() + 4_000_000_000;
        fake_host(&mut f, 1, b'x');
        let mut s = Screen::default();
        s.resize(100, 20);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let all = s.frame_text();
        // 10m stays "10m" for the next 59 seconds (2m would turn into "121s"
        // after one second of a slow runner, #196)
        assert!(all.contains("collector copy · pulled 10m ago"), "{all}");
        assert!(f.hosts[0].copy_shown());
        assert!(all.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)), "the copy's CPU graph: {all}");
        assert!(!f.hosts[1].copy_shown());
        // the period view: today's energy from the copy, 120 W for the
        // part of today it holds (the minute now in it, at least)
        f.period_on = true;
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let all = s.frame_text();
        assert!(all.contains("nas (copy)"), "{all}");
        let e = f.hosts[0].energy.expect("energy from the copy");
        assert!(e.covered_s > 0.0 && (e.wh * 3600.0 / e.covered_s - 120.0).abs() < 0.01, "{e:?}");
    }

    #[test]
    #[cfg(feature = "net")]
    fn fleet_asks_for_nothing_before_the_handshake_is_done() {
        // regression: after a reconnect `have` and `info` were still set, so
        // the top-process request went out mid-handshake; a daemon with
        // auth = required refused it, and the card stuck at "auth failed"
        use std::io::Read;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        let mut f = Fleet::new(&hosts(&[("gpu-box", &addr)]));
        f.hosts[0].info.set(b"host=gpu-box\nprocs=cpu,mem\n");
        f.hosts[0].have = true;
        f.open();
        assert_eq!(f.hosts[0].state, HostState::Connecting);
        let (mut srv, _) = l.accept().unwrap();
        srv.set_read_timeout(Some(std::time::Duration::from_millis(200))).unwrap();
        f.tick();
        let mut got = Vec::new();
        let mut b = [0u8; 256];
        while let Ok(n) = srv.read(&mut b) {
            if n == 0 {
                break;
            }
            f.tick();
            got.extend_from_slice(&b[..n]);
        }
        // the hello, with this protocol's version
        let mut hello = Vec::new();
        crate::auth::client_hs("").unwrap().first_frame(&mut hello);
        assert_eq!(got, hello, "only the hello frame before authenticating");
    }

    #[test]
    fn fleet_hides_a_host_that_reports_the_same_name_as_an_earlier_one() {
        let hs = hosts(&[("local", "/x"), ("mac", "/y")]);
        let mut f = Fleet::new(&hs);
        f.hosts[0].info.set(b"host=mac\n");
        f.hosts[1].info.set(b"host=mac\n");
        f.mark_dups();
        assert!(!f.hosts[0].dup && f.hosts[1].dup);
    }

    #[test]
    fn fleet_the_top_process_name_is_cut_to_32_bytes_on_a_character_boundary() {
        // regression: the name was cut to 32 characters only (up to 128
        // bytes), not to 32 bytes
        let hs = hosts(&[("local", "/x")]);
        let mut f = Fleet::new(&hs);
        let h = &mut f.hosts[0];
        let cases = [
            ("Ä".repeat(20), "Ä".repeat(16)), // 2-byte: 32 bytes exactly
            ("€".repeat(20), "€".repeat(10)), // 3-byte: 30, not 33
            ("😀".repeat(9), "😀".repeat(8)), // 4-byte: 32
            ("a".repeat(40), "a".repeat(32)),
            ("x".repeat(31) + "Ä", "x".repeat(31)), // a character straddling byte 32
            ("short Ä".to_string(), "short Ä".to_string()),
        ];
        for (name, want) in cases {
            let p = format!("sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t{name}\t\n");
            h.on_top(p.as_bytes());
            assert_eq!(h.top_name, want);
        }
    }

    #[test]
    fn fleet_duplicate_hosts_do_not_depend_on_which_info_frame_arrives_first() {
        // regression: the later entry's info arriving first left
        // both shown; a hidden host also drops its reconnect
        let hs = hosts(&[("local", "/x"), ("mac", "/y"), ("other", "/z")]);
        let names: [&[u8]; 3] = [b"host=mac\n", b"host=mac\n", b"host=gpu-box\n"];
        for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0], [1, 2, 0]] {
            let mut f = Fleet::new(&hs);
            let mut peers = Vec::new();
            for h in &mut f.hosts {
                let (a, b) = crate::sys::LocalStream::pair().unwrap();
                h.established(Conn::new(proto::Stream::Local(a)));
                peers.push(b);
            }
            f.hosts[1].reconnect_at_ns = 1;
            for i in order {
                f.hosts[i].info.set(names[i]);
                f.mark_dups();
            }
            assert!(!f.hosts[0].dup && f.hosts[1].dup && !f.hosts[2].dup);
            assert!(f.hosts[1].conn.is_none() && f.hosts[1].reconnect_at_ns == 0);
            assert!(f.hosts[0].conn.is_some() && f.hosts[2].conn.is_some());
        }
    }

    /// Regression: a 4-byte `n.tx` / `n.rx` from a daemon sliced past its end.
    #[test]
    fn fleet_survives_short_series_names() {
        let hs = hosts(&[("local", "/nonexistent")]);
        let mut f = Fleet::new(&hs);
        fake_host(&mut f, 0, b'g');
        let h = &mut f.hosts[0];
        let names = ["cpu", "n.rx", "n.tx", "d.u", "g0.u", "fs.size", "n.rxtot"];
        h.dir.set_all(names.iter().map(|&n| (n, 1)));
        h.dir.vals = vec![25, 100, 50, 10, 15, 1000, 500];
        h.info.set(b"host=x\nif.=ether\ngpu.=x\nboot=-1e300\n");
        let mut s = Screen::default();
        for (w, ht) in [(120, 40), (50, 20), (23, 9)] {
            s.resize(w, ht);
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
            assert_eq!(s.clipped, 0, "clipped at {w}x{ht}");
            let txt = s.frame_text();
            assert!(txt.contains("¹x") && txt.contains("25%"), "expected host card at {w}x{ht}:\n{txt}");
        }
    }

    #[test]
    fn fleet_a_reconnected_host_is_not_live_before_its_first_live_frame() {
        // regression: established() marked the host live with the old values
        let hs = hosts(&[("gpu-box", "127.0.0.1:1")]);
        let mut f = Fleet::new(&hs);
        fake_host(&mut f, 0, b'g');
        let h = &mut f.hosts[0];
        assert_eq!(&*state_label(h, None).0, "live");
        let (a, mut b) = crate::sys::LocalStream::pair().unwrap();
        h.lost();
        h.established(Conn::new(proto::Stream::Local(a)));
        let (t, warn) = state_label(h, None);
        assert_ne!(&*t, "live");
        assert!(warn);
        // a live frame (t = 1 s, no values)
        let mut fr = Vec::new();
        proto::live_frame(&mut fr, 1000, std::iter::empty());
        std::io::Write::write_all(&mut b, &fr).unwrap();
        assert!(matches!(h.conn.as_mut().unwrap().fill(proto::ms(1000)), Ok(Fill::Ready)));
        drain(h);
        assert_eq!(&*state_label(h, None).0, "live");
    }

    #[test]
    fn fleet_connects_off_the_ui_thread() {
        let hs = hosts(&[("a", "127.0.0.1:1"), ("b", "127.0.0.1:2")]);
        let mut f = Fleet::new(&hs);
        f.open();
        let until = sys::mono_ns() + 5_000_000_000;
        let mut pfds = Vec::new();
        while (f.hosts[0].state != HostState::Down || f.hosts[1].state != HostState::Down) && sys::mono_ns() < until {
            pfds.clear();
            f.fds(&mut pfds);
            sys::poll(&mut pfds, 20);
            f.handle(&pfds);
            f.tick();
        }
        // port 1 and 2 on localhost refuse: both down, to be retried
        assert_eq!(f.hosts[0].state, HostState::Down);
        assert!(!f.hosts[0].opener.busy() && f.hosts[0].reconnect_at_ns != 0);
    }

    /// NET-11: a resolver that hangs holds one thread per host, however
    /// often the host is retried or the view reopened (Opener::start); what
    /// opens while the view is closed is closed again.
    #[test]
    fn fleet_keeps_one_attempt_per_host_while_a_resolver_hangs() {
        let mut f = Fleet::new(&hosts(&[("a", "127.0.0.1:1")]));
        f.open = true;
        let (tx, rx) = std::sync::mpsc::channel();
        f.hosts[0].opener = Opener::fake(rx);
        f.hosts[0].state = HostState::Connecting;
        // past its deadline: down, to be retried, the lookup still out
        f.hosts[0].opener.expire();
        assert!(f.tick() && f.hosts[0].state == HostState::Down);
        f.hosts[0].reconnect_at_ns = 1;
        assert!(f.tick() && f.hosts[0].state == HostState::Connecting);
        f.close();
        f.open();
        assert_eq!(f.hosts[0].state, HostState::Connecting);
        f.close();
        let (a, mut b) = LocalStream::pair().unwrap();
        tx.send(Ok(Conn::new(proto::Stream::Local(a)))).expect("the first attempt's receiver is still there");
        assert!(!f.tick() && f.hosts[0].conn.is_none());
        assert_eq!(std::io::Read::read(&mut b, &mut [0u8; 8]).unwrap(), 0, "closed, nothing sent");
    }

    #[test]
    fn fleet_full_does_not_reset_backoff() {
        let mut f = Fleet::new(&hosts(&[("a", "127.0.0.1:1")]));
        let h = &mut f.hosts[0];
        for wait in [2000, 4000, 8000, 16_000, 32_000, 64_000, 128_000, 256_000, 300_000, 300_000] {
            let (tx, rx) = std::sync::mpsc::channel();
            h.opener = Opener::fake(rx);
            tx.send(Err(ConnError::Server(bedside_client::ServerError::Full))).unwrap();
            assert!(h.finish_connect(false));
            assert_eq!(h.backoff_ms, wait);
            assert_eq!(h.why, "daemon is full");
            assert_eq!(h.state, HostState::Down);
        }
    }

    /// Hosts lost in the same instant do not all come back in one.
    #[test]
    fn fleet_retries_are_spread_out() {
        let mut f = Fleet::new(&hosts(&[("a", "127.0.0.1:1")]));
        let h = &mut f.hosts[0];
        let mut waits = std::collections::HashSet::new();
        for _ in 0..32 {
            h.backoff_ms = 5000;
            let t0 = sys::mono_ns();
            h.schedule_with_sibling(false);
            let ms = (h.reconnect_at_ns - t0) / 1_000_000;
            assert!((10_000..=12_600).contains(&ms), "{ms}");
            waits.insert(ms / 10);
        }
        assert!(waits.len() > 4, "{waits:?}");
    }

    /// NET-6 and SEC-3: what the daemon says during the handshake decides
    /// whether the host is tried again, and the card says why.
    #[test]
    fn fleet_retries_a_refusal_that_can_pass_and_says_why() {
        let refuse = |f: &mut Fleet, e: AuthError| {
            let h = &mut f.hosts[0];
            let (tx, rx) = std::sync::mpsc::channel();
            h.opener = Opener::fake(rx);
            tx.send(Err(ConnError::Auth(e))).unwrap();
            assert!(h.finish_connect(false) && h.conn.is_none());
            let wait_s = if h.reconnect_at_ns == 0 { 0 } else { (h.reconnect_at_ns - sys::mono_ns()) / 1_000_000_000 };
            (h.state, wait_s, state_label(h, None).0)
        };
        let mut f = Fleet::new(&hosts(&[("nas", "/x")]));
        f.open = true;
        // the rate limit: a minute, then longer, at most 5 minutes and a quarter
        let (st, w, label) = refuse(&mut f, AuthError::RateLimited);
        assert!(st == HostState::Down && (59..=76).contains(&w), "{st:?} {w}");
        assert!(label.starts_with("refused, retrying in ") && label.contains("too many failed attempts"), "{}", &*label);
        for _ in 0..5 {
            refuse(&mut f, AuthError::RateLimited);
        }
        assert!((299..=376).contains(&refuse(&mut f, AuthError::RateLimited).1));
        // any other trouble: from 10 s
        f.hosts[0].backoff_ms = 0;
        let (st, w, label) = refuse(&mut f, AuthError::Other("TooManyClients".into()));
        assert!(st == HostState::Down && (9..=13).contains(&w), "{st:?} {w}");
        assert!(label.contains("TooManyClients"), "{}", &*label);
        // a token the daemon does not take: not again
        let (st, w, label) = refuse(&mut f, AuthError::Rejected);
        assert_eq!((st, w), (HostState::AuthFailed, 0));
        assert_eq!(&*label, "auth failed: token rejected");
    }

    /// TUI-2: the names are compared when one can have changed, not on
    /// every sample.
    #[test]
    fn fleet_looks_for_duplicates_after_an_info_only() {
        let mut f = Fleet::new(&hosts(&[("local", "/x"), ("mac", "/y")]));
        let mut peers = Vec::new();
        for h in &mut f.hosts {
            let (a, b) = crate::sys::LocalStream::pair().unwrap();
            h.established(Conn::new(proto::Stream::Local(a)));
            h.state = HostState::Live;
            h.info.set(b"host=mac\n");
            peers.push(b);
        }
        let mut live = Vec::new();
        proto::live_frame(&mut live, 1000, std::iter::empty());
        // half a frame: nothing to draw
        std::io::Write::write_all(&mut peers[1], &live[..6]).unwrap();
        assert!(!f.read_host(1, 1000));
        std::io::Write::write_all(&mut peers[1], &live[6..]).unwrap();
        assert!(f.read_host(1, 1000));
        assert!(!f.hosts[1].dup);
        let mut info = Vec::new();
        let at = proto::begin(&mut info, resp::INFO);
        info.extend_from_slice(b"host=mac\n");
        proto::end(&mut info, at);
        std::io::Write::write_all(&mut peers[1], &info).unwrap();
        assert!(f.read_host(1, 1000));
        assert!(f.hosts[1].dup);
    }

    #[test]
    fn fleet_scroll_math_every_host_reachable_cards_never_squeezed() {
        let sizes = [(40, 80), (80, 24), (120, 40), (200, 60), (50, 100), (60, 40), (100, 10), (30, 5)];
        for n in [1usize, 16, 40, 100] {
            for (w, h) in sizes {
                let min_h = card_min(w, h);
                let g0 = grid_for(w, h, n, 0);
                assert!(g0.vis >= 1 && g0.vis <= g0.rows);
                assert!(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n);
                // the rows shown share the space exactly
                let sum: usize = (0..g0.vis).map(|r| g0.row_h(r)).sum();
                assert_eq!(g0.avail, sum);
                if g0.scrolls() {
                    // scrolling instead of squeezing: every card gets card_min(w, h)
                    if g0.avail >= min_h {
                        assert!(g0.row_h(g0.vis - 1) >= min_h);
                    }
                    assert!(g0.footer); // the "more" counts have a row
                    assert_eq!(g0.above(), 0);
                    assert!(g0.below(n) > 0);
                    // scrolled to the end: the last host is shown, nothing below
                    let ge = grid_for(w, h, n, 1 << 20);
                    assert_eq!(ge.first, ge.rows - ge.vis);
                    assert_eq!(ge.below(n), 0);
                    assert!(ge.above() > 0);
                    // above + shown + below = every host, at every offset
                    for sc in 0..=ge.first {
                        let g = grid_for(w, h, n, sc);
                        let shown = n.min((g.first + g.vis) * g.cols) - g.first * g.cols;
                        assert_eq!(n, g.above() + shown + g.below(n));
                    }
                } else {
                    assert_eq!(g0.below(n), 0);
                    if g0.avail >= min_h * g0.rows {
                        assert!(g0.row_h(g0.vis - 1) >= min_h);
                    }
                }
            }
        }
        // one host never scrolls; a hundred do where one column holds few
        assert!(!grid_for(80, 24, 1, 0).scrolls());
        assert!(!grid_for(200, 60, 16, 0).scrolls());
        let g = grid_for(80, 24, 100, 0);
        assert_eq!(g.cols, 1);
        assert_eq!(g.vis, 4); // 23 rows / 5
        assert_eq!(grid_for(80, 24, 100, 99).first, 96);
        assert_eq!(grid_for(200, 60, 100, 0).cols, 2);
    }

    #[test]
    fn mobile_fleet_cards_keep_minimum_height_and_scroll_on_overflow() {
        let g = grid_for(44, 39, 4, 0);
        assert_eq!(g.cols, 1);
        assert!(g.scrolls());
        assert_eq!(g.vis, 3);
        assert!(g.row_h(0) >= MOBILE_CARD_MIN);
        assert!(g.row_h(2) >= MOBILE_CARD_MIN);
        assert_eq!(g.above(), 0);
        assert_eq!(g.below(4), 1);

        let g_short = grid_for(44, 33, 4, 0);
        assert!(g_short.scrolls());
        assert_eq!(g_short.vis, 2);
        assert!(g_short.row_h(1) >= MOBILE_CARD_MIN);
        assert_eq!(g_short.below(4), 2);

        let mut f = Fleet::new(&hosts(&[("alpha", "127.0.0.1:1"), ("bravo", "127.0.0.1:2"), ("charlie", "127.0.0.1:3"), ("delta", "127.0.0.1:4")]));
        for i in 0..4 {
            fake_host(&mut f, i, b'g');
            f.hosts[i].info.set(format!("host=node-{i}\ncpu=Test CPU\ngpu.g0=RTX 3090\n").as_bytes());
        }
        let mut s = Screen::default();
        s.resize(44, 39);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(!f.table_on, "mobile Auto should stay in scrolling Cards mode");
        assert!(f.grid.scrolls());
        let all = s.frame_text();
        let foot = s.row_text(s.h - 1);
        assert!(foot.contains("▼ 1 more"), "{foot}");
        assert!(all.matches("▲ cpu").count() == 3 && all.matches("gpu ▼").count() == 3, "{all}");
        assert!(all.contains("node-0") && all.contains("node-2") && !all.contains("node-3"), "{all}");

        assert!(f.nav(Nav::Down));
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(f.scroll, 1);
        let foot = s.row_text(s.h - 1);
        let all = s.frame_text();
        assert!(foot.contains("▲ 1 more"), "{foot}");
        assert!(all.contains("node-3") && !all.contains("node-0"), "{all}");
    }

    #[test]
    fn fleet_scrolls_past_16_hosts_counts_only_when_there_is_more_cards_clickable() {
        let list: Vec<CfgHost> = (0..100).map(|i| CfgHost { name: format!("h{i}"), addr: "/nonexistent".into(), ..Default::default() }).collect();
        for n in [1usize, 16, 40, 100] {
            let mut f = Fleet::new(&list[..n]);
            f.layout = table::Layout::Cards;
            assert_eq!(f.extra, 0);
            for i in 0..n {
                fake_host(&mut f, i, b"gnx"[i % 3]);
            }
            let mut s = Screen::default();
            for (w, h) in [(40, 80), (80, 24), (120, 40), (200, 60)] {
                s.resize(w, h);
                let mut sc = 0;
                loop {
                    f.scroll = sc;
                    s.clear();
                    s.clipped = 0;
                    let mut hits = Hits::default();
                    draw(&mut f, &Ctx::DEFAULT, &mut s, "", Some(&mut hits), None, None);
                    assert_eq!(s.clipped, 0);
                    let g = f.grid;
                    let foot = s.row_text(s.h - 1);
                    // no misleading UI: a count only when it scrolls somewhere
                    assert_eq!(g.above() > 0, foot.contains('▲'), "{foot}");
                    assert_eq!(g.below(n) > 0, foot.contains('▼'), "{foot}");
                    assert!(!foot.contains("not shown"));
                    // the top-left card is the first host of the first row shown
                    assert_eq!(hits.at(1, 1), Some(Act::Host(g.first * g.cols)));
                    if g.below(n) > 0 {
                        assert!(hits.has(Act::Nav(Nav::PageDown)));
                    }
                    if g.above() > 0 {
                        assert!(hits.has(Act::Nav(Nav::PageUp)));
                    }
                    // a hint is clickable exactly when it is shown whole
                    assert_eq!(foot.contains("f host view"), hits.has(Act::Key(b'f')));
                    if !g.scrolls() || g.below(n) == 0 {
                        break;
                    }
                    sc += 1;
                }
                if n == 100 {
                    assert!(f.grid.scrolls());
                }
            }
        }
    }

    #[test]
    fn fleet_footer_counts_hosts_past_the_ones_it_can_show() {
        // regression: hosts past the cap were dropped without a word
        let list: Vec<CfgHost> = (0..MAX_HOSTS + 4).map(|_| CfgHost { name: "h".into(), addr: "/nonexistent".into(), ..Default::default() }).collect();
        let mut f = Fleet::new(&list);
        assert_eq!(f.extra, 4);
        let mut s = Screen::default();
        s.resize(200, 60);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(s.row_text(s.h - 1).contains("+4 not shown"));
    }

    /// The fleet's cards and table: at privacy 1 and 2 no host name or
    /// home-directory program name shows.
    #[test]
    fn privacy_hides_work_in_the_fleet_views() {
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1"), ("nas", "127.0.0.1:2")]));
        for (i, kind) in [(0, b'g'), (1, b'n')] {
            fake_host(&mut f, i, kind);
            let h = &mut f.hosts[i];
            // Linux: the comm only; the command line was in a home directory
            h.on_top(b"sort=cpu\nkeys=cpu\n\n7\tu\t99.0\t1\t0\t0\t-\t-\t1\tzqtool\t/home/u/zqproj/zqtool --x\n");
            assert!(h.top_home && h.top_name == "zqtool", "{}", h.top_name);
        }
        let mut s = Screen::default();
        for lvl in 0..3 {
            let anon = crate::tui::anon::Anon::new();
            let cx = Ctx { privacy: lvl, anon: &anon, ..Ctx::DEFAULT };
            let mut frames = Vec::new();
            for (what, w, h, layout) in [("cards", 260, 40, table::Layout::Cards), ("table", 60, 40, table::Layout::Table)] {
                s.resize(w, h);
                s.clear();
                f.sub = Sub::Cards;
                f.layout = layout;
                draw(&mut f, &cx, &mut s, "", None, None, None);
                frames.push((what, s.frame_text()));
            }
            // the cards name each host's busiest program
            assert!(frames[0].1.contains("top "), "{}", frames[0].1);
            for (what, all) in &frames {
                if *what == "cards" {
                    assert_eq!(all.contains("zq"), lvl == 0, "{what} at privacy {lvl}:\n{all}");
                } else {
                    assert!(!all.contains("zq"), "{what} at privacy {lvl}:\n{all}");
                }
                assert!(lvl == 0 || !all.contains("/home/u"), "{what} at privacy {lvl}:\n{all}");
                if lvl > 0 {
                    assert!(all.contains("host 1") && !all.contains("gpu-box"), "{what} at privacy {lvl}:\n{all}");
                } else {
                    assert!(all.contains("gpu-box"), "{what} at privacy {lvl}:\n{all}");
                }
            }
        }
    }

    /// TUI-038: Fleet cards honor Fahrenheit `temp_scale` (65°C == 149°F).
    #[test]
    fn fleet_card_honors_fahrenheit_temp_scale() {
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1")]));
        fake_host(&mut f, 0, b'g');
        f.hosts[0].dir.set("t.cpu", 1, 65);
        let opts = crate::tui::btheme::Opts { temp_scale: crate::tui::btheme::TempScale::Fahrenheit, ..crate::tui::btheme::Opts::default() };
        let anon = crate::tui::anon::Anon::new();
        let cx = Ctx::new(&crate::tui::btheme::DEFAULT_THEME, &opts, 0, &anon);
        let mut s = Screen::default();
        s.resize(80, 20);
        f.layout = table::Layout::Cards;
        draw(&mut f, &cx, &mut s, "", None, None, None);
        let txt = s.frame_text();
        assert!(txt.contains("149°F") && !txt.contains("65°C"), "Fleet card must honor Fahrenheit temp_scale:\n{txt}");
    }

    #[test]
    fn fleet_top_proc_polls_only_in_cards_view_at_15s_with_cold_followup() {
        use std::io::Read;
        let hs = hosts(&[("gpu-box", "/x")]);
        let mut f = Fleet::new(&hs);
        let (a, mut peer) = crate::sys::LocalStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let h = &mut f.hosts[0];
        h.conn = Some(Conn::new(proto::Stream::Local(a)));
        h.info.set(b"host=gpu-box\nprocs=cpu,mem\n");
        h.have = true;
        h.live_seen = true;
        h.state = HostState::Live;
        h.last_frame_ns = sys::mono_ns();
        f.open = true;

        let drain_peer = |peer: &mut crate::sys::LocalStream| -> Vec<u8> {
            let mut out = Vec::new();
            let mut buf = [0u8; 64];
            while let Ok(n) = peer.read(&mut buf) {
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            out
        };

        // Table and period views do not display top-proc, so tick() sends no `p` frames.
        f.table_on = true;
        f.tick();
        assert!(drain_peer(&mut peer).is_empty(), "table view must not poll procs");
        f.table_on = false;
        f.layout = table::Layout::Table;
        f.tick();
        assert!(drain_peer(&mut peer).is_empty(), "Table layout must not poll procs");
        f.layout = table::Layout::Cards;
        f.period_on = true;
        f.tick();
        assert!(drain_peer(&mut peer).is_empty(), "period view must not poll procs");
        f.period_on = false;
        f.sub = Sub::Period;
        f.tick();
        assert!(drain_peer(&mut peer).is_empty(), "Period sub-view must not poll procs");

        // Cards view sends one `p (n=1)` frame on first due tick, then holds off for 15 s.
        f.sub = Sub::Cards;
        f.tick();
        let want = [6u8, 0, 0, 0, b'p', 0, 1, 0, 0, 0];
        assert_eq!(drain_peer(&mut peer), want);
        assert!(f.hosts[0].top_retry_armed);

        // Even 14 s later (< 15 s TOP_EVERY_NS), no keepalive thrash frame is sent.
        f.hosts[0].top_req_ns = sys::mono_ns().saturating_sub(14_000_000_000).max(1);
        f.tick();
        assert!(drain_peer(&mut peer).is_empty(), "must wait full 15 s between polls");

        // A cold baseline reply (window=0, cpu=`-` or empty) preserves existing
        // top_name/top_cpu and arms a single follow-up after TOP_FOLLOWUP_NS.
        f.hosts[0].top_name = "old".into();
        f.hosts[0].top_cpu = Some(12.0);
        f.hosts[0].on_top(b"sort=cpu\nwindow=0.00\n\n");
        assert_eq!(f.hosts[0].top_name, "old");
        assert_eq!(f.hosts[0].top_cpu, Some(12.0));
        assert!(f.hosts[0].top_followup_at_ns != 0 && !f.hosts[0].top_retry_armed);

        // Follow-up deadline shortens timeout_ms() so the TUI wakes promptly.
        f.hosts[0].top_followup_at_ns = sys::mono_ns() + 100_000_000;
        assert!(f.timeout_ms() <= 150, "timeout_ms={}", f.timeout_ms());

        // Once the follow-up deadline arrives, exactly one follow-up `p` frame is sent.
        f.hosts[0].top_followup_at_ns = 1;
        f.tick();
        assert_eq!(drain_peer(&mut peer), want);
        assert_eq!(f.hosts[0].top_followup_at_ns, 0);

        // Warm reply with unknown CPU (window > 0) does not trigger a cold retry.
        f.hosts[0].top_retry_armed = true;
        f.hosts[0].on_top(b"sort=cpu\nwindow=2.00\n\n1\troot\t-\t100\t-\t-\t-\t-\t-\tinit\t\n");
        assert_eq!(f.hosts[0].top_followup_at_ns, 0);
        assert_eq!(f.hosts[0].top_cpu, None);

        // Warm reply updates top_name/top_cpu and resets to the 15 s cadence.
        f.hosts[0].on_top(b"sort=cpu\nwindow=2.00\n\n7\tu\t88.5\t100\t-\t-\t-\t-\t-\trustc\t\n");
        assert_eq!(f.hosts[0].top_name, "rustc");
        assert_eq!(f.hosts[0].top_cpu, Some(88.5));
        f.tick();
        assert!(drain_peer(&mut peer).is_empty());

        // Switching to table view cancels any pending cold follow-up.
        f.hosts[0].top_followup_at_ns = 1;
        f.table_on = true;
        f.tick();
        assert!(drain_peer(&mut peer).is_empty());
        assert_eq!(f.hosts[0].top_followup_at_ns, 0);
    }

    pub(crate) fn seed_hover_host(f: &mut Fleet, i: usize, kind: u8, interval_s: u32, last_t: i64, cpu_val: f64, gpu_val: f64) {
        fake_host(f, i, kind);
        let h = &mut f.hosts[i];
        h.interval_s = interval_s;
        h.last_t = last_t;
        h.h_cpu.clear();
        h.h_gpu[0].clear();
        for step in 0..300 {
            // Distinct ramp so left vs right columns have different values, ending at exact cpu_val / gpu_val
            let c = if step == 299 { cpu_val } else { (10.0 + (step % 60) as f64).min(95.0) };
            let g = if step == 299 { gpu_val } else { (5.0 + (step % 40) as f64).min(90.0) };
            h.h_cpu.push(Some(c));
            h.h_gpu[0].push(Some(g));
        }
    }

    #[test]
    fn fleet_card_graph_hover_crosshair_exact_values_intervals_and_narrow_cards() {
        let now = sys::now();
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1"), ("slow-nas", "127.0.0.1:2")]));
        f.layout = table::Layout::Cards;
        seed_hover_host(&mut f, 0, b'g', 1, now, 41.0, 18.0);
        seed_hover_host(&mut f, 1, b'n', 5, now - 60, 73.0, 0.0);

        let mut s = Screen::default();
        s.resize(160, 26);
        let mut gz = GraphZones::default();
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut gz));

        let card0 = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(0)).expect("host 0 main graph");
        let card1 = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(1)).expect("host 1 main graph");
        let cpu_sp0 = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCpuSpark(0)).expect("host 0 cpu spark");
        let gpu_sp0 = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetGpuSpark(0, 0)).expect("host 0 gpu spark");
        let cpu_sp1 = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCpuSpark(1)).expect("host 1 cpu spark");
        assert!(card0.h >= 4, "host 0 card should show mirrored CPU/GPU graph");

        // 1. Hover rightmost column of Host 0 main mirrored CPU/GPU graph:
        //    must draw crosshair (including `┼` on divider row) and exact "CPU 41% · GPU 18%".
        let col0 = card0.w - 1;
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(0), col: col0 }), None);
        assert_eq!(s.clipped, 0);
        let all = s.frame_text();
        assert!(all.contains("┆ ") && all.contains("CPU 41%") && all.contains("GPU 18%"), "host 0 hover readout:\n{all}");
        // Verify crosshair intersection `┼` appears on the mirrored divider row at exact column x.
        let cx_x = card0.x + col0;
        let has_cross = (card0.y..card0.y + card0.h).any(|y| s.back[y * s.w + cx_x].ch == '┼');
        assert!(has_cross, "expected ┼ divider intersection at x={cx_x}:\n{all}");

        // 2. Hover rightmost column of Host 1 (interval_s = 5, stale by 60s):
        //    must show exact "CPU 73%" and staleness (never "now")!
        let host1_last_t = f.hosts[1].last_t;
        let col1 = card1.w - 1;
        s.clear();
        let t_before = sys::now();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(1), col: col1 }), None);
        let t_after = sys::now();
        let all1 = s.frame_text();
        let age_ok = (t_before..=t_after).any(|t| {
            let age_ms = ((t - host1_last_t).max(0) as u64).saturating_mul(1000);
            all1.contains(&format!("-{}", crate::tui::live_span_str(age_ms)))
        });
        assert!(all1.contains("CPU 73%") && age_ok && !all1.contains("now"), "stale host 1 readout:\n{all1}");

        // Hover 2 columns left on Host 1 (in Braille mode, 2 cells = 4 samples * 5s = 20s + staleness):
        let col1_back = card1.w - 3;
        s.clear();
        let t_before = sys::now();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(1), col: col1_back }), None);
        let t_after = sys::now();
        let all1_back = s.frame_text();
        let back_age_ok = (t_before..=t_after).any(|t| {
            let age_ms = ((t - host1_last_t).max(0) as u64).saturating_add(20).saturating_mul(1000);
            all1_back.contains(&format!("-{}", crate::tui::live_span_str(age_ms)))
        });
        assert!(back_age_ok, "5s interval offset on host 1 (expected +20s beyond staleness):\n{all1_back}");

        // 3. Hover Host 0's CPU and GPU meter-row sparklines and Host 1's CPU sparkline.
        for (kind, w, expect) in [
            (GraphKind::FleetCpuSpark(0), cpu_sp0.w, "CPU 41%"),
            (GraphKind::FleetGpuSpark(0, 0), gpu_sp0.w, "GPU 18%"),
            (GraphKind::FleetCpuSpark(1), cpu_sp1.w, "CPU 73%"),
        ] {
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind, col: w - 1 }), None);
            assert_eq!(s.clipped, 0);
            let txt = s.frame_text();
            assert!(txt.contains("┆ ") && txt.contains(expect), "sparkline {kind:?} expected {expect}:\n{txt}");
        }

        // 4. TTY mode uses ASCII `|` and `+` crosshair and `| ` prefix.
        let tty_o = crate::tui::btheme::Opts { graph_symbol: graph::Symbol::Tty, ..crate::tui::btheme::Opts::DEFAULT };
        let tty_cx = Ctx { o: &tty_o, ..Ctx::DEFAULT };
        s.clear();
        draw(&mut f, &tty_cx, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(0), col: col0 }), None);
        let tty_txt = s.frame_text();
        let has_plus = (card0.y..card0.y + card0.h).any(|y| s.back[y * s.w + cx_x].ch == '+');
        assert!(tty_txt.contains("| ") && has_plus, "expected ASCII TTY crosshair/readout:\n{tty_txt}");

        // 5. Narrow / mobile card viewports never clip on any registered graph zone.
        for (w, h) in [(24, 24), (36, 24), (44, 26), (60, 20)] {
            s.resize(w, h);
            let mut ngz = GraphZones::default();
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut ngz));
            assert_eq!(s.clipped, 0, "baseline {w}x{h}");
            assert!(!ngz.items.is_empty(), "expected fleet graph zones at {w}x{h}");
            for z in ngz.items {
                s.clear();
                s.clipped = 0;
                draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: z.kind, col: z.w / 2 }), None);
                assert_eq!(s.clipped, 0, "hover clipped on {z:?} at {w}x{h}");
            }
        }
    }

    #[test]
    fn fleet_collector_copy_and_table_hover_with_privacy() {
        let now = sys::now();
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1"), ("offline-nas", "127.0.0.1:2")]));
        seed_hover_host(&mut f, 0, b'g', 1, now, 52.0, 25.0);
        // Host 1 is down, showing a collector copy with 60s buckets ending 10 minutes ago.
        seed_hover_host(&mut f, 1, b'n', 1, 0, 64.0, 0.0);
        f.hosts[1].state = HostState::Down;
        let until = (now - 600) - (now - 600).rem_euclid(60);
        f.hosts[1].copy = Some(Box::new(CopyView::new(now - 300, until, 0)));

        // 1. Collector copy card graph hover uses 60s buckets anchored to `until`.
        let mut s = Screen::default();
        s.resize(160, 24);
        f.layout = table::Layout::Cards;
        let mut gz = GraphZones::default();
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut gz));
        let copy_z = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(1)).expect("collector copy graph zone");
        s.clear();
        s.clipped = 0;
        let t_before = sys::now();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(1), col: copy_z.w - 1 }), None);
        let t_after = sys::now();
        assert_eq!(s.clipped, 0);
        let copy_txt = s.frame_text();
        let copy_age_ok = (t_before..=t_after).any(|t| {
            let age_ms = ((t - until).max(0) as u64).saturating_mul(1000);
            copy_txt.contains(&format!("-{}", crate::tui::live_span_str(age_ms)))
        });
        assert!(copy_txt.contains("CPU 64%") && copy_age_ok && !copy_txt.contains("now"), "collector copy hover:\n{copy_txt}");

        // 1 column left in Braille mode = 2 * 60s = 120s older on collector copy.
        s.clear();
        let t_before = sys::now();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(1), col: copy_z.w - 2 }), None);
        let t_after = sys::now();
        let copy_back = s.frame_text();
        let copy_back_ok = (t_before..=t_after).any(|t| {
            let age_ms = ((t - until).max(0) as u64).saturating_add(120).saturating_mul(1000);
            copy_back.contains(&format!("-{}", crate::tui::live_span_str(age_ms)))
        });
        assert!(copy_back_ok, "collector copy 60s bucket spacing:\n{copy_back}");

        // 2. Fleet table view CPU history sparkline hover + privacy mode + click target preserved.
        f.layout = table::Layout::Table;
        s.resize(130, 12);
        let mut tgz = GraphZones::default();
        let mut hits = Hits::default();
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", Some(&mut hits), None, Some(&mut tgz));
        let tz0 = tgz.items.iter().copied().find(|z| z.kind == GraphKind::FleetTableCpu(0)).expect("table sparkline host 0");
        let tz1 = tgz.items.iter().copied().find(|z| z.kind == GraphKind::FleetTableCpu(1)).expect("table sparkline host 1");
        assert_eq!(hits.at(tz0.x, tz0.y), Some(Act::Host(0)), "clicking sparkline still opens host 0");
        assert_eq!(hits.at(tz1.x, tz1.y), Some(Act::Host(1)), "clicking sparkline still opens host 1");

        // Hover Host 0 sparkline at privacy 0 -> shows real host name + CPU 52% on row 0 header.
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetTableCpu(0), col: tz0.w - 1 }), None);
        assert_eq!(s.clipped, 0);
        let row0 = s.row_text(0);
        assert!(row0.contains("┆ ") && row0.contains("gpu-box") && row0.contains("CPU 52%"), "table header hover:\n{row0}");

        // Privacy mode 1 masks hostname to "host 1" and never leaks "gpu-box".
        let anon = crate::tui::anon::Anon::new();
        let priv_cx = Ctx { privacy: 1, anon: &anon, ..Ctx::DEFAULT };
        s.clear();
        draw(&mut f, &priv_cx, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetTableCpu(0), col: tz0.w - 1 }), None);
        let priv_row0 = s.row_text(0);
        assert!(priv_row0.contains("host 1") && !priv_row0.contains("gpu-box") && priv_row0.contains("CPU 52%"), "privacy table hover:\n{priv_row0}");
    }

    #[test]
    fn fleet_card_graph_timespan_tracks_width_symbols_intervals_and_resize() {
        let now = sys::now();
        let mut f = Fleet::new(&hosts(&[("linux-box", "127.0.0.1:1"), ("mac-box", "127.0.0.1:2")]));
        f.layout = table::Layout::Cards;
        seed_hover_host(&mut f, 0, b'g', 1, now, 35.0, 12.0);
        f.hosts[0].info.set(b"host=linux-box\ncpu=Ryzen 5 5600X\ngpu.g0=RTX 3090\ninterval=1\n");
        seed_hover_host(&mut f, 1, b'n', 1, now, 22.0, 0.0);
        f.hosts[1].info.set(b"host=mac-box\ncpu=Apple M1 Pro\ninterval=2\n");

        let mut s = Screen::default();
        // 160x30 -> 2 columns of 80w cards (in_w = 78):
        // 1s Linux Braille = 78 * 2 * 1s = 156s = 2m36s; 2s macOS Braille = 78 * 2 * 2s = 312s = 5m12s.
        s.resize(160, 30);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let row0 = s.row_text(0);
        assert!(row0.contains("┐live 2m36s┌"), "1s Linux card top border:\n{row0}");
        assert!(row0.contains("┐live 5m12s┌"), "2s macOS card top border:\n{row0}");

        // Switching to Block and TTY symbols halves plotted samples -> 1m18s and 2m36s.
        for sym in [graph::Symbol::Block, graph::Symbol::Tty] {
            let sym_o = crate::tui::btheme::Opts { graph_symbol: sym, ..crate::tui::btheme::Opts::DEFAULT };
            let sym_cx = Ctx { o: &sym_o, ..Ctx::DEFAULT };
            s.clear();
            draw(&mut f, &sym_cx, &mut s, "", None, None, None);
            let sym_row0 = s.row_text(0);
            assert!(sym_row0.contains("┐live 1m18s┌") && sym_row0.contains("┐live 2m36s┌"), "{sym:?}:\n{sym_row0}");
        }

        // The daemon's `interval` may hold a fraction: 1.5 s between samples.
        f.hosts[0].on_info(b"host=linux-box\ninterval=1.5\n", false);
        assert_eq!(f.hosts[0].live_interval_ms(), 1500);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        // 78 * 2 * 1500ms = 234_000ms = 3m54s
        assert!(s.row_text(0).contains("┐live 3m54s┌"), "interval=1.5:\n{}", s.row_text(0));

        // Long 64-char runner hostname on an 80-col card truncates cleanly without pushing out `live <span...>`.
        f.hosts[0].info.set(b"host=iad20-gt1025-9be11136-700f-4ccc-b026-b10ca59adf63-4AE6CBB3954D\ninterval=1\n");
        f.hosts[0].interval_s = 1;
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let long_row0 = s.row_text(0);
        assert!(long_row0.contains("┐live 2m36s┌") && long_row0.contains("iad20-gt1025-"), "long hostname:\n{long_row0}");

        // Resizing down to narrow mobile stacked cards (44x30 -> bw=44, in_w=42) updates span immediately.
        f.hosts[0].info.set(b"host=linux-box\ninterval=1\n");
        s.resize(44, 30);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let narrow_all = s.frame_text();
        assert!(narrow_all.contains("┐live 1m24s┌"), "44w 1s card (84s):\n{narrow_all}");
        assert!(narrow_all.contains("┐live 2m48s┌"), "44w 2s card (168s):\n{narrow_all}");

        // Resizing back to 160x30 restores wide spans immediately.
        s.resize(160, 30);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(s.row_text(0).contains("┐live 2m36s┌"));

        // Single short card (CARD_MIN = 5, 80x5, in_w=78, in_h=3): no main graph, CPU sparkline has width 21 -> 42s.
        let mut f1 = Fleet::new(&hosts(&[("linux-box", "127.0.0.1:1")]));
        f1.layout = table::Layout::Cards;
        seed_hover_host(&mut f1, 0, b'g', 1, now, 35.0, 12.0);
        f1.hosts[0].info.set(b"host=linux-box\ninterval=1\n");
        s.resize(80, 5);
        s.clear();
        s.clipped = 0;
        let mut gz = GraphZones::default();
        draw(&mut f1, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut gz));
        assert_eq!(s.clipped, 0);
        let sp = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCpuSpark(0)).expect("short card sparkline");
        let want = format!("┐live {}┌", crate::tui::live_span_str((sp.w * 2) as u64 * 1000));
        assert!(s.row_text(0).contains(&want), "short card expected {want}:\n{}", s.row_text(0));

        // Short AND narrow card (30x5, in_w=28, in_h=3): no graph or sparkline -> plain "live" status, no bogus span.
        s.resize(30, 5);
        s.clear();
        let mut gz2 = GraphZones::default();
        draw(&mut f1, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut gz2));
        assert!(gz2.items.is_empty());
        assert!(s.row_text(0).contains("┐live┌"), "{}", s.row_text(0));
    }

    #[test]
    fn fleet_card_narrow_degradation_and_hover_coexistence() {
        let now = sys::now();
        let mut f = Fleet::new(&hosts(&[("gpu-box", "127.0.0.1:1")]));
        f.layout = table::Layout::Cards;
        seed_hover_host(&mut f, 0, b'g', 1, now, 41.0, 18.0);
        f.hosts[0].dir.set("p.pkg", 1, 57);
        f.hosts[0].dir.set("g0.pw", 1, 73);
        f.hosts[0].info.set(b"host=gpu-box\ncpu=Ryzen 5 5600X\ngpu.g0=RTX 3090\ninterval=2\n");
        f.hosts[0].interval_s = 2;

        let mut s = Screen::default();
        // 1. Live card hover coexistence: bottom border shows hover readout while top border keeps `live <span...>`.
        s.resize(100, 20);
        let mut gz = GraphZones::default();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut gz));
        let card0 = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(0)).expect("card 0 graph");
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(0), col: card0.w - 1 }), None);
        assert_eq!(s.clipped, 0);
        let top = s.row_text(0);
        let bot = s.row_text(s.h - 2); // row s.h-1 is footer
        assert!(top.contains("┐live 6m32s┌"), "live span preserved during hover:\n{top}");
        assert!(bot.contains("┆ ") && bot.contains("CPU 41%") && bot.contains("GPU 18%"), "hover readout:\n{bot}");

        // 2. Narrow degradation: `live {span}` -> `{span}` -> omitted at ultra-tiny widths, never colliding with name/power.
        // At w=34 (in_w=32 -> 64 * 2s = 2m8s), `live 2m8s` fits beside `¹gpu-box` and `↯130W`.
        s.resize(34, 12);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let top34 = s.row_text(0);
        assert!(top34.contains("┐¹gpu-box┌") && top34.contains("┐live 2m8s┌") && top34.contains("┐↯130W┌"), "34w full:\n{top34}");

        // At w=28 (in_w=26 -> 52 * 2s = 1m44s): `live 1m44s` won't fit alongside `¹gpu-box` + `↯130W`, degrades to `1m44s`.
        s.resize(28, 12);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let top28 = s.row_text(0);
        assert!(top28.contains("┐¹gpu-box┌") && top28.contains("┐1m44s┌") && !top28.contains("live "), "28w degraded:\n{top28}");

        // Ultra-tiny w=20: omits span cleanly rather than colliding with `¹gpu-box` or power.
        s.resize(20, 12);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let top20 = s.row_text(0);
        assert!(top20.contains("┐¹gpu-box┌") && !top20.contains("live") && !top20.contains("1m"), "20w omitted:\n{top20}");

        // 3. Paused / stale card places span on bottom-right beside models_label, and hover cleanly replaces bottom border.
        f.hosts[0].state = HostState::Idle;
        s.resize(80, 16);
        s.clear();
        s.clipped = 0;
        let mut pgz = GraphZones::default();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut pgz));
        assert_eq!(s.clipped, 0);
        let p_top = s.row_text(0);
        let p_bot = s.row_text(s.h - 2);
        assert!(p_top.contains("┐paused┌"), "paused status on top:\n{p_top}");
        assert!(p_bot.contains("┘Ryzen 5 5600X · RTX 3090└") && p_bot.contains("┘5m12s└"), "paused bottom border:\n{p_bot}");

        let pcard = pgz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(0)).expect("paused card graph");
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(0), col: pcard.w - 1 }), None);
        assert_eq!(s.clipped, 0);
        let p_bot_hover = s.row_text(s.h - 2);
        assert!(p_bot_hover.contains("┆ ") && p_bot_hover.contains("CPU 41%") && !p_bot_hover.contains("5m12s"), "hover replaces bottom span:\n{p_bot_hover}");
    }

    #[test]
    fn fleet_collector_copy_card_shows_exact_span_and_hover_coexists() {
        let now = sys::now();
        let mut f = Fleet::new(&hosts(&[("offline-nas", "127.0.0.1:1")]));
        f.layout = table::Layout::Cards;
        seed_hover_host(&mut f, 0, b'n', 1, 0, 64.0, 0.0);
        f.hosts[0].info.set(b"host=offline-nas\ncpu=Ryzen 3 PRO 5350GE\n");
        f.hosts[0].state = HostState::Down;
        let until = (now - 600) - (now - 600).rem_euclid(60);
        f.hosts[0].copy = Some(Box::new(CopyView::new(now - 300, until, 0)));

        // 1. Full 300-bucket collector copy at 80w (in_w = 78): Braille 156 * 60s = 2h36m; Block 78 * 60s = 1h18m.
        let mut s = Screen::default();
        s.resize(80, 16);
        let mut gz = GraphZones::default();
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, Some(&mut gz));
        assert_eq!(s.clipped, 0);
        let bot = s.row_text(s.h - 2);
        assert!(bot.contains("┘Ryzen 3 PRO 5350GE└") && bot.contains("┘2h36m└"), "copy braille bottom:\n{bot}");
        assert!(!s.row_text(0).contains("live"), "offline card must not say live");

        let blk_o = crate::tui::btheme::Opts { graph_symbol: graph::Symbol::Block, ..crate::tui::btheme::Opts::DEFAULT };
        let blk_cx = Ctx { o: &blk_o, ..Ctx::DEFAULT };
        s.clear();
        draw(&mut f, &blk_cx, &mut s, "", None, None, None);
        let bot_blk = s.row_text(s.h - 2);
        assert!(bot_blk.contains("┘1h18m└"), "copy block bottom:\n{bot_blk}");

        // 2. Partial collector copy with fewer buckets (80 buckets < 156 plotted slots -> 1h20m; 120 buckets -> 2h).
        f.hosts[0].h_cpu.clear();
        for i in 0..80 {
            f.hosts[0].h_cpu.push(Some(20.0 + (i % 50) as f64));
        }
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(s.row_text(s.h - 2).contains("┘1h20m└"), "80 buckets -> 1h20m:\n{}", s.row_text(s.h - 2));

        // Mobile narrow width (44x18): models_label and bottom-right span coexist without collision.
        s.resize(44, 18);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let mob_bot = s.row_text(s.h - 2);
        assert!(mob_bot.contains("┘1h20m└") && mob_bot.contains("Ryzen"), "mobile copy bottom:\n{mob_bot}");

        // 120 buckets at 80w -> 2h.
        f.hosts[0].h_cpu.clear();
        for i in 0..120 {
            f.hosts[0].h_cpu.push(Some(if i == 119 { 64.0 } else { 25.0 }));
        }
        s.resize(80, 16);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(s.row_text(s.h - 2).contains("┘2h└"), "120 buckets -> 2h:\n{}", s.row_text(s.h - 2));

        // 3. Hovering collector-copy card replaces bottom-right span cleanly without border corruption, and unhovering restores it.
        let copy_z = gz.items.iter().copied().find(|z| z.kind == GraphKind::FleetCard(0)).expect("copy graph");
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, Some(GraphHover { kind: GraphKind::FleetCard(0), col: copy_z.w - 1 }), None);
        assert_eq!(s.clipped, 0);
        let hover_bot = s.row_text(s.h - 2);
        assert!(hover_bot.contains("┆ ") && hover_bot.contains("CPU 64%") && !hover_bot.contains("2h"), "hover replaces copy span:\n{hover_bot}");

        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(s.row_text(s.h - 2).contains("┘2h└"), "unhover restores copy span");
    }

    #[test]
    fn fleet_health_alerts_surface_on_cards_table_and_state_sort() {
        let mut f = Fleet::new(&hosts(&[("healthy", "127.0.0.1:1"), ("nas-zfs", "127.0.0.1:2"), ("pi-uv", "127.0.0.1:3"), ("disk-bad", "127.0.0.1:4")]));
        for i in 0..4 {
            seed_hover_host(&mut f, i, b'n', 1, 0, 20.0, 0.0);
        }
        f.hosts[0].info.set(b"host=healthy\nzfs.pool=ONLINE\nsmart.nvme0=ok\n");
        f.hosts[1].info.set(b"host=nas-zfs\nzfs.tank=DEGRADED\n");
        f.hosts[2].info.set(b"host=pi-uv\n");
        f.hosts[2].dir.set("pi.uv", 1, 1);
        f.hosts[3].info.set(b"host=disk-bad\nsmart.nvme0=warn(0x04)\n");

        assert_eq!(health_alert(&f.hosts[0]), None);
        assert_eq!(health_alert(&f.hosts[1]), Some(("!ZFS", "!ZFS")));
        assert_eq!(health_alert(&f.hosts[2]), Some(("!UV", "!UV")));
        assert_eq!(health_alert(&f.hosts[3]), Some(("!SMART", "!SMRT")));

        // Cards render the badge in the top border
        f.layout = table::Layout::Cards;
        let mut s = Screen::default();
        s.resize(120, 24);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let all = s.frame_text();
        assert!(all.contains("┐!ZFS┌") && all.contains("┐!UV┌") && all.contains("┐!SMART┌"), "missing card badges:\n{all}");

        // Table renders short alert tags in STATE and state sort bubbles alerting hosts ahead of healthy
        f.layout = table::Layout::Table;
        f.sort = Some(table::Col::State);
        f.sort_rev = false;
        s.resize(100, 12);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let tbl = s.frame_text();
        assert!(tbl.contains("!ZFS") && tbl.contains("!UV") && tbl.contains("!SMRT"), "missing table badges:\n{tbl}");
        let healthy_pos = tbl.find("healthy").unwrap();
        let zfs_pos = tbl.find("nas-zfs").unwrap();
        assert!(zfs_pos < healthy_pos, "alerting host should sort ahead of healthy under state sort:\n{tbl}");
    }

    #[test]
    fn fleet_offline_backoff_dual_boot_siblings_strip_and_disconnect() {
        // Backoff escalates quietly up to 5 minutes (300 s)
        let mut w = 0;
        let mut seq = Vec::new();
        for _ in 0..10 {
            w = fleet_lost_wait_ms(w);
            seq.push(w);
        }
        assert_eq!(seq[0], 2_000);
        assert_eq!(*seq.last().unwrap(), 300_000);

        let hs = vec![
            CfgHost { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() },
            CfgHost { name: "minipc".into(), addr: "127.0.0.1:1".into(), machine: "gpu-box".into(), ..Default::default() },
            CfgHost { name: "lin-big".into(), addr: "127.0.0.1:2".into(), machine: "gpu-box".into(), ..Default::default() },
            CfgHost { name: "spare".into(), addr: "127.0.0.1:3".into(), disconnected: true, ..Default::default() },
            CfgHost { name: "dead".into(), addr: "127.0.0.1:4".into(), ..Default::default() },
        ];
        let mut f = Fleet::new(&hs);
        assert_eq!(f.hosts[3].state, HostState::Disconnected);
        fake_host(&mut f, 0, b'n');
        f.hosts[0].info.set(b"host=local\n");
        fake_host(&mut f, 1, b'g');
        f.hosts[1].info.set(b"host=minipc\n");
        // lin-big is paused in standby while its multi-boot sibling minipc is live
        f.hosts[2].state = HostState::Down;
        f.hosts[2].reconnect_at_ns = 0;
        // dead has escalated past FLEET_OFFLINE_FOLD_MS
        f.hosts[4].state = HostState::Down;
        f.hosts[4].backoff_ms = 64_000;
        f.hosts[4].reconnect_at_ns = sys::mono_ns() + 180_000_000_000;

        assert_eq!(f.sibling_online(2), Some(1));
        assert_eq!(f.folded_hosts(), vec![2, 3, 4]);
        assert_eq!(table::order(&f, 0), vec![0, 1]);

        // Automatic background retry (`Connecting` with escalated backoff) stays folded
        f.hosts[4].state = HostState::Connecting;
        assert_eq!(f.folded_hosts(), vec![2, 3, 4]);
        f.hosts[4].state = HostState::Down;

        // Cards draw compact offline strip with multi-boot & disconnected notes, zero clipping
        let mut s = Screen::default();
        for (w, h) in [(120, 30), (80, 24), (40, 12)] {
            s.resize(w, h);
            s.clear();
            s.clipped = 0;
            draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
            assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
        }
        s.resize(120, 30);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let strip = s.row_text(s.h - 2);
        assert!(strip.contains("offline (3):") && strip.contains("lin-big (minipc on)") && strip.contains("spare (disconnected)"), "{strip}");

        // `o` expands offline/disconnected/standby hosts inline; `o` again folds them back
        assert!(f.on_key(b'o'));
        assert!(f.show_offline);
        assert_eq!(table::order(&f, 0), vec![0, 1, 2, 3, 4]);
        assert!(f.on_key(b'o'));
        assert!(!f.show_offline);
        assert_eq!(table::order(&f, 0), vec![0, 1]);

        // Filter still finds folded hosts
        f.filter = "lin-big".into();
        assert_eq!(table::order(&f, 0), vec![2]);
        f.filter.clear();

        // open() and retry_now() never connect disconnected hosts or paused standby siblings
        f.open = true;
        f.hosts[3].opener = Opener::default();
        let retried = f.retry_now();
        assert_eq!(retried, 1, "only dead retried; lin-big stays paused in standby and spare stays disconnected");
        assert_eq!(f.hosts[2].state, HostState::Down);
        assert!(!f.hosts[2].opener.busy());
        assert_eq!(f.hosts[3].state, HostState::Disconnected);
        assert!(!f.hosts[3].opener.busy());

        // Manual reconnect transitions spare out of Disconnected and starts connecting
        f.set_disconnected(3, false);
        assert!(!f.hosts[3].disconnected);
        assert_eq!(f.hosts[3].state, HostState::Connecting);
        // Manual disconnect stops it cleanly and tick() drains late stopped connections
        let (a, mut b) = LocalStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        f.hosts[3].opener = Opener::fake(rx);
        f.set_disconnected(3, true);
        assert_eq!(f.hosts[3].state, HostState::Disconnected);
        assert_eq!(f.hosts[3].reconnect_at_ns, 0);
        tx.send(Ok(Conn::new(proto::Stream::Local(a)))).unwrap();
        f.tick();
        assert!(f.hosts[3].conn.is_none());
        assert_eq!(f.hosts[3].state, HostState::Disconnected);
        assert_eq!(std::io::Read::read(&mut b, &mut [0u8; 8]).unwrap(), 0, "late connection closed on tick");
    }

    #[test]
    fn multiboot_paused_standby_zero_dials_and_immediate_3boot_failover() {
        // 4-entry group for "ws": 1 live (ubu), 2 standby (arch, fed), 1 disconnected (win).
        let hs = vec![
            CfgHost { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() },
            CfgHost { name: "arch".into(), addr: "127.0.0.1:1".into(), machine: "ws".into(), ..Default::default() },
            CfgHost { name: "win".into(), addr: "127.0.0.1:2".into(), machine: "ws".into(), disconnected: true, ..Default::default() },
            CfgHost { name: "ubu".into(), addr: "127.0.0.1:3".into(), machine: "ws".into(), ..Default::default() },
            CfgHost { name: "fed".into(), addr: "127.0.0.1:4".into(), machine: "ws".into(), ..Default::default() },
        ];
        let mut f = Fleet::new(&hs);
        f.open = true;
        fake_host(&mut f, 0, b'n');
        f.hosts[0].info.set(b"host=local\n");

        // ubu is live over a local pair so we can trigger a real EOF drop.
        let (a, peer) = LocalStream::pair().unwrap();
        fake_host(&mut f, 3, b'g');
        f.hosts[3].info.set(b"host=ws\ninterval=1\n"); // same OS hostname as machine!
        f.hosts[3].conn = Some(Conn::new(proto::Stream::Local(a)));
        f.hosts[3].last_frame_ns = sys::mono_ns();

        // Profile name wins over ambiguous OS hostname matching `machine`!
        assert_eq!(&*f.hosts[3].label(0), "ubu");
        assert_eq!(f.host_status_summary(1, 0), ("standby (ubu)".into(), false, false));
        assert_eq!(f.host_status_summary(1, 1), ("standby (host 4)".into(), false, false));

        // 1. Failing an initial connect on arch while ubu is live settles into paused standby (0 timer).
        let (tx, rx) = std::sync::mpsc::channel();
        f.hosts[1].opener = Opener::fake(rx);
        f.hosts[1].state = HostState::Connecting;
        tx.send(Err(ConnError::Closed)).unwrap();
        assert!(f.tick());
        assert_eq!(f.hosts[1].state, HostState::Down);
        assert_eq!(f.hosts[1].reconnect_at_ns, 0, "standby must schedule 0 background timers");
        assert!(!f.hosts[1].opener.busy());

        // 2. A previously expired retry timer on fed is cancelled instead of firing a dial once ubu is live.
        f.hosts[4].state = HostState::Down;
        f.hosts[4].reconnect_at_ns = 1; // already expired!
        f.hosts[4].backoff_ms = 4_000;
        f.tick();
        assert_eq!(f.hosts[4].state, HostState::Down);
        assert_eq!(f.hosts[4].reconnect_at_ns, 0, "expired timer cleared while sibling is live");
        assert!(!f.hosts[4].opener.busy(), "zero dials fired while sibling is live");
        // Another tick still fires zero dials.
        f.tick();
        assert!(!f.hosts[1].opener.busy() && !f.hosts[4].opener.busy());

        // 3. Offline strip groups both standby siblings cleanly: "arch, fed (ubu on) · win (disconnected)"
        assert_eq!(f.folded_hosts(), vec![1, 2, 4]);
        let mut s = Screen::default();
        s.resize(120, 24);
        s.clear();
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        let strip = s.row_text(s.h - 2);
        assert!(strip.contains("offline (3):") && strip.contains("arch, fed (ubu on)") && strip.contains("win (disconnected)"), "3-boot strip:\n{strip}");
        // Live card shows multi-boot badge "ws · 4 OS" while siblings are folded.
        let cards_off = s.frame_text();
        assert!(cards_off.contains("ubu") && cards_off.contains("ws · 4 OS"), "folded card badge:\n{cards_off}");

        // With `o` ON, all 4 siblings are adjacent with `ws 1/4`..`ws 4/4` badges, and privacy masks raw machine name.
        f.show_offline = true;
        f.layout = table::Layout::Cards;
        s.resize(160, 40);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let cards_on = s.frame_text();
        assert!(cards_on.contains("ws 1/4") && cards_on.contains("ws 2/4") && cards_on.contains("ws 3/4") && cards_on.contains("ws 4/4"), "{cards_on}");

        s.clear();
        draw(&mut f, &Ctx { privacy: 1, ..Ctx::DEFAULT }, &mut s, "", None, None, None);
        let cards_priv = s.frame_text();
        assert!(!cards_priv.contains("ws ") && !cards_priv.contains("ubu") && cards_priv.contains("multi-boot 1/4"), "{cards_priv}");

        let woke = |h: &FHost| h.state == HostState::Connecting || (h.state == HostState::Down && h.reconnect_at_ns != 0);

        // 4. Active sibling (ubu) drops via EOF -> arch & fed wake immediately, win stays Disconnected!
        //    Also verify a timed-out opener with a still-running lookup thread on arch is reused
        //    rather than replaced (NET-11: no duplicate lookup threads across failovers).
        let (hang_tx, hang_rx) = std::sync::mpsc::channel();
        f.hosts[1].opener = Opener::fake(hang_rx);
        f.hosts[1].opener.expire();
        assert!(f.hosts[1].finish_connect(true));
        assert_eq!(f.hosts[1].state, HostState::Down);
        assert!(!f.hosts[1].opener.busy());

        drop(peer);
        assert!(f.read_host(3, 100));
        assert_eq!(f.hosts[3].state, HostState::Down);
        assert_eq!(f.hosts[1].state, HostState::Connecting, "arch woke immediately on failover");
        assert!(woke(&f.hosts[4]), "fed woke immediately on failover (state={:?}, retry={})", f.hosts[4].state, f.hosts[4].reconnect_at_ns);
        assert_eq!(f.hosts[2].state, HostState::Disconnected, "disconnected win stayed untouched");
        assert!(!f.hosts[2].opener.busy());
        // Original hung opener channel on arch is still attached and receives the connection.
        let (arch_a, _arch_peer) = LocalStream::pair().unwrap();
        hang_tx.send(Ok(Conn::new(proto::Stream::Local(arch_a)))).expect("existing opener channel reused");
        assert!(f.tick());
        assert_eq!(f.hosts[1].state, HostState::Live);
        f.hosts[1].conn = None;

        // 5. Quiet timeout failover path works identically (deterministic even if localhost refuses immediately).
        f.hosts[1].opener.stop();
        f.hosts[1].state = HostState::Down;
        f.hosts[1].reconnect_at_ns = 0;
        f.hosts[4].opener.stop();
        f.hosts[4].state = HostState::Down;
        f.hosts[4].reconnect_at_ns = 0;
        let (_qt_tx1, qt_rx1) = std::sync::mpsc::channel();
        f.hosts[1].opener = Opener::fake(qt_rx1);
        f.hosts[1].opener.expire();
        assert!(f.hosts[1].finish_connect(true));
        let (_qt_tx4, qt_rx4) = std::sync::mpsc::channel();
        f.hosts[4].opener = Opener::fake(qt_rx4);
        f.hosts[4].opener.expire();
        assert!(f.hosts[4].finish_connect(true));
        let (a2, _peer2) = LocalStream::pair().unwrap();
        f.hosts[3].conn = Some(Conn::new(proto::Stream::Local(a2)));
        f.hosts[3].state = HostState::Live;
        f.hosts[3].have = true;
        f.hosts[3].live_seen = true;
        f.hosts[3].last_frame_ns = 1; // way past quiet timeout
        assert!(f.tick());
        assert_eq!(f.hosts[3].state, HostState::Down);
        assert!(woke(&f.hosts[1]), "arch woke on quiet timeout failover");
        assert!(woke(&f.hosts[4]), "fed woke on quiet timeout failover");
        assert_eq!(f.hosts[2].state, HostState::Disconnected, "disconnected win stayed untouched");
    }

    #[test]
    fn fleet_set_machine_pauses_and_wakes_standby_siblings_dynamically() {
        let hs = vec![
            CfgHost { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() },
            CfgHost { name: "win-box".into(), addr: "127.0.0.1:1".into(), ..Default::default() },
            CfgHost { name: "lin-box".into(), addr: "127.0.0.1:2".into(), ..Default::default() },
            CfgHost { name: "disc-box".into(), addr: "127.0.0.1:3".into(), disconnected: true, ..Default::default() },
        ];
        let mut f = Fleet::new(&hs);
        f.open = true;
        fake_host(&mut f, 0, b'n');
        fake_host(&mut f, 1, b'g');
        // lin-box is currently offline with an active retry timer.
        f.hosts[2].state = HostState::Down;
        f.hosts[2].backoff_ms = 8_000;
        f.hosts[2].reconnect_at_ns = sys::mono_ns() + 8_000_000_000;

        // 1. Group lin-box and win-box under "box": win-box is live -> lin-box pauses immediately (0 timer).
        f.set_machine(1, "box");
        f.set_machine(2, "box");
        assert_eq!(f.hosts[2].state, HostState::Down);
        assert_eq!(f.hosts[2].reconnect_at_ns, 0, "offline host joining live group pauses immediately");
        assert_eq!(f.hosts[2].backoff_ms, 0);
        assert_eq!(f.sibling_online(2), Some(1));

        // 2. Adding a disconnected host to the same group keeps it Disconnected.
        f.set_machine(3, "box");
        assert_eq!(f.hosts[3].state, HostState::Disconnected);
        assert!(!f.hosts[3].opener.busy());

        // 3. Ungrouping lin-box from "box" wakes it immediately (no live sibling anymore).
        let (_tx, rx) = std::sync::mpsc::channel();
        f.hosts[2].opener = Opener::fake(rx);
        f.hosts[2].opener.expire();
        assert!(f.hosts[2].finish_connect(true));
        assert_eq!(f.hosts[2].reconnect_at_ns, 0);
        f.set_machine(2, "");
        assert_eq!(f.hosts[2].state, HostState::Connecting, "ungrouped standby host wakes immediately");

        // 4. Re-grouping lin-box into "box" while live win-box leaves "box" wakes lin-box too!
        f.hosts[2].opener.stop();
        f.hosts[2].state = HostState::Down;
        f.hosts[2].reconnect_at_ns = 0;
        f.set_machine(2, "box");
        let (_tx2, rx2) = std::sync::mpsc::channel();
        f.hosts[2].opener = Opener::fake(rx2);
        f.hosts[2].opener.expire();
        assert!(f.hosts[2].finish_connect(true));
        f.set_machine(1, "");
        assert_eq!(f.hosts[2].state, HostState::Connecting, "live sibling leaving group wakes standby");
        assert_eq!(f.hosts[3].state, HostState::Disconnected, "disconnected sibling stays off");
    }

    #[test]
    fn fleet_health_alerts_cover_smart_fail_thermal_helpers_narrow_widths_and_privacy() {
        // 1. Healthy hosts (including informational/non-helper notes) produce NO alert.
        let mut healthy_info = Info::default();
        healthy_info.set(
            b"host=clean\nzfs.tank=ONLINE\nsmart.nvme0=ok\nsmart.sda=OK\n\
              note.cgroup=cgroup v1: limits not read\n\
              note.rapl=no RAPL powercap zone\n\
              note.power=IOReport unavailable\n",
        );
        let mut dir = Dir::default();
        dir.set_all([("cpu", 1), ("thermal", 1)].into_iter());
        dir.vals = vec![20, 1]; // thermal=1 (fair) is not serious/critical throttling
        assert!(!helper_degraded(&healthy_info));
        assert_eq!(health_alert_of(&healthy_info, &dir), None);

        // 2. Thermal >= 2 triggers !THRM.
        dir.vals[1] = 2;
        assert_eq!(health_alert_of(&healthy_info, &dir), Some(("!THRM", "!THRM")));
        dir.vals[1] = 3;
        assert_eq!(health_alert_of(&healthy_info, &dir), Some(("!THRM", "!THRM")));
        dir.vals[1] = 0;

        // 3. SMART non-ok values (warn, fail, degraded) trigger !SMART / !SMRT.
        for val in ["warn(0x04)", "fail", "FAILED", "degraded"] {
            let mut info = Info::default();
            info.set(format!("host=x\nsmart.sda={val}\n").as_bytes());
            assert_eq!(health_alert_of(&info, &dir), Some(("!SMART", "!SMRT")), "smart={val}");
        }

        // 4. Helper degradation across macOS / Linux / Windows triggers !HELPER / !HLPR.
        for note in [
            "note.helper=stale (update /Library/PrivilegedHelperTools/bedside)",
            "note.rapl=RAPL is root-only; install bedside-read with cap_dac_read_search (see INSTALL.md)",
            "note.rapl=bedside-read helper stopped answering",
            "note.vcio=vcio restricted; add user to video group or install bedside-vcio",
            "note.qcom=Qualcomm debugfs is root-only; install bedside-read",
            "note.smart=SMART is root-only; install bedside-smart",
            "note.power=PerfLib V2 denied; install helper ('bedside service enable --helper' as Administrator)",
        ] {
            let mut info = Info::default();
            info.set(format!("host=x\n{note}\n").as_bytes());
            assert!(helper_degraded(&info), "{note}");
            assert_eq!(health_alert_of(&info, &dir), Some(("!HELPER", "!HLPR")), "{note}");
        }

        // 5. Cards, narrow widths, table, H Hosts summary, and privacy:
        //    power is never crowded out at narrow widths, healthy stays clutter-free, privacy keeps badges without leaking names.
        let mut f = Fleet::new(&hosts(&[("clean-box", "127.0.0.1:1"), ("stale-mac", "127.0.0.1:2"), ("hot-box", "127.0.0.1:3")]));
        for i in 0..3 {
            seed_hover_host(&mut f, i, b'g', 1, sys::now(), 30.0, 10.0);
            f.hosts[i].dir.set("p.pkg", 1, 57);
        }
        f.hosts[0].info.set(b"host=clean-box\nsmart.nvme0=ok\ninterval=1\n");
        f.hosts[1].info.set(b"host=stale-mac\nnote.helper=stale (update /Library/PrivilegedHelperTools/bedside)\ninterval=2\n");
        f.hosts[2].info.set(b"host=hot-box\ninterval=1\n");
        f.hosts[2].dir.set("thermal", 1, 2);

        assert_eq!(f.host_status_summary(0, 0), ("live".into(), true, false));
        assert_eq!(f.host_status_summary(1, 0), ("live (!HELPER)".into(), true, true));
        assert_eq!(f.host_status_summary(2, 0), ("live (!THRM)".into(), true, true));

        // Wide cards show !HELPER and !THRM alongside power, while clean-box has zero alert tags.
        f.layout = table::Layout::Cards;
        let mut s = Screen::default();
        s.resize(120, 28);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let wide = s.frame_text();
        assert!(wide.contains("┐!HELPER┌") && wide.contains("┐!THRM┌") && wide.contains("┐↯57W┌"), "{wide}");
        assert!(!wide.lines().next().unwrap().contains('!'), "healthy top row stays clutter-free:\n{wide}");

        // Narrow card (w=24): power survives, health badge drops cleanly rather than crowding out power or clipping!
        let mut f1 = Fleet::new(&hosts(&[("stale-mac", "127.0.0.1:2")]));
        seed_hover_host(&mut f1, 0, b'g', 1, sys::now(), 30.0, 10.0);
        f1.hosts[0].dir.set("p.pkg", 1, 57);
        f1.hosts[0].info.set(b"host=stale-mac\nnote.helper=stale\ninterval=1\n");
        f1.layout = table::Layout::Cards;
        s.resize(24, 12);
        s.clear();
        s.clipped = 0;
        draw(&mut f1, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let top24 = s.row_text(0);
        assert!(top24.contains("↯57W"), "power must survive on narrow card:\n{top24}");

        // Table + privacy 1: shows !HLPR and !THRM without leaking hostnames.
        f.layout = table::Layout::Table;
        s.resize(100, 12);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx { privacy: 1, ..Ctx::DEFAULT }, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let tbl = s.frame_text();
        assert!(tbl.contains("!HLPR") && tbl.contains("!THRM") && !tbl.contains("stale-mac") && !tbl.contains("hot-box"), "{tbl}");
    }

    /// Build a 3-host fleet with healthy (94% fs), full (96% fs), and I/O-busy (88% fs, 96% disk) hosts.
    fn high_disk_fleet() -> Fleet {
        let mut f = Fleet::new(&hosts(&[("healthy-nas", "127.0.0.1:1"), ("full-nas", "127.0.0.1:2"), ("busy-nas", "127.0.0.1:3")]));
        for i in 0..3 {
            seed_hover_host(&mut f, i, b'g', 1, sys::now(), 25.0, 5.0);
            f.hosts[i].dir.set("p.pkg", 1, 57);
        }
        f.hosts[0].info.set(b"host=healthy-nas\nif.eno1=ether\ninterval=1\n");
        f.hosts[0].dir.set("fs.root.size", 1, 1000);
        f.hosts[0].dir.set("fs.root.used", 1, 940);
        f.hosts[0].dir.set("d.nvme0n1.u", 1, 12);

        f.hosts[1].info.set(b"host=full-nas\nif.eno1=ether\ninterval=1\n");
        f.hosts[1].dir.set("fs.root.size", 1, 1000);
        f.hosts[1].dir.set("fs.root.used", 1, 960);
        f.hosts[1].dir.set("d.nvme0n1.u", 1, 5);

        f.hosts[2].info.set(b"host=busy-nas\nif.eno1=ether\ninterval=1\n");
        f.hosts[2].dir.set("fs.root.size", 1, 1000);
        f.hosts[2].dir.set("fs.root.used", 1, 880);
        f.hosts[2].dir.set("d.nvme0n1.u", 1, 96);
        f
    }

    #[test]
    fn fleet_high_disk_warning_threshold_and_priority_rules() {
        let make_dir = |fs: &[(&str, i64, i64)], thermal: i64, disk_busy: i64| {
            let mut d = Dir::default();
            d.set("cpu", 1, 20);
            d.set("thermal", 1, thermal);
            d.set("d.nvme0n1.u", 1, disk_busy);
            for &(lbl, used, size) in fs {
                d.set(&format!("fs.{lbl}.size"), 1, size);
                d.set(&format!("fs.{lbl}.used"), 1, used);
            }
            d
        };

        let mut clean_info = Info::default();
        clean_info.set(b"host=nas\nsmart.nvme0=ok\nzfs.tank=ONLINE\n");

        // Threshold boundary: < 95% (94%, 94.9%) stays quiet even if disk I/O busy is 96%;
        // >= 95% (95%, 96%, 100%) triggers ("!DISK", "!DSK"); malformed/zero-size ignored.
        let d94 = make_dir(&[("root", 940, 1000)], 0, 96);
        assert_eq!(max_fs_usage_pct(&d94), Some(94.0));
        assert_eq!(health_alert_of(&clean_info, &d94), None);

        let d949 = make_dir(&[("root", 949, 1000)], 0, 0);
        assert_eq!(health_alert_of(&clean_info, &d949), None);

        for (used, size, want) in [(950, 1000, 95.0), (960, 1000, 96.0), (1000, 1000, 100.0)] {
            let d = make_dir(&[("root", 400, 1000), ("data", used, size)], 0, 0);
            assert_eq!(max_fs_usage_pct(&d), Some(want));
            assert_eq!(health_alert_of(&clean_info, &d), Some(("!DISK", "!DSK")), "used={used}/{size}");
        }

        // Zero-size and empty-label entries never panic or produce false positives.
        let d_bad = make_dir(&[("", 999, 1000), ("zero", 100, 0)], 0, 0);
        assert_eq!(max_fs_usage_pct(&d_bad), None);
        assert_eq!(health_alert_of(&clean_info, &d_bad), None);

        // Priority ordering: !SMART > !THRM > !DISK > !HELPER.
        let d96 = make_dir(&[("root", 960, 1000)], 0, 10);
        let mut helper_info = Info::default();
        helper_info.set(b"host=nas\nnote.helper=stale\n");
        assert_eq!(health_alert_of(&helper_info, &d96), Some(("!DISK", "!DSK")), "!DISK beats !HELPER");

        let d96_thrm = make_dir(&[("root", 960, 1000)], 2, 10);
        assert_eq!(health_alert_of(&helper_info, &d96_thrm), Some(("!THRM", "!THRM")), "!THRM beats !DISK");

        let mut smart_info = Info::default();
        smart_info.set(b"host=nas\nsmart.nvme0=warn(0x04)\nnote.helper=stale\n");
        assert_eq!(health_alert_of(&smart_info, &d96_thrm), Some(("!SMART", "!SMRT")), "!SMART beats !THRM and !DISK");
    }

    #[test]
    fn fleet_high_disk_warning_cards_narrow_degradation_and_offline_hiding() {
        let mut f = high_disk_fleet();

        // Wide cards: full-nas shows ┐!DISK┌ + highlighted `fs 96%`; busy-nas highlights `disk 96%` without !DISK;
        // healthy-nas stays 100% clutter-free (no `!DISK`, no `fs 94%`).
        f.layout = table::Layout::Cards;
        let cx = Ctx::DEFAULT;
        let mut s = Screen::default();
        s.resize(180, 14);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &cx, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let wide = s.frame_text();
        assert!(wide.contains("┐!DISK┌"), "missing !DISK card badge:\n{wide}");
        assert!(wide.contains("fs 96%"), "missing high fs% footer highlight:\n{wide}");
        assert!(!wide.contains("fs 94%") && !wide.contains("fs 88%"), "healthy fs% must not clutter footer:\n{wide}");

        // Verify `fs 96%` and `disk 96%` cells are painted with pct_style (not PLAIN).
        let find_style = |needle: &str| -> Option<Style> {
            let nchars: Vec<char> = needle.chars().collect();
            for y in 0..s.h {
                let row = &s.back[y * s.w..(y + 1) * s.w];
                for x in 0..=s.w.saturating_sub(nchars.len()) {
                    if row[x..x + nchars.len()].iter().map(|c| c.ch).eq(nchars.iter().copied()) {
                        return Some(row[x].st);
                    }
                }
            }
            None
        };
        assert_eq!(find_style("fs 96%"), Some(cx.pct_style(Some(96.0))), "fs 96% should use pct_style");
        assert_eq!(find_style("disk 96%"), Some(cx.pct_style(Some(96.0))), "disk 96% should use pct_style");
        assert_eq!(find_style("disk 12%"), Some(Style::PLAIN), "normal disk 12% stays plain");

        // Narrow cards: compact `!DSK` fallback at intermediate width and graceful drop on 24-col card preserving power,
        // while the footer prioritizes `fs 96%` and `disk 96%` ahead of routine network stats so warnings remain visible.
        let mut f1 = Fleet::new(&hosts(&[("full-nas", "127.0.0.1:2")]));
        seed_hover_host(&mut f1, 0, b'g', 1, sys::now(), 25.0, 5.0);
        f1.hosts[0].info.set(b"host=full-nas\nif.eno1=ether\ninterval=1\n");
        f1.hosts[0].dir.set("p.pkg", 1, 57);
        f1.hosts[0].dir.set("fs.root.size", 1, 1000);
        f1.hosts[0].dir.set("fs.root.used", 1, 960);
        f1.hosts[0].dir.set("d.nvme0n1.u", 1, 96);
        f1.hosts[0].dir.set("n.eno1.rx", 1, 1_200_000);
        f1.hosts[0].dir.set("n.eno1.tx", 1, 1_200_000);
        f1.layout = table::Layout::Cards;

        // Width where ┐!DISK┌ (7 cols) is 1 col too tight after ┐↯57W┌, so it degrades cleanly to ┐!DSK┌.
        s.resize(28, 10);
        s.clear();
        s.clipped = 0;
        draw(&mut f1, &cx, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let top28 = s.row_text(0);
        assert!(top28.contains("↯57W") && top28.contains("!DSK"), "narrow card degrades to !DSK:\n{top28}");

        s.resize(24, 10);
        s.clear();
        s.clipped = 0;
        draw(&mut f1, &cx, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let top24 = s.row_text(0);
        let card24 = s.frame_text();
        assert!(top24.contains("↯57W") && !top24.contains("!D"), "narrow 24-col card preserves power and drops health badge:\n{top24}");
        assert!(card24.contains("fs 96% · disk 96%"), "narrow 24-col footer prioritizes disk warnings over network stats:\n{card24}");

        // Offline / disconnected / reconnecting hosts with stale `have=true` must NOT show stale `!DISK` card alerts.
        f1.hosts[0].state = HostState::Down;
        assert_eq!(health_alert(&f1.hosts[0]), None);
        f1.hosts[0].state = HostState::Live;
        f1.hosts[0].live_seen = false;
        assert_eq!(health_alert(&f1.hosts[0]), None);
        s.resize(60, 10);
        s.clear();
        s.clipped = 0;
        draw(&mut f1, &cx, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        assert!(!s.row_text(0).contains("!DISK"), "reconnecting card hides stale !DISK:\n{}", s.row_text(0));
        f1.hosts[0].state = HostState::Disconnected;
        assert_eq!(health_alert(&f1.hosts[0]), None);
    }

    #[test]
    fn fleet_high_disk_warning_table_sort_privacy_and_hosts_modal() {
        let mut f = high_disk_fleet();

        // H Hosts modal summaries: healthy stays plain `live`, full-nas is `live (!DISK)` with live=true, warn=true;
        // busy I/O alone does not trigger !DISK.
        assert_eq!(f.host_status_summary(0, 0), ("live".into(), true, false));
        assert_eq!(f.host_status_summary(1, 0), ("live (!DISK)".into(), true, true));
        assert_eq!(f.host_status_summary(2, 0), ("live".into(), true, false));

        // Fleet table + state sort + privacy 1: `!DSK` appears in warn style, sorts ahead of healthy, masks hostnames.
        f.layout = table::Layout::Table;
        f.sort = Some(table::Col::State);
        f.sort_rev = false;
        let mut s = Screen::default();
        s.resize(100, 12);
        s.clear();
        s.clipped = 0;
        draw(&mut f, &Ctx { privacy: 1, ..Ctx::DEFAULT }, &mut s, "", None, None, None);
        assert_eq!(s.clipped, 0);
        let tbl = s.frame_text();
        assert!(tbl.contains("!DSK") && !tbl.contains("full-nas") && !tbl.contains("healthy-nas"), "{tbl}");
        assert!(tbl.find("host 2").unwrap() < tbl.find("host 1").unwrap(), "!DSK host sorts ahead of healthy:\n{tbl}");
    }

    #[test]
    fn fleet_gather_exits_early_once_live_hosts_report_and_standby_or_failed_hosts_settle() {
        #[cfg(unix)]
        let (standby_dir, standby_sock, standby_hold) = {
            // Keep the Unix socket path under `/tmp` so macOS stays well below
            // its 104-byte `SUN_LEN` limit (`$TMPDIR` is `/var/folders/...`).
            let dir = std::path::PathBuf::from(format!("/tmp/bs-fstdby-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            crate::sys::mkdirp(&dir).unwrap();
            let dir = crate::store::TmpDir(dir);
            let sock = dir.0.join("s.sock");
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let handle = std::thread::spawn(move || {
                if let Ok((_conn, _)) = listener.accept() {
                    let _ = rx.recv();
                }
            });
            (dir, sock.to_string_lossy().into_owned(), (tx, handle))
        };
        #[cfg(not(unix))]
        let standby_sock = "/nonexistent-1".to_string();

        let hs = vec![
            CfgHost { name: "box-linux".into(), addr: "/nonexistent-0".into(), machine: "box".into(), ..Default::default() },
            CfgHost { name: "box-win".into(), addr: standby_sock, machine: "box".into(), ..Default::default() },
            CfgHost { name: "auth-bad".into(), addr: "/nonexistent-2".into(), ..Default::default() },
            CfgHost { name: "offline".into(), addr: "/nonexistent-3".into(), ..Default::default() },
            CfgHost { name: "manual-off".into(), addr: "/nonexistent-4".into(), disconnected: true, ..Default::default() },
            CfgHost { name: "idle-host".into(), addr: "/nonexistent-5".into(), ..Default::default() },
        ];
        let mut f = Fleet::new(&hs);
        f.open = true;
        let (client, server) = LocalStream::pair().unwrap();
        let cn = Conn::new(proto::Stream::Local(client));
        let mut peer = Conn::new(proto::Stream::Local(server));
        f.hosts[0].established(cn);
        // Multi-boot standby sibling actively dialing while box-linux comes live.
        #[cfg(unix)]
        f.hosts[1].start_connect(None);
        #[cfg(not(unix))]
        {
            f.hosts[1].state = HostState::Connecting;
        }
        f.hosts[2].state = HostState::AuthFailed;
        f.hosts[3].state = HostState::Down;
        f.hosts[4].state = HostState::Disconnected;
        f.hosts[5].state = HostState::Idle;

        let now = sys::now();
        let responder = std::thread::spawn(move || {
            // Send INFO + DIRECTORY + LIVE right away, then answer the prefill QUERY.
            let mut w = Vec::new();
            let at = proto::begin(&mut w, resp::INFO);
            w.extend_from_slice(b"host=box-linux\nos=linux\ninterval=1\n");
            proto::end(&mut w, at);
            let at = proto::begin(&mut w, resp::DIRECTORY);
            w.extend_from_slice(&1u32.to_le_bytes());
            w.extend_from_slice(&1u16.to_le_bytes());
            proto::str16(&mut w, "cpu");
            w.extend_from_slice(&10u32.to_le_bytes());
            proto::end(&mut w, at);
            proto::live_frame(&mut w, now * 1000, [320i32].into_iter());
            peer.send(&w).unwrap();

            let mut p = Vec::new();
            let deadline = sys::mono_ns() + 1_000_000_000;
            while sys::mono_ns() < deadline {
                if let Ok(Some(ty)) = peer.poll_frame_into(&mut p) {
                    if ty == proto::req::QUERY {
                        let q = proto::decode_query(&p).unwrap();
                        let res = proto::QueryResult::new(&["cpu"], q.start, q.stop, q.step.max(1), "raw");
                        let mut reply = Vec::new();
                        proto::history_frame(&mut reply, &res, None).unwrap();
                        peer.send(&reply).unwrap();
                        break;
                    }
                    continue;
                }
                if !matches!(peer.fill(proto::ms(50)), Ok(Fill::Ready)) {
                    break;
                }
            }
        });

        let t0 = std::time::Instant::now();
        f.gather(3000);
        let elapsed = t0.elapsed();
        responder.join().unwrap();
        #[cfg(unix)]
        {
            assert!(f.hosts[1].opener.busy(), "standby sibling opener was genuinely still in flight");
            drop(standby_hold.0);
            standby_hold.1.join().unwrap();
            drop(standby_dir);
        }
        assert!(f.hosts[0].is_live() && f.hosts[0].filled, "live host should receive live frame and prefill");
        assert!(!f.host_gather_pending(1), "standby multi-boot sibling should not stall gather");
        assert!(!f.host_gather_pending(5), "idle host with no opener/conn should not stall gather");
        assert!(elapsed < std::time::Duration::from_millis(500), "gather should exit early instead of sitting until 3 s: {elapsed:?}");
    }

    #[test]
    fn fleet_top_followup_never_spins_after_disconnect_timeout_dedup_or_state_change() {
        use std::io::Read;

        let make_live = |f: &mut Fleet, hi: usize, host_name: &str| -> crate::sys::LocalStream {
            let (a, peer) = crate::sys::LocalStream::pair().unwrap();
            peer.set_nonblocking(true).unwrap();
            let h = &mut f.hosts[hi];
            h.conn = Some(Conn::new(proto::Stream::Local(a)));
            h.info.set(format!("host={host_name}\nprocs=cpu,mem\ninterval=1\n").as_bytes());
            h.have = true;
            h.live_seen = true;
            h.state = HostState::Live;
            h.last_frame_ns = sys::mono_ns();
            peer
        };

        // 1. Cold PROCS reply followed by EOF disconnect clears top_followup_at_ns
        //    and never causes timeout_ms() to return 1 ms.
        let mut f = Fleet::new(&hosts(&[("flaky", "/x"), ("healthy", "/y")]));
        f.open = true;
        let peer0 = make_live(&mut f, 0, "flaky");
        let mut peer1 = make_live(&mut f, 1, "healthy");
        f.hosts[0].top_retry_armed = true;
        f.hosts[0].on_top(b"sort=cpu\nwindow=0.00\n\n");
        assert_ne!(f.hosts[0].top_followup_at_ns, 0);
        // Drop peer -> read_host sees EOF -> transitions to Down with backoff >= 2 s.
        drop(peer0);
        assert!(f.read_host(0, 0));
        assert_eq!(f.hosts[0].state, HostState::Down);
        assert_eq!(f.hosts[0].top_followup_at_ns, 0, "EOF disconnect must clear top_followup_at_ns");
        assert!(!f.hosts[0].top_retry_armed);
        assert!(f.timeout_ms() >= 1000, "EOF disconnect must not spin timeout_ms: {}", f.timeout_ms());

        // Healthy live host with armed top_followup_at_ns still wakes promptly and sends follow-up PROCS.
        f.hosts[1].top_req_ns = sys::mono_ns().max(1);
        f.hosts[1].top_retry_armed = true;
        f.hosts[1].on_top(b"sort=cpu\nwindow=0.00\n\n");
        assert_ne!(f.hosts[1].top_followup_at_ns, 0);
        f.hosts[1].top_followup_at_ns = sys::mono_ns() + 80_000_000;
        assert!(f.timeout_ms() <= 130, "healthy live host must still wake promptly: {}", f.timeout_ms());
        f.hosts[1].top_followup_at_ns = 1;
        f.tick();
        let mut buf = [0u8; 32];
        let n = peer1.read(&mut buf).unwrap_or(0);
        assert_eq!(&buf[..n], &[6, 0, 0, 0, b'p', 0, 1, 0, 0, 0], "healthy live host must send follow-up PROCS");
        assert_eq!(f.hosts[1].top_followup_at_ns, 0);

        // 2. Silent timeout in tick() clears top_followup_at_ns.
        let mut f = Fleet::new(&hosts(&[("silent", "/x")]));
        f.open = true;
        let _peer = make_live(&mut f, 0, "silent");
        f.hosts[0].top_req_ns = sys::mono_ns().max(1);
        f.hosts[0].top_retry_armed = true;
        f.hosts[0].on_top(b"sort=cpu\nwindow=0.00\n\n");
        assert_ne!(f.hosts[0].top_followup_at_ns, 0);
        f.hosts[0].last_frame_ns = sys::mono_ns().saturating_sub(20_000_000_000);
        assert!(f.tick());
        assert_eq!(f.hosts[0].state, HostState::Down);
        assert_eq!(f.hosts[0].top_followup_at_ns, 0, "silent timeout must clear top_followup_at_ns");
        assert!(f.timeout_ms() >= 1000, "silent timeout must not spin: {}", f.timeout_ms());

        // 3. mark_dups() clears top_followup_at_ns (and reconnect_at_ns).
        let mut f = Fleet::new(&hosts(&[("local", "/x"), ("alias", "/y")]));
        f.open = true;
        let _p0 = make_live(&mut f, 0, "same-box");
        let _p1 = make_live(&mut f, 1, "same-box");
        f.hosts[1].top_followup_at_ns = 1;
        f.hosts[1].top_retry_armed = true;
        f.hosts[1].reconnect_at_ns = 1;
        f.mark_dups();
        assert!(f.hosts[1].dup);
        assert_eq!(f.hosts[1].top_followup_at_ns, 0);
        assert!(!f.hosts[1].top_retry_armed);
        assert_eq!(f.hosts[1].reconnect_at_ns, 0);
        assert!(f.timeout_ms() >= 1000, "dup host must not spin: {}", f.timeout_ms());

        // 4. AuthFailed, Version, and Disconnected clear top_followup_at_ns and never spin.
        let mut f = Fleet::new(&hosts(&[("auth", "/x"), ("ver", "/y"), ("disc", "/z")]));
        f.open = true;
        let _pa = make_live(&mut f, 0, "auth");
        let _pv = make_live(&mut f, 1, "ver");
        let _pd = make_live(&mut f, 2, "disc");
        f.hosts[0].top_followup_at_ns = 1;
        f.hosts[0].auth_failed(&AuthError::Rejected);
        assert_eq!(f.hosts[0].state, HostState::AuthFailed);
        assert_eq!(f.hosts[0].top_followup_at_ns, 0);

        f.hosts[1].top_followup_at_ns = 1;
        let (tx, rx) = std::sync::mpsc::channel();
        f.hosts[1].opener = Opener::fake(rx);
        tx.send(Err(ConnError::Version { daemon: 99 })).unwrap();
        assert!(f.hosts[1].finish_connect(false));
        assert_eq!(f.hosts[1].state, HostState::Version(99));
        assert_eq!(f.hosts[1].top_followup_at_ns, 0);

        f.hosts[2].top_followup_at_ns = 1;
        f.set_disconnected(2, true);
        assert_eq!(f.hosts[2].state, HostState::Disconnected);
        assert_eq!(f.hosts[2].top_followup_at_ns, 0);
        assert!(f.timeout_ms() >= 1000, "AuthFailed/Version/Disconnected must not spin: {}", f.timeout_ms());

        // 5. INFO update dropping `procs=` clears top_followup_at_ns.
        let mut f = Fleet::new(&hosts(&[("noprocs", "/x")]));
        f.open = true;
        let _pn = make_live(&mut f, 0, "noprocs");
        f.hosts[0].top_followup_at_ns = 1;
        f.hosts[0].on_info(b"host=noprocs\ninterval=1\n", false);
        assert_eq!(f.hosts[0].top_followup_at_ns, 0);
        assert!(f.timeout_ms() >= 1000);

        // 6. !shows_top() (table / period / Layout::Table) ignores top_followup_at_ns even before tick().
        let mut f = Fleet::new(&hosts(&[("cards", "/x")]));
        f.open = true;
        let _pc = make_live(&mut f, 0, "cards");
        f.hosts[0].top_followup_at_ns = 1;
        f.table_on = true;
        assert!(f.timeout_ms() >= 1000, "table_on must not spin: {}", f.timeout_ms());
        f.table_on = false;
        f.period_on = true;
        assert!(f.timeout_ms() >= 1000, "period_on must not spin: {}", f.timeout_ms());
        f.period_on = false;
        f.layout = table::Layout::Table;
        assert!(f.timeout_ms() >= 1000, "Layout::Table must not spin: {}", f.timeout_ms());

        // 7. Defensive timeout_ms() guards: even if stale expired timers were somehow
        //    present on ineligible hosts, timeout_ms() never returns 1 ms.
        f.layout = table::Layout::Cards;
        for state in [HostState::Idle, HostState::Connecting, HostState::Down, HostState::Disconnected, HostState::AuthFailed, HostState::Version(1)] {
            f.hosts[0].conn = None;
            f.hosts[0].state = state;
            f.hosts[0].top_followup_at_ns = 1;
            f.hosts[0].reconnect_at_ns = if state == HostState::Down { 0 } else { 1 };
            assert!(f.timeout_ms() >= 1000, "stale timer on {state:?} must not spin: {}", f.timeout_ms());
        }
        // Connected host with stale reconnect_at_ns=1 or dup=true with expired timers must not spin.
        let _pc2 = make_live(&mut f, 0, "cards");
        f.hosts[0].top_followup_at_ns = 0;
        f.hosts[0].reconnect_at_ns = 1;
        assert!(f.timeout_ms() >= 1000, "connected host with stale reconnect_at_ns must not spin: {}", f.timeout_ms());
        f.hosts[0].dup = true;
        f.hosts[0].top_followup_at_ns = 1;
        f.hosts[0].reconnect_at_ns = 1;
        assert!(f.timeout_ms() >= 1000, "dup host with stale timers must not spin: {}", f.timeout_ms());
    }

    #[test]
    fn live_machines_status_summary_matches_sibling_online() {
        let hs = vec![
            CfgHost { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() },
            CfgHost { name: "arch".into(), addr: "127.0.0.1:1".into(), machine: "ws".into(), ..Default::default() },
            CfgHost { name: "win".into(), addr: "127.0.0.1:2".into(), machine: "ws".into(), disconnected: true, ..Default::default() },
            CfgHost { name: "ubu".into(), addr: "127.0.0.1:3".into(), machine: "ws".into(), ..Default::default() },
            CfgHost { name: "dup-ubu".into(), addr: "127.0.0.1:4".into(), machine: "ws".into(), ..Default::default() },
            CfgHost { name: "lone-off".into(), addr: "127.0.0.1:5".into(), machine: "box2".into(), ..Default::default() },
            CfgHost { name: "solo-live".into(), addr: "127.0.0.1:6".into(), ..Default::default() },
        ];
        let mut f = Fleet::new(&hs);
        fake_host(&mut f, 0, b'n');
        fake_host(&mut f, 3, b'g');
        fake_host(&mut f, 4, b'g');
        f.hosts[4].dup = true;
        f.hosts[1].state = HostState::Down;
        f.hosts[5].state = HostState::Down;
        fake_host(&mut f, 6, b'n');

        let lm = f.live_machines();
        assert_eq!(lm.get("ws"), Some(&3));
        assert_eq!(lm.get("box2"), None);
        for privacy in 0..=2 {
            for idx in 0..=f.hosts.len() {
                assert_eq!(f.host_status_summary_with_live(idx, privacy, &lm), f.host_status_summary(idx, privacy), "mismatch at idx={idx}, privacy={privacy}");
            }
        }
    }

    #[cfg(feature = "collector")]
    fn seed_test_copy(root: &std::path::Path, host_name: &str, now: i64, watts_x10: i32, pulled_ago_s: i64) {
        let start = now - now.rem_euclid(60) - 6 * 3600;
        let dir = root.join(crate::collector::copy::dir_name(host_name));
        let b: Vec<proto::Bucket> = (0..6 * 60 + 1).map(|i| proto::Bucket { n: 60, min: 400 + i, avg: 500 + i, max: 600 + i }).collect();
        let w: Vec<proto::Bucket> = (0..6 * 60 + 1).map(|_| proto::Bucket { n: 60, min: watts_x10, avg: watts_x10, max: watts_x10 }).collect();
        let mut scratch = crate::codec::Scratch::new();
        let t = crate::collector::copy::M1;
        let mut from = start;
        while from < start + 6 * 3600 + 60 {
            let cstart = t.chunk_start(from);
            let to = (cstart + 86400).min(start + 6 * 3600 + 60);
            let (i0, i1) = (((from - start) / 60) as usize, ((to - start) / 60) as usize);
            let first = ((from - cstart) / 60) as usize;
            let p = [
                crate::store::Pulled { name: "cpu", scale: 10, first, b: &b[i0..i1], secs: &[] },
                crate::store::Pulled { name: "p.sys", scale: 10, first, b: &w[i0..i1], secs: &[] },
            ];
            crate::store::merge_pulled(&mut scratch, &dir, &t, cstart, &p).unwrap();
            from = to;
        }
        std::fs::write(dir.join("info"), format!("host={host_name}\ninterval=1\nprice_per_kwh=0.25\n")).unwrap();
        std::fs::write(dir.join("state"), format!("next.1m={}\nok={}\n", start + 6 * 3600, now - pulled_ago_s)).unwrap();
    }

    #[cfg(feature = "collector")]
    #[test]
    fn fleet_copy_stamp_and_period_caches_skip_unchanged_reloads_and_invalidate_on_update() {
        let td = crate::store::TmpDir::new("fleet-copy-cache");
        let now = sys::now();
        seed_test_copy(&td.0, "nas", now, 1200, 600);

        let mut f = Fleet::new(&hosts(&[("nas", "127.0.0.1:1"), ("nocopy", "127.0.0.1:2")]));
        f.copies = Some(td.0.clone());
        f.hosts[0].state = HostState::Down;
        f.hosts[1].state = HostState::Down;

        // 1. Initial cards load populates CopyView + stamp; power_inputs & energies stay lazy.
        f.refresh_copies(None);
        let cv = f.hosts[0].copy.as_ref().expect("copy loaded");
        let stamp0 = cv.stamp.expect("state stamp recorded");
        assert!(cv.power_inputs.is_none() && cv.energies.is_empty());
        assert_eq!(cv.pulled, now - 600);
        assert!(f.hosts[1].copy.is_none());

        // 2. Period 1d -> 7d -> 30d caches power_inputs once and caches all 3 Energy windows.
        f.refresh_copies(Some(1));
        let e1 = f.hosts[0].energy.expect("1d energy");
        f.refresh_copies(Some(7));
        let e7 = f.hosts[0].energy.expect("7d energy");
        f.refresh_copies(Some(30));
        let e30 = f.hosts[0].energy.expect("30d energy");
        {
            let cv = f.hosts[0].copy.as_ref().unwrap();
            assert_eq!(cv.power_inputs.as_deref(), Some(["p.sys".to_string()].as_slice()));
            assert_eq!(cv.energies.len(), 3);
        }

        // 3. Remove chunks on disk while leaving `state` untouched:
        //    both 60s steady-state refresh (copy_at_ns = 0) AND repeat 1d/7d/30d toggles
        //    MUST hit the stamp + period cache with ZERO disk reads!
        let m1_dir = td.0.join("nas").join("1m");
        std::fs::remove_dir_all(&m1_dir).unwrap();
        f.hosts[0].copy_at_ns = 0;
        f.refresh_copies(None);
        assert!(f.hosts[0].copy.is_some(), "unchanged state stamp skips disk reload");
        f.hosts[0].copy_at_ns = 0;
        f.refresh_copies(Some(1));
        assert_eq!(f.hosts[0].energy, Some(e1));
        f.refresh_copies(Some(7));
        assert_eq!(f.hosts[0].energy, Some(e7));
        f.refresh_copies(Some(30));
        assert_eq!(f.hosts[0].energy, Some(e30));

        // 4. Write updated chunks and a new `state` file (atomic replace changes mtime/size/ino):
        //    stamp changes -> invalidates cache and reloads updated `pulled` + fresh 240 W energy!
        seed_test_copy(&td.0, "nas", now, 2400, 120);
        // Ensure distinct file size/inode via atomic rewrite even within 1ms clock ticks.
        crate::sys::write_atomic(td.0.join("nas"), "state", format!("next.1m={}\nok={}\nextra=updated\n", now - now.rem_euclid(60), now - 120).as_bytes())
            .unwrap();
        f.hosts[0].copy_at_ns = 0;
        f.refresh_copies(Some(1));
        let cv2 = f.hosts[0].copy.as_ref().expect("reloaded after state update");
        assert_ne!(cv2.stamp, Some(stamp0));
        assert_eq!(cv2.pulled, now - 120);
        assert_eq!(cv2.energies.len(), 1, "old period cache invalidated on new stamp");
        let e_new = f.hosts[0].energy.expect("reloaded energy");
        assert!(e_new.covered_s > 0.0 && (e_new.wh * 3600.0 / e_new.covered_s - 240.0).abs() < 0.01, "{e_new:?}");
    }

    #[cfg(feature = "collector")]
    #[test]
    fn fleet_copy_async_worker_loads_without_blocking_draw_and_shuts_down_cleanly() {
        use std::io::Read;
        let td = crate::store::TmpDir::new("fleet-copy-async");
        let now = sys::now();
        seed_test_copy(&td.0, "nas", now, 1200, 600);

        let (mut wake_r, wake_w) = LocalStream::pair().unwrap();
        wake_r.set_nonblocking(true).unwrap();
        let mut f = Fleet::new(&hosts(&[("nas", "127.0.0.1:1"), ("livebox", "127.0.0.1:2")]));
        f.copies = Some(td.0.clone());
        f.wake = Some(wake_w);
        f.open = true;
        f.hosts[0].state = HostState::Down;
        f.hosts[1].state = HostState::Down;

        // Cards draw queues async copy load without blocking UI thread.
        let mut s = Screen::default();
        s.resize(100, 20);
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(f.copy_loader.is_some(), "async worker spawned lazily");
        f.wait_copies(5000);
        assert!(f.hosts[0].copy_shown(), "copy applied after worker finished");
        assert!(f.hosts[0].h_cpu.len() > 0);
        let mut wb = [0u8; 16];
        assert!(wake_r.read(&mut wb).unwrap_or(0) > 0, "worker woke the main loop");

        // Period 1d loads asynchronously and caches; switching 1d -> 7d -> 1d hits cache synchronously.
        f.period_on = true;
        f.pperiod = 0;
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        f.wait_copies(5000);
        let e1 = f.hosts[0].energy.expect("async 1d energy");
        assert!(e1.covered_s > 0.0);

        f.pperiod = 1; // 7d
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        f.wait_copies(5000);
        assert_eq!(f.hosts[0].copy.as_ref().unwrap().energies.len(), 2);

        f.pperiod = 0; // back to 1d -> instant synchronous cache hit, no in-flight job!
        draw(&mut f, &Ctx::DEFAULT, &mut s, "", None, None, None);
        assert!(f.hosts[0].copy_loading.is_none(), "repeat 1d toggle must hit cache without queueing I/O");
        assert_eq!(f.hosts[0].energy, Some(e1));

        // If a host comes back Live before a stale CopyResp arrives, apply_copy_resp ignores it.
        fake_host(&mut f, 1, b'n');
        let stale = CopyResp {
            hi: 1,
            req_id: 999,
            stamp: None,
            data: Some(CopyLoaded { pulled: 1, until: 1, info: Info::default(), cards: None, power_inputs: None, energy: Some(e1) }),
        };
        assert!(!apply_copy_resp(&mut f.hosts[1], stale));
        assert!(f.hosts[1].copy.is_none());

        // close() and Drop shut down the background worker cleanly without hanging.
        f.close();
        assert!(f.copy_loader.is_none());
        drop(f);
    }

    #[cfg(feature = "collector")]
    #[test]
    fn superseded_copy_resp_caches_same_stamp_without_overwriting_active_period() {
        let mut f = Fleet::new(&hosts(&[("nas", "127.0.0.1:1")]));
        f.hosts[0].state = HostState::Down;
        let stamp = Some(host::CopyStamp {
            mtime_ns: 123,
            size: 456,
            #[cfg(unix)]
            ino: 789,
        });
        let e_prev = table::Energy { start: 1000, wh: 10.0, covered_s: 3600.0, estimated: false, gpu_only: false };
        let e_1d = table::Energy { start: 2000, wh: 24.0, covered_s: 86400.0, estimated: false, gpu_only: false };
        let e_7d = table::Energy { start: 3000, wh: 168.0, covered_s: 604800.0, estimated: false, gpu_only: false };
        f.hosts[0].copy = Some(Box::new(CopyView { pulled: 5000, until: 5000, period: e_prev.start, stamp, power_inputs: None, energies: vec![e_prev] }));
        f.hosts[0].energy = Some(e_prev);
        // Simulate rapid 1d (req_id=1) -> 7d (req_id=2) toggle: req_id=2 is now in flight.
        f.hosts[0].copy_loading = Some(host::CopyInFlight { req_id: 2, stamp, need_cards: false, period_days: Some(7), period_start: Some(e_7d.start) });

        // Stale 1d reply arrives while 7d is still in flight: must cache 1d, NOT overwrite active energy/period.
        let stale_1d = CopyResp {
            hi: 0,
            req_id: 1,
            stamp,
            data: Some(CopyLoaded { pulled: 5000, until: 5000, info: Info::default(), cards: None, power_inputs: None, energy: Some(e_1d) }),
        };
        assert!(!apply_copy_resp(&mut f.hosts[0], stale_1d));
        assert!(f.hosts[0].copy_loading.is_some_and(|inf| inf.req_id == 2), "in-flight 7d request must stay active");
        assert_eq!(f.hosts[0].energy, Some(e_prev), "stale 1d reply must not overwrite h.energy");
        let cv = f.hosts[0].copy.as_ref().unwrap();
        assert_eq!(cv.period, e_prev.start, "stale 1d reply must not overwrite cv.period");
        assert_eq!(cv.energy_for(e_1d.start), Some(e_1d), "stale 1d reply with same stamp should still populate cache");

        // Current 7d reply arrives: clears copy_loading and updates cv.period + h.energy.
        let cur_7d = CopyResp {
            hi: 0,
            req_id: 2,
            stamp,
            data: Some(CopyLoaded { pulled: 5000, until: 5000, info: Info::default(), cards: None, power_inputs: None, energy: Some(e_7d) }),
        };
        assert!(apply_copy_resp(&mut f.hosts[0], cur_7d));
        assert!(f.hosts[0].copy_loading.is_none());
        assert_eq!(f.hosts[0].energy, Some(e_7d));
        let cv = f.hosts[0].copy.as_ref().unwrap();
        assert_eq!(cv.period, e_7d.start);
        assert_eq!(cv.energy_for(e_1d.start), Some(e_1d));
        assert_eq!(cv.energy_for(e_7d.start), Some(e_7d));
    }
}

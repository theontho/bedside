//! Background worker thread for slow-blocking Linux hardware reads on
//! `slow_tick` (10 s) and on-demand `SENSORS` (`N`):
//! - Battery dynamic sysfs / `uevent` (15–245 ms ACPI/EC/PMIC-GLINK transactions)
//! - Slow drive temperatures (`nvme` / `drivetemp` device commands: 4–50 ms)
//! - Wi-Fi `nl80211` / `/proc/net/wireless` queries (3–15+ ms firmware IPC)
//! - `/sys/class/power_supply` extra sensors (only when `SENSORS` was demanded)
//!
//! Keeping these off the main single-threaded daemon event loop prevents
//! 20–245 ms stalls for all connected clients while preserving exact sensor
//! readings, spinning-disk standby gating, zero background threads on idle
//! headless hosts, and clean shutdown on `Drop`.
use super::*;
use crate::collect::nl80211::{WifiPhy, WifiSurvey};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(super) struct SlowTempReq {
    pub(super) path: String,
    pub(super) file: Arc<File>,
}

pub(super) struct SlowHwReq {
    pub(super) idx: usize,
    pub(super) path: String,
    pub(super) kind: sensors::Kind,
    pub(super) file: Arc<File>,
}

pub(super) struct SlowJob {
    pub(super) hw_gen: u64,
    pub(super) batt_file: Option<Arc<sensors::BatteryFile>>,
    pub(super) temps: Vec<SlowTempReq>,
    pub(super) hw_items: Vec<SlowHwReq>,
    pub(super) poll_wifi: bool,
    pub(super) wifi_ifaces: Vec<u32>,
    pub(super) wireless_file: Option<Arc<File>>,
    pub(super) poll_ps_sensors: bool,
}

impl SlowJob {
    pub(super) fn is_empty(&self) -> bool {
        self.batt_file.is_none() && self.temps.is_empty() && self.hw_items.is_empty() && !self.poll_wifi && !self.poll_ps_sensors
    }

    /// Merge `newer` into an unstarted pending job so a `SENSORS` request never
    /// drops a queued `slow_tick` battery/temp/Wi-Fi poll (and vice versa).
    fn merge(&mut self, newer: SlowJob) {
        if newer.hw_gen != self.hw_gen {
            self.hw_gen = newer.hw_gen;
            self.hw_items = newer.hw_items;
        } else {
            for item in newer.hw_items {
                if let Some(existing) = self.hw_items.iter_mut().find(|e| e.idx == item.idx) {
                    *existing = item;
                } else {
                    self.hw_items.push(item);
                }
            }
        }
        for req in newer.temps {
            if let Some(existing) = self.temps.iter_mut().find(|e| e.path == req.path) {
                *existing = req;
            } else {
                self.temps.push(req);
            }
        }
        if newer.batt_file.is_some() {
            self.batt_file = newer.batt_file;
        }
        if newer.poll_wifi {
            self.poll_wifi = true;
            self.wifi_ifaces = newer.wifi_ifaces;
            self.wireless_file = newer.wireless_file;
        }
        self.poll_ps_sensors |= newer.poll_ps_sensors;
    }
}

pub(super) struct WifiRaw {
    pub(super) nl_phy: Option<WifiPhy>,
    pub(super) nl_ifindex: Option<u32>,
    pub(super) nl_survey: Option<WifiSurvey>,
    pub(super) nl_chan: Option<String>,
    pub(super) proc_w: Option<(f64, Option<f64>)>,
}

/// Query Wi-Fi signal/survey via `nl80211` and `/proc/net/wireless`.
/// Shared by synchronous Sample 1 priming and the background `SlowPoller`.
pub(super) fn poll_wifi_raw(
    nl: &mut Option<Nl80211>,
    nl_tried: &mut bool,
    wifi_ifaces: &[u32],
    wireless_file: Option<&File>,
    stopped: impl Fn() -> bool,
) -> Option<WifiRaw> {
    if stopped() {
        return None;
    }
    let mut nl_phy = None;
    let mut nl_survey = None;
    let mut nl_chan = None;
    let mut nl_ifindex = None;
    if !wifi_ifaces.is_empty() {
        if !*nl_tried {
            *nl_tried = true;
            *nl = Nl80211::open();
        }
        if let Some(client) = nl.as_mut() {
            for &ifindex in wifi_ifaces {
                if stopped() {
                    return None;
                }
                if let Some(phy) = client.query_station(ifindex) {
                    nl_phy = Some(phy);
                    nl_ifindex = Some(ifindex);
                    nl_survey = client.query_survey(ifindex);
                    nl_chan = client.query_interface(ifindex).and_then(crate::collect::nl80211::WifiChannel::format_short);
                    break;
                }
            }
        }
    }
    let mut b = [0u8; 1024];
    let proc_w = wireless_file.and_then(|f| pread_one(f, &mut b)).map(text).and_then(parse::parse_wireless).map(|(_, l, n)| (l, n));
    Some(WifiRaw { nl_phy, nl_ifindex, nl_survey, nl_chan, proc_w })
}

pub(super) struct SlowSnapshot {
    pub(super) hw_gen: u64,
    /// True when a `hw_items` batch completed for `hw_gen`.
    pub(super) hw_done: bool,
    /// `Some(Some(b))` = read succeeded; `Some(None)` = read failed (battery gone);
    /// `None` = battery was not polled in this snapshot.
    pub(super) batt: Option<Option<sensors::Battery>>,
    pub(super) temps: Vec<(String, Option<i64>)>,
    pub(super) hw_items: Vec<(usize, Option<f64>)>,
    pub(super) wifi: Option<WifiRaw>,
    pub(super) ps_sensors: Option<String>,
}

impl SlowSnapshot {
    /// Merge `newer` into `self` without overwriting partial `temps` or
    /// `hw_items` updates from an earlier undrained snapshot.
    fn merge(&mut self, newer: SlowSnapshot) {
        if newer.hw_gen != self.hw_gen {
            self.hw_gen = newer.hw_gen;
            self.hw_done = newer.hw_done;
            self.hw_items = newer.hw_items;
        } else {
            self.hw_done |= newer.hw_done;
            for (idx, val) in newer.hw_items {
                if let Some(existing) = self.hw_items.iter_mut().find(|(i, _)| *i == idx) {
                    existing.1 = val;
                } else {
                    self.hw_items.push((idx, val));
                }
            }
        }
        for (path, deg) in newer.temps {
            if let Some(existing) = self.temps.iter_mut().find(|(p, _)| *p == path) {
                existing.1 = deg;
            } else {
                self.temps.push((path, deg));
            }
        }
        if newer.batt.is_some() {
            self.batt = newer.batt;
        }
        if newer.wifi.is_some() {
            self.wifi = newer.wifi;
        }
        if newer.ps_sensors.is_some() {
            self.ps_sensors = newer.ps_sensors;
        }
    }
}

struct Shared {
    pending: Option<SlowJob>,
    result: Option<SlowSnapshot>,
    hw_gen_done: u64,
    shutdown: bool,
}

struct State {
    mu: Mutex<Shared>,
    work_cv: Condvar,
    done_cv: Condvar,
    stop: AtomicBool,
}

pub(super) struct SlowPoller {
    state: Arc<State>,
    handle: Option<JoinHandle<()>>,
}

impl SlowPoller {
    pub(super) fn spawn() -> Option<Self> {
        let state = Arc::new(State {
            mu: Mutex::new(Shared { pending: None, result: None, hw_gen_done: 0, shutdown: false }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let worker_state = Arc::clone(&state);
        let handle = std::thread::Builder::new().name("bedside-slow".into()).spawn(move || worker_loop(worker_state)).ok()?;
        Some(SlowPoller { state, handle: Some(handle) })
    }

    /// Enqueue a slow-device poll job without blocking on hardware I/O.
    /// Merges with any unstarted pending job so queued work stays bounded at 1
    /// without dropping distinct sensor groups.
    pub(super) fn submit(&self, job: SlowJob) {
        let Ok(mut g) = self.state.mu.lock() else { return };
        if g.shutdown {
            return;
        }
        match &mut g.pending {
            Some(existing) => existing.merge(job),
            None => g.pending = Some(job),
        }
        self.state.work_cv.notify_one();
    }

    /// Non-blocking drain of the latest published snapshot.
    pub(super) fn take_result(&self) -> Option<SlowSnapshot> {
        let Ok(mut g) = self.state.mu.lock() else { return None };
        g.result.take()
    }

    /// Wait up to `timeout` for slow hwmon/drive reads for `want_gen` to publish
    /// (works both initially and after 60 s `hw_changed` increments `hw_gen`).
    pub(super) fn wait_hw_gen(&self, want_gen: u64, timeout: Duration) -> Option<SlowSnapshot> {
        let Ok(mut g) = self.state.mu.lock() else { return None };
        let deadline = Instant::now() + timeout;
        while g.hw_gen_done < want_gen && !g.shutdown {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else { break };
            let Ok((next, wr)) = self.state.done_cv.wait_timeout(g, rem) else { return None };
            g = next;
            if wr.timed_out() {
                break;
            }
        }
        g.result.take()
    }
}

impl Drop for SlowPoller {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Ok(mut g) = self.state.mu.lock() {
            g.shutdown = true;
            g.pending = None;
            self.state.work_cv.notify_one();
            self.state.done_cv.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn publish(state: &State, snap: SlowSnapshot, done_hw_gen: Option<u64>) {
    let Ok(mut g) = state.mu.lock() else { return };
    if g.shutdown {
        return;
    }
    match &mut g.result {
        Some(existing) => existing.merge(snap),
        None => g.result = Some(snap),
    }
    if let Some(hw_gen) = done_hw_gen {
        if hw_gen > g.hw_gen_done {
            g.hw_gen_done = hw_gen;
        }
        state.done_cv.notify_all();
    }
}

fn worker_loop(state: Arc<State>) {
    let mut nl: Option<Nl80211> = None;
    let mut nl_tried = false;
    loop {
        let job = {
            let Ok(mut g) = state.mu.lock() else { return };
            while g.pending.is_none() && !g.shutdown {
                let Ok(next) = state.work_cv.wait(g) else { return };
                g = next;
            }
            if g.shutdown {
                return;
            }
            g.pending.take()
        };
        let Some(job) = job else { continue };
        run_job(&state, job, &mut nl, &mut nl_tried);
    }
}

fn run_job(state: &State, job: SlowJob, nl: &mut Option<Nl80211>, nl_tried: &mut bool) {
    let stopped = || state.stop.load(Ordering::Acquire);

    // 1. Slow drive temperatures (`temps`) + slow hwmon drive items (`hw_items`).
    //    Published immediately before Wi-Fi / battery / power_supply extras so
    //    `wait_hw_gen` never waits behind 200 ms EC/PMIC reads.
    if !job.temps.is_empty() || !job.hw_items.is_empty() {
        let mut raw_temps: Vec<(String, Option<i64>)> = Vec::with_capacity(job.temps.len());
        let mut temps_out: Vec<(String, Option<i64>)> = Vec::with_capacity(job.temps.len());
        for req in &job.temps {
            if stopped() {
                return;
            }
            let raw = read_i64(&req.file);
            let deg = raw.map(|v| v.saturating_add(500).div_euclid(1000));
            raw_temps.push((req.path.clone(), raw));
            temps_out.push((req.path.clone(), deg));
        }

        let has_hw = !job.hw_items.is_empty();
        let mut hw_out: Vec<(usize, Option<f64>)> = Vec::with_capacity(job.hw_items.len());
        for req in &job.hw_items {
            if stopped() {
                return;
            }
            let val = if req.kind == sensors::Kind::Temp
                && let Some((_, raw)) = raw_temps.iter().find(|(p, _)| *p == req.path)
            {
                raw.map(|v| v as f64 / 1000.0).filter(|&v| sensors::plausible(sensors::Kind::Temp, v))
            } else {
                sensors::read_hwmon_value(&req.file, req.kind)
            };
            hw_out.push((req.idx, val));
        }

        publish(
            state,
            SlowSnapshot { hw_gen: job.hw_gen, hw_done: has_hw, batt: None, temps: temps_out, hw_items: hw_out, wifi: None, ps_sensors: None },
            has_hw.then_some(job.hw_gen),
        );
    }

    // 2. Wi-Fi (`nl80211` + `/proc/net/wireless`).
    if job.poll_wifi {
        let Some(wifi) = poll_wifi_raw(nl, nl_tried, &job.wifi_ifaces, job.wireless_file.as_deref(), stopped) else {
            return;
        };
        publish(
            state,
            SlowSnapshot { hw_gen: job.hw_gen, hw_done: false, batt: None, temps: Vec::new(), hw_items: Vec::new(), wifi: Some(wifi), ps_sensors: None },
            None,
        );
    }

    // 3. Battery dynamic sysfs / `uevent` (ACPI/EC/PMIC-GLINK: can block 15–245 ms).
    if let Some(bf) = job.batt_file {
        if stopped() {
            return;
        }
        let b = bf.read();
        publish(
            state,
            SlowSnapshot { hw_gen: job.hw_gen, hw_done: false, batt: Some(b), temps: Vec::new(), hw_items: Vec::new(), wifi: None, ps_sensors: None },
            None,
        );
    }

    // 4. `/sys/class/power_supply` extra sensors (charge limit, USB-C PD, HID) —
    //    only runs when explicitly demanded by `SENSORS` (`N`).
    if job.poll_ps_sensors {
        if stopped() {
            return;
        }
        let mut s = String::new();
        write_linux_power_supply_sensors(Path::new("/sys/class/power_supply"), &mut s);
        publish(
            state,
            SlowSnapshot { hw_gen: job.hw_gen, hw_done: false, batt: None, temps: Vec::new(), hw_items: Vec::new(), wifi: None, ps_sensors: Some(s) },
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_snapshot_merge_preserves_partial_temps_and_hw_items() {
        let mut a = SlowSnapshot {
            hw_gen: 1,
            hw_done: true,
            batt: None,
            temps: vec![("/a/temp1".into(), Some(40)), ("/b/temp1".into(), Some(35))],
            hw_items: vec![(0, Some(40.0)), (1, Some(35.0))],
            wifi: None,
            ps_sensors: None,
        };
        // Partial update for only /a/temp1 and idx 0 must preserve /b/temp1 and idx 1.
        a.merge(SlowSnapshot {
            hw_gen: 1,
            hw_done: false,
            batt: None,
            temps: vec![("/a/temp1".into(), Some(42))],
            hw_items: vec![(0, Some(42.0))],
            wifi: None,
            ps_sensors: Some("ps\n".into()),
        });
        assert!(a.hw_done);
        assert_eq!(a.temps, vec![("/a/temp1".into(), Some(42)), ("/b/temp1".into(), Some(35))]);
        assert_eq!(a.hw_items, vec![(0, Some(42.0)), (1, Some(35.0))]);
        assert_eq!(a.ps_sensors.as_deref(), Some("ps\n"));

        // New hw_gen replaces hw_items and resets hw_done to newer's value.
        a.merge(SlowSnapshot { hw_gen: 2, hw_done: false, batt: None, temps: Vec::new(), hw_items: vec![(3, Some(50.0))], wifi: None, ps_sensors: None });
        assert_eq!(a.hw_gen, 2);
        assert!(!a.hw_done);
        assert_eq!(a.hw_items, vec![(3, Some(50.0))]);
        assert_eq!(a.temps.len(), 2, "temps preserved across hw_gen change");
    }

    #[test]
    fn slow_poller_polls_dedups_updates_wait_hw_gen_and_drops_cleanly() {
        let tmp = crate::store::TmpDir::new("slow-poller");
        let t1 = tmp.0.join("temp1_input");
        let t2 = tmp.0.join("temp2_input");
        let bat_dir = tmp.0.join("ps/BAT0");
        std::fs::create_dir_all(&bat_dir).unwrap();
        std::fs::write(&t1, "39850\n").unwrap();
        std::fs::write(&t2, "41250\n").unwrap();
        std::fs::write(bat_dir.join("type"), "Battery\n").unwrap();
        std::fs::write(bat_dir.join("uevent"), "POWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CAPACITY=78\nPOWER_SUPPLY_POWER_NOW=8500000\n").unwrap();

        let f1 = Arc::new(File::open(&t1).unwrap());
        let f2 = Arc::new(File::open(&t2).unwrap());
        let (bf, initial_b) = sensors::BatteryFile::find_at(tmp.0.join("ps").to_str().unwrap()).unwrap();
        assert_eq!(initial_b.pct, Some(78.0));
        let bf = Arc::new(bf);

        let poller = SlowPoller::spawn().expect("spawn slow poller");
        let t1_path = t1.to_string_lossy().into_owned();
        let t2_path = t2.to_string_lossy().into_owned();

        // First job (hw_gen = 1): drive temps + hwmon items (sharing t1_path) + battery
        poller.submit(SlowJob {
            hw_gen: 1,
            batt_file: Some(Arc::clone(&bf)),
            temps: vec![SlowTempReq { path: t1_path.clone(), file: Arc::clone(&f1) }],
            hw_items: vec![
                SlowHwReq { idx: 0, path: t1_path.clone(), kind: sensors::Kind::Temp, file: Arc::clone(&f1) },
                SlowHwReq { idx: 1, path: t2_path, kind: sensors::Kind::Temp, file: Arc::clone(&f2) },
            ],
            poll_wifi: false,
            wifi_ifaces: Vec::new(),
            wireless_file: None,
            poll_ps_sensors: false,
        });

        let snap1 = poller.wait_hw_gen(1, Duration::from_secs(2)).expect("hw_gen 1 published");
        assert!(snap1.hw_done);
        assert_eq!(snap1.temps, vec![(t1_path.clone(), Some(40))]);
        assert_eq!(snap1.hw_items.len(), 2);
        assert!((snap1.hw_items[0].1.unwrap() - 39.85).abs() < 1e-6);
        assert!((snap1.hw_items[1].1.unwrap() - 41.25).abs() < 1e-6);

        let mut got_batt = snap1.batt;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && got_batt.is_none() {
            if let Some(snap) = poller.take_result() {
                if snap.batt.is_some() {
                    got_batt = snap.batt;
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let b = got_batt.expect("battery polled").expect("battery present");
        assert_eq!(b.pct, Some(78.0));
        assert_eq!(b.state, "discharging");

        // Second job (hw_gen = 2 after hw_changed): wait_hw_gen(2) waits for gen 2,
        // battery disappears -> publishes Some(None), temp updates to 45 C.
        std::fs::write(&t1, "45100\n").unwrap();
        std::fs::write(bat_dir.join("uevent"), "POWER_SUPPLY_PRESENT=0\n").unwrap();
        poller.submit(SlowJob {
            hw_gen: 2,
            batt_file: Some(Arc::clone(&bf)),
            temps: vec![SlowTempReq { path: t1_path.clone(), file: Arc::clone(&f1) }],
            hw_items: vec![SlowHwReq { idx: 0, path: t1_path.clone(), kind: sensors::Kind::Temp, file: Arc::clone(&f1) }],
            poll_wifi: false,
            wifi_ifaces: Vec::new(),
            wireless_file: None,
            poll_ps_sensors: false,
        });
        let snap2 = poller.wait_hw_gen(2, Duration::from_secs(2)).expect("hw_gen 2 published");
        assert_eq!(snap2.hw_gen, 2);
        assert!(snap2.hw_done);
        assert_eq!(snap2.temps, vec![(t1_path, Some(45))]);
        let mut got_batt2 = snap2.batt;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && got_batt2.is_none() {
            if let Some(snap) = poller.take_result() {
                if snap.batt.is_some() {
                    got_batt2 = snap.batt;
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(matches!(got_batt2, Some(None)), "missing battery must publish Some(None)");

        // Drop shuts down and joins cleanly without hanging.
        let t0 = Instant::now();
        drop(poller);
        assert!(t0.elapsed() < Duration::from_millis(500), "Drop took {:?}", t0.elapsed());
    }
}

//! Background worker thread for slow-blocking Windows hardware probes so
//! `Win::sample` and `Win::sensor_list` never stall the single-threaded daemon
//! event loop:
//! - PerfLib V2 `Thermal Zone Information` (ACPI `_TMP`: ~7 ms every 5 s)
//! - PerfLib V2 `Energy Meter` (EMI MSR IPIs: 5–12 ms on x64 desktops) & `FREQ`
//! - `win-helper` named-pipe IPC when running unprivileged
//! - `wlanapi.dll` Wi-Fi queries (5–6 ms RPC every 10 s)
//! - `IOCTL_BATTERY_*` / SetupAPI battery reads (30–60 ms ACPI/PMIC every 10 s)
use super::*;

#[derive(Default)]
pub(super) struct WinSlowReq {
    pub(super) rescan: bool,
    pub(super) poll_freq: bool,
    pub(super) poll_energy: bool,
    pub(super) poll_zones: bool,
    pub(super) poll_wifi: bool,
    pub(super) poll_batt: Option<Option<SystemPowerFallback>>,
}

impl WinSlowReq {
    pub(super) fn is_empty(&self) -> bool {
        !self.rescan && !self.poll_freq && !self.poll_energy && !self.poll_zones && !self.poll_wifi && self.poll_batt.is_none()
    }

    fn merge(&mut self, newer: WinSlowReq) {
        self.rescan |= newer.rescan;
        self.poll_freq |= newer.poll_freq;
        self.poll_energy |= newer.poll_energy;
        self.poll_zones |= newer.poll_zones;
        self.poll_wifi |= newer.poll_wifi;
        if let Some(fb) = newer.poll_batt {
            self.poll_batt = Some(fb);
        }
    }
}

#[derive(Default)]
pub(super) struct WinSlowSnap {
    pub(super) perf: RawPerfSnap,
    pub(super) wifi: Option<Option<WifiSample>>,
    pub(super) wifi_ns: u64,
    pub(super) batt: Option<Option<Battery>>,
    pub(super) batt_ns: u64,
}

impl WinSlowSnap {
    fn merge(&mut self, newer: WinSlowSnap) {
        self.perf.merge(newer.perf);
        if newer.wifi.is_some() {
            self.wifi = newer.wifi;
            self.wifi_ns = newer.wifi_ns;
        }
        if newer.batt.is_some() {
            self.batt = newer.batt;
            self.batt_ns = newer.batt_ns;
        }
    }
}

#[derive(Default)]
struct WinSlowInner {
    pending: Option<WinSlowReq>,
    ready: Option<WinSlowSnap>,
    submitted_gen: u64,
    completed_gen: u64,
    stop: bool,
}

#[derive(Default)]
pub(super) struct WinSlowPoller {
    shared: Option<Arc<(Mutex<WinSlowInner>, Condvar)>>,
}

impl WinSlowPoller {
    fn ensure_started(&mut self) -> Option<&Arc<(Mutex<WinSlowInner>, Condvar)>> {
        if self.shared.is_none() {
            let pair = Arc::new((Mutex::new(WinSlowInner::default()), Condvar::new()));
            let bg = pair.clone();
            std::thread::Builder::new()
                .name("bedside win slow".into())
                .spawn(move || {
                    let mut queries = Queries::default();
                    let mut wifi = WinWifi::default();
                    let mut batt_reader = WinBatteryReader::default();
                    let (lock, cv) = &*bg;
                    loop {
                        let (req, target_gen) = {
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            while !st.stop && st.pending.is_none() {
                                st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                            }
                            if st.stop {
                                break;
                            }
                            let Some(req) = st.pending.take() else { continue };
                            (req, st.submitted_gen)
                        };
                        if req.rescan {
                            queries.rescan();
                            wifi.try_open();
                            batt_reader.refresh_info();
                        }
                        let perf = if req.poll_freq || req.poll_energy || req.poll_zones {
                            queries.poll_raw(req.poll_freq, req.poll_energy, req.poll_zones)
                        } else {
                            RawPerfSnap { using_helper: queries.using_helper(), access_denied: queries.access_denied(), ..Default::default() }
                        };
                        let (wifi_res, wifi_ns) = if req.poll_wifi { (Some(wifi.sample()), sys::mono_ns().max(1)) } else { (None, 0) };
                        let (batt_res, batt_ns) = match req.poll_batt {
                            Some(fb) => (Some(batt_reader.read(fb)), sys::mono_ns().max(1)),
                            None => (None, 0),
                        };
                        let snap = WinSlowSnap { perf, wifi: wifi_res, wifi_ns, batt: batt_res, batt_ns };
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        if st.stop {
                            break;
                        }
                        match &mut st.ready {
                            Some(existing) => existing.merge(snap),
                            None => st.ready = Some(snap),
                        }
                        st.completed_gen = st.completed_gen.max(target_gen);
                        cv.notify_all();
                    }
                })
                .ok()?;
            self.shared = Some(pair);
        }
        self.shared.as_ref()
    }

    /// Enqueue `req` without blocking the caller; merges with any unstarted job.
    pub(super) fn request(&mut self, req: WinSlowReq) {
        if req.is_empty() {
            return;
        }
        let Some(shared) = self.ensure_started() else { return };
        let (lock, cv) = &**shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        match &mut st.pending {
            Some(existing) => existing.merge(req),
            None => st.pending = Some(req),
        }
        st.submitted_gen = st.submitted_gen.wrapping_add(1);
        cv.notify_all();
    }

    /// Submit `req` and wait for it to finish (used only for startup priming so
    /// initial `info()` and Sample 0 readings are populated synchronously).
    /// Returns `None` without blocking if the worker thread could not be spawned.
    pub(super) fn poll_sync(&mut self, req: WinSlowReq) -> Option<WinSlowSnap> {
        let shared = self.ensure_started()?;
        let (lock, cv) = &**shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        match &mut st.pending {
            Some(existing) => existing.merge(req),
            None => st.pending = Some(req),
        }
        st.submitted_gen = st.submitted_gen.wrapping_add(1);
        let want = st.submitted_gen;
        cv.notify_all();
        while !st.stop && st.completed_gen < want {
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.ready.take()
    }

    /// Harvest the latest completed background snapshot without blocking.
    pub(super) fn take_ready(&self) -> Option<WinSlowSnap> {
        let shared = self.shared.as_ref()?;
        let mut st = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        st.ready.take()
    }
}

impl Drop for WinSlowPoller {
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            let (lock, cv) = &**shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_req_and_snap_merge_preserve_infrequent_flags_and_timestamps() {
        let mut req = WinSlowReq { poll_freq: true, poll_zones: true, poll_wifi: true, ..Default::default() };
        req.merge(WinSlowReq { rescan: true, poll_energy: true, poll_batt: Some(None), ..Default::default() });
        assert!(req.rescan && req.poll_freq && req.poll_energy && req.poll_zones && req.poll_wifi && req.poll_batt.is_some());

        let mut snap = WinSlowSnap {
            perf: RawPerfSnap { zones: Some(Some((vec![], vec![1]))), zones_ns: 100, using_helper: true, ..Default::default() },
            wifi: Some(Some(WifiSample { rssi_dbm: Some(-55), rate_mbps: Some(866.0) })),
            wifi_ns: 110,
            batt: None,
            batt_ns: 0,
        };
        snap.merge(WinSlowSnap {
            perf: RawPerfSnap {
                freq: Some(Some((vec![], vec![2]))),
                freq_ns: 200,
                combined_rates: true,
                using_helper: false,
                access_denied: true,
                ..Default::default()
            },
            wifi: None,
            wifi_ns: 0,
            batt: Some(None),
            batt_ns: 210,
        });
        assert!(snap.perf.zones.is_some() && snap.perf.zones_ns == 100);
        assert!(snap.perf.freq.is_some() && snap.perf.freq_ns == 200 && snap.perf.combined_rates);
        assert!(!snap.perf.using_helper && snap.perf.access_denied);
        assert_eq!(snap.wifi.flatten().and_then(|w| w.rssi_dbm), Some(-55));
        assert_eq!(snap.wifi_ns, 110);
        assert!(snap.batt.is_some() && snap.batt_ns == 210);
    }
}

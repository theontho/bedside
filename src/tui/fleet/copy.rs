//! Collector-copy draining, waiting, and refresh scheduling for [`Fleet`].

use super::*;

impl Fleet {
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
}

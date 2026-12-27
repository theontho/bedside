use super::*;

pub(super) struct Temps {
    pub(super) h: d::Hid,
    pub(super) _client: Cf,
    /// Owns the service clients that `list` and `mtr_cores` borrow.
    pub(super) _services: Cf,
    pub(super) list: Vec<(CFTypeRef, TempKind)>,
    /// Per-core MTR sensors (M2+): `(IOHIDServiceClient, slot in Mac::core_temp_last)`.
    pub(super) mtr_cores: Vec<(CFTypeRef, usize)>,
}

/// Parse an Apple Silicon IOHID MTR CPU sensor product name such as
/// `"eACC MTR Temp Sensor0"`, `"pACC MTR Temp Sensor4"`, or `"pACC1 MTR Temp Sensor2"`
/// into `(is_p_core, cluster_idx, sensor_idx)`.
pub(super) fn parse_mtr_core_sensor(name: &str) -> Option<(bool, u32, u32)> {
    let (is_p, rest) = if let Some(r) = name.strip_prefix("eACC") { (false, r) } else { (true, name.strip_prefix("pACC")?) };
    let cdigits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let cluster = if cdigits == 0 { 0 } else { rest[..cdigits].parse::<u32>().ok()? };
    let after = rest[cdigits..].strip_prefix(" MTR Temp Sensor")?;
    if after.is_empty() || !after.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sensor = after.parse::<u32>().ok()?;
    Some((is_p, cluster, sensor))
}

pub(super) struct HidTempSet<T> {
    pub(super) mtr_e: Vec<((u32, u32), T)>,
    pub(super) mtr_p: Vec<((u32, u32), T)>,
    pub(super) list: Vec<(T, TempKind)>,
    pub(super) hid_has_mtr: [bool; 2],
}

/// Partition IOHID temperature services into E/P MTR core sensors and general sensors.
/// Parses numbered and unnumbered `eACC*`/`pACC*` MTR core sensors before the
/// generic `classify_temp` / `"ACC MTR Temp"` gates so numbered clusters like
/// `eACC0 MTR Temp Sensor3` and `pACC1 MTR Temp Sensor2` are discovered too.
pub(super) fn classify_hid_services<T: Copy>(items: impl IntoIterator<Item = (String, T)>) -> HidTempSet<T> {
    let mut per = [0usize; 4];
    let mut list = Vec::new();
    let mut mtr_e: Vec<((u32, u32), T)> = Vec::new();
    let mut mtr_p: Vec<((u32, u32), T)> = Vec::new();
    let mut hid_has_mtr = [false; 2];
    for (pname, svc) in items {
        if let Some((is_p, cluster, sensor)) = parse_mtr_core_sensor(&pname) {
            hid_has_mtr[0] = true;
            let key = (cluster, sensor);
            let dst = if is_p { &mut mtr_p } else { &mut mtr_e };
            if !dst.iter().any(|(k, _)| *k == key) {
                dst.push((key, svc));
            }
            continue;
        }
        let Some(kind) = classify_temp(&pname) else { continue };
        if pname.contains("ACC MTR Temp") {
            hid_has_mtr[0] = true;
        } else if pname.starts_with("GPU MTR Temp") {
            hid_has_mtr[1] = true;
        }
        let cap = match kind {
            TempKind::Cpu => 6,
            TempKind::Gpu => 4,
            _ => 1,
        };
        if per[kind as usize] >= cap || list.len() == MAX_TEMPS {
            continue;
        }
        per[kind as usize] += 1;
        list.push((svc, kind));
    }
    mtr_e.sort_unstable_by_key(|(k, _)| *k);
    mtr_p.sort_unstable_by_key(|(k, _)| *k);
    HidTempSet { mtr_e, mtr_p, list, hid_has_mtr }
}

/// Map positional per-tier sensor presence flags (`true` = key/group available)
/// onto `(table_idx, logical_cpu)` pairs (`0..n_e`, `n_e..n_e+n_s`,
/// `n_e+n_s..ncores`). Unavailable nonterminal sensors stay omitted instead of
/// shifting subsequent cores onto earlier CPU slots.
pub(super) fn map_positional_core_sensors_3tier(
    e_present: &[bool],
    s_present: &[bool],
    p_present: &[bool],
    n_e: usize,
    n_s: usize,
    ncores: usize,
) -> [Vec<(usize, usize)>; 3] {
    let e_lim = n_e.min(ncores);
    let s_lim = n_s.min(ncores.saturating_sub(e_lim));
    let p_lim = ncores.saturating_sub(e_lim + s_lim);
    let e = e_present.iter().enumerate().take(e_lim).filter_map(|(i, &ok)| ok.then_some((i, i))).collect();
    let s = s_present.iter().enumerate().take(s_lim).filter_map(|(i, &ok)| ok.then_some((i, e_lim + i))).collect();
    let p = p_present.iter().enumerate().take(p_lim).filter_map(|(i, &ok)| ok.then_some((i, e_lim + s_lim + i))).collect();
    [e, s, p]
}

/// Map discovered E-core and P-core temperature sensors onto logical CPU indices
/// (`0..n_e` for efficiency cores, `n_e..ncores` for performance cores), matching
/// `c.N` ordering on Apple Silicon without ever assigning a P-core sensor to an
/// E-core slot or exceeding `ncores`.
pub(super) fn map_core_sensors(e_count: usize, p_count: usize, n_e: usize, ncores: usize) -> (Vec<usize>, Vec<usize>) {
    let e_lim = n_e.min(ncores);
    let p_lim = ncores.saturating_sub(e_lim);
    let e_cpus = (0..e_count.min(e_lim)).collect();
    let p_cpus = (0..p_count.min(p_lim)).map(|i| e_lim + i).collect();
    (e_cpus, p_cpus)
}

pub(super) const MAX_FANS: usize = 4;

/// A plausible SMC reading by key kind (T temperature, P power, V volts,
/// else amps): absent sensors read 0 or junk, power-gated Apple Silicon GPU
/// die diodes (`Tg0*`) read their ~9.2 C unpowered ADC floor, and some power
/// keys hold round placeholder values.
pub(super) fn smc_plausible(kind: u8, v: f64) -> bool {
    match kind {
        b'T' => v > 10.0 && v < 150.0,
        b'P' => v != 0.0 && v.abs() < 400.0 && !(v.abs() >= 100.0 && v == v.round()),
        b'V' => v != 0.0 && v.abs() <= 60.0,
        _ => v != 0.0 && v.abs() <= 40.0,
    }
}

/// Whether an SMC key in the `"gpu"` group measures a GPU die/core diode
/// (`Tg*`, `TVDG`, or Intel `TG*`) rather than a VRM/board sensor (`TC2*`).
/// Used both to retain idle power-gated GPU die diodes at init and to decide
/// whether `sensor_list` needs the IOHID `GPU Die` fallback.
pub(super) fn smc_is_gpu_die_key(group: &str, kb: [u8; 4]) -> bool {
    group == "gpu" && kb[0] == b'T' && (matches!(kb[1], b'g' | b'G') || kb == *b"TVDG")
}

/// Whether an SMC key discovered during `enumerate_smc` should be kept in
/// `smc_list`. Power-gated GPU die sensors (`Tg0*`, `TVDG`) can read `0.0` or
/// their ~9.2 C unpowered floor when the daemon starts with an idle GPU; keep
/// them so `sensor_list` (which still filters via `smc_plausible`) shows them
/// once the GPU wakes up.
pub(super) fn keep_smc_key_at_init(group: &str, kb: [u8; 4], v: f64) -> bool {
    smc_plausible(kb[0], v) || (smc_is_gpu_die_key(group, kb) && (0.0..150.0).contains(&v))
}

/// Mean of plausible SMC temperature readings (`smc_plausible(b'T', v)`).
/// Returns `None` when every sensor is absent or power-gated (e.g. ~9.2 C on
/// an idle Apple Silicon GPU) so callers fall back to IOHID.
pub(super) fn smc_temp_mean(values: impl IntoIterator<Item = f64>) -> Option<f64> {
    let (mut sum, mut n) = (0.0, 0u32);
    for v in values {
        if smc_plausible(b'T', v) {
            sum += v;
            n += 1;
        }
    }
    (n > 0).then(|| sum / f64::from(n))
}

/// A HID temperature worth keeping: NaN fails every comparison, so it is
/// tested the positive way.
pub(super) fn plausible_temp(v: f64) -> bool {
    v > 0.0 && v <= 150.0
}

/// SMC fan key F<n><suffix> (n < MAX_FANS, one digit).
pub(super) fn fan_key(n: usize, suffix: [u8; 2]) -> u32 {
    d::fourcc([b'F', b'0' + n as u8, suffix[0], suffix[1]])
}

pub(super) struct SmcKey {
    pub(super) key: u32,
    pub(super) info: [u32; 2],
    pub(super) group: &'static str,
    pub(super) label: String,
    pub(super) unit: &'static str,
    pub(super) kind: u8,
    pub(super) value: Option<f64>,
    pub(super) rail: bool,
}

/// Re-read the next `max` keys of `list` that are rails (or temperatures,
/// `rail` false), continuing round from `*cur`; one pass over the list at most.
pub(super) fn reread_smc(sm: &d::Smc, list: &mut [SmcKey], cur: &mut usize, rail: bool, max: usize) {
    let n = list.len();
    let (mut done, mut i) = (0, 0);
    while i < n && done < max {
        i += 1;
        *cur = (*cur + 1) % n;
        let k = &mut list[*cur];
        if k.rail != rail {
            continue;
        }
        k.value = sm.read_value(k.key, k.info);
        done += 1;
    }
}

pub(super) enum SmcScan {
    NotAsked,
    Running(std::sync::mpsc::Receiver<Vec<SmcKey>>),
    Done,
}

/// Every SMC temperature, power, voltage and current key worth showing.
/// Takes about 0.4 s (some two thousand keys at 0.2 ms).
pub(super) fn list_smc(sm: &d::Smc, chip: crate::sensors::SmcChip) -> Vec<SmcKey> {
    let mut found = Vec::new();
    for i in 0..sm.key_count().min(8192) {
        let Some(key) = sm.key_at(i) else { continue };
        let kb = key.to_be_bytes();
        let Some((group, what)) = crate::sensors::smc_describe_for(&kb, chip) else { continue };
        let Some(inf) = sm.key_info(key) else { continue };
        if !d::Smc::numeric_type(inf) {
            continue;
        }
        let Some(v) = sm.read_value(key, inf) else { continue };
        if !keep_smc_key_at_init(group, kb, v) {
            continue;
        }
        let unit = match kb[0] {
            b'T' => "C",
            b'P' => "W",
            b'V' => "V",
            _ => "A",
        };
        found.push((key, kb, inf, group, what, unit, kb[0], v));
    }
    // On M1-family SoCs, drop `+0` raw and `+2` unfiltered-peak shadow keys
    // whenever their `+1` calibrated diode sibling is present.
    if chip == crate::sensors::SmcChip::M1 {
        let present: std::collections::HashSet<[u8; 4]> = found.iter().map(|e| e.1).collect();
        found.retain(|e| crate::sensors::m1_triplet_calibrated_sibling(e.1).is_none_or(|cal| !present.contains(&cal)));
    }
    let desc: Vec<_> = found.iter().map(|e| (e.3, e.4, e.1)).collect();
    let labels = crate::sensors::format_smc_labels(&desc);
    found
        .into_iter()
        .zip(labels)
        .map(|((key, _, info, group, _, unit, kind, v), label)| SmcKey { key, info, group, label, unit, kind, value: Some(v), rail: kind != b'T' })
        .collect()
}

impl Mac {
    /// SMC power keys (as macmon reads them): PSTR = whole-system power (read
    /// every sample), PDBR (M1-M4) or PBwo (M5) = built-in display backlight
    /// (refreshed every ~5 s and held in between). Both are instantaneous watts.
    pub(super) fn init_smc(&mut self, reg: &mut Registry) {
        let Some(sm) = d::Smc::open() else { return };
        self.smc_sys = sm.key_info(d::fourcc(*b"PSTR"));
        for k in [*b"PDBR", *b"PBwo"] {
            if let Some(inf) = sm.key_info(d::fourcc(k)) {
                self.smc_disp_key = d::fourcc(k);
                self.smc_disp = Some(inf);
                break;
            }
        }
        // CPU temperature: on the M1 family the mean of the core sensors,
        // as iStat Menus shows it (TCMb runs a few degrees above); elsewhere
        // TCMb (the die mean), else a sample of the Tp*/Te* sensors.
        let numeric = |k: &[u8; 4]| sm.key_info(d::fourcc(*k)).filter(|&i| d::Smc::numeric_type(i)).map(|i| (d::fourcc(*k), i));
        // the first `max` of `keys` the SMC has
        let some = |keys: &[&[u8; 4]], max: usize| -> Vec<(u32, [u32; 2])> { keys.iter().filter_map(|k| numeric(k)).take(max).collect() };
        if crate::sensors::SmcChip::from_cpu(&self.cpu_name) == crate::sensors::SmcChip::M1 {
            // Separate E-core and P-core keys so E-cores map to `t.c.0..n_e`
            // and P-cores map to `t.c.n_e..ncores` (matching `c.N` ordering).
            let mut e_keys = Vec::new();
            let mut p_keys = Vec::new();
            for &(k, label) in &crate::sensors::M1_CORE_KEYS {
                let Some(entry) = numeric(k) else { continue };
                if label == "E-core" {
                    e_keys.push(entry);
                } else {
                    p_keys.push(entry);
                }
            }
            let map_cores = !self.hid_has_mtr[0] && self.core_temp_ids.is_empty();
            let (e_cpus, p_cpus) = if map_cores { map_core_sensors(e_keys.len(), p_keys.len(), self.n_e, self.ncores) } else { (Vec::new(), Vec::new()) };
            for (idx, (k, inf)) in e_keys.into_iter().enumerate() {
                let slot = e_cpus.get(idx).map(|&cpu| {
                    let s = self.core_temp_ids.len();
                    self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                    self.core_temp_last.push(None);
                    s
                });
                self.smc_cpu_temp.push((k, inf, slot));
            }
            for (idx, (k, inf)) in p_keys.into_iter().enumerate() {
                let slot = p_cpus.get(idx).map(|&cpu| {
                    let s = self.core_temp_ids.len();
                    self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                    self.core_temp_last.push(None);
                    s
                });
                self.smc_cpu_temp.push((k, inf, slot));
            }
        }
        if crate::sensors::SmcChip::from_cpu(&self.cpu_name) == crate::sensors::SmcChip::M6 && !self.hid_has_mtr[0] && self.core_temp_ids.is_empty() {
            let e_keys: Vec<_> = crate::sensors::M6_E_CORE_KEYS.iter().map(|k| numeric(k)).collect();
            let s_groups: Vec<Vec<_>> = crate::sensors::M6_S_CORE_KEY_GROUPS.iter().map(|grp| grp.iter().filter_map(|k| numeric(k)).collect()).collect();
            let p_keys: Vec<_> = crate::sensors::M6_P_CORE_KEYS.iter().map(|k| numeric(k)).collect();
            let e_present: Vec<bool> = e_keys.iter().map(Option::is_some).collect();
            let s_present: Vec<bool> = s_groups.iter().map(|g| !g.is_empty()).collect();
            let p_present: Vec<bool> = p_keys.iter().map(Option::is_some).collect();
            let [e_map, s_map, p_map] = map_positional_core_sensors_3tier(&e_present, &s_present, &p_present, self.n_e, self.n_s, self.ncores);
            for (idx, cpu) in e_map {
                let (k, inf) = e_keys[idx].expect("e_present checked");
                let slot = self.core_temp_ids.len();
                self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                self.core_temp_last.push(None);
                self.smc_core_temp.push((k, inf, slot));
            }
            for (idx, cpu) in s_map {
                let slot = self.core_temp_ids.len();
                self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                self.core_temp_last.push(None);
                for &(k, inf) in &s_groups[idx] {
                    self.smc_core_temp.push((k, inf, slot));
                }
            }
            for (idx, cpu) in p_map {
                let (k, inf) = p_keys[idx].expect("p_present checked");
                let slot = self.core_temp_ids.len();
                self.core_temp_ids.push(reg.add(&format!("t.c.{cpu}"), 1));
                self.core_temp_last.push(None);
                self.smc_core_temp.push((k, inf, slot));
            }
        }
        let tcmb = numeric(b"TCMb").or_else(|| numeric(b"TVDC"));
        if !self.smc_cpu_temp.is_empty() {
            // the M1 core sensors above
        } else if let Some((k, inf)) = tcmb {
            self.smc_cpu_temp.push((k, inf, None));
        } else {
            self.smc_cpu_temp = some(&[b"Tp01", b"Tp02", b"Tp05", b"Tp06", b"Tp09", b"Tp0A", b"Te00", b"Te01", b"Te02"], 6)
                .into_iter()
                .map(|(k, inf)| (k, inf, None))
                .collect();
        }
        self.smc_gpu_temp = some(&[b"Tg04", b"Tg05", b"Tg0C", b"Tg0D", b"Tg0f", b"Tg0j"], 4);
        if self.smc_gpu_temp.is_empty() {
            // M6+ virtual-die calibrated GPU sensor (matches TCMb/TVDC),
            // else raw M6+ GPU die diodes.
            if let Some(tvdg) = numeric(b"TVDG") {
                self.smc_gpu_temp.push(tvdg);
            } else {
                self.smc_gpu_temp = some(&[b"Tg01", b"Tg07", b"Tg09", b"Tg0a", b"Tg0b", b"Tg0c", b"Tg10", b"Tg1a"], 4);
            }
        }
        // kept open even without power keys: fans and the sensors panel use it
        self.smc = Some(sm);
    }

    /// Fans from the SMC: F<n>Ac (actual rpm), F<n>Tg (target rpm), F<n>Mx (limit).
    pub(super) fn init_fans(&mut self, reg: &mut Registry) {
        let Some(sm) = &self.smc else { return };
        let mut n = 0usize;
        if let Some(inf) = sm.key_info(d::fourcc(*b"FNum")) {
            n = sm.read_value(d::fourcc(*b"FNum"), inf).filter(|v| *v >= 0.0).map_or(0, |v| (v as usize).min(MAX_FANS));
        }
        for i in 0..n.min(MAX_FANS) {
            let key = fan_key(i, *b"Ac");
            let Some(inf) = sm.key_info(key) else { continue };
            if !d::Smc::numeric_type(inf) {
                continue;
            }
            let k = self.fan_ids.len();
            self.fan_info.push((key, inf));
            let tk = fan_key(i, *b"Tg");
            self.fan_tg_info.push(sm.key_info(tk).filter(|&ti| d::Smc::numeric_type(ti)).map(|ti| (tk, ti)));
            self.fan_ids.push(reg.add(&format!("fan.{k}"), 1));
            let mk = fan_key(i, *b"Mx");
            self.fan_max.push(sm.key_info(mk).and_then(|li| sm.read_value(mk, li)));
            self.fan_last.push(None);
            self.fan_tg_last.push(None);
        }
    }

    pub(super) fn read_fans(&mut self) {
        let Some(sm) = &self.smc else { return };
        for k in 0..self.fan_ids.len() {
            let (key, inf) = self.fan_info[k];
            self.fan_last[k] = sm.read_value(key, inf).filter(|x| (0.0..30000.0).contains(x));
            self.fan_tg_last[k] = self.fan_tg_info[k].and_then(|(tk, ti)| sm.read_value(tk, ti)).filter(|x| (0.0..30000.0).contains(x));
        }
    }

    /// Every AppleSmartBattery property, in one IOKit IPC (instead of one
    /// per property).
    pub(super) fn batt_props(&self) -> Option<Cf> {
        if self.batt == 0 {
            return None;
        }
        let mut raw_dict: CFTypeRef = std::ptr::null();
        // SAFETY: self.batt is a live io_object_t; raw_dict is a valid out-pointer (+1 on success).
        if unsafe { d::IORegistryEntryCreateCFProperties(self.batt, &mut raw_dict, std::ptr::null(), 0) } != 0 {
            return None;
        }
        Cf::new(raw_dict)
    }

    /// Charge % from the battery properties.
    pub(super) fn batt_pct(&self, dict: &Cf) -> Option<f64> {
        let bprop = |k: &Cf| d::dict_i64(dict.ptr(), k);
        match (bprop(&self.k.cur_cap), bprop(&self.k.max_cap)) {
            (Some(cur), Some(max)) if max > 0 => Some(100.0 * cur as f64 / max as f64),
            _ => None,
        }
    }

    /// AvgTimeToFull while charging, AvgTimeToEmpty on battery (not on
    /// `ext`ernal power); 65535 means "still calculating".
    pub(super) fn batt_minutes(&self, dict: &Cf, charging: bool, ext: bool) -> Option<f64> {
        let mins = if charging {
            d::dict_i64(dict.ptr(), &self.bk.to_full)
        } else if !ext {
            d::dict_i64(dict.ptr(), &self.bk.to_empty)
        } else {
            None
        };
        mins.filter(|&t| t > 0 && t < 65535).map(|t| t as f64)
    }

    /// Read battery %, AC status, battery watts, and adapter input watts on
    /// the 10 s slow tick via targeted `IORegistryEntryCreateCFProperty` calls
    /// (~37 us vs ~264 us for copying the full `AppleSmartBattery` property tree).
    pub(super) fn read_battery_slow(&mut self, reg: &mut Registry) {
        if self.batt == 0 {
            return;
        }
        if self.has_batt {
            let prop_i64 = |k: &Cf| d::io_property(self.batt, k).and_then(|p| d::to_i64(p.ptr()));
            self.batt_pct_last = match (prop_i64(&self.k.cur_cap), prop_i64(&self.k.max_cap)) {
                (Some(cur), Some(max)) if max > 0 => Some(100.0 * cur as f64 / max as f64),
                _ => None,
            };
            self.ac_last = prop_i64(&self.k.ext);
            let ext = self.ac_last.unwrap_or(0) != 0;
            let charging = prop_i64(&self.bk.charging).unwrap_or(0) != 0;
            let mins = if charging {
                prop_i64(&self.bk.to_full)
            } else if !ext {
                prop_i64(&self.bk.to_empty)
            } else {
                None
            };
            self.batt_min_last = mins.filter(|&t| t > 0 && t < 65535).map(|t| t as f64);
            if self.batt_min_last.is_some() && self.batt_min_id.is_none() {
                self.batt_min_id = Some(reg.add("batt.min", 1));
            }
            self.batt_w_last = match (prop_i64(&self.bk.voltage), prop_i64(&self.bk.amperage)) {
                (Some(v), Some(a)) => Some(v as f64 * a as f64 / 1e6),
                _ => None,
            };
        }
        if self.p_in_id.is_some() {
            if let Some(t) = d::io_property(self.batt, &self.k.telemetry) {
                self.p_in_last = telemetry_watts(d::dict_i64(t.ptr(), &self.k.power_in));
                if !self.has_batt {
                    self.psu_loss_last = telemetry_uwh_watts(d::dict_i64(t.ptr(), &self.k.eff_loss));
                }
            } else {
                self.p_in_last = None;
            }
        }
    }

    pub(super) fn battery(&self, s: &Sample) -> Option<crate::sensors::Battery> {
        if !self.has_batt {
            return None;
        }
        let dict = self.batt_props()?;
        let bprop = |k: &Cf| d::dict_i64(dict.ptr(), k);
        let mut b = crate::sensors::Battery { pct: self.batt_pct(&dict), ..Default::default() };
        let f = |v: Option<i64>| v.map(|y| y as f64);
        b.cycles = f(bprop(&self.bk.cycles));
        b.design_cycles = f(bprop(&self.bk.design_cycles));
        b.volts = bprop(&self.bk.voltage).map(|v| v as f64 / 1000.0);
        b.amps = bprop(&self.bk.amperage).map(|a| a as f64 / 1000.0);
        if let (Some(v), Some(a)) = (b.volts, b.amps) {
            b.watts = Some(v * a);
        }
        let ext = bprop(&self.k.ext).unwrap_or(0) != 0;
        let charging = bprop(&self.bk.charging).unwrap_or(0) != 0;
        let full = bprop(&self.bk.full).unwrap_or(0) != 0;
        b.state = if charging {
            "charging"
        } else if full {
            "full"
        } else if ext {
            "on AC, not charging"
        } else {
            "discharging"
        };
        b.minutes = self.batt_minutes(&dict, charging, ext);
        // dict_i64 is None unless BatteryData / AdapterDetails are dictionaries
        let dd = d::dict_get(dict.ptr(), &self.bk.data);
        let design = d::dict_i64(dd, &self.bk.design_cap);
        let raw = d::dict_i64(dd, &self.bk.raw_max).or_else(|| d::dict_i64(dd, &self.bk.nominal));
        b.design_mah = f(design);
        b.full_mah = f(raw);
        if let (Some(de), Some(r)) = (design, raw)
            && de > 0
        {
            b.health = Some(100.0 * r as f64 / de as f64);
        }
        if ext {
            b.adapter_w = f(d::dict_i64(d::dict_get(dict.ptr(), &self.bk.adapter), &self.bk.watts));
        }
        // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        if let Some(t) = bprop(&self.bk.temp) {
            b.temp = Some(t as f64 / 100.0);
        } else if s.get(self.id.t[3]) != crate::series::MISSING {
            b.temp = Some(s.get(self.id.t[3]) as f64);
        }
        Some(b)
    }

    /// List the sensors panel's SMC keys on a thread with a connection of its
    /// own, as that takes far longer than a sample may: the panel has them
    /// from its next refresh.
    pub(super) fn enumerate_smc(&mut self) {
        match &self.smc_scan {
            SmcScan::NotAsked if self.smc.is_some() => {
                let chip = crate::sensors::SmcChip::from_cpu(&self.cpu_name);
                let (tx, rx) = std::sync::mpsc::channel();
                let run = move || drop(tx.send(d::Smc::open().map(|sm| list_smc(&sm, chip)).unwrap_or_default()));
                if std::thread::Builder::new().name("smc-keys".into()).spawn(run).is_ok() {
                    self.smc_scan = SmcScan::Running(rx);
                }
            }
            SmcScan::Running(rx) => match rx.try_recv() {
                Ok(list) => {
                    self.smc_list = list;
                    self.smc_temps_ns = mono_ns();
                    self.smc_scan = SmcScan::Done;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(_) => self.smc_scan = SmcScan::Done,
            },
            _ => {}
        }
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`). SMC
    /// reads cost about 90 us each and there are hundreds of keys, so each
    /// refresh (at most every 4 s, however many clients ask) re-reads a
    /// slice of them in turn: 40 temperatures and 8 rails, about 4 ms.
    pub fn sensor_list(&mut self, _reg: &Registry, s: &Sample, out: &mut String) {
        use crate::sensors::write_row;
        self.enumerate_smc();
        let now = mono_ns();
        if now.saturating_sub(self.smc_temps_ns) >= 4 * SEC {
            self.smc_temps_ns = now;
            if let Some(sm) = &self.smc {
                // temperatures from one cursor, rails from the other
                reread_smc(sm, &mut self.smc_list, &mut self.smc_tcur, false, 40);
                reread_smc(sm, &mut self.smc_list, &mut self.smc_rcur, true, 8);
            }
        }
        // no max: the SMC publishes no temperature limit (no Tjmax key on
        // Apple Silicon; an Intel Mac's is in an MSR that needs root)
        let mut have_smc_gpu_die = false;
        for k in &self.smc_list {
            let v = k.value.filter(|x| smc_plausible(k.kind, *x));
            if smc_is_gpu_die_key(k.group, k.key.to_be_bytes()) && v.is_some() {
                have_smc_gpu_die = true;
            }
            write_row(out, k.group, &k.label, k.unit, v, None);
        }
        // When Apple Silicon GPU SMC diodes (`Tg0*`, `TVDG`) are power-gated at
        // idle (~0–9.2 C), surface the IOHID GPU fallback temperature even if
        // GPU VRM sensors (`TC2*`) are reading normally.
        if !have_smc_gpu_die && let Some(t) = self.temp_last[1] {
            write_row(out, "gpu", "GPU Die", "C", Some(t), None);
        }
        if !self.has_batt
            && let Some(loss) = self.psu_loss_last
        {
            write_row(out, "power", "Internal PSU Loss", "W", Some(loss), None);
        }
        if let Some(mode) = d::read_power_mode(!self.has_batt || self.ac_last.unwrap_or(1) != 0) {
            crate::sensors::write_text(out, "power", "Power Mode", mode);
        }
        for k in 0..self.fan_ids.len() {
            write_row(out, "fans", &format!("Fan {}", k + 1), "rpm", self.fan_last[k], self.fan_max[k]);
            if let Some(tg) = self.fan_tg_last[k] {
                write_row(out, "fans", &format!("Fan {} Target", k + 1), "rpm", Some(tg), self.fan_max[k]);
            }
        }
        if let Some(b) = self.battery(s) {
            b.write(out);
        }
        for (name, pct) in &self.bt_batts {
            write_row(out, "battery", name, "%", Some(*pct), None);
        }
        self.storage_health.write_sensors(out);
    }

    /// SMC system and display power; true when p.sys came from PSTR.
    /// `PSTR` is read every sample; `PDBR`/`PBwo` (display backlight) is
    /// refreshed every ~5 s and held in between.
    pub(super) fn sample_smc(&mut self, s: &mut Sample, now_ns: u64) -> bool {
        let Some(sm) = &self.smc else { return false };
        let mut sys = false;
        if let Some(inf) = self.smc_sys
            && let Some(w) = sm.read_float(d::fourcc(*b"PSTR"), inf)
            && w > 0.0
        {
            s.set_f(self.id.p_sys, 10, desktop_wall_watts(w as f64, self.has_batt, self.psu_loss_last));
            sys = true;
        }
        if let Some(inf) = self.smc_disp {
            let key = self.smc_disp_key;
            if let Some(w) = refresh_held(&mut self.p_disp_ns, &mut self.p_disp_last, now_ns, DISP_EVERY_NS, || sm.read_float(key, inf).filter(|&w| w >= 0.0)) {
                s.set_f(self.id.p_disp, 10, w as f64);
            }
        }
        sys
    }

    /// Thermal pressure via `notify_check` (~20 ns shared-memory poll); only
    /// makes the `notify_get_state` Mach IPC on first sample or when the
    /// kernel posts a change.
    pub(super) fn sample_thermal(&mut self, s: &mut Sample) {
        let Some(tok) = self.thermal_token else { return };
        let mut changed: c_int = 0;
        // SAFETY: tok came from notify_register_check; changed is a valid out-pointer.
        let check_rc = unsafe { d::notify_check(tok, &mut changed) };
        if let Some(v) = update_thermal_cache(&mut self.thermal_last, check_rc, changed, || {
            let mut st = 0u64;
            // SAFETY: tok came from notify_register_check; st is a valid out-pointer.
            (unsafe { d::notify_get_state(tok, &mut st) } == 0).then_some(st)
        }) {
            s.set(self.id.thermal, v);
        }
    }

    /// Unified memory the GPU has in use / has allocated (bytes -> MiB).
    pub(super) fn sample_gpu_mem(&mut self, s: &mut Sample, now_ns: u64) {
        if self.agx == 0 {
            return;
        }
        let agx = self.agx;
        let (k_perf, k_gin, k_galloc) = (&self.k_perf, &self.k_gin, &self.k_galloc);
        if let Some([used, alloc]) =
            refresh_held(&mut self.gmem_ns, &mut self.gmem_last, now_ns, GMEM_EVERY_NS, || read_gpu_mem_keys(agx, k_perf, k_gin, k_galloc))
        {
            s.set(self.id.gmem, used >> 20);
            s.set(self.id.gmemt, alloc >> 20);
        }
    }

    /// Discover generic `IOAccelerator` GPUs on Intel Macs and eGPUs (called
    /// only when Apple Silicon `IOReport` and `AGXAccelerator` are absent).
    pub(super) fn init_ioacc_gpus(&mut self, reg: &mut Registry) {
        let mut iter: io_object_t = 0;
        // SAFETY: literal class name; matching dictionary consumed; iter is a valid out-pointer.
        if unsafe { d::IOServiceGetMatchingServices(0, d::IOServiceMatching(c"IOAccelerator".as_ptr()), &mut iter) } != 0 {
            return;
        }
        let k_model = d::cfstr("model");
        let k_class = d::cfstr("IOClass");
        let k_vram_mb = d::cfstr("VRAM,totalMB");
        let k_vram_sz = d::cfstr("VRAM,totalsize");
        let search_prop = |obj: io_object_t, key: &Cf| -> Option<Cf> {
            // SAFETY: obj is live; plane literal; key is a CFString; options 3 = recursive + parents.
            Cf::new(unsafe { d::IORegistryEntrySearchCFProperty(obj, c"IOService".as_ptr(), key.ptr(), std::ptr::null(), 3) })
        };
        let search_int = |obj: io_object_t, key: &Cf| -> Option<i64> {
            let p = search_prop(obj, key)?;
            d::to_i64(p.ptr()).or_else(|| d::data_bytes(p.ptr()).and_then(|b| decode_le_int(&b)))
        };
        loop {
            let obj = d::IOIteratorNext(iter);
            if obj == 0 {
                break;
            }
            if self.ioacc_gpus.len() >= MAX_IOACC_GPUS {
                d::IOObjectRelease(obj);
                continue;
            }
            // Only keep accelerators that actually expose PerformanceStatistics.
            let has_perf = d::io_property(obj, &self.k_perf).is_some_and(|p| d::type_of(p.ptr()) == d::CFDictionaryGetTypeID());
            if !has_perf {
                d::IOObjectRelease(obj);
                continue;
            }
            let io_class = d::io_property(obj, &k_class).map(|p| d::to_string(p.ptr())).unwrap_or_default();
            let model_prop = search_prop(obj, &k_model);
            let model_str = model_prop.as_ref().map(|p| d::to_string(p.ptr()));
            let model_data = model_prop.as_ref().and_then(|p| d::data_bytes(p.ptr()));
            let name = decode_ioacc_name(model_str.as_deref(), model_data.as_deref(), &io_class);
            let vendor = classify_ioacc_vendor(&name, &io_class);
            let vram_total_mb = search_int(obj, &k_vram_mb);
            let vram_total_bytes = search_int(obj, &k_vram_sz);
            let idx = self.ioacc_gpus.len();
            let ids = [reg.add(&format!("g{idx}.u"), 1), reg.add(&format!("g{idx}.mem"), 1), reg.add(&format!("g{idx}.memt"), 1)];
            self.ioacc_gpus.push(IoAccGpu { obj, name, vendor, ids, vram_total_mb, vram_total_bytes });
        }
        d::IOObjectRelease(iter);
    }

    /// Sample generic `IOAccelerator` `PerformanceStatistics` (Intel Mac / eGPU).
    pub(super) fn sample_ioacc_gpus(&self, s: &mut Sample) {
        for g in &self.ioacc_gpus {
            let Some(ps) = d::io_property(g.obj, &self.k_perf) else { continue };
            let Some(st) = parse_ioacc_dict(ps.ptr(), g.vram_total_mb, g.vram_total_bytes) else { continue };
            if let Some(u) = st.util_pct {
                s.set(g.ids[0], u);
            }
            if let Some(m) = st.mem_used_mib {
                s.set(g.ids[1], m);
            }
            if let Some(t) = st.mem_total_mib {
                s.set(g.ids[2], t);
            }
        }
    }

    pub(super) fn sample_battery(&self, s: &mut Sample, sys_from_smc: bool) {
        if self.batt == 0 || sys_from_smc {
            return;
        }
        if let Some(t) = d::io_property(self.batt, &self.k.telemetry) {
            let wall = (!self.has_batt).then(|| telemetry_uwh_watts(d::dict_i64(t.ptr(), &self.k.wall_est))).flatten();
            let sys_load = d::dict_i64(t.ptr(), &self.k.sys_load).filter(|&mw| mw > 0).map(|mw| mw as f64 / 1000.0);
            if let Some(w) = wall.or(sys_load) {
                s.set_f(self.id.p_sys, 10, w);
            }
        }
    }

    pub(super) fn read_corewlan_wifi(&mut self) -> Option<(crate::macos_helper::WifiInfo, i32)> {
        if !self.cw_tried {
            self.cw_tried = true;
            self.cw = d::CoreWlan::load();
        }
        let phy = self.cw?.read_phy()?;
        let ch_num = if phy.power_on && phy.associated && phy.channel_num > 0 { phy.channel_num as i32 } else { 0 };
        let w = parse_corewlan_phy(phy, self.wifi.latest_cca(ch_num))?;
        Some((w, ch_num))
    }

    pub(super) fn read_wifi_slow(&mut self, reg: &mut Registry) {
        // Try unprivileged CoreWLAN + IOReport CCA first so `macos-helper`
        // does not spawn `/usr/bin/wdutil info` every 10 s when unprivileged
        // Wi-Fi telemetry is already complete.
        let (cw_w, cw_ch) = match self.read_corewlan_wifi() {
            Some((w, ch)) => (Some(w), ch),
            None => (None, 0),
        };
        let cw_complete = cw_w.as_ref().is_some_and(|w| w.rssi.is_some() && w.noise.is_some() && w.tx_rate.is_some() && !w.channel.is_empty());
        let need_helper_wifi = !cw_complete || (cw_ch > 0 && self.wifi.cca_unavailable());
        self.wifi.set_need_wifi(need_helper_wifi);
        self.wifi.set_cca_channel(cw_ch);
        let helper_w = self.wifi.latest();
        let Some(w) = resolve_wifi(helper_w.as_ref(), cw_w.as_ref()) else {
            self.wifi_last = [None; 3];
            self.wifi_cca_last = None;
            self.wifi_channel.clear();
            return;
        };
        if self.wifi_ids.is_none() {
            self.wifi_ids = Some([reg.add("wifi.rssi", 1), reg.add("wifi.noise", 1), reg.add("wifi.rate", 10)]);
        }
        self.wifi_last = [w.rssi.map(f64::from), w.noise.map(f64::from), w.tx_rate];
        self.wifi_cca_last = w.cca.filter(|&c| (0..=100).contains(&c)).map(f64::from);
        if self.wifi_cca_last.is_some() && self.wifi_cca_id.is_none() {
            self.wifi_cca_id = Some(reg.add("wifi.cca", 1));
        }
        self.wifi_channel = w.channel;
    }

    pub(super) fn read_temps(&mut self) {
        self.core_temp_last.fill(None);
        // On M1/M1 Pro, IOHID only exposes PMIC `PMU tdie*`/`PMU TP*g` (~32-53 C);
        // read real AppleSMC CPU/GPU die keys first whenever IOHID lacks MTR
        // sensors, so we skip the redundant HID IPCs whose values would be
        // immediately overwritten (falling back to HID when SMC is absent or
        // power-gated, e.g. M1 Pro `Tg0*` reading ~9.2 C on an idle GPU).
        let mut smc_cpu_ok = false;
        let mut smc_gpu_ok = false;
        if let Some(sm) = &self.smc {
            if !self.hid_has_mtr[0] && !self.smc_cpu_temp.is_empty() {
                let (mut sum, mut n) = (0.0, 0u32);
                for &(k, inf, slot) in &self.smc_cpu_temp {
                    if let Some(v) = sm.read_value(k, inf).filter(|&x| smc_plausible(b'T', x)) {
                        sum += v;
                        n += 1;
                        if let Some(slot) = slot
                            && let Some(dst) = self.core_temp_last.get_mut(slot)
                        {
                            *dst = Some(v);
                        }
                    }
                }
                if n > 0 {
                    self.temp_last[0] = Some(sum / n as f64);
                    smc_cpu_ok = true;
                } else if self.temps.is_none() {
                    self.temp_last[0] = None;
                }
            }
            if !self.hid_has_mtr[0] && !self.smc_core_temp.is_empty() {
                for &(k, inf, slot) in &self.smc_core_temp {
                    if let Some(v) = sm.read_value(k, inf).filter(|&x| smc_plausible(b'T', x))
                        && let Some(dst) = self.core_temp_last.get_mut(slot)
                    {
                        *dst = Some(dst.map_or(v, |prev| prev.max(v)));
                    }
                }
            }
            if !self.hid_has_mtr[1] && !self.smc_gpu_temp.is_empty() {
                if let Some(mean) = smc_temp_mean(self.smc_gpu_temp.iter().filter_map(|&(k, inf)| sm.read_value(k, inf))) {
                    self.temp_last[1] = Some(mean);
                    smc_gpu_ok = true;
                } else if self.temps.is_none() {
                    self.temp_last[1] = None;
                }
            }
        }
        if let Some(t) = &self.temps {
            let mut sum = [0f64; 4];
            let mut max = [-1000f64; 4];
            let mut cnt = [0u32; 4];
            let read_hid = |svc: CFTypeRef| -> Option<f64> {
                // SAFETY: svc is a service client kept alive by t._services; result is +1.
                let ev = Cf::new(unsafe { (t.h.service_copy_event)(svc, 15, 0, 0) })?;
                // SAFETY: ev is a temperature event (type 15); field 15 << 16 is its level.
                let v = unsafe { (t.h.event_get_float_value)(ev.ptr(), 15 << 16) };
                plausible_temp(v).then_some(v)
            };
            for &(svc, kind) in &t.list {
                if (kind == TempKind::Cpu && smc_cpu_ok) || (kind == TempKind::Gpu && smc_gpu_ok) {
                    continue;
                }
                let Some(v) = read_hid(svc) else { continue };
                let k = kind as usize;
                sum[k] += v;
                cnt[k] += 1;
                max[k] = max[k].max(v);
            }
            if !smc_cpu_ok {
                for &(svc, slot) in &t.mtr_cores {
                    let Some(v) = read_hid(svc) else { continue };
                    if let Some(dst) = self.core_temp_last.get_mut(slot) {
                        *dst = Some(v);
                    }
                    sum[0] += v;
                    cnt[0] += 1;
                    max[0] = max[0].max(v);
                }
            }
            for k in 0..4 {
                if (k == 0 && smc_cpu_ok) || (k == 1 && smc_gpu_ok) {
                    continue;
                }
                // CPU: hottest die sensor on MTR hosts; others: average
                self.temp_last[k] = match cnt[k] {
                    0 => None,
                    _ if k == 0 => Some(max[k]),
                    c => Some(sum[k] / c as f64),
                };
            }
        }
    }
}

/// Refresh a cached sensor reading every `every_ns` (or on first read when
/// `last_ns == 0`), holding the previous value in between and clearing to
/// `None` when a refresh fails.
pub(super) fn refresh_held<T: Copy>(last_ns: &mut u64, last: &mut Option<T>, now_ns: u64, every_ns: u64, read: impl FnOnce() -> Option<T>) -> Option<T> {
    if *last_ns == 0 || now_ns.saturating_sub(*last_ns) >= every_ns {
        *last_ns = now_ns;
        *last = read();
    }
    *last
}

/// Update cached thermal pressure using the `notify_check` result; only
/// queries `get_state` on first sample, when `notify_check` fails, or when
/// the kernel signals a change.
pub(super) fn update_thermal_cache(last: &mut Option<i64>, check_rc: c_int, changed: c_int, get_state: impl FnOnce() -> Option<u64>) -> Option<i64> {
    if last.is_none() || check_rc != 0 || changed != 0 {
        *last = get_state().map(|st| st.min(100) as i64);
    }
    *last
}

/// GPU memory in use and allocated (bytes), from one registry copy.
pub(super) fn read_gpu_mem_keys(agx: io_object_t, k_perf: &Cf, k_gin: &Cf, k_galloc: &Cf) -> Option<[i64; 2]> {
    let ps = d::io_property(agx, k_perf)?;
    let (used, alloc) = (d::dict_i64(ps.ptr(), k_gin)?, d::dict_i64(ps.ptr(), k_galloc)?);
    (used >= 0 && alloc > 0).then_some([used, alloc])
}

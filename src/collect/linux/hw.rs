use super::*;

/// A per-second rate in hundredths: whole numbers to two digits, as the
/// other rates are, and slow ones (an error a minute) not rounded away.
pub(super) fn slow_rate(delta: u64, dt: f64) -> f64 {
    let v = delta as f64 / dt;
    if v < 10.0 { v } else { parse::sig(v, 2) }
}

pub(super) struct TempState {
    pub(super) name: String,
    /// the temp1_input it was opened from; a device that comes back under a
    /// new hwmonN is reopened at its new path
    pub(super) path: String,
    pub(super) file: std::sync::Arc<File>,
    pub(super) id: u32,
    /// the last reading, None after a failed read
    pub(super) last: Option<i64>,
    /// not read yet (drive sensors are read at once, then every 10 s)
    pub(super) fresh: bool,
    /// a spinning disk: when it was read and its request count then
    pub(super) spins: bool,
    pub(super) read_ns: u64,
    pub(super) io: Option<u64>,
}

/// Whether the sensor at `input` is drivetemp's for a disk with platters.
pub(super) fn spins(name: &str, input: &str) -> bool {
    let chip = Path::new(input).parent().and_then(|d| sys::read_small(d.join("name")));
    chip.as_deref() == Some("drivetemp") && sys::read_small(format!("/sys/block/{name}/queue/rotational")).as_deref() != Some("0")
}

/// Bring the temperature list in line with what hwmon offers now: entries
/// whose device is gone (or moved to another hwmonN) are dropped, new and
/// returned devices are opened. Series ids are kept by name in the registry.
/// False when some did not fit.
pub(super) fn sync_temps(temps: &mut Vec<TempState>, reg: &mut Registry, sources: &[(String, String)]) -> bool {
    temps.retain(|t| sources.iter().any(|(n, p)| *n == t.name && *p == t.path) && Path::new(&t.path).exists());
    for (name, path) in sources {
        if temps.iter().any(|t| t.name == *name) {
            continue;
        }
        if temps.len() == MAX_TEMPS {
            return false;
        }
        let Some(file) = open(path) else { continue };
        let id = reg.add(&format!("t.{name}"), 1);
        temps.push(TempState {
            name: name.clone(),
            path: path.clone(),
            file: std::sync::Arc::new(file),
            id,
            last: None,
            fresh: true,
            spins: spins(name, path),
            read_ns: 0,
            io: None,
        });
    }
    true
}

/// Whether the hwmon tree at `root` changed since `last` (then updated):
/// a chip came, went or was re-created. Always true at the first call.
pub(super) fn hwmon_changed(last: &mut Option<Vec<(String, u64)>>, root: &str) -> bool {
    let sig = sensors::hwmon_sig(root);
    let changed = last.as_ref() != Some(&sig);
    *last = Some(sig);
    changed
}

/// Read fast CPU temperatures synchronously and collect due slow drive
/// temperatures (respecting spinning-disk standby gating) for the background
/// slow-device poller. Returns `(due_temps, idle_spin_paths)`.
pub(super) fn sample_temps_async(
    temps: &mut [TempState],
    slow_tick: bool,
    now_ns: u64,
    ios: impl Fn(&str) -> Option<u64>,
    s: &mut Sample,
) -> (Vec<slow_poller::SlowTempReq>, Vec<String>) {
    let mut due_slow = Vec::new();
    let mut idle_spins = Vec::new();
    for t in temps {
        if t.name.starts_with("cpu") {
            t.last = read_temp(&t.file);
            t.fresh = false;
        } else {
            let mut due = slow_tick || t.fresh;
            if t.spins && due {
                let io = ios(&t.name);
                if !t.fresh && io.is_some() && io == t.io && now_ns.saturating_sub(t.read_ns) < IDLE_DRIVE_NS {
                    due = false;
                    idle_spins.push(t.path.clone());
                } else {
                    (t.io, t.read_ns) = (io, now_ns);
                }
            }
            if due {
                t.fresh = false;
                due_slow.push(slow_poller::SlowTempReq { path: t.path.clone(), file: std::sync::Arc::clone(&t.file) });
            }
        }
        if let Some(v) = t.last {
            s.set(t.id, v);
        }
    }
    (due_slow, idle_spins)
}

/// Read the temperatures due this sample synchronously (used by unit tests).
#[cfg(test)]
pub(super) fn sample_temps(temps: &mut [TempState], slow_tick: bool, now_ns: u64, ios: impl Fn(&str) -> Option<u64>, s: &mut Sample) {
    for t in temps {
        let mut due = slow_tick || t.fresh || t.name.starts_with("cpu");
        if t.spins && due {
            let io = ios(&t.name);
            if !t.fresh && io.is_some() && io == t.io && now_ns.saturating_sub(t.read_ns) < IDLE_DRIVE_NS {
                due = false;
            } else {
                (t.io, t.read_ns) = (io, now_ns);
            }
        }
        if due {
            t.last = read_temp(&t.file);
            t.fresh = false;
        }
        if let Some(v) = t.last {
            s.set(t.id, v);
        }
    }
}

pub(super) struct AmdState {
    /// the N of its `aN` series, and its PCI address
    pub(super) idx: usize,
    pub(super) pci: String,
    pub(super) apu: bool,
    pub(super) busy: Option<File>,
    pub(super) vram: Option<File>,
    pub(super) vram_last: Option<i64>,
    pub(super) gtt: Option<File>,
    pub(super) gtt_last: Option<i64>,
    pub(super) power: Option<File>,
    pub(super) metrics: Option<File>,
    pub(super) temp: Option<File>,
    pub(super) vram_total: u64,
    pub(super) gtt_total: u64,
    /// u vram vramt gtt gttt pw cpu soc gfx t
    pub(super) ids: [u32; 10],
}

/// The number of the GPU at PCI address `id` among those seen in this run.
pub(super) fn gpu_index(known: &mut Vec<String>, id: &str) -> usize {
    known.iter().position(|k| k == id).unwrap_or_else(|| {
        known.push(id.to_string());
        known.len() - 1
    })
}

/// The PCI address of a DRM card, or the card's name without one.
pub(super) fn card_pci(drm_root: &Path, card: &str) -> String {
    std::fs::read_link(drm_root.join(card).join("device")).ok().and_then(|t| Some(t.file_name()?.to_str()?.to_string())).unwrap_or_else(|| card.to_string())
}

/// The GPUs under /sys/class/drm (`cardN`, not the connectors) with their
/// inodes, by number: a driver reload or a reset makes new ones.
pub(super) fn drm_cards(root: &str) -> Vec<(String, u64)> {
    let mut v = sensors::hwmon_sig(root);
    v.retain(|(n, _)| n.strip_prefix("card").is_some_and(|r| !r.is_empty() && r.bytes().all(|c| c.is_ascii_digit())));
    v.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
    v
}

pub(super) struct IntelGpuState {
    /// the N of its `iN` series, and its PCI address
    pub(super) idx: usize,
    pub(super) pci: String,
    pub(super) discrete: bool,
    pub(super) busy: Option<File>,
    pub(super) idle_ms: Option<File>,
    pub(super) idle_prev: Option<u64>,
    pub(super) freq_mhz: Option<File>,
    pub(super) vram_total: u64,
    pub(super) vram_used: Option<File>,
    pub(super) vram_avail: Option<File>,
    pub(super) power_uw: Option<File>,
    pub(super) energy_uj: Option<File>,
    pub(super) energy_prev: Option<u64>,
    pub(super) power_limit_uw: Option<File>,
    pub(super) temp: Option<File>,
    pub(super) id_u: Option<u32>,
    pub(super) id_mem: Option<u32>,
    pub(super) id_memt: Option<u32>,
    pub(super) id_pw: Option<u32>,
    pub(super) id_pl: Option<u32>,
    pub(super) id_t: Option<u32>,
    pub(super) id_sm: Option<u32>,
}

pub(super) fn open_intel_gpu(p: &parse::IntelGpuPaths, idx: usize, reg: &mut Registry) -> Option<IntelGpuState> {
    let busy = p.busy.as_deref().and_then(open);
    let idle_ms = p.idle_ms.as_deref().and_then(open);
    let freq_mhz = p.freq_mhz.as_deref().and_then(open);
    let vram_used = p.vram_used.as_deref().and_then(open);
    let vram_avail = p.vram_avail.as_deref().and_then(open);
    let power_uw = p.power_uw.as_deref().and_then(open);
    let energy_uj = p.energy_uj.as_deref().and_then(open);
    let power_limit_uw = p.power_limit_uw.as_deref().and_then(open);
    let temp = p.temp.as_deref().and_then(open);
    let any = busy.is_some() || idle_ms.is_some() || freq_mhz.is_some() || p.vram_total > 0 || power_uw.is_some() || energy_uj.is_some() || temp.is_some();
    if !any {
        return None;
    }
    let id_u = (busy.is_some() || idle_ms.is_some()).then(|| reg.add(&format!("i{idx}.u"), 1));
    let id_mem = (vram_used.is_some() || (vram_avail.is_some() && p.vram_total > 0)).then(|| reg.add(&format!("i{idx}.mem"), 1));
    let id_memt = (p.vram_total > 0).then(|| reg.add(&format!("i{idx}.memt"), 1));
    let id_pw = (power_uw.is_some() || energy_uj.is_some()).then(|| reg.add(&format!("i{idx}.pw"), 10));
    let id_pl = power_limit_uw.is_some().then(|| reg.add(&format!("i{idx}.pl"), 1));
    let id_t = temp.is_some().then(|| reg.add(&format!("i{idx}.t"), 1));
    let id_sm = freq_mhz.is_some().then(|| reg.add(&format!("i{idx}.sm"), 1));
    Some(IntelGpuState {
        idx,
        pci: String::new(),
        discrete: p.discrete,
        busy,
        idle_ms,
        idle_prev: None,
        freq_mhz,
        vram_total: p.vram_total,
        vram_used,
        vram_avail,
        power_uw,
        energy_uj,
        energy_prev: None,
        power_limit_uw,
        temp,
        id_u,
        id_mem,
        id_memt,
        id_pw,
        id_pl,
        id_t,
        id_sm,
    })
}

pub(super) fn sample_intel_gpu(g: &mut IntelGpuState, s: &mut Sample, dt: f64) {
    if let Some(id) = g.id_u {
        if let Some(v) = g.busy.as_ref().and_then(read_u64) {
            s.set(id, v.min(100) as i64);
            g.idle_prev = None;
        } else if let Some(cur) = g.idle_ms.as_ref().and_then(read_u64) {
            if let Some(prev) = g.idle_prev
                && let Some(pct) = parse::intel_active_pct(prev, cur, dt)
            {
                s.set(id, pct.round() as i64);
            }
            g.idle_prev = Some(cur);
        } else {
            g.idle_prev = None;
        }
    }
    if let Some(id) = g.id_memt {
        s.set(id, (g.vram_total >> 20) as i64);
    }
    if let Some(id) = g.id_mem {
        if let Some(v) = g.vram_used.as_ref().and_then(read_u64) {
            s.set(id, (v >> 20) as i64);
        } else if let Some(avail) = g.vram_avail.as_ref().and_then(read_u64) {
            s.set(id, (g.vram_total.saturating_sub(avail) >> 20) as i64);
        }
    }
    if let Some(id) = g.id_pw {
        if let Some(v) = g.power_uw.as_ref().and_then(read_u64) {
            s.set_f(id, 10, v as f64 / 1e6);
            g.energy_prev = None;
        } else if let Some(cur) = g.energy_uj.as_ref().and_then(read_u64) {
            if let Some(prev) = g.energy_prev
                && let Some(w) = parse::intel_energy_watts(prev, cur, dt)
            {
                s.set_f(id, 10, w);
            }
            g.energy_prev = Some(cur);
        } else {
            g.energy_prev = None;
        }
    }
    if let (Some(id), Some(v)) = (g.id_pl, g.power_limit_uw.as_ref().and_then(read_u64)) {
        s.set_f(id, 1, v as f64 / 1e6);
    }
    if let (Some(id), Some(v)) = (g.id_t, g.temp.as_ref().and_then(read_temp)) {
        s.set(id, v);
    }
    if let (Some(id), Some(v)) = (g.id_sm, g.freq_mhz.as_ref().and_then(read_u64)) {
        s.set(id, v.min(i64::MAX as u64) as i64);
    }
}

/// Apply a raw Wi-Fi poll result (from either the background slow poller or
/// synchronous test path) into `WifiState`, registering series on first sight.
pub(super) fn apply_wifi_raw(w: &mut WifiState, raw: slow_poller::WifiRaw, reg: &mut Registry) {
    let slow_poller::WifiRaw { nl_phy, nl_ifindex, nl_survey, nl_chan, proc_w } = raw;
    let rssi = nl_phy.and_then(|p| p.rssi_dbm.map(i64::from)).or_else(|| proc_w.map(|(l, _)| l.round() as i64));
    let noise = nl_survey.and_then(|sv| sv.noise_dbm.map(i64::from)).or_else(|| proc_w.and_then(|(_, n)| n.map(|v| v.round() as i64)));
    let rate = nl_phy.and_then(|p| p.rate_mbps);
    let cca = nl_survey.and_then(|sv| {
        let cur = (sv.active_ms?, sv.busy_ms?);
        let ifx = nl_ifindex?;
        let prev = w.prev_survey.filter(|&(p_ifx, p_freq, _, _)| p_ifx == ifx && p_freq == sv.freq_mhz).map(|(_, _, a, b)| (a, b));
        let pct = crate::collect::nl80211::survey_cca_pct(prev, cur, SLOW_DEV_NS / 1_000_000);
        w.prev_survey = Some((ifx, sv.freq_mhz, cur.0, cur.1));
        pct
    });
    if nl_survey.is_none() {
        w.prev_survey = None;
    }
    let next_chan = nl_chan.unwrap_or_default();
    if w.channel != next_chan {
        w.channel = next_chan;
        w.channel_dirty = true;
    }
    if (rssi.is_some() || noise.is_some()) && w.ids.is_none() {
        w.ids = Some([reg.add("wifi.rssi", 1), reg.add("wifi.noise", 1)]);
    }
    if rate.is_some() && w.rate_id.is_none() {
        w.rate_id = Some(reg.add("wifi.rate", 10));
    }
    if cca.is_some() && w.cca_id.is_none() {
        w.cca_id = Some(reg.add("wifi.cca", 1));
    }
    w.last = (rssi.is_some() || noise.is_some() || rate.is_some() || cca.is_some()).then_some(WifiLast { rssi, noise, rate, cca });
}

/// Write the held Wi-Fi metrics into `s`.
pub(super) fn write_wifi_sample(w: &WifiState, s: &mut Sample) {
    if let Some(WifiLast { rssi, noise, rate, cca }) = w.last {
        if let Some(ids) = w.ids {
            if let Some(v) = rssi {
                s.set(ids[0], v);
            }
            if let Some(n) = noise {
                s.set(ids[1], n);
            }
        }
        if let (Some(id), Some(r)) = (w.rate_id, rate) {
            s.set_f(id, 10, parse::quantize_wifi_rate(r));
        }
        if let (Some(id), Some(c)) = (w.cca_id, cca) {
            s.set_f(id, 1, c);
        }
    }
}

/// Synchronous Wi-Fi sampling helper (used by unit tests).
#[cfg(test)]
pub(super) fn sample_wifi(w: &mut WifiState, wifi_ifaces: &[u32], reg: &mut Registry, s: &mut Sample, slow_tick: bool) {
    if slow_tick {
        let mut nl_phy = None;
        let mut nl_survey = None;
        let mut nl_chan = None;
        let mut nl_ifindex = None;
        if !wifi_ifaces.is_empty() {
            if !w.nl_tried {
                w.nl_tried = true;
                w.nl = Nl80211::open();
            }
            if let Some(nl) = &mut w.nl {
                for &ifindex in wifi_ifaces {
                    if let Some(phy) = nl.query_station(ifindex) {
                        nl_phy = Some(phy);
                        nl_ifindex = Some(ifindex);
                        nl_survey = nl.query_survey(ifindex);
                        nl_chan = nl.query_interface(ifindex).and_then(crate::collect::nl80211::WifiChannel::format_short);
                        break;
                    }
                }
            }
        }
        let mut b = [0u8; 1024];
        let proc_w = w.file.as_deref().and_then(|f| pread_one(f, &mut b)).map(text).and_then(parse::parse_wireless).map(|(_, l, n)| (l, n));
        apply_wifi_raw(w, slow_poller::WifiRaw { nl_phy, nl_ifindex, nl_survey, nl_chan, proc_w }, reg);
    }
    write_wifi_sample(w, s);
}

/// Hardware video codec runtime-PM state (e.g. Qualcomm Iris `qcom-iris-decoder`
/// / `qcom-iris-encoder` or Venus/Hantro/RKVDEC under `/sys/class/video4linux`).
pub(super) struct MediaCodecState {
    pub(super) active_ms: File,
    pub(super) suspended_ms: File,
    pub(super) prev_pm: Option<(u64, u64)>,
    pub(super) id_dec: u32,
    pub(super) last_pct: Option<i64>,
}

pub(super) fn is_video_codec_name(name: &str) -> bool {
    let lo = name.to_ascii_lowercase();
    lo.contains("iris-decoder")
        || lo.contains("iris-encoder")
        || lo.contains("venus-dec")
        || lo.contains("venus-enc")
        || lo.contains("hantro")
        || lo.contains("rkvdec")
}

/// Discover a Linux V4L2 hardware video codec device with runtime-PM counters.
pub(super) fn discover_media_codec_in(v4l_root: &Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let mut names = sys::list_dir(v4l_root);
    names.sort_unstable();
    for name in names {
        if !name.starts_with("video") {
            continue;
        }
        let base = v4l_root.join(&name);
        let Some(vname) = sys::read_small(base.join("name")) else { continue };
        if !is_video_codec_name(vname.trim()) {
            continue;
        }
        let Ok(dev) = std::fs::canonicalize(base.join("device")) else { continue };
        let act = dev.join("power/runtime_active_time");
        let susp = dev.join("power/runtime_suspended_time");
        if act.exists() && susp.exists() {
            return Some((act, susp));
        }
    }
    None
}

/// Linux thermal cooling device throttle state (`/sys/class/thermal/cooling_device*`).
pub(super) struct CoolingState {
    pub(super) label: String,
    pub(super) cur_file: File,
    pub(super) max_state: u64,
    pub(super) last_cur: Option<u64>,
}

pub(super) fn friendly_cooling_label(ty: &str) -> Option<String> {
    if let Some(rest) = ty.strip_prefix("cpufreq-cpu") {
        return Some(format!("CPU cluster {rest} throttle"));
    }
    if ty.starts_with("devfreq-") && ty.contains("gpu") {
        return Some("GPU throttle".into());
    }
    if ty == "ath12k_thermal" || ty.starts_with("iwlwifi") {
        return Some("Wi-Fi throttle".into());
    }
    if ty == "intel_powerclamp" || ty == "Processor" {
        return Some("CPU throttle".into());
    }
    None
}

pub(super) fn discover_cooling_devices_in(thermal_root: &Path) -> Vec<CoolingState> {
    let mut names = sys::list_dir(thermal_root);
    names.sort_unstable();
    let mut out = Vec::new();
    for name in names {
        if !name.starts_with("cooling_device") {
            continue;
        }
        let base = thermal_root.join(&name);
        let Some(ty) = sys::read_small(base.join("type")) else { continue };
        let Some(label) = friendly_cooling_label(ty.trim()) else { continue };
        let Some(max_state) = sys::read_small(base.join("max_state")).and_then(|s| parse::parse_u64(&s)) else { continue };
        if max_state == 0 {
            continue;
        }
        let Some(cur_file) = open(base.join("cur_state")) else { continue };
        out.push(CoolingState { label, cur_file, max_state, last_cur: None });
    }
    out
}

/// Map max cooling-device throttle fraction (`0.0..=1.0`) to macOS-compatible
/// `thermal` pressure level (`0` nominal .. `4` critical).
pub(super) fn thermal_level_from_ratio(ratio: f64) -> i64 {
    if ratio <= 0.0 {
        0
    } else if ratio < 0.25 {
        1
    } else if ratio < 0.50 {
        2
    } else if ratio < 0.75 {
        3
    } else {
        4
    }
}

/// Read the first readable display backlight brightness percentage (`0.0..=100.0`)
/// from `/sys/class/backlight/*` (e.g. `dp_aux_backlight` on eDP OLED panels).
pub(super) fn read_backlight_pct_in(root: &Path) -> Option<f64> {
    let mut names = sys::list_dir(root);
    names.sort_unstable();
    for name in names {
        let base = root.join(&name);
        let Some(cur) = sys::read_small(base.join("brightness")).and_then(|s| parse::parse_u64(&s)) else { continue };
        let Some(max) = sys::read_small(base.join("max_brightness")).and_then(|s| parse::parse_u64(&s)) else { continue };
        if max > 0 {
            return Some(((cur as f64 / max as f64) * 100.0).clamp(0.0, 100.0));
        }
    }
    None
}

/// Human-friendly label for a peripheral (`scope=Device`) battery under
/// `/sys/class/power_supply/*` (Bluetooth headset, mouse, keyboard, gamepad).
pub(super) fn friendly_device_battery_label(dir_name: &str, model_name: Option<&str>) -> String {
    if let Some(m) = model_name {
        let clean: String = m.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        let trimmed = clean.trim();
        if !trimmed.is_empty() {
            return sys::str_prefix(trimmed, 48).trim_end().to_string();
        }
    }
    if let Some(idx) = dir_name.strip_prefix("hidpp_battery_") {
        return format!("HID device {idx}");
    }
    if let Some(idx) = dir_name.strip_prefix("wacom_battery_") {
        return format!("Wacom battery {idx}");
    }
    if dir_name.starts_with("sony_controller_battery") || dir_name.starts_with("ps-controller-battery") {
        return "PlayStation controller".into();
    }
    let clean: String = dir_name.chars().map(|c| if c == '_' || c.is_control() { ' ' } else { c }).collect();
    sys::str_prefix(clean.trim(), 48).trim_end().to_string()
}

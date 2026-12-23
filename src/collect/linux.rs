//! Linux sampler: /proc and /sys through files kept open and re-read with
//! pread, NVML through dlopen, and root-only sysfs/debugfs counters directly
//! or through the Tier-1 bedside-read helper. No process is spawned per sample.
use super::cgroup::{self, ContainerCgroup};
use super::fs::Fs;
use super::netif;
use super::nl80211::Nl80211;
use super::nvml::{self, Nvml};
use super::parse::{self, CpuTicks, DiskCounters};
use super::qcom::{Mode as QcomMode, QcomDebug};
use super::rapl::{Mode, Rapl};
use super::rpi_power::{self, PeriphState, Pi4Model, client as vcio};
use super::vcio_raw::VcioReading;
use super::{Prof, clean_cpu_name};
use crate::procgpu::{MsmGpuSample, MsmGpuScan};
use crate::sensors::{self, Hwmon};
use crate::series::{Registry, Sample};
use crate::sys;
use crate::sys::{pread_all, pread_one};
use std::fs::File;
use std::io;
use std::path::Path;

const MAX_DISKS: usize = 128;
/// Physical interfaces and tunnels; `netif` caps the virtual ones.
const MAX_NETS: usize = 64;
const MAX_TEMPS: usize = 128;
const MAX_FANS: usize = 32;
const MAX_ZRAM: usize = 32;
const MAX_AMD: usize = 16;
const RESCAN_NS: u64 = 60_000_000_000;
const SLOW_NS: u64 = 30_000_000_000;
const SLOW_DEV_NS: u64 = 10_000_000_000;
const MEDIUM_NS: u64 = 5_000_000_000;
/// The secondary counters (requests, packets, errors, interrupts, TCP): each
/// new value costs about 6 bytes of history, for every disk and NIC.
const RATE_NS: u64 = 30_000_000_000;
const MAX_CORETEMPS: usize = 1024;
/// How long the temperature of a spinning disk that does no I/O is held:
/// reading it can restart the disk's standby timer.
const IDLE_DRIVE_NS: u64 = 1_800_000_000_000;
const PHASES: [&str; 9] = ["temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"];

struct DiskState {
    name: String,
    ids: [u32; 3], // r w u
    /// rio wio await
    io_ids: [u32; 3],
    prev: Option<DiskCounters>,
    /// the counters at the last rate tick
    prev_io: Option<DiskCounters>,
    seen: bool,
}

struct NetState {
    name: String,
    kind: &'static str,
    ifindex: Option<u32>,
    ids: [u32; 4], // rx tx rxtot txtot
    prev: Option<[u64; 2]>,
    /// packets, errors and drops (`parse::NET_DETAIL`) of a physical NIC,
    /// and their counters at the last rate tick
    detail: Option<[u32; 6]>,
    prev_detail: Option<[u64; 6]>,
    seen: bool,
}

/// Values measured less often than every sample.
#[derive(Default)]
struct Held {
    /// Written every sample: those that rarely change, when a held value
    /// costs next to nothing to store.
    kept: Vec<(u32, i64)>,
    /// Written once, at their tick: those that change with every reading,
    /// which take a fifth of the space that way.
    once: Vec<(u32, i64)>,
}

impl Held {
    fn clear(&mut self) {
        self.kept.clear();
        self.once.clear();
    }

    fn stored(scale: u32, v: f64) -> Option<i64> {
        v.is_finite().then(|| (v * f64::from(scale)).clamp(0.0, 2e9).round() as i64)
    }

    fn keep(&mut self, id: u32, scale: u32, v: f64) {
        self.kept.extend(Self::stored(scale, v).map(|v| (id, v)));
    }

    fn once(&mut self, id: u32, scale: u32, v: f64) {
        self.once.extend(Self::stored(scale, v).map(|v| (id, v)));
    }

    fn write(&mut self, s: &mut Sample) {
        for &(id, v) in self.kept.iter().chain(&self.once) {
            s.set(id, v);
        }
        self.once.clear();
    }
}

/// A per-second rate in hundredths: whole numbers to two digits, as the
/// other rates are, and slow ones (an error a minute) not rounded away.
fn slow_rate(delta: u64, dt: f64) -> f64 {
    let v = delta as f64 / dt;
    if v < 10.0 { v } else { parse::sig(v, 2) }
}

struct TempState {
    name: String,
    /// the temp1_input it was opened from; a device that comes back under a
    /// new hwmonN is reopened at its new path
    path: String,
    file: File,
    id: u32,
    /// the last reading, None after a failed read
    last: Option<i64>,
    /// not read yet (drive sensors are read at once, then every 10 s)
    fresh: bool,
    /// a spinning disk: when it was read and its request count then
    spins: bool,
    read_ns: u64,
    io: Option<u64>,
}

/// Whether the sensor at `input` is drivetemp's for a disk with platters.
fn spins(name: &str, input: &str) -> bool {
    let chip = Path::new(input).parent().and_then(|d| sys::read_small(d.join("name")));
    chip.as_deref() == Some("drivetemp") && sys::read_small(format!("/sys/block/{name}/queue/rotational")).as_deref() != Some("0")
}

/// Bring the temperature list in line with what hwmon offers now: entries
/// whose device is gone (or moved to another hwmonN) are dropped, new and
/// returned devices are opened. Series ids are kept by name in the registry.
/// False when some did not fit.
fn sync_temps(temps: &mut Vec<TempState>, reg: &mut Registry, sources: &[(String, String)]) -> bool {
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
        temps.push(TempState { name: name.clone(), path: path.clone(), file, id, last: None, fresh: true, spins: spins(name, path), read_ns: 0, io: None });
    }
    true
}

/// Whether the hwmon tree at `root` changed since `last` (then updated):
/// a chip came, went or was re-created. Always true at the first call.
fn hwmon_changed(last: &mut Option<Vec<(String, u64)>>, root: &str) -> bool {
    let sig = sensors::hwmon_sig(root);
    let changed = last.as_ref() != Some(&sig);
    *last = Some(sig);
    changed
}

/// Read the temperatures due this sample (the CPUs every time, the rest on
/// `slow_tick` or when new) and publish them. A failed read publishes
/// nothing, rather than the value from before the device went away. A
/// spinning disk whose request count (`ios`) stands still keeps its value
/// for IDLE_DRIVE_NS, so that reading it does not keep it from standby.
fn sample_temps(temps: &mut [TempState], slow_tick: bool, now_ns: u64, ios: impl Fn(&str) -> Option<u64>, s: &mut Sample) {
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

struct AmdState {
    /// the N of its `aN` series, and its PCI address
    idx: usize,
    pci: String,
    apu: bool,
    busy: Option<File>,
    vram: Option<File>,
    vram_last: Option<i64>,
    gtt: Option<File>,
    gtt_last: Option<i64>,
    power: Option<File>,
    metrics: Option<File>,
    temp: Option<File>,
    vram_total: u64,
    gtt_total: u64,
    /// u vram vramt gtt gttt pw cpu soc gfx t
    ids: [u32; 10],
}

/// The number of the GPU at PCI address `id` among those seen in this run.
fn gpu_index(known: &mut Vec<String>, id: &str) -> usize {
    known.iter().position(|k| k == id).unwrap_or_else(|| {
        known.push(id.to_string());
        known.len() - 1
    })
}

/// The PCI address of a DRM card, or the card's name without one.
fn card_pci(drm_root: &Path, card: &str) -> String {
    std::fs::read_link(drm_root.join(card).join("device")).ok().and_then(|t| Some(t.file_name()?.to_str()?.to_string())).unwrap_or_else(|| card.to_string())
}

/// The GPUs under /sys/class/drm (`cardN`, not the connectors) with their
/// inodes, by number: a driver reload or a reset makes new ones.
fn drm_cards(root: &str) -> Vec<(String, u64)> {
    let mut v = sensors::hwmon_sig(root);
    v.retain(|(n, _)| n.strip_prefix("card").is_some_and(|r| !r.is_empty() && r.bytes().all(|c| c.is_ascii_digit())));
    v.sort_by_key(|(n, _)| (n.len(), n.clone()));
    v
}

struct IntelGpuState {
    /// the N of its `iN` series, and its PCI address
    idx: usize,
    pci: String,
    discrete: bool,
    busy: Option<File>,
    idle_ms: Option<File>,
    idle_prev: Option<u64>,
    freq_mhz: Option<File>,
    vram_total: u64,
    vram_used: Option<File>,
    vram_avail: Option<File>,
    power_uw: Option<File>,
    energy_uj: Option<File>,
    energy_prev: Option<u64>,
    power_limit_uw: Option<File>,
    temp: Option<File>,
    id_u: Option<u32>,
    id_mem: Option<u32>,
    id_memt: Option<u32>,
    id_pw: Option<u32>,
    id_pl: Option<u32>,
    id_t: Option<u32>,
    id_sm: Option<u32>,
}

fn open_intel_gpu(p: &parse::IntelGpuPaths, idx: usize, reg: &mut Registry) -> Option<IntelGpuState> {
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

fn sample_intel_gpu(g: &mut IntelGpuState, s: &mut Sample, dt: f64) {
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

/// Wi-Fi signal, noise, link rate, channel utilization (CCA %), and operating
/// channel of the first associated wireless interface (`wifi.rssi`,
/// `wifi.noise`, `wifi.rate`, `wifi.cca`, `INFO` `wifi.channel`), refreshed on
/// `slow_tick` (10 s) and held in between. Prefers unprivileged `nl80211`
/// (which works on drivers without WEXT such as `ath12k` and exposes station
/// bitrate, operating channel/width, and channel survey noise + CCA), falling
/// back to `/proc/net/wireless` for signal and noise.
fn sample_wifi(w: &mut WifiState, wifi_ifaces: &[u32], reg: &mut Registry, s: &mut Sample, slow_tick: bool) {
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
                        nl_chan = nl.query_interface(ifindex).and_then(super::nl80211::WifiChannel::format_short);
                        break;
                    }
                }
            }
        }
        let mut b = [0u8; 1024];
        let proc_w = read_text_one(&w.file, &mut b).and_then(parse::parse_wireless);
        let rssi = nl_phy.and_then(|p| p.rssi_dbm.map(i64::from)).or_else(|| proc_w.map(|(_, l, _)| l.round() as i64));
        let noise = nl_survey.and_then(|sv| sv.noise_dbm.map(i64::from)).or_else(|| proc_w.and_then(|(_, _, n)| n.map(|v| v.round() as i64)));
        let rate = nl_phy.and_then(|p| p.rate_mbps);
        let cca = nl_survey.and_then(|sv| {
            let cur = (sv.active_ms?, sv.busy_ms?);
            let ifx = nl_ifindex?;
            let prev = w.prev_survey.filter(|&(p_ifx, p_freq, _, _)| p_ifx == ifx && p_freq == sv.freq_mhz).map(|(_, _, a, b)| (a, b));
            let pct = super::nl80211::survey_cca_pct(prev, cur, SLOW_DEV_NS / 1_000_000);
            w.prev_survey = Some((ifx, sv.freq_mhz, cur.0, cur.1));
            pct
        });
        if nl_survey.is_none() {
            w.prev_survey = None;
        }
        w.channel = nl_chan.unwrap_or_default();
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

/// Hardware video codec runtime-PM state (e.g. Qualcomm Iris `qcom-iris-decoder`
/// / `qcom-iris-encoder` or Venus/Hantro/RKVDEC under `/sys/class/video4linux`).
struct MediaCodecState {
    active_ms: File,
    suspended_ms: File,
    prev_pm: Option<(u64, u64)>,
    id_dec: u32,
    last_pct: Option<i64>,
}

fn is_video_codec_name(name: &str) -> bool {
    let lo = name.to_ascii_lowercase();
    lo.contains("iris-decoder")
        || lo.contains("iris-encoder")
        || lo.contains("venus-dec")
        || lo.contains("venus-enc")
        || lo.contains("hantro")
        || lo.contains("rkvdec")
}

/// Discover a Linux V4L2 hardware video codec device with runtime-PM counters.
fn discover_media_codec_in(v4l_root: &Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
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
        let dev = std::fs::canonicalize(base.join("device")).ok()?;
        let act = dev.join("power/runtime_active_time");
        let susp = dev.join("power/runtime_suspended_time");
        if act.exists() && susp.exists() {
            return Some((act, susp));
        }
    }
    None
}

/// Linux thermal cooling device throttle state (`/sys/class/thermal/cooling_device*`).
struct CoolingState {
    label: String,
    cur_file: File,
    max_state: u64,
    last_cur: u64,
}

fn friendly_cooling_label(ty: &str) -> Option<String> {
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

fn discover_cooling_devices_in(thermal_root: &Path) -> Vec<CoolingState> {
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
        out.push(CoolingState { label, cur_file, max_state, last_cur: 0 });
    }
    out
}

/// Map max cooling-device throttle fraction (`0.0..=1.0`) to macOS-compatible
/// `thermal` pressure level (`0` nominal .. `4` critical).
fn thermal_level_from_ratio(ratio: f64) -> i64 {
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
fn read_backlight_pct_in(root: &Path) -> Option<f64> {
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
fn friendly_device_battery_label(dir_name: &str, model_name: Option<&str>) -> String {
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

/// Write Linux devfreq memory/cache sensors (`ddr`, `llcc`, `ddr-qos`),
/// display backlight, CPU governor / ACPI platform profile, online USB-C PD
/// power supplies, and peripheral (`scope=Device`) Bluetooth/HID batteries
/// into the sensors panel output.
fn write_linux_extra_sensors(devfreq_root: &Path, ps_root: &Path, bl_root: &Path, cpu_root: &Path, acpi_profile: &Path, out: &mut String) {
    let read_mhz = |p: &Path| sys::read_small(p).and_then(|s| parse::parse_u64(&s)).filter(|&hz| hz > 0).map(|hz| hz as f64 / 1e6);
    if let Some(cur) = read_mhz(&devfreq_root.join("ddr/cur_freq")) {
        let max = read_mhz(&devfreq_root.join("ddr/max_freq"));
        sensors::write_row(out, "memory", "DDR Clock", "MHz", Some(cur), max);
    }
    if let Some(cur) = sys::read_small(devfreq_root.join("ddr-qos/cur_freq")).and_then(|s| parse::parse_u64(&s)) {
        let max = sys::read_small(devfreq_root.join("ddr-qos/max_freq")).and_then(|s| parse::parse_u64(&s)).filter(|&m| m > 0);
        if let Some(m) = max {
            let pct = ((cur as f64 / m as f64) * 100.0).clamp(0.0, 100.0);
            sensors::write_row(out, "memory", "DDR Demand", "%", Some(pct), Some(100.0));
        }
    }
    if let Some(cur) = read_mhz(&devfreq_root.join("llcc/cur_freq")) {
        let max = read_mhz(&devfreq_root.join("llcc/max_freq"));
        sensors::write_row(out, "soc", "System Cache (LLCC)", "MHz", Some(cur), max);
    }
    if let Some(pct) = read_backlight_pct_in(bl_root) {
        sensors::write_row(out, "power", "Display brightness", "%", Some(pct), Some(100.0));
    }
    if let Some(prof) = sys::read_small(acpi_profile) {
        let t = prof.trim();
        if !t.is_empty() {
            sensors::write_text(out, "power", "Power profile", t);
        }
    }
    if let Some(gov) =
        sys::read_small(cpu_root.join("cpufreq/policy0/scaling_governor")).or_else(|| sys::read_small(cpu_root.join("cpu0/cpufreq/scaling_governor")))
    {
        let t = gov.trim();
        if !t.is_empty() {
            sensors::write_text(out, "power", "CPU governor", t);
        }
    }
    if let Some(epp) = sys::read_small(cpu_root.join("cpufreq/policy0/energy_performance_preference"))
        .or_else(|| sys::read_small(cpu_root.join("cpu0/cpufreq/energy_performance_preference")))
    {
        let t = epp.trim();
        if !t.is_empty() && t != "default" {
            sensors::write_text(out, "power", "Power preference", t);
        }
    }
    // Online USB-C Power Delivery sources, battery charge-limit threshold, and
    // peripheral (Bluetooth/HID, `scope == "Device"`) batteries.
    let mut ps_names = sys::list_dir(ps_root);
    ps_names.sort_unstable();
    let mut pd_idx = 0usize;
    let mut periph_batts = 0usize;
    let mut periph_labels: Vec<(String, usize)> = Vec::new();
    for name in ps_names {
        let base = ps_root.join(&name);
        let Some(ty) = sys::read_small(base.join("type")) else { continue };
        match ty.trim() {
            "Battery" => {
                let is_device = sys::read_small(base.join("scope")).is_some_and(|s| s.trim() == "Device");
                if is_device {
                    if periph_batts >= 16 {
                        continue;
                    }
                    let cap = sys::read_small(base.join("capacity")).and_then(|s| parse::parse_u64(&s)).filter(|&v| v <= 100);
                    let level = sys::read_small(base.join("capacity_level"))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"));
                    if cap.is_none() && level.is_none() {
                        continue;
                    }
                    let model = sys::read_small(base.join("model_name"));
                    let base_lbl = friendly_device_battery_label(&name, model.as_deref());
                    let lbl = if let Some((_, count)) = periph_labels.iter_mut().find(|(k, _)| k == &base_lbl) {
                        *count += 1;
                        format!("{base_lbl} {}", *count)
                    } else {
                        periph_labels.push((base_lbl.clone(), 1));
                        base_lbl
                    };
                    if let Some(pct) = cap {
                        sensors::write_row(out, "battery", &lbl, "%", Some(pct as f64), None);
                    } else if let Some(lvl) = level {
                        sensors::write_text(out, "battery", &lbl, &lvl);
                    }
                    periph_batts += 1;
                } else if let Some(lim) = sys::read_small(base.join("charge_control_end_threshold")).and_then(|s| parse::parse_u64(&s))
                    && (1..100).contains(&lim)
                {
                    sensors::write_row(out, "battery", "Charge limit", "%", Some(lim as f64), Some(100.0));
                }
            }
            "USB" if name.contains("ucsi") || name.contains("pd") || name.contains("typec") => {
                let online = sys::read_small(base.join("online")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0);
                if online == 0 {
                    continue;
                }
                pd_idx += 1;
                let lbl = if pd_idx == 1 { "USB-C PD".to_string() } else { format!("USB-C PD {pd_idx}") };
                let v_now = sys::read_small(base.join("voltage_now")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let i_now = sys::read_small(base.join("current_now")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let v_max = sys::read_small(base.join("voltage_max")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let i_max = sys::read_small(base.join("current_max")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0) as f64 / 1e6;
                let max_w = (v_max > 0.0 && i_max > 0.0).then_some(v_max * i_max);
                if v_now > 0.0 && i_now > 0.0 {
                    sensors::write_row(out, "power", &lbl, "W", Some(v_now * i_now), max_w);
                } else if let Some(mw) = max_w {
                    sensors::write_text(out, "power", &lbl, &format!("{v_max:.0}V · {i_max:.1}A ({mw:.0}W max)"));
                }
            }
            _ => {}
        }
    }
}

/// Discovered sysfs paths for a Qualcomm Adreno GPU under `/sys/class/devfreq`.
#[derive(Debug, PartialEq, Eq)]
struct AdrenoPaths {
    name: &'static str,
    cur_freq: std::path::PathBuf,
    active_ms: std::path::PathBuf,
    suspended_ms: std::path::PathBuf,
    runtime_status: std::path::PathBuf,
}

/// Discover Qualcomm Adreno GPUs exposed via devfreq (`device/driver` -> `adreno`).
fn discover_adreno_in(devfreq_root: &Path) -> Vec<AdrenoPaths> {
    let mut names = sys::list_dir(devfreq_root);
    names.sort_unstable();
    let mut out = Vec::new();
    for name in names {
        let base = devfreq_root.join(&name);
        let drv = std::fs::read_link(base.join("device/driver")).ok();
        if drv.as_ref().and_then(|p| p.file_name()).and_then(|s| s.to_str()) != Some("adreno") {
            continue;
        }
        let model = std::fs::read(base.join("device/of_node/compatible")).ok().map_or("Qualcomm Adreno", |b| parse::qcom_adreno_name(&b));
        out.push(AdrenoPaths {
            name: model,
            cur_freq: base.join("cur_freq"),
            active_ms: base.join("device/power/runtime_active_time"),
            suspended_ms: base.join("device/power/runtime_suspended_time"),
            runtime_status: base.join("device/power/runtime_status"),
        });
    }
    out
}

/// Discover Qualcomm Hexagon Compute DSP (NPU) `state` sysfs file under `/sys/class/remoteproc`.
fn discover_qcom_cdsp_state(remoteproc_root: &Path) -> Option<std::path::PathBuf> {
    let mut entries = sys::list_dir(remoteproc_root);
    entries.sort_unstable();
    for name in entries {
        let base = remoteproc_root.join(&name);
        if sys::read_small(base.join("name")).as_deref() == Some("cdsp") {
            let st = base.join("state");
            if st.exists() {
                return Some(st);
            }
        }
    }
    None
}

struct AdrenoState {
    idx: usize,
    name: &'static str,
    cur_freq: Option<File>,
    active_ms: Option<File>,
    suspended_ms: Option<File>,
    runtime_status: Option<File>,
    prev_pm: Option<(u64, u64)>,
    id_u: Option<u32>,
    id_mem: Option<u32>,
    id_memt: Option<u32>,
    id_sm: Option<u32>,
    id_t: Option<u32>,
}

fn open_adreno_gpu(p: &AdrenoPaths, idx: usize, has_temp: bool, reg: &mut Registry) -> Option<AdrenoState> {
    let cur_freq = open(&p.cur_freq);
    let active_ms = open(&p.active_ms);
    let suspended_ms = open(&p.suspended_ms);
    let runtime_status = open(&p.runtime_status);
    let has_pm = active_ms.is_some() && suspended_ms.is_some();
    if !has_pm && cur_freq.is_none() && !has_temp {
        return None;
    }
    let id_u = (has_pm || idx == 0).then(|| reg.add(&format!("q{idx}.u"), 1));
    let id_mem = (idx == 0).then(|| reg.add(&format!("q{idx}.mem"), 1));
    let id_memt = (idx == 0).then(|| reg.add(&format!("q{idx}.memt"), 1));
    let id_sm = cur_freq.is_some().then(|| reg.add(&format!("q{idx}.sm"), 1));
    let id_t = has_temp.then(|| reg.add(&format!("q{idx}.t"), 1));
    Some(AdrenoState { idx, name: p.name, cur_freq, active_ms, suspended_ms, runtime_status, prev_pm: None, id_u, id_mem, id_memt, id_sm, id_t })
}

/// Active residency % from consecutive `(runtime_active_time, runtime_suspended_time)` ms pairs.
fn adreno_busy_pct(prev: (u64, u64), cur: (u64, u64)) -> Option<i64> {
    if cur.0 < prev.0 || cur.1 < prev.1 {
        return None;
    }
    let d_act = cur.0 - prev.0;
    let d_susp = cur.1 - prev.1;
    let total = d_act.saturating_add(d_susp);
    if total == 0 {
        return None;
    }
    Some(((d_act.saturating_mul(100).saturating_add(total / 2)) / total).min(100) as i64)
}

/// Maximum plausible temperature (°C) across a group of thermal zone files.
fn max_temp(files: &[File]) -> Option<i64> {
    files.iter().filter_map(read_temp).filter(|&t| t > -40 && t < 200 && t != 0).max()
}

fn sample_adreno_gpu(g: &mut AdrenoState, temp: Option<i64>, msm: Option<MsmGpuSample>, gem_res_bytes: Option<u64>, host_mem_bytes: u64, s: &mut Sample) {
    if let Some(id) = g.id_u {
        // Keep runtime-PM baseline warm even when `msm` fdinfo supplies real GPU busy %.
        let pm_pct = if let (Some(act), Some(susp)) = (g.active_ms.as_ref().and_then(read_u64), g.suspended_ms.as_ref().and_then(read_u64)) {
            let pct = g.prev_pm.and_then(|prev| adreno_busy_pct(prev, (act, susp)));
            g.prev_pm = Some((act, susp));
            pct
        } else {
            g.prev_pm = None;
            None
        };
        if let Some(u) = msm.and_then(|m| m.util_pct) {
            s.set(id, u.round() as i64);
        } else if let Some(pct) = pm_pct {
            s.set(id, pct);
        }
    }
    if let (Some(id), Some(bytes)) = (g.id_mem, gem_res_bytes.or_else(|| msm.and_then(|m| m.mem_bytes))) {
        s.set(id, (bytes >> 20) as i64);
    }
    if let Some(id) = g.id_memt
        && host_mem_bytes > 0
    {
        s.set(id, ((host_mem_bytes / 2) >> 20) as i64);
    }
    if let Some(id) = g.id_sm {
        let suspended = g.runtime_status.as_ref().is_some_and(|f| {
            let mut b = [0u8; 32];
            pread_one(f, &mut b).is_some_and(|raw| text(raw).trim() == "suspended")
        });
        if suspended {
            s.set(id, 0);
        } else if let Some(hz) = g.cur_freq.as_ref().and_then(read_u64) {
            s.set(id, ((hz.saturating_add(500_000)) / 1_000_000).min(i64::MAX as u64) as i64);
        }
    }
    if let (Some(id), Some(t)) = (g.id_t, temp) {
        s.set(id, t);
    }
}

/// Per-core tier (`b'E'` efficiency, `b'P'` performance, `b'S'` super/prime)
/// detected from Linux `/sys/devices/system/cpu/cpuN/{cpu_capacity,cpufreq/cpuinfo_max_freq}`.
/// Returns an empty `Vec` for homogeneous CPUs (all cores in one tier).
fn detect_core_tiers_in(cpu_root: &Path) -> Vec<u8> {
    let mut cpus = parse::cpu_numbers(&sys::list_dir(cpu_root));
    cpus.sort_unstable();
    let Some(&max_cpu) = cpus.last() else { return Vec::new() };
    let nc = max_cpu + 1;
    if !(2..=parse::MAX_CPUS).contains(&nc) {
        return Vec::new();
    }
    let read_metric = |subpath: &str| -> Option<Vec<u64>> {
        let mut vals = vec![0u64; nc];
        for &c in &cpus {
            let v = sys::read_small(cpu_root.join(format!("cpu{c}/{subpath}"))).and_then(|s| parse::parse_u64(&s))?;
            if v == 0 {
                return None;
            }
            vals[c] = v;
        }
        // Only trust when every logical slot 0..nc has a positive metric.
        vals.iter().all(|&v| v > 0).then_some(vals)
    };
    let vals = read_metric("cpu_capacity").or_else(|| read_metric("cpufreq/cpuinfo_max_freq"));
    let Some(vals) = vals else { return Vec::new() };

    // Cluster distinct sorted values into tiers (merge values within 5% of a tier anchor).
    let mut sorted = vals.clone();
    sorted.sort_unstable();
    let mut anchors: Vec<u64> = Vec::new();
    for v in sorted {
        if anchors.last().is_none_or(|&a| v.saturating_sub(a) * 20 > a) {
            anchors.push(v);
        }
    }
    if anchors.len() < 2 {
        return Vec::new();
    }
    let tier_of = |v: u64| -> usize { anchors.iter().enumerate().min_by_key(|(_, a)| v.abs_diff(**a)).map_or(0, |(idx, _)| idx) };
    let last = anchors.len() - 1;
    vals.into_iter()
        .map(|v| {
            let t = tier_of(v);
            if anchors.len() == 2 {
                if t == 0 { b'E' } else { b'P' }
            } else if t == 0 {
                b'E'
            } else if t == last {
                b'S'
            } else {
                b'P'
            }
        })
        .collect()
}

/// Format Linux heterogeneous core topology lines for `INFO`:
/// emits `cores.e=<n>` when 2-tier efficiency cores form a leading prefix (for
/// older clients) and always emits `cores.types=<E|P|S>...` so any layout
/// (2-tier, 3-tier E/P/S, or P-first Intel hybrid) labels every logical CPU.
fn write_core_tiers_info(tiers: &[u8], out: &mut String) {
    use std::fmt::Write as _;
    if tiers.is_empty() {
        return;
    }
    let n_e = tiers.iter().filter(|&&t| t == b'E').count();
    let n_s = tiers.iter().filter(|&&t| t == b'S').count();
    if n_e > 0 && n_s == 0 && n_e < tiers.len() && tiers[..n_e].iter().all(|&t| t == b'E') {
        let _ = writeln!(out, "cores.e={n_e}");
    }
    if let Ok(types) = std::str::from_utf8(tiers) {
        let _ = writeln!(out, "cores.types={types}");
    }
}

/// Build `(cluster_id, core_id) -> "E-core 0" / "P-core 4" / "S-core 0"` for
/// naming Qualcomm per-core thermal zones cleanly in the sensors panel.
fn build_qcom_core_labels(cpu_root: &Path, tiers: &[u8]) -> std::collections::HashMap<(u64, u64), String> {
    let mut out = std::collections::HashMap::new();
    let mut cpus = parse::cpu_numbers(&sys::list_dir(cpu_root));
    cpus.sort_unstable();
    let (mut ne, mut np, mut ns) = (0usize, 0usize, 0usize);
    for cpu in cpus {
        let label = match tiers.get(cpu).copied() {
            Some(b'E') => {
                let s = format!("E-core {ne}");
                ne += 1;
                s
            }
            Some(b'P') => {
                let s = format!("P-core {np}");
                np += 1;
                s
            }
            Some(b'S') => {
                let s = format!("S-core {ns}");
                ns += 1;
                s
            }
            _ => format!("CPU Core {cpu}"),
        };
        let topo = |f: &str| sys::read_small(cpu_root.join(format!("cpu{cpu}/topology/{f}"))).and_then(|s| parse::parse_u64(&s));
        let Some(core) = topo("core_id") else { continue };
        let cluster = topo("cluster_id").filter(|&c| c < 65535).or_else(|| topo("physical_package_id")).unwrap_or(0);
        out.entry((cluster, core)).or_insert(label);
    }
    out
}

/// Map Qualcomm `cpu_<cluster>_<core>[_<sensor>]_thermal` entries onto logical
/// CPU indices using `/sys/devices/system/cpu/cpuN/topology/{cluster_id,core_id}`.
fn build_qcom_core_map(cpu_root: &Path, cpu_multi: &[(String, String)]) -> Vec<(usize, Vec<String>)> {
    let mut cpus: Vec<(usize, u64, u64)> = parse::cpu_numbers(&sys::list_dir(cpu_root))
        .into_iter()
        .filter_map(|cpu| {
            let topo = |f: &str| sys::read_small(cpu_root.join(format!("cpu{cpu}/topology/{f}"))).and_then(|s| parse::parse_u64(&s));
            let core = topo("core_id")?;
            let cluster = topo("cluster_id").filter(|&c| c < 65535).or_else(|| topo("physical_package_id")).unwrap_or(0);
            Some((cpu, cluster, core))
        })
        .collect();
    cpus.sort_unstable_by_key(|&(cpu, _, _)| cpu);
    let mut out = Vec::new();
    for (cpu, cluster, core) in cpus {
        let paths: Vec<String> = cpu_multi
            .iter()
            .filter_map(|(name, path)| {
                let (c, k) = sensors::parse_qcom_cpu_core_sensor(name)?;
                (c == cluster && k == core).then(|| path.clone())
            })
            .collect();
        if !paths.is_empty() {
            out.push((cpu, paths));
        }
    }
    out
}

/// Extract rounded GPU temperature (°C) and busy percentage (0..=100) from an
/// amdgpu `gpu_metrics` v2.1+ table (`format_revision == 2`,
/// `content_revision >= 1`), where `temperature_gfx` is in centi-Celsius at
/// offset 4 and `average_gfx_activity` is in centi-percent at offset 28.
fn amd_metrics_v2_temp_busy(b: &[u8]) -> (Option<i64>, Option<i64>) {
    if b.len() < 64 || b[2] != 2 || b[3] == 0 {
        return (None, None);
    }
    let rd = |off: usize| u16::from_le_bytes([b[off], b[off + 1]]);
    let raw_t = rd(4);
    let raw_u = rd(28);
    let temp = (raw_t > 0 && raw_t != 0xFFFF).then(|| (i64::from(raw_t) + 50) / 100);
    let busy = (raw_u <= 10_000).then(|| (i64::from(raw_u) + 50) / 100);
    (temp, busy)
}

fn sample_amd_gpu(a: &mut AmdState, s: &mut Sample, medium_tick: bool) {
    if medium_tick {
        a.vram_last = a.vram.as_ref().and_then(read_u64).map(|v| (v >> 20) as i64);
        a.gtt_last = a.gtt.as_ref().and_then(read_u64).map(|v| (v >> 20) as i64);
    }
    // the sizes were read once: not written for a GPU that stopped answering
    if let Some(v) = a.vram_last {
        s.set(a.ids[1], v);
    }
    if a.vram.is_none() || a.vram_last.is_some() {
        s.set(a.ids[2], (a.vram_total >> 20) as i64);
    }
    if let Some(v) = a.gtt_last {
        s.set(a.ids[3], v);
    }
    if a.gtt.is_none() || a.gtt_last.is_some() {
        s.set(a.ids[4], (a.gtt_total >> 20) as i64);
    }

    let mut busy = None;
    let mut temp = None;
    let mut pw = None;
    if a.apu
        && let Some(f) = &a.metrics
    {
        let mut mb = [0u8; 512];
        let bytes = pread_one(f, &mut mb).unwrap_or(&[]);
        if let Some(sp) = parse::parse_gpu_metrics_v2(bytes) {
            pw = sp.socket;
            s.set_f(a.ids[6], 10, sp.cpu);
            match sp.gfx {
                Some(gfx) => {
                    s.set_f(a.ids[8], 10, gfx);
                    s.set_f(a.ids[7], 10, (sp.soc - gfx).max(0.0));
                }
                None => s.set_f(a.ids[7], 10, sp.soc),
            }
            (temp, busy) = amd_metrics_v2_temp_busy(bytes);
        }
    }
    if busy.is_none() {
        busy = a.busy.as_ref().and_then(read_u64).map(|v| v.min(i64::MAX as u64) as i64);
    }
    if temp.is_none() {
        temp = a.temp.as_ref().and_then(read_temp);
    }
    if pw.is_none() {
        pw = a.power.as_ref().and_then(read_u64).map(|v| v as f64 / 1e6);
    }
    if let Some(v) = busy {
        s.set(a.ids[0], v);
    }
    if let Some(v) = temp {
        s.set(a.ids[9], v);
    }
    if let Some(v) = pw {
        s.set_f(a.ids[5], 10, v);
    }
}

#[derive(Default)]
struct Ids {
    cpu: u32,
    usr: u32,
    sys: u32,
    iow: u32,
    nice: u32,
    irq: u32,
    /// registered once the hypervisor has taken any time
    steal: Option<u32>,
    ctxt: u32,
    intr: u32,
    /// estab retrans active passive
    tcp: [u32; 4],
    load1: u32,
    load5: u32,
    load15: u32,
    mhz: u32,
    mhz_e: Option<u32>,
    mhz_p: Option<u32>,
    mhz_s: Option<u32>,
    run: u32,
    blk: u32,
    threads: u32,
    forks: u32,
    psi: [u32; 6],
    /// stall.* ms/s, same order as psi
    stall: [u32; 6],
    cmax: u32,
    cbusy: u32,
    mtotal: u32,
    mavail: u32,
    mused: u32,
    mcache: u32,
    mfree: u32,
    mwired: u32,
    mapp: u32,
    mdirty: u32,
    mwback: u32,
    mslab: u32,
    /// mem.huge, mem.hugefree: only where huge pages are set aside
    mhuge: Option<[u32; 2]>,
    swused: u32,
    swtotal: u32,
    swin: u32,
    swout: u32,
    majflt: u32,
    zorig: u32,
    zmem: u32,
    arc: u32,
    archit: u32,
    pkg: Option<u32>,
    rapl_core: Option<u32>,
    rapl_dram: Option<u32>,
    rapl_psys: Option<u32>,
    cpu_e: Option<u32>,
    cpu_p: Option<u32>,
    cpu_s: Option<u32>,
    procs: u32,
}

impl Ids {
    fn add_rapl(&mut self, reg: &mut Registry, domains: parse::RaplDomains) {
        if domains.pkg {
            self.pkg = Some(reg.add("p.pkg", 10));
        }
        if domains.core {
            self.rapl_core = Some(reg.add("p.core", 10));
        }
        if domains.dram {
            self.rapl_dram = Some(reg.add("p.dram", 10));
        }
        if domains.psys {
            self.rapl_psys = Some(reg.add("p.psys", 10));
        }
    }

    fn sample_rapl(&self, s: &mut Sample, watts: parse::RaplWatts) {
        if let (Some(id), Some(v)) = (self.pkg, watts.pkg) {
            s.set_f(id, 10, v);
        }
        if let (Some(id), Some(v)) = (self.rapl_core, watts.core) {
            s.set_f(id, 10, v);
        }
        if let (Some(id), Some(v)) = (self.rapl_dram, watts.dram) {
            s.set_f(id, 10, v);
        }
        if let (Some(id), Some(v)) = (self.rapl_psys, watts.psys) {
            s.set_f(id, 10, v);
        }
    }
}

pub struct Linux {
    pub nv: Option<Nvml>,
    nv_reload: nvml::Reload,
    /// PCI address -> N of `gN`, for every GPU seen in this run
    nv_known: Vec<(String, usize)>,
    buf: Vec<u8>,
    /// refreshed on the rate tick
    held: Held,
    /// the last two rate ticks
    last_rate: [Option<u64>; 2],
    /// what did not fit its cap (`truncated` in the info)
    truncated: Vec<&'static str>,
    /// total ticks, context switches and interrupts at the last rate tick
    stat_prev: Option<(CpuTicks, u64, u64)>,
    f_snmp: Option<File>,
    tcp_prev: Option<parse::TcpCounters>,
    cores_prev: Vec<CpuTicks>,
    cores_cur: Vec<CpuTicks>,
    /// Per-core tier (`b'E'`, `b'P'`, `b'S'`) when heterogeneous, empty when homogeneous.
    core_tiers: Vec<u8>,
    ncores: usize,
    total_prev: Option<CpuTicks>,
    forks_prev: Option<u64>,
    prev_ns: u64,
    f_stat: Option<File>,
    f_load: Option<File>,
    f_mem: Option<File>,
    f_vm: Option<File>,
    f_disk: Option<File>,
    f_net: Option<File>,
    f_psi: [Option<File>; 3],
    psi_prev: [[Option<u64>; 2]; 3],
    vm_prev: Option<parse::VmStat>,
    f_arc: Option<File>,
    arc_prev: Option<parse::Arc>,
    zram: Vec<File>,
    disks: Vec<DiskState>,
    nets: Vec<NetState>,
    temps: Vec<TempState>,
    /// `drm_cards` at the last rescan, and the AMD and Intel GPUs seen
    drm_sig: Vec<(String, u64)>,
    amd: Vec<AmdState>,
    amd_known: Vec<String>,
    intel: Vec<IntelGpuState>,
    intel_known: Vec<String>,
    /// Qualcomm Adreno GPUs discovered via `/sys/class/devfreq` (`qN.*`)
    adreno: Vec<AdrenoState>,
    /// Unprivileged `msm` DRM `fdinfo` scanner for real Adreno GPU busy % and resident memory
    msm_scan: Option<MsmGpuScan>,
    /// Optional Tier-1 `bedside-read` helper (or direct debugfs) for Hexagon NPU `cdsp` and global `msm` GEM memory
    qcom: QcomDebug,
    /// Qualcomm multi-zone GPU thermal files (maximum -> `q0.t`, cached on `medium_tick`)
    adreno_temps: Vec<File>,
    adreno_temp_last: Option<i64>,
    /// Qualcomm Hexagon NPU (HVX/HMX) thermal files (maximum -> `t.npu`, cached on `medium_tick`)
    npu_temps: Vec<File>,
    npu_temp_last: Option<i64>,
    npu_temp_id: Option<u32>,
    /// Qualcomm Hexagon NPU active utilization % (`npu.u`) from `qcom_stats/cdsp`
    npu_u_id: Option<u32>,
    /// Qualcomm Hexagon CDSP remoteproc `state` file (for sensors panel + `npu=` info)
    cdsp_state: Option<File>,
    /// Qualcomm multi-zone CPU thermal files (maximum -> `t.cpu`)
    cpu_multi_files: Vec<File>,
    cpu_multi_id: Option<u32>,
    /// Qualcomm per-core thermal sensors: `(cpu_idx, t.c.N id, files, last_max)`
    qcom_core_temps: Vec<(usize, u32, Vec<File>, Option<i64>)>,
    /// this is a container's network namespace
    in_container: bool,
    nv_ids: Vec<[u32; 14]>,
    /// held between slow ticks: limit, fan, pstate, enc, dec
    nv_slow: Vec<[Option<f64>; 5]>,
    /// held between medium ticks: memory used, total (bytes)
    nv_mem: Vec<(Option<u64>, Option<u64>)>,
    last_slow_dev: Option<u64>,
    nv_paged: usize,
    rapl: Rapl,
    last_scan: u64,
    last_slow: Option<u64>,
    cpu_name: String,
    fs: Fs,
    boot_time: Option<i64>,
    /// CPU frequency: CPU number and scaling_cur_freq (kHz), else /proc/cpuinfo
    freq: Vec<(usize, File)>,
    f_cpuinfo: Option<File>,
    mhz_last: Option<f64>,
    mhz_tiers_last: [Option<f64>; 3],
    media_codec: Option<MediaCodecState>,
    cooling: Vec<CoolingState>,
    thermal_id: Option<u32>,
    thermal_last: Option<i64>,
    last_medium: Option<u64>,
    /// Intel coretemp "Core K" inputs and their last values
    ct_files: Vec<File>,
    ct_last: Vec<Option<i64>>,
    /// per logical CPU: (coretemp slot, t.c.N series id); slot usize::MAX = none
    ct_of_cpu: Vec<(usize, u32)>,
    ct_scanned: bool,
    id: Ids,
    core_ids: Vec<u32>,
    prof: Prof<9>,
    /// every hwmon reading, for the sensors panel; board temperatures and
    /// chassis fans also become series (t.board, fan.N)
    hw: Hwmon,
    module_ids: Option<[u32; 4]>,
    /// Single-rail I2C INA2xx hardware power monitor (`p.module`)
    ina_power_id: Option<u32>,
    /// Raspberry Pi 4 software power model state (active only when no hardware
    /// power monitor is present)
    pi4_model: Option<Pi4Model>,
    /// `(p.sys, p.cpu, Option<p.gpu>)` series ids for the Pi 4 power model
    pi4_ids: Option<(u32, u32, Option<u32>)>,
    pi4_periph: PeriphState,
    pi4_wall_last: Option<f64>,
    /// Raspberry Pi VideoCore `/dev/vcio` mailbox client (direct or `bedside-vcio`)
    vcio: vcio::Vcio,
    vcio_last: VcioReading,
    orin_gpu_temp: Option<File>,
    jetson_load: Option<(u32, File)>,
    board_id: Option<u32>,
    fan_ids: Vec<(u32, usize)>,
    batt_id: Option<u32>,
    /// batt (%), ac (0/1) and batt.min (to empty, or to full when on AC)
    batt_ids: Option<[u32; 3]>,
    /// the battery's uevent, kept open (see `battery`), and its reading
    /// from the last slow tick
    batt_file: Option<sensors::BatteryFile>,
    batt_last: Option<sensors::Battery>,
    /// `sensors::hwmon_sig` at the last rescan (None: not scanned yet)
    hw_sig: Option<Vec<(String, u64)>>,
    /// /proc/net/wireless: wifi.rssi and wifi.noise (dBm), registered once a
    /// wireless interface reports a level, refreshed every 10 s on `slow_tick`.
    wifi: WifiState,
    /// device-tree board name (ARM boards: "Raspberry Pi 4 Model B Rev 1.2")
    board: Option<String>,
    /// Broadcom V3D (Raspberry Pi 4/5): gpu_stats, reusable queue buffers, v0.u id
    v3d: Option<V3dState>,
    /// Raspberry Pi firmware under-voltage alarm (rpi_volt in0_lcrit_alarm), pi.uv id
    uv: Option<(File, u32)>,
    /// when the under-voltage alarm was last seen set (monotonic ns: a
    /// Pi without a clock battery steps its wall clock at NTP sync)
    uv_last: Option<u64>,
    /// Linux container cgroup v2 handle (None on bare-metal/VM hosts)
    cgroup: Option<ContainerCgroup>,
    /// Host total physical memory in bytes from `/proc/meminfo` (for comparing
    /// against cgroup v2 `memory.max` in `info()` and `sample_mem()`)
    host_mem_bytes: u64,
    /// Storage health (F-13): ZFS pool state, mdraid state, and NVMe/SATA SMART.
    storage_health: super::storage_health::StorageHealth,
}

#[derive(Clone, Copy)]
struct WifiLast {
    rssi: Option<i64>,
    noise: Option<i64>,
    rate: Option<f64>,
    cca: Option<f64>,
}

struct WifiState {
    file: Option<File>,
    nl: Option<Nl80211>,
    nl_tried: bool,
    ids: Option<[u32; 2]>,
    rate_id: Option<u32>,
    cca_id: Option<u32>,
    /// `(ifindex, freq_mhz, active_ms, busy_ms)` baseline; reset if iface or channel changes.
    prev_survey: Option<(u32, Option<u32>, u64, u64)>,
    channel: String,
    last: Option<WifiLast>,
}

/// Broadcom V3D `gpu_stats` state with reusable per-queue runtime buffers
/// (zero per-tick heap allocations).
struct V3dState {
    file: File,
    prev_ts: Option<u64>,
    prev_run: Vec<u64>,
    cur_run: Vec<u64>,
    id: u32,
}

fn open(path: impl AsRef<Path>) -> Option<File> {
    File::open(path).ok()
}

/// /proc and /sys text is ASCII; tolerate stray bytes rather than drop the read.
fn text(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or_else(|e| std::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or(""))
}

fn read_text<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    pread_all(f.as_ref()?, buf).map(text)
}

fn read_text_one<'a>(f: &Option<File>, buf: &'a mut [u8]) -> Option<&'a str> {
    pread_one(f.as_ref()?, buf).map(text)
}

/// A sysfs file holding one unsigned number.
fn read_u64(f: &File) -> Option<u64> {
    let mut b = [0u8; 64];
    parse::parse_u64_trimmed(pread_one(f, &mut b)?)
}

/// A sysfs file holding one signed number.
fn read_i64(f: &File) -> Option<i64> {
    let mut b = [0u8; 64];
    parse::parse_i64_bytes(pread_one(f, &mut b)?)
}

/// A sysfs temperature (millidegrees) in whole degrees, rounded.
fn read_temp(f: &File) -> Option<i64> {
    read_i64(f).map(|v| v.saturating_add(500).div_euclid(1000))
}

const ORIN_GPU: &str = "Orin (nvgpu)";

/// The platform bus links to each bound device regardless of its address
/// or nesting under host1x. Never guess between multiple integrated GPUs.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
fn jetson_load(drivers: &Path) -> Option<File> {
    let mut device = None;
    for driver in ["gk20a", "nvgpu"] {
        let Ok(entries) = std::fs::read_dir(drivers.join(driver)) else { continue };
        for entry in entries.flatten() {
            if entry.file_name() == "module" || !entry.path().is_dir() {
                continue;
            }
            if device.replace(entry.path()).is_some() {
                return None;
            }
        }
    }
    open(device?.join("load"))
}

/// Only a single nvgpu entry may use the platform counter. A discrete
/// GPU can precede it in NVML's enumeration.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
fn jetson_index<'a>(names: impl Iterator<Item = &'a str>) -> Option<usize> {
    let mut integrated = names.enumerate().filter(|(_, name)| name.ends_with("(nvgpu)"));
    let (index, _) = integrated.next()?;
    integrated.next().is_none().then_some(index)
}

fn jetson_percent(file: &File) -> Option<i64> {
    let load = read_u64(file)?;
    (load <= 1000).then(|| ((load + 5) / 10) as i64)
}

fn gpu_util(g: &nvml::Stats, load: Option<&File>) -> Option<i64> {
    if let Some(percent) = g.util.filter(|&v| v <= 100) {
        return Some(i64::from(percent));
    }
    if g.suspended {
        return None;
    }
    jetson_percent(load?)
}

fn exists(p: &str) -> bool {
    Path::new(p).exists()
}

impl Linux {
    /// Active NVIDIA NVML handle, for per-process GPU queries.
    pub fn nvml(&self) -> Option<&Nvml> {
        self.nv.as_ref()
    }

    pub fn new(reg: &mut Registry) -> io::Result<Linux> {
        let mut l = Linux {
            nv: None,
            nv_reload: Default::default(),
            nv_known: Vec::new(),
            buf: vec![0; 256 * 1024],
            held: Held::default(),
            last_rate: [None; 2],
            truncated: Vec::new(),
            stat_prev: None,
            f_snmp: open("/proc/net/snmp"),
            tcp_prev: None,
            cores_prev: Vec::new(),
            cores_cur: Vec::new(),
            core_tiers: detect_core_tiers_in(Path::new("/sys/devices/system/cpu")),
            ncores: 0,
            total_prev: None,
            forks_prev: None,
            prev_ns: 0,
            f_stat: open("/proc/stat"),
            f_load: open("/proc/loadavg"),
            f_mem: open("/proc/meminfo"),
            f_vm: open("/proc/vmstat"),
            f_disk: open("/proc/diskstats"),
            f_net: open("/proc/net/dev"),
            f_psi: [open("/proc/pressure/cpu"), open("/proc/pressure/memory"), open("/proc/pressure/io")],
            psi_prev: [[None; 2]; 3],
            vm_prev: None,
            f_arc: open("/proc/spl/kstat/zfs/arcstats"),
            arc_prev: None,
            zram: Vec::new(),
            disks: Vec::new(),
            nets: Vec::new(),
            temps: Vec::new(),
            drm_sig: Vec::new(),
            amd: Vec::new(),
            amd_known: Vec::new(),
            intel: Vec::new(),
            intel_known: Vec::new(),
            adreno: Vec::new(),
            msm_scan: None,
            qcom: QcomDebug::new_inactive(),
            adreno_temps: Vec::new(),
            adreno_temp_last: None,
            npu_temps: Vec::new(),
            npu_temp_last: None,
            npu_temp_id: None,
            npu_u_id: None,
            cdsp_state: discover_qcom_cdsp_state(Path::new("/sys/class/remoteproc")).and_then(open),
            cpu_multi_files: Vec::new(),
            cpu_multi_id: None,
            qcom_core_temps: Vec::new(),
            in_container: false,
            nv_ids: Vec::new(),
            nv_slow: Vec::new(),
            nv_mem: Vec::new(),
            last_slow_dev: None,
            nv_paged: 0,
            rapl: Rapl::new_inactive(),
            last_scan: 0,
            last_slow: None,
            cpu_name: String::new(),
            fs: Fs::default(),
            boot_time: None,
            freq: Vec::new(),
            f_cpuinfo: None,
            mhz_last: None,
            mhz_tiers_last: [None; 3],
            media_codec: None,
            cooling: Vec::new(),
            thermal_id: None,
            thermal_last: None,
            last_medium: None,
            ct_files: Vec::new(),
            ct_last: Vec::new(),
            ct_of_cpu: Vec::new(),
            ct_scanned: false,
            id: Ids::default(),
            core_ids: Vec::new(),
            prof: Prof::new(PHASES, sys::mono_ns),
            hw: Hwmon::default(),
            module_ids: None,
            ina_power_id: None,
            pi4_model: None,
            pi4_ids: None,
            pi4_periph: PeriphState::default(),
            pi4_wall_last: None,
            vcio: vcio::Vcio::new_inactive(),
            vcio_last: VcioReading::default(),
            orin_gpu_temp: None,
            jetson_load: None,
            board_id: None,
            fan_ids: Vec::new(),
            batt_id: None,
            batt_ids: None,
            batt_file: None,
            batt_last: None,
            hw_sig: None,
            wifi: WifiState {
                file: open("/proc/net/wireless"),
                nl: None,
                nl_tried: false,
                ids: None,
                rate_id: None,
                cca_id: None,
                prev_survey: None,
                channel: String::new(),
                last: None,
            },
            board: None,
            v3d: None,
            uv: None,
            uv_last: None,
            cgroup: ContainerCgroup::detect(),
            host_mem_bytes: 0,
            storage_health: super::storage_health::StorageHealth::default(),
        };
        l.in_container = l.cgroup.is_some() || cgroup::has_container_marker(Path::new("/"), Path::new("/proc"));
        l.register_fixed(reg);
        l.read_cpu_name();
        l.open_freq(reg);
        l.load_nvml(reg);
        let now_ns = sys::mono_ns();
        l.rapl = Rapl::new(now_ns);
        if l.rapl.mode != Mode::None {
            l.add_rapl(reg);
        }
        l.pi4_model = l.board.as_deref().and_then(rpi_power::parse_pi4_model);
        if l.board.as_deref().is_some_and(|b| b.starts_with("Raspberry Pi")) {
            l.vcio = vcio::Vcio::new(now_ns);
            if l.vcio.mode != vcio::Mode::None {
                l.vcio_last = l.vcio.read(now_ns);
            }
        }
        if l.pi4_model.is_some() {
            l.pi4_periph = rpi_power::probe_peripherals_in(Path::new("/sys"));
        }
        l.rescan(reg, now_ns);
        let has_qcom = !l.adreno.is_empty() || l.cdsp_state.is_some() || !l.npu_temps.is_empty();
        if has_qcom {
            l.qcom = QcomDebug::new(true, now_ns);
            if l.qcom.has_cdsp && l.npu_u_id.is_none() {
                l.npu_u_id = Some(reg.add("npu.u", 1));
            }
        }
        if let Some((act, susp)) = discover_media_codec_in(Path::new("/sys/class/video4linux"))
            && let (Some(fa), Some(fs)) = (open(act), open(susp))
        {
            l.media_codec = Some(MediaCodecState { active_ms: fa, suspended_ms: fs, prev_pm: None, id_dec: reg.add("media.dec", 1), last_pct: None });
        }
        l.cooling = discover_cooling_devices_in(Path::new("/sys/class/thermal"));
        if !l.cooling.is_empty() {
            l.thermal_id = Some(reg.add("thermal", 1));
        }
        l.last_scan = now_ns;
        Ok(l)
    }

    /// Load NVML (again) and register its GPUs' series. The old handles are
    /// closed first: while they are open the driver cannot be unloaded.
    fn load_nvml(&mut self, reg: &mut Registry) {
        self.nv = None;
        self.nv_ids.clear();
        self.nv_slow.clear();
        self.nv_mem.clear();
        let Some(mut nv) = Nvml::load() else { return };
        nv.keep_slots(&mut self.nv_known);
        let _ = nv.read(0, true, true);
        self.nv_paged = Nvml::page_out_init_memory();
        const NAMES: [&str; 14] = ["u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps", "enc", "dec"];
        for i in 0..nv.n() {
            let slot = nv.slot(i);
            let mut ids = [0u32; 14];
            for (k, n) in NAMES.iter().enumerate() {
                ids[k] = reg.add(&format!("g{slot}.{n}"), if k == 4 { 10 } else { 1 });
            }
            self.nv_ids.push(ids);
            self.nv_slow.push([None; 5]);
            self.nv_mem.push((None, None));
        }
        if nv.over {
            self.truncate("gpus", nvml::MAX_DEVS);
        }
        self.nv = Some(nv);
    }

    /// Note, and log the first time, that only `max` of something are recorded.
    fn truncate(&mut self, what: &'static str, max: usize) {
        if !self.truncated.contains(&what) {
            crate::elog!("this machine has more {what} than the {max} bedside records; the rest are left out");
            self.truncated.push(what);
        }
    }

    fn add_rapl(&mut self, reg: &mut Registry) {
        self.id.add_rapl(reg, self.rapl.domains());
    }

    fn register_fixed(&mut self, r: &mut Registry) {
        let id = &mut self.id;
        id.cpu = r.add("cpu", 10);
        id.usr = r.add("cpu.usr", 1);
        id.sys = r.add("cpu.sys", 1);
        id.iow = r.add("cpu.iow", 1);
        id.nice = r.add("cpu.nice", 1);
        id.irq = r.add("cpu.irq", 10);
        id.ctxt = r.add("ctxt", 1);
        id.intr = r.add("intr", 1);
        id.load1 = r.add("load1", 100);
        id.load5 = r.add("load5", 100);
        id.load15 = r.add("load15", 100);
        id.run = r.add("procs.run", 1);
        id.blk = r.add("procs.blk", 1);
        id.threads = r.add("procs.threads", 1);
        id.forks = r.add("forks", 1);
        for (i, n) in ["psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"].iter().enumerate() {
            id.psi[i] = r.add(n, 1);
        }
        id.mtotal = r.add("mem.total", 1);
        id.mavail = r.add("mem.avail", 1);
        id.mused = r.add("mem.used", 1);
        id.mcache = r.add("mem.cache", 1);
        id.mfree = r.add("mem.free", 1);
        id.mwired = r.add("mem.wired", 1);
        id.mapp = r.add("mem.app", 1);
        id.mdirty = r.add("mem.dirty", 1);
        id.mwback = r.add("mem.wback", 1);
        id.mslab = r.add("mem.slab", 1);
        if self.f_snmp.is_some() {
            id.tcp = [r.add("tcp.estab", 1), r.add("tcp.retrans", 100), r.add("tcp.active", 100), r.add("tcp.passive", 100)];
        }
        id.swused = r.add("swap.used", 1);
        id.swtotal = r.add("swap.total", 1);
        id.swin = r.add("swap.in", 1);
        id.swout = r.add("swap.out", 1);
        id.majflt = r.add("majflt", 1);
        id.procs = r.add("procs", 1);
        if self.f_arc.is_some() {
            id.arc = r.add("arc.size", 1);
            id.archit = r.add("arc.hit", 1);
        }
        id.cmax = r.add("cpu.max", 10);
        id.cbusy = r.add("cpu.nbusy", 1);
        if self.core_tiers.contains(&b'E') {
            id.cpu_e = Some(r.add("cpu.e", 1));
        }
        if self.core_tiers.contains(&b'P') {
            id.cpu_p = Some(r.add("cpu.p", 1));
        }
        if self.core_tiers.contains(&b'S') {
            id.cpu_s = Some(r.add("cpu.s", 1));
        }
        // kernels without PSI (or with psi=0) get no stall.* series
        if self.f_psi.iter().any(Option::is_some) {
            for (i, n) in ["stall.cpu", "stall.cpu.f", "stall.mem", "stall.mem.f", "stall.io", "stall.io.f"].iter().enumerate() {
                id.stall[i] = r.add(n, 1);
            }
        }
    }

    fn open_freq(&mut self, reg: &mut Registry) {
        // an offline CPU has no cpufreq: look at every one there is
        for cpu in parse::cpu_numbers(&sys::list_dir("/sys/devices/system/cpu")) {
            if let Some(f) = open(format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq")) {
                self.freq.push((cpu, f));
            }
        }
        if self.freq.is_empty() {
            self.f_cpuinfo = open("/proc/cpuinfo");
            if self.f_cpuinfo.is_none() {
                return;
            }
        }
        self.id.mhz = reg.add("cpu.mhz", 1);
        if !self.freq.is_empty() {
            if self.core_tiers.contains(&b'E') {
                self.id.mhz_e = Some(reg.add("cpu.e.mhz", 1));
            }
            if self.core_tiers.contains(&b'P') {
                self.id.mhz_p = Some(reg.add("cpu.p.mhz", 1));
            }
            if self.core_tiers.contains(&b'S') {
                self.id.mhz_s = Some(reg.add("cpu.s.mhz", 1));
            }
        }
    }

    fn read_mhz(&self, buf: &mut [u8]) -> (Option<f64>, [Option<f64>; 3]) {
        if !self.freq.is_empty() {
            let (mut sum, mut n) = (0f64, 0usize);
            let mut tsum = [0f64; 3];
            let mut tn = [0usize; 3];
            for &(cpu, ref f) in &self.freq {
                let Some(v) = read_u64(f) else { continue };
                let khz = v as f64;
                sum += khz;
                n += 1;
                if let Some(ti) = match self.core_tiers.get(cpu).copied() {
                    Some(b'E') => Some(0),
                    Some(b'P') => Some(1),
                    Some(b'S') => Some(2),
                    _ => None,
                } {
                    tsum[ti] += khz;
                    tn[ti] += 1;
                }
            }
            let tiers = std::array::from_fn(|i| (tn[i] > 0).then(|| tsum[i] / tn[i] as f64 / 1000.0));
            return ((n > 0).then(|| sum / n as f64 / 1000.0), tiers);
        }
        (parse::parse_cpuinfo_mhz(read_text(&self.f_cpuinfo, buf).unwrap_or("")), [None; 3])
    }

    /// Map coretemp "Core K" inputs of package P to the logical CPUs whose
    /// topology says (package P, core K). AMD k10temp has no per-core value.
    fn scan_core_temps(&mut self, reg: &mut Registry, hw: &str) {
        let dir = format!("{}/{hw}", self.hw.root);
        // package index from the device name "coretemp.P"
        let pkg: u64 = std::fs::read_link(format!("{dir}/device"))
            .ok()
            .and_then(|t| {
                let base = t.file_name()?.to_str()?.to_string();
                let dot = base.rfind('.')?;
                Some(base[dot + 1..].parse().unwrap_or(0))
            })
            .unwrap_or(0);
        // an offline CPU has no topology; the others keep their numbers
        let cpus: Vec<(usize, u64)> = parse::cpu_numbers(&sys::list_dir("/sys/devices/system/cpu"))
            .into_iter()
            .filter_map(|cpu| {
                let topo = |f: &str| sys::read_small(format!("/sys/devices/system/cpu/cpu{cpu}/topology/{f}")).and_then(|s| parse::parse_u64(&s));
                let core = topo("core_id")?;
                (topo("physical_package_id").unwrap_or(0) == pkg).then_some((cpu, core))
            })
            .collect();
        // core numbers, and with them the label files, have gaps
        for file in sys::list_dir(&dir) {
            let Some(k) = file.strip_prefix("temp").and_then(|f| f.strip_suffix("_label")) else { continue };
            let Some(core) = sys::read_small(format!("{dir}/{file}")).and_then(|l| parse::core_label(&l)) else { continue };
            if self.ct_files.len() == MAX_CORETEMPS {
                self.truncate("core temperatures", MAX_CORETEMPS);
                return;
            }
            let Some(f) = open(format!("{dir}/temp{k}_input")) else { continue };
            let slot = self.ct_files.len();
            self.ct_files.push(f);
            self.ct_last.push(None);
            for &(cpu, _) in cpus.iter().filter(|c| c.1 == u64::from(core)) {
                if cpu >= self.ct_of_cpu.len() {
                    self.ct_of_cpu.resize(cpu + 1, (usize::MAX, 0));
                }
                self.ct_of_cpu[cpu] = (slot, reg.add(&format!("t.c.{cpu}"), 1));
            }
        }
    }

    fn read_cpu_name(&mut self) {
        if let Some(f) = open("/proc/stat") {
            let mut b = vec![0u8; 65536];
            self.boot_time = pread_all(&f, &mut b).and_then(|t| parse::parse_btime(&String::from_utf8_lossy(t)));
        }
        let text = File::open("/proc/cpuinfo").ok().and_then(|f| {
            let mut b = vec![0u8; 16384];
            pread_all(&f, &mut b).map(|t| String::from_utf8_lossy(t).into_owned())
        });
        self.cpu_name = text
            .as_deref()
            .and_then(|t| {
                t.split('\n')
                    .filter(|l| l.starts_with("model name"))
                    .find_map(|l| l.find(':').map(|c| clean_cpu_name(l[c + 1..].trim_matches(' '))))
                    .or_else(|| std::fs::read("/proc/device-tree/compatible").ok().and_then(|b| parse::qcom_soc_name(&b).map(str::to_string)))
                    .or_else(|| parse::arm_cpu_name(t))
            })
            .unwrap_or_else(|| "CPU".into());
        self.board = std::fs::read("/proc/device-tree/model").ok().and_then(|b| parse::dt_model(&b));
    }

    // ------------------------------------------------------------ discovery

    /// `now_ns` is the timestamp the minute gate in `sample` records.
    fn rescan(&mut self, reg: &mut Registry, now_ns: u64) {
        // Read /sys/block once for both disk and zram discovery.
        let blocks = sys::list_dir("/sys/block");
        self.scan_disks(reg, &blocks);
        self.scan_nets(reg);
        // hwmon: reopen every file only when a chip came, went or was
        // re-created since the last scan
        let hw_changed = hwmon_changed(&mut self.hw_sig, &self.hw.root);
        if hw_changed {
            self.scan_temps(reg);
            self.ct_scanned = true; // coretemp inputs are fixed; map them once
        }
        if self.zram.is_empty() {
            self.scan_zram(reg, &blocks);
        }
        // a driver that came up after the daemon, or a GPU that returned
        let nv_n = self.nv.as_ref().map_or(0, Nvml::n);
        if nv_n < self.nv_known.len().max(1) && Nvml::driver_loaded() && self.nv_reload.due(now_ns) {
            self.load_nvml(reg);
        }
        // the GPUs' files are opened anew when a card came, went or was
        // re-created; a family not found yet is looked for each time
        let cards = drm_cards("/sys/class/drm");
        if cards != self.drm_sig {
            self.amd.clear();
            self.intel.clear();
            self.v3d = None;
            self.drm_sig = cards;
        }
        if !self.drm_sig.is_empty() && (self.amd.is_empty() || self.intel.is_empty() || self.v3d.is_none()) {
            let names: Vec<String> = self.drm_sig.iter().map(|c| c.0.clone()).collect();
            self.scan_amd(reg, &names);
            self.scan_intel(reg, &names);
            self.scan_v3d(reg, &names);
        }
        if self.adreno.is_empty() {
            self.scan_adreno(reg);
        } else if hw_changed
            && !self.adreno_temps.is_empty()
            && let Some(g) = self.adreno.first_mut()
            && g.id_t.is_none()
        {
            g.id_t = Some(reg.add(&format!("q{}.t", g.idx), 1));
        }
        #[cfg(target_arch = "aarch64")]
        {
            self.jetson_load = jetson_load(Path::new("/sys/bus/platform/drivers")).and_then(|load| {
                let id = match &self.nv {
                    Some(nv) => self.nv_ids[jetson_index((0..nv.n()).map(|i| nv.dev_name(i)))?][0],
                    None => reg.add("g0.u", 1),
                };
                Some((id, load))
            });
        }
        self.scan_sensors(reg, hw_changed);
        // a missing CPU power helper: one stat per candidate, spawn on change
        if self.rapl.retry(now_ns) {
            self.add_rapl(reg);
        }
        if self.vcio.retry(now_ns) {
            self.vcio_last = self.vcio.read(now_ns);
        }
        self.sync_pi4_power(reg);
        if self.qcom.retry(now_ns) && self.qcom.has_cdsp && self.npu_u_id.is_none() {
            self.npu_u_id = Some(reg.add("npu.u", 1));
        }
        if let Some(cg) = &mut self.cgroup {
            cg.reopen_missing();
        }
    }

    fn has_hw_power(&self) -> bool {
        self.rapl.mode != Mode::None || self.module_ids.is_some() || self.ina_power_id.is_some() || self.amd.iter().any(|a| a.apu)
    }

    /// Enable the Raspberry Pi 4 software power model only when no real
    /// hardware power meter (RAPL, INA3221, INA2xx, AMD APU) is present.
    fn sync_pi4_power(&mut self, reg: &mut Registry) {
        if self.pi4_model.is_none() || self.has_hw_power() {
            self.pi4_ids = None;
            self.pi4_wall_last = None;
            return;
        }
        let want_gpu = self.v3d.is_some();
        match &mut self.pi4_ids {
            Some((_, _, gpu)) => {
                if want_gpu && gpu.is_none() {
                    *gpu = Some(reg.add("p.gpu", 10));
                }
            }
            None => {
                let p_sys = reg.add("p.sys", 10);
                let p_cpu = reg.add("p.cpu", 10);
                let p_gpu = want_gpu.then(|| reg.add("p.gpu", 10));
                self.pi4_ids = Some((p_sys, p_cpu, p_gpu));
            }
        }
    }

    /// Board temperatures and chassis fans become series (t.board, fan.N);
    /// the Orin inputs give p.module and a battery gives batt.w. The rest of hwmon is read only for the panel.
    fn scan_sensors(&mut self, reg: &mut Registry, hw_changed: bool) {
        if hw_changed {
            self.hw.set_core_labels(build_qcom_core_labels(Path::new("/sys/devices/system/cpu"), &self.core_tiers));
            self.hw.scan();
            self.module_ids =
                self.hw.has_orin_power().then(|| ["p.module", "p.module.gpu_soc", "p.module.cpu_cv", "p.module.5v"].map(|name| reg.add(name, 10)));
            self.ina_power_id = (self.module_ids.is_none() && self.hw.has_ina_power()).then(|| reg.add("p.module", 10));
            self.hw.scan_ns = sys::mono_ns();
            self.fan_ids.clear();
            let mut fans = 0;
            for (i, it) in self.hw.items.iter().enumerate() {
                if it.board && self.board_id.is_none() {
                    self.board_id = Some(reg.add("t.board", 1));
                }
                if it.kind == sensors::Kind::Fan && it.group == "fans" {
                    fans += 1;
                    if self.fan_ids.len() < MAX_FANS {
                        self.fan_ids.push((reg.add(&format!("fan.{}", self.fan_ids.len()), 1), i));
                    }
                }
            }
            if fans > MAX_FANS {
                self.truncate("fans", MAX_FANS);
            }
        }
        // the open battery is kept while it answers; else look again
        if self.batt_file.as_ref().is_none_or(|f| f.read().is_none()) {
            self.batt_file = sensors::BatteryFile::find().map(|(f, _)| f);
        }
        if self.batt_id.is_none() && self.batt_file.is_some() {
            self.batt_id = Some(reg.add("batt.w", 10));
            self.batt_ids = Some([reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1)]);
        }
    }

    /// The battery found at the last rescan, read with one pread of its open
    /// uevent; searched for anew if it stops answering.
    fn battery(&mut self) -> Option<sensors::Battery> {
        if let Some(b) = self.batt_file.as_ref().and_then(sensors::BatteryFile::read) {
            return Some(b);
        }
        let (f, b) = sensors::BatteryFile::find()?;
        self.batt_file = Some(f);
        Some(b)
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`).
    pub fn sensor_list(&mut self, reg: &Registry, s: &Sample, out: &mut String) {
        let sval = |id: u32| super::sval(reg, s, id);
        self.hw.refresh_all(sys::mono_ns());
        self.hw.write(out);
        if let Some(cpu) = self.temps.iter().find(|t| t.name == "cpu" && t.path.starts_with("/sys/class/thermal/")) {
            sensors::write_row(out, "cpu", "CPU", "C", sval(cpu.id), None);
        }
        // live only: a series per core would be the largest part of the store
        for (cpu, f) in &self.freq {
            sensors::write_row(out, "frequency", &sensors::cpu_freq_label(&self.core_tiers, *cpu), "MHz", read_u64(f).map(|khz| (khz / 1000) as f64), None);
        }
        if self.rapl.mode != Mode::None {
            if let Some(id) = self.id.pkg {
                sensors::write_row(out, "cpu", "CPU package", "W", sval(id), None);
            }
            if let Some(id) = self.id.rapl_core {
                sensors::write_row(out, "cpu", "CPU cores", "W", sval(id), None);
            }
            if let Some(id) = self.id.rapl_dram {
                sensors::write_row(out, "cpu", "DRAM", "W", sval(id), None);
            }
            if let Some(id) = self.id.rapl_psys {
                sensors::write_row(out, "power", "Platform (psys)", "W", sval(id), None);
            }
        }
        if let Some(nv) = &self.nv {
            for (i, &ids) in self.nv_ids.iter().enumerate().take(nv.n()) {
                let name = nv.dev_name(i);
                sensors::write_row(out, "gpu", &format!("{name} temperature"), "C", sval(ids[6]), None);
                sensors::write_row(out, "gpu", &format!("{name} fan"), "%", sval(ids[10]), Some(100.0));
                sensors::write_row(out, "gpu", &format!("{name} power"), "W", sval(ids[4]), sval(ids[5]));
            }
        }
        for a in self.amd.iter().filter(|a| a.apu) {
            sensors::write_row(out, "power", "APU package", "W", sval(a.ids[5]), None);
            sensors::write_row(out, "power", "APU CPU", "W", sval(a.ids[6]), None);
            sensors::write_row(out, "power", "APU SoC", "W", sval(a.ids[7]), None);
            sensors::write_row(out, "power", "APU GFX", "W", sval(a.ids[8]), None);
        }
        // Hwmon already lists i915/xe temp1_input and power1_*; energy1_input
        // power is computed from microjoule deltas here, so surface it too.
        for g in &self.intel {
            if g.energy_uj.is_some()
                && let Some(pw_id) = g.id_pw
            {
                let name = if g.discrete { "Intel Graphics" } else { "Intel Graphics (integrated)" };
                sensors::write_row(out, "gpu", &format!("{name} power"), "W", sval(pw_id), g.id_pl.and_then(sval));
            }
        }
        if let Some(b) = self.battery() {
            b.write(out);
        }
        if let Some(v) = self.vcio_last.core_volts() {
            sensors::write_row(out, "voltage", "Core", "V", Some(v), None);
        }
        if let Some(c) = self.vcio_last.pmic_celsius() {
            sensors::write_row(out, "board", "PMIC", "C", Some(c), None);
        }
        if self.pi4_ids.is_some() {
            sensors::write_row(out, "power", "Board (est.)", "W", self.pi4_wall_last, None);
        }
        if let Some((_, id)) = self.uv
            && let Some(v) = sval(id)
        {
            let age_s = self.uv_last.map(|t| sys::mono_ns().saturating_sub(t) / 1_000_000_000);
            sensors::write_under_voltage(out, v != 0.0, age_s);
        }
        if let Some(v3d) = &self.v3d {
            sensors::write_row(out, "gpu", "V3D busy", "%", sval(v3d.id), Some(100.0));
        }
        for g in &self.adreno {
            if let Some(id) = g.id_u {
                sensors::write_row(out, "gpu", "Adreno busy", "%", sval(id), Some(100.0));
            }
            if let Some(id) = g.id_sm {
                sensors::write_row(out, "gpu", "Adreno clock", "MHz", sval(id), None);
            }
        }
        if let Some(id) = self.npu_u_id {
            sensors::write_row(out, "npu", "Hexagon NPU busy", "%", sval(id), Some(100.0));
        }
        if let Some(f) = &self.cdsp_state {
            let mut b = [0u8; 32];
            if let Some(raw) = pread_one(f, &mut b) {
                let st = text(raw).trim();
                if !st.is_empty() {
                    sensors::write_text(out, "npu", "Hexagon NPU", st);
                }
            }
        }
        if let Some(mc) = &self.media_codec {
            sensors::write_row(out, "gpu", "Video codec", "%", mc.last_pct.map(|v| v as f64), Some(100.0));
        }
        if !self.cooling.is_empty() {
            let mut any_throttled = false;
            for c in &self.cooling {
                if c.last_cur > 0 {
                    any_throttled = true;
                    let pct = ((c.last_cur as f64 / c.max_state as f64) * 100.0).clamp(0.0, 100.0);
                    sensors::write_row(out, "soc", &c.label, "%", Some(pct), Some(100.0));
                }
            }
            if !any_throttled {
                sensors::write_text(out, "soc", "Thermal throttle", "none");
            }
        }
        write_linux_extra_sensors(
            Path::new("/sys/class/devfreq"),
            Path::new("/sys/class/power_supply"),
            Path::new("/sys/class/backlight"),
            Path::new("/sys/devices/system/cpu"),
            Path::new("/sys/firmware/acpi/platform_profile"),
            out,
        );
        self.storage_health.write_sensors(out);
    }

    fn scan_disks(&mut self, reg: &mut Registry, blocks: &[String]) {
        for d in &mut self.disks {
            d.seen = false;
        }
        for name in blocks {
            const SKIP: [&str; 8] = ["loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"];
            if SKIP.iter().any(|p| name.starts_with(p)) || !exists(&format!("/sys/block/{name}/device")) {
                continue;
            }
            if let Some(d) = self.disks.iter_mut().find(|d| d.name == *name) {
                d.seen = true;
                continue;
            }
            // a disk that is gone makes room; its series keep their ids by name
            if self.disks.len() == MAX_DISKS {
                match self.disks.iter().position(|d| !d.seen && !blocks.contains(&d.name)) {
                    Some(gone) => drop(self.disks.swap_remove(gone)),
                    None => {
                        self.truncate("disks", MAX_DISKS);
                        continue;
                    }
                }
            }
            let ids = super::disk_ids(reg, name);
            let io_ids = [("rio", 10), ("wio", 10), ("await", 100)].map(|(k, scale)| reg.add(&format!("d.{name}.{k}"), scale));
            self.disks.push(DiskState { name: name.clone(), ids, io_ids, prev: None, prev_io: None, seen: true });
        }
        for d in self.disks.iter_mut().filter(|d| !d.seen) {
            (d.prev, d.prev_io) = (None, None);
        }
    }

    fn scan_nets(&mut self, reg: &mut Registry) {
        let Ok(rd) = std::fs::read_dir("/sys/class/net") else { return };
        for n in &mut self.nets {
            n.seen = false;
        }
        let net_root = Path::new("/sys/class/net");
        let names: Vec<String> = rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
        let mut virt = Vec::new();
        for name in &names {
            if let Some(n) = self.nets.iter_mut().find(|n| n.name == *name) {
                n.seen = true;
                if n.kind == "wifi" {
                    n.ifindex = sys::read_small(net_root.join(name).join("ifindex")).and_then(|s| s.parse::<u32>().ok());
                }
                continue;
            }
            match netif::kind(net_root, name, self.in_container) {
                None => {}
                Some(kind) if !netif::capped(kind) => self.add_net(reg, name, kind, &names),
                // one that someone made and never used is left out
                Some(_) if !netif::in_use(net_root, name) => {}
                Some(_) => virt.push(name.clone()),
            }
        }
        let known: Vec<String> = self.nets.iter().filter(|n| netif::capped(n.kind)).map(|n| n.name.clone()).collect();
        for name in netif::admit(&known, virt) {
            if let Some(kind) = netif::kind(net_root, &name, self.in_container) {
                self.add_net(reg, &name, kind, &names);
            }
        }
        for n in self.nets.iter_mut().filter(|n| !n.seen) {
            (n.prev, n.prev_detail) = (None, None);
        }
    }

    /// Record interface `name`; `present` are the interfaces there are now.
    /// At the cap one that is gone makes room, except a virtual one or a tunnel:
    /// those count against their own cap for as long as the daemon runs.
    fn add_net(&mut self, reg: &mut Registry, name: &str, kind: &'static str, present: &[String]) {
        if !netif::capped(kind) && self.nets.iter().filter(|n| !netif::capped(n.kind)).count() >= MAX_NETS {
            match self.nets.iter().position(|n| !netif::capped(n.kind) && !present.contains(&n.name)) {
                Some(gone) => drop(self.nets.swap_remove(gone)),
                None => return self.truncate("interfaces", MAX_NETS),
            }
        }
        let ids = super::net_ids(reg, name);
        let detail = matches!(kind, "ether" | "wifi").then(|| parse::NET_DETAIL.map(|k| reg.add(&format!("n.{name}.{k}"), 100)));
        let ifindex = (kind == "wifi").then(|| sys::read_small(format!("/sys/class/net/{name}/ifindex")).and_then(|s| s.parse::<u32>().ok())).flatten();
        self.nets.push(NetState { name: name.to_string(), kind, ifindex, ids, prev: None, detail, prev_detail: None, seen: true });
    }

    fn scan_temps(&mut self, reg: &mut Registry) {
        let mut found = sensors::temp_sources(&self.hw.root);
        if !found.temps.iter().any(|(name, _)| name == "cpu")
            && let Some(path) = sensors::thermal_zone("/sys/class/thermal", "cpu-thermal")
        {
            found.temps.push(("cpu".into(), path));
        }
        if self.orin_gpu_temp.is_none() && self.nv.as_ref().is_some_and(|nv| (0..nv.n()).any(|i| nv.dev_name(i) == ORIN_GPU)) {
            self.orin_gpu_temp = sensors::thermal_zone("/sys/class/thermal", "gpu-thermal").and_then(open);
        }
        if self.uv.is_none()
            && let Some(base) = &found.rpi_volt
            && let Some(f) = open(format!("{base}/in0_lcrit_alarm"))
        {
            self.uv = Some((f, reg.add("pi.uv", 1)));
        }
        if !self.ct_scanned {
            for hw in &found.coretemp {
                self.scan_core_temps(reg, hw);
            }
        }
        if !sync_temps(&mut self.temps, reg, &found.temps) {
            self.truncate("temperatures", MAX_TEMPS);
        }
        self.cpu_multi_files.clear();
        self.qcom_core_temps.clear();
        if !found.temps.iter().any(|(name, _)| name == "cpu") && !found.cpu_multi.is_empty() {
            for (_, path) in &found.cpu_multi {
                if let Some(f) = open(path) {
                    self.cpu_multi_files.push(f);
                }
            }
            if !self.cpu_multi_files.is_empty() && self.cpu_multi_id.is_none() {
                self.cpu_multi_id = Some(reg.add("t.cpu", 1));
            }
            for (cpu, paths) in build_qcom_core_map(Path::new("/sys/devices/system/cpu"), &found.cpu_multi) {
                let files: Vec<File> = paths.iter().filter_map(open).collect();
                if !files.is_empty() {
                    let id = reg.add(&format!("t.c.{cpu}"), 1);
                    self.qcom_core_temps.push((cpu, id, files, None));
                }
            }
        }
        self.adreno_temps = found.gpu_multi.iter().filter_map(open).collect();
        self.npu_temps = found.npu_multi.iter().filter_map(open).collect();
        if !self.npu_temps.is_empty() && self.npu_temp_id.is_none() {
            self.npu_temp_id = Some(reg.add("t.npu", 1));
        }
    }

    fn scan_zram(&mut self, reg: &mut Registry, blocks: &[String]) {
        if !self.zram.is_empty() {
            return;
        }
        for name in blocks {
            if !name.starts_with("zram") {
                continue;
            }
            if self.zram.len() == MAX_ZRAM {
                self.truncate("zram devices", MAX_ZRAM);
                break;
            }
            if let Some(f) = open(format!("/sys/block/{name}/mm_stat")) {
                self.zram.push(f);
            }
        }
        if !self.zram.is_empty() {
            self.id.zorig = reg.add("zram.orig", 1);
            self.id.zmem = reg.add("zram.mem", 1);
        }
    }

    /// Broadcom V3D (Raspberry Pi 4/5): utilization from the driver's
    /// per-queue runtimes (kernel 6.8+).
    fn scan_v3d(&mut self, reg: &mut Registry, drm_cards: &[String]) {
        if self.v3d.is_some() {
            return;
        }
        for card in drm_cards {
            let dev = format!("/sys/class/drm/{card}/device");
            let drv = std::fs::read_link(format!("{dev}/driver")).ok();
            if drv.as_ref().and_then(|p| p.file_name()).and_then(|s| s.to_str()) != Some("v3d") {
                continue;
            }
            if let Some(file) = open(format!("{dev}/gpu_stats")) {
                self.v3d = Some(V3dState { file, prev_ts: None, prev_run: Vec::with_capacity(8), cur_run: Vec::with_capacity(8), id: reg.add("v0.u", 1) });
                return;
            }
        }
    }

    fn scan_amd(&mut self, reg: &mut Registry, drm_cards: &[String]) {
        if !self.amd.is_empty() {
            return;
        }
        for card in drm_cards {
            let dev = format!("/sys/class/drm/{card}/device");
            if sys::read_small(format!("{dev}/vendor")).as_deref() != Some("0x1002") {
                continue;
            }
            if self.amd.len() == MAX_AMD {
                self.truncate("gpus", MAX_AMD);
                break;
            }
            let pci = card_pci(Path::new("/sys/class/drm"), card);
            let i = gpu_index(&mut self.amd_known, &pci);
            let num = |f: &str| sys::read_small(format!("{dev}/{f}")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0);
            let vram_total = num("mem_info_vram_total");
            let gtt_total = num("mem_info_gtt_total");
            let mut a = AmdState {
                idx: i,
                pci,
                apu: vram_total <= 2 << 30,
                busy: open(format!("{dev}/gpu_busy_percent")),
                vram: open(format!("{dev}/mem_info_vram_used")),
                vram_last: None,
                gtt: open(format!("{dev}/mem_info_gtt_used")),
                gtt_last: None,
                metrics: open(format!("{dev}/gpu_metrics")),
                power: None,
                temp: None,
                vram_total,
                gtt_total,
                ids: [0; 10],
            };
            // hwmon power + temp
            let hdir = format!("{dev}/hwmon");
            if let Some(h) = sys::list_dir(&hdir).into_iter().next() {
                a.power = open(format!("{hdir}/{h}/power1_average")).or_else(|| open(format!("{hdir}/{h}/power1_input")));
                a.temp = open(format!("{hdir}/{h}/temp1_input"));
            }
            const NAMES: [&str; 10] = ["u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"];
            for (k, n) in NAMES.iter().enumerate() {
                if !n.is_empty() {
                    a.ids[k] = reg.add(&format!("a{i}.{n}"), if k == 5 { 10 } else { 1 });
                }
            }
            if a.apu {
                a.ids[5] = reg.add("p.apu", 10);
                a.ids[6] = reg.add("p.apu.cpu", 10);
                a.ids[7] = reg.add("p.apu.soc", 10);
                a.ids[8] = reg.add("p.apu.gfx", 10);
            }
            self.amd.push(a);
        }
    }

    fn scan_intel(&mut self, reg: &mut Registry, drm_cards: &[String]) {
        if !self.intel.is_empty() {
            return;
        }
        let root = Path::new("/sys/class/drm");
        for p in parse::discover_intel_gpus_in(root, drm_cards) {
            let pci = card_pci(root, &p.card);
            let next = self.intel_known.iter().position(|k| *k == pci).unwrap_or(self.intel_known.len());
            // one that offers nothing takes no number
            if let Some(mut g) = open_intel_gpu(&p, next, reg) {
                gpu_index(&mut self.intel_known, &pci);
                g.pci = pci;
                self.intel.push(g);
            }
        }
    }

    fn scan_adreno(&mut self, reg: &mut Registry) {
        if !self.adreno.is_empty() {
            return;
        }
        let found = discover_adreno_in(Path::new("/sys/class/devfreq"));
        for (i, p) in found.iter().enumerate() {
            let has_temp = i == 0 && !self.adreno_temps.is_empty();
            if let Some(g) = open_adreno_gpu(p, i, has_temp, reg) {
                self.adreno.push(g);
            }
        }
        if !self.adreno.is_empty() && self.msm_scan.is_none() {
            self.msm_scan = Some(MsmGpuScan::new());
        }
    }

    // ------------------------------------------------------------ sampling

    pub fn sample(&mut self, reg: &mut Registry, s: &mut Sample) {
        let now_ns = sys::mono_ns();
        let mut pt = self.prof.start();
        if now_ns - self.last_scan >= RESCAN_NS {
            self.rescan(reg, now_ns);
            self.last_scan = now_ns;
        }
        let dt = if self.prev_ns != 0 { (now_ns - self.prev_ns) as f64 / 1e9 } else { 0.0 };
        // CPU frequency, per-core temperatures, and container cgroup v2 limits
        // refresh every 5 s (limits pick up live `docker update` changes via pread).
        let medium_tick = self.last_medium.is_none_or(|t| now_ns - t >= MEDIUM_NS);
        let slow_tick = self.last_slow_dev.is_none_or(|t| now_ns - t >= SLOW_DEV_NS);
        // Seconds since the last rate tick (0: this is the first). The second
        // comes early, so that a new daemon soon has the rates.
        let every = if self.last_rate[1].is_some() { RATE_NS } else { MEDIUM_NS };
        let rate = match self.last_rate[0] {
            None => Some(0.0),
            Some(t) => (now_ns - t >= every).then(|| (now_ns - t) as f64 / 1e9),
        };
        if rate.is_some() {
            self.held.clear();
            self.last_rate = [Some(now_ns), self.last_rate[0]];
        }
        if medium_tick && let Some(cg) = &mut self.cgroup {
            cg.refresh_limits();
        }
        let mut buf = std::mem::take(&mut self.buf);
        self.sample_cpu(reg, s, &mut buf, dt, rate);
        self.prof.mark(5, &mut pt);
        self.sample_psi(s, &mut buf, dt);
        self.prof.mark(6, &mut pt);
        self.sample_mem(reg, s, &mut buf, dt, rate.is_some());
        self.prof.mark(7, &mut pt);
        self.sample_disk_net(s, &mut buf, dt, rate);
        self.held.write(s);
        self.prof.mark(8, &mut pt);

        // temperatures (millidegrees). Only the CPU sensor every sample: NVMe
        // and drive sensors issue device commands (milliseconds of blocking),
        // so they refresh every 10 s.
        let disks = &self.disks;
        let ios = |name: &str| disks.iter().find(|d| d.name == name)?.prev.map(|c| c.rd_ios.wrapping_add(c.wr_ios));
        sample_temps(&mut self.temps, slow_tick, now_ns, ios, s);
        if let Some(id) = self.cpu_multi_id
            && let Some(t) = max_temp(&self.cpu_multi_files)
        {
            s.set(id, t);
        }
        if medium_tick {
            self.npu_temp_last = max_temp(&self.npu_temps);
            self.adreno_temp_last = max_temp(&self.adreno_temps);
        }
        if let (Some(id), Some(t)) = (self.npu_temp_id, self.npu_temp_last) {
            s.set(id, t);
        }
        self.sample_pi(s);
        if let Some(ids) = self.module_ids
            && let Some([gpu, cpu, sys]) = self.hw.sample_orin()
        {
            for (id, watts) in ids.into_iter().zip([gpu + cpu + sys, gpu, cpu, sys]) {
                s.set_f(id, 10, watts);
            }
        } else if let Some(id) = self.ina_power_id
            && let Some(watts) = self.hw.sample_ina_power()
        {
            s.set_f(id, 10, watts);
        }
        if medium_tick {
            self.last_medium = Some(now_ns);
            for (last, f) in self.ct_last.iter_mut().zip(&self.ct_files) {
                *last = read_temp(f);
            }
            for (_, _, files, last) in &mut self.qcom_core_temps {
                *last = max_temp(files);
            }
            if !self.freq.is_empty() || self.f_cpuinfo.is_some() {
                (self.mhz_last, self.mhz_tiers_last) = self.read_mhz(&mut buf);
            }
            if let Some(mc) = &mut self.media_codec {
                if let (Some(act), Some(susp)) = (read_u64(&mc.active_ms), read_u64(&mc.suspended_ms)) {
                    mc.last_pct = mc.prev_pm.and_then(|prev| adreno_busy_pct(prev, (act, susp)));
                    mc.prev_pm = Some((act, susp));
                } else {
                    mc.prev_pm = None;
                    mc.last_pct = None;
                }
            }
            if !self.cooling.is_empty() {
                let mut max_ratio = 0.0f64;
                for c in &mut self.cooling {
                    let cur = read_u64(&c.cur_file).unwrap_or(0).min(c.max_state);
                    c.last_cur = cur;
                    let r = cur as f64 / c.max_state as f64;
                    if r > max_ratio {
                        max_ratio = r;
                    }
                }
                self.thermal_last = Some(thermal_level_from_ratio(max_ratio));
            }
            if self.vcio.mode != vcio::Mode::None {
                self.vcio_last = self.vcio.read(now_ns);
            }
        }
        if slow_tick && self.pi4_model.is_some() {
            self.pi4_periph = rpi_power::probe_peripherals_in(Path::new("/sys"));
        }
        self.sample_pi4_power(reg, s);
        if !self.ct_files.is_empty() {
            for (&(slot, id), _) in self.ct_of_cpu.iter().zip(&self.cores_prev).filter(|(_, ticks)| **ticks != [0; 8]) {
                if let Some(Some(v)) = self.ct_last.get(slot) {
                    s.set(id, *v);
                }
            }
        }
        if !self.qcom_core_temps.is_empty() {
            for &(cpu, id, _, last) in &self.qcom_core_temps {
                if let Some(v) = last
                    && self.cores_prev.get(cpu).is_some_and(|ticks| *ticks != [0; 8])
                {
                    s.set(id, v);
                }
            }
        }
        if let Some(v) = self.mhz_last {
            s.set_f(self.id.mhz, 1, parse::quantize_mhz(v));
        }
        for (id_opt, val_opt) in [(self.id.mhz_e, self.mhz_tiers_last[0]), (self.id.mhz_p, self.mhz_tiers_last[1]), (self.id.mhz_s, self.mhz_tiers_last[2])] {
            if let (Some(id), Some(v)) = (id_opt, val_opt) {
                s.set_f(id, 1, parse::quantize_mhz(v));
            }
        }
        if let Some(mc) = &self.media_codec
            && let Some(pct) = mc.last_pct
        {
            s.set(mc.id_dec, pct);
        }
        if let (Some(id), Some(lvl)) = (self.thermal_id, self.thermal_last) {
            s.set(id, lvl);
        }
        if slow_tick {
            self.hw.refresh_stored();
        }
        if let Some(bid) = self.board_id
            && let Some(v) = self.hw.board_max()
        {
            s.set(bid, v.round() as i64);
        }
        for &(id, item) in &self.fan_ids {
            if let Some(v) = self.hw.value_at(item) {
                s.set(id, v.round() as i64);
            }
        }
        // the battery every 10 s, like macOS: a uevent read evaluates the
        // ACPI battery methods (embedded-controller transactions)
        if slow_tick && self.batt_id.is_some() {
            self.batt_last = self.battery();
        }
        if let Some(bid) = self.batt_id
            && let Some(b) = &self.batt_last
        {
            if let Some(w) = b.watts {
                s.set_f(bid, 10, w);
            }
            if let Some([pct, ac, min]) = self.batt_ids {
                if let Some(p) = b.pct {
                    s.set_f(pct, 1, p);
                }
                if !b.state.is_empty() {
                    s.set(ac, i64::from(b.state != "discharging"));
                }
                if let Some(m) = b.minutes.filter(|m| (0.0..100_000.0).contains(m)) {
                    s.set(min, m.round() as i64);
                }
            }
        }
        let wifi_ifaces: Vec<u32> =
            if slow_tick { self.nets.iter().filter(|n| n.seen && n.kind == "wifi").filter_map(|n| n.ifindex).collect() } else { Vec::new() };
        sample_wifi(&mut self.wifi, &wifi_ifaces, reg, s, slow_tick);
        self.prof.mark(0, &mut pt);

        if self.rapl.mode != Mode::None {
            let w = self.rapl.watts(now_ns);
            self.id.sample_rapl(s, w);
        }
        self.prof.mark(1, &mut pt);

        let nv_dead = self.sample_nvml(s, slow_tick, medium_tick);
        let nv_missing = self.nv.as_ref().map_or(0, Nvml::n) < self.nv_known.len();
        if (self.nv.is_some() || (nv_missing && Nvml::driver_loaded())) && self.nv_reload.check(now_ns, nv_dead, nv_missing) {
            if nv_dead {
                crate::elog!("NVML has had no answer from a GPU for 30 s; loading it again");
            } else {
                crate::elog!("an NVIDIA GPU is missing; loading NVML again");
            }
            self.load_nvml(reg);
        }
        self.prof.mark(2, &mut pt);
        self.sample_amd(s, medium_tick);
        self.sample_intel(s, dt);
        self.sample_adreno(s, now_ns, medium_tick, slow_tick);
        self.prof.mark(3, &mut pt);

        if slow_tick {
            self.last_slow_dev = Some(now_ns);
        }
        self.fs.sample(reg, s, now_ns);
        self.storage_health.sample_linux(reg, s, now_ns);
        // sparse: process count
        if self.last_slow.is_none_or(|t| now_ns - t >= SLOW_NS) {
            self.last_slow = Some(now_ns);
            self.scan_procs(s);
        }
        self.prof.mark(4, &mut pt);
        self.buf = buf;
        self.prev_ns = now_ns;
    }

    // Wi-Fi is sampled via `sample_wifi(&mut self.wifi, reg, s, slow_tick)` below.

    fn sample_cpu(&mut self, reg: &mut Registry, s: &mut Sample, buf: &mut [u8], dt: f64, rate: Option<f64>) {
        let id = &mut self.id;
        let mut host_cores = self.ncores;
        let mut host_split = None;
        if let Some(text) = read_text(&self.f_stat, buf) {
            let st = parse::parse_stat(text, &mut self.cores_cur);
            host_cores = st.ncores;
            for i in self.core_ids.len()..self.cores_cur.len() {
                self.core_ids.push(reg.add(&format!("c.{i}"), 1));
            }
            if let Some(wide) = rate
                && let Some((ticks, ctxt, intr)) = self.stat_prev.replace((st.total, st.ctxt, st.intr))
                && wide > 0.0
            {
                if st.total[7] > 0 && id.steal.is_none() {
                    id.steal = Some(reg.add("cpu.steal", 10));
                }
                if let Some(sp) = parse::cpu_split(&ticks, &st.total) {
                    self.held.once(id.irq, 10, sp.irq);
                    if let Some(steal) = id.steal {
                        self.held.keep(steal, 10, sp.steal);
                    }
                }
                self.held.once(id.ctxt, 1, parse::sig(st.ctxt.saturating_sub(ctxt) as f64 / wide, 2));
                self.held.once(id.intr, 1, parse::sig(st.intr.saturating_sub(intr) as f64 / wide, 2));
            }
            if let Some(p) = self.total_prev
                && let Some(sp) = parse::cpu_split(&p, &st.total)
            {
                host_split = Some(sp);
            }
            let mut summary: Option<(f64, i64)> = None;
            let (mut sum_e, mut cnt_e) = (0.0f64, 0u32);
            let (mut sum_p, mut cnt_p) = (0.0f64, 0u32);
            let (mut sum_s, mut cnt_s) = (0.0f64, 0u32);
            for (i, ((prev, cur), &core)) in self.cores_prev.iter().zip(&self.cores_cur).zip(&self.core_ids).enumerate() {
                if let Some(b) = parse::cpu_busy(prev, cur) {
                    s.set_f(core, 1, b);
                    let (mx, n) = summary.get_or_insert((f64::NEG_INFINITY, 0));
                    *mx = mx.max(b);
                    if b >= parse::BUSY_CORE_PCT {
                        *n += 1;
                    }
                    match self.core_tiers.get(i).copied() {
                        Some(b'E') => {
                            sum_e += b;
                            cnt_e += 1;
                        }
                        Some(b'P') => {
                            sum_p += b;
                            cnt_p += 1;
                        }
                        Some(b'S') => {
                            sum_s += b;
                            cnt_s += 1;
                        }
                        _ => {}
                    }
                }
            }
            if let Some((mx, n)) = summary {
                s.set_f(id.cmax, 10, mx);
                s.set(id.cbusy, n);
            }
            if let Some(eid) = id.cpu_e
                && cnt_e > 0
            {
                s.set_f(eid, 1, sum_e / f64::from(cnt_e));
            }
            if let Some(pid) = id.cpu_p
                && cnt_p > 0
            {
                s.set_f(pid, 1, sum_p / f64::from(cnt_p));
            }
            if let Some(sid) = id.cpu_s
                && cnt_s > 0
            {
                s.set_f(sid, 1, sum_s / f64::from(cnt_s));
            }
            self.total_prev = Some(st.total);
            self.ncores = st.ncores;
            std::mem::swap(&mut self.cores_prev, &mut self.cores_cur);
            s.set(id.run, st.procs_running.min(i64::MAX as u64) as i64);
            s.set(id.blk, st.procs_blocked.min(i64::MAX as u64) as i64);
            if let Some(fp) = self.forks_prev
                && dt > 0.0
            {
                s.set_f(id.forks, 1, parse::sig(st.forks.saturating_sub(fp) as f64 / dt, 2));
            }
            self.forks_prev = Some(st.forks);
            if st.over {
                self.truncate("cpus", parse::MAX_CPUS);
            }
        }
        let id = &self.id;
        // In a container constrained by cgroup v2 `cpu.max` / `cpuset.cpus.effective`,
        // report overall `cpu` (and `cpu.usr`/`cpu.sys`) against the container's quota
        // from `cpu.stat`. Always keep `cpu.stat` warm in container mode so dynamic
        // quota updates take effect without a missed sample.
        let mut used_cgroup_cpu = false;
        if let Some(cg) = &mut self.cgroup {
            let constrained = cg.tracks_cpu_quota(host_cores);
            let cg_sample = cg.sample_cpu(dt, host_cores);
            if constrained {
                used_cgroup_cpu = true;
                if let Some(c) = cg_sample {
                    s.set_f(id.cpu, 10, c.busy);
                    s.set_f(id.usr, 1, c.usr);
                    s.set_f(id.sys, 1, c.sys);
                    s.set_f(id.iow, 1, 0.0);
                    s.set_f(id.nice, 1, 0.0);
                }
            }
        }
        if !used_cgroup_cpu && let Some(sp) = host_split {
            s.set_f(id.cpu, 10, sp.busy);
            s.set_f(id.usr, 1, sp.usr);
            s.set_f(id.sys, 1, sp.sys);
            s.set_f(id.iow, 1, sp.iow);
            s.set_f(id.nice, 1, sp.nice);
        }
        if let Some((v, threads)) = read_text_one(&self.f_load, buf).and_then(parse::parse_load_threads) {
            s.set_f(id.load1, 100, v[0]);
            s.set_f(id.load5, 100, v[1]);
            s.set_f(id.load15, 100, v[2]);
            if let Some(t) = threads {
                s.set(id.threads, t.min(i64::MAX as u64) as i64);
            }
        }
    }

    /// PSI from the total= counters (exact, unlike avg10): psi.* as % of
    /// the interval stalled, stall.* as stalled ms per second.
    fn sample_psi(&mut self, s: &mut Sample, buf: &mut [u8], dt: f64) {
        for k in 0..3 {
            let Some(text) = read_text_one(&self.f_psi[k], buf) else { continue };
            let (some_us, full_us) = parse::parse_pressure_totals(text);
            for (j, cur) in [some_us, full_us].into_iter().enumerate() {
                if let (Some(v), Some(pv)) = (cur, self.psi_prev[k][j])
                    && dt > 0.0
                {
                    s.set_f(self.id.psi[k * 2 + j], 1, (v.saturating_sub(pv) as f64 / (dt * 1e4)).min(100.0));
                }
                if let Some(ms) = parse::stall_ms_per_s(self.psi_prev[k][j], cur, dt) {
                    s.set_f(self.id.stall[k * 2 + j], 1, ms);
                }
                self.psi_prev[k][j] = cur;
            }
        }
    }

    fn sample_mem(&mut self, reg: &mut Registry, s: &mut Sample, buf: &mut [u8], dt: f64, rate_tick: bool) {
        let id = &mut self.id;
        let mut meminfo = None;
        let mut host_mem_bytes = 0u64;
        let mut host_swap_bytes = 0u64;
        if let Some(text) = read_text(&self.f_mem, buf) {
            let m = parse::parse_meminfo(text);
            meminfo = Some(m);
            host_mem_bytes = m.total.saturating_mul(1024);
            host_swap_bytes = m.swap_total.saturating_mul(1024);
            self.host_mem_bytes = host_mem_bytes;
        }
        let cg_mem = self.cgroup.as_ref().and_then(|cg| cg.sample_mem(host_mem_bytes, buf));
        let cg_swap = self.cgroup.as_ref().and_then(|cg| cg.sample_swap(host_swap_bytes));
        if let Some(cm) = cg_mem {
            s.set(id.mtotal, cm.total);
            s.set(id.mavail, cm.avail);
            s.set(id.mused, cm.used);
            s.set(id.mcache, cm.cache);
            s.set(id.mfree, cm.free);
            s.set(id.mwired, cm.wired);
            s.set(id.mapp, cm.app);
        } else if let Some(m) = meminfo {
            let mib = |kb: u64| (kb.saturating_add(512) / 1024) as i64;
            s.set(id.mtotal, mib(m.total));
            s.set(id.mavail, mib(m.available));
            s.set(id.mused, mib(m.total.saturating_sub(m.available)));
            s.set(id.mcache, mib(m.buffers.saturating_add(m.cached).saturating_add(m.sreclaimable)));
            s.set(id.mfree, mib(m.free));
            s.set(id.mwired, mib(m.wired()));
            if rate_tick {
                let held = &mut self.held;
                held.once.extend([(id.mdirty, mib(m.dirty)), (id.mslab, mib(m.slab()))]);
                held.kept.push((id.mwback, mib(m.writeback)));
                if m.huge_total > 0 && id.mhuge.is_none() {
                    id.mhuge = Some([reg.add("mem.huge", 1), reg.add("mem.hugefree", 1)]);
                }
                if let Some([total, free]) = id.mhuge {
                    held.kept.extend([(total, mib(m.huge().0)), (free, mib(m.huge().1))]);
                }
            }
        }
        if let Some((swtotal, swused)) = cg_swap {
            s.set(id.swtotal, swtotal);
            s.set(id.swused, swused);
        } else if let Some(m) = meminfo {
            let mib = |kb: u64| (kb.saturating_add(512) / 1024) as i64;
            s.set(id.swtotal, mib(m.swap_total));
            s.set(id.swused, mib(m.swap_total.saturating_sub(m.swap_free)));
        }
        if let Some(text) = read_text(&self.f_vm, buf) {
            let v = parse::parse_vmstat(text);
            if let Some(p) = self.vm_prev
                && dt > 0.0
            {
                let rate = |cur: u64, prev: u64| parse::sig(cur.saturating_sub(prev) as f64 / dt, 2);
                s.set_f(id.swin, 1, rate(v.pswpin, p.pswpin));
                s.set_f(id.swout, 1, rate(v.pswpout, p.pswpout));
                s.set_f(id.majflt, 1, rate(v.pgmajfault, p.pgmajfault));
            }
            self.vm_prev = Some(v);
        }
        let mut zram_kb = 0u64;
        if !self.zram.is_empty() {
            let (mut orig, mut used) = (0u64, 0u64);
            for f in &self.zram {
                let Some(text) = pread_one(f, buf).and_then(|b| std::str::from_utf8(b).ok()) else { continue };
                let Some(mm) = parse::parse_mm_stat(text) else { continue };
                orig = orig.saturating_add(mm[0]);
                used = used.saturating_add(mm[2]);
            }
            s.set(id.zorig, (orig >> 20) as i64);
            s.set(id.zmem, (used >> 20) as i64);
            zram_kb = used >> 10;
        }
        // app = used - wired - compressed (zram), as macOS splits it
        if cg_mem.is_none()
            && let Some(m) = meminfo
        {
            let app = m.total.saturating_sub(m.available).saturating_sub(m.wired()).saturating_sub(zram_kb);
            s.set(id.mapp, (app.saturating_add(512) / 1024) as i64);
        }
        if let Some(text) = read_text(&self.f_arc, buf) {
            let a = parse::parse_arcstats(text);
            s.set(id.arc, (a.size >> 20) as i64);
            if let Some(p) = self.arc_prev {
                let h = a.hits.saturating_sub(p.hits);
                let m = a.misses.saturating_sub(p.misses);
                if h.saturating_add(m) > 0 {
                    s.set_f(id.archit, 1, 100.0 * h as f64 / h.saturating_add(m) as f64);
                }
            }
            self.arc_prev = Some(a);
        }
    }

    fn sample_disk_net(&mut self, s: &mut Sample, buf: &mut [u8], dt: f64, rate: Option<f64>) {
        if self.disks.iter().any(|d| d.seen)
            && let Some(text) = read_text(&self.f_disk, buf)
        {
            for line in text.split('\n') {
                let Some((name, rest)) = parse::diskstat_name(line) else { continue };
                let Some(ds) = self.disks.iter_mut().find(|x| x.seen && x.name == name) else { continue };
                let Some(cur) = parse::parse_diskstat_rest(rest) else { continue };
                if let Some(p) = ds.prev
                    && dt > 0.0
                {
                    s.set_f(ds.ids[0], 1, parse::sig(cur.rd_sectors.saturating_sub(p.rd_sectors) as f64 * 0.5 / dt, 2));
                    s.set_f(ds.ids[1], 1, parse::sig(cur.wr_sectors.saturating_sub(p.wr_sectors) as f64 * 0.5 / dt, 2));
                    s.set_f(ds.ids[2], 1, (cur.io_ms.saturating_sub(p.io_ms) as f64 / 10.0 / dt).min(100.0));
                }
                ds.prev = Some(cur);
                if let Some(wide) = rate
                    && let Some((r, w, wait)) = ds.prev_io.replace(cur).and_then(|p| cur.io_since(&p, wide))
                {
                    let two = |v: f64| if v < 10.0 { v } else { parse::sig(v, 2) };
                    self.held.once(ds.io_ids[0], 10, two(r));
                    self.held.once(ds.io_ids[1], 10, two(w));
                    if let Some(ms) = wait {
                        self.held.once(ds.io_ids[2], 100, two(ms));
                    }
                }
            }
        }
        if self.nets.iter().any(|n| n.seen)
            && let Some(text) = read_text(&self.f_net, buf)
        {
            for line in text.split('\n') {
                let Some((name, rest)) = parse::netdev_name(line) else { continue };
                let Some(ns) = self.nets.iter_mut().find(|x| x.seen && x.name == name) else { continue };
                let Some(c) = parse::parse_netdev_rest(rest) else { continue };
                super::set_net(s, &ns.ids, &mut ns.prev, c.rx, c.tx, dt);
                if let (Some(wide), Some(ids)) = (rate, ns.detail)
                    && let Some(p) = ns.prev_detail.replace(c.detail)
                    && wide > 0.0
                {
                    for k in 0..6 {
                        let put = if k < 2 { Held::once } else { Held::keep };
                        put(&mut self.held, ids[k], 100, slow_rate(c.detail[k].saturating_sub(p[k]), wide));
                    }
                }
            }
        }
        if let Some(wide) = rate
            && let Some(t) = read_text(&self.f_snmp, buf).and_then(parse::parse_snmp_tcp)
        {
            let ids = self.id.tcp;
            self.held.once(ids[0], 1, t.estab as f64);
            if let Some(p) = self.tcp_prev.replace(t)
                && wide > 0.0
            {
                let rate = |cur: u64, prev: u64| slow_rate(cur.saturating_sub(prev), wide);
                self.held.keep(ids[1], 100, rate(t.retrans, p.retrans));
                self.held.once(ids[2], 100, rate(t.active, p.active));
                self.held.once(ids[3], 100, rate(t.passive, p.passive));
            }
        }
    }

    /// NVIDIA GPUs: the fast fields every sample, memory use every 5 s and
    /// the slow fields every 10 s, held in between. True when one of them
    /// answered nothing.
    fn sample_nvml(&mut self, s: &mut Sample, slow_tick: bool, medium_tick: bool) -> bool {
        let Some(nv) = &mut self.nv else {
            if let Some((id, file)) = &self.jetson_load
                && let Some(percent) = jetson_percent(file)
            {
                s.set(*id, percent);
            }
            return false;
        };
        let mut dead = false;
        for i in 0..nv.n() {
            let Some(mut g) = nv.read_paced(i, slow_tick, medium_tick || slow_tick) else { continue };
            if g.dead() {
                // nor the held values of a GPU that is gone
                dead = true;
                continue;
            }
            if g.suspended {
                // powered down: nothing in VRAM; the size held from before
                g.mem_used = Some(0);
                g.mem_total = self.nv_mem[i].1;
            } else if medium_tick || slow_tick {
                self.nv_mem[i] = (g.mem_used, g.mem_total);
            } else {
                (g.mem_used, g.mem_total) = self.nv_mem[i];
            }
            let ids = self.nv_ids[i];
            // hold the slow fields between refreshes
            if slow_tick {
                self.nv_slow[i] = [g.limit_w, g.fan.map(f64::from), g.pstate.map(f64::from), g.enc.map(f64::from), g.dec.map(f64::from)];
            } else {
                let held = self.nv_slow[i];
                g.limit_w = held[0];
                g.fan = held[1].map(|f| f as u32);
                g.pstate = held[2].map(|p| p as i32);
                g.enc = held[3].map(|v| v as u32);
                g.dec = held[4].map(|v| v as u32);
            }
            let set = |s: &mut Sample, k: usize, v: Option<i64>| {
                if let Some(v) = v {
                    s.set(ids[k], v);
                }
            };
            let load = self.jetson_load.as_ref().and_then(|(id, file)| (*id == ids[0]).then_some(file));
            set(s, 0, gpu_util(&g, load));
            set(s, 1, g.mem_util.map(i64::from));
            set(s, 2, g.mem_used.map(|v| (v >> 20) as i64));
            set(s, 3, g.mem_total.map(|v| (v >> 20) as i64));
            if let Some(v) = g.power_w {
                s.set_f(ids[4], 10, v);
            }
            if let Some(v) = g.limit_w {
                s.set_f(ids[5], 1, v);
            }
            let temp = g.temp.map(i64::from).or_else(|| {
                let zone = self.orin_gpu_temp.as_ref()?;
                if g.suspended || nv.dev_name(i) != ORIN_GPU {
                    return None;
                }
                read_temp(zone)
            });
            set(s, 6, temp);
            set(s, 7, g.sm_mhz.map(i64::from));
            set(s, 8, g.mem_mhz.map(i64::from));
            set(s, 9, g.reasons.map(|v| (v & 0x7fff_ffff) as i64));
            set(s, 10, g.fan.map(i64::from));
            set(s, 11, g.pstate.map(i64::from));
            set(s, 12, g.enc.map(i64::from));
            set(s, 13, g.dec.map(i64::from));
        }
        dead
    }

    fn sample_amd(&mut self, s: &mut Sample, medium_tick: bool) {
        for a in &mut self.amd {
            sample_amd_gpu(a, s, medium_tick);
        }
    }

    fn sample_intel(&mut self, s: &mut Sample, dt: f64) {
        for g in &mut self.intel {
            sample_intel_gpu(g, s, dt);
        }
    }

    fn sample_adreno(&mut self, s: &mut Sample, now_ns: u64, medium_tick: bool, slow_tick: bool) {
        let qcom_r = if self.qcom.mode != QcomMode::None { self.qcom.sample(now_ns, medium_tick) } else { Default::default() };
        if let (Some(id), Some(pct)) = (self.npu_u_id, qcom_r.npu_busy_pct) {
            s.set(id, pct.round() as i64);
        }
        if self.adreno.is_empty() {
            return;
        }
        let msm = self.msm_scan.as_mut().map(|sc| sc.sample(now_ns, slow_tick));
        for (i, g) in self.adreno.iter_mut().enumerate() {
            let temp = if i == 0 { self.adreno_temp_last } else { None };
            let (m, gem) = if i == 0 { (msm, qcom_r.gem_res_bytes) } else { (None, None) };
            sample_adreno_gpu(g, temp, m, gem, self.host_mem_bytes, s);
        }
    }

    fn scan_procs(&mut self, s: &mut Sample) {
        if let Some(dir) = sys::ProcDir::open(c"/proc") {
            s.set(self.id.procs, dir.count() as i64);
        }
    }

    /// Raspberry Pi 4 software power estimation model (`p.sys`, `p.cpu`, `p.gpu`).
    fn sample_pi4_power(&mut self, reg: &Registry, s: &mut Sample) {
        let (Some(model), Some((p_sys, p_cpu, p_gpu))) = (self.pi4_model, self.pi4_ids) else {
            return;
        };
        let Some(cpu_pct) = super::sval(reg, s, self.id.cpu) else {
            return;
        };
        let cpu_mhz = self.mhz_last.unwrap_or(600.0);
        let v3d_pct = self.v3d.as_ref().and_then(|v| super::sval(reg, s, v.id));
        let cpu_temp_c = self.temps.iter().find(|t| t.name == "cpu").and_then(|t| t.last).map(|c| c as f64);
        let (mut eth_kib_s, mut wifi_kib_s) = (0.0, 0.0);
        for n in &self.nets {
            if !n.seen {
                continue;
            }
            let rate = super::sval(reg, s, n.ids[0]).unwrap_or(0.0) + super::sval(reg, s, n.ids[1]).unwrap_or(0.0);
            match n.kind {
                "ether" => eth_kib_s += rate,
                "wifi" => wifi_kib_s += rate,
                _ => {}
            }
        }
        let est = rpi_power::estimate(&rpi_power::Pi4Input {
            model,
            cpu_pct,
            cpu_mhz,
            core_v: self.vcio_last.core_volts(),
            v3d_pct,
            cpu_temp_c,
            periph: self.pi4_periph,
            eth_kib_s,
            wifi_kib_s,
            psu_efficiency: rpi_power::DEFAULT_PSU_EFFICIENCY,
        });
        s.set_f(p_sys, 10, est.wall_w);
        s.set_f(p_cpu, 10, est.cpu_w);
        if let (Some(gid), Some(gw)) = (p_gpu, est.gpu_w) {
            s.set_f(gid, 10, gw);
        }
        self.pi4_wall_last = Some(est.wall_w);
    }

    /// Raspberry Pi: V3D GPU busy % and the firmware's under-voltage alarm.
    fn sample_pi(&mut self, s: &mut Sample) {
        if let Some(v3d) = &mut self.v3d {
            let mut b = [0u8; 512];
            let cur_ts = pread_one(&v3d.file, &mut b).and_then(|t| parse::parse_v3d_stats_into(std::str::from_utf8(t).ok()?, &mut v3d.cur_run));
            if let (Some(pts), Some(cts)) = (v3d.prev_ts, cur_ts)
                && let Some(u) = parse::v3d_busy_slices(pts, &v3d.prev_run, cts, &v3d.cur_run)
            {
                s.set(v3d.id, u.round() as i64);
            }
            if cur_ts.is_some() {
                v3d.prev_ts = cur_ts;
                std::mem::swap(&mut v3d.prev_run, &mut v3d.cur_run);
            }
        }
        if let Some((f, id)) = &self.uv
            && let Some(v) = read_i64(f)
        {
            s.set(*id, i64::from(v != 0));
            if v != 0 {
                self.uv_last = Some(sys::mono_ns());
            }
        }
    }

    pub fn info_dirty(&mut self) -> bool {
        false
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    pub fn info(&self, out: &mut String) {
        use std::fmt::Write as _;
        out.push_str("os=linux\n");
        if let Some(cg) = &self.cgroup {
            out.push_str("container=1\n");
            if cg.v1 {
                out.push_str("note.cgroup=cgroup v1: this container's limits are not read; CPU and memory are the host's\n");
            }
            let lim = cg.limits();
            if let Some(cpus) = lim.constrained_cpus(self.ncores) {
                let _ = writeln!(out, "cgroup.cpu_quota={}", cgroup::format_cpu_quota(cpus));
            }
            if let Some(mem) = lim.constrained_mem_bytes(self.host_mem_bytes) {
                let _ = writeln!(out, "cgroup.mem_limit={mem}");
            }
        }
        self.fs.info(out);
        self.storage_health.info(out);
        let _ = write!(out, "cpu={}\ncores={}\n", self.cpu_name, self.ncores);
        write_core_tiers_info(&self.core_tiers, out);
        if let Some(b) = &self.board {
            let _ = writeln!(out, "board={b}");
        }
        let full: Vec<&str> = self.truncated.iter().copied().chain(self.fs.over.then_some("filesystems")).collect();
        if !full.is_empty() {
            let _ = writeln!(out, "truncated={}", full.join(","));
        }
        // gpu_series.<p>: vendor and the names of the usage, memory used,
        // memory total, power and temperature series (docs/PROTOCOL.md)
        if self.v3d.is_some() {
            out.push_str("gpu.v0=V3D\ngpu_series.v0=broadcom,v0.u,,,,\n");
        }
        if let Some(b) = self.boot_time {
            let _ = writeln!(out, "boot={b}");
        }
        if let Some(nv) = &self.nv {
            for i in 0..nv.n() {
                let n = nv.slot(i);
                let _ = writeln!(out, "gpu.g{n}={}\ngpu_series.g{n}=nvidia,g{n}.u,g{n}.mem,g{n}.memt,g{n}.pw,g{n}.t", nv.dev_name(i));
                if !nv.pci_id(i).is_empty() {
                    let _ = writeln!(out, "gpu_id.g{n}={}", nv.pci_id(i));
                }
            }
        } else if self.jetson_load.is_some() {
            out.push_str("gpu.g0=NVIDIA Tegra (nvgpu)\ngpu_series.g0=nvidia,g0.u,,,,\n");
        }
        for a in &self.amd {
            let i = a.idx;
            let _ = writeln!(out, "gpu_id.a{i}={}", a.pci);
            let _ = writeln!(out, "gpu.a{i}={}", if a.apu { "Radeon (integrated)" } else { "Radeon" });
            // an APU's graphics power is p.apu.gfx; a discrete GPU's aN.pw
            let pw = if a.apu { "p.apu.gfx".to_string() } else { format!("a{i}.pw") };
            let _ = writeln!(out, "gpu_series.a{i}=amd,a{i}.u,a{i}.vram,a{i}.vramt,{pw},a{i}.t");
        }
        for g in &self.intel {
            let i = g.idx;
            let _ = writeln!(out, "gpu_id.i{i}={}", g.pci);
            let name = if g.discrete { "Intel Graphics" } else { "Intel Graphics (integrated)" };
            let _ = writeln!(out, "gpu.i{i}={name}");
            let u = if g.id_u.is_some() { format!("i{i}.u") } else { String::new() };
            let mem = if g.id_mem.is_some() { format!("i{i}.mem") } else { String::new() };
            let memt = if g.id_memt.is_some() { format!("i{i}.memt") } else { String::new() };
            let pw = if g.id_pw.is_some() { format!("i{i}.pw") } else { String::new() };
            let t = if g.id_t.is_some() { format!("i{i}.t") } else { String::new() };
            let _ = writeln!(out, "gpu_series.i{i}=intel,{u},{mem},{memt},{pw},{t}");
        }
        for g in &self.adreno {
            let i = g.idx;
            let _ = writeln!(out, "gpu.q{i}={}", g.name);
            let u = if g.id_u.is_some() { format!("q{i}.u") } else { String::new() };
            let mem = if g.id_mem.is_some() { format!("q{i}.mem") } else { String::new() };
            let memt = if g.id_memt.is_some() { format!("q{i}.memt") } else { String::new() };
            let t = if g.id_t.is_some() { format!("q{i}.t") } else { String::new() };
            let _ = writeln!(out, "gpu_series.q{i}=qualcomm,{u},{mem},{memt},,{t}");
        }
        if self.cdsp_state.is_some() || !self.npu_temps.is_empty() || self.npu_u_id.is_some() {
            out.push_str("npu=Qualcomm Hexagon\n");
        }
        let addrs = sys::ipv4_addrs();
        for n in &self.nets {
            let _ = writeln!(out, "if.{}={}", n.name, n.kind);
            if let Some(a) = sys::ipv4_in(&addrs, &n.name) {
                let _ = writeln!(out, "addr.{}={a}", n.name);
            }
        }
        if !self.wifi.channel.is_empty() {
            let _ = writeln!(out, "wifi.channel={}", self.wifi.channel);
        }
        if !self.rapl.problem.is_empty() && self.rapl.mode == Mode::None {
            let _ = writeln!(out, "note.rapl={}", self.rapl.problem);
        }
        match self.rapl.mode {
            Mode::Helper => out.push_str("rapl=helper\n"),
            Mode::Direct => out.push_str("rapl=direct\n"),
            Mode::None => {}
        }
        if self.pi4_ids.is_some() {
            out.push_str("power_method=model\n");
        }
        match self.vcio.mode {
            vcio::Mode::Helper => out.push_str("vcio=helper\n"),
            vcio::Mode::Direct => out.push_str("vcio=direct\n"),
            vcio::Mode::None => {
                if !self.vcio.problem.is_empty() {
                    let _ = writeln!(out, "note.vcio={}", self.vcio.problem);
                }
            }
        }
        if !self.qcom.problem.is_empty() && self.qcom.mode == QcomMode::None {
            let _ = writeln!(out, "note.qcom={}", self.qcom.problem);
        }
        match self.qcom.mode {
            QcomMode::Helper => out.push_str("qcom=helper\n"),
            QcomMode::Direct => out.push_str("qcom=direct\n"),
            QcomMode::None => {}
        }
        for (k, &(_, item)) in self.fan_ids.iter().enumerate() {
            let it = &self.hw.items[item];
            let _ = writeln!(out, "fan.{k}={}", it.label);
            if let Some(x) = it.max {
                let _ = writeln!(out, "fan.{k}.max={:.0}", x);
            }
        }
        out.push_str("sensors=1\n");
        if self.nv_paged > 0 {
            let _ = writeln!(out, "nvml_paged_kib={}", self.nv_paged / 1024);
        }
    }

    pub fn set_profile(&mut self, on: bool) {
        self.prof.set(on);
    }

    /// Wall ns per phase, summed over samples since `set_profile(true)`.
    pub fn profile(&self) -> Vec<(&'static str, u64)> {
        self.prof.list()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapl_domains_register_and_sample_all_zones() {
        let mut reg = Registry::new();
        let mut ids = Ids::default();
        ids.add_rapl(&mut reg, parse::RaplDomains { pkg: true, core: true, dram: true, psys: true });
        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        ids.sample_rapl(&mut s, parse::RaplWatts { pkg: Some(42.5), core: Some(28.0), dram: Some(6.4), psys: Some(65.1) });
        assert_eq!(s.get(reg.find("p.pkg").unwrap()), 425);
        assert_eq!(s.get(reg.find("p.core").unwrap()), 280);
        assert_eq!(s.get(reg.find("p.dram").unwrap()), 64);
        assert_eq!(s.get(reg.find("p.psys").unwrap()), 651);

        let mut reg2 = Registry::new();
        let mut ids2 = Ids::default();
        ids2.add_rapl(&mut reg2, parse::RaplDomains { pkg: true, core: false, dram: true, psys: false });
        assert!(reg2.find("p.pkg").is_some());
        assert!(reg2.find("p.core").is_none());
        assert!(reg2.find("p.dram").is_some());
        assert!(reg2.find("p.psys").is_none());
    }

    #[test]
    fn intel_gpu_i915_and_xe_sampling() {
        let tmp = crate::store::TmpDir::new("intel-drm");
        let root = &tmp.0;
        // card0: i915 integrated GPU (rc6 + frequency)
        put(root, "card0/device/vendor", "0x8086\n");
        std::fs::create_dir_all(root.join("drivers/i915")).unwrap();
        std::os::unix::fs::symlink(root.join("drivers/i915"), root.join("card0/device/driver")).unwrap();
        put(root, "card0/gt/gt0/rc6_residency_ms", "1000\n");
        put(root, "card0/gt/gt0/rps_act_freq_mhz", "750\n");
        // card1: xe discrete GPU (idle residency + freq + energy1_input + power1_max + temp + vram)
        put(root, "card1/device/vendor", "0x8086\n");
        std::fs::create_dir_all(root.join("drivers/xe")).unwrap();
        std::os::unix::fs::symlink(root.join("drivers/xe"), root.join("card1/device/driver")).unwrap();
        put(root, "card1/device/tile0/gt0/gtidle/idle_residency_ms", "5000\n");
        put(root, "card1/device/tile0/gt0/freq0/act_freq", "2100\n");
        put(root, "card1/device/mem_info_vram_total", &(8u64 << 30).to_string());
        put(root, "card1/device/mem_info_vram_used", &(2u64 << 30).to_string());
        put(root, "card1/device/hwmon/hwmon4/name", "xe\n");
        put(root, "card1/device/hwmon/hwmon4/energy1_input", "10000000\n");
        put(root, "card1/device/hwmon/hwmon4/power1_max", "190000000\n");
        put(root, "card1/device/hwmon/hwmon4/temp1_input", "54400\n");

        let found = parse::discover_intel_gpus(root);
        assert_eq!(found.len(), 2);
        let mut reg = Registry::new();
        let mut gpus: Vec<IntelGpuState> = found.iter().enumerate().filter_map(|(i, p)| open_intel_gpu(p, i, &mut reg)).collect();
        assert_eq!(gpus.len(), 2);
        assert!(!gpus[0].discrete);
        assert!(gpus[1].discrete);

        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        for g in &mut gpus {
            sample_intel_gpu(g, &mut s, 0.0);
        }
        assert_eq!(s.get(reg.find("i0.sm").unwrap()), 750);
        assert_eq!(s.get(reg.find("i1.sm").unwrap()), 2100);
        assert_eq!(s.get(reg.find("i1.mem").unwrap()), 2048);
        assert_eq!(s.get(reg.find("i1.memt").unwrap()), 8192);
        assert_eq!(s.get(reg.find("i1.pl").unwrap()), 190);
        assert_eq!(s.get(reg.find("i1.t").unwrap()), 54);
        assert_eq!(s.get(reg.find("i0.u").unwrap()), crate::codec::MISSING);
        assert_eq!(s.get(reg.find("i1.pw").unwrap()), crate::codec::MISSING);

        put(root, "card0/gt/gt0/rc6_residency_ms", "1250\n");
        put(root, "card1/device/tile0/gt0/gtidle/idle_residency_ms", "5400\n");
        put(root, "card1/device/hwmon/hwmon4/energy1_input", "55000000\n");
        s.reset(reg.count(), sys::now());
        for g in &mut gpus {
            sample_intel_gpu(g, &mut s, 1.0);
        }
        assert_eq!(s.get(reg.find("i0.u").unwrap()), 75);
        assert_eq!(s.get(reg.find("i1.u").unwrap()), 60);
        assert_eq!(s.get(reg.find("i1.pw").unwrap()), 450);
    }

    fn put(root: &Path, p: &str, body: &str) {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn jetson_load_follows_platform_links_and_rejects_ambiguity() {
        let tmp = crate::store::TmpDir::new("jetson-drivers");
        let root = &tmp.0;
        put(root, "other/gpu.0/load", "800");
        put(root, "gk20a/module/load", "500");
        assert!(jetson_load(root).is_none());
        for (driver, device) in [("gk20a", "host1x/57000000.gpu"), ("nvgpu", "gpu.0")] {
            put(root, &format!("devices/{device}/load"), "730");
            let link = root.join(driver).join("gpu");
            std::fs::create_dir_all(root.join(driver)).unwrap();
            std::os::unix::fs::symlink(root.join("devices").join(device), &link).unwrap();
            assert_eq!(jetson_percent(&jetson_load(root).unwrap()), Some(73));
            std::fs::remove_file(link).unwrap();
            assert!(jetson_load(root).is_none());
        }
        put(root, "gk20a/first/load", "250");
        std::fs::create_dir(root.join("gk20a/second")).unwrap();
        assert!(jetson_load(root).is_none());
        put(root, "gk20a/second/load", "350");
        assert!(jetson_load(root).is_none());
    }

    #[test]
    fn jetson_load_matches_only_one_integrated_nvml_device() {
        assert_eq!(jetson_index(["GeForce"].into_iter()), None);
        assert_eq!(jetson_index(["GeForce", "Tegra (nvgpu)"].into_iter()), Some(1));
        assert_eq!(jetson_index([ORIN_GPU, "Tegra (nvgpu)"].into_iter()), None);
    }

    #[test]
    fn jetson_util_preserves_nvml_and_skips_suspended_gpu() {
        let tmp = crate::store::TmpDir::new("orin-util");
        put(&tmp.0, "load", "987\n");
        let file = open(tmp.0.join("load"));
        let mut g = nvml::Stats::default();
        assert_eq!(gpu_util(&g, None), None);
        for v in [0, 42, 100] {
            g.util = Some(v);
            assert_eq!(gpu_util(&g, file.as_ref()), Some(i64::from(v)));
        }
        g.util = Some(101);
        assert_eq!(gpu_util(&g, file.as_ref()), Some(99));
        g.suspended = true;
        g.util = None;
        assert_eq!(gpu_util(&g, file.as_ref()), None);
    }

    #[test]
    fn jetson_util_rounds_per_mille_and_drops_bad_samples() {
        let tmp = crate::store::TmpDir::new("orin-load");
        put(&tmp.0, "load", "0");
        let file = open(tmp.0.join("load")).unwrap();
        let g = nvml::Stats::default();
        for (raw, expected) in [
            ("0\n", Some(0)),
            ("494", Some(49)),
            ("495", Some(50)),
            ("1000", Some(100)),
            ("1001", None),
            ("-1", None),
            ("", None),
            ("bad", None),
            ("18446744073709551615", None),
            ("230", Some(23)),
        ] {
            put(&tmp.0, "load", raw);
            assert_eq!(gpu_util(&g, Some(&file)), expected, "{raw:?}");
        }
    }

    /// Qualcomm SoundWire `wsa884x` speaker-amp hwmon entries are skipped
    /// before opening/reading any attribute files while normal hwmon chips
    /// (`coretemp`, `k10temp`, `amdgpu`, `nvme`, `qcom_*`, `ath12k_hwmon`) are kept.
    #[test]
    fn linux_hwmon_skips_wsa884x_and_keeps_normal_chips() {
        let tmp = crate::store::TmpDir::new("linux-wsa884x");
        put(&tmp.0, "hwmon0/name", "coretemp\n");
        put(&tmp.0, "hwmon0/temp1_input", "50000\n");
        put(&tmp.0, "hwmon1/name", "k10temp\n");
        put(&tmp.0, "hwmon1/temp1_input", "55000\n");
        put(&tmp.0, "hwmon2/name", "amdgpu\n");
        put(&tmp.0, "hwmon2/temp1_input", "48000\n");
        put(&tmp.0, "hwmon3/name", "nvme\n");
        put(&tmp.0, "hwmon3/temp1_input", "37000\n");
        put(&tmp.0, "hwmon4/name", "qcom_tsens\n");
        put(&tmp.0, "hwmon4/temp1_input", "41000\n");
        put(&tmp.0, "hwmon5/name", "ath12k_hwmon\n");
        put(&tmp.0, "hwmon5/temp1_input", "36000\n");
        put(&tmp.0, "hwmon6/name", "wsa884x\n");
        put(&tmp.0, "hwmon6/temp1_input", "99000\n");
        put(&tmp.0, "hwmon7/name", "wsa8845\n");
        put(&tmp.0, "hwmon7/temp1_input", "98000\n");

        let root = tmp.0.to_string_lossy().into_owned();
        let sources = sensors::temp_sources(&root);
        assert!(sources.temps.iter().any(|(_, p)| p.ends_with("hwmon0/temp1_input")));
        assert!(sources.temps.iter().any(|(_, p)| p.ends_with("hwmon1/temp1_input")));
        assert!(sources.temps.iter().any(|(_, p)| p.ends_with("hwmon3/temp1_input")));
        assert!(!sources.temps.iter().any(|(_, p)| p.contains("hwmon6") || p.contains("hwmon7")));

        let mut hw = Hwmon::default();
        hw.root = root;
        hw.scan();
        hw.refresh_stored();
        hw.refresh_all(10_000_000_000);
        let mut rows = String::new();
        hw.write(&mut rows);
        assert!(rows.contains("coretemp"), "{rows}");
        assert!(rows.contains("k10temp"), "{rows}");
        assert!(rows.contains("amdgpu"), "{rows}");
        assert!(rows.contains("nvme"), "{rows}");
        assert!(rows.contains("qcom_tsens"), "{rows}");
        assert!(rows.contains("Wi-Fi"), "{rows}");
        assert!(!rows.contains("wsa884") && !rows.contains("Speaker Amp"), "{rows}");
        // Only ath12k_hwmon (36 C) contributes to board_max, never wsa884x (99 C).
        assert_eq!(hw.board_max(), Some(36.0));
    }

    /// A failed read publishes nothing; a device that goes away is dropped
    /// at the rescan and picked up again under its new hwmonN.
    #[test]
    fn temps_no_stale_value_and_device_moves() {
        let tmp = crate::store::TmpDir::new("temps");
        let root = tmp.0.to_string_lossy().into_owned();
        put(&tmp.0, "hwmon0/name", "k10temp\n");
        put(&tmp.0, "hwmon0/temp1_input", "61400\n");
        put(&tmp.0, "hwmon1/name", "drivetemp\n");
        put(&tmp.0, "hwmon1/temp1_input", "38000\n");
        put(&tmp.0, "hwmon1/device/block/sda/size", "1\n");
        let mut reg = Registry::new();
        let mut temps = Vec::new();
        let mut s = Sample::new();
        let mut sig = None;
        let mut step = |temps: &mut Vec<TempState>, reg: &mut Registry, rescan: bool, slow: bool| {
            // a rescan with the tree unchanged keeps every open file
            if rescan && hwmon_changed(&mut sig, &root) {
                assert!(sync_temps(temps, reg, &sensors::temp_sources(&root).temps));
            }
            s.reset(reg.count(), sys::now());
            sample_temps(temps, slow, 0, |_| None, &mut s);
            let get = |n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::codec::MISSING);
            (get("t.cpu"), get("t.sda"))
        };
        assert_eq!(step(&mut temps, &mut reg, true, false), (Some(61), Some(38)));
        let sda = reg.find("t.sda").unwrap();

        // between slow ticks the drive value is held
        put(&tmp.0, "hwmon1/temp1_input", "39000\n");
        assert_eq!(step(&mut temps, &mut reg, false, false), (Some(61), Some(38)));
        assert_eq!(step(&mut temps, &mut reg, false, true), (Some(61), Some(39)));

        // failed reads (sysfs answers ENODEV; here, unparsable): no value
        put(&tmp.0, "hwmon0/temp1_input", "");
        put(&tmp.0, "hwmon1/temp1_input", "");
        assert_eq!(step(&mut temps, &mut reg, false, true), (None, None));
        put(&tmp.0, "hwmon0/temp1_input", "62000\n");
        assert_eq!(step(&mut temps, &mut reg, false, false), (Some(62), None));

        // a rescan of an unchanged tree reopens nothing: the files kept open
        // still answer
        let paths: Vec<String> = temps.iter().map(|t| t.path.clone()).collect();
        let mut sig2 = None;
        assert!(hwmon_changed(&mut sig2, &root));
        assert!(!hwmon_changed(&mut sig2, &root));
        assert_eq!(step(&mut temps, &mut reg, true, true), (Some(62), None));
        assert_eq!(temps.iter().map(|t| t.path.clone()).collect::<Vec<_>>(), paths);

        // the drive disappears: dropped at the rescan
        std::fs::remove_dir_all(tmp.0.join("hwmon1")).unwrap();
        assert!(hwmon_changed(&mut sig2, &root));
        assert_eq!(step(&mut temps, &mut reg, true, true), (Some(62), None));
        assert_eq!(temps.len(), 1);

        // and returns as hwmon7: reopened there, same series id, read at once
        put(&tmp.0, "hwmon7/name", "drivetemp\n");
        put(&tmp.0, "hwmon7/temp1_input", "41000\n");
        put(&tmp.0, "hwmon7/device/block/sda/size", "1\n");
        assert_eq!(step(&mut temps, &mut reg, true, false), (Some(62), Some(41)));
        assert_eq!(reg.find("t.sda"), Some(sda));
        assert!(temps.iter().any(|t| t.name == "sda" && t.path.ends_with("hwmon7/temp1_input")));
    }

    /// A spinning disk doing no I/O is not asked for its temperature: the
    /// question can keep it from going to standby.
    #[test]
    fn an_idle_spinning_disk_is_left_alone() {
        let tmp = crate::store::TmpDir::new("spin");
        put(&tmp.0, "hwmon1/name", "drivetemp\n");
        put(&tmp.0, "hwmon1/temp1_input", "38000\n");
        let path = tmp.0.join("hwmon1/temp1_input").to_string_lossy().into_owned();
        assert!(spins("no-such-disk", &path));
        let mut reg = Registry::new();
        let mut temps = Vec::new();
        assert!(sync_temps(&mut temps, &mut reg, &[("no-such-disk".into(), path)]));
        let mut s = Sample::new();
        let mut step = |t_s: u64, ios: u64, deg: u32| {
            put(&tmp.0, "hwmon1/temp1_input", &format!("{deg}000\n"));
            s.reset(reg.count(), sys::now());
            sample_temps(&mut temps, true, t_s * 1_000_000_000, |_| Some(ios), &mut s);
            s.get(0)
        };
        assert_eq!(step(10, 500, 38), 38);
        assert_eq!(step(20, 501, 39), 39);
        assert_eq!(step(30, 501, 30), 39); // idle: the last value
        assert_eq!(step(1800, 501, 30), 39);
        assert_eq!(step(1821, 501, 30), 30); // half an hour after the last read
        assert_eq!(step(1830, 502, 35), 35); // busy again
    }

    #[test]
    fn drm_cards_are_numbered_by_address_and_change_with_their_inodes() {
        let tmp = crate::store::TmpDir::new("drmsig");
        for n in ["card10", "card1", "card1-DP-1", "renderD128", "card", "version"] {
            std::fs::create_dir_all(tmp.0.join(n)).unwrap();
        }
        let root = tmp.0.to_string_lossy().into_owned();
        let a = drm_cards(&root);
        assert_eq!(a.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["card1", "card10"]);
        std::fs::create_dir_all(tmp.0.join("card1-HDMI-A-1")).unwrap();
        assert_eq!(drm_cards(&root), a);
        std::fs::rename(tmp.0.join("card1"), tmp.0.join("old")).unwrap();
        std::fs::create_dir_all(tmp.0.join("card1")).unwrap();
        assert_ne!(drm_cards(&root), a);
        assert_eq!(card_pci(&tmp.0, "card1"), "card1");
        std::os::unix::fs::symlink("../../0000:0a:00.0", tmp.0.join("card1/device")).unwrap();
        assert_eq!(card_pci(&tmp.0, "card1"), "0000:0a:00.0");
        // the second of two GPUs keeps its number when the first goes
        let mut known = Vec::new();
        assert_eq!((gpu_index(&mut known, "0000:03:00.0"), gpu_index(&mut known, "0000:0a:00.0")), (0, 1));
        assert_eq!(gpu_index(&mut known, "0000:0a:00.0"), 1);
    }

    #[test]
    fn noisy_values_are_written_once_and_steady_ones_every_sample() {
        let mut h = Held::default();
        h.once(0, 10, 12.34);
        h.once(0, 10, f64::NAN);
        h.keep(1, 100, 0.5);
        let mut read = || {
            let mut s = Sample::new();
            s.reset(2, 0);
            h.write(&mut s);
            (s.get(0), s.get(1))
        };
        assert_eq!(read(), (123, 50));
        assert_eq!(read(), (crate::codec::MISSING, 50));
    }

    #[test]
    fn slow_rates_keep_a_rare_error() {
        let mut h = Held::default();
        h.keep(0, 100, slow_rate(1, 10.0));
        h.keep(1, 100, slow_rate(123_456, 10.0));
        h.keep(2, 100, slow_rate(0, 10.0));
        assert_eq!(h.kept, [(0, 10), (1, 1_200_000), (2, 0)]);
    }

    #[test]
    fn wifi_throttles_to_slow_tick_and_clears_when_gone() {
        let tmp = crate::store::TmpDir::new("wifi");
        let path = tmp.0.join("wireless");
        let hdr = "Inter-| sta-|   Quality        |   Discarded packets               | Missed | WE\n face | tus | link level noise |  nwid  crypt   frag  retry   misc | beacon | 22\n";
        std::fs::write(&path, format!("{hdr} wlan0: 0000   70.  -42.  -95.       0      0      0      0      0        0\n")).unwrap();
        let mut reg = Registry::new();
        let mut w = WifiState {
            file: open(&path),
            nl: None,
            nl_tried: true,
            ids: None,
            rate_id: None,
            cca_id: None,
            prev_survey: None,
            channel: String::new(),
            last: None,
        };
        let mut s = Sample::new();

        let step = |w: &mut WifiState, reg: &mut Registry, s: &mut Sample, slow: bool| {
            s.reset(reg.count(), sys::now());
            sample_wifi(w, &[], reg, s, slow);
            let get = |n: &str| reg.find(n).map(|id| s.get(id)).filter(|&v| v != crate::codec::MISSING);
            (get("wifi.rssi"), get("wifi.noise"))
        };

        // First slow_tick reads and caches
        assert_eq!(step(&mut w, &mut reg, &mut s, true), (Some(-42), Some(-95)));

        // Non-slow ticks reuse cached value without re-reading the file
        std::fs::write(&path, format!("{hdr} wlan0: 0000   50.  -61.  -92.       0      0      0      0      0        0\n")).unwrap();
        assert_eq!(step(&mut w, &mut reg, &mut s, false), (Some(-42), Some(-95)));

        // Next slow_tick picks up the new reading
        assert_eq!(step(&mut w, &mut reg, &mut s, true), (Some(-61), Some(-92)));

        // Disconnecting clears the cached reading on slow_tick (after holding until then)
        std::fs::write(&path, hdr).unwrap();
        assert_eq!(step(&mut w, &mut reg, &mut s, false), (Some(-61), Some(-92)));
        assert_eq!(step(&mut w, &mut reg, &mut s, true), (None, None));
        assert_eq!(step(&mut w, &mut reg, &mut s, false), (None, None));
    }

    #[test]
    fn amd_throttles_vram_gtt_and_prefers_apu_gpu_metrics() {
        let tmp = crate::store::TmpDir::new("amd");
        let root = &tmp.0;
        put(root, "busy", "12\n");
        put(root, "vram", &(512u64 << 20).to_string());
        put(root, "gtt", &(256u64 << 20).to_string());
        put(root, "temp", "41000\n");
        put(root, "power", "15000000\n");

        let mut reg = Registry::new();
        let make_ids = |reg: &mut Registry, apu: bool| -> [u32; 10] {
            let p = if apu { "a1" } else { "a0" };
            let mut ids = [0u32; 10];
            for (k, n) in ["u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"].iter().enumerate() {
                if !n.is_empty() {
                    ids[k] = reg.add(&format!("{p}.{n}"), if k == 5 { 10 } else { 1 });
                }
            }
            if apu {
                ids[5] = reg.add("p.apu", 10);
                ids[6] = reg.add("p.apu.cpu", 10);
                ids[7] = reg.add("p.apu.soc", 10);
                ids[8] = reg.add("p.apu.gfx", 10);
            }
            ids
        };

        // 1. Discrete GPU: vram/gtt held between medium_ticks; busy/temp/power live every tick
        let mut dgpu = AmdState {
            idx: 0,
            pci: String::new(),
            apu: false,
            busy: open(root.join("busy")),
            vram: open(root.join("vram")),
            vram_last: None,
            gtt: open(root.join("gtt")),
            gtt_last: None,
            power: open(root.join("power")),
            metrics: None,
            temp: open(root.join("temp")),
            vram_total: 8 << 30,
            gtt_total: 16 << 30,
            ids: make_ids(&mut reg, false),
        };
        let mut s = Sample::new();
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, true);
        assert_eq!(s.get(dgpu.ids[0]), 12);
        assert_eq!(s.get(dgpu.ids[1]), 512);
        assert_eq!(s.get(dgpu.ids[2]), 8192);
        assert_eq!(s.get(dgpu.ids[3]), 256);
        assert_eq!(s.get(dgpu.ids[4]), 16384);
        assert_eq!(s.get(dgpu.ids[5]), 150);
        assert_eq!(s.get(dgpu.ids[9]), 41);

        put(root, "busy", "34\n");
        put(root, "vram", &(1024u64 << 20).to_string());
        put(root, "gtt", &(512u64 << 20).to_string());
        put(root, "temp", "49000\n");
        put(root, "power", "22000000\n");
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, false);
        assert_eq!(s.get(dgpu.ids[0]), 34);
        assert_eq!(s.get(dgpu.ids[1]), 512);
        assert_eq!(s.get(dgpu.ids[3]), 256);
        assert_eq!(s.get(dgpu.ids[5]), 220);
        assert_eq!(s.get(dgpu.ids[9]), 49);

        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, true);
        assert_eq!(s.get(dgpu.ids[1]), 1024);
        assert_eq!(s.get(dgpu.ids[3]), 512);

        // a GPU that stops answering: not its size alone, from memory
        put(root, "vram", "");
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut dgpu, &mut s, true);
        assert_eq!((s.get(dgpu.ids[1]), s.get(dgpu.ids[2])), (crate::codec::MISSING, crate::codec::MISSING));
        assert_eq!(s.get(dgpu.ids[4]), 16384);

        // 2. APU with gpu_metrics v2.2: temp/busy/socket power come from gpu_metrics,
        // skipping redundant sysfs reads; falls back to sysfs when fields are 0xFFFF.
        let mut gm = [0u8; 80];
        gm[2] = 2;
        gm[3] = 2;
        gm[4..6].copy_from_slice(&5460u16.to_le_bytes()); // 54.6 C -> 55
        gm[28..30].copy_from_slice(&6740u16.to_le_bytes()); // 67.4 % -> 67
        gm[40..42].copy_from_slice(&18u16.to_le_bytes()); // 18 W
        gm[42..44].copy_from_slice(&6000u16.to_le_bytes());
        gm[44..46].copy_from_slice(&5000u16.to_le_bytes());
        gm[46..48].copy_from_slice(&3000u16.to_le_bytes());
        std::fs::write(root.join("gpu_metrics"), gm).unwrap();

        let mut apu = AmdState {
            idx: 1,
            pci: String::new(),
            apu: true,
            busy: open(root.join("busy")),
            vram: open(root.join("vram")),
            vram_last: None,
            gtt: open(root.join("gtt")),
            gtt_last: None,
            power: open(root.join("power")),
            metrics: open(root.join("gpu_metrics")),
            temp: open(root.join("temp")),
            vram_total: 512 << 20,
            gtt_total: 8 << 30,
            ids: make_ids(&mut reg, true),
        };
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut apu, &mut s, true);
        assert_eq!(s.get(apu.ids[0]), 67);
        assert_eq!(s.get(apu.ids[9]), 55);
        assert_eq!(s.get(apu.ids[5]), 180);
        assert_eq!(s.get(apu.ids[6]), 60);
        assert_eq!(s.get(apu.ids[7]), 20);
        assert_eq!(s.get(apu.ids[8]), 30);

        // Unsupported temp/busy/socket in gpu_metrics (0xFFFF) fall back to sysfs
        gm[4..6].copy_from_slice(&0xFFFFu16.to_le_bytes());
        gm[28..30].copy_from_slice(&0xFFFFu16.to_le_bytes());
        gm[40..42].copy_from_slice(&0u16.to_le_bytes());
        std::fs::write(root.join("gpu_metrics"), gm).unwrap();
        s.reset(reg.count(), sys::now());
        sample_amd_gpu(&mut apu, &mut s, false);
        assert_eq!(s.get(apu.ids[0]), 34);
        assert_eq!(s.get(apu.ids[9]), 49);
        assert_eq!(s.get(apu.ids[5]), 220);

        // v2.0 (content_revision == 0) has a different header layout -> (None, None)
        gm[3] = 0;
        assert_eq!(amd_metrics_v2_temp_busy(&gm), (None, None));
    }

    #[test]
    fn adreno_gpu_discovery_and_sampling() {
        let tmp = crate::store::TmpDir::new("adreno");
        let root = &tmp.0;
        std::fs::create_dir_all(root.join("drivers/adreno")).unwrap();
        std::fs::create_dir_all(root.join("drivers/other")).unwrap();
        put(root, "devfreq/3d00000.gpu/cur_freq", "680000000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_active_time", "1000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "9000\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_status", "suspended\n");
        std::os::unix::fs::symlink(root.join("drivers/adreno"), root.join("devfreq/3d00000.gpu/device/driver")).unwrap();
        put(root, "devfreq/1d84000.ufshc/cur_freq", "200000000\n");
        std::fs::create_dir_all(root.join("devfreq/1d84000.ufshc/device")).unwrap();
        std::os::unix::fs::symlink(root.join("drivers/other"), root.join("devfreq/1d84000.ufshc/device/driver")).unwrap();
        put(root, "t0", "29400\n");
        put(root, "t1", "33600\n");

        let found = discover_adreno_in(&root.join("devfreq"));
        assert_eq!(found.len(), 1);
        let temps = vec![open(root.join("t0")).unwrap(), open(root.join("t1")).unwrap()];
        let mut reg = Registry::new();
        let mut gpu = open_adreno_gpu(&found[0], 0, true, &mut reg).unwrap();
        let mut s = Sample::new();

        // First sample establishes PM baseline; suspended -> 0 MHz; max temp -> 34 C; memt = 16 GiB / 2 = 8192 MiB
        let host_mem = 16u64 << 30;
        let t_gpu = max_temp(&temps);
        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, None, None, host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), crate::codec::MISSING);
        assert_eq!(s.get(reg.find("q0.mem").unwrap()), crate::codec::MISSING);
        assert_eq!(s.get(reg.find("q0.memt").unwrap()), 8192);
        assert_eq!(s.get(reg.find("q0.sm").unwrap()), 0);
        assert_eq!(s.get(reg.find("q0.t").unwrap()), 34);

        // Active with 750 ms active / 250 ms suspended -> 75% busy fallback, 680 MHz
        put(root, "devfreq/3d00000.gpu/device/power/runtime_active_time", "1750\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_suspended_time", "9250\n");
        put(root, "devfreq/3d00000.gpu/device/power/runtime_status", "active\n");
        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, None, None, host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), 75);
        assert_eq!(s.get(reg.find("q0.sm").unwrap()), 680);
        assert_eq!(s.get(reg.find("q0.t").unwrap()), 34);

        // Real `msm` fdinfo overrides PM busy % and supplies unprivileged memory;
        // privileged global GEM resident bytes override fdinfo memory when present.
        let msm = MsmGpuSample { util_pct: Some(12.4), mem_bytes: Some(460 << 20), clients: 3 };
        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, Some(msm), None, host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), 12);
        assert_eq!(s.get(reg.find("q0.mem").unwrap()), 460);

        s.reset(reg.count(), sys::now());
        sample_adreno_gpu(&mut gpu, t_gpu, Some(msm), Some(593 << 20), host_mem, &mut s);
        assert_eq!(s.get(reg.find("q0.u").unwrap()), 12);
        assert_eq!(s.get(reg.find("q0.mem").unwrap()), 593);

        // Counter reset is safely ignored without underflow
        assert_eq!(adreno_busy_pct((2000, 5000), (100, 5000)), None);
        assert_eq!(adreno_busy_pct((2000, 5000), (2000, 5000)), None);
    }

    #[test]
    fn qcom_core_map_matches_cluster_and_core_topology() {
        let tmp = crate::store::TmpDir::new("qcom-topo");
        let root = &tmp.0;
        for (cpu, cluster, core) in [(0, 0, 0), (1, 0, 1), (6, 1, 0)] {
            put(root, &format!("cpu{cpu}/topology/cluster_id"), &format!("{cluster}\n"));
            put(root, &format!("cpu{cpu}/topology/core_id"), &format!("{core}\n"));
        }
        let multi = vec![
            ("cpu_0_0_0_thermal".into(), "/hw/0".into()),
            ("cpu_0_0_1_thermal".into(), "/hw/1".into()),
            ("cpu_1_0_0_thermal".into(), "/hw/6".into()),
            ("cpuss0_thermal".into(), "/hw/ss".into()),
        ];
        let map = build_qcom_core_map(root, &multi);
        assert_eq!(map, vec![(0, vec!["/hw/0".into(), "/hw/1".into()]), (6, vec!["/hw/6".into()])]);
    }

    #[test]
    fn detect_core_tiers_handles_homogeneous_two_tier_three_tier_and_non_contiguous() {
        // 1. Homogeneous: returns empty.
        let tmp = crate::store::TmpDir::new("tiers-hom");
        for c in 0..4 {
            put(&tmp.0, &format!("cpu{c}/cpu_capacity"), "1024\n");
        }
        assert!(detect_core_tiers_in(&tmp.0).is_empty());

        // 2. Two-tier Snapdragon-style (6 E @ 553, 12 P @ 1024): contiguous cores.e=6.
        let tmp2 = crate::store::TmpDir::new("tiers-2");
        for c in 0..6 {
            put(&tmp2.0, &format!("cpu{c}/cpu_capacity"), "553\n");
        }
        for c in 6..18 {
            put(&tmp2.0, &format!("cpu{c}/cpu_capacity"), "1024\n");
        }
        let t2 = detect_core_tiers_in(&tmp2.0);
        assert_eq!(t2, [vec![b'E'; 6], vec![b'P'; 12]].concat());
        let mut info2 = String::new();
        write_core_tiers_info(&t2, &mut info2);
        assert_eq!(info2, "cores.e=6\ncores.types=EEEEEEPPPPPPPPPPPP\n");

        // 3. Three-tier (4 E, 4 P, 2 S) via cpu_capacity: emits cores.types.
        let tmp3 = crate::store::TmpDir::new("tiers-3");
        for (c, cap) in [(0, 400), (1, 400), (2, 400), (3, 400), (4, 800), (5, 800), (6, 800), (7, 800), (8, 1024), (9, 1024)] {
            put(&tmp3.0, &format!("cpu{c}/cpu_capacity"), &format!("{cap}\n"));
        }
        let t3 = detect_core_tiers_in(&tmp3.0);
        assert_eq!(t3, b"EEEEPPPPSS");
        let mut info3 = String::new();
        write_core_tiers_info(&t3, &mut info3);
        assert_eq!(info3, "cores.types=EEEEPPPPSS\n");

        // 4. Non-contiguous hybrid (Intel P-first via cpufreq fallback): emits cores.types.
        let tmp4 = crate::store::TmpDir::new("tiers-intel");
        for c in 0..4 {
            put(&tmp4.0, &format!("cpu{c}/cpufreq/cpuinfo_max_freq"), "5400000\n");
        }
        for c in 4..8 {
            put(&tmp4.0, &format!("cpu{c}/cpufreq/cpuinfo_max_freq"), "4200000\n");
        }
        let t4 = detect_core_tiers_in(&tmp4.0);
        assert_eq!(t4, b"PPPPEEEE");
        let mut info4 = String::new();
        write_core_tiers_info(&t4, &mut info4);
        assert_eq!(info4, "cores.types=PPPPEEEE\n");

        // 5. Hexagon CDSP remoteproc discovery.
        let rtmp = crate::store::TmpDir::new("qcom-rproc");
        put(&rtmp.0, "remoteproc1/name", "adsp\n");
        put(&rtmp.0, "remoteproc1/state", "running\n");
        put(&rtmp.0, "remoteproc2/name", "cdsp\n");
        put(&rtmp.0, "remoteproc2/state", "running\n");
        assert_eq!(discover_qcom_cdsp_state(&rtmp.0), Some(rtmp.0.join("remoteproc2/state")));
    }

    #[test]
    fn snapdragon_extras_codec_cooling_devfreq_pd_and_load_threads() {
        // 1. /proc/loadavg thread count parsing
        let (l, thr) = parse::parse_load_threads("0.42 0.38 0.35 2/842 12345\n").unwrap();
        assert_eq!(l, [0.42, 0.38, 0.35]);
        assert_eq!(thr, Some(842));

        // 2. Thermal throttle ratio mapping (0..=4)
        assert_eq!(thermal_level_from_ratio(0.0), 0);
        assert_eq!(thermal_level_from_ratio(0.1), 1);
        assert_eq!(thermal_level_from_ratio(0.3), 2);
        assert_eq!(thermal_level_from_ratio(0.6), 3);
        assert_eq!(thermal_level_from_ratio(0.9), 4);

        // 3. Qualcomm Iris video codec runtime-PM discovery
        let vtmp = crate::store::TmpDir::new("iris-v4l");
        let dev = vtmp.0.join("aa00000.video-codec");
        put(&dev, "power/runtime_active_time", "1000\n");
        put(&dev, "power/runtime_suspended_time", "9000\n");
        put(&vtmp.0, "v4l/video16/name", "qcom-iris-decoder\n");
        std::os::unix::fs::symlink(&dev, vtmp.0.join("v4l/video16/device")).unwrap();
        assert!(discover_media_codec_in(&vtmp.0.join("v4l")).is_some());

        // 4. Cooling device discovery
        let ctmp = crate::store::TmpDir::new("cooling");
        put(&ctmp.0, "cooling_device0/type", "cpufreq-cpu0\n");
        put(&ctmp.0, "cooling_device0/cur_state", "2\n");
        put(&ctmp.0, "cooling_device0/max_state", "18\n");
        put(&ctmp.0, "cooling_device1/type", "devfreq-3d00000.gpu\n");
        put(&ctmp.0, "cooling_device1/cur_state", "0\n");
        put(&ctmp.0, "cooling_device1/max_state", "10\n");
        put(&ctmp.0, "cooling_device2/type", "ath12k_thermal\n");
        put(&ctmp.0, "cooling_device2/cur_state", "0\n");
        put(&ctmp.0, "cooling_device2/max_state", "100\n");
        let cool = discover_cooling_devices_in(&ctmp.0);
        assert_eq!(cool.len(), 3);
        assert_eq!(cool[0].label, "CPU cluster 0 throttle");
        assert_eq!(cool[1].label, "GPU throttle");
        assert_eq!(cool[2].label, "Wi-Fi throttle");

        // 5. Devfreq (DDR/LLCC/DDR-QoS), backlight, governor, charge limit, and USB-C PD sensors
        let stmp = crate::store::TmpDir::new("extra-sensors");
        put(&stmp.0, "devfreq/ddr/cur_freq", "2736000000\n");
        put(&stmp.0, "devfreq/ddr/max_freq", "4761000000\n");
        put(&stmp.0, "devfreq/ddr-qos/cur_freq", "25\n");
        put(&stmp.0, "devfreq/ddr-qos/max_freq", "100\n");
        put(&stmp.0, "devfreq/llcc/cur_freq", "725000000\n");
        put(&stmp.0, "devfreq/llcc/max_freq", "1211000000\n");
        put(&stmp.0, "backlight/dp_aux_backlight/brightness", "1024\n");
        put(&stmp.0, "backlight/dp_aux_backlight/max_brightness", "2048\n");
        put(&stmp.0, "cpu/cpufreq/policy0/scaling_governor", "schedutil\n");
        put(&stmp.0, "acpi_profile", "balanced\n");
        put(&stmp.0, "ps/bat0/type", "Battery\n");
        put(&stmp.0, "ps/bat0/charge_control_end_threshold", "80\n");
        put(&stmp.0, "ps/hidpp_battery_0/type", "Battery\n");
        put(&stmp.0, "ps/hidpp_battery_0/scope", "Device\n");
        put(&stmp.0, "ps/hidpp_battery_0/model_name", "MX Master 3S\n");
        put(&stmp.0, "ps/hidpp_battery_0/capacity", "74\n");
        put(&stmp.0, "ps/hidpp_battery_0/charge_control_end_threshold", "60\n");
        put(&stmp.0, "ps/hidpp_battery_1/type", "Battery\n");
        put(&stmp.0, "ps/hidpp_battery_1/scope", "Device\n");
        put(&stmp.0, "ps/hidpp_battery_1/capacity_level", "High\n");
        put(&stmp.0, "ps/hidpp_battery_2/type", "Battery\n");
        put(&stmp.0, "ps/hidpp_battery_2/scope", "Device\n");
        put(&stmp.0, "ps/hidpp_battery_2/model_name", "MX Master 3S\n");
        put(&stmp.0, "ps/hidpp_battery_2/capacity", "50\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/type", "USB\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/online", "1\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/voltage_now", "20000000\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/current_now", "2000000\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/voltage_max", "20000000\n");
        put(&stmp.0, "ps/ucsi-source-psy-01/current_max", "3250000\n");
        let mut out = String::from("t=1\n\n");
        write_linux_extra_sensors(
            &stmp.0.join("devfreq"),
            &stmp.0.join("ps"),
            &stmp.0.join("backlight"),
            &stmp.0.join("cpu"),
            &stmp.0.join("acpi_profile"),
            &mut out,
        );
        assert!(out.contains("memory\tDDR Clock\tMHz\t2736"), "{out}");
        assert!(out.contains("memory\tDDR Demand\t%\t25"), "{out}");
        assert!(out.contains("soc\tSystem Cache (LLCC)\tMHz\t725"), "{out}");
        assert!(out.contains("power\tDisplay brightness\t%\t50"), "{out}");
        assert!(out.contains("power\tPower profile\t\tbalanced"), "{out}");
        assert!(out.contains("power\tCPU governor\t\tschedutil"), "{out}");
        assert!(out.contains("battery\tCharge limit\t%\t80"), "{out}");
        assert!(!out.contains("battery\tCharge limit\t%\t60"), "{out}");
        assert!(out.contains("battery\tMX Master 3S\t%\t74"), "{out}");
        assert!(out.contains("battery\tMX Master 3S 2\t%\t50"), "{out}");
        assert!(out.contains("battery\tHID device 1\t\tHigh"), "{out}");
        assert!(out.contains("power\tUSB-C PD\tW\t40"), "{out}");
    }

    /// Live check on a real host: `cargo test sample_live -- --ignored --nocapture`.
    /// Prints every series after a second sample, the info keys, and the
    /// mean per-sample cost (wall and thread CPU) over 20 more samples.
    #[test]
    #[ignore]
    fn sample_live() {
        let mut reg = Registry::new();
        let mut l = Linux::new(&mut reg).unwrap();
        let mut s = Sample::new();
        for _ in 0..2 {
            s.reset(reg.count(), sys::now());
            l.sample(&mut reg, &mut s);
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        for id in 0..reg.count() as u32 {
            let se = reg.get(id);
            let v = s.get(id);
            if v == crate::codec::MISSING {
                println!("{:<16} -", se.name);
            } else {
                println!("{:<16} {}", se.name, v as f64 / se.scale as f64);
            }
        }
        let mut info = String::new();
        l.info(&mut info);
        print!("{info}");
        l.set_profile(true);
        let n = 20;
        let (mut wall, mut cpu) = (0u64, 0u64);
        for _ in 0..n {
            std::thread::sleep(std::time::Duration::from_millis(500));
            s.reset(reg.count(), sys::now());
            let (w0, c0) = (sys::mono_ns(), sys::thread_cpu_ns());
            l.sample(&mut reg, &mut s);
            wall += sys::mono_ns() - w0;
            cpu += sys::thread_cpu_ns() - c0;
        }
        println!("per sample: {} us wall, {} us cpu ({} series)", wall / n / 1000, cpu / n / 1000, reg.count());
        for (name, ns) in l.profile() {
            println!("  {name:<9} {} us", ns / n / 1000);
        }
    }
}

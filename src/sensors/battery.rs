//! Linux `/sys/class/power_supply` battery reading with persistent open FDs.
use super::{Battery, RawBattery, build_battery, parse_uevent};

pub(super) const POWER_SUPPLY: &str = "/sys/class/power_supply";

/// A battery from the bytes of its uevent, if it reports a charge or a state.
pub fn battery_from_uevent(raw: &[u8]) -> Option<Battery> {
    let b = parse_uevent(&String::from_utf8_lossy(raw));
    (b.pct.is_some() || !b.state.is_empty()).then_some(b)
}

#[derive(Clone, Copy, Default)]
struct BatteryStatic {
    cycles: Option<f64>,
    full_wh: Option<f64>,
    design_wh: Option<f64>,
    full_mah: Option<f64>,
    design_mah: Option<f64>,
}

struct BatteryDyn {
    status: Option<std::fs::File>,
    capacity: Option<std::fs::File>,
    voltage_now: Option<std::fs::File>,
    power_now: Option<std::fs::File>,
    current_now: Option<std::fs::File>,
    energy_now: Option<std::fs::File>,
    charge_now: Option<std::fs::File>,
    temp: Option<std::fs::File>,
    meta: BatteryStatic,
    uevent: Option<std::fs::File>,
}

enum BatterySource {
    /// Persistent open handles to only the dynamic sysfs attributes (`status`,
    /// `capacity`, `voltage_now`, `power_now`/`current_now`, `energy_now`/
    /// `charge_now`, `temp`) so reads avoid forcing firmware/EC drivers to
    /// evaluate 15+ static/unused `uevent` properties on every tick.
    Dyn(Box<BatteryDyn>),
    /// Fallback for synthetic fixtures or unusual drivers that only expose
    /// `uevent` without individual attribute files.
    Uevent(std::fs::File),
}

fn pread_f64(f: &std::fs::File) -> Option<f64> {
    let mut b = [0u8; 32];
    let raw = crate::sys::pread_one(f, &mut b)?;
    crate::collect::parse::parse_i64_bytes(raw)
        .map(|x| x as f64)
        .or_else(|| std::str::from_utf8(raw).ok().and_then(|s| s.trim_matches([' ', '\n', '\r']).parse::<f64>().ok()))
}

fn read_small_f64(path: &str) -> Option<f64> {
    crate::sys::read_small(path)?.parse::<f64>().ok()
}

fn probe_f64(dir: &str, name: &str, div: f64) -> (Option<std::fs::File>, Option<f64>) {
    let Ok(f) = std::fs::File::open(format!("{dir}/{name}")) else {
        return (None, None);
    };
    // Keep the opened handle even when the initial read returns ENODATA/empty
    // (e.g., power_now/current_now/temp while at 100% Full on AC) so telemetry
    // recovers as soon as the battery starts discharging or charging.
    let val = pread_f64(&f).map(|v| v / div);
    (Some(f), val)
}

/// A power_supply battery handle kept open and re-read with `pread` into
/// stack buffers (sysfs regenerates the text on every read at offset 0).
pub struct BatteryFile {
    source: BatterySource,
}

impl BatteryFile {
    /// The battery now, `None` when the read fails (battery gone) or it
    /// reports neither a charge nor a state.
    pub fn read(&self) -> Option<Battery> {
        match &self.source {
            BatterySource::Uevent(file) => {
                let mut buf = [0u8; 4096];
                battery_from_uevent(crate::sys::pread_one(file, &mut buf)?)
            }
            BatterySource::Dyn(d) => {
                let mut sb = [0u8; 32];
                let mut any_ok = false;
                let status = match d.status.as_ref().and_then(|f| crate::sys::pread_one(f, &mut sb)) {
                    Some(raw) => {
                        any_ok = true;
                        std::str::from_utf8(raw).ok().map_or("", |s| s.trim_matches([' ', '\n', '\r']))
                    }
                    None => "",
                };
                let mut rd = |f: &Option<std::fs::File>, div: f64| -> Option<f64> {
                    let v = pread_f64(f.as_ref()?)?;
                    any_ok = true;
                    Some(v / div)
                };
                let pct = rd(&d.capacity, 1.0);
                let volts = rd(&d.voltage_now, 1e6);
                let power_w = rd(&d.power_now, 1e6);
                let current_a = rd(&d.current_now, 1e6);
                let en_now = rd(&d.energy_now, 1e6);
                let ch_now = if en_now.is_none() { rd(&d.charge_now, 1e3) } else { None };
                let temp = rd(&d.temp, 10.0);
                if !any_ok {
                    if let Some(u) = &d.uevent {
                        let mut buf = [0u8; 4096];
                        return battery_from_uevent(crate::sys::pread_one(u, &mut buf)?);
                    }
                    return None;
                }
                build_battery(RawBattery {
                    status,
                    pct,
                    cycles: d.meta.cycles,
                    full_wh: d.meta.full_wh,
                    design_wh: d.meta.design_wh,
                    en_now,
                    full_mah: d.meta.full_mah,
                    design_mah: d.meta.design_mah,
                    ch_now,
                    power_w,
                    current_a,
                    volts,
                    temp,
                })
            }
        }
    }

    /// Open `power_supply` `name` under `root` and capture its initial reading
    /// in one pass (no duplicate read at discovery). Prefers persistent handles
    /// to the dynamic sysfs attributes and falls back to `uevent` when those
    /// are absent.
    fn open_and_read(root: &str, name: &str) -> Option<(BatteryFile, Option<Battery>)> {
        let dir = format!("{root}/{name}");
        let mut sb = [0u8; 32];
        let (status_file, status_str) = match std::fs::File::open(format!("{dir}/status")) {
            Ok(f) => {
                let s = crate::sys::pread_one(&f, &mut sb).and_then(|raw| std::str::from_utf8(raw).ok()).map_or("", |s| s.trim_matches([' ', '\n', '\r']));
                (Some(f), s)
            }
            Err(_) => (None, ""),
        };
        let (capacity_file, pct) = probe_f64(&dir, "capacity", 1.0);
        if status_file.is_some() || capacity_file.is_some() {
            let (voltage_now, volts) = probe_f64(&dir, "voltage_now", 1e6);
            let (power_now, power_w) = probe_f64(&dir, "power_now", 1e6);
            let (current_now, current_a) = probe_f64(&dir, "current_now", 1e6);
            let (energy_now, en_now) = probe_f64(&dir, "energy_now", 1e6);
            // `charge_now` is only consulted when `energy_now` is unavailable;
            // skipping it when `energy_now` works avoids an extra ENODATA EC/PMIC RPC.
            let (charge_now, ch_now) = if en_now.is_none() { probe_f64(&dir, "charge_now", 1e3) } else { (None, None) };
            let (temp_file, temp) = probe_f64(&dir, "temp", 10.0);

            let full_wh = read_small_f64(&format!("{dir}/energy_full")).map(|v| v / 1e6);
            let design_wh = read_small_f64(&format!("{dir}/energy_full_design")).map(|v| v / 1e6);
            let (full_mah, design_mah) = if full_wh.is_none() && design_wh.is_none() {
                (read_small_f64(&format!("{dir}/charge_full")).map(|v| v / 1e3), read_small_f64(&format!("{dir}/charge_full_design")).map(|v| v / 1e3))
            } else {
                (None, None)
            };
            let cycles = read_small_f64(&format!("{dir}/cycle_count"));
            let meta = BatteryStatic { cycles, full_wh, design_wh, full_mah, design_mah };
            let reading = build_battery(RawBattery {
                status: status_str,
                pct,
                cycles: meta.cycles,
                full_wh: meta.full_wh,
                design_wh: meta.design_wh,
                en_now,
                full_mah: meta.full_mah,
                design_mah: meta.design_mah,
                ch_now,
                power_w,
                current_a,
                volts,
                temp,
            });
            let uevent = std::fs::File::open(format!("{dir}/uevent")).ok();
            let bf = BatteryFile {
                source: BatterySource::Dyn(Box::new(BatteryDyn {
                    status: status_file,
                    capacity: capacity_file,
                    voltage_now,
                    power_now,
                    current_now,
                    energy_now,
                    charge_now,
                    temp: temp_file,
                    meta,
                    uevent,
                })),
            };
            return Some((bf, reading));
        }
        let file = std::fs::File::open(format!("{dir}/uevent")).ok()?;
        let bf = BatteryFile { source: BatterySource::Uevent(file) };
        let reading = bf.read();
        Some((bf, reading))
    }

    /// The first system power_supply of type Battery under `root` that reports a
    /// charge or a state, opened, with its reading. Skips peripheral batteries
    /// (`scope == "Device"`, e.g. Bluetooth headsets, mice, keyboards) so they
    /// never override the host's main battery.
    pub fn find_at(root: &str) -> Option<(BatteryFile, Battery)> {
        let mut names = crate::sys::list_dir(root);
        names.sort_unstable();
        names.into_iter().find_map(|name| {
            if crate::sys::read_small(format!("{root}/{name}/type"))? != "Battery" {
                return None;
            }
            if crate::sys::read_small(format!("{root}/{name}/scope")).as_deref() == Some("Device") {
                return None;
            }
            let (f, b) = BatteryFile::open_and_read(root, &name)?;
            Some((f, b?))
        })
    }

    /// Linux batteries (/sys/class/power_supply).
    pub fn find() -> Option<(BatteryFile, Battery)> {
        Self::find_at(POWER_SUPPLY)
    }
}

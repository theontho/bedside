//! Series names (docs/PROTOCOL.md, "Series"), so a client need not spell
//! them: constants for the fixed ones, functions for those named after a
//! filesystem, disk, interface, core or GPU, [`unit()`] for the unit of any
//! of them, and classification helpers ([`group()`], [`power_role()`],
//! [`is_power()`], [`is_whole_system_power()`]) so clients do not need to
//! hardcode lists of platform rails or prefixes.
//!
//! A value in a live sample or a history answer is stored as an integer;
//! the real value is the stored one divided by the series' scale, which
//! the daemon sends with every directory (`D`) and history answer (`R`,
//! `C`), and which bedside-client applies for you. The scale noted on each
//! constant here is the one bedside's daemon uses today; trust the one the
//! daemon sends.
//!
//! A host has only the series it can measure: a name missing from the
//! directory (or a value missing from a sample) means "not measured here".
//!
//! ```
//! use bedside_proto::series::{self, PowerRole, SeriesGroup};
//!
//! assert_eq!(series::CPU, "cpu");
//! assert_eq!(series::fs_avail("root"), "fs.root.avail");
//! assert_eq!(series::unit(series::MEM_USED), Some("MiB"));
//! assert_eq!(series::unit("g0.pw"), Some("W"));
//! assert_eq!(series::group("i0.sm"), SeriesGroup::Gpu);
//! assert_eq!(series::power_role(series::P_PSYS), Some(PowerRole::System));
//! assert!(series::is_whole_system_power(series::P_MODULE));
//! assert!(series::is_power("i0.pw") && !series::is_whole_system_power("i0.pw"));
//! ```

/// CPU busy, all CPUs: % (scale 10)
pub const CPU: &str = "cpu";
/// CPU time in user mode: % (scale 1)
pub const CPU_USR: &str = "cpu.usr";
/// CPU time in the kernel: % (scale 1)
pub const CPU_SYS: &str = "cpu.sys";
/// CPU time waiting for I/O (Linux): % (scale 1)
pub const CPU_IOW: &str = "cpu.iow";
/// CPU time of niced processes: % (scale 1)
pub const CPU_NICE: &str = "cpu.nice";
/// Efficiency cluster busy (Apple Silicon, hybrid Linux/Windows CPUs): % (scale 1)
pub const CPU_E: &str = "cpu.e";
/// Performance cluster busy (Apple Silicon, hybrid Linux/Windows CPUs): % (scale 1)
pub const CPU_P: &str = "cpu.p";
/// Super / prime cluster busy (3-tier chips such as M6 / Oryon): % (scale 1)
pub const CPU_S: &str = "cpu.s";
/// the busiest logical CPU: % (scale 10)
pub const CPU_MAX: &str = "cpu.max";
/// logical CPUs at or above 80 % busy (scale 1)
pub const CPU_NBUSY: &str = "cpu.nbusy";
/// mean CPU frequency: MHz (scale 1)
pub const CPU_MHZ: &str = "cpu.mhz";
/// Apple efficiency cluster frequency: MHz (scale 1)
pub const CPU_E_MHZ: &str = "cpu.e.mhz";
/// Apple performance cluster frequency: MHz (scale 1)
pub const CPU_P_MHZ: &str = "cpu.p.mhz";
/// Apple super cluster frequency (3-tier chips such as M6): MHz (scale 1)
pub const CPU_S_MHZ: &str = "cpu.s.mhz";
/// Apple Neural Engine active residency: % (scale 1)
pub const ANE_U: &str = "ane.u";
/// Apple hardware video encoder active residency: % (scale 1)
pub const MEDIA_ENC: &str = "media.enc";
/// Apple hardware video decoder active residency: % (scale 1)
pub const MEDIA_DEC: &str = "media.dec";
/// unified memory / DRAM bandwidth (read + write): GB/s (scale 10)
pub const MEM_BW: &str = "mem.bw";
/// 1-minute load average (scale 100)
pub const LOAD1: &str = "load1";
/// 5-minute load average (scale 100)
pub const LOAD5: &str = "load5";
/// 15-minute load average (scale 100)
pub const LOAD15: &str = "load15";

/// memory installed: MiB (scale 1)
pub const MEM_TOTAL: &str = "mem.total";
/// memory available to new work: MiB (scale 1)
pub const MEM_AVAIL: &str = "mem.avail";
/// memory in use (macOS: app + wired + compressed): MiB (scale 1)
pub const MEM_USED: &str = "mem.used";
/// file cache: MiB (scale 1)
pub const MEM_CACHE: &str = "mem.cache";
/// swap space: MiB (scale 1)
pub const SWAP_TOTAL: &str = "swap.total";
/// swap in use: MiB (scale 1)
pub const SWAP_USED: &str = "swap.used";

/// whole-machine power (Mac battery controller or Windows Energy Meter): W (scale 10)
pub const P_SYS: &str = "p.sys";
/// Linux RAPL platform (`psys`) power: W (scale 10)
pub const P_PSYS: &str = "p.psys";
/// RAPL CPU package power: W (scale 10)
pub const P_PKG: &str = "p.pkg";
/// RAPL CPU cores power: W (scale 10)
pub const P_CORE: &str = "p.core";
/// AMD APU power: W (scale 10)
pub const P_APU: &str = "p.apu";
/// Jetson AGX Orin module input power: W (scale 10)
pub const P_MODULE: &str = "p.module";
/// Apple or Windows CPU power: W (scale 10)
pub const P_CPU: &str = "p.cpu";
/// Apple or Windows GPU power: W (scale 10)
pub const P_GPU: &str = "p.gpu";
/// Apple Neural Engine power: W (scale 10)
pub const P_ANE: &str = "p.ane";
/// NPU / neural accelerator power: W (scale 10)
pub const P_NPU: &str = "p.npu";
/// NPU engine utilization: % (scale 1)
pub const NPU_U: &str = "npu.u";
/// NPU memory used: MiB (scale 1)
pub const NPU_MEM: &str = "npu.mem";
/// NPU memory budget / total: MiB (scale 1)
pub const NPU_MEMT: &str = "npu.memt";
/// RAPL, Apple or Windows DRAM power: W (scale 10)
pub const P_DRAM: &str = "p.dram";
/// Mac built-in display backlight power: W (scale 10)
pub const P_DISPLAY: &str = "p.display";
/// Mac or Windows laptop adapter input: W (scale 10)
pub const P_IN: &str = "p.in";

/// battery charge: % (scale 1)
pub const BATT: &str = "batt";
/// battery power, + charging, − discharging: W (scale 10)
pub const BATT_W: &str = "batt.w";
/// 1 on external power (scale 1)
pub const AC: &str = "ac";
/// CPU temperature: °C (scale 1)
pub const T_CPU: &str = "t.cpu";
/// Efficiency cluster CPU temperature (when per-core `t.c.N` is absent): °C (scale 1)
pub const T_CPU_E: &str = "t.cpu.e";
/// Performance cluster CPU temperature (when per-core `t.c.N` is absent): °C (scale 1)
pub const T_CPU_P: &str = "t.cpu.p";
/// Super / prime cluster CPU temperature (when per-core `t.c.N` is absent): °C (scale 1)
pub const T_CPU_S: &str = "t.cpu.s";
/// NPU temperature: °C (scale 1)
pub const T_NPU: &str = "t.npu";
/// processes (scale 1)
pub const PROCS: &str = "procs";

/// `c.N`: logical CPU `n` busy, % (scale 1)
pub fn core(n: usize) -> String {
    format!("c.{n}")
}

/// `fs.<label>.used`: space used, MiB (scale 1): the size minus the space
/// free to unprivileged users, so used + avail = size (the `df` view), on
/// filesystems that reserve blocks for root too
pub fn fs_used(label: &str) -> String {
    format!("fs.{label}.used")
}

/// `fs.<label>.size`: the filesystem's size, MiB (scale 1)
pub fn fs_size(label: &str) -> String {
    format!("fs.{label}.size")
}

/// `fs.<label>.avail`: space free to unprivileged users, MiB (scale 1)
pub fn fs_avail(label: &str) -> String {
    format!("fs.{label}.avail")
}

/// `d.<dev>.r`: disk reads, KiB/s (scale 1)
pub fn disk_read(dev: &str) -> String {
    format!("d.{dev}.r")
}

/// `d.<dev>.w`: disk writes, KiB/s (scale 1)
pub fn disk_write(dev: &str) -> String {
    format!("d.{dev}.w")
}

/// `d.<dev>.u`: disk busy time, % (scale 1)
pub fn disk_util(dev: &str) -> String {
    format!("d.{dev}.u")
}

/// `n.<if>.rx`: received, KiB/s (scale 1)
pub fn net_rx(iface: &str) -> String {
    format!("n.{iface}.rx")
}

/// `n.<if>.tx`: sent, KiB/s (scale 1)
pub fn net_tx(iface: &str) -> String {
    format!("n.{iface}.tx")
}

/// `fan.N`: fan speed, rpm (scale 1)
pub fn fan(n: usize) -> String {
    format!("fan.{n}")
}

/// The role of a power reading (measured in watts), returned by
/// [`power_role()`].
///
/// Later versions may add variants as new platforms expose distinct rails;
/// match with a `_` arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PowerRole {
    /// Whole-system, whole-platform, or whole-module power (`p.sys`, `p.psys`,
    /// `p.module`).
    System,
    /// Power drawn from an external AC adapter (`p.in`).
    Adapter,
    /// Battery charge/discharge power (`batt.w`, signed: + charging, − discharging).
    Battery,
    /// Whole CPU or APU socket package power (`p.pkg`, `p.apu`).
    CpuPackage,
    /// CPU core or cluster sub-rail (`p.core`, `p.cpu`, `p.apu.cpu`).
    CpuSubrail,
    /// GPU power (`p.gpu`, `p.apu.gfx`, `gN.pw`, `aN.pw`, `iN.pw`, ...).
    Gpu,
    /// Dedicated accelerator power such as Apple Neural Engine (`p.ane`).
    Accelerator,
    /// Memory / DRAM power (`p.dram`).
    Memory,
    /// Built-in display backlight power (`p.display`).
    Display,
    /// Another `p.*` rail (`p.apu.soc`, `p.module.*`, or a rail added by a
    /// newer daemon).
    Other,
}

impl PowerRole {
    /// Whether this rail measures whole-system, whole-platform, or
    /// whole-module power ([`PowerRole::System`]).
    ///
    /// ```
    /// use bedside_proto::series::PowerRole;
    ///
    /// assert!(PowerRole::System.is_whole_system());
    /// assert!(!PowerRole::CpuPackage.is_whole_system());
    /// assert!(!PowerRole::Adapter.is_whole_system());
    /// ```
    pub const fn is_whole_system(self) -> bool {
        matches!(self, PowerRole::System)
    }

    /// Whether this rail is a component sub-rail rather than whole-system,
    /// adapter, or battery power.
    ///
    /// ```
    /// use bedside_proto::series::PowerRole;
    ///
    /// assert!(PowerRole::CpuPackage.is_subrail());
    /// assert!(PowerRole::Gpu.is_subrail());
    /// assert!(!PowerRole::System.is_subrail());
    /// assert!(!PowerRole::Adapter.is_subrail());
    /// assert!(!PowerRole::Battery.is_subrail());
    /// ```
    pub const fn is_subrail(self) -> bool {
        !matches!(self, PowerRole::System | PowerRole::Adapter | PowerRole::Battery)
    }
}

/// Functional group of a series name, returned by [`group()`].
///
/// Later versions may add variants; match with a `_` arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SeriesGroup {
    /// CPU utilization, per-core load, frequency, and load averages (`cpu`,
    /// `cpu.*`, `c.N`, `load1`, `load5`, `load15`).
    Cpu,
    /// RAM, caches, compressor, zram, ZFS ARC, and macOS memory pressure
    /// (`mem.*`, `zram.*`, `arc.*`).
    Memory,
    /// Swap space, swap I/O, and major page faults (`swap.*`, `majflt`).
    Swap,
    /// Block device throughput and utilization (`d.<dev>.*`).
    Disk,
    /// Mounted filesystem capacity and free space (`fs.<label>.*`).
    Filesystem,
    /// Network interface throughput and cumulative traffic (`n.<if>.*`).
    Network,
    /// Wi-Fi signal, noise, and link rate (`wifi.*`).
    Wifi,
    /// GPU utilization, memory, clocks, temperature, fan, and power (`gN.*`,
    /// `aN.*`, `iN.*`, `mN.*`, `vN.*`, `qN.*`).
    Gpu,
    /// Dedicated accelerator / NPU utilization and memory (`npu.*`).
    Accelerator,
    /// System and component power rails and power alarms (`p.*`, `pi.uv`).
    Power,
    /// Temperatures and thermal pressure (`t.*`, `thermal`).
    Temperature,
    /// Chassis fan speeds (`fan.N`).
    Fan,
    /// Battery charge, runtime, power, and external power state (`batt`,
    /// `batt.*`, `ac`).
    Battery,
    /// Linux PSI pressure and stall metrics (`psi.*`, `stall.*`).
    Pressure,
    /// Process counts, scheduler queue counts, and fork rate (`procs`,
    /// `procs.*`, `forks`).
    Process,
    /// A series this version does not recognize.
    Other,
}

/// Role of a power reading (measured in watts), or `None` when `name` is not a
/// power reading.
///
/// Covers every `p.*` rail (including future rails as [`PowerRole::Other`]),
/// battery power (`batt.w`), and per-GPU power series (`gN.pw`, `aN.pw`,
/// `iN.pw`, ...). Power *limits* (`gN.pl`, `iN.pl`) and non-watt status or
/// alarm series (`ac`, `pi.uv`, `batt`) return `None`.
///
/// ```
/// use bedside_proto::series::{self, PowerRole};
///
/// assert_eq!(series::power_role(series::P_SYS), Some(PowerRole::System));
/// assert_eq!(series::power_role(series::P_PSYS), Some(PowerRole::System));
/// assert_eq!(series::power_role(series::P_MODULE), Some(PowerRole::System));
/// assert_eq!(series::power_role(series::P_PKG), Some(PowerRole::CpuPackage));
/// assert_eq!(series::power_role(series::P_CORE), Some(PowerRole::CpuSubrail));
/// assert_eq!(series::power_role("g0.pw"), Some(PowerRole::Gpu));
/// assert_eq!(series::power_role("i0.pw"), Some(PowerRole::Gpu));
/// assert_eq!(series::power_role(series::BATT_W), Some(PowerRole::Battery));
/// assert_eq!(series::power_role(series::P_DISPLAY), Some(PowerRole::Display));
/// assert_eq!(series::power_role("g0.pl"), None);
/// assert_eq!(series::power_role("cpu"), None);
/// ```
pub fn power_role(name: &str) -> Option<PowerRole> {
    match name {
        P_SYS | P_PSYS | P_MODULE => Some(PowerRole::System),
        P_IN => Some(PowerRole::Adapter),
        BATT_W => Some(PowerRole::Battery),
        P_PKG | P_APU => Some(PowerRole::CpuPackage),
        P_CORE | P_CPU | "p.apu.cpu" => Some(PowerRole::CpuSubrail),
        P_GPU | "p.apu.gfx" => Some(PowerRole::Gpu),
        P_ANE | P_NPU => Some(PowerRole::Accelerator),
        P_DRAM => Some(PowerRole::Memory),
        P_DISPLAY => Some(PowerRole::Display),
        _ => {
            let (head, rest) = name.split_once('.')?;
            if rest.is_empty() {
                return None;
            }
            if head == "p" {
                Some(PowerRole::Other)
            } else if is_gpu_prefix(head) && rest == "pw" {
                Some(PowerRole::Gpu)
            } else {
                None
            }
        }
    }
}

/// Whether `name` is a power reading (in watts): equivalent to
/// [`power_role`]`(name).is_some()`.
///
/// This includes `p.*` rails, `batt.w`, and GPU board power (`gN.pw`, `aN.pw`,
/// `iN.pw`, ...), and excludes power limits (`gN.pl`, `iN.pl`) and alarms
/// (`pi.uv`).
///
/// ```
/// use bedside_proto::series;
///
/// assert!(series::is_power(series::P_SYS));
/// assert!(series::is_power(series::BATT_W));
/// assert!(series::is_power("a0.pw"));
/// assert!(!series::is_power("g0.pl"));
/// assert!(!series::is_power("pi.uv"));
/// ```
pub fn is_power(name: &str) -> bool {
    power_role(name).is_some()
}

/// Whether `name` measures whole-system, whole-platform, or whole-module
/// power (`p.sys`, `p.psys`, `p.module`): equivalent to
/// [`power_role`]`(name).is_some_and(`[`PowerRole::is_whole_system`]`)`.
///
/// ```
/// use bedside_proto::series;
///
/// assert!(series::is_whole_system_power(series::P_SYS));
/// assert!(series::is_whole_system_power(series::P_PSYS));
/// assert!(series::is_whole_system_power(series::P_MODULE));
/// assert!(!series::is_whole_system_power(series::P_PKG));
/// assert!(!series::is_whole_system_power("p.module.5v"));
/// assert!(!series::is_whole_system_power(series::P_IN));
/// ```
pub fn is_whole_system_power(name: &str) -> bool {
    power_role(name).is_some_and(PowerRole::is_whole_system)
}

/// Functional group of a series name (docs/PROTOCOL.md, "Series").
///
/// Note that per-GPU power series (`gN.pw`, `aN.pw`, `iN.pw`) belong to
/// [`SeriesGroup::Gpu`] and battery power (`batt.w`) belongs to
/// [`SeriesGroup::Battery`]; use [`is_power()`] or [`power_role()`] to find
/// every power reading across all groups.
///
/// ```
/// use bedside_proto::series::{self, SeriesGroup};
///
/// assert_eq!(series::group(series::CPU), SeriesGroup::Cpu);
/// assert_eq!(series::group("c.3"), SeriesGroup::Cpu);
/// assert_eq!(series::group(series::MEM_USED), SeriesGroup::Memory);
/// assert_eq!(series::group("d.nvme0n1.u"), SeriesGroup::Disk);
/// assert_eq!(series::group("fs.root.avail"), SeriesGroup::Filesystem);
/// assert_eq!(series::group("n.eth0.rx"), SeriesGroup::Network);
/// assert_eq!(series::group("i0.pw"), SeriesGroup::Gpu);
/// assert_eq!(series::group(series::P_PSYS), SeriesGroup::Power);
/// assert_eq!(series::group(series::BATT_W), SeriesGroup::Battery);
/// assert_eq!(series::group("unknown"), SeriesGroup::Other);
/// ```
pub fn group(name: &str) -> SeriesGroup {
    match name {
        "cpu" | "load1" | "load5" | "load15" | "ctxt" | "intr" => return SeriesGroup::Cpu,
        "majflt" => return SeriesGroup::Swap,
        "procs" | "forks" => return SeriesGroup::Process,
        "batt" | "ac" => return SeriesGroup::Battery,
        "thermal" => return SeriesGroup::Temperature,
        "pi.uv" => return SeriesGroup::Power,
        _ => {}
    }
    let Some((head, rest)) = name.split_once('.') else {
        return SeriesGroup::Other;
    };
    if rest.is_empty() {
        return SeriesGroup::Other;
    }
    match head {
        "cpu" => SeriesGroup::Cpu,
        "c" if is_ascii_digits(rest) => SeriesGroup::Cpu,
        "mem" | "zram" | "arc" => SeriesGroup::Memory,
        "swap" => SeriesGroup::Swap,
        "d" => SeriesGroup::Disk,
        "md" => SeriesGroup::Disk,
        "fs" => SeriesGroup::Filesystem,
        "zfs" => SeriesGroup::Filesystem,
        "n" | "tcp" => SeriesGroup::Network,
        "wifi" => SeriesGroup::Wifi,
        "p" => SeriesGroup::Power,
        "t" => SeriesGroup::Temperature,
        "fan" if is_ascii_digits(rest) => SeriesGroup::Fan,
        "batt" => SeriesGroup::Battery,
        "psi" | "stall" => SeriesGroup::Pressure,
        "procs" | "cg" => SeriesGroup::Process,
        "ane" | "media" => SeriesGroup::Gpu,
        "npu" => SeriesGroup::Accelerator,
        _ if is_gpu_prefix(head) => SeriesGroup::Gpu,
        _ => SeriesGroup::Other,
    }
}

/// The unit of a series, as docs/PROTOCOL.md lists it: `%`, `MiB`, `W`,
/// `°C`, `MHz`, `KiB/s`, `rpm`, ... `Some("")` for a count or a plain
/// number (load averages, processes); None for a name it does not know.
/// GPU series are known by the names of the GPU vendors' prefixes
/// (`gN.*`, `aN.*`, `iN.*`, `m0.*`, `v0.*`).
pub fn unit(name: &str) -> Option<&'static str> {
    let fixed = match name {
        "cpu" | "cpu.usr" | "cpu.sys" | "cpu.iow" | "cpu.nice" | "cpu.e" | "cpu.p" | "cpu.s" | "cpu.max" | "cpu.irq" | "cpu.steal" | "batt" | "arc.hit"
        | "mem.press.pct" | "ane.u" | "media.enc" | "media.dec" | "wifi.cca" => Some("%"),
        "cpu.nbusy" | "load1" | "load5" | "load15" | "procs.run" | "procs.blk" | "procs.threads" | "mem.press" | "thermal" | "procs" | "ac" | "pi.uv"
        | "tcp.estab" => Some(""),
        "cpu.mhz" | "cpu.e.mhz" | "cpu.p.mhz" | "cpu.s.mhz" => Some("MHz"),
        "mem.bw" => Some("GB/s"),
        "forks" | "mem.dcmp" | "ctxt" | "intr" | "tcp.retrans" | "tcp.active" | "tcp.passive" => Some("/s"),
        "swap.in" | "swap.out" | "majflt" => Some("pages/s"),
        "batt.min" => Some("min"),
        "batt.w" => Some("W"),
        "wifi.rssi" | "wifi.noise" => Some("dBm"),
        "wifi.rate" => Some("Mb/s"),
        _ => None,
    };
    if fixed.is_some() {
        return fixed;
    }
    let (head, rest) = name.split_once('.')?;
    if rest.is_empty() {
        return None;
    }
    let last = name.rsplit('.').next().unwrap_or("");
    Some(match head {
        "mem" | "swap" | "zram" | "arc" => "MiB",
        "psi" => "%",
        "stall" => "ms/s",
        "c" if is_ascii_digits(rest) => "%",
        "p" => "W",
        "t" => "°C",
        "fan" if is_ascii_digits(rest) => "rpm",
        "d" => match last {
            "u" | "wear" | "spare" => "%",
            "rio" | "wio" => "/s",
            "await" => "ms",
            "health" | "err" => "",
            _ => "KiB/s",
        },
        "zfs" | "md" => "",
        "n" => match last {
            "rxtot" | "txtot" => "MiB",
            "rxpk" | "txpk" | "rxerr" | "txerr" | "rxdrop" | "txdrop" => "/s",
            _ => "KiB/s",
        },
        "fs" => match last {
            "iused" | "itotal" => "",
            _ => "MiB",
        },
        // custom metrics: whatever their file holds
        "x" => "",
        "cg" => match last {
            "cpu" => "%",
            "mem" => "MiB",
            "r" | "w" => "KiB/s",
            _ => return None,
        },
        "npu" => match rest {
            "u" => "%",
            "mem" | "memt" => "MiB",
            "pw" => "W",
            "t" => "°C",
            "clk" => "MHz",
            _ => return None,
        },
        _ if is_gpu_prefix(head) => match rest {
            "u" | "mu" | "enc" | "dec" | "fan" => "%",
            "mem" | "memt" | "vram" | "vramt" | "gtt" | "gttt" => "MiB",
            "pw" | "pl" => "W",
            "t" => "°C",
            "sm" | "mclk" | "clk" => "MHz",
            "thr" | "ps" => "",
            _ => return None,
        },
        _ => return None,
    })
}

/// `gN`, `aN`, `iN`, `m0`, `v0`, `qN`: a GPU's series prefix.
fn is_gpu_prefix(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2 && matches!(b[0], b'g' | b'a' | b'i' | b'm' | b'v' | b'q') && b[1..].iter().all(u8::is_ascii_digit)
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_all_protocol_series() {
        for (n, u) in [
            ("x.room.temp", ""),
            // CPU
            (CPU, "%"),
            (CPU_USR, "%"),
            (CPU_SYS, "%"),
            (CPU_IOW, "%"),
            (CPU_NICE, "%"),
            (CPU_E, "%"),
            (CPU_P, "%"),
            (CPU_S, "%"),
            (CPU_MAX, "%"),
            (CPU_NBUSY, ""),
            ("cpu.irq", "%"),
            ("cpu.steal", "%"),
            ("ctxt", "/s"),
            ("intr", "/s"),
            ("tcp.estab", ""),
            ("tcp.retrans", "/s"),
            ("d.sda.rio", "/s"),
            ("d.sda.await", "ms"),
            ("d.nvme0.health", ""),
            ("d.nvme0.wear", "%"),
            ("d.nvme0.spare", "%"),
            ("d.nvme0.err", ""),
            ("zfs.nas.state", ""),
            ("md.md0.state", ""),
            ("md.md0.degraded", ""),
            ("cg.postgres.cpu", "%"),
            ("cg.postgres.mem", "MiB"),
            ("cg.postgres.r", "KiB/s"),
            ("cg.postgres.w", "KiB/s"),
            ("n.eth0.20.rxerr", "/s"),
            ("fs.root.iused", ""),
            ("mem.huge", "MiB"),
            (CPU_MHZ, "MHz"),
            (CPU_E_MHZ, "MHz"),
            (CPU_P_MHZ, "MHz"),
            (CPU_S_MHZ, "MHz"),
            (ANE_U, "%"),
            (MEDIA_ENC, "%"),
            (MEDIA_DEC, "%"),
            (MEM_BW, "GB/s"),
            (LOAD1, ""),
            (LOAD5, ""),
            (LOAD15, ""),
            ("c.0", "%"),
            ("c.12", "%"),
            // Processes & Pressure
            (PROCS, ""),
            ("procs.run", ""),
            ("procs.blk", ""),
            ("procs.threads", ""),
            ("forks", "/s"),
            ("psi.cpu", "%"),
            ("psi.mem", "%"),
            ("psi.io", "%"),
            ("psi.cpu.f", "%"),
            ("psi.mem.f", "%"),
            ("psi.io.f", "%"),
            ("stall.cpu", "ms/s"),
            ("stall.mem", "ms/s"),
            ("stall.io", "ms/s"),
            ("stall.cpu.f", "ms/s"),
            ("stall.mem.f", "ms/s"),
            ("stall.io.f", "ms/s"),
            // Memory, Swap, Zram, ARC
            (MEM_TOTAL, "MiB"),
            (MEM_AVAIL, "MiB"),
            (MEM_USED, "MiB"),
            (MEM_CACHE, "MiB"),
            ("mem.app", "MiB"),
            ("mem.wired", "MiB"),
            ("mem.free", "MiB"),
            ("mem.comp", "MiB"),
            ("mem.comp.orig", "MiB"),
            ("mem.press", ""),
            ("mem.press.pct", "%"),
            ("mem.dcmp", "/s"),
            (SWAP_TOTAL, "MiB"),
            (SWAP_USED, "MiB"),
            ("swap.in", "pages/s"),
            ("swap.out", "pages/s"),
            ("majflt", "pages/s"),
            ("zram.orig", "MiB"),
            ("zram.mem", "MiB"),
            ("arc.size", "MiB"),
            ("arc.hit", "%"),
            // Filesystems, Disks, Network, Wi-Fi
            ("fs.root.size", "MiB"),
            ("fs.root.avail", "MiB"),
            ("fs.root.used", "MiB"),
            ("d.sda.r", "KiB/s"),
            ("d.sda.w", "KiB/s"),
            ("d.nvme0n1.u", "%"),
            ("n.eth0.rx", "KiB/s"),
            ("n.eth0.tx", "KiB/s"),
            ("n.eth0.rxtot", "MiB"),
            ("n.eth0.txtot", "MiB"),
            ("wifi.rssi", "dBm"),
            ("wifi.noise", "dBm"),
            ("wifi.rate", "Mb/s"),
            ("wifi.cca", "%"),
            // Temperatures & Fans
            (T_CPU, "°C"),
            (T_CPU_E, "°C"),
            (T_CPU_P, "°C"),
            (T_CPU_S, "°C"),
            ("t.nvme0", "°C"),
            ("t.sda", "°C"),
            ("t.ssd", "°C"),
            ("t.batt", "°C"),
            ("t.board", "°C"),
            ("t.c.0", "°C"),
            ("thermal", ""),
            ("fan.0", "rpm"),
            ("fan.15", "rpm"),
            // GPUs: NVIDIA/generic (gN), AMD (aN), Intel (iN), Apple (m0), V3D (v0)
            ("g0.u", "%"),
            ("g0.mu", "%"),
            ("g1.mem", "MiB"),
            ("g1.memt", "MiB"),
            ("g0.pw", "W"),
            ("g0.pl", "W"),
            ("g0.t", "°C"),
            ("g0.sm", "MHz"),
            ("g0.mclk", "MHz"),
            ("g0.thr", ""),
            ("g0.fan", "%"),
            ("g0.ps", ""),
            ("g0.enc", "%"),
            ("g0.dec", "%"),
            ("a0.u", "%"),
            ("a0.vram", "MiB"),
            ("a0.vramt", "MiB"),
            ("a0.gtt", "MiB"),
            ("a0.gttt", "MiB"),
            ("a0.pw", "W"),
            ("a0.t", "°C"),
            ("i0.u", "%"),
            ("i0.sm", "MHz"),
            ("i0.mem", "MiB"),
            ("i0.memt", "MiB"),
            ("i0.pw", "W"),
            ("i0.pl", "W"),
            ("i0.t", "°C"),
            ("m0.u", "%"),
            ("m0.mem", "MiB"),
            ("m0.memt", "MiB"),
            ("m0.t", "°C"),
            ("m0.clk", "MHz"),
            ("v0.u", "%"),
            ("q0.u", "%"),
            ("q0.mem", "MiB"),
            ("q0.memt", "MiB"),
            ("q0.sm", "MHz"),
            ("q0.t", "°C"),
            // NPU
            (NPU_U, "%"),
            (NPU_MEM, "MiB"),
            (NPU_MEMT, "MiB"),
            (T_NPU, "°C"),
            (P_NPU, "W"),
            // Power & Battery
            (P_SYS, "W"),
            (P_PSYS, "W"),
            (P_PKG, "W"),
            (P_CORE, "W"),
            (P_APU, "W"),
            ("p.apu.cpu", "W"),
            ("p.apu.soc", "W"),
            ("p.apu.gfx", "W"),
            (P_MODULE, "W"),
            ("p.module.gpu_soc", "W"),
            ("p.module.cpu_cv", "W"),
            ("p.module.5v", "W"),
            (P_CPU, "W"),
            (P_GPU, "W"),
            (P_ANE, "W"),
            (P_NPU, "W"),
            (P_DRAM, "W"),
            (P_DISPLAY, "W"),
            (P_IN, "W"),
            ("pi.uv", ""),
            (BATT, "%"),
            (AC, ""),
            ("batt.min", "min"),
            (BATT_W, "W"),
        ] {
            assert_eq!(unit(n), Some(u), "{n}");
        }
        for unknown in ["", "whatever", "p.", "g0.", "g0.nope", "i0.nope", "c.foo", "fan.foo", "t."] {
            assert_eq!(unit(unknown), None, "{unknown}");
        }
        assert_eq!(core(3), "c.3");
        assert_eq!(fs_used("tank"), "fs.tank.used");
        assert_eq!(fs_size("tank"), "fs.tank.size");
        assert_eq!(fs_avail("tank"), "fs.tank.avail");
        assert_eq!(disk_read("sda"), "d.sda.r");
        assert_eq!(disk_write("sda"), "d.sda.w");
        assert_eq!(disk_util("sda"), "d.sda.u");
        assert_eq!(net_rx("eth0"), "n.eth0.rx");
        assert_eq!(net_tx("eth0"), "n.eth0.tx");
        assert_eq!(fan(2), "fan.2");
    }

    #[test]
    fn power_roles_and_predicates() {
        let cases = [
            (P_SYS, PowerRole::System, true, false),
            (P_PSYS, PowerRole::System, true, false),
            (P_MODULE, PowerRole::System, true, false),
            (P_IN, PowerRole::Adapter, false, false),
            (BATT_W, PowerRole::Battery, false, false),
            (P_PKG, PowerRole::CpuPackage, false, true),
            (P_APU, PowerRole::CpuPackage, false, true),
            (P_CORE, PowerRole::CpuSubrail, false, true),
            (P_CPU, PowerRole::CpuSubrail, false, true),
            ("p.apu.cpu", PowerRole::CpuSubrail, false, true),
            (P_GPU, PowerRole::Gpu, false, true),
            ("p.apu.gfx", PowerRole::Gpu, false, true),
            ("g0.pw", PowerRole::Gpu, false, true),
            ("g12.pw", PowerRole::Gpu, false, true),
            ("a0.pw", PowerRole::Gpu, false, true),
            ("i0.pw", PowerRole::Gpu, false, true),
            ("i1.pw", PowerRole::Gpu, false, true),
            ("m0.pw", PowerRole::Gpu, false, true),
            (P_ANE, PowerRole::Accelerator, false, true),
            (P_NPU, PowerRole::Accelerator, false, true),
            (P_DRAM, PowerRole::Memory, false, true),
            (P_DISPLAY, PowerRole::Display, false, true),
            ("p.apu.soc", PowerRole::Other, false, true),
            ("p.module.gpu_soc", PowerRole::Other, false, true),
            ("p.module.cpu_cv", PowerRole::Other, false, true),
            ("p.module.5v", PowerRole::Other, false, true),
            ("p.future_rail", PowerRole::Other, false, true),
        ];
        for (name, role, whole, subrail) in cases {
            assert_eq!(power_role(name), Some(role), "{name}");
            assert!(is_power(name), "{name}");
            assert_eq!(is_whole_system_power(name), whole, "{name}");
            assert_eq!(role.is_whole_system(), whole, "{name}");
            assert_eq!(role.is_subrail(), subrail, "{name}");
            assert_eq!(unit(name), Some("W"), "{name} should have unit W");
        }

        for non_power in [
            "", "p", "p.", "pi.uv", AC, BATT, "batt.min", "g0.pl", "i0.pl", "g0.u", "a0.t", "i0.sm", "m0.clk", "g0foo.pw", "x0.pw", CPU, MEM_USED, T_CPU, PROCS,
        ] {
            assert_eq!(power_role(non_power), None, "{non_power}");
            assert!(!is_power(non_power), "{non_power}");
            assert!(!is_whole_system_power(non_power), "{non_power}");
        }
    }

    #[test]
    fn groups_all_protocol_series() {
        let cases = [
            // Cpu
            (CPU, SeriesGroup::Cpu),
            (CPU_USR, SeriesGroup::Cpu),
            (CPU_SYS, SeriesGroup::Cpu),
            (CPU_IOW, SeriesGroup::Cpu),
            (CPU_NICE, SeriesGroup::Cpu),
            (CPU_E, SeriesGroup::Cpu),
            (CPU_P, SeriesGroup::Cpu),
            (CPU_S, SeriesGroup::Cpu),
            (CPU_MAX, SeriesGroup::Cpu),
            (CPU_NBUSY, SeriesGroup::Cpu),
            (CPU_MHZ, SeriesGroup::Cpu),
            (CPU_E_MHZ, SeriesGroup::Cpu),
            (CPU_P_MHZ, SeriesGroup::Cpu),
            (CPU_S_MHZ, SeriesGroup::Cpu),
            (LOAD1, SeriesGroup::Cpu),
            (LOAD5, SeriesGroup::Cpu),
            (LOAD15, SeriesGroup::Cpu),
            ("c.0", SeriesGroup::Cpu),
            ("c.63", SeriesGroup::Cpu),
            // Memory
            (MEM_TOTAL, SeriesGroup::Memory),
            (MEM_AVAIL, SeriesGroup::Memory),
            (MEM_USED, SeriesGroup::Memory),
            (MEM_CACHE, SeriesGroup::Memory),
            ("mem.app", SeriesGroup::Memory),
            ("mem.wired", SeriesGroup::Memory),
            ("mem.free", SeriesGroup::Memory),
            ("mem.comp", SeriesGroup::Memory),
            ("mem.comp.orig", SeriesGroup::Memory),
            ("mem.press", SeriesGroup::Memory),
            ("mem.press.pct", SeriesGroup::Memory),
            ("mem.dcmp", SeriesGroup::Memory),
            (MEM_BW, SeriesGroup::Memory),
            ("zram.orig", SeriesGroup::Memory),
            ("zram.mem", SeriesGroup::Memory),
            ("arc.size", SeriesGroup::Memory),
            ("arc.hit", SeriesGroup::Memory),
            // Swap
            (SWAP_TOTAL, SeriesGroup::Swap),
            (SWAP_USED, SeriesGroup::Swap),
            ("swap.in", SeriesGroup::Swap),
            ("swap.out", SeriesGroup::Swap),
            ("majflt", SeriesGroup::Swap),
            // Disk
            ("d.sda.r", SeriesGroup::Disk),
            ("d.sda.w", SeriesGroup::Disk),
            ("d.nvme0n1.u", SeriesGroup::Disk),
            // Filesystem
            ("fs.root.size", SeriesGroup::Filesystem),
            ("fs.root.avail", SeriesGroup::Filesystem),
            ("fs.root.used", SeriesGroup::Filesystem),
            // Network
            ("n.eth0.rx", SeriesGroup::Network),
            ("n.eth0.tx", SeriesGroup::Network),
            ("n.eth0.rxtot", SeriesGroup::Network),
            ("n.eth0.txtot", SeriesGroup::Network),
            // Wifi
            ("wifi.rssi", SeriesGroup::Wifi),
            ("wifi.noise", SeriesGroup::Wifi),
            ("wifi.rate", SeriesGroup::Wifi),
            ("wifi.cca", SeriesGroup::Wifi),
            // Gpu
            ("g0.u", SeriesGroup::Gpu),
            ("g0.pw", SeriesGroup::Gpu),
            ("g0.pl", SeriesGroup::Gpu),
            ("g0.t", SeriesGroup::Gpu),
            ("a0.u", SeriesGroup::Gpu),
            ("a0.vram", SeriesGroup::Gpu),
            ("a0.pw", SeriesGroup::Gpu),
            ("i0.u", SeriesGroup::Gpu),
            ("i0.sm", SeriesGroup::Gpu),
            ("i0.mem", SeriesGroup::Gpu),
            ("i0.pw", SeriesGroup::Gpu),
            ("i0.pl", SeriesGroup::Gpu),
            ("i0.t", SeriesGroup::Gpu),
            ("m0.u", SeriesGroup::Gpu),
            ("m0.mem", SeriesGroup::Gpu),
            ("m0.t", SeriesGroup::Gpu),
            ("m0.clk", SeriesGroup::Gpu),
            (ANE_U, SeriesGroup::Gpu),
            (MEDIA_ENC, SeriesGroup::Gpu),
            (MEDIA_DEC, SeriesGroup::Gpu),
            ("v0.u", SeriesGroup::Gpu),
            ("q0.u", SeriesGroup::Gpu),
            ("q0.mem", SeriesGroup::Gpu),
            ("q0.memt", SeriesGroup::Gpu),
            ("q0.sm", SeriesGroup::Gpu),
            ("q0.t", SeriesGroup::Gpu),
            // Accelerator / NPU
            (NPU_U, SeriesGroup::Accelerator),
            (NPU_MEM, SeriesGroup::Accelerator),
            (NPU_MEMT, SeriesGroup::Accelerator),
            // Power
            (P_SYS, SeriesGroup::Power),
            (P_PSYS, SeriesGroup::Power),
            (P_PKG, SeriesGroup::Power),
            (P_CORE, SeriesGroup::Power),
            (P_APU, SeriesGroup::Power),
            ("p.apu.cpu", SeriesGroup::Power),
            ("p.apu.soc", SeriesGroup::Power),
            ("p.apu.gfx", SeriesGroup::Power),
            (P_MODULE, SeriesGroup::Power),
            ("p.module.gpu_soc", SeriesGroup::Power),
            ("p.module.cpu_cv", SeriesGroup::Power),
            ("p.module.5v", SeriesGroup::Power),
            (P_CPU, SeriesGroup::Power),
            (P_GPU, SeriesGroup::Power),
            (P_ANE, SeriesGroup::Power),
            (P_NPU, SeriesGroup::Power),
            (P_DRAM, SeriesGroup::Power),
            (P_DISPLAY, SeriesGroup::Power),
            (P_IN, SeriesGroup::Power),
            ("pi.uv", SeriesGroup::Power),
            // Temperature
            (T_CPU, SeriesGroup::Temperature),
            (T_CPU_E, SeriesGroup::Temperature),
            (T_CPU_P, SeriesGroup::Temperature),
            (T_CPU_S, SeriesGroup::Temperature),
            ("t.nvme0", SeriesGroup::Temperature),
            ("t.ssd", SeriesGroup::Temperature),
            ("t.batt", SeriesGroup::Temperature),
            ("t.board", SeriesGroup::Temperature),
            ("t.c.0", SeriesGroup::Temperature),
            ("thermal", SeriesGroup::Temperature),
            // Fan
            ("fan.0", SeriesGroup::Fan),
            ("fan.15", SeriesGroup::Fan),
            // Battery
            (BATT, SeriesGroup::Battery),
            (BATT_W, SeriesGroup::Battery),
            ("batt.min", SeriesGroup::Battery),
            (AC, SeriesGroup::Battery),
            // Pressure
            ("psi.cpu", SeriesGroup::Pressure),
            ("psi.mem.f", SeriesGroup::Pressure),
            ("psi.io", SeriesGroup::Pressure),
            ("stall.cpu", SeriesGroup::Pressure),
            ("stall.io.f", SeriesGroup::Pressure),
            // Process
            (PROCS, SeriesGroup::Process),
            ("procs.run", SeriesGroup::Process),
            ("procs.blk", SeriesGroup::Process),
            ("procs.threads", SeriesGroup::Process),
            ("forks", SeriesGroup::Process),
            // CPU counters and TCP series
            ("ctxt", SeriesGroup::Cpu),
            ("intr", SeriesGroup::Cpu),
            ("tcp.estab", SeriesGroup::Network),
            ("tcp.retrans", SeriesGroup::Network),
            ("tcp.active", SeriesGroup::Network),
            ("tcp.passive", SeriesGroup::Network),
            // Other / malformed
            ("", SeriesGroup::Other),
            ("whatever", SeriesGroup::Other),
            ("p.", SeriesGroup::Other),
            ("g0.", SeriesGroup::Other),
            ("c.foo", SeriesGroup::Other),
            ("fan.foo", SeriesGroup::Other),
            ("x0.u", SeriesGroup::Other),
        ];
        for (name, expected) in cases {
            assert_eq!(group(name), expected, "{name}");
        }
    }
}

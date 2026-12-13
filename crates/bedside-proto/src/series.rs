//! Series names (docs/PROTOCOL.md, "Series"), so a client need not spell
//! them: constants for the fixed ones, functions for those named after a
//! filesystem, disk, interface, core or GPU, and [`unit()`] for the unit of
//! any of them.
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
//! use bedside_proto::series;
//!
//! assert_eq!(series::CPU, "cpu");
//! assert_eq!(series::fs_avail("root"), "fs.root.avail");
//! assert_eq!(series::unit(series::MEM_USED), Some("MiB"));
//! assert_eq!(series::unit("g0.pw"), Some("W"));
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
/// Apple efficiency cluster busy: % (scale 1)
pub const CPU_E: &str = "cpu.e";
/// Apple performance cluster busy: % (scale 1)
pub const CPU_P: &str = "cpu.p";
/// the busiest logical CPU: % (scale 10)
pub const CPU_MAX: &str = "cpu.max";
/// logical CPUs at or above 80 % busy (scale 1)
pub const CPU_NBUSY: &str = "cpu.nbusy";
/// mean CPU frequency: MHz (scale 1)
pub const CPU_MHZ: &str = "cpu.mhz";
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

/// smart-plug power: W (scale 10)
pub const P_WALL: &str = "p.wall";
/// whole-Mac power from the battery controller: W (scale 10)
pub const P_SYS: &str = "p.sys";
/// RAPL CPU package power: W (scale 10)
pub const P_PKG: &str = "p.pkg";
/// RAPL CPU cores power: W (scale 10)
pub const P_CORE: &str = "p.core";
/// AMD APU power: W (scale 10)
pub const P_APU: &str = "p.apu";
/// Jetson AGX Orin module input power: W (scale 10)
pub const P_MODULE: &str = "p.module";
/// Apple CPU power: W (scale 10)
pub const P_CPU: &str = "p.cpu";
/// Apple GPU power: W (scale 10)
pub const P_GPU: &str = "p.gpu";
/// Apple Neural Engine power: W (scale 10)
pub const P_ANE: &str = "p.ane";
/// RAPL or Apple DRAM power: W (scale 10)
pub const P_DRAM: &str = "p.dram";
/// Mac laptops: power from the adapter: W (scale 10)
pub const P_IN: &str = "p.in";

/// battery charge: % (scale 1)
pub const BATT: &str = "batt";
/// battery power, + charging, − discharging: W (scale 10)
pub const BATT_W: &str = "batt.w";
/// 1 on external power (scale 1)
pub const AC: &str = "ac";
/// CPU temperature: °C (scale 1)
pub const T_CPU: &str = "t.cpu";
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

/// The unit of a series, as docs/PROTOCOL.md lists it: `%`, `MiB`, `W`,
/// `°C`, `MHz`, `KiB/s`, `rpm`, ... `Some("")` for a count or a plain
/// number (load averages, processes); None for a name it does not know.
/// GPU series are known by the names of the GPU vendors' prefixes
/// (`gN.*`, `aN.*`, `m0.*`, `v0.*`).
pub fn unit(name: &str) -> Option<&'static str> {
    let fixed = match name {
        "cpu" | "cpu.usr" | "cpu.sys" | "cpu.iow" | "cpu.nice" | "cpu.e" | "cpu.p" | "cpu.max" | "batt" | "arc.hit" | "mem.press.pct" => Some("%"),
        "cpu.nbusy" | "load1" | "load5" | "load15" | "procs.run" | "procs.blk" | "mem.press" | "thermal" | "procs" | "ac" | "pi.uv" | "ses" => Some(""),
        "cpu.mhz" => Some("MHz"),
        "forks" | "mem.dcmp" => Some("/s"),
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
    let last = name.rsplit('.').next().unwrap_or("");
    Some(match head {
        "mem" | "swap" | "zram" | "arc" => "MiB",
        "psi" => "%",
        "stall" => "ms/s",
        "c" => "%",
        "p" => "W",
        "t" => "°C",
        "fan" => "rpm",
        "lim" => "%",
        "ses" | "ag" => "",
        "d" => match last {
            "u" => "%",
            _ => "KiB/s",
        },
        "n" => match last {
            "rxtot" | "txtot" => "MiB",
            _ => "KiB/s",
        },
        "fs" => "MiB",
        "tok" => match last {
            "cost" => "USD/h",
            _ => "tokens/min",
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

/// `gN`, `aN`, `m0`, `v0`: a GPU's series prefix.
fn is_gpu_prefix(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2 && matches!(b[0], b'g' | b'a' | b'm' | b'v') && b[1..].iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units() {
        for (n, u) in [
            (CPU, "%"),
            (LOAD1, ""),
            (MEM_USED, "MiB"),
            (SWAP_TOTAL, "MiB"),
            (P_WALL, "W"),
            (BATT_W, "W"),
            (T_CPU, "°C"),
            ("c.12", "%"),
            ("d.sda.r", "KiB/s"),
            ("d.nvme0n1.u", "%"),
            ("n.eth0.rxtot", "MiB"),
            ("n.eth0.tx", "KiB/s"),
            ("fs.root.avail", "MiB"),
            ("g1.mem", "MiB"),
            ("a0.vramt", "MiB"),
            ("m0.u", "%"),
            ("m0.clk", "MHz"),
            ("t.c.0", "°C"),
            ("v0.u", "%"),
            ("g0.sm", "MHz"),
            ("tok.claude.cost", "USD/h"),
            ("tok.in", "tokens/min"),
            ("psi.io.f", "%"),
            ("fan.0", "rpm"),
            (PROCS, ""),
        ] {
            assert_eq!(unit(n), Some(u), "{n}");
        }
        assert_eq!(unit("whatever"), None);
        assert_eq!(unit("g0.nope"), None);
        assert_eq!(fs_used("tank"), "fs.tank.used");
        assert_eq!(core(3), "c.3");
    }
}

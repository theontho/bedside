//! The info a daemon answers `i` with (`I`): `key=value` lines describing
//! the host and what the daemon serves (docs/PROTOCOL.md, "Info keys").
//! Unknown keys must be ignored, so a newer daemon's info reads fine.
//!
//! ```
//! use bedside_proto::info::Info;
//!
//! let info = Info::parse(b"host=nas\nproto=3\ninterval=1\nprocs=cpu,mem\nsensors=1\n");
//! assert_eq!(info.get("host"), Some("nas"));
//! assert_eq!(info.proto(), Some(3));
//! assert!(info.serves_procs() && info.serves_sensors() && !info.serves_agents());
//! ```
//!
//! Typed accessors read the host's description: [`Info::cores`],
//! [`Info::boot`], [`Info::os`], [`Info::gpus`], [`Info::filesystems`],
//! [`Info::home_filesystem`], [`Info::interval_duration`].
//!
//! ```
//! use bedside_proto::info::{GpuVendor, Info, Os};
//!
//! let info = Info::parse(b"os=linux\ncores=16\nboot=1800000000\ngpu.g0=RTX 3090\nfs.root=/\nfs.home=/home\nhome_fs=home\n");
//! assert_eq!(info.os(), Some(Os::Linux));
//! assert_eq!(info.cores().map(|c| c.logical), Some(16));
//! let gpu = &info.gpus()[0];
//! assert_eq!((gpu.vendor, gpu.name.as_str(), gpu.usage.as_deref()), (GpuVendor::Nvidia, "RTX 3090", Some("g0.u")));
//! assert_eq!(info.home_filesystem().map(|f| f.mount), Some("/home".to_string()));
//! ```
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A parsed info answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pairs: Vec<(String, String)>,
}

impl Info {
    /// Parse an `I` payload. Lines without `=` are skipped; a `\r` before
    /// the newline is dropped; bytes that are not UTF-8 are replaced.
    pub fn parse(payload: &[u8]) -> Info {
        let text = String::from_utf8_lossy(payload);
        let pairs = text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Info { pairs }
    }

    /// The value of `key`, if the daemon sent it.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The value of `key` as a finite number.
    pub fn num(&self, key: &str) -> Option<f64> {
        self.get(key)?.trim().parse().ok().filter(|v: &f64| v.is_finite())
    }

    /// Every `(key, value)` pair, in the order sent.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.pairs.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The host's name (`host`).
    pub fn host(&self) -> Option<&str> {
        self.get("host")
    }

    /// The protocol version the daemon speaks (`proto`).
    pub fn proto(&self) -> Option<u32> {
        self.get("proto")?.trim().parse().ok()
    }

    /// Raw sampling interval in seconds (`interval`).
    pub fn interval(&self) -> Option<f64> {
        self.num("interval")
    }

    /// The daemon answers `p` (top processes); the sort keys it supports
    /// are in `procs`.
    pub fn serves_procs(&self) -> bool {
        self.get("procs").is_some_and(|v| !v.is_empty())
    }

    /// The daemon answers `n` (sensors).
    pub fn serves_sensors(&self) -> bool {
        self.get("sensors") == Some("1")
    }

    /// The daemon answers `g` (coding agents).
    pub fn serves_agents(&self) -> bool {
        self.get("agents").is_some()
    }

    /// The daemon evaluates alert rules and answers `w` (`alerts=1`; see
    /// [`crate::alerts`]).
    pub fn serves_alerts(&self) -> bool {
        self.get("alerts") == Some("1")
    }

    /// The daemon answers `t` (listening sockets, [`crate::listening`];
    /// `listening=1`). An older daemon answers it `E` "UnknownRequest".
    pub fn serves_listening(&self) -> bool {
        self.get("listening") == Some("1")
    }

    /// The daemon tracks agent-coord jobs (`jobs=1`).
    pub fn tracks_jobs(&self) -> bool {
        self.get("jobs") == Some("1")
    }

    /// The daemon understands [`crate::JOBS_GROUPS`] (`job_groups=1`).
    pub fn job_groups(&self) -> bool {
        self.get("job_groups") == Some("1")
    }

    /// The raw sampling interval (`interval`) as a [`Duration`]: how often
    /// a live sample comes. None when absent, not a number, or not above
    /// zero.
    pub fn interval_duration(&self) -> Option<Duration> {
        self.interval().filter(|&s| s > 0.0).and_then(|s| Duration::try_from_secs_f64(s).ok())
    }

    /// The host's operating system (`os`).
    pub fn os(&self) -> Option<Os> {
        Some(match self.get("os")? {
            "linux" => Os::Linux,
            "macos" => Os::MacOs,
            "windows" => Os::Windows,
            _ => Os::Other,
        })
    }

    /// The host's CPUs: `cores` logical CPUs, of which `cores.e` are
    /// efficiency cores (Apple Silicon).
    pub fn cores(&self) -> Option<Cores> {
        let logical = self.get("cores")?.trim().parse().ok()?;
        let efficiency = self.get("cores.e").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        Some(Cores { logical, efficiency })
    }

    /// The CPU model (`cpu`).
    pub fn cpu_model(&self) -> Option<&str> {
        self.get("cpu")
    }

    /// When the host booted (`boot`, Unix seconds).
    pub fn boot(&self) -> Option<SystemTime> {
        let t: i64 = self.get("boot")?.trim().parse().ok()?;
        UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(t).ok()?))
    }

    /// The host's GPUs, in the order the daemon lists them (`gpu.<p>`),
    /// each with its vendor and the names of its series. A daemon that
    /// sends `gpu_series.<p>` names them; for an older one they are
    /// derived from the prefix (`gN` NVIDIA, `aN` AMD, `m0` Apple, `v0`
    /// Broadcom V3D), as bedside names them.
    pub fn gpus(&self) -> Vec<Gpu> {
        self.iter()
            .filter_map(|(k, name)| {
                let prefix = k.strip_prefix("gpu.")?;
                // a key of another kind under gpu. (none today)
                if prefix.is_empty() || prefix.contains('.') {
                    return None;
                }
                Some(match self.get(&format!("gpu_series.{prefix}")) {
                    Some(desc) => Gpu::described(prefix, name, desc),
                    None => Gpu::by_prefix(prefix, name),
                })
            })
            .collect()
    }

    /// The filesystems the daemon measures (`fs.<label>` and
    /// `fs.<label>.dev`), in the order sent. Their series are
    /// [`Filesystem::used`], [`Filesystem::size`] and [`Filesystem::avail`].
    pub fn filesystems(&self) -> Vec<Filesystem> {
        self.iter()
            .filter_map(|(k, mount)| {
                let label = k.strip_prefix("fs.")?;
                if label.is_empty() || label.contains('.') {
                    return None;
                }
                let devices =
                    self.get(&format!("fs.{label}.dev")).map(|d| d.split(',').filter(|d| !d.is_empty()).map(str::to_string).collect()).unwrap_or_default();
                Some(Filesystem { label: label.to_string(), mount: mount.to_string(), devices })
            })
            .collect()
    }

    /// The label of the filesystem that holds the daemon user's home
    /// directory (`home_fs`; daemons after 0.3.0).
    pub fn home_fs(&self) -> Option<&str> {
        self.get("home_fs").filter(|v| !v.is_empty())
    }

    /// The filesystem that holds the daemon user's home directory
    /// ([`Info::home_fs`]), from [`Info::filesystems`].
    pub fn home_filesystem(&self) -> Option<Filesystem> {
        let label = self.home_fs()?;
        self.filesystems().into_iter().find(|f| f.label == label)
    }
}

/// A host's operating system ([`Info::os`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Os {
    /// `linux`
    Linux,
    /// `macos`
    MacOs,
    /// `windows`
    Windows,
    /// another value (`Info::get("os")` has it)
    Other,
}

/// A host's CPUs ([`Info::cores`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct Cores {
    /// logical CPUs (`cores`)
    pub logical: u32,
    /// efficiency cores (`cores.e`, Apple Silicon; 0 elsewhere): logical
    /// CPUs `c.0 .. c.(efficiency-1)`
    pub efficiency: u32,
}

impl Cores {
    /// Performance cores (or all logical CPUs where there is no split).
    pub fn performance(&self) -> u32 {
        self.logical.saturating_sub(self.efficiency)
    }
}

/// Who made a GPU ([`Gpu::vendor`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum GpuVendor {
    /// NVIDIA (`gN`, read through NVML)
    Nvidia,
    /// AMD (`aN`)
    Amd,
    /// Apple Silicon (`m0`)
    Apple,
    /// Broadcom V3D, Raspberry Pi (`v0`)
    Broadcom,
    /// another
    Other,
}

impl GpuVendor {
    /// The name in `gpu_series` (`nvidia`, `amd`, `apple`, `broadcom`).
    pub fn name(&self) -> &'static str {
        match self {
            GpuVendor::Nvidia => "nvidia",
            GpuVendor::Amd => "amd",
            GpuVendor::Apple => "apple",
            GpuVendor::Broadcom => "broadcom",
            GpuVendor::Other => "other",
        }
    }

    fn from_name(s: &str) -> GpuVendor {
        match s {
            "nvidia" => GpuVendor::Nvidia,
            "amd" => GpuVendor::Amd,
            "apple" => GpuVendor::Apple,
            "broadcom" => GpuVendor::Broadcom,
            _ => GpuVendor::Other,
        }
    }
}

/// One GPU of a host ([`Info::gpus`]) and the names of its series, the
/// same fields for every vendor. A name is None where bedside has no such
/// series for that GPU; a series that is named may still be missing from a
/// sample (not measured on this host).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Gpu {
    /// the series prefix (`g0`, `a1`, `m0`, `v0`): `gpu.<prefix>` in the info
    pub prefix: String,
    /// the model, as the daemon names it
    pub name: String,
    /// who made it
    pub vendor: GpuVendor,
    /// busy, %
    pub usage: Option<String>,
    /// memory used, MiB
    pub mem_used: Option<String>,
    /// memory installed (or reserved for it), MiB
    pub mem_total: Option<String>,
    /// power, W
    pub power: Option<String>,
    /// temperature, °C
    pub temp: Option<String>,
}

impl Gpu {
    /// From `gpu_series.<p>`: vendor, usage, memory used, memory total,
    /// power, temperature; comma-separated, empty where none; later fields
    /// are ignored.
    fn described(prefix: &str, name: &str, desc: &str) -> Gpu {
        let mut f = desc.split(',').map(str::trim);
        let vendor = GpuVendor::from_name(f.next().unwrap_or(""));
        let mut next = || f.next().filter(|s| !s.is_empty()).map(str::to_string);
        Gpu { prefix: prefix.into(), name: name.into(), vendor, usage: next(), mem_used: next(), mem_total: next(), power: next(), temp: next() }
    }

    /// The names bedside gives a GPU's series, by its prefix's letter.
    fn by_prefix(prefix: &str, name: &str) -> Gpu {
        let n = |s: &str| Some(format!("{prefix}.{s}"));
        let (vendor, usage, mem_used, mem_total, power, temp) = match prefix.as_bytes().first() {
            Some(b'g') => (GpuVendor::Nvidia, n("u"), n("mem"), n("memt"), n("pw"), n("t")),
            // an APU's graphics power is p.apu.gfx (named "Radeon (integrated)")
            Some(b'a') => {
                let pw = if name.contains("integrated") { Some("p.apu.gfx".to_string()) } else { n("pw") };
                (GpuVendor::Amd, n("u"), n("vram"), n("vramt"), pw, n("t"))
            }
            Some(b'm') => (GpuVendor::Apple, n("u"), n("mem"), n("memt"), Some(crate::series::P_GPU.to_string()), n("t")),
            Some(b'v') => (GpuVendor::Broadcom, n("u"), None, None, None, None),
            _ => (GpuVendor::Other, None, None, None, None, None),
        };
        Gpu { prefix: prefix.into(), name: name.into(), vendor, usage, mem_used, mem_total, power, temp }
    }

    /// The `gpu_series.<p>` value for this GPU (what a daemon sends).
    pub fn series_value(&self) -> String {
        let o = |s: &Option<String>| s.clone().unwrap_or_default();
        format!("{},{},{},{},{},{}", self.vendor.name(), o(&self.usage), o(&self.mem_used), o(&self.mem_total), o(&self.power), o(&self.temp))
    }
}

/// A filesystem the daemon measures ([`Info::filesystems`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Filesystem {
    /// the label in its series' names (`root`, `home`, a ZFS pool's name)
    pub label: String,
    /// where it is mounted (`/`, `C:\`)
    pub mount: String,
    /// the block devices under it (`fs.<label>.dev`, Linux): the `<d>` of
    /// the `d.<d>.*` series
    pub devices: Vec<String>,
}

impl Filesystem {
    /// `fs.<label>.used`, MiB: size minus the space free to users
    pub fn used(&self) -> String {
        crate::series::fs_used(&self.label)
    }

    /// `fs.<label>.size`, MiB
    pub fn size(&self) -> String {
        crate::series::fs_size(&self.label)
    }

    /// `fs.<label>.avail`, MiB: free to users (daemons after 0.3.0)
    pub fn avail(&self) -> String {
        crate::series::fs_avail(&self.label)
    }
}

#[cfg(test)]
mod tests {
    use super::Info;

    #[test]
    fn parse_and_capabilities() {
        let i = Info::parse(b"host=a=b\r\nnoise\nproto=3\nagents=none\njobs=1\njob_groups=1\ninterval=inf\nlistening=1\n");
        assert_eq!(i.host(), Some("a=b"));
        assert_eq!(i.proto(), Some(3));
        assert!(i.serves_agents() && i.tracks_jobs() && i.job_groups() && i.serves_listening());
        assert!(!i.serves_procs() && !i.serves_sensors());
        assert_eq!(i.interval(), None);
        assert_eq!(i.iter().count(), 7);
        assert!(!Info::parse(b"listening=0\n").serves_listening());
        assert_eq!(Info::parse(b""), Info::default());
        assert!(Info::parse(b"alerts=1\n").serves_alerts() && !i.serves_alerts());
    }

    #[test]
    fn typed_accessors() {
        use super::*;
        let i = Info::parse(
            b"os=macos\ncores=14\ncores.e=4\ncpu=Apple M4 Pro\nboot=1800000000\ninterval=0.5\n\
gpu.m0=Apple M4 Pro GPU\ngpu.a1=Radeon (integrated)\ngpu.g1=RTX\ngpu_series.g1=nvidia,g1.u,g1.mem,g1.memt,,g1.t,extra\ngpu.v0=V3D\ngpu.a0=Radeon\n\
fs.root=/\nfs.tank=/tank\nfs.tank.dev=sdb,sdc\nhome_fs=tank\n",
        );
        assert_eq!(i.os(), Some(Os::MacOs));
        let c = i.cores().unwrap();
        assert_eq!((c.logical, c.efficiency, c.performance()), (14, 4, 10));
        assert_eq!(i.cpu_model(), Some("Apple M4 Pro"));
        assert_eq!(i.boot(), Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000)));
        assert_eq!(i.interval_duration(), Some(Duration::from_millis(500)));
        let mut g = i.gpus();
        let apu = g.remove(1);
        assert_eq!((apu.vendor, apu.power.as_deref()), (GpuVendor::Amd, Some("p.apu.gfx")));
        assert_eq!(g.iter().map(|g| g.prefix.as_str()).collect::<Vec<_>>(), ["m0", "g1", "v0", "a0"]);
        assert_eq!((g[0].vendor, g[0].power.as_deref(), g[0].mem_used.as_deref()), (GpuVendor::Apple, Some("p.gpu"), Some("m0.mem")));
        assert_eq!((g[1].vendor, g[1].power.as_deref(), g[1].temp.as_deref()), (GpuVendor::Nvidia, None, Some("g1.t")));
        assert_eq!((g[2].vendor, g[2].usage.as_deref(), g[2].mem_total.as_deref()), (GpuVendor::Broadcom, Some("v0.u"), None));
        assert_eq!((g[3].vendor, g[3].mem_used.as_deref(), g[3].mem_total.as_deref()), (GpuVendor::Amd, Some("a0.vram"), Some("a0.vramt")));
        assert_eq!(g[3].series_value(), "amd,a0.u,a0.vram,a0.vramt,a0.pw,a0.t");
        let f = i.filesystems();
        assert_eq!(f.len(), 2);
        assert_eq!((f[1].label.as_str(), f[1].mount.as_str(), f[1].devices.clone()), ("tank", "/tank", vec!["sdb".to_string(), "sdc".to_string()]));
        assert_eq!((f[1].used(), f[1].size(), f[1].avail()), ("fs.tank.used".into(), "fs.tank.size".into(), "fs.tank.avail".into()));
        assert_eq!(i.home_filesystem().map(|f| f.mount), Some("/tank".into()));
        let none = Info::parse(b"os=plan9\ninterval=0\nboot=-5\n");
        assert_eq!(none.os(), Some(Os::Other));
        assert_eq!((none.interval_duration(), none.boot(), none.cores(), none.home_filesystem()), (None, None, None, None));
        assert!(none.gpus().is_empty() && none.filesystems().is_empty());
    }
}

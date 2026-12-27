//! The info a daemon answers `i` with (`I`): `key=value` lines describing
//! the host and what the daemon serves (docs/PROTOCOL.md, "Info keys").
//! Unknown keys must be ignored, so a newer daemon's info reads fine.
//!
//! ```
//! use bedside_proto::info::Info;
//!
//! let info = Info::parse(b"host=nas\nproto=4\ninterval=1\nprocs=cpu,mem\nsensors=1\n");
//! assert_eq!(info.get("host"), Some("nas"));
//! assert_eq!(info.proto(), Some(4));
//! assert!(info.serves_procs() && info.serves_sensors() && !info.serves_storage_cfg());
//! ```
//!
//! Typed accessors read the host's description: [`Info::cores`],
//! [`Info::boot`], [`Info::os`], [`Info::gpus`], [`Info::filesystems`],
//! [`Info::home_filesystem`], [`Info::interval_duration`].
//!
//! ```
//! use bedside_proto::info::{GpuVendor, Info, Os};
//!
//! let info = Info::parse(b"os=linux\ncores=16\nboot=1800000000\ngpu.g0=RTX 3090\ngpu_series.g0=nvidia,g0.u,g0.mem,g0.memt,g0.pw,g0.t\nfs.root=/\nfs.home=/home\nhome_fs=home\n");
//! assert_eq!(info.os(), Some(Os::Linux));
//! assert_eq!(info.cores().map(|c| c.logical), Some(16));
//! let gpu = &info.gpus()[0];
//! assert_eq!((gpu.vendor, gpu.name.as_str(), gpu.usage.as_deref()), (GpuVendor::Nvidia, "RTX 3090", Some("g0.u")));
//! assert_eq!(info.home_filesystem().map(|f| f.mount), Some("/home".to_string()));
//! ```
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// In `caps` ([`Info::caps`]): the daemon pushes events (`s` with flag 1 →
/// `H`; [`crate::events`]).
pub const CAP_EVENTS: &str = "events";

/// In `caps` ([`Info::caps`]): the daemon answers the change cursor
/// request (`y` → `Y`; [`crate::changes`]).
pub const CAP_CHANGES: &str = "changes";

/// In `caps` ([`Info::caps`]): the daemon names the series recorded in a
/// time range (`r` → `R`; [`crate::names_request_frame`]).
pub const CAP_NAMES: &str = "names";

/// In `caps` ([`Info::caps`]): the daemon keeps marks (`m` and `w` → `M`;
/// [`crate::marks`]).
pub const CAP_MARKS: &str = "marks";

/// In `caps` ([`Info::caps`]): a `p` request may ask for the processes
/// whose name holds a text ([`crate::procs::request_named_frame`]).
pub const CAP_PROC_NAME: &str = "procs-name";

/// In `caps` ([`Info::caps`]): the daemon records periodic top-process
/// snapshots and serves [`crate::req::TOP_PROCS`] (`j` → `J`;
/// [`crate::top_procs`]).
pub const CAP_TOP_PROCS: &str = "top-procs";

/// A parsed info answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pairs: Vec<(String, String)>,
    /// positions in `pairs`, by key; of a key sent twice the first first
    by_key: Vec<u32>,
}

impl Info {
    /// Parse an `I` payload. Lines without `=` are skipped; a `\r` before
    /// the newline is dropped; bytes that are not UTF-8 are replaced.
    pub fn parse(payload: &[u8]) -> Info {
        let text = String::from_utf8_lossy(payload);
        let pairs = text.lines().filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let mut by_key: Vec<u32> = (0..pairs.len() as u32).collect();
        // stable: equal keys stay in the order sent
        by_key.sort_by(|&a, &b| pairs[a as usize].0.cmp(&pairs[b as usize].0));
        Info { pairs, by_key }
    }

    /// The value of `key`, if the daemon sent it (the first, if it sent
    /// several).
    pub fn get(&self, key: &str) -> Option<&str> {
        let at = self.by_key.partition_point(|&i| self.pairs[i as usize].0.as_str() < key);
        let (k, v) = self.pairs.get(*self.by_key.get(at)? as usize)?;
        (k == key).then_some(v.as_str())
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

    /// A stable id of the machine (`machine_id`): a
    /// lowercase hyphenated UUID that stays the same when the host is
    /// renamed or reached under another name, so one machine is known as
    /// one whatever a client calls it. It is the id Sheprd gives the
    /// machine: the name-based UUID (version 5) of `sheprd-traces:` and the
    /// machine's own id (Linux `/etc/machine-id`, macOS `IOPlatformUUID`,
    /// Windows `MachineGuid`) in the OID namespace (docs/PROTOCOL.md, "Info
    /// keys"). None from a machine without an id, or from a daemon with TCP
    /// authentication off, which sends it on the local socket only.
    ///
    /// ```
    /// use bedside_proto::info::Info;
    ///
    /// let info = Info::parse(b"host=nas\nmachine_id=e703c74a-317b-51a1-b5b2-c32f9879a681\n");
    /// assert_eq!(info.machine_id(), Some("e703c74a-317b-51a1-b5b2-c32f9879a681"));
    /// assert_eq!(Info::parse(b"host=nas\nmachine_id=\n").machine_id(), None);
    /// ```
    pub fn machine_id(&self) -> Option<&str> {
        self.get("machine_id").map(str::trim).filter(|v| !v.is_empty())
    }

    /// The machine's time zone, its IANA name (`tz`), e.g.
    /// `America/Los_Angeles`. None from a machine whose zone has no IANA
    /// name it can tell (Windows); the offset
    /// ([`Info::tz_offset`]) is sent anyway.
    ///
    /// ```
    /// use bedside_proto::info::Info;
    ///
    /// let info = Info::parse(b"tz=Asia/Kolkata\ntz_offset=19800\n");
    /// assert_eq!((info.tz(), info.tz_offset()), (Some("Asia/Kolkata"), Some(19800)));
    /// assert_eq!(Info::parse(b"tz_offset=-28800\n").tz(), None);
    /// ```
    pub fn tz(&self) -> Option<&str> {
        self.get("tz").map(str::trim).filter(|v| !v.is_empty())
    }

    /// The machine's current UTC offset in seconds east (`tz_offset`):
    /// -28800 for Pacific standard time, 19800 for India. It changes with daylight saving time; [`Info::tz`] names the
    /// zone whose rules give it.
    pub fn tz_offset(&self) -> Option<i32> {
        self.get("tz_offset")?.trim().parse().ok().filter(|o: &i32| o.unsigned_abs() <= 26 * 3600)
    }

    /// The daemon's bedside version (`version`), e.g. `0.3.0`; the same
    /// for a development build, whose `build` key says so
    /// ([`Info::dev_build`]).
    pub fn version(&self) -> Option<&str> {
        self.get("version")
    }

    /// Some when the daemon is a development build (`build=dev LABEL`): its
    /// label, the branch, commit or build time it
    /// was built from (empty if it gave none). None for a release, which
    /// sends no `build` key.
    ///
    /// ```
    /// use bedside_proto::info::Info;
    ///
    /// assert_eq!(Info::parse(b"version=0.3.0\nbuild=dev main\n").dev_build(), Some("main"));
    /// assert_eq!(Info::parse(b"version=0.3.0\n").dev_build(), None);
    /// ```
    pub fn dev_build(&self) -> Option<&str> {
        let b = self.get("build")?.trim();
        let rest = b.strip_prefix("dev")?;
        if rest.is_empty() {
            return Some("");
        }
        rest.strip_prefix(' ').map(str::trim)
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

    /// The daemon answers `n` (sensors): `sensors=1`. The info names no
    /// sensors: their groups, names, units and limits come in the answer
    /// ([`crate::sensors`]).
    pub fn serves_sensors(&self) -> bool {
        self.get("sensors") == Some("1")
    }

    /// The daemon answers the storage settings requests `v` and `u` on its
    /// local socket ([`crate::storage`]; `storage_cfg=1`): it was built
    /// with storage.
    pub fn serves_storage_cfg(&self) -> bool {
        self.get("storage_cfg") == Some("1")
    }

    /// The protocol features the daemon has beyond the requests of its
    /// version (`caps`, comma-separated; docs/PROTOCOL.md, "Info keys"), in
    /// the order sent: [`CAP_EVENTS`], [`CAP_CHANGES`], [`CAP_NAMES`],
    /// [`CAP_MARKS`], and in later versions others, which a client ignores. Empty from a daemon
    /// that sends no `caps`.
    ///
    /// ```
    /// use bedside_proto::info::{self, Info};
    ///
    /// let i = Info::parse(b"proto=4\ncaps=changes,events,later\n");
    /// assert_eq!(i.caps().collect::<Vec<_>>(), ["changes", "events", "later"]);
    /// assert!(i.has_cap(info::CAP_EVENTS) && i.serves_events() && i.serves_changes());
    /// assert!(!Info::parse(b"proto=4\n").serves_events());
    /// ```
    pub fn caps(&self) -> impl Iterator<Item = &str> {
        self.get("caps").unwrap_or("").split(',').map(str::trim).filter(|c| !c.is_empty())
    }

    /// Whether `caps` lists `cap` ([`Info::caps`]).
    pub fn has_cap(&self, cap: &str) -> bool {
        self.caps().any(|c| c == cap)
    }

    /// The daemon pushes events on a subscription that asks for them (`s`
    /// with flag 1 → `H` frames; [`crate::events`]): `caps` has
    /// [`CAP_EVENTS`]. Without it, a client polls instead (a daemon
    /// without events answers flag 1 with `E` `Corrupt`).
    pub fn serves_events(&self) -> bool {
        self.has_cap(CAP_EVENTS)
    }

    /// The daemon answers the change cursor request (`y` → `Y`;
    /// [`crate::changes`]): `caps` has [`CAP_CHANGES`]. Without it, a
    /// client that reconnects fetches everything again.
    pub fn serves_changes(&self) -> bool {
        self.has_cap(CAP_CHANGES)
    }

    /// The daemon names the series recorded in a time range (`r` → `R`):
    /// `caps` has [`CAP_NAMES`]. Without it, only the series of now are
    /// known, from the directory of a subscription.
    pub fn serves_names(&self) -> bool {
        self.has_cap(CAP_NAMES)
    }

    /// The daemon keeps marks, notes on times of its history (`m` → `M`;
    /// [`crate::marks`]): `caps` has [`CAP_MARKS`].
    pub fn serves_marks(&self) -> bool {
        self.has_cap(CAP_MARKS)
    }

    /// The daemon records periodic top-process snapshots (`j` → `J`;
    /// [`crate::top_procs`]): `caps` has [`CAP_TOP_PROCS`].
    pub fn serves_top_procs(&self) -> bool {
        self.has_cap(CAP_TOP_PROCS)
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
    /// leading efficiency cores (Apple Silicon, Snapdragon X2 Elite, etc.) and
    /// `cores.s` are super cores (3-tier Apple Silicon).
    pub fn cores(&self) -> Option<Cores> {
        let logical = self.get("cores")?.trim().parse().ok()?;
        let efficiency = self.get("cores.e").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        let super_cores = self.get("cores.s").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        Some(Cores { logical, efficiency, super_cores })
    }

    /// The CPU model (`cpu`).
    pub fn cpu_model(&self) -> Option<&str> {
        self.get("cpu")
    }

    /// Whether the Linux daemon detected a container environment (`container=1`).
    pub fn is_container(&self) -> bool {
        self.get("container") == Some("1")
    }

    /// Effective cgroup v2 CPU quota in cores (`cgroup.cpu_quota`) when
    /// running inside a CPU-constrained Linux container.
    pub fn cgroup_cpu_quota(&self) -> Option<f64> {
        self.num("cgroup.cpu_quota").filter(|&v| v > 0.0)
    }

    /// Effective cgroup v2 memory limit in bytes (`cgroup.mem_limit`) when
    /// running inside a memory-constrained Linux container.
    pub fn cgroup_mem_limit(&self) -> Option<u64> {
        self.get("cgroup.mem_limit")?.trim().parse().ok().filter(|&v| v > 0)
    }

    /// When the host booted (`boot`, Unix seconds).
    pub fn boot(&self) -> Option<SystemTime> {
        let t: i64 = self.get("boot")?.trim().parse().ok()?;
        UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(t).ok()?))
    }

    /// The host's GPUs, in the order the daemon lists them (`gpu.<p>`),
    /// each with its vendor and the names of its series (`gpu_series.<p>`;
    /// a GPU without one has vendor [`GpuVendor::Other`] and no series).
    pub fn gpus(&self) -> Vec<Gpu> {
        self.iter()
            .filter_map(|(k, name)| {
                let prefix = k.strip_prefix("gpu.")?;
                // a key of another kind under gpu. (none today)
                if prefix.is_empty() || prefix.contains('.') {
                    return None;
                }
                Some(Gpu::described(prefix, name, self.get(&format!("gpu_series.{prefix}")).unwrap_or("")))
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
    /// directory (`home_fs`).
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
    /// super cores (`cores.s`, 3-tier Apple Silicon such as M6; 0 elsewhere):
    /// logical CPUs `c.efficiency .. c.(efficiency + super_cores - 1)`
    pub super_cores: u32,
}

impl Cores {
    /// Performance cores (or all logical CPUs where there is no split).
    pub fn performance(&self) -> u32 {
        self.logical.saturating_sub(self.efficiency).saturating_sub(self.super_cores)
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
    /// Qualcomm Adreno (`qN`)
    Qualcomm,
    /// another
    Other,
}

impl GpuVendor {
    /// The name in `gpu_series` (`nvidia`, `amd`, `apple`, `broadcom`, `qualcomm`).
    pub fn name(&self) -> &'static str {
        match self {
            GpuVendor::Nvidia => "nvidia",
            GpuVendor::Amd => "amd",
            GpuVendor::Apple => "apple",
            GpuVendor::Broadcom => "broadcom",
            GpuVendor::Qualcomm => "qualcomm",
            GpuVendor::Other => "other",
        }
    }

    fn from_name(s: &str) -> GpuVendor {
        match s {
            "nvidia" => GpuVendor::Nvidia,
            "amd" => GpuVendor::Amd,
            "apple" => GpuVendor::Apple,
            "broadcom" => GpuVendor::Broadcom,
            "qualcomm" => GpuVendor::Qualcomm,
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

    /// The `gpu_series.<p>` value for this GPU (what a daemon sends).
    pub fn series_value(&self) -> String {
        fn o(s: &Option<String>) -> &str {
            s.as_deref().unwrap_or("")
        }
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

    /// `fs.<label>.avail`, MiB: free to users
    pub fn avail(&self) -> String {
        crate::series::fs_avail(&self.label)
    }
}

#[cfg(test)]
mod tests {
    use super::Info;

    /// Of a key sent twice the first counts, whatever else is there.
    #[test]
    fn lookups_find_the_first_of_a_key() {
        let i = Info::parse(b"b=1\na=2\nb=3\n=x\nab=4\na=5\n");
        assert_eq!((i.get("a"), i.get("b"), i.get("ab"), i.get("")), (Some("2"), Some("1"), Some("4"), Some("x")));
        assert_eq!((i.get("aa"), i.get("c"), i.get("A")), (None, None, None));
        assert_eq!(i.iter().map(|(k, _)| k).collect::<Vec<_>>(), ["b", "a", "b", "", "ab", "a"], "in the order sent");
    }

    /// A very large info from a hostile daemon is read in reasonable time
    /// (a scan of every line for each GPU took minutes here).
    #[test]
    fn a_huge_info_is_not_quadratic() {
        use std::fmt::Write as _;
        const N: usize = 40_000;
        let mut t = String::new();
        for k in 0..N {
            let _ = writeln!(t, "gpu.g{k}=x\nfs.f{k}=/m{k}");
        }
        let i = Info::parse(t.as_bytes());
        let t0 = std::time::Instant::now();
        assert_eq!((i.gpus().len(), i.filesystems().len()), (N, N));
        assert!(t0.elapsed() < std::time::Duration::from_secs(20), "{:?}", t0.elapsed());
    }

    #[test]
    fn parse_and_capabilities() {
        let i = Info::parse(b"host=a=b\r\nnoise\nproto=4\nstorage_cfg=1\ninterval=inf\n");
        assert_eq!(i.host(), Some("a=b"));
        assert_eq!(i.proto(), Some(4));
        assert!(i.serves_storage_cfg());
        assert!(!i.serves_procs() && !i.serves_sensors());
        assert_eq!(i.interval(), None);
        assert_eq!(i.iter().count(), 4);
        assert_eq!(Info::parse(b""), Info::default());
        assert!(!i.serves_events() && !i.serves_changes() && i.caps().next().is_none());
    }

    #[test]
    fn caps_are_a_list() {
        let i = Info::parse(b"caps= events ,,changes2,future\n");
        assert_eq!(i.caps().collect::<Vec<_>>(), ["events", "changes2", "future"]);
        assert!(i.serves_events() && !i.serves_changes(), "a name is matched whole");
        assert!(Info::parse(b"caps=changes\n").serves_changes());
        assert!(Info::parse(b"caps=changes,names\n").serves_names() && !i.serves_names());
        assert!(Info::parse(b"caps=\n").caps().next().is_none());
    }

    #[test]
    fn version_and_dev_build() {
        let i = Info::parse(b"version=0.3.0\nbuild=dev fix/x y\n");
        assert_eq!((i.version(), i.dev_build()), (Some("0.3.0"), Some("fix/x y")));
        assert_eq!(Info::parse(b"build=dev\n").dev_build(), Some(""));
        // a release sends no build key; other values are not dev builds
        for b in [&b"version=0.3.0\n"[..], b"build=release\n", b"build=devel\n"] {
            assert_eq!(Info::parse(b).dev_build(), None);
        }
    }

    #[test]
    fn typed_accessors() {
        use super::*;
        let i = Info::parse(
            b"os=macos\ncores=14\ncores.e=4\ncpu=Apple M4 Pro\nboot=1800000000\ninterval=0.5\n\
gpu.m0=Apple M4 Pro GPU\ngpu_series.m0=apple,m0.u,m0.mem,m0.memt,p.gpu,m0.t\ngpu.a1=Radeon (integrated)\ngpu_series.a1=amd,a1.u,a1.vram,a1.vramt,p.apu.gfx,a1.t\n\
gpu.g1=RTX\ngpu_series.g1=nvidia,g1.u,g1.mem,g1.memt,,g1.t,extra\ngpu.v0=V3D\ngpu_series.v0=broadcom,v0.u,,,,\ngpu.q0=Qualcomm Adreno\ngpu_series.q0=qualcomm,q0.u,,,,q0.t\ngpu.a0=Radeon\ngpu_series.a0=amd,a0.u,a0.vram,a0.vramt,a0.pw,a0.t\ngpu.x0=Mystery\n\
fs.root=/\nfs.tank=/tank\nfs.tank.dev=sdb,sdc\nhome_fs=tank\n",
        );
        assert_eq!(i.os(), Some(Os::MacOs));
        let c = i.cores().unwrap();
        assert_eq!((c.logical, c.efficiency, c.super_cores, c.performance()), (14, 4, 0, 10));
        let m6 = Info::parse(b"os=macos\ncores=12\ncores.e=6\ncores.s=2\ncpu=Apple M6\n").cores().unwrap();
        assert_eq!((m6.logical, m6.efficiency, m6.super_cores, m6.performance()), (12, 6, 2, 4));
        assert_eq!(i.cpu_model(), Some("Apple M4 Pro"));
        assert_eq!(i.boot(), Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000)));
        assert_eq!(i.interval_duration(), Some(Duration::from_millis(500)));
        let mut g = i.gpus();
        let apu = g.remove(1);
        assert_eq!((apu.vendor, apu.power.as_deref()), (GpuVendor::Amd, Some("p.apu.gfx")));
        assert_eq!(g.iter().map(|g| g.prefix.as_str()).collect::<Vec<_>>(), ["m0", "g1", "v0", "q0", "a0", "x0"]);
        assert_eq!((g[0].vendor, g[0].power.as_deref(), g[0].mem_used.as_deref()), (GpuVendor::Apple, Some("p.gpu"), Some("m0.mem")));
        assert_eq!((g[1].vendor, g[1].power.as_deref(), g[1].temp.as_deref()), (GpuVendor::Nvidia, None, Some("g1.t")));
        assert_eq!((g[2].vendor, g[2].usage.as_deref(), g[2].mem_total.as_deref()), (GpuVendor::Broadcom, Some("v0.u"), None));
        assert_eq!((g[3].vendor, g[3].usage.as_deref(), g[3].temp.as_deref()), (GpuVendor::Qualcomm, Some("q0.u"), Some("q0.t")));
        assert_eq!(g[3].series_value(), "qualcomm,q0.u,,,,q0.t");
        assert_eq!((g[4].vendor, g[4].mem_used.as_deref(), g[4].mem_total.as_deref()), (GpuVendor::Amd, Some("a0.vram"), Some("a0.vramt")));
        assert_eq!(g[4].series_value(), "amd,a0.u,a0.vram,a0.vramt,a0.pw,a0.t");
        // a GPU the daemon describes no series of: no guessing from its prefix
        assert_eq!((g[5].vendor, g[5].usage.as_deref(), g[5].series_value()), (GpuVendor::Other, None, "other,,,,,".to_string()));
        let f = i.filesystems();
        assert_eq!(f.len(), 2);
        assert_eq!((f[1].label.as_str(), f[1].mount.as_str(), f[1].devices.clone()), ("tank", "/tank", vec!["sdb".to_string(), "sdc".to_string()]));
        assert_eq!((f[1].used(), f[1].size(), f[1].avail()), ("fs.tank.used".into(), "fs.tank.size".into(), "fs.tank.avail".into()));
        assert_eq!(i.home_filesystem().map(|f| f.mount), Some("/tank".into()));
        let none = Info::parse(b"os=plan9\ninterval=0\nboot=-5\n");
        assert_eq!(none.os(), Some(Os::Other));
        assert_eq!((none.interval_duration(), none.boot(), none.cores(), none.home_filesystem()), (None, None, None, None));
        assert!(none.gpus().is_empty() && none.filesystems().is_empty());
        assert!(!none.is_container() && none.cgroup_cpu_quota().is_none() && none.cgroup_mem_limit().is_none());

        let ct = Info::parse(b"os=linux\ncontainer=1\ncgroup.cpu_quota=1.5\ncgroup.mem_limit=2147483648\n");
        assert!(ct.is_container());
        assert_eq!(ct.cgroup_cpu_quota(), Some(1.5));
        assert_eq!(ct.cgroup_mem_limit(), Some(2_147_483_648));
        let bad_ct = Info::parse(b"container=0\ncgroup.cpu_quota=0\ncgroup.mem_limit=0\n");
        assert!(!bad_ct.is_container());
        assert_eq!(bad_ct.cgroup_cpu_quota(), None);
        assert_eq!(bad_ct.cgroup_mem_limit(), None);
    }
}

//! Typed readings of a live sample: [`Sample::cpu`], [`Sample::memory`],
//! [`Sample::load`], [`Sample::gpus`], [`Sample::fs`] (and the same on
//! [`OwnedSample`]), in real units, the same for every platform and GPU
//! vendor. Each is None (or a None field) where the host does not measure
//! it, or did not this time.
//!
//! ```no_run
//! # fn main() -> Result<(), bedside_client::ConnError> {
//! let mut c = bedside_client::Client::open("nas", None)?;
//! let info = c.info()?;
//! let home = info.home_filesystem();
//! let mut live = c.subscribe()?;
//! let s = live.next()?;
//! println!("cpu {:?} %, load {:?}", s.cpu(), s.load().map(|l| l.one));
//! if let Some(m) = s.memory() {
//!     println!("memory {:.1} of {:.1} GiB", m.used / 1024.0, m.total / 1024.0);
//! }
//! for (gpu, r) in s.gpus(&info) {
//!     println!("{} ({:?}): {:?} %, {:?} of {:?} MiB", gpu.name, gpu.vendor, r.usage, r.mem_used, r.mem_total);
//! }
//! if let Some(f) = home.and_then(|h| s.fs(&h.label)) {
//!     println!("home: {:.0} MiB free of {:.0}", f.avail, f.size);
//! }
//! # Ok(())
//! # }
//! ```
use crate::{OwnedSample, Sample};
use bedside_proto::info::{Gpu, Info};
use bedside_proto::series;
use std::time::SystemTime;

/// Memory in use ([`Sample::memory`]), MiB.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct Memory {
    /// in use (`mem.used`; macOS: app + wired + compressed)
    pub used: f64,
    /// installed (`mem.total`)
    pub total: f64,
    /// available to new work (`mem.avail`)
    pub avail: Option<f64>,
    /// swap in use (`swap.used`)
    pub swap_used: Option<f64>,
    /// swap space (`swap.total`)
    pub swap_total: Option<f64>,
}

/// Load averages ([`Sample::load`]): runnable (and, on Linux, blocked)
/// tasks averaged over 1, 5 and 15 minutes. Windows has none.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct Load {
    /// `load1`
    pub one: f64,
    /// `load5`
    pub five: f64,
    /// `load15`
    pub fifteen: f64,
}

/// One GPU's readings ([`Sample::gpu`]), the same fields for every vendor;
/// None where that GPU has no such series or it was not measured.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct GpuReading {
    /// busy, %
    pub usage: Option<f64>,
    /// memory used (VRAM; Apple: what the GPU has in use of the unified
    /// memory), MiB
    pub mem_used: Option<f64>,
    /// memory installed (VRAM), MiB
    pub mem_total: Option<f64>,
    /// power, W
    pub power: Option<f64>,
    /// temperature, °C
    pub temp: Option<f64>,
}

/// One filesystem's space ([`Sample::fs`]), MiB.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct FsReading {
    /// used: the size minus what is free to users (so used + avail = size)
    pub used: f64,
    /// the filesystem's size
    pub size: f64,
    /// free to users (`fs.<label>.avail`, or size − used from a daemon
    /// up to 0.3.0)
    pub avail: f64,
}

fn read_memory(get: impl Fn(&str) -> Option<f64>) -> Option<Memory> {
    Some(Memory {
        used: get(series::MEM_USED)?,
        total: get(series::MEM_TOTAL)?,
        avail: get(series::MEM_AVAIL),
        swap_used: get(series::SWAP_USED),
        swap_total: get(series::SWAP_TOTAL),
    })
}

fn read_load(get: impl Fn(&str) -> Option<f64>) -> Option<Load> {
    Some(Load { one: get(series::LOAD1)?, five: get(series::LOAD5)?, fifteen: get(series::LOAD15)? })
}

fn read_gpu(get: impl Fn(&str) -> Option<f64>, g: &Gpu) -> GpuReading {
    let v = |n: &Option<String>| n.as_deref().and_then(&get);
    GpuReading { usage: v(&g.usage), mem_used: v(&g.mem_used), mem_total: v(&g.mem_total), power: v(&g.power), temp: v(&g.temp) }
}

fn read_fs(get: impl Fn(&str) -> Option<f64>, label: &str) -> Option<FsReading> {
    let (used, size) = (get(&series::fs_used(label))?, get(&series::fs_size(label))?);
    let avail = get(&series::fs_avail(label)).unwrap_or((size - used).max(0.0));
    Some(FsReading { used, size, avail })
}

macro_rules! typed_view {
    ($t:ty) => {
        impl $t {
            /// When it was taken, as a [`SystemTime`]: to the millisecond
            /// when the daemon sent milliseconds (`subsec_millis`), else
            /// whole seconds.
            pub fn system_time(&self) -> SystemTime {
                self.live_time().system_time()
            }

            /// CPU busy, all CPUs, % (`cpu`).
            pub fn cpu(&self) -> Option<f64> {
                self.get(series::CPU)
            }

            /// Memory and swap, MiB; None without `mem.used` and
            /// `mem.total`.
            pub fn memory(&self) -> Option<Memory> {
                read_memory(|n| self.get(n))
            }

            /// The load averages; None where there are none (Windows).
            pub fn load(&self) -> Option<Load> {
                read_load(|n| self.get(n))
            }

            /// The readings of one GPU of [`Info::gpus`].
            pub fn gpu(&self, gpu: &Gpu) -> GpuReading {
                read_gpu(|n| self.get(n), gpu)
            }

            /// Every GPU of the host's info ([`Info::gpus`]) with its
            /// readings.
            pub fn gpus(&self, info: &Info) -> Vec<(Gpu, GpuReading)> {
                info.gpus()
                    .into_iter()
                    .map(|g| {
                        let r = read_gpu(|n| self.get(n), &g);
                        (g, r)
                    })
                    .collect()
            }

            /// The space of filesystem `label` ([`Info::filesystems`],
            /// [`Info::home_fs`]); None if the sample has no size or used
            /// space for it.
            pub fn fs(&self, label: &str) -> Option<FsReading> {
                read_fs(|n| self.get(n), label)
            }
        }
    };
}

typed_view!(Sample<'_>);
typed_view!(OwnedSample);

#[cfg(test)]
mod tests {
    use crate::testing::FakeDaemon;
    use crate::*;
    use std::time::{Duration, UNIX_EPOCH};

    /// The same readings from an NVIDIA, an AMD and an Apple GPU, from
    /// `gpu_series` and from the prefixes of an older daemon; memory,
    /// load, a filesystem with and without `avail`.
    #[test]
    fn typed_readings() {
        let (c, mut d) = FakeDaemon::pair().unwrap();
        d.info("interval=2\ngpu.g0=RTX\ngpu.a0=Radeon\ngpu.m0=M4 GPU\ngpu_series.m0=apple,m0.u,m0.mem,,p.gpu,\nfs.root=/\nfs.old=/old\nhome_fs=root\n")
            .unwrap();
        let names = [
            ("cpu", 10),
            ("mem.used", 1),
            ("mem.total", 1),
            ("swap.used", 1),
            ("load1", 100),
            ("load5", 100),
            ("load15", 100),
            ("g0.u", 1),
            ("g0.mem", 1),
            ("g0.memt", 1),
            ("g0.pw", 10),
            ("a0.u", 1),
            ("a0.vram", 1),
            ("a0.vramt", 1),
            ("m0.u", 1),
            ("m0.mem", 1),
            ("m0.memt", 1),
            ("p.gpu", 10),
            ("fs.root.used", 1),
            ("fs.root.size", 1),
            ("fs.root.avail", 1),
            ("fs.old.used", 1),
            ("fs.old.size", 1),
        ];
        d.directory(&names).unwrap();
        let vals =
            [12.5, 1024.0, 4096.0, 0.0, 1.5, 1.25, 1.0, 50.0, 100.0, 200.0, 33.3, 60.0, 300.0, 400.0, 70.0, 500.0, 600.0, 4.5, 90.0, 100.0, 9.0, 30.0, 50.0];
        d.sample(1_800_000_000, &vals.map(Some)).unwrap();
        let mut c = c;
        let info = c.info().unwrap();
        let mut s = c.subscribe().unwrap();
        assert_eq!(s.interval(), Some(Duration::from_secs(2)));
        assert_eq!(s.timeout(), Some(DEFAULT_TIMEOUT), "5 s is over two intervals and a second");
        assert_eq!(s.sample_wait(), Some(Duration::from_secs(5)));
        let x = s.next().unwrap();
        assert_eq!(x.system_time(), UNIX_EPOCH + Duration::from_secs(1_800_000_000));
        assert_eq!(x.cpu(), Some(12.5));
        let m = x.memory().unwrap();
        assert_eq!((m.used, m.total, m.avail, m.swap_used, m.swap_total), (1024.0, 4096.0, None, Some(0.0), None));
        let l = x.load().unwrap();
        assert_eq!((l.one, l.five, l.fifteen), (1.5, 1.25, 1.0));
        let g = x.gpus(&info);
        let r: Vec<_> = g.iter().map(|(g, r)| (g.vendor, r.usage, r.mem_used, r.mem_total, r.power)).collect();
        assert_eq!(
            r,
            [
                (GpuVendor::Nvidia, Some(50.0), Some(100.0), Some(200.0), Some(33.3)),
                (GpuVendor::Amd, Some(60.0), Some(300.0), Some(400.0), None),
                (GpuVendor::Apple, Some(70.0), Some(500.0), None, Some(4.5)),
            ]
        );
        let home = info.home_filesystem().unwrap();
        assert_eq!(x.fs(&home.label), Some(FsReading { used: 90.0, size: 100.0, avail: 9.0 }));
        assert_eq!(x.fs("old"), Some(FsReading { used: 30.0, size: 50.0, avail: 20.0 }));
        assert_eq!(x.fs("nope"), None);
        let o = x.to_owned();
        assert_eq!((o.cpu(), o.fs("old").map(|f| f.avail), o.system_time()), (Some(12.5), Some(20.0), UNIX_EPOCH + Duration::from_secs(1_800_000_000)));
    }

    /// A daemon that samples every 10 s: the subscription waits long enough.
    #[test]
    fn subscription_timeout_follows_the_interval() {
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        d.info("interval=10\n").unwrap();
        d.directory(&[("cpu", 10)]).unwrap();
        c.info().unwrap();
        let mut s = c.subscribe().unwrap();
        assert_eq!(s.timeout(), Some(Duration::from_secs(21)));
        assert_eq!(s.sample_wait(), Some(Duration::from_secs(21)));
        s.set_interval(None);
        assert_eq!(s.sample_wait(), s.timeout());
        // without an info first: the client's timeout as before
        let (c, mut d) = FakeDaemon::pair().unwrap();
        d.directory(&[("cpu", 10)]).unwrap();
        let s = c.subscribe().unwrap();
        assert_eq!((s.timeout(), s.interval()), (Some(DEFAULT_TIMEOUT), None));
    }

    #[test]
    fn agents_and_history_range() {
        let (mut c, mut d) = FakeDaemon::pair().unwrap();
        d.frame(proto::resp::AGENTS, b"{\"live\":[]}").unwrap();
        let mut r = proto::QueryResult::new(&["cpu"], 1000, 1060, 30, "raw");
        r.series[0].scale = 10;
        r.series[0].aggs[1].add_raw(50);
        d.history(&r).unwrap();
        assert_eq!(c.agents(&AgentsRequest::new().without_details()).unwrap(), "{\"live\":[]}");
        let (ty, p) = d.request().unwrap();
        assert_eq!((ty, p.as_slice()), (proto::req::AGENTS, &[0, 0, 0, 0, 0, 0, 0, 0, proto::AGENTS_NO_DETAILS][..]));
        let h =
            c.history_range(UNIX_EPOCH + Duration::from_millis(1_000_200)..UNIX_EPOCH + Duration::from_secs(1060), Duration::from_secs(30), &["cpu"]).unwrap();
        let (_, p) = d.request().unwrap();
        assert_eq!(i64::from_le_bytes(p[..8].try_into().unwrap()), 1000);
        let b: Vec<_> = h.buckets("cpu").map(|(t, b)| (t, b.map(|b| b.max))).collect();
        assert_eq!(b, [(UNIX_EPOCH + Duration::from_secs(1000), None), (UNIX_EPOCH + Duration::from_secs(1030), Some(5.0))]);
    }
}

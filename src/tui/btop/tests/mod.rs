use super::super::{Mode, Overlay};
use super::*;
use crate::config::{Config, Host};
use crate::proto::{Conn, Stream};
use crate::sys::LocalStream;

mod hardware;
mod hover;
mod layout;
mod mobile;

#[test]
fn plan_boxes_tile_the_screen_at_every_size() {
    let assert_tiles = |w: usize, h: usize, p: Plan| {
        let mut cover = vec![0u8; 200 * 200];
        for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors] {
            if r.h == 0 || r.w == 0 {
                continue;
            }
            assert!(r.w >= 4 && r.h >= 3 && r.x + r.w <= w && r.y + r.h <= p.page_h, "{w}x{h} {r:?}");
            for y in r.y..r.y + r.h {
                for x in r.x..r.x + r.w {
                    cover[y * 200 + x] += 1;
                }
            }
        }
        for y in 0..p.page_h {
            for x in 0..w {
                assert_eq!(cover[y * 200 + x], 1, "{w}x{h} at {x},{y}");
            }
        }
    };
    let panel_opts = [
        Opts { has_gpu: true, has_power: true, ..Opts::default() },
        Opts { has_power: true, procs: true, sensors: true, ..Opts::default() },
        Opts { has_power: true, procs: true, sensors: true, show: [None, None, None, None, None, Some(false), Some(true), None], ..Opts::default() },
        Opts {
            has_power: true,
            procs: true,
            sensors: true,
            show: [Some(false), Some(true), Some(false), Some(false), Some(true), Some(true), Some(true), None],
            ..Opts::default()
        },
        Opts {
            has_power: true,
            procs: true,
            sensors: true,
            show: [Some(false), Some(false), Some(false), Some(false), Some(false), Some(true), Some(false), None],
            ..Opts::default()
        },
    ];
    for (w, h) in [(200, 55), (160, 50), (120, 40), (80, 30), (60, 40), (40, 24)] {
        for o in panel_opts {
            assert_tiles(w, h, plan_with(w, h, o));
        }
        let dp = plan_with(w, h, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() });
        assert!(dp.procs.h > 0 && dp.sensors.h > 0, "{w}x{h}");
    }
    assert!(plan_with(60, 40, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() }).procs.h >= 6);
    assert_eq!((plan(200, 55, true, true).kind, plan(120, 40, true, true).kind, plan(80, 30, true, true).kind), (Kind::Wide, Kind::Medium, Kind::Narrow));
}

#[test]
fn zoom_source_resamples_the_whole_window() {
    let z = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
    let src = BSrc::Zoom(&z);
    assert_eq!(src.at(4, 0), Some(2.0));
    assert_eq!(src.at(4, 3), Some(8.0));
    assert_eq!(src.at(16, 0), Some(1.0));
    assert_eq!(src.at(16, 15), Some(8.0));
}

pub(crate) fn fake_state(cfg: &Config, mac: bool) -> State<'_> {
    let mut st = State::new(cfg);
    // the same banner whether or not this checkout builds as a dev build
    st.build = crate::sys::Build { dev: false, label: "", bar: "", ..crate::sys::BUILD };
    st.prefill_ns = 100_000_000;
    st.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() });
    let ncores = if mac { 10 } else { 12 };
    let fixed = [
        "cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired",
        "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u",
        "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx", "n.eno1.rxtot", "n.eno1.txtot",
    ];
    let mut names: Vec<String> = fixed.iter().map(|s| s.to_string()).collect();
    names.extend((0..ncores).map(|i| format!("c.{i}")));
    st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
    for (i, v) in st.dir.vals.iter_mut().enumerate() {
        *v = (10 + (i * 37) % 90) as i64;
    }
    st.tracks.sync(&st.dir.names);
    st.info.set(if mac {
        b"host=mac\nos=macos\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
    } else {
        b"host=gpu-box\nos=linux\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n"
    });
    for i in 0..700usize {
        st.h_cpu.push(Some((i % 100) as f64));
        st.h_rx.push(Some(((i * 7919) % 5_000_000) as f64));
        st.h_tx.push(Some(((i * 104729) % 800_000) as f64));
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }
    st.have_data = true;
    st.hist_upto = Some(sys::now());
    st
}

/// A host that offers processes and sensors, with answers in hand.
pub(crate) fn fake_panels(st: &mut State) {
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}procs=cpu,mem,disk,energy\nsensors=1\n").as_bytes());
    let mut pb = String::from("sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n");
    for i in 0..60usize {
        pb.push_str(&format!(
            "{}\tsecretuser\t{}.5\t{}\t{}\t{}\t-\t-\t{}.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n",
            1000 + i,
            99 - i,
            (60 - i) * 1048576,
            i * 4096,
            i * 512,
            i % 7
        ));
    }
    st.pv.on_procs(pb.as_bytes());
    let sens = "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n\
                board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n\
                battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n";
    st.pv.on_sensors(sens.as_bytes());
}

/// fake_state plus the metrics of issue #17: memory pressure (macOS) or
/// PSI and ZFS ARC (Linux), Wi-Fi PHY on the shown interface, battery
/// with time left.
fn fake_state_extras(cfg: &Config, mac: bool) -> State<'_> {
    let mut st = fake_state(cfg, mac);
    let extra: &[(&str, i64)] = if mac {
        &[("mem.press.pct", 64), ("mem.press", 2), ("wifi.rssi", -58), ("wifi.noise", -92), ("wifi.rate", 866), ("batt", 80), ("ac", 0), ("batt.min", 188)]
    } else {
        &[("psi.mem", 3), ("arc.size", 8000), ("arc.hit", 97), ("wifi.rssi", -72), ("wifi.noise", -95), ("batt", 60), ("ac", 1), ("batt.min", 70)]
    };
    for &(n, v) in extra {
        st.dir.set(n, 1, v);
    }
    let info = st.info.as_str().replace("if.eno1=ether", "if.eno1=wifi");
    st.info.set(info.as_bytes());
    st.tracks.sync(&st.dir.names);
    for _ in 0..700 {
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }
    st
}

/// gpu-box plus a utilization-only GPU (a Raspberry Pi's V3D).
fn fake_two_gpus(st: &mut State) {
    let base = st.dir.names.len();
    for (k, n) in ["g0.sm", "g0.mclk", "g0.fan", "g0.enc", "g0.dec", "g0.pl", "g0.ps", "v0.u"].into_iter().enumerate() {
        st.dir.set(n, 1, (10 + ((base + k) * 37) % 90) as i64);
    }
    st.dir.set("g0.memt", 1, 24576);
    st.dir.set("g0.pl", 1, 350);
    st.tracks.sync(&st.dir.names);
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}gpu.v0=V3D\n").as_bytes());
    for i in 0..200usize {
        for (g, h) in st.h_gpu.iter_mut().enumerate().take(2) {
            h.push(Some(((i * (g + 3)) % 100) as f64));
        }
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }
}

pub(crate) fn screen_has(s: &Screen, needle: &str) -> bool {
    (0..s.h).any(|y| s.row_text(y).contains(needle))
}

fn dummy_conn() -> Conn {
    let (a, _b) = LocalStream::pair().unwrap();
    Conn::new(Stream::Local(a))
}

/// Sizes the layout tests walk: tiny, phone, short splits, the usual
/// terminals and big ones.
const POLICY_SIZES: [(usize, usize); 21] = [
    (40, 10),
    (60, 15),
    (80, 24),
    (100, 30),
    (120, 40),
    (200, 60),
    (30, 5),
    (80, 4),
    (60, 20),
    (80, 20),
    (100, 12),
    (64, 8),
    (150, 24),
    (100, 24),
    (200, 6),
    (16, 6),
    (15, 30),
    (45, 49),
    (300, 80),
    (8, 2),
    (8, 5),
];

/// Add series with their values (`scale` as the daemon's directory has it).
pub(crate) fn with_series(st: &mut State, extra: &[(&str, f64, u32)]) {
    for &(n, v, sc) in extra {
        let sc = sc.max(1);
        st.dir.set(n, sc, (v * sc as f64).round() as i64);
    }
    st.tracks.sync(&st.dir.names);
    for _ in 0..50 {
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }
}

/// The Mac's (no PSI, no iowait): the compressor and its decompressions.
const MAC: &[(&str, f64, u32)] = &[
    ("cpu.usr", 22.0, 1),
    ("cpu.sys", 12.0, 1),
    ("cpu.nice", 0.0, 1),
    ("mem.total", 32768.0, 1),
    ("mem.comp", 7987.0, 1),
    ("mem.comp.orig", 16691.0, 1),
    ("mem.dcmp", 12000.0, 1),
    ("swap.in", 0.0, 1),
    ("swap.out", 0.0, 1),
    ("majflt", 2100.0, 1),
];

/// The row that has `needle`, and the column of the needle's first char.
fn find(s: &Screen, needle: &str) -> Option<(String, usize)> {
    s.lines().into_iter().find_map(|l| l.find(needle).map(|b| (l.clone(), l[..b].chars().count())))
}

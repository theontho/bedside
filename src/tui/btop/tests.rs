use super::super::{Dir, Mode, Overlay, fleet};
use super::*;
use crate::config::{Config, Host};
use crate::proto::{Conn, Stream};
use crate::sys::LocalStream;

#[test]
fn plan_boxes_tile_the_screen_at_every_size() {
    for (w, h) in [(200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (40, 24)] {
        for (hg, hp) in [(true, true), (false, true), (false, false)] {
            let p = plan(w, h, hg, hp);
            let mut cover = vec![0u8; 200 * 200];
            for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power] {
                if r.h == 0 {
                    continue;
                }
                assert!(r.w >= 4 && r.h >= 3);
                assert!(r.x + r.w <= w && r.y + r.h <= p.page_h);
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
            if w >= 100 {
                assert!(p.disks.h > 0 && (p.gpu.h > 0) == hg && (p.power.h > 0) == hp);
            }
        }
        // with the process and sensors boxes, including independent panel toggles
        let opts = [
            Opts { has_power: true, procs: true, sensors: true, ..Opts::default() },
            Opts { procs: true, ..Opts::default() },
            Opts { has_power: true, sensors: true, ..Opts::default() },
            // hide procs only (sensors stays on)
            Opts { has_power: true, procs: true, sensors: true, show: [None, None, None, None, None, Some(false), Some(true), None], ..Opts::default() },
            // hide cpu + disks + net (only mem, power, procs, sensors)
            Opts {
                has_power: true,
                procs: true,
                sensors: true,
                show: [Some(false), Some(true), Some(false), Some(false), Some(true), Some(true), Some(true), None],
                ..Opts::default()
            },
            // single fullscreen procs
            Opts {
                has_power: true,
                procs: true,
                sensors: true,
                show: [Some(false), Some(false), Some(false), Some(false), Some(false), Some(true), Some(false), None],
                ..Opts::default()
            },
            // single fullscreen cpu
            Opts {
                has_power: true,
                procs: true,
                sensors: true,
                show: [Some(true), Some(false), Some(false), Some(false), Some(false), Some(false), Some(false), None],
                ..Opts::default()
            },
        ];
        for o in opts {
            let p = plan_with(w, h, o);
            let mut cover = vec![0u8; 200 * 200];
            for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors] {
                if r.h == 0 || r.w == 0 {
                    continue;
                }
                assert!(r.w >= 4 && r.h >= 3, "{w}x{h} {o:?}");
                assert!(r.x + r.w <= w && r.y + r.h <= p.page_h);
                for y in r.y..r.y + r.h {
                    for x in r.x..r.x + r.w {
                        cover[y * 200 + x] += 1;
                    }
                }
            }
            for y in 0..p.page_h {
                for x in 0..w {
                    assert_eq!(cover[y * 200 + x], 1, "{w}x{h} {o:?} at {x},{y}");
                }
            }
        }
        // default visibility does not depend on the size: procs and sensors
        // are on in every layout
        let def_o = Opts { has_power: true, procs: true, sensors: true, ..Opts::default() };
        let dp = plan_with(w, h, def_o);
        assert!(dp.procs.h > 0 && dp.sensors.h > 0, "{w}x{h}");
    }
    // narrow 60x40 has room for the process box after the others
    assert!(plan_with(60, 40, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() }).procs.h >= 6);
    // a strip 200 wide takes both
    let sp = plan_with(200, 14, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() });
    assert!(sp.procs.h > 0 && sp.sensors.h > 0);
    assert_eq!(plan(200, 55, true, true).kind, Kind::Wide);
    assert_eq!(plan(160, 50, true, true).kind, Kind::Wide);
    assert_eq!(plan(120, 40, true, true).kind, Kind::Medium);
    assert_eq!(plan(80, 30, true, true).kind, Kind::Narrow);
    let n = plan(60, 40, true, true);
    assert!(n.gpu.h > 0 && n.power.h > 0 && n.disks.h > 0);
}

#[test]
fn formatting() {
    let (rate_str, nice_rate) = (|v| rate_str(v, false), |v| nice_rate(v, false));
    assert_eq!(&*rate_str(1.21 * 1048576.0), "1.21 MiB/s");
    assert_eq!(&*rate_str(512.0), "512 B/s");
    assert_eq!(&*mbps(1.25e6), "10.0 Mbps");
    assert_eq!(&*uptime_str(7 * 86400 + 15 * 3600 + 28 * 60 + 5), "up 7d 15:28");
    assert_eq!(&*uptime_str(300), "up 00:05");
    assert_eq!(&*rate_str(nice_rate(9.54 * 1048576.0)), "10.0 MiB/s");
    assert_eq!(&*rate_str(nice_rate(0.0)), "1.00 KiB/s");
    assert_eq!(&*rate_str(nice_rate(300.0 * 1024.0)), "500 KiB/s");
    assert_eq!(&*rate_str(nice_rate(650.0 * 1024.0)), "1.00 MiB/s");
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
    let mut names: Vec<String> = st.dir.names.clone();
    let extra: &[(&str, i64)] = if mac {
        &[("mem.press.pct", 64), ("mem.press", 2), ("wifi.rssi", -58), ("wifi.noise", -92), ("wifi.rate", 866), ("batt", 80), ("ac", 0), ("batt.min", 188)]
    } else {
        &[("psi.mem", 3), ("arc.size", 8000), ("arc.hit", 97), ("wifi.rssi", -72), ("wifi.noise", -95), ("batt", 60), ("ac", 1), ("batt.min", 70)]
    };
    names.extend(extra.iter().map(|(n, _)| n.to_string()));
    let old: Vec<i64> = st.dir.vals.clone();
    st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
    st.dir.vals[..old.len()].copy_from_slice(&old);
    for (k, (_, v)) in extra.iter().enumerate() {
        st.dir.vals[old.len() + k] = *v;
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

#[test]
fn issue17_metrics_render_inside_boxes() {
    let cfg = Config::default();
    for mac in [false, true] {
        let mut st = fake_state_extras(&cfg, mac);
        let mut s = Screen::default();
        for (w, h) in [(200, 55), (160, 50), (120, 40), (80, 30), (60, 40), (100, 24), (40, 60), (30, 12), (200, 10)] {
            s.resize(w, h);
            st.vscroll = 0;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "clipped writes at {w}x{h} mac={mac}");
        }
        s.resize(160, 50);
        s.clear();
        st.draw(&mut s);
        if mac {
            assert!(screen_has(&s, "BAT▼ 80% 3:08"), "battery time left in the cpu box");
            assert!(screen_has(&s, "-58dBm snr 34 · 866Mb/s"), "Wi-Fi PHY in the net box");
            assert!(screen_has(&s, "pressure"), "memory pressure timeline");
        } else {
            assert!(screen_has(&s, "BAT▲ 60% 1:10"), "battery time to full in the cpu box");
            assert!(screen_has(&s, "-72dBm snr 23"), "Wi-Fi PHY in the net box");
            assert!(screen_has(&s, "mem stall"), "PSI memory stall timeline");
            assert!(screen_has(&s, "97%hit"), "ZFS ARC in the mem legend");
        }
    }
}

#[test]
fn arc_shift_moves_arc_from_app_to_cache() {
    let (app, cache, arc) = ([10.0f32, 3.0], [5.0f32, 5.0], [4.0f32, 8.0]);
    let a = ArcShift { base: BSrc::Zoom(&app), app: BSrc::Zoom(&app), arc: BSrc::Zoom(&arc), add: false };
    let c = ArcShift { base: BSrc::Zoom(&cache), app: BSrc::Zoom(&app), arc: BSrc::Zoom(&arc), add: true };
    assert_eq!((a.at(2, 0), c.at(2, 0)), (Some(6.0), Some(9.0)));
    // never more than app itself moves
    assert_eq!((a.at(2, 1), c.at(2, 1)), (Some(0.0), Some(8.0)));
    let none = ArcShift { base: BSrc::Zoom(&app), app: BSrc::Zoom(&app), arc: BSrc::None, add: false };
    assert_eq!(none.at(2, 0), Some(10.0));
}

#[test]
fn btop_layout_writes_stay_inside_their_boxes_at_every_size() {
    let cfg = Config::default();
    let sizes = [
        (200, 55),
        (160, 50),
        (120, 40),
        (80, 30),
        (40, 60),
        (60, 40),
        (100, 24),
        (150, 24),
        // strip (bottom pane), sidebar, ticker and in-between sizes
        (200, 10),
        (160, 12),
        (120, 16),
        (100, 8),
        (60, 20),
        (48, 6),
        (24, 50),
        (34, 40),
        (16, 30),
        (30, 12),
        (120, 4),
        (80, 3),
        (20, 2),
    ];
    for mac in [false, true] {
        // 0: no panels (the info has not offered them); 1: panels as default; 2: procs hidden, sensors shown;
        // 3: panels and the GPU box on
        for pmode in 0..4 {
            let mut st = fake_state(&cfg, mac);
            if pmode > 0 {
                fake_panels(&mut st);
            }
            if pmode == 2 {
                st.panel_show[BOX_PROCS] = Some(false);
                st.panel_show[BOX_SENSORS] = Some(true);
            }
            if pmode == 3 {
                st.panel_show[BOX_GPU] = Some(true);
            }
            let mut s = Screen::default();
            for (w, h) in sizes {
                s.resize(w, h);
                // a page taller than the window is checked at every position
                st.vscroll = 0;
                let mut seen_procs = false;
                let mut seen_sensors = false;
                loop {
                    s.clear();
                    s.clipped = 0;
                    st.draw(&mut s);
                    assert_eq!(s.clipped, 0, "clipped writes at {w}x{h} mac={mac} panels={pmode} scroll={}", st.vscroll);
                    // the CPU box has its rounded corner and the last row is used
                    // (footer, or a box bottom in short panes); the ticker is unboxed
                    let want = if w < BARE_BELOW && h >= 6 && plan(w, h, false, true).kind == Kind::Narrow { '─' } else { '╭' };
                    if h >= 6 && st.vscroll == 0 {
                        assert_eq!(s.back[0].ch, want, "{w}x{h}");
                    }
                    if h >= 6 && w >= BARE_BELOW {
                        assert_ne!(s.back[(h - 1) * w].ch, ' ', "{w}x{h}");
                    }
                    seen_procs |= screen_has(&s, "sshd-session");
                    seen_sensors |= screen_has(&s, "cpu");
                    if st.vscroll >= st.vmax {
                        break;
                    }
                    st.vscroll = (st.vscroll + 3).min(st.vmax);
                }
                // the boxes show their rows wherever the layout gave them room
                let p = plan_with(w, h, st.box_opts(true));
                if p.procs.h >= 4 && p.procs.w >= 30 {
                    assert!(seen_procs, "no process rows at {w}x{h} mac={mac} panels={pmode}");
                }
                if p.sensors.h >= 3 && p.sensors.w >= 24 {
                    assert!(seen_sensors, "no sensors at {w}x{h} mac={mac} panels={pmode}");
                }
            }
        }
    }
}

#[test]
fn process_box_sort_keys_scrolling_only_offered_keys_shown() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    s.resize(200, 55);
    s.clear();
    st.draw(&mut s);
    assert!(st.pv.want_procs && st.pv.want_sensors);
    assert!(screen_has(&s, "┐cpu▼┌"), "the active key, its letter lit");
    assert!(screen_has(&s, "┐energy┌"));
    assert!(!screen_has(&s, "┐net┌")); // not offered by this host
    assert!(screen_has(&s, "W est"));
    assert!(screen_has(&s, "37 other users"));
    assert!(screen_has(&s, "↑↓ 1-"));
    // keys: m sorts by memory, n (not offered) does nothing, ↓ scrolls
    assert!(st.pv.on_key(b'm', &st.info));
    assert!(!st.pv.on_key(b'n', &st.info));
    assert_eq!(st.pv.key, crate::procs::Key::Mem);
    st.pv.scroll_by(5);
    assert_eq!(st.pv.scroll, 5);
    st.pv.scroll_by(-100);
    assert_eq!(st.pv.scroll, 0);
    st.pv.scroll_by(10_000); // clamped to the last page
    assert!(st.pv.scroll + st.pv.visible <= 412);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
}

#[test]
fn the_fleet_view_does_not_ask_for_processes_or_sensors() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    fake_panels(&mut st);
    st.fleet = Some(Box::new(fleet::Fleet::new(&st.hosts)));
    st.view = View::Fleet;
    let mut s = Screen::default();
    s.resize(200, 55);
    st.pv.want_procs = false;
    st.pv.want_sensors = false;
    s.clear();
    st.draw(&mut s);
    assert!(!st.pv.want_procs && !st.pv.want_sensors);
}

/// Switching to a host with nothing cached: frames are held back until
/// its screen is complete (or SETTLE_NS passes), and a placeholder keeps
/// the boxes the screen had instead of the bare four.
#[test]
fn a_first_switch_holds_frames_and_keeps_the_box_layout() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    st.hosts.push(Host { name: "other".into(), addr: "/nonexistent2".into(), ..Default::default() });
    let mut s = Screen::default();
    s.resize(200, 55);
    st.draw(&mut s);
    let titles = |s: &Screen| -> Vec<&str> {
        let text: String = s.back.iter().map(|c| c.ch).collect();
        ["cpu", "mem", "disks", "net", "gpu", "power", "proc", "sensors"].into_iter().filter(|t| text.contains(&format!("{t}┌"))).collect()
    };
    let shown = titles(&s);
    assert!(shown.len() >= 6, "{shown:?}");
    let before = st.box_opts(st.has_power());
    assert!(before.has_gpu && before.procs && before.sensors);
    st.host_i = 1;
    assert!(st.switch_state().is_none(), "nothing cached");
    // armed for SETTLE_NS from now; pinned open so that a slow run (a busy
    // machine) does not see it run out mid-test (the timeout: see the end)
    assert!(st.settle_until_ns > 0, "held back after a switch");
    st.settle_until_ns = u64::MAX;
    st.connecting = true;
    assert!(st.settling(), "no data yet: held back");
    // the placeholder: same boxes as before the switch
    let o = st.loading_layout();
    assert_eq!((o.has_gpu, o.has_power, o.procs, o.sensors), (before.has_gpu, before.has_power, before.procs, before.sensors));
    s.clear();
    st.draw(&mut s);
    assert_eq!(titles(&s), shown, "the same boxes");
    let text: String = s.back.iter().map(|c| c.ch).collect();
    assert!(text.contains("connecting"));
    // data without the process rows the screen shows: still held
    st.connecting = false;
    st.have_data = true;
    st.pv.want_procs = true;
    st.pv.have_procs = false;
    st.conn = Some(crate::proto::Conn::new(crate::proto::Stream::Local(crate::sys::LocalStream::pair().unwrap().0)));
    assert!(st.settling());
    st.pv.have_procs = true;
    st.pv.want_sensors = false;
    assert!(!st.settling(), "complete: shown at once");
    // the wait ends after SETTLE_NS even when incomplete
    st.settle_until_ns = 1;
    st.pv.have_procs = false;
    assert!(!st.settling());
    st.conn = None;
}

#[test]
fn leaving_the_btop_view_stops_the_process_and_sensor_requests() {
    // regression: want_procs was reset only when the btop view drew,
    // so after `b` (ports) the TUI kept asking every
    // interval; here a loading screen kept the last frame's flags
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    s.resize(200, 55);
    st.draw(&mut s);
    assert!(st.pv.want_procs && st.pv.want_sensors);
    st.view = View::Ports;
    st.draw(&mut s);
    assert!(!st.pv.want_procs && !st.pv.want_sensors);
    st.view = View::Host;
    // `6` hides procs independently while `7` sensors stays on
    assert!(st.on_keys(b"6"));
    st.draw(&mut s);
    assert!(!st.pv.want_procs && st.pv.want_sensors);
    assert!(st.on_keys(b"7"));
    st.draw(&mut s);
    assert!(!st.pv.want_procs && !st.pv.want_sensors);
    assert!(st.on_keys(b"6"));
    st.draw(&mut s);
    assert!(st.pv.want_procs && !st.pv.want_sensors);
    assert!(st.on_keys(b"7"));
    st.draw(&mut s);
    assert!(st.pv.want_procs && st.pv.want_sensors);
    // too small to draw anything
    s.resize(10, 1);
    st.draw(&mut s);
    assert!(!st.pv.want_procs && !st.pv.want_sensors);
}

#[test]
fn number_keys_toggle_btop_panels_and_do_not_switch_hosts() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "second".into(), addr: "/nonexistent2".into(), ..Default::default() });
    fake_panels(&mut st);
    let mut s = Screen::default();
    s.resize(200, 55);
    st.draw(&mut s);
    assert!(screen_has(&s, "¹cpu"));
    assert!(screen_has(&s, "²mem"));
    assert!(screen_has(&s, "³disks"));
    assert!(screen_has(&s, "⁴net"));
    assert!(screen_has(&s, "⁵power"));
    assert!(screen_has(&s, "⁶proc"));
    assert!(screen_has(&s, "⁷sensors"));
    // pressing 2 in host view toggles mem, does NOT switch to host 2
    assert_eq!(st.host_i, 0);
    assert!(st.on_keys(b"2"));
    assert_eq!(st.host_i, 0);
    assert_eq!(st.panel_show[BOX_MEM], Some(false));
    s.clear();
    st.draw(&mut s);
    assert!(!screen_has(&s, "²mem") && screen_has(&s, "¹cpu"));
    // pressing 6 hides procs without hiding sensors
    assert!(st.on_keys(b"6"));
    s.clear();
    st.draw(&mut s);
    assert!(!screen_has(&s, "⁶proc") && screen_has(&s, "⁷sensors"));
    // hiding every remaining box except one keeps the last box visible
    for k in *b"1345" {
        assert!(st.on_keys(&[k]));
    }
    assert!(!st.on_keys(b"7")); // cannot hide the last remaining panel (sensors)
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "⁷sensors"));
    // tab switches hosts; fleet view `f` + `2` opens host 2
    st.on_keys(b"\t");
    assert_eq!(st.host_i, 1);
    st.view = View::Fleet;
    assert!(st.on_keys(b"1"));
    assert!(st.view != View::Fleet);
    assert_eq!(st.host_i, 0);
}

/// gpu-box plus a utilization-only GPU (a Raspberry Pi's V3D).
fn fake_two_gpus(st: &mut State) {
    let mut names = st.dir.names.clone();
    names.extend(["g0.sm", "g0.mclk", "g0.fan", "g0.enc", "g0.dec", "g0.pl", "g0.ps", "v0.u"].map(String::from));
    st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
    for (i, v) in st.dir.vals.iter_mut().enumerate() {
        *v = (10 + (i * 37) % 90) as i64;
    }
    if let Some(i) = st.dir.names.iter().position(|n| n == "g0.memt") {
        st.dir.vals[i] = 24576;
    }
    if let Some(i) = st.dir.names.iter().position(|n| n == "g0.pl") {
        st.dir.vals[i] = 350;
    }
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

#[test]
fn gpu_box_is_off_by_default_and_key_8_shows_it() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    fake_two_gpus(&mut st);
    let mut s = Screen::default();
    s.resize(200, 55);
    st.draw(&mut s);
    assert!(!screen_has(&s, "⁸gpu"));
    assert!(screen_has(&s, "gpu-totals"), "the CPU box mirrors the GPUs while the GPU box is off");
    assert!(st.on_keys(b"8"));
    assert_eq!(st.panel_show[BOX_GPU], Some(true));
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "⁸gpu"));
    let p = plan_with(200, 55, st.box_opts(true));
    assert!(p.gpu.h > 0 && p.gpu.w > 0);
    // both GPUs have a section: the NVIDIA one with memory and details,
    // the V3D with its name and graph only
    let text: String = (p.gpu.y..p.gpu.y + p.gpu.h).map(|y| (p.gpu.x..p.gpu.x + p.gpu.w).map(|x| s.back[y * 200 + x].ch).collect::<String>() + "\n").collect();
    assert!(text.contains("RTX 3090"), "{text}");
    assert!(text.contains("V3D"), "{text}");
    assert!(text.contains("VRAM"), "{text}");
    assert!(text.contains("core ") && text.contains("fan "), "{text}");
    // details that do not fit the width are dropped from the right
    let rows = gpu_rows(&st);
    let parts: Vec<String> = gpu_info_parts(&st, &Ctx::DEFAULT, &rows[0]).iter().map(|(p, _)| p.to_string()).collect();
    for want in ["enc ", "dec ", "of 350W", "P"] {
        assert!(parts.iter().any(|p| p.starts_with(want) || p.contains(want)), "{want} in {parts:?}");
    }
    assert!(gpu_info_parts(&st, &Ctx::DEFAULT, &rows[1]).is_empty(), "V3D has utilization only");
    // the GPU rows left the CPU box
    assert!(!screen_has(&s, "gpu-totals"));
    // and 8 again hides it
    assert!(st.on_keys(b"8"));
    s.clear();
    st.draw(&mut s);
    assert!(!screen_has(&s, "⁸gpu"));
}

#[test]
fn gpu_box_stays_inside_at_every_size_and_is_not_offered_without_a_gpu() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_two_gpus(&mut st);
    st.panel_show[BOX_GPU] = Some(true);
    let mut s = Screen::default();
    for (w, h) in [(200, 55), (160, 30), (120, 40), (100, 24), (80, 30), (60, 40), (40, 60), (200, 10), (150, 14), (30, 12), (24, 50)] {
        s.resize(w, h);
        st.vscroll = 0;
        loop {
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "clipped writes at {w}x{h} scroll={}", st.vscroll);
            if st.vscroll >= st.vmax {
                break;
            }
            st.vscroll = (st.vscroll + 3).min(st.vmax);
        }
    }
    // the strip layout gives the GPU its own column
    let p = plan_with(200, 10, st.box_opts(false));
    assert!(p.gpu.h > 0 && p.gpu.w >= 26);
    // a host without GPUs: no box 8, the key does nothing
    let mut st = fake_state(&cfg, false);
    st.info.set(b"host=pi\nos=linux\ncores=4\n");
    s.resize(200, 55);
    assert!(!st.box_opts(true).avail()[BOX_GPU]);
    assert!(!st.on_keys(b"8"));
}

#[test]
fn process_box_below_35_columns_the_header_lines_up_with_the_rows() {
    // regression: without the pid column the header
    // drew its titles from x = 0 and then wrote "Program" over them
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    for w in [22, 28, 30, 34, 36, 40, 60] {
        s.resize(w, 12);
        s.clear();
        super::super::panels::proc_box(&mut st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w, h: 12 }, false);
        let row = |y: usize| -> String { s.back[y * s.w..(y + 1) * s.w].iter().map(|c| if c.ch.is_ascii() { c.ch } else { '?' }).collect() };
        let (head, first) = (row(1), row(2));
        // fake_panels' first row: cpu 99.5, name sshd-session
        assert_eq!(head.find("Cpu%"), first.find("99.5"), "width {w}: {head:?} / {first:?}");
        assert!(head.find("Cpu%").is_some());
        assert_eq!(head.find("Program"), first.find("sshd-session"), "width {w}: {head:?} / {first:?}");
        assert!(head.find("Program").is_some());
    }
}

#[test]
fn btop_boxes_do_not_move_when_values_change() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    s.resize(160, 50);
    let mut first = vec![false; 160 * 50];
    for fr in 0..12 {
        for (i, v) in st.dir.vals.iter_mut().enumerate() {
            *v = if (i + fr) % 5 == 0 { crate::series::MISSING } else { (5 + (i * 13 + fr * 29) % 95) as i64 };
        }
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        for (i, c) in s.back.iter().enumerate() {
            let corner = c.ch == '╭' || c.ch == '╯';
            if fr == 0 {
                first[i] = corner;
            } else {
                assert_eq!(first[i], corner);
            }
        }
    }
}

#[test]
fn stacked_braille_graph_colours_cells_by_the_segment_with_most_dots() {
    let mut s = Screen::default();
    s.resize(4, 2);
    s.clear();
    let a = [10.0f32; 8];
    let b = [40.0f32; 8];
    let c = [50.0f32; 8];
    let inks = [Ink::rgb(1, 0, 0), Ink::rgb(2, 0, 0), Ink::rgb(3, 0, 0)];
    let r = Rect { x: 0, y: 0, w: 4, h: 2 };
    let g = Ctx::DEFAULT.reg(r);
    stacked_graph(&mut s, g, &[&BSrc::Zoom(&a), &BSrc::Zoom(&b), &BSrc::Zoom(&c)], &inks, 100.0);
    assert_eq!(s.clipped, 0);
    assert_eq!(s.back[4].st.fg, inks[1]);
    assert_eq!(s.back[0].st.fg, inks[2]);
    assert_eq!(s.back[0].ch, graph::cell(4, 4, graph::Dir::Up));

    let o = btheme::Opts { graph_symbol: graph::Symbol::Block, ..btheme::Opts::DEFAULT };
    let cx = Ctx { o: &o, ..Ctx::DEFAULT };
    s.clear();
    stacked_graph(&mut s, cx.reg(r), &[&BSrc::Zoom(&a), &BSrc::Zoom(&b), &BSrc::Zoom(&c)], &inks, 100.0);
    assert_eq!(s.back[0].ch, '█');
    assert_eq!(s.back[0].st.fg, inks[2]);
    assert_eq!(s.back[4].st.fg, inks[1]);

    let o = btheme::Opts { graph_symbol: graph::Symbol::Tty, ..btheme::Opts::DEFAULT };
    let cx = Ctx { o: &o, ..Ctx::DEFAULT };
    s.clear();
    stacked_graph(&mut s, cx.reg(r), &[&BSrc::Zoom(&a), &BSrc::Zoom(&b), &BSrc::Zoom(&c)], &inks, 100.0);
    assert_eq!(s.back[0].ch, '#');
    assert!(s.back.iter().all(|c| c.ch.is_ascii()));
}

pub(crate) fn screen_has(s: &Screen, needle: &str) -> bool {
    (0..s.h).any(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().contains(needle))
}

/// The Raspberry Pi's sensors (cpu_thermal temp1_input 36511,
/// V3D gpu_stats, rpi_volt in0_lcrit_alarm 0) as its daemon lists them: the
/// under-voltage row fits the narrowest box column with its whole label
/// (it used to read "Under-voltage (Pi fir 0").
#[test]
fn pi_under_voltage_reads_no_now_or_ago() {
    let cfg = Config::default();
    for (alarm, age, want) in [(false, None, "no"), (true, Some(0), "now"), (false, Some(720), "12m ago")] {
        let mut st = fake_state(&cfg, false);
        st.info.set(b"host=pi-shelf\nos=linux\ncpu=Cortex-A72\ncores=4\nboard=Raspberry Pi 4 Model B Rev 1.2\ngpu.v0=V3D\ngpu_series.v0=broadcom,v0.u,,,,\nboot=1700000000\nif.wlan0=wifi\nsensors=1\n");
        // the cpu box and the sensors box, as on a small terminal
        for b in [BOX_MEM, BOX_DISKS, BOX_NET, BOX_POWER, BOX_PROCS] {
            st.panel_show[b] = Some(false);
        }
        st.panel_show[BOX_SENSORS] = Some(true);
        let mut b = String::from("t=1000\n\n");
        crate::sensors::write_row(&mut b, "cpu", "cpu_thermal temp1", "C", Some(36.511), None);
        crate::sensors::write_row(&mut b, "gpu", "V3D busy", "%", Some(0.0), Some(100.0));
        crate::sensors::write_under_voltage(&mut b, alarm, age);
        st.pv.on_sensors(b.as_bytes());
        let mut s = Screen::default();
        for (w, h) in [(80, 24), (100, 30), (120, 40), (160, 50)] {
            s.resize(w, h);
            s.clear();
            st.draw(&mut s);
            let row = (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>()).find(|l| l.contains("Under-voltage"));
            let row = row.unwrap_or_else(|| panic!("no under-voltage row at {w}x{h}"));
            let after = row.split("Under-voltage").nth(1).unwrap();
            assert!(after.trim_start().starts_with(want), "{w}x{h}: {row:?}");
        }
    }
}

fn dummy_conn() -> Conn {
    let (a, _b) = LocalStream::pair().unwrap();
    Conn::new(Stream::Local(a))
}

#[test]
fn before_data_arrives_every_view_says_loading() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    s.resize(120, 40);
    st.have_data = false;
    for conning in [true, false] {
        st.connecting = conning;
        // waiting for the first frame on an open connection
        st.conn = if conning { None } else { Some(dummy_conn()) };
        st.connect_ns = sys::mono_ns();
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0);
        assert!(screen_has(&s, if conning { "connecting to local" } else { "loading…" }), "conning={conning}");
        assert!(!screen_has(&s, "n/a"));
        st.conn = None;
    }
    // after 10 s without data it says so
    st.conn = Some(dummy_conn());
    st.connecting = false;
    st.connect_ns = sys::mono_ns().saturating_sub(11_000_000_000);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "still waiting for data from local"));
}

/// Back on a cached host, its process list and sensors show at once
/// instead of "loading" until the next answers; another host never
/// shows them.
#[test]
fn host_switch_keeps_each_hosts_processes_and_sensors() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "nas".into(), addr: "/nonexistent".into(), ..Default::default() });
    st.loaded = Some(0);
    st.pv.on_procs(b"sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n");
    st.pv.on_sensors(b"t=1\n\nfans\tFan 1\trpm\t1200\t5000\n");
    assert!(st.pv.have_procs && st.pv.have_sensors);
    st.host_i = 1;
    assert!(st.switch_state().is_none());
    assert!(!st.pv.have_procs && st.pv.rows.is_empty() && st.pv.ents.is_empty());
    st.loaded = Some(1);
    st.host_i = 0;
    assert!(st.switch_state().is_some());
    assert!(st.pv.have_procs && st.pv.have_sensors);
    assert_eq!(st.pv.rows[0].pid, 7);
    assert_eq!(st.pv.ents.len(), 1);
    // and fresh answers are asked for at once
    assert_eq!((st.pv.p_req_ns, st.pv.s_req_ns), (0, 0));
}

#[test]
fn host_switch_a_b_a_never_shows_a_under_b() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "nas".into(), addr: "/nonexistent".into(), ..Default::default() });
    let mut s = Screen::default();
    s.resize(160, 50);
    st.loaded = Some(0);
    st.conn = Some(dummy_conn()); // connected, frames pending
    // the age is in wall-clock seconds: on a busy machine a second may
    // tick between saving A's snapshot and drawing it
    let cached_ago = |s: &Screen, t0: i64| (0..=sys::now() - t0).any(|a| screen_has(s, &format!("cached {a}s ago")));
    let t0 = sys::now();
    // A -> B: B's data is delayed (no frames delivered)
    st.host_i = 1;
    assert!(st.switch_state().is_none());
    s.clear();
    st.draw(&mut s);
    assert!(!screen_has(&s, "gpu-box"));
    assert!(!screen_has(&s, "Ryzen"));
    assert!(screen_has(&s, "loading…"));
    assert!(screen_has(&s, "nas"));
    // B -> A within the TTL: A's own snapshot, marked cached with age
    st.host_i = 0;
    assert!(st.switch_state().is_some());
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "gpu-box"));
    assert!(cached_ago(&s, t0));
    // a fresh live frame drops the label
    let mut b = Vec::new();
    b.extend_from_slice(&sys::now().to_le_bytes());
    b.extend_from_slice(&(st.dir.vals.len() as u16).to_le_bytes());
    for &v in &st.dir.vals {
        b.extend_from_slice(&(v as i32).to_le_bytes());
    }
    st.on_live(&b);
    s.clear();
    st.draw(&mut s);
    assert!(!screen_has(&s, "cached"));
}

#[test]
fn privacy_2_shows_the_tailnet_traffic_as_vpn() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    // add a tailnet interface beside eno1
    let mut names: Vec<String> = st.dir.names.clone();
    names.push("n.tailscale0.rx".into());
    names.push("n.tailscale0.tx".into());
    st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
    for (i, v) in st.dir.vals.iter_mut().enumerate() {
        *v = (10 + (i * 37) % 90) as i64;
    }
    let cur = st.info.as_str().to_owned();
    st.info.set(format!("{cur}if.tailscale0=tailscale\n").as_bytes());
    let mut s = Screen::default();
    s.resize(200, 55);
    for lvl in 0..3 {
        st.privacy = lvl;
        s.clear();
        st.draw(&mut s);
        assert_eq!(screen_has(&s, "tailscale"), lvl < 2, "{lvl}");
        assert_eq!(screen_has(&s, "vpn ▼"), lvl >= 2, "{lvl}");
    }
}

#[test]
fn privacy_modes_hide_names_then_hardware() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    for (w, h) in [(200, 55), (120, 40), (60, 40), (160, 12)] {
        s.resize(w, h);
        for lvl in 0..3 {
            st.privacy = lvl;
            s.clear();
            st.draw(&mut s);
            // the names are there to hide in the first place
            if lvl == 0 && w == 200 {
                assert!(screen_has(&s, "gpu-box") && screen_has(&s, "Ryzen"));
            }
            if lvl >= 1 {
                assert!(!screen_has(&s, "gpu-box") && !screen_has(&s, "192.168"), "{w}x{h} {lvl}");
            }
            if lvl >= 2 {
                for bad in ["Ryzen", "RTX", "models", "nvme"] {
                    assert!(!screen_has(&s, bad), "{bad} at {w}x{h}");
                }
            }
        }
    }
}

#[test]
fn dir_and_mode_helpers() {
    let mut d = Dir::default();
    d.set_all([("a", 1), ("b", 10)].into_iter());
    assert!(d.has("a") && !d.has("c"));
    assert_eq!(Mode::H1.name(), "1h");
}

#[test]
fn help_overlay_options_presets_disk_io_net_iface_temp_scale_and_base10() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    s.resize(160, 48);

    // 1. Open `?` help overlay and verify zero clipping
    assert!(st.on_keys(b"?"));
    assert!(st.overlay == Overlay::Help);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "help & options"));
    assert!(screen_has(&s, &format!("v{}", crate::sys::VERSION)), "the banner shows on a tall screen");
    // a phone-width column gets the compact banner, unclipped
    s.resize(40, 80);
    s.clear();
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "bedside") && screen_has(&s, "Graph symbol"), "the compact banner on a phone");
    s.resize(160, 48);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "Graph symbol") && screen_has(&s, "Theme") && screen_has(&s, "Sample rate"));

    // 2. Toggle Graph symbol -> block, Temp scale -> fahrenheit, Base-10 -> on
    assert!(st.on_keys(b" ")); // opt 0: graph_symbol -> block
    assert_eq!(st.look.opts().graph_symbol, graph::Symbol::Block);
    assert!(st.on_keys(b"jj ")); // opt 2: temp_scale -> fahrenheit
    assert_eq!(st.look.opts().temp_scale, btheme::TempScale::Fahrenheit);
    assert!(st.on_keys(b"j ")); // opt 3: base_10_sizes -> on
    assert!(st.look.opts().base_10_sizes);
    let o = st.look.opts();
    assert_eq!(&*super::super::fmt_temp(0.0, o.temp_scale), "32°F");
    assert_eq!(&*rate_str(1000.0, o.base_10_sizes), "1.00 kB/s");

    // 3. Presets inside `?`: preset 1 = CPU+Procs, preset 0 = default
    assert!(st.on_keys(b"1"));
    assert_eq!(st.panel_show[BOX_CPU], Some(true));
    assert_eq!(st.panel_show[BOX_MEM], Some(false));
    assert_eq!(st.panel_show[BOX_PROCS], Some(true));
    assert!(st.on_keys(b"0"));
    assert!(st.panel_show.iter().all(Option::is_none));

    // 4. Close overlay with '?'
    assert!(st.on_keys(b"?"));
    assert!(st.overlay != Overlay::Help);

    // 5. Disk I/O graph mode (`I`) and net interface cycling (`i`)
    assert!(st.on_keys(b"I"));
    assert!(st.disk_io_mode);
    assert!(st.on_keys(b"i"));
    assert!(st.net_iface.is_some());
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "°F"));

    // 6. disks_filter matching
    for (filter, label, mount, shown) in [
        ("", "root", "/", true),
        ("/ /home", "root", "/", true),
        ("/ /home/", "home", "/home", true),
        ("/ /home", "var", "/var", false),
        ("exclude=/boot", "boot", "/boot", false),
        ("exclude=/boot", "root", "/", true),
        // a label is the last part of the mount point
        ("/mnt/data", "data", "/mnt/data", true),
        ("data", "data", "/mnt/data", true),
        ("exclude=/mnt/data", "data", "/mnt/data", false),
        ("/data", "data", "/mnt/data", false),
        // an older daemon names no mount points
        ("/", "root", "", true),
    ] {
        assert_eq!(disks_filter_allows(filter, label, mount), shown, "{filter} on {label} at {mount}");
    }
    // a filesystem left out does not come back as its disk
    let mut st = fake_state(&cfg, false);
    let info = format!("{}fs.root=/\nfs.models=/srv/models\n", st.info.as_str());
    st.info.set(info.as_bytes());
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "models"));
    let to = btheme::TextOpts { disks_filter: "exclude=/srv/models".into(), ..Default::default() };
    st.look.apply_config_in::<String, String>(*st.look.opts(), to, &[], None);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "root") && !screen_has(&s, "models") && !screen_has(&s, "sda"));
}

/// Where `needle` starts on the screen (column, row).
fn screen_find(s: &Screen, needle: &str) -> Option<(usize, usize)> {
    (0..s.h).find_map(|y| {
        let row: Vec<char> = s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect();
        let n: Vec<char> = needle.chars().collect();
        row.windows(n.len()).position(|w| w == n.as_slice()).map(|x| (x, y))
    })
}

#[test]
fn a_dev_build_has_its_bar_on_top_and_clicks_still_land() {
    use crate::sys::Build;
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    s.resize(120, 40);
    st.draw(&mut s);
    let release_hits: Vec<(usize, usize)> = st.hits.items.iter().map(|h| (h.x, h.y)).collect();
    let top: String = s.back[..s.w].iter().map(|c| c.ch).collect();
    assert!(!top.contains("DEV"), "a release has no bar");
    let build_t = crate::sys::now() - (12 * 60 + 30);
    st.build = Build { version: "0.3.0", dev: true, label: "main", bar: "main - 5abd27b", time: Some(build_t) };
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let top: String = s.back[..s.w].iter().map(|c| c.ch).collect();
    let want_dt = crate::sys::fmt_local(build_t);
    assert!(top.starts_with(&format!(" DEV  main - 5abd27b · {want_dt} (12m ago)")), "{top:?}");
    let amber = s.back[0].st.bg;
    assert!(s.back[..s.w].iter().all(|c| c.st.bg == amber), "the whole row is the bar");
    // the view sits a row lower, and so do its click targets
    let dev_hits: Vec<(usize, usize)> = st.hits.items.iter().map(|h| (h.x, h.y)).collect();
    assert!(!dev_hits.is_empty() && dev_hits.iter().all(|&(_, y)| y >= 1));
    assert!(dev_hits.iter().any(|&(x, y)| release_hits.contains(&(x, y - 1))), "targets moved down with the view");
    // too short a window keeps every row for the view
    s.resize(120, 5);
    st.draw(&mut s);
    let top: String = s.back[..s.w].iter().map(|c| c.ch).collect();
    assert!(!top.contains("DEV"));
}

/// What the views without boxes and the touch dock show is masked too.
#[test]
fn the_ticker_and_the_touch_dock_mask_what_privacy_hides() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    for (w, h) in [(120, 5), (44, 42)] {
        s.resize(w, h);
        for privacy in [0, 1] {
            st.privacy = privacy;
            st.status = "failed: /home/u/zq".into();
            s.clear();
            st.draw(&mut s);
            assert_eq!(screen_has(&s, "/home/u"), privacy == 0, "{w}x{h} at privacy {privacy}");
        }
    }
    st.status.clear();
    st.net_iface = Some("eno1".into());
    st.overlay = Overlay::Menu;
    for (privacy, shown) in [(1, true), (2, false)] {
        st.privacy = privacy;
        s.resize(60, 80);
        s.clear();
        st.draw(&mut s);
        assert_eq!(screen_has(&s, "eno1"), shown, "privacy {privacy}");
        assert!(screen_has(&s, "NET IFACE"));
    }
}

/// The dock's middle tile keeps its name down to 16 columns.
#[test]
fn the_touch_dock_names_the_menu_at_every_width() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    for w in 16..64 {
        s.resize(w, 30);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert!(screen_has(&s, "MENU") && s.clipped == 0, "{w} columns:\n{}", screen_lines(&s).join("\n"));
    }
}

/// More GPUs than the TUI shows: the title counts the others.
#[test]
fn gpus_beyond_the_shown_ones_are_counted() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    s.resize(160, 50);
    let base = st.info.as_str().to_string();
    for (n, want) in [(4, ""), (5, "+1 GPU"), (8, "+4 GPUs")] {
        let more: String = (1..n).map(|i| format!("gpu.g{i}=RTX 3090\n")).collect();
        st.info.set(format!("{base}{more}").as_bytes());
        for gpu_box in [false, true] {
            st.panel_show[BOX_GPU] = Some(gpu_box);
            s.clear();
            st.draw(&mut s);
            let has = (1..9).any(|i| screen_has(&s, &format!("+{i} GPU")));
            assert!(has != want.is_empty() && screen_has(&s, want), "{n} GPUs, box {gpu_box}");
        }
    }
}

#[test]
fn help_banner_marks_a_dev_build_and_its_branch() {
    use crate::sys::Build;
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut s = Screen::default();
    assert!(st.on_keys(b"?"));
    let release = Build { version: "0.3.0", dev: false, label: "", bar: "", time: None };
    let dev = Build { version: "0.3.0", dev: true, label: "fix/dev-marker", bar: "bar-text", time: None };
    for (w, h) in [(160, 48), (120, 40), (40, 80), (56, 70)] {
        s.resize(w, h);
        // a release: the version alone, nothing under it
        st.build = release;
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "{w}x{h}");
        let (x, y) = screen_find(&s, "v0.3.0").unwrap_or_else(|| panic!("no version at {w}x{h}"));
        assert!(!screen_has(&s, "v0.3.0dev") && !screen_has(&s, "fix/dev"), "{w}x{h}");
        let release_at = (x, y);
        // a dev build: `dev` in the highlight colour (the `?` of the title),
        // the branch dimmed on the row under it, the lists still whole
        st.build = dev;
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "{w}x{h}");
        assert!(screen_has(&s, "Graph symbol") && screen_has(&s, "Follow btop"), "every option at {w}x{h}");
        let (x, y) = screen_find(&s, "v0.3.0dev").unwrap_or_else(|| panic!("no dev version at {w}x{h}"));
        let (qx, qy) = screen_find(&s, "? help & options").unwrap();
        let hi = s.back[qy * s.w + qx].st;
        for i in 6..9 {
            let c = s.back[y * s.w + x + i].st;
            assert!(c.fg == hi.fg && c.bold, "`dev` highlighted at {w}x{h}");
        }
        assert_ne!(s.back[y * s.w + x].st.fg, hi.fg, "the version itself is not");
        let (lx, ly) = screen_find(&s, "fix/dev-marker").unwrap_or_else(|| panic!("no label at {w}x{h}"));
        assert_eq!(ly, y + 1, "the label is just under the version at {w}x{h}");
        assert!(s.back[ly * s.w + lx].st.dim);
        if w >= 120 {
            // the wide banner: right-aligned under the version, which moved
            // left by the marker's width
            assert_eq!(lx + "fix/dev-marker".len(), x + "v0.3.0dev".len());
            // (its row moves: the dev bar holds the top row and the modal
            // centres in what is left)
            assert_eq!(x + 3, release_at.0);
        } else {
            assert_eq!(lx, x, "the compact banner: left-aligned text");
        }
    }
    // a long branch is cut to fit, with an ellipsis
    st.build = Build { version: "0.3.0", dev: true, label: "a-very-long-branch-name-for-a-phone", bar: "", time: None };
    s.resize(40, 80);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "a-very-long-bra…"));
}

#[cfg(feature = "net")]
#[test]
fn mobile_bare_layout_and_keyboard_free_tap_targets() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "nas".into(), addr: "/nonexistent".into(), ..Default::default() });
    let mut s = Screen::default();
    for (w, h) in [(45, 49), (49, 45)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "{w}x{h}");
        // Borderless bare mode: top rule starts with '─', no side '│'
        assert_eq!(s.back[0].ch, '─', "{w}x{h}");
        assert_ne!(s.back[w].ch, '│', "{w}x{h}");
        // 3-row bottom dock exposes FLEET, MENU, and NEXT host tap zones
        let menu_hit = st.hits.items.iter().find(|t| t.act == Act::TouchMenu).expect("TouchMenu hit");
        assert!(menu_hit.w >= 15 && menu_hit.h == 3, "{w}x{h} {menu_hit:?}");
        assert!(st.hits.has(Act::Key(b'f')) && st.hits.has(Act::Key(b'\t')));
    }
    // Tap MENU -> full-screen big-button touch deck (zero clipping)
    assert!(st.act(Act::TouchMenu));
    assert!(st.overlay == Overlay::Menu);
    s.resize(45, 49);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "FLEET VIEW") && screen_has(&s, "CLOSE"));
    assert!(!screen_has(&s, "ALL OPTIONS"));
    let fleet_hit = st.hits.items.iter().find(|t| t.act == Act::MenuDo(b'f')).expect("fleet tile");
    assert!(fleet_hit.w >= 18 && fleet_hit.h >= 3, "{fleet_hit:?}");
    assert!(st.hits.has(Act::HelpOpt(0)) && st.hits.has(Act::HelpOpt(6)) && st.hits.has(Act::Quit));
    // Tap GRAPH STYLE inside touch menu -> auto-persists to config.toml!
    let dir = crate::store::TmpDir::new("tui-save");
    let cfg_file = dir.0.join("config.toml");
    std::fs::write(&cfg_file, "interval = 2\n").unwrap();
    st.persist_cfg = Some(cfg_file.clone());
    assert!(st.act(Act::HelpOpt(0)));
    assert_eq!(st.look.opts().graph_symbol, graph::Symbol::Block);
    let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
    assert_eq!(crate::tui::btheme::opts_from_entries(&loaded.btop_entries).0.graph_symbol, graph::Symbol::Block);
    assert_eq!(loaded.interval, 2);
    // Tap THEME -> next built-in palette, applied live and saved by name
    assert!(st.hits.has(Act::HelpOpt(12)));
    assert!(st.act(Act::HelpOpt(12)));
    assert_eq!(st.look.theme_name(), "dark");
    assert_eq!(st.look.theme().main_bg, btheme::DARK_THEME.main_bg);
    let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
    assert_eq!(btheme::resolve_theme(&loaded.theme_entries), btheme::DARK_THEME);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    // Tap FLEET VIEW -> closes menu and opens fleet view
    assert!(st.act(Act::MenuDo(b'f')));
    assert!(st.overlay != Overlay::Menu && st.view == View::Fleet);
    // Short phone viewport when on-screen keyboard pops up (45x20, 49x22):
    // stays Narrow with dock, and menu scrolls smoothly to reach all tiles!
    st.view = View::Host;
    st.overlay = Overlay::Menu;
    st.menu_scroll = 0;
    s.resize(45, 20);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(st.menu_vmax > 0);
    // Scroll down to bottom via swipe/wheel/PageDown nav
    while st.menu_scroll < st.menu_vmax {
        assert!(st.act(Act::Nav(super::super::Nav::PageDown)));
    }
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "PANELS") && st.hits.has(Act::HelpPanel(BOX_PROCS)));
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

#[test]
fn every_enabled_panel_is_laid_out_and_only_tiny_sizes_get_the_ticker() {
    let all_on = Opts { has_gpu: true, has_power: true, procs: true, sensors: true, show: [None, None, None, None, None, None, None, Some(true)] };
    let few = Opts {
        has_power: true,
        procs: true,
        sensors: true,
        show: [Some(true), Some(false), Some(true), Some(false), None, Some(true), None, None],
        ..Opts::default()
    };
    for (w, h) in POLICY_SIZES {
        let tiny = h <= TICKER_MAX_ROWS || w < BOX_MIN_W;
        assert_eq!(kind_of(w, h) == Kind::Ticker, tiny, "{w}x{h}");
        for o in [all_on, few, Opts::default()] {
            let p = plan_with(w, h, o);
            assert_eq!(p.kind == Kind::Ticker, tiny, "{w}x{h}");
            if tiny {
                continue;
            }
            let vis = o.visible();
            for (i, r) in p.boxes() {
                // on: laid out, at least a border and a row; off: absent
                assert_eq!(r.h > 0 && r.w > 0, vis[i], "{w}x{h} box {} {o:?}", i + 1);
                if vis[i] {
                    assert!(r.h >= 3 && r.w >= 4 && r.y + r.h <= p.page_h, "{w}x{h} box {} {r:?}", i + 1);
                }
            }
            // the process list keeps a header and 3 rows or more
            if vis[BOX_PROCS] {
                assert!(p.procs.h >= 6, "{w}x{h} procs {:?}", p.procs);
            }
            assert!(p.page_h >= p.footer_y && p.footer_y <= h, "{w}x{h}");
            // a page that scrolls always has a footer row for its counts
            if p.page_h > p.footer_y {
                assert!(p.footer_y < h, "{w}x{h}");
            }
        }
    }
    // short and wide: the boxes that do not fit beside each other wrap to
    // more rows (they used to be dropped)
    let p = plan_with(80, 20, all_on);
    assert_eq!(p.kind, Kind::Strip);
    assert!(p.page_h > p.footer_y && p.procs.h > 0 && p.sensors.h > 0 && p.gpu.h > 0);
    // 100x23: two rows share the height without scrolling
    let p = plan_with(100, 23, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() });
    assert_eq!((p.kind, p.page_h), (Kind::Strip, p.footer_y));
    // narrow and short (40x10): a stacked page, not one lone box
    let p = plan_with(40, 10, all_on);
    assert_eq!(p.kind, Kind::Narrow);
    assert!(p.page_h > p.footer_y);
    // medium terminals show the process and sensors boxes by default
    let p = plan_with(120, 40, Opts { has_power: true, procs: true, sensors: true, ..Opts::default() });
    assert!(p.procs.h > 0 && p.sensors.h > 0);
}

/// Every box title met while scrolling the host page from top to bottom.
fn titles_seen(st: &mut State, s: &mut Screen) -> Vec<&'static str> {
    const TITLES: [&str; 8] = ["¹cpu", "²mem", "³disks", "⁴net", "⁵power", "⁶proc", "⁷sensors", "⁸gpu"];
    let mut seen = Vec::new();
    st.vscroll = 0;
    loop {
        s.clear();
        s.clipped = 0;
        st.draw(s);
        assert_eq!(s.clipped, 0, "{}x{} scroll {}", s.w, s.h, st.vscroll);
        for t in TITLES {
            if screen_has(s, t) && !seen.contains(&t) {
                seen.push(t);
            }
        }
        if st.vscroll >= st.vmax {
            break;
        }
        st.vscroll += 1;
    }
    seen
}

#[test]
fn every_enabled_panel_is_drawn_scrolled_or_not() {
    let cfg = Config::default();
    for mac in [false, true] {
        let mut st = fake_state(&cfg, mac);
        fake_panels(&mut st);
        st.panel_show[BOX_GPU] = Some(true);
        let mut s = Screen::default();
        for (w, h) in POLICY_SIZES {
            s.resize(w, h);
            let seen = titles_seen(&mut st, &mut s);
            let tiny = h <= TICKER_MAX_ROWS || w < BOX_MIN_W;
            if tiny {
                // the ticker: unboxed lines with their %, no box titles
                if h >= 3 {
                    let ram = (0..w).map(|x| s.back[2 * w + x].ch).collect::<String>();
                    assert!(ram.starts_with("RAM") && ram.contains('%'), "{w}x{h} {ram:?}");
                }
                assert!(seen.is_empty(), "{w}x{h} {seen:?}");
                assert_eq!(st.vmax, 0);
                continue;
            }
            // power: the fake host has package power; all 8 boxes are on
            assert_eq!(seen.len(), 8, "{w}x{h} mac={mac} saw {seen:?}");
        }
        // a box turned off stays off at every size
        st.panel_show[BOX_SENSORS] = Some(false);
        for (w, h) in [(80, 24), (200, 60), (60, 20)] {
            s.resize(w, h);
            let seen = titles_seen(&mut st, &mut s);
            assert!(!seen.contains(&"⁷sensors") && seen.len() == 7, "{w}x{h} {seen:?}");
        }
    }
}

#[test]
fn a_page_taller_than_the_window_scrolls_by_keys_and_wheel() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    // 80x24: a stacked page; the process box is below the window at first
    s.resize(80, 24);
    st.draw(&mut s);
    assert!(st.vmax > 0 && st.vscroll == 0);
    assert!(!st.procs_on_screen);
    // the footer says how much is below, and draws a thumb in its dedicated
    // rightmost column without overwriting the box's right border or corners
    let foot = (0..80).map(|x| s.back[23 * 80 + x].ch).collect::<String>();
    assert!(foot.contains(&format!("▼ {} rows", st.vmax)) && foot.contains("panels"), "{foot}");
    assert_eq!(s.back[79].ch, '┃');
    assert_eq!(s.back[78].ch, '╮');
    assert_eq!(s.back[80 + 78].ch, '│');
    // PgDn: the page moves a window less a row
    assert!(st.on_keys(b"\x1b[6~"));
    assert_eq!(st.vscroll, 22);
    // End / Home: the bottom and the top of the page
    assert!(st.on_keys(b"\x1b[F"));
    assert_eq!(st.vscroll, st.vmax);
    st.draw(&mut s);
    let foot = (0..80).map(|x| s.back[23 * 80 + x].ch).collect::<String>();
    assert!(foot.contains(&format!("▲ {} rows", st.vmax)) && !foot.contains('▼'), "{foot}");
    assert!(st.on_keys(b"\x1b[H"));
    assert_eq!(st.vscroll, 0);
    st.draw(&mut s);
    // ↓ with the process list off screen moves the page; shift-↓ always does
    assert!(st.on_keys(b"\x1b[B"));
    assert_eq!(st.vscroll, 1);
    assert!(st.on_keys(b"\x1b[1;2B"));
    assert_eq!(st.vscroll, 2);
    st.draw(&mut s);
    // the wheel over the CPU box (column 10, row 5) scrolls the page
    let before = st.vscroll;
    assert!(st.on_keys(b"\x1b[<65;10;5M"));
    assert_eq!(st.vscroll, before + crate::tui::input::WHEEL_LINES);
    assert!(st.on_keys(b"\x1b[<64;10;5M"));
    assert_eq!(st.vscroll, before);
    // with the process list on screen, ↓ and the wheel over it move the
    // list, not the page (the existing bindings are kept)
    st.vscroll = st.vmax;
    st.draw(&mut s);
    assert!(st.procs_on_screen);
    let hit = st.hits.items.iter().find(|t| t.act == Act::Procs).copied().expect("process box on screen");
    let (top, pscroll) = (st.vscroll, st.pv.scroll);
    let wheel = format!("\x1b[<65;{};{}M", hit.x + 3, hit.y + 3);
    assert!(st.on_keys(wheel.as_bytes()));
    assert_eq!(st.vscroll, top);
    assert!(st.pv.scroll > pscroll);
    // a strip (80x20) and a short grid (100x12 strip, 150x24 grid) scroll too
    for (w, h) in [(80, 20), (100, 12)] {
        s.resize(w, h);
        st.vscroll = 0;
        st.draw(&mut s);
        assert!(st.vmax > 0, "{w}x{h}");
        assert!(st.on_keys(b"\x1b[6~"), "{w}x{h}");
        assert!(st.vscroll > 0, "{w}x{h}");
    }
    // a window the page fits: nothing to scroll, no thumb
    s.resize(200, 60);
    st.vscroll = 0;
    st.draw(&mut s);
    assert_eq!(st.vmax, 0);
    assert!(!st.on_keys(b"\x1b[1;2B"));
}

#[test]
fn battery_only_host_renders_power_graph_box_on_battery_and_ac() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.build = crate::sys::Build { dev: false, label: "", bar: "", ..crate::sys::BUILD };
    st.prefill_ns = 100_000_000;
    st.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() });
    st.dir.set_all(
        [("cpu", 1), ("mem.total", 1), ("mem.used", 1), ("mem.avail", 1), ("q0.u", 1), ("q0.t", 1), ("batt.w", 10), ("batt", 1), ("ac", 1), ("batt.min", 1)]
            .into_iter(),
    );
    st.dir.vals = vec![12, 16000, 4000, 12000, 5, 35, -68, 95, 0, 600];
    st.info.set(
        b"host=lin-zenbook\nos=linux\ncpu=Qualcomm Oryon-2\ncores=18\ngpu.q0=Qualcomm Adreno\nboot=1700000000\nprice_per_kwh=0.55\ncurrency=$\nbaseline_watts=30\npsu_efficiency=0.9\n",
    );
    st.tracks.sync(&st.dir.names);
    for _ in 0..120 {
        st.h_watts.push(Some(6.8));
    }
    st.have_data = true;
    st.hist_upto = Some(sys::now());
    assert!(st.has_power());

    let mut s = Screen::default();
    s.resize(160, 44);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let out = screen_lines(&s).join("\n");
    assert!(out.contains("⁵power"), "power box missing:\n{out}");
    assert!(out.contains("6.8W total · battery"), "battery total missing:\n{out}");
    assert!(out.contains("at 6.8W") && !out.contains("wall est."), "cost line should not add desktop baseline:\n{out}");
    assert!(st.graphs.items.iter().any(|z| z.kind == GraphKind::Power), "power graph zone missing");

    // On AC charging without calibration: shows +24W in the corner, "+24W · charging" + Charge bar.
    st.dir.vals[6] = 245; // +24.5W charging
    st.dir.vals[8] = 1; // ac=1
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let out_ac = screen_lines(&s).join("\n");
    assert!(out_ac.contains("↯+24W") && out_ac.contains("+24W · charging") && out_ac.contains("Charge"), "AC charging view:\n{out_ac}");

    // On AC with self-calibrated power_est in INFO: shows ≈ estimated watts in corner & power box + Charge bar.
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}power_est=4.5,40.0\n").as_bytes());
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let out_est = screen_lines(&s).join("\n");
    // cpu=12% -> 4.5 + 40*0.12 = 9.3W
    assert!(out_est.contains("↯≈9.3W") && out_est.contains("≈9.3W total · est. from battery") && out_est.contains("Charge"), "AC estimated view:\n{out_est}");
}

#[test]
fn heterogeneous_cores_label_e_p_s_and_summarize_clusters() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.build = crate::sys::Build { dev: false, label: "", bar: "", ..crate::sys::BUILD };
    st.prefill_ns = 100_000_000;
    st.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() });
    let mut names: Vec<String> = ["cpu", "cpu.e", "cpu.p", "cpu.s", "mem.total", "mem.used", "mem.avail"].into_iter().map(String::from).collect();
    names.extend((0..10).map(|i| format!("c.{i}")));
    st.dir.set_all(names.iter().map(|n| (n.as_str(), 1)));
    // cpu=25, E=12, P=30, S=75, mem=16G/4G/12G, c.0..9 (c.8 = S0 is busiest at 80%)
    st.dir.vals = vec![25, 12, 30, 75, 16000, 4000, 12000, 10, 14, 11, 13, 25, 35, 28, 32, 80, 70];
    st.info.set(b"host=tri\nos=linux\ncpu=TriCluster\ncores=10\ncores.types=EEEEPPPPSS\nboot=1700000000\n");
    st.tracks.sync(&st.dir.names);
    st.have_data = true;
    st.hist_upto = Some(sys::now());

    // Per-core labels: E0..E3, P4..P7, S8..S9.
    let got: Vec<String> = (0..10).map(|i| cpu::core_label(&st, i).to_string()).collect();
    assert_eq!(got, ["E0", "E1", "E2", "E3", "P4", "P5", "P6", "P7", "S8", "S9"]);

    let mut s = Screen::default();
    s.resize(160, 40);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let out = screen_lines(&s).join("\n");
    assert!(out.contains("E0") && out.contains("P4") && out.contains("S8") && out.contains("S9"), "missing E/P/S labels:\n{out}");
    assert!(out.contains("E 12% S 75% P 30% · max S8 80%"), "missing E/P/S summary:\n{out}");

    // Narrow compact view draws both E|P and P|S cluster breaks with tier tags.
    s.resize(80, 40);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let narrow = screen_lines(&s).join("\n");
    assert!(narrow.contains("E 10 14 11 13 │ P 25 35 28 32 │ S 80 70"), "missing dual cluster breaks:\n{narrow}");

    // Non-contiguous cores.types (P-first Intel hybrid): P0..P3 then E4..E7.
    st.info.set(b"host=intel\nos=linux\ncpu=Hybrid\ncores=8\ncores.types=PPPPEEEE\nboot=1700000000\n");
    let intel: Vec<String> = (0..8).map(|i| cpu::core_label(&st, i).to_string()).collect();
    assert_eq!(intel, ["P0", "P1", "P2", "P3", "E4", "E5", "E6", "E7"]);
}

#[test]
fn panel_choices_are_saved_as_panels_in_btop_and_read_back() {
    use crate::tui::btheme;
    assert_eq!(btheme::panels_str(&[None; BOX_COUNT]), None);
    let mut show = [None; BOX_COUNT];
    show[BOX_PROCS] = Some(false);
    show[BOX_GPU] = Some(true);
    let v = btheme::panels_str(&show).expect("not the default");
    assert_eq!(v, "cpu mem disks net power sensors gpu");
    let back = btheme::panels_of(&v);
    assert_eq!(back[BOX_PROCS], Some(false));
    assert_eq!(back[BOX_GPU], Some(true));
    assert_eq!(back[BOX_CPU], Some(true));
    assert_eq!(btheme::panels_of("cpu, procs")[BOX_PROCS], Some(true));
    // a key press writes it to the config file the TUI loaded
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();
    s.resize(120, 40);
    st.draw(&mut s);
    let dir = crate::store::TmpDir::new("tui-panels");
    let cfg_file = dir.0.join("config.toml");
    std::fs::write(&cfg_file, "interval = 2\n").unwrap();
    st.persist_cfg = Some(cfg_file.clone());
    assert!(st.on_keys(b"7"));
    assert_eq!(st.look.opts().panels[BOX_SENSORS], Some(false));
    let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
    let o = btheme::opts_from_entries(&loaded.btop_entries).0;
    assert_eq!(o.panels[BOX_SENSORS], Some(false));
    assert_eq!(o.panels[BOX_PROCS], Some(true));
    // a new TUI with that config starts with sensors off
    let mut st2 = fake_state(&cfg, false);
    st2.look.update_opts(|x| x.panels = o.panels);
    st2.sync_btop_opts();
    assert_eq!(st2.panel_show[BOX_SENSORS], Some(false));
    // `0` in `?` (show defaults) removes the key again
    st.overlay = Overlay::Help;
    assert!(st.on_keys(b"0"));
    let loaded = crate::config::load(Some(cfg_file.to_str().unwrap())).unwrap();
    assert!(!loaded.btop_entries.iter().any(|(k, _)| k == "panels"), "{:?}", loaded.btop_entries);
}

/// Add series with their values (`scale` as the daemon's directory has it).
fn with_series(st: &mut State, extra: &[(&str, f64, u32)]) {
    let mut list: Vec<(String, u32)> = st.dir.names.iter().cloned().zip(st.dir.scales.iter().copied()).collect();
    let old: Vec<i64> = st.dir.vals.clone();
    for (n, _, sc) in extra {
        if !list.iter().any(|(x, _)| x == n) {
            list.push((n.to_string(), *sc));
        }
    }
    st.dir.set_all(list.iter().map(|(n, sc)| (n.as_str(), *sc)));
    st.dir.vals[..old.len()].copy_from_slice(&old);
    for (n, v, sc) in extra {
        let i = st.dir.names.iter().position(|x| x == n).unwrap();
        st.dir.scales[i] = (*sc).max(1);
        st.dir.vals[i] = (v * *sc as f64).round() as i64;
    }
    st.tracks.sync(&st.dir.names);
    for _ in 0..50 {
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }
}

/// The values gpu-box's daemon reported (`bedside export --since 2m --csv`,
/// its last row): a 12-thread Linux host busy with niced work, with PSI,
/// zram and swap.
const GPU_BOX: &[(&str, f64, u32)] = &[
    ("cpu", 89.7, 10),
    ("cpu.usr", 5.0, 1),
    ("cpu.sys", 22.0, 1),
    ("cpu.iow", 1.0, 1),
    ("cpu.nice", 63.0, 1),
    ("load1", 64.04, 100),
    ("load5", 40.38, 100),
    ("load15", 23.02, 100),
    ("procs.run", 45.0, 1),
    ("procs.blk", 1.0, 1),
    ("psi.cpu", 76.0, 1),
    ("psi.cpu.f", 0.0, 1),
    ("psi.mem", 3.0, 1),
    ("psi.mem.f", 3.0, 1),
    ("psi.io", 4.0, 1),
    ("psi.io.f", 0.0, 1),
    ("stall.cpu", 758.0, 1),
    ("stall.cpu.f", 0.0, 1),
    ("stall.mem", 32.0, 1),
    ("stall.mem.f", 31.0, 1),
    ("stall.io", 38.0, 1),
    ("stall.io.f", 4.0, 1),
    ("mem.total", 64233.0, 1),
    ("mem.avail", 36547.0, 1),
    ("mem.used", 27686.0, 1),
    ("mem.cache", 37776.0, 1),
    ("mem.free", 2651.0, 1),
    ("mem.wired", 1032.0, 1),
    ("mem.app", 25999.0, 1),
    ("swap.used", 1539.0, 1),
    ("swap.total", 72431.0, 1),
    ("swap.in", 0.0, 1),
    ("swap.out", 0.0, 1),
    ("majflt", 1.0, 1),
    ("zram.orig", 1339.0, 1),
    ("zram.mem", 654.0, 1),
];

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

fn rows_of(s: &Screen) -> Vec<String> {
    (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().trim_end().to_string()).collect()
}

#[test]
fn pressure_nice_and_paging_show_on_linux_and_fit_every_size() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    with_series(&mut st, GPU_BOX);
    let mut s = Screen::default();
    for (w, h) in [(200, 50), (160, 50), (120, 40), (100, 30), (80, 24), (60, 40), (40, 30), (30, 12), (200, 10)] {
        s.resize(w, h);
        st.vscroll = 0;
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped writes at {w}x{h}");
        if std::env::var_os("BEDSIDE_TEST_DUMP").is_some() {
            eprintln!("--- gpu-box {w}x{h}\n{}", rows_of(&s).join("\n"));
        }
    }
    s.resize(200, 50);
    s.clear();
    st.draw(&mut s);
    for want in [
        "pressure  cpu 76%  mem 3%  io 4%  stall cpu 758ms/s",
        "usr 5%  sys 22%  nice 63%  iow 1%",
        "Load avg: 64.04 40.38 23.02  run 45 blk 1",
        "swap in 0/s out 0/s  faults 1/s",
        // what does not fit wraps onto a second row in a tall box
        "│zram 654M (1.3G, 2.0×)",
        "swap ──",
    ] {
        assert!(screen_has(&s, want), "{want}\n{}", rows_of(&s).join("\n"));
    }
    // 80x24: the core panel has no room to spare, the extras go first
    s.resize(80, 24);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "Load avg: 64.04"), "{}", rows_of(&s).join("\n"));
}

#[test]
fn a_host_without_psi_has_no_pressure_line_and_shows_its_compressor() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    with_series(&mut st, MAC);
    let mut s = Screen::default();
    for (w, h) in [(200, 50), (120, 40), (80, 24), (60, 40), (40, 30)] {
        s.resize(w, h);
        st.vscroll = 0;
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped writes at {w}x{h}");
        assert!(!screen_has(&s, "pressure  cpu"), "no PSI: no pressure line at {w}x{h}");
        assert!(!screen_has(&s, "iow"), "no iowait on macOS");
    }
    s.resize(200, 50);
    s.clear();
    st.draw(&mut s);
    let all = rows_of(&s).join("\n");
    assert!(screen_has(&s, "usr 22%  sys 12%  nice 0%"), "{all}");
    assert!(screen_has(&s, "swap in 0/s out 0/s  faults 2.1k/s"), "{all}");
    assert!(screen_has(&s, "comp 7.8G (16.3G, 2.1×)  dcmp 12k/s"), "{all}");
    // a Linux host whose kernel has PSI off registers psi.* with no value
    let mut st = fake_state(&cfg, false);
    with_series(&mut st, &[("psi.cpu", 0.0, 1), ("psi.mem", 0.0, 1), ("psi.io", 0.0, 1)]);
    for k in ["psi.cpu", "psi.mem", "psi.io"] {
        let i = st.dir.names.iter().position(|x| x == k).unwrap();
        st.dir.vals[i] = crate::series::MISSING;
    }
    assert!(!has_psi(&st) && pressure_parts(&st, &Ctx::DEFAULT).is_empty());
}

#[test]
fn line_parts_drop_from_the_right_and_rates_stay_short() {
    assert_eq!(
        [0.0, 0.5, 7.0, 37.0, 999.0, 1234.0, 48_000.0, 3_100_000.0].map(|v| rate_n(v).to_string()),
        ["0", "0.5", "7", "37", "999", "1.2k", "48k", "3.1M"]
    );
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    with_series(&mut st, GPU_BOX);
    let parts = pressure_parts(&st, &Ctx::DEFAULT);
    let mut s = Screen::default();
    s.resize(40, 1);
    let r = Rect { x: 0, y: 0, w: 40, h: 1 };
    let n = draw_parts(&mut s, Ctx::DEFAULT.reg(r), &parts, 2, false);
    assert_eq!(n, 4, "pressure, cpu, mem, io fit 40 columns");
    assert_eq!(rows_of(&s)[0], "pressure  cpu 76%  mem 3%  io 4%");
    // wide: the largest stall and the "full" shares that are not zero
    s.resize(100, 1);
    s.clear();
    let r = Rect { x: 0, y: 0, w: 100, h: 1 };
    assert_eq!(draw_parts(&mut s, Ctx::DEFAULT.reg(r), &parts, 2, true), parts.len());
    assert_eq!(rows_of(&s)[0].trim_start(), "pressure  cpu 76%  mem 3%  io 4%  stall cpu 758ms/s  full mem 3%");
    // the CPU time split names nice and irq and both are graph choices too
    assert_eq!(btheme::CpuStat::parse("nice"), Some(btheme::CpuStat::Nice));
    assert_eq!(btheme::CpuStat::System.next(), btheme::CpuStat::Nice);
    assert_eq!(btheme::CpuStat::Iowait.next(), btheme::CpuStat::Irq);
    assert_eq!(btheme::CpuStat::Irq.next(), btheme::CpuStat::Total);
    assert_eq!(btheme::CpuStat::parse("irq"), Some(btheme::CpuStat::Irq));
    assert_eq!(btheme::CpuStat::parse("dpc"), Some(btheme::CpuStat::Irq));
    assert_eq!(btheme::CpuLower::parse("nice"), Some(btheme::CpuLower::Nice));
    assert_eq!(btheme::CpuLower::parse("irq"), Some(btheme::CpuLower::Irq));
    assert_eq!(btheme::CpuLower::Iowait.next(), btheme::CpuLower::Irq);
    assert_eq!(btheme::CpuLower::Irq.next(), btheme::CpuLower::Auto);
    let mut irq_st = fake_state(&cfg, false);
    with_series(&mut irq_st, &[("cpu.usr", 15.0, 1), ("cpu.sys", 5.0, 1), ("cpu.irq", 2.0, 10)]);
    let sp: Vec<String> = super::cpu::split_parts(&irq_st, &Ctx::DEFAULT).into_iter().map(|(t, _)| t.to_string()).collect();
    assert!(sp.iter().any(|p| p == "irq 2%"), "expected irq in split_parts: {sp:?}");
}

/// The screen's rows as text.
fn screen_lines(s: &Screen) -> Vec<String> {
    (0..s.h).map(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect()).collect()
}

/// The row that has `needle`, and the column of the needle's first char.
fn find(s: &Screen, needle: &str) -> Option<(String, usize)> {
    screen_lines(s).into_iter().find_map(|l| l.find(needle).map(|b| (l.clone(), l[..b].chars().count())))
}

#[test]
fn short_gpu_names_drop_vendor_words() {
    for (name, want) in [
        ("NVIDIA GeForce RTX 3090", "RTX 3090"),
        ("RTX 3090", "RTX 3090"),
        ("Apple M1 Pro GPU", "M1 Pro GPU"),
        ("AMD Radeon RX 7900 XTX", "RX 7900 XTX"),
        ("Intel(R) UHD Graphics 630", "UHD Graphics 630"),
        ("Radeon (integrated)", "Radeon (integrated)"),
        ("Radeon", "Radeon"),
        ("NVIDIA ", "NVIDIA"),
        ("V3D", "V3D"),
    ] {
        assert_eq!(super::super::short_gpu_name(name), want, "{name}");
    }
}

#[test]
fn an_apple_gpu_is_named_on_the_cpu_graph_and_its_row() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    let mut s = Screen::default();
    s.resize(200, 50);
    st.draw(&mut s);
    assert!(screen_has(&s, "total ▲▼ Apple M1 Pro GPU"), "{:#?}", screen_lines(&s));
    assert!(!screen_has(&s, "gpu-totals"));
    let (row, _) = find(&s, "GPU ■").unwrap();
    assert!(row.contains("│Apple M1 Pro GPU ■"), "{row}");
    // narrow: the divider and the row still name it
    s.resize(80, 24);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "▲▼ Apple M1 Pro GPU"), "{:#?}", screen_lines(&s));
    assert!(screen_has(&s, "M1 Pro GPU ■"), "{:#?}", screen_lines(&s));
    // too narrow for the model and a meter: "GPU"
    s.resize(20, 24);
    s.clear();
    st.draw(&mut s);
    assert!(screen_lines(&s).iter().any(|l| l.starts_with("GPU ■")) && !screen_has(&s, "M1 Pro"), "{:#?}", screen_lines(&s));
}

#[test]
fn an_nvidia_gpu_is_named_like_the_cpu_and_without_vendor_words() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    // an older daemon's full NVML name
    st.info.set(st.info.as_str().replace("gpu.g0=RTX 3090", "gpu.g0=NVIDIA GeForce RTX 3090").as_bytes());
    let mut s = Screen::default();
    for (w, h) in [(200, 50), (120, 40)] {
        s.resize(w, h);
        s.clear();
        st.draw(&mut s);
        let lines = screen_lines(&s);
        assert!(screen_has(&s, "Ryzen 5 5600X 6-Core"), "{w}x{h}");
        assert!(screen_has(&s, "total ▲▼ NVIDIA GeForce RTX 3090") || screen_has(&s, "total ▲▼ RTX 3090"), "{w}x{h} {lines:#?}");
        let (row, _) = find(&s, "RTX 3090 ■").unwrap_or_else(|| panic!("{w}x{h} {lines:#?}"));
        // the memory, temperature and power stay
        assert!(row.contains("M/") && row.contains("°C") && row.contains('W'), "{row}");
    }
    // the dedicated GPU box titles its section with it
    st.panel_show[BOX_GPU] = Some(true);
    s.resize(200, 50);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "⁸gpu") && screen_has(&s, "NVIDIA GeForce RTX 3090"), "{:#?}", screen_lines(&s));
    // and the ticker labels its row
    st.panel_show[BOX_GPU] = None;
    s.resize(60, 5);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "RTX 3090 ■"), "{:#?}", screen_lines(&s));
}

#[test]
fn two_gpus_keep_gpu_totals_on_the_graph_and_name_their_rows_in_line() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_two_gpus(&mut st);
    let mut s = Screen::default();
    s.resize(200, 50);
    st.draw(&mut s);
    assert!(screen_has(&s, "total ▲▼ gpu-totals"));
    let (a, ax) = find(&s, "RTX 3090 ").unwrap();
    let (b, bx) = find(&s, "V3D ").unwrap();
    assert_eq!(ax, bx, "{a}\n{b}");
    // the meters line up too
    let meter = |l: &str| l.chars().skip(ax).position(|c| c == '■').unwrap();
    assert_eq!(meter(&a), meter(&b), "{a}\n{b}");
    // two of the same model: numbered
    st.info.set(st.info.as_str().replace("gpu.v0=V3D", "gpu.g1=RTX 3090").as_bytes());
    let rows = gpu_rows(&st);
    assert_eq!((&*rows[0].name_at(0), &*rows[1].name_at(1)), ("RTX 3090 #0", "RTX 3090 #1"));
    // the same once shortened: numbered too
    st.info.set(st.info.as_str().replace("gpu.g0=RTX 3090", "gpu.g0=NVIDIA GeForce RTX 3090").as_bytes());
    let rows = gpu_rows(&st);
    assert_eq!((&*rows[0].name_at(1), &*rows[1].name_at(1)), ("RTX 3090 #0", "RTX 3090 #1"));
    // a model too long for the label keeps its number
    let long = "NVIDIA RTX PRO 6000 Blackwell Workstation Edition";
    st.info.set(st.info.as_str().replace("NVIDIA GeForce RTX 3090", long).replace("gpu.g1=RTX 3090", &format!("gpu.g1={long}")).as_bytes());
    let rows = gpu_rows(&st);
    assert!(rows[0].name_at(0).ends_with(" #0") && rows[1].name_at(0).ends_with(" #1"), "{}", &*rows[0].name_at(0));
}

#[test]
fn no_gpu_no_gpu_label() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.info.set(st.info.as_str().replace("gpu.g0=RTX 3090\n", "").as_bytes());
    let mut s = Screen::default();
    for (w, h) in [(200, 50), (120, 40), (80, 24)] {
        s.resize(w, h);
        s.clear();
        st.draw(&mut s);
        assert!(screen_has(&s, "Ryzen") || w < 100, "{w}x{h}");
        for bad in ["gpu-totals", "RTX", "GPU ■"] {
            assert!(!screen_has(&s, bad), "{bad} at {w}x{h}");
        }
    }
}

#[test]
fn privacy_2_hides_the_gpu_model_like_the_cpu_model() {
    let cfg = Config::default();
    for mac in [false, true] {
        let mut st = fake_state(&cfg, mac);
        st.privacy = 2;
        let mut s = Screen::default();
        for (w, h) in [(200, 50), (120, 40), (80, 24)] {
            s.resize(w, h);
            s.clear();
            st.draw(&mut s);
            for bad in ["RTX", "Apple", "M1 Pro", "Ryzen"] {
                assert!(!screen_has(&s, bad), "{bad} at {w}x{h}");
            }
            assert!(screen_has(&s, "GPU ■"), "{w}x{h}");
            if w >= 120 {
                assert!(screen_has(&s, "total ▲▼ gpu-totals"), "{w}x{h}");
            }
        }
        st.panel_show[BOX_GPU] = Some(true);
        s.resize(200, 50);
        s.clear();
        st.draw(&mut s);
        assert!(!screen_has(&s, "RTX") && !screen_has(&s, "M1 Pro"));
    }
}

#[test]
fn mobile_graphs_are_tall_and_layout_is_clean() {
    let cfg = Config::default();
    let mut s = Screen::default();
    for mac in [false, true] {
        let mut st = fake_state_extras(&cfg, mac);
        fake_panels(&mut st);
        st.info.set(st.info.as_str().replace("host=mac\n", "host=MacBookPro\n").as_bytes());
        for gpu_box in [None, Some(true)] {
            st.panel_show[BOX_GPU] = gpu_box;
            for (w, h) in [(40, 36), (44, 42), (56, 46)] {
                let p = plan_with(w, h, st.box_opts(st.has_power()));
                assert!(p.cpu.h >= 20, "{w}x{h} cpu.h={}", p.cpu.h);
                if gpu_box == Some(true) {
                    assert!(p.gpu.h >= 12, "{w}x{h} gpu.h={}", p.gpu.h);
                }
                s.resize(w, h);
                s.clear();
                s.clipped = 0;
                st.vscroll = 0;
                st.draw(&mut s);
                assert_eq!(s.clipped, 0, "{w}x{h} mac={mac} gpu_box={gpu_box:?}");
                if w == 44 && mac {
                    assert!(screen_has(&s, "MacBookPro"), "full host name at {w}x{h}");
                }
                // Scroll down so net_box (and gpu_box when on) is visible at 56x46
                if w == 56 && h == 46 {
                    let mut found_net = false;
                    let mut found_gpu = false;
                    loop {
                        s.clear();
                        s.clipped = 0;
                        st.draw(&mut s);
                        assert_eq!(s.clipped, 0);
                        assert!(!screen_has(&s, "┘upload└"), "floating net box in bare mode");
                        assert!(!screen_has(&s, "┐download┌"), "floating net box in bare mode");
                        if screen_has(&s, "⁴net") {
                            found_net = true;
                        }
                        if screen_has(&s, "⁸gpu") {
                            found_gpu = true;
                        }
                        if st.vscroll >= st.vmax {
                            break;
                        }
                        st.vscroll += 1;
                    }
                    assert!(found_net);
                    assert_eq!(found_gpu, gpu_box == Some(true));
                }
            }
        }
        // Monotonic allocation: growing from 40x91 to 40x92 never shrinks any panel
        st.panel_show[BOX_GPU] = Some(true);
        let o = st.box_opts(st.has_power());
        let p91 = plan_with(40, 91, o);
        let p92 = plan_with(40, 92, o);
        assert!(p92.gpu.h >= p91.gpu.h && p92.gpu.h >= 12, "p91.gpu={} p92.gpu={}", p91.gpu.h, p92.gpu.h);
    }

    // core_summary_fit preserves max core label when no core >= 90%
    let mut st = fake_state(&cfg, true);
    for v in &mut st.dir.vals {
        *v = (*v).min(60);
    }
    assert!(core_summary_fit(&st, 10, 20).contains("max E"));
    assert_eq!(&*cpu::core_label(&st, 0), "E0");
    assert_eq!(&*cpu::core_label(&st, 1), "E1");
    assert_eq!(&*cpu::core_label(&st, 2), "P2");

    // Homogeneous CPU keeps C0..CN and max cN
    let linux_st = fake_state(&cfg, false);
    assert_eq!(&*cpu::core_label(&linux_st, 0), "C0");
    assert!(core_summary_fit(&linux_st, 8, 40).contains("max c"));

    // 3-tier Apple Silicon (E / S / P) shows E/S/P core labels, S% in summary, and two cluster breaks
    st.info.set(b"host=mac-mini-m6\nos=macos\ncpu=Apple M6\ncores=12\ncores.e=6\ncores.s=2\ngpu.m0=Apple M6 GPU\n");
    assert_eq!(&*cpu::core_label(&st, 5), "E5");
    assert_eq!(&*cpu::core_label(&st, 6), "S6");
    assert_eq!(&*cpu::core_label(&st, 7), "S7");
    assert_eq!(&*cpu::core_label(&st, 8), "P8");
    assert_eq!(&*cpu::core_label(&st, 11), "P11");
    for (k, v) in [("cpu.e", 12), ("cpu.p", 34), ("cpu.s", 88)] {
        if let Some(&idx) = st.dir.map.get(k) {
            st.dir.vals[idx] = v;
        } else {
            let idx = st.dir.names.len();
            st.dir.names.push(k.into());
            st.dir.scales.push(1);
            st.dir.vals.push(v);
            st.dir.map.insert(k.into(), idx);
        }
    }
    let sum3 = core_summary_fit(&st, 10, 80);
    assert!(sum3.contains("E 12% S 88% P 34%"), "{sum3}");

    // Per-tier CPU clocks, Apple ANE/media detail, and unified memory bandwidth
    for (k, v, sc) in [
        ("cpu.mhz", 1800, 1),
        ("cpu.e.mhz", 1000, 1),
        ("cpu.s.mhz", 3200, 1),
        ("cpu.p.mhz", 2400, 1),
        ("ane.u", 42, 1),
        ("p.ane", 18, 10),
        ("media.enc", 15, 1),
        ("media.dec", 30, 1),
        ("mem.bw", 968, 10),
    ] {
        if let Some(&idx) = st.dir.map.get(k) {
            st.dir.vals[idx] = v;
            st.dir.scales[idx] = sc;
        } else {
            let idx = st.dir.names.len();
            st.dir.names.push(k.into());
            st.dir.scales.push(sc);
            st.dir.vals.push(v);
            st.dir.map.insert(k.into(), idx);
        }
    }
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, true, 56, 8), "E 1.0 S 3.2 P 2.4 GHz");
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, true, 24, 8), "1.8 GHz");
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, false, 56, 8), "");
    let mut ms = Screen::default();
    ms.resize(120, 48);
    st.draw(&mut ms);
    let rendered = screen_lines(&ms).join("\n");
    assert!(rendered.contains("E 1.0 S 3.2 P 2.4 GHz"), "per-tier clocks:\n{rendered}");
    assert!(rendered.contains("ANE 42% 1.8W") && rendered.contains("enc 15% dec 30%"), "ANE/media detail:\n{rendered}");
    assert!(rendered.contains("96.8 GB/s"), "mem.bw tag:\n{rendered}");
    let mut wr = CoreWrap::new(80, &[(0, Some('E')), (6, Some('S')), (8, Some('P'))]);
    let mut seps = Vec::new();
    let mut tags = Vec::new();
    for i in 0..12 {
        let (_, sx, tag, _) = wr.place(i, 2);
        if sx.is_some() {
            seps.push(i);
        }
        if let Some((_, ch)) = tag {
            tags.push((i, ch));
        }
    }
    assert_eq!(seps, vec![6, 8]);
    assert_eq!(tags, vec![(0, 'E'), (6, 'S'), (8, 'P')]);
}

#[test]
fn mobile_44x42_procs_detail_and_sensors_audit() {
    let cfg = Config::default();
    let mut s = Screen::default();
    for mac in [false, true] {
        let mut st = fake_state_extras(&cfg, mac);
        fake_panels(&mut st);
        st.pv.rows[0].time = Some(125.5);
        st.pv.rows[0].rdtot = Some(12_345_678.0);
        st.pv.rows[0].wrtot = Some(9_876_543.0);
        for (w, h) in [(44, 42), (40, 36), (50, 30), (160, 50)] {
            // Scroll to the bottom of the host page where procs + sensors live.
            s.resize(w, h);
            st.vscroll = usize::MAX;
            st.pv.detail = false;
            st.pv.tree = false;
            st.pv.scope_mine = false;
            st.pv.filter.clear();
            st.pv.filter_edit = false;
            st.pv.sig_menu = None;
            st.pv.kill_confirm = None;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "procs+sensors {w}x{h} mac={mac}");
            assert!(screen_has(&s, "⁶proc"), "proc box visible at {w}x{h}");
            assert!(screen_has(&s, "⁷sensors"), "sensors box visible at {w}x{h}");
            assert!(screen_has(&s, "sshd-session"), "proc rows visible at {w}x{h}");
            if w == 44 && h == 42 {
                // fake_panels has 9 sensor groups; MOBILE_TALL_H[7] = 9 (8 inner rows) -> +1 more indicator
                assert!(screen_has(&s, "+1 more"), "sensors overflow indicator at 44x42:\n{}", screen_lines(&s).join("\n"));
            }

            // Long filter badge must stay visible (truncated on narrow screens) instead of vanishing.
            st.pv.filter = "very-long-process-filter-string-for-mobile".into();
            st.pv.filter_edit = true;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "long filter {w}x{h}");
            if w < BARE_BELOW {
                assert!(screen_has(&s, "/…"), "long filter truncated cleanly at {w}x{h}:\n{}", screen_lines(&s).join("\n"));
            } else {
                assert!(screen_has(&s, "/very-long-process-filter"), "full filter at {w}x{h}");
            }
            st.pv.filter.clear();
            st.pv.filter_edit = false;

            // Tree + scope_mine on narrow screens must not duplicate `tree` / `mine` tags.
            st.pv.tree = true;
            st.pv.scope_mine = true;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "tree+mine {w}x{h}");
            if w < BARE_BELOW {
                let proc_hdr = screen_lines(&s).into_iter().find(|l| l.contains("⁶proc")).unwrap();
                assert!(!proc_hdr.contains("┐mine┌"), "no duplicate mine tag at {w}x{h}: {proc_hdr}");
            }
            st.pv.tree = false;
            st.pv.scope_mine = false;

            // Process detail card (compact in stacked 44x42, tall in preset 1 / desktop).
            st.pv.selected_pid = Some(st.pv.rows[0].pid);
            st.pv.detail = true;
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "proc detail {w}x{h}");
            let lines = screen_lines(&s);
            let joined = lines.join("\n");
            assert!(joined.contains("sshd-session pid 1000"), "{w}x{h}:\n{joined}");
            assert!(joined.contains("CPU ") && joined.contains("MEM "), "{w}x{h}:\n{joined}");
            if w < BARE_BELOW {
                // Line 0 keeps × cleanly separated; hint line never ends with a dangling separator.
                let l0 = lines.iter().find(|l| l.contains("sshd-session pid 1000")).unwrap();
                assert!(l0.ends_with("×"), "close mark intact at {w}x{h}: {l0:?}");
                let hint = lines.iter().find(|l| l.contains("Enter close")).unwrap();
                assert!(!hint.trim_end().ends_with('·'), "no dangling separator at {w}x{h}: {hint:?}");
            }

            // Signal menu (`X`) and kill confirm (`K`) on bare mobile screens render inline with tap hits.
            st.pv.sig_menu = Some(st.pv.rows[0].pid);
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "sig menu {w}x{h}");
            assert!(
                screen_has(&s, if sys::IS_WINDOWS { "1end" } else { "1term" }) || (!sys::IS_WINDOWS && screen_has(&s, "1trm")),
                "sig menu visible at {w}x{h}:\n{}",
                screen_lines(&s).join("\n")
            );
            assert!(st.hits.has(Act::Key(b'1')) && st.hits.has(Act::Key(b'+')) && st.hits.has(Act::Key(b'-')), "tappable sig menu entries and +/- at {w}x{h}");
            if !sys::IS_WINDOWS {
                assert!(st.hits.has(Act::Key(b'6')), "tappable 6cont at {w}x{h}");
            }
            st.pv.sig_menu = None;
            st.pv.kill_confirm = Some((st.pv.rows[0].pid, crate::procs::PAction::Signal(15, "SIGTERM")));
            s.clear();
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "kill confirm {w}x{h}");
            assert!(screen_has(&s, "y/n"), "kill confirm visible at {w}x{h}");
            assert!(st.hits.has(Act::Key(b'y')) && st.hits.has(Act::Key(b'n')), "tappable y/n at {w}x{h}");
            st.pv.kill_confirm = None;
        }
        // Preset 1 (cpu+proc) gives a tall detail card (dh = 6) at 44x42 with totals + inspector line.
        st.apply_preset(1);
        st.pv.detail = true;
        st.vscroll = usize::MAX;
        s.resize(44, 42);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "tall detail 44x42 mac={mac}");
        assert!(screen_has(&s, "TIME+ 2:05.50"), "tall detail totals at 44x42:\n{}", screen_lines(&s).join("\n"));
    }

    // Sensors expanded mode (few groups so readings fit) at 44x42 and 50x30.
    let mut st = fake_state_extras(&cfg, false);
    fake_panels(&mut st);
    st.pv.on_sensors(b"t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ncpu\tk10temp Tccd2\tC\t65.00\ngpu\tRTX 3090 temperature\tC\t55\n");
    for (w, h) in [(44, 42), (40, 36), (50, 30)] {
        s.resize(w, h);
        st.vscroll = usize::MAX;
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "sensors expanded {w}x{h}");
        assert!(screen_has(&s, "k10temp Tctl") && screen_has(&s, "72°C"), "expanded readings at {w}x{h}:\n{}", screen_lines(&s).join("\n"));
    }
}

#[test]
fn mobile_44x42_help_audit() {
    let cfg = Config::default();
    let mut st = fake_state_extras(&cfg, false);
    fake_panels(&mut st);
    let mut s = Screen::default();

    // Help modal across mobile and tiny viewports (with GPU box available -> 8 panels).
    st.overlay = Overlay::Help;
    for (w, h) in [(44, 42), (40, 36), (50, 30), (44, 18), (30, 18), (24, 12)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "help {w}x{h}");
        let lines = screen_lines(&s);
        let top = lines.iter().find(|l| l.contains("? help")).unwrap_or_else(|| panic!("no help title at {w}x{h}:\n{}", lines.join("\n")));
        assert!(top.contains('×'), "close tag intact without overlap at {w}x{h}: {top:?}");
        if w == 44 && h == 42 {
            assert!(screen_has(&s, "1cpu") && screen_has(&s, "8gpu"), "all 8 panels at 44x42:\n{}", lines.join("\n"));
            assert!(st.hits.has(Act::HelpPanel(BOX_GPU)));
        }
        if w == 40 && h == 36 {
            // Compact 2-char panel labels keep 8gpu visible and tappable at 40 cols.
            assert!(screen_has(&s, "1cp") && screen_has(&s, "8gp"), "all 8 compact panels at 40x36:\n{}", lines.join("\n"));
            assert!(st.hits.has(Act::HelpPanel(BOX_GPU)));
        }
        if w == 44 && h == 18 {
            // Short viewport scrolls options and shows range indicator.
            assert!(screen_has(&s, "1-11/") || screen_has(&s, "1-12/"), "scroll range at 44x18:\n{}", lines.join("\n"));
        }
        // every option and every key can be scrolled to
        let mut all = String::new();
        for _ in 0..st.help_rows {
            s.clear();
            st.draw(&mut s);
            all.push_str(&screen_lines(&s).join("\n"));
            assert!(st.on_keys(b"\x1b[B"));
        }
        assert_eq!((s.clipped, st.help_sel), (0, 0), "back at the top at {w}x{h}");
        for want in ["Graph", "Follow", "Keys", "Space u", "reconnect", "close this"] {
            assert!(all.contains(want), "{want} at {w}x{h}");
        }
    }
    st.overlay = Overlay::None;
}

#[test]
fn live_span_indicator_tracks_graph_width_interval_resize_and_zoom() {
    let mut s = Screen::default();
    let cfg = Config::default();

    // 1. Narrow/mobile terminal (23x20, bare mode): graph_w = 23 -> 46 braille samples, 23 block samples.
    let mut st = fake_state(&cfg, false);
    st.info.set(format!("{}interval=1\n", st.info.as_str()).as_bytes());
    s.resize(23, 20);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_lines(&s)[0].contains("┐live 46s┌"), "23x20 1s braille:\n{}", screen_lines(&s)[0]);

    // Switching graph symbol to Block halves sample count -> 23s.
    st.look.update_opts(|o| o.graph_symbol = graph::Symbol::Block);
    s.clear();
    st.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 23s┌"), "23x20 1s block:\n{}", screen_lines(&s)[0]);
    st.look.update_opts(|o| o.graph_symbol = graph::Symbol::Braille);

    // 2. Host intervals: 2s macOS host shows 2x span of 1s Linux host; 0.5s host shows 0.5x span; 0.1s tiny host degrades cleanly.
    let mut st_mac = fake_state(&cfg, true);
    st_mac.info.set(format!("{}interval=2\n", st_mac.info.as_str()).as_bytes());
    s.resize(45, 30);
    s.clear();
    st_mac.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 3m┌"), "45x30 2s macOS (90 * 2s = 3m):\n{}", screen_lines(&s)[0]);

    let mut st_1s = fake_state(&cfg, false);
    st_1s.info.set(format!("{}interval=1\n", st_1s.info.as_str()).as_bytes());
    s.clear();
    st_1s.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 1m30s┌"), "45x30 1s Linux (90 * 1s = 1m30s):\n{}", screen_lines(&s)[0]);

    // Sub-second daemon (`interval=0.5`): `State::on_live` retains 1 graph point/s, so 90 points span 1m30s.
    let mut st_half = fake_state(&cfg, false);
    st_half.info.set(format!("{}interval=0.5\n", st_half.info.as_str()).as_bytes());
    st_half.h_cpu.clear();
    st_half.last_t = 0;
    let base_s = sys::now() - 10;
    for ms_off in [0i64, 500, 1000, 1500] {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&(base_s * 1000 + ms_off).to_le_bytes());
        pkt.extend_from_slice(&(st_half.dir.vals.len() as u16).to_le_bytes());
        for &v in &st_half.dir.vals {
            pkt.extend_from_slice(&(v as i32).to_le_bytes());
        }
        st_half.on_live(&pkt);
    }
    assert_eq!(st_half.h_cpu.len(), 2, "on_live retains one graph point per second for interval<1");
    s.clear();
    st_half.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 1m30s┌"), "45x30 0.5s daemon retains 1s graph cadence:\n{}", screen_lines(&s)[0]);

    // Standalone local mode: `update_ms = 0` uses scheduler's `interval_s` (even if `cfg.subsec_ms` is set),
    // while `update_ms > 0` (e.g. 500ms / 200ms) samples at `update_ms`.
    let cfg_subsec = Config { interval: 1, subsec_ms: 500, ..Config::default() };
    let mut st_local = State::new(&cfg_subsec);
    st_local.build = crate::sys::Build { dev: false, label: "", bar: "", ..crate::sys::BUILD };
    st_local.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() });
    st_local.start_local();
    st_local.local_sample(false);
    s.resize(45, 30);
    s.clear();
    st_local.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 1m30s┌"), "local update_ms=0 uses 1s scheduler cadence:\n{}", screen_lines(&s)[0]);

    st_local.look.update_opts(|o| o.update_ms = 500);
    s.clear();
    st_local.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 45s┌"), "local update_ms=500 -> 0.5x span (90 * 0.5s = 45s):\n{}", screen_lines(&s)[0]);

    st_local.look.update_opts(|o| {
        o.update_ms = 200;
        o.graph_symbol = graph::Symbol::Block;
    });
    s.clear();
    st_local.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 9s┌"), "local update_ms=200 block (45 * 0.2s = 9s):\n{}", screen_lines(&s)[0]);
    assert_eq!(&*crate::tui::live_span_str(4 * 100), "<1s");

    // 3. Fallback when info omits interval: uses cfg.interval (and 1000ms default).
    let cfg_2s = Config { interval: 2, ..Config::default() };
    let mut st_cfg = fake_state(&cfg_2s, false);
    s.resize(23, 20);
    s.clear();
    st_cfg.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 1m32s┌"), "cfg.interval=2 fallback (46 * 2s = 1m32s):\n{}", screen_lines(&s)[0]);

    // 4. Desktop widths & resize: verify exact rendered graph_w * 2 * interval, and wider terminal -> larger span.
    let mut spans_ms = Vec::new();
    for (w, h) in [(45, 30), (100, 30), (160, 50), (220, 60)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st_1s.draw(&mut s);
        assert_eq!(s.clipped, 0, "{w}x{h}");
        let lines = screen_lines(&s);
        let top = &lines[0];
        let p = plan_with(w, h, st_1s.box_opts(st_1s.has_power()));
        let narrow = p.kind == Kind::Narrow || (p.kind == Kind::Strip && p.cpu.w < 90);
        let graph_w = if narrow {
            if w < BARE_BELOW && p.kind == Kind::Narrow { p.cpu.w } else { p.cpu.w - 2 }
        } else {
            // Find the inner core panel's left border ('╭') inside the CPU box body to confirm actual rendered graph_w.
            let panel_x = (1..p.cpu.h - 1).find_map(|y| lines[y].chars().skip(1).position(|c| c == '╭').map(|dx| 1 + dx)).expect("core panel border");
            panel_x - 1
        };
        let ms = (graph_w * 2) as u64 * 1000;
        let want = format!("┐live {}┌", crate::tui::live_span_str(ms));
        assert!(top.contains(&want), "expected {want} (graph_w={graph_w}) at {w}x{h}:\n{top}");
        spans_ms.push(ms);
    }
    assert!(spans_ms.windows(2).all(|w| w[0] < w[1]), "wider terminals must increase live span: {spans_ms:?}");

    // Resizing back down updates the displayed live span immediately.
    s.resize(23, 20);
    s.clear();
    st_1s.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐live 46s┌"), "resized back to 23x20:\n{}", screen_lines(&s)[0]);

    // 5. Ultra-tiny terminal (16x6): never overflows or overwrites '¹cpu', degrades cleanly.
    s.resize(16, 6);
    s.clear();
    s.clipped = 0;
    st_1s.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let tiny_top = &screen_lines(&s)[0];
    assert!(tiny_top.contains("┐¹cpu┌"), "16x6 keeps ¹cpu intact: {tiny_top}");
    assert!(tiny_top.contains("┐32s┌"), "16x6 degrades 'live 32s' -> '32s': {tiny_top}");

    // 6. Zoomed mode preserves `zoom <window>` unchanged, and returning to Live restores `live <span...>`.
    s.resize(160, 50);
    st_1s.mode = Mode::H1;
    st_1s.z.n = 10;
    st_1s.z.cpu[..10].fill(25.0);
    s.clear();
    st_1s.draw(&mut s);
    assert!(screen_lines(&s)[0].contains("┐zoom 1h┌"), "zoomed top-right unchanged:\n{}", screen_lines(&s)[0]);

    st_1s.mode = Mode::Live;
    s.clear();
    st_1s.draw(&mut s);
    assert!(!screen_lines(&s)[0].contains("zoom 1h"));
    assert!(screen_lines(&s)[0].contains("┐live "), "back to live:\n{}", screen_lines(&s)[0]);
}

#[test]
fn hover_exact_sample_lookup_braille_block_tty_and_gaps() {
    // Braille: 2 subcolumns per cell, prefers right (newer) subcol, falls back to left on gap.
    let mut h = Hist::default();
    h.push(Some(10.0)); // subcol 0 (left of col 0)
    h.push(Some(20.0)); // subcol 1 (right of col 0)
    h.push(Some(35.0)); // subcol 2 (left of col 1)
    h.push(None); // subcol 3 (right of col 1 -> gap, falls back to subcol 2)
    h.push(None); // subcol 4 (left of col 2 -> gap)
    h.push(None); // subcol 5 (right of col 2 -> gap)
    h.push(Some(80.0)); // subcol 6 (left of col 3)
    h.push(Some(92.0)); // subcol 7 (right of col 3)
    let src = BSrc::Hist(&h);

    let (n, idx0) = hover::col_sample_idx(&[&src], 4, 0, graph::Symbol::Braille);
    assert_eq!((n, idx0, src.at(n, idx0)), (8, 1, Some(20.0)));
    let (n, idx1) = hover::col_sample_idx(&[&src], 4, 1, graph::Symbol::Braille);
    assert_eq!((n, idx1, src.at(n, idx1)), (8, 2, Some(35.0)));
    let (n, idx2) = hover::col_sample_idx(&[&src], 4, 2, graph::Symbol::Braille);
    assert_eq!((n, idx2, src.at(n, idx2)), (8, 5, None));
    let (n, idx3) = hover::col_sample_idx(&[&src], 4, 3, graph::Symbol::Braille);
    assert_eq!((n, idx3, src.at(n, idx3)), (8, 7, Some(92.0)));

    // Block and Tty: 1 sample per cell column.
    for sym in [graph::Symbol::Block, graph::Symbol::Tty] {
        let (n, idx) = hover::col_sample_idx(&[&src], 4, 3, sym);
        assert_eq!((n, idx, src.at(n, idx)), (4, 3, Some(92.0)));
        let (n, idx) = hover::col_sample_idx(&[&src], 4, 2, sym);
        assert_eq!((n, idx, src.at(n, idx)), (4, 2, Some(80.0)));
        let (n, idx) = hover::col_sample_idx(&[&src], 4, 1, sym);
        assert_eq!((n, idx, src.at(n, idx)), (4, 1, None));
    }
}

#[test]
fn graph_hover_crosshair_and_exact_readouts_live_and_zoomed() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.last_t = sys::now();
    st.interval_s = 1;
    // Populate distinct, verifiable values at the rightmost column (newest sample)
    // and an older column across CPU, GPU, Memory, Network, Power (+ parts), and Disks.
    st.h_cpu.clear();
    st.h_gpu[0].clear();
    st.h_watts.clear();
    st.h_rx.clear();
    st.h_tx.clear();
    for h in &mut st.tracks.hist {
        h.clear();
    }
    for i in 0..300 {
        let is_last = i == 299;
        st.h_cpu.push(Some(if is_last { 73.0 } else { 15.0 }));
        st.h_gpu[0].push(Some(if is_last { 41.0 } else { 8.0 }));
        st.h_watts.push(Some(if is_last { 145.0 } else { 50.0 }));
        st.h_rx.push(Some(if is_last { 2.0 * 1048576.0 } else { 1024.0 }));
        st.h_tx.push(Some(if is_last { 512.0 * 1024.0 } else { 512.0 }));
        for (name, hist) in st.tracks.names.iter().zip(st.tracks.hist.iter_mut()) {
            let v = match name.as_str() {
                "mem.app" => Some(if is_last { 16384.0 } else { 4096.0 }),
                "mem.wired" => Some(if is_last { 2048.0 } else { 1024.0 }),
                "mem.comp" => Some(if is_last { 2048.0 } else { 0.0 }),
                "mem.cache" => Some(if is_last { 8192.0 } else { 2048.0 }),
                "p.pkg" => Some(if is_last { 65.0 } else { 20.0 }),
                "g0.pw" => Some(if is_last { 80.0 } else { 30.0 }),
                "d.nvme0n1.u" => Some(if is_last { 67.0 } else { 5.0 }),
                "d.nvme0n1.r" => Some(if is_last { 4096.0 } else { 10.0 }), // KiB/s -> 4.00 MiB/s
                "d.nvme0n1.w" => Some(if is_last { 1024.0 } else { 5.0 }),  // KiB/s -> 1.00 MiB/s
                _ => Some(10.0),
            };
            hist.push(v);
        }
    }
    if let Some(&i) = st.dir.map.get("mem.total") {
        st.dir.vals[i] = 65536; // 64 GiB
    }

    let mut s = Screen::default();
    s.resize(160, 50);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);

    let zone_of = |st: &State, kind: GraphKind| st.graphs.items.iter().copied().find(|z| z.kind == kind).expect("graph zone");

    // 1. CPU/GPU split graph (live): hover rightmost column -> CPU 73% · GPU 41% + crosshair
    let cz = zone_of(&st, GraphKind::Cpu);
    let col = cz.w - 1;
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", cz.x + col + 1, cz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("CPU 73%") && txt.contains("GPU 41%"), "CPU/GPU live hover readout:\n{txt}");
    // Crosshair highlights the hovered column across the graph in hi_fg.
    let hi_fg = st.look.theme().hi_fg;
    assert_eq!(s.back[cz.y * s.w + cz.x + col].st.fg, hi_fg);

    // 2. Memory stacked graph (live): hover rightmost column -> used 20.0G (31%) · cache 8.0G
    let mz = zone_of(&st, GraphKind::Mem);
    let mcol = mz.w - 1;
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", mz.x + mcol + 1, mz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("used 20.0G (31%)") && txt.contains("cache 8.0G"), "Memory live hover readout:\n{txt}");

    // 3. Network graph (live): hover rightmost column -> ▼2.00 MiB/s ▲512 KiB/s
    let nz = zone_of(&st, GraphKind::Net);
    let ncol = nz.w - 1;
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", nz.x + ncol + 1, nz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("▼2.00 MiB/s") && txt.contains("▲512 KiB/s"), "Network live hover readout:\n{txt}");

    // 4. Power graph (live): hover rightmost column -> ↯145W + CPU 65W GPU 80W
    let pz = zone_of(&st, GraphKind::Power);
    let pcol = pz.w - 1;
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", pz.x + pcol + 1, pz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("↯145W") && txt.contains("CPU 65W") && txt.contains("GPU 80W"), "Power live hover readout:\n{txt}");

    // 5. Disk I/O mirrored graph (`I` mode, live) + privacy 2 masking
    st.disk_io_mode = true;
    st.hover = None;
    st.draw(&mut s);
    let dz = zone_of(&st, GraphKind::DiskIo(0));
    let dcol = dz.w - 1;
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", dz.x + dcol + 1, dz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("nvme0n1") && txt.contains("▲4.00 MiB/s") && txt.contains("▼1.00 MiB/s"), "Disk I/O hover readout:\n{txt}");

    // Privacy 2 hides real device name (`nvme0n1` -> `disk1`) in the hover readout.
    st.privacy = 2;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt_priv = screen_lines(&s).join("\n");
    assert!(!txt_priv.contains("nvme0n1") && txt_priv.contains("disk1"), "privacy 2 must mask disk name:\n{txt_priv}");
    st.privacy = 0;
    st.disk_io_mode = false;
    st.hover = None;

    // 6. Zoomed mode: populate zoom buckets across CPU/GPU, Mem, Net, Power and verify hovered values + gap (`-`).
    st.mode = Mode::H1;
    st.z.n = 40;
    st.z.start = 1_700_000_000;
    st.z.end = 1_700_003_600;
    st.z.tier = "1m".into();
    st.z.cpu[..40].fill(22.0);
    st.z.cpu[0] = f32::NAN; // gap on the far left
    st.z.cpu[39] = 88.0;
    st.z.gpu[0][..40].fill(11.0);
    st.z.gpu[0][0] = f32::NAN;
    st.z.gpu[0][39] = 55.0;
    st.z.watts[..40].fill(60.0);
    st.z.watts[39] = 210.0;
    st.z.rx[..40].fill(2048.0);
    st.z.rx[39] = 8.0 * 1048576.0;
    st.z.tx[..40].fill(1024.0);
    st.z.tx[39] = 3.0 * 1048576.0;
    for (name, zv) in st.tracks.names.iter().zip(st.tracks.z.iter_mut()) {
        zv.clear();
        let val = match name.as_str() {
            "mem.app" => 32768.0,
            "mem.wired" => 0.0,
            "mem.comp" => 0.0,
            "mem.cache" => 16384.0,
            _ => 10.0,
        };
        zv.resize(40, val);
    }
    st.draw(&mut s);

    // Zoomed CPU rightmost column shows CPU 88% · GPU 55% AND keeps the zoom range label side-by-side on wide screens!
    let cz = zone_of(&st, GraphKind::Cpu);
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", cz.x + cz.w, cz.y + 1).as_bytes()));
    st.draw(&mut s);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("CPU 88%") && txt.contains("GPU 55%") && txt.contains("(1m"), "Zoomed CPU/GPU hover readout:\n{txt}");

    // Zoomed CPU leftmost gap column shows CPU - · GPU - cleanly!
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", cz.x + 1, cz.y + 1).as_bytes()));
    st.draw(&mut s);
    let txt_gap = screen_lines(&s).join("\n");
    assert!(txt_gap.contains("CPU -") && txt_gap.contains("GPU -"), "Zoomed gap must render '-':\n{txt_gap}");

    // Zoomed Memory & Power & Net hover
    let pz = zone_of(&st, GraphKind::Power);
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", pz.x + pz.w, pz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert!(screen_lines(&s).join("\n").contains("↯210W"));

    let nz = zone_of(&st, GraphKind::Net);
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", nz.x + nz.w, nz.y + 1).as_bytes()));
    st.draw(&mut s);
    let txt_net = screen_lines(&s).join("\n");
    assert!(txt_net.contains("▼8.00 MiB/s") && txt_net.contains("▲3.00 MiB/s"), "Zoomed net hover:\n{txt_net}");

    // 7. Disk default IO% sparkline, split memory, dedicated GPU box (`8`), and TTY ASCII crosshair
    st.mode = Mode::Live;
    st.hover = None;
    st.panel_show[BOX_GPU] = Some(true);
    st.mem_split = true;
    st.draw(&mut s);
    let uz = zone_of(&st, GraphKind::DiskUtil(0));
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", uz.x + uz.w, uz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert!(screen_lines(&s).join("\n").contains("IO 67%"));

    let ms_z = zone_of(&st, GraphKind::MemSplit(0));
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", ms_z.x + ms_z.w, ms_z.y + 1).as_bytes()));
    st.draw(&mut s);
    assert!(screen_lines(&s).join("\n").contains("Used 16.0G (25%)"));

    let gz = zone_of(&st, GraphKind::Gpu(0));
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", gz.x + gz.w, gz.y + 1).as_bytes()));
    st.draw(&mut s);
    assert!(screen_lines(&s).join("\n").contains("GPU 41%"));

    // TTY graph symbol mode renders pure-ASCII crosshair (`|`) and readout prefix (`| `).
    st.look.update_opts(|o| o.graph_symbol = graph::Symbol::Tty);
    st.draw(&mut s);
    assert!(screen_lines(&s).join("\n").contains("| "));
}

#[test]
fn graph_hover_narrow_mobile_and_dev_bar_never_clip() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.last_t = 1_700_003_600;
    st.build = crate::sys::Build { dev: true, label: "feat/hover", bar: "feat/hover - abc1234", time: Some(crate::sys::now() - 8070), ..crate::sys::BUILD };
    let mut s = Screen::default();

    // Test across mobile/bare (16..60), medium, wide, and scrolled pages with dev_bar active!
    for (w, h) in [(16, 10), (24, 16), (40, 24), (44, 42), (63, 28), (80, 24), (120, 35)] {
        st.hover = None;
        st.vscroll = 0;
        s.resize(w, h);
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "baseline {w}x{h}");
        let zones = st.graphs.items.clone();
        assert!(!zones.is_empty(), "expected graph zones at {w}x{h}");
        for z in zones {
            let mx = z.x + z.w / 2 + 1;
            let my = z.y + 1;
            assert!(st.on_keys(format!("\x1b[<35;{mx};{my}M").as_bytes()), "hover hit {z:?} at {w}x{h}");
            s.clipped = 0;
            st.draw(&mut s);
            assert_eq!(s.clipped, 0, "hover clipped on {z:?} at {w}x{h}");
        }
    }
}

#[test]
fn graph_hover_review_edge_cases_zoom_bucket_staleness_scroll_hits_and_sumsrc() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.hosts.push(Host { name: "h2".into(), addr: "127.0.0.1:9999".into(), ..Default::default() });

    // 1. Zoomed peak source bucket: 40 buckets mapped to 20 subcolumns.
    // Slot 19 covers buckets [38, 39]; bucket 38 has peak CPU 90% and CPU=100W/GPU=0W,
    // while bucket 39 has CPU 20% and CPU=0W/GPU=100W (same total 100W, or lower 90W).
    st.mode = Mode::H1;
    st.z.n = 40;
    st.z.start = 1_700_000_000;
    st.z.end = 1_700_003_600; // 90s per bucket
    st.z.cpu[..40].fill(10.0);
    st.z.cpu[38] = 90.0;
    st.z.cpu[39] = 20.0;
    st.z.watts[..40].fill(50.0);
    st.z.watts[38] = 100.0;
    st.z.watts[39] = 100.0;
    for (name, zv) in st.tracks.names.iter().zip(st.tracks.z.iter_mut()) {
        zv.clear();
        zv.resize(40, 0.0);
        if name == "p.pkg" {
            zv[38] = 100.0;
            zv[39] = 0.0;
        } else if name == "g0.pw" {
            zv[38] = 0.0;
            zv[39] = 100.0;
        }
    }
    let cpu_src = BSrc::Zoom(&st.z.cpu[..40]);
    let b_cpu = hover::zoom_bucket_at(&st, &[&cpu_src], 20, 19);
    assert_eq!(b_cpu, Some(38), "peak bucket 38 must be selected over lower bucket 39");
    let ts_38 = hover::sample_time_label(&st, &Ctx::DEFAULT, 20, 19, b_cpu, false);
    let tm_38 = sys::local_tm(st.z.start + (3600 * (2 * 38 + 1)) / (2 * 40));
    assert_eq!(&*ts_38, &format!("{:02}:{:02}:{:02}", tm_38.hour, tm_38.min, tm_38.sec));

    // Power breakdown in zoomed mode must come from the SAME bucket (never 100W CPU + 100W GPU for 100W total).
    let mut s = Screen::default();
    s.resize(160, 50);
    st.draw(&mut s);
    let pz = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::Power).expect("power zone");
    // Hover rightmost column: slot covers bucket 38 & 39; bucket 38 (CPU 100W, GPU 0W) is chosen consistently.
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", pz.x + pz.w, pz.y + 1).as_bytes()));
    st.draw(&mut s);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("↯100W") && !(txt.contains("CPU 100W") && txt.contains("GPU 100W")), "consistent zoomed power breakdown:\n{txt}");

    // 2. Stale / cached live host: newest sample from 3 minutes ago must NOT say "now".
    st.mode = Mode::Live;
    st.hover = None;
    let stale_t = sys::now() - 180;
    st.last_t = stale_t;
    let lbl_full = hover::sample_time_label(&st, &Ctx::DEFAULT, 20, 19, None, false);
    let lbl_comp = hover::sample_time_label(&st, &Ctx::DEFAULT, 20, 19, None, true);
    let tm_stale = sys::local_tm(stale_t);
    let clock_stale = format!("{:02}:{:02}:{:02}", tm_stale.hour, tm_stale.min, tm_stale.sec);
    assert!(lbl_full.contains(&clock_stale) && lbl_full.contains("-3m") && !lbl_full.contains("now"), "stale full label: {lbl_full}");
    assert!(lbl_comp.contains("-3m") && !lbl_comp.contains("now"), "stale compact label: {lbl_comp}");

    // 3. Bare mobile scrolled viewport: scrolling CPU box top border off-screen still keeps readout visible,
    // and non-scrolled bare mode clears interactive header hit targets covered by the readout.
    st.last_t = sys::now();
    s.resize(40, 24);
    st.vscroll = 0;
    st.hover = None;
    st.draw(&mut s);
    assert!(st.hits.has(Act::HelpOpt(11)), "live span tag clickable before hover");
    let cz0 = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::Cpu).expect("mobile cpu zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", cz0.x + cz0.w / 2 + 1, cz0.y + 1).as_bytes()));
    st.draw(&mut s);
    assert!(!st.hits.has(Act::HelpOpt(11)), "bare hover readout removes overwritten live-span hit");
    assert!(st.hits.items.iter().all(|h| h.y != 0 || matches!(h.act, Act::FocusPanel(_))), "bare hover readout removes all overwritten row-0 header hits");

    // Scroll down 3 rows so CPU box's top border (y=0) is cropped above viewport, then hover CPU graph.
    st.vscroll = 3;
    st.hover = None;
    st.draw(&mut s);
    let cz_sc = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::Cpu).expect("scrolled cpu zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", cz_sc.x + cz_sc.w / 2 + 1, cz_sc.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let scrolled_txt = screen_lines(&s).join("\n");
    assert!(scrolled_txt.contains("┆ "), "scrolled bare viewport must still show hover readout:\n{scrolled_txt}");

    // 4. SumSrc overflow beyond 8 backing devices retains all sources.
    let mut h12: Vec<Hist> = (0..12).map(|_| Hist::default()).collect();
    for h in &mut h12 {
        h.push(Some(100.0));
    }
    let mut sum = SumSrc::default();
    for h in &h12 {
        sum.push(BSrc::Hist(h));
    }
    assert_eq!(sum.at(1, 0), Some(1200.0));
}

#[test]
fn graph_hover_all_sparklines_core_temp_gpu_vram_ticker_and_proc_detail() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.last_t = sys::now();
    // Ensure dedicated GPU box (`8`) is hidden first so gpu_line renders inside CPU box.
    st.panel_show[7] = Some(false);
    // Ensure per-core temperature series `t.c.0` is present in `st.dir` and `st.tracks`.
    if !st.dir.has("t.c.0") {
        let mut names = st.dir.names.clone();
        let old_vals = st.dir.vals.clone();
        let old_scales = st.dir.scales.clone();
        names.push("t.c.0".into());
        st.dir.set_all(names.iter().enumerate().map(|(i, n)| (n.as_str(), old_scales.get(i).copied().unwrap_or(1))));
        st.dir.vals[..old_vals.len()].copy_from_slice(&old_vals);
        st.tracks.sync(&st.dir.names);
    }
    // Give known final values to CPU temp, core 0 util & temp, GPU 0 util, temp & VRAM.
    let set_dir = |st: &mut State, name: &str, v: f64| {
        if let Some(&i) = st.dir.map.get(name) {
            st.dir.vals[i] = (v * st.dir.scales[i] as f64).round() as i64;
        }
    };
    set_dir(&mut st, "t.cpu", 68.0);
    set_dir(&mut st, "c.0", 54.0);
    set_dir(&mut st, "t.c.0", 61.0);
    set_dir(&mut st, "g0.u", 37.0);
    set_dir(&mut st, "g0.t", 72.0);
    set_dir(&mut st, "g0.mem", 8192.0);
    set_dir(&mut st, "g0.memt", 24576.0);
    st.push_hist();

    // 1. Wide host view: CpuTemp, CoreCpu(0), CoreTemp(0), GpuUtilSpark(0), GpuTempSpark(0)
    let mut s = Screen::default();
    s.resize(160, 50);
    st.draw(&mut s);

    for (kind, expect) in [
        (GraphKind::CpuTemp, "68°C"),
        (GraphKind::CoreCpu(0), "C0 54%"),
        (GraphKind::CoreTemp(0), "61°C"),
        (GraphKind::GpuUtilSpark(0), "37%"),
        (GraphKind::GpuTempSpark(0), "72°C"),
    ] {
        let z = st.graphs.items.iter().copied().find(|z| z.kind == kind).unwrap_or_else(|| panic!("missing zone for {kind:?}"));
        let mx = z.x + z.w;
        let my = z.y + 1;
        assert!(st.on_keys(format!("\x1b[<35;{mx};{my}M").as_bytes()), "hover hit {kind:?}");
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped on {kind:?}");
        let txt = screen_lines(&s).join("\n");
        assert!(txt.contains("┆ ") && txt.contains(expect), "{kind:?} expected {expect}:\n{txt}");
    }

    // 2. Dedicated GPU box (`8`) VRAM sparkline (`GraphKind::GpuMem(0)`).
    st.panel_show[7] = Some(true);
    st.hover = None;
    st.draw(&mut s);
    let vz = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::GpuMem(0)).expect("missing GpuMem(0) zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", vz.x + vz.w, vz.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let vtxt = screen_lines(&s).join("\n");
    assert!(vtxt.contains("┆ ") && (vtxt.contains("VRAM") || vtxt.contains("MEM")), "VRAM sparkline hover:\n{vtxt}");

    // 3. Ticker mode (80x5): CpuTemp and GpuUtilSpark(0) render inline hover readout on row 0.
    st.hover = None;
    s.resize(80, 5);
    st.draw(&mut s);
    for (kind, expect) in [(GraphKind::CpuTemp, "68°C"), (GraphKind::GpuUtilSpark(0), "37%")] {
        let z = st.graphs.items.iter().copied().find(|z| z.kind == kind).unwrap_or_else(|| panic!("ticker missing {kind:?}"));
        assert!(st.on_keys(format!("\x1b[<35;{};{}M", z.x + z.w, z.y + 1).as_bytes()));
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "ticker clipped on {kind:?}");
        let row0 = screen_lines(&s)[0].clone();
        assert!(row0.contains("┆ ") && row0.contains(expect), "ticker {kind:?} expected {expect} in row 0:\n{row0}");
    }

    // 4. Process detail panel per-process CPU% sparkline (`GraphKind::ProcHist(pid)`).
    st.hover = None;
    st.info.set(b"host=demo\ncpu=Demo CPU\ncores=4\nprocs=1\n");
    st.panel_show = [Some(false), Some(false), Some(false), Some(false), Some(false), Some(true), Some(false), Some(false)];
    for sample in [12.0, 24.0, 48.0, 76.5] {
        let payload = format!("sort=cpu\nkeys=cpu,mem\ninterval=1\nwindow=1.0\n\n42\talice\t{sample:.1}\t1048576\t-\t-\t-\t-\t4\tworker\t/usr/bin/worker\n");
        st.pv.on_procs(payload.as_bytes());
    }
    // Stamp 1-second-apart per-sample timestamps independent of st.last_t (e.g. standalone 1s host / cached history).
    let base_ts = sys::now() - 30;
    if let Some(q) = st.pv.proc_hist.get_mut(&42) {
        for (idx, (ts, _)) in q.iter_mut().enumerate() {
            *ts = base_ts + idx as i64;
        }
    }
    st.last_t = sys::now(); // advances independently of process updates
    st.pv.selected_pid = Some(42);
    st.pv.detail = true;
    s.resize(120, 24);
    st.draw(&mut s);
    let pz = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::ProcHist(42)).expect("missing ProcHist(42) zone");
    // Hover sample 0 (base_ts, 12.0%) and sample 1 (base_ts + 1, 24.0%) — must reflect their exact 1s-apart timestamps!
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", pz.x + 1, pz.y + 1).as_bytes()));
    s.clipped = 0;
    let t_before = sys::now();
    st.draw(&mut s);
    let t_after = sys::now();
    assert_eq!(s.clipped, 0);
    let ptxt = screen_lines(&s).join("\n");
    let tm0 = sys::local_tm(base_ts);
    let clock0 = format!("{:02}:{:02}:{:02}", tm0.hour, tm0.min, tm0.sec);
    let age0_ok = (t_before..=t_after).any(|t| ptxt.contains(&format!("-{}", crate::tui::live_span_str(((t - base_ts).max(0) as u64) * 1000))));
    assert!(ptxt.contains("┆ ") && ptxt.contains(&clock0) && age0_ok && ptxt.contains("CPU ") && ptxt.contains('%'), "proc detail sample 0 hover:\n{ptxt}");

    // Even when paused, hovering sample 1 shows its exact stored timestamp (base_ts + 1).
    st.pv.paused = true;
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", pz.x + 2, pz.y + 1).as_bytes()));
    st.draw(&mut s);
    let paused_txt = screen_lines(&s).join("\n");
    let tm1 = sys::local_tm(base_ts + 1);
    let clock1 = format!("{:02}:{:02}:{:02}", tm1.hour, tm1.min, tm1.sec);
    assert!(paused_txt.contains("┆ ") && paused_txt.contains(&clock1), "paused proc detail hover must keep sample timestamp:\n{paused_txt}");
    st.pv.paused = false;

    // Kill confirmation prompt in proc box bottom border must not be overwritten by hover readout.
    st.pv.kill_confirm = Some((42, crate::procs::PAction::Signal(crate::procs::TERM.0, crate::procs::TERM.1)));
    st.draw(&mut s);
    let ktxt = screen_lines(&s).join("\n");
    assert!(ktxt.contains("y/n"), "kill confirmation prompt must remain visible:\n{ktxt}");
    st.pv.kill_confirm = None;

    // Closing detail with Enter clears ProcHist hover.
    assert!(st.on_keys(b"\r"));
    assert_eq!(st.hover, None);
}

#[test]
fn disk_box_shows_smart_zfs_and_md_health() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut names = st.dir.names.clone();
    let mut vals = st.dir.vals.clone();
    let mut scales = st.dir.scales.clone();
    for (k, v) in [("d.nvme0.health", 0), ("d.nvme0.wear", 8), ("d.sda.health", 1), ("d.sda.err", 3)] {
        names.push(k.into());
        vals.push(v);
        scales.push(1);
    }
    st.dir.set_all(names.iter().zip(scales.iter()).map(|(n, &s)| (n.as_str(), s)));
    st.dir.vals = vals;
    st.tracks.sync(&st.dir.names);
    let base_info = st.info.as_str().to_string();
    st.info.set(
        format!(
            "{base_info}smart.nvme0=ok\n\
             smart.sda=warn(0x04)\n\
             zfs.tank=DEGRADED\n\
             md.md0=raid1 2/2 clean\n\
             note.smart=smartctl failed\n"
        )
        .as_bytes(),
    );
    let mut s = Screen::default();
    s.resize(140, 42);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("ok 8%w"), "expected NVMe SMART badge via nvme0n1 -> nvme0:\n{txt}");
    assert!(txt.contains("SMART WARN"), "expected SMART WARN badge on sda:\n{txt}");
    assert!(txt.contains("ZFS tank:DEGRADED") && txt.contains("md md0:raid1 2/2 clean"), "expected unshown pool/md health summary:\n{txt}");

    st.info.set(format!("{base_info}smart.nvme0=ok\nsmart.sda=warn(0x04)\nzfs.root=ONLINE\nzfs.tank=DEGRADED\n").as_bytes());
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt2 = screen_lines(&s).join("\n");
    assert!(txt2.contains("ZFS ONLINE"), "expected ZFS ONLINE badge:\n{txt2}");
}

#[test]
fn proc_box_renders_recorded_top_history_cgroups_and_drive_sensors() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    let mut names = st.dir.names.clone();
    let mut vals = st.dir.vals.clone();
    let mut scales = st.dir.scales.clone();
    for (k, v, sc) in [("cg.docker.cpu", 420, 10), ("cg.docker.mem", 512, 1), ("cg.docker.r", 2, 1), ("cg.docker.w", 1, 1)] {
        names.push(k.into());
        vals.push(v);
        scales.push(sc);
    }
    st.dir.set_all(names.iter().zip(scales.iter()).map(|(n, &s)| (n.as_str(), s)));
    st.dir.vals = vals;
    st.tracks.sync(&st.dir.names);
    let dir = &st.dir;
    st.tracks.push(&|n| dir.get(n));
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}caps=top-procs\ncg.docker=/system.slice/docker.service\n").as_bytes());
    let sens = "t=1\n\ndrives\tnvme0 Power on\th\t6761\ndrives\tzfs tank\t\tDEGRADED\ncpu\tk10temp Tctl\tC\t71.50\t95\n";
    st.pv.on_sensors(sens.as_bytes());

    let mut s = Screen::default();
    s.resize(140, 42);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let live_txt = screen_lines(&s).join("\n");
    assert!(
        live_txt.contains("Units") && live_txt.contains("6761h") && live_txt.contains("DEGRADED"),
        "expected Units tag, hours unit, and DEGRADED status:\n{live_txt}"
    );

    // `U` toggles cgroup unit history view; Esc exits it.
    assert!(st.on_keys(b"U"));
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let cg_txt = screen_lines(&s).join("\n");
    assert!(cg_txt.contains("units") && cg_txt.contains("docker") && cg_txt.contains("42.0"), "expected cgroup unit view:\n{cg_txt}");
    assert!(st.on_esc());
    assert!(!st.pv.units_mode);

    // Recorded top history in zoom mode (`-` -> 1h) with GPU sort (`V`) and exact snapshot hover.
    st.top_hist = vec![
        crate::proto::top_procs::TopSnapshot::new(
            1_700_000_000,
            vec![
                crate::proto::top_procs::TopProc::new(2001, "alice", "train.py")
                    .with_cpu(185.0)
                    .with_mem(4 * 1024 * 1024 * 1024)
                    .with_rd(512 * 1024)
                    .with_gpu(94.0)
                    .with_gpu_mem(12_000 * 1024 * 1024),
            ],
        ),
        crate::proto::top_procs::TopSnapshot::new(
            1_700_000_060,
            vec![crate::proto::top_procs::TopProc::new(2002, "alice", "rsync").with_cpu(32.0).with_mem(512 * 1024 * 1024).with_rd(4096 * 1024)],
        ),
    ];
    st.z.start = 1_700_000_000;
    st.z.end = 1_700_000_060;
    st.z.n = 60;
    st.mode = Mode::H1;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let hist_txt = screen_lines(&s).join("\n");
    assert!(hist_txt.contains("hist 1h (2)") && hist_txt.contains("train.py"), "expected aggregated top history:\n{hist_txt}");

    assert!(st.on_keys(b"V"));
    assert_eq!(st.pv.hist_sort, 3);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let gpu_txt = screen_lines(&s).join("\n");
    assert!(gpu_txt.contains("Gpu%") && gpu_txt.contains("94.0"), "expected GPU sort columns in top history:\n{gpu_txt}");

    st.hover = Some(crate::tui::input::GraphHover { kind: GraphKind::Cpu, col: 0 });
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let hov_txt = screen_lines(&s).join("\n");
    let tm0 = sys::local_tm(1_700_000_000);
    let clock0 = format!("{:02}:{:02}", tm0.hour, tm0.min);
    assert!(
        hov_txt.contains(&format!("hist {clock0}")) && hov_txt.contains("train.py") && !hov_txt.contains("rsync"),
        "expected single hovered snapshot:\n{hov_txt}"
    );
}

#[test]
fn pi4_modeled_power_renders_squiggly_estimate_indicators() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.info.set(
        b"host=rpi4-hermes\nos=linux\ncpu=Cortex-A72\ncores=4\nboard=Raspberry Pi 4 Model B Rev 1.2\npower_method=model\nprice_per_kwh=0.55\ncurrency=$\n",
    );
    with_series(&mut st, &[("p.sys", 3.2, 10), ("p.cpu", 0.4, 10), ("p.gpu", 0.0, 10), ("cpu.mhz", 600.0, 1)]);
    st.panel_show[BOX_POWER] = Some(true);
    let mut s = Screen::default();
    s.resize(120, 42);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("↯≈3.2W"), "expected squiggly CPU/header power tag:\n{txt}");
    assert!(txt.contains("≈3.2W total · board (est.)"), "expected power box est header:\n{txt}");
    assert!(txt.contains("at ≈3.2W wall est."), "expected cost line without +30W baseline:\n{txt}");
}

#[test]
fn windows_arm64_x2_renders_ep_clusters_igpu_power_and_npu_row() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.info.set(
        b"os=windows\nhost=zenbook\ncpu=Snapdragon X2 Elite X2E88100\ncores=18\ncores.e=6\n\
gpu.g0=Qualcomm(R) Adreno(TM) X2-90 GPU\ngpu_series.g0=qualcomm,g0.u,g0.mem,g0.memt,p.gpu,\n\
npu=Qualcomm Hexagon NPU\n",
    );
    let mut series: Vec<(&str, u32, i64)> = vec![
        ("cpu", 10, 145),
        ("cpu.e", 1, 25),
        ("cpu.p", 1, 8),
        ("cpu.max", 10, 610),
        ("cpu.mhz", 1, 3200),
        ("load1", 100, 210),
        ("mem.total", 1, 16007),
        ("mem.used", 1, 9000),
        ("mem.avail", 1, 7007),
        ("g0.u", 1, 18),
        ("g0.mem", 1, 205),
        ("g0.memt", 1, 8131),
        ("npu.u", 1, 42),
        ("npu.mem", 1, 474),
        ("npu.memt", 1, 8003),
        ("p.sys", 10, 82),
        ("p.cpu", 10, 18),
        ("p.gpu", 10, 9),
        ("p.npu", 10, 12),
        ("p.dram", 10, 4),
    ];
    let core_names: Vec<String> = (0..18).map(|i| format!("c.{i}")).collect();
    for (i, cn) in core_names.iter().enumerate() {
        series.push((cn.as_str(), 1, if i < 6 { 25 } else { 8 }));
    }
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.tracks.sync(&st.dir.names);
    let dir = &st.dir;
    st.tracks.push(&|n| dir.get(n));

    let mut s = Screen::default();
    for (w, h) in [(160, 44), (100, 28), (50, 32), (24, 20), (16, 12)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped at {w}x{h}");
    }
    s.resize(160, 44);
    s.clear();
    st.draw(&mut s);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("E 25% P 8%"), "expected E/P summary:\n{txt}");
    assert!(txt.contains("E0 ") && txt.contains("E5 ") && txt.contains("P6 ") && txt.contains("P17"), "expected E/P core labels:\n{txt}");
    assert!(txt.contains("Adreno(TM) X2-90 GPU"), "expected Qualcomm GPU row:\n{txt}");
    assert!(txt.contains("NPU") && txt.contains("42%") && txt.contains("474M"), "expected NPU row:\n{txt}");
    assert!(txt.contains("0.9W") && txt.contains("1.2W"), "expected GPU p.gpu and NPU p.npu watts:\n{txt}");

    // NPU utilization sparkline hover
    let nz = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::NpuUtilSpark).expect("NpuUtilSpark zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", nz.x + nz.w, nz.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let nhtxt = screen_lines(&s).join("\n");
    assert!(nhtxt.contains("NPU 42%"), "expected NPU hover readout:\n{nhtxt}");
}

#[test]
fn windows_arm64_x2_parity_shows_gpu_subline_temp_sparkline_and_npu_temp() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.info.set(
        b"os=windows\nhost=win-zenbook\ncpu=Snapdragon X2 Elite X2E88100\ncores=18\ncores.e=6\ncores.types=EEEEEEPPPPPPPPPPPP\n\
gpu.g0=Qualcomm Adreno X2-90\ngpu_series.g0=qualcomm,g0.u,g0.mem,g0.memt,p.gpu,g0.t\n\
npu=Qualcomm Hexagon NPU\n",
    );
    let mut series: Vec<(&str, u32, i64)> = vec![
        ("cpu", 10, 30),
        ("cpu.e", 1, 7),
        ("cpu.p", 1, 1),
        ("cpu.max", 10, 90),
        ("cpu.mhz", 1, 2200),
        ("cpu.e.mhz", 1, 2500),
        ("cpu.p.mhz", 1, 2000),
        ("load1", 100, 175),
        ("t.cpu", 1, 48),
        ("mem.total", 1, 16007),
        ("mem.used", 1, 10000),
        ("mem.avail", 1, 6007),
        ("g0.u", 1, 0),
        ("g0.mem", 1, 147),
        ("g0.memt", 1, 8131),
        ("g0.t", 1, 47),
        ("g0.sm", 1, 310),
        ("g0.dec", 1, 0),
        ("npu.u", 1, 0),
        ("npu.mem", 1, 591),
        ("npu.memt", 1, 8003),
        ("t.npu", 1, 52),
        ("p.sys", 10, 31),
        ("p.cpu", 10, 7),
        ("p.gpu", 10, 0),
        ("p.npu", 10, 0),
        ("p.dram", 10, 1),
    ];
    let core_names: Vec<String> = (0..18).map(|i| format!("c.{i}")).collect();
    for (i, cn) in core_names.iter().enumerate() {
        series.push((cn.as_str(), 1, if i < 6 { 7 } else { 1 }));
    }
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.tracks.sync(&st.dir.names);
    for _ in 0..8 {
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }

    let mut s = Screen::default();
    // Tall 2-column layout (in_r.h >= 16: matches Zenbook terminal where GPU detail subline fits)
    s.resize(120, 60);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("Adreno X2-90"), "expected clean Adreno label:\n{txt}");
    assert!(txt.contains("310 MHz · dec 0%"), "expected GPU clock and video decoder subline:\n{txt}");
    assert!(txt.contains("47°C"), "expected GPU temp:\n{txt}");
    assert!(txt.contains("591M/7.8G") && txt.contains("52°C"), "expected NPU memory and temp:\n{txt}");
    assert!(
        st.graphs.items.iter().any(|z| z.kind == GraphKind::GpuTempSpark(0)),
        "expected GPU temp sparkline to fit alongside label, mem, temp and watts:\n{txt}"
    );
    // Compact layout also keeps GPU temp sparkline and NPU temp without clipping
    s.resize(120, 44);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(st.graphs.items.iter().any(|z| z.kind == GraphKind::GpuTempSpark(0)));
}

#[test]
fn hybrid_core_labels_support_ep_eps_and_p_first_layouts() {
    let cfg = Config::default();

    // 1. 3-tier E/S/P via cores.e / cores.s (Apple M6)
    let mut st = fake_state(&cfg, true);
    st.info.set(b"os=macos\nhost=m6\ncpu=Apple M6 Max\ncores=12\ncores.e=4\ncores.s=4\n");
    let mut series: Vec<(&str, u32, i64)> =
        vec![("cpu", 10, 420), ("cpu.e", 1, 15), ("cpu.s", 1, 85), ("cpu.p", 1, 40), ("mem.total", 1, 65536), ("mem.used", 1, 20000), ("mem.avail", 1, 45536)];
    let cnames: Vec<String> = (0..12).map(|i| format!("c.{i}")).collect();
    for (i, cn) in cnames.iter().enumerate() {
        series.push((
            cn.as_str(),
            1,
            if i < 4 {
                15
            } else if i < 8 {
                85
            } else {
                40
            },
        ));
    }
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.tracks.sync(&st.dir.names);
    let dir = &st.dir;
    st.tracks.push(&|n| dir.get(n));

    let mut s = Screen::default();
    s.resize(160, 44);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("E0 ") && txt.contains("E3 "), "expected E0..E3:\n{txt}");
    assert!(txt.contains("S4 ") && txt.contains("S7 "), "expected S4..S7:\n{txt}");
    assert!(txt.contains("P8 ") && txt.contains("P11"), "expected P8..P11:\n{txt}");
    assert!(txt.contains("E 15% S 85% P 40%"), "expected E/S/P summary:\n{txt}");
    assert!(txt.contains("max S4"), "expected S-core max label:\n{txt}");

    // Narrow layout renders E | S | P cluster tags without clipping
    s.resize(50, 32);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let ntxt = screen_lines(&s).join("\n");
    assert!(ntxt.contains("E 15") && ntxt.contains("S 85") && ntxt.contains("P 40"), "expected narrow E/S/P tags:\n{ntxt}");

    // Hover on CoreCpu(4) uses S4 instead of C4
    s.resize(160, 44);
    st.draw(&mut s);
    let z = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::CoreCpu(4)).expect("CoreCpu(4) zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", z.x + z.w, z.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let htxt = screen_lines(&s).join("\n");
    assert!(htxt.contains("S4 85%"), "expected S4 hover label:\n{htxt}");

    // 2. P-first Intel Hybrid via cores.types (P0..P3, E4..E7)
    let mut intel = fake_state(&cfg, false);
    intel.info.set(b"os=windows\nhost=x86\ncpu=Intel Core Ultra\ncores=8\ncores.types=PPPPEEEE\n");
    let mut iseries: Vec<(&str, u32, i64)> = vec![("cpu", 10, 300), ("mem.total", 1, 32768), ("mem.used", 1, 10000), ("mem.avail", 1, 22768)];
    let icnames: Vec<String> = (0..8).map(|i| format!("c.{i}")).collect();
    for (i, cn) in icnames.iter().enumerate() {
        iseries.push((cn.as_str(), 1, if i < 4 { 50 } else { 10 }));
    }
    intel.dir.set_all(iseries.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in iseries.iter().enumerate() {
        intel.dir.vals[i] = v;
    }
    intel.tracks.sync(&intel.dir.names);
    let idir = &intel.dir;
    intel.tracks.push(&|n| idir.get(n));
    s.resize(160, 44);
    s.clear();
    s.clipped = 0;
    intel.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let itxt = screen_lines(&s).join("\n");
    assert!(itxt.contains("P0 ") && itxt.contains("P3 ") && itxt.contains("E4 ") && itxt.contains("E7 "), "expected P-first labels:\n{itxt}");

    // 3. Overflowing remote cluster counts fall back safely without panicking
    let mut bad = fake_state(&cfg, false);
    bad.info.set(b"os=linux\nhost=bad\ncpu=Test\ncores=8\ncores.e=1e30\ncores.p=1e30\ncores.s=1\n");
    assert_eq!(cpu::core_kind(&bad, 0, 8), 'C');
    assert_eq!(cpu::core_kind(&bad, 7, 8), 'C');
}

#[test]
fn npu_row_renders_temp_and_zoom_when_present() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut names = st.dir.names.clone();
    let mut vals = st.dir.vals.clone();
    let mut scales = st.dir.scales.clone();
    for (k, v, sc) in [("npu.u", 27, 1), ("npu.mem", 512, 1), ("npu.memt", 8192, 1), ("t.npu", 36, 1), ("p.npu", 12, 10)] {
        names.push(k.into());
        vals.push(v);
        scales.push(sc);
    }
    st.dir.set_all(names.iter().zip(scales.iter()).map(|(n, &s)| (n.as_str(), s)));
    st.dir.vals = vals;
    st.tracks.sync(&st.dir.names);
    let dir = &st.dir;
    st.tracks.push(&|n| dir.get(n));
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}npu=Qualcomm Hexagon\n").as_bytes());

    let mut s = Screen::default();
    s.resize(160, 42);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = screen_lines(&s).join("\n");
    assert!(txt.contains("NPU") && txt.contains("27%") && txt.contains("36°C"), "expected NPU util and temp:\n{txt}");

    // Hovering the NPU utilization sparkline renders a tooltip with the NPU %.
    let nz = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::NpuUtilSpark).expect("missing NpuUtilSpark zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", nz.x + nz.w, nz.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let hov = screen_lines(&s).join("\n");
    assert!(hov.contains("┆ ") && hov.contains("NPU 27%"), "expected NPU hover tooltip:\n{hov}");

    // Zoomed mode reads NPU history buckets rather than live dir value.
    let ti = st.tracks.find("npu.u").unwrap();
    st.tracks.z[ti] = vec![64.0; 10];
    st.z.start = 1_700_000_000;
    st.z.end = 1_700_000_600;
    st.z.n = 10;
    st.mode = Mode::H1;
    st.hover = None;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let zoomed = screen_lines(&s).join("\n");
    assert!(zoomed.contains("64%"), "expected zoomed NPU %:\n{zoomed}");

    // Narrow layout also renders cleanly with zero clipping.
    st.mode = Mode::Live;
    s.resize(80, 40);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let narrow = screen_lines(&s).join("\n");
    assert!(narrow.contains("27%"), "expected NPU util in narrow layout:\n{narrow}");
}

#[test]
fn solo_net_table_columns_never_overlap_across_supported_widths() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    let mut info = st.info.as_str().to_string();
    info.push_str("if.tailscale0=tailscale\naddr.tailscale0=100.100.100.100\nif.wg0=vpn\naddr.wg0=192.168.100.200\n");
    st.info.set(info.as_bytes());
    let series = [
        ("n.eno1.rx", 102_400),
        ("n.eno1.tx", 51_200),
        ("n.eno1.rxtot", 1_250_000),
        ("n.eno1.txtot", 625_000),
        ("n.tailscale0.rx", 102_400),
        ("n.tailscale0.tx", 25_600),
        ("n.tailscale0.rxtot", 125_000),
        ("n.tailscale0.txtot", 62_500),
        ("n.wg0.rx", 102_400),
        ("n.wg0.tx", 12_800),
        ("n.wg0.rxtot", 62_500),
        ("n.wg0.txtot", 31_250),
    ];
    st.dir.set_all(series.iter().map(|&(n, _)| (n, 100)));
    for (i, &(_, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }

    // Sweep every supported inner table width 48..=120 (box width = tbl_w + 2),
    // explicitly covering tbl_w = 48, 60, 72, 78, 86, 90, 120.
    for tbl_w in 48..=120 {
        let w = tbl_w + 2;
        let h = 22;
        let mut s = Screen::default();
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        let mut hits = Hits::default();
        let mut graphs = GraphZones::default();
        io::net_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w, h }, true, &mut hits, &mut graphs);
        assert_eq!(s.clipped, 0, "clipped at tbl_w={tbl_w}");
        let lines = screen_lines(&s);
        let ts_row = lines.iter().find(|r| r.contains("tailscale0")).unwrap_or_else(|| panic!("tailscale0 missing at tbl_w={tbl_w}"));
        let wg_row = lines.iter().find(|r| r.contains("wg0")).unwrap_or_else(|| panic!("wg0 missing at tbl_w={tbl_w}"));
        assert!(
            ts_row.contains(" tailscale ") && ts_row.contains(" 1.00 MiB/s ") && ts_row.contains(" 256 KiB/s"),
            "overlap on tailscale0 at tbl_w={tbl_w}: {ts_row:?}"
        );
        assert!(wg_row.contains(" vpn ") && wg_row.contains(" 1.00 MiB/s ") && wg_row.contains(" 128 KiB/s"), "overlap on wg0 at tbl_w={tbl_w}: {wg_row:?}");
        if lines.iter().any(|r| r.contains("ADDR")) {
            // ADDR column must be separated by whitespace from both TYPE and RX/s
            assert!(!wg_row.contains("192.168.100.1.00") && wg_row.contains(" 192.168.100"), "ADDR overlapped at tbl_w={tbl_w}: {wg_row:?}");
            let ip_pos = wg_row.find("192.168.100").unwrap();
            let rx_pos = wg_row.find("1.00 MiB/s").unwrap();
            assert!(rx_pos > ip_pos + 12, "ADDR too close to RX/s at tbl_w={tbl_w}: {wg_row:?}");
            assert_eq!(wg_row.as_bytes()[rx_pos - 1], b' ', "missing separator before RX/s at tbl_w={tbl_w}: {wg_row:?}");
        }
    }
}

#[test]
fn cpu_cluster_temps_render_cleanly_across_widths_and_hide_when_per_core_temps_exist() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.info.set(
        b"os=windows\nhost=win-zenbook\ncpu=Snapdragon X2 Elite X2E88100\ncores=18\ncores.e=6\ncores.types=EEEEEEPPPPPPPPPPPP\n\
gpu.g0=Qualcomm Adreno X2-90\ngpu_series.g0=qualcomm,g0.u,g0.mem,g0.memt,p.gpu,g0.t\n\
npu=Qualcomm Hexagon NPU\n",
    );
    let mut series: Vec<(&str, u32, i64)> = vec![
        ("cpu", 10, 80),
        ("cpu.e", 1, 7),
        ("cpu.p", 1, 1),
        ("cpu.max", 10, 90),
        ("cpu.nbusy", 1, 0),
        ("cpu.mhz", 1, 2200),
        ("cpu.e.mhz", 1, 2500),
        ("cpu.p.mhz", 1, 2000),
        ("load1", 100, 120),
        ("load5", 100, 95),
        ("load15", 100, 80),
        ("t.cpu", 1, 82),
        ("t.cpu.e", 1, 35),
        ("t.cpu.p", 1, 82),
        ("thermal", 1, 0),
        ("mem.total", 1, 16007),
        ("mem.used", 1, 10000),
        ("mem.avail", 1, 6007),
        ("g0.u", 1, 0),
        ("g0.mem", 1, 147),
        ("g0.memt", 1, 8131),
        ("g0.t", 1, 41),
        ("npu.u", 1, 0),
        ("npu.mem", 1, 591),
        ("npu.memt", 1, 8003),
        ("t.npu", 1, 40),
        ("p.sys", 10, 34),
        ("p.cpu", 10, 7),
    ];
    let core_names: Vec<String> = (0..18).map(|i| format!("c.{i}")).collect();
    for (i, cn) in core_names.iter().enumerate() {
        series.push((cn.as_str(), 1, if i < 6 { 7 } else { 1 }));
    }
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.tracks.sync(&st.dir.names);
    for _ in 0..4 {
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }

    let mut s = Screen::default();
    // Sweep desktop and narrow dashboard widths: zero clipping everywhere; desktop views show bottom border tag
    for (w, h) in [(120, 60), (100, 44), (80, 40), (60, 40), (52, 40), (50, 40), (24, 24), (16, 20)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped in normal view at {w}x{h}");
        let txt = screen_lines(&s).join("\n");
        if w >= 100 {
            assert!(txt.contains("E 7% 35°C P 1% 82°C · max E0 9%"), "expected cluster temps in desktop view at {w}x{h}:\n{txt}");
        }
    }

    // Direct narrow CPU box at 50, 52, 60, 80, 24 cols (tall enough for summary_on)
    for w in [80usize, 60, 52, 50, 24] {
        let h = 20;
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        let mut hits = Hits::default();
        let mut graphs = GraphZones::default();
        cpu::cpu_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w, h }, true, true, false, &mut hits, &mut graphs);
        assert_eq!(s.clipped, 0, "clipped in narrow cpu_box at {w}x{h}");
        let txt = screen_lines(&s).join("\n");
        if w >= 50 {
            assert!(txt.contains("E 7% 35°C P 1% 82°C · max E0 9%"), "expected cluster temps in narrow cpu_box at {w}x{h}:\n{txt}");
        } else {
            assert!(txt.contains("E 7% 35°C P 1% 82°C"), "expected compact cluster temps in narrow cpu_box at {w}x{h}:\n{txt}");
        }
    }

    // Color-coding check at 120x60: cool E-cluster (35°C) and hot P-cluster (82°C) get distinct temp foreground colors
    s.resize(120, 60);
    s.clear();
    st.draw(&mut s);
    let lines = screen_lines(&s);
    let sum_y = lines.iter().position(|l| l.contains("E 7% 35°C P 1% 82°C")).expect("summary row");
    let e_x = lines[sum_y][..lines[sum_y].find("35°C").unwrap()].chars().count();
    let p_x = lines[sum_y][..lines[sum_y].find("82°C").unwrap()].chars().count();
    assert_ne!(s.back[sum_y * s.w + e_x].st.fg, s.back[sum_y * s.w + p_x].st.fg, "35°C and 82°C should have distinct temp gradient colors");

    // Solo CPU panel across widths: shows cluster temps in both inner panel border and CPU Telemetry strip
    st.focus_panel = Some(BOX_CPU);
    for (w, h) in [(120, 40), (100, 32), (80, 32), (60, 32), (52, 32), (50, 32)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped in solo CPU at {w}x{h}");
        let txt = screen_lines(&s).join("\n");
        assert!(txt.contains("E 7% 35°C P 1% 82°C"), "expected cluster temps in solo CPU at {w}x{h}:\n{txt}");
        if w >= 100 {
            assert!(
                txt.contains("E-cores 7% 2.50 GHz 35°C") && txt.contains("P-cores 1% 2.00 GHz 82°C"),
                "expected cluster temps in solo CPU Telemetry strip at {w}x{h}:\n{txt}"
            );
        }
    }

    // 3-tier E/S/P cluster temps degrade gracefully at tight 44-col inner panel (box w=94 -> max_panel=44)
    st.focus_panel = None;
    let mut tri_series = series.clone();
    tri_series.push(("cpu.s", 1, 15));
    tri_series.push(("t.cpu.s", 1, 58));
    st.dir.set_all(tri_series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in tri_series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    s.resize(94, 24);
    s.clear();
    s.clipped = 0;
    let mut hits = Hits::default();
    let mut graphs = GraphZones::default();
    cpu::cpu_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 94, h: 24 }, false, true, false, &mut hits, &mut graphs);
    assert_eq!(s.clipped, 0);
    let tri_txt = screen_lines(&s).join("\n");
    assert!(tri_txt.contains("E 7% 35°C S 15% 58°C P 1% 82°C"), "expected 3-tier cluster temps even in tight 44-col panel:\n{tri_txt}");

    // 3-tier narrow 24-col box falls back to temp-only "E 35°C S 58°C P 82°C" instead of losing temps
    s.resize(24, 24);
    s.clear();
    s.clipped = 0;
    let mut hits = Hits::default();
    let mut graphs = GraphZones::default();
    cpu::cpu_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 24, h: 24 }, true, true, false, &mut hits, &mut graphs);
    assert_eq!(s.clipped, 0);
    let tri_narrow = screen_lines(&s).join("\n");
    assert!(tri_narrow.contains("E 35°C S 58°C P 82°C"), "expected temp-only 3-tier fallback at 24 cols:\n{tri_narrow}");

    // Solo CPU strip keeps Thermal critical visible when narrow width (80 cols) would crowd it out with optional cluster temps
    let mut crit_series = series.clone();
    for entry in &mut crit_series {
        if entry.0 == "thermal" {
            entry.2 = 3;
        }
    }
    st.dir.set_all(crit_series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in crit_series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    s.resize(80, 24);
    s.clear();
    s.clipped = 0;
    let mut hits = Hits::default();
    let mut graphs = GraphZones::default();
    cpu::cpu_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 80, h: 24 }, false, true, true, &mut hits, &mut graphs);
    assert_eq!(s.clipped, 0);
    let crit_solo = screen_lines(&s).join("\n");
    assert!(crit_solo.contains("Thermal critical"), "optional cluster temps must not crowd out Thermal critical:\n{crit_solo}");

    // Registered-but-MISSING t.c.0 does not hide cluster temps; live t.c.1 suppresses them
    let mut missing_c0 = series.clone();
    missing_c0.push(("t.c.0", 1, crate::series::MISSING));
    st.dir.set_all(missing_c0.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in missing_c0.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    s.resize(120, 60);
    s.clear();
    st.draw(&mut s);
    let miss_txt = screen_lines(&s).join("\n");
    assert!(miss_txt.contains("E 7% 35°C P 1% 82°C"), "MISSING t.c.0 must not suppress cluster temps:\n{miss_txt}");

    let mut live_c1 = series.clone();
    live_c1.push(("t.c.1", 1, 44));
    st.dir.set_all(live_c1.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in live_c1.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    s.resize(120, 60);
    s.clear();
    st.draw(&mut s);
    let c1_txt = screen_lines(&s).join("\n");
    assert!(!c1_txt.contains("E 7% 35°C"), "live t.c.1 must suppress cluster temps:\n{c1_txt}");

    // When per-core t.c.0 IS present (e.g. Apple Silicon / Linux Zenbook), suppress redundant cluster temps
    let mut with_core_temps = series.clone();
    with_core_temps.push(("t.c.0", 1, 44));
    st.dir.set_all(with_core_temps.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in with_core_temps.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.tracks.sync(&st.dir.names);
    s.resize(120, 60);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let ct_txt = screen_lines(&s).join("\n");
    assert!(ct_txt.contains("E 7% P 1% · max E0 9%"), "expected clean summary without cluster temps when t.c.0 exists:\n{ct_txt}");
    assert!(!ct_txt.contains("E 7% 35°C"), "must not clutter summary with cluster temps when t.c.0 exists:\n{ct_txt}");
    st.focus_panel = Some(BOX_CPU);
    s.resize(120, 40);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let ct_solo = screen_lines(&s).join("\n");
    assert!(ct_solo.contains("E-cores 7% · 2.50 GHz"), "solo strip should keep standard format when t.c.0 exists:\n{ct_solo}");
    assert!(!ct_solo.contains("E-cores 7% 2.50 GHz 35°C"), "must not show cluster temps in solo strip when t.c.0 exists:\n{ct_solo}");

    // When show_coretemp = false, hide cluster temps even without t.c.0
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.focus_panel = None;
    let mut no_ct_opts = *st.look.opts();
    no_ct_opts.coretemp = false;
    st.look.set_opts(no_ct_opts);
    s.resize(120, 60);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let no_ct = screen_lines(&s).join("\n");
    assert!(no_ct.contains("E 7% P 1% · max E0 9%"), "expected summary without cluster temps when coretemp=false:\n{no_ct}");
    assert!(!no_ct.contains("E 7% 35°C"), "must hide cluster temps when coretemp=false:\n{no_ct}");
}

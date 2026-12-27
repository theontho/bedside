use super::*;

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
    let out = s.frame_text();
    assert!(out.contains("⁵power"), "power box missing:\n{out}");
    assert!(out.contains("6.8W total · battery"), "battery total missing:\n{out}");
    assert!(out.contains("at 6.8W") && !out.contains("wall est."), "cost line should not add desktop baseline:\n{out}");
    assert!(st.graphs.items.iter().any(|z| z.kind == GraphKind::Power), "power graph zone missing");

    // On AC charging without calibration: shows +24W in the corner, "+24W · charging" + Charge bar.
    st.dir.vals[6] = 245; // +24.5W charging
    st.dir.vals[8] = 1; // ac=1
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let out_ac = s.frame_text();
    assert!(out_ac.contains("↯+24W") && out_ac.contains("+24W · charging") && out_ac.contains("Charge"), "AC charging view:\n{out_ac}");

    // On AC with self-calibrated power_est in INFO: shows ≈ estimated watts in corner & power box + Charge bar.
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}power_est=4.5,40.0\n").as_bytes());
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let out_est = s.frame_text();
    // cpu=12% -> 4.5 + 40*0.12 = 9.3W
    assert!(out_est.contains("↯≈9.3W") && out_est.contains("≈9.3W total · est. from battery") && out_est.contains("Charge"), "AC estimated view:\n{out_est}");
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
    let all = s.frame_text();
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
fn disk_box_shows_smart_zfs_and_md_health() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    for (k, v) in [("d.nvme0.health", 0), ("d.nvme0.wear", 8), ("d.sda.health", 1), ("d.sda.err", 3)] {
        st.dir.set(k, 1, v);
    }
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
    let txt = s.frame_text();
    assert!(txt.contains("ok 8%w"), "expected NVMe SMART badge via nvme0n1 -> nvme0:\n{txt}");
    assert!(txt.contains("SMART WARN"), "expected SMART WARN badge on sda:\n{txt}");
    assert!(txt.contains("ZFS tank:DEGRADED") && txt.contains("md md0:raid1 2/2 clean"), "expected unshown pool/md health summary:\n{txt}");

    st.info.set(format!("{base_info}smart.nvme0=ok\nsmart.sda=warn(0x04)\nzfs.root=ONLINE\nzfs.tank=DEGRADED\n").as_bytes());
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt2 = s.frame_text();
    assert!(txt2.contains("ZFS ONLINE"), "expected ZFS ONLINE badge:\n{txt2}");
}

#[test]
fn proc_box_renders_recorded_top_history_cgroups_and_drive_sensors() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    fake_panels(&mut st);
    for (k, v, sc) in [("cg.docker.cpu", 420, 10), ("cg.docker.mem", 512, 1), ("cg.docker.r", 2, 1), ("cg.docker.w", 1, 1)] {
        st.dir.set(k, sc, v);
    }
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
    let live_txt = s.frame_text();
    assert!(
        live_txt.contains("Units") && live_txt.contains("6761h") && live_txt.contains("DEGRADED"),
        "expected Units tag, hours unit, and DEGRADED status:\n{live_txt}"
    );

    // `U` toggles cgroup unit history view; Esc exits it.
    assert!(st.on_keys(b"U"));
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let cg_txt = s.frame_text();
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
    let hist_txt = s.frame_text();
    assert!(hist_txt.contains("hist 1h (2)") && hist_txt.contains("train.py"), "expected aggregated top history:\n{hist_txt}");

    assert!(st.on_keys(b"V"));
    assert_eq!(st.pv.hist_sort, 3);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let gpu_txt = s.frame_text();
    assert!(gpu_txt.contains("Gpu%") && gpu_txt.contains("94.0"), "expected GPU sort columns in top history:\n{gpu_txt}");

    st.hover = Some(crate::tui::input::GraphHover { kind: GraphKind::Cpu, col: 0 });
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let hov_txt = s.frame_text();
    let tm0 = sys::local_tm(1_700_000_000);
    let clock0 = format!("{:02}:{:02}", tm0.hour, tm0.min);
    assert!(
        hov_txt.contains(&format!("hist {clock0}")) && hov_txt.contains("train.py") && !hov_txt.contains("rsync"),
        "expected single hovered snapshot:\n{hov_txt}"
    );
}

const X2_PARITY_INFO: &[u8] = b"os=windows\nhost=win-zenbook\ncpu=Snapdragon X2 Elite X2E88100\ncores=18\ncores.e=6\ncores.types=EEEEEEPPPPPPPPPPPP\n\
gpu.g0=Qualcomm Adreno X2-90\ngpu_series.g0=qualcomm,g0.u,g0.mem,g0.memt,p.gpu,g0.t\n\
npu=Qualcomm Hexagon NPU\n";

fn seed_x2_elite(
    st: &mut State,
    info: &[u8],
    overrides: &[(&'static str, u32, i64)],
    core_e: i64,
    core_p: i64,
    track_pushes: usize,
) -> Vec<(&'static str, u32, i64)> {
    const CORES: [&str; 18] =
        ["c.0", "c.1", "c.2", "c.3", "c.4", "c.5", "c.6", "c.7", "c.8", "c.9", "c.10", "c.11", "c.12", "c.13", "c.14", "c.15", "c.16", "c.17"];
    st.info.set(info);
    let mut series: Vec<(&'static str, u32, i64)> = vec![
        ("cpu", 10, 30),
        ("cpu.e", 1, core_e),
        ("cpu.p", 1, core_p),
        ("cpu.max", 10, 90),
        ("cpu.mhz", 1, 2200),
        ("load1", 100, 175),
        ("mem.total", 1, 16007),
        ("mem.used", 1, 10000),
        ("mem.avail", 1, 6007),
        ("g0.u", 1, 0),
        ("g0.mem", 1, 147),
        ("g0.memt", 1, 8131),
        ("npu.u", 1, 0),
        ("npu.mem", 1, 591),
        ("npu.memt", 1, 8003),
        ("p.sys", 10, 31),
        ("p.cpu", 10, 7),
    ];
    for &(k, sc, v) in overrides {
        if let Some(slot) = series.iter_mut().find(|s| s.0 == k) {
            *slot = (k, sc, v);
        } else {
            series.push((k, sc, v));
        }
    }
    for (i, &cn) in CORES.iter().enumerate() {
        series.push((cn, 1, if i < 6 { core_e } else { core_p }));
    }
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.tracks.sync(&st.dir.names);
    for _ in 0..track_pushes {
        let dir = &st.dir;
        st.tracks.push(&|n| dir.get(n));
    }
    series
}

#[test]
fn windows_arm64_x2_renders_ep_clusters_igpu_power_and_npu_row() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    seed_x2_elite(
        &mut st,
        b"os=windows\nhost=zenbook\ncpu=Snapdragon X2 Elite X2E88100\ncores=18\ncores.e=6\n\
gpu.g0=Qualcomm(R) Adreno(TM) X2-90 GPU\ngpu_series.g0=qualcomm,g0.u,g0.mem,g0.memt,p.gpu,\n\
npu=Qualcomm Hexagon NPU\n",
        &[
            ("cpu", 10, 145),
            ("cpu.max", 10, 610),
            ("cpu.mhz", 1, 3200),
            ("load1", 100, 210),
            ("mem.used", 1, 9000),
            ("mem.avail", 1, 7007),
            ("g0.u", 1, 18),
            ("g0.mem", 1, 205),
            ("npu.u", 1, 42),
            ("npu.mem", 1, 474),
            ("p.sys", 10, 82),
            ("p.cpu", 10, 18),
            ("p.gpu", 10, 9),
            ("p.npu", 10, 12),
            ("p.dram", 10, 4),
        ],
        25,
        8,
        1,
    );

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
    let txt = s.frame_text();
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
    let nhtxt = s.frame_text();
    assert!(nhtxt.contains("NPU 42%"), "expected NPU hover readout:\n{nhtxt}");
}

#[test]
fn hybrid_core_labels_support_ep_eps_and_p_first_layouts() {
    let cfg = Config::default();
    let mut s = Screen::default();

    // 1. 3-tier E/S/P via cores.e / cores.s: labels, summary, narrow tags, and CoreCpu(4) hover.
    let mut st = fake_state(&cfg, true);
    st.info.set(b"os=macos\nhost=m6\ncpu=Apple M6 Max\ncores=12\ncores.e=4\ncores.s=4\n");
    let mut series: Vec<(String, u32, i64)> =
        vec![("cpu", 10, 420), ("cpu.e", 1, 15), ("cpu.s", 1, 85), ("cpu.p", 1, 40), ("mem.total", 1, 65536), ("mem.used", 1, 20000), ("mem.avail", 1, 45536)]
            .into_iter()
            .map(|(n, sc, v)| (n.into(), sc, v))
            .collect();
    series.extend((0..12).map(|i| {
        (
            format!("c.{i}"),
            1,
            if i < 4 {
                15
            } else if i < 8 {
                85
            } else {
                40
            },
        )
    }));
    st.dir.set_all(series.iter().map(|(n, sc, _)| (n.as_str(), *sc)));
    for (i, (_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = *v;
    }
    st.tracks.sync(&st.dir.names);
    let dir = &st.dir;
    st.tracks.push(&|n| dir.get(n));

    s.resize(160, 44);
    st.draw(&mut s);
    let txt = s.frame_text();
    assert!(txt.contains("E0 ") && txt.contains("S4 ") && txt.contains("P8 ") && txt.contains("E 15% S 85% P 40%") && txt.contains("max S4"), "{txt}");
    let z = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::CoreCpu(4)).expect("CoreCpu(4) zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", z.x + z.w, z.y + 1).as_bytes()));
    st.draw(&mut s);
    assert!(s.frame_text().contains("S4 85%"));

    // 2. Explicit 3-tier cores.types=EEEEPPPPSS draws dual narrow cluster breaks.
    let mut tri = fake_state(&cfg, false);
    tri.info.set(b"host=tri\nos=linux\ncpu=TriCluster\ncores=10\ncores.types=EEEEPPPPSS\nboot=1700000000\n");
    let mut tnames: Vec<String> = ["cpu", "cpu.e", "cpu.p", "cpu.s", "mem.total", "mem.used", "mem.avail"].into_iter().map(String::from).collect();
    tnames.extend((0..10).map(|i| format!("c.{i}")));
    tri.dir.set_all(tnames.iter().map(|n| (n.as_str(), 1)));
    tri.dir.vals = vec![25, 12, 30, 75, 16000, 4000, 12000, 10, 14, 11, 13, 25, 35, 28, 32, 80, 70];
    tri.tracks.sync(&tri.dir.names);
    assert_eq!((0..10).map(|i| cpu::core_label(&tri, i).to_string()).collect::<Vec<_>>(), ["E0", "E1", "E2", "E3", "P4", "P5", "P6", "P7", "S8", "S9"]);
    s.resize(80, 40);
    s.clear();
    tri.draw(&mut s);
    assert!(s.frame_text().contains("E 10 14 11 13 │ P 25 35 28 32 │ S 80 70"));

    // 3. P-first Intel Hybrid via cores.types (P0..P3, E4..E7) & overflowing remote counts fall back safely.
    let mut intel = fake_state(&cfg, false);
    assert!(core_summary_fit(&intel, 8, 40).contains("max c"));
    intel.info.set(b"os=windows\nhost=x86\ncpu=Intel Core Ultra\ncores=8\ncores.types=PPPPEEEE\n");
    assert_eq!((0..8).map(|i| cpu::core_label(&intel, i).to_string()).collect::<Vec<_>>(), ["P0", "P1", "P2", "P3", "E4", "E5", "E6", "E7"]);
    intel.info.set(b"os=linux\nhost=bad\ncpu=Test\ncores=8\ncores.e=1e30\ncores.p=1e30\ncores.s=1\n");
    assert_eq!((cpu::core_kind(&intel, 0, 8), cpu::core_kind(&intel, 7, 8)), ('C', 'C'));
}

#[test]
fn apple_silicon_tier_clocks_ane_media_mem_bw_and_core_wrap() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, true);
    st.info.set(b"host=mac-mini-m6\nos=macos\ncpu=Apple M6\ncores=12\ncores.e=6\ncores.s=2\ngpu.m0=Apple M6 GPU\n");
    with_series(
        &mut st,
        &[
            ("cpu.e", 12.0, 1),
            ("cpu.p", 34.0, 1),
            ("cpu.s", 88.0, 1),
            ("cpu.mhz", 1800.0, 1),
            ("cpu.e.mhz", 1000.0, 1),
            ("cpu.s.mhz", 3200.0, 1),
            ("cpu.p.mhz", 2400.0, 1),
            ("ane.u", 42.0, 1),
            ("p.ane", 1.8, 10),
            ("media.enc", 15.0, 1),
            ("media.dec", 30.0, 1),
            ("mem.bw", 96.8, 10),
        ],
    );
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, true, 56, 8), "E 1.0 S 3.2 P 2.4 GHz");
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, true, 24, 8), "1.8 GHz");
    assert_eq!(&*cpu::cpu_freq_tag(&st.dir, false, 56, 8), "");

    let mut ms = Screen::default();
    ms.resize(120, 48);
    ms.clipped = 0;
    st.draw(&mut ms);
    assert_eq!(ms.clipped, 0);
    let rendered = ms.frame_text();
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
        let lines = s.lines();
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

fn seed_cluster_temp_state(cfg: &Config) -> (State<'_>, Vec<(&'static str, u32, i64)>) {
    let mut st = fake_state(cfg, false);
    let series = seed_x2_elite(
        &mut st,
        X2_PARITY_INFO,
        &[
            ("cpu", 10, 80),
            ("cpu.nbusy", 1, 0),
            ("cpu.e.mhz", 1, 2500),
            ("cpu.p.mhz", 1, 2000),
            ("load1", 100, 120),
            ("load5", 100, 95),
            ("load15", 100, 80),
            ("t.cpu", 1, 82),
            ("t.cpu.e", 1, 35),
            ("t.cpu.p", 1, 82),
            ("thermal", 1, 0),
            ("g0.t", 1, 41),
            ("t.npu", 1, 40),
            ("p.sys", 10, 34),
        ],
        7,
        1,
        4,
    );
    (st, series)
}

#[test]
fn cpu_cluster_temps_render_across_desktop_narrow_and_solo_widths() {
    let cfg = Config::default();
    let (mut st, _) = seed_cluster_temp_state(&cfg);
    let mut s = Screen::default();

    // Sweep desktop and narrow dashboard widths: zero clipping everywhere; desktop views show bottom border tag
    for (w, h) in [(120, 60), (100, 44), (80, 40), (60, 40), (52, 40), (50, 40), (24, 24), (16, 20)] {
        s.resize(w, h);
        s.clear();
        s.clipped = 0;
        st.draw(&mut s);
        assert_eq!(s.clipped, 0, "clipped in normal view at {w}x{h}");
        let txt = s.frame_text();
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
        let txt = s.frame_text();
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
    let lines = s.lines();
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
        let txt = s.frame_text();
        assert!(txt.contains("E 7% 35°C P 1% 82°C"), "expected cluster temps in solo CPU at {w}x{h}:\n{txt}");
        if w >= 100 {
            assert!(
                txt.contains("E-cores 7% 2.50 GHz 35°C") && txt.contains("P-cores 1% 2.00 GHz 82°C"),
                "expected cluster temps in solo CPU Telemetry strip at {w}x{h}:\n{txt}"
            );
        }
    }
}

#[test]
fn cpu_cluster_temps_hide_when_per_core_temps_or_coretemp_off() {
    let cfg = Config::default();
    let (mut st, series) = seed_cluster_temp_state(&cfg);
    let mut s = Screen::default();

    // Registered-but-MISSING t.c.0 does not hide cluster temps
    st.dir.set("t.c.0", 1, crate::series::MISSING);
    s.resize(120, 60);
    st.draw(&mut s);
    assert!(s.frame_text().contains("E 7% 35°C P 1% 82°C"), "MISSING t.c.0 must not suppress cluster temps");

    // Live per-core temp suppresses cluster temps in both desktop summary and solo strip
    st.dir.set("t.c.0", 1, 44);
    st.tracks.sync(&st.dir.names);
    s.clear();
    st.draw(&mut s);
    let ct_txt = s.frame_text();
    assert!(ct_txt.contains("E 7% P 1% · max E0 9%") && !ct_txt.contains("E 7% 35°C"), "{ct_txt}");

    st.focus_panel = Some(BOX_CPU);
    s.resize(120, 40);
    s.clear();
    st.draw(&mut s);
    let ct_solo = s.frame_text();
    assert!(ct_solo.contains("E-cores 7% · 2.50 GHz") && !ct_solo.contains("E-cores 7% 2.50 GHz 35°C"), "{ct_solo}");

    // When show_coretemp = false, hide cluster temps even without per-core temps
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.focus_panel = None;
    st.look.update_opts(|o| o.coretemp = false);
    s.resize(120, 60);
    s.clear();
    st.draw(&mut s);
    let no_ct = s.frame_text();
    assert!(no_ct.contains("E 7% P 1% · max E0 9%") && !no_ct.contains("E 7% 35°C"), "{no_ct}");
}

/// TUI-085: `draw_sensors_compact` must preserve top-urgency `Value::Text` drive/RAID
/// warnings instead of filtering them out with `number().is_some()`.
#[test]
fn compact_sensors_box_shows_drive_raid_text_warnings() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.info.set(b"host=nas\nos=linux\ncpu=Test CPU\ncores=4\nsensors=1\n");
    st.pv.on_sensors(b"t=1\n\ncpu\tCPU\tC\t51.0\t-\ndrives\tmd0\ttext\tDEGRADED\t-\ndrives\tnvme0\tC\t42.0\t-\n");
    // Compact sensors box height (3 inner rows with 2 groups forces compact mode)
    let mut s = Screen::default();
    s.resize(44, 5);
    s.clipped = 0;
    let cx = Ctx::DEFAULT;
    crate::tui::panels::sensors_box(&mut st, &cx, &mut s, Rect { x: 0, y: 0, w: 44, h: 5 }, false);
    assert_eq!(s.clipped, 0);
    let out = s.frame_text();
    assert!(out.contains("drives") && out.contains("DEGRADED"), "compact sensors box dropped DEGRADED warning:\n{out}");
}

/// Excluded filesystem on a 1-disk host without `fs.<label>.dev` metadata must
/// not leak the sole disk back as a `DiskKind::Bare` row.
#[test]
fn excluded_fs_does_not_leak_sole_disk_as_bare() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.have_data = true;
    st.hosts.push(Host::new("local", ""));
    st.info.set(b"host=solo\nos=linux\ncpu=Test\ncores=2\nfs.root=/\n");
    st.dir.set_all([("cpu", 1), ("fs.root.size", 1), ("fs.root.used", 1), ("d.nvme0n1.u", 1), ("d.nvme0n1.r", 1), ("d.nvme0n1.w", 1)].into_iter());
    st.dir.vals.copy_from_slice(&[10, 500_000, 100_000, 25, 1024, 512]);
    st.tracks.sync(&st.dir.names);
    let to = btheme::TextOpts { disks_filter: "exclude=root".into(), ..Default::default() };
    st.look.apply_config_in::<String, String>(*st.look.opts(), to, &[], None);
    let mut s = Screen::default();
    s.resize(60, 12);
    s.clipped = 0;
    let cx = Ctx::DEFAULT;
    io::disk_box(&st, &cx, &mut s, Rect { x: 0, y: 0, w: 60, h: 10 }, &mut Hits::default(), &mut GraphZones::default());
    assert_eq!(s.clipped, 0);
    let out = s.frame_text();
    assert!(!out.contains("nvme0n1") && !out.contains("root") && out.contains("no filesystems"), "sole disk leaked as bare entry:\n{out}");
}

/// TUI-017: single-disk host with no filesystems shows bare disk I/O entry, not "no filesystems".
#[test]
fn bare_single_disk_without_filesystems_shows_io_entry() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.have_data = true;
    st.hosts.push(Host::new("local", ""));
    st.info.set(b"host=raw\nos=linux\ncpu=Test\ncores=2\n");
    st.dir.set_all([("cpu", 1), ("d.nvme0n1.u", 1), ("d.nvme0n1.r", 1), ("d.nvme0n1.w", 1)].into_iter());
    st.dir.vals.copy_from_slice(&[10, 25, 1024, 512]);
    st.tracks.sync(&st.dir.names);
    let mut s = Screen::default();
    s.resize(60, 12);
    s.clipped = 0;
    io::disk_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 60, h: 10 }, &mut Hits::default(), &mut GraphZones::default());
    assert_eq!(s.clipped, 0);
    let out = s.frame_text();
    assert!(out.contains("nvme0n1") && !out.contains("no filesystems"), "{out}");
}

/// TUI-019: `psi.mem` without `psi.io` does not fabricate "io 0%".
#[test]
fn psi_mem_without_psi_io_does_not_fabricate_zero_io() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    with_series(&mut st, &[("psi.mem", 12.0, 1)]);
    let mut s = Screen::default();
    s.resize(80, 14);
    mem::mem_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 80, h: 14 }, &mut Hits::default(), &mut GraphZones::default());
    let out = s.frame_text();
    assert!(out.contains("memory pressure 12% stalled") && !out.contains("io 0%"), "{out}");
}

/// TUI-021: Windows `mem_split` plots Compressed (`mem.comp`) instead of empty Zram.
#[test]
fn windows_mem_split_plots_compressed_instead_of_zram() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    st.info.set(b"host=win\nos=windows\ncpu=Test\ncores=4\n");
    st.mem_split = true;
    with_series(&mut st, &[("mem.comp", 512.0, 1)]);
    let mut s = Screen::default();
    s.resize(80, 20);
    mem::mem_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 80, h: 20 }, &mut Hits::default(), &mut GraphZones::default());
    let out = s.frame_text();
    assert!(out.contains("Compressed:") && !out.contains("Zram:"), "{out}");
}

/// TUI-023: zero power total / zero GPU power limit never renders `NaN%`, `inf`, or `of 0W`.
#[test]
fn zero_power_total_and_zero_gpu_limit_render_cleanly() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.have_data = true;
    st.hosts.push(Host::new("local", ""));
    st.info.set(b"host=zero\nos=linux\ncpu=Test\ncores=2\ngpu.g0=RTX\n");
    st.dir.set_all([("p.pkg", 10), ("g0.pw", 10), ("g0.pl", 10)].into_iter());
    st.dir.vals.copy_from_slice(&[0, 0, 0]);
    let mut s = Screen::default();
    s.resize(60, 10);
    s.clipped = 0;
    let pw = st.power(&|n| st.dir.get(n));
    power_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 60, h: 10 }, &pw, &mut Hits::default(), &mut GraphZones::default());
    assert_eq!(s.clipped, 0);
    let out = s.frame_text();
    assert!(!out.contains("NaN") && !out.contains("inf") && !out.contains("of 0W"), "power_box rendered bogus zero limit/ratio:\n{out}");
}

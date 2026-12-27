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
            let row = s.lines().into_iter().find(|l| l.contains("Under-voltage"));
            let row = row.unwrap_or_else(|| panic!("no under-voltage row at {w}x{h}"));
            let after = row.split("Under-voltage").nth(1).unwrap();
            assert!(after.trim_start().starts_with(want), "{w}x{h}: {row:?}");
        }
    }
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
            eprintln!("--- gpu-box {w}x{h}\n{}", s.frame_text());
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
        assert!(screen_has(&s, want), "{want}\n{}", s.frame_text());
    }
    // 80x24: the core panel has no room to spare, the extras go first
    s.resize(80, 24);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "Load avg: 64.04"), "{}", s.frame_text());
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
    assert_eq!(s.row_text(0).trim_end(), "pressure  cpu 76%  mem 3%  io 4%");
    // wide: the largest stall and the "full" shares that are not zero
    s.resize(100, 1);
    s.clear();
    let r = Rect { x: 0, y: 0, w: 100, h: 1 };
    assert_eq!(draw_parts(&mut s, Ctx::DEFAULT.reg(r), &parts, 2, true), parts.len());
    assert_eq!(s.row_text(0).trim(), "pressure  cpu 76%  mem 3%  io 4%  stall cpu 758ms/s  full mem 3%");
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
    assert!(screen_has(&s, "total ▲▼ Apple M1 Pro GPU"), "{:#?}", s.lines());
    assert!(!screen_has(&s, "gpu-totals"));
    let (row, _) = find(&s, "GPU ■").unwrap();
    assert!(row.contains("│Apple M1 Pro GPU ■"), "{row}");
    // narrow: the divider and the row still name it
    s.resize(80, 24);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "▲▼ Apple M1 Pro GPU"), "{:#?}", s.lines());
    assert!(screen_has(&s, "M1 Pro GPU ■"), "{:#?}", s.lines());
    // too narrow for the model and a meter: "GPU"
    s.resize(20, 24);
    s.clear();
    st.draw(&mut s);
    assert!(s.lines().iter().any(|l| l.starts_with("GPU ■")) && !screen_has(&s, "M1 Pro"), "{:#?}", s.lines());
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
        let lines = s.lines();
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
    assert!(screen_has(&s, "⁸gpu") && screen_has(&s, "NVIDIA GeForce RTX 3090"), "{:#?}", s.lines());
    // and the ticker labels its row
    st.panel_show[BOX_GPU] = None;
    s.resize(60, 5);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "RTX 3090 ■"), "{:#?}", s.lines());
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
    let txt = s.frame_text();
    assert!(txt.contains("↯≈3.2W"), "expected squiggly CPU/header power tag:\n{txt}");
    assert!(txt.contains("≈3.2W total · board (est.)"), "expected power box est header:\n{txt}");
    assert!(txt.contains("at ≈3.2W wall est."), "expected cost line without +30W baseline:\n{txt}");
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
fn windows_arm64_x2_parity_shows_gpu_subline_temp_sparkline_and_npu_temp() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    seed_x2_elite(
        &mut st,
        X2_PARITY_INFO,
        &[
            ("cpu.e.mhz", 1, 2500),
            ("cpu.p.mhz", 1, 2000),
            ("t.cpu", 1, 48),
            ("g0.t", 1, 47),
            ("g0.sm", 1, 310),
            ("g0.dec", 1, 0),
            ("t.npu", 1, 52),
            ("p.gpu", 10, 0),
            ("p.npu", 10, 0),
            ("p.dram", 10, 1),
        ],
        7,
        1,
        8,
    );

    let mut s = Screen::default();
    // Tall 2-column layout (in_r.h >= 16: matches Zenbook terminal where GPU detail subline fits)
    s.resize(120, 60);
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = s.frame_text();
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

    // 1. Homogeneous CPU keeps C0..CN and max cN; 2-tier E/P preserves max E when no core >= 90%.
    let linux_st = fake_state(&cfg, false);
    assert_eq!(&*cpu::core_label(&linux_st, 0), "C0");
    assert!(core_summary_fit(&linux_st, 8, 40).contains("max c"));
    let mut mac_st = fake_state(&cfg, true);
    for v in &mut mac_st.dir.vals {
        *v = (*v).min(60);
    }
    assert!(core_summary_fit(&mac_st, 10, 20).contains("max E"));
    assert_eq!(&*cpu::core_label(&mac_st, 0), "E0");
    assert_eq!(&*cpu::core_label(&mac_st, 1), "E1");
    assert_eq!(&*cpu::core_label(&mac_st, 2), "P2");

    // 2. 3-tier E/S/P via cores.e / cores.s (Apple M6): labels, summary, narrow cluster tags, and CoreCpu(4) hover.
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
    let txt = s.frame_text();
    assert!(txt.contains("E0 ") && txt.contains("E3 "), "expected E0..E3:\n{txt}");
    assert!(txt.contains("S4 ") && txt.contains("S7 "), "expected S4..S7:\n{txt}");
    assert!(txt.contains("P8 ") && txt.contains("P11"), "expected P8..P11:\n{txt}");
    assert!(txt.contains("E 15% S 85% P 40%"), "expected E/S/P summary:\n{txt}");
    assert!(txt.contains("max S4"), "expected S-core max label:\n{txt}");

    // Narrow layout renders E | S | P cluster tags without clipping.
    s.resize(50, 32);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let ntxt = s.frame_text();
    assert!(ntxt.contains("E 15") && ntxt.contains("S 85") && ntxt.contains("P 40"), "expected narrow E/S/P tags:\n{ntxt}");

    // Hover on CoreCpu(4) uses S4 instead of C4.
    s.resize(160, 44);
    st.draw(&mut s);
    let z = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::CoreCpu(4)).expect("CoreCpu(4) zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", z.x + z.w, z.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let htxt = s.frame_text();
    assert!(htxt.contains("S4 85%"), "expected S4 hover label:\n{htxt}");

    // 3. Explicit 3-tier cores.types=EEEEPPPPSS draws dual narrow cluster breaks.
    let mut tri = State::new(&cfg);
    tri.build = crate::sys::Build { dev: false, label: "", bar: "", ..crate::sys::BUILD };
    tri.prefill_ns = 100_000_000;
    tri.hosts.push(Host { name: "local".into(), addr: "/nonexistent".into(), ..Default::default() });
    let mut tnames: Vec<String> = ["cpu", "cpu.e", "cpu.p", "cpu.s", "mem.total", "mem.used", "mem.avail"].into_iter().map(String::from).collect();
    tnames.extend((0..10).map(|i| format!("c.{i}")));
    tri.dir.set_all(tnames.iter().map(|n| (n.as_str(), 1)));
    tri.dir.vals = vec![25, 12, 30, 75, 16000, 4000, 12000, 10, 14, 11, 13, 25, 35, 28, 32, 80, 70];
    tri.info.set(b"host=tri\nos=linux\ncpu=TriCluster\ncores=10\ncores.types=EEEEPPPPSS\nboot=1700000000\n");
    tri.tracks.sync(&tri.dir.names);
    tri.have_data = true;
    tri.hist_upto = Some(sys::now());
    let got: Vec<String> = (0..10).map(|i| cpu::core_label(&tri, i).to_string()).collect();
    assert_eq!(got, ["E0", "E1", "E2", "E3", "P4", "P5", "P6", "P7", "S8", "S9"]);
    s.resize(80, 40);
    tri.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let tri_narrow = s.frame_text();
    assert!(tri_narrow.contains("E 10 14 11 13 │ P 25 35 28 32 │ S 80 70"), "missing dual cluster breaks:\n{tri_narrow}");

    // 4. P-first Intel Hybrid via cores.types (P0..P3, E4..E7).
    let mut intel = fake_state(&cfg, false);
    intel.info.set(b"os=windows\nhost=x86\ncpu=Intel Core Ultra\ncores=8\ncores.types=PPPPEEEE\n");
    let intel_labels: Vec<String> = (0..8).map(|i| cpu::core_label(&intel, i).to_string()).collect();
    assert_eq!(intel_labels, ["P0", "P1", "P2", "P3", "E4", "E5", "E6", "E7"]);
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
    let itxt = s.frame_text();
    assert!(itxt.contains("P0 ") && itxt.contains("P3 ") && itxt.contains("E4 ") && itxt.contains("E7 "), "expected P-first labels:\n{itxt}");

    // 5. Overflowing remote cluster counts fall back safely without panicking.
    let mut bad = fake_state(&cfg, false);
    bad.info.set(b"os=linux\nhost=bad\ncpu=Test\ncores=8\ncores.e=1e30\ncores.p=1e30\ncores.s=1\n");
    assert_eq!(cpu::core_kind(&bad, 0, 8), 'C');
    assert_eq!(cpu::core_kind(&bad, 7, 8), 'C');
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
fn npu_row_renders_temp_and_zoom_when_present() {
    let cfg = Config::default();
    let mut st = fake_state(&cfg, false);
    for (k, v, sc) in [("npu.u", 27, 1), ("npu.mem", 512, 1), ("npu.memt", 8192, 1), ("t.npu", 36, 1), ("p.npu", 12, 10)] {
        st.dir.set(k, sc, v);
    }
    st.tracks.sync(&st.dir.names);
    let dir = &st.dir;
    st.tracks.push(&|n| dir.get(n));
    let cur = st.info.as_str().to_string();
    st.info.set(format!("{cur}npu=Qualcomm Hexagon\n").as_bytes());

    let mut s = Screen::default();
    s.resize(160, 42);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let txt = s.frame_text();
    assert!(txt.contains("NPU") && txt.contains("27%") && txt.contains("36°C"), "expected NPU util and temp:\n{txt}");

    // Hovering the NPU utilization sparkline renders a tooltip with the NPU %.
    let nz = st.graphs.items.iter().copied().find(|z| z.kind == GraphKind::NpuUtilSpark).expect("missing NpuUtilSpark zone");
    assert!(st.on_keys(format!("\x1b[<35;{};{}M", nz.x + nz.w, nz.y + 1).as_bytes()));
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let hov = s.frame_text();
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
    let zoomed = s.frame_text();
    assert!(zoomed.contains("64%"), "expected zoomed NPU %:\n{zoomed}");

    // Narrow layout also renders cleanly with zero clipping.
    st.mode = Mode::Live;
    s.resize(80, 40);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let narrow = s.frame_text();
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
fn cpu_cluster_temps_tri_tier_fallback_and_thermal_critical_priority() {
    let cfg = Config::default();
    let (mut st, series) = seed_cluster_temp_state(&cfg);
    let mut s = Screen::default();

    // 3-tier E/S/P cluster temps degrade gracefully at tight 44-col inner panel (box w=94 -> max_panel=44)
    st.dir.set("cpu.s", 1, 15);
    st.dir.set("t.cpu.s", 1, 58);
    s.resize(94, 24);
    s.clear();
    s.clipped = 0;
    let mut hits = Hits::default();
    let mut graphs = GraphZones::default();
    cpu::cpu_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 94, h: 24 }, false, true, false, &mut hits, &mut graphs);
    assert_eq!(s.clipped, 0);
    let tri_txt = s.frame_text();
    assert!(tri_txt.contains("E 7% 35°C S 15% 58°C P 1% 82°C"), "expected 3-tier cluster temps even in tight 44-col panel:\n{tri_txt}");

    // 3-tier narrow 24-col box falls back to temp-only "E 35°C S 58°C P 82°C" instead of losing temps
    s.resize(24, 24);
    s.clear();
    s.clipped = 0;
    let mut hits = Hits::default();
    let mut graphs = GraphZones::default();
    cpu::cpu_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 24, h: 24 }, true, true, false, &mut hits, &mut graphs);
    assert_eq!(s.clipped, 0);
    let tri_narrow = s.frame_text();
    assert!(tri_narrow.contains("E 35°C S 58°C P 82°C"), "expected temp-only 3-tier fallback at 24 cols:\n{tri_narrow}");

    // Solo CPU strip keeps Thermal critical visible when narrow width (80 cols) would crowd it out with optional cluster temps
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.dir.set("thermal", 1, 3);
    s.resize(80, 24);
    s.clear();
    s.clipped = 0;
    let mut hits = Hits::default();
    let mut graphs = GraphZones::default();
    cpu::cpu_box(&st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w: 80, h: 24 }, false, true, true, &mut hits, &mut graphs);
    assert_eq!(s.clipped, 0);
    let crit_solo = s.frame_text();
    assert!(crit_solo.contains("Thermal critical"), "optional cluster temps must not crowd out Thermal critical:\n{crit_solo}");
}

#[test]
fn cpu_cluster_temps_hide_when_per_core_temps_or_coretemp_off() {
    let cfg = Config::default();
    let (mut st, series) = seed_cluster_temp_state(&cfg);
    let mut s = Screen::default();

    // Registered-but-MISSING t.c.0 does not hide cluster temps
    st.dir.set("t.c.0", 1, crate::series::MISSING);
    s.resize(120, 60);
    s.clear();
    st.draw(&mut s);
    let miss_txt = s.frame_text();
    assert!(miss_txt.contains("E 7% 35°C P 1% 82°C"), "MISSING t.c.0 must not suppress cluster temps:\n{miss_txt}");

    // Live t.c.1 suppresses cluster temps
    st.dir.set("t.c.1", 1, 44);
    s.resize(120, 60);
    s.clear();
    st.draw(&mut s);
    let c1_txt = s.frame_text();
    assert!(!c1_txt.contains("E 7% 35°C"), "live t.c.1 must suppress cluster temps:\n{c1_txt}");

    // Live t.c.0 suppresses redundant cluster temps in both desktop summary and solo strip
    st.dir.set_all(series.iter().map(|&(n, sc, _)| (n, sc)));
    for (i, &(_, _, v)) in series.iter().enumerate() {
        st.dir.vals[i] = v;
    }
    st.dir.set("t.c.0", 1, 44);
    st.tracks.sync(&st.dir.names);
    s.resize(120, 60);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let ct_txt = s.frame_text();
    assert!(ct_txt.contains("E 7% P 1% · max E0 9%"), "expected clean summary without cluster temps when t.c.0 exists:\n{ct_txt}");
    assert!(!ct_txt.contains("E 7% 35°C"), "must not clutter summary with cluster temps when t.c.0 exists:\n{ct_txt}");

    st.focus_panel = Some(BOX_CPU);
    s.resize(120, 40);
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let ct_solo = s.frame_text();
    assert!(ct_solo.contains("E-cores 7% · 2.50 GHz"), "solo strip should keep standard format when t.c.0 exists:\n{ct_solo}");
    assert!(!ct_solo.contains("E-cores 7% 2.50 GHz 35°C"), "must not show cluster temps in solo strip when t.c.0 exists:\n{ct_solo}");

    // When show_coretemp = false, hide cluster temps even without per-core temps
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
    let no_ct = s.frame_text();
    assert!(no_ct.contains("E 7% P 1% · max E0 9%"), "expected summary without cluster temps when coretemp=false:\n{no_ct}");
    assert!(!no_ct.contains("E 7% 35°C"), "must hide cluster temps when coretemp=false:\n{no_ct}");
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

/// TUI-018: narrow mode==1 disk rows never clip on long labels.
#[test]
fn narrow_disk_rows_never_clip_on_long_labels() {
    let cfg = Config::default();
    let mut st = State::new(&cfg);
    st.have_data = true;
    st.hosts.push(Host::new("local", ""));
    st.info.set(b"host=narrow\nos=linux\ncpu=Test\ncores=2\n");
    st.dir.set_all(
        [
            ("fs.verylonglabel.size", 1),
            ("fs.verylonglabel.used", 1),
            ("fs.secondlabel.size", 1),
            ("fs.secondlabel.used", 1),
            ("fs.thirdlabel.size", 1),
            ("fs.thirdlabel.used", 1),
            ("fs.fourthlabel.size", 1),
            ("fs.fourthlabel.used", 1),
        ]
        .into_iter(),
    );
    st.dir.vals.copy_from_slice(&[1000, 50, 1000, 50, 1000, 50, 1000, 50]);
    let mut s = Screen::default();
    s.resize(16, 7);
    s.clipped = 0;
    let cx = Ctx { bare: true, ..Ctx::DEFAULT };
    io::disk_box(&st, &cx, &mut s, Rect { x: 0, y: 0, w: 16, h: 6 }, &mut Hits::default(), &mut GraphZones::default());
    assert_eq!(s.clipped, 0, "narrow disk mode==1 clipped:\n{}", s.frame_text());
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

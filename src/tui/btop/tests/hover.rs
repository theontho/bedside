use super::*;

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

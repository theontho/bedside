use super::*;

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
        crate::tui::panels::proc_box(&mut st, &Ctx::DEFAULT, &mut s, Rect { x: 0, y: 0, w, h: 12 }, false);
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
    st.dir.set("n.tailscale0.rx", 1, 42);
    st.dir.set("n.tailscale0.tx", 1, 79);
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
fn help_overlay_options_presets_disk_io_net_iface_temp_scale_and_base10() {
    let dir = crate::store::TmpDir::new("help-opts");
    let cfg_file = dir.0.join("config.toml");
    std::fs::write(&cfg_file, "").unwrap();
    let cfg = Config { config_path: cfg_file.clone(), ..Config::default() };
    let mut st = fake_state(&cfg, false);
    st.persist_cfg = Some(cfg_file);
    st.look.apply_config_in::<String, String>(btheme::Opts::default(), btheme::TextOpts::default(), &[], None);
    let mut s = Screen::default();
    s.resize(160, 48);

    // 1. Open `?` help overlay and toggle options + presets
    assert!(st.on_keys(b"?") && st.overlay == Overlay::Help);
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "help & options") && screen_has(&s, "Graph symbol"));

    assert!(st.on_keys(b" ") && st.look.opts().graph_symbol == graph::Symbol::Block);
    assert!(st.on_keys(b"jj ") && st.look.opts().temp_scale == btheme::TempScale::Fahrenheit);
    assert!(st.on_keys(b"j ") && st.look.opts().base_10_sizes);
    assert!(st.on_keys(b"1"));
    assert_eq!((st.panel_show[BOX_CPU], st.panel_show[BOX_MEM], st.panel_show[BOX_PROCS]), (Some(true), Some(false), Some(true)));
    assert!(st.on_keys(b"0") && st.panel_show.iter().all(Option::is_none));
    assert!(st.on_keys(b"?") && st.overlay != Overlay::Help);

    // 2. Disk I/O graph mode (`I`) and net interface cycling (`i`)
    assert!(st.on_keys(b"I") && st.disk_io_mode);
    assert!(st.on_keys(b"i") && st.net_iface.is_some());
    s.clear();
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    assert!(screen_has(&s, "°F"));

    // 3. disks_filter matching & excluding a filesystem hides its backing disk too
    for (filter, label, mount, shown) in [
        ("", "root", "/", true),
        ("/ /home/", "home", "/home", true),
        ("/ /home", "var", "/var", false),
        ("exclude=/boot", "boot", "/boot", false),
        ("/mnt/data", "data", "/mnt/data", true),
        ("exclude=/mnt/data", "data", "/mnt/data", false),
        ("/data", "data", "/mnt/data", false),
        ("/", "root", "", true),
    ] {
        assert_eq!(disks_filter_allows(filter, label, mount), shown, "{filter} on {label} at {mount}");
    }
    let mut st = fake_state(&cfg, false);
    let info = format!("{}fs.root=/\nfs.models=/srv/models\n", st.info.as_str());
    st.info.set(info.as_bytes());
    let to = btheme::TextOpts { disks_filter: "exclude=/srv/models".into(), ..Default::default() };
    st.look.apply_config_in::<String, String>(*st.look.opts(), to, &[], None);
    s.clear();
    st.draw(&mut s);
    assert!(screen_has(&s, "root") && !screen_has(&s, "models") && !screen_has(&s, "sda"));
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
    let top = s.row_text(0);
    assert!(!top.contains("DEV"), "a release has no bar");
    let build_t = crate::sys::now() - (12 * 60 + 30);
    st.build = Build { version: "0.3.0", dev: true, label: "main", bar: "main - 5abd27b", time: Some(build_t) };
    s.clear();
    s.clipped = 0;
    st.draw(&mut s);
    assert_eq!(s.clipped, 0);
    let top = s.row_text(0);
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
    let top = s.row_text(0);
    assert!(!top.contains("DEV"));
}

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
    let foot = s.row_text(23);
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
    let foot = s.row_text(23);
    assert!(foot.contains(&format!("▲ {} rows", st.vmax)) && !foot.contains('▼'), "{foot}");
    assert!(st.on_keys(b"\x1b[H"));
    assert_eq!(st.vscroll, 0);
    st.draw(&mut s);
    // sort tags scrolled out of view are not clickable
    assert!(!st.hits.has(Act::Key(b'm')));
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
    // at the top of the process list, ↑ hands off to the page scroll
    st.pv.scroll = 0;
    assert!(st.on_keys(b"\x1b[A"));
    assert_eq!(st.vscroll, st.vmax - 1);
    // phone portrait (60x40): 3-row touch dock leaves vpage == 37
    s.resize(60, 40);
    st.vscroll = 0;
    st.draw(&mut s);
    assert!(st.vmax > 0 && st.vpage == 37, "vmax={} vpage={}", st.vmax, st.vpage);
    let dock_foot = s.row_text(38);
    assert!(dock_foot.contains('▼') && !dock_foot.contains('▲'), "{dock_foot}");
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
fn panel_choices_are_saved_as_panels_in_btop_and_read_back() {
    use crate::tui::btheme;
    assert_eq!(btheme::panels_str([None; BOX_COUNT]), None);
    let mut show = [None; BOX_COUNT];
    show[BOX_PROCS] = Some(false);
    show[BOX_GPU] = Some(true);
    let v = btheme::panels_str(show).expect("not the default");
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

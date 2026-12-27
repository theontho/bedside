use super::*;

impl Linux {
    /// Map coretemp "Core K" inputs of package P to the logical CPUs whose
    /// topology says (package P, core K). AMD k10temp has no per-core value.
    pub(super) fn scan_core_temps(&mut self, reg: &mut Registry, hw: &str) {
        let dir = format!("{}/{hw}", self.hw.root);
        // package index from the device name "coretemp.P"
        let pkg: u64 = std::fs::read_link(format!("{dir}/device"))
            .ok()
            .and_then(|t| {
                let base = t.file_name()?.to_str()?.to_string();
                let dot = base.rfind('.')?;
                Some(base[dot + 1..].parse().unwrap_or(0))
            })
            .unwrap_or(0);
        // an offline CPU has no topology; the others keep their numbers
        let cpus: Vec<(usize, u64)> = parse::cpu_numbers(&sys::list_dir("/sys/devices/system/cpu"))
            .into_iter()
            .filter_map(|cpu| {
                let topo = |f: &str| sys::read_small(format!("/sys/devices/system/cpu/cpu{cpu}/topology/{f}")).and_then(|s| parse::parse_u64(&s));
                let core = topo("core_id")?;
                (topo("physical_package_id").unwrap_or(0) == pkg).then_some((cpu, core))
            })
            .collect();
        // core numbers, and with them the label files, have gaps
        for file in sys::list_dir(&dir) {
            let Some(k) = file.strip_prefix("temp").and_then(|f| f.strip_suffix("_label")) else { continue };
            let Some(core) = sys::read_small(format!("{dir}/{file}")).and_then(|l| parse::core_label(&l)) else { continue };
            if self.ct_files.len() == MAX_CORETEMPS {
                self.truncate("core temperatures", MAX_CORETEMPS);
                return;
            }
            let Some(f) = open(format!("{dir}/temp{k}_input")) else { continue };
            let slot = self.ct_files.len();
            self.ct_files.push(f);
            self.ct_last.push(None);
            for &(cpu, _) in cpus.iter().filter(|c| c.1 == u64::from(core)) {
                if cpu >= self.ct_of_cpu.len() {
                    self.ct_of_cpu.resize(cpu + 1, (usize::MAX, 0));
                }
                self.ct_of_cpu[cpu] = (slot, reg.add(&format!("t.c.{cpu}"), 1));
            }
        }
    }

    pub(super) fn read_cpu_name(&mut self) {
        self.boot_time = read_text(&self.f_stat, &mut self.buf).and_then(parse::parse_btime);
        let text = File::open("/proc/cpuinfo").ok().and_then(|f| {
            let mut b = vec![0u8; 16384];
            pread_all(&f, &mut b).map(|t| String::from_utf8_lossy(t).into_owned())
        });
        self.cpu_name = text
            .as_deref()
            .and_then(|t| {
                t.split('\n')
                    .filter(|l| l.starts_with("model name"))
                    .find_map(|l| l.find(':').map(|c| clean_cpu_name(l[c + 1..].trim_matches(' '))))
                    .or_else(|| std::fs::read("/proc/device-tree/compatible").ok().and_then(|b| parse::qcom_soc_name(&b).map(str::to_string)))
                    .or_else(|| parse::arm_cpu_name(t))
            })
            .unwrap_or_else(|| "CPU".into());
        self.board = std::fs::read("/proc/device-tree/model").ok().and_then(|b| parse::dt_model(&b));
    }

    // ------------------------------------------------------------ discovery

    /// `now_ns` is the timestamp the minute gate in `sample` records.
    pub(super) fn rescan(&mut self, reg: &mut Registry, now_ns: u64) {
        // Read /sys/block once for both disk and zram discovery.
        let blocks = sys::list_dir("/sys/block");
        self.scan_disks(reg, &blocks);
        self.scan_nets(reg);
        // hwmon: reopen every file only when a chip came, went or was
        // re-created since the last scan, walking /sys/class/hwmon once for
        // both temperature sources and the full hwmon sensor table.
        let hw_changed = hwmon_changed(&mut self.hw_sig, &self.hw.root);
        if hw_changed {
            self.hw.set_core_labels(build_qcom_core_labels(Path::new("/sys/devices/system/cpu"), &self.core_tiers));
            let found = self.hw.scan_with_temps();
            self.hw.scan_ns = sys::mono_ns();
            self.hw_gen = self.hw_gen.wrapping_add(1);
            self.slow_hw_ready = !self.hw.has_slow();
            self.hw_in_flight_gen = 0;
            self.scan_temps(reg, found);
            self.ct_scanned = true; // coretemp inputs are fixed; map them once
        }
        if self.zram.is_empty() {
            self.scan_zram(reg, &blocks);
        }
        // a driver that came up after the daemon, or a GPU that returned
        let nv_n = self.nv.as_ref().map_or(0, Nvml::n);
        if nv_n < self.nv_known.len().max(1) && Nvml::driver_loaded() && self.nv_reload.due(now_ns) {
            self.load_nvml(reg);
        }
        // the GPUs' files are opened anew when a card came, went or was
        // re-created; a family not found yet is looked for each time
        let cards = drm_cards("/sys/class/drm");
        if cards != self.drm_sig {
            self.amd.clear();
            self.intel.clear();
            self.v3d = None;
            self.drm_sig = cards;
        }
        if !self.drm_sig.is_empty() && (self.amd.is_empty() || self.intel.is_empty() || self.v3d.is_none()) {
            let names: Vec<String> = self.drm_sig.iter().map(|c| c.0.clone()).collect();
            self.scan_amd(reg, &names);
            self.scan_intel(reg, &names);
            self.scan_v3d(reg, &names);
        }
        if self.adreno.is_empty() {
            self.scan_adreno(reg);
        } else if hw_changed
            && !self.adreno_temps.is_empty()
            && let Some(g) = self.adreno.first_mut()
            && g.id_t.is_none()
        {
            g.id_t = Some(reg.add(&format!("q{}.t", g.idx), 1));
        }
        #[cfg(target_arch = "aarch64")]
        {
            self.jetson_load = jetson_load(Path::new("/sys/bus/platform/drivers")).and_then(|load| {
                let id = match &self.nv {
                    Some(nv) => self.nv_ids[jetson_index((0..nv.n()).map(|i| nv.dev_name(i)))?][0],
                    None => reg.add("g0.u", 1),
                };
                Some((id, load))
            });
        }
        self.scan_sensors(reg, hw_changed);
        // a missing CPU power helper: one stat per candidate, spawn on change
        if self.rapl.retry(now_ns) {
            self.add_rapl(reg);
        }
        if self.vcio.retry(now_ns) {
            self.vcio_last = self.vcio.read(now_ns);
        }
        self.sync_pi4_power(reg);
        if self.qcom.retry(now_ns) && self.qcom.has_cdsp && self.npu_u_id.is_none() {
            self.npu_u_id = Some(reg.add("npu.u", 1));
        }
        if let Some(cg) = &mut self.cgroup {
            cg.reopen_missing();
        }
    }

    pub(super) fn has_hw_power(&self) -> bool {
        self.rapl.mode != Mode::None || self.module_ids.is_some() || self.ina_power_id.is_some() || self.amd.iter().any(|a| a.apu)
    }

    /// Enable the Raspberry Pi 4 software power model only when no real
    /// hardware power meter (RAPL, INA3221, INA2xx, AMD APU) is present.
    pub(super) fn sync_pi4_power(&mut self, reg: &mut Registry) {
        if self.pi4_model.is_none() || self.has_hw_power() {
            self.pi4_ids = None;
            self.pi4_wall_last = None;
            return;
        }
        let want_gpu = self.v3d.is_some();
        match &mut self.pi4_ids {
            Some((_, _, gpu)) => {
                if want_gpu && gpu.is_none() {
                    *gpu = Some(reg.add("p.gpu", 10));
                }
            }
            None => {
                let p_sys = reg.add("p.sys", 10);
                let p_cpu = reg.add("p.cpu", 10);
                let p_gpu = want_gpu.then(|| reg.add("p.gpu", 10));
                self.pi4_ids = Some((p_sys, p_cpu, p_gpu));
            }
        }
    }

    /// Board temperatures and chassis fans become series (t.board, fan.N);
    /// the Orin inputs give p.module and a battery gives batt.w. The rest of hwmon is read only for the panel.
    pub(super) fn scan_sensors(&mut self, reg: &mut Registry, hw_changed: bool) {
        if hw_changed {
            self.module_ids =
                self.hw.has_orin_power().then(|| ["p.module", "p.module.gpu_soc", "p.module.cpu_cv", "p.module.5v"].map(|name| reg.add(name, 10)));
            self.ina_power_id = (self.module_ids.is_none() && self.hw.has_ina_power()).then(|| reg.add("p.module", 10));
            self.fan_ids.clear();
            let mut fans = 0;
            for (i, it) in self.hw.items.iter().enumerate() {
                if it.board && self.board_id.is_none() {
                    self.board_id = Some(reg.add("t.board", 1));
                }
                if it.kind == sensors::Kind::Fan && it.group == "fans" {
                    fans += 1;
                    if self.fan_ids.len() < MAX_FANS {
                        self.fan_ids.push((reg.add(&format!("fan.{}", self.fan_ids.len()), 1), i));
                    }
                }
            }
            if fans > MAX_FANS {
                self.truncate("fans", MAX_FANS);
            }
        }
        // Keep the open battery while the background slow poller gets answers
        // from it; only probe `/sys/class/power_supply` at startup or after a
        // failed background read, and reuse the reading `find()` already took.
        if self.batt_file.is_none() || self.batt_lost {
            self.batt_lost = false;
            match sensors::BatteryFile::find() {
                Some((f, b)) => {
                    self.batt_file = Some(std::sync::Arc::new(f));
                    self.batt_last = Some(b);
                    self.batt_seeded = true;
                }
                None => {
                    self.batt_file = None;
                    self.batt_last = None;
                    self.batt_seeded = false;
                }
            }
        }
        if self.batt_id.is_none() && self.batt_file.is_some() {
            self.batt_id = Some(reg.add("batt.w", 10));
            self.batt_ids = Some([reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1)]);
        }
    }

    pub(super) fn apply_slow_snapshot_sensors(&mut self, snap: slow_poller::SlowSnapshot) {
        if let Some(b) = snap.batt {
            self.batt_lost = b.is_none();
            self.batt_last = b;
        }
        for (path, deg) in snap.temps {
            if let Some(t) = self.temps.iter_mut().find(|t| t.path == path) {
                t.last = deg;
            }
        }
        if snap.hw_gen == self.hw_gen {
            for (idx, val) in snap.hw_items {
                self.hw.set_value(idx, val);
            }
            if snap.hw_done {
                self.slow_hw_ready = true;
            }
        }
        if let Some(w) = snap.wifi {
            self.pending_wifi = Some(w);
        }
        if let Some(ps) = snap.ps_sensors {
            self.ps_sensors = ps;
            self.ps_sensors_ready = true;
            self.ps_in_flight_ns = 0;
        }
    }

    pub(super) fn drain_slow_sensors(&mut self) {
        if let Some(snap) = self.slow_poller.as_ref().and_then(slow_poller::SlowPoller::take_result) {
            self.apply_slow_snapshot_sensors(snap);
        }
    }

    pub(super) fn drain_slow(&mut self, reg: &mut Registry) {
        self.drain_slow_sensors();
        if let Some(raw) = self.pending_wifi.take() {
            apply_wifi_raw(&mut self.wifi, raw, reg);
        }
    }

    pub(super) fn submit_slow_job(&mut self, job: slow_poller::SlowJob) {
        if job.is_empty() {
            return;
        }
        if self.slow_poller.is_none() {
            self.slow_poller = slow_poller::SlowPoller::spawn();
        }
        if let Some(p) = &self.slow_poller {
            p.submit(job);
        }
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`).
    pub fn sensor_list(&mut self, reg: &Registry, s: &Sample, out: &mut String) {
        let now_ns = sys::mono_ns();
        self.sensors_demanded_ns = now_ns;
        self.drain_slow_sensors();
        let need_hw = !self.slow_hw_ready && self.hw.has_slow();
        let need_ps = !self.ps_sensors_ready;
        let submit_hw = need_hw && self.hw_in_flight_gen != self.hw_gen;
        let submit_ps = need_ps && (self.ps_in_flight_ns == 0 || now_ns.saturating_sub(self.ps_in_flight_ns) >= SLOW_DEV_NS);
        if submit_hw || submit_ps {
            let hw_items = if submit_hw {
                self.hw_in_flight_gen = self.hw_gen;
                self.hw.slow_items().into_iter().map(|(idx, path, kind, file)| slow_poller::SlowHwReq { idx, path, kind, file }).collect()
            } else {
                Vec::new()
            };
            if submit_ps {
                self.ps_in_flight_ns = now_ns;
            }
            self.submit_slow_job(slow_poller::SlowJob {
                hw_gen: self.hw_gen,
                batt_file: None,
                temps: Vec::new(),
                hw_items,
                poll_wifi: false,
                wifi_ifaces: Vec::new(),
                wireless_file: None,
                poll_ps_sensors: submit_ps,
            });
        }
        if need_hw
            && let Some(p) = &self.slow_poller
            && let Some(snap) = p.wait_hw_gen(self.hw_gen, std::time::Duration::from_millis(15))
        {
            self.apply_slow_snapshot_sensors(snap);
        }
        let sval = |id: u32| crate::collect::sval(reg, s, id);
        self.hw.refresh_fast(now_ns);
        self.hw.write(out);
        if let Some(cpu) = self.temps.iter().find(|t| t.name == "cpu" && t.path.starts_with("/sys/class/thermal/")) {
            sensors::write_row(out, "cpu", "CPU", "C", sval(cpu.id), None);
        }
        // live only: a series per core would be the largest part of the store
        for (cpu, f) in &self.freq {
            sensors::write_row(out, "frequency", &sensors::cpu_freq_label(&self.core_tiers, *cpu), "MHz", read_u64(f).map(|khz| (khz / 1000) as f64), None);
        }
        if self.rapl.mode != Mode::None {
            if let Some(id) = self.id.pkg {
                sensors::write_row(out, "cpu", "CPU package", "W", sval(id), None);
            }
            if let Some(id) = self.id.rapl_core {
                sensors::write_row(out, "cpu", "CPU cores", "W", sval(id), None);
            }
            if let Some(id) = self.id.rapl_dram {
                sensors::write_row(out, "cpu", "DRAM", "W", sval(id), None);
            }
            if let Some(id) = self.id.rapl_psys {
                sensors::write_row(out, "power", "Platform (psys)", "W", sval(id), None);
            }
        }
        if let Some(nv) = &self.nv {
            for (i, &ids) in self.nv_ids.iter().enumerate().take(nv.n()) {
                let name = nv.dev_name(i);
                sensors::write_row(out, "gpu", &format!("{name} temperature"), "C", sval(ids[6]), None);
                sensors::write_row(out, "gpu", &format!("{name} fan"), "%", sval(ids[10]), Some(100.0));
                sensors::write_row(out, "gpu", &format!("{name} power"), "W", sval(ids[4]), sval(ids[5]));
            }
        }
        for a in self.amd.iter().filter(|a| a.apu) {
            sensors::write_row(out, "power", "APU package", "W", sval(a.ids[5]), None);
            sensors::write_row(out, "power", "APU CPU", "W", sval(a.ids[6]), None);
            sensors::write_row(out, "power", "APU SoC", "W", sval(a.ids[7]), None);
            sensors::write_row(out, "power", "APU GFX", "W", sval(a.ids[8]), None);
        }
        // Hwmon already lists i915/xe temp1_input and power1_*; energy1_input
        // power is computed from microjoule deltas here, so surface it too.
        for g in &self.intel {
            if g.energy_uj.is_some()
                && let Some(pw_id) = g.id_pw
            {
                let name = if g.discrete { "Intel Graphics" } else { "Intel Graphics (integrated)" };
                sensors::write_row(out, "gpu", &format!("{name} power"), "W", sval(pw_id), g.id_pl.and_then(sval));
            }
        }
        if let Some(b) = &self.batt_last {
            b.write(out);
        }
        if let Some(v) = self.vcio_last.core_volts() {
            sensors::write_row(out, "voltage", "Core", "V", Some(v), None);
        }
        if let Some(c) = self.vcio_last.pmic_celsius() {
            sensors::write_row(out, "board", "PMIC", "C", Some(c), None);
        }
        if self.pi4_ids.is_some() {
            sensors::write_row(out, "power", "Board (est.)", "W", self.pi4_wall_last, None);
        }
        if let Some((_, id)) = self.uv
            && let Some(v) = sval(id)
        {
            let age_s = self.uv_last.map(|t| sys::mono_ns().saturating_sub(t) / 1_000_000_000);
            sensors::write_under_voltage(out, v != 0.0, age_s);
        }
        if let Some(v3d) = &self.v3d {
            sensors::write_row(out, "gpu", "V3D busy", "%", sval(v3d.id), Some(100.0));
        }
        for g in &self.adreno {
            if let Some(id) = g.id_u {
                sensors::write_row(out, "gpu", "Adreno busy", "%", sval(id), Some(100.0));
            }
            if let Some(id) = g.id_sm {
                sensors::write_row(out, "gpu", "Adreno clock", "MHz", sval(id), None);
            }
        }
        if let Some(id) = self.npu_u_id {
            sensors::write_row(out, "npu", "Hexagon NPU busy", "%", sval(id), Some(100.0));
        }
        if let Some(f) = &self.cdsp_state {
            let mut b = [0u8; 32];
            if let Some(raw) = pread_one(f, &mut b) {
                let st = text(raw).trim();
                if !st.is_empty() {
                    sensors::write_text(out, "npu", "Hexagon NPU", st);
                }
            }
        }
        if let Some(mc) = &self.media_codec {
            sensors::write_row(out, "gpu", "Video codec", "%", mc.last_pct.map(|v| v as f64), Some(100.0));
        }
        if !self.cooling.is_empty() {
            let mut any_readable = false;
            let mut any_throttled = false;
            for c in &self.cooling {
                if let Some(cur) = c.last_cur {
                    any_readable = true;
                    if cur > 0 {
                        any_throttled = true;
                        let pct = ((cur as f64 / c.max_state as f64) * 100.0).clamp(0.0, 100.0);
                        sensors::write_row(out, "soc", &c.label, "%", Some(pct), Some(100.0));
                    }
                }
            }
            if any_readable && !any_throttled {
                sensors::write_text(out, "soc", "Thermal throttle", "none");
            }
        }
        if self.extra_sensors_ns == 0 || now_ns.saturating_sub(self.extra_sensors_ns) >= EXTRA_SENSORS_TTL_NS {
            self.extra_sensors.clear();
            write_linux_fast_extra_sensors(
                Path::new("/sys/class/devfreq"),
                Path::new("/sys/class/backlight"),
                Path::new("/sys/devices/system/cpu"),
                Path::new("/sys/firmware/acpi/platform_profile"),
                &mut self.extra_sensors,
            );
            self.extra_sensors_ns = now_ns;
        }
        out.push_str(&self.extra_sensors);
        out.push_str(&self.ps_sensors);
        self.storage_health.write_sensors(out);
    }

    pub(super) fn scan_disks(&mut self, reg: &mut Registry, blocks: &[String]) {
        for d in &mut self.disks {
            d.seen = false;
        }
        for name in blocks {
            const SKIP: [&str; 8] = ["loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"];
            if SKIP.iter().any(|p| name.starts_with(p)) || !Path::new(&format!("/sys/block/{name}/device")).exists() {
                continue;
            }
            if let Some(d) = self.disks.iter_mut().find(|d| d.name == *name) {
                d.seen = true;
                continue;
            }
            // a disk that is gone makes room; its series keep their ids by name
            if self.disks.len() == MAX_DISKS {
                match self.disks.iter().position(|d| !d.seen && !blocks.contains(&d.name)) {
                    Some(gone) => drop(self.disks.swap_remove(gone)),
                    None => {
                        self.truncate("disks", MAX_DISKS);
                        continue;
                    }
                }
            }
            let ids = crate::collect::disk_ids(reg, name);
            let io_ids = [("rio", 10), ("wio", 10), ("await", 100)].map(|(k, scale)| reg.add(&format!("d.{name}.{k}"), scale));
            self.disks.push(DiskState { name: name.clone(), ids, io_ids, prev: None, prev_io: None, seen: true });
        }
        for d in self.disks.iter_mut().filter(|d| !d.seen) {
            (d.prev, d.prev_io) = (None, None);
        }
    }

    pub(super) fn scan_nets(&mut self, reg: &mut Registry) {
        let Ok(rd) = std::fs::read_dir("/sys/class/net") else { return };
        for n in &mut self.nets {
            n.seen = false;
        }
        let net_root = Path::new("/sys/class/net");
        let names: Vec<String> = rd.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
        let mut virt = Vec::new();
        for name in &names {
            if let Some(n) = self.nets.iter_mut().find(|n| n.name == *name) {
                n.seen = true;
                if n.kind == "wifi" {
                    n.ifindex = sys::read_small(net_root.join(name).join("ifindex")).and_then(|s| s.parse::<u32>().ok());
                }
                continue;
            }
            match netif::kind(net_root, name, self.in_container) {
                None => {}
                Some(kind) if !netif::capped(kind) => self.add_net(reg, name, kind, &names),
                // one that someone made and never used is left out
                Some(_) if !netif::in_use(net_root, name) => {}
                Some(_) => virt.push(name.clone()),
            }
        }
        let known: Vec<String> = self.nets.iter().filter(|n| netif::capped(n.kind)).map(|n| n.name.clone()).collect();
        for name in netif::admit(&known, virt) {
            if let Some(kind) = netif::kind(net_root, &name, self.in_container) {
                self.add_net(reg, &name, kind, &names);
            }
        }
        for n in self.nets.iter_mut().filter(|n| !n.seen) {
            (n.prev, n.prev_detail) = (None, None);
        }
    }

    /// Record interface `name`; `present` are the interfaces there are now.
    /// At the cap one that is gone makes room, except a virtual one or a tunnel:
    /// those count against their own cap for as long as the daemon runs.
    pub(super) fn add_net(&mut self, reg: &mut Registry, name: &str, kind: &'static str, present: &[String]) {
        if !netif::capped(kind) && self.nets.iter().filter(|n| !netif::capped(n.kind)).count() >= MAX_NETS {
            match self.nets.iter().position(|n| !netif::capped(n.kind) && !present.contains(&n.name)) {
                Some(gone) => drop(self.nets.swap_remove(gone)),
                None => return self.truncate("interfaces", MAX_NETS),
            }
        }
        let ids = crate::collect::net_ids(reg, name);
        let detail = matches!(kind, "ether" | "wifi").then(|| parse::NET_DETAIL.map(|k| reg.add(&format!("n.{name}.{k}"), 100)));
        let ifindex = (kind == "wifi").then(|| sys::read_small(format!("/sys/class/net/{name}/ifindex")).and_then(|s| s.parse::<u32>().ok())).flatten();
        self.nets.push(NetState { name: name.to_string(), kind, ifindex, ids, prev: None, detail, prev_detail: None, seen: true });
    }

    pub(super) fn scan_temps(&mut self, reg: &mut Registry, mut found: sensors::TempSources) {
        if !found.temps.iter().any(|(name, _)| name == "cpu")
            && let Some(path) = sensors::thermal_zone("/sys/class/thermal", "cpu-thermal")
        {
            found.temps.push(("cpu".into(), path));
        }
        if self.orin_gpu_temp.is_none() && self.nv.as_ref().is_some_and(|nv| (0..nv.n()).any(|i| nv.dev_name(i) == ORIN_GPU)) {
            self.orin_gpu_temp = sensors::thermal_zone("/sys/class/thermal", "gpu-thermal").and_then(open);
        }
        if self.uv.is_none()
            && let Some(base) = &found.rpi_volt
            && let Some(f) = open(format!("{base}/in0_lcrit_alarm"))
        {
            self.uv = Some((f, reg.add("pi.uv", 1)));
        }
        if !self.ct_scanned {
            for hw in &found.coretemp {
                self.scan_core_temps(reg, hw);
            }
        }
        if !sync_temps(&mut self.temps, reg, &found.temps) {
            self.truncate("temperatures", MAX_TEMPS);
        }
        self.cpu_multi_files.clear();
        self.qcom_core_temps.clear();
        if !found.temps.iter().any(|(name, _)| name == "cpu") && !found.cpu_multi.is_empty() {
            let mut path_to_idx: Vec<(&str, usize)> = Vec::with_capacity(found.cpu_multi.len());
            for (_, path) in &found.cpu_multi {
                if let Some(f) = open(path) {
                    let idx = self.cpu_multi_files.len();
                    self.cpu_multi_files.push(f);
                    path_to_idx.push((path.as_str(), idx));
                }
            }
            if !self.cpu_multi_files.is_empty() && self.cpu_multi_id.is_none() {
                self.cpu_multi_id = Some(reg.add("t.cpu", 1));
            }
            if self.cpu_multi_files.is_empty() {
                self.cpu_multi_last = None;
            }
            for (cpu, paths) in build_qcom_core_map(Path::new("/sys/devices/system/cpu"), &found.cpu_multi) {
                let idxs: Vec<usize> = paths.iter().filter_map(|p| path_to_idx.iter().find(|(k, _)| *k == p.as_str()).map(|&(_, idx)| idx)).collect();
                if !idxs.is_empty() {
                    let id = reg.add(&format!("t.c.{cpu}"), 1);
                    self.qcom_core_temps.push((cpu, id, idxs, None));
                }
            }
        } else {
            self.cpu_multi_last = None;
        }
        self.adreno_temps = found.gpu_multi.iter().filter_map(open).collect();
        self.npu_temps = found.npu_multi.iter().filter_map(open).collect();
        if !self.npu_temps.is_empty() && self.npu_temp_id.is_none() {
            self.npu_temp_id = Some(reg.add("t.npu", 1));
        }
    }

    pub(super) fn scan_zram(&mut self, reg: &mut Registry, blocks: &[String]) {
        if !self.zram.is_empty() {
            return;
        }
        for name in blocks {
            if !name.starts_with("zram") {
                continue;
            }
            if self.zram.len() == MAX_ZRAM {
                self.truncate("zram devices", MAX_ZRAM);
                break;
            }
            if let Some(f) = open(format!("/sys/block/{name}/mm_stat")) {
                self.zram.push(f);
            }
        }
        if !self.zram.is_empty() {
            self.id.zorig = reg.add("zram.orig", 1);
            self.id.zmem = reg.add("zram.mem", 1);
        }
    }

    /// Broadcom V3D (Raspberry Pi 4/5): utilization from the driver's
    /// per-queue runtimes (kernel 6.8+).
    pub(super) fn scan_v3d(&mut self, reg: &mut Registry, drm_cards: &[String]) {
        if self.v3d.is_some() {
            return;
        }
        for card in drm_cards {
            let dev = format!("/sys/class/drm/{card}/device");
            let drv = std::fs::read_link(format!("{dev}/driver")).ok();
            if drv.as_ref().and_then(|p| p.file_name()).and_then(|s| s.to_str()) != Some("v3d") {
                continue;
            }
            if let Some(file) = open(format!("{dev}/gpu_stats")) {
                self.v3d = Some(V3dState { file, prev_ts: None, prev_run: Vec::with_capacity(8), cur_run: Vec::with_capacity(8), id: reg.add("v0.u", 1) });
                return;
            }
        }
    }

    pub(super) fn scan_amd(&mut self, reg: &mut Registry, drm_cards: &[String]) {
        if !self.amd.is_empty() {
            return;
        }
        for card in drm_cards {
            let dev = format!("/sys/class/drm/{card}/device");
            if sys::read_small(format!("{dev}/vendor")).as_deref() != Some("0x1002") {
                continue;
            }
            if self.amd.len() == MAX_AMD {
                self.truncate("gpus", MAX_AMD);
                break;
            }
            let pci = card_pci(Path::new("/sys/class/drm"), card);
            let i = gpu_index(&mut self.amd_known, &pci);
            let num = |f: &str| sys::read_small(format!("{dev}/{f}")).and_then(|s| parse::parse_u64(&s)).unwrap_or(0);
            let vram_total = num("mem_info_vram_total");
            let gtt_total = num("mem_info_gtt_total");
            let mut a = AmdState {
                idx: i,
                pci,
                apu: vram_total <= 2 << 30,
                busy: open(format!("{dev}/gpu_busy_percent")),
                vram: open(format!("{dev}/mem_info_vram_used")),
                vram_last: None,
                gtt: open(format!("{dev}/mem_info_gtt_used")),
                gtt_last: None,
                metrics: open(format!("{dev}/gpu_metrics")),
                power: None,
                temp: None,
                vram_total,
                gtt_total,
                ids: [0; 10],
            };
            // hwmon power + temp
            let hdir = format!("{dev}/hwmon");
            if let Some(h) = sys::list_dir(&hdir).into_iter().next() {
                a.power = open(format!("{hdir}/{h}/power1_average")).or_else(|| open(format!("{hdir}/{h}/power1_input")));
                a.temp = open(format!("{hdir}/{h}/temp1_input"));
            }
            const NAMES: [&str; 10] = ["u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"];
            for (k, n) in NAMES.iter().enumerate() {
                if n.is_empty() || (a.apu && k == 5) {
                    continue;
                }
                a.ids[k] = reg.add(&format!("a{i}.{n}"), if k == 5 { 10 } else { 1 });
            }
            if a.apu {
                a.ids[5] = reg.add("p.apu", 10);
                a.ids[6] = reg.add("p.apu.cpu", 10);
                a.ids[7] = reg.add("p.apu.soc", 10);
                a.ids[8] = reg.add("p.apu.gfx", 10);
            }
            self.amd.push(a);
        }
    }

    pub(super) fn scan_intel(&mut self, reg: &mut Registry, drm_cards: &[String]) {
        if !self.intel.is_empty() {
            return;
        }
        let root = Path::new("/sys/class/drm");
        for p in parse::discover_intel_gpus_in(root, drm_cards) {
            let pci = card_pci(root, &p.card);
            let next = self.intel_known.iter().position(|k| *k == pci).unwrap_or(self.intel_known.len());
            // one that offers nothing takes no number
            if let Some(mut g) = open_intel_gpu(&p, next, reg) {
                gpu_index(&mut self.intel_known, &pci);
                g.pci = pci;
                self.intel.push(g);
            }
        }
    }

    pub(super) fn scan_adreno(&mut self, reg: &mut Registry) {
        if !self.adreno.is_empty() {
            return;
        }
        let found = discover_adreno_in(Path::new("/sys/class/devfreq"));
        for (i, p) in found.iter().enumerate() {
            let has_temp = i == 0 && !self.adreno_temps.is_empty();
            if let Some(g) = open_adreno_gpu(p, i, has_temp, reg) {
                self.adreno.push(g);
            }
        }
        if !self.adreno.is_empty() && self.msm_scan.is_none() {
            self.msm_scan = Some(MsmGpuScan::new());
        }
    }
}

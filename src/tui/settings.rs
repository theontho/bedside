//! Layout presets, the `?` overlay options and their persistence, the storage page.

use super::*;

impl<'c> State<'c> {
    /// All recorded interfaces selectable in the net box: physical NICs first,
    /// then Tailscale, other VPNs, and virtual/other interfaces.
    pub(super) fn net_ifaces(&self) -> Vec<String> {
        let mut ifaces: Vec<String> = Vec::new();
        for kind_pass in 0..4 {
            for name in &self.dir.names {
                let Some(ifn) = name.strip_prefix("n.").and_then(|x| x.strip_suffix(".rx")) else { continue };
                if ifn.is_empty() {
                    continue;
                }
                let k = self.iface_kind(ifn);
                let ok = match kind_pass {
                    0 => matches!(k, "ether" | "wifi"),
                    1 => k == "tailscale",
                    2 => k == "vpn",
                    _ => !matches!(k, "ether" | "wifi" | "tailscale" | "vpn"),
                };
                if ok && !ifaces.iter().any(|x| x == ifn) {
                    ifaces.push(ifn.to_string());
                }
            }
        }
        ifaces
    }

    pub(super) fn cycle_net_iface(&mut self) {
        self.hover = None;
        let ifaces = self.net_ifaces();
        if ifaces.is_empty() {
            self.net_iface = None;
            return;
        }
        self.net_iface = match self.net_iface.as_deref() {
            None => Some(ifaces[0].clone()),
            Some(cur) => match ifaces.iter().position(|x| x == cur) {
                Some(i) if i + 1 < ifaces.len() => Some(ifaces[i + 1].clone()),
                _ => None,
            },
        };
    }

    /// Pin interface `idx` from [`Self::net_ifaces`], or unpin if already pinned.
    pub(super) fn toggle_net_iface(&mut self, idx: usize) -> bool {
        let ifaces = self.net_ifaces();
        let Some(target) = ifaces.get(idx) else { return false };
        self.hover = None;
        if self.net_iface.as_deref() == Some(target.as_str()) {
            self.net_iface = None;
        } else {
            self.net_iface = Some(target.clone());
        }
        true
    }

    pub(super) fn apply_preset(&mut self, p: u8) {
        self.panel_show = match p {
            0 => [None; btop::BOX_COUNT],
            1 => [Some(true), Some(false), Some(false), Some(false), Some(false), Some(true), Some(false), Some(false)],
            _ => [Some(true), Some(true), Some(true), Some(true), Some(true), Some(false), Some(false), Some(true)],
        };
        self.vscroll = 0;
        self.hover = None;
        self.save_panels();
    }

    /// Keep the boxes shown (`1`–`8`, presets) as `panels` in `[btop]`.
    pub(super) fn save_panels(&mut self) {
        let show = self.panel_show;
        if self.look.opts().panels == show {
            return;
        }
        self.look.update_opts(|o| o.panels = show);
        self.persist_btop_opts();
    }

    /// Select the row above or below in the `?` overlay.
    pub(super) fn help_step(&mut self, up: bool) {
        let n = self.help_rows;
        self.help_sel = (self.help_sel.min(n - 1) + if up { n - 1 } else { 1 }) % n;
    }

    pub(super) fn toggle_help_opt(&mut self) {
        match self.help_sel {
            0 => self.look.update_opts(|o| o.graph_symbol = o.graph_symbol.next()),
            1 => self.look.update_opts(|o| o.low_color = !o.low_color),
            2 => self.look.update_opts(|o| o.temp_scale = o.temp_scale.next()),
            3 => self.look.update_opts(|o| o.base_10_sizes = !o.base_10_sizes),
            4 => self.look.update_opts(|o| o.rounded = !o.rounded),
            5 => self.look.update_opts(|o| o.background = !o.background),
            6 => self.look.update_opts(|o| o.cpu_upper = o.cpu_upper.next()),
            7 => self.look.update_opts(|o| o.cpu_lower = o.cpu_lower.next()),
            8 => self.look.update_opts(|o| o.single_graph = !o.single_graph),
            9 => {
                self.disk_io_mode = !self.disk_io_mode;
                let on = self.disk_io_mode;
                self.look.update_opts(|o| o.io_mode = on);
            }
            10 => self.look.update_opts(|o| o.vim_keys = !o.vim_keys),
            11 => self.look.update_opts(|o| o.update_ms = btheme::next_update_ms(o.update_ms)),
            // picking a palette stops following btop's: the palette and the
            // flag are saved as they are after the switch
            12 => {
                self.look.next_preset();
                self.sync_btop_opts();
            }
            13 => self.look.update_opts(|o| o.proc_per_core = !o.proc_per_core),
            14 => {
                self.look.set_follow(!self.look.following());
                self.sync_btop_opts();
            }
            _ => return,
        }
        self.persist_btop_opts();
    }

    /// The options `State` keeps its own copy of, after the options were
    /// reloaded (following btop turned on or off, btop.conf edited).
    pub(super) fn sync_btop_opts(&mut self) {
        let o = *self.look.opts();
        self.net_sync = o.net_sync;
        self.disk_io_mode = o.io_mode;
        self.panel_show = o.panels;
        self.net_iface = Some(self.look.text().net_iface.clone()).filter(|i| !i.is_empty());
    }

    /// `C`: process CPU% of one core (can exceed 100) or of the whole machine.
    pub(super) fn toggle_proc_per_core(&mut self) {
        self.look.update_opts(|o| o.proc_per_core = !o.proc_per_core);
        self.persist_btop_opts();
        self.set_status(format_args!("process CPU%: {}", if self.look.opts().proc_per_core { "of one core" } else { "of all cores" }));
    }

    pub(super) fn persist_btop_opts(&mut self) {
        let Some(dst) = self.persist_cfg.as_ref() else { return };
        if let Err(e) = self.look.save_current(dst) {
            self.set_status(format_args!("save failed: {e}"));
        }
    }

    /// Open the storage page. A daemon that serves `v` on a local socket
    /// sends what the planner needs and takes changes itself (`u`); a
    /// local daemon without it, or no daemon at all, has the files measured
    /// and the config file written here; over TCP the page is read-only.
    pub(super) fn open_storage(&mut self) {
        self.overlay = Overlay::Storage;
        self.hover = None;
        let mut v = storageview::View { row: self.storage.row, col: self.storage.col, ..storageview::View::default() };
        v.memory = self.live_only_storage();
        if v.memory.is_none() && cfg!(feature = "storage") {
            self.storage_source(&mut v);
            // the stored spacing: a sub-second sampling period stores one a second
            let every = self.info.get("interval").and_then(|i| i.trim().parse::<f64>().ok()).filter(|&i| i > 0.0).map(|i| i.max(1.0));
            if let Some(i) = v.input.as_mut().filter(|i| i.raw_every <= 0.0) {
                i.raw_every = every.unwrap_or_else(|| crate::storageplan::raw_every(self.cfg));
            }
            if let Some(i) = &v.input {
                v.choice = Some(crate::storageplan::Choice::current(i));
            }
        }
        self.storage = v;
        self.info_refresh_soon();
    }

    /// Where the page's figures come from and where a change goes.
    fn storage_source(&self, v: &mut storageview::View) {
        use storageview::Src;
        let sock = match self.hosts.get(self.host_i) {
            _ if self.local.is_some() => None,
            Some(h) if sys::is_socket_path(&h.addr) => Some(h.addr.clone()),
            _ => None,
        };
        #[cfg(windows)]
        if self.hosts.get(self.host_i).is_some_and(|h| proto::system_pipe(&h.addr)) && (sock.is_none() || self.info.get("storage_cfg") != Some("1")) {
            v.msg = "system storage: AdminRequired".into();
            return;
        }
        #[cfg(windows)]
        let sock = sock.filter(|addr| {
            // The monitoring connection may have fallen back to SYSTEM.
            // Its planner is not the user's planner, even when elevated.
            proto::system_pipe(addr) || !matches!(self.conn.as_ref().map(|c| c.stream()), Some(proto::Stream::Local(p)) if p.system_pipe().is_some())
        });
        if let Some(addr) = sock
            && self.info.get("storage_cfg") == Some("1")
        {
            let mut b = Vec::new();
            proto::empty_frame(&mut b, proto::req::STORAGE);
            let r = proto::open_exact(&addr).map_err(ConnError::Io).and_then(|mut c| c.request(&b, resp::STORAGE, proto::ms(3000)));
            match r {
                Ok(t) => {
                    v.input = Some(crate::storageplan::Input::from_facts(&proto::storage::parse(&t)));
                    // --dump writes nothing, not even through the daemon
                    v.src = if self.persist_cfg.is_some() { Src::Daemon(addr) } else { Src::File(None) };
                }
                Err(e) => v.msg = format!("cannot read the daemon's storage figures: {}", proto::conn_why(&e)),
            }
            return;
        }
        if !self.is_local_host() {
            return;
        }
        // this machine, measured here
        let path = self.persist_cfg.clone();
        let file = path.clone().unwrap_or_else(|| self.cfg.config_path.clone());
        let (st, marks) = match path.as_ref() {
            Some(p) => match crate::config::load_storage(p) {
                Ok(x) => x,
                Err(e) => {
                    v.msg = format!("cannot edit: {e}");
                    return;
                }
            },
            None => (crate::config::Storage::of(self.cfg), self.cfg.storage_auto),
        };
        // what the daemon applies: the planner's settings planned
        v.input = Some(crate::storageplan::resolve(&self.cfg.data_dir, &file, &st, marks, sys::now()).0);
        v.src = Src::File(path);
    }

    /// The history a live-only daemon keeps (seconds), from its info
    /// (`storage=memory`): it has no storage settings to show or edit.
    pub(super) fn live_only_storage(&self) -> Option<i64> {
        (self.info.get("storage") == Some("memory")).then(|| self.info.get("history").and_then(|h| h.parse().ok()).unwrap_or(0))
    }

    /// Ask the connected daemon for its info again (the storage figures).
    fn info_refresh_soon(&mut self) {
        if let Some(c) = self.conn.as_mut() {
            let mut b = Vec::with_capacity(8);
            proto::empty_frame(&mut b, proto::req::INFO);
            let _ = c.send(&b);
        }
    }

    pub(super) fn storage_step(&mut self, dir: i32) {
        if !self.storage.editable() {
            if self.storage.memory.is_none() && !self.storage.confirm {
                self.storage.msg = "read-only: set it on that host".into();
            }
            return;
        }
        self.storage.msg.clear();
        self.storage.step(dir);
    }

    /// Enter: show what would change, if anything does.
    pub(super) fn storage_review(&mut self) {
        if !self.storage.editable() {
            return;
        }
        let writes = match (&self.storage.input, &self.storage.choice) {
            (Some(i), Some(c)) => crate::storageplan::changes(i, c),
            _ => false,
        };
        if !writes {
            self.storage.msg = "nothing changed: ←→ move the disk limit, ↓ a row".into();
            return;
        }
        self.storage.msg.clear();
        self.storage.confirm = true;
        // `y` waits until a frame has shown the whole review
        self.storage.review_fits.set(false);
    }

    /// `y` on the summary: write the settings and have the daemon reload
    /// them, then read the figures again.
    pub(super) fn storage_apply(&mut self) {
        use storageview::Src;
        if !self.storage.confirm || !self.storage.editable() {
            return;
        }
        if !self.storage.review_fits.get() {
            // never apply what the window could not show
            return;
        }
        self.storage.confirm = false;
        let (Some(input), Some(choice)) = (self.storage.input.as_ref(), self.storage.choice) else { return };
        let (st, auto) = crate::storageplan::plan(input, &choice).storage(&choice);
        let msg = match self.storage.src.clone() {
            Src::Daemon(addr) => {
                let mut b = Vec::new();
                proto::storage::set_frame(&mut b, &crate::storageplan::settings(&st, auto));
                match proto::open_exact(&addr).map_err(ConnError::Io).and_then(|mut c| c.request(&b, resp::RELOADED, proto::ms(5000))) {
                    Ok(_) => "applied: the daemon wrote its config file and reloaded".to_string(),
                    Err(e) => {
                        self.storage.msg = format!("not applied: {}", proto::conn_why(&e));
                        return;
                    }
                }
            }
            Src::File(Some(path)) => {
                if let Err(e) = crate::config::load_storage(&path).and_then(|(old, _)| crate::config::save_storage_marked(&path, &old, &st, Some(auto))) {
                    self.storage.msg = format!("save failed: {e}");
                    return;
                }
                let addr = match self.hosts.get(self.host_i) {
                    Some(h) if sys::is_socket_path(&h.addr) => h.addr.clone(),
                    _ => self.cfg.socket.clone(),
                };
                let mut b = Vec::new();
                proto::empty_frame(&mut b, proto::req::RELOAD);
                match proto::open_exact(&addr).map_err(ConnError::Io).and_then(|mut c| c.request(&b, resp::RELOADED, proto::ms(3000))) {
                    Ok(_) => format!("saved to {}; the daemon reloaded it", path.display()),
                    Err(e) => format!("saved to {}; daemon not reached ({}): applies when it starts", path.display(), proto::conn_why(&e)),
                }
            }
            _ => {
                self.storage.msg = "nothing written (--dump)".into();
                return;
            }
        };
        // the new settings, as written, are the page's starting point
        self.open_storage();
        self.storage.msg = msg;
    }

    /// Zero-allocation fingerprint of the inputs that determine `hosts_rows`
    /// ordering (`hosts.len()`, per-host `disconnected`, `live`, and `machine`).
    pub(super) fn hosts_order_sig(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |b: u8| {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        for b in (self.hosts.len() as u64).to_le_bytes() {
            mix(b);
        }
        let in_fleet = self.view == View::Fleet;
        for (idx, host) in self.hosts.iter().enumerate() {
            let live = if idx == 0 {
                true
            } else if host.disconnected {
                false
            } else if in_fleet
                && let Some(f) = self.fleet.as_ref()
                && idx < f.hosts_len()
            {
                f.host_is_live(idx)
            } else if idx == self.host_i {
                self.conn.is_some() && self.have_data
            } else {
                false
            };
            mix(u8::from(host.disconnected) | (u8::from(live) << 1));
            for &b in host.machine.as_bytes() {
                mix(b);
            }
            mix(0xff);
        }
        h.max(1)
    }

    pub(super) fn sync_hosts_view(&mut self, rows: &[hostsview::RowInfo]) {
        self.hosts_view.sync_sel(rows);
        self.hosts_view.set_order_sig(self.hosts_order_sig());
    }

    /// Open the Hosts settings overlay (`H` in `?` help or fleet view).
    pub(super) fn open_hosts(&mut self) {
        self.overlay = Overlay::Hosts;
        self.hover = None;
        self.hosts_view.msg.clear();
        self.hosts_view.cancel_edit();
        let rows = self.hosts_rows(self.privacy);
        self.sync_hosts_view(&rows);
        // Default selection to the first remote host when opening on a local row.
        if rows.get(self.hosts_view.sel).is_some_and(|r| r.is_local)
            && let Some(pos) = rows.iter().position(|r| !r.is_local)
        {
            self.hosts_view.sel = pos;
            self.hosts_view.sel_host = Some(rows[pos].idx);
        }
    }

    /// Resolve the currently selected host in `Overlay::Hosts` to its
    /// underlying `self.hosts` index. Prefers the pinned `sel_host` so a
    /// background liveness change before redraw cannot redirect actions to
    /// another host that shifted into the old row index.
    pub(super) fn hosts_selected_idx(&self) -> Option<usize> {
        if let Some(hid) = self.hosts_view.sel_host
            && hid < self.hosts.len()
        {
            return Some(hid);
        }
        let rows = self.hosts_rows(self.privacy);
        rows.get(self.hosts_view.sel).map(|r| r.idx)
    }

    /// Pin `hosts_view` selection to `host_idx` and reconcile its visual row.
    pub(super) fn hosts_select_host(&mut self, host_idx: usize) {
        self.hosts_view.sel_host = Some(host_idx);
        let rows = self.hosts_rows(self.privacy);
        self.sync_hosts_view(&rows);
    }

    /// Move `hosts_view` selection by `delta` using the cached row order from
    /// the last open/draw, avoiding a full `hosts_rows` rebuild per keypress.
    pub(super) fn hosts_select_step(&mut self, delta: isize) {
        if self.hosts_view.last_row_count() != self.hosts.len() || self.hosts_view.order_sig() != self.hosts_order_sig() {
            let rows = self.hosts_rows(self.privacy);
            self.sync_hosts_view(&rows);
        }
        self.hosts_view.select_cached(delta);
    }

    /// Navigate `hosts_view` (`Up`/`Down`/`PgUp`/`PgDn`/`Home`/`End`) using the
    /// cached row order from the last open/draw.
    pub(super) fn hosts_nav(&mut self, n: Nav) -> bool {
        if self.hosts_view.last_row_count() != self.hosts.len() || self.hosts_view.order_sig() != self.hosts_order_sig() {
            let rows = self.hosts_rows(self.privacy);
            self.sync_hosts_view(&rows);
        }
        self.hosts_view.nav_cached(n)
    }

    /// Build the rows shown by `Overlay::Hosts`, clustering multi-boot siblings
    /// sharing a non-empty `machine` group directly beside each other.
    pub(super) fn hosts_rows(&self, privacy: u8) -> Vec<hostsview::RowInfo> {
        let live_machines = if self.view == View::Fleet { self.fleet.as_ref().map(|f| f.live_machines()) } else { None };
        let raw = self
            .hosts
            .iter()
            .enumerate()
            .map(|(idx, h)| {
                let is_local = idx == 0;
                let name = masked(privacy, 1, "host ", idx + 1, &h.name).into_owned();
                let addr = if privacy >= 1 { String::new() } else { h.addr.clone() };
                let (status, live, warn) = if is_local {
                    let base = if self.local.is_some() { "local" } else { "live" };
                    let alert = if self.view == View::Fleet
                        && let Some(f) = self.fleet.as_ref()
                        && f.hosts_len() > 0
                    {
                        f.host_health_alert(0)
                    } else if self.host_i == 0 && self.have_data {
                        fleet::health_alert_of(&self.info, &self.dir)
                    } else {
                        None
                    };
                    match alert {
                        Some((badge, _)) => (format!("{base} ({badge})"), true, true),
                        None => (base.into(), true, false),
                    }
                } else if h.disconnected {
                    ("disconnected".into(), false, false)
                } else if let Some(ref lm) = live_machines
                    && let Some(f) = self.fleet.as_ref()
                    && idx < f.hosts_len()
                {
                    f.host_status_summary_with_live(idx, privacy, lm)
                } else if idx == self.host_i {
                    if self.conn.is_some() && self.have_data {
                        match fleet::health_alert_of(&self.info, &self.dir) {
                            Some((badge, _)) => (format!("live ({badge})"), true, true),
                            None => ("live".into(), true, false),
                        }
                    } else if self.connecting {
                        ("connecting…".into(), false, false)
                    } else if self.auth_err.is_some() {
                        ("auth failed".into(), false, true)
                    } else if self.version_err.is_some() {
                        ("version err".into(), false, true)
                    } else if self.reconnect_at_ns != 0 {
                        ("offline".into(), false, true)
                    } else {
                        ("idle".into(), false, false)
                    }
                } else {
                    ("enabled".into(), false, false)
                };
                hostsview::RowInfo {
                    idx,
                    name,
                    addr,
                    machine: h.machine.clone(),
                    status,
                    disconnected: h.disconnected,
                    is_local,
                    live,
                    warn,
                    cluster: hostsview::ClusterPos::None,
                    cluster_len: 0,
                }
            })
            .collect();
        hostsview::cluster_rows(raw)
    }

    /// Toggle disconnect/reconnect for host `idx` (no-op for local host 0).
    pub(super) fn toggle_host_disconnected(&mut self, idx: usize) {
        let Some(h) = self.hosts.get(idx) else { return };
        let next = !h.disconnected;
        self.set_host_disconnected(idx, next);
    }

    /// Set host `idx` as disconnected or reconnected, immediately updating live
    /// connections (host view + fleet view) and persisting to `config.toml`.
    pub(super) fn set_host_disconnected(&mut self, idx: usize, disc: bool) {
        if idx == 0 || idx >= self.hosts.len() {
            self.hosts_view.msg = "local host cannot be disconnected".into();
            return;
        }
        let raw_name = self.hosts[idx].name.clone();
        let disp_name = masked(self.privacy, 1, "host ", idx + 1, &raw_name).into_owned();
        if self.hosts[idx].disconnected == disc {
            self.hosts_view.msg = if disc { format!("{disp_name} is already disconnected") } else { format!("{disp_name} is already enabled") };
            return;
        }
        self.hosts[idx].disconnected = disc;
        if let Some(f) = self.fleet.as_mut() {
            f.set_disconnected(idx, disc);
        }
        if self.overlay == Overlay::Hosts {
            self.hosts_select_host(idx);
        } else {
            self.hosts_view.invalidate_rows();
        }
        if self.host_i == idx {
            if disc {
                self.conn = None;
                self.opener.stop();
                self.connecting = false;
                self.reconnect_at_ns = 0;
                self.backoff_ms = 0;
                self.auth_err = None;
                self.version_err = None;
                self.set_conn_status(true, |p| {
                    let n = masked(p, 1, "host ", idx + 1, &raw_name);
                    format!("{n} is disconnected (r or ? → H reconnects)")
                });
            } else {
                self.backoff_ms = 0;
                self.reconnect_at_ns = 0;
                self.opener = Opener::default();
                self.want_connect = true;
            }
        }
        let save_note = match self.persist_cfg.as_ref() {
            Some(path) => match crate::config::save_host_disconnected(path, &raw_name, disc) {
                Ok(true) => " (saved)",
                Ok(false) => " (session only)",
                Err(e) => {
                    let msg = format!("{} {disp_name}; save failed: {e}", if disc { "disconnected" } else { "reconnecting" });
                    self.hosts_view.msg = msg.clone();
                    self.set_status(format_args!("{msg}"));
                    return;
                }
            },
            None => "",
        };
        let msg = if disc { format!("disconnected {disp_name}{save_note}") } else { format!("reconnecting {disp_name}{save_note}") };
        self.hosts_view.msg = msg.clone();
        self.set_status(format_args!("{msg}"));
    }

    /// Enter inline `machine` group edit mode for remote host `idx` in `H` Hosts.
    pub(super) fn start_edit_host_machine(&mut self, idx: usize) {
        if idx == 0 || idx >= self.hosts.len() {
            self.hosts_view.msg = "machine group applies to remote hosts".into();
            return;
        }
        if self.privacy >= 1 {
            self.hosts_view.msg = "machine group editing is disabled in privacy mode".into();
            return;
        }
        let cur = self.hosts[idx].machine.clone();
        self.hosts_view.edit_machine = Some((idx, cur));
        self.hosts_view.typed = Default::default();
        self.hosts_view.msg.clear();
        self.hosts_select_host(idx);
    }

    /// Update host `idx`'s `machine` multi-boot group, immediately re-clustering
    /// `H` Hosts (with `sel_host` pinned on `idx`), updating live `Fleet`
    /// standby pausing/waking, and persisting to `config.toml`. Returns `true`
    /// when applied (or `false` if validation rejected `raw_machine`).
    pub(super) fn set_host_machine(&mut self, idx: usize, raw_machine: &str) -> bool {
        if idx == 0 || idx >= self.hosts.len() {
            self.hosts_view.msg = "machine group applies to remote hosts".into();
            return false;
        }
        let clean = match crate::config::validate_machine(raw_machine) {
            Ok(c) => c,
            Err(e) => {
                self.hosts_view.msg = e;
                return false;
            }
        };
        let raw_name = self.hosts[idx].name.clone();
        let disp_name = masked(self.privacy, 1, "host ", idx + 1, &raw_name).into_owned();
        if self.hosts[idx].machine == clean {
            self.hosts_view.msg = if clean.is_empty() {
                format!("{disp_name} has no machine group")
            } else if self.privacy == 0 {
                format!("{disp_name} is already in {clean}")
            } else {
                format!("{disp_name} group unchanged")
            };
            self.hosts_select_host(idx);
            return true;
        }
        self.hosts[idx].machine = clean.clone();
        if let Some(f) = self.fleet.as_mut() {
            f.set_machine(idx, &clean);
        }
        // Re-cluster rows while keeping selection pinned on the edited host.
        self.hosts_select_host(idx);
        let save_note = match self.persist_cfg.as_ref() {
            Some(path) => match crate::config::save_host_machine(path, &raw_name, &clean) {
                Ok(true) => " (saved)",
                Ok(false) => " (session only)",
                Err(e) => {
                    let msg = format!("updated {disp_name} group; save failed: {e}");
                    self.hosts_view.msg = msg.clone();
                    self.set_status(format_args!("{msg}"));
                    return true;
                }
            },
            None => "",
        };
        let msg = if clean.is_empty() {
            format!("cleared machine group for {disp_name}{save_note}")
        } else if self.privacy == 0 {
            format!("grouped {disp_name} in {clean}{save_note}")
        } else {
            format!("updated machine group for {disp_name}{save_note}")
        };
        self.hosts_view.msg = msg.clone();
        self.set_status(format_args!("{msg}"));
        true
    }
}

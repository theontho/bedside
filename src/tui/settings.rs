//! Layout presets, the `?` overlay options and their persistence, the storage page.

use super::*;

impl<'c> State<'c> {
    pub(super) fn cycle_net_iface(&mut self) {
        let mut ifaces: Vec<String> = Vec::new();
        for kind_pass in 0..2 {
            for name in &self.dir.names {
                let Some(ifn) = name.strip_prefix("n.").and_then(|x| x.strip_suffix(".rx")) else { continue };
                let k = self.iface_kind(ifn);
                let ok = if kind_pass == 0 { matches!(k, "ether" | "wifi") } else { k == "tailscale" };
                if ok && !ifaces.iter().any(|x| x == ifn) {
                    ifaces.push(ifn.to_string());
                }
            }
        }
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

    pub(super) fn apply_preset(&mut self, p: u8) {
        self.panel_show = match p {
            0 => [None; btop::BOX_COUNT],
            1 => [Some(true), Some(false), Some(false), Some(false), Some(false), Some(true), Some(false), Some(false)],
            _ => [Some(true), Some(true), Some(true), Some(true), Some(true), Some(false), Some(false), Some(true)],
        };
        self.vscroll = 0;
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
            15 => {
                self.look.update_opts(|o| o.rate_skip = btheme::next_rate_skip(o.rate_skip));
                self.agents.last_req_ns = 0;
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

    pub(super) fn save_btop_config(&mut self) {
        let dst = self.persist_cfg.clone().unwrap_or_else(crate::config::default_path);
        match self.look.save_current(&dst) {
            Ok(()) => self.set_status(format_args!("saved [btop] and [theme] to {}", dst.display())),
            Err(e) => self.set_status(format_args!("save failed: {e}")),
        }
    }

    /// The config file the storage page edits: the one this TUI loaded.
    fn storage_cfg_path(&self) -> Option<std::path::PathBuf> {
        self.persist_cfg.clone()
    }

    /// Open the storage page: on the local host, with the settings in the
    /// config file now, and figures measured here if the daemon sends none.
    pub(super) fn open_storage(&mut self) {
        self.show_help = false;
        self.show_storage = true;
        let mut v = storageview::View { sel: self.storage.sel, ..storageview::View::default() };
        v.memory = self.live_only_storage();
        if self.is_local_host() && v.memory.is_none() {
            let st = match self.storage_cfg_path() {
                Some(p) if p.exists() => match crate::config::load_storage(&p) {
                    Ok(st) => Some(st),
                    Err(e) => {
                        v.msg = format!("cannot edit: {e}");
                        None
                    }
                },
                Some(_) => Some(crate::config::Storage::of(&Config::default())),
                None => {
                    v.msg = "no config file to edit (read-only)".into();
                    None
                }
            };
            v.base = st;
            v.edit = st;
            if cfg!(feature = "storage") && storageview::from_info(|k| self.info.get(k).map(str::to_string)).is_none() {
                let c = self.cfg;
                v.local_use = Some(crate::budget::usage(&c.data_dir, &c.tiers, c.jobs_retention, &c.budgets, sys::now()));
            }
        }
        self.storage = v;
        self.info_refresh_soon();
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
            proto::simple(&mut b, proto::req::INFO);
            let _ = c.send(&b);
        }
    }

    pub(super) fn storage_step(&mut self, dir: i32) {
        if !self.is_local_host() {
            self.storage.msg = "read-only: remote hosts are set in their own config".into();
            return;
        }
        if self.storage.step(dir) {
            self.storage.msg.clear();
        }
    }

    /// Write the changed settings into the config file and ask the local
    /// daemon to reload them (local socket or pipe only).
    pub(super) fn storage_save(&mut self) {
        let (Some(base), Some(edit), Some(path)) = (self.storage.base, self.storage.edit, self.storage_cfg_path()) else { return };
        if !self.is_local_host() || base == edit {
            return;
        }
        if let Err(e) = crate::config::save_storage(&path, &base, &edit) {
            self.storage.msg = format!("save failed: {e}");
            return;
        }
        self.storage.base = Some(edit);
        let addr = match self.hosts.get(self.host_i) {
            Some(h) if sys::is_socket_path(&h.addr) => h.addr.clone(),
            _ => self.cfg.socket.clone(),
        };
        let mut b = Vec::new();
        proto::simple(&mut b, proto::req::RELOAD);
        let r = proto::open(&addr).map_err(ConnError::Io).and_then(|mut c| c.request(&b, resp::RELOADED, proto::ms(3000)));
        self.storage.msg = match r {
            Ok(_) => format!("saved to {}; the daemon reloaded it", path.display()),
            Err(e) => format!("saved to {}; daemon not reached ({}): applies when it starts", path.display(), proto::conn_why(&e)),
        };
        // the daemon's info has the new figures within a minute; ask now
        self.info_refresh_soon();
    }
}

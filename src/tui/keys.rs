//! Keys, mouse and actions.

use super::*;

/// A left-button press: a click on release if it did not move, a drag
/// (touch scrolling) if it did.
#[derive(Clone, Copy, Debug)]
pub(super) struct Press {
    last_y: usize,
    moved: bool,
    acc: isize,
    target: Option<Act>,
}

/// Between a terminal's paste marks (mode 2004).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum Paste {
    #[default]
    None,
    Text,
    /// past the first line of the pasted text: dropped
    Rest,
}

/// A paste that sends nothing for this long is over.
const PASTE_QUIET_NS: u64 = 5_000_000_000;

impl<'c> State<'c> {
    pub(super) fn on_esc(&mut self) -> bool {
        if self.goto.take().is_some() {
            return true;
        }
        match self.overlay {
            Overlay::None => {}
            // Esc leaves the summary first, then the page (nothing written)
            Overlay::Storage if self.storage.confirm => {
                self.storage.confirm = false;
                return true;
            }
            // Esc cancels inline machine group editing before closing Hosts
            Overlay::Hosts if self.hosts_view.is_editing() => {
                self.hosts_view.cancel_edit();
                self.hosts_view.msg.clear();
                return true;
            }
            Overlay::Storage | Overlay::Hosts | Overlay::Help | Overlay::Menu | Overlay::Proc => {
                self.hosts_view.cancel_edit();
                self.overlay = Overlay::None;
                self.proc_page = None;
                return true;
            }
        }
        // the fleet's filter (typed or set), then its cursor
        if self.view == View::Fleet
            && let Some(f) = self.fleet.as_mut()
        {
            if f.end_filter() {
                self.hover = None;
                return true;
            }
            if f.drop_cursor() {
                return true;
            }
        }
        // the ports view: the filter first, then back to the host view
        if self.view == View::Ports {
            if !self.ports.on_esc() {
                self.view = View::Host;
            }
            return true;
        }
        if self.pv.want_procs && self.view == View::Host && self.pv.on_esc() {
            if matches!(self.hover, Some(GraphHover { kind: GraphKind::ProcHist(_), .. })) {
                self.hover = None;
            }
            return true;
        }
        let active_focus = self.active_focus_panel(self.has_power());
        if self.view == View::Host && active_focus == Some(btop::BOX_SENSORS) && self.pv.on_sensor_esc() {
            return true;
        }
        if self.clear_hover() {
            return true;
        }
        if self.view == View::Host && active_focus.is_some() {
            self.focus_panel = None;
            self.vscroll = 0;
            return true;
        }
        self.clear_notice()
    }

    /// A lone ESC held longer than a sequence takes to arrive was typed:
    /// act on it now. True when the screen needs a redraw.
    pub(super) fn take_lone_esc(&mut self) -> bool {
        if self.key_pend == [0x1b] && sys::mono_ns().saturating_sub(self.key_pend_ns) > input::ESC_JOIN_NS {
            self.key_pend.clear();
            if self.paste != Paste::None {
                return false; // pasted
            }
            return self.on_esc();
        }
        false
    }

    /// Returns true when the screen needs a redraw.
    pub(super) fn on_keys(&mut self, keys_in: &[u8]) -> bool {
        // a lone ESC held from a read long ago was typed: drop it, so the
        // next key is not read as alt+key
        let mut changed = self.take_lone_esc();
        // a paste whose end never came (the connection to the terminal
        // dropped it) does not hold the keyboard for good
        let now = sys::mono_ns();
        if self.paste != Paste::None && now.saturating_sub(self.paste_ns) > PASTE_QUIET_NS {
            self.paste = Paste::None;
        }
        self.paste_ns = now;
        // a sequence cut by the previous read comes first
        let joined: Vec<u8>;
        let keys: &[u8] = if self.key_pend.is_empty() {
            keys_in
        } else {
            let n = keys_in.len().min(input::KEY_PEND_MAX + input::READ_MAX - self.key_pend.len());
            let mut j = std::mem::take(&mut self.key_pend);
            j.extend_from_slice(&keys_in[..n]);
            joined = j;
            self.key_pend = Vec::with_capacity(input::KEY_PEND_MAX);
            &joined
        };
        let mut i = 0;
        while i < keys.len() {
            // a read that ends in ESC may have cut a sequence (a burst of
            // wheel reports): keep the ESC for the next read, which joins it
            // if it comes at once (a typed ESC does nothing either way)
            if keys[i] == 0x1b && i + 1 == keys.len() {
                self.key_pend.clear();
                self.key_pend.push(0x1b);
                self.key_pend_ns = sys::mono_ns();
                break;
            }
            let (pk, len) = input::parse_key(&keys[i..]);
            if let Key::Csi { params, fin: b'~' } = pk
                && matches!(params, b"200" | b"201")
            {
                self.paste = if params == b"200" { Paste::Text } else { Paste::None };
                i += len;
                continue;
            }
            if self.paste != Paste::None && !matches!(pk, Key::Incomplete) {
                i += len;
                if let Key::Byte(b) = pk {
                    changed |= self.paste_byte(b);
                }
                continue;
            }
            let k = match pk {
                Key::Byte(b) => b,
                Key::Mouse(m) => {
                    i += len;
                    changed |= self.on_mouse(m);
                    continue;
                }
                Key::Incomplete => {
                    // wait for the rest (terminals write a sequence at once,
                    // so this is a read boundary, not a typed ESC)
                    if len <= input::KEY_PEND_MAX {
                        self.key_pend.clear();
                        self.key_pend.extend_from_slice(&keys[i..i + len]);
                        break;
                    }
                    // longer than any sequence or reply a terminal sends:
                    // a stray ESC [, ESC O or ESC ] (alt+[) before typed
                    // keys. Drop the introducer, not the keys after it.
                    i += 2;
                    continue;
                }
                Key::Ignored => {
                    i += len;
                    continue;
                }
                Key::Osc(p) => {
                    i += len;
                    if let Some(light) = btheme::osc11_light(p) {
                        self.bg_known = true;
                        changed |= self.look.set_light(light);
                    }
                    continue;
                }
                Key::Csi { params, fin } if btheme::scheme_report_light(params, fin).is_some() => {
                    i += len;
                    self.scheme_reports = true;
                    // a terminal that hides its background (Rex) may call
                    // itself dark while it draws light: macOS knows better
                    if !self.os_scheme || self.bg_known {
                        changed |= btheme::scheme_report_light(params, fin).is_some_and(|l| self.look.set_light(l));
                    }
                    continue;
                }
                Key::Csi { .. } | Key::Ss3(_) => {
                    i += len;
                    changed |= self.on_sequence(pk);
                    continue;
                }
            };
            i += len;
            if self.goto.is_some() {
                self.goto_key(k);
                changed = true;
                continue;
            }
            match self.overlay {
                // these capture the keys while open
                Overlay::Proc => {
                    changed |= self.proc_page_key(k);
                    continue;
                }
                Overlay::Storage => {
                    changed |= self.storage_key(k);
                    continue;
                }
                Overlay::Hosts => {
                    changed |= self.hosts_key(k);
                    continue;
                }
                Overlay::Help => {
                    changed |= self.help_key(k);
                    continue;
                }
                Overlay::Menu if matches!(k, b'f' | b'F' | b'\t' | b'b' | b'B' | b'?' | b'L') => self.overlay = Overlay::None,
                Overlay::Menu | Overlay::None => {}
            }
            // the fleet's cards, table and period view: sort keys, `/`
            // filter, `v` cards or table, `o` offline toggle, `e` periods, `d` period
            if self.fleet_keys() {
                let filtering = self.fleet.as_ref().is_some_and(|f| f.filter_edit);
                if !filtering && k == b'H' {
                    self.open_hosts();
                    changed = true;
                    continue;
                }
                if !filtering
                    && k == b'D'
                    && let Some(idx) = self.fleet.as_ref().and_then(|f| f.picked())
                {
                    self.toggle_host_disconnected(idx);
                    changed = true;
                    continue;
                }
                if let Some(f) = self.fleet.as_mut()
                    && f.on_key(k)
                {
                    self.hover = None;
                    changed = true;
                    continue;
                }
            }
            // the host picked with the arrows
            if matches!(k, b'\r' | b'\n') && self.fleet_keys() {
                if let Some(i) = self.fleet.as_ref().and_then(|f| f.picked()) {
                    changed |= self.act(Act::Host(i));
                }
                continue;
            }
            // the ports view: sort keys, and the filter takes every key
            // while it is typed
            if self.view == View::Ports && self.ports.on_key(k) {
                changed = true;
                continue;
            }
            // full-screen solo `⁷sensors`: `/` filter, `s` sort, `j`/`k` scroll
            // (only when no overlay/menu lies over it, and only when sensors are active on this host)
            if self.overlay == Overlay::None
                && self.view == View::Host
                && self.active_focus_panel(self.has_power()) == Some(btop::BOX_SENSORS)
                && self.pv.on_sensor_key(k)
            {
                self.hover = None;
                changed = true;
                continue;
            }
            if self.pv.want_procs && self.view == View::Host {
                // step 2 of a process action: y runs it, any other key cancels
                if let Some((kpid, act)) = self.pv.kill_confirm {
                    self.pv.kill_confirm = None;
                    let expected = self.pv.prompt_start.take();
                    if (k == b'y' || k == b'Y') && self.is_local_host() && kpid > 1 {
                        let same = expected.is_some() && crate::procs::start_of(kpid) == expected;
                        match if same { crate::procs::act(kpid, act) } else { Err(format!("pid {kpid} has exited: nothing sent")) } {
                            Ok(m) | Err(m) => self.set_status(format_args!("{m}")),
                        }
                        self.pv.p_req_ns = 0;
                        self.pv.insp = None;
                    }
                    changed = true;
                    continue;
                }
                // `0` in the signal menu: the signal's name is being typed
                if self.pv.sig_edit.is_some() {
                    if let Some(m) = self.pv.on_signal_key(k) {
                        self.set_status(format_args!("{m}"));
                    }
                    changed = true;
                    continue;
                }
                // step 1 from the signal menu: pick a signal (1-6) or renice (+/-)
                if let Some(mpid) = self.pv.sig_menu {
                    self.pv.sig_menu = None;
                    if k == b'0' && !sys::IS_WINDOWS {
                        self.pv.sig_edit = Some((mpid, String::new()));
                    } else if let Some(act) = crate::procs::PAction::from_menu_key(k)
                        && self.is_local_host()
                    {
                        self.pv.kill_confirm = Some((mpid, act));
                    } else {
                        self.pv.prompt_start = None;
                    }
                    changed = true;
                    continue;
                }
                if (k == b'K' || k == b'X')
                    && !self.pv.filter_edit
                    && !self.pv.grouped
                    && let Some(pid) = self.pv.selected_pid
                {
                    if !self.is_local_host() {
                        self.set_status(format_args!("signals are local-host only (remote hosts are read-only)"));
                    } else {
                        let shown = self.pv.rows.iter().find(|r| r.pid == pid).and_then(|r| r.start_ms);
                        self.pv.prompt_start = None;
                        match shown {
                            None => self.set_status(format_args!("cannot verify pid {pid}: nothing sent")),
                            Some(s) if crate::procs::start_of(pid) != Some(s) => {
                                self.set_status(format_args!("pid {pid} has exited: nothing sent"));
                            }
                            Some(s) => {
                                self.pv.prompt_start = Some(s);
                                if k == b'K' {
                                    self.pv.kill_confirm = Some((pid, crate::procs::PAction::Signal(crate::procs::TERM.0, crate::procs::TERM.1)));
                                } else {
                                    self.pv.sig_menu = Some(pid);
                                }
                            }
                        }
                    }
                    changed = true;
                    continue;
                }
                if k == b'O'
                    && !self.pv.filter_edit
                    && !self.pv.grouped
                    && let Some(pid) = self.pv.selected_pid
                {
                    self.open_proc_page(pid);
                    changed = true;
                    continue;
                }
                if k == b'C' && !self.pv.filter_edit {
                    self.toggle_proc_per_core();
                    changed = true;
                    continue;
                }
                if self.look.opts().vim_keys && !self.pv.filter_edit && self.procs_on_screen && matches!(k, b'j' | b'k') {
                    changed |= self.nav(if k == b'k' { Nav::Up } else { Nav::Down }, false);
                    continue;
                }
                if self.pv.on_key(k, &self.info) {
                    if matches!(self.hover, Some(GraphHover { kind: GraphKind::ProcHist(_), .. })) {
                        self.hover = None;
                    }
                    changed = true;
                    continue;
                }
            }
            match k {
                b'?' => {
                    self.overlay = Overlay::Help;
                    self.hover = None;
                }
                b'q' | b'Q' | 3 => self.quit = true,
                b'\t' => self.next_host(),
                // + zooms in (shorter span), - zooms out (longer span)
                // (about the crosshair when there is one)
                b'+' | b'=' | b'z' => {
                    if self.mode == Mode::H1 || !self.zoom_to_hover() {
                        self.zoom(-1);
                    }
                }
                b'\r' | b'\n' => {
                    if self.view != View::Host || !self.zoom_to_hover() {
                        continue;
                    }
                }
                b'@' => {
                    if self.view != View::Host {
                        continue;
                    }
                    self.overlay = Overlay::None;
                    self.goto = Some(String::new());
                }
                b'-' | b'_' | b'Z' => self.zoom(1),
                b'h' => self.scroll(1),
                b'l' => self.scroll(-1),
                b'L' | b'g' => {
                    self.mode = Mode::Live;
                    self.offset = 0;
                    self.z_stale = false;
                    self.hover = None;
                    self.clear_zoom_notice();
                }
                // the listening sockets of the host (from the fleet: of the
                // host the fleet was opened from)
                b'b' | b'B' => {
                    if self.view == View::Fleet {
                        self.toggle_fleet();
                    }
                    self.view = if self.view == View::Ports { View::Host } else { View::Ports };
                    self.hover = None;
                    self.ports.last_req_ns = 0;
                }
                b'r' => {
                    if self.view == View::Fleet {
                        if let Some(f) = self.fleet.as_mut() {
                            let n = f.retry_now();
                            if n > 0 {
                                self.set_status(format_args!("retrying {n} offline host{}", if n == 1 { "" } else { "s" }));
                            } else {
                                self.set_status(format_args!("no offline hosts to retry (disconnected hosts stay off)"));
                            }
                        }
                    } else if self.host_i > 0 && self.hosts[self.host_i].disconnected {
                        self.set_host_disconnected(self.host_i, false);
                    } else {
                        self.backoff_ms = 0;
                        self.reconnect_at_ns = 0;
                        self.opener = Opener::default(); // not one that hangs
                        self.want_connect = true;
                    }
                }
                b's' | b'S' => {
                    self.net_sync = !self.net_sync;
                    let on = self.net_sync;
                    self.look.update_opts(|o| o.net_sync = on);
                    self.hover = None;
                    self.persist_btop_opts();
                }
                b'i' => self.cycle_net_iface(),
                b'I' => {
                    self.disk_io_mode = !self.disk_io_mode;
                    let on = self.disk_io_mode;
                    self.look.update_opts(|o| o.io_mode = on);
                    self.hover = None;
                    self.persist_btop_opts();
                }
                b'f' | b'F' => self.toggle_fleet(),
                b'M' if self.view == View::Host => {
                    if !self.toggle_focus_panel() {
                        continue;
                    }
                }
                b'[' if self.view == View::Host => {
                    if !self.step_focus_panel(-1) {
                        continue;
                    }
                }
                b']' if self.view == View::Host => {
                    if !self.step_focus_panel(1) {
                        continue;
                    }
                }
                b'p' | b'P' => self.cycle_privacy(),
                b'0' if self.overlay == Overlay::Menu => self.apply_preset(0),
                b'1'..=b'9' => {
                    let idx = (k - b'1') as usize;
                    if self.view == View::Fleet {
                        if idx < self.hosts.len() {
                            self.toggle_fleet();
                            if idx != self.host_i {
                                self.switch_host(idx);
                            }
                        } else {
                            continue;
                        }
                    } else if self.active_focus_panel(self.has_power()).is_some() {
                        if !self.focus_or_unfocus_panel(idx) {
                            continue;
                        }
                    } else if !self.toggle_panel(idx) {
                        continue;
                    }
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }

    /// A key on the storage page.
    fn storage_key(&mut self, k: u8) -> bool {
        match k {
            b'q' | b'Q' | b'S' | b'?' => self.overlay = Overlay::None,
            3 => self.quit = true,
            b'j' => self.storage.select(1),
            b'k' => self.storage.select(-1),
            b'\t' => self.storage.toggle_col(),
            b'+' | b'=' | b'l' | b' ' => self.storage_step(1),
            b'-' | b'_' | b'h' => self.storage_step(-1),
            b'a' | b'A' => {
                self.storage.auto();
            }
            b'\r' | b'\n' => self.storage_review(),
            b'y' | b'Y' => self.storage_apply(),
            b'n' | b'N' => self.storage.confirm = false,
            _ => return false,
        }
        true
    }

    /// The threads, files and environment of a process: of this machine's
    /// only, and not while names are hidden.
    fn open_proc_page(&mut self, pid: i32) {
        if !self.is_local_host() {
            self.set_status(format_args!("threads, files and environment are local-host only"));
        } else if self.privacy > 0 {
            self.set_status(format_args!("threads, files and environment are hidden by privacy mode"));
        } else {
            let name = self.pv.rows.iter().find(|r| r.pid == pid).map_or("", |r| r.name.as_str());
            match procpage::View::open(pid, name) {
                Ok(v) => {
                    self.proc_page = Some(v);
                    self.overlay = Overlay::Proc;
                    self.hover = None;
                }
                Err(e) => self.set_status(format_args!("{e}")),
            }
        }
    }

    /// A key on the process page.
    fn proc_page_key(&mut self, k: u8) -> bool {
        match k {
            b'q' | b'Q' | b'O' => return self.on_esc(),
            3 => self.quit = true,
            _ => return self.proc_page.as_mut().is_some_and(|p| p.on_key(k)),
        }
        true
    }

    /// A key in the `H` Hosts settings overlay.
    fn hosts_key(&mut self, k: u8) -> bool {
        if self.hosts_view.is_editing() {
            match k {
                3 => self.quit = true,
                0x1b => {
                    self.hosts_view.cancel_edit();
                    self.hosts_view.msg.clear();
                }
                b'\r' | b'\n' => {
                    if let Some((idx, draft)) = self.hosts_view.edit_machine.take() {
                        self.hosts_view.typed = Default::default();
                        if !self.set_host_machine(idx, &draft) {
                            // Keep edit open so the user can correct invalid characters.
                            self.hosts_view.edit_machine = Some((idx, draft));
                        }
                    }
                }
                8 | 127 => {
                    if let Some((_, ref mut draft)) = self.hosts_view.edit_machine {
                        draft.pop();
                    }
                    self.hosts_view.msg.clear();
                }
                21 => {
                    // Ctrl+U clears the draft to quickly ungroup a host.
                    if let Some((_, ref mut draft)) = self.hosts_view.edit_machine {
                        draft.clear();
                    }
                    self.hosts_view.msg.clear();
                }
                _ => {
                    if let Some(c) = self.hosts_view.typed.push(k)
                        && !c.is_control()
                        && let Some((_, ref mut draft)) = self.hosts_view.edit_machine
                        && draft.chars().count() < crate::config::MACHINE_MAX_LEN
                    {
                        draft.push(c);
                        self.hosts_view.msg.clear();
                    }
                }
            }
            return true;
        }
        match k {
            b'q' | b'Q' | b'H' => {
                self.hosts_view.cancel_edit();
                self.overlay = Overlay::None;
            }
            3 => self.quit = true,
            b'j' => {
                let rows = self.hosts_rows(self.privacy);
                self.hosts_view.select(1, &rows);
            }
            b'k' => {
                let rows = self.hosts_rows(self.privacy);
                self.hosts_view.select(-1, &rows);
            }
            b'm' | b'M' => {
                if let Some(idx) = self.hosts_selected_idx() {
                    self.start_edit_host_machine(idx);
                }
            }
            b'\r' | b'\n' | b' ' => {
                if let Some(idx) = self.hosts_selected_idx() {
                    self.toggle_host_disconnected(idx);
                    self.hosts_select_host(idx);
                }
            }
            b'd' | b'D' => {
                if let Some(idx) = self.hosts_selected_idx() {
                    self.set_host_disconnected(idx, true);
                    self.hosts_select_host(idx);
                }
            }
            b'c' | b'C' => {
                if let Some(idx) = self.hosts_selected_idx() {
                    self.set_host_disconnected(idx, false);
                    self.hosts_select_host(idx);
                }
            }
            b'r' | b'R' => {
                if self.view == View::Fleet
                    && let Some(f) = self.fleet.as_mut()
                {
                    let n = f.retry_now();
                    self.hosts_view.msg =
                        if n > 0 { format!("retrying {n} offline host{}", if n == 1 { "" } else { "s" }) } else { "no offline hosts to retry".into() };
                } else if self.host_i > 0 && !self.hosts[self.host_i].disconnected {
                    self.backoff_ms = 0;
                    self.reconnect_at_ns = 0;
                    self.opener = Opener::default();
                    self.want_connect = true;
                    self.hosts_view.msg = "retrying current host…".into();
                } else {
                    self.hosts_view.msg = "no offline hosts to retry".into();
                }
            }
            _ => return false,
        }
        true
    }

    /// A key in the `?` help and options.
    fn help_key(&mut self, k: u8) -> bool {
        match k {
            b'?' | b'q' | b'Q' => self.overlay = Overlay::None,
            3 => self.quit = true,
            b'j' => self.help_step(false),
            b'k' => self.help_step(true),
            b'\r' | b'\n' | b' ' => self.toggle_help_opt(),
            b'0' => self.apply_preset(0),
            b'1' => self.apply_preset(1),
            b'2' => self.apply_preset(2),
            b'p' | b'P' => self.cycle_privacy(),
            b'H' if cfg!(feature = "net") && self.hosts.len() > 1 => self.open_hosts(),
            b'S' if cfg!(feature = "storage") => self.open_storage(),
            _ => return false,
        }
        true
    }

    /// Pasted text: typed into the filter or prompt that is open, up to its
    /// first line end, and never run as keys.
    fn paste_byte(&mut self, b: u8) -> bool {
        if matches!(b, b'\r' | b'\n') {
            self.paste = Paste::Rest;
        }
        if self.paste == Paste::Rest || b < 0x20 || b == 0x7f {
            return false;
        }
        if self.overlay == Overlay::Hosts && self.hosts_view.is_editing() {
            return self.hosts_key(b);
        }
        if self.overlay != Overlay::None {
            return false;
        }
        if self.goto.is_some() {
            self.goto_key(b);
            return true;
        }
        if self.view == View::Fleet {
            return self.fleet.as_mut().is_some_and(|f| f.filter_edit && f.on_key(b));
        }
        if self.view == View::Ports {
            return self.ports.filter_edit && self.ports.on_key(b);
        }
        if self.view == View::Host && self.active_focus_panel(self.has_power()) == Some(btop::BOX_SENSORS) && self.pv.sensor_filter_edit {
            return self.pv.on_sensor_filter_key(b);
        }
        self.pv.want_procs && self.pv.on_filter_key(b)
    }

    /// The fleet view has the keys: nothing lies over it.
    fn fleet_keys(&self) -> bool {
        self.view == View::Fleet && self.overlay == Overlay::None
    }

    /// Arrows, shift-tab, page keys and Home/End; every other complete
    /// sequence (F1, F2, modified arrows, ...) is ignored rather than read
    /// as its bytes.
    fn on_sequence(&mut self, key: Key) -> bool {
        let (a, params, csi): (u8, &[u8], bool) = match key {
            Key::Csi { params, fin } => (fin, params, true),
            Key::Ss3(f) => (f, b"", false), // application cursor keys: ESC O C
            _ => return false,
        };
        if self.goto.is_some() {
            return false;
        }
        if params.is_empty() {
            if self.overlay == Overlay::Storage {
                match a {
                    b'A' => self.storage.select(-1),
                    b'B' => self.storage.select(1),
                    b'C' => self.storage_step(1),
                    b'D' => self.storage_step(-1),
                    b'Z' if csi => self.storage.toggle_col(),
                    _ => return false,
                }
                return true;
            }
            if self.overlay == Overlay::Hosts {
                if self.hosts_view.is_editing() {
                    return false;
                }
                let rows = self.hosts_rows(self.privacy);
                match a {
                    b'A' => self.hosts_view.select(-1, &rows),
                    b'B' => self.hosts_view.select(1, &rows),
                    b'H' => {
                        self.hosts_view.nav(Nav::Home, &rows);
                    }
                    b'F' => {
                        self.hosts_view.nav(Nav::End, &rows);
                    }
                    _ => return false,
                }
                return true;
            }
            if self.overlay == Overlay::Help {
                match a {
                    b'A' => self.help_step(true),
                    b'B' => self.help_step(false),
                    b'C' | b'D' => self.toggle_help_opt(),
                    _ => return false,
                }
                return true;
            }
            if self.overlay == Overlay::Proc && !matches!(a, b'A' | b'B' | b'H' | b'F') {
                return false;
            }
            if self.fleet_keys() && matches!(a, b'A'..=b'D') {
                let d = [(0, -1), (0, 1), (1, 0), (-1, 0)][usize::from(a - b'A')];
                let moved = self.fleet.as_mut().is_some_and(|f| f.move_cursor(d));
                if moved {
                    self.hover = None;
                }
                return moved;
            }
            match a {
                b'D' => self.scroll(1),
                b'C' => self.scroll(-1),
                b'Z' if csi => self.prev_host(),
                b'A' => return self.nav(Nav::Up, false),
                b'B' => return self.nav(Nav::Down, false),
                b'H' => return self.nav(Nav::Home, true),
                b'F' => return self.nav(Nav::End, true),
                _ => return false,
            }
            return true;
        }
        if !csi {
            return false;
        }
        // shift+arrows and shift+PgUp/PgDn: the page, never the process list
        if params == b"1;2" && (a == b'A' || a == b'B') {
            return self.nav(if a == b'A' { Nav::Up } else { Nav::Down }, true);
        }
        if a != b'~' {
            return false;
        }
        match params {
            b"5" => self.nav(Nav::PageUp, false),
            b"6" => self.nav(Nav::PageDown, false),
            b"5;2" => self.nav(Nav::PageUp, true),
            b"6;2" => self.nav(Nav::PageDown, true),
            b"1" | b"7" => self.nav(Nav::Home, true),
            b"4" | b"8" => self.nav(Nav::End, true),
            _ => false,
        }
    }

    /// Scrolling by keys, wheel, swipe or a "more" count. The fleet view
    /// scrolls by card rows. The host view: the process list when its box is
    /// on screen (unless `page`), else the page when it is taller than the
    /// window; at either end of the list, the page goes on (as nested scroll
    /// areas do in a browser). True when something moved.
    fn nav(&mut self, n: Nav, page: bool) -> bool {
        if self.overlay == Overlay::Menu {
            if self.menu_vmax == 0 {
                return false;
            }
            let step = match n {
                Nav::Up | Nav::Down => 1,
                Nav::PageUp | Nav::PageDown => self.menu_page.saturating_sub(2).max(3),
                Nav::Home | Nav::End => self.menu_vmax,
            };
            let old = self.menu_scroll;
            self.menu_scroll = match n {
                Nav::Up | Nav::PageUp | Nav::Home => self.menu_scroll.saturating_sub(step),
                Nav::Down | Nav::PageDown | Nav::End => (self.menu_scroll + step).min(self.menu_vmax),
            };
            return self.menu_scroll != old;
        }
        if self.overlay == Overlay::Hosts {
            if self.hosts_view.is_editing() {
                return false;
            }
            let rows = self.hosts_rows(self.privacy);
            return self.hosts_view.nav(n, &rows);
        }
        if self.overlay == Overlay::Proc {
            return self.proc_page.as_mut().is_some_and(|p| p.nav(n));
        }
        if self.view == View::Ports {
            return self.ports.nav(n);
        }
        if self.view == View::Fleet {
            let Some(f) = self.fleet.as_mut() else { return false };
            if f.nav(n) {
                self.hover = None;
                return true;
            }
            return false;
        }
        if self.view == View::Host && self.active_focus_panel(self.has_power()) == Some(btop::BOX_SENSORS) {
            return self.pv.sensor_nav(n);
        }
        if !page && self.pv.want_procs && self.procs_on_screen && n != Nav::Home && n != Nav::End {
            let before = self.pv.scroll;
            let pstep: isize = match n {
                Nav::Up | Nav::Down => 1,
                _ => (self.pv.visible.max(2) - 1) as isize,
            };
            self.pv.scroll_by(if n == Nav::Up || n == Nav::PageUp { -pstep } else { pstep });
            if self.pv.scroll != before || self.vmax == 0 {
                return true;
            }
        }
        if self.vmax == 0 {
            return false;
        }
        let step = match n {
            Nav::Up | Nav::Down => 1,
            Nav::PageUp | Nav::PageDown => self.vpage.max(2) - 1,
            Nav::Home | Nav::End => self.vmax,
        };
        let old = self.vscroll;
        self.vscroll = match n {
            Nav::Up | Nav::PageUp | Nav::Home => self.vscroll.saturating_sub(step),
            Nav::Down | Nav::PageDown | Nav::End => (self.vscroll + step).min(self.vmax),
        };
        if self.vscroll != old {
            self.hover = None;
            return true;
        }
        false
    }

    /// Wheel (and phone swipes, which arrive as wheel events): over the
    /// process list it scrolls the list, elsewhere the page or the fleet. A
    /// left click acts on release where it was pressed; a press that moves
    /// is a drag, which scrolls like a swipe (finger up = down).
    fn on_mouse(&mut self, m: Mouse) -> bool {
        match m.ev {
            Ev::WheelUp | Ev::WheelDown => {
                let up = m.ev == Ev::WheelUp;
                if self.overlay == Overlay::Storage {
                    self.storage.select(if up { -1 } else { 1 });
                    return true;
                }
                if self.overlay == Overlay::Hosts {
                    if self.hosts_view.is_editing() {
                        return false;
                    }
                    let rows = self.hosts_rows(self.privacy);
                    self.hosts_view.select(if up { -1 } else { 1 }, &rows);
                    return true;
                }
                if self.overlay == Overlay::Help {
                    self.help_step(up);
                    return true;
                }
                let dir = if up { Nav::Up } else { Nav::Down };
                if self.view == View::Fleet {
                    return self.nav(dir, false);
                }
                let on_procs = matches!(self.hits.at(m.x, m.y), Some(Act::Procs | Act::ProcRow(_) | Act::ProcGroup(_)));
                let mut moved = false;
                for _ in 0..input::WHEEL_LINES {
                    moved |= self.nav(dir, !on_procs);
                }
                moved
            }
            Ev::Press => {
                if m.button != 0 {
                    return false;
                }
                self.press = Some(Press { last_y: m.y, moved: false, acc: 0, target: self.hits.at(m.x, m.y) });
                false
            }
            Ev::Drag => {
                let Some(mut p) = self.press else { return false };
                // along the storage page's slider: the notch under the pointer
                if self.overlay == Overlay::Storage && m.button == 0 && matches!(p.target, Some(Act::StorageNotch(_))) {
                    p.moved = true;
                    self.press = Some(p);
                    return match self.hits.at(m.x, m.y).or_else(|| self.hits.at(m.x, p.last_y)) {
                        Some(Act::StorageNotch(i)) => self.storage.set_notch(i),
                        _ => false,
                    };
                }
                if m.button != 0 || m.y == p.last_y {
                    return false;
                }
                let d = p.last_y as isize - m.y as isize;
                p.last_y = m.y;
                p.moved = true;
                let r = self.drag_by(d, &mut p);
                self.press = Some(p);
                r
            }
            Ev::Release => {
                let Some(p) = self.press.take() else { return false };
                if p.moved {
                    return false;
                }
                // a click: pressed and released on the same target; on a
                // zoomed graph, a level closer to the time under it
                let Some(t) = p.target else {
                    let on_graph = self.hits.at(m.x, m.y).is_none() && self.view == View::Host && m.y == p.last_y;
                    self.hover = self.graphs.at(m.x, m.y).filter(|_| on_graph).map(|(kind, col)| GraphHover { kind, col }).or(self.hover);
                    return on_graph && self.graphs.at(m.x, m.y).is_some() && self.zoom_to_hover();
                };
                if self.hits.at(m.x, m.y) != Some(t) {
                    return false;
                }
                self.act(t)
            }
            Ev::Move => {
                if self.overlay != Overlay::None || self.view == View::Ports {
                    return self.clear_hover();
                }
                let next = self.graphs.at(m.x, m.y).map(|(kind, col)| GraphHover { kind, col });
                if next == self.hover {
                    return false;
                }
                self.hover = next;
                true
            }
            Ev::Other => false,
        }
    }

    /// Drag scrolling: the fleet by whole card rows, the page or the process
    /// list (when the drag started on it) by lines.
    fn drag_by(&mut self, d: isize, p: &mut Press) -> bool {
        if self.view == View::Fleet {
            let Some(f) = self.fleet.as_ref() else { return false };
            p.acc += d;
            let rh = f.drag_row_h() as isize;
            let mut moved = false;
            while p.acc >= rh {
                moved = self.nav(Nav::Down, false) || moved;
                p.acc -= rh;
            }
            while p.acc <= -rh {
                moved = self.nav(Nav::Up, false) || moved;
                p.acc += rh;
            }
            return moved;
        }
        let on_procs = matches!(p.target, Some(Act::Procs | Act::ProcRow(_) | Act::ProcGroup(_)));
        let mut moved = false;
        for _ in 0..d.unsigned_abs() {
            moved = self.nav(if d > 0 { Nav::Down } else { Nav::Up }, !on_procs) || moved;
        }
        moved
    }

    /// A click on a target: the key it stands for, the host, or scrolling.
    pub(super) fn act(&mut self, a: Act) -> bool {
        match a {
            Act::Key(0x1b) => self.on_esc(),
            Act::Key(k) => self.on_keys(&[k]),
            Act::Host(idx) => {
                if idx >= self.hosts.len() {
                    return false;
                }
                // as its number key does in the fleet view
                if self.view == View::Fleet {
                    self.toggle_fleet();
                }
                if idx != self.host_i {
                    self.switch_host(idx);
                }
                true
            }
            Act::Nav(n) => self.nav(n, true),
            Act::FleetSort(c) => {
                if self.view == View::Fleet && self.fleet.as_mut().is_some_and(|f| f.sort_col(c)) {
                    self.hover = None;
                    true
                } else {
                    false
                }
            }
            Act::HostToggle(idx) => {
                if self.overlay == Overlay::Hosts && !self.hosts_view.is_editing() && idx < self.hosts.len() {
                    self.toggle_host_disconnected(idx);
                    self.hosts_select_host(idx);
                    true
                } else {
                    false
                }
            }
            Act::FocusPanel(idx) => self.focus_or_unfocus_panel(idx),
            Act::UnfocusPanel => {
                if self.focus_panel.take().is_some() {
                    self.hover = None;
                    self.vscroll = 0;
                    true
                } else {
                    false
                }
            }
            Act::SensorGroup(idx) => {
                if self.view == View::Host && self.active_focus_panel(self.has_power()) == Some(btop::BOX_SENSORS) {
                    self.pv.select_sensor_group_idx(idx);
                    self.hover = None;
                    true
                } else {
                    false
                }
            }
            Act::NetIface(idx) => self.toggle_net_iface(idx),
            Act::Procs => false,
            Act::ProcRow(pid) => {
                self.pv.select_pid(pid);
                if matches!(self.hover, Some(GraphHover { kind: GraphKind::ProcHist(p), .. }) if p != pid) {
                    self.hover = None;
                }
                true
            }
            Act::ProcGroup(idx) => {
                self.pv.select_group_idx(idx);
                if matches!(self.hover, Some(GraphHover { kind: GraphKind::ProcHist(_), .. })) {
                    self.hover = None;
                }
                true
            }
            Act::HelpOpt(idx) => {
                if idx < btop::HELP_OPT_COUNT {
                    self.help_sel = idx;
                    self.toggle_help_opt();
                    true
                } else {
                    false
                }
            }
            Act::HelpPanel(idx) => self.toggle_panel(idx),
            Act::StorageRow(idx) => {
                if self.overlay != Overlay::Storage || idx >= storageview::ROWS {
                    return false;
                }
                if self.storage.cell() == idx {
                    self.storage_step(1);
                } else {
                    self.storage.select_cell(idx);
                }
                true
            }
            Act::StorageNotch(i) => self.overlay == Overlay::Storage && self.storage.set_notch(i),
            Act::Quit => {
                self.quit = true;
                true
            }
            Act::TouchMenu => {
                self.hover = None;
                self.overlay = if self.overlay == Overlay::Menu { Overlay::None } else { Overlay::Menu };
                self.menu_scroll = 0;
                true
            }
            Act::MenuDo(k) => {
                self.overlay = Overlay::None;
                if k == b'H' {
                    self.open_hosts();
                    return true;
                }
                if matches!(k, b'\t' | b'?') && self.view == View::Fleet {
                    self.toggle_fleet();
                }
                self.on_keys(&[k])
            }
        }
    }

    /// What the fleet view shows: its cards (or table) or the period view.
    pub(super) fn fleet_sub(&self) -> fleet::Sub {
        if self.view == View::Fleet && self.fleet.as_ref().is_some_and(|f| f.period_on) { fleet::Sub::Period } else { fleet::Sub::Cards }
    }

    /// Show or leave the fleet view; its connections are open only while
    /// it is shown.
    pub(super) fn toggle_fleet(&mut self) {
        self.hover = None;
        if self.view == View::Fleet {
            self.view = View::Host;
            if let Some(f) = self.fleet.as_mut() {
                f.close();
            }
            return;
        }
        if !cfg!(feature = "net") {
            self.set_status(format_args!("fleet view: {}", crate::features::NO_NET));
            return;
        }
        let copies = (cfg!(feature = "collector") && self.cfg.collector.on()).then(|| self.cfg.collector_dir());
        let f = self.fleet.get_or_insert_with(|| Box::new(fleet::Fleet::new(&self.hosts)));
        f.copies = copies;
        f.wake = self.wake.as_ref().and_then(|w| w.try_clone().ok());
        f.open();
        self.view = View::Fleet;
    }

    fn switch_host(&mut self, idx: usize) {
        self.host_i = idx;
        self.want_connect = true;
        self.hover = None;
        self.clear_notice();
        self.pv.cancel_prompt();
    }

    fn next_host(&mut self) {
        let n = self.hosts.len();
        if n >= 2 {
            // Skip manually disconnected hosts when cycling via Tab, unless
            // every other host is disconnected.
            for step in 1..=n {
                let idx = (self.host_i + step) % n;
                if idx == 0 || !self.hosts[idx].disconnected || step == n {
                    if idx != self.host_i {
                        self.switch_host(idx);
                    }
                    return;
                }
            }
        }
    }

    fn prev_host(&mut self) {
        let n = self.hosts.len();
        if n >= 2 {
            for step in 1..=n {
                let idx = (self.host_i + n - step) % n;
                if idx == 0 || !self.hosts[idx].disconnected || step == n {
                    if idx != self.host_i {
                        self.switch_host(idx);
                    }
                    return;
                }
            }
        }
    }
}

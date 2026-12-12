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

impl<'c> State<'c> {
    /// A key while typing a custom period (`D`).
    fn on_days_key(&mut self, k: u8) {
        let Some((agents, buf)) = self.days_prompt.as_mut() else { return };
        let agents = *agents;
        match k {
            b'0'..=b'9' if buf.len() < 4 => buf.push(k as char),
            8 | 127 => {
                buf.pop();
            }
            b'\r' | b'\n' => {
                let days = buf.parse::<u16>().unwrap_or(0);
                self.days_prompt = None;
                if !(1..=btheme::MAX_DAYS).contains(&days) {
                    self.set_status(format_args!("a period of 1 to {} days", btheme::MAX_DAYS));
                    return;
                }
                let fleet_period = self.show_fleet && !self.show_agents && !self.show_jobs && self.fleet.as_ref().is_some_and(|f| f.period_on);
                if agents {
                    self.look.update_opts(|o| o.agent_days = days);
                    self.agents.want_custom(days);
                    self.agents.last_req_ns = 0;
                    if let Some(f) = self.fleet.as_mut() {
                        f.agents.want_custom(days);
                        f.want_custom_period(days);
                        f.ask_sub_now();
                    }
                } else {
                    self.look.update_opts(|o| o.job_days = days);
                    self.jobs.want_custom(days);
                    self.jobs.last_req_ns = 0;
                    if let Some(f) = self.fleet.as_mut() {
                        f.jobs.want_custom(days);
                        f.ask_sub_now();
                    }
                }
                self.persist_btop_opts();
                let what = if fleet_period {
                    "the fleet's energy, cost and tokens"
                } else if agents {
                    "agent totals"
                } else {
                    "jobs"
                };
                self.set_status(format_args!("{what} over the last {days} days"));
            }
            0x1b => self.days_prompt = None,
            _ => {}
        }
    }

    fn on_esc(&mut self) -> bool {
        if self.days_prompt.take().is_some() {
            return true;
        }
        // the fleet's filter: typed or set, Esc drops it
        if self.show_fleet
            && !self.show_agents
            && !self.show_jobs
            && !self.show_help
            && !self.show_menu
            && let Some(f) = self.fleet.as_mut()
            && f.end_filter()
        {
            return true;
        }
        if self.show_menu {
            self.show_menu = false;
            return true;
        }
        if self.show_storage {
            self.show_storage = false;
            return true;
        }
        if self.show_alerts {
            self.show_alerts = false;
            return true;
        }
        if self.show_help {
            self.show_help = false;
            return true;
        }
        if self.pv.want_procs && !self.show_jobs && !self.show_agents && !self.show_fleet {
            return self.pv.on_esc();
        }
        false
    }

    /// A lone ESC held longer than a sequence takes to arrive was typed:
    /// act on it now. True when the screen needs a redraw.
    pub(super) fn take_lone_esc(&mut self) -> bool {
        if self.key_pend == [0x1b] && sys::mono_ns().saturating_sub(self.key_pend_ns) > input::ESC_JOIN_NS {
            self.key_pend.clear();
            return self.on_esc();
        }
        false
    }

    /// Returns true when the screen needs a redraw.
    pub(super) fn on_keys(&mut self, keys_in: &[u8]) -> bool {
        // a lone ESC held from a read long ago was typed: drop it, so the
        // next key is not read as alt+key
        let mut changed = self.take_lone_esc();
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
                    if !(self.os_scheme && !self.bg_known) {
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
            // the storage page captures keys while open
            if self.show_storage {
                match k {
                    b'q' | b'Q' | b'S' | b'?' => self.show_storage = false,
                    3 => self.quit = true,
                    b'j' => self.storage.select(1),
                    b'k' => self.storage.select(-1),
                    b'+' | b'=' | b'l' | b' ' => self.storage_step(1),
                    b'-' | b'_' | b'h' => self.storage_step(-1),
                    b'\r' | b'\n' | b'w' | b'W' => self.storage_save(),
                    _ => continue,
                }
                changed = true;
                continue;
            }
            // so does the alerts list
            if self.show_alerts {
                match k {
                    b'q' | b'Q' | b'!' => self.show_alerts = false,
                    3 => self.quit = true,
                    b'j' | b'k' => self.alerts.on_key(k),
                    _ => continue,
                }
                changed = true;
                continue;
            }
            // `?` help & live options modal captures keys while open
            if self.show_help {
                match k {
                    b'?' | b'q' | b'Q' => self.show_help = false,
                    3 => self.quit = true,
                    b'j' => self.help_sel = (self.help_sel + 1) % btop::HELP_OPT_COUNT,
                    b'k' => self.help_sel = (self.help_sel + btop::HELP_OPT_COUNT - 1) % btop::HELP_OPT_COUNT,
                    b'\r' | b'\n' | b' ' => self.toggle_help_opt(),
                    b'0' => self.apply_preset(0),
                    b'1' => self.apply_preset(1),
                    b'2' => self.apply_preset(2),
                    b'p' | b'P' => self.privacy = (self.privacy + 1) % 3,
                    b'W' | b'w' => self.save_btop_config(),
                    b'S' => self.open_storage(),
                    _ => continue,
                }
                changed = true;
                continue;
            }
            if self.show_menu && matches!(k, b'f' | b'F' | b'\t' | b'j' | b'J' | b'a' | b'A' | b'?' | b'L') {
                self.show_menu = false;
            }
            // typing a custom period: digits, backspace, Enter, Esc
            if self.days_prompt.is_some() {
                self.on_days_key(k);
                changed = true;
                continue;
            }
            let fleet_own = self.show_fleet && !self.show_agents && !self.show_jobs && !self.show_help && !self.show_storage && !self.show_menu;
            let fleet_period = fleet_own && self.fleet.as_ref().is_some_and(|f| f.period_on);
            // D: a custom period of the agents' totals or the jobs' history
            // (the fleet's period view: the agents' custom period)
            if k == b'D' && (self.show_agents || self.show_jobs || fleet_period) && !self.show_help && !self.show_storage && !self.fleet_filtering() {
                let o = *self.look.opts();
                let ag = self.show_agents || fleet_period;
                let d = if ag { o.agent_days } else { o.job_days };
                self.days_prompt = Some((ag, if d > 0 { d.to_string() } else { String::new() }));
                changed = true;
                continue;
            }
            // the fleet's cards, table and period view: sort keys, `/`
            // filter, `v` cards or table, `e` periods, `d` period
            if fleet_own
                && let Some(f) = self.fleet.as_mut()
                && f.on_key(k, self.look.opts().agent_days)
            {
                changed = true;
                continue;
            }
            // i: which token kinds the agents' rates count (saved like the
            // other options; asked for again at once)
            if self.show_agents && k == b'i' {
                self.look.update_opts(|o| o.rate_skip = btheme::next_rate_skip(o.rate_skip));
                self.persist_btop_opts();
                self.agents.last_req_ns = 0;
                if let Some(f) = self.fleet.as_mut() {
                    f.ask_sub_now();
                }
                self.set_status(format_args!("tokens/min counts: {}", btheme::rate_kinds(self.look.opts().rate_skip).replace(',', ", ")));
                changed = true;
                continue;
            }
            // d: the jobs view's period (24 h of jobs, totals by label)
            if self.show_jobs && !self.show_help && !self.show_storage {
                if !self.show_fleet && self.jobs.on_key(k, self.look.opts().job_days) {
                    changed = true;
                    continue;
                }
                if self.show_fleet
                    && let Some(f) = self.fleet.as_mut()
                    && f.jobs.on_key(k, self.look.opts().job_days)
                {
                    f.ask_sub_now();
                    changed = true;
                    continue;
                }
            }
            // process box interactive keys (only while shown and not in overlay)
            if self.show_agents && !self.show_fleet && self.agents.on_key(k) {
                changed = true;
                continue;
            }
            if self.show_agents
                && self.show_fleet
                && let Some(f) = self.fleet.as_mut()
                && f.agents.on_key(k)
            {
                changed = true;
                continue;
            }
            if self.pv.want_procs && !self.show_jobs && !self.show_agents && !self.show_fleet {
                // step 2 of a process action: y runs it, any other key cancels
                if let Some((kpid, act)) = self.pv.kill_confirm {
                    self.pv.kill_confirm = None;
                    if (k == b'y' || k == b'Y') && self.is_local_host() && kpid > 1 {
                        match crate::procs::act(kpid, act) {
                            Ok(m) | Err(m) => self.set_status(format_args!("{m}")),
                        }
                        self.pv.p_req_ns = 0;
                        self.pv.insp = None;
                    }
                    changed = true;
                    continue;
                }
                // step 1 from the signal menu: pick a signal (1-6) or renice (+/-)
                if let Some(mpid) = self.pv.sig_menu {
                    self.pv.sig_menu = None;
                    if let Some(act) = crate::procs::PAction::from_menu_key(k)
                        && self.is_local_host()
                    {
                        self.pv.kill_confirm = Some((mpid, act));
                    }
                    changed = true;
                    continue;
                }
                if (k == b'K' || k == b'X') && !self.pv.filter_edit {
                    if let Some(pid) = self.pv.selected_pid {
                        if self.is_local_host() {
                            if k == b'K' {
                                self.pv.kill_confirm = Some((pid, crate::procs::PAction::Signal(crate::procs::TERM.0, crate::procs::TERM.1)));
                            } else {
                                self.pv.sig_menu = Some(pid);
                            }
                        } else {
                            self.set_status(format_args!("signals are local-host only (remote hosts are read-only)"));
                        }
                        changed = true;
                        continue;
                    }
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
                    changed = true;
                    continue;
                }
            }
            match k {
                b'?' => self.show_help = true,
                b'!' if !self.show_fleet && cfg!(feature = "alerts") => self.show_alerts = true,
                b'q' | b'Q' | 3 => self.quit = true,
                b'\t' => self.next_host(),
                // + zooms in (shorter span), - zooms out (longer span)
                b'+' | b'=' | b'z' => self.zoom(-1),
                b'-' | b'_' | b'Z' => self.zoom(1),
                b'h' => self.scroll(1),
                b'l' => self.scroll(-1),
                b'L' | b'g' => {
                    self.mode = Mode::Live;
                    self.offset = 0;
                }
                b'j' | b'J' => {
                    self.show_jobs = !self.show_jobs;
                    self.show_agents = false;
                    self.jobs.last_req_ns = 0;
                }
                b'a' | b'A' => {
                    self.show_agents = !self.show_agents;
                    self.show_jobs = false;
                    self.agents.last_req_ns = 0;
                }
                b'r' => {
                    self.backoff_ms = 0;
                    self.reconnect_at_ns = 0;
                    self.want_connect = true;
                }
                b's' | b'S' => {
                    self.net_sync = !self.net_sync;
                    let on = self.net_sync;
                    self.look.update_opts(|o| o.net_sync = on);
                    self.persist_btop_opts();
                }
                b'i' => self.cycle_net_iface(),
                b'I' => {
                    self.disk_io_mode = !self.disk_io_mode;
                    let on = self.disk_io_mode;
                    self.look.update_opts(|o| o.io_mode = on);
                    self.persist_btop_opts();
                }
                b'f' | b'F' => self.toggle_fleet(),
                b'p' | b'P' => self.privacy = (self.privacy + 1) % 3,
                b'0' if self.show_menu => self.apply_preset(0),
                b'1'..=b'9' => {
                    let idx = (k - b'1') as usize;
                    if self.show_fleet {
                        if idx < self.hosts.len() {
                            self.toggle_fleet();
                            if idx != self.host_i {
                                self.host_i = idx;
                                self.want_connect = true;
                            }
                        } else {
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

    /// Arrows, shift-tab, page keys and Home/End; every other complete
    /// sequence (F1, F2, modified arrows, ...) is ignored rather than read
    /// as its bytes.
    fn on_sequence(&mut self, key: Key) -> bool {
        let (a, params, csi): (u8, &[u8], bool) = match key {
            Key::Csi { params, fin } => (fin, params, true),
            Key::Ss3(f) => (f, b"", false), // application cursor keys: ESC O C
            _ => return false,
        };
        if params.is_empty() {
            if self.show_alerts {
                match a {
                    b'A' | b'B' => self.alerts.on_key(a),
                    _ => return false,
                }
                return true;
            }
            if self.show_storage {
                match a {
                    b'A' => self.storage.select(-1),
                    b'B' => self.storage.select(1),
                    b'C' => self.storage_step(1),
                    b'D' => self.storage_step(-1),
                    _ => return false,
                }
                return true;
            }
            if self.show_help {
                match a {
                    b'A' => self.help_sel = (self.help_sel + btop::HELP_OPT_COUNT - 1) % btop::HELP_OPT_COUNT,
                    b'B' => self.help_sel = (self.help_sel + 1) % btop::HELP_OPT_COUNT,
                    b'C' | b'D' => self.toggle_help_opt(),
                    _ => return false,
                }
                return true;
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
        if self.show_menu {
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
        if self.show_jobs || self.show_agents {
            let fleet = if self.show_fleet { self.fleet.as_deref_mut() } else { None };
            return match fleet {
                Some(f) if self.show_agents => f.agents.scroll.nav(n),
                Some(f) => f.jobs.scroll.nav(n),
                None if self.show_agents => self.agents.scroll.nav(n),
                None => self.jobs.scroll.nav(n),
            };
        }
        if self.show_fleet {
            let Some(f) = self.fleet.as_mut() else { return false };
            return f.nav(n);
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
        self.vscroll != old
    }

    /// Wheel (and phone swipes, which arrive as wheel events): over the
    /// process list it scrolls the list, elsewhere the page or the fleet. A
    /// left click acts on release where it was pressed; a press that moves
    /// is a drag, which scrolls like a swipe (finger up = down).
    fn on_mouse(&mut self, m: Mouse) -> bool {
        match m.ev {
            Ev::WheelUp | Ev::WheelDown => {
                let up = m.ev == Ev::WheelUp;
                let dir = if up { Nav::Up } else { Nav::Down };
                if self.show_fleet {
                    return self.nav(dir, false);
                }
                let on_procs = matches!(self.hits.at(m.x, m.y), Some(Act::Procs | Act::ProcRow(_)));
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
                // a click: pressed and released on the same target
                let Some(t) = p.target else { return false };
                if self.hits.at(m.x, m.y) != Some(t) {
                    return false;
                }
                self.act(t)
            }
            Ev::Move | Ev::Other => false,
        }
    }

    /// Drag scrolling: the fleet by whole card rows, the page or the process
    /// list (when the drag started on it) by lines.
    fn drag_by(&mut self, d: isize, p: &mut Press) -> bool {
        if self.show_fleet {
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
        let on_procs = matches!(p.target, Some(Act::Procs | Act::ProcRow(_)));
        let mut moved = false;
        for _ in 0..d.unsigned_abs() {
            moved = self.nav(if d > 0 { Nav::Down } else { Nav::Up }, !on_procs) || moved;
        }
        moved
    }

    /// A click on a target: the key it stands for, the host, or scrolling.
    pub(super) fn act(&mut self, a: Act) -> bool {
        match a {
            Act::Key(k) => self.on_keys(&[k]),
            Act::Host(idx) => {
                if idx >= self.hosts.len() {
                    return false;
                }
                // as its number key does in the fleet view
                if self.show_fleet {
                    self.toggle_fleet();
                }
                if idx != self.host_i {
                    self.host_i = idx;
                    self.want_connect = true;
                }
                true
            }
            Act::Nav(n) => self.nav(n, true),
            Act::FleetSort(c) => self.show_fleet && self.fleet.as_mut().is_some_and(|f| f.sort_col(c)),
            Act::Procs => false,
            Act::ProcRow(pid) => {
                self.pv.select_pid(pid);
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
                if !self.show_storage || idx >= storageview::ROWS {
                    return false;
                }
                if self.storage.sel == idx {
                    self.storage_step(1);
                } else {
                    self.storage.sel = idx;
                }
                true
            }
            Act::Quit => {
                self.quit = true;
                true
            }
            Act::TouchMenu => {
                self.show_menu = !self.show_menu;
                if self.show_menu {
                    self.show_help = false;
                    self.menu_scroll = 0;
                }
                true
            }
            Act::MenuDo(k) => {
                self.show_menu = false;
                if k == b'f' {
                    self.show_jobs = false;
                    self.show_agents = false;
                } else if matches!(k, b'\t' | b'?') && self.show_fleet {
                    self.toggle_fleet();
                }
                self.on_keys(&[k])
            }
        }
    }

    /// What the fleet view shows: its cards, or every host's agents or jobs.
    pub(super) fn fleet_sub(&self) -> fleet::Sub {
        match (self.show_fleet, self.show_agents, self.show_jobs) {
            (true, true, _) => fleet::Sub::Agents,
            (true, _, true) => fleet::Sub::Jobs,
            (true, ..) if self.fleet.as_ref().is_some_and(|f| f.period_on) => fleet::Sub::Period,
            _ => fleet::Sub::Cards,
        }
    }

    /// The fleet's filter is being typed (keys are its own).
    fn fleet_filtering(&self) -> bool {
        self.show_fleet && self.fleet.as_ref().is_some_and(|f| f.filter_edit)
    }

    /// Show or leave the fleet view; its connections are open only while
    /// it is shown.
    pub(super) fn toggle_fleet(&mut self) {
        if self.show_fleet {
            self.show_fleet = false;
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
        let f = self.fleet.get_or_insert_with(|| {
            let mut f = Box::new(fleet::Fleet::new(&self.hosts));
            if self.discover {
                f.set_browse(&self.cfg.discovery);
            }
            f
        });
        f.copies = copies;
        f.open();
        self.show_fleet = true;
    }

    /// The fleet view's hosts found, or given a token, since the last call:
    /// into the host list at their numbers.
    pub(super) fn take_found(&mut self, added: Vec<fleet::Added>) {
        for (i, h, no_token) in added {
            match i.cmp(&self.hosts.len()) {
                std::cmp::Ordering::Less => self.hosts[i] = h,
                std::cmp::Ordering::Equal => self.hosts.push(h),
                // numbers are handed out in order: never past the end
                std::cmp::Ordering::Greater => continue,
            }
            self.no_token.retain(|&x| x != i);
            if no_token {
                self.no_token.push(i);
            }
        }
    }

    fn next_host(&mut self) {
        if self.hosts.len() >= 2 {
            self.host_i = (self.host_i + 1) % self.hosts.len();
            self.want_connect = true;
        }
    }

    fn prev_host(&mut self) {
        if self.hosts.len() >= 2 {
            self.host_i = (self.host_i + self.hosts.len() - 1) % self.hosts.len();
            self.want_connect = true;
        }
    }
}

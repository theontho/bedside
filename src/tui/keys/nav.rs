use super::*;

impl<'c> State<'c> {
    /// The fleet view has the keys: nothing lies over it.
    pub(super) fn fleet_keys(&self) -> bool {
        self.view == View::Fleet && self.overlay == Overlay::None
    }

    /// True when the last drawn frame used the narrow mobile layout
    /// (`0 < scr_w < BARE_BELOW`).
    pub(super) fn is_mobile(&self) -> bool {
        self.scr_w > 0 && self.scr_w < btop::BARE_BELOW
    }

    /// Lines scrolled per wheel / swipe event: 1 line on mobile layouts so
    /// every screen scrolls at the exact same line-by-line pace, and
    /// `WHEEL_LINES` (3) on desktop layouts.
    pub(super) fn wheel_lines(&self) -> usize {
        if self.is_mobile() { input::MOBILE_WHEEL_LINES } else { input::WHEEL_LINES }
    }

    /// Arrows, shift-tab, page keys and Home/End; every other complete
    /// sequence (F1, F2, modified arrows, ...) is ignored rather than read
    /// as its bytes.
    pub(super) fn on_sequence(&mut self, key: Key) -> bool {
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
                match a {
                    b'A' => self.hosts_select_step(-1),
                    b'B' => self.hosts_select_step(1),
                    b'H' => {
                        self.hosts_nav(Nav::Home);
                    }
                    b'F' => {
                        self.hosts_nav(Nav::End);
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
            if matches!(self.overlay, Overlay::Proc | Overlay::Menu) && !matches!(a, b'A' | b'B' | b'H' | b'F') {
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
    pub(super) fn nav(&mut self, n: Nav, page: bool) -> bool {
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
            return self.hosts_nav(n);
        }
        if self.overlay == Overlay::Proc {
            return self.proc_page.as_mut().is_some_and(|p| p.nav(n));
        }
        if matches!(self.overlay, Overlay::Help | Overlay::Storage) {
            return false;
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

    /// Wheel (and phone swipes, which arrive as wheel events): mobile layouts
    /// scroll 1 line per event across every screen; desktop layouts scroll
    /// `WHEEL_LINES` (3) lines on line-based views (host, fleet table/period,
    /// ports, procs, sensors) and 1 card row on desktop fleet cards. A left
    /// click acts on release where it was pressed; a press that moves is a
    /// drag, which scrolls like a swipe (finger up = down).
    pub(super) fn on_mouse(&mut self, m: Mouse) -> bool {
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
                    self.hosts_select_step(if up { -1 } else { 1 });
                    return true;
                }
                if self.overlay == Overlay::Help {
                    self.help_step(up);
                    return true;
                }
                let dir = if up { Nav::Up } else { Nav::Down };
                let steps = self.wheel_lines();
                if self.fleet_keys() {
                    let card_rows = self.fleet.as_ref().is_some_and(|f| !f.period_on && !f.table_on && !f.grid.line_mode);
                    let n = if card_rows { 1 } else { steps };
                    let mut moved = false;
                    for _ in 0..n {
                        moved |= self.nav(dir, false);
                    }
                    return moved;
                }
                let on_procs = self.overlay == Overlay::None
                    && self.view == View::Host
                    && matches!(self.hits.at(m.x, m.y), Some(Act::Procs | Act::ProcRow(_) | Act::ProcGroup(_)));
                let mut moved = false;
                for _ in 0..steps {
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

    /// Drag scrolling: desktop fleet cards by card rows; mobile fleet cards,
    /// fleet table/period, host page, and process list by lines.
    pub(super) fn drag_by(&mut self, d: isize, p: &mut Press) -> bool {
        if matches!(self.overlay, Overlay::Help | Overlay::Storage) {
            return false;
        }
        if self.fleet_keys() {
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
    pub(in crate::tui) fn act(&mut self, a: Act) -> bool {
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
                    self.maybe_fetch_top_procs();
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
            Act::Alert(idx) => self.select_alert(idx),
            Act::AlertNext => self.cycle_alert(),
            Act::AlertDismiss => self.dismiss_alert(),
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
    pub(in crate::tui) fn fleet_sub(&self) -> fleet::Sub {
        if self.view == View::Fleet && self.fleet.as_ref().is_some_and(|f| f.period_on) { fleet::Sub::Period } else { fleet::Sub::Cards }
    }

    /// Show or leave the fleet view; its connections are open only while
    /// it is shown.
    pub(in crate::tui) fn toggle_fleet(&mut self) {
        self.hover = None;
        if self.view == View::Fleet {
            self.sync_machine_online_from_fleet();
            self.view = View::Host;
            if let Some(f) = self.fleet.as_mut() {
                f.close();
            }
            self.settle_until_ns = 0;
            return;
        }
        if !cfg!(feature = "net") {
            self.set_status(format_args!("fleet view: {}", crate::features::NO_NET));
            return;
        }
        let copies = (cfg!(feature = "collector") && self.cfg.collector.on()).then(|| self.cfg.collector_dir());
        let first_open = self.fleet.is_none();
        let f = self.fleet.get_or_insert_with(|| Box::new(fleet::Fleet::new(&self.hosts)));
        f.copies = copies;
        f.wake = self.wake.as_ref().and_then(|w| w.try_clone().ok());
        f.sync_known_online(&self.machine_online);
        f.open();
        self.view = View::Fleet;
        if first_open || !f.settled() {
            self.settle_until_ns = sys::mono_ns() + super::app::FLEET_SETTLE_NS;
        }
    }

    pub(in crate::tui) fn switch_host(&mut self, idx: usize) {
        self.cancel_storage();
        self.host_i = idx;
        self.want_connect = true;
        self.hover = None;
        self.clear_notice();
        self.pv.cancel_prompt();
    }

    pub(super) fn next_host(&mut self) {
        let n = self.hosts.len();
        if n >= 2 {
            // Skip manually disconnected hosts and expected-offline multi-boot
            // standby siblings when cycling via Tab, unless no other host is
            // available.
            for step in 1..n {
                let idx = (self.host_i + step) % n;
                if idx == 0 || (!self.hosts[idx].disconnected && self.standby_sibling(idx).is_none()) {
                    self.switch_host(idx);
                    return;
                }
            }
        }
    }

    pub(super) fn prev_host(&mut self) {
        let n = self.hosts.len();
        if n >= 2 {
            for step in 1..n {
                let idx = (self.host_i + n - step) % n;
                if idx == 0 || (!self.hosts[idx].disconnected && self.standby_sibling(idx).is_none()) {
                    self.switch_host(idx);
                    return;
                }
            }
        }
    }
}

//! The main loop, `--dump` and `main`.

use super::conn::Drained;
use super::*;

/// `--dump WxH`: None when it is not two numbers or larger than a terminal
/// (over 900 columns or 1000 rows).
pub fn dump_size(spec: &str) -> Option<(usize, usize)> {
    let (w, h) = spec.split_once('x')?;
    let (w, h): (usize, usize) = (w.parse().ok()?, h.parse().ok()?);
    if w > term::MAX_COLS || h > term::MAX_ROWS {
        return None;
    }
    Some((w, h))
}

fn pfd(fd: crate::sys::RawFd) -> crate::sys::PollFd {
    crate::sys::pollfd(fd, crate::sys::POLLIN)
}

impl App<'_> {
    fn run(&mut self) -> io::Result<()> {
        let mut t = term::Term::default();
        t.mouse = self.mouse;
        // a first guess at light or dark until the terminal answers
        if let Some(light) = std::env::var("COLORFGBG").ok().and_then(|v| btheme::colorfgbg_light(&v)) {
            self.st.look.set_light(light);
        }
        if self.st.look.is_auto()
            && let Some(light) = os_light()
        {
            self.st.os_scheme = true;
            self.st.look.set_light(light);
        }
        t.enter();
        self.st.tty = true;
        term::set_active(Some(&t));
        let r = self.run_loop(&t);
        term::set_active(None);
        t.leave();
        r
    }

    fn hold_until(held: &mut u64, at: u64) {
        *held = if *held == 0 { at.max(1) } else { at.max(1).min(*held) };
    }

    /// Decide whether a redraw after handled input can be paced to `held_ns`
    /// or must draw immediately (`true`). Single isolated scroll events after
    /// at least `SCROLL_NS` always return `true` (0 ms added latency);
    /// consecutive rapid scroll bursts within `SCROLL_NS` coalesce onto the
    /// next tick.
    fn pace_input_redraw(pace: input::InputPace, now: u64, last_draw_ns: u64, held_ns: &mut u64) -> bool {
        match pace {
            input::InputPace::Hover if now < last_draw_ns.saturating_add(HOVER_NS) => {
                Self::hold_until(held_ns, last_draw_ns.saturating_add(HOVER_NS));
                false
            }
            input::InputPace::Scroll if now < last_draw_ns.saturating_add(SCROLL_NS) => {
                Self::hold_until(held_ns, last_draw_ns.saturating_add(SCROLL_NS));
                false
            }
            _ => true,
        }
    }

    fn poll_theme_and_resize(
        &mut self,
        t: &term::Term,
        stdout: &mut io::Stdout,
        next_btop_poll_ns: &mut u64,
        next_bg_query_ns: &mut u64,
        resize: &mut Option<((usize, usize), u64, u64)>,
    ) -> bool {
        let mut dirty = false;
        // follow_btop: a theme switch (Omarchy's) or an edit to btop.conf
        if sys::mono_ns() >= *next_btop_poll_ns {
            *next_btop_poll_ns = sys::mono_ns() + BTOP_POLL_NS;
            if self.st.look.poll_btop() {
                self.st.sync_btop_opts();
                dirty = true;
            }
        }
        // auto theme: ask a terminal that answered before again now and
        // then, since not every one reports a change by itself
        if sys::mono_ns() >= *next_bg_query_ns {
            *next_bg_query_ns = sys::mono_ns() + BG_QUERY_NS;
            if self.st.look.is_auto() && (self.st.bg_known || self.st.scheme_reports) {
                let _ = stdout.write_all(term::BG_QUERY.as_bytes());
                let _ = stdout.flush();
            }
            if self.st.look.is_auto()
                && self.st.os_scheme
                && !self.st.bg_known
                && let Some(light) = os_light()
            {
                dirty |= self.st.look.set_light(light);
            }
        }
        let (w, h) = t.size();
        if (w, h) == (self.scr.w, self.scr.h) {
            *resize = None;
        } else if self.scr.w != 0 && resize.is_none_or(|(size, ..)| size != (w, h)) {
            let now = sys::mono_ns();
            let last = resize.map_or(now + RESIZE_MAX_NS, |r| r.2);
            *resize = Some(((w, h), (now + RESIZE_NS).min(last), last));
        }
        if (w, h) != (self.scr.w, self.scr.h) && resize.is_none_or(|(_, at, _)| sys::mono_ns() >= at) {
            *resize = None;
            self.scr.resize(w, h);
            self.st.hover = None;
            dirty = true;
            if self.st.mode != Mode::Live {
                self.st.z_dirty = true;
            }
        }
        dirty
    }

    fn compute_poll_timeout(&self, mut timeout: i32, next_local_ns: u64, resize: Option<((usize, usize), u64, u64)>, held_ns: u64) -> i32 {
        if self.st.local.is_some() {
            let now = sys::mono_ns();
            let until = if next_local_ns > now { ((next_local_ns - now) / 1_000_000).min(i32::MAX as u64 - 1) as i32 + 1 } else { 0 };
            timeout = timeout.min(until);
        }
        if self.st.reconnect_at_ns != 0 {
            let now = sys::mono_ns();
            let until = if self.st.reconnect_at_ns > now { ((self.st.reconnect_at_ns - now) / 1_000_000 + 1) as i32 } else { 0 };
            timeout = timeout.min(until);
        }
        if let Some((_, at, _)) = resize {
            timeout = timeout.min((at.saturating_sub(sys::mono_ns()) / 1_000_000) as i32 + 1);
        }
        if held_ns != 0 {
            timeout = timeout.min((held_ns.saturating_sub(sys::mono_ns()) / 1_000_000) as i32 + 1);
        }
        if self.st.settle_until_ns != 0 {
            timeout = timeout.min((self.st.settle_until_ns.saturating_sub(sys::mono_ns()) / 1_000_000) as i32 + 1);
        }
        // a held lone ESC is a typed Escape once no sequence follows:
        // wake for it instead of waiting for the next key
        if self.st.key_pend.len() == 1 {
            let left = (self.st.key_pend_ns + input::ESC_JOIN_NS).saturating_sub(sys::mono_ns());
            timeout = timeout.min((left / 1_000_000) as i32 + 1);
        }
        if self.st.status_until_ns != 0 {
            let left = self.st.status_until_ns.saturating_sub(sys::mono_ns());
            timeout = timeout.min((left / 1_000_000).min(i32::MAX as u64 - 1) as i32 + 1);
        }
        if self.st.pv.p_debounce_ns != 0 {
            let left = self.st.pv.p_debounce_ns.saturating_sub(sys::mono_ns());
            timeout = timeout.min((left / 1_000_000).min(i32::MAX as u64 - 1) as i32 + 1);
        }
        if self.st.build.dev && self.st.build.time.is_some() && self.st.privacy == 0 {
            timeout = timeout.min(1000);
        }
        timeout
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_main_conn(
        &mut self,
        net: i16,
        show_fleet: bool,
        min_ns: u64,
        last_draw_ns: u64,
        fresh: &mut bool,
        fresh_at: &mut u64,
        held_ns: &mut u64,
    ) -> bool {
        if net & (crate::sys::POLLIN | crate::sys::POLLHUP) == 0 {
            return false;
        }
        let Some(cn) = self.st.conn.as_mut() else { return false };
        // timeout/interrupt: nothing new yet, the liveness check decides
        let mut closed = false;
        let mut got = Drained::default();
        match cn.fill(proto::ms(0)) {
            Ok(Fill::Ready) => {
                self.st.last_frame_ns = sys::mono_ns();
                got = self.st.drain_frames();
            }
            Ok(Fill::Eof) | Err(_) => {
                self.st.conn_lost("closed");
                closed = true;
            }
            Ok(Fill::WouldBlock) => {}
        }
        if closed || got.at_once {
            return true;
        }
        if got.frames > 0 && !show_fleet {
            // a live sample: after the rows asked for with it, and
            // inside the limit when that ends, not at the next
            // sample (which would skip a beat)
            *fresh = true;
            *fresh_at = last_draw_ns + min_ns;
            Self::hold_until(held_ns, (sys::mono_ns() + ROWS_NS).max(*fresh_at));
        }
        false
    }

    fn run_loop(&mut self, t: &term::Term) -> io::Result<()> {
        let (wake_r, wake_w) = LocalStream::pair()?;
        wake_r.set_nonblocking(true)?;
        wake_w.set_nonblocking(true)?;
        term::install_signals(wake_w.as_raw_fd());
        self.st.wake = wake_w.try_clone().ok();
        if let Some(f) = self.st.fleet.as_mut() {
            f.wake = wake_w.try_clone().ok();
        }
        self.st.connect_host();
        let mut next_local_ns = 0;
        let mut had_local = false;
        // the first local process/sensors scan waits until Frame 1's
        // instantaneous gauges are flushed on screen
        let mut panels_due = false;
        let mut dirty = true;
        let mut last_draw_ns = 0u64;
        // something to draw that can wait (a live sample inside the
        // update_ms limit, a fleet host's numbers, a moved crosshair): drawn
        // at this time, with whatever else has come by then
        let mut held_ns = 0u64;
        // a live sample whose process and sensor rows may be asked for next
        let mut fresh = false;
        // when it may be drawn if none is asked for
        let mut fresh_at = 0u64;
        // a window being resized: the size last seen, when it is taken, and
        // by when at the latest
        let mut resize: Option<((usize, usize), u64, u64)> = None;
        let mut last_age_s = 0;
        let mut last_dev_bar: Option<String> = None;
        let mut stdout = io::stdout();
        let mut kb = [0u8; input::READ_MAX];
        let mut in_buf: Vec<u8> = Vec::with_capacity(input::READ_MAX);
        let mut pfds: Vec<crate::sys::PollFd> = Vec::with_capacity(3 + fleet::MAX_HOSTS);
        let mut next_bg_query_ns = sys::mono_ns() + BG_QUERY_NS;
        let mut next_btop_poll_ns = sys::mono_ns() + BTOP_POLL_NS;
        while !self.st.quit && !term::QUIT.load(Ordering::Relaxed) {
            dirty |= self.poll_theme_and_resize(t, &mut stdout, &mut next_btop_poll_ns, &mut next_bg_query_ns, &mut resize);
            // after the history fill-in: its answer is the next result frame
            if self.st.mode != Mode::Live
                && self.st.prefill.is_none()
                && (self.st.z_dirty || (self.st.conn.is_some() && sys::mono_ns().saturating_sub(self.st.z_last_ns) > 30_000_000_000))
            {
                self.st.refresh_zoom(self.scr.w);
            }
            self.st.maybe_fetch_top_procs();
            if self.st.expire_notice(sys::mono_ns()) {
                dirty = true;
            }
            if !self.st.have_data && self.st.conn.is_some() && !self.st.slow_painted && sys::mono_ns().saturating_sub(self.st.connect_ns) > 10_000_000_000 {
                self.st.slow_painted = true; // "still waiting for data from …"
                dirty = true;
            }
            let now_s = sys::now();
            if now_s != last_age_s {
                last_age_s = now_s;
                // a clock on screen ticks: with the next sample, or by
                // itself when none comes
                if self.st.view == View::Fleet {
                    Self::hold_until(&mut held_ns, last_draw_ns + TICK_NS);
                } else if self.st.cached_at != 0 {
                    dirty = true; // "cached Ns ago"
                } else if self.st.build.dev && self.st.build.time.is_some() && self.st.privacy == 0 {
                    let cur = self.st.build.bar_for(self.scr.w.saturating_sub(6));
                    if cur != last_dev_bar {
                        last_dev_bar = cur;
                        Self::hold_until(&mut held_ns, last_draw_ns + TICK_NS);
                    }
                }
            }
            if term::REDRAW_ALL.swap(false, Ordering::Relaxed) {
                // back from ^Z: the terminal was in another state meanwhile
                self.scr.invalidate();
                dirty = true;
            }
            // If an async local connect already finished while sizing the
            // screen, send INFO+SUBSCRIBE (or start local sampling and paint
            // Frame 1 immediately) before entering poll().
            if self.st.finish_connect() {
                dirty = true;
            }
            // local sampling just started (no daemon): Frame 1 renders
            // instantaneous gauges from `start_local()` immediately, then
            // refreshes procs/sensors; the first rate/delta tick follows
            // after `FIRST_LOCAL_NS`.
            if self.st.local.is_some() != had_local {
                had_local = self.st.local.is_some();
                panels_due = had_local;
                if had_local {
                    next_local_ns = sys::mono_ns() + FIRST_LOCAL_NS;
                    dirty = true;
                }
            }
            if self.st.poll_storage() {
                dirty = true;
            }
            if dirty && resize.is_none() {
                // While settling on a brand-new connection before INFO or live
                // data has arrived, a draw would only paint a throwaway
                // placeholder and cannot trigger panel/alert requests (empty info).
                if !self.st.waiting_initial() {
                    self.st.draw(&mut self.scr);
                    // drawn either way: the drawing decides what is asked for below
                    if !self.st.settling() {
                        self.bytes_out += self.scr.flush(&mut stdout) as u64;
                        self.frames += 1;
                        last_draw_ns = sys::mono_ns();
                        held_ns = 0;
                    }
                }
                dirty = false;
                if std::mem::take(&mut panels_due) {
                    self.st.local_panels();
                    dirty = true;
                    continue; // and draw them at once
                }
            }
            if self.st.poll_storage() {
                dirty = true;
            }
            // ask for what the frame just drawn shows (the drawing decides
            // which boxes are on screen) before waiting: right after connecting
            // the daemon's cached process scan and sensors then arrive at
            // once instead of after the next live sample, up to a second later
            // the ports view, or the process detail card's ports line
            if self.st.want_ports() {
                let had = self.st.ports.data.is_some();
                self.st.ports_tick();
                // read here (no daemon): drawn at once
                if self.st.local.is_some() && self.st.ports.data.is_some() && !had {
                    dirty = true;
                }
            }
            if self.st.view == View::Host {
                self.st.maybe_refresh_info();
            }
            if self.st.view == View::Host
                && let Some(cn) = self.st.conn.as_mut()
            {
                let eff_s =
                    if self.st.look.opts().update_ms > 0 { self.st.interval_s.max((self.st.look.opts().update_ms / 1000).max(1)) } else { self.st.interval_s };
                let asked = (self.st.pv.p_req_ns, self.st.pv.s_req_ns);
                self.st.pv.maybe_request(cn, &self.st.info, eff_s);
                // the sample waits a moment for the rows just asked for, so
                // both show in one frame
                fresh &= asked == (self.st.pv.p_req_ns, self.st.pv.s_req_ns);
            }
            if std::mem::take(&mut fresh) && held_ns != 0 {
                held_ns = held_ns.min(fresh_at.max(1));
            }
            // stdin, wake pipe, the main connection (fd -1 when there is
            // none: poll skips it), then the fleet view's connections
            pfds.clear();
            pfds.push(pfd(term::input_fd()));
            pfds.push(pfd(wake_r.as_raw_fd()));
            pfds.push(pfd(self.st.conn.as_ref().map_or(-1, Conn::fd)));
            let mut timeout: i32 = 1000;
            let sub = self.st.fleet_sub();
            if let Some(f) = self.st.fleet.as_mut() {
                f.set_sub(sub);
                f.fds(&mut pfds);
                timeout = timeout.min(f.timeout_ms());
            }
            timeout = self.compute_poll_timeout(timeout, next_local_ns, resize, held_ns);
            crate::sys::poll(&mut pfds, timeout);
            if self.st.expire_notice(sys::mono_ns()) {
                dirty = true;
            }
            if self.st.finish_connect() {
                dirty = true;
            }
            if self.st.poll_storage() {
                dirty = true;
            }
            if self.st.prefill.as_ref().is_some_and(|pf| sys::mono_ns().saturating_sub(pf.at_ns) > self.st.prefill_ns) {
                self.st.timeout_prefill();
                dirty = true;
            }
            if self.st.take_lone_esc() {
                dirty = true;
            }
            if held_ns != 0 && sys::mono_ns() >= held_ns {
                held_ns = 0;
                dirty = true;
            }
            // held back after a switch: show what there is once the wait ends
            if self.st.settle_until_ns != 0 && sys::mono_ns() >= self.st.settle_until_ns {
                dirty = true;
            }
            let rev = |i: usize| pfds[i].revents;
            // the terminal went away (hangup, closed or invalid fd): leave
            // instead of spinning on a poll that returns at once
            if rev(0) & (crate::sys::POLLHUP | crate::sys::POLLERR | crate::sys::POLLNVAL) != 0 && rev(0) & crate::sys::POLLIN == 0 {
                break;
            }
            if rev(0) & crate::sys::POLLIN != 0 {
                let fd = term::input_fd();
                let n = term::read_fd(fd, &mut kb);
                if n < 0 && matches!(io::Error::last_os_error().kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) {
                    continue; // ^Z and back, a resize
                }
                if n <= 0 {
                    break;
                }
                in_buf.clear();
                in_buf.extend_from_slice(&kb[..n as usize]);
                // Drain any further queued stdin bytes in one batch so rapid
                // wheel/arrow bursts apply their net offset in a single frame
                // and a trailing `q` / `Esc` / Ctrl-C acts immediately.
                while in_buf.len() < INPUT_DRAIN_MAX {
                    let mut more = [pfd(fd)];
                    if crate::sys::poll(&mut more, 0) <= 0 || more[0].revents & crate::sys::POLLIN == 0 {
                        break;
                    }
                    let m = term::read_fd(fd, &mut kb);
                    if m <= 0 {
                        break;
                    }
                    in_buf.extend_from_slice(&kb[..m as usize]);
                }
                let pace = if self.st.key_pend.is_empty() && self.st.paste == Paste::None { input::pace_of(&in_buf) } else { input::InputPace::Immediate };
                let mut changed = false;
                for chunk in in_buf.chunks(input::READ_MAX) {
                    changed |= self.st.on_keys(chunk);
                    if self.st.quit {
                        break;
                    }
                }
                if in_buf.capacity() > input::READ_MAX * 4 {
                    in_buf.clear();
                    in_buf.shrink_to(input::READ_MAX);
                }
                if changed && !self.st.quit && Self::pace_input_redraw(pace, sys::mono_ns(), last_draw_ns, &mut held_ns) {
                    dirty = true;
                }
                if std::mem::take(&mut self.st.want_connect) {
                    self.st.connect_host();
                }
            }
            if rev(1) & crate::sys::POLLIN != 0 {
                // a signal; a connection that opened says itself what to draw
                let n = io::Read::read(&mut &wake_r, &mut kb).unwrap_or(0);
                dirty |= kb[..n].iter().any(|&b| b != WAKE);
            }
            if self.st.poll_storage() {
                dirty = true;
            }
            let net = rev(2);
            let show_fleet = self.st.view == View::Fleet;
            let min_ns = self.st.look.opts().update_ms as u64 * 1_000_000;
            if let Some(f) = self.st.fleet.as_mut() {
                let changed = f.handle(&pfds[3..]);
                let ticked = f.tick();
                if changed | ticked {
                    if self.st.overlay == Overlay::Hosts {
                        self.st.hosts_view.invalidate_rows();
                    }
                    if show_fleet {
                        // the hosts' samples arrive one by one: one frame for
                        // those that come close together
                        Self::hold_until(&mut held_ns, (sys::mono_ns() + FLEET_NS).max(last_draw_ns + min_ns));
                    }
                }
            }
            dirty |= self.handle_main_conn(net, show_fleet, min_ns, last_draw_ns, &mut fresh, &mut fresh_at, &mut held_ns);
            // a connection that silently died (network change, sleep) sends
            // nothing: live frames arrive every interval, so give up after 3
            // intervals or 10 s, whichever is longer
            if self.st.conn.is_some() {
                let quiet = (3 * self.st.interval_s as u64 * 1_000_000_000).max(10_000_000_000);
                if sys::mono_ns().saturating_sub(self.st.last_frame_ns) > quiet {
                    self.st.conn_lost("went silent");
                    dirty = true;
                }
            }
            if self.st.reconnect_at_ns != 0 && sys::mono_ns() >= self.st.reconnect_at_ns {
                self.st.reconnect_at_ns = 0;
                self.st.connect_host();
                dirty = true;
            }
            if had_local && self.st.local.is_some() && sys::mono_ns() >= next_local_ns {
                self.st.local_sample(true);
                let step_ns = if self.st.look.opts().update_ms > 0 {
                    self.st.look.opts().update_ms as u64 * 1_000_000
                } else {
                    self.st.interval_s as u64 * 1_000_000_000
                };
                next_local_ns = sys::mono_ns() + step_ns;
                dirty = true;
            }
        }
        Ok(())
    }

    /// Headless: the answers the fleet view shown asks for (the period
    /// view's totals), at most 3 s. True when it asked for any.
    fn gather_fleet_shown(st: &mut State) -> bool {
        let sub = st.fleet_sub();
        let Some(f) = st.fleet.as_mut() else { return false };
        f.gather_sub(sub, 3000);
        true
    }

    /// Headless: the process and sensors boxes on screen ask for their
    /// rows (two answers, for rates), at most 4 s.
    fn gather_panels(st: &mut State) {
        if st.view != View::Host || !(st.pv.wants_live_procs() || st.pv.want_sensors) {
            return;
        }
        if st.local.is_some() {
            let need_procs = st.pv.wants_live_procs() && (!st.pv.have_procs || st.pv.hdr.window == 0.0);
            let need_sensors = st.pv.want_sensors && !st.pv.have_sensors;
            if need_procs || need_sensors {
                st.local_panels();
                if st.pv.wants_live_procs() && st.pv.hdr.window == 0.0 {
                    std::thread::sleep(std::time::Duration::from_nanos(FIRST_LOCAL_NS)); // a second scan: rates
                    st.local_panels();
                }
            }
        } else if let Some(cn) = st.conn.as_mut() {
            st.pv.maybe_request(cn, &st.info, st.interval_s);
            let t_end = sys::mono_ns() + 4_000_000_000;
            loop {
                let pv = &st.pv;
                let waiting = (pv.wants_live_procs() && panels::supports_procs(&st.info) && (!pv.have_procs || pv.hdr.window == 0.0))
                    || (pv.want_sensors && panels::supports_sensors(&st.info) && !pv.have_sensors);
                if !waiting || sys::mono_ns() >= t_end {
                    break;
                }
                let Some(cn) = st.conn.as_mut() else { break };
                match cn.fill(proto::ms(200)) {
                    Ok(Fill::Eof) | Err(_) => break,
                    Ok(_) => {}
                }
                st.drain_frames();
                let Some(cn) = st.conn.as_mut() else { break };
                st.pv.maybe_request(cn, &st.info, st.interval_s); // rates: a second answer
            }
        }
    }

    /// Headless: what the shown ports view or detail card asks for, at most 3 s.
    fn gather_asked(st: &mut State) {
        let t_end = sys::mono_ns() + 3_000_000_000;
        loop {
            st.ports_tick();
            let ports = st.want_ports() && st.ports.data.is_none() && st.ports.err.is_none();
            if !ports || sys::mono_ns() >= t_end {
                break;
            }
            let Some(cn) = st.conn.as_mut() else { break };
            if matches!(cn.fill(proto::ms(200)), Ok(Fill::Eof) | Err(_)) {
                break;
            }
            st.drain_frames();
        }
    }

    /// Headless: the zoomed window's history, at most 3 s.
    fn gather_zoom(st: &mut State, w: usize) {
        if st.mode == Mode::Live {
            return;
        }
        st.refresh_zoom(w);
        let t_end = sys::mono_ns() + 3_000_000_000;
        while st.z_out > 0 && sys::mono_ns() < t_end {
            let Some(cn) = st.conn.as_mut() else { break };
            let gone = matches!(cn.fill(proto::ms(200)), Ok(Fill::Eof) | Err(_));
            st.drain_frames();
            if gone {
                break;
            }
        }
    }

    /// True once `--dump`'s initial gather loop has everything needed to draw.
    pub(super) fn dump_gather_ready(st: &State, n0: u32) -> bool {
        if st.conn.is_none() && st.local.is_none() {
            // auth failed, version mismatch, disconnected, or unreachable: nothing more comes
            return true;
        }
        if st.view == View::Ports {
            // ports view does not render live graphs; `gather_asked` fetches `LISTENING`
            return st.local.is_some() || !st.info.as_str().is_empty();
        }
        if st.local.is_some() {
            return st.live_n.saturating_sub(n0) >= 2;
        }
        // Live daemon connection: `SUBSCRIBE` immediately pushes `DIRECTORY` and the
        // daemon's latest cached rate-bearing `L` frame (`live_n - n0 == 1`). Wait
        // for a second sample only if a brand-new daemon sent a priming frame before
        // its first rate-bearing tick (`cpu` registered in directory but still missing).
        if st.prefill.is_some() || st.info.as_str().is_empty() {
            return false;
        }
        let got = st.live_n.saturating_sub(n0);
        if got >= 2 {
            return true;
        }
        got >= 1 && (!st.dir.has("cpu") || st.dir.get("cpu").is_some())
    }

    /// Render one frame as text (tests and screenshots).
    fn dump(&mut self, spec: &str, ansi: bool, keys: Option<&[u8]>, scroll: usize) -> io::Result<()> {
        let (w, h) = dump_size(spec).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("bad --dump size '{spec}' (want WxH)")))?;
        self.scr.resize(w, h);
        let st = &mut self.st;
        if st.view == View::Fleet {
            // one live frame from every host, at most 3 s, then the period
            // view if shown, at most 3 s more
            let sub = st.fleet_sub();
            if let Some(f) = st.fleet.as_mut() {
                f.gather(3000);
                if sub != fleet::Sub::Cards {
                    f.gather_sub(sub, 3000);
                }
            }
        } else {
            let n0 = st.live_n;
            st.connect_host();
            // gather until ready, at most 2.5 s
            let until = sys::mono_ns() + 2_500_000_000;
            while sys::mono_ns() < until && !Self::dump_gather_ready(st, n0) {
                if st.local.is_some() {
                    if st.live_n.saturating_sub(n0) == 0 {
                        st.local_sample(false);
                        // Draw once before the short rate window so visible process
                        // and sensor panels prime during the same 100 ms wait.
                        st.draw(&mut self.scr);
                        st.local_panels();
                        std::thread::sleep(std::time::Duration::from_nanos(FIRST_LOCAL_NS));
                    } else {
                        st.local_sample(true);
                    }
                } else if let Some(cn) = st.conn.as_mut() {
                    let gone = matches!(cn.fill(proto::ms(200)), Ok(Fill::Eof) | Err(_));
                    st.drain_frames();
                    if gone {
                        break;
                    }
                } else {
                    // auth failed or no connection: nothing more comes
                    break;
                }
            }
        }
        Self::gather_zoom(st, w);
        st.draw(&mut self.scr);
        // the fleet's table and period view ask once
        // they are shown
        if st.view == View::Fleet && Self::gather_fleet_shown(st) {
            st.draw(&mut self.scr);
        }
        // --scroll N: card rows (fleet) or page rows (host view) scrolled
        if scroll > 0 {
            if st.view == View::Fleet {
                if let Some(f) = st.fleet.as_mut() {
                    f.scroll = scroll;
                }
            } else {
                st.vscroll = scroll;
            }
            st.draw(&mut self.scr);
        }
        // --keys: keys pressed before the screenshot (o, sort keys, arrows,
        // mouse reports such as "\e[<65;10;5M" for a wheel step down), on
        // the process rows (Enter opens one's detail card)
        if let Some(ks) = keys {
            // the process rows' order comes with a frame drawn
            Self::gather_panels(st);
            st.draw(&mut self.scr);
            let mut i = 0;
            while i < ks.len() {
                // a ports list shown (at first or after a key): its rows
                // before keys that scroll it
                if st.want_ports() && st.ports.data.is_none() && st.ports.err.is_none() {
                    Self::gather_asked(st);
                    st.draw(&mut self.scr);
                }
                let n = input::parse_key(&ks[i..]).1.max(1).min(ks.len() - i);
                st.on_keys(&ks[i..i + n]);
                if std::mem::take(&mut st.want_connect) {
                    st.connect_host();
                }
                st.wait_storage(6000);
                st.draw(&mut self.scr);
                i += n;
            }
            // a key that changed the zoomed window
            if st.z_dirty {
                Self::gather_zoom(st, w);
            }
            // a key that showed another fleet view (e, v, a, j): its answers
            if st.view == View::Fleet && Self::gather_fleet_shown(st) {
                st.draw(&mut self.scr);
            }
        }
        // the ports view, or a process detail card's ports
        if st.want_ports() {
            Self::gather_asked(st);
            st.draw(&mut self.scr);
        }
        // any async storage load/apply completes before the final dump frame
        st.wait_storage(6000);
        // the process and sensors boxes ask once they are on screen
        Self::gather_panels(st);
        st.draw(&mut self.scr);
        let mut out = io::BufWriter::new(io::stdout().lock());
        let mut line: Vec<u8> = Vec::with_capacity(w * 64);
        for y in 0..h {
            line.clear();
            let mut cur: Option<Style> = None;
            for c in &self.scr.back[y * w..(y + 1) * w] {
                if c.ch == term::WIDE_TAIL {
                    continue;
                }
                if ansi && cur != Some(c.st) {
                    Screen::sgr(&mut line, c.st);
                    cur = Some(c.st);
                }
                let mut tmp = [0u8; 4];
                line.extend_from_slice(c.ch.encode_utf8(&mut tmp).as_bytes());
            }
            if ansi {
                line.extend_from_slice(b"\x1b[0m");
            } else {
                while line.last() == Some(&b' ') {
                    line.pop();
                }
            }
            out.write_all(&line)?;
            out.write_all(b"\n")?;
        }
        writeln!(out, "----")?;
        out.flush()
    }
}

/// macOS's appearance (light or dark) when bedside runs on this Mac, not
/// over SSH: `defaults` prints "Dark" in dark mode and fails in light mode.
fn os_light() -> Option<bool> {
    if !cfg!(target_os = "macos") || std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return None;
    }
    os_dark().map(|dark| !dark)
}

/// What `defaults read -g AppleInterfaceStyle` reads, read in process:
/// running `defaults` (asked every 5 s while the terminal does not report
/// its colours) cost about 10 ms of CPU a time.
#[cfg(target_os = "macos")]
pub(super) fn os_dark() -> Option<bool> {
    use crate::collect::darwin as d;
    let key = d::cfstr("AppleInterfaceStyle");
    // SAFETY: key is a CFString and the domain constants are CoreFoundation's;
    // the result follows the Create rule (owned by Cf).
    let v =
        d::Cf::new(unsafe { d::CFPreferencesCopyValue(key.ptr(), d::kCFPreferencesAnyApplication, d::kCFPreferencesCurrentUser, d::kCFPreferencesAnyHost) });
    Some(v.is_some_and(|v| d::to_string(v.ptr()).trim().eq_ignore_ascii_case("dark")))
}

#[cfg(not(target_os = "macos"))]
pub(super) fn os_dark() -> Option<bool> {
    None
}

/// Local sampling (no daemon): the first sample after the one that primes
/// the rate counters, soon, so the first frame with numbers is not a whole
/// interval away.
const FIRST_LOCAL_NS: u64 = 100_000_000;

/// A window being resized is drawn once its size has stood still this long,
/// or at the latest `RESIZE_MAX_NS` after the first change.
const RESIZE_NS: u64 = 40_000_000;
const RESIZE_MAX_NS: u64 = 200_000_000;

/// A moving crosshair is drawn at most every 33 ms.
const HOVER_NS: u64 = 33_000_000;

/// Rapid scroll/navigation bursts are paced to at most 60 Hz (16 ms);
/// single isolated keypresses draw immediately with zero added latency.
const SCROLL_NS: u64 = 16_000_000;

/// Upper bound on queued stdin bytes drained in one event-loop turn before
/// rendering (keeps giant pastes bounded while coalescing scroll storms).
const INPUT_DRAIN_MAX: usize = 64 * 1024;

/// The fleet's samples that arrive within this time share a frame.
const FLEET_NS: u64 = 150_000_000;

/// How long a live sample waits for the process and sensor rows asked for
/// with it.
const ROWS_NS: u64 = 100_000_000;

/// A clock on screen moves on by itself when no frame was drawn this long.
const TICK_NS: u64 = 1_100_000_000;

/// How often the auto theme re-asks the terminal for its colour scheme.
const BG_QUERY_NS: u64 = 5_000_000_000;

/// How often `follow_btop` looks at btop's config and theme for changes.
const BTOP_POLL_NS: u64 = 2_000_000_000;

/// Zoom levels `--zoom` accepts (0 = live .. 6 = 1 year).
pub const ZOOM_LEVELS: usize = Mode::ALL.len();

/// Cap glibc's per-thread malloc arenas at TUI startup (unless the user already
/// configured `MALLOC_ARENA_MAX`) so I/O-bound opener/copy/storage workers
/// share a single non-main arena instead of pinning one 2 MiB THP arena per
/// worker thread for the lifetime of the TUI process.
fn limit_tui_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if std::env::var_os("MALLOC_ARENA_MAX").is_none() {
        const M_ARENA_MAX: libc::c_int = -8;
        unsafe extern "C" {
            fn mallopt(param: libc::c_int, value: libc::c_int) -> libc::c_int;
        }
        // SAFETY: M_ARENA_MAX (-8) is a documented glibc mallopt parameter;
        // called once at TUI process entry before spawning TUI worker threads.
        unsafe {
            mallopt(M_ARENA_MAX, 2);
        }
    }
}

pub fn main(cfg: &Config, host: Option<&str>, dump: Option<Dump>, opts: Opts) -> io::Result<()> {
    limit_tui_malloc_arenas();
    term::set_truecolor(dump.as_ref().is_some_and(|d| d.ansi) || term::detect_truecolor());
    term::set_no_color(term::detect_no_color());
    let mut st = State::new(cfg);
    let (btop_opts, btop_text) = btheme::opts_from_entries(&cfg.btop_entries);
    st.look.apply_config(btop_opts, btop_text, &cfg.theme_entries);
    if dump.is_none() && !cfg.config_path.as_os_str().is_empty() {
        st.persist_cfg = Some(cfg.config_path.clone());
    }
    // from the resolved options: btop.conf's when following it
    st.sync_btop_opts();
    st.privacy = opts.privacy.min(2);
    st.hosts.push(Host::new("local", &cfg.socket));
    // a hosts entry for this machine (its tailnet address) would be a second
    // tab of the same host: the local socket already is it
    let mut self_name = None;
    let local_v4 = if cfg.hosts.is_empty() { Vec::new() } else { sys::ipv4_addrs() };
    for h in &cfg.hosts {
        let host_part = h.addr.rfind(':').map_or(h.addr.as_str(), |i| &h.addr[..i]);
        let is_local = host_part == "localhost" || host_part.starts_with("127.") || local_v4.iter().any(|(_, a)| a == host_part);
        if is_local {
            self_name = Some(h.name.as_str());
            continue;
        }
        st.hosts.push(h.clone());
    }
    if let Some(h) = host
        && self_name != Some(h)
    {
        match st.hosts.iter().position(|x| x.name == h) {
            Some(i) => st.host_i = i,
            None => {
                st.hosts.push(Host::new(h, h));
                st.host_i = st.hosts.len() - 1;
            }
        }
    }
    if opts.fleet {
        st.toggle_fleet();
    }
    st.mode = Mode::ALL[usize::from(opts.zoom).min(Mode::ALL.len() - 1)];
    if let Some(at) = opts.at {
        st.show_at(at, true);
    }
    let mut app = App { scr: Screen::default(), st, frames: 0, bytes_out: 0, mouse: cfg.mouse && !opts.no_mouse };
    if let Some(d) = dump {
        if d.ports && app.st.view == View::Host {
            app.st.view = View::Ports;
        }
        return app.dump(&d.spec, d.ansi, d.keys.as_deref(), d.scroll);
    }
    let t0 = sys::mono_ns();
    app.run()?;
    if sys::getenv("BEDSIDE_STATS").is_some() {
        let (cpu_us, rss_kib) = crate::sys::rusage();
        let wall_s = (sys::mono_ns() - t0) as f64 / 1e9;
        eprintln!(
            "tui: {wall_s:.1}s wall, {} ms CPU ({:.3}% of a core), max RSS {rss_kib} KiB, {} frames, {} bytes out",
            cpu_us / 1000,
            cpu_us as f64 / 1e4 / wall_s,
            app.frames,
            app.bytes_out
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pace_input_redraw_keeps_isolated_scroll_and_actions_immediate() {
        let last = 1_000_000_000u64;
        let mut held = 0u64;

        // First isolated scroll well after last draw: immediate (0 ms delay).
        assert!(App::pace_input_redraw(input::InputPace::Scroll, last + SCROLL_NS, last, &mut held));
        assert_eq!(held, 0);

        // Consecutive rapid scroll within 16 ms: coalesced onto last + SCROLL_NS.
        assert!(!App::pace_input_redraw(input::InputPace::Scroll, last + 2_000_000, last, &mut held));
        assert_eq!(held, last + SCROLL_NS);

        // Action key (q / Esc / Ctrl-C / Enter) 1 ms after draw: always immediate.
        assert!(App::pace_input_redraw(input::InputPace::Immediate, last + 1_000_000, last, &mut held));

        // Pure hover within 33 ms: paced to last + HOVER_NS (and does not push back an earlier scroll deadline).
        let mut held_h = 0u64;
        assert!(!App::pace_input_redraw(input::InputPace::Hover, last + 5_000_000, last, &mut held_h));
        assert_eq!(held_h, last + HOVER_NS);
        // Hover arriving while a 16 ms scroll is already scheduled keeps the sooner 16 ms deadline.
        assert!(!App::pace_input_redraw(input::InputPace::Hover, last + 5_000_000, last, &mut held));
        assert_eq!(held, last + SCROLL_NS);
    }
}

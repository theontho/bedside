//! TUI ports view (`b`): what listens on the host, one row per socket and
//! process (protocol, address, port, pid, program and command line), from
//! the daemon's `t` request every 5 s (or read here while no daemon runs).
//! `o` and `n` sort by port or program (again: reverse), `/` filters as
//! you type. The process detail card of the host view lists the selected
//! process's ports from the same answers.
//!
//! Privacy: at 1 and above programs show as the process box shows them
//! ("process 3" for one in a home directory), command lines are left out
//! and addresses other than the wildcard and loopback ones are "addr N";
//! at 2 every program is "process N".
use super::anon::Kind;
use super::btop::Ctx;
use super::term::{Color, Screen, Style};
use super::{Nav, more_tag, sf, ulen};
use crate::proto::Conn;
use crate::proto::listening::{Listener, Listening, Proto};
use crate::sys;
use std::borrow::Cow;
use std::fmt::Write as _;
use std::net::IpAddr;

/// How often the list is asked for while it is shown.
const EVERY_NS: u64 = 5_000_000_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Port,
    Program,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct WidthsKey {
    data_gen: u64,
    data_ptr: usize,
    data_len: usize,
    data_time: i64,
    privacy: u8,
    anon_ptr: usize,
}

#[derive(Clone, PartialEq, Eq)]
struct RowsKey {
    widths: WidthsKey,
    sort: Sort,
    rev: bool,
    filter: String,
}

#[derive(Default)]
struct PortsCache {
    widths_key: Option<WidthsKey>,
    addr_max: usize,
    prog_max: usize,
    rows_key: Option<RowsKey>,
    indices: Vec<usize>,
    #[cfg(test)]
    row_builds: usize,
    #[cfg(test)]
    width_builds: usize,
}

#[derive(Default)]
pub struct View {
    pub last_req_ns: u64,
    /// the last answer (None: none yet)
    pub data: Option<Listening>,
    /// monotonic generation bumped on every `set_data` / `reset`
    data_gen: u64,
    /// cached filtered/sorted row indices and column widths
    cache: PortsCache,
    /// the daemon could not list them (an `E` answer to `t`)
    pub err: Option<String>,
    pub scroll: super::ListScroll,
    pub sort: Sort,
    pub rev: bool,
    /// the filter typed (`/`), and whether it is being typed
    pub filter: String,
    pub filter_edit: bool,
    typed: super::fmt::Typed,
    /// a `t` was sent and not answered yet
    pub pending: bool,
}

/// An address as shown: the wildcard and loopback ones as they are, any
/// other as "addr N" at privacy 1 and above (it can name the host).
pub fn addr_shown<'a>(cx: &Ctx, a: &IpAddr, text: &'a str) -> Cow<'a, str> {
    if cx.privacy == 0 || a.is_unspecified() || a.is_loopback() { Cow::Borrowed(text) } else { Cow::Owned(cx.anon.label(Kind::Addr, text)) }
}

/// A program as shown (`cx.program`), "-" when the process is not known.
fn program<'a>(cx: &Ctx, r: &'a Listener) -> Cow<'a, str> {
    if r.name.is_empty() { Cow::Borrowed("-") } else { cx.program(&r.name, r.args.as_deref().unwrap_or("")) }
}

/// "tcp :80 :5000 127.0.0.1:631 · udp :5353": the ports `pid` listens on
/// (wildcard addresses as the port alone), each once; "" for none.
pub fn ports_of(cx: &Ctx, l: &Listening, pid: u32) -> String {
    let mut out = String::new();
    for proto in [Proto::Tcp, Proto::Udp] {
        let mut seen: Vec<String> = Vec::new();
        for r in l.listeners.iter().filter(|r| r.pid == Some(pid) && r.proto == proto) {
            let a = r.addr.to_string();
            let item = if r.addr.is_unspecified() {
                format!(":{}", r.port)
            } else {
                let shown = addr_shown(cx, &r.addr, &a);
                if r.addr.is_ipv6() { format!("[{shown}]:{}", r.port) } else { format!("{shown}:{}", r.port) }
            };
            if !seen.contains(&item) {
                seen.push(item);
            }
        }
        if seen.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(" · ");
        }
        out.push_str(proto.name());
        for s in seen {
            out.push(' ');
            out.push_str(&s);
        }
    }
    out
}

impl View {
    /// Ask for the list at most every 5 s (and at once the first time).
    pub fn maybe_request(&mut self, cn: &mut Conn) {
        let now = sys::mono_ns();
        if self.last_req_ns != 0 && now.saturating_sub(self.last_req_ns) < EVERY_NS {
            return;
        }
        self.last_req_ns = now;
        let mut b = Vec::with_capacity(8);
        crate::proto::listening::request_frame(&mut b, &[] as &[&str]);
        if cn.send(&b).is_ok() {
            self.pending = true;
        }
    }

    /// Replace the stored listening snapshot and invalidate derived caches.
    pub fn set_data(&mut self, l: Option<Listening>) {
        self.data = l;
        self.data_gen = self.data_gen.wrapping_add(1);
        self.cache.widths_key = None;
        self.cache.rows_key = None;
        self.cache.indices.clear();
    }

    /// No daemon: read the sockets here, at most every 5 s.
    pub fn maybe_collect(&mut self, col: &mut Option<crate::listening::Collector>) {
        let now = sys::mono_ns();
        if self.last_req_ns != 0 && now.saturating_sub(self.last_req_ns) < EVERY_NS {
            return;
        }
        self.last_req_ns = now;
        match col.get_or_insert_with(crate::listening::Collector::new).collect_with(true, &[]) {
            Ok(l) => {
                self.set_data(Some(l));
                self.err = None;
            }
            Err(e) => self.fail(e),
        }
    }

    /// A refresh failed: the error shows instead of the sockets of before.
    fn fail(&mut self, e: String) {
        self.set_data(None);
        self.err = Some(e);
    }

    /// A `T` answer.
    pub fn on_ports(&mut self, payload: &[u8]) {
        self.pending = false;
        match crate::proto::listening::parse(payload) {
            Ok(l) => {
                self.set_data(Some(l));
                self.err = None;
            }
            Err(_) => self.fail("the answer did not parse".into()),
        }
    }

    /// An `E` answer to the `t` sent (an older daemon, or no socket table).
    pub fn on_error(&mut self, payload: &[u8]) {
        self.pending = false;
        self.fail(String::from_utf8_lossy(payload).into_owned());
    }

    /// Forget the list (host switch).
    pub fn reset(&mut self) {
        let next_gen = self.data_gen.wrapping_add(1);
        *self = View { sort: self.sort, rev: self.rev, data_gen: next_gen, ..View::default() };
    }

    /// Keys of the view: `o` `n` sort (again: reverse), `/` starts the
    /// filter; while it is typed, every key goes to it.
    pub fn on_key(&mut self, k: u8) -> bool {
        if self.filter_edit {
            match k {
                b'\r' | b'\n' => self.filter_edit = false,
                8 | 127 => {
                    self.filter.pop();
                }
                0x1b => {
                    self.filter.clear();
                    self.filter_edit = false;
                }
                // a full filter takes no more (nor runs them as shortcuts)
                32.. => match self.typed.push(k) {
                    Some(c) if self.filter.len() < 64 => self.filter.push(c),
                    _ => return true,
                },
                _ => return false,
            }
            self.scroll = super::ListScroll::default();
            return true;
        }
        let s = match k {
            b'o' => Sort::Port,
            b'n' => Sort::Program,
            b'/' => {
                self.filter_edit = true;
                return true;
            }
            _ => return false,
        };
        if self.sort == s {
            self.rev = !self.rev;
        } else {
            self.sort = s;
            self.rev = false;
        }
        true
    }

    /// Esc: stop typing the filter or clear it; false when there is none.
    pub fn on_esc(&mut self) -> bool {
        if self.filter_edit || !self.filter.is_empty() {
            self.filter.clear();
            self.filter_edit = false;
            self.scroll = super::ListScroll::default();
            return true;
        }
        false
    }

    pub fn nav(&mut self, n: Nav) -> bool {
        self.scroll.nav(n)
    }

    /// Ensure cached column widths and filtered/sorted row indices are up to date
    /// for `(l, cx.privacy, self.sort, self.rev, self.filter)`.
    fn ensure_cache(cache: &mut PortsCache, l: &Listening, data_gen: u64, sort: Sort, rev: bool, filter: &str, cx: &Ctx) {
        let wkey = WidthsKey {
            data_gen,
            data_ptr: l.listeners.as_ptr() as usize,
            data_len: l.listeners.len(),
            data_time: l.time,
            privacy: cx.privacy,
            anon_ptr: std::ptr::from_ref(cx.anon) as usize,
        };
        if cache.widths_key != Some(wkey) {
            let (mut addr_max, mut prog_max) = (0usize, 0usize);
            for r in &l.listeners {
                let a = sf!(48, "{}", r.addr);
                addr_max = addr_max.max(ulen(&addr_shown(cx, &r.addr, &a)));
                prog_max = prog_max.max(ulen(&program(cx, r)));
            }
            cache.addr_max = if l.listeners.is_empty() { 7 } else { addr_max.clamp(7, 25) };
            cache.prog_max = if l.listeners.is_empty() { 7 } else { prog_max.clamp(7, 20) };
            cache.widths_key = Some(wkey);
            #[cfg(test)]
            {
                cache.width_builds += 1;
            }
        }
        if let Some(prev) = cache.rows_key.as_mut()
            && prev.widths == wkey
            && prev.sort == sort
            && prev.filter == filter
        {
            if prev.rev != rev {
                cache.indices.reverse();
                prev.rev = rev;
            }
            return;
        }
        cache.indices.clear();
        if filter.is_empty() {
            cache.indices.extend(0..l.listeners.len());
        } else {
            let needle = filter.to_lowercase();
            let needle_ascii = needle.is_ascii();
            let mut hay = String::with_capacity(128);
            for (i, r) in l.listeners.iter().enumerate() {
                hay.clear();
                let a = sf!(48, "{}", r.addr);
                let _ = write!(hay, "{} {} {} ", r.proto.name(), addr_shown(cx, &r.addr, &a), r.port);
                if let Some(p) = r.pid {
                    let _ = write!(hay, "{p}");
                }
                let _ = write!(hay, " {} {}", program(cx, r), if cx.privacy == 0 { r.args.as_deref().unwrap_or("") } else { "" });
                let matched = if needle_ascii && hay.is_ascii() {
                    hay.make_ascii_lowercase();
                    hay.contains(&needle)
                } else {
                    hay.to_lowercase().contains(&needle)
                };
                if matched {
                    cache.indices.push(i);
                }
            }
        }
        match sort {
            Sort::Port => cache.indices.sort_by_key(|&i| {
                let r = &l.listeners[i];
                (r.port, r.proto, r.addr, r.pid)
            }),
            Sort::Program => cache.indices.sort_by_cached_key(|&i| {
                let r = &l.listeners[i];
                let mut p = program(cx, r).into_owned();
                if p.is_ascii() {
                    p.make_ascii_lowercase();
                } else {
                    p = p.to_lowercase();
                }
                (p, r.port, r.proto, r.addr, r.pid)
            }),
        }
        if rev {
            cache.indices.reverse();
        }
        cache.rows_key = Some(RowsKey { widths: wkey, sort, rev, filter: filter.to_string() });
        #[cfg(test)]
        {
            cache.row_builds += 1;
        }
    }

    /// `connected`: a daemon (or local reading) to ask.
    pub fn draw(&mut self, cx: &Ctx, s: &mut Screen, host: &str, connected: bool) {
        let w = s.w;
        let x = super::view_title(s, host, " · ports");
        let Some(l) = self.data.as_ref() else {
            let msg = match (&self.err, connected) {
                (Some(e), _) => sf!(160, "cannot list the listening sockets: {}", cx.scrub(e)),
                (None, false) => sf!(160, "no connection to the host"),
                (None, true) => sf!(160, "loading…"),
            };
            s.text(0, 2.min(s.h - 1), &msg, Style::DIM, w);
            self.footer(s);
            return;
        };
        Self::ensure_cache(&mut self.cache, l, self.data_gen, self.sort, self.rev, &self.filter, cx);
        let row_len = self.cache.indices.len();
        let mut info = sf!(96, " · {} listening", l.listeners.len());
        if !self.filter.is_empty() || self.filter_edit {
            info = sf!(96, " · {row_len} of {}", l.listeners.len());
        }
        let x = x + s.text(x, 0, &info, Style::DIM, w.saturating_sub(x));
        if !l.complete && l.unreadable > 0 {
            s.text(x, 0, &sf!(64, " · {} processes not readable", l.unreadable), Style::fg(Color::Yellow), w.saturating_sub(x));
        }
        // columns: proto, address, port, pid, program, command; narrow
        // windows narrow the address and program, then drop the command
        // and the pid
        let addr_max = self.cache.addr_max;
        let prog_max = self.cache.prog_max;
        let show_pid = w >= 56;
        let x_addr = 6;
        let avail = w.saturating_sub(x_addr + 6 + if show_pid { 8 } else { 0 });
        let addr_w = addr_max.min(avail.saturating_sub(prog_max.min(14) + 1)).max(4);
        let x_port = x_addr + addr_w + 1;
        let x_pid = x_port + 6;
        let x_prog = if show_pid { x_pid + 8 } else { x_pid };
        let prog_w = prog_max.min(w.saturating_sub(x_prog)).max(1);
        let x_cmd = x_prog + prog_w + 1;
        let show_cmd = cx.privacy == 0 && w >= x_cmd + 8;
        let y0 = 1;
        if s.h > 3 {
            let arrow = if self.rev { "▲" } else { "▼" };
            let port_h = if self.sort == Sort::Port { sf!(16, "{arrow}PORT") } else { sf!(16, " PORT") };
            let prog_h = if self.sort == Sort::Program { sf!(16, "PROGRAM{arrow}") } else { sf!(16, "PROGRAM") };
            s.text(0, y0, "PROTO", Style::BOLD, 5);
            s.text(x_addr, y0, "ADDRESS", Style::BOLD, addr_w);
            s.text(x_port, y0, &port_h, Style::BOLD, 5);
            if show_pid {
                s.text(x_pid + 4, y0, "PID", Style::BOLD, 3);
            }
            s.text(x_prog, y0, &prog_h, Style::BOLD, prog_w);
            if show_cmd {
                s.text(x_cmd, y0, "COMMAND", Style::BOLD, w - x_cmd);
            }
        }
        let top = if s.h > 3 { y0 + 1 } else { y0 };
        let room = s.h.saturating_sub(top + 1);
        let first = self.scroll.layout(row_len, room);
        let shown = row_len.saturating_sub(first).min(room);
        if row_len == 0 && room > 0 {
            s.text(0, top, if self.filter.is_empty() { "nothing listens" } else { "no socket matches the filter" }, Style::DIM, w);
        }
        for (y, &ri) in (top..).zip(self.cache.indices.iter().skip(first).take(room)) {
            let r = &l.listeners[ri];
            let a = sf!(48, "{}", r.addr);
            s.text(0, y, r.proto.name(), Style::DIM, 5);
            s.text(x_addr, y, &addr_shown(cx, &r.addr, &a), Style::PLAIN, addr_w);
            s.text(x_port, y, &sf!(8, "{:>5}", r.port), Style::fg(Color::Cyan), 5);
            if show_pid {
                let pid = r.pid.map_or_else(|| sf!(12, "{:>7}", "-"), |p| sf!(12, "{p:>7}"));
                s.text(x_pid, y, &pid, Style::DIM, 7);
            }
            s.text(x_prog, y, &program(cx, r), if r.name.is_empty() { Style::DIM } else { Style::BOLD }, prog_w);
            if show_cmd && let Some(args) = r.args.as_deref() {
                s.text(x_cmd, y, super::panels::args_tail(&r.name, args), Style::DIM, w - x_cmd);
            }
        }
        let more = more_tag(first, shown, row_len);
        if !more.is_empty() && w > ulen(&more) + 2 && s.h > 3 {
            s.text(w - ulen(&more), y0, &more, Style::BOLD, ulen(&more));
        }
        self.footer(s);
    }

    fn footer(&self, s: &mut Screen) {
        let y = s.h - 1;
        if self.filter_edit {
            s.text(0, y, &sf!(128, "filter: {}\u{2588}  Enter keeps · Esc clears", self.filter), Style::BOLD, s.w);
        } else if !self.filter.is_empty() {
            s.text(0, y, &sf!(160, "b back · q quits · filter \"{}\" (Esc clears) · o port · n program", self.filter), Style::DIM, s.w);
        } else {
            s.text(0, y, "b back · q quits · o port · n program · / filter · ↑↓ scroll", Style::DIM, s.w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures;
    use super::*;

    fn view(t: &str) -> View {
        let mut v = View::default();
        v.on_ports(t.as_bytes());
        v
    }

    fn draw(v: &mut View, cx: &Ctx, w: usize, h: usize) -> String {
        let mut s = Screen::default();
        s.resize(w, h);
        v.draw(cx, &mut s, "mac", true);
        assert_eq!(s.clipped, 0, "{w}x{h}");
        s.lines().iter().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n")
    }

    /// The Mac's answer (libproc through the helper): every row, sorted by
    /// port, with programs and command lines; `n` sorts by program, again
    /// reverses; at 80x24 it scrolls.
    #[test]
    fn mac_answer_rows_sort_and_scroll() {
        let mut v = view(fixtures::MAC_PORTS);
        let all = draw(&mut v, &Ctx::DEFAULT, 200, 80);
        assert!(all.starts_with("mac · ports · 70 listening"), "{all}");
        let l = all.lines().find(|l| l.contains(" 5000 ")).expect("ControlCenter's AirPlay port");
        assert!(l.starts_with("tcp   0.0.0.0") && l.contains("77489 ControlCenter"), "{l}");
        // a command line without its program's path
        let py = all.lines().find(|l| l.contains("   80 ")).unwrap();
        assert!(py.ends_with("77485 Python               /Users/sam/src/catalog-hub/hub.py --catalog /Users/sam/src/catalog-hub/catalog.json serve"), "{py}");
        // by port: 22 first
        assert!(all.lines().nth(2).is_some_and(|l| l.contains("   22 ") && l.contains("launchd")), "{all}");
        assert!(v.on_key(b'n'));
        let all = draw(&mut v, &Ctx::DEFAULT, 200, 80);
        assert!(all.lines().nth(1).is_some_and(|l| l.contains("PROGRAM▼")), "{all}");
        let progs: Vec<String> = all.lines().skip(2).take(70).map(|l| l.split_whitespace().nth(4).unwrap_or("").to_lowercase()).collect();
        assert!(progs.windows(2).all(|p| p[0] <= p[1]), "{progs:?}");
        assert!(v.on_key(b'n'));
        assert!(v.rev);
        // 80x24: 21 rows fit, the rest scroll
        let mut v = view(fixtures::MAC_PORTS);
        let small = draw(&mut v, &Ctx::DEFAULT, 80, 24);
        assert!(small.lines().nth(1).is_some_and(|l| l.ends_with("▼ 49 more")), "{small}");
        assert!(small.lines().last().is_some_and(|l| l.starts_with("b back")), "{small}");
        assert!(v.nav(Nav::End));
        let end = draw(&mut v, &Ctx::DEFAULT, 80, 24);
        assert!(end.lines().nth(1).is_some_and(|l| l.ends_with("▲ 49 more")), "{end}");
    }

    /// A Linux answer (procfs, the daemon not root): sockets of other
    /// users' processes have no process; the title says how many processes
    /// could not be read.
    #[test]
    fn linux_answer_without_root_shows_unknown_holders() {
        let mut v = view(fixtures::GPU_PORTS);
        let all = draw(&mut v, &Ctx::DEFAULT, 160, 90);
        assert!(all.starts_with("mac · ports · 80 listening · 364 processes not readable"), "{all}");
        let ssh = all.lines().find(|l| l.contains("   22 ")).unwrap();
        assert!(ssh.trim_end().ends_with('-'), "{ssh}");
        assert!(all.lines().any(|l| l.starts_with("tcp   203.0.113.7") && l.contains(" 7777 1078135 bedside") && l.ends_with(" daemon")), "{all}");
    }

    /// `/` filters as you type (on what is shown), Esc clears.
    #[test]
    fn filter_as_you_type() {
        let mut v = view(fixtures::MAC_PORTS);
        for &k in b"/contr" {
            assert!(v.on_key(k));
        }
        let all = draw(&mut v, &Ctx::DEFAULT, 120, 30);
        assert!(all.starts_with("mac · ports · 6 of 70"), "{all}");
        assert!(all.lines().last().unwrap().starts_with("filter: contr"), "{all}");
        assert!(v.on_key(b'\r'));
        assert!(!v.filter_edit);
        // sort keys work again, the filter stays
        assert!(v.on_key(b'n'));
        assert!(draw(&mut v, &Ctx::DEFAULT, 120, 30).starts_with("mac · ports · 6 of 70"));
        assert!(v.on_esc());
        assert!(!v.on_esc());
        assert!(draw(&mut v, &Ctx::DEFAULT, 120, 30).starts_with("mac · ports · 70 listening"));
    }

    /// Privacy 1: programs as the process box shows them, no command
    /// lines, addresses other than wildcard and loopback numbered; 2:
    /// every program numbered. The filter matches only what is shown.
    #[test]
    fn privacy_masks_programs_paths_args_and_addresses() {
        let anon = super::super::anon::Anon::new();
        let mut v = view(fixtures::MAC_PORTS);
        for lvl in [1u8, 2] {
            let cx = Ctx { privacy: lvl, anon: &anon, ..Ctx::DEFAULT };
            for (w, h) in [(200, 80), (80, 24), (40, 12)] {
                let all = draw(&mut v, &cx, w, h);
                for bad in ["/Users/", "catalog-hub", "hub.py", "203.0.113.", "2001:db8", "/System/", "/sbin/"] {
                    assert!(!all.contains(bad), "privacy {lvl} {w}x{h}: {bad}\n{all}");
                }
                assert!(all.contains("0.0.0.0"), "{all}");
            }
            let all = draw(&mut v, &cx, 200, 80);
            assert!(all.contains("addr 1"), "{all}");
            assert!(!all.contains("COMMAND"), "{all}");
            if lvl == 1 {
                assert!(all.contains("ControlCenter") && all.contains("launchd"), "{all}");
            } else {
                assert!(!all.contains("ControlCenter") && all.contains("process "), "{all}");
            }
            // the hidden path does not match the filter
            let mut f = view(fixtures::MAC_PORTS);
            for &k in b"/catalog-hub" {
                f.on_key(k);
            }
            assert!(draw(&mut f, &cx, 120, 30).contains("no socket matches"), "privacy {lvl}");
        }
    }

    /// Every size from 20x5 up stays inside the window; no answer yet,
    /// an error and an empty list say so.
    #[test]
    fn sizes_and_states() {
        let mut v = view(fixtures::GPU_PORTS);
        for w in [20, 33, 50, 64, 80, 120, 250] {
            for h in [5, 6, 8, 24, 60] {
                draw(&mut v, &Ctx::DEFAULT, w, h);
            }
        }
        assert!(draw(&mut View::default(), &Ctx::DEFAULT, 80, 24).contains("loading…"));
        let mut e = View::default();
        e.on_error(b"Sys");
        assert!(draw(&mut e, &Ctx::DEFAULT, 80, 24).contains("cannot list the listening sockets: Sys"));
        assert!(draw(&mut view("t=1\n\n"), &Ctx::DEFAULT, 80, 24).contains("nothing listens"));
        // a refresh that fails shows the error, not the sockets of before
        let mut v = view(fixtures::MAC_PORTS);
        v.on_error(b"Sys");
        assert!(draw(&mut v, &Ctx::DEFAULT, 80, 24).contains("cannot list the listening sockets: Sys"));
        // letters beyond ASCII too
        let mut v = view("t=1\n\ntcp\t::\t80\t1\t1\t0\tcafé\t-\ntcp\t::\t81\t2\t1\t0\tcafe\t-\n");
        for &k in "/É".as_bytes() {
            assert!(v.on_key(k));
        }
        assert!(draw(&mut v, &Ctx::DEFAULT, 80, 24).contains("1 of 2"));
        // a full filter keeps taking keys (none falls through as a shortcut)
        let mut v = view(fixtures::MAC_PORTS);
        assert!(v.on_key(b'/'));
        for _ in 0..64 {
            assert!(v.on_key(b'x'));
        }
        assert!(v.on_key(b'q') && v.on_key(b'b'));
        assert_eq!(v.filter.len(), 64);
        assert!(v.filter_edit);
    }

    /// The detail card's line: each port once, wildcard addresses as the
    /// port alone, others masked at privacy 1.
    #[test]
    fn ports_of_one_process() {
        let l = crate::proto::listening::parse(fixtures::MAC_PORTS.as_bytes()).unwrap();
        assert_eq!(ports_of(&Ctx::DEFAULT, &l, 77489), "tcp :5000 :7000");
        assert_eq!(ports_of(&Ctx::DEFAULT, &l, 1), "tcp :22 :445 127.0.0.1:8021 [::1]:8021 · udp :137 :138");
        assert_eq!(ports_of(&Ctx::DEFAULT, &l, 4242), "");
        let ts = ports_of(&Ctx::DEFAULT, &l, 84874);
        assert!(ts.starts_with("tcp 203.0.113.4:2708 [2001:db8:"), "{ts}");
        let anon = super::super::anon::Anon::new();
        let cx = Ctx { privacy: 1, anon: &anon, ..Ctx::DEFAULT };
        let ts = ports_of(&cx, &l, 84874);
        assert!(ts.starts_with("tcp addr 1:2708 [addr 2]:2708 addr 1:8765") && ts.ends_with("127.0.0.1:57588 · udp :41641"), "{ts}");
    }

    #[test]
    fn ports_cache_reuses_widths_and_sorted_indices_and_invalidates_correctly() {
        let mut v = view(fixtures::MAC_PORTS);
        let first = draw(&mut v, &Ctx::DEFAULT, 120, 24);
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (1, 1));

        // Scrolling and resizing reuse both cached widths and sorted indices.
        assert!(v.nav(Nav::Down));
        let _ = draw(&mut v, &Ctx::DEFAULT, 120, 24);
        assert!(v.nav(Nav::PageDown));
        let _ = draw(&mut v, &Ctx::DEFAULT, 80, 20);
        assert!(v.nav(Nav::End));
        let _ = draw(&mut v, &Ctx::DEFAULT, 160, 40);
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (1, 1));

        // Toggling reverse direction flips cached indices in place with zero rebuilds.
        assert!(v.nav(Nav::Home));
        assert!(v.on_key(b'o'));
        let rev_out = draw(&mut v, &Ctx::DEFAULT, 120, 24);
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (1, 1));
        assert_ne!(first.lines().nth(2), rev_out.lines().nth(2), "reverse toggle must flip row order");

        // Changing sort column rebuilds indices only, keeping cached widths.
        assert!(v.on_key(b'n'));
        let _ = draw(&mut v, &Ctx::DEFAULT, 120, 24);
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (1, 2));

        // Filtering rebuilds indices only, keeping cached widths.
        for &k in b"/contr\r" {
            assert!(v.on_key(k));
        }
        let filt_out = draw(&mut v, &Ctx::DEFAULT, 120, 24);
        assert!(filt_out.starts_with("mac · ports · 6 of 70"), "{filt_out}");
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (1, 3));

        // Switching privacy mode invalidates both widths and rows; redrawing at the same privacy reuses them.
        let anon = super::super::anon::Anon::new();
        let priv_cx = Ctx { privacy: 2, anon: &anon, ..Ctx::DEFAULT };
        let _ = draw(&mut v, &priv_cx, 120, 24);
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (2, 4));
        let _ = draw(&mut v, &priv_cx, 100, 24);
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (2, 4));

        // Delivering a fresh snapshot invalidates both widths and rows.
        v.on_ports(fixtures::GPU_PORTS.as_bytes());
        let _ = draw(&mut v, &priv_cx, 120, 24);
        assert_eq!((v.cache.width_builds, v.cache.row_builds), (3, 5));
    }
}

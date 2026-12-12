//! Alerts in the TUI: a daemon whose info says `alerts=1` (it has alert
//! rules) is asked for its alerts (`w`) every 10 s while its host view is
//! shown. Active ones mark the cpu box's top border ("!2 alerts"), and `!`
//! opens the list: active alerts, then the recent cleared ones. Nothing is
//! asked or drawn for a daemon without rules.
use super::btop::{Ctx, Rect, panel, tag, tag_r};
use super::input::{Act, Hits};
use super::term::{Screen, Style};
use crate::proto::alerts::{self, Alert, State};
use crate::proto::{self, Conn};
use crate::sys;
use crate::textfmt::sf;

const EVERY_NS: u64 = 10_000_000_000;

#[derive(Default)]
pub struct View {
    pub list: Vec<Alert>,
    /// the daemon's time of the answer
    pub t: i64,
    req_ns: u64,
    pub scroll: usize,
}

/// The daemon has alert rules (`alerts=1`).
pub fn served(info: &super::Info) -> bool {
    cfg!(feature = "alerts") && info.get("alerts") == Some("1")
}

impl View {
    /// Another host: nothing of the last one's.
    pub fn reset(&mut self) {
        *self = View::default();
    }

    /// Ask for the alerts every 10 s (at once the first time).
    pub fn maybe_request(&mut self, cn: &mut Conn, info: &super::Info) {
        let now = sys::mono_ns();
        if !served(info) || (self.req_ns != 0 && now.saturating_sub(self.req_ns) < EVERY_NS) {
            return;
        }
        self.req_ns = now.max(1);
        let mut b = Vec::with_capacity(5);
        proto::simple(&mut b, proto::req::ALERTS);
        let _ = cn.send(&b);
    }

    pub fn on_alerts(&mut self, p: &[u8]) {
        let a = alerts::parse(p);
        self.t = a.t;
        self.list = a.list;
        self.scroll = self.scroll.min(self.list.len().saturating_sub(1));
    }

    pub fn active(&self) -> usize {
        self.list.iter().filter(|a| a.state == State::Active).count()
    }

    pub fn on_key(&mut self, k: u8) {
        match k {
            b'j' | b'B' => self.scroll = (self.scroll + 1).min(self.list.len().saturating_sub(1)),
            b'k' | b'A' => self.scroll = self.scroll.saturating_sub(1),
            _ => {}
        }
    }
}

/// The mark for the cpu box's top border: "!2 alerts" (None without any).
pub fn mark(v: &View) -> Option<crate::textfmt::SBuf<24>> {
    match v.active() {
        0 => None,
        1 => Some(sf!(24, "!1 alert")),
        n => Some(sf!(24, "!{n} alerts")),
    }
}

/// One alert's line. With privacy on (`p`, `--privacy`) only its number,
/// times and limit: rule names, subjects and messages can name hosts,
/// disks and sensors.
fn line(a: &Alert, i: usize, now: i64, privacy: u8) -> String {
    let when = match a.until {
        Some(u) => format!("{} – {}", sys::fmt_local(a.since).get(5..).unwrap_or(""), sys::fmt_local(u).get(11..).unwrap_or("")),
        None => format!("{} ago", crate::textfmt::age((now - a.since).max(0))),
    };
    if privacy > 0 {
        let lim = a.limit.map_or(String::new(), |l| format!("{} {l}", a.op));
        return format!("alert {}  {when}  {lim}", i + 1);
    }
    format!("{}  {when}  {}", a.rule, a.msg)
}

/// The `!` list over the view.
pub fn draw(v: &View, cx: &Ctx, s: &mut Screen, hits: &mut Hits, host: &str, served: bool) {
    hits.clear();
    if s.w < 24 || s.h < 6 {
        if s.w > 0 && s.h > 0 {
            let y = s.h / 2;
            s.repeat(0, y, ' ', s.w, Style::PLAIN);
            s.text(0, y, "alerts: too small · q closes", Style::BOLD, s.w);
        }
        return;
    }
    let th = cx.th;
    let mw = s.w.saturating_sub(if s.w < 56 { 2 } else { 4 }).min(110);
    let mh = s.h.saturating_sub(2).min(v.list.len().max(1) + 3);
    let r = Rect { x: (s.w - mw) / 2, y: (s.h - mh) / 2, w: mw, h: mh };
    let fill = Style { fg: th.main_fg, bg: cx.bg_ink(), bold: false, dim: false };
    panel(cx, s, r, th.proc_box, fill);
    let n = v.active();
    let title = if n > 0 { sf!(32, " alerts · {n} active · ") } else { sf!(32, " alerts · ") };
    tag(cx, s, r, 2, 0, th.proc_box, &[("!", cx.hi_st()), (&title, cx.title_st()), (super::cut(host, mw.saturating_sub(30)), fill)], false);
    let cw = tag_r(cx, s, r, r.w - 1, 0, th.proc_box, &[("×", cx.hi_st()), (" close", cx.gtext())], false);
    if cw > 0 {
        hits.add(r.x + r.w - 1 - cw, r.y, cw, 1, Act::Key(b'q'));
    }
    let in_ = cx.reg(r).sub(1, 1, r.w.saturating_sub(2), r.h.saturating_sub(2));
    let (w, h) = (in_.r.w, in_.r.h);
    if !served {
        in_.text(s, 0, 0, super::cut("no alert rules on this host ([alerts.rules] in its config.toml)", w), cx.gtext());
        return;
    }
    if v.list.is_empty() {
        in_.text(s, 0, 0, super::cut("no alerts yet", w), cx.gtext());
        return;
    }
    let now = if v.t > 0 { v.t } else { sys::now() };
    for (y, (i, a)) in v.list.iter().enumerate().skip(v.scroll).take(h).enumerate() {
        let (mk, st) = if a.state == State::Active { ("● ", cx.warn_st()) } else { ("  ", cx.gtext()) };
        in_.text(s, 0, y, mk, st);
        let l = line(a, i, now, cx.privacy);
        in_.text(s, 2, y, super::cut(&l, w.saturating_sub(2)), if a.state == State::Active { fill } else { cx.gtext() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_and_lines() {
        let mut v = View::default();
        assert!(mark(&v).is_none());
        v.on_alerts(b"t=1000\nstate=active\trule=busy\tsince=700\tmsg=cpu 95 > 90\nstate=cleared\trule=hot\tsince=100\tuntil=200\tmsg=m\n");
        assert_eq!((v.active(), v.t, v.list.len()), (1, 1000, 2));
        assert_eq!(mark(&v).as_deref(), Some("!1 alert"));
        assert!(line(&v.list[0], 0, 1000, 0).starts_with("busy  5m ago  cpu 95 > 90"), "{}", line(&v.list[0], 0, 1000, 0));
        assert_eq!(line(&v.list[0], 0, 1000, 1), "alert 1  5m ago  ");
        // a shorter list keeps the offset inside it
        v.on_key(b'j');
        v.on_key(b'j');
        assert_eq!(v.scroll, 1);
        v.on_alerts(b"t=1\nstate=active\trule=a\tsince=0\n");
        assert_eq!(v.scroll, 0);
        v.reset();
        assert!(v.list.is_empty());
    }
}

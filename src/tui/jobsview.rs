//! TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
//! power, energy) plus jobs that ended in the last 24 h. Data comes from the
//! daemon's 'j' request every 2 s. In the fleet view (`f`, then `j`) it
//! lists every host's jobs at once, each tagged with its host and priced at
//! its host's price per kWh.
use super::term::{Color, Screen, Style};
use super::{BLOCKS, ListScroll, SBuf, human, more_tag, pct_color, sf, ulen, watts_str};
use crate::json::{self, Value};
use crate::proto::{Conn, req};
use crate::sys;

const MAX_ROWS: usize = 48;
/// Jobs kept from all hosts together in the fleet view (each list).
const MAX_FLEET_ROWS: usize = 192;

#[derive(Default, Clone)]
struct Row {
    /// the host it runs on, its price per kWh and currency (fleet view)
    host: String,
    price: Option<f64>,
    cur: String,
    lease: String,
    label: String,
    who: String,
    agent_kind: String,
    agent_session: String,
    wall: f64,
    res_cores: f64,
    res_mem: f64, // bytes (agent-coord "mem")
    cores_now: Option<f64>,
    cores_avg: f64,
    cores_p95: f64,
    mem_now: Option<f64>, // MiB
    mem_peak: f64,        // bytes
    vram: Option<f64>,    // MiB
    vram_peak: f64,
    sm: Option<f64>,
    watts: Option<f64>,
    e_wh: f64,
    end: f64,
    spark: Vec<Option<f32>>, // last 60 core counts, oldest first
}

impl Row {
    fn from_json(o: &Value) -> Row {
        let n = |k: &str| o.num_of(k).unwrap_or(0.0);
        let mut r = Row {
            lease: o.str_of("lease").into(),
            label: o.str_of("label").into(),
            who: o.str_of("as").into(),
            agent_kind: o.str_of("agent_kind").into(),
            agent_session: o.str_of("agent_session").into(),
            wall: n("wall"),
            res_cores: n("res_cores"),
            res_mem: n("res_mem"),
            cores_avg: n("cores_avg"),
            cores_p95: n("cores_p95"),
            mem_peak: n("mem_peak"),
            vram_peak: n("vram_peak"),
            e_wh: n("e_wh"),
            end: n("end"),
            spark: vec![None; 60],
            ..Row::default()
        };
        if let Some(now) = o.get("now").filter(|v| matches!(v, Value::Obj(_))) {
            r.cores_now = now.num_of("cpu");
            r.mem_now = now.num_of("mem");
            r.vram = now.num_of("vram");
            r.sm = now.num_of("sm");
            r.watts = now.num_of("w");
        }
        if let Some(sp) = o.get("spark").and_then(Value::as_arr) {
            for (slot, e) in r.spark.iter_mut().zip(sp) {
                *slot = e.as_f64().map(|f| f as f32);
            }
        }
        r
    }

    fn name(&self) -> &str {
        if self.label.is_empty() { &self.lease } else { &self.label }
    }
}

#[derive(Default)]
pub struct View {
    pub last_req_ns: u64,
    live: Vec<Row>,
    done: Vec<Row>,
    have: bool,
    /// Last jobs answer as received (the per-host cache keeps a copy).
    pub raw: Vec<u8>,
    /// When the shown list was cached (restored from the host cache), or 0
    /// when it is fresh from the daemon.
    pub cached_at: i64,
    /// The answer says agent-coord's state.json is missing (`agent_coord`
    /// false).
    no_agent_coord: bool,
    /// merged from the fleet's hosts (host tags, fleet footer)
    fleet: bool,
    /// jobs scrolled past, running ones first (arrows, PgUp/PgDn, wheel)
    pub scroll: ListScroll,
}

/// The jobs request: live jobs and those that ended in the last 24 h.
pub fn encode_request(b: &mut Vec<u8>) {
    b.extend_from_slice(&9u32.to_le_bytes());
    b.push(req::JOBS);
    b.extend_from_slice(&(sys::now() - 86400).to_le_bytes());
}

fn rows(v: Option<&Value>) -> Vec<Row> {
    v.and_then(Value::as_arr)
        .unwrap_or(&[])
        .iter()
        .filter(|o| matches!(o, Value::Obj(_)))
        .take(MAX_ROWS)
        .map(Row::from_json)
        .collect()
}

fn dur(s: f64) -> SBuf<24> {
    sf!(24, "{}", sys::Dur { s: s.max(0.0) as u64, secs: true, days_from: 86400 })
}

impl View {
    /// Ask for the jobs list at most every 2 s.
    pub fn maybe_request(&mut self, cn: &mut Conn) {
        let now = sys::mono_ns();
        if self.last_req_ns != 0 && now - self.last_req_ns < 2_000_000_000 {
            return;
        }
        self.last_req_ns = now;
        let mut b = Vec::with_capacity(13);
        encode_request(&mut b);
        let _ = cn.send(&b);
    }

    /// A jobs answer from the daemon: fresh.
    pub fn on_jobs(&mut self, payload: &[u8]) {
        self.raw.clear();
        self.raw.extend_from_slice(payload);
        self.cached_at = 0;
        self.parse(payload);
    }

    /// Show a cached answer saved at `saved` (marked with its age).
    pub fn restore(&mut self, payload: &[u8], saved: i64) {
        self.raw.clear();
        self.raw.extend_from_slice(payload);
        self.parse(payload);
        self.cached_at = if self.have { saved } else { 0 };
    }

    /// Forget the shown list (host switch): loading until an answer comes.
    pub fn reset(&mut self) {
        self.have = false;
        self.live.clear();
        self.done.clear();
        self.cached_at = 0;
        self.raw.clear();
        self.last_req_ns = 0;
        self.scroll = ListScroll::default();
    }

    fn parse(&mut self, payload: &[u8]) {
        let Some(val) = parse_obj(payload) else {
            return;
        };
        self.fleet = false;
        self.no_agent_coord = matches!(val.get("agent_coord"), Some(Value::Bool(false)));
        self.live = rows(val.get("live"));
        self.done = rows(val.get("done"));
        self.sort();
        self.have = true;
    }

    /// The fleet view: every host's last answer (label, payload) merged,
    /// with each host's (price per kWh, currency) in `prices`.
    pub fn set_fleet(&mut self, answers: &[(String, &[u8])], prices: &[(Option<f64>, String)]) {
        self.fleet = true;
        self.cached_at = 0;
        self.live.clear();
        self.done.clear();
        self.have = false;
        // "no agent-coord" only when no host has it
        self.no_agent_coord = true;
        for (i, (host, p)) in answers.iter().enumerate() {
            let Some(val) = parse_obj(p) else { continue };
            self.have = true;
            self.no_agent_coord &= matches!(val.get("agent_coord"), Some(Value::Bool(false)));
            let (price, cur) = prices.get(i).cloned().unwrap_or((None, String::new()));
            for (list, key) in [(&mut self.live, "live"), (&mut self.done, "done")] {
                list.extend(rows(val.get(key)).into_iter().map(|mut r| {
                    r.host.clone_from(host);
                    r.price = price;
                    r.cur.clone_from(&cur);
                    r
                }));
            }
        }
        self.no_agent_coord &= self.have;
        self.sort();
        self.live.truncate(MAX_FLEET_ROWS);
        self.done.truncate(MAX_FLEET_ROWS);
    }

    /// Most recent first; busiest first.
    fn sort(&mut self) {
        self.done.sort_by(|x, y| y.end.total_cmp(&x.end));
        self.live
            .sort_by(|x, y| y.watts.unwrap_or(0.0).total_cmp(&x.watts.unwrap_or(0.0)));
    }

    /// `tracked`: None while the host's info is unknown, Some(false) when its
    /// daemon does not track agent-coord jobs (`jobs=0`: `jobs = false` in
    /// its config). `macos`: jobs are process trees (measured energy, no pressure
    /// or per-process GPU).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        s: &mut Screen,
        host: &str,
        connected: bool,
        tracked: Option<bool>,
        price: Option<f64>,
        cur: &str,
        macos: bool,
    ) {
        // a fleet row carries its host's price
        let cost = |r: &Row| match r.price.or(price) {
            Some(p) => sf!(
                32,
                " {}{:.2}",
                if r.cur.is_empty() { cur } else { &r.cur },
                r.e_wh / 1000.0 * p
            ),
            None => SBuf::new(),
        };
        let w = s.w;
        super::view_title(s, host, " · jobs", if self.have { self.cached_at } else { 0 });
        let mut y = 1;
        if !connected {
            s.text(
                0,
                y + 1,
                if self.fleet {
                    "no host of the fleet is connected yet"
                } else {
                    "jobs need a daemon (bedside daemon)"
                },
                Style::DIM,
                w,
            );
            return;
        }
        match tracked {
            None => {
                s.text(0, y + 1, "loading…", Style::DIM, w);
                return;
            }
            Some(false) => {
                s.text(
                    0,
                    y + 1,
                    if self.fleet {
                        "no host of the fleet tracks agent-coord jobs"
                    } else {
                        crate::jobs::MSG_OFF
                    },
                    Style::DIM,
                    w,
                );
                return;
            }
            Some(true) => {}
        }
        if !self.have {
            s.text(0, y + 1, "loading…", Style::DIM, w);
            return;
        }
        // running jobs take two lines, ended ones one: room for about this
        // many jobs below the two rules and above the footer
        let items = self.live.len() + self.done.len();
        let room = {
            let lines = s.h.saturating_sub(4);
            let live_lines = 2 * self.live.len();
            if live_lines >= lines {
                lines / 2
            } else {
                self.live.len() + (lines - live_lines)
            }
        };
        let first = self.scroll.layout(items, room);
        let (skip_live, skip_done) = (
            first.min(self.live.len()),
            first.saturating_sub(self.live.len()),
        );
        let mut shown = 0;
        // live jobs: two lines each
        super::section_rule(s, y, &sf!(32, " running {} ", self.live.len()));
        y += 1;
        if self.live.is_empty() {
            s.text(0, y, if self.no_agent_coord { crate::jobs::MSG_NO_AGENT_COORD } else { "no agent-coord jobs running" }, Style::DIM, w);
            y += 1;
        }
        let name_w = (w / 4).min(28);
        for r in &self.live[skip_live..] {
            if y + 2 >= s.h {
                break;
            }
            shown += 1;
            s.text(0, y, r.name(), Style::BOLD, name_w);
            let mut x = name_w + 1;
            if !r.host.is_empty() {
                x += s.text(
                    x,
                    y,
                    &super::fmt_cut(64, format_args!("{} ", r.host)),
                    Style::fg(Color::Cyan),
                    w.saturating_sub(x),
                );
            }
            x += s.text(
                x,
                y,
                &super::fmt_cut(256, format_args!("{} {}", r.who, r.lease)),
                Style::DIM,
                w.saturating_sub(x),
            );
            if !r.agent_kind.is_empty() && x + 4 < w {
                let tag = if !r.agent_session.is_empty() && super::privacy() == 0 {
                    sf!(48, " · {} {}", r.agent_kind, super::cut(&r.agent_session, 8))
                } else {
                    sf!(48, " · {}", r.agent_kind)
                };
                s.text(x, y, &tag, Style::fg(Color::Cyan), w.saturating_sub(x));
            }
            let wall = dur(r.wall);
            if w > wall.len() {
                s.text(w - wall.len(), y, &wall, Style::DIM, wall.len());
            }
            y += 1;
            // cores: used/reserved + sparkline
            let cn = r.cores_now.unwrap_or(0.0);
            let pct = (r.res_cores > 0.0).then(|| cn / r.res_cores * 100.0);
            let mut x = s.text(0, y, &sf!(32, "CPU {:>5.2}/{:<4.1}", cn, r.res_cores), pct_color(pct), w) + 1;
            let sw = (w / 4).min(30).min(r.spark.len());
            let top = r.spark.iter().flatten().fold(r.res_cores.max(1.0) as f32, |m, &q| m.max(q));
            for i in 0..sw {
                let Some(val) = r.spark[r.spark.len() - sw + i] else { continue };
                let lvl = (val / top * 8.0).round().clamp(0.0, 8.0) as usize;
                let red = r.res_cores > 0.0 && val as f64 > r.res_cores * 1.05;
                s.put(x + i, y, BLOCKS[lvl], Style::fg(if red { Color::Red } else { Color::Cyan }));
            }
            x += sw + 2;
            let res = if r.res_mem > 0.0 { human(r.res_mem, "") } else { sf!(24, "-") };
            let mem = sf!(64, "mem {} pk {}/{}", human(r.mem_now.unwrap_or(0.0) * 1048576.0, ""), human(r.mem_peak, ""), res);
            x += s.text(x, y, &mem, Style::PLAIN, w.saturating_sub(x)) + 2;
            if r.vram.is_some() || r.vram_peak > 0.0 {
                let g = sf!(48, "GPU {:.0}% {}", r.sm.unwrap_or(0.0), human(r.vram.unwrap_or(0.0) * 1048576.0, ""));
                x += s.text(x, y, &g, pct_color(r.sm), w.saturating_sub(x)) + 2;
            }
            let pw = match r.watts {
                Some(x) => sf!(64, "{} {:.1}Wh{}", watts_str(x), r.e_wh, cost(r)),
                None => sf!(64, "n/a {:.1}Wh{}", r.e_wh, cost(r)),
            };
            let pl = pw.chars().count();
            if w > x + pl {
                s.text(w - pl, y, &pw, Style::fg(Color::Yellow), pl);
            } else {
                s.text(x, y, &pw, Style::fg(Color::Yellow), w.saturating_sub(x));
            }
            y += 1;
        }
        // finished jobs: one line each
        if y + 2 < s.h {
            super::section_rule(s, y, &sf!(32, " ended in 24h: {} ", self.done.len()));
            y += 1;
        }
        for r in self.done.iter().skip(skip_done) {
            if y + 1 >= s.h {
                break;
            }
            shown += 1;
            s.text(0, y, r.name(), Style::PLAIN, name_w);
            let tm = sys::local_tm(r.end as i64);
            let host = if r.host.is_empty() {
                sf!(24, "")
            } else {
                sf!(24, "{} ", super::cut(&r.host, 16))
            };
            let line = sf!(
                256,
                "{}{:02}:{:02} {:>7} cores {:.1}/{:.1} p95 {:.1}  pk {}  {:.1}Wh{}",
                host,
                tm.hour,
                tm.min,
                &*dur(r.wall),
                r.cores_avg,
                r.res_cores,
                r.cores_p95,
                human(r.mem_peak, ""),
                r.e_wh,
                cost(r)
            );
            let over = r.res_cores > 0.0 && r.cores_p95 > r.res_cores * 1.1;
            s.text(name_w + 1, y, &line, if over { Style::fg(Color::Yellow) } else { Style::DIM }, w.saturating_sub(name_w + 1));
            y += 1;
        }
        let more = more_tag(first, shown, items);
        if !more.is_empty() && w > ulen(&more) + 2 && s.h > 2 {
            s.text(w - ulen(&more) - 2, 1, &more, Style::BOLD, ulen(&more));
        }
        let foot = if self.fleet {
            "j back · q quits · f host view · 1-9 open a host · cores used/reserved · ↑↓ scroll"
        } else if macos {
            "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
        } else {
            "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM"
        };
        s.text(0, s.h - 1, foot, Style::DIM, w);
    }
}

fn parse_obj(payload: &[u8]) -> Option<Value> {
    let v = json::parse(std::str::from_utf8(payload).ok()?).ok()?;
    matches!(v, Value::Obj(_)).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_and_draw_jobs() {
        let mut v = View::default();
        v.on_jobs(
            br#"{"live":[{"lease":"L1","label":"build","as":"agent-a","agent_kind":"claude","agent_session":"sess123456","wall":75,"res_cores":4,"res_mem":4294967296,
                 "now":{"cpu":3.5,"mem":1024,"w":42.5},"e_wh":1.25,"spark":[1,2,3,null,4]},
                 {"lease":"L2","label":"","as":"b","now":{"w":90}}],
               "done":[{"lease":"D1","label":"old","end":100,"wall":4000,"cores_avg":1,"res_cores":2,"cores_p95":3},
                       {"lease":"D2","label":"new","end":200,"wall":90000}]}"#,
        );
        assert_eq!(v.live.len(), 2);
        assert_eq!(v.live[0].lease, "L2"); // highest watts first
        assert_eq!(v.done[0].label, "new"); // most recent first
        assert_eq!(&*dur(75.0), "1m15s");
        assert_eq!(&*dur(90000.0), "1d01h");
        let mut s = Screen::default();
        s.resize(100, 12);
        v.draw(&mut s, "box", true, Some(true), Some(0.5), "$", false);
        let row = |y: usize| s.back[y * 100..(y + 1) * 100].iter().map(|c| c.ch).collect::<String>();
        assert!(row(0).starts_with("box · jobs"));
        assert!(row(1).contains(" running 2 "));
        assert!(row(4).contains("claude sess1234"), "{}", row(4));
        assert!(row(5).contains("CPU  3.50/4.0"), "{}", row(5));
        assert!(row(6).contains(" ended in 24h: 2 "));
        assert!(row(11).starts_with("j back"));
    }

    #[test]
    fn fleet_tags_hosts_prices_each_and_scrolls() {
        let mac: &[u8] = br#"{"live":[{"lease":"L1","label":"build","as":"a","now":{"w":10},"e_wh":1000}],"done":[{"lease":"D1","label":"old","end":100,"wall":60}]}"#;
        let gpu: &[u8] = br#"{"live":[{"lease":"L9","label":"train","as":"b","now":{"w":300},"e_wh":2000}],"done":[],"agent_coord":true}"#;
        let mut v = View::default();
        v.set_fleet(
            &[("mac".into(), mac), ("gpu-box".into(), gpu)],
            &[(Some(0.5), "$".into()), (Some(0.2), "€".into())],
        );
        assert_eq!((v.live.len(), v.done.len()), (2, 1));
        assert_eq!(v.live[0].host, "gpu-box", "busiest first across hosts");
        assert!(!v.no_agent_coord);
        let mut s = Screen::default();
        s.resize(120, 12);
        v.draw(&mut s, "fleet", true, Some(true), None, "$", false);
        let row = |s: &Screen, y: usize| {
            s.back[y * s.w..(y + 1) * s.w]
                .iter()
                .map(|c| c.ch)
                .collect::<String>()
        };
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(row(&s, 0).starts_with("fleet · jobs"), "{all}");
        assert!(row(&s, 2).contains("gpu-box b L9"), "{all}");
        assert!(row(&s, 3).contains("€0.40"), "{all}");
        assert!(row(&s, 5).contains("$0.50"), "{all}");
        assert!(
            row(&s, 7).contains("mac 00:01") || row(&s, 7).contains("mac "),
            "{all}"
        );
        assert!(row(&s, 11).contains("1-9 open a host"), "{all}");
        // sub-views are drawn from 20x5 up ("too small" below)
        for w in [20usize, 33, 60, 99, 200] {
            for h in [5usize, 6, 8, 30] {
                let mut s = Screen::default();
                s.resize(w, h);
                v.draw(&mut s, "fleet", true, Some(true), None, "$", false);
                assert_eq!(s.clipped, 0, "{w}x{h}");
            }
        }
        // 3 jobs, room for 2 (one running and one ended): scrolls
        s.resize(120, 7);
        s.clear();
        v.draw(&mut s, "fleet", true, Some(true), None, "$", false);
        assert!(row(&s, 1).contains("▼"), "{}", row(&s, 1));
        assert!(v.scroll.nav(super::super::Nav::Down));
        s.clear();
        v.draw(&mut s, "fleet", true, Some(true), None, "$", false);
        assert!(row(&s, 2).contains("mac a L1"), "{}", row(&s, 2));
    }

    #[test]
    fn untracked_host_says_so_unknown_host_says_loading() {
        let mut s = Screen::default();
        s.resize(100, 6);
        let v = View { have: true, ..View::default() };
        let has = |s: &Screen, needle: &str| (0..s.h).any(|y| s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect::<String>().contains(needle));
        s.clear();
        v.draw(&mut s, "mac", true, Some(false), None, "$", false);
        assert!(has(&s, "job tracking is off on this host"));
        assert!(!has(&s, "no agent-coord jobs running"));
        let mut off = View { have: true, ..View::default() };
        // no state.json: agent-coord is not installed (an answer without the key: found)
        off.on_jobs(br#"{"live":[],"done":[],"agent_coord":false}"#);
        s.clear();
        off.draw(&mut s, "gpu-box", true, Some(true), None, "$", false);
        assert!(has(&s, "agent-coord not found on this host"));
        assert!(!has(&s, "no agent-coord jobs running"));
        off.on_jobs(br#"{"live":[],"done":[]}"#);
        s.clear();
        off.draw(&mut s, "gpu-box", true, Some(true), None, "$", false);
        assert!(has(&s, "no agent-coord jobs running"));
        s.clear();
        v.draw(&mut s, "mac", true, None, None, "$", false);
        assert!(has(&s, "loading"));
        s.clear();
        v.draw(&mut s, "gpu-box", true, Some(true), None, "$", false);
        assert!(has(&s, "no agent-coord jobs running"));
    }
}

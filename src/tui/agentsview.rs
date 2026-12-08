//! TUI agents view (`a`): the live coding-agent sessions of the host
//! (kind, repository, model, state, age, CPU, memory, tokens per minute,
//! session tokens, cost), the last hour's tokens per minute, today's totals
//! per kind and plan limits. Data comes from the daemon's `g` request every
//! 2 s. Columns are dropped as the window narrows; at privacy 1 and above
//! repositories and titles are not shown (and not asked for).
use super::term::{Color, Screen, Style};
use super::{BLOCKS, SBuf, human, privacy, sf, ulen, zf};
use crate::agents::report::{age, count, money, repo_label, short_model};
use crate::json::{self, Value};
use crate::proto::{self, Conn};
use crate::sys;

const MAX_ROWS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Sort {
    #[default]
    TokMin,
    Cpu,
    Mem,
    Recent,
}

impl Sort {
    fn name(self) -> &'static str {
        match self {
            Sort::TokMin => "tok/min",
            Sort::Cpu => "cpu",
            Sort::Mem => "mem",
            Sort::Recent => "recent",
        }
    }
}

#[derive(Default, Clone, Debug)]
struct Row {
    kind: String,
    state: String,
    repo: String,
    title: String,
    model: String,
    start: i64,
    last: i64,
    cpu: Option<f64>,
    rss: Option<f64>,
    tok_min: f64,
    tok: f64,
    cost: Option<f64>,
    subs: f64,
}

#[derive(Default, Clone, Debug)]
struct Today {
    kind: String,
    tok: f64,
    out: f64,
    cost: Option<f64>,
    sessions: f64,
}

#[derive(Default)]
pub struct View {
    pub last_req_ns: u64,
    rows: Vec<Row>,
    today: Vec<Today>,
    limits: Vec<(String, f64)>,
    spark: Vec<f64>,
    now: i64,
    have: bool,
    pub sort: Sort,
    /// Last answer as received (the per-host cache keeps a copy).
    pub raw: Vec<u8>,
    pub cached_at: i64,
}

impl View {
    /// Ask for the live list at most every 2 s (without details at
    /// privacy 1 and above).
    pub fn maybe_request(&mut self, cn: &mut Conn) {
        let now = sys::mono_ns();
        if self.last_req_ns != 0 && now - self.last_req_ns < 2_000_000_000 {
            return;
        }
        self.last_req_ns = now;
        let mut b = Vec::new();
        proto::encode_agents(&mut b, 0, if privacy() >= 1 { proto::AGENTS_NO_DETAILS } else { 0 });
        let _ = cn.send(&b);
    }

    pub fn on_agents(&mut self, payload: &[u8]) {
        self.raw.clear();
        self.raw.extend_from_slice(payload);
        self.cached_at = 0;
        self.parse(payload);
    }

    pub fn restore(&mut self, payload: &[u8], saved: i64) {
        self.raw.clear();
        self.raw.extend_from_slice(payload);
        self.parse(payload);
        self.cached_at = if self.have { saved } else { 0 };
    }

    pub fn reset(&mut self) {
        *self = View { sort: self.sort, ..View::default() };
    }

    /// Sort keys of the view: t tokens/min, c CPU, m memory, n most recent.
    pub fn on_key(&mut self, k: u8) -> bool {
        self.sort = match k {
            b't' => Sort::TokMin,
            b'c' => Sort::Cpu,
            b'm' => Sort::Mem,
            b'n' => Sort::Recent,
            _ => return false,
        };
        self.sort_rows();
        true
    }

    fn sort_rows(&mut self) {
        let key = |r: &Row| -> f64 {
            match self.sort {
                Sort::TokMin => r.tok_min + if r.state == "working" { 0.5 } else { 0.0 },
                Sort::Cpu => r.cpu.unwrap_or(-1.0),
                Sort::Mem => r.rss.unwrap_or(-1.0),
                Sort::Recent => r.last as f64,
            }
        };
        self.rows.sort_by(|a, b| key(b).total_cmp(&key(a)).then(b.last.cmp(&a.last)));
    }

    fn parse(&mut self, payload: &[u8]) {
        let Ok(text) = std::str::from_utf8(payload) else { return };
        let Ok(v) = json::parse(text) else { return };
        if !matches!(v, Value::Obj(_)) {
            return;
        }
        let arr = |k: &str| v.get(k).and_then(Value::as_arr).unwrap_or(&[]);
        self.now = v.num_of("t").unwrap_or(0.0) as i64;
        self.rows = arr("live")
            .iter()
            .take(MAX_ROWS)
            .map(|o| Row {
                kind: o.str_of("kind").into(),
                state: o.str_of("state").into(),
                repo: repo_label(o.str_of("repo"), o.str_of("worktree")),
                title: o.str_of("title").into(),
                model: short_model(o.str_of("model")).into(),
                start: o.num_of("start").unwrap_or(0.0) as i64,
                last: o.num_of("last").unwrap_or(0.0) as i64,
                cpu: o.num_of("cpu"),
                rss: o.num_of("rss"),
                tok_min: o.num_of("tok_min").unwrap_or(0.0),
                tok: o.num_of("tok").unwrap_or(0.0),
                cost: o.num_of("cost"),
                subs: o.num_of("subagents").unwrap_or(0.0),
            })
            .collect();
        self.today = arr("today")
            .iter()
            .map(|o| Today {
                kind: o.str_of("kind").into(),
                tok: o.num_of("tok").unwrap_or(0.0),
                out: o.num_of("out").unwrap_or(0.0),
                cost: o.num_of("cost"),
                sessions: o.num_of("sessions").unwrap_or(0.0),
            })
            .collect();
        self.limits = arr("limits").iter().map(|o| (format!("{} {}", o.str_of("kind"), o.str_of("name")), o.num_of("used_pct").unwrap_or(0.0))).collect();
        self.spark = arr("spark").iter().map(|x| x.as_f64().unwrap_or(0.0)).collect();
        self.have = true;
        self.sort_rows();
    }

    /// `supported`: None while the host's info is unknown, Some(false) when
    /// its daemon does not answer `g`.
    pub fn draw(&self, s: &mut Screen, host: &str, connected: bool, supported: Option<bool>) {
        let w = s.w;
        if w == 0 || s.h == 0 {
            return;
        }
        let hl = s.text(0, 0, host, Style::BOLD, w);
        let mut tx = hl + s.text(hl, 0, " · agents", Style::DIM, w.saturating_sub(hl));
        if self.cached_at != 0 && self.have {
            let a = (sys::now() - self.cached_at).max(0);
            tx += s.text(tx, 0, &sf!(48, " · cached {a}s ago"), Style::DIM, w.saturating_sub(tx));
        }
        let msg = if !connected {
            Some("agents need a daemon (vitals daemon)")
        } else if supported.is_none() || (supported == Some(true) && !self.have) {
            Some("loading…")
        } else if supported == Some(false) {
            Some("this daemon does not track coding agents (an older version, or agents = false)")
        } else {
            None
        };
        if let Some(m) = msg {
            if s.h > 2 {
                s.text(0, 2, m, Style::DIM, w);
            }
            return;
        }
        // the last hour's tokens per minute, right of the title
        let sw = self.spark.len().min(w.saturating_sub(tx + 12) / 2).min(60);
        if sw >= 8 {
            let tail = &self.spark[self.spark.len() - sw..];
            let top = tail.iter().fold(1.0f64, |m, &x| m.max(x));
            let label = sf!(24, "{}/min ", count(*tail.last().unwrap_or(&0.0)));
            let x0 = w - sw - ulen(&label);
            s.text(x0, 0, &label, Style::DIM, ulen(&label));
            for (i, &x) in tail.iter().enumerate() {
                let lvl = if x > 0.0 { ((x / top * 8.0).round() as usize).clamp(1, 8) } else { 0 };
                s.put(w - sw + i, 0, BLOCKS[lvl], Style::fg(Color::Cyan));
            }
        }
        let foot_y = s.h - 1;
        let mut y = 1;
        let working = self.rows.iter().filter(|r| r.state == "working").count();
        if y < foot_y {
            s.repeat(0, y, '─', w, Style::DIM);
            s.text(2.min(w), y, &sf!(48, " sessions {} · working {working} ", self.rows.len()), Style::BOLD, w.saturating_sub(2));
            y += 1;
        }
        let hide = privacy() >= 1;
        // columns: (title, width, right aligned); dropped from the end of
        // this priority list as the window narrows; repo takes the rest
        let cols: [(&str, usize); 8] = [("state", 8), ("tok/min", 8), ("tokens", 8), ("cpu%", 5), ("cost", 8), ("age", 6), ("rss", 6), ("model", 14)];
        let kind_w = 8;
        let min_repo = 10;
        let mut used = kind_w + min_repo;
        let mut on = [false; 8];
        for (i, (_, cw)) in cols.iter().enumerate() {
            if *cw > 0 && used + cw < w {
                on[i] = true;
                used += cw + 1;
            }
        }
        let repo_w = (w.saturating_sub(used - min_repo)).max(1).min(w.saturating_sub(kind_w));
        if self.rows.is_empty() {
            if y < foot_y {
                s.text(0, y, "no agent sessions in the last 15 minutes", Style::DIM, w);
                y += 1;
            }
        } else if y < foot_y {
            // header
            let mut x = s.text(0, y, "kind", Style::DIM, kind_w.min(w));
            x = x.max(kind_w);
            s.text(x, y, "repo", Style::DIM, repo_w);
            x += repo_w;
            for (i, (name, cw)) in cols.iter().enumerate() {
                if on[i] {
                    let left = *name == "state" || *name == "model";
                    s.text(if left { x + 1 } else { x + 1 + cw - name.len().min(*cw) }, y, name, Style::DIM, *cw);
                    x += cw + 1;
                }
            }
            y += 1;
        }
        let limit_lines = usize::from(!self.limits.is_empty());
        let reserve = if self.today.is_empty() { 0 } else { 1 + self.today.len().min(4) } + limit_lines;
        // rows first; the totals below only when there is room for both
        let avail = foot_y.saturating_sub(y);
        let rows_room = if avail > reserve + 1 { avail - reserve } else { avail };
        let row_end = y + rows_room.min(self.rows.len());
        for r in &self.rows {
            if y >= row_end {
                break;
            }
            let st = if r.state == "working" { Style::fg(Color::Green) } else { Style::PLAIN };
            s.text(0, y, &r.kind, Style::BOLD, kind_w.saturating_sub(1).min(w));
            let mut name = if hide { "-".to_string() } else { r.repo.clone() };
            if r.subs > 0.0 {
                name += &format!(" +{}", r.subs);
            }
            if !hide && !r.title.is_empty() && repo_w > ulen(&name) + 12 {
                name += &format!(" · {}", r.title);
            }
            let nw = s.text(kind_w, y, &super::fmt_cut(repo_w.saturating_sub(1) * 4, format_args!("{name}")), Style::PLAIN, repo_w.saturating_sub(1));
            if !hide && !r.title.is_empty() && nw > ulen(&r.repo) {
                // the title part, dimmed
                let tx0 = kind_w + ulen(&r.repo);
                for i in tx0..kind_w + nw {
                    if let Some(c) = s.back.get_mut(y * s.w + i) {
                        c.st = Style::DIM;
                    }
                }
            }
            let mut x = kind_w + repo_w;
            for (i, (name, cw)) in cols.iter().enumerate() {
                if !on[i] {
                    continue;
                }
                let (txt, sty): (SBuf<32>, Style) = match *name {
                    "state" => (sf!(32, "{}", r.state), st),
                    "tok/min" => (sf!(32, "{}", count(r.tok_min)), if r.tok_min > 0.0 { Style::fg(Color::Cyan) } else { Style::DIM }),
                    "tokens" => (sf!(32, "{}", count(r.tok)), Style::PLAIN),
                    "cpu%" => (r.cpu.map_or(sf!(32, "-"), |c| sf!(32, "{:.0}", zf(c))), super::pct_color(r.cpu)),
                    "cost" => (sf!(32, "{}", money(r.cost)), Style::fg(Color::Yellow)),
                    "age" => (if r.start > 0 { sf!(32, "{}", age(self.now - r.start)) } else { sf!(32, "-") }, Style::DIM),
                    "rss" => (r.rss.map_or(sf!(32, "-"), |m| sf!(32, "{}", &*human(m, ""))), Style::PLAIN),
                    "model" => (sf!(32, "{}", r.model), Style::DIM),
                    _ => (sf!(32, ""), Style::DIM),
                };
                let tl = ulen(&txt).min(*cw);
                let left = *name == "state" || *name == "model";
                let tx0 = if left { x + 1 } else { x + 1 + cw - tl };
                s.text(tx0, y, &txt, sty, tl);
                x += cw + 1;
            }
            y += 1;
        }
        // today per kind
        if !self.today.is_empty() && y + 1 < foot_y {
            s.repeat(0, y, '─', w, Style::DIM);
            s.text(2.min(w), y, " today ", Style::BOLD, w.saturating_sub(2));
            y += 1;
            for t in &self.today {
                if y >= foot_y.saturating_sub(limit_lines) || y >= foot_y {
                    break;
                }
                let line = sf!(128, "{:<8}{:>8} tokens  {:>7} out  {:>8}  {:.0} sessions", t.kind, count(t.tok), count(t.out), money(t.cost), zf(t.sessions));
                s.text(0, y, &line, Style::PLAIN, w);
                y += 1;
            }
        }
        if !self.limits.is_empty() && y < foot_y {
            let mut x = s.text(0, y, "limits ", Style::DIM, w);
            for (name, pct) in &self.limits {
                let t = sf!(48, "{name} {:.0}%  ", zf(*pct));
                x += s.text(x, y, &t, super::pct_color(Some(*pct)), w.saturating_sub(x));
            }
        }
        let foot = sf!(160, "a back · q quits · sort {} (t tok/min c cpu m mem n recent) · cost: logged or estimated", self.sort.name());
        s.text(0, foot_y, &foot, Style::DIM, w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &[u8] = br#"{"t":1796724000,"details":true,"kinds":["claude","codex"],
      "live":[{"kind":"claude","pid":42,"state":"working","model":"claude-opus-5-5","session":"s1","cwd":"/w/proj","repo":"/w/proj","worktree":"wt-a","title":"Made-up title","start":1796720000,"last":1796723990,"subagents":2,"procs":3,"cpu":12.5,"rss":314572800,"tok_min":4500,"in":10,"out":20,"cache_r":3000,"cache_w":40,"reason":0,"tok":3070,"cost":1.25},
              {"kind":"codex","pid":0,"state":"recent","model":"gpt-x","start":0,"last":1796723000,"subagents":0,"procs":0,"cpu":null,"rss":null,"tok_min":0,"tok":99,"cost":null}],
      "today":[{"kind":"claude","in":1,"out":2,"cache_r":3,"cache_w":4,"reason":0,"tok":10,"cost":0.5,"reqs":1,"sessions":1,"active_min":1}],
      "limits":[{"kind":"codex","name":"5h","used_pct":91.0,"resets_at":0,"ts":0}],
      "spark":[0,0,5,10,20,40,80,160,320,640],"days":[]}"#;

    fn row(s: &Screen, y: usize) -> String {
        s.back[y * s.w..(y + 1) * s.w].iter().map(|c| c.ch).collect()
    }

    #[test]
    fn draws_sessions_totals_and_limits_and_hides_repos_at_privacy_1() {
        let mut v = View::default();
        v.on_agents(ANSWER);
        assert_eq!(v.rows.len(), 2);
        assert_eq!(v.rows[0].kind, "claude", "busiest first");
        let mut s = Screen::default();
        s.resize(140, 12);
        v.draw(&mut s, "box", true, Some(true));
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        assert!(row(&s, 0).starts_with("box · agents"), "{all}");
        assert!(all.contains("sessions 2 · working 1"), "{all}");
        assert!(all.contains("proj (wt-a) +2 · Made-up title"), "{all}");
        assert!(all.contains("4.5k"), "{all}");
        assert!(all.contains("$1.25"), "{all}");
        assert!(all.contains("codex 5h 91%"), "{all}");
        assert!(row(&s, 11).starts_with("a back"), "{all}");
        set_privacy_for_test(1);
        s.clear();
        v.draw(&mut s, "box", true, Some(true));
        let all: String = (0..s.h).map(|y| row(&s, y) + "\n").collect();
        set_privacy_for_test(0);
        assert!(!all.contains("proj") && !all.contains("Made-up"), "{all}");
        // sort keys
        assert!(v.on_key(b'n'));
        assert_eq!(v.rows[0].kind, "claude");
        assert!(!v.on_key(b'x'));
    }

    fn set_privacy_for_test(l: u8) {
        super::super::set_privacy(l);
    }

    /// Nothing is written outside the screen at any size, and the states
    /// without data say why.
    #[test]
    fn every_size_stays_inside_and_states_say_why() {
        let mut v = View::default();
        v.on_agents(ANSWER);
        for w in [1usize, 5, 12, 20, 33, 47, 60, 80, 99, 120, 200] {
            for h in [1usize, 2, 3, 5, 8, 13, 30] {
                let mut s = Screen::default();
                s.resize(w, h);
                v.draw(&mut s, "a-host-name", true, Some(true));
                assert_eq!(s.clipped, 0, "{w}x{h}");
            }
        }
        let mut s = Screen::default();
        s.resize(90, 6);
        View::default().draw(&mut s, "h", true, Some(false));
        assert!(row(&s, 2).contains("does not track coding agents"));
        s.clear();
        View::default().draw(&mut s, "h", false, None);
        assert!(row(&s, 2).contains("need a daemon"));
        s.clear();
        View::default().draw(&mut s, "h", true, Some(true));
        assert!(row(&s, 2).contains("loading"));
    }
}

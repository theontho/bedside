//! Adapters: one line of an agent's log -> usage events and session facts.
//!
//! Each agent kind has a cheap byte prefilter (lines that cannot hold usage or
//! session facts are skipped without parsing JSON) and a parser that reads the
//! few fields it needs. Only counts, model names, paths, ids and times are
//! kept: never prompt or response text. See docs/FORMAT.md ("Agent logs").
use super::prices;
use crate::json::{self, Value};

/// Agent kinds with an adapter. OpenCode keeps its sessions in SQLite
/// (`super::opencode`), not in a log these line parsers read.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Kind {
    Claude = 0,
    Codex = 1,
    Pi = 2,
    Copilot = 3,
    Agy = 4,
    OpenCode = 5,
}

pub const KINDS: [Kind; 6] = [Kind::Claude, Kind::Codex, Kind::Pi, Kind::Copilot, Kind::Agy, Kind::OpenCode];
pub const NKINDS: usize = KINDS.len();

impl Kind {
    pub fn name(self) -> &'static str {
        ["claude", "codex", "pi", "copilot", "agy", "opencode"][self as usize]
    }
    pub fn from_name(s: &str) -> Option<Kind> {
        KINDS.iter().copied().find(|k| k.name() == s)
    }
}

/// Token counts of one model response (or a sum of them). `inp` excludes
/// cached input; `out` includes reasoning, and `reason` is that part.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Usage {
    pub inp: u64,
    pub out: u64,
    pub cache_r: u64,
    pub cache_w: u64,
    pub reason: u64,
    /// USD: from the log, or estimated from the price table; None = unknown
    pub cost: Option<f64>,
}

impl Usage {
    pub fn tokens(&self) -> u64 {
        self.inp + self.out + self.cache_r + self.cache_w
    }
    pub fn add(&mut self, o: &Usage) {
        self.inp += o.inp;
        self.out += o.out;
        self.cache_r += o.cache_r;
        self.cache_w += o.cache_w;
        self.reason += o.reason;
        if let Some(c) = o.cost {
            self.cost = Some(self.cost.unwrap_or(0.0) + c);
        }
    }
}

/// One usage record of a log.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub ts: i64,
    pub model: String,
    pub usage: Usage,
}

/// A plan limit an agent wrote locally (Codex `rate_limits`).
#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    /// series suffix: "5h", "week", or "<minutes>m"
    pub name: String,
    pub used_pct: f64,
    pub resets_at: i64,
    pub ts: i64,
}

impl Limit {
    /// Its window has not reset yet (without a reset time: read in the
    /// last day).
    pub fn current(&self, now: i64) -> bool {
        if self.resets_at > 0 { self.resets_at > now } else { self.ts > now - 86400 }
    }
}

/// What a log has said about its session so far (persisted with the file
/// offset, so a restart resumes mid-file with the same context).
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Ctx {
    pub session: String,
    pub cwd: String,
    pub branch: String,
    pub model: String,
    pub title: String,
    /// a Claude subagent (sidechain) log
    pub sub: bool,
    /// last response keys seen (Claude splits one response over several
    /// lines that repeat its usage)
    pub last_ids: Vec<String>,
    /// Codex cumulative totals (input, cached, output, reasoning, cache write)
    pub tot: [u64; 5],
    /// highest sequence seen (Copilot accounting.sequence, agy step_index)
    pub seq: i64,
    /// session totals of this file
    pub sum: Usage,
    pub first_ts: i64,
    pub last_ts: i64,
}

/// What `parse_line` found besides usage events.
#[derive(Default, Debug)]
pub struct Found {
    pub events: Vec<Event>,
    pub limits: Vec<Limit>,
}

fn at<'a>(v: &'a Value, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v;
    for k in path {
        cur = cur.get(k)?;
    }
    Some(cur)
}

fn num(v: &Value, path: &[&str]) -> u64 {
    at(v, path).and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0).map_or(0, |x| x.min(1e15) as u64)
}

fn text<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    at(v, path).and_then(Value::as_str).unwrap_or("")
}

fn has(line: &[u8], pat: &[u8]) -> bool {
    line.windows(pat.len()).any(|w| w == pat)
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// "2026-12-08T10:11:12.345Z" (or "+02:00", or no zone = UTC) -> Unix seconds.
pub fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut t = days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se;
    // fraction, then the zone
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    match b.get(i) {
        Some(&c) if c == b'+' || c == b'-' => {
            let zh = n(i + 1..i + 3)?;
            let zm = if b.get(i + 3) == Some(&b':') { n(i + 4..i + 6)? } else { n(i + 3..i + 5).unwrap_or(0) };
            let off = zh * 3600 + zm * 60;
            t += if c == b'+' { -off } else { off };
        }
        _ => {}
    }
    Some(t)
}

/// A time field: ISO text, or Unix seconds / milliseconds as a number.
fn time_of(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Str(s) => parse_iso(s),
        Value::Num(x) if *x > 1e11 => Some((*x / 1000.0) as i64),
        Value::Num(x) if *x > 0.0 => Some(*x as i64),
        _ => None,
    }
}

fn set_if(dst: &mut String, src: &str) {
    if !src.is_empty() && dst != src {
        // paths and ids only; anything longer is not one
        *dst = crate::sys::str_prefix(src, 1024).to_string();
    }
}

/// Parse one complete line (without its newline) of a `kind` log.
pub fn parse_line(kind: Kind, line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    match kind {
        Kind::Claude => claude(line, ctx, out),
        Kind::Codex => codex(line, ctx, out),
        Kind::Pi => pi(line, ctx, out),
        Kind::Copilot => copilot(line, ctx, out),
        Kind::Agy => agy(line, ctx, out),
        Kind::OpenCode => {}
    }
}

fn parse(line: &[u8]) -> Option<Value> {
    let s = std::str::from_utf8(line).ok()?;
    json::parse(s).ok().filter(|v| matches!(v, Value::Obj(_)))
}

pub(super) fn push(ctx: &mut Ctx, out: &mut Found, ts: i64, model: &str, u: Usage) {
    if u.tokens() == 0 && u.cost.unwrap_or(0.0) == 0.0 {
        return;
    }
    set_if(&mut ctx.model, model);
    ctx.sum.add(&u);
    if ts > 0 {
        if ctx.first_ts == 0 || ts < ctx.first_ts {
            ctx.first_ts = ts;
        }
        ctx.last_ts = ctx.last_ts.max(ts);
    }
    out.events.push(Event { ts, model: ctx.model.clone(), usage: u });
}

/// Claude Code: `~/.claude/projects/<cwd-slug>/<session>.jsonl` and
/// `.../<session>/subagents/agent-<id>.jsonl`.
fn claude(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    if has(line, b"\"ai-title\"") || has(line, b"\"custom-title\"") {
        if let Some(v) = parse(line) {
            let custom = text(&v, &["customTitle"]);
            let t = if custom.is_empty() { text(&v, &["aiTitle"]) } else { custom };
            set_if(&mut ctx.title, crate::sys::str_prefix(t, 200));
        }
        return;
    }
    if !has(line, b"\"usage\"") || !has(line, b"\"assistant\"") {
        return;
    }
    let Some(v) = parse(line) else { return };
    if text(&v, &["type"]) != "assistant" {
        return;
    }
    set_if(&mut ctx.session, text(&v, &["sessionId"]));
    set_if(&mut ctx.cwd, text(&v, &["cwd"]));
    set_if(&mut ctx.branch, text(&v, &["gitBranch"]));
    if matches!(v.get("isSidechain"), Some(Value::Bool(true))) {
        ctx.sub = true;
    }
    let Some(m) = v.get("message") else { return };
    let Some(u) = m.get("usage") else { return };
    // one response is written as several lines (one per content block)
    // that all carry the same usage: count it once
    let key = format!("{}/{}", text(m, &["id"]), text(&v, &["requestId"]));
    if key.len() > 1 {
        if ctx.last_ids.contains(&key) {
            return;
        }
        ctx.last_ids.push(key);
        if ctx.last_ids.len() > 8 {
            ctx.last_ids.remove(0);
        }
    }
    let model = text(m, &["model"]);
    let cw = num(u, &["cache_creation_input_tokens"]);
    let cw_1h = num(u, &["cache_creation", "ephemeral_1h_input_tokens"]).min(cw);
    let mut us = Usage {
        inp: num(u, &["input_tokens"]),
        out: num(u, &["output_tokens"]),
        cache_r: num(u, &["cache_read_input_tokens"]),
        cache_w: cw,
        reason: num(u, &["output_tokens_details", "thinking_tokens"]),
        cost: None,
    };
    let fast = text(u, &["speed"]) == "fast";
    us.cost = prices::estimate(model, &us, cw_1h, fast);
    let ts = time_of(v.get("timestamp")).unwrap_or(0);
    push(ctx, out, ts, model, us);
}

/// Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`. Usage comes from
/// `token_count` events; their cumulative `total_token_usage` is diffed (a
/// repeated event adds nothing), with `last_token_usage` when the total
/// goes backwards.
fn codex(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    let meta = has(line, b"\"session_meta\"");
    let turn = has(line, b"\"turn_context\"");
    let tc = has(line, b"\"token_count\"");
    if !meta && !turn && !tc {
        return;
    }
    let Some(v) = parse(line) else { return };
    let ty = text(&v, &["type"]);
    let Some(p) = v.get("payload") else { return };
    let ts = time_of(v.get("timestamp")).unwrap_or(0);
    match ty {
        "session_meta" => {
            set_if(&mut ctx.session, text(p, &["id"]));
            set_if(&mut ctx.cwd, text(p, &["cwd"]));
            set_if(&mut ctx.branch, text(p, &["git", "branch"]));
            if matches!(p.get("source"), Some(Value::Obj(_))) && p.get("source").and_then(|s| s.get("subagent")).is_some() {
                ctx.sub = true;
            }
        }
        "turn_context" => {
            set_if(&mut ctx.model, text(p, &["model"]));
            set_if(&mut ctx.cwd, text(p, &["cwd"]));
        }
        "event_msg" if text(p, &["type"]) == "token_count" => {
            if let Some(rl) = p.get("rate_limits") {
                for k in ["primary", "secondary"] {
                    let Some(w) = rl.get(k).filter(|w| matches!(w, Value::Obj(_))) else { continue };
                    let Some(pct) = w.num_of("used_percent") else { continue };
                    // without its window the reading cannot be named
                    let mins = w.num_of("window_minutes").unwrap_or(0.0) as i64;
                    let name = match mins {
                        300 => "5h".to_string(),
                        10080 => "week".to_string(),
                        m if m > 0 => format!("{m}m"),
                        _ => continue,
                    };
                    out.limits.push(Limit { name, used_pct: pct, resets_at: w.num_of("resets_at").unwrap_or(0.0) as i64, ts });
                }
            }
            let Some(info) = p.get("info").filter(|i| matches!(i, Value::Obj(_))) else { return };
            let f = |o: &Value| {
                [
                    num(o, &["input_tokens"]),
                    num(o, &["cached_input_tokens"]),
                    num(o, &["output_tokens"]),
                    num(o, &["reasoning_output_tokens"]),
                    num(o, &["cache_write_input_tokens"]),
                ]
            };
            let d = match info.get("total_token_usage") {
                Some(t) => {
                    let now = f(t);
                    let back = now.iter().zip(&ctx.tot).any(|(a, b)| a < b);
                    let d = if back {
                        info.get("last_token_usage").map(f).unwrap_or_default()
                    } else {
                        [now[0] - ctx.tot[0], now[1] - ctx.tot[1], now[2] - ctx.tot[2], now[3] - ctx.tot[3], now[4] - ctx.tot[4]]
                    };
                    ctx.tot = now;
                    d
                }
                None => info.get("last_token_usage").map(f).unwrap_or_default(),
            };
            // input includes the cached part (OpenAI usage)
            let mut us = Usage { inp: d[0].saturating_sub(d[1]).saturating_sub(d[4]), out: d[2], cache_r: d[1], cache_w: d[4], reason: d[3], cost: None };
            let model = ctx.model.clone();
            us.cost = prices::estimate(&model, &us, 0, false);
            push(ctx, out, ts, &model, us);
        }
        _ => {}
    }
}

/// Pi (and oh-my-pi): `~/.pi/agent/sessions/<cwd-slug>/*.jsonl`; assistant
/// `message` lines carry `usage` with the cost Pi computed.
fn pi(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    let session = has(line, b"\"session\"");
    let usage = has(line, b"\"usage\"");
    let change = has(line, b"\"model_change\"");
    if !session && !usage && !change {
        return;
    }
    let Some(v) = parse(line) else { return };
    match text(&v, &["type"]) {
        "session" => {
            set_if(&mut ctx.session, text(&v, &["id"]));
            set_if(&mut ctx.cwd, text(&v, &["cwd"]));
        }
        "model_change" => {
            let m = text(&v, &["modelId"]);
            set_if(&mut ctx.model, if m.is_empty() { text(&v, &["model"]) } else { m });
        }
        "message" => {
            let Some(m) = v.get("message") else { return };
            let Some(u) = m.get("usage").filter(|u| matches!(u, Value::Obj(_))) else { return };
            let mut us = Usage {
                inp: num(u, &["input"]),
                out: num(u, &["output"]),
                cache_r: num(u, &["cacheRead"]),
                cache_w: num(u, &["cacheWrite"]),
                reason: num(u, &["reasoning"]),
                cost: at(u, &["cost", "total"]).and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0),
            };
            let model = text(m, &["model"]).to_string();
            if us.cost.is_none() {
                us.cost = prices::estimate(&model, &us, 0, false);
            }
            let ts = time_of(v.get("timestamp")).or_else(|| time_of(m.get("timestamp"))).unwrap_or(0);
            push(ctx, out, ts, &model, us);
        }
        _ => {}
    }
}

/// GitHub Copilot CLI: `~/.copilot/session-state/<session>/events.jsonl`.
/// Copilot bills in premium requests, not dollars: no cost.
fn copilot(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    let start = has(line, b"\"session.start\"");
    let rec = has(line, b"\"session.usage_record\"");
    let change = has(line, b"\"session.model_change\"");
    if !start && !rec && !change {
        return;
    }
    let Some(v) = parse(line) else { return };
    let Some(d) = v.get("data") else { return };
    match text(&v, &["type"]) {
        "session.start" => {
            set_if(&mut ctx.session, text(d, &["sessionId"]));
            set_if(&mut ctx.cwd, text(d, &["context", "cwd"]));
            set_if(&mut ctx.branch, text(d, &["context", "branch"]));
        }
        "session.model_change" => set_if(&mut ctx.model, text(d, &["newModel"])),
        "session.usage_record" => {
            let Some(u) = d.get("usage") else { return };
            if let Some(seq) = at(u, &["accounting", "sequence"]).and_then(Value::as_f64) {
                let seq = seq as i64;
                if seq <= ctx.seq {
                    return;
                }
                ctx.seq = seq;
            }
            let (cr, cw) = (num(u, &["cacheReadTokens"]), num(u, &["cacheWriteTokens"]));
            // inputTokens includes the cached and cache-written part
            let us = Usage {
                inp: num(u, &["inputTokens"]).saturating_sub(cr).saturating_sub(cw),
                out: num(u, &["outputTokens"]),
                cache_r: cr,
                cache_w: cw,
                reason: num(u, &["reasoningTokens"]),
                cost: None,
            };
            let ts = time_of(v.get("timestamp")).unwrap_or(0);
            let model = text(u, &["model"]).to_string();
            push(ctx, out, ts, &model, us);
        }
        _ => {}
    }
}

/// Antigravity CLI (`agy`): `brain/<conversation>/.system_generated/logs/
/// transcript_full.jsonl`. Model steps carry their tokens; `step_index`
/// orders them (a rewritten transcript adds nothing it already counted).
fn agy(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    if !has(line, b"\"input_tokens\"") && !has(line, b"\"output_tokens\"") {
        return;
    }
    let Some(v) = parse(line) else { return };
    if text(&v, &["source"]) != "MODEL" {
        return;
    }
    if let Some(step) = v.num_of("step_index") {
        let step = step as i64;
        if step <= ctx.seq {
            return;
        }
        ctx.seq = step;
    }
    let us = Usage {
        inp: num(&v, &["input_tokens"]),
        out: num(&v, &["output_tokens"]),
        cache_r: num(&v, &["cache_read_tokens"]),
        cache_w: 0,
        reason: num(&v, &["thinking_tokens"]),
        cost: None,
    };
    let model = text(&v, &["model"]).to_string();
    let ts = time_of(v.get("created_at")).unwrap_or(0);
    push(ctx, out, ts, &model, us);
}

// ---------------------------------------------------------------- persistence

/// The context as one JSON object (the state file keeps one per log).
pub fn ctx_json(c: &Ctx) -> String {
    let mut s = String::from("{");
    let q = json::quote;
    s += &format!("\"session\":{},\"cwd\":{},\"branch\":{},\"model\":{},\"title\":{}", q(&c.session), q(&c.cwd), q(&c.branch), q(&c.model), q(&c.title));
    s += &format!(",\"sub\":{},\"seq\":{},\"first\":{},\"last\":{}", c.sub, c.seq, c.first_ts, c.last_ts);
    s += ",\"ids\":[";
    for (i, k) in c.last_ids.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s += &q(k);
    }
    s += &format!("],\"tot\":[{},{},{},{},{}]", c.tot[0], c.tot[1], c.tot[2], c.tot[3], c.tot[4]);
    let u = &c.sum;
    s += &format!(",\"sum\":[{},{},{},{},{}]", u.inp, u.out, u.cache_r, u.cache_w, u.reason);
    match u.cost {
        Some(x) => s += &format!(",\"cost\":{x}"),
        None => s += ",\"cost\":null",
    }
    s.push('}');
    s
}

pub fn ctx_from_json(text: &str) -> Option<Ctx> {
    let v = json::parse(text).ok()?;
    let st = |k: &str| v.str_of(k).to_string();
    let n = |k: &str| v.num_of(k).unwrap_or(0.0) as i64;
    let arr5 = |k: &str| {
        let mut a = [0u64; 5];
        if let Some(x) = v.get(k).and_then(Value::as_arr) {
            for (d, e) in a.iter_mut().zip(x) {
                *d = e.as_f64().unwrap_or(0.0).max(0.0) as u64;
            }
        }
        a
    };
    let s = arr5("sum");
    Some(Ctx {
        session: st("session"),
        cwd: st("cwd"),
        branch: st("branch"),
        model: st("model"),
        title: st("title"),
        sub: matches!(v.get("sub"), Some(Value::Bool(true))),
        last_ids: v.get("ids").and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
        tot: arr5("tot"),
        seq: n("seq"),
        sum: Usage { inp: s[0], out: s[1], cache_r: s[2], cache_w: s[3], reason: s[4], cost: v.num_of("cost") },
        first_ts: n("first"),
        last_ts: n("last"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(kind: Kind, lines: &[&str]) -> (Ctx, Found) {
        let mut ctx = Ctx::default();
        let mut f = Found::default();
        for l in lines {
            parse_line(kind, l.as_bytes(), &mut ctx, &mut f);
        }
        (ctx, f)
    }

    #[test]
    fn iso_times() {
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso("2026-12-08T10:11:12.345Z"), Some(1796724672));
        assert_eq!(parse_iso("2026-12-08T12:11:12+02:00"), Some(1796724672));
        assert_eq!(parse_iso("2026-12-08T10:11:12"), Some(1796724672));
        assert_eq!(parse_iso("2026-13-08T10:11:12Z"), None);
        assert_eq!(parse_iso("yesterday"), None);
        assert_eq!(parse_iso("2026-12-08T10:1"), None);
    }

    /// One Claude response is split over several lines with the same usage:
    /// counted once. Titles are kept, other line types ignored.
    #[test]
    fn claude_split_responses_count_once() {
        let a = |id: &str, req: &str| {
            format!(
                r#"{{"type":"assistant","sessionId":"s-1","cwd":"/home/u/proj","gitBranch":"main","isSidechain":false,"timestamp":"2026-12-08T10:00:00Z","requestId":"{req}","message":{{"id":"{id}","model":"claude-opus-5-5","usage":{{"input_tokens":10,"output_tokens":200,"cache_read_input_tokens":1000,"cache_creation_input_tokens":300,"cache_creation":{{"ephemeral_1h_input_tokens":300}},"output_tokens_details":{{"thinking_tokens":50}}}},"content":[{{"type":"text","text":"made-up"}}]}}}}"#
            )
        };
        let l1 = a("msg_1", "req_1");
        let l2 = a("msg_2", "req_2");
        let (ctx, f) = run(
            Kind::Claude,
            &[
                r#"{"type":"user","message":{"role":"user","content":"x"},"cwd":"/home/u/proj"}"#,
                &l1,
                &l1,
                &l1,
                r#"{"type":"ai-title","aiTitle":"Fix the widget","sessionId":"s-1"}"#,
                &l2,
                &l2,
            ],
        );
        assert_eq!(f.events.len(), 2);
        let u = &f.events[0].usage;
        assert_eq!((u.inp, u.out, u.cache_r, u.cache_w, u.reason), (10, 200, 1000, 300, 50));
        // opus 5.5: $4 in, $20 out, $0.20 cache read, 1h writes at 2x input
        let want = (10.0 * 4.0 + 200.0 * 20.0 + 1000.0 * 0.2 + 300.0 * 8.0) / 1e6;
        assert!((u.cost.unwrap() - want).abs() < 1e-12, "{:?}", u.cost);
        assert_eq!(ctx.session, "s-1");
        assert_eq!(ctx.cwd, "/home/u/proj");
        assert_eq!(ctx.title, "Fix the widget");
        assert_eq!(ctx.model, "claude-opus-5-5");
        assert_eq!(ctx.sum.out, 400);
        assert_eq!(f.events[0].ts, 1796724000);
    }

    /// Codex: the cumulative total is diffed; a repeated event adds nothing;
    /// a total that goes back (a new thread) falls back to the last usage.
    #[test]
    fn codex_cumulative_vs_last_usage() {
        let tc = |tin: u64, tcached: u64, tout: u64, lin: u64, lout: u64| {
            format!(
                r#"{{"timestamp":"2026-12-08T10:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{tin},"cached_input_tokens":{tcached},"output_tokens":{tout},"reasoning_output_tokens":0,"total_tokens":0}},"last_token_usage":{{"input_tokens":{lin},"cached_input_tokens":0,"output_tokens":{lout},"reasoning_output_tokens":0}}}},"rate_limits":{{"primary":{{"used_percent":12.5,"window_minutes":300,"resets_at":1796730000}},"secondary":{{"used_percent":40.0,"window_minutes":10080,"resets_at":1797000000}}}}}}}}"#
            )
        };
        let (ctx, f) = run(
            Kind::Codex,
            &[
                r#"{"timestamp":"2026-12-08T09:59:00Z","type":"session_meta","payload":{"id":"th-1","cwd":"/home/u/repo","source":"cli"}}"#,
                r#"{"timestamp":"2026-12-08T09:59:01Z","type":"turn_context","payload":{"model":"gpt-test","cwd":"/home/u/repo"}}"#,
                &tc(1000, 800, 50, 1000, 50),
                &tc(1000, 800, 50, 1000, 50),
                &tc(1500, 1200, 80, 500, 30),
                &tc(100, 0, 10, 100, 10),
                r#"{"timestamp":"2026-12-08T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":null}}"#,
            ],
        );
        let ev: Vec<(u64, u64, u64)> = f.events.iter().map(|e| (e.usage.inp, e.usage.cache_r, e.usage.out)).collect();
        assert_eq!(ev, [(200, 800, 50), (100, 400, 30), (100, 0, 10)]);
        assert!(f.events.iter().all(|e| e.model == "gpt-test" && e.usage.cost.is_none()));
        assert_eq!(ctx.cwd, "/home/u/repo");
        assert_eq!(ctx.session, "th-1");
        let lim: Vec<(&str, f64)> = f.limits.iter().map(|l| (l.name.as_str(), l.used_pct)).collect();
        assert_eq!(&lim[..2], [("5h", 12.5), ("week", 40.0)]);
    }

    #[test]
    fn pi_copilot_agy_lines() {
        let (ctx, f) = run(
            Kind::Pi,
            &[
                r#"{"type":"session","version":3,"id":"p-1","timestamp":"2026-12-08T10:00:00.000Z","cwd":"/home/u/p"}"#,
                r#"{"type":"message","id":"m1","timestamp":"2026-12-08T10:00:05.000Z","message":{"role":"assistant","model":"some-model","provider":"x","usage":{"input":100,"output":20,"cacheRead":300,"cacheWrite":0,"reasoning":5,"totalTokens":420,"cost":{"total":0.0125}}}}"#,
                r#"{"type":"message","id":"m2","message":{"role":"user","content":[{"type":"text","text":"usage"}]}}"#,
            ],
        );
        assert_eq!(f.events.len(), 1);
        assert_eq!(f.events[0].usage.cost, Some(0.0125));
        assert_eq!((ctx.session.as_str(), ctx.cwd.as_str()), ("p-1", "/home/u/p"));

        let rec = |seq: u32| {
            format!(r#"{{"type":"session.usage_record","timestamp":"2026-12-08T10:00:00Z","data":{{"usage":{{"model":"m-x","inputTokens":1000,"outputTokens":10,"cacheReadTokens":600,"cacheWriteTokens":300,"reasoningTokens":4,"cost":1.0,"accounting":{{"sequence":{seq}}}}}}}}}"#)
        };
        let (ctx, f) = run(
            Kind::Copilot,
            &[r#"{"type":"session.start","data":{"sessionId":"c-1","context":{"cwd":"/home/u/c","branch":"dev"}},"timestamp":"2026-12-08T09:00:00Z"}"#, &rec(1), &rec(1), &rec(2)],
        );
        assert_eq!(f.events.len(), 2, "sequence dedupes");
        assert_eq!((f.events[0].usage.inp, f.events[0].usage.cache_r, f.events[0].usage.cache_w), (100, 600, 300));
        assert_eq!(f.events[0].usage.cost, None);
        assert_eq!(ctx.cwd, "/home/u/c");

        let step = |i: u32| format!(r#"{{"step_index":{i},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-08T10:00:00Z","model":"g-1","input_tokens":50,"cache_read_tokens":70,"output_tokens":9,"tool_calls":[]}}"#);
        let (_, f) = run(Kind::Agy, &[&step(1), r#"{"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","input_tokens":5}"#, &step(3), &step(3), &step(2)]);
        assert_eq!(f.events.len(), 2, "step_index dedupes and orders");
        assert_eq!(f.events[0].usage.tokens(), 129);
    }

    #[test]
    fn broken_lines_are_skipped() {
        let (ctx, f) = run(Kind::Claude, &[r#"{"type":"assistant","usage":"#, "\u{0}\u{1}", r#"["assistant","usage"]"#, ""]);
        assert!(f.events.is_empty());
        assert_eq!(ctx, Ctx::default());
    }

    #[test]
    fn ctx_round_trips() {
        let c = Ctx {
            session: "s".into(),
            cwd: "/a \"b\"\tc".into(),
            model: "m".into(),
            sub: true,
            last_ids: vec!["x/y".into()],
            tot: [1, 2, 3, 4, 5],
            seq: 7,
            sum: Usage { inp: 1, out: 2, cache_r: 3, cache_w: 4, reason: 5, cost: Some(0.5) },
            first_ts: 10,
            last_ts: 20,
            ..Ctx::default()
        };
        assert_eq!(ctx_from_json(&ctx_json(&c)), Some(c));
    }
}

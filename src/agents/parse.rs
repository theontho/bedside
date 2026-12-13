//! Adapters: one line of an agent's log -> usage events and session facts.
//!
//! Each agent kind has a cheap byte prefilter (lines that cannot hold usage or
//! session facts are skipped without parsing JSON) and a parser that reads the
//! few fields it needs. Only counts, model names, paths, ids and times are
//! kept: never prompt or response text. See docs/FORMAT.md ("Agent logs").
use super::prices;
use crate::json::{self, Value};
use crate::timeutil::parse_iso;
#[allow(unused_imports)]
pub(crate) use crate::timeutil::{civil_from_days, days_from_civil};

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
    Grok = 6,
}

pub const KINDS: [Kind; 7] = [Kind::Claude, Kind::Codex, Kind::Pi, Kind::Copilot, Kind::Agy, Kind::OpenCode, Kind::Grok];
pub const NKINDS: usize = KINDS.len();

impl Kind {
    pub fn name(self) -> &'static str {
        ["claude", "codex", "pi", "copilot", "agy", "opencode", "grok"][self as usize]
    }
    pub fn from_name(s: &str) -> Option<Kind> {
        KINDS.iter().copied().find(|k| k.name() == s)
    }
}

/// Tokens by the kinds a token rate can count: input (fresh input and
/// cache writes), cached input (cache reads), output.
pub type Tk = [u64; 3];

// Token sums saturate: counts come from agent logs, and an overflow would
// abort the daemon (release builds check overflow and abort on panic).

/// Tokens of `t` that a rate counts: `skip` is the `g` request's flags,
/// whose `proto::AGENTS_SKIP_*` bits leave a kind out.
pub fn counted(t: &Tk, skip: u8) -> u64 {
    use crate::proto::{AGENTS_SKIP_CACHED, AGENTS_SKIP_INPUT, AGENTS_SKIP_OUTPUT};
    [(AGENTS_SKIP_INPUT, t[0]), (AGENTS_SKIP_CACHED, t[1]), (AGENTS_SKIP_OUTPUT, t[2])]
        .iter()
        .filter(|(b, _)| skip & b == 0)
        .fold(0, |a, (_, v)| a.saturating_add(*v))
}

pub fn tk_add(a: &mut Tk, b: &Tk) {
    for (x, y) in a.iter_mut().zip(b) {
        *x = x.saturating_add(*y);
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
        self.inp.saturating_add(self.out).saturating_add(self.cache_r).saturating_add(self.cache_w)
    }
    /// The three kinds a rate can count (`Tk`).
    pub fn tk(&self) -> Tk {
        [self.inp.saturating_add(self.cache_w), self.cache_r, self.out]
    }
    pub fn add(&mut self, o: &Usage) {
        self.inp = self.inp.saturating_add(o.inp);
        self.out = self.out.saturating_add(o.out);
        self.cache_r = self.cache_r.saturating_add(o.cache_r);
        self.cache_w = self.cache_w.saturating_add(o.cache_w);
        self.reason = self.reason.saturating_add(o.reason);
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
    /// Claude: estimated cost per model counted from this file
    pub costs: Vec<(String, f64)>,
    /// Claude: the last `cost-state` line's cost per model (checked by
    /// `prices::check_logged`), for the whole session with its subagents
    pub logged: Vec<(String, f64)>,
    /// Claude: what the logged cost has added to the estimate, per model
    pub adj: Vec<(String, f64)>,
    /// `logged` changed and is not yet reconciled
    pub pending: bool,
    /// Claude: a session that continues another one (moved to the
    /// background): its logged cost includes the other session's
    pub foreign: bool,
    /// Claude: a turn is in progress (the last entry is the user's prompt or
    /// a tool result the model has not answered yet, or a response that
    /// called a tool): the session is working even while its log is quiet
    /// (a long generation, a long tool run). Codex, pi, Copilot, Grok and
    /// OpenCode have their own events for it (see each adapter).
    pub turn_open: bool,
    /// Copilot: subagents started and not finished yet (they run in the
    /// background and log into the session's own log)
    pub bg: u32,
}

/// Add `x` to the entry for `model`.
pub fn add_to(list: &mut Vec<(String, f64)>, model: &str, x: f64) {
    match list.iter_mut().find(|(m, _)| m == model) {
        Some((_, v)) => *v += x,
        None => list.push((model.to_string(), x)),
    }
}

pub fn get_of(list: &[(String, f64)], model: &str) -> f64 {
    list.iter().find(|(m, _)| m == model).map_or(0.0, |(_, v)| *v)
}

/// Claude responses counted so far, across all logs (a key's hash -> the
/// response's time). A forked subagent, a resumed subagent and a session
/// moved to the background start with a copy of earlier responses (same
/// message and request ids); those copies are not counted again. Kept for
/// `SEEN_SECS`.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Seen {
    pub keys: std::collections::HashMap<u64, i64>,
    /// keys added since the seen file was last written (appended to it)
    pub fresh: Vec<(u64, i64)>,
    /// keys first counted in a session that continues another one (moved
    /// to the background): its log can be read before the one it copied
    /// from, whose cost estimate still needs them (`claude`). Not saved.
    pub foreign: std::collections::HashSet<u64>,
}

/// How long a response key is remembered.
pub const SEEN_SECS: i64 = 7 * 86400;

impl Seen {
    /// FNV-1a: stable across builds (the keys are saved).
    pub fn hash(key: &str) -> u64 {
        key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
    }
    /// True when `key` was not counted yet (and is now).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn first(&mut self, key: &str, ts: i64) -> bool {
        self.first_hash(Self::hash(key), ts)
    }
    /// True when response hash `h` was not counted yet (and is now).
    pub fn first_hash(&mut self, h: u64, ts: i64) -> bool {
        match self.keys.entry(h) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(ts);
                self.fresh.push((h, ts));
                true
            }
        }
    }
    /// Forget keys older than `before`; true when some were.
    pub fn prune(&mut self, before: i64) -> bool {
        let n = self.keys.len();
        self.keys.retain(|_, ts| *ts >= before);
        let keys = &self.keys;
        self.foreign.retain(|h| keys.contains_key(h));
        self.keys.len() != n
    }
}

/// What `parse_line` found besides usage events.
#[derive(Default, Debug)]
pub struct Found {
    pub events: Vec<Event>,
    pub limits: Vec<Limit>,
    /// Claude responses counted from another log, as (number of `events`
    /// before it, time): they count nothing here, but the log's last active
    /// minute moves on to theirs as if they did, so the minutes come out
    /// the same whichever copy is read first (`Tracker::account`)
    pub copied: Vec<(usize, i64)>,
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

/// A logged cost in USD: finite and not negative, else unknown. Capped
/// like `num`, so sums of costs stay finite.
fn cost_of(x: Option<f64>) -> Option<f64> {
    x.filter(|c| c.is_finite() && *c >= 0.0).map(|c| c.min(1e12))
}

/// How a vendor's input count relates to its cache counts.
#[derive(Clone, Copy)]
enum Input {
    /// fresh input only (Anthropic usage)
    Fresh,
    /// includes cache reads
    WithReads,
    /// includes cache reads and cache writes (OpenAI usage)
    WithCache,
}

/// Where a vendor's usage object keeps each token count, in `Ctx::tot`
/// order: input, cache read, output, reasoning, cache write. An empty path:
/// the vendor has no such count.
struct UsageKeys {
    paths: [&'static [&'static str]; 5],
    input: Input,
}

const CLAUDE_KEYS: UsageKeys = UsageKeys {
    paths: [
        &["input_tokens"],
        &["cache_read_input_tokens"],
        &["output_tokens"],
        &["output_tokens_details", "thinking_tokens"],
        &["cache_creation_input_tokens"],
    ],
    input: Input::Fresh,
};
const CODEX_KEYS: UsageKeys = UsageKeys {
    paths: [&["input_tokens"], &["cached_input_tokens"], &["output_tokens"], &["reasoning_output_tokens"], &["cache_write_input_tokens"]],
    input: Input::WithCache,
};
const PI_KEYS: UsageKeys = UsageKeys { paths: [&["input"], &["cacheRead"], &["output"], &["reasoning"], &["cacheWrite"]], input: Input::Fresh };
const COPILOT_KEYS: UsageKeys =
    UsageKeys { paths: [&["inputTokens"], &["cacheReadTokens"], &["outputTokens"], &["reasoningTokens"], &["cacheWriteTokens"]], input: Input::WithCache };
const AGY_KEYS: UsageKeys =
    UsageKeys { paths: [&["input_tokens"], &["cache_read_tokens"], &["output_tokens"], &["thinking_tokens"], &[]], input: Input::Fresh };
const GROK_KEYS: UsageKeys =
    UsageKeys { paths: [&["inputTokens"], &["cachedReadTokens"], &["outputTokens"], &["reasoningTokens"], &["cacheCreationTokens"]], input: Input::WithReads };

impl UsageKeys {
    /// The counts of `v`, in `Ctx::tot` order (missing or invalid: 0).
    fn counts(&self, v: &Value) -> [u64; 5] {
        self.paths.map(|p| if p.is_empty() { 0 } else { num(v, p) })
    }

    /// `Usage` (without a cost) of counts in `Ctx::tot` order.
    fn usage_of(&self, c: [u64; 5]) -> Usage {
        let inp = match self.input {
            Input::Fresh => c[0],
            Input::WithReads => c[0].saturating_sub(c[1]),
            Input::WithCache => c[0].saturating_sub(c[1]).saturating_sub(c[4]),
        };
        Usage { inp, out: c[2], cache_r: c[1], cache_w: c[4], reason: c[3], cost: None }
    }

    fn usage(&self, v: &Value) -> Usage {
        self.usage_of(self.counts(v))
    }
}

fn text<'a>(v: &'a Value, path: &[&str]) -> &'a str {
    at(v, path).and_then(Value::as_str).unwrap_or("")
}

/// Byte-substring search. Eight candidate starts at a time (SWAR): a start
/// is checked only where both the first and the last byte of `pat` match.
/// Anchoring `libc::memchr` on one byte stopped every few dozen bytes on
/// JSON text (letters and `"` are dense) and ran at a third of this speed.
fn has(line: &[u8], pat: &[u8]) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let m = pat.len();
    if m == 0 {
        return true;
    }
    if line.len() < m {
        return false;
    }
    let last = line.len() - m; // the last possible start
    let (first_b, last_b) = (LO * pat[0] as u64, LO * pat[m - 1] as u64);
    let word = |i: usize| u64::from_le_bytes(line[i..i + 8].try_into().unwrap());
    let mut i = 0;
    while i + 8 <= last + 1 {
        // zero bytes of x: starts i+k whose first and last bytes both match
        let x = (word(i) ^ first_b) | (word(i + m - 1) ^ last_b);
        // marks every zero byte (and maybe a byte above one: checked anyway)
        let mut z = x.wrapping_sub(LO) & !x & HI;
        while z != 0 {
            let k = (z.trailing_zeros() / 8) as usize;
            if &line[i + k..i + k + m] == pat {
                return true;
            }
            z &= z - 1;
        }
        i += 8;
    }
    (i..=last).any(|i| line[i] == pat[0] && &line[i..i + m] == pat)
}

/// A time field: ISO text, or Unix seconds / milliseconds as a number.
/// A time more than a day ahead is rejected (the caller falls back to the
/// file's mtime): it would make day rows and sparkline minutes that are
/// never pruned.
fn time_of(v: Option<&Value>) -> Option<i64> {
    let t = match v? {
        Value::Str(s) => parse_iso(s),
        Value::Num(x) if *x > 1e11 => Some((*x / 1000.0) as i64),
        Value::Num(x) if *x > 0.0 => Some(*x as i64),
        _ => None,
    }?;
    (t <= crate::sys::now() + 86400).then_some(t)
}

fn set_if(dst: &mut String, src: &str) {
    if !src.is_empty() && dst != src {
        // paths and ids only; anything longer is not one
        *dst = crate::sys::str_prefix(src, 1024).to_string();
    }
}

/// Parse one complete line (without its newline) of a `kind` log.
/// `seen` holds the Claude responses counted from every log.
pub fn parse_line(kind: Kind, line: &[u8], ctx: &mut Ctx, seen: &mut Seen, out: &mut Found) {
    match kind {
        Kind::Claude => claude(line, ctx, seen, out),
        Kind::Codex => codex(line, ctx, out),
        Kind::Pi => pi(line, ctx, out),
        Kind::Copilot => copilot(line, ctx, out),
        Kind::Agy => agy(line, ctx, out),
        Kind::Grok => grok(line, ctx),
        Kind::OpenCode => {}
    }
}

fn parse(line: &[u8]) -> Option<Value> {
    let s = std::str::from_utf8(line).ok()?;
    json::parse(s).ok().filter(|v| matches!(v, Value::Obj(_)))
}

fn parse_filtered(line: &[u8], keep: impl FnMut(usize, &str) -> bool) -> Option<Value> {
    let s = std::str::from_utf8(line).ok()?;
    json::parse_filtered(s, keep).ok().filter(|v| matches!(v, Value::Obj(_)))
}

/// Top-level `"type"` string when the line starts with `{"type":"<plain>"`.
/// Because `Value::get` returns the first member with a key, this is always
/// the exact top-level type (None when escaped or another key comes first).
fn prefix_type(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"{\"type\":\"")?;
    let lim = rest.len().min(64);
    for (i, &b) in rest[..lim].iter().enumerate() {
        if b == b'"' {
            return Some(&rest[..i]);
        }
        if b == b'\\' {
            return None;
        }
    }
    None
}

/// Top-level `"type"` string when the line starts with
/// `{"timestamp":"<plain>","type":"<plain>"` (Codex JSONL layout).
fn codex_prefix_type(line: &[u8]) -> Option<&[u8]> {
    let rest = line.strip_prefix(b"{\"timestamp\":\"")?;
    let lim = rest.len().min(48);
    let mut end = None;
    for (i, &b) in rest[..lim].iter().enumerate() {
        if b == b'"' {
            end = Some(i);
            break;
        }
        if b == b'\\' {
            return None;
        }
    }
    let after = rest[end? + 1..].strip_prefix(b",\"type\":\"")?;
    let alim = after.len().min(64);
    for (i, &b) in after[..alim].iter().enumerate() {
        if b == b'"' {
            return Some(&after[..i]);
        }
        if b == b'\\' {
            return None;
        }
    }
    None
}

/// Widen the log's first and last response times to `ts`.
fn span(ctx: &mut Ctx, ts: i64) {
    if ts > 0 {
        if ctx.first_ts == 0 || ts < ctx.first_ts {
            ctx.first_ts = ts;
        }
        ctx.last_ts = ctx.last_ts.max(ts);
    }
}

pub(super) fn push(ctx: &mut Ctx, out: &mut Found, ts: i64, model: &str, u: Usage) {
    if u.tokens() == 0 && u.cost.unwrap_or(0.0) == 0.0 {
        return;
    }
    set_if(&mut ctx.model, model);
    ctx.sum.add(&u);
    span(ctx, ts);
    out.events.push(Event { ts, model: ctx.model.clone(), usage: u });
}

/// Claude Code: `~/.claude/projects/<cwd-slug>/<session>.jsonl` and
/// `.../<session>/subagents/agent-<id>.jsonl`.
///
/// Cost: each response is estimated from its tokens (`prices`). At exit
/// Claude Code writes a `cost-state` line with the session's running cost per
/// model, subagents and calls that leave no response in the log (titles,
/// summaries, compaction) included. That logged figure is preferred: once the
/// session's logs are read, the tracker adds to each model's estimate what the
/// logged cost has beyond it (`Tracker::reconcile`). It never lowers the
/// estimate: some Claude Code versions logged less than the session's own
/// responses cost. A session that continues another one (`derived-from`, other
/// than after /clear or as a subprocess) logs the other session's cost too;
/// its figure is not used.
fn claude(line: &[u8], ctx: &mut Ctx, seen: &mut Seen, out: &mut Found) {
    let head = &line[..line.len().min(512)];
    if let Some(ty) = prefix_type(line) {
        match ty {
            b"ai-title" | b"custom-title" => {
                if let Some(v) = parse(line) {
                    let custom = text(&v, &["customTitle"]);
                    let t = if custom.is_empty() { text(&v, &["aiTitle"]) } else { custom };
                    set_if(&mut ctx.title, crate::sys::str_prefix(t, 200));
                }
                return;
            }
            b"cost-state" | b"derived-from" => {
                if let Some(v) = parse(line) {
                    claude_meta(&v, ctx);
                }
                return;
            }
            b"user" => {
                if has(head, b"\"type\":\"user\",\"message\"") {
                    ctx.turn_open = !has(line, b"[Request interrupted by user");
                }
                return;
            }
            b"assistant" => {
                if !has(line, b"\"usage\"") {
                    return;
                }
            }
            _ => return,
        }
    } else {
        // a user entry (prompt or tool result) opens a turn; an interrupted
        // one ends it. The top-level type comes before the message, so the
        // line's start tells (without parsing a large tool result).
        if has(head, b"\"type\":\"user\",\"message\"") {
            ctx.turn_open = !has(line, b"[Request interrupted by user");
            return;
        }
        // parentUuid-first attachment/system/progress lines never carry
        // assistant usage, titles or cost-state; skip without scanning huge bodies.
        if line.starts_with(b"{\"parentUuid\":")
            && (has(head, b",\"type\":\"attachment\",") || has(head, b",\"type\":\"system\",") || has(head, b",\"type\":\"progress\","))
        {
            return;
        }
        let known_assistant = has(head, b"\"type\":\"assistant\"");
        if !known_assistant {
            if has(line, b"\"ai-title\"") || has(line, b"\"custom-title\"") {
                if let Some(v) = parse(line) {
                    let custom = text(&v, &["customTitle"]);
                    let t = if custom.is_empty() { text(&v, &["aiTitle"]) } else { custom };
                    set_if(&mut ctx.title, crate::sys::str_prefix(t, 200));
                }
                return;
            }
            if has(line, b"\"cost-state\"") || has(line, b"\"derived-from\"") {
                if let Some(v) = parse(line) {
                    claude_meta(&v, ctx);
                }
                return;
            }
        }
        if !has(line, b"\"usage\"") || (!known_assistant && !has(line, b"\"assistant\"")) {
            return;
        }
    }
    let Some(v) = parse_filtered(line, |d, k| match d {
        0 => matches!(k, "type" | "sessionId" | "cwd" | "gitBranch" | "isSidechain" | "timestamp" | "requestId" | "message"),
        1 => matches!(k, "id" | "model" | "stop_reason" | "usage"),
        _ => true,
    }) else {
        return;
    };
    if text(&v, &["type"]) != "assistant" {
        return;
    }
    // every line of a response carries its stop reason: a tool call keeps
    // the turn open, anything else (end_turn, max_tokens, ...) ends it
    if let Some(m) = v.get("message") {
        match text(m, &["stop_reason"]) {
            "" => {}
            "tool_use" => ctx.turn_open = true,
            _ => ctx.turn_open = false,
        }
    }
    set_if(&mut ctx.session, text(&v, &["sessionId"]));
    set_if(&mut ctx.cwd, text(&v, &["cwd"]));
    set_if(&mut ctx.branch, text(&v, &["gitBranch"]));
    if matches!(v.get("isSidechain"), Some(Value::Bool(true))) {
        ctx.sub = true;
    }
    let Some(m) = v.get("message") else { return };
    let Some(u) = m.get("usage") else { return };
    let ts = time_of(v.get("timestamp")).unwrap_or(0);
    // one response is written as several lines (one per content block)
    // that all carry the same usage: count it once, and only in the first
    // log it is seen in (forks and background sessions copy earlier ones)
    let key = format!("{}/{}", text(m, &["id"]), text(&v, &["requestId"]));
    let model = text(m, &["model"]);
    if key.len() > 1 {
        if ctx.last_ids.contains(&key) {
            return;
        }
        let h = Seen::hash(&key);
        let first = seen.first_hash(h, ts);
        ctx.last_ids.push(key);
        if ctx.last_ids.len() > 8 {
            ctx.last_ids.remove(0);
        }
        if !first {
            // a session's own log (not a subagent's, not a continuation's)
            // holds only its own responses, counted here or not: its last
            // one dates the logged cost (`Tracker::reconcile`), whichever
            // log was read first
            if !ctx.sub && !ctx.foreign {
                span(ctx, ts);
            }
            // counted from a session moved to the background, read first:
            // still this session's own response, in the estimate its logged
            // cost is reconciled with (else that would count it again)
            if !ctx.sub
                && !ctx.foreign
                && seen.foreign.contains(&h)
                && let Some(c) = claude_usage(model, u).cost
            {
                add_to(&mut ctx.costs, model, c);
            }
            out.copied.push((out.events.len(), ts));
            return;
        }
        if ctx.foreign {
            seen.foreign.insert(h);
        }
    }
    let us = claude_usage(model, u);
    if let Some(c) = us.cost {
        add_to(&mut ctx.costs, model, c);
    }
    push(ctx, out, ts, model, us);
}

/// A Claude response's tokens and estimated cost.
fn claude_usage(model: &str, u: &Value) -> Usage {
    let mut us = CLAUDE_KEYS.usage(u);
    let x = prices::Extra {
        cw_1h: num(u, &["cache_creation", "ephemeral_1h_input_tokens"]).min(us.cache_w),
        fast: text(u, &["speed"]) == "fast",
        web_searches: num(u, &["server_tool_use", "web_search_requests"]),
        us_only: text(u, &["inference_geo"]) == "us",
    };
    us.cost = prices::estimate_with(model, &us, &x);
    us
}

/// `derived-from` and `cost-state` lines of a Claude session log.
fn claude_meta(v: &Value, ctx: &mut Ctx) {
    let sid = text(v, &["sessionId"]);
    match text(v, &["type"]) {
        "derived-from" => {
            let other = |s: &Value| text(s, &["id"]) != sid && !matches!(text(s, &["via"]), "clear" | "subprocess");
            if v.get("sessions").and_then(Value::as_arr).unwrap_or(&[]).iter().any(other) {
                ctx.foreign = true;
            }
        }
        "cost-state" => {
            let unknown = matches!(v.get("hasUnknownModelCost"), Some(Value::Bool(true)));
            if ctx.sub || unknown || sid.is_empty() || (!ctx.session.is_empty() && sid != ctx.session) {
                return;
            }
            let Some(Value::Obj(models)) = v.get("modelUsage") else { return };
            let mut logged = Vec::new();
            for (model, mu) in models {
                let Some(cost) = cost_of(mu.num_of("costUSD")) else { continue };
                let n = |k: &str| num(mu, &[k]);
                // older lines have no 5m/1h split: their cost stands as logged
                let t = mu.get("cacheCreationEphemeral1hInputTokens").map(|_| {
                    [
                        n("inputTokens"),
                        n("outputTokens"),
                        n("cacheReadInputTokens"),
                        n("cacheCreationEphemeral5mInputTokens"),
                        n("cacheCreationEphemeral1hInputTokens"),
                    ]
                });
                logged.push((model.clone(), prices::check_logged(model, t, n("webSearchRequests"), cost)));
            }
            set_if(&mut ctx.session, sid);
            if logged != ctx.logged {
                ctx.logged = logged;
                ctx.pending = true;
            }
        }
        _ => {}
    }
}

/// Codex: `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`. Usage comes from
/// `token_count` events; their cumulative `total_token_usage` is diffed (a
/// repeated event adds nothing), with `last_token_usage` when the total
/// goes backwards.
fn codex(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    // a turn: `task_started` until `task_complete` or `turn_aborted`
    // (interrupted); these lines are short, the prefix tells
    let head = &line[..line.len().min(160)];
    if let Some(ty) = codex_prefix_type(line).or_else(|| prefix_type(line)) {
        match ty {
            b"event_msg" => {
                if has(head, b"{\"type\":\"task_started\"") {
                    ctx.turn_open = true;
                    return;
                }
                if has(head, b"{\"type\":\"task_complete\"") || has(head, b"{\"type\":\"turn_aborted\"") {
                    ctx.turn_open = false;
                    return;
                }
                if !has(line, b"\"token_count\"") {
                    return;
                }
            }
            b"turn_context" | b"session_meta" => {}
            _ => return,
        }
    } else {
        if has(head, b"\"type\":\"event_msg\"") {
            if has(head, b"{\"type\":\"task_started\"") {
                ctx.turn_open = true;
                return;
            }
            if has(head, b"{\"type\":\"task_complete\"") || has(head, b"{\"type\":\"turn_aborted\"") {
                ctx.turn_open = false;
                return;
            }
        }
        if !has(line, b"\"token_count\"") && !has(line, b"\"turn_context\"") && !has(line, b"\"session_meta\"") {
            return;
        }
    }
    let Some(v) = parse_filtered(line, |d, k| match d {
        0 => matches!(k, "type" | "timestamp" | "payload"),
        1 => matches!(k, "id" | "cwd" | "git" | "source" | "model" | "type" | "rate_limits" | "info"),
        _ => true,
    }) else {
        return;
    };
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
                    // 1e999 parses as infinity: written into the `g` answer as `inf`,
                    // which is not JSON
                    let Some(pct) = w.num_of("used_percent").filter(|p| p.is_finite()) else { continue };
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
            let f = |o: &Value| CODEX_KEYS.counts(o);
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
            let mut us = CODEX_KEYS.usage_of(d);
            let model = ctx.model.clone();
            us.cost = prices::estimate(&model, &us, 0, false);
            push(ctx, out, ts, &model, us);
        }
        _ => {}
    }
}

/// Pi (and oh-my-pi): `~/.pi/agent/sessions/<cwd-slug>/*.jsonl`; assistant
/// `message` lines carry `usage` with the cost Pi computed.
///
/// A turn is open from the user's prompt (or a tool result) until a
/// response that does not call a tool (`stopReason` other than `toolUse`:
/// `stop`, `length`, `error`, `aborted`). A subagent's log (`session` line
/// with a `parentSession`, the parent's log path) joins its parent's
/// session, whose id ends the parent's file name.
fn pi(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    // the role comes right after the entry's id, parent and time: the
    // line's start tells (without parsing a large tool result)
    let head = &line[..line.len().min(256)];
    if has(head, b"{\"type\":\"message\"") && (has(head, b"\"message\":{\"role\":\"user\"") || has(head, b"\"message\":{\"role\":\"toolResult\"")) {
        ctx.turn_open = true;
        return;
    }
    if !has(line, b"\"usage\"") && !has(line, b"\"session\"") && !has(line, b"\"model_change\"") {
        return;
    }
    let Some(v) = parse_filtered(line, |d, k| match d {
        0 => matches!(k, "type" | "id" | "parentSession" | "cwd" | "modelId" | "model" | "timestamp" | "message"),
        1 => matches!(k, "role" | "stopReason" | "usage" | "model" | "timestamp"),
        _ => true,
    }) else {
        return;
    };
    match text(&v, &["type"]) {
        "session" => {
            let parent = text(&v, &["parentSession"]);
            if parent.is_empty() {
                set_if(&mut ctx.session, text(&v, &["id"]));
            } else {
                // `.../<time>_<id>.jsonl`
                let stem = parent.rsplit(['/', '\\']).next().unwrap_or("").trim_end_matches(".jsonl");
                let id = stem.rsplit_once('_').map_or(stem, |(_, id)| id);
                ctx.sub = true;
                set_if(&mut ctx.session, if id.is_empty() { text(&v, &["id"]) } else { id });
            }
            set_if(&mut ctx.cwd, text(&v, &["cwd"]));
        }
        "model_change" => {
            let m = text(&v, &["modelId"]);
            set_if(&mut ctx.model, if m.is_empty() { text(&v, &["model"]) } else { m });
        }
        "message" => {
            let Some(m) = v.get("message") else { return };
            if text(m, &["role"]) == "assistant" {
                match text(m, &["stopReason"]) {
                    "" => {}
                    "toolUse" => ctx.turn_open = true,
                    _ => ctx.turn_open = false,
                }
            }
            let Some(u) = m.get("usage").filter(|u| matches!(u, Value::Obj(_))) else { return };
            let mut us = Usage { cost: cost_of(at(u, &["cost", "total"]).and_then(Value::as_f64)), ..PI_KEYS.usage(u) };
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
///
/// A turn: from the user's message (or the model's turn starting) until a
/// response that requests no tool (`assistant.message` with empty
/// `toolRequests`), an `abort`, a `session.error`, the end of an autopilot
/// task (`session.task_complete`) or the session's shutdown. A subagent's events (in the same log, their `data` has a
/// `parentToolCallId`) do not change the main turn; `subagent.started`
/// and `.completed`/`.failed` count the running ones (`Ctx::bg`): those
/// often run in the background after the main turn ended.
fn copilot(line: &[u8], ctx: &mut Ctx, out: &mut Found) {
    if let Some(ty) = prefix_type(line) {
        match ty {
            b"user.message" | b"assistant.turn_start" => {
                // the subagent's own: `"parentToolCallId"` in its data
                let Some(v) = parse_filtered(line, |d, k| match d {
                    0 => k == "data",
                    1 => k == "parentToolCallId",
                    _ => false,
                }) else {
                    return;
                };
                let Some(d) = v.get("data") else { return };
                if !text(d, &["parentToolCallId"]).is_empty() {
                    return;
                }
                ctx.turn_open = true;
                return;
            }
            b"assistant.message" => {
                // keep only data.parentToolCallId and the toolRequests array
                // shape (skipping huge content, reasoningText and tool arguments)
                let Some(v) = parse_filtered(line, |d, k| match d {
                    0 => k == "data",
                    1 => k == "parentToolCallId" || k == "toolRequests",
                    _ => false,
                }) else {
                    return;
                };
                let Some(d) = v.get("data") else { return };
                if !text(d, &["parentToolCallId"]).is_empty() {
                    return;
                }
                ctx.turn_open = d.get("toolRequests").and_then(Value::as_arr).is_some_and(|a| !a.is_empty());
                return;
            }
            b"abort" | b"session.error" | b"session.task_complete" => {
                ctx.turn_open = false;
                return;
            }
            b"session.shutdown" => {
                ctx.turn_open = false;
                ctx.bg = 0;
                return;
            }
            b"subagent.started" => {
                ctx.bg = ctx.bg.saturating_add(1).min(1000);
                return;
            }
            b"subagent.completed" | b"subagent.failed" => {
                ctx.bg = ctx.bg.saturating_sub(1);
                return;
            }
            b"session.usage_record" | b"session.start" | b"session.model_change" => {}
            _ => return,
        }
    } else if !has(line, b"\"session.usage_record\"") && !has(line, b"\"session.start\"") && !has(line, b"\"session.model_change\"") {
        return;
    }
    let Some(v) = parse_filtered(line, |d, k| match d {
        0 => matches!(k, "type" | "timestamp" | "data"),
        1 => matches!(k, "sessionId" | "context" | "newModel" | "usage"),
        _ => true,
    }) else {
        return;
    };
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
            // inputTokens includes the cached and cache-written part
            let mut us = Usage {
                // what the call cost in AI credits, in billionths
                cost: cost_of(at(u, &["copilotUsage", "totalNanoAiu"]).and_then(Value::as_f64).map(|n| n / 1e9 * prices::copilot_usd_per_credit())),
                ..COPILOT_KEYS.usage(u)
            };
            let ts = time_of(v.get("timestamp")).unwrap_or(0);
            let model = text(u, &["model"]).to_string();
            if us.cost.is_none() {
                us.cost = prices::estimate(&model, &us, 0, false);
            }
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
    let Some(v) = parse_filtered(line, |d, k| {
        if d == 0 {
            matches!(k, "source" | "step_index" | "model" | "created_at" | "input_tokens" | "cache_read_tokens" | "output_tokens" | "thinking_tokens")
        } else {
            true
        }
    }) else {
        return;
    };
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
    let mut us = AGY_KEYS.usage(&v);
    let model = text(&v, &["model"]).to_string();
    us.cost = prices::estimate(&model, &us, 0, false);
    let ts = time_of(v.get("created_at")).unwrap_or(0);
    push(ctx, out, ts, &model, us);
}

/// Grok Build: `~/.grok/sessions/<cwd, percent-encoded>/<session>/`.
/// `events.jsonl` (tailed here) gives the session, model and whether a turn
/// is in progress; the tokens are in `usage.json` next to it, a document
/// rewritten after each turn (`grok_usage`).
fn grok(line: &[u8], ctx: &mut Ctx) {
    if !has(line, b"\"turn_started\"") && !has(line, b"\"turn_ended\"") {
        return;
    }
    let Some(v) = parse_filtered(line, |d, k| d == 0 && matches!(k, "type" | "session_id" | "model_id")) else {
        return;
    };
    match text(&v, &["type"]) {
        "turn_started" => {
            ctx.turn_open = true;
            set_if(&mut ctx.session, text(&v, &["session_id"]));
            set_if(&mut ctx.model, text(&v, &["model_id"]));
        }
        "turn_ended" => ctx.turn_open = false,
        _ => {}
    }
}

/// Grok's `usage.json`: one event per turn not counted yet (`ctx.seq` is
/// the last turn number counted), at the turn's end. `inputTokens`
/// includes the cached part, `outputTokens` the reasoning; the cost is in
/// ticks of 1e-10 USD.
pub fn grok_usage(text_: &str, ctx: &mut Ctx, out: &mut Found) {
    let Ok(v) = json::parse(text_) else { return };
    set_if(&mut ctx.session, text(&v, &["sessionId"]));
    let Some(turns) = v.get("turns").and_then(Value::as_arr) else { return };
    let mut list: Vec<(i64, &Value)> = turns.iter().filter_map(|t| t.num_of("turnNumber").map(|n| (n as i64, t))).filter(|(n, _)| *n > ctx.seq).collect();
    list.sort_by_key(|(n, _)| *n);
    for (n, t) in list {
        ctx.seq = n;
        let us = Usage { cost: cost_of(t.num_of("costUsdTicks").map(|x| x / 1e10)), ..GROK_KEYS.usage(t) };
        let model = text(t, &["primaryModelId"]).to_string();
        push(ctx, out, time_of(t.get("endedAt")).unwrap_or(0), &model, us);
    }
}

// ---------------------------------------------------------------- persistence

/// Write the context as one JSON object into `s` (zero intermediate allocs).
pub fn write_ctx_json(c: &Ctx, s: &mut String) {
    use std::fmt::Write;
    s.push_str("{\"session\":");
    json::write_str(s, &c.session);
    s.push_str(",\"cwd\":");
    json::write_str(s, &c.cwd);
    s.push_str(",\"branch\":");
    json::write_str(s, &c.branch);
    s.push_str(",\"model\":");
    json::write_str(s, &c.model);
    s.push_str(",\"title\":");
    json::write_str(s, &c.title);
    let _ = write!(s, ",\"sub\":{},\"seq\":{},\"first\":{},\"last\":{},\"ids\":[", c.sub, c.seq, c.first_ts, c.last_ts);
    // only the last: a response's repeated lines are consecutive, and the
    // seen keys catch the rest (each id is ~110 bytes, in every log's line)
    if let Some(k) = c.last_ids.last() {
        json::write_str(s, k);
    }
    let u = &c.sum;
    let _ = write!(
        s,
        "],\"tot\":[{},{},{},{},{}],\"sum\":[{},{},{},{},{}],\"cost\":",
        c.tot[0], c.tot[1], c.tot[2], c.tot[3], c.tot[4], u.inp, u.out, u.cache_r, u.cache_w, u.reason
    );
    match u.cost {
        Some(x) => {
            let _ = write!(s, "{x}");
        }
        None => s.push_str("null"),
    }
    for (k, list) in [("costs", &c.costs), ("logged", &c.logged), ("adj", &c.adj)] {
        if list.is_empty() {
            continue;
        }
        let _ = write!(s, ",\"{k}\":[");
        for (i, (m, x)) in list.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            s.push('[');
            json::write_str(s, m);
            let _ = write!(s, ",{x}]");
        }
        s.push(']');
    }
    if c.pending {
        s.push_str(",\"pending\":true");
    }
    if c.foreign {
        s.push_str(",\"foreign\":true");
    }
    if c.turn_open {
        s.push_str(",\"open\":true");
    }
    if c.bg > 0 {
        let _ = write!(s, ",\"bg\":{}", c.bg);
    }
    s.push('}');
}

/// The context as one JSON object (the state file keeps one per log).
#[cfg(any(test, fuzzing))]
pub fn ctx_json(c: &Ctx) -> String {
    let mut s = String::with_capacity(256);
    write_ctx_json(c, &mut s);
    s
}

fn model_list(v: Option<&Value>) -> Vec<(String, f64)> {
    let pair = |e: &Value| {
        let p = e.as_arr()?;
        Some((p.first()?.as_str()?.to_string(), p.get(1)?.as_f64().filter(|x| x.is_finite())?))
    };
    v.and_then(Value::as_arr).unwrap_or(&[]).iter().filter_map(pair).collect()
}

pub fn ctx_from_json(text: &str) -> Option<Ctx> {
    let v = json::parse(text).ok()?;
    // the caps reading a log keeps (`set_if`, the last 8 ids): the state
    // file may be damaged or come from elsewhere
    let st = |k: &str| crate::sys::str_prefix(v.str_of(k), 1024).to_string();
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
        last_ids: {
            let ids: Vec<String> = v
                .get("ids")
                .and_then(Value::as_arr)
                .unwrap_or(&[])
                .iter()
                .filter_map(|x| x.as_str())
                .map(|x| crate::sys::str_prefix(x, 1024).to_string())
                .collect();
            ids[ids.len().saturating_sub(8)..].to_vec()
        },
        tot: arr5("tot"),
        seq: n("seq"),
        sum: Usage { inp: s[0], out: s[1], cache_r: s[2], cache_w: s[3], reason: s[4], cost: cost_of(v.num_of("cost")) },
        first_ts: n("first"),
        last_ts: n("last"),
        costs: model_list(v.get("costs")),
        logged: model_list(v.get("logged")),
        adj: model_list(v.get("adj")),
        pending: matches!(v.get("pending"), Some(Value::Bool(true))),
        foreign: matches!(v.get("foreign"), Some(Value::Bool(true))),
        turn_open: matches!(v.get("open"), Some(Value::Bool(true))),
        bg: v.num_of("bg").unwrap_or(0.0).clamp(0.0, 1000.0) as u32,
    })
}

// in its own file: agents/mod.rs is the parent of its other tests. The
// fuzz targets use its seeds and checks (crate::fuzzing).
#[cfg(any(test, fuzzing))]
#[path = "fuzz_tests.rs"]
pub(crate) mod fuzz_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn run(kind: Kind, lines: &[&str]) -> (Ctx, Found) {
        run_seen(kind, lines, &mut Seen::default())
    }

    #[test]
    fn claude_turn_is_open_until_a_response_ends_it() {
        let user = r#"{"parentUuid":null,"isSidechain":false,"type":"user","message":{"role":"user","content":"do it"}}"#;
        let tool = r#"{"type":"assistant","sessionId":"s","requestId":"r1","message":{"id":"m1","model":"claude-opus-5-5","stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":2}}}"#;
        let result = r#"{"parentUuid":"a","isSidechain":false,"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]}}"#;
        let done = r#"{"type":"assistant","sessionId":"s","requestId":"r2","message":{"id":"m2","model":"claude-opus-5-5","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":2}}}"#;
        let stop = r#"{"parentUuid":"b","isSidechain":false,"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#;
        for (lines, open) in
            [(vec![user], true), (vec![user, tool], true), (vec![user, tool, result], true), (vec![user, tool, result, done], false), (vec![user, stop], false)]
        {
            let (ctx, _) = run(Kind::Claude, &lines);
            assert_eq!(ctx.turn_open, open, "{lines:?}");
        }
        let (ctx, _) = run(Kind::Claude, &[user]);
        let mut s = String::new();
        write_ctx_json(&ctx, &mut s);
        assert!(ctx_from_json(&s).unwrap().turn_open, "kept in the state file");
    }

    /// `lines` read one by one: whether the turn is open after each.
    fn turns(kind: Kind, lines: &[&str]) -> Vec<bool> {
        let (mut ctx, mut seen, mut f) = (Ctx::default(), Seen::default(), Found::default());
        lines
            .iter()
            .map(|l| {
                parse_line(kind, l.as_bytes(), &mut ctx, &mut seen, &mut f);
                ctx.turn_open
            })
            .collect()
    }

    // Excerpts of real logs: event types and the fields that matter kept,
    // ids, paths, prompts and content replaced.

    #[test]
    fn codex_turn_is_open_from_task_started_to_complete_or_aborted() {
        let started = r#"{"timestamp":"2026-11-21T19:39:25.698Z","ordinal":2,"type":"event_msg","payload":{"type":"task_started","turn_attribution":{"turn_id":"t1","turn_trigger":null,"parent_turn_id":null,"initiating_agent_path":null,"root_turn_id":"t1"},"turn_id":"t1","root_turn_id":"t1","model_context_window":258400}}"#;
        let call = r#"{"timestamp":"2026-11-21T19:39:32.334Z","type":"response_item","payload":{"type":"custom_tool_call","status":"completed","call_id":"c1","name":"apply_patch","input":"made-up"}}"#;
        let tokens = r#"{"timestamp":"2026-11-21T19:39:32.535Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0,"total_tokens":110}},"rate_limits":null}}"#;
        let output = r#"{"timestamp":"2026-11-21T19:39:32.534Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c1","output":"made-up task_complete"}}"#;
        let complete = r#"{"timestamp":"2026-11-21T19:41:09.592Z","ordinal":368,"type":"event_msg","payload":{"type":"task_complete","root_turn_id":"t1","turn_id":"t1","last_agent_message":"made-up"}}"#;
        let aborted = r#"{"timestamp":"2026-11-04T09:48:37.880Z","ordinal":243,"type":"event_msg","payload":{"type":"turn_aborted","root_turn_id":"t2","turn_id":"t2","reason":"interrupted","started_at":1793785171,"completed_at":1793785717,"duration_ms":5467}}"#;
        assert_eq!(turns(Kind::Codex, &[started, call, tokens, output, complete]), [true, true, true, true, false]);
        assert_eq!(turns(Kind::Codex, &[started, call, aborted, started]), [true, true, false, true]);
        let (_, f) = run(Kind::Codex, &[started, tokens, complete]);
        assert_eq!(f.events.len(), 1, "usage still counted");
    }

    #[test]
    fn pi_turn_is_open_until_a_response_calls_no_tool() {
        let session =
            r#"{"type":"session","version":3,"id":"01a24935-0000-7000-8000-000000000001","timestamp":"2026-12-06T02:36:28.926Z","cwd":"/nonexistent/pi"}"#;
        let user = r#"{"type":"message","id":"a1","parentId":"a0","timestamp":"2026-12-06T02:36:56.713Z","message":{"role":"user","content":[{"type":"text","text":"made-up"}],"timestamp":1796524616713}}"#;
        let tool = |stop: &str| {
            format!(
                r#"{{"type":"message","id":"a2","parentId":"a1","timestamp":"2026-12-06T02:37:01.326Z","message":{{"role":"assistant","content":[{{"type":"toolCall","id":"c1","name":"bash","arguments":{{}}}}],"api":"openai-completions","provider":"made-up","model":"made-up-model","usage":{{"input":10,"output":2,"cacheRead":0,"cacheWrite":0,"reasoning":0,"totalTokens":12,"cost":{{"total":0.001}}}},"stopReason":"{stop}","timestamp":1796524621326}}}}"#
            )
        };
        let result = r#"{"type":"message","id":"a3","parentId":"a2","timestamp":"2026-12-06T02:37:02.045Z","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"made-up \"usage\""}],"isError":false,"timestamp":1796524622045}}"#;
        let (call, stop, aborted) = (tool("toolUse"), tool("stop"), tool("aborted"));
        assert_eq!(turns(Kind::Pi, &[session, user, &call, result, &stop]), [false, true, true, true, false]);
        assert_eq!(turns(Kind::Pi, &[user, &call, &aborted]), [true, true, false]);
        let (ctx, f) = run(Kind::Pi, &[session, user, &call, result, &stop]);
        assert_eq!((f.events.len(), ctx.sub, ctx.session.as_str()), (2, false, "01a24935-0000-7000-8000-000000000001"));

        // a subagent's log names its parent's: it joins that session
        let sub = r#"{"type":"session","version":3,"id":"01a24937-0000-7000-8000-000000000002","timestamp":"2026-12-06T02:38:39.918Z","cwd":"/nonexistent/wt","parentSession":"/nonexistent/.pi/agent/sessions/--nonexistent-pi--/2026-12-06T02-36-28-926Z_01a24935-0000-7000-8000-000000000001.jsonl"}"#;
        let (ctx, _) = run(Kind::Pi, &[sub, user]);
        assert_eq!((ctx.sub, ctx.session.as_str(), ctx.turn_open), (true, "01a24935-0000-7000-8000-000000000001", true));
    }

    #[test]
    fn copilot_turn_and_background_subagents() {
        let user = r#"{"type":"user.message","data":{"content":"made-up","transformedContent":"made-up","attachments":[],"interactionId":"i1"},"id":"e1","timestamp":"2026-12-02T01:31:38.000Z","parentId":"e0"}"#;
        let start =
            r#"{"type":"assistant.turn_start","data":{"turnId":"0","interactionId":"i1"},"id":"e2","timestamp":"2026-12-02T01:31:38.100Z","parentId":"e1"}"#;
        let msg = |tools: &str, sub: &str| {
            format!(
                r#"{{"type":"assistant.message","data":{{"messageId":"m1","content":"made-up","toolRequests":[{tools}],"interactionId":"i1","turnId":"0"{sub}}},"id":"e3","timestamp":"2026-12-02T01:31:42.000Z","parentId":"e2"}}"#
            )
        };
        let calls = msg(r#"{"toolCallId":"call_1","name":"task","arguments":{"agent_type":"code-review"},"type":"function"}"#, "");
        let fin = msg("", "");
        let end = r#"{"type":"assistant.turn_end","data":{"turnId":"0"},"id":"e4","timestamp":"2026-12-02T01:31:48.000Z","parentId":"e3"}"#;
        let started = r#"{"type":"subagent.started","data":{"toolCallId":"call_1","agentName":"code-review","agentDisplayName":"made-up","model":"made-up-model","interactionId":"i1","agentType":"code-review"},"agentId":"a1","id":"e5","timestamp":"2026-12-02T01:31:43.000Z","parentId":"e3"}"#;
        let sub_start = r#"{"type":"assistant.turn_start","data":{"turnId":"0","interactionId":"i1","agentMode":"interactive","parentToolCallId":"call_1"},"agentId":"a1","id":"e6","timestamp":"2026-12-02T01:31:44.000Z","parentId":"e5"}"#;
        let sub_fin = msg("", r#","parentToolCallId":"call_1""#);
        let completed = r#"{"type":"subagent.completed","data":{"toolCallId":"call_1","agentName":"code-review","model":"made-up-model","totalToolCalls":40,"totalTokens":1027008,"durationMs":60000},"agentId":"a1","id":"e7","timestamp":"2026-12-02T01:32:43.000Z","parentId":"e6"}"#;
        let abort = r#"{"type":"abort","data":{"reason":"user_initiated"},"id":"e8","timestamp":"2026-12-02T01:33:00.000Z","parentId":"e7"}"#;
        let task_done = r#"{"type":"session.task_complete","data":{"summary":"made-up"},"id":"e9","timestamp":"2026-12-02T01:34:00.000Z","parentId":"e8"}"#;
        let shutdown = r#"{"type":"session.shutdown","data":{"shutdownType":"routine","totalPremiumRequests":0},"id":"e10","timestamp":"2026-12-02T01:35:00.000Z","parentId":"e9"}"#;
        // a subagent runs in the background: the main turn ends without it,
        // its own messages do not touch the main turn
        let lines = [user, start, &calls, started, sub_start, &sub_fin, end, start, &fin, end, completed];
        assert_eq!(turns(Kind::Copilot, &lines), [true, true, true, true, true, true, true, true, false, false, false]);
        let (mut ctx, mut seen, mut f) = (Ctx::default(), Seen::default(), Found::default());
        let mut bg = Vec::new();
        for l in lines {
            parse_line(Kind::Copilot, l.as_bytes(), &mut ctx, &mut seen, &mut f);
            bg.push(ctx.bg);
        }
        assert_eq!(bg, [0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 0]);
        assert_eq!(turns(Kind::Copilot, &[user, start, &calls, abort]), [true, true, true, false]);
        assert_eq!(turns(Kind::Copilot, &[user, &calls, task_done]), [true, true, false]);
        let (ctx, _) = run(Kind::Copilot, &[user, &calls, started, shutdown]);
        assert_eq!((ctx.turn_open, ctx.bg), (false, 0), "a shutdown ends everything");
    }

    fn run_seen(kind: Kind, lines: &[&str], seen: &mut Seen) -> (Ctx, Found) {
        let mut ctx = Ctx::default();
        let mut f = Found::default();
        for l in lines {
            parse_line(kind, l.as_bytes(), &mut ctx, seen, &mut f);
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
        // signs are not digits (fuzz/agent_lines found "-026-12-08T10:00:00Z"
        // parsed as the year -26)
        assert_eq!(parse_iso("-026-12-08T10:00:00Z"), None);
        assert_eq!(parse_iso("2026-+1-08T10:00:00Z"), None);
        assert_eq!(parse_iso("2026-12-08T10:00:00+-1:00"), None);
        assert_eq!(parse_iso("2026-12-08T10:00:00+02-1"), None);
        assert_eq!(parse_iso("2026-12-08T10:00:00+02+1"), None);
        // compact and hour-only offsets still read
        assert_eq!(parse_iso("2026-12-08T12:11:12+0200"), Some(1796724672));
        assert_eq!(parse_iso("2026-12-08T12:11:12+02"), Some(1796724672));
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

    /// Regression (#47): token sums overflowed u64 after ~18k events at the
    /// per-field cap, aborting the daemon (again on every restart).
    #[test]
    fn huge_token_counts_saturate() {
        let line = r#"{"type":"message","timestamp":"2026-12-08T10:00:05.000Z","message":{"role":"assistant","model":"m","usage":{"input":1e30,"output":1e30,"cacheRead":1e30,"cacheWrite":1e30,"reasoning":1e30}}}"#;
        let lines = vec![line; 20_000];
        let (ctx, f) = run(Kind::Pi, &lines);
        assert_eq!(f.events.len(), 20_000);
        assert_eq!(f.events[0].usage.inp, 1_000_000_000_000_000, "one event is capped");
        let s = ctx.sum;
        assert_eq!([s.inp, s.out, s.cache_r, s.cache_w, s.reason], [u64::MAX; 5]);
        assert_eq!((s.tokens(), s.tk()), (u64::MAX, [u64::MAX; 3]));
        let mut t: Tk = [u64::MAX - 1, 5, 0];
        tk_add(&mut t, &[7, u64::MAX, 3]);
        assert_eq!(t, [u64::MAX, u64::MAX, 3]);
        assert_eq!(counted(&t, 0), u64::MAX);
        assert_eq!(counted(&t, crate::proto::AGENTS_SKIP_INPUT | crate::proto::AGENTS_SKIP_CACHED), 3);
    }

    /// Regression (#56): a far-future time (1e30 became i64::MAX) made day
    /// rows and minutes that were never pruned; it is now unknown (0).
    #[test]
    fn times_beyond_tomorrow_are_rejected() {
        let ts = |t: &str| {
            let line = format!(r#"{{"type":"message","timestamp":{t},"message":{{"role":"assistant","model":"m","usage":{{"input":1}}}}}}"#);
            run(Kind::Pi, &[&line]).1.events[0].ts
        };
        assert_eq!(ts("1e30"), 0);
        assert_eq!(ts(r#""9999-12-30T00:00:00Z""#), 0);
        let soon = crate::sys::now() + 3600;
        assert_eq!(ts(&soon.to_string()), soon);
        assert_eq!(ts(&(soon * 1000).to_string()), soon, "milliseconds");
        assert_eq!(ts(r#""2026-12-08T10:00:00Z""#), 1796724000);
    }

    /// Regression (#56): Copilot and Grok costs were taken unchecked; all
    /// logged costs must be finite and not negative (else unknown).
    #[test]
    fn invalid_logged_costs_are_unknown() {
        for bad in ["-1", "1e999", "-1e999"] {
            let pi = format!(r#"{{"type":"message","message":{{"role":"assistant","model":"m","usage":{{"input":1,"cost":{{"total":{bad}}}}}}}}}"#);
            assert_eq!(run(Kind::Pi, &[&pi]).1.events[0].usage.cost, None, "pi {bad}");
            let cp = format!(r#"{{"type":"session.usage_record","data":{{"usage":{{"model":"m","inputTokens":1,"copilotUsage":{{"totalNanoAiu":{bad}}}}}}}}}"#);
            assert_eq!(run(Kind::Copilot, &[&cp]).1.events[0].usage.cost, None, "copilot {bad}");
            let gr = format!(r#"{{"turns":[{{"turnNumber":1,"inputTokens":1,"costUsdTicks":{bad},"primaryModelId":"m"}}]}}"#);
            let (mut ctx, mut f) = (Ctx::default(), Found::default());
            grok_usage(&gr, &mut ctx, &mut f);
            assert_eq!(f.events[0].usage.cost, None, "grok {bad}");
        }
        assert_eq!(cost_of(Some(0.0)), Some(0.0));
        assert_eq!(cost_of(Some(f64::NAN)), None);
        assert_eq!(cost_of(Some(1e300)), Some(1e12), "capped: sums stay finite");
        let gr = r#"{"turns":[{"turnNumber":1,"inputTokens":1,"costUsdTicks":20000000000,"primaryModelId":"m"}]}"#;
        let (mut ctx, mut f) = (Ctx::default(), Found::default());
        grok_usage(gr, &mut ctx, &mut f);
        assert_eq!(f.events[0].usage.cost, Some(2.0));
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
            format!(
                r#"{{"type":"session.usage_record","timestamp":"2026-12-08T10:00:00Z","data":{{"usage":{{"model":"m-x","inputTokens":1000,"outputTokens":10,"cacheReadTokens":600,"cacheWriteTokens":300,"reasoningTokens":4,"cost":1.0,"accounting":{{"sequence":{seq}}}}}}}}}"#
            )
        };
        let (ctx, f) = run(
            Kind::Copilot,
            &[
                r#"{"type":"session.start","data":{"sessionId":"c-1","context":{"cwd":"/home/u/c","branch":"dev"}},"timestamp":"2026-12-08T09:00:00Z"}"#,
                &rec(1),
                &rec(1),
                &rec(2),
            ],
        );
        assert_eq!(f.events.len(), 2, "sequence dedupes");
        assert_eq!((f.events[0].usage.inp, f.events[0].usage.cache_r, f.events[0].usage.cache_w), (100, 600, 300));
        assert_eq!(f.events[0].usage.cost, None, "no credits recorded: cost unknown");
        assert_eq!(ctx.cwd, "/home/u/c");
        // copilotUsage.totalNanoAiu: billionths of an AI credit, $0.01 each
        let priced = rec(3).replace(r#""cost":1.0"#, r#""copilotUsage":{"totalNanoAiu":3854320000},"cost":1.0"#);
        let (_, f) = run(Kind::Copilot, &[&priced]);
        assert!((f.events[0].usage.cost.unwrap() - 0.0385432).abs() < 1e-12);

        let step = |i: u32| {
            format!(
                r#"{{"step_index":{i},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-08T10:00:00Z","model":"g-1","input_tokens":50,"cache_read_tokens":70,"output_tokens":9,"tool_calls":[]}}"#
            )
        };
        let (_, f) =
            run(Kind::Agy, &[&step(1), r#"{"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","input_tokens":5}"#, &step(3), &step(3), &step(2)]);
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
            costs: vec![("m".into(), 0.25), ("n \"q\"".into(), 1e-7)],
            logged: vec![("m".into(), 0.75)],
            adj: vec![("m".into(), 0.5)],
            pending: true,
            foreign: true,
            ..Ctx::default()
        };
        assert_eq!(ctx_from_json(&ctx_json(&c)), Some(c));
        assert_eq!(ctx_from_json(r#"{"session":"s"}"#).map(|c| (c.costs.len(), c.pending, c.foreign)), Some((0, false, false)));
    }

    /// A response copied into another log counts once; `cost-state` gives
    /// the logged cost per model (held to its tokens when they are split by
    /// cache duration); `derived-from` marks a session that continues
    /// another one, except after /clear or as a subprocess.
    #[test]
    fn claude_seen_cost_state_and_derived_from() {
        let resp = |sess: &str, id: &str| {
            format!(
                r#"{{"type":"assistant","sessionId":"{sess}","isSidechain":false,"timestamp":"2026-12-08T10:00:00Z","requestId":"r{id}","message":{{"id":"m{id}","model":"claude-sonnet-5-5","usage":{{"input_tokens":1000000,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"server_tool_use":{{"web_search_requests":2}},"inference_geo":"us"}}}}}}"#
            )
        };
        let mut seen = Seen::default();
        let (ctx, f) = run_seen(Kind::Claude, &[&resp("a", "1")], &mut seen);
        // $2 input, 2 searches at $0.01, US-only 1.1x
        assert!((f.events[0].usage.cost.unwrap() - 2.02 * 1.1).abs() < 1e-9);
        assert_eq!(ctx.costs.len(), 1);
        let (_, f) = run_seen(Kind::Claude, &[&resp("b", "1"), &resp("b", "2")], &mut seen);
        assert_eq!(f.events.len(), 1, "the copy of r1/m1 is skipped");
        assert_eq!(seen.keys.len(), 2);

        let cs = |sess: &str, split: &str, unknown: bool| {
            format!(
                r#"{{"type":"cost-state","sessionId":"{sess}","totalCostUSD":9,"modelUsage":{{"claude-opus-5-5":{{"inputTokens":0,"outputTokens":0,"cacheReadInputTokens":0,"cacheCreationInputTokens":1000000{split},"webSearchRequests":0,"costUSD":8}},"x-model":{{"costUSD":1}}}},"hasUnknownModelCost":{unknown}}}"#
            )
        };
        let split = r#","cacheCreationEphemeral5mInputTokens":1000000,"cacheCreationEphemeral1hInputTokens":0"#;
        let (ctx, _) = run(Kind::Claude, &[&resp("a", "1"), &cs("a", "", false)]);
        assert!(ctx.pending);
        assert_eq!(ctx.logged, vec![("claude-opus-5-5".to_string(), 8.0), ("x-model".to_string(), 1.0)]);
        // 1M 5-minute writes cost $5 on opus 5.5: a log that says $8 is held to $5.10
        let (ctx, _) = run(Kind::Claude, &[&resp("a", "1"), &cs("a", split, false)]);
        assert!((ctx.logged[0].1 - 5.1).abs() < 1e-9);
        for (lines, why) in [(vec![resp("a", "1"), cs("other", "", false)], "another session"), (vec![resp("a", "1"), cs("a", "", true)], "unknown model cost")]
        {
            let l: Vec<&str> = lines.iter().map(String::as_str).collect();
            assert!(!run(Kind::Claude, &l).0.pending, "{why}");
        }
        let derived = |via: &str| {
            format!(
                r#"{{"type":"derived-from","v":1,"sessionId":"a","sessions":[{{"type":"claude_code_session","id":"p","via":"{via}"}},{{"type":"claude_code_session","id":"a","via":"compact"}}]}}"#
            )
        };
        for (via, foreign) in [("background", true), ("clear", false), ("subprocess", false)] {
            assert_eq!(run(Kind::Claude, &[&derived(via)]).0.foreign, foreign, "{via}");
        }
    }

    #[test]
    fn fast_has_matches_windows_search() {
        for (hay, pat, want) in [
            (b"" as &[u8], b"" as &[u8], true),
            (b"abc", b"", true),
            (b"", b"a", false),
            (b"a", b"a", true),
            (b"abc", b"c", true),
            (b"abc", b"d", false),
            (b"\"usage\"", b"\"usage\"", true),
            (b"x\"usage\"", b"\"usage\"", true),
            (b"\"usage\"x", b"\"usage\"", true),
            (b"\"usagx\" \"usage\"", b"\"usage\"", true),
            (b"\"usag\" \"usagx\"", b"\"usage\"", false),
            (b"u", b"\"usage\"", false),
        ] {
            assert_eq!(has(hay, pat), want, "hay={hay:?} pat={pat:?}");
        }
        // random lines over a small alphabet (many near misses), every
        // length around the 8-byte steps and the needle at every offset
        let mut rng = crate::codec::Rng(11);
        for _ in 0..20_000 {
            let line: Vec<u8> = (0..rng.below(40)).map(|_| b"ab\"\0"[rng.below(4) as usize]).collect();
            let pat: Vec<u8> = (0..1 + rng.below(6)).map(|_| b"ab\"\0"[rng.below(4) as usize]).collect();
            let want = line.windows(pat.len()).any(|w| w == pat.as_slice());
            assert_eq!(has(&line, &pat), want, "line={line:?} pat={pat:?}");
        }
    }

    /// Each vendor's key table puts each count in its own `Usage` field and
    /// takes the cache counts out of an input that includes them.
    #[test]
    fn usage_keys_map_each_count() {
        // counts in `Ctx::tot` order: input, cache read, output, reasoning, cache write
        let vals = [1000u64, 100, 50, 7, 3];
        let obj = |k: &UsageKeys| {
            // nested objects for two-key paths
            let mut top: Vec<(String, String)> = Vec::new();
            for (p, v) in k.paths.iter().zip(vals) {
                match p {
                    [] => {}
                    [a] => top.push((a.to_string(), v.to_string())),
                    [a, b] => top.push((a.to_string(), format!("{{\"{b}\":{v}}}"))),
                    _ => unreachable!(),
                }
            }
            let body: Vec<String> = top.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
            json::parse(&format!("{{{}}}", body.join(","))).unwrap()
        };
        let u = |inp, cache_w| Usage { inp, out: 50, cache_r: 100, cache_w, reason: 7, cost: None };
        for (name, k, want) in [
            ("claude", &CLAUDE_KEYS, u(1000, 3)),
            ("codex", &CODEX_KEYS, u(897, 3)),
            ("pi", &PI_KEYS, u(1000, 3)),
            ("copilot", &COPILOT_KEYS, u(897, 3)),
            ("agy", &AGY_KEYS, u(1000, 0)),
            ("grok", &GROK_KEYS, u(900, 3)),
        ] {
            assert_eq!(k.usage(&obj(k)), want, "{name}");
        }
        // an input below its cache counts (a broken log) does not wrap
        assert_eq!(CODEX_KEYS.usage_of([5, 100, 0, 0, 3]).inp, 0);
        assert_eq!(GROK_KEYS.usage_of([5, 100, 0, 0, 3]).inp, 0);
    }

    #[test]
    fn prefix_type_and_filtered_parsers_handle_fast_and_fallback_paths() {
        assert_eq!(prefix_type(br#"{"type":"assistant.message","data":{}}"#), Some(b"assistant.message".as_slice()));
        assert_eq!(prefix_type(br#"{"type":"esc\"aped"}"#), None);
        assert_eq!(prefix_type(br#"{"other":1,"type":"x"}"#), None);
        assert_eq!(codex_prefix_type(br#"{"timestamp":"2026-01-01T00:00:00Z","type":"response_item","payload":{}}"#), Some(b"response_item".as_slice()));
        assert_eq!(codex_prefix_type(br#"{"timestamp":"bad\"ts","type":"event_msg"}"#), None);

        // Copilot assistant.message: skipped content + toolRequests args keep exact turn_open.
        let mut ctx = Ctx::default();
        let mut seen = Seen::default();
        let mut out = Found::default();
        parse_line(
            Kind::Copilot,
            br#"{"type":"assistant.message","data":{"content":"huge text","toolRequests":[{"name":"edit","arguments":"{\"big\":true}"}]}}"#,
            &mut ctx,
            &mut seen,
            &mut out,
        );
        assert!(ctx.turn_open);
        parse_line(
            Kind::Copilot,
            br#"{"type":"assistant.message","data":{"content":"subagent","parentToolCallId":"tc-1","toolRequests":[]}}"#,
            &mut ctx,
            &mut seen,
            &mut out,
        );
        assert!(ctx.turn_open, "subagent message must not close main turn");
        parse_line(Kind::Copilot, br#"{"type":"assistant.message","data":{"content":"done","toolRequests":[]}}"#, &mut ctx, &mut seen, &mut out);
        assert!(!ctx.turn_open);
    }
}

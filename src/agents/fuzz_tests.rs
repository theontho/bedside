//! Seeded mutation tests of the parsers that read untrusted text: the JSON
//! parser, every agent kind's line parser, Grok's `usage.json`, the saved
//! per-log context and the state file. Seeds are realistic lines (the shapes
//! of the parser tests); each mutation edits bytes, splices in JSON tokens
//! and replaces numbers with extreme ones. The parsers must not panic, and
//! what they keep must stay within their caps.
//!
//! The cargo-fuzz targets (fuzz/, docs/FUZZING.md) run the same checks
//! through the `fuzz_*` entry points below, from these seeds.
use super::*;
use crate::agents::{State, parse_state};
use crate::codec::Rng;
use crate::sys;

/// Tokens spliced into the text: JSON structure, escapes (lone surrogates),
/// numbers past every cap or out of f64 range, and text Rust's own number
/// parsers accept but JSON does not.
const TOKENS: &[&str] = &[
    "\"",
    "{",
    "}",
    "[",
    "]",
    ",",
    ":",
    "\\",
    "\\u",
    "\\ud800",
    "\\udc00",
    "\\ud83d\\ude00",
    "null",
    "true",
    "false",
    "\"\"",
    "\t",
    "\n",
    "é",
    "\u{1F600}",
    "NaN",
    "inf",
    "-inf",
    "{\"a\":[[[[{}]]]]}",
    "\"0000-01-01T00:00:00Z\"",
    "\"9999-12-31T23:59:59+99:99\"",
];

/// Numbers swapped in for a number of the text.
const NUMS: &[&str] = &[
    "0", "-0", "-1", "0.5", "1e999", "-1e999", "1e308", "1e30", "1e15", "1e16", "1e11", "4102444800", "4102444800000", "9223372036854775807",
    "-9223372036854775808", "18446744073709551615", "18446744073709551616", "1e-400", "NaN", "inf",
];

fn pick<'a>(rng: &mut Rng, list: &[&'a str]) -> &'a str {
    list[rng.below(list.len() as u64) as usize]
}

/// 1-6 random edits of `src`.
fn mutate_text(rng: &mut Rng, src: &[u8]) -> Vec<u8> {
    let mut d = src.to_vec();
    for _ in 0..1 + rng.below(6) {
        let at = rng.below(d.len() as u64 + 1) as usize;
        let span = (1 + rng.below(16) as usize).min(d.len() - at);
        match rng.below(9) {
            // bit flips stay ASCII, so the line still reaches the JSON parser
            0 if at < d.len() => d[at] ^= 1 << rng.below(7),
            1 if at < d.len() => d[at] = rng.next() as u8,
            2 => {
                d.splice(at..at, pick(rng, TOKENS).bytes());
            }
            3 => {
                d.drain(at..at + span);
            }
            4 => {
                let dup: Vec<u8> = d[at..at + span].to_vec();
                d.splice(at..at, dup);
            }
            5 => d.truncate(at),
            _ => {
                // the next number from `at` on: replaced by an extreme one
                let Some(s) = d[at..].iter().position(u8::is_ascii_digit).map(|p| at + p) else { continue };
                let s = if s > 0 && d[s - 1] == b'-' { s - 1 } else { s };
                let e = s + d[s..].iter().position(|c| !matches!(c, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')).unwrap_or(d.len() - s);
                d.splice(s..e, pick(rng, NUMS).bytes());
            }
        }
    }
    d
}

pub(crate) const CAP: u64 = 1_000_000_000_000_000; // `num`'s per-field cap

pub(crate) fn check_usage(u: &Usage, what: &str) {
    for x in [u.inp, u.out, u.cache_r, u.cache_w, u.reason] {
        assert!(x <= CAP, "{what}: token count {x} past the cap: {u:?}");
    }
    if let Some(c) = u.cost {
        // logged costs are capped at 1e12; an estimate from capped tokens
        // (web searches included) stays below this
        assert!(c.is_finite() && (0.0..1e14).contains(&c), "{what}: cost {c}: {u:?}");
    }
}

pub(crate) fn check_found(f: &Found, what: &str) {
    let late = sys::now() + 86400 + 60;
    for e in &f.events {
        check_usage(&e.usage, what);
        // ISO years run from 0000; numbers are positive; a day ahead at most
        assert!((-62_200_000_000..=late).contains(&e.ts), "{what}: event time {}", e.ts);
        assert!(e.model.len() <= 1024, "{what}: model of {} bytes", e.model.len());
    }
    for l in &f.limits {
        assert!(l.used_pct.is_finite(), "{what}: limit {l:?}");
        assert!(l.ts <= late, "{what}: limit {l:?}");
    }
}

pub(crate) fn check_ctx(c: &Ctx, what: &str) {
    for s in [&c.session, &c.cwd, &c.branch, &c.model, &c.title] {
        assert!(s.len() <= 1024, "{what}: ctx string of {} bytes", s.len());
    }
    assert!(c.last_ids.len() <= 8, "{what}: {} ids", c.last_ids.len());
    if let Some(x) = c.sum.cost {
        assert!(x.is_finite() && x >= 0.0, "{what}: sum cost {x}");
    }
    for (m, x) in c.costs.iter().chain(&c.logged).chain(&c.adj) {
        assert!(x.is_finite(), "{what}: cost of {m}: {x}");
    }
    // what the state file keeps reads back: strings exactly, counts as written
    let back = ctx_from_json(&ctx_json(c)).unwrap_or_else(|| panic!("{what}: saved context does not read back: {}", ctx_json(c)));
    assert_eq!(
        (&back.session, &back.cwd, &back.branch, &back.model, &back.title, back.sub, back.pending, back.foreign, back.turn_open, back.bg),
        (&c.session, &c.cwd, &c.branch, &c.model, &c.title, c.sub, c.pending, c.foreign, c.turn_open, c.bg),
        "{what}"
    );
    assert_eq!((back.first_ts, back.last_ts, back.tot), (c.first_ts, c.last_ts, c.tot), "{what}");
}

pub(crate) fn seeds(kind: Kind) -> Vec<String> {
    let claude = |id: &str| {
        format!(
            r#"{{"type":"assistant","sessionId":"s-1","cwd":"/home/u/proj","gitBranch":"main","isSidechain":false,"timestamp":"2026-12-08T10:00:00Z","requestId":"req_{id}","message":{{"id":"msg_{id}","model":"claude-opus-5-5","stop_reason":"tool_use","usage":{{"input_tokens":10,"output_tokens":200,"cache_read_input_tokens":1000,"cache_creation_input_tokens":300,"cache_creation":{{"ephemeral_1h_input_tokens":300}},"output_tokens_details":{{"thinking_tokens":50}},"server_tool_use":{{"web_search_requests":2}},"speed":"fast","inference_geo":"us"}},"content":[{{"type":"text","text":"made-up"}}]}}}}"#
        )
    };
    let codex = |tin: u64, tout: u64| {
        format!(
            r#"{{"timestamp":"2026-12-08T10:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{tin},"cached_input_tokens":800,"output_tokens":{tout},"reasoning_output_tokens":10,"cache_write_input_tokens":5,"total_tokens":0}},"last_token_usage":{{"input_tokens":1000,"cached_input_tokens":0,"output_tokens":50,"reasoning_output_tokens":0}}}},"rate_limits":{{"primary":{{"used_percent":12.5,"window_minutes":300,"resets_at":1796730000}},"secondary":{{"used_percent":40.0,"window_minutes":10080,"resets_at":1797000000}}}}}}}}"#
        )
    };
    let copilot = |seq: u32| {
        format!(
            r#"{{"type":"session.usage_record","timestamp":"2026-12-08T10:00:00Z","data":{{"usage":{{"model":"m-x","inputTokens":1000,"outputTokens":10,"cacheReadTokens":600,"cacheWriteTokens":300,"reasoningTokens":4,"copilotUsage":{{"totalNanoAiu":3854320000}},"accounting":{{"sequence":{seq}}}}}}}}}"#
        )
    };
    let agy = |i: u32| {
        format!(
            r#"{{"step_index":{i},"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-08T10:00:00Z","model":"g-1","input_tokens":50,"cache_read_tokens":70,"output_tokens":9,"thinking_tokens":3,"tool_calls":[]}}"#
        )
    };
    let v: Vec<String> = match kind {
        Kind::Claude => vec![
            r#"{"type":"user","message":{"role":"user","content":"x"},"cwd":"/home/u/proj"}"#.into(),
            claude("1"),
            claude("2"),
            r#"{"type":"ai-title","aiTitle":"Fix the widget","sessionId":"s-1"}"#.into(),
            r#"{"type":"cost-state","sessionId":"s-1","totalCostUSD":9,"modelUsage":{"claude-opus-5-5":{"inputTokens":10,"outputTokens":20,"cacheReadInputTokens":30,"cacheCreationInputTokens":1000000,"cacheCreationEphemeral5mInputTokens":0,"cacheCreationEphemeral1hInputTokens":1000000,"webSearchRequests":1,"costUSD":8},"x-model":{"costUSD":1}},"hasUnknownModelCost":false}"#.into(),
            r#"{"type":"derived-from","v":1,"sessionId":"a","sessions":[{"type":"claude_code_session","id":"p","via":"background"},{"type":"claude_code_session","id":"a","via":"compact"}]}"#.into(),
        ],
        Kind::Codex => vec![
            r#"{"timestamp":"2026-12-08T09:59:00Z","type":"session_meta","payload":{"id":"th-1","cwd":"/home/u/repo","source":{"subagent":"review"},"git":{"branch":"main"}}}"#.into(),
            r#"{"timestamp":"2026-12-08T09:59:01Z","type":"turn_context","payload":{"model":"gpt-5.5","cwd":"/home/u/repo"}}"#.into(),
            r#"{"timestamp":"2026-12-08T09:59:01Z","ordinal":2,"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#.into(),
            codex(1000, 50),
            codex(1500, 80),
            codex(100, 10),
            r#"{"timestamp":"2026-12-08T10:01:00Z","ordinal":9,"type":"event_msg","payload":{"type":"task_complete","turn_id":"t1"}}"#.into(),
        ],
        Kind::Pi => vec![
            r#"{"type":"session","version":3,"id":"p-1","timestamp":"2026-12-08T10:00:00.000Z","cwd":"/home/u/p"}"#.into(),
            r#"{"type":"model_change","modelId":"claude-sonnet-5","timestamp":"2026-12-08T10:00:01.000Z"}"#.into(),
            r#"{"type":"message","id":"m1","timestamp":"2026-12-08T10:00:05.000Z","message":{"role":"assistant","model":"some-model","provider":"x","usage":{"input":100,"output":20,"cacheRead":300,"cacheWrite":0,"reasoning":5,"totalTokens":420,"cost":{"total":0.0125}}}}"#.into(),
            r#"{"type":"message","id":"m3","message":{"role":"assistant","model":"claude-opus-5-5","timestamp":1796724005000,"usage":{"input":100,"output":20,"cacheRead":300,"cacheWrite":7}}}"#.into(),
            r#"{"type":"message","id":"m4","parentId":"m3","timestamp":"2026-12-08T10:00:06.000Z","message":{"role":"toolResult","toolCallId":"c1"}}"#.into(),
            r#"{"type":"session","version":3,"id":"p-2","cwd":"/home/u/p","parentSession":"/home/u/.pi/agent/sessions/x/2026_p-1.jsonl"}"#.into(),
        ],
        Kind::Copilot => vec![
            r#"{"type":"session.start","data":{"sessionId":"c-1","context":{"cwd":"/home/u/c","branch":"dev"}},"timestamp":"2026-12-08T09:00:00Z"}"#.into(),
            r#"{"type":"session.model_change","data":{"newModel":"gpt-5.5"},"timestamp":"2026-12-08T09:00:01Z"}"#.into(),
            r#"{"type":"user.message","data":{"content":"x"}}"#.into(),
            copilot(1),
            r#"{"type":"assistant.message","data":{"toolRequests":[{"toolCallId":"c"}]}}"#.into(),
            r#"{"type":"subagent.started","data":{"toolCallId":"c"}}"#.into(),
            copilot(2),
            r#"{"type":"assistant.message","data":{"toolRequests":[],"parentToolCallId":"c"}}"#.into(),
            r#"{"type":"subagent.completed","data":{"toolCallId":"c"}}"#.into(),
        ],
        Kind::Agy => vec![agy(1), r#"{"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","input_tokens":5}"#.into(), agy(3)],
        Kind::Grok => vec![
            r#"{"ts":"2026-12-08T10:00:00.000Z","type":"turn_started","session_id":"01-sess","model_id":"grok-4.7"}"#.into(),
            r#"{"ts":"2026-12-08T10:01:00.000Z","type":"turn_ended"}"#.into(),
        ],
        Kind::OpenCode => vec![],
    };
    v
}

/// Mutated lines of every kind, read after the seed lines (so the context
/// holds state for the mutation to meet) and before them (a fresh context).
#[test]
fn agent_lines_survive_mutation() {
    let mut rng = Rng(0x5eed_0067);
    for kind in KINDS {
        let seeds = seeds(kind);
        if seeds.is_empty() {
            continue;
        }
        // the seeds themselves give events (or session facts)
        let (mut ctx, mut seen, mut f) = (Ctx::default(), Seen::default(), Found::default());
        for s in &seeds {
            parse_line(kind, s.as_bytes(), &mut ctx, &mut seen, &mut f);
        }
        assert!(!f.events.is_empty() || kind == Kind::Grok, "{kind:?} seeds give events");
        // agy's session is its directory's name
        assert!(!ctx.session.is_empty() || kind == Kind::Agy, "{kind:?} seeds give a session");
        for i in 0..600 {
            let src = &seeds[rng.below(seeds.len() as u64) as usize];
            let line = mutate_text(&mut rng, src.as_bytes());
            let what = format!("{kind:?} #{i}: {}", String::from_utf8_lossy(&line));
            let mut c = if i % 2 == 0 { ctx.clone() } else { Ctx::default() };
            let mut f = Found::default();
            parse_line(kind, &line, &mut c, &mut seen, &mut f);
            // the same line again: dedupe paths (ids, sequences, totals)
            parse_line(kind, &line, &mut c, &mut seen, &mut f);
            check_found(&f, &what);
            check_ctx(&c, &what);
            // (a saved total can be past the cap: then it is replaced)
            assert!(c.tot.iter().all(|x| *x <= CAP), "{what}: tot {:?}", c.tot);
        }
    }
}

#[test]
fn grok_usage_survives_mutation() {
    let turn = |n: i64| {
        format!(
            r#"{{"turnNumber":{n},"endedAt":"2026-12-08T10:00:00.000Z","inputTokens":1000,"outputTokens":50,"cachedReadTokens":800,"cacheCreationTokens":3,"reasoningTokens":20,"costUsdTicks":20000000000,"primaryModelId":"grok-4.7-build"}}"#
        )
    };
    let seed = format!(r#"{{"sessionId":"01-sess","session":{{}},"turns":[{},{}]}}"#, turn(1), turn(2));
    let mut rng = Rng(0x6703);
    let (mut ctx, mut f) = (Ctx::default(), Found::default());
    grok_usage(&seed, &mut ctx, &mut f);
    assert_eq!(f.events.len(), 2);
    for i in 0..400 {
        let text = mutate_text(&mut rng, seed.as_bytes());
        let text = String::from_utf8_lossy(&text);
        let what = format!("grok #{i}: {text}");
        let mut c = if i % 2 == 0 { ctx.clone() } else { Ctx::default() };
        let mut f = Found::default();
        grok_usage(&text, &mut c, &mut f);
        check_found(&f, &what);
        check_ctx(&c, &what);
    }
}

pub(crate) fn full_ctx() -> Ctx {
    Ctx {
        session: "s".into(),
        cwd: "/a \"b\"\tc".into(),
        branch: "main".into(),
        model: "m".into(),
        title: "t é".into(),
        sub: true,
        last_ids: vec!["x/y".into()],
        tot: [1, 2, 3, 4, 5],
        seq: 7,
        sum: Usage { inp: 1, out: 2, cache_r: 3, cache_w: 4, reason: 5, cost: Some(0.5) },
        first_ts: 1796724000,
        last_ts: 1796724600,
        costs: vec![("m".into(), 0.25), ("n \"q\"".into(), 1e-7)],
        logged: vec![("m".into(), 0.75)],
        adj: vec![("m".into(), 0.5)],
        pending: true,
        foreign: true,
        turn_open: true,
        bg: 2,
    }
}

/// A saved context (a field of the state file) read back after mutation:
/// then used to read more lines of every kind.
#[test]
fn saved_contexts_survive_mutation() {
    let seed = ctx_json(&full_ctx());
    assert_eq!(ctx_from_json(&seed), Some(full_ctx()));
    let lines: Vec<(Kind, String)> = KINDS.iter().flat_map(|&k| seeds(k).into_iter().map(move |s| (k, s))).collect();
    let mut rng = Rng(0x6704);
    for i in 0..600 {
        let text = mutate_text(&mut rng, seed.as_bytes());
        let text = String::from_utf8_lossy(&text);
        let Some(mut c) = ctx_from_json(&text) else { continue };
        let what = format!("ctx #{i}: {text}");
        if let Some(x) = c.sum.cost {
            assert!(x.is_finite() && x >= 0.0, "{what}: cost {x}");
        }
        let (k, l) = &lines[rng.below(lines.len() as u64) as usize];
        let mut f = Found::default();
        parse_line(*k, l.as_bytes(), &mut c, &mut Seen::default(), &mut f);
        check_found(&f, &what);
        // a usage sum or Codex total from the file can be past the caps;
        // adding to it saturates
        let _ = ctx_json(&c);
    }
}

#[test]
fn json_survives_mutation() {
    let mut seeds: Vec<String> = KINDS.iter().flat_map(|&k| seeds(k)).collect();
    seeds.push(ctx_json(&full_ctx()));
    seeds.push(r#"{"a": [1, 2.5, -3e2, true, null], "b": "x\"é\né😀", "c": {}}"#.into());
    let mut rng = Rng(0x6705);
    for i in 0..2000 {
        let src = &seeds[rng.below(seeds.len() as u64) as usize];
        let text = mutate_text(&mut rng, src.as_bytes());
        let text = String::from_utf8_lossy(&text);
        match json::parse(&text) {
            Ok(v) => {
                // every string in it is valid and quotes back to itself
                fn walk(v: &json::Value, n: &mut usize) {
                    *n += 1;
                    match v {
                        json::Value::Str(s) => assert_eq!(json::parse(&json::quote(s)).unwrap().as_str(), Some(s.as_str())),
                        json::Value::Arr(a) => a.iter().for_each(|x| walk(x, n)),
                        json::Value::Obj(kv) => kv.iter().for_each(|(k, x)| {
                            assert_eq!(json::parse(&json::quote(k)).unwrap().as_str(), Some(k.as_str()));
                            walk(x, n)
                        }),
                        _ => {}
                    }
                }
                let mut n = 0;
                walk(&v, &mut n);
                assert!(n <= text.len(), "#{i}: {n} values from {} bytes", text.len());
            }
            Err(json::ParseError(at)) => assert!(at <= text.len(), "#{i}: error at {at} of {}", text.len()),
        }
    }
    // nesting past the limit is an error, not a stack overflow
    assert!(json::parse(&format!("{}1{}", "[".repeat(100_000), "]".repeat(100_000))).is_err());
    assert!(json::parse(&"{\"a\":".repeat(100_000)).is_err());
}

pub(crate) fn state_seed() -> String {
    let mut s = String::from("bedside-agents 1\n");
    s.push_str("F\tclaude\t1\t2\t300\t1796724000\t\"2026-12-08\"\t29945400\t\"/home/u/.claude/projects/p/s.jsonl\"\t");
    s.push_str(&ctx_json(&full_ctx()));
    s.push('\n');
    s.push_str("D\t2026-12-08\tclaude\t\"claude-opus-5-5\"\t\"/home/u/proj\"\t10\t200\t1000\t300\t50\t0.5\t3\t1\t12\n");
    s.push_str("D\t2026-12-08\tcodex\t\"gpt-5.5\"\t\"/home/u/repo\"\t10\t20\t30\t0\t5\tnull\t1\t1\t2\n");
    s.push_str("L\tcodex\t\"5h\"\t12.5\t1796730000\t1796724000\n");
    s.push_str("O\t\"/home/u/.local/share/opencode/opencode.db\"\t1796724000000\t[[1796724000000,\"msg_1\"]]\n");
    s.push_str("S\t\"/home/u/.claude/projects/p/s.jsonl\"\tdeadbeef\t29945400:10/20/30,29945401:1/2/3\n");
    s.push_str("P\t29945400:10/20/30,29945401:1/2/3\n");
    s.push_str("K\t1796688000\tabc,def12\n");
    s
}

/// The state file after mutation: parsed, and loaded by a tracker that
/// then reads, saves and answers queries (no logs: the loaded state only).
#[test]
fn state_files_survive_mutation() {
    let seed = state_seed();
    let st = parse_state(&seed);
    assert_eq!((st.files.len(), st.days.len(), st.limits.len(), st.opencode.len()), (1, 2, 1, 1));
    assert_eq!((st.minutes.len(), st.spark.len(), st.seen.keys.len()), (1, 2, 2));
    let mut rng = Rng(0x6706);
    for i in 0..1500 {
        let text = mutate_text(&mut rng, seed.as_bytes());
        let text = String::from_utf8_lossy(&text);
        let what = format!("state #{i}: {text}");
        let st = parse_state(&text);
        for f in &st.files {
            check_ctx(&f.ctx, &what);
        }
        for row in st.days.values() {
            if let Some(c) = row.u.cost {
                assert!(c.is_finite() && c >= 0.0, "{what}: day cost {c}");
            }
        }
        for (_, l) in &st.limits {
            assert!(l.used_pct.is_finite(), "{what}: limit {l:?}");
        }
    }
    // loaded by a tracker (fewer: each writes files)
    let home = crate::store::TmpDir::new("fuzz-home");
    let data = crate::store::TmpDir::new("fuzz-data");
    let dir = data.0.join("agents");
    let now = sys::now();
    for i in 0..60 {
        let text = mutate_text(&mut rng, seed.as_bytes());
        sys::mkdirp(&dir).unwrap();
        std::fs::write(dir.join(crate::agents::STATE_FILE), &text).unwrap();
        let o = crate::agents::Opts {
            home: home.0.clone(),
            claude_dir: None,
            codex_dir: None,
            opencode_dir: None,
            opencode_db: None,
            dir: dir.clone(),
            retention: 30 * 86400,
            scan_secs: 5,
            read_per_pass: 1 << 20,
            watch: false,
        };
        let mut tr = crate::agents::Tracker::new(o);
        tr.pass(now);
        // no process scan (it takes most of the time; nothing here runs)
        tr.procs_at_ns = sys::mono_ns();
        let mut out = String::new();
        tr.write_json(&mut out, now, now - 30 * 86400, true);
        assert!(json::parse(&out).is_ok(), "state #{i}: the g answer is not JSON: {out}");
        // a few saves (each syncs its files to disk)
        if i % 12 == 0 {
            tr.save(now);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------- cargo-fuzz entry points

/// The agent kinds whose logs are JSON lines, as the first byte picks them.
pub(crate) const LINE_KINDS: [Kind; 6] = [Kind::Claude, Kind::Codex, Kind::Pi, Kind::Copilot, Kind::Agy, Kind::Grok];

/// `fuzz/fuzz_targets/agent_lines.rs`: the first byte picks the kind (bit
/// 7: the first line is a saved context to start from); the rest are log
/// lines, read twice each into one context, and (Grok) as `usage.json`.
pub(crate) fn fuzz_lines(data: &[u8]) {
    let Some((&k, rest)) = data.split_first() else { return };
    let kind = LINE_KINDS[(k & 0x7f) as usize % LINE_KINDS.len()];
    let mut lines = rest.split(|&b| b == b'\n');
    let mut ctx = Ctx::default();
    if k & 0x80 != 0 {
        let Some(first) = lines.next() else { return };
        let Some(c) = ctx_from_json(&String::from_utf8_lossy(first)) else { return };
        if let Some(x) = c.sum.cost {
            assert!(x.is_finite() && x >= 0.0, "saved context: cost {x}");
        }
        ctx = c;
    }
    let (mut seen, mut f) = (Seen::default(), Found::default());
    for l in lines {
        parse_line(kind, l, &mut ctx, &mut seen, &mut f);
        parse_line(kind, l, &mut ctx, &mut seen, &mut f);
    }
    if kind == Kind::Grok {
        grok_usage(&String::from_utf8_lossy(rest), &mut ctx, &mut f);
    }
    check_found(&f, "lines");
    check_ctx(&ctx, "lines");
}

/// `fuzz/fuzz_targets/agents_state.rs`: a state file, then after a NUL
/// its journal (bit 0 of the first byte: with each batch's `E` line, and
/// the generation, made to match, as a save writes them).
pub(crate) fn fuzz_state(data: &[u8]) {
    let Some((&flags, rest)) = data.split_first() else { return };
    let text = String::from_utf8_lossy(rest);
    let (state, journal) = text.split_once('\0').unwrap_or((&text, ""));
    let mut st = parse_state(state);
    let journal = if flags & 1 != 0 { stamp_journal(journal, &mut st) } else { journal.to_string() };
    let (valid, _) = crate::agents::replay(&mut st, &journal);
    assert!(valid <= journal.len() && journal.is_char_boundary(valid));
    for f in &st.files {
        check_ctx(&f.ctx, "state");
    }
    for row in st.days.values() {
        if let Some(c) = row.u.cost {
            assert!(c.is_finite() && c >= 0.0, "day cost {c}");
        }
    }
    for (_, l) in &st.limits {
        assert!(l.used_pct.is_finite(), "limit {l:?}");
    }
}

/// The journal as a save writes it: its generation the state's, each
/// batch closed by `E <lines> <hash>`.
fn stamp_journal(journal: &str, st: &mut State) -> String {
    let mut lines = journal.split_inclusive('\n');
    let mut out = String::new();
    // header and generation line
    for l in lines.by_ref().take(2) {
        out.push_str(l);
        if let Some(g) = l.strip_prefix("G\t").and_then(|x| x.trim_end().parse().ok()) {
            st.generation = g;
        }
    }
    let (mut batch, mut n) = (String::new(), 0);
    for l in lines {
        if l.starts_with("E\t") && l.ends_with('\n') {
            out.push_str(&batch);
            out.push_str(&format!("E\t{n}\t{:x}\n", Seen::hash(&batch)));
            batch.clear();
            n = 0;
        } else {
            batch.push_str(l);
            n += 1;
        }
    }
    out + &batch
}

/// `fuzz/fuzz_targets/agents_files.rs`: the files of a tracker's data
/// directory and one log, separated by NULs: state, journal, days, cold,
/// seen, then the log (the first byte picks its kind). A tracker loads
/// them, reads the log, answers `g` (which must be JSON) and saves.
pub(crate) fn fuzz_files(data: &[u8]) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let Some((&k, rest)) = data.split_first() else { return };
    let mut parts = rest.split(|&b| b == 0);
    let root = std::env::temp_dir().join(format!("bedside-fuzz-agents-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let (home, dir) = (root.join("home"), root.join("data/agents"));
    let _ = std::fs::remove_dir_all(&root);
    sys::mkdirp(&dir).unwrap();
    for name in [crate::agents::STATE_FILE, crate::agents::JOURNAL_FILE, crate::agents::DAYS_FILE, crate::agents::COLD_FILE, crate::agents::SEEN_FILE] {
        if let Some(p) = parts.next().filter(|p| !p.is_empty()) {
            std::fs::write(dir.join(name), p).unwrap();
        }
    }
    let log = [
        ".claude/projects/-home-u-proj/s-1.jsonl",
        ".codex/sessions/2026/12/08/rollout-2026-12-08T10-00-00-th-1.jsonl",
        ".pi/agent/sessions/--home-u-p--/2026-12-08_p-1.jsonl",
        ".copilot/session-state/c-1/events.jsonl",
        ".gemini/antigravity-cli/brain/a-1/.system_generated/logs/transcript_full.jsonl",
        ".grok/sessions/%2Fhome%2Fu%2Fg/01-sess/events.jsonl",
    ][k as usize % 6];
    if let Some(p) = parts.next() {
        let path = home.join(log);
        sys::mkdirp(path.parent().unwrap()).unwrap();
        std::fs::write(&path, p).unwrap();
        // Grok's turns: the rest, as the session's usage.json
        if let Some(u) = parts.next() {
            std::fs::write(path.with_file_name("usage.json"), u).unwrap();
        }
    }
    let o = crate::agents::Opts {
        home,
        claude_dir: None,
        codex_dir: None,
        opencode_dir: None,
        opencode_db: None,
        dir,
        retention: 30 * 86400,
        scan_secs: 5,
        read_per_pass: 1 << 20,
        watch: false,
    };
    let now = 1_796_724_600;
    let mut tr = crate::agents::Tracker::new(o);
    tr.pass(now);
    // no process scan: nothing here runs
    tr.procs_at_ns = sys::mono_ns();
    let mut out = String::new();
    tr.write_json(&mut out, now, now - 30 * 86400, true);
    assert!(json::parse(&out).is_ok(), "the g answer is not JSON: {out}");
    tr.save(now);
    let _ = std::fs::remove_dir_all(&root);
}

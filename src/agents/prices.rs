//! Estimated cost of a response from its token counts, for agents whose log
//! does not record a cost (Claude Code, Codex). THIS IS AN ESTIMATE at list
//! API prices: subscriptions, batch or partner pricing, long-context tiers
//! and discounts are not modelled. Pi records its own cost and that is used
//! instead; Copilot bills in premium requests and has no dollar cost.
//!
//! To update: edit `BUILTIN` (USD per million tokens). A model matches the
//! longest entry its name starts with, after dropping a "[...]" suffix and a
//! provider prefix ("anthropic.", "us.anthropic."). `[agent_prices]` in the
//! config adds or overrides entries without a rebuild:
//!   "gpt-6.1-sol" = "1.25, 10, 0.125"      # input, output, cache read[, write 5m, write 1h]
use super::parse::Usage;
use std::sync::OnceLock;

/// USD per million tokens: input, output, cache read, cache write (5 min),
/// cache write (1 h). Anthropic list prices as of 2026-11.
pub const BUILTIN: &[(&str, [f64; 5])] = &[
    ("claude-fable-5-2", [8.0, 40.0, 0.20, 10.0, 16.0]),
    ("claude-mythos-5-2", [8.0, 40.0, 0.20, 10.0, 16.0]),
    ("claude-fable-5-1", [10.0, 50.0, 0.25, 12.5, 20.0]),
    ("claude-mythos-5-1", [10.0, 50.0, 0.25, 12.5, 20.0]),
    ("claude-fable-5", [10.0, 50.0, 1.0, 12.5, 20.0]),
    ("claude-mythos-5", [10.0, 50.0, 1.0, 12.5, 20.0]),
    ("claude-opus-5-5", [4.0, 20.0, 0.20, 5.0, 8.0]),
    ("claude-opus-5", [5.0, 25.0, 0.50, 6.25, 10.0]),
    ("claude-opus-4-8", [5.0, 25.0, 0.50, 6.25, 10.0]),
    ("claude-opus-4-7", [5.0, 25.0, 0.50, 6.25, 10.0]),
    ("claude-opus-4-6", [5.0, 25.0, 0.50, 6.25, 10.0]),
    ("claude-opus-4-5", [5.0, 25.0, 0.50, 6.25, 10.0]),
    ("claude-opus-4", [15.0, 75.0, 1.50, 18.75, 30.0]),
    ("claude-sonnet-5-5", [2.0, 10.0, 0.10, 2.5, 4.0]),
    ("claude-sonnet-5", [2.0, 10.0, 0.20, 2.5, 4.0]),
    ("claude-sonnet-4", [3.0, 15.0, 0.30, 3.75, 6.0]),
    ("claude-haiku-5-5", [0.10, 0.50, 0.01, 0.125, 0.20]),
    ("claude-haiku-4-5", [1.0, 5.0, 0.10, 1.25, 2.0]),
    ("claude-3-5-haiku", [0.80, 4.0, 0.08, 1.0, 1.6]),
];

static EXTRA: OnceLock<Vec<(String, [f64; 5])>> = OnceLock::new();

/// `[agent_prices]` entries: "in, out, cache_read[, write_5m[, write_1h]]".
/// Missing write prices default to 1.25x and 2x input.
pub fn parse_entry(v: &str) -> Option<[f64; 5]> {
    let n: Vec<f64> = v.split(',').map(|x| x.trim().parse::<f64>()).collect::<Result<_, _>>().ok()?;
    if n.len() < 3 || n.len() > 5 || n.iter().any(|x| !x.is_finite() || *x < 0.0) {
        return None;
    }
    Some([n[0], n[1], n[2], n.get(3).copied().unwrap_or(n[0] * 1.25), n.get(4).copied().unwrap_or(n[0] * 2.0)])
}

/// Install the config's entries (once, at start).
pub fn set_extra(list: Vec<(String, [f64; 5])>) {
    let _ = EXTRA.set(list);
}

fn base_name(model: &str) -> &str {
    let m = model.split('[').next().unwrap_or(model);
    let m = m.rsplit_once("anthropic.").map_or(m, |(_, r)| r);
    m.rsplit_once('/').map_or(m, |(_, r)| r)
}

pub fn lookup(model: &str) -> Option<[f64; 5]> {
    let m = base_name(model);
    if m.is_empty() {
        return None;
    }
    let extra = EXTRA.get().map(Vec::as_slice).unwrap_or(&[]);
    let best = |list: &mut dyn Iterator<Item = (&str, [f64; 5])>| list.filter(|(k, _)| m.starts_with(k)).max_by_key(|(k, _)| k.len()).map(|(_, p)| p);
    best(&mut extra.iter().map(|(k, p)| (k.as_str(), *p))).or_else(|| best(&mut BUILTIN.iter().map(|(k, p)| (*k, *p))))
}

/// Cost of `u` on `model`; `cw_1h` of the cache writes are 1-hour ones;
/// fast mode costs twice the standard rate. None when the model is unknown.
pub fn estimate(model: &str, u: &Usage, cw_1h: u64, fast: bool) -> Option<f64> {
    let p = lookup(model)?;
    let cw_5m = u.cache_w.saturating_sub(cw_1h);
    let usd = (u.inp as f64 * p[0] + u.out as f64 * p[1] + u.cache_r as f64 * p[2] + cw_5m as f64 * p[3] + cw_1h as f64 * p[4]) / 1e6;
    Some(if fast { usd * 2.0 } else { usd })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn longest_prefix_wins_and_unknown_models_have_no_cost() {
        assert_eq!(lookup("claude-opus-5-5").unwrap()[0], 4.0);
        assert_eq!(lookup("claude-opus-5-20260101").unwrap()[0], 5.0);
        assert_eq!(lookup("claude-opus-4-1-20250805").unwrap()[0], 15.0);
        assert_eq!(lookup("claude-sonnet-5-5[1m]").unwrap()[2], 0.10);
        assert_eq!(lookup("us.anthropic.claude-haiku-4-5").unwrap()[0], 1.0);
        assert_eq!(lookup("gpt-something"), None);
        assert_eq!(lookup("<synthetic>"), None);
        let u = Usage { inp: 1_000_000, out: 1_000_000, ..Usage::default() };
        assert_eq!(estimate("claude-haiku-5-5", &u, 0, false), Some(0.6));
        assert_eq!(estimate("claude-haiku-5-5", &u, 0, true), Some(1.2));
        assert_eq!(parse_entry("1, 2, 0.1"), Some([1.0, 2.0, 0.1, 1.25, 2.0]));
        assert_eq!(parse_entry("1, x, 0.1"), None);
        assert_eq!(parse_entry("1,2"), None);
    }
}

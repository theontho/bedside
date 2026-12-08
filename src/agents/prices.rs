//! Estimated cost of a response from its token counts, for agents whose log
//! does not record a cost (Claude Code, Codex). THIS IS AN ESTIMATE at list
//! API prices: subscriptions, batch or partner pricing and discounts are not
//! modelled. Pi records its own cost and that is used instead; Copilot bills
//! in premium requests and has no dollar cost. Claude Code writes its own
//! running cost at exit (`cost-state` lines); see `parse` for when that
//! figure replaces the estimate.
//!
//! Source: Anthropic API pricing, https://platform.claude.com/docs/en/about-claude/pricing
//! (checked 2026-12-08): base input, 5-minute and 1-hour cache writes, cache
//! hits, output; Claude Haiku 5.5's higher prices for prompts over 100,000
//! tokens (`LONG`); web search at $10 per 1,000 searches; fast mode at 2x
//! (Opus 5.5 $8/$40, Opus 5 $10/$50, Fable/Mythos 5.2 $16/$80, with the cache
//! multipliers on top); US-only inference (`inference_geo: "us"`) at 1.1x.
//!
//! To update: edit `BUILTIN` (USD per million tokens). A model matches the
//! longest entry its name starts with, after dropping a "[...]" suffix and a
//! provider prefix ("anthropic.", "us.anthropic."). `[agent_prices]` in the
//! config adds or overrides entries without a rebuild (an override has no
//! long-prompt tier):
//!   "gpt-6.1-sol" = "1.25, 10, 0.125"      # input, output, cache read[, write 5m, write 1h]
use super::parse::Usage;
use std::sync::OnceLock;

/// USD per million tokens: input, output, cache read, cache write (5 min),
/// cache write (1 h). Anthropic list prices, checked 2026-12-08 (see above).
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

/// Models priced by prompt length: a request whose prompt (input, cache
/// reads and cache writes) is over the threshold pays these prices instead.
pub const LONG: &[(&str, u64, [f64; 5])] = &[("claude-haiku-5-5", 100_000, [0.50, 2.50, 0.05, 0.625, 1.0])];

/// USD per web search request (server tool), on top of tokens.
pub const WEB_SEARCH_USD: f64 = 0.01;
/// Multiplier for US-only inference (`inference_geo: "us"`).
pub const US_ONLY: f64 = 1.1;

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

fn longest<'a, P: Copy>(m: &str, list: impl Iterator<Item = (&'a str, P)>) -> Option<(&'a str, P)> {
    list.filter(|(k, _)| m.starts_with(k)).max_by_key(|(k, _)| k.len())
}

/// A long-prompt tier: prompts over the threshold pay these prices.
type Tier = (u64, [f64; 5]);

/// Prices of `model`, and the long-prompt tier when the built-in table has
/// one for it.
fn rates(model: &str) -> Option<([f64; 5], Option<Tier>)> {
    let m = base_name(model);
    if m.is_empty() {
        return None;
    }
    let extra = EXTRA.get().map(Vec::as_slice).unwrap_or(&[]);
    if let Some((_, p)) = longest(m, extra.iter().map(|(k, p)| (k.as_str(), *p))) {
        return Some((p, None));
    }
    let (k, p) = longest(m, BUILTIN.iter().map(|(k, p)| (*k, *p)))?;
    Some((p, LONG.iter().find(|(l, ..)| *l == k).map(|(_, t, lp)| (*t, *lp))))
}

#[cfg(test)]
pub fn lookup(model: &str) -> Option<[f64; 5]> {
    rates(model).map(|(p, _)| p)
}

/// What a response's log says besides its token counts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Extra {
    /// cache writes that are 1-hour ones (the rest are 5-minute ones)
    pub cw_1h: u64,
    /// fast mode: twice the standard rate
    pub fast: bool,
    pub web_searches: u64,
    /// US-only inference: 1.1x
    pub us_only: bool,
}

fn priced(p: &[f64; 5], t: [u64; 5]) -> f64 {
    p.iter().zip(t).map(|(p, n)| p * n as f64).sum::<f64>() / 1e6
}

/// Cost of `u` on `model`; `cw_1h` of the cache writes are 1-hour ones;
/// fast mode costs twice the standard rate. None when the model is unknown.
pub fn estimate(model: &str, u: &Usage, cw_1h: u64, fast: bool) -> Option<f64> {
    estimate_with(model, u, &Extra { cw_1h, fast, ..Extra::default() })
}

pub fn estimate_with(model: &str, u: &Usage, x: &Extra) -> Option<f64> {
    let (base, long) = rates(model)?;
    let prompt = u.inp + u.cache_r + u.cache_w;
    let p = match long {
        Some((over, lp)) if prompt > over => lp,
        _ => base,
    };
    let cw_1h = x.cw_1h.min(u.cache_w);
    let mut usd = priced(&p, [u.inp, u.out, u.cache_r, u.cache_w - cw_1h, cw_1h]) + x.web_searches as f64 * WEB_SEARCH_USD;
    if x.fast {
        usd *= 2.0;
    }
    if x.us_only {
        usd *= US_ONLY;
    }
    Some(usd)
}

/// A cost Claude Code logged for `model`, checked against the tokens it
/// logged with it (`t`: input, output, cache read, write 5m, write 1h):
/// held within 2% of what those tokens cost at the table's prices (between
/// the standard and the long-prompt tier, plus web searches). Some Claude
/// Code versions priced 5-minute cache writes at the 1-hour rate; this keeps
/// such a figure from replacing a correct estimate. Unknown models keep the
/// logged cost as is.
pub fn check_logged(model: &str, t: Option<[u64; 5]>, web_searches: u64, cost: f64) -> f64 {
    let (Some((base, long)), Some(t)) = (rates(model), t) else { return cost };
    let ws = web_searches as f64 * WEB_SEARCH_USD;
    let lo = priced(&base, t) + ws;
    let hi = long.map_or(lo, |(_, lp)| priced(&lp, t) + ws);
    cost.clamp(lo * 0.98, hi * 1.02)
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
        // over 100k prompt tokens: Haiku 5.5's long-prompt prices
        assert_eq!(estimate("claude-haiku-5-5", &u, 0, false), Some(3.0));
        assert_eq!(estimate("claude-haiku-5-5", &u, 0, true), Some(6.0));
        let short = Usage { inp: 100_000, out: 1_000_000, ..Usage::default() };
        assert!((estimate("claude-haiku-5-5", &short, 0, false).unwrap() - 0.51).abs() < 1e-12);
        assert_eq!(parse_entry("1, 2, 0.1"), Some([1.0, 2.0, 0.1, 1.25, 2.0]));
        assert_eq!(parse_entry("1, x, 0.1"), None);
        assert_eq!(parse_entry("1,2"), None);
    }

    #[test]
    fn web_search_geo_and_cache_write_duration() {
        let u = Usage { inp: 1000, out: 1000, cache_r: 0, cache_w: 1_000_000, ..Usage::default() };
        let x = Extra { cw_1h: 400_000, web_searches: 3, ..Extra::default() };
        // opus 5.5: 600k 5m writes at $5, 400k 1h writes at $8, 3 searches
        let want = 0.004 + 0.02 + 3.0 + 3.2 + 0.03;
        assert!((estimate_with("claude-opus-5-5", &u, &x).unwrap() - want).abs() < 1e-9);
        let us = Extra { us_only: true, ..x };
        assert!((estimate_with("claude-opus-5-5", &u, &us).unwrap() - want * 1.1).abs() < 1e-9);
    }

    #[test]
    fn logged_cost_is_held_to_its_tokens() {
        // 1M 5m writes on opus 5.5 cost $5; a log that priced them at the
        // 1h rate ($8) is held to $5.10
        let t = Some([0, 0, 0, 1_000_000, 0]);
        assert!((check_logged("claude-opus-5-5", t, 0, 8.0) - 5.1).abs() < 1e-9);
        assert_eq!(check_logged("claude-opus-5-5", t, 0, 5.0), 5.0);
        // haiku 5.5: anything up to the long-prompt price is plausible
        let h = Some([1_000_000, 0, 0, 0, 0]);
        assert_eq!(check_logged("claude-haiku-5-5", h, 0, 0.3), 0.3);
        assert_eq!(check_logged("unknown-model", h, 0, 0.3), 0.3);
        assert_eq!(check_logged("claude-opus-5-5", None, 0, 7.0), 7.0);
    }
}

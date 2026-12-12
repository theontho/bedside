//! Estimated cost of a response from its token counts, for agents whose log
//! does not record a cost (Claude Code, Codex, Antigravity, OpenCode, and
//! Copilot calls logged without AI credits). THIS IS AN ESTIMATE at list
//! prices: subscriptions, batch or partner pricing and discounts are not
//! modelled. Pi, Grok Build and Copilot log their own cost, used instead.
//! Claude Code writes its own running cost at exit (`cost-state` lines);
//! see `parse` for when that figure replaces the estimate.
//!
//! The prices are data, not code: `prices.toml` (next to this file, built
//! into the binary as the defaults), then a `prices.toml` next to the
//! user's config file, then the config's `[agent_prices]`, each overriding
//! the entries it lists. `bedside prices` prints the table in use.
use super::parse::Usage;
use std::sync::OnceLock;

/// The default price file.
pub const DEFAULTS: &str = include_str!("prices.toml");

/// USD per million tokens: input, output, cache read, cache write (5 min),
/// cache write (1 h).
pub type Rates = [f64; 5];

/// A long-prompt tier: prompts over the threshold pay these prices.
type Tier = (u64, Rates);

/// A price table: `[models]`, `[long]` and `[settings]` of the price files.
#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    /// (model, rates, where from), the name normalized (`norm`)
    pub models: Vec<(String, Rates, String)>,
    pub long: Vec<(String, Tier)>,
    pub copilot_usd_per_credit: f64,
    pub web_search_usd: f64,
    pub us_only: f64,
    pub fast: f64,
}

impl Default for Table {
    fn default() -> Table {
        Table { models: Vec::new(), long: Vec::new(), copilot_usd_per_credit: 0.01, web_search_usd: 0.01, us_only: 1.1, fast: 2.0 }
    }
}

/// "." and "-" are the same in model names ("claude-opus-5.5").
fn norm(m: &str) -> String {
    m.trim().to_ascii_lowercase().replace('.', "-")
}

fn nums(v: &str) -> Option<Vec<f64>> {
    let v = v.trim().strip_prefix('[')?.strip_suffix(']')?;
    v.split(',').filter(|x| !x.trim().is_empty()).map(|x| x.trim().replace('_', "").parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0)).collect()
}

/// "in, out, cache_read[, write_5m[, write_1h]]": missing write prices are
/// 1.25x and 2x input.
fn rates_of(n: &[f64]) -> Option<Rates> {
    if n.len() < 3 || n.len() > 5 {
        return None;
    }
    Some([n[0], n[1], n[2], n.get(3).copied().unwrap_or(n[0] * 1.25), n.get(4).copied().unwrap_or(n[0] * 2.0)])
}

/// `[agent_prices]` entries in the config: "in, out, cache_read[, ...]".
pub fn parse_entry(v: &str) -> Option<Rates> {
    let n: Vec<f64> = v.split(',').map(|x| x.trim().parse::<f64>()).collect::<Result<_, _>>().ok()?;
    if n.iter().any(|x| !x.is_finite() || *x < 0.0) {
        return None;
    }
    rates_of(&n)
}

/// One `[agent_prices]` line of the config: `model = "in, out, cache_read[,
/// write_5m, write_1h]"`, replacing an earlier entry for the same model.
pub fn config_entry(list: &mut Vec<(String, Rates)>, key: &str, val: &str) -> Result<(), String> {
    let p = parse_entry(val).ok_or_else(|| format!("{key}: want \"input, output, cache_read[, write_5m, write_1h]\" in USD per million tokens"))?;
    list.retain(|(m, _)| m != key);
    list.push((key.to_string(), p));
    Ok(())
}

impl Table {
    /// Apply a price file over the table: its entries replace those of the
    /// same name. `from` names it in `bedside prices`. Errors name the line.
    pub fn apply(&mut self, text: &str, from: &str) -> Result<(), String> {
        let mut sec = String::new();
        for (i, raw) in text.lines().enumerate() {
            let line = match raw.find('#') {
                // a '#' inside a quoted name is part of it
                Some(h) if raw[..h].matches('"').count() % 2 == 0 => &raw[..h],
                _ => raw,
            }
            .trim();
            if line.is_empty() {
                continue;
            }
            let err = |what: &str| format!("{from} line {}: {what}", i + 1);
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                sec = name.trim().to_string();
                if !matches!(sec.as_str(), "models" | "long" | "settings") {
                    return Err(err("unknown section (models, long or settings)"));
                }
                continue;
            }
            let (k, v) = line.split_once('=').ok_or_else(|| err("want key = value"))?;
            let k = k.trim().trim_matches('"');
            match sec.as_str() {
                "models" => {
                    let r = nums(v)
                        .and_then(|n| rates_of(&n))
                        .ok_or_else(|| err("want [input, output, cache read, write 5m, write 1h] in USD per million tokens"))?;
                    let k = norm(k);
                    self.models.retain(|(m, ..)| *m != k);
                    self.models.push((k, r, from.to_string()));
                }
                "long" => {
                    let n = nums(v).filter(|n| n.len() >= 4).ok_or_else(|| err("want [over N tokens, input, output, cache read, write 5m, write 1h]"))?;
                    let r = rates_of(&n[1..]).ok_or_else(|| err("want [over N tokens, input, output, cache read, write 5m, write 1h]"))?;
                    let k = norm(k);
                    self.long.retain(|(m, _)| *m != k);
                    self.long.push((k, (n[0] as u64, r)));
                }
                "settings" => {
                    let x: f64 = v.trim().parse().ok().filter(|x: &f64| x.is_finite() && *x >= 0.0).ok_or_else(|| err("want a number"))?;
                    match k {
                        "copilot_usd_per_credit" => self.copilot_usd_per_credit = x,
                        "web_search_usd" => self.web_search_usd = x,
                        "us_only" => self.us_only = x,
                        "fast" => self.fast = x,
                        _ => return Err(err("unknown setting")),
                    }
                }
                _ => return Err(err("a [models], [long] or [settings] section first")),
            }
        }
        Ok(())
    }

    pub fn defaults() -> Table {
        let mut t = Table::default();
        t.apply(DEFAULTS, "defaults").expect("the built-in prices.toml parses");
        t
    }

    /// The defaults, the user's price file (when there is one) and the
    /// config's `[agent_prices]`.
    pub fn load(cfg: &crate::config::Config) -> Result<Table, String> {
        let mut t = Table::defaults();
        let user = user_file(cfg);
        if let Ok(text) = std::fs::read_to_string(&user) {
            t.apply(&text, &user.display().to_string())?;
        }
        for (m, r) in &cfg.agent_prices {
            let k = norm(m);
            t.models.retain(|(x, ..)| *x != k);
            t.models.push((k, *r, "config [agent_prices]".into()));
        }
        Ok(t)
    }
}

/// The user's price file: `prices.toml` next to the config file.
pub fn user_file(cfg: &crate::config::Config) -> std::path::PathBuf {
    let c = if cfg.config_path.as_os_str().is_empty() { crate::config::default_path() } else { cfg.config_path.clone() };
    c.parent().map(|d| d.join("prices.toml")).unwrap_or_else(|| "prices.toml".into())
}

static TABLE: OnceLock<Table> = OnceLock::new();

/// Install the table (once, at start); without it the defaults are used.
pub fn set_table(t: Table) {
    let _ = TABLE.set(t);
}

pub fn table() -> &'static Table {
    TABLE.get_or_init(Table::defaults)
}

/// Load and install the table for `cfg`; a broken user file is reported
/// and the rest used.
pub fn install(cfg: &crate::config::Config) {
    match Table::load(cfg) {
        Ok(t) => set_table(t),
        Err(e) => {
            eprintln!("bedside: prices: {e}; using the defaults");
            let mut t = Table::defaults();
            for (m, r) in &cfg.agent_prices {
                t.models.push((norm(m), *r, "config [agent_prices]".into()));
            }
            set_table(t);
        }
    }
}

pub fn copilot_usd_per_credit() -> f64 {
    table().copilot_usd_per_credit
}

fn base_name(model: &str) -> String {
    let m = model.split('[').next().unwrap_or(model);
    let m = m.rsplit_once("anthropic.").map_or(m, |(_, r)| r);
    norm(m.rsplit_once('/').map_or(m, |(_, r)| r))
}

/// Prices of `model`, and its long-prompt tier when it has one.
fn rates_in(t: &Table, model: &str) -> Option<(Rates, Option<Tier>)> {
    let m = base_name(model);
    if m.is_empty() {
        return None;
    }
    let (k, p, _) = t.models.iter().filter(|(k, ..)| m.starts_with(k.as_str())).max_by_key(|(k, ..)| k.len())?;
    Some((*p, t.long.iter().find(|(l, _)| l == k).map(|(_, tier)| *tier)))
}

fn rates(model: &str) -> Option<(Rates, Option<Tier>)> {
    rates_in(table(), model)
}

/// Whether the price table has an entry for `model`.
pub fn has_price(model: &str) -> bool {
    rates(model).is_some()
}

#[cfg(test)]
pub fn lookup(model: &str) -> Option<Rates> {
    rates(model).map(|(p, _)| p)
}

/// `bedside prices [--defaults]`: the table in use, or the default file.
pub fn print(cfg: &crate::config::Config, defaults: bool) -> std::io::Result<()> {
    if defaults {
        print!("{DEFAULTS}");
        return Ok(());
    }
    let t = Table::load(cfg).map_err(std::io::Error::other)?;
    println!("# user overrides: {}{}", user_file(cfg).display(), if user_file(cfg).exists() { "" } else { " (none)" });
    println!("# settings: copilot_usd_per_credit {} · web_search_usd {} · us_only {} · fast {}", t.copilot_usd_per_credit, t.web_search_usd, t.us_only, t.fast);
    println!("{:<24} {:>8} {:>8} {:>8} {:>8} {:>8}  from", "model (USD per M)", "input", "output", "cached", "write5m", "write1h");
    let mut ms = t.models.clone();
    ms.sort_by(|a, b| a.0.cmp(&b.0));
    for (m, r, from) in ms {
        println!("{m:<24} {:>8} {:>8} {:>8} {:>8} {:>8}  {from}", r[0], r[1], r[2], r[3], r[4]);
    }
    for (m, (over, r)) in &t.long {
        println!("{m:<24} over {over} prompt tokens: {:?}", r);
    }
    Ok(())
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
    let mut usd = priced(&p, [u.inp, u.out, u.cache_r, u.cache_w - cw_1h, cw_1h]) + x.web_searches as f64 * table().web_search_usd;
    if x.fast {
        usd *= table().fast;
    }
    if x.us_only {
        usd *= table().us_only;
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
    let ws = web_searches as f64 * table().web_search_usd;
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
    fn price_files_override_by_entry_and_say_where_they_break() {
        let mut t = Table::defaults();
        let n = t.models.len();
        // dots and dashes are the same; Copilot's names find Anthropic's entries
        assert_eq!(rates_in(&t, "claude-opus-5.5").unwrap().0[0], 4.0);
        assert_eq!(rates_in(&t, "gpt-6.1-sol").unwrap().0, [2.0, 10.0, 0.10, 2.5, 4.0]);
        assert_eq!(rates_in(&t, "gemini-4-neon-high").unwrap().0[3], 0.0);
        let user =
            "# mine\n[settings]\ncopilot_usd_per_credit = 0.02\n[models]\n\"gpt-6.1-sol\" = [1, 2, 0.5]  # cheaper\n\"my-model#2\" = [3, 4, 0.3, 3.75, 6]\n";
        t.apply(user, "user").unwrap();
        assert_eq!(t.models.len(), n + 1, "an override replaces, a new name adds");
        assert_eq!(rates_in(&t, "gpt-6.1-sol").unwrap().0, [1.0, 2.0, 0.5, 1.25, 2.0]);
        assert_eq!(rates_in(&t, "my-model#2").unwrap().0[0], 3.0);
        assert_eq!(t.copilot_usd_per_credit, 0.02);
        assert_eq!(rates_in(&t, "claude-opus-5-5").unwrap().0[0], 4.0, "the rest stays");
        for (bad, why) in [
            ("[models]\nx = [1, 2]", "line 2"),
            ("[prices]", "unknown section"),
            ("x = 1", "section first"),
            ("[settings]\nfoo = 1", "unknown setting"),
            ("[models]\nx = [1, -2, 3]", "line 2"),
        ] {
            let e = Table::defaults().apply(bad, "f").unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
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

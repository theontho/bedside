//! Privacy and secret redaction for `bedside report-issue`.
//!
//! Two layers:
//! 1. Secrets (tokens, API keys, passwords, auth headers, URL credentials,
//!    webhooks, token files) are ALWAYS scrubbed, even when `--no-redact` is
//!    passed.
//! 2. Personal / environment identifiers (hostnames, IPs, MACs, UUIDs,
//!    serials, usernames, home paths, custom paths, and process/job/repo/agent
//!    names) are scrubbed by default and kept only when `--no-redact` is
//!    explicitly passed.

use std::collections::BTreeSet;

/// Context for redacting diagnostic text, `config.toml`, `INFO` frames, and logs.
#[derive(Clone, Debug)]
pub struct Redactor {
    /// True by default; false only when `--no-redact` was passed.
    pub redact_pii: bool,
    /// Known hostnames / remote targets to scrub (when `redact_pii` is true).
    hosts: Vec<String>,
    /// Known usernames to scrub (when `redact_pii` is true).
    users: Vec<String>,
    /// Known home directory prefixes (without trailing slash).
    homes: Vec<String>,
    /// Configured non-home custom paths (data_dir, socket, config_path, etc.).
    custom_paths: Vec<String>,
    /// Literal secret strings (ALWAYS scrubbed, even with `--no-redact`).
    secrets: Vec<String>,
}

/// Safe system/hardware short words that must never be scrubbed as bare words
/// even if a machine's username happens to match one (e.g. `$USER = mac`).
const SAFE_BARE_WORDS: &[&str] = &[
    "mac", "root", "admin", "user", "users", "home", "local", "linux", "macos", "darwin", "windows", "win", "bsd", "unix", "cpu", "gpu", "mem", "ram", "rom",
    "fan", "fans", "temp", "power", "sys", "dev", "var", "opt", "bin", "usr", "lib", "etc", "tmp", "run", "net", "drm", "amd", "arm", "x86", "intel", "nvidia",
    "apple", "orin", "jetson", "xeon", "core", "dram", "rapl", "hwmon", "smc", "nvml", "nvgpu", "gk20a", "log", "logs", "info", "ok", "err", "error", "warn",
    "true", "false", "none", "null", "auto", "off", "on", "host", "data", "pipe", "sock", "socket", "bedside",
];

/// Standard bedside paths under a home directory: keep the relative structure
/// after `~/` (or `%USERPROFILE%\`) while hiding the username and home root.
const SAFE_HOME_SUBPATHS: &[&str] = &[
    "/.config/bedside",
    "/.local/state/bedside",
    "/.local/share/bedside",
    "/.local/bin/bedside",
    "/.config/systemd/user/bedside.service",
    "/Library/Logs/bedside.log",
    "/Library/LaunchAgents/com.theontho.bedside",
    "\\AppData\\Local\\bedside",
    "\\AppData\\Roaming\\bedside",
];

/// Secret key substrings (case-insensitive): values for these keys are ALWAYS
/// redacted, even when `--no-redact` is active.
const SECRET_KEY_PARTS: &[&str] =
    &["token", "secret", "password", "passwd", "apikey", "api_key", "credential", "webhook", "auth_key", "private_key", "access_key", "bearer", "cookie"];

/// Known secret token prefixes that should ALWAYS be redacted anywhere in text.
const SECRET_PREFIXES: &[&str] =
    &["sk-ant-", "sk-proj-", "sk-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "glpat-", "xoxb-", "xoxp-", "xoxa-", "xoxr-", "AKIA", "AIza"];

/// Structured work-identifying key names scrubbed in logs/text under default redaction.
const WORK_KEYS: &[&str] = &["job", "repo", "agent", "session", "worktree", "branch", "cmdline", "proc", "project", "cwd"];

/// Structured serial/hardware-ID key names scrubbed under default redaction.
const SERIAL_KEYS: &[&str] = &["serial", "serial_number", "board_serial", "product_serial", "chassis_serial", "product_uuid", "machine_id", "sys_serial"];

/// Private / internal FQDN suffixes scrubbed under default redaction.
const PRIVATE_TLDS: &[&str] = &[".local", ".lan", ".ts.net", ".internal", ".corp", ".home.arpa", ".localdomain"];

impl Redactor {
    pub fn new(redact_pii: bool) -> Self {
        Self { redact_pii, hosts: Vec::new(), users: Vec::new(), homes: Vec::new(), custom_paths: Vec::new(), secrets: Vec::new() }
    }

    /// Populate from the current environment and loaded configuration.
    pub fn from_env_and_config(redact_pii: bool, cfg: &crate::config::Config, target_host: Option<&str>) -> Self {
        let mut r = Self::new(redact_pii);
        let h = crate::sys::hostname();
        r.add_host(&h);
        if let Some((short, _)) = h.split_once('.') {
            r.add_host(short);
        }
        if let Some(th) = target_host {
            r.add_host(th);
        }
        for host in &cfg.hosts {
            r.add_host(&host.name);
            r.add_host(&host.addr);
            if !host.token.is_empty() {
                r.add_secret(&host.token);
            }
        }
        if !cfg.discovery.name.is_empty() {
            r.add_host(&cfg.discovery.name);
        }
        if !cfg.discovery.token.is_empty() {
            r.add_secret(&cfg.discovery.token);
        }
        for ch in &cfg.collector.per_host {
            r.add_host(&ch.name);
            r.add_host(&ch.addr);
            r.add_host(&ch.ssh);
            if !ch.token.is_empty() {
                r.add_secret(&ch.token);
            }
        }
        for key in ["USER", "LOGNAME", "USERNAME"] {
            if let Some(u) = crate::sys::getenv(key) {
                r.add_user(&u);
            }
        }
        for key in ["HOME", "USERPROFILE"] {
            if let Some(home) = crate::sys::getenv(key) {
                r.add_home(&home);
            }
        }
        // Register configured paths (and any custom macOS helper socket) so
        // non-home custom paths like `--data /srv/customer/metrics` or
        // `--socket /run/customer.sock` are scrubbed under default redaction.
        r.add_custom_path(&cfg.data_dir.to_string_lossy());
        r.add_custom_path(&cfg.config_path.to_string_lossy());
        r.add_custom_path(&cfg.socket);
        r.add_custom_path(&cfg.collector.dir.to_string_lossy());
        r.add_custom_path(&cfg.agent_coord_dir.to_string_lossy());
        if !cfg.tokens.as_os_str().is_empty() {
            r.add_custom_path(&cfg.tokens.to_string_lossy());
        }
        if let Some(hs) = crate::sys::getenv("BEDSIDE_HELPER_SOCK") {
            r.add_custom_path(&hs);
        }
        r
    }

    pub fn add_host(&mut self, host: &str) {
        let trimmed = host.trim();
        if trimmed.len() < 2 {
            return;
        }
        // Strip scheme / user@ / :port for extra coverage.
        let mut candidates = vec![trimmed.to_string()];
        let stripped = trimmed.strip_prefix("ssh://").or_else(|| trimmed.strip_prefix("unix:")).unwrap_or(trimmed);
        let no_user = stripped.rsplit_once('@').map_or(stripped, |(_, h)| h);
        let host_only = if no_user.starts_with('[') {
            no_user.split(']').next().unwrap_or(no_user).trim_start_matches('[')
        } else {
            no_user.split(':').next().unwrap_or(no_user)
        };
        if host_only.len() >= 2 && host_only != trimmed {
            candidates.push(host_only.to_string());
        }
        if let Some((short, _)) = host_only.split_once('.')
            && short.len() >= 2
        {
            candidates.push(short.to_string());
        }
        for c in candidates {
            if c.len() >= 2 && !is_safe_bare_word(&c) && !self.hosts.iter().any(|x| x.eq_ignore_ascii_case(&c)) {
                self.hosts.push(c);
            }
        }
        self.hosts.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }

    pub fn add_user(&mut self, user: &str) {
        let u = user.trim();
        if u.len() >= 2 && !self.users.iter().any(|x| x == u) {
            self.users.push(u.to_string());
            self.users.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    pub fn add_home(&mut self, home: &str) {
        let h = home.trim().trim_end_matches(['/', '\\']);
        if h.len() > 2 && !self.homes.iter().any(|x| x == h) {
            self.homes.push(h.to_string());
            self.homes.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    pub fn add_custom_path(&mut self, path: &str) {
        let p = path.trim().trim_end_matches(['/', '\\']);
        if p.len() < 4 || p.starts_with("\\\\.\\pipe\\") || !looks_like_fs_path(p) || is_safe_system_path(p, &self.homes) {
            return;
        }
        if !self.custom_paths.iter().any(|x| x == p) {
            self.custom_paths.push(p.to_string());
            self.custom_paths.sort_by_key(|s| std::cmp::Reverse(s.len()));
        }
    }

    pub fn add_secret(&mut self, secret: &str) {
        let s = secret.trim();
        if s.len() >= 4 && !self.secrets.iter().any(|x| x == s) {
            self.secrets.push(s.to_string());
            self.secrets.sort_by_key(|x| std::cmp::Reverse(x.len()));
        }
    }

    /// Redact free-form text (logs, error messages, command output, notes).
    pub fn text(&self, input: &str) -> String {
        if input.is_empty() {
            return String::new();
        }
        // Layer 1: secrets (ALWAYS active, even with --no-redact)
        let mut out = self.scrub_secrets(input);
        if !self.redact_pii {
            return out;
        }
        // Layer 2: PII & environment identifiers
        out = scrub_home_paths(&out, &self.homes);
        out = scrub_custom_paths(&out, &self.custom_paths);
        out = scrub_uuids(&out);
        out = scrub_macs(&out);
        out = scrub_ips(&out);
        out = scrub_serial_kvs(&out);
        out = scrub_work_kvs(&out);
        out = scrub_user_at_host(&out);
        out = scrub_private_fqdns(&out);
        out = scrub_known_hosts(&out, &self.hosts);
        out = scrub_known_users(&out, &self.users);
        out
    }

    /// Redact a single log line, also scrubbing the syslog / journalctl
    /// hostname column (`2026-... HOST unit[pid]:` or `Dec 13 10:00:00 HOST ...`).
    pub fn log_line(&self, line: &str) -> String {
        let pre = if self.redact_pii { scrub_syslog_host(line) } else { line.to_string() };
        self.text(&pre)
    }

    /// Redact one `INFO` `key=value` pair. Returns `(key, redacted_value)`.
    pub fn info_pair(&self, key: &str, val: &str) -> (String, String) {
        let k_low = key.to_ascii_lowercase();
        if is_secret_key(&k_low) {
            return (key.to_string(), "<redacted-secret>".to_string());
        }
        if !self.redact_pii {
            return (key.to_string(), self.scrub_secrets(val));
        }
        match key {
            "host" => (key.to_string(), "<redacted-host>".to_string()),
            "machine_id" => (key.to_string(), "<redacted-uuid>".to_string()),
            _ if key.starts_with("fs.") && is_home_path(val, &self.homes) => (key.to_string(), "<redacted-path>".to_string()),
            _ => (key.to_string(), self.text(val)),
        }
    }

    /// Redact a `config.toml` file structurally (preserving comments and safe
    /// tuning knobs while scrubbing tokens, secrets, hosts, IPs, custom paths,
    /// and webhook URLs).
    pub fn config_toml(&self, raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut section = String::new();
        let mut host_idx = 0usize;
        let mut rule_idx = 0usize;
        for (i, line) in raw.lines().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                out.push_str(&self.text(line));
                continue;
            }
            let (header_part, header_comment) = split_toml_comment(trimmed);
            let header_trimmed = header_part.trim();
            if header_trimmed.starts_with('[') && header_trimmed.ends_with(']') {
                let sec = normalize_toml_section(header_trimmed);
                section = sec.clone();
                if self.redact_pii && sec.starts_with("collector.host.") {
                    host_idx += 1;
                    out.push_str(&format!("[collector.host.host-{host_idx}]"));
                    append_comment(&mut out, header_comment, self);
                } else {
                    out.push_str(&self.text(line));
                }
                continue;
            }
            let Some((lhs, rhs)) = line.split_once('=') else {
                out.push_str(&self.text(line));
                continue;
            };
            let key = unquote_toml_key(lhs.trim());
            let key_low = key.to_ascii_lowercase();
            let (val_part, comment_part) = split_toml_comment(rhs);
            let val_trimmed = val_part.trim();

            // [hosts] entries can be `name = "addr"` or `name = { addr = "...", token = "..." }`.
            // Handle before generic `is_secret_key` so host names containing words like "secret"
            // or "key" still get their host key scrubbed.
            if section == "hosts" {
                let lhs_out = if self.redact_pii {
                    host_idx += 1;
                    format!("host-{host_idx} ")
                } else {
                    lhs.to_string()
                };
                if val_trimmed.starts_with('{') {
                    let red_inline = self.redact_inline_table(val_trimmed);
                    out.push_str(&lhs_out);
                    out.push_str("= ");
                    out.push_str(&red_inline);
                } else if self.redact_pii {
                    out.push_str(&lhs_out);
                    out.push_str("= \"<redacted-addr>\"");
                } else {
                    out.push_str(&lhs_out);
                    out.push_str("= ");
                    out.push_str(&self.scrub_secrets(val_trimmed));
                }
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // Always redact secret keys in ANY section, even with --no-redact.
            if is_secret_key(&key_low)
                || (section == "api" && key_low == "tokens")
                || (section == "discovery" && matches!(key_low.as_str(), "token" | "keys"))
                || (section.starts_with("collector.host.") && key_low == "token")
            {
                out.push_str(lhs);
                out.push_str("= \"<redacted-secret>\"");
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // [plug] url: always scrub credentials/webhooks; under default redaction, scrub entire URL.
            if section == "plug" && key_low == "url" {
                out.push_str(lhs);
                if self.redact_pii {
                    out.push_str("= \"<redacted-url>\"");
                } else {
                    out.push_str("= ");
                    out.push_str(&self.scrub_secrets(val_trimmed));
                }
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // [alerts] command: shell commands can embed arbitrary credentials (e.g.
            // `curl --user user:pass`), so omit this field in BOTH default and --no-redact modes.
            if section == "alerts" && key_low == "command" {
                out.push_str(lhs);
                out.push_str("= \"<redacted-command>\"");
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // [alerts.rules]: keep threshold logic, scrub host references in rule names/bodies.
            if section == "alerts.rules" && self.redact_pii {
                let new_val = redact_host_metric_refs(&self.text(val_trimmed));
                let new_key = if key_contains_known_host(key, &self.hosts) {
                    rule_idx += 1;
                    format!("rule-{rule_idx} ")
                } else {
                    lhs.to_string()
                };
                out.push_str(&new_key);
                out.push_str("= ");
                out.push_str(&new_val);
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // [api] listen: scrub IPs/hostnames under default redaction.
            if section == "api" && key_low == "listen" && self.redact_pii {
                out.push_str(lhs);
                out.push_str("= ");
                out.push_str(&self.text(val_trimmed));
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // [discovery] name: scrub advertised hostname under default redaction.
            if section == "discovery" && key_low == "name" && self.redact_pii {
                out.push_str(lhs);
                out.push_str("= \"<redacted-host>\"");
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // [collector] hosts / dir / [collector.host.*] addr / ssh
            if self.redact_pii
                && ((section == "collector" && matches!(key_low.as_str(), "hosts" | "dir"))
                    || (section.starts_with("collector.host.") && matches!(key_low.as_str(), "addr" | "ssh")))
            {
                let placeholder = if key_low == "hosts" {
                    "[\"<redacted-host>\"]"
                } else if key_low == "dir" {
                    "\"<redacted-path>\""
                } else {
                    "\"<redacted-addr>\""
                };
                out.push_str(lhs);
                out.push_str("= ");
                out.push_str(placeholder);
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // Custom path keys in root section (data_dir, socket, agent_coord_dir, cgroup_root, *_dir, *_db, *_path)
            if self.redact_pii
                && (matches!(key_low.as_str(), "data_dir" | "socket" | "agent_coord_dir" | "cgroup_root" | "claude_dir" | "codex_dir" | "opencode_db")
                    || key_low.ends_with("_dir")
                    || key_low.ends_with("_path")
                    || key_low.ends_with("_file")
                    || key_low.ends_with("_db"))
            {
                out.push_str(lhs);
                out.push_str("= \"<redacted-path>\"");
                append_comment(&mut out, comment_part, self);
                continue;
            }

            // Everything else: still run text redaction (secrets always, PII when enabled).
            out.push_str(lhs);
            out.push_str("= ");
            out.push_str(&self.text(val_trimmed));
            append_comment(&mut out, comment_part, self);
        }
        out
    }

    /// Redact an inline TOML table such as `{ addr = "1.2.3.4:7777", token = "file:/k" }`.
    fn redact_inline_table(&self, table: &str) -> String {
        let inner = table.trim().trim_start_matches('{').trim_end_matches('}');
        let mut parts = Vec::new();
        for item in split_inline_items(inner) {
            let Some((k, v)) = item.split_once('=') else {
                parts.push(self.text(item.trim()));
                continue;
            };
            let kt = k.trim();
            let kl = unquote_toml_key(kt).to_ascii_lowercase();
            let vt = v.trim();
            if is_secret_key(&kl) {
                parts.push(format!("{kt} = \"<redacted-secret>\""));
            } else if self.redact_pii && matches!(kl.as_str(), "addr" | "host" | "ssh") {
                parts.push(format!("{kt} = \"<redacted-addr>\""));
            } else {
                parts.push(format!("{kt} = {}", self.text(vt)));
            }
        }
        format!("{{ {} }}", parts.join(", "))
    }

    /// Layer 1: always redact tokens, passwords, auth headers, URL credentials,
    /// webhooks, and known literal secrets.
    fn scrub_secrets(&self, input: &str) -> String {
        let mut out = input.to_string();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), "<redacted-secret>");
            }
        }
        out = scrub_url_creds_and_webhooks(&out);
        out = scrub_auth_headers(&out);
        out = scrub_secret_prefixes(&out);
        out = scrub_secret_kvs(&out);
        out
    }
}

fn append_comment(out: &mut String, comment: Option<&str>, redactor: &Redactor) {
    if let Some(c) = comment {
        out.push(' ');
        out.push_str(&redactor.text(c));
    }
}

fn split_toml_comment(s: &str) -> (&str, Option<&str>) {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    for (i, ch) in s.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '\\' if in_dq => esc = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            '#' if !in_dq && !in_sq => return (&s[..i], Some(&s[i..])),
            _ => {}
        }
    }
    (s, None)
}

fn split_inline_items(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut in_dq = false;
    let mut in_sq = false;
    let mut esc = false;
    for (i, ch) in s.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '\\' if in_dq => esc = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            ',' if !in_dq && !in_sq => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() && !s[start..].trim().is_empty() {
        out.push(&s[start..]);
    }
    out
}

fn is_safe_bare_word(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    SAFE_BARE_WORDS.contains(&low.as_str())
}

fn is_secret_key(low: &str) -> bool {
    SECRET_KEY_PARTS.iter().any(|p| low.contains(p))
}

fn key_contains_known_host(key: &str, hosts: &[String]) -> bool {
    let low = key.to_ascii_lowercase();
    hosts.iter().any(|h| h.len() >= 3 && low.contains(&h.to_ascii_lowercase()))
}

fn redact_host_metric_refs(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("host.") {
        out.push_str(&rest[..pos + 5]);
        let after = &rest[pos + 5..];
        if let Some(dot) = after.find('.') {
            out.push_str("<redacted-host>");
            rest = &after[dot..];
        } else {
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '+' | '=' | ':' | '~')
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Scrub URL credentials (`scheme://user:pass@host`) and webhook URLs.
fn scrub_url_creds_and_webhooks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("://") {
        // Walk backwards for the scheme name.
        let before = &rest[..idx];
        let scheme_start = before.rfind(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '+' | '-' | '.')).map_or(0, |p| p + 1);
        let scheme = &before[scheme_start..];
        if scheme.is_empty() || !scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
            out.push_str(&rest[..idx + 3]);
            rest = &rest[idx + 3..];
            continue;
        }
        out.push_str(&rest[..scheme_start]);
        let url_start = &rest[scheme_start..];
        let url_end = url_start.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | ',' | ';')).unwrap_or(url_start.len());
        let url = &url_start[..url_end];
        let lower = url.to_ascii_lowercase();
        let is_webhook = lower.contains("hooks.slack.com")
            || lower.contains("discord.com/api/webhooks")
            || lower.contains("discordapp.com/api/webhooks")
            || lower.contains("hooks.zapier.com")
            || lower.contains("webhook");
        if is_webhook {
            out.push_str("<redacted-webhook>");
        } else {
            let after_scheme = &url[scheme.len() + 3..];
            let authority_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
            let authority = &after_scheme[..authority_end];
            let mut rebuilt = String::new();
            rebuilt.push_str(scheme);
            rebuilt.push_str("://");
            if let Some((_, host_part)) = authority.rsplit_once('@') {
                rebuilt.push_str("<redacted-secret>@");
                rebuilt.push_str(host_part);
            } else {
                rebuilt.push_str(authority);
            }
            let tail = &after_scheme[authority_end..];
            // Also scrub sensitive query parameters (?token=..., &api_key=...).
            if let Some(qpos) = tail.find('?') {
                rebuilt.push_str(&tail[..qpos + 1]);
                let query = &tail[qpos + 1..];
                for (qi, pair) in query.split('&').enumerate() {
                    if qi > 0 {
                        rebuilt.push('&');
                    }
                    if let Some((qk, _)) = pair.split_once('=')
                        && is_secret_key(&qk.to_ascii_lowercase())
                    {
                        rebuilt.push_str(qk);
                        rebuilt.push_str("=<redacted-secret>");
                        continue;
                    }
                    rebuilt.push_str(pair);
                }
            } else {
                rebuilt.push_str(tail);
            }
            out.push_str(&rebuilt);
        }
        rest = &url_start[url_end..];
    }
    out.push_str(rest);
    out
}

/// Scrub `Authorization: Bearer ...` / `Bearer <token>` / `Basic <token>` / `X-Api-Key: ...`.
fn scrub_auth_headers(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &input[i..];
        let low = rest.to_ascii_lowercase();
        let matched = if low.starts_with("authorization:") {
            Some((14, true))
        } else if low.starts_with("x-api-key:") {
            Some((10, false))
        } else if low.starts_with("bearer ") && (i == 0 || !is_word_char(input[..i].chars().next_back().unwrap_or(' '))) {
            Some((7, false))
        } else {
            None
        };
        if let Some((prefix_len, is_auth)) = matched {
            out.push_str(&rest[..prefix_len]);
            let mut j = i + prefix_len;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() && bytes[j] != b'\n' && bytes[j] != b'\r' {
                out.push(bytes[j] as char);
                j += 1;
            }
            if is_auth {
                let tail = &input[j..];
                let tl = tail.to_ascii_lowercase();
                if tl.starts_with("bearer ") || tl.starts_with("basic ") {
                    let scheme_len = if tl.starts_with("bearer ") { 7 } else { 6 };
                    out.push_str(&tail[..scheme_len]);
                    j += scheme_len;
                }
            }
            while j < bytes.len() && !matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b',' | b';' | b')' | b']') {
                j += 1;
            }
            out.push_str("<redacted-secret>");
            i = j;
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Scrub well-known API key prefixes (e.g. `ghp_...`, `sk-...`, `xoxb-...`, `AKIA...`).
fn scrub_secret_prefixes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let prev_ok = i == 0 || !is_word_char(input[..i].chars().next_back().unwrap_or(' '));
        let mut hit = false;
        if prev_ok {
            for pref in SECRET_PREFIXES {
                if let Some(tail) = rest.strip_prefix(pref) {
                    let tok_len = tail.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-')).unwrap_or(tail.len());
                    if tok_len >= 6 {
                        out.push_str("<redacted-secret>");
                        i += pref.len() + tok_len;
                        hit = true;
                        break;
                    }
                }
            }
        }
        if !hit {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Scrub `key=value` or `key: value` when `key` is a secret key name.
fn scrub_secret_kvs(input: &str) -> String {
    scrub_key_values(input, is_secret_key, "<redacted-secret>")
}

fn scrub_serial_kvs(input: &str) -> String {
    scrub_key_values(input, |k| SERIAL_KEYS.contains(&k), "<redacted-serial>")
}

fn scrub_work_kvs(input: &str) -> String {
    scrub_key_values(input, |k| WORK_KEYS.contains(&k), "<redacted-work>")
}

fn scrub_key_values(input: &str, match_key: impl Fn(&str) -> bool, placeholder: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let ch = rest.chars().next().unwrap();
        let prev_ok = i == 0 || !is_word_char(input[..i].chars().next_back().unwrap_or(' '));
        let parsed_key = if (ch == '"' || ch == '\'') && prev_ok {
            // Quoted key (e.g. JSON `"password":"..."` or `'api_key': '...'`)
            let inner = &rest[1..];
            let klen = inner.find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-').unwrap_or(inner.len());
            if klen > 0 && inner[klen..].starts_with(ch) { Some((&inner[..klen], 1 + klen + 1)) } else { None }
        } else if prev_ok && ch.is_ascii_alphabetic() {
            let klen = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-').unwrap_or(rest.len());
            Some((&rest[..klen], klen))
        } else {
            None
        };
        if let Some((key, key_span)) = parsed_key {
            let after_key = &rest[key_span..];
            let sep_trim = after_key.trim_start_matches([' ', '\t']);
            if let Some(sep_char) = sep_trim.chars().next().filter(|&c| c == '=' || c == ':') {
                let low_key = key.to_ascii_lowercase();
                if match_key(&low_key) {
                    let sep_offset = key_span + (after_key.len() - sep_trim.len()) + 1;
                    let after_sep = &rest[sep_offset..];
                    let ws_len = after_sep.len() - after_sep.trim_start_matches([' ', '\t']).len();
                    let val_start = &after_sep[ws_len..];
                    if !val_start.is_empty() && !val_start.starts_with('\n') && !val_start.starts_with('\r') {
                        // Do not re-redact an existing `<redacted-...>` placeholder.
                        if val_start.starts_with("<redacted-") || val_start.starts_with("\"<redacted-") || val_start.starts_with("'<redacted-") {
                            out.push_str(&rest[..sep_offset + ws_len]);
                            i += sep_offset + ws_len;
                            continue;
                        }
                        out.push_str(&rest[..sep_offset + ws_len]);
                        let consumed = if let Some(q) = val_start.chars().next().filter(|&c| c == '"' || c == '\'') {
                            out.push(q);
                            out.push_str(placeholder);
                            if let Some(end_idx) = find_unescaped_quote(&val_start[1..], q) {
                                out.push(q);
                                1 + end_idx + 1
                            } else {
                                val_start.find(['\n', '\r']).unwrap_or(val_start.len())
                            }
                        } else {
                            let end =
                                val_start.find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '}' | '"' | '\'')).unwrap_or(val_start.len());
                            // Ignore bare separator with no value (e.g. "token: \n")
                            if end == 0 {
                                let _ = sep_char;
                                0
                            } else {
                                out.push_str(placeholder);
                                end
                            }
                        };
                        i += sep_offset + ws_len + consumed;
                        continue;
                    }
                }
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_unescaped_quote(s: &str, quote: char) -> Option<usize> {
    let mut esc = false;
    for (idx, c) in s.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        if c == '\\' {
            esc = true;
        } else if c == quote {
            return Some(idx);
        } else if c == '\n' || c == '\r' {
            return None;
        }
    }
    None
}

fn looks_like_fs_path(p: &str) -> bool {
    p.starts_with('/') || (p.len() >= 3 && p.as_bytes()[0].is_ascii_alphabetic() && p.as_bytes()[1] == b':' && matches!(p.as_bytes()[2], b'\\' | b'/'))
}

fn is_safe_system_path(p: &str, homes: &[String]) -> bool {
    if p == "/var/run/bedside-helper.sock" {
        return true;
    }
    for h in homes {
        if let Some(rest) = p.strip_prefix(h.as_str())
            && SAFE_HOME_SUBPATHS.iter().any(|sp| rest.starts_with(sp))
        {
            return true;
        }
    }
    false
}

fn scrub_custom_paths(input: &str, paths: &[String]) -> String {
    let mut out = input.to_string();
    for p in paths {
        if out.contains(p.as_str()) {
            out = out.replace(p.as_str(), "<redacted-path>");
        }
    }
    out
}

fn unquote_toml_key(k: &str) -> &str {
    let t = k.trim();
    if t.len() >= 2 && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\''))) { &t[1..t.len() - 1] } else { t }
}

fn normalize_toml_section(header: &str) -> String {
    let inner = header.trim().trim_matches(['[', ']']).trim();
    inner.split('.').map(unquote_toml_key).collect::<Vec<_>>().join(".")
}

fn is_home_path(p: &str, homes: &[String]) -> bool {
    for h in homes {
        if let Some(rest) = p.strip_prefix(h.as_str())
            && (rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\'))
        {
            return true;
        }
    }
    p.starts_with("/Users/") || p.starts_with("/home/") || p.starts_with("/var/home/") || p.starts_with("/root/") || p == "/root" || p.contains(":\\Users\\")
}

/// Scrub home paths and usernames inside paths. Standard bedside paths keep
/// their `~/...` suffix; other home paths become `<redacted-path>` so repo,
/// project, or worktree names cannot leak.
fn scrub_home_paths(input: &str, homes: &[String]) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        // Check explicit known $HOME prefixes first.
        let mut matched_prefix: Option<(usize, &str)> = None;
        for h in homes {
            if let Some(after) = rest.strip_prefix(h.as_str())
                && after.chars().next().is_none_or(|c| c == '/' || c == '\\' || !is_token_char(c))
            {
                let tilde = if h.contains('\\') { "%USERPROFILE%" } else { "~" };
                matched_prefix = Some((h.len(), tilde));
                break;
            }
        }
        // Check generic OS home prefixes (/Users/<user>, /home/<user>, /var/home/<user>, C:\Users\<user>).
        if matched_prefix.is_none() {
            for pat in ["/var/home/", "/Users/", "/home/"] {
                if let Some(after) = rest.strip_prefix(pat) {
                    let ulen = after.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.')).unwrap_or(after.len());
                    if ulen > 0 {
                        matched_prefix = Some((pat.len() + ulen, "~"));
                        break;
                    }
                }
            }
        }
        if matched_prefix.is_none() && rest.len() >= 10 {
            let b = rest.as_bytes();
            if b[0].is_ascii_alphabetic() && rest[1..].starts_with(":\\Users\\") {
                let after = &rest[9..];
                let ulen = after.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.')).unwrap_or(after.len());
                if ulen > 0 {
                    matched_prefix = Some((9 + ulen, "%USERPROFILE%"));
                }
            }
        }
        if let Some((plen, tilde)) = matched_prefix {
            let tail = &rest[plen..];
            let tail_len =
                tail.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ',' | ';' | ')' | ']' | '}' | '>' | '<')).unwrap_or(tail.len());
            let sub = &tail[..tail_len];
            if sub.is_empty() {
                out.push_str("<redacted-home>");
            } else if SAFE_HOME_SUBPATHS.iter().any(|safe| sub.starts_with(safe)) {
                out.push_str(tilde);
                out.push_str(sub);
            } else {
                out.push_str("<redacted-path>");
            }
            i += plen + tail_len;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Scrub UUIDs (`8-4-4-4-12` hex).
fn scrub_uuids(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let b = input.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 36 <= b.len() && (i == 0 || !b[i - 1].is_ascii_hexdigit()) && (i + 36 == b.len() || !b[i + 36].is_ascii_hexdigit()) && is_uuid(&b[i..i + 36]) {
            out.push_str("<redacted-uuid>");
            i += 36;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_uuid(b: &[u8]) -> bool {
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter().enumerate().all(|(idx, &c)| matches!(idx, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
}

/// Scrub MAC addresses (`xx:xx:xx:xx:xx:xx` or `xx-xx-xx-xx-xx-xx`).
fn scrub_macs(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let b = input.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if i + 17 <= b.len() && (i == 0 || !b[i - 1].is_ascii_hexdigit()) && (i + 17 == b.len() || !b[i + 17].is_ascii_hexdigit()) && is_mac(&b[i..i + 17]) {
            out.push_str("<redacted-mac>");
            i += 17;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_mac(b: &[u8]) -> bool {
    if b.len() != 17 {
        return false;
    }
    let sep = b[2];
    if sep != b':' && sep != b'-' {
        return false;
    }
    for g in 0..6 {
        let p = g * 3;
        if !b[p].is_ascii_hexdigit() || !b[p + 1].is_ascii_hexdigit() {
            return false;
        }
        if g < 5 && b[p + 2] != sep {
            return false;
        }
    }
    true
}

/// Scrub IPv4 (with optional `:port` or `/cidr`) and IPv6 addresses.
fn scrub_ips(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let b = input.as_bytes();
    let mut i = 0;
    while i < b.len() {
        // Bracketed IPv6: `[::1]:7777` or `[fe80::1]`
        if b[i] == b'['
            && let Some(close) = input[i + 1..].find(']')
        {
            let inside = &input[i + 1..i + 1 + close];
            if is_ipv6(inside) {
                let mut end = i + 1 + close + 1;
                if end < b.len() && b[end] == b':' {
                    let p_end = input[end + 1..].find(|c: char| !c.is_ascii_digit()).unwrap_or(b.len() - end - 1);
                    if p_end > 0 {
                        end += 1 + p_end;
                    }
                }
                out.push_str("<redacted-ip>");
                i = end;
                continue;
            }
        }
        // IPv4: `a.b.c.d` (+ optional `:port` or `/cidr`)
        if b[i].is_ascii_digit() {
            let prev = if i == 0 { None } else { Some(b[i - 1]) };
            let prev_ok = prev.is_none_or(|c| !c.is_ascii_alphanumeric() && c != b'.' && c != b'_');
            if prev_ok && let Some(len) = match_ipv4(&input[i..]) {
                out.push_str("<redacted-ip>");
                i += len;
                continue;
            }
        }
        // Unbracketed IPv6 (contains `::` or 8 colon-separated hex groups)
        if (b[i].is_ascii_hexdigit() || (b[i] == b':' && i + 1 < b.len() && b[i + 1] == b':'))
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric() && b[i - 1] != b':' && b[i - 1] != b'-')
        {
            let tok_len = input[i..].find(|c: char| !c.is_ascii_hexdigit() && c != ':' && c != '%').unwrap_or(b.len() - i);
            let tok = &input[i..i + tok_len];
            let main = tok.split('%').next().unwrap_or(tok);
            if is_ipv6(main) {
                let mut end = i + tok_len;
                if end < b.len() && b[end] == b'/' {
                    let p_end = input[end + 1..].find(|c: char| !c.is_ascii_digit()).unwrap_or(b.len() - end - 1);
                    if p_end > 0 && p_end <= 3 {
                        end += 1 + p_end;
                    }
                }
                out.push_str("<redacted-ip>");
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_ipv4(s: &str) -> Option<usize> {
    let mut pos = 0;
    let b = s.as_bytes();
    for part in 0..4 {
        let start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() && pos - start < 4 {
            pos += 1;
        }
        let digits = &s[start..pos];
        if digits.is_empty() || digits.len() > 3 || (digits.len() > 1 && digits.starts_with('0')) {
            return None;
        }
        let _oct: u8 = digits.parse().ok()?;
        if part < 3 {
            if pos >= b.len() || b[pos] != b'.' {
                return None;
            }
            pos += 1;
        }
    }
    // Reject if followed by `.` or alphanumeric/dash (e.g. version `1.2.3.4.5` or `1.2.3.4-rc1`).
    if pos < b.len() && (b[pos].is_ascii_alphanumeric() || b[pos] == b'.' || b[pos] == b'-') {
        return None;
    }
    // Consume optional `:port` or `/cidr`.
    if pos < b.len() && b[pos] == b':' {
        let pstart = pos + 1;
        let mut pend = pstart;
        while pend < b.len() && b[pend].is_ascii_digit() {
            pend += 1;
        }
        if pend > pstart && s[pstart..pend].parse::<u16>().is_ok() {
            pos = pend;
        }
    } else if pos < b.len() && b[pos] == b'/' {
        let pstart = pos + 1;
        let mut pend = pstart;
        while pend < b.len() && b[pend].is_ascii_digit() {
            pend += 1;
        }
        if pend > pstart && s[pstart..pend].parse::<u8>().is_ok_and(|c| c <= 32) {
            pos = pend;
        }
    }
    Some(pos)
}

fn is_ipv6(s: &str) -> bool {
    if s.len() < 2 || !s.contains(':') {
        return false;
    }
    // Exclude bare `::` without address context unless bracketed or has hex,
    // wait: `::1` has len 3 and ends with `1`. Plain `::` is Rust path syntax!
    if s == "::" {
        return false;
    }
    // Must be either `::`-compressed (with at most one `::` and hex groups) or full 8 groups.
    let colons = s.bytes().filter(|&b| b == b':').count();
    if s.contains("::") {
        if s.matches("::").count() > 1 || s.contains(":::") {
            return false;
        }
        let groups: Vec<&str> = s.split(':').filter(|g| !g.is_empty()).collect();
        if groups.len() > 7 {
            return false;
        }
        // Require at least one group (so `::` alone is rejected) and every group 1..=4 hex digits.
        !groups.is_empty() && groups.iter().all(|g| (1..=4).contains(&g.len()) && g.bytes().all(|b| b.is_ascii_hexdigit()))
    } else {
        colons == 7 && s.split(':').all(|g| (1..=4).contains(&g.len()) && g.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

/// Scrub `user@host` occurrences (e.g. SSH targets or emails in logs).
fn scrub_user_at_host(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(at) = rest.find('@') {
        let before = &rest[..at];
        let after = &rest[at + 1..];
        let ulen = before.chars().rev().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')).count();
        let hlen = after.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')).count();
        if ulen > 0 && hlen >= 2 && after[..hlen].chars().any(|c| c.is_ascii_alphabetic()) {
            let ustart = at - ulen;
            // Preserve `<redacted-secret>@...` already rewritten by URL credential scrubbing.
            if before.ends_with("<redacted-secret>") {
                out.push_str(&rest[..at + 1]);
                out.push_str("<redacted-host>");
                rest = &after[hlen..];
                continue;
            }
            out.push_str(&rest[..ustart]);
            out.push_str("<redacted-user>@<redacted-host>");
            rest = &after[hlen..];
        } else {
            out.push_str(&rest[..at + 1]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Scrub private/LAN/Tailnet FQDNs (`*.local`, `*.lan`, `*.ts.net`, etc.).
fn scrub_private_fqdns(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        let ch = rest.chars().next().unwrap();
        let prev_ok = i == 0 || !is_word_char(input[..i].chars().next_back().unwrap_or(' '));
        if prev_ok && ch.is_ascii_alphanumeric() {
            let tok_len = rest.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.')).unwrap_or(rest.len());
            let tok = rest[..tok_len].trim_end_matches('.');
            let low = tok.to_ascii_lowercase();
            if PRIVATE_TLDS.iter().any(|tld| low.ends_with(tld) && low.len() > tld.len()) {
                out.push_str("<redacted-host>");
                i += tok.len();
                continue;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Scrub known hostnames at word boundaries (case-insensitive).
fn scrub_known_hosts(input: &str, hosts: &[String]) -> String {
    if hosts.is_empty() {
        return input.to_string();
    }
    let mut cur = input.to_string();
    for host in hosts {
        cur = replace_word_ci(&cur, host, "<redacted-host>");
    }
    cur
}

/// Scrub known usernames at word boundaries (excluding safe short OS words).
fn scrub_known_users(input: &str, users: &[String]) -> String {
    if users.is_empty() {
        return input.to_string();
    }
    let mut cur = input.to_string();
    for user in users {
        if user.len() >= 2 && !is_safe_bare_word(user) {
            cur = replace_word_exact(&cur, user, "<redacted-user>");
        }
    }
    cur
}

fn replace_word_ci(input: &str, needle: &str, repl: &str) -> String {
    if needle.is_empty() || input.len() < needle.len() {
        return input.to_string();
    }
    let low_in = input.to_ascii_lowercase();
    let low_n = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if low_in[i..].starts_with(&low_n) {
            let before_ok = i == 0 || !is_word_char(input[..i].chars().next_back().unwrap_or(' '));
            let after_idx = i + needle.len();
            let after_ok = after_idx == input.len() || !is_word_char(input[after_idx..].chars().next().unwrap_or(' '));
            // Do not match inside `<redacted-...>` placeholders.
            let in_placeholder = input[..i].ends_with("<redacted-");
            if before_ok && after_ok && !in_placeholder {
                out.push_str(repl);
                i = after_idx;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn replace_word_exact(input: &str, needle: &str, repl: &str) -> String {
    if needle.is_empty() || input.len() < needle.len() {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i..].starts_with(needle) {
            let before_ok = i == 0 || !is_word_char(input[..i].chars().next_back().unwrap_or(' '));
            let after_idx = i + needle.len();
            let after_ok = after_idx == input.len() || !is_word_char(input[after_idx..].chars().next().unwrap_or(' '));
            let in_placeholder = input[..i].ends_with("<redacted-");
            if before_ok && after_ok && !in_placeholder {
                out.push_str(repl);
                i = after_idx;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Scrub the hostname column from journalctl/syslog lines:
/// - ISO-8601 (`2026-12-13T10:00:00+00:00 myhost bedside[123]: msg`)
/// - Traditional syslog (`Dec 13 10:00:00 myhost bedside[123]: msg`)
fn scrub_syslog_host(line: &str) -> String {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    if tokens.len() >= 3 && looks_like_iso_ts(tokens[0]) && tokens[2].contains("bedside") {
        return replace_nth_token(line, 1, "<redacted-host>");
    }
    if tokens.len() >= 5 && is_month(tokens[0]) && tokens[1].bytes().all(|b| b.is_ascii_digit()) && tokens[2].contains(':') && tokens[4].contains("bedside") {
        return replace_nth_token(line, 3, "<redacted-host>");
    }
    line.to_string()
}

fn looks_like_iso_ts(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() >= 19 && b[4] == b'-' && b[7] == b'-' && (b[10] == b'T' || b[10] == b' ') && b[13] == b':' && b[16] == b':'
}

fn is_month(tok: &str) -> bool {
    matches!(tok, "Jan" | "Feb" | "Mar" | "Apr" | "May" | "Jun" | "Jul" | "Aug" | "Sep" | "Oct" | "Nov" | "Dec")
}

fn replace_nth_token(line: &str, target: usize, repl: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_tok = false;
    let mut tok_idx = 0usize;
    let mut i = 0;
    while i < line.len() {
        let ch = line[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            in_tok = false;
            out.push(ch);
            i += ch.len_utf8();
        } else if !in_tok {
            in_tok = true;
            let start = i;
            let end = line[start..].find(char::is_whitespace).map_or(line.len(), |p| start + p);
            if tok_idx == target {
                out.push_str(repl);
            } else {
                out.push_str(&line[start..end]);
            }
            tok_idx += 1;
            i = end;
        }
    }
    out
}

/// Collect unique hostnames mentioned in a `config.toml` so they can be registered
/// with a [`Redactor`] even before parsing or when `[hosts]` wasn't loaded.
pub fn extract_config_hosts(raw: &str) -> Vec<String> {
    let mut hosts = BTreeSet::new();
    let mut section = String::new();
    for line in raw.lines() {
        let (part, _) = split_toml_comment(line.trim());
        let t = part.trim();
        if t.starts_with('[') && t.ends_with(']') {
            section = normalize_toml_section(t);
            if let Some(h) = section.strip_prefix("collector.host.") {
                hosts.insert(h.to_string());
            }
            continue;
        }
        if section == "hosts"
            && let Some((lhs, _)) = t.split_once('=')
        {
            let k = unquote_toml_key(lhs.trim());
            if !k.is_empty() && !k.starts_with('#') {
                hosts.insert(k.to_string());
            }
        }
    }
    hosts.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_redactor(redact_pii: bool) -> Redactor {
        let mut r = Redactor::new(redact_pii);
        r.add_host("workstation-42.corp.internal");
        r.add_host("nas-box");
        r.add_user("alice");
        r.add_user("mac"); // safe bare word; must NOT clobber macOS / macos-helper!
        r.add_home("/Users/alice");
        r.add_home("/home/alice");
        r.add_secret("super-secret-token-value-999");
        r
    }

    #[test]
    fn redacts_pii_and_secrets_by_default() {
        let r = sample_redactor(true);
        let text = "\
host=workstation-42.corp.internal ip=192.168.1.50:7777 ipv6=fd7a:115c:a1e0::1234 mac=aa:bb:cc:dd:ee:ff
uuid=e703c74a-317b-51a1-b5b2-c32f9879a681 serial_number=C02XYZ123456
home=/Users/alice/.config/bedside/config.toml repo_path=/Users/alice/src/secret-project/main.rs
user=alice ssh=alice@nas-box.ts.net bearer=Bearer ghp_1234567890abcdef123456
token=super-secret-token-value-999 url=http://admin:hunter2@10.0.0.5/api?api_key=abc12345
webhook=https://hooks.slack.com/services/T00000000/B00000000/XXXXXXXXXXXXXXXXXXXX
job=train-llm repo=private-monorepo agent=claude-worker
macos-helper on macOS 15.2 kernel 6.8.0-45-generic intel-rapl:0:0 pci 0000:01:00.0 at 12:34:56";

        let out = r.text(text);
        for forbidden in [
            "workstation-42",
            "corp.internal",
            "192.168.1.50",
            "fd7a:115c",
            "aa:bb:cc:dd:ee:ff",
            "e703c74a-317b-51a1-b5b2-c32f9879a681",
            "C02XYZ123456",
            "alice",
            "secret-project",
            "nas-box",
            "ts.net",
            "ghp_1234567890abcdef123456",
            "super-secret-token-value-999",
            "hunter2",
            "10.0.0.5",
            "abc12345",
            "hooks.slack.com",
            "train-llm",
            "private-monorepo",
            "claude-worker",
        ] {
            assert!(!out.contains(forbidden), "leaked {forbidden:?} in:\n{out}");
        }
        // Diagnostic hardware & standard bedside paths stay intact!
        assert!(out.contains("~/.config/bedside/config.toml"), "standard bedside path should keep ~/...:\n{out}");
        assert!(out.contains("macos-helper on macOS 15.2"), "safe bare word 'mac' must not clobber macOS:\n{out}");
        assert!(out.contains("kernel 6.8.0-45-generic"), "kernel version kept:\n{out}");
        assert!(out.contains("intel-rapl:0:0"), "sysfs rapl path kept:\n{out}");
        assert!(out.contains("0000:01:00.0"), "PCI BDF kept:\n{out}");
        assert!(out.contains("12:34:56"), "timestamp kept:\n{out}");
    }

    #[test]
    fn no_redact_keeps_hosts_and_ips_but_still_scrubs_all_secrets() {
        let r = sample_redactor(false);
        let text = "\
host=workstation-42.corp.internal ip=192.168.1.50:7777 user=alice
Authorization: Bearer sk-ant-secretkey123456789
token=file:/Users/alice/.config/bedside/key
literal=super-secret-token-value-999
url=https://admin:pw1234@192.168.1.80/rpc?token=xyz987
webhook=https://discord.com/api/webhooks/12345/abcdefg";

        let out = r.text(text);
        // PII preserved when --no-redact is opted into
        assert!(out.contains("workstation-42.corp.internal"), "{out}");
        assert!(out.contains("192.168.1.50:7777"), "{out}");
        assert!(out.contains("user=alice"), "{out}");
        // Secrets MUST STILL be scrubbed!
        for secret in
            ["sk-ant-secretkey123456789", "super-secret-token-value-999", "pw1234", "xyz987", "discord.com/api/webhooks", "/Users/alice/.config/bedside/key"]
        {
            assert!(!out.contains(secret), "secret {secret:?} leaked in --no-redact mode:\n{out}");
        }
    }

    #[test]
    fn config_toml_redaction_default_and_no_redact() {
        let cfg_text = r#"
interval = 2
data_dir = "/Users/alice/custom-data"
socket = "/Users/alice/bedside.sock"

[api]
listen = ["100.64.1.5:7777", "127.0.0.1:7777"]
tokens = "/Users/alice/.config/bedside/tokens"
auth = "required"

[hosts]
nas-box = { addr = "192.168.1.50:7777", token = "file:/Users/alice/.config/bedside/nas.key" }
gpu-node = "ssh://alice@gpu.corp.internal"

[plug]
kind = "shelly"
url = "http://admin:topsecret@192.168.1.80/rpc/Switch.GetStatus?id=0"

[alerts]
command = "curl -H 'Authorization: Bearer xoxb-999999999' https://hooks.slack.com/services/T1/B2/SECRET"

[alerts.rules]
hot = "t.cpu > 85 for 2m"
nas_down = "host.nas-box.up == 0 for 5m"

[discovery]
advertise = true
name = "workstation-42"
token = "env:BEDSIDE_TOKEN"
keys = "/Users/alice/.config/bedside/keys"
"#;
        let r = sample_redactor(true);
        let out = r.config_toml(cfg_text);
        for forbidden in [
            "alice", "custom-data", "100.64.1.5", "127.0.0.1", "nas-box", "192.168.1.50", "nas.key", "gpu-node", "gpu.corp.internal", "topsecret",
            "192.168.1.80", "xoxb-999999999", "hooks.slack.com", "workstation-42", "BEDSIDE_TOKEN",
        ] {
            assert!(!out.contains(forbidden), "leaked {forbidden:?} in redacted config:\n{out}");
        }
        assert!(out.contains("interval = 2"), "{out}");
        assert!(out.contains("auth = \"required\""), "{out}");
        assert!(out.contains("t.cpu > 85 for 2m"), "{out}");
        assert!(out.contains("host.<redacted-host>.up == 0 for 5m"), "{out}");

        // --no-redact still scrubs tokens, keys, URL passwords, and webhooks!
        let nr = sample_redactor(false);
        let out_nr = nr.config_toml(cfg_text);
        assert!(out_nr.contains("192.168.1.50:7777"), "{out_nr}");
        for secret in [
            "nas.key",
            "topsecret",
            "xoxb-999999999",
            "hooks.slack.com",
            "BEDSIDE_TOKEN",
            "/Users/alice/.config/bedside/tokens",
            "/Users/alice/.config/bedside/keys",
        ] {
            assert!(!out_nr.contains(secret), "secret {secret:?} leaked in --no-redact config:\n{out_nr}");
        }
    }

    #[test]
    fn syslog_hostname_is_scrubbed() {
        let r = Redactor::new(true);
        let line1 = "2026-12-13T10:00:00+00:00 secret-hostname bedside[4321]: started daemon";
        assert_eq!(r.log_line(line1), "2026-12-13T10:00:00+00:00 <redacted-host> bedside[4321]: started daemon");
        let line2 = "Dec 13 10:00:00 secret-hostname bedside[4321]: listening on 10.0.0.2:7777";
        assert_eq!(r.log_line(line2), "Dec 13 10:00:00 <redacted-host> bedside[4321]: listening on <redacted-ip>");
    }

    #[test]
    fn redacts_json_secrets_quoted_keys_commented_headers_alerts_cmd_and_custom_paths() {
        // Quoted JSON keys + escaped values in BOTH default and --no-redact modes
        let json_line = r#"{"password":"Private\"Pass987","api_key":"opaque-credential-123","ok":"visible"}"#;
        for redact_pii in [true, false] {
            let r = Redactor::new(redact_pii);
            let out = r.text(json_line);
            assert!(!out.contains("Private"), "redact_pii={redact_pii}: {out}");
            assert!(!out.contains("Pass987"), "redact_pii={redact_pii}: {out}");
            assert!(!out.contains("opaque-credential-123"), "redact_pii={redact_pii}: {out}");
            assert!(out.contains("\"ok\":\"visible\""), "redact_pii={redact_pii}: {out}");
        }

        // Commented TOML section headers, quoted TOML keys, and [alerts] command in both modes
        let cfg = r#"
"data_dir" = "/srv/customer-project/metrics"
[hosts] # machines
"secret-node" = "10.9.8.7:7777"
[discovery] # lan
keys = "/srv/customer-project/keys"
[alerts] # hooks
command = "curl --user admin:PrivatePass987 https://example.com/notify"
"#;
        let hosts = extract_config_hosts(cfg);
        assert!(hosts.contains(&"secret-node".to_string()), "{hosts:?}");

        let r_def = Redactor::new(true);
        let out_def = r_def.config_toml(cfg);
        for forbidden in ["customer-project", "secret-node", "10.9.8.7", "PrivatePass987", "example.com"] {
            assert!(!out_def.contains(forbidden), "leaked {forbidden:?}:\n{out_def}");
        }

        let r_nr = Redactor::new(false);
        let out_nr = r_nr.config_toml(cfg);
        assert!(!out_nr.contains("PrivatePass987"), "alerts command leaked in --no-redact:\n{out_nr}");
        assert!(!out_nr.contains("/srv/customer-project/keys"), "discovery keys leaked in --no-redact:\n{out_nr}");
        assert!(out_nr.contains("<redacted-command>"), "{out_nr}");

        // Non-home custom paths registered on Redactor
        let mut r_paths = Redactor::new(true);
        r_paths.add_custom_path("/srv/customer-a/metrics");
        r_paths.add_custom_path("/run/customer-a.sock");
        let s = r_paths.text("data=/srv/customer-a/metrics sock=/run/customer-a.sock");
        assert!(!s.contains("customer-a"), "{s}");
        assert_eq!(s, "data=<redacted-path> sock=<redacted-path>");
    }
}

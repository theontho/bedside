//! `bedside fleet add`: guided onboarding wizard and scriptable CLI for adding
//! remote hosts (SSH `connect --stdio`, encrypted TCP + token, unauthenticated
//! TCP, or local socket) to `config.toml` after verifying a live Protocol 4
//! handshake and `Info` fetch.
use crate::config::{self, Config};
use crate::proto::{self, Conn, ConnError};
use crate::{elog, sys, toml};
use bedside_client::auth::{self as client_auth, Key, KeyError, TokenSpec};
use bedside_client::transport::{self, SshOptions, SshShell};
use bedside_client::{Addr, AuthError, Client, Info};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Timeout for TCP/local connect, handshake, and `Info` verification.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// SSH connect timeout passed via `-o ConnectTimeout=...`.
const SSH_CONNECT_TIMEOUT_SECS: u32 = 10;

/// Parsed CLI options for `bedside fleet add`.
#[derive(Clone, Debug, Default)]
pub struct AddOpts {
    pub name: Option<String>,
    pub addr: Option<String>,
    pub ssh: Option<String>,
    pub ssh_shell: Option<String>,
    pub ssh_bin: Option<String>,
    pub token: Option<String>,
    pub token_file: Option<String>,
    pub no_auth: bool,
    pub collector: bool,
    pub dry_run: bool,
    pub force: bool,
    pub yes: bool,
}

/// How the host is reached and authenticated.
#[derive(Clone, Debug)]
enum Transport {
    /// TCP (`host:port`) with an optional encrypted-session token.
    Tcp { addr: Addr, display: String, auth: TcpAuth },
    /// Local Unix socket or Windows named pipe (no token).
    Local { addr: Addr, raw: String },
    /// `ssh HOST bedside connect --stdio` (stored in `[collector.host.NAME]`).
    Ssh { target: String, shell: Option<SshShell>, bin: Option<String> },
}

/// Authentication choice for a TCP host.
#[derive(Clone, Debug)]
enum TcpAuth {
    /// No token (`[api] auth = "off"` on the remote daemon).
    None,
    /// Existing key file (`file:PATH`).
    File {
        /// Value written to `config.toml` (e.g. `file:~/.config/bedside/keys/nas`).
        spec: String,
        key: Key,
    },
    /// Environment variable (`env:VAR`).
    Env { spec: String, key: Key },
    /// Inline `NAME SECRET` to save into a private mode-0600 file on commit.
    Inline {
        /// Value written to `config.toml` (`file:...`).
        spec: String,
        /// Destination filesystem path for the 0600 key file.
        path: PathBuf,
        key: Key,
    },
}

impl TcpAuth {
    fn key(&self) -> Option<&Key> {
        match self {
            TcpAuth::None => None,
            TcpAuth::File { key, .. } | TcpAuth::Env { key, .. } | TcpAuth::Inline { key, .. } => Some(key),
        }
    }

    fn config_spec(&self) -> Option<&str> {
        match self {
            TcpAuth::None => None,
            TcpAuth::File { spec, .. } | TcpAuth::Env { spec, .. } | TcpAuth::Inline { spec, .. } => Some(spec.as_str()),
        }
    }

    fn summary(&self) -> String {
        match self {
            TcpAuth::None => "unauthenticated TCP (plaintext)".into(),
            TcpAuth::File { key, .. } | TcpAuth::Env { key, .. } | TcpAuth::Inline { key, .. } => {
                format!("encrypted TCP (token '{}')", key.name)
            }
        }
    }
}

/// Verified details returned by a live Protocol 4 daemon.
#[derive(Clone, Debug)]
struct VerifiedHost {
    info: Info,
    proto: u32,
}

impl VerifiedHost {
    fn hostname(&self) -> Option<&str> {
        self.info.host().map(str::trim).filter(|s| !s.is_empty())
    }

    fn summary_line(&self) -> String {
        let host = self.hostname().unwrap_or("unknown");
        let os = self.info.get("os").unwrap_or("unknown");
        let mut parts = vec![os.to_string()];
        if let Some(cores) = self.info.cores() {
            let label = if cores.logical == 1 { "core" } else { "cores" };
            parts.push(format!("{} {label}", cores.logical));
        }
        if let Some(ver) = self.info.version() {
            parts.push(format!("bedside {ver}"));
        }
        parts.push(format!("proto {}", self.proto));
        format!("{host} ({})", parts.join(", "))
    }
}

/// Planned writes produced before touching disk.
#[derive(Clone, Debug)]
struct Plan {
    config_path: PathBuf,
    new_config: String,
    key_write: Option<(PathBuf, Key)>,
    host_name: String,
    summary_lines: Vec<String>,
    collector_note: Option<String>,
    is_ssh: bool,
}

/// Entry point for `bedside fleet ...`.
pub fn run(cfg: &Config, args: &[String], opts: AddOpts) -> io::Result<()> {
    match args.first().map(String::as_str) {
        Some("add") => {
            if let Some(pos_name) = args.get(1) {
                if opts.name.is_some() {
                    return Err(bad_args("specify the host name either positionally or with --name, not both"));
                }
                let mut opts = opts;
                opts.name = Some(pos_name.clone());
                let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
                let stdin = io::stdin();
                let stdout = io::stdout();
                run_add_with_io(cfg, opts, is_tty, stdin.lock(), stdout.lock(), verify_live)
            } else {
                let is_tty = io::stdin().is_terminal() && io::stdout().is_terminal();
                let stdin = io::stdin();
                let stdout = io::stdout();
                run_add_with_io(cfg, opts, is_tty, stdin.lock(), stdout.lock(), verify_live)
            }
        }
        _ => Err(bad_args(
            "usage: bedside fleet add [NAME] [--addr ADDR | --ssh TARGET] [--token ... | --token-file PATH | --no-auth] [--collector] [--dry-run] [--force] [--yes]",
        )),
    }
}

fn bad_args(msg: impl Into<String>) -> io::Error {
    let m = msg.into();
    elog!("{m}");
    io::Error::new(io::ErrorKind::InvalidInput, m)
}

fn fail_msg(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

/// Validate a host alias for `[hosts]` and `[collector.host.NAME]`.
pub fn validate_host_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("host name must not be empty".into());
    }
    if name.len() > bedside_proto::auth::MAX_NAME {
        return Err(format!("host name '{name}' is too long (at most {} characters)", bedside_proto::auth::MAX_NAME));
    }
    if name.starts_with('.') || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) {
        return Err(format!("bad host name '{name}': use letters, digits, '.', '_' and '-' (must not start with '.')"));
    }
    Ok(())
}

/// Sanitize a candidate hostname (from remote `Info` or an address) into a
/// valid host alias when `--name` was omitted.
fn sanitize_host_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('.').trim_matches(|c| c == '[' || c == ']');
    let mut out = String::with_capacity(trimmed.len().min(bedside_proto::auth::MAX_NAME));
    for b in trimmed.bytes() {
        if out.len() >= bedside_proto::auth::MAX_NAME {
            break;
        }
        if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
            out.push(b as char);
        } else if b == b':' || b == b' ' {
            out.push('-');
        }
    }
    let clean = out.trim_matches(['.', '-']).to_string();
    if validate_host_name(&clean).is_ok() { Some(clean) } else { None }
}

/// Normalize an SSH target (`pi.lan`, `user@pi.lan`, `ssh:pi.lan`,
/// `ssh://user@pi.lan`, `ssh://user@pi.lan:2222`).
pub fn parse_ssh_target(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("SSH target must not be empty".into());
    }
    if s.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!("SSH target '{s}' must not contain whitespace or control characters"));
    }
    if let Some(rest) = s.strip_prefix("ssh://") {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            return Err("ssh:// target must include a hostname".into());
        }
        if rest.contains('/') {
            return Err(format!("SSH target '{s}' must not include a path"));
        }
        let (user_part, host_port) = match rest.rsplit_once('@') {
            Some((u, hp)) => {
                if u.is_empty() {
                    return Err(format!("SSH target '{s}' has an empty username"));
                }
                (Some(u), hp)
            }
            None => (None, rest),
        };
        if host_port.is_empty() || host_port.starts_with('-') {
            return Err(format!("invalid SSH hostname in '{s}'"));
        }
        // Check for explicit `:port` (IPv6 `[host]:port` or `host:port`).
        if let Some(bracketed) = host_port.strip_prefix('[') {
            let Some((ip, tail)) = bracketed.split_once(']') else {
                return Err(format!("unclosed '[' in SSH target '{s}'"));
            };
            if ip.is_empty() {
                return Err(format!("empty IPv6 host in SSH target '{s}'"));
            }
            if tail.is_empty() {
                return Ok(match user_part {
                    Some(u) => format!("{u}@{ip}"),
                    None => ip.to_string(),
                });
            }
            let Some(port_s) = tail.strip_prefix(':') else {
                return Err(format!("invalid port suffix in SSH target '{s}'"));
            };
            validate_port(port_s, s)?;
            return Ok(format!("ssh://{rest}"));
        }
        if let Some((host, port_s)) = host_port.rsplit_once(':')
            && !host.contains(':')
        {
            if host.is_empty() {
                return Err(format!("empty hostname in SSH target '{s}'"));
            }
            validate_port(port_s, s)?;
            return Ok(format!("ssh://{rest}"));
        }
        return Ok(rest.to_string());
    }
    let stripped = s.strip_prefix("ssh:").unwrap_or(s);
    if stripped.is_empty() || stripped.starts_with('-') {
        return Err(format!("invalid SSH target '{s}'"));
    }
    Ok(stripped.to_string())
}

/// Extract a default host alias candidate from an SSH target.
fn ssh_target_hostname(target: &str) -> &str {
    let s = target.strip_prefix("ssh://").unwrap_or(target);
    let hp = s.rsplit_once('@').map_or(s, |(_, h)| h);
    if let Some(b) = hp.strip_prefix('[') {
        b.split(']').next().unwrap_or(hp)
    } else if let Some((h, _)) = hp.rsplit_once(':')
        && !h.contains(':')
    {
        h
    } else {
        hp
    }
}

fn validate_port(port_s: &str, context: &str) -> Result<u16, String> {
    match port_s.parse::<u16>() {
        Ok(p) if p > 0 => Ok(p),
        _ => Err(format!("invalid port '{port_s}' in '{context}' (expected 1..=65535)")),
    }
}

/// Parse a non-SSH address strictly (`unix:PATH`, socket path, or TCP `host[:port]`).
fn parse_endpoint(raw: &str) -> Result<(Addr, String), String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("address must not be empty".into());
    }
    if s.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(format!("address '{s}' contains control characters"));
    }
    if s.starts_with("unix:") || bedside_client::addr::is_socket_path(s) {
        let addr: Addr = s.parse().map_err(|_| format!("invalid local socket address '{s}'"))?;
        return Ok((addr, s.to_string()));
    }
    if s.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(format!("TCP address '{s}' must not contain whitespace"));
    }
    if s.starts_with('-') {
        return Err(format!("invalid TCP address '{s}'"));
    }
    if let Some(bracketed) = s.strip_prefix('[') {
        let Some((host, tail)) = bracketed.split_once(']') else {
            return Err(format!("unclosed '[' in address '{s}'"));
        };
        if host.is_empty() {
            return Err(format!("empty host in address '{s}'"));
        }
        let port = if tail.is_empty() {
            bedside_proto::PORT_DEFAULT
        } else if let Some(ps) = tail.strip_prefix(':') {
            validate_port(ps, s)?
        } else {
            return Err(format!("invalid port suffix in address '{s}'"));
        };
        let addr = Addr::tcp(host, port);
        return Ok((addr.clone(), addr.to_string()));
    }
    // Bare IPv6 address (multiple colons, no brackets): default port 7777.
    let colons = s.bytes().filter(|&b| b == b':').count();
    let addr = if colons > 1 {
        Addr::tcp(s, bedside_proto::PORT_DEFAULT)
    } else if let Some((host, port_s)) = s.rsplit_once(':') {
        if host.is_empty() {
            return Err(format!("empty host in address '{s}'"));
        }
        let port = validate_port(port_s, s)?;
        Addr::tcp(host, port)
    } else {
        Addr::tcp(s, bedside_proto::PORT_DEFAULT)
    };
    Ok((addr.clone(), addr.to_string()))
}

fn parse_ssh_shell_opt(raw: Option<&str>) -> Result<Option<SshShell>, String> {
    let Some(v) = raw else { return Ok(None) };
    let t = v.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("auto") {
        Ok(None)
    } else {
        t.parse::<SshShell>().map(Some).map_err(|_| format!("--ssh-shell '{v}': want auto, posix, cmd or powershell"))
    }
}

/// Default path for storing an inline token for `host_name`: `<config_dir>/keys/<host_name>`.
/// Relative `config_path` values are resolved against the current directory so
/// the persisted `file:` spec works regardless of working directory.
fn default_key_path(config_path: &Path, host_name: &str) -> io::Result<(PathBuf, String)> {
    let abs_cfg = resolve_abs_path(config_path)?;
    let base = abs_cfg.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let path = base.join("keys").join(host_name);
    let spec = format_file_token_spec(&path);
    Ok((path, spec))
}

/// Resolve `path` against the current working directory if relative, and
/// collapse `.` / `..` segments without requiring the target to exist yet.
fn resolve_abs_path(path: &Path) -> io::Result<PathBuf> {
    let joined = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    let mut out = PathBuf::new();
    for comp in joined.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(out.components().next_back(), Some(std::path::Component::Normal(_))) {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

/// Expand `~/` and normalize any relative path to an absolute filesystem path.
fn expand_and_resolve_path(raw: &str) -> io::Result<PathBuf> {
    resolve_abs_path(Path::new(&config::expand(raw)))
}

/// Format a `file:...` token spec, collapsing `$HOME/` to `~/` when it round-trips
/// identically through `config::expand`.
fn format_file_token_spec(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let home = sys::home();
    if !home.is_empty()
        && let Some(rest) = raw.strip_prefix(&home).and_then(|r| r.strip_prefix('/'))
    {
        let tilde = format!("~/{rest}");
        if config::expand(&tilde) == raw {
            return format!("file:{tilde}");
        }
    }
    format!("file:{raw}")
}

/// Where an existing host with `name` already lives in `cfg`.
fn existing_sections(cfg: &Config, name: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    if cfg.hosts.iter().any(|h| h.name == name) {
        out.push("[hosts]");
    }
    if cfg.collector.per_host.iter().any(|h| h.name == name) {
        out.push("[collector.host]");
    }
    out
}

/// RAII guard that suppresses stdin terminal echo while reading a secret and
/// always restores the previous terminal mode on drop.
#[cfg(unix)]
struct EchoGuard {
    fd: libc::c_int,
    saved: libc::termios,
}

#[cfg(unix)]
impl EchoGuard {
    fn disable() -> Option<Self> {
        let fd = libc::STDIN_FILENO;
        // SAFETY: isatty/tcgetattr/tcsetattr on stdin with a valid termios buffer.
        unsafe {
            if libc::isatty(fd) == 0 {
                return None;
            }
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut saved) != 0 {
                return None;
            }
            let mut next = saved;
            next.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(fd, libc::TCSANOW, &next) != 0 {
                return None;
            }
            Some(Self { fd, saved })
        }
    }
}

#[cfg(unix)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: restoring previously saved termios attributes on stdin.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved);
        }
    }
}

#[cfg(windows)]
struct EchoGuard {
    handle: crate::win::ffi::HANDLE,
    saved: u32,
}

#[cfg(windows)]
impl EchoGuard {
    fn disable() -> Option<Self> {
        use crate::win::ffi::*;
        // SAFETY: querying and updating stdin console mode with valid pointers.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            let mut saved = 0u32;
            if GetConsoleMode(handle, &mut saved) == 0 {
                return None;
            }
            if SetConsoleMode(handle, saved & !ENABLE_ECHO_INPUT) == 0 {
                return None;
            }
            Some(Self { handle, saved })
        }
    }
}

#[cfg(windows)]
impl Drop for EchoGuard {
    fn drop(&mut self) {
        // SAFETY: restoring previously saved console mode on stdin.
        unsafe {
            let _ = crate::win::ffi::SetConsoleMode(self.handle, self.saved);
        }
    }
}

/// Helper for interactive prompts over any `BufRead` / `Write`.
struct Prompter<R, W> {
    r: R,
    w: W,
    suppress_secret_echo: bool,
}

impl<R: BufRead, W: Write> Prompter<R, W> {
    fn new(r: R, w: W, suppress_secret_echo: bool) -> Self {
        Self { r, w, suppress_secret_echo }
    }

    fn prompt(&mut self, label: &str) -> io::Result<String> {
        write!(self.w, "{label}")?;
        self.w.flush()?;
        let mut line = String::new();
        let n = self.r.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "aborted (end of input)"));
        }
        Ok(line.trim().to_string())
    }

    /// Prompt for potentially secret input (inline `NAME SECRET` or token spec),
    /// suppressing terminal echo on real TTYs so secrets never appear in
    /// terminal output or scrollback.
    fn prompt_secret(&mut self, label: &str) -> io::Result<String> {
        write!(self.w, "{label}")?;
        self.w.flush()?;
        let guard = if self.suppress_secret_echo { EchoGuard::disable() } else { None };
        let mut line = String::new();
        let res = self.r.read_line(&mut line);
        let had_guard = guard.is_some();
        drop(guard);
        if had_guard {
            let _ = writeln!(self.w);
            let _ = self.w.flush();
        }
        let n = res?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "aborted (end of input)"));
        }
        Ok(line.trim().to_string())
    }

    fn confirm(&mut self, question: &str, default_yes: bool) -> io::Result<bool> {
        let hint = if default_yes { "[Y/n]" } else { "[y/N]" };
        loop {
            let ans = self.prompt(&format!("{question} {hint}: "))?;
            if ans.is_empty() {
                return Ok(default_yes);
            }
            match ans.to_ascii_lowercase().as_str() {
                "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => writeln!(self.w, "Please answer y or n.")?,
            }
        }
    }
}

/// Load a private token file, optionally offering to fix mode `0600` in
/// interactive mode (when not in `--dry-run`).
fn load_token_file<R: BufRead, W: Write>(raw_path: &str, interactive: bool, dry_run: bool, io: &mut Prompter<R, W>) -> io::Result<(String, Key)> {
    #[cfg(not(unix))]
    let _ = (interactive, dry_run, io);
    let expanded = expand_and_resolve_path(raw_path)?;
    let spec = format_file_token_spec(&expanded);
    match load_private_key_file(&expanded) {
        Ok(key) => Ok((spec, key)),
        #[cfg(unix)]
        Err(KeyError::NotPrivate { path, mode }) if interactive && !dry_run => {
            writeln!(io.w, "Warning: {} is readable by others (mode {mode:03o}).", path.display())?;
            if io.confirm("Fix permissions to 0600 now?", true)? {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                let key = load_private_key_file(&expanded).map_err(|e| fail_msg(proto::why(&e)))?;
                Ok((spec, key))
            } else {
                Err(fail_msg(KeyError::NotPrivate { path, mode }.to_string()))
            }
        }
        Err(e) => Err(fail_msg(proto::why(&e))),
    }
}

fn load_private_key_file(path: &Path) -> Result<Key, KeyError> {
    let text = client_auth::read_private(path)?.ok_or_else(|| KeyError::NotFound(path.to_path_buf()))?;
    Key::parse(&text).map_err(|e| match e {
        KeyError::Invalid { reason, .. } => KeyError::Invalid { origin: Some(client_auth::KeyOrigin::File(path.to_path_buf())), reason },
        other => other,
    })
}

/// Resolve TCP authentication from CLI options or interactive prompt.
/// When `require_token` is true (the user already chose encrypted TCP + token
/// in the transport menu), skip asking Token vs No-auth again.
fn resolve_tcp_auth<R: BufRead, W: Write>(
    config_path: &Path,
    opts: &AddOpts,
    interactive: bool,
    require_token: bool,
    io: &mut Prompter<R, W>,
) -> io::Result<TcpAuth> {
    if opts.no_auth {
        if opts.token.is_some() || opts.token_file.is_some() {
            return Err(bad_args("--no-auth cannot be combined with --token or --token-file"));
        }
        return Ok(TcpAuth::None);
    }

    if let Some(tok) = opts.token.as_deref() {
        return parse_token_arg(tok, config_path, opts, interactive, true, io);
    }

    if let Some(tf) = opts.token_file.as_deref() {
        let tf = tf.strip_prefix("file:").unwrap_or(tf);
        let (spec, key) = load_token_file(tf, interactive, opts.dry_run, io)?;
        return Ok(TcpAuth::File { spec, key });
    }

    if !interactive {
        return Err(bad_args("TCP hosts require --token, --token-file, or explicit --no-auth"));
    }

    if !require_token {
        // Interactive authentication selection (when `--addr` was passed directly).
        writeln!(io.w, "Authentication:")?;
        writeln!(io.w, "  1) Token (encrypted Noise session, recommended)")?;
        writeln!(io.w, "  2) No auth (unauthenticated plaintext, private LAN/VPN only)")?;
        let choice = loop {
            let ans = io.prompt("Choose [1/2] (default 1): ")?;
            match ans.as_str() {
                "" | "1" => break 1,
                "2" => break 2,
                _ => writeln!(io.w, "Enter 1 or 2.")?,
            }
        };
        if choice == 2 {
            return Ok(TcpAuth::None);
        }
    }
    loop {
        let raw = io.prompt_secret("Token (input hidden; file:PATH, env:VAR, path to key file, or paste 'NAME SECRET'): ")?;
        if raw.is_empty() {
            writeln!(io.w, "A token is required for encrypted TCP.")?;
            continue;
        }
        // In interactive mode, also accept a bare path to an existing file.
        if !raw.starts_with("file:") && !raw.starts_with("env:") && Key::parse(&raw).is_err() {
            let candidate = PathBuf::from(config::expand(&raw));
            if candidate.exists() {
                match load_token_file(&raw, interactive, opts.dry_run, io) {
                    Ok((spec, key)) => return Ok(TcpAuth::File { spec, key }),
                    Err(e) => {
                        writeln!(io.w, "Error: {e}")?;
                        continue;
                    }
                }
            }
        }
        match parse_token_arg(&raw, config_path, opts, interactive, false, io) {
            Ok(auth) => return Ok(auth),
            Err(e) => writeln!(io.w, "Error: {e}")?,
        }
    }
}

fn parse_token_arg<R: BufRead, W: Write>(
    tok: &str,
    config_path: &Path,
    opts: &AddOpts,
    interactive: bool,
    from_flag: bool,
    io: &mut Prompter<R, W>,
) -> io::Result<TcpAuth> {
    let err_in = |m: String| if from_flag { bad_args(m) } else { fail_msg(m) };
    let tok = tok.trim();
    if let Some(p) = tok.strip_prefix("file:") {
        if opts.token_file.is_some() {
            return Err(err_in("do not pass both --token file:... and --token-file".into()));
        }
        let (spec, key) = load_token_file(p, interactive, opts.dry_run, io)?;
        return Ok(TcpAuth::File { spec, key });
    }
    if let Some(var) = tok.strip_prefix("env:") {
        if opts.token_file.is_some() {
            return Err(err_in("do not pass both --token env:... and --token-file".into()));
        }
        let spec = TokenSpec::Env(var.to_string());
        let key = spec.load().map_err(|e| fail_msg(proto::why(&e)))?;
        return Ok(TcpAuth::Env { spec: format!("env:{var}"), key });
    }
    // Inline `NAME SECRET` (or `NAME:SECRET`).
    let key = Key::parse(tok)
        .map_err(|e| err_in(format!("invalid token ({e}); expected 'file:PATH', 'env:VAR', or inline 'NAME SECRET' (or use --token-file PATH)")))?;
    let (path, spec) = match opts.token_file.as_deref() {
        Some(tf) => {
            let tf = tf.strip_prefix("file:").unwrap_or(tf);
            let abs = expand_and_resolve_path(tf)?;
            let spec = format_file_token_spec(&abs);
            (abs, spec)
        }
        None => {
            let hint = opts.name.as_deref().unwrap_or(&key.name);
            default_key_path(config_path, hint)?
        }
    };
    Ok(TcpAuth::Inline { spec, path, key })
}

/// Test live connectivity to `transport`, verifying the Protocol 4 handshake
/// and `Info` response.
fn verify_live(transport: &Transport) -> Result<VerifiedHost, String> {
    let mut client = match transport {
        Transport::Tcp { addr, auth, .. } => {
            #[cfg(feature = "net")]
            {
                let conn = Conn::open_timeout(addr, Some(VERIFY_TIMEOUT)).map_err(|e| format_conn_err(&ConnError::Io(e), transport))?;
                let conn = client_auth::handshake_with_key(conn, auth.key().cloned(), Some(VERIFY_TIMEOUT)).map_err(|e| format_conn_err(&e, transport))?;
                Client::from_conn(conn)
            }
            #[cfg(not(feature = "net"))]
            {
                let _ = (addr, auth);
                return Err(crate::features::NO_NET.into());
            }
        }
        Transport::Local { addr, .. } => {
            let conn = Conn::open_timeout(addr, Some(VERIFY_TIMEOUT)).map_err(|e| format_conn_err(&ConnError::Io(e), transport))?;
            let conn = client_auth::handshake_with_key(conn, None, Some(VERIFY_TIMEOUT)).map_err(|e| format_conn_err(&e, transport))?;
            Client::from_conn(conn)
        }
        Transport::Ssh { target, shell, bin } => {
            let opts =
                SshOptions { shell: *shell, binary: bin.clone(), connect_timeout: Some(SSH_CONNECT_TIMEOUT_SECS), extra_args: Vec::new(), quiet_stderr: false };
            Client::over_ssh_with(target, &opts).map_err(|e| format_conn_err(&e, transport))?
        }
    };
    client.set_timeout(Some(VERIFY_TIMEOUT));
    let info = client.info().map_err(|e| format_conn_err(&e, transport))?;
    let proto_v = info.proto().ok_or_else(|| "remote daemon info did not report a protocol version".to_string())?;
    if proto_v != bedside_proto::VERSION {
        return Err(format!("remote daemon speaks protocol {proto_v}, expected {}", bedside_proto::VERSION));
    }
    Ok(VerifiedHost { info, proto: proto_v })
}

fn format_conn_err(e: &ConnError, transport: &Transport) -> String {
    match e {
        ConnError::Auth(AuthError::NoToken) => {
            "remote daemon requires a token; pass --token or --token-file (run `bedside token add <name>` on the remote host)".into()
        }
        ConnError::Auth(AuthError::Rejected) => {
            "token rejected by remote daemon (check token name/secret or run `bedside token list` on the remote host)".into()
        }
        ConnError::Auth(AuthError::NotEncrypted) => {
            "remote daemon has [api] auth = \"off\" and does not accept encrypted token sessions; enable auth on the remote host or pass --no-auth explicitly"
                .into()
        }
        ConnError::Exited(st) => match (transport, st.code()) {
            (Transport::Ssh { target, .. }, Some(127)) => {
                format!("bedside was not found on '{target}' over SSH (install bedside there or pass --ssh-bin PATH)")
            }
            (Transport::Ssh { target, .. }, Some(code)) if code == bedside_proto::NO_DAEMON_EXIT => {
                format!("connected to '{target}' over SSH, but no bedside daemon is running there (run `bedside service enable` or `bedside daemon`)")
            }
            (Transport::Ssh { target, .. }, Some(255)) => {
                format!("SSH connection to '{target}' failed (verify SSH access with `ssh -o BatchMode=yes {target}`)")
            }
            _ => proto::conn_why(e),
        },
        _ => proto::conn_why(e),
    }
}

/// Core implementation of `bedside fleet add`, parameterized over I/O and the
/// live-verification function for deterministic unit testing.
fn run_add_with_io<R, W, V>(cfg: &Config, opts: AddOpts, is_tty: bool, reader: R, writer: W, verify: V) -> io::Result<()>
where
    R: BufRead,
    W: Write,
    V: Fn(&Transport) -> Result<VerifiedHost, String>,
{
    let interactive = is_tty && !opts.yes;
    let mut io = Prompter::new(reader, writer, interactive);

    // 1. Validate upfront options and mutually exclusive combinations.
    if opts.addr.is_some() && opts.ssh.is_some() {
        return Err(bad_args("specify either --addr or --ssh, not both"));
    }
    if let Some(ref name) = opts.name {
        validate_host_name(name).map_err(bad_args)?;
        if !opts.force && !interactive {
            let dup = existing_sections(cfg, name);
            if !dup.is_empty() {
                return Err(bad_args(format!("host '{name}' already exists in {}; pass --force to replace it", dup.join(" and "))));
            }
        }
    }
    let ssh_shell = parse_ssh_shell_opt(opts.ssh_shell.as_deref()).map_err(bad_args)?;
    if let Some(ref bin) = opts.ssh_bin {
        transport::validate_remote_binary(bin, ssh_shell).map_err(|e| bad_args(format!("--ssh-bin: {e}")))?;
    }

    let config_path = if cfg.config_path.as_os_str().is_empty() { config::default_path() } else { cfg.config_path.clone() };

    // 2. Determine transport (from flags or interactive prompts).
    let mut transport = resolve_transport(&config_path, &opts, ssh_shell, interactive, &mut io)?;

    // Check `net` feature for TCP hosts.
    if matches!(transport, Transport::Tcp { .. }) && !cfg!(feature = "net") {
        return Err(fail_msg(crate::features::NO_NET));
    }

    // 3. Test live connectivity & Protocol 4 handshake + Info fetch.
    let target_label = match &transport {
        Transport::Tcp { display, .. } => display.clone(),
        Transport::Local { raw, .. } => raw.clone(),
        Transport::Ssh { target, .. } => {
            if target.starts_with("ssh://") {
                target.clone()
            } else {
                format!("ssh://{target}")
            }
        }
    };
    writeln!(io.w, "Testing connection to {target_label}...")?;
    io.w.flush()?;

    let verified = verify(&transport).map_err(|e| fail_msg(format!("connection check failed for {target_label}: {e}")))?;

    let via_desc = match &transport {
        Transport::Tcp { auth, .. } => auth.summary(),
        Transport::Local { .. } => "local socket".into(),
        Transport::Ssh { .. } => "SSH (connect --stdio)".into(),
    };
    writeln!(io.w, "Connected: {} via {via_desc}", verified.summary_line())?;

    // 4. Resolve host alias (explicit, interactive prompt, or inferred).
    let default_name = verified
        .hostname()
        .and_then(sanitize_host_name)
        .or_else(|| match &transport {
            Transport::Tcp { addr: Addr::Tcp(h, _), .. } => sanitize_host_name(h),
            Transport::Ssh { target, .. } => sanitize_host_name(ssh_target_hostname(target)),
            Transport::Local { .. } => Some("local-socket".into()),
            _ => None,
        })
        .unwrap_or_else(|| "host".into());

    let host_name = match opts.name {
        Some(n) => n,
        None if interactive => loop {
            let ans = io.prompt(&format!("Host name in config [{default_name}]: "))?;
            let chosen = if ans.is_empty() { default_name.clone() } else { ans };
            match validate_host_name(&chosen) {
                Ok(()) => break chosen,
                Err(e) => writeln!(io.w, "Error: {e}")?,
            }
        },
        None => default_name,
    };

    // If an inline token was given without `--name` and without `--token-file`,
    // bind its default key file path to the resolved `host_name`.
    if let Transport::Tcp { auth: TcpAuth::Inline { spec, path, .. }, .. } = &mut transport
        && opts.token_file.is_none()
    {
        let (p, s) = default_key_path(&config_path, &host_name)?;
        *path = p;
        *spec = s;
    }

    // 5. Duplicate check.
    let existing = existing_sections(cfg, &host_name);
    if !existing.is_empty() && !opts.force {
        if interactive {
            let prompt = format!("Host '{host_name}' already exists in {}. Replace it?", existing.join(" and "));
            if !io.confirm(&prompt, false)? {
                writeln!(io.w, "Cancelled; nothing written.")?;
                return Ok(());
            }
        } else {
            return Err(bad_args(format!("host '{host_name}' already exists in {}; pass --force to replace it", existing.join(" and "))));
        }
    }

    // 6. Collector membership decision.
    let mut add_collector = opts.collector;
    if !add_collector && interactive && !matches!(transport, Transport::Ssh { .. }) {
        let already_pulled = cfg.collector.on() && (cfg.collector.hosts.is_empty() || cfg.collector.hosts.iter().any(|h| h == &host_name));
        if !already_pulled {
            add_collector = io.confirm("Also pull this host's history with [collector]?", false)?;
        }
    }

    // 7. Build and validate the updated config.toml.
    let plan = build_plan(cfg, &config_path, &host_name, &transport, add_collector)?;

    if opts.dry_run {
        writeln!(io.w, "\nPlanned changes for {}:", plan.config_path.display())?;
        for line in &plan.summary_lines {
            writeln!(io.w, "  {line}")?;
        }
        if let Some((ref kp, ref key)) = plan.key_write {
            writeln!(io.w, "  key file (mode 0600): {} (token '{}')", kp.display(), key.name)?;
        }
        if let Some(ref note) = plan.collector_note {
            writeln!(io.w, "  note: {note}")?;
        }
        writeln!(io.w, "\ndry run: nothing written")?;
        return Ok(());
    }

    if interactive {
        writeln!(io.w, "\nChanges to write to {}:", plan.config_path.display())?;
        for line in &plan.summary_lines {
            writeln!(io.w, "  {line}")?;
        }
        if let Some((ref kp, ref key)) = plan.key_write {
            writeln!(io.w, "  key file (mode 0600): {} (token '{}')", kp.display(), key.name)?;
        }
        if !io.confirm("Write changes?", true)? {
            writeln!(io.w, "Cancelled; nothing written.")?;
            return Ok(());
        }
    }

    // 8. Commit atomically: private key file first (if inline), then config.toml.
    if let Some((ref key_path, ref key)) = plan.key_write {
        write_private_key_file(key_path, key)?;
        writeln!(io.w, "Wrote private token file {}", key_path.display())?;
    }
    write_config_atomic(&plan.config_path, &plan.new_config)?;
    writeln!(io.w, "Updated {}", plan.config_path.display())?;
    if let Some(ref note) = plan.collector_note {
        writeln!(io.w, "Note: {note}")?;
    }
    if plan.is_ssh {
        writeln!(
            io.w,
            "Added SSH host '{}' under [collector.host.{}]. Restart the local daemon so the collector pulls its history.",
            plan.host_name, plan.host_name
        )?;
    } else {
        writeln!(io.w, "Added host '{}'. Try: bedside --host {}  or  bedside --fleet", plan.host_name, plan.host_name)?;
    }
    Ok(())
}

/// Resolve the transport from CLI flags or interactive wizard prompts.
fn resolve_transport<R: BufRead, W: Write>(
    config_path: &Path,
    opts: &AddOpts,
    ssh_shell: Option<SshShell>,
    interactive: bool,
    io: &mut Prompter<R, W>,
) -> io::Result<Transport> {
    // Explicit --ssh
    if let Some(ref raw_ssh) = opts.ssh {
        if opts.token.is_some() || opts.token_file.is_some() || opts.no_auth {
            return Err(bad_args("--token, --token-file and --no-auth do not apply to SSH hosts"));
        }
        let target = parse_ssh_target(raw_ssh).map_err(bad_args)?;
        return Ok(Transport::Ssh { target, shell: ssh_shell, bin: opts.ssh_bin.clone() });
    }

    // Explicit --addr (may also be ssh://... or ssh:...)
    if let Some(ref raw_addr) = opts.addr {
        let trimmed = raw_addr.trim();
        if trimmed.starts_with("ssh://") || trimmed.starts_with("ssh:") {
            if opts.token.is_some() || opts.token_file.is_some() || opts.no_auth {
                return Err(bad_args("--token, --token-file and --no-auth do not apply to SSH hosts"));
            }
            let target = parse_ssh_target(trimmed).map_err(bad_args)?;
            return Ok(Transport::Ssh { target, shell: ssh_shell, bin: opts.ssh_bin.clone() });
        }
        if opts.ssh_shell.is_some() || opts.ssh_bin.is_some() {
            return Err(bad_args("--ssh-shell and --ssh-bin only apply to SSH hosts"));
        }
        let (addr, display) = parse_endpoint(trimmed).map_err(bad_args)?;
        if addr.is_local() {
            if opts.token.is_some() || opts.token_file.is_some() || opts.no_auth {
                return Err(bad_args("local socket addresses do not take --token, --token-file or --no-auth"));
            }
            return Ok(Transport::Local { addr, raw: display });
        }
        if !cfg!(feature = "net") {
            return Err(fail_msg(crate::features::NO_NET));
        }
        let auth = resolve_tcp_auth(config_path, opts, interactive, false, io)?;
        return Ok(Transport::Tcp { addr, display, auth });
    }

    // Neither --addr nor --ssh was provided.
    if !interactive {
        return Err(bad_args("specify --addr HOST[:PORT] or --ssh TARGET (or run interactively in a terminal)"));
    }

    writeln!(io.w, "Add a remote host to bedside ({})", config_path.display())?;
    let pick = if cfg!(feature = "net") {
        writeln!(io.w, "Transport:")?;
        writeln!(io.w, "  1) Encrypted TCP + token (TUI, fleet view, --host, and collector)")?;
        writeln!(io.w, "  2) SSH via `bedside connect --stdio` (history collector, no TCP listener)")?;
        writeln!(io.w, "  3) Unauthenticated TCP (private LAN/VPN only, no encryption)")?;
        loop {
            let ans = io.prompt("Choose [1/2/3] (default 1): ")?;
            match ans.as_str() {
                "" | "1" => break 1,
                "2" => break 2,
                "3" => break 3,
                _ => writeln!(io.w, "Enter 1, 2, or 3.")?,
            }
        }
    } else {
        writeln!(io.w, "Note: built without the net feature; using SSH (connect --stdio).")?;
        2
    };

    match pick {
        2 => {
            if opts.token.is_some() || opts.token_file.is_some() || opts.no_auth {
                return Err(bad_args("--token, --token-file and --no-auth do not apply to SSH hosts"));
            }
            let target = loop {
                let ans = io.prompt("SSH target (e.g. pi.lan or user@host): ")?;
                match parse_ssh_target(&ans) {
                    Ok(t) => break t,
                    Err(e) => writeln!(io.w, "Error: {e}")?,
                }
            };
            Ok(Transport::Ssh { target, shell: ssh_shell, bin: opts.ssh_bin.clone() })
        }
        1 | 3 => {
            if opts.ssh_shell.is_some() || opts.ssh_bin.is_some() {
                return Err(bad_args("--ssh-shell and --ssh-bin only apply to SSH hosts"));
            }
            let (addr, display) = loop {
                let ans = io.prompt("Host address (host[:port], default port 7777): ")?;
                match parse_endpoint(&ans) {
                    Ok((a, d)) => break (a, d),
                    Err(e) => writeln!(io.w, "Error: {e}")?,
                }
            };
            if addr.is_local() {
                return Ok(Transport::Local { addr, raw: display });
            }
            let mut tcp_opts = opts.clone();
            if pick == 3 {
                tcp_opts.no_auth = true;
            }
            let auth = resolve_tcp_auth(config_path, &tcp_opts, interactive, pick == 1, io)?;
            Ok(Transport::Tcp { addr, display, auth })
        }
        _ => unreachable!(),
    }
}

/// Produce the updated `config.toml` text (preserving comments and unrelated
/// sections) and verify that `config::apply` parses it cleanly.
fn build_plan(cfg: &Config, config_path: &Path, host_name: &str, transport: &Transport, add_collector: bool) -> io::Result<Plan> {
    let existing_text = match sys::read_file(config_path, 1 << 20) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", config_path.display()))),
    };

    let mut text = existing_text;
    let mut summary_lines = Vec::new();
    let mut key_write = None;
    let mut collector_note = None;
    let is_ssh = matches!(transport, Transport::Ssh { .. });

    match transport {
        Transport::Tcp { display, auth, .. } => {
            let val = match auth.config_spec() {
                Some(spec) => format!("{{ addr = \"{}\", token = \"{}\" }}", toml::escape(display), toml::escape(spec)),
                None => format!("\"{}\"", toml::escape(display)),
            };
            text = config::set_keys(&text, "hosts", &[(host_name, Some(val.clone()))]);
            summary_lines.push(format!("[hosts] {host_name} = {val}"));
            clear_superseded_collector_conn(cfg, &mut text, host_name, &mut summary_lines);
            if let TcpAuth::Inline { path, key, .. } = auth {
                key_write = Some((path.clone(), key.clone()));
            }
            if add_collector {
                apply_collector_update(cfg, &mut text, host_name, true, &mut summary_lines, &mut collector_note);
            }
        }
        Transport::Local { raw, .. } => {
            let val = format!("\"{}\"", toml::escape(raw));
            text = config::set_keys(&text, "hosts", &[(host_name, Some(val.clone()))]);
            summary_lines.push(format!("[hosts] {host_name} = {val}"));
            clear_superseded_collector_conn(cfg, &mut text, host_name, &mut summary_lines);
            if add_collector {
                apply_collector_update(cfg, &mut text, host_name, true, &mut summary_lines, &mut collector_note);
            }
        }
        Transport::Ssh { target, shell, bin } => {
            if cfg.hosts.iter().any(|h| h.name == host_name) {
                text = config::set_keys(&text, "hosts", &[(host_name, None)]);
                text = prune_empty_section(&text, "hosts");
                summary_lines.push(format!("removed superseded [hosts] {host_name}"));
            }
            let sec = format!("collector.host.{host_name}");
            let mut kvs: Vec<(&str, Option<String>)> = vec![
                ("ssh", Some(format!("\"{}\"", toml::escape(target)))),
                ("addr", None),
                ("token", None),
                ("ssh_shell", shell.map(|s| format!("\"{}\"", s.as_str()))),
                ("ssh_bin", bin.as_ref().map(|b| format!("\"{}\"", toml::escape(b)))),
            ];
            text = config::set_keys(&text, &sec, &kvs);
            kvs.retain(|(_, v)| v.is_some());
            for (k, v) in kvs {
                if let Some(v) = v {
                    summary_lines.push(format!("[{sec}] {k} = {v}"));
                }
            }
            apply_collector_update(cfg, &mut text, host_name, add_collector, &mut summary_lines, &mut collector_note);
        }
    }

    if !cfg!(feature = "collector") && (add_collector || is_ssh) {
        let msg = "this bedside binary was built without the collector feature; [collector] will activate on a build with collector enabled";
        collector_note = Some(match collector_note {
            Some(prev) => format!("{prev}; {msg}"),
            None => msg.into(),
        });
    }

    // Verify the generated config parses cleanly before touching disk.
    let mut check = Config::default();
    config::apply(&mut check, &text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("generated config is invalid: {e}")))?;

    Ok(Plan { config_path: config_path.to_path_buf(), new_config: text, key_write, host_name: host_name.to_string(), summary_lines, collector_note, is_ssh })
}

/// When replacing an alias with a `[hosts]` entry (TCP or local socket), remove
/// superseded connection overrides from `[collector.host.NAME]` while keeping
/// per-host retention settings (`retention_1m`, `retention_15m`) intact.
fn clear_superseded_collector_conn(cfg: &Config, text: &mut String, host_name: &str, summary_lines: &mut Vec<String>) {
    let Some(ch) = cfg.collector.per_host.iter().find(|h| h.name == host_name) else {
        return;
    };
    let has_conn = !ch.ssh.is_empty() || ch.ssh_shell.is_some() || !ch.ssh_bin.is_empty() || !ch.addr.is_empty() || !ch.token.is_empty();
    if !has_conn {
        return;
    }
    let sec = format!("collector.host.{host_name}");
    *text = config::set_keys(text, &sec, &[("ssh", None), ("ssh_shell", None), ("ssh_bin", None), ("addr", None), ("token", None)]);
    *text = prune_empty_section(text, &sec);
    summary_lines.push(format!("cleared superseded connection keys in [{sec}]"));
}

/// Remove `[section]` header line(s) if no key/value pairs remain in that section.
fn prune_empty_section(text: &str, section: &str) -> String {
    let has_pairs = toml::lines(text).any(|l| l.section == section && matches!(l.kind, toml::Kind::Pair(_, _)));
    if has_pairs {
        return text.to_string();
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut out: Vec<&str> = Vec::new();
    for l in toml::lines(body).filter(|_| !text.is_empty()) {
        if matches!(l.kind, toml::Kind::Header) && l.section == section {
            continue;
        }
        if l.text.trim().is_empty() && out.last().is_some_and(|prev| prev.trim().is_empty()) {
            continue;
        }
        out.push(l.text);
    }
    while out.first().is_some_and(|l| l.trim().is_empty()) {
        out.remove(0);
    }
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        return String::new();
    }
    let mut res = out.join("\n");
    res.push('\n');
    res
}

fn apply_collector_update(
    cfg: &Config,
    text: &mut String,
    host_name: &str,
    explicit_enable: bool,
    summary_lines: &mut Vec<String>,
    collector_note: &mut Option<String>,
) {
    let mut kvs: Vec<(&str, Option<String>)> = Vec::new();
    if !cfg.collector.hosts.is_empty() {
        let mut hosts = cfg.collector.hosts.clone();
        if !hosts.iter().any(|h| h == host_name) {
            hosts.push(host_name.to_string());
            let formatted = format!("[{}]", hosts.iter().map(|h| format!("\"{}\"", toml::escape(h))).collect::<Vec<_>>().join(", "));
            summary_lines.push(format!("[collector] hosts = {formatted}"));
            kvs.push(("hosts", Some(formatted)));
        }
    }
    if cfg.collector.enabled == Some(false) {
        if explicit_enable {
            summary_lines.push("[collector] enabled = true".into());
            kvs.push(("enabled", Some("true".into())));
        } else {
            *collector_note = Some("[collector] currently has enabled = false; pass --collector or set enabled = true to start pulling".into());
        }
    } else if explicit_enable && !cfg.collector.on() {
        summary_lines.push("[collector] enabled = true".into());
        kvs.push(("enabled", Some("true".into())));
    }
    if !kvs.is_empty() {
        *text = config::set_keys(text, "collector", &kvs);
    }
}

/// Write a client key file (`NAME SECRET\n`) atomically with mode 0600.
fn write_private_key_file(path: &Path, key: &Key) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid key file path"))?;
    sys::mkdirp(dir)?;
    let body = format!("{} {}\n", key.name, bedside_proto::auth::hex(&key.secret));
    sys::write_atomic(dir, file, body.as_bytes())
}

/// Atomically replace `config.toml` (creating parent directories if needed).
fn write_config_atomic(path: &Path, text: &str) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("config.toml");
    sys::mkdirp(dir)?;
    sys::write_atomic(dir, file, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TmpDir;
    use std::io::Cursor;

    const SAMPLE_SECRET: [u8; 32] = [0xab; 32];

    fn sample_token_line() -> String {
        format!("laptop {}", bedside_proto::auth::hex(&SAMPLE_SECRET))
    }

    fn fake_verified(host: &str, os: &str) -> VerifiedHost {
        let raw = format!("host={host}\nos={os}\ncores=8\nversion=0.4.0\nproto=4\n");
        VerifiedHost { info: Info::parse(raw.as_bytes()), proto: bedside_proto::VERSION }
    }

    #[test]
    fn host_name_validation_and_sanitization() {
        for ok in ["nas", "gpu-box", "pi.lan", "node_01", "A1.b-2_3"] {
            assert!(validate_host_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".hidden", "has space", "a/b", "a=b", "a\"b", &"x".repeat(65)] {
            assert!(validate_host_name(bad).is_err(), "{bad}");
        }
        assert_eq!(sanitize_host_name("my host:1").as_deref(), Some("my-host-1"));
        assert_eq!(sanitize_host_name("[::1]").as_deref(), Some("1"));
        assert_eq!(sanitize_host_name("..."), None);
    }

    #[test]
    fn ssh_target_parsing() {
        assert_eq!(parse_ssh_target("pi.lan").unwrap(), "pi.lan");
        assert_eq!(parse_ssh_target("alice@pi.lan").unwrap(), "alice@pi.lan");
        assert_eq!(parse_ssh_target("ssh:pi.lan").unwrap(), "pi.lan");
        assert_eq!(parse_ssh_target("ssh:alice@pi.lan").unwrap(), "alice@pi.lan");
        assert_eq!(parse_ssh_target("ssh://pi.lan").unwrap(), "pi.lan");
        assert_eq!(parse_ssh_target("ssh://alice@pi.lan/").unwrap(), "alice@pi.lan");
        assert_eq!(parse_ssh_target("ssh://alice@pi.lan:2222").unwrap(), "ssh://alice@pi.lan:2222");
        assert_eq!(parse_ssh_target("ssh://[::1]:2222").unwrap(), "ssh://[::1]:2222");
        assert_eq!(parse_ssh_target("ssh://alice@[::1]").unwrap(), "alice@::1");
        for bad in ["", "ssh:", "ssh://", "ssh://host/path", "ssh://@host", "ssh://host:0", "ssh://host:abc", "-oProxyCommand=x", "host name"] {
            assert!(parse_ssh_target(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn endpoint_parsing_rejects_invalid_ports_and_accepts_ipv6() {
        assert_eq!(parse_endpoint("nas").unwrap().1, "nas:7777");
        assert_eq!(parse_endpoint("nas:9000").unwrap().1, "nas:9000");
        assert_eq!(parse_endpoint("[::1]:7778").unwrap().1, "[::1]:7778");
        assert_eq!(parse_endpoint("::1").unwrap().1, "[::1]:7777");
        assert_eq!(parse_endpoint("unix:/tmp/b.sock").unwrap().1, "unix:/tmp/b.sock");
        for bad in ["", ":7777", "nas:0", "nas:abc", "nas:70000", "[::1", "[]", "bad host:7777", "-bad"] {
            assert!(parse_endpoint(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn preserves_comments_and_sections_for_ssh_and_local_hosts() {
        let dir = TmpDir::new("fleet-add-preserve");
        let cfg_path = dir.0.join("config.toml");
        let initial = "# top comment\ninterval = 2   # fast\n\n[budget]\ntotal = \"1G\"\n\n[hosts]\n# existing\nlocal2 = \"unix:/tmp/existing.sock\"\n";
        std::fs::write(&cfg_path, initial).unwrap();
        let cfg = config::load(Some(cfg_path.to_str().unwrap())).unwrap();

        let mut out = Vec::new();
        let opts = AddOpts {
            name: Some("pi".into()),
            ssh: Some("ssh://alice@pi.lan".into()),
            ssh_shell: Some("posix".into()),
            ssh_bin: Some("/usr/local/bin/bedside".into()),
            collector: true,
            yes: true,
            ..AddOpts::default()
        };
        run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("pi-host", "linux"))).unwrap();

        let written = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(written.contains("# top comment"), "{written}");
        assert!(written.contains("interval = 2   # fast"), "{written}");
        assert!(written.contains("# existing"), "{written}");
        assert!(written.contains("local2 = \"unix:/tmp/existing.sock\""), "{written}");
        assert!(written.contains("[collector.host.pi]"), "{written}");
        assert!(written.contains("ssh = \"alice@pi.lan\""), "{written}");
        assert!(written.contains("ssh_shell = \"posix\""), "{written}");
        assert!(written.contains("ssh_bin = \"/usr/local/bin/bedside\""), "{written}");
        assert!(written.contains("[collector]\nenabled = true"), "{written}");

        // Reload and check parsed config matches.
        let reloaded = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        let ch = reloaded.collector.per_host.iter().find(|h| h.name == "pi").unwrap();
        assert_eq!(ch.ssh, "alice@pi.lan");
        assert_eq!(ch.ssh_shell, Some(SshShell::Posix));
        assert_eq!(ch.ssh_bin, "/usr/local/bin/bedside");
    }

    #[cfg(feature = "net")]
    #[test]
    fn inline_token_writes_private_key_and_dry_run_writes_nothing() {
        let dir = TmpDir::new("fleet-add-inline");
        let cfg_path = dir.0.join("config.toml");
        let cfg = Config { config_path: cfg_path.clone(), ..Config::default() };

        // 1. Dry run leaves filesystem untouched and never leaks the secret.
        let mut out = Vec::new();
        let opts = AddOpts {
            name: Some("nas".into()),
            addr: Some("nas.ts.net:7777".into()),
            token: Some(sample_token_line()),
            collector: true,
            dry_run: true,
            yes: true,
            ..AddOpts::default()
        };
        run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("nas", "linux"))).unwrap();
        let text_out = String::from_utf8(out).unwrap();
        assert!(text_out.contains("dry run: nothing written"), "{text_out}");
        assert!(!text_out.contains(&bedside_proto::auth::hex(&SAMPLE_SECRET)), "secret leaked: {text_out}");
        assert!(!cfg_path.exists());
        assert!(!dir.0.join("keys").join("nas").exists());

        // 2. Real run writes mode-0600 key file and valid config.toml.
        let mut out = Vec::new();
        let opts = AddOpts {
            name: Some("nas".into()),
            addr: Some("nas.ts.net:7777".into()),
            token: Some(sample_token_line()),
            collector: true,
            yes: true,
            ..AddOpts::default()
        };
        run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("nas", "linux"))).unwrap();
        let key_path = dir.0.join("keys").join("nas");
        assert!(key_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let parsed_key = load_private_key_file(&key_path).unwrap();
        assert_eq!(parsed_key.name, "laptop");
        assert_eq!(parsed_key.secret, SAMPLE_SECRET);

        let reloaded = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        assert_eq!(reloaded.hosts.len(), 1);
        assert_eq!(reloaded.hosts[0].name, "nas");
        assert_eq!(reloaded.hosts[0].addr, "nas.ts.net:7777");
        assert_eq!(reloaded.hosts[0].token, format!("file:{}", key_path.display()));
        if cfg!(feature = "collector") {
            assert!(reloaded.collector.on());
        } else {
            assert!(std::fs::read_to_string(&cfg_path).unwrap().contains("[collector]\nenabled = true"));
        }
    }

    #[cfg(feature = "net")]
    #[test]
    fn duplicate_rejected_unless_force_or_interactive_confirm() {
        let dir = TmpDir::new("fleet-add-dup");
        let cfg_path = dir.0.join("config.toml");
        std::fs::write(&cfg_path, "[hosts]\nnas = \"10.0.0.1:7777\"\n").unwrap();
        let cfg = config::load(Some(cfg_path.to_str().unwrap())).unwrap();

        // Non-interactive without --force rejects immediately.
        let mut out = Vec::new();
        let opts = AddOpts { name: Some("nas".into()), addr: Some("10.0.0.2:7777".into()), no_auth: true, yes: true, ..AddOpts::default() };
        let err = run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| panic!("should not connect")).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        // Interactive decline leaves config unchanged.
        let mut out = Vec::new();
        let opts = AddOpts { name: Some("nas".into()), addr: Some("10.0.0.2:7777".into()), no_auth: true, ..AddOpts::default() };
        run_add_with_io(&cfg, opts, true, Cursor::new(b"n\n".to_vec()), &mut out, |_| Ok(fake_verified("nas", "linux"))).unwrap();
        assert!(std::fs::read_to_string(&cfg_path).unwrap().contains("10.0.0.1:7777"));

        // Non-interactive with --force replaces entry.
        let mut out = Vec::new();
        let opts = AddOpts { name: Some("nas".into()), addr: Some("10.0.0.2:7777".into()), no_auth: true, force: true, yes: true, ..AddOpts::default() };
        run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("nas", "linux"))).unwrap();
        assert!(std::fs::read_to_string(&cfg_path).unwrap().contains("10.0.0.2:7777"));
    }

    #[cfg(feature = "net")]
    #[test]
    fn interactive_wizard_flow_end_to_end() {
        let dir = TmpDir::new("fleet-add-wizard");
        let cfg_path = dir.0.join("config.toml");
        let cfg = Config { config_path: cfg_path.clone(), ..Config::default() };

        // Answers: 1 (TCP+token), addr, inline token, default host name, collector=y, write=y
        let input = format!("1\ngpu-box.ts.net:7777\n{}\n\ny\ny\n", sample_token_line());
        let mut out = Vec::new();
        run_add_with_io(&cfg, AddOpts::default(), true, Cursor::new(input.into_bytes()), &mut out, |_| Ok(fake_verified("gpu-box", "linux"))).unwrap();

        let reloaded = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        assert_eq!(reloaded.hosts.len(), 1);
        assert_eq!(reloaded.hosts[0].name, "gpu-box");
        assert_eq!(reloaded.hosts[0].addr, "gpu-box.ts.net:7777");
        if cfg!(feature = "collector") {
            assert!(reloaded.collector.on());
        } else {
            assert!(std::fs::read_to_string(&cfg_path).unwrap().contains("[collector]\nenabled = true"));
        }
        assert!(dir.0.join("keys").join("gpu-box").exists());
    }

    #[cfg(feature = "net")]
    #[test]
    fn tcp_without_auth_flag_is_rejected_non_interactively() {
        let dir = TmpDir::new("fleet-add-noauth");
        let cfg_path = dir.0.join("config.toml");
        let cfg = Config { config_path: cfg_path, ..Config::default() };
        let mut out = Vec::new();
        let opts = AddOpts { name: Some("nas".into()), addr: Some("nas:7777".into()), yes: true, ..AddOpts::default() };
        let err = run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("nas", "linux"))).unwrap_err();
        assert!(err.to_string().contains("--no-auth"), "{err}");
    }

    #[cfg(all(unix, feature = "net"))]
    #[test]
    fn token_file_permissions_checked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TmpDir::new("fleet-add-perms");
        let key_path = dir.0.join("nas.key");
        std::fs::write(&key_path, format!("# bedside token\n{}\n", sample_token_line())).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let cfg = Config { config_path: dir.0.join("config.toml"), ..Config::default() };
        let mut out = Vec::new();
        let opts = AddOpts {
            name: Some("nas".into()),
            addr: Some("nas:7777".into()),
            token_file: Some(key_path.to_string_lossy().into_owned()),
            yes: true,
            ..AddOpts::default()
        };
        let err = run_add_with_io(&cfg, opts.clone(), false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("nas", "linux"))).unwrap_err();
        assert!(err.to_string().contains("chmod 600"), "{err}");

        // Interactive mode offers to fix permissions and succeeds.
        let mut out = Vec::new();
        let opts_i = AddOpts { yes: false, ..opts };
        run_add_with_io(&cfg, opts_i, true, Cursor::new(b"y\nn\ny\n".to_vec()), &mut out, |_| Ok(fake_verified("nas", "linux"))).unwrap();
        assert_eq!(std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn collector_explicit_hosts_list_is_extended() {
        let dir = TmpDir::new("fleet-add-col-list");
        let cfg_path = dir.0.join("config.toml");
        std::fs::write(&cfg_path, "[collector]\nhosts = [\"alpha\"]\n").unwrap();
        let cfg = config::load(Some(cfg_path.to_str().unwrap())).unwrap();

        let mut out = Vec::new();
        let opts = AddOpts { name: Some("beta".into()), ssh: Some("beta.lan".into()), yes: true, ..AddOpts::default() };
        run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("beta", "linux"))).unwrap();

        let reloaded = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        assert_eq!(reloaded.collector.hosts, vec!["alpha", "beta"]);
    }

    #[test]
    fn windows_style_paths_round_trip_in_config() {
        let dir = TmpDir::new("fleet-add-winpath");
        let cfg_path = dir.0.join("config.toml");
        let cfg = Config { config_path: cfg_path.clone(), ..Config::default() };

        let mut out = Vec::new();
        let opts = AddOpts {
            name: Some("winbox".into()),
            ssh: Some("user@winbox".into()),
            ssh_shell: Some("cmd".into()),
            ssh_bin: Some(r"C:\Tools\bedside.exe".into()),
            yes: true,
            ..AddOpts::default()
        };
        run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("winbox", "windows"))).unwrap();

        let reloaded = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        let ch = reloaded.collector.per_host.iter().find(|h| h.name == "winbox").unwrap();
        assert_eq!(ch.ssh_bin, r"C:\Tools\bedside.exe");
    }

    #[cfg(feature = "net")]
    #[test]
    fn force_transport_switch_clears_superseded_connection_settings_and_keeps_retention() {
        let dir = TmpDir::new("fleet-add-switch");
        let cfg_path = dir.0.join("config.toml");

        // Start with an SSH host that also has custom collector retention.
        let initial = "\
[collector]
enabled = true

[collector.host.box]
ssh = \"alice@box.lan\"
ssh_shell = \"posix\"
ssh_bin = \"/usr/local/bin/bedside\"
retention_1m = \"30d\"
retention_15m = \"1y\"
";
        std::fs::write(&cfg_path, initial).unwrap();
        let cfg = config::load(Some(cfg_path.to_str().unwrap())).unwrap();

        // 1. Replace SSH with TCP (`--force`): [hosts] gets TCP, [collector.host.box]
        // loses ssh/ssh_shell/ssh_bin while keeping retention_1m/retention_15m.
        let mut out = Vec::new();
        let opts = AddOpts { name: Some("box".into()), addr: Some("10.0.0.5:7777".into()), no_auth: true, force: true, yes: true, ..AddOpts::default() };
        run_add_with_io(&cfg, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("box", "linux"))).unwrap();
        let after_tcp = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(after_tcp.contains("box = \"10.0.0.5:7777\""), "{after_tcp}");
        assert!(!after_tcp.contains("ssh ="), "{after_tcp}");
        assert!(!after_tcp.contains("ssh_shell ="), "{after_tcp}");
        assert!(!after_tcp.contains("ssh_bin ="), "{after_tcp}");
        assert!(after_tcp.contains("retention_1m = \"30d\""), "{after_tcp}");
        assert!(after_tcp.contains("retention_15m = \"1y\""), "{after_tcp}");

        let reloaded = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        assert_eq!(reloaded.hosts.len(), 1);
        let ch = reloaded.collector.per_host.iter().find(|h| h.name == "box").unwrap();
        assert!(ch.ssh.is_empty() && ch.ssh_shell.is_none() && ch.ssh_bin.is_empty());
        assert_eq!(ch.m1_retention, Some(30 * 86400));
        assert_eq!(ch.m15_retention, Some(365 * 86400));

        // 2. Replace TCP back with SSH (`--force`): old [hosts] entry is removed
        // (and empty [hosts] section pruned) while [collector.host.box] keeps retention.
        let mut out = Vec::new();
        let opts = AddOpts { name: Some("box".into()), ssh: Some("bob@box2.lan".into()), force: true, yes: true, ..AddOpts::default() };
        run_add_with_io(&reloaded, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("box", "linux"))).unwrap();
        let after_ssh = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(!after_ssh.contains("[hosts]"), "{after_ssh}");
        assert!(!after_ssh.contains("10.0.0.5:7777"), "{after_ssh}");
        assert!(after_ssh.contains("ssh = \"bob@box2.lan\""), "{after_ssh}");
        assert!(after_ssh.contains("retention_1m = \"30d\""), "{after_ssh}");

        let reloaded2 = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        assert!(reloaded2.hosts.is_empty());
        let ch2 = reloaded2.collector.per_host.iter().find(|h| h.name == "box").unwrap();
        assert_eq!(ch2.ssh, "bob@box2.lan");
        assert_eq!(ch2.m1_retention, Some(30 * 86400));

        // 3. Replacing an SSH host without retention removes the empty [collector.host.NAME] header.
        std::fs::write(&cfg_path, "[collector.host.solo]\nssh = \"solo.lan\"\n").unwrap();
        let cfg3 = config::load(Some(cfg_path.to_str().unwrap())).unwrap();
        let mut out = Vec::new();
        let opts = AddOpts { name: Some("solo".into()), addr: Some("10.0.0.9:7777".into()), no_auth: true, force: true, yes: true, ..AddOpts::default() };
        run_add_with_io(&cfg3, opts, false, Cursor::new(Vec::new()), &mut out, |_| Ok(fake_verified("solo", "linux"))).unwrap();
        let after_solo = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(!after_solo.contains("[collector.host.solo]"), "{after_solo}");
        assert!(after_solo.contains("solo = \"10.0.0.9:7777\""), "{after_solo}");
    }

    #[test]
    fn relative_token_and_config_paths_normalize_to_absolute_or_home() {
        let cwd = std::env::current_dir().unwrap();
        let abs = resolve_abs_path(Path::new("./sub/../keys/nas")).unwrap();
        assert_eq!(abs, cwd.join("keys").join("nas"));
        assert!(abs.is_absolute());

        let (key_path, spec) = default_key_path(Path::new("./bedside-rel.toml"), "nas").unwrap();
        assert!(key_path.is_absolute(), "{key_path:?}");
        let raw_spec_path = spec.strip_prefix("file:").unwrap();
        assert!(raw_spec_path.starts_with("~/") || Path::new(raw_spec_path).is_absolute(), "persisted token spec must not be cwd-relative: {spec}");
        assert_eq!(PathBuf::from(config::expand(raw_spec_path)), key_path);
    }
}

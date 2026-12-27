//! `bedside status`, `bedside storage`, `bedside fsck` and development commands
//! (chunk-stats, bench-sample).
use crate::Args;
use crate::budget;
use crate::codec::{self, MISSING};
use crate::collect::Collector;
use crate::config::Config;
use crate::json;
use crate::proto::{self, resp};
use crate::report::write_out as print;
use crate::series::{Registry, Sample};
use crate::store::{self, ChunkReader};
use crate::{elog, sys};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};

/// What `status` finds, before it is formatted.
struct Status {
    socket: String,
    denied: bool,
    /// a daemon answered the connection (perhaps in another version)
    running: bool,
    /// why its info could not be read
    error: Option<String>,
    info: Option<String>,
}

fn ask(cfg: &Config) -> Status {
    let socket = cfg.socket.clone();
    // A retrying TUI may be using the one local diagnostic connection.
    // Only retry an explicit Full; absence and other errors are final.
    let mut opened = proto::open(&socket);
    let until = std::time::Instant::now() + std::time::Duration::from_millis(2500);
    while opened.as_ref().is_err_and(proto::is_full_error) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let retry = proto::connect_timeout(&socket, Some(left)).and_then(|stream| {
            let left = until.saturating_duration_since(std::time::Instant::now());
            bedside_client::auth::handshake(proto::Conn::new(stream), None, Some(left)).map_err(io::Error::from)
        });
        if retry.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::TimedOut) {
            break;
        }
        opened = retry;
    }
    match opened {
        Ok(mut cn) => {
            #[cfg(windows)]
            let socket = match cn.stream() {
                proto::Stream::Local(pipe) => pipe.system_pipe().map(String::from).unwrap_or(socket),
                _ => socket,
            };
            let mut b = Vec::new();
            proto::empty_frame(&mut b, proto::req::INFO);
            match cn.request(&b, resp::INFO, crate::proto::ms(3000)) {
                Ok(i) => Status { socket, denied: false, running: true, error: None, info: Some(String::from_utf8_lossy(&i).into_owned()) },
                Err(e) => Status { socket, denied: false, running: true, error: Some(crate::proto::conn_why(&e)), info: None },
            }
        }
        Err(e) => Status {
            socket,
            denied: cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied,
            running: proto::is_version_error(&e) || proto::is_full_error(&e),
            error: Some(if proto::is_full_error(&e) {
                format!("{e}; see the daemon log for 'connection refused (Full)' and the leading client PIDs")
            } else {
                e.to_string()
            }),
            info: None,
        },
    }
}

/// `bedside status`: whether the daemon answered its info, which is the
/// exit status.
pub fn status(cfg: &Config, as_json: bool) -> io::Result<bool> {
    let now = sys::now();
    let st = ask(cfg);
    let text = if as_json { status_json(cfg, &st, now) } else { status_text(cfg, &st, now) };
    print(&text)?;
    Ok(st.info.is_some())
}

fn status_text(cfg: &Config, st: &Status, now: i64) -> String {
    let mut o = String::new();
    let _ = match &st.error {
        None => writeln!(o, "daemon     running ({})", st.socket),
        Some(e) if st.running => writeln!(o, "daemon     running ({}), but {e}", st.socket),
        Some(e) if st.denied => writeln!(o, "daemon     {e}"),
        Some(_) => writeln!(o, "daemon     not running (no answer on {})", st.socket),
    };
    // store.* is the table below; storage_cfg is for clients
    for line in st.info.iter().flat_map(|i| i.split('\n')).filter(|l| !l.is_empty() && !l.starts_with("store.") && !l.starts_with("storage_cfg=")) {
        let _ = writeln!(o, "  {line}");
    }
    let _ = writeln!(o, "data       {}", cfg.data_dir.display());
    if let Some(w) = sys::file_size(cfg.data_dir.join("wal")) {
        let _ = writeln!(o, "wal        {}", crate::textfmt::human_bytes(w as f64));
    }
    match storage_note(st.info.as_deref()) {
        Some(note) => {
            let _ = writeln!(o, "storage    {note}");
        }
        None => storage(&mut o, cfg, now, st.info.as_deref()),
    }
    #[cfg(feature = "collector")]
    if cfg.collector.on() {
        collector(&mut o, cfg, now);
    }
    o
}

/// `status --json` (its fields: docs/CLI.md).
fn status_json(cfg: &Config, st: &Status, now: i64) -> String {
    let opt = |v: Option<String>| v.unwrap_or_else(|| "null".into());
    let num = |v: Option<u64>| opt(v.map(|v| v.to_string()));
    let mut o = format!(
        "{{\"running\":{},\"answered\":{},\"socket\":{},\"error\":{},\"info\":",
        st.running,
        st.info.is_some(),
        json::quote(&st.socket),
        opt(st.error.as_deref().map(json::quote))
    );
    match &st.info {
        Some(i) => {
            let mut seen: Vec<&str> = Vec::new();
            o.push('{');
            // a key once, as its readers take it: the first
            for (k, v) in i.lines().filter_map(|l| l.split_once('=')) {
                if seen.contains(&k) {
                    continue;
                }
                let sep = if seen.is_empty() { "" } else { "," };
                let _ = write!(o, "{sep}{}:{}", json::quote(k), json::quote(v));
                seen.push(k);
            }
            o.push('}');
        }
        None => o.push_str("null"),
    }
    let _ = write!(
        o,
        ",\"data_dir\":{},\"wal_bytes\":{},\"storage\":",
        json::quote(&cfg.data_dir.display().to_string()),
        num(sys::file_size(cfg.data_dir.join("wal")))
    );
    if storage_note(st.info.as_deref()).is_some() {
        o.push_str("null");
    } else {
        let u = InUse::of(cfg, now, st.info.as_deref());
        let _ = write!(
            o,
            "{{\"limit_bytes\":{},\"limit_auto\":{},\"bytes\":{},\"steady_bytes\":{},\"tiers\":[",
            num(u.usage[3].budget),
            u.auto,
            u.usage[3].bytes,
            num(budget::total_steady(&u.usage).map(|v| v as u64))
        );
        for (i, x) in u.usage[..3].iter().enumerate() {
            let sep = if i > 0 { "," } else { "" };
            let _ = write!(
                o,
                "{sep}{{\"tier\":{},\"files\":{},\"bytes\":{},\"bytes_per_day\":{},\"oldest\":{},\"retention_s\":{},\"budget_bytes\":{},\"goes_back_days\":{:.1},\"set\":{}}}",
                json::quote(budget::NAMES[i]),
                x.files,
                x.bytes,
                num(x.per_day.map(|v| v as u64)),
                opt((x.files > 0).then(|| x.oldest.to_string())),
                x.retention,
                num(x.budget),
                back_days(x),
                u.set[i]
            );
        }
        o.push_str("]}");
    }
    #[cfg(feature = "collector")]
    if cfg.collector.on() {
        o.push_str(",\"collector\":[");
        for (i, h) in copies(cfg).iter().enumerate() {
            let sep = if i > 0 { "," } else { "" };
            let t = |v: i64| opt((v > 0).then(|| v.to_string()));
            let _ = write!(
                o,
                "{sep}{{\"host\":{},\"configured\":{},\"pulled\":{},\"until\":{},\"files\":{},\"bytes\":{},\"error\":{}}}",
                json::quote(&h.name),
                h.configured,
                t(h.state.ok),
                t(h.until()),
                h.files,
                h.bytes,
                opt((!h.state.err.is_empty()).then(|| json::quote(&h.state.err)))
            );
        }
        o.push(']');
    }
    o.push_str("}\n");
    o
}

/// One host's copy in the collector's store.
#[cfg(feature = "collector")]
struct CopyUse {
    name: String,
    configured: bool,
    files: usize,
    bytes: u64,
    state: crate::collector::State,
}

#[cfg(feature = "collector")]
impl CopyUse {
    /// How far its history goes (0: none).
    fn until(&self) -> i64 {
        self.state.next.iter().copied().max().unwrap_or(0)
    }
}

/// The hosts the collector pulls, then those it only still has files of.
#[cfg(feature = "collector")]
fn copies(cfg: &Config) -> Vec<CopyUse> {
    use crate::collector::{self, copy};
    let opts = collector::Opts::from_config(cfg);
    let mut all: Vec<CopyUse> = opts
        .targets
        .iter()
        .map(|t| CopyUse { name: copy::dir_name(&t.name), configured: true, files: 0, bytes: 0, state: collector::State::default() })
        .collect();
    for (name, files, bytes, state) in collector::usage(&opts.dir) {
        match all.iter_mut().find(|c| c.name == name) {
            Some(c) => (c.files, c.bytes, c.state) = (files, bytes, state),
            None => all.push(CopyUse { name, configured: false, files, bytes, state }),
        }
    }
    all
}

/// The collector's copies: per host, when it was last pulled, its files
/// and size, how far its history goes, and the last error.
#[cfg(feature = "collector")]
fn collector(o: &mut String, cfg: &Config, now: i64) {
    let c = &cfg.collector;
    let opts = crate::collector::Opts::from_config(cfg);
    let hosts = copies(cfg);
    let total: u64 = hosts.iter().map(|h| h.bytes).sum();
    let budget = c.budget.map_or_else(|| "no budget".to_string(), |b| format!("budget {}", budget::fmt_size(b)));
    let _ = writeln!(
        o,
        "collector  {} host(s) every {}, {} at once, {} in {} ({budget})",
        opts.targets.len(),
        crate::textfmt::span(c.every),
        c.concurrency,
        crate::textfmt::human_bytes(total as f64),
        opts.dir.display()
    );
    let _ = writeln!(o, "  {:<16} {:>10} {:>6} {:>10} {:>17}  note", "host", "pulled", "files", "size", "until");
    for h in hosts {
        let note = if !h.configured {
            "not configured (kept until retention or the budget removes it)"
        } else if h.state.tried == 0 {
            "not pulled yet"
        } else {
            &h.state.err
        };
        let _ = writeln!(
            o,
            "  {:<16} {:>10} {:>6} {:>10} {:>17}  {note}",
            h.name,
            if h.state.ok > 0 { format!("{} ago", crate::textfmt::span(now - h.state.ok)) } else { "never".into() },
            h.files,
            crate::textfmt::human_bytes(h.bytes as f64),
            if h.until() > 0 { sys::fmt_local(h.until()) } else { "-".into() }
        );
    }
}

/// What `status` says instead of the disk-use table, if anything: the
/// daemon's own answer decides whether it keeps history on disk
/// (`storage=memory`: a daemon built without storage); a client built
/// without storage cannot measure the files itself.
fn storage_note(daemon_info: Option<&str>) -> Option<String> {
    let get = |k: &str| daemon_info?.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('='));
    if get("storage") == Some("memory") {
        let h = get("history").and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        return Some(format!("memory only: the daemon keeps the last {} min, nothing on disk (built without the storage feature)", h / 60));
    }
    if !cfg!(feature = "storage") {
        return Some("disk use not shown: this bedside was built without the storage feature, so it cannot read the store".into());
    }
    None
}

/// `bedside reload`: the local daemon re-reads `[retention]` and `[budget]`
/// (as SIGHUP does; the request is refused over TCP).
pub fn reload(cfg: &Config) -> io::Result<()> {
    let mut cn = crate::proto::open_exact(&cfg.socket).map_err(|e| {
        if proto::is_version_error(&e) || proto::is_full_error(&e) {
            io::Error::new(e.kind(), format!("{}: {e}", cfg.socket))
        } else {
            io::Error::new(e.kind(), format!("no daemon on {}: {e}", cfg.socket))
        }
    })?;
    let mut b = Vec::new();
    proto::empty_frame(&mut b, proto::req::RELOAD);
    let m = cn.request(&b, resp::RELOADED, crate::proto::ms(5000)).map_err(|e| io::Error::other(format!("reload: {}", crate::proto::conn_why(&e))))?;
    print(&format!("{}\n", String::from_utf8_lossy(&m)))
}

/// `bedside storage [--target SIZE|auto|off] [--dry-run]`: the storage
/// planner of the TUI's storage page for this machine (crate::storageplan).
/// Without `--target` it shows the settings in use and the recommended
/// disk limit; with it, the limit becomes that, as a limit edit on the
/// page does: "auto" gives the limit and every row back to the planner
/// (the recommendation capped at 256M, re-evaluated by the daemon); a
/// size scales every row's size by the same ratio (within each row's
/// minimum and ceiling); "off" keeps the rows. The local daemon applies
/// them (`u`, or the file written here and `l` for a daemon without
/// `storage_cfg=1`); with no daemon running the config file is written
/// for its next start.
#[cfg(feature = "storage")]
pub fn storage_cmd(cfg: &Config, target: Option<&str>, dry_run: bool) -> io::Result<()> {
    use crate::storageplan::{self as sp, Choice, Input, Total};
    let now = sys::now();
    // the daemon's own figures and config file, when it serves them
    let mut daemon: Option<(crate::proto::Conn, bool)> = None;
    let mut input = None;
    let opened = crate::proto::open_exact(&cfg.socket);
    #[cfg(windows)]
    let explicit_system = proto::system_pipe(&cfg.socket);
    #[cfg(unix)]
    let explicit_system = false;
    // A busy or incompatible daemon runs there: neither ask it nor write
    // its config file behind its back
    if let Err(e) = &opened
        && (proto::is_version_error(e) || proto::is_full_error(e) || explicit_system)
    {
        return Err(io::Error::new(e.kind(), format!("{}: {e}", cfg.socket)));
    }
    if let Ok(mut cn) = opened {
        let mut b = Vec::new();
        proto::empty_frame(&mut b, proto::req::INFO);
        let info = cn.request(&b, resp::INFO, proto::ms(3000)).map_err(|e| io::Error::other(format!("storage: {}", proto::conn_why(&e))))?;
        if proto::diagnostic_info(&info) {
            return Err(io::Error::other("storage: daemon is full"));
        }
        let serves = proto::info::Info::parse(&info).serves_storage_cfg();
        if explicit_system && !serves {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "storage: AdminRequired"));
        }
        if serves {
            let mut b = Vec::new();
            proto::empty_frame(&mut b, proto::req::STORAGE);
            let t =
                cn.request(&b, resp::STORAGE, crate::proto::ms(10_000)).map_err(|e| io::Error::other(format!("storage: {}", crate::proto::conn_why(&e))))?;
            input = Some(Input::from_facts(&proto::storage::parse(&t)));
        }
        daemon = Some((cn, serves));
    }
    let file_st = || crate::config::load_storage(&cfg.config_path);
    let mut input = match input {
        Some(i) => i,
        None => {
            let (st, marks) = file_st()?;
            sp::resolve(&cfg.data_dir, &cfg.config_path, &st, marks, now).0
        }
    };
    if input.raw_every <= 0.0 {
        input.raw_every = sp::raw_every(cfg);
    }
    let rec = sp::recommend(&input);
    let total = match target {
        None => None,
        Some(t) if t.eq_ignore_ascii_case("auto") => Some(Total::Auto),
        Some(t) => Some(match budget::parse_size(t).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("--target: {e} (or auto)")))? {
            Some(b) => Total::Size(b),
            None => Total::Off,
        }),
    };
    let base = Choice::current(&input);
    let mut edge = None;
    let choice = total.map(|t| {
        let mut c = base;
        edge = match t {
            Total::Size(b) => c.fix_limit(&input, b),
            _ => c.set_limit(&input, t),
        };
        c
    });
    let mut o = storage_report(&input, &base, choice.as_ref());
    if let Some(m) = edge {
        let _ = writeln!(o, "{m}");
    }
    if total.is_none() {
        let _ = writeln!(
            o,
            "
bedside storage --target auto|SIZE|off sets the disk limit: a size scales every row by the same ratio; auto is the recommendation capped at {} (here {}), followed as the disk and growth change (--dry-run first shows what it does)",
            budget::fmt_size(sp::AUTO_CAP),
            budget::fmt_size(rec.auto_bytes())
        );
        return print(&o);
    }
    let choice = choice.unwrap_or(base);
    let changes = sp::changes(&input, &choice);
    if dry_run || !changes {
        o.push_str(if !changes {
            "
nothing to change
"
        } else {
            "
dry run: nothing written
"
        });
        return print(&o);
    }
    let p = sp::plan(&input, &choice);
    let (st, auto) = p.storage(&choice);
    match daemon {
        Some((mut cn, true)) => {
            let mut b = Vec::new();
            proto::storage::set_frame(&mut b, &sp::settings(&st, auto));
            let m =
                cn.request(&b, resp::RELOADED, crate::proto::ms(10_000)).map_err(|e| io::Error::other(format!("not set: {}", crate::proto::conn_why(&e))))?;
            let _ = writeln!(
                o,
                "
set disk limit {}: {}",
                p.total_text(&choice, &sp::tier_names(&input)),
                String::from_utf8_lossy(&m)
            );
        }
        d => {
            if cfg.config_path.as_os_str().is_empty() {
                return Err(io::Error::other("no config file to write"));
            }
            crate::config::save_storage_marked(&cfg.config_path, &file_st()?.0, &st, Some(auto))?;
            let _ = write!(
                o,
                "
wrote {}",
                cfg.config_path.display()
            );
            match d {
                Some((mut cn, _)) => {
                    let mut b = Vec::new();
                    proto::empty_frame(&mut b, proto::req::RELOAD);
                    match cn.request(&b, resp::RELOADED, crate::proto::ms(5000)) {
                        Ok(_) => o.push_str(
                            "; the daemon reloaded it
",
                        ),
                        Err(e) => {
                            let _ = writeln!(o, "; reload failed ({}): run bedside reload", crate::proto::conn_why(&e));
                        }
                    }
                }
                None => o.push_str(
                    "; no daemon runs: it applies them when it starts
",
                ),
            }
        }
    }
    print(&o)
}

/// The plan as text: where the data is, the recommendation, the disk
/// limit and each row (how far back it goes, what it uses, whose it is,
/// what goes at once), in the storage page's words.
#[cfg(feature = "storage")]
pub(crate) fn storage_report(input: &crate::storageplan::Input, base: &crate::storageplan::Choice, ch: Option<&crate::storageplan::Choice>) -> String {
    use crate::storageplan as sp;
    let mut o = String::new();
    let h = crate::textfmt::human_bytes;
    match &input.fs {
        Some(fs) => {
            let _ = writeln!(o, "data         {} (on {}: {}, {} free)", input.data_dir, fs.mount, h(fs.size as f64), h(fs.free as f64));
        }
        None => {
            let _ = writeln!(o, "data         {}", input.data_dir);
        }
    }
    let _ = writeln!(o, "config       {}", input.config);
    let rec = sp::recommend(input);
    let _ = writeln!(o, "recommended  {}", sp::rec_line(input, &rec));
    // the settings as they are (not replanned), and with a target the plan
    let old = sp::plan_now(input);
    let p = ch.map_or(old, |c| sp::plan(input, c));
    let ch = ch.unwrap_or(base);
    let names = sp::tier_names(input);
    let (was, now) = (sp::current_total_text(input), p.total_text(ch, &names));
    let lim = if sp::total_changes(input, &p, ch) { format!("{was} → {now}") } else { now };
    let _ = writeln!(o, "disk limit   {lim}, levels off at ~{} (a limit, not reserved)", h(p.steady));
    let del = sp::deletions(input, &p);
    let status = |r: &sp::Row| if r.set { "set" } else { "auto" };
    // wide enough for "set → auto" when a row changes hands
    let w = if (0..3).any(|c| p.rows[c].set != old.rows[c].set) { 12 } else { 6 };
    let _ = writeln!(o, "{:<13} {:>10} {:>11} {:>24} {:>21}  {:<w$}now", "detail", "used", "per day", "goes back", "uses", "");
    for c in 0..3 {
        let (r, was) = (&p.rows[c], &old.rows[c]);
        let pd = format!("{}{}", if r.estimated { "~" } else { "" }, h(r.rate));
        let arrow = |a: String, b: String| if a == b { b } else { format!("{a} → {b}") };
        let back = arrow(sp::goes_back_text(was.days), sp::goes_back_text(r.days));
        let uses = arrow(sp::uses_text(was.proj), sp::uses_text(r.proj));
        let st = arrow(status(was).into(), status(r).into());
        let gone = del.map(|d| sp::deleted_line(&d[c], input.now)).unwrap_or_default();
        let line = format!("{:<13} {:>10} {:>11} {back:>24} {uses:>21}  {st:<w$}{gone}", names[c], h(input.usage[c].bytes as f64), pd);
        let _ = writeln!(o, "{}", line.trim_end());
    }
    if let Some(m) = p.below_minimum().or_else(|| p.over_limit()) {
        let _ = writeln!(o, "{m}");
    }
    o.push_str("the open hour (the WAL) is outside the limit\n");
    o
}

/// The storage settings in use and the disk use under them: the daemon's
/// when it reports them (`store.*`), else the config's as the daemon would
/// plan them.
struct InUse {
    /// the limit is the planner's
    auto: bool,
    /// raw, 1m, 15m and the total (stat only)
    usage: [budget::Usage; 4],
    /// each row was set by hand
    set: [bool; 3],
    /// seconds between stored raw samples
    every: f64,
}

impl InUse {
    fn of(cfg: &Config, now: i64, daemon_info: Option<&str>) -> InUse {
        let get = |k: &str| daemon_info?.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('='));
        // the stored spacing: a sub-second sampling period stores one a second
        let every =
            get("interval").and_then(|v| v.trim().parse::<f64>().ok()).filter(|&v| v > 0.0).map_or_else(|| crate::storageplan::raw_every(cfg), |v| v.max(1.0));
        // When the daemon reports all four `store.*` lines, reuse its cached
        // usage directly (0 `statx` calls). Older daemons omit the 6th `oldest`
        // field, which we can recover from directory listings without statting.
        let from_daemon = (|| -> Option<[budget::Usage; 4]> {
            Some([
                budget::parse_info(get("store.raw")?)?,
                budget::parse_info(get("store.1m")?)?,
                budget::parse_info(get("store.15m")?)?,
                budget::parse_info(get("store.total")?)?,
            ])
        })();
        if let Some(mut usage) = from_daemon {
            if usage[..3].iter().any(|u| u.files > 0 && u.oldest == 0) {
                let oldest = store::oldest_chunks(&cfg.data_dir, &cfg.tiers);
                for (u, o) in usage[..3].iter_mut().zip(oldest) {
                    if u.files > 0 && u.oldest == 0 {
                        u.oldest = o.unwrap_or(0);
                    }
                }
            }
            let st = crate::config::Storage {
                retention: [usage[0].retention, usage[1].retention, usage[2].retention],
                budgets: budget::Budgets { cat: [usage[0].budget, usage[1].budget, usage[2].budget], total: usage[3].budget },
            };
            let mut auto = cfg.storage_auto;
            if let Some(l) = get("store.limit") {
                auto.total = l == "auto";
            }
            return InUse { auto: auto.total, usage, set: crate::storageplan::Choice::configured(&st, auto).set, every };
        }
        let (mut input, r) = crate::storageplan::resolve(&cfg.data_dir, &cfg.config_path, &crate::config::Storage::of(cfg), cfg.storage_auto, now);
        let mut st = r.st;
        let mut auto = r.auto;
        let mut overridden = false;
        for (i, name) in budget::NAMES.iter().chain(&["total"]).enumerate() {
            let Some(u) = get(&format!("store.{name}")).and_then(budget::parse_info) else { continue };
            overridden = true;
            if i == 3 {
                st.budgets.total = u.budget;
            } else {
                st.retention[i] = u.retention;
                st.budgets.cat[i] = u.budget;
            }
        }
        if overridden {
            input.set_current(&st);
        }
        if let Some(l) = get("store.limit") {
            auto.total = l == "auto";
        }
        InUse {
            auto: auto.total,
            usage: input.usage,
            // whose each row is, in the storage page's words
            set: crate::storageplan::Choice::configured(&st, auto).set,
            every,
        }
    }
}

/// The total, disk use per category (tiers), the budgets, and
/// the steady size each retention leads to at the recent growth.
fn storage(o: &mut String, cfg: &Config, now: i64, daemon_info: Option<&str>) {
    let u = InUse::of(cfg, now, daemon_info);
    let limit = match u.usage[3].budget {
        Some(t) if u.auto => {
            format!("{} ★auto for all history (what this machine's disk and growth suggest, at most 256M; a limit, not reserved)", budget::fmt_size(t))
        }
        Some(t) => format!("{} for all history ([budget] total; a limit, not reserved)", budget::fmt_size(t)),
        None => "no limit ([budget] total = \"off\")".to_string(),
    };
    let _ = writeln!(o, "disk limit {limit}");
    storage_table(o, &u.usage, &crate::storageplan::names_every(u.every), u.set);
}

/// Days of history a tier comes to: its retention, or less when the budget
/// holds less.
fn back_days(x: &budget::Usage) -> f64 {
    let kept = x.retention as f64 / 86400.0;
    x.holds_days().map_or(kept, |d| d.min(kept))
}

fn storage_table(o: &mut String, u: &[budget::Usage; 4], names: &[String; 3], set: [bool; 3]) {
    let _ = writeln!(o, "{:<13} {:>6} {:>11} {:>12} {:>17}  goes back", "detail", "files", "size", "per day", "oldest");
    for (i, x) in u[..3].iter().enumerate() {
        let _ = writeln!(
            o,
            "{:<13} {:>6} {:>11} {:>12} {:>17}  {} {}",
            names[i],
            x.files,
            crate::textfmt::human_bytes(x.bytes as f64),
            x.per_day.map_or_else(|| "-".into(), crate::textfmt::human_bytes),
            if x.files > 0 { sys::fmt_local(x.oldest) } else { "-".into() },
            // as the storage page says it
            crate::storageplan::goes_back_text(back_days(x)),
            if set[i] { "set" } else { "auto" }
        );
    }
    let st = budget::total_steady(u);
    let _ = writeln!(o, "projection (growth from the last week's complete files):");
    for (i, x) in u.iter().enumerate() {
        let _ = writeln!(o, "  {}", budget::projection_line(if i == 3 { "total" } else { budget::NAMES[i] }, x, st));
    }
}

/// Fully decode one chunk file: its header and how many series it holds,
/// or what is wrong with it.
pub fn check_chunk(data: &[u8], cols: &mut Vec<i64>, u: &mut Vec<u64>) -> Result<(ChunkHeader, usize), String> {
    let mut cr = ChunkReader::open(data).map_err(|_| "bad checksum or header".to_string())?;
    let hdr = ChunkHeader { start: cr.start, interval: cr.interval, slots: cr.slots, kind: cr.kind };
    let slots = cr.slots as usize;
    let mut n = 0;
    loop {
        match cr.next_entry() {
            Ok(Some(e)) => {
                cols.resize(slots * e.ncols, 0);
                if store::decode_entry(&e, cols, slots, u).is_err() {
                    return Err(format!("series {:?} does not decode", e.name));
                }
                n += 1;
            }
            Ok(None) if cr.seen == cr.nseries => return Ok((hdr, n)),
            Ok(None) => return Err(format!("ends after {} of its {} series", cr.seen, cr.nseries)),
            Err(_) => return Err(format!("series {} of {} is cut short", n + 1, cr.nseries)),
        }
    }
}

#[derive(Debug)]
pub struct ChunkHeader {
    pub start: i64,
    pub interval: u32,
    pub slots: u32,
    pub kind: store::Kind,
}

/// Verify one chunk file of `t` at `s`, reusing caller-supplied buffers.
/// Returns `Ok(nseries)` when sound, or `Err((readable, why))` when damaged.
fn check_tier_chunk(
    dir: &std::path::Path,
    t: &store::Tier,
    s: i64,
    path: &mut std::path::PathBuf,
    buf: &mut Vec<u8>,
    cols: &mut Vec<i64>,
    u: &mut Vec<u64>,
) -> Result<usize, (bool, String)> {
    store::chunk_path_into(dir, s, path);
    if let Err(e) = store::read_chunk_path_into(path, buf) {
        return Err((false, format!("cannot be read: {e}")));
    }
    match check_chunk(buf, cols, u) {
        Err(why) => Err((true, why)),
        Ok((h, _)) if h.start != s => Err((true, format!("its header says it starts at {}", h.start))),
        Ok((h, _)) if (h.kind == store::Kind::Raw) != (t.name == "raw") => Err((true, "it belongs to another tier".to_string())),
        Ok((h, _)) if h.slots.checked_mul(h.interval) != Some(t.chunk_secs) || (t.name != "raw" && h.interval != t.interval) => {
            Err((true, format!("its header has {} slots of {}s, not a {} file's", h.slots, h.interval, t.name)))
        }
        Ok((_, n)) => Ok(n),
    }
}

struct ChunkProblem {
    start: i64,
    readable: bool,
    why: String,
}

/// Target ceiling on simultaneous raw chunk buffers held by parallel `fsck`
/// workers: keeps 1 MiB chunk stores at full concurrency (16 threads) while
/// preventing multi-MiB wide-store chunks from ballooning peak RSS.
const FSCK_BUF_BUDGET: usize = 16 << 20;

/// Verify all chunks in `starts` across up to `max_threads` worker threads,
/// returning `(total_series, sorted_problems)` in deterministic timestamp order.
fn check_tier_chunks(dir: &std::path::Path, t: &store::Tier, starts: &[i64], max_threads: usize) -> (usize, Vec<ChunkProblem>) {
    let sample_bytes = starts.first().and_then(|&s| sys::file_size(dir.join(store::chunk_name(s)))).unwrap_or(0) as usize;
    let mem_cap = FSCK_BUF_BUDGET.checked_div(sample_bytes).map_or(max_threads, |n| n.max(1));
    let workers = max_threads.min(starts.len()).min(mem_cap);
    if starts.len() < 4 || workers <= 1 {
        let mut path = std::path::PathBuf::with_capacity(dir.as_os_str().len() + 32);
        let (mut buf, mut cols, mut u) = (Vec::new(), Vec::new(), Vec::new());
        let mut series = 0;
        let mut problems = Vec::new();
        for &s in starts {
            match check_tier_chunk(dir, t, s, &mut path, &mut buf, &mut cols, &mut u) {
                Ok(n) => series += n,
                Err((readable, why)) => problems.push(ChunkProblem { start: s, readable, why }),
            }
        }
        return (series, problems);
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<(usize, Vec<ChunkProblem>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut path = std::path::PathBuf::with_capacity(dir.as_os_str().len() + 32);
                    let (mut buf, mut cols, mut u) = (Vec::new(), Vec::new(), Vec::new());
                    let mut series = 0;
                    let mut problems = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&s) = starts.get(idx) else { break };
                        match check_tier_chunk(dir, t, s, &mut path, &mut buf, &mut cols, &mut u) {
                            Ok(n) => series += n,
                            Err((readable, why)) => problems.push(ChunkProblem { start: s, readable, why }),
                        }
                    }
                    (series, problems)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("fsck worker panicked")).collect()
    });
    let mut series = 0;
    let mut problems = Vec::new();
    for (s, p) in results {
        series += s;
        problems.extend(p);
    }
    problems.sort_unstable_by_key(|p| p.start);
    (series, problems)
}

/// Rebuild multiple independent moved-aside rollup chunks of one tier in
/// parallel, returning outcomes in the exact ascending order of `aside`.
fn rebuild_aside_rollups(cfg: &Config, t: &store::Tier, aside: &[i64], max_threads: usize) -> Vec<io::Result<bool>> {
    let workers = max_threads.min(aside.len());
    if aside.len() < 2 || workers <= 1 {
        let mut sc = codec::Scratch::new();
        return aside.iter().map(|&s| store::rebuild_rollup(&mut sc, &cfg.data_dir, &cfg.tiers, t, s)).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut outcomes: Vec<Option<io::Result<bool>>> = (0..aside.len()).map(|_| None).collect();
    let results: Vec<Vec<(usize, io::Result<bool>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut sc = codec::Scratch::new();
                    let mut local = Vec::new();
                    loop {
                        let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&s) = aside.get(idx) else { break };
                        local.push((idx, store::rebuild_rollup(&mut sc, &cfg.data_dir, &cfg.tiers, t, s)));
                    }
                    local
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("fsck repair worker panicked")).collect()
    });
    for local in results {
        for (idx, res) in local {
            outcomes[idx] = Some(res);
        }
    }
    outcomes.into_iter().map(|r| r.expect("every aside chunk processed")).collect()
}

/// `fsck`: decode every chunk file of every tier, checking its checksum,
/// that its header matches the tier and the file's name, and that every
/// series decodes. A raw chunk has its own interval (the one it was sampled
/// at). Prints one line a tier, one a damaged file and one a file moved
/// aside; returns how many are damaged.
///
/// With `repair` (no daemon may run on the data) a damaged file is moved
/// aside (`.vch.bad`), and rollups moved aside, now or earlier, are rebuilt
/// from the finer tiers as far as those go back. Returns those still
/// damaged.
pub fn fsck(cfg: &Config, repair: bool) -> io::Result<usize> {
    let n_threads = std::thread::available_parallelism().map(usize::from).unwrap_or(1).min(16);
    let (bad, o) = fsck_with_threads(cfg, repair, n_threads)?;
    print(&o)?;
    Ok(bad)
}

fn fsck_with_threads(cfg: &Config, repair: bool, max_threads: usize) -> io::Result<(usize, String)> {
    let _lock = match repair.then(|| crate::daemon::lock_data_dir(cfg)).transpose() {
        Ok(l) => l,
        Err(e) => {
            if e.kind() == io::ErrorKind::AddrInUse {
                elog!("a daemon uses {}: stop it before fsck --repair", cfg.data_dir.display());
            }
            return Err(e);
        }
    };
    let mut fixed = 0;
    let mut o = String::new();
    let (mut bad, mut total) = (0, 0);
    // raw first: rollups are rebuilt from sound files only
    for t in cfg.tiers.all() {
        let dir = store::tier_dir(&cfg.data_dir, t.name);
        let starts = store::list_chunks(&dir);
        let (series, found_problems) = check_tier_chunks(&dir, &t, &starts, max_threads);
        let mut tier_bad = 0;
        let mut problems = String::new();
        for p in found_problems {
            let file = dir.join(store::chunk_name(p.start));
            let _ = writeln!(problems, "  {}: {}", file.display(), p.why);
            if repair && p.readable {
                std::fs::rename(&file, dir.join(format!("{}.vch.bad", p.start)))?;
                fixed += 1;
            } else {
                tier_bad += 1;
            }
        }
        let mut aside: Vec<i64> = sys::list_dir(&dir).iter().filter_map(|n| store::parse_chunk_name(n.strip_suffix(".bad")?)).collect();
        aside.sort_unstable();
        if repair && t.name != "raw" {
            if !aside.is_empty() {
                // Return worker-thread arena pages before rebuilding rollups.
                sys::release_heap();
            }
            // Cap parallel rollup rebuilds at 4 workers to bound combined RSS.
            let rebuilt = rebuild_aside_rollups(cfg, &t, &aside, max_threads.min(4));
            for (s, res) in aside.into_iter().zip(rebuilt) {
                let what = if res? {
                    fixed += 1;
                    "moved aside; rebuilt from the finer tiers as far as they go back"
                } else {
                    "moved aside; no finer data to rebuild it from"
                };
                let _ = writeln!(problems, "  {}.bad: {what}", dir.join(store::chunk_name(s)).display());
            }
        } else {
            for s in aside {
                let what = match t.name {
                    "raw" => "moved aside",
                    _ => "moved aside (--repair rebuilds it)",
                };
                let _ = writeln!(problems, "  {}.bad: {what}", dir.join(store::chunk_name(s)).display());
            }
        }
        total += starts.len();
        bad += tier_bad;
        let state = if tier_bad == 0 { "sound".to_string() } else { format!("{tier_bad} damaged") };
        let files = if starts.len() == 1 { "file " } else { "files" };
        let _ = writeln!(o, "{:<4} {:>6} {files}  {:>8} series  {state}", t.name, starts.len(), series);
        o.push_str(&problems);
    }
    if fixed > 0 {
        store::bump_generation(&cfg.data_dir)?;
    }
    match bad {
        0 if fixed > 0 => {
            let _ = writeln!(o, "the chunk files left are sound");
        }
        0 => {
            let _ = writeln!(o, "all {total} chunk files are sound");
        }
        _ => {
            let _ = writeln!(o, "{bad} of {total} chunk files are damaged");
        }
    }
    Ok((bad, o))
}

struct ChunkSummary {
    kind: store::Kind,
    entries: usize,
    payload_bytes: usize,
    file_bytes: usize,
    present: usize,
}

fn collect_vch_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let ft = entry.file_type()?;
        let p = entry.path();
        if ft.is_dir() {
            collect_vch_files(&p, out)?;
        } else if ft.is_file() && p.extension().is_some_and(|ext| ext == "vch") {
            out.push(p);
        }
    }
    Ok(())
}

fn inspect_chunk(path: &Path, col: &mut Vec<i64>, u: &mut Vec<u64>, mut detail: Option<&mut String>) -> io::Result<ChunkSummary> {
    let data = sys::read_file(path, 256 << 20)?;
    let mut cr = ChunkReader::open(&data)?;
    let slots = cr.slots as usize;
    let ncols = if cr.kind == store::Kind::Raw { 1 } else { store::ROLLUP_COLS };
    col.resize(slots * ncols, 0);
    let (mut entries, mut payload_bytes, mut present) = (0usize, 0usize, 0usize);
    while let Some(e) = cr.next_entry()? {
        store::decode_entry(&e, col, slots, u)?;
        let first = &col[..slots];
        let p = first.iter().filter(|&&v| v != MISSING).count();
        if let Some(o) = detail.as_deref_mut() {
            let mut runs = 0;
            let mut prev = MISSING;
            for &v in first {
                if v != prev {
                    runs += 1;
                }
                prev = v;
            }
            // mode byte of the first column, after its presence runs (FORMAT.md)
            let mut r = codec::Reader::new(e.body);
            let mode = (|| {
                for _ in 0..r.varint()? {
                    r.varint()?;
                }
                r.byte()
            })()
            .unwrap_or(0);
            let _ = writeln!(
                o,
                "{:<20} {:>6} B  {:>5} present  {:>5} changes  {:.2} bits/value  mode {mode}",
                e.name,
                e.body.len(),
                p,
                runs,
                (e.body.len() * 8) as f64 / p.max(1) as f64
            );
        }
        present += p;
        payload_bytes += e.body.len();
        entries += 1;
    }
    if cr.seen != cr.nseries {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("ends after {} of its {} series", cr.seen, cr.nseries)));
    }
    if let Some(o) = detail {
        let _ = writeln!(o, "total {payload_bytes} B of {} (header+names {})", data.len(), data.len().saturating_sub(payload_bytes));
    }
    Ok(ChunkSummary { kind: cr.kind, entries, payload_bytes, file_bytes: data.len(), present })
}

fn chunk_stats_report(paths: &[&Path]) -> io::Result<(String, usize)> {
    let mut files = Vec::new();
    let mut path_errors: Vec<(PathBuf, io::Error)> = Vec::new();
    for &p in paths {
        match std::fs::metadata(p) {
            Ok(m) if m.is_dir() => {
                if let Err(e) = collect_vch_files(p, &mut files) {
                    path_errors.push((p.to_path_buf(), e));
                }
            }
            Ok(_) => files.push(p.to_path_buf()),
            Err(e) => path_errors.push((p.to_path_buf(), e)),
        }
    }
    if paths.len() == 1 && files.is_empty() && path_errors.len() == 1 {
        return Err(path_errors.remove(0).1);
    }
    let (mut col, mut u) = (Vec::new(), Vec::new());
    let mut o = String::new();
    if files.len() == 1 && path_errors.is_empty() {
        inspect_chunk(&files[0], &mut col, &mut u, Some(&mut o))?;
        return Ok((o, 0));
    }
    let mut errors = path_errors.len();
    for (p, e) in &path_errors {
        let _ = writeln!(o, "ERROR   {}: {e}", p.display());
    }
    let (mut ok_files, mut total_entries, mut total_payload, mut total_bytes, mut total_present) = (0, 0, 0, 0, 0);
    for f in &files {
        match inspect_chunk(f, &mut col, &mut u, None) {
            Ok(s) => {
                let kind = if s.kind == store::Kind::Raw { "raw" } else { "rollup" };
                let bits = (s.payload_bytes * 8) as f64 / s.present.max(1) as f64;
                let _ = writeln!(
                    o,
                    "{kind:<6} {:>5} entries {:>9} B of {:>9} B (header+names {:>7} B)  {:>5.2} bits/value  {}",
                    s.entries,
                    s.payload_bytes,
                    s.file_bytes,
                    s.file_bytes.saturating_sub(s.payload_bytes),
                    bits,
                    f.display()
                );
                ok_files += 1;
                total_entries += s.entries;
                total_payload += s.payload_bytes;
                total_bytes += s.file_bytes;
                total_present += s.present;
            }
            Err(e) => {
                errors += 1;
                let _ = writeln!(o, "ERROR   {}: {e}", f.display());
            }
        }
    }
    let total_files = ok_files + errors;
    let file_word = if total_files == 1 { "file" } else { "files" };
    let err_word = if errors == 1 { "error" } else { "errors" };
    let bits = if total_present == 0 { 0.0 } else { (total_payload * 8) as f64 / total_present as f64 };
    let _ = writeln!(
        o,
        "total {total_files} {file_word} ({ok_files} ok, {errors} {err_word}), {total_entries} entries, {total_payload} B of {total_bytes} B (header+names {}), {bits:.2} bits/value",
        total_bytes.saturating_sub(total_payload)
    );
    Ok((o, errors))
}

/// Development: per-series encoded size of one chunk file, or summary across
/// multiple chunk files / directories.
pub fn chunk_stats(paths: &[String]) -> io::Result<()> {
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let (o, errors) = chunk_stats_report(&refs)?;
    print(&o)?;
    if errors > 0 {
        let err_word = if errors == 1 { "error" } else { "errors" };
        return Err(io::Error::other(format!("chunk-stats: {errors} {err_word}")));
    }
    Ok(())
}

#[cfg(windows)]
fn rusage_us() -> i64 {
    (crate::win::process_cpu_ns() / 1000) as i64
}

#[cfg(unix)]
fn rusage_us() -> i64 {
    crate::sys::rusage().0
}

fn arg_num(args: &Args, name: &str, default: u64) -> u64 {
    args.opt(name).and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn bench_sample_params(args: &Args) -> (u64, u64) {
    let n = arg_num(args, "-n", 20).max(1);
    let pause = if args.flag("--burst") { 0 } else { arg_num(args, "--sleep-ms", 100) };
    (n, pause)
}

fn bench_sleep_hint(n: u64, sleep_ms: u64) -> Option<String> {
    let total_ms = n.saturating_mul(sleep_ms);
    if total_ms < 5_000 {
        return None;
    }
    let secs = total_ms.saturating_add(500) / 1000;
    Some(format!("note: sleeping ~{secs}s between samples; pass --burst (--sleep-ms 0) for hot-loop CPU profiling"))
}

/// Development: per-sample collection cost (`bench-sample [-n N] [--sleep-ms MS | --burst]`).
pub fn bench_sample(args: &Args) -> io::Result<()> {
    let (n, pause) = bench_sample_params(args);
    if let Some(hint) = bench_sleep_hint(n, pause) {
        eprintln!("{hint}");
    }
    let mut reg = Registry::new();
    let mut col = Collector::new(&mut reg)?;
    let mut s = Sample::new();
    s.reset(reg.count(), sys::now());
    col.sample(&mut reg, &mut s);
    col.set_profile(true);
    // Warm up any one-time CPU clock calibration (e.g. ARM64 cycle-to-ns)
    // before starting either wall or CPU benchmark timers.
    let _ = rusage_us();
    let r0 = rusage_us();
    let mut wall_ns = 0u64;
    for _ in 0..n {
        if pause > 0 {
            std::thread::sleep(std::time::Duration::from_millis(pause));
        }
        s.reset(reg.count(), sys::now());
        let s0 = sys::mono_ns();
        col.sample(&mut reg, &mut s);
        wall_ns += sys::mono_ns().saturating_sub(s0);
    }
    let cpu = rusage_us() - r0;
    let mut o = format!("{} series, {n} samples, avg {} us/sample wall, {} us/sample CPU\n", reg.count(), wall_ns / n / 1000, cpu / n as i64);
    for (name, ns) in col.profile() {
        let _ = writeln!(o, "  {name:<9} {} us", ns / n / 1000);
    }
    for (i, sr) in reg.list.iter().enumerate() {
        let v = s.get(i as u32);
        if v == MISSING {
            let _ = write!(o, "{}=-  ", sr.name);
        } else {
            let _ = write!(o, "{}={v}/{}  ", sr.name, sr.scale);
        }
    }
    o.push('\n');
    print(&o)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The storage line follows the daemon's answer, not this build: a
    /// live-only daemon says so whatever the client, and a client without
    /// storage says it cannot measure, not that the daemon has no disk.
    #[test]
    fn the_storage_line_follows_the_daemon() {
        let live = "host=h\nstorage=memory\nhistory=3600\n";
        assert!(storage_note(Some(live)).unwrap().starts_with("memory only: the daemon keeps the last 60 min"));
        let disk = "host=h\nstore.raw=0,,2592000,,0\n";
        // with storage: the disk table; without: why it is not shown
        let want = (!cfg!(feature = "storage"))
            .then(|| "disk use not shown: this bedside was built without the storage feature, so it cannot read the store".to_string());
        for info in [Some(disk), None] {
            assert_eq!(storage_note(info), want);
        }
    }

    /// A row that changes hands keeps a space before what it deletes.
    #[cfg(feature = "storage")]
    #[test]
    fn the_storage_report_keeps_its_columns_apart() {
        use crate::storageplan as sp;
        let day = 86400;
        let now = 1_796_601_600;
        let mut u: [budget::Usage; 4] = Default::default();
        for (c, (rate, days)) in [(3.0e6, 30), (3.0e5, 730), (2.0e4, 3650)].into_iter().enumerate() {
            u[c] = budget::Usage { per_day: Some(rate), retention: days * day, ..Default::default() };
        }
        let mut i = sp::Input::from_usage(u, false, now);
        i.marks.retention[0] = false; // raw set by hand
        let file = |k: i64| budget::DataFile { start: now - (k + 1) * day, end: now - k * day, size: 100 << 20, name: String::new(), keep: false };
        let cat = |files| budget::Cat { dir: Default::default(), span: day, retention: 365 * day, files };
        i.cats = Some([cat((0..29).rev().map(file).collect()), cat(Vec::new()), cat(Vec::new())]);
        let base = sp::Choice::current(&i);
        let t = storage_report(&i, &base, Some(&sp::Choice::auto()));
        let line = t.lines().find(|l| l.contains("set → auto")).unwrap_or_else(|| panic!("{t}"));
        assert!(line.ends_with("set → auto") || line.contains("set → auto  deletes "), "{t}");
        assert!(line.contains("deletes"), "{t}");
    }

    #[cfg(all(windows, feature = "storage"))]
    #[test]
    fn missing_pipe_keeps_storage_local_and_refuses_reload_and_mark() {
        let dir = store::TmpDir::new("storage-local");
        let cfg = Config {
            data_dir: dir.0.join("data"),
            config_path: dir.0.join("config.toml"),
            socket: format!(r"\\.\pipe\bedside-missing-{}", std::process::id()),
            ..Config::default()
        };
        assert!(reload(&cfg).is_err());
        let err = crate::report::add_mark(&cfg, Some("test")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(err.to_string(), "NoDaemon");
        storage_cmd(&cfg, Some("1G"), false).unwrap();
        assert_eq!(crate::config::load_storage(&cfg.config_path).unwrap().0.budgets.total, Some(1 << 30));
    }

    /// The JSON form with no daemon: nulls where there is nothing, and the
    /// store's tiers.
    #[test]
    fn status_as_json() {
        let data = store::TmpDir::new("status-json");
        let cfg = Config { data_dir: data.0.clone(), socket: "no \"daemon\"".into(), ..Config::default() };
        let gone = Status { socket: cfg.socket.clone(), denied: false, running: false, error: Some("no".into()), info: None };
        let v = json::parse(&status_json(&cfg, &gone, 1_796_601_600)).unwrap();
        assert_eq!(v.get("info"), Some(&json::Value::Null));
        assert_eq!(v.get("socket").and_then(json::Value::as_str), Some("no \"daemon\""));
        assert_eq!(v.get("storage") == Some(&json::Value::Null), !cfg!(feature = "storage"));
        let live =
            Status { socket: "actual".into(), denied: false, running: true, error: None, info: Some("host=h\nstorage=memory\nhost=again\nnote=a=b\n".into()) };
        let v = json::parse(&status_json(&cfg, &live, 1_796_601_600)).unwrap();
        assert_eq!(v.get("socket").and_then(json::Value::as_str), Some("actual"));
        assert!(status_text(&cfg, &live, 1_796_601_600).contains("running (actual)"));
        let info = |k: &str| v.get("info").and_then(|i| i.get(k)).and_then(json::Value::as_str);
        assert_eq!((info("host"), info("note")), (Some("h"), Some("a=b")));
        assert_eq!(v.get("storage"), Some(&json::Value::Null), "a daemon that keeps nothing on disk");
    }

    /// fsck passes a store as sealed and counts a damaged chunk: one cut
    /// short, one with a byte changed (the checksum), one at the wrong name.
    #[cfg(feature = "storage")]
    #[test]
    fn fsck_finds_damaged_chunks() {
        use crate::db::Db;
        use crate::store::TmpDir;
        let data = TmpDir::new("fsck");
        let hour = (sys::now() / 3600 - 2) * 3600;
        let mut reg = Registry::new();
        let mut db = Db::new(&data.0, store::Tiers::default()).unwrap();
        db.quiet = true;
        db.recover(&mut reg, hour).unwrap();
        reg.add("cpu", 10);
        reg.add("neg", 1);
        // an hour and a bit: the append past the hour seals it
        for t in (hour..hour + 3600 + 10).step_by(2) {
            db.append(&mut reg, t, &[t % 1000, -(t % 77)]).unwrap();
        }
        db.close();
        let cfg = Config { data_dir: data.0.clone(), ..Config::default() };
        assert_eq!(fsck(&cfg, false).unwrap(), 0);
        let raw = data.0.join("raw");
        let file = raw.join(store::chunk_name(hour));
        let good = std::fs::read(&file).unwrap();
        let (mut cols, mut u) = (Vec::new(), Vec::new());
        assert_eq!(check_chunk(&good, &mut cols, &mut u).unwrap().1, 2);
        let mut flipped = good.clone();
        flipped[good.len() / 2] ^= 0x10;
        assert_eq!(check_chunk(&flipped, &mut cols, &mut u).unwrap_err(), "bad checksum or header");
        std::fs::write(&file, &flipped).unwrap();
        std::fs::write(raw.join(store::chunk_name(hour - 3600)), &good).unwrap();
        assert_eq!(fsck(&cfg, false).unwrap(), 2, "a damaged file and one at the wrong name");
    }

    /// BLD-5: a raw chunk is checked by its own interval. ST-9: --repair
    /// moves a damaged file aside and rebuilds rollups from finer data.
    #[cfg(feature = "storage")]
    #[test]
    fn fsck_repairs_rollups_from_the_finer_tiers() {
        use crate::db::Db;
        use crate::store::TmpDir;
        let data = TmpDir::new("fsckfix");
        let hour = (sys::now() / 3600 - 30) * 3600;
        // Second half of `hour` (30 min = 2 full 15m rollups + 30 full 1m rollups)
        // plus one sample at `hour + 3600` to seal the raw hour and its rollups.
        let start = hour + 1800;
        let stop = hour + 3600;
        let mut reg = Registry::new();
        let mut db = Db::new(&data.0, store::Tiers::default()).unwrap();
        db.quiet = true;
        db.recover(&mut reg, start).unwrap();
        reg.add("cpu", 10);
        for t in start..=stop {
            db.append(&mut reg, t, &[t % 1000]).unwrap();
        }
        db.close();
        let mut cfg = Config { data_dir: data.0.clone(), ..Config::default() };
        cfg.tiers.raw.interval = 2;
        assert_eq!(fsck(&cfg, false).unwrap(), 0, "sampled at 1 s, configured at 2");
        let totals = |t: store::Tier| {
            let mut q = store::QueryResult::new(&["cpu"], start, stop, 900, t.name);
            store::query_files(&data.0, &t, &mut q);
            q.series[0].aggs.iter().map(|a| (a.n, a.min, a.max, a.avg().map(f64::round))).collect::<Vec<_>>()
        };
        let want = totals(cfg.tiers.m15);
        for t in cfg.tiers.rollups() {
            for s in store::list_chunks(&data.0.join(t.name)) {
                std::fs::write(data.0.join(t.name).join(store::chunk_name(s)), b"broken").unwrap();
            }
        }
        assert!(fsck(&cfg, false).unwrap() >= 2);
        let lock = crate::daemon::lock_data_dir(&cfg).unwrap();
        assert!(fsck(&cfg, true).is_err(), "not under a running daemon");
        drop(lock);
        assert_eq!(fsck(&cfg, true).unwrap(), 0);
        assert_eq!(fsck(&cfg, false).unwrap(), 0);
        assert_eq!(totals(cfg.tiers.m15), want);
        assert!(totals(cfg.tiers.m1).iter().all(|a| a.0 == 900));
    }

    #[test]
    fn storage_table_shows_use_budgets_and_projection() {
        let day = 86400;
        let raw = budget::Usage { files: 73, bytes: 10 << 20, oldest: 0, per_day: Some(2.0 * 1048576.0), retention: 30 * day, budget: Some(50 << 20) };
        let m1 = budget::Usage { files: 0, bytes: 0, oldest: 0, per_day: None, retention: 730 * day, budget: None };
        let m15 = budget::Usage { files: 4, bytes: 4096, oldest: 0, per_day: Some(1024.0), retention: 3650 * day, budget: None };
        let total =
            budget::Usage { files: 77, bytes: (10 << 20) + 4096, oldest: 0, per_day: Some(2.0 * 1048576.0 + 1024.0), retention: 0, budget: Some(1 << 30) };
        let mut o = String::new();
        let names = ["every 2 s", "every minute", "every 15 min"].map(String::from);
        storage_table(&mut o, &[raw, m1, m15, total], &names, [true, false, true]);
        let lines: Vec<&str> = o.lines().collect();
        assert_eq!(lines[0], "detail         files        size      per day            oldest  goes back");
        assert!(
            lines[1].starts_with("every 2 s         73    10.0 MiB      2.0 MiB ") && lines[1].ends_with("  25 days set"),
            "the 50M budget holds 25 of its 30 days: {}",
            lines[1]
        );
        assert!(lines[2].starts_with("every minute       0         0 B            -                 -  2 years auto"), "{}", lines[2]);
        assert_eq!(lines[5], "  raw   10.0 MiB, ~2.0 MiB/day, 30 d → ~60.0 MiB steady; budget 50.0 MiB holds ~25 d");
        assert_eq!(lines[6], "  1m    0 B, 2 y retention (no complete files yet); no budget");
        assert_eq!(lines[7], "  15m   4.0 KiB, ~1.0 KiB/day, 10 y → ~3.6 MiB steady; no budget");
        assert_eq!(lines[8], "  total 10.0 MiB, ~2.0 MiB/day → ~63.6 MiB steady; budget 1.0 GiB, fits");
    }

    /// COR-082: chunk_stats must handle 5-column rollup chunks without panicking.
    #[test]
    fn chunk_stats_handles_five_column_rollup() {
        let dir = store::TmpDir::new("cstats");
        let mut s = codec::Scratch::new();
        let mut w = store::ChunkWriter::new(store::Kind::Rollup, 1_700_000_000, 60, 4);
        let c = [60i64, 60, MISSING, 60];
        let v = [100i64, 200, MISSING, 150];
        w.add_series(&mut s, "cpu", 10, &[&c, &v, &v, &v, &c]).unwrap();
        let p = dir.0.join("rollup.vch");
        std::fs::write(&p, w.finish()).unwrap();
        chunk_stats(&[p.to_str().unwrap().to_string()]).unwrap();
    }

    #[test]
    fn bench_sample_burst_and_sleep_hint() {
        let parse = |s: &str| crate::parse_args(&s.split_whitespace().map(str::to_string).collect::<Vec<_>>()).unwrap();
        assert_eq!(bench_sample_params(&parse("bench-sample")), (20, 100));
        assert_eq!(bench_sample_params(&parse("bench-sample -n 50 --burst")), (50, 0));
        assert_eq!(bench_sample_params(&parse("bench-sample -n 50 --sleep-ms 0")), (50, 0));
        assert_eq!(bench_sample_params(&parse("bench-sample -n 10 --sleep-ms 500")), (10, 500));

        assert_eq!(bench_sleep_hint(20, 100), None);
        assert_eq!(bench_sleep_hint(49, 100), None);
        assert_eq!(bench_sleep_hint(50, 0), None);
        let h = bench_sleep_hint(50, 100).unwrap();
        assert!(h.contains("~5s") && h.contains("--burst") && h.contains("--sleep-ms 0"), "{h}");
        let h2 = bench_sleep_hint(1000, 100).unwrap();
        assert!(h2.contains("~100s"), "{h2}");
    }

    #[test]
    fn chunk_stats_single_multi_directory_and_corrupt() {
        let dir = store::TmpDir::new("cstats-batch");
        let raw_dir = dir.0.join("raw");
        let m1_dir = dir.0.join("1m");
        std::fs::create_dir_all(&raw_dir).unwrap();
        std::fs::create_dir_all(&m1_dir).unwrap();

        let mut s = codec::Scratch::new();
        let mut wr1 = store::ChunkWriter::new(store::Kind::Raw, 1_700_000_000, 1, 4);
        wr1.add_series(&mut s, "cpu", 10, &[&[10, 20, 30, 40]]).unwrap();
        wr1.add_series(&mut s, "mem", 10, &[&[50, 50, 50, 50]]).unwrap();
        let p_raw1 = raw_dir.join("1700000000.vch");
        std::fs::write(&p_raw1, wr1.finish()).unwrap();

        let mut wr2 = store::ChunkWriter::new(store::Kind::Raw, 1_700_003_600, 1, 4);
        wr2.add_series(&mut s, "cpu", 10, &[&[15, 25, 35, 45]]).unwrap();
        let p_raw2 = raw_dir.join("1700003600.vch");
        std::fs::write(&p_raw2, wr2.finish()).unwrap();

        let mut wm1 = store::ChunkWriter::new(store::Kind::Rollup, 1_700_000_000, 60, 4);
        let c = [60i64, 60, MISSING, 60];
        let v = [100i64, 200, MISSING, 150];
        wm1.add_series(&mut s, "cpu", 10, &[&c, &v, &v, &v, &c]).unwrap();
        let p_m1 = m1_dir.join("1700000000.vch");
        std::fs::write(&p_m1, wm1.finish()).unwrap();

        // Non-.vch files in data dir are ignored when scanning directories.
        std::fs::write(dir.0.join("wal"), b"not-a-chunk").unwrap();
        std::fs::write(raw_dir.join("1699996400.vch.bad"), b"moved-aside").unwrap();

        // Single-file output stays 100% backwards-compatible.
        let (single, errs) = chunk_stats_report(&[p_raw1.as_path()]).unwrap();
        assert_eq!(errs, 0);
        assert!(
            single.contains("cpu") && single.contains("mem") && single.contains("present") && single.contains("changes") && single.contains("mode "),
            "{single}"
        );
        assert!(single.lines().last().unwrap().starts_with("total "), "{single}");

        // Multiple explicit files produce per-file summary + aggregate totals.
        let (multi, errs) = chunk_stats_report(&[p_raw1.as_path(), p_m1.as_path()]).unwrap();
        assert_eq!(errs, 0);
        assert!(multi.contains("raw") && multi.contains("rollup"), "{multi}");
        let last = multi.lines().last().unwrap();
        assert!(last.starts_with("total 2 files (2 ok, 0 errors), 3 entries,"), "{multi}");

        // Recursive directory scan over data dir finds raw/ and 1m/ sorted by path and ignores wal / .vch.bad.
        let (dir_out, errs) = chunk_stats_report(&[dir.0.as_path()]).unwrap();
        assert_eq!(errs, 0);
        let dir_lines: Vec<&str> = dir_out.lines().collect();
        assert_eq!(dir_lines.len(), 4, "{dir_out}");
        assert!(dir_lines[0].contains("1m") && dir_lines[1].contains("1700000000.vch") && dir_lines[2].contains("1700003600.vch"), "{dir_out}");
        assert!(dir_lines[3].starts_with("total 3 files (3 ok, 0 errors), 4 entries,"), "{dir_out}");

        // Empty directory reports 0 files cleanly.
        let empty = store::TmpDir::new("cstats-empty");
        std::fs::create_dir_all(&empty.0).unwrap();
        let (empty_out, errs) = chunk_stats_report(&[empty.0.as_path()]).unwrap();
        assert_eq!(errs, 0);
        assert!(empty_out.starts_with("total 0 files (0 ok, 0 errors), 0 entries,"), "{empty_out}");

        // Corrupt chunk inside directory is reported, remaining files still inspected, and chunk_stats fails.
        let p_bad = raw_dir.join("1700007200.vch");
        std::fs::write(&p_bad, b"corrupt-chunk-bytes").unwrap();
        let (bad_out, errs) = chunk_stats_report(&[dir.0.as_path()]).unwrap();
        assert_eq!(errs, 1);
        assert!(bad_out.contains("ERROR") && bad_out.contains("1700007200.vch"), "{bad_out}");
        assert!(bad_out.lines().last().unwrap().starts_with("total 4 files (3 ok, 1 error), 4 entries,"), "{bad_out}");
        assert!(chunk_stats(&[dir.0.to_str().unwrap().to_string()]).is_err());

        // Single missing path returns an error directly.
        let missing = dir.0.join("missing.vch");
        assert!(chunk_stats_report(&[missing.as_path()]).is_err());
    }

    /// `InUse::of` trusts daemon `INFO` `store.*` lines directly without
    /// scanning the data directory, and recovers `oldest` from directory
    /// listings when talking to an older daemon that omits the 6th field.
    #[test]
    fn in_use_reads_daemon_info_without_scanning_disk() {
        let dir = store::TmpDir::new("inuse-info");
        let raw_dir = dir.0.join("raw");
        sys::mkdirp(&raw_dir).unwrap();
        let oldest_disk: i64 = 1_796_500_800;
        std::fs::write(raw_dir.join(store::chunk_name(oldest_disk)), b"x").unwrap();
        let cfg = Config { data_dir: dir.0.clone(), ..Config::default() };
        let now = 1_796_601_600;
        // 6-field info: uses daemon's exact bytes/files/oldest (not disk's 1-byte file!)
        let info6 = "host=h\ninterval=2\nstore.raw=999999,12345,2592000,10485760,42,1796510000\nstore.1m=0,,63072000,,0\nstore.15m=4096,500,315360000,,3,1796000000\nstore.total=1004095,12845,,268435456,45\nstore.limit=auto\n";
        let u = InUse::of(&cfg, now, Some(info6));
        assert!(u.auto);
        assert_eq!(u.every, 2.0);
        assert_eq!((u.usage[0].files, u.usage[0].bytes, u.usage[0].oldest, u.usage[0].per_day), (42, 999_999, 1_796_510_000, Some(12345.0)));
        assert_eq!((u.usage[1].files, u.usage[1].oldest), (0, 0));
        assert_eq!((u.usage[2].files, u.usage[2].oldest), (3, 1_796_000_000));
        assert_eq!((u.usage[3].files, u.usage[3].bytes, u.usage[3].budget), (45, 1_004_095, Some(268_435_456)));

        // Legacy 5-field info (older daemon): keeps daemon bytes/files, recovers oldest via list_chunks.
        let info5 = "host=h\nstore.raw=999999,12345,2592000,10485760,42\nstore.1m=0,,63072000,,0\nstore.15m=0,,315360000,,0\nstore.total=999999,12345,,268435456,42\nstore.limit=set\n";
        let u5 = InUse::of(&cfg, now, Some(info5));
        assert!(!u5.auto);
        assert_eq!((u5.usage[0].files, u5.usage[0].bytes, u5.usage[0].oldest), (42, 999_999, oldest_disk));
    }

    /// Parallel `fsck` produces byte-for-byte identical deterministic output to
    /// sequential `fsck` across mixed sound, corrupted, truncated, and
    /// misnamed chunks, and parallel `--repair` rebuilds multiple rollup days.
    #[cfg(feature = "storage")]
    #[test]
    fn parallel_fsck_is_deterministic_and_repairs_multiple_rollups() {
        let data = store::TmpDir::new("fsck-par");
        let raw_dir = data.0.join("raw");
        let m1_dir = data.0.join("1m");
        sys::mkdirp(&raw_dir).unwrap();
        sys::mkdirp(&m1_dir).unwrap();
        let base_day: i64 = 1_796_601_600;
        let mut sc = codec::Scratch::new();
        let vals = vec![42i64; 3600];
        // Write 12 raw chunks across 3 days (4 per day) + 3 damaged chunks.
        for d in 0..3i64 {
            for h in 0..4i64 {
                let s = base_day + d * 86400 + h * 3600;
                let mut w = store::ChunkWriter::new(store::Kind::Raw, s, 1, 3600);
                w.add_series(&mut sc, "cpu", 10, &[&vals]).unwrap();
                std::fs::write(raw_dir.join(store::chunk_name(s)), w.finish()).unwrap();
            }
            // Broken 1m chunks for all 3 days
            std::fs::write(m1_dir.join(store::chunk_name(base_day + d * 86400)), b"corrupt-rollup").unwrap();
        }
        // Corrupt raw chunk #2 (bad CRC), truncate #5, wrong start on #9
        let c2 = raw_dir.join(store::chunk_name(base_day + 2 * 3600));
        let mut bytes2 = std::fs::read(&c2).unwrap();
        bytes2[30] ^= 0xFF;
        std::fs::write(&c2, &bytes2).unwrap();
        let c5 = raw_dir.join(store::chunk_name(base_day + 86400 + 3600));
        std::fs::write(&c5, b"short").unwrap();
        let good0 = std::fs::read(raw_dir.join(store::chunk_name(base_day))).unwrap();
        std::fs::write(raw_dir.join(store::chunk_name(base_day + 2 * 86400 + 3600)), &good0).unwrap();

        let cfg = Config { data_dir: data.0.clone(), ..Config::default() };
        let (bad1, out1) = fsck_with_threads(&cfg, false, 1).unwrap();
        let (bad4, out4) = fsck_with_threads(&cfg, false, 4).unwrap();
        assert_eq!(bad1, 6);
        assert_eq!(bad4, bad1);
        assert_eq!(out4, out1, "parallel fsck output must match sequential output byte-for-byte");

        // Repair with 4 threads: moves damaged raw + 1m aside and rebuilds all 3 1m days in parallel.
        let (bad_rep, out_rep) = fsck_with_threads(&cfg, true, 4).unwrap();
        assert_eq!(bad_rep, 0, "{out_rep}");
        assert_eq!(store::list_chunks(&m1_dir).len(), 3);
        let (bad_after, _) = fsck_with_threads(&cfg, false, 4).unwrap();
        assert_eq!(bad_after, 0);
    }
}

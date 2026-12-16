//! `bedside status`, `bedside fsck` and development commands
//! (chunk-stats, bench-sample).
use crate::Args;
use crate::budget;
use crate::codec::{self, MISSING};
use crate::collect::Collector;
use crate::config::Config;
use crate::proto::{self, resp};
use crate::series::{Registry, Sample};
use crate::store::{self, ChunkReader};
use crate::{elog, sys};
use std::fmt::Write as _;
use std::io::{self, Write};

fn print(s: &str) -> io::Result<()> {
    let mut o = io::stdout().lock();
    match o.write_all(s.as_bytes()).and_then(|_| o.flush()) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

pub fn status(cfg: &Config) -> io::Result<()> {
    let mut o = String::new();
    let now = sys::now();
    let mut daemon_info = None;
    match crate::proto::open(&cfg.socket) {
        Ok(mut cn) => {
            let mut b = Vec::new();
            proto::empty_frame(&mut b, proto::req::INFO);
            let info = cn.request(&b, resp::INFO, crate::proto::ms(3000)).unwrap_or_default();
            let _ = writeln!(o, "daemon     running ({})", cfg.socket);
            let info = String::from_utf8_lossy(&info).into_owned();
            // store.* is the table below; storage_cfg is for clients
            for line in info.split('\n').filter(|l| !l.is_empty() && !l.starts_with("store.") && !l.starts_with("storage_cfg=")) {
                let _ = writeln!(o, "  {line}");
            }
            daemon_info = Some(info);
        }
        Err(e) if crate::proto::is_version_error(&e) => {
            let _ = writeln!(o, "daemon     running ({}), but {e}", cfg.socket);
        }
        Err(_) => {
            let _ = writeln!(o, "daemon     not running (no answer on {})", cfg.socket);
        }
    }
    let _ = writeln!(o, "data       {}", cfg.data_dir.display());
    if let Some(w) = sys::file_size(cfg.data_dir.join("wal")) {
        let _ = writeln!(o, "wal        {}", crate::textfmt::human_bytes(w as f64));
    }
    match storage_note(daemon_info.as_deref()) {
        Some(note) => {
            let _ = writeln!(o, "storage    {note}");
        }
        None => storage(&mut o, cfg, now, daemon_info.as_deref()),
    }
    #[cfg(feature = "collector")]
    if cfg.collector.on() {
        collector(&mut o, cfg, now);
    }
    print(&o)
}

/// The collector's copies: per host, when it was last pulled, its files
/// and size, how far its history goes, and the last error.
#[cfg(feature = "collector")]
fn collector(o: &mut String, cfg: &Config, now: i64) {
    use crate::collector::{self, copy};
    let c = &cfg.collector;
    let opts = collector::Opts::from_config(cfg);
    let use_ = collector::usage(&opts.dir);
    let total: u64 = use_.iter().map(|u| u.2).sum();
    let budget = c.budget.map_or("no budget".to_string(), |b| format!("budget {}", budget::fmt_size(b)));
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
    let mut names: Vec<String> = opts.targets.iter().map(|t| copy::dir_name(&t.name)).collect();
    for u in &use_ {
        if !names.contains(&u.0) {
            names.push(u.0.clone());
        }
    }
    for n in names {
        let (files, bytes, st) = use_.iter().find(|u| u.0 == n).map_or((0, 0, collector::State::default()), |u| (u.1, u.2, u.3.clone()));
        let configured = opts.targets.iter().any(|t| copy::dir_name(&t.name) == n);
        let until = st.next.iter().copied().max().unwrap_or(0);
        let note = if !configured {
            "not configured (kept until retention or the budget removes it)".to_string()
        } else if st.tried == 0 {
            "not pulled yet".to_string()
        } else {
            st.err.clone()
        };
        let _ = writeln!(
            o,
            "  {:<16} {:>10} {:>6} {:>10} {:>17}  {note}",
            n,
            if st.ok > 0 { format!("{} ago", crate::textfmt::span(now - st.ok)) } else { "never".into() },
            files,
            crate::textfmt::human_bytes(bytes as f64),
            if until > 0 { sys::fmt_local(until) } else { "-".into() }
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
    let mut cn = crate::proto::open(&cfg.socket).map_err(|e| {
        if crate::proto::is_version_error(&e) {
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
    let opened = crate::proto::open(&cfg.socket);
    // a daemon of another version runs there: neither ask it nor write
    // its config file behind its back
    if let Err(e) = &opened
        && crate::proto::is_version_error(e)
    {
        return Err(io::Error::new(e.kind(), format!("{}: {e}", cfg.socket)));
    }
    if let Ok(mut cn) = opened {
        let mut b = Vec::new();
        proto::empty_frame(&mut b, proto::req::INFO);
        let info = cn.request(&b, resp::INFO, crate::proto::ms(3000)).unwrap_or_default();
        let serves = proto::info::Info::parse(&info).serves_storage_cfg();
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
        edge = c.set_limit(&input, t);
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
    let _ = writeln!(o, "{:<13} {:>10} {:>11} {:>24} {:>21}  {:<6}now", "detail", "used", "per day", "goes back", "uses", "");
    let status = |r: &sp::Row| if r.set { "set" } else { "auto" };
    for c in 0..3 {
        let (r, was) = (&p.rows[c], &old.rows[c]);
        let pd = format!("{}{}", if r.estimated { "~" } else { "" }, h(r.rate));
        let arrow = |a: String, b: String| if a == b { b } else { format!("{a} → {b}") };
        let back = arrow(sp::goes_back_text(was.days), sp::goes_back_text(r.days));
        let uses = arrow(sp::uses_text(was.proj), sp::uses_text(r.proj));
        let st = arrow(status(was).into(), status(r).into());
        let gone = del.map(|d| sp::deleted_line(&d[c], input.now)).unwrap_or_default();
        let line = format!("{:<13} {:>10} {:>11} {back:>24} {uses:>21}  {st:<6}{gone}", names[c], h(input.usage[c].bytes as f64), pd);
        let _ = writeln!(o, "{}", line.trim_end());
    }
    if let Some(m) = p.below_minimum().or_else(|| p.over_limit()) {
        let _ = writeln!(o, "{m}");
    }
    o.push_str("the open hour (the WAL) is outside the limit\n");
    o
}

/// The total, disk use per category (tiers), the budgets, and
/// the steady size each retention leads to at the recent growth (stat
/// only). The settings are those in use: the daemon's when it reports
/// them (`store.*`), else the config's as the daemon would plan them.
fn storage(o: &mut String, cfg: &Config, now: i64, daemon_info: Option<&str>) {
    let (_, r) = crate::storageplan::resolve(&cfg.data_dir, &cfg.config_path, &crate::config::Storage::of(cfg), cfg.storage_auto, now);
    let mut st = r.st;
    let get = |k: &str| daemon_info?.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix('='));
    let mut auto = r.auto;
    for (i, name) in budget::NAMES.iter().chain(&["total"]).enumerate() {
        let Some(u) = get(&format!("store.{name}")).and_then(budget::parse_info) else { continue };
        if i == 3 {
            st.budgets.total = u.budget;
        } else {
            st.retention[i] = u.retention;
            st.budgets.cat[i] = u.budget;
        }
    }
    if let Some(l) = get("store.limit") {
        auto.total = l == "auto";
    }
    let limit = match st.budgets.total {
        Some(t) if auto.total => {
            format!("{} ★auto for all history (what this machine's disk and growth suggest, at most 256M; a limit, not reserved)", budget::fmt_size(t))
        }
        Some(t) => format!("{} for all history ([budget] total; a limit, not reserved)", budget::fmt_size(t)),
        None => "no limit ([budget] total = \"off\")".to_string(),
    };
    let _ = writeln!(o, "disk limit {limit}");
    let mut tiers = cfg.tiers;
    for (t, ret) in [&mut tiers.raw, &mut tiers.m1, &mut tiers.m15].into_iter().zip(st.retention) {
        t.retention = ret;
    }
    let u = budget::usage(&cfg.data_dir, &tiers, &st.budgets, now);
    // whose each row is, in the storage page's words
    let set: [bool; 3] = crate::storageplan::Choice::configured(&st, auto).set;
    // the stored spacing: a sub-second sampling period stores one a second
    let every =
        get("interval").and_then(|v| v.trim().parse::<f64>().ok()).filter(|&v| v > 0.0).map_or_else(|| crate::storageplan::raw_every(cfg), |v| v.max(1.0));
    let names = crate::storageplan::names_every(every);
    storage_table(o, &u, &names, &set);
}

fn storage_table(o: &mut String, u: &[budget::Usage; 4], names: &[String; 3], set: &[bool; 3]) {
    let _ = writeln!(o, "{:<13} {:>6} {:>11} {:>12} {:>17}  goes back", "detail", "files", "size", "per day", "oldest");
    for (i, x) in u[..3].iter().enumerate() {
        let _ = writeln!(
            o,
            "{:<13} {:>6} {:>11} {:>12} {:>17}  {} {}",
            names[i],
            x.files,
            crate::textfmt::human_bytes(x.bytes as f64),
            x.per_day.map_or("-".into(), crate::textfmt::human_bytes),
            if x.files > 0 { sys::fmt_local(x.oldest) } else { "-".into() },
            // as the storage page says it: the retention, or less when the
            // budget holds less
            crate::storageplan::goes_back_text(match (x.budget, x.per_day) {
                (Some(b), Some(d)) if d > 0.0 => (b as f64 / d).min(x.retention as f64 / 86400.0),
                _ => x.retention as f64 / 86400.0,
            }),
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
    let (mut cols, mut u) = (Vec::new(), Vec::new());
    // raw first: rollups are rebuilt from sound files only
    for t in cfg.tiers.all() {
        let dir = store::tier_dir(&cfg.data_dir, t.name);
        let starts = store::list_chunks(&dir);
        let (mut series, mut tier_bad) = (0, 0);
        let mut problems = String::new();
        for &s in &starts {
            let mut readable = true;
            let problem = match store::read_chunk(&dir, s) {
                Err(e) => {
                    readable = false;
                    Some(format!("cannot be read: {e}"))
                }
                Ok(data) => match check_chunk(&data, &mut cols, &mut u) {
                    Err(why) => Some(why),
                    Ok((h, _)) if h.start != s => Some(format!("its header says it starts at {}", h.start)),
                    Ok((h, _)) if (h.kind == store::Kind::Raw) != (t.name == "raw") => Some("it belongs to another tier".to_string()),
                    Ok((h, _)) if h.slots.checked_mul(h.interval) != Some(t.chunk_secs) || (t.name != "raw" && h.interval != t.interval) => {
                        Some(format!("its header has {} slots of {}s, not a {} file's", h.slots, h.interval, t.name))
                    }
                    Ok((_, n)) => {
                        series += n;
                        None
                    }
                },
            };
            if let Some(why) = problem {
                let file = dir.join(store::chunk_name(s));
                let _ = writeln!(problems, "  {}: {why}", file.display());
                if repair && readable {
                    std::fs::rename(&file, dir.join(format!("{s}.vch.bad")))?;
                    fixed += 1;
                } else {
                    tier_bad += 1;
                }
            }
        }
        let mut aside: Vec<i64> = sys::list_dir(&dir).iter().filter_map(|n| store::parse_chunk_name(n.strip_suffix(".bad")?)).collect();
        aside.sort_unstable();
        for s in aside {
            let what = match t.name {
                "raw" => "moved aside",
                _ if !repair => "moved aside (--repair rebuilds it)",
                _ if store::rebuild_rollup(&mut codec::Scratch::new(), &cfg.data_dir, &cfg.tiers, &t, s)? => {
                    fixed += 1;
                    "moved aside; rebuilt from the finer tiers as far as they go back"
                }
                _ => "moved aside; no finer data to rebuild it from",
            };
            let _ = writeln!(problems, "  {}.bad: {what}", dir.join(store::chunk_name(s)).display());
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
    print(&o)?;
    Ok(bad)
}

/// Development: per-series encoded size of one chunk file.
pub fn chunk_stats(path: &str) -> io::Result<()> {
    let data = sys::read_file(path, 256 << 20)?;
    let mut cr = ChunkReader::open(&data)?;
    let slots = cr.slots as usize;
    let mut col = vec![0i64; slots * 4];
    let mut u = Vec::new();
    let mut total = 0;
    let mut o = String::new();
    while let Some(e) = cr.next_entry()? {
        store::decode_entry(&e, &mut col, slots, &mut u)?;
        let first = &col[..slots];
        let present = first.iter().filter(|&&v| v != MISSING).count();
        let mut runs = 0;
        let mut prev = MISSING;
        for &v in first {
            if v != prev {
                runs += 1;
            }
            prev = v;
        }
        // mode byte of the first column, after its presence runs (see
        // "Column encoding" in FORMAT.md)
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
            present,
            runs,
            (e.body.len() * 8) as f64 / present.max(1) as f64
        );
        total += e.body.len();
    }
    let _ = writeln!(o, "total {total} B of {} (header+names {})", data.len(), data.len() - total);
    print(&o)
}

// timeval field types differ between Linux and macOS
#[allow(clippy::unnecessary_cast)]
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

/// Development: per-sample collection cost (`bench-sample [-n N] [--sleep-ms MS]`).
pub fn bench_sample(args: &Args) -> io::Result<()> {
    let n = arg_num(args, "-n", 20).max(1);
    let pause = arg_num(args, "--sleep-ms", 100);
    let mut reg = Registry::new();
    let mut col = Collector::new(&mut reg)?;
    let mut s = Sample::new();
    s.reset(reg.count(), sys::now());
    col.sample(&mut reg, &mut s);
    col.set_profile(true);
    let t0 = sys::mono_ns();
    let r0 = rusage_us();
    for _ in 0..n {
        std::thread::sleep(std::time::Duration::from_millis(pause));
        s.reset(reg.count(), sys::now());
        col.sample(&mut reg, &mut s);
    }
    let el = (sys::mono_ns() - t0).saturating_sub(n * pause * 1_000_000);
    let cpu = rusage_us() - r0;
    let mut o = format!("{} series, {n} samples, avg {} us/sample wall, {} us/sample CPU\n", reg.count(), el / n / 1000, cpu / n as i64);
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
        let mut reg = Registry::new();
        let mut db = Db::new(&data.0, store::Tiers::default()).unwrap();
        db.quiet = true;
        db.recover(&mut reg, hour).unwrap();
        reg.add("cpu", 10);
        for t in hour..hour + 3 * 3600 + 1 {
            db.append(&mut reg, t, &[t % 1000]).unwrap();
        }
        db.close();
        let mut cfg = Config { data_dir: data.0.clone(), ..Config::default() };
        cfg.tiers.raw.interval = 2;
        assert_eq!(fsck(&cfg, false).unwrap(), 0, "sampled at 1 s, configured at 2");
        let totals = |t: store::Tier| {
            let mut q = store::QueryResult::new(&["cpu"], hour, hour + 3 * 3600, 900, t.name);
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
        storage_table(&mut o, &[raw, m1, m15, total], &names, &[true, false, true]);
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
}

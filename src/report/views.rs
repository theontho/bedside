use super::*;

// ---------------------------------------------------------------- ports

/// Err, in words, for a daemon from before there were marks.
pub(super) fn knows_marks(info: &str) -> io::Result<()> {
    if proto::info::Info::parse(info.as_bytes()).has_cap(proto::info::CAP_MARKS) {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::Unsupported, "the daemon is older than marks: update it, or restart it if it is updated"))
}

/// Err, in words, for a daemon from before there was top-process history.
pub(super) fn knows_top_procs(info: &str) -> io::Result<()> {
    if proto::info::Info::parse(info.as_bytes()).serves_top_procs() {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::Unsupported, "the daemon does not serve recorded top processes (check [top_procs] or update it)"))
}

/// `bedside mark TEXT`: a note on now, kept by the local daemon (`w`).
pub fn add_mark(cfg: &Config, text: Option<&str>) -> io::Result<()> {
    let text = proto::marks::clean_text(text.unwrap_or(""));
    if text.is_empty() {
        return Err(bad_args("mark: say what to note (bedside mark \"new kernel\")".into()));
    }
    let no_daemon = || {
        elog!("no daemon at {}: it keeps the marks", cfg.socket);
        io::Error::new(io::ErrorKind::InvalidInput, "NoDaemon")
    };
    #[cfg(windows)]
    let mut src = match proto::open_exact(&cfg.socket) {
        Ok(cn) => Source::from_daemon(cfg, (&cfg.socket, ""), cn)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(no_daemon()),
        Err(e) => return Err(io::Error::new(e.kind(), format!("cannot add mark on {}: {e}", cfg.socket))),
    };
    #[cfg(unix)]
    let mut src = Source::open_unlisted(cfg, None)?;
    let cn = src.conn.as_mut().ok_or_else(no_daemon)?;
    knows_marks(&src.info)?;
    let mut b = Vec::new();
    proto::marks::add_frame(&mut b, &text);
    cn.send(&b)?;
    let got = proto::marks::parse(&cn.await_frame(resp::MARKS, proto::ms(5000))?)?;
    write_out(&marks_text(&got.marks, &src.zone()))
}

/// `bedside marks`: the marks of a time range, from the daemon (`m`) or,
/// when none runs here, from its file.
pub fn marks(cfg: &Config, host: Option<&str>, since: Option<&str>, until: Option<&str>, as_json: bool) -> io::Result<()> {
    let mut src = Source::open_unlisted(cfg, host)?;
    let zone = src.zone();
    let (start, mut end) = range_in(since, "7d", until, &zone)?;
    if until.is_none() {
        // one made this second, or by a clock a little ahead
        end = end.saturating_add(60);
    }
    let list = if let Some(cn) = &mut src.conn {
        knows_marks(&src.info)?;
        let mut b = Vec::new();
        proto::marks::request_frame(&mut b, start, end);
        cn.send(&b)?;
        proto::marks::parse(&cn.await_frame(resp::MARKS, proto::ms(5000))?)?.marks
    } else {
        src.files_readable()?;
        match crate::marks::read(&src.root.join(crate::marks::FILE)) {
            Ok((l, _)) => l.into_iter().filter(|m| m.overlaps(start, end)).collect(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        }
    };
    write_out(&if as_json { marks_json(&src.label, &list) } else { marks_text(&list, &zone) })
}

pub(super) fn marks_text(list: &[proto::marks::Mark], z: &Zone) -> String {
    let mut o = String::new();
    for m in list {
        let span = m.end.map_or(String::new(), |e| format!("until {} ", fmt_in(z, e)));
        let _ = writeln!(o, "{}", format!("{}  {:<8} {span}{}", fmt_in(z, m.t), m.kind.name(), m.text).trim_end());
    }
    o
}

pub(super) fn marks_json(host: &str, list: &[proto::marks::Mark]) -> String {
    let mut o = String::from("{\"host\":");
    json::write_str(&mut o, host);
    o.push_str(",\"marks\":[");
    for (i, m) in list.iter().enumerate() {
        let end = m.end.map_or_else(|| "null".to_string(), |e| e.to_string());
        let _ = write!(o, "{}{{\"t\":{},\"end\":{end},\"kind\":", if i > 0 { "," } else { "" }, m.t);
        json::write_str(&mut o, m.kind.name());
        o.push_str(",\"text\":");
        json::write_str(&mut o, &m.text);
        o.push('}');
    }
    o.push_str("]}\n");
    o
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TopSort {
    Cpu,
    Mem,
    Disk,
    Gpu,
}

impl TopSort {
    pub(super) fn parse(s: Option<&str>) -> io::Result<Self> {
        match s.unwrap_or("cpu") {
            "cpu" => Ok(Self::Cpu),
            "mem" => Ok(Self::Mem),
            "disk" => Ok(Self::Disk),
            "gpu" => Ok(Self::Gpu),
            other => Err(bad_args(format!("bad --sort '{other}' (use cpu, mem, disk, or gpu)"))),
        }
    }

    pub(super) fn val(self, p: &proto::top_procs::TopProc) -> f64 {
        match self {
            Self::Cpu => f64::from(p.cpu.unwrap_or(0.0)),
            Self::Mem => p.mem.unwrap_or(0) as f64,
            Self::Disk => p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0)) as f64,
            Self::Gpu => f64::from(p.gpu.unwrap_or(0.0)) * 1e6 + p.gpu_mem.unwrap_or(0) as f64,
        }
    }
}

/// Parse `--at T`: full date/time/duration via [`parse_time_in`], or time of
/// day (`03:00` / `3:00`, resolved to the most recent occurrence at or before `now` in `z`).
pub(crate) fn parse_at_in(s: &str, now: i64, z: &Zone) -> Option<i64> {
    let s = s.trim();
    if let Some(t) = parse_time_in(s, now, z) {
        return Some(t);
    }
    if (4..=5).contains(&s.len()) && s.contains(':') {
        let today = z.civil(now);
        let t = z.parse_local(&format!("{:04}-{:02}-{:02} {s:0>5}", today.year, today.mon, today.mday))?;
        return Some(if t > now {
            let prev = z.civil(z.day_start_add(now, -1));
            z.parse_local(&format!("{:04}-{:02}-{:02} {s:0>5}", prev.year, prev.mon, prev.mday))?
        } else {
            t
        });
    }
    None
}

pub(super) fn fetch_top_procs<'a>(
    cfg: &'a Config,
    host: Option<&'a str>,
    start: i64,
    end: i64,
) -> io::Result<(Source<'a>, Vec<proto::top_procs::TopSnapshot>)> {
    let mut src = Source::open_unlisted(cfg, host)?;
    let snaps = if let Some(cn) = &mut src.conn {
        knows_top_procs(&src.info)?;
        let mut b = Vec::with_capacity(21);
        proto::top_procs::request_frame(&mut b, start, end);
        cn.send(&b)?;
        proto::top_procs::parse(&cn.await_frame(resp::TOP_PROCS, proto::ms(10_000))?)?.snapshots
    } else {
        src.files_readable()?;
        crate::top_procs::query_dir(&src.root.join(crate::top_procs::DIR), start, end)?
    };
    Ok((src, snaps))
}

pub(super) fn fmt_opt_pct(v: Option<f32>) -> String {
    v.map_or_else(|| "-".to_string(), |x| format!("{x:.1}%"))
}

pub(super) fn fmt_opt_mib(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "-".to_string(), |b| format!("{}M", b.saturating_add(524_288) >> 20))
}

pub(super) fn fmt_opt_disk_kib(rd: Option<u64>, wr: Option<u64>) -> String {
    match (rd, wr) {
        (None, None) => "-".to_string(),
        _ => format!("{}K", rd.unwrap_or(0).saturating_add(wr.unwrap_or(0)).saturating_add(512) >> 10),
    }
}

pub(super) fn fmt_opt_gpu(gpu: Option<f32>, vram: Option<u64>) -> String {
    match (gpu, vram) {
        (None, None) => "-".to_string(),
        (Some(g), None) => format!("{g:.1}%"),
        (None, Some(v)) => fmt_opt_mib(Some(v)),
        (Some(g), Some(v)) => format!("{g:.1}%/{}M", v.saturating_add(524_288) >> 20),
    }
}

pub(super) fn format_top_at(snap: &proto::top_procs::TopSnapshot, sort: TopSort, limit: usize, z: &Zone) -> String {
    let mut rows = snap.procs.clone();
    rows.sort_by(|a, b| sort.val(b).total_cmp(&sort.val(a)));
    rows.truncate(limit.max(1));

    let mut out = String::new();
    let _ = writeln!(out, "snapshot at {} (nearest recorded sample)\n", fmt_in(z, snap.t));
    let _ = writeln!(out, "{:<8} {:<12} {:<20} {:>7} {:>8} {:>9} {:>12}", "PID", "USER", "NAME", "CPU", "MEM", "DISK/s", "GPU/VRAM");
    for p in &rows {
        let user = if p.user.is_empty() { "-" } else { &p.user };
        let name = if p.name.is_empty() { "-" } else { &p.name };
        let _ = writeln!(
            out,
            "{:<8} {:<12} {:<20} {:>7} {:>8} {:>9} {:>12}",
            p.pid,
            sys::str_prefix(user, 12),
            sys::str_prefix(name, 20),
            fmt_opt_pct(p.cpu),
            fmt_opt_mib(p.mem),
            fmt_opt_disk_kib(p.rd, p.wr),
            fmt_opt_gpu(p.gpu, p.gpu_mem)
        );
    }
    out
}

pub(super) fn format_top_range(snaps: &[proto::top_procs::TopSnapshot], start: i64, end: i64, sort: TopSort, limit: usize, z: &Zone) -> String {
    struct AggRow {
        user: String,
        name: String,
        seen: usize,
        cpu_sum: f64,
        cpu_n: usize,
        cpu_peak: Option<f32>,
        mem_peak: Option<u64>,
        disk_peak: Option<u64>,
        gpu_peak: Option<f32>,
        vram_peak: Option<u64>,
        peak_score: f64,
        peak_t: i64,
    }
    let mut map: std::collections::HashMap<(String, String), AggRow> = std::collections::HashMap::new();
    for snap in snaps {
        for p in &snap.procs {
            let key = (p.user.clone(), p.name.clone());
            let score = sort.val(p);
            let e = map.entry(key).or_insert_with(|| AggRow {
                user: p.user.clone(),
                name: p.name.clone(),
                seen: 0,
                cpu_sum: 0.0,
                cpu_n: 0,
                cpu_peak: None,
                mem_peak: None,
                disk_peak: None,
                gpu_peak: None,
                vram_peak: None,
                peak_score: -1.0,
                peak_t: snap.t,
            });
            e.seen += 1;
            if let Some(c) = p.cpu {
                e.cpu_sum += f64::from(c);
                e.cpu_n += 1;
                e.cpu_peak = Some(e.cpu_peak.map_or(c, |m| m.max(c)));
            }
            if let Some(m) = p.mem {
                e.mem_peak = Some(e.mem_peak.map_or(m, |cur| cur.max(m)));
            }
            if p.rd.is_some() || p.wr.is_some() {
                let d = p.rd.unwrap_or(0).saturating_add(p.wr.unwrap_or(0));
                e.disk_peak = Some(e.disk_peak.map_or(d, |cur| cur.max(d)));
            }
            if let Some(g) = p.gpu {
                e.gpu_peak = Some(e.gpu_peak.map_or(g, |cur| cur.max(g)));
            }
            if let Some(vm) = p.gpu_mem {
                e.vram_peak = Some(e.vram_peak.map_or(vm, |cur| cur.max(vm)));
            }
            if score > e.peak_score {
                e.peak_score = score;
                e.peak_t = snap.t;
            }
        }
    }
    let mut rows: Vec<AggRow> = map.into_values().collect();
    rows.sort_by(|a, b| b.peak_score.total_cmp(&a.peak_score).then_with(|| b.seen.cmp(&a.seen)));
    rows.truncate(limit.max(1));

    let mut out = String::new();
    let _ = writeln!(out, "{} snapshots from {} to {}\n", snaps.len(), fmt_in(z, start), fmt_in(z, end));
    let _ = writeln!(
        out,
        "{:<12} {:<20} {:>5} {:>8} {:>8} {:>8} {:>9} {:>12} {:<16}",
        "USER", "NAME", "SEEN", "AVG CPU", "PEAK CPU", "PEAK MEM", "PEAK DISK", "PEAK GPU", "PEAK AT"
    );
    for r in &rows {
        let user = if r.user.is_empty() { "-" } else { &r.user };
        let name = if r.name.is_empty() { "-" } else { &r.name };
        let avg_cpu = (r.cpu_n > 0).then(|| (r.cpu_sum / r.cpu_n as f64) as f32);
        let _ = writeln!(
            out,
            "{:<12} {:<20} {:>5} {:>8} {:>8} {:>8} {:>9} {:>12} {:<16}",
            sys::str_prefix(user, 12),
            sys::str_prefix(name, 20),
            r.seen,
            fmt_opt_pct(avg_cpu),
            fmt_opt_pct(r.cpu_peak),
            fmt_opt_mib(r.mem_peak),
            r.disk_peak.map_or_else(|| "-".to_string(), |b| format!("{}K", b.saturating_add(512) >> 10)),
            fmt_opt_gpu(r.gpu_peak, r.vram_peak),
            fmt_in(z, r.peak_t)
        );
    }
    out
}

pub(super) fn format_top_json(host: &str, start: i64, end: i64, snaps: &[proto::top_procs::TopSnapshot]) -> String {
    let mut o = String::from("{\"host\":");
    json::write_str(&mut o, host);
    let _ = write!(o, ",\"start\":{start},\"end\":{end},\"snapshots\":[");
    for (si, snap) in snaps.iter().enumerate() {
        let _ = write!(o, "{}{{\"t\":{},\"procs\":[", if si > 0 { "," } else { "" }, snap.t);
        for (pi, p) in snap.procs.iter().enumerate() {
            let _ = write!(o, "{}{{\"pid\":{},\"user\":", if pi > 0 { "," } else { "" }, p.pid);
            json::write_str(&mut o, &p.user);
            o.push_str(",\"name\":");
            json::write_str(&mut o, &p.name);
            o.push_str(",\"cpu\":");
            match p.cpu {
                Some(v) => {
                    let _ = write!(o, "{v:.1}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"mem\":");
            match p.mem {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"rd\":");
            match p.rd {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"wr\":");
            match p.wr {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"gpu\":");
            match p.gpu {
                Some(v) => {
                    let _ = write!(o, "{v:.1}");
                }
                None => o.push_str("null"),
            }
            o.push_str(",\"gpu_mem\":");
            match p.gpu_mem {
                Some(v) => {
                    let _ = write!(o, "{v}");
                }
                None => o.push_str("null"),
            }
            o.push('}');
        }
        o.push_str("]}");
    }
    o.push_str("]}\n");
    o
}

/// `bedside top`: query recorded periodic top-process snapshots (`--at` for a
/// point in time, or `--since`/`--until` for peak/average summary over a range).
#[allow(clippy::too_many_arguments)]
pub fn top(
    cfg: &Config,
    host: Option<&str>,
    at: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    sort: Option<&str>,
    limit: usize,
    as_json: bool,
) -> io::Result<()> {
    let sort_key = TopSort::parse(sort)?;
    if at.is_some() && (since.is_some() || until.is_some()) {
        return Err(bad_args("top: cannot combine --at with --since or --until".into()));
    }
    let src_tmp = Source::open_unlisted(cfg, host)?;
    let z = src_tmp.zone();
    drop(src_tmp);
    if let Some(at_raw) = at {
        let now = sys::now();
        let target = parse_at_in(at_raw, now, &z).ok_or_else(|| bad_args(format!("bad --at '{at_raw}' (use HH:MM, {TIME_TAKES})")))?;
        let start = target.saturating_sub(3600);
        let end = target.saturating_add(3600);
        let (src, snaps) = fetch_top_procs(cfg, host, start, end)?;
        let nearest = snaps.iter().min_by_key(|s| s.t.abs_diff(target));
        let out = if as_json {
            let slice = nearest.map_or(&[][..], std::slice::from_ref);
            format_top_json(&src.label, start, end, slice)
        } else if let Some(snap) = nearest {
            format_top_at(snap, sort_key, limit, &z)
        } else {
            format!("no recorded process snapshots near {}\n", fmt_in(&z, target))
        };
        return write_out(&out);
    }

    let (start, end) = range_in(since, "1h", until, &z)?;
    let (src, snaps) = fetch_top_procs(cfg, host, start, end)?;
    let out = if as_json {
        format_top_json(&src.label, start, end, &snaps)
    } else if snaps.is_empty() {
        format!("no recorded process snapshots between {} and {}\n", fmt_in(&z, start), fmt_in(&z, end))
    } else {
        format_top_range(&snaps, start, end, sort_key, limit, &z)
    };
    write_out(&out)
}

/// `bedside ports`: the listening TCP and UDP sockets and their processes,
/// from the daemon (`t`), or read here when no daemon runs; with `env`
/// (comma-separated names), those environment variables of each process.
pub fn ports(cfg: &Config, host: Option<&str>, as_json: bool, env: Option<&str>) -> io::Result<()> {
    let names: Vec<String> = env.unwrap_or("").split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).collect();
    if let Some(bad) = names.iter().find(|n| !proto::listening::valid_env_name(n)) {
        elog!("--env: not an environment variable name: {bad:?}");
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "BadEnvName"));
    }
    if names.len() > proto::listening::MAX_ENV_NAMES {
        elog!("--env: at most {} names", proto::listening::MAX_ENV_NAMES);
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "TooManyEnvNames"));
    }
    let l = listening(cfg, host, &names)?;
    let text = if as_json { ports_json(&l) } else { ports_table(&l) };
    write_out(&text)
}

pub(super) fn listening(cfg: &Config, host: Option<&str>, env: &[String]) -> io::Result<proto::listening::Listening> {
    let (addr, token) = host_of(cfg, host);
    match crate::auth::open(addr, token, 5000) {
        Ok(mut cn) => {
            let mut b = Vec::new();
            proto::listening::request_frame(&mut b, env);
            match cn.request(&b, resp::LISTENING, proto::ms(30_000)) {
                Ok(p) => Ok(proto::listening::parse(&p)?),
                Err(e) => Err(e.into()),
            }
        }
        Err(proto::ConnError::Auth(m)) => {
            elog!("{addr}: auth failed: {}", proto::why(&m));
            Err(io::Error::new(io::ErrorKind::InvalidInput, "AuthFailed"))
        }
        Err(e) if host.is_some() => {
            elog!("cannot connect to {addr}");
            Err(e.into())
        }
        // no daemon here: read them ourselves
        Err(_) => crate::listening::Collector::new().collect_with(true, env).map_err(io::Error::other),
    }
}

pub(super) fn ports_table(l: &proto::listening::Listening) -> String {
    use proto::listening::EnvStatus;
    let with_env = l.env != EnvStatus::NotAsked;
    let rows: Vec<[String; 7]> = l
        .listeners
        .iter()
        .map(|r| {
            let n = |v: Option<u32>| v.map_or_else(|| "-".to_string(), |v| v.to_string());
            // from another host's daemon too: no terminal escapes
            let name = if r.name.is_empty() { "-".to_string() } else { crate::procs::no_controls(r.name.clone(), '?') };
            let args = crate::procs::no_controls(r.args.clone().unwrap_or_default(), ' ');
            let env = match &r.env {
                Some(e) => {
                    let mut s = String::new();
                    proto::listening::write_env(&mut s, e);
                    crate::procs::no_controls(s, ' ')
                }
                None => "-".to_string(),
            };
            [r.proto.name().to_string(), r.addr.to_string(), r.port.to_string(), n(r.pid), name, env, args]
        })
        .collect();
    let head = ["PROTO", "ADDRESS", "PORT", "PID", "PROCESS", "ENV", "COMMAND"];
    let mut w = head.map(str::len);
    for r in &rows {
        for (i, c) in r.iter().enumerate().take(6) {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let mut o = String::new();
    let line = |o: &mut String, cells: [&str; 7]| {
        for (i, c) in cells.iter().enumerate().take(6) {
            if i == 5 && !with_env {
                continue;
            }
            // numbers right-aligned
            if i == 2 || i == 3 {
                let _ = write!(o, "{c:>width$}  ", width = w[i]);
            } else {
                let _ = write!(o, "{c:<width$}  ", width = w[i]);
            }
        }
        o.push_str(cells[6]);
        let end = o.trim_end().len();
        o.truncate(end);
        o.push('\n');
    };
    line(&mut o, head);
    for r in &rows {
        line(&mut o, [&r[0], &r[1], &r[2], &r[3], &r[4], &r[5], &r[6]]);
    }
    match l.env {
        EnvStatus::Withheld => o.push_str("(environment variables are sent to local clients only)\n"),
        EnvStatus::Unsupported => o.push_str("(the host does not give other processes' environment variables)\n"),
        _ => {}
    }
    if l.more > 0 {
        let _ = writeln!(o, "({} more not shown)", l.more);
    }
    if !l.complete {
        // the host's OS, from where its list came, not this build's
        let mac = matches!(l.source.as_str(), "libproc" | "helper");
        let _ = writeln!(
            o,
            "({} processes of other users could not be read: their sockets {}; run the daemon as root{} to see them)",
            l.unreadable,
            if mac { "are missing" } else { "show no process" },
            if l.source == "libproc" { " or install the macOS helper" } else { "" }
        );
    }
    o
}

pub(super) fn ports_json(l: &proto::listening::Listening) -> String {
    let mut o = format!("{{\"t\":{},\"complete\":{},\"unreadable\":{},\"more\":{},\"source\":", l.time, l.complete, l.unreadable, l.more);
    json::write_str(&mut o, &l.source);
    o.push_str(",\"listening\":[");
    let n = |v: Option<u32>| v.map_or_else(|| "null".to_string(), |v| v.to_string());
    for (i, r) in l.listeners.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        let _ = write!(
            o,
            "{{\"proto\":\"{}\",\"addr\":\"{}\",\"port\":{},\"pid\":{},\"ppid\":{},\"uid\":{},\"name\":",
            r.proto.name(),
            r.addr,
            r.port,
            n(r.pid),
            n(r.ppid),
            n(r.uid)
        );
        json::write_str(&mut o, &r.name);
        o.push_str(",\"args\":");
        match &r.args {
            Some(a) => json::write_str(&mut o, a),
            None => o.push_str("null"),
        }
        if l.env != proto::listening::EnvStatus::NotAsked {
            o.push_str(",\"env\":");
            match &r.env {
                Some(e) => {
                    o.push('{');
                    for (j, (k, v)) in e.iter().enumerate() {
                        if j > 0 {
                            o.push(',');
                        }
                        json::write_str(&mut o, k);
                        o.push(':');
                        json::write_str(&mut o, v);
                    }
                    o.push('}');
                }
                None => o.push_str("null"),
            }
        }
        o.push('}');
    }
    o.push(']');
    if l.env != proto::listening::EnvStatus::NotAsked {
        o.push_str(",\"env\":");
        json::write_str(&mut o, l.env.name());
    }
    o.push_str("}\n");
    o
}

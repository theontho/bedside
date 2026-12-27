use super::*;

pub(super) fn host_dir(opts: &Opts, t: &Target) -> PathBuf {
    opts.dir.join(copy::dir_name(&t.name))
}

/// A host's `state` file: where each tier's pull got to and how the last
/// attempt went.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct State {
    /// the next bucket to pull of the 1-minute and 15-minute tiers (0:
    /// never pulled)
    pub next: [i64; 2],
    /// the next timestamp to pull of recorded top-process snapshots (0: never pulled)
    pub next_top: i64,
    /// the last successful pull and the last attempt (Unix seconds)
    pub ok: i64,
    pub tried: i64,
    /// the last attempt's error ("" when it worked)
    pub err: String,
    /// the name the host reports
    pub host: String,
    /// the machine the copy is of: the `machine_id` of its info ("" until a
    /// pull that had one)
    pub machine: String,
    /// answer bytes pulled in all
    pub bytes: u64,
}

impl State {
    pub fn load(dir: &Path) -> State {
        let text = sys::read_file(dir.join("state"), 1 << 16).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let num = |k: &str| copy::kv(&text, k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        State {
            next: [num("next.1m").max(0), num("next.15m").max(0)],
            next_top: num("next.top").max(0),
            ok: num("ok"),
            tried: num("tried"),
            err: copy::kv(&text, "err").unwrap_or("").to_string(),
            host: copy::kv(&text, "host").unwrap_or("").to_string(),
            machine: copy::kv(&text, "machine").unwrap_or("").to_string(),
            bytes: num("bytes").max(0) as u64,
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        sys::mkdirp(dir)?;
        let mut s = String::new();
        let one_line = |v: &str| v.replace(['\n', '\r'], " ");
        let _ = write!(
            s,
            "next.1m={}\nnext.15m={}\nnext.top={}\nok={}\ntried={}\nerr={}\nhost={}\nmachine={}\nbytes={}\n",
            self.next[0],
            self.next[1],
            self.next_top,
            self.ok,
            self.tried,
            one_line(&self.err),
            one_line(&self.host),
            one_line(&self.machine),
            self.bytes
        );
        sys::write_atomic(dir, "state", s.as_bytes())
    }
}

/// Write down how a pull went.
pub(super) fn record(opts: &Opts, t: &Target, r: &Result<Pulled, String>) {
    let dir = host_dir(opts, t);
    let mut st = State::load(&dir);
    st.tried = sys::now();
    match r {
        Ok(_) => {
            st.ok = st.tried;
            st.err.clear();
        }
        Err(e) => st.err = e.clone(),
    }
    // a host never reached leaves no directory behind
    if (st.ok != 0 || dir.exists())
        && let Err(e) = st.save(&dir)
    {
        elog!("collector: {}: state: {e}", dir.display());
    }
}

pub(super) fn connect(t: &Target) -> Result<Client, ConnError> {
    match &t.via {
        Via::Addr { addr, token } => crate::auth::open(addr, token, CONNECT_MS).map(Client::from_conn),
        Via::Ssh { host, shell, bin } => {
            // ssh's own messages would land in the daemon's log every round
            let mut opts = bedside_client::transport::SshOptions::new().connect_timeout(10).quiet_stderr(true);
            opts.shell = *shell;
            opts.binary = (!bin.is_empty()).then(|| bin.clone());
            Client::over_ssh_with(host, &opts)
        }
    }
}

/// Internal error from [`pull_host_inner`], distinguishing an unreachable host
/// (`connected == false`) from an error after the daemon answered the handshake
/// (`connected == true`, e.g. `machine_id` copy-safety mismatch or clock skew).
pub(super) struct PullErr {
    pub(super) msg: String,
    pub(super) connected: bool,
}

/// Pull one host: everything that ended since its last pull, at most the
/// catch-up of each tier. What a tier got before an error stays, and the
/// other tier is pulled all the same.
pub fn pull_host(opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, String> {
    pull_host_inner(opts, t, stop).map_err(|e| e.msg)
}

pub(super) fn pull_host_inner(opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, PullErr> {
    let dir = host_dir(opts, t);
    let mut st = State::load(&dir);
    let c = connect(t).map_err(|e| PullErr { msg: crate::proto::conn_why(&e), connected: false })?;
    pull_connected(opts, t, &dir, &mut st, c, stop).map_err(|msg| PullErr { msg, connected: true })
}

fn pull_marks_history(sub: &mut bedside_client::Subscription, dir: &Path, host_now: i64, keep_ret: i64, p: &mut Pulled, errs: &mut Vec<String>) {
    let floor = host_now.saturating_sub(keep_ret.max(86400));
    let mut f = Vec::with_capacity(21);
    crate::proto::marks::request_frame(&mut f, floor, host_now.saturating_add(60));
    match sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).request(&f, crate::proto::resp::MARKS) {
        Ok(raw) => {
            p.requests += 1;
            p.bytes = p.bytes.saturating_add(raw.len() as u64);
            match crate::proto::marks::parse(&raw) {
                Ok(got) => {
                    if let Err(e) = crate::marks::merge_to_dir(dir, &got.marks, floor) {
                        errs.push(format!("marks: {e}"));
                    }
                }
                Err(e) => errs.push(format!("marks: {e}")),
            }
        }
        Err(e) => errs.push(format!("marks: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn pull_top_procs_history(
    sub: &mut bedside_client::Subscription,
    dir: &Path,
    st: &mut State,
    host_now: i64,
    interval: i64,
    top_ret: i64,
    catchup: i64,
    stop: fn() -> bool,
    p: &mut Pulled,
    errs: &mut Vec<String>,
) {
    let floor = host_now.saturating_sub(top_ret);
    let mut from = if st.next_top > 0 && st.next_top <= host_now.saturating_add(MAX_SKEW + 2 * interval) {
        st.next_top.max(floor)
    } else {
        // Start an uninitialized cursor at the retention floor so full
        // history is backfilled across rounds, bounded per round by catchup.
        floor
    };
    let limit = from.saturating_add(catchup).min(host_now);
    let top_dir = dir.join(crate::top_procs::DIR);
    // Pull in 4 h windows: at the minimum supported `[top_procs] every = "10s"`,
    // 4 h is at most 1,440 snapshots, safely below MAX_SNAPSHOTS (2,048) with
    // zero downsampling loss.
    const TOP_SPAN: i64 = 4 * 3600;
    while from < limit && !stop() {
        let to = from.saturating_add(TOP_SPAN).min(limit);
        let mut f = Vec::with_capacity(21);
        crate::proto::top_procs::request_frame(&mut f, from, to);
        match sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).request(&f, crate::proto::resp::TOP_PROCS) {
            Ok(raw) => {
                p.requests += 1;
                p.bytes = p.bytes.saturating_add(raw.len() as u64);
                match crate::proto::top_procs::parse(&raw) {
                    Ok(got) => match crate::top_procs::merge_snapshots(&top_dir, &got.snapshots) {
                        Ok(()) => {
                            from = to;
                            st.next_top = to;
                        }
                        Err(e) => {
                            errs.push(format!("top_procs: {e}"));
                            break;
                        }
                    },
                    Err(e) => {
                        errs.push(format!("top_procs: {e}"));
                        break;
                    }
                }
            }
            Err(e) => {
                errs.push(format!("top_procs: {e}"));
                break;
            }
        }
    }
}

pub(super) fn pull_connected(opts: &Opts, t: &Target, dir: &Path, st: &mut State, mut c: Client, stop: fn() -> bool) -> Result<Pulled, String> {
    c.set_timeout(Some(REQ_TIMEOUT));
    let mut b = Vec::with_capacity(8);
    crate::proto::empty_frame(&mut b, crate::proto::req::INFO);
    let info_raw = c.request(&b, crate::proto::resp::INFO).map_err(|e| crate::proto::conn_why(&e))?;
    // A local or stdio peer reports live slot diagnostics (including PIDs).
    // Never cache them or rewrite the copy just because the caller changed.
    let info_raw: Vec<u8> = info_raw
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| !line.starts_with(b"clients=") && !line.starts_with(b"clients.full="))
        .flatten()
        .copied()
        .collect();
    let info = String::from_utf8_lossy(&info_raw).into_owned();
    let proto_v = copy::kv(&info, "proto").unwrap_or("");
    if proto_v != crate::proto::VERSION.to_string() {
        return Err(format!("speaks protocol {proto_v:?}, not {}", crate::proto::VERSION));
    }
    let reported = copy::kv(&info, "host").unwrap_or("").to_string();
    // a name that now leads to another machine: its history does not belong
    // in this copy (a host that gives no id cannot be told apart)
    let machine = copy::kv(&info, "machine_id").unwrap_or("").trim();
    if !machine.is_empty() {
        if !st.machine.is_empty() && st.machine != machine {
            return Err(format!(
                "this is another machine than the one the copy is of (machine_id {machine}, not {}): move {} away to start a new copy, or delete its state file to go on with this one",
                st.machine,
                dir.display()
            ));
        }
        st.machine = machine.to_string();
    }
    let interval = copy::kv(&info, "interval").and_then(|v| v.parse::<f64>().ok()).filter(|v| !v.is_nan()).map_or(1, |v| v.clamp(1.0, 3600.0) as i64);
    let mut sub = c.subscribe().map_err(|e| crate::proto::conn_why(&ConnError::from(e)))?;
    // the host's clock, not ours: a bucket is complete when its time has
    // passed there
    let default_wait = Duration::from_secs((2 * interval as u64 + 5).min(FIRST_SAMPLE_SECS));
    #[cfg(test)]
    let wait = opts.first_sample_timeout.unwrap_or(default_wait);
    #[cfg(not(test))]
    let wait = default_wait;
    let host_now = sub.latest_or_wait(Some(wait)).map_err(|e| crate::proto::conn_why(&e))?.time();
    check_clock(host_now, sys::now(), opts.max_skew.saturating_add(2 * interval))?;
    // (an older daemon may still list the series of removed features)
    let names: Vec<String> = sub.directory().series.iter().map(|(n, _)| n.clone()).filter(|n| !crate::series::removed(n)).collect();
    sys::mkdirp(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut errs: Vec<String> = Vec::new();
    if crate::sys::read_file(dir.join("info"), 1 << 20).ok().as_deref() != Some(info_raw.as_slice())
        && let Err(e) = sys::write_atomic(dir, "info", &info_raw)
    {
        errs.push(format!("info: {e}"));
    }
    st.host = reported;
    let mut p = Pulled { series: names.len(), ..Pulled::default() };
    let mut scratch = crate::codec::Scratch::new();
    let mut pull_tier = |k: usize, tier: &Tier, ret: i64, catchup: i64| -> Result<(), String> {
        let iv = tier.interval as i64;
        // complete buckets only: the host's last samples of a bucket may
        // come up to an interval or two after it ends
        let done_to = (host_now - 2 * interval - 2).div_euclid(iv) * iv;
        let floor = host_now.saturating_sub(ret).div_euclid(iv) * iv;
        let mut from = st.next[k].max(floor).div_euclid(iv) * iv;
        if st.next[k] == 0 {
            from = probe(&mut sub, floor, done_to, &mut p)?.unwrap_or(done_to);
            st.next[k] = from;
        } else if from > done_to.saturating_add(MAX_SKEW + 2 * interval) {
            // saved while the host's clock was ahead, or a damaged state
            // file: nothing would be pulled until that time. What was
            // really pulled is not known, and pulling it twice is harmless
            from = done_to.saturating_sub(catchup).max(floor).div_euclid(iv) * iv;
            elog!(
                "collector: {}: its {} history was marked as pulled up to {}, which is ahead of its clock; pulling again from {}",
                t.name,
                tier.name,
                sys::fmt_local(st.next[k]),
                sys::fmt_local(from)
            );
            st.next[k] = from;
        }
        let limit = from.saturating_add(catchup);
        while from < done_to && from < limit && !stop() {
            let cstart = tier.chunk_start(from);
            let to = (cstart + tier.chunk_secs as i64).min(done_to).min(limit.div_euclid(iv) * iv).max(from + iv);
            let before = p.bytes;
            pull_span(&mut sub, dir, tier, &names, from, to, opts.pause_ms, &mut scratch, &mut p)?;
            from = to;
            st.next[k] = to;
            st.bytes = st.bytes.saturating_add(p.bytes - before);
            st.save(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        p.behind |= from < done_to;
        Ok(())
    };
    // each tier by itself: one the host cannot answer does not hold up the
    // other
    for (k, (tier, ret, catchup)) in
        [(copy::M1, t.m1_retention, opts.catchup), (copy::M15, t.m15_retention, opts.catchup.saturating_mul(15))].into_iter().enumerate()
    {
        if ret > 0
            && let Err(e) = pull_tier(k, &tier, ret, catchup)
        {
            errs.push(format!("{} history: {e}", tier.name));
        }
    }
    let host_info = crate::proto::info::Info::parse(info.as_bytes());
    let keep_ret = t.m1_retention.max(t.m15_retention);
    if host_info.serves_marks() && keep_ret > 0 && !stop() {
        pull_marks_history(&mut sub, dir, host_now, keep_ret, &mut p, &mut errs);
    }
    let top_ret = t.m1_retention.min(30 * 86400);
    if host_info.serves_top_procs() && top_ret > 0 && !stop() {
        pull_top_procs_history(&mut sub, dir, st, host_now, interval, top_ret, opts.catchup, stop, &mut p, &mut errs);
    }
    st.save(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if errs.is_empty() { Ok(p) } else { Err(errs.join("; ")) }
}

/// Refuse a host whose clock is over `max` seconds from ours: its buckets
/// would go into the copy at the wrong times, and once its clock is set
/// right nothing would be pulled until the time it had reached.
pub(super) fn check_clock(host: i64, ours: i64, max: i64) -> Result<(), String> {
    let off = i64::try_from(host.abs_diff(ours)).unwrap_or(i64::MAX);
    if off <= max {
        return Ok(());
    }
    // whole minutes: the same text from round to round
    let by = crate::textfmt::span(off / 60 * 60);
    Err(format!("its clock is {by} {} this machine's: not pulled until they agree", if host > ours { "ahead of" } else { "behind" }))
}

/// Where the host's history starts in `[floor, to)` (aligned to the
/// 1-minute boundaries), from a day-by-day look at a few series: None
/// when it has none there.
pub(super) fn probe(sub: &mut bedside_client::Subscription, floor: i64, to: i64, p: &mut Pulled) -> Result<Option<i64>, String> {
    if to <= floor {
        return Ok(None);
    }
    let start = floor.div_euclid(86400) * 86400;
    let f = sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).history(start, to, 86400, &PROBE).map_err(|e| crate::proto::conn_why(&e))?;
    p.requests += 1;
    let first = (0..f.nb as usize).find(|&i| f.series.iter().any(|s| s.buckets.get(i).is_some_and(|b| b.n > 0)));
    Ok(first.map(|i| (start + i as i64 * 86400).max(floor).div_euclid(900) * 900))
}

/// Pull `[from, to)` (within one chunk of `tier`) of every series, in as
/// many requests as the answer size needs, into the copy.
#[allow(clippy::too_many_arguments)]
pub(super) fn pull_span(
    sub: &mut bedside_client::Subscription,
    dir: &Path,
    tier: &Tier,
    names: &[String],
    from: i64,
    to: i64,
    pause_ms: u32,
    scratch: &mut crate::codec::Scratch,
    p: &mut Pulled,
) -> Result<(), String> {
    let iv = tier.interval as i64;
    let nb = ((to - from) / iv).max(1) as u64;
    let cstart = tier.chunk_start(from);
    let first = ((from - cstart) / iv) as usize;
    let per = (MAX_ANSWER / (16 * nb + 64)).max(1) as usize;
    for batch in names.chunks(per) {
        let f = sub.with_timeout(Some(REQ_TIMEOUT)).within(REQ_LIMIT).history(from, to, tier.interval, batch).map_err(|e| crate::proto::conn_why(&e))?;
        p.requests += 1;
        p.bytes += 24 + f.series.iter().map(|s| 6 + s.name.len() as u64 + 16 * s.buckets.len() as u64).sum::<u64>();
        // any other answer would leave a hole for good: the cursor stays
        if f.step != tier.interval || f.start != from || f.nb as u64 != nb || !matches!(f.tier.as_str(), "raw" | "1m" | "15m") {
            return Err(format!(
                "asked for {nb} buckets of {} s from {from}, got {} of {} s from {} (tier {:?})",
                tier.interval, f.nb, f.step, f.start, f.tier
            ));
        }
        // a 1-minute pull answered from the host's 15-minute tier (older
        // than its own 1-minute retention) would put a quarter hour into
        // one minute: the 15-minute pull has it
        if tier.interval >= 900 || f.tier != "15m" {
            let pulled: Vec<store::Pulled> = f
                .series
                .iter()
                .map(|s| store::Pulled {
                    name: s.name.as_str(),
                    scale: s.scale,
                    first,
                    b: &s.buckets[..s.buckets.len().min(nb as usize)],
                    secs: &s.secs[..s.secs.len().min(nb as usize)],
                })
                .collect();
            p.buckets += pulled.iter().map(|x| x.b.iter().filter(|b| b.n > 0).count() as u64).sum::<u64>();
            store::merge_pulled(scratch, dir, tier, cstart, &pulled).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        if pause_ms > 0 {
            std::thread::sleep(Duration::from_millis(pause_ms as u64));
        }
    }
    Ok(())
}

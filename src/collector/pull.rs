use super::pipeline::{StepErr, apply_marks_reply, pull_tier_pipelined, pull_top_procs_history};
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
/// other tier is pulled all the same unless the connection itself failed.
pub fn pull_host(opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, String> {
    pull_host_inner(opts, t, stop).map_err(|e| e.msg)
}

pub(super) fn pull_host_inner(opts: &Opts, t: &Target, stop: fn() -> bool) -> Result<Pulled, PullErr> {
    let dir = host_dir(opts, t);
    let mut st = State::load(&dir);
    let c = connect(t).map_err(|e| PullErr { msg: crate::proto::conn_why(&e), connected: false })?;
    pull_connected(opts, t, &dir, &mut st, c, stop).map_err(|msg| PullErr { msg, connected: true })
}

pub(super) fn pull_connected(opts: &Opts, t: &Target, dir: &Path, st: &mut State, mut c: Client, stop: fn() -> bool) -> Result<Pulled, String> {
    let timeout = opts.req_timeout();
    c.set_timeout(Some(timeout));
    // Pipeline INFO + SUBSCRIBE into one write (11 bytes) to save 1 WAN RTT.
    let mut init_frames = Vec::with_capacity(14);
    crate::proto::empty_frame(&mut init_frames, crate::proto::req::INFO);
    bedside_proto::Subscribe::default().frame(&mut init_frames);
    c.send_pipelined(&init_frames).map_err(|e| crate::proto::conn_why(&e))?;
    let info_raw = c.recv_pipelined(crate::proto::resp::INFO).map_err(|e| crate::proto::conn_why(&e))?;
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
    let mut sub = c.finish_subscribe().map_err(|e| crate::proto::conn_why(&ConnError::from(e)))?;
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
    let host_info = crate::proto::info::Info::parse(info.as_bytes());
    let keep_ret = t.m1_retention.max(t.m15_retention);
    let top_ret = t.m1_retention.min(30 * 86400);

    // Pipeline up to three tiny initial metadata requests (~87 bytes total) in
    // one RTT: shared cold-start history probe (86400s), marks, and cold
    // top_procs probe.
    let done_m1 = (host_now - 2 * interval - 2).div_euclid(60) * 60;
    let floor_m1 = host_now.saturating_sub(t.m1_retention).div_euclid(60) * 60;
    let done_m15 = (host_now - 2 * interval - 2).div_euclid(900) * 900;
    let floor_m15 = host_now.saturating_sub(t.m15_retention).div_euclid(900) * 900;
    let want_probe_m1 = t.m1_retention > 0 && st.next[0] == 0 && floor_m1 < done_m1;
    let want_probe_m15 = t.m15_retention > 0 && st.next[1] == 0 && floor_m15 < done_m15;
    let mut want_probe = want_probe_m1 || want_probe_m15;
    let want_marks = host_info.serves_marks() && keep_ret > 0;
    let marks_floor = host_now.saturating_sub(keep_ret.max(86400));
    let top_floor = host_now.saturating_sub(top_ret);
    let top_cold = !(st.next_top > 0 && st.next_top <= host_now.saturating_add(MAX_SKEW + 2 * interval));
    let want_top_probe = host_info.serves_top_procs() && top_ret > 0 && top_cold && top_floor < host_now;

    let mut pre_frames = Vec::with_capacity(96);
    if want_probe {
        let p_floor = match (want_probe_m1, want_probe_m15) {
            (true, true) => floor_m1.min(floor_m15),
            (true, false) => floor_m1,
            (false, true) => floor_m15,
            (false, false) => unreachable!(),
        };
        let p_to = match (want_probe_m1, want_probe_m15) {
            (true, true) => done_m1.max(done_m15),
            (true, false) => done_m1,
            (false, true) => done_m15,
            (false, false) => unreachable!(),
        };
        let p_start = p_floor.div_euclid(86400) * 86400;
        if crate::proto::check_query(p_start, p_to, 86400, &PROBE).is_ok() {
            crate::proto::query_frame(&mut pre_frames, p_start, p_to, 86400, &PROBE);
        } else {
            want_probe = false;
        }
    }
    if want_marks {
        crate::proto::marks::request_frame(&mut pre_frames, marks_floor, host_now.saturating_add(60));
    }
    if want_top_probe {
        crate::proto::top_procs::request_frame(&mut pre_frames, top_floor, host_now);
    }

    let mut fatal = false;
    let mut shared_probe: Option<Result<bedside_client::RFrame, String>> = None;
    let mut marks_reply: Option<Result<Vec<u8>, String>> = None;
    let mut top_probe_reply: Option<Result<Vec<u8>, String>> = None;

    if !pre_frames.is_empty() && !stop() {
        if let Err(e) = sub.with_timeout(Some(timeout)).within(REQ_LIMIT).send_pipelined(&pre_frames) {
            let se = StepErr::from_conn(e);
            fatal = se.is_fatal();
            errs.push(se.msg());
        } else {
            if want_probe {
                match sub.with_timeout(Some(timeout)).within(REQ_LIMIT).recv_pipelined(crate::proto::resp::COMPACT) {
                    Ok(raw) => match crate::proto::decode_history(&raw) {
                        Ok(f) => {
                            p.requests += 1;
                            shared_probe = Some(Ok(f));
                        }
                        Err(_) => {
                            fatal = true;
                            errs.push("Corrupt (history answer)".into());
                        }
                    },
                    Err(e) => {
                        let se = StepErr::from_conn(e);
                        if se.is_fatal() {
                            fatal = true;
                            let label = if want_probe_m1 { "1m history" } else { "15m history" };
                            errs.push(format!("{label}: {}", se.msg()));
                        } else {
                            shared_probe = Some(Err(se.msg()));
                        }
                    }
                }
            }
            if !fatal && want_marks {
                match sub.with_timeout(Some(timeout)).within(REQ_LIMIT).recv_pipelined(crate::proto::resp::MARKS) {
                    Ok(raw) => marks_reply = Some(Ok(raw)),
                    Err(e) => {
                        let se = StepErr::from_conn(e);
                        if se.is_fatal() {
                            fatal = true;
                            errs.push(format!("marks: {}", se.msg()));
                        } else {
                            marks_reply = Some(Err(se.msg()));
                        }
                    }
                }
            }
            if !fatal && want_top_probe {
                match sub.with_timeout(Some(timeout)).within(REQ_LIMIT).recv_pipelined(crate::proto::resp::TOP_PROCS) {
                    Ok(raw) => top_probe_reply = Some(Ok(raw)),
                    Err(e) => {
                        let se = StepErr::from_conn(e);
                        if se.is_fatal() {
                            fatal = true;
                            errs.push(format!("top_procs: {}", se.msg()));
                        } else {
                            top_probe_reply = Some(Err(se.msg()));
                        }
                    }
                }
            }
        }
    }

    let mut scratch = crate::codec::Scratch::new();
    // Each tier by itself: a server refusal on one does not hold up the other,
    // while any transport/framing failure aborts the connection immediately.
    for (k, (tier, ret, catchup)) in
        [(copy::M1, t.m1_retention, opts.catchup), (copy::M15, t.m15_retention, opts.catchup.saturating_mul(15))].into_iter().enumerate()
    {
        if fatal || stop() {
            break;
        }
        if ret > 0
            && let Err(e) = pull_tier_pipelined(
                &mut sub,
                opts,
                t,
                dir,
                st,
                k,
                &tier,
                ret,
                catchup,
                host_now,
                interval,
                &names,
                shared_probe.as_ref(),
                &mut scratch,
                stop,
                &mut p,
            )
        {
            fatal = e.is_fatal();
            errs.push(format!("{} history: {}", tier.name, e.msg()));
        }
    }
    if let Some(mr) = marks_reply {
        match mr {
            Ok(raw) => {
                if let Err(e) = apply_marks_reply(&raw, dir, marks_floor, &mut p) {
                    errs.push(format!("marks: {}", e.msg()));
                }
            }
            Err(msg) => errs.push(format!("marks: {msg}")),
        }
    }
    if !fatal
        && host_info.serves_top_procs()
        && top_ret > 0
        && !stop()
        && let Err(e) = pull_top_procs_history(&mut sub, timeout, dir, st, host_now, interval, top_ret, opts.catchup, top_probe_reply, stop, &mut p)
    {
        errs.push(format!("top_procs: {}", e.msg()));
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

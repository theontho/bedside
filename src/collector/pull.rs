use super::*;
use std::collections::VecDeque;
use std::time::Instant;

/// Maximum in-flight pipelined history (`c`) queries on one connection.
const QUERY_MAX_INFLIGHT: usize = 8;
/// Maximum total in-flight request bytes on one connection (fits inside socket
/// and SSH pipe buffers on Linux, macOS, and Windows without send/recv deadlock).
const PIPELINE_MAX_BYTES: usize = 32 * 1024;
/// Maximum estimated in-flight response bytes per connection (4× `MAX_ANSWER`
/// = 32 MiB: lets normal hosts run full 8-deep WAN pipelining while bounding
/// in-flight buffers on extreme 800+ series hosts).
const PIPELINE_MAX_ANSWER_BYTES: u64 = 4 * MAX_ANSWER;
/// Maximum in-flight pipelined `top_procs` (`j`) queries (each is 21 bytes).
const TOP_MAX_INFLIGHT: usize = 16;
/// Maximum decoded bucket bytes coalesced for one chunk before flushing to
/// `store::merge_pulled` (32 MiB coalesces >1,000 series into a single write).
const MAX_COALESCE_BYTES: usize = 32 << 20;
/// Persist `state` to disk at most every N completed chunks during a tier pull
/// (and always once at the end of `pull_connected`).
const STATE_SAVE_EVERY: usize = 8;
/// Lossless snapshot threshold for `top_procs`: the daemon only decimates when
/// reaching `MAX_SNAPSHOTS` (2048), halving to `1024` and pushing the new one
/// (`>= 1025`). Any reply with `<= MAX_SNAPSHOTS / 2` snapshots is therefore
/// mathematically guaranteed to have zero downsampling loss.
const TOP_SAFE_COUNT: usize = crate::proto::top_procs::MAX_SNAPSHOTS / 2;
/// Minimum adaptive `top_procs` window: at the minimum supported `[top_procs]
/// every = "10s"`, 4 h is at most 1,440 snapshots (< `MAX_SNAPSHOTS`), so it
/// can never be downsampled even when `len > TOP_SAFE_COUNT`.
const TOP_MIN_SPAN: i64 = 4 * 3600;
/// Initial adaptive `top_procs` window: at the default `every = "1m"`, 16 h is
/// 960 snapshots (`<= TOP_SAFE_COUNT`), succeeding in one pass without retries.
const TOP_INIT_SPAN: i64 = 16 * 3600;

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

/// Failure of one step inside [`pull_connected`].
enum StepErr {
    /// Connection-level failure (timeout, I/O error, EOF/closed, child exited,
    /// corrupt framing, auth/version): the socket is unusable, so remaining
    /// endpoints on this connection must be aborted immediately.
    Fatal(String),
    /// Server-side refusal (`ConnError::Server(_)`) or endpoint-local failure:
    /// the connection stays synchronized and remaining endpoints may still run.
    Endpoint(String),
}

impl StepErr {
    fn from_conn(e: ConnError) -> Self {
        let msg = crate::proto::conn_why(&e);
        match e {
            ConnError::Server(_) => Self::Endpoint(msg),
            _ => Self::Fatal(msg),
        }
    }

    fn msg(self) -> String {
        match self {
            Self::Fatal(m) | Self::Endpoint(m) => m,
        }
    }

    fn is_fatal(&self) -> bool {
        matches!(self, Self::Fatal(_))
    }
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

/// Drain `count` remaining pipelined answers of type `want` after a non-fatal
/// (`Endpoint`) error so the stream stays synchronized for subsequent
/// endpoints. Aborts immediately if draining hits a transport failure.
fn drain_pipelined(sub: &mut bedside_client::Subscription, timeout: Duration, want: u8, count: usize) -> Result<(), StepErr> {
    for _ in 0..count {
        match sub.with_timeout(Some(timeout)).within(REQ_LIMIT).recv_pipelined(want) {
            Ok(_) | Err(ConnError::Server(_)) => {}
            Err(e) => return Err(StepErr::from_conn(e)),
        }
    }
    Ok(())
}

/// Account for the logical size of one decoded history reply (matches the
/// historic `R`-frame byte accounting).
fn rframe_bytes(f: &bedside_client::RFrame) -> u64 {
    24 + f.series.iter().map(|s| 6 + s.name.len() as u64 + 16 * s.buckets.len() as u64).sum::<u64>()
}

/// Approximate decoded heap footprint of an `RFrame` for chunk-coalesce capping.
fn rframe_mem_bytes(f: &bedside_client::RFrame) -> usize {
    f.series.iter().map(|s| s.buckets.len() * 16 + s.secs.len() * 4 + s.name.len() + 64).sum()
}

/// Merge all coalesced `RFrame` batches of one chunk in a single
/// `store::merge_pulled` call (O(B) instead of O(B²) chunk rewrites).
#[allow(clippy::too_many_arguments)]
fn flush_chunk_frames(
    frames: &mut Vec<bedside_client::RFrame>,
    scratch: &mut crate::codec::Scratch,
    dir: &Path,
    tier: &Tier,
    cstart: i64,
    first: usize,
    nb: usize,
    p: &mut Pulled,
) -> Result<(), StepErr> {
    if frames.is_empty() {
        return Ok(());
    }
    let total_series: usize = frames.iter().map(|f| f.series.len()).sum();
    let mut pulled: Vec<store::Pulled> = Vec::with_capacity(total_series);
    let mut added_buckets = 0u64;
    for f in frames.iter() {
        for s in &f.series {
            let b = &s.buckets[..s.buckets.len().min(nb)];
            let secs = &s.secs[..s.secs.len().min(nb)];
            added_buckets += b.iter().filter(|b| b.n > 0).count() as u64;
            pulled.push(store::Pulled { name: s.name.as_str(), scale: s.scale, first, b, secs });
        }
    }
    p.buckets += added_buckets;
    let res = if added_buckets > 0 {
        store::merge_pulled(scratch, dir, tier, cstart, &pulled).map_err(|e| StepErr::Endpoint(format!("{}: {e}", dir.display())))
    } else {
        Ok(())
    };
    frames.clear();
    res
}

/// Decode a marks response payload and merge it into `dir`.
fn apply_marks_reply(raw: &[u8], dir: &Path, floor: i64, p: &mut Pulled) -> Result<(), StepErr> {
    p.requests += 1;
    p.bytes = p.bytes.saturating_add(raw.len() as u64);
    let got = crate::proto::marks::parse(raw).map_err(|e| StepErr::Endpoint(e.to_string()))?;
    crate::marks::merge_to_dir(dir, &got.marks, floor).map_err(|e| StepErr::Endpoint(e.to_string()))
}

/// Probe `1m` vs `15m` backing tier at timestamp `t` using a single-series,
/// single-bucket (`step = 60`) query.
fn probe_tier_at(sub: &mut bedside_client::Subscription, timeout: Duration, t: i64, series: &str, p: &mut Pulled) -> Result<String, StepErr> {
    let f = sub.with_timeout(Some(timeout)).within(REQ_LIMIT).history(t, t + 60, 60, &[series]).map_err(StepErr::from_conn)?;
    p.requests += 1;
    p.bytes = p.bytes.saturating_add(rframe_bytes(&f));
    Ok(f.tier)
}

/// Binary-search `[from, done_to)` with tiny 1-series, 1-bucket (`step = 60`)
/// queries to skip days the remote host only answers from its `15m` tier.
///
/// Returns `Ok(Some(start))` at the earliest chunk day (or hour if `1m` only
/// covers `< 1d`) where `f.tier != "15m"`, or `Ok(None)` when even `done_to - 60`
/// is answered from `15m`.
fn find_1m_start(
    sub: &mut bedside_client::Subscription,
    timeout: Duration,
    from: i64,
    done_to: i64,
    series: &str,
    p: &mut Pulled,
    from_known_15m: bool,
) -> Result<Option<i64>, StepErr> {
    let hi_t = done_to.saturating_sub(60);
    if from >= done_to {
        return Ok(None);
    }
    if !from_known_15m {
        if done_to - from <= 86400 {
            return Ok(Some(from));
        }
        if probe_tier_at(sub, timeout, from, series, p)? != "15m" {
            return Ok(Some(from));
        }
    }
    if hi_t <= from {
        return Ok(None);
    }
    if probe_tier_at(sub, timeout, hi_t, series, p)? == "15m" {
        return Ok(None);
    }
    let day0 = copy::M1.chunk_start(from);
    let n_days = ((hi_t - day0) / 86400).max(0) as usize;
    let mut lo = 0usize;
    let mut hi = n_days + 1;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let t = day0 + (mid as i64) * 86400;
        if probe_tier_at(sub, timeout, t, series, p)? == "15m" {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if hi <= n_days {
        return Ok(Some(day0 + (hi as i64) * 86400));
    }
    // Even today's 00:00 UTC returned 15m while hi_t returned 1m (host retains
    // < 1 day of 1m history): narrow to the earliest hour in [last_day, hi_t].
    let base = (day0 + (n_days as i64) * 86400).max(from);
    let n_hours = ((hi_t - base) / 3600).max(0) as usize;
    let mut h_lo = 0usize;
    let mut h_hi = n_hours + 1;
    while h_lo + 1 < h_hi {
        let mid = h_lo + (h_hi - h_lo) / 2;
        let t = base + (mid as i64) * 3600;
        if probe_tier_at(sub, timeout, t, series, p)? == "15m" {
            h_lo = mid;
        } else {
            h_hi = mid;
        }
    }
    if h_hi <= n_hours { Ok(Some(base + (h_hi as i64) * 3600)) } else { Ok(Some(hi_t)) }
}

/// First day with data inside `[floor, to)` from a shared `step = 86400` probe
/// reply, aligned down to 15-minute boundaries (matching `probe`).
fn probe_first_in(f: &bedside_client::RFrame, floor: i64, to: i64) -> Option<i64> {
    if to <= floor {
        return None;
    }
    let min_day = floor.div_euclid(86400) * 86400;
    for i in 0..f.nb as usize {
        let t_i = f.start + i as i64 * 86400;
        if t_i < min_day {
            continue;
        }
        if t_i >= to {
            break;
        }
        if f.series.iter().any(|s| s.buckets.get(i).is_some_and(|b| b.n > 0)) {
            return Some(t_i.max(floor).div_euclid(900) * 900);
        }
    }
    None
}

/// One queued batch request inside a pipelined tier pull.
struct QueryTask {
    c_from: i64,
    c_to: i64,
    nb: u64,
    first: usize,
    cstart: i64,
    is_last_batch: bool,
    est_answer_bytes: u64,
    frame: Vec<u8>,
}

/// Build all `(chunk, series-batch)` query tasks for `[from, end_limit)`.
fn build_query_tasks(tier: &Tier, names: &[String], from: i64, done_to: i64, limit: i64) -> Vec<QueryTask> {
    let iv = tier.interval as i64;
    let mut tasks = Vec::new();
    let mut cur = from;
    let aligned_limit = limit.div_euclid(iv) * iv;
    while cur < done_to && cur < limit {
        let cstart = tier.chunk_start(cur);
        let c_to = (cstart + tier.chunk_secs as i64).min(done_to).min(aligned_limit).max(cur + iv);
        let nb = ((c_to - cur) / iv).max(1) as u64;
        let first = ((cur - cstart) / iv) as usize;
        let per_series = 16 * nb + 64;
        let per = (MAX_ANSWER / per_series).max(1) as usize;
        let n_batches = names.len().div_ceil(per);
        let mut refs: Vec<&str> = Vec::with_capacity(per.min(names.len()));
        for (bi, batch) in names.chunks(per).enumerate() {
            refs.clear();
            refs.extend(batch.iter().map(String::as_str));
            let mut frame = Vec::with_capacity(32 + batch.iter().map(|s| s.len() + 2).sum::<usize>());
            crate::proto::query_frame(&mut frame, cur, c_to, tier.interval, &refs);
            let est_answer_bytes = per_series.saturating_mul(batch.len() as u64);
            tasks.push(QueryTask { c_from: cur, c_to, nb, first, cstart, is_last_batch: bi + 1 == n_batches, est_answer_bytes, frame });
        }
        cur = c_to;
    }
    tasks
}

/// Pull one tier (`1m` or `15m`) with pipelined multi-chunk / multi-batch
/// requests, single-write chunk coalescing, paced `pause_ms` overlapping WAN
/// RTT, and `1m`-vs-`15m` binary search skipping.
#[allow(clippy::too_many_arguments)]
fn pull_tier_pipelined(
    sub: &mut bedside_client::Subscription,
    opts: &Opts,
    t: &Target,
    dir: &Path,
    st: &mut State,
    k: usize,
    tier: &Tier,
    ret: i64,
    catchup: i64,
    host_now: i64,
    interval: i64,
    names: &[String],
    shared_probe: Option<&Result<bedside_client::RFrame, String>>,
    scratch: &mut crate::codec::Scratch,
    stop: fn() -> bool,
    p: &mut Pulled,
) -> Result<(), StepErr> {
    let timeout = opts.req_timeout();
    let iv = tier.interval as i64;
    // complete buckets only: the host's last samples of a bucket may
    // come up to an interval or two after it ends
    let done_to = (host_now - 2 * interval - 2).div_euclid(iv) * iv;
    let floor = host_now.saturating_sub(ret).div_euclid(iv) * iv;
    let probe_name = names.iter().find(|n| n.as_str() == "cpu").or_else(|| names.first()).map(String::as_str).unwrap_or("cpu");
    let mut from = st.next[k].max(floor).div_euclid(iv) * iv;
    let cold = st.next[k] == 0;
    if cold {
        from = match shared_probe {
            Some(Ok(f)) => probe_first_in(f, floor, done_to).unwrap_or(done_to),
            Some(Err(msg)) => return Err(StepErr::Endpoint(msg.clone())),
            None => probe_with_timeout(sub, timeout, floor, done_to, p)?.unwrap_or(done_to),
        };
        if tier.interval < 900 && from < done_to {
            from = find_1m_start(sub, timeout, from, done_to, probe_name, p, false)?.unwrap_or(done_to);
        }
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

    if names.is_empty() {
        let limit = from.saturating_add(catchup);
        let to = done_to.min(limit.div_euclid(iv) * iv);
        if to > from {
            from = to;
            st.next[k] = to;
        }
        p.behind |= from < done_to;
        return Ok(());
    }

    let pause = Duration::from_millis(u64::from(opts.pause_ms));
    let mut unsaved_chunks = 0usize;

    // Outer loop only repeats if a warm 1m pull unexpectedly hits a 15m-backed
    // day and binary-searches forward to where real 1m history begins.
    loop {
        let limit = from.saturating_add(catchup);
        if from >= done_to || from >= limit || stop() {
            break;
        }
        let tasks = build_query_tasks(tier, names, from, done_to, limit);
        if tasks.is_empty() {
            break;
        }

        let mut next_idx = 0usize;
        let mut in_flight: VecDeque<usize> = VecDeque::with_capacity(QUERY_MAX_INFLIGHT);
        let mut in_flight_bytes = 0usize;
        let mut in_flight_answer_bytes = 0u64;
        let mut next_send_at: Option<Instant> = None;

        // Per-chunk coalescing buffer (flushed once per chunk, or when > MAX_COALESCE_BYTES).
        let mut chunk_frames: Vec<bedside_client::RFrame> = Vec::new();
        let mut chunk_mem = 0usize;
        let mut chunk_bytes = 0u64;
        let mut jump_from: Option<i64> = None;

        while (next_idx < tasks.len() && !stop()) || !in_flight.is_empty() {
            // Fill the pipeline window up to QUERY_MAX_INFLIGHT / PIPELINE_MAX_BYTES /
            // PIPELINE_MAX_ANSWER_BYTES, honoring `pause_ms` between consecutive sends
            // while hiding WAN RTT.
            while next_idx < tasks.len() && !stop() && in_flight.len() < QUERY_MAX_INFLIGHT {
                let flen = tasks[next_idx].frame.len();
                let est_ans = tasks[next_idx].est_answer_bytes;
                if !in_flight.is_empty()
                    && (in_flight_bytes + flen > PIPELINE_MAX_BYTES || in_flight_answer_bytes.saturating_add(est_ans) > PIPELINE_MAX_ANSWER_BYTES)
                {
                    break;
                }
                if !pause.is_zero()
                    && let Some(due) = next_send_at
                {
                    let now = Instant::now();
                    if now < due {
                        let wait = due - now;
                        if in_flight.is_empty() {
                            std::thread::sleep(wait);
                        } else {
                            // Wait up to `wait` for an earlier in-flight reply
                            // to arrive; if it does, process it first, else
                            // send the next paced request while earlier ones
                            // stay in flight over WAN.
                            match sub.with_timeout(Some(timeout)).wait_answer_ready(wait) {
                                Ok(true) => break,
                                Ok(false) => {}
                                Err(e) => return Err(StepErr::from_conn(e)),
                            }
                        }
                    }
                }
                sub.with_timeout(Some(timeout)).within(REQ_LIMIT).send_pipelined(&tasks[next_idx].frame).map_err(StepErr::from_conn)?;
                in_flight.push_back(next_idx);
                in_flight_bytes += flen;
                in_flight_answer_bytes = in_flight_answer_bytes.saturating_add(est_ans);
                next_idx += 1;
                if !pause.is_zero() {
                    next_send_at = Some(Instant::now() + pause);
                }
            }

            let Some(ti) = in_flight.pop_front() else { break };
            let task = &tasks[ti];
            in_flight_bytes -= task.frame.len();
            in_flight_answer_bytes = in_flight_answer_bytes.saturating_sub(task.est_answer_bytes);

            let raw = match sub.with_timeout(Some(timeout)).within(REQ_LIMIT).recv_pipelined(crate::proto::resp::COMPACT) {
                Ok(raw) => raw,
                Err(e) => {
                    let se = StepErr::from_conn(e);
                    if !se.is_fatal() {
                        drain_pipelined(sub, timeout, crate::proto::resp::COMPACT, in_flight.len())?;
                    }
                    return Err(se);
                }
            };
            let f = match crate::proto::decode_history(&raw) {
                Ok(f) => f,
                Err(_) => return Err(StepErr::Fatal("Corrupt (history answer)".into())),
            };
            let fbytes = rframe_bytes(&f);
            p.requests += 1;
            p.bytes = p.bytes.saturating_add(fbytes);
            chunk_bytes += fbytes;

            // Any other answer would leave a hole for good: keep the cursor where it is.
            if f.step != tier.interval || f.start != task.c_from || f.nb as u64 != task.nb || !matches!(f.tier.as_str(), "raw" | "1m" | "15m") {
                drain_pipelined(sub, timeout, crate::proto::resp::COMPACT, in_flight.len())?;
                return Err(StepErr::Endpoint(format!(
                    "asked for {} buckets of {} s from {}, got {} of {} s from {} (tier {:?})",
                    task.nb, tier.interval, task.c_from, f.nb, f.step, f.start, f.tier
                )));
            }

            // Skip `pause_ms` after empty replies so empty spans never sleep.
            let reply_has_data = f.series.iter().any(|s| s.buckets.iter().any(|b| b.n > 0));
            if !reply_has_data && in_flight.is_empty() {
                next_send_at = None;
            }

            let is_15m_for_1m = tier.interval < 900 && f.tier == "15m";
            if is_15m_for_1m {
                // Warm 1m pull hit 15m-backed history: flush any already-collected
                // 1m batches of this chunk, drain this wave, and binary-search
                // forward to where real 1m history begins.
                if !chunk_frames.is_empty()
                    && let Err(e) = flush_chunk_frames(&mut chunk_frames, scratch, dir, tier, task.cstart, task.first, task.nb as usize, p)
                {
                    drain_pipelined(sub, timeout, crate::proto::resp::COMPACT, in_flight.len())?;
                    return Err(e);
                }
                drain_pipelined(sub, timeout, crate::proto::resp::COMPACT, in_flight.len())?;
                in_flight.clear();
                st.next[k] = task.c_to;
                st.bytes = st.bytes.saturating_add(chunk_bytes);
                let next_1m = find_1m_start(sub, timeout, task.c_to, done_to, probe_name, p, true)?.unwrap_or(done_to).max(task.c_to);
                from = next_1m;
                st.next[k] = next_1m;
                jump_from = Some(next_1m);
                break;
            }

            chunk_mem += rframe_mem_bytes(&f);
            chunk_frames.push(f);

            if chunk_mem >= MAX_COALESCE_BYTES && !task.is_last_batch {
                if let Err(e) = flush_chunk_frames(&mut chunk_frames, scratch, dir, tier, task.cstart, task.first, task.nb as usize, p) {
                    drain_pipelined(sub, timeout, crate::proto::resp::COMPACT, in_flight.len())?;
                    return Err(e);
                }
                chunk_mem = 0;
            }

            if task.is_last_batch {
                if let Err(e) = flush_chunk_frames(&mut chunk_frames, scratch, dir, tier, task.cstart, task.first, task.nb as usize, p) {
                    drain_pipelined(sub, timeout, crate::proto::resp::COMPACT, in_flight.len())?;
                    return Err(e);
                }
                chunk_mem = 0;
                from = task.c_to;
                st.next[k] = task.c_to;
                st.bytes = st.bytes.saturating_add(chunk_bytes);
                chunk_bytes = 0;
                unsaved_chunks += 1;
                if unsaved_chunks >= STATE_SAVE_EVERY {
                    st.save(dir).map_err(|e| StepErr::Endpoint(format!("{}: {e}", dir.display())))?;
                    unsaved_chunks = 0;
                }
            }
        }

        if jump_from.is_none() {
            break;
        }
    }

    if unsaved_chunks > 0 {
        st.save(dir).map_err(|e| StepErr::Endpoint(format!("{}: {e}", dir.display())))?;
    }
    p.behind |= from < done_to;
    Ok(())
}

/// Pull recorded `top_procs` history with 1-RTT cold probe, lossless adaptive
/// window sizing (`16h` -> `8h` -> `4h`), and pipelined window waves.
#[allow(clippy::too_many_arguments)]
fn pull_top_procs_history(
    sub: &mut bedside_client::Subscription,
    timeout: Duration,
    dir: &Path,
    st: &mut State,
    host_now: i64,
    interval: i64,
    top_ret: i64,
    catchup: i64,
    cold_probe: Option<Result<Vec<u8>, String>>,
    stop: fn() -> bool,
    p: &mut Pulled,
) -> Result<(), StepErr> {
    let floor = host_now.saturating_sub(top_ret);
    if floor >= host_now {
        return Ok(());
    }
    let top_dir = dir.join(crate::top_procs::DIR);
    let has_valid_cursor = st.next_top > 0 && st.next_top <= host_now.saturating_add(MAX_SKEW + 2 * interval);
    let mut from;
    let mut active_end = host_now;

    if has_valid_cursor {
        from = st.next_top.max(floor);
    } else {
        // Cold start (or invalid cursor): probe the full retention window in
        // 1 RTT. Empty or <= TOP_SAFE_COUNT (1024) finishes immediately with
        // zero downsampling loss; larger results jump directly to snapshots[0].t.
        let raw = match cold_probe {
            Some(Ok(raw)) => raw,
            Some(Err(msg)) => return Err(StepErr::Endpoint(msg)),
            None => {
                let mut f = Vec::with_capacity(21);
                crate::proto::top_procs::request_frame(&mut f, floor, host_now);
                sub.with_timeout(Some(timeout)).within(REQ_LIMIT).request(&f, crate::proto::resp::TOP_PROCS).map_err(StepErr::from_conn)?
            }
        };
        p.requests += 1;
        p.bytes = p.bytes.saturating_add(raw.len() as u64);
        let got = crate::proto::top_procs::parse(&raw).map_err(|e| StepErr::Endpoint(e.to_string()))?;
        if got.snapshots.is_empty() {
            st.next_top = host_now;
            return Ok(());
        }
        if got.snapshots.len() <= TOP_SAFE_COUNT {
            crate::top_procs::merge_snapshots(&top_dir, &got.snapshots).map_err(|e| StepErr::Endpoint(e.to_string()))?;
            st.next_top = host_now;
            return Ok(());
        }
        from = got.snapshots[0].t.clamp(floor, host_now);
        if let Some(last) = got.snapshots.last() {
            active_end = last.t.saturating_add(1).clamp(from, host_now);
        }
    }

    let limit = from.saturating_add(catchup).min(host_now);
    let pull_end = limit.min(active_end);
    if from >= pull_end {
        if limit > st.next_top {
            st.next_top = limit;
        }
        return Ok(());
    }

    let mut span = if pull_end - from <= TOP_MIN_SPAN { TOP_MIN_SPAN } else { TOP_INIT_SPAN };
    let mut span_confirmed = span <= TOP_MIN_SPAN;

    // Step 1: Confirm an adaptive window size (`16h` -> `8h` -> `4h`) on a
    // single window before pipelining so dense (10s) hosts never waste a
    // pipelined wave on oversized windows.
    while from < pull_end && !span_confirmed && !stop() {
        let to = from.saturating_add(span).min(pull_end);
        let mut f = Vec::with_capacity(21);
        crate::proto::top_procs::request_frame(&mut f, from, to);
        let raw = sub.with_timeout(Some(timeout)).within(REQ_LIMIT).request(&f, crate::proto::resp::TOP_PROCS).map_err(StepErr::from_conn)?;
        p.requests += 1;
        p.bytes = p.bytes.saturating_add(raw.len() as u64);
        let got = crate::proto::top_procs::parse(&raw).map_err(|e| StepErr::Endpoint(e.to_string()))?;
        if got.snapshots.len() > TOP_SAFE_COUNT && to - from > TOP_MIN_SPAN {
            span = (span / 2).max(TOP_MIN_SPAN);
            if span <= TOP_MIN_SPAN {
                span_confirmed = true;
            }
            continue;
        }
        crate::top_procs::merge_snapshots(&top_dir, &got.snapshots).map_err(|e| StepErr::Endpoint(e.to_string()))?;
        from = to;
        st.next_top = to;
        if !got.snapshots.is_empty() || span <= TOP_MIN_SPAN {
            span_confirmed = true;
        }
    }

    // Step 2: Pipeline remaining windows of size `span` up to TOP_MAX_INFLIGHT
    // at once (each `j` frame is 21 bytes). If any later window hits dense
    // snapshots (> TOP_SAFE_COUNT with span > 4h), drain the wave, halve
    // `span`, and resume cleanly from the last contiguously merged timestamp.
    while from < pull_end && !stop() {
        let mut windows: Vec<(i64, i64)> = Vec::new();
        let mut cur = from;
        while cur < pull_end {
            let to = cur.saturating_add(span).min(pull_end);
            windows.push((cur, to));
            cur = to;
        }
        let mut next_idx = 0usize;
        let mut in_flight: VecDeque<(i64, i64)> = VecDeque::with_capacity(TOP_MAX_INFLIGHT);
        let mut frame = Vec::with_capacity(21);
        let mut shrink_and_retry = false;

        while (next_idx < windows.len() && !stop()) || !in_flight.is_empty() {
            while next_idx < windows.len() && !stop() && in_flight.len() < TOP_MAX_INFLIGHT {
                let (w_from, w_to) = windows[next_idx];
                frame.clear();
                crate::proto::top_procs::request_frame(&mut frame, w_from, w_to);
                sub.with_timeout(Some(timeout)).within(REQ_LIMIT).send_pipelined(&frame).map_err(StepErr::from_conn)?;
                in_flight.push_back((w_from, w_to));
                next_idx += 1;
            }
            let Some((w_from, w_to)) = in_flight.pop_front() else { break };
            let raw = match sub.with_timeout(Some(timeout)).within(REQ_LIMIT).recv_pipelined(crate::proto::resp::TOP_PROCS) {
                Ok(raw) => raw,
                Err(e) => {
                    let se = StepErr::from_conn(e);
                    if !se.is_fatal() {
                        drain_pipelined(sub, timeout, crate::proto::resp::TOP_PROCS, in_flight.len())?;
                    }
                    return Err(se);
                }
            };
            p.requests += 1;
            p.bytes = p.bytes.saturating_add(raw.len() as u64);
            let got = match crate::proto::top_procs::parse(&raw) {
                Ok(got) => got,
                Err(e) => {
                    drain_pipelined(sub, timeout, crate::proto::resp::TOP_PROCS, in_flight.len())?;
                    return Err(StepErr::Endpoint(e.to_string()));
                }
            };
            if got.snapshots.len() > TOP_SAFE_COUNT && w_to - w_from > TOP_MIN_SPAN {
                drain_pipelined(sub, timeout, crate::proto::resp::TOP_PROCS, in_flight.len())?;
                span = (span / 2).max(TOP_MIN_SPAN);
                shrink_and_retry = true;
                break;
            }
            if let Err(e) = crate::top_procs::merge_snapshots(&top_dir, &got.snapshots) {
                drain_pipelined(sub, timeout, crate::proto::resp::TOP_PROCS, in_flight.len())?;
                return Err(StepErr::Endpoint(e.to_string()));
            }
            from = w_to;
            st.next_top = w_to;
        }
        if !shrink_and_retry {
            break;
        }
    }

    // If the cold probe proved there are no snapshots after `active_end`,
    // advance the cursor past the trailing empty tail up to `limit`.
    if from >= pull_end && limit > st.next_top && !stop() {
        st.next_top = limit;
    }
    Ok(())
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

/// Where the host's history starts in `[floor, to)` (aligned to the
/// 15-minute boundaries), from a day-by-day look at a few series: None
/// when it has none there.
fn probe_with_timeout(sub: &mut bedside_client::Subscription, timeout: Duration, floor: i64, to: i64, p: &mut Pulled) -> Result<Option<i64>, StepErr> {
    if to <= floor {
        return Ok(None);
    }
    let start = floor.div_euclid(86400) * 86400;
    let f = sub.with_timeout(Some(timeout)).within(REQ_LIMIT).history(start, to, 86400, &PROBE).map_err(StepErr::from_conn)?;
    p.requests += 1;
    Ok(probe_first_in(&f, floor, to))
}

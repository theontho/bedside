use super::*;
use crate::proto::resp;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How often `bedside tail` refreshes `INFO` to pick up live `power_est` updates.
const INFO_REFRESH_S: u64 = 60;
/// Bounded `poll` slice inside `tail` so liveness checks, periodic `INFO`
/// refreshes, and signal handling remain responsive.
const POLL_SLICE: Duration = Duration::from_millis(500);
/// Initial and maximum delay between `bedside tail` reconnect attempts while
/// the daemon is away (ramps 100 -> 200 -> 400 -> 800 -> 1000 ms).
const RECONNECT_MIN_MS: u64 = 100;
const RECONNECT_MAX_MS: u64 = 1000;

fn next_reconnect_ms(cur_ms: u64) -> u64 {
    cur_ms.saturating_mul(2).clamp(RECONNECT_MIN_MS, RECONNECT_MAX_MS)
}

/// How long `tail` waits without any frame from a subscribed daemon before
/// treating the connection as dead (e.g. a silent half-open TCP blackhole)
/// and reconnecting.
fn liveness_timeout(interval_s: u32) -> Duration {
    Duration::from_secs((u64::from(interval_s.max(1)) * 3).max(5))
}

/// Maps each column in [`Cols::query`] to its `(index, scale)` slot in the
/// daemon's current [`proto::Directory`], enabling O(ncols) allocation-free
/// decoding of pushed `LIVE` frames.
struct LiveMap {
    slots: Vec<Option<usize>>,
    scales: Vec<u32>,
}

impl LiveMap {
    fn new(dir: &proto::Directory, cols: &Cols) -> LiveMap {
        let by_name: HashMap<&str, (usize, u32)> = dir.series.iter().enumerate().map(|(i, (name, scale))| (name.as_str(), (i, (*scale).max(1)))).collect();
        let mut slots = Vec::with_capacity(cols.query.len());
        let mut scales = Vec::with_capacity(cols.query.len());
        for name in &cols.query {
            match by_name.get(name.as_str()).copied() {
                Some((idx, sc)) => {
                    slots.push(Some(idx));
                    scales.push(sc);
                }
                None => {
                    slots.push(None);
                    scales.push(1);
                }
            }
        }
        LiveMap { slots, scales }
    }

    /// Extract raw integers in `cols.query` order from a decoded `LIVE`
    /// frame (`proto::NONE` when absent). Returns `true` if at least one
    /// column has a value.
    fn extract(&self, raw: &[i32], out: &mut Vec<i32>) -> bool {
        out.clear();
        let mut any = false;
        for slot in &self.slots {
            let v = slot.and_then(|idx| raw.get(idx).copied()).unwrap_or(proto::NONE);
            any |= v != proto::NONE;
            out.push(v);
        }
        any
    }
}

/// Fast path for `bedside tail -n 1`: when `SUBSCRIBE` already delivered the
/// daemon's latest `LIVE` frame right after `DIRECTORY`, print it directly
/// without issuing an extra `QUERY` RPC, leaving any subsequent buffered frames
/// in `src.pending_frames` for `follow()` to process in arrival order.
pub(super) fn try_print_initial_live(out: &mut dyn Write, src: &mut Source, p: &mut Printer) -> io::Result<Option<i64>> {
    if src.pending_frames.is_empty() || src.live_dir.is_none() {
        return Ok(None);
    }
    let pending = std::mem::take(&mut src.pending_frames);
    let mut raw_vals = Vec::new();
    let mut mapped = Vec::with_capacity(p.cols.query.len());
    let mut live_map = LiveMap::new(src.live_dir.as_ref().expect("live_dir"), &p.cols);
    let mut iter = pending.into_iter();
    let mut first: Option<i64> = None;
    for (ty, payload) in &mut iter {
        match ty {
            resp::DIRECTORY => {
                let dir = proto::decode_directory(&payload).map_err(|_| proto::ConnError::corrupt("directory"))?;
                src.apply_directory(dir);
                p.set_cols(cols_of(src));
                live_map = LiveMap::new(src.live_dir.as_ref().expect("live_dir"), &p.cols);
            }
            resp::LIVE => {
                let lt = proto::decode_live(&payload, &mut raw_vals).map_err(|_| proto::ConnError::corrupt("live sample"))?;
                if live_map.extract(&raw_vals, &mut mapped) {
                    first = Some(lt.secs);
                    break;
                }
            }
            _ => {}
        }
    }
    src.pending_frames = iter.collect();
    let Some(t) = first else {
        return Ok(None);
    };
    write_preamble(out, src, &p.cols, p.style)?;
    let mut vals = Vec::with_capacity(p.cols.query.len());
    let mut cell = String::with_capacity(24);
    let mut line = String::with_capacity(160);
    let mut jbuf = Vec::with_capacity(p.json_row_cap);
    p.print_one(out, t, &mapped, &live_map.scales, &mut vals, &mut cell, &mut line, &mut jbuf)?;
    out.flush()?;
    Ok(Some(t))
}

/// Distinguishes output write errors (such as `BrokenPipe`, which end `tail`
/// immediately) from daemon connection errors (which trigger reconnect).
enum FollowErr {
    Output(io::Error),
    Conn(proto::ConnError),
}

/// Newest Unix-second timestamp among any buffered `LIVE` frames (used to
/// size reconnect gap catch-up in the daemon's own clock domain).
fn latest_pending_live_secs(pending: &[(u8, Vec<u8>)]) -> Option<i64> {
    let mut raw = Vec::new();
    let mut newest: Option<i64> = None;
    for (ty, payload) in pending {
        if *ty == resp::LIVE
            && let Ok(lt) = proto::decode_live(payload, &mut raw)
        {
            newest = Some(newest.map_or(lt.secs, |prev| prev.max(lt.secs)));
        }
    }
    newest
}

struct StreamCtx<'a, 'b> {
    out: &'a mut dyn Write,
    p: &'a mut Printer,
    src: &'a mut Source<'b>,
    live_map: LiveMap,
    last: &'a mut Option<i64>,
    iv: &'a mut i64,
    liveness_override: Option<Duration>,
    last_activity: Instant,
    last_info_req: Instant,
    info_pending: bool,
    raw_vals: Vec<i32>,
    mapped: Vec<i32>,
    vals: Vec<Option<f64>>,
    cell: String,
    line: String,
    jbuf: Vec<u8>,
    dirty: bool,
}

impl StreamCtx<'_, '_> {
    fn refresh_cols(&mut self, rebuild_map: bool) -> Result<bool, FollowErr> {
        let changed = self.p.set_cols(cols_of(self.src));
        if (rebuild_map || changed)
            && let Some(dir) = self.src.live_dir.as_ref()
        {
            self.live_map = LiveMap::new(dir, &self.p.cols);
        }
        if changed && self.p.style == Style::Table {
            writeln!(self.out, "{}", self.p.cols.header()).map_err(FollowErr::Output)?;
            self.dirty = true;
        }
        Ok(changed)
    }

    fn apply_frame(&mut self, ty: u8, payload: &[u8]) -> Result<(), FollowErr> {
        match ty {
            resp::LIVE => {
                let lt = proto::decode_live(payload, &mut self.raw_vals).map_err(|_| FollowErr::Conn(proto::ConnError::corrupt("live sample")))?;
                self.last_activity = Instant::now();
                if self.last.is_some_and(|l| lt.secs <= l) {
                    return Ok(());
                }
                if self.live_map.extract(&self.raw_vals, &mut self.mapped) {
                    *self.last = Some(lt.secs);
                    self.p
                        .print_one(self.out, lt.secs, &self.mapped, &self.live_map.scales, &mut self.vals, &mut self.cell, &mut self.line, &mut self.jbuf)
                        .map_err(FollowErr::Output)?;
                    self.dirty = true;
                }
            }
            resp::DIRECTORY => {
                let dir = proto::decode_directory(payload).map_err(|_| FollowErr::Conn(proto::ConnError::corrupt("directory")))?;
                self.last_activity = Instant::now();
                self.src.apply_directory(dir);
                let changed = self.refresh_cols(true)?;
                // Ask for updated INFO asynchronously when new series appear so
                // interface metadata (`if.<iface>=`) stays current.
                if changed && !self.info_pending {
                    self.src.send_info_req().map_err(|e| FollowErr::Conn(e.into()))?;
                    self.info_pending = true;
                    self.last_info_req = Instant::now();
                }
            }
            resp::INFO => {
                self.last_activity = Instant::now();
                self.info_pending = false;
                self.src.apply_info(payload);
                *self.iv = self.src.interval.max(1) as i64;
                self.refresh_cols(false)?;
            }
            resp::ERR => return Err(FollowErr::Conn(proto::ConnError::from_err_frame(payload))),
            _ => {}
        }
        Ok(())
    }

    fn flush_if_dirty(&mut self) -> Result<(), FollowErr> {
        if self.dirty {
            self.out.flush().map_err(FollowErr::Output)?;
            self.dirty = false;
        }
        Ok(())
    }

    fn run(&mut self) -> Result<(), FollowErr> {
        let pending = std::mem::take(&mut self.src.pending_frames);
        for (ty, payload) in pending {
            self.apply_frame(ty, &payload)?;
        }
        self.flush_if_dirty()?;

        let mut frame_buf = Vec::with_capacity(4096);
        loop {
            while let Some(ty) = self.src.conn.as_mut().expect("live conn").poll_frame_into(&mut frame_buf).map_err(FollowErr::Conn)? {
                self.apply_frame(ty, &frame_buf)?;
            }
            self.flush_if_dirty()?;

            if !self.info_pending && self.last_info_req.elapsed() >= Duration::from_secs(INFO_REFRESH_S) {
                self.src.send_info_req().map_err(|e| FollowErr::Conn(e.into()))?;
                self.info_pending = true;
                self.last_info_req = Instant::now();
            }

            let timeout = self.liveness_override.unwrap_or_else(|| liveness_timeout(self.src.interval));
            let elapsed = self.last_activity.elapsed();
            if elapsed >= timeout {
                return Err(FollowErr::Conn(proto::ConnError::Timeout));
            }
            let wait = (timeout - elapsed).min(POLL_SLICE);
            let cn = self.src.conn.as_mut().expect("live conn");
            match cn.fill(Some(wait)) {
                Ok(proto::Fill::Ready | proto::Fill::WouldBlock) => {}
                Ok(proto::Fill::Eof) => return Err(FollowErr::Conn(cn.eof_error())),
                Err(e) => return Err(FollowErr::Conn(e)),
            }
        }
    }
}

/// `tail`: stream pushed live samples after `last` over the subscribed
/// connection. While the daemon is away (it restarts, or never ran), wait for
/// it with a 100 ms -> 1 s reconnect ramp, catch up any missed gap, and resume
/// streaming.
pub(super) fn follow<'a>(
    out: &mut dyn Write,
    cfg: &'a Config,
    host: Option<&'a str>,
    src: Source<'a>,
    mut p: Printer,
    mut last: Option<i64>,
    liveness_override: Option<Duration>,
) -> io::Result<()> {
    let mut iv = src.interval.max(1) as i64;
    let at = host.unwrap_or(&cfg.socket);
    let mut live = Some(src).filter(Source::is_remote);
    let mut reconnect_ms = RECONNECT_MIN_MS;
    if live.is_none() {
        crate::elog!("no daemon at {at}: waiting for it");
    }
    loop {
        if let Some(mut s) = live.take() {
            let live_map = LiveMap::new(s.live_dir.as_ref().expect("subscribed source has directory"), &p.cols);
            let ncols = p.cols.query.len();
            let jcap = p.json_row_cap;
            let mut ctx = StreamCtx {
                out,
                p: &mut p,
                src: &mut s,
                live_map,
                last: &mut last,
                iv: &mut iv,
                liveness_override,
                last_activity: Instant::now(),
                last_info_req: Instant::now(),
                info_pending: false,
                raw_vals: Vec::with_capacity(64),
                mapped: Vec::with_capacity(ncols),
                vals: Vec::with_capacity(ncols),
                cell: String::with_capacity(24),
                line: String::with_capacity(160),
                jbuf: Vec::with_capacity(jcap),
                dirty: false,
            };
            match ctx.run() {
                Ok(()) => return Ok(()),
                Err(FollowErr::Output(e)) => return Err(e),
                Err(FollowErr::Conn(e)) => {
                    reconnect_ms = RECONNECT_MIN_MS;
                    crate::elog!("lost the daemon at {at} ({}): waiting for it", crate::procs::no_controls(proto::why(&e), ' '));
                }
            }
            continue;
        }

        std::thread::sleep(Duration::from_millis(reconnect_ms));
        reconnect_ms = next_reconnect_ms(reconnect_ms);
        let mut s = match Source::reconnect_subscribed(cfg, host) {
            Ok(s) => s,
            // waiting does not help with these
            Err(e @ (proto::ConnError::Auth(_) | proto::ConnError::Version { .. })) => return Err(e.into()),
            Err(_) => continue,
        };
        iv = s.interval.max(1) as i64;
        reconnect_ms = RECONNECT_MIN_MS;
        // Refresh columns, JSON keys, and power model even when query names are unchanged.
        let changed = p.set_cols(cols_of(&s));
        if changed && p.style == Style::Table {
            writeln!(out, "{}", p.cols.header())?;
            out.flush()?;
        }
        // Catch up any samples missed while disconnected (skipping the RPC
        // when the initial pushed LIVE frame already covers the next tick).
        if let Some(l) = last {
            let pending_t = latest_pending_live_secs(&s.pending_frames);
            if pending_t.is_none_or(|t| t > l + iv) {
                let daemon_now = pending_t.unwrap_or_else(sys::now);
                let from = (l + 1).max(daemon_now - MAX_SAMPLES as i64 * iv);
                let end = daemon_now - daemon_now.rem_euclid(iv) + iv;
                match fetch(&mut s, &p.cols, from, end) {
                    Ok(mut rows) => {
                        rows.drop_le(l);
                        if let Some(t) = rows.last_time() {
                            last = Some(t);
                        }
                        p.print(out, &rows)?;
                    }
                    Err(e) => {
                        reconnect_ms = RECONNECT_MIN_MS;
                        crate::elog!("lost the daemon at {at} ({}): waiting for it", crate::procs::no_controls(proto::why(&e), ' '));
                        continue;
                    }
                }
            }
        }
        live = Some(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::store::TmpDir;

    #[test]
    fn tail_reconnect_delay_ramps_to_one_second() {
        let mut ms = RECONNECT_MIN_MS;
        let mut seq = vec![ms];
        for _ in 0..5 {
            ms = next_reconnect_ms(ms);
            seq.push(ms);
        }
        assert_eq!(seq, [100, 200, 400, 800, 1000, 1000]);
    }

    #[test]
    fn liveness_timeout_scales_with_interval() {
        assert_eq!(liveness_timeout(0), Duration::from_secs(5));
        assert_eq!(liveness_timeout(1), Duration::from_secs(5));
        assert_eq!(liveness_timeout(2), Duration::from_secs(6));
        assert_eq!(liveness_timeout(5), Duration::from_secs(15));
        assert_eq!(liveness_timeout(60), Duration::from_secs(180));
    }

    /// Writer that captures output and stops `show_to(..., follow: true)` with
    /// `BrokenPipe` once `limit` newline-terminated lines have been flushed.
    #[cfg(unix)]
    struct StopAfterLines {
        buf: Vec<u8>,
        limit: usize,
    }

    #[cfg(unix)]
    impl StopAfterLines {
        fn new(limit: usize) -> Self {
            StopAfterLines { buf: Vec::new(), limit }
        }
        fn text(&self) -> String {
            String::from_utf8(self.buf.clone()).unwrap()
        }
    }

    #[cfg(unix)]
    impl Write for StopAfterLines {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if self.buf.iter().filter(|&&b| b == b'\n').count() >= self.limit {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    fn encode_dir_frame(out: &mut Vec<u8>, gen_id: u32, series: &[(&str, u32)]) {
        use crate::codec::Put;
        let at = proto::begin(out, resp::DIRECTORY);
        out.u32le(gen_id);
        out.u16le(series.len() as u16);
        for &(name, scale) in series {
            proto::str16(out, name);
            out.u32le(scale);
        }
        proto::end(out, at);
    }

    #[cfg(unix)]
    fn read_req(c: &mut std::os::unix::net::UnixStream) -> Option<(u8, Vec<u8>)> {
        use std::io::Read;
        let mut head = [0u8; 5];
        if c.read_exact(&mut head).is_err() {
            return None;
        }
        let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]) as usize - 1;
        let mut p = vec![0u8; len];
        c.read_exact(&mut p).ok()?;
        Some((head[4], p))
    }

    /// `tail` streams pushed `LIVE` frames over a single `SUBSCRIBE` connection
    /// (zero per-second `QUERY` RPCs), deduplicates sub-second ticks sharing a
    /// Unix second, handles sparse `NONE` values, and produces bit-for-bit
    /// identical table & NDJSON output to `show` (and matching JSON values).
    #[cfg(unix)]
    #[test]
    fn tail_subscribe_push_matches_show_output_parity() {
        let dir = TmpDir::new("tail-parity");
        let base_t = sys::now();
        let schema: &[(&str, u32)] = &[("cpu", 10), ("load1", 100), ("mem.avail", 1), ("d.sda.r", 1), ("p.pkg", 10)];
        // 4 unique-second samples (tick 2 has sparse NONE for load1 & d.sda.r)
        let samples: Vec<(i64, Vec<i32>)> = vec![
            (base_t - 2, vec![125, 150, 8192, 512, 240]),
            (base_t - 1, vec![250, proto::NONE, 8100, proto::NONE, 310]),
            (base_t, vec![505, 225, 8000, 2048, 455]),
            (base_t + 1, vec![100, 110, 8192, 0, 180]),
        ];

        // 1) Collect reference `show` output (Table, Ndjson, Json) via QUERY (1-conn Source::open).
        let run_show = |tag: &str, style: Style| -> String {
            let sock = std::path::PathBuf::from(format!("/tmp/bs-tail-ref-{}-{tag}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock);
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let s_clone = samples.clone();
            let srv = std::thread::spawn(move || {
                let (mut c, _) = listener.accept().unwrap();
                while let Some((ty, p)) = read_req(&mut c) {
                    let mut b = Vec::new();
                    match ty {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\n"),
                        proto::req::SUBSCRIBE => encode_dir_frame(&mut b, 1, schema),
                        proto::req::QUERY => {
                            let q = proto::decode_query(&p).unwrap();
                            let names: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                            let mut res = crate::store::QueryResult::new(&names, q.start, q.stop, q.step.max(1), "raw");
                            for (si, &name) in names.iter().enumerate() {
                                if let Some(di) = schema.iter().position(|(sn, _)| *sn == name) {
                                    res.series[si].scale = schema[di].1;
                                    for (st, vals) in &s_clone {
                                        if *st >= q.start && *st < q.stop && vals[di] != proto::NONE {
                                            let bi = ((*st - q.start) / q.step.max(1) as i64) as usize;
                                            if let Some(a) = res.series[si].aggs.get_mut(bi) {
                                                a.add_raw(i64::from(vals[di]));
                                                a.add_secs(1);
                                            }
                                        }
                                    }
                                }
                            }
                            proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        }
                        other => panic!("unexpected req {other}"),
                    }
                    let _ = c.write_all(&b);
                }
            });
            let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
            let mut out = Vec::new();
            let until = (base_t + 1).to_string();
            show_to(&mut out, &cfg, None, Opts { n: 4, follow: false, until: Some(&until), style }).unwrap();
            let _ = std::fs::remove_file(&sock);
            srv.join().unwrap();
            String::from_utf8(out).unwrap()
        };

        let ref_table = run_show("tbl", Style::Table);
        let ref_ndjson = run_show("ndj", Style::Ndjson);
        let ref_json = run_show("js", Style::Json);

        // 2) Run `tail -n 1` against a push-only mock daemon (must make ONLY 1
        //    connection and 0 QUERY requests) and compare exact parity!
        for (tag, style, expected, line_limit) in [
            ("tail-tbl", Style::Table, &ref_table, 6usize), // header + date + 4 rows
            ("tail-ndj", Style::Ndjson, &ref_ndjson, 4usize),
        ] {
            let sock = std::path::PathBuf::from(format!("/tmp/bs-{}-{tag}.sock", std::process::id()));
            let _ = std::fs::remove_file(&sock);
            let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
            let s_clone = samples.clone();
            let srv = std::thread::spawn(move || {
                let (mut c, _) = listener.accept().unwrap();
                let mut reqs = Vec::new();
                while let Some((ty, _)) = read_req(&mut c) {
                    reqs.push(ty);
                    let mut b = Vec::new();
                    match ty {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=0.1\n"),
                        proto::req::SUBSCRIBE => {
                            encode_dir_frame(&mut b, 1, schema);
                            // Immediate latest sample (s_clone[0]) written in same flush
                            proto::live_frame(&mut b, s_clone[0].0 * 1000 + 50, s_clone[0].1.iter().copied());
                            // Duplicate sub-second tick in the same second (must be skipped!)
                            proto::live_frame(&mut b, s_clone[0].0 * 1000 + 250, s_clone[0].1.iter().copied());
                            // Remaining pushed live samples
                            for (t, vals) in &s_clone[1..] {
                                proto::live_frame(&mut b, t * 1000 + 100, vals.iter().copied());
                                // Another sub-second tick in same second (must be skipped!)
                                proto::live_frame(&mut b, t * 1000 + 500, vals.iter().copied());
                            }
                        }
                        proto::req::QUERY => panic!("tail -n 1 with immediate LIVE must not send QUERY"),
                        other => panic!("unexpected req {other}"),
                    }
                    if c.write_all(&b).is_err() {
                        break;
                    }
                }
                reqs
            });
            let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
            let mut out = StopAfterLines::new(line_limit);
            let err = show_to(&mut out, &cfg, None, Opts { n: 1, follow: true, until: None, style }).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
            let _ = std::fs::remove_file(&sock);
            let reqs = srv.join().unwrap();
            assert_eq!(reqs, vec![proto::auth::req::HELLO, proto::req::INFO, proto::req::SUBSCRIBE]);
            assert_eq!(&out.text(), expected, "exact parity mismatch for {tag}");
        }

        // Verify JSON parity: parsed JSON samples match NDJSON lines from tail.
        let parsed_json = json::parse(&ref_json).unwrap();
        let json_samples = parsed_json.get("samples").and_then(json::Value::as_arr).unwrap();
        let ndj_lines: Vec<json::Value> = ref_ndjson.lines().map(|l| json::parse(l).unwrap()).collect();
        assert_eq!(json_samples, &ndj_lines);

        // 3) Run `tail -n 2` (backfill 2 rows via 1 QUERY + preserve interleaved
        //    LIVE frames + stream remaining 2 rows without duplicates or gaps).
        let sock = std::path::PathBuf::from(format!("/tmp/bs-tail-n2-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let s_clone = samples.clone();
        let srv = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let mut query_count = 0usize;
            while let Some((ty, p)) = read_req(&mut c) {
                let mut b = Vec::new();
                match ty {
                    proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                    proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\n"),
                    proto::req::SUBSCRIBE => {
                        encode_dir_frame(&mut b, 1, schema);
                        // Send initial LIVE for sample[1] (will overlap with -n 2 backfill)
                        proto::live_frame(&mut b, s_clone[1].0 * 1000, s_clone[1].1.iter().copied());
                    }
                    proto::req::QUERY => {
                        query_count += 1;
                        let q = proto::decode_query(&p).unwrap();
                        let names: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                        let mut res = crate::store::QueryResult::new(&names, q.start, q.stop, q.step.max(1), "raw");
                        for (si, &name) in names.iter().enumerate() {
                            if let Some(di) = schema.iter().position(|(sn, _)| *sn == name) {
                                res.series[si].scale = schema[di].1;
                                for (st, vals) in &s_clone[..2] {
                                    if *st >= q.start && *st < q.stop && vals[di] != proto::NONE {
                                        let bi = ((*st - q.start) / q.step.max(1) as i64) as usize;
                                        if let Some(a) = res.series[si].aggs.get_mut(bi) {
                                            a.add_raw(i64::from(vals[di]));
                                            a.add_secs(1);
                                        }
                                    }
                                }
                            }
                        }
                        // Push sample[2] BEFORE COMPACT (interleaved!) and sample[3] AFTER COMPACT
                        proto::live_frame(&mut b, s_clone[2].0 * 1000, s_clone[2].1.iter().copied());
                        proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        proto::live_frame(&mut b, s_clone[3].0 * 1000, s_clone[3].1.iter().copied());
                    }
                    other => panic!("unexpected req {other}"),
                }
                if c.write_all(&b).is_err() {
                    break;
                }
            }
            query_count
        });
        let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
        let mut out = StopAfterLines::new(4);
        let err = show_to(&mut out, &cfg, None, Opts { n: 2, follow: true, until: None, style: Style::Ndjson }).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        let _ = std::fs::remove_file(&sock);
        assert_eq!(srv.join().unwrap(), 1, "only 1 initial backfill QUERY");
        assert_eq!(out.text(), ref_ndjson, "tail -n 2 + interleaved LIVE matches reference exactly");
    }

    /// Mid-stream `DIRECTORY` updates rebuild `Cols` & `LiveMap`, emit an
    /// updated table header, and trigger an async `INFO` refresh (applying new
    /// interface filters & `power_method=model` without opening another socket).
    #[cfg(unix)]
    #[test]
    fn tail_handles_midstream_directory_and_async_info_updates() {
        let dir = TmpDir::new("tail-dir-update");
        let sock = std::path::PathBuf::from(format!("/tmp/bs-tail-dir-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let t0 = 1_800_000_000i64;
        let srv = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let mut info_calls = 0usize;
            while let Some((ty, _)) = read_req(&mut c) {
                let mut b = Vec::new();
                match ty {
                    proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                    proto::req::INFO => {
                        info_calls += 1;
                        if info_calls == 1 {
                            proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\n");
                        } else {
                            // Updated INFO after DIRECTORY change: mark wg0 as vpn and enable power model
                            proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\nif.wg0=vpn\npower_method=model\n");
                            // Push tick 3 after INFO update
                            proto::live_frame(&mut b, (t0 + 2) * 1000, [300, 2048, 99999, 120, 75, 55, 80].into_iter());
                        }
                    }
                    proto::req::SUBSCRIBE => {
                        // Initial directory: only cpu
                        encode_dir_frame(&mut b, 1, &[("cpu", 10)]);
                        proto::live_frame(&mut b, t0 * 1000, [100].into_iter());
                        // Mid-stream DIRECTORY adds NIC (eth0 + wg0), power, and GPU
                        encode_dir_frame(&mut b, 2, &[("cpu", 10), ("n.eth0.rx", 1), ("n.wg0.rx", 1), ("p.sys", 10), ("g0.pw", 1), ("g0.t", 1), ("g0.u", 1)]);
                        proto::live_frame(&mut b, (t0 + 1) * 1000, [200, 1024, 50000, 95, 60, 50, 70].into_iter());
                    }
                    other => panic!("unexpected req {other}"),
                }
                if c.write_all(&b).is_err() {
                    break;
                }
            }
            info_calls
        });
        let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
        // header1 + date + row1 + header2 (DIRECTORY) + row2 + header3 (INFO filtered wg0) + row3 = 7 lines
        let mut out = StopAfterLines::new(7);
        let err = show_to(&mut out, &cfg, None, Opts { n: 1, follow: true, until: None, style: Style::Table }).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        let _ = std::fs::remove_file(&sock);
        assert_eq!(srv.join().unwrap(), 2, "expected initial INFO + async INFO after DIRECTORY change");
        let text = out.text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 7, "{text}");
        // Header re-printed when columns changed
        assert!(lines[0].starts_with("time ") && lines[3].starts_with("time ") && lines[5].starts_with("time "), "{text}");
        // Tick 3: eth0 = 2.0 MB/s (wg0=99999 excluded by async INFO!), p.sys = ≈12 (model), gpu = 75/55/80
        assert!(lines[6].contains("2.0/-"), "wg0 vpn should be filtered out after async INFO: {}", lines[6]);
        assert!(lines[6].contains("≈12"), "power_method=model should apply: {}", lines[6]);
        assert!(lines[6].ends_with("75/55/80"), "gpu should appear after DIRECTORY update: {}", lines[6]);
    }

    /// After a daemon disconnect, `tail` reconnects on a single subscribed
    /// connection, catches up the missed gap via `QUERY`, and resumes streaming
    /// pushed `LIVE` frames with zero gaps and zero duplicates.
    #[cfg(unix)]
    #[test]
    fn tail_reconnect_catches_up_missed_gap() {
        let dir = TmpDir::new("tail-gap");
        let sock = std::path::PathBuf::from(format!("/tmp/bs-tail-gap-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let t0 = 1_800_000_000i64;
        let schema: &[(&str, u32)] = &[("cpu", 10)];
        let srv = std::thread::spawn(move || {
            // Connection 1: sends t0 and t0+1, then drops (EOF)
            {
                let (mut c, _) = listener.accept().unwrap();
                while let Some((ty, _)) = read_req(&mut c) {
                    let mut b = Vec::new();
                    match ty {
                        proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                        proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\n"),
                        proto::req::SUBSCRIBE => {
                            encode_dir_frame(&mut b, 1, schema);
                            proto::live_frame(&mut b, t0 * 1000, [100].into_iter());
                            proto::live_frame(&mut b, (t0 + 1) * 1000, [110].into_iter());
                            let _ = c.write_all(&b);
                            break;
                        }
                        other => panic!("unexpected req on conn1: {other}"),
                    }
                    let _ = c.write_all(&b);
                }
            }
            // Connection 2: sends LIVE(t0+5), answers gap catch-up QUERY for t0+2..=t0+5, then pushes LIVE(t0+6)
            let (mut c, _) = listener.accept().unwrap();
            let mut gap_queries = 0usize;
            while let Some((ty, p)) = read_req(&mut c) {
                let mut b = Vec::new();
                match ty {
                    proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                    proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\n"),
                    proto::req::SUBSCRIBE => {
                        encode_dir_frame(&mut b, 1, schema);
                        proto::live_frame(&mut b, (t0 + 5) * 1000, [150].into_iter());
                    }
                    proto::req::QUERY => {
                        gap_queries += 1;
                        let q = proto::decode_query(&p).unwrap();
                        let names: Vec<&str> = q.names.iter().map(|s| std::str::from_utf8(s).unwrap()).collect();
                        let mut res = crate::store::QueryResult::new(&names, q.start, q.stop, q.step.max(1), "raw");
                        res.series[0].scale = 10;
                        for dt in 2..=5i64 {
                            let st = t0 + dt;
                            if st >= q.start && st < q.stop {
                                let bi = ((st - q.start) / q.step.max(1) as i64) as usize;
                                if let Some(a) = res.series[0].aggs.get_mut(bi) {
                                    a.add_raw(100 + dt * 10);
                                    a.add_secs(1);
                                }
                            }
                        }
                        proto::history_frame(&mut b, &res, Some(&q.names)).unwrap();
                        // Push next live tick right after the catch-up answer
                        proto::live_frame(&mut b, (t0 + 6) * 1000, [160].into_iter());
                    }
                    other => panic!("unexpected req on conn2: {other}"),
                }
                if c.write_all(&b).is_err() {
                    break;
                }
            }
            gap_queries
        });

        let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
        let mut out = StopAfterLines::new(7);
        let err = show_to(&mut out, &cfg, None, Opts { n: 1, follow: true, until: None, style: Style::Ndjson }).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        let _ = std::fs::remove_file(&sock);
        assert_eq!(srv.join().unwrap(), 1, "expected 1 gap catch-up query on reconnect");

        let got: Vec<(i64, f64)> = out
            .text()
            .lines()
            .map(|l| {
                let v = json::parse(l).unwrap();
                (v.get("unix").and_then(json::Value::as_f64).unwrap() as i64, v.get("cpu").and_then(json::Value::as_f64).unwrap())
            })
            .collect();
        let want: Vec<(i64, f64)> = (0..=6).map(|dt| (t0 + dt, 10.0 + dt as f64)).collect();
        assert_eq!(got, want, "every sample t0..=t0+6 printed once in strict order");
    }

    /// A silent half-open blackhole (socket stays open, zero bytes sent) is
    /// detected within the liveness timeout and triggers clean reconnect
    /// (tested with a short 80 ms timeout so unit tests finish in <250 ms).
    #[cfg(unix)]
    #[test]
    fn tail_detects_silent_blackhole_within_liveness_timeout() {
        let dir = TmpDir::new("tail-blackhole");
        let sock = std::path::PathBuf::from(format!("/tmp/bs-tail-bh-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let t0 = 1_800_000_000i64;
        let schema: &[(&str, u32)] = &[("cpu", 10)];
        let srv = std::thread::spawn(move || {
            // Connection 1: send DIRECTORY + 1 LIVE, then hold the socket open silently!
            let (mut c1, _) = listener.accept().unwrap();
            while let Some((ty, _)) = read_req(&mut c1) {
                let mut b = Vec::new();
                match ty {
                    proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                    proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\n"),
                    proto::req::SUBSCRIBE => {
                        encode_dir_frame(&mut b, 1, schema);
                        proto::live_frame(&mut b, t0 * 1000, [100].into_iter());
                        let _ = c1.write_all(&b);
                        break;
                    }
                    other => panic!("unexpected req on blackhole conn1: {other}"),
                }
                let _ = c1.write_all(&b);
            }
            let blackhole_start = Instant::now();
            // Keep `c1` alive (open, silent) while waiting for `tail` to time out and reconnect!
            let (mut c2, _) = listener.accept().unwrap();
            let detected = blackhole_start.elapsed();
            while let Some((ty, _)) = read_req(&mut c2) {
                let mut b = Vec::new();
                match ty {
                    proto::auth::req::HELLO => proto::auth::challenge_frame(&mut b, proto::auth::Mode::Off, None),
                    proto::req::INFO => proto::frame(&mut b, resp::INFO, b"host=mock\nproto=4\ninterval=1\n"),
                    proto::req::SUBSCRIBE => {
                        encode_dir_frame(&mut b, 1, schema);
                        // t0 + 1 <= t0 + iv -> skips gap query and prints immediately
                        proto::live_frame(&mut b, (t0 + 1) * 1000, [200].into_iter());
                    }
                    other => panic!("unexpected req on conn2: {other}"),
                }
                if c2.write_all(&b).is_err() {
                    break;
                }
            }
            drop(c1);
            detected
        });

        let cfg = Config { data_dir: dir.0.clone(), socket: sock.to_string_lossy().into_owned(), interval: 1, ..Config::default() };
        let mut out = StopAfterLines::new(2);
        let err = show_to_with_liveness(&mut out, &cfg, None, Opts { n: 1, follow: true, until: None, style: Style::Ndjson }, Some(Duration::from_millis(80)))
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        let _ = std::fs::remove_file(&sock);
        let detected = srv.join().unwrap();
        assert!(
            detected >= Duration::from_millis(60) && detected < Duration::from_secs(2),
            "expected ~80ms blackhole detection (+100ms initial reconnect), got {detected:?}"
        );
        let text = out.text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"cpu\":10") && lines[1].contains("\"cpu\":20"), "{text}");
    }
}

//! OpenCode: its sessions live in a SQLite database
//! (`$XDG_DATA_HOME/opencode/opencode.db`, or `opencode-<channel>.db`), in
//! WAL mode, written by every OpenCode process of the user.
//!
//! The database is read with the `sqlite3` command-line shell, never written:
//! - the real SQLite engine reads the WAL and takes the reader locks, so a
//!   database that OpenCode is writing reads as its last committed state;
//! - it is opened with `-readonly` (and, when no process has it open, as
//!   `immutable`, so no `-wal`/`-shm` file is created next to it; the result
//!   is kept only if the database did not change meanwhile), with a
//!   busy timeout, `-bail`, `-init /dev/null` (no `~/.sqliterc`) and an
//!   empty environment;
//! - the shell runs in the background: a pass starts it and a later pass
//!   collects its output (a stuck one is killed after 10 s), so the daemon's
//!   sampling never waits for it;
//! - it runs only when the database or its `-wal` changed (size or mtime), so
//!   an idle OpenCode costs two `stat`s per pass.
//!
//! Only ids, the session's directory and title, the model, token counts,
//! cost and times are selected; message text never leaves SQLite.
//!
//! Schema (OpenCode 2.x, `session_message` and `session_v2`; 1.x: `message`
//! and `session`): an assistant message's JSON `data` holds `tokens`
//! (`input` without cache, `output` without reasoning, `reasoning`,
//! `cache.read`, `cache.write`), `cost` (USD, as OpenCode computed it),
//! `model.id` (1.x: `modelID`, `path.cwd`) and `time.completed` (ms). A
//! message counts once, when it is completed: the cursor is the latest
//! completion time counted, each query looks 5 minutes back from it (two
//! OpenCode processes commit in any order) and skips the ids it has counted.
//! Rows not updated since then are passed over by `time_updated` before
//! their JSON is read: the JSON holds the message text (hundreds of MB after
//! a busy day), and an OpenCode at work changes the database every pass.
use super::mtime_ns;
use super::parse::Usage;
use crate::sys::FileExt;
#[cfg(unix)]
use crate::sys::MetadataExt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Re-read this far back from the cursor (ids already counted are skipped).
pub const LOOKBACK_MS: i64 = 5 * 60_000;
/// A message is looked for if it was created at most this long before the
/// cursor (an index range; a reply can run for hours).
const CREATED_LOOKBACK_MS: i64 = 24 * 3_600_000;
/// A completed message's `time_updated` is never earlier than its
/// `time.completed` (both are OpenCode's clock at the write; seen 0 to 53 ms
/// apart): the query skips rows updated more than this before its bound.
const UPDATED_SLACK_MS: i64 = 60_000;
/// Sessions with a message (a prompt, a response, an idle marker) updated
/// in this window are reported as active, with whether their turn is open:
/// as long as an open turn counts as working (`OPEN_SECS`).
const ACTIVE_MS: i64 = super::OPEN_SECS * 1000;
/// Messages per query; a full batch queries again at the next pass.
pub const BATCH: usize = 2000;
const BUSY_MS: u32 = 250;
const JOB_TIMEOUT_NS: u64 = 10_000_000_000;
/// After a failure (locked, unreadable, a schema it does not know)
const RETRY_SECS: i64 = 15;
const MAX_OUT: u64 = 64 << 20;
/// Read the database through a memory map, not a `pread` per page: a query
/// touches tens of MB of pages, already in the page cache. Its output row
/// (the size) has no `M`/`A` tag, and one column, so it is skipped.
const MMAP_SQL: &str = "PRAGMA mmap_size=1073741824;\n";
/// ASCII unit and record separators (`sqlite3 -ascii`)
const US: u8 = 0x1f;
const RS: u8 = 0x1e;

/// The tables and columns found (`None` until probed).
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    /// messages: `session_message` (2.x, with a `type` column) or `message`
    msg: &'static str,
    typed: bool,
    /// sessions: `session_v2` or `session`, and which optional columns it has
    ses: Option<&'static str>,
    dir: bool,
    parent: bool,
    title: bool,
}

/// A completed assistant message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Msg {
    pub id: String,
    pub session: String,
    pub parent: String,
    pub cwd: String,
    pub title: String,
    pub model: String,
    pub completed_ms: i64,
    pub usage: Usage,
}

/// A session with a message updated recently (it may still be streaming).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Active {
    pub session: String,
    pub parent: String,
    pub cwd: String,
    pub title: String,
    pub updated_ms: i64,
    /// its newest message leaves the turn open (see `query_sql`)
    pub open: bool,
}

#[derive(Default, Debug)]
pub struct Found {
    pub msgs: Vec<Msg>,
    pub active: Vec<Active>,
}

/// What identifies a version of the database: (mtime ns, size) of the file
/// and of its `-wal`.
type Sig = (i128, u64, i128, u64);

/// (completion time in ms, message id) of the messages counted near the
/// cursor.
pub type Counted = Vec<(i64, String)>;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    Probe,
    Query,
}

struct Job {
    child: Child,
    out: File,
    err: File,
    step: Step,
    sig: Sig,
    /// opened as immutable: valid only if nobody opened or wrote the
    /// database while it ran
    immutable: bool,
    started_ns: u64,
}

impl Drop for Job {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// One OpenCode database.
pub struct Db {
    pub path: PathBuf,
    /// latest completion time counted (ms), and the ids counted in the
    /// LOOKBACK_MS before it (persisted in the state file)
    pub cursor: i64,
    pub ids: Counted,
    /// (completion time, id) of the last row of a full batch: the next
    /// query continues after it
    after: Option<(i64, String)>,
    done_sig: Option<Sig>,
    schema: Option<Schema>,
    job: Option<Job>,
    more: bool,
    retry_at: i64,
    fails: u32,
    /// scratch directory for the shell's output (unlinked files)
    tmp: PathBuf,
    pub queries: u64,
    pub errors: u64,
    pub last_err: String,
    /// its directory is watched: stat'ed only when an event names the
    /// database or its -wal (`poke`), and every `RESYNC_SECS`
    pub watched: bool,
    pub poke: bool,
    next_sig: i64,
    /// stats made (the tracker's `fs_ops`)
    pub fs_ops: u64,
}

/// A watched database's files are stat'ed this often without an event.
const RESYNC_SECS: i64 = 1800;

fn wal_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push("-wal");
    PathBuf::from(s)
}

/// The `sqlite3` shell: on $PATH, or where macOS and the package managers
/// put it (a service may run with a short PATH).
pub fn sqlite3() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    for d in ["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin", "/opt/local/bin"] {
        dirs.push(PathBuf::from(d));
    }
    #[cfg(windows)]
    return dirs.into_iter().map(|d| d.join("sqlite3.exe")).find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file()));
    #[cfg(unix)]
    return dirs.into_iter().map(|d| d.join("sqlite3")).find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0));
}

/// `path` as an SQLite URI with `immutable=1` (no locks, no -wal or -shm).
fn immutable_uri(p: &Path) -> String {
    let mut s = String::from("file:");
    for &b in p.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"/._-~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s + "?immutable=1"
}

/// A text column of the output, with the separators replaced (titles and
/// paths are free text).
fn clean(expr: &str) -> String {
    format!("replace(replace({expr},char(30),' '),char(31),' ')")
}

pub const PROBE_SQL: &str = "SELECT m.name, p.name FROM sqlite_master m JOIN pragma_table_info(m.name) p \
     WHERE m.type = 'table' AND m.name IN ('session_message','session_v2','message','session');";

/// The schema from the probe's rows (table, column): `None` when no message
/// table with the columns needed is there (an empty or unknown database).
pub fn schema_of(rows: &[Vec<String>]) -> Option<Schema> {
    let has = |t: &str, c: &str| rows.iter().any(|r| r.len() == 2 && r[0] == t && r[1] == c);
    let full = |t: &str| ["id", "session_id", "time_created", "data"].iter().all(|c| has(t, c));
    let (msg, typed, ses) = if full("session_message") {
        ("session_message", has("session_message", "type"), "session_v2")
    } else if full("message") {
        ("message", false, "session")
    } else {
        return None;
    };
    let ses = has(ses, "id").then_some(ses);
    let col = |c: &str| ses.is_some_and(|s| has(s, c));
    Some(Schema { msg, typed, ses, dir: col("directory"), parent: col("parent_id"), title: col("title") })
}

/// The query: completed assistant messages from `lo` (ms) in completion
/// order (after `after`, the (completion time, id) of the last row of a full
/// batch, when paging), then the sessions with a message of any kind (a
/// prompt alone opens a turn, an idle marker closes it) updated since
/// `active_lo`.
pub fn query_sql(s: &Schema, lo: i64, after: Option<&(i64, String)>, active_lo: i64) -> String {
    let created_lo = lo.min(after.map_or(lo, |a| a.0)) - CREATED_LOOKBACK_MS;
    let x = |p: &str| format!("json_extract(m.d,'$.{p}')");
    let scol = |on: bool, c: &str| if on && s.ses.is_some() { clean(&format!("s.{c}")) } else { "NULL".to_string() };
    let join = match s.ses {
        Some(t) => format!("LEFT JOIN \"{t}\" s ON s.id = m.session_id"),
        None => String::new(),
    };
    let (typ, role) = if s.typed { ("AND type = 'assistant'", String::new()) } else { ("", format!("AND {} = 'assistant'", x("role"))) };
    // the message kinds that open or close a turn (other 2.x types: system,
    // compaction, model switch are passed over)
    let turn_kinds = if s.typed { "AND type IN ('user','synthetic','assistant','idle')" } else { "" };
    let dir = if s.dir && s.ses.is_some() { "s.directory" } else { "NULL" };
    // invalid JSON reads as {} (json_extract would fail the whole query)
    let cte = |cols: &str, cond: &str| {
        format!(
            "WITH m AS (SELECT id, session_id, {cols} CASE WHEN json_valid(data) THEN data ELSE '{{}}' END AS d FROM \"{}\" WHERE time_created >= {created_lo} {cond} {typ})",
            s.msg
        )
    };
    let c = x("time.completed");
    // OpenCode stamps time_updated on every write of a row, so a message
    // completed at or after the lower bound was updated after it too: rows
    // older than that are skipped before their JSON (most of the file:
    // message text) is read
    let updated_lo = after.map_or(lo, |a| a.0) - UPDATED_SLACK_MS;
    let from = match after {
        Some((t, id)) => format!("({c} > {t} OR ({c} = {t} AND m.id > '{}'))", id.replace('\'', "''")),
        None => format!("{c} >= {lo}"),
    };
    // whether the session's newest message leaves its turn open: a prompt
    // (`user`, or 2.x's `synthetic` continuation) not answered yet, or a
    // response still running (no completion time: it streams or its tools
    // run) or that called tools (the next step follows); 2.x ends the
    // loop with an `idle` message. Other 2.x types (system, compaction,
    // model switch) are passed over.
    let open = {
        let y = |p: &str| format!("json_extract(l.d,'$.{p}')");
        let assistant = format!("({} IS NULL AND ({} IS NULL OR {} = 'tool-calls'))", y("error"), y("time.completed"), y("finish"));
        let kind = if s.typed { "l.type".to_string() } else { y("role") };
        format!(
            "(SELECT CASE {kind} WHEN 'assistant' THEN {assistant} WHEN 'idle' THEN 0 ELSE 1 END FROM \
             (SELECT {}, CASE WHEN json_valid(data) THEN data ELSE '{{}}' END AS d FROM \"{}\" WHERE session_id = m.session_id {turn_kinds} \
             ORDER BY time_created DESC, id DESC LIMIT 1) l)",
            if s.typed { "type" } else { "NULL AS type" },
            s.msg
        )
    };
    format!(
        "{} SELECT 'M', m.id, m.session_id, {}, {}, {}, CAST({} AS INTEGER), {}, {}, {}, {}, {}, {}, {} FROM m {join} \
         WHERE {from} {role} ORDER BY 7, 2 LIMIT {BATCH};\n\
         WITH m AS (SELECT session_id, time_updated AS u, CASE WHEN json_valid(data) THEN data ELSE '{{}}' END AS d FROM \"{}\" \
         WHERE time_created >= {created_lo} AND time_updated >= {active_lo} {turn_kinds}) \
         SELECT 'A', m.session_id, {}, {}, {}, max(m.u), {open} FROM m {join} GROUP BY m.session_id;",
        cte("", &format!("AND time_updated >= {updated_lo}")),
        scol(s.parent, "parent_id"),
        clean(&format!("coalesce({}, {dir})", x("path.cwd"))),
        scol(s.title, "title"),
        x("time.completed"),
        clean(&format!("coalesce({}, {})", x("model.id"), x("modelID"))),
        x("tokens.input"),
        x("tokens.output"),
        x("tokens.reasoning"),
        x("tokens.cache.read"),
        x("tokens.cache.write"),
        x("cost"),
        // a message streaming for hours stays active (time_created keeps
        // the index range)
        s.msg,
        scol(s.parent, "parent_id"),
        // prompts and idle markers carry no cwd (1.x: only responses do)
        clean(&format!("coalesce(max({}), {dir})", x("path.cwd"))),
        scol(s.title, "title"),
    )
}

/// Rows and columns of `sqlite3 -ascii` output.
pub fn split_rows(out: &[u8]) -> Vec<Vec<String>> {
    out.split(|&b| b == RS)
        .filter(|r| !r.is_empty() && *r != b"\n")
        .map(|r| r.split(|&b| b == US).map(|c| String::from_utf8_lossy(c).into_owned()).collect())
        .collect()
}

fn int(s: &str) -> i64 {
    s.parse::<i64>().ok().or_else(|| s.parse::<f64>().ok().filter(|x| x.is_finite()).map(|x| x as i64)).unwrap_or(0)
}

fn tok(s: &str) -> u64 {
    int(s).clamp(0, 1_000_000_000_000_000) as u64
}

/// The query's rows: messages (with the model's cost when OpenCode did not
/// record one) and active sessions. Rows of another shape are skipped.
pub fn parse_rows(rows: &[Vec<String>]) -> Found {
    let mut f = Found::default();
    let short = |s: &str, n: usize| crate::sys::str_prefix(s, n).to_string();
    for r in rows {
        match r.first().map(String::as_str) {
            Some("M") if r.len() == 14 => {
                let (inp, out, reason) = (tok(&r[8]), tok(&r[9]), tok(&r[10]));
                // OpenCode's output excludes reasoning; ours includes it
                let mut u = Usage {
                    inp,
                    out: out + reason,
                    cache_r: tok(&r[11]),
                    cache_w: tok(&r[12]),
                    reason,
                    cost: r[13].parse::<f64>().ok().filter(|c| c.is_finite() && *c >= 0.0),
                };
                let model = short(&r[7], 200);
                if u.cost.is_none() {
                    u.cost = super::prices::estimate(&model, &u, 0, false);
                }
                f.msgs.push(Msg {
                    id: short(&r[1], 200),
                    session: short(&r[2], 200),
                    parent: short(&r[3], 200),
                    cwd: short(&r[4], 1024),
                    title: short(&r[5], 200),
                    completed_ms: int(&r[6]),
                    model,
                    usage: u,
                });
            }
            Some("A") if r.len() == 7 => f.active.push(Active {
                session: short(&r[1], 200),
                parent: short(&r[2], 200),
                cwd: short(&r[3], 1024),
                title: short(&r[4], 200),
                updated_ms: int(&r[5]),
                open: r[6] == "1",
            }),
            _ => {}
        }
    }
    f
}

impl Db {
    pub fn new(path: PathBuf, tmp: PathBuf) -> Db {
        Db {
            path,
            cursor: 0,
            ids: Vec::new(),
            after: None,
            done_sig: None,
            schema: None,
            job: None,
            more: false,
            retry_at: 0,
            fails: 0,
            tmp,
            queries: 0,
            errors: 0,
            last_err: String::new(),
            watched: false,
            poke: false,
            next_sig: 0,
            fs_ops: 0,
        }
    }

    /// A query is running, or one is due at `now` (a full batch, or a
    /// change not read yet).
    pub fn pending(&self, now: i64) -> bool {
        self.job.is_some() || (now >= self.retry_at && self.sig().is_some_and(|s| self.more || Some(s) != self.done_sig))
    }

    /// `sig`, unless the database is watched and no event named it: then
    /// as it was.
    fn sig_now(&mut self, now: i64) -> Option<Sig> {
        if self.watched && !self.poke && !self.more && now < self.next_sig && self.done_sig.is_some() {
            return self.done_sig;
        }
        self.poke = false;
        self.next_sig = now + RESYNC_SECS;
        self.fs_ops += 2;
        self.sig()
    }

    fn sig(&self) -> Option<Sig> {
        let m = std::fs::metadata(&self.path).ok()?;
        if !m.is_file() {
            return None;
        }
        let w = std::fs::metadata(wal_path(&self.path)).ok();
        Some((mtime_ns(&m), m.len(), w.as_ref().map_or(0, mtime_ns), w.map_or(0, |w| w.len())))
    }

    /// Block until the running query ends (tests and `bench-agents`).
    pub fn wait(&mut self) {
        if let Some(j) = &mut self.job {
            let _ = j.child.wait();
        }
    }

    /// Collect a finished query and start the next one when the database
    /// changed (or a batch was full). `now` in seconds; `retention` bounds
    /// the first read. Returns what a finished query found.
    pub fn step(&mut self, now: i64, retention: i64) -> Option<Found> {
        if self.cursor == 0 {
            self.cursor = (now - retention) * 1000;
        }
        let mut found = None;
        if let Some(j) = &mut self.job {
            match j.child.try_wait() {
                Ok(None) if crate::sys::mono_ns() - j.started_ns < JOB_TIMEOUT_NS => return None,
                Ok(Some(st)) if st.success() => {
                    let j = self.job.take()?;
                    self.fails = 0;
                    // an immutable read takes no locks: if OpenCode opened
                    // or wrote the database meanwhile, the snapshot may be
                    // torn; drop it and read again with a plain open
                    if j.immutable && (self.sig() != Some(j.sig) || !self.unopened()) {
                        self.done_sig = None;
                        return None;
                    }
                    let out = read_all(&j.out);
                    let rows = split_rows(&out);
                    match j.step {
                        Step::Probe => {
                            self.schema = schema_of(&rows);
                            if self.schema.is_none() {
                                // nothing to read until the database changes
                                self.done_sig = Some(j.sig);
                            }
                        }
                        Step::Query => {
                            self.done_sig = Some(j.sig);
                            found = Some(self.take(parse_rows(&rows)));
                        }
                    }
                }
                _ => {
                    // failed (locked, unreadable, schema changed) or stuck
                    let j = self.job.take()?;
                    let e = read_all(&j.err);
                    self.last_err = crate::sys::str_prefix(String::from_utf8_lossy(&e).trim(), 200).to_string();
                    if self.last_err.is_empty() {
                        self.last_err = "sqlite3 failed or timed out".into();
                    }
                    drop(j);
                    self.errors += 1;
                    self.schema = None;
                    // try again after 15 s, 30 s, ... 16 min
                    self.retry_at = now + (RETRY_SECS << self.fails.min(6));
                    self.fails += 1;
                }
            }
        }
        if self.job.is_none() && now >= self.retry_at {
            let sig = self.sig_now(now);
            if let Some(sig) = sig
                && (self.more || Some(sig) != self.done_sig)
            {
                self.start(sig, now);
            }
        }
        found
    }

    /// Keep the messages not counted yet, and move the cursor.
    fn take(&mut self, mut f: Found) -> Found {
        let full = f.msgs.len() >= BATCH;
        let last = f.msgs.last().map(|m| (m.completed_ms, m.id.clone()));
        f.msgs.retain(|m| m.completed_ms > 0 && !self.ids.iter().any(|(_, id)| *id == m.id));
        for m in &f.msgs {
            self.ids.push((m.completed_ms, m.id.clone()));
            self.cursor = self.cursor.max(m.completed_ms);
        }
        let lo = self.cursor - LOOKBACK_MS;
        self.ids.retain(|(t, _)| *t >= lo);
        self.more = full;
        // a full batch: the next query pages on from its last row (by time
        // and id, so rows sharing a completion time are not skipped)
        self.after = if full { last } else { None };
        f
    }

    /// The database is in WAL mode (header bytes 18 and 19) and no process
    /// has it open: there is no `-shm` (every WAL connection keeps one) and
    /// the `-wal` is missing or empty, so the file alone is the database. A
    /// plain read-only open would create the `-wal` and `-shm` files next to
    /// it; an immutable one reads the file without locks.
    fn unopened(&self) -> bool {
        let wal_mode = File::open(&self.path).ok().and_then(|f| {
            let mut h = [0u8; 20];
            f.read_exact_at(&mut h, 0).ok().map(|_| h[18] == 2 && h[19] == 2)
        });
        let mut shm = self.path.as_os_str().to_owned();
        shm.push("-shm");
        wal_mode == Some(true) && !Path::new(&shm).exists() && std::fs::metadata(wal_path(&self.path)).map_or(true, |m| m.len() == 0)
    }

    fn start(&mut self, sig: Sig, now: i64) {
        // set again when this work is done: work that fails (or never
        // starts) is not taken for done, and the retry stats the files
        // (`sig_now`)
        self.done_sig = None;
        let Some(bin) = sqlite3() else {
            self.last_err = "sqlite3 not found".into();
            self.retry_at = now + 10 * RETRY_SECS;
            return;
        };
        let (step, sql) = match &self.schema {
            None => (Step::Probe, PROBE_SQL.to_string()),
            Some(s) => (Step::Query, query_sql(s, self.cursor - LOOKBACK_MS, self.after.as_ref(), now * 1000 - ACTIVE_MS)),
        };
        let immutable = self.unopened();
        let target = if immutable { immutable_uri(&self.path) } else { self.path.to_string_lossy().into_owned() };
        let (Some(out), Some(err)) = (scratch(&self.tmp), scratch(&self.tmp)) else { return };
        let (Ok(o2), Ok(e2)) = (out.try_clone(), err.try_clone()) else { return };
        let child = Command::new(bin)
            .args(["-init", "/dev/null", "-readonly", "-batch", "-bail", "-noheader", "-ascii", "-cmd"])
            .arg(format!(".timeout {BUSY_MS}"))
            .arg(&target)
            .arg(format!("{MMAP_SQL}{sql}"))
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::from(o2))
            .stderr(Stdio::from(e2))
            .spawn();
        match child {
            Ok(child) => {
                self.queries += 1;
                self.job = Some(Job { child, out, err, step, sig, immutable, started_ns: crate::sys::mono_ns() });
            }
            Err(e) => {
                self.last_err = e.to_string();
                self.errors += 1;
                self.retry_at = now + RETRY_SECS;
            }
        }
    }
}

/// An anonymous file for the shell's output (created and unlinked).
fn scratch(dir: &Path) -> Option<File> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = if crate::sys::mkdirp(dir).is_ok() { dir.to_path_buf() } else { std::env::temp_dir() };
    let p = dir.join(format!(".opencode-{}-{}.tmp", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let f = File::options().read(true).write(true).create_new(true).open(&p).ok()?;
    let _ = std::fs::remove_file(&p);
    Some(f)
}

fn read_all(f: &File) -> Vec<u8> {
    let len = f.metadata().map(|m| m.len()).unwrap_or(0).min(MAX_OUT) as usize;
    let mut v = vec![0u8; len];
    let mut got = 0;
    while got < len {
        match f.read_at(&mut v[got..], got as u64) {
            Ok(0) | Err(_) => break,
            Ok(k) => got += k,
        }
    }
    v.truncate(got);
    v
}

/// Fuzzing (`fuzz/fuzz_targets/opencode.rs`): `out` as the output of the
/// probe and of a query, through what the tracker does with them: the
/// schema, the rows, the cursor and the next query's SQL.
#[cfg(any(test, fuzzing))]
pub fn fuzz_output(out: &[u8]) {
    let rows = split_rows(out);
    let schema = schema_of(&rows).unwrap_or(Schema { msg: "message", typed: false, ses: Some("session"), dir: true, parent: true, title: true });
    let now = 1_796_724_000;
    let mut db = Db::new(PathBuf::from("/nonexistent/opencode.db"), std::env::temp_dir());
    db.cursor = (now - 30 * 86400) * 1000;
    let lo = db.cursor - LOOKBACK_MS;
    let f = db.take(parse_rows(&rows));
    for m in &f.msgs {
        assert!(m.completed_ms > 0 && m.usage.cost.is_none_or(|c| c.is_finite() && c >= 0.0), "{m:?}");
    }
    // a full batch pages on from its last row, which the query's WHERE
    // keeps at or after its bound
    let after = f.msgs.last().map(|m| (m.completed_ms, m.id.clone())).filter(|a| a.0 >= lo);
    let _ = query_sql(&schema, db.cursor - LOOKBACK_MS, after.as_ref(), now * 1000 - ACTIVE_MS);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cols: &[&str]) -> Vec<String> {
        cols.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rows_schema_and_uri() {
        let out =
            b"M\x1fm1\x1fs1\x1f\x1f/p\x1ft\x1f1000\x1fclaude-haiku-5-5\x1f10\x1f20\x1f5\x1f100\x1f0\x1f\x1eA\x1fs1\x1f\x1f/p\x1ft\x1f2000\x1f1\x1eM\x1fshort\x1e\n";
        let f = parse_rows(&split_rows(out));
        assert_eq!(f.msgs.len(), 1, "a row of another shape is skipped");
        let u = f.msgs[0].usage;
        // output includes reasoning; no recorded cost: the price table's
        assert_eq!((u.inp, u.out, u.reason, u.cache_r), (10, 25, 5, 100));
        assert!(u.cost.is_some_and(|c| c > 0.0));
        assert_eq!(f.active, [Active { session: "s1".into(), cwd: "/p".into(), title: "t".into(), updated_ms: 2000, open: true, ..Active::default() }]);

        let probe = [
            row(&["session_message", "id"]),
            row(&["session_message", "session_id"]),
            row(&["session_message", "time_created"]),
            row(&["session_message", "data"]),
            row(&["session_v2", "id"]),
            row(&["session_v2", "zzz"]),
        ];
        let s = schema_of(&probe).unwrap();
        assert_eq!((s.msg, s.typed, s.ses, s.dir, s.parent), ("session_message", false, Some("session_v2"), false, false));
        assert!(query_sql(&s, 0, None, 0).contains("'$.role') = 'assistant'"));
        assert_eq!(schema_of(&probe[..3]), None);
        assert_eq!(immutable_uri(Path::new("/a b/c?#%.db")), "file:/a%20b/c%3F%23%25.db?immutable=1");
    }
}

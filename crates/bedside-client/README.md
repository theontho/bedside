# bedside-client

A client for the daemon of [bedside](https://github.com/theontho/bedside),
a system monitor with history for Linux, macOS and Windows: connect to a
host's daemon, read its info, its live samples, and history from its store.

```rust,no_run
use bedside_client::Client;

fn main() -> Result<(), bedside_client::ConnError> {
    // TCP with a token; or the local daemon's socket path, with no token
    let mut c = Client::open("nas:7777", Some("file:~/.config/bedside/nas.key"))?;
    let info = c.info()?;
    println!("{:?}: {:?} CPUs, GPUs {:?}", info.host(), info.cores().map(|c| c.logical), info.gpus());

    let mut live = c.subscribe()?;
    loop {
        let s = live.next()?; // one a second
        println!("cpu {:?} %  memory {:?} MiB", s.cpu(), s.memory().map(|m| m.used));
        for (gpu, r) in s.gpus(&info) {
            // the same fields for NVIDIA, AMD, Apple and Raspberry Pi GPUs
            println!("  {}: {:?} %, {:?}/{:?} MiB, {:?} W", gpu.name, r.usage, r.mem_used, r.mem_total, r.power);
        }
    }
}
```

## Typed series, info and samples

`series` names the series (`series::CPU`, `series::MEM_USED`,
`series::fs_avail("root")`, ...) and `series::unit` gives their units.
`Info` reads the host's description: `cores()` (logical and efficiency
cores), `boot()` (a `SystemTime`), `os()`, `cpu_model()`, `gpus()` (each
GPU's vendor and the names of its usage, memory, power and temperature
series), `filesystems()` (label, mount point, devices),
`home_filesystem()` (the one that holds the daemon user's home), and
`interval_duration()`. A sample (`Sample`, `OwnedSample`) reads the
common series typed and in real units: `cpu()`, `memory()` (used, total,
available, swap), `load()`, `gpus(&info)` / `gpu(&gpu)` (`GpuReading`:
usage, memory used and total, power, temperature), `fs(label)` (used,
size, available), and `system_time()`.

Sample times are to the millisecond, so the samples of a daemon that
samples more than once a second (`interval = 0.25`) have distinct times:
`time()` (Unix seconds, rounded down), `time_ms()` (Unix milliseconds),
`subsec_millis()`, and `system_time()`.

History takes and gives times as `SystemTime` too:
`Client::history_range(start..end, step, names)`, and on the answer
`RFrame::buckets(name)` (each bucket's start time with its n, min, avg and
max in real units: `RSeries::bucket(i)`), `bucket_time(i)`. Buckets start
at the range's start; `proto::align(start, end, step)` widens a range to
whole multiples of the step, for bars that stay put between requests.

`Client::agents(&AgentsRequest)` (and `Subscription::agents`) asks for
the coding agents with typed flags (per-day rows since a time, no details,
periods, rates without some kinds of tokens) and returns the answer typed
(`proto::agents::Agents`: the sessions, totals per kind for today, per
period, per day and per range, plan limits, tokens per minute).
`Client::alerts()` returns the daemon's active and recently cleared alerts
parsed (`proto::alerts::Alerts`), from daemons whose info has `alerts=1`
(`Info::serves_alerts()`); one without alert rules answers
`ServerError::NoAlerts`. `Client::storage()` and `Client::set_storage()`
read what a planner of `[retention]` and `[budget]` needs and set them
(the daemon writes its own config file and reloads), on the local socket
only, from daemons whose info has `storage_cfg=1`
(`Info::serves_storage_cfg()`). `Client::sensors()` returns the host's
sensor readings typed (`proto::sensors::Sensors`: group, name, unit,
value and upper bound), from daemons whose info has `sensors=1`
(`Info::serves_sensors()`; the info names no sensors, the answer does);
`sensors_at_most(n)` keeps the first `n` readings (`Sensors::truncated`
says whether there were more). `Client::jobs(&JobsRequest)` returns the
jobs typed (`proto::jobs::Jobs`: the running ones, and with
`finished_since(t)` the finished ones, `grouped()` summed by label), `job_series("L123")` one job's series as a history
answer, and `reload()` reloads the daemon's config file (local socket
only).

Every request of the protocol has its typed method, the same on a
`Client` and a `Subscription`: `info`, `history`, `history_range`,
`jobs`, `job_series`, `processes`, `processes_by_pid` (and their
`_report`s), `sensors`, `sensors_at_most`, `agents`, `alerts`,
`listening`, `listening_report`, `listening_with`, `storage`,
`set_storage`, `reload` and `changes`. `request(frame, want)` sends a
frame built by hand (a test's malformed one, say): every `proto`
function named `*_frame` writes that whole frame (length, type,
payload): pass its output to `request` as it is, never wrapped again;
`decode*` and `parse*` read the payload `request` returns.

A program that looks on its own schedule (a UI on a timer) calls
`Subscription::latest()` instead: it takes every sample that arrived since
the last call without blocking and returns the newest, or `None`
(`try_next()` takes one); `latest_or_wait(timeout)` waits for the next
sample when none has arrived. `sample_wait()` is a timeout for it: two
sampling intervals and a second, once the interval is known (from
`info()`, or `set_interval`). `Sample::to_owned()` gives an `OwnedSample`
that is `Send + 'static`, to keep or hand to another thread.

A subscription takes other requests too, so one connection per host
serves everything: every typed request (`Subscription::history()`,
`info()`, `jobs()`, ...) and `request()` wait for their answer and hold the samples that arrive
meanwhile, which `next()`, `latest()` and `latest_or_wait()` then give in
order. A request that times out leaves the subscription usable (its late
answer is skipped).

### Events

`Client::subscribe_events()` subscribes as `subscribe()` does, and the
daemon also pushes events as they happen, so a client need not poll for
them: coding-agent sessions starting, working, waiting for input and
ending, agent-coord jobs starting and ending, sockets starting and
stopping to listen, alerts firing and clearing.
`Subscription::drain_events()` takes those that have arrived without
waiting (a `Drained`: the events, the lines that did not read, and how
many of each were lost); `next_event(timeout)` waits
for the next. Samples that arrive meanwhile are held for `next()` and the
others, and events that arrive during a request are kept, so samples,
answers and events share one connection. `Info::serves_events()` says
whether the daemon has events (its info's `caps`); a daemon from before
events refuses the subscribe with `Server` `Corrupt`, so a client asks
first and polls otherwise. `subscribe()` works with every protocol-4
daemon. A refused subscribe hands the client back: the error is a
`SubscribeError`, whose `into_client()` returns the `Client` on the same
connection when the daemon answered `E` (over SSH, no new session to
subscribe again without events); it converts into its `ConnError` for `?`.

```rust,no_run
use bedside_client::{Client, EventKind};

let mut live = Client::open("/run/user/1000/bedside.sock", None)?.subscribe_events()?;
// what holds now, then what changes from here
let listening = live.listening()?;
loop {
    let e = live.next_event(None)?;
    match e.kind {
        EventKind::AgentWaiting(a) => println!("{} session {} waits for input", a.kind, a.id),
        EventKind::JobEnded(j) => println!("job {} ({}) ended at {:?}", j.lease.as_deref().unwrap_or("-"), j.label, j.end),
        EventKind::ListenerOpened(l) => println!("{} {}:{} opened by {}", l.proto.name(), l.addr, l.port, l.name),
        EventKind::AlertFired(a) => println!("alert: {}", a.msg),
        EventKind::Resync { dropped } => println!("{dropped} events lost: ask for the state again"),
        _ => {}
    }
}
# Ok::<(), bedside_client::ConnError>(())
```

Events and samples are taken apart: events wait in the subscription
until `drain_events()` or `next_event()` takes them, and `next()`, `latest()`
and `latest_or_wait()` read past them without dropping them.
`latest()`/`latest_or_wait()` return only the newest sample (older
samples are dropped, their events are not), so a program on a timer calls
`latest_or_wait()` for the display and then `drain_events()` each tick;
events nobody drains pile up into one `Resync`. An event of a name this
version does not know comes as `EventKind::Unknown(name)`; a line that
does not read is not an event, and `drain_events()` hands it out apart
(`Drained::malformed`) for logging. Fields the daemon leaves out (not known, or withheld) are `None`;
`AgentSession::state` is an `AgentState` (`Working`, `Idle`, `Recent`,
`Gone`, or `Other` for one this version does not know).

Events say what changes after the subscribe: ask for the state as it is
first (agents, jobs, `listening()`, `alerts()`) and apply them to it. The
`EventKind` enum is `non_exhaustive`: later versions may add kinds. Each
connection is told what its answers would carry (the daemon's `[api]`
settings): over TCP without a token's session, a session is known only
by its `AgentSession::id`, with no `details`, and a listening process
comes without its command line. A client that stops reading loses its
oldest events to one `EventKind::Resync` (the daemon keeps at most 1024
for it, this crate `MAX_EVENTS`); it then asks for the state again.

### Syncing after a reconnect

A client that keeps its own copy of a host's history, agent usage or
finished jobs asks `Client::changes(&cursor)` (and
`Subscription::changes`) when it reconnects, with the `Cursor` of its last
complete sync (`Cursor::NONE`, also `Cursor::default()`, the first time),
and fetches only what is listed: per store, the time from which what it
holds may have changed (`Changes::history_start(tier)`,
`Span::start()`). It replaces what it holds from there on, keeps what is
older, and stores the answer's new cursor once every fetch arrived.
`Changes::full` means the cursor was not this daemon's: the starts are the
oldest times kept, so the same steps re-fetch everything.
`Info::serves_changes()` says whether the daemon answers it; an answer
that does not read is `ConnError::Corrupt`.

```rust,no_run
use bedside_client::{Client, Cursor};

let stored: Option<Cursor> = std::fs::read_to_string("nas.cursor").ok().and_then(|s| s.parse().ok());
let mut c = Client::open("/run/user/1000/bedside.sock", None)?;
let ch = c.changes(&stored.unwrap_or_default())?;
if let Some(from) = ch.history_start(1) {
    let h = c.history(from - from.rem_euclid(60), ch.t + 60, 60, &["cpu"])?;
    println!("{} 1m buckets from {from}{}", h.nb, if ch.full { " (everything kept)" } else { "" });
}
std::fs::write("nas.cursor", ch.cursor.to_string())?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Client::listening()` (and `Subscription::listening()`) lists the host's
listening TCP and UDP sockets with the process holding each (pid, name,
parent, and the command line over the local socket).
`listening_report()` gives the same list with whether the daemon could look into every process
(`Listening::complete`); `with_timeout(t).listening_report()` waits as
long as one call says. `listening_with(&ListeningRequest::new().env(["NAME"]))`
adds those environment variables of each process (`Listener::env`), for
local clients only (`Listening::env` says whether they were sent,
withheld or not supported on the host).

`Client::processes(SortKey::Cpu, 20)` (and `Subscription::processes()`)
gives the host's top processes as `Process` values: rates, totals, the
command line over the local socket, and the start time, process group and terminal foreground group, to tell a process
from a later one with the same pid. `processes_report()` adds the
answer's header (`Processes`).

`examples/remote_viewer.rs` prints a host's CPU, memory, GPUs, home
filesystem and power once a second with the typed readings, on its own
clock with `latest_or_wait()`:

```sh
cargo run --example remote_viewer -p bedside-client -- nas --token file:~/.config/bedside/nas.key
cargo run --example remote_viewer -p bedside-client -- --ssh nas
```

## Connecting

- **Local:** the daemon's socket (`$XDG_RUNTIME_DIR/bedside.sock`, else
  `~/.local/state/bedside/sock`; whatever `bedside status` shows), as a
  path or `unix:PATH`. On Windows it is a named pipe per user,
  `\\.\pipe\bedside-<SID>` (`transport::default_name()`); the client
  checks that the pipe belongs to its own user before it sends anything.
  No token.
- **TCP:** `host[:port]` (default port 7777), to a daemon with
  `[api] listen = [...]`. With `[api] auth = "required"` (the default for
  a listener beyond loopback) it needs a token: run
  `bedside token add NAME` on that host and put the line it prints in a
  file of mode 0600 (`file:PATH`) or a variable (`env:VAR`). The token
  keys a Noise handshake (`NNpsk0`) and the session after it is
  encrypted (ChaCha20-Poly1305): no secret crosses the wire, and the
  daemon proves it holds the secret too. A client with a token refuses a
  daemon that asks for none rather than talk in the clear
  (`AuthError::NotEncrypted`). Without auth (`auth = "off"`), TCP is
  plain: use it on a tailnet or another encrypted link, or SSH (below).
- **A command / SSH:** `Client::over_command(Command)` runs a command that
  carries the protocol on its stdin and stdout, such as
  `ssh HOST bedside connect --stdio`: no TCP listener and no token, as SSH
  authenticates and encrypts (the daemon sees a client of its local
  socket). Unix and Windows. `Client::over_ssh(host)` (and
  `Client::over_ssh_with(host, &SshOptions)`) tries a POSIX shell first
  (`transport::ssh_command(host)`, with `~/.local/bin`, `/usr/local/bin`
  and `/opt/homebrew/bin` on `PATH`) and automatically falls back to
  Windows OpenSSH (`cmd.exe`, then PowerShell via
  `transport::SshShell`) when the remote rejects POSIX shell syntax. For
  explicit remote shell selection, use `transport::ssh_command_for` or
  `SshOptions { shell: Some(SshShell::Cmd | SshShell::PowerShell | SshShell::Posix), .. }`.
  A command that exits is `ConnError::Exited(status)`: 127 (or 9009 from
  Windows `cmd.exe`) means bedside is not installed on that host (or not
  on its `PATH`), 69 that no daemon runs there, 255 that ssh itself failed.

Every connection starts with a hello that carries the protocol version
(`proto::VERSION`, 4 since bedside 0.4.0). A daemon of another protocol
version fails the connection with `ConnError::Version { daemon }`, whose
text says which side to upgrade; a bedside 0.3.x daemon is told apart
too, and a 0.3.x client gets an "upgrade bedside" error from a 0.4
daemon.

Addresses are typed: `Addr::Local(path)` or `Addr::Tcp(host, port)`,
parsed from text with the rules above (`"nas".parse::<Addr>()`); a token
is an `Option<auth::TokenSpec>` (`file:PATH` or `env:VAR`).
`Client::open(&str, Option<&str>)` takes both as text (a local address
ignores the token, as the daemon does); `Client::connect(&Addr)`,
`connect_with_token(&Addr, Option<&TokenSpec>)` and
`connect_with_key(&Addr, auth::Key)` take them typed. `Addr::default_local()` is where
this user's daemon listens, found as bedside's own commands find it (the
`[api] socket` or `data_dir` of its config file, `XDG_RUNTIME_DIR`, the
named pipe on Windows).

## Timeouts, cancelling and errors

Timeouts are `Option<Duration>` (`None`: no limit); a `Client` waits 5 s
for each answer unless told otherwise (`set_timeout`). One call waits as
long as it says through `with_timeout(t)`, a view of the client (or the
subscription) with every typed request and `request`, whose answers wait
`t` while the client's own timeout stays as it is:

```rust,no_run
use bedside_client::{Client, JobsRequest};
use std::time::Duration;

let mut c = Client::open("/run/user/1000/bedside.sock", None)?;
let sensors = c.with_timeout(Some(Duration::from_millis(500))).sensors_at_most(64)?;
let jobs = c.with_timeout(Some(Duration::from_secs(30))).jobs(&JobsRequest::new())?;
let all = c.with_timeout(None).listening()?; // as long as it takes
# let _ = (sensors, jobs, all);
# Ok::<(), bedside_client::ConnError>(())
```

A request that
times out leaves the connection usable: its answer, when it comes, is
skipped, so it neither answers a later request nor fails `subscribe`. A call blocked in
another thread is cancelled with `cancel_handle().cancel()`, which shuts
the connection down. Errors are a `ConnError`: `Io` (with its
`io::Error` as `source()`), `Timeout`, `Closed`, `Exited(ExitStatus)`,
`Corrupt { what }`, `Server(ServerError)` for the daemon's `E` answers
(`BadRange`, `TooLarge`, `NoAgents`, ...; `Other` for names it does not
know), `Version { daemon }` (another protocol version) and `Auth(AuthError)` (a rejected token, a rate limit, a key file
that is not private: `auth::KeyError`). An error that wraps another
shows its own text and returns the other from `source()`, as `std` and
`thiserror` errors do: print the chain (`anyhow`'s `{:#}`) for the whole
reason, `auth failed: cannot use the token: /home/me/nas.key: no such
file`. `ConnError::failure()` sorts an error into what a user can act on
(`Failure`): `NotInstalled`, `NoDaemon`, `Transport` (ssh, the network),
`Timeout`, `Auth`, `Protocol` or `Other`; `ConnError::is_closed()` tells a
peer that hung up, reported as `Closed` or as a reset connection (which
stays `Io`). Resolving a TCP host's name is bounded by the timeout too.

## Features

- `remote` (default): TCP with a token, over an encrypted session (a
  Noise `NNpsk0` handshake keyed by the token, then ChaCha20-Poly1305
  records; adds `snow` with X25519 and ChaCha20-Poly1305, and `sha2`). In
  an event loop, `auth::Handshake` runs the handshake frame by frame (call
  `finish` after it is done). docs/PROTOCOL.md, "Encryption", has the
  wire format. Without it, only the local daemon, a command such as ssh,
  and TCP without auth, and the only dependency is `libc` (Unix).
- `testing`: `testing::FakeDaemon`, a client connected to a fake daemon
  in the same process (a socket pair) that a test drives frame by frame:
  `info`, `directory`, `sample`, `history`, `events` (an `H` frame of
  typed events), `changes`, `sensors`, `listening`, `alerts`,
  `processes`, `agents`, `jobs` (their answers, typed), `error`, `request` (what the client sent, checked as a
  daemon checks it: a malformed request is answered with the daemon's `E`
  and fails the test, and one over the request limit closes the
  connection as soon as its length is in; `raw_request` takes it
  unchecked), or `serve` to answer requests from a thread.

## Layers

`Client` covers the common requests on a blocking connection. Under it,
`Conn` reads and writes frames and suits a program with its own event loop
(poll `Conn::fd()`, then `fill`, which says `Ready`, `Eof` or
`WouldBlock`, and `poll_frame`); `auth::Handshake` is the
token handshake as a state machine; `transport` has the streams; and
`proto` (the [bedside-proto](https://crates.io/crates/bedside-proto)
crate) encodes and decodes every request and answer. bedside's own TUI,
fleet view and CLI use these same pieces.

Series names, units and scales are listed in
[docs/PROTOCOL.md](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md#series).

## Versions

bedside-client is released with bedside, with the same version number. Its
API may change between minor versions until 1.0. Daemons of other versions
work as long as they speak the same protocol (`proto::VERSION`; 4 since
0.4.0): the hello every connection starts with checks it, and a daemon of
another protocol is `ConnError::Version`. Within a protocol version
daemons only add info keys, series and fields of text and JSON answers,
which a client ignores until it knows them
([docs/PROTOCOL.md, "Versions"](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md#versions)).
A subscriber that sees the directory grow (a new GPU or filesystem) asks
for the info again (`Subscription::info()`) to learn its names.

So that a later version can add to an answer without breaking a build,
the types of the answers (`Event`, `AgentSession`, `Job`, `Alert`,
`Listener`, `Process`, `RFrame`, `Changes`, ...) and the error enums are
`#[non_exhaustive]`: match their enums with a `_` arm, and build the few
a program makes itself (in its tests, say) with their `new` or from
`Default`, then their `with_<field>` methods, one per field:
`Reading::new(Group::Fans, "F0", Unit::Rpm, Value::Number(1200.0)).with_max(5000.0)`,
`Job::default().with_label("build").with_lease("L7")`. The change cursor (`Cursor`) is opaque:
store it as its text (`cursor.to_string()`, read back with `parse()`) or
its bytes (`as_bytes()`, `Cursor::from_bytes`).

## License

MIT

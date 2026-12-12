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

Sample times: `time()` is Unix seconds, as in 0.3.0. `subscribe()` asks
the daemon for milliseconds too (bedside after 0.3.0), so the samples of a
daemon that samples more than once a second (`interval = 0.25`) have
distinct times: `time_ms()` (Unix milliseconds), `subsec_millis()`
(`None` from a daemon of 0.3.0 or older, which sends whole seconds), and
`system_time()` to the millisecond. Older daemons ignore the request.

History takes and gives times as `SystemTime` too:
`Client::history_range(start..end, step, names)`, and on the answer
`RFrame::buckets(name)` (each bucket's start time with its n, min, avg and
max in real units: `RSeries::bucket(i)`), `bucket_time(i)`. Buckets start
at the range's start; `proto::align(start, end, step)` widens a range to
whole multiples of the step, for bars that stay put between requests.

`Client::agents(&AgentsRequest)` (and `Subscription::agents`) asks for
the coding agents with typed flags (per-day rows since a time, no details,
periods, rates without some kinds of tokens) and returns the JSON text.
`Client::alerts()` returns the daemon's active and recently cleared alerts
parsed (`proto::alerts::Alerts`), from daemons whose info has `alerts=1`
(`Info::serves_alerts()`); one without alert rules answers
`ServerError::NoAlerts`. Processes, sensors and jobs have no method: build
the frame with `proto` and send it with `request(frame, want)`.

A program that looks on its own schedule (a UI on a timer) calls
`Subscription::latest()` instead: it takes every sample that arrived since
the last call without blocking and returns the newest, or `None`
(`try_next()` takes one); `latest_or_wait(timeout)` waits for the next
sample when none has arrived. `sample_wait()` is a timeout for it: two
sampling intervals and a second, once the interval is known (from
`info()`, or `set_interval`). `Sample::to_owned()` gives an `OwnedSample`
that is `Send + 'static`, to keep or hand to another thread.

A subscription takes other requests too, so one connection per host
serves everything: `Subscription::history()`, `info()`, `listening()` and
`request()` wait for their answer and hold the samples that arrive
meanwhile, which `next()`, `latest()` and `latest_or_wait()` then give in
order. A request that times out leaves the subscription usable (its late
answer is skipped).

`Client::listening()` (and `Subscription::listening()`) lists the host's
listening TCP and UDP sockets with the process holding each (pid, name,
parent, and the command line over the local socket), from daemons whose
info has `listening=1` (`Info::serves_listening()`); an older daemon
answers `ServerError::UnknownRequest`. `listening_report()` gives the
same list with whether the daemon could look into every process
(`Listening::complete`); `listening_report_with_timeout()` waits as long
as one call says. `listening_with(&ListeningRequest::new().env(["NAME"]))`
adds those environment variables of each process (`Listener::env`), for
local clients only (`Listening::env` says whether they were sent,
withheld or not supported on the host).

`Client::processes(SortKey::Cpu, 20)` (and `Subscription::processes()`)
gives the host's top processes as `Process` values: rates, totals, the
command line over the local socket, and (daemons after 0.3.0) the start
time, process group and terminal foreground group, to tell a process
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
  proves itself with HMAC-SHA256 over a fresh nonce; no secret crosses the
  wire. The data itself is not encrypted: use a tailnet or another
  encrypted link, or SSH (below).
- **A command:** `Client::over_command(Command)` runs a command that
  carries the protocol on its stdin and stdout, such as
  `ssh HOST bedside connect --stdio`: no TCP listener and no token, as SSH
  authenticates and encrypts (the daemon sees a client of its local
  socket). Unix and Windows. `transport::ssh_command(host)` builds the
  ssh command with `~/.local/bin`, `/usr/local/bin` and
  `/opt/homebrew/bin` on the remote `PATH`: a command run by ssh gets a
  non-interactive shell, which does not read the profile that adds
  `~/.local/bin`. A command that exits is `ConnError::Exited(status)`: 127
  means bedside is not installed on that host (or not on its `PATH`), 69
  that no daemon runs there, 255 that ssh itself failed.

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
for each answer unless told otherwise (`set_timeout`), or as long as one
call says (`request_with_timeout`, `history_with_timeout`). A request that
times out leaves the connection usable: its answer, when it comes, is
skipped, so it neither answers a later request nor fails `subscribe`. A call blocked in
another thread is cancelled with `cancel_handle().cancel()`, which shuts
the connection down. Errors are a `ConnError`: `Io` (with its
`io::Error` as `source()`), `Timeout`, `Closed`, `Exited(ExitStatus)`,
`Corrupt { what }`, `Server(ServerError)` for the daemon's `E` answers
(`BadRange`, `TooLarge`, `NoAgents`, ...; `Other` for names it does not
know) and `Auth(AuthError)` (a rejected token, a rate limit, a key file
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

- `remote` (default): TCP and the token handshake; adds `hmac` and `sha2`.
  Without it, only the local daemon, and the only dependency is `libc`
  (Unix).
- `encrypt` (off by default): encrypted TCP sessions, keyed by the token
  (a Noise `NNpsk0` handshake, then ChaCha20-Poly1305 records; adds
  `snow` with X25519 and ChaCha20-Poly1305). Ask for one with
  `Client::connect_encrypted(&addr, Some(&token), Encrypt::On)` (encrypt
  where the daemon offers it) or `Encrypt::Required` (fail with
  `AuthError::NotEncrypted` where it does not), or
  `auth::Handshake::with_encrypt` in an event loop (call `finish` after it
  is done). Without a setting, nothing changes: the same bytes as 0.3.0.
  docs/PROTOCOL.md, "Encryption", has the wire format.
- `testing`: `testing::FakeDaemon`, a client connected to a fake daemon
  in the same process (a socket pair) that a test drives frame by frame:
  `info`, `directory`, `sample`, `history`, `error`, `request` (what the
  client sent), or `serve` to answer requests from a thread.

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
work as long as they speak the same protocol (the `proto` info key): within
a protocol version daemons only add info keys, series, requests and
fields, which a client ignores until it knows them; a client should refuse
a daemon whose `proto` differs from `proto::VERSION`
([docs/PROTOCOL.md, "Compatibility"](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md#compatibility)).
A subscriber that sees the directory grow (a new GPU or filesystem) asks
for the info again (`Subscription::info()`) to learn its names.

## License

MIT

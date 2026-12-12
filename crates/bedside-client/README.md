# bedside-client

A client for the daemon of [bedside](https://github.com/theontho/bedside),
a system monitor with history for Linux, macOS and Windows: connect to a
host's daemon, read its info, its live samples, and history from its store.

```rust,no_run
use bedside_client::Client;

fn main() -> Result<(), bedside_client::ConnError> {
    // TCP with a token; or the local daemon's socket path, with no token
    let mut c = Client::open("nas:7777", Some("file:~/.config/bedside/nas.key"))?;
    println!("{:?}", c.info()?.host());

    let mut live = c.subscribe()?;
    loop {
        let s = live.next()?; // one a second
        println!("cpu {:?} %  memory {:?} MiB  GPU power {:?} W", s.get("cpu"), s.get("mem.used"), s.get("g0.pw"));
    }
}
```

A program that looks on its own schedule (a UI on a timer) calls
`Subscription::latest()` instead: it takes every sample that arrived since
the last call without blocking and returns the newest, or `None`
(`try_next()` takes one); `latest_or_wait(timeout)` waits for the next
sample when none has arrived. `Sample::to_owned()` gives an `OwnedSample`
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
answers `ServerError::UnknownRequest`.

`examples/remote_viewer.rs` prints a host's CPU, memory and power once a
second, on its own clock with `latest_or_wait()`:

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
  socket). Unix and Windows. A command that exits is
  `ConnError::Exited(status)`: 127 from ssh means bedside is not
  installed on that host (or not on its `PATH`).

Addresses are typed: `Addr::Local(path)` or `Addr::Tcp(host, port)`,
parsed from text with the rules above (`"nas".parse::<Addr>()`); a token
is an `Option<auth::TokenSpec>` (`file:PATH` or `env:VAR`).
`Client::open(&str, Option<&str>)` takes both as text (a local address
ignores the token, as the daemon does). On Unix,
`transport::default_path()` is where a daemon with default settings
listens.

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
file`.

## Features

- `remote` (default): TCP and the token handshake; adds `hmac` and `sha2`.
  Without it, only the local daemon, and the only dependency is `libc`
  (Unix).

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
work as long as they speak the same protocol (the `proto` info key).

## License

MIT

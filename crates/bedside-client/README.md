# bedside-client

A client for the daemon of [bedside](https://github.com/theontho/bedside),
a system monitor with history for Linux, macOS and Windows: connect to a
host's daemon, read its info, its live samples, and history from its store.

```rust,no_run
use bedside_client::Client;

fn main() -> Result<(), bedside_client::ConnError> {
    // TCP with a token; or the local daemon's socket path, with no token
    let mut c = Client::connect_with_token("nas:7777", "file:~/.config/bedside/nas.key")?;
    println!("{:?}", c.info()?.host());

    let mut live = c.subscribe()?;
    loop {
        let s = live.next()?; // one a second
        println!("cpu {:?} %  memory {:?} MiB  GPU power {:?} W", s.get("cpu"), s.get("mem.used"), s.get("g0.pw"));
    }
}
```

`examples/remote_viewer.rs` prints a host's CPU, memory and power once a
second:

```sh
cargo run --example remote_viewer -p bedside-client -- nas --token file:~/.config/bedside/nas.key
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
  encrypted link, or `ssh HOST bedside connect --stdio` as the transport.

## Features

- `remote` (default): TCP and the token handshake; adds `hmac` and `sha2`.
  Without it, only the local daemon, and the only dependency is `libc`
  (Unix).

## Layers

`Client` covers the common requests on a blocking connection. Under it,
`Conn` reads and writes frames and suits a program with its own event loop
(poll `Conn::fd()`, then `fill` and `poll_frame`); `auth::Handshake` is the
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

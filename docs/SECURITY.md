# Security

bedside's daemon serves read-only data to three kinds of client: processes
of your own user through the local socket, other machines through an
optional TCP listener that needs a token, and anyone who can run
`bedside connect --stdio` over SSH as you. No request names a file or
writes data (`reload`, which re-reads the daemon's own config file, is
refused over TCP), and it runs without root (the optional root helpers
are narrow and read-only; INSTALL.md).

## The local socket

The CLI and the TUI reach the local daemon through a Unix socket, or on
Windows through a named pipe, `\\.\pipe\bedside-<your SID>`, that only your
account (and SYSTEM) can open and that refuses other machines; a client
checks the pipe belongs to you before it sends anything.

The socket is mode 0600 in a directory created mode 0700 (more below).

## The TCP API

The TCP API (`[api] listen`, off by default) is read-only. It requires a
per-client token (below) once a tokens file exists, and refuses to start
on an address reachable from the network without one unless `auth =
"off"` says so. Without tokens, anything that can reach the port can read
every series, the process list, jobs, disks, network and power, so bind it
to a private interface such as a Tailscale address.

## API tokens

Each client that reads a host over TCP gets its own token on that host.
The daemon sends a fresh random challenge on every connection and the
client answers with an HMAC-SHA256 of it, so no secret crosses the network
and a captured answer cannot be replayed (the traffic itself is not
encrypted, unless both sides turn on [encryption](#encryption)). The local socket (the named pipe on Windows) never needs a
token. The wire format is in
[PROTOCOL.md](PROTOCOL.md#authentication).

On the host running the daemon (here `nas`), for a client called `laptop`:

```sh
bedside token add laptop       # appends to ~/.config/bedside/tokens (mode 0600)
                              # and prints "laptop <64 hex digits>" once
bedside token list             # names and fingerprints, never the secrets
bedside token revoke laptop    # new connections at once, open ones within a minute
```

On the client, save the printed line in a file only you can read and name
it in `[hosts]`:

```sh
mkdir -p ~/.config/bedside/keys
(umask 077; cat > ~/.config/bedside/keys/nas)   # paste "laptop <secret>", then Ctrl-D
```

```toml
[hosts]
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
```

`token` may also be `"env:VAR"` (the variable holds `NAME SECRET`). The
plain `nas = "addr"` form keeps working for hosts without auth. `--token
file:PATH` gives a token to `--host ADDR` on the command line. The TUI,
the fleet view, `--host`, `export` and `summary` all authenticate; a host
that refuses the token shows "auth failed" (in the fleet card and the host
view) rather than "unreachable", and is not retried until you press `r`
(or reopen the fleet view).

The daemon refuses to start if the tokens file is readable by anyone else,
and the client refuses a key file that is. After a failed attempt an
address may retry after 1 s; five failures in 10 minutes block it for 5
minutes. Failures are logged with the address and claimed name, never the
secret.

`auth` defaults to `required` once a tokens file exists. Without one, a
`listen` address reachable from the network (anything but loopback or
`localhost`) stops the daemon with a config error naming the missing file:
running a TCP API without authentication has to be written down as
`auth = "off"`, not left to a missing file. Loopback-only listeners still
start without tokens, with a warning. Any other
value, including the former `"optional"`, stops the daemon with a config
error. A TCP request sent before authenticating gets `AuthRequired` and the
connection closes.

## Encryption

A build with the `encrypt` Cargo feature (in the default set, so release
binaries, packages and `cargo install bedside` have it; it stays off until
configured; docs/FEATURES.md) can encrypt TCP connections, keyed by the
token: the token's secret keys a Noise handshake
(`Noise_NNpsk0_25519_ChaChaPoly_SHA256`, through the
[snow](https://crates.io/crates/snow) crate) in place of the HMAC
response, and everything after it is ChaCha20-Poly1305 records. Both
sides prove they hold the secret, every session has its own keys (a token
that leaks later does not decrypt a recorded session), and a record that
was changed, replayed or reordered ends the connection. No certificates,
no new keys: the tokens you already have.

It is off unless set, on each side ([CONFIG.md](CONFIG.md#api),
[CONFIG.md](CONFIG.md#hosts)):

```toml
# the daemon's config.toml
[api]
encrypt = "required"     # "off" (default) | "on": encrypt clients that ask | "required": only those

# a client's config.toml
[hosts]
nas = { addr = "nas.lan:7777", token = "file:~/.config/bedside/keys/nas", encrypt = "required" }
```

`"on"` encrypts when the other side can and falls back to the plain token
handshake when it cannot (an older bedside, a build without the feature),
so a fleet can switch over one host at a time. `"required"` never falls
back: a daemon refuses clients that do not ask (they see "the daemon
accepts only encrypted connections"; older versions "auth failed:
EncryptRequired"), and a client refuses a daemon that does not offer it.
Encryption needs tokens (`auth = "required"`); a daemon with `encrypt`
set and auth off does not start, and neither does one with `"required"`
built without the feature (`"on"` there gives a warning and stays off).

Where an attacker could be on the path, `"on"` is not enough. One who
strips the request for encryption from the first message gets a plaintext
connection, and one who answers in the daemon's place with a challenge
that offers no encryption gets an `"on"` client to go on in the clear,
with no proof it reached the real daemon. `"required"` on the daemon
keeps it from serving anything in the clear; `"required"` on a client is
what makes that client's connections encrypted and to the real daemon.
Set both.

Cost, measured on 2026-12-12: the feature adds 66 KB to the release
binary on macOS (aarch64) and 135 KB on Linux (x86_64). A handshake
(both halves) takes 0.15 ms on an M1 Pro, 0.21 ms on a Ryzen 5 5600X and
1.4 ms on a Raspberry Pi 4; sealing and opening run at 350, 520 and
73 MB/s of plaintext on one core. `export --csv` of 6 hours of every
series (7.8 MB of CSV) from the Ryzen to the M1 over the LAN took
0.36 s plain and 0.37 s encrypted, with 10-15 ms more daemon CPU per
export (68-75 ms plain, 85-87 ms encrypted). The wire format is in
[PROTOCOL.md](PROTOCOL.md#encryption).

## Over SSH

`bedside connect --stdio` carries the protocol between its stdin and stdout
and the host's local daemon socket. A client that already reaches a host
over SSH runs `ssh HOST bedside connect --stdio` and talks to that host's
daemon through it: no TCP listener, no token, and SSH authenticates and
encrypts the traffic. It ends when the client closes its end.

## What the TCP API protects, and what it does not

- **Who may read.** With tokens (`auth = required`), only clients holding a
  token in the daemon's tokens file get past the handshake. Each token is
  256 random bits, checked by HMAC-SHA256 challenge-response in constant
  time, with a fresh nonce per connection, so it is never sent and a
  captured answer cannot be replayed. Revoke a token with `bedside token
  revoke NAME`; to rotate one, revoke it and add a new one. Tokens do not
  expire.
- **What it does not protect.** Without [encryption](#encryption) the
  traffic is neither encrypted nor integrity-protected, and the client
  does not authenticate the daemon. Anyone on the path can read the
  metrics, process names, jobs and agent totals that go by, and an active
  attacker can pose as a daemon or take over a connection after its
  handshake. Tokens keep strangers on a trusted network out; they do not
  make an untrusted network safe.
- **With encryption** (`encrypt` feature, `encrypt = "required"`), an
  attacker on the path sees only the token name, the timing and the sizes
  of what goes by; cannot read, change, replay or reorder it; and cannot
  pose as the daemon without the token's secret. They can still cut or
  slow connections. Anyone who holds a token (or the daemon's tokens
  file) can pose as that daemon to that token's clients, and read what a
  recorded session of it carried only if they also held an ephemeral key,
  which never leaves memory. Against an active attacker, these hold for a
  client only with `"required"` on that client: an `"on"` client accepts
  a forged challenge that offers no encryption (or asks for no token)
  and goes on in the clear, with no proof it reached the real daemon. The
  daemon's `"required"` keeps the daemon from serving in the clear, but
  does not protect an `"on"` client from an impostor. Discovery and the
  local socket are never encrypted.
- **Safe setups.** Listen on a private, encrypted network: a Tailscale or
  WireGuard address, or `127.0.0.1` behind an SSH tunnel. For the history
  collector and bedside-client programs, simpler still: skip TCP and use
  `ssh HOST bedside connect --stdio` (see [Over SSH](#over-ssh)), which
  SSH authenticates and encrypts (the TUI reads remote hosts over TCP
  only). On a
  trusted LAN, `listen` on the LAN address with tokens is reasonable, and
  with `encrypt = "required"` on the daemon and its clients a LAN you do
  not fully trust is too.
  Never expose the port to the internet, and do not run `auth = off` on
  anything but loopback or a network where every host may read
  everything.
- **Discovery** (`[discovery] advertise`, off by default) tells the local
  network segment the host's name, port, protocol version and whether
  it wants a token; nothing that lets anyone in. A found host still needs
  its token. Answers are not authenticated: anyone on the LAN can answer
  a browse with a fake daemon, as they can pose as a real one (above).
  The handshake never sends a token, only an HMAC of a fresh challenge,
  but a fake daemon that relays it to the real one gets in as you: keep
  `browse` to networks you trust, as you would `listen`.
- **Before authenticating** a TCP client may only ask for a challenge
  (1 KiB frames, 10 s to finish); anything else closes the connection.
  64 connections are served at once; one address (or IPv6 /64) holds at
  most 8 unauthenticated ones, failed attempts are rate-limited per
  address, and idle connections close after 30 s. Many addresses together
  can still keep new clients from connecting; an authenticated client is
  trusted not to flood the daemon with expensive queries.
- **What it serves.** The API is read-only: no request names a file or
  writes data; `reload` re-reads the daemon's own config file and is
  refused over TCP. Command lines and agent session details go to TCP
  clients only if `proc_args` / `agent_details` say `all`. Environment
  variables of processes (the ones a listening-sockets request names) go
  to local clients only, never over TCP; with `proc_args = "none"` to
  nobody. The macOS root helper reads them only for processes of the
  user that asks it (any for root).
- **The local socket** is mode 0600 in a directory created mode 0700, and the daemon
  also checks that each connecting process runs as its own user (or
  root); on Windows the pipe admits only its user and SYSTEM and refuses
  other machines. Anyone who can run as your user can read everything,
  as with any of your files.

# Security

bedside's daemon serves monitoring data through a local socket or pipe,
an optional TCP listener and `bedside connect --stdio` over SSH. No request names a file, and
two write. A mark (`w`, `bedside mark`) adds one short line to the daemon's
bounded file of marks. The storage settings (`u`, what `bedside storage --target`
and the TUI's storage page send) go into `[retention]` and `[budget]` of the
daemon's own config file, and so decide how much history is kept. Both, and
`reload`, which re-reads that file, are for trusted local clients only (`connect
--stdio` inherits the account's rights), and refused over TCP. Except for the
optional Windows system service, the daemon runs without root (the
optional root helpers are narrow and read-only; INSTALL.md).

## The local socket

The CLI and the TUI reach the local daemon through a Unix socket, or on
Windows through a named pipe. The per-user pipe, `\\.\pipe\bedside-<your SID>`,
admits your account and SYSTEM. Clients check the owner before sending any
bytes: your account, SYSTEM or Administrators for per-user pipes; **only
SYSTEM or Administrators** for `\\.\pipe\bedside-system`.

The LocalSystem daemon also admits authenticated local users for monitoring.
It rejects remote pipe opens, not local processes started through SSH.
Users get data access without permission to create pipe instances, and a
Medium integrity label bars Low integrity reads and writes. After reading
the first byte the daemon checks the pipe client's token, not a PID or a
claim in a request. Only SYSTEM and enabled Administrators get trusted
local access. A non-elevated administrator is a reader too.

Readers can see host metrics, history, sensors, marks (including note
text), process names and statistics, listening ports and events. Don't
put secrets in marks or custom metrics. They never get `machine_id`,
command lines (even with `proc_args = "all"`), process environments or
handle inspection. `ports --env` (even for your own processes), `reload`,
storage settings including reads, adding marks and unrecognized requests
get `AdminRequired`. Use an elevated shell for administration. The daemon
limits pending connections to 32 (8 per SID, 2 with unknown SID), waits one
second for the first byte and admits up to 32 readers (4 per SID). It bounds
blocked writes, pauses requests above 1 MiB of unsent output and logs drops
at most once a minute. One complete answer can cross the threshold: a
subscriber is dropped at a sampling tick only above 17 MiB of backlog. Storage
settings, marks and reloads never automatically switch to the service.

The optional `bedside-helper` Windows Service
(`bedside win-helper`) exposes PerfLib V2 counters, the active service PID map,
and cached read-only SATA SMART health/temperatures (`d\n`/`D\n`, discovering
fixed ATA/SATA physical drives internally with zero client-supplied paths and
strictly read-only ATA commands `0xD0`/`0xD1`/`0xDA` plus
`IOCTL_STORAGE_PREDICT_FAILURE`, cached 60 s for SSDs and 30 min for rotational
HDDs) over `\\.\pipe\bedside-win-helper` to local authenticated users
(`PIPE_REJECT_REMOTE_CLIENTS`; clients verify SYSTEM/Administrators
ownership before sending anything). With the separate administrator opt-in
`--helper --pawnio` on x64, these same readers also get cached CPU watts.
The package and, on bare metal with recent reader demand, the sum across
physical cores are sampled at most once per second, rounded to 0.1 W and
expired after two seconds. No raw counters or individual cores cross the
pipe. A client can keep the core sweep active but cannot speed it up or
choose a module, path, CPU, register or driver operation. The daemon also
exposes these series and their history to permitted remote clients, including
those authenticated by token (or anyone with access if TCP auth is off).

[Linux restricted RAPL energy counters to root](https://github.com/torvalds/linux/commit/949dd0104c496fa7c14991a23c03c62e44637e71)
because fine-grained energy data can reveal information about other workloads.
Averaging, aggregation and rounding reduce that exposure but don't prevent
activity inference, statistical averaging or low-bandwidth covert channels.
Leave the reader disabled where that disclosure is unacceptable.

Only the LocalSystem worker opens the admin-only driver; it checks device permissions,
the pinned on-disk driver and exact signed module bytes before loading. The
helper only requests fixed energy/unit MSR reads. Neither the driver nor its
signed modules are inherently read-only. Administrators, Windows Code
Integrity, the driver and module publisher are trusted; a kernel fault can
crash or compromise the host. See [the design](WINDOWS-RING0.md) and
[opt-in and removal](../INSTALL.md#windows-x64-optional-cpu-power).

The Unix socket is mode 0600 in a directory created mode 0700 (more below).

## The TCP API

The TCP API (`[api] listen`, off by default) is read-only. It requires a
per-client token (below) once a tokens file exists, and refuses to start
on an address reachable from the network without one unless `auth =
"off"` says so. Without tokens, anything that can reach the port can read
every series, the process list, disks, network and power, so bind it
to a private interface such as a Tailscale address.

## API tokens

Each client that reads a host over TCP gets its own token on that host.
The daemon sends a fresh random challenge on every connection, and the
token's secret keys a handshake over it that also encrypts the
connection ([Encryption](#encryption)): no secret crosses the network, a
captured handshake cannot be replayed, and every TCP connection with a
token is encrypted. The local socket (the named pipe on Windows) never needs a
token. The wire format is in
[PROTOCOL.md](PROTOCOL.md#authentication).

On the host running the daemon (here `nas`), for a client called `laptop`:

```sh
bedside token add laptop       # appends to ~/.config/bedside/tokens (mode 0600)
                              # and prints "laptop <64 hex digits>" once
bedside token list             # names and fingerprints, never the secrets
bedside token revoke laptop    # new connections at once, open ones within a minute
```

Use only secrets that `bedside token add` made: they are 256 random bits.
A recorded handshake lets an attacker test guesses offline, so one written
by hand is only as strong as it is hard to guess (one of zeros only is
refused).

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
(or reopen the fleet view). A host that refuses for too many failed
attempts is tried again by itself after 1 to 5 minutes.

The daemon refuses to start if the tokens file is readable by anyone else,
and the client refuses a key file that is. (On Windows neither checks who
can read the file: keep it in your profile, which other users cannot
read.) The daemon checks at most 10 handshakes a second from one address;
more wait their turn, and none is refused for the failures of others, so
nobody can lock out a client that shares their address. Failures are
logged with the address and claimed name, never the secret, and a token's
first use from an address with its name (then once an hour).

`auth` defaults to `required` once a tokens file exists. Without one, a
`listen` address reachable from the network (anything but loopback or
`localhost`) stops the daemon with a config error naming the missing file:
running a TCP API without authentication has to be written down as
`auth = "off"`, not left to a missing file. Loopback-only listeners still
start without tokens, with a warning; the first `bedside token add` then
makes the running daemon require tokens within a minute and drop the TCP
clients without one. Any other
value, including the former `"optional"`, stops the daemon with a config
error. A TCP request sent before authenticating gets `AuthRequired` and the
connection closes.

## Encryption

Every TCP connection with a token is encrypted, keyed by the token: the
token's secret keys a Noise handshake
(`Noise_NNpsk0_25519_ChaChaPoly_SHA256`, through the
[snow](https://crates.io/crates/snow) crate), and everything after it is
ChaCha20-Poly1305 records. Both sides prove they hold the secret, every
session has its own keys (a token that leaks later does not decrypt a
recorded session), and a record that was changed, replayed or reordered
ends the connection. No certificates, no new keys, nothing to configure:
the tokens you already have. It comes with the TCP API (the `net` Cargo
feature; docs/FEATURES.md).

There is no plaintext mode to fall back to. A daemon with tokens serves
TCP clients only after this handshake, and a client with a token for a
host refuses a daemon that does not ask for one (it would be served in
the clear; the client says so). So an attacker on the path cannot
downgrade a connection, and one who answers in the daemon's place without
the token's secret gets nowhere. With `auth = "off"` nothing is
encrypted: use it only where every host on the network may read
everything. (bedside 0.3 had an `encrypt` setting with a plaintext
option; it was removed in 0.4.0, and a config that still has it does not
load until the line is deleted.)

Cost, measured on 2026-12-12 with bedside 0.3: encryption adds 66 KB to
the release binary on macOS (aarch64) and 135 KB on Linux (x86_64). A
handshake (both halves) takes 0.15 ms on an M1 Pro, 0.21 ms on a Ryzen 5
5600X and 1.4 ms on a Raspberry Pi 4; sealing and opening run at 350, 520
and 73 MB/s of plaintext on one core. `export --csv` of 6 hours of every
series (7.8 MB of CSV) from the Ryzen to the M1 over the LAN took 0.36 s
plain and 0.37 s encrypted, with 10-15 ms more daemon CPU per export
(68-75 ms plain, 85-87 ms encrypted). The wire format is in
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
  256 random bits, checked by a Noise handshake over a fresh nonce per
  connection (tags checked in constant time), so it is never sent and a
  captured handshake cannot be replayed. Revoke a token with `bedside token
  revoke NAME`; to rotate one, revoke it and add a new one, which also ends
  the connections made with the old secret. Tokens do not
  expire. The strength is all in the secret's randomness (a recorded
  handshake lets its holder test guesses offline), so use only secrets that
  `bedside token add` made, never a password.
- **What encryption protects.** An attacker on the path sees only the
  token name, the timing and the sizes of what goes by; cannot read,
  change, replay or reorder it; and cannot pose as the daemon without the
  token's secret. They can still cut or slow connections. Anyone who
  holds a token (or the daemon's tokens file) can pose as that daemon to
  that token's clients, and read what a recorded session of it carried
  only if they also held an ephemeral key, which never leaves memory.
  A session keeps its keys for as long as it lasts (no rekeying): its
  record counter has 64 bits, and each record is at most 64 KiB.
  The local socket is never encrypted.
- **What it does not protect.** With `auth = "off"` the traffic is
  neither encrypted nor integrity-protected, and the client does not
  authenticate the daemon: anyone on the path can read the metrics and
  process names that go by, and pose as a daemon.
- **Safe setups.** Listen on a private, encrypted network: a Tailscale or
  WireGuard address, or `127.0.0.1` behind an SSH tunnel. For the history
  collector and bedside-client programs, simpler still: skip TCP and use
  `ssh HOST bedside connect --stdio` (see [Over SSH](#over-ssh)), which
  SSH authenticates and encrypts (the TUI reads remote hosts over TCP
  only). With tokens, `listen` on a LAN address is reasonable, a LAN you
  do not fully trust included.
  Never expose the port to the internet, and do not run `auth = off` on
  anything but loopback or a network where every host may read
  everything.
- **Before authenticating** a TCP client may only send its hello and the
  key exchange (1 KiB frames, 10 s to finish); anything else closes the connection.
  64 connections are served at once, 8 of them kept for local clients; one
  address (or IPv6 /64) holds at most 32, of which at most 8
  unauthenticated, one token at most 16, and idle connections close after
  30 s. Many addresses together can still keep new TCP clients from
  connecting. An authenticated client that sends many requests takes turns
  with the others and does not hold up the samples, but a single expensive
  query is answered whole: it is trusted not to send those all the time.
- **What it serves.** Over TCP the API is read-only: no request names a
  file or writes data; `reload`, the storage settings and new marks are refused.
  Process command lines (`proc_args`) and the
  environment variables a listening-sockets request names (`proc_env`)
  go by default (`"auto"`) to trusted local clients and to TCP clients that
  authenticated with a token (so over an [encrypted](#encryption)
  session), and to no other TCP client: those get program names and
  `env=withheld`. Command lines and environments carry secrets (passwords
  in arguments, API keys in variables), and the defaults are for the owner
  of the machine and their own clients: such secrets never cross a network
  in the clear, nor go to a client that did not prove who it is.
  `"local"` keeps the details to local clients, `"none"` from everyone,
  and `"all"` sends them to every client, in the clear too, as the owner's
  explicit choice; even then environments never go to a client of
  `auth = "off"`. docs/CONFIG.md has the table. The macOS root helper
  reads no environments unless it was set up with `--allow-env`, and then
  only of processes that are wholly (effective, real and saved user) those
  of the user that asks it (any for root): macOS keeps even your own
  processes' environments from your other programs, and that option ends
  it for any program that runs as you.
- **What runs as root.** The macOS helper serves only from a program that
  nobody but root can replace: the file and every directory above it must
  belong to root and not be writable by others. `bedside service
  helper-plist` says how to install such a copy. Its socket is mode 0600
  and serves the one user named in the plist.
- **Files.** The daemon's log file is mode 0600, like its data. Without
  `HOME` the daemon does not start on paths in /tmp, where anybody could
  have put a config; it warns when others can write to its config or data
  directory.
- **The local socket** is mode 0600 in a directory created mode 0700, and the daemon
  also checks that each connecting process runs as its own user (or
  root); Windows pipes [refuse remote opens](#the-local-socket). Anyone who can run as your user can read everything,
  as with any of your files.

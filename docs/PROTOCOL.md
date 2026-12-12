# bedside daemon protocol (version 3)

The daemon serves a **read-only** binary protocol on a Unix socket (default
`$XDG_RUNTIME_DIR/bedside.sock`, else `<data>/sock`, mode 0600) and on optional
TCP listeners (`[api] listen = ["100.x.y.z:7777"]`). TCP clients can be
required to authenticate with a per-client token (see
[Authentication](#authentication)). All integers are little-endian.

## Compatibility

The protocol version is the info's `proto` (this document: 3). Within a
version a daemon only adds: info keys, series, requests, request flags,
fields of JSON and text answers, and error names. So a client written for
version `N`:

- talks to any daemon whose `proto` is `N`, older or newer than itself;
- ignores info keys, series, fields and lines it does not know, and treats
  an `E` name it does not know as a generic error;
- checks the info before a request that came later (`listening=1`,
  `job_groups=1`, `procs=`, `sensors=1`, `agents=`, `alerts=1`), or treats `E`
  `UnknownRequest` as "not served here";
- treats a series missing from the directory (or a `NONE` value) as not
  measured on that host, and a missing info key as unknown.

A change that would break such a client (a frame read differently, a
request removed) comes with a new `proto`. A client should refuse a daemon
whose `proto` it was not written for, and say which versions it speaks,
rather than guess; the token handshake (`a`, version 2) is the only step
that happens before the info can be read. bedside itself speaks only the
current version.

## Framing

Both directions use frames:

```
u32 len      length of type + payload (1 .. 1 MiB for requests, .. 16 MiB for responses)
u8  type
payload[len - 1]
```

`str16` = `u16 n` followed by `n` bytes of UTF-8. A client may pipeline
requests; responses come in request order, interleaved with live frames if
the client subscribed. A subscribed connection takes every other request
too (one connection can carry live samples and history): each request
other than `s` gets exactly one answer frame (or `E`), and every frame
that is not `L` or `D` answers the oldest such request not yet answered. Errors produce an `E` frame instead of the expected
response. Clients that send malformed frames (len 0 or over 1 MiB) are
disconnected.

Limits:

- **Response size.** No response is larger than 16 MiB. A query whose `R`
  frame would be larger (16 bytes per bucket per series, plus names) gets
  `E TooLarge`; one over 200 000 buckets, or with times outside ±2^62 s or
  `end <= start`, gets `E BadRange`. The CLI applies the same rule to
  `--since`/`--until` when it reads the data files itself.
- **Back-pressure.** While more than 8 MiB of a client's output is unread,
  the daemon stops reading that client's requests (pipelined requests wait
  in the socket); it answers them once the client has read enough. So one
  answer of up to 16 MiB always goes out whole, beyond the 8 MiB backlog.
  A subscriber whose unread output passes 8 MiB (it stopped reading the
  live stream) is disconnected.
- **Clients.** At most 64 clients are served. A client that has not
  subscribed and for 30 s has neither sent a request nor read any output is
  disconnected. When all 64 slots are taken, a new connection displaces the
  longest-idle client that has not subscribed; only if all 64 are
  subscribed is the new connection closed at once. On the local socket
  the daemon serves only processes of its own user (and root).

## Over a byte stream

`bedside connect --stdio` copies bytes unchanged between stdin/stdout and the
daemon's local socket, so the same frames run over any transport that gives
a pair of pipes, such as `ssh HOST bedside connect --stdio`. The daemon sees
a local client: no authentication step. The connection ends when the daemon
closes it; the end of stdin half-closes it.

It finds the socket as the daemon does (`[api] socket` in the config file,
else the default; `--config` and `--socket` override). When no daemon runs
there (no socket or pipe, or nothing listening on it), it writes nothing,
says so on stderr and exits with status **69** (EX_UNAVAILABLE); any other
failure exits with 1 (as every failure did up to bedside 0.3.0). Over ssh, a
client can so tell:

| exit status | meaning |
|-------------|---------|
| 127 | `bedside` not found: not installed on the host, or not on the `PATH` of a non-interactive shell (below) |
| 69 | no daemon runs on the host |
| 255 | ssh itself failed (host unreachable, authentication) |
| 1 | another failure (stderr says which) |

A command run by ssh gets a non-interactive shell, which does not read the
profile that puts `~/.local/bin` (where `install.sh` and INSTALL.md put
bedside) on the `PATH`; macOS gives it `/usr/bin:/bin:/usr/sbin:/sbin`. Run

    ssh HOST "sh -c 'PATH=\"\$HOME/.local/bin:\$PATH:/usr/local/bin:/opt/homebrew/bin\"; exec bedside connect --stdio'"

(the remote command bedside-client's `transport::ssh_command` sends; the
outer quotes keep the local shell from taking the inner ones), or give the
full path.

## Authentication

TCP clients can be required to prove they hold a per-client secret before
anything else is served. The Unix socket never asks: its file mode already
limits it to the user. No secret crosses the wire, so this works over plain
TCP without TLS. By itself it does not encrypt the data, which stays
readable to anyone who can watch the network path: a tailnet or another
encrypted link protects it, or the optional encrypted session
([Encryption](#encryption)), which the same token keys.

**Daemon side.** `[api] auth` picks the mode:

| mode | TCP clients |
|------|-------------|
| `required` | must authenticate first; anything else gets `E AuthRequired` and the connection is closed |
| `off` | no authentication: every request is served |

Any other value (including the former `optional`) is a config error and
the daemon does not start.

When `auth` is not set it is `required` if the tokens file exists and `off`
(with a warning at start when TCP listeners are configured) if it does not.
`required` without a tokens file is an error.

The tokens file (`[api] tokens`, default `~/.config/bedside/tokens`) has one
line per client, `NAME SECRET [extra]`: the name (letters, digits, `.`,
`_`, `-`, at most 64) and a 256-bit secret as 64 hex digits; `#` starts a
comment. It must belong to the daemon's user and be readable by nobody else
(mode 0600 or stricter): the daemon refuses to start otherwise. The daemon
re-reads it when it changes (checked at each handshake, and every minute
while authenticated clients are connected), so `bedside token revoke` takes
effect without a restart and closes the revoked client's open connections.
A file that becomes unreadable, public or malformed accepts nobody until it
is fixed.

**Handshake.**

```
client                                  daemon
a   (no payload)                  ->
                                  <-    A   u8 mode, 32-byte nonce
h   str16 name, 32-byte MAC       ->
                                  <-    K   name           (or E, then close)
i, s, q, ... (see Requests)
```

- `a` asks for a challenge. `A` carries the daemon's mode (`0` off, `2`
  required; `1` is not used) and, with mode 2, a nonce from the OS
  random source, new for every connection. On the Unix socket and with auth
  off the answer is `A` with mode 0 and no nonce: nothing more is needed.
  (An `a` may carry a capability byte, and `A` then one more byte; see
  [Encryption](#encryption).)
- `h` answers with the client's name and
  `MAC = HMAC-SHA256(secret, nonce || "bedside-auth-v1")` (32 bytes). The
  daemon compares it in constant time (an unknown name costs the same HMAC)
  and answers `K` with the name; from then on every request is served.
- Each nonce takes one response, and each connection gets one challenge.
  A response seen on the network is useless on another connection, whose
  nonce differs.

Errors close the connection after the `E` frame (the daemon reads and drops
the rest of the client's input for up to 2 s, so the frame is not lost to a
reset):

| `E` text | when |
|----------|------|
| `AuthRequired` | auth = required and the first request is not `a` |
| `AuthFailed` | unknown name, wrong or revoked secret |
| `AuthCorrupt` | a malformed `h` |
| `AuthState` | `h` without a challenge, a second `a`, or `a` after authenticating |
| `RateLimited` | too many failed attempts from this address |
| `EncryptRequired` | `[api] encrypt = "required"` and the client did not ask for encryption in `a`, or answered with `h` ([Encryption](#encryption)) |

**Limits before authentication.** A TCP client that has not authenticated
(auth = required) may send frames of at most 1 KiB and must finish the
handshake within 10 s; when all 64 client slots are taken, such clients
are displaced before authenticated ones. One source address (IPv6 by /64)
holds at most 8 such connections; a ninth displaces its own oldest. The malformed-frame and idle rules
above apply too. Failed attempts are limited per source address (IPv6 by
/64): after a failure the address may try again only after 1 s, and five
failures within 10 minutes block it for 5 minutes (`E RateLimited` at `a`).
A success clears its record. Failures are logged with the address and the
claimed name, never the MAC; the daemon keeps at most 256 addresses.

**Clients.** A client always starts with `a`. Mode 0 (no nonce): it goes
on without a token. Mode 2 without a token for the host: it stops after
`A` and reports that the host needs a token. Any `E` during the handshake
is an authentication failure.

Clients show an authentication failure as its own state ("auth failed"),
not as an unreachable host, and do not retry it on their own: retries
would only run into the rate limit.

## Encryption

A daemon and a client built with the `encrypt` Cargo feature can run the
TCP connection as an encrypted session, keyed by the same token. It is
off unless configured: `[api] encrypt` on the daemon, a host's `encrypt`
on the client, each `"off"` (the default), `"on"` (encrypt when the other
side can) or `"required"` (never in the clear). Encryption needs `auth =
"required"`: a daemon with `encrypt` set and auth off does not start. The
Unix socket is never encrypted.

**Negotiation.** It is part of the authentication handshake and only adds
to it, so clients and daemons that know nothing of it work as before:

```
client                                  daemon
a   u8 caps                       ->
                                  <-    A   u8 mode, 32-byte nonce, u8 caps
x   str16 name, 48-byte Noise msg ->
                                  <-    X   48-byte Noise msg     (or E, then close)
records, both ways (below)
```

- **caps** bits: `1` encryption (in `a`: the client wants it; in `A`: the
  daemon offers it), `2` required (in `A`: the daemon serves TCP clients
  only encrypted). A client that asks sends `a` with the caps byte `1`.
  A daemon that encrypts (`on` or `required`) answers such an `a` with the
  caps byte appended to `A`; to an `a` without one it answers the `A` of
  every earlier version, and a daemon with `encrypt = "off"` or without the
  feature never appends one, so a client sees no caps byte where
  encryption is not offered. Bytes after a caps byte are reserved.
- Where both want it (the client asked, `A` offers), the client answers
  with `x` instead of `h`: its token name, then the first message of a
  Noise handshake. The daemon answers `X` with the second message, or `E`
  and closes as for `h` (`AuthFailed` for an unknown name or wrong secret,
  `AuthCorrupt` for a malformed `x`, `AuthState` for an `x` after an `a`
  that did not ask, the same rate limits). After `X` the client is
  authenticated (there is no `K`) and every byte that follows, in both
  directions, is a record.
- A daemon with `encrypt = "required"` answers an `a` without the caps bit
  `E EncryptRequired` and closes, before drawing a nonce, and so too `h`.
  A client with `encrypt = "required"` stops after an `A` that does not
  offer encryption (or does not ask for a token, which keys it) and
  reports it; with `"on"` it goes on with `h` as before.

**The handshake** is
[Noise](https://noiseprotocol.org/noise.html) `Noise_NNpsk0_25519_ChaChaPoly_SHA256`:
pattern NN with the pre-shared key mixed in first (`psk0`), the token's
256-bit secret as that key, X25519, ChaCha20-Poly1305 and SHA-256. Both
messages carry an ephemeral public key and an empty payload (32 + 16
bytes). The prologue is

```
"bedside-noise-v1" || c || A || name
```

where `c` is the caps byte the client sent in `a`, `A` the whole payload
of the daemon's `A` (mode, nonce, caps) and `name` the token name's
bytes. Both sides build it from what they sent and received, so:

- the first message proves the client holds the secret (its tag is keyed
  by it), the second that the daemon does: each side authenticates the
  other, which the HMAC response does not do for the daemon;
- the nonce in the prologue makes an `x` good for one connection: one
  recorded on the network fails on any other;
- once both sides go on to the Noise handshake, an attacker who changed
  a caps byte, the mode or the nonce on the way breaks it (`AuthFailed`):
  the session's terms are the ones both sides sent (an attacker who keeps
  them from getting there at all is the downgrade below);
- the ephemeral keys (`ee`) give every session fresh keys: a token that
  leaks later does not decrypt a recorded session (forward secrecy).

An unknown name runs the same handshake with a key nobody holds, so the
time it takes does not tell names apart; the tag checks are constant time.

**Records.** After `X`, each direction is a sequence of records:

```
u16 n        length of what follows (little-endian), 17 .. 65535
ciphertext   n bytes: ChaCha20-Poly1305 of 1 .. 65519 bytes, then its 16-byte tag
```

Each record is a Noise transport message: the key is that direction's
half of the handshake's `Split()`, the nonce the count of records before
it in that direction (from 0), the associated data empty. The plaintext
of the records, concatenated, is the frame stream of an unencrypted
connection; records do not follow frame boundaries. A record whose tag
does not verify (changed, replayed, dropped, reordered or from the other
direction), or a length under 17, ends the connection without an answer.
The counter never repeats: a direction that reached 2^64 - 1 records
would end the connection (at one record a nanosecond, in 584 years). The
frame limits (1 MiB requests, 16 MiB answers) apply to the plaintext.

**Test vectors.** With the secret `00 01 02 … 1f`, the `A` payload `02`,
`a0 a1 … bf`, `01` (mode 2, that nonce, caps 1), client caps `01`, name
`laptop`, and the ephemeral private keys `10 11 … 2f` (client) and
`50 51 … 6f` (daemon):

```
x message  d89e3bad79437dbed9f843418304f460ff05c7fe81fe4a9577a804cb9367ff666395d57fa64bf22b1165e7a14a0fe68c
X message  392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1ca1d5a6c78144411055505b148ad2356f
first client record, of the frame 01000000 69 (i)
           1500bb7c5ff2fee86bc8d9f087f3bc72720498ae926448
first daemon record, of the frame 05000000 49 686f7374 (I host)
           19003b60d3786cbfe0dd592c851fc0f7b203b61aed763b24fed76e
```

bedside-client's `secure::tests::test_vector` checks these; they were
computed independently with the Python
[noiseprotocol](https://pypi.org/project/noiseprotocol/) package (0.3.1).

**What it protects, and what not.** On an encrypted connection a passive
observer sees the timing and sizes of records and the token name in `x`
(as in `h`), not their content; an active one can delay, drop or cut the
connection, but not read, change, replay or reorder what is in it, or pose
as the daemon without the token's secret. A client with `"on"` gets
none of this against an active attacker: one who strips the caps byte
from `a`, or answers in the daemon's place with an `A` that does not
offer encryption (or mode 0), gets it to go on as without encryption,
and in the second case with no proof it reached the real daemon. Only
the client's own `"required"` rules that out for the client. A daemon's
`"required"` rules out serving anything in the clear, whatever the
client. Anyone holding a token can still pose as the daemon to that
token's client; a token's secret is in the daemon's tokens file, so that
file must stay private. The daemon's resource limits (before and after
authentication) are those above.

## Requests

| type | name        | payload | response |
|------|-------------|---------|----------|
| `a`  | auth hello  | none, or u8 caps (see Encryption) | `A` (see Authentication) |
| `h`  | auth response | str16 name, 32-byte HMAC | `K`, or `E` and close |
| `x`  | key exchange | str16 name, 48-byte Noise message (see Encryption) | `X`, or `E` and close |
| `i`  | info        | none | `I` |
| `s`  | subscribe   | none, or u8 flags (1 = `ms`: sample times to the millisecond; see [Live sample times](#live-sample-times)) | `D`, then `L` every sample (and a new `D` before the first `L` whose directory changed) |
| `c`  | query       | i64 start, i64 end, u32 step, u16 n, n × str16 name | `C`, or `R` when that is not larger |
| `j`  | jobs        | i64 since (0 = live jobs only), optional u8 flags (1 = `groups`: the finished jobs since `since` summed by label instead of listed; daemons with `job_groups=1` in their info) | `J`; with `groups`: `live`, `from`, `groups` (label, jobs, wall_s, used_core_h, res_core_h, cores_p95_max, mem_peak, vram_peak, gpu_h, e_gpu_wh, wh, last; the most energy first, at most 200), `groups_more`, and `oldest` when the files keep less than asked |
| `k`  | job series  | str16 key (lease id such as `L123`, or the job's unit name) | `C` or `R` (tier `job`), as for `c` |
| `p`  | processes   | u8 sort key (0 cpu, 1 mem, 2 disk, 3 net, 4 energy, 5 time), u16 n | `P` |
| `n`  | sensors     | none | `N` |
| `g`  | agents      | i64 since (0 = no per-day rows), u8 flags (1 = no details, 2 = `periods`: per-kind totals for today, yesterday, the last 7 and 30 days; 0x10, 0x20, 0x40 = leave input, cached input or output tokens out of the rates: `tok_min`, `spark`), optional u16 days (with 2: a period of the last that many days too, named `<days>d`) | `G`; with `periods`, `oldest`: the first day kept |
| `l`  | reload      | none | `O`; over TCP always `E` `LocalOnly` |
| `w`  | alerts      | none | `W`; `E` `NoAlerts` from a daemon without alert rules |
| `t`  | listening sockets | none, or u16 n, n × str16 environment variable name (see "Listening sockets") | `T` (daemons with `listening=1` in their info) |

The info says which of `p`, `n` and `g` a daemon serves (`procs=…`;
`sensors=1`, absent where the platform has no sensor readings; `agents=…`,
absent with `agents = false`); clients send them only then, and show no
process, sensors or agents box otherwise.

`l` makes the daemon re-read `[retention]`, `[budget]` and `[alerts]` (with
`[alerts.rules]`) from its config file, as SIGHUP does (`bedside reload`
sends it); the tiers and budgets apply from the next retention pass (the
hourly seal), jobs' retention from its next daily pass, the alert rules
from the next sample (the info's `alerts=1` comes or goes at once). It is the only request that changes anything, so it is
served on the local socket or pipe only: a TCP client gets `E` `LocalOnly`
(authenticated or not). A config file the daemon cannot parse is answered
`E` `ReloadFailed` and the settings stay as they were.

### Alerts (`w` → `W`)

A daemon with alert rules ([ALERTS.md](ALERTS.md)) says `alerts=1` in its info;
clients send `w` only then (an older daemon answers `E` `UnknownRequest`,
one without rules `E` `NoAlerts`). `W` is text: a header line
`t=<unix seconds>`, then one line per alert, active ones first and then the
recent cleared ones, newest first. A line is tab-separated `key=value`
fields in any order; unknown keys must be ignored, and values hold no tabs
or newlines:

| key | meaning |
|-----|---------|
| `state` | `active` or `cleared` |
| `rule` | the rule's name (`[alerts.rules]`) |
| `subject` | what it fired on: a series (`cpu`, `t.cpu`), a percentage (`fs.root.free%`), `host.<name>.up`, `agents.cost.today` or `agents.<kind>.cost.today`, a waiting session (`agents.<kind>.<first 8 characters of its id>`), a job that ended (`jobs.<lease>`) |
| `since` | when it fired, Unix seconds (a job's: when the job started) |
| `until` | when it cleared (cleared alerts only; a job's: when it ended) |
| `value` | the value that fired it (a waiting session's: seconds waited; a job's: its run time in seconds) |
| `peak` | the furthest past the limit it went while active |
| `limit`, `op` | the rule's limit and comparison (`>`, `>=`, `<`, `<=`); neither for a job |
| `msg` | one line describing it |
| `notified` | `1` when its firing was notified (desktop or command); absent: not |

```
t=1797069060
state=active	rule=disk_full	subject=fs.root.free%	since=1797069018	value=9.2	peak=8.7	limit=10	op=<	msg=fs.root.free% 9.2 < 10
state=cleared	rule=cpu_busy	subject=cpu	since=1797061000	until=1797061900	value=93.5	peak=99	limit=90	op=>	msg=cpu 93.5 > 90 for 5m; cpu back to 71 after 15m (worst 99)
```

`bedside_proto::alerts` parses and writes it; the daemon's history file
(`alerts` in its data directory) holds the same lines after a `#` comment.

### Processes (`p` → `P`)

The daemon reads processes only while someone asks: a `p` request starts a
10-second window in which the daemon rescans every 2 s, or every 4 s on a
host with many processes (rates are averaged over the time between two
scans); after it the daemon stops reading `/proc` (or `proc_pid_rusage`)
altogether. The period follows the last scan's process count with
hysteresis: it becomes 4 s when a scan sees more than 1,100 processes and
2 s again when one sees fewer than 900. The answer says which (`interval=`).
Asking more often than that returns the same scan. The first answer
after a pause has no rates yet (`window=0`, rate columns `-`); ask again a
second later (the scan after it comes at most 2 s later, whatever the
period). Process data is **live only**: nothing is stored.

`P` is text. Header lines `key=value` up to an empty line (unknown keys must
be ignored), then one row per process, tab-separated, sorted by the key
(descending), at most n rows (and at most 500):

```
sort=cpu                       the key actually used (an unsupported key falls back to cpu)
keys=cpu,mem,disk,energy,time  sort keys this host supports (net only where per-process
                               network counters exist: macOS with nettop)
energy=est|measured            measured: macOS per-process energy (rusage ri_energy_nj);
                               est: Linux, CPU-time share × CPU package power (RAPL/APU)
procs=412                      processes seen
unreadable=3                   processes whose counters could not be read (other users' on macOS)
window=2.00                    seconds the rates are averaged over (0: first scan, no rates)
interval=2                     seconds between the daemon's scans now (2, or 4 above ~1,000
                               processes); clients need not ask more often
e12span=3600                   macOS: seconds the e12 column covers (the daemon's 12-hour
                               energy ledger has run this long, at most 43200; 0 or absent:
                               no ledger yet)

pid  user  cpu%  mem_bytes  read_B/s  write_B/s  rx_B/s  tx_B/s  watts  name  args
ppid  state  threads  time_s  read_total  write_total  rx_total  tx_total  gpu%  e12_J  sleep
start_ms  pgid  tpgid
```

The second and third lines continue the same row (one line per process on
the wire).
`time_s` is cumulative CPU time (user + system, seconds, TIME+);
`read_total`/`write_total` are cumulative disk bytes (`-` where the rate is
not readable either), `rx_total`/`tx_total` cumulative network bytes of the
open sockets (macOS nettop, only while sorting by network). Sort key 5
(`p` key byte) sorts by `time_s`.

The last three columns (`gpu%`, `e12_J`, `sleep`) are macOS only (`-` elsewhere):

- `gpu%`: share of wall time the GPU ran this process's work over the scan
  window, from the `accumulatedGPUTime` (ns) of each of its Metal clients
  (`AppUsage` of the AGX user clients in the IORegistry, readable without
  root).
- `e12_J`: joules used over the last 12 hours (`e12span`) by every process
  with this one's name. The daemon sweeps `ri_energy_nj` of every readable
  process once a minute, whether or not anyone asks, into 13 hourly buckets
  per name (at most 1024 names); the ledger lives in memory only.
- `sleep`: power assertions the process holds that keep the Mac awake
  (`IOPMCopyAssertionsByProcess`), comma-joined: `sys` (system sleep:
  PreventUserIdleSystemSleep, PreventSystemSleep), `disp` (display sleep),
  `bg` (BackgroundTask, ApplePushServiceTask), `net`
  (NetworkClientActive); `-` for none.

The last three columns came later (bedside after 0.3.0; older daemons end
the row at `sleep`):

- `start_ms`: when the process started, Unix milliseconds. Linux: the
  boot time (`btime` in `/proc/stat`) plus `starttime` (clock ticks, so
  to 10 ms; a clock step moves `btime`, and with it every start, by the
  same step); macOS: `p_starttime` (`sysctl kern.proc.pid`, any user's
  process); Windows: the creation time. With the pid it names one
  process: a pid that was reused has another start, so a client that
  signals a pid it listed can check it first.
- `pgid`: the process group (Linux `/proc/<pid>/stat`, macOS `e_pgid`);
  `-` on Windows.
- `tpgid`: the foreground process group of the process's controlling
  terminal (Linux `tpgid`, macOS `e_tpgid`); `-` without a terminal and on
  Windows. A process with `pgid` = `tpgid` is in its terminal's
  foreground.

A field that is not available is `-` (e.g. disk I/O of another user's process
on Linux, net everywhere but macOS). `cpu%` is of one core (can exceed 100).
`mem` is resident memory (Linux `statm` resident pages; macOS
`ri_phys_footprint`). `args` is the command line (spaces between arguments)
and is sent only to Unix-socket clients unless `[api] proc_args = "all"`
(`"none"` never sends it): command lines can carry secrets, and a TCP client
may be unauthenticated (auth off). More columns may be appended; clients must ignore
them.

### Listening sockets (`t` → `T`)

What listens on the host: every TCP socket in the listen state and every
UDP socket bound to a port and not connected, with the process holding
it, so a client needs no `lsof` or `ss` there. Read only when asked;
nothing is spawned. A daemon older than `t` answers `E` `UnknownRequest`
(clients check `listening=1` in the info first, or map that error to
"not supported").

The request may name environment variables (bedside after 0.3.0): a
payload of u16 n, then n × str16 name, at most 32 names (more are
ignored) of 1 to 128 bytes of printable ASCII without `=` (others are
ignored); a payload that does not decode is `E` `Corrupt`. Older daemons
ignore the payload: their answer has no `env=` header.

`T` is text. Header lines `key=value` up to an empty line (unknown keys
must be ignored), then one row per socket and process, tab-separated,
sorted by protocol, port, address and pid, at most 16,384 rows:

```
t=1795946074          when the list was made
complete=1            0: some processes could not be looked into (other users' without
                      root), so their sockets are missing (macOS) or have no process (Linux)
unreadable=0          processes whose sockets could not be listed
more=12               rows left out past the limit (only then)
source=procfs         procfs (Linux), libproc (macOS, the daemon's user), helper (macOS,
                      every user, through the root helper), iphlpapi (Windows)
env=sent              only when the request named variables: sent, withheld (a TCP
                      client, or proc_args = "none"), unsupported (Windows)

proto  addr  port  pid  ppid  uid  name  args  env
```

- `proto`: `tcp` or `udp`; `addr`: the local address as text (`0.0.0.0`
  and `::` for every address; an IPv6 socket that also takes IPv4 shows
  as `::`); `port`: the local port.
- `pid`, `ppid`, `uid`, `name`: the process holding the socket, its
  parent, the socket's (Linux) or process's (macOS) user, the process name;
  `-` when not known. A socket several processes share (inherited across
  `fork`) is one row per process.
- `args`: the command line, at most 512 bytes; the same rule as for `p`
  (`[api] proc_args`): sent to local clients only by default, `-` when
  withheld.
- `env`: only in answers with `env=sent`: the named variables the process
  has, in the order asked, as `NAME=value` separated by spaces; in each
  value `%`, spaces and ASCII control characters are `%XX` (hex), and a
  value is at most 1024 bytes (cut on a character boundary; bytes that
  are not UTF-8 become U+FFFD). Empty: none of them set; `-`: the
  environment could not be read. Environments are sent to local clients
  under the same `[api] proc_args` rule as command lines, but never to
  TCP clients, whatever it says. Linux reads `/proc/<pid>/environ`
  (another user's only as root). macOS (`KERN_PROCARGS2`) gives an
  unprivileged process only its own environment, so without the root
  helper only the daemon's own row has one; the helper (its `E` query)
  reads them for processes of the user that asks it, the daemon's, and
  for every process only when the daemon runs as root. Windows: not read
  (`env=unsupported`).

More columns may be appended; clients must ignore them.

Sources:

- **Linux**: `/proc/net/{tcp,tcp6,udp,udp6}` (state `0A`, or `07` with
  no remote port for UDP), each socket's inode matched to the
  `socket:[inode]` links in `/proc/<pid>/fd`. The walk over every
  process's descriptors is kept: a later request checks only the kept
  links, and walks again when a socket it has not seen appears, a kept
  link has changed, or the last walk is more than 60 s old (so a process
  that came to share a known socket by `fork` may take that long to
  show). Reading the four tables costs the kernel a few milliseconds on
  a big host (it walks its socket hash tables); a walk about 0.1 s with
  5,000 processes. Without root
  the daemon cannot read other users' descriptors: their sockets come with
  the uid but no process (`complete=0`).
- **macOS**: libproc in the daemon (`proc_pidinfo` `PROC_PIDLISTFDS`,
  then `proc_pidfdinfo` `PROC_PIDFDSOCKETINFO` per socket). Other users'
  processes are readable only through the root helper (`bedside
  macos-helper`, its `S` query); without it their sockets are missing
  (`complete=0`, `source=libproc`).
- **Windows**: `GetExtendedTcpTable` (listeners) and
  `GetExtendedUdpTable`, which carry every socket's owning pid; names and
  parents from the process list. UDP sockets are all listed (the table
  does not say which are connected); `uid` is `-`.

### Sensors (`n` → `N`)

`N` is text: header lines (`t=<unix seconds>`, unknown keys ignored), an
empty line, then one row per reading:

```
group  label  unit  value  [max]
cpu    k10temp Tctl   C    71.50   95
fans   nct6798 fan2   rpm  1203    2400
battery  State  (empty unit)  charging        text value
```

Groups: `cpu`, `gpu`, `soc`, `memory`, `drives`, `battery`, `fans`, `board`,
`power`, `other`, `voltage`, `current` (clients sort unknown groups last).
Units: `C`, `rpm`, `V`, `A`, `W`, `%`, `mAh`, `Wh`, `min`, `cycles`, or empty
for a text value. `max` is a meter's upper bound when known (critical
temperature, fan maximum, design capacity, 100 for percentages).

Sources:

- **Linux**: every hwmon `temp*/fan*/in*/curr*/power*_input` (power
  `_average` when there is no `_input`), labelled `<chip> <label>` (nvme and
  drivetemp chips by their device); readings outside plausible ranges (0,
  −273 °C) are dropped. RAPL package/core power, NVIDIA temperature/fan/power
  (NVML), AMD APU power, and the first `power_supply` of type Battery (charge,
  state, health, cycles, power, voltage, current, temperature, time left).
  Read at most every 2 s (drive sensors every 10 s) while asked.
- **macOS**: every SMC key `T*`, `P*`, `V*`, `I*` of a numeric type, found by
  enumerating the SMC once (about 0.4 s, at the first `n`), grouped by the
  key's prefix (`Tp`/`Te` P/E cores, `Tg` GPU, `Tm` memory, `Ts` SoC, `TB`
  battery, `TH` SSD, `Ta` airflow, `TW` Wi-Fi); absent sensors (≤ 10 °C) and
  limits (round values ≥ 100 W) are dropped. Labels keep the raw key since
  the meaning of most keys is undocumented. Fans (`F<n>Ac`, max `F<n>Mx`) and
  the battery (AppleSmartBattery: charge, state, health from
  `AppleRawMaxCapacity`/`DesignCapacity`, cycles, power, voltage, current,
  temperature, time remaining, adapter watts). Temperatures re-read at most
  every 10 s, rails every 30 s (each SMC read costs ~90 µs).

### Query semantics

The daemon returns `nb = ceil((end - start) / step)` buckets starting at
`start`; bucket `b` covers `[start + b*step, start + (b+1)*step)`. Buckets
are aligned to `start`, not to multiples of `step`: a client that asks
again a few seconds later gets buckets on other boundaries. For bars that
stay put, round `start` down and `end` up to multiples of `step` before
asking (bedside-proto's `align`). It requires
`end > start` and `nb <= 200000`. It picks the coarsest tier whose interval is
`<= step` and whose retention still covers `start` (else the finest tier that
covers it) and aggregates every stored slot (raw values or rollup buckets,
weighted by their `n`) whose time falls in a bucket. The open (unsealed) hour
is included. Unknown names yield a series with scale 0 and no data.

## Responses

| type | name | payload |
|------|------|---------|
| `I`  | info | text, `key=value` lines (see below) |
| `D`  | directory | u32 generation, u16 n, n × (str16 name, u32 scale) |
| `L`  | live sample | i64 t (Unix seconds), u16 n, n × i32 value (index = directory position; `NONE` = -2147483648 missing); to a client that subscribed with the `ms` flag, then u16 milliseconds past `t` |
| `R`  | result | i64 start, u32 step, u32 nb, str16 tier, u16 ns, then per series: str16 name, u32 scale, nb × (i32 n, i32 min, i32 avg, i32 max) |
| `C`  | compact result | as `R`, but per series: str16 name, u32 scale, u32 len, then `len` bytes of packed buckets (below) |
| `J`  | jobs | JSON: `{"live":[...],"done":[...],"agent_coord":true}` |
| `P`  | processes | text (see "Processes") |
| `N`  | sensors | text (see "Sensors") |
| `O`  | reloaded | text: the retention and budgets now in use, and what changed in the alert rules |
| `W`  | alerts | text (see "Alerts") |
| `T`  | listening sockets | text (see "Listening sockets") |
| `A`  | auth challenge | u8 mode (0 off, 2 required), 32-byte nonce with mode 2, u8 caps if the `a` had them and the daemon encrypts |
| `K`  | authenticated | text, the client's token name |
| `X`  | key exchange | 48-byte Noise message; then records (see Encryption) |
| `E`  | error | text (error name) |

In `R`, a bucket with `n = 0` has `min = avg = max = NONE`. Values are
stored integers: real value = value / scale. `n` counts underlying raw
samples. `avg` is the n-weighted mean, rounded. The directory only grows
while the daemon runs (new disks, interfaces or GPUs append entries); the
generation number changes whenever it does. An `L` frame may have fewer
values than the directory has entries; missing trailing values are `NONE`.
An `L` frame's time is whole seconds, unless the client asked for
milliseconds (below).

### Live sample times

A daemon may sample more than once a second (bedside after 0.3.0:
`interval` 0.1, 0.125, 0.2, 0.25 or 0.5; the info then says
`interval=0.25`). Whole seconds would give several samples of one second
the same time, so a client can ask for the milliseconds too, without a new
protocol version:

- **Asking.** The client sends `s` with a flags byte, bit `1` (`ms`) set.
  Other bits are reserved (a daemon ignores those it does not know), as
  are bytes after the flags. A daemon of bedside 0.3.0 or older ignores
  the payload of `s` altogether and goes on as for an `s` without one.
- **Answer.** A daemon that knows the flag ends every `L` frame it sends
  that connection with a u16: milliseconds past `t`, 0 to 999; `t` stays
  Unix seconds, rounded down, as in every `L` frame. It does so at every
  interval, whole seconds too (the milliseconds are then 0). A later `s`
  on the same connection sets or clears the flag for the frames after its
  answer.
- **Clients that do not ask** get the `L` frames of every earlier
  version, byte for byte: no milliseconds, whatever the interval. Samples
  of one second then share a time; such a client takes them in order.
- **Telling them apart.** The client reads the milliseconds when the
  frame has at least 2 bytes after its `n` values; a frame without them
  comes from a daemon that did not take the flag (an older one), and its
  times are whole seconds. A value over 999 is malformed. Bytes after the
  milliseconds are reserved: a reader skips them.

Example: four samples of one second from a daemon with `interval=0.25`,
directory `cpu` (scale 10) and `mem.used` (scale 1). The first sample, as
a client that asked gets it (`t` = 1800000000, values 123 and 2048, 250
ms):

```
15000000 4c 00d2496b00000000 0200 7b000000 00080000 fa00
len 21   L  t                n    cpu      mem.used ms
```

and the same sample as a client that did not ask gets it (as it gets the
samples at 0, 500 and 750 ms: all with the time 1800000000):

```
13000000 4c 00d2496b00000000 0200 7b000000 00080000
```

`bedside_proto::decode_live_time` reads both forms (`decode_live` the
seconds alone); bedside-client's `Client::subscribe` asks, and its samples
give `Sample::time_ms`, `Sample::subsec_millis` and a `system_time` to the
millisecond.

**History is per second.** The store's raw tier has one slot a second
(or one per `interval` above a second), so a daemon that samples faster
stores the first sample of each second (and readings that only a later
one of that second has); history queries (`c`, `k`) keep
their whole-second times and steps, and the sub-second samples are live
only ([FORMAT.md](FORMAT.md)).

`C` carries the same buckets as `R` in less space (a 7-day query of every
series is about a seventh of the `R` size, as most buckets are empty or
close to the one before). Its packed buckets are, for each bucket with
`n > 0`: varint count of empty buckets before it, varint `n`, svarint
`avg` minus the previous such bucket's `avg` (0 before the first), svarint
`avg - min`, svarint `max - avg`; then the varint count of trailing empty
buckets, if any. (varint: unsigned LEB128; svarint: zigzag, then varint.)
The daemon answers with `R` instead when that would be no larger, so an
answer never exceeds the `R` size the limits are stated in. Clients accept
both. (Protocol 2 had a query `q` answered only by `R`; it is gone, and a
daemon answers it `E` `UnknownRequest`.)

### Error names

The text of an `E` frame is one of these names (the handshake's are under
[Authentication](#authentication)); clients treat a name they do not know
as a generic error:

| `E` text | when |
|----------|------|
| `BadRange` | a history query with `end <= start`, times outside ±2^62 s, or over 200 000 buckets |
| `TooLarge` | a history answer would exceed 16 MiB |
| `Corrupt` | a request payload that does not decode |
| `UnknownRequest` | a request type the daemon does not know |
| `NoJobs` | `k` to a daemon with job tracking off |
| `NoAgents` | `g` to a daemon with coding-agent tracking off |
| `LocalOnly` | `l` over TCP |
| `ReloadFailed` | `l` when the config file could not be applied |
| `NoAlerts` | `w` to a daemon without alert rules |
| `Sys` | `a` when the daemon could not draw a nonce; `t` when it could read no socket table |

### `J` objects

`agent_coord` is whether agent-coord's `state.json` exists in
`agent_coord_dir` when the reply is made (false: agent-coord is not
installed, so there is nothing to track); a daemon with tracking off answers
`{"live":[],"done":[]}`. Clients treat a missing `agent_coord` as true.

`done` holds the summaries of jobs that ended at or after `since` (fields as
in [FORMAT.md](FORMAT.md#yyyy-mmjsonl-summaries)). The daemon keeps the
summaries of the last 25 hours in memory (loaded from the month files at
start, appended as jobs end; at most 20,000 jobs or 16 MiB, oldest dropped
first), so a `since` within them reads no file; one reaching back further
reads the month files.

Clients ask incrementally: the first request has `since` = now − 24 h; once
they hold an answer, `since` = the newest `end` they hold − 120 s (never
earlier than now − 24 h). They merge each answer's `done` into their list,
keep a job once (same `lease`, `unit`, `start` and `end`; the overlap
repeats a few), drop jobs that ended more than 24 h ago, and replace `live`
with the answer's. So after the first answer a request carries the running
jobs and only the few that ended since, not the whole day (on a busy host,
about 450 KB every 2 s before). An answer covering more than asked is merged
the same way. `live` holds running jobs
with the same fields except `end`, plus `agent_kind` and `agent_session`
when a coding-agent session runs the job (the session id only where `g`
would send details), and `"now"`: an object of the latest
value of each job series (real units: `cpu` cores, `mem` MiB, `vram` MiB,
`sm` %, `w` watts, `psi.*` %; a series without a value is left out), and
`"spark"`: the last 60 `cpu` readings (cores, oldest first, `null` = none).
A numeric field the host cannot measure is `null` (macOS: the pressure and
GPU fields); clients treat it as unavailable ("n/a"), not as an error.

### `G` object (coding agents)

JSON: `t` (the daemon's time), `details` (whether repository paths,
worktrees, branches, working directories, session ids and titles are
included), `kinds` (agents with logs on the host), and:

- `live` (at most 64): agent processes, each matched to the newest session
  log of its kind with the same working directory, and logs written in the
  last 15 minutes that no process claimed: `kind`, `pid` (0: no process found), `state` (`working`:
  log written in the last 30 s, the process tree above 5 % CPU, or a turn
  of the session (or of one of its subagents) still open, for up to 30
  minutes after its log's last write: a long generation or tool run; `idle`:
  a process otherwise; `recent`: no process), sorted working first, `model`, `start`, `last` (Unix seconds),
  `subagents`, `subs_active` (subagents with a turn open), `procs`, `cpu`
  (% of a core over the process tree, `null` until two readings), `rss`
  (bytes), `tok_min`, the session's tokens `in`, `out`, `cache_r`,
  `cache_w`, `reason`, `tok` (sum of the first four), `cost` (USD or
  `null`), and with details `session`, `cwd`, `repo` (git root),
  `worktree`, `branch`, `title`. Only when there is something to say:
  `spark` (the session's tokens per minute, oldest first) and the
  agent-coord jobs it runs, `jobs` (lease ids), `jobs_cpu_h` (their CPU
  hours) and `jobs_mem_peak` (bytes).
- `unpriced`: the models of the `live` sessions whose cost is `null`
  because the price table has no entry for them (empty when every one is
  priced; absent from older daemons).
- `today`: today's totals per kind (`in` … `tok`, `cost`, `reqs`,
  `sessions`, `active_min`, and `unpriced` when some of the kind's
  tokens that day are of models without a price: their names).
- `periods` (flag 2 only): one object per period, `name` (`today`,
  `yesterday`, `7d`, `30d`, `<days>d`), `from` (its first local day) and
  `kinds` (the fields of `today`); `oldest` is the first day kept.
- `days`: per-day rows since `since`: `day` (local `YYYY-MM-DD`), `kind`,
  `model`, `repo` (empty without details) and the fields of `today`.
- `limits`: plan-limit use where the log records it (Codex): `kind`,
  `name` (`5h`, `week`), `used_pct`, `resets_at`, `ts`.
- `spark`: the host's tokens per minute over the last 60 minutes, oldest
  first.
- `scan`: how the logs are looked at: `mode` (`inotify`, `fsevents` or
  `poll`), `dirs` (log directories known) and `watched` (of them, those
  whose changes the system reports), `logs`, and since the daemon started
  `fs_ops` (stats, opens and directory reads of logs, their directories
  and OpenCode databases) and `passes`.
- `unsaved` (only then): why the daemon saves none of its agent totals
  (its agents files are a newer build's format, FORMAT.md); it counts
  from scratch in memory.

Details are sent to Unix-socket clients and withheld from TCP clients
unless `[api] agent_details = "all"`; `"none"` withholds them from both.
Flag 1 withholds them for this request (the TUI's privacy levels).
A daemon with tracking off answers `E` `NoAgents`.

## Info keys

| key | example | meaning |
|-----|---------|---------|
| `host` | `gpu-box` | hostname |
| `version` | `0.1.0` | bedside version |
| `proto` | `3` | protocol version (2: TCP authentication; 3: the query is `c`, answered in packed form) |
| `auth` | `required` | the TCP auth mode: `required` or `off` |
| `interval` | `1` | sampling interval, seconds; a fraction (`0.25`) when the daemon samples more than once a second (bedside after 0.3.0), whose store still keeps one sample a second |
| `source` | `daemon` | `daemon`, or `local` in a standalone TUI |
| `impl` | `bedside` | the daemon's implementation |
| `os` | `linux` | `linux`, `macos` or `windows` |
| `cpu` | `Ryzen 5 5600X 6-Core` | CPU model (ARM without a model name: the core, `Cortex-A72`) |
| `cores` | `12` | logical CPUs |
| `cores.e` | `2` | efficiency cores (Apple Silicon; they are `c.0 .. c.(e-1)`) |
| `gpu.<p>` | `gpu.g0=RTX 3090` | one per GPU; `<p>` is the series prefix: `gN` NVIDIA, `aN` AMD, `m0` Apple, `v0` Broadcom V3D (Raspberry Pi) |
| `gpu_series.<p>` | `gpu_series.a0=amd,a0.u,a0.vram,a0.vramt,a0.pw,a0.t` | one per GPU (bedside after 0.3.0): its vendor (`nvidia`, `amd`, `apple`, `broadcom`), then the names of its usage (%), memory used and memory total (MiB), power (W) and temperature (°C) series, comma-separated, empty where it has none. Later versions may append fields. Read it instead of guessing names from the prefix letter; for older daemons the names follow the prefix as in [Series](#series) |
| `board` | `board=Raspberry Pi 4 Model B Rev 1.2` | Linux: the device tree's model (ARM boards); absent elsewhere |
| `if.<name>` | `if.eth0=ether` | interface kind: `ether`, `wifi`, `tailscale` or `vpn` (WireGuard) |
| `fs.<label>` | `fs.root=/` | mount point of filesystem series `fs.<label>.used`, `.size` and `.avail` (see [Series](#series)); labels hold only letters, digits, `_` and `-` |
| `fs.<label>.dev` | `fs.nas.dev=sdb,sdc,sdd` | block devices (`d.<d>` series) under the filesystem: the disk of a partition, the slaves of a dm/md device, the member disks of a ZFS pool (Linux) |
| `home_fs` | `home_fs=root` | label of the filesystem that holds the daemon user's home directory (bedside after 0.3.0; absent when it is none of the `fs.<label>`) |
| `boot` | `1795946074` | boot time, Unix seconds (uptime = sample time − boot) |
| `addr.<if>` | `addr.eth0=192.168.1.5` | first IPv4 address of the interface when the host description was made |
| `rapl` | `helper` | how CPU package power is read: `direct`, `helper` |
| `note.rapl` | text | why CPU power is unavailable |
| `note.power` | `IOReport unavailable` | macOS: why the `p.*` power series are missing |
| `helper` | `1` | macOS: the root helper (`bedside macos-helper`) answers |
| `nvml_paged_kib` | `18868` | NVML init memory paged out at start |
| `price_per_kwh`, `currency` | `0.55`, `$` | from the config |
| `baseline_watts`, `psu_efficiency` | `30`, `0.9` | wall-power estimate parameters |
| `jobs` | `1` or `0` | `1`: per-job tracking of agent-coord leases is active (Linux: cgroups; macOS: process trees); `0`: off (`jobs = false`) |
| `job_groups` | `1` | the daemon takes `j`'s `groups` flag (with `jobs=1`) |
| `procs` | `cpu,mem,disk,energy` | the daemon answers `p`; the sort keys it supports |
| `alerts` | `1` | the daemon has alert rules and answers `w` (absent: no rules, or built without the alerts feature) |
| `sensors` | `1` | the daemon answers `n` |
| `listening` | `1` | the daemon answers `t` (absent from older daemons) |
| `agents` | `claude,codex` or `none` | the daemon answers `g`; the agents with logs on the host (absent: `agents = false`) |
| `fan.N`, `fan.N.max` | `fan.0=Fan 1`, `fan.0.max=5779` | label and maximum rpm of fan series `fan.N` |
| `store.<c>` | `store.raw=9646899,2306867,2592000,52428800,102` | disk use of `raw`, `1m`, `15m` or `jobs`: bytes, bytes per day (recent growth; empty until known), retention seconds, budget bytes (empty: none), files. Measured every 5 minutes and after each seal or reload |
| `store.total` | `store.total=12416613,2563787,,1073741824,144` | the four together: bytes, bytes per day, (empty), `[budget] total`, files |

Unknown keys must be ignored.

The info describes the host as the daemon sees it at the time: it is
rebuilt every minute, and (bedside after 0.3.0) as soon as a series is added,
before the new directory goes out. A subscriber that sees the directory's
generation change and wants the names of the newcomers (a GPU, filesystem,
disk or interface that appeared) asks for `i` again on the same connection.
The daemon does not push info frames: on a subscribed connection every
frame but `L` and `D` answers a request.

## Series

Names are dot-separated; `<d>` is a block device, `<if>` a network interface,
`N` an index. Unit and scale (stored = real × scale):

| series | unit | scale | notes |
|--------|------|-------|-------|
| `cpu` | % | 10 | busy, all CPUs |
| `cpu.usr`, `cpu.sys`, `cpu.iow`, `cpu.nice` | % | 1 | split (`iow` Linux only) |
| `cpu.e`, `cpu.p` | % | 1 | Apple efficiency / performance clusters |
| `c.N` | % | 1 | per logical CPU |
| `cpu.max` | % | 10 | busiest logical CPU (single-thread saturation the average hides) |
| `cpu.nbusy` | | 1 | logical CPUs at or above 80 % busy |
| `load1`, `load5`, `load15` | | 100 | 1, 5 and 15-minute load averages |
| `cpu.mhz` | MHz | 1 | mean current frequency over all CPUs (Linux `scaling_cur_freq`, else `/proc/cpuinfo`; every 5 s) |
| `procs.run`, `procs.blk` | | 1 | runnable / blocked (Linux) |
| `forks` | /s | 1 | 2 significant digits |
| `psi.cpu`, `psi.mem`, `psi.io` (+ `.f` for "full") | % | 1 | share of the interval stalled, from PSI totals |
| `stall.cpu`, `stall.mem`, `stall.io` (+ `.f`) | ms/s | 1 | the same stall time as milliseconds per second (10× the resolution of `psi.*`; Linux) |
| `mem.total`, `mem.avail`, `mem.used`, `mem.cache` | MiB | 1 | macOS `used` = app + wired + compressed |
| `mem.app`, `mem.wired`, `mem.free` | MiB | 1 | Linux: `wired` = SUnreclaim + KernelStack + PageTables + Percpu, `free` = MemFree, `app` = total − available − wired − `zram.mem` (≥ 0) |
| `mem.comp` | MiB | 1 | macOS compressor; on Linux the compressed size is `zram.mem` |
| `mem.comp.orig` | MiB | 1 | macOS: what the compressor holds, uncompressed (`total_uncompressed_pages_in_compressor`); the Linux analogue is `zram.orig` |
| `mem.press` | | 1 | macOS memory-pressure level: 1 normal, 2 warn, 4 critical (`kern.memorystatus_vm_pressure_level`) |
| `mem.press.pct` | % | 1 | macOS memory-pressure percentage: `100 − kern.memorystatus_level` (0–100, matching Activity Monitor) |
| `mem.dcmp` | /s | 1 | macOS decompressions per second; 2 significant digits |
| `swap.total`, `swap.used` | MiB | 1 | |
| `swap.in`, `swap.out`, `majflt` | pages/s | 1 | 2 significant digits; macOS `majflt` = page-ins |
| `zram.orig`, `zram.mem` | MiB | 1 | |
| `arc.size` | MiB | 1 | ZFS ARC; `arc.hit` % |
| `fs.<label>.size` | MiB | 1 | filesystem size (labels and mount points in the info, `fs.<label>`) |
| `fs.<label>.avail` | MiB | 1 | space available to unprivileged users (`statfs` `f_bavail`, Windows `GetDiskFreeSpaceEx`; bedside after 0.3.0) |
| `fs.<label>.used` | MiB | 1 | size − avail: what users cannot write any more, so used + avail = size as `df` shows it. It counts blocks reserved for root, and space shared by other datasets or volumes of a ZFS pool or APFS container (a pool's size is its datasets' used plus its free space) |
| `d.<d>.r`, `d.<d>.w` | KiB/s | 1 | 2 significant digits |
| `d.<d>.u` | % | 1 | busy time |
| `n.<if>.rx`, `n.<if>.tx` | KiB/s | 1 | 2 significant digits; physical interfaces plus Tailscale and WireGuard (Linux), Wi-Fi/Ethernet/Tailscale (macOS); loopback, veth, docker and bridges are skipped |
| `n.<if>.rxtot`, `n.<if>.txtot` | MiB | 1 | bytes received / sent since the interface came up (normally boot) |
| `t.cpu`, `t.nvmeN`, `t.<d>`, `t.agpu`, `t.ssd`, `t.batt` | °C | 1 | |
| `t.c.N` | °C | 1 | per logical CPU, from Intel coretemp "Core K" (every 5 s); absent on AMD k10temp and macOS |
| `gN.u`, `gN.mu` | % | 1 | NVIDIA GPU / memory controller utilization |
| `gN.mem`, `gN.memt` | MiB | 1 | VRAM used / total |
| `gN.pw` | W | 10 | board power |
| `gN.pl` | W | 1 | power limit (every 10 s) |
| `gN.t` | °C | 1 | |
| `gN.sm`, `gN.mclk` | MHz | 1 | clocks |
| `gN.thr` | | 1 | NVML clock-event-reason bitmask |
| `gN.fan`, `gN.ps` | %, P-state | 1 | every 10 s |
| `gN.enc`, `gN.dec` | % | 1 | NVENC / NVDEC utilization |
| `aN.u` | % | 1 | AMD busy |
| `aN.vram`, `aN.vramt`, `aN.gtt`, `aN.gttt` | MiB | 1 | |
| `aN.pw` | W | 10 | discrete AMD power (an APU's graphics power is `p.apu.gfx`) |
| `aN.t` | °C | 1 | AMD GPU temperature |
| `v0.u` | % | 1 | Raspberry Pi V3D busy: the busiest queue's share of the time in the driver's `gpu_stats` (kernel 6.8+) |
| `pi.uv` | 0/1 | 1 | Raspberry Pi firmware under-voltage alarm (`rpi_volt` `in0_lcrit_alarm`) |
| `m0.u` | % | 1 | Apple GPU active residency |
| `m0.mem`, `m0.memt` | MiB | 1 | Apple GPU: unified memory it has in use / allocated (every few seconds) |
| `m0.t` | °C | 1 | Apple GPU temperature |
| `p.pkg`, `p.core` | W | 10 | RAPL package / cores |
| `p.apu`, `p.apu.cpu`, `p.apu.soc`, `p.apu.gfx` | W | 10 | AMD APU (gpu_metrics) |
| `p.cpu`, `p.gpu`, `p.ane`, `p.dram` | W | 10 | Apple IOReport energy model (4 s averages) |
| `p.sys` | W | 10 | whole Mac, battery controller |
| `p.in` | W | 10 | Mac laptops: power drawn from the adapter, 0 on battery (PowerTelemetryData `SystemPowerIn`, every 10 s) |
| `p.wall` | W | 10 | smart plug |
| `batt` | % | 1 | battery charge; `ac` 1 on external power (macOS, and Linux `power_supply` batteries) |
| `batt.min` | min | 1 | battery time left, or time to full while on AC (macOS `AvgTimeToEmpty`/`AvgTimeToFull`, every 10 s; Linux from energy and power) |
| `batt.w` | W | 10 | battery power, + charging / − discharging (macOS Voltage × Amperage, Linux `power_now` or current × voltage; every 10 s on macOS) |
| `fan.N` | rpm | 1 | chassis fans: macOS SMC `F<N>Ac` (every 10 s), Linux hwmon fans of board/EC chips (`fanN_input`, up to 16); labels in info |
| `t.board` | °C | 1 | hottest motherboard sensor (Super I/O, WMI or EC hwmon chips; Linux) |
| `wifi.rssi`, `wifi.noise` | dBm | 1 | Wi-Fi signal and noise (macOS through `macos-helper`, every 10 s; Linux `/proc/net/wireless`, first associated interface) |
| `wifi.rate` | Mb/s | 10 | Wi-Fi transmit rate (macOS helper only) |
| `thermal` | | 1 | macOS thermal pressure (0 nominal .. 4) |
| `procs`, `ag.claude`, `ag.codex`, `ag.node` | | 1 | every 30 s |
| `tok.<a>.in`, `.out`, `.cache_r`, `.cache_w`, `.reason` | tokens/min | 1 | coding agent `<a>` (`claude`, `codex`, `pi`, `copilot`, `agy`, `opencode`): tokens of requests logged since the last pass (every 5 s; OpenCode: completed messages, read a pass after the database changed), as a rate; `in` excludes cached input |
| `tok.<a>.cost` | USD/h | 1000 | logged or estimated cost ([CODING-AGENTS.md](CODING-AGENTS.md)) |
| `tok.in` … `tok.reason`, `tok.cost` | | | the same summed over agents |
| `ses.<a>`, `ses` | | 1 | sessions whose log was written in the last 5 minutes (OpenCode: with a message updated in that time) |
| `lim.<a>.<w>` | % | 10 | plan-limit use the agent logs (Codex: `5h`, `week`) |

The agent series are added when an agent first shows activity, and only
usage logged while the daemon runs goes into them; older logs (within
`[retention] agents`) fill only the per-day table of `bedside agents`.

On macOS every physical disk is a `d.<d>` series (up to 16): disks are
looked for again every 60 s, so an external drive attached later is added
once it has done I/O. Disk images are skipped.

Whole-machine power for cost figures is `p.wall` if present, else `p.sys`,
else `(measured parts + baseline_watts) / psu_efficiency`, where parts are
`p.apu`, or `p.cpu + p.gpu + p.ane + p.dram`, or `p.pkg + Σ gN.pw + Σ aN.pw`.

## Discovery (DNS-SD)

With `[discovery] advertise = true`
([FLEET.md](FLEET.md#finding-hosts-on-the-network)) a daemon with a TCP listener beyond loopback answers multicast
DNS queries (RFC 6762) for the DNS-SD service type `_bedside._tcp.local`
(RFC 6763) on UDP port 5353, IPv4 group 224.0.0.251. It answers only:
no announcements, probes or goodbyes. An answer holds four records and
nothing else:

| Record | Name | Data |
|---|---|---|
| PTR | `_bedside._tcp.local` | `NAME._bedside._tcp.local` |
| SRV | `NAME._bedside._tcp.local` | priority 0, weight 0, the TCP port, target `TARGET-bedside.local` |
| TXT | `NAME._bedside._tcp.local` | `proto=3` (the protocol version), `auth=1` (a token is required) or `auth=0` |
| A | `TARGET-bedside.local` | the listener's IPv4 address if it is bound to one, else the address of the interface that reaches the asker |

`NAME` is the host name or `[discovery] name` (one label, at most 63
bytes); `TARGET` is it in letters, digits and `-`. A query from a port
other than 5353 (a "legacy unicast" query, which is what bedside's own
browser sends) is answered to its address and port, with its id and
questions repeated and TTLs of 10 s; a question with the QU bit by
unicast; any other to the group, at most once a second. Only queries
from the local link are answered: the asker's address must be on the
subnet of one of the host's interfaces (a /32, such as a Tailscale
address, is not a link). The PTR's TTL
is 4500 s and the others' 120 s, with the cache-flush bit. A query that
lists the PTR among its known answers with over half its TTL left is not
answered, and at most 20 answers go out a second.

A browser takes a daemon's address from the A record of the SRV's
target in the same answer, else the answer's source address; a missing
`auth` counts as `auth=1`.

## bedside-rapl helper protocol

`bedside-rapl` (installed with `cap_dac_read_search`) talks over its stdin and
stdout, one line each way:

- each request line (bedside sends `z\n`) → `<pkg_uj> <core_uj> <pkg_max_uj>
  <core_max_uj>\n`, `-` for an unavailable field;
- it exits at EOF.

Counters are the raw `energy_uj` values of `intel-rapl:0` and `intel-rapl:0:0`
(AMD exposes the same powercap names); they wrap at `max_energy_range_uj`.

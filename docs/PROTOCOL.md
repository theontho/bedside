# bedside daemon protocol (version 4)

The daemon serves a **read-only** binary protocol on a Unix socket (default
`$XDG_RUNTIME_DIR/bedside.sock`, else `<data>/sock`, mode 0600) and on optional
TCP listeners (`[api] listen = ["100.x.y.z:7777"]`). Every connection starts
with a hello that carries the protocol version ([The hello](#the-hello)).
TCP clients can be required to authenticate with a per-client token, which
also encrypts the connection ([Authentication](#authentication),
[Encryption](#encryption)). All integers are little-endian.

## Versions

This document describes protocol 4 (bedside 0.4.0). Each side checks the
other's version in the hello, before anything else, and a mismatch ends
the connection with a message that says which side to upgrade
([The hello](#the-hello)); nothing is guessed. Protocol 4 broke cleanly
with protocol 3 (bedside 0.3): it has no compatibility paths for older
clients or daemons, which get only that message.

Within a version a daemon only adds: info keys, series, fields of JSON and
text answers, and error names. So a client ignores info keys, series,
fields and lines it does not know, and treats an `E` name it does not know
as a generic error. Request payloads are fixed: a request with bytes its
layout does not have is answered `E` `Corrupt`. A change to a request or a
frame comes with a new version. Features that came within a version are
named in the info's `caps` ([Info keys](#info-keys)), so a client asks
for one only where the daemon has it, rather than trying it and taking
the `E` `Corrupt` of a daemon from before it.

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
that is not `L`, `D` or `H` answers the oldest such request not yet
answered.
Errors produce an `E` frame instead of the expected response. Clients that
send malformed frames (len 0 or over 1 MiB) are disconnected.

Limits:

- **Response size.** No response is larger than 16 MiB. A query of more
  than 16 bytes per bucket per series (plus names), or whose packed
  answer would still pass 16 MiB, gets `E TooLarge`; one over 200 000
  buckets, or with times outside ±2^62 s or `end <= start`, gets
  `E BadRange`. The CLI applies the same rule to `--since`/`--until` when
  it reads the data files itself.
- **Back-pressure.** While more than 8 MiB of a client's output is unread,
  the daemon stops reading that client's requests (pipelined requests wait
  in the socket); it answers them once the client has read enough. So one
  answer of up to 16 MiB always goes out whole, beyond the 8 MiB backlog.
  A subscriber whose unread output passes 8 MiB (it stopped reading the
  live stream) is disconnected. Events wait in a queue of their own
  ([Events](#events-s-with-flag-1--h)): they go out only while less than
  256 KiB of the output is unread, and a queue past its bound is dropped
  for one `resync`.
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
a local client: a hello and no authentication step. The connection ends
when the daemon closes it; the end of stdin half-closes it.

It finds the socket as the daemon does (`[api] socket` in the config file,
else the default; `--config` and `--socket` override). When no daemon runs
there (no socket or pipe, or nothing listening on it), it writes nothing,
says so on stderr and exits with status **69** (EX_UNAVAILABLE); any other
failure exits with 1. Over ssh, a client can so tell:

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

## The hello

Every connection, local or TCP, starts with the client's hello, and
nothing else is served before it:

```
client                                  daemon
a   u32 version (4)               ->
                                  <-    A   u32 version (4), u8 mode, [32-byte nonce]
                                        (or E "Version …", then close)
```

- **Version.** The daemon answers a hello of its own version with `A`:
  its version, then the mode: `0`, nothing more is needed (the local
  socket, a pipe, and TCP with auth off), or `2`, the client must
  authenticate, followed by a nonce from the OS random source, new for
  every connection ([Authentication](#authentication)). A payload of
  other than 4 bytes in a hello of version 4 is `E AuthCorrupt`.
- **An older client** (a hello of an older version, a hello without a
  version, which is what protocol 3 sent, or a first request that is not
  `a`) gets `E` with the text `Version 4: this daemon speaks bedside
  protocol 4 (bedside 0.4.0 or later); upgrade bedside on the client`, and
  the connection is closed. **A newer client** gets `E` `Version 4: this
  daemon speaks bedside protocol 4, older than the client's; upgrade
  bedside on the daemon's host`. Every such text starts with `Version`,
  the daemon's version and a colon, so a client of any version can show
  it as it is and one of a later version can read the number.
- **The client** checks the `A`: another version (a protocol 3 daemon
  answers `A` with the mode byte first, which is always below 4, or `E`
  `EncryptRequired`) ends the connection with an error that says the
  daemon's version and to upgrade bedside on the daemon's host; bedside
  speaks only its own version. bedside-client's `ConnError::Version` is
  that error.
- A second `a` is `E AuthState`; any other request before the hello is
  the older-client error above.

## Authentication

TCP clients can be required to prove they hold a per-client secret before
anything else is served. The Unix socket never asks: its file mode already
limits it to the user. No secret crosses the wire, and the same exchange
sets up an encrypted session ([Encryption](#encryption)): a client that
authenticates is always encrypted, and one that does not never is.

**Daemon side.** `[api] auth` picks the mode:

| mode | TCP clients |
|------|-------------|
| `required` | must authenticate after the hello; anything else gets `E AuthRequired` and the connection is closed |
| `off` | no authentication and no encryption: every request is served |

Any other value is a config error and the daemon does not start.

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

**Handshake.** After an `A` with mode 2:

```
client                                  daemon
x   str16 name, 48-byte Noise msg ->
                                  <-    X   48-byte Noise msg     (or E, then close)
records, both ways (see Encryption)
```

`x` carries the client's token name and the first message of a Noise
handshake keyed by the token's secret; the daemon answers `X` with the
second, and the client is authenticated. Every byte after `X`, in both
directions, is an encrypted record ([Encryption](#encryption)). Each
nonce takes one `x`, and each connection gets one challenge: an `x` seen
on the network is useless on another connection, whose nonce differs.

Errors close the connection after the `E` frame (the daemon reads and drops
the rest of the client's input for up to 2 s, so the frame is not lost to a
reset):

| `E` text | when |
|----------|------|
| `Version …` | the hello is missing or of another version ([The hello](#the-hello)) |
| `AuthRequired` | auth = required and a request other than `x` follows the hello |
| `AuthFailed` | unknown name, wrong or revoked secret |
| `AuthCorrupt` | a malformed `a` or `x` |
| `AuthState` | a second `a`, or `x` where the daemon asked for no token |
| `RateLimited` | too many failed attempts from this address |

**Limits before authentication.** A connection that has not finished its
hello, or (auth = required, over TCP) has not authenticated, may send
frames of at most 1 KiB, and a TCP one must authenticate within 10 s;
when all 64 client slots are taken, such clients are displaced before
authenticated ones. One source address (IPv6 by /64) holds at most 8 such
connections; a ninth displaces its own oldest. The malformed-frame and
idle rules above apply too. Failed attempts are limited per source
address (IPv6 by /64): after a failure the address may try again only
after 1 s, and five failures within 10 minutes block it for 5 minutes
(`E RateLimited` at the hello). A success clears its record. Failures are
logged with the address and the claimed name; the daemon keeps at most
256 addresses.

**Clients.** Mode 0: the client goes on without a token. A client with a
token for the host refuses an `A` of mode 0 over TCP (the daemon would
serve it in the clear; bedside-client's `AuthError::NotEncrypted`). Mode
2 without a token for the host: it stops after `A` and reports that the
host needs a token. Any `E` during the handshake is an authentication
failure, except the version errors.

Clients show an authentication failure as its own state ("auth failed"),
not as an unreachable host, and do not retry it on their own: retries
would only run into the rate limit.

## Encryption

Every TCP connection that authenticates is an encrypted session, keyed by
the token; there is no setting for it (`encrypt` was removed in bedside
0.4.0, and a config that still has it does not load). A TCP connection
with auth off is never encrypted, nor is the local socket. The `net`
Cargo feature, which brings the TCP API, brings encryption with it.

**The handshake** is
[Noise](https://noiseprotocol.org/noise.html) `Noise_NNpsk0_25519_ChaChaPoly_SHA256`:
pattern NN with the pre-shared key mixed in first (`psk0`), the token's
256-bit secret as that key, X25519, ChaCha20-Poly1305 and SHA-256. Both
messages carry an ephemeral public key and an empty payload (32 + 16
bytes). The prologue is

```
"bedside-noise-v2" || a || A || name
```

where `a` is the payload of the client's hello (the version), `A` the
whole payload of the daemon's `A` (version, mode, nonce) and `name` the
token name's bytes. Both sides build it from what they sent and received,
so:

- the first message proves the client holds the secret (its tag is keyed
  by it), the second that the daemon does: each side authenticates the
  other;
- the nonce in the prologue makes an `x` good for one connection: one
  recorded on the network fails on any other;
- an attacker who changed the version, the mode or the nonce on the way
  breaks the handshake (`AuthFailed`);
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

**Test vectors.** With the secret `00 01 02 … 1f`, the hello payload
`04 00 00 00`, the `A` payload `04 00 00 00`, `02`, `a0 a1 … bf` (version
4, mode 2, that nonce), name `laptop`, and the ephemeral private keys
`10 11 … 2f` (client) and `50 51 … 6f` (daemon):

```
x message  d89e3bad79437dbed9f843418304f460ff05c7fe81fe4a9577a804cb9367ff669dd66392a4794671d3ccb18cf6ff07a6
X message  392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1cdf7a1aadd90ecd84e1079a656076b305
first client record, of the frame 01000000 69 (i)
           1500bb7c5ff2fee86bc8d9f087f3bc72720498ae926448
first daemon record, of the frame 05000000 49 686f7374 (I host)
           19003b60d3786cbfe0dd592c851fc0f7b203b61aed763b24fed76e
```

bedside-client's `secure::tests::test_vector` checks these; they were
computed independently with the Python
[noiseprotocol](https://pypi.org/project/noiseprotocol/) package (0.3.1).

**What it protects, and what not.** On an encrypted connection a passive
observer sees the timing and sizes of records and the token name in `x`,
not their content; an active one can delay, drop or cut the connection,
but not read, change, replay or reorder what is in it, or pose as the
daemon without the token's secret. An attacker who answers in the
daemon's place with an `A` of mode 0 gets nothing from a client with a
token, which refuses to go on in the clear. Anyone holding a token can
still pose as the daemon to that token's client; a token's secret is in
the daemon's tokens file, so that file must stay private. The daemon's
resource limits (before and after authentication) are those above.

## Requests

Every request's payload is fixed: none where the table says so, and a
request with bytes left over, or too few, is answered `E` `Corrupt`.

| type | name        | payload | response |
|------|-------------|---------|----------|
| `a`  | hello       | u32 version (see [The hello](#the-hello)) | `A` |
| `x`  | key exchange | str16 name, 48-byte Noise message (see [Encryption](#encryption)) | `X`, or `E` and close |
| `i`  | info        | none | `I` |
| `s`  | subscribe   | none, or u8 flags (1 = events; the other bits are reserved: `E` `Corrupt`); sent without flags as none | `D`, then `L` every sample (and a new `D` before the first `L` whose directory changed); with 1, `H` frames of events between them ([Events](#events-s-with-flag-1--h)) |
| `c`  | query       | i64 start, i64 end, u32 step, u16 n, n × str16 name | `C` |
| `j`  | jobs        | i64 since (0 = live jobs only), u8 flags (1 = `groups`: the finished jobs since `since` summed by label instead of listed) | `J`; with `groups`: `live`, `from`, `groups` (label, jobs, wall_s, used_core_h, res_core_h, cores_p95_max, mem_peak, vram_peak, gpu_h, e_gpu_wh, wh, last; the most energy first, at most 200), `groups_more`, and `oldest` when the files keep less than asked |
| `k`  | job series  | str16 key (lease id such as `L123`, or the job's unit name) | `C` (tier `job`), as for `c` |
| `p`  | processes   | u8 sort key (0 cpu, 1 mem, 2 disk, 3 net, 4 energy, 5 time), u16 n, u16 count, count × u32 pid (at most 256; 0: every process, see [By pid](#by-pid)) | `P` |
| `n`  | sensors     | none | `N` |
| `g`  | agents      | i64 since (0 = no per-day rows), u8 flags (1 = no details, 2 = `periods`: per-kind totals for today, yesterday, the last 7 and 30 days; 0x10, 0x20, 0x40 = leave input, cached input or output tokens out of the rates: `tok_min`, `spark`), u16 days (with 2 and not 0: a period of the last that many days too, named `<days>d`), u8 by, u16 n, n × (i64 from, i64 to) (at most 4096 ranges; see [Usage ranges](#usage-ranges)) | `G`; with `periods`, `oldest`: the first day kept; with ranges, `ranges` and `oldest_t` |
| `l`  | reload      | none | `O`; over TCP always `E` `LocalOnly` |
| `w`  | alerts      | none | `W`; `E` `NoAlerts` from a daemon without alert rules |
| `t`  | listening sockets | u16 n, n × str16 environment variable name (at most 32; see "Listening sockets") | `T` |
| `v`  | storage facts | none | `V` (daemons with `storage_cfg=1`); over TCP always `E` `LocalOnly` |
| `u`  | set storage | text (see "Storage settings") | `O`; over TCP always `E` `LocalOnly` |
| `y`  | changes     | 40-byte cursor (all zero: none; see [Changes](#changes-y--y)) | `Y` |

The info says which of `j`, `p`, `n`, `g` and `w` a daemon serves
(`jobs=1`; `procs=…`; `sensors=1`, absent where the platform has no
sensor readings; `agents=…`, absent with `agents = false`; `alerts=1`),
and whether it has events (`s` with flag 1) and `y` (`caps`);
clients send them only then, and show no jobs, process, sensors, agents
or alerts box otherwise (a daemon without agents answers `g` `E`
`NoAgents`, one without alert rules `w` `E` `NoAlerts`).

`l` makes the daemon re-read `[retention]`, `[budget]` and `[alerts]` (with
`[alerts.rules]`) from its config file, as SIGHUP does (`bedside reload`
sends it); the tiers and budgets apply from the next retention pass (the
hourly seal), jobs' retention from its next daily pass, the alert rules
from the next sample (the info's `alerts=1` comes or goes at once). It and
`u` are the only requests that change anything, so they are
served on the local socket or pipe only: a TCP client gets `E` `LocalOnly`
(authenticated or not). A config file the daemon cannot parse is answered
`E` `ReloadFailed` and the settings stay as they were.

### Storage settings (`v` → `V`, `u` → `O`)

A daemon with `storage_cfg=1` in its info (built with
storage) answers two requests for a planner of `[retention]` and
`[budget]`, such as the TUI's storage page and `bedside storage`
(docs/STORAGE.md, "One disk limit per machine"). Both are served on the local
socket or pipe only (`bedside connect --stdio` over ssh counts as local):
they reveal the host's paths and files and change what it deletes, so a TCP
client gets `E` `LocalOnly`, authenticated or not. bedside-proto's
`storage` module has the codecs; bedside-client has `Client::storage()` and
`Client::set_storage()`.

`v` (no payload) is answered `V`, text, `key=value` lines; unknown keys are
ignored and later versions may append fields:

| key | example | meaning |
|-----|---------|---------|
| `now` | `1800000000` | the daemon's time |
| `data` | `/home/u/.local/state/bedside` | the data directory |
| `config` | `/home/u/.config/bedside/config.toml` | the config file `u` writes |
| `fs.mount` | `/` | mount point of the filesystem holding the data directory (absent when unknown) |
| `fs.size`, `fs.free` | `1999...`, `1200...` | its size, and the bytes free to the daemon's user |
| `store.<c>`, `store.total` | `store.raw=9646899,2306867,2592000,52428800,102` | as in the info (below) |
| `auto` | `auto=raw,1m` | the budgets not set by hand: `[budget]` lines whose comment ends with `# auto`, and categories with no line; a line without it (`"off"` included) was set by hand. Under `total = "auto"` the planner owns them; under a size they are applied as written and the mark only says the user did not set them (docs/STORAGE.md, "What the config file says") |
| `auto.retention` | `auto.retention=1m,15m,jobs` | the retentions a planner owns, the same way (`[retention]` lines) |
| `auto.total` | `auto.total=1` | `[budget] total` is `"auto"` or absent: the `store.total` budget is the daemon's recommendation for its machine |
| `interval_ms` | `interval_ms=2000` | milliseconds between raw samples (the page names the raw row "every 2 s"); absent from older daemons |
| `file` | `file=raw,1800000000,1800003600,123456,0` | one file a budget counts: category, start and end of its span (Unix seconds), bytes, and `1` when no budget deletes it (the newest of its kind, or the current one); one line per file, oldest first |

`u` carries text lines, each optional:

| line | meaning |
|------|---------|
| `retention.<c>=<seconds>` | `[retention]` of `raw`, `1m`, `15m` or `jobs` (0 or more, as the config file takes) |
| `budget.<c>=<bytes>` or `budget.<c>=off` | that `[budget]` key, or none |
| `budget.total=<bytes>`, `budget.total=off` or `budget.total=auto` | `[budget] total` |
| `auto=<c>,<c>` | these budgets set in this request are a planner's: marked `# auto` (after any comment there), or with no line when `off`; the other budgets set in it lose the mark, and one set `off` is written `"off"` |
| `auto.retention=<c>,<c>` | these retentions set in this request are a planner's: marked `# auto` (no line added at the default); the others set in it lose the mark |

The daemon writes the keys that differ from its config file into it,
changing nothing else there (comments, other sections and key spellings
stay), then reloads as for `l` and
answers `O`. A payload with an unknown key, a bad value or over 4096 bytes
is `E` `Corrupt`; a file it cannot read or write, or one that would not
load afterwards, `E` `SaveFailed`, and nothing changed.

### Changes (`y` → `Y`)

A client that keeps its own copy of a host's data (Sheprd keeps one per
machine) and reconnects after hours asks what changed since its last
sync, then fetches only that: the history buckets, agent usage buckets
and finished jobs that are new or changed, not everything the daemon
keeps.

The request is a **cursor**: 40 bytes the last `Y` answer handed out, or
40 zero bytes the first time (or after losing it). It is opaque: a client
keeps it per daemon as it came and sends it back unchanged
(bedside-client's `Cursor`, stored as its hex text or its bytes). Any
other payload length is `E` `Corrupt`.

A daemon with `changes` in its info's `caps` answers it; one from before
it answers `E` `Corrupt`.

`Y` is text, `key=value` lines; unknown keys are ignored (later versions
may add some, such as another tier's `history.oldest.<tier>` or another
store's pair). Times are Unix seconds; an empty value is none. `t`,
`cursor`, `full` (`0` or `1`), `history.from` and the three
`history.oldest` keys are always sent, and a store's `from` and `oldest`
come together; a client takes an answer with one of those missing, a
known key whose value does not read, or a line without `=` as malformed
(bedside-proto's `changes::parse`: `Corrupt`):

| key | example | meaning |
|-----|---------|---------|
| `t` | `1800000000` | the daemon's time |
| `cursor` | 80 hex digits | the cursor to send next time |
| `full` | `0` | `1`: the cursor was none, another daemon's, or of a change journal that was lost: every `from` is the oldest time kept |
| `history.from` | `1799971200` | history at or after this time may have changed since the cursor; empty: none kept |
| `history.oldest.raw`, `.1m`, `.15m` | `1797379200` | the first time each tier keeps (its oldest chunk, or the open hour) |
| `agents.from`, `agents.oldest` | `1799997300`, `1792224000` | the same for coding-agent usage (by the time of the usage); absent from a daemon that does not track agents |
| `jobs.from`, `jobs.oldest` | `1799990000`, `1787000000` | the same for finished jobs (by their `end`); absent from a daemon that does not track jobs |

```
t=1800000000
cursor=ffb8bd83830478a30700000000000000e1f61d6b00000000e1f61d6b00000000e1f61d6b00000000
full=0
history.from=1799971204
history.oldest.raw=1797379200
history.oldest.1m=1737000000
history.oldest.15m=1737000000
agents.from=1799970912
agents.oldest=1792224000
```

**The sync.** After the `Y` (one round trip), every fetch can go out at
once, pipelined (a second round trip):

1. **History**, per tier the client keeps: a `c` of the names it keeps
   (from `D`) over `[start, t + step)` with the tier's step (60 for `1m`,
   900 for `15m`; the sampling interval for `raw`), where `start` is
   `history.from`, or the tier's `oldest` when that is later
   (bedside-client: `Changes::history_start`), rounded down to the step.
   A name with nothing new costs its name and a few bytes in the answer;
   a query the size limit refuses (`TooLarge`: 16 bytes a bucket and
   series, such as 8 hours of `raw` for every series) goes as several
   shorter ones.
2. **Agent usage**: a `g` with one range per 15-minute bucket from
   `agents.from` (rounded down to 15 minutes) to now, `by` = 1 (kind,
   model and repository): [Usage ranges](#usage-ranges). 4096 ranges at
   most per request (42 days); a full sync of a longer `oldest` takes
   several.
3. **Finished jobs**: `j` with `since` = `jobs.from`.

The client then **replaces** what it holds from those starts on with the
answers, keeps what is older, and stores the new cursor only once all of
them arrived (a sync cut short is done again from the old cursor). With
`full=1` the same holds: the starts are the oldest times kept, so it
replaces all it holds that the daemon still has.

**Deleted data.** The daemon does not report what its retention and
budgets delete: that data was true when it was fetched, so a client keeps
it (under its own retention), and `oldest` says what the daemon can no
longer give again. A change to data that is still kept (an hour stored
late, a log read late, a clock set back) is always behind `from`.

**How the daemon knows.** Each store writes at a data time (a sample's
time, a usage event's, a job's end) that almost always moves forward; the
cursor holds each store's newest one (its frontier, never past the
clock), and a write at or after it is new to the client by itself. Writes
behind a frontier (an hour a full disk kept in memory, then stored; the
hour reopened after the clock was set back; a log read late; usage a
restarted daemon reads from its downtime) are lines of a small change
journal, `<data>/changes` ([FORMAT.md](FORMAT.md#change-journal-changes)),
and the cursor also holds the journal's id and line count. `from` is the
cursor's frontier or the earliest journal line since, whichever is
earlier. So:

- **Restarts** keep cursors good (the journal is a file); each start adds
  a line per store at its own time, so a clock set back across the
  restart, or a restarted daemon's reading of its downtime, lowers `from`
  as needed. A daemon built without storage keeps the journal in memory:
  after its restart every cursor gets `full=1` (its history is gone too).
- **Clock changes** move no line numbers: a write behind a frontier is a
  line whatever the clock says. A cursor whose frontier is ahead of a
  clock set back still gets the writes since.
- **Several clients** each keep their own cursor; the daemon keeps
  nothing per client, and a cursor may be used any number of times.
- A journal that is lost or does not read starts anew with another id:
  old cursors get `full=1`, never a wrong `from`.

### Alerts (`w` → `W`)

A daemon with alert rules ([ALERTS.md](ALERTS.md)) says `alerts=1` in its info;
clients send `w` only then (a daemon without rules answers `E`
`NoAlerts`). `W` is text: a header line
`t=<unix seconds>`, then one line per alert, active ones first and then the
recent cleared ones, newest first. A line is tab-separated `key=value`
fields in any order; unknown keys must be ignored, and values hold no tabs
or newlines:

| key | meaning |
|-----|---------|
| `state` | `active` or `cleared` |
| `rule` | the rule's name (`[alerts.rules]`) |
| `subject` | what it fired on: a series (`cpu`, `t.cpu`), a percentage (`fs.root.free%`), `host.<name>.up`, `agents.cost.today` or `agents.<kind>.cost.today`, a waiting session (`agents.<kind>.<first 8 characters of its id>`; `agents.<kind>` to a client that does not get agent details, see below), a job that ended (`jobs.<lease>`) |
| `since` | when it fired, Unix seconds (a job's: when the job started) |
| `until` | when it cleared (cleared alerts only; a job's: when it ended) |
| `value` | the value that fired it (a waiting session's: seconds waited; a job's: its run time in seconds) |
| `peak` | the furthest past the limit it went while active |
| `limit`, `op` | the rule's limit and comparison (`>`, `>=`, `<`, `<=`); neither for a job |
| `msg` | one line describing it |
| `notified` | `1` when its firing was notified (desktop or command); absent: not |

A waiting session's message names its place and title ("claude session
in bedside/wt1 (fix the flaky test) waiting for input for 2m"); to a
client that `[api] agent_details` keeps the details from (as for `g`,
below) the subject is `agents.<kind>` and the message "claude session
waiting for input for 2m". A finished job's message ends with the
agent-coord agent that held it ("job train finished after 1h (L7); it
used the GPU; leased by wt-3"); such a client gets the message without
"; leased by …", and with the job's generic label in place of its own
("job 3 finished after 1h (L7)", as in `j`, below): the message is
written anew from the lease and the run time (`value`) alone, so nothing
of the label or the agent comes through, whatever they hold. It does not
say whether the job used the GPU (a label could fake that too; `j` has
each job's GPU time). A history file from before
protocol 4 ("job train finished after 1h (L7, wt-3)") is rewritten in
this form once when the daemon starts; the old file stays as
`alerts.pre-v4` in the data directory.

```
t=1797069060
state=active	rule=disk_full	subject=fs.root.free%	since=1797069018	value=9.2	peak=8.7	limit=10	op=<	msg=fs.root.free% 9.2 < 10
state=cleared	rule=cpu_busy	subject=cpu	since=1797061000	until=1797061900	value=93.5	peak=99	limit=90	op=>	msg=cpu 93.5 > 90 for 5m; cpu back to 71 after 15m (worst 99)
```

`bedside_proto::alerts` parses and writes it; the daemon's history file
(`alerts` in its data directory) holds the same lines after a `#` comment.

### Events (`s` with flag 1 → `H`)

Clients that would otherwise poll `g`, `j`, `t` and `w` for what changed
subscribe with flag 1: the daemon then puts `H` frames of events between
the samples. A subscription without the flag gets exactly the frames it
did before (the same bytes); a later `s` with or without the flag turns
events on or off for the connection. Events came within protocol 4: an
`s` without flags is sent with no payload, which every protocol-4 daemon
takes. A daemon with events says so in its info (`events` in `caps`); a
client sends flag 1 only then, and polls otherwise (a daemon from before
events answers flag 1 with `E` `Corrupt`).

While at least one subscriber has the flag, the daemon keeps what it last
saw of each source and, after each sample, says what changed since its
last look: the jobs and alerts every sample, the coding-agent sessions
every 2 s (a process scan and the sessions' list, as for `g`), the
listening sockets every 5 s (as for `t`). With no such subscriber none of
this runs. The first subscriber starts the keeping with a look of its
own, which sends nothing: events say what changes from the subscribe on.
To start, a client subscribes with the flag, then asks for the state as it
is (`g`, `j`, `t`, `w`) on the same connection, and applies the events
that follow to it; an event may repeat what such an answer already
showed.

`H` is text, at most one frame a sample for each subscriber: a header
line `t=<unix milliseconds>` (when the daemon looked), then one line per
event, tab-separated `key=value` fields in any order, the first `ev`.
Unknown `ev` names and keys must be ignored, and values hold no tabs or
newlines (control characters become spaces; a text value is at most
1024 bytes, cut on a character boundary). A field that is not known, or
withheld, is left out rather than sent empty or as 0; the fields the
table says are always sent are. A line without `ev` first, with a field
without `=`, without a field it must have, or with a number that does not
read is not one a daemon sends: a client skips it (and may log it), and
reads the rest of the frame.

| `ev` | when | fields |
|------|------|--------|
| `agent.started` | a session starts running: its process appears, or its log is written again after it ended | `id`, `kind`, `state` (always); `pid`, `model`, `start`, `last` when known; with details `details=1`, and `session`, `cwd`, `repo`, `worktree` (not the main one), `branch`, `title` when known |
| `agent.working` | a running session starts working (`idle` → `working`, as `g` tells them apart) | as `agent.started` |
| `agent.waiting` | a running session waits for input (`working` → `idle`) | as `agent.started` |
| `agent.ended` | it stops running: its process exits (`state=recent`), or it leaves `g`'s list (`state=gone`) | as `agent.started` |
| `job.started` | an agent-coord job starts | `label` (always); `lease`, `unit` and `start` when known; `agent` (agent-coord's) and `repo` when known and `agent_details` allows, and the label and unit as `j` gives them |
| `job.ended` | it ends | as `job.started`, and `end` (Unix seconds, when the daemon saw it end; the same `end` as its `j` summary and its `jobs.done` alert, which follow about 10 s later) |
| `listener.opened` | a socket starts listening (one row per socket and process, as in `T`) | `proto`, `addr` and `port`, always (the kernel's socket tables have them, also for a socket whose process cannot be read); `pid`, `ppid`, `uid`, each left out on its own when not known (a socket's `uid` may be known without its process); `name` (empty when not known); `args` where `[api] proc_args` allows |
| `listener.closed` | it stops | as `listener.opened` |
| `alert.fired` | an alert fires | the fields of a `W` line (`state=active`, ...) |
| `alert.cleared` | it clears | the fields of a `W` line (`state=cleared`, `until`, ...) |
| `resync` | this subscriber lost events (below) | `dropped`: how many |

An alert that fires and clears at once (a `jobs.done` rule's, for a job
that ended) comes as an `alert.fired` (`state=active`) and then its
`alert.cleared`, in the same frame.

A session runs while `g` calls it `working` or `idle` (an `idle` session's
process waits for input); one with no process (`recent`) does not. `id`
is the daemon's number for a session (below 2^53), the same in all its
events and in `g`'s `live` rows while the daemon runs, in every view: it
is how a client matches events to the sessions it holds where the
session id is withheld (it is a keyed hash, which says nothing of the
session id). `start` and `last` are Unix seconds; `pid` is left out when
no process was found. `state` is `working`, `idle`, `recent` or `gone`; a
client keeps one it does not know as it is.

```
t=1800000001250
ev=agent.waiting	id=3	kind=claude	state=idle	pid=4242	model=claude-opus-4-5	start=1799999000	last=1800000001
ev=job.ended	lease=L812	label=cargo test	unit=agent-coord-L812.scope	agent=wt3	repo=/home/me/bedside	start=1799999400	end=1800000001
ev=listener.opened	proto=tcp	addr=127.0.0.1	port=8080	pid=5120	ppid=4242	uid=1000	name=python3
ev=alert.fired	state=active	rule=disk_full	subject=fs.root.free%	since=1800000001	value=9.2	limit=10	op=<	msg=fs.root.free% 9.2 < 10
```

**Privacy.** Each connection gets what its answers would carry, by the
same `[api]` settings and its session (local, a token's encrypted
session, or TCP with `auth = "off"`): a session's `details` and its
fields, and a job's `agent`, `repo`, `label` and a service's `unit` name,
where `agent_details` allows, as for `g` and `j` (else left out, "job N"
with the number `j` and `w` give it, and left out); a listening process's
`args` where `proc_args` allows, as for `t` (environment variables are
never sent with events); a waiting session's alert with
`subject=agents.<kind>` and no place or title in `msg` where
`agent_details` withholds them, as for `w`. So by default the local
socket and authenticated TCP clients get everything, and a TCP client of
a daemon with auth off gets sessions only by their `id`.

**Bounds.** A subscriber's events wait in a queue of their own, and go
into its output only while less than 256 KiB of the output is unread
(samples and answers do not wait for them). When more than 1024 events or
256 KiB of them wait (the subscriber stopped reading), the queue is
dropped, and the next frame that goes out begins with one `resync`
counting the events lost; what the client holds may be stale, so it asks
for the state again (`g`, `j`, `t`, `w`). A look that finds more than 4096
changes at once sends a `resync` instead. A subscriber is never
disconnected for its events (the 8 MiB rule above still holds for its
samples).

**Cost.** The looking is done once for all subscribers: on an M1 Pro
(macOS, 1 s interval) it added about 0.1 s of CPU per 2 minutes (under
0.1 % of a core) and 3 MB of memory to the daemon. Each subscriber with
events then costs a queue (empty while it keeps up) and one copy of each
frame into its output: 60 subscribers with events cost no more CPU than
one, within the measurement's noise (about 0.05 s per 2 minutes), and
about 3 MB more memory than 60 without.

`bedside_proto::events` parses and writes the frames; bedside-client's
`Client::subscribe_events` gives them as typed events
(`Subscription::drain_events`, `Subscription::next_event`).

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
pids=2                         the request listed pids: how many (absent otherwise)

pid  user  cpu%  mem_bytes  read_B/s  write_B/s  rx_B/s  tx_B/s  watts  name  args
ppid  state  threads  time_s  read_total  write_total  rx_total  tx_total  gpu%  e12_J  sleep
start_ms  pgid  tpgid  gpu_mem
```

The second and third lines continue the same row (one line per process on
the wire).
`time_s` is cumulative CPU time (user + system, seconds, TIME+);
`read_total`/`write_total` are cumulative disk bytes (`-` where the rate is
not readable either), `rx_total`/`tx_total` cumulative network bytes of the
open sockets (macOS nettop, only while sorting by network). Sort key 5
(`p` key byte) sorts by `time_s`.

Per-process GPU and macOS Activity Monitor columns:

- `gpu%`: GPU utilization, % of one GPU (can exceed 100 across multiple
  GPUs; `-` when not available or on the first scan before a window exists):
  - **NVIDIA (Linux and Windows)**: per-process SM utilization averaged over
    the scan window from NVML (`nvmlDeviceGetProcessUtilization`), summed
    across GPUs.
  - **Linux DRM (AMD/Intel `amdgpu`, `i915`, `xe`, …)**: busy-time delta of
    compute/render engines from `/proc/<pid>/fdinfo/<fd>` over the elapsed
    time between reads (read only for the selected rows of the answer — the
    requested pids for `p <pids>`, or the top `n` rows for an unfiltered
    `p` — and skipped on hosts without a non-NVIDIA DRM device).
  - **macOS (Apple GPU)**: share of wall time the GPU ran this process's
    work over the scan window, from the `accumulatedGPUTime` (ns) of each of
    its Metal clients (`AppUsage` of the AGX user clients in the IORegistry,
    readable without root).
- `e12_J` (macOS only, `-` elsewhere): joules used over the last 12 hours
  (`e12span`) by every process with this one's name. The daemon sweeps
  `ri_energy_nj` of every readable process once a minute, whether or not
  anyone asks, into 13 hourly buckets per name (at most 1024 names); the
  ledger lives in memory only.
- `sleep` (macOS only, `-` elsewhere): power assertions the process holds
  that keep the Mac awake (`IOPMCopyAssertionsByProcess`), comma-joined:
  `sys` (system sleep: PreventUserIdleSystemSleep, PreventSystemSleep),
  `disp` (display sleep), `bg` (BackgroundTask, ApplePushServiceTask), `net`
  (NetworkClientActive); `-` for none.

The last four columns:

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
- `gpu_mem`: resident GPU VRAM in bytes (NVIDIA NVML compute/graphics
  processes on Linux and Windows, summed across GPUs; Linux DRM `fdinfo`
  `vram*`/`local*` regions for AMD/Intel). `-` when not using a discrete GPU,
  when NVML reports it unavailable (e.g. WDDM), or on unified memory (macOS).
  Older daemons send 25 columns without `gpu_mem`; clients treat the absent
  column as unknown.

A field that is not available is `-` (e.g. disk I/O of another user's process
on Linux, net everywhere but macOS). `cpu%` is of one core (can exceed 100).
`mem` is resident memory (Linux `statm` resident pages; macOS
`ri_phys_footprint`). `args` is the command line (spaces between arguments)
and is sent where `[api] proc_args` allows: by default (`"auto"`) to
local clients and to TCP clients that authenticated with a token over an
session, which is always encrypted ([Encryption](#encryption)), and to no
other TCP client; `"local"`, `"all"` and `"none"` as their names say
(docs/CONFIG.md has the table). Command lines can carry secrets, so they
do not cross a network in the clear or go to a client that has not
authenticated unless the owner chose `"all"`. More columns may be
appended; clients must ignore them.

#### By pid

A `p` request's pid list (u16 count, then count × u32 pid, at most 256)
asks for only those processes: the answer then has a row only for the
listed processes the scan sees (a pid that has exited, or whose counters
the daemon cannot read, has none), sorted by the key, at most n rows, and
its header says `pids=` with the count asked for. Everything else is as
above: the same 10-second window, the same first answer without rates,
the same rule for `args`. A count of 0 is every process; a count over 256,
or a list of another length than its count, is answered `E` `Corrupt`.
bedside-client's `processes_by_pid` sends one.

### Listening sockets (`t` → `T`)

What listens on the host: every TCP socket in the listen state and every
UDP socket bound to a port and not connected, with the process holding
it, so a client needs no `lsof` or `ss` there. Read only when asked;
nothing is spawned.

The request names the environment variables to send with each process:
a payload of u16 n (0: none), then n × str16 name, at most 32 names of 1
to 128 bytes of printable ASCII without `=` (other names are ignored); a
payload that does not decode, has more than 32 names or bytes after
them, is `E` `Corrupt`.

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
env=sent              only when the request named variables: sent, withheld (not to
                      this client: [api] proc_env), unsupported (Windows)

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
  (`[api] proc_args`), `-` when withheld.
- `env`: only in answers with `env=sent`: the named variables the process
  has, in the order asked, as `NAME=value` separated by spaces; in each
  value `%`, spaces and ASCII control characters are `%XX` (hex), and a
  value is at most 1024 bytes (cut on a character boundary; bytes that
  are not UTF-8 become U+FFFD). Empty: none of them set; `-`: the
  environment could not be read. Environments are sent where `[api]
  proc_env` allows, which has the values of `proc_args` and the same
  default (local clients, and TCP clients that authenticated), except
  that `"all"` still sends none to a client of `auth = "off"`. Linux reads `/proc/<pid>/environ`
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
Units: `C`, `rpm`, `V`, `A`, `W`, `%`, `mAh`, `Wh`, `min`, `cycles`, `ago`
(seconds since an alarm was last seen, 0 while it is on), or empty for a
text value. `max` is a meter's upper bound when known (critical
temperature, fan maximum, design capacity, 100 for percentages).

The info has no sensor names, units or limits (only `sensors=1`): they
come in the `N` answer, read when asked. `bedside_proto::sensors` parses
and writes it, with typed groups and units (`sensors::parse_at_most`
reads only the first rows); bedside-client's `Client::sensors` asks for
it, and `Client::sensors_at_most` keeps the first `n` readings.

Sources:

- **Linux**: every hwmon `temp*/fan*/in*/curr*/power*_input` (power
  `_average` when there is no `_input`), labelled `<chip> <label>` (nvme and
  drivetemp chips by their device); readings outside plausible ranges (0,
  −273 °C) are dropped. RAPL package and core or DRAM power, NVIDIA temperature/fan/power
  (NVML), AMD APU power, and the first `power_supply` of type Battery (charge,
  state, health, cycles, power, voltage, current, temperature, time left).
  On Jetson AGX Orin, the three INA3221 module inputs also appear in
  `power` (watts), and `pwm_tach/rpm` in `fans`. Linux falls back to the
  `cpu-thermal` zone without CPU hwmon, and to `gpu-thermal` when the Orin
  GPU has no NVML temperature.
  On a Raspberry Pi, `power` `Under-voltage`: the firmware alarm
  (`rpi_volt` `in0_lcrit_alarm`) as `ago` 0 while it is on, the seconds
  since the daemon last saw it, or the text `no` when it has not seen it
  since it started (the driver clears the firmware's since-boot bit at
  every poll, so the daemon's own memory is all there is).
  Read at most every 2 s (drive sensors every 10 s) while asked.
- **macOS**: every SMC key `T*`, `P*`, `V*`, `I*` of a numeric type, found by
  enumerating the SMC once (about 0.4 s, at the first `n`), grouped by the
  key's prefix (`Tp`/`Te` P/E cores, `Tg` GPU, `Tm` memory, `Ts` SoC, `TB`
  battery, `TH` SSD, `Ta` airflow, `TW` Wi-Fi); absent sensors (≤ 10 °C) and
  limits (round values ≥ 100 W) are dropped. Labels keep the raw key since
  the meaning of most keys is undocumented. Fans (`F<n>Ac`, max `F<n>Mx`) and
  the battery (AppleSmartBattery: charge, state, health from
  `AppleRawMaxCapacity`/`DesignCapacity`, cycles, power, voltage, current,
  temperature, time remaining, adapter watts). At most every 4 s the
  daemon re-reads the next 40 temperatures and 8 rails in turn (each SMC
  read costs ~90 µs), so on a Mac with many keys a reading may be some
  tens of seconds old. Temperatures come without `max`: the SMC publishes
  no limit for them (Apple Silicon has no Tjmax key; an Intel Mac's
  Tjmax is in a CPU register that needs root), and macOS manages the
  limits itself (the `thermal` series is its pressure level).
- **Windows**: NVMe/storage drive temperatures from
  `IOCTL_STORAGE_QUERY_PROPERTY` (`StorageDeviceTemperatureProperty`, with
  critical/over-temperature thresholds when reported), NVIDIA GPU
  temperature, fan and power from NVML when `nvml.dll` is present, and
  battery details via unprivileged `IOCTL_BATTERY_QUERY_INFORMATION` /
  `IOCTL_BATTERY_QUERY_STATUS` (falling back to `GetSystemPowerStatus`).
  `sensors=1` is advertised whenever at least one of those sources is
  present and omitted otherwise.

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
| `L`  | live sample | i64 t (Unix milliseconds), u16 n, n × i32 value (index = directory position; `NONE` = -2147483648 missing) |
| `C`  | history | i64 start, u32 step, u32 nb, str16 tier, u16 ns, then per series: str16 name, u32 scale, u32 len, then `len` bytes of packed buckets (below) |
| `J`  | jobs | JSON: `{"live":[...],"done":[...],"agent_coord":true}` |
| `P`  | processes | text (see "Processes") |
| `N`  | sensors | text (see "Sensors") |
| `G`  | agents | JSON (see "`G` object") |
| `O`  | reloaded | text: the retention and budgets now in use, and what changed in the alert rules (to `l` and `u`) |
| `W`  | alerts | text (see "Alerts") |
| `T`  | listening sockets | text (see "Listening sockets") |
| `V`  | storage facts | text (see "Storage settings") |
| `H`  | events | text (see [Events](#events-s-with-flag-1--h)); not an answer: only on a subscription with flag 1 |
| `Y`  | changes | text (see [Changes](#changes-y--y)) |
| `A`  | hello answer | u32 version, u8 mode (0: nothing more needed, 2: authenticate), 32-byte nonce with mode 2 |
| `X`  | key exchange | 48-byte Noise message; then records (see Encryption) |
| `E`  | error | text (error name) |

Values are stored integers: real value = value / scale. The directory only
grows while the daemon runs (new disks, interfaces or GPUs append
entries); the generation number changes whenever it does. An `L` frame
has exactly `n` values and nothing after them; it may have fewer values
than the directory has entries, and missing trailing values are `NONE`.

### Live sample times

An `L` frame's time is Unix milliseconds, so a daemon that samples more
than once a second (`interval` 0.1, 0.125, 0.2, 0.25 or 0.5; the info
then says `interval=0.25`) gives each sample its own time. At whole-second
intervals the milliseconds are those of the moment the sample was taken.

Example: a sample with the directory `cpu` (scale 10) and `mem.used`
(scale 1), taken 250 ms past 1800000000, values 123 and 2048:

```
13000000 4c fa505c18a3010000 0200 7b000000 00080000
len 19   L  t (ms)           n    cpu      mem.used
```

`bedside_proto::decode_live` reads it (its `LiveTime` holds the seconds
and the milliseconds); bedside-client's `Client::subscribe`
gives samples with `Sample::time_ms`, `Sample::subsec_millis` and a
`system_time` to the millisecond.

**History is per second.** The store's raw tier has one slot a second
(or one per `interval` above a second), so a daemon that samples faster
stores the first sample of each second (and readings that only a later
one of that second has); history queries (`c`, `k`) keep
their whole-second times and steps, and the sub-second samples are live
only ([FORMAT.md](FORMAT.md)).

**History answers.** `C` holds, per series, `nb` buckets of `step`
seconds from `start`. Each bucket has `n` (the raw samples under it),
`min`, `avg` (the n-weighted mean, rounded) and `max`; one with `n = 0`
has no data. The packed buckets are, for each bucket with `n > 0`: varint
count of empty buckets before it, varint `n`, svarint `avg` minus the
previous such bucket's `avg` (0 before the first), svarint `avg - min`,
svarint `max - avg`; then the varint count of trailing empty buckets, if
any. (varint: unsigned LEB128; svarint: zigzag, then varint.) A 7-day
query of every series is about a seventh of a fixed 16 bytes a bucket, as
most buckets are empty or close to the one before.

### Error names

The text of an `E` frame is one of these names (the handshake's are under
[Authentication](#authentication)); clients treat a name they do not know
as a generic error:

| `E` text | when |
|----------|------|
| `BadRange` | a history query with `end <= start`, times outside ±2^62 s, or over 200 000 buckets |
| `TooLarge` | a history answer, or an agents answer (`g`), would exceed 16 MiB |
| `Corrupt` | a request payload that does not decode |
| `UnknownRequest` | a request type the daemon does not know |
| `NoJobs` | `k` to a daemon with job tracking off |
| `NoAgents` | `g` to a daemon with coding-agent tracking off |
| `LocalOnly` | `l`, `v` or `u` over TCP |
| `ReloadFailed` | `l` or `u` when the config file could not be applied |
| `SaveFailed` | `u` when the config file could not be read or written; nothing changed |
| `NoAlerts` | `w` to a daemon without alert rules |
| `Sys` | `a` when the daemon could not draw a nonce (and the connection is closed); `t` when it could read no socket table |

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

A job's agent-coord agent (`as`), repository (`repo`) and label
(`label`), in `live` and `done` alike, are agent details: a client that
`[api] agent_details` keeps them from (as for `g`, below) gets `as` and
`repo` empty and the label "job N" (the safe view). The daemon numbers
the jobs in the order it first shows them in a safe view, from 1, keyed
by the lease id (a job without one: its unit), so the same job has the
same number in every answer, event and alert while the daemon runs (a
restart numbers them anew); the number says nothing of the real label,
not its length or any part of it. `unit` stays when it is an
agent-coord scope (`agent-coord-L7-1234.scope`: the lease and its
process id) or a macOS process tree (`pid-1234`); a service's own name
(`agent-coord run --unit NAME`, a launchd label) is sent empty. `locks`
(the agent-coord locks held, such as `gpu`) and every figure stay. The
lease id is sent as it is: agent-coord numbers its leases one after
another, so it tells how many leases that agent-coord has granted, and
nothing of the work. With `groups`, the safe view has one group,
`all jobs`, of every finished job in the window (which jobs shared a
label is the label's to tell).

### `G` object (coding agents)

JSON: `t` (the daemon's time), `details` (whether repository paths,
worktrees, branches, working directories, session ids and titles are
included), `kinds` (agents with logs on the host), and:

- `live` (at most 64): agent processes, each matched to the newest session
  log of its kind with the same working directory, and logs written in the
  last 15 minutes that no process claimed: `kind`, `id` (the daemon's
  number for the session, the same while the daemon runs and in every
  view, also in [events](#events-s-with-flag-1--h); it says nothing of
  the session id), `pid` (0: no process found), `state` (`working`:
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
  priced).
- `today`: today's totals per kind (`in` … `tok`, `cost`, `reqs`,
  `sessions`, `active_min`, and `unpriced` when some of the kind's
  tokens that day are of models without a price: their names).
- `periods` (flag 2 only): one object per period, `name` (`today`,
  `yesterday`, `7d`, `30d`, `<days>d`), `from` (its first local day) and
  `kinds` (the fields of `today`); `oldest` is the first day kept.
- `days`: per-day rows since `since`: `day` (local `YYYY-MM-DD`), `kind`,
  `model`, `repo` (empty without details) and the fields of `today`.
- `ranges` and `oldest_t` (only when the request has ranges): see [Usage ranges](#usage-ranges).

`today`, `periods` and `days` are the daemon machine's local days (the
zone it was in on each day, FORMAT.md "Time zones"), as before; a client
that shows another zone asks for `ranges`. A row of `days`, `ranges` or
`today` that includes an older version's per-day total of a day whose
logs were gone when the daemon converted its store carries `"approx":
true` (that whole day sits at the start of its local day).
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
- `rebuilding` (only then, `true`): the daemon is converting an older
  version's store and reading every log again from its start
  (FORMAT.md, "Converting an older store"): totals are still growing.

Details are sent where `[api] agent_details` allows (the values and
default of `proc_args`, above: local clients, and TCP clients that
authenticated); `"none"` withholds them from
every client. The same rule covers the agents `j` links onto jobs.
Flag 1 withholds them for this request (the TUI's privacy levels).
A daemon with tracking off answers `E` `NoAgents`.

#### Usage ranges

A daemon keeps agent usage in UTC 15-minute buckets. The ranges of a
`g` request ask for the sums over spans the client chooses: a client that shows days of another zone than the
daemon's (`--tz`) computes each local day's first and last instant with
its own time-zone data, and sends them as UTC instants; the daemon needs
none. After the flags and `u16 days` come `u8 by` (0: per kind, 1: per
kind, model and repository), `u16 n` (at most 4096; 0: no `ranges` in
the answer) and `n` ranges `i64 from`, `i64 to` (Unix seconds,
`from <= to`); more ranges,
ranges that cover more than 8192 days together, a range that ends
before it starts or a payload of another length is `E` `Corrupt`.
The answer's `ranges` has one object per range, in order: `from`, `to`
and `rows`, the sums of the buckets that start in `[from, to)`: with by
0, one row per kind with the fields of `today` (`kind`, `in` … `tok`,
`cost`, `reqs`, `sessions`, `active_min`, `unpriced`), with by 1, one
row per kind, model and repository (`repo` only with details) like those
of `days`. `oldest_t` is the first bucket kept (absent when there is
none): a range before it has no data. Every UTC offset in use is a whole
number of quarter hours, so a local day of any zone is whole buckets. A
session counts once per local day of the daemon's machine (in the
bucket of its first response that day), so `sessions` summed over another
zone's day can differ by a session from that zone's own count.

`bedside_proto::usage` (crates/bedside-proto) is the request's encoder
and decoder; `bedside_proto::agents` reads the `G` answer into types
(and `bedside_proto::jobs` the `J` answer).

## Info keys

| key | example | meaning |
|-----|---------|---------|
| `host` | `gpu-box` | hostname |
| `machine_id` | `e703c74a-317b-51a1-b5b2-c32f9879a681` | a stable id of the machine, the same whatever the host is called or renamed; see [Machine id](#machine-id). Absent from a machine without an id of its own, and over TCP when `auth` is `off` |
| `version` | `0.1.0` | bedside version |
| `build` | `dev main` | only from a development build (built from a git checkout off the release tag): `dev`, then the branch, commit or build time it was built from. `version` stays the plain version; a release sends no `build` |
| `proto` | `4` | protocol version (also in the hello's answer, [The hello](#the-hello)) |
| `auth` | `required` | the TCP auth mode: `required` or `off` |
| `interval` | `1` | sampling interval, seconds; a fraction (`0.25`) when the daemon samples more than once a second, whose store still keeps one sample a second |
| `source` | `daemon` | `daemon`, or `local` in a standalone TUI |
| `os` | `linux` | `linux`, `macos` or `windows` |
| `cpu` | `Ryzen 5 5600X 6-Core` | CPU model (ARM without a model name: the core, `Cortex-A72`) |
| `cores` | `12` | logical CPUs |
| `cores.e` | `2` | efficiency cores (Apple Silicon; they are `c.0 .. c.(e-1)`) |
| `gpu.<p>` | `gpu.g0=RTX 3090` | one per GPU; `<p>` is the series prefix: `gN` NVIDIA (and Windows DXGI/D3DKMT / macOS `IOAccelerator` GPUs), `aN` AMD, `iN` Intel (`i915`/`xe`), `m0` Apple, `v0` Broadcom V3D (Raspberry Pi) |
| `gpu_series.<p>` | `gpu_series.a0=amd,a0.u,a0.vram,a0.vramt,a0.pw,a0.t` | one per GPU: its vendor (`nvidia`, `amd`, `intel`, `apple`, `broadcom`, `other`), then the names of its usage (%), memory used and memory total (MiB), power (W) and temperature (°C) series, comma-separated, empty where it has none. Later versions may append fields. Read it instead of guessing names from the prefix letter |
| `board` | `board=Raspberry Pi 4 Model B Rev 1.2` | Linux: the device tree's model (ARM boards); absent elsewhere |
| `container` | `1` | Linux: `1` when the daemon detected a container environment (Docker, Kubernetes, Podman, LXC); absent on bare-metal and VM hosts |
| `cgroup.cpu_quota` | `1.5` | Linux containers: tightest effective cgroup v2 CPU limit in cores (`cpu.max` / `cpuset.cpus.effective`) when strictly below `cores`; absent when unlimited or outside a container |
| `cgroup.mem_limit` | `2147483648` | Linux containers: tightest effective cgroup v2 `memory.max` in bytes when strictly below host physical RAM; absent when unlimited or outside a container |
| `if.<name>` | `if.eth0=ether` | interface kind: `ether`, `wifi`, `tailscale` or `vpn` (WireGuard) |
| `fs.<label>` | `fs.root=/` | mount point of filesystem series `fs.<label>.used`, `.size` and `.avail` (see [Series](#series)); labels hold only letters, digits, `_` and `-` |
| `fs.<label>.dev` | `fs.nas.dev=sdb,sdc,sdd` | block devices (`d.<d>` series) under the filesystem: the disk of a partition, the slaves of a dm/md device, the member disks of a ZFS pool (Linux) |
| `home_fs` | `home_fs=root` | label of the filesystem that holds the daemon user's home directory (absent when it is none of the `fs.<label>`) |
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
| `procs` | `cpu,mem,disk,energy` | the daemon answers `p`; the sort keys it supports |
| `alerts` | `1` | the daemon has alert rules and answers `w` (absent: no rules, or built without the alerts feature) |
| `sensors` | `1` | the daemon answers `n` |
| `storage_cfg` | `1` | the daemon answers `v` and `u` on its local socket (absent from daemons built without storage) |
| `agents` | `claude,codex` or `none` | the daemon answers `g`; the agents with logs on the host (absent: `agents = false`) |
| `caps` | `changes,events` | protocol features beyond the requests of version 4, comma-separated, in any order: `events` (it pushes events, `s` with flag 1 → `H`: [Events](#events-s-with-flag-1--h)), `changes` (it answers `y`: [Changes](#changes-y--y)). Later versions may add names; a client ignores those it does not know. Absent or without a name: the daemon has none of them |
| `tz` | `Europe/Berlin` | the machine's time zone, its IANA name (absent when the machine names none, as with `TZ` set to a rule) |
| `tz_offset` | `3600` | the machine's UTC offset now, seconds east |
| `fan.N`, `fan.N.max` | `fan.0=Fan 1`, `fan.0.max=5779` | label and maximum rpm of fan series `fan.N` |
| `store.<c>` | `store.raw=9646899,2306867,2592000,52428800,102` | disk use of `raw`, `1m`, `15m` or `jobs`: bytes, bytes per day (recent growth; empty until known), retention seconds, budget bytes (empty: none), files. Measured every 5 minutes and after each seal or reload |
| `store.total` | `store.total=12416613,2563787,,1073741824,144` | the four together: bytes, bytes per day, (empty), the total limit in use, files |
| `store.limit` | `auto`, `set` or `off` | whose the total is: the daemon's recommendation (`[budget] total` "auto" or absent), a size in the config, or none. The `store.*` retention and budgets are those in use: the planner's settings planned (docs/STORAGE.md) |

Unknown keys must be ignored.

### Machine id

`machine_id` is the host id Sheprd computes (sheprd-traces `Host::id_of`),
so the two name a machine the same way without translation. The daemon
reads the machine's own id once at start: the first non-empty one of
`/etc/machine-id`, `/var/lib/dbus/machine-id`, then macOS's
`IOPlatformUUID` (IOKit's `IOPlatformExpertDevice`, as `ioreg -rd1 -c
IOPlatformExpertDevice` prints it) or Windows' `MachineGuid`
(`HKLM\SOFTWARE\Microsoft\Cryptography`), with surrounding whitespace
removed. It does not send that id as read: it sends the name-based UUID
(RFC 4122 version 5, SHA-1) of `sheprd-traces:<id>` in the OID namespace
(`6ba7b812-9dad-11d1-80b4-00c04fd430c8`), lowercase and hyphenated. A
machine with none of them sends no `machine_id`. (Sheprd reads no
`MachineGuid` on Windows yet; bedside computes the same UUID from it.)

The id names the machine, not a person, so `[api] proc_args`,
`proc_env` and `agent_details` do not govern it, and the safe view keeps
it: the local socket or pipe and every TCP client that authenticated with
a token get it. A daemon whose TCP `auth` is `off` leaves
it out of the info it sends over TCP, where anyone who reaches the port
reads the info.

The info describes the host as the daemon sees it at the time: it is
rebuilt every minute, and as soon as a series is added,
before the new directory goes out. A subscriber that sees the directory's
generation change and wants the names of the newcomers (a GPU, filesystem,
disk or interface that appeared) asks for `i` again on the same connection.
The daemon does not push info frames: on a subscribed connection every
frame but `L`, `D` and `H` answers a request.

## Series

Names are dot-separated; `<d>` is a block device, `<if>` a network interface,
`N` an index. Unit and scale (stored = real × scale):

| series | unit | scale | notes |
|--------|------|-------|-------|
| `cpu` | % | 10 | busy, all CPUs (in a CPU-constrained Linux container, normalized to the effective cgroup v2 CPU quota from `cpu.stat`) |
| `cpu.usr`, `cpu.sys`, `cpu.iow`, `cpu.nice` | % | 1 | split (`iow` Linux only) |
| `cpu.e`, `cpu.p` | % | 1 | Apple efficiency / performance clusters |
| `c.N` | % | 1 | per logical CPU |
| `cpu.max` | % | 10 | busiest logical CPU (single-thread saturation the average hides) |
| `cpu.nbusy` | | 1 | logical CPUs at or above 80 % busy |
| `load1`, `load5`, `load15` | | 100 | 1, 5 and 15-minute load averages |
| `cpu.mhz` | MHz | 1 | mean current frequency over all CPUs (Linux `scaling_cur_freq`, else `/proc/cpuinfo`, every 5 s; Windows `CallNtPowerInformation`, every 5 s; macOS Apple Silicon IOReport DVFS + `pmgr` tables, active-cluster weighted mean every 4 s) |
| `procs.run`, `procs.blk` | | 1 | runnable / blocked (Linux; Windows: runnable threads and threads waiting on paging/memory I/O) |
| `forks` | /s | 1 | 2 significant digits |
| `psi.cpu`, `psi.mem`, `psi.io` (+ `.f` for "full") | % | 1 | share of the interval stalled, from PSI totals |
| `stall.cpu`, `stall.mem`, `stall.io` (+ `.f`) | ms/s | 1 | the same stall time as milliseconds per second (10× the resolution of `psi.*`; Linux) |
| `mem.total`, `mem.avail`, `mem.used`, `mem.cache` | MiB | 1 | macOS `used` = app + wired + compressed; in a memory-constrained Linux container, derived from cgroup v2 `memory.max`, `memory.current` and `memory.stat` (`used` = `current − inactive_file`, `avail` = `total − used`) |
| `mem.app`, `mem.wired`, `mem.free` | MiB | 1 | Linux and Windows; on Linux `wired` = SUnreclaim + KernelStack + PageTables + Percpu, `free` = MemFree, `app` = total − available − wired − `zram.mem` (≥ 0) |
| `mem.comp` | MiB | 1 | macOS compressor; on Linux the compressed size is `zram.mem` |
| `mem.comp.orig` | MiB | 1 | macOS: what the compressor holds, uncompressed (`total_uncompressed_pages_in_compressor`); the Linux analogue is `zram.orig` |
| `mem.press` | | 1 | macOS memory-pressure level: 1 normal, 2 warn, 4 critical (`kern.memorystatus_vm_pressure_level`) |
| `mem.press.pct` | % | 1 | macOS memory-pressure percentage: `100 − kern.memorystatus_level` (0–100, matching Activity Monitor) |
| `mem.dcmp` | /s | 1 | macOS decompressions per second; 2 significant digits |
| `swap.total`, `swap.used` | MiB | 1 | |
| `swap.in`, `swap.out`, `majflt` | pages/s | 1 | 2 significant digits; macOS `majflt` = page-ins; Windows emits `majflt` (`PageReadCount`) and `swap.out` (`DirtyPagesWriteCount`) from `SystemPerformanceInformation` |
| `zram.orig`, `zram.mem` | MiB | 1 | |
| `arc.size` | MiB | 1 | ZFS ARC |
| `arc.hit` | % | 1 | ZFS ARC hit rate |
| `fs.<label>.size` | MiB | 1 | filesystem size (labels and mount points in the info, `fs.<label>`) |
| `fs.<label>.avail` | MiB | 1 | space available to unprivileged users (`statfs` `f_bavail`, Windows `GetDiskFreeSpaceEx`) |
| `fs.<label>.used` | MiB | 1 | size − avail: what users cannot write any more, so used + avail = size as `df` shows it. It counts blocks reserved for root, and space shared by other datasets or volumes of a ZFS pool or APFS container (a pool's size is its datasets' used plus its free space) |
| `d.<d>.r`, `d.<d>.w` | KiB/s | 1 | 2 significant digits |
| `d.<d>.u` | % | 1 | busy time |
| `n.<if>.rx`, `n.<if>.tx` | KiB/s | 1 | 2 significant digits; physical interfaces plus Tailscale and WireGuard (Linux), Wi-Fi/Ethernet/Tailscale (macOS); loopback, veth, docker and bridges are skipped |
| `n.<if>.rxtot`, `n.<if>.txtot` | MiB | 1 | bytes received / sent since the interface came up (normally boot) |
| `t.cpu`, `t.nvmeN`, `t.<d>`, `t.ssd`, `t.batt` | °C | 1 | |
| `t.c.N` | °C | 1 | per logical CPU: Linux Intel coretemp "Core K" (every 5 s; absent on AMD k10temp), macOS Apple Silicon M1 SMC core keys / M2+ IOHID MTR sensors (every 10 s) |
| `gN.u`, `gN.mu` | % | 1 | NVIDIA GPU / memory controller utilization (also Intel Mac / eGPU `IOAccelerator` `gN.u` when Apple Silicon `IOReport`/`AGXAccelerator` is absent). On [Jetson](METRICS.md#jetson-gpu-load), `gN.u` falls back to sysfs `load` (0–1000, rounded to whole percent). Without NVML, only `g0.u` is supplied by this fallback |
| `gN.mem`, `gN.memt` | MiB | 1 | VRAM used / total (NVIDIA NVML, or Intel Mac / eGPU `IOAccelerator` `PerformanceStatistics`) |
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
| `iN.u` | % | 1 | Intel GPU (`i915`/`xe`) busy, from GT idle residency (`rc6_residency_ms` / `idle_residency_ms`) or `gpu_busy_percent` |
| `iN.sm` | MHz | 1 | Intel GPU clock (`act_freq` / `rps_act_freq_mhz` / `gt_act_freq_mhz`) |
| `iN.mem`, `iN.memt` | MiB | 1 | Intel discrete GPU VRAM used / total, when exposed in sysfs |
| `iN.pw`, `iN.pl` | W | 10, 1 | Intel discrete GPU board power (`power1_*` or `energy1_input`) and power limit (`power1_cap` / `power1_max`) |
| `iN.t` | °C | 1 | Intel discrete GPU temperature (`temp1_input`) |
| `v0.u` | % | 1 | Raspberry Pi V3D busy: the busiest queue's share of the time in the driver's `gpu_stats` (kernel 6.8+) |
| `pi.uv` | 0/1 | 1 | Raspberry Pi firmware under-voltage alarm (`rpi_volt` `in0_lcrit_alarm`) |
| `m0.u` | % | 1 | Apple GPU active residency |
| `m0.mem`, `m0.memt` | MiB | 1 | Apple GPU: unified memory it has in use / allocated (every few seconds) |
| `m0.t` | °C | 1 | Apple GPU temperature |
| `m0.clk` | MHz | 1 | Apple GPU effective clock while active (`0` when `OFF`; IOReport `GPUPH` + `pmgr` DVFS, every 4 s) |
| `p.module` | W | 10 | Jetson AGX Orin module input, sum of all three rails below when available |
| `p.module.gpu_soc`, `p.module.cpu_cv`, `p.module.5v` | W | 10 | INA3221 VDD_GPU_SOC, VDD_CPU_CV and VIN_SYS_5V0 respectively (mV × mA / 10⁶) |
| `p.pkg`, `p.core`, `p.psys` | W | 10 | Linux RAPL / `amd_energy` package (summed across sockets), CPU cores, and platform (`psys`) power |
| `p.apu`, `p.apu.cpu`, `p.apu.soc`, `p.apu.gfx` | W | 10 | AMD APU (gpu_metrics) |
| `p.cpu`, `p.gpu`, `p.ane`, `p.dram` | W | 10 | Apple IOReport energy model (4 s averages). On Linux, `p.dram` is RAPL DRAM power. |
| `p.sys` | W | 10 | whole Mac, battery controller |
| `p.display` | W | 10 | Mac built-in display backlight (SMC `PDBR`, or `PBwo` on M5; every sample, instantaneous); absent without such a key |
| `p.in` | W | 10 | Mac laptops: power drawn from the adapter, 0 on battery (PowerTelemetryData `SystemPowerIn`, every 10 s) |
| `p.wall` | W | 10 | smart plug |
| `batt` | % | 1 | battery charge (macOS, Linux `power_supply` batteries, Windows) |
| `ac` | 0/1 | 1 | 1 on external power (where `batt` is) |
| `batt.min` | min | 1 | battery time left, or time to full while on AC (macOS `AvgTimeToEmpty`/`AvgTimeToFull`, every 10 s; Linux from energy and power; Windows `BatteryLifeTime`, on battery only) |
| `batt.w` | W | 10 | battery power, + charging / − discharging (macOS Voltage × Amperage, Linux `power_now` or current × voltage, Windows `IOCTL_BATTERY_QUERY_STATUS` rate; every 10 s on macOS/Windows) |
| `fan.N` | rpm | 1 | chassis fans: macOS SMC `F<N>Ac` (every 10 s), Linux hwmon fans of board/EC chips (`fanN_input`, up to 16); labels in info |
| `t.board` | °C | 1 | hottest motherboard sensor (Super I/O, WMI or EC hwmon chips; Linux) |
| `wifi.rssi`, `wifi.noise` | dBm | 1 | Wi-Fi signal and noise (macOS: `macos-helper` when active, else unprivileged CoreWLAN fallback, every 10 s; Linux `/proc/net/wireless`, first associated interface; Windows `wlanapi.dll` `wifi.rssi` every 10 s via `wlan_intf_opcode_rssi` or signal-quality mapping) |
| `wifi.rate` | Mb/s | 10 | Wi-Fi link rate (macOS: `macos-helper` when active, else unprivileged CoreWLAN fallback; Windows `wlanapi.dll` `ulTxRate`/`ulRxRate`, every 10 s) |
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
`p.module`, or `p.apu`, or `p.cpu + p.gpu + p.ane + p.dram`, or `p.pkg + Σ gN.pw + Σ aN.pw + Σ iN.pw`.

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
| TXT | `NAME._bedside._tcp.local` | `proto=4` (the protocol version), `auth=1` (a token is required) or `auth=0` |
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

- `m\n` (v2 multi-zone request) → `v2 <kind>:<energy_uj>:<max_uj> ...\n`,
  with one token per opened counter (`kind` is `pkg`, `core`, `dram` or `psys`;
  `-` for an unavailable value; `0` when `max_energy_range_uj` is absent;
  `v2 -\n` when no counter opened);
- `z\n` (legacy 4-field request) → `<pkg_uj> <child_uj> <pkg_max_uj>
  <child_max_uj>\n`, `-` for an unavailable field;
- it exits at EOF.

The helper discovers all `intel-rapl:<N>` and `intel-rapl:<N>:<M>` powercap
zones (`package-*`, `core`, `dram`, `psys`), falling back to `amd_energy` /
`zenergy` hwmon `energy*_input` (`Esocket*`, `Ecore*`) when no powercap zone
opens, before dropping all capabilities. The Linux collector probes with `m\n`
and falls back transparently to legacy 4-field parsing when talking to an older
helper. Each counter wraps independently at its `max_energy_range_uj` before
summing sockets or cores in the same domain (`p.pkg`, `p.core`, `p.dram`,
`p.psys`).

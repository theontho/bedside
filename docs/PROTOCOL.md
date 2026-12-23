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

Within a version a daemon only adds: info keys, series, fields of text
answers, and error names. So a client ignores info keys, series,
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
  A subscriber whose unread output passes 8 MiB (17 MiB for Windows
  system pipe readers, below) is disconnected at the next sample. A
  subscriber with output queued for 30 awake seconds without a successful
  write is also disconnected. Quiet subscriptions with nothing queued do
  not time out. This measures progress at the daemon socket, not whether
  the application has consumed data buffered by the transport. Events
  wait in a queue of their own
  ([Events](#events-s-with-flag-1--h)): they go out only while less than
  256 KiB of the output is unread, and a queue past its bound is dropped
  for one `resync`.
- **Clients.** At most 64 clients are served, at most 56 of them over TCP:
  the other 8 slots are for local clients. A client that has not
  subscribed and for 30 s has neither sent a request nor read any output is
  disconnected. When the slots a new connection may take are all taken, it
  displaces the longest-idle client that has not subscribed; if all have,
  a TCP connection is closed at once, and a local one displaces the oldest
  TCP subscriber. The diagnostic connection below is only for trusted local
  peers that would otherwise be refused; it never evicts a subscriber.
  One source address (IPv6 by /64) holds at most 32 TCP
  connections (a new one displaces its longest-idle, or is closed when all
  have subscribed), and one token at most 16 (a new one displaces the
  token's own oldest, an idle one first). On the local socket the daemon
  serves only processes of its own user (and root). The Windows LocalSystem
  daemon also allows [local readers](SECURITY.md#the-local-socket): after
  the hello, only `i`, `s`, `c`, `p`, `n`, `t` with zero names, `y`, `r`,
  `m` and `j`. They never get command lines, including in `H` events.
  For these readers request intake pauses above 1 MiB of unread output;
  the subscription allows an additional 16 MiB for one draining answer.
  Subscriptions occupy a client slot even while idle. Reader admission
  cannot evict an existing TCP client. If a slot cannot be made available,
  the daemon sends `E Full` before closing (best effort during a burst),
  with one exception for diagnostics.
- **Local diagnostics.** One additional trusted local connection (never TCP
  or a restricted Windows reader) may complete the ordinary protocol 4 hello
  and request `i` once within two seconds. Its `I` includes the additive
  `clients.full=1` line: this connection ends after INFO. Other requests,
  including a pipelined subscribe, get `E Full`. No subscriber is displaced
  to serve diagnostics. Trusted local `I` replies include a `clients` line:
  slots used (including the caller only if it occupies a regular slot),
  subscription and backlog counts, regular-slot refusals since startup,
  and up to three leading local PIDs at connect time (when available).
  These fields are transient and omitted from collector copies. PIDs are
  diagnostic only; handles may be inherited and PIDs reused.
- **Turns.** The daemon answers one client's pipelined requests for up to
  50 ms, then the other clients, and stops for the sample when it is due;
  the rest of the requests wait for the client's next turn, and are all
  answered. One request is always answered whole, however long it takes.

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

When `auth` is not set it is `required` if the tokens file exists. If it
does not, a `listen` address that is not loopback stops the daemon with a
config error, and with loopback ones only the mode is `off`, with a warning
at start, until the file appears: the daemon looks for it at each TCP
connection and every minute, then goes over to `required` and closes the TCP
connections made without a token (while the file cannot be used, every new
TCP connection is closed). `required` without a tokens file is an error.

The tokens file (`[api] tokens`, default `~/.config/bedside/tokens`) has one
line per client, `NAME SECRET [extra]`: the name (letters, digits, `.`,
`_`, `-`, at most 64) and a 256-bit secret as 64 hex digits; `#` starts a
comment. It must belong to the daemon's user and be readable by nobody else
(mode 0600 or stricter): the daemon refuses to start otherwise. The daemon
re-reads it when it changes (checked at each handshake, and every minute
while authenticated clients are connected), so `bedside token revoke` takes
effect without a restart and closes the revoked client's open connections,
as does giving the name another secret.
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
| `RateLimited` | bedside 0.4.3 and earlier: too many failed attempts from this address. Not sent since |

**Limits before authentication.** A connection that has not finished its
hello, or (auth = required, over TCP) has not authenticated, may send
frames of at most 1 KiB, and a TCP one must authenticate within 10 s;
when all 64 client slots are taken, such clients are displaced before
authenticated ones. One source address (IPv6 by /64) holds at most 8 such
connections; a ninth displaces its own oldest. The malformed-frame and
idle rules above apply too. The daemon checks at most 10 `x` a second from
one source address (IPv6 by /64); one past that is answered in the next
second, not refused, so a client with the right secret always gets in
however often others behind its address fail. (Failures need no block: a
secret is 256 random bits.) Failures are logged with the address and the
claimed name, at most once a minute per address, and a success once an
hour per name and address; the daemon keeps at most 256 addresses.

**Clients.** Mode 0: the client goes on without a token. A client with a
token for the host refuses an `A` of mode 0 over TCP (the daemon would
serve it in the clear; bedside-client's `AuthError::NotEncrypted`). Mode
2 without a token for the host: it stops after `A` and reports that the
host needs a token. Any `E` during the handshake is an authentication
failure, except the version errors.

Clients show an authentication failure as its own state ("auth failed"),
not as an unreachable host, and do not retry a token the daemon rejected
on their own. The TUI does retry `RateLimited`, after 1 minute and then up
to 5, and any other error of the handshake after 10 s and then longer.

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
| `p`  | processes   | u8 sort key (0 cpu, 1 mem, 2 disk, 3 net, 4 energy, 5 time), u16 n, u16 count, count × u32 pid (at most 256; 0: every process, see [By pid](#by-pid)); after a count of 0 maybe a text (see [By name](#by-name)) | `P` |
| `n`  | sensors     | none | `N` |
| `l`  | reload      | none | `O`; over TCP always `E` `LocalOnly` |
| `t`  | listening sockets | u16 n, n × str16 environment variable name (at most 32; see "Listening sockets") | `T` |
| `v`  | storage facts | none | `V` (daemons with `storage_cfg=1`); over TCP always `E` `LocalOnly` |
| `u`  | set storage | text (see "Storage settings") | `O`; over TCP always `E` `LocalOnly` |
| `y`  | changes     | 40-byte cursor (all zero: none; see [Changes](#changes-y--y)) | `Y` |
| `r`  | recorded names | i64 start, i64 end (Unix seconds, `end` exclusive) | `R`: the series recorded in that time, also those no longer live |
| `m`  | marks       | i64 start, i64 end (Unix seconds, `end` exclusive) | `M`: the marks in that time (see [Marks](#marks-m-and-w--m)) |
| `w`  | add a mark  | text, UTF-8, at most 4096 bytes | `M`: the mark as kept; over TCP always `E` `LocalOnly` |

The info says which of `p` and `n` a daemon serves (`procs=…`; `sensors=1`,
absent where the platform has no sensor readings), and whether it has
events (`s` with flag 1), `y` and `r` (`caps`); clients send them only then,
and show no process or sensors box otherwise.

`l` makes the daemon re-read `[retention]` and `[budget]` from its config
file, as SIGHUP does (`bedside reload` sends it); the tiers and budgets
apply from the next retention pass (the hourly seal). It, `u` and `w` are the
only requests that change anything, so they are served on the trusted local socket
or pipe only: a TCP client gets `E` `LocalOnly` (authenticated or not). A
config file the daemon cannot parse is answered `E` `ReloadFailed` and the
settings stay as they were.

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
| `auto.retention` | `auto.retention=1m,15m` | the retentions a planner owns, the same way (`[retention]` lines) |
| `auto.total` | `auto.total=1` | `[budget] total` is `"auto"` or absent: the `store.total` budget is the daemon's recommendation for its machine |
| `interval_ms` | `interval_ms=2000` | milliseconds between raw samples (the page names the raw row "every 2 s"); absent from older daemons |
| `file` | `file=raw,1800000000,1800003600,123456,0` | one file a budget counts: category, start and end of its span (Unix seconds), bytes, and `1` when no budget deletes it (the newest of its kind, or the current one); one line per file, oldest first |

`u` carries text lines, each optional:

| line | meaning |
|------|---------|
| `retention.<c>=<seconds>` | `[retention]` of `raw`, `1m` or `15m` (0 or more, as the config file takes) |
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
sync, then fetches only that: the history buckets that are new or changed,
not everything the daemon keeps.

The request is a **cursor**: 40 bytes the last `Y` answer handed out, or
40 zero bytes the first time (or after losing it). It is opaque: a client
keeps it per daemon as it came and sends it back unchanged
(bedside-client's `Cursor`, stored as its hex text or its bytes). Any
other payload length is `E` `Corrupt`.

A daemon with `changes` in its info's `caps` answers it; one from before
it answers `E` `Corrupt`.

`Y` is text, `key=value` lines; unknown keys are ignored (later versions
may add some, such as another tier's `history.oldest.<tier>`). Times are
Unix seconds; an empty value is none. `t`, `cursor`, `full` (`0` or `1`),
`history.from` and the three `history.oldest` keys are always sent; a
client takes an answer with one of those missing, a known key whose value
does not read, or a line without `=` as malformed (bedside-proto's
`changes::parse`: `Corrupt`):

| key | example | meaning |
|-----|---------|---------|
| `t` | `1800000000` | the daemon's time |
| `cursor` | 80 hex digits | the cursor to send next time |
| `full` | `0` | `1`: the cursor was none, another daemon's, or of a change journal that was lost: `history.from` is the oldest time kept |
| `history.from` | `1799971200` | history at or after this time may have changed since the cursor; empty: none kept |
| `history.oldest.raw`, `.1m`, `.15m` | `1797379200` | the first time each tier keeps (its oldest chunk, or the open hour) |

```
t=1800000000
cursor=ffb8bd83830478a30700000000000000ffd1496b0000000000000000000000000000000000000000
full=0
history.from=1799971204
history.oldest.raw=1797379200
history.oldest.1m=1737000000
history.oldest.15m=1737000000
```

**The sync.** After the `Y` (one round trip), every tier fetch can go out
at once, pipelined (a second round trip):

Per tier the client keeps, send a `c` of the names it keeps (from `D`)
over `[start, t + step)` with the tier's step (60 for `1m`, 900 for `15m`;
the sampling interval for `raw`), where `start` is `history.from`, or the
tier's `oldest` when that is later (bedside-client:
`Changes::history_start`), rounded down to the step. A name with nothing
new costs its name and a few bytes in the answer; a query the size limit
refuses (`TooLarge`: 16 bytes a bucket and series, such as 8 hours of
`raw` for every series) goes as several shorter ones.

The client then **replaces** what it holds from those starts on with the
answers, keeps what is older, and stores the new cursor only once all of
them arrived (a sync cut short is done again from the old cursor). With
`full=1` the same holds: the starts are the oldest times kept, so it
replaces all it holds that the daemon still has.

**Deleted data.** The daemon does not report what its retention and
budgets delete: that data was true when it was fetched, so a client keeps
it (under its own retention), and `oldest` says what the daemon can no
longer give again. A change to data that is still kept (an hour stored
late, a clock set back) is always behind `from`.

**How the daemon knows.** The history store writes at a data time (a
sample's time) that almost always moves forward; the cursor holds its
newest one (its frontier, never past the clock), and a write at or after
it is new to the client by itself. Writes behind a frontier (an hour a
full disk kept in memory, then stored; the hour reopened after the clock
was set back) are lines of a small change journal, `<data>/changes`
([FORMAT.md](FORMAT.md#change-journal-changes)), and the cursor also holds
the journal's id and line count. `from` is the cursor's frontier or the
earliest journal line since, whichever is earlier. So:

- **Restarts** keep cursors good (the journal is a file); each start adds
  a line at its own time, so a clock set back across the restart lowers
  `from` as needed. A daemon built without storage keeps the journal in
  memory: after its restart every cursor gets `full=1` (its history is
  gone too).
- **Clock changes** move no line numbers: a write behind a frontier is a
  line whatever the clock says. A cursor whose frontier is ahead of a
  clock set back still gets the writes since.
- **Several clients** each keep their own cursor; the daemon keeps
  nothing per client, and a cursor may be used any number of times.
- A journal that is lost or does not read starts anew with another id:
  old cursors get `full=1`, never a wrong `from`.

### Marks (`m` and `w` → `M`)

A mark is a note on a time of the host's history, for a timeline: what
happened when a graph changes. The daemon adds its own, and the user adds
notes with `bedside mark TEXT` (`w`, on the local socket or pipe only).
`M` is text: header lines (`t=<unix seconds>`, the daemon's clock; unknown
keys are ignored), an empty line, then one line per mark in the order of
their times, tab-separated `key=value` fields in any order:

```
t=1800004000

t=1799990000	kind=boot
t=1799990012	kind=start	text=bedside 0.4.0
t=1800000100	kind=suspend	end=1800003700
t=1800003900	kind=note	text=new kernel
```

| `kind` | what | other fields |
|--------|------|--------------|
| `boot` | the host booted (found at the daemon's next start) | |
| `start` | the daemon started; not again within a minute of the same version's last one | `text`: its version |
| `suspend` | the host was suspended, for a minute or longer; one that begins within 5 minutes of another's end goes on with that one | `end` |
| `note` | the user's | `text` |

`t` and `kind` are always there; clients ignore keys they do not know, and
show a kind they do not know by its name. A text is one line of at most 200
bytes, cut on a character boundary; control characters, line separators
and characters that turn the writing direction become spaces. A `w` whose
text has nothing else in it, or is not UTF-8, gets `E` `Corrupt`. A range
takes every mark with any part in it; one with `end <= start` gets `E`
`BadRange`.

The daemon keeps at most 4096 marks: past that the oldest of its own go
first, then the oldest notes. Marks older than the longest retention go
too. Every client that may read the history may read the marks. Daemons
with `marks` in `caps` have them; subscribers with events get each new one
as `ev=mark`.

### Top process history (`j` → `J`)

`j` takes `i64 start, i64 end` (Unix seconds, exclusive `[start, end)`),
checked like a query's range (`BadRange`). `J` is text: a header (`t=<unix
seconds>`, the daemon's clock; unknown keys are ignored), an empty line,
then one tab-separated row per process entry in ascending timestamp order:

```
t  pid  user  name  cpu%  mem_bytes  rd_B/s  wr_B/s  gpu%  gpu_mem_bytes
```

`-` is an absent value, `user` and `name` omit control characters and are
capped to 32 bytes each, and at most 2048 snapshots / 32 rows per snapshot
are sent (`bedside_proto::top_procs`). Daemons with `[top_procs]` active
advertise `top-procs` in `caps`.

### Events (`s` with flag 1 → `H`)

Clients that would otherwise poll `t` for what changed subscribe with flag
1: the daemon then puts `H` frames of events between the samples. A
subscription without the flag gets exactly the frames it did before (the
same bytes); a later `s` with or without the flag turns events on or off
for the connection. Events came within protocol 4: an `s` without flags is
sent with no payload, which every protocol-4 daemon takes. A daemon with
events says so in its info (`events` in `caps`); a client sends flag 1
only then, and polls otherwise (a daemon from before events answers flag 1
with `E` `Corrupt`).

While at least one subscriber has the flag, the daemon keeps what it last
saw and, after each sample, says what changed since its last look: the
listening sockets every 5 s (as for `t`), and the marks added. With no such subscriber none of
this runs. The first subscriber starts the keeping with a look of its own,
which sends nothing: events say what changes from the subscribe on. To
start, a client subscribes with the flag, then asks for the state as it is
(`t`) on the same connection, and applies the events that follow to it; an
event may repeat what such an answer already showed.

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
| `listener.opened` | a socket starts listening (one row per socket and process, as in `T`) | `proto`, `addr` and `port`, always (the kernel's socket tables have them, also for a socket whose process cannot be read); `pid`, `ppid`, `uid`, each left out on its own when not known (a socket's `uid` may be known without its process); `name` (empty when not known); `args` where `[api] proc_args` allows |
| `listener.closed` | it stops | as `listener.opened` |
| `mark` | a [mark](#marks-m-and-w--m) was added, or the last suspend went on | `t`, `kind`, and `end` and `text` where it has them, as in `M`; a suspend that went on has the `t` it had, and a later `end` |
| `resync` | this subscriber lost events (below) | `dropped`: how many |

```
t=1800000001250
ev=listener.opened	proto=tcp	addr=127.0.0.1	port=8080	pid=5120	ppid=4242	uid=1000	name=python3
```

**Privacy.** Each connection gets what its answers would carry, by the
same `[api]` settings and its session (local, a token's encrypted
session, or TCP with `auth = "off"`): a listening process's `args` where
`proc_args` allows, as for `t` (environment variables are never sent with
events).

**Bounds.** A subscriber's events wait in a queue of their own, and go
into its output only while less than 256 KiB of the output is unread
(samples and answers do not wait for them). When more than 1024 events or
256 KiB of them wait (the subscriber stopped reading), the queue is
dropped, and the next frame that goes out begins with one `resync`
counting the events lost; what the client holds may be stale, so it asks
for the state again (`t`). A look that finds more than 4096
changes at once sends a `resync` instead. A subscriber is never
disconnected for its events (the backlog limits above still hold for its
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
                               est: CPU-time share × CPU power (Linux RAPL/APU or Windows Energy Meter/RAPL)
procs=412                      processes seen
unreadable=3                   processes whose counters could not be read (other users' on macOS)
window=2.00                    seconds the rates are averaged over (0: first scan, no rates)
interval=2                     seconds between the daemon's scans now (2, or 4 above ~1,000
                               processes); clients need not ask more often
e12span=3600                   macOS: seconds the e12 column covers (the daemon's 12-hour
                               energy ledger has run this long, at most 43200; 0 or absent:
                               no ledger yet)
pids=2                         the request listed pids: how many (absent otherwise)
matches=12                     the request looked for a name: how many processes match it
                               (absent otherwise; at most n of them have a row)

pid  user  cpu%  mem_bytes  read_B/s  write_B/s  rx_B/s  tx_B/s  watts  name  args
ppid  state  threads  time_s  read_total  write_total  rx_total  tx_total  gpu%  e12_J  sleep
start_ms  pgid  tpgid  gpu_mem  cgroup  app_bundle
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

The last five columns:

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
- `cgroup`: normalized cgroup v2 container or systemd unit label read
  without root from `/proc/<pid>/cgroup` on Linux (cached per `(pid, start)`
  so steady-state scans do not reopen `/proc/<pid>/cgroup`, tab/control
  sanitized and capped at 64 bytes): Docker (`docker:<short12>`), Podman
  (`podman:<short12>`), containerd / Kubernetes (`ctr:<short12>`), CRI-O
  (`crio:<short12>`), LXC (`lxc:<name>`), systemd-nspawn (`nspawn:<name>`),
  and systemd units (`postgres.service`, `session-2.scope`, cleaned desktop
  app scopes such as `org.mozilla.firefox`). `-` for the root cgroup (`/`),
  unreadable paths, macOS, and Windows. Older daemons send 25 or 26 columns
  without `cgroup`; clients treat the absent column as unknown.
- `app_bundle`: outermost `.app` bundle name on macOS derived from the
  kernel executable path in `KERN_PROCARGS2` (e.g. `Brave Browser.app`,
  `Visual Studio Code - Insiders.app`, capped at 64 bytes), used to group
  app and nested helper subprocesses without misclassifying CLI arguments.
  Omitted (or `-`) for non-bundle processes, Linux, Windows, and older
  daemons.

A field that is not available is `-` (e.g. disk I/O of another user's process
on Linux, net everywhere but macOS). `cpu%` is of one core (can exceed 100).
`mem` is resident memory (Linux `statm` resident pages; macOS
`ri_phys_footprint`). `args` is the command line (spaces between arguments)
and is sent where `[api] proc_args` allows: by default (`"auto"`) to
local clients and to TCP clients that authenticated with a token over an
encrypted session ([Encryption](#encryption)), and to no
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

#### By name

A daemon with `procs-name` in its info's `caps` takes a text after a count
of 0, up to the end of the request: UTF-8, at most 64 bytes. The answer has
only the processes whose name or pid holds it (upper and lower case alike),
the top n by the key of all the host's processes, and `matches=` in its
header. It looks at nothing else: users, command lines and cgroups are read
for the rows of an answer only, and a text matched there would tell a
client that is not sent command lines what they hold. A longer text, one
that is not UTF-8 or a text after pids is answered `E` `Corrupt`.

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
  helper only the daemon's own row has one; a helper set up with
  `--allow-env` (its `E` query) reads them for processes of the user that
  asks it, the daemon's, and for every process only when the daemon runs
  as root. Windows: not read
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
`power`, `other`, `voltage`, `current`, `frequency` (clients sort unknown
groups last). Units: `C`, `MHz`, `rpm`, `V`, `A`, `W`, `%`, `mAh`, `Wh`, `min`, `cycles`, `h`, `ago`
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
  GPU has no NVML temperature. `frequency` has each CPU's current clock
  (`cpu0`, `cpu1`, ...; not stored).
  On a Raspberry Pi, `power` `Under-voltage`: the firmware alarm
  (`rpi_volt` `in0_lcrit_alarm`) as `ago` 0 while it is on, the seconds
  since the daemon last saw it, or the text `no` when it has not seen it
  since it started (the driver clears the firmware's since-boot bit at
  every poll, so the daemon's own memory is all there is).
  Read at most every 2 s (drive sensors every 10 s) while asked.
  Where storage health is present, `drives` also includes ZFS pool status,
  mdraid status, and SMART health, wear (`%`), spare (`%`), power-on time
  (`h`) and media errors.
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
  critical/over-temperature thresholds when reported), NVMe SMART health /
  wear / spare / power-on hours / media errors in `drives`, NVIDIA GPU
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
| `C`  | history | i64 start, u32 step, u32 nb, str16 tier, u16 ns, then per series: str16 name, u32 scale, u32 len, then `len` bytes of packed buckets; then the covered seconds (both below) |
| `P`  | processes | text (see "Processes") |
| `N`  | sensors | text (see "Sensors") |
| `O`  | reloaded | text: the retention and budgets now in use (to `l` and `u`) |
| `T`  | listening sockets | text (see "Listening sockets") |
| `V`  | storage facts | text (see "Storage settings") |
| `H`  | events | text (see [Events](#events-s-with-flag-1--h)); not an answer: only on a subscription with flag 1 |
| `Y`  | changes | text (see [Changes](#changes-y--y)) |
| `R`  | recorded names | u16 n, n × str16 name. The directory lists the series of now; these have data around the range asked for (whole chunk files are looked at, so a name may come from a little outside it). Series of features bedside no longer has (`ag.*`, `tok.*`, `ses`, `ses.*`, `lim.*`) are left out |
| `M`  | marks | text (see [Marks](#marks-m-and-w--m)) |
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
one of that second has); history queries (`c`) keep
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

After the last series come, for each series in the same order, the seconds
the samples of its buckets cover: each sample counts the interval it was
taken at, which `interval` in the info need not be for older data. For the
buckets with `n > 0`, in order: varint `k + 1` and varint count for a run of
buckets that cover `k * n` seconds each (`k` 0: not known), or varint 0 and
varint seconds for one bucket. Raw samples count their chunk's interval; for rollup buckets it
is read off the fullest buckets nearby. An older daemon ends the answer
before this part.

### Error names

The text of an `E` frame is one of these names (the handshake's are under
[Authentication](#authentication)); clients treat a name they do not know
as a generic error:

| `E` text | when |
|----------|------|
| `BadRange` | a history query or `r` with `end <= start`, times outside ±2^62 s, or over 200 000 buckets |
| `TooLarge` | a history answer would exceed 16 MiB |
| `Corrupt` | a request payload that does not decode |
| `UnknownRequest` | a request type the daemon does not know |
| `LocalOnly` | `l`, `v`, `w` or `u` over TCP |
| `Full` | no client slot available or Windows system pipe admission quota exceeded |
| `AdminRequired` | a Windows system pipe reader requested anything outside the read-only list, including `t` with environment names |
| `ReloadFailed` | `l` or `u` when the config file could not be applied |
| `SaveFailed` | `u` when the config file could not be read or written; nothing changed |
| `Sys` | `a` when the daemon could not draw a nonce (and the connection is closed); `t` when it could read no socket table |

## Info keys

| key | example | meaning |
|-----|---------|---------|
| `host` | `gpu-box` | hostname |
| `machine_id` | `e703c74a-317b-51a1-b5b2-c32f9879a681` | a stable id of the machine, the same whatever the host is called or renamed; see [Machine id](#machine-id). Absent from a machine without an id of its own, and over TCP when `auth` is `off` |
| `version` | `0.4.0` | bedside version |
| `build` | `dev main` | only from a development build (built from a git checkout off the release tag): `dev`, then the branch, commit or build time it was built from. `version` stays the plain version; a release sends no `build` |
| `proto` | `4` | protocol version (also in the hello's answer, [The hello](#the-hello)) |
| `auth` | `required` | the TCP auth mode: `required` or `off` |
| `interval` | `1` | sampling interval, seconds; a fraction (`0.25`) when the daemon samples more than once a second, whose store still keeps one sample a second |
| `source` | `daemon` | `daemon`, or `local` in a standalone TUI |
| `os` | `linux` | `linux`, `macos` or `windows` |
| `cpu` | `Ryzen 5 5600X 6-Core` | CPU model (ARM without a model name: the core, `Cortex-A72`) |
| `cores` | `12` | logical CPUs |
| `cores.e` | `2` | efficiency cores (Apple Silicon, and Linux/Windows hybrid CPUs whose efficiency cores form a leading prefix such as Snapdragon X2 Elite; they are `c.0 .. c.(e-1)`) |
| `cores.s` | `2` | super cores on 3-tier Apple Silicon such as M6 (`c.e .. c.(e+s-1)`); absent on 2-tier and homogeneous CPUs |
| `cores.types` | `EEEEEEPPPPPPPPPPPP` | optional per-logical-core cluster map (`E` efficiency, `P` performance, `S` super, `C` generic), one ASCII letter per logical CPU (`c.0 .. c.(cores-1)`). Emitted by Linux and Windows on heterogeneous CPUs (including P-first Intel Hybrid and 3-tier hybrids) and used by the TUI to label per-core indicators (`E0`, `P6`, `S12`). Absent on homogeneous hosts |
| `gpu.<p>` | `gpu.g0=RTX 3090` | one per GPU; `<p>` is the series prefix: `gN` NVIDIA (and Windows DXGI/D3DKMT / macOS `IOAccelerator` GPUs), `aN` AMD, `iN` Intel (`i915`/`xe`), `m0` Apple, `v0` Broadcom V3D (Raspberry Pi), `qN` Qualcomm Adreno |
| `gpu_series.<p>` | `gpu_series.a0=amd,a0.u,a0.vram,a0.vramt,a0.pw,a0.t` | one per GPU: its vendor (`nvidia`, `amd`, `intel`, `qualcomm`, `apple`, `broadcom`, `other`), then the names of its usage (%), memory used and memory total (MiB), power (W) and temperature (°C) series, comma-separated, empty where it has none. Later versions may append fields. Read it instead of guessing names from the prefix letter |
| `npu` | `Qualcomm Hexagon NPU` | hardware NPU model name when detected (Windows DXCore; Linux Qualcomm CDSP) |
| `board` | `board=Raspberry Pi 4 Model B Rev 1.2` | Linux: the device tree's model (ARM boards); absent elsewhere |
| `container` | `1` | Linux: `1` when the daemon detected a container environment (Docker, Kubernetes, Podman, LXC); absent on bare-metal and VM hosts |
| `cgroup.cpu_quota` | `1.5` | Linux containers: tightest effective cgroup v2 CPU limit in cores (`cpu.max` / `cpuset.cpus.effective`) when strictly below `cores`; absent when unlimited or outside a container |
| `cgroup.mem_limit` | `2147483648` | Linux containers: tightest effective cgroup v2 `memory.max` in bytes when strictly below host physical RAM; absent when unlimited or outside a container |
| `if.<name>` | `if.eth0=ether` | interface kind: `ether`, `wifi`, `tailscale`, `vpn` (another tunnel: WireGuard, OpenVPN, a macOS `utunN` with an IPv4 address) or `virtual` (a Linux bridge, bond or VLAN). The traffic of the last three is also counted on a physical interface: leave them out of totals |
| `gpu_id.<p>` | `gpu_id.g0=0000:01:00.0` | the PCI address of a GPU (NVIDIA; AMD and Intel on Linux), which tells two of one model apart and stays the same when its number does not |
| `truncated` | `disks,interfaces` | what the machine has more of than bedside records (also logged); absent when everything fits |
| `note.cgroup` | text | Linux: this container has only cgroup v1, whose limits are not read |
| `fs.<label>` | `fs.root=/` | mount point of filesystem series `fs.<label>.used`, `.size` and `.avail` (see [Series](#series)); labels hold only letters, digits, `_` and `-` |
| `fs.<label>.dev` | `fs.nas.dev=sdb,sdc,sdd` | block devices (`d.<d>` series) under the filesystem: the disk of a partition, the slaves of a dm/md device, the member disks of a ZFS pool (Linux), or the backing physical whole disk(s) of an APFS container or partition (macOS) |
| `home_fs` | `home_fs=root` | label of the filesystem that holds the daemon user's home directory (absent when it is none of the `fs.<label>`) |
| `boot` | `1795946074` | boot time, Unix seconds (uptime = sample time − boot) |
| `addr.<if>` | `addr.eth0=192.168.1.5` | first IPv4 address of the interface when the host description was made |
| `rapl` | `helper` | how CPU package power is read: `direct`, `helper` |
| `cg.<label>` | `cg.postgresql=/system.slice/postgresql.service` | Linux: opt-in `[cgroups]` mapping from sanitized label to cgroup v2 relative path |
| `note.rapl` | text | why CPU power is unavailable |
| `power_est` | `4.6,43.6` | battery-only hosts: self-calibrated linear AC system power model (`base_w,cpu_slope_w` learned from battery discharge history, rendered with `≈`) |
| `power_est.gpu` | `15.0` | battery-only hosts: optional GPU-utilization slope (`W` per 100% GPU busy) when calibrated alongside `power_est` |
| `zfs.<pool>` | `ONLINE` | Linux: ZFS pool state (`ONLINE`, `DEGRADED`, `FAULTED`, `OFFLINE`, `REMOVED`, `UNAVAIL`) |
| `md.<name>` | `raid1 2/2 clean` | Linux: mdraid level, active/total disks, and state (`clean`, `degraded`, `syncing`, `inactive`) |
| `smart.<dev>` | `ok` | drive SMART status (`ok`, or `warn(0xXX)` when critical warning / health fail is asserted) |
| `note.smart` | text | Linux: why SMART health is unavailable without `bedside-smart` |
| `power_method` | `model` | Linux (Raspberry Pi 4): `p.sys` / `p.cpu` / `p.gpu` are estimated by the software power model rather than a hardware wattmeter; clients render them with `≈` |
| `vcio` | `direct`, `helper` | Linux (Raspberry Pi): how `/dev/vcio` mailbox telemetry (core voltage, PMIC temperature) is read |
| `note.vcio` | text | Linux (Raspberry Pi): why `/dev/vcio` is unavailable (add user to `video` group or install `bedside-vcio`) |
| `note.power` | `IOReport unavailable` | macOS: why the `p.*` power series are missing |
| `helper` | `1` | macOS: the root helper (`bedside macos-helper`) answers; Windows: using helper counters |
| `note.helper` | `stale (update /Library/PrivilegedHelperTools/bedside)` | macOS: the active helper binary is older than the daemon and missing newer capabilities (`C` query) |
| `nvml_paged_kib` | `18868` | NVML init memory paged out at start |
| `price_per_kwh`, `currency` | `0.55`, `$` | from the config |
| `baseline_watts`, `psu_efficiency` | `30`, `0.9` | wall-power estimate parameters |
| `procs` | `cpu,mem,disk,energy` | the daemon answers `p`; the sort keys it supports |
| `sensors` | `1` | the daemon answers `n` |
| `storage_cfg` | `1` | the daemon answers `v` and `u` on its local socket (absent from daemons built without storage and for Windows system pipe readers) |
| `caps` | `changes,events,names,marks,procs-name,top-procs` | protocol features beyond the requests of version 4, comma-separated, in any order: `events` (it pushes events, `s` with flag 1 → `H`: [Events](#events-s-with-flag-1--h)), `changes` (it answers `y`: [Changes](#changes-y--y)), `names` (it answers `r`), `marks` (it answers `m` and `w`: [Marks](#marks-m-and-w--m)), `procs-name` (a `p` request may look for a name: [By name](#by-name)), `top-procs` (it records periodic top-process snapshots, `j` → `J`: [Top process history](#top-process-history-j--j)). Later versions may add names; a client ignores those it does not know. Absent or without a name: the daemon has none of them |
| `storage` | `memory` | only from a daemon built without storage: it keeps its history in memory, and sends no `store.*` |
| `history` | `3600` | with `storage=memory`: seconds of history it keeps |
| `tz` | `Europe/Berlin` | the machine's time zone, its IANA name (absent when the machine names none, as with `TZ` set to a rule) |
| `tz_offset` | `3600` | the machine's UTC offset now, seconds east |
| `fan.N`, `fan.N.max` | `fan.0=Fan 1`, `fan.0.max=5779` | label and maximum rpm of fan series `fan.N` |
| `store.<c>` | `store.raw=9646899,2306867,2592000,52428800,102` | disk use of `raw`, `1m` or `15m`: bytes, bytes per day (recent growth; empty until known), retention seconds, budget bytes (empty: none), files. Measured every 5 minutes and after each seal or reload |
| `store.total` | `store.total=12416613,2563787,,1073741824,144` | the three together: bytes, bytes per day, (empty), the total limit in use, files |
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

The id names the machine, not a person, so `[api] proc_args` and
`proc_env` do not govern it, and the safe view keeps it: the local socket
or pipe (except Windows system pipe readers) and every TCP client that authenticated with a token get it. A daemon whose TCP `auth` is `off` leaves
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
| `cpu.irq` | % | 10 | Linux: time in hardware and software interrupts (every 30 s; part of `cpu.sys`); Windows: DPC + interrupt time from `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` |
| `cpu.steal` | % | 10 | Linux: time the hypervisor gave to other machines (every 30 s; from the first time there is any) |
| `ctxt`, `intr` | /s | 1 | context switches (Linux, every 30 s) and interrupts (Linux and macOS `IOReport` `Interrupt Statistics (by index)` every 30 s; Windows `InterruptCount` every sample; 2 significant digits) |
| `cpu.e`, `cpu.p`, `cpu.s` | % | 1 | efficiency / performance / super clusters (Apple Silicon including 3-tier M6, Linux heterogeneous CPUs, and Windows hybrid CPUs via `GetSystemCpuSetInformation`) |
| `c.N` | % | 1 | per logical CPU |
| `cpu.max` | % | 10 | busiest logical CPU (single-thread saturation the average hides) |
| `cpu.nbusy` | | 1 | logical CPUs at or above 80 % busy |
| `load1`, `load5`, `load15` | | 100 | 1, 5 and 15-minute load averages |
| `cpu.mhz` | MHz | 1 | mean current frequency over all CPUs (Linux `scaling_cur_freq`, else `/proc/cpuinfo`, every 5 s; Windows Actual Frequency, falling back to `CallNtPowerInformation` every 5 s; macOS Apple Silicon IOReport DVFS + `pmgr` / `pmgr-child` tables, active-cluster weighted mean every 4 s) |
| `cpu.e.mhz`, `cpu.p.mhz`, `cpu.s.mhz` | MHz | 1 | per-tier cluster frequencies (Apple Silicon active-residency weighted every 4 s; Linux `scaling_cur_freq` mean per `E`/`P`/`S` tier every 5 s) |
| `procs.run`, `procs.blk` | | 1 | runnable / blocked (Linux; Windows: runnable threads and threads waiting on paging/memory I/O) |
| `procs.threads` | | 1 | macOS: total system thread count (`processor_set_statistics`, every 30 s) |
| `forks` | /s | 1 | 2 significant digits |
| `psi.cpu`, `psi.mem`, `psi.io` (+ `.f` for "full") | % | 1 | share of the interval stalled, from PSI totals |
| `stall.cpu`, `stall.mem`, `stall.io` (+ `.f`) | ms/s | 1 | the same stall time as milliseconds per second (10× the resolution of `psi.*`; Linux) |
| `mem.total`, `mem.avail`, `mem.used`, `mem.cache` | MiB | 1 | macOS `used` = app + wired + compressed; in a memory-constrained Linux container, derived from cgroup v2 `memory.max`, `memory.current` and `memory.stat` (`used` = `current − inactive_file`, `avail` = `total − used`) |
| `mem.app`, `mem.wired`, `mem.free` | MiB | 1 | all three systems; on Linux `wired` = SUnreclaim + KernelStack + PageTables + Percpu, `free` = MemFree, `app` = total − available − wired − `zram.mem` (≥ 0) |
| `mem.dirty`, `mem.wback`, `mem.slab` | MiB | 1 | Linux: data waiting to be written, data being written, and kernel slab caches (every 30 s) |
| `mem.huge`, `mem.hugefree` | MiB | 1 | Linux: memory set aside for huge pages, and the part not in use (every 30 s; only where some is) |
| `mem.comp` | MiB | 1 | macOS compressor; Windows `"Memory Compression"` working set; on Linux the compressed size is `zram.mem` |
| `mem.comp.orig` | MiB | 1 | macOS: what the compressor holds, uncompressed (`total_uncompressed_pages_in_compressor`); the Linux analogue is `zram.orig` |
| `mem.press` | | 1 | macOS memory-pressure level: 1 normal, 2 warn, 4 critical (`kern.memorystatus_vm_pressure_level`) |
| `mem.press.pct` | % | 1 | macOS memory-pressure percentage: `100 − kern.memorystatus_level` (0–100, matching Activity Monitor) |
| `mem.dcmp` | /s | 1 | macOS decompressions per second; 2 significant digits |
| `mem.bw` | GB/s | 10 | Apple Silicon unified memory bandwidth (read + write, exact `AMC Stats` / `Perf Counters` `DCS` byte counters on M1–M5, falling back to `PMP` / `DCS BW` `AMCC RD+WR` / `RD+WR` histograms, every 4 s) |
| `swap.total`, `swap.used` | MiB | 1 | |
| `swap.in`, `swap.out`, `majflt` | pages/s | 1 | 2 significant digits; macOS `majflt` = page-ins; Windows emits `majflt` (`PageReadCount`) and `swap.out` (`DirtyPagesWriteCount`) from `SystemPerformanceInformation` |
| `zram.orig`, `zram.mem` | MiB | 1 | |
| `arc.size` | MiB | 1 | ZFS ARC |
| `arc.hit` | % | 1 | ZFS ARC hit rate |
| `fs.<label>.size` | MiB | 1 | filesystem size (labels and mount points in the info, `fs.<label>`) |
| `fs.<label>.avail` | MiB | 1 | space available to unprivileged users (`statfs` `f_bavail`, Windows `GetDiskFreeSpaceEx`) |
| `fs.<label>.used` | MiB | 1 | size − avail: what users cannot write any more, so used + avail = size as `df` shows it. It counts blocks reserved for root, and space shared by other datasets or volumes of a ZFS pool or APFS container (a pool's size is its datasets' used plus its free space) |
| `fs.<label>.iused`, `fs.<label>.itotal` | | 1 | Linux & macOS: inodes in use and in all (every 30 s); absent where they are made on demand (btrfs, ZFS, APFS, FAT/exFAT/NTFS) |
| `d.<d>.r`, `d.<d>.w` | KiB/s | 1 | 2 significant digits |
| `d.<d>.u` | % | 1 | busy time |
| `d.<d>.rio`, `d.<d>.wio` | /s | 10 | Linux & macOS: read and write requests completed (30 s averages) |
| `d.<d>.await` | ms | 100 | Linux & macOS: mean time a request took, queue included (30 s averages; missing when there was none) |
| `d.<d>.health` | | 1 | drive health / controller state: `0` healthy (`live` / ok), non-zero unhealthy (SMART every 5 min NVMe/SSD, 30 min spinning HDD; Linux `/sys/class/nvme/*/state` every 60 s as fallback) |
| `d.<d>.wear` | % | 1 | SMART percentage of rated endurance used (NVMe/SSD, SATA SSD attributes 231/233) |
| `d.<d>.spare` | % | 1 | SMART available spare capacity remaining (NVMe) |
| `d.<d>.err` | | 1 | SMART cumulative media/data-integrity errors (NVMe) or reallocated/pending/offline sectors (SATA) |
| `zfs.<pool>.state` | | 1 | Linux ZFS pool state (`0` ONLINE, `1` DEGRADED, `2` FAULTED, `3` OFFLINE/REMOVED/UNAVAIL) |
| `md.<name>.state` | | 1 | Linux mdraid state (`0` clean, `1` degraded, `2` syncing, `3` inactive) |
| `md.<name>.degraded` | | 1 | Linux mdraid failed/missing member count |
| `n.<if>.rx`, `n.<if>.tx` | KiB/s | 1 | 2 significant digits; physical interfaces, Tailscale and other tunnels, and on Linux bridges, bonds and VLANs. Tunnels other than Tailscale, and bridges, bonds and VLANs, are added once they are up and have carried traffic. Skipped: loopback, veth pairs, the taps of virtual machines. Inside a container its own end (`eth0`) is recorded as `ether` |
| `n.<if>.rxpk`, `n.<if>.txpk` | /s | 100 | Linux & macOS, `ether` and `wifi`: packets (30 s averages) |
| `n.<if>.rxerr`, `.txerr`, `.rxdrop`, `.txdrop` | /s | 100 | Linux & macOS, `ether` and `wifi`: errors and dropped packets (30 s averages; `.txdrop` Linux only) |
| `tcp.estab` | | 1 | Linux & macOS (via `macos-helper` `T`, or direct `sysctl` when permitted): established TCP connections (every 30 s) |
| `tcp.retrans`, `tcp.active`, `tcp.passive` | /s | 100 | Linux & macOS: TCP segments sent again, connections opened and connections accepted (30 s averages) |
| `n.<if>.rxtot`, `n.<if>.txtot` | MiB | 1 | bytes received / sent since the interface came up (normally boot) |
| `t.cpu`, `t.nvmeN`, `t.<d>`, `t.ssd`, `t.batt` | °C | 1 | on Windows `t.cpu` is the hottest active ACPI thermal zone (every 5 s, held between readings); on Linux a second processor package is `t.cpu1`, and so on; a spinning disk doing no I/O is read every 30 minutes, not to keep it from standby |
| `t.c.N` | °C | 1 | per logical CPU: Linux Intel coretemp "Core K" and Qualcomm Snapdragon per-core thermal zones (every 5 s; absent on AMD k10temp), macOS Apple Silicon M1 SMC core keys / M2+ IOHID MTR sensors (every 10 s) |
| `t.cpu.e`, `t.cpu.p`, `t.cpu.s` | °C | 1 | per-tier CPU cluster temperatures when firmware exposes cluster-level thermal zones without per-core `t.c.N` sensors (Windows ARM64 ACPI `"CPU Cluster N"` zones mapped via `GetSystemCpuSetInformation` LLC clusters; max across clusters sharing a tier, every 5 s) |
| `gN.u`, `gN.mu` | % | 1 | NVIDIA GPU / memory controller utilization; also Windows DXGI/D3DKMT GPUs (`gN.u`) and Intel Mac / eGPU `IOAccelerator` (`gN.u` when Apple Silicon `IOReport`/`AGXAccelerator` is absent). On [Jetson](METRICS.md#jetson-gpu-load), `gN.u` falls back to sysfs `load` (0–1000, rounded to whole percent). Without NVML, only `g0.u` is supplied by this fallback |
| `gN.mem`, `gN.memt` | MiB | 1 | VRAM used / total (NVIDIA NVML, Windows DXGI/D3DKMT, or Intel Mac / eGPU `IOAccelerator` `PerformanceStatistics`) |
| `gN.pw` | W | 10 | board power |
| `gN.pl` | W | 1 | power limit (every 10 s) |
| `gN.t` | °C | 1 | |
| `gN.sm`, `gN.mclk` | MHz | 1 | clocks |
| `gN.thr` | | 1 | NVML clock-event-reason bitmask |
| `gN.fan`, `gN.ps` | %, P-state | 1 | every 10 s |
| `gN.enc`, `gN.dec` | % | 1 | NVENC / NVDEC utilization (every 10 s) |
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
| `qN.u` | % | 1 | Qualcomm Adreno GPU busy: summed `msm` DRM `fdinfo` `drm-engine-gpu` ns deltas when readable, else devfreq runtime PM active residency |
| `qN.mem`, `qN.memt` | MiB | 1 | Qualcomm Adreno GPU resident memory (authoritative `dri/<msm>/gem` via `bedside-read` when installed, else unprivileged `msm` `fdinfo` `drm-resident-memory`) and shared GPU memory budget (50% of host RAM) |
| `qN.sm` | MHz | 1 | Qualcomm Adreno GPU clock (`cur_freq`, `0` when runtime-suspended) |
| `qN.t` | °C | 1 | Qualcomm Adreno GPU temperature (hottest `gpu_*` / `gpuss_*` thermal zone) |
| `npu.u` | % | 1 | Neural accelerator / NPU engine utilization (Windows DXCore + D3DKMT; Linux Qualcomm Hexagon from 19.2 MHz XO CDSP sleep residency via `bedside-read`) |
| `npu.mem`, `npu.memt` | MiB | 1 | Windows NPU memory used / total (DXCore + D3DKMT, every 5 s) |
| `t.npu` | °C | 1 | NPU temperature (Linux Qualcomm: hottest `nsphvx*` / `nsphmx*` / `nsp_*` / `cdsp_*` thermal zone) |
| `pi.uv` | 0/1 | 1 | Raspberry Pi firmware under-voltage alarm (`rpi_volt` `in0_lcrit_alarm`) |
| `m0.u` | % | 1 | Apple GPU active residency |
| `m0.mem`, `m0.memt` | MiB | 1 | Apple GPU: unified memory it has in use / allocated (every few seconds) |
| `m0.t` | °C | 1 | Apple GPU temperature |
| `m0.clk` | MHz | 1 | Apple GPU effective clock while active (`0` when `OFF`; IOReport `GPUPH` + `pmgr` / `pmgr-child` / `sgx` DVFS, every 4 s) |
| `ane.u` | % | 1 | Apple Neural Engine active residency across ANE blocks (IOReport `SoC Stats` / `Device States` `ANE*_SYS`, every 4 s) |
| `media.enc`, `media.dec` | % | 1 | hardware video encoder/decoder active residency (Apple Silicon `VENC*_SYS`/`AVE*_SYS`/`AVD*_SYS` every 4 s; Linux V4L2 video codec runtime PM such as Qualcomm Iris `media.dec` every 5 s) |
| `p.module` | W | 10 | Jetson AGX Orin module input (sum of all three rails below) or external I²C `ina2xx` (`ina219`/`ina226`/`ina260`) hwmon `power1_input` |
| `p.module.gpu_soc`, `p.module.cpu_cv`, `p.module.5v` | W | 10 | INA3221 VDD_GPU_SOC, VDD_CPU_CV and VIN_SYS_5V0 respectively (mV × mA / 10⁶) |
| `p.pkg`, `p.core`, `p.psys` | W | 10 | Linux RAPL / `amd_energy` package (summed across sockets), CPU cores, and platform (`psys`) power; Windows x64 optional AMD RAPL `p.pkg`, plus `p.core` on bare metal only |
| `p.apu`, `p.apu.cpu`, `p.apu.soc`, `p.apu.gfx` | W | 10 | AMD APU (gpu_metrics) |
| `p.cpu`, `p.gpu`, `p.ane`, `p.npu`, `p.dram` | W | 10 | Apple IOReport energy model (4 s averages, `p.ane` for the Neural Engine; on M6+, where unprivileged `Energy Model` omits CPU/ANE energy, `macos-helper` vends `powermetrics` CPU/GPU/ANE/DRAM watts when active, and unprivileged `p.cpu` falls back to `PMP` / `Energy` histograms) or Windows Energy Meter (interval averages, `p.npu` for the NPU). On Linux, `p.dram` is RAPL DRAM power. |
| `p.sys` | W | 10 | whole-system power: Windows Energy Meter system rail; macOS SMC `PSTR` (on desktop Macs without a battery, adds `PowerTelemetryData` `AdapterEfficiencyLoss` for internal AC/DC PSU loss; without `PSTR`, falls back to `WallEnergyEstimate` / `SystemLoad`); on Raspberry Pi 4 without a hardware power sensor, estimated AC wall power (`power_method=model`) |
| `p.display` | W | 10 | Mac built-in display backlight (SMC `PDBR`, or `PBwo` on M5; about every 5 s, instantaneous); absent without such a key |
| `p.in` | W | 10 | Windows: `psu_usb` adapter input, missing on battery or when nonpositive on AC. Mac laptops: power drawn from the adapter, 0 on battery (PowerTelemetryData `SystemPowerIn`, every 10 s) |
| `batt` | % | 1 | battery charge (macOS, Linux `power_supply` batteries, Windows) |
| `ac` | 0/1 | 1 | 1 on external power (where `batt` is) |
| `batt.min` | min | 1 | battery time left, or time to full while on AC (macOS `AvgTimeToEmpty`/`AvgTimeToFull`, every 10 s; Linux from energy and power; Windows `BatteryLifeTime`, on battery only) |
| `batt.w` | W | 10 | battery power, + charging / − discharging (macOS Voltage × Amperage, Linux `power_now` or current × voltage, Windows `IOCTL_BATTERY_QUERY_STATUS` rate; every 10 s on macOS/Windows) |
| `fan.N` | rpm | 1 | chassis fans: macOS SMC `F<N>Ac` (every 10 s), Linux hwmon fans of board/EC chips (`fanN_input`, up to 32); labels in info |
| `t.board` | °C | 1 | hottest motherboard sensor (Super I/O, WMI or EC hwmon chips; Linux) |
| `wifi.rssi`, `wifi.noise` | dBm | 1 | Wi-Fi signal and noise (macOS: `macos-helper` when active, else unprivileged CoreWLAN fallback, every 10 s; Linux: unprivileged `nl80211` station query with `/proc/net/wireless` fallback for signal and noise, first associated interface, every 10 s; Windows `wlanapi.dll` `wifi.rssi` every 10 s via location-free `wlan_intf_opcode_realtime_connection_quality`, `wlan_intf_opcode_rssi`, or signal-quality mapping) |
| `wifi.rate` | Mb/s | 10 | Wi-Fi link rate (macOS: `macos-helper` when active, else unprivileged CoreWLAN fallback; Linux: unprivileged `nl80211` TX/RX station bitrate; Windows `wlanapi.dll` `ulTxRate`/`ulRxRate`, every 10 s) |
| `wifi.cca` | % | 1 | Wi-Fi channel utilization / airtime busy % (macOS: `macos-helper` `wdutil info`, falling back to unprivileged IOReport `Channel / CCA Last Reported` on the background poller thread; Linux: unprivileged `nl80211` `GET_SURVEY`, every 10 s; channel and PHY mode string in `wifi.channel` info key via `wdutil` or unprivileged CoreWLAN `CWChannel`/`activePHYMode` on macOS, or `nl80211` on Linux) |
| `thermal` | | 1 | thermal pressure (0 nominal .. 4: macOS `thermalState`; Linux max cooling-device throttle ratio) |
| `x.<name>` | | 100 | custom metrics: the numbers in the files of `[custom] dir`, every 10 s (docs/METRICS.md, "Custom metrics") |
| `cg.<label>.cpu` | % | 10 | Linux `[cgroups]`: cgroup v2 CPU usage (% of one core, from `cpu.stat`), sparse every `[cgroups] every` |
| `cg.<label>.mem` | MiB | 1 | Linux `[cgroups]`: cgroup v2 memory usage (`memory.current`), sparse every `[cgroups] every` |
| `cg.<label>.r`, `cg.<label>.w` | KiB/s | 1 | Linux `[cgroups]`: cgroup v2 block read/write rate (`io.stat`), when readable, sparse every `[cgroups] every` |
| `procs` | | 1 | every 30 s (Windows: every 5 s) |

A series with a rate of its own is either repeated in every sample in
between or has a value only in the samples where it was read: `procs` on
Linux and macOS, and of the 30 s ones `cpu.irq`, `ctxt`, `intr`,
`mem.dirty`, `mem.slab`, `rio`, `wio`, `await`, `rxpk`, `txpk`,
`tcp.estab`, `tcp.active`, `tcp.passive` and `iused`. Those change at
every reading, and repeating them would take five times the space.

On macOS every physical disk is a `d.<d>` series (up to 64): disks are
looked for again every 60 s, so an external drive attached later is added
once it has done I/O. Disk images are skipped.

Whole-machine power for cost figures is `p.sys` if present,
else `(measured parts + baseline_watts) / psu_efficiency`, where parts are
`p.module`, or `p.apu`, or `p.cpu + p.gpu + p.ane + p.npu + p.dram`, or `p.pkg + Σ gN.pw + Σ aN.pw + Σ iN.pw`.

## Windows helper protocol

The local `win-helper` pipe is separate from daemon protocol 4. `V\n`
still returns `[0,3]`; `R`, `Z` and `S` are unchanged. On a dedicated
connection `C\n` asks for CPU power capabilities, `H\n` for a cached
snapshot; old helpers close this connection on `C` with no fallback
to raw hardware reads ([wire layout and state codes](WINDOWS-RING0.md#transport-and-surfaces)).
On a separate dedicated connection `d\n` asks for cached read-only SATA SMART
health and temperatures for fixed non-rotational ATA/SATA drives (60 s cache),
and `D\n` also includes rotational SATA HDDs (30 min cache); each reply is
`status (u8)`, `len (u32 LE)`, and UTF-8 tab-separated lines
(`dev\thealthy\tcrit_hex\ttemp_c\twear\tspare\thours\terrors\trotational\n`).
Old helpers close this connection on `d`/`D` without affecting `R`/`Z`/`S`.

## bedside-read helper protocol

`bedside-read` (Tier-1 read-only helper, installed with `cap_dac_read_search=ep`)
opens only fixed read-only kernel sysfs/debugfs counter files at startup —
RAPL `intel-rapl:*` powercap zones (falling back to `amd_energy`/`zenergy`
hwmon `energy*_input`), `/sys/kernel/debug/qcom_stats/cdsp`, and
`/sys/kernel/debug/dri/<msm>/gem` — then immediately drops every capability
and sets `PR_SET_NO_NEW_PRIVS` before reading stdin. It never opens another
file and talks over stdin/stdout, one line each way:

- `m\n` (RAPL v2 multi-zone) → `v2 <kind>:<energy_uj>:<max_uj> ...\n`,
  with one token per counter found (`kind` is `pkg`, `core`, `dram` or `psys`;
  `-` for an unavailable value, also of a counter that could not be opened,
  so a sum over several never looks complete without it; `0` when
  `max_energy_range_uj` is absent; `v2 -\n` when no counter was found);
- `z\n` (legacy RAPL 4-field) → `<pkg_uj> <child_uj> <pkg_max_uj>
  <child_max_uj>\n`, `-` for an unavailable field;
- `qn\n` (Qualcomm Hexagon CDSP fast path) → `v1 cdsp:<ticks>\n` (19.2 MHz XO
  `Accumulated Duration` sleep ticks, or `v1 -\n` when unavailable);
- `qg\n` (Qualcomm Adreno/msm GEM memory) → `v1 gem_res:<bytes>\n` (global
  `msm` GEM `Resident:` bytes, or `v1 -\n` when unavailable);
- `q\n` (Qualcomm probe / both) → `v1 cdsp:<ticks> gem_res:<bytes>\n`
  (omitting unavailable fields, or `v1 -\n` when neither opened);
- it exits at EOF.

Each RAPL counter wraps independently at its `max_energy_range_uj` before
summing sockets or cores in the same domain (`p.pkg`, `p.core`, `p.dram`,
`p.psys`).

## bedside-smart helper protocol

`bedside-smart` (Tier-2 block-device ioctl helper, installed with
`cap_dac_read_search,cap_sys_rawio,cap_sys_admin=ep`) sets
`PR_SET_NO_NEW_PRIVS`, discovers NVMe controllers under `/sys/class/nvme` and
non-removable SATA devices under `/sys/block`, and talks over its stdin and
stdout, one line each way (never accepting device paths from stdin):

- `s\n` → `v1 <dev>:<health>:<crit_hex>:<wear>:<spare>:<hours>:<errors> ...\n`
  for NVMe controllers and non-rotational SATA drives (`v1 -\n` when none),
  where `health` is `1` (ok) or `0` (failing), `crit_hex` is the hexadecimal
  NVMe critical-warning byte (`0` on SATA), and missing fields are `-`;
- `S\n` → same format, also probing rotational SATA drives;
- it exits at EOF.

## bedside-vcio helper protocol

`bedside-vcio` (installed with `cap_dac_override=ep`) closes inherited
descriptors, opens `/dev/vcio` read-only once, immediately drops all
capabilities (`capset` to zero) and sets `PR_SET_NO_NEW_PRIVS`, and talks over
its stdin and stdout, one line each way:

- `v\n` → `v1 <core_mv|-> <pmic_mc|->\n`, where `core_mv` is the SoC core rail
  voltage in millivolts (`measure_volts core`) and `pmic_mc` is the PMIC die
  temperature in millidegrees Celsius (`measure_temp pmic`), or `-` when
  unavailable;
- it exits at EOF.

# bedside-proto

The wire protocol of [bedside](https://github.com/theontho/bedside), a
system monitor with history for Linux, macOS and Windows: frames, the
request and answer codecs, history query results, the limits a query must
keep, the info keys, the alerts and listening-sockets answers, the error
names a daemon answers with (`err`), and the handshake's messages.

It does no I/O and has no dependencies. To talk to a daemon, use
[bedside-client](https://crates.io/crates/bedside-client), which is built
on it; use this crate directly to write a client of your own (another
event loop, another transport) or to serve the protocol.

```rust
use bedside_proto::{self as proto, req, resp};

let mut out = Vec::new();
proto::auth::hello_frame(&mut out); // the first frame of every connection
proto::empty_frame(&mut out, req::INFO); // the daemon answers `I`
proto::query_frame(&mut out, 1_800_000_000, 1_800_003_600, 60, &["cpu", "mem.used"]);
// ... send `out`, read frames back: `A` (auth::parse_challenge), `I`, then
// for the answer of type `C`:
// let history = proto::decode_history(&payload)?;
```

`series` names the series (`series::CPU`, `series::fs_avail("root")`),
gives their units (`series::unit`), and classifies them by group
(`series::group`, `series::SeriesGroup`) and power-rail role
(`series::power_role`, `series::PowerRole`, `series::is_power`,
`series::is_whole_system_power`); `info::Info` reads the info keys
typed (`cores()`, `boot()`, `os()`, `gpus()`, `filesystems()`,
`home_filesystem()`, `interval_duration()`); `RSeries::bucket(i)` gives a
history bucket's n, min, avg and max in real units, `RFrame::buckets(name)`
each with its start time, and `align` widens a range to whole steps.
`decode_live` reads an `L` frame: the values and the sample's time to
the millisecond (`LiveTime`). The requests with a payload have encoders
that write every field: `query_frame`, `jobs_frame`, `job_series_frame`,
`Subscribe::frame`, `usage::request_frame`, `procs::request_pids_frame`,
`listening::request_frame`, `changes::request_frame`.

One naming rule holds throughout: a `*_frame` function appends a whole
frame (length, type, payload), ready to send as it is; `decode*` and
`parse*` read a payload (the bytes after the type); `write*` write a text
answer's payload. `frame` wraps a payload built by hand, `split_frame`
cuts a frame into its type and payload, and `check_request` checks a
request's payload with the decoders a daemon uses.

The text answers have parsers and writers too: `alerts` (`w` → `W`:
`alerts::parse`, `alerts::write_line`), `listening` (`t` → `T`, the
listening sockets: `listening::parse`, `listening::write`) and `storage`
(`v` → `V`, the storage facts: `storage::parse`, `storage::write`; the
`u` request that sets `[retention]` and `[budget]`: `storage::set_frame`,
`storage::decode_set`) and `sensors` (`n` → `N`: `sensors::parse` gives
readings with a typed `Group` and `Unit`, a value and the upper bound
when the host gives one; `sensors::parse_at_most` reads the first rows
only; `sensors::write_row`, `sensors::write`), and `procs` (`p` → `P`:
`procs::parse`, `procs::write`). The two JSON answers read into types
too: `agents` (`g` → `G`, the coding agents: `agents::parse`,
`agents::write`) and `jobs` (`j` → `J`: `jobs::parse`, `jobs::write`),
with `json`, a small strict JSON reader and writer, under them.

The protocol is described in
[docs/PROTOCOL.md](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md):
framing, every request and answer, the info keys, and the series with
their units and scales. The protocol version is `bedside_proto::VERSION`
(the `proto` info key).

## Versions

bedside-proto is released with bedside, with the same version number. Its
API may change between minor versions until 1.0; the protocol itself
changes only with a new `VERSION` (4 since bedside 0.4.0). Every
connection starts with a hello that carries it: a daemon of another
version answers with an error that says which side to upgrade, and a
client stops at a challenge of another version (docs/PROTOCOL.md,
"Versions"). Within a protocol version daemons only add (info keys,
series, fields of text and JSON answers): a client ignores what it does
not know.

The decoded answers (`events::Event`, `alerts::Alert`,
`listening::Listener`, `RFrame`, ...) and the requests that may grow
(`Subscribe`, `usage::AgentsRequest`) are `#[non_exhaustive]`, so that a
later version can add fields and variants without breaking a build:
build them with their `new` or from `Default`, then their
`with_<field>` methods, one per public field (a text takes anything that
converts into it, an optional field the value itself:
`sensors::Reading::new(..).with_max(5000.0)`,
`events::Job::default().with_label("build").with_lease("L7")`). The
wire's fixed values (`Bucket`, `LiveTime`) are plain structs, and
`changes::Cursor` is opaque (`from_bytes`, `as_bytes`, or its text).

## License

MIT

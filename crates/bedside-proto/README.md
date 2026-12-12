# bedside-proto

The wire protocol of [bedside](https://github.com/theontho/bedside), a
system monitor with history for Linux, macOS and Windows: frames, the
request and answer codecs, history query results, the limits a query must
keep, the info keys, the alerts and listening-sockets answers, the error names a daemon answers with (`err`), and
the token handshake's messages.

It does no I/O and has no dependencies. To talk to a daemon, use
[bedside-client](https://crates.io/crates/bedside-client), which is built
on it; use this crate directly to write a client of your own (another
event loop, another transport) or to serve the protocol.

```rust
use bedside_proto::{self as proto, req, resp};

let mut out = Vec::new();
proto::simple(&mut out, req::INFO); // the daemon answers `I`
proto::encode_query(&mut out, 1_800_000_000, 1_800_003_600, 60, &["cpu", "mem.used"]);
// ... send `out`, read frames back; for an answer of type `C` or `R`:
// let history = proto::decode_any(ty, &payload)?;
```

`series` names the series (`series::CPU`, `series::fs_avail("root")`)
and gives their units (`series::unit`); `info::Info` reads the info keys
typed (`cores()`, `boot()`, `os()`, `gpus()`, `filesystems()`,
`home_filesystem()`, `interval_duration()`); `RSeries::bucket(i)` gives a
history bucket's n, min, avg and max in real units, `RFrame::buckets(name)`
each with its start time, and `align` widens a range to whole steps.
`encode_subscribe(b, SUBSCRIBE_MS)` asks for live sample times to the
millisecond, and `decode_live_time` reads them (`LiveTime`) from an `L`
frame, or whole seconds from a daemon that does not send them.
The text answers have parsers and writers too: `alerts` (`w` → `W`:
`alerts::parse`, `alerts::write_line`) and `listening` (`t` → `T`, the
listening sockets: `listening::parse`, `listening::write`).

The protocol is described in
[docs/PROTOCOL.md](https://github.com/theontho/bedside/blob/main/docs/PROTOCOL.md):
framing, every request and answer, the info keys, and the series with
their units and scales. The protocol version is `bedside_proto::VERSION`
(the `proto` info key).

## Versions

bedside-proto is released with bedside, with the same version number. Its
API may change between minor versions until 1.0; the protocol itself
changes only with a new `VERSION`. Within a protocol version daemons only add (info
keys, series, requests, fields): a client ignores what it does not know,
and refuses a daemon whose `proto` differs from the `VERSION` it was built
for (docs/PROTOCOL.md, "Compatibility").

## License

MIT

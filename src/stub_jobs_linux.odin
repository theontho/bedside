#+build linux
// Placeholder (replaced by jobs.odin).
package vitals

Tracker :: struct {}

tracker_init :: proc(t: ^Tracker, cfg: ^Config, col: ^Collector) -> bool { return false }
tracker_destroy :: proc(t: ^Tracker) {}
tracker_tick :: proc(t: ^Tracker, ts: i64, col: ^Collector) {}
tracker_write_json :: proc(t: ^Tracker, b: ^Buf, since: i64) { buf_string(b, "{\"live\":[],\"done\":[]}") }
tracker_series :: proc(t: ^Tracker, key: string) -> (Result, bool) { return {}, false }

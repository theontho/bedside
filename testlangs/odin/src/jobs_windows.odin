#+build windows
// Stub job tracker for Windows (cgroup/agent-coord tracking is Linux/macOS only).
package vitals

Tracker :: struct {}

tracker_init :: proc(t: ^Tracker, cfg: ^Config, col: ^Collector) -> bool {
	_ = t
	_ = cfg
	_ = col
	return false
}

tracker_destroy :: proc(t: ^Tracker) {
	_ = t
}

tracker_tick :: proc(t: ^Tracker, now: i64, col: ^Collector) {
	_ = t
	_ = now
	_ = col
}

tracker_write_json :: proc(t: ^Tracker, out: ^Buf, since: i64) {
	_ = t
	_ = since
	buf_string(out, "{\"live\":[],\"done\":[]}")
}

tracker_series :: proc(t: ^Tracker, key: string) -> (Result, bool) {
	_ = t
	_ = key
	return {}, false
}

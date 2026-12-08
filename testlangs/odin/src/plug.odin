// Optional smart plug: whole-machine power at the wall, recorded as p.wall.
// A background thread polls the plug's local HTTP API every `interval` seconds
// and publishes the last reading atomically; readings older than 3 intervals
// are dropped. Shelly Gen2+ GET /rpc/Switch.GetStatus?id=N ("apower"), Shelly
// Gen1 GET /meter/N ("power"), Tasmota GET /cm?cmnd=Status%208 ("Power").
package vitals

import "core:c"
import "core:strings"
import "core:sync"
import "core:sys/posix"
import "core:thread"

Plug_Kind :: enum u32 {
	shelly,
	shelly1,
	tasmota,
}

@(private = "file")
Plug_State :: struct {
	host:         [256]u8, // "host:port"
	host_len:     int,
	hostname_len: int,
	kind:         Plug_Kind,
	channel:      u32,
	interval_s:   u32,
	watts_bits:   u64,
	stamp_ns:     u64,
	stop:         bool,
}

Plug :: struct {
	st:     ^Plug_State,
	id:     u32,
	thread: ^thread.Thread,
}

plug_init :: proc(p: ^Plug, cfg: Plug_Config, reg: ^Registry) -> bool {
	url := cfg.url
	if strings.has_prefix(url, "http://") do url = url[7:]
	if strings.has_prefix(url, "https://") do return false
	if i := strings.index_byte(url, '/'); i >= 0 do url = url[:i]
	if len(url) == 0 || len(url) > 200 do return false
	last_colon := strings.last_index_byte(url, ':')
	has_port := last_colon >= 0 && url[0] != '['
	st := new(Plug_State)
	hp := has_port ? url : tprintf("%s:80", url)
	copy(st.host[:], hp)
	st.host_len = len(hp)
	st.hostname_len = has_port ? last_colon : len(url)
	switch cfg.kind {
	case "tasmota":
		st.kind = .tasmota
	case "shelly1":
		st.kind = .shelly1
	case:
		st.kind = .shelly
	}
	st.channel = cfg.channel
	st.interval_s = max(cfg.interval, 1)
	p^ = Plug{st = st, id = reg_add(reg, "p.wall", 10)}
	return true
}

plug_destroy :: proc(p: ^Plug) {
	sync.atomic_store_explicit(&p.st.stop, true, .Release)
	if p.thread != nil {
		thread.join(p.thread)
		thread.destroy(p.thread)
	}
	free(p.st)
}

plug_sample :: proc(p: ^Plug, s: ^Sample) {
	if p.thread == nil {
		p.thread = thread.create_and_start_with_data(p.st, plug_poll)
	}
	stamp := sync.atomic_load_explicit(&p.st.stamp_ns, .Acquire)
	if stamp == 0 || mono_ns() - stamp > 3 * u64(p.st.interval_s) * 1_000_000_000 do return
	sample_setf(s, p.id, 10, transmute(f64)sync.atomic_load_explicit(&p.st.watts_bits, .Acquire))
}

@(private = "file")
plug_poll :: proc(data: rawptr) {
	st := (^Plug_State)(data)
	buf := make([]u8, 16 * 1024)
	defer delete(buf)
	fails: u64 = 0
	for !sync.atomic_load_explicit(&st.stop, .Acquire) {
		t0 := mono_ns()
		if w, ok := plug_read_once(st, buf); ok {
			sync.atomic_store_explicit(&st.watts_bits, transmute(u64)w, .Release)
			sync.atomic_store_explicit(&st.stamp_ns, mono_ns(), .Release)
			fails = 0
		} else {
			fails += 1
			// Shelly Gen1 has no RPC endpoint: switch after a few failures
			if st.kind == .shelly && fails >= 3 do st.kind = .shelly1
		}
		free_all(context.temp_allocator)
		// sleep in small steps so shutdown is quick; back off when failing
		period_ms := u64(st.interval_s) * 1000 * min(fails + 1, 15)
		for !sync.atomic_load_explicit(&st.stop, .Acquire) && (mono_ns() - t0) / 1_000_000 < period_ms do sleep_ms(100)
	}
}

@(private = "file")
plug_read_once :: proc(st: ^Plug_State, buf: []u8) -> (f64, bool) {
	path: string
	switch st.kind {
	case .shelly:
		path = tprintf("/rpc/Switch.GetStatus?id=%d", st.channel)
	case .shelly1:
		path = tprintf("/meter/%d", st.channel)
	case .tasmota:
		path = "/cm?cmnd=Status%208"
	}
	body, ok := plug_http_get(string(st.host[:st.host_len]), string(st.host[:st.hostname_len]), path, buf)
	if !ok do return 0, false
	return plug_parse_power(st.kind, body)
}

// Minimal HTTP/1.0 GET with 3 s timeouts; returns the body.
@(private = "file")
plug_http_get :: proc(hostport: string, hostname: string, path: string, buf: []u8) -> (string, bool) {
	fd, ok := proto_connect(hostport)
	if !ok do return "", false
	defer posix.close(fd)
	tv := posix.timeval{tv_sec = 3}
	posix.setsockopt(fd, posix.SOL_SOCKET, .RCVTIMEO, &tv, size_of(tv))
	posix.setsockopt(fd, posix.SOL_SOCKET, .SNDTIMEO, &tv, size_of(tv))
	req := tprintf("GET %s HTTP/1.0\r\nHost: %s\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n", path, hostname)
	if len(req) > 512 do return "", false
	if write_all(fd, transmute([]u8)req) != .None do return "", false
	n := 0
	for n < len(buf) {
		room := len(buf) - n
		k := posix.read(fd, raw_data(buf[n:]), c.size_t(room))
		if k <= 0 do break
		n += int(k)
	}
	resp := string(buf[:n])
	if !strings.has_prefix(resp, "HTTP/1.") || len(resp) < 12 || resp[9] != '2' do return "", false
	hdr_end := strings.index(resp, "\r\n\r\n")
	if hdr_end < 0 do return "", false
	return resp[hdr_end + 4:], true
}

// Power in watts from the plug's JSON (number after the kind's key).
plug_parse_power :: proc(kind: Plug_Kind, body: string) -> (f64, bool) {
	key: string
	switch kind {
	case .shelly:
		key = "\"apower\""
	case .shelly1:
		key = "\"power\""
	case .tasmota:
		key = "\"Power\""
	}
	at := strings.index(body, key)
	if at < 0 do return 0, false
	i := at + len(key)
	for i < len(body) && (body[i] == ' ' || body[i] == ':') do i += 1
	k := i
	for k < len(body) {
		ch := body[k]
		if !((ch >= '0' && ch <= '9') || ch == '.' || ch == '-' || ch == 'e' || ch == 'E' || ch == '+') do break
		k += 1
	}
	v, ok := parse_float(body[i:k])
	if !ok || v != v || v < 0 || v > 100_000 do return 0, false
	return v, true
}

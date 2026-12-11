// Daemon wire protocol (read-only). See docs/PROTOCOL.md in the Zig repo.
//
// Frame: u32 LE length N, then N bytes: u8 type, payload. All integers LE.
// Strings: u16 LE length + bytes.
package vitals

import "core:c"
import "core:mem"
import "core:strings"
import "core:sys/posix"

MAX_FRAME :: u32(16 << 20)
PROTO_VERSION :: 1
NONE :: min(i32)

REQ_INFO :: 'i'
REQ_SUBSCRIBE :: 's'
REQ_QUERY :: 'q'
REQ_JOBS :: 'j'
REQ_JOB_SERIES :: 'k'
REQ_PROCS :: 'p'
REQ_SENSORS :: 'n'

RESP_INFO :: 'I'
RESP_DIRECTORY :: 'D'
RESP_LIVE :: 'L'
RESP_RESULT :: 'R'
RESP_JOBS :: 'J'
RESP_PROCS :: 'P'
RESP_SENSORS :: 'N'
RESP_ERR :: 'E'

// Start a frame of ty in b; returns the offset to pass to frame_end.
frame_begin :: proc(b: ^Buf, ty: u8) -> int {
	at := buf_len(b)
	buf_u32(b, 0)
	buf_byte(b, ty)
	return at
}

frame_end :: proc(b: ^Buf, at: int) {
	n := u32(buf_len(b) - at - 4)
	put_u32(b.list[at:at + 4], n)
}

str16 :: proc(b: ^Buf, s: string) {
	n := min(len(s), 65535)
	buf_u16(b, u16(n))
	buf_string(b, s[:n])
}

rd_str16 :: proc(r: ^Reader) -> (v: string, ok: bool) {
	n := rd_u16(r) or_return
	s := rd_take(r, int(n)) or_return
	return string(s), true
}

clamp32 :: proc(v: i64) -> i32 {
	return i32(clamp(v, i64(min(i32)) + 1, i64(max(i32))))
}

// Encode a query result ('R').
encode_result :: proc(b: ^Buf, res: ^Result) {
	at := frame_begin(b, RESP_RESULT)
	buf_i64(b, res.start)
	buf_u32(b, res.step)
	buf_u32(b, u32(res.nb))
	str16(b, res.tier)
	buf_u16(b, u16(len(res.series)))
	for s in res.series {
		str16(b, s.name)
		buf_u32(b, s.scale == 0 ? 1 : s.scale)
		for a in s.aggs {
			if a.n == 0 {
				buf_i32(b, 0)
				buf_i32(b, NONE)
				buf_i32(b, NONE)
				buf_i32(b, NONE)
			} else {
				avg, _ := agg_avg(a)
				buf_i32(b, i32(min(a.n, i64(max(i32)))))
				buf_i32(b, clamp32(a.min))
				buf_i32(b, clamp32(round_i64(avg)))
				buf_i32(b, clamp32(a.max))
			}
		}
	}
	frame_end(b, at)
}

// Decoded 'R' frame. Values are scaled integers; NONE where n == 0.
Bucket :: struct {
	n, min, avg, max: i32,
}

RSeries :: struct {
	name:  string,
	scale: u32,
	b:     []Bucket,
}

RFrame :: struct {
	start:  i64,
	step:   u32,
	nb:     u32,
	tier:   string,
	series: []RSeries,
}

rframe_find :: proc(f: ^RFrame, name: string) -> ^RSeries {
	for &s in f.series do if s.name == name do return &s
	return nil
}

// Decode an 'R' payload (after the type byte). Slices point into a / payload.
decode_result :: proc(a: mem.Allocator, payload: []u8) -> (f: RFrame, ok: bool) {
	r := Reader{data = payload}
	f.start = rd_i64(&r) or_return
	f.step = rd_u32(&r) or_return
	f.nb = rd_u32(&r) or_return
	f.tier = rd_str16(&r) or_return
	ns := rd_u16(&r) or_return
	f.series = make([]RSeries, ns, a)
	for &s in f.series {
		s.name = rd_str16(&r) or_return
		s.scale = rd_u32(&r) or_return
		if u64(f.nb) * 16 > u64(rd_rest(&r)) do return
		s.b = make([]Bucket, f.nb, a)
		for &bk in s.b {
			bk.n = rd_i32(&r) or_return
			bk.min = rd_i32(&r) or_return
			bk.avg = rd_i32(&r) or_return
			bk.max = rd_i32(&r) or_return
		}
	}
	return f, true
}

encode_query :: proc(b: ^Buf, start: i64, stop: i64, step: u32, names: []string) {
	at := frame_begin(b, REQ_QUERY)
	buf_i64(b, start)
	buf_i64(b, stop)
	buf_u32(b, step)
	buf_u16(b, u16(len(names)))
	for n in names do str16(b, n)
	frame_end(b, at)
}

// ---------------------------------------------------------------- connections

set_nonblock :: proc(fd: posix.FD, on: bool = true) {
	fl := posix.fcntl(fd, .GETFL)
	if on {
		posix.fcntl(fd, .SETFL, c.int(fl | posix.O_NONBLOCK))
	} else {
		posix.fcntl(fd, .SETFL, c.int(fl & ~c.int(posix.O_NONBLOCK)))
	}
}

set_cloexec :: proc(fd: posix.FD) {
	posix.fcntl(fd, .SETFD, c.int(posix.FD_CLOEXEC))
}

split_host_port :: proc(addr: string) -> (host: string, port: string) {
	host = addr
	port = "7777"
	if colon := strings.last_index_byte(addr, ':'); colon >= 0 {
		host = addr[:colon]
		port = addr[colon + 1:]
	}
	host = strings.trim(host, "[]")
	return
}

// Connect to "unix:/path", "/path" or "host:port" (default port 7777).
proto_connect :: proc(addr: string) -> (posix.FD, bool) {
	path := addr
	if strings.has_prefix(addr, "unix:") do path = addr[5:]
	if len(path) > 0 && (path[0] == '/' || path[0] == '.') do return connect_unix(path)
	host, port := split_host_port(addr)
	hints: posix.addrinfo
	hints.ai_socktype = .STREAM
	res: ^posix.addrinfo
	if posix.getaddrinfo(cz(host), cz(port), &hints, &res) != nil do return -1, false
	defer posix.freeaddrinfo(res)
	for ai := res; ai != nil; ai = ai.ai_next {
		fd := posix.socket(ai.ai_family, .STREAM)
		if fd < 0 do continue
		if connect_timeout(fd, ai.ai_addr, ai.ai_addrlen, 3000) {
			set_cloexec(fd)
			return fd, true
		}
		posix.close(fd)
	}
	return -1, false
}

@(private = "file")
connect_timeout :: proc(fd: posix.FD, addr: ^posix.sockaddr, ln: posix.socklen_t, ms: c.int) -> bool {
	set_nonblock(fd, true)
	defer set_nonblock(fd, false)
	if posix.connect(fd, addr, ln) == .OK do return true
	if posix.errno() != .EINPROGRESS do return false
	pfd := [1]posix.pollfd{{fd = fd, events = {.OUT}}}
	if posix.poll(&pfd[0], 1, ms) <= 0 do return false
	err: c.int = 0
	elen := posix.socklen_t(size_of(c.int))
	posix.getsockopt(fd, posix.SOL_SOCKET, .ERROR, &err, &elen)
	return err == 0
}

unix_addr :: proc(path: string) -> (sa: posix.sockaddr_un, ok: bool) {
	sa.sun_family = .UNIX
	if len(path) >= len(sa.sun_path) do return sa, false
	for i in 0 ..< len(path) do sa.sun_path[i] = c.char(path[i])
	return sa, true
}

@(private = "file")
connect_unix :: proc(path: string) -> (posix.FD, bool) {
	sa, ok := unix_addr(path)
	if !ok do return -1, false
	fd := posix.socket(.UNIX, .STREAM)
	if fd < 0 do return -1, false
	if posix.connect(fd, cast(^posix.sockaddr)&sa, posix.socklen_t(size_of(sa))) != .OK {
		posix.close(fd)
		return -1, false
	}
	set_cloexec(fd)
	return fd, true
}

// Blocking frame reader for clients.
Conn :: struct {
	fd:     posix.FD,
	input:  [dynamic]u8,
	start:  int,
	// a write failed (EPIPE: the daemon closed first): the connection is lost
	broken: bool,
}

Conn_Error :: enum {
	None,
	Corrupt,
	Timeout,
	Interrupted,
	Closed,
	Server_Error,
}

conn_destroy :: proc(cn: ^Conn) {
	posix.close(cn.fd)
	delete(cn.input)
}

conn_send :: proc(cn: ^Conn, data: []u8) -> bool {
	if write_all(cn.fd, data) == .None do return true
	cn.broken = true
	return false
}

Frame :: struct {
	ty:      u8,
	payload: []u8,
}

// Next complete frame already buffered, if any.
conn_poll :: proc(cn: ^Conn) -> (f: Frame, have: bool, err: Conn_Error) {
	avail := cn.input[cn.start:]
	if len(avail) < 4 do return
	n := get_u32(avail[0:4])
	if n == 0 || n > MAX_FRAME do return {}, false, .Corrupt
	if u64(len(avail)) < 4 + u64(n) do return
	cn.start += 4 + int(n)
	return Frame{ty = avail[4], payload = avail[5:4 + n]}, true, .None
}

// Read more bytes from the socket (call when conn_poll returned nothing).
// Invalidates payloads returned earlier. Returns .Closed on EOF.
conn_fill :: proc(cn: ^Conn, timeout_ms: c.int) -> Conn_Error {
	if cn.start > 0 {
		rest := len(cn.input) - cn.start
		copy(cn.input[0:rest], cn.input[cn.start:])
		resize(&cn.input, rest)
		cn.start = 0
	}
	pfd := [1]posix.pollfd{{fd = cn.fd, events = {.IN}}}
	pr := posix.poll(&pfd[0], 1, timeout_ms)
	if pr == 0 do return .Timeout
	if pr < 0 do return .Interrupted
	old := len(cn.input)
	// grow geometrically and without zeroing: a fixed 64 KiB step and a
	// zeroing resize made reading one large answer quadratic
	if cap(cn.input) - old < 65536 do reserve(&cn.input, old + 65536 + cap(cn.input))
	non_zero_resize(&cn.input, cap(cn.input))
	room := len(cn.input) - old
	k := posix.read(cn.fd, raw_data(cn.input[old:]), c.size_t(room))
	if k <= 0 {
		resize(&cn.input, old)
		return .Closed
	}
	resize(&cn.input, old + int(k))
	return .None
}

// Wait for a frame of type want (skipping others), copying its payload into a.
conn_await :: proc(cn: ^Conn, a: mem.Allocator, want: u8, timeout_ms: c.int) -> ([]u8, Conn_Error) {
	for {
		for {
			f, have, err := conn_poll(cn)
			if err != .None do return nil, err
			if !have do break
			if f.ty == want do return slice_clone(f.payload, a), .None
			if f.ty == RESP_ERR {
				eprintf("vitals: server error: %s\n", string(f.payload))
				return nil, .Server_Error
			}
		}
		if e := conn_fill(cn, timeout_ms); e != .None do return nil, e
	}
}

slice_clone :: proc(s: []u8, a: mem.Allocator) -> []u8 {
	out := make([]u8, len(s), a)
	copy(out, s)
	return out
}

// Fleet view: every host in the hosts table at once, one btop-style box
// each. The view keeps its own connections (one per host, open while it is
// shown) with the main view's reconnect backoff, and a short history per
// host from live frames.
package vitals

import "core:c"
import "core:math"
import "core:strings"
import "core:sync"
import "core:sys/posix"

// Hosts the fleet view connects to and shows (more are counted in the
// footer); the view scrolls when they do not fit.
FLEET_MAX_HOSTS :: 256
@(private = "file")
MAX_ADDRS :: 8

// A name lookup on its own thread, so slow DNS never freezes the UI. The
// fleet abandons a lookup it no longer wants; whichever side finishes last
// frees it (state: running -> done or abandoned). Allocated with calloc: the
// thread has no Odin context.
@(private = "file")
Resolve :: struct {
	state: u32,
	host:  [256]u8,
	port:  [16]u8,
	n:     int,
	addrs: [MAX_ADDRS]posix.sockaddr_storage,
	lens:  [MAX_ADDRS]posix.socklen_t,
	fams:  [MAX_ADDRS]posix.AF,
}

@(private = "file")
RES_RUNNING :: 0
@(private = "file")
RES_DONE :: 1
@(private = "file")
RES_ABANDONED :: 2

@(private = "file")
resolve_start :: proc(host, port: string) -> ^Resolve {
	if len(host) >= 256 || len(port) >= 16 do return nil
	r := (^Resolve)(posix.calloc(1, size_of(Resolve)))
	if r == nil do return nil
	copy(r.host[:], host)
	copy(r.port[:], port)
	th: posix.pthread_t
	if posix.pthread_create(&th, nil, resolve_run, r) != .NONE {
		// no thread: resolve here (blocking, as before)
		resolve_lookup(r)
		sync.atomic_store(&r.state, RES_DONE)
		return r
	}
	posix.pthread_detach(th)
	return r
}

@(private = "file")
resolve_lookup :: proc "contextless" (r: ^Resolve) {
	hints: posix.addrinfo
	hints.ai_socktype = .STREAM
	res: ^posix.addrinfo
	if posix.getaddrinfo(cstring(&r.host[0]), cstring(&r.port[0]), &hints, &res) != nil do return
	defer posix.freeaddrinfo(res)
	for ai := res; ai != nil; ai = ai.ai_next {
		if r.n == MAX_ADDRS do break
		if ai.ai_addr == nil || int(ai.ai_addrlen) > size_of(posix.sockaddr_storage) do continue
		r.addrs[r.n] = {}
		src := ([^]u8)(ai.ai_addr)[:ai.ai_addrlen]
		dst := ([^]u8)(&r.addrs[r.n])[:ai.ai_addrlen]
		for b, k in src do dst[k] = b
		r.lens[r.n] = ai.ai_addrlen
		r.fams[r.n] = ai.ai_family
		r.n += 1
	}
}

@(private = "file")
resolve_run :: proc "c" (arg: rawptr) -> rawptr {
	r := (^Resolve)(arg)
	resolve_lookup(r)
	// the fleet gave up on it meanwhile: free it here
	if _, ok := sync.atomic_compare_exchange_strong(&r.state, RES_RUNNING, RES_DONE); !ok do posix.free(r)
	return nil
}

// The fleet no longer wants the answer.
@(private = "file")
resolve_abandon :: proc(r: ^Resolve) {
	if _, ok := sync.atomic_compare_exchange_strong(&r.state, RES_RUNNING, RES_ABANDONED); !ok do posix.free(r)
}
@(private = "file")
MAX_GPU_ROWS :: 2
@(private = "file")
PREFILL_SAMPLES :: 300
@(private = "file")
prefill_names := [?]string{"cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"}

Fleet_State :: enum {
	Idle,
	Connecting,
	Live,
	Down,
}

Fleet_Host :: struct {
	name, addr:      string,
	idx:             int, // app host index (the key that opens it)
	conn:            ^Conn,
	// name lookup in progress (TCP hosts)
	res:             ^Resolve,
	// its addresses, tried in order until one connects
	addrs:           [MAX_ADDRS]posix.sockaddr_storage,
	lens:            [MAX_ADDRS]posix.socklen_t,
	fams:            [MAX_ADDRS]posix.AF,
	n_addrs:         int,
	addr_i:          int,
	pend_fd:         posix.FD, // non-blocking connect in progress
	pend_until_ns:   u64,
	state:           Fleet_State,
	dir:             ^Tui_Dir,
	info:            Tui_Info,
	have:            bool,
	// a live frame arrived on the current connection (until then a
	// reconnected host is not "live", whatever it showed before)
	live_seen:       bool,
	last_t:          i64,
	last_frame_ns:   u64,
	reconnect_at_ns: u64,
	backoff_ms:      u64,
	interval_s:      u32,
	dup:             bool, // same machine as an earlier entry: hidden
	prefilled:       bool,
	filled:          bool,
	h_cpu:           Hist,
	h_gpu:           [MAX_GPU_ROWS]Hist,
	h_ram:           Hist,
	h_watts:         Hist,
	// busiest process (daemons with `procs=` in their info), every 5 s
	top_name:        [32]u8,
	top_len:         int,
	top_cpu:         Maybe(f64),
	top_req_ns:      u64,
}

Fleet :: struct {
	hosts:   []Fleet_Host,
	fd_host: [FLEET_MAX_HOSTS]int,
	fd_n:    int,
	open_:   bool,
	// hosts in the table beyond FLEET_MAX_HOSTS (named in the footer)
	extra:   int,
	// first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
	scroll:  int,
	// the grid of the last frame (scroll limits, drag step)
	grid:    Grid,
}

@(private = "file")
label :: proc(h: ^Fleet_Host) -> string {
	return masked(1, "host ", h.idx + 1, tinfo_or(&h.info, "host", h.name))
}

fleet_new :: proc(hosts: []Host) -> ^Fleet {
	f := new(Fleet)
	n := min(len(hosts), FLEET_MAX_HOSTS)
	f.hosts = make([]Fleet_Host, n)
	for h, i in hosts[:n] {
		f.hosts[i] = Fleet_Host{name = h.name, addr = h.addr, idx = i, dir = dir_new(), pend_fd = -1, interval_s = 1}
		dir_reset(f.hosts[i].dir, 0)
	}
	f.extra = len(hosts) - n
	return f
}

// Start connecting to every host (non-blocking).
fleet_open :: proc(f: ^Fleet) {
	f.open_ = true
	for &h in f.hosts {
		h.backoff_ms = 0
		h.reconnect_at_ns = 0
		if h.conn == nil && h.pend_fd < 0 && !h.dup do start_connect(f, &h)
	}
}

@(private = "file")
drop_conn :: proc(h: ^Fleet_Host) {
	if h.conn != nil {
		conn_destroy(h.conn)
		free(h.conn)
		h.conn = nil
	}
}

// Close every connection (values and history stay for the next open).
fleet_close :: proc(f: ^Fleet) {
	f.open_ = false
	for &h in f.hosts {
		drop_conn(&h)
		if h.pend_fd >= 0 do posix.close(h.pend_fd)
		h.pend_fd = -1
		if h.res != nil do resolve_abandon(h.res)
		h.res = nil
		h.reconnect_at_ns = 0
		h.state = .Idle
	}
}

@(private = "file")
start_connect :: proc(f: ^Fleet, h: ^Fleet_Host) {
	h.state = .Connecting
	addr := h.addr
	path := addr
	if has_prefix(addr, "unix:") do path = addr[5:]
	if len(path) > 0 && (path[0] == '/' || path[0] == '.') {
		fd, ok := proto_connect(addr)
		if !ok {
			failed(h)
			return
		}
		established(h, fd)
		return
	}
	host, port := split_host_port(addr)
	// resolved again on every attempt (addresses change); the answer is
	// picked up by fleet_tick
	h.res = resolve_start(host, port)
	if h.res == nil {
		failed(h)
		return
	}
	h.pend_until_ns = mono_ns() + 10_000_000_000
	take_resolve(h)
}

// A finished lookup: connect to its first address.
@(private = "file")
take_resolve :: proc(h: ^Fleet_Host) {
	r := h.res
	if r == nil || sync.atomic_load(&r.state) != RES_DONE do return
	h.res = nil
	h.n_addrs = r.n
	copy(h.addrs[:], r.addrs[:r.n])
	copy(h.lens[:], r.lens[:r.n])
	copy(h.fams[:], r.fams[:r.n])
	posix.free(r)
	h.addr_i = 0
	connect_next(h)
}

// Non-blocking connect to the next address of the lookup; every address
// failed: down (retried with backoff).
connect_next :: proc(h: ^Fleet_Host) {
	for ; h.addr_i < h.n_addrs; h.addr_i += 1 {
		i := h.addr_i
		fd := posix.socket(h.fams[i], .STREAM)
		if fd < 0 do continue
		set_cloexec(fd)
		set_nonblock(fd, true)
		if posix.connect(fd, (^posix.sockaddr)(&h.addrs[i]), h.lens[i]) == .OK {
			set_nonblock(fd, false)
			established(h, fd)
			return
		}
		if posix.errno() != .EINPROGRESS {
			posix.close(fd)
			continue
		}
		h.pend_fd = fd
		h.pend_until_ns = mono_ns() + 3_000_000_000
		return
	}
	failed(h)
}

// The pending connect failed or timed out: the next address, if any.
@(private = "file")
pend_failed :: proc(h: ^Fleet_Host) {
	if h.pend_fd >= 0 do posix.close(h.pend_fd)
	h.pend_fd = -1
	h.addr_i += 1
	connect_next(h)
}

established :: proc(h: ^Fleet_Host, fd: posix.FD) {
	h.conn = new(Conn)
	h.conn.fd = fd
	b := buf_make(context.temp_allocator)
	at := frame_begin(&b, REQ_INFO)
	frame_end(&b, at)
	at = frame_begin(&b, REQ_SUBSCRIBE)
	frame_end(&b, at)
	if !conn_send(h.conn, buf_items(&b)) {
		lost(h)
		return
	}
	h.state = .Live
	h.live_seen = false
	h.prefilled = false
	h.filled = false
	h.backoff_ms = 0
	h.reconnect_at_ns = 0
	h.last_frame_ns = mono_ns()
}

@(private = "file")
schedule :: proc(h: ^Fleet_Host) {
	h.backoff_ms = h.backoff_ms == 0 ? 1000 : min(h.backoff_ms * 2, 10_000)
	h.reconnect_at_ns = mono_ns() + h.backoff_ms * 1_000_000
	h.state = .Down
}

@(private = "file")
failed :: proc(h: ^Fleet_Host) {
	if h.pend_fd >= 0 do posix.close(h.pend_fd)
	h.pend_fd = -1
	if h.res != nil do resolve_abandon(h.res)
	h.res = nil
	schedule(h)
}

@(private = "file")
lost :: proc(h: ^Fleet_Host) {
	drop_conn(h)
	schedule(h)
}

// The pollfds to wait on (connections and pending connects).
fleet_fds :: proc(f: ^Fleet, out: []posix.pollfd) -> int {
	f.fd_n = 0
	if !f.open_ do return 0
	for &h, i in f.hosts {
		if f.fd_n == len(out) do break
		if h.conn != nil {
			out[f.fd_n] = {fd = h.conn.fd, events = {.IN}}
		} else if h.pend_fd >= 0 {
			out[f.fd_n] = {fd = h.pend_fd, events = {.OUT}}
		} else {
			continue
		}
		f.fd_host[f.fd_n] = i
		f.fd_n += 1
	}
	return f.fd_n
}

// Handle poll results for the fleet_fds set; true when something changed.
fleet_handle :: proc(f: ^Fleet, pfds: []posix.pollfd) -> bool {
	changed := false
	for p, k in pfds[:min(len(pfds), f.fd_n)] {
		if p.revents == {} do continue
		h := &f.hosts[f.fd_host[k]]
		changed = true
		if h.pend_fd >= 0 && p.fd == h.pend_fd {
			err: c.int = 0
			elen := posix.socklen_t(size_of(c.int))
			posix.getsockopt(h.pend_fd, posix.SOL_SOCKET, .ERROR, &err, &elen)
			if err != 0 || p.revents & {.ERR, .HUP, .NVAL} != {} {
				pend_failed(h)
				continue
			}
			fd := h.pend_fd
			h.pend_fd = -1
			set_nonblock(fd, false)
			established(h, fd)
			continue
		}
		if h.conn != nil {
			#partial switch conn_fill(h.conn, 0) {
			case .Closed, .Corrupt:
				lost(h)
				continue
			case .None:
				h.last_frame_ns = mono_ns()
				drain(f, h)
			}
		}
	}
	return changed
}

// Timers: slow pending connects, silent connections, due reconnects.
fleet_tick :: proc(f: ^Fleet) -> bool {
	if !f.open_ do return false
	t := mono_ns()
	changed := false
	for &h in f.hosts {
		if h.dup do continue
		if h.res != nil {
			take_resolve(&h)
			if h.res == nil {
				changed = true
			} else if t >= h.pend_until_ns {
				failed(&h) // a lookup that does not finish
				changed = true
			}
		}
		if h.pend_fd >= 0 && t >= h.pend_until_ns {
			pend_failed(&h)
			changed = true
		}
		if h.conn != nil && h.have && supports_procs(&h.info) && sat_sub_u64(t, h.top_req_ns) >= 5_000_000_000 {
			h.top_req_ns = t
			req := [8]u8{4, 0, 0, 0, 'p', 0, 1, 0} // cpu, n = 1
			conn_send(h.conn, req[:])
		}
		if h.conn != nil {
			quiet := max(3 * u64(h.interval_s) * 1_000_000_000, 10_000_000_000)
			if t - min(t, h.last_frame_ns) > quiet {
				lost(&h)
				changed = true
			}
		}
		if h.conn == nil && h.pend_fd < 0 && h.reconnect_at_ns != 0 && t >= h.reconnect_at_ns {
			h.reconnect_at_ns = 0
			start_connect(f, &h)
			changed = true
		}
	}
	return changed
}

// Milliseconds until the next timer (capped at 1000).
fleet_timeout_ms :: proc(f: ^Fleet) -> c.int {
	if !f.open_ do return 1000
	t := mono_ns()
	to: u64 = 1000 * 1_000_000
	for &h in f.hosts {
		if h.reconnect_at_ns != 0 do to = min(to, h.reconnect_at_ns - min(h.reconnect_at_ns, t))
		if h.pend_fd >= 0 do to = min(to, h.pend_until_ns - min(h.pend_until_ns, t))
		// a lookup is checked for its answer every 50 ms
		if h.res != nil do to = min(to, 50_000_000)
	}
	return c.int(to / 1_000_000 + 1)
}

// Headless: wait until every visible host has a live frame (or failed).
fleet_gather :: proc(f: ^Fleet, ms: u64) {
	until := mono_ns() + ms * 1_000_000
	for mono_ns() < until {
		done := true
		resolving := false
		for &h in f.hosts {
			if !h.dup && !(h.live_seen && h.filled) && h.state != .Down do done = false
			if h.res != nil {
				take_resolve(&h)
				resolving = resolving || h.res != nil
			}
		}
		if done do break
		pfds: [FLEET_MAX_HOSTS]posix.pollfd
		n := fleet_fds(f, pfds[:])
		if n == 0 && !resolving do break
		posix.poll(n > 0 ? &pfds[0] : nil, posix.nfds_t(n), resolving ? 20 : 100)
		fleet_handle(f, pfds[:n])
		// only pending-connect timeouts here: no reconnects in a dump
		t := mono_ns()
		for &h in f.hosts do if h.pend_fd >= 0 && t >= h.pend_until_ns do pend_failed(&h)
	}
}

// ---------------------------------------------------------------- frames

@(private = "file")
drain :: proc(f: ^Fleet, h: ^Fleet_Host) {
	for h.conn != nil {
		fr, have, err := conn_poll(h.conn)
		if err != .None || !have do break
		switch fr.ty {
		case RESP_DIRECTORY:
			on_directory(h, fr.payload)
			if !h.prefilled do prefill(h)
		case RESP_LIVE:
			on_live(h, fr.payload)
		case RESP_RESULT:
			on_result(h, fr.payload)
		case RESP_PROCS:
			on_top(h, fr.payload)
		case RESP_INFO:
			tinfo_set(&h.info, string(fr.payload))
			if iv, ok := tinfo_num(&h.info, "interval").?; ok do h.interval_s = u32(max(1, clamp_usize(iv, 3600)))
			mark_dups(f)
		}
	}
}

on_top :: proc(h: ^Fleet_Host, payload: []u8) {
	hdr: Procs_Header
	rows: [1]Proc_Row
	if procs_parse(string(payload), &hdr, rows[:]) == 0 {
		h.top_len = 0
		return
	}
	n := len(ucut(rows[0].name, len(h.top_name)))
	n = min(n, len(h.top_name))
	// ucut counts characters: keep whole characters within the bytes
	for n > 0 && n < len(rows[0].name) && rows[0].name[n] & 0xC0 == 0x80 do n -= 1
	copy(h.top_name[:], rows[0].name[:n])
	h.top_len = n
	h.top_cpu = rows[0].cpu
}

// Ask for the last few minutes so the histories start full.
@(private = "file")
prefill :: proc(h: ^Fleet_Host) {
	h.prefilled = true
	if h.conn == nil do return
	names := make([dynamic]string, 0, 24, context.temp_allocator)
	append(&names, ..prefill_names[:])
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ng := gpus_of(&h.info, gd[:])
	for g in gd[:ng] {
		if len(names) + 2 > 24 do break
		append(&names, tprintf("%s.u", g.prefix), tprintf("%s.pw", g.prefix))
	}
	step := h.interval_s
	end := now()
	b := buf_make(context.temp_allocator)
	encode_query(&b, end - i64(PREFILL_SAMPLES) * i64(step), end, step, names[:])
	conn_send(h.conn, buf_items(&b))
}

@(private = "file")
ram_pct :: proc(look: Look) -> Maybe(f64) {
	u, ok := look_get(look, "mem.used").?
	if !ok do return nil
	t, ok2 := look_get(look, "mem.total").?
	if !ok2 || !(t > 0) do return nil
	return 100 * u / t
}

@(private = "file")
on_result :: proc(h: ^Fleet_Host, payload: []u8) {
	r, ok := decode_result(context.temp_allocator, payload)
	if !ok do return
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ng := gpus_of(&h.info, gd[:])
	hist_clear(&h.h_cpu)
	hist_clear(&h.h_ram)
	hist_clear(&h.h_watts)
	for &g in h.h_gpu do hist_clear(&g)
	for i in 0 ..< int(r.nb) {
		lk := Look{f = &r, i = i}
		hist_push(&h.h_cpu, look_get(lk, "cpu"))
		for gi in 0 ..< MAX_GPU_ROWS do hist_push(&h.h_gpu[gi], gi < ng ? look_get(lk, tprintf("%s.u", gd[gi].prefix)) : nil)
		hist_push(&h.h_ram, ram_pct(lk))
		hist_push(&h.h_watts, power_of(&h.info, lk).total)
	}
	// the newest live value, so the rings end where the meters are
	if h.have do push_hist(h)
	h.filled = true
}

// Hide every host that reports the same name as an earlier, visible one.
// Run over all hosts after each info frame, so the earlier entry wins
// whichever host answers first.
mark_dups :: proc(f: ^Fleet) {
	outer: for &h, i in f.hosts {
		if h.dup do continue
		name, ok := tinfo_get(&h.info, "host")
		if !ok do continue
		for &o in f.hosts[:i] {
			if o.dup do continue
			on, ok2 := tinfo_get(&o.info, "host")
			if !ok2 do continue
			if on == name {
				// hidden for good: drop its connection, and a reconnect in
				// progress (its info is kept from the last connection)
				h.dup = true
				drop_conn(&h)
				if h.pend_fd >= 0 do posix.close(h.pend_fd)
				h.pend_fd = -1
				if h.res != nil do resolve_abandon(h.res)
				h.res = nil
				h.reconnect_at_ns = 0
				h.state = .Idle
				continue outer
			}
		}
	}
}

@(private = "file")
on_directory :: proc(h: ^Fleet_Host, p: []u8) {
	r := Reader{data = p}
	if _, ok := rd_u32(&r); !ok do return
	n, ok := rd_u16(&r)
	if !ok do return
	dir_reset(h.dir, int(n))
	for i in 0 ..< int(n) {
		name, ok1 := rd_str16(&r)
		scale, ok2 := rd_u32(&r)
		if !ok1 || !ok2 do return
		dir_set(h.dir, i, name, scale)
	}
}

@(private = "file")
on_live :: proc(h: ^Fleet_Host, p: []u8) {
	r := Reader{data = p}
	t, ok := rd_i64(&r)
	if !ok do return
	n, ok2 := rd_u16(&r)
	if !ok2 do return
	for i in 0 ..< int(n) {
		v, ok3 := rd_i32(&r)
		if !ok3 do return
		if i < len(h.dir.vals) do h.dir.vals[i] = v == NONE ? MISSING : i64(v)
	}
	h.last_t = t
	h.have = true
	h.live_seen = true
	push_hist(h)
}

// Append the current values to the host's history rings.
@(private = "file")
push_hist :: proc(h: ^Fleet_Host) {
	d := h.dir
	hist_push(&h.h_cpu, dir_get(d, "cpu"))
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ng := gpus_of(&h.info, gd[:])
	for i in 0 ..< MAX_GPU_ROWS do hist_push(&h.h_gpu[i], i < ng ? dir_get(d, tprintf("%s.u", gd[i].prefix)) : nil)
	hist_push(&h.h_ram, ram_pct(Look{d = d}))
	hist_push(&h.h_watts, power_of(&h.info, Look{d = d}).total)
}

// ---------------------------------------------------------------- drawing

@(private = "file")
T :: proc() -> ^Bt_Theme {return &bt_cur}
@(private = "file")
st :: proc(k: Ink) -> Style {return Style{fg = k}}
@(private = "file")
title_st :: proc() -> Style {return Style{fg = T().title, bold = true}}
@(private = "file")
hi_st :: proc() -> Style {return Style{fg = T().hi_fg, bold = true}}
@(private = "file")
gtext :: proc() -> Style {return st(T().graph_text)}
@(private = "file")
warn_st :: proc() -> Style {return st(T().available.e)}

@(private = "file")
reg_text_r2 :: proc(g: Reg, end, y: int, str: string, sty: Style) {
	n := ulen(str)
	if n == 0 || n > end do return
	reg_text(g, end - n, y, str, sty)
}

@(private = "file")
frame :: proc(s: ^Screen, r: Rect, col: Ink) {
	g := Reg{s, r}
	if r.w < 2 || r.h < 2 do return
	b := st(col)
	rd := bt_opts.rounded
	reg_put(g, 0, 0, rd ? 0x256D : 0x250C, b)
	reg_put(g, r.w - 1, 0, rd ? 0x256E : 0x2510, b)
	reg_put(g, 0, r.h - 1, rd ? 0x2570 : 0x2514, b)
	reg_put(g, r.w - 1, r.h - 1, rd ? 0x256F : 0x2518, b)
	for x in 1 ..< r.w - 1 {
		reg_put(g, x, 0, 0x2500, b)
		reg_put(g, x, r.h - 1, 0x2500, b)
	}
	for y in 1 ..< r.h - 1 {
		reg_put(g, 0, y, 0x2502, b)
		reg_put(g, r.w - 1, y, 0x2502, b)
	}
}

@(private = "file")
tag_width :: proc(segs: []Seg) -> int {
	n := 2
	for sg in segs do n += ulen(sg.t)
	return n
}

// "┐text┌" in row y of r at column x (bottom corners below row 0).
@(private = "file")
tag :: proc(s: ^Screen, r: Rect, x, y: int, col: Ink, segs: []Seg) -> int {
	w := tag_width(segs)
	if x < 1 || x + w + 1 > r.w || w == 2 do return 0
	g := Reg{s, r}
	bottom := y > 0
	reg_put(g, x, y, bottom ? 0x2518 : 0x2510, st(col))
	cx := x + 1
	for sg in segs do cx += reg_text(g, cx, y, sg.t, sg.st)
	reg_put(g, cx, y, bottom ? 0x2514 : 0x250C, st(col))
	return w
}

@(private = "file")
tag_r :: proc(s: ^Screen, r: Rect, end, y: int, col: Ink, segs: []Seg) -> int {
	w := tag_width(segs)
	if end < w + 1 do return 0
	return tag(s, r, end - w, y, col, segs)
}

@(private = "file")
box_ink :: proc(i: int) -> Ink {
	t := T()
	switch i % 4 {
	case 0:
		return t.cpu_box
	case 1:
		return t.mem_box
	case 2:
		return t.net_box
	}
	return t.proc_box
}

@(private = "file")
superscript := [9]string{"¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"}

// Smallest card that shows CPU, RAM and the info line (border included):
// below it the view scrolls instead of squeezing the cards.
CARD_MIN :: 5

// Cards in a grid: cols per row, rows rows in all, vis of them on screen
// from row first; avail rows for the cards (the rest is the footer).
// Scrolls when every row does not fit at CARD_MIN.
Grid :: struct {
	cols, rows, vis, first, avail: int,
	footer:                        bool,
}

grid_scrolls :: proc(g: Grid) -> bool {return g.vis < g.rows}
grid_max_first :: proc(g: Grid) -> int {return g.rows - g.vis}
// Height of visible row ri (rows share the space, the first ones get the
// remainder).
grid_row_h :: proc(g: Grid, ri: int) -> int {
	if g.vis == 0 do return 0
	return g.avail / g.vis + (ri < g.avail % g.vis ? 1 : 0)
}
// Hosts above and below the visible rows.
grid_above :: proc(g: Grid) -> int {return g.first * g.cols}
grid_below :: proc(g: Grid, n: int) -> int {return max(n - (g.first + g.vis) * g.cols, 0)}

grid_for :: proc(w, h, n, scroll: int) -> Grid {
	// columns: in a short pane (under 24 rows) the hosts sit side by side, as
	// many as get 32 columns each, like the host view's strip; otherwise two
	// on wide screens, or when one column would leave boxes shorter than
	// their content
	g := Grid{footer = h >= 12}
	g.avail = g.footer ? h - 1 : h
	if n == 0 do g.cols = 1
	else if h < 24 do g.cols = clamp(w / 32, 1, n)
	else if n >= 2 && (w >= 160 || (w >= 100 && g.avail / n < 6)) do g.cols = 2
	else do g.cols = 1
	g.rows = (n + g.cols - 1) / g.cols
	g.vis = g.rows
	if g.rows > 0 && g.avail / g.rows < CARD_MIN {
		// a short pane that scrolls gets a footer row for the "more" counts
		if !g.footer && h >= 4 {
			g.footer = true
			g.avail = h - 1
		}
		g.vis = clamp(g.avail / CARD_MIN, 1, g.rows)
	}
	g.first = min(scroll, g.rows - g.vis)
	return g
}

// The whole fleet view: boxes in a grid, then the footer (or status).
// Clickable things (cards, the footer's keys and "more" counts) go to hits.
fleet_draw :: proc(f: ^Fleet, s: ^Screen, status: string, hits: ^Hits) {
	vis: [FLEET_MAX_HOSTS]^Fleet_Host
	nv := 0
	for &h in f.hosts {
		if h.dup do continue
		vis[nv] = &h
		nv += 1
	}
	g := grid_for(s.w, s.h, nv, f.scroll)
	f.grid = g
	f.scroll = g.first
	y := 0
	for vi in 0 ..< g.vis {
		ri := g.first + vi
		bh := grid_row_h(g, vi)
		first := ri * g.cols
		in_row := min(g.cols, nv - first)
		x := 0
		for ci in 0 ..< in_row {
			bw := s.w / in_row + (ci < s.w % in_row ? 1 : 0)
			h := vis[first + ci]
			host_box(s, Rect{x, y, bw, bh}, h, first + ci)
			if hits != nil do hits_add(hits, x, y, bw, bh, {.Host, h.idx})
			x += bw
		}
		y += bh
	}
	if g.footer {
		fy := s.h - 1
		up := grid_above(g)
		down := grid_below(g, nv)
		// only while there is something to scroll to; kept in view (the
		// other hints, or a status message, give way to them)
		more := [2]Hint{{t = up > 0 ? tprintf("▲ %d more", up) : "", act = {.Nav, int(Nav.Page_Up)}}, {t = down > 0 ? tprintf("▼ %d more", down) : "", act = {.Nav, int(Nav.Page_Down)}}}
		if len(status) > 0 {
			segs := [3]Hint{{t = status, st = st(T().available.e)}, more[0], more[1]}
			hint_line(s, fy, s.w, segs[:], 1, hits)
		} else {
			segs := [7]Hint {
				{t = "q quits"},
				{t = "f host view", act = {.Key, 'f'}},
				{t = tprintf("1-%d open a host", max(min(len(f.hosts), 9), 1))},
				{t = tprintf("%d hosts", nv)},
				// past the fleet's FLEET_MAX_HOSTS: counted, never shown
				{t = f.extra > 0 ? tprintf("+%d not shown", f.extra) : ""},
				more[0],
				more[1],
			}
			hint_line(s, fy, s.w, segs[:], len(segs) - 2, hits)
		}
	}
	bt_paint_theme(s)
}

fleet_state_label :: proc(h: ^Fleet_Host) -> (string, bool) {return state_label(h)}

@(private = "file")
state_label :: proc(h: ^Fleet_Host) -> (string, bool) {
	t := mono_ns()
	switch h.state {
	case .Live:
		if !h.have do return "loading…", false
		if !h.live_seen do return "reconnected · waiting…", true
		age := (t - min(t, h.last_frame_ns)) / 1_000_000_000
		if age > 2 * u64(h.interval_s) do return tprintf("%ds ago", age), true
		return "live", false
	case .Connecting:
		return "connecting…", false
	case .Idle:
		return h.have ? "paused" : "", false
	case .Down:
		secs := max(1, (h.reconnect_at_ns - min(h.reconnect_at_ns, t) + 1_000_000_000 - 1) / 1_000_000_000)
		return h.have ? tprintf("lost · retrying in %ds", secs) : tprintf("unreachable, retrying in %ds", secs), true
	}
	return "", false
}

@(private = "file")
host_box :: proc(s: ^Screen, r: Rect, h: ^Fleet_Host, i: int) {
	if r.w < 4 || r.h < 2 do return
	col := box_ink(i)
	frame(s, r, col)
	num := h.idx < len(superscript) ? superscript[h.idx] : ""
	name := label(h)
	x := 2
	x += tag(s, r, x, 0, col, {{num, hi_st()}, {ucut(name, r.w - 6), title_st()}})
	sl, warn := state_label(h)
	end := r.w - 1
	if h.have {
		if w, ok := power_of(&h.info, Look{d = h.dir}).total.?; ok {
			t := tprintf("↯%s", watts_str(w))
			if end > x + ulen(t) + 4 do end = max(end - tag_r(s, r, end, 0, col, {{t, st(T().available.e)}}), 0)
		}
		// battery, as the host view shows it: BAT▼ 82% with a short meter
		if bp, ok := dir_get(h.dir, "batt").?; ok {
			charging := or0(dir_get(h.dir, "ac")) > 0
			sym := bp >= 99.5 && charging ? "■" : charging ? "▲" : "▼"
			bt := tprintf("BAT%s %s%%", sym, ff(bp, 0))
			bst := bp < 20 && !charging ? warn_st() : title_st()
			mw := 8
			if end > x + ulen(bt) + mw + 3 + 12 {
				w := ulen(bt) + 1 + mw + 2
				bx := end - w
				tag(s, r, bx, 0, col, {{bt, bst}})
				mx := bx + 1 + ulen(bt)
				// the meter sits inside the tag, before its closing corner
				scr_put(s, r.x + mx, r.y, ' ', {})
				graph_meter(s, r.x + mx + 1, r.y, mw, bp, Meter_Opts{grad = T().cpu, empty = T().meter_bg, reverse = true})
				scr_put(s, r.x + mx + 1 + mw, r.y, 0x250C, st(col))
				end = bx
			} else if end > x + ulen(bt) + 4 + 12 {
				end = max(end - tag_r(s, r, end, 0, col, {{bt, bst}}), 0)
			}
		}
	}
	if len(sl) > 0 && end > x + ulen(sl) + 3 do tag_r(s, r, end, 0, col, {{sl, warn ? warn_st() : gtext()}})
	// bottom border: CPU model
	if model, ok := tinfo_get(&h.info, "cpu"); ok && r.h > 2 && tui_privacy < 2 {
		mc := ucut(model, r.w - 8)
		if ulen(mc) > 4 do tag(s, r, 2, r.h - 1, col, {{mc, gtext()}})
	}
	in_ := reg_sub(Reg{s, r}, 1, 1, r.w - 2, r.h - 2)
	if in_.r.w == 0 || in_.r.h == 0 do return
	if !h.have {
		msg := len(sl) > 0 ? sl : "waiting…"
		m := ucut(msg, in_.r.w)
		reg_text(in_, max(in_.r.w - ulen(m), 0) / 2, in_.r.h / 2, m, warn ? warn_st() : gtext())
		return
	}
	body(in_, h)
}

@(private = "file")
body :: proc(in_: Reg, h: ^Fleet_Host) {
	d := h.dir
	gd: [TUI_MAX_GPUS]Gpu_Desc
	ng_all := gpus_of(&h.info, gd[:])
	H := in_.r.h
	// rows by priority: CPU, RAM, info, first GPU, more GPUs
	has_ram := dir_has(d, "mem.total")
	want_gpu := min(ng_all, MAX_GPU_ROWS)
	left := max(H - 1, 0) // cpu
	ram_on := has_ram && left > 0
	if ram_on do left -= 1
	info_on := left > 0
	if info_on do left -= 1
	want_gpu = min(want_gpu, left)
	left -= want_gpu
	y := 0
	// spare rows: CPU history above the meters, GPU mirrored below it
	if left >= 2 {
		gh := left
		w := in_.r.w
		mirror := want_gpu > 0 && gh >= 4
		up_h := mirror ? gh - gh / 2 : gh
		reg_graph(in_, 0, 0, w, up_h, gsrc_hist(&h.h_cpu), graph_opts(grad = T().cpu))
		if mirror do reg_graph(in_, 0, up_h, w, gh - up_h, gsrc_hist(&h.h_gpu[0]), graph_opts(grad = T().cpu, dir = .Down))
		reg_text(in_, 0, 0, "cpu", gtext())
		if mirror do reg_text(in_, 0, gh - 1, "gpu", gtext())
		y = gh
	}
	{
		right := ""
		if t, ok := dir_get(d, "t.cpu").?; ok do right = tprintf("%s°C", ff(t, 0))
		meter_row(reg_sub(in_, 0, y, in_.r.w, 1), "CPU", dir_get(d, "cpu"), &h.h_cpu, right, T().cpu)
		y += 1
	}
	for gi in 0 ..< want_gpu {
		g := gd[gi]
		pre := g.prefix
		used := dir_get(d, tprintf("%s.%s", pre, g.kind == .Amd ? "vram" : "mem"))
		total := dir_get(d, tprintf("%s.%s", pre, g.kind == .Amd ? "vramt" : "memt"))
		right := ""
		if u, ok := used.?; ok {
			if t, ok2 := total.?; ok2 && t > 0 do right = tprintf("%s/%s", human(u * 1048576, ""), human(t * 1048576, ""))
		}
		lb := ng_all > 1 ? tprintf("GPU%d", gi) : "GPU"
		meter_row(reg_sub(in_, 0, y, in_.r.w, 1), lb, dir_get(d, tprintf("%s.u", pre)), &h.h_gpu[gi], right, T().cpu)
		y += 1
	}
	if ram_on {
		ram_row(reg_sub(in_, 0, y, in_.r.w, 1), d)
		y += 1
	}
	if info_on do info_row(reg_sub(in_, 0, y, in_.r.w, 1), h)
}

// "LBL ■■■■■■ 42% ⣀⣤⣶ right" (right text dropped first when narrow).
@(private = "file")
meter_row :: proc(g: Reg, lbl: string, pct: Maybe(f64), hist: ^Hist, right_in: string, grad: Grad) {
	w := g.r.w
	lw := max(ulen(lbl), 3) + 1
	pt := "n/a"
	if p, ok := pct.?; ok do pt = tprintf("%s%%", ff(p, 0))
	if w < lw + 5 {
		reg_text(g, 0, 0, lbl, ST_BOLD)
		reg_text_r2(g, w, 0, pt, bt_pct_style(pct))
		return
	}
	right := right_in
	if w < lw + 5 + 4 + ulen(right) + 1 do right = ""
	rw := len(right) > 0 ? ulen(right) + 1 : 0
	room := w - lw - 5 - rw
	spark := room >= 24 ? room / 3 : 0
	mw := max(room - (spark > 0 ? spark + 1 : 0), 0)
	reg_text(g, 0, 0, lbl, ST_BOLD)
	if mw > 0 {
		if lw + mw > g.r.w || g.r.h == 0 {
			g.s.clipped += 1
		} else {
			graph_meter(g.s, g.r.x + lw, g.r.y, mw, pct, Meter_Opts{grad = grad, empty = T().meter_bg})
		}
	}
	reg_text_r2(g, lw + mw + 5, 0, pt, bt_pct_style(pct))
	if spark > 0 do reg_graph(g, lw + mw + 6, 0, spark, 1, gsrc_hist(hist), graph_opts(top = 100, color = .Value, grad = grad, baseline = T().inactive_fg))
	if len(right) > 0 do reg_text_r2(g, w, 0, right, {})
}

// RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked.
@(private = "file")
ram_row :: proc(g: Reg, d: ^Tui_Dir) {
	total, ok := dir_get(d, "mem.total").?
	if !ok do return
	comp_name := dir_has(d, "mem.comp") ? "mem.comp" : dir_has(d, "zram.mem") ? "zram.mem" : ""
	v := [4]f64{or0(dir_get(d, "mem.app")), or0(dir_get(d, "mem.wired")), len(comp_name) > 0 ? or0(dir_get(d, comp_name)) : 0, 0}
	// hosts without the split: everything used is "app"
	if v[0] == 0 && v[1] == 0 do v[0] = or0(dir_get(d, "mem.used"))
	free := or0(dir_get(d, "mem.free"))
	rest := max(0, total - v[0] - v[1] - v[2] - free)
	v[3] = min(dir_get(d, "mem.cache").? or_else rest, rest)
	used := v[0] + v[1] + v[2]
	pct := 100 * used / max(total, 1)
	w := g.r.w
	right := tprintf("%s/%s", human(used * 1048576, ""), human(total * 1048576, ""))
	if w < 4 + 5 + 4 + ulen(right) + 1 do right = ""
	rw := len(right) > 0 ? ulen(right) + 1 : 0
	reg_text(g, 0, 0, "RAM", ST_BOLD)
	bw := max(w - (4 + 5 + rw), 0)
	inks := mem_inks()
	if bw > 0 {
		acc: f64 = 0
		drawn := 0
		for k in 0 ..< 4 {
			acc += v[k]
			upto := int(roundf(clamp(acc / total, 0, 1) * f64(bw)))
			for ; drawn < upto; drawn += 1 do reg_put(g, 4 + drawn, 0, 0x25A0, Style{fg = inks[k]})
		}
		for ; drawn < bw; drawn += 1 do reg_put(g, 4 + drawn, 0, 0x25A0, Style{fg = T().meter_bg})
	}
	if w >= 4 + bw + 5 do reg_text_r2(g, 4 + bw + 5, 0, tprintf("%s%%", ff(pct, 0)), bt_pct_style(pct))
	if len(right) > 0 do reg_text_r2(g, w, 0, right, {})
}

// "▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8"; parts that do not
// fit are left out.
@(private = "file")
info_row :: proc(g: Reg, h: ^Fleet_Host) {
	d := h.dir
	parts: [5]string
	np := 0
	rx, tx: f64
	any_net := false
	disk, tmax: Maybe(f64)
	for name in d.names {
		if has_prefix(name, "n.") {
			is_rx := has_suffix(name, ".rx")
			if (!is_rx && !has_suffix(name, ".tx")) || len(name) < 5 do continue
			kind := tinfo_or(&h.info, tprintf("if.%s", name[2:len(name) - 3]), "")
			if kind != "ether" && kind != "wifi" do continue
			v, ok := dir_get(d, name).?
			if !ok do continue
			any_net = true
			if is_rx do rx += v * 1024
			else do tx += v * 1024
		} else if has_prefix(name, "d.") && has_suffix(name, ".u") {
			if u, ok := dir_get(d, name).?; ok do disk = max(or0(disk), u)
		} else if has_prefix(name, "t.") || (len(name) > 3 && name[1] >= '0' && name[1] <= '9' && has_suffix(name, ".t")) {
			if t, ok := dir_get(d, name).?; ok && t > 0 && t < 150 do tmax = max(or0(tmax), t)
		}
	}
	if any_net {
		parts[np] = tprintf("▼%s ▲%s", human(rx, "/s"), human(tx, "/s"))
		np += 1
	}
	if u, ok := disk.?; ok {
		parts[np] = tprintf("disk %s%%", ff(u, 0))
		np += 1
	}
	if t, ok := tmax.?; ok {
		parts[np] = tprintf("max %s°C", ff(t, 0))
		np += 1
	}
	if l, ok := dir_get(d, "load1").?; ok {
		parts[np] = tprintf("load %s", ff(l, 1))
		np += 1
	}
	// the busiest process (its name hidden at privacy 2)
	if cpu, ok := h.top_cpu.?; ok && h.top_len > 0 {
		parts[np] = tui_privacy >= 2 ? tprintf("top %s%%", ff(cpu, 0)) : tprintf("top %s %s%%", string(h.top_name[:h.top_len]), ff(cpu, 0))
		np += 1
	}
	x := 0
	for t, i in parts[:np] {
		sep := i > 0 ? 3 : 0
		if x + sep + ulen(t) > g.r.w do continue
		if i > 0 && x > 0 do x += reg_text(g, x, 0, " · ", gtext())
		x += reg_text(g, x, 0, t, {})
	}
}

_ :: math
_ :: strings

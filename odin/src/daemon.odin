// `vitals daemon`: sample every interval, append to the store, serve the
// read-only API on a Unix socket and optional TCP listeners.
package vitals

import "base:intrinsics"
import "core:c"
import "core:strings"
import "core:sys/posix"

@(private = "file")
stop_flag: bool

@(private = "file")
on_signal :: proc "c" (_: posix.Signal) {
	intrinsics.atomic_store(&stop_flag, true)
}

install_signals :: proc() {
	act: posix.sigaction_t
	act.sa_handler = on_signal
	posix.sigaction(.SIGTERM, &act, nil)
	posix.sigaction(.SIGINT, &act, nil)
	posix.signal(.SIGPIPE, auto_cast posix.SIG_IGN)
}

stopping :: proc() -> bool {
	return intrinsics.atomic_load(&stop_flag)
}

Client :: struct {
	fd:         posix.FD,
	input:      [dynamic]u8,
	out:        Buf,
	subscribed: bool,
	dir_gen:    u32,
	tcp:        bool,
	dead:       bool,
}

MAX_CLIENTS :: 64
MAX_OUT :: 8 << 20

Server :: struct {
	listeners:     [dynamic]posix.FD,
	tcp_listeners: [dynamic]bool,
	clients:       [dynamic]^Client,
	socket_path:   string,
}

Listen_Error :: enum {
	None,
	Already_Running,
	Name_Too_Long,
	Socket,
	Bind,
	Listen,
	Resolve,
}

server_listen_unix :: proc(s: ^Server, path: string) -> Listen_Error {
	// A stale socket from a crashed daemon: remove it if nobody answers.
	if fd, ok := proto_connect(path); ok {
		posix.close(fd)
		return .Already_Running
	}
	unlink(path)
	if slash := strings.last_index_byte(path, '/'); slash > 0 do mkdirp(path[:slash])
	sa, ok := unix_addr(path)
	if !ok do return .Name_Too_Long
	fd := posix.socket(.UNIX, .STREAM)
	if fd < 0 do return .Socket
	if posix.bind(fd, cast(^posix.sockaddr)&sa, posix.socklen_t(size_of(sa))) != .OK {
		posix.close(fd)
		return .Bind
	}
	posix.chmod(cz(path), {.IRUSR, .IWUSR})
	if posix.listen(fd, 16) != .OK {
		posix.close(fd)
		return .Listen
	}
	add_listener(s, fd, false)
	s.socket_path = path
	return .None
}

server_listen_tcp :: proc(s: ^Server, addr: string) -> Listen_Error {
	host, port := split_host_port(addr)
	hints: posix.addrinfo
	hints.ai_socktype = .STREAM
	hints.ai_flags = {.PASSIVE, .NUMERICHOST}
	res: ^posix.addrinfo
	if posix.getaddrinfo(cz(host), cz(port), &hints, &res) != nil do return .Resolve
	defer posix.freeaddrinfo(res)
	ai := res
	fd := posix.socket(ai.ai_family, .STREAM)
	if fd < 0 do return .Socket
	one: c.int = 1
	posix.setsockopt(fd, posix.SOL_SOCKET, .REUSEADDR, &one, size_of(c.int))
	if posix.bind(fd, ai.ai_addr, ai.ai_addrlen) != .OK {
		posix.close(fd)
		return .Bind
	}
	if posix.listen(fd, 16) != .OK {
		posix.close(fd)
		return .Listen
	}
	add_listener(s, fd, true)
	return .None
}

@(private = "file")
add_listener :: proc(s: ^Server, fd: posix.FD, tcp: bool) {
	set_cloexec(fd)
	set_nonblock(fd)
	append(&s.listeners, fd)
	append(&s.tcp_listeners, tcp)
}

server_destroy :: proc(s: ^Server) {
	for fd in s.listeners do posix.close(fd)
	for cl in s.clients do free_client(cl)
	delete(s.listeners)
	delete(s.tcp_listeners)
	delete(s.clients)
	if len(s.socket_path) > 0 do unlink(s.socket_path)
}

@(private = "file")
free_client :: proc(cl: ^Client) {
	posix.close(cl.fd)
	delete(cl.input)
	buf_destroy(&cl.out)
	free(cl)
}

@(private = "file")
server_accept :: proc(s: ^Server, lfd: posix.FD, tcp: bool) {
	for {
		fd := posix.accept(lfd, nil, nil)
		if fd < 0 do return
		if len(s.clients) >= MAX_CLIENTS {
			posix.close(fd)
			continue
		}
		set_cloexec(fd)
		set_nonblock(fd)
		cl := new(Client)
		cl^ = Client{fd = fd, out = buf_make(), tcp = tcp, dir_gen = max(u32)}
		append(&s.clients, cl)
	}
}

@(private = "file")
flush_client :: proc(cl: ^Client) {
	for buf_len(&cl.out) > 0 {
		pending := buf_len(&cl.out)
		n := posix.write(cl.fd, raw_data(cl.out.list), c.size_t(pending))
		if n < 0 {
			e := posix.errno()
			if e == .EAGAIN || e == .EWOULDBLOCK || e == .EINTR do break
			cl.dead = true
			return
		}
		k := int(n)
		rest := buf_len(&cl.out) - k
		copy(cl.out.list[0:rest], cl.out.list[k:])
		resize(&cl.out.list, rest)
	}
	if buf_len(&cl.out) > MAX_OUT do cl.dead = true
}

@(private = "file")
server_reap :: proc(s: ^Server) {
	i := 0
	for i < len(s.clients) {
		cl := s.clients[i]
		if cl.dead {
			unordered_remove(&s.clients, i)
			free_client(cl)
		} else {
			i += 1
		}
	}
}

Daemon :: struct {
	cfg:                ^Config,
	reg:                Registry,
	db:                 Db,
	col:                Collector,
	sample:             Sample,
	server:             Server,
	info:               Buf,
	jobs:               Maybe(^Tracker),
	plug:               Maybe(^Plug),
	host_buf:           [256]u8,
	host:               string,
	lock_fd:            posix.FD,
	last_info_ns:       u64,
	ticks:              u64,
	sample_ns_total:    u64,
	pending_listen:     [dynamic]string,
	last_listen_try_ns: u64,
}

Daemon_Error :: enum {
	None,
	Already_Running,
	Io,
	Collector,
}

daemon_init :: proc(d: ^Daemon, cfg: ^Config) -> Daemon_Error {
	d.cfg = cfg
	d.lock_fd = -1
	d.info = buf_make()
	d.host = hostname(d.host_buf[:])
	if mkdirp(cfg.data_dir) != .None do return .Io
	fd, err := open_flags(tprintf("%s/lock", cfg.data_dir), {.RDWR, .CREAT}, {.IRUSR, .IWUSR})
	if err != .None do return .Io
	d.lock_fd = fd
	LOCK_EX :: 2
	LOCK_NB :: 4
	if c_flock(c.int(fd), LOCK_EX | LOCK_NB) != 0 do return .Already_Running
	db, derr := db_init(cfg.data_dir, cfg.tiers, &d.reg)
	if derr != .None do return .Io
	d.db = db
	d.db.sync_every_ns = u64(cfg.fsync_seconds) * 1_000_000_000
	if !collector_init(&d.col, &d.reg) do return .Collector
	if len(cfg.plug.url) > 0 {
		p := new(Plug)
		if plug_init(p, cfg.plug, &d.reg) do d.plug = p
		else do free(p)
	}
	when IS_LINUX {
		if cfg.jobs {
			t := new(Tracker)
			if tracker_init(t, cfg, &d.col) do d.jobs = t
			else do free(t)
		}
	}
	return .None
}

daemon_destroy :: proc(d: ^Daemon) {
	db_close(&d.db)
	if t, ok := d.jobs.?; ok {
		tracker_destroy(t)
		free(t)
	}
	if p, ok := d.plug.?; ok {
		plug_destroy(p)
		free(p)
	}
	server_destroy(&d.server)
	collector_destroy(&d.col)
	db_destroy(&d.db)
	reg_destroy(&d.reg)
	sample_destroy(&d.sample)
	buf_destroy(&d.info)
	delete(d.pending_listen)
	if d.lock_fd >= 0 do posix.close(d.lock_fd)
}

@(private = "file")
build_info :: proc(d: ^Daemon) {
	buf_clear(&d.info)
	buf_string(&d.info, tprintf("host=%s\nversion=%s\nproto=%d\ninterval=%d\nsource=daemon\n", d.host, VERSION, PROTO_VERSION, d.cfg.interval))
	collector_info(&d.col, &d.info)
	if p, ok := d.cfg.price_per_kwh.?; ok do buf_string(&d.info, tprintf("price_per_kwh=%s\ncurrency=%s\n", fmt_float(p, -1), d.cfg.currency))
	buf_string(&d.info, tprintf("baseline_watts=%s\npsu_efficiency=%s\n", fmt_float(d.cfg.baseline_watts, -1), fmt_float(d.cfg.psu_efficiency, -1)))
	if d.jobs != nil do buf_string(&d.info, "jobs=1\n")
}

daemon_run :: proc(d: ^Daemon) -> Daemon_Error {
	now_s := now()
	if e := db_recover(&d.db, now_s); e != .None {
		eprintf("vitals: WAL recovery failed: %v\n", e)
		return .Io
	}
	if e := server_listen_unix(&d.server, d.cfg.socket); e != .None {
		eprintf("vitals: cannot listen on %s: %v\n", d.cfg.socket, e)
		if e == .Already_Running do return .Already_Running
	}
	for addr in d.cfg.listen {
		if e := server_listen_tcp(&d.server, addr); e != .None {
			eprintf("vitals: cannot listen on %s: %v; retrying every 30 s\n", addr, e)
			append(&d.pending_listen, addr)
		}
	}
	d.last_listen_try_ns = mono_ns()
	// prime rate counters
	sample_reset(&d.sample, reg_count(&d.reg), now_s)
	collector_sample(&d.col, &d.sample)
	build_info(d)
	d.last_info_ns = mono_ns()
	iv := i64(d.cfg.interval) * 1_000_000_000
	next_ns := div_floor(now_ns(), iv) * iv + iv
	pfds: [dynamic]posix.pollfd
	defer delete(pfds)
	for !stopping() {
		free_all(context.temp_allocator)
		wait_ns := next_ns - now_ns()
		if wait_ns <= 0 {
			t := div_floor(next_ns, 1_000_000_000)
			daemon_tick(d, t)
			next_ns += iv
			behind := now_ns() - next_ns
			if behind > 0 do next_ns += div_floor(behind, iv) * iv + iv
			continue
		}
		clear(&pfds)
		for fd in d.server.listeners do append(&pfds, posix.pollfd{fd = fd, events = {.IN}})
		for cl in d.server.clients {
			ev: posix.Poll_Event = {.IN}
			if buf_len(&cl.out) > 0 do ev += {.OUT}
			append(&pfds, posix.pollfd{fd = cl.fd, events = ev})
		}
		ms := c.int(min(wait_ns / 1_000_000 + 1, 1000))
		n := posix.poll(raw_data(pfds), posix.nfds_t(len(pfds)), ms)
		if n <= 0 do continue
		nl := len(d.server.listeners)
		for p, i in pfds[:nl] {
			if .IN in p.revents do server_accept(&d.server, p.fd, d.server.tcp_listeners[i])
		}
		// clients accepted above are not in pfds; index only the polled ones
		for p, i in pfds[nl:] {
			cl := d.server.clients[i]
			if p.revents & {.IN, .HUP, .ERR} != {} do read_client(d, cl)
			if .OUT in p.revents do flush_client(cl)
		}
		server_reap(&d.server)
	}
	db_sync(&d.db)
	return .None
}

@(private = "file")
retry_listeners :: proc(d: ^Daemon) {
	i := 0
	for i < len(d.pending_listen) {
		addr := d.pending_listen[i]
		if server_listen_tcp(&d.server, addr) == .None {
			eprintf("vitals: now listening on %s\n", addr)
			unordered_remove(&d.pending_listen, i)
		} else {
			i += 1
		}
	}
}

@(private = "file")
daemon_tick :: proc(d: ^Daemon, t: i64) {
	t0 := mono_ns()
	sample_reset(&d.sample, reg_count(&d.reg), t)
	collector_sample(&d.col, &d.sample)
	if p, ok := d.plug.?; ok do plug_sample(p, &d.sample)
	when IS_LINUX {
		if j, ok := d.jobs.?; ok do tracker_tick(j, t, &d.col)
	}
	if e := db_append(&d.db, t, d.sample.vals[:]); e != .None do eprintf("vitals: tick failed: %v\n", e)
	d.sample_ns_total += mono_ns() - t0
	d.ticks += 1
	if len(d.pending_listen) > 0 && mono_ns() - d.last_listen_try_ns >= 30_000_000_000 {
		d.last_listen_try_ns = mono_ns()
		retry_listeners(d)
	}
	if mono_ns() - d.last_info_ns > 60_000_000_000 {
		build_info(d)
		d.last_info_ns = mono_ns()
	}
	for cl in d.server.clients {
		if !cl.subscribed || cl.dead do continue
		if cl.dir_gen != d.reg.generation {
			write_directory(d, &cl.out)
			cl.dir_gen = d.reg.generation
		}
		write_live(d, &cl.out)
		flush_client(cl)
	}
	server_reap(&d.server)
}

@(private = "file")
write_directory :: proc(d: ^Daemon, b: ^Buf) {
	at := frame_begin(b, RESP_DIRECTORY)
	buf_u32(b, d.reg.generation)
	buf_u16(b, u16(reg_count(&d.reg)))
	for s in d.reg.list {
		str16(b, s.name)
		buf_u32(b, s.scale)
	}
	frame_end(b, at)
}

@(private = "file")
write_live :: proc(d: ^Daemon, b: ^Buf) {
	at := frame_begin(b, RESP_LIVE)
	buf_i64(b, d.sample.t)
	buf_u16(b, u16(len(d.sample.vals)))
	for v in d.sample.vals do buf_i32(b, v == MISSING ? NONE : clamp32(v))
	frame_end(b, at)
}

read_client :: proc(d: ^Daemon, cl: ^Client) {
	buf: [16384]u8
	for {
		n := posix.read(cl.fd, &buf[0], len(buf))
		if n == 0 {
			cl.dead = true
			return
		}
		if n < 0 {
			e := posix.errno()
			if e == .EAGAIN || e == .EWOULDBLOCK || e == .EINTR do break
			cl.dead = true
			return
		}
		append(&cl.input, ..buf[:n])
		if len(cl.input) > 1 << 20 {
			cl.dead = true
			return
		}
	}
	start := 0
	for len(cl.input) - start >= 4 {
		ln := get_u32(cl.input[start:start + 4])
		if ln == 0 || ln > 1 << 20 {
			cl.dead = true
			return
		}
		if len(cl.input) - start < 4 + int(ln) do break
		ty := cl.input[start + 4]
		payload := cl.input[start + 5:start + 4 + int(ln)]
		if msg := daemon_handle(d, cl, ty, payload); len(msg) > 0 do send_error(cl, msg)
		start += 4 + int(ln)
		// A client that sends requests without reading the answers must not
		// grow the daemon's memory: once its unread output is over the cap,
		// stop answering its further requests and drop it.
		if buf_len(&cl.out) > MAX_OUT {
			flush_client(cl)
			if buf_len(&cl.out) > MAX_OUT || cl.dead {
				cl.dead = true
				return
			}
		}
	}
	rest := len(cl.input) - start
	copy(cl.input[0:rest], cl.input[start:])
	resize(&cl.input, rest)
	flush_client(cl)
}

@(private = "file")
send_error :: proc(cl: ^Client, msg: string) {
	at := frame_begin(&cl.out, RESP_ERR)
	buf_string(&cl.out, msg)
	frame_end(&cl.out, at)
}

// Returns an error name (as Zig's @errorName) or "".
@(private = "file")
daemon_handle :: proc(d: ^Daemon, cl: ^Client, ty: u8, payload: []u8) -> string {
	switch ty {
	case REQ_INFO:
		at := frame_begin(&cl.out, RESP_INFO)
		buf_bytes(&cl.out, buf_items(&d.info))
		frame_end(&cl.out, at)
	case REQ_SUBSCRIBE:
		cl.subscribed = true
		write_directory(d, &cl.out)
		cl.dir_gen = d.reg.generation
		if d.sample.t != 0 do write_live(d, &cl.out)
	case REQ_QUERY:
		r := Reader{data = payload}
		start, ok1 := rd_i64(&r)
		stop, ok2 := rd_i64(&r)
		step_raw, ok3 := rd_u32(&r)
		n, ok4 := rd_u16(&r)
		if !(ok1 && ok2 && ok3 && ok4) do return "Corrupt"
		step := max(step_raw, 1)
		names := make([dynamic]string, 0, int(n), context.temp_allocator)
		for _ in 0 ..< int(n) {
			nm, okn := rd_str16(&r)
			if !okn do return "Corrupt"
			append(&names, nm)
		}
		if msg := check_query(start, stop, step, names[:]); len(msg) > 0 do return msg
		res := db_query(&d.db, names[:], start, stop, step)
		defer result_destroy(&res)
		encode_result(&cl.out, &res)
	case REQ_JOBS:
		r := Reader{data = payload}
		since, _ := rd_i64(&r)
		at := frame_begin(&cl.out, RESP_JOBS)
		if j, ok := d.jobs.?; ok {
			when IS_LINUX {
				tracker_write_json(j, &cl.out, since)
			}
		} else {
			buf_string(&cl.out, "{\"live\":[],\"done\":[]}")
		}
		frame_end(&cl.out, at)
	case REQ_JOB_SERIES:
		r := Reader{data = payload}
		key, ok := rd_str16(&r)
		if !ok do return "Corrupt"
		j, okj := d.jobs.?
		if !okj do return "NoJobs"
		when IS_LINUX {
			res, okr := tracker_series(j, key)
			if !okr do return "NotFound"
			defer result_destroy(&res)
			encode_result(&cl.out, &res)
		}
	case:
		return "UnknownRequest"
	}
	return ""
}

// Validate a client's query before any arithmetic on it. Every field comes
// from the socket or the TCP port, so extreme times must not overflow (Odin
// wraps, and a wrapped span indexed the buckets out of bounds), and the
// answer must fit in one frame rather than allocate without bound.
// Returns an error name or "".
check_query :: proc(start, stop: i64, step: u32, names: []string) -> string {
	if !sane_time(start) || !sane_time(stop) || stop <= start do return "BadRange"
	span := u64(stop - start)
	st := u64(max(step, 1))
	if span / st > 200_000 do return "BadRange"
	nb := (span + st - 1) / st
	// 'R' frame: type, start, step, nb, tier, count, then per series its
	// name, scale and 16 bytes per bucket
	size: u64 = 1 + 8 + 4 + 4 + 2 + 3 + 2
	for nm in names do size += 2 + u64(len(nm)) + 4 + nb * 16
	if size > u64(MAX_FRAME) do return "TooLarge"
	return ""
}

daemon_main :: proc(cfg: ^Config) -> bool {
	install_signals()
	d := new(Daemon)
	defer free(d)
	if e := daemon_init(d, cfg); e != .None {
		if e == .Already_Running do eprintf("vitals: another daemon already uses %s\n", cfg.data_dir)
		else do eprintf("vitals: daemon init failed: %v\n", e)
		daemon_destroy(d)
		return false
	}
	defer daemon_destroy(d)
	eprintf("vitals: daemon on %s: %d series, data in %s, socket %s\n", d.host, reg_count(&d.reg), cfg.data_dir, cfg.socket)
	if e := daemon_run(d); e != .None do return false
	eprintf("vitals: stopping after %d samples (avg %d us/sample)\n", d.ticks, d.ticks > 0 ? d.sample_ns_total / d.ticks / 1000 : 0)
	return true
}

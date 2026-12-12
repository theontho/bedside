#+build linux, darwin
// Unix networking, poll, async DNS resolve, and Unix-domain local IPC.
package vitals

import "core:c"
import "core:strings"
import "core:sync"
import "core:sys/posix"

Sock :: posix.FD
INVALID_SOCK :: Sock(-1)
Poll_Fd :: posix.pollfd

sock_valid :: #force_inline proc(s: Sock) -> bool {
	return s >= 0
}

sock_close :: proc(s: Sock) {
	if s >= 0 do posix.close(s)
}

sock_set_nonblock :: proc(fd: Sock, on: bool = true) {
	fl := posix.fcntl(fd, .GETFL)
	if on {
		posix.fcntl(fd, .SETFL, c.int(fl | posix.O_NONBLOCK))
	} else {
		posix.fcntl(fd, .SETFL, c.int(fl & ~c.int(posix.O_NONBLOCK)))
	}
}

sock_set_cloexec :: proc(fd: Sock) {
	posix.fcntl(fd, .SETFD, c.int(posix.FD_CLOEXEC))
}

sock_set_timeouts :: proc(fd: Sock, ms: u32) {
	tv := posix.timeval{tv_sec = posix.time_t(ms / 1000), tv_usec = posix.suseconds_t((ms % 1000) * 1000)}
	posix.setsockopt(fd, posix.SOL_SOCKET, .RCVTIMEO, &tv, size_of(tv))
	posix.setsockopt(fd, posix.SOL_SOCKET, .SNDTIMEO, &tv, size_of(tv))
}

sock_read :: proc(fd: Sock, buf: []u8) -> (n: int, would_block: bool, err: bool) {
	r := posix.read(fd, raw_data(buf), c.size_t(len(buf)))
	if r < 0 {
		e := posix.errno()
		if e == .EAGAIN || e == .EWOULDBLOCK || e == .EINTR do return 0, true, false
		return 0, false, true
	}
	return int(r), false, false
}

sock_write :: proc(fd: Sock, data: []u8) -> (n: int, would_block: bool, err: bool) {
	r := posix.write(fd, raw_data(data), c.size_t(len(data)))
	if r < 0 {
		e := posix.errno()
		if e == .EAGAIN || e == .EWOULDBLOCK || e == .EINTR do return 0, true, false
		return 0, false, true
	}
	return int(r), false, false
}

sock_write_all :: proc(fd: Sock, data: []u8) -> Error {
	return write_all(fd, data)
}

pollfd_make :: #force_inline proc(fd: Sock, in_ev, out_ev: bool) -> Poll_Fd {
	ev: posix.Poll_Event
	if in_ev do ev += {.IN}
	if out_ev do ev += {.OUT}
	return Poll_Fd{fd = fd, events = ev}
}

pollfd_has_in :: #force_inline proc(p: Poll_Fd) -> bool {
	return .IN in p.revents
}

pollfd_has_out :: #force_inline proc(p: Poll_Fd) -> bool {
	return .OUT in p.revents
}

pollfd_has_err :: #force_inline proc(p: Poll_Fd) -> bool {
	return p.revents & {.ERR, .HUP, .NVAL} != {}
}

pollfd_any :: #force_inline proc(p: Poll_Fd) -> bool {
	return p.revents != {}
}

sock_poll :: proc(fds: []Poll_Fd, timeout_ms: c.int) -> c.int {
	if len(fds) == 0 {
		if timeout_ms > 0 do sleep_ms(u64(timeout_ms))
		return 0
	}
	return posix.poll(raw_data(fds), posix.nfds_t(len(fds)), timeout_ms)
}

sock_pair :: proc() -> (a, b: Sock, ok: bool) {
	fds: [2]posix.FD
	if posix.socketpair(.UNIX, .STREAM, {}, &fds) != .OK do return INVALID_SOCK, INVALID_SOCK, false
	return fds[0], fds[1], true
}

sock_get_error :: proc(fd: Sock) -> c.int {
	err: c.int = 0
	elen := posix.socklen_t(size_of(c.int))
	posix.getsockopt(fd, posix.SOL_SOCKET, .ERROR, &err, &elen)
	return err
}

is_local_socket_addr :: proc(addr: string) -> bool {
	path := addr
	if strings.has_prefix(addr, "unix:") do path = addr[5:]
	return len(path) > 0 && (path[0] == '/' || path[0] == '.')
}

unix_addr :: proc(path: string) -> (sa: posix.sockaddr_un, ok: bool) {
	sa.sun_family = .UNIX
	if len(path) >= len(sa.sun_path) do return sa, false
	for i in 0 ..< len(path) do sa.sun_path[i] = c.char(path[i])
	return sa, true
}

local_connect :: proc(addr: string) -> (Sock, bool) {
	path := addr
	if strings.has_prefix(addr, "unix:") do path = addr[5:]
	sa, ok := unix_addr(path)
	if !ok do return INVALID_SOCK, false
	fd := posix.socket(.UNIX, .STREAM)
	if fd < 0 do return INVALID_SOCK, false
	if posix.connect(fd, cast(^posix.sockaddr)&sa, posix.socklen_t(size_of(sa))) != .OK {
		posix.close(fd)
		return INVALID_SOCK, false
	}
	sock_set_cloexec(fd)
	return fd, true
}

@(private = "file")
connect_timeout :: proc(fd: Sock, addr: ^posix.sockaddr, ln: posix.socklen_t, ms: c.int) -> bool {
	sock_set_nonblock(fd, true)
	defer sock_set_nonblock(fd, false)
	if posix.connect(fd, addr, ln) == .OK do return true
	if posix.errno() != .EINPROGRESS do return false
	pfd := [1]Poll_Fd{pollfd_make(fd, false, true)}
	if sock_poll(pfd[:], ms) <= 0 do return false
	return sock_get_error(fd) == 0
}

sock_connect_tcp :: proc(addr: string, timeout_ms: c.int = 3000) -> (Sock, bool) {
	host, port := split_host_port(addr)
	hints: posix.addrinfo
	hints.ai_socktype = .STREAM
	res: ^posix.addrinfo
	if posix.getaddrinfo(cz(host), cz(port), &hints, &res) != nil do return INVALID_SOCK, false
	defer posix.freeaddrinfo(res)
	for ai := res; ai != nil; ai = ai.ai_next {
		fd := posix.socket(ai.ai_family, .STREAM)
		if fd < 0 do continue
		if connect_timeout(fd, ai.ai_addr, ai.ai_addrlen, timeout_ms) {
			sock_set_cloexec(fd)
			return fd, true
		}
		posix.close(fd)
	}
	return INVALID_SOCK, false
}

sock_tcp_listen :: proc(addr: string) -> (Sock, Listen_Error) {
	host, port := split_host_port(addr)
	hints: posix.addrinfo
	hints.ai_socktype = .STREAM
	hints.ai_flags = {.PASSIVE, .NUMERICHOST}
	res: ^posix.addrinfo
	if posix.getaddrinfo(cz(host), cz(port), &hints, &res) != nil do return INVALID_SOCK, .Resolve
	defer posix.freeaddrinfo(res)
	ai := res
	fd := posix.socket(ai.ai_family, .STREAM)
	if fd < 0 do return INVALID_SOCK, .Socket
	one: c.int = 1
	posix.setsockopt(fd, posix.SOL_SOCKET, .REUSEADDR, &one, size_of(c.int))
	if posix.bind(fd, ai.ai_addr, ai.ai_addrlen) != .OK {
		posix.close(fd)
		return INVALID_SOCK, .Bind
	}
	if posix.listen(fd, 16) != .OK {
		posix.close(fd)
		return INVALID_SOCK, .Listen
	}
	return fd, .None
}

sock_accept :: proc(lfd: Sock) -> (Sock, bool) {
	fd := posix.accept(lfd, nil, nil)
	if fd < 0 do return INVALID_SOCK, false
	return fd, true
}

Local_Server :: struct {
	socket_path: string,
}

local_server_listen :: proc(path: string) -> (^Local_Server, Sock, Listen_Error) {
	if fd, ok := proto_connect(path); ok {
		sock_close(fd)
		return nil, INVALID_SOCK, .Already_Running
	}
	unlink(path)
	if slash := strings.last_index_byte(path, '/'); slash > 0 do mkdirp(path[:slash])
	sa, ok := unix_addr(path)
	if !ok do return nil, INVALID_SOCK, .Name_Too_Long
	fd := posix.socket(.UNIX, .STREAM)
	if fd < 0 do return nil, INVALID_SOCK, .Socket
	if posix.bind(fd, cast(^posix.sockaddr)&sa, posix.socklen_t(size_of(sa))) != .OK {
		posix.close(fd)
		return nil, INVALID_SOCK, .Bind
	}
	posix.chmod(cz(path), {.IRUSR, .IWUSR})
	if posix.listen(fd, 16) != .OK {
		posix.close(fd)
		return nil, INVALID_SOCK, .Listen
	}
	ls := new(Local_Server)
	ls.socket_path = path
	return ls, fd, .None
}

local_server_accept :: proc(ls: ^Local_Server, lfd: Sock) -> (Sock, bool) {
	_ = ls
	return sock_accept(lfd)
}

local_server_destroy :: proc(ls: ^Local_Server) {
	if ls == nil do return
	if len(ls.socket_path) > 0 do unlink(ls.socket_path)
	free(ls)
}

// ---------------------------------------------------------------- async DNS resolve (fleet)

MAX_RESOLVE_ADDRS :: 8

Sock_Addr :: struct {
	storage: posix.sockaddr_storage,
	len:     posix.socklen_t,
	fam:     posix.AF,
}

Resolve :: struct {
	state: u32,
	host:  [256]u8,
	port:  [16]u8,
	n:     int,
	addrs: [MAX_RESOLVE_ADDRS]Sock_Addr,
}

RES_RUNNING :: 0
RES_DONE :: 1
RES_ABANDONED :: 2

resolve_start :: proc(host, port: string) -> ^Resolve {
	if len(host) >= 256 || len(port) >= 16 do return nil
	r := (^Resolve)(posix.calloc(1, size_of(Resolve)))
	if r == nil do return nil
	copy(r.host[:], host)
	copy(r.port[:], port)
	th: posix.pthread_t
	if posix.pthread_create(&th, nil, resolve_run, r) != .NONE {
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
		if r.n == MAX_RESOLVE_ADDRS do break
		if ai.ai_addr == nil || int(ai.ai_addrlen) > size_of(posix.sockaddr_storage) do continue
		r.addrs[r.n] = {}
		src := ([^]u8)(ai.ai_addr)[:ai.ai_addrlen]
		dst := ([^]u8)(&r.addrs[r.n].storage)[:ai.ai_addrlen]
		for b, k in src do dst[k] = b
		r.addrs[r.n].len = ai.ai_addrlen
		r.addrs[r.n].fam = ai.ai_family
		r.n += 1
	}
}

@(private = "file")
resolve_run :: proc "c" (arg: rawptr) -> rawptr {
	r := (^Resolve)(arg)
	resolve_lookup(r)
	if _, ok := sync.atomic_compare_exchange_strong(&r.state, RES_RUNNING, RES_DONE); !ok do posix.free(r)
	return nil
}

resolve_abandon :: proc(r: ^Resolve) {
	if _, ok := sync.atomic_compare_exchange_strong(&r.state, RES_RUNNING, RES_ABANDONED); !ok do posix.free(r)
}

resolve_free :: proc(r: ^Resolve) {
	posix.free(r)
}

// Start a non-blocking TCP connect to `a`.
// Returns: (fd, connected_now, in_progress, ok)
sock_connect_addr_nb :: proc(a: ^Sock_Addr) -> (fd: Sock, connected: bool, in_progress: bool, ok: bool) {
	s := posix.socket(a.fam, .STREAM)
	if s < 0 do return INVALID_SOCK, false, false, false
	sock_set_cloexec(s)
	sock_set_nonblock(s, true)
	if posix.connect(s, (^posix.sockaddr)(&a.storage), a.len) == .OK {
		sock_set_nonblock(s, false)
		return s, true, false, true
	}
	if posix.errno() != .EINPROGRESS {
		posix.close(s)
		return INVALID_SOCK, false, false, false
	}
	return s, false, true, true
}

tcp_listen_ephemeral :: proc() -> (fd: Sock, port: u16, ok: bool) {
	lfd := posix.socket(.INET, .STREAM)
	if lfd < 0 do return INVALID_SOCK, 0, false
	sa: posix.sockaddr_in
	sa.sin_family = .INET
	sa.sin_addr.s_addr = u32be(0x7f000001) // 127.0.0.1
	if posix.bind(lfd, (^posix.sockaddr)(&sa), size_of(sa)) != .OK || posix.listen(lfd, 4) != .OK {
		posix.close(lfd)
		return INVALID_SOCK, 0, false
	}
	sl := posix.socklen_t(size_of(sa))
	if posix.getsockname(lfd, (^posix.sockaddr)(&sa), &sl) != .OK {
		posix.close(lfd)
		return INVALID_SOCK, 0, false
	}
	return Sock(lfd), u16(sa.sin_port), true
}

sockaddr_loopback_v4 :: proc(port: u16) -> Sock_Addr {
	sa: posix.sockaddr_in
	sa.sin_family = .INET
	sa.sin_port = u16be(port)
	sa.sin_addr.s_addr = u32be(0x7f000001)
	r: Sock_Addr
	copy(([^]u8)(&r.storage)[:size_of(sa)], ([^]u8)(&sa)[:size_of(sa)])
	r.len = size_of(sa)
	r.fam = .INET
	return r
}

sockaddr_loopback_v6 :: proc(port: u16) -> Sock_Addr {
	sa: posix.sockaddr_in6
	sa.sin6_family = .INET6
	sa.sin6_port = u16be(port)
	sa.sin6_addr.s6_addr[15] = 1
	r: Sock_Addr
	copy(([^]u8)(&r.storage)[:size_of(sa)], ([^]u8)(&sa)[:size_of(sa)])
	r.len = size_of(sa)
	r.fam = .INET6
	return r
}

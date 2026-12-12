#+build windows
// Native Windows Winsock2 networking, WSAPoll, async DNS resolve, and
// Named-Pipe local IPC bridged to loopback SOCKETs (modeled on src/win/pipe.rs).
package vitals

import "base:runtime"
import "core:c"
import "core:mem"
import "core:strings"
import "core:sync"
import win "core:sys/windows"

Sock :: win.SOCKET
INVALID_SOCK :: win.INVALID_SOCKET
Poll_Fd :: win.WSA_POLLFD

@(private = "file")
wsa_inited: u32

winsock_init :: proc() {
	if sync.atomic_load(&wsa_inited) != 0 do return
	data: win.WSADATA
	win.WSAStartup(0x0202, &data)
	sync.atomic_store(&wsa_inited, 1)
}

sock_valid :: #force_inline proc(s: Sock) -> bool {
	return s != INVALID_SOCK
}

sock_close :: proc(s: Sock) {
	if s != INVALID_SOCK do win.closesocket(s)
}

sock_set_nonblock :: proc(fd: Sock, on: bool = true) {
	mode: win.c_ulong = on ? 1 : 0
	win.ioctlsocket(fd, transmute(c.long)win.FIONBIO, &mode)
}

sock_set_cloexec :: proc(fd: Sock) {
	_ = fd
}

sock_set_timeouts :: proc(fd: Sock, ms: u32) {
	t := win.DWORD(ms)
	win.setsockopt(fd, win.SOL_SOCKET, win.SO_RCVTIMEO, (^u8)(&t), size_of(t))
	win.setsockopt(fd, win.SOL_SOCKET, win.SO_SNDTIMEO, (^u8)(&t), size_of(t))
}

sock_read :: proc(fd: Sock, buf: []u8) -> (n: int, would_block: bool, err: bool) {
	r := win.recv(fd, raw_data(buf), c.int(min(len(buf), int(max(c.int)))), 0)
	if r < 0 {
		e := win.WSAGetLastError()
		if e == win.WSAEWOULDBLOCK || e == win.WSAEINTR do return 0, true, false
		return 0, false, true
	}
	return int(r), false, false
}

sock_write :: proc(fd: Sock, data: []u8) -> (n: int, would_block: bool, err: bool) {
	// Cap single non-blocking send to 64 KiB: Windows AFD accepts an entire
	// arbitrarily large send() buffer in one call whenever any buffer space
	// is free, defeating SO_SNDBUF back-pressure.
	r := win.send(fd, raw_data(data), c.int(min(len(data), 65536)), 0)
	if r < 0 {
		e := win.WSAGetLastError()
		if e == win.WSAEWOULDBLOCK || e == win.WSAEINTR do return 0, true, false
		return 0, false, true
	}
	return int(r), false, false
}

sock_write_all :: proc(fd: Sock, data: []u8) -> Error {
	off := 0
	for off < len(data) {
		rem := min(len(data) - off, int(max(c.int)))
		r := win.send(fd, raw_data(data[off:]), c.int(rem), 0)
		if r < 0 {
			e := win.WSAGetLastError()
			if e == win.WSAEINTR do continue
			return .Sys
		}
		if r == 0 do return .Sys
		off += int(r)
	}
	return .None
}

pollfd_make :: #force_inline proc(fd: Sock, in_ev, out_ev: bool) -> Poll_Fd {
	ev: c.short = 0
	if in_ev do ev |= win.POLLRDNORM
	if out_ev do ev |= win.POLLWRNORM
	return Poll_Fd{fd = fd, events = ev}
}

pollfd_has_in :: #force_inline proc(p: Poll_Fd) -> bool {
	return (p.revents & (win.POLLRDNORM | win.POLLIN)) != 0
}

pollfd_has_out :: #force_inline proc(p: Poll_Fd) -> bool {
	return (p.revents & (win.POLLWRNORM | win.POLLOUT)) != 0
}

pollfd_has_err :: #force_inline proc(p: Poll_Fd) -> bool {
	return (p.revents & (win.POLLERR | win.POLLHUP | win.POLLNVAL)) != 0
}

pollfd_any :: #force_inline proc(p: Poll_Fd) -> bool {
	return p.revents != 0
}

sock_poll :: proc(fds: []Poll_Fd, timeout_ms: c.int) -> c.int {
	winsock_init()
	// WSAPoll fails with WSAEINVAL when nfds == 0 or every fd is INVALID_SOCKET.
	any_valid := false
	for &p in fds {
		p.revents = 0
		if p.fd != INVALID_SOCK do any_valid = true
	}
	if !any_valid {
		if timeout_ms > 0 do sleep_ms(u64(timeout_ms))
		return 0
	}
	return win.WSAPoll(raw_data(fds), win.ULONG(len(fds)), timeout_ms)
}

sock_get_error :: proc(fd: Sock) -> c.int {
	err: c.int = 0
	elen: c.int = size_of(c.int)
	win.getsockopt(fd, win.SOL_SOCKET, win.SO_ERROR, (^u8)(&err), &elen)
	return err
}

// Create a connected loopback TCP socket pair (a, b).
sock_pair :: proc() -> (a, b: Sock, ok: bool) {
	winsock_init()
	l := win.socket(win.AF_INET, win.SOCK_STREAM, win.IPPROTO_TCP)
	if l == INVALID_SOCK do return INVALID_SOCK, INVALID_SOCK, false
	defer win.closesocket(l)

	sa: win.sockaddr_in
	sa.sin_family = u16(win.AF_INET)
	sa.sin_addr.s_addr = 0x0100007f // 127.0.0.1
	sa.sin_port = 0
	bufsz: c.int = 65536
	win.setsockopt(l, win.SOL_SOCKET, win.SO_SNDBUF, (^u8)(&bufsz), size_of(bufsz))
	win.setsockopt(l, win.SOL_SOCKET, win.SO_RCVBUF, (^u8)(&bufsz), size_of(bufsz))
	if win.bind(l, (^win.SOCKADDR_STORAGE_LH)(&sa), size_of(sa)) != 0 do return INVALID_SOCK, INVALID_SOCK, false
	if win.listen(l, 1) != 0 do return INVALID_SOCK, INVALID_SOCK, false

	slen: c.int = size_of(sa)
	if win.getsockname(l, (^win.SOCKADDR_STORAGE_LH)(&sa), &slen) != 0 do return INVALID_SOCK, INVALID_SOCK, false

	s1 := win.socket(win.AF_INET, win.SOCK_STREAM, win.IPPROTO_TCP)
	if s1 == INVALID_SOCK do return INVALID_SOCK, INVALID_SOCK, false
	win.setsockopt(s1, win.SOL_SOCKET, win.SO_SNDBUF, (^u8)(&bufsz), size_of(bufsz))
	win.setsockopt(s1, win.SOL_SOCKET, win.SO_RCVBUF, (^u8)(&bufsz), size_of(bufsz))
	if win.connect(s1, (^win.SOCKADDR_STORAGE_LH)(&sa), size_of(sa)) != 0 {
		win.closesocket(s1)
		return INVALID_SOCK, INVALID_SOCK, false
	}

	s2 := win.accept(l, nil, nil)
	if s2 == INVALID_SOCK {
		win.closesocket(s1)
		return INVALID_SOCK, INVALID_SOCK, false
	}

	one: c.int = 1
	win.setsockopt(s1, win.IPPROTO_TCP, win.TCP_NODELAY, (^u8)(&one), size_of(one))
	win.setsockopt(s2, win.IPPROTO_TCP, win.TCP_NODELAY, (^u8)(&one), size_of(one))
	win.setsockopt(s2, win.SOL_SOCKET, win.SO_SNDBUF, (^u8)(&bufsz), size_of(bufsz))
	win.setsockopt(s2, win.SOL_SOCKET, win.SO_RCVBUF, (^u8)(&bufsz), size_of(bufsz))
	return s1, s2, true
}

@(private = "file")
connect_timeout :: proc(fd: Sock, addr: ^win.SOCKADDR, ln: c.int, ms: c.int) -> bool {
	sock_set_nonblock(fd, true)
	defer sock_set_nonblock(fd, false)
	if win.connect(fd, (^win.SOCKADDR_STORAGE_LH)(addr), ln) == 0 do return true
	e := win.WSAGetLastError()
	if e != win.WSAEWOULDBLOCK && e != win.WSAEINPROGRESS do return false
	pfd := [1]Poll_Fd{pollfd_make(fd, false, true)}
	if sock_poll(pfd[:], ms) <= 0 do return false
	if pollfd_has_err(pfd[0]) do return false
	return sock_get_error(fd) == 0
}

sock_connect_tcp :: proc(addr: string, timeout_ms: c.int = 3000) -> (Sock, bool) {
	winsock_init()
	host, port := split_host_port(addr)
	hints: win.ADDRINFOA
	hints.ai_socktype = win.SOCK_STREAM
	hints.ai_protocol = win.IPPROTO_TCP
	res: ^win.ADDRINFOA
	if win.getaddrinfo(cz(host), cz(port), &hints, &res) != 0 do return INVALID_SOCK, false
	defer win.freeaddrinfo(res)
	for ai := res; ai != nil; ai = ai.ai_next {
		fd := win.socket(ai.ai_family, win.SOCK_STREAM, ai.ai_protocol)
		if fd == INVALID_SOCK do continue
		if connect_timeout(fd, ai.ai_addr, c.int(ai.ai_addrlen), timeout_ms) {
			return fd, true
		}
		win.closesocket(fd)
	}
	return INVALID_SOCK, false
}

sock_tcp_listen :: proc(addr: string) -> (Sock, Listen_Error) {
	winsock_init()
	host, port := split_host_port(addr)
	hints: win.ADDRINFOA
	hints.ai_socktype = win.SOCK_STREAM
	hints.ai_flags = win.AI_PASSIVE | win.AI_NUMERICHOST
	res: ^win.ADDRINFOA
	if win.getaddrinfo(cz(host), cz(port), &hints, &res) != 0 do return INVALID_SOCK, .Resolve
	defer win.freeaddrinfo(res)
	ai := res
	fd := win.socket(ai.ai_family, win.SOCK_STREAM, ai.ai_protocol)
	if fd == INVALID_SOCK do return INVALID_SOCK, .Socket
	one: c.int = 1
	win.setsockopt(fd, win.SOL_SOCKET, win.SO_REUSEADDR, (^u8)(&one), size_of(one))
	if win.bind(fd, (^win.SOCKADDR_STORAGE_LH)(ai.ai_addr), c.int(ai.ai_addrlen)) != 0 {
		win.closesocket(fd)
		return INVALID_SOCK, .Bind
	}
	if win.listen(fd, 16) != 0 {
		win.closesocket(fd)
		return INVALID_SOCK, .Listen
	}
	return fd, .None
}

sock_accept :: proc(lfd: Sock) -> (Sock, bool) {
	fd := win.accept(lfd, nil, nil)
	if fd == INVALID_SOCK do return INVALID_SOCK, false
	return fd, true
}

// ---------------------------------------------------------------- Windows Named Pipe IPC

foreign import win_net_kernel32 "system:kernel32.lib"
@(default_calling_convention = "system")
foreign win_net_kernel32 {
	@(link_name = "CreateNamedPipeW")
	win_CreateNamedPipeW :: proc(
		lpName: win.LPCWSTR,
		dwOpenMode: win.DWORD,
		dwPipeMode: win.DWORD,
		nMaxInstances: win.DWORD,
		nOutBufferSize: win.DWORD,
		nInBufferSize: win.DWORD,
		nDefaultTimeOut: win.DWORD,
		lpSecurityAttributes: ^win.SECURITY_ATTRIBUTES,
	) -> win.HANDLE ---
	@(link_name = "ConnectNamedPipe")
	win_ConnectNamedPipe :: proc(hNamedPipe: win.HANDLE, lpOverlapped: ^win.OVERLAPPED) -> win.BOOL ---
	@(link_name = "WaitNamedPipeW")
	win_WaitNamedPipeW :: proc(lpNamedPipeName: win.LPCWSTR, nTimeOut: win.DWORD) -> win.BOOL ---
	@(link_name = "CancelIoEx")
	win_CancelIoEx :: proc(hFile: win.HANDLE, lpOverlapped: ^win.OVERLAPPED) -> win.BOOL ---
}

@(private = "file")
PIPE_PREFIX :: "\\\\.\\pipe\\"
@(private = "file")
PIPE_ACCESS_DUPLEX :: win.DWORD(0x00000003)
@(private = "file")
FILE_FLAG_FIRST_PIPE_INSTANCE :: win.DWORD(0x00080000)
@(private = "file")
PIPE_TYPE_BYTE :: win.DWORD(0x00000000)
@(private = "file")
PIPE_REJECT_REMOTE_CLIENTS :: win.DWORD(0x00000008)
@(private = "file")
PIPE_UNLIMITED_INSTANCES :: win.DWORD(255)
@(private = "file")
ERROR_PIPE_CONNECTED :: win.DWORD(535)
@(private = "file")
ERROR_PIPE_BUSY :: win.DWORD(231)
@(private = "file")
SECURITY_SQOS_PRESENT :: win.DWORD(0x00100000)
@(private = "file")
SECURITY_IDENTIFICATION :: win.DWORD(0x00010000)
@(private = "file")
PIPE_BUF_SZ :: win.DWORD(64 << 10)
@(private = "file")
BRIDGE_BUF_SZ :: 32 << 10

is_local_socket_addr :: proc(addr: string) -> bool {
	if len(addr) >= len(PIPE_PREFIX) && strings.equal_fold(addr[:len(PIPE_PREFIX)], PIPE_PREFIX) do return true
	path := addr
	if strings.has_prefix(addr, "unix:") do return true
	if len(path) > 0 && (path[0] == '/' || path[0] == '.' || path[0] == '\\') do return true
	if len(path) >= 3 && path[1] == ':' && (path[2] == '\\' || path[2] == '/') do return true
	return false
}

win_pipe_name :: proc(addr: string, allocator := context.temp_allocator) -> string {
	if len(addr) >= len(PIPE_PREFIX) && strings.equal_fold(addr[:len(PIPE_PREFIX)], PIPE_PREFIX) {
		return strings.clone(addr, allocator)
	}
	p := addr
	if strings.has_prefix(p, "unix:") do p = p[5:]
	b := strings.builder_make(allocator)
	strings.write_string(&b, "\\\\.\\pipe\\vitals-odin-")
	n := min(len(p), 200)
	for i in 0 ..< n {
		ch := p[i]
		if ch == '\\' || ch == '/' || ch == ':' do strings.write_byte(&b, '-')
		else do strings.write_byte(&b, ch)
	}
	return strings.to_string(b)
}

@(private = "file")
pipe_io :: proc "contextless" (pipe: win.HANDLE, ev: win.HANDLE, stop: win.HANDLE, is_read: bool, buf: [^]u8, length: win.DWORD) -> (win.DWORD, bool) {
	ov: win.OVERLAPPED
	ov.hEvent = ev
	win.ResetEvent(ev)
	ok: win.BOOL
	if is_read {
		ok = win.ReadFile(pipe, buf, length, nil, &ov)
	} else {
		ok = win.WriteFile(pipe, buf, length, nil, &ov)
	}
	if !ok {
		e := win.GetLastError()
		if e != win.ERROR_IO_PENDING do return 0, false
		hs := [2]win.HANDLE{ev, stop}
		w := win.WaitForMultipleObjects(2, &hs[0], false, win.INFINITE)
		if w != win.WAIT_OBJECT_0 {
			win_CancelIoEx(pipe, &ov)
		}
	}
	got: win.DWORD = 0
	if !win.GetOverlappedResult(pipe, &ov, &got, true) do return 0, false
	return got, true
}

@(private = "file")
Pipe_Bridge :: struct {
	pipe: win.HANDLE,
	sock: Sock,
	stop: win.HANDLE,
	refs: u32,
}

@(private = "file")
bridge_release :: proc(b: ^Pipe_Bridge) {
	if sync.atomic_sub(&b.refs, 1) == 1 {
		win.CloseHandle(b.pipe)
		win.closesocket(b.sock)
		win.CloseHandle(b.stop)
		free(b)
	}
}

@(private = "file")
pipe_to_sock_proc :: proc "system" (arg: rawptr) -> win.DWORD {
	context = runtime.default_context()
	b := (^Pipe_Bridge)(arg)
	ev := win.CreateEventW(nil, true, false, nil)
	if ev != nil {
		buf := make([]u8, BRIDGE_BUF_SZ)
		defer delete(buf)
		for {
			n, ok := pipe_io(b.pipe, ev, b.stop, true, raw_data(buf), BRIDGE_BUF_SZ)
			if !ok || n == 0 do break
			off: win.DWORD = 0
			for off < n {
				r := win.send(b.sock, &buf[off], c.int(n - off), 0)
				if r <= 0 do break
				off += win.DWORD(r)
			}
			if off < n do break
		}
		win.CloseHandle(ev)
	}
	win.shutdown(b.sock, win.SD_SEND)
	win.SetEvent(b.stop)
	bridge_release(b)
	return 0
}

@(private = "file")
sock_to_pipe_proc :: proc "system" (arg: rawptr) -> win.DWORD {
	context = runtime.default_context()
	b := (^Pipe_Bridge)(arg)
	ev := win.CreateEventW(nil, true, false, nil)
	if ev != nil {
		buf := make([]u8, BRIDGE_BUF_SZ)
		defer delete(buf)
		outer: for {
			pfd := [1]Poll_Fd{pollfd_make(b.sock, true, false)}
			pr := win.WSAPoll(&pfd[0], 1, 500)
			if pr == 0 {
				if win.WaitForSingleObject(b.stop, 0) == win.WAIT_OBJECT_0 do break
				continue
			}
			if pr < 0 do break
			r := win.recv(b.sock, raw_data(buf), BRIDGE_BUF_SZ, 0)
			if r <= 0 do break
			off := 0
			for off < int(r) {
				k, ok := pipe_io(b.pipe, ev, b.stop, false, &buf[off], win.DWORD(int(r) - off))
				if !ok || k == 0 do break outer
				off += int(k)
			}
		}
		win.CloseHandle(ev)
	}
	win.SetEvent(b.stop)
	win.shutdown(b.sock, win.SD_BOTH)
	bridge_release(b)
	return 0
}

@(private = "file")
bridge_start :: proc(pipe: win.HANDLE, sock: Sock) -> bool {
	stop := win.CreateEventW(nil, true, false, nil)
	if stop == nil do return false
	b := new(Pipe_Bridge)
	b^ = Pipe_Bridge{pipe = pipe, sock = sock, stop = stop, refs = 2}
	t1 := win.CreateThread(nil, 0, pipe_to_sock_proc, b, 0, nil)
	if t1 == nil {
		win.CloseHandle(stop)
		free(b)
		return false
	}
	win.CloseHandle(t1)
	t2 := win.CreateThread(nil, 0, sock_to_pipe_proc, b, 0, nil)
	if t2 == nil {
		win.SetEvent(stop)
		bridge_release(b)
		return false
	}
	win.CloseHandle(t2)
	return true
}

local_connect :: proc(addr: string) -> (Sock, bool) {
	winsock_init()
	pname := win_pipe_name(addr)
	wname := win.utf8_to_wstring(pname, context.temp_allocator)
	h: win.HANDLE = win.INVALID_HANDLE_VALUE
	for tries in 0 ..< 6 {
		h = win.CreateFileW(
			wname,
			win.GENERIC_READ | win.GENERIC_WRITE,
			0,
			nil,
			win.OPEN_EXISTING,
			win.FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
			nil,
		)
		if h != win.INVALID_HANDLE_VALUE do break
		if win.GetLastError() == ERROR_PIPE_BUSY && tries < 5 {
			win_WaitNamedPipeW(wname, 1000)
			continue
		}
		return INVALID_SOCK, false
	}
	if h == win.INVALID_HANDLE_VALUE do return INVALID_SOCK, false
	a, b, ok := sock_pair()
	if !ok {
		win.CloseHandle(h)
		return INVALID_SOCK, false
	}
	if !bridge_start(h, b) {
		win.CloseHandle(h)
		win.closesocket(a)
		win.closesocket(b)
		return INVALID_SOCK, false
	}
	return a, true
}

Local_Server :: struct {
	wname:      []u16,
	first_pipe: win.HANDLE,
	stop:       win.HANDLE,
	thread:     win.HANDLE,
	poke:       Sock,
	mu:         sync.Mutex,
	queue:      [dynamic]Sock,
}

@(private = "file")
create_pipe_instance :: proc(wname: [^]u16, first: bool) -> (win.HANDLE, win.DWORD) {
	open := PIPE_ACCESS_DUPLEX | win.FILE_FLAG_OVERLAPPED
	if first do open |= FILE_FLAG_FIRST_PIPE_INSTANCE
	h := win_CreateNamedPipeW(
		win.LPCWSTR(wname),
		open,
		PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
		PIPE_UNLIMITED_INSTANCES,
		PIPE_BUF_SZ,
		PIPE_BUF_SZ,
		0,
		nil,
	)
	if h == win.INVALID_HANDLE_VALUE do return win.INVALID_HANDLE_VALUE, win.GetLastError()
	return h, 0
}

@(private = "file")
pipe_server_proc :: proc "system" (arg: rawptr) -> win.DWORD {
	context = runtime.default_context()
	srv := (^Local_Server)(arg)
	cur := srv.first_pipe
	srv.first_pipe = win.INVALID_HANDLE_VALUE
	ev := win.CreateEventW(nil, true, false, nil)
	if ev == nil {
		if cur != win.INVALID_HANDLE_VALUE do win.CloseHandle(cur)
		return 0
	}
	defer win.CloseHandle(ev)

	for {
		ov: win.OVERLAPPED
		ov.hEvent = ev
		win.ResetEvent(ev)
		connected := false
		if win_ConnectNamedPipe(cur, &ov) {
			connected = true
		} else {
			e := win.GetLastError()
			if e == ERROR_PIPE_CONNECTED {
				connected = true
			} else if e == win.ERROR_IO_PENDING {
				hs := [2]win.HANDLE{ev, srv.stop}
				w := win.WaitForMultipleObjects(2, &hs[0], false, win.INFINITE)
				if w != win.WAIT_OBJECT_0 {
					win_CancelIoEx(cur, &ov)
					n: win.DWORD
					win.GetOverlappedResult(cur, &ov, &n, true)
					win.CloseHandle(cur)
					return 0
				}
				n: win.DWORD
				connected = bool(win.GetOverlappedResult(cur, &ov, &n, true))
			}
		}

		// Create the next pipe instance immediately so another client can connect.
		next: win.HANDLE = win.INVALID_HANDLE_VALUE
		for {
			h, _ := create_pipe_instance(raw_data(srv.wname), false)
			if h != win.INVALID_HANDLE_VALUE {
				next = h
				break
			}
			if win.WaitForSingleObject(srv.stop, 500) == win.WAIT_OBJECT_0 {
				win.CloseHandle(cur)
				return 0
			}
		}
		client_pipe := cur
		cur = next

		if !connected {
			win.CloseHandle(client_pipe)
			continue
		}
		a, b, ok := sock_pair()
		if !ok {
			win.CloseHandle(client_pipe)
			continue
		}
		if !bridge_start(client_pipe, b) {
			win.CloseHandle(client_pipe)
			win.closesocket(a)
			win.closesocket(b)
			continue
		}
		sync.mutex_lock(&srv.mu)
		append(&srv.queue, a)
		sync.mutex_unlock(&srv.mu)
		one := u8(1)
		if win.send(srv.poke, &one, 1, 0) <= 0 {
			win.CloseHandle(cur)
			return 0
		}
	}
}

local_server_listen :: proc(path: string) -> (^Local_Server, Sock, Listen_Error) {
	winsock_init()
	pname := win_pipe_name(path)
	wraw := win.utf8_to_utf16(pname, context.temp_allocator)
	wname := make([]u16, len(wraw) + 1)
	copy(wname, wraw)
	wname[len(wraw)] = 0
	first, err := create_pipe_instance(raw_data(wname), true)
	if first == win.INVALID_HANDLE_VALUE {
		delete(wname)
		if err == win.ERROR_ACCESS_DENIED do return nil, INVALID_SOCK, .Already_Running
		return nil, INVALID_SOCK, .Bind
	}
	notify, poke, ok := sock_pair()
	if !ok {
		win.CloseHandle(first)
		delete(wname)
		return nil, INVALID_SOCK, .Socket
	}
	stop := win.CreateEventW(nil, true, false, nil)
	if stop == nil {
		win.CloseHandle(first)
		win.closesocket(notify)
		win.closesocket(poke)
		delete(wname)
		return nil, INVALID_SOCK, .Socket
	}
	srv := new(Local_Server)
	srv^ = Local_Server {
		wname      = wname,
		first_pipe = first,
		stop       = stop,
		poke       = poke,
	}
	th := win.CreateThread(nil, 0, pipe_server_proc, srv, 0, nil)
	if th == nil {
		win.CloseHandle(first)
		win.CloseHandle(stop)
		win.closesocket(notify)
		win.closesocket(poke)
		delete(wname)
		free(srv)
		return nil, INVALID_SOCK, .Listen
	}
	srv.thread = th
	return srv, notify, .None
}

local_server_accept :: proc(ls: ^Local_Server, lfd: Sock) -> (Sock, bool) {
	if ls == nil do return INVALID_SOCK, false
	// Drain one notification byte from notify socket (non-blocking)
	b: [1]u8
	win.recv(lfd, &b[0], 1, 0)
	sync.mutex_lock(&ls.mu)
	defer sync.mutex_unlock(&ls.mu)
	if len(ls.queue) == 0 do return INVALID_SOCK, false
	s := ls.queue[0]
	ordered_remove(&ls.queue, 0)
	return s, true
}

local_server_destroy :: proc(ls: ^Local_Server) {
	if ls == nil do return
	win.SetEvent(ls.stop)
	win.closesocket(ls.poke)
	if ls.thread != nil {
		win.WaitForSingleObject(ls.thread, 2000)
		win.CloseHandle(ls.thread)
	}
	win.CloseHandle(ls.stop)
	sync.mutex_lock(&ls.mu)
	for s in ls.queue do win.closesocket(s)
	delete(ls.queue)
	sync.mutex_unlock(&ls.mu)
	delete(ls.wname)
	free(ls)
}

// ---------------------------------------------------------------- async DNS resolve (fleet)

MAX_RESOLVE_ADDRS :: 8

Sock_Addr :: struct {
	storage: [128]u8,
	len:     c.int,
	fam:     c.int,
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
	winsock_init()
	if len(host) >= 256 || len(port) >= 16 do return nil
	r := new(Resolve)
	if r == nil do return nil
	copy(r.host[:], host)
	copy(r.port[:], port)
	th := win.CreateThread(nil, 0, resolve_run, r, 0, nil)
	if th == nil {
		resolve_lookup(r)
		sync.atomic_store(&r.state, RES_DONE)
		return r
	}
	win.CloseHandle(th)
	return r
}

@(private = "file")
resolve_lookup :: proc "contextless" (r: ^Resolve) {
	hints: win.ADDRINFOA
	hints.ai_socktype = win.SOCK_STREAM
	hints.ai_protocol = win.IPPROTO_TCP
	res: ^win.ADDRINFOA
	if win.getaddrinfo(cstring(&r.host[0]), cstring(&r.port[0]), &hints, &res) != 0 do return
	defer win.freeaddrinfo(res)
	for ai := res; ai != nil; ai = ai.ai_next {
		if r.n == MAX_RESOLVE_ADDRS do break
		if ai.ai_addr == nil || int(ai.ai_addrlen) > size_of(r.addrs[0].storage) do continue
		r.addrs[r.n] = {}
		src := ([^]u8)(ai.ai_addr)[:ai.ai_addrlen]
		dst := r.addrs[r.n].storage[:ai.ai_addrlen]
		for b, k in src do dst[k] = b
		r.addrs[r.n].len = c.int(ai.ai_addrlen)
		r.addrs[r.n].fam = ai.ai_family
		r.n += 1
	}
}

@(private = "file")
resolve_run :: proc "system" (arg: rawptr) -> win.DWORD {
	context = runtime.default_context()
	r := (^Resolve)(arg)
	resolve_lookup(r)
	if _, ok := sync.atomic_compare_exchange_strong(&r.state, RES_RUNNING, RES_DONE); !ok do free(r)
	return 0
}

resolve_abandon :: proc(r: ^Resolve) {
	if _, ok := sync.atomic_compare_exchange_strong(&r.state, RES_RUNNING, RES_ABANDONED); !ok do free(r)
}

resolve_free :: proc(r: ^Resolve) {
	free(r)
}

sock_connect_addr_nb :: proc(a: ^Sock_Addr) -> (fd: Sock, connected: bool, in_progress: bool, ok: bool) {
	winsock_init()
	s := win.socket(a.fam, win.SOCK_STREAM, win.IPPROTO_TCP)
	if s == INVALID_SOCK do return INVALID_SOCK, false, false, false
	sock_set_nonblock(s, true)
	if win.connect(s, (^win.SOCKADDR_STORAGE_LH)(&a.storage[0]), a.len) == 0 {
		sock_set_nonblock(s, false)
		return s, true, false, true
	}
	e := win.WSAGetLastError()
	if e != win.WSAEWOULDBLOCK && e != win.WSAEINPROGRESS {
		win.closesocket(s)
		return INVALID_SOCK, false, false, false
	}
	return s, false, true, true
}

tcp_listen_ephemeral :: proc() -> (fd: Sock, port: u16, ok: bool) {
	winsock_init()
	lfd := win.socket(win.AF_INET, win.SOCK_STREAM, win.IPPROTO_TCP)
	if lfd == INVALID_SOCK do return INVALID_SOCK, 0, false
	sa: win.sockaddr_in
	sa.sin_family = u16(win.AF_INET)
	sa.sin_addr.s_addr = 0x0100007f // 127.0.0.1
	if win.bind(lfd, (^win.SOCKADDR_STORAGE_LH)(&sa), size_of(sa)) != 0 || win.listen(lfd, 4) != 0 {
		win.closesocket(lfd)
		return INVALID_SOCK, 0, false
	}
	sl: c.int = size_of(sa)
	if win.getsockname(lfd, (^win.SOCKADDR_STORAGE_LH)(&sa), &sl) != 0 {
		win.closesocket(lfd)
		return INVALID_SOCK, 0, false
	}
	return lfd, u16(sa.sin_port), true
}

sockaddr_loopback_v4 :: proc(port: u16) -> Sock_Addr {
	sa: win.sockaddr_in
	sa.sin_family = u16(win.AF_INET)
	sa.sin_port = u16be(port)
	sa.sin_addr.s_addr = 0x0100007f
	r: Sock_Addr
	copy(r.storage[:size_of(sa)], ([^]u8)(&sa)[:size_of(sa)])
	r.len = size_of(sa)
	r.fam = win.AF_INET
	return r
}

sockaddr_loopback_v6 :: proc(port: u16) -> Sock_Addr {
	sa: win.sockaddr_in6
	sa.sin6_family = u16(win.AF_INET6)
	sa.sin6_port = u16be(port)
	sa.sin6_addr.s6_addr[15] = 1
	r: Sock_Addr
	copy(r.storage[:size_of(sa)], ([^]u8)(&sa)[:size_of(sa)])
	r.len = size_of(sa)
	r.fam = win.AF_INET6
	return r
}

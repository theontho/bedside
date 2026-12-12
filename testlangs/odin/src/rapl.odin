#+build linux
// CPU package power from RAPL: the powercap files when readable, else the
// privileged vitals-rapl helper over a pipe (protocol in PROTOCOL.md).
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

foreign import rapl_libc "system:c"
@(default_calling_convention = "c")
foreign rapl_libc {
	@(link_name = "readlink") lx_readlink :: proc(path: cstring, buf: [^]u8, n: c.size_t) -> c.ssize_t ---
}

Rapl_Mode :: enum {
	none,
	direct,
	helper,
}

Rapl :: struct {
	mode:    Rapl_Mode,
	fds:     [2]posix.FD,
	max:     [2]u64,
	pid:     posix.pid_t,
	to:      posix.FD,
	from:    posix.FD,
	legacy:  bool,
	prev:    [2]Maybe(u64),
	prev_ns: u64,
	problem: string,
}

@(private = "file")
ZONE_E := [2]string{"/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"}
@(private = "file")
ZONE_M := [2]string{"/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"}

rapl_init :: proc(r: ^Rapl) {
	r.fds = {-1, -1}
	r.pid = -1
	r.to = -1
	r.from = -1
	if !exists(ZONE_E[0]) {
		r.problem = "no RAPL powercap zone"
		return
	}
	buf: [32]u8
	for i in 0 ..< 2 {
		if s, ok := read_small(ZONE_M[i], buf[:]); ok do r.max[i], _ = px_u64(s)
	}
	if fd, err := open_read(ZONE_E[0]); err == .None {
		tmp: [32]u8
		if _, e2 := pread_all(fd, tmp[:]); e2 == .None {
			r.fds[0] = fd
			fd1, e3 := open_read(ZONE_E[1])
			r.fds[1] = e3 == .None ? fd1 : -1
			r.mode = .direct
			return
		}
		fd_close(fd)
	}
	rapl_spawn_helper(r)
}

@(private = "file")
rapl_spawn_helper :: proc(r: ^Rapl) {
	self_buf: [1024]u8
	paths: [2]string
	n := lx_readlink("/proc/self/exe", &self_buf[0], len(self_buf) - 1)
	if n > 0 {
		exe := string(self_buf[:n])
		if slash := strings.last_index_byte(exe, '/'); slash >= 0 do paths[0] = tprintf("%s/vitals-rapl", exe[:slash])
	}
	paths[1] = "/usr/local/bin/vitals-rapl"
	for p in paths {
		if len(p) == 0 do continue
		if posix.access(cz(p), {.X_OK}) != .OK do continue
		if rapl_try_helper(r, p) do return
	}
	r.problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)"
}

@(private = "file")
rapl_try_helper :: proc(r: ^Rapl, path: string) -> bool {
	p_in, p_out: [2]posix.FD
	if posix.pipe(&p_in) != .OK do return false
	if posix.pipe(&p_out) != .OK {
		posix.close(p_in[0])
		posix.close(p_in[1])
		return false
	}
	for fd in ([4]posix.FD{p_in[0], p_in[1], p_out[0], p_out[1]}) do sock_set_cloexec(fd)
	cpath := cz(path)
	argv := [2]cstring{cpath, nil}
	envp := [1]cstring{nil}
	pid := posix.fork()
	if pid < 0 {
		for fd in ([4]posix.FD{p_in[0], p_in[1], p_out[0], p_out[1]}) do posix.close(fd)
		return false
	}
	if pid == 0 {
		posix.dup2(p_in[0], 0)
		posix.dup2(p_out[1], 1)
		devnull := posix.open("/dev/null", {.WRONLY})
		if devnull >= 0 {
			posix.dup2(devnull, 2)
			if devnull > 2 do posix.close(devnull)
		}
		for fd in ([4]posix.FD{p_in[0], p_in[1], p_out[0], p_out[1]}) {
			if fd > 2 do posix.close(fd)
		}
		posix.execve(cpath, &argv[0], &envp[0])
		posix._exit(127)
	}
	posix.close(p_in[0])
	posix.close(p_out[1])
	r.pid = pid
	r.to = p_in[1]
	r.from = p_out[0]
	line: [128]u8
	first, ok := rapl_read_line(r, line[:])
	if !ok {
		rapl_stop_helper(r)
		return false
	}
	if _, okn := px_u64(first); !okn {
		rapl_stop_helper(r)
		return false
	}
	// probe the extended request; a legacy helper answers with one number
	resp, ok2 := rapl_request(r, line[:])
	if !ok2 {
		rapl_stop_helper(r)
		return false
	}
	count := 0
	f := resp
	for _ in px_field(&f) do count += 1
	r.legacy = count < 4
	r.mode = .helper
	return true
}

@(private = "file")
rapl_read_line :: proc(r: ^Rapl, buf: []u8) -> (string, bool) {
	n := 0
	for n < len(buf) {
		pfd := [1]posix.pollfd{{fd = r.from, events = {.IN}}}
		if posix.poll(&pfd[0], 1, 500) <= 0 do return "", false
		room := len(buf) - n
		k := posix.read(r.from, raw_data(buf[n:]), c.size_t(room))
		if k <= 0 do return "", false
		n += int(k)
		if nl := strings.index_byte(string(buf[:n]), '\n'); nl >= 0 do return strings.trim(string(buf[:nl]), " \r"), true
	}
	return "", false
}

@(private = "file")
rapl_request :: proc(r: ^Rapl, buf: []u8) -> (string, bool) {
	if write_all(r.to, transmute([]u8)string("z\n")) != .None do return "", false
	return rapl_read_line(r, buf)
}

@(private = "file")
rapl_stop_helper :: proc(r: ^Rapl) {
	if r.to >= 0 do posix.close(r.to)
	if r.from >= 0 do posix.close(r.from)
	r.to = -1
	r.from = -1
	if r.pid > 0 {
		posix.kill(r.pid, .SIGTERM)
		st: c.int = 0
		posix.waitpid(r.pid, &st, {})
	}
	r.pid = -1
	r.mode = .none
}

rapl_destroy :: proc(r: ^Rapl) {
	if r.mode == .helper do rapl_stop_helper(r)
	for fd in r.fds do if fd >= 0 do posix.close(fd)
}

// Current (pkg, core) energy counters in microjoules.
@(private = "file")
rapl_read :: proc(r: ^Rapl) -> [2]Maybe(u64) {
	out: [2]Maybe(u64)
	switch r.mode {
	case .none:
	case .direct:
		buf: [32]u8
		for i in 0 ..< 2 {
			if r.fds[i] < 0 do continue
			s, err := pread_all(r.fds[i], buf[:])
			if err != .None do continue
			if v, ok := px_u64(strings.trim(string(s), " \n")); ok do out[i] = v
		}
	case .helper:
		line: [128]u8
		resp, ok := rapl_request(r, line[:])
		if !ok {
			rapl_stop_helper(r)
			r.problem = "vitals-rapl helper stopped answering"
			return out
		}
		f := resp
		next :: proc(f: ^string) -> string {
			s, ok := px_field(f)
			return ok ? s : "-"
		}
		if v, okv := px_u64(next(&f)); okv do out[0] = v
		if !r.legacy {
			if v, okv := px_u64(next(&f)); okv do out[1] = v
			m0, _ := px_u64(next(&f))
			m1, _ := px_u64(next(&f))
			if r.max[0] == 0 do r.max[0] = m0
			if r.max[1] == 0 do r.max[1] = m1
		}
	}
	return out
}

// Watts for (pkg, core) since the previous call.
rapl_watts :: proc(r: ^Rapl, now_ns: u64) -> [2]Maybe(f64) {
	e := rapl_read(r)
	out: [2]Maybe(f64)
	dt := f64(now_ns - r.prev_ns) / 1e9
	for i in 0 ..< 2 {
		cur, okc := e[i].?
		p, okp := r.prev[i].?
		if okc && okp && dt > 0.05 {
			d := wrap_delta(cur, p, r.max[i])
			out[i] = f64(d) / 1e6 / dt
		}
		r.prev[i] = e[i]
	}
	r.prev_ns = now_ns
	return out
}

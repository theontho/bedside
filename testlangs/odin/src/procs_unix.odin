#+build linux, darwin
// Unix (Linux + macOS) process scanning, user lookup, and subprocess capture.
package vitals

import "core:c"
import "core:strings"
import "core:sys/posix"

@(private = "file")
Passwd :: struct {
	name: cstring,
}

foreign import procs_libc "system:c"
@(default_calling_convention = "c")
foreign procs_libc {
	@(link_name = "getpwuid") procs_getpwuid :: proc(uid: u32) -> ^Passwd ---
}

// uid -> user name, cached (getpwuid once per uid).
@(private = "file")
user_name :: proc(s: ^Proc_Scanner, uid: u32) -> string {
	if v, ok := s.users[uid]; ok do return strings.clone(string(cstring(raw_data(v[:]))), context.temp_allocator)
	v: [24]u8
	if pw := procs_getpwuid(uid); pw != nil && pw.name != nil {
		k := utf8_prefix(string(pw.name), len(v) - 1)
		copy(v[:], k)
	} else {
		k := tprintf("%d", uid)
		copy(v[:len(v) - 1], k)
	}
	s.users[uid] = v
	return strings.clone(string(cstring(raw_data(v[:]))), context.temp_allocator)
}

procs_init_os :: proc(s: ^Proc_Scanner, root: cstring) {
	when IS_LINUX {
		s.proc_fd = FD(posix.open(root, {.DIRECTORY, .CLOEXEC}))
		ps := posix.sysconf(._PAGESIZE)
		if ps > 0 do s.page = u64(ps)
		// room for a stat fd per process: raise the soft limit toward the
		// hard one, and leave 512 for clients and collectors
		rl: posix.rlimit
		if posix.getrlimit(.NOFILE, &rl) == .OK {
			want := min(rl.rlim_max, 16384)
			if rl.rlim_cur < want {
				rl.rlim_cur = want
				posix.setrlimit(.NOFILE, &rl)
				posix.getrlimit(.NOFILE, &rl)
			}
			s.fd_budget = int(sat_sub_u64(u64(min(rl.rlim_cur, 16384)), 512))
		}
	}
	when IS_MACOS {
		tb: Timebase_Info
		if mach_timebase_info(&tb) == 0 && tb.denom > 0 {
			s.tb_num = u64(tb.numer)
			s.tb_den = u64(tb.denom)
		}
		s.net_ok = posix.access("/usr/bin/nettop", {.X_OK}) == .OK
	}
}

procs_scan_os :: proc(s: ^Proc_Scanner, dt: f64, cpu_w: Maybe(f64)) {
	when IS_LINUX do scan_linux(s, dt, cpu_w)
	when IS_MACOS do scan_mac(s, dt)
}

procs_after_scan_os :: proc(s: ^Proc_Scanner, now_ns: u64) {
	when IS_MACOS {
		if now_ns < s.net_until && sat_sub_u64(now_ns, s.net_last) >= 4900 * 1_000_000 do sample_net(s, now_ns)
		if len(s.net_rates) > 0 && now_ns < s.net_until {
			for &p in s.list {
				if r, ok := s.net_rates[p.pid]; ok {
					p.rx = r[0]
					p.tx = r[1]
				}
			}
		}
	}
}

procs_want_net_os :: proc(s: ^Proc_Scanner, now_ns: u64) {
	when IS_MACOS {
		if !s.net_ok do return
		was := now_ns < s.net_until
		s.net_until = now_ns + 10_000_000_000
		if !was {
			s.net_last = 0
			sample_net(s, now_ns)
		}
	}
}

procs_row_extra :: proc(s: ^Proc_Scanner, p: ^Proc_Info, want_args: bool, ab: []u8) -> (user: string, args: string) {
	when IS_LINUX {
		sb: [2048]u8
		pb: [48]u8
		if t, ok := read_at(s.proc_fd, proc_path(pb[:], tprintf("%d", p.pid), "/status"), sb[:], true); ok {
			if uid, oku := parse_status_uid(string(t)); oku do user = user_name(s, uid)
		}
		if want_args {
			cb: [512]u8
			if t, ok := read_at(s.proc_fd, proc_path(pb[:], tprintf("%d", p.pid), "/cmdline"), cb[:], false); ok do args = proc_cmdline(t, ab)
		}
	}
	when IS_MACOS {
		nb: [64]u8
		k := proc_name(c.int(p.pid), &nb[0], len(nb))
		if k > 0 do proc_set_name(p, string(nb[:k]))
		si: Bsd_Short_Info
		if proc_pidinfo(c.int(p.pid), 13, 0, &si, size_of(Bsd_Short_Info)) == size_of(Bsd_Short_Info) {
			user = user_name(s, si.uid)
			if p.name_len == 0 do proc_set_name(p, string(cstring(raw_data(si.comm[:]))))
		}
		if want_args {
			// the argument area includes the environment: it can be far
			// over a page, and a short buffer fails the call
			if len(s.args_buf) == 0 do s.args_buf = make([]u8, 256 * 1024)
			ln := uint(len(s.args_buf))
			mib := [3]c.int{1, 49, c.int(p.pid)} // CTL_KERN, KERN_PROCARGS2
			if sysctl(&mib[0], 3, raw_data(s.args_buf), &ln, nil, 0) == 0 do args = proc_args2(s.args_buf[:ln], ab)
		}
	}
	return user, args
}

// "<a><b>" as a C string in pb (no allocation); "" when it does not fit.
@(private = "file")
proc_path :: proc(pb: []u8, a: string, b: string) -> cstring {
	n := len(a) + len(b)
	if n + 1 > len(pb) do return ""
	copy(pb, a)
	copy(pb[len(a):], b)
	pb[n] = 0
	return cstring(raw_data(pb))
}

// Read a file under /proc. once: files generated whole on each read (see
// pread_once); cmdline is read from the process's memory and keeps pread_all.
@(private = "file")
read_at :: proc(dirfd: FD, path: cstring, buf: []u8, once: bool) -> ([]u8, bool) {
	if dirfd < 0 || len(path) == 0 do return nil, false
	fd := posix.openat(posix.FD(dirfd), path, {.CLOEXEC})
	if fd < 0 do return nil, false
	defer posix.close(fd)
	t: []u8
	err: Error
	if once do t, err = pread_once(FD(fd), buf)
	else do t, err = pread_all(FD(fd), buf)
	return t, err == .None
}

when IS_LINUX {
	@(private = "file")
	read_io :: proc(s: ^Proc_Scanner, old: ^Proc_Prev, name: string, keep: ^FD, buf: []u8) -> ([]u8, bool) {
		if old != nil && old.io_fd >= 0 {
			fd := old.io_fd
			old.io_fd = INVALID_FD
			if t, err := pread_once(fd, buf); err == .None {
				keep^ = fd
				return t, true
			}
			fd_close(fd)
			s.open_fds = max(s.open_fds - 1, 0)
		}
		pb: [48]u8
		z := proc_path(pb[:], name, "/io")
		if len(z) == 0 do return nil, false
		fd := FD(posix.openat(posix.FD(s.proc_fd), z, {.CLOEXEC}))
		if fd < 0 do return nil, false
		t, err := pread_once(fd, buf)
		if err != .None {
			fd_close(fd)
			return nil, false
		}
		if old != nil && s.open_fds < s.fd_budget {
			keep^ = fd
			s.open_fds += 1
		} else {
			fd_close(fd)
		}
		return t, true
	}

	@(private = "file")
	scan_linux :: proc(s: ^Proc_Scanner, dt: f64, cpu_w: Maybe(f64)) {
		if s.proc_fd < 0 do return
		d := posix.opendir(s.root)
		if d == nil do return
		defer posix.closedir(d)
		total_dticks: u64 = 0
		buf: [1024]u8
		for {
			ent := posix.readdir(d)
			if ent == nil do break
			name := string(cstring(raw_data(ent.d_name[:])))
			if len(name) == 0 || name[0] < '0' || name[0] > '9' do continue
			pid64, okp := parse_int(name)
			if !okp || pid64 > i64(max(i32)) do continue
			pid := i32(pid64)
			oldp, has_old := &s.prev[pid]
			fd: FD = INVALID_FD
			text: []u8
			have := false
			if o := oldp; has_old && o.stat_fd >= 0 {
				fd = o.stat_fd
				o.stat_fd = INVALID_FD
				t, err := pread_once(fd, buf[:])
				if err == .None {
					text = t
					have = true
				} else {
					fd_close(fd)
					s.open_fds = max(s.open_fds - 1, 0)
					fd = INVALID_FD
				}
			}
			if !have {
				pb: [48]u8
				z := proc_path(pb[:], name, "/stat")
				if len(z) == 0 do continue
				fd = FD(posix.openat(posix.FD(s.proc_fd), z, {.CLOEXEC}))
				if fd < 0 do continue
				t, err := pread_once(fd, buf[:])
				if err == .None {
					text = t
					have = true
				}
				if !have || s.open_fds >= s.fd_budget {
					fd_close(fd)
					fd = INVALID_FD
				} else {
					s.open_fds += 1
				}
			}
			if !have do continue
			st, okst := parse_proc_stat(string(text))
			if !okst {
				if fd >= 0 {
					fd_close(fd)
					s.open_fds = max(s.open_fds - 1, 0)
				}
				continue
			}
			p := Proc_Info {
				pid = pid,
				mem = st.rss_pages * s.page,
			}
			proc_set_name(&p, st.comm)
			old: Proc_Prev
			if has_old do old = oldp^
			same := has_old && old.start == st.start
			np := Proc_Prev {
				start   = st.start,
				cpu     = st.ticks,
				stat_fd = fd,
				io_fd   = INVALID_FD,
			}
			if same && dt > 0 {
				dtk := sat_sub_u64(st.ticks, old.cpu)
				total_dticks += dtk
				p.cpu = f32(f64(dtk) / 100.0 / dt * 100)
			}
			idle := same && st.ticks == old.cpu && !old.io_denied
			if idle {
				np.rd = old.rd
				np.wr = old.wr
				np.io_denied = old.io_denied
				np.io_fd = old.io_fd
				oldp.io_fd = INVALID_FD
				if dt > 0 && np.rd != nil {
					p.rd = 0
					p.wr = 0
				}
			} else if !(same && old.io_denied) {
				ib: [512]u8
				if io_text, ok := read_io(s, same ? oldp : nil, name, &np.io_fd, ib[:]); ok {
					if io, okio := parse_proc_io(string(io_text)); okio {
						np.rd = io[0]
						np.wr = io[1]
						if same && dt > 0 {
							r0, ok0 := old.rd.?
							w0, ok1 := old.wr.?
							if ok0 && ok1 {
								p.rd = f64(sat_sub_u64(io[0], r0)) / dt
								p.wr = f64(sat_sub_u64(io[1], w0)) / dt
							}
						}
					}
				} else {
					np.io_denied = true
				}
			} else {
				np.io_denied = true
			}
			s.next[pid] = np
			append(&s.list, p)
		}
		if w, okw := cpu_w.?; okw && total_dticks > 0 && dt > 0 {
			for &p in s.list {
				old, ok1 := s.prev[p.pid]
				cur, ok2 := s.next[p.pid]
				if !ok1 || !ok2 || old.start != cur.start do continue
				share := f64(sat_sub_u64(cur.cpu, old.cpu)) / f64(total_dticks)
				p.watts = f32(share * w)
			}
		}
	}
}

when IS_MACOS {
	@(private = "file")
	scan_mac :: proc(s: ^Proc_Scanner, dt: f64) {
		pids := list_all_pids(&s.pids)
		ri: Rusage_V6
		for pid in pids {
			if pid <= 0 do continue
			energy_ok := true
			if proc_pid_rusage(pid, 6, &ri) != 0 {
				energy_ok = false
				if s.v6_ok || proc_pid_rusage(pid, 4, &ri) != 0 {
					s.unreadable += 1
					continue
				}
			}
			if energy_ok do s.v6_ok = true
			cpu_ns := mul_div_u64(sat_add_u64(ri.f[0], ri.f[1]), s.tb_num, s.tb_den)
			energy: Maybe(u64)
			if energy_ok && ri.f[40] > 0 {
				energy = ri.f[40]
			} else if ri.f[31] > 0 {
				energy = ri.f[31]
			}
			p := Proc_Info {
				pid = i32(pid),
				mem = ri.f[7],
			}
			np := Proc_Prev {
				start   = ri.f[8],
				cpu     = cpu_ns,
				rd      = ri.f[16],
				wr      = ri.f[17],
				energy  = energy,
				stat_fd = INVALID_FD,
				io_fd   = INVALID_FD,
			}
			if old, ok := s.prev[i32(pid)]; ok && old.start == np.start && dt > 0 {
				p.cpu = f32(f64(sat_sub_u64(cpu_ns, old.cpu)) / 1e9 / dt * 100)
				r0, _ := old.rd.?
				w0, _ := old.wr.?
				p.rd = f64(sat_sub_u64(ri.f[16], r0)) / dt
				p.wr = f64(sat_sub_u64(ri.f[17], w0)) / dt
				if e, oke := energy.?; oke {
					if e0, oke0 := old.energy.?; oke0 do p.watts = f32(f64(sat_sub_u64(e, e0)) / 1e9 / dt)
				}
			}
			s.next[i32(pid)] = np
			append(&s.list, p)
		}
	}

	@(private = "file")
	mul_div_u64 :: proc(a, num, den: u64) -> u64 {
		if den == 0 do return 0
		r := u128(a) * u128(num) / u128(den)
		return r > u128(max(u64)) ? max(u64) : u64(r)
	}

	@(private = "file")
	sample_net :: proc(s: ^Proc_Scanner, now_ns: u64) {
		if !s.net_ok do return
		dt: f64 = s.net_last > 0 ? f64(now_ns - s.net_last) / 1e9 : 0
		s.net_last = now_ns
		out := make([dynamic]u8, context.temp_allocator)
		if !run_capture({"/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"}, &out, 1500) do return
		cur: map[i32][2]u64
		clear(&s.net_rates)
		it := string(out[:])
		for line in strings.split_iterator(&it, "\n") {
			pid, rx, tx, ok := parse_nettop_line(line)
			if !ok do continue
			cur[pid] = {rx, tx}
			if dt > 0 {
				if p, okp := s.net_prev[pid]; okp do s.net_rates[pid] = {f64(sat_sub_u64(rx, p[0])) / dt, f64(sat_sub_u64(tx, p[1])) / dt}
			}
		}
		delete(s.net_prev)
		s.net_prev = cur
	}
}

// Run a program (no shell) and collect its stdout, waiting at most ms.
run_capture :: proc(argv: []string, out: ^[dynamic]u8, ms: u64) -> bool {
	p: [2]posix.FD
	if posix.pipe(&p) != .OK do return false
	av := make([]cstring, len(argv) + 1, context.temp_allocator)
	for a, i in argv do av[i] = cz(a)
	envp := [1]cstring{nil}
	pid := posix.fork()
	if pid < 0 {
		posix.close(p[0])
		posix.close(p[1])
		return false
	}
	if pid == 0 {
		posix.dup2(p[1], 1)
		devnull := posix.open("/dev/null", {.RDWR})
		if devnull >= 0 {
			posix.dup2(devnull, 0)
			posix.dup2(devnull, 2)
		}
		posix.execve(av[0], raw_data(av), raw_data(envp[:]))
		posix._exit(127)
	}
	posix.close(p[1])
	defer posix.close(p[0])
	deadline := mono_ns() + ms * 1_000_000
	buf: [8192]u8
	for {
		now := mono_ns()
		if now >= deadline do break
		pfd := [1]posix.pollfd{{fd = p[0], events = {.IN}}}
		if posix.poll(&pfd[0], 1, c.int((deadline - now) / 1_000_000 + 1)) <= 0 do break
		n := posix.read(p[0], &buf[0], len(buf))
		if n <= 0 do break
		append(out, ..buf[:n])
		if len(out) > 4 << 20 do break
	}
	st: c.int
	if posix.waitpid(pid, &st, {.NOHANG}) == 0 {
		posix.kill(pid, .SIGKILL)
		posix.waitpid(pid, &st, {})
	}
	return true
}

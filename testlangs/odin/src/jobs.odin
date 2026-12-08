#+build linux, darwin
// Per-job tracking for agent-coord leases. Port of jobs.zig.
//
// Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
// user manager (agent-coord-<lease>-<pid>.scope and the leases'
// run_unit/unit services), map them to lease id, label and requester from
// agent-coord's state.json (read-only), and sample cpu.stat,
// memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
//
// macOS (no cgroups), every 2 s: read state.json when it changed, take one
// process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's process
// tree from its pid (jobs_tree.odin), summing proc_pid_rusage: CPU time (own
// plus reaped children), phys_footprint, disk bytes and ri_energy_nj.
// Pressure and GPU fields are unavailable there (null in the JSON).
//
// Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
// jobs/<YYYY-MM>.jsonl when the job ends.
package vitals

import "core:c"
import "core:encoding/json"
import "core:slice"
import "core:strconv"
import "core:strings"
import "core:sys/posix"
import vmem "core:mem/virtual"

JOB_INTERVAL :: 2
JOB_BLOCK_SLOTS :: 150 // 5 minutes per block
@(private = "file")
GPU_EVERY :: 10
@(private = "file")
MAX_JOBS :: 64
@(private = "file")
NS :: 11

JOB_SERIES_NAMES := [NS]string{"cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"}
JOB_SERIES_SCALES := [NS]u32{100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10}

@(private = "file")
S_CPU :: 0
@(private = "file")
S_CPU_SYS :: 1
@(private = "file")
S_MEM :: 2
@(private = "file")
S_IO_R :: 3
@(private = "file")
S_IO_W :: 4
@(private = "file")
S_PSI_CPU :: 5
@(private = "file")
S_VRAM :: 8
@(private = "file")
S_SM :: 9
@(private = "file")
S_W :: 10

// Fixed-size string (Zig Str: truncates at 96 bytes).
Job_Str :: struct {
	buf: [96]u8,
	n:   int,
}

@(private = "file")
str_set :: proc(s: ^Job_Str, v: string) {
	s.n = min(len(v), len(s.buf))
	copy(s.buf[:s.n], v[:s.n])
}

@(private = "file")
str_get :: #force_inline proc(s: ^Job_Str) -> string {
	return string(s.buf[:s.n])
}

Job_Lease :: struct {
	id, agent, label, repo, run_unit, unit: Job_Str,
	cores, mem:                             f64,
	gpu_lock:                               bool,
	locks:                                  Job_Str,
	granted:                                f64,
	pid:                                    i64, // macOS: root of the job's process tree (0: none)
}

@(private = "file")
Job :: struct {
	lease:        Job_Lease,
	unit:         Job_Str,
	fds:          [8]posix.FD, // cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
	start:        i64,
	seen_start:   i64,
	last_seen:    i64,
	prev_cpu:     Maybe(Px_Cpu_Stat),
	prev_io:      Maybe([2]u64),
	prev_psi:     [3]Maybe(u64),
	prev_ns:      u64,
	cpu:          Px_Cpu_Stat,
	io:           [2]u64,
	psi_us:       [3]u64,
	psi_base:     [3]Maybe(u64),
	cpu_base:     Maybe(Px_Cpu_Stat),
	io_base:      Maybe([2]u64),
	mem_peak:     u64,
	mem_sum:      f64,
	mem_n:        u64,
	cores_max:    f64,
	hist:         [256]u32, // cores in 0.25 steps
	vram_peak:    u64,
	sm_sum:       f64,
	sm_n:         u64,
	gpu_active_s: f64,
	e_cpu_j:      f64,
	e_gpu_j:      f64,
	vram_now:     u64,
	sm_now:       f64,
	sm_seen:      bool,
	cpu_delta_us: f64,
	block_start:  i64,
	block:        [NS][JOB_BLOCK_SLOTS]i32,
	block_used:   bool,
	last:         [NS]i64,
	spark:        [60]f32, // cores, last 2 minutes
	spark_head:   int,
	alive:        bool,
	// macOS: the lease's process tree
	tree:         ^Proc_Tree,
	tree_root:    i32,
	tree_start:   u64, // the root's start time (µs), 0 until seen
	life_base:    [2]u64, // tree CPU (ns) from before the grant
	prev_e:       Maybe(u64), // energy counter (nJ) at the previous tick
}

@(private = "file")
job_new :: proc(lease: Job_Lease, now: i64) -> ^Job {
	j := new(Job)
	j.lease = lease
	// a grant time that is missing or not a plausible time: now
	j.start = lease.granted > 0 && sane_time(sat_i64(lease.granted)) ? sat_i64(lease.granted) : now
	j.seen_start = now
	j.last_seen = now
	j.alive = true
	for &fd in j.fds do fd = -1
	for &x in j.last do x = MISSING
	nan := transmute(f32)u32(0x7fc00000)
	for &x in j.spark do x = nan
	job_clear_block(j, now - div_floor(now, JOB_INTERVAL) * JOB_INTERVAL)
	return j
}

@(private = "file")
job_clear_block :: proc(j: ^Job, start: i64) {
	j.block_start = start
	for &col in j.block do for &x in col do x = min(i32)
	j.block_used = false
}

Tracker :: struct {
	cfg:              ^Config,
	jobs:             [dynamic]^Job,
	leases:           [dynamic]Job_Lease,
	state_mtime:      i64,
	state_checked_ns: u64,
	last_tick:        i64,
	last_persist:     i64,
	last_retention:   i64,
	jobs_dir:         string,
	scratch:          Scratch,
	restored:         bool,
	using os:         Tracker_Os, // jobs_os_linux.odin, jobs_os_darwin.odin
}

tracker_init :: proc(t: ^Tracker, cfg: ^Config, col: ^Collector) -> bool {
	dir := strings.concatenate({cfg.data_dir, "/jobs"})
	if mkdirp(dir) != .None {
		delete(dir)
		return false
	}
	t^ = Tracker {
		cfg      = cfg,
		jobs_dir = dir,
		scratch  = scratch_make(),
	}
	when IS_LINUX {
		t.procs_buf = make([]Nv_Process_Info, 256)
		t.putil_buf = make([]Nv_Process_Util, 256)
	} else {
		t.tb_num, t.tb_den = 1, 1
		tb: Timebase_Info
		if mach_timebase_info(&tb) == 0 && tb.denom > 0 {
			t.tb_num = u64(tb.numer)
			t.tb_den = u64(tb.denom)
		}
	}
	return true
}

tracker_destroy :: proc(t: ^Tracker) {
	job_persist(t, now())
	for j in t.jobs {
		job_flush_block(t, j)
		job_free(j)
	}
	delete(t.jobs)
	delete(t.leases)
	scratch_destroy(&t.scratch)
	when IS_LINUX {
		delete(t.procs_buf)
		delete(t.putil_buf)
	} else {
		delete(t.raw)
		delete(t.procs)
	}
	delete(t.jobs_dir)
}

// ------------------------------------------------------------ agent-coord state

// Re-read the leases from state.json if it changed (rate-limited).
@(private = "file")
refresh_leases :: proc(t: ^Tracker, force: bool) {
	now_ns := mono_ns()
	if !force && now_ns - t.state_checked_ns < 60 * 1_000_000_000 do return
	t.state_checked_ns = now_ns
	path := tprintf("%s/state.json", t.cfg.agent_coord_dir)
	mt, okm := mtime_ns(path)
	if !okm || mt == t.state_mtime do return
	data, err := read_file(path, 64 << 20)
	if err != .None do return
	defer delete(data)
	sl, oks := leases_slice(string(data))
	if !oks do return
	arena: vmem.Arena
	if vmem.arena_init_growing(&arena) != nil do return
	defer vmem.arena_destroy(&arena)
	parsed, perr := json.parse(transmute([]u8)sl, json.Specification.JSON, false, vmem.arena_allocator(&arena))
	if perr != nil do return
	arr, oka := parsed.(json.Array)
	if !oka do return
	clear(&t.leases)
	for x in arr {
		o, oko := x.(json.Object)
		if !oko do continue
		l: Job_Lease
		str_set(&l.id, jstr(o, "id"))
		str_set(&l.agent, jstr(o, "agent"))
		str_set(&l.label, jstr(o, "label"))
		str_set(&l.repo, jstr(o, "repo"))
		str_set(&l.run_unit, jstr(o, "run_unit"))
		str_set(&l.unit, jstr(o, "unit"))
		l.cores = jnum(o, "cores")
		l.mem = jnum(o, "mem")
		l.granted = jnum(o, "granted")
		pid := jnum(o, "pid")
		l.pid = pid >= 1 && pid <= f64(max(i32)) ? i64(pid) : 0
		if lk, okl := o["locks"]; okl {
			if la, okla := lk.(json.Array); okla {
				lb: [96]u8
				n := 0
				for item in la {
					s, okstr := item.(json.String)
					if !okstr do continue
					if string(s) == "gpu" do l.gpu_lock = true
					need := len(s) + (n > 0 ? 1 : 0)
					if n + need > len(lb) do break
					if n > 0 {
						lb[n] = ','
						n += 1
					}
					copy(lb[n:], string(s))
					n += len(s)
				}
				str_set(&l.locks, string(lb[:n]))
			}
		}
		if l.id.n > 0 do append(&t.leases, l)
	}
	t.state_mtime = mt
}

@(private = "file")
find_lease :: proc(t: ^Tracker, id: string) -> (Job_Lease, bool) {
	for &l in t.leases do if str_get(&l.id) == id do return l, true
	return {}, false
}

@(private = "file")
find_lease_by_unit :: proc(t: ^Tracker, unit: string) -> (Job_Lease, bool) {
	for &l in t.leases {
		if (l.run_unit.n > 0 && str_get(&l.run_unit) == unit) || (l.unit.n > 0 && str_get(&l.unit) == unit) do return l, true
	}
	return {}, false
}

// ------------------------------------------------------------ discovery

@(private = "file")
find_job :: proc(t: ^Tracker, unit: string) -> ^Job {
	for j in t.jobs do if str_get(&j.unit) == unit do return j
	return nil
}

@(private = "file")
discover :: proc(t: ^Tracker, now: i64) {
	slices, ok := list_dir(t.cfg.cgroup_root, context.temp_allocator)
	if !ok do return
	for slice_name in slices {
		if !strings.has_suffix(slice_name, ".slice") do continue
		sdir := tprintf("%s/%s", t.cfg.cgroup_root, slice_name)
		units, oku := list_dir(sdir, context.temp_allocator)
		if !oku do continue
		for unit in units {
			is_scope := strings.has_prefix(unit, "agent-coord-L") && strings.has_suffix(unit, ".scope")
			is_service := strings.has_suffix(unit, ".service") && unit != "agent-coord.service"
			if !is_scope && !is_service do continue
			if j := find_job(t, unit); j != nil {
				j.last_seen = now
				continue
			}
			lease: Job_Lease
			if is_scope {
				rest := unit[len("agent-coord-"):]
				dash := strings.index_byte(rest, '-')
				id := dash >= 0 ? rest[:dash] : rest
				found: bool
				lease, found = find_lease(t, id)
				if !found {
					refresh_leases(t, true)
					lease, found = find_lease(t, id)
					if !found {
						lease = {}
						str_set(&lease.id, id)
					}
				}
			} else {
				found: bool
				lease, found = find_lease_by_unit(t, unit)
				if !found do continue
			}
			if len(t.jobs) >= MAX_JOBS do return
			add_job(t, lease, unit, tprintf("%s/%s", sdir, unit), now)
		}
	}
}

@(private = "file")
add_job :: proc(t: ^Tracker, lease: Job_Lease, unit: string, cdir: string, now: i64) {
	lease := lease
	// a restarted managed unit keeps its lease: reuse the finished entry
	for j in t.jobs {
		if str_get(&j.lease.id) == str_get(&lease.id) && lease.id.n > 0 {
			job_close(j)
			str_set(&j.unit, unit)
			j.alive = true
			j.prev_cpu = nil
			j.prev_io = nil
			j.prev_psi = {}
			j.cpu_base = nil
			j.io_base = nil
			j.psi_base = {}
			open_fds(j, cdir)
			return
		}
	}
	j := job_new(lease, now)
	str_set(&j.unit, unit)
	open_fds(j, cdir)
	append(&t.jobs, j)
	job_restore(t, j)
}

@(private = "file")
open_fds :: proc(j: ^Job, cdir: string) {
	files := [8]string{"cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"}
	for f, i in files {
		fd, err := open_read(tprintf("%s/%s", cdir, f))
		j.fds[i] = err == .None ? fd : -1
	}
}

@(private = "file")
job_free :: proc(j: ^Job) {
	job_close(j)
	if j.tree != nil {
		proc_tree_destroy(j.tree)
		free(j.tree)
	}
	free(j)
}

@(private = "file")
job_close :: proc(j: ^Job) {
	for &fd in j.fds {
		if fd >= 0 {
			fd_close(fd)
			fd = -1
		}
	}
}

// ------------------------------------------------------------ sampling

// Called every daemon tick (1 s); samples jobs every 2 s.
tracker_tick :: proc(t: ^Tracker, now: i64, col: ^Collector) {
	when IS_LINUX {
		tick_cgroups(t, now, col)
	} else {
		if now %% JOB_INTERVAL != 0 do return
		t.restored = true
		tick_trees(t, now)
	}
	end_tick(t, now)
}

when IS_LINUX {
@(private = "file")
tick_cgroups :: proc(t: ^Tracker, now: i64, col: ^Collector) {
	sh := &col.shared
	t.acc_busy_us += sh.busy_us
	if w, ok := sh.pkg_w.?; ok {
		t.acc_pkg_j += w * sh.dt_s
		t.acc_pkg_known = true
	}
	for i in 0 ..< NV_MAX_DEVS {
		if w, ok := sh.gpu_w[i].?; ok do t.acc_gpu_j[i] += w * sh.dt_s
	}
	if now %% JOB_INTERVAL != 0 do return
	t.restored = true
	refresh_leases(t, false)
	discover(t, now)
	now_ns := mono_ns()
	total_job_cpu: f64 = 0
	for j in t.jobs {
		if !j.alive do continue
		sample_job(t, j, now_ns)
		total_job_cpu += j.cpu_delta_us
	}
	sample_gpu(t, col, now)
	// energy apportioning
	busy := max(t.acc_busy_us, total_job_cpu)
	sm_total: f64 = 0
	lock_holders := 0
	for j in t.jobs {
		if !j.alive do continue
		if j.sm_seen do sm_total += j.sm_now
		if j.lease.gpu_lock do lock_holders += 1
	}
	gpu_j: f64 = 0
	for x in t.acc_gpu_j do gpu_j += x
	for j in t.jobs {
		if !j.alive do continue
		ej: f64 = 0
		if t.acc_pkg_known && busy > 0 do ej = t.acc_pkg_j * (j.cpu_delta_us / busy)
		eg: f64 = 0
		if sm_total > 0 {
			eg = gpu_j * (j.sm_now / sm_total)
		} else if lock_holders > 0 && j.lease.gpu_lock {
			eg = gpu_j / f64(lock_holders)
		}
		j.e_cpu_j += ej
		j.e_gpu_j += eg
		w := (ej + eg) / f64(JOB_INTERVAL)
		job_record(t, j, now, S_W, round_i64(w * 10))
		if j.vram_now > 0 || j.sm_seen {
			job_record(t, j, now, S_VRAM, i64(j.vram_now >> 20))
			job_record(t, j, now, S_SM, round_i64(j.sm_now))
		}
	}
	t.acc_busy_us = 0
	t.acc_pkg_j = 0
	t.acc_pkg_known = false
	t.acc_gpu_j = {}
}
}

// Drop finished jobs (summary line), persist and apply retention.
@(private = "file")
end_tick :: proc(t: ^Tracker, now: i64) {
	if now %% JOB_INTERVAL != 0 do return
	// finished jobs: cgroup (or process tree) gone
	i := 0
	for i < len(t.jobs) {
		j := t.jobs[i]
		if !j.alive && now - j.last_seen > 10 {
			job_finish(t, j, now)
			unordered_remove(&t.jobs, i)
			job_free(j)
		} else {
			i += 1
		}
	}
	if now - t.last_persist >= 60 {
		job_persist(t, now)
		t.last_persist = now
	}
	if now - t.last_retention >= 86400 {
		job_retention(t, now)
		t.last_retention = now
	}
}

@(private = "file")
job_read_fd :: proc(fd: posix.FD, buf: []u8) -> (string, bool) {
	if fd < 0 do return "", false
	s, err := pread_all(fd, buf)
	if err != .None do return "", false
	return string(s), true
}

@(private = "file")
sat_sub :: #force_inline proc(a, b: u64) -> u64 {
	return a > b ? a - b : 0
}

@(private = "file")
sample_job :: proc(t: ^Tracker, j: ^Job, now_ns: u64) {
	buf: [4096]u8
	dt: f64 = j.prev_ns > 0 ? f64(now_ns - j.prev_ns) / 1e9 : 0
	j.cpu_delta_us = 0
	now := now()
	cpu_text, okc := job_read_fd(j.fds[0], buf[:])
	if !okc {
		j.alive = false
		return
	}
	j.last_seen = now
	record_cpu(t, j, now, dt, px_cpu_stat(cpu_text))
	if m, ok := job_read_fd(j.fds[1], buf[:]); ok {
		if cur, okv := px_u64(strings.trim(m, " \n")); okv do record_mem(t, j, now, cur)
	}
	if m, ok := job_read_fd(j.fds[2], buf[:]); ok {
		if pk, okv := px_u64(strings.trim(m, " \n")); okv do j.mem_peak = max(j.mem_peak, pk)
	}
	if m, ok := job_read_fd(j.fds[3], buf[:]); ok do record_io(t, j, now, dt, px_io_stat(m))
	for k in 0 ..< 3 {
		text, ok := job_read_fd(j.fds[4 + k], buf[:])
		if !ok do continue
		ps := px_pressure(text)
		v, okv := ps.some_us.?
		if !okv do continue
		if j.psi_base[k] == nil do j.psi_base[k] = v
		if p, okp := j.prev_psi[k].?; okp && dt > 0 {
			job_record(t, j, now, S_PSI_CPU + k, round_i64(min(100, f64(sat_sub(v, p)) / (dt * 1e4))))
		}
		j.prev_psi[k] = v
		j.psi_us[k] = v
	}
	j.prev_ns = now_ns
}

// Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline.
@(private = "file")
record_cpu :: proc(t: ^Tracker, j: ^Job, now: i64, dt: f64, cs: Px_Cpu_Stat) {
	if j.cpu_base == nil do j.cpu_base = cs
	if p, okp := j.prev_cpu.?; okp && dt > 0 {
		d := f64(sat_sub(cs.usage_us, p.usage_us))
		j.cpu_delta_us = d
		cores := d / 1e6 / dt
		job_record(t, j, now, S_CPU, round_i64(cores * 100))
		job_record(t, j, now, S_CPU_SYS, round_i64(f64(sat_sub(cs.system_us, p.system_us)) / 1e6 / dt * 100))
		j.cores_max = max(j.cores_max, cores)
		j.hist[clamp_usize(roundf(cores * 4), 255)] += 1
		j.spark[j.spark_head] = f32(cores)
		j.spark_head = (j.spark_head + 1) % len(j.spark)
	}
	j.prev_cpu = cs
	j.cpu = cs
}

// Memory in use now (bytes): the mem series, average and peak.
@(private = "file")
record_mem :: proc(t: ^Tracker, j: ^Job, now: i64, cur: u64) {
	job_record(t, j, now, S_MEM, i64(cur >> 20))
	j.mem_sum += f64(cur)
	j.mem_n += 1
	j.mem_peak = max(j.mem_peak, cur)
}

// Cumulative disk bytes read and written: the io.r and io.w series.
@(private = "file")
record_io :: proc(t: ^Tracker, j: ^Job, now: i64, dt: f64, io: [2]u64) {
	if j.io_base == nil do j.io_base = io
	if p, okp := j.prev_io.?; okp && dt > 0 {
		job_record(t, j, now, S_IO_R, sat_i64(sig(f64(sat_sub(io[0], p[0])) / 1024 / dt, 2)))
		job_record(t, j, now, S_IO_W, sat_i64(sig(f64(sat_sub(io[1], p[1])) / 1024 / dt, 2)))
	}
	j.prev_io = io
	j.io = io
}

when IS_LINUX {
// Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup. NVML
// per-process queries cost ~1.5 ms each, so they run every 10 s and the values
// are held in between (also skipped when no job is running).
@(private = "file")
sample_gpu :: proc(t: ^Tracker, col: ^Collector, now: i64) {
	if !col.have_nv do return
	nv := &col.nv
	any_alive := false
	for j in t.jobs do any_alive = any_alive || j.alive
	if any_alive && now - t.last_gpu_query >= GPU_EVERY {
		t.last_gpu_query = now
		for j in t.jobs {
			j.vram_now = 0
			j.sm_now = 0
			j.sm_seen = false
		}
		for d in 0 ..< nv.n {
			np := nv_processes(nv, d, t.procs_buf)
			for p in t.procs_buf[:np] {
				ji, ok := job_of_pid(t, u32(p.pid))
				if !ok do continue
				if u64(p.used_gpu_memory) < (1 << 50) do t.jobs[ji].vram_now += u64(p.used_gpu_memory)
			}
			nu := nv_process_util(nv, d, t.putil_buf)
			// several samples per pid are possible: average them per pid
			ps := t.putil_buf[:nu]
			for u, k in ps {
				dup := false
				for e in ps[:k] do dup = dup || e.pid == u.pid
				if dup do continue
				sum: f64 = 0
				cnt: f64 = 0
				for e in ps[k:] {
					if e.pid == u.pid {
						sum += f64(e.sm_util)
						cnt += 1
					}
				}
				ji, ok := job_of_pid(t, u32(u.pid))
				if !ok do continue
				j := t.jobs[ji]
				j.sm_now += sum / cnt
				j.sm_seen = true
			}
		}
		for j in t.jobs do j.sm_now = min(j.sm_now, 100)
	}
	for j in t.jobs {
		if !j.alive do continue
		j.vram_peak = max(j.vram_peak, j.vram_now)
		if j.sm_seen {
			j.sm_sum += j.sm_now
			j.sm_n += 1
			if j.sm_now > 0 do j.gpu_active_s += JOB_INTERVAL
		}
	}
}

}

@(private = "file")
job_of_pid :: proc(t: ^Tracker, pid: u32) -> (int, bool) {
	b: [1024]u8
	text, ok := read_small(tprintf("/proc/%d/cgroup", pid), b[:])
	if !ok do return 0, false
	cg, okc := px_cgroup_v2_path(text)
	if !okc do return 0, false
	for j, i in t.jobs {
		if j.alive && strings.contains(cg, str_get(&j.unit)) do return i, true
	}
	return 0, false
}

when IS_MACOS {
// ------------------------------------------------------------ macOS trees

// The process table: one KERN_PROC_ALL snapshot, sorted by ppid. struct
// kinfo_proc (LP64, arm64 and x86_64) is 648 bytes; kp_proc.p_starttime
// (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560.
@(private = "file")
table_load :: proc(t: ^Tracker) -> bool {
	KP :: 648
	clear(&t.procs)
	mib := [3]c.int{1, 14, 0} // CTL_KERN, KERN_PROC, KERN_PROC_ALL
	for _ in 0 ..< 4 {
		need: uint = 0
		if len(t.raw) < 64 * KP {
			if sysctl(raw_data(mib[:]), 3, nil, &need, nil, 0) != 0 do return false
			resize(&t.raw, int(need + need / 4 + 16 * KP))
		}
		n := uint(len(t.raw))
		if sysctl(raw_data(mib[:]), 3, raw_data(t.raw), &n, nil, 0) != 0 {
			// ENOMEM: the table grew past the buffer
			need = 0
			if sysctl(raw_data(mib[:]), 3, nil, &need, nil, 0) != 0 do return false
			resize(&t.raw, max(int(need + need / 4), len(t.raw) * 2))
			continue
		}
		for i in 0 ..< int(n) / KP {
			r := raw_data(t.raw[i * KP:])
			sec := (^i64)(r)^
			usec := (^i32)(r[8:])^
			append(&t.procs, Proc_Entry{pid = (^i32)(r[40:])^, ppid = (^i32)(r[560:])^, start_us = u64(max(sec, 0)) * 1_000_000 + u64(max(usec, 0))})
		}
		proc_entries_sort(t.procs[:])
		return true
	}
	return false
}

// proc_pid_rusage: v6 for energy, v4 before macOS 14.
@(private = "file")
tree_read_usage :: proc(ctx: rawptr, pid: i32) -> (Proc_Usage, bool) {
	t := (^Tracker)(ctx)
	ri: Rusage_V6
	v6 := true
	if proc_pid_rusage(c.int(pid), 6, &ri) != 0 {
		v6 = false
		if t.v6_ok || proc_pid_rusage(c.int(pid), 4, &ri) != 0 do return {}, false
	}
	if v6 do t.v6_ok = true
	f := &ri.f
	ns := proc(x, num, den: u64) -> u64 {return (x > max(u64) / num ? max(u64) : x * num) / den}
	return Proc_Usage {
			u = ns(f[0], t.tb_num, t.tb_den),
			s = ns(f[1], t.tb_num, t.tb_den),
			cu = ns(f[10], t.tb_num, t.tb_den),
			cs = ns(f[11], t.tb_num, t.tb_den),
			rd = f[16],
			wr = f[17],
			e = v6 ? f[40] : 0,
			mem = f[7],
			has_e = v6,
		},
		true
}

@(private = "file")
job_of_lease :: proc(t: ^Tracker, id: string) -> ^Job {
	for j in t.jobs do if str_get(&j.lease.id) == id do return j
	return nil
}

@(private = "file")
tree_unit :: proc(l: ^Job_Lease) -> string {
	if l.run_unit.n > 0 do return str_get(&l.run_unit)
	if l.unit.n > 0 do return str_get(&l.unit)
	return tprintf("pid-%d", l.pid)
}

@(private = "file")
sample_tree :: proc(t: ^Tracker, j: ^Job, now: i64, now_ns: u64) {
	tr := j.tree
	if j.tree_start == 0 {
		for p in t.procs do if p.pid == j.tree_root do j.tree_start = p.start_us
		if j.tree_start == 0 {
			j.alive = false
			return
		}
	}
	if !proc_tree_sample(tr, t.procs[:], j.tree_root, j.tree_start, tree_read_usage, t) {
		j.alive = false
		return
	}
	j.last_seen = now
	dt: f64 = j.prev_ns > 0 ? f64(now_ns - j.prev_ns) / 1e9 : 0
	j.cpu_delta_us = 0
	// a root older than the grant (hold --pid of a shell): its earlier CPU time
	// is not the job's
	if j.cpu_base == nil {
		root_s := f64(j.tree_start) / 1e6
		if j.lease.granted > 0 && root_s < j.lease.granted - 2 do j.life_base = {tr.u, tr.s}
	}
	cs: Px_Cpu_Stat
	cs.user_us = sat_sub(tr.u, j.life_base[0]) / 1000
	cs.system_us = sat_sub(tr.s, j.life_base[1]) / 1000
	cs.usage_us = cs.user_us + cs.system_us
	record_cpu(t, j, now, dt, cs)
	record_mem(t, j, now, tr.mem)
	record_io(t, j, now, dt, {tr.rd, tr.wr})
	if tr.has_e {
		if pe, ok := j.prev_e.?; ok && dt > 0 {
			ej := f64(sat_sub(tr.e, pe)) / 1e9
			j.e_cpu_j += ej
			job_record(t, j, now, S_W, round_i64(ej / dt * 10))
		}
		j.prev_e = tr.e
	}
	j.prev_ns = now_ns
}

// Leases with a pid become jobs; each job's process tree is walked in one
// process table snapshot.
@(private = "file")
tick_trees :: proc(t: ^Tracker, now: i64) {
	refresh_leases(t, true)
	for j in t.jobs do j.alive = false
	want_new := false
	for &l in t.leases {
		if l.pid <= 0 do continue
		j := job_of_lease(t, str_get(&l.id))
		if j == nil {
			want_new = true
			continue
		}
		if i64(j.tree_root) != l.pid {
			// the lease's pid changed (a restarted unit or pidfile): follow the
			// new tree; the job's totals keep counting
			j.tree_root = i32(l.pid)
			j.tree_start = 0
			clear(&j.tree.members)
			str_set(&j.unit, tree_unit(&l))
		}
		j.alive = true
	}
	any := want_new
	for j in t.jobs do any = any || j.alive
	if !any || !table_load(t) do return
	// a lease becomes a job once its process is seen (a lease whose process
	// has ended is not tracked again)
	if want_new {
		for &l in t.leases {
			if l.pid <= 0 || job_of_lease(t, str_get(&l.id)) != nil do continue
			if len(t.jobs) >= MAX_JOBS do break
			seen := false
			for p in t.procs do seen = seen || i64(p.pid) == l.pid
			if !seen do continue
			j := job_new(l, now)
			str_set(&j.unit, tree_unit(&l))
			j.tree = new(Proc_Tree)
			j.tree_root = i32(l.pid)
			append(&t.jobs, j)
			job_restore(t, j)
		}
	}
	now_ns := mono_ns()
	for j in t.jobs do if j.alive do sample_tree(t, j, now, now_ns)
}
}

@(private = "file")
job_record :: proc(t: ^Tracker, j: ^Job, now: i64, s: int, v: i64) {
	if now >= j.block_start + JOB_BLOCK_SLOTS * JOB_INTERVAL {
		job_flush_block(t, j)
		job_clear_block(j, now - now %% JOB_INTERVAL)
	}
	if now < j.block_start do return
	slot := div_floor(now - j.block_start, JOB_INTERVAL)
	j.block[s][slot] = i32(clamp(v, i64(min(i32)) + 1, i64(max(i32))))
	j.block_used = true
	j.last[s] = v
}

// ------------------------------------------------------------ files

@(private = "file")
day_start :: proc(ts: i64) -> i64 {
	return ts - ts %% 86400
}

@(private = "file")
encode_job_block :: proc(p: ^Buf, scratch: ^Scratch, lease: string, unit: string, start: i64, block: ^[NS][JOB_BLOCK_SLOTS]i32) -> bool {
	buf_str(p, lease)
	buf_str(p, unit)
	buf_i64(p, start)
	buf_u32(p, JOB_INTERVAL)
	buf_u32(p, JOB_BLOCK_SLOTS)
	buf_varint(p, NS)
	v64: [JOB_BLOCK_SLOTS]i64
	for s in 0 ..< NS {
		buf_str(p, JOB_SERIES_NAMES[s])
		buf_varint(p, u64(JOB_SERIES_SCALES[s]))
		for x, i in block[s] do v64[i] = x == min(i32) ? MISSING : i64(x)
		if !encode_column(scratch, p, v64[:]) do return false
	}
	return true
}

// Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
@(private = "file")
job_flush_block :: proc(t: ^Tracker, j: ^Job) {
	if !j.block_used do return
	p := buf_make()
	defer buf_destroy(&p)
	if !encode_job_block(&p, &t.scratch, str_get(&j.lease.id), str_get(&j.unit), j.block_start, &j.block) do return
	frame := buf_make()
	defer buf_destroy(&frame)
	buf_u32(&frame, u32(buf_len(&p)))
	buf_u32(&frame, crc32(buf_items(&p)))
	buf_bytes(&frame, buf_items(&p))
	path := tprintf("%s/%d.vjs", t.jobs_dir, day_start(j.block_start))
	fd, err := open_flags(path, {.WRONLY, .CREAT, .APPEND}, {.IRUSR, .IWUSR})
	if err != .None do return
	defer fd_close(fd)
	if write_all(fd, buf_items(&frame)) != .None do return
	fsync_full(fd)
	j.block_used = false
}

@(private = "file")
job_finish :: proc(t: ^Tracker, j: ^Job, now: i64) {
	job_flush_block(t, j)
	job_close(j)
	b := buf_make()
	defer buf_destroy(&b)
	summary_json(&b, j, now)
	buf_byte(&b, '\n')
	path := tprintf("%s/%s.jsonl", t.jobs_dir, month_name(now))
	fd, err := open_flags(path, {.WRONLY, .CREAT, .APPEND}, {.IRUSR, .IWUSR})
	if err != .None do return
	defer fd_close(fd)
	if write_all(fd, buf_items(&b)) != .None do return
	fsync_full(fd)
}

// Persist live accumulators so a daemon restart keeps job energy and peaks.
@(private = "file")
job_persist :: proc(t: ^Tracker, now: i64) {
	b := buf_make()
	defer buf_destroy(&b)
	for j in t.jobs {
		if !j.alive do continue
		buf_string(&b, tprintf("%s %d %s %s %s %d %d %s %d %s\n", str_get(&j.unit), j.start, fmt_float(j.e_cpu_j, 3), fmt_float(j.e_gpu_j, 3), fmt_float(j.cores_max, 3), j.mem_peak, j.vram_peak, fmt_float(j.sm_sum, 1), j.sm_n, fmt_float(j.gpu_active_s, 1)))
	}
	write_atomic(t.jobs_dir, "live.state", buf_items(&b))
}

// Zig tokenizeScalar(' ')
@(private = "file")
next_tok :: proc(s: ^string) -> (string, bool) {
	t := s^
	i := 0
	for i < len(t) && t[i] == ' ' do i += 1
	if i >= len(t) {
		s^ = ""
		return "", false
	}
	k := i
	for k < len(t) && t[k] != ' ' do k += 1
	s^ = t[k:]
	return t[i:k], true
}

@(private = "file")
tok_or0 :: proc(s: ^string) -> string {
	v, ok := next_tok(s)
	return ok ? v : "0"
}

@(private = "file")
job_restore :: proc(t: ^Tracker, j: ^Job) {
	data, err := read_file(tprintf("%s/live.state", t.jobs_dir), 1 << 20)
	if err != .None do return
	defer delete(data)
	it := Px_Lines{rest = string(data)}
	for line in px_next_line(&it) {
		f := line
		unit, ok := next_tok(&f)
		if !ok || unit != str_get(&j.unit) do continue
		if v, okv := parse_int(tok_or0(&f)); okv && sane_time(v) do j.start = v
		fl :: proc(f: ^string) -> f64 {v, _ := parse_float(tok_or0(f)); return v}
		ul :: proc(f: ^string) -> u64 {v, _ := parse_uint(tok_or0(f)); return v}
		j.e_cpu_j = fl(&f)
		j.e_gpu_j = fl(&f)
		j.cores_max = fl(&f)
		j.mem_peak = ul(&f)
		j.vram_peak = ul(&f)
		j.sm_sum = fl(&f)
		j.sm_n = ul(&f)
		j.gpu_active_s = fl(&f)
		return
	}
}

@(private = "file")
job_retention :: proc(t: ^Tracker, now: i64) {
	names, ok := list_dir(t.jobs_dir, context.temp_allocator)
	if !ok do return
	// retention is clamped to 0..2^62 s when the config is read
	cutoff := now - t.cfg.jobs_retention
	for name in names {
		old := false
		if strings.has_suffix(name, ".vjs") {
			s, okp := parse_int(name[:len(name) - 4])
			if !okp do continue
			old = sat_add(s, 86400) < cutoff
		} else if strings.has_suffix(name, ".jsonl") && len(name) == 13 {
			// YYYY-MM.jsonl: drop when the whole month is past the cutoff
			y, oky := parse_int(name[0:4])
			m, okm := parse_int(name[5:7])
			if !oky || !okm do continue
			month_end := days_from_civil(m == 12 ? y + 1 : y, m == 12 ? 1 : m + 1, 1) * 86400
			old = month_end < cutoff
		}
		if old && len(name) < 64 do unlink(tprintf("%s/%s", t.jobs_dir, name))
	}
}

// ------------------------------------------------------------ API

// JSON for the 'j' request: live jobs plus summaries ended since `since`.
tracker_write_json :: proc(t: ^Tracker, out: ^Buf, since: i64) {
	now := now()
	buf_string(out, "{\"live\":[")
	first := true
	for j in t.jobs {
		if !j.alive do continue
		if !first do buf_byte(out, ',')
		first = false
		live_json(out, j, now)
	}
	buf_string(out, "],\"done\":[")
	if since > 0 do append_summaries(t.jobs_dir, since, out)
	// agent-coord is optional: say whether its state file exists
	_, found := mtime_ns(tprintf("%s/state.json", t.cfg.agent_coord_dir))
	buf_string(out, found ? "],\"agent_coord\":true}" : "],\"agent_coord\":false}")
}

// Series of one job (by lease id or unit) as a query result.
tracker_series :: proc(t: ^Tracker, key: string) -> (Result, bool) {
	live: ^Job
	for j in t.jobs {
		if str_get(&j.lease.id) == key || str_get(&j.unit) == key do live = j
	}
	res := read_job_series(t.jobs_dir, key, live != nil ? live.start : 0)
	if live != nil && live.block_used {
		for s in 0 ..< NS do result_add_raw_i32(&res, s, live.block_start, JOB_INTERVAL, live.block[s][:], JOB_SERIES_SCALES[s])
	}
	return res, true
}

// Read every block of job `key` from jobs/*.vjs into a Result at 2 s steps.
read_job_series :: proc(dir: string, key: string, start_hint: i64) -> Result {
	lo := max(i64)
	hi := min(i64)
	files := make([dynamic]i64, context.temp_allocator)
	if names, ok := list_dir(dir, context.temp_allocator); ok {
		for name in names {
			if !strings.has_suffix(name, ".vjs") do continue
			d, okp := parse_int(name[:len(name) - 4])
			if !okp do continue
			if !sane_time(d) || (start_hint > 0 && sat_add(d, 86400) < start_hint) do continue
			append(&files, d)
		}
	}
	slice.sort(files[:])
	blocks := make([dynamic][]u8)
	defer {
		for b in blocks do delete(b)
		delete(blocks)
	}
	for d in files {
		data, err := read_file(tprintf("%s/%d.vjs", dir, d), 1 << 30)
		if err != .None do continue
		defer delete(data)
		it := Frame_Iter{data = data}
		for payload in frame_next(&it) {
			r := Reader{data = payload}
			lease, ok1 := rd_str(&r)
			if !ok1 do continue
			unit, ok2 := rd_str(&r)
			if !ok2 do continue
			if lease != key && unit != key do continue
			st, ok3 := rd_i64(&r)
			// a CRC-valid block with an absurd start would overflow below
			if !ok3 || !sane_time(st) do continue
			lo = min(lo, st)
			hi = max(hi, st + JOB_BLOCK_SLOTS * JOB_INTERVAL)
			append(&blocks, slice.clone(payload))
		}
	}
	if start_hint > 0 && sane_time(start_hint) {
		lo = min(lo, start_hint - start_hint %% JOB_INTERVAL)
		hi = max(hi, now() + JOB_INTERVAL)
	}
	if lo > hi {
		lo = 0
		hi = JOB_INTERVAL
	}
	// keep at most ~4000 buckets
	span := hi - lo
	step := u32(max(JOB_INTERVAL, div_floor(span + 3999, 4000)))
	aligned := step + (JOB_INTERVAL - step % JOB_INTERVAL) % JOB_INTERVAL
	res := new_result(JOB_SERIES_NAMES[:], lo, hi, aligned, "job")
	for &s, i in res.series do s.scale = JOB_SERIES_SCALES[i]
	u := make([dynamic]u64)
	defer delete(u)
	col: [JOB_BLOCK_SLOTS]i64
	col32: [JOB_BLOCK_SLOTS]i32
	outer: for payload in blocks {
		r := Reader{data = payload}
		if _, ok := rd_str(&r); !ok do continue
		if _, ok := rd_str(&r); !ok do continue
		st, ok1 := rd_i64(&r)
		iv, ok2 := rd_u32(&r)
		n, ok3 := rd_u32(&r)
		if !ok1 || !ok2 || !ok3 do continue
		if n != JOB_BLOCK_SLOTS || iv != JOB_INTERVAL do continue
		ns, ok4 := rd_varint(&r)
		if !ok4 do continue
		for _ in 0 ..< ns {
			name, okn := rd_str(&r)
			if !okn do continue outer
			scale, oks := rd_varint(&r)
			if !oks do continue outer
			if !decode_column(&r, col[:], &u) do continue outer
			if scale == 0 || scale > u64(max(u32)) do continue
			for sn, si in JOB_SERIES_NAMES {
				if sn != name do continue
				for x, i in col do col32[i] = x == MISSING ? min(i32) : i32(clamp(x, i64(min(i32)) + 1, i64(max(i32))))
				result_add_raw_i32(&res, si, st, iv, col32[:], u32(scale))
			}
		}
	}
	return res
}

Frame_Iter :: struct {
	data: []u8,
	pos:  int,
}

frame_next :: proc(f: ^Frame_Iter) -> ([]u8, bool) {
	if len(f.data) - f.pos < 8 do return nil, false
	n := get_u32(f.data[f.pos:])
	crc := get_u32(f.data[f.pos + 4:])
	if u64(n) > u64(len(f.data) - f.pos - 8) do return nil, false
	payload := f.data[f.pos + 8:][:n]
	if crc32(payload) != crc do return nil, false
	f.pos += 8 + int(n)
	return payload, true
}

// The text of the top-level "leases": [...] array of agent-coord's state.json.
leases_slice :: proc(data: string) -> (string, bool) {
	key :: "\"leases\""
	at := strings.index(data, key)
	if at < 0 do return "", false
	i := at + len(key)
	for i < len(data) && data[i] != '[' {
		ch := data[i]
		if ch != ' ' && ch != ':' && ch != '\n' && ch != '\t' && ch != '\r' do return "", false
		i += 1
	}
	start := i
	depth := 0
	in_str := false
	for ; i < len(data); i += 1 {
		ch := data[i]
		if in_str {
			if ch == '\\' do i += 1
			else if ch == '"' do in_str = false
			continue
		}
		switch ch {
		case '"':
			in_str = true
		case '[', '{':
			depth += 1
		case ']', '}':
			depth -= 1
			if depth == 0 do return data[start:i + 1], true
		}
	}
	return "", false
}

@(private = "file")
kv :: proc(b: ^Buf, key: string, val: string) {
	buf_byte(b, ',')
	json_str_buf(b, key)
	buf_byte(b, ':')
	buf_string(b, val)
}

@(private = "file")
cores_p95 :: proc(j: ^Job) -> f64 {
	n: u64 = 0
	for x in j.hist do n += u64(x)
	if n == 0 do return 0
	target := (n * 95 + 99) / 100
	acc: u64 = 0
	for x, i in j.hist {
		acc += u64(x)
		if acc >= target do return f64(i) / 4
	}
	return j.cores_max
}

@(private = "file")
common_json :: proc(b: ^Buf, j: ^Job, now: i64) {
	buf_string(b, "{\"v\":1,\"lease\":")
	json_str_buf(b, str_get(&j.lease.id))
	buf_string(b, ",\"unit\":")
	json_str_buf(b, str_get(&j.unit))
	buf_string(b, ",\"label\":")
	json_str_buf(b, str_get(&j.lease.label))
	buf_string(b, ",\"as\":")
	json_str_buf(b, str_get(&j.lease.agent))
	buf_string(b, ",\"repo\":")
	json_str_buf(b, str_get(&j.lease.repo))
	buf_string(b, ",\"locks\":")
	json_str_buf(b, str_get(&j.lease.locks))
	kv(b, "start", tprintf("%d", j.start))
	kv(b, "wall", tprintf("%d", now - j.start))
	kv(b, "res_cores", fmt_float(j.lease.cores, 2))
	kv(b, "res_mem", fmt_float(j.lease.mem, 0))
	base := j.cpu_base.? or_else j.cpu
	user_s := f64(sat_sub(j.cpu.user_us, base.user_us)) / 1e6
	sys_s := f64(sat_sub(j.cpu.system_us, base.system_us)) / 1e6
	// CPU time since the cgroup was created when we saw it from the start
	total_user := f64(j.cpu.user_us) / 1e6
	total_sys := f64(j.cpu.system_us) / 1e6
	kv(b, "cpu_user_s", fmt_float(total_user, 1))
	kv(b, "cpu_sys_s", fmt_float(total_sys, 1))
	kv(b, "cpu_seen_s", fmt_float(user_s + sys_s, 1))
	wall := f64(max(now - j.start, 1))
	// without a grant time the cgroup may predate what we saw: use observed CPU only
	avg := j.lease.granted > 0 ? (total_user + total_sys) / wall : (user_s + sys_s) / f64(max(now - j.seen_start, 1))
	kv(b, "cores_avg", fmt_float(avg, 2))
	kv(b, "cores_p95", fmt_float(cores_p95(j), 2))
	kv(b, "cores_max", fmt_float(j.cores_max, 2))
	kv(b, "mem_peak", tprintf("%d", j.mem_peak))
	kv(b, "mem_avg", fmt_float(j.mem_n > 0 ? j.mem_sum / f64(j.mem_n) : 0, 0))
	kv(b, "io_r", tprintf("%d", j.io[0]))
	kv(b, "io_w", tprintf("%d", j.io[1]))
	if j.tree != nil {
		// macOS process trees: no pressure, no per-process GPU
		buf_string(b, ",\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null")
	} else {
		kv(b, "psi_cpu_s", fmt_float(f64(j.psi_us[0]) / 1e6, 1))
		kv(b, "psi_mem_s", fmt_float(f64(j.psi_us[1]) / 1e6, 1))
		kv(b, "psi_io_s", fmt_float(f64(j.psi_us[2]) / 1e6, 1))
		kv(b, "vram_peak", tprintf("%d", j.vram_peak))
		kv(b, "sm_avg", fmt_float(j.sm_n > 0 ? j.sm_sum / f64(j.sm_n) : 0, 1))
		kv(b, "gpu_active_s", fmt_float(j.gpu_active_s, 0))
	}
	kv(b, "e_cpu_wh", fmt_float(j.e_cpu_j / 3600, 3))
	kv(b, "e_gpu_wh", fmt_float(j.e_gpu_j / 3600, 3))
	kv(b, "e_wh", fmt_float((j.e_cpu_j + j.e_gpu_j) / 3600, 3))
}

@(private = "file")
summary_json :: proc(b: ^Buf, j: ^Job, now: i64) {
	common_json(b, j, now)
	kv(b, "end", tprintf("%d", now))
	buf_byte(b, '}')
}

// f32 -> f64 carrying the f32's shortest decimal digits (Zig formats the f32).
@(private = "file")
f32_digits :: proc(x: f32) -> f64 {
	tmp: [64]u8
	s := strconv.write_float(tmp[:], f64(x), 'g', -1, 32)
	if len(s) > 0 && s[0] == '+' do s = s[1:]
	v, ok := parse_float(s)
	return ok ? v : f64(x)
}

@(private = "file")
live_json :: proc(b: ^Buf, j: ^Job, now: i64) {
	common_json(b, j, now)
	buf_string(b, ",\"now\":{")
	first := true
	for s in 0 ..< NS {
		if j.last[s] == MISSING do continue
		if !first do buf_byte(b, ',')
		first = false
		json_str_buf(b, JOB_SERIES_NAMES[s])
		buf_byte(b, ':')
		buf_string(b, fmt_float(f64(j.last[s]) / f64(JOB_SERIES_SCALES[s]), -1))
	}
	buf_string(b, "},\"spark\":[")
	for i in 0 ..< len(j.spark) {
		if i > 0 do buf_byte(b, ',')
		x := j.spark[(j.spark_head + i) % len(j.spark)]
		if x != x do buf_string(b, "null")
		else do buf_string(b, fmt_float(f32_digits(x), 2))
	}
	buf_string(b, "]}")
}

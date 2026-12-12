//! Per-job tracking for agent-coord leases.
//!
//! Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
//! user manager (`agent-coord-<lease>-<pid>.scope` and the leases'
//! `run_unit`/`unit` services), map them to lease id, label and requester from
//! agent-coord's state.json (read-only), and sample cpu.stat,
//! memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
//!
//! macOS (no cgroups), every 2 s: read state.json when it changed, take one
//! process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's
//! process tree from its `pid`, summing proc_pid_rusage: CPU time (own plus
//! reaped children), phys_footprint, disk bytes and ri_energy_nj. Pressure and
//! GPU fields are unavailable there (null in the JSON, series absent).
//!
//! Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
//! jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").
const std = @import("std");
const sys = @import("sys.zig");
const codec = @import("codec.zig");
const store = @import("store.zig");
const parse = @import("parse.zig");
const config = @import("config.zig");
const collect = @import("collect.zig");
const nvml_mod = @import("nvml.zig");
const c = sys.c;
const darwin = if (sys.is_macos) @import("darwin.zig") else struct {};
const Allocator = std.mem.Allocator;
const MISSING = codec.MISSING;

pub const interval: u32 = 2;
pub const block_slots: u32 = 150; // 5 minutes per block
const gpu_every: i64 = 10;
const max_jobs = 64;

pub const series_names = [_][]const u8{ "cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w" };
pub const series_scales = [_]u32{ 100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10 };
const S = struct {
    const cpu = 0;
    const cpu_sys = 1;
    const mem = 2;
    const io_r = 3;
    const io_w = 4;
    const psi_cpu = 5;
    const psi_mem = 6;
    const psi_io = 7;
    const vram = 8;
    const sm = 9;
    const w = 10;
};
const NS = series_names.len;

const Str = struct {
    // NAME_MAX: a unit name always fits whole, so findJob matches it again
    // (a cut name never matched and the job was added anew every 2 s)
    buf: [255]u8 = undefined,
    len: usize = 0,
    fn fits(v: []const u8) bool {
        return v.len <= @as(Str, .{}).buf.len;
    }
    /// Longer values (labels, repos) are cut on a UTF-8 boundary so the
    /// JSON stays valid.
    fn set(s: *Str, v: []const u8) void {
        const k = sys.utf8Prefix(v, s.buf.len);
        s.len = k.len;
        @memcpy(s.buf[0..s.len], k);
    }
    fn get(s: *const Str) []const u8 {
        return s.buf[0..s.len];
    }
};

pub const Lease = struct {
    id: Str = .{},
    pid: i64 = 0, // macOS: root of the job's process tree (0: none)
    agent: Str = .{},
    label: Str = .{},
    repo: Str = .{},
    run_unit: Str = .{},
    unit: Str = .{},
    cores: f64 = 0,
    mem: f64 = 0,
    gpu_lock: bool = false,
    locks: Str = .{},
    granted: f64 = 0,
};

const Job = struct {
    lease: Lease,
    unit: Str = .{},
    dir_fd: sys.Fd = sys.invalid_fd,
    fds: [8]sys.Fd = @splat(sys.invalid_fd), // cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
    start: i64,
    seen_start: i64 = 0,
    last_seen: i64,
    // previous counters
    prev_cpu: ?parse.CpuStat = null,
    prev_io: ?[2]u64 = null,
    prev_psi: [3]?u64 = .{ null, null, null },
    prev_ns: u64 = 0,
    // last absolute readings (kept after the cgroup disappears)
    cpu: parse.CpuStat = .{},
    io: [2]u64 = .{ 0, 0 },
    psi_us: [3]u64 = .{ 0, 0, 0 },
    psi_base: [3]?u64 = .{ null, null, null },
    cpu_base: ?parse.CpuStat = null,
    io_base: ?[2]u64 = null,
    mem_peak: u64 = 0,
    mem_sum: f64 = 0,
    mem_n: u64 = 0,
    cores_max: f64 = 0,
    hist: [256]u32 = @splat(0), // cores in 0.25 steps
    vram_peak: u64 = 0,
    sm_sum: f64 = 0,
    sm_n: u64 = 0,
    gpu_active_s: f64 = 0,
    e_cpu_j: f64 = 0,
    e_gpu_j: f64 = 0,
    // GPU readings of the current tick
    vram_now: u64 = 0,
    sm_now: f64 = 0,
    sm_seen: bool = false,
    cpu_delta_us: f64 = 0,
    // current block
    block_start: i64 = 0,
    block: [NS][block_slots]i32 = undefined,
    block_used: bool = false,
    // last values for live view
    last: [NS]i64 = @splat(MISSING),
    spark: [60]f32 = @splat(std.math.nan(f32)), // cores, last 2 minutes
    spark_head: usize = 0,
    alive: bool = true,
    // macOS: the lease's process tree
    tree: ?*Tree = null,
    tree_root: i32 = 0,
    tree_start: u64 = 0, // the root's start time (µs), 0 until seen
    life_base: [2]u64 = .{ 0, 0 }, // tree CPU (ns) from before the grant
    // energy counter (nJ) at the previous tick (macOS, measured)
    prev_e: ?u64 = null,

    fn clearBlock(j: *Job, start: i64) void {
        j.block_start = start;
        for (&j.block) |*col| @memset(col, std.math.minInt(i32));
        j.block_used = false;
    }
};

// ---------------------------------------------------------------- macOS process trees

/// One process of the system process table (macOS KERN_PROC_ALL).
pub const ProcEntry = struct { pid: i32, ppid: i32, start_us: u64 };

/// Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and
/// of its reaped children), disk bytes, energy nJ, and its footprint now.
pub const Usage = struct {
    u: u64 = 0,
    s: u64 = 0,
    cu: u64 = 0,
    cs: u64 = 0,
    rd: u64 = 0,
    wr: u64 = 0,
    e: u64 = 0,
    mem: u64 = 0,
    has_e: bool = false,
};

const Member = struct {
    pid: i32,
    ppid: i32,
    start_us: u64,
    use: Usage = .{},
    // CPU already counted for vanished children that the parent's reaped
    // child time has not absorbed yet
    cred_u: u64 = 0,
    cred_s: u64 = 0,
    read_ok: bool = false,
};

pub const max_members = 4096;

/// A lease's process tree: its members at the last tick and monotonic totals.
///
/// CPU is exact for processes reaped inside the tree: a vanished member's
/// last counted time becomes a credit of its parent that offsets the jump of
/// the parent's child time when it reaps it. Disk bytes and energy are own
/// counters only: a child's activity after its last sample (and all of a
/// child that lived less than one 2 s tick) is not counted. Processes that
/// leave the tree (reparented to launchd) stop counting.
pub const Tree = struct {
    members: std.ArrayList(Member) = .empty,
    next: std.ArrayList(Member) = .empty,
    u: u64 = 0,
    s: u64 = 0,
    rd: u64 = 0,
    wr: u64 = 0,
    e: u64 = 0,
    mem: u64 = 0,
    has_e: bool = false,

    pub fn deinit(tr: *Tree, gpa: Allocator) void {
        tr.members.deinit(gpa);
        tr.next.deinit(gpa);
    }

    /// The member with `pid` in `list` (sorted by pid).
    fn byPid(list: []Member, pid: i32) ?*Member {
        var lo: usize = 0;
        var hi: usize = list.len;
        while (lo < hi) {
            const mid = (lo + hi) / 2;
            if (list[mid].pid < pid) lo = mid + 1 else hi = mid;
        }
        return if (lo < list.len and list[lo].pid == pid) &list[lo] else null;
    }

    fn findIn(list: []Member, pid: i32, start_us: u64) ?*Member {
        const m = byPid(list, pid) orelse return null;
        return if (m.start_us == start_us) m else null;
    }

    /// Walk the tree of `root` in `procs` (sorted by ppid, then pid) and add
    /// what its members used since the last call. `reader.read(pid)` gives a
    /// process's counters or null when it cannot be read. False: the root
    /// is gone (or its pid now names another process).
    pub fn sample(tr: *Tree, gpa: Allocator, procs: []const ProcEntry, root: i32, root_start_us: u64, reader: anytype) !bool {
        var root_e: ?ProcEntry = null;
        for (procs) |p| if (p.pid == root) {
            root_e = p;
            break;
        };
        const re = root_e orelse return false;
        if (re.start_us != root_start_us) return false;
        tr.next.clearRetainingCapacity();
        try tr.next.append(gpa, .{ .pid = re.pid, .ppid = re.ppid, .start_us = re.start_us });
        // breadth of the walk: members are appended in visit order
        var k: usize = 0;
        while (k < tr.next.items.len) : (k += 1) {
            const pid = tr.next.items[k].pid;
            // children: the run of entries whose ppid is pid
            var lo: usize = 0;
            var hi: usize = procs.len;
            while (lo < hi) {
                const mid = (lo + hi) / 2;
                if (procs[mid].ppid < pid) lo = mid + 1 else hi = mid;
            }
            var i = lo;
            while (i < procs.len and procs[i].ppid == pid) : (i += 1) {
                const ch = procs[i];
                if (ch.pid == pid or ch.pid <= 0) continue;
                if (tr.next.items.len >= max_members) break;
                try tr.next.append(gpa, .{ .pid = ch.pid, .ppid = ch.ppid, .start_us = ch.start_us });
            }
        }
        std.sort.pdq(Member, tr.next.items, {}, struct {
            fn lt(_: void, a: Member, b: Member) bool {
                return a.pid < b.pid;
            }
        }.lt);
        for (tr.next.items) |*m| {
            if (reader.read(m.pid)) |u| {
                m.use = u;
                m.read_ok = true;
            } else if (findIn(tr.members.items, m.pid, m.start_us)) |o| {
                // unreadable now: keep the last counters
                m.use = o.use;
                m.use.mem = 0;
            }
        }
        // members that vanished: their counted CPU goes to the parent's credit
        for (tr.members.items) |*o| {
            if (findIn(tr.next.items, o.pid, o.start_us) != null) continue;
            if (byPid(tr.next.items, o.ppid)) |p| {
                p.cred_u +|= o.use.u +| o.use.cu +| o.cred_u;
                p.cred_s +|= o.use.s +| o.use.cs +| o.cred_s;
            }
        }
        var mem: u64 = 0;
        var has_e = false;
        for (tr.next.items) |*m| {
            const o: Member = if (findIn(tr.members.items, m.pid, m.start_us)) |x| x.* else .{ .pid = m.pid, .ppid = m.ppid, .start_us = m.start_us };
            var dcu = m.use.cu -| o.use.cu;
            var cred = o.cred_u +| m.cred_u;
            var take = @min(dcu, cred);
            dcu -= take;
            m.cred_u = cred - take;
            tr.u +|= (m.use.u -| o.use.u) +| dcu;
            var dcs = m.use.cs -| o.use.cs;
            cred = o.cred_s +| m.cred_s;
            take = @min(dcs, cred);
            dcs -= take;
            m.cred_s = cred - take;
            tr.s +|= (m.use.s -| o.use.s) +| dcs;
            tr.rd +|= m.use.rd -| o.use.rd;
            tr.wr +|= m.use.wr -| o.use.wr;
            tr.e +|= m.use.e -| o.use.e;
            if (m.read_ok) mem +|= m.use.mem;
            has_e = has_e or m.use.has_e;
        }
        tr.mem = mem;
        tr.has_e = has_e;
        std.mem.swap(std.ArrayList(Member), &tr.members, &tr.next);
        return true;
    }
};

/// The process table (macOS): one KERN_PROC_ALL snapshot, sorted by ppid.
const ProcTable = struct {
    raw: std.ArrayList(u8) = .empty,
    procs: std.ArrayList(ProcEntry) = .empty,

    fn has(pt: *const ProcTable, pid: i32) bool {
        for (pt.procs.items) |p| if (p.pid == pid) return true;
        return false;
    }

    fn deinit(pt: *ProcTable, gpa: Allocator) void {
        pt.raw.deinit(gpa);
        pt.procs.deinit(gpa);
    }

    // struct kinfo_proc (LP64, arm64 and x86_64): 648 bytes; kp_proc.p_starttime
    // (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560
    const kp_size = 648;

    fn load(pt: *ProcTable, gpa: Allocator) bool {
        if (comptime !sys.is_macos) return false;
        pt.procs.clearRetainingCapacity();
        var mib = [_]c_int{ 1, 14, 0 }; // CTL_KERN, KERN_PROC, KERN_PROC_ALL
        var tries: usize = 0;
        while (tries < 4) : (tries += 1) {
            var need: usize = 0;
            if (pt.raw.items.len < 64 * kp_size) {
                if (darwin.sysctl(&mib, 3, null, &need, null, 0) != 0) return false;
                pt.raw.resize(gpa, need + need / 4 + 16 * kp_size) catch return false;
            }
            var len: usize = pt.raw.items.len;
            if (darwin.sysctl(&mib, 3, pt.raw.items.ptr, &len, null, 0) != 0) {
                // ENOMEM: the table grew past the buffer
                need = 0;
                if (darwin.sysctl(&mib, 3, null, &need, null, 0) != 0) return false;
                pt.raw.resize(gpa, @max(need + need / 4, pt.raw.items.len * 2)) catch return false;
                continue;
            }
            const n = len / kp_size;
            pt.procs.ensureTotalCapacity(gpa, n) catch return false;
            for (0..n) |i| {
                const r = pt.raw.items[i * kp_size ..][0..kp_size];
                const sec = std.mem.readInt(i64, r[0..8], .little);
                const usec = std.mem.readInt(i32, r[8..12], .little);
                const start: u64 = @as(u64, @intCast(@max(sec, 0))) * 1_000_000 + @as(u64, @intCast(@max(usec, 0)));
                pt.procs.appendAssumeCapacity(.{
                    .pid = std.mem.readInt(i32, r[40..44], .little),
                    .ppid = std.mem.readInt(i32, r[560..564], .little),
                    .start_us = start,
                });
            }
            std.sort.pdq(ProcEntry, pt.procs.items, {}, struct {
                fn lt(_: void, a: ProcEntry, b: ProcEntry) bool {
                    return if (a.ppid != b.ppid) a.ppid < b.ppid else a.pid < b.pid;
                }
            }.lt);
            return true;
        }
        return false;
    }
};

/// proc_pid_rusage reader (macOS): v6 for energy, v4 before macOS 14.
const RusageReader = struct {
    tb_num: u64 = 1,
    tb_den: u64 = 1,
    v6_ok: bool = false,
    pub fn read(r: *RusageReader, pid: i32) ?Usage {
        if (comptime !sys.is_macos) return null;
        var ri: darwin.RusageV6 = undefined;
        var v6 = true;
        if (darwin.proc_pid_rusage(pid, 6, &ri) != 0) {
            v6 = false;
            if (r.v6_ok or darwin.proc_pid_rusage(pid, 4, &ri) != 0) return null;
        }
        if (v6) r.v6_ok = true;
        const f = &ri.f;
        return .{
            .u = f[0] *| r.tb_num / r.tb_den,
            .s = f[1] *| r.tb_num / r.tb_den,
            .cu = f[10] *| r.tb_num / r.tb_den,
            .cs = f[11] *| r.tb_num / r.tb_den,
            .rd = f[16],
            .wr = f[17],
            .e = if (v6) f[40] else 0,
            .mem = f[7],
            .has_e = v6,
        };
    }
};

/// Per-phase thread CPU time for `vitals bench-jobs`.
pub var prof_ns: [8]u64 = @splat(0);
pub const prof_names = [_][]const u8{ "leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util" };
fn cpuNs() u64 {
    return sys.threadCpuNs();
}
fn mark(slot: usize, t: *u64) void {
    const n = cpuNs();
    prof_ns[slot] += n - t.*;
    t.* = n;
}

/// Job tracking is off in the daemon's config.
pub const msg_off = "job tracking is off on this host (jobs = false in its vitals config)";
/// The daemon predates job tracking on this OS (no `jobs` info key).
pub const msg_old = "this host's vitals daemon does not track agent-coord jobs (an older version)";
/// No agent-coord state on the host: agent-coord is optional.
pub const msg_no_agent_coord = "agent-coord not found on this host (no state.json): no jobs to track";

pub const Tracker = struct {
    gpa: Allocator,
    cfg: *config.Config,
    jobs: std.ArrayList(*Job) = .empty,
    leases: std.ArrayList(Lease) = .empty,
    state_mtime: i128 = 0,
    state_checked_ns: u64 = 0,
    // accumulated machine energy since the last job tick
    acc_busy_us: f64 = 0,
    acc_pkg_j: f64 = 0,
    acc_pkg_known: bool = false,
    acc_gpu_j: [nvml_mod.max_devs]f64 = @splat(0),
    last_tick: i64 = 0,
    last_gpu_query: i64 = 0,
    last_persist: i64 = 0,
    last_retention: i64 = 0,
    jobs_dir: []const u8,
    scratch: codec.Scratch,
    procs_buf: []nvml_mod.ProcessInfo,
    putil_buf: []nvml_mod.ProcessUtil,
    restored: bool = false,
    // macOS process trees
    table: ProcTable = .{},
    reader: RusageReader = .{},

    pub fn init(gpa: Allocator, cfg: *config.Config, col: *collect.Collector) !Tracker {
        _ = col;
        const dir = try std.fmt.allocPrint(cfg.arena.allocator(), "{s}/jobs", .{cfg.data_dir});
        try sys.mkdirp(dir);
        var reader = RusageReader{};
        if (sys.is_macos) {
            var tb: darwin.TimebaseInfo = .{};
            if (darwin.mach_timebase_info(&tb) == 0 and tb.denom > 0) {
                reader.tb_num = tb.numer;
                reader.tb_den = tb.denom;
            }
        }
        return .{
            .gpa = gpa,
            .cfg = cfg,
            .jobs_dir = dir,
            .scratch = codec.Scratch.init(gpa),
            .procs_buf = try gpa.alloc(nvml_mod.ProcessInfo, 256),
            .putil_buf = try gpa.alloc(nvml_mod.ProcessUtil, 256),
            .reader = reader,
        };
    }

    fn destroyJob(t: *Tracker, j: *Job) void {
        if (j.tree) |tr| {
            tr.deinit(t.gpa);
            t.gpa.destroy(tr);
        }
        t.gpa.destroy(j);
    }

    pub fn deinit(t: *Tracker) void {
        t.persist(sys.now());
        for (t.jobs.items) |j| {
            t.flushBlock(j);
            t.closeJob(j);
            t.destroyJob(j);
        }
        t.jobs.deinit(t.gpa);
        t.leases.deinit(t.gpa);
        t.table.deinit(t.gpa);
        t.scratch.deinit();
        t.gpa.free(t.procs_buf);
        t.gpa.free(t.putil_buf);
    }

    // ------------------------------------------------------------ agent-coord state

    /// Re-read the leases from state.json if it changed (rate-limited).
    fn refreshLeases(t: *Tracker, force: bool) void {
        const now_ns = sys.monoNs();
        if (!force and now_ns - t.state_checked_ns < 60 * std.time.ns_per_s) return;
        t.state_checked_ns = now_ns;
        var pb: [1024]u8 = undefined;
        const path = sys.fmtz(&pb, "{s}/state.json", .{t.cfg.agent_coord_dir}) catch return;
        const mt = sys.mtimeNs(path) orelse return;
        if (mt == t.state_mtime) return;
        const data = sys.readFileAlloc(t.gpa, path, 64 << 20) catch return;
        defer t.gpa.free(data);
        const slice = leasesSlice(data) orelse return;
        var arena = std.heap.ArenaAllocator.init(t.gpa);
        defer arena.deinit();
        const parsed = std.json.parseFromSliceLeaky(std.json.Value, arena.allocator(), slice, .{}) catch return;
        if (parsed != .array) return;
        t.leases.clearRetainingCapacity();
        for (parsed.array.items) |x| {
            if (x != .object) continue;
            const o = x.object;
            var l = Lease{};
            l.id.set(jstr(o.get("id")));
            l.agent.set(jstr(o.get("agent")));
            l.label.set(jstr(o.get("label")));
            const pid = jnum(o.get("pid"));
            l.pid = if (pid >= 1 and pid <= std.math.maxInt(i32)) @intFromFloat(pid) else 0;
            l.repo.set(jstr(o.get("repo")));
            l.run_unit.set(jstr(o.get("run_unit")));
            l.unit.set(jstr(o.get("unit")));
            l.cores = jnum(o.get("cores"));
            l.mem = jnum(o.get("mem"));
            l.granted = jnum(o.get("granted"));
            if (o.get("locks")) |lk| if (lk == .array) {
                var lb: [96]u8 = undefined;
                var n: usize = 0;
                for (lk.array.items) |item| {
                    if (item != .string) continue;
                    if (std.mem.eql(u8, item.string, "gpu")) l.gpu_lock = true;
                    const sep: []const u8 = if (n > 0) "," else "";
                    const w = std.fmt.bufPrint(lb[n..], "{s}{s}", .{ sep, item.string }) catch break;
                    n += w.len;
                }
                l.locks.set(lb[0..n]);
            };
            if (l.id.len > 0) t.leases.append(t.gpa, l) catch {};
        }
        t.state_mtime = mt;
    }

    fn findLease(t: *Tracker, id: []const u8) ?Lease {
        for (t.leases.items) |l| if (std.mem.eql(u8, l.id.get(), id)) return l;
        return null;
    }

    fn findLeaseByUnit(t: *Tracker, unit: []const u8) ?Lease {
        for (t.leases.items) |l| {
            if ((l.run_unit.len > 0 and std.mem.eql(u8, l.run_unit.get(), unit)) or (l.unit.len > 0 and std.mem.eql(u8, l.unit.get(), unit))) return l;
        }
        return null;
    }

    // ------------------------------------------------------------ discovery

    fn findJob(t: *Tracker, unit: []const u8) ?*Job {
        for (t.jobs.items) |j| if (std.mem.eql(u8, j.unit.get(), unit)) return j;
        return null;
    }

    fn discover(t: *Tracker, now: i64) void {
        var it = sys.DirIter.open(t.cfg.cgroup_root) orelse return;
        defer it.close();
        while (it.next()) |slice_name| {
            if (!std.mem.endsWith(u8, slice_name, ".slice")) continue;
            var sp: [1024]u8 = undefined;
            const sdir = std.fmt.bufPrint(&sp, "{s}/{s}", .{ t.cfg.cgroup_root, slice_name }) catch continue;
            var sit = sys.DirIter.open(sdir) orelse continue;
            defer sit.close();
            while (sit.next()) |unit| {
                const is_scope = std.mem.startsWith(u8, unit, "agent-coord-L") and std.mem.endsWith(u8, unit, ".scope");
                const is_service = std.mem.endsWith(u8, unit, ".service") and !std.mem.eql(u8, unit, "agent-coord.service");
                if (!is_scope and !is_service) continue;
                if (!Str.fits(unit)) continue;
                if (t.findJob(unit)) |j| {
                    j.last_seen = now;
                    continue;
                }
                var lease: ?Lease = null;
                if (is_scope) {
                    const rest = unit["agent-coord-".len..];
                    const dash = std.mem.indexOfScalar(u8, rest, '-') orelse rest.len;
                    const id = rest[0..dash];
                    lease = t.findLease(id) orelse blk: {
                        t.refreshLeases(true);
                        break :blk t.findLease(id) orelse fallback: {
                            var l = Lease{};
                            l.id.set(id);
                            break :fallback l;
                        };
                    };
                } else {
                    lease = t.findLeaseByUnit(unit) orelse continue;
                }
                if (t.jobs.items.len >= max_jobs) return;
                var cp: [1024]u8 = undefined;
                const cdir = std.fmt.bufPrint(&cp, "{s}/{s}", .{ sdir, unit }) catch continue;
                t.addJob(lease.?, unit, cdir, now) catch {};
            }
        }
    }

    fn addJob(t: *Tracker, lease: Lease, unit: []const u8, cdir: []const u8, now: i64) !void {
        // a restarted managed unit keeps its lease: reuse the finished entry
        for (t.jobs.items) |j| {
            if (std.mem.eql(u8, j.lease.id.get(), lease.id.get()) and lease.id.len > 0) {
                t.closeJob(j);
                j.unit.set(unit);
                j.alive = true;
                j.prev_cpu = null;
                j.prev_io = null;
                j.prev_psi = .{ null, null, null };
                j.cpu_base = null;
                j.io_base = null;
                j.psi_base = .{ null, null, null };
                t.openFds(j, cdir);
                return;
            }
        }
        const j = try t.gpa.create(Job);
        j.* = .{ .lease = lease, .start = grantTime(lease.granted, now), .seen_start = now, .last_seen = now };
        j.unit.set(unit);
        j.clearBlock(now - @mod(now, interval));
        t.openFds(j, cdir);
        try t.jobs.append(t.gpa, j);
        t.restore(j);
    }

    fn openFds(t: *Tracker, j: *Job, cdir: []const u8) void {
        _ = t;
        const files = [_][]const u8{ "cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs" };
        for (files, 0..) |f, i| {
            var pb: [1024]u8 = undefined;
            const p = sys.fmtz(&pb, "{s}/{s}", .{ cdir, f }) catch continue;
            j.fds[i] = sys.openRead(p) catch sys.invalid_fd;
        }
    }

    fn closeJob(t: *Tracker, j: *Job) void {
        _ = t;
        for (&j.fds) |*fd| if (sys.isValidFd(fd.*)) {
            sys.close(fd.*);
            fd.* = sys.invalid_fd;
        };
    }

    // ------------------------------------------------------------ sampling

    /// Called every daemon tick (1 s); samples jobs every 2 s.
    pub fn tick(t: *Tracker, now: i64, col: *collect.Collector) !void {
        const sh = &col.shared;
        t.acc_busy_us += sh.busy_us;
        if (sh.pkg_w) |w| {
            t.acc_pkg_j += w * sh.dt_s;
            t.acc_pkg_known = true;
        }
        for (0..nvml_mod.max_devs) |i| if (sh.gpu_w[i]) |w| {
            t.acc_gpu_j[i] += w * sh.dt_s;
        };
        if (@mod(now, interval) != 0) return;
        if (!t.restored) t.restored = true;
        var pt = cpuNs();
        if (comptime sys.is_windows) {
            t.acc_busy_us = 0;
            t.acc_pkg_j = 0;
            t.acc_pkg_known = false;
            t.acc_gpu_j = @splat(0);
            return;
        }
        if (sys.is_macos) {
            t.acc_busy_us = 0;
            t.acc_pkg_j = 0;
            t.acc_pkg_known = false;
            t.acc_gpu_j = @splat(0);
            t.tickTrees(now, &pt);
            t.endTick(now, &pt);
            return;
        }
        t.refreshLeases(false);
        mark(0, &pt);
        t.discover(now);
        mark(1, &pt);
        const now_ns = sys.monoNs();
        // per-job cgroup counters
        var total_job_cpu: f64 = 0;
        for (t.jobs.items) |j| {
            if (!j.alive) continue;
            t.sampleJob(j, now_ns);
            total_job_cpu += j.cpu_delta_us;
        }
        mark(2, &pt);
        t.sampleGpu(col, now);
        mark(3, &pt);
        // energy apportioning
        const busy = @max(t.acc_busy_us, total_job_cpu);
        var sm_total: [nvml_mod.max_devs]f64 = @splat(0);
        var lock_holders: usize = 0;
        for (t.jobs.items) |j| {
            if (!j.alive) continue;
            if (j.sm_seen) sm_total[0] += j.sm_now;
            if (j.lease.gpu_lock) lock_holders += 1;
        }
        var gpu_j: f64 = 0;
        for (t.acc_gpu_j) |x| gpu_j += x;
        for (t.jobs.items) |j| {
            if (!j.alive) continue;
            var ej: f64 = 0;
            if (t.acc_pkg_known and busy > 0) ej = t.acc_pkg_j * (j.cpu_delta_us / busy);
            var eg: f64 = 0;
            if (sm_total[0] > 0) {
                eg = gpu_j * (j.sm_now / sm_total[0]);
            } else if (lock_holders > 0 and j.lease.gpu_lock) {
                eg = gpu_j / @as(f64, @floatFromInt(lock_holders));
            }
            j.e_cpu_j += ej;
            j.e_gpu_j += eg;
            const w = (ej + eg) / @as(f64, interval);
            t.record(j, now, S.w, @intFromFloat(@round(w * 10)));
            if (j.vram_now > 0 or j.sm_seen) {
                t.record(j, now, S.vram, @intCast(j.vram_now >> 20));
                t.record(j, now, S.sm, @intFromFloat(@round(j.sm_now)));
            }
        }
        t.acc_busy_us = 0;
        t.acc_pkg_j = 0;
        t.acc_pkg_known = false;
        t.acc_gpu_j = @splat(0);
        t.endTick(now, &pt);
    }

    /// Drop finished jobs (summary line), persist and apply retention.
    fn endTick(t: *Tracker, now: i64, pt: *u64) void {
        // finished jobs: cgroup (or process tree) gone
        var i: usize = 0;
        while (i < t.jobs.items.len) {
            const j = t.jobs.items[i];
            if (!j.alive and now - j.last_seen > 10) {
                t.finish(j, now);
                _ = t.jobs.swapRemove(i);
                t.destroyJob(j);
            } else i += 1;
        }
        mark(5, pt);
        if (now - t.last_persist >= 60) {
            t.persist(now);
            t.last_persist = now;
        }
        if (now - t.last_retention >= 86400) {
            t.retention(now);
            t.last_retention = now;
        }
        mark(4, pt);
    }

    // ------------------------------------------------------------ macOS trees

    /// Leases with a pid become jobs; each job's process tree is walked in
    /// one process table snapshot.
    fn tickTrees(t: *Tracker, now: i64, pt: *u64) void {
        t.refreshLeases(true);
        mark(0, pt);
        for (t.jobs.items) |j| j.alive = false;
        var want_new = false;
        for (t.leases.items) |l| {
            if (l.pid <= 0) continue;
            const j = t.jobOfLease(l.id.get()) orelse {
                want_new = true;
                continue;
            };
            if (j.tree_root != l.pid) t.restartTree(j, l);
            j.alive = true;
        }
        var any = want_new;
        for (t.jobs.items) |j| any = any or j.alive;
        if (!any) return;
        if (!t.table.load(t.gpa)) return;
        mark(1, pt);
        // a lease becomes a job once its process is seen (a lease whose
        // process has ended is not tracked again)
        if (want_new) for (t.leases.items) |l| {
            if (l.pid <= 0 or t.jobOfLease(l.id.get()) != null) continue;
            if (t.jobs.items.len >= max_jobs) break;
            if (!t.table.has(@intCast(l.pid))) continue;
            t.addTreeJob(l, now) catch {};
        };
        const now_ns = sys.monoNs();
        for (t.jobs.items) |j| {
            if (!j.alive) continue;
            t.sampleTree(j, now, now_ns);
        }
        mark(2, pt);
    }

    fn jobOfLease(t: *Tracker, id: []const u8) ?*Job {
        for (t.jobs.items) |j| if (std.mem.eql(u8, j.lease.id.get(), id)) return j;
        return null;
    }

    fn treeUnit(buf: *Str, l: Lease) void {
        if (l.run_unit.len > 0) return buf.set(l.run_unit.get());
        if (l.unit.len > 0) return buf.set(l.unit.get());
        var b: [32]u8 = undefined;
        buf.set(std.fmt.bufPrint(&b, "pid-{d}", .{l.pid}) catch "pid");
    }

    fn addTreeJob(t: *Tracker, l: Lease, now: i64) !void {
        const tr = try t.gpa.create(Tree);
        tr.* = .{};
        const j = t.gpa.create(Job) catch |e| {
            t.gpa.destroy(tr);
            return e;
        };
        j.* = .{ .lease = l, .start = grantTime(l.granted, now), .seen_start = now, .last_seen = now, .tree = tr, .tree_root = @intCast(l.pid) };
        treeUnit(&j.unit, l);
        j.clearBlock(now - @mod(now, interval));
        t.jobs.append(t.gpa, j) catch |e| {
            t.destroyJob(j);
            return e;
        };
        t.restore(j);
    }

    /// The lease's pid changed (a restarted unit or pidfile): follow the new
    /// tree; the job's totals keep counting.
    fn restartTree(t: *Tracker, j: *Job, l: Lease) void {
        _ = t;
        j.tree_root = @intCast(l.pid);
        j.tree_start = 0;
        j.tree.?.members.clearRetainingCapacity();
        treeUnit(&j.unit, l);
    }

    fn sampleTree(t: *Tracker, j: *Job, now: i64, now_ns: u64) void {
        const tr = j.tree.?;
        if (j.tree_start == 0) {
            for (t.table.procs.items) |p| if (p.pid == j.tree_root) {
                j.tree_start = p.start_us;
            };
            if (j.tree_start == 0) {
                j.alive = false;
                return;
            }
        }
        const ok = tr.sample(t.gpa, t.table.procs.items, j.tree_root, j.tree_start, &t.reader) catch false;
        if (!ok) {
            j.alive = false;
            return;
        }
        j.last_seen = now;
        const dt = if (j.prev_ns > 0) @as(f64, @floatFromInt(now_ns - j.prev_ns)) / 1e9 else 0;
        j.cpu_delta_us = 0;
        // a root older than the grant (hold --pid of a shell): its earlier
        // CPU time is not the job's
        if (j.cpu_base == null) {
            const root_s: f64 = @as(f64, @floatFromInt(j.tree_start)) / 1e6;
            if (j.lease.granted > 0 and root_s < j.lease.granted - 2) {
                j.life_base = .{ tr.u, tr.s };
            }
        }
        const user_us = (tr.u -| j.life_base[0]) / 1000;
        const sys_us = (tr.s -| j.life_base[1]) / 1000;
        t.recordCpu(j, now, dt, .{ .usage_us = user_us + sys_us, .user_us = user_us, .system_us = sys_us });
        t.recordMem(j, now, tr.mem);
        t.recordIo(j, now, dt, .{ tr.rd, tr.wr });
        if (tr.has_e) {
            if (j.prev_e) |e0| if (dt > 0) {
                const ej = @as(f64, @floatFromInt(tr.e -| e0)) / 1e9;
                j.e_cpu_j += ej;
                t.record(j, now, S.w, @intFromFloat(@round(ej / dt * 10)));
            };
            j.prev_e = tr.e;
        }
        j.prev_ns = now_ns;
    }

    fn readFd(fd: sys.Fd, buf: []u8) ?[]const u8 {
        if (!sys.isValidFd(fd)) return null;
        return sys.preadAll(fd, buf) catch null;
    }

    fn sampleJob(t: *Tracker, j: *Job, now_ns: u64) void {
        var buf: [4096]u8 = undefined;
        const dt = if (j.prev_ns > 0) @as(f64, @floatFromInt(now_ns - j.prev_ns)) / 1e9 else 0;
        j.cpu_delta_us = 0;
        const now: i64 = sys.now();
        const cpu_text = readFd(j.fds[0], &buf) orelse {
            j.alive = false;
            return;
        };
        j.last_seen = now;
        const cs = parse.parseCpuStat(cpu_text);
        t.recordCpu(j, now, dt, cs);
        if (readFd(j.fds[1], &buf)) |m| if (parse.parseU64(std.mem.trim(u8, m, " \n"))) |cur| {
            t.recordMem(j, now, cur);
        };
        if (readFd(j.fds[2], &buf)) |m| if (parse.parseU64(std.mem.trim(u8, m, " \n"))) |pk| {
            j.mem_peak = @max(j.mem_peak, pk);
        };
        if (readFd(j.fds[3], &buf)) |m| t.recordIo(j, now, dt, parse.parseIoStat(m));
        for (0..3) |k| {
            const text = readFd(j.fds[4 + k], &buf) orelse continue;
            const ps = parse.parsePressure(text);
            const v = ps.some_us orelse continue;
            if (j.psi_base[k] == null) j.psi_base[k] = v;
            if (j.prev_psi[k]) |p| if (dt > 0) {
                t.record(j, now, S.psi_cpu + k, @intFromFloat(@round(@min(100, @as(f64, @floatFromInt(v -| p)) / (dt * 1e4)))));
            };
            j.prev_psi[k] = v;
            j.psi_us[k] = v;
        }
        j.prev_ns = now_ns;
    }

    /// Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline.
    fn recordCpu(t: *Tracker, j: *Job, now: i64, dt: f64, cs: parse.CpuStat) void {
        if (j.cpu_base == null) j.cpu_base = cs;
        if (j.prev_cpu) |p| if (dt > 0) {
            const du = @as(f64, @floatFromInt(cs.usage_us -| p.usage_us));
            j.cpu_delta_us = du;
            const cores = du / 1e6 / dt;
            t.record(j, now, S.cpu, @intFromFloat(@round(cores * 100)));
            t.record(j, now, S.cpu_sys, @intFromFloat(@round(@as(f64, @floatFromInt(cs.system_us -| p.system_us)) / 1e6 / dt * 100)));
            j.cores_max = @max(j.cores_max, cores);
            const b: usize = @intFromFloat(@min(255, @round(cores * 4)));
            j.hist[b] += 1;
            j.spark[j.spark_head] = @floatCast(cores);
            j.spark_head = (j.spark_head + 1) % j.spark.len;
        };
        j.prev_cpu = cs;
        j.cpu = cs;
    }

    /// Memory in use now (bytes): the mem series, average and peak.
    fn recordMem(t: *Tracker, j: *Job, now: i64, cur: u64) void {
        t.record(j, now, S.mem, @intCast(cur >> 20));
        j.mem_sum += @floatFromInt(cur);
        j.mem_n += 1;
        j.mem_peak = @max(j.mem_peak, cur);
    }

    /// Cumulative disk bytes read and written: the io.r and io.w series.
    fn recordIo(t: *Tracker, j: *Job, now: i64, dt: f64, io: [2]u64) void {
        if (j.io_base == null) j.io_base = io;
        if (j.prev_io) |p| if (dt > 0) {
            t.record(j, now, S.io_r, @intFromFloat(parse.sig(@as(f64, @floatFromInt(io[0] -| p[0])) / 1024 / dt, 2)));
            t.record(j, now, S.io_w, @intFromFloat(parse.sig(@as(f64, @floatFromInt(io[1] -| p[1])) / 1024 / dt, 2)));
        };
        j.prev_io = io;
        j.io = io;
    }

    /// Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup.
    /// NVML per-process queries cost ~1.5 ms each, so they run every 10 s and the
    /// values are held in between (also skipped when no job is running).
    fn sampleGpu(t: *Tracker, col: *collect.Collector, now: i64) void {
        if (comptime !sys.is_linux) return;
        const nv = &(col.nv orelse return);
        var any = false;
        for (t.jobs.items) |j| any = any or j.alive;
        if (any and now - t.last_gpu_query >= gpu_every) {
            t.last_gpu_query = now;
            for (t.jobs.items) |j| {
                j.vram_now = 0;
                j.sm_now = 0;
                j.sm_seen = false;
            }
            for (0..nv.n) |d| {
                var pt = cpuNs();
                const np = nv.processes(d, t.procs_buf);
                mark(6, &pt);
                for (t.procs_buf[0..np]) |p| {
                    const ji = t.jobOfPid(p.pid) orelse continue;
                    const j = t.jobs.items[ji];
                    if (p.used_gpu_memory < (1 << 50)) j.vram_now += p.used_gpu_memory;
                }
                mark(6, &pt);
                const nu = nv.processUtil(d, t.putil_buf);
                mark(7, &pt);
                // several samples per pid are possible: average them per pid
                const ps = t.putil_buf[0..nu];
                for (ps, 0..) |u, k| {
                    var dup = false;
                    for (ps[0..k]) |e| dup = dup or e.pid == u.pid;
                    if (dup) continue;
                    var sum: f64 = 0;
                    var cnt: f64 = 0;
                    for (ps[k..]) |e| if (e.pid == u.pid) {
                        sum += @floatFromInt(e.sm_util);
                        cnt += 1;
                    };
                    const ji = t.jobOfPid(u.pid) orelse continue;
                    const j = t.jobs.items[ji];
                    j.sm_now += sum / cnt;
                    j.sm_seen = true;
                }
            }
            for (t.jobs.items) |j| j.sm_now = @min(j.sm_now, 100);
        }
        for (t.jobs.items) |j| {
            if (!j.alive) continue;
            j.vram_peak = @max(j.vram_peak, j.vram_now);
            if (j.sm_seen) {
                j.sm_sum += j.sm_now;
                j.sm_n += 1;
                if (j.sm_now > 0) j.gpu_active_s += interval;
            }
        }
    }

    fn jobOfPid(t: *Tracker, pid: u32) ?usize {
        var pb: [64]u8 = undefined;
        const p = sys.fmtz(&pb, "/proc/{d}/cgroup", .{pid}) catch return null;
        var b: [1024]u8 = undefined;
        const text = sys.readSmall(p, &b) orelse return null;
        const cg = parse.cgroupV2Path(text) orelse return null;
        for (t.jobs.items, 0..) |j, i| {
            if (j.alive and std.mem.indexOf(u8, cg, j.unit.get()) != null) return i;
        }
        return null;
    }

    fn record(t: *Tracker, j: *Job, now: i64, s: usize, v: i64) void {
        if (now >= j.block_start + @as(i64, block_slots) * interval) {
            t.flushBlock(j);
            j.clearBlock(now - @mod(now, interval));
        }
        if (now < j.block_start) return;
        const slot: usize = @intCast(@divFloor(now - j.block_start, interval));
        j.block[s][slot] = @intCast(std.math.clamp(v, std.math.minInt(i32) + 1, std.math.maxInt(i32)));
        j.block_used = true;
        j.last[s] = v;
    }

    // ------------------------------------------------------------ files

    fn dayStart(ts: i64) i64 {
        return ts - @mod(ts, 86400);
    }

    /// Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
    fn flushBlock(t: *Tracker, j: *Job) void {
        if (!j.block_used) return;
        var p = codec.Buf.init(t.gpa);
        defer p.deinit();
        encodeBlock(&p, &t.scratch, j.lease.id.get(), j.unit.get(), j.block_start, &j.block) catch return;
        var frame = codec.Buf.init(t.gpa);
        defer frame.deinit();
        frame.int(u32, @intCast(p.len())) catch return;
        frame.int(u32, sys.crc32(p.items())) catch return;
        frame.bytes(p.items()) catch return;
        var pb: [1024]u8 = undefined;
        const path = sys.fmtz(&pb, "{s}/{d}.vjs", .{ t.jobs_dir, dayStart(j.block_start) }) catch return;
        const fd = sys.openFlags(path, .{ .ACCMODE = .WRONLY, .CREAT = true, .APPEND = true }, 0o600) catch return;
        defer sys.close(fd);
        sys.writeAll(fd, frame.items()) catch return;
        _ = sys.fsync(fd);
        j.block_used = false;
    }

    fn finish(t: *Tracker, j: *Job, now: i64) void {
        t.flushBlock(j);
        t.closeJob(j);
        var b = codec.Buf.init(t.gpa);
        defer b.deinit();
        summaryJson(&b, j, now) catch return;
        b.byte('\n') catch return;
        const tm = sys.localTm(now);
        _ = tm;
        var pb: [1024]u8 = undefined;
        const path = sys.fmtz(&pb, "{s}/{s}.jsonl", .{ t.jobs_dir, monthName(now) }) catch return;
        const fd = sys.openFlags(path, .{ .ACCMODE = .WRONLY, .CREAT = true, .APPEND = true }, 0o600) catch return;
        defer sys.close(fd);
        sys.writeAll(fd, b.items()) catch return;
        _ = sys.fsync(fd);
    }

    /// Persist live accumulators so a daemon restart keeps job energy and peaks.
    fn persist(t: *Tracker, now: i64) void {
        _ = now;
        var b = codec.Buf.init(t.gpa);
        defer b.deinit();
        for (t.jobs.items) |j| {
            if (!j.alive) continue;
            var tmp: [512]u8 = undefined;
            const line = std.fmt.bufPrint(&tmp, "{s} {d} {d:.3} {d:.3} {d:.3} {d} {d} {d:.1} {d} {d:.1}\n", .{ j.unit.get(), j.start, j.e_cpu_j, j.e_gpu_j, j.cores_max, j.mem_peak, j.vram_peak, j.sm_sum, j.sm_n, j.gpu_active_s }) catch continue;
            b.bytes(line) catch return;
        }
        sys.writeAtomic(t.jobs_dir, "live.state", b.items()) catch {};
    }

    fn restore(t: *Tracker, j: *Job) void {
        var pb: [1024]u8 = undefined;
        const path = sys.fmtz(&pb, "{s}/live.state", .{t.jobs_dir}) catch return;
        const data = sys.readFileAlloc(t.gpa, path, 1 << 20) catch return;
        defer t.gpa.free(data);
        var it = std.mem.splitScalar(u8, data, '\n');
        while (it.next()) |line| {
            var f = std.mem.tokenizeScalar(u8, line, ' ');
            const unit = f.next() orelse continue;
            if (!std.mem.eql(u8, unit, j.unit.get())) continue;
            const st = std.fmt.parseInt(i64, f.next() orelse "0", 10) catch j.start;
            if (sys.saneTime(st)) j.start = st;
            j.e_cpu_j = std.fmt.parseFloat(f64, f.next() orelse "0") catch 0;
            j.e_gpu_j = std.fmt.parseFloat(f64, f.next() orelse "0") catch 0;
            j.cores_max = std.fmt.parseFloat(f64, f.next() orelse "0") catch 0;
            j.mem_peak = std.fmt.parseInt(u64, f.next() orelse "0", 10) catch 0;
            j.vram_peak = std.fmt.parseInt(u64, f.next() orelse "0", 10) catch 0;
            j.sm_sum = std.fmt.parseFloat(f64, f.next() orelse "0") catch 0;
            j.sm_n = std.fmt.parseInt(u64, f.next() orelse "0", 10) catch 0;
            j.gpu_active_s = std.fmt.parseFloat(f64, f.next() orelse "0") catch 0;
            return;
        }
    }

    fn retention(t: *Tracker, now: i64) void {
        var it = sys.DirIter.open(t.jobs_dir) orelse return;
        defer it.close();
        const cutoff = now -| t.cfg.jobs_retention;
        var names: std.ArrayList([64]u8) = .empty;
        defer names.deinit(t.gpa);
        while (it.next()) |name| {
            var old = false;
            if (std.mem.endsWith(u8, name, ".vjs")) {
                const s = std.fmt.parseInt(i64, name[0 .. name.len - 4], 10) catch continue;
                old = s +| 86400 < cutoff;
            } else if (std.mem.endsWith(u8, name, ".jsonl") and name.len == 13) {
                // YYYY-MM.jsonl: drop when the whole month is past the cutoff
                const y = std.fmt.parseInt(i32, name[0..4], 10) catch continue;
                const m = std.fmt.parseInt(i32, name[5..7], 10) catch continue;
                const month_end = monthStart(if (m == 12) y + 1 else y, if (m == 12) 1 else m + 1);
                old = month_end < cutoff;
            }
            if (old and name.len < 64) {
                var nb: [64]u8 = undefined;
                @memcpy(nb[0..name.len], name);
                nb[name.len] = 0;
                names.append(t.gpa, nb) catch {};
            }
        }
        for (names.items) |*nb| {
            var pb: [1024]u8 = undefined;
            const p = sys.fmtz(&pb, "{s}/{s}", .{ t.jobs_dir, std.mem.sliceTo(nb, 0) }) catch continue;
            sys.unlink(p);
        }
    }

    // ------------------------------------------------------------ API

    /// JSON for the 'j' request: live jobs plus summaries ended since `since`.
    pub fn writeJson(t: *Tracker, out: *codec.Buf, since: i64) !void {
        const now = sys.now();
        try out.bytes("{\"live\":[");
        var first = true;
        for (t.jobs.items) |j| {
            if (!j.alive) continue;
            if (!first) try out.byte(',');
            first = false;
            try liveJson(out, j, now);
        }
        try out.bytes("],\"done\":[");
        if (since > 0) try appendSummaries(t.gpa, t.jobs_dir, since, out);
        // agent-coord is optional: say whether its state file exists
        var pb: [1024]u8 = undefined;
        const found = if (sys.fmtz(&pb, "{s}/state.json", .{t.cfg.agent_coord_dir})) |p| sys.mtimeNs(p) != null else |_| false;
        try out.bytes(if (found) "],\"agent_coord\":true}" else "],\"agent_coord\":false}");
    }

    /// Series of one job (by lease id or unit) as a query result.
    pub fn series(t: *Tracker, key: []const u8) !store.Result {
        var live: ?*Job = null;
        for (t.jobs.items) |j| if (std.mem.eql(u8, j.lease.id.get(), key) or std.mem.eql(u8, j.unit.get(), key)) {
            live = j;
        };
        var res = try readJobSeries(t.gpa, t.jobs_dir, key, if (live) |j| j.start else 0);
        if (live) |j| {
            if (j.block_used) {
                for (0..NS) |s| {
                    var v64: [block_slots]i64 = undefined;
                    for (j.block[s], 0..) |x, i| v64[i] = if (x == std.math.minInt(i32)) MISSING else x;
                    res.addRawSlots(s, j.block_start, interval, &v64, series_scales[s]);
                }
            }
        }
        return res;
    }
};

// ---------------------------------------------------------------- encoding helpers

fn encodeBlock(p: *codec.Buf, scratch: *codec.Scratch, lease: []const u8, unit: []const u8, start: i64, block: *const [NS][block_slots]i32) !void {
    try p.str(lease);
    try p.str(unit);
    try p.int(i64, start);
    try p.int(u32, interval);
    try p.int(u32, block_slots);
    try p.varint(NS);
    var v64: [block_slots]i64 = undefined;
    for (0..NS) |s| {
        try p.str(series_names[s]);
        try p.varint(series_scales[s]);
        for (block[s], 0..) |x, i| v64[i] = if (x == std.math.minInt(i32)) MISSING else x;
        try codec.encodeColumn(scratch, p, &v64);
    }
}

/// Read every block of job `key` from jobs/*.vjs into a Result at 2 s steps.
pub fn readJobSeries(gpa: Allocator, dir: []const u8, key: []const u8, start_hint: i64) !store.Result {
    // find time range first
    var lo: i64 = std.math.maxInt(i64);
    var hi: i64 = std.math.minInt(i64);
    var files: std.ArrayList(i64) = .empty;
    defer files.deinit(gpa);
    if (sys.DirIter.open(dir)) |it_c| {
        var it = it_c;
        defer it.close();
        while (it.next()) |name| {
            if (!std.mem.endsWith(u8, name, ".vjs")) continue;
            const d = std.fmt.parseInt(i64, name[0 .. name.len - 4], 10) catch continue;
            if (!sys.saneTime(d)) continue;
            if (start_hint > 0 and d + 86400 < start_hint) continue;
            try files.append(gpa, d);
        }
    }
    std.mem.sort(i64, files.items, {}, std.sort.asc(i64));
    var blocks: std.ArrayList([]u8) = .empty; // payload copies matching key
    defer {
        for (blocks.items) |b| gpa.free(b);
        blocks.deinit(gpa);
    }
    for (files.items) |d| {
        var pb: [1024]u8 = undefined;
        const data = sys.readFileAlloc(gpa, try sys.fmtz(&pb, "{s}/{d}.vjs", .{ dir, d }), 1 << 30) catch continue;
        defer gpa.free(data);
        var it = FrameIter{ .data = data };
        while (it.next()) |payload| {
            var r = codec.Reader.init(payload);
            const lease = r.str() catch continue;
            const unit = r.str() catch continue;
            if (!std.mem.eql(u8, lease, key) and !std.mem.eql(u8, unit, key)) continue;
            const st = r.int(i64) catch continue;
            // a CRC-valid block with an absurd start would overflow below
            if (!sys.saneTime(st)) continue;
            lo = @min(lo, st);
            hi = @max(hi, st + block_slots * interval);
            try blocks.append(gpa, try gpa.dupe(u8, payload));
        }
    }
    if (start_hint > 0 and sys.saneTime(start_hint)) {
        lo = @min(lo, start_hint - @mod(start_hint, interval));
        hi = @max(hi, sys.now() + interval);
    }
    if (lo > hi) {
        lo = 0;
        hi = interval;
    }
    // keep at most ~4000 buckets
    const span = hi - lo;
    const step: u32 = @intCast(@max(interval, @divFloor(span + 3999, 4000)));
    const aligned_step: u32 = step + (interval - step % interval) % interval;
    var res = try store.newResult(gpa, &series_names, lo, hi, aligned_step, "job");
    for (res.series, 0..) |*s, i| s.scale = series_scales[i];
    var u: std.ArrayList(u64) = .empty;
    defer u.deinit(gpa);
    var col: [block_slots]i64 = undefined;
    for (blocks.items) |payload| {
        var r = codec.Reader.init(payload);
        _ = r.str() catch continue;
        _ = r.str() catch continue;
        const st = r.int(i64) catch continue;
        const iv = r.int(u32) catch continue;
        const n = r.int(u32) catch continue;
        if (n != block_slots or iv != interval) continue;
        const ns = r.varint() catch continue;
        var k: u64 = 0;
        while (k < ns) : (k += 1) {
            const name = r.str() catch break;
            const scale = r.varint() catch break;
            codec.decodeColumn(&r, &col, &u, gpa) catch break;
            if (scale == 0 or scale > std.math.maxInt(u32)) continue;
            for (series_names, 0..) |sn, si| if (std.mem.eql(u8, sn, name)) {
                res.addRawSlots(si, st, iv, &col, @intCast(scale));
            };
        }
    }
    return res;
}

pub const FrameIter = struct {
    data: []const u8,
    pos: usize = 0,
    pub fn next(f: *FrameIter) ?[]const u8 {
        if (f.data.len - f.pos < 8) return null;
        const len = std.mem.readInt(u32, f.data[f.pos..][0..4], .little);
        const crc = std.mem.readInt(u32, f.data[f.pos + 4 ..][0..4], .little);
        if (len > f.data.len - f.pos - 8) return null;
        const payload = f.data[f.pos + 8 ..][0..len];
        if (sys.crc32(payload) != crc) return null;
        f.pos += 8 + len;
        return payload;
    }
};

fn jstr(v: ?std.json.Value) []const u8 {
    const x = v orelse return "";
    return if (x == .string) x.string else "";
}

fn jnum(v: ?std.json.Value) f64 {
    const x = v orelse return 0;
    return switch (x) {
        .integer => |i| @floatFromInt(i),
        .float => |f| f,
        .number_string => |s| std.fmt.parseFloat(f64, s) catch 0,
        else => 0,
    };
}

/// The text of the top-level "leases": [...] array of agent-coord's state.json.
pub fn leasesSlice(data: []const u8) ?[]const u8 {
    const key = "\"leases\"";
    const at = std.mem.indexOf(u8, data, key) orelse return null;
    var i = at + key.len;
    while (i < data.len and data[i] != '[') : (i += 1) {
        if (data[i] != ' ' and data[i] != ':' and data[i] != '\n' and data[i] != '\t' and data[i] != '\r') return null;
    }
    const start = i;
    var depth: usize = 0;
    var in_str = false;
    while (i < data.len) : (i += 1) {
        const ch = data[i];
        if (in_str) {
            if (ch == '\\') i += 1 else if (ch == '"') in_str = false;
            continue;
        }
        switch (ch) {
            '"' => in_str = true,
            '[', '{' => depth += 1,
            ']', '}' => {
                depth -= 1;
                if (depth == 0) return data[start .. i + 1];
            },
            else => {},
        }
    }
    return null;
}

pub fn jsonStr(b: *codec.Buf, s: []const u8) !void {
    try b.byte('"');
    for (s) |ch| switch (ch) {
        '"' => try b.bytes("\\\""),
        '\\' => try b.bytes("\\\\"),
        '\n' => try b.bytes("\\n"),
        '\r' => try b.bytes("\\r"),
        '\t' => try b.bytes("\\t"),
        0...8, 11, 12, 14...31 => {
            var tmp: [8]u8 = undefined;
            try b.bytes(std.fmt.bufPrint(&tmp, "\\u{x:0>4}", .{ch}) catch unreachable);
        },
        else => try b.byte(ch),
    };
    try b.byte('"');
}

fn kv(b: *codec.Buf, key: []const u8, comptime f: []const u8, v: anytype) !void {
    var tmp: [128]u8 = undefined;
    try b.byte(',');
    try jsonStr(b, key);
    try b.byte(':');
    try b.bytes(std.fmt.bufPrint(&tmp, f, .{v}) catch "0");
}

fn coresP95(j: *const Job) f64 {
    var n: u64 = 0;
    for (j.hist) |x| n += x;
    if (n == 0) return 0;
    const target = (n * 95 + 99) / 100;
    var acc: u64 = 0;
    for (j.hist, 0..) |x, i| {
        acc += x;
        if (acc >= target) return @as(f64, @floatFromInt(i)) / 4;
    }
    return j.cores_max;
}

fn commonJson(b: *codec.Buf, j: *const Job, now: i64) !void {
    try b.bytes("{\"v\":1,\"lease\":");
    try jsonStr(b, j.lease.id.get());
    try b.bytes(",\"unit\":");
    try jsonStr(b, j.unit.get());
    try b.bytes(",\"label\":");
    try jsonStr(b, j.lease.label.get());
    try b.bytes(",\"as\":");
    try jsonStr(b, j.lease.agent.get());
    try b.bytes(",\"repo\":");
    try jsonStr(b, j.lease.repo.get());
    try b.bytes(",\"locks\":");
    try jsonStr(b, j.lease.locks.get());
    try kv(b, "start", "{d}", j.start);
    try kv(b, "wall", "{d}", now - j.start);
    try kv(b, "res_cores", "{d:.2}", j.lease.cores);
    try kv(b, "res_mem", "{d:.0}", j.lease.mem);
    const base = j.cpu_base orelse j.cpu;
    const user_s = @as(f64, @floatFromInt(j.cpu.user_us -| base.user_us)) / 1e6;
    const sys_s = @as(f64, @floatFromInt(j.cpu.system_us -| base.system_us)) / 1e6;
    // CPU time since the cgroup was created when we saw it from the start
    const total_user = @as(f64, @floatFromInt(j.cpu.user_us)) / 1e6;
    const total_sys = @as(f64, @floatFromInt(j.cpu.system_us)) / 1e6;
    try kv(b, "cpu_user_s", "{d:.1}", total_user);
    try kv(b, "cpu_sys_s", "{d:.1}", total_sys);
    try kv(b, "cpu_seen_s", "{d:.1}", user_s + sys_s);
    const wall = @as(f64, @floatFromInt(@max(now - j.start, 1)));
    // without a grant time the cgroup may predate what we saw: use observed CPU only
    const avg = if (j.lease.granted > 0) (total_user + total_sys) / wall else (user_s + sys_s) / @as(f64, @floatFromInt(@max(now - j.seen_start, 1)));
    try kv(b, "cores_avg", "{d:.2}", avg);
    try kv(b, "cores_p95", "{d:.2}", coresP95(j));
    try kv(b, "cores_max", "{d:.2}", j.cores_max);
    try kv(b, "mem_peak", "{d}", j.mem_peak);
    try kv(b, "mem_avg", "{d:.0}", if (j.mem_n > 0) j.mem_sum / @as(f64, @floatFromInt(j.mem_n)) else 0);
    try kv(b, "io_r", "{d}", j.io[0]);
    try kv(b, "io_w", "{d}", j.io[1]);
    if (j.tree != null) {
        // macOS process trees: no pressure, no per-process GPU
        for ([_][]const u8{ "psi_cpu_s", "psi_mem_s", "psi_io_s", "vram_peak", "sm_avg", "gpu_active_s" }) |k| try kv(b, k, "{s}", "null");
    } else {
        try kv(b, "psi_cpu_s", "{d:.1}", @as(f64, @floatFromInt(j.psi_us[0])) / 1e6);
        try kv(b, "psi_mem_s", "{d:.1}", @as(f64, @floatFromInt(j.psi_us[1])) / 1e6);
        try kv(b, "psi_io_s", "{d:.1}", @as(f64, @floatFromInt(j.psi_us[2])) / 1e6);
        try kv(b, "vram_peak", "{d}", j.vram_peak);
        try kv(b, "sm_avg", "{d:.1}", if (j.sm_n > 0) j.sm_sum / @as(f64, @floatFromInt(j.sm_n)) else 0);
        try kv(b, "gpu_active_s", "{d:.0}", j.gpu_active_s);
    }
    try kv(b, "e_cpu_wh", "{d:.3}", j.e_cpu_j / 3600);
    try kv(b, "e_gpu_wh", "{d:.3}", j.e_gpu_j / 3600);
    try kv(b, "e_wh", "{d:.3}", (j.e_cpu_j + j.e_gpu_j) / 3600);
}

fn summaryJson(b: *codec.Buf, j: *const Job, now: i64) !void {
    try commonJson(b, j, now);
    try kv(b, "end", "{d}", now);
    try b.byte('}');
}

fn liveJson(b: *codec.Buf, j: *const Job, now: i64) !void {
    try commonJson(b, j, now);
    try b.bytes(",\"now\":{");
    var first = true;
    for (0..NS) |s| {
        if (j.last[s] == MISSING) continue;
        if (!first) try b.byte(',');
        first = false;
        var tmp: [64]u8 = undefined;
        try jsonStr(b, series_names[s]);
        try b.bytes(std.fmt.bufPrint(&tmp, ":{d}", .{@as(f64, @floatFromInt(j.last[s])) / @as(f64, @floatFromInt(series_scales[s]))}) catch "0");
    }
    try b.bytes("},\"spark\":[");
    for (0..j.spark.len) |i| {
        if (i > 0) try b.byte(',');
        const x = j.spark[(j.spark_head + i) % j.spark.len];
        var tmp: [32]u8 = undefined;
        try b.bytes(if (std.math.isNan(x)) "null" else (std.fmt.bufPrint(&tmp, "{d:.2}", .{x}) catch "null"));
    }
    try b.bytes("]}");
}

/// Unix time of a lease's grant (a float from state.json), or `now` when it
/// is missing or not a plausible time.
fn grantTime(granted: f64, now: i64) i64 {
    if (!(granted > 0)) return now;
    const t = sys.satI64(granted);
    return if (sys.saneTime(t)) t else now;
}

/// Latest time monthName handles: the end of year 9999. Larger times (a
/// client's `since`) would overflow the u16 year and loop for a long time.
const max_month_ts: i64 = 253_402_300_799;

pub fn monthName(ts: i64) []const u8 {
    const S2 = struct {
        threadlocal var buf: [16]u8 = undefined;
    };
    const es = std.time.epoch.EpochSeconds{ .secs = @intCast(std.math.clamp(ts, 0, max_month_ts)) };
    const yd = es.getEpochDay().calculateYearDay();
    const md = yd.calculateMonthDay();
    return std.fmt.bufPrint(&S2.buf, "{d:0>4}-{d:0>2}", .{ yd.year, md.month.numeric() }) catch "0000-00";
}

fn monthStart(y: i32, m: i32) i64 {
    // days from civil (Howard Hinnant)
    const yy: i64 = if (m <= 2) y - 1 else y;
    const era = @divFloor(yy, 400);
    const yoe = yy - era * 400;
    const mp: i64 = @mod(m + 9, 12);
    const doy = @divFloor(153 * mp + 2, 5);
    const doe = yoe * 365 + @divFloor(yoe, 4) - @divFloor(yoe, 100) + doy;
    return (era * 146097 + doe - 719468) * 86400;
}

/// Append summary objects (comma-separated) ended at or after `since`.
pub fn appendSummaries(gpa: Allocator, dir: []const u8, since: i64, out: *codec.Buf) !void {
    var names: std.ArrayList([16]u8) = .empty;
    defer names.deinit(gpa);
    if (sys.DirIter.open(dir)) |it_c| {
        var it = it_c;
        defer it.close();
        while (it.next()) |name| {
            if (name.len != 13 or !std.mem.endsWith(u8, name, ".jsonl")) continue;
            var nb: [16]u8 = undefined;
            @memcpy(nb[0..13], name);
            try names.append(gpa, nb);
        }
    }
    // directory order depends on the filesystem: sort for stable output
    std.mem.sort([16]u8, names.items, {}, struct {
        fn lt(_: void, a: [16]u8, b: [16]u8) bool {
            return std.mem.order(u8, a[0..13], b[0..13]) == .lt;
        }
    }.lt);
    const since_month = monthName(since);
    var first = true;
    for (names.items) |*nb| {
        const name = nb[0..13];
        if (std.mem.order(u8, name[0..7], since_month) == .lt) continue;
        var pb: [1024]u8 = undefined;
        const data = sys.readFileAlloc(gpa, try sys.fmtz(&pb, "{s}/{s}", .{ dir, name }), 256 << 20) catch continue;
        defer gpa.free(data);
        var it = std.mem.splitScalar(u8, data, '\n');
        while (it.next()) |line| {
            if (line.len < 2 or line[0] != '{' or line[line.len - 1] != '}') continue;
            const e = std.mem.indexOf(u8, line, "\"end\":") orelse continue;
            var k = e + 6;
            while (k < line.len and (std.ascii.isDigit(line[k]) or line[k] == '-')) k += 1;
            const end = std.fmt.parseInt(i64, line[e + 6 .. k], 10) catch continue;
            if (end < since) continue;
            if (!first) try out.byte(',');
            first = false;
            try out.bytes(line);
        }
    }
}

// ---------------------------------------------------------------- tests

const testing = std.testing;

test "leasesSlice extracts the array" {
    const s =
        \\{"leases": [{"id": "L1", "label": "a ] b", "locks": ["gpu"], "cores": 4.0}, {"id": "L2", "x": {"y": [1]}}], "queue": [], "messages": [{"text": "x"}]}
    ;
    const sl = leasesSlice(s).?;
    try testing.expect(std.mem.startsWith(u8, sl, "[{\"id\": \"L1\""));
    try testing.expect(std.mem.endsWith(u8, sl, "}]"));
    const v = try std.json.parseFromSlice(std.json.Value, testing.allocator, sl, .{});
    defer v.deinit();
    try testing.expectEqual(@as(usize, 2), v.value.array.items.len);
}

test "job block encode and read back" {
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const dir = try store.tmpDir(&pbuf, "jobs");
    defer store.rmTree(dir);
    var scratch = codec.Scratch.init(gpa);
    defer scratch.deinit();
    var block: [NS][block_slots]i32 = undefined;
    for (&block) |*col| @memset(col, std.math.minInt(i32));
    for (0..block_slots) |i| block[S.cpu][i] = @intCast(i * 10);
    block[S.mem][3] = 512;
    var p = codec.Buf.init(gpa);
    defer p.deinit();
    const start: i64 = 1_796_600_000;
    try encodeBlock(&p, &scratch, "L42", "agent-coord-L42-1.scope", start, &block);
    var frame = codec.Buf.init(gpa);
    defer frame.deinit();
    try frame.int(u32, @intCast(p.len()));
    try frame.int(u32, sys.crc32(p.items()));
    try frame.bytes(p.items());
    try frame.bytes(&.{ 9, 0, 0 }); // torn tail
    var nb: [64]u8 = undefined;
    try sys.writeAtomic(dir, try std.fmt.bufPrint(&nb, "{d}.vjs", .{start - @mod(start, 86400)}), frame.items());
    var res = try readJobSeries(gpa, dir, "L42", 0);
    defer res.deinit();
    const cpu = res.find("cpu").?;
    try testing.expectEqual(@as(u32, 100), cpu.scale);
    try testing.expectEqual(@as(i64, 1), cpu.aggs[0].n);
    try testing.expectEqual(@as(i64, 10), cpu.aggs[1].max);
    try testing.expectEqual(@as(i64, 512), res.find("mem").?.aggs[3].min);
}

test "monthName and monthStart" {
    try testing.expectEqualStrings("2026-12", monthName(1_796_600_000));
    try testing.expectEqual(@as(i64, 1_796_083_200), monthStart(2026, 12));
}

test "monthName clamps extreme times" {
    try testing.expectEqualStrings("1970-01", monthName(std.math.minInt(i64)));
    try testing.expectEqualStrings("9999-12", monthName(std.math.maxInt(i64)));
}

test "appendSummaries: month files in order, extreme since" {
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const dir = try store.tmpDir(&pbuf, "jobsum");
    defer store.rmTree(dir);
    // created out of order; most filesystems list them in creation or hash order
    try sys.writeAtomic(dir, "2026-11.jsonl", "{\"lease\":\"b\",\"end\":1793000000}\n");
    try sys.writeAtomic(dir, "2027-01.jsonl", "{\"lease\":\"c\",\"end\":1799000000}\n");
    try sys.writeAtomic(dir, "2026-10.jsonl", "{\"lease\":\"a\",\"end\":1790000000}\n");
    var out = codec.Buf.init(gpa);
    defer out.deinit();
    try appendSummaries(gpa, dir, 1, &out);
    try testing.expectEqualStrings("{\"lease\":\"a\",\"end\":1790000000},{\"lease\":\"b\",\"end\":1793000000},{\"lease\":\"c\",\"end\":1799000000}", out.items());
    out.clear();
    try appendSummaries(gpa, dir, std.math.maxInt(i64), &out);
    try testing.expectEqual(@as(usize, 0), out.len());
    try appendSummaries(gpa, dir, std.math.minInt(i64), &out);
    try testing.expect(out.len() > 0);
}

test "grantTime rejects implausible grants" {
    try testing.expectEqual(@as(i64, 5), grantTime(0, 5));
    try testing.expectEqual(@as(i64, 5), grantTime(std.math.nan(f64), 5));
    try testing.expectEqual(@as(i64, 5), grantTime(1e300, 5));
    try testing.expectEqual(@as(i64, 5), grantTime(std.math.inf(f64), 5));
    try testing.expectEqual(@as(i64, 1_790_000_000), grantTime(1_790_000_000.5, 5));
}

test "Str keeps whole names and cuts long text on a UTF-8 boundary" {
    var long: [300]u8 = @splat('u');
    try testing.expect(Str.fits(long[0..255]) and !Str.fits(&long));
    long[254] = 0xe2; // a 3-byte character starting at the limit
    long[255] = 0x82;
    long[256] = 0xac;
    var s: Str = .{};
    s.set(&long);
    try testing.expectEqual(@as(usize, 254), s.len);
    try testing.expect(std.unicode.utf8ValidateSlice(s.get()));
}

test "readJobSeries skips blocks with absurd start times or scales" {
    const gpa = testing.allocator;
    var pbuf: [512]u8 = undefined;
    const dir = try store.tmpDir(&pbuf, "jobsbad");
    defer store.rmTree(dir);
    var scratch = codec.Scratch.init(gpa);
    defer scratch.deinit();
    var block: [NS][block_slots]i32 = undefined;
    for (&block) |*col| @memset(col, 7);
    var frame = codec.Buf.init(gpa);
    defer frame.deinit();
    const good: i64 = 1_796_600_000;
    for ([_]i64{ std.math.maxInt(i64) - 100, std.math.minInt(i64) + 5, good }) |st| {
        var p = codec.Buf.init(gpa);
        defer p.deinit();
        try encodeBlock(&p, &scratch, "L9", "u", st, &block);
        try frame.int(u32, @intCast(p.len()));
        try frame.int(u32, sys.crc32(p.items()));
        try frame.bytes(p.items());
    }
    // a block whose cpu series claims a scale beyond u32
    {
        var p = codec.Buf.init(gpa);
        defer p.deinit();
        try p.str("L9");
        try p.str("u");
        try p.int(i64, good + 300);
        try p.int(u32, interval);
        try p.int(u32, block_slots);
        try p.varint(1);
        try p.str("cpu");
        try p.varint(1 << 40);
        var v64: [block_slots]i64 = @splat(1);
        try codec.encodeColumn(&scratch, &p, &v64);
        try frame.int(u32, @intCast(p.len()));
        try frame.int(u32, sys.crc32(p.items()));
        try frame.bytes(p.items());
    }
    var nb: [64]u8 = undefined;
    try sys.writeAtomic(dir, try std.fmt.bufPrint(&nb, "{d}.vjs", .{good - @mod(good, 86400)}), frame.items());
    // a file name near the i64 limits
    try sys.writeAtomic(dir, "9223372036854775807.vjs", frame.items());
    var res = try readJobSeries(gpa, dir, "L9", 1_796_000_000);
    defer res.deinit();
    try testing.expect(res.find("cpu").?.aggs.len > 0);
}

test "process tree: reaped children are counted once, escaped ones stop" {
    const gpa = testing.allocator;
    const Fake = struct {
        u: std.AutoHashMap(i32, Usage),
        pub fn read(f: *@This(), pid: i32) ?Usage {
            return f.u.get(pid);
        }
    };
    var f = Fake{ .u = std.AutoHashMap(i32, Usage).init(gpa) };
    defer f.u.deinit();
    var tr = Tree{};
    defer tr.deinit(gpa);
    const sortP = struct {
        fn s(p: []ProcEntry) void {
            std.mem.sort(ProcEntry, p, {}, struct {
                fn lt(_: void, a: ProcEntry, b: ProcEntry) bool {
                    return if (a.ppid != b.ppid) a.ppid < b.ppid else a.pid < b.pid;
                }
            }.lt);
        }
    }.s;
    // root 10 -> child 11 -> grandchild 12; 99 is unrelated
    var p1 = [_]ProcEntry{ .{ .pid = 99, .ppid = 1, .start_us = 1 }, .{ .pid = 10, .ppid = 1, .start_us = 5 }, .{ .pid = 11, .ppid = 10, .start_us = 6 }, .{ .pid = 12, .ppid = 11, .start_us = 7 } };
    sortP(&p1);
    try f.u.put(99, .{ .u = 1000 });
    try f.u.put(10, .{ .u = 100, .mem = 1 });
    try f.u.put(11, .{ .u = 200, .s = 20, .rd = 5, .mem = 2 });
    try f.u.put(12, .{ .u = 300, .e = 7, .has_e = true, .mem = 4 });
    try testing.expect(try tr.sample(gpa, &p1, 10, 5, &f));
    try testing.expectEqual(@as(u64, 600), tr.u);
    try testing.expectEqual(@as(u64, 7), tr.mem);
    try testing.expect(tr.has_e);
    // 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
    var p2 = [_]ProcEntry{ .{ .pid = 99, .ppid = 1, .start_us = 1 }, .{ .pid = 10, .ppid = 1, .start_us = 5 }, .{ .pid = 11, .ppid = 10, .start_us = 6 } };
    sortP(&p2);
    try f.u.put(11, .{ .u = 210, .s = 20, .cu = 350, .rd = 9, .mem = 2 });
    try testing.expect(try tr.sample(gpa, &p2, 10, 5, &f));
    // 600 + 10 (11) + the 50 that 12 used after its last sample
    try testing.expectEqual(@as(u64, 660), tr.u);
    try testing.expectEqual(@as(u64, 9), tr.rd);
    try testing.expectEqual(@as(u64, 7), tr.e);
    // 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
    // lived and was reaped in between (child time +40)
    var p3 = [_]ProcEntry{ .{ .pid = 10, .ppid = 1, .start_us = 5 }, .{ .pid = 14, .ppid = 1, .start_us = 9 } };
    sortP(&p3);
    try f.u.put(10, .{ .u = 100, .cu = 210 + 350 + 40, .mem = 1 });
    try testing.expect(try tr.sample(gpa, &p3, 10, 5, &f));
    try testing.expectEqual(@as(u64, 700), tr.u);
    try testing.expectEqual(@as(u64, 20), tr.s);
    // a pid reused by another process: the root is gone
    var p4 = [_]ProcEntry{.{ .pid = 10, .ppid = 1, .start_us = 50 }};
    try testing.expect(!try tr.sample(gpa, &p4, 10, 5, &f));
    try testing.expect(!try tr.sample(gpa, p4[0..0], 10, 5, &f));
}

test "JSON of a macOS tree job has null pressure and GPU fields" {
    const gpa = testing.allocator;
    var tr = Tree{};
    var j = Job{ .lease = .{}, .start = 100, .last_seen = 100, .tree = &tr };
    var b = codec.Buf.init(gpa);
    defer b.deinit();
    try summaryJson(&b, &j, 160);
    try testing.expect(std.mem.indexOf(u8, b.items(), "\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null,\"e_cpu_wh\"") != null);
    j.tree = null;
    b.clear();
    try summaryJson(&b, &j, 160);
    try testing.expect(std.mem.indexOf(u8, b.items(), "\"psi_cpu_s\":0.0") != null);
}

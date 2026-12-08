//! Linux sampler: /proc and /sys through file descriptors kept open and
//! re-read with pread, NVML through dlopen, RAPL through the vitals-rapl helper.
//! No process is spawned per sample.
const std = @import("std");
const sys = @import("sys.zig");
const parse = @import("parse.zig");
const series = @import("series.zig");
const nvml_mod = @import("nvml.zig");
const codec = @import("codec.zig");
const fsmod = @import("fs.zig");
const sensors = @import("sensors.zig");
const c = sys.c;
const Allocator = std.mem.Allocator;
const Registry = series.Registry;
const Sample = series.Sample;

pub const max_cores = 256;
const max_items = 32;
const rescan_ns = 60 * std.time.ns_per_s;
const slow_ns = 30 * std.time.ns_per_s;
const user_hz = 100;

const Name = struct {
    // NAME_MAX: any directory entry fits, so a stored name always compares
    // equal to the name it came from (a cut name never matched again, and the
    // entry was added anew on every rescan)
    buf: [255]u8 = undefined,
    len: usize = 0,
    fn fits(s: []const u8) bool {
        return s.len <= @as(Name, .{}).buf.len;
    }
    fn set(n: *Name, s: []const u8) void {
        const v = sys.utf8Prefix(s, n.buf.len);
        n.len = v.len;
        @memcpy(n.buf[0..n.len], v);
    }
    fn get(n: *const Name) []const u8 {
        return n.buf[0..n.len];
    }
};

const DiskState = struct { name: Name = .{}, r: u32 = 0, w: u32 = 0, u: u32 = 0, prev: ?[3]u64 = null, seen: bool = false };
const NetState = struct { name: Name = .{}, kind: Name = .{}, rx: u32 = 0, tx: u32 = 0, rxt: u32 = 0, txt: u32 = 0, prev: ?[2]u64 = null, seen: bool = false };
/// CPU frequency and per-core temperatures change slowly and some of their
/// reads cost an IPI per CPU, so they are read every 5 s and held.
const medium_ns = 5 * std.time.ns_per_s;
const max_coretemps = 128;
const TempState = struct { name: Name = .{}, fd: c.fd_t = -1, id: u32 = 0, last: ?i64 = null };
const AmdState = struct {
    dev: Name = .{},
    apu: bool = false,
    busy: c.fd_t = -1,
    vram: c.fd_t = -1,
    gtt: c.fd_t = -1,
    power: c.fd_t = -1,
    metrics: c.fd_t = -1,
    vram_total: u64 = 0,
    gtt_total: u64 = 0,
    ids: [10]u32 = undefined, // u vram vramt gtt gttt pw cpu soc gfx t
    temp: c.fd_t = -1,
};

/// Latest whole-machine readings for the job tracker.
pub const Shared = struct {
    dt_s: f64 = 0,
    busy_us: f64 = 0, // all-CPU busy time during the last interval
    pkg_w: ?f64 = null,
    gpu_w: [nvml_mod.max_devs]?f64 = @splat(null),
};

pub const Rapl = struct {
    mode: enum { none, direct, helper } = .none,
    fds: [2]c.fd_t = .{ -1, -1 },
    max: [2]u64 = .{ 0, 0 },
    pid: c.pid_t = -1,
    to: c.fd_t = -1,
    from: c.fd_t = -1,
    legacy: bool = false,
    prev: [2]?u64 = .{ null, null },
    prev_ns: u64 = 0,
    problem: []const u8 = "",

    const zone_e = [2][:0]const u8{ "/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj" };
    const zone_m = [2][:0]const u8{ "/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj" };

    pub fn init(r: *Rapl) void {
        if (!sys.exists(zone_e[0])) {
            r.problem = "no RAPL powercap zone";
            return;
        }
        var buf: [32]u8 = undefined;
        for (0..2) |i| {
            if (sys.readSmall(zone_m[i], &buf)) |s| r.max[i] = parse.parseU64(s) orelse 0;
        }
        if (sys.openRead(zone_e[0])) |fd| {
            var tmp: [32]u8 = undefined;
            if (sys.preadAll(fd, &tmp)) |_| {
                r.fds[0] = fd;
                r.fds[1] = sys.openRead(zone_e[1]) catch -1;
                r.mode = .direct;
                return;
            } else |_| sys.close(fd);
        } else |_| {}
        r.spawnHelper();
    }

    fn spawnHelper(r: *Rapl) void {
        var self_buf: [1024]u8 = undefined;
        var cand: [2][1024]u8 = undefined;
        var paths: [2]?[:0]const u8 = .{ null, null };
        const n = c.readlink("/proc/self/exe", &self_buf, self_buf.len - 1);
        if (n > 0) {
            const exe = self_buf[0..@intCast(n)];
            if (std.mem.lastIndexOfScalar(u8, exe, '/')) |slash| {
                paths[0] = sys.fmtz(&cand[0], "{s}/vitals-rapl", .{exe[0..slash]}) catch null;
            }
        }
        paths[1] = sys.z(&cand[1], "/usr/local/bin/vitals-rapl") catch null;
        for (paths) |maybe| {
            const p = maybe orelse continue;
            if (c.access(p.ptr, 1) != 0) continue; // X_OK
            if (r.tryHelper(p)) return;
        }
        r.problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
    }

    fn tryHelper(r: *Rapl, path: [:0]const u8) bool {
        var p_in: [2]c.fd_t = undefined;
        var p_out: [2]c.fd_t = undefined;
        if (c.pipe(&p_in) != 0) return false;
        if (c.pipe(&p_out) != 0) {
            sys.close(p_in[0]);
            sys.close(p_in[1]);
            return false;
        }
        for ([4]c.fd_t{ p_in[0], p_in[1], p_out[0], p_out[1] }) |fd| {
            _ = c.fcntl(fd, c.F.SETFD, @as(c_int, c.FD_CLOEXEC));
        }
        const pid = c.fork();
        if (pid < 0) {
            for ([4]c.fd_t{ p_in[0], p_in[1], p_out[0], p_out[1] }) |fd| sys.close(fd);
            return false;
        }
        if (pid == 0) {
            _ = c.dup2(p_in[0], 0);
            _ = c.dup2(p_out[1], 1);
            const devnull = c.open("/dev/null", .{ .ACCMODE = .WRONLY, .CLOEXEC = true });
            if (devnull >= 0) {
                _ = c.dup2(devnull, 2);
                if (devnull > 2) _ = c.close(devnull);
            }
            for ([4]c.fd_t{ p_in[0], p_in[1], p_out[0], p_out[1] }) |fd| {
                if (fd > 2) _ = c.close(fd);
            }
            const argv = [_:null]?[*:0]const u8{ path.ptr, null };
            const envp = [_:null]?[*:0]const u8{null};
            _ = c.execve(path.ptr, &argv, &envp);
            c._exit(127);
        }
        sys.close(p_in[0]);
        sys.close(p_out[1]);
        r.pid = pid;
        r.to = p_in[1];
        r.from = p_out[0];
        var line: [128]u8 = undefined;
        const first = r.readLine(&line) orelse {
            r.stopHelper();
            return false;
        };
        if (parse.parseU64(first) == null) {
            r.stopHelper();
            return false;
        }
        // probe the extended request; a legacy helper answers with one number
        const resp = r.request(&line) orelse {
            r.stopHelper();
            return false;
        };
        var f = parse.fields(resp);
        var count: usize = 0;
        while (f.next()) |_| count += 1;
        r.legacy = count < 4;
        r.mode = .helper;
        return true;
    }

    fn readLine(r: *Rapl, buf: []u8) ?[]const u8 {
        var n: usize = 0;
        while (n < buf.len) {
            var pfd = [1]c.pollfd{.{ .fd = r.from, .events = c.POLL.IN, .revents = 0 }};
            if (c.poll(&pfd, 1, 500) <= 0) return null;
            const k = c.read(r.from, buf[n..].ptr, buf.len - n);
            if (k <= 0) return null;
            n += @intCast(k);
            if (std.mem.indexOfScalar(u8, buf[0..n], '\n')) |nl| return std.mem.trim(u8, buf[0..nl], " \r");
        }
        return null;
    }

    fn request(r: *Rapl, buf: []u8) ?[]const u8 {
        sys.writeAll(r.to, "z\n") catch return null;
        return r.readLine(buf);
    }

    fn stopHelper(r: *Rapl) void {
        if (r.to >= 0) sys.close(r.to);
        if (r.from >= 0) sys.close(r.from);
        r.to = -1;
        r.from = -1;
        if (r.pid > 0) {
            _ = c.kill(r.pid, c.SIG.TERM);
            var st: c_int = 0;
            _ = c.waitpid(r.pid, &st, 0);
        }
        r.pid = -1;
        r.mode = .none;
    }

    pub fn deinit(r: *Rapl) void {
        if (r.mode == .helper) r.stopHelper();
        for (r.fds) |fd| if (fd >= 0) sys.close(fd);
    }

    /// Current (pkg, core) energy counters in microjoules.
    fn read(r: *Rapl) [2]?u64 {
        var out: [2]?u64 = .{ null, null };
        switch (r.mode) {
            .none => {},
            .direct => {
                var buf: [32]u8 = undefined;
                for (0..2) |i| {
                    if (r.fds[i] < 0) continue;
                    const s = sys.preadAll(r.fds[i], &buf) catch continue;
                    out[i] = parse.parseU64(std.mem.trim(u8, s, " \n"));
                }
            },
            .helper => {
                var line: [128]u8 = undefined;
                const resp = r.request(&line) orelse {
                    r.stopHelper();
                    r.problem = "vitals-rapl helper stopped answering";
                    return out;
                };
                out = parseHelperReply(resp, r.legacy, &r.max);
            },
        }
        return out;
    }

    /// "<pkg_uj> <core_uj> <pkg_max> <core_max>" ("-" if absent; a legacy
    /// helper sends only pkg). Each token is read in place, so a missing
    /// core max never takes the package's.
    fn parseHelperReply(resp: []const u8, legacy: bool, max: *[2]u64) [2]?u64 {
        var f = parse.fields(resp);
        var out: [2]?u64 = .{ parse.parseU64(f.next() orelse "-"), null };
        if (legacy) return out;
        out[1] = parse.parseU64(f.next() orelse "-");
        for (max) |*m| {
            const v = parse.parseU64(f.next() orelse "-");
            if (m.* == 0) m.* = v orelse 0;
        }
        return out;
    }

    /// Watts for (pkg, core) since the previous call.
    pub fn watts(r: *Rapl, now_ns: u64) [2]?f64 {
        const e = r.read();
        var out: [2]?f64 = .{ null, null };
        const dt = @as(f64, @floatFromInt(now_ns -% r.prev_ns)) / 1e9;
        for (0..2) |i| {
            if (e[i]) |cur| if (r.prev[i]) |p| if (dt > 0.05) {
                const d = parse.wrapDelta(cur, p, r.max[i]);
                out[i] = @as(f64, @floatFromInt(d)) / 1e6 / dt;
            };
            r.prev[i] = e[i];
        }
        r.prev_ns = now_ns;
        return out;
    }
};

pub const Linux = struct {
    gpa: Allocator,
    reg: *Registry,
    buf: []u8,
    cores_prev: []parse.CpuTicks,
    cores_cur: []parse.CpuTicks,
    ncores: usize = 0,
    total_prev: ?parse.CpuTicks = null,
    forks_prev: ?u64 = null,
    prev_ns: u64 = 0,
    fd_stat: c.fd_t = -1,
    fd_load: c.fd_t = -1,
    fd_mem: c.fd_t = -1,
    fd_vm: c.fd_t = -1,
    fd_disk: c.fd_t = -1,
    fd_net: c.fd_t = -1,
    fd_psi: [3]c.fd_t = .{ -1, -1, -1 },
    psi_prev: [3][2]?u64 = .{ .{ null, null }, .{ null, null }, .{ null, null } },
    vm_prev: ?parse.VmStat = null,
    fd_arc: c.fd_t = -1,
    arc_prev: ?parse.Arc = null,
    zram: [8]c.fd_t = @splat(-1),
    nzram: usize = 0,
    disks: [max_items]DiskState = undefined,
    ndisks: usize = 0,
    nets: [max_items]NetState = undefined,
    nnets: usize = 0,
    temps: [max_items]TempState = undefined,
    ntemps: usize = 0,
    amd: [4]AmdState = undefined,
    namd: usize = 0,
    nv: ?nvml_mod.Nvml = null,
    nv_ids: [nvml_mod.max_devs][12]u32 = undefined,
    nv_slow: [nvml_mod.max_devs][3]?f64 = @splat(.{ null, null, null }),
    last_slow_dev: u64 = 0,
    nv_paged: usize = 0,
    rapl: Rapl = .{},
    last_scan: u64 = 0,
    last_slow: u64 = 0,
    fs: fsmod.Fs = .{},
    cpu_name: Name = .{},
    boot_time: ?i64 = null,
    // CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo
    freq_fds: [max_cores]c.fd_t = @splat(-1),
    nfreq: usize = 0,
    fd_cpuinfo: c.fd_t = -1,
    mhz_last: ?f64 = null,
    last_medium: u64 = 0,
    // Intel coretemp "Core K" sensors mapped to logical CPUs (t.c.N)
    ct_fds: [max_coretemps]c.fd_t = @splat(-1),
    nct: usize = 0,
    ct_last: [max_coretemps]?i64 = @splat(null),
    ct_of_cpu: [max_cores]i16 = @splat(-1),
    ct_ids: [max_cores]u32 = undefined,
    ct_scanned: bool = false,
    shared: Shared = .{},
    /// every hwmon reading: the sensors panel (on demand), t.board and fan.N
    hw: sensors.Hwmon,
    board_id: ?u32 = null,
    fan_ids: [16]u32 = undefined,
    fan_items: [16]u16 = undefined,
    nfans: usize = 0,
    batt_id: ?u32 = null,
    batt_buf: [2048]u8 = undefined,
    // fixed ids
    id: struct {
        cpu: u32,
        usr: u32,
        sys: u32,
        iow: u32,
        nice: u32,
        load1: u32,
        load5: u32,
        load15: u32,
        mhz: u32,
        run: u32,
        blk: u32,
        forks: u32,
        psi: [6]u32,
        mtotal: u32,
        mavail: u32,
        mused: u32,
        mcache: u32,
        mfree: u32,
        mwired: u32,
        mapp: u32,
        swused: u32,
        swtotal: u32,
        swin: u32,
        swout: u32,
        majflt: u32,
        zorig: u32,
        zmem: u32,
        arc: u32,
        archit: u32,
        pkg: u32,
        core: u32,
        procs: u32,
        ag: [3]u32,
    } = undefined,
    core_ids: [max_cores]u32 = undefined,

    pub fn init(gpa: Allocator, reg: *Registry) !Linux {
        var l = Linux{
            .gpa = gpa,
            .reg = reg,
            .buf = try gpa.alloc(u8, 256 * 1024),
            .cores_prev = try gpa.alloc(parse.CpuTicks, max_cores),
            .cores_cur = try gpa.alloc(parse.CpuTicks, max_cores),
            .hw = sensors.Hwmon.init(gpa),
        };
        l.fd_stat = sys.openRead("/proc/stat") catch -1;
        l.fd_load = sys.openRead("/proc/loadavg") catch -1;
        l.fd_mem = sys.openRead("/proc/meminfo") catch -1;
        l.fd_vm = sys.openRead("/proc/vmstat") catch -1;
        l.fd_disk = sys.openRead("/proc/diskstats") catch -1;
        l.fd_net = sys.openRead("/proc/net/dev") catch -1;
        l.fd_psi[0] = sys.openRead("/proc/pressure/cpu") catch -1;
        l.fd_psi[1] = sys.openRead("/proc/pressure/memory") catch -1;
        l.fd_psi[2] = sys.openRead("/proc/pressure/io") catch -1;
        l.fd_arc = sys.openRead("/proc/spl/kstat/zfs/arcstats") catch -1;
        try l.registerFixed();
        l.readCpuName();
        try l.openFreq();
        l.nv = nvml_mod.Nvml.load();
        if (l.nv) |*nv| {
            _ = nv.read(0, true);
            l.nv_paged = nvml_mod.Nvml.pageOutInitMemory();
            for (0..nv.n) |i| {
                const names = [_][]const u8{ "u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps" };
                const scales = [_]u32{ 1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1 };
                for (names, scales, 0..) |n, s, k| l.nv_ids[i][k] = try reg.addFmt(s, "g{d}.{s}", .{ i, n });
            }
        }
        l.rapl.init();
        if (l.rapl.mode != .none) {
            l.id.pkg = try reg.add("p.pkg", 10);
            l.id.core = try reg.add("p.core", 10);
        }
        try l.rescan();
        l.last_scan = sys.monoNs();
        return l;
    }

    pub fn deinit(l: *Linux) void {
        l.rapl.deinit();
        l.hw.deinit();
        l.gpa.free(l.buf);
        l.gpa.free(l.cores_prev);
        l.gpa.free(l.cores_cur);
    }

    fn registerFixed(l: *Linux) !void {
        const r = l.reg;
        l.id.cpu = try r.add("cpu", 10);
        l.id.usr = try r.add("cpu.usr", 1);
        l.id.sys = try r.add("cpu.sys", 1);
        l.id.iow = try r.add("cpu.iow", 1);
        l.id.nice = try r.add("cpu.nice", 1);
        l.id.load1 = try r.add("load1", 100);
        l.id.load5 = try r.add("load5", 100);
        l.id.load15 = try r.add("load15", 100);
        l.id.run = try r.add("procs.run", 1);
        l.id.blk = try r.add("procs.blk", 1);
        l.id.forks = try r.add("forks", 1);
        const pn = [_][]const u8{ "psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f" };
        for (pn, 0..) |n, i| l.id.psi[i] = try r.add(n, 1);
        l.id.mtotal = try r.add("mem.total", 1);
        l.id.mavail = try r.add("mem.avail", 1);
        l.id.mused = try r.add("mem.used", 1);
        l.id.mcache = try r.add("mem.cache", 1);
        l.id.mfree = try r.add("mem.free", 1);
        l.id.mwired = try r.add("mem.wired", 1);
        l.id.mapp = try r.add("mem.app", 1);
        l.id.swused = try r.add("swap.used", 1);
        l.id.swtotal = try r.add("swap.total", 1);
        l.id.swin = try r.add("swap.in", 1);
        l.id.swout = try r.add("swap.out", 1);
        l.id.majflt = try r.add("majflt", 1);
        l.id.procs = try r.add("procs", 1);
        l.id.ag[0] = try r.add("ag.claude", 1);
        l.id.ag[1] = try r.add("ag.codex", 1);
        l.id.ag[2] = try r.add("ag.node", 1);
        if (l.fd_arc >= 0) {
            l.id.arc = try r.add("arc.size", 1);
            l.id.archit = try r.add("arc.hit", 1);
        }
    }

    fn openFreq(l: *Linux) !void {
        var i: usize = 0;
        while (i < max_cores) : (i += 1) {
            var pb: [96]u8 = undefined;
            const fd = sys.openRead(sys.fmtz(&pb, "/sys/devices/system/cpu/cpu{d}/cpufreq/scaling_cur_freq", .{i}) catch break) catch break;
            l.freq_fds[i] = fd;
            l.nfreq += 1;
        }
        if (l.nfreq == 0) {
            l.fd_cpuinfo = sys.openRead("/proc/cpuinfo") catch -1;
            if (l.fd_cpuinfo < 0) return;
        }
        l.id.mhz = try l.reg.add("cpu.mhz", 1);
    }

    fn readMhz(l: *Linux) ?f64 {
        if (l.nfreq > 0) {
            var sum: f64 = 0;
            var n: usize = 0;
            for (l.freq_fds[0..l.nfreq]) |fd| {
                const v = readNum(fd) orelse continue;
                sum += @floatFromInt(v);
                n += 1;
            }
            return if (n > 0) sum / @as(f64, @floatFromInt(n)) / 1000 else null;
        }
        const text = l.readFd(l.fd_cpuinfo) orelse return null;
        return parse.parseCpuinfoMhz(text);
    }

    /// Map coretemp "Core K" inputs of package P to the logical CPUs whose
    /// topology says (package P, core K). AMD k10temp has no per-core value.
    fn scanCoreTemps(l: *Linux, hw: []const u8) !void {
        var pb: [256]u8 = undefined;
        var lb: [128]u8 = undefined;
        // package index from the device name "coretemp.P"
        var pkg: u32 = 0;
        const n = c.readlink(sys.fmtz(&pb, "/sys/class/hwmon/{s}/device", .{hw}) catch return, &lb, lb.len);
        if (n > 0) {
            const target = lb[0..@intCast(n)];
            const base = target[(std.mem.lastIndexOfScalar(u8, target, '/') orelse 0) + 1 ..];
            if (std.mem.lastIndexOfScalar(u8, base, '.')) |dot| pkg = std.fmt.parseInt(u32, base[dot + 1 ..], 10) catch 0;
        }
        var k: usize = 1;
        while (k < 256) : (k += 1) {
            var vb: [32]u8 = undefined;
            const label = sys.readSmall(sys.fmtz(&pb, "/sys/class/hwmon/{s}/temp{d}_label", .{ hw, k }) catch break, &vb) orelse {
                if (k > 2) break;
                continue;
            };
            const core = parse.coreLabel(label) orelse continue;
            if (l.nct == max_coretemps) return;
            const fd = sys.openRead(sys.fmtz(&pb, "/sys/class/hwmon/{s}/temp{d}_input", .{ hw, k }) catch continue) catch continue;
            const slot = l.nct;
            l.ct_fds[slot] = fd;
            l.nct += 1;
            var cpu: usize = 0;
            while (cpu < max_cores) : (cpu += 1) {
                const topo = parse.readCpuTopo("/sys/devices/system/cpu", cpu) orelse break;
                if (topo.core != core or topo.pkg != pkg) continue;
                l.ct_of_cpu[cpu] = @intCast(slot);
                l.ct_ids[cpu] = try l.reg.addFmt(1, "t.c.{d}", .{cpu});
            }
        }
    }

    fn readCpuName(l: *Linux) void {
        if (sys.openRead("/proc/stat")) |fd| {
            defer sys.close(fd);
            // btime comes after the per-CPU and intr lines: read it whole
            if (l.readFd(fd)) |text| l.boot_time = parse.parseBtime(text);
        } else |_| {}
        const fd = sys.openRead("/proc/cpuinfo") catch return;
        defer sys.close(fd);
        const text = sys.preadAll(fd, l.buf[0..16384]) catch return;
        var it = parse.lines(text);
        while (it.next()) |line| {
            if (!std.mem.startsWith(u8, line, "model name")) continue;
            const colon = std.mem.indexOfScalar(u8, line, ':') orelse continue;
            var nb: [48]u8 = undefined;
            l.cpu_name.set(cleanCpuName(std.mem.trim(u8, line[colon + 1 ..], " "), &nb));
            return;
        }
        l.cpu_name.set("CPU");
    }

    // ------------------------------------------------------------ discovery

    fn rescan(l: *Linux) !void {
        try l.scanDisks();
        try l.scanNets();
        try l.scanTemps();
        l.ct_scanned = true; // coretemp inputs are fixed; map them once
        try l.scanZram();
        try l.scanAmd();
        l.scanSensors();
    }

    /// Board temperatures and chassis fans become series (t.board, fan.N);
    /// a battery gives p.batt. The rest of hwmon is read only for the panel.
    fn scanSensors(l: *Linux) void {
        l.hw.scan();
        l.hw.scan_ns = sys.monoNs();
        l.nfans = 0;
        for (l.hw.items.items, 0..) |it, i| {
            if (it.board and l.board_id == null) l.board_id = l.reg.add("t.board", 1) catch null;
            if (it.kind == .fan and std.mem.eql(u8, it.group, "fans") and l.nfans < l.fan_ids.len) {
                l.fan_ids[l.nfans] = l.reg.addFmt(1, "fan.{d}", .{l.nfans}) catch continue;
                l.fan_items[l.nfans] = @intCast(i);
                l.nfans += 1;
            }
        }
        if (l.batt_id == null and sensors.linuxBattery(&l.batt_buf) != null) l.batt_id = l.reg.add("batt.w", 10) catch null;
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`).
    pub fn sensorList(l: *Linux, out: *codec.Buf, s: *const Sample) !void {
        l.hw.refreshAll(sys.monoNs());
        try l.hw.write(out);
        if (l.rapl.mode != .none) {
            try sensors.writeRow(out, "cpu", "CPU package", "W", sval(l.reg, s, l.id.pkg), null);
            try sensors.writeRow(out, "cpu", "CPU cores", "W", sval(l.reg, s, l.id.core), null);
        }
        if (l.nv) |*nv| for (0..nv.n) |i| {
            const ids = l.nv_ids[i];
            var lb: [96]u8 = undefined;
            const name = nv.devName(i);
            try sensors.writeRow(out, "gpu", std.fmt.bufPrint(&lb, "{s} temperature", .{name}) catch "GPU temperature", "C", sval(l.reg, s, ids[6]), null);
            try sensors.writeRow(out, "gpu", std.fmt.bufPrint(&lb, "{s} fan", .{name}) catch "GPU fan", "%", sval(l.reg, s, ids[10]), 100);
            try sensors.writeRow(out, "gpu", std.fmt.bufPrint(&lb, "{s} power", .{name}) catch "GPU power", "W", sval(l.reg, s, ids[4]), sval(l.reg, s, ids[5]));
        };
        for (l.amd[0..l.namd]) |a| if (a.apu) {
            try sensors.writeRow(out, "power", "APU package", "W", sval(l.reg, s, a.ids[5]), null);
            try sensors.writeRow(out, "power", "APU CPU", "W", sval(l.reg, s, a.ids[6]), null);
            try sensors.writeRow(out, "power", "APU SoC", "W", sval(l.reg, s, a.ids[7]), null);
            try sensors.writeRow(out, "power", "APU GFX", "W", sval(l.reg, s, a.ids[8]), null);
        };
        if (sensors.linuxBattery(&l.batt_buf)) |b| try b.write(out);
    }

    fn scanDisks(l: *Linux) !void {
        var it = sys.DirIter.open("/sys/block") orelse return;
        defer it.close();
        for (l.disks[0..l.ndisks]) |*d| d.seen = false;
        while (it.next()) |name| {
            const skip = [_][]const u8{ "loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd" };
            var bad = false;
            for (skip) |p| if (std.mem.startsWith(u8, name, p)) {
                bad = true;
            };
            if (bad or !Name.fits(name)) continue;
            var pb: [256]u8 = undefined;
            const dev = sys.fmtz(&pb, "/sys/block/{s}/device", .{name}) catch continue;
            if (!sys.exists(dev)) continue;
            const d = l.findDisk(name) orelse blk: {
                if (l.ndisks == max_items) continue;
                const d = &l.disks[l.ndisks];
                d.* = .{};
                d.name.set(name);
                d.r = try l.reg.addFmt(1, "d.{s}.r", .{name});
                d.w = try l.reg.addFmt(1, "d.{s}.w", .{name});
                d.u = try l.reg.addFmt(1, "d.{s}.u", .{name});
                l.ndisks += 1;
                break :blk d;
            };
            d.seen = true;
        }
    }

    fn findDisk(l: *Linux, name: []const u8) ?*DiskState {
        for (l.disks[0..l.ndisks]) |*d| if (std.mem.eql(u8, d.name.get(), name)) return d;
        return null;
    }

    fn scanNets(l: *Linux) !void {
        var it = sys.DirIter.open("/sys/class/net") orelse return;
        defer it.close();
        for (l.nets[0..l.nnets]) |*n| n.seen = false;
        while (it.next()) |name| {
            if (!Name.fits(name)) continue;
            var kind: []const u8 = "";
            var pb: [256]u8 = undefined;
            if (std.mem.startsWith(u8, name, "tailscale")) {
                kind = "tailscale";
            } else if (std.mem.startsWith(u8, name, "wg")) {
                kind = "vpn";
            } else if (sys.exists(sys.fmtz(&pb, "/sys/class/net/{s}/device", .{name}) catch continue)) {
                const wireless = sys.exists(sys.fmtz(&pb, "/sys/class/net/{s}/wireless", .{name}) catch continue) or
                    sys.exists(sys.fmtz(&pb, "/sys/class/net/{s}/phy80211", .{name}) catch continue);
                kind = if (wireless) "wifi" else "ether";
            } else continue;
            const n = l.findNet(name) orelse blk: {
                if (l.nnets == max_items) continue;
                const n = &l.nets[l.nnets];
                n.* = .{};
                n.name.set(name);
                n.kind.set(kind);
                n.rx = try l.reg.addFmt(1, "n.{s}.rx", .{name});
                n.tx = try l.reg.addFmt(1, "n.{s}.tx", .{name});
                n.rxt = try l.reg.addFmt(1, "n.{s}.rxtot", .{name});
                n.txt = try l.reg.addFmt(1, "n.{s}.txtot", .{name});
                l.nnets += 1;
                break :blk n;
            };
            n.seen = true;
        }
    }

    fn findNet(l: *Linux, name: []const u8) ?*NetState {
        for (l.nets[0..l.nnets]) |*n| if (std.mem.eql(u8, n.name.get(), name)) return n;
        return null;
    }

    fn addTemp(l: *Linux, name: []const u8, path: [:0]const u8) !void {
        if (!Name.fits(name)) return;
        for (l.temps[0..l.ntemps]) |t| if (std.mem.eql(u8, t.name.get(), name)) return;
        if (l.ntemps == max_items) return;
        const fd = sys.openRead(path) catch return;
        const t = &l.temps[l.ntemps];
        t.* = .{ .fd = fd };
        t.name.set(name);
        t.id = try l.reg.addFmt(1, "t.{s}", .{name});
        l.ntemps += 1;
    }

    fn scanTemps(l: *Linux) !void {
        var it = sys.DirIter.open("/sys/class/hwmon") orelse return;
        defer it.close();
        var nvme_n: usize = 0;
        while (it.next()) |hw| {
            var pb: [256]u8 = undefined;
            var vb: [64]u8 = undefined;
            const name = sys.readSmall(sys.fmtz(&pb, "/sys/class/hwmon/{s}/name", .{hw}) catch continue, &vb) orelse continue;
            var ib: [256]u8 = undefined;
            if (std.mem.eql(u8, name, "k10temp") or std.mem.eql(u8, name, "zenpower")) {
                try l.addTemp("cpu", sys.fmtz(&ib, "/sys/class/hwmon/{s}/temp1_input", .{hw}) catch continue);
            } else if (std.mem.eql(u8, name, "coretemp")) {
                try l.addTemp("cpu", sys.fmtz(&ib, "/sys/class/hwmon/{s}/temp1_input", .{hw}) catch continue);
                if (!l.ct_scanned) try l.scanCoreTemps(hw);
            } else if (std.mem.eql(u8, name, "nvme")) {
                var lb: [256]u8 = undefined;
                var dev_name: []const u8 = "";
                const link = sys.fmtz(&pb, "/sys/class/hwmon/{s}/device", .{hw}) catch continue;
                const n = c.readlink(link.ptr, &lb, lb.len);
                if (n > 0) {
                    const target = lb[0..@intCast(n)];
                    dev_name = target[(std.mem.lastIndexOfScalar(u8, target, '/') orelse 0) + 1 ..];
                }
                var nb: [32]u8 = undefined;
                const key = if (std.mem.startsWith(u8, dev_name, "nvme")) dev_name else std.fmt.bufPrint(&nb, "nvme{d}", .{nvme_n}) catch continue;
                nvme_n += 1;
                try l.addTemp(key, sys.fmtz(&ib, "/sys/class/hwmon/{s}/temp1_input", .{hw}) catch continue);
            } else if (std.mem.eql(u8, name, "drivetemp")) {
                var bp: [256]u8 = undefined;
                const bdir = std.fmt.bufPrint(&bp, "/sys/class/hwmon/{s}/device/block", .{hw}) catch continue;
                var bit = sys.DirIter.open(bdir) orelse continue;
                defer bit.close();
                const disk = bit.next() orelse continue;
                var db: [48]u8 = undefined;
                const dk = std.fmt.bufPrint(&db, "{s}", .{disk}) catch continue;
                try l.addTemp(dk, sys.fmtz(&ib, "/sys/class/hwmon/{s}/temp1_input", .{hw}) catch continue);
            }
        }
    }

    fn scanZram(l: *Linux) !void {
        if (l.nzram > 0) return;
        var it = sys.DirIter.open("/sys/block") orelse return;
        defer it.close();
        while (it.next()) |name| {
            if (!std.mem.startsWith(u8, name, "zram") or l.nzram == l.zram.len) continue;
            var pb: [256]u8 = undefined;
            const fd = sys.openRead(sys.fmtz(&pb, "/sys/block/{s}/mm_stat", .{name}) catch continue) catch continue;
            l.zram[l.nzram] = fd;
            l.nzram += 1;
        }
        if (l.nzram > 0) {
            l.id.zorig = try l.reg.add("zram.orig", 1);
            l.id.zmem = try l.reg.add("zram.mem", 1);
        }
    }

    fn scanAmd(l: *Linux) !void {
        if (l.namd > 0) return;
        var it = sys.DirIter.open("/sys/class/drm") orelse return;
        defer it.close();
        while (it.next()) |card| {
            if (!std.mem.startsWith(u8, card, "card") or std.mem.indexOfScalar(u8, card, '-') != null) continue;
            if (l.namd == l.amd.len) break;
            var pb: [256]u8 = undefined;
            var vb: [64]u8 = undefined;
            const vendor = sys.readSmall(sys.fmtz(&pb, "/sys/class/drm/{s}/device/vendor", .{card}) catch continue, &vb) orelse continue;
            if (!std.mem.eql(u8, vendor, "0x1002")) continue;
            const a = &l.amd[l.namd];
            a.* = .{};
            var dp: [128]u8 = undefined;
            const dev = std.fmt.bufPrint(&dp, "/sys/class/drm/{s}/device", .{card}) catch continue;
            a.dev.set(dev);
            a.busy = sys.openRead(sys.fmtz(&pb, "{s}/gpu_busy_percent", .{dev}) catch continue) catch -1;
            a.vram = sys.openRead(sys.fmtz(&pb, "{s}/mem_info_vram_used", .{dev}) catch continue) catch -1;
            a.gtt = sys.openRead(sys.fmtz(&pb, "{s}/mem_info_gtt_used", .{dev}) catch continue) catch -1;
            a.metrics = sys.openRead(sys.fmtz(&pb, "{s}/gpu_metrics", .{dev}) catch continue) catch -1;
            if (sys.readSmall(sys.fmtz(&pb, "{s}/mem_info_vram_total", .{dev}) catch continue, &vb)) |s| a.vram_total = parse.parseU64(s) orelse 0;
            if (sys.readSmall(sys.fmtz(&pb, "{s}/mem_info_gtt_total", .{dev}) catch continue, &vb)) |s| a.gtt_total = parse.parseU64(s) orelse 0;
            a.apu = a.vram_total <= 2 << 30;
            // hwmon power + temp
            var hb: [160]u8 = undefined;
            const hdir = std.fmt.bufPrint(&hb, "{s}/hwmon", .{dev}) catch continue;
            if (sys.DirIter.open(hdir)) |hit_c| {
                var hit = hit_c;
                defer hit.close();
                if (hit.next()) |h| {
                    a.power = sys.openRead(sys.fmtz(&pb, "{s}/{s}/power1_average", .{ hdir, h }) catch continue) catch
                        (sys.openRead(sys.fmtz(&pb, "{s}/{s}/power1_input", .{ hdir, h }) catch continue) catch -1);
                    a.temp = sys.openRead(sys.fmtz(&pb, "{s}/{s}/temp1_input", .{ hdir, h }) catch continue) catch -1;
                }
            }
            const i = l.namd;
            const names = [_][]const u8{ "u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t" };
            for (names, 0..) |n, k| {
                if (n.len == 0) continue;
                a.ids[k] = try l.reg.addFmt(if (k == 5) 10 else 1, "a{d}.{s}", .{ i, n });
            }
            if (a.apu) {
                a.ids[5] = try l.reg.add("p.apu", 10);
                a.ids[6] = try l.reg.add("p.apu.cpu", 10);
                a.ids[7] = try l.reg.add("p.apu.soc", 10);
                a.ids[8] = try l.reg.add("p.apu.gfx", 10);
            }
            l.namd += 1;
        }
    }

    // ------------------------------------------------------------ sampling

    /// Read a whole /proc or /sys file; the buffer grows (up to 64 MiB)
    /// rather than cutting a long file such as /proc/stat on many cores.
    fn readFd(l: *Linux, fd: c.fd_t) ?[]const u8 {
        if (fd < 0) return null;
        while (true) {
            const text = sys.preadAll(fd, l.buf) catch return null;
            if (text.len < l.buf.len or l.buf.len >= 64 << 20) return text;
            const bigger = l.gpa.alloc(u8, l.buf.len * 2) catch return text;
            l.gpa.free(l.buf);
            l.buf = bigger;
        }
    }

    fn readNum(fd: c.fd_t) ?u64 {
        if (fd < 0) return null;
        var b: [64]u8 = undefined;
        const s = sys.preadAll(fd, &b) catch return null;
        return parse.parseU64(std.mem.trim(u8, s, " \n"));
    }

    fn readSigned(fd: c.fd_t) ?i64 {
        if (fd < 0) return null;
        var b: [64]u8 = undefined;
        const s = sys.preadAll(fd, &b) catch return null;
        return parse.parseI64(s);
    }

    pub var profile: bool = false;
    pub var prof_ns: [12]u64 = @splat(0);
    inline fn mark(slot: usize, t0: *u64) void {
        if (!profile) return;
        const t = sys.monoNs();
        prof_ns[slot] += t - t0.*;
        t0.* = t;
    }

    pub fn sample(l: *Linux, s: *Sample) !void {
        const now_ns = sys.monoNs();
        var pt = now_ns;
        if (now_ns - l.last_scan >= rescan_ns) {
            l.rescan() catch {};
            l.last_scan = now_ns;
        }
        const have_prev = l.prev_ns != 0;
        const dt: f64 = if (have_prev) @as(f64, @floatFromInt(now_ns - l.prev_ns)) / 1e9 else 0;
        l.shared.dt_s = dt;
        // a failed /proc/stat read must not leave the last busy figure to be
        // counted again in job energy
        l.shared.busy_us = 0;
        const id = &l.id;

        // CPU
        if (l.readFd(l.fd_stat)) |text| {
            const st = parse.parseStat(text, l.cores_cur);
            if (st.ncores != l.ncores) {
                var i = l.ncores;
                while (i < st.ncores) : (i += 1) l.core_ids[i] = try l.reg.addFmt(1, "c.{d}", .{i});
            }
            if (l.total_prev) |p| if (parse.cpuSplit(p, st.total)) |sp| {
                s.setF(id.cpu, 10, sp.busy);
                s.setF(id.usr, 1, sp.usr);
                s.setF(id.sys, 1, sp.sys);
                s.setF(id.iow, 1, sp.iow);
                s.setF(id.nice, 1, sp.nice);
                var busy_ticks: f64 = 0;
                for (0..8) |k| {
                    if (k == 3 or k == 4) continue;
                    busy_ticks += @floatFromInt(st.total[k] -| p[k]);
                }
                l.shared.busy_us = busy_ticks * (1e6 / @as(f64, user_hz));
            };
            if (st.ncores == l.ncores) {
                for (0..st.ncores) |i| {
                    if (parse.cpuSplit(l.cores_prev[i], l.cores_cur[i])) |sp| s.setF(l.core_ids[i], 1, sp.busy);
                }
            }
            l.total_prev = st.total;
            l.ncores = st.ncores;
            std.mem.swap([]parse.CpuTicks, &l.cores_prev, &l.cores_cur);
            s.set(id.run, toI64(st.procs_running));
            s.set(id.blk, toI64(st.procs_blocked));
            if (l.forks_prev) |fp| if (dt > 0) s.setF(id.forks, 1, parse.sig(@as(f64, @floatFromInt(st.forks -| fp)) / dt, 2));
            l.forks_prev = st.forks;
        }
        if (l.readFd(l.fd_load)) |text| if (parse.parseLoad(text)) |v| {
            s.setF(id.load1, 100, v[0]);
            s.setF(id.load5, 100, v[1]);
            s.setF(id.load15, 100, v[2]);
        };
        mark(5, &pt);

        // PSI: % of the interval stalled (exact, from the total= counters)
        for (0..3) |k| {
            const text = l.readFd(l.fd_psi[k]) orelse continue;
            const p = parse.parsePressure(text);
            const cur = [2]?u64{ p.some_us, p.full_us };
            for (0..2) |j| {
                if (cur[j]) |v| if (l.psi_prev[k][j]) |pv| if (dt > 0) {
                    s.setF(id.psi[k * 2 + j], 1, @min(100, @as(f64, @floatFromInt(v -| pv)) / (dt * 1e4)));
                };
                l.psi_prev[k][j] = cur[j];
            }
        }

        mark(6, &pt);
        // memory
        var meminfo: ?parse.MemInfo = null;
        if (l.readFd(l.fd_mem)) |text| {
            const m = parse.parseMeminfo(text);
            meminfo = m;
            const mib = struct {
                fn f(kb: u64) i64 {
                    return @intCast((kb +| 512) / 1024);
                }
            }.f;
            s.set(id.mtotal, mib(m.total));
            s.set(id.mavail, mib(m.available));
            s.set(id.mused, mib(m.total -| m.available));
            s.set(id.mcache, mib(m.buffers +| m.cached +| m.sreclaimable));
            s.set(id.swtotal, mib(m.swap_total));
            s.set(id.swused, mib(m.swap_total -| m.swap_free));
            s.set(id.mfree, mib(m.free));
            s.set(id.mwired, mib(m.wired()));
        }
        if (l.readFd(l.fd_vm)) |text| {
            const v = parse.parseVmstat(text);
            if (l.vm_prev) |p| if (dt > 0) {
                s.setF(id.swin, 1, parse.sig(@as(f64, @floatFromInt(v.pswpin -| p.pswpin)) / dt, 2));
                s.setF(id.swout, 1, parse.sig(@as(f64, @floatFromInt(v.pswpout -| p.pswpout)) / dt, 2));
                s.setF(id.majflt, 1, parse.sig(@as(f64, @floatFromInt(v.pgmajfault -| p.pgmajfault)) / dt, 2));
            };
            l.vm_prev = v;
        }
        var zram_kb: u64 = 0;
        if (l.nzram > 0) {
            var orig: u64 = 0;
            var used: u64 = 0;
            for (l.zram[0..l.nzram]) |fd| {
                const text = l.readFd(fd) orelse continue;
                const mm = parse.parseMmStat(text) orelse continue;
                orig +|= mm[0];
                used +|= mm[2];
            }
            s.set(id.zorig, @intCast(orig >> 20));
            s.set(id.zmem, @intCast(used >> 20));
            zram_kb = used >> 10;
        }
        // app = used - wired - compressed (zram), as macOS splits it
        if (meminfo) |m| s.set(id.mapp, @intCast((m.total -| m.available -| m.wired() -| zram_kb +| 512) / 1024));
        if (l.fd_arc >= 0) if (l.readFd(l.fd_arc)) |text| {
            const a = parse.parseArcstats(text);
            s.set(id.arc, @intCast(a.size >> 20));
            if (l.arc_prev) |p| {
                const h = a.hits -| p.hits;
                const m = a.misses -| p.misses;
                if (h +| m > 0) s.setF(id.archit, 1, 100 * @as(f64, @floatFromInt(h)) / @as(f64, @floatFromInt(h +| m)));
            }
            l.arc_prev = a;
        };

        mark(7, &pt);
        // disks
        if (l.readFd(l.fd_disk)) |text| {
            var it = parse.diskstats(text);
            while (it.next()) |d| {
                const ds = l.findDisk(d.name) orelse continue;
                if (!ds.seen) continue;
                const cur = [3]u64{ d.rd_sectors, d.wr_sectors, d.io_ms };
                if (ds.prev) |p| if (dt > 0) {
                    s.setF(ds.r, 1, parse.sig(@as(f64, @floatFromInt(cur[0] -| p[0])) * 0.5 / dt, 2));
                    s.setF(ds.w, 1, parse.sig(@as(f64, @floatFromInt(cur[1] -| p[1])) * 0.5 / dt, 2));
                    s.setF(ds.u, 1, @min(100, @as(f64, @floatFromInt(cur[2] -| p[2])) / 10 / dt));
                };
                ds.prev = cur;
            }
        }
        // network
        if (l.readFd(l.fd_net)) |text| {
            var it = parse.netdev(text);
            while (it.next()) |n| {
                const ns = l.findNet(n.name) orelse continue;
                if (!ns.seen) continue;
                if (ns.prev) |p| if (dt > 0 and n.rx >= p[0] and n.tx >= p[1]) {
                    s.setF(ns.rx, 1, parse.sig(@as(f64, @floatFromInt(n.rx - p[0])) / 1024 / dt, 2));
                    s.setF(ns.tx, 1, parse.sig(@as(f64, @floatFromInt(n.tx - p[1])) / 1024 / dt, 2));
                };
                ns.prev = .{ n.rx, n.tx };
                s.set(ns.rxt, @intCast(n.rx >> 20));
                s.set(ns.txt, @intCast(n.tx >> 20));
            }
        }
        mark(8, &pt);
        // temperatures (millidegrees)
        // Only the CPU sensor every sample: NVMe and drive sensors issue device
        // commands (milliseconds of blocking), so they refresh every 10 s.
        const slow_tick = now_ns - l.last_slow_dev >= 10 * std.time.ns_per_s;
        for (l.temps[0..l.ntemps]) |*t| {
            if (slow_tick or t.last == null or std.mem.eql(u8, t.name.get(), "cpu")) {
                if (readSigned(t.fd)) |v| t.last = @divFloor(v +| 500, 1000);
            }
            if (t.last) |v| s.set(t.id, v);
        }
        const medium_tick = now_ns - l.last_medium >= medium_ns;
        if (medium_tick) {
            l.last_medium = now_ns;
            for (l.ct_fds[0..l.nct], 0..) |fd, k| l.ct_last[k] = if (readSigned(fd)) |v| @divFloor(v +| 500, 1000) else null;
            if (l.nfreq > 0 or l.fd_cpuinfo >= 0) l.mhz_last = l.readMhz();
        }
        if (l.nct > 0) for (l.ct_of_cpu[0..@min(l.ncores, max_cores)], 0..) |slot, cpu| {
            if (slot < 0) continue;
            if (l.ct_last[@intCast(slot)]) |v| s.set(l.ct_ids[cpu], v);
        };
        if (l.mhz_last) |v| s.setF(id.mhz, 1, v);

        if (slow_tick) l.hw.refreshStored(now_ns);
        if (l.board_id) |bid| if (l.hw.boardMax()) |v| s.set(bid, @intFromFloat(@round(v)));
        for (0..l.nfans) |k| if (l.hw.valueAt(l.fan_items[k])) |v| s.set(l.fan_ids[k], @intFromFloat(@round(v)));
        if (l.batt_id) |bid| if (sensors.linuxBattery(&l.batt_buf)) |b| if (b.watts) |w| s.setF(bid, 10, w);
        mark(0, &pt);
        // RAPL
        if (l.rapl.mode != .none) {
            const w = l.rapl.watts(now_ns);
            if (w[0]) |v| s.setF(id.pkg, 10, v);
            if (w[1]) |v| s.setF(id.core, 10, v);
            l.shared.pkg_w = w[0];
        }

        mark(1, &pt);
        // NVIDIA
        if (l.nv) |*nv| {
            for (0..nv.n) |i| {
                var g = nv.read(i, slow_tick);
                const ids = l.nv_ids[i];
                // hold the slow fields between refreshes
                if (slow_tick) {
                    l.nv_slow[i] = .{ g.limit_w, if (g.fan) |f| @floatFromInt(f) else null, if (g.pstate) |p| @floatFromInt(p) else null };
                } else {
                    g.limit_w = l.nv_slow[i][0];
                    if (l.nv_slow[i][1]) |f| g.fan = @intFromFloat(f);
                    if (l.nv_slow[i][2]) |p| g.pstate = @intFromFloat(p);
                }
                if (g.util) |v| s.set(ids[0], v);
                if (g.mem_util) |v| s.set(ids[1], v);
                if (g.mem_used) |v| s.set(ids[2], @intCast(v >> 20));
                if (g.mem_total) |v| s.set(ids[3], @intCast(v >> 20));
                const pw = g.power_w;
                if (pw) |v| s.setF(ids[4], 10, v);
                l.shared.gpu_w[i] = pw;
                if (g.limit_w) |v| s.setF(ids[5], 1, v);
                if (g.temp) |v| s.set(ids[6], v);
                if (g.sm_mhz) |v| s.set(ids[7], v);
                if (g.mem_mhz) |v| s.set(ids[8], v);
                if (g.reasons) |v| s.set(ids[9], @intCast(v & 0x7fffffff));
                if (g.fan) |v| s.set(ids[10], v);
                if (g.pstate) |v| s.set(ids[11], v);
            }
        }

        mark(2, &pt);
        // AMD
        for (l.amd[0..l.namd]) |*a| {
            if (readNum(a.busy)) |v| s.set(a.ids[0], toI64(v));
            if (readNum(a.vram)) |v| s.set(a.ids[1], @intCast(v >> 20));
            s.set(a.ids[2], @intCast(a.vram_total >> 20));
            if (readNum(a.gtt)) |v| s.set(a.ids[3], @intCast(v >> 20));
            s.set(a.ids[4], @intCast(a.gtt_total >> 20));
            if (readSigned(a.temp)) |v| s.set(a.ids[9], @divFloor(v +| 500, 1000));
            var pw: ?f64 = null;
            if (readNum(a.power)) |v| pw = @as(f64, @floatFromInt(v)) / 1e6;
            if (a.apu and a.metrics >= 0) {
                var mb: [512]u8 = undefined;
                const mbytes: []const u8 = sys.preadAll(a.metrics, &mb) catch &.{};
                if (parse.parseGpuMetricsV2(mbytes)) |sp| {
                    if (sp.socket) |sock| pw = sock;
                    s.setF(a.ids[6], 10, sp.cpu);
                    if (sp.gfx) |gfx| {
                        s.setF(a.ids[8], 10, gfx);
                        s.setF(a.ids[7], 10, @max(0, sp.soc - gfx));
                    } else s.setF(a.ids[7], 10, sp.soc);
                }
            }
            if (pw) |v| s.setF(a.ids[5], 10, v);
        }

        mark(3, &pt);
        if (slow_tick) l.last_slow_dev = now_ns;
        l.fs.sample(l.reg, s, now_ns);
        // sparse: process and agent counts
        if (now_ns - l.last_slow >= slow_ns) {
            l.last_slow = now_ns;
            l.scanProcs(s);
        }
        mark(4, &pt);
        l.prev_ns = now_ns;
    }

    fn scanProcs(l: *Linux, s: *Sample) void {
        var it = sys.DirIter.open("/proc") orelse return;
        defer it.close();
        var total: i64 = 0;
        var ag = [3]i64{ 0, 0, 0 };
        while (it.next()) |name| {
            if (name.len == 0 or !std.ascii.isDigit(name[0])) continue;
            total += 1;
            var pb: [64]u8 = undefined;
            var cb: [32]u8 = undefined;
            const comm = sys.readSmall(sys.fmtz(&pb, "/proc/{s}/comm", .{name}) catch continue, &cb) orelse continue;
            if (agentKind(comm)) |k| ag[k] += 1;
        }
        s.set(l.id.procs, total);
        for (0..3) |k| s.set(l.id.ag[k], ag[k]);
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    pub fn info(l: *Linux, out: *codec.Buf) !void {
        var tmp: [1024]u8 = undefined;
        try out.bytes("os=linux\n");
        try l.fs.info(out);
        try out.bytes(try std.fmt.bufPrint(&tmp, "cpu={s}\ncores={d}\n", .{ l.cpu_name.get(), l.ncores }));
        if (l.boot_time) |b| try out.bytes(try std.fmt.bufPrint(&tmp, "boot={d}\n", .{b}));
        if (l.nv) |*nv| for (0..nv.n) |i| {
            try out.bytes(try std.fmt.bufPrint(&tmp, "gpu.g{d}={s}\n", .{ i, nv.devName(i) }));
        };
        for (l.amd[0..l.namd], 0..) |a, i| {
            try out.bytes(try std.fmt.bufPrint(&tmp, "gpu.a{d}={s}\n", .{ i, if (a.apu) "Radeon (integrated)" else "Radeon" }));
        }
        for (l.nets[0..l.nnets]) |n| {
            try out.bytes(try std.fmt.bufPrint(&tmp, "if.{s}={s}\n", .{ n.name.get(), n.kind.get() }));
            var ab: [32]u8 = undefined;
            if (sys.ipv4Of(n.name.get(), &ab)) |a| try out.bytes(try std.fmt.bufPrint(&tmp, "addr.{s}={s}\n", .{ n.name.get(), a }));
        }
        if (l.rapl.problem.len > 0 and l.rapl.mode == .none) try out.bytes(try std.fmt.bufPrint(&tmp, "note.rapl={s}\n", .{l.rapl.problem}));
        if (l.rapl.mode == .helper) try out.bytes(if (l.rapl.legacy) "rapl=helper-legacy\n" else "rapl=helper\n");
        if (l.rapl.mode == .direct) try out.bytes("rapl=direct\n");
        for (0..l.nfans) |k| {
            const it = &l.hw.items.items[l.fan_items[k]];
            try out.bytes(try std.fmt.bufPrint(&tmp, "fan.{d}={s}\n", .{ k, it.labelStr() }));
            if (it.max) |x| try out.bytes(try std.fmt.bufPrint(&tmp, "fan.{d}.max={d:.0}\n", .{ k, x }));
        }
        try out.bytes("sensors=1\n");
        if (l.nv_paged > 0) try out.bytes(try std.fmt.bufPrint(&tmp, "nvml_paged_kib={d}\n", .{l.nv_paged / 1024}));
    }
};

/// A sample value in real units, or null.
pub fn sval(reg: *const Registry, s: *const Sample, id: u32) ?f64 {
    if (id >= reg.count()) return null;
    const v = s.get(id);
    if (v == series.MISSING) return null;
    return @as(f64, @floatFromInt(v)) / @as(f64, @floatFromInt(reg.get(id).scale));
}

fn toI64(v: u64) i64 {
    return @intCast(@min(v, std.math.maxInt(i64)));
}

/// Agent process classification from comm: 0 claude, 1 codex, 2 node.
pub fn agentKind(comm: []const u8) ?usize {
    if (std.mem.eql(u8, comm, "claude")) return 0;
    // Claude Code's native binary is named after its version (e.g. 2.1.3)
    var dots: usize = 0;
    var ok = comm.len > 0;
    for (comm) |ch| {
        if (ch == '.') dots += 1 else if (!std.ascii.isDigit(ch)) ok = false;
    }
    if (ok and dots == 2) return 0;
    if (std.mem.eql(u8, comm, "codex")) return 1;
    if (std.mem.eql(u8, comm, "node") or std.mem.startsWith(u8, comm, "node-")) return 2;
    return null;
}

/// "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core".
pub fn cleanCpuName(raw: []const u8, out: []u8) []const u8 {
    var tmp: [256]u8 = undefined;
    var n: usize = 0;
    const junk = [_][]const u8{ "AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics" };
    var i: usize = 0;
    outer: while (i < raw.len) {
        for (junk) |j| if (std.mem.startsWith(u8, raw[i..], j)) {
            i += j.len;
            continue :outer;
        };
        if (n < tmp.len) {
            tmp[n] = raw[i];
            n += 1;
        }
        i += 1;
    }
    // keep the first four words
    if (n == tmp.len) {
        // cut at tmp's end: drop a trailing partial UTF-8 sequence
        while (n > 0 and tmp[n - 1] & 0xC0 == 0x80) n -= 1;
        if (n > 0 and tmp[n - 1] >= 0xC0) n -= 1;
    }
    var words: usize = 0;
    var o: usize = 0;
    var it = std.mem.tokenizeScalar(u8, tmp[0..n], ' ');
    while (it.next()) |w| {
        if (words == 4) break;
        if (o > 0 and o < out.len) {
            out[o] = ' ';
            o += 1;
        }
        const k = sys.utf8Prefix(w, out.len - o);
        @memcpy(out[o..][0..k.len], k);
        o += k.len;
        words += 1;
    }
    return out[0..o];
}

test "agentKind and cleanCpuName" {
    try std.testing.expectEqual(@as(?usize, 0), agentKind("2.1.30"));
    try std.testing.expectEqual(@as(?usize, 0), agentKind("claude"));
    try std.testing.expectEqual(@as(?usize, 2), agentKind("node-MainThread"));
    try std.testing.expectEqual(@as(?usize, null), agentKind("bash"));
    var buf: [48]u8 = undefined;
    try std.testing.expectEqualStrings("Ryzen 5 5600X 6-Core", cleanCpuName("AMD Ryzen 5 5600X 6-Core Processor", &buf));
}

test "cleanCpuName cuts on a UTF-8 boundary" {
    var buf: [7]u8 = undefined;
    // one byte left after "Ryzen ": the 2-byte 'é' must not be split
    const out = cleanCpuName("AMD Ryzen \u{00e9}\u{00e9}", &buf);
    try std.testing.expect(std.unicode.utf8ValidateSlice(out));
    try std.testing.expectEqualStrings("Ryzen ", out);
    var long: [256]u8 = @splat('a');
    try std.testing.expect(Name.fits(long[0..255]) and !Name.fits(&long));
    long[254] = 0xc3; // 'é' straddling the 255-byte limit
    long[255] = 0xa9;
    var n: Name = .{};
    n.set(&long);
    try std.testing.expectEqual(@as(usize, 254), n.len);
}

test "RAPL helper reply: core max never taken from the package max" {
    // regression: once pkg max was known its token was not consumed, so the
    // next reply set core max (still 0, no core domain) to the pkg max
    var max: [2]u64 = .{ 0, 0 };
    var e = Rapl.parseHelperReply("100 - 262143328850 -", false, &max);
    try std.testing.expectEqual(@as(?u64, 100), e[0]);
    try std.testing.expectEqual(@as(?u64, null), e[1]);
    try std.testing.expectEqual([2]u64{ 262143328850, 0 }, max);
    e = Rapl.parseHelperReply("200 - 262143328850 -", false, &max);
    try std.testing.expectEqual(@as(?u64, 200), e[0]);
    try std.testing.expectEqual([2]u64{ 262143328850, 0 }, max);
    max = .{ 0, 0 };
    e = Rapl.parseHelperReply("5 7 1000 2000", false, &max);
    try std.testing.expectEqual(@as(?u64, 7), e[1]);
    try std.testing.expectEqual([2]u64{ 1000, 2000 }, max);
    max = .{ 0, 0 };
    e = Rapl.parseHelperReply("5", true, &max);
    try std.testing.expectEqual(@as(?u64, 5), e[0]);
    try std.testing.expectEqual([2]u64{ 0, 0 }, max);
}

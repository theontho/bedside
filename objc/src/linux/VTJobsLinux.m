// Per-job tracking for agent-coord leases (Linux, cgroup v2; port of jobs.zig
// via the C port's jobs_linux.c).
//
// Every 2 s: discover agent-coord job cgroups under the user manager
// (agent-coord-<lease>-<pid>.scope and the leases' run_unit/unit services),
// map them to lease id, label and requester from agent-coord's state.json
// (read-only), and sample cpu.stat, memory.current/peak, io.stat, pressure and
// NVML per-process VRAM/SM. Series go to jobs/<day>.vjs in 5-minute blocks; a
// summary line goes to jobs/<YYYY-MM>.jsonl when the job ends; live
// accumulators go to jobs/live.state every minute. See docs/FORMAT.md.
#import "VTJobs.h"
#import "VTCollectLinux.h"
#import "VTJSON.h"
#import "VTLinuxParse.h"
#import "VTLinuxSys.h"

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#define INTERVAL VT_JOBS_INTERVAL
#define SLOTS VT_JOBS_BLOCK_SLOTS
#define NS VT_JOBS_NSERIES
#define GPU_EVERY 10
#define MAX_JOBS 64
#define NSPARK 60

enum { S_CPU, S_CPU_SYS, S_MEM, S_IO_R, S_IO_W, S_PSI_CPU, S_PSI_MEM, S_PSI_IO, S_VRAM, S_SM, S_W };

// ------------------------------------------------------------ model

@interface VTLinuxLease : NSObject
@property(nonatomic, copy) NSString *leaseId, *agent, *label, *repo, *runUnit, *unit, *locks;
@property(nonatomic) double cores, mem, granted;
@property(nonatomic) BOOL gpuLock;
@end
@implementation VTLinuxLease
- (instancetype)init {
    if ((self = [super init])) _leaseId = _agent = _label = _repo = _runUnit = _unit = _locks = @"";
    return self;
}
@end

// A tracked job. Counters are plain ivars: the tracker updates them every
// 2 s in C-style loops, and the 11 x 150 block is a C array.
@interface VTLinuxJob : NSObject {
  @public
    int fds[8]; // cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
    int64_t start, seenStart, lastSeen;
    BOOL hasPrevCpu, hasPrevIo, hasPrevPsi[3];
    VTCgCpuStat prevCpu;
    uint64_t prevIo[2], prevPsi[3];
    uint64_t prevNs;
    // last absolute readings (kept after the cgroup disappears)
    VTCgCpuStat cpu;
    uint64_t io[2], psiUs[3];
    BOOL hasCpuBase, hasIoBase, hasPsiBase[3];
    VTCgCpuStat cpuBase;
    uint64_t ioBase[2], psiBase[3];
    uint64_t memPeak;
    double memSum;
    uint64_t memN;
    double coresMax;
    uint32_t hist[256]; // cores in 0.25 steps
    uint64_t vramPeak;
    double smSum;
    uint64_t smN;
    double gpuActiveS, eCpuJ, eGpuJ;
    // GPU readings of the current tick
    uint64_t vramNow;
    double smNow;
    BOOL smSeen;
    double cpuDeltaUs;
    // current block
    int64_t blockStart;
    int32_t block[NS][SLOTS];
    BOOL blockUsed;
    int64_t last[NS]; // last values for the live view
    float spark[NSPARK]; // cores, last 2 minutes
    size_t sparkHead;
    BOOL alive;
}
@property(nonatomic, strong) VTLinuxLease *lease;
@property(nonatomic, copy) NSString *unit;
@property(nonatomic) NSData *unitBytes;
@end

@implementation VTLinuxJob
- (instancetype)init {
    if ((self = [super init])) {
        for (int i = 0; i < 8; i++) fds[i] = -1;
        for (int s = 0; s < NS; s++) last[s] = VT_MISSING;
        for (int i = 0; i < NSPARK; i++) spark[i] = NAN;
    }
    return self;
}
- (void)closeFds {
    for (int i = 0; i < 8; i++)
        if (fds[i] >= 0) {
            close(fds[i]);
            fds[i] = -1;
        }
}
- (void)dealloc {
    [self closeFds];
}
- (void)clearBlock:(int64_t)st {
    blockStart = st;
    for (int s = 0; s < NS; s++)
        for (int i = 0; i < SLOTS; i++) block[s][i] = INT32_MIN;
    blockUsed = NO;
}
- (void)openFds:(NSString *)cdir {
    static const char *files[8] = {"cpu.stat",     "memory.current",  "memory.peak", "io.stat",
                                   "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"};
    for (int i = 0; i < 8; i++) fds[i] = vt_open_ro([NSString stringWithFormat:@"%@/%s", cdir, files[i]]);
}
- (void)setUnit:(NSString *)unit {
    _unit = [unit copy];
    _unitBytes = VTBytes(_unit);
}
@end

// ------------------------------------------------------------ profiling

// Per-phase thread CPU time for `vitals bench-jobs`.
static uint64_t profNs[8];
static const char *profNames[8] = {"leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"};

static uint64_t cpu_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}
static void mark(int slot, uint64_t *t) {
    uint64_t n = cpu_ns();
    profNs[slot] += n - *t;
    *t = n;
}

static int64_t sat_sub(int64_t a, int64_t b) {
    int64_t r;
    if (__builtin_sub_overflow(a, b, &r)) return b < 0 ? INT64_MAX : INT64_MIN;
    return r;
}

// Unix time of a lease's grant (a float from state.json), or `now` when it is
// missing or implausible (Zig main grantTime: satI64 then saneTime).
static int64_t grant_time(double g, int64_t now) {
    if (!(g > 0)) return now;
    int64_t t = g >= 0x1p63 ? INT64_MAX : (int64_t)g;
    return VT_SANE_TIME(t) ? t : now;
}

// Lease strings are cut to 255 bytes on a UTF-8 boundary (Zig main Str).
static NSString *cut255(NSString *s) {
    NSData *b = VTBytes(s);
    if (b.length <= 255) return s;
    return VTString(b.bytes, vt_utf8_prefix(b.bytes, b.length, 255));
}

static uint64_t subs(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }

// ------------------------------------------------------------ JSON helpers

static void jstr(NSMutableData *b, NSString *s) {
    NSData *d = VTBytes(s);
    VTJSONEscape(b, d.bytes, d.length);
}
static void kv_i(NSMutableData *b, const char *key, int64_t v) {
    char t[96];
    int n = snprintf(t, sizeof t, ",\"%s\":%lld", key, (long long)v);
    [b appendBytes:t length:(size_t)n];
}
static void kv_u(NSMutableData *b, const char *key, uint64_t v) {
    char t[96];
    int n = snprintf(t, sizeof t, ",\"%s\":%llu", key, (unsigned long long)v);
    [b appendBytes:t length:(size_t)n];
}
static void kv_f(NSMutableData *b, const char *key, int prec, double v) {
    char z[400], t[512];
    int n = snprintf(t, sizeof t, ",\"%s\":%s", key, vt_zfmt(z, sizeof z, v, prec));
    [b appendBytes:t length:(size_t)n < sizeof t ? (size_t)n : sizeof t - 1];
}

static double cores_p95(VTLinuxJob *j) {
    uint64_t n = 0, acc = 0;
    for (int i = 0; i < 256; i++) n += j->hist[i];
    if (n == 0) return 0;
    uint64_t target = (n * 95 + 99) / 100;
    for (int i = 0; i < 256; i++) {
        acc += j->hist[i];
        if (acc >= target) return (double)i / 4;
    }
    return j->coresMax;
}

static void common_json(NSMutableData *b, VTLinuxJob *j, int64_t now) {
    VTLinuxLease *l = j.lease;
    [b vt_cstr:"{\"v\":1,\"lease\":"];
    jstr(b, l.leaseId);
    [b vt_cstr:",\"unit\":"];
    jstr(b, j.unit);
    [b vt_cstr:",\"label\":"];
    jstr(b, l.label);
    [b vt_cstr:",\"as\":"];
    jstr(b, l.agent);
    [b vt_cstr:",\"repo\":"];
    jstr(b, l.repo);
    [b vt_cstr:",\"locks\":"];
    jstr(b, l.locks);
    kv_i(b, "start", j->start);
    kv_i(b, "wall", vt_wsub(now, j->start));
    kv_f(b, "res_cores", 2, l.cores);
    kv_f(b, "res_mem", 0, l.mem);
    const VTCgCpuStat *base = j->hasCpuBase ? &j->cpuBase : &j->cpu;
    double userS = (double)subs(j->cpu.userUs, base->userUs) / 1e6;
    double sysS = (double)subs(j->cpu.systemUs, base->systemUs) / 1e6;
    // CPU time since the cgroup was created when we saw it from the start
    double totalUser = (double)j->cpu.userUs / 1e6, totalSys = (double)j->cpu.systemUs / 1e6;
    kv_f(b, "cpu_user_s", 1, totalUser);
    kv_f(b, "cpu_sys_s", 1, totalSys);
    kv_f(b, "cpu_seen_s", 1, userS + sysS);
    double wall = (double)(now - j->start > 1 ? now - j->start : 1);
    // without a grant time the cgroup may predate what we saw: use observed CPU only
    double seen = (double)(now - j->seenStart > 1 ? now - j->seenStart : 1);
    double avg = l.granted > 0 ? (totalUser + totalSys) / wall : (userS + sysS) / seen;
    kv_f(b, "cores_avg", 2, avg);
    kv_f(b, "cores_p95", 2, cores_p95(j));
    kv_f(b, "cores_max", 2, j->coresMax);
    kv_u(b, "mem_peak", j->memPeak);
    kv_f(b, "mem_avg", 0, j->memN > 0 ? j->memSum / (double)j->memN : 0);
    kv_u(b, "io_r", j->io[0]);
    kv_u(b, "io_w", j->io[1]);
    kv_f(b, "psi_cpu_s", 1, (double)j->psiUs[0] / 1e6);
    kv_f(b, "psi_mem_s", 1, (double)j->psiUs[1] / 1e6);
    kv_f(b, "psi_io_s", 1, (double)j->psiUs[2] / 1e6);
    kv_u(b, "vram_peak", j->vramPeak);
    kv_f(b, "sm_avg", 1, j->smN > 0 ? j->smSum / (double)j->smN : 0);
    kv_f(b, "gpu_active_s", 0, j->gpuActiveS);
    kv_f(b, "e_cpu_wh", 3, j->eCpuJ / 3600);
    kv_f(b, "e_gpu_wh", 3, j->eGpuJ / 3600);
    kv_f(b, "e_wh", 3, (j->eCpuJ + j->eGpuJ) / 3600);
}

// Zig formats the f32 spark values from their shortest f32 digits.
static char *f32_fmt(char *out, size_t cap, float x, int prec) {
    char s[48];
    for (int p = 1; p <= 9; p++) {
        snprintf(s, sizeof s, "%.*g", p, (double)x);
        if (strtof(s, NULL) == x) break;
    }
    return vt_zfmt(out, cap, strtod(s, NULL), prec);
}

static void live_json(NSMutableData *b, VTLinuxJob *j, int64_t now) {
    common_json(b, j, now);
    [b vt_cstr:",\"now\":{"];
    BOOL first = YES;
    for (int s = 0; s < NS; s++) {
        if (j->last[s] == VT_MISSING) continue;
        if (!first) [b vt_byte:','];
        first = NO;
        char tmp[400];
        VTJSONEscape(b, VTJobsSeriesNames[s], strlen(VTJobsSeriesNames[s]));
        [b vt_byte:':'];
        [b vt_cstr:vt_zfmt(tmp, sizeof tmp, (double)j->last[s] / (double)VTJobsSeriesScales[s], -1)];
    }
    [b vt_cstr:"},\"spark\":["];
    for (int i = 0; i < NSPARK; i++) {
        if (i > 0) [b vt_byte:','];
        float x = j->spark[(j->sparkHead + (size_t)i) % NSPARK];
        char tmp[400];
        [b vt_cstr:isnan(x) ? "null" : f32_fmt(tmp, sizeof tmp, x, 2)];
    }
    [b vt_cstr:"]}"];
}

// ------------------------------------------------------------ tracker

@implementation VTJobTracker {
    VTConfig *_cfg;
    NSMutableArray<VTLinuxJob *> *_jobs;
    NSArray<VTLinuxLease *> *_leases;
    int64_t _stateMtimeNs;
    BOOL _hasStateMtime;
    uint64_t _stateCheckedNs;
    // accumulated machine energy since the last job tick
    double _accBusyUs, _accPkgJ;
    BOOL _accPkgKnown;
    double _accGpuJ[VT_NVML_MAX_DEVS];
    int64_t _lastGpuQuery, _lastPersist, _lastRetention;
    NSString *_jobsDir;
    VTScratch *_scratch;
    VTNvmlProc _procs[256];
    VTNvmlProcUtil _putil[256];
}

+ (instancetype)trackerWithConfig:(VTConfig *)cfg collector:(id<VTCollector>)col {
    NSString *dir = [cfg.dataDir stringByAppendingPathComponent:@"jobs"];
    if (VTMkdirP(dir) != 0) return nil;
    VTJobTracker *t = [[VTJobTracker alloc] init];
    t->_cfg = cfg;
    t->_jobsDir = dir;
    t->_jobs = [NSMutableArray array];
    t->_leases = @[];
    t->_scratch = [VTScratch new];
    return t;
}

- (void)dealloc {
    // keep live accumulators and the open blocks for a restart
    [self persist];
    for (VTLinuxJob *j in _jobs) [self flushBlock:j];
}

// ------------------------------------------------------------ agent-coord state

// Re-read the leases from state.json if it changed (rate-limited).
- (void)refreshLeases:(BOOL)force {
    uint64_t now = VTMonoNs();
    if (!force && now - _stateCheckedNs < 60ULL * 1000000000ULL) return;
    _stateCheckedNs = now;
    NSString *path = [_cfg.agentCoordDir stringByAppendingPathComponent:@"state.json"];
    struct stat st;
    if (stat(path.fileSystemRepresentation, &st) != 0) return;
    int64_t mt = (int64_t)st.st_mtim.tv_sec * 1000000000LL + st.st_mtim.tv_nsec;
    if (_hasStateMtime && mt == _stateMtimeNs) return;
    NSData *data = VTReadFile(path, (size_t)64 << 20, NULL);
    NSData *slice = data ? VTJobsLeasesSlice(data) : nil;
    id v = slice ? VTJSONParse(slice) : nil;
    if (![v isKindOfClass:[NSArray class]]) return;
    NSMutableArray<VTLinuxLease *> *out = [NSMutableArray array];
    for (id o in (NSArray *)v) {
        if (![o isKindOfClass:[NSDictionary class]]) continue;
        NSDictionary *d = o;
        VTLinuxLease *l = [VTLinuxLease new];
        l.leaseId = cut255(VTJSONStr(d[@"id"]));
        l.agent = cut255(VTJSONStr(d[@"agent"]));
        l.label = cut255(VTJSONStr(d[@"label"]));
        l.repo = cut255(VTJSONStr(d[@"repo"]));
        l.runUnit = cut255(VTJSONStr(d[@"run_unit"]));
        l.unit = cut255(VTJSONStr(d[@"unit"]));
        l.cores = VTJSONNum(d[@"cores"]);
        l.mem = VTJSONNum(d[@"mem"]);
        l.granted = VTJSONNum(d[@"granted"]);
        // Zig joins the locks into 96 bytes and stops at the first that does
        // not fit (after the "gpu" check of that lock)
        NSMutableData *locks = [NSMutableData data];
        id lk = d[@"locks"];
        if ([lk isKindOfClass:[NSArray class]])
            for (id x in (NSArray *)lk) {
                if (![x isKindOfClass:[NSString class]]) continue;
                if ([x isEqualToString:@"gpu"]) l.gpuLock = YES;
                NSData *xb = VTBytes(x);
                size_t add = xb.length + (locks.length ? 1 : 0);
                if (locks.length + add > 96) break;
                if (locks.length) [locks appendBytes:"," length:1];
                [locks appendData:xb];
            }
        l.locks = VTStringFromData(locks);
        if (l.leaseId.length) [out addObject:l];
    }
    _leases = out;
    _stateMtimeNs = mt;
    _hasStateMtime = YES;
}

- (VTLinuxLease *)findLease:(NSString *)leaseId {
    for (VTLinuxLease *l in _leases)
        if ([l.leaseId isEqualToString:leaseId]) return l;
    return nil;
}

- (VTLinuxLease *)findLeaseByUnit:(NSString *)unit {
    for (VTLinuxLease *l in _leases)
        if ((l.runUnit.length && [l.runUnit isEqualToString:unit]) || (l.unit.length && [l.unit isEqualToString:unit]))
            return l;
    return nil;
}

// ------------------------------------------------------------ discovery

- (VTLinuxJob *)findJob:(NSString *)unit {
    for (VTLinuxJob *j in _jobs)
        if ([j.unit isEqualToString:unit]) return j;
    return nil;
}

- (void)addJob:(VTLinuxLease *)lease unit:(NSString *)unit dir:(NSString *)cdir now:(int64_t)now {
    // a restarted managed unit keeps its lease: reuse the finished entry
    for (VTLinuxJob *j in _jobs) {
        if (lease.leaseId.length && [j.lease.leaseId isEqualToString:lease.leaseId]) {
            [j closeFds];
            j.unit = unit;
            j->alive = YES;
            j->hasPrevCpu = j->hasPrevIo = NO;
            j->hasCpuBase = j->hasIoBase = NO;
            for (int k = 0; k < 3; k++) j->hasPrevPsi[k] = j->hasPsiBase[k] = NO;
            [j openFds:cdir];
            return;
        }
    }
    VTLinuxJob *j = [VTLinuxJob new];
    j.lease = lease;
    j->start = grant_time(lease.granted, now);
    j->seenStart = now;
    j->lastSeen = now;
    j.unit = unit;
    j->alive = YES;
    [j clearBlock:now - vt_mod_floor(now, INTERVAL)];
    [j openFds:cdir];
    [_jobs addObject:j];
    [self restore:j];
}

- (void)discover:(int64_t)now {
    NSString *root = _cfg.cgroupRoot;
    for (NSString *slice in VTListDir(root) ?: @[]) {
        if (![slice hasSuffix:@".slice"]) continue;
        NSString *sdir = [root stringByAppendingPathComponent:slice];
        for (NSString *unit in VTListDir(sdir) ?: @[]) {
            BOOL isScope = [unit hasPrefix:@"agent-coord-L"] && [unit hasSuffix:@".scope"];
            BOOL isService = [unit hasSuffix:@".service"] && ![unit isEqualToString:@"agent-coord.service"];
            if (!isScope && !isService) continue;
            // NAME_MAX: a unit name is kept whole so findJob matches it again
            if (VTBytes(unit).length > 255) continue;
            VTLinuxJob *existing = [self findJob:unit];
            if (existing) {
                existing->lastSeen = now;
                continue;
            }
            VTLinuxLease *lease;
            if (isScope) {
                NSString *rest = [unit substringFromIndex:@"agent-coord-".length];
                NSRange dash = [rest rangeOfString:@"-"];
                NSString *lid = dash.location == NSNotFound ? rest : [rest substringToIndex:dash.location];
                lease = [self findLease:lid];
                if (!lease) {
                    [self refreshLeases:YES];
                    lease = [self findLease:lid];
                }
                if (!lease) {
                    lease = [VTLinuxLease new];
                    lease.leaseId = lid;
                }
            } else {
                lease = [self findLeaseByUnit:unit];
                if (!lease) continue;
            }
            if (_jobs.count >= MAX_JOBS) return;
            [self addJob:lease unit:unit dir:[sdir stringByAppendingPathComponent:unit] now:now];
        }
    }
}

// ------------------------------------------------------------ files

static int append_file(NSString *path, NSData *data) {
    int fd = open(path.fileSystemRepresentation, O_WRONLY | O_CREAT | O_APPEND | O_CLOEXEC, 0600);
    if (fd < 0) return -errno;
    int rc = vt_write_all(fd, data.bytes, data.length);
    VTFsyncFull(fd);
    close(fd);
    return rc;
}

// Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
- (void)flushBlock:(VTLinuxJob *)j {
    if (!j->blockUsed) return;
    NSMutableData *p = [NSMutableData data], *frame = [NSMutableData data];
    VTJobsEncodeBlock(p, _scratch, j.lease.leaseId, j.unit, j->blockStart, j->block);
    [frame vt_u32:(uint32_t)p.length];
    [frame vt_u32:vt_crc32(p.bytes, p.length)];
    [frame appendData:p];
    NSString *path =
        [NSString stringWithFormat:@"%@/%lld.vjs", _jobsDir, (long long)(j->blockStart - vt_mod_floor(j->blockStart, 86400))];
    if (append_file(path, frame) == 0) j->blockUsed = NO;
}

- (void)record:(VTLinuxJob *)j now:(int64_t)now series:(int)s value:(int64_t)v {
    if (now >= j->blockStart + (int64_t)SLOTS * INTERVAL) {
        [self flushBlock:j];
        [j clearBlock:now - vt_mod_floor(now, INTERVAL)];
    }
    if (now < j->blockStart) return;
    int64_t slot = (now - j->blockStart) / INTERVAL;
    if (slot >= SLOTS) return;
    j->block[s][slot] = vt_clamp32(v);
    j->blockUsed = YES;
    j->last[s] = v;
}

- (void)finish:(VTLinuxJob *)j now:(int64_t)now {
    [self flushBlock:j];
    [j closeFds];
    NSMutableData *b = [NSMutableData data];
    common_json(b, j, now);
    kv_i(b, "end", now);
    [b vt_cstr:"}\n"];
    append_file([NSString stringWithFormat:@"%@/%@.jsonl", _jobsDir, VTMonthName(now)], b);
}

// Persist live accumulators so a daemon restart keeps job energy and peaks.
- (void)persist {
    NSMutableData *b = [NSMutableData data];
    for (VTLinuxJob *j in _jobs) {
        if (!j->alive) continue;
        char a[400], c[400], d[400], e[400], g[400];
        [b appendData:j.unitBytes];
        char t[2400];
        int n = snprintf(t, sizeof t, " %lld %s %s %s %llu %llu %s %llu %s\n", (long long)j->start,
                         vt_zfmt(a, sizeof a, j->eCpuJ, 3), vt_zfmt(c, sizeof c, j->eGpuJ, 3),
                         vt_zfmt(d, sizeof d, j->coresMax, 3), (unsigned long long)j->memPeak,
                         (unsigned long long)j->vramPeak, vt_zfmt(e, sizeof e, j->smSum, 1), (unsigned long long)j->smN,
                         vt_zfmt(g, sizeof g, j->gpuActiveS, 1));
        [b appendBytes:t length:(size_t)n < sizeof t ? (size_t)n : sizeof t - 1];
    }
    VTWriteAtomic(_jobsDir, @"live.state", b);
}

static BOOL next_space_tok(const char **p, const char *end, VTText *t) {
    while (*p < end && **p == ' ') (*p)++;
    if (*p >= end) return NO;
    t->p = *p;
    while (*p < end && **p != ' ') (*p)++;
    t->n = (size_t)(*p - t->p);
    return YES;
}

static double tok_f(const char **p, const char *end) {
    VTText t;
    double v;
    if (!next_space_tok(p, end, &t) || !vt_parse_f64(t.p, t.n, &v) || !isfinite(v)) return 0;
    return v;
}

static uint64_t tok_u(const char **p, const char *end) {
    VTText t;
    uint64_t v;
    return next_space_tok(p, end, &t) && vt_parse_u64(t.p, t.n, &v) ? v : 0;
}

- (void)restore:(VTLinuxJob *)j {
    NSData *data = VTReadFile([_jobsDir stringByAppendingPathComponent:@"live.state"], (size_t)1 << 20, NULL);
    if (!data) return;
    VTLines it = vt_lines(data.bytes, data.length);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        // Zig tokenizes on ' ' only
        const char *p = line.p, *end = line.p + line.n;
        VTText unit, st;
        if (!next_space_tok(&p, end, &unit) || unit.n != j.unitBytes.length ||
            memcmp(unit.p, j.unitBytes.bytes, unit.n) != 0)
            continue;
        int64_t start;
        if (next_space_tok(&p, end, &st) && vt_parse_i64(st.p, st.n, &start) && VT_SANE_TIME(start)) j->start = start;
        j->eCpuJ = tok_f(&p, end);
        j->eGpuJ = tok_f(&p, end);
        j->coresMax = tok_f(&p, end);
        j->memPeak = tok_u(&p, end);
        j->vramPeak = tok_u(&p, end);
        j->smSum = tok_f(&p, end);
        j->smN = tok_u(&p, end);
        j->gpuActiveS = tok_f(&p, end);
        return;
    }
}

- (void)retention:(int64_t)now {
    int64_t cutoff = sat_sub(now, _cfg.jobsRetention); // Zig: now -| retention
    for (NSString *name in VTListDir(_jobsDir) ?: @[]) {
        NSData *nb = VTBytes(name);
        const char *s = nb.bytes;
        size_t n = nb.length;
        BOOL old = NO;
        int64_t v;
        if ([name hasSuffix:@".vjs"]) {
            if (!vt_parse_i64(s, n - 4, &v)) continue;
            old = vt_sat_add(v, 86400) < cutoff;
        } else if ([name hasSuffix:@".jsonl"] && n == 13) {
            // YYYY-MM.jsonl: drop when the whole month is past the cutoff
            int64_t y, m;
            if (!vt_parse_i64(s, 4, &y) || !vt_parse_i64(s + 5, 2, &m)) continue;
            old = VTMonthStart(m == 12 ? y + 1 : y, m == 12 ? 1 : m + 1) < cutoff;
        }
        if (old && n < 64) unlink([_jobsDir stringByAppendingPathComponent:name].fileSystemRepresentation);
    }
}

// ------------------------------------------------------------ sampling

static const char *read_fd(int fd, char *buf, size_t cap, size_t *n) {
    long r = vt_pread_small(fd, buf, cap);
    if (r < 0) return NULL;
    *n = (size_t)r;
    return buf;
}

static BOOL trimmed_u64(const char *text, size_t n, uint64_t *v) {
    while (n && (text[n - 1] == '\n' || text[n - 1] == ' ')) n--;
    return vt_parse_u64(text, n, v);
}

- (void)sampleJob:(VTLinuxJob *)j nowNs:(uint64_t)nowNs {
    char buf[4096];
    size_t n;
    double dt = j->prevNs > 0 ? (double)(nowNs - j->prevNs) / 1e9 : 0;
    j->cpuDeltaUs = 0;
    int64_t now = VTNowS();
    const char *text = read_fd(j->fds[0], buf, sizeof buf, &n);
    if (!text) {
        j->alive = NO;
        return;
    }
    j->lastSeen = now;
    VTCgCpuStat cs;
    vt_parse_cpu_stat(text, n, &cs);
    if (!j->hasCpuBase) {
        j->cpuBase = cs;
        j->hasCpuBase = YES;
    }
    if (j->hasPrevCpu && dt > 0) {
        double d = (double)subs(cs.usageUs, j->prevCpu.usageUs);
        j->cpuDeltaUs = d;
        double cores = d / 1e6 / dt;
        [self record:j now:now series:S_CPU value:vt_f2i(cores * 100)];
        [self record:j now:now series:S_CPU_SYS value:vt_f2i((double)subs(cs.systemUs, j->prevCpu.systemUs) / 1e6 / dt * 100)];
        if (cores > j->coresMax) j->coresMax = cores;
        double bk = round(cores * 4);
        j->hist[bk < 255 ? (size_t)bk : 255]++;
        j->spark[j->sparkHead] = (float)cores;
        j->sparkHead = (j->sparkHead + 1) % NSPARK;
    }
    j->prevCpu = cs;
    j->hasPrevCpu = YES;
    j->cpu = cs;
    uint64_t v;
    if ((text = read_fd(j->fds[1], buf, sizeof buf, &n)) && trimmed_u64(text, n, &v)) {
        [self record:j now:now series:S_MEM value:(int64_t)(v >> 20)];
        j->memSum += (double)v;
        j->memN++;
        if (v > j->memPeak) j->memPeak = v;
    }
    if ((text = read_fd(j->fds[2], buf, sizeof buf, &n)) && trimmed_u64(text, n, &v) && v > j->memPeak) j->memPeak = v;
    if ((text = read_fd(j->fds[3], buf, sizeof buf, &n))) {
        uint64_t io[2];
        vt_parse_io_stat(text, n, io);
        if (!j->hasIoBase) {
            memcpy(j->ioBase, io, sizeof io);
            j->hasIoBase = YES;
        }
        if (j->hasPrevIo && dt > 0) {
            [self record:j now:now series:S_IO_R value:vt_f2i(vt_sig((double)subs(io[0], j->prevIo[0]) / 1024 / dt, 2))];
            [self record:j now:now series:S_IO_W value:vt_f2i(vt_sig((double)subs(io[1], j->prevIo[1]) / 1024 / dt, 2))];
        }
        memcpy(j->prevIo, io, sizeof io);
        j->hasPrevIo = YES;
        memcpy(j->io, io, sizeof io);
    }
    for (int k = 0; k < 3; k++) {
        if (!(text = read_fd(j->fds[4 + k], buf, sizeof buf, &n))) continue;
        VTPressure ps;
        vt_parse_pressure(text, n, &ps);
        if (!ps.hasSome) continue;
        uint64_t pv = ps.someUs;
        if (!j->hasPsiBase[k]) {
            j->psiBase[k] = pv;
            j->hasPsiBase[k] = YES;
        }
        if (j->hasPrevPsi[k] && dt > 0) {
            double x = (double)subs(pv, j->prevPsi[k]) / (dt * 1e4);
            [self record:j now:now series:S_PSI_CPU + k value:vt_f2i(x < 100 ? x : 100)];
        }
        j->prevPsi[k] = pv;
        j->hasPrevPsi[k] = YES;
        j->psiUs[k] = pv;
    }
    j->prevNs = nowNs;
}

- (VTLinuxJob *)jobOfPid:(unsigned)pid {
    char p[64], b[1024];
    snprintf(p, sizeof p, "/proc/%u/cgroup", pid);
    int fd = open(p, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return nil;
    long n = vt_pread_small(fd, b, sizeof b);
    close(fd);
    VTText cg;
    if (n < 0 || !vt_cgroup_v2_path(b, (size_t)n, &cg)) return nil;
    for (VTLinuxJob *j in _jobs)
        if (j->alive && j.unitBytes.length && memmem(cg.p, cg.n, j.unitBytes.bytes, j.unitBytes.length)) return j;
    return nil;
}

// Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup. NVML
// per-process queries cost ~1.5 ms each, so they run every 10 s and the
// values are held in between (also skipped when no job is running).
- (void)sampleGpu:(VTNvml *)nv now:(int64_t)now {
    if (!nv) return;
    BOOL any = NO;
    for (VTLinuxJob *j in _jobs) any = any || j->alive;
    if (any && now - _lastGpuQuery >= GPU_EVERY) {
        _lastGpuQuery = now;
        for (VTLinuxJob *j in _jobs) {
            j->vramNow = 0;
            j->smNow = 0;
            j->smSeen = NO;
        }
        for (NSUInteger d = 0; d < nv.count; d++) {
            uint64_t pt = cpu_ns();
            size_t np = [nv processes:d into:_procs capacity:VT_ARRAY_LEN(_procs)];
            mark(6, &pt);
            for (size_t k = 0; k < np; k++) {
                VTLinuxJob *j = [self jobOfPid:_procs[k].pid];
                if (j && _procs[k].usedGpuMemory < (1ULL << 50)) j->vramNow += _procs[k].usedGpuMemory;
            }
            mark(6, &pt);
            size_t nu = [nv processUtil:d into:_putil capacity:VT_ARRAY_LEN(_putil)];
            mark(7, &pt);
            // several samples per pid are possible: average them per pid
            const VTNvmlProcUtil *ps = _putil;
            for (size_t k = 0; k < nu; k++) {
                BOOL dup = NO;
                for (size_t e = 0; e < k; e++) dup = dup || ps[e].pid == ps[k].pid;
                if (dup) continue;
                double sum = 0, cnt = 0;
                for (size_t e = k; e < nu; e++)
                    if (ps[e].pid == ps[k].pid) {
                        sum += ps[e].smUtil;
                        cnt += 1;
                    }
                VTLinuxJob *j = [self jobOfPid:ps[k].pid];
                if (!j) continue;
                j->smNow += sum / cnt;
                j->smSeen = YES;
            }
        }
        for (VTLinuxJob *j in _jobs)
            if (j->smNow > 100) j->smNow = 100;
    }
    for (VTLinuxJob *j in _jobs) {
        if (!j->alive) continue;
        if (j->vramNow > j->vramPeak) j->vramPeak = j->vramNow;
        if (j->smSeen) {
            j->smSum += j->smNow;
            j->smN++;
            if (j->smNow > 0) j->gpuActiveS += INTERVAL;
        }
    }
}

// Called every daemon tick (1 s); samples jobs every 2 s.
- (void)tick:(int64_t)now collector:(id<VTCollector>)col {
    VTLinuxCollector *lc = [(id)col isKindOfClass:[VTLinuxCollector class]] ? (VTLinuxCollector *)col : nil;
    if (lc) {
        const VTLinuxShared *sh = lc.shared;
        _accBusyUs += sh->busyUs;
        if (sh->hasPkg) {
            _accPkgJ += sh->pkgW * sh->dtS;
            _accPkgKnown = YES;
        }
        for (int i = 0; i < VT_NVML_MAX_DEVS; i++)
            if (sh->hasGpu[i]) _accGpuJ[i] += sh->gpuW[i] * sh->dtS;
    }
    if (vt_mod_floor(now, INTERVAL) != 0) return;
    @autoreleasepool {
        [self jobTick:now nvml:lc.nvml];
    }
}

- (void)jobTick:(int64_t)now nvml:(VTNvml *)nv {
    uint64_t pt = cpu_ns();
    [self refreshLeases:NO];
    mark(0, &pt);
    [self discover:now];
    mark(1, &pt);
    uint64_t nowNs = VTMonoNs();
    // per-job cgroup counters
    double totalJobCpu = 0;
    for (VTLinuxJob *j in _jobs) {
        if (!j->alive) continue;
        [self sampleJob:j nowNs:nowNs];
        totalJobCpu += j->cpuDeltaUs;
    }
    mark(2, &pt);
    [self sampleGpu:nv now:now];
    mark(3, &pt);
    // energy apportioning
    double busy = _accBusyUs > totalJobCpu ? _accBusyUs : totalJobCpu;
    double smTotal = 0;
    size_t lockHolders = 0;
    for (VTLinuxJob *j in _jobs) {
        if (!j->alive) continue;
        if (j->smSeen) smTotal += j->smNow;
        if (j.lease.gpuLock) lockHolders++;
    }
    double gpuJ = 0;
    for (int i = 0; i < VT_NVML_MAX_DEVS; i++) gpuJ += _accGpuJ[i];
    for (VTLinuxJob *j in _jobs) {
        if (!j->alive) continue;
        double ej = 0, eg = 0;
        if (_accPkgKnown && busy > 0) ej = _accPkgJ * (j->cpuDeltaUs / busy);
        if (smTotal > 0) eg = gpuJ * (j->smNow / smTotal);
        else if (lockHolders > 0 && j.lease.gpuLock) eg = gpuJ / (double)lockHolders;
        j->eCpuJ += ej;
        j->eGpuJ += eg;
        double w = (ej + eg) / INTERVAL;
        [self record:j now:now series:S_W value:vt_f2i(w * 10)];
        if (j->vramNow > 0 || j->smSeen) {
            [self record:j now:now series:S_VRAM value:(int64_t)(j->vramNow >> 20)];
            [self record:j now:now series:S_SM value:vt_f2i(j->smNow)];
        }
    }
    _accBusyUs = 0;
    _accPkgJ = 0;
    _accPkgKnown = NO;
    memset(_accGpuJ, 0, sizeof _accGpuJ);
    // finished jobs: cgroup gone (swap-remove, as Zig, so the order matches)
    NSUInteger i = 0;
    while (i < _jobs.count) {
        VTLinuxJob *j = _jobs[i];
        if (!j->alive && now - j->lastSeen > 10) {
            [self finish:j now:now];
            [_jobs exchangeObjectAtIndex:i withObjectAtIndex:_jobs.count - 1];
            [_jobs removeLastObject];
        } else {
            i++;
        }
    }
    mark(5, &pt);
    if (now - _lastPersist >= 60) {
        [self persist];
        _lastPersist = now;
    }
    if (now - _lastRetention >= 86400) {
        [self retention:now];
        _lastRetention = now;
    }
    mark(4, &pt);
}

- (void)appendJSON:(NSMutableData *)out since:(int64_t)since {
    int64_t now = VTNowS();
    [out vt_cstr:"{\"live\":["];
    BOOL first = YES;
    for (VTLinuxJob *j in _jobs) {
        if (!j->alive) continue;
        if (!first) [out vt_byte:','];
        first = NO;
        live_json(out, j, now);
    }
    [out vt_cstr:"],\"done\":["];
    if (since > 0) VTAppendSummaries(_jobsDir, since, out);
    [out vt_cstr:"]}"];
}

// Like Zig, an unknown key still gives a (empty) result rather than nil.
- (VTResult *)seriesForKey:(NSData *)key {
    VTLinuxJob *live = nil;
    for (VTLinuxJob *j in _jobs)
        if ([key isEqualToData:VTBytes(j.lease.leaseId)] || [key isEqualToData:j.unitBytes]) live = j;
    VTResult *res = VTJobsReadSeries(_jobsDir, key, live ? live->start : 0);
    if (live && live->blockUsed) {
        int64_t v64[SLOTS];
        for (int s = 0; s < NS; s++) {
            for (int i = 0; i < SLOTS; i++) v64[i] = live->block[s][i] == INT32_MIN ? VT_MISSING : live->block[s][i];
            [res addRaw64:(NSUInteger)s start:live->blockStart interval:INTERVAL values:v64 count:SLOTS scale:VTJobsSeriesScales[s]];
        }
    }
    return res;
}

// Development: CPU per job-tracker tick, by phase (uses --data for job files).
+ (void)bench:(VTConfig *)cfg iterations:(int)n {
    if (n < 1) n = 1;
    VTRegistry *reg = [VTRegistry new];
    id<VTCollector> col = VTCollectorCreate(reg);
    VTSample *s = [VTSample new];
    VTJobTracker *t = [VTJobTracker trackerWithConfig:cfg collector:col];
    if (!t) {
        VTErr(@"vitals: cannot create %@/jobs\n", cfg.dataDir);
        return;
    }
    int64_t now = VTNowS();
    now -= vt_mod_floor(now, 2);
    for (int i = 0; i < 2; i++) {
        [s resetCount:reg.count time:VTNowS()];
        [col sample:s];
        [t tick:now collector:col];
        now += 2;
        VTSleepMs(1000);
    }
    memset(profNs, 0, sizeof profNs);
    for (int i = 0; i < n; i++) {
        VTSleepMs(2000);
        [s resetCount:reg.count time:VTNowS()];
        [col sample:s];
        [t tick:now collector:col];
        now += 2;
    }
    uint64_t total = 0;
    for (int i = 0; i < 8; i++) {
        VTOutF(@"%s: %llu us/tick\n", profNames[i], (unsigned long long)(profNs[i] / (uint64_t)n / 1000));
        total += profNs[i];
    }
    VTOutF(@"total: %llu us/tick (%lu jobs)\n", (unsigned long long)(total / (uint64_t)n / 1000),
           (unsigned long)t->_jobs.count);
    VTOutFlush();
}

@end

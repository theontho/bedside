// Linux sampler (port of collect_linux.zig via the C port): /proc and /sys
// through file descriptors kept open and re-read with pread, NVML through
// dlopen, RAPL through powercap or the vitals-rapl helper. No process is
// spawned per sample and the steady-state sample allocates no objects.
#import "VTCollectLinux.h"
#import "VTSensors.h"
#import "VTAmd.h"
#import "VTFs.h"
#import "VTLinuxParse.h"
#import "VTLinuxSys.h"
#import "VTRapl.h"

#include <arpa/inet.h>
#include <ctype.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define MAX_CORES 256
#define MAX_ITEMS 32
#define MAX_CORETEMPS 128
#define NS_PER_S 1000000000ULL
#define RESCAN_NS (60 * NS_PER_S)
#define SLOW_NS (30 * NS_PER_S)
// CPU frequency and per-core temperatures change slowly and some of their
// reads cost an IPI per CPU, so they are read every 5 s and held.
#define MEDIUM_NS (5 * NS_PER_S)
#define USER_HZ 100

// Small per-device state objects; the sampler reads their ivars directly.
@interface VTLinuxDisk : NSObject {
  @public
    NSString *name;
    NSData *bytes;
    uint32_t r, w, u;
    BOOL hasPrev, seen;
    uint64_t prev[3];
}
@end
@implementation VTLinuxDisk
@end

@interface VTLinuxNet : NSObject {
  @public
    NSString *name, *kind;
    NSData *bytes;
    uint32_t rx, tx, rxt, txt;
    BOOL hasPrev, seen;
    uint64_t prev[2];
}
@end
@implementation VTLinuxNet
@end

@interface VTLinuxTemp : NSObject {
  @public
    NSString *name;
    int fd;
    uint32_t sid;
    BOOL hasLast, isCpu;
    int64_t last;
}
@end
@implementation VTLinuxTemp
- (void)dealloc {
    if (fd >= 0) close(fd);
}
@end

enum { P_TEMPS, P_RAPL, P_NVML, P_AMD, P_PROCS, P_STAT, P_PSI, P_MEM, P_DISKNET, P_COUNT };
static const char *profNames[P_COUNT] = {"temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"};

static int64_t u2i(uint64_t v) { return v > INT64_MAX ? INT64_MAX : (int64_t)v; }
static uint64_t subs(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }
static int64_t milli_to_unit(int64_t v) { return vt_div_floor(vt_sat_add(v, 500), 1000); }
static int64_t kib_to_mib(uint64_t kb) { return u2i(kb / 1024 + (kb % 1024 >= 512)); }

// NAME_MAX, as Zig main: longer device names are skipped rather than cut.
static BOOL name_fits(NSString *name) { return VTBytes(name).length <= 255; }

static BOOL same_bytes(NSData *d, VTText t) { return d.length == t.n && (t.n == 0 || memcmp(d.bytes, t.p, t.n) == 0); }

@implementation VTLinuxCollector {
    VTRegistry *_reg;
    VTReadBuf _buf;
    VTCpuTicks *_coresPrev, *_coresCur;
    size_t _ncores;
    BOOL _hasTotalPrev, _hasForksPrev;
    VTCpuTicks _totalPrev;
    uint64_t _forksPrev, _prevNs;
    int _fdStat, _fdLoad, _fdMem, _fdVm, _fdDisk, _fdNet, _fdPsi[3], _fdArc;
    BOOL _psiHas[3][2];
    uint64_t _psiPrev[3][2];
    BOOL _hasVmPrev, _hasArcPrev;
    VTVmStat _vmPrev;
    VTArc _arcPrev;
    int _zram[8];
    size_t _nzram;
    NSMutableArray<VTLinuxDisk *> *_disks;
    NSMutableArray<VTLinuxNet *> *_nets;
    NSMutableArray<VTLinuxTemp *> *_temps;
    VTAmdGpus *_amd;
    uint32_t _nvIds[VT_NVML_MAX_DEVS][12];
    // slow NVML fields held between refreshes: limit, fan, pstate
    BOOL _nvSlowHas[VT_NVML_MAX_DEVS][3];
    double _nvSlowLimit[VT_NVML_MAX_DEVS];
    uint32_t _nvSlowFan[VT_NVML_MAX_DEVS];
    int32_t _nvSlowPstate[VT_NVML_MAX_DEVS];
    uint64_t _lastSlowDev;
    size_t _nvPaged;
    VTRapl *_rapl;
    uint64_t _lastScan, _lastSlow;
    VTFs *_fs;
    NSString *_cpuName;
    BOOL _hasBoot;
    int64_t _bootTime;
    // CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo
    int _freqFds[MAX_CORES];
    size_t _nfreq;
    int _fdCpuinfo;
    BOOL _hasMhz;
    double _mhzLast;
    uint64_t _lastMedium;
    // Intel coretemp "Core K" sensors mapped to logical CPUs (t.c.N)
    int _ctFds[MAX_CORETEMPS];
    size_t _nct;
    BOOL _ctHas[MAX_CORETEMPS];
    int64_t _ctLast[MAX_CORETEMPS];
    int16_t _ctOfCpu[MAX_CORES];
    uint32_t _ctIds[MAX_CORES];
    BOOL _ctScanned;
    VTLinuxShared _shared;
    struct {
        uint32_t cpu, usr, sys, iow, nice, load1, load5, load15, mhz, run, blk, forks, psi[6], mtotal, mavail, mused,
            mcache, mfree, mwired, mapp, swused, swtotal, swin, swout, majflt, zorig, zmem, arc, archit, pkg, core,
            procs, ag[3];
    } _id;
    uint32_t _coreIds[MAX_CORES];
    BOOL _profile;
    uint64_t _profNs[P_COUNT];
    // every hwmon reading: the sensors panel (on demand), t.board and fan.N
    hwmon_t _hw;
    BOOL _hasBoardId, _hasBattId;
    uint32_t _boardId, _battId;
    uint32_t _fanIds[16];
    uint16_t _fanItems[16];
    size_t _nfans;
}

- (const VTLinuxShared *)shared {
    return &_shared;
}

// ------------------------------------------------------------ setup

- (void)registerFixed {
    VTRegistry *r = _reg;
    _id.cpu = [r add:@"cpu" scale:10];
    _id.usr = [r add:@"cpu.usr" scale:1];
    _id.sys = [r add:@"cpu.sys" scale:1];
    _id.iow = [r add:@"cpu.iow" scale:1];
    _id.nice = [r add:@"cpu.nice" scale:1];
    _id.load1 = [r add:@"load1" scale:100];
    _id.load5 = [r add:@"load5" scale:100];
    _id.load15 = [r add:@"load15" scale:100];
    _id.run = [r add:@"procs.run" scale:1];
    _id.blk = [r add:@"procs.blk" scale:1];
    _id.forks = [r add:@"forks" scale:1];
    NSArray *pn = @[ @"psi.cpu", @"psi.cpu.f", @"psi.mem", @"psi.mem.f", @"psi.io", @"psi.io.f" ];
    for (int i = 0; i < 6; i++) _id.psi[i] = [r add:pn[i] scale:1];
    _id.mtotal = [r add:@"mem.total" scale:1];
    _id.mavail = [r add:@"mem.avail" scale:1];
    _id.mused = [r add:@"mem.used" scale:1];
    _id.mcache = [r add:@"mem.cache" scale:1];
    _id.mfree = [r add:@"mem.free" scale:1];
    _id.mwired = [r add:@"mem.wired" scale:1];
    _id.mapp = [r add:@"mem.app" scale:1];
    _id.swused = [r add:@"swap.used" scale:1];
    _id.swtotal = [r add:@"swap.total" scale:1];
    _id.swin = [r add:@"swap.in" scale:1];
    _id.swout = [r add:@"swap.out" scale:1];
    _id.majflt = [r add:@"majflt" scale:1];
    _id.procs = [r add:@"procs" scale:1];
    _id.ag[0] = [r add:@"ag.claude" scale:1];
    _id.ag[1] = [r add:@"ag.codex" scale:1];
    _id.ag[2] = [r add:@"ag.node" scale:1];
    if (_fdArc >= 0) {
        _id.arc = [r add:@"arc.size" scale:1];
        _id.archit = [r add:@"arc.hit" scale:1];
    }
}

- (void)openFreq {
    for (size_t i = 0; i < MAX_CORES; i++) {
        int fd = vt_open_ro([NSString stringWithFormat:@"/sys/devices/system/cpu/cpu%zu/cpufreq/scaling_cur_freq", i]);
        if (fd < 0) break;
        _freqFds[i] = fd;
        _nfreq++;
    }
    if (_nfreq == 0) {
        _fdCpuinfo = vt_open_ro(@"/proc/cpuinfo");
        if (_fdCpuinfo < 0) return;
    }
    _id.mhz = [_reg add:@"cpu.mhz" scale:1];
}

- (BOOL)readMhz:(double *)out {
    if (_nfreq > 0) {
        double sum = 0;
        size_t n = 0;
        for (size_t i = 0; i < _nfreq; i++) {
            uint64_t v;
            if (!vt_read_u64_fd(_freqFds[i], &v)) continue;
            sum += (double)v;
            n++;
        }
        if (!n) return NO;
        *out = sum / (double)n / 1000;
        return YES;
    }
    size_t len;
    const char *text = vt_read_fd(&_buf, _fdCpuinfo, &len);
    return text && vt_parse_cpuinfo_mhz(text, len, out);
}

static BOOL topo_value(size_t cpu, NSString *what, uint64_t *v) {
    NSString *s = VTReadSmall([NSString stringWithFormat:@"/sys/devices/system/cpu/cpu%zu/topology/%@", cpu, what]);
    if (!s) return NO;
    NSData *b = VTBytes(s);
    if (!vt_parse_u64(b.bytes, b.length, v)) *v = UINT64_MAX;
    return YES;
}

static NSString *_Nullable link_base(NSString *path) {
    char lb[512];
    ssize_t n = readlink(path.fileSystemRepresentation, lb, sizeof lb - 1);
    if (n <= 0) return nil;
    lb[n] = 0;
    const char *slash = strrchr(lb, '/');
    const char *base = slash ? slash + 1 : lb;
    return VTString(base, strlen(base));
}

// Map coretemp "Core K" inputs of package P to the logical CPUs whose
// topology says (package P, core K). AMD k10temp has no per-core value.
- (void)scanCoreTemps:(NSString *)hw {
    uint64_t pkg = 0;
    NSString *base = link_base([NSString stringWithFormat:@"/sys/class/hwmon/%@/device", hw]);
    NSRange dot = base ? [base rangeOfString:@"." options:NSBackwardsSearch] : NSMakeRange(NSNotFound, 0);
    if (dot.location != NSNotFound) {
        NSData *b = VTBytes([base substringFromIndex:dot.location + 1]);
        if (!vt_parse_u64(b.bytes, b.length, &pkg) || pkg > UINT32_MAX) pkg = 0;
    }
    for (size_t k = 1; k < 256; k++) {
        NSString *label = VTReadSmall([NSString stringWithFormat:@"/sys/class/hwmon/%@/temp%zu_label", hw, k]);
        if (!label) {
            if (k > 2) break;
            continue;
        }
        NSData *lb = VTBytes(label);
        uint32_t core;
        if (!vt_core_label(lb.bytes, lb.length, &core)) continue;
        if (_nct == MAX_CORETEMPS) return;
        int fd = vt_open_ro([NSString stringWithFormat:@"/sys/class/hwmon/%@/temp%zu_input", hw, k]);
        if (fd < 0) continue;
        size_t slot = _nct++;
        _ctFds[slot] = fd;
        for (size_t cpu = 0; cpu < MAX_CORES; cpu++) {
            // as Zig main readCpuTopo: core_id and physical_package_id read
            // separately, a missing package id counts as 0
            uint64_t cid, ppid;
            if (!topo_value(cpu, @"core_id", &cid)) break;
            if (!topo_value(cpu, @"physical_package_id", &ppid) || ppid == UINT64_MAX) ppid = 0;
            if (cid == UINT64_MAX) cid = 999999;
            if (cid != core || ppid != pkg) continue;
            _ctOfCpu[cpu] = (int16_t)slot;
            _ctIds[cpu] = [_reg scale:1 format:@"t.c.%zu", cpu];
        }
    }
}

- (void)readCpuName {
    NSData *stat = VTReadFile(@"/proc/stat", (size_t)64 << 20, NULL);
    if (stat) _hasBoot = vt_parse_btime(stat.bytes, stat.length, &_bootTime);
    _cpuName = @"CPU";
    NSData *info = VTReadFile(@"/proc/cpuinfo", (size_t)64 << 20, NULL);
    if (!info) return;
    VTLines it = vt_lines(info.bytes, info.length);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        if (!vt_text_starts(line, "model name")) continue;
        const char *colon = memchr(line.p, ':', line.n);
        if (!colon) continue;
        const char *s = colon + 1, *e = line.p + line.n;
        while (s < e && *s == ' ') s++;
        while (e > s && e[-1] == ' ') e--;
        _cpuName = VTCleanCpuName(s, (size_t)(e - s));
        return;
    }
}

// ------------------------------------------------------------ discovery

- (VTLinuxDisk *)findDisk:(VTText)name {
    for (VTLinuxDisk *d in _disks)
        if (same_bytes(d->bytes, name)) return d;
    return nil;
}

- (VTLinuxNet *)findNet:(VTText)name {
    for (VTLinuxNet *n in _nets)
        if (same_bytes(n->bytes, name)) return n;
    return nil;
}

static VTText text_of(NSData *d) { return vt_text(d.bytes, d.length); }

- (void)scanDisks {
    NSArray<NSString *> *names = VTDirNames(@"/sys/block");
    if (!names) return;
    for (VTLinuxDisk *d in _disks) d->seen = NO;
    static const char *skip[] = {"loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"};
    for (NSString *name in names) {
        NSData *b = VTBytes(name);
        BOOL bad = NO;
        for (size_t k = 0; k < VT_ARRAY_LEN(skip); k++)
            if (vt_text_starts(text_of(b), skip[k])) bad = YES;
        if (bad || !name_fits(name)) continue;
        if (!VTPathExists([NSString stringWithFormat:@"/sys/block/%@/device", name])) continue;
        VTLinuxDisk *d = [self findDisk:text_of(b)];
        if (!d) {
            if (_disks.count == MAX_ITEMS) continue;
            d = [VTLinuxDisk new];
            d->name = name;
            d->bytes = b;
            d->r = [_reg scale:1 format:@"d.%@.r", name];
            d->w = [_reg scale:1 format:@"d.%@.w", name];
            d->u = [_reg scale:1 format:@"d.%@.u", name];
            [_disks addObject:d];
        }
        d->seen = YES;
    }
}

- (void)scanNets {
    NSArray<NSString *> *names = VTDirNames(@"/sys/class/net");
    if (!names) return;
    for (VTLinuxNet *n in _nets) n->seen = NO;
    for (NSString *name in names) {
        if (!name_fits(name)) continue;
        NSString *kind;
        if ([name hasPrefix:@"tailscale"]) {
            kind = @"tailscale";
        } else if ([name hasPrefix:@"wg"]) {
            kind = @"vpn";
        } else {
            NSString *base = [@"/sys/class/net/" stringByAppendingString:name];
            if (!VTPathExists([base stringByAppendingString:@"/device"])) continue;
            BOOL wireless = VTPathExists([base stringByAppendingString:@"/wireless"]) ||
                            VTPathExists([base stringByAppendingString:@"/phy80211"]);
            kind = wireless ? @"wifi" : @"ether";
        }
        NSData *b = VTBytes(name);
        VTLinuxNet *n = [self findNet:text_of(b)];
        if (!n) {
            if (_nets.count == MAX_ITEMS) continue;
            n = [VTLinuxNet new];
            n->name = name;
            n->bytes = b;
            n->kind = kind;
            n->rx = [_reg scale:1 format:@"n.%@.rx", name];
            n->tx = [_reg scale:1 format:@"n.%@.tx", name];
            n->rxt = [_reg scale:1 format:@"n.%@.rxtot", name];
            n->txt = [_reg scale:1 format:@"n.%@.txtot", name];
            [_nets addObject:n];
        }
        n->seen = YES;
    }
}

- (void)addTemp:(NSString *)name path:(NSString *)path {
    if (!name_fits(name)) return;
    for (VTLinuxTemp *t in _temps)
        if ([t->name isEqualToString:name]) return;
    if (_temps.count == MAX_ITEMS) return;
    int fd = vt_open_ro(path);
    if (fd < 0) return;
    VTLinuxTemp *t = [VTLinuxTemp new];
    t->fd = fd;
    t->name = name;
    t->isCpu = [name isEqualToString:@"cpu"];
    t->sid = [_reg scale:1 format:@"t.%@", name];
    [_temps addObject:t];
}

- (void)scanTemps {
    NSArray<NSString *> *hws = VTDirNames(@"/sys/class/hwmon");
    if (!hws) return;
    size_t nvmeN = 0;
    for (NSString *hw in hws) {
        NSString *dir = [@"/sys/class/hwmon/" stringByAppendingString:hw];
        NSString *name = VTReadSmall([dir stringByAppendingString:@"/name"]);
        if (!name) continue;
        NSString *input = [dir stringByAppendingString:@"/temp1_input"];
        if ([name isEqualToString:@"k10temp"] || [name isEqualToString:@"zenpower"]) {
            [self addTemp:@"cpu" path:input];
        } else if ([name isEqualToString:@"coretemp"]) {
            [self addTemp:@"cpu" path:input];
            if (!_ctScanned) [self scanCoreTemps:hw];
        } else if ([name isEqualToString:@"nvme"]) {
            NSString *dev = link_base([dir stringByAppendingString:@"/device"]) ?: @"";
            NSString *key = [dev hasPrefix:@"nvme"] ? dev : [NSString stringWithFormat:@"nvme%zu", nvmeN];
            nvmeN++;
            [self addTemp:key path:input];
        } else if ([name isEqualToString:@"drivetemp"]) {
            NSArray<NSString *> *bl = VTDirNames([dir stringByAppendingString:@"/device/block"]);
            if (bl.count > 0) [self addTemp:bl[0] path:input];
        }
    }
}

- (void)scanZram {
    if (_nzram > 0) return;
    NSArray<NSString *> *names = VTDirNames(@"/sys/block");
    if (!names) return;
    for (NSString *name in names) {
        if (![name hasPrefix:@"zram"] || _nzram == VT_ARRAY_LEN(_zram)) continue;
        int fd = vt_open_ro([NSString stringWithFormat:@"/sys/block/%@/mm_stat", name]);
        if (fd < 0) continue;
        _zram[_nzram++] = fd;
    }
    if (_nzram > 0) {
        _id.zorig = [_reg add:@"zram.orig" scale:1];
        _id.zmem = [_reg add:@"zram.mem" scale:1];
    }
}

- (void)rescan {
    @autoreleasepool {
        [self scanDisks];
        [self scanNets];
        [self scanTemps];
        _ctScanned = YES; // coretemp inputs are fixed; map them once
        [self scanZram];
        [_amd scan:_reg];
        [self scanSensors];
    }
}

// Board temperatures and chassis fans become series (t.board, fan.N); a
// battery gives batt.w. The rest of hwmon is read only for the panel.
- (void)scanSensors {
    hwmon_scan(&_hw);
    _hw.scan_ns = VTMonoNs();
    _nfans = 0;
    for (size_t i = 0; i < _hw.n; i++) {
        const sitem_t *it = &_hw.items[i];
        if (it->board && !_hasBoardId) {
            _boardId = [_reg add:@"t.board" scale:1];
            _hasBoardId = YES;
        }
        if (it->kind == SK_FAN && !strcmp(it->group, "fans") && _nfans < VT_ARRAY_LEN(_fanIds)) {
            _fanIds[_nfans] = [_reg scale:1 format:@"fan.%zu", _nfans];
            _fanItems[_nfans] = (uint16_t)i;
            _nfans++;
        }
    }
    battery_t b;
    if (!_hasBattId && sensors_linux_battery(&b)) {
        _battId = [_reg add:@"batt.w" scale:10];
        _hasBattId = YES;
    }
}

- (instancetype)initWithRegistry:(VTRegistry *)reg {
    if (!(self = [super init])) return nil;
    _reg = reg;
    _coresPrev = calloc(MAX_CORES, sizeof(VTCpuTicks));
    _coresCur = calloc(MAX_CORES, sizeof(VTCpuTicks));
    if (!_coresPrev || !_coresCur) return nil;
    _disks = [NSMutableArray array];
    _nets = [NSMutableArray array];
    _temps = [NSMutableArray array];
    _amd = [VTAmdGpus new];
    for (size_t i = 0; i < MAX_CORES; i++) {
        _freqFds[i] = -1;
        _ctOfCpu[i] = -1;
    }
    for (size_t i = 0; i < MAX_CORETEMPS; i++) _ctFds[i] = -1;
    for (size_t i = 0; i < VT_ARRAY_LEN(_zram); i++) _zram[i] = -1;
    _fdCpuinfo = -1;
    hwmon_init(&_hw);
    _fdStat = vt_open_ro(@"/proc/stat");
    _fdLoad = vt_open_ro(@"/proc/loadavg");
    _fdMem = vt_open_ro(@"/proc/meminfo");
    _fdVm = vt_open_ro(@"/proc/vmstat");
    _fdDisk = vt_open_ro(@"/proc/diskstats");
    _fdNet = vt_open_ro(@"/proc/net/dev");
    _fdPsi[0] = vt_open_ro(@"/proc/pressure/cpu");
    _fdPsi[1] = vt_open_ro(@"/proc/pressure/memory");
    _fdPsi[2] = vt_open_ro(@"/proc/pressure/io");
    _fdArc = vt_open_ro(@"/proc/spl/kstat/zfs/arcstats");
    [self registerFixed];
    [self readCpuName];
    [self openFreq];
    _nvml = [VTNvml open];
    if (_nvml) {
        VTNvmlStats st;
        [_nvml read:0 slow:YES into:&st];
        _nvPaged = [VTNvml pageOutInitMemory];
        static NSString *const names[12] = {@"u",  @"mu", @"mem", @"memt", @"pw",  @"pl",
                                            @"t",  @"sm", @"mclk", @"thr", @"fan", @"ps"};
        static const uint32_t scales[12] = {1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1};
        for (NSUInteger i = 0; i < _nvml.count; i++)
            for (int k = 0; k < 12; k++) _nvIds[i][k] = [reg scale:scales[k] format:@"g%lu.%@", (unsigned long)i, names[k]];
    }
    _rapl = [VTRapl new];
    if (_rapl.mode != VTRaplNone) {
        _id.pkg = [reg add:@"p.pkg" scale:10];
        _id.core = [reg add:@"p.core" scale:10];
    }
    _fs = [VTFs new];
    [self rescan];
    _lastScan = VTMonoNs();
    return self;
}

- (void)dealloc {
    [_rapl close];
    hwmon_free(&_hw);
    int fds[] = {_fdStat, _fdLoad, _fdMem, _fdVm, _fdDisk, _fdNet, _fdPsi[0], _fdPsi[1], _fdPsi[2], _fdArc, _fdCpuinfo};
    for (size_t i = 0; i < VT_ARRAY_LEN(fds); i++)
        if (fds[i] >= 0) close(fds[i]);
    for (size_t i = 0; i < _nfreq; i++) close(_freqFds[i]);
    for (size_t i = 0; i < _nct; i++) close(_ctFds[i]);
    for (size_t i = 0; i < _nzram; i++) close(_zram[i]);
    vt_readbuf_free(&_buf);
    free(_coresPrev);
    free(_coresCur);
}

// ------------------------------------------------------------ sampling

- (void)mark:(int)slot since:(uint64_t *)t0 {
    if (!_profile) return;
    uint64_t t = VTMonoNs();
    _profNs[slot] += t - *t0;
    *t0 = t;
}

- (void)scanProcs:(VTSample *)s {
    @autoreleasepool {
        NSArray<NSString *> *names = VTDirNames(@"/proc");
        if (!names) return;
        int64_t total = 0, ag[3] = {0, 0, 0};
        for (NSString *name in names) {
            unichar c0 = name.length ? [name characterAtIndex:0] : 0;
            if (c0 < '0' || c0 > '9') continue;
            total++;
            char p[64], cb[32];
            snprintf(p, sizeof p, "/proc/%s/comm", name.UTF8String);
            int fd = open(p, O_RDONLY | O_CLOEXEC);
            if (fd < 0) continue;
            long n = vt_pread_small(fd, cb, sizeof cb);
            close(fd);
            if (n < 0) continue;
            // trimmed as Zig's readSmall does
            size_t s0 = 0, e = (size_t)n;
            while (s0 < e && strchr(" \t\r\n", cb[s0])) s0++;
            while (e > s0 && strchr(" \t\r\n", cb[e - 1])) e--;
            int k = vt_agent_kind(cb + s0, e - s0);
            if (k >= 0) ag[k]++;
        }
        [s set:_id.procs value:total];
        for (int k = 0; k < 3; k++) [s set:_id.ag[k] value:ag[k]];
    }
}

- (void)sampleCpu:(VTSample *)s dt:(double)dt {
    size_t len;
    const char *text = vt_read_fd(&_buf, _fdStat, &len);
    if (text) {
        VTProcStat st;
        vt_parse_stat(text, len, _coresCur, MAX_CORES, &st);
        if (st.ncores != _ncores)
            for (size_t i = _ncores; i < st.ncores; i++) _coreIds[i] = [_reg scale:1 format:@"c.%zu", i];
        VTCpuSplit sp;
        if (_hasTotalPrev && vt_cpu_split(_totalPrev, st.total, &sp)) {
            [s set:_id.cpu scale:10 real:sp.busy];
            [s set:_id.usr scale:1 real:sp.usr];
            [s set:_id.sys scale:1 real:sp.sys];
            [s set:_id.iow scale:1 real:sp.iow];
            [s set:_id.nice scale:1 real:sp.nice];
            double busyTicks = 0;
            for (int k = 0; k < 8; k++)
                if (k != 3 && k != 4) busyTicks += (double)subs(st.total[k], _totalPrev[k]);
            _shared.busyUs = busyTicks * (1e6 / USER_HZ);
        }
        if (st.ncores == _ncores)
            for (size_t i = 0; i < st.ncores; i++)
                if (vt_cpu_split(_coresPrev[i], _coresCur[i], &sp)) [s set:_coreIds[i] scale:1 real:sp.busy];
        memcpy(_totalPrev, st.total, sizeof st.total);
        _hasTotalPrev = YES;
        _ncores = st.ncores;
        VTCpuTicks *tmp = _coresPrev;
        _coresPrev = _coresCur;
        _coresCur = tmp;
        [s set:_id.run value:u2i(st.procsRunning)];
        [s set:_id.blk value:u2i(st.procsBlocked)];
        if (_hasForksPrev && dt > 0) [s set:_id.forks scale:1 real:vt_sig((double)subs(st.forks, _forksPrev) / dt, 2)];
        _forksPrev = st.forks;
        _hasForksPrev = YES;
    }
    double l[3];
    if ((text = vt_read_fd(&_buf, _fdLoad, &len)) && vt_parse_load(text, len, l)) {
        [s set:_id.load1 scale:100 real:l[0]];
        [s set:_id.load5 scale:100 real:l[1]];
        [s set:_id.load15 scale:100 real:l[2]];
    }
}

- (void)samplePsi:(VTSample *)s dt:(double)dt {
    // % of the interval stalled (exact, from the total= counters)
    for (int k = 0; k < 3; k++) {
        size_t len;
        const char *text = vt_read_fd(&_buf, _fdPsi[k], &len);
        if (!text) continue;
        VTPressure p;
        vt_parse_pressure(text, len, &p);
        BOOL has[2] = {p.hasSome, p.hasFull};
        uint64_t cur[2] = {p.someUs, p.fullUs};
        for (int j = 0; j < 2; j++) {
            if (has[j] && _psiHas[k][j] && dt > 0) {
                double v = (double)subs(cur[j], _psiPrev[k][j]) / (dt * 1e4);
                [s set:_id.psi[k * 2 + j] scale:1 real:v < 100 ? v : 100];
            }
            _psiHas[k][j] = has[j];
            _psiPrev[k][j] = cur[j];
        }
    }
}

- (void)sampleMem:(VTSample *)s dt:(double)dt {
    size_t len;
    const char *text;
    BOOL hasMem = NO;
    VTMemInfo m;
    if ((text = vt_read_fd(&_buf, _fdMem, &len))) {
        vt_parse_meminfo(text, len, &m);
        hasMem = YES;
        [s set:_id.mtotal value:kib_to_mib(m.total)];
        [s set:_id.mavail value:kib_to_mib(m.available)];
        [s set:_id.mused value:kib_to_mib(subs(m.total, m.available))];
        uint64_t cache = m.buffers + m.cached;
        cache = cache < m.buffers ? UINT64_MAX : cache;
        cache = cache + m.sreclaimable < cache ? UINT64_MAX : cache + m.sreclaimable;
        [s set:_id.mcache value:kib_to_mib(cache)];
        [s set:_id.swtotal value:kib_to_mib(m.swapTotal)];
        [s set:_id.swused value:kib_to_mib(subs(m.swapTotal, m.swapFree))];
        [s set:_id.mfree value:kib_to_mib(m.free)];
        [s set:_id.mwired value:kib_to_mib(vt_meminfo_wired(&m))];
    }
    if ((text = vt_read_fd(&_buf, _fdVm, &len))) {
        VTVmStat v;
        vt_parse_vmstat(text, len, &v);
        if (_hasVmPrev && dt > 0) {
            [s set:_id.swin scale:1 real:vt_sig((double)subs(v.pswpin, _vmPrev.pswpin) / dt, 2)];
            [s set:_id.swout scale:1 real:vt_sig((double)subs(v.pswpout, _vmPrev.pswpout) / dt, 2)];
            [s set:_id.majflt scale:1 real:vt_sig((double)subs(v.pgmajfault, _vmPrev.pgmajfault) / dt, 2)];
        }
        _vmPrev = v;
        _hasVmPrev = YES;
    }
    uint64_t zramKb = 0;
    if (_nzram > 0) {
        uint64_t orig = 0, used = 0;
        for (size_t i = 0; i < _nzram; i++) {
            char b[256];
            long n = vt_pread_small(_zram[i], b, sizeof b);
            uint64_t mm[3];
            if (n < 0 || !vt_parse_mm_stat(b, (size_t)n, mm)) continue;
            orig = orig + mm[0] < orig ? UINT64_MAX : orig + mm[0];
            used = used + mm[2] < used ? UINT64_MAX : used + mm[2];
        }
        [s set:_id.zorig value:u2i(orig >> 20)];
        [s set:_id.zmem value:u2i(used >> 20)];
        zramKb = used >> 10;
    }
    // app = used - wired - compressed (zram), as macOS splits it
    if (hasMem) [s set:_id.mapp value:kib_to_mib(subs(subs(subs(m.total, m.available), vt_meminfo_wired(&m)), zramKb))];
    if (_fdArc >= 0 && (text = vt_read_fd(&_buf, _fdArc, &len))) {
        VTArc a;
        vt_parse_arcstats(text, len, &a);
        [s set:_id.arc value:u2i(a.size >> 20)];
        if (_hasArcPrev) {
            uint64_t h = subs(a.hits, _arcPrev.hits), mi = subs(a.misses, _arcPrev.misses);
            if (h > 0 || mi > 0) [s set:_id.archit scale:1 real:100 * (double)h / ((double)h + (double)mi)];
        }
        _arcPrev = a;
        _hasArcPrev = YES;
    }
}

- (void)sampleDiskNet:(VTSample *)s dt:(double)dt {
    size_t len;
    const char *text;
    if ((text = vt_read_fd(&_buf, _fdDisk, &len))) {
        VTLines it = vt_lines(text, len);
        VTDiskLine d;
        while (vt_diskstats_next(&it, &d)) {
            VTLinuxDisk *ds = [self findDisk:d.name];
            if (!ds || !ds->seen) continue;
            uint64_t cur[3] = {d.rdSectors, d.wrSectors, d.ioMs};
            if (ds->hasPrev && dt > 0) {
                [s set:ds->r scale:1 real:vt_sig((double)subs(cur[0], ds->prev[0]) * 0.5 / dt, 2)];
                [s set:ds->w scale:1 real:vt_sig((double)subs(cur[1], ds->prev[1]) * 0.5 / dt, 2)];
                double u = (double)subs(cur[2], ds->prev[2]) / 10 / dt;
                [s set:ds->u scale:1 real:u < 100 ? u : 100];
            }
            memcpy(ds->prev, cur, sizeof cur);
            ds->hasPrev = YES;
        }
    }
    if ((text = vt_read_fd(&_buf, _fdNet, &len))) {
        VTLines it = vt_lines(text, len);
        VTNetLine n;
        while (vt_netdev_next(&it, &n)) {
            VTLinuxNet *ns = [self findNet:n.name];
            if (!ns || !ns->seen) continue;
            if (ns->hasPrev && dt > 0 && n.rx >= ns->prev[0] && n.tx >= ns->prev[1]) {
                [s set:ns->rx scale:1 real:vt_sig((double)(n.rx - ns->prev[0]) / 1024 / dt, 2)];
                [s set:ns->tx scale:1 real:vt_sig((double)(n.tx - ns->prev[1]) / 1024 / dt, 2)];
            }
            ns->prev[0] = n.rx;
            ns->prev[1] = n.tx;
            ns->hasPrev = YES;
            [s set:ns->rxt value:u2i(n.rx >> 20)];
            [s set:ns->txt value:u2i(n.tx >> 20)];
        }
    }
}

- (void)sampleNvidia:(VTSample *)s slow:(BOOL)slowTick {
    if (!_nvml) return;
    for (NSUInteger i = 0; i < _nvml.count; i++) {
        VTNvmlStats g;
        [_nvml read:i slow:slowTick into:&g];
        const uint32_t *ids = _nvIds[i];
        // hold the slow fields between refreshes
        if (slowTick) {
            _nvSlowHas[i][0] = g.hasLimit;
            _nvSlowLimit[i] = g.limitW;
            _nvSlowHas[i][1] = g.hasFan;
            _nvSlowFan[i] = g.fan;
            _nvSlowHas[i][2] = g.hasPstate;
            _nvSlowPstate[i] = g.pstate;
        } else {
            g.hasLimit = _nvSlowHas[i][0];
            g.limitW = _nvSlowLimit[i];
            if (_nvSlowHas[i][1]) {
                g.hasFan = YES;
                g.fan = _nvSlowFan[i];
            }
            if (_nvSlowHas[i][2]) {
                g.hasPstate = YES;
                g.pstate = _nvSlowPstate[i];
            }
        }
        if (g.hasUtil) {
            [s set:ids[0] value:g.util];
            [s set:ids[1] value:g.memUtil];
        }
        if (g.hasMem) {
            [s set:ids[2] value:u2i(g.memUsed >> 20)];
            [s set:ids[3] value:u2i(g.memTotal >> 20)];
        }
        if (g.hasPower) [s set:ids[4] scale:10 real:g.powerW];
        _shared.hasGpu[i] = g.hasPower;
        _shared.gpuW[i] = g.powerW;
        if (g.hasLimit) [s set:ids[5] scale:1 real:g.limitW];
        if (g.hasTemp) [s set:ids[6] value:g.temp];
        if (g.hasSm) [s set:ids[7] value:g.smMHz];
        if (g.hasMemClk) [s set:ids[8] value:g.memMHz];
        if (g.hasReasons) [s set:ids[9] value:(int64_t)(g.reasons & 0x7fffffff)];
        if (g.hasFan) [s set:ids[10] value:g.fan];
        if (g.hasPstate) [s set:ids[11] value:g.pstate];
    }
}

- (int)sample:(VTSample *)s {
    uint64_t nowNs = VTMonoNs(), pt = nowNs;
    if (nowNs - _lastScan >= RESCAN_NS) {
        [self rescan];
        _lastScan = nowNs;
    }
    BOOL havePrev = _prevNs != 0;
    double dt = havePrev ? (double)(nowNs - _prevNs) / 1e9 : 0;
    _shared.dtS = dt;
    _shared.busyUs = 0; // as Zig main: a failed /proc/stat read counts no busy time

    [self sampleCpu:s dt:dt];
    [self mark:P_STAT since:&pt];
    [self samplePsi:s dt:dt];
    [self mark:P_PSI since:&pt];
    [self sampleMem:s dt:dt];
    [self mark:P_MEM since:&pt];
    [self sampleDiskNet:s dt:dt];
    [self mark:P_DISKNET since:&pt];

    // temperatures (millidegrees). Only the CPU sensor every sample: NVMe and
    // drive sensors issue device commands (milliseconds of blocking), so they
    // refresh every 10 s.
    BOOL slowTick = nowNs - _lastSlowDev >= 10 * NS_PER_S;
    for (VTLinuxTemp *t in _temps) {
        if (slowTick || !t->hasLast || t->isCpu) {
            int64_t v;
            if (vt_read_i64_fd(t->fd, &v)) {
                t->last = milli_to_unit(v);
                t->hasLast = YES;
            }
        }
        if (t->hasLast) [s set:t->sid value:t->last];
    }
    if (nowNs - _lastMedium >= MEDIUM_NS) {
        _lastMedium = nowNs;
        for (size_t k = 0; k < _nct; k++) {
            int64_t v;
            _ctHas[k] = vt_read_i64_fd(_ctFds[k], &v);
            _ctLast[k] = _ctHas[k] ? milli_to_unit(v) : 0;
        }
        if (_nfreq > 0 || _fdCpuinfo >= 0) _hasMhz = [self readMhz:&_mhzLast];
    }
    if (_nct > 0) {
        size_t lim = _ncores < MAX_CORES ? _ncores : MAX_CORES;
        for (size_t cpu = 0; cpu < lim; cpu++) {
            int slot = _ctOfCpu[cpu];
            if (slot >= 0 && _ctHas[slot]) [s set:_ctIds[cpu] value:_ctLast[slot]];
        }
    }
    if (_hasMhz) [s set:_id.mhz scale:1 real:_mhzLast];
    if (slowTick) hwmon_refresh_stored(&_hw);
    double bv;
    if (_hasBoardId && hwmon_board_max(&_hw, &bv)) [s set:_boardId value:(int64_t)round(bv)];
    for (size_t k = 0; k < _nfans; k++) {
        const sitem_t *it = &_hw.items[_fanItems[k]];
        if (it->has_value) [s set:_fanIds[k] value:(int64_t)round(it->value)];
    }
    battery_t batt;
    if (_hasBattId && sensors_linux_battery(&batt) && batt.has_watts) [s set:_battId scale:10 real:batt.watts];
    [self mark:P_TEMPS since:&pt];

    if (_rapl.mode != VTRaplNone) {
        double w[2];
        BOOL has[2];
        [_rapl watts:nowNs out:w has:has];
        if (has[0]) [s set:_id.pkg scale:10 real:w[0]];
        if (has[1]) [s set:_id.core scale:10 real:w[1]];
        _shared.hasPkg = has[0];
        _shared.pkgW = w[0];
    } else {
        _shared.hasPkg = NO;
    }
    [self mark:P_RAPL since:&pt];
    [self sampleNvidia:s slow:slowTick];
    [self mark:P_NVML since:&pt];
    [_amd sample:s];
    [self mark:P_AMD since:&pt];

    if (slowTick) _lastSlowDev = nowNs;
    [_fs sampleInto:s registry:_reg now:nowNs];
    // sparse: process and agent counts
    if (nowNs - _lastSlow >= SLOW_NS) {
        _lastSlow = nowNs;
        [self scanProcs:s];
    }
    [self mark:P_PROCS since:&pt];
    _prevNs = nowNs;
    return 0;
}

static NSString *_Nullable ipv4_of(NSString *name) {
    struct ifaddrs *head;
    if (getifaddrs(&head) != 0) return nil;
    NSString *out = nil;
    const char *cname = name.UTF8String;
    for (struct ifaddrs *it = head; it; it = it->ifa_next) {
        if (strcmp(it->ifa_name, cname) != 0 || !it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
        const uint8_t *a = (const uint8_t *)&((struct sockaddr_in *)(void *)it->ifa_addr)->sin_addr;
        out = [NSString stringWithFormat:@"%u.%u.%u.%u", a[0], a[1], a[2], a[3]];
        break;
    }
    freeifaddrs(head);
    return out;
}

// Host description for clients (key=value lines; see docs/PROTOCOL.md).
- (void)appendInfo:(NSMutableString *)out {
    [out appendString:@"os=linux\n"];
    [_fs appendInfo:out];
    [out appendFormat:@"cpu=%@\ncores=%zu\n", _cpuName, _ncores];
    if (_hasBoot) [out appendFormat:@"boot=%lld\n", (long long)_bootTime];
    for (NSUInteger i = 0; i < _nvml.count; i++) [out appendFormat:@"gpu.g%lu=%@\n", (unsigned long)i, [_nvml nameAt:i]];
    [_amd appendInfo:out];
    for (VTLinuxNet *n in _nets) {
        [out appendFormat:@"if.%@=%@\n", n->name, n->kind];
        NSString *a = ipv4_of(n->name);
        if (a) [out appendFormat:@"addr.%@=%@\n", n->name, a];
    }
    if (_rapl.problem.length && _rapl.mode == VTRaplNone) [out appendFormat:@"note.rapl=%@\n", _rapl.problem];
    if (_rapl.mode == VTRaplHelper) [out appendString:_rapl.legacy ? @"rapl=helper-legacy\n" : @"rapl=helper\n"];
    if (_rapl.mode == VTRaplDirect) [out appendString:@"rapl=direct\n"];
    for (size_t k = 0; k < _nfans; k++) {
        const sitem_t *it = &_hw.items[_fanItems[k]];
        [out appendFormat:@"fan.%zu=%s\n", k, it->label];
        if (it->has_max) [out appendFormat:@"fan.%zu.max=%@\n", k, VTZig(it->max, 0)];
    }
    [out appendString:@"sensors=1\n"];
    if (_nvPaged > 0) [out appendFormat:@"nvml_paged_kib=%zu\n", _nvPaged / 1024];
}

// A sample value in real units.
static BOOL sval(VTRegistry *reg, VTSample *s, uint32_t id, double *out) {
    if (id >= reg.count) return NO;
    int64_t v = [s get:id];
    if (v == VT_MISSING) return NO;
    *out = (double)v / (double)reg[id].scale;
    return YES;
}

static void row_id(buf_t *out, VTRegistry *reg, VTSample *s, const char *g, const char *label, const char *unit, uint32_t id,
                   BOOL hasMaxId, uint32_t maxId, BOOL hasMax, double max) {
    double v = 0, m = max;
    BOOL hv = sval(reg, s, id, &v);
    if (hasMaxId) hasMax = sval(reg, s, maxId, &m);
    sensors_write_row(out, g, label, unit, hv, v, hasMax, m);
}

- (void)appendSensors:(NSMutableData *)outData sample:(VTSample *)s {
    buf_t out = {0};
    hwmon_refresh_all(&_hw, VTMonoNs());
    hwmon_write(&_hw, &out);
    if (_rapl.mode != VTRaplNone) {
        row_id(&out, _reg, s, "cpu", "CPU package", "W", _id.pkg, NO, 0, NO, 0);
        row_id(&out, _reg, s, "cpu", "CPU cores", "W", _id.core, NO, 0, NO, 0);
    }
    for (NSUInteger i = 0; i < _nvml.count; i++) {
        const uint32_t *ids = _nvIds[i];
        const char *name = [_nvml nameAt:i].UTF8String;
        char lb[200];
        // Zig formats into 96 bytes: a longer name gets the generic label
        snprintf(lb, sizeof lb, "%s temperature", name);
        row_id(&out, _reg, s, "gpu", strlen(lb) <= 96 ? lb : "GPU temperature", "C", ids[6], NO, 0, NO, 0);
        snprintf(lb, sizeof lb, "%s fan", name);
        row_id(&out, _reg, s, "gpu", strlen(lb) <= 96 ? lb : "GPU fan", "%", ids[10], NO, 0, YES, 100);
        snprintf(lb, sizeof lb, "%s power", name);
        row_id(&out, _reg, s, "gpu", strlen(lb) <= 96 ? lb : "GPU power", "W", ids[4], YES, ids[5], NO, 0);
    }
    for (NSUInteger i = 0; i < _amd.count; i++) {
        uint32_t ids[4];
        if (![_amd apuPowerIds:i ids:ids]) continue;
        row_id(&out, _reg, s, "power", "APU package", "W", ids[0], NO, 0, NO, 0);
        row_id(&out, _reg, s, "power", "APU CPU", "W", ids[1], NO, 0, NO, 0);
        row_id(&out, _reg, s, "power", "APU SoC", "W", ids[2], NO, 0, NO, 0);
        row_id(&out, _reg, s, "power", "APU GFX", "W", ids[3], NO, 0, NO, 0);
    }
    battery_t b;
    if (sensors_linux_battery(&b)) battery_write(&b, &out);
    if (out.len) [outData appendBytes:out.p length:out.len];
    buf_free(&out);
}

- (void)profile:(BOOL)enable samples:(size_t)n {
    if (enable) {
        _profile = YES;
        memset(_profNs, 0, sizeof _profNs);
        return;
    }
    _profile = NO;
    if (!n) return;
    for (int i = 0; i < P_COUNT; i++)
        VTOutF(@"  %-9s %llu us\n", profNames[i], (unsigned long long)(_profNs[i] / n / 1000));
}

@end

id<VTCollector> VTCollectorCreate(VTRegistry *reg) { return [[VTLinuxCollector alloc] initWithRegistry:reg]; }

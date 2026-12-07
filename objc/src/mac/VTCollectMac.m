// macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses; a port of
// collect_macos.zig / darwin.zig by way of the C port.
//
// - CPU: host_processor_info ticks per core; E/P cluster averages.
// - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//   compressed), vm.swapusage, swap in/out and page-in rates.
// - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
// - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
// - Power and GPU: IOReport "Energy Model" and "GPU Stats" residency (as
//   macmon does), SMC PSTR/PDBR, battery PowerTelemetryData fallback.
// - Temperatures: IOHIDEventSystem sensors every 10 s.
// - Thermal pressure via notify(3); battery percent and AC state.
//
// CoreFoundation objects are handed to ARC with CFBridgingRelease as soon as
// they are created (the Zig version leaks the IOReport subscription, its
// channel dictionaries and the HID client); dictionary keys are constant
// NSStrings bridged to CFStringRef.
#import "VTCollectMac.h"

#import "VTFs.h"
#import "VTMacSMC.h"
#import "VTSensors.h"

#include <IOKit/IOKitLib.h>
#include <arpa/inet.h>
#include <dlfcn.h>
#include <ifaddrs.h>
#include <libproc.h>
#include <mach/mach.h>
#include <math.h>
#include <net/if.h>
#include <net/route.h>
#include <netinet/in.h>
#include <notify.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/sysctl.h>
#include <time.h>

#define MAX_CORES 64
#define MAX_NETS 8
#define MAX_DISKS 4
#define MAX_TEMPS 16
#define NPROF 10
static const uint64_t IOR_EVERY_NS = 3900ULL * 1000000ULL;
static const uint64_t NS_PER_S = 1000000000ULL;

#define CFKEY(s) ((__bridge CFStringRef)(s))

// ------------------------------------------------------------ private APIs (dlsym)

typedef struct {
    CFDictionaryRef (*copyChannelsInGroup)(CFStringRef, CFStringRef, uint64_t, uint64_t, uint64_t);
    void (*mergeChannels)(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
    CFTypeRef (*createSubscription)(void *, CFMutableDictionaryRef, CFMutableDictionaryRef *, uint64_t, CFTypeRef);
    CFDictionaryRef (*createSamples)(CFTypeRef, CFMutableDictionaryRef, CFTypeRef);
    CFDictionaryRef (*createSamplesDelta)(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
    CFStringRef (*channelGetGroup)(CFDictionaryRef);
    CFStringRef (*channelGetSubGroup)(CFDictionaryRef);
    CFStringRef (*channelGetChannelName)(CFDictionaryRef);
    CFStringRef (*channelGetUnitLabel)(CFDictionaryRef);
    int64_t (*simpleGetIntegerValue)(CFDictionaryRef, int32_t);
    int32_t (*stateGetCount)(CFDictionaryRef);
    CFStringRef (*stateGetNameForIndex)(CFDictionaryRef, int32_t);
    int64_t (*stateGetResidency)(CFDictionaryRef, int32_t);
} VTIOReportAPI;

typedef struct {
    CFTypeRef (*clientCreate)(CFAllocatorRef);
    int (*setMatching)(CFTypeRef, CFDictionaryRef);
    CFArrayRef (*copyServices)(CFTypeRef);
    CFTypeRef (*serviceCopyProperty)(CFTypeRef, CFStringRef);
    CFTypeRef (*serviceCopyEvent)(CFTypeRef, int64_t, int32_t, int64_t);
    double (*eventGetFloatValue)(CFTypeRef, int32_t);
} VTHIDAPI;

typedef struct {
    CFArrayRef (*copyAll)(void);
    CFStringRef (*getBSDName)(CFTypeRef);
    CFStringRef (*getType)(CFTypeRef);
} VTSCAPI;

// dlsym returns void *; POSIX guarantees the conversion to a function pointer.
static BOOL load_syms(void *h, void **slots, const char *const *names, size_t n) {
    if (!h) return NO;
    for (size_t i = 0; i < n; i++) {
        void *p = dlsym(h, names[i]);
        if (!p) return NO;
        memcpy(&slots[i], &p, sizeof p);
    }
    return YES;
}

static BOOL ioreport_load(VTIOReportAPI *r) {
    static const char *const names[] = {
        "IOReportCopyChannelsInGroup", "IOReportMergeChannels", "IOReportCreateSubscription", "IOReportCreateSamples",
        "IOReportCreateSamplesDelta", "IOReportChannelGetGroup", "IOReportChannelGetSubGroup",
        "IOReportChannelGetChannelName", "IOReportChannelGetUnitLabel", "IOReportSimpleGetIntegerValue",
        "IOReportStateGetCount", "IOReportStateGetNameForIndex", "IOReportStateGetResidency"};
    _Static_assert(sizeof(VTIOReportAPI) == sizeof(void *) * VT_ARRAY_LEN(names), "VTIOReportAPI layout");
    return load_syms(dlopen("/usr/lib/libIOReport.dylib", RTLD_LAZY), (void **)r, names, VT_ARRAY_LEN(names));
}

static BOOL hid_load(VTHIDAPI *h) {
    static const char *const names[] = {"IOHIDEventSystemClientCreate", "IOHIDEventSystemClientSetMatching",
                                        "IOHIDEventSystemClientCopyServices", "IOHIDServiceClientCopyProperty",
                                        "IOHIDServiceClientCopyEvent", "IOHIDEventGetFloatValue"};
    _Static_assert(sizeof(VTHIDAPI) == sizeof(void *) * VT_ARRAY_LEN(names), "VTHIDAPI layout");
    return load_syms(dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", RTLD_LAZY), (void **)h, names,
                     VT_ARRAY_LEN(names));
}

static BOOL sc_load(VTSCAPI *s) {
    static const char *const names[] = {"SCNetworkInterfaceCopyAll", "SCNetworkInterfaceGetBSDName",
                                        "SCNetworkInterfaceGetInterfaceType"};
    _Static_assert(sizeof(VTSCAPI) == sizeof(void *) * VT_ARRAY_LEN(names), "VTSCAPI layout");
    static void *h;
    if (!h) h = dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", RTLD_LAZY);
    return load_syms(h, (void **)s, names, VT_ARRAY_LEN(names));
}

#define MAX_FANS 4

// An SMC key in the sensors panel (enumerated on the first request).
typedef struct {
    uint32_t key;
    VTSMCKeyInfo info;
    const char *group, *what;
    BOOL hasValue, rail;
    double value;
} VTSMCEntry;

// A reading worth listing: absent temperature sensors read 0 or a few
// degrees, rails at 0 are off or unused, and round values of 100 W or more,
// huge voltages or currents are limits or flags, not measurements.
static BOOL smc_plausible(char kind, double v) {
    switch (kind) {
    case 'T': return v > 10 && v < 150;
    case 'P': return v != 0 && fabs(v) < 400 && !(fabs(v) >= 100 && v == round(v));
    case 'V': return v != 0 && fabs(v) <= 60;
    default: return v != 0 && fabs(v) <= 40;
    }
}

// ------------------------------------------------------------ CF helpers

static NSString *_Nullable as_string(id _Nullable v) { return [v isKindOfClass:NSString.class] ? v : nil; }

// CFNumber or CFBoolean -> int64 (NSNumber covers both).
static BOOL as_i64(id _Nullable v, int64_t *out) {
    if (![v isKindOfClass:NSNumber.class]) return NO;
    *out = [(NSNumber *)v longLongValue];
    return YES;
}

// Copy-rule IOKit property, owned by ARC.
static id _Nullable reg_prop(io_object_t o, NSString *key) {
    return CFBridgingRelease(IORegistryEntryCreateCFProperty(o, CFKEY(key), kCFAllocatorDefault, 0));
}

// ------------------------------------------------------------ small pure helpers

static uint64_t cpu_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
    return (uint64_t)ts.tv_sec * NS_PER_S + (uint64_t)ts.tv_nsec;
}

static uint64_t sat_sub(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }

double VTMacSig(double v, int digits) {
    if (!(v > 0)) return 0;
    double mag = floor(log10(v)) + 1;
    double p = pow(10, mag - digits);
    if (p <= 1) return round(v);
    return round(v / p) * p;
}

static BOOL bytes_eq(const char *p, size_t n, const char *lit) { return strlen(lit) == n && memcmp(p, lit, n) == 0; }

int VTMacAgentKind(const char *comm, size_t n) {
    if (bytes_eq(comm, n, "claude")) return 0;
    // Claude Code's native binary is named after its version (e.g. 2.1.3)
    int dots = 0;
    BOOL ok = n > 0;
    for (size_t i = 0; i < n; i++) {
        if (comm[i] == '.') dots++;
        else if (comm[i] < '0' || comm[i] > '9') ok = NO;
    }
    if (ok && dots == 2) return 0;
    if (bytes_eq(comm, n, "codex")) return 1;
    if (bytes_eq(comm, n, "node") || (n >= 5 && memcmp(comm, "node-", 5) == 0)) return 2;
    return -1;
}

VTMacTemp VTMacClassifyTemp(NSString *name) {
    if ([name hasPrefix:@"PMU tdie"] || [name containsString:@"ACC MTR Temp"]) return VTMacTempCPU;
    if ([name hasPrefix:@"GPU MTR Temp"]) return VTMacTempGPU;
    if ([name hasPrefix:@"PMU TP"] && name.length > 6 && [name hasSuffix:@"g"]) return VTMacTempGPU;
    if ([name hasPrefix:@"NAND"]) return VTMacTempSSD;
    if ([name isEqualToString:@"gas gauge battery"]) return VTMacTempBattery;
    return VTMacTempNone;
}

double VTMacEnergyJ(double v, NSString *unit) {
    if ([unit isEqualToString:@"uJ"]) return v / 1e6;
    if ([unit isEqualToString:@"nJ"]) return v / 1e9;
    return v / 1e3; // "mJ" and anything unknown
}

BOOL VTMacWantChannel(NSString *name) {
    if ([name containsString:@"DTL"]) return NO;
    return [name isEqualToString:@"CPU Energy"] || [name isEqualToString:@"GPU Energy"] || [name isEqualToString:@"GPUPH"] ||
           [name hasPrefix:@"ANE"] || [name hasPrefix:@"DRAM"] || [name isEqualToString:@"GPU0"];
}

// RTM_IFINFO2 messages: struct if_msghdr2 with struct if_data64 at offset 32
// (ibytes at +64, obytes at +72).
BOOL VTMacRtNext(const uint8_t *buf, size_t len, size_t *pos, VTMacRtEntry *e) {
    while (*pos <= len && len - *pos >= 4) {
        const uint8_t *msg = buf + *pos;
        size_t mlen = vt_le16(msg);
        if (mlen < 4 || mlen > len - *pos) return NO;
        *pos += mlen;
        if (msg[3] != RTM_IFINFO2 || mlen < 32 + 80) continue;
        e->flags = vt_le32(msg + 8);
        e->index = vt_le16(msg + 12);
        e->ibytes = vt_le64(msg + 32 + 64);
        e->obytes = vt_le64(msg + 32 + 72);
        return YES;
    }
    return NO;
}

static BOOL sysctl_u64(const char *name, uint64_t *out) {
    uint64_t v = 0;
    size_t len = sizeof v;
    if (sysctlbyname(name, &v, &len, NULL, 0) != 0) return NO;
    *out = len == 4 ? (uint32_t)v : v; // little-endian: a 4-byte value is the low half
    return YES;
}

static NSString *_Nullable ipv4_of(NSString *name) {
    struct ifaddrs *ifap = NULL;
    if (getifaddrs(&ifap) != 0) return nil;
    NSString *out = nil;
    const char *want = name.UTF8String;
    for (struct ifaddrs *it = ifap; it && !out; it = it->ifa_next) {
        if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET || strcmp(it->ifa_name, want)) continue;
        char ab[INET_ADDRSTRLEN];
        if (inet_ntop(AF_INET, &((const struct sockaddr_in *)(const void *)it->ifa_addr)->sin_addr, ab, sizeof ab))
            out = @(ab);
    }
    freeifaddrs(ifap);
    return out;
}

// ------------------------------------------------------------ discovered devices

@interface VTMacNet : NSObject
@property(nonatomic, copy) NSString *name, *kind;
@property(nonatomic) uint32_t index, rx, tx, rxt, txt;
@property(nonatomic) BOOL seen, havePrev;
@property(nonatomic) uint64_t prevRx, prevTx;
@end
@implementation VTMacNet
@end

@interface VTMacDisk : NSObject
@property(nonatomic, copy) NSString *name;
@property(nonatomic) io_object_t obj; // owned
@property(nonatomic) uint32_t r, w, u;
@property(nonatomic) BOOL havePrev;
@property(nonatomic) uint64_t prevR, prevW, prevT;
@end
@implementation VTMacDisk
- (void)dealloc {
    if (_obj) IOObjectRelease(_obj);
}
@end

typedef struct {
    const void *svc; // borrowed from _hidServices
    VTMacTemp kind;
} temp_t;

// ------------------------------------------------------------ collector

static NSArray<NSString *> *g_prof_names;

@implementation VTMacCollector {
    VTRegistry *_reg;
    mach_port_t _host;
    uint64_t _page, _memTotal;
    size_t _ncores, _nE;
    NSString *_cpuName;
    VTFs *_fs;
    // SMC
    VTMacSMC *_smc;
    BOOL _haveSmcSys, _haveSmcDisp, _sysFromSmc;
    VTSMCKeyInfo _smcSys, _smcDisp;
    uint32_t _smcDispKey;
    io_object_t _agx, _batt;
    // CPU and memory
    uint32_t _prev[MAX_CORES][4];
    BOOL _havePrev, _havePrevVm;
    vm_statistics64_data_t _prevVm;
    uint64_t _prevNs;
    // network and disks
    NSMutableArray<VTMacNet *> *_nets;
    NSMutableArray<VTMacDisk *> *_disks;
    NSMutableData *_rtbuf;
    uint64_t _lastScan, _lastSlow, _lastProcs;
    // IOReport
    BOOL _haveIor;
    VTIOReportAPI _ior;
    id _iorSub;
    NSMutableDictionary *_iorChans, *_iorSubbed;
    NSDictionary *_iorPrev;
    uint64_t _iorPrevNs;
    BOOL _powerHave[5];
    double _powerLast[5]; // cpu gpu ane dram W, gpu util %
    uint32_t _powerIds[5];
    // temperatures
    BOOL _haveHid;
    VTHIDAPI _hid;
    id _hidClient;
    NSArray *_hidServices;
    temp_t _temps[MAX_TEMPS];
    size_t _ntemps;
    BOOL _tempHave[4];
    double _tempLast[4];
    int _thermalToken;
    BOOL _haveThermal;
    struct {
        uint32_t cpu, usr, sys, nice, cpuE, cpuP, load1, load5, load15, mtotal, mavail, mused, mcache, mapp, mwired, mcomp,
            mfree, swtotal, swused, swin, swout, majflt, procs, ag[3], pCpu, pGpu, pAne, pDram, pSys, pDisp, gmem, gmemt,
            gpuU, t[4], batt, ac, thermal;
    } _id;
    uint32_t _coreIds[MAX_CORES];
    uint64_t _profNs[NPROF];
    pid_t *_pids;
    size_t _npids;
    // fans (SMC F<n>Ac) and battery power, every 10 s
    VTSMCKeyInfo _fanInfo[MAX_FANS];
    uint32_t _fanIds[MAX_FANS];
    BOOL _fanHasMax[MAX_FANS], _fanHasMin[MAX_FANS], _fanHasLast[MAX_FANS];
    double _fanMax[MAX_FANS], _fanMin[MAX_FANS], _fanLast[MAX_FANS];
    size_t _nfans;
    BOOL _hasBattWId, _hasBattWLast;
    uint32_t _battWId;
    double _battWLast;
    // sensors panel: every SMC temperature, power, voltage and current key
    NSMutableData *_smcList; // VTSMCEntry[]
    BOOL _smcEnumerated;
    uint64_t _smcTempsNs;
    size_t _smcTcur, _smcRcur;
}

+ (NSArray<NSString *> *)profileNames {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
      g_prof_names = @[ @"scan", @"cpu", @"mem", @"net", @"disk", @"ioreport", @"battery", @"temps", @"thermal", @"procs" ];
    });
    return g_prof_names;
}

- (NSArray<NSNumber *> *)profileNs {
    NSMutableArray *a = [NSMutableArray arrayWithCapacity:NPROF];
    for (int i = 0; i < NPROF; i++) [a addObject:@(_profNs[i])];
    return a;
}

- (instancetype)initWithRegistry:(VTRegistry *)reg {
    if (!(self = [super init])) return nil;
    _reg = reg;
    _host = mach_host_self();
    _nets = [NSMutableArray array];
    _disks = [NSMutableArray array];
    _rtbuf = [NSMutableData dataWithLength:64 * 1024];
    if (!sysctl_u64("hw.pagesize", &_page)) _page = 16384;
    if (!sysctl_u64("hw.memsize", &_memTotal)) _memTotal = 0;
    uint64_t v;
    _ncores = sysctl_u64("hw.ncpu", &v) ? (size_t)v : 1;
    if (_ncores > MAX_CORES) _ncores = MAX_CORES;
    if (_ncores < 1) _ncores = 1;
    // on Apple Silicon the efficiency cores come first
    if (sysctl_u64("hw.nperflevels", &v) && v > 1 && sysctl_u64("hw.perflevel1.logicalcpu", &v))
        _nE = v < _ncores ? (size_t)v : _ncores;
    char nb[256];
    size_t len = sizeof nb - 1;
    if (sysctlbyname("machdep.cpu.brand_string", nb, &len, NULL, 0) == 0 && len > 0) {
        nb[len] = 0;
        _cpuName = VTString(nb, strlen(nb));
    }
    if (_cpuName.length == 0) _cpuName = @"Mac";
    _fs = [[VTFs alloc] init];

    _id.cpu = [reg add:@"cpu" scale:10];
    _id.usr = [reg add:@"cpu.usr" scale:1];
    _id.sys = [reg add:@"cpu.sys" scale:1];
    _id.nice = [reg add:@"cpu.nice" scale:1];
    _id.cpuE = [reg add:@"cpu.e" scale:1];
    _id.cpuP = [reg add:@"cpu.p" scale:1];
    _id.load1 = [reg add:@"load1" scale:100];
    _id.load5 = [reg add:@"load5" scale:100];
    _id.load15 = [reg add:@"load15" scale:100];
    _id.mtotal = [reg add:@"mem.total" scale:1];
    _id.mavail = [reg add:@"mem.avail" scale:1];
    _id.mused = [reg add:@"mem.used" scale:1];
    _id.mcache = [reg add:@"mem.cache" scale:1];
    _id.mapp = [reg add:@"mem.app" scale:1];
    _id.mwired = [reg add:@"mem.wired" scale:1];
    _id.mcomp = [reg add:@"mem.comp" scale:1];
    _id.mfree = [reg add:@"mem.free" scale:1];
    _id.swtotal = [reg add:@"swap.total" scale:1];
    _id.swused = [reg add:@"swap.used" scale:1];
    _id.swin = [reg add:@"swap.in" scale:1];
    _id.swout = [reg add:@"swap.out" scale:1];
    _id.majflt = [reg add:@"majflt" scale:1];
    _id.procs = [reg add:@"procs" scale:1];
    _id.ag[0] = [reg add:@"ag.claude" scale:1];
    _id.ag[1] = [reg add:@"ag.codex" scale:1];
    _id.ag[2] = [reg add:@"ag.node" scale:1];
    _id.pCpu = [reg add:@"p.cpu" scale:10];
    _id.pGpu = [reg add:@"p.gpu" scale:10];
    _id.pAne = [reg add:@"p.ane" scale:10];
    _id.pDram = [reg add:@"p.dram" scale:10];
    _id.pSys = [reg add:@"p.sys" scale:10];
    _id.pDisp = [reg add:@"p.display" scale:10];
    _id.gmem = [reg add:@"m0.mem" scale:1];
    _id.gmemt = [reg add:@"m0.memt" scale:1];
    _id.gpuU = [reg add:@"m0.u" scale:1];
    _id.t[0] = [reg add:@"t.cpu" scale:1];
    _id.t[1] = [reg add:@"m0.t" scale:1];
    _id.t[2] = [reg add:@"t.ssd" scale:1];
    _id.t[3] = [reg add:@"t.batt" scale:1];
    _id.batt = [reg add:@"batt" scale:1];
    _id.ac = [reg add:@"ac" scale:1];
    _id.thermal = [reg add:@"thermal" scale:1];
    for (size_t i = 0; i < _ncores; i++) _coreIds[i] = [reg scale:1 format:@"c.%zu", i];
    _powerIds[0] = _id.pCpu;
    _powerIds[1] = _id.pGpu;
    _powerIds[2] = _id.pAne;
    _powerIds[3] = _id.pDram;
    _powerIds[4] = _id.gpuU;

    [self initIOReport];
    [self initTemps];
    _batt = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSmartBattery"));
    [self initSmc];
    if (_batt) {
        _battWId = [reg add:@"batt.w" scale:10];
        _hasBattWId = YES;
    }
    [self initFans];
    _agx = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AGXAccelerator"));
    int tok;
    if (notify_register_check("com.apple.system.thermalpressurelevel", &tok) == NOTIFY_STATUS_OK) {
        _thermalToken = tok;
        _haveThermal = YES;
    }
    [self scan];
    // init just scanned: the first sample need not scan again
    _lastScan = VTMonoNs();
    return self;
}

- (void)dealloc {
    free(_pids);
    // mach_host_self() returned a send right
    mach_port_deallocate(mach_task_self(), _host);
    if (_batt) IOObjectRelease(_batt);
    if (_agx) IOObjectRelease(_agx);
    if (_haveThermal) notify_cancel(_thermalToken);
    // ARC releases the IOReport subscription and dictionaries, the HID client
    // and services, the SMC connection and the disks' registry entries.
}

// ------------------------------------------------------------ setup

- (void)initIOReport {
    VTIOReportAPI r;
    if (!ioreport_load(&r)) return;
    NSString *groups[2][2] = {{@"Energy Model", nil}, {@"GPU Stats", @"GPU Performance States"}};
    CFMutableDictionaryRef all = NULL;
    for (int g = 0; g < 2; g++) {
        CFDictionaryRef ch = r.copyChannelsInGroup(CFKEY(groups[g][0]), CFKEY(groups[g][1]), 0, 0, 0);
        if (!ch) continue;
        if (!all) all = CFDictionaryCreateMutableCopy(kCFAllocatorDefault, CFDictionaryGetCount(ch), ch);
        else r.mergeChannels(all, ch, NULL);
        CFRelease(ch);
    }
    NSDictionary *allObj = CFBridgingRelease(all);
    if (!allObj) return;
    // Subscribe only to the channels we read: sampling cost scales with the
    // channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
    NSMutableDictionary *ch = CFBridgingRelease(CFDictionaryCreateMutableCopy(kCFAllocatorDefault, 0, (__bridge CFDictionaryRef)allObj));
    if (!ch) return;
    id arr = allObj[@"IOReportChannels"];
    if ([arr isKindOfClass:NSArray.class]) {
        NSMutableArray *keep = CFBridgingRelease(CFArrayCreateMutable(kCFAllocatorDefault, 0, &kCFTypeArrayCallBacks));
        for (id it in (NSArray *)arr) {
            NSString *name = as_string((__bridge id)r.channelGetChannelName((__bridge CFDictionaryRef)it));
            if (name && VTMacWantChannel(name)) [keep addObject:it];
        }
        ch[@"IOReportChannels"] = keep;
    }
    CFMutableDictionaryRef subbed = NULL;
    id sub = CFBridgingRelease(r.createSubscription(NULL, (__bridge CFMutableDictionaryRef)ch, &subbed, 0, NULL));
    NSMutableDictionary *subbedObj = CFBridgingRelease(subbed);
    if (!sub) return;
    _ior = r;
    _haveIor = YES;
    _iorSub = sub;
    _iorChans = ch;
    _iorSubbed = subbedObj;
}

- (void)initTemps {
    VTHIDAPI h;
    if (!hid_load(&h)) return;
    id client = CFBridgingRelease(h.clientCreate(kCFAllocatorDefault));
    if (!client) return;
    NSDictionary *match = @{@"PrimaryUsagePage" : @(0xff00), @"PrimaryUsage" : @(5)};
    h.setMatching((__bridge CFTypeRef)client, (__bridge CFDictionaryRef)match);
    NSArray *svcs = CFBridgingRelease(h.copyServices((__bridge CFTypeRef)client));
    if (!svcs) return;
    _hid = h;
    _haveHid = YES;
    _hidClient = client;
    _hidServices = svcs;
    // keep a handful of sensors per kind: reading each one is an IPC
    size_t per[4] = {0};
    for (id s in svcs) {
        NSString *name = as_string(CFBridgingRelease(h.serviceCopyProperty((__bridge CFTypeRef)s, CFSTR("Product"))));
        if (!name) continue;
        VTMacTemp kind = VTMacClassifyTemp(name);
        if (kind == VTMacTempNone) continue;
        size_t cap = kind == VTMacTempCPU ? 6 : kind == VTMacTempGPU ? 4 : 1;
        if (per[kind] >= cap || _ntemps == MAX_TEMPS) continue;
        per[kind]++;
        _temps[_ntemps++] = (temp_t){(__bridge const void *)s, kind};
    }
}

// SMC power keys (as macmon reads them): PSTR = whole-system power, PDBR
// (M1-M4) or PBwo (M5) = built-in display backlight.
- (void)initSmc {
    VTMacSMC *smc = [VTMacSMC open];
    if (!smc) return;
    _haveSmcSys = [smc keyInfo:VTFourCC("PSTR") info:&_smcSys];
    static const char *disp[2] = {"PDBR", "PBwo"};
    for (int i = 0; i < 2; i++)
        if ([smc keyInfo:VTFourCC(disp[i]) info:&_smcDisp]) {
            _smcDispKey = VTFourCC(disp[i]);
            _haveSmcDisp = YES;
            break;
        }
    // kept open even without power keys: fans and the sensors panel use it
    _smc = smc;
}

// Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits).
- (void)initFans {
    if (!_smc) return;
    size_t n = 0;
    VTSMCKeyInfo inf;
    double v;
    if ([_smc keyInfo:VTFourCC("FNum") info:&inf]) {
        if (![_smc readValue:VTFourCC("FNum") info:inf value:&v]) v = 0;
        // sys.clampUsize: NaN and negatives are 0
        n = !(v > 0) ? 0 : v >= MAX_FANS ? MAX_FANS : (size_t)v;
    }
    for (size_t i = 0; i < n; i++) {
        char kb[8];
        snprintf(kb, sizeof kb, "F%zuAc", i);
        if (![_smc keyInfo:VTFourCC(kb) info:&inf] || !VTSMCNumericType(inf)) continue;
        size_t k = _nfans;
        _fanInfo[k] = inf;
        _fanIds[k] = [_reg scale:1 format:@"fan.%zu", k];
        static const char lim[2] = {'x', 'n'};
        for (int j = 0; j < 2; j++) {
            snprintf(kb, sizeof kb, "F%zuM%c", i, lim[j]);
            VTSMCKeyInfo li;
            if (![_smc keyInfo:VTFourCC(kb) info:&li]) continue;
            v = 0;
            BOOL ok = [_smc readValue:VTFourCC(kb) info:li value:&v];
            if (j == 0) {
                _fanHasMax[k] = ok;
                _fanMax[k] = v;
            } else {
                _fanHasMin[k] = ok;
                _fanMin[k] = v;
            }
        }
        _nfans++;
    }
}

- (void)readFans {
    if (!_smc) return;
    for (size_t k = 0; k < _nfans; k++) {
        char kb[8];
        snprintf(kb, sizeof kb, "F%zuAc", k);
        double v = 0;
        BOOL ok = [_smc readValue:VTFourCC(kb) info:_fanInfo[k] value:&v];
        _fanHasLast[k] = ok && v >= 0 && v < 30000;
        _fanLast[k] = _fanHasLast[k] ? v : 0;
    }
}

// Interface list from sysctl NET_RT_IFLIST2, with the buffer grown to what
// sysctl says it needs; returns the length filled or 0.
- (size_t)fetchRoutes {
    int mib[6] = {CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0};
    size_t need = 0;
    if (sysctl(mib, 6, NULL, &need, NULL, 0) == 0 && need > _rtbuf.length) _rtbuf.length = need + need / 4;
    size_t len = _rtbuf.length;
    if (sysctl(mib, 6, _rtbuf.mutableBytes, &len, NULL, 0) != 0) return 0;
    return len;
}

- (void)scanNets {
    // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
    NSMutableArray<NSString *> *wifi = [NSMutableArray array], *ether = [NSMutableArray array];
    VTSCAPI sc;
    if (sc_load(&sc)) {
        NSArray *all = CFBridgingRelease(sc.copyAll());
        for (id ifc in all) {
            NSString *bsd = as_string((__bridge id)sc.getBSDName((__bridge CFTypeRef)ifc));
            NSString *type = as_string((__bridge id)sc.getType((__bridge CFTypeRef)ifc));
            if (bsd.length == 0) continue;
            if ([type isEqualToString:@"IEEE80211"] && wifi.count < 8) [wifi addObject:bsd];
            else if ([type isEqualToString:@"Ethernet"] && ether.count < 8) [ether addObject:bsd];
        }
    }
    // Tailscale: utun with an IPv4 address in 100.64.0.0/10
    NSString *tsName = nil;
    struct ifaddrs *ifap = NULL;
    if (getifaddrs(&ifap) == 0) {
        for (struct ifaddrs *it = ifap; it; it = it->ifa_next) {
            if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
            const uint8_t *a = (const uint8_t *)&((const struct sockaddr_in *)(const void *)it->ifa_addr)->sin_addr;
            if (!strncmp(it->ifa_name, "utun", 4) && a[0] == 100 && (a[1] & 0xc0) == 64) tsName = @(it->ifa_name);
        }
        freeifaddrs(ifap);
    }
    for (VTMacNet *n in _nets) n.seen = NO;
    size_t len = [self fetchRoutes], pos = 0;
    VTMacRtEntry e;
    while (len && VTMacRtNext(_rtbuf.bytes, len, &pos, &e)) {
        char nb[IF_NAMESIZE + 1];
        if (!if_indextoname(e.index, nb)) continue;
        NSString *name = VTString(nb, strlen(nb));
        NSString *kind = nil;
        if ([tsName isEqualToString:name]) kind = @"tailscale";
        else if ([wifi containsObject:name]) kind = @"wifi";
        else if ([ether containsObject:name]) kind = @"ether";
        if (!kind) continue;
        // only interfaces that are up and have carried traffic
        if (!(e.flags & IFF_UP) || (e.ibytes == 0 && e.obytes == 0)) continue;
        VTMacNet *found = nil;
        for (VTMacNet *n in _nets)
            if ([n.name isEqualToString:name]) found = n;
        if (found) {
            found.seen = YES;
            found.index = e.index;
            continue;
        }
        if (_nets.count == MAX_NETS) continue;
        VTMacNet *n = [[VTMacNet alloc] init];
        n.index = e.index;
        n.seen = YES;
        n.name = name;
        n.kind = kind;
        n.rx = [_reg scale:1 format:@"n.%@.rx", name];
        n.tx = [_reg scale:1 format:@"n.%@.tx", name];
        n.rxt = [_reg scale:1 format:@"n.%@.rxtot", name];
        n.txt = [_reg scale:1 format:@"n.%@.txtot", name];
        [_nets addObject:n];
    }
}

// Bytes read, bytes written, busy ns (read + write time).
static BOOL disk_stats(io_object_t obj, uint64_t out[3]) {
    NSDictionary *st = reg_prop(obj, @"Statistics");
    if (![st isKindOfClass:NSDictionary.class]) return NO;
    int64_t v[4];
    NSString *keys[4] = {@"Bytes (Read)", @"Bytes (Write)", @"Total Time (Read)", @"Total Time (Write)"};
    for (int i = 0; i < 4; i++)
        if (!as_i64(st[keys[i]], &v[i]) || v[i] < 0) v[i] = 0;
    out[0] = (uint64_t)v[0];
    out[1] = (uint64_t)v[1];
    out[2] = (uint64_t)v[2] + (uint64_t)v[3];
    return YES;
}

static BOOL is_virtual(io_object_t obj) {
    NSDictionary *pc = CFBridgingRelease(IORegistryEntrySearchCFProperty(
        obj, kIOServicePlane, CFSTR("Protocol Characteristics"), kCFAllocatorDefault,
        kIORegistryIterateRecursively | kIORegistryIterateParents));
    if (![pc isKindOfClass:NSDictionary.class]) return NO;
    return [as_string(pc[@"Physical Interconnect"]) isEqualToString:@"Virtual Interface"];
}

- (void)scanDisks {
    io_iterator_t iter = 0;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOBlockStorageDriver"), &iter) != KERN_SUCCESS)
        return;
    io_object_t obj;
    while ((obj = IOIteratorNext(iter))) {
        io_object_t child = 0;
        NSString *name = nil;
        if (IORegistryEntryGetChildEntry(obj, kIOServicePlane, &child) == KERN_SUCCESS) {
            name = as_string(reg_prop(child, @"BSD Name"));
            IOObjectRelease(child);
        }
        uint64_t st[3];
        // physical disks only: skip disk images ("Virtual Interface") and idle readers
        if (name.length == 0 || _disks.count == MAX_DISKS || is_virtual(obj) || !disk_stats(obj, st) || st[0] + st[1] == 0) {
            IOObjectRelease(obj);
            continue;
        }
        VTMacDisk *dk = [[VTMacDisk alloc] init];
        dk.obj = obj;
        dk.name = name;
        dk.r = [_reg scale:1 format:@"d.%@.r", name];
        dk.w = [_reg scale:1 format:@"d.%@.w", name];
        dk.u = [_reg scale:1 format:@"d.%@.u", name];
        [_disks addObject:dk];
    }
    IOObjectRelease(iter);
}

// Discover interfaces and disks (startup and every 60 s).
- (void)scan {
    [self scanNets];
    if (_disks.count == 0) [self scanDisks];
}

// ------------------------------------------------------------ sampling

- (void)mark:(int)slot at:(uint64_t *)t {
    uint64_t n = cpu_ns();
    _profNs[slot] += n - *t;
    *t = n;
}

- (int)sample:(VTSample *)s {
    @autoreleasepool {
        uint64_t now = VTMonoNs();
        double dt = _prevNs > 0 ? (double)(now - _prevNs) / 1e9 : 0;
        _prevNs = now;
        uint64_t pt = cpu_ns();
        if (now - _lastScan > 60 * NS_PER_S) {
            _lastScan = now;
            [self scan];
        }
        [self mark:0 at:&pt];
        [self sampleCpu:s];
        double la[3];
        if (getloadavg(la, 3) == 3) {
            [s set:_id.load1 scale:100 real:la[0]];
            [s set:_id.load5 scale:100 real:la[1]];
            [s set:_id.load15 scale:100 real:la[2]];
        }
        [self mark:1 at:&pt];
        [self sampleMem:s dt:dt];
        [self mark:2 at:&pt];
        [self sampleNet:s dt:dt];
        [self mark:3 at:&pt];
        [self sampleDisk:s dt:dt];
        [_fs sampleInto:s registry:_reg now:now];
        [self mark:4 at:&pt];
        // IOReport sampling costs ~4.5 ms of CPU, so it runs every 4 s; counters
        // are cumulative, so energy stays exact and the held power is the 4 s average
        if (_iorPrevNs == 0 || now - _iorPrevNs >= IOR_EVERY_NS) [self samplePower:now];
        for (int i = 0; i < 5; i++)
            if (_powerHave[i]) [s set:_powerIds[i] scale:i == 4 ? 1 : 10 real:_powerLast[i]];
        [self mark:5 at:&pt];
        // SMC first: the battery's SystemLoad is the fallback when PSTR is
        // missing or fails to read this sample
        [self sampleSmc:s];
        [self sampleBattery:s];
        [self sampleGpuMem:s];
        [self mark:6 at:&pt];
        if (_lastSlow == 0 || now - _lastSlow >= 10 * NS_PER_S) {
            _lastSlow = now;
            [self readTemps];
            [self readFans];
            _hasBattWLast = [self batteryWatts:&_battWLast];
        }
        for (size_t k = 0; k < _nfans; k++)
            if (_fanHasLast[k]) [s set:_fanIds[k] scale:1 real:_fanLast[k]];
        if (_hasBattWId && _hasBattWLast) [s set:_battWId scale:10 real:_battWLast];
        for (int i = 0; i < 4; i++)
            if (_tempHave[i]) [s set:_id.t[i] scale:1 real:_tempLast[i]];
        [self mark:7 at:&pt];
        if (_haveThermal) {
            uint64_t st = 0;
            if (notify_get_state(_thermalToken, &st) == NOTIFY_STATUS_OK) [s set:_id.thermal value:(int64_t)(st < 100 ? st : 100)];
        }
        [self mark:8 at:&pt];
        if (_lastProcs == 0 || now - _lastProcs >= 30 * NS_PER_S) {
            _lastProcs = now;
            [self scanProcs:s];
        }
        [self mark:9 at:&pt];
    }
    return 0;
}

- (void)sampleCpu:(VTSample *)s {
    natural_t ncpu = 0;
    processor_info_array_t info = NULL;
    mach_msg_type_number_t cnt = 0;
    if (host_processor_info(_host, PROCESSOR_CPU_LOAD_INFO, &ncpu, &info, &cnt) != KERN_SUCCESS || !info) return;
    size_t n = ncpu < _ncores ? ncpu : _ncores;
    if ((size_t)cnt < n * CPU_STATE_MAX) n = cnt / CPU_STATE_MAX;
    uint32_t cur[MAX_CORES][4];
    // CPU_STATE_USER 0, SYSTEM 1, IDLE 2, NICE 3
    for (size_t i = 0; i < n; i++)
        for (int k = 0; k < 4; k++) cur[i][k] = (uint32_t)info[i * CPU_STATE_MAX + (size_t)k];
    vm_deallocate(mach_task_self(), (vm_address_t)info, cnt * sizeof(integer_t));
    if (_havePrev) {
        uint64_t tot[4] = {0, 0, 0, 0};
        double grp[2][2] = {{0, 0}, {0, 0}}; // [e/p][busy, total]
        for (size_t i = 0; i < n; i++) {
            uint64_t dl[4], all = 0;
            for (int k = 0; k < 4; k++) {
                dl[k] = (uint32_t)(cur[i][k] - _prev[i][k]); // u32 counters wrap
                tot[k] += dl[k];
                all += dl[k];
            }
            if (all == 0) continue;
            uint64_t busy = all - dl[2];
            [s set:_coreIds[i] scale:1 real:100 * (double)busy / (double)all];
            int g = i < _nE ? 0 : 1;
            grp[g][0] += (double)busy;
            grp[g][1] += (double)all;
        }
        uint64_t all = tot[0] + tot[1] + tot[2] + tot[3];
        if (all > 0) {
            double f = 100 / (double)all;
            [s set:_id.cpu scale:10 real:(double)(all - tot[2]) * f];
            [s set:_id.usr scale:1 real:(double)tot[0] * f];
            [s set:_id.sys scale:1 real:(double)tot[1] * f];
            [s set:_id.nice scale:1 real:(double)tot[3] * f];
        }
        if (_nE > 0 && grp[0][1] > 0) [s set:_id.cpuE scale:1 real:100 * grp[0][0] / grp[0][1]];
        if (_nE > 0 && grp[1][1] > 0) [s set:_id.cpuP scale:1 real:100 * grp[1][0] / grp[1][1]];
    }
    memcpy(_prev, cur, n * sizeof cur[0]);
    _havePrev = YES;
}

- (void)sampleMem:(VTSample *)s dt:(double)dt {
    vm_statistics64_data_t vm;
    mach_msg_type_number_t cnt = HOST_VM_INFO64_COUNT;
    if (host_statistics64(_host, HOST_VM_INFO64, (host_info64_t)&vm, &cnt) == KERN_SUCCESS) {
        uint64_t pg = _page;
        uint64_t app = sat_sub(vm.internal_page_count, vm.purgeable_count) * pg;
        uint64_t wired = (uint64_t)vm.wire_count * pg;
        uint64_t compressed = (uint64_t)vm.compressor_page_count * pg;
        uint64_t used = app + wired + compressed;
        uint64_t cache = ((uint64_t)vm.external_page_count + vm.purgeable_count) * pg;
        [s set:_id.mtotal value:(int64_t)(_memTotal >> 20)];
        [s set:_id.mused value:(int64_t)(used >> 20)];
        [s set:_id.mavail value:(int64_t)(sat_sub(_memTotal, used) >> 20)];
        [s set:_id.mcache value:(int64_t)(cache >> 20)];
        [s set:_id.mapp value:(int64_t)(app >> 20)];
        [s set:_id.mwired value:(int64_t)(wired >> 20)];
        [s set:_id.mcomp value:(int64_t)(compressed >> 20)];
        [s set:_id.mfree value:(int64_t)(((uint64_t)vm.free_count + vm.speculative_count) * pg >> 20)];
        if (_havePrevVm && dt > 0) {
            [s set:_id.swin scale:1 real:VTMacSig((double)sat_sub(vm.swapins, _prevVm.swapins) / dt, 2)];
            [s set:_id.swout scale:1 real:VTMacSig((double)sat_sub(vm.swapouts, _prevVm.swapouts) / dt, 2)];
            [s set:_id.majflt scale:1 real:VTMacSig((double)sat_sub(vm.pageins, _prevVm.pageins) / dt, 2)];
        }
        _prevVm = vm;
        _havePrevVm = YES;
    }
    struct xsw_usage xs;
    size_t len = sizeof xs;
    if (sysctlbyname("vm.swapusage", &xs, &len, NULL, 0) == 0) {
        [s set:_id.swtotal value:(int64_t)(xs.xsu_total >> 20)];
        [s set:_id.swused value:(int64_t)(xs.xsu_used >> 20)];
    }
}

- (void)sampleNet:(VTSample *)s dt:(double)dt {
    if (_nets.count == 0) return;
    size_t len = [self fetchRoutes], pos = 0;
    VTMacRtEntry e;
    while (len && VTMacRtNext(_rtbuf.bytes, len, &pos, &e)) {
        for (VTMacNet *n in _nets) {
            if (n.index != e.index || !n.seen) continue;
            if (n.havePrev && dt > 0 && e.ibytes >= n.prevRx && e.obytes >= n.prevTx) {
                [s set:n.rx scale:1 real:VTMacSig((double)(e.ibytes - n.prevRx) / 1024 / dt, 2)];
                [s set:n.tx scale:1 real:VTMacSig((double)(e.obytes - n.prevTx) / 1024 / dt, 2)];
            }
            n.prevRx = e.ibytes;
            n.prevTx = e.obytes;
            n.havePrev = YES;
            [s set:n.rxt value:(int64_t)(e.ibytes >> 20)];
            [s set:n.txt value:(int64_t)(e.obytes >> 20)];
        }
    }
}

- (void)sampleDisk:(VTSample *)s dt:(double)dt {
    for (VTMacDisk *dk in _disks) {
        uint64_t cur[3];
        if (!disk_stats(dk.obj, cur)) continue;
        if (dk.havePrev && dt > 0) {
            [s set:dk.r scale:1 real:VTMacSig((double)sat_sub(cur[0], dk.prevR) / 1024 / dt, 2)];
            [s set:dk.w scale:1 real:VTMacSig((double)sat_sub(cur[1], dk.prevW) / 1024 / dt, 2)];
            double u = (double)sat_sub(cur[2], dk.prevT) / 1e7 / dt;
            [s set:dk.u scale:1 real:u < 100 ? u : 100];
        }
        dk.prevR = cur[0];
        dk.prevW = cur[1];
        dk.prevT = cur[2];
        dk.havePrev = YES;
    }
}

- (void)samplePower:(uint64_t)now {
    if (!_haveIor) return;
    VTIOReportAPI *r = &_ior;
    NSDictionary *cur = CFBridgingRelease(r->createSamples((__bridge CFTypeRef)_iorSub, (__bridge CFMutableDictionaryRef)_iorChans, NULL));
    if (!cur) return;
    NSDictionary *prev = _iorPrev;
    uint64_t prevNs = _iorPrevNs;
    _iorPrev = cur;
    _iorPrevNs = now;
    if (!prev) return;
    double dt = (double)(now - prevNs) / 1e9;
    if (!(dt > 0)) return;
    NSDictionary *delta =
        CFBridgingRelease(r->createSamplesDelta((__bridge CFDictionaryRef)prev, (__bridge CFDictionaryRef)cur, NULL));
    NSArray *arr = delta[@"IOReportChannels"];
    if (![arr isKindOfClass:NSArray.class]) return;
    double cpuJ = 0, gpuJ = 0, aneJ = 0, dramJ = 0, gpuBusy = 0, gpuAll = 0, gpu0J = 0;
    BOOL haveGpuEnergy = NO;
    for (id obj in arr) {
        CFDictionaryRef it = (__bridge CFDictionaryRef)obj;
        NSString *group = (__bridge NSString *)r->channelGetGroup(it);
        NSString *name = (__bridge NSString *)r->channelGetChannelName(it);
        if (!name) continue;
        if ([group isEqualToString:@"Energy Model"]) {
            if ([name containsString:@"DTL"]) continue; // the per-state "DTL" breakdowns
            double j = VTMacEnergyJ((double)r->simpleGetIntegerValue(it, 0), (__bridge NSString *)r->channelGetUnitLabel(it));
            if ([name isEqualToString:@"CPU Energy"]) cpuJ += j;
            else if ([name isEqualToString:@"GPU Energy"]) {
                gpuJ += j;
                haveGpuEnergy = YES;
            } else if ([name hasPrefix:@"GPU"] && ![name hasPrefix:@"GPU SRAM"]) gpu0J += j;
            else if ([name hasPrefix:@"ANE"]) aneJ += j;
            else if ([name hasPrefix:@"DRAM"]) dramJ += j;
        } else if ([group isEqualToString:@"GPU Stats"] && [name isEqualToString:@"GPUPH"]) {
            int32_t sc = r->stateGetCount(it);
            for (int32_t k = 0; k < sc; k++) {
                double res = (double)r->stateGetResidency(it, k);
                NSString *st = (__bridge NSString *)r->stateGetNameForIndex(it, k);
                gpuAll += res;
                if (![st isEqualToString:@"OFF"] && ![st isEqualToString:@"IDLE"] && ![st isEqualToString:@"DOWN"]) gpuBusy += res;
            }
        }
    }
    if (!haveGpuEnergy) gpuJ = gpu0J;
    double vals[5] = {cpuJ / dt, gpuJ / dt, aneJ / dt, dramJ / dt, gpuAll > 0 ? 100 * gpuBusy / gpuAll : 0};
    for (int i = 0; i < 5; i++) {
        _powerLast[i] = vals[i];
        _powerHave[i] = i < 4 || gpuAll > 0;
    }
}

- (void)sampleSmc:(VTSample *)s {
    _sysFromSmc = NO;
    if (!_smc) return;
    float w;
    if (_haveSmcSys && [_smc readFloat:VTFourCC("PSTR") info:_smcSys value:&w] && w > 0) {
        [s set:_id.pSys scale:10 real:w];
        _sysFromSmc = YES;
    }
    if (_haveSmcDisp && [_smc readFloat:_smcDispKey info:_smcDisp value:&w] && w >= 0) [s set:_id.pDisp scale:10 real:w];
}

// Unified memory the GPU has in use / has allocated (bytes -> MiB).
- (void)sampleGpuMem:(VTSample *)s {
    if (!_agx) return;
    NSDictionary *ps = reg_prop(_agx, @"PerformanceStatistics");
    if (![ps isKindOfClass:NSDictionary.class]) return;
    int64_t used, alloc;
    if (as_i64(ps[@"In use system memory"], &used) && as_i64(ps[@"Alloc system memory"], &alloc) && used >= 0 && alloc > 0) {
        [s set:_id.gmem value:used >> 20];
        [s set:_id.gmemt value:alloc >> 20];
    }
}

- (void)sampleBattery:(VTSample *)s {
    if (!_batt) return;
    int64_t v;
    if (!_sysFromSmc) {
        NSDictionary *t = reg_prop(_batt, @"PowerTelemetryData");
        if ([t isKindOfClass:NSDictionary.class] && as_i64(t[@"SystemLoad"], &v) && v > 0)
            [s set:_id.pSys scale:10 real:(double)v / 1000];
    }
    int64_t cur, max;
    if (as_i64(reg_prop(_batt, @"CurrentCapacity"), &cur) && as_i64(reg_prop(_batt, @"MaxCapacity"), &max) && max > 0)
        [s set:_id.batt scale:1 real:100 * (double)cur / (double)max];
    if (as_i64(reg_prop(_batt, @"ExternalConnected"), &v)) [s set:_id.ac value:v];
}

// Battery power: + charging, - discharging (Voltage mV x Amperage mA).
- (BOOL)batteryWatts:(double *)w {
    int64_t v, a;
    if (!_batt || !as_i64(reg_prop(_batt, @"Voltage"), &v) || !as_i64(reg_prop(_batt, @"Amperage"), &a)) return NO;
    *w = (double)v * (double)a / 1e6;
    return YES;
}

- (void)readTemps {
    if (!_haveHid) return;
    double sum[4] = {0}, max[4] = {-1000, -1000, -1000, -1000}, cnt[4] = {0};
    for (size_t i = 0; i < _ntemps; i++) {
        CFTypeRef ev = _hid.serviceCopyEvent(_temps[i].svc, 15, 0, 0); // kIOHIDEventTypeTemperature
        if (!ev) continue;
        double v = _hid.eventGetFloatValue(ev, 15 << 16);
        CFRelease(ev);
        if (!(v > 0 && v <= 150)) continue;
        int k = _temps[i].kind;
        sum[k] += v;
        cnt[k] += 1;
        if (v > max[k]) max[k] = v;
    }
    for (int k = 0; k < 4; k++) {
        // CPU: hottest die sensor (what throttling reacts to); others: average
        _tempHave[k] = cnt[k] > 0;
        _tempLast[k] = k == 0 ? max[k] : (cnt[k] > 0 ? sum[k] / cnt[k] : 0);
    }
}

// Every pid, in a buffer grown to what the kernel reports (plus slack for
// processes started meanwhile; a full buffer is grown and asked again).
- (int)listAllPids {
    for (;;) {
        int need = proc_listallpids(NULL, 0);
        size_t want = (size_t)(need > 64 ? need : 64) + 64;
        if (_npids < want) {
            _npids = want + want / 4;
            pid_t *p = realloc(_pids, _npids * sizeof *_pids);
            if (!p) abort();
            _pids = p;
        }
        int n = proc_listallpids(_pids, (int)(_npids * sizeof *_pids));
        if (n <= 0) return 0;
        if ((size_t)n < _npids) return n;
        _npids *= 2;
        pid_t *p = realloc(_pids, _npids * sizeof *_pids);
        if (!p) abort();
        _pids = p;
    }
}

- (void)scanProcs:(VTSample *)s {
    // sized from the kernel's count: a fixed 8192-entry buffer cut the list
    // (and the counts) on hosts with more processes
    int n = [self listAllPids];
    if (n <= 0) return;
    int64_t ag[3] = {0, 0, 0};
    for (int i = 0; i < n; i++) {
        char nb[64];
        int k = proc_name(_pids[i], nb, sizeof nb);
        if (k <= 0) continue;
        int a = VTMacAgentKind(nb, k < (int)sizeof nb ? (size_t)k : sizeof nb);
        if (a >= 0) ag[a]++;
    }
    [s set:_id.procs value:n];
    for (int k = 0; k < 3; k++) [s set:_id.ag[k] value:ag[k]];
}

// ------------------------------------------------------------ info and profile

- (void)appendInfo:(NSMutableString *)out {
    [out appendString:@"os=macos\n"];
    [_fs appendInfo:out];
    [out appendFormat:@"cpu=%@\ncores=%zu\n", _cpuName, _ncores];
    if (_nE > 0) [out appendFormat:@"cores.e=%zu\n", _nE];
    struct timeval bt;
    size_t bl = sizeof bt;
    if (sysctlbyname("kern.boottime", &bt, &bl, NULL, 0) == 0 && bt.tv_sec > 0) [out appendFormat:@"boot=%lld\n", (long long)bt.tv_sec];
    if (_haveIor) [out appendFormat:@"gpu.m0=%@ GPU\n", _cpuName];
    for (VTMacNet *n in _nets) {
        [out appendFormat:@"if.%@=%@\n", n.name, n.kind];
        NSString *a = ipv4_of(n.name);
        if (a) [out appendFormat:@"addr.%@=%@\n", n.name, a];
    }
    if (!_haveIor) [out appendString:@"note.power=IOReport unavailable\n"];
    for (size_t k = 0; k < _nfans; k++) {
        [out appendFormat:@"fan.%zu=Fan %zu\n", k, k + 1];
        if (_fanHasMax[k]) [out appendFormat:@"fan.%zu.max=%@\n", k, VTZig(_fanMax[k], 0)];
    }
    if (_smc || _batt) [out appendString:@"sensors=1\n"];
}

// ------------------------------------------------------------ sensors panel

static BOOL dict_i64(NSDictionary *d, NSString *key, int64_t *out) { return as_i64(d[key], out); }

- (BOOL)battery:(VTSample *)s into:(battery_t *)b {
    if (!_batt) return NO;
    memset(b, 0, sizeof *b);
    b->state = "";
    int64_t cur, max, v;
    if (as_i64(reg_prop(_batt, @"CurrentCapacity"), &cur) && as_i64(reg_prop(_batt, @"MaxCapacity"), &max) && max > 0) {
        b->has_pct = true;
        b->pct = 100 * (double)cur / (double)max;
    }
    if ((b->has_cycles = as_i64(reg_prop(_batt, @"CycleCount"), &v))) b->cycles = (double)v;
    if ((b->has_design_cycles = as_i64(reg_prop(_batt, @"DesignCycleCount9C"), &v))) b->design_cycles = (double)v;
    if ((b->has_volts = as_i64(reg_prop(_batt, @"Voltage"), &v))) b->volts = (double)v / 1000;
    if ((b->has_amps = as_i64(reg_prop(_batt, @"Amperage"), &v))) b->amps = (double)v / 1000;
    if (b->has_volts && b->has_amps) {
        b->has_watts = true;
        b->watts = b->volts * b->amps;
    }
    BOOL ext = as_i64(reg_prop(_batt, @"ExternalConnected"), &v) && v != 0;
    BOOL charging = as_i64(reg_prop(_batt, @"IsCharging"), &v) && v != 0;
    BOOL full = as_i64(reg_prop(_batt, @"FullyCharged"), &v) && v != 0;
    b->state = charging ? "charging" : full ? "full" : ext ? "on AC, not charging" : "discharging";
    BOOL hm = NO;
    int64_t mins = 0;
    if (charging) hm = as_i64(reg_prop(_batt, @"AvgTimeToFull"), &mins);
    else if (!ext) hm = as_i64(reg_prop(_batt, @"AvgTimeToEmpty"), &mins);
    if (hm && mins > 0 && mins < 65535) {
        b->has_minutes = true;
        b->minutes = (double)mins;
    }
    NSDictionary *dd = reg_prop(_batt, @"BatteryData");
    if ([dd isKindOfClass:NSDictionary.class]) {
        int64_t design, raw;
        BOOL hd = dict_i64(dd, @"DesignCapacity", &design);
        BOOL hr = dict_i64(dd, @"AppleRawMaxCapacity", &raw) || dict_i64(dd, @"NominalChargeCapacity", &raw);
        if ((b->has_design_mah = hd)) b->design_mah = (double)design;
        if ((b->has_full_mah = hr)) b->full_mah = (double)raw;
        if (hd && hr && design > 0) {
            b->has_health = true;
            b->health = 100 * (double)raw / (double)design;
        }
    }
    NSDictionary *ad = reg_prop(_batt, @"AdapterDetails");
    if (ext && [ad isKindOfClass:NSDictionary.class] && dict_i64(ad, @"Watts", &v)) {
        b->has_adapter_w = true;
        b->adapter_w = (double)v;
    }
    // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
    if (as_i64(reg_prop(_batt, @"Temperature"), &v)) {
        b->has_temp = true;
        b->temp = (double)v / 100;
    } else if ([s get:_id.t[3]] != VT_MISSING) {
        b->has_temp = true;
        b->temp = (double)[s get:_id.t[3]];
    }
    return YES;
}

// Every SMC temperature, power, voltage and current key, once (about 0.4 s
// on an M1 Pro: 2000+ keys, one call each).
- (void)enumerateSmc {
    _smcEnumerated = YES;
    _smcList = [NSMutableData data];
    if (!_smc) return;
    uint32_t n = [_smc keyCount];
    for (uint32_t i = 0; i < n && i < 8192; i++) {
        uint32_t key;
        VTSMCKeyInfo inf;
        if (![_smc keyAt:i key:&key]) continue;
        char kb[4] = {(char)(key >> 24), (char)(key >> 16), (char)(key >> 8), (char)key};
        const char *grp, *what;
        if (!sensors_smc_group(kb, 4, &grp, &what)) continue;
        if (![_smc keyInfo:key info:&inf] || !VTSMCNumericType(inf)) continue;
        double v;
        if (![_smc readValue:key info:inf value:&v]) continue;
        if (!smc_plausible(kb[0], v)) continue;
        VTSMCEntry e = {key, inf, grp, what, YES, kb[0] != 'T', v};
        [_smcList appendBytes:&e length:sizeof e];
    }
    _smcTempsNs = VTMonoNs();
}

// Sensor list for the sensors panel (docs/PROTOCOL.md, `N`). SMC reads cost
// about 90 us each and there are hundreds of keys, so each refresh (at most
// every 4 s, however many clients ask) re-reads a slice of them in turn: 40
// temperatures and 8 rails, about 4 ms.
- (void)appendSensors:(NSMutableData *)outData sample:(VTSample *)s {
    if (!_smcEnumerated) [self enumerateSmc];
    VTSMCEntry *list = _smcList.mutableBytes;
    size_t n = _smcList.length / sizeof(VTSMCEntry);
    uint64_t now = VTMonoNs();
    if (now > _smcTempsNs && now - _smcTempsNs >= 4000000000ULL) {
        _smcTempsNs = now;
        if (_smc && n > 0) {
            size_t temps = 0, rails = 0;
            for (size_t i = 0; i < n && temps < 40; i++) {
                _smcTcur = (_smcTcur + 1) % n;
                VTSMCEntry *k = &list[_smcTcur];
                if (k->rail) continue;
                k->hasValue = [_smc readValue:k->key info:k->info value:&k->value];
                temps++;
            }
            for (size_t i = 0; i < n && rails < 8; i++) {
                _smcRcur = (_smcRcur + 1) % n;
                VTSMCEntry *k = &list[_smcRcur];
                if (!k->rail) continue;
                k->hasValue = [_smc readValue:k->key info:k->info value:&k->value];
                rails++;
            }
        }
    }
    buf_t out = {0};
    for (size_t i = 0; i < n; i++) {
        const VTSMCEntry *k = &list[i];
        char kb[5] = {(char)(k->key >> 24), (char)(k->key >> 16), (char)(k->key >> 8), (char)k->key, 0};
        char lb[64];
        if (k->what[0]) snprintf(lb, sizeof lb, "%s %s", k->what, kb);
        else snprintf(lb, sizeof lb, "%s", kb);
        const char *unit = kb[0] == 'T' ? "C" : kb[0] == 'P' ? "W" : kb[0] == 'V' ? "V" : "A";
        BOOL hv = k->hasValue && smc_plausible(kb[0], k->value);
        sensors_write_row(&out, k->group, lb, unit, hv, k->value, false, 0);
    }
    for (size_t k = 0; k < _nfans; k++) {
        char lb[16];
        snprintf(lb, sizeof lb, "Fan %zu", k + 1);
        sensors_write_row(&out, "fans", lb, "rpm", _fanHasLast[k], _fanLast[k], _fanHasMax[k], _fanMax[k]);
    }
    battery_t b;
    if ([self battery:s into:&b]) battery_write(&b, &out);
    if (out.len) [outData appendBytes:out.p length:out.len];
    buf_free(&out);
}

// enable: reset the per-phase counters (bench-sample calls it after the
// priming sample). !enable: print "  <phase>: <us> us" per phase, the total
// divided by n + 1 as Zig's bench-sample does (Zig counts the priming sample).
- (void)profile:(BOOL)enable samples:(size_t)n {
    if (enable) {
        memset(_profNs, 0, sizeof _profNs);
        return;
    }
    NSArray<NSString *> *names = VTMacCollector.profileNames;
    for (int i = 0; i < NPROF; i++)
        VTOutF(@"  %@: %llu us\n", names[(NSUInteger)i], (unsigned long long)(_profNs[i] / (n + 1) / 1000));
}

@end

id<VTCollector> VTCollectorCreate(VTRegistry *reg) { return [[VTMacCollector alloc] initWithRegistry:reg]; }

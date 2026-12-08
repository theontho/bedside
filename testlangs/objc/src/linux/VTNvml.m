// NVML through dlopen (port of nvml.zig via the C port).
#import "VTNvml.h"
#import "VTLinuxParse.h"

#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

typedef int VTNvRet;
typedef void *VTNvDev;
typedef struct {
    unsigned gpu, memory;
} VTNvUtil;
typedef struct {
    unsigned long long total, free, used;
} VTNvMem;

typedef struct {
    VTNvRet (*init)(void);
    VTNvRet (*count)(unsigned *);
    VTNvRet (*handle)(unsigned, VTNvDev *);
    VTNvRet (*name)(VTNvDev, char *, unsigned);
    VTNvRet (*util)(VTNvDev, VTNvUtil *);
    VTNvRet (*mem)(VTNvDev, VTNvMem *);
    VTNvRet (*power)(VTNvDev, unsigned *);
    VTNvRet (*limit)(VTNvDev, unsigned *);
    VTNvRet (*temp)(VTNvDev, int, unsigned *);
    VTNvRet (*clock)(VTNvDev, int, unsigned *);
    VTNvRet (*reasons)(VTNvDev, unsigned long long *);
    VTNvRet (*fan)(VTNvDev, unsigned *);
    VTNvRet (*pstate)(VTNvDev, int *);
    VTNvRet (*compute)(VTNvDev, unsigned *, VTNvmlProc *);
    VTNvRet (*graphics)(VTNvDev, unsigned *, VTNvmlProc *);
    VTNvRet (*putil)(VTNvDev, VTNvmlProcUtil *, unsigned *, unsigned long long);
} VTNvFns;

// dlsym returns void *; memcpy avoids the object-to-function pointer cast.
#define SYM(lib, field, name)                     \
    do {                                          \
        void *p_ = dlsym(lib, name);              \
        if (p_) memcpy(&(field), &p_, sizeof p_); \
    } while (0)

@implementation VTNvml {
    VTNvFns _f;
    VTNvDev _devs[VT_NVML_MAX_DEVS];
    NSMutableArray<NSString *> *_names;
    unsigned long long _lastPutilTs[VT_NVML_MAX_DEVS];
}

static const char *strip(const char *s, const char *prefix) {
    size_t n = strlen(prefix);
    return strncmp(s, prefix, n) == 0 ? s + n : s;
}

+ (instancetype)open {
    // A library that found a GPU stays loaded for the life of the process.
    // As in Zig, one that finds none is shut down and unloaded: on a host
    // with NVIDIA's userspace but no NVIDIA GPU, nvmlInit's ~18 MiB would
    // otherwise stay resident in the daemon.
    // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
    // first, which stays mapped after dlclose (as Zig)
    if (access("/proc/driver/nvidia/version", F_OK) != 0) return nil;
    void *lib = dlopen("libnvidia-ml.so.1", RTLD_LAZY);
    if (!lib) return nil;
    VTNvml *nv = [self openLib:lib];
    if (!nv) {
        VTNvRet (*shutdown)(void) = NULL;
        SYM(lib, shutdown, "nvmlShutdown");
        if (shutdown) shutdown(); // NOT_INITIALIZED when nvmlInit failed
        dlclose(lib);
    }
    return nv;
}

+ (instancetype)openLib:(void *)lib {
    VTNvFns f;
    memset(&f, 0, sizeof f);
    SYM(lib, f.init, "nvmlInit_v2");
    SYM(lib, f.count, "nvmlDeviceGetCount_v2");
    SYM(lib, f.handle, "nvmlDeviceGetHandleByIndex_v2");
    if (!f.init || !f.count || !f.handle) return nil;
    SYM(lib, f.name, "nvmlDeviceGetName");
    SYM(lib, f.util, "nvmlDeviceGetUtilizationRates");
    SYM(lib, f.mem, "nvmlDeviceGetMemoryInfo");
    SYM(lib, f.power, "nvmlDeviceGetPowerUsage");
    SYM(lib, f.limit, "nvmlDeviceGetEnforcedPowerLimit");
    SYM(lib, f.temp, "nvmlDeviceGetTemperature");
    SYM(lib, f.clock, "nvmlDeviceGetClockInfo");
    SYM(lib, f.reasons, "nvmlDeviceGetCurrentClocksEventReasons");
    if (!f.reasons) SYM(lib, f.reasons, "nvmlDeviceGetCurrentClocksThrottleReasons");
    SYM(lib, f.fan, "nvmlDeviceGetFanSpeed");
    SYM(lib, f.pstate, "nvmlDeviceGetPerformanceState");
    SYM(lib, f.compute, "nvmlDeviceGetComputeRunningProcesses_v3");
    if (!f.compute) SYM(lib, f.compute, "nvmlDeviceGetComputeRunningProcesses_v2");
    SYM(lib, f.graphics, "nvmlDeviceGetGraphicsRunningProcesses_v3");
    if (!f.graphics) SYM(lib, f.graphics, "nvmlDeviceGetGraphicsRunningProcesses_v2");
    SYM(lib, f.putil, "nvmlDeviceGetProcessUtilization");
    if (f.init() != 0) return nil;
    unsigned count = 0;
    if (f.count(&count) != 0) return nil;
    VTNvml *nv = [[VTNvml alloc] init];
    nv->_f = f;
    nv->_names = [NSMutableArray array];
    for (unsigned i = 0; i < count && nv->_names.count < VT_NVML_MAX_DEVS; i++) {
        VTNvDev h = NULL;
        if (f.handle(i, &h) != 0) continue;
        nv->_devs[nv->_names.count] = h;
        char buf[96] = {0};
        const char *name = "NVIDIA GPU";
        if (f.name && f.name(h, buf, sizeof buf - 1) == 0) name = buf;
        name = strip(strip(name, "NVIDIA "), "GeForce ");
        // Zig keeps 63 bytes, cut on a UTF-8 boundary
        size_t nl = vt_utf8_prefix(name, strlen(name), 63);
        [nv->_names addObject:VTString(name, nl)];
    }
    return nv->_names.count ? nv : nil;
}

- (NSUInteger)count {
    return _names.count;
}

- (NSString *)nameAt:(NSUInteger)i {
    return _names[i];
}

- (void)read:(NSUInteger)i slow:(BOOL)slow into:(VTNvmlStats *)s {
    memset(s, 0, sizeof *s);
    if (i >= _names.count) return;
    VTNvDev h = _devs[i];
    const VTNvFns *f = &_f;
    if (f->util) {
        VTNvUtil u;
        if (f->util(h, &u) == 0) {
            s->hasUtil = YES;
            s->util = u.gpu;
            s->memUtil = u.memory;
        }
    }
    if (f->mem) {
        VTNvMem m;
        if (f->mem(h, &m) == 0) {
            s->hasMem = YES;
            s->memUsed = m.used;
            s->memTotal = m.total;
        }
    }
    unsigned x = 0;
    if (f->power && f->power(h, &x) == 0) {
        s->hasPower = YES;
        s->powerW = (double)x / 1000;
    }
    if (slow && f->limit && f->limit(h, &x) == 0) {
        s->hasLimit = YES;
        s->limitW = (double)x / 1000;
    }
    if (f->temp && f->temp(h, 0, &x) == 0) {
        s->hasTemp = YES;
        s->temp = x;
    }
    if (f->clock) {
        if (f->clock(h, 1, &x) == 0) { // NVML_CLOCK_SM
            s->hasSm = YES;
            s->smMHz = x;
        }
        if (f->clock(h, 2, &x) == 0) { // NVML_CLOCK_MEM
            s->hasMemClk = YES;
            s->memMHz = x;
        }
    }
    if (f->reasons) {
        unsigned long long r = 0;
        if (f->reasons(h, &r) == 0) {
            s->hasReasons = YES;
            s->reasons = r;
        }
    }
    if (slow) {
        if (f->fan && f->fan(h, &x) == 0) {
            s->hasFan = YES;
            s->fan = x;
        }
        int p = 0;
        if (f->pstate && f->pstate(h, &p) == 0) {
            s->hasPstate = YES;
            s->pstate = p;
        }
    }
}

- (size_t)processes:(NSUInteger)i into:(VTNvmlProc *)out capacity:(size_t)cap {
    if (i >= _names.count) return 0;
    size_t n = 0;
    VTNvRet (*fs[2])(VTNvDev, unsigned *, VTNvmlProc *) = {_f.compute, _f.graphics};
    for (int k = 0; k < 2; k++) {
        if (!fs[k] || cap - n == 0) continue;
        unsigned cnt = (unsigned)(cap - n);
        // the driver reports the count it wrote; never trust it past cap
        if (fs[k](_devs[i], &cnt, out + n) == 0) n += cnt <= cap - n ? cnt : cap - n;
    }
    return n;
}

- (size_t)processUtil:(NSUInteger)i into:(VTNvmlProcUtil *)out capacity:(size_t)cap {
    if (!_f.putil || cap == 0 || i >= _names.count) return 0;
    unsigned cnt = (unsigned)cap;
    if (_f.putil(_devs[i], out, &cnt, _lastPutilTs[i]) != 0) return 0;
    if (cnt > cap) cnt = (unsigned)cap;
    unsigned long long newest = _lastPutilTs[i];
    for (unsigned k = 0; k < cnt; k++)
        if (out[k].timestamp > newest) newest = out[k].timestamp;
    _lastPutilTs[i] = newest;
    return cnt;
}

+ (size_t)pageOutInitMemory {
    // read whole (Zig reads only the first 64 KiB of the map)
    NSData *maps = VTReadFile(@"/proc/self/maps", (size_t)64 << 20, NULL);
    if (!maps) return 0;
    size_t total = 0;
    BOOL prevNv = NO;
    const char *p = maps.bytes, *end = p + maps.length;
    while (p < end) {
        const char *nl = memchr(p, '\n', (size_t)(end - p));
        const char *le = nl ? nl : end;
        // fields: range perms offset dev inode [path]
        const char *tok[6] = {0};
        size_t tl[6] = {0};
        int nt = 0;
        const char *q = p;
        while (q < le && nt < 6) {
            while (q < le && *q == ' ') q++;
            if (q >= le) break;
            const char *s = q;
            while (q < le && *q != ' ') q++;
            tok[nt] = s;
            tl[nt] = (size_t)(q - s);
            nt++;
        }
        p = nl ? nl + 1 : end;
        if (nt == 0) continue;
        const char *path = nt >= 6 ? tok[5] : "";
        size_t pl = nt >= 6 ? (size_t)(le - tok[5]) : 0;
        char range[64];
        if (tl[0] >= sizeof range) {
            prevNv = NO;
            continue;
        }
        memcpy(range, tok[0], tl[0]);
        range[tl[0]] = 0;
        char *dash = strchr(range, '-'), *e1, *e2;
        if (!dash) continue;
        *dash = 0;
        unsigned long long lo = strtoull(range, &e1, 16), hi = strtoull(dash + 1, &e2, 16);
        if (*e1 || *e2 || hi < lo) continue;
        if (pl == 0 && prevNv && hi - lo >= (1u << 20)) {
            if (madvise((void *)(uintptr_t)lo, (size_t)(hi - lo), 21 /* MADV_PAGEOUT */) == 0) total += (size_t)(hi - lo);
        }
        prevNv = pl && (memmem(path, pl, "libnvidia-ml", 12) || memmem(path, pl, "libcuda", 7));
    }
    return total;
}

@end

/* NVML through dlopen (port of nvml.zig). */
#include "nvml.h"

#ifdef __linux__
#include <dlfcn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

typedef int ret_t;
typedef void *dev_t_;
typedef struct {
    unsigned gpu, memory;
} util_t;
typedef struct {
    unsigned long long total, free, used;
} mem_t;

typedef struct {
    ret_t (*init)(void);
    ret_t (*count)(unsigned *);
    ret_t (*handle)(unsigned, dev_t_ *);
    ret_t (*name)(dev_t_, char *, unsigned);
    ret_t (*util)(dev_t_, util_t *);
    ret_t (*mem)(dev_t_, mem_t *);
    ret_t (*power)(dev_t_, unsigned *);
    ret_t (*limit)(dev_t_, unsigned *);
    ret_t (*temp)(dev_t_, int, unsigned *);
    ret_t (*clock)(dev_t_, int, unsigned *);
    ret_t (*reasons)(dev_t_, unsigned long long *);
    ret_t (*fan)(dev_t_, unsigned *);
    ret_t (*pstate)(dev_t_, int *);
    ret_t (*compute)(dev_t_, unsigned *, nvml_proc_t *);
    ret_t (*graphics)(dev_t_, unsigned *, nvml_proc_t *);
    ret_t (*putil)(dev_t_, nvml_putil_t *, unsigned *, unsigned long long);
} fns_t;

struct nvml {
    void *lib;
    fns_t f;
    dev_t_ devs[NVML_MAX_DEVS];
    char names[NVML_MAX_DEVS][64];
    size_t n;
    unsigned long long last_putil_ts[NVML_MAX_DEVS];
};

/* dlsym returns void*; converting through memcpy avoids the object/function
 * pointer cast that -Wpedantic dislikes. */
#define SYM(lib, field, name)                       \
    do {                                            \
        void *p_ = dlsym(lib, name);                \
        if (p_) memcpy(&(field), &p_, sizeof p_);   \
    } while (0)

static const char *strip(const char *s, const char *prefix) {
    return starts_with(s, prefix) ? s + strlen(prefix) : s;
}

static nvml_t *load_from(void *lib);

/* A library that found a GPU stays loaded for the life of the process.
 * As in Zig, one that finds none is shut down and unloaded: on a host with
 * NVIDIA's userspace but no NVIDIA GPU, nvmlInit's ~18 MiB would otherwise
 * stay resident in the daemon. */
nvml_t *nvml_load(void) {
    /* no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
     * first, which stays mapped after dlclose (as Zig) */
    if (access("/proc/driver/nvidia/version", F_OK) != 0) return NULL;
    void *lib = dlopen("libnvidia-ml.so.1", RTLD_LAZY);
    if (!lib) return NULL;
    nvml_t *nv = load_from(lib);
    if (!nv) {
        ret_t (*shutdown)(void) = NULL;
        SYM(lib, shutdown, "nvmlShutdown");
        if (shutdown) shutdown(); /* NOT_INITIALIZED when nvmlInit failed */
        dlclose(lib);
    }
    return nv;
}

static nvml_t *load_from(void *lib) {
    fns_t f;
    memset(&f, 0, sizeof f);
    SYM(lib, f.init, "nvmlInit_v2");
    SYM(lib, f.count, "nvmlDeviceGetCount_v2");
    SYM(lib, f.handle, "nvmlDeviceGetHandleByIndex_v2");
    if (!f.init || !f.count || !f.handle) return NULL;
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
    if (f.init() != 0) return NULL;
    unsigned count = 0;
    if (f.count(&count) != 0) return NULL;
    nvml_t *nv = xcalloc(1, sizeof *nv);
    nv->lib = lib;
    nv->f = f;
    for (unsigned i = 0; i < count && nv->n < NVML_MAX_DEVS; i++) {
        dev_t_ h = NULL;
        if (f.handle(i, &h) != 0) continue;
        nv->devs[nv->n] = h;
        char buf[96] = {0};
        const char *name = "NVIDIA GPU";
        if (f.name && f.name(h, buf, sizeof buf - 1) == 0) name = buf;
        name = strip(strip(name, "NVIDIA "), "GeForce ");
        size_t nl = utf8_prefix(name, strlen(name), sizeof nv->names[0] - 1);
        memcpy(nv->names[nv->n], name, nl);
        nv->names[nv->n][nl] = 0;
        nv->n++;
    }
    if (nv->n == 0) {
        free(nv);
        return NULL;
    }
    return nv;
}

void nvml_free(nvml_t *nv) { free(nv); }
size_t nvml_count(const nvml_t *nv) { return nv ? nv->n : 0; }
const char *nvml_name(const nvml_t *nv, size_t i) { return nv->names[i]; }

void nvml_read(nvml_t *nv, size_t i, bool slow, nvml_stats_t *s) {
    memset(s, 0, sizeof *s);
    dev_t_ h = nv->devs[i];
    const fns_t *f = &nv->f;
    if (f->util) {
        util_t u;
        if (f->util(h, &u) == 0) {
            s->has_util = true;
            s->util = u.gpu;
            s->mem_util = u.memory;
        }
    }
    if (f->mem) {
        mem_t m;
        if (f->mem(h, &m) == 0) {
            s->has_mem = true;
            s->mem_used = m.used;
            s->mem_total = m.total;
        }
    }
    unsigned x = 0;
    if (f->power && f->power(h, &x) == 0) {
        s->has_power = true;
        s->power_w = (double)x / 1000;
    }
    if (slow && f->limit && f->limit(h, &x) == 0) {
        s->has_limit = true;
        s->limit_w = (double)x / 1000;
    }
    if (f->temp && f->temp(h, 0, &x) == 0) {
        s->has_temp = true;
        s->temp = x;
    }
    if (f->clock) {
        if (f->clock(h, 1, &x) == 0) { /* NVML_CLOCK_SM */
            s->has_sm = true;
            s->sm_mhz = x;
        }
        if (f->clock(h, 2, &x) == 0) { /* NVML_CLOCK_MEM */
            s->has_memclk = true;
            s->mem_mhz = x;
        }
    }
    if (f->reasons) {
        unsigned long long r = 0;
        if (f->reasons(h, &r) == 0) {
            s->has_reasons = true;
            s->reasons = r;
        }
    }
    if (slow) {
        if (f->fan && f->fan(h, &x) == 0) {
            s->has_fan = true;
            s->fan = x;
        }
        int p = 0;
        if (f->pstate && f->pstate(h, &p) == 0) {
            s->has_pstate = true;
            s->pstate = p;
        }
    }
}

size_t nvml_processes(nvml_t *nv, size_t i, nvml_proc_t *out, size_t cap) {
    size_t n = 0;
    ret_t (*fs[2])(dev_t_, unsigned *, nvml_proc_t *) = {nv->f.compute, nv->f.graphics};
    for (int k = 0; k < 2; k++) {
        if (!fs[k] || cap - n == 0) continue;
        unsigned cnt = (unsigned)(cap - n);
        /* the driver reports the count it wrote; never trust it past cap */
        if (fs[k](nv->devs[i], &cnt, out + n) == 0) n += cnt <= cap - n ? cnt : cap - n;
    }
    return n;
}

size_t nvml_process_util(nvml_t *nv, size_t i, nvml_putil_t *out, size_t cap) {
    if (!nv->f.putil || cap == 0) return 0;
    unsigned cnt = (unsigned)cap;
    if (nv->f.putil(nv->devs[i], out, &cnt, nv->last_putil_ts[i]) != 0) return 0;
    if (cnt > cap) cnt = (unsigned)cap;
    unsigned long long newest = nv->last_putil_ts[i];
    for (unsigned k = 0; k < cnt; k++)
        if (out[k].timestamp > newest) newest = out[k].timestamp;
    nv->last_putil_ts[i] = newest;
    return cnt;
}

size_t nvml_page_out_init_memory(void) {
    buf_t maps = {0};
    if (read_file("/proc/self/maps", (size_t)64 << 20, &maps)) {
        buf_free(&maps);
        return 0;
    }
    size_t total = 0;
    bool prev_nv = false;
    const char *p = (const char *)maps.p, *end = p + maps.len;
    while (p < end) {
        const char *nl = memchr(p, '\n', (size_t)(end - p));
        const char *le = nl ? nl : end;
        /* fields: range perms offset dev inode [path] */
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
            prev_nv = false;
            continue;
        }
        memcpy(range, tok[0], tl[0]);
        range[tl[0]] = 0;
        char *dash = strchr(range, '-'), *e1, *e2;
        if (!dash) continue;
        *dash = 0;
        unsigned long long lo = strtoull(range, &e1, 16), hi = strtoull(dash + 1, &e2, 16);
        if (*e1 || *e2 || hi < lo) continue;
        if (pl == 0 && prev_nv && hi - lo >= (1u << 20)) {
            if (madvise((void *)(uintptr_t)lo, (size_t)(hi - lo), 21 /* MADV_PAGEOUT */) == 0) total += (size_t)(hi - lo);
        }
        prev_nv = (pl && (memmem(path, pl, "libnvidia-ml", 12) || memmem(path, pl, "libcuda", 7)));
    }
    buf_free(&maps);
    return total;
}

#else

nvml_t *nvml_load(void) { return NULL; }
void nvml_free(nvml_t *nv) { (void)nv; }
size_t nvml_count(const nvml_t *nv) { return 0; }
const char *nvml_name(const nvml_t *nv, size_t i) { return ""; }
void nvml_read(nvml_t *nv, size_t i, bool slow, nvml_stats_t *s) { (void)s; }
size_t nvml_processes(nvml_t *nv, size_t i, nvml_proc_t *out, size_t cap) { return 0; }
size_t nvml_process_util(nvml_t *nv, size_t i, nvml_putil_t *out, size_t cap) { return 0; }
size_t nvml_page_out_init_memory(void) { return 0; }

#endif

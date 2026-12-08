// macOS helpers for the Go collector (see macos_darwin.h).
#include "macos_darwin.h"

#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <dlfcn.h>
#include <libproc.h>
#include <mach/mach.h>
#include <math.h>
#include <net/if.h>
#include <notify.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <sys/time.h>

int vg_sysctl_u64(const char *name, uint64_t *out) {
    uint64_t v = 0;
    size_t len = sizeof v;
    if (sysctlbyname(name, &v, &len, NULL, 0) != 0) return -1;
    // 32-bit values land in the low half (little-endian)
    *out = len == 4 ? (uint32_t)v : v;
    return 0;
}

int vg_sysctl_str(const char *name, char *buf, int cap) {
    size_t len = (size_t)cap;
    if (sysctlbyname(name, buf, &len, NULL, 0) != 0 || len == 0) return -1;
    buf[cap - 1] = 0;
    return 0;
}

// mach_host_self() returns a send right each call: take it once
static mach_port_t host_port(void) {
    static mach_port_t p;
    if (!p) p = mach_host_self();
    return p;
}

int vg_cpu_ticks(uint32_t *out, int max_cores) {
    natural_t ncpu = 0;
    processor_info_array_t info = NULL;
    mach_msg_type_number_t cnt = 0;
    if (host_processor_info(host_port(), PROCESSOR_CPU_LOAD_INFO, &ncpu, &info, &cnt) != KERN_SUCCESS) return -1;
    int n = (int)ncpu < max_cores ? (int)ncpu : max_cores;
    // user, system, idle, nice
    for (int i = 0; i < n; i++)
        for (int k = 0; k < 4; k++) out[i * 4 + k] = (uint32_t)info[i * CPU_STATE_MAX + k];
    vm_deallocate(mach_task_self(), (vm_address_t)info, cnt * sizeof(integer_t));
    return n;
}

int vg_vm_stats(vg_vm *o) {
    vm_statistics64_data_t vm;
    mach_msg_type_number_t cnt = HOST_VM_INFO64_COUNT;
    if (host_statistics64(host_port(), HOST_VM_INFO64, (host_info64_t)&vm, &cnt) != KERN_SUCCESS) return -1;
    o->internal = vm.internal_page_count;
    o->purgeable = vm.purgeable_count;
    o->wire = vm.wire_count;
    o->compressor = vm.compressor_page_count;
    o->external = vm.external_page_count;
    o->free_ = vm.free_count;
    o->speculative = vm.speculative_count;
    o->swapins = vm.swapins;
    o->swapouts = vm.swapouts;
    o->pageins = vm.pageins;
    return 0;
}

int vg_swap(uint64_t *total, uint64_t *used) {
    struct xsw_usage xs;
    size_t len = sizeof xs;
    if (sysctlbyname("vm.swapusage", &xs, &len, NULL, 0) != 0) return -1;
    *total = xs.xsu_total;
    *used = xs.xsu_used;
    return 0;
}

int vg_loadavg(double *out) { return getloadavg(out, 3) == 3 ? 0 : -1; }

int64_t vg_boottime(void) {
    struct timeval tv = {0};
    size_t len = sizeof tv;
    if (sysctlbyname("kern.boottime", &tv, &len, NULL, 0) != 0) return 0;
    return tv.tv_sec;
}

int vg_ifname(uint32_t index, char *buf) { return if_indextoname(index, buf) ? 0 : -1; }

long vg_iflist2(void *buf, long cap, long *need) {
    int mib[6] = {CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0};
    size_t n = 0;
    if (sysctl(mib, 6, NULL, &n, NULL, 0) == 0) *need = (long)n;
    size_t len = (size_t)cap;
    if (sysctl(mib, 6, buf, &len, NULL, 0) != 0) return -1;
    return (long)len;
}

static void cf_cstr(CFTypeRef s, char *buf, int cap) {
    buf[0] = 0;
    if (!s || CFGetTypeID(s) != CFStringGetTypeID()) return;
    if (!CFStringGetCString((CFStringRef)s, buf, cap, kCFStringEncodingUTF8)) buf[0] = 0;
}

static int cf_i64(CFTypeRef v, int64_t *out) {
    if (!v) return -1;
    CFTypeID t = CFGetTypeID(v);
    if (t == CFBooleanGetTypeID()) {
        *out = CFBooleanGetValue((CFBooleanRef)v) ? 1 : 0;
        return 0;
    }
    if (t != CFNumberGetTypeID()) return -1;
    return CFNumberGetValue((CFNumberRef)v, kCFNumberSInt64Type, out) ? 0 : -1;
}

static int dict_i64(CFDictionaryRef d, const char *key, int64_t *out) {
    CFStringRef k = CFStringCreateWithCString(NULL, key, kCFStringEncodingUTF8);
    int r = cf_i64(CFDictionaryGetValue(d, k), out);
    CFRelease(k);
    return r;
}

static CFTypeRef reg_prop(io_object_t o, const char *key) {
    CFStringRef k = CFStringCreateWithCString(NULL, key, kCFStringEncodingUTF8);
    CFTypeRef p = IORegistryEntryCreateCFProperty(o, k, NULL, 0);
    CFRelease(k);
    return p;
}

int vg_sc_ifaces(char *buf, int cap) {
    buf[0] = 0;
    // loaded once, not at every 60 s scan
    static void *h;
    if (!h) h = dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", RTLD_LAZY);
    if (!h) return -1;
    CFArrayRef (*copyAll)(void) = (CFArrayRef(*)(void))dlsym(h, "SCNetworkInterfaceCopyAll");
    CFStringRef (*bsdName)(const void *) = (CFStringRef(*)(const void *))dlsym(h, "SCNetworkInterfaceGetBSDName");
    CFStringRef (*ifType)(const void *) = (CFStringRef(*)(const void *))dlsym(h, "SCNetworkInterfaceGetInterfaceType");
    if (!copyAll || !bsdName || !ifType) return -1;
    CFArrayRef all = copyAll();
    if (!all) return -1;
    int used = 0;
    CFIndex n = CFArrayGetCount(all);
    for (CFIndex i = 0; i < n; i++) {
        const void *ifc = CFArrayGetValueAtIndex(all, i);
        if (!ifc) continue;
        char bsd[32], ty[32];
        cf_cstr(bsdName(ifc), bsd, sizeof bsd);
        cf_cstr(ifType(ifc), ty, sizeof ty);
        if (!bsd[0]) continue;
        const char *kind = strcmp(ty, "IEEE80211") == 0 ? "wifi" : strcmp(ty, "Ethernet") == 0 ? "ether" : NULL;
        if (!kind) continue;
        int k = snprintf(buf + used, (size_t)(cap - used), "%s:%s\n", kind, bsd);
        if (k < 0 || k >= cap - used) break;
        used += k;
    }
    CFRelease(all);
    return used;
}

uint32_t vg_service(const char *cls) { return IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching(cls)); }

void vg_obj_release(uint32_t obj) {
    if (obj) IOObjectRelease(obj);
}

int vg_disk_stats(uint32_t obj, uint64_t *out) {
    CFTypeRef p = reg_prop(obj, "Statistics");
    if (!p) return -1;
    int r = -1;
    if (CFGetTypeID(p) == CFDictionaryGetTypeID()) {
        int64_t v[4] = {0, 0, 0, 0};
        dict_i64(p, "Bytes (Read)", &v[0]);
        dict_i64(p, "Bytes (Write)", &v[1]);
        dict_i64(p, "Total Time (Read)", &v[2]);
        dict_i64(p, "Total Time (Write)", &v[3]);
        for (int i = 0; i < 4; i++)
            if (v[i] < 0) v[i] = 0;
        out[0] = (uint64_t)v[0];
        out[1] = (uint64_t)v[1];
        // saturating, as Zig's `+|`
        uint64_t t = (uint64_t)v[2] + (uint64_t)v[3];
        out[2] = t < (uint64_t)v[2] ? UINT64_MAX : t;
        r = 0;
    }
    CFRelease(p);
    return r;
}

static int is_virtual(io_object_t obj) {
    CFStringRef k = CFStringCreateWithCString(NULL, "Protocol Characteristics", kCFStringEncodingUTF8);
    CFTypeRef pc = IORegistryEntrySearchCFProperty(obj, kIOServicePlane, k, NULL, kIORegistryIterateRecursively | kIORegistryIterateParents);
    CFRelease(k);
    if (!pc) return 0;
    int r = 0;
    if (CFGetTypeID(pc) == CFDictionaryGetTypeID()) {
        CFStringRef pk = CFStringCreateWithCString(NULL, "Physical Interconnect", kCFStringEncodingUTF8);
        char b[64];
        cf_cstr(CFDictionaryGetValue(pc, pk), b, sizeof b);
        CFRelease(pk);
        r = strcmp(b, "Virtual Interface") == 0;
    }
    CFRelease(pc);
    return r;
}

int vg_disk_scan(uint32_t *objs, char *names, int name_cap, int max) {
    io_iterator_t it = 0;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOBlockStorageDriver"), &it) != KERN_SUCCESS) return 0;
    int n = 0;
    io_object_t obj;
    while ((obj = IOIteratorNext(it)) != 0) {
        char nm[32] = {0};
        io_object_t child = 0;
        if (IORegistryEntryGetChildEntry(obj, kIOServicePlane, &child) == KERN_SUCCESS) {
            CFTypeRef p = reg_prop(child, "BSD Name");
            if (p) {
                cf_cstr(p, nm, sizeof nm);
                CFRelease(p);
            }
            IOObjectRelease(child);
        }
        uint64_t st[3];
        // physical disks only: skip disk images and idle readers
        if (!nm[0] || n == max || is_virtual(obj) || vg_disk_stats(obj, st) != 0 || (st[0] == 0 && st[1] == 0)) {
            IOObjectRelease(obj);
            continue;
        }
        objs[n] = obj;
        strncpy(names + n * name_cap, nm, (size_t)name_cap - 1);
        names[n * name_cap + name_cap - 1] = 0;
        n++;
    }
    IOObjectRelease(it);
    return n;
}

int vg_battery(uint32_t obj, int64_t *sysload, int64_t *cur, int64_t *max, int64_t *ext) {
    int flags = 0;
    CFTypeRef t = reg_prop(obj, "PowerTelemetryData");
    if (t) {
        if (CFGetTypeID(t) == CFDictionaryGetTypeID() && dict_i64(t, "SystemLoad", sysload) == 0) flags |= 1;
        CFRelease(t);
    }
    CFTypeRef c = reg_prop(obj, "CurrentCapacity"), m = reg_prop(obj, "MaxCapacity"), e = reg_prop(obj, "ExternalConnected");
    if (cf_i64(c, cur) == 0 && cf_i64(m, max) == 0) flags |= 2;
    if (cf_i64(e, ext) == 0) flags |= 4;
    if (c) CFRelease(c);
    if (m) CFRelease(m);
    if (e) CFRelease(e);
    return flags;
}

int vg_agx_mem(uint32_t obj, int64_t *used, int64_t *alloc) {
    CFTypeRef ps = reg_prop(obj, "PerformanceStatistics");
    if (!ps) return -1;
    int r = -1;
    if (CFGetTypeID(ps) == CFDictionaryGetTypeID() && dict_i64(ps, "In use system memory", used) == 0 &&
        dict_i64(ps, "Alloc system memory", alloc) == 0)
        r = 0;
    CFRelease(ps);
    return r;
}

// ------------------------------------------------------------ SMC

typedef struct {
    uint32_t key;
    uint8_t vers[8];
    uint8_t plimit[16];
    uint32_t info_size;
    uint32_t info_type;
    uint8_t info_attr;
    uint8_t pad0[3];
    uint8_t result;
    uint8_t status;
    uint8_t data8;
    uint8_t pad1;
    uint32_t data32;
    uint8_t bytes[32];
} smc_key_data;
_Static_assert(sizeof(smc_key_data) == 80, "SMCKeyData_t must be 80 bytes");

int vg_smc_open(uint32_t *conn) {
    io_iterator_t it = 0;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("AppleSMC"), &it) != KERN_SUCCESS) return -1;
    int r = -1;
    io_object_t o;
    while ((o = IOIteratorNext(it)) != 0) {
        io_name_t nb;
        int match = IORegistryEntryGetName(o, nb) == KERN_SUCCESS && strcmp(nb, "AppleSMCKeysEndpoint") == 0;
        if (match) {
            io_connect_t c = 0;
            if (IOServiceOpen(o, mach_task_self(), 0, &c) == KERN_SUCCESS) {
                *conn = c;
                r = 0;
            }
            IOObjectRelease(o);
            break;
        }
        IOObjectRelease(o);
    }
    IOObjectRelease(it);
    return r;
}

void vg_smc_close(uint32_t conn) { IOServiceClose(conn); }

static int smc_call(uint32_t conn, const smc_key_data *in, smc_key_data *out) {
    memset(out, 0, sizeof *out);
    size_t sz = sizeof *out;
    if (IOConnectCallStructMethod(conn, 2, in, sizeof *in, out, &sz) != KERN_SUCCESS) return -1;
    return out->result == 0 ? 0 : -1;
}

int vg_smc_keyinfo(uint32_t conn, uint32_t key, uint32_t *size, uint32_t *type) {
    smc_key_data in = {0}, out;
    in.key = key;
    in.data8 = 9;
    if (smc_call(conn, &in, &out) != 0) return -1;
    *size = out.info_size;
    *type = out.info_type;
    return 0;
}

int vg_smc_float(uint32_t conn, uint32_t key, uint32_t size, uint32_t type, float *v) {
    if (size != 4 || type != ('f' << 24 | 'l' << 16 | 't' << 8 | ' ')) return -1;
    smc_key_data in = {0}, out;
    in.key = key;
    in.info_size = size;
    in.info_type = type;
    in.data8 = 5;
    if (smc_call(conn, &in, &out) != 0) return -1;
    float f;
    memcpy(&f, out.bytes, 4);
    if (!isfinite(f)) return -1;
    *v = f;
    return 0;
}

// ------------------------------------------------------------ IOReport

typedef struct {
    CFDictionaryRef (*copyChannelsInGroup)(CFStringRef, CFStringRef, uint64_t, uint64_t, uint64_t);
    void (*mergeChannels)(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
    void *(*createSubscription)(void *, CFMutableDictionaryRef, CFMutableDictionaryRef *, uint64_t, CFTypeRef);
    CFDictionaryRef (*createSamples)(void *, CFMutableDictionaryRef, CFTypeRef);
    CFDictionaryRef (*createSamplesDelta)(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
    CFStringRef (*getGroup)(CFDictionaryRef);
    CFStringRef (*getName)(CFDictionaryRef);
    CFStringRef (*getUnit)(CFDictionaryRef);
    int64_t (*simpleInt)(CFDictionaryRef, int32_t);
    int32_t (*stateCount)(CFDictionaryRef);
    CFStringRef (*stateName)(CFDictionaryRef, int32_t);
    int64_t (*stateRes)(CFDictionaryRef, int32_t);
    void *sub;
    CFMutableDictionaryRef chans;
    CFStringRef k_channels;
} ior_t;

static int want_channel(const char *n) {
    if (strstr(n, "DTL")) return 0;
    return strcmp(n, "CPU Energy") == 0 || strcmp(n, "GPU Energy") == 0 || strcmp(n, "GPUPH") == 0 ||
           strncmp(n, "ANE", 3) == 0 || strncmp(n, "DRAM", 4) == 0 || strcmp(n, "GPU0") == 0;
}

#define SYM(f, name)                                  \
    do {                                              \
        *(void **)&r->f = dlsym(h, name);             \
        if (!r->f) {                                  \
            free(r);                                  \
            return NULL;                              \
        }                                             \
    } while (0)

void *vg_ior_open(void) {
    void *h = dlopen("/usr/lib/libIOReport.dylib", RTLD_LAZY);
    if (!h) return NULL;
    ior_t *r = calloc(1, sizeof *r);
    if (!r) return NULL;
    SYM(copyChannelsInGroup, "IOReportCopyChannelsInGroup");
    SYM(mergeChannels, "IOReportMergeChannels");
    SYM(createSubscription, "IOReportCreateSubscription");
    SYM(createSamples, "IOReportCreateSamples");
    SYM(createSamplesDelta, "IOReportCreateSamplesDelta");
    SYM(getGroup, "IOReportChannelGetGroup");
    SYM(getName, "IOReportChannelGetChannelName");
    SYM(getUnit, "IOReportChannelGetUnitLabel");
    SYM(simpleInt, "IOReportSimpleGetIntegerValue");
    SYM(stateCount, "IOReportStateGetCount");
    SYM(stateName, "IOReportStateGetNameForIndex");
    SYM(stateRes, "IOReportStateGetResidency");
    const char *groups[2][2] = {{"Energy Model", NULL}, {"GPU Stats", "GPU Performance States"}};
    CFMutableDictionaryRef all = NULL;
    for (int g = 0; g < 2; g++) {
        CFStringRef gs = CFStringCreateWithCString(NULL, groups[g][0], kCFStringEncodingUTF8);
        CFStringRef ss = groups[g][1] ? CFStringCreateWithCString(NULL, groups[g][1], kCFStringEncodingUTF8) : NULL;
        CFDictionaryRef ch = r->copyChannelsInGroup(gs, ss, 0, 0, 0);
        CFRelease(gs);
        if (ss) CFRelease(ss);
        if (!ch) continue;
        if (!all)
            all = CFDictionaryCreateMutableCopy(NULL, CFDictionaryGetCount(ch), ch);
        else
            r->mergeChannels(all, ch, NULL);
        CFRelease(ch);
    }
    if (!all) {
        free(r);
        return NULL;
    }
    r->k_channels = CFStringCreateWithCString(NULL, "IOReportChannels", kCFStringEncodingUTF8);
    // subscribe only to the channels we read: sampling cost scales with the
    // channel count (~180 on an M1 Pro, mostly per-state "DTL" ones)
    CFMutableDictionaryRef ch = CFDictionaryCreateMutableCopy(NULL, 0, all);
    CFArrayRef arr = ch ? CFDictionaryGetValue(all, r->k_channels) : NULL;
    if (arr && CFGetTypeID(arr) == CFArrayGetTypeID()) {
        CFMutableArrayRef keep = CFArrayCreateMutable(NULL, 0, &kCFTypeArrayCallBacks);
        CFIndex n = CFArrayGetCount(arr);
        for (CFIndex i = 0; i < n; i++) {
            CFDictionaryRef it = CFArrayGetValueAtIndex(arr, i);
            if (!it) continue;
            char nb[64];
            cf_cstr(r->getName(it), nb, sizeof nb);
            if (want_channel(nb)) CFArrayAppendValue(keep, it);
        }
        CFDictionarySetValue(ch, r->k_channels, keep);
        CFRelease(keep);
    }
    CFRelease(all);
    if (!ch) {
        CFRelease(r->k_channels);
        free(r);
        return NULL;
    }
    CFMutableDictionaryRef subbed = NULL;
    r->sub = r->createSubscription(NULL, ch, &subbed, 0, NULL);
    if (subbed) CFRelease(subbed);
    if (!r->sub) {
        CFRelease(ch);
        CFRelease(r->k_channels);
        free(r);
        return NULL;
    }
    r->chans = ch;
    return r;
}

void *vg_ior_sample(void *p) {
    ior_t *r = p;
    return (void *)r->createSamples(r->sub, r->chans, NULL);
}

void vg_cf_release(void *cf) {
    if (cf) CFRelease(cf);
}

static double energy_j(double v, const char *unit) {
    if (strcmp(unit, "mJ") == 0) return v / 1e3;
    if (strcmp(unit, "uJ") == 0) return v / 1e6;
    if (strcmp(unit, "nJ") == 0) return v / 1e9;
    return v / 1e3;
}

int vg_ior_delta(void *p, void *prev, void *cur, double *out) {
    ior_t *r = p;
    CFDictionaryRef delta = r->createSamplesDelta(prev, cur, NULL);
    if (!delta) return -1;
    CFArrayRef arr = CFDictionaryGetValue(delta, r->k_channels);
    if (!arr) {
        CFRelease(delta);
        return -1;
    }
    double cpu = 0, gpu = 0, ane = 0, dram = 0, busy = 0, all = 0, gpu0 = 0;
    int have_gpu = 0;
    CFIndex n = CFArrayGetCount(arr);
    for (CFIndex i = 0; i < n; i++) {
        CFDictionaryRef it = CFArrayGetValueAtIndex(arr, i);
        if (!it) continue;
        char grp[32], name[64];
        cf_cstr(r->getGroup(it), grp, sizeof grp);
        cf_cstr(r->getName(it), name, sizeof name);
        if (strcmp(grp, "Energy Model") == 0) {
            if (strstr(name, "DTL")) continue;
            char unit[8];
            cf_cstr(r->getUnit(it), unit, sizeof unit);
            double j = energy_j((double)r->simpleInt(it, 0), unit);
            if (strcmp(name, "CPU Energy") == 0)
                cpu += j;
            else if (strcmp(name, "GPU Energy") == 0) {
                gpu += j;
                have_gpu = 1;
            } else if (strncmp(name, "GPU", 3) == 0 && strncmp(name, "GPU SRAM", 8) != 0)
                gpu0 += j;
            else if (strncmp(name, "ANE", 3) == 0)
                ane += j;
            else if (strncmp(name, "DRAM", 4) == 0)
                dram += j;
        } else if (strcmp(grp, "GPU Stats") == 0 && strcmp(name, "GPUPH") == 0) {
            int32_t sc = r->stateCount(it);
            for (int32_t k = 0; k < sc; k++) {
                double res = (double)r->stateRes(it, k);
                char st[32];
                cf_cstr(r->stateName(it, k), st, sizeof st);
                all += res;
                if (strcmp(st, "OFF") != 0 && strcmp(st, "IDLE") != 0 && strcmp(st, "DOWN") != 0) busy += res;
            }
        }
    }
    CFRelease(delta);
    if (!have_gpu) gpu = gpu0;
    out[0] = cpu;
    out[1] = gpu;
    out[2] = ane;
    out[3] = dram;
    out[4] = busy;
    out[5] = all;
    return 0;
}

void vg_ior_close(void *p) {
    ior_t *r = p;
    if (!r) return;
    CFRelease(r->sub);
    CFRelease(r->chans);
    CFRelease(r->k_channels);
    free(r);
}

// ------------------------------------------------------------ IOHID temps

typedef struct {
    void *(*clientCreate)(CFAllocatorRef);
    int (*setMatching)(void *, CFDictionaryRef);
    CFArrayRef (*copyServices)(void *);
    CFTypeRef (*copyProperty)(const void *, CFStringRef);
    CFTypeRef (*copyEvent)(const void *, int64_t, int32_t, int64_t);
    double (*floatValue)(CFTypeRef, int32_t);
    void *client;
    CFArrayRef services;
    int n;
    const void *svc[16];
    int kind[16];
} hid_t;

static int classify(const char *n) {
    size_t l = strlen(n);
    if (strncmp(n, "PMU tdie", 8) == 0 || strstr(n, "ACC MTR Temp")) return 0;
    if (strncmp(n, "GPU MTR Temp", 12) == 0) return 1;
    if (strncmp(n, "PMU TP", 6) == 0 && l > 6 && n[l - 1] == 'g') return 1;
    if (strncmp(n, "NAND", 4) == 0) return 2;
    if (strcmp(n, "gas gauge battery") == 0) return 3;
    return -1;
}

void *vg_hid_open(int *count) {
    void *h = dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", RTLD_LAZY);
    if (!h) return NULL;
    hid_t *r = calloc(1, sizeof *r);
    if (!r) return NULL;
    SYM(clientCreate, "IOHIDEventSystemClientCreate");
    SYM(setMatching, "IOHIDEventSystemClientSetMatching");
    SYM(copyServices, "IOHIDEventSystemClientCopyServices");
    SYM(copyProperty, "IOHIDServiceClientCopyProperty");
    SYM(copyEvent, "IOHIDServiceClientCopyEvent");
    SYM(floatValue, "IOHIDEventGetFloatValue");
    r->client = r->clientCreate(NULL);
    if (!r->client) {
        free(r);
        return NULL;
    }
    CFMutableDictionaryRef match = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    int32_t page = 0xff00, usage = 5;
    CFNumberRef np = CFNumberCreate(NULL, kCFNumberSInt32Type, &page);
    CFNumberRef nu = CFNumberCreate(NULL, kCFNumberSInt32Type, &usage);
    CFDictionarySetValue(match, CFSTR("PrimaryUsagePage"), np);
    CFDictionarySetValue(match, CFSTR("PrimaryUsage"), nu);
    r->setMatching(r->client, match);
    CFRelease(np);
    CFRelease(nu);
    CFRelease(match);
    r->services = r->copyServices(r->client);
    if (!r->services) {
        CFRelease(r->client);
        free(r);
        return NULL;
    }
    // keep a handful of sensors per kind: reading each one is an IPC
    int per[4] = {0, 0, 0, 0}, cap[4] = {6, 4, 1, 1};
    CFIndex n = CFArrayGetCount(r->services);
    for (CFIndex i = 0; i < n; i++) {
        const void *s = CFArrayGetValueAtIndex(r->services, i);
        if (!s) continue;
        CFTypeRef p = r->copyProperty(s, CFSTR("Product"));
        if (!p) continue;
        char nb[96];
        cf_cstr(p, nb, sizeof nb);
        CFRelease(p);
        int k = classify(nb);
        if (k < 0 || per[k] >= cap[k] || r->n == 16) continue;
        per[k]++;
        r->svc[r->n] = s;
        r->kind[r->n] = k;
        r->n++;
    }
    *count = r->n;
    return r;
}

int vg_hid_read(void *p, double *out) {
    hid_t *r = p;
    double sum[4] = {0}, max[4] = {-1000, -1000, -1000, -1000}, cnt[4] = {0};
    for (int i = 0; i < r->n; i++) {
        CFTypeRef ev = r->copyEvent(r->svc[i], 15, 0, 0);
        if (!ev) continue;
        double v = r->floatValue(ev, 15 << 16);
        CFRelease(ev);
        if (!(v > 0 && v <= 150)) continue; // NaN too
        int k = r->kind[i];
        sum[k] += v;
        cnt[k] += 1;
        if (v > max[k]) max[k] = v;
    }
    // CPU: hottest die sensor (what throttling reacts to); others: average
    for (int k = 0; k < 4; k++) out[k] = cnt[k] == 0 ? NAN : k == 0 ? max[k] : sum[k] / cnt[k];
    return 0;
}

void vg_hid_close(void *p) {
    hid_t *r = p;
    if (!r) return;
    CFRelease(r->services);
    CFRelease(r->client);
    free(r);
}

// ------------------------------------------------------------ misc

int vg_thermal_open(int *token) {
    return notify_register_check("com.apple.system.thermalpressurelevel", token) == NOTIFY_STATUS_OK ? 0 : -1;
}

int vg_thermal_state(int token, uint64_t *st) { return notify_get_state(token, st) == NOTIFY_STATUS_OK ? 0 : -1; }

void vg_thermal_close(int token) { notify_cancel(token); }

int vg_procs(char **names, int *len) {
    *names = NULL;
    *len = 0;
    int want = proc_listallpids(NULL, 0);
    if (want <= 0) return -1;
    int cap = want + 64;
    pid_t *pids = malloc(sizeof(pid_t) * (size_t)cap);
    if (!pids) return -1;
    int n = proc_listallpids(pids, cap * (int)sizeof(pid_t));
    if (n <= 0) {
        free(pids);
        return -1;
    }
    char *buf = malloc((size_t)n * 65);
    if (!buf) {
        free(pids);
        return -1;
    }
    int used = 0;
    for (int i = 0; i < n; i++) {
        char nb[64];
        int k = proc_name(pids[i], nb, sizeof nb);
        if (k <= 0) continue;
        memcpy(buf + used, nb, (size_t)k);
        used += k;
        buf[used++] = 0;
    }
    free(pids);
    *names = buf;
    *len = used;
    return n;
}

void vg_free(void *p) { free(p); }

// ------------------------------------------------------------ sensors panel

#define FCC(a, b, c, d) ((uint32_t)(a) << 24 | (uint32_t)(b) << 16 | (uint32_t)(c) << 8 | (uint32_t)(d))

int vg_smc_numeric(uint32_t size, uint32_t type) {
    switch (type) {
    case FCC('f', 'l', 't', ' '): return size == 4;
    case FCC('s', 'p', '7', '8'): case FCC('f', 'p', 'e', '2'): case FCC('u', 'i', '1', '6'): return size == 2;
    case FCC('u', 'i', '8', ' '): return size == 1;
    case FCC('u', 'i', '3', '2'): return size == 4;
    }
    return 0;
}

// a numeric key of a known type (Zig's Smc.readValue)
int vg_smc_value(uint32_t conn, uint32_t key, uint32_t size, uint32_t type, double *v) {
    if (!vg_smc_numeric(size, type)) return -1;
    if (type == FCC('f', 'l', 't', ' ')) {
        float f;
        if (vg_smc_float(conn, key, size, type, &f) != 0) return -1;
        *v = f;
        return 0;
    }
    smc_key_data in = {0}, out;
    in.key = key;
    in.info_size = size;
    in.info_type = type;
    in.data8 = 5;
    if (smc_call(conn, &in, &out) != 0) return -1;
    const uint8_t *b = out.bytes;
    switch (type) {
    case FCC('s', 'p', '7', '8'): *v = (double)(int16_t)(b[0] << 8 | b[1]) / 256; return 0;
    case FCC('f', 'p', 'e', '2'): *v = (double)(uint16_t)(b[0] << 8 | b[1]) / 4; return 0;
    case FCC('u', 'i', '8', ' '): *v = b[0]; return 0;
    case FCC('u', 'i', '1', '6'): *v = (uint16_t)(b[0] << 8 | b[1]); return 0;
    case FCC('u', 'i', '3', '2'): *v = (uint32_t)b[0] << 24 | (uint32_t)b[1] << 16 | (uint32_t)b[2] << 8 | b[3]; return 0;
    }
    return -1;
}

int vg_smc_keyat(uint32_t conn, uint32_t index, uint32_t *key) {
    smc_key_data in = {0}, out;
    in.data8 = 8;
    in.data32 = index;
    if (smc_call(conn, &in, &out) != 0) return -1;
    *key = out.key;
    return 0;
}

uint32_t vg_smc_keycount(uint32_t conn) {
    uint32_t size, type;
    uint32_t k = FCC('#', 'K', 'E', 'Y');
    if (vg_smc_keyinfo(conn, k, &size, &type) != 0) return 0;
    smc_key_data in = {0}, out;
    in.key = k;
    in.info_size = size;
    in.info_type = type;
    in.data8 = 5;
    if (smc_call(conn, &in, &out) != 0) return 0;
    return (uint32_t)out.bytes[0] << 24 | (uint32_t)out.bytes[1] << 16 | (uint32_t)out.bytes[2] << 8 | out.bytes[3];
}

static int prop_i64(uint32_t obj, const char *key, int64_t *out) {
    CFTypeRef p = reg_prop(obj, key);
    if (!p) return -1;
    int r = cf_i64(p, out);
    CFRelease(p);
    return r;
}

// AppleSmartBattery details; has: bit per field in vg_batt order
int vg_battery_details(uint32_t obj, vg_batt *b) {
    memset(b, 0, sizeof *b);
    const char *keys[] = {"Voltage", "Amperage", "CycleCount", "DesignCycleCount9C", "AvgTimeToEmpty", "AvgTimeToFull",
                          "IsCharging", "FullyCharged", "Temperature", "CurrentCapacity", "MaxCapacity", "ExternalConnected"};
    for (int i = 0; i < 12; i++)
        if (prop_i64(obj, keys[i], &b->v[i]) == 0) b->has |= 1u << i;
    CFTypeRef dd = reg_prop(obj, "BatteryData");
    if (dd) {
        if (CFGetTypeID(dd) == CFDictionaryGetTypeID()) {
            if (dict_i64(dd, "DesignCapacity", &b->v[12]) == 0) b->has |= 1u << 12;
            if (dict_i64(dd, "AppleRawMaxCapacity", &b->v[13]) == 0 || dict_i64(dd, "NominalChargeCapacity", &b->v[13]) == 0)
                b->has |= 1u << 13;
        }
        CFRelease(dd);
    }
    CFTypeRef ad = reg_prop(obj, "AdapterDetails");
    if (ad) {
        if (CFGetTypeID(ad) == CFDictionaryGetTypeID() && dict_i64(ad, "Watts", &b->v[14]) == 0) b->has |= 1u << 14;
        CFRelease(ad);
    }
    return 0;
}

// ------------------------------------------------------------ processes panel

#include <libproc.h>
#include <sys/resource.h>
#include <mach/mach_time.h>

int vg_listpids(int *buf, int cap) { return proc_listallpids(buf, cap * (int)sizeof(int)); }

int vg_listpids_need(void) { return proc_listallpids(NULL, 0); }

// proc_pid_rusage into 80 u64 fields after the 16-byte uuid
int vg_rusage(int pid, int flavor, uint64_t *f80) {
    struct {
        uint8_t uuid[16];
        uint64_t f[80];
    } ri;
    memset(&ri, 0, sizeof ri);
    if (proc_pid_rusage(pid, flavor, (rusage_info_t *)&ri) != 0) return -1;
    memcpy(f80, ri.f, sizeof ri.f);
    return 0;
}

// sysctl KERN_PROC_ALL (struct kinfo_proc array) into buf; 0 on success
int vg_kinfo_all(void *buf, size_t *len) {
    int mib[3] = {CTL_KERN, KERN_PROC, KERN_PROC_ALL};
    return sysctl(mib, 3, buf, len, NULL, 0);
}

int vg_timebase(uint32_t *num, uint32_t *den) {
    mach_timebase_info_data_t tb;
    if (mach_timebase_info(&tb) != 0 || tb.denom == 0) return -1;
    *num = tb.numer;
    *den = tb.denom;
    return 0;
}

int vg_proc_name(int pid, char *buf, int cap) { return proc_name(pid, buf, (uint32_t)cap); }

// uid and comm from PROC_PIDTBSDSHORTINFO; 0 on success
int vg_proc_short(int pid, uint32_t *uid, char *comm17) {
    struct proc_bsdshortinfo si;
    if (proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, &si, sizeof si) != (int)sizeof si) return -1;
    *uid = si.pbsi_uid;
    memcpy(comm17, si.pbsi_comm, 16);
    comm17[16] = 0;
    return 0;
}

// KERN_PROCARGS2 into buf; returns its length or -1
long vg_procargs(int pid, char *buf, long cap) {
    int mib[3] = {CTL_KERN, KERN_PROCARGS2, pid};
    size_t len = (size_t)cap;
    if (sysctl(mib, 3, buf, &len, NULL, 0) != 0) return -1;
    return (long)len;
}

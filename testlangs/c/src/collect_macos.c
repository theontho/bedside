/* macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses; a port
 * of collect_macos.zig and darwin.zig.
 *
 * - CPU: host_processor_info ticks per core; E/P cluster averages.
 * - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
 *   compressed), vm.swapusage, swap in/out and page-in rates.
 * - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
 *   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
 * - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
 * - Power and GPU: IOReport "Energy Model" and "GPU Stats" residency (as
 *   macmon does), SMC PSTR/PDBR, battery PowerTelemetryData fallback.
 * - Temperatures: IOHIDEventSystem sensors every 10 s.
 * - Thermal pressure via notify(3); battery percent and AC state.
 *
 * Every CoreFoundation object created here is released (the Zig version
 * leaks a few CFStrings and never releases the IOReport subscription). */
#ifdef __APPLE__
#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <arpa/inet.h>
#include <dlfcn.h>
#include <ifaddrs.h>
#include <libproc.h>
#include <mach/mach.h>
#include <math.h>
#include <net/if.h>
#include <netinet/in.h>
#include <notify.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/sysctl.h>
#include <time.h>

#include "collect.h"
#include "fs.h"
#include "sensors.h"

#define MAX_CORES 64
#define MAX_NETS 8
#define MAX_DISKS 4
#define MAX_TEMPS 16
#define IOR_EVERY_NS (3900ULL * 1000000ULL)
#define NPROF 10

static const char *prof_names[NPROF] = {"scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"};

typedef enum { TK_CPU, TK_GPU, TK_SSD, TK_BATT, TK_NONE } temp_kind_t;

/* Sensor product name -> kind (exported for tests). */
int mac_classify_temp(const char *name);

/* ------------------------------------------------------------ private APIs (dlsym) */

typedef struct {
    CFDictionaryRef (*copyChannelsInGroup)(CFStringRef, CFStringRef, uint64_t, uint64_t, uint64_t);
    void (*mergeChannels)(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
    void *(*createSubscription)(void *, CFMutableDictionaryRef, CFMutableDictionaryRef *, uint64_t, CFTypeRef);
    CFDictionaryRef (*createSamples)(void *, CFMutableDictionaryRef, CFTypeRef);
    CFDictionaryRef (*createSamplesDelta)(CFDictionaryRef, CFDictionaryRef, CFTypeRef);
    CFStringRef (*channelGetGroup)(CFDictionaryRef);
    CFStringRef (*channelGetSubGroup)(CFDictionaryRef);
    CFStringRef (*channelGetChannelName)(CFDictionaryRef);
    CFStringRef (*channelGetUnitLabel)(CFDictionaryRef);
    int64_t (*simpleGetIntegerValue)(CFDictionaryRef, int32_t);
    int32_t (*stateGetCount)(CFDictionaryRef);
    CFStringRef (*stateGetNameForIndex)(CFDictionaryRef, int32_t);
    int64_t (*stateGetResidency)(CFDictionaryRef, int32_t);
} ioreport_t;

typedef struct {
    void *(*clientCreate)(void *);
    int (*setMatching)(void *, CFDictionaryRef);
    CFArrayRef (*copyServices)(void *);
    CFTypeRef (*serviceCopyProperty)(const void *, CFStringRef);
    CFTypeRef (*serviceCopyEvent)(const void *, int64_t, int32_t, int64_t);
    double (*eventGetFloatValue)(CFTypeRef, int32_t);
} hid_t;

typedef struct {
    CFArrayRef (*copyAll)(void);
    CFStringRef (*getBSDName)(const void *);
    CFStringRef (*getType)(const void *);
} sc_t;

/* dlsym returns void *; converting it to a function pointer is what POSIX
 * requires to work. memcpy keeps -Wpedantic quiet. */
static bool load_syms(void *h, void **slots, const char *const *names, size_t n) {
    if (!h) return false;
    for (size_t i = 0; i < n; i++) {
        void *p = dlsym(h, names[i]);
        if (!p) return false;
        memcpy(&slots[i], &p, sizeof p);
    }
    return true;
}

static bool ioreport_load(ioreport_t *r) {
    static const char *const names[] = {
        "IOReportCopyChannelsInGroup", "IOReportMergeChannels", "IOReportCreateSubscription", "IOReportCreateSamples",
        "IOReportCreateSamplesDelta", "IOReportChannelGetGroup", "IOReportChannelGetSubGroup",
        "IOReportChannelGetChannelName", "IOReportChannelGetUnitLabel", "IOReportSimpleGetIntegerValue",
        "IOReportStateGetCount", "IOReportStateGetNameForIndex", "IOReportStateGetResidency"};
    _Static_assert(sizeof(ioreport_t) == sizeof(void *) * 13, "ioreport_t layout");
    return load_syms(dlopen("/usr/lib/libIOReport.dylib", RTLD_LAZY), (void **)r, names, 13);
}

static bool hid_load(hid_t *h) {
    static const char *const names[] = {"IOHIDEventSystemClientCreate", "IOHIDEventSystemClientSetMatching",
                                        "IOHIDEventSystemClientCopyServices", "IOHIDServiceClientCopyProperty",
                                        "IOHIDServiceClientCopyEvent", "IOHIDEventGetFloatValue"};
    _Static_assert(sizeof(hid_t) == sizeof(void *) * 6, "hid_t layout");
    return load_syms(dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", RTLD_LAZY), (void **)h, names, 6);
}

static bool sc_load(sc_t *s) {
    static const char *const names[] = {"SCNetworkInterfaceCopyAll", "SCNetworkInterfaceGetBSDName",
                                        "SCNetworkInterfaceGetInterfaceType"};
    _Static_assert(sizeof(sc_t) == sizeof(void *) * 3, "sc_t layout");
    static void *h;
    if (!h) h = dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", RTLD_LAZY);
    return load_syms(h, (void **)s, names, 3);
}

/* ------------------------------------------------------------ CF helpers */

static CFStringRef cfstr(const char *s) { return CFStringCreateWithCString(NULL, s, kCFStringEncodingUTF8); }

static const char *cf_to_str(CFTypeRef s, char *buf, size_t cap) {
    buf[0] = 0;
    if (!s || CFGetTypeID(s) != CFStringGetTypeID()) return buf;
    if (!CFStringGetCString((CFStringRef)s, buf, (CFIndex)cap, kCFStringEncodingUTF8)) buf[0] = 0;
    return buf;
}

static bool cf_to_i64(CFTypeRef v, int64_t *out) {
    if (!v) return false;
    CFTypeID t = CFGetTypeID(v);
    if (t == CFBooleanGetTypeID()) {
        *out = CFBooleanGetValue((CFBooleanRef)v) ? 1 : 0;
        return true;
    }
    if (t != CFNumberGetTypeID()) return false;
    return CFNumberGetValue((CFNumberRef)v, kCFNumberSInt64Type, out);
}

static bool dict_i64(CFDictionaryRef d, CFStringRef key, int64_t *out) { return cf_to_i64(CFDictionaryGetValue(d, key), out); }

/* ------------------------------------------------------------ SMC */

typedef struct {
    uint32_t key;
    uint8_t vers[8];
    uint8_t plimit[16];
    uint32_t info_size, info_type;
    uint8_t info_attr, pad0[3];
    uint8_t result, status, data8, pad1;
    uint32_t data32;
    uint8_t bytes[32];
} smc_key_data_t;
_Static_assert(sizeof(smc_key_data_t) == 80, "SMCKeyData_t must be 80 bytes");

static uint32_t fourcc(const char *k) {
    return (uint32_t)(uint8_t)k[0] << 24 | (uint32_t)(uint8_t)k[1] << 16 | (uint32_t)(uint8_t)k[2] << 8 | (uint8_t)k[3];
}

static io_connect_t smc_open(void) {
    io_iterator_t it = 0;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("AppleSMC"), &it) != KERN_SUCCESS) return 0;
    io_connect_t conn = 0;
    io_object_t o;
    while ((o = IOIteratorNext(it))) {
        io_name_t nb;
        bool want = IORegistryEntryGetName(o, nb) == KERN_SUCCESS && !strcmp(nb, "AppleSMCKeysEndpoint");
        if (want && IOServiceOpen(o, mach_task_self(), 0, &conn) != KERN_SUCCESS) conn = 0;
        IOObjectRelease(o);
        if (want) break;
    }
    IOObjectRelease(it);
    return conn;
}

static bool smc_call(io_connect_t c, const smc_key_data_t *in, smc_key_data_t *out) {
    memset(out, 0, sizeof *out);
    size_t sz = sizeof *out;
    if (IOConnectCallStructMethod(c, 2, in, sizeof *in, out, &sz) != KERN_SUCCESS) return false;
    return out->result == 0;
}

static bool smc_key_info(io_connect_t c, uint32_t key, uint32_t info[2]) {
    smc_key_data_t in, out;
    memset(&in, 0, sizeof in);
    in.key = key;
    in.data8 = 9;
    if (!smc_call(c, &in, &out)) return false;
    info[0] = out.info_size;
    info[1] = out.info_type;
    return true;
}

static bool smc_read_float(io_connect_t c, uint32_t key, const uint32_t info[2], float *v) {
    if (info[0] != 4 || info[1] != fourcc("flt ")) return false;
    smc_key_data_t in, out;
    memset(&in, 0, sizeof in);
    in.key = key;
    in.info_size = info[0];
    in.info_type = info[1];
    in.data8 = 5;
    if (!smc_call(c, &in, &out)) return false;
    memcpy(v, out.bytes, 4); /* little-endian f32 on arm64/x86 */
    return isfinite(*v);
}

/* Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
 * (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'. */
static bool smc_numeric_type(const uint32_t info[2]) {
    uint32_t t = info[1];
    if (t == fourcc("flt ")) return info[0] == 4;
    if (t == fourcc("sp78") || t == fourcc("fpe2") || t == fourcc("ui16")) return info[0] == 2;
    if (t == fourcc("ui8 ")) return info[0] == 1;
    if (t == fourcc("ui32")) return info[0] == 4;
    return false;
}

static bool smc_read_value(io_connect_t c, uint32_t key, const uint32_t info[2], double *v) {
    if (!smc_numeric_type(info)) return false;
    if (info[1] == fourcc("flt ")) {
        float f;
        /* Zig: readFloat (finite only) widened to f64 */
        if (!smc_read_float(c, key, info, &f)) return false;
        *v = (double)f;
        return true;
    }
    smc_key_data_t in, out;
    memset(&in, 0, sizeof in);
    in.key = key;
    in.info_size = info[0];
    in.info_type = info[1];
    in.data8 = 5;
    if (!smc_call(c, &in, &out)) return false;
    const uint8_t *b = out.bytes;
    uint32_t t = info[1];
    if (t == fourcc("sp78")) *v = (double)(int16_t)(uint16_t)(b[0] << 8 | b[1]) / 256;
    else if (t == fourcc("fpe2")) *v = (double)(uint16_t)(b[0] << 8 | b[1]) / 4;
    else if (t == fourcc("ui8 ")) *v = b[0];
    else if (t == fourcc("ui16")) *v = (uint16_t)(b[0] << 8 | b[1]);
    else *v = (double)((uint32_t)b[0] << 24 | (uint32_t)b[1] << 16 | (uint32_t)b[2] << 8 | b[3]);
    return true;
}

/* The key at index (0 .. keyCount), for enumeration. */
static bool smc_key_at(io_connect_t c, uint32_t index, uint32_t *key) {
    smc_key_data_t in, out;
    memset(&in, 0, sizeof in);
    in.data8 = 8;
    in.data32 = index;
    if (!smc_call(c, &in, &out)) return false;
    *key = out.key;
    return true;
}

static uint32_t smc_key_count(io_connect_t c) {
    uint32_t inf[2];
    if (!smc_key_info(c, fourcc("#KEY"), inf)) return 0;
    smc_key_data_t in, out;
    memset(&in, 0, sizeof in);
    in.key = fourcc("#KEY");
    in.info_size = inf[0];
    in.info_type = inf[1];
    in.data8 = 5;
    if (!smc_call(c, &in, &out)) return 0;
    return (uint32_t)out.bytes[0] << 24 | (uint32_t)out.bytes[1] << 16 | (uint32_t)out.bytes[2] << 8 | out.bytes[3];
}

/* A reading worth listing: absent temperature sensors read 0 or a few
 * degrees, rails at 0 are off or unused, and round values of 100 W or more,
 * huge voltages or currents are limits or flags, not measurements. */
static bool smc_plausible(char kind, double v) {
    switch (kind) {
    case 'T': return v > 10 && v < 150;
    case 'P': return v != 0 && fabs(v) < 400 && !(fabs(v) >= 100 && v == round(v));
    case 'V': return v != 0 && fabs(v) <= 60;
    default: return v != 0 && fabs(v) <= 40;
    }
}

/* An SMC key in the sensors panel (enumerated on the first request). */
typedef struct {
    uint32_t key, info[2];
    const char *group, *what;
    bool has_value, rail;
    double value;
} smc_entry_t;

#define MAX_FANS 4

/* ------------------------------------------------------------ state */

typedef struct {
    char name[32], kind[16];
    uint32_t index, rx, tx, rxt, txt;
    bool have_prev, seen;
    uint64_t prev[2];
} net_t;

typedef struct {
    io_object_t obj;
    char name[32];
    uint32_t r, w, u;
    bool have_prev;
    uint64_t prev[3];
} disk_t;

typedef struct {
    const void *svc;
    int kind;
} temp_t;

enum { B_VOLTAGE, B_AMPERAGE, B_CYCLES, B_DESIGN_CYCLES, B_TO_EMPTY, B_TO_FULL, B_CHARGING, B_FULL, B_DATA,
       B_DESIGN_CAP, B_RAW_MAX, B_NOMINAL, B_ADAPTER, B_WATTS, B_TEMP, NBKEYS };
static const char *bkey_names[NBKEYS] = {"Voltage",        "Amperage",       "CycleCount",          "DesignCycleCount9C",
                                         "AvgTimeToEmpty", "AvgTimeToFull",  "IsCharging",          "FullyCharged",
                                         "BatteryData",    "DesignCapacity", "AppleRawMaxCapacity", "NominalChargeCapacity",
                                         "AdapterDetails", "Watts",          "Temperature"};

enum { K_STATS, K_BYTES_R, K_BYTES_W, K_TIME_R, K_TIME_W, K_BSD, K_TELEMETRY, K_SYS_LOAD, K_CUR_CAP, K_MAX_CAP, K_EXT,
       K_CHANNELS, K_PRODUCT, K_PROTO_CHARS, K_PHYS_IC, K_PERF, K_GIN, K_GALLOC, NKEYS };
static const char *key_names[NKEYS] = {"Statistics", "Bytes (Read)", "Bytes (Write)", "Total Time (Read)",
                                       "Total Time (Write)", "BSD Name", "PowerTelemetryData", "SystemLoad",
                                       "CurrentCapacity", "MaxCapacity", "ExternalConnected", "IOReportChannels",
                                       "Product", "Protocol Characteristics", "Physical Interconnect",
                                       "PerformanceStatistics", "In use system memory", "Alloc system memory"};

struct collector {
    registry_t *reg;
    mach_port_t host;
    uint64_t page, mem_total;
    size_t ncores, n_e;
    char cpu_name[128];
    fs_t *fs;
    io_connect_t smc;
    bool have_smc_sys, have_smc_disp, sys_from_smc;
    uint32_t smc_sys[2], smc_disp[2], smc_disp_key;
    io_object_t agx, batt;
    CFStringRef k[NKEYS];
    uint32_t prev[MAX_CORES][4];
    bool have_prev;
    vm_statistics64_data_t prev_vm;
    bool have_prev_vm;
    uint64_t prev_ns;
    net_t nets[MAX_NETS];
    size_t nnets;
    disk_t disks[MAX_DISKS];
    size_t ndisks;
    uint8_t *rtbuf;
    size_t rtcap;
    uint64_t last_scan, last_slow, last_procs;
    /* IOReport */
    bool have_ior;
    ioreport_t ior;
    void *ior_sub;
    CFMutableDictionaryRef ior_chans, ior_subbed;
    CFDictionaryRef ior_prev;
    uint64_t ior_prev_ns;
    bool power_have[5];
    double power_last[5]; /* cpu gpu ane dram W, gpu util % */
    uint32_t power_ids[5];
    /* temperatures */
    bool have_hid;
    hid_t hid;
    void *hid_client;
    CFArrayRef hid_services;
    temp_t temps[MAX_TEMPS];
    size_t ntemps;
    bool temp_have[4];
    double temp_last[4];
    int thermal_token;
    bool have_thermal;
    struct {
        uint32_t cpu, usr, sys, nice, cpu_e, cpu_p, load1, load5, load15, mtotal, mavail, mused, mcache, mapp, mwired, mcomp,
            mfree, swtotal, swused, swin, swout, majflt, procs, ag[3], p_cpu, p_gpu, p_ane, p_dram, p_sys, p_disp, gmem,
            gmemt, gpu_u, t[4], batt, ac, thermal;
    } id;
    uint32_t core_ids[MAX_CORES];
    uint64_t prof_ns[NPROF];
    CFStringRef bk[NBKEYS];
    pid_t *pids;
    size_t npids;
    /* fans (SMC F<n>Ac) and battery power, every 10 s */
    uint32_t fan_info[MAX_FANS][2], fan_ids[MAX_FANS];
    bool fan_has_max[MAX_FANS], fan_has_min[MAX_FANS], fan_has_last[MAX_FANS];
    double fan_max[MAX_FANS], fan_min[MAX_FANS], fan_last[MAX_FANS];
    size_t nfans;
    bool has_batt_w_id, has_batt_w_last;
    uint32_t batt_w_id;
    double batt_w_last;
    /* sensors panel: every SMC temperature, power, voltage and current key */
    smc_entry_t *smc_list;
    size_t smc_n, smc_cap;
    bool smc_enumerated;
    uint64_t smc_temps_ns;
    size_t smc_tcur, smc_rcur;
    /* SystemConfiguration, loaded on the first interface scan and kept */
    bool sc_tried, sc_ok;
    sc_t sc;
};

static uint64_t cpu_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_THREAD_CPUTIME_ID, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void mark(collector_t *m, int slot, uint64_t *t) {
    uint64_t n = cpu_ns();
    m->prof_ns[slot] += n - *t;
    *t = n;
}

/* Round to `digits` significant figures (rates rarely need more; it compresses). */
static double sig(double v, int digits) {
    if (!(v > 0)) return 0;
    double mag = floor(log10(v)) + 1;
    double p = pow(10, mag - digits);
    if (p <= 1) return round(v);
    return round(v / p) * p;
}

/* Agent process classification from comm: 0 claude, 1 codex, 2 node. */
static int agent_kind(const char *comm) {
    if (!strcmp(comm, "claude")) return 0;
    int dots = 0;
    bool ok = comm[0] != 0;
    for (const char *p = comm; *p; p++) {
        if (*p == '.') dots++;
        else if (*p < '0' || *p > '9') ok = false;
    }
    if (ok && dots == 2) return 0;
    if (!strcmp(comm, "codex")) return 1;
    if (!strcmp(comm, "node") || starts_with(comm, "node-")) return 2;
    return -1;
}

int mac_classify_temp(const char *name) {
    size_t n = strlen(name);
    if (starts_with(name, "PMU tdie") || strstr(name, "ACC MTR Temp")) return TK_CPU;
    if (starts_with(name, "GPU MTR Temp")) return TK_GPU;
    if (starts_with(name, "PMU TP") && n > 6 && name[n - 1] == 'g') return TK_GPU;
    if (starts_with(name, "NAND")) return TK_SSD;
    if (!strcmp(name, "gas gauge battery")) return TK_BATT;
    return TK_NONE;
}

static bool sysctl_u64(const char *name, uint64_t *out) {
    uint64_t v = 0;
    size_t len = sizeof v;
    if (sysctlbyname(name, &v, &len, NULL, 0) != 0) return false;
    *out = len == 4 ? (uint32_t)v : v;
    return true;
}

/* ------------------------------------------------------------ route messages */

typedef struct {
    uint32_t index, flags;
    uint64_t ibytes, obytes;
} rt_entry_t;

/* Fill the interface list (NET_RT_IFLIST2), growing the buffer to what
 * sysctl says it needs; returns its length or 0. */
static size_t rt_fetch(collector_t *m) {
    int mib[6] = {CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0};
    size_t need = 0;
    if (sysctl(mib, 6, NULL, &need, NULL, 0) == 0 && need > m->rtcap) {
        free(m->rtbuf);
        m->rtcap = need + need / 4;
        m->rtbuf = xmalloc(m->rtcap);
    }
    size_t len = m->rtcap;
    if (sysctl(mib, 6, m->rtbuf, &len, NULL, 0) != 0) return 0;
    return len;
}

/* Walk RTM_IFINFO2 messages (if_msghdr2 with if_data64 at offset 32). */
static bool rt_next(const uint8_t *buf, size_t len, size_t *pos, rt_entry_t *e) {
    while (*pos + 4 <= len) {
        const uint8_t *msg = buf + *pos;
        size_t mlen = rd_le16(msg);
        if (mlen < 4 || mlen > len - *pos) return false;
        *pos += mlen;
        if (msg[3] != RTM_IFINFO2 || mlen < 32 + 80) continue;
        e->flags = rd_le32(msg + 8);
        e->index = rd_le16(msg + 12);
        e->ibytes = rd_le64(msg + 32 + 64);
        e->obytes = rd_le64(msg + 32 + 72);
        return true;
    }
    return false;
}

/* ------------------------------------------------------------ setup */

static bool want_channel(const char *name) {
    if (strstr(name, "DTL")) return false;
    return !strcmp(name, "CPU Energy") || !strcmp(name, "GPU Energy") || !strcmp(name, "GPUPH") || starts_with(name, "ANE") ||
           starts_with(name, "DRAM") || !strcmp(name, "GPU0");
}

static void init_ioreport(collector_t *m) {
    ioreport_t r;
    if (!ioreport_load(&r)) return;
    static const char *groups[2][2] = {{"Energy Model", NULL}, {"GPU Stats", "GPU Performance States"}};
    CFMutableDictionaryRef all = NULL;
    for (int g = 0; g < 2; g++) {
        CFStringRef g0 = cfstr(groups[g][0]);
        CFStringRef g1 = groups[g][1] ? cfstr(groups[g][1]) : NULL;
        CFDictionaryRef ch = r.copyChannelsInGroup(g0, g1, 0, 0, 0);
        CFRelease(g0);
        if (g1) CFRelease(g1);
        if (!ch) continue;
        if (!all) all = CFDictionaryCreateMutableCopy(NULL, CFDictionaryGetCount(ch), ch);
        else r.mergeChannels(all, ch, NULL);
        CFRelease(ch);
    }
    if (!all) return;
    /* Subscribe only to the channels we read: sampling cost scales with the
     * channel count (~180 on an M1 Pro, mostly per-state "DTL" ones). */
    CFMutableDictionaryRef ch = CFDictionaryCreateMutableCopy(NULL, 0, all);
    CFArrayRef arr = CFDictionaryGetValue(all, m->k[K_CHANNELS]);
    if (ch && arr && CFGetTypeID(arr) == CFArrayGetTypeID()) {
        CFMutableArrayRef keep = CFArrayCreateMutable(NULL, 0, &kCFTypeArrayCallBacks);
        CFIndex n = CFArrayGetCount(arr);
        for (CFIndex i = 0; i < n; i++) {
            CFDictionaryRef it = CFArrayGetValueAtIndex(arr, i);
            if (!it) continue;
            char nb[64];
            if (want_channel(cf_to_str(r.channelGetChannelName(it), nb, sizeof nb))) CFArrayAppendValue(keep, it);
        }
        CFDictionarySetValue(ch, m->k[K_CHANNELS], keep);
        CFRelease(keep);
    }
    CFRelease(all);
    if (!ch) return;
    CFMutableDictionaryRef subbed = NULL;
    void *sub = r.createSubscription(NULL, ch, &subbed, 0, NULL);
    if (!sub) {
        CFRelease(ch);
        if (subbed) CFRelease(subbed);
        return;
    }
    m->ior = r;
    m->have_ior = true;
    m->ior_sub = sub;
    m->ior_chans = ch;
    m->ior_subbed = subbed;
}

static void init_temps(collector_t *m) {
    hid_t h;
    if (!hid_load(&h)) return;
    void *cl = h.clientCreate(NULL);
    if (!cl) return;
    CFMutableDictionaryRef match =
        CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    int32_t page = 0xff00, usage = 5;
    CFNumberRef np = CFNumberCreate(NULL, kCFNumberSInt32Type, &page);
    CFNumberRef nu = CFNumberCreate(NULL, kCFNumberSInt32Type, &usage);
    CFStringRef kp = cfstr("PrimaryUsagePage"), ku = cfstr("PrimaryUsage");
    CFDictionarySetValue(match, kp, np);
    CFDictionarySetValue(match, ku, nu);
    h.setMatching(cl, match);
    CFRelease(kp);
    CFRelease(ku);
    CFRelease(np);
    CFRelease(nu);
    CFRelease(match);
    CFArrayRef svcs = h.copyServices(cl);
    if (!svcs) {
        CFRelease(cl);
        return;
    }
    m->hid = h;
    m->have_hid = true;
    m->hid_client = cl;
    m->hid_services = svcs;
    /* keep a handful of sensors per kind: reading each one is an IPC */
    size_t per[4] = {0};
    CFIndex n = CFArrayGetCount(svcs);
    for (CFIndex i = 0; i < n; i++) {
        const void *s = CFArrayGetValueAtIndex(svcs, i);
        if (!s) continue;
        CFTypeRef p = h.serviceCopyProperty(s, m->k[K_PRODUCT]);
        if (!p) continue;
        char nb[96];
        int kind = mac_classify_temp(cf_to_str(p, nb, sizeof nb));
        CFRelease(p);
        if (kind == TK_NONE) continue;
        size_t cap = kind == TK_CPU ? 6 : kind == TK_GPU ? 4 : 1;
        if (per[kind] >= cap || m->ntemps == MAX_TEMPS) continue;
        per[kind]++;
        m->temps[m->ntemps++] = (temp_t){s, kind};
    }
}

/* SMC power keys (as macmon reads them): PSTR = whole-system power, PDBR
 * (M1-M4) or PBwo (M5) = built-in display backlight. */
static void init_smc(collector_t *m) {
    io_connect_t c = smc_open();
    if (!c) return;
    m->have_smc_sys = smc_key_info(c, fourcc("PSTR"), m->smc_sys);
    static const char *disp[2] = {"PDBR", "PBwo"};
    for (int i = 0; i < 2; i++)
        if (smc_key_info(c, fourcc(disp[i]), m->smc_disp)) {
            m->smc_disp_key = fourcc(disp[i]);
            m->have_smc_disp = true;
            break;
        }
    /* kept open even without power keys: fans and the sensors panel use it */
    m->smc = c;
}

/* Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits). */
static void init_fans(collector_t *m) {
    if (!m->smc) return;
    size_t n = 0;
    uint32_t inf[2];
    double v;
    if (smc_key_info(m->smc, fourcc("FNum"), inf)) {
        if (!smc_read_value(m->smc, fourcc("FNum"), inf, &v)) v = 0;
        /* sys.clampUsize: NaN and negatives are 0 */
        n = !(v > 0) ? 0 : v >= MAX_FANS ? MAX_FANS : (size_t)v;
    }
    for (size_t i = 0; i < n; i++) {
        char kb[8];
        snprintf(kb, sizeof kb, "F%zuAc", i);
        uint32_t key = fourcc(kb);
        if (!smc_key_info(m->smc, key, inf) || !smc_numeric_type(inf)) continue;
        size_t k = m->nfans;
        m->fan_info[k][0] = inf[0];
        m->fan_info[k][1] = inf[1];
        m->fan_ids[k] = reg_addf(m->reg, 1, "fan.%zu", k);
        static const char lim[2] = {'x', 'n'};
        for (int j = 0; j < 2; j++) {
            snprintf(kb, sizeof kb, "F%zuM%c", i, lim[j]);
            uint32_t lk = fourcc(kb), li[2];
            if (!smc_key_info(m->smc, lk, li)) continue;
            bool ok = smc_read_value(m->smc, lk, li, &v);
            if (j == 0) {
                m->fan_has_max[k] = ok;
                m->fan_max[k] = v;
            } else {
                m->fan_has_min[k] = ok;
                m->fan_min[k] = v;
            }
        }
        m->nfans++;
    }
}

static void read_fans(collector_t *m) {
    if (!m->smc) return;
    for (size_t k = 0; k < m->nfans; k++) {
        char kb[8];
        snprintf(kb, sizeof kb, "F%zuAc", k);
        double v;
        bool ok = smc_read_value(m->smc, fourcc(kb), m->fan_info[k], &v);
        m->fan_has_last[k] = ok && v >= 0 && v < 30000;
        m->fan_last[k] = m->fan_has_last[k] ? v : 0;
    }
}

static void scan_nets(collector_t *m) {
    /* interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet" */
    char wifi[8][32], ether[8][32];
    size_t nwifi = 0, nether = 0;
    if (!m->sc_tried) {
        m->sc_tried = true;
        m->sc_ok = sc_load(&m->sc);
    }
    sc_t sc = m->sc;
    if (m->sc_ok) {
        CFArrayRef all = sc.copyAll();
        if (all) {
            CFIndex n = CFArrayGetCount(all);
            for (CFIndex i = 0; i < n; i++) {
                const void *ifc = CFArrayGetValueAtIndex(all, i);
                if (!ifc) continue;
                char b1[32], b2[32];
                cf_to_str(sc.getBSDName(ifc), b1, sizeof b1);
                cf_to_str(sc.getType(ifc), b2, sizeof b2);
                if (!b1[0]) continue;
                if (!strcmp(b2, "IEEE80211") && nwifi < 8) snprintf(wifi[nwifi++], 32, "%s", b1);
                else if (!strcmp(b2, "Ethernet") && nether < 8) snprintf(ether[nether++], 32, "%s", b1);
            }
            CFRelease(all);
        }
    }
    /* Tailscale: utun with an IPv4 address in 100.64.0.0/10 */
    char ts_name[32] = "";
    struct ifaddrs *ifap = NULL;
    if (getifaddrs(&ifap) == 0) {
        for (struct ifaddrs *it = ifap; it; it = it->ifa_next) {
            if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
            const uint8_t *a = (const uint8_t *)&((const struct sockaddr_in *)(const void *)it->ifa_addr)->sin_addr;
            if (starts_with(it->ifa_name, "utun") && a[0] == 100 && (a[1] & 0xc0) == 64)
                snprintf(ts_name, sizeof ts_name, "%s", it->ifa_name);
        }
        freeifaddrs(ifap);
    }
    for (size_t i = 0; i < m->nnets; i++) m->nets[i].seen = false;
    size_t len = rt_fetch(m), pos = 0;
    rt_entry_t e;
    while (len && rt_next(m->rtbuf, len, &pos, &e)) {
        char name[IF_NAMESIZE + 1];
        if (!if_indextoname(e.index, name)) continue;
        const char *kind = NULL;
        if (ts_name[0] && !strcmp(name, ts_name)) kind = "tailscale";
        for (size_t i = 0; !kind && i < nwifi; i++)
            if (!strcmp(wifi[i], name)) kind = "wifi";
        for (size_t i = 0; !kind && i < nether; i++)
            if (!strcmp(ether[i], name)) kind = "ether";
        if (!kind) continue;
        /* only interfaces that are up and have carried traffic */
        if (!(e.flags & 1) || (e.ibytes == 0 && e.obytes == 0)) continue;
        net_t *found = NULL;
        for (size_t i = 0; i < m->nnets; i++)
            if (!strcmp(m->nets[i].name, name)) found = &m->nets[i];
        if (found) {
            found->seen = true;
            found->index = e.index;
            continue;
        }
        if (m->nnets == MAX_NETS) continue;
        net_t *n = &m->nets[m->nnets++];
        memset(n, 0, sizeof *n);
        n->index = e.index;
        n->seen = true;
        snprintf(n->name, sizeof n->name, "%s", name);
        snprintf(n->kind, sizeof n->kind, "%s", kind);
        n->rx = reg_addf(m->reg, 1, "n.%s.rx", name);
        n->tx = reg_addf(m->reg, 1, "n.%s.tx", name);
        n->rxt = reg_addf(m->reg, 1, "n.%s.rxtot", name);
        n->txt = reg_addf(m->reg, 1, "n.%s.txtot", name);
    }
}

static bool disk_stats(collector_t *m, io_object_t obj, uint64_t out[3]) {
    CFTypeRef p = IORegistryEntryCreateCFProperty(obj, m->k[K_STATS], NULL, 0);
    if (!p) return false;
    bool ok = CFGetTypeID(p) == CFDictionaryGetTypeID();
    if (ok) {
        int64_t v[4] = {0, 0, 0, 0};
        static const int keys[4] = {K_BYTES_R, K_BYTES_W, K_TIME_R, K_TIME_W};
        for (int i = 0; i < 4; i++) {
            if (!dict_i64(p, m->k[keys[i]], &v[i])) v[i] = 0;
            if (v[i] < 0) v[i] = 0;
        }
        out[0] = (uint64_t)v[0];
        out[1] = (uint64_t)v[1];
        out[2] = (uint64_t)v[2] + (uint64_t)v[3];
    }
    CFRelease(p);
    return ok;
}

static bool is_virtual(collector_t *m, io_object_t obj) {
    CFTypeRef pc = IORegistryEntrySearchCFProperty(obj, kIOServicePlane, m->k[K_PROTO_CHARS], NULL,
                                                   kIORegistryIterateRecursively | kIORegistryIterateParents);
    if (!pc) return false;
    bool v = false;
    if (CFGetTypeID(pc) == CFDictionaryGetTypeID()) {
        char b[64];
        v = !strcmp(cf_to_str(CFDictionaryGetValue(pc, m->k[K_PHYS_IC]), b, sizeof b), "Virtual Interface");
    }
    CFRelease(pc);
    return v;
}

static void scan_disks(collector_t *m) {
    io_iterator_t iter = 0;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("IOBlockStorageDriver"), &iter) != KERN_SUCCESS)
        return;
    io_object_t obj;
    while ((obj = IOIteratorNext(iter))) {
        io_object_t child = 0;
        char nm[32] = "";
        if (IORegistryEntryGetChildEntry(obj, kIOServicePlane, &child) == KERN_SUCCESS) {
            CFTypeRef p = IORegistryEntryCreateCFProperty(child, m->k[K_BSD], NULL, 0);
            if (p) {
                cf_to_str(p, nm, sizeof nm);
                CFRelease(p);
            }
            IOObjectRelease(child);
        }
        uint64_t st[3];
        /* physical disks only: skip disk images ("Virtual Interface") and idle readers */
        if (!nm[0] || m->ndisks == MAX_DISKS || is_virtual(m, obj) || !disk_stats(m, obj, st) || st[0] + st[1] == 0) {
            IOObjectRelease(obj);
            continue;
        }
        disk_t *dk = &m->disks[m->ndisks++];
        memset(dk, 0, sizeof *dk);
        dk->obj = obj;
        snprintf(dk->name, sizeof dk->name, "%s", nm);
        dk->r = reg_addf(m->reg, 1, "d.%s.r", nm);
        dk->w = reg_addf(m->reg, 1, "d.%s.w", nm);
        dk->u = reg_addf(m->reg, 1, "d.%s.u", nm);
    }
    IOObjectRelease(iter);
}

/* Discover interfaces and disks (startup and every 60 s). */
static void scan(collector_t *m) {
    scan_nets(m);
    if (m->ndisks == 0) scan_disks(m);
}

collector_t *collector_new(registry_t *reg) {
    collector_t *m = xcalloc(1, sizeof *m);
    m->reg = reg;
    m->host = mach_host_self();
    for (int i = 0; i < NKEYS; i++) m->k[i] = cfstr(key_names[i]);
    m->rtcap = 64 * 1024;
    m->rtbuf = xmalloc(m->rtcap);
    if (!sysctl_u64("hw.pagesize", &m->page)) m->page = 16384;
    if (!sysctl_u64("hw.memsize", &m->mem_total)) m->mem_total = 0;
    uint64_t v;
    m->ncores = sysctl_u64("hw.ncpu", &v) ? (size_t)v : 1;
    if (m->ncores > MAX_CORES) m->ncores = MAX_CORES;
    if (m->ncores < 1) m->ncores = 1;
    /* on Apple Silicon the efficiency cores come first */
    if (sysctl_u64("hw.nperflevels", &v) && v > 1 && sysctl_u64("hw.perflevel1.logicalcpu", &v))
        m->n_e = v < m->ncores ? (size_t)v : m->ncores;
    size_t len = sizeof m->cpu_name - 1;
    if (sysctlbyname("machdep.cpu.brand_string", m->cpu_name, &len, NULL, 0) != 0 || len == 0) snprintf(m->cpu_name, sizeof m->cpu_name, "Mac");
    m->fs = fs_new();
    m->id.cpu = reg_add(reg, "cpu", 10);
    m->id.usr = reg_add(reg, "cpu.usr", 1);
    m->id.sys = reg_add(reg, "cpu.sys", 1);
    m->id.nice = reg_add(reg, "cpu.nice", 1);
    m->id.cpu_e = reg_add(reg, "cpu.e", 1);
    m->id.cpu_p = reg_add(reg, "cpu.p", 1);
    m->id.load1 = reg_add(reg, "load1", 100);
    m->id.load5 = reg_add(reg, "load5", 100);
    m->id.load15 = reg_add(reg, "load15", 100);
    m->id.mtotal = reg_add(reg, "mem.total", 1);
    m->id.mavail = reg_add(reg, "mem.avail", 1);
    m->id.mused = reg_add(reg, "mem.used", 1);
    m->id.mcache = reg_add(reg, "mem.cache", 1);
    m->id.mapp = reg_add(reg, "mem.app", 1);
    m->id.mwired = reg_add(reg, "mem.wired", 1);
    m->id.mcomp = reg_add(reg, "mem.comp", 1);
    m->id.mfree = reg_add(reg, "mem.free", 1);
    m->id.swtotal = reg_add(reg, "swap.total", 1);
    m->id.swused = reg_add(reg, "swap.used", 1);
    m->id.swin = reg_add(reg, "swap.in", 1);
    m->id.swout = reg_add(reg, "swap.out", 1);
    m->id.majflt = reg_add(reg, "majflt", 1);
    m->id.procs = reg_add(reg, "procs", 1);
    m->id.ag[0] = reg_add(reg, "ag.claude", 1);
    m->id.ag[1] = reg_add(reg, "ag.codex", 1);
    m->id.ag[2] = reg_add(reg, "ag.node", 1);
    m->id.p_cpu = reg_add(reg, "p.cpu", 10);
    m->id.p_gpu = reg_add(reg, "p.gpu", 10);
    m->id.p_ane = reg_add(reg, "p.ane", 10);
    m->id.p_dram = reg_add(reg, "p.dram", 10);
    m->id.p_sys = reg_add(reg, "p.sys", 10);
    m->id.p_disp = reg_add(reg, "p.display", 10);
    m->id.gmem = reg_add(reg, "m0.mem", 1);
    m->id.gmemt = reg_add(reg, "m0.memt", 1);
    m->id.gpu_u = reg_add(reg, "m0.u", 1);
    m->id.t[0] = reg_add(reg, "t.cpu", 1);
    m->id.t[1] = reg_add(reg, "m0.t", 1);
    m->id.t[2] = reg_add(reg, "t.ssd", 1);
    m->id.t[3] = reg_add(reg, "t.batt", 1);
    m->id.batt = reg_add(reg, "batt", 1);
    m->id.ac = reg_add(reg, "ac", 1);
    m->id.thermal = reg_add(reg, "thermal", 1);
    for (size_t i = 0; i < m->ncores; i++) m->core_ids[i] = reg_addf(reg, 1, "c.%zu", i);
    m->power_ids[0] = m->id.p_cpu;
    m->power_ids[1] = m->id.p_gpu;
    m->power_ids[2] = m->id.p_ane;
    m->power_ids[3] = m->id.p_dram;
    m->power_ids[4] = m->id.gpu_u;
    init_ioreport(m);
    init_temps(m);
    m->batt = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AppleSmartBattery"));
    init_smc(m);
    for (int i = 0; i < NBKEYS; i++) m->bk[i] = cfstr(bkey_names[i]);
    if (m->batt) {
        m->batt_w_id = reg_add(reg, "batt.w", 10);
        m->has_batt_w_id = true;
    }
    init_fans(m);
    m->agx = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("AGXAccelerator"));
    int tok;
    if (notify_register_check("com.apple.system.thermalpressurelevel", &tok) == NOTIFY_STATUS_OK) {
        m->thermal_token = tok;
        m->have_thermal = true;
    }
    scan(m);
    /* init just scanned: the first sample need not scan again */
    m->last_scan = mono_ns();
    return m;
}

void collector_free(collector_t *m) {
    if (!m) return;
    for (size_t i = 0; i < m->ndisks; i++) IOObjectRelease(m->disks[i].obj);
    if (m->batt) IOObjectRelease(m->batt);
    if (m->agx) IOObjectRelease(m->agx);
    if (m->smc) IOServiceClose(m->smc);
    if (m->ior_prev) CFRelease(m->ior_prev);
    if (m->ior_sub) CFRelease((CFTypeRef)m->ior_sub);
    if (m->ior_chans) CFRelease(m->ior_chans);
    if (m->ior_subbed) CFRelease(m->ior_subbed);
    if (m->hid_services) CFRelease(m->hid_services);
    if (m->hid_client) CFRelease((CFTypeRef)m->hid_client);
    if (m->have_thermal) notify_cancel(m->thermal_token);
    for (int i = 0; i < NKEYS; i++) CFRelease(m->k[i]);
    for (int i = 0; i < NBKEYS; i++) CFRelease(m->bk[i]);
    free(m->pids);
    free(m->smc_list);
    /* mach_host_self() returned a send right */
    mach_port_deallocate(mach_task_self(), m->host);
    fs_free(m->fs);
    free(m->rtbuf);
    free(m);
}

/* ------------------------------------------------------------ sampling */

static void sample_cpu(collector_t *m, sample_t *s) {
    natural_t ncpu = 0;
    processor_info_array_t info = NULL;
    mach_msg_type_number_t cnt = 0;
    if (host_processor_info(m->host, PROCESSOR_CPU_LOAD_INFO, &ncpu, &info, &cnt) != KERN_SUCCESS || !info) return;
    size_t n = ncpu < m->ncores ? ncpu : m->ncores;
    if ((size_t)cnt < n * CPU_STATE_MAX) n = cnt / CPU_STATE_MAX;
    uint32_t cur[MAX_CORES][4];
    /* CPU_STATE_USER 0, SYSTEM 1, IDLE 2, NICE 3 */
    for (size_t i = 0; i < n; i++)
        for (int k = 0; k < 4; k++) cur[i][k] = (uint32_t)info[i * CPU_STATE_MAX + (size_t)k];
    vm_deallocate(mach_task_self(), (vm_address_t)info, cnt * sizeof(integer_t));
    if (m->have_prev) {
        uint64_t tot[4] = {0, 0, 0, 0};
        double grp[2][2] = {{0, 0}, {0, 0}}; /* [e/p][busy,total] */
        for (size_t i = 0; i < n; i++) {
            uint64_t dl[4], all = 0;
            for (int k = 0; k < 4; k++) {
                dl[k] = (uint32_t)(cur[i][k] - m->prev[i][k]); /* u32 counters wrap */
                tot[k] += dl[k];
                all += dl[k];
            }
            if (all == 0) continue;
            uint64_t busy = all - dl[2];
            sample_setf(s, m->core_ids[i], 1, 100 * (double)busy / (double)all);
            int g = i < m->n_e ? 0 : 1;
            grp[g][0] += (double)busy;
            grp[g][1] += (double)all;
        }
        uint64_t all = tot[0] + tot[1] + tot[2] + tot[3];
        if (all > 0) {
            double f = 100 / (double)all;
            sample_setf(s, m->id.cpu, 10, (double)(all - tot[2]) * f);
            sample_setf(s, m->id.usr, 1, (double)tot[0] * f);
            sample_setf(s, m->id.sys, 1, (double)tot[1] * f);
            sample_setf(s, m->id.nice, 1, (double)tot[3] * f);
        }
        if (m->n_e > 0 && grp[0][1] > 0) sample_setf(s, m->id.cpu_e, 1, 100 * grp[0][0] / grp[0][1]);
        if (m->n_e > 0 && grp[1][1] > 0) sample_setf(s, m->id.cpu_p, 1, 100 * grp[1][0] / grp[1][1]);
    }
    memcpy(m->prev, cur, n * sizeof cur[0]);
    m->have_prev = true;
}

static uint64_t sat_sub(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }

static void sample_mem(collector_t *m, sample_t *s, double dt) {
    vm_statistics64_data_t vm;
    mach_msg_type_number_t cnt = HOST_VM_INFO64_COUNT;
    if (host_statistics64(m->host, HOST_VM_INFO64, (host_info64_t)&vm, &cnt) == KERN_SUCCESS) {
        uint64_t pg = m->page;
        uint64_t app = sat_sub(vm.internal_page_count, vm.purgeable_count) * pg;
        uint64_t wired = (uint64_t)vm.wire_count * pg;
        uint64_t compressed = (uint64_t)vm.compressor_page_count * pg;
        uint64_t used = app + wired + compressed;
        uint64_t cache = ((uint64_t)vm.external_page_count + vm.purgeable_count) * pg;
        sample_set(s, m->id.mtotal, (int64_t)(m->mem_total >> 20));
        sample_set(s, m->id.mused, (int64_t)(used >> 20));
        sample_set(s, m->id.mavail, (int64_t)(sat_sub(m->mem_total, used) >> 20));
        sample_set(s, m->id.mcache, (int64_t)(cache >> 20));
        sample_set(s, m->id.mapp, (int64_t)(app >> 20));
        sample_set(s, m->id.mwired, (int64_t)(wired >> 20));
        sample_set(s, m->id.mcomp, (int64_t)(compressed >> 20));
        sample_set(s, m->id.mfree, (int64_t)(((uint64_t)vm.free_count + vm.speculative_count) * pg >> 20));
        if (m->have_prev_vm && dt > 0) {
            const vm_statistics64_data_t *p = &m->prev_vm;
            sample_setf(s, m->id.swin, 1, sig((double)sat_sub(vm.swapins, p->swapins) / dt, 2));
            sample_setf(s, m->id.swout, 1, sig((double)sat_sub(vm.swapouts, p->swapouts) / dt, 2));
            sample_setf(s, m->id.majflt, 1, sig((double)sat_sub(vm.pageins, p->pageins) / dt, 2));
        }
        m->prev_vm = vm;
        m->have_prev_vm = true;
    }
    struct xsw_usage xs;
    size_t len = sizeof xs;
    if (sysctlbyname("vm.swapusage", &xs, &len, NULL, 0) == 0) {
        sample_set(s, m->id.swtotal, (int64_t)(xs.xsu_total >> 20));
        sample_set(s, m->id.swused, (int64_t)(xs.xsu_used >> 20));
    }
}

static void sample_net(collector_t *m, sample_t *s, double dt) {
    if (m->nnets == 0) return;
    size_t len = rt_fetch(m), pos = 0;
    rt_entry_t e;
    while (len && rt_next(m->rtbuf, len, &pos, &e)) {
        for (size_t i = 0; i < m->nnets; i++) {
            net_t *n = &m->nets[i];
            if (n->index != e.index || !n->seen) continue;
            if (n->have_prev && dt > 0 && e.ibytes >= n->prev[0] && e.obytes >= n->prev[1]) {
                sample_setf(s, n->rx, 1, sig((double)(e.ibytes - n->prev[0]) / 1024 / dt, 2));
                sample_setf(s, n->tx, 1, sig((double)(e.obytes - n->prev[1]) / 1024 / dt, 2));
            }
            n->prev[0] = e.ibytes;
            n->prev[1] = e.obytes;
            n->have_prev = true;
            sample_set(s, n->rxt, (int64_t)(e.ibytes >> 20));
            sample_set(s, n->txt, (int64_t)(e.obytes >> 20));
        }
    }
}

static void sample_disk(collector_t *m, sample_t *s, double dt) {
    for (size_t i = 0; i < m->ndisks; i++) {
        disk_t *dk = &m->disks[i];
        uint64_t cur[3];
        if (!disk_stats(m, dk->obj, cur)) continue;
        if (dk->have_prev && dt > 0) {
            sample_setf(s, dk->r, 1, sig((double)sat_sub(cur[0], dk->prev[0]) / 1024 / dt, 2));
            sample_setf(s, dk->w, 1, sig((double)sat_sub(cur[1], dk->prev[1]) / 1024 / dt, 2));
            double u = (double)sat_sub(cur[2], dk->prev[2]) / 1e7 / dt;
            sample_setf(s, dk->u, 1, u < 100 ? u : 100);
        }
        memcpy(dk->prev, cur, sizeof cur);
        dk->have_prev = true;
    }
}

static double energy_j(double v, const char *unit) {
    if (!strcmp(unit, "mJ")) return v / 1e3;
    if (!strcmp(unit, "uJ")) return v / 1e6;
    if (!strcmp(unit, "nJ")) return v / 1e9;
    return v / 1e3;
}

static void sample_power(collector_t *m, uint64_t now_ns) {
    if (!m->have_ior) return;
    ioreport_t *r = &m->ior;
    CFDictionaryRef cur = r->createSamples(m->ior_sub, m->ior_chans, NULL);
    if (!cur) return;
    CFDictionaryRef prev = m->ior_prev;
    uint64_t prev_ns = m->ior_prev_ns;
    m->ior_prev = cur;
    m->ior_prev_ns = now_ns;
    if (!prev) return;
    double dt = (double)(now_ns - prev_ns) / 1e9;
    CFDictionaryRef delta = dt > 0 ? r->createSamplesDelta(prev, cur, NULL) : NULL;
    CFRelease(prev);
    if (!delta) return;
    CFArrayRef arr = CFDictionaryGetValue(delta, m->k[K_CHANNELS]);
    if (!arr || CFGetTypeID(arr) != CFArrayGetTypeID()) {
        CFRelease(delta);
        return;
    }
    double cpu_j = 0, gpu_j = 0, ane_j = 0, dram_j = 0, gpu_busy = 0, gpu_all = 0, gpu0_j = 0;
    bool have_gpu_energy = false;
    CFIndex n = CFArrayGetCount(arr);
    for (CFIndex i = 0; i < n; i++) {
        CFDictionaryRef it = CFArrayGetValueAtIndex(arr, i);
        if (!it) continue;
        char gb[32], nb[64];
        cf_to_str(r->channelGetGroup(it), gb, sizeof gb);
        cf_to_str(r->channelGetChannelName(it), nb, sizeof nb);
        if (!strcmp(gb, "Energy Model")) {
            if (strstr(nb, "DTL")) continue; /* skip the per-state "DTL" breakdowns */
            char ub[8];
            cf_to_str(r->channelGetUnitLabel(it), ub, sizeof ub);
            double j = energy_j((double)r->simpleGetIntegerValue(it, 0), ub);
            if (!strcmp(nb, "CPU Energy")) cpu_j += j;
            else if (!strcmp(nb, "GPU Energy")) {
                gpu_j += j;
                have_gpu_energy = true;
            } else if (starts_with(nb, "GPU") && !starts_with(nb, "GPU SRAM")) gpu0_j += j;
            else if (starts_with(nb, "ANE")) ane_j += j;
            else if (starts_with(nb, "DRAM")) dram_j += j;
        } else if (!strcmp(gb, "GPU Stats") && !strcmp(nb, "GPUPH")) {
            int32_t sc = r->stateGetCount(it);
            for (int32_t k = 0; k < sc; k++) {
                double res = (double)r->stateGetResidency(it, k);
                char sb[32];
                cf_to_str(r->stateGetNameForIndex(it, k), sb, sizeof sb);
                gpu_all += res;
                if (strcmp(sb, "OFF") && strcmp(sb, "IDLE") && strcmp(sb, "DOWN")) gpu_busy += res;
            }
        }
    }
    CFRelease(delta);
    if (!have_gpu_energy) gpu_j = gpu0_j;
    double vals[5] = {cpu_j / dt, gpu_j / dt, ane_j / dt, dram_j / dt, gpu_all > 0 ? 100 * gpu_busy / gpu_all : 0};
    for (int i = 0; i < 5; i++) {
        m->power_last[i] = vals[i];
        m->power_have[i] = i < 4 || gpu_all > 0;
    }
}

static void sample_smc(collector_t *m, sample_t *s) {
    m->sys_from_smc = false;
    if (!m->smc) return;
    float w;
    if (m->have_smc_sys && smc_read_float(m->smc, fourcc("PSTR"), m->smc_sys, &w) && w > 0) {
        sample_setf(s, m->id.p_sys, 10, w);
        m->sys_from_smc = true;
    }
    if (m->have_smc_disp && smc_read_float(m->smc, m->smc_disp_key, m->smc_disp, &w) && w >= 0) sample_setf(s, m->id.p_disp, 10, w);
}

/* Unified memory the GPU has in use / has allocated (bytes -> MiB). */
static void sample_gpu_mem(collector_t *m, sample_t *s) {
    if (!m->agx) return;
    CFTypeRef ps = IORegistryEntryCreateCFProperty(m->agx, m->k[K_PERF], NULL, 0);
    if (!ps) return;
    int64_t used, alloc;
    if (CFGetTypeID(ps) == CFDictionaryGetTypeID() && dict_i64(ps, m->k[K_GIN], &used) && dict_i64(ps, m->k[K_GALLOC], &alloc) &&
        used >= 0 && alloc > 0) {
        sample_set(s, m->id.gmem, used >> 20);
        sample_set(s, m->id.gmemt, alloc >> 20);
    }
    CFRelease(ps);
}

static bool batt_prop(collector_t *m, CFStringRef key, int64_t *out) {
    CFTypeRef p = IORegistryEntryCreateCFProperty(m->batt, key, NULL, 0);
    if (!p) return false;
    bool ok = cf_to_i64(p, out);
    CFRelease(p);
    return ok;
}

static void sample_battery(collector_t *m, sample_t *s) {
    if (!m->batt) return;
    CFTypeRef t = IORegistryEntryCreateCFProperty(m->batt, m->k[K_TELEMETRY], NULL, 0);
    if (t) {
        int64_t mw;
        if (CFGetTypeID(t) == CFDictionaryGetTypeID() && !m->sys_from_smc && dict_i64(t, m->k[K_SYS_LOAD], &mw) && mw > 0)
            sample_setf(s, m->id.p_sys, 10, (double)mw / 1000);
        CFRelease(t);
    }
    int64_t cur, max, e;
    if (batt_prop(m, m->k[K_CUR_CAP], &cur) && batt_prop(m, m->k[K_MAX_CAP], &max) && max > 0)
        sample_setf(s, m->id.batt, 1, 100 * (double)cur / (double)max);
    if (batt_prop(m, m->k[K_EXT], &e)) sample_set(s, m->id.ac, e);
}

/* Battery power: + charging, - discharging (Voltage mV x Amperage mA). */
static bool battery_watts(collector_t *m, double *w) {
    int64_t v, a;
    if (!m->batt || !batt_prop(m, m->bk[B_VOLTAGE], &v) || !batt_prop(m, m->bk[B_AMPERAGE], &a)) return false;
    *w = (double)v * (double)a / 1e6;
    return true;
}

static void read_temps(collector_t *m) {
    if (!m->have_hid) return;
    double sum[4] = {0}, max[4] = {-1000, -1000, -1000, -1000}, cnt[4] = {0};
    for (size_t i = 0; i < m->ntemps; i++) {
        CFTypeRef ev = m->hid.serviceCopyEvent(m->temps[i].svc, 15, 0, 0);
        if (!ev) continue;
        double v = m->hid.eventGetFloatValue(ev, 15 << 16);
        CFRelease(ev);
        /* NaN fails every comparison: test the positive way */
        if (!(v > 0 && v <= 150)) continue;
        int k = m->temps[i].kind;
        sum[k] += v;
        cnt[k] += 1;
        if (v > max[k]) max[k] = v;
    }
    for (int k = 0; k < 4; k++) {
        /* CPU: hottest die sensor (what throttling reacts to); others: average */
        m->temp_have[k] = cnt[k] > 0;
        m->temp_last[k] = k == 0 ? max[k] : (cnt[k] > 0 ? sum[k] / cnt[k] : 0);
    }
}

/* Every pid, in a buffer grown to what the kernel reports (plus slack for
 * processes started meanwhile; a full buffer is grown and asked again). */
static int list_all_pids(collector_t *m) {
    for (;;) {
        int need = proc_listallpids(NULL, 0);
        size_t want = (size_t)(need > 64 ? need : 64) + 64;
        if (m->npids < want) {
            m->npids = want + want / 4;
            m->pids = xrealloc(m->pids, m->npids * sizeof *m->pids);
        }
        int n = proc_listallpids(m->pids, (int)(m->npids * sizeof *m->pids));
        if (n <= 0) return 0;
        if ((size_t)n < m->npids) return n;
        m->npids *= 2;
        m->pids = xrealloc(m->pids, m->npids * sizeof *m->pids);
    }
}

static void scan_procs(collector_t *m, sample_t *s) {
    /* sized from the kernel's count: a fixed 8192-entry buffer cut the list
     * (and the counts) on hosts with more processes */
    int n = list_all_pids(m);
    if (n <= 0) return;
    pid_t *pids = m->pids;
    int64_t ag[3] = {0, 0, 0};
    for (int i = 0; i < n; i++) {
        char nb[64];
        int k = proc_name(pids[i], nb, sizeof nb);
        if (k <= 0) continue;
        nb[k < (int)sizeof nb ? k : (int)sizeof nb - 1] = 0;
        int a = agent_kind(nb);
        if (a >= 0) ag[a]++;
    }
    sample_set(s, m->id.procs, n);
    for (int k = 0; k < 3; k++) sample_set(s, m->id.ag[k], ag[k]);
}

int collector_sample(collector_t *m, sample_t *s) {
    uint64_t now = mono_ns();
    double dt = m->prev_ns > 0 ? (double)(now - m->prev_ns) / 1e9 : 0;
    m->prev_ns = now;
    uint64_t pt = cpu_ns();
    if (now - m->last_scan > 60000000000ULL) {
        m->last_scan = now;
        scan(m);
    }
    mark(m, 0, &pt);
    sample_cpu(m, s);
    double la[3];
    if (getloadavg(la, 3) == 3) {
        sample_setf(s, m->id.load1, 100, la[0]);
        sample_setf(s, m->id.load5, 100, la[1]);
        sample_setf(s, m->id.load15, 100, la[2]);
    }
    mark(m, 1, &pt);
    sample_mem(m, s, dt);
    mark(m, 2, &pt);
    sample_net(m, s, dt);
    mark(m, 3, &pt);
    sample_disk(m, s, dt);
    fs_sample(m->fs, m->reg, s, now);
    mark(m, 4, &pt);
    /* IOReport sampling costs ~4.5 ms of CPU, so it runs every 4 s; counters
     * are cumulative, so energy stays exact and the held power is the 4 s average */
    if (m->ior_prev_ns == 0 || now - m->ior_prev_ns >= IOR_EVERY_NS) sample_power(m, now);
    for (int i = 0; i < 5; i++)
        if (m->power_have[i]) sample_setf(s, m->power_ids[i], i == 4 ? 1 : 10, m->power_last[i]);
    mark(m, 5, &pt);
    /* SMC first: the battery's SystemLoad is the fallback when PSTR is
     * missing or fails to read this sample */
    sample_smc(m, s);
    sample_battery(m, s);
    sample_gpu_mem(m, s);
    mark(m, 6, &pt);
    if (m->last_slow == 0 || now - m->last_slow >= 10000000000ULL) {
        m->last_slow = now;
        read_temps(m);
        read_fans(m);
        m->has_batt_w_last = battery_watts(m, &m->batt_w_last);
    }
    for (size_t k = 0; k < m->nfans; k++)
        if (m->fan_has_last[k]) sample_setf(s, m->fan_ids[k], 1, m->fan_last[k]);
    if (m->has_batt_w_id && m->has_batt_w_last) sample_setf(s, m->batt_w_id, 10, m->batt_w_last);
    for (int i = 0; i < 4; i++)
        if (m->temp_have[i]) sample_setf(s, m->id.t[i], 1, m->temp_last[i]);
    mark(m, 7, &pt);
    if (m->have_thermal) {
        uint64_t st = 0;
        if (notify_get_state(m->thermal_token, &st) == NOTIFY_STATUS_OK) sample_set(s, m->id.thermal, (int64_t)(st < 100 ? st : 100));
    }
    mark(m, 8, &pt);
    if (m->last_procs == 0 || now - m->last_procs >= 30000000000ULL) {
        m->last_procs = now;
        scan_procs(m, s);
    }
    mark(m, 9, &pt);
    return 0;
}

static bool ipv4_of(const char *name, char *buf, size_t cap) {
    struct ifaddrs *ifap = NULL;
    if (getifaddrs(&ifap) != 0) return false;
    bool ok = false;
    for (struct ifaddrs *it = ifap; it && !ok; it = it->ifa_next) {
        if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET || strcmp(it->ifa_name, name)) continue;
        ok = inet_ntop(AF_INET, &((const struct sockaddr_in *)(const void *)it->ifa_addr)->sin_addr, buf, (socklen_t)cap) != NULL;
    }
    freeifaddrs(ifap);
    return ok;
}

void collector_info(collector_t *m, buf_t *out) {
    buf_cstr(out, "os=macos\n");
    fs_info(m->fs, out);
    buf_printf(out, "cpu=%s\ncores=%zu\n", m->cpu_name, m->ncores);
    if (m->n_e > 0) buf_printf(out, "cores.e=%zu\n", m->n_e);
    struct timeval bt;
    size_t bl = sizeof bt;
    if (sysctlbyname("kern.boottime", &bt, &bl, NULL, 0) == 0 && bt.tv_sec > 0) buf_printf(out, "boot=%lld\n", (long long)bt.tv_sec);
    if (m->have_ior) buf_printf(out, "gpu.m0=%s GPU\n", m->cpu_name);
    for (size_t i = 0; i < m->nnets; i++) {
        buf_printf(out, "if.%s=%s\n", m->nets[i].name, m->nets[i].kind);
        char ab[32];
        if (ipv4_of(m->nets[i].name, ab, sizeof ab)) buf_printf(out, "addr.%s=%s\n", m->nets[i].name, ab);
    }
    if (!m->have_ior) buf_cstr(out, "note.power=IOReport unavailable\n");
    for (size_t k = 0; k < m->nfans; k++) {
        buf_printf(out, "fan.%zu=Fan %zu\n", k, k + 1);
        char mb[64];
        if (m->fan_has_max[k]) buf_printf(out, "fan.%zu.max=%s\n", k, zfmt(mb, sizeof mb, m->fan_max[k], 0));
    }
    if (m->smc || m->batt) buf_cstr(out, "sensors=1\n");
}

static bool battery(collector_t *m, const sample_t *s, battery_t *b) {
    if (!m->batt) return false;
    memset(b, 0, sizeof *b);
    int64_t cur, max, v;
    if (batt_prop(m, m->k[K_CUR_CAP], &cur) && batt_prop(m, m->k[K_MAX_CAP], &max) && max > 0) {
        b->has_pct = true;
        b->pct = 100 * (double)cur / (double)max;
    }
    if ((b->has_cycles = batt_prop(m, m->bk[B_CYCLES], &v))) b->cycles = (double)v;
    if ((b->has_design_cycles = batt_prop(m, m->bk[B_DESIGN_CYCLES], &v))) b->design_cycles = (double)v;
    if ((b->has_volts = batt_prop(m, m->bk[B_VOLTAGE], &v))) b->volts = (double)v / 1000;
    if ((b->has_amps = batt_prop(m, m->bk[B_AMPERAGE], &v))) b->amps = (double)v / 1000;
    if (b->has_volts && b->has_amps) {
        b->has_watts = true;
        b->watts = b->volts * b->amps;
    }
    bool ext = batt_prop(m, m->k[K_EXT], &v) && v != 0;
    bool charging = batt_prop(m, m->bk[B_CHARGING], &v) && v != 0;
    bool full = batt_prop(m, m->bk[B_FULL], &v) && v != 0;
    b->state = charging ? "charging" : full ? "full" : ext ? "on AC, not charging" : "discharging";
    bool hm = false;
    int64_t mins = 0;
    if (charging) hm = batt_prop(m, m->bk[B_TO_FULL], &mins);
    else if (!ext) hm = batt_prop(m, m->bk[B_TO_EMPTY], &mins);
    if (hm && mins > 0 && mins < 65535) {
        b->has_minutes = true;
        b->minutes = (double)mins;
    }
    CFTypeRef dd = IORegistryEntryCreateCFProperty(m->batt, m->bk[B_DATA], NULL, 0);
    if (dd) {
        if (CFGetTypeID(dd) == CFDictionaryGetTypeID()) {
            int64_t design, raw;
            bool hd = dict_i64(dd, m->bk[B_DESIGN_CAP], &design);
            bool hr = dict_i64(dd, m->bk[B_RAW_MAX], &raw) || dict_i64(dd, m->bk[B_NOMINAL], &raw);
            if ((b->has_design_mah = hd)) b->design_mah = (double)design;
            if ((b->has_full_mah = hr)) b->full_mah = (double)raw;
            if (hd && hr && design > 0) {
                b->has_health = true;
                b->health = 100 * (double)raw / (double)design;
            }
        }
        CFRelease(dd);
    }
    CFTypeRef ad = IORegistryEntryCreateCFProperty(m->batt, m->bk[B_ADAPTER], NULL, 0);
    if (ad) {
        if (ext && CFGetTypeID(ad) == CFDictionaryGetTypeID() && dict_i64(ad, m->bk[B_WATTS], &v)) {
            b->has_adapter_w = true;
            b->adapter_w = (double)v;
        }
        CFRelease(ad);
    }
    /* Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor */
    if (batt_prop(m, m->bk[B_TEMP], &v)) {
        b->has_temp = true;
        b->temp = (double)v / 100;
    } else if (sample_get(s, m->id.t[3]) != MISSING) {
        b->has_temp = true;
        b->temp = (double)sample_get(s, m->id.t[3]);
    }
    return true;
}

/* Every SMC temperature, power, voltage and current key, once (about 0.4 s
 * on an M1 Pro: 2000+ keys, one call each). */
static void enumerate_smc(collector_t *m) {
    m->smc_enumerated = true;
    if (!m->smc) return;
    uint32_t n = smc_key_count(m->smc);
    for (uint32_t i = 0; i < n && i < 8192; i++) {
        uint32_t key, inf[2];
        if (!smc_key_at(m->smc, i, &key)) continue;
        char kb[4] = {(char)(key >> 24), (char)(key >> 16), (char)(key >> 8), (char)key};
        const char *grp, *what;
        if (!sensors_smc_group(kb, 4, &grp, &what)) continue;
        if (!smc_key_info(m->smc, key, inf) || !smc_numeric_type(inf)) continue;
        double v;
        if (!smc_read_value(m->smc, key, inf, &v)) continue;
        if (!smc_plausible(kb[0], v)) continue;
        if (m->smc_n == m->smc_cap) {
            m->smc_cap = m->smc_cap ? m->smc_cap * 2 : 64;
            m->smc_list = xrealloc(m->smc_list, m->smc_cap * sizeof *m->smc_list);
        }
        m->smc_list[m->smc_n++] =
            (smc_entry_t){.key = key, .info = {inf[0], inf[1]}, .group = grp, .what = what, .has_value = true, .rail = kb[0] != 'T', .value = v};
    }
    m->smc_temps_ns = mono_ns();
}

/* Sensor list for the sensors panel (docs/PROTOCOL.md, `N`). SMC reads cost
 * about 90 us each and there are hundreds of keys, so each refresh (at most
 * every 4 s, however many clients ask) re-reads a slice of them in turn: 40
 * temperatures and 8 rails, about 4 ms. */
void collector_sensor_list(collector_t *m, buf_t *out, const sample_t *s) {
    if (!m->smc_enumerated) enumerate_smc(m);
    uint64_t now = mono_ns();
    if (now > m->smc_temps_ns && now - m->smc_temps_ns >= 4000000000ULL) {
        m->smc_temps_ns = now;
        if (m->smc) {
            size_t n = m->smc_n, temps = 0, rails = 0;
            for (size_t i = 0; i < n && temps < 40; i++) {
                m->smc_tcur = (m->smc_tcur + 1) % n;
                smc_entry_t *k = &m->smc_list[m->smc_tcur];
                if (k->rail) continue;
                k->has_value = smc_read_value(m->smc, k->key, k->info, &k->value);
                temps++;
            }
            for (size_t i = 0; i < n && rails < 8; i++) {
                m->smc_rcur = (m->smc_rcur + 1) % n;
                smc_entry_t *k = &m->smc_list[m->smc_rcur];
                if (!k->rail) continue;
                k->has_value = smc_read_value(m->smc, k->key, k->info, &k->value);
                rails++;
            }
        }
    }
    for (size_t i = 0; i < m->smc_n; i++) {
        const smc_entry_t *k = &m->smc_list[i];
        char kb[5] = {(char)(k->key >> 24), (char)(k->key >> 16), (char)(k->key >> 8), (char)k->key, 0};
        char lb[64];
        if (k->what[0]) snprintf(lb, sizeof lb, "%s %s", k->what, kb);
        else snprintf(lb, sizeof lb, "%s", kb);
        const char *unit = kb[0] == 'T' ? "C" : kb[0] == 'P' ? "W" : kb[0] == 'V' ? "V" : "A";
        bool hv = k->has_value && smc_plausible(kb[0], k->value);
        sensors_write_row(out, k->group, lb, unit, hv, k->value, false, 0);
    }
    for (size_t k = 0; k < m->nfans; k++) {
        char lb[16];
        snprintf(lb, sizeof lb, "Fan %zu", k + 1);
        sensors_write_row(out, "fans", lb, "rpm", m->fan_has_last[k], m->fan_last[k], m->fan_has_max[k], m->fan_max[k]);
    }
    battery_t b;
    if (battery(m, s, &b)) battery_write(&b, out);
}

void collector_profile(collector_t *m, bool enable, size_t n) {
    if (enable) {
        memset(m->prof_ns, 0, sizeof m->prof_ns);
        return;
    }
    for (int i = 0; i < NPROF; i++) out_printf("  %s: %llu us\n", prof_names[i], (unsigned long long)(m->prof_ns[i] / (n ? n : 1) / 1000));
}
#endif

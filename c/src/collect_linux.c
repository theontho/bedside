/* Linux sampler (port of collect_linux.zig): /proc and /sys through file
 * descriptors kept open and re-read with pread, NVML through dlopen, RAPL
 * through the vitals-rapl helper. No process is spawned per sample. */
#ifdef __linux__
#include <ctype.h>
#include <math.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "collect_linux.h"
#include "fs.h"
#include "parse.h"
#include "rapl.h"
#include "sensors.h"

#define MAX_CORES 256
#define MAX_ITEMS 32
#define MAX_CORETEMPS 128
#define NS_PER_S 1000000000ULL
#define RESCAN_NS (60 * NS_PER_S)
#define SLOW_NS (30 * NS_PER_S)
/* CPU frequency and per-core temperatures change slowly and some of their
 * reads cost an IPI per CPU, so they are read every 5 s and held. */
#define MEDIUM_NS (5 * NS_PER_S)
#define USER_HZ 100

typedef struct {
    char *name;
    uint32_t r, w, u;
    bool has_prev, seen;
    uint64_t prev[3];
} disk_t;

typedef struct {
    char *name;
    const char *kind;
    uint32_t rx, tx, rxt, txt;
    bool has_prev, seen;
    uint64_t prev[2];
} net_t;

typedef struct {
    char *name;
    int fd;
    uint32_t id;
    bool has_last;
    int64_t last;
} temp_t;

enum { P_TEMPS, P_RAPL, P_NVML, P_AMD, P_PROCS, P_STAT, P_PSI, P_MEM, P_DISKNET, P_COUNT };
static const char *prof_names[P_COUNT] = {"temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"};

struct collector {
    registry_t *reg;
    buf_t buf;
    cpu_ticks_t *cores_prev, *cores_cur;
    size_t ncores;
    bool has_total_prev, has_forks_prev;
    cpu_ticks_t total_prev;
    uint64_t forks_prev;
    uint64_t prev_ns;
    int fd_stat, fd_load, fd_mem, fd_vm, fd_disk, fd_net, fd_psi[3], fd_arc;
    bool psi_has[3][2];
    uint64_t psi_prev[3][2];
    bool has_vm_prev, has_arc_prev;
    vmstat_t vm_prev;
    arc_t arc_prev;
    int zram[8];
    size_t nzram;
    disk_t disks[MAX_ITEMS];
    size_t ndisks;
    net_t nets[MAX_ITEMS];
    size_t nnets;
    temp_t temps[MAX_ITEMS];
    size_t ntemps;
    amd_t amd;
    nvml_t *nv;
    uint32_t nv_ids[NVML_MAX_DEVS][12];
    /* slow NVML fields held between refreshes: limit, fan, pstate */
    bool nv_slow_has[NVML_MAX_DEVS][3];
    double nv_slow_limit[NVML_MAX_DEVS];
    uint32_t nv_slow_fan[NVML_MAX_DEVS];
    int32_t nv_slow_pstate[NVML_MAX_DEVS];
    uint64_t last_slow_dev;
    size_t nv_paged;
    rapl_t rapl;
    uint64_t last_scan, last_slow;
    fs_t *fs;
    char cpu_name[49]; /* cleanCpuName into 48 bytes */
    bool has_boot;
    int64_t boot_time;
    /* CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo */
    int freq_fds[MAX_CORES];
    size_t nfreq;
    int fd_cpuinfo;
    bool has_mhz;
    double mhz_last;
    uint64_t last_medium;
    /* Intel coretemp "Core K" sensors mapped to logical CPUs (t.c.N) */
    int ct_fds[MAX_CORETEMPS];
    size_t nct;
    bool ct_has[MAX_CORETEMPS];
    int64_t ct_last[MAX_CORETEMPS];
    int16_t ct_of_cpu[MAX_CORES];
    uint32_t ct_ids[MAX_CORES];
    bool ct_scanned;
    col_shared_t shared;
    struct {
        uint32_t cpu, usr, sys, iow, nice, load1, load5, load15, mhz, run, blk, forks, psi[6], mtotal, mavail, mused,
            mcache, mfree, mwired, mapp, swused, swtotal, swin, swout, majflt, zorig, zmem, arc, archit, pkg, core,
            procs, ag[3];
    } id;
    uint32_t core_ids[MAX_CORES];
    bool profile;
    uint64_t prof_ns[P_COUNT];
    /* every hwmon reading: the sensors panel (on demand), t.board and fan.N */
    hwmon_t hw;
    bool has_board_id, has_batt_id;
    uint32_t board_id, batt_id;
    uint32_t fan_ids[16];
    uint16_t fan_items[16];
    size_t nfans;
};

static int open_ro(const char *p) { return open(p, O_RDONLY | O_CLOEXEC); }

long pread_small(int fd, char *buf, size_t cap) {
    if (fd < 0 || cap == 0) return -1;
    size_t n = 0;
    while (n + 1 < cap) {
        ssize_t r = pread(fd, buf + n, cap - 1 - n, (off_t)n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (r == 0) break;
        n += (size_t)r;
    }
    buf[n] = 0;
    return (long)n;
}

/* Whole file at fd into c->buf (grown as needed, unlike Zig's fixed 256 KiB). */
static const char *read_fd(collector_t *c, int fd, size_t *len) {
    if (fd < 0) return NULL;
    size_t n = 0;
    for (;;) {
        if (c->buf.cap - n < 4096) buf_reserve(&c->buf, c->buf.cap ? c->buf.cap : 262144);
        ssize_t r = pread(fd, c->buf.p + n, c->buf.cap - n, (off_t)n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return NULL;
        }
        if (r == 0) break;
        n += (size_t)r;
        if (n > ((size_t)64 << 20)) break;
    }
    c->buf.len = n;
    *len = n;
    return (const char *)c->buf.p;
}

static bool read_num(int fd, uint64_t *v) {
    char b[64];
    long n = pread_small(fd, b, sizeof b);
    if (n < 0) return false;
    size_t s = 0, e = (size_t)n;
    while (s < e && (b[s] == ' ' || b[s] == '\n')) s++;
    while (e > s && (b[e - 1] == ' ' || b[e - 1] == '\n')) e--;
    return parse_u64(b + s, e - s, v);
}

static bool read_signed(int fd, int64_t *v) {
    char b[64];
    long n = pread_small(fd, b, sizeof b);
    return n >= 0 && parse_i64(b, (size_t)n, v);
}

static int64_t u2i(uint64_t v) { return v > INT64_MAX ? INT64_MAX : (int64_t)v; }
static uint64_t subs(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }
static int64_t milli_to_unit(int64_t v) { return div_floor(sat_add(v, 500), 1000); }

/* ------------------------------------------------------------ setup */

static void register_fixed(collector_t *c) {
    registry_t *r = c->reg;
    c->id.cpu = reg_add(r, "cpu", 10);
    c->id.usr = reg_add(r, "cpu.usr", 1);
    c->id.sys = reg_add(r, "cpu.sys", 1);
    c->id.iow = reg_add(r, "cpu.iow", 1);
    c->id.nice = reg_add(r, "cpu.nice", 1);
    c->id.load1 = reg_add(r, "load1", 100);
    c->id.load5 = reg_add(r, "load5", 100);
    c->id.load15 = reg_add(r, "load15", 100);
    c->id.run = reg_add(r, "procs.run", 1);
    c->id.blk = reg_add(r, "procs.blk", 1);
    c->id.forks = reg_add(r, "forks", 1);
    static const char *pn[6] = {"psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"};
    for (int i = 0; i < 6; i++) c->id.psi[i] = reg_add(r, pn[i], 1);
    c->id.mtotal = reg_add(r, "mem.total", 1);
    c->id.mavail = reg_add(r, "mem.avail", 1);
    c->id.mused = reg_add(r, "mem.used", 1);
    c->id.mcache = reg_add(r, "mem.cache", 1);
    c->id.mfree = reg_add(r, "mem.free", 1);
    c->id.mwired = reg_add(r, "mem.wired", 1);
    c->id.mapp = reg_add(r, "mem.app", 1);
    c->id.swused = reg_add(r, "swap.used", 1);
    c->id.swtotal = reg_add(r, "swap.total", 1);
    c->id.swin = reg_add(r, "swap.in", 1);
    c->id.swout = reg_add(r, "swap.out", 1);
    c->id.majflt = reg_add(r, "majflt", 1);
    c->id.procs = reg_add(r, "procs", 1);
    c->id.ag[0] = reg_add(r, "ag.claude", 1);
    c->id.ag[1] = reg_add(r, "ag.codex", 1);
    c->id.ag[2] = reg_add(r, "ag.node", 1);
    if (c->fd_arc >= 0) {
        c->id.arc = reg_add(r, "arc.size", 1);
        c->id.archit = reg_add(r, "arc.hit", 1);
    }
}

static void open_freq(collector_t *c) {
    for (size_t i = 0; i < MAX_CORES; i++) {
        char p[96];
        snprintf(p, sizeof p, "/sys/devices/system/cpu/cpu%zu/cpufreq/scaling_cur_freq", i);
        int fd = open_ro(p);
        if (fd < 0) break;
        c->freq_fds[i] = fd;
        c->nfreq++;
    }
    if (c->nfreq == 0) {
        c->fd_cpuinfo = open_ro("/proc/cpuinfo");
        if (c->fd_cpuinfo < 0) return;
    }
    c->id.mhz = reg_add(c->reg, "cpu.mhz", 1);
}

static bool read_mhz(collector_t *c, double *out) {
    if (c->nfreq > 0) {
        double sum = 0;
        size_t n = 0;
        for (size_t i = 0; i < c->nfreq; i++) {
            uint64_t v;
            if (!read_num(c->freq_fds[i], &v)) continue;
            sum += (double)v;
            n++;
        }
        if (!n) return false;
        *out = sum / (double)n / 1000;
        return true;
    }
    size_t len;
    const char *text = read_fd(c, c->fd_cpuinfo, &len);
    return text && parse_cpuinfo_mhz(text, len, out);
}

static uint64_t topo_value(size_t cpu, const char *what, bool *ok) {
    char p[128], b[32];
    snprintf(p, sizeof p, "/sys/devices/system/cpu/cpu%zu/topology/%s", cpu, what);
    const char *s = read_small(p, b, sizeof b);
    uint64_t v = 0;
    *ok = s != NULL;
    if (s && !parse_u64(s, strlen(s), &v)) return UINT64_MAX;
    return v;
}

/* Map coretemp "Core K" inputs of package P to the logical CPUs whose
 * topology says (package P, core K). AMD k10temp has no per-core value. */
static void scan_core_temps(collector_t *c, const char *hw) {
    char p[256], lb[128];
    uint64_t pkg = 0;
    snprintf(p, sizeof p, "/sys/class/hwmon/%s/device", hw);
    ssize_t n = readlink(p, lb, sizeof lb - 1);
    if (n > 0) {
        lb[n] = 0;
        const char *base = strrchr(lb, '/');
        base = base ? base + 1 : lb;
        const char *dot = strrchr(base, '.');
        if (dot && !parse_u64(dot + 1, strlen(dot + 1), &pkg)) pkg = 0;
    }
    for (size_t k = 1; k < 256; k++) {
        char vb[32];
        snprintf(p, sizeof p, "/sys/class/hwmon/%s/temp%zu_label", hw, k);
        const char *label = read_small(p, vb, sizeof vb);
        if (!label) {
            if (k > 2) break;
            continue;
        }
        uint32_t core;
        if (!core_label(label, &core)) continue;
        if (c->nct == MAX_CORETEMPS) return;
        snprintf(p, sizeof p, "/sys/class/hwmon/%s/temp%zu_input", hw, k);
        int fd = open_ro(p);
        if (fd < 0) continue;
        size_t slot = c->nct++;
        c->ct_fds[slot] = fd;
        for (size_t cpu = 0; cpu < MAX_CORES; cpu++) {
            bool ok;
            /* Zig reads core_id and physical_package_id into one buffer, so
             * its comparison sees the package id twice; this matches the
             * documented intent (core K of package P) instead. */
            uint64_t cid = topo_value(cpu, "core_id", &ok);
            if (!ok) break;
            uint64_t ppid = topo_value(cpu, "physical_package_id", &ok);
            if (!ok) ppid = 0;
            if (cid == UINT64_MAX) cid = 999999;
            if (ppid == UINT64_MAX) ppid = 0;
            if (cid != core || ppid != pkg) continue;
            c->ct_of_cpu[cpu] = (int16_t)slot;
            c->ct_ids[cpu] = reg_addf(c->reg, 1, "t.c.%zu", cpu);
        }
    }
}

static void read_cpu_name(collector_t *c) {
    buf_t b = {0};
    if (read_file("/proc/stat", (size_t)64 << 20, &b) == 0)
        c->has_boot = parse_btime((const char *)b.p, b.len, &c->boot_time);
    buf_clear(&b);
    snprintf(c->cpu_name, sizeof c->cpu_name, "CPU");
    if (read_file("/proc/cpuinfo", (size_t)64 << 20, &b) == 0) {
        lines_t it = lines_init((const char *)b.p, b.len);
        str_t line;
        while (lines_next(&it, &line)) {
            if (line.n < 10 || memcmp(line.p, "model name", 10) != 0) continue;
            const char *colon = memchr(line.p, ':', line.n);
            if (!colon) continue;
            const char *s = colon + 1, *e = line.p + line.n;
            while (s < e && *s == ' ') s++;
            while (e > s && e[-1] == ' ') e--;
            char raw[256];
            snprintf(raw, sizeof raw, "%.*s", (int)(e - s), s);
            clean_cpu_name(raw, c->cpu_name, sizeof c->cpu_name);
            break;
        }
    }
    buf_free(&b);
}

/* ------------------------------------------------------------ discovery */

static disk_t *find_disk(collector_t *c, const char *name, size_t len) {
    for (size_t i = 0; i < c->ndisks; i++)
        if (strlen(c->disks[i].name) == len && !memcmp(c->disks[i].name, name, len)) return &c->disks[i];
    return NULL;
}

static net_t *find_net(collector_t *c, const char *name, size_t len) {
    for (size_t i = 0; i < c->nnets; i++)
        if (strlen(c->nets[i].name) == len && !memcmp(c->nets[i].name, name, len)) return &c->nets[i];
    return NULL;
}

static void scan_disks(collector_t *c) {
    strv_t names = {0};
    if (list_dir("/sys/block", &names)) return;
    for (size_t i = 0; i < c->ndisks; i++) c->disks[i].seen = false;
    static const char *skip[] = {"loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"};
    for (size_t i = 0; i < names.n; i++) {
        const char *name = names.v[i];
        bool bad = false;
        for (size_t k = 0; k < ARRAY_LEN(skip); k++)
            if (starts_with(name, skip[k])) bad = true;
        if (bad) continue;
        char p[512];
        snprintf(p, sizeof p, "/sys/block/%s/device", name);
        if (!path_exists(p)) continue;
        disk_t *d = find_disk(c, name, strlen(name));
        if (!d) {
            if (c->ndisks == MAX_ITEMS) continue;
            d = &c->disks[c->ndisks++];
            memset(d, 0, sizeof *d);
            d->name = xstrdup(name);
            d->r = reg_addf(c->reg, 1, "d.%s.r", name);
            d->w = reg_addf(c->reg, 1, "d.%s.w", name);
            d->u = reg_addf(c->reg, 1, "d.%s.u", name);
        }
        d->seen = true;
    }
    strv_free(&names);
}

static void scan_nets(collector_t *c) {
    strv_t names = {0};
    if (list_dir("/sys/class/net", &names)) return;
    for (size_t i = 0; i < c->nnets; i++) c->nets[i].seen = false;
    for (size_t i = 0; i < names.n; i++) {
        const char *name = names.v[i];
        const char *kind;
        char p[512];
        if (starts_with(name, "tailscale")) {
            kind = "tailscale";
        } else if (starts_with(name, "wg")) {
            kind = "vpn";
        } else {
            snprintf(p, sizeof p, "/sys/class/net/%s/device", name);
            if (!path_exists(p)) continue;
            snprintf(p, sizeof p, "/sys/class/net/%s/wireless", name);
            bool wireless = path_exists(p);
            snprintf(p, sizeof p, "/sys/class/net/%s/phy80211", name);
            wireless = wireless || path_exists(p);
            kind = wireless ? "wifi" : "ether";
        }
        net_t *n = find_net(c, name, strlen(name));
        if (!n) {
            if (c->nnets == MAX_ITEMS) continue;
            n = &c->nets[c->nnets++];
            memset(n, 0, sizeof *n);
            n->name = xstrdup(name);
            n->kind = kind;
            n->rx = reg_addf(c->reg, 1, "n.%s.rx", name);
            n->tx = reg_addf(c->reg, 1, "n.%s.tx", name);
            n->rxt = reg_addf(c->reg, 1, "n.%s.rxtot", name);
            n->txt = reg_addf(c->reg, 1, "n.%s.txtot", name);
        }
        n->seen = true;
    }
    strv_free(&names);
}

static void add_temp(collector_t *c, const char *name, const char *path) {
    for (size_t i = 0; i < c->ntemps; i++)
        if (!strcmp(c->temps[i].name, name)) return;
    if (c->ntemps == MAX_ITEMS) return;
    int fd = open_ro(path);
    if (fd < 0) return;
    temp_t *t = &c->temps[c->ntemps++];
    memset(t, 0, sizeof *t);
    t->fd = fd;
    t->name = xstrdup(name);
    t->id = reg_addf(c->reg, 1, "t.%s", name);
}

static void scan_temps(collector_t *c) {
    strv_t hws = {0};
    if (list_dir("/sys/class/hwmon", &hws)) return;
    size_t nvme_n = 0;
    for (size_t i = 0; i < hws.n; i++) {
        const char *hw = hws.v[i];
        char p[512], ib[512], vb[64];
        snprintf(p, sizeof p, "/sys/class/hwmon/%s/name", hw);
        const char *name = read_small(p, vb, sizeof vb);
        if (!name) continue;
        snprintf(ib, sizeof ib, "/sys/class/hwmon/%s/temp1_input", hw);
        if (!strcmp(name, "k10temp") || !strcmp(name, "zenpower")) {
            add_temp(c, "cpu", ib);
        } else if (!strcmp(name, "coretemp")) {
            add_temp(c, "cpu", ib);
            if (!c->ct_scanned) scan_core_temps(c, hw);
        } else if (!strcmp(name, "nvme")) {
            char lb[256], key[256];
            const char *dev_name = "";
            snprintf(p, sizeof p, "/sys/class/hwmon/%s/device", hw);
            ssize_t n = readlink(p, lb, sizeof lb - 1);
            if (n > 0) {
                lb[n] = 0;
                const char *slash = strrchr(lb, '/');
                dev_name = slash ? slash + 1 : lb;
            }
            if (starts_with(dev_name, "nvme")) snprintf(key, sizeof key, "%s", dev_name);
            else snprintf(key, sizeof key, "nvme%zu", nvme_n);
            nvme_n++;
            add_temp(c, key, ib);
        } else if (!strcmp(name, "drivetemp")) {
            snprintf(p, sizeof p, "/sys/class/hwmon/%s/device/block", hw);
            strv_t bl = {0};
            if (list_dir(p, &bl) == 0 && bl.n > 0) {
                char dk[48];
                snprintf(dk, sizeof dk, "%s", bl.v[0]);
                add_temp(c, dk, ib);
            }
            strv_free(&bl);
        }
    }
    strv_free(&hws);
}

static void scan_zram(collector_t *c) {
    if (c->nzram > 0) return;
    strv_t names = {0};
    if (list_dir("/sys/block", &names)) return;
    for (size_t i = 0; i < names.n; i++) {
        if (!starts_with(names.v[i], "zram") || c->nzram == ARRAY_LEN(c->zram)) continue;
        char p[512];
        snprintf(p, sizeof p, "/sys/block/%s/mm_stat", names.v[i]);
        int fd = open_ro(p);
        if (fd < 0) continue;
        c->zram[c->nzram++] = fd;
    }
    strv_free(&names);
    if (c->nzram > 0) {
        c->id.zorig = reg_add(c->reg, "zram.orig", 1);
        c->id.zmem = reg_add(c->reg, "zram.mem", 1);
    }
}

/* Board temperatures and chassis fans become series (t.board, fan.N); a
 * battery gives batt.w. The rest of hwmon is read only for the panel. */
static void scan_sensors(collector_t *c) {
    hwmon_scan(&c->hw);
    c->hw.scan_ns = mono_ns();
    c->nfans = 0;
    for (size_t i = 0; i < c->hw.n; i++) {
        const sitem_t *it = &c->hw.items[i];
        if (it->board && !c->has_board_id) {
            c->board_id = reg_add(c->reg, "t.board", 1);
            c->has_board_id = true;
        }
        if (it->kind == SK_FAN && !strcmp(it->group, "fans") && c->nfans < ARRAY_LEN(c->fan_ids)) {
            c->fan_ids[c->nfans] = reg_addf(c->reg, 1, "fan.%zu", c->nfans);
            c->fan_items[c->nfans] = (uint16_t)i;
            c->nfans++;
        }
    }
    battery_t b;
    if (!c->has_batt_id && sensors_linux_battery(&b)) {
        c->batt_id = reg_add(c->reg, "batt.w", 10);
        c->has_batt_id = true;
    }
}

static void rescan(collector_t *c) {
    scan_disks(c);
    scan_nets(c);
    scan_temps(c);
    c->ct_scanned = true; /* coretemp inputs are fixed; map them once */
    scan_zram(c);
    amd_scan(&c->amd, c->reg);
    scan_sensors(c);
}

collector_t *collector_new(registry_t *reg) {
    collector_t *c = xcalloc(1, sizeof *c);
    c->reg = reg;
    c->cores_prev = xcalloc(MAX_CORES, sizeof(cpu_ticks_t));
    c->cores_cur = xcalloc(MAX_CORES, sizeof(cpu_ticks_t));
    buf_reserve(&c->buf, 262144);
    for (size_t i = 0; i < MAX_CORES; i++) {
        c->freq_fds[i] = -1;
        c->ct_of_cpu[i] = -1;
    }
    for (size_t i = 0; i < MAX_CORETEMPS; i++) c->ct_fds[i] = -1;
    for (size_t i = 0; i < ARRAY_LEN(c->zram); i++) c->zram[i] = -1;
    c->fd_cpuinfo = -1;
    hwmon_init(&c->hw);
    c->fd_stat = open_ro("/proc/stat");
    c->fd_load = open_ro("/proc/loadavg");
    c->fd_mem = open_ro("/proc/meminfo");
    c->fd_vm = open_ro("/proc/vmstat");
    c->fd_disk = open_ro("/proc/diskstats");
    c->fd_net = open_ro("/proc/net/dev");
    c->fd_psi[0] = open_ro("/proc/pressure/cpu");
    c->fd_psi[1] = open_ro("/proc/pressure/memory");
    c->fd_psi[2] = open_ro("/proc/pressure/io");
    c->fd_arc = open_ro("/proc/spl/kstat/zfs/arcstats");
    register_fixed(c);
    read_cpu_name(c);
    open_freq(c);
    c->nv = nvml_load();
    if (c->nv) {
        nvml_stats_t st;
        nvml_read(c->nv, 0, true, &st);
        c->nv_paged = nvml_page_out_init_memory();
        static const char *names[12] = {"u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"};
        static const uint32_t scales[12] = {1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1};
        for (size_t i = 0; i < nvml_count(c->nv); i++)
            for (int k = 0; k < 12; k++) c->nv_ids[i][k] = reg_addf(reg, scales[k], "g%zu.%s", i, names[k]);
    }
    rapl_init(&c->rapl);
    if (c->rapl.mode != RAPL_NONE) {
        c->id.pkg = reg_add(reg, "p.pkg", 10);
        c->id.core = reg_add(reg, "p.core", 10);
    }
    c->fs = fs_new();
    rescan(c);
    c->last_scan = mono_ns();
    return c;
}

void collector_free(collector_t *c) {
    if (!c) return;
    rapl_free(&c->rapl);
    hwmon_free(&c->hw);
    int fds[] = {c->fd_stat, c->fd_load, c->fd_mem, c->fd_vm, c->fd_disk, c->fd_net,
                 c->fd_psi[0], c->fd_psi[1], c->fd_psi[2], c->fd_arc, c->fd_cpuinfo};
    for (size_t i = 0; i < ARRAY_LEN(fds); i++)
        if (fds[i] >= 0) close(fds[i]);
    for (size_t i = 0; i < c->nfreq; i++) close(c->freq_fds[i]);
    for (size_t i = 0; i < c->nct; i++) close(c->ct_fds[i]);
    for (size_t i = 0; i < c->nzram; i++) close(c->zram[i]);
    for (size_t i = 0; i < c->ndisks; i++) free(c->disks[i].name);
    for (size_t i = 0; i < c->nnets; i++) free(c->nets[i].name);
    for (size_t i = 0; i < c->ntemps; i++) {
        close(c->temps[i].fd);
        free(c->temps[i].name);
    }
    amd_free(&c->amd);
    nvml_free(c->nv);
    fs_free(c->fs);
    buf_free(&c->buf);
    free(c->cores_prev);
    free(c->cores_cur);
    free(c);
}

const col_shared_t *collector_shared(collector_t *c) { return &c->shared; }
nvml_t *collector_nvml(collector_t *c) { return c->nv; }

/* ------------------------------------------------------------ sampling */

static void mark(collector_t *c, int slot, uint64_t *t0) {
    if (!c->profile) return;
    uint64_t t = mono_ns();
    c->prof_ns[slot] += t - *t0;
    *t0 = t;
}

static void scan_procs(collector_t *c, sample_t *s) {
    strv_t names = {0};
    if (list_dir("/proc", &names)) return;
    int64_t total = 0, ag[3] = {0, 0, 0};
    for (size_t i = 0; i < names.n; i++) {
        const char *name = names.v[i];
        if (!isdigit((unsigned char)name[0])) continue;
        total++;
        char p[64], cb[32];
        snprintf(p, sizeof p, "/proc/%s/comm", name);
        const char *comm = read_small(p, cb, sizeof cb);
        if (!comm) continue;
        int k = agent_kind(comm);
        if (k >= 0) ag[k]++;
    }
    strv_free(&names);
    sample_set(s, c->id.procs, total);
    for (int k = 0; k < 3; k++) sample_set(s, c->id.ag[k], ag[k]);
}

static void sample_cpu(collector_t *c, sample_t *s, double dt) {
    size_t len;
    const char *text = read_fd(c, c->fd_stat, &len);
    if (text) {
        proc_stat_t st;
        parse_stat(text, len, c->cores_cur, MAX_CORES, &st);
        if (st.ncores != c->ncores)
            for (size_t i = c->ncores; i < st.ncores; i++) c->core_ids[i] = reg_addf(c->reg, 1, "c.%zu", i);
        cpu_split_t sp;
        if (c->has_total_prev && cpu_split(c->total_prev, st.total, &sp)) {
            sample_setf(s, c->id.cpu, 10, sp.busy);
            sample_setf(s, c->id.usr, 1, sp.usr);
            sample_setf(s, c->id.sys, 1, sp.sys);
            sample_setf(s, c->id.iow, 1, sp.iow);
            sample_setf(s, c->id.nice, 1, sp.nice);
            double busy_ticks = 0;
            for (int k = 0; k < 8; k++)
                if (k != 3 && k != 4) busy_ticks += (double)subs(st.total[k], c->total_prev[k]);
            c->shared.busy_us = busy_ticks * (1e6 / USER_HZ);
        }
        if (st.ncores == c->ncores)
            for (size_t i = 0; i < st.ncores; i++)
                if (cpu_split(c->cores_prev[i], c->cores_cur[i], &sp)) sample_setf(s, c->core_ids[i], 1, sp.busy);
        memcpy(c->total_prev, st.total, sizeof st.total);
        c->has_total_prev = true;
        c->ncores = st.ncores;
        cpu_ticks_t *tmp = c->cores_prev;
        c->cores_prev = c->cores_cur;
        c->cores_cur = tmp;
        sample_set(s, c->id.run, u2i(st.procs_running));
        sample_set(s, c->id.blk, u2i(st.procs_blocked));
        if (c->has_forks_prev && dt > 0)
            sample_setf(s, c->id.forks, 1, sig((double)subs(st.forks, c->forks_prev) / dt, 2));
        c->forks_prev = st.forks;
        c->has_forks_prev = true;
    }
    double l[3];
    if ((text = read_fd(c, c->fd_load, &len)) && parse_load(text, len, l)) {
        sample_setf(s, c->id.load1, 100, l[0]);
        sample_setf(s, c->id.load5, 100, l[1]);
        sample_setf(s, c->id.load15, 100, l[2]);
    }
}

static void sample_psi(collector_t *c, sample_t *s, double dt) {
    /* % of the interval stalled (exact, from the total= counters) */
    for (int k = 0; k < 3; k++) {
        size_t len;
        const char *text = read_fd(c, c->fd_psi[k], &len);
        if (!text) continue;
        pressure_t p;
        parse_pressure(text, len, &p);
        bool has[2] = {p.has_some, p.has_full};
        uint64_t cur[2] = {p.some_us, p.full_us};
        for (int j = 0; j < 2; j++) {
            if (has[j] && c->psi_has[k][j] && dt > 0) {
                double v = (double)subs(cur[j], c->psi_prev[k][j]) / (dt * 1e4);
                sample_setf(s, c->id.psi[k * 2 + j], 1, v < 100 ? v : 100);
            }
            c->psi_has[k][j] = has[j];
            c->psi_prev[k][j] = cur[j];
        }
    }
}

static int64_t kib_to_mib(uint64_t kb) { return u2i(kb / 1024 + (kb % 1024 >= 512)); }

static void sample_mem(collector_t *c, sample_t *s, double dt) {
    size_t len;
    const char *text;
    bool has_mem = false;
    meminfo_t m;
    if ((text = read_fd(c, c->fd_mem, &len))) {
        parse_meminfo(text, len, &m);
        has_mem = true;
        sample_set(s, c->id.mtotal, kib_to_mib(m.total));
        sample_set(s, c->id.mavail, kib_to_mib(m.available));
        sample_set(s, c->id.mused, kib_to_mib(subs(m.total, m.available)));
        uint64_t cache = m.buffers + m.cached;
        cache = cache < m.buffers ? UINT64_MAX : cache;
        cache = cache + m.sreclaimable < cache ? UINT64_MAX : cache + m.sreclaimable;
        sample_set(s, c->id.mcache, kib_to_mib(cache));
        sample_set(s, c->id.swtotal, kib_to_mib(m.swap_total));
        sample_set(s, c->id.swused, kib_to_mib(subs(m.swap_total, m.swap_free)));
        sample_set(s, c->id.mfree, kib_to_mib(m.free));
        sample_set(s, c->id.mwired, kib_to_mib(meminfo_wired(&m)));
    }
    if ((text = read_fd(c, c->fd_vm, &len))) {
        vmstat_t v;
        parse_vmstat(text, len, &v);
        if (c->has_vm_prev && dt > 0) {
            sample_setf(s, c->id.swin, 1, sig((double)subs(v.pswpin, c->vm_prev.pswpin) / dt, 2));
            sample_setf(s, c->id.swout, 1, sig((double)subs(v.pswpout, c->vm_prev.pswpout) / dt, 2));
            sample_setf(s, c->id.majflt, 1, sig((double)subs(v.pgmajfault, c->vm_prev.pgmajfault) / dt, 2));
        }
        c->vm_prev = v;
        c->has_vm_prev = true;
    }
    uint64_t zram_kb = 0;
    if (c->nzram > 0) {
        uint64_t orig = 0, used = 0;
        for (size_t i = 0; i < c->nzram; i++) {
            char b[256];
            long n = pread_small(c->zram[i], b, sizeof b);
            uint64_t mm[3];
            if (n < 0 || !parse_mm_stat(b, (size_t)n, mm)) continue;
            orig += mm[0];
            used += mm[2];
        }
        sample_set(s, c->id.zorig, u2i(orig >> 20));
        sample_set(s, c->id.zmem, u2i(used >> 20));
        zram_kb = used >> 10;
    }
    /* app = used - wired - compressed (zram), as macOS splits it */
    if (has_mem) {
        uint64_t app = subs(subs(subs(m.total, m.available), meminfo_wired(&m)), zram_kb);
        sample_set(s, c->id.mapp, kib_to_mib(app));
    }
    if (c->fd_arc >= 0 && (text = read_fd(c, c->fd_arc, &len))) {
        arc_t a;
        parse_arcstats(text, len, &a);
        sample_set(s, c->id.arc, u2i(a.size >> 20));
        if (c->has_arc_prev) {
            uint64_t h = subs(a.hits, c->arc_prev.hits), mi = subs(a.misses, c->arc_prev.misses);
            if (h + mi > 0) sample_setf(s, c->id.archit, 1, 100 * (double)h / ((double)h + (double)mi));
        }
        c->arc_prev = a;
        c->has_arc_prev = true;
    }
}

static void sample_disk_net(collector_t *c, sample_t *s, double dt) {
    size_t len;
    const char *text;
    if ((text = read_fd(c, c->fd_disk, &len))) {
        lines_t it = lines_init(text, len);
        disk_line_t d;
        while (diskstats_next(&it, &d)) {
            disk_t *ds = find_disk(c, d.name.p, d.name.n);
            if (!ds || !ds->seen) continue;
            uint64_t cur[3] = {d.rd_sectors, d.wr_sectors, d.io_ms};
            if (ds->has_prev && dt > 0) {
                sample_setf(s, ds->r, 1, sig((double)subs(cur[0], ds->prev[0]) * 0.5 / dt, 2));
                sample_setf(s, ds->w, 1, sig((double)subs(cur[1], ds->prev[1]) * 0.5 / dt, 2));
                double u = (double)subs(cur[2], ds->prev[2]) / 10 / dt;
                sample_setf(s, ds->u, 1, u < 100 ? u : 100);
            }
            memcpy(ds->prev, cur, sizeof cur);
            ds->has_prev = true;
        }
    }
    if ((text = read_fd(c, c->fd_net, &len))) {
        lines_t it = lines_init(text, len);
        net_line_t n;
        while (netdev_next(&it, &n)) {
            net_t *ns = find_net(c, n.name.p, n.name.n);
            if (!ns || !ns->seen) continue;
            if (ns->has_prev && dt > 0 && n.rx >= ns->prev[0] && n.tx >= ns->prev[1]) {
                sample_setf(s, ns->rx, 1, sig((double)(n.rx - ns->prev[0]) / 1024 / dt, 2));
                sample_setf(s, ns->tx, 1, sig((double)(n.tx - ns->prev[1]) / 1024 / dt, 2));
            }
            ns->prev[0] = n.rx;
            ns->prev[1] = n.tx;
            ns->has_prev = true;
            sample_set(s, ns->rxt, u2i(n.rx >> 20));
            sample_set(s, ns->txt, u2i(n.tx >> 20));
        }
    }
}

static void sample_nvidia(collector_t *c, sample_t *s, bool slow_tick) {
    if (!c->nv) return;
    for (size_t i = 0; i < nvml_count(c->nv); i++) {
        nvml_stats_t g;
        nvml_read(c->nv, i, slow_tick, &g);
        const uint32_t *ids = c->nv_ids[i];
        /* hold the slow fields between refreshes */
        if (slow_tick) {
            c->nv_slow_has[i][0] = g.has_limit;
            c->nv_slow_limit[i] = g.limit_w;
            c->nv_slow_has[i][1] = g.has_fan;
            c->nv_slow_fan[i] = g.fan;
            c->nv_slow_has[i][2] = g.has_pstate;
            c->nv_slow_pstate[i] = g.pstate;
        } else {
            g.has_limit = c->nv_slow_has[i][0];
            g.limit_w = c->nv_slow_limit[i];
            if (c->nv_slow_has[i][1]) {
                g.has_fan = true;
                g.fan = c->nv_slow_fan[i];
            }
            if (c->nv_slow_has[i][2]) {
                g.has_pstate = true;
                g.pstate = c->nv_slow_pstate[i];
            }
        }
        if (g.has_util) {
            sample_set(s, ids[0], g.util);
            sample_set(s, ids[1], g.mem_util);
        }
        if (g.has_mem) {
            sample_set(s, ids[2], u2i(g.mem_used >> 20));
            sample_set(s, ids[3], u2i(g.mem_total >> 20));
        }
        if (g.has_power) sample_setf(s, ids[4], 10, g.power_w);
        c->shared.has_gpu[i] = g.has_power;
        c->shared.gpu_w[i] = g.power_w;
        if (g.has_limit) sample_setf(s, ids[5], 1, g.limit_w);
        if (g.has_temp) sample_set(s, ids[6], g.temp);
        if (g.has_sm) sample_set(s, ids[7], g.sm_mhz);
        if (g.has_memclk) sample_set(s, ids[8], g.mem_mhz);
        if (g.has_reasons) sample_set(s, ids[9], (int64_t)(g.reasons & 0x7fffffff));
        if (g.has_fan) sample_set(s, ids[10], g.fan);
        if (g.has_pstate) sample_set(s, ids[11], g.pstate);
    }
}

int collector_sample(collector_t *c, sample_t *s) {
    uint64_t now_ns = mono_ns(), pt = now_ns;
    if (now_ns - c->last_scan >= RESCAN_NS) {
        rescan(c);
        c->last_scan = now_ns;
    }
    bool have_prev = c->prev_ns != 0;
    double dt = have_prev ? (double)(now_ns - c->prev_ns) / 1e9 : 0;
    c->shared.dt_s = dt;
    c->shared.busy_us = 0; /* Zig keeps the previous value when /proc/stat fails */

    sample_cpu(c, s, dt);
    mark(c, P_STAT, &pt);
    sample_psi(c, s, dt);
    mark(c, P_PSI, &pt);
    sample_mem(c, s, dt);
    mark(c, P_MEM, &pt);
    sample_disk_net(c, s, dt);
    mark(c, P_DISKNET, &pt);

    /* temperatures (millidegrees). Only the CPU sensor every sample: NVMe and
     * drive sensors issue device commands (milliseconds of blocking), so they
     * refresh every 10 s. */
    bool slow_tick = now_ns - c->last_slow_dev >= 10 * NS_PER_S;
    for (size_t i = 0; i < c->ntemps; i++) {
        temp_t *t = &c->temps[i];
        if (slow_tick || !t->has_last || !strcmp(t->name, "cpu")) {
            int64_t v;
            if (read_signed(t->fd, &v)) {
                t->last = milli_to_unit(v);
                t->has_last = true;
            }
        }
        if (t->has_last) sample_set(s, t->id, t->last);
    }
    if (now_ns - c->last_medium >= MEDIUM_NS) {
        c->last_medium = now_ns;
        for (size_t k = 0; k < c->nct; k++) {
            int64_t v;
            c->ct_has[k] = read_signed(c->ct_fds[k], &v);
            c->ct_last[k] = c->ct_has[k] ? milli_to_unit(v) : 0;
        }
        if (c->nfreq > 0 || c->fd_cpuinfo >= 0) c->has_mhz = read_mhz(c, &c->mhz_last);
    }
    if (c->nct > 0) {
        size_t lim = c->ncores < MAX_CORES ? c->ncores : MAX_CORES;
        for (size_t cpu = 0; cpu < lim; cpu++) {
            int slot = c->ct_of_cpu[cpu];
            if (slot >= 0 && c->ct_has[slot]) sample_set(s, c->ct_ids[cpu], c->ct_last[slot]);
        }
    }
    if (c->has_mhz) sample_setf(s, c->id.mhz, 1, c->mhz_last);
    if (slow_tick) hwmon_refresh_stored(&c->hw);
    double bv;
    if (c->has_board_id && hwmon_board_max(&c->hw, &bv)) sample_set(s, c->board_id, (int64_t)round(bv));
    for (size_t k = 0; k < c->nfans; k++) {
        const sitem_t *it = &c->hw.items[c->fan_items[k]];
        if (it->has_value) sample_set(s, c->fan_ids[k], (int64_t)round(it->value));
    }
    battery_t batt;
    if (c->has_batt_id && sensors_linux_battery(&batt) && batt.has_watts) sample_setf(s, c->batt_id, 10, batt.watts);
    mark(c, P_TEMPS, &pt);

    if (c->rapl.mode != RAPL_NONE) {
        double w[2];
        bool has[2];
        rapl_watts(&c->rapl, now_ns, w, has);
        if (has[0]) sample_setf(s, c->id.pkg, 10, w[0]);
        if (has[1]) sample_setf(s, c->id.core, 10, w[1]);
        c->shared.has_pkg = has[0];
        c->shared.pkg_w = w[0];
    }
    mark(c, P_RAPL, &pt);
    sample_nvidia(c, s, slow_tick);
    mark(c, P_NVML, &pt);
    amd_sample(&c->amd, s);
    mark(c, P_AMD, &pt);

    if (slow_tick) c->last_slow_dev = now_ns;
    fs_sample(c->fs, c->reg, s, now_ns);
    /* sparse: process and agent counts */
    if (now_ns - c->last_slow >= SLOW_NS) {
        c->last_slow = now_ns;
        scan_procs(c, s);
    }
    mark(c, P_PROCS, &pt);
    c->prev_ns = now_ns;
    return 0;
}

static bool ipv4_of(const char *name, char *buf, size_t cap) {
    struct ifaddrs *head;
    if (getifaddrs(&head) != 0) return false;
    bool ok = false;
    for (struct ifaddrs *it = head; it; it = it->ifa_next) {
        if (strcmp(it->ifa_name, name) != 0 || !it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
        const uint8_t *a = (const uint8_t *)&((struct sockaddr_in *)(void *)it->ifa_addr)->sin_addr;
        snprintf(buf, cap, "%u.%u.%u.%u", a[0], a[1], a[2], a[3]);
        ok = true;
        break;
    }
    freeifaddrs(head);
    return ok;
}

/* Host description for clients (key=value lines; see docs/PROTOCOL.md). */
void collector_info(collector_t *c, buf_t *out) {
    buf_cstr(out, "os=linux\n");
    fs_info(c->fs, out);
    buf_printf(out, "cpu=%s\ncores=%zu\n", c->cpu_name, c->ncores);
    if (c->has_boot) buf_printf(out, "boot=%lld\n", (long long)c->boot_time);
    for (size_t i = 0; i < nvml_count(c->nv); i++) buf_printf(out, "gpu.g%zu=%s\n", i, nvml_name(c->nv, i));
    amd_info(&c->amd, out);
    for (size_t i = 0; i < c->nnets; i++) {
        buf_printf(out, "if.%s=%s\n", c->nets[i].name, c->nets[i].kind);
        char ab[32];
        if (ipv4_of(c->nets[i].name, ab, sizeof ab)) buf_printf(out, "addr.%s=%s\n", c->nets[i].name, ab);
    }
    if (c->rapl.problem[0] && c->rapl.mode == RAPL_NONE) buf_printf(out, "note.rapl=%s\n", c->rapl.problem);
    if (c->rapl.mode == RAPL_HELPER) buf_cstr(out, c->rapl.legacy ? "rapl=helper-legacy\n" : "rapl=helper\n");
    if (c->rapl.mode == RAPL_DIRECT) buf_cstr(out, "rapl=direct\n");
    for (size_t k = 0; k < c->nfans; k++) {
        const sitem_t *it = &c->hw.items[c->fan_items[k]];
        buf_printf(out, "fan.%zu=%s\n", k, it->label);
        char mb[64];
        if (it->has_max) buf_printf(out, "fan.%zu.max=%s\n", k, zfmt(mb, sizeof mb, it->max, 0));
    }
    buf_cstr(out, "sensors=1\n");
    if (c->nv_paged > 0) buf_printf(out, "nvml_paged_kib=%zu\n", c->nv_paged / 1024);
}

/* A sample value in real units. */
static bool sval(const registry_t *reg, const sample_t *s, uint32_t id, double *out) {
    if (id >= reg->n) return false;
    int64_t v = sample_get(s, id);
    if (v == MISSING) return false;
    *out = (double)v / (double)reg->list[id].scale;
    return true;
}

static void row_id(buf_t *out, const registry_t *reg, const sample_t *s, const char *g, const char *label,
                   const char *unit, uint32_t id, bool has_max_id, uint32_t max_id, bool has_max, double max) {
    double v = 0, m = max;
    bool hv = sval(reg, s, id, &v);
    if (has_max_id) has_max = sval(reg, s, max_id, &m);
    sensors_write_row(out, g, label, unit, hv, v, has_max, m);
}

void collector_sensor_list(collector_t *c, buf_t *out, const sample_t *s) {
    hwmon_refresh_all(&c->hw, mono_ns());
    hwmon_write(&c->hw, out);
    if (c->rapl.mode != RAPL_NONE) {
        row_id(out, c->reg, s, "cpu", "CPU package", "W", c->id.pkg, false, 0, false, 0);
        row_id(out, c->reg, s, "cpu", "CPU cores", "W", c->id.core, false, 0, false, 0);
    }
    for (size_t i = 0; i < nvml_count(c->nv); i++) {
        const uint32_t *ids = c->nv_ids[i];
        char lb[200];
        const char *name = nvml_name(c->nv, i);
        snprintf(lb, sizeof lb, "%s temperature", name);
        row_id(out, c->reg, s, "gpu", strlen(lb) <= 96 ? lb : "GPU temperature", "C", ids[6], false, 0, false, 0);
        snprintf(lb, sizeof lb, "%s fan", name);
        row_id(out, c->reg, s, "gpu", strlen(lb) <= 96 ? lb : "GPU fan", "%", ids[10], false, 0, true, 100);
        snprintf(lb, sizeof lb, "%s power", name);
        row_id(out, c->reg, s, "gpu", strlen(lb) <= 96 ? lb : "GPU power", "W", ids[4], true, ids[5], false, 0);
    }
    for (size_t i = 0; i < c->amd.n; i++) {
        const amd_gpu_t *a = &c->amd.g[i];
        if (!a->apu) continue;
        row_id(out, c->reg, s, "power", "APU package", "W", a->ids[5], false, 0, false, 0);
        row_id(out, c->reg, s, "power", "APU CPU", "W", a->ids[6], false, 0, false, 0);
        row_id(out, c->reg, s, "power", "APU SoC", "W", a->ids[7], false, 0, false, 0);
        row_id(out, c->reg, s, "power", "APU GFX", "W", a->ids[8], false, 0, false, 0);
    }
    battery_t b;
    if (sensors_linux_battery(&b)) battery_write(&b, out);
}

void collector_profile(collector_t *c, bool enable, size_t n) {
    if (enable) {
        c->profile = true;
        memset(c->prof_ns, 0, sizeof c->prof_ns);
        return;
    }
    c->profile = false;
    if (!n) return;
    for (int i = 0; i < P_COUNT; i++)
        out_printf("  %-9s %llu us\n", prof_names[i], (unsigned long long)(c->prof_ns[i] / n / 1000));
}
#endif

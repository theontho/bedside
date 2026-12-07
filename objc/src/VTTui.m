// vitals TUI (tui.zig): data model, daemon connection with reconnect and a
// per-host cache, zoom queries, local sampling, the event loop and --dump.
// Views: VTBtop.m (default), VTClassic.m, VTFleet.m, VTJobsView.m.
#import "VTTuiApp.h"

#import "VTBtheme.h"
#import "VTCollect.h"
#import "VTFleet.h"
#import "VTJobsView.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <time.h>
#include <unistd.h>

const int64_t vt_mode_span[5] = {0, 3600, 86400, 7 * 86400, 30 * 86400};
const char *const vt_mode_name[5] = {"live", "1h", "1d", "1w", "1mo"};
int vt_privacy = 0;

@implementation VTTuiOptions
@end

// ------------------------------------------------------------ formatting

static char zring[16][64];
static unsigned zpos;

const char *zd(double v, int prec) {
    char *b = zring[zpos++ % 16];
    return vt_zfmt(b, 64, v, prec);
}

const char *zdw(double v, int prec, int width, char align) {
    char t[64];
    vt_zfmt(t, sizeof t, v, prec);
    char *b = zring[zpos++ % 16];
    if (align == '<') snprintf(b, 64, "%-*s", width, t);
    else snprintf(b, 64, "%*s", width, t);
    return b;
}

const char *fmtb(char *buf, size_t cap, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, cap, fmt, ap);
    va_end(ap);
    if (n < 0 || (size_t)n >= cap) buf[0] = 0;
    return buf;
}

// fmtb, but "?" when the text does not fit (Zig's `catch "?"`).
static const char *fmtq(char *buf, size_t cap, const char *fmt, ...) __attribute__((format(printf, 3, 4)));
static const char *fmtq(char *buf, size_t cap, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, cap, fmt, ap);
    va_end(ap);
    if (n < 0 || (size_t)n >= cap) return "?";
    return buf;
}

// Compact binary size: 7.1G, 512M, 660B.
const char *human(char *buf, size_t cap, double n, const char *suffix) {
    static const char *units[] = {"B", "K", "M", "G", "T"};
    for (size_t i = 0; i < 5; i++) {
        if (fabs(n) < 1000 || i == 4) {
            if (i == 0) return fmtq(buf, cap, "%sB%s", zd(n, 0), suffix);
            if (fabs(n) < 100) return fmtq(buf, cap, "%s%s%s", zd(n, 1), units[i], suffix);
            return fmtq(buf, cap, "%s%s%s", zd(n, 0), units[i], suffix);
        }
        n /= 1024;
    }
    return "?";
}

const char *watts_str(char *buf, size_t cap, double w) {
    if (w < 10) return fmtq(buf, cap, "%sW", zd(w, 1));
    return fmtq(buf, cap, "%sW", zd(w, 0));
}

VTStyle pct_color(double p) {
    if (is_nil(p)) return st_dim();
    if (p >= 85) return st_fgc(C_RED);
    if (p >= 60) return st_fgc(C_YELLOW);
    return st_fgc(C_GREEN);
}

static struct tm local_tm(int64_t t) {
    struct tm tm;
    memset(&tm, 0, sizeof tm);
    // localtime_r fails (and leaves tm alone) far outside the calendar
    time_t tt = (time_t)vt_clamp64(t, -(INT64_C(1) << 40), INT64_C(1) << 40);
    localtime_r(&tt, &tm);
    return tm;
}

void local_hms(int64_t t, char *buf, size_t cap) {
    struct tm tm = local_tm(t);
    snprintf(buf, cap, "%02d:%02d:%02d", tm.tm_hour, tm.tm_min, tm.tm_sec);
}

void fmt_local(char *buf, size_t cap, int64_t t) {
    struct tm tm = local_tm(t);
    snprintf(buf, cap, "%04d-%02d-%02d %02d:%02d", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min);
}

const char *masked(char *buf, size_t cap, int level, const char *prefix, size_t n, const char *real) {
    if (vt_privacy < level) return real;
    int k = snprintf(buf, cap, "%s%zu", prefix, n);
    if (k < 0 || (size_t)k >= cap) return prefix;
    return buf;
}

// ------------------------------------------------------------ name index

static uint64_t hash_bytes(const char *p, size_t n) {
    uint64_t h = 1469598103934665603ull;
    for (size_t i = 0; i < n; i++) h = (h ^ (uint8_t)p[i]) * 1099511628211ull;
    return h;
}

static bool name_eq(const char *a, size_t an, const char *b, size_t bn) { return an == bn && (an == 0 || !memcmp(a, b, an)); }

void strmap_free(VTStrMap *m) {
    free(m->slot);
    m->slot = NULL;
    m->cap = 0;
}

void strmap_build(VTStrMap *m, const char *const *names, const size_t *lens, size_t n) {
    size_t cap = 16;
    while (cap < n * 2 + 1) cap *= 2;
    if (cap != m->cap) {
        free(m->slot);
        m->slot = calloc(cap, sizeof *m->slot);
        if (!m->slot) abort();
        m->cap = cap;
    } else memset(m->slot, 0, cap * sizeof *m->slot);
    for (size_t i = 0; i < n; i++) {
        size_t k = hash_bytes(names[i], lens[i]) & (cap - 1);
        bool dup = false;
        while (m->slot[k]) {
            size_t j = m->slot[k] - 1;
            if (name_eq(names[j], lens[j], names[i], lens[i])) {
                dup = true;
                break;
            }
            k = (k + 1) & (cap - 1);
        }
        if (!dup) m->slot[k] = (uint32_t)i + 1;
    }
}

int strmap_find(const VTStrMap *m, const char *const *names, const size_t *lens, const char *name, size_t len) {
    if (!m->cap) return -1;
    size_t k = hash_bytes(name, len) & (m->cap - 1);
    while (m->slot[k]) {
        size_t j = m->slot[k] - 1;
        if (name_eq(names[j], lens[j], name, len)) return (int)j;
        k = (k + 1) & (m->cap - 1);
    }
    return -1;
}

// ------------------------------------------------------------ directory

@implementation VTDir

- (void)dropNames {
    for (size_t i = 0; i < n; i++) free(names[i]);
}

- (void)dealloc {
    [self dropNames];
    free(names);
    free(lens);
    free(scales);
    free(vals);
    strmap_free(&map);
}

- (void)reset:(size_t)count {
    [self dropNames];
    free(names);
    free(lens);
    free(scales);
    free(vals);
    n = count;
    size_t c = count ? count : 1;
    names = calloc(c, sizeof *names);
    lens = calloc(c, sizeof *lens);
    scales = calloc(c, sizeof *scales);
    vals = malloc(c * sizeof *vals);
    if (!names || !lens || !scales || !vals) abort();
    for (size_t i = 0; i < count; i++) {
        vals[i] = VT_MISSING;
        names[i] = strdup("");
        scales[i] = 1;
    }
    strmap_build(&map, (const char *const *)names, lens, 0);
}

- (void)set:(size_t)i name:(const void *)name length:(size_t)len scale:(uint32_t)scale {
    free(names[i]);
    char *c = malloc(len + 1);
    if (!c) abort();
    if (len) memcpy(c, name, len);
    c[len] = 0;
    names[i] = c;
    // names are used as C strings: one with a NUL byte ends there
    lens[i] = strlen(c);
    scales[i] = scale == 0 ? 1 : scale;
}

- (void)keep:(size_t)count {
    for (size_t i = count; i < n; i++) {
        free(names[i]);
        names[i] = NULL;
    }
    if (count < n) n = count;
}

- (void)index {
    strmap_build(&map, (const char *const *)names, lens, n);
}

@end

int dir_find(const VTDir *d, const char *name) {
    return strmap_find(&d->map, (const char *const *)d->names, d->lens, name, strlen(name));
}

double dir_get(const VTDir *d, const char *name) {
    int i = dir_find(d, name);
    if (i < 0) return vnil();
    int64_t v = d->vals[i];
    if (v == VT_MISSING) return vnil();
    return (double)v / (double)d->scales[i];
}

// ------------------------------------------------------------ info

@implementation VTInfo

- (void)setBytes:(const void *)text length:(size_t)n {
    if (n > INFO_CAP) n = INFO_CAP;
    if (n) memcpy(buf, text, n);
    len = n;
    buf[n] = 0;
    for (size_t k = 0; k < n; k++)
        if (buf[k] == '\n') buf[k] = 0;
}

- (void)copyFrom:(VTInfo *)o {
    memcpy(buf, o->buf, o->len + 1);
    len = o->len;
}

@end

const char *info_next(const VTInfo *i, const char *line) {
    const char *p = line ? line + strlen(line) + 1 : i->buf;
    if (p > i->buf + i->len || (p == i->buf + i->len && (line || i->len == 0))) return NULL;
    return p;
}

const char *info_get(const VTInfo *i, const char *key) {
    size_t kl = strlen(key);
    for (const char *l = info_next(i, NULL); l; l = info_next(i, l)) {
        const char *eq = strchr(l, '=');
        if (!eq) continue;
        if ((size_t)(eq - l) == kl && !memcmp(l, key, kl)) return eq + 1;
    }
    return NULL;
}

// Remote text: non-finite values are treated as absent (the Zig reference at
// 4b59f09 accepted "nan"/"inf" and then panicked casting them).
double info_num(const VTInfo *i, const char *key) {
    const char *v = info_get(i, key);
    if (!v || !*v || *v == ' ' || *v == '\t') return vnil();
    char *e;
    double x = strtod(v, &e);
    if (*e || !isfinite(x)) return vnil();
    return x;
}

// ------------------------------------------------------------ frame index

@implementation VTFrameIndex

- (instancetype)initWithFrame:(VTRFrame *)fr {
    if ((self = [super init])) {
        f = fr;
        NSArray<VTRSeries *> *ser = fr.series;
        ns = ser.count;
        size_t c = ns ? ns : 1;
        names = calloc(c, sizeof *names);
        lens = calloc(c, sizeof *lens);
        buckets = calloc(c, sizeof *buckets);
        scales = calloc(c, sizeof *scales);
        if (!names || !lens || !buckets || !scales) abort();
        for (size_t i = 0; i < ns; i++) {
            VTRSeries *s = ser[i];
            names[i] = s.name.length ? (const char *)s.name.bytes : "";
            lens[i] = s.name.length;
            buckets[i] = s.b;
            scales[i] = s.scale;
        }
        strmap_build(&map, names, lens, ns);
    }
    return self;
}

- (void)dealloc {
    free(names);
    free(lens);
    free(buckets);
    free(scales);
    strmap_free(&map);
}

- (int)find:(const char *)name {
    return strmap_find(&map, names, lens, name, strlen(name));
}

@end

double look_get(const VTLook *l, const char *name) {
    if (l->d) return dir_get(l->d, name);
    VTFrameIndex *fx = l->fx;
    int k = [fx find:name];
    if (k < 0) return vnil();
    const VTBucket *bk = &fx->buckets[k][l->i];
    if (bk->n == 0) return vnil();
    return (double)bk->avg / (double)fx->scales[k];
}

// ------------------------------------------------------------ tracks

static bool isdig(char c) { return c >= '0' && c <= '9'; }

bool tracks_wanted(const char *name) {
    size_t n = strlen(name);
    if (starts_with(name, "c.") && n > 2 && isdig(name[2])) return true;
    if (starts_with(name, "d.") && ends_with(name, ".u")) return true;
    if (starts_with(name, "t.c.") || !strcmp(name, "t.cpu")) return true;
    if (n > 2 && (name[0] == 'g' || name[0] == 'm') && isdig(name[1]) && ends_with(name, ".t")) return true;
    if (n > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isdig(name[1]) &&
        (ends_with(name, ".mem") || ends_with(name, ".vram") || ends_with(name, ".gtt")))
        return true;
    static const char *fixed[] = {"mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app",
                                  "mem.wired", "mem.comp", "zram.mem", "swap.used"};
    for (size_t i = 0; i < VT_ARRAY_LEN(fixed); i++)
        if (!strcmp(fixed[i], name)) return true;
    return false;
}

@implementation VTTracks

- (void)clear {
    for (size_t i = 0; i < n; i++) {
        free(names[i]);
        free(hist[i]);
        free(z[i]);
    }
    n = 0;
}

- (void)dealloc {
    [self clear];
    free(names);
    free(hist);
    free(z);
    free(zn);
}

- (int)find:(const char *)name {
    for (size_t i = 0; i < n; i++)
        if (!strcmp(names[i], name)) return (int)i;
    return -1;
}

- (void)sync:(VTDir *)d {
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k];
        if (!tracks_wanted(name) || [self find:name] >= 0) continue;
        if (n == cap) {
            cap = cap ? cap * 2 : 32;
            names = realloc(names, cap * sizeof *names);
            hist = realloc(hist, cap * sizeof *hist);
            z = realloc(z, cap * sizeof *z);
            zn = realloc(zn, cap * sizeof *zn);
            if (!names || !hist || !z || !zn) abort();
        }
        names[n] = strdup(name);
        hist[n] = calloc(1, sizeof(VTHist));
        if (!names[n] || !hist[n]) abort();
        z[n] = NULL;
        zn[n] = 0;
        n++;
    }
}

- (void)push:(const VTLook *)l {
    for (size_t i = 0; i < n; i++) hist_push(hist[i], look_get(l, names[i]));
}

@end

// ------------------------------------------------------------ derivations

size_t gpus_of(const VTInfo *info, VTGpuDesc *out, size_t cap) {
    size_t n = 0;
    for (const char *l = info_next(info, NULL); l; l = info_next(info, l)) {
        if (!starts_with(l, "gpu.")) continue;
        const char *eq = strchr(l, '=');
        if (!eq) continue;
        if (n == cap) break;
        const char *pre = l + 4;
        size_t pl = (size_t)(eq - pre);
        VTGpuDesc g;
        memset(&g, 0, sizeof g);
        if (pl == 0) continue; // "gpu.=x": no prefix (as Zig 627a5cd)
        g.kind = pre[0] == 'g' ? GK_NVIDIA : pre[0] == 'a' ? GK_AMD : GK_APPLE;
        g.name = eq + 1;
        if (pl > 8) pl = 8;
        memcpy(g.prefix, pre, pl);
        g.prefix[pl] = 0;
        out[n++] = g;
    }
    return n;
}

static void padd(VTPower *p, const char *label, double w, double limit) {
    if (p->n < 8) p->parts[p->n++] = (VTPPart){label, w, limit};
}

VTPower power_of(const VTInfo *info, const VTLook *l) {
    VTPower p;
    memset(&p, 0, sizeof p);
    p.total = vnil();
    p.label = "";
    p.note = "";
    double sysw = look_get(l, "p.sys");
    if (has(sysw)) {
        padd(&p, "CPU", look_get(l, "p.cpu"), vnil());
        padd(&p, "GPU", look_get(l, "p.gpu"), vnil());
        double a = look_get(l, "p.ane");
        if (has(a) && a > 0.05) padd(&p, "ANE", a, vnil());
        a = look_get(l, "p.dram");
        if (has(a)) padd(&p, "DRAM", a, vnil());
        a = look_get(l, "p.display");
        if (has(a) && a > 0.05) padd(&p, "Display", a, vnil());
        double known = 0;
        for (size_t i = 0; i < p.n; i++) known += or_else(p.parts[i].w, 0);
        if (sysw - known > 0.05) padd(&p, "Other", sysw - known, vnil());
        p.total = sysw;
        p.label = "whole Mac";
        return p;
    }
    double apu = look_get(l, "p.apu");
    if (has(apu)) {
        double gfx = look_get(l, "p.apu.gfx");
        padd(&p, "CPU", look_get(l, "p.apu.cpu"), vnil());
        if (has(gfx)) {
            padd(&p, "GPU", gfx, vnil());
            padd(&p, "SoC", look_get(l, "p.apu.soc"), vnil());
        } else padd(&p, "GPU+SoC", look_get(l, "p.apu.soc"), vnil());
        p.total = apu;
        p.label = "chip";
        return p;
    }
    double cpuw = look_get(l, "p.cpu");
    if (has(cpuw)) {
        padd(&p, "CPU", cpuw, vnil());
        padd(&p, "GPU", look_get(l, "p.gpu"), vnil());
        p.total = cpuw + or_else(look_get(l, "p.gpu"), 0) + or_else(look_get(l, "p.ane"), 0);
        p.label = "chip";
        return p;
    }
    double pkg = look_get(l, "p.pkg");
    padd(&p, "CPU", pkg, vnil());
    double gsum = 0;
    size_t ng = 0;
    VTGpuDesc gd[MAX_GPUS];
    size_t n = gpus_of(info, gd, MAX_GPUS);
    for (size_t i = 0; i < n; i++) {
        char kb[32], lb[32];
        double w = look_get(l, fmtb(kb, sizeof kb, "%s.pw", gd[i].prefix));
        double lim = look_get(l, fmtb(lb, sizeof lb, "%s.pl", gd[i].prefix));
        padd(&p, "GPU", w, lim);
        if (has(w)) {
            gsum += w;
            ng++;
        }
    }
    if (has(pkg) && ng > 0) {
        p.total = pkg + gsum;
        p.label = "CPU+GPU";
    } else if (ng > 0) {
        p.total = gsum;
        p.label = "GPU only";
        const char *note = info_get(info, "note.rapl");
        p.note = note ? note : "CPU power: RAPL is root-only (install vitals-rapl)";
    } else if (has(pkg)) {
        p.total = pkg;
        p.label = "CPU";
    }
    return p;
}

// "n.<if>.rx" -> "<if>" (false when the name is too short to have one: the
// Zig reference slices name[2 .. len-3] unchecked and panics on "n.rx")
static bool mid_name(const char *name, size_t pre, size_t suf, char *out, size_t cap) {
    size_t n = strlen(name);
    if (n < pre + suf || n - pre - suf >= cap) return false;
    memcpy(out, name + pre, n - pre - suf);
    out[n - pre - suf] = 0;
    return true;
}

size_t app_gpus(VTTuiApp *app, VTGpuDesc *out) { return gpus_of(app->info, out, MAX_GPUS); }

const char *app_iface_kind(VTTuiApp *app, const char *name) {
    char kb[64];
    if (!*fmtb(kb, sizeof kb, "if.%s", name)) return "";
    const char *v = info_get(app->info, kb);
    return v ? v : "";
}

VTDerived app_derive(VTTuiApp *app, const VTLook *l) {
    VTDerived d;
    d.cpu = look_get(l, "cpu");
    d.ram = vnil();
    double u = look_get(l, "mem.used"), t = look_get(l, "mem.total");
    if (has(u) && has(t) && t > 0) d.ram = 100 * u / t;
    for (size_t i = 0; i < MAX_GPUS; i++) d.gpu[i] = vnil();
    VTGpuDesc gd[MAX_GPUS];
    size_t ng = app_gpus(app, gd);
    for (size_t i = 0; i < ng; i++) {
        char kb[32];
        d.gpu[i] = look_get(l, fmtb(kb, sizeof kb, "%s.u", gd[i].prefix));
    }
    d.watts = power_of(app->info, l).total;
    double rx = 0, tx = 0;
    bool any = false;
    VTDir *dir = app->dir;
    for (size_t k = 0; k < dir->n; k++) {
        const char *name = dir->names[k];
        if (!starts_with(name, "n.")) continue;
        bool is_rx = ends_with(name, ".rx");
        if (!is_rx && !ends_with(name, ".tx")) continue;
        char ifn[256];
        if (!mid_name(name, 2, 3, ifn, sizeof ifn)) continue;
        const char *kind = app_iface_kind(app, ifn);
        if (strcmp(kind, "ether") != 0 && strcmp(kind, "wifi") != 0) continue;
        double v = look_get(l, name);
        if (is_nil(v)) continue;
        any = true;
        if (is_rx) rx += v * 1024;
        else tx += v * 1024;
    }
    d.rx = any ? rx : vnil();
    d.tx = any ? tx : vnil();
    return d;
}

// ------------------------------------------------------------ app state

// Local sampling while no daemon answers.
@interface VTLocalSource : NSObject {
  @public
    VTRegistry *reg;
    id<VTCollector> col;
    VTSample *sample;
}
@end
@implementation VTLocalSource
@end

// A host's state kept for cache_ttl after switching away from it.
@interface VTHostCache : NSObject {
  @public
    int64_t saved, last_t;
    uint32_t interval_s;
    VTDir *dir;
    VTInfo *info;
    VTTracks *tracks;
    VTHist h_cpu, h_gpu[MAX_GPUS], h_watts, h_ram, h_rx, h_tx;
    NSData *jobs;
}
@end
@implementation VTHostCache
@end

static volatile sig_atomic_t quit_flag;
static int wake_fd = -1;

static void connect_host(VTTuiApp *app);
static void stop_local(VTTuiApp *app);

const char *app_host_cname(VTTuiApp *app, size_t i) { return app->hosts[i].name.UTF8String; }

@implementation VTTuiApp

- (instancetype)initWithConfig:(VTConfig *)c {
    if ((self = [super init])) {
        cfg = c;
        scr = [VTScreen new];
        term = [VTTerminal new];
        dir = [VTDir new];
        info = [VTInfo new];
        tracks = [VTTracks new];
        jobs = [VTJobsView new];
        hosts = [NSMutableArray array];
        pend_live = [NSMutableData data];
        z_dirty = true;
        interval_s = 1;
        wake[0] = wake[1] = -1;
        style = STYLE_BTOP;
        loaded = -1;
        cache_ttl = 900;
    }
    return self;
}

- (void)dealloc {
    stop_local(self);
    [conn close];
    if (wake[0] >= 0) close(wake[0]);
    if (wake[1] >= 0) close(wake[1]);
}

- (void)addHost:(NSString *)name address:(NSString *)addr {
    VTHost *h = [VTHost new];
    h.name = name;
    h.addr = addr;
    [hosts addObject:h];
}

- (void)setStatus:(const char *)fmt, ... {
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(status_msg, sizeof status_msg, fmt, ap);
    va_end(ap);
    status_len = n < 0 || (size_t)n >= sizeof status_msg ? 0 : (size_t)n;
}

// Move the loaded host's state into the cache, leaving the app empty.
- (void)saveHost {
    if (loaded < 0) return;
    size_t i = (size_t)loaded;
    loaded = -1;
    if (i >= MAX_CACHED || dir->n == 0) return;
    VTHostCache *hc = [VTHostCache new];
    hc->saved = VTNowS();
    hc->last_t = last_t;
    hc->interval_s = interval_s;
    hc->dir = dir;
    hc->info = [VTInfo new];
    [hc->info copyFrom:info]; // the shown text stays until replaced, as in Zig
    hc->tracks = tracks;
    hc->h_cpu = h_cpu;
    memcpy(hc->h_gpu, h_gpu, sizeof hc->h_gpu);
    hc->h_watts = h_watts;
    hc->h_ram = h_ram;
    hc->h_rx = h_rx;
    hc->h_tx = h_tx;
    hc->jobs = [jobs takeRaw];
    dir = [VTDir new];
    tracks = [VTTracks new];
    cache[i] = hc;
}

// Restore host i from the cache if younger than the TTL.
- (BOOL)restoreHost:(size_t)i saved:(int64_t *)saved {
    if (i >= MAX_CACHED) return NO;
    VTHostCache *hc = cache[i];
    if (!hc) return NO;
    cache[i] = nil;
    if (VTNowS() - hc->saved > cache_ttl) return NO;
    dir = hc->dir;
    tracks = hc->tracks;
    info = hc->info;
    last_t = hc->last_t;
    interval_s = hc->interval_s;
    h_cpu = hc->h_cpu;
    memcpy(h_gpu, hc->h_gpu, sizeof h_gpu);
    h_watts = hc->h_watts;
    h_ram = hc->h_ram;
    h_rx = hc->h_rx;
    h_tx = hc->h_tx;
    *saved = hc->saved;
    if (hc->jobs.length > 0) [jobs restore:hc->jobs saved:hc->saved];
    return YES;
}

- (BOOL)switchState:(int64_t *)since {
    [self saveHost];
    [jobs reset];
    int64_t s = 0;
    BOOL got = [self restoreHost:host_i saved:&s];
    cached_at = got ? s : 0;
    if (!got) {
        hist_clear(&h_cpu);
        for (size_t i = 0; i < MAX_GPUS; i++) hist_clear(&h_gpu[i]);
        hist_clear(&h_watts);
        hist_clear(&h_rx);
        hist_clear(&h_tx);
        hist_clear(&h_ram);
        [tracks clear];
        [dir reset:0];
        [info setBytes:"" length:0];
        last_t = 0;
    }
    loaded = (long)host_i;
    z_dirty = true;
    have_data = got;
    connect_ns = VTMonoNs();
    slow_painted = false;
    status_len = 0;
    if (since) *since = s;
    return got;
}

// ------------------------------------------------------------ frames

- (void)pushDerived:(const VTDerived *)d {
    hist_push(&h_cpu, d->cpu);
    for (size_t i = 0; i < MAX_GPUS; i++) hist_push(&h_gpu[i], d->gpu[i]);
    hist_push(&h_watts, d->watts);
    hist_push(&h_ram, d->ram);
    hist_push(&h_rx, d->rx);
    hist_push(&h_tx, d->tx);
}

- (void)pushHist {
    VTLook l = look_dir(dir);
    VTDerived d = app_derive(self, &l);
    [self pushDerived:&d];
    [tracks push:&l];
}

- (void)onDirectory:(const uint8_t *)p length:(size_t)len {
    VTCursor r = vt_cursor(p, len);
    uint32_t gen;
    uint16_t n;
    if (!vt_u32(&r, &gen) || !vt_u16(&r, &n)) return;
    // the same directory again (resubscribe, restored host): keep values
    if (n == dir->n && n > 0) {
        VTCursor r2 = r;
        bool same = true;
        for (size_t i = 0; i < n && same; i++) {
            const uint8_t *name;
            size_t nl;
            uint32_t scale;
            if (!vt_str16(&r2, &name, &nl) || !vt_u32(&r2, &scale)) same = false;
            else if (!name_eq((const char *)name, nl, dir->names[i], dir->lens[i]) || (scale == 0 ? 1 : scale) != dir->scales[i])
                same = false;
        }
        if (same) {
            [tracks sync:dir];
            return;
        }
    }
    [dir reset:n];
    for (size_t i = 0; i < n; i++) {
        const uint8_t *name;
        size_t nl;
        uint32_t scale;
        if (!vt_str16(&r, &name, &nl) || !vt_u32(&r, &scale)) {
            [dir keep:i]; // truncated: keep the entries that decoded whole (Zig Dir.keep)
            break;
        }
        [dir set:i name:name length:nl scale:scale];
    }
    [dir index];
    [tracks sync:dir];
}

- (void)onLive:(const uint8_t *)p length:(size_t)len {
    VTCursor r = vt_cursor(p, len);
    int64_t t;
    uint16_t n;
    if (!vt_i64(&r, &t) || !vt_u16(&r, &n)) return;
    for (size_t i = 0; i < n; i++) {
        uint32_t v;
        if (!vt_u32(&r, &v)) return;
        if (i < dir->n) dir->vals[i] = (int32_t)v == VT_PROTO_NONE ? VT_MISSING : (int32_t)v;
    }
    last_t = t;
    have_data = true;
    cached_at = 0;
    [self pushHist];
}

- (void)onResult:(const uint8_t *)payload length:(size_t)len {
    VTRFrame *f = [VTRFrame decode:payload length:len];
    if (!f) return;
    VTFrameIndex *fx = [[VTFrameIndex alloc] initWithFrame:f];
    size_t n = f.nb < ZCAP ? f.nb : ZCAP;
    z.n = n;
    z.start = f.start;
    z.end = vt_sat_add(f.start, (int64_t)f.nb * (int64_t)f.step);
    const char *tier = f.tier.UTF8String;
    z.tier_len = strlen(tier) < 8 ? strlen(tier) : 8;
    memcpy(z.tier, tier, z.tier_len);
    double kwh = 0;
    for (size_t i = 0; i < n; i++) {
        VTLook l = look_frame(fx, i);
        VTDerived d = app_derive(self, &l);
        z.cpu[i] = has(d.cpu) ? (float)d.cpu : NAN;
        for (size_t g = 0; g < MAX_GPUS; g++) z.gpu[g][i] = has(d.gpu[g]) ? (float)d.gpu[g] : NAN;
        z.watts[i] = has(d.watts) ? (float)d.watts : NAN;
        z.rx[i] = has(d.rx) ? (float)d.rx : NAN;
        z.tx[i] = has(d.tx) ? (float)d.tx : NAN;
        z.ram[i] = has(d.ram) ? (float)d.ram : NAN;
        if (has(d.watts)) kwh += d.watts * (double)f.step / 3.6e6;
    }
    z.kwh = kwh;
    VTTracks *tr = tracks;
    for (size_t k = 0; k < tr->n; k++) {
        free(tr->z[k]);
        tr->z[k] = NULL;
        tr->zn[k] = 0;
        int si = [fx find:tr->names[k]];
        if (si < 0) continue;
        float *out = malloc((n ? n : 1) * sizeof *out);
        if (!out) abort();
        uint32_t sc = fx->scales[si] == 0 ? 1 : fx->scales[si];
        for (size_t i = 0; i < n; i++) {
            const VTBucket *bk = &fx->buckets[si][i];
            out[i] = bk->n == 0 ? NAN : (float)((double)bk->avg / (double)sc);
        }
        tr->z[k] = out;
        tr->zn[k] = n;
    }
}

// Apply one frame received while drawing live.
- (void)dispatch:(uint8_t)ty payload:(const uint8_t *)p length:(size_t)n {
    switch (ty) {
    case 'D': [self onDirectory:p length:n]; break;
    case 'L': [self onLive:p length:n]; break;
    case 'I': [info setBytes:p length:n]; break;
    case 'J': [jobs onJobs:p length:n]; break;
    case 'R': [self onResult:p length:n]; break;
    default: break;
    }
}

// Wait for one frame of type want and return its payload; directory, info
// and jobs frames meanwhile are applied, live frames kept for later.
- (NSData *)awaitFrame:(uint8_t)want timeout:(int)timeoutMs {
    VTConnection *cn = conn;
    if (!cn) return nil;
    for (;;) {
        uint8_t ty;
        const uint8_t *p;
        size_t n;
        int r;
        while ((r = [cn poll:&ty payload:&p length:&n]) == 1) {
            if (ty == want) return [NSData dataWithBytes:p length:n];
            switch (ty) {
            case 'D': [self onDirectory:p length:n]; break;
            case 'I': [info setBytes:p length:n]; break;
            case 'J': [jobs onJobs:p length:n]; break;
            case 'L': [pend_live setData:[NSData dataWithBytes:p length:n]]; break;
            case 'E': return nil;
            default: break;
            }
        }
        if (r < 0) return nil;
        if ([cn fill:timeoutMs] != 1) return nil;
    }
}

- (void)drainFrames {
    VTConnection *cn = conn;
    if (!cn) return;
    uint8_t ty;
    const uint8_t *p;
    size_t n;
    while ([cn poll:&ty payload:&p length:&n] == 1) [self dispatch:ty payload:p length:n];
}

// Names of the series needed for graphs (history queries).
- (NSArray<NSData *> *)graphNames {
    static const char *fixed[] = {"cpu",       "mem.used", "mem.total", "p.pkg", "p.core", "p.apu",  "p.apu.cpu", "p.apu.soc",
                                  "p.apu.gfx", "p.sys",    "p.cpu",     "p.gpu", "p.ane",  "p.dram", "p.display", "p.wall"};
    const size_t cap = 512;
    NSMutableArray<NSData *> *out = [NSMutableArray array];
    for (size_t i = 0; i < VT_ARRAY_LEN(fixed); i++) [out addObject:[NSData dataWithBytes:fixed[i] length:strlen(fixed[i])]];
    for (size_t k = 0; k < dir->n; k++) {
        if (out.count + 1 >= cap) break;
        const char *name = dir->names[k];
        size_t l = strlen(name);
        bool is_gpu = l > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isdig(name[1]) &&
                      (ends_with(name, ".u") || ends_with(name, ".pw"));
        bool is_net = starts_with(name, "n.") && (ends_with(name, ".rx") || ends_with(name, ".tx"));
        if (is_gpu || is_net) [out addObject:[NSData dataWithBytes:name length:l]];
    }
    for (size_t k = 0; k < tracks->n; k++) {
        if (out.count >= cap) break;
        [out addObject:[NSData dataWithBytes:tracks->names[k] length:strlen(tracks->names[k])]];
    }
    return out;
}

// Fill the live rings from the daemon's recent raw history (the whole ring,
// or only the gap since `since` for a host restored from the cache), then
// seed values still missing from the newest bucket.
- (void)prefill:(BOOL)hasSince since:(int64_t)since {
    if (!conn) return;
    NSData *pl = [self awaitFrame:'I' timeout:3000];
    if (!pl) return;
    [info setBytes:pl.bytes length:pl.length];
    // Zig 4b59f09: @intFromFloat of the remote interval (panics on negative,
    // huge or NaN values); clamped here as in later Zig
    double iv = or_else(info_num(info, "interval"), 1);
    interval_s = iv <= 0 || isnan(iv) ? 0 : iv >= 3600 ? 3600 : (uint32_t)iv;
    if (interval_s == 0) interval_s = 1;
    if (dir->n == 0) {
        pl = [self awaitFrame:'D' timeout:3000];
        if (!pl) return;
        [self onDirectory:pl.bytes length:pl.length];
    }
    {
        NSArray *names = [self graphNames];
        int64_t now = VTNowS();
        int64_t step = interval_s;
        int64_t start = now - HIST_N * step;
        if (hasSince) {
            if (now - since < step) return;
            if (since > start) start = since;
        }
        NSMutableData *b = [NSMutableData data];
        VTEncodeQuery(b, start, now, (uint32_t)step, names);
        if (![conn send:b]) return;
    }
    pl = [self awaitFrame:'R' timeout:5000];
    if (!pl) return;
    VTRFrame *f = [VTRFrame decode:pl.bytes length:pl.length];
    if (!f) return;
    VTFrameIndex *fx = [[VTFrameIndex alloc] initWithFrame:f];
    // only the last HIST_N buckets can stay in the rings
    size_t first = f.nb > HIST_N ? f.nb - HIST_N : 0;
    for (size_t i = first; i < f.nb; i++) {
        VTLook l = look_frame(fx, i);
        VTDerived d = app_derive(self, &l);
        [self pushDerived:&d];
        [tracks push:&l];
    }
    for (size_t di = 0; di < dir->n; di++) {
        if (dir->vals[di] != VT_MISSING) continue;
        int si = [fx find:dir->names[di]];
        if (si < 0) continue;
        size_t k = f.nb;
        while (k > 0) {
            k--;
            const VTBucket *bk = &fx->buckets[si][k];
            if (bk->n == 0) continue;
            double v = (double)bk->avg / (double)fx->scales[si];
            dir->vals[di] = vt_f2i(round(v * (double)dir->scales[di]));
            have_data = true;
            break;
        }
    }
}

// ------------------------------------------------------------ drawing

- (void)draw {
    VTScreen *s = scr;
    [s clear];
    bool tiny = style == STYLE_BTOP && !show_jobs ? (s->w < 16 || s->h < 2) : (s->w < 20 || s->h < 5);
    if (tiny) {
        scr_text(s, 0, 0, "vitals: too small", st_dim(), s->w);
        return;
    }
    if (show_fleet && fleet) {
        [fleet draw:s status:status_msg length:status_len];
        return;
    }
    if (show_jobs) {
        jobs->price = info_num(info, "price_per_kwh");
        const char *cur = info_get(info, "currency");
        jobs.currency = cur ? (VTString(cur, strlen(cur))) : @"$";
        char lb[96];
        const char *lm = app_loading_msg(self, lb, sizeof lb);
        if (lm && connecting) {
            scr_text(s, 0, 0, app_host_name(self), st_bold(), s->w);
            scr_text(s, 0, 2, lm, st_dim(), s->w);
            return;
        }
        int tracked = !info_get(info, "host") ? -1 : info_get(info, "jobs") != NULL;
        [jobs draw:s host:app_host_name(self) connected:conn != nil tracked:tracked];
        return;
    }
    if (style == STYLE_BTOP && btop_fits(s->w, s->h)) {
        btop_draw(self);
        return;
    }
    classic_draw(self);
}

// ------------------------------------------------------------ keys

- (void)toggleFleet {
    if (show_fleet) {
        show_fleet = false;
        [fleet close];
        layout.valid = false;
        return;
    }
    if (!fleet) fleet = [[VTFleet alloc] initWithHosts:hosts];
    [fleet open];
    show_fleet = true;
}

- (void)nextHost {
    if (hosts.count < 2) return;
    host_i = (host_i + 1) % hosts.count;
    connect_host(self);
}

- (void)prevHost {
    if (hosts.count < 2) return;
    host_i = (host_i + hosts.count - 1) % hosts.count;
    connect_host(self);
}

- (void)zoom:(int)d {
    int m = (int)mode + d;
    if (m < 0) m = 0;
    if (m > 4) m = 4;
    mode = (VTMode)m;
    if (mode == M_LIVE) offset = 0;
    z_dirty = true;
}

- (void)scroll:(int)d {
    if (mode == M_LIVE) {
        if (d > 0) {
            mode = M_H1;
            offset = 0;
            z_dirty = true;
        }
        return;
    }
    int64_t span = vt_mode_span[mode];
    int64_t o = vt_sat_add(offset, vt_div_floor(span, 2) * d);
    offset = o < 0 ? 0 : o;
    z_dirty = true;
}

- (BOOL)onKeys:(const uint8_t *)keys length:(size_t)n {
    BOOL changed = NO;
    for (size_t i = 0; i < n; i++) {
        uint8_t k = keys[i];
        if (k == 0x1b && i + 2 < n && keys[i + 1] == '[') {
            uint8_t a = keys[i + 2];
            i += 2;
            if (a == 'D') [self scroll:1];
            else if (a == 'C') [self scroll:-1];
            else if (a == 'Z') [self prevHost];
            else continue;
            changed = YES;
            continue;
        }
        switch (k) {
        case 'q':
        case 'Q':
        case 3: quit_flag = 1; break;
        case '\t': [self nextHost]; break;
        case '+':
        case '=':
        case 'z': [self zoom:-1]; break;
        case '-':
        case '_':
        case 'Z': [self zoom:1]; break;
        case 'h': [self scroll:1]; break;
        case 'l': [self scroll:-1]; break;
        case 'L':
        case 'g':
            mode = M_LIVE;
            offset = 0;
            break;
        case 'j':
        case 'J':
            show_jobs = !show_jobs;
            jobs->last_req_ns = 0;
            break;
        case 'r':
            backoff_ms = 0;
            reconnect_at_ns = 0;
            connect_host(self);
            break;
        case 'b':
        case 'B':
            style = style == STYLE_CLASSIC ? STYLE_BTOP : STYLE_CLASSIC;
            layout.valid = false;
            if (mode != M_LIVE) z_dirty = true;
            break;
        case 's':
        case 'S': net_sync = !net_sync; break;
        case 'f':
        case 'F': [self toggleFleet]; break;
        case 'p':
        case 'P':
            vt_privacy = (vt_privacy + 1) % 3;
            layout.valid = false;
            break;
        default:
            if (k >= '1' && k <= '9') {
                size_t idx = (size_t)(k - '1');
                // in the fleet view a number opens that host
                if (show_fleet && idx < hosts.count) [self toggleFleet];
                if (idx < hosts.count && idx != host_i) {
                    host_i = idx;
                    connect_host(self);
                }
                break;
            }
            continue;
        }
        changed = YES;
    }
    return changed;
}

@end

// ------------------------------------------------------------ local sampling

static void start_local(VTTuiApp *app) {
    if (app->local) return;
    VTLocalSource *l = [VTLocalSource new];
    l->reg = [VTRegistry new];
    l->col = VTCollectorCreate(l->reg);
    if (!l->col) return;
    l->sample = [VTSample new];
    app->local = l;
    app->interval_s = app->cfg.interval ? app->cfg.interval : 1;
    NSMutableString *ib = [NSMutableString stringWithFormat:@"host=%@\nsource=local\n", VTHostnameShort()];
    [l->sample resetCount:l->reg.count time:VTNowS()];
    [l->col sample:l->sample];
    [l->col appendInfo:ib];
    VTConfig *cfg = app->cfg;
    if (cfg.hasPrice) [ib appendFormat:@"price_per_kwh=%@\ncurrency=%@\n", VTZig(cfg.pricePerKwh, -1), cfg.currency];
    [ib appendFormat:@"baseline_watts=%@\npsu_efficiency=%@\n", VTZig(cfg.baselineWatts, -1), VTZig(cfg.psuEfficiency, -1)];
    NSData *d = VTBytes(ib);
    [app->info setBytes:d.bytes length:d.length];
}

static void stop_local(VTTuiApp *app) { app->local = nil; }

static void local_sample(VTTuiApp *app) {
    VTLocalSource *l = app->local;
    if (!l) return;
    [l->sample resetCount:l->reg.count time:VTNowS()];
    if ([l->col sample:l->sample] != 0) return;
    VTDir *dir = app->dir;
    if (dir->n != l->reg.count) {
        [dir reset:l->reg.count];
        for (NSUInteger i = 0; i < l->reg.count; i++) {
            VTSeriesInfo *si = l->reg[i];
            [dir set:i name:si.name.bytes length:si.name.length scale:si.scale];
        }
        [dir index];
        [app->tracks sync:dir];
    }
    for (size_t i = 0; i < l->sample.count && i < dir->n; i++) dir->vals[i] = l->sample.values[i];
    app->have_data = true;
    app->last_t = l->sample.t;
    [app pushHist];
}

// ------------------------------------------------------------ connection

static void paint_now(VTTuiApp *app) {
    if (!app->tty) return;
    size_t w, h;
    [app->term getWidth:&w height:&h];
    if (w != app->scr->w || h != app->scr->h) [app->scr resizeWidth:w height:h];
    [app draw];
    app->bytes_out += [app->scr flushTo:app->term.fdOut];
}

static uint64_t schedule_reconnect(VTTuiApp *app) {
    app->backoff_ms = app->backoff_ms == 0 ? 1000 : (app->backoff_ms * 2 < 10000 ? app->backoff_ms * 2 : 10000);
    app->reconnect_at_ns = VTMonoNs() + app->backoff_ms * 1000000ull;
    return app->backoff_ms / 1000;
}

static void conn_lost(VTTuiApp *app, const char *why) {
    [app->conn close];
    app->conn = nil;
    uint64_t wait = schedule_reconnect(app);
    [app setStatus:"daemon connection %s; reconnecting in %llus (r now)", why, (unsigned long long)wait];
}

static void connect_host(VTTuiApp *app) {
    [app->conn close];
    app->conn = nil;
    int64_t since = 0;
    BOOL has_since = [app switchState:&since];
    app->connecting = true;
    paint_now(app);
    VTHost *h = app->hosts[app->host_i];
    VTConnection *c = [VTConnection connectTo:h.addr];
    if (!c) {
        uint64_t wait = schedule_reconnect(app);
        if (app->host_i == 0) {
            start_local(app);
            [app setStatus:"no daemon on %s: sampling locally, retrying in %llus",
                           vt_privacy >= 1 ? "this host" : h.addr.UTF8String, (unsigned long long)wait];
        } else {
            if (vt_privacy >= 1)
                [app setStatus:"cannot connect to %s; retrying in %llus (r now)", app_host_name(app), (unsigned long long)wait];
            else
                [app setStatus:"cannot connect to %s (%s); retrying in %llus (r now)", h.name.UTF8String, h.addr.UTF8String,
                               (unsigned long long)wait];
            if (!app->have_data) {
                [app->info setBytes:"" length:0];
                [app->dir reset:0];
            }
        }
        app->connecting = false;
        return;
    }
    app->reconnect_at_ns = 0;
    app->backoff_ms = 0;
    app->last_frame_ns = VTMonoNs();
    stop_local(app);
    app->conn = c;
    NSMutableData *b = [NSMutableData data];
    [b appendData:VTFrame('i', nil)];
    [b appendData:VTFrame('s', nil)];
    [c send:b];
    app->status_len = 0;
    app->pend_live.length = 0;
    app->connecting = false;
    paint_now(app);
    [app prefill:has_since since:since];
    if (app->pend_live.length > 0) {
        NSData *pl = [app->pend_live copy];
        app->pend_live.length = 0;
        [app onLive:pl.bytes length:pl.length];
    }
    app->connecting = false;
}

// ------------------------------------------------------------ zoom

static size_t graph_width(VTTuiApp *app) {
    size_t cols = app->scr->w;
    if (cols < 84) return cols < 72 ? cols : 72;
    return (cols - 3) / 2;
}

static void refresh_zoom(VTTuiApp *app, size_t width) {
    app->z_dirty = false;
    app->z_last_ns = VTMonoNs();
    app->z_width = width;
    if (!app->conn) {
        app->z.n = 0;
        [app setStatus:"history needs the daemon (vitals daemon)"];
        return;
    }
    int64_t span = vt_mode_span[app->mode];
    int64_t end = vt_sat_add(VTNowS(), -app->offset);
    int64_t start = vt_sat_add(end, -span);
    size_t want = app->style == STYLE_BTOP ? 2 * app->scr->w : width;
    size_t nb = want < ZCAP ? want : ZCAP;
    if (nb < 8) nb = 8;
    int64_t stp = vt_div_floor(span, (int64_t)nb);
    uint32_t step = (uint32_t)(stp < 1 ? 1 : stp);
    NSMutableData *b = [NSMutableData data];
    VTEncodeQuery(b, start, end, step, [app graphNames]);
    [app->conn send:b];
}

bool app_zoomed(const VTTuiApp *app) { return app->mode != M_LIVE && app->z.n > 0; }

double last_z(const float *v, size_t n) {
    while (n > 0) {
        n--;
        if (!isnan(v[n])) return v[n];
    }
    return vnil();
}

// ------------------------------------------------------------ labels

const char *app_cached_label(VTTuiApp *app, char *buf, size_t cap) {
    if (app->cached_at == 0) return "";
    int64_t age = VTNowS() - app->cached_at;
    return fmtb(buf, cap, " · cached %llds ago", (long long)(age < 0 ? 0 : age));
}

const char *app_host_name(VTTuiApp *app) {
    const char *h = info_get(app->info, "host");
    return masked(app->priv_host, sizeof app->priv_host, 1, "host ", app->host_i + 1, h ? h : app_host_cname(app, app->host_i));
}

const char *app_cpu_model(VTTuiApp *app) {
    if (vt_privacy >= 2) return "CPU";
    const char *m = info_get(app->info, "cpu");
    return m ? m : "CPU";
}

const char *app_loading_msg(VTTuiApp *app, char *buf, size_t cap) {
    if (app->have_data || app->local) return NULL;
    const char *host =
        masked(app->priv_host, sizeof app->priv_host, 1, "host ", app->host_i + 1, app_host_cname(app, app->host_i));
    if (app->connecting) {
        const char *m = fmtb(buf, cap, "connecting to %s…", host);
        return *m ? m : "connecting…";
    }
    if (!app->conn) return NULL; // failed: the status line explains
    uint64_t now = VTMonoNs();
    if (now > app->connect_ns && now - app->connect_ns > 10000000000ull) {
        const char *m = fmtb(buf, cap, "still waiting for data from %s…", host);
        return *m ? m : "still waiting…";
    }
    return "loading…";
}

void app_footer(VTTuiApp *app, size_t y, size_t w) {
    VTScreen *s = app->scr;
    if (y >= s->h) return;
    if (app->status_len > 0) {
        scr_textn(s, 0, y, app->status_msg, app->status_len, st_fgc(C_YELLOW), w);
        return;
    }
    char ob[32] = "", b[256];
    if (app->offset > 0) fmtb(ob, sizeof ob, " -%lldh", (long long)vt_div_floor(app->offset, 3600));
    const char *hosts_hint = app->hosts.count > 1 ? " · tab host" : "";
    const char *sty = app->style == STYLE_BTOP ? "b classic" : "b btop";
    const char *sync_hint = app->style == STYLE_BTOP ? (app->net_sync ? " · s unsync" : " · s sync") : "";
    const char *priv = vt_privacy == 0 ? " · p privacy" : vt_privacy == 1 ? " · p privacy:names" : " · p privacy:all";
    fmtb(b, sizeof b, "q quits · %s%s · +/- zoom · ←→ scroll · %s%s · j jobs%s%s · %us", vt_mode_name[app->mode], ob, sty,
         sync_hint, hosts_hint, priv, app->interval_s);
    scr_text(s, 0, y, b, st_dim(), w);
}

// ------------------------------------------------------------ main loop

static void on_signal(int sig) {
    if (sig == SIGTERM || sig == SIGINT) quit_flag = 1;
    if (wake_fd >= 0) {
        int e = errno;
        ssize_t r = write(wake_fd, "x", 1);
        (void)r;
        errno = e;
    }
}

static int poll_ms(uint64_t until, uint64_t now) {
    if (until <= now) return 0;
    uint64_t ms = (until - now) / 1000000ull + 1;
    return ms > 1000000 ? 1000000 : (int)ms;
}

static void run(VTTuiApp *app) {
    [app->term enter];
    app->tty = true;
    if (pipe(app->wake) == 0) {
        wake_fd = app->wake[1];
        struct sigaction act;
        memset(&act, 0, sizeof act);
        act.sa_handler = on_signal;
        sigaction(SIGWINCH, &act, NULL);
        sigaction(SIGTERM, &act, NULL);
        // Ctrl-C with ISIG on: quit cleanly (the Zig TUI dies on SIGINT and
        // leaves the terminal in the alternate screen)
        sigaction(SIGINT, &act, NULL);
        fcntl(app->wake[1], F_SETFL, fcntl(app->wake[1], F_GETFL) | O_NONBLOCK);
        fcntl(app->wake[0], F_SETFD, FD_CLOEXEC);
        fcntl(app->wake[1], F_SETFD, FD_CLOEXEC);
    }
    signal(SIGPIPE, SIG_IGN);
    connect_host(app);
    uint64_t next_local_ns = VTMonoNs() + 300000000ull;
    bool dirty = true;
    int64_t last_age_s = 0;
    while (!quit_flag) {
        @autoreleasepool {
            size_t w, h;
            [app->term getWidth:&w height:&h];
            if (w != app->scr->w || h != app->scr->h) {
                [app->scr resizeWidth:w height:h];
                dirty = true;
                if (app->mode != M_LIVE) app->z_dirty = true;
            }
            if (app->mode != M_LIVE && (app->z_dirty || VTMonoNs() - app->z_last_ns > 30000000000ull))
                refresh_zoom(app, graph_width(app));
            if (!app->have_data && app->conn && !app->slow_painted && VTMonoNs() > app->connect_ns &&
                VTMonoNs() - app->connect_ns > 10000000000ull) {
                app->slow_painted = true;
                dirty = true;
            }
            if ((app->cached_at != 0 || app->jobs->cached_at != 0 || app->show_fleet) && VTNowS() != last_age_s) {
                last_age_s = VTNowS();
                dirty = true;
            }
            if (dirty) {
                [app draw];
                app->bytes_out += [app->scr flushTo:app->term.fdOut];
                app->frames++;
                dirty = false;
            }
            struct pollfd pfds[3 + FLEET_MAX_HOSTS];
            size_t np = 0;
            pfds[np++] = (struct pollfd){0, POLLIN, 0};
            pfds[np++] = (struct pollfd){app->wake[0], POLLIN, 0};
            pfds[np++] = (struct pollfd){app->conn ? app->conn.fd : -1, POLLIN, 0};
            if (app->fleet) np += [app->fleet pollFDs:pfds + 3 capacity:FLEET_MAX_HOSTS];
            int timeout = 1000;
            if (app->fleet) {
                int ft = [app->fleet timeoutMs];
                if (ft < timeout) timeout = ft;
            }
            if (app->local) timeout = poll_ms(next_local_ns, VTMonoNs());
            if (app->reconnect_at_ns != 0) {
                int until = poll_ms(app->reconnect_at_ns, VTMonoNs());
                if (until < timeout) timeout = until;
            }
            poll(pfds, (nfds_t)np, timeout);
            // the terminal went away: leave instead of spinning
            if ((pfds[0].revents & (POLLHUP | POLLERR | POLLNVAL)) && !(pfds[0].revents & POLLIN)) break;
            if (pfds[0].revents & POLLIN) {
                uint8_t kb[64];
                ssize_t n = read(0, kb, sizeof kb);
                if (n <= 0) break;
                if ([app onKeys:kb length:(size_t)n]) dirty = true;
            }
            if (pfds[1].revents & POLLIN) {
                char wb[64];
                ssize_t r = read(app->wake[0], wb, sizeof wb);
                (void)r;
                dirty = true;
            }
            if (app->fleet) {
                if ([app->fleet handle:pfds + 3 count:np - 3] && app->show_fleet) dirty = true;
                if ([app->fleet tick] && app->show_fleet) dirty = true;
            }
            if (app->conn && (pfds[2].revents & (POLLIN | POLLHUP | POLLERR))) {
                int r = [app->conn fill:0];
                if (r == 0) conn_lost(app, "closed");
                else if (r == 1) {
                    app->last_frame_ns = VTMonoNs();
                    [app drainFrames];
                } else if (r == -1 && (pfds[2].revents & (POLLHUP | POLLERR))) {
                    // Zig treats a failed read as "interrupted" and retries; a
                    // hung-up socket then never closes: count it as closed
                    conn_lost(app, "closed");
                } else if (r == -1) {
                    // a corrupt stream (bad frame length) cannot recover
                    conn_lost(app, "closed");
                }
                dirty = true;
            }
            if (app->conn) {
                uint64_t quiet = 3ull * app->interval_s * 1000000000ull;
                if (quiet < 10000000000ull) quiet = 10000000000ull;
                uint64_t now = VTMonoNs();
                if (now > app->last_frame_ns && now - app->last_frame_ns > quiet) {
                    conn_lost(app, "went silent");
                    dirty = true;
                }
            }
            if (app->reconnect_at_ns != 0 && VTMonoNs() >= app->reconnect_at_ns) {
                app->reconnect_at_ns = 0;
                connect_host(app);
                dirty = true;
            }
            if (app->local && VTMonoNs() >= next_local_ns) {
                local_sample(app);
                next_local_ns = VTMonoNs() + (uint64_t)app->interval_s * 1000000000ull;
                dirty = true;
            }
            if (app->show_jobs && app->conn) [app->jobs maybeRequest:app->conn];
        }
    }
    [app->term leave];
    wake_fd = -1;
}

// ------------------------------------------------------------ dump

// Zig's std.fmt.parseInt(usize, s, 10): an optional '+', digits with single
// underscores between them; returns NULL or Zig's error name.
static const char *zig_parse_usize(const char *p, const char *e, uint64_t *out) {
    if (p < e && *p == '+') p++;
    if (p == e || *p == '_' || e[-1] == '_') return "InvalidCharacter";
    uint64_t v = 0;
    for (; p < e; p++) {
        if (*p == '_') {
            if (p[-1] == '_') return "InvalidCharacter";
            continue;
        }
        if (*p < '0' || *p > '9') return "InvalidCharacter";
        if (__builtin_mul_overflow(v, 10, &v) || __builtin_add_overflow(v, (uint64_t)(*p - '0'), &v)) return "Overflow";
    }
    *out = v;
    return NULL;
}

// --dump WxH as Zig main parses it: the error names match the ones Zig's
// runtime prints when main returns them
static const char *parse_size(NSString *spec, size_t *w, size_t *h) {
    const char *s = spec.UTF8String;
    const char *x = strchr(s, 'x');
    if (!x) return "BadSize";
    uint64_t v[2];
    const char *err = zig_parse_usize(s, x, &v[0]);
    if (!err) err = zig_parse_usize(x + 1, s + strlen(s), &v[1]);
    if (err) return err;
    // a row (up to 4 bytes and an SGR per cell) must fit the line buffer
    if (v[0] > 900 || v[1] > 1000) return "BadSize";
    *w = (size_t)v[0];
    *h = (size_t)v[1];
    return NULL;
}

static int dump(VTTuiApp *app, NSString *spec, BOOL ansi) {
    size_t w, h;
    const char *err = parse_size(spec, &w, &h);
    if (err) {
        // Zig main returns the error from main: its runtime prints this, exit 1
        VTErr(@"error: %s\n", err);
        return 1;
    }
    signal(SIGPIPE, SIG_IGN);
    [app->scr resizeWidth:w height:h];
    if (!app->show_fleet) connect_host(app);
    if (app->show_fleet && app->fleet) [app->fleet gather:3000];
    uint64_t until = VTMonoNs() + 2500000000ull;
    while (!app->show_fleet && VTMonoNs() < until) {
        @autoreleasepool {
            if (app->local) {
                local_sample(app);
                VTSleepMs((uint64_t)app->interval_s * 1000);
            } else if (app->conn) {
                if (app->show_jobs) [app->jobs maybeRequest:app->conn];
                int r = [app->conn fill:200];
                if (r == 0 || r == -1) {
                    // closed or broken: nothing more will arrive
                    app->conn = nil;
                    continue;
                }
                [app drainFrames];
            } else {
                VTSleepMs(50); // no daemon: wait out the window, do not spin
            }
        }
    }
    if (app->mode != M_LIVE) {
        refresh_zoom(app, graph_width(app));
        if (app->conn) {
            uint64_t t_end = VTMonoNs() + 3000000000ull;
            while (app->z.n == 0 && VTMonoNs() < t_end) {
                int r = [app->conn fill:200];
                if (r == 0 || r == -1) break;
                [app drainFrames];
            }
        }
    }
    [app draw];
    NSMutableData *line = [NSMutableData dataWithCapacity:w * (4 + 64) + 16];
    char tmp[VT_MAX_SGR + 16];
    for (size_t y = 0; y < h; y++) {
        line.length = 0;
        bool have = false;
        uint64_t cur = 0;
        for (size_t xx = 0; xx < w; xx++) {
            VTCell c = app->scr->back[y * w + xx];
            if (ansi && (!have || cur != st_bits(c.st))) {
                size_t k = 0;
                scr_sgr(tmp, &k, c.st);
                [line appendBytes:tmp length:k];
                cur = st_bits(c.st);
                have = true;
            }
            size_t k = utf8_put(tmp, c.ch);
            [line appendBytes:tmp length:k];
        }
        if (ansi) [line appendBytes:"\x1b[0m" length:4];
        else {
            const char *p = line.bytes;
            size_t n = line.length;
            while (n > 0 && p[n - 1] == ' ') n--;
            line.length = n;
        }
        VTOutBytes(line.bytes, line.length);
        VTOutC("\n");
    }
    VTOutC("----\n");
    VTOutFlush();
    return 0;
}

// ------------------------------------------------------------ entry

// A hosts entry for this machine (one of its IPv4 addresses or localhost).
static bool is_local_addr(NSString *addrS) {
    const char *addr = addrS.UTF8String;
    char host[256];
    const char *colon = strrchr(addr, ':');
    size_t hl = colon ? (size_t)(colon - addr) : strlen(addr);
    if (hl >= sizeof host) return false;
    memcpy(host, addr, hl);
    host[hl] = 0;
    if (!strcmp(host, "localhost") || starts_with(host, "127.")) return true;
    struct ifaddrs *ifa = NULL;
    if (getifaddrs(&ifa) != 0) return false;
    bool found = false;
    for (struct ifaddrs *it = ifa; it && !found; it = it->ifa_next) {
        if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
        char t[INET_ADDRSTRLEN];
        const struct sockaddr_in *sin = (const struct sockaddr_in *)(const void *)it->ifa_addr;
        if (inet_ntop(AF_INET, &sin->sin_addr, t, sizeof t) && !strcmp(t, host)) found = true;
    }
    freeifaddrs(ifa);
    return found;
}

int VTTuiMain(VTConfig *cfg, NSString *host_arg, VTTuiOptions *opts) {
    // --zoom N: as Zig parses a u8 (anything else is 0); past the last level
    // is rejected
    int zoom = opts.zoom < 0 || opts.zoom > 255 ? 0 : opts.zoom;
    if (zoom > 4) {
        VTErr(@"vitals: --zoom takes 0 to 4\n");
        return 2;
    }
    VTTermColorMode = opts.dumpAnsi ? VTColorTrue : VTDetectColorMode();
    if (opts.privacy > 0) vt_privacy = opts.privacy > 2 ? 2 : opts.privacy;
    VTTuiApp *app = [[VTTuiApp alloc] initWithConfig:cfg];
    app->style = [cfg.style isEqualToString:@"classic"] ? STYLE_CLASSIC : STYLE_BTOP;
    app->mem_split = [cfg.memGraphs isEqualToString:@"split"];
    app->cache_ttl = cfg.cacheTTL;
    VTLoadBtopTheme(cfg.btopTheme);
    app->net_sync = vt_bopts.net_sync;
    if (opts.style) app->style = [opts.style isEqualToString:@"classic"] ? STYLE_CLASSIC : STYLE_BTOP;
    [app addHost:@"local" address:cfg.socket];
    NSString *self_name = nil;
    for (VTHost *h in cfg.hosts) {
        if (is_local_addr(h.addr)) {
            self_name = h.name;
            continue;
        }
        [app addHost:h.name address:h.addr];
    }
    if (host_arg) {
        bool found = self_name && [self_name isEqualToString:host_arg];
        for (NSUInteger i = 0; i < app->hosts.count; i++)
            if ([app->hosts[i].name isEqualToString:host_arg]) {
                app->host_i = i;
                found = true;
            }
        if (!found) {
            [app addHost:host_arg address:host_arg];
            app->host_i = app->hosts.count - 1;
        }
    }
    if (opts.fleet) [app toggleFleet];
    int rc = 0;
    if (opts.dump) {
        if (zoom > 0) app->mode = (VTMode)zoom;
        if (opts.jobs) app->show_jobs = true;
        rc = dump(app, opts.dump, opts.dumpAnsi);
    } else {
        if (opts.jobs) app->show_jobs = true;
        uint64_t t0 = VTMonoNs();
        run(app);
        if (getenv("VITALS_STATS")) {
            struct rusage ru;
            getrusage(RUSAGE_SELF, &ru);
            int64_t cpu_us = (int64_t)(ru.ru_utime.tv_sec + ru.ru_stime.tv_sec) * 1000000 + ru.ru_utime.tv_usec + ru.ru_stime.tv_usec;
            double wall_s = (double)(VTMonoNs() - t0) / 1e9;
            long rss_kib = VT_MACOS ? ru.ru_maxrss / 1024 : ru.ru_maxrss;
            VTErr(@"tui: %@s wall, %lld ms CPU (%@%% of a core), max RSS %ld KiB, %llu frames, %llu bytes out\n",
                  VTZig(wall_s, 1), (long long)(cpu_us / 1000), VTZig((double)cpu_us / 1e4 / wall_s, 3), rss_kib,
                  (unsigned long long)app->frames, (unsigned long long)app->bytes_out);
        }
    }
    return rc;
}

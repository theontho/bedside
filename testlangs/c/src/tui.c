/* vitals TUI (tui.zig): data model, daemon connection with reconnect and a
 * per-host cache, zoom queries, local sampling, the event loop and --dump.
 * Views: btop.c (default), tui_classic.c, fleet.c, jobsview.c. */
#include "tui_app.h"

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <signal.h>
#include <stdarg.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>
#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <windows.h>
#include <iphlpapi.h>
#include <psapi.h>
#else
#include <arpa/inet.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <sys/resource.h>
#endif

#include "btheme.h"
#include "collect.h"
#include "fleet.h"
#include "net.h"

const int64_t mode_span[5] = {0, 3600, 86400, 7 * 86400, 30 * 86400};
const char *const mode_name[5] = {"live", "1h", "1d", "1w", "1mo"};

/* ------------------------------------------------------------ formatting */

static char zring[16][64];
static unsigned zpos;

const char *zd(double v, int prec) {
    char *b = zring[zpos++ % 16];
    return zfmt(b, 64, v, prec);
}

const char *zdw(double v, int prec, int width, char align) {
    char t[64];
    zfmt(t, sizeof t, v, prec);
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

/* buf holds the first max bytes of a longer text: cut it as fmt_cut does */
static size_t cut_full(char *buf, size_t max) {
    size_t keep;
    if (max < 3) {
        keep = utf8_prefix(buf, max, max > 0 ? max - 1 : 0);
    } else {
        keep = utf8_prefix(buf, max, max - 3);
        memcpy(buf + keep, "\xe2\x80\xa6", 3);
        keep += 3;
    }
    buf[keep] = 0;
    return keep;
}

size_t cut_text(char *buf, size_t max, const char *s, size_t len) {
    size_t n = len < max ? len : max;
    memcpy(buf, s, n);
    buf[n] = 0;
    return len <= max ? len : cut_full(buf, max);
}

size_t vfmt_cut(char *buf, size_t max, const char *fmt, va_list ap) {
    int n = vsnprintf(buf, max + 1, fmt, ap);
    if (n < 0) {
        buf[0] = 0;
        return 0;
    }
    return (size_t)n <= max ? (size_t)n : cut_full(buf, max);
}

size_t fmt_cut(char *buf, size_t max, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    size_t n = vfmt_cut(buf, max, fmt, ap);
    va_end(ap);
    return n;
}

/* Compact binary size: 7.1G, 512M, 660B. */
const char *human(char *buf, size_t cap, double n, const char *suffix) {
    static const char *units[] = {"B", "K", "M", "G", "T"};
    for (size_t i = 0; i < 5; i++) {
        if (fabs(n) < 1000 || i == 4) {
            if (i == 0) return fmtb(buf, cap, "%sB%s", zd(n, 0), suffix);
            if (fabs(n) < 100) return fmtb(buf, cap, "%s%s%s", zd(n, 1), units[i], suffix);
            return fmtb(buf, cap, "%s%s%s", zd(n, 0), units[i], suffix);
        }
        n /= 1024;
    }
    return "?";
}

const char *watts_str(char *buf, size_t cap, double w) {
    if (w < 10) return fmtb(buf, cap, "%sW", zd(w, 1));
    return fmtb(buf, cap, "%sW", zd(w, 0));
}

style_t pct_color(double p) {
    if (is_nil(p)) return st_dim();
    if (p >= 85) return st_fgc(C_RED);
    if (p >= 60) return st_fgc(C_YELLOW);
    return st_fgc(C_GREEN);
}

void local_hms(int64_t t, char *buf, size_t cap) {
    struct tm tm;
    local_tm(t, &tm);
    snprintf(buf, cap, "%02d:%02d:%02d", tm.tm_hour, tm.tm_min, tm.tm_sec);
}

/* ------------------------------------------------------------ name index */

static uint64_t hash_bytes(const char *p, size_t n) {
    uint64_t h = 1469598103934665603ull;
    for (size_t i = 0; i < n; i++) h = (h ^ (uint8_t)p[i]) * 1099511628211ull;
    return h;
}

void strmap_clear(strmap_t *m) {
    if (m->slot) memset(m->slot, 0, m->cap * sizeof *m->slot);
}
void strmap_free(strmap_t *m) {
    free(m->slot);
    m->slot = NULL;
    m->cap = 0;
}

void strmap_build(strmap_t *m, const str_t *names, size_t n) {
    size_t cap = 16;
    while (cap < n * 2 + 1) cap *= 2;
    if (cap != m->cap) {
        free(m->slot);
        m->slot = xcalloc(cap, sizeof *m->slot);
        m->cap = cap;
    } else strmap_clear(m);
    for (size_t i = 0; i < n; i++) {
        size_t k = hash_bytes(names[i].p, names[i].n) & (cap - 1);
        bool dup = false;
        while (m->slot[k]) {
            if (str_eq(names[m->slot[k] - 1], names[i])) {
                dup = true;
                break;
            }
            k = (k + 1) & (cap - 1);
        }
        if (!dup) m->slot[k] = (uint32_t)i + 1;
    }
}

int strmap_find(const strmap_t *m, const str_t *names, const char *name, size_t len) {
    if (!m->cap) return -1;
    str_t want = {name, len};
    size_t k = hash_bytes(name, len) & (m->cap - 1);
    while (m->slot[k]) {
        if (str_eq(names[m->slot[k] - 1], want)) return (int)m->slot[k] - 1;
        k = (k + 1) & (m->cap - 1);
    }
    return -1;
}

/* ------------------------------------------------------------ directory */

void dir_init(dir_t *d) { memset(d, 0, sizeof *d); }

static void dir_drop_names(dir_t *d) {
    for (size_t i = 0; i < d->n; i++) free((void *)d->names[i].p);
}

void dir_free(dir_t *d) {
    dir_drop_names(d);
    free(d->names);
    free(d->scales);
    free(d->vals);
    strmap_free(&d->map);
    memset(d, 0, sizeof *d);
}

void dir_reset(dir_t *d, size_t n) {
    dir_drop_names(d);
    free(d->names);
    free(d->scales);
    free(d->vals);
    d->n = n;
    d->names = xcalloc(n ? n : 1, sizeof *d->names);
    d->scales = xcalloc(n ? n : 1, sizeof *d->scales);
    d->vals = xmalloc((n ? n : 1) * sizeof *d->vals);
    for (size_t i = 0; i < n; i++) {
        d->vals[i] = MISSING;
        d->names[i] = (str_t){xstrdup(""), 0};
        d->scales[i] = 1;
    }
    strmap_build(&d->map, d->names, 0);
}

void dir_set(dir_t *d, size_t i, const char *name, size_t len, uint32_t scale) {
    free((void *)d->names[i].p);
    d->names[i] = (str_t){xstrndup(name, len), len};
    d->scales[i] = scale == 0 ? 1 : scale;
}

void dir_index(dir_t *d) { strmap_build(&d->map, d->names, d->n); }

int dir_find(const dir_t *d, const char *name) { return strmap_find(&d->map, d->names, name, strlen(name)); }

double dir_get(const dir_t *d, const char *name) {
    int i = dir_find(d, name);
    if (i < 0) return nil();
    int64_t v = d->vals[i];
    if (v == MISSING) return nil();
    return (double)v / (double)d->scales[i];
}

/* ------------------------------------------------------------ info */

void info_set(info_t *i, const char *text, size_t n) {
    if (n > INFO_CAP) n = INFO_CAP;
    memcpy(i->buf, text, n);
    i->len = n;
    i->buf[n] = 0;
    for (size_t k = 0; k < n; k++)
        if (i->buf[k] == '\n') i->buf[k] = 0;
}

const char *info_next(const info_t *i, const char *line) {
    const char *p = line ? line + strlen(line) + 1 : i->buf;
    if (p > i->buf + i->len || (p == i->buf + i->len && (line || i->len == 0))) return NULL;
    return p;
}

const char *info_get(const info_t *i, const char *key) {
    size_t kl = strlen(key);
    for (const char *l = info_next(i, NULL); l; l = info_next(i, l)) {
        const char *eq = strchr(l, '=');
        if (!eq) continue;
        if ((size_t)(eq - l) == kl && !memcmp(l, key, kl)) return eq + 1;
    }
    return NULL;
}

/* Remote text: non-finite values are treated as absent (the Zig reference
 * at 4b59f09 accepted "nan"/"inf" and then panicked casting them). */
double info_num(const info_t *i, const char *key) {
    const char *v = info_get(i, key);
    if (!v || !*v || *v == ' ' || *v == '\t') return nil();
    char *e;
    double x = strtod(v, &e);
    if (*e || !isfinite(x)) return nil();
    return x;
}

/* ------------------------------------------------------------ lookups */

double look_get(const look_t *l, const char *name) {
    if (l->d) return dir_get(l->d, name);
    int k = strmap_find(l->fm, l->fnames, name, strlen(name));
    if (k < 0) return nil();
    const rseries_t *s = &l->f->series[k];
    const bucket_t *bk = &s->b[l->i];
    if (bk->n == 0) return nil();
    return (double)bk->avg / (double)s->scale;
}

/* A frame lookup: names and their index, built once per frame. */
typedef struct {
    str_t *names;
    strmap_t map;
} fidx_t;
static void fidx_build(fidx_t *x, const rframe_t *f) {
    x->names = xcalloc(f->ns ? f->ns : 1, sizeof *x->names);
    for (size_t i = 0; i < f->ns; i++) x->names[i] = f->series[i].name;
    memset(&x->map, 0, sizeof x->map);
    strmap_build(&x->map, x->names, f->ns);
}
static void fidx_free(fidx_t *x) {
    free(x->names);
    strmap_free(&x->map);
}
static const rseries_t *fidx_find(const fidx_t *x, const rframe_t *f, const char *name) {
    int k = strmap_find(&x->map, x->names, name, strlen(name));
    return k < 0 ? NULL : &f->series[k];
}

/* ------------------------------------------------------------ tracks */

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
    for (size_t i = 0; i < ARRAY_LEN(fixed); i++)
        if (!strcmp(fixed[i], name)) return true;
    return false;
}

void tracks_clear(tracks_t *t) {
    for (size_t i = 0; i < t->n; i++) {
        free(t->names[i]);
        free(t->hist[i]);
        free(t->z[i]);
    }
    t->n = 0;
}

void tracks_free(tracks_t *t) {
    tracks_clear(t);
    free(t->names);
    free(t->hist);
    free(t->z);
    free(t->zn);
    memset(t, 0, sizeof *t);
}

int tracks_find(const tracks_t *t, const char *name) {
    for (size_t i = 0; i < t->n; i++)
        if (!strcmp(t->names[i], name)) return (int)i;
    return -1;
}

void tracks_sync(tracks_t *t, const dir_t *d) {
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k].p;
        if (!tracks_wanted(name) || tracks_find(t, name) >= 0) continue;
        if (t->n == t->cap) {
            t->cap = t->cap ? t->cap * 2 : 32;
            t->names = xrealloc(t->names, t->cap * sizeof *t->names);
            t->hist = xrealloc(t->hist, t->cap * sizeof *t->hist);
            t->z = xrealloc(t->z, t->cap * sizeof *t->z);
            t->zn = xrealloc(t->zn, t->cap * sizeof *t->zn);
        }
        t->names[t->n] = xstrdup(name);
        t->hist[t->n] = xcalloc(1, sizeof(hist_t));
        t->z[t->n] = NULL;
        t->zn[t->n] = 0;
        t->n++;
    }
}

void tracks_push(tracks_t *t, const look_t *l) {
    for (size_t i = 0; i < t->n; i++) hist_push(t->hist[i], look_get(l, t->names[i]));
}

/* ------------------------------------------------------------ derivations */

size_t gpus_of(const info_t *info, gpudesc_t *out, size_t cap) {
    size_t n = 0;
    for (const char *l = info_next(info, NULL); l; l = info_next(info, l)) {
        if (!starts_with(l, "gpu.")) continue;
        const char *eq = strchr(l, '=');
        if (!eq) continue;
        if (n == cap) break;
        const char *pre = l + 4;
        size_t pl = (size_t)(eq - pre);
        if (pl == 0) continue; /* "gpu.=x": no prefix */
        gpudesc_t g;
        memset(&g, 0, sizeof g);
        g.kind = pre[0] == 'g' ? GK_NVIDIA : pre[0] == 'a' ? GK_AMD : GK_APPLE;
        g.name = eq + 1;
        if (pl > 8) pl = 8;
        memcpy(g.prefix, pre, pl);
        g.prefix[pl] = 0;
        out[n++] = g;
    }
    return n;
}

size_t app_gpus(app_t *app, gpudesc_t *out) { return gpus_of(&app->info, out, MAX_GPUS); }

const char *app_iface_kind(app_t *app, const char *name) {
    char kb[64];
    if (!*fmtb(kb, sizeof kb, "if.%s", name)) return "";
    const char *v = info_get(&app->info, kb);
    return v ? v : "";
}

static void padd(power_t *p, const char *label, double w, double limit) {
    if (p->n < 8) p->parts[p->n++] = (ppart_t){label, w, limit};
}

power_t power_of(const info_t *info, const look_t *l) {
    power_t p;
    memset(&p, 0, sizeof p);
    p.total = nil();
    p.label = "";
    p.note = "";
    double sysw = look_get(l, "p.sys");
    if (has(sysw)) {
        padd(&p, "CPU", look_get(l, "p.cpu"), nil());
        padd(&p, "GPU", look_get(l, "p.gpu"), nil());
        double a = look_get(l, "p.ane");
        if (has(a) && a > 0.05) padd(&p, "ANE", a, nil());
        a = look_get(l, "p.dram");
        if (has(a)) padd(&p, "DRAM", a, nil());
        a = look_get(l, "p.display");
        if (has(a) && a > 0.05) padd(&p, "Display", a, nil());
        double known = 0;
        for (size_t i = 0; i < p.n; i++) known += or_else(p.parts[i].w, 0);
        if (sysw - known > 0.05) padd(&p, "Other", sysw - known, nil());
        p.total = sysw;
        p.label = "whole Mac";
        return p;
    }
    double apu = look_get(l, "p.apu");
    if (has(apu)) {
        double gfx = look_get(l, "p.apu.gfx");
        padd(&p, "CPU", look_get(l, "p.apu.cpu"), nil());
        if (has(gfx)) {
            padd(&p, "GPU", gfx, nil());
            padd(&p, "SoC", look_get(l, "p.apu.soc"), nil());
        } else padd(&p, "GPU+SoC", look_get(l, "p.apu.soc"), nil());
        p.total = apu;
        p.label = "chip";
        return p;
    }
    double cpuw = look_get(l, "p.cpu");
    if (has(cpuw)) {
        padd(&p, "CPU", cpuw, nil());
        padd(&p, "GPU", look_get(l, "p.gpu"), nil());
        p.total = cpuw + or_else(look_get(l, "p.gpu"), 0) + or_else(look_get(l, "p.ane"), 0);
        p.label = "chip";
        return p;
    }
    double pkg = look_get(l, "p.pkg");
    padd(&p, "CPU", pkg, nil());
    double gsum = 0;
    size_t ng = 0;
    gpudesc_t gd[MAX_GPUS];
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

/* "n.<if>.rx" -> "<if>" (false when the name is too short to have one: the
 * Zig reference slices name[2 .. len-3] unchecked and panics on "n.rx") */
static bool mid_name(const char *name, size_t pre, size_t suf, char *out, size_t cap) {
    size_t n = strlen(name);
    if (n < pre + suf || n - pre - suf >= cap) return false;
    memcpy(out, name + pre, n - pre - suf);
    out[n - pre - suf] = 0;
    return true;
}

derived_t app_derive(app_t *app, const look_t *l) {
    derived_t d;
    d.cpu = look_get(l, "cpu");
    d.ram = nil();
    double u = look_get(l, "mem.used"), t = look_get(l, "mem.total");
    if (has(u) && has(t) && t > 0) d.ram = 100 * u / t;
    for (size_t i = 0; i < MAX_GPUS; i++) d.gpu[i] = nil();
    gpudesc_t gd[MAX_GPUS];
    size_t ng = app_gpus(app, gd);
    for (size_t i = 0; i < ng; i++) {
        char kb[32];
        d.gpu[i] = look_get(l, fmtb(kb, sizeof kb, "%s.u", gd[i].prefix));
    }
    d.watts = power_of(&app->info, l).total;
    double rx = 0, tx = 0;
    bool any = false;
    for (size_t k = 0; k < app->dir.n; k++) {
        const char *name = app->dir.names[k].p;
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
    d.rx = any ? rx : nil();
    d.tx = any ? tx : nil();
    return d;
}

/* ------------------------------------------------------------ app state */

struct local_src {
    registry_t reg;
    collector_t *col;
    sample_t sample;
    pscanner_t *procs;
    power_mean_t procs_w; /* CPU package power since the last process scan (energy split) */
};

struct host_cache {
    int64_t saved, last_t;
    uint32_t interval_s;
    dir_t dir;
    info_t info;
    tracks_t tracks;
    hist_t h_cpu, h_gpu[MAX_GPUS], h_watts, h_ram, h_rx, h_tx;
    buf_t jobs;
};

static volatile sig_atomic_t quit_flag;
static vsock_t wake_fd = VSOCK_INVALID;
/* the terminal set up by run (restored by the signal and crash paths) */
static term_t *volatile active_term;
/* set on SIGCONT: repaint every cell */
static volatile sig_atomic_t redraw_all;
bool tui_quit_requested(void) { return quit_flag != 0; }
void tui_quit_reset(void) { quit_flag = 0; }

void app_init(app_t *app, config_t *cfg) {
    memset(app, 0, sizeof *app);
    app->cfg = cfg;
    app->t.fd_in = 0;
    app->t.fd_out = 1;
    dir_init(&app->dir);
    jobs_init(&app->jobs);
    app->z_dirty = true;
    app->interval_s = 1;
    app->wake[0] = app->wake[1] = VSOCK_INVALID;
    app->style = STYLE_BTOP;
    app->loaded = -1;
    app->cache_ttl = 900;
    pv_init(&app->pv);
    hits_clear(&app->hits);
}

static void free_cached(app_t *app, size_t i) {
    host_cache_t *hc = app->cache[i];
    if (!hc) return;
    dir_free(&hc->dir);
    tracks_free(&hc->tracks);
    buf_free(&hc->jobs);
    free(hc);
    app->cache[i] = NULL;
}

static void stop_local(app_t *app);

void app_free(app_t *app) {
    scr_free(&app->scr);
    scr_free(&app->vscr);
    pv_free(&app->pv);
    dir_free(&app->dir);
    jobs_free(&app->jobs);
    tracks_free(&app->tracks);
    for (size_t i = 0; i < MAX_CACHED; i++) free_cached(app, i);
    buf_free(&app->pend_live);
    stop_local(app);
    if (app->has_conn) conn_close(&app->conn);
    app->has_conn = false;
    if (app->fleet) fleet_free(app->fleet);
    for (size_t i = 0; i < app->nhosts; i++) {
        free(app->hosts[i].name);
        free(app->hosts[i].addr);
    }
    free(app->hosts);
    if (app->wake[0] != VSOCK_INVALID) sock_close(app->wake[0]);
    if (app->wake[1] != VSOCK_INVALID) sock_close(app->wake[1]);
}

void app_add_host(app_t *app, const char *name, const char *addr) {
    app->hosts = xrealloc(app->hosts, (app->nhosts + 1) * sizeof *app->hosts);
    app->hosts[app->nhosts].name = xstrdup(name);
    app->hosts[app->nhosts].addr = xstrdup(addr);
    app->nhosts++;
}

/* Move the loaded host's state into the cache, leaving the app empty. */
static void save_host(app_t *app) {
    if (app->loaded < 0) return;
    size_t i = (size_t)app->loaded;
    app->loaded = -1;
    if (i >= MAX_CACHED || app->dir.n == 0) return;
    free_cached(app, i);
    host_cache_t *hc = xcalloc(1, sizeof *hc);
    hc->saved = now_s();
    hc->last_t = app->last_t;
    hc->interval_s = app->interval_s;
    hc->dir = app->dir;
    hc->info = app->info;
    hc->tracks = app->tracks;
    hc->h_cpu = app->h_cpu;
    memcpy(hc->h_gpu, app->h_gpu, sizeof hc->h_gpu);
    hc->h_watts = app->h_watts;
    hc->h_ram = app->h_ram;
    hc->h_rx = app->h_rx;
    hc->h_tx = app->h_tx;
    hc->jobs = app->jobs.raw;
    memset(&app->jobs.raw, 0, sizeof app->jobs.raw);
    dir_init(&app->dir);
    memset(&app->tracks, 0, sizeof app->tracks);
    app->cache[i] = hc;
}

/* Restore host i from the cache if younger than the TTL. */
static bool restore_host(app_t *app, size_t i, int64_t *saved) {
    if (i >= MAX_CACHED) return false;
    host_cache_t *hc = app->cache[i];
    if (!hc) return false;
    if (now_s() - hc->saved > app->cache_ttl) {
        free_cached(app, i);
        return false;
    }
    dir_free(&app->dir);
    tracks_free(&app->tracks);
    app->dir = hc->dir;
    app->tracks = hc->tracks;
    app->info = hc->info;
    app->last_t = hc->last_t;
    app->interval_s = hc->interval_s;
    app->h_cpu = hc->h_cpu;
    memcpy(app->h_gpu, hc->h_gpu, sizeof app->h_gpu);
    app->h_watts = hc->h_watts;
    app->h_ram = hc->h_ram;
    app->h_rx = hc->h_rx;
    app->h_tx = hc->h_tx;
    *saved = hc->saved;
    if (hc->jobs.len > 0) jobs_restore(&app->jobs, hc->jobs.p, hc->jobs.len, hc->saved);
    buf_free(&hc->jobs);
    free(hc);
    app->cache[i] = NULL;
    return true;
}

void app_set_status(app_t *app, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    /* cut, not dropped: "cannot connect to …" must show for a long address */
    app->status_len = vfmt_cut(app->status_msg, STATUS_MAX, fmt, ap);
    va_end(ap);
}

/* Swap the shown state to host_i (save the old host's, restore the new
 * one's from the cache or start empty). Returns 1 with *since when a
 * cached snapshot was restored. */
size_t app_switch_state(app_t *app, int64_t *since) {
    pv_reset(&app->pv);
    save_host(app);
    jobs_reset(&app->jobs);
    int64_t s = 0;
    bool got = restore_host(app, app->host_i, &s);
    app->cached_at = got ? s : 0;
    if (!got) {
        hist_clear(&app->h_cpu);
        for (size_t i = 0; i < MAX_GPUS; i++) hist_clear(&app->h_gpu[i]);
        hist_clear(&app->h_watts);
        hist_clear(&app->h_rx);
        hist_clear(&app->h_tx);
        hist_clear(&app->h_ram);
        tracks_clear(&app->tracks);
        dir_reset(&app->dir, 0);
        info_set(&app->info, "", 0);
        app->last_t = 0;
    }
    app->loaded = (long)app->host_i;
    app->z_dirty = true;
    app->have_data = got;
    app->connect_ns = mono_ns();
    app->slow_painted = false;
    app->status_len = 0;
    if (since) *since = s;
    return got ? 1 : 0;
}

/* ------------------------------------------------------------ frames */

static void push_derived(app_t *app, const derived_t *d) {
    hist_push(&app->h_cpu, d->cpu);
    for (size_t i = 0; i < MAX_GPUS; i++) hist_push(&app->h_gpu[i], d->gpu[i]);
    hist_push(&app->h_watts, d->watts);
    hist_push(&app->h_ram, d->ram);
    hist_push(&app->h_rx, d->rx);
    hist_push(&app->h_tx, d->tx);
}

static void push_hist(app_t *app) {
    look_t l = look_dir(&app->dir);
    derived_t d = app_derive(app, &l);
    push_derived(app, &d);
    tracks_push(&app->tracks, &l);
}

static void on_directory(app_t *app, const uint8_t *p, size_t len) {
    rd_t r = rd_init(p, len);
    uint32_t gen;
    uint16_t n;
    if (rd_u32(&r, &gen) || rd_u16(&r, &n)) return;
    /* the same directory again (resubscribe, restored host): keep values */
    if (n == app->dir.n && n > 0) {
        rd_t r2 = r;
        bool same = true;
        for (size_t i = 0; i < n && same; i++) {
            str_t name;
            uint32_t scale;
            if (rd_str16(&r2, &name) || rd_u32(&r2, &scale)) same = false;
            else if (!str_eq(name, app->dir.names[i]) || (scale == 0 ? 1 : scale) != app->dir.scales[i]) same = false;
        }
        if (same) {
            tracks_sync(&app->tracks, &app->dir);
            return;
        }
    }
    dir_reset(&app->dir, n);
    for (size_t i = 0; i < n; i++) {
        str_t name;
        uint32_t scale;
        if (rd_str16(&r, &name) || rd_u32(&r, &scale)) {
            /* truncated: keep what arrived (Zig leaves the rest undefined) */
            app->dir.n = i;
            break;
        }
        dir_set(&app->dir, i, name.p, name.n, scale);
    }
    dir_index(&app->dir);
    tracks_sync(&app->tracks, &app->dir);
}

void app_on_live(app_t *app, const uint8_t *p, size_t len) {
    rd_t r = rd_init(p, len);
    int64_t t;
    uint16_t n;
    if (rd_i64(&r, &t) || rd_u16(&r, &n)) return;
    for (size_t i = 0; i < n; i++) {
        int32_t v;
        if (rd_i32(&r, &v)) return;
        if (i < app->dir.n) app->dir.vals[i] = v == PROTO_NONE ? MISSING : v;
    }
    app->last_t = t;
    app->have_data = true;
    app->cached_at = 0;
    if (app->await_live) {
        app->await_live = false;
        app->status_len = 0;
    }
    push_hist(app);
}

static void on_result(app_t *app, const uint8_t *payload, size_t len) {
    rframe_t f;
    if (decode_result(payload, len, &f)) return;
    fidx_t fx;
    fidx_build(&fx, &f);
    size_t n = f.nb < ZCAP ? f.nb : ZCAP;
    app->z.n = n;
    app->z.start = f.start;
    app->z.end = sat_add(f.start, (int64_t)f.nb * (int64_t)f.step);
    app->z.tier_len = f.tier.n < 8 ? f.tier.n : 8;
    memcpy(app->z.tier, f.tier.p, app->z.tier_len);
    double kwh = 0;
    for (size_t i = 0; i < n; i++) {
        look_t l = {0, &f, &fx.map, fx.names, i};
        derived_t d = app_derive(app, &l);
        app->z.cpu[i] = has(d.cpu) ? (float)d.cpu : NAN;
        for (size_t g = 0; g < MAX_GPUS; g++) app->z.gpu[g][i] = has(d.gpu[g]) ? (float)d.gpu[g] : NAN;
        app->z.watts[i] = has(d.watts) ? (float)d.watts : NAN;
        app->z.rx[i] = has(d.rx) ? (float)d.rx : NAN;
        app->z.tx[i] = has(d.tx) ? (float)d.tx : NAN;
        app->z.ram[i] = has(d.ram) ? (float)d.ram : NAN;
        if (has(d.watts)) kwh += d.watts * (double)f.step / 3.6e6;
    }
    app->z.kwh = kwh;
    for (size_t k = 0; k < app->tracks.n; k++) {
        free(app->tracks.z[k]);
        app->tracks.z[k] = NULL;
        app->tracks.zn[k] = 0;
        const rseries_t *sr = fidx_find(&fx, &f, app->tracks.names[k]);
        if (!sr) continue;
        float *out = xmalloc((n ? n : 1) * sizeof *out);
        for (size_t i = 0; i < n; i++) {
            const bucket_t *bk = &sr->b[i];
            out[i] = bk->n == 0 ? NAN : (float)((double)bk->avg / (double)(sr->scale == 0 ? 1 : sr->scale));
        }
        app->tracks.z[k] = out;
        app->tracks.zn[k] = n;
    }
    fidx_free(&fx);
    rframe_free(&f);
}

/* Wait for one frame of type want and copy its payload; directory, info and
 * jobs frames meanwhile are applied, live frames kept for later. 0 ok. */
static int await_frame(app_t *app, uint8_t want, int timeout_ms, buf_t *out) {
    if (!app->has_conn) return -1;
    conn_t *cn = &app->conn;
    for (;;) {
        uint8_t ty;
        const uint8_t *p;
        size_t n;
        int r;
        while ((r = conn_poll(cn, &ty, &p, &n)) == 1) {
            if (ty == want) {
                buf_clear(out);
                buf_bytes(out, p, n);
                return 0;
            }
            switch (ty) {
            case 'D': on_directory(app, p, n); break;
            case 'I': info_set(&app->info, (const char *)p, n); break;
            case 'J': jobs_on_jobs(&app->jobs, p, n); break;
        case 'P': pv_on_procs(&app->pv, p, n); break;
        case 'N': pv_on_sensors(&app->pv, p, n); break;
            case 'L':
                buf_clear(&app->pend_live);
                buf_bytes(&app->pend_live, p, n);
                break;
            case 'E': return -2;
            default: break;
            }
        }
        if (r < 0) return -1;
        if (conn_fill(cn, timeout_ms) != 1) return -1;
    }
}

static void drain_frames(app_t *app) {
    if (!app->has_conn) return;
    uint8_t ty;
    const uint8_t *p;
    size_t n;
    while (conn_poll(&app->conn, &ty, &p, &n) == 1) {
        switch (ty) {
        case 'D': on_directory(app, p, n); break;
        case 'L': app_on_live(app, p, n); break;
        case 'I': info_set(&app->info, (const char *)p, n); break;
        case 'J': jobs_on_jobs(&app->jobs, p, n); break;
        case 'P': pv_on_procs(&app->pv, p, n); break;
        case 'N': pv_on_sensors(&app->pv, p, n); break;
        case 'R': on_result(app, p, n); break;
        default: break;
        }
    }
}

/* Names of the series needed for graphs (history queries). */
static size_t graph_names(app_t *app, str_t *buf, size_t cap) {
    static const char *fixed[] = {"cpu",  "mem.used",  "mem.total", "p.pkg", "p.core", "p.apu",   "p.apu.cpu", "p.apu.soc",
                                  "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"};
    size_t n = 0;
    for (size_t i = 0; i < ARRAY_LEN(fixed); i++) buf[n++] = str_c(fixed[i]);
    for (size_t k = 0; k < app->dir.n; k++) {
        if (n + 1 >= cap) break;
        const char *name = app->dir.names[k].p;
        size_t l = strlen(name);
        bool is_gpu = l > 2 && (name[0] == 'g' || name[0] == 'a' || name[0] == 'm') && isdig(name[1]) &&
                      (ends_with(name, ".u") || ends_with(name, ".pw"));
        bool is_net = starts_with(name, "n.") && (ends_with(name, ".rx") || ends_with(name, ".tx"));
        if (is_gpu || is_net) buf[n++] = app->dir.names[k];
    }
    for (size_t k = 0; k < app->tracks.n; k++) {
        if (n >= cap) break;
        buf[n++] = str_c(app->tracks.names[k]);
    }
    return n;
}

/* Fill the live rings from the daemon's recent raw history (the whole ring,
 * or only the gap since `since` for a host restored from the cache), then
 * seed values still missing from the newest bucket. */
static void prefill(app_t *app, bool has_since, int64_t since) {
    if (!app->has_conn) return;
    buf_t pl = {0};
    if (await_frame(app, 'I', 3000, &pl)) goto out;
    info_set(&app->info, (const char *)pl.p, pl.len);
    {
        /* Zig 4b59f09: @intFromFloat of the remote interval (panics on
         * negative, huge or NaN values); clamped here as in later Zig */
        double iv = or_else(info_num(&app->info, "interval"), 1);
        app->interval_s = iv <= 0 || isnan(iv) ? 0 : iv >= 3600 ? 3600 : (uint32_t)iv;
        if (app->interval_s == 0) app->interval_s = 1;
    }
    if (app->dir.n == 0) {
        if (await_frame(app, 'D', 3000, &pl)) goto out;
        on_directory(app, pl.p, pl.len);
    }
    {
        str_t names[512];
        size_t nn = graph_names(app, names, 512);
        int64_t now = now_s();
        int64_t iv = app->interval_s;
        int64_t start = now - HIST_N * iv;
        if (has_since) {
            if (now - since < iv) goto out;
            if (since > start) start = since;
        }
        buf_t b = {0};
        encode_query(&b, start, now, (uint32_t)iv, names, nn);
        int sr = conn_send(&app->conn, b.p, b.len);
        buf_free(&b);
        if (sr) goto out;
    }
    if (await_frame(app, 'R', 5000, &pl)) goto out;
    rframe_t f;
    if (decode_result(pl.p, pl.len, &f)) goto out;
    fidx_t fx;
    fidx_build(&fx, &f);
    /* only the last HIST_N buckets can stay in the rings */
    size_t first = f.nb > HIST_N ? f.nb - HIST_N : 0;
    for (size_t i = first; i < f.nb; i++) {
        look_t l = {0, &f, &fx.map, fx.names, i};
        derived_t d = app_derive(app, &l);
        push_derived(app, &d);
        tracks_push(&app->tracks, &l);
    }
    for (size_t di = 0; di < app->dir.n; di++) {
        if (app->dir.vals[di] != MISSING) continue;
        const rseries_t *sr = fidx_find(&fx, &f, app->dir.names[di].p);
        if (!sr) continue;
        size_t k = f.nb;
        while (k > 0) {
            k--;
            const bucket_t *bk = &sr->b[k];
            if (bk->n == 0) continue;
            double v = (double)bk->avg / (double)sr->scale;
            app->dir.vals[di] = f2i(trunc(round(v * (double)app->dir.scales[di])));
            app->have_data = true;
            break;
        }
    }
    fidx_free(&fx);
    rframe_free(&f);
out:
    buf_free(&pl);
}

/* ------------------------------------------------------------ local sampling */

static void start_local(app_t *app) {
    if (app->local) return;
    local_src_t *l = xcalloc(1, sizeof *l);
    l->col = collector_new(&l->reg);
    if (!l->col) {
        reg_free(&l->reg);
        free(l);
        return;
    }
    app->local = l;
    app->interval_s = app->cfg->interval;
    buf_t ib = {0};
    char hb[128];
    buf_printf(&ib, "host=%s\nsource=local\n", hostname_short(hb, sizeof hb));
    sample_reset(&l->sample, l->reg.n, now_s());
    collector_sample(l->col, &l->sample);
    collector_info(l->col, &ib);
    l->procs = pscanner_new();
    char kb[64];
    pscanner_keys_text(l->procs, kb, sizeof kb);
    buf_printf(&ib, "procs=%s\n", kb);
    if (app->cfg->has_price)
        buf_printf(&ib, "price_per_kwh=%s\ncurrency=%s\n", zd(app->cfg->price_per_kwh, -1), app->cfg->currency);
    buf_printf(&ib, "baseline_watts=%s\npsu_efficiency=%s\n", zd(app->cfg->baseline_watts, -1),
               zd(app->cfg->psu_efficiency, -1));
    info_set(&app->info, (const char *)ib.p, ib.len);
    buf_free(&ib);
}

static void stop_local(app_t *app) {
    local_src_t *l = app->local;
    if (!l) return;
    collector_free(l->col);
    reg_free(&l->reg);
    sample_free(&l->sample);
    if (l->procs) pscanner_free(l->procs);
    free(l);
    app->local = NULL;
}

static void local_panels(app_t *app);

static void local_sample(app_t *app) {
    local_src_t *l = app->local;
    if (!l) return;
    sample_reset(&l->sample, l->reg.n, now_s());
    if (collector_sample(l->col, &l->sample)) return;
    if (app->dir.n != l->reg.n) {
        dir_reset(&app->dir, l->reg.n);
        for (size_t i = 0; i < l->reg.n; i++)
            dir_set(&app->dir, i, l->reg.list[i].name, l->reg.list[i].len, l->reg.list[i].scale);
        dir_index(&app->dir);
        tracks_sync(&app->tracks, &app->dir);
    }
    for (size_t i = 0; i < l->sample.n && i < app->dir.n; i++) app->dir.vals[i] = l->sample.vals[i];
    app->have_data = true;
    app->last_t = l->sample.t;
    push_hist(app);
    local_panels(app);
}

/* Standalone mode: the process and sensors boxes from in-process readers. */
static void local_panels(app_t *app) {
    local_src_t *l = app->local;
    pview_t *pv = &app->pv;
    if (!l || (!pv->want_procs && !pv->want_sensors)) return;
    double cw = dir_get(&app->dir, "p.pkg");
    if (is_nil(cw)) cw = dir_get(&app->dir, "p.apu.cpu");
    buf_t b = {0};
    if (pv->want_procs) {
        power_mean_add(&l->procs_w, has(cw), has(cw) ? cw : 0);
        if (pv->key == PK_NET) pscanner_want_net(l->procs, mono_ns());
        /* every refresh on small hosts (as before); at the long period on
         * hosts with many processes, re-sorting the last scan in between
         * when the key or the scroll position changed */
        uint64_t now0 = mono_ns();
        bool scan = pscanner_period_ns(l->procs) <= PROCS_PERIOD_SMALL_NS || pscanner_window(l->procs) == 0 ||
                    pscanner_due(l->procs, now0, 100000000ULL);
        if (scan) {
            double w = 0;
            bool hw = power_mean_take(&l->procs_w, has(cw), has(cw) ? cw : 0, &w);
            pscanner_scan(l->procs, now0, hw, w);
        }
        if (scan || pv->p_req_ns == 0) {
            pv->p_req_ns = now0;
            pscanner_write(l->procs, &b, pv->key, pv_want_rows(pv), true);
            pv_on_procs(pv, b.p, b.len);
        }
    }
    uint64_t now = mono_ns();
    if (pv->want_sensors && (pv->s_req_ns == 0 || (now > pv->s_req_ns && now - pv->s_req_ns >= 5000000000ULL))) {
        pv->s_req_ns = now;
        buf_clear(&b);
        buf_cstr(&b, "t=0\n\n");
        collector_sensor_list(l->col, &b, &l->sample);
        pv_on_sensors(pv, b.p, b.len);
    }
    buf_free(&b);
}

/* ------------------------------------------------------------ connection */

static void paint_now(app_t *app) {
    if (!app->tty) return;
    size_t w, h;
    term_size(&app->t, &w, &h);
    if (w != app->scr.w || h != app->scr.h) scr_resize(&app->scr, w, h);
    app_draw(app);
    app->bytes_out += scr_flush(&app->scr, app->t.fd_out);
}

static uint64_t schedule_reconnect(app_t *app) {
    app->backoff_ms = app->backoff_ms == 0 ? 1000 : (app->backoff_ms * 2 < 10000 ? app->backoff_ms * 2 : 10000);
    app->reconnect_at_ns = mono_ns() + app->backoff_ms * 1000000ull;
    return app->backoff_ms / 1000;
}

static void conn_lost(app_t *app, const char *why) {
    if (app->has_conn) conn_close(&app->conn);
    app->has_conn = false;
    uint64_t wait = schedule_reconnect(app);
    app_set_status(app, "daemon connection %s; reconnecting in %llus (r now)", why, (unsigned long long)wait);
}

static void connect_host(app_t *app) {
    if (app->has_conn) conn_close(&app->conn);
    app->has_conn = false;
    /* a retry after a lost or failed connection (the status line says so):
     * keep saying it until data arrives, not a plain "loading…" */
    bool retry = app->status_len > 0 && app->loaded >= 0 && (size_t)app->loaded == app->host_i;
    int64_t since = 0;
    bool has_since = app_switch_state(app, &since) != 0;
    app->connecting = true;
    paint_now(app);
    host_t *h = &app->hosts[app->host_i];
    vsock_t fd = proto_connect(h->addr);
    if (fd == VSOCK_INVALID) {
        uint64_t wait = schedule_reconnect(app);
        if (app->host_i == 0) {
            start_local(app);
            app_set_status(app, "no daemon on %s: sampling locally, retrying in %llus",
                           g_privacy >= 1 ? "this host" : h->addr, (unsigned long long)wait);
        } else {
            if (g_privacy >= 1)
                app_set_status(app, "cannot connect to %s; retrying in %llus (r now)", app_host_name(app),
                               (unsigned long long)wait);
            else
                app_set_status(app, "cannot connect to %s (%s); retrying in %llus (r now)", h->name, h->addr,
                               (unsigned long long)wait);
            if (!app->have_data) {
                info_set(&app->info, "", 0);
                dir_reset(&app->dir, 0);
            }
        }
        app->connecting = false;
        return;
    }
    app->reconnect_at_ns = 0;
    app->backoff_ms = 0;
    app->last_frame_ns = mono_ns();
    stop_local(app);
    conn_init(&app->conn, fd);
    app->has_conn = true;
    buf_t b = {0};
    size_t at = frame_begin(&b, 'i');
    frame_end(&b, at);
    at = frame_begin(&b, 's');
    frame_end(&b, at);
    conn_send(&app->conn, b.p, b.len);
    buf_free(&b);
    app->status_len = 0;
    app->await_live = retry;
    if (retry) app_set_status(app, "reconnected; waiting for data from %s…", app_host_name(app));
    buf_clear(&app->pend_live);
    app->connecting = false;
    paint_now(app);
    prefill(app, has_since, since);
    if (app->pend_live.len > 0) {
        buf_t pl = app->pend_live;
        memset(&app->pend_live, 0, sizeof app->pend_live);
        app_on_live(app, pl.p, pl.len);
        buf_free(&pl);
    }
    app->connecting = false;
}

void app_connect_host(app_t *app) { connect_host(app); }
void app_conn_lost(app_t *app, const char *why) { conn_lost(app, why); }

/* ------------------------------------------------------------ zoom */

static size_t graph_width(app_t *app) {
    size_t cols = app->scr.w;
    if (cols < 84) return cols < 72 ? cols : 72;
    return (cols - 3) / 2;
}

static void refresh_zoom(app_t *app, size_t width) {
    app->z_dirty = false;
    app->z_last_ns = mono_ns();
    app->z_width = width;
    if (!app->has_conn) {
        app->z.n = 0;
        app_set_status(app, "history needs the daemon (vitals daemon)");
        return;
    }
    int64_t span = mode_span[app->mode];
    int64_t end = now_s() - app->offset;
    int64_t start = end - span;
    size_t want = app->style == STYLE_BTOP ? 2 * app->scr.w : width;
    size_t nb = want < ZCAP ? want : ZCAP;
    if (nb < 8) nb = 8;
    int64_t stp = div_floor(span, (int64_t)nb);
    uint32_t step = (uint32_t)(stp < 1 ? 1 : stp);
    str_t names[512];
    size_t nn = graph_names(app, names, 512);
    buf_t b = {0};
    encode_query(&b, start, end, step, names, nn);
    conn_send(&app->conn, b.p, b.len);
    buf_free(&b);
}

bool app_zoomed(const app_t *app) { return app->mode != M_LIVE && app->z.n > 0; }

double last_z(const float *v, size_t n) {
    while (n > 0) {
        n--;
        if (!isnan(v[n])) return v[n];
    }
    return nil();
}

/* ------------------------------------------------------------ labels */

const char *app_cached_label(app_t *app, char *buf, size_t cap) {
    if (app->cached_at == 0) return "";
    int64_t age = now_s() - app->cached_at;
    return fmtb(buf, cap, " · cached %llds ago", (long long)(age < 0 ? 0 : age));
}

uint8_t g_privacy = 0;

const char *vpn_label(void) { return g_privacy >= 2 ? "vpn" : "tailscale"; }

const char *masked(char *buf, size_t cap, uint8_t level, const char *prefix, size_t n, const char *real) {
    if (g_privacy < level) return real;
    const char *m = fmtb(buf, cap, "%s%zu", prefix, n);
    return *m ? m : prefix;
}

const char *app_host_name(app_t *app) {
    const char *h = info_get(&app->info, "host");
    return masked(app->priv_host, sizeof app->priv_host, 1, "host ", app->host_i + 1,
                  h ? h : app->hosts[app->host_i].name);
}

const char *app_cpu_model(app_t *app) {
    const char *m = info_get(&app->info, "cpu");
    return g_privacy >= 2 || !m ? "CPU" : m;
}

const char *app_loading_msg(app_t *app, char *buf, size_t cap) {
    if (app->have_data || app->local) return NULL;
    const char *host =
        masked(app->priv_host, sizeof app->priv_host, 1, "host ", app->host_i + 1, app->hosts[app->host_i].name);
    if (app->connecting) {
        const char *m = fmtb(buf, cap, "connecting to %s…", host);
        return *m ? m : "connecting…";
    }
    if (!app->has_conn) return NULL;
    if (mono_ns() - app->connect_ns > 10000000000ull && mono_ns() > app->connect_ns) {
        const char *m = fmtb(buf, cap, "still waiting for data from %s…", host);
        return *m ? m : "still waiting…";
    }
    return "loading…";
}

/* ------------------------------------------------------------ clicks */

void hits_clear(hits_t *h) {
    h->n = 0;
    h->dy = 0;
    h->clip_h = SIZE_MAX;
}

bool hits_add(hits_t *h, size_t x, size_t y, size_t w, size_t hh, act_t act) {
    if (w == 0 || hh == 0 || h->n == HITS_MAX) return false;
    size_t top = y > h->dy ? y : h->dy;
    size_t lim = h->clip_h > SIZE_MAX - h->dy ? SIZE_MAX : h->dy + h->clip_h;
    size_t bot = y + hh < lim ? y + hh : lim;
    if (bot <= top) return false;
    h->items[h->n++] = (hit_t){x, top - h->dy, w, bot - top, act};
    return true;
}

/* The topmost area at (x, y): later areas (tags in a border) are on top of
 * earlier ones (the box). */
act_t hits_at(const hits_t *h, size_t x, size_t y) {
    for (size_t i = h->n; i > 0; i--) {
        const hit_t *t = &h->items[i - 1];
        if (x >= t->x && x < t->x + t->w && y >= t->y && y < t->y + t->h) return t->act;
    }
    return (act_t){ACT_NONE, 0};
}

bool hits_has(const hits_t *h, act_t a) {
    for (size_t i = 0; i < h->n; i++)
        if (act_eq(h->items[i].act, a)) return true;
    return false;
}

/* Hints joined by " · " on row y. Hints from `pin` on (scroll counts) are
 * kept in view: when the line is too long they are right-aligned and the
 * others are cut before them. */
void hint_line(screen_t *s, size_t y, size_t w, const hint_t *segs, size_t n, size_t pin, hits_t *hits) {
    if (y >= s->h || w == 0) return;
    const char *sep = " · ";
    size_t total = 0, pinned = 0;
    bool any = false;
    for (size_t i = 0; i < n; i++) {
        if (!segs[i].t[0]) continue;
        total += ulen(segs[i].t) + (any && !segs[i].join ? 3 : 0);
        if (i >= pin) pinned += ulen(segs[i].t) + 3;
        any = true;
    }
    bool split = total > w && pinned > 0 && pinned < w;
    size_t x = 0;
    bool first = true;
    /* out of room: nothing more before the pinned part (no hint after a
     * gap, no "→" without its "←") */
    bool full = false;
    for (size_t i = 0; i < n; i++) {
        const hint_t *sg = &segs[i];
        if (!sg->t[0]) continue;
        if (split && i >= pin && x < w - pinned + 3) {
            x = w - pinned + 3;
            first = true;
            full = false;
        }
        if (full) continue;
        size_t lim = split && i < pin ? w - pinned : w;
        if (!first && !sg->join) {
            if (x + 3 >= lim) {
                full = true;
                continue;
            }
            x += scr_text(s, x, y, sep, st_dim(), lim - x);
        }
        first = false;
        if (x >= lim) {
            full = true;
            continue;
        }
        size_t ul = ulen(sg->t);
        size_t m = scr_text(s, x, y, sg->t, sg->has_st ? sg->st : st_dim(), lim - x);
        if (sg->act.kind != ACT_NONE && hits && m == ul) hits_add(hits, x, y, m, 1, sg->act);
        x += m;
        if (m < ul) full = true;
    }
}

void app_footer(app_t *app, size_t y, size_t w) {
    screen_t *s = &app->scr;
    if (y >= s->h) return;
    char ab[24] = "", bb[24] = "";
    /* a page taller than the window: rows above and below, kept in view */
    if (app->vscroll > 0) fmtb(ab, sizeof ab, "▲ %zu rows", app->vscroll);
    if (app->vscroll < app->vmax) fmtb(bb, sizeof bb, "▼ %zu rows", app->vmax - app->vscroll);
    if (app->status_len > 0) {
        char sm[sizeof app->status_msg + 1];
        memcpy(sm, app->status_msg, app->status_len);
        sm[app->status_len] = 0;
        hint_t segs[3] = {
            {.t = sm, .has_st = true, .st = st_fgc(C_YELLOW)},
            {.t = ab, .act = act_nav(NAV_PAGE_UP)},
            {.t = bb, .act = act_nav(NAV_PAGE_DOWN)},
        };
        hint_line(s, y, w, segs, 3, 1, &app->hits);
        return;
    }
    char ob[48], ib[16];
    const char *m = mode_name[app->mode];
    const char *mode = app->offset > 0 ? fmtb(ob, sizeof ob, "%s -%lldh", m, (long long)div_floor(app->offset, 3600)) : m;
    bool bt = app->style == STYLE_BTOP;
    hint_t segs[18] = {
        {.t = "q quits"},
        {.t = mode},
        {.t = "+", .act = act_key('+')},
        {.t = "/", .join = true},
        {.t = "-", .act = act_key('-'), .join = true},
        {.t = " zoom", .join = true},
        {.t = "←", .act = act_key('h')},
        {.t = "→", .act = act_key('l'), .join = true},
        {.t = " scroll", .join = true},
        {.t = bt ? "b classic" : "b btop", .act = act_key('b')},
        {.t = !bt ? "" : app->net_sync ? "s unsync" : "s sync", .act = act_key('s')},
        {.t = !(bt && app_panels_avail(app))                      ? ""
              : app->pv.want_procs || app->pv.want_sensors ? "o hide procs"
                                                           : "o procs",
         .act = act_key('o')},
        {.t = app->nhosts > 1 ? "tab host" : "", .act = act_key('\t')},
        {.t = "j jobs", .act = act_key('j')},
        {.t = g_privacy == 0 ? "p privacy" : g_privacy == 1 ? "p privacy:names" : "p privacy:all", .act = act_key('p')},
        {.t = fmtb(ib, sizeof ib, "%us", app->interval_s)},
        {.t = ab, .act = act_nav(NAV_PAGE_UP)},
        {.t = bb, .act = act_nav(NAV_PAGE_DOWN)},
    };
    hint_line(s, y, w, segs, 18, 16, &app->hits);
}

/* ------------------------------------------------------------ drawing */

void app_draw(app_t *app) {
    screen_t *s = &app->scr;
    scr_clear(s);
    hits_clear(&app->hits);
    /* only the btop host view has a page taller than the window */
    app->vmax = 0;
    app->vpage = 0;
    app->procs_on_screen = false;
    /* the boxes drawn below ask again: none shown (classic, jobs, fleet,
     * `o`, too small) means no process or sensor requests */
    app->pv.want_procs = false;
    app->pv.want_sensors = false;
    bool tiny = app->style == STYLE_BTOP && !app->show_jobs ? (s->w < 16 || s->h < 2) : (s->w < 20 || s->h < 5);
    if (tiny) {
        scr_text(s, 0, 0, "vitals: too small", st_dim(), s->w);
        return;
    }
    if (app->show_fleet && app->fleet) {
        fleet_draw(app->fleet, s, app->status_msg, app->status_len, &app->hits);
        return;
    }
    if (app->show_jobs) {
        app->jobs.price = info_num(&app->info, "price_per_kwh");
        const char *cur = info_get(&app->info, "currency");
        app->jobs.currency = cur ? cur : "$";
        const char *os = info_get(&app->info, "os");
        app->jobs.macos = os && !strcmp(os, "macos");
        char lb[96];
        const char *lm = app_loading_msg(app, lb, sizeof lb);
        if (lm && app->connecting) {
            scr_text(s, 0, 0, app_host_name(app), st_bold(), s->w);
            scr_text(s, 0, 2, lm, st_dim(), s->w);
            return;
        }
        /* jobs=1: tracked; jobs=0: off in its config */
        const char *jv = info_get(&app->info, "jobs");
        app->jobs.off = jv && !strcmp(jv, "0");
        int tracked = !info_get(&app->info, "host") ? -1 : jv && !strcmp(jv, "1");
        jobs_draw(&app->jobs, s, app_host_name(app), app->has_conn, tracked);
        /* its footer, when drawn, starts with "j back" */
        if (s->w >= 6) {
            const cell_t *row = s->back + (s->h - 1) * s->w;
            bool ok = true;
            for (size_t i = 0; i < 6; i++) ok = ok && row[i].ch == (uint32_t)"j back"[i];
            if (ok) hits_add(&app->hits, 0, s->h - 1, 6, 1, act_key('j'));
        }
        return;
    }
    if (app->style == STYLE_BTOP && btop_fits(s->w, s->h)) {
        btop_draw(app);
        return;
    }
    classic_draw(app);
}

/* ------------------------------------------------------------ key parsing */

mouse_t mouse_decode(uint32_t cb, size_t x1, size_t y1, bool released) {
    size_t x = x1 > 0 ? x1 - 1 : 0, y = y1 > 0 ? y1 - 1 : 0;
    uint8_t btn = (uint8_t)(cb & 3);
    if ((cb & 64) && !(cb & 128)) {
        mev_t ev = btn == 0 ? MEV_WHEEL_UP : btn == 1 ? MEV_WHEEL_DOWN : MEV_OTHER; /* else: horizontal wheel */
        return (mouse_t){ev, 0, x, y};
    }
    if (cb & 128) return (mouse_t){MEV_OTHER, 0, x, y}; /* buttons 8-11 */
    if (cb & 32) return (mouse_t){btn == 3 ? MEV_MOVE : MEV_DRAG, btn, x, y};
    if (released) return (mouse_t){MEV_RELEASE, btn, x, y};
    /* legacy reports say "released" with button 3, not which one */
    if (btn == 3) return (mouse_t){MEV_RELEASE, 0, x, y};
    return (mouse_t){MEV_PRESS, btn, x, y};
}

/* "<b;x;y" with final M (press, drag, wheel) or m (release). */
static bool parse_sgr_mouse(const uint8_t *p, size_t n, uint8_t final, mouse_t *out) {
    if (n < 2 || p[0] != '<') return false;
    uint32_t v[3];
    size_t i = 1;
    for (int k = 0; k < 3; k++) {
        size_t start = i;
        uint64_t x = 0;
        while (i < n && p[i] != ';') {
            if (p[i] < '0' || p[i] > '9') return false;
            x = x * 10 + (uint64_t)(p[i] - '0');
            if (x > UINT32_MAX) return false;
            i++;
        }
        if (i == start) return false;
        v[k] = (uint32_t)x;
        if (k < 2) {
            if (i == n) return false;
            i++; /* ';' */
        }
    }
    if (i != n) return false; /* a fourth field */
    *out = mouse_decode(v[0], v[1], v[2], final == 'm');
    return true;
}

/* The next key in b (n > 0) and its length in bytes. Complete CSI and SS3
 * sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse reports
 * are one key, so their coordinates are never read as keys. */
keyev_t parse_key(const uint8_t *b, size_t n) {
    keyev_t k;
    memset(&k, 0, sizeof k);
    k.len = 1;
    if (b[0] != 0x1b) {
        k.kind = KEY_BYTE;
        k.byte = b[0];
        return k;
    }
    k.kind = KEY_IGNORED;
    if (n == 1) return k;
    if (b[1] == '[') {
        /* legacy (X10) mouse: ESC [ M and three bytes, each value + 32 */
        if (n >= 3 && b[2] == 'M') {
            if (n < 6) {
                k.kind = KEY_INCOMPLETE;
                k.len = n;
                return k;
            }
            k.len = 6;
            if (b[3] < 32 || b[4] <= 32 || b[5] <= 32) return k;
            k.kind = KEY_MOUSE;
            k.m = mouse_decode((uint32_t)(b[3] - 32), (size_t)(b[4] - 32), (size_t)(b[5] - 32), false);
            return k;
        }
        size_t i = 2;
        while (i < n && b[i] >= 0x30 && b[i] <= 0x3f) i++; /* parameters */
        size_t pend = i;
        while (i < n && b[i] >= 0x20 && b[i] <= 0x2f) i++; /* intermediates */
        if (i == n) {
            k.kind = KEY_INCOMPLETE;
            k.len = n;
            return k;
        }
        if (b[i] >= 0x40 && b[i] <= 0x7e) {
            k.len = i + 1;
            const uint8_t *params = b + 2;
            size_t np = pend - 2;
            if (np > 0 && params[0] == '<' && (b[i] == 'M' || b[i] == 'm')) {
                /* a malformed report is dropped whole, never typed */
                if (parse_sgr_mouse(params, np, b[i], &k.m)) k.kind = KEY_MOUSE;
                return k;
            }
            k.kind = KEY_CSI;
            k.params = params;
            k.nparams = np;
            k.final = b[i];
            return k;
        }
        k.len = i; /* broken: drop what was read */
        return k;
    }
    if (b[1] == 'O') {
        size_t i = 2;
        while (i < n && ((b[i] >= '0' && b[i] <= '9') || b[i] == ';')) i++; /* modifiers */
        if (i == n) {
            k.kind = KEY_INCOMPLETE;
            k.len = n;
            return k;
        }
        if (b[i] >= 0x40 && b[i] <= 0x7e) {
            k.kind = KEY_SS3;
            k.final = i == 2 ? b[i] : 0;
            k.len = i + 1;
            return k;
        }
        k.len = i;
        return k;
    }
    /* ESC ESC [ C (alt+arrow): the second ESC starts the sequence */
    if (b[1] == 0x1b) return k;
    k.len = 2; /* alt+key */
    return k;
}

/* ------------------------------------------------------------ keys */

static void toggle_fleet(app_t *app) {
    if (app->show_fleet) {
        app->show_fleet = false;
        if (app->fleet) fleet_close(app->fleet);
        app->layout.valid = false;
        return;
    }
    if (!app->fleet) app->fleet = fleet_new(app->hosts, app->nhosts);
    fleet_open(app->fleet);
    app->show_fleet = true;
}

static void next_host(app_t *app) {
    if (app->nhosts < 2) return;
    app->host_i = (app->host_i + 1) % app->nhosts;
    connect_host(app);
}

static void prev_host(app_t *app) {
    if (app->nhosts < 2) return;
    app->host_i = (app->host_i + app->nhosts - 1) % app->nhosts;
    connect_host(app);
}

static void zoom(app_t *app, int dir) {
    int m = (int)app->mode + dir;
    if (m < 0) m = 0;
    if (m > 4) m = 4;
    app->mode = (mode_t_)m;
    if (app->mode == M_LIVE) app->offset = 0;
    app->z_dirty = true;
}

static void scroll(app_t *app, int dir) {
    if (app->mode == M_LIVE) {
        if (dir > 0) {
            app->mode = M_H1;
            app->offset = 0;
            app->z_dirty = true;
        }
        return;
    }
    int64_t span = mode_span[app->mode];
    /* no further back than the longest retention (the 15m tier: 10 years
     * by default): beyond it there is never data */
    const tiers_t *t = &app->cfg->tiers;
    int64_t oldest = t->m15.retention;
    if (t->m1.retention > oldest) oldest = t->m1.retention;
    if (t->raw.retention > oldest) oldest = t->raw.retention;
    if (oldest < 0) oldest = 0;
    int64_t step = div_floor(span, 2) * dir, o;
    if (__builtin_add_overflow(app->offset, step, &o)) o = step > 0 ? INT64_MAX : INT64_MIN;
    app->offset = o < 0 ? 0 : o > oldest ? oldest : o;
    app->z_dirty = true;
}

/* Scrolling by keys, wheel, swipe or a "more" count. The fleet view
 * scrolls by card rows. The host view: the process list when its box is on
 * screen (unless `page`), else the page when it is taller than the window;
 * at either end of the list, the page goes on. True when something moved. */
bool app_nav(app_t *app, nav_t n, bool page) {
    if (app->show_jobs) return false;
    if (app->show_fleet) return app->fleet ? fleet_nav(app->fleet, n) : false;
    if (!page && app->pv.want_procs && app->procs_on_screen && n != NAV_HOME && n != NAV_END) {
        size_t before = app->pv.scroll;
        long pstep = n == NAV_UP || n == NAV_DOWN ? 1 : (long)(app->pv.visible > 2 ? app->pv.visible : 2) - 1;
        pv_scroll_by(&app->pv, n == NAV_UP || n == NAV_PAGE_UP ? -pstep : pstep);
        if (app->pv.scroll != before || app->vmax == 0) return true;
    }
    if (app->vmax == 0) return false;
    size_t step = n == NAV_UP || n == NAV_DOWN           ? 1
                  : n == NAV_PAGE_UP || n == NAV_PAGE_DOWN ? (app->vpage > 2 ? app->vpage : 2) - 1
                                                           : app->vmax;
    size_t old = app->vscroll;
    if (n == NAV_UP || n == NAV_PAGE_UP || n == NAV_HOME) app->vscroll = app->vscroll > step ? app->vscroll - step : 0;
    else app->vscroll = app->vscroll + step < app->vmax ? app->vscroll + step : app->vmax;
    return app->vscroll != old;
}

/* Drag scrolling: the fleet by whole card rows, the page or the process
 * list (when the drag started on it) by lines. */
static bool drag_by(app_t *app, long d) {
    if (app->show_fleet) {
        if (!app->fleet) return false;
        app->press.acc += d;
        long rh = (long)fleet_row_h(app->fleet);
        if (rh < 1) rh = 1;
        bool moved = false;
        for (; app->press.acc >= rh; app->press.acc -= rh) moved = app_nav(app, NAV_DOWN, false) || moved;
        for (; app->press.acc <= -rh; app->press.acc += rh) moved = app_nav(app, NAV_UP, false) || moved;
        return moved;
    }
    bool on_procs = app->press.target.kind == ACT_PROCS;
    bool moved = false;
    for (long i = 0; i < (d < 0 ? -d : d); i++) moved = app_nav(app, d > 0 ? NAV_DOWN : NAV_UP, !on_procs) || moved;
    return moved;
}

/* Wheel (and phone swipes, which arrive as wheel events): over the process
 * list it scrolls the list, elsewhere the page or the fleet. A left click
 * acts on release where it was pressed; a press that moves is a drag,
 * which scrolls like a swipe (finger up = down). */
bool app_on_mouse(app_t *app, mouse_t m) {
    switch (m.ev) {
    case MEV_WHEEL_UP:
    case MEV_WHEEL_DOWN: {
        bool up = m.ev == MEV_WHEEL_UP;
        if (app->show_fleet) return app_nav(app, up ? NAV_UP : NAV_DOWN, false);
        bool on_procs = hits_at(&app->hits, m.x, m.y).kind == ACT_PROCS;
        bool moved = false;
        for (int i = 0; i < WHEEL_LINES; i++)
            if (app_nav(app, up ? NAV_UP : NAV_DOWN, !on_procs)) moved = true;
        return moved;
    }
    case MEV_PRESS:
        if (m.button != 0) return false;
        app->press.on = true;
        app->press.x = m.x;
        app->press.y = m.y;
        app->press.last_y = m.y;
        app->press.moved = false;
        app->press.acc = 0;
        app->press.target = hits_at(&app->hits, m.x, m.y);
        return false;
    case MEV_DRAG: {
        if (!app->press.on) return false;
        if (m.button != 0 || m.y == app->press.last_y) return false;
        long d = (long)app->press.last_y - (long)m.y;
        app->press.last_y = m.y;
        app->press.moved = true;
        return drag_by(app, d);
    }
    case MEV_RELEASE: {
        if (!app->press.on) return false;
        app->press.on = false;
        if (app->press.moved) return false;
        /* a click: pressed and released on the same target */
        act_t t = app->press.target;
        if (t.kind == ACT_NONE) return false;
        act_t r = hits_at(&app->hits, m.x, m.y);
        if (r.kind == ACT_NONE || !act_eq(t, r)) return false;
        return app_act(app, t);
    }
    default: return false;
    }
}

/* A click on a target: the key it stands for, the host, or scrolling. */
bool app_act(app_t *app, act_t a) {
    switch (a.kind) {
    case ACT_KEY: {
        uint8_t k = (uint8_t)a.v;
        return app_on_keys(app, &k, 1);
    }
    case ACT_HOST:
        if (a.v >= app->nhosts) return false;
        /* as its number key does in the fleet view */
        if (app->show_fleet) toggle_fleet(app);
        if (a.v != app->host_i) {
            app->host_i = a.v;
            connect_host(app);
        }
        return true;
    case ACT_NAV: return app_nav(app, (nav_t)a.v, true);
    default: return false;
    }
}

static bool params_is(const keyev_t *k, const char *s) {
    size_t n = strlen(s);
    return k->nparams == n && !memcmp(k->params, s, n);
}

/* Arrows, shift-tab, page keys and Home/End; every other complete sequence
 * (F1, F2, modified arrows, ...) is ignored rather than read as its bytes. */
static bool on_sequence(app_t *app, const keyev_t *k) {
    uint8_t a = k->final;
    if (k->kind == KEY_SS3 || k->nparams == 0) {
        switch (a) {
        case 'D': scroll(app, 1); return true;
        case 'C': scroll(app, -1); return true;
        case 'Z':
            if (k->kind != KEY_CSI) return false;
            prev_host(app);
            return true;
        case 'A': return app_nav(app, NAV_UP, false);
        case 'B': return app_nav(app, NAV_DOWN, false);
        case 'H': return app_nav(app, NAV_HOME, true);
        case 'F': return app_nav(app, NAV_END, true);
        default: return false;
        }
    }
    /* shift+arrows and shift+PgUp/PgDn: the page, never the process list */
    if (params_is(k, "1;2") && (a == 'A' || a == 'B')) return app_nav(app, a == 'A' ? NAV_UP : NAV_DOWN, true);
    if (a != '~') return false;
    if (params_is(k, "5")) return app_nav(app, NAV_PAGE_UP, false);
    if (params_is(k, "6")) return app_nav(app, NAV_PAGE_DOWN, false);
    if (params_is(k, "5;2")) return app_nav(app, NAV_PAGE_UP, true);
    if (params_is(k, "6;2")) return app_nav(app, NAV_PAGE_DOWN, true);
    if (params_is(k, "1") || params_is(k, "7")) return app_nav(app, NAV_HOME, true);
    if (params_is(k, "4") || params_is(k, "8")) return app_nav(app, NAV_END, true);
    return false;
}

/* Returns true when the screen needs a redraw. */
bool app_on_keys(app_t *app, const uint8_t *keys_in, size_t n_in) {
    /* a sequence cut by the previous read comes first */
    uint8_t jb[KEY_PEND_MAX + READ_MAX];
    const uint8_t *keys = keys_in;
    size_t n = n_in;
    /* a lone ESC held from a read long ago was typed: drop it, so the next
     * key is not read as alt+key */
    uint64_t now = mono_ns();
    if (app->key_pend_len == 1 && now > app->key_pend_ns && now - app->key_pend_ns > ESC_JOIN_NS) app->key_pend_len = 0;
    if (app->key_pend_len > 0) {
        size_t m = n_in < sizeof jb - app->key_pend_len ? n_in : sizeof jb - app->key_pend_len;
        memcpy(jb, app->key_pend, app->key_pend_len);
        memcpy(jb + app->key_pend_len, keys_in, m);
        keys = jb;
        n = app->key_pend_len + m;
        app->key_pend_len = 0;
    }
    bool changed = false;
    size_t i = 0;
    while (i < n) {
        /* a read that ends in ESC may have cut a sequence (a burst of wheel
         * reports): keep the ESC for the next read, which joins it if it
         * comes at once (a typed ESC does nothing either way) */
        if (keys[i] == 0x1b && i + 1 == n) {
            app->key_pend[0] = 0x1b;
            app->key_pend_len = 1;
            app->key_pend_ns = mono_ns();
            break;
        }
        keyev_t pk = parse_key(keys + i, n - i);
        if (pk.kind == KEY_MOUSE) {
            i += pk.len;
            if (app_on_mouse(app, pk.m)) changed = true;
            continue;
        }
        if (pk.kind == KEY_INCOMPLETE) {
            /* wait for the rest (terminals write a sequence at once, so this
             * is a read boundary, not a typed ESC) */
            if (pk.len <= KEY_PEND_MAX) {
                memcpy(app->key_pend, keys + i, pk.len);
                app->key_pend_len = pk.len;
            }
            break;
        }
        if (pk.kind == KEY_IGNORED) {
            i += pk.len;
            continue;
        }
        if (pk.kind == KEY_CSI || pk.kind == KEY_SS3) {
            i += pk.len;
            if (on_sequence(app, &pk)) changed = true;
            continue;
        }
        uint8_t k = pk.byte;
        i += pk.len;
        /* process box sort keys (only those the host offers, only while shown) */
        if (app->pv.want_procs && !app->show_jobs && !app->show_fleet && pv_on_key(&app->pv, k, &app->info)) {
            changed = true;
            continue;
        }
        switch (k) {
        case 'q':
        case 'Q':
        case 3: quit_flag = 1; break;
        case '\t': next_host(app); break;
        case '+':
        case '=':
        case 'z': zoom(app, -1); break;
        case '-':
        case '_':
        case 'Z': zoom(app, 1); break;
        case 'h': scroll(app, 1); break;
        case 'l': scroll(app, -1); break;
        case 'L':
        case 'g':
            app->mode = M_LIVE;
            app->offset = 0;
            break;
        case 'j':
        case 'J':
            app->show_jobs = !app->show_jobs;
            app->jobs.last_req_ns = 0;
            break;
        case 'r':
            app->backoff_ms = 0;
            app->reconnect_at_ns = 0;
            connect_host(app);
            break;
        case 'b':
        case 'B':
            app->style = app->style == STYLE_CLASSIC ? STYLE_BTOP : STYLE_CLASSIC;
            app->layout.valid = false;
            if (app->mode != M_LIVE) app->z_dirty = true;
            break;
        case 's':
        case 'S': app->net_sync = !app->net_sync; break;
        case 'o':
        case 'O':
            if (app->style != STYLE_BTOP || !app_panels_avail(app)) continue;
            app->panels_flip = !app->panels_flip;
            app->pv.scroll = 0;
            break;
        case 'f':
        case 'F': toggle_fleet(app); break;
        case 'p':
        case 'P':
            g_privacy = (uint8_t)((g_privacy + 1) % 3);
            app->layout.valid = false;
            break;
        default:
            if (k >= '1' && k <= '9') {
                size_t idx = (size_t)(k - '1');
                /* in the fleet view a number opens that host */
                if (app->show_fleet && idx < app->nhosts) toggle_fleet(app);
                if (idx < app->nhosts && idx != app->host_i) {
                    app->host_i = idx;
                    connect_host(app);
                }
                break;
            }
            continue;
        }
        changed = true;
    }
    return changed;
}

/* ------------------------------------------------------------ signals */

static void wake(void) {
    if (wake_fd != VSOCK_INVALID) {
        ssize_t r = sock_write(wake_fd, "x", 1);
        (void)r;
    }
}

/* Leave the TUI's terminal modes (mouse reporting first) from a signal or
 * crash path; nothing when the TUI is not running. */
void tui_emergency_restore(void) {
    term_t *t = active_term;
    if (t) term_leave(t);
}

#ifdef _WIN32

static BOOL WINAPI on_ctrl_handler(DWORD kind) {
    (void)kind;
    quit_flag = 1;
    wake();
    return TRUE;
}

static void install_signals(void) { SetConsoleCtrlHandler(on_ctrl_handler, TRUE); }

#else

static void on_signal(int sig) {
    int e = errno;
    if (sig != SIGWINCH) quit_flag = 1; /* TERM, INT, HUP, QUIT */
    wake();
    errno = e;
}

static void retake(void) {
    term_t *t = active_term;
    if (t && !t->active) term_enter_tty(t, isatty(t->fd_out));
    redraw_all = 1;
    wake();
}

/* ^Z: give the terminal back (mouse reporting off, main screen, the saved
 * mode), stop as the default action would, and take it again on fg. When
 * the stop is discarded (an orphaned process group) the terminal is taken
 * back at once. */
static void on_tstp(int sig) {
    (void)sig;
    int e = errno;
    term_t *t = active_term;
    if (t) term_leave(t);
    struct sigaction act;
    memset(&act, 0, sizeof act);
    act.sa_handler = SIG_DFL;
    sigaction(SIGTSTP, &act, NULL);
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGTSTP);
    sigprocmask(SIG_UNBLOCK, &set, NULL);
    raise(SIGTSTP); /* stops here until fg */
    act.sa_handler = on_tstp;
    sigaction(SIGTSTP, &act, NULL);
    retake();
    errno = e;
}

/* fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
 * terminal again if it was given back. */
static void on_cont(int sig) {
    (void)sig;
    int e = errno;
    retake();
    errno = e;
}

/* A crash: restore the terminal, then die of the same signal. */
static void on_crash(int sig) {
    tui_emergency_restore();
    struct sigaction dfl;
    memset(&dfl, 0, sizeof dfl);
    dfl.sa_handler = SIG_DFL;
    sigaction(sig, &dfl, NULL);
    raise(sig);
}

static void install_signals(void) {
    struct sigaction act;
    memset(&act, 0, sizeof act);
    act.sa_handler = on_signal;
    const int quits[] = {SIGWINCH, SIGTERM, SIGINT, SIGHUP, SIGQUIT};
    for (size_t i = 0; i < sizeof quits / sizeof *quits; i++) sigaction(quits[i], &act, NULL);
    act.sa_handler = on_tstp;
    sigaction(SIGTSTP, &act, NULL);
    act.sa_handler = on_cont;
    sigaction(SIGCONT, &act, NULL);
    act.sa_handler = on_crash;
    const int crashes[] = {SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT};
    for (size_t i = 0; i < sizeof crashes / sizeof *crashes; i++) sigaction(crashes[i], &act, NULL);
}

#endif

/* ------------------------------------------------------------ main loop */

static int poll_ms(uint64_t until, uint64_t now) {
    if (until <= now) return 0;
    uint64_t ms = (until - now) / 1000000ull + 1;
    return ms > 1000000 ? 1000000 : (int)ms;
}

static void run(app_t *app) {
    sock_init();
    term_enter(&app->t);
    app->tty = true;
    active_term = &app->t;
    if (sock_pair(app->wake) == 0) {
        wake_fd = app->wake[1];
        sock_set_nonblock(app->wake[1], true);
        sock_set_cloexec(app->wake[0]);
        sock_set_cloexec(app->wake[1]);
    }
#ifdef _WIN32
    vsock_t keys_pair[2] = {VSOCK_INVALID, VSOCK_INVALID};
    if (sock_pair(keys_pair) == 0) {
        sock_set_cloexec(keys_pair[0]);
        sock_set_cloexec(keys_pair[1]);
        term_spawn_reader(keys_pair[1], app->wake[1]);
    }
    vsock_t keys_fd = keys_pair[0];
#else
    vsock_t keys_fd = 0;
#endif
    install_signals();
    connect_host(app);
    uint64_t next_local_ns = mono_ns() + 300000000ull;
    bool dirty = true;
    int64_t last_age_s = 0;
    while (!quit_flag) {
        size_t w, h;
        term_size(&app->t, &w, &h);
        if (w != app->scr.w || h != app->scr.h) {
            scr_resize(&app->scr, w, h);
            dirty = true;
            if (app->mode != M_LIVE) app->z_dirty = true;
        }
        if (app->mode != M_LIVE && (app->z_dirty || mono_ns() - app->z_last_ns > 30000000000ull))
            refresh_zoom(app, graph_width(app));
        if (!app->have_data && app->has_conn && !app->slow_painted && mono_ns() > app->connect_ns &&
            mono_ns() - app->connect_ns > 10000000000ull) {
            app->slow_painted = true;
            dirty = true;
        }
        if ((app->cached_at != 0 || app->jobs.cached_at != 0 || app->show_fleet) && now_s() != last_age_s) {
            last_age_s = now_s();
            dirty = true;
        }
        if (redraw_all) {
            /* back from ^Z: the terminal was in another state meanwhile */
            redraw_all = 0;
            app->scr.full = true;
            dirty = true;
        }
        if (dirty) {
            app_draw(app);
            app->bytes_out += scr_flush(&app->scr, app->t.fd_out);
            app->frames++;
            dirty = false;
        }
        /* ask for what the frame just drawn shows (the drawing decides
         * which boxes are on screen) before waiting: right after connecting
         * the daemon's cached process scan and sensors then arrive at once
         * instead of after the next live sample, up to a second later */
        if (app->show_jobs && app->has_conn) jobs_maybe_request(&app->jobs, &app->conn);
        if (!app->show_jobs && !app->show_fleet && app->has_conn)
            pv_maybe_request(&app->pv, &app->conn, &app->info, app->interval_s);
        vpollfd_t pfds[3 + FLEET_MAX_HOSTS];
        size_t np = 0;
        pfds[np++] = (vpollfd_t){keys_fd, POLLIN, 0};
        pfds[np++] = (vpollfd_t){app->wake[0], POLLIN, 0};
        pfds[np++] = (vpollfd_t){app->has_conn ? app->conn.fd : VSOCK_INVALID, POLLIN, 0};
        if (app->fleet) np += fleet_fds(app->fleet, pfds + 3, FLEET_MAX_HOSTS);
        int timeout = 1000;
        if (app->fleet) {
            int ft = fleet_timeout_ms(app->fleet);
            if (ft < timeout) timeout = ft;
        }
        if (app->local) timeout = poll_ms(next_local_ns, mono_ns());
        if (app->reconnect_at_ns != 0) {
            int until = poll_ms(app->reconnect_at_ns, mono_ns());
            if (until < timeout) timeout = until;
        }
        sock_poll(pfds, np, timeout);
        /* the terminal went away: leave instead of spinning */
        if ((pfds[0].revents & (POLLHUP | POLLERR | POLLNVAL)) && !(pfds[0].revents & POLLIN)) break;
        if (pfds[0].revents & POLLIN) {
            uint8_t kb[READ_MAX];
            ssize_t n = sock_read(keys_fd, kb, sizeof kb);
            if (n < 0 && sock_wouldblock()) continue; /* ^Z and back, a resize */
            if (n <= 0) break;
            if (app_on_keys(app, kb, (size_t)n)) dirty = true;
        }
        if (pfds[1].revents & POLLIN) {
            char wb[64];
            ssize_t r = sock_read(app->wake[0], wb, sizeof wb);
            (void)r;
            dirty = true;
        }
        if (app->fleet) {
            if (fleet_handle(app->fleet, pfds + 3, np - 3) && app->show_fleet) dirty = true;
            if (fleet_tick(app->fleet) && app->show_fleet) dirty = true;
        }
        if (app->has_conn && app->conn.broken) {
            conn_lost(app, "closed");
            dirty = true;
        }
        if (app->has_conn && (pfds[2].revents & (POLLIN | POLLHUP))) {
            int r = conn_fill(&app->conn, 0);
            if (r == 0) conn_lost(app, "closed");
            else if (r == 1) {
                app->last_frame_ns = mono_ns();
                drain_frames(app);
            } else if (r == -1 && (pfds[2].revents & POLLHUP)) {
                /* Zig treats a failed read as "interrupted" and retries;
                 * a hung-up socket then never closes: count it as closed */
                conn_lost(app, "closed");
            }
            dirty = true;
        }
        if (app->has_conn) {
            uint64_t quiet = 3ull * app->interval_s * 1000000000ull;
            if (quiet < 10000000000ull) quiet = 10000000000ull;
            uint64_t now = mono_ns();
            if (now > app->last_frame_ns && now - app->last_frame_ns > quiet) {
                conn_lost(app, "went silent");
                dirty = true;
            }
        }
        if (app->reconnect_at_ns != 0 && mono_ns() >= app->reconnect_at_ns) {
            app->reconnect_at_ns = 0;
            connect_host(app);
            dirty = true;
        }
        if (app->local && mono_ns() >= next_local_ns) {
            local_sample(app);
            next_local_ns = mono_ns() + (uint64_t)app->interval_s * 1000000000ull;
            dirty = true;
        }
    }
    active_term = NULL;
    term_leave(&app->t);
    wake_fd = VSOCK_INVALID;
#ifdef _WIN32
    if (keys_fd != VSOCK_INVALID) sock_close(keys_fd);
#endif
}

/* ------------------------------------------------------------ dump */

/* `WxH` for --dump: at most 900x1000 (Zig's row buffer); 0x0 is an empty frame. */
bool tui_parse_dump_size(const char *spec, size_t *w, size_t *h) {
    const char *x = strchr(spec, 'x');
    if (!x) return false;
    long long a = zparse_uint(spec, (size_t)(x - spec), 900), b = zparse_uint(x + 1, strlen(x + 1), 1000);
    if (a < 0 || b < 0) return false;
    *w = (size_t)a;
    *h = (size_t)b;
    return true;
}

static int dump(app_t *app, const char *spec, bool ansi, const char *keys, size_t scroll_n) {
    size_t w, h;
    if (!tui_parse_dump_size(spec, &w, &h)) goto bad;
    scr_resize(&app->scr, w, h);
    if (!app->show_fleet) connect_host(app);
    if (app->show_fleet && app->fleet) fleet_gather(app->fleet, 3000);
    uint64_t until = mono_ns() + 2500000000ull;
    while (!app->show_fleet && mono_ns() < until) {
        if (app->local) {
            local_sample(app);
            sleep_ms((uint64_t)app->interval_s * 1000);
        } else if (app->has_conn) {
            if (app->show_jobs) jobs_maybe_request(&app->jobs, &app->conn);
            conn_fill(&app->conn, 200);
            drain_frames(app);
        } else {
            sleep_ms(50); /* Zig spins here */
        }
    }
    if (app->mode != M_LIVE) {
        refresh_zoom(app, graph_width(app));
        if (app->has_conn) {
            uint64_t t_end = mono_ns() + 3000000000ull;
            while (app->z.n == 0 && mono_ns() < t_end) {
                conn_fill(&app->conn, 200);
                drain_frames(app);
            }
        }
    }
    app_draw(app);
    /* --scroll N: card rows (fleet) or page rows (host view) scrolled */
    if (scroll_n > 0) {
        if (app->show_fleet) {
            if (app->fleet) fleet_set_scroll(app->fleet, scroll_n);
        } else app->vscroll = scroll_n;
        app_draw(app);
    }
    /* --keys: keys pressed before the screenshot (o, sort keys, arrows,
     * mouse reports such as "\e[<65;10;5M" for a wheel step down) */
    if (keys) {
        const uint8_t *ks = (const uint8_t *)keys;
        size_t kn = strlen(keys);
        for (size_t i = 0; i < kn;) {
            size_t n = parse_key(ks + i, kn - i).len;
            app_on_keys(app, ks + i, n);
            app_draw(app);
            i += n;
        }
    }
    /* the process and sensors boxes ask once they are on screen */
    if (!app->show_fleet && !app->show_jobs && (app->pv.want_procs || app->pv.want_sensors)) {
        pview_t *pv = &app->pv;
        if (app->local) {
            local_panels(app);
            if (pv->want_procs) {
                sleep_ms(1000); /* a second scan: rates */
                local_panels(app);
            }
        } else if (app->has_conn) {
            pv_maybe_request(pv, &app->conn, &app->info, app->interval_s);
            uint64_t t_end = mono_ns() + 4000000000ULL;
            while (mono_ns() < t_end &&
                   ((pv->want_procs && pv_supports_procs(&app->info) && (!pv->have_procs || pv->hdr.window == 0)) ||
                    (pv->want_sensors && pv_supports_sensors(&app->info) && !pv->have_sensors))) {
                int r = conn_fill(&app->conn, 200);
                if (r == 0) break; /* closed; a timeout keeps waiting */
                drain_frames(app);
                pv_maybe_request(pv, &app->conn, &app->info, app->interval_s); /* rates: a second answer */
            }
        }
        app_draw(app);
    }
    buf_t line = {0};
    for (size_t y = 0; y < h; y++) {
        buf_clear(&line);
        bool have = false;
        uint64_t cur = 0;
        for (size_t xx = 0; xx < w; xx++) {
            cell_t c = app->scr.back[y * w + xx];
            if (ansi && (!have || cur != st_bits(c.st))) {
                buf_reserve(&line, 64);
                scr_sgr((char *)line.p, &line.len, c.st);
                cur = st_bits(c.st);
                have = true;
            }
            buf_reserve(&line, 4);
            line.len += utf8_put((char *)line.p + line.len, c.ch);
        }
        if (ansi) buf_cstr(&line, "\x1b[0m");
        else
            while (line.len > 0 && line.p[line.len - 1] == ' ') line.len--;
        out_write(line.p, line.len);
        out_str("\n");
    }
    out_str("----\n");
    out_flush();
    buf_free(&line);
    return 0;
bad:
    eprint("vitals: bad --dump size '%s' (want WxH)\n", spec);
    return 2;
}

/* ------------------------------------------------------------ entry */

/* A hosts entry for this machine (one of its IPv4 addresses or localhost). */
static bool is_local_addr(const char *addr) {
    char host[256];
    const char *colon = strrchr(addr, ':');
    size_t hl = colon ? (size_t)(colon - addr) : strlen(addr);
    if (hl >= sizeof host) return false;
    memcpy(host, addr, hl);
    host[hl] = 0;
    if (!strcmp(host, "localhost") || starts_with(host, "127.")) return true;
#ifdef _WIN32
    ULONG sz = 0;
    if (GetIpAddrTable(NULL, &sz, FALSE) != ERROR_INSUFFICIENT_BUFFER || sz == 0) return false;
    MIB_IPADDRTABLE *tbl = (MIB_IPADDRTABLE *)xmalloc(sz);
    bool found = false;
    if (GetIpAddrTable(tbl, &sz, FALSE) == NO_ERROR) {
        for (DWORD i = 0; i < tbl->dwNumEntries && !found; i++) {
            struct in_addr a;
            a.s_addr = tbl->table[i].dwAddr;
            char t[INET_ADDRSTRLEN];
            if (inet_ntop(AF_INET, &a, t, sizeof t) && !strcmp(t, host)) found = true;
        }
    }
    free(tbl);
    return found;
#else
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
#endif
}

int tui_main(config_t *cfg, const char *host_arg, const tui_opts_t *opts) {
    sock_init();
    color_mode = opts->dump_ansi ? CM_TRUECOLOR : detect_color_mode();
    app_t *app = xmalloc(sizeof *app);
    app_init(app, cfg);
    app->style = cfg->style && !strcmp(cfg->style, "classic") ? STYLE_CLASSIC : STYLE_BTOP;
    app->t.mouse = cfg->mouse && !opts->no_mouse;
    app->mem_split = cfg->mem_graphs && !strcmp(cfg->mem_graphs, "split");
    app->cache_ttl = cfg->cache_ttl;
    btheme_load(cfg->btop_theme ? cfg->btop_theme : "");
    app->net_sync = btheme_opts.net_sync;
    if (opts->style) app->style = !strcmp(opts->style, "classic") ? STYLE_CLASSIC : STYLE_BTOP;
    app_add_host(app, "local", cfg->socket);
    const char *self_name = NULL;
    for (size_t i = 0; i < cfg->nhosts; i++) {
        if (is_local_addr(cfg->hosts[i].addr)) {
            self_name = cfg->hosts[i].name;
            continue;
        }
        app_add_host(app, cfg->hosts[i].name, cfg->hosts[i].addr);
    }
    if (host_arg) {
        bool found = self_name && !strcmp(self_name, host_arg);
        for (size_t i = 0; i < app->nhosts; i++)
            if (!strcmp(app->hosts[i].name, host_arg)) {
                app->host_i = i;
                found = true;
            }
        if (!found) {
            app_add_host(app, host_arg, host_arg);
            app->host_i = app->nhosts - 1;
        }
    }
    g_privacy = (uint8_t)(opts->privacy < 0 ? 0 : opts->privacy > 2 ? 2 : opts->privacy);
    if (opts->fleet) toggle_fleet(app);
    int rc = 0;
    if (opts->dump) {
        if (opts->zoom > 0) app->mode = (mode_t_)(opts->zoom > 4 ? 4 : opts->zoom); /* main rejects > 4 */
        if (opts->jobs) app->show_jobs = true;
        rc = dump(app, opts->dump, opts->dump_ansi, opts->keys, opts->scroll);
    } else {
        if (opts->jobs) app->show_jobs = true;
        uint64_t t0 = mono_ns();
        run(app);
        if (getenv("VITALS_STATS")) {
            double wall_s = (double)(mono_ns() - t0) / 1e9;
#ifdef _WIN32
            FILETIME ct, et, kt, ut;
            int64_t cpu_us = 0;
            if (GetProcessTimes(GetCurrentProcess(), &ct, &et, &kt, &ut)) {
                uint64_t k = ((uint64_t)kt.dwHighDateTime << 32) | kt.dwLowDateTime;
                uint64_t u = ((uint64_t)ut.dwHighDateTime << 32) | ut.dwLowDateTime;
                cpu_us = (int64_t)((k + u) / 10);
            }
            PROCESS_MEMORY_COUNTERS pmc;
            long rss_kib = 0;
            if (GetProcessMemoryInfo(GetCurrentProcess(), &pmc, sizeof pmc))
                rss_kib = (long)(pmc.PeakWorkingSetSize / 1024);
#else
            struct rusage ru;
            getrusage(RUSAGE_SELF, &ru);
            int64_t cpu_us = (int64_t)(ru.ru_utime.tv_sec + ru.ru_stime.tv_sec) * 1000000 + ru.ru_utime.tv_usec +
                             ru.ru_stime.tv_usec;
            long rss_kib = IS_MACOS ? ru.ru_maxrss / 1024 : ru.ru_maxrss;
#endif
            eprint("tui: %ss wall, %lld ms CPU (%s%% of a core), max RSS %ld KiB, %llu frames, %llu bytes out\n",
                   zd(wall_s, 1), (long long)(cpu_us / 1000), zd((double)cpu_us / 1e4 / wall_s, 3), rss_kib,
                   (unsigned long long)app->frames, (unsigned long long)app->bytes_out);
        }
    }
    app_free(app);
    free(app);
    return rc;
}

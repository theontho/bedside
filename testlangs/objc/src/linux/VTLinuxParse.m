// Parsers for /proc and /sys text (port of parse.zig via the C port).
#import "VTLinuxParse.h"

#include <ctype.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

BOOL vt_text_eq(VTText t, const char *s) {
    size_t n = strlen(s);
    return t.n == n && (n == 0 || memcmp(t.p, s, n) == 0);
}

BOOL vt_text_starts(VTText t, const char *prefix) {
    size_t n = strlen(prefix);
    return t.n >= n && (n == 0 || memcmp(t.p, prefix, n) == 0);
}

BOOL vt_parse_u64(const char *s, size_t n, uint64_t *out) {
    size_t i = 0;
    if (n > 0 && s[0] == '+') i = 1;
    if (i == n) return NO;
    uint64_t v = 0;
    for (; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return NO;
        uint64_t d = (uint64_t)(s[i] - '0');
        if (v > (UINT64_MAX - d) / 10) return NO;
        v = v * 10 + d;
    }
    *out = v;
    return YES;
}

static BOOL in_set(char c, const char *set) { return c != 0 && strchr(set, c) != NULL; }

static VTText trim(const char *s, size_t n, const char *set) {
    while (n > 0 && in_set(s[0], set)) s++, n--;
    while (n > 0 && in_set(s[n - 1], set)) n--;
    return vt_text(s, n);
}

BOOL vt_parse_i64(const char *s, size_t n, int64_t *out) {
    VTText t = trim(s, n, " \n\t");
    BOOL neg = NO;
    size_t i = 0;
    if (t.n > 0 && (t.p[0] == '-' || t.p[0] == '+')) {
        neg = t.p[0] == '-';
        i = 1;
    }
    if (i == 1 && t.n > 1 && t.p[1] == '+') return NO;
    uint64_t u;
    if (!vt_parse_u64(t.p + i, t.n - i, &u)) return NO;
    if (neg) {
        if (u > (uint64_t)INT64_MAX + 1) return NO;
        *out = u == (uint64_t)INT64_MAX + 1 ? INT64_MIN : -(int64_t)u;
    } else {
        if (u > (uint64_t)INT64_MAX) return NO;
        *out = (int64_t)u;
    }
    return YES;
}

BOOL vt_parse_f64(const char *s, size_t n, double *out) {
    char tmp[64];
    if (n == 0 || n >= sizeof tmp) return NO;
    memcpy(tmp, s, n);
    tmp[n] = 0;
    if (strlen(tmp) != n || isspace((unsigned char)tmp[0])) return NO;
    char *e;
    double v = strtod(tmp, &e);
    if (*e) return NO;
    *out = v;
    return YES;
}

double vt_sig(double v, int digits) {
    if (!(v > 0)) return 0;
    double mag = floor(log10(v)) + 1;
    double p = pow(10, mag - digits);
    if (p <= 1) return round(v);
    return round(v / p) * p;
}

BOOL vt_lines_next(VTLines *l, VTText *line) {
    if (l->done) return NO;
    const char *nl = memchr(l->p, '\n', (size_t)(l->end - l->p));
    line->p = l->p;
    if (!nl) {
        line->n = (size_t)(l->end - l->p);
        l->done = YES;
        return YES;
    }
    line->n = (size_t)(nl - l->p);
    l->p = nl + 1;
    return YES;
}

BOOL vt_fields_next(VTFields *f, VTText *tok) {
    while (f->p < f->end && (*f->p == ' ' || *f->p == '\t')) f->p++;
    if (f->p >= f->end) return NO;
    const char *s = f->p;
    while (f->p < f->end && *f->p != ' ' && *f->p != '\t') f->p++;
    tok->p = s;
    tok->n = (size_t)(f->p - s);
    return YES;
}

static BOOL tok_u64(VTFields *f, uint64_t *v) {
    VTText t;
    return vt_fields_next(f, &t) && vt_parse_u64(t.p, t.n, v);
}

static uint64_t u64_or0(const char *p, size_t n) {
    uint64_t v;
    return vt_parse_u64(p, n, &v) ? v : 0;
}

static uint64_t sat_addu(uint64_t a, uint64_t b) { return a + b < a ? UINT64_MAX : a + b; }

// ------------------------------------------------------------ /proc/stat

void vt_parse_stat(const char *text, size_t n, VTCpuTicks *cores, size_t cap, VTProcStat *st) {
    memset(st, 0, sizeof *st);
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        if (vt_text_starts(line, "cpu")) {
            VTFields f = vt_fields(line.p, line.n);
            VTText name;
            if (!vt_fields_next(&f, &name)) continue;
            VTCpuTicks ticks;
            for (int k = 0; k < 8; k++) {
                VTText t;
                ticks[k] = vt_fields_next(&f, &t) ? u64_or0(t.p, t.n) : 0;
            }
            if (name.n == 3) memcpy(st->total, ticks, sizeof ticks);
            else if (cores && st->ncores < cap) memcpy(cores[st->ncores++], ticks, sizeof ticks);
        } else if (vt_text_starts(line, "procs_running ")) {
            st->procsRunning = u64_or0(line.p + 14, line.n - 14);
        } else if (vt_text_starts(line, "procs_blocked ")) {
            st->procsBlocked = u64_or0(line.p + 14, line.n - 14);
        } else if (vt_text_starts(line, "processes ")) {
            st->forks = u64_or0(line.p + 10, line.n - 10);
        }
    }
}

BOOL vt_cpu_split(const uint64_t *prev, const uint64_t *cur, VTCpuSplit *out) {
    double d[8], total = 0;
    for (int i = 0; i < 8; i++) {
        d[i] = cur[i] >= prev[i] ? (double)(cur[i] - prev[i]) : 0;
        total += d[i];
    }
    if (total <= 0) return NO;
    double k = 100 / total;
    out->busy = (total - d[3] - d[4]) * k;
    out->usr = d[0] * k;
    out->sys = (d[2] + d[5] + d[6]) * k;
    out->iow = d[4] * k;
    out->nice = d[1] * k;
    out->steal = d[7] * k;
    return YES;
}

// ------------------------------------------------------------ memory

void vt_parse_meminfo(const char *text, size_t n, VTMemInfo *m) {
    memset(m, 0, sizeof *m);
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        const char *colon = memchr(line.p, ':', line.n);
        if (!colon) continue;
        VTText key = vt_text(line.p, (size_t)(colon - line.p));
        VTFields f = vt_fields(colon + 1, (size_t)(line.p + line.n - colon - 1));
        uint64_t v;
        if (!tok_u64(&f, &v)) continue;
        if (vt_text_eq(key, "MemTotal")) m->total = v;
        else if (vt_text_eq(key, "MemFree")) m->free = v;
        else if (vt_text_eq(key, "MemAvailable")) m->available = v;
        else if (vt_text_eq(key, "Buffers")) m->buffers = v;
        else if (vt_text_eq(key, "Cached")) m->cached = v;
        else if (vt_text_eq(key, "SReclaimable")) m->sreclaimable = v;
        else if (vt_text_eq(key, "SwapTotal")) m->swapTotal = v;
        else if (vt_text_eq(key, "SwapFree")) m->swapFree = v;
        else if (vt_text_eq(key, "SUnreclaim")) m->sunreclaim = v;
        else if (vt_text_eq(key, "KernelStack")) m->kernelStack = v;
        else if (vt_text_eq(key, "PageTables")) m->pageTables = v;
        else if (vt_text_eq(key, "Percpu")) m->percpu = v;
    }
}

uint64_t vt_meminfo_wired(const VTMemInfo *m) {
    // saturating: the inputs come from a text file
    uint64_t s = sat_addu(sat_addu(m->sunreclaim, m->kernelStack), sat_addu(m->pageTables, m->percpu));
    return s;
}

void vt_parse_vmstat(const char *text, size_t n, VTVmStat *v) {
    memset(v, 0, sizeof *v);
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        VTFields f = vt_fields(line.p, line.n);
        VTText k;
        uint64_t x;
        if (!vt_fields_next(&f, &k) || !tok_u64(&f, &x)) continue;
        if (vt_text_eq(k, "pswpin")) v->pswpin = x;
        else if (vt_text_eq(k, "pswpout")) v->pswpout = x;
        else if (vt_text_eq(k, "pgmajfault")) v->pgmajfault = x;
    }
}

void vt_parse_pressure(const char *text, size_t n, VTPressure *p) {
    memset(p, 0, sizeof *p);
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        VTFields f = vt_fields(line.p, line.n);
        VTText kind, kv;
        if (!vt_fields_next(&f, &kind)) continue;
        BOOL hasTotal = NO, hasAvg = NO;
        uint64_t total = 0;
        double avg10 = 0;
        while (vt_fields_next(&f, &kv)) {
            if (vt_text_starts(kv, "total=")) hasTotal = vt_parse_u64(kv.p + 6, kv.n - 6, &total);
            if (vt_text_starts(kv, "avg10=")) hasAvg = vt_parse_f64(kv.p + 6, kv.n - 6, &avg10);
        }
        if (vt_text_eq(kind, "some")) {
            p->hasSome = hasTotal;
            p->someUs = hasTotal ? total : 0;
            p->hasAvg10 = hasAvg;
            p->someAvg10 = hasAvg ? avg10 : 0;
        } else if (vt_text_eq(kind, "full")) {
            p->hasFull = hasTotal;
            p->fullUs = hasTotal ? total : 0;
        }
    }
}

// ------------------------------------------------------------ diskstats / net

BOOL vt_diskstats_next(VTLines *it, VTDiskLine *d) {
    VTText line;
    while (vt_lines_next(it, &line)) {
        VTFields f = vt_fields(line.p, line.n);
        VTText cols[14];
        size_t n = 0;
        while (n < 14 && vt_fields_next(&f, &cols[n])) n++;
        if (n < 14) continue;
        d->name = cols[2];
        d->rdSectors = u64_or0(cols[5].p, cols[5].n);
        d->wrSectors = u64_or0(cols[9].p, cols[9].n);
        d->ioMs = u64_or0(cols[12].p, cols[12].n);
        return YES;
    }
    return NO;
}

BOOL vt_netdev_next(VTLines *it, VTNetLine *d) {
    VTText line;
    while (vt_lines_next(it, &line)) {
        const char *colon = memchr(line.p, ':', line.n);
        if (!colon) continue;
        VTText name = trim(line.p, (size_t)(colon - line.p), " ");
        VTFields f = vt_fields(colon + 1, (size_t)(line.p + line.n - colon - 1));
        uint64_t cols[9];
        size_t n = 0;
        VTText t;
        while (n < 9 && vt_fields_next(&f, &t)) cols[n++] = u64_or0(t.p, t.n);
        if (n < 9) continue;
        d->name = name;
        d->rx = cols[0];
        d->tx = cols[8];
        return YES;
    }
    return NO;
}

// ------------------------------------------------------------ misc

void vt_parse_arcstats(const char *text, size_t n, VTArc *a) {
    memset(a, 0, sizeof *a);
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        VTFields f = vt_fields(line.p, line.n);
        VTText k, ty;
        uint64_t v;
        if (!vt_fields_next(&f, &k) || !vt_fields_next(&f, &ty) || !tok_u64(&f, &v)) continue;
        if (vt_text_eq(k, "size")) a->size = v;
        else if (vt_text_eq(k, "hits")) a->hits = v;
        else if (vt_text_eq(k, "misses")) a->misses = v;
    }
}

BOOL vt_parse_mm_stat(const char *text, size_t n, uint64_t out[3]) {
    VTFields f = vt_fields(text, n);
    for (int i = 0; i < 3; i++)
        if (!tok_u64(&f, &out[i])) return NO;
    return YES;
}

BOOL vt_parse_load(const char *text, size_t n, double out[3]) {
    VTFields f = vt_fields(text, n);
    for (int i = 0; i < 3; i++) {
        VTText t;
        if (!vt_fields_next(&f, &t) || !vt_parse_f64(t.p, t.n, &out[i])) return NO;
    }
    return YES;
}

BOOL vt_parse_btime(const char *text, size_t n, int64_t *out) {
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line))
        if (vt_text_starts(line, "btime ")) return vt_parse_i64(line.p + 6, line.n - 6, out);
    return NO;
}

BOOL vt_parse_cpuinfo_mhz(const char *text, size_t n, double *out) {
    VTLines it = vt_lines(text, n);
    VTText line;
    double sum = 0;
    size_t cnt = 0;
    while (vt_lines_next(&it, &line)) {
        if (!vt_text_starts(line, "cpu MHz")) continue;
        const char *colon = memchr(line.p, ':', line.n);
        if (!colon) continue;
        VTText v = trim(colon + 1, (size_t)(line.p + line.n - colon - 1), " \t");
        double x;
        if (!vt_parse_f64(v.p, v.n, &x)) continue;
        sum += x;
        cnt++;
    }
    if (!cnt) return NO;
    *out = sum / (double)cnt;
    return YES;
}

BOOL vt_core_label(const char *label, size_t n, uint32_t *out) {
    VTText l = trim(label, n, " \n");
    if (!vt_text_starts(l, "Core ")) return NO;
    uint64_t v;
    if (!vt_parse_u64(l.p + 5, l.n - 5, &v) || v > UINT32_MAX) return NO;
    *out = (uint32_t)v;
    return YES;
}

uint64_t vt_wrap_delta(uint64_t cur, uint64_t prev, uint64_t max) {
    if (cur >= prev) return cur - prev;
    if (max == 0 || prev > max) return 0;
    return sat_addu(cur, max - prev);
}

size_t vt_utf8_prefix(const char *s, size_t n, size_t max) {
    if (n <= max) return n;
    size_t k = max;
    while (k > 0 && ((unsigned char)s[k] & 0xC0) == 0x80) k--;
    return k;
}

BOOL vt_parse_gpu_metrics_v2(const uint8_t *b, size_t n, VTApuSplit *out) {
    if (n < 64 || b[2] != 2) return NO;
    uint16_t sock = vt_le16(b + 40), cpu = vt_le16(b + 42), soc = vt_le16(b + 44), gfx = vt_le16(b + 46);
    if (cpu == 0xFFFF || soc == 0xFFFF) return NO;
    VTApuSplit r = {0};
    r.hasSocket = sock > 0 && sock < 1000;
    r.socket = r.hasSocket ? (double)sock : 0;
    r.cpu = (double)cpu / 1000;
    r.soc = (double)soc / 1000;
    if (r.hasSocket && r.cpu > r.socket * 1.5 + 5) return NO;
    r.hasGfx = gfx != 0xFFFF;
    r.gfx = r.hasGfx ? (double)gfx / 1000 : 0;
    *out = r;
    return YES;
}

void vt_parse_cpu_stat(const char *text, size_t n, VTCgCpuStat *c) {
    memset(c, 0, sizeof *c);
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        VTFields f = vt_fields(line.p, line.n);
        VTText k;
        uint64_t v;
        if (!vt_fields_next(&f, &k) || !tok_u64(&f, &v)) continue;
        if (vt_text_eq(k, "usage_usec")) c->usageUs = v;
        else if (vt_text_eq(k, "user_usec")) c->userUs = v;
        else if (vt_text_eq(k, "system_usec")) c->systemUs = v;
    }
}

void vt_parse_io_stat(const char *text, size_t n, uint64_t out[2]) {
    out[0] = out[1] = 0;
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line)) {
        VTFields f = vt_fields(line.p, line.n);
        VTText kv;
        if (!vt_fields_next(&f, &kv)) continue; // the device
        while (vt_fields_next(&f, &kv)) {
            if (vt_text_starts(kv, "rbytes=")) out[0] = sat_addu(out[0], u64_or0(kv.p + 7, kv.n - 7));
            if (vt_text_starts(kv, "wbytes=")) out[1] = sat_addu(out[1], u64_or0(kv.p + 7, kv.n - 7));
        }
    }
}

BOOL vt_cgroup_v2_path(const char *text, size_t n, VTText *out) {
    VTLines it = vt_lines(text, n);
    VTText line;
    while (vt_lines_next(&it, &line))
        if (vt_text_starts(line, "0::")) {
            *out = vt_text(line.p + 3, line.n - 3);
            return YES;
        }
    return NO;
}

// ------------------------------------------------------------ collector helpers

int vt_agent_kind(const char *comm, size_t n) {
    VTText c = vt_text(comm, n);
    if (vt_text_eq(c, "claude")) return 0;
    // Claude Code's native binary is named after its version (e.g. 2.1.3)
    size_t dots = 0;
    BOOL ok = n > 0;
    for (size_t i = 0; i < n; i++) {
        if (comm[i] == '.') dots++;
        else if (!isdigit((unsigned char)comm[i])) ok = NO;
    }
    if (ok && dots == 2) return 0;
    if (vt_text_eq(c, "codex")) return 1;
    if (vt_text_eq(c, "node") || vt_text_starts(c, "node-")) return 2;
    return -1;
}

NSString *VTCleanCpuName(const char *raw, size_t len) {
    static const char *junk[] = {"AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU",
                                 " with Radeon Graphics"};
    char tmp[256], out[48];
    size_t n = 0, i = 0;
    while (i < len) {
        BOOL hit = NO;
        for (size_t j = 0; j < VT_ARRAY_LEN(junk); j++) {
            size_t jl = strlen(junk[j]);
            if (len - i >= jl && !memcmp(raw + i, junk[j], jl)) {
                i += jl;
                hit = YES;
                break;
            }
        }
        if (hit) continue;
        if (n < sizeof tmp) tmp[n++] = raw[i];
        i++;
    }
    if (n == sizeof tmp) {
        // cut at tmp's end: drop a trailing partial UTF-8 sequence (as Zig main,
        // this also drops a complete multi-byte character ending exactly there)
        while (n > 0 && ((unsigned char)tmp[n - 1] & 0xC0) == 0x80) n--;
        if (n > 0 && (unsigned char)tmp[n - 1] >= 0xC0) n--;
    }
    // keep the first four words, within 48 bytes
    size_t o = 0, words = 0, k = 0, cap = sizeof out;
    while (k < n && words < 4) {
        while (k < n && tmp[k] == ' ') k++;
        if (k >= n) break;
        size_t s = k;
        while (k < n && tmp[k] != ' ') k++;
        if (o > 0 && o < cap) out[o++] = ' ';
        size_t w = k - s;
        if (w > cap - o) {
            w = cap - o;
            // never cut a UTF-8 sequence in half
            while (w > 0 && ((unsigned char)tmp[s + w] & 0xC0) == 0x80) w--;
        }
        memcpy(out + o, tmp + s, w);
        o += w;
        words++;
    }
    return VTString(out, o);
}

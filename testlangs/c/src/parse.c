/* Parsers for /proc and /sys text (port of parse.zig). */
#include "parse.h"

#include <ctype.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

bool parse_u64(const char *s, size_t n, uint64_t *out) {
    size_t i = 0;
    if (n > 0 && s[0] == '+') i = 1;
    if (i == n) return false;
    uint64_t v = 0;
    for (; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return false;
        if (v > (UINT64_MAX - (uint64_t)(s[i] - '0')) / 10) return false;
        v = v * 10 + (uint64_t)(s[i] - '0');
    }
    *out = v;
    return true;
}

static str_t trim(const char *s, size_t n, const char *set) {
    while (n > 0 && strchr(set, s[0]) && s[0]) s++, n--;
    while (n > 0 && strchr(set, s[n - 1]) && s[n - 1]) n--;
    str_t r = {s, n};
    return r;
}

bool parse_i64(const char *s, size_t n, int64_t *out) {
    str_t t = trim(s, n, " \n\t");
    bool neg = false;
    size_t i = 0;
    if (t.n > 0 && (t.p[0] == '-' || t.p[0] == '+')) {
        neg = t.p[0] == '-';
        i = 1;
    }
    uint64_t u;
    if (!parse_u64(t.p + i, t.n - i, &u)) return false;
    if (i == 1 && t.n > 1 && t.p[1] == '+') return false;
    if (neg) {
        if (u > (uint64_t)INT64_MAX + 1) return false;
        *out = u == (uint64_t)INT64_MAX + 1 ? INT64_MIN : -(int64_t)u;
    } else {
        if (u > (uint64_t)INT64_MAX) return false;
        *out = (int64_t)u;
    }
    return true;
}

bool parse_f64(const char *s, size_t n, double *out) {
    char tmp[64];
    if (n == 0 || n >= sizeof tmp) return false;
    memcpy(tmp, s, n);
    tmp[n] = 0;
    if (isspace((unsigned char)tmp[0])) return false;
    char *e;
    double v = strtod(tmp, &e);
    if (*e) return false;
    *out = v;
    return true;
}

double sig(double v, int digits) {
    if (!(v > 0)) return 0;
    double mag = floor(log10(v)) + 1;
    double p = pow(10, mag - digits);
    if (p <= 1) return round(v);
    return round(v / p) * p;
}

bool lines_next(lines_t *l, str_t *line) {
    if (l->done) return false;
    const char *nl = memchr(l->p, '\n', (size_t)(l->end - l->p));
    if (!nl) {
        line->p = l->p;
        line->n = (size_t)(l->end - l->p);
        l->done = true;
        return true;
    }
    line->p = l->p;
    line->n = (size_t)(nl - l->p);
    l->p = nl + 1;
    return true;
}

bool fields_next(fields_t *f, str_t *tok) {
    while (f->p < f->end && (*f->p == ' ' || *f->p == '\t')) f->p++;
    if (f->p >= f->end) return false;
    const char *s = f->p;
    while (f->p < f->end && *f->p != ' ' && *f->p != '\t') f->p++;
    tok->p = s;
    tok->n = (size_t)(f->p - s);
    return true;
}

static bool sw(str_t s, const char *prefix) {
    size_t n = strlen(prefix);
    return s.n >= n && memcmp(s.p, prefix, n) == 0;
}

static bool tok_u64(fields_t *f, uint64_t *v) {
    str_t t;
    return fields_next(f, &t) && parse_u64(t.p, t.n, v);
}

/* ---------------------------------------------------------------- /proc/stat */

void parse_stat(const char *text, size_t n, cpu_ticks_t *cores, size_t cap, proc_stat_t *st) {
    memset(st, 0, sizeof *st);
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line)) {
        if (sw(line, "cpu")) {
            fields_t f = fields_init(line.p, line.n);
            str_t name;
            if (!fields_next(&f, &name)) continue;
            cpu_ticks_t ticks;
            for (int k = 0; k < 8; k++) {
                str_t t;
                uint64_t v = 0;
                if (fields_next(&f, &t) && !parse_u64(t.p, t.n, &v)) v = 0;
                ticks[k] = v;
            }
            if (name.n == 3) memcpy(st->total, ticks, sizeof ticks);
            else if (st->ncores < cap) memcpy(cores[st->ncores++], ticks, sizeof ticks);
        } else if (sw(line, "procs_running ")) {
            if (!parse_u64(line.p + 14, line.n - 14, &st->procs_running)) st->procs_running = 0;
        } else if (sw(line, "procs_blocked ")) {
            if (!parse_u64(line.p + 14, line.n - 14, &st->procs_blocked)) st->procs_blocked = 0;
        } else if (sw(line, "processes ")) {
            if (!parse_u64(line.p + 10, line.n - 10, &st->forks)) st->forks = 0;
        }
    }
}

bool cpu_split(const uint64_t *prev, const uint64_t *cur, cpu_split_t *out) {
    double d[8], total = 0;
    for (int i = 0; i < 8; i++) {
        d[i] = cur[i] >= prev[i] ? (double)(cur[i] - prev[i]) : 0;
        total += d[i];
    }
    if (total <= 0) return false;
    double k = 100 / total;
    out->busy = (total - d[3] - d[4]) * k;
    out->usr = d[0] * k;
    out->sys = (d[2] + d[5] + d[6]) * k;
    out->iow = d[4] * k;
    out->nice = d[1] * k;
    out->steal = d[7] * k;
    return true;
}

/* ---------------------------------------------------------------- meminfo */

static bool keq(str_t k, const char *s) { return str_eqc(k, s); }

void parse_meminfo(const char *text, size_t n, meminfo_t *m) {
    memset(m, 0, sizeof *m);
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line)) {
        const char *colon = memchr(line.p, ':', line.n);
        if (!colon) continue;
        str_t key = {line.p, (size_t)(colon - line.p)};
        fields_t f = fields_init(colon + 1, (size_t)(line.p + line.n - colon - 1));
        uint64_t v;
        if (!tok_u64(&f, &v)) continue;
        if (keq(key, "MemTotal")) m->total = v;
        else if (keq(key, "MemFree")) m->free = v;
        else if (keq(key, "MemAvailable")) m->available = v;
        else if (keq(key, "Buffers")) m->buffers = v;
        else if (keq(key, "Cached")) m->cached = v;
        else if (keq(key, "SReclaimable")) m->sreclaimable = v;
        else if (keq(key, "SwapTotal")) m->swap_total = v;
        else if (keq(key, "SwapFree")) m->swap_free = v;
        else if (keq(key, "SUnreclaim")) m->sunreclaim = v;
        else if (keq(key, "KernelStack")) m->kernel_stack = v;
        else if (keq(key, "PageTables")) m->page_tables = v;
        else if (keq(key, "Percpu")) m->percpu = v;
    }
}

uint64_t meminfo_wired(const meminfo_t *m) {
    /* saturating: the inputs come from a text file */
    uint64_t parts[4] = {m->sunreclaim, m->kernel_stack, m->page_tables, m->percpu}, s = 0;
    for (int i = 0; i < 4; i++) s = s + parts[i] < s ? UINT64_MAX : s + parts[i];
    return s;
}

void parse_vmstat(const char *text, size_t n, vmstat_t *v) {
    memset(v, 0, sizeof *v);
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line)) {
        fields_t f = fields_init(line.p, line.n);
        str_t k;
        uint64_t x;
        if (!fields_next(&f, &k) || !tok_u64(&f, &x)) continue;
        if (keq(k, "pswpin")) v->pswpin = x;
        else if (keq(k, "pswpout")) v->pswpout = x;
        else if (keq(k, "pgmajfault")) v->pgmajfault = x;
    }
}

void parse_pressure(const char *text, size_t n, pressure_t *p) {
    memset(p, 0, sizeof *p);
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line)) {
        fields_t f = fields_init(line.p, line.n);
        str_t kind, kv;
        if (!fields_next(&f, &kind)) continue;
        bool has_total = false, has_avg = false;
        uint64_t total = 0;
        double avg10 = 0;
        while (fields_next(&f, &kv)) {
            if (sw(kv, "total=")) has_total = parse_u64(kv.p + 6, kv.n - 6, &total);
            if (sw(kv, "avg10=")) has_avg = parse_f64(kv.p + 6, kv.n - 6, &avg10);
        }
        if (keq(kind, "some")) {
            p->has_some = has_total;
            p->some_us = has_total ? total : 0;
            p->has_avg10 = has_avg;
            p->some_avg10 = has_avg ? avg10 : 0;
        } else if (keq(kind, "full")) {
            p->has_full = has_total;
            p->full_us = has_total ? total : 0;
        }
    }
}

/* ---------------------------------------------------------------- diskstats / net */

static uint64_t u64_or0(str_t t) {
    uint64_t v;
    return parse_u64(t.p, t.n, &v) ? v : 0;
}

bool diskstats_next(lines_t *it, disk_line_t *d) {
    str_t line;
    while (lines_next(it, &line)) {
        fields_t f = fields_init(line.p, line.n);
        str_t cols[14];
        size_t n = 0;
        while (n < 14 && fields_next(&f, &cols[n])) n++;
        if (n < 14) continue;
        d->name = cols[2];
        d->rd_sectors = u64_or0(cols[5]);
        d->wr_sectors = u64_or0(cols[9]);
        d->io_ms = u64_or0(cols[12]);
        return true;
    }
    return false;
}

bool netdev_next(lines_t *it, net_line_t *d) {
    str_t line;
    while (lines_next(it, &line)) {
        const char *colon = memchr(line.p, ':', line.n);
        if (!colon) continue;
        d->name = trim(line.p, (size_t)(colon - line.p), " ");
        fields_t f = fields_init(colon + 1, (size_t)(line.p + line.n - colon - 1));
        uint64_t cols[9];
        size_t n = 0;
        str_t t;
        while (n < 9 && fields_next(&f, &t)) cols[n++] = u64_or0(t);
        if (n < 9) continue;
        d->rx = cols[0];
        d->tx = cols[8];
        return true;
    }
    return false;
}

/* ---------------------------------------------------------------- misc */

void parse_arcstats(const char *text, size_t n, arc_t *a) {
    memset(a, 0, sizeof *a);
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line)) {
        fields_t f = fields_init(line.p, line.n);
        str_t k, ty;
        uint64_t v;
        if (!fields_next(&f, &k) || !fields_next(&f, &ty) || !tok_u64(&f, &v)) continue;
        if (keq(k, "size")) a->size = v;
        else if (keq(k, "hits")) a->hits = v;
        else if (keq(k, "misses")) a->misses = v;
    }
}

bool parse_mm_stat(const char *text, size_t n, uint64_t out[3]) {
    fields_t f = fields_init(text, n);
    for (int i = 0; i < 3; i++)
        if (!tok_u64(&f, &out[i])) return false;
    return true;
}

bool parse_load(const char *text, size_t n, double out[3]) {
    fields_t f = fields_init(text, n);
    for (int i = 0; i < 3; i++) {
        str_t t;
        if (!fields_next(&f, &t) || !parse_f64(t.p, t.n, &out[i])) return false;
    }
    return true;
}

bool parse_btime(const char *text, size_t n, int64_t *out) {
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line))
        if (sw(line, "btime ")) return parse_i64(line.p + 6, line.n - 6, out);
    return false;
}

bool parse_cpuinfo_mhz(const char *text, size_t n, double *out) {
    lines_t it = lines_init(text, n);
    str_t line;
    double sum = 0;
    size_t cnt = 0;
    while (lines_next(&it, &line)) {
        if (!sw(line, "cpu MHz")) continue;
        const char *colon = memchr(line.p, ':', line.n);
        if (!colon) continue;
        str_t v = trim(colon + 1, (size_t)(line.p + line.n - colon - 1), " \t");
        double x;
        if (!parse_f64(v.p, v.n, &x)) continue;
        sum += x;
        cnt++;
    }
    if (!cnt) return false;
    *out = sum / (double)cnt;
    return true;
}

bool core_label(const char *label, uint32_t *out) {
    str_t l = trim(label, strlen(label), " \n");
    if (!sw(l, "Core ")) return false;
    uint64_t v;
    if (!parse_u64(l.p + 5, l.n - 5, &v) || v > UINT32_MAX) return false;
    *out = (uint32_t)v;
    return true;
}

bool parse_gpu_metrics_v2(const uint8_t *b, size_t n, apu_split_t *out) {
    if (n < 64 || b[2] != 2) return false;
    uint16_t sock = rd_le16(b + 40), cpu = rd_le16(b + 42), soc = rd_le16(b + 44), gfx = rd_le16(b + 46);
    if (cpu == 0xFFFF || soc == 0xFFFF) return false;
    memset(out, 0, sizeof *out);
    out->has_socket = sock > 0 && sock < 1000;
    out->socket = out->has_socket ? (double)sock : 0;
    out->cpu = (double)cpu / 1000;
    out->soc = (double)soc / 1000;
    if (out->has_socket && out->cpu > out->socket * 1.5 + 5) return false;
    out->has_gfx = gfx != 0xFFFF;
    out->gfx = out->has_gfx ? (double)gfx / 1000 : 0;
    return true;
}

void parse_cpu_stat(const char *text, size_t n, cg_cpu_stat_t *c) {
    memset(c, 0, sizeof *c);
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line)) {
        fields_t f = fields_init(line.p, line.n);
        str_t k;
        uint64_t v;
        if (!fields_next(&f, &k) || !tok_u64(&f, &v)) continue;
        if (keq(k, "usage_usec")) c->usage_us = v;
        else if (keq(k, "user_usec")) c->user_us = v;
        else if (keq(k, "system_usec")) c->system_us = v;
    }
}

static uint64_t sat_addu(uint64_t a, uint64_t b) { return a + b < a ? UINT64_MAX : a + b; }

void parse_io_stat(const char *text, size_t n, uint64_t out[2]) {
    out[0] = out[1] = 0;
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line)) {
        fields_t f = fields_init(line.p, line.n);
        str_t kv;
        if (!fields_next(&f, &kv)) continue;
        while (fields_next(&f, &kv)) {
            if (sw(kv, "rbytes=")) out[0] = sat_addu(out[0], u64_or0((str_t){kv.p + 7, kv.n - 7}));
            if (sw(kv, "wbytes=")) out[1] = sat_addu(out[1], u64_or0((str_t){kv.p + 7, kv.n - 7}));
        }
    }
}

bool cgroup_v2_path(const char *text, size_t n, str_t *out) {
    lines_t it = lines_init(text, n);
    str_t line;
    while (lines_next(&it, &line))
        if (sw(line, "0::")) {
            out->p = line.p + 3;
            out->n = line.n - 3;
            return true;
        }
    return false;
}

/* ---------------------------------------------------------------- collector helpers */

int agent_kind(const char *comm) {
    if (!strcmp(comm, "claude")) return 0;
    /* Claude Code's native binary is named after its version (e.g. 2.1.3) */
    size_t dots = 0;
    bool ok = comm[0] != 0;
    for (const char *p = comm; *p; p++) {
        if (*p == '.') dots++;
        else if (!isdigit((unsigned char)*p)) ok = false;
    }
    if (ok && dots == 2) return 0;
    if (!strcmp(comm, "codex")) return 1;
    if (!strcmp(comm, "node") || starts_with(comm, "node-")) return 2;
    return -1;
}

void clean_cpu_name(const char *raw, char *out, size_t cap) {
    static const char *junk[] = {"AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU",
                                 " with Radeon Graphics"};
    char tmp[256];
    size_t n = 0, i = 0, len = strlen(raw);
    while (i < len) {
        bool hit = false;
        for (size_t j = 0; j < ARRAY_LEN(junk); j++) {
            size_t jl = strlen(junk[j]);
            if (len - i >= jl && !memcmp(raw + i, junk[j], jl)) {
                i += jl;
                hit = true;
                break;
            }
        }
        if (hit) continue;
        if (n < sizeof tmp) tmp[n++] = raw[i];
        i++;
    }
    if (n == sizeof tmp) {
        /* cut at tmp's end: drop a trailing partial UTF-8 sequence (as Zig,
         * this also drops a whole trailing multi-byte character) */
        while (n > 0 && ((uint8_t)tmp[n - 1] & 0xC0) == 0x80) n--;
        if (n > 0 && (uint8_t)tmp[n - 1] >= 0xC0) n--;
    }
    /* keep the first four words */
    size_t o = 0, words = 0, lim = cap - 1, k = 0;
    while (k < n && words < 4) {
        while (k < n && tmp[k] == ' ') k++;
        if (k >= n) break;
        size_t s = k;
        while (k < n && tmp[k] != ' ') k++;
        if (o > 0 && o < lim) out[o++] = ' ';
        size_t w = utf8_prefix(tmp + s, k - s, lim - o);
        memcpy(out + o, tmp + s, w);
        o += w;
        words++;
    }
    out[o] = 0;
}

/* ---------------------------------------------------------------- fs helpers */

void fs_sanitize(const char *s, char *out, size_t cap) {
    size_t n = 0;
    for (; *s && n + 1 < cap; s++) {
        unsigned char ch = (unsigned char)*s;
        out[n++] = (char)(isalnum(ch) || ch == '-' || ch == '_' ? ch : '_');
    }
    out[n] = 0;
    if (n == 0) snprintf(out, cap, "fs");
}

void fs_label_for(const char *mount, size_t parts, char *out, size_t cap) {
    if (!strcmp(mount, "/")) {
        snprintf(out, cap, "root");
        return;
    }
    if (strlen(mount) == 3 && isalpha((unsigned char)mount[0]) && mount[1] == ':' && (mount[2] == '\\' || mount[2] == '/')) {
        if (cap >= 2) {
            out[0] = (char)tolower((unsigned char)mount[0]);
            out[1] = 0;
        }
        return;
    }
    size_t len = strlen(mount);
    while (len > 0 && mount[len - 1] == '/') len--;
    size_t start = len;
    for (size_t k = 0; k < parts && start > 0; k++) {
        size_t i = start;
        while (i > 0 && mount[i - 1] != '/') i--;
        start = i > 0 ? i - 1 : 0;
    }
    while (start < len && mount[start] == '/') start++;
    /* the components joined with '-', at most 80 bytes (fs.zig's tb) */
    char tb[81];
    size_t n = 0, i = start;
    while (i < len && n < 80) {
        size_t e = i;
        while (e < len && mount[e] != '/') e++;
        if (n > 0 && n < 80) tb[n++] = '-';
        size_t l = e - i < 80 - n ? e - i : 80 - n;
        memcpy(tb + n, mount + i, l);
        n += l;
        i = e < len ? e + 1 : len;
    }
    tb[n] = 0;
    fs_sanitize(tb, out, cap);
}

bool unescape_mount(const char *s, size_t n, char *out, size_t cap) {
    size_t o = 0, i = 0;
    while (i < n) {
        if (o + 1 >= cap) {
            out[o] = 0;
            return false;
        }
        if (s[i] == '\\' && i + 3 < n) {
            unsigned v = 0;
            bool ok = true;
            for (int k = 1; k <= 3; k++) {
                char c = s[i + (size_t)k];
                if (c < '0' || c > '7') ok = false;
                else v = v * 8 + (unsigned)(c - '0');
            }
            if (ok && v <= 255) {
                out[o++] = (char)v;
                i += 4;
                continue;
            }
        }
        out[o++] = s[i++];
    }
    out[o] = 0;
    return true;
}

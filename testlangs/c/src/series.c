#include "series.h"

#include <math.h>
#include <stdlib.h>
#include <string.h>

void reg_free(registry_t *r) {
    for (size_t i = 0; i < r->n; i++) free(r->list[i].name);
    free(r->list);
    memset(r, 0, sizeof *r);
}

int reg_findn(const registry_t *r, const char *name, size_t len) {
    for (size_t i = 0; i < r->n; i++)
        if (r->list[i].len == len && memcmp(r->list[i].name, name, len) == 0) return (int)i;
    return -1;
}

uint32_t reg_addn(registry_t *r, const char *name, size_t len, uint32_t scale) {
    int id = reg_findn(r, name, len);
    if (id >= 0) return (uint32_t)id;
    if (r->n == r->cap) {
        r->cap = r->cap ? r->cap * 2 : 64;
        r->list = xrealloc(r->list, r->cap * sizeof *r->list);
    }
    r->list[r->n].name = xstrndup(name, len);
    r->list[r->n].len = len;
    r->list[r->n].scale = scale;
    r->generation++;
    return (uint32_t)r->n++;
}

uint32_t reg_add(registry_t *r, const char *name, uint32_t scale) { return reg_addn(r, name, strlen(name), scale); }

uint32_t reg_addf(registry_t *r, uint32_t scale, const char *fmt, ...) {
    char buf[128];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof buf, fmt, ap);
    va_end(ap);
    if (n < 0) n = 0;
    if ((size_t)n >= sizeof buf) n = sizeof buf - 1;
    return reg_addn(r, buf, (size_t)n, scale);
}

static void sample_grow(sample_t *s, size_t n) {
    if (n <= s->cap) return;
    size_t cap = s->cap ? s->cap : 64;
    while (cap < n) cap *= 2;
    s->vals = xrealloc(s->vals, cap * sizeof *s->vals);
    s->cap = cap;
}

void sample_reset(sample_t *s, size_t n, int64_t t) {
    sample_grow(s, n);
    for (size_t i = 0; i < n; i++) s->vals[i] = MISSING;
    s->n = n;
    s->t = t;
}

void sample_set(sample_t *s, uint32_t id, int64_t v) {
    if (id >= s->n) {
        sample_grow(s, (size_t)id + 1);
        for (size_t i = s->n; i <= id; i++) s->vals[i] = MISSING;
        s->n = (size_t)id + 1;
    }
    s->vals[id] = v;
}

void sample_setf(sample_t *s, uint32_t id, uint32_t scale, double v) {
    if (!isfinite(v)) return;
    double x = v * (double)scale;
    if (x < -2e9) x = -2e9;
    if (x > 2e9) x = 2e9;
    sample_set(s, id, (int64_t)round(x));
}

int64_t sample_get(const sample_t *s, uint32_t id) { return id < s->n ? s->vals[id] : MISSING; }

void sample_free(sample_t *s) {
    free(s->vals);
    memset(s, 0, sizeof *s);
}

unit_t unit_of(const char *n) {
#define SW(p) starts_with(n, p)
#define EW(p) ends_with(n, p)
#define EQ(p) (strcmp(n, p) == 0)
    if (SW("p.") || EQ("batt.w")) return U_WATTS;
    if (SW("fan.")) return U_RPM;
    if (SW("t.") || EW(".temp")) return U_CELSIUS;
    if (SW("n.") && (EW(".rxtot") || EW(".txtot"))) return U_MIB;
    if (EQ("cpu.mhz")) return U_MHZ;
    if (SW("n.") || (SW("d.") && (EW(".r") || EW(".w")))) return U_KIBPS;
    if (SW("d.") && EW(".u")) return U_PCT;
    if (SW("mem.") || SW("swap.used") || SW("swap.total") || SW("zram.") || EQ("arc.size")) return U_MIB;
    if (SW("g") && (EW(".mem") || EW(".memt"))) return U_MIB;
    if (SW("g") && (EW(".pw") || EW(".pl"))) return U_WATTS;
    if (SW("g") && EW(".t")) return U_CELSIUS;
    if (SW("g") && (EW(".sm") || EW(".mclk"))) return U_MHZ;
    if (EQ("load1") || EQ("load5") || EQ("load15")) return U_LOAD;
    if (SW("cpu") || SW("c.") || SW("psi.") || EQ("arc.hit") || EW(".u") || EW(".mu") || EQ("batt")) return U_PCT;
    return U_COUNT;
}

const char *unit_suffix(unit_t u) {
    switch (u) {
    case U_PCT: return "%";
    case U_MIB: return "MiB";
    case U_KIBPS: return "KiB/s";
    case U_WATTS: return "W";
    case U_CELSIUS: return "C";
    case U_MHZ: return "MHz";
    case U_MBYTES: return "MB";
    case U_RPM: return "rpm";
    default: return "";
    }
}

bool default_threshold(const char *n, double *out) {
    double t;
    if (EQ("cpu")) t = 90;
    else if (EQ("t.cpu")) t = 85;
    else if (SW("g") && EW(".t")) t = 80;
    else if (SW("g") && EW(".u")) t = 90;
    else if (SW("psi.mem")) t = 10;
    else if (SW("psi.io")) t = 20;
    else if (SW("d.") && EW(".u")) t = 90;
    else return false;
    *out = t;
    return true;
#undef SW
#undef EW
#undef EQ
}

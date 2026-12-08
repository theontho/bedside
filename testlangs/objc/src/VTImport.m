// `vitals import-host-telemetry DIR` (port of import.zig).
//
// - raw rows become raw chunks (when within raw retention) and are rolled up
// into the 1m and 15m tiers exactly as live data would be;
// - for days without raw files, 1m archives are merged into the 1m and 15m
// tiers, and 15m archives into the 15m tier (min is unknown there and is
// stored as the average);
// - hours that vitals already has a raw chunk for, and the current hour, are
// skipped, so existing data always wins. The daemon must not be running
// (the data directory lock is taken).
// Metric names are mapped to vitals names (map_name); unknown metrics are
// kept under an `ht.` prefix. Output lines and error names are Zig's.
#import "VTImport.h"

#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <unistd.h>

#import "VTCUtil.h"
#import "VTStore.h"
#import "VTXz.h"

#include <stdio.h>

// Timestamps an archive may hold: 1970 to about 2514.
#define MAX_IMPORT_TIME (INT64_C(1) << 34)

static bool starts(str_t s, const char *p) {
    size_t n = strlen(p);
    return s.n >= n && !memcmp(s.p, p, n);
}

static bool ends(str_t s, const char *p) {
    size_t n = strlen(p);
    return s.n >= n && !memcmp(s.p + s.n - n, p, n);
}

// std.fmt.parseInt(i64, s, 10)
static const char *parse_i64(str_t s, int64_t *out) {
    if (s.n == 0) return "InvalidCharacter";
    bool neg = s.p[0] == '-';
    if (s.p[0] == '+' || neg) s.p++, s.n--;
    if (s.n == 0 || s.p[0] == '_' || s.p[s.n - 1] == '_') return "InvalidCharacter";
    int64_t acc = 0;
    for (size_t i = 0; i < s.n; i++) {
        char c = s.p[i];
        if (c == '_') continue;
        if (c < '0' || c > '9') return "InvalidCharacter";
        int64_t d = c - '0';
        if (acc != 0) {
            if (__builtin_mul_overflow(acc, 10, &acc)) return "Overflow";
        } else if (neg) {
            acc = -d;
            continue;
        }
        if (neg ? __builtin_sub_overflow(acc, d, &acc) : __builtin_add_overflow(acc, d, &acc)) return "Overflow";
    }
    *out = acc;
    return NULL;
}

// std.fmt.parseInt(u64, s, 10)
static const char *imp_parse_u64(str_t s, uint64_t *out) {
    if (s.n == 0) return "InvalidCharacter";
    bool neg = s.p[0] == '-';
    if (s.p[0] == '+' || neg) s.p++, s.n--;
    if (s.n == 0 || s.p[0] == '_' || s.p[s.n - 1] == '_') return "InvalidCharacter";
    uint64_t acc = 0;
    for (size_t i = 0; i < s.n; i++) {
        char c = s.p[i];
        if (c == '_') continue;
        if (c < '0' || c > '9') return "InvalidCharacter";
        uint64_t d = (uint64_t)(c - '0');
        if (acc != 0) {
            if (__builtin_mul_overflow(acc, 10, &acc)) return "Overflow";
        } else if (neg) {
            if (d != 0) return "Overflow";
            continue;
        }
        if (__builtin_add_overflow(acc, d, &acc)) return "Overflow";
    }
    *out = acc;
    return NULL;
}

// ------------------------------------------------------------ parsing

typedef struct {
    const char *p;
    size_t n, pos;
    bool end;
} ilines_t;

// std.mem.splitScalar(text, '\n')
static bool imp_next_line(ilines_t *l, str_t *out) {
    if (l->end) return false;
    const char *s = l->p + l->pos;
    const char *nl = memchr(s, '\n', l->n - l->pos);
    if (!nl) {
        *out = (str_t){s, l->n - l->pos};
        l->end = true;
        return true;
    }
    *out = (str_t){s, (size_t)(nl - s)};
    l->pos += out->n + 1;
    return true;
}

// Fields of a comma separated line (std.mem.splitScalar).
static size_t imp_split_fields(str_t line, str_t **out, size_t *cap) {
    size_t n = 0;
    const char *p = line.p, *e = line.p + line.n;
    for (;;) {
        const char *c = memchr(p, ',', (size_t)(e - p));
        if (n == *cap) {
            *cap = *cap ? *cap * 2 : 16;
            *out = xrealloc(*out, *cap * sizeof **out);
        }
        (*out)[n++] = (str_t){p, c ? (size_t)(c - p) : (size_t)(e - p)};
        if (!c) return n;
        p = c + 1;
    }
}

void table_free(table_t *t) {
    for (size_t i = 0; i < t->nsegs; i++) {
        seg_t *sg = &t->segs[i];
        for (size_t k = 0; k < sg->nspecs; k++) free(sg->cols[k]);
        free(sg->cols);
        free(sg->specs);
    }
    free(t->segs);
    memset(t, 0, sizeof *t);
}

static str_t trim_sp_cr(str_t s) {
    while (s.n && (s.p[0] == ' ' || s.p[0] == '\r')) s.p++, s.n--;
    while (s.n && (s.p[s.n - 1] == ' ' || s.p[s.n - 1] == '\r')) s.n--;
    return s;
}

// Arena-backed Zig would fail an allocation this large.
#define MAX_ALLOC_ROWS (((uint64_t)1 << 44) / sizeof(int64_t))

const char *parse_table(const char *text, size_t len, bool archive, table_t *t) {
    memset(t, 0, sizeof *t);
    if (!text) text = "", len = 0; // an empty xz stream decodes to no buffer
    ilines_t ls = {text, len, 0, false};
    seg_t *cur = NULL;
    str_t line;
    str_t *f = NULL;
    size_t fcap = 0;
    const char *err = NULL;
    while (!err && imp_next_line(&ls, &line)) {
        if (line.n == 0) continue;
        if (line.p[0] == '#') {
            if (starts(line, "#ht1")) {
                size_t i = 0;
                while (i < line.n) {
                    while (i < line.n && line.p[i] == ' ') i++;
                    size_t a = i;
                    while (i < line.n && line.p[i] != ' ') i++;
                    str_t w = {line.p + a, i - a};
                    if (w.n && starts(w, "host=")) t->host = (str_t){w.p + 5, w.n - 5};
                }
            } else if (starts(line, "#cols ")) {
                if (t->nsegs == t->cap) {
                    t->cap = t->cap ? t->cap * 2 : 4;
                    t->segs = xrealloc(t->segs, t->cap * sizeof *t->segs);
                }
                cur = &t->segs[t->nsegs++];
                memset(cur, 0, sizeof *cur);
                str_t *sp = NULL;
                size_t spcap = 0;
                cur->nspecs = imp_split_fields((str_t){line.p + 6, line.n - 6}, &sp, &spcap);
                cur->specs = sp;
                cur->cols = xcalloc(cur->nspecs, sizeof *cur->cols);
                if (archive) {
                    str_t rl;
                    if (!imp_next_line(&ls, &rl) || !starts(rl, "#rows ")) {
                        err = "Corrupt";
                        break;
                    }
                    uint64_t nrows;
                    if ((err = imp_parse_u64(trim_sp_cr((str_t){rl.p + 6, rl.n - 6}), &nrows))) break;
                    for (size_t c = 0; c < cur->nspecs && !err; c++) {
                        str_t cl;
                        if (!imp_next_line(&ls, &cl)) {
                            err = "Corrupt";
                            break;
                        }
                        if (nrows > MAX_ALLOC_ROWS) {
                            err = "OutOfMemory";
                            break;
                        }
                        size_t k = 0;
                        if (nrows > 0) {
                            size_t nf = imp_split_fields(cl, &f, &fcap);
                            cur->cols[c] = xmalloc((nf < nrows ? nf : nrows) * sizeof(int64_t) + 1);
                            int64_t prev = 0;
                            for (; k < nf; k++) {
                                if (k >= nrows) {
                                    err = "Corrupt";
                                    break;
                                }
                                if (f[k].n == 0) {
                                    cur->cols[c][k] = MISSING;
                                } else {
                                    int64_t delta;
                                    if ((err = parse_i64(f[k], &delta))) break;
                                    if (__builtin_add_overflow(prev, delta, &prev)) {
                                        err = "Corrupt";
                                        break;
                                    }
                                    cur->cols[c][k] = prev;
                                }
                            }
                        }
                        if (!err && k != nrows) err = "Corrupt";
                    }
                    if (!err) cur->rows = (size_t)nrows;
                }
            }
            continue;
        }
        if (archive || !cur) continue;
        // live CSV row; a torn last line has the wrong field count
        int64_t vals[512] = {0};
        size_t nf = imp_split_fields(line, &f, &fcap);
        if (nf > 512 || nf != cur->nspecs) continue;
        bool ok = true;
        for (size_t i = 0; i < nf && ok; i++) {
            if (f[i].n == 0)
                vals[i] = MISSING;
            else if (parse_i64(f[i], &vals[i]))
                ok = false;
        }
        if (!ok || vals[0] == MISSING) continue;
        if (cur->rows == cur->cap) {
            cur->cap = cur->cap ? cur->cap * 2 : 64;
            for (size_t i = 0; i < cur->nspecs; i++) cur->cols[i] = xrealloc(cur->cols[i], cur->cap * sizeof(int64_t));
        }
        for (size_t i = 0; i < nf; i++) cur->cols[i][cur->rows] = vals[i];
        cur->rows++;
    }
    free(f);
    if (err) return err;
    for (size_t i = 0; i < t->nsegs; i++)
        for (size_t r = 0; r < t->segs[i].rows; r++) {
            int64_t ts = t->segs[i].cols[0][r];
            if (ts < 0 || ts >= MAX_IMPORT_TIME) return "Corrupt";
        }
    return NULL;
}

// ------------------------------------------------------------ names

static str_t spec_name(str_t spec) {
    const char *sl = memchr(spec.p, '/', spec.n);
    return (str_t){spec.p, sl ? (size_t)(sl - spec.p) : spec.n};
}

uint32_t spec_scale(str_t spec) {
    const char *sl = memchr(spec.p, '/', spec.n);
    if (!sl) return 1;
    uint64_t v;
    str_t rest = {sl + 1, spec.n - (size_t)(sl + 1 - spec.p)};
    if (imp_parse_u64(rest, &v) || v > UINT32_MAX) return 1;
    // "x/0" would write chunks with scale 0
    return v < 1 ? 1 : (uint32_t)v;
}

static char *dupf(const char *pre, str_t s, const char *suf) {
    size_t a = strlen(pre), c = strlen(suf);
    char *r = xmalloc(a + s.n + c + 1);
    memcpy(r, pre, a);
    memcpy(r + a, s.p, s.n);
    memcpy(r + a + s.n, suf, c + 1);
    return r;
}

bool map_name(str_t name, target_t *out) {
    static const struct {
        const char *from, *to;
        uint32_t scale;
    } fixed[] = {
        {"cpu", "cpu", 10},         {"usr", "cpu.usr", 1},     {"sys", "cpu.sys", 1},     {"iow", "cpu.iow", 1},
        {"nic", "cpu.nice", 1},     {"load1", "load1", 100},   {"run", "procs.run", 1},   {"blk", "procs.blk", 1},
        {"forks", "forks", 1},      {"mused", "mem.used", 1},  {"mavail", "mem.avail", 1}, {"mcache", "mem.cache", 1},
        {"swap", "swap.used", 1},   {"zorig", "zram.orig", 1}, {"zmem", "zram.mem", 1},   {"arc", "arc.size", 1},
        {"therm", "thermal", 1},    {"batt", "batt", 1},       {"ac", "ac", 1},           {"procs", "procs", 1},
    };
    out->mul = 1;
    for (size_t i = 0; i < sizeof fixed / sizeof fixed[0]; i++)
        if (str_eqc(name, fixed[i].from)) {
            out->name = xstrdup(fixed[i].to);
            out->scale = fixed[i].scale;
            return true;
        }
    // exact stall time (ms per s) -> % of time stalled
    if (starts(name, "st.")) {
        str_t rest = {name.p + 3, name.n - 3};
        bool full = ends(rest, "f");
        if (full) rest.n--;
        out->name = dupf("psi.", rest, full ? ".f" : "");
        out->scale = 1;
        out->mul = 0.1;
        return true;
    }
    if (starts(name, "psi.")) return false; // avg10 windows: vitals keeps exact totals
    out->scale = 1;
    if (starts(name, "ag.") || starts(name, "t.") || (starts(name, "d.") && !ends(name, ".io")) || starts(name, "n.")) {
        out->name = dupf("", name, "");
        return true;
    }
    if (str_eqc(name, "p.in") || str_eqc(name, "p.batt")) {
        out->name = dupf("ht.", name, "");
        out->scale = 10;
        return true;
    }
    if (starts(name, "p.")) {
        out->name = dupf("", name, "");
        out->scale = 10;
        return true;
    }
    if (name.n > 3 && name.p[0] == 'g' && name.p[1] >= '0' && name.p[1] <= '9') {
        out->name = dupf("", name, "");
        out->scale = ends(name, ".pw") ? 10 : 1;
        return true;
    }
    out->name = dupf("ht.", name, "");
    out->scale = 0;
    return true;
}

int64_t import_convert(int64_t v, uint32_t from_scale, const target_t *tgt) {
    uint32_t scale = tgt->scale == 0 ? from_scale : tgt->scale;
    if (scale == from_scale && tgt->mul == 1) return v;
    double real = (double)v / (double)(from_scale > 1 ? from_scale : 1) * tgt->mul;
    return vt_f2i(real * (double)scale);
}

typedef struct {
    bool on;
    target_t tgt;
    uint32_t from_scale;
} mapped_t;

static mapped_t *map_segment(const seg_t *sg) {
    mapped_t *m = xcalloc(sg->nspecs + 1, sizeof *m);
    for (size_t i = 0; i < sg->nspecs; i++) {
        str_t name = spec_name(sg->specs[i]);
        if (i == 0 || str_eqc(name, "n") || ends(name, "~max")) continue;
        if (!map_name(name, &m[i].tgt)) continue;
        m[i].on = true;
        m[i].from_scale = spec_scale(sg->specs[i]);
    }
    return m;
}

static void maps_free(mapped_t *m, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (m[i].on) free(m[i].tgt.name);
    free(m);
}

static const char *errno_name(int rc) {
    switch (-rc) {
    case EOVERFLOW: return "Overflow"; // chunk encoding (store.c)
    case ENOENT: return "NotFound";
    case EEXIST: return "Exists";
    case EACCES:
    case EPERM: return "Access";
    case ENAMETOOLONG: return "NameTooLong";
    default: return "Sys";
    }
}

// ------------------------------------------------------------ raw

const char *import_raw(VTConfig *cfg, VTScratch *s, const table_t *t, int64_t now, import_stats_t *st, VTBatch *batch) {
    VTTiers tiers = cfg.tiers;
    VTTier rt = tiers.raw;
    int64_t iv = rt.interval;
    size_t slots = VTTierSlots(rt);
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    for (size_t i = 0; i < t->nsegs; i++) {
        const seg_t *sg = &t->segs[i];
        if (sg->rows == 0) continue;
        if (sg->cols[0][0] < lo) lo = sg->cols[0][0];
        if (sg->cols[0][sg->rows - 1] > hi) hi = sg->cols[0][sg->rows - 1];
    }
    if (lo > hi) return NULL;
    const char *err = NULL;
    mapped_t **maps = xcalloc(t->nsegs + 1, sizeof *maps);
    for (size_t i = 0; i < t->nsegs; i++) maps[i] = map_segment(&t->segs[i]);
    size_t *cursor = xcalloc(t->nsegs + 1, sizeof *cursor);
    NSString *raw_dir = VTTierDir(cfg.dataDir, "raw");
    int rc = VTMkdirP(raw_dir);
    if (rc) err = errno_name(rc);
    VTRawSeries *raws = NULL;
    size_t nraws = 0, rcap = 0;
    for (int64_t h = lo - vt_mod_floor(lo, 3600); !err && h <= hi; h += 3600) {
        @autoreleasepool {
            if (h + 3600 > now - vt_mod_floor(now, 3600)) break; // never the current hour
            NSString *name = [NSString stringWithFormat:@"%lld.vch", (long long)h];
            bool exists = VTPathExists([batch pathForDir:raw_dir name:name]);
            for (size_t i = 0; i < nraws; i++) free((void *)raws[i].vals);
            nraws = 0;
            bool any = false;
            for (size_t si = 0; si < t->nsegs; si++) {
                const seg_t *sg = &t->segs[si];
                const int64_t *times = sg->cols[0];
                size_t r = cursor[si];
                while (r < sg->rows && times[r] < h) r++;
                size_t first = r;
                while (r < sg->rows && times[r] < h + 3600) r++;
                cursor[si] = r;
                if (r == first || exists) continue;
                for (size_t ci = 0; ci < sg->nspecs; ci++) {
                    const mapped_t *mp = &maps[si][ci];
                    if (!mp->on) continue;
                    int64_t *sv = NULL;
                    uint32_t scale = mp->tgt.scale == 0 ? mp->from_scale : mp->tgt.scale;
                    for (size_t k = 0; k < nraws; k++)
                        if (!strcmp((const char *)raws[k].name, mp->tgt.name)) sv = (int64_t *)raws[k].vals;
                    if (!sv) {
                        sv = xmalloc(slots * sizeof *sv);
                        for (size_t k = 0; k < slots; k++) sv[k] = MISSING;
                        if (nraws == rcap) {
                            rcap = rcap ? rcap * 2 : 32;
                            raws = xrealloc(raws, rcap * sizeof *raws);
                        }
                        raws[nraws++] = (VTRawSeries){(const uint8_t *)mp->tgt.name, strlen(mp->tgt.name), scale, sv};
                    }
                    for (size_t row = first; row < r; row++) {
                        int64_t v = sg->cols[ci][row];
                        if (v == MISSING) continue;
                        // rows out of time order can fall before the hour: skipped
                        int64_t slot = vt_div_floor(times[row] - h, iv);
                        if (slot < 0 || slot >= (int64_t)slots) continue;
                        sv[slot] = import_convert(v, mp->from_scale, &mp->tgt);
                        any = true;
                    }
                }
            }
            if (exists) {
                st->skipped++;
                continue;
            }
            if (!any) continue;
            st->hours++;
            if (h + 3600 > now - rt.retention) {
                VTChunkWriter *w = [[VTChunkWriter alloc] initWithKind:VTKindRaw start:h interval:(uint32_t)iv slots:(uint32_t)slots scratch:s];
                rc = 0;
                for (size_t k = 0; k < nraws && rc == 0; k++) {
                    const int64_t *cols[1] = {raws[k].vals};
                    if (![w addName:raws[k].name length:raws[k].nameLen scale:raws[k].scale columns:cols slots:slots]) rc = -EOVERFLOW;
                }
                if (rc == 0) rc = [batch writeDir:raw_dir name:name data:[w finish]];
                if (rc) {
                    err = errno_name(rc);
                    break;
                }
                st->raw_chunks++;
            }
            VTTier rollups[2] = {tiers.m1, tiers.m15};
            for (int k = 0; k < 2; k++) {
                if (h + 3600 <= now - rollups[k].retention) continue;
                rc = VTRollupInto(s, cfg.dataDir, rollups[k], h, (uint32_t)iv, raws, nraws, slots, batch);
                if (rc) {
                    err = errno_name(rc);
                    break;
                }
            }
            if (!err && batch.pendingCount >= VT_BATCH_LIMIT) {
                rc = [batch flush];
                if (rc) err = errno_name(rc);
            }
        }
    }
    for (size_t i = 0; i < nraws; i++) free((void *)raws[i].vals);
    free(raws);
    free(cursor);
    for (size_t i = 0; i < t->nsegs; i++) maps_free(maps[i], t->segs[i].nspecs);
    free(maps);
    return err;
}

// ------------------------------------------------------------ 1m / 15m

typedef struct {
    VTBucketSeries *v;
    size_t n, cap;
} blist_t;

const char *import_buckets(VTConfig *cfg, VTScratch *s, const table_t *t, const VTTier *targets, size_t ntargets, int64_t now,
                           import_stats_t *st, VTBatch *batch) {
    blist_t list = {0};
    mapped_t **maps = xcalloc(t->nsegs + 1, sizeof *maps);
    const char *err = NULL;
    for (size_t si = 0; si < t->nsegs && !err; si++) {
        const seg_t *sg = &t->segs[si];
        size_t rows = sg->rows;
        if (rows == 0) continue;
        const int64_t *times = sg->cols[0];
        // bucket width from the timestamps (60 or 900)
        int64_t width = 0;
        for (size_t r = 1; r < rows; r++) {
            int64_t d = times[r] - times[r - 1];
            if (d > 0 && (width == 0 || d < width)) width = d;
        }
        if (width <= 0) width = vt_mod_floor(times[0], 900) == 0 ? 900 : 60;
        // buckets wider than the 15m tier's chunk cannot be merged anywhere
        if (width > 7 * 86400) continue;
        int64_t start = times[0];
        // rows out of time order: those before the first row are skipped,
        // and a segment whose last row is before its first has no span
        int64_t span_i = vt_div_floor(times[rows - 1] - start, width) + 1;
        if (span_i <= 0) continue;
        size_t span = (size_t)span_i;
        const int64_t *n_col = NULL;
        for (size_t i = 0; i < sg->nspecs; i++)
            if (str_eqc(spec_name(sg->specs[i]), "n")) n_col = sg->cols[i];
        mapped_t *m = maps[si] = map_segment(sg);
        for (size_t ci = 0; ci < sg->nspecs; ci++) {
            const mapped_t *mp = &m[ci];
            if (!mp->on) continue;
            // matching ~max column
            const int64_t *max_col = NULL;
            str_t base = spec_name(sg->specs[ci]);
            for (size_t k = 0; k < sg->nspecs; k++) {
                str_t nm = spec_name(sg->specs[k]);
                if (nm.n == base.n + 4 && !memcmp(nm.p, base.p, base.n) && ends(nm, "~max")) max_col = sg->cols[k];
            }
            int64_t *n = calloc(span, sizeof *n), *avg = calloc(span, sizeof *avg), *mx = calloc(span, sizeof *mx);
            if (!n || !avg || !mx) {
                free(n);
                free(avg);
                free(mx);
                err = "OutOfMemory";
                break;
            }
            bool any = false;
            for (size_t r = 0; r < rows; r++) {
                int64_t v = sg->cols[ci][r];
                if (v == MISSING) continue;
                int64_t b = vt_div_floor(times[r] - start, width);
                if (b < 0 || b >= (int64_t)span) continue;
                int64_t cnt = n_col ? (n_col[r] == MISSING ? 1 : n_col[r]) : 1;
                n[b] = cnt > 1 ? cnt : 1;
                avg[b] = import_convert(v, mp->from_scale, &mp->tgt);
                int64_t mv = max_col ? (max_col[r] == MISSING ? v : max_col[r]) : v;
                mx[b] = import_convert(mv, mp->from_scale, &mp->tgt);
                any = true;
            }
            if (!any) {
                free(n);
                free(avg);
                free(mx);
                continue;
            }
            uint32_t scale = mp->tgt.scale == 0 ? mp->from_scale : mp->tgt.scale;
            if (list.n == list.cap) {
                list.cap = list.cap ? list.cap * 2 : 32;
                list.v = xrealloc(list.v, list.cap * sizeof *list.v);
            }
            list.v[list.n++] = (VTBucketSeries){(const uint8_t *)mp->tgt.name, strlen(mp->tgt.name), scale, start, (uint32_t)width,
                                                span, n, avg, avg, mx};
        }
    }
    for (size_t k = 0; k < ntargets && !err; k++) {
        // skip data past this tier's retention
        if (list.n == 0) break;
        if (list.v[0].start + 86400 <= now - targets[k].retention) continue;
        if ((int64_t)targets[k].interval % (int64_t)list.v[0].interval != 0) continue;
        int rc = VTMergeBuckets(s, cfg.dataDir, targets[k], list.v, list.n, batch);
        if (rc) err = errno_name(rc);
    }
    if (!err) st->buckets_files++;
    for (size_t i = 0; i < list.n; i++) {
        free((void *)list.v[i].n);
        free((void *)list.v[i].avg);
        free((void *)list.v[i].max);
    }
    free(list.v);
    for (size_t i = 0; i < t->nsegs; i++)
        if (maps[i]) maps_free(maps[i], t->segs[i].nspecs);
    free(maps);
    return err;
}

// ------------------------------------------------------------ command

static void outf(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
static void outf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    char *p = NULL;
    int n = vasprintf(&p, fmt, ap);
    va_end(ap);
    if (n > 0 && p) VTOutBytes(p, (size_t)n);
    free(p);
}

static void eprintf_flush(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
static void eprintf_flush(const char *fmt, ...) {
    VTOutFlush();
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stderr, fmt, ap);
    va_end(ap);
    fflush(stderr);
}

static int cmp_names(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }

static bool has_day(char (*days)[11], size_t n, const char *day) {
    for (size_t i = 0; i < n; i++)
        if (!memcmp(days[i], day, 10)) return true;
    return false;
}

int VTImportHostTelemetry(VTConfig *cfg, NSString *srcS) {
    const char *src = srcS.fileSystemRepresentation;
    int rc = VTMkdirP(cfg.dataDir);
    if (rc) {
        eprintf_flush("vitals: %s\n", errno_name(rc));
        return 1;
    }
    char lp[1024];
    if ((size_t)snprintf(lp, sizeof lp, "%s/lock", cfg.dataDir.fileSystemRepresentation) >= sizeof lp) {
        eprintf_flush("vitals: NameTooLong\n");
        return 1;
    }
    int lock_fd = open(lp, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (lock_fd < 0) {
        eprintf_flush("vitals: %s\n", errno_name(-errno));
        return 1;
    }
    if (flock(lock_fd, LOCK_EX | LOCK_NB) != 0) {
        eprintf_flush("vitals: the daemon is using %s; stop it first (or import into another --data directory)\n",
                      cfg.dataDir.fileSystemRepresentation);
        close(lock_fd);
        return 1;
    }
    VTScratch *scratch = [VTScratch new];
    // Files are written without syncs and made durable together (see
    // VTBatch); on an error the unflushed ones are dropped.
    VTBatch *batch = [[VTBatch alloc] initWithRoot:cfg.dataDir];
    import_stats_t st = {0};
    char(*raw_days)[11] = NULL, (*m1_days)[11] = NULL;
    size_t nraw = 0, nm1 = 0;
    int64_t now = VTNowS();
    NSString *meS = VTHostnameShort();
    const char *me = meS.UTF8String;
    const char *fatal = NULL;
    static const char *tier_names[3] = {"raw", "1m", "15m"};
    VTTiers tiers = cfg.tiers;
    for (int ti = 0; ti < 3 && !fatal; ti++) {
        const char *tier_name = tier_names[ti];
        char dir[1100];
        size_t dl = (size_t)snprintf(dir, sizeof dir, "%s/%s", src, tier_name);
        if (dl > 1024) {
            fatal = "NoSpaceLeft";
            break;
        }
        strv_t files = {0};
        if (dl < 1024) {
            strv_t all = {0};
            if (list_dir(dir, &all) == 0)
                for (size_t i = 0; i < all.n; i++) {
                    str_t nm = str_c(all.v[i]);
                    if (nm.n == 14 && (ends(nm, ".htz") || ends(nm, ".csv"))) strv_push(&files, all.v[i]);
                }
            strv_free(&all);
        }
        if (files.n) qsort(files.v, files.n, sizeof *files.v, cmp_names);
        for (size_t fi = 0; fi < files.n && !fatal; fi++) {
            @autoreleasepool {
                const char *name = files.v[fi];
                if (ti > 0 && (has_day(raw_days, nraw, name) || (ti == 2 && has_day(m1_days, nm1, name)))) continue;
                if (dl + 1 + 14 > 1023) {
                    fatal = "NameTooLong";
                    break;
                }
                char path[1024];
                memcpy(path, dir, dl);
                path[dl] = '/';
                memcpy(path + dl + 1, name, 15);
                buf_t text = {0};
                table_t table = {0};
                const char *err = NULL;
                int r = 0;
                NSMutableData *blob = VTReadFile(@(path), (size_t)1 << 30, &r);
                bool archive = ends(str_c(name), ".htz");
                if (!blob) {
                    err = r == EFBIG ? "Sys" : errno_name(-r);
                } else if (archive) {
                    if (xz_decode(blob.bytes, blob.length, &text, &err) == 0) err = NULL;
                } else {
                    buf_bytes(&text, blob.bytes, blob.length);
                }
                blob = nil;
                if (!err) err = parse_table((const char *)text.p, text.len, archive, &table);
                if (err) {
                    outf("%s: %s\n", path, err);
                } else {
                    if (table.host.n > 0 && !str_eqc(table.host, me))
                        outf("note: %s was recorded on host '%.*s', importing into this host's data\n", name, (int)table.host.n,
                             table.host.p);
                    size_t nrows = 0;
                    for (size_t i = 0; i < table.nsegs; i++) nrows += table.segs[i].rows;
                    st.rows += nrows;
                    if (ti == 0) {
                        raw_days = xrealloc(raw_days, (nraw + 1) * sizeof *raw_days);
                        memcpy(raw_days[nraw++], name, 10);
                        fatal = import_raw(cfg, scratch, &table, now, &st, batch);
                    } else {
                        VTTier targets[2] = {tiers.m1, tiers.m15};
                        if (ti == 1) {
                            m1_days = xrealloc(m1_days, (nm1 + 1) * sizeof *m1_days);
                            memcpy(m1_days[nm1++], name, 10);
                            fatal = import_buckets(cfg, scratch, &table, targets, 2, now, &st, batch);
                        } else {
                            fatal = import_buckets(cfg, scratch, &table, targets + 1, 1, now, &st, batch);
                        }
                    }
                    if (!fatal && batch.pendingCount >= VT_BATCH_LIMIT) {
                        int frc = [batch flush];
                        if (frc) fatal = errno_name(frc);
                    }
                    if (!fatal) outf("%s/%s: %zu rows\n", tier_name, name, nrows);
                }
                table_free(&table);
                buf_free(&text);
            }
        }
        strv_free(&files);
    }
    if (!fatal) {
        int frc = [batch flush];
        if (frc) fatal = errno_name(frc);
    }
    [batch discard];
    if (!fatal)
        outf("imported %zu rows: %zu raw hours (%zu raw chunks written, %zu hours skipped because vitals already "
             "has them), %zu rollup-only files\n",
             st.rows, st.hours, st.raw_chunks, st.skipped, st.buckets_files);
    VTOutFlush();
    free(raw_days);
    free(m1_days);
    close(lock_fd);
    if (fatal) {
        eprintf_flush("vitals: %s\n", fatal);
        return 1;
    }
    return 0;
}

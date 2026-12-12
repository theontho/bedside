#include "store.h"

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

tiers_t tiers_default(void) {
    tiers_t t = {
        .raw = {"raw", 1, 3600, 30LL * 86400},
        .m1 = {"1m", 60, 86400, 2LL * 365 * 86400},
        .m15 = {"15m", 900, 7 * 86400, 10LL * 365 * 86400},
    };
    return t;
}

/* ------------------------------------------------------------ writer */

void cw_init(chunk_writer_t *w, scratch_t *s, int kind, int64_t start, uint32_t interval, uint32_t slots) {
    memset(w, 0, sizeof *w);
    w->scratch = s;
    w->ncols = kind == KIND_RAW ? 1 : 4;
    buf_bytes(&w->out, CHUNK_MAGIC, 4);
    buf_u16(&w->out, CHUNK_VERSION);
    buf_byte(&w->out, (uint8_t)kind);
    buf_byte(&w->out, 0);
    buf_i64(&w->out, start);
    buf_u32(&w->out, interval);
    buf_u32(&w->out, slots);
    buf_u32(&w->out, 0); /* nseries, patched in cw_finish */
}

int cw_add(chunk_writer_t *w, const char *name, size_t name_len, uint32_t scale, const int64_t *const *cols, size_t slots) {
    buf_clear(&w->body);
    for (int k = 0; k < w->ncols; k++)
        if (encode_column(w->scratch, &w->body, cols[k], slots)) return -1;
    buf_str(&w->out, name, name_len);
    buf_varint(&w->out, scale);
    buf_byte(&w->out, w->ncols);
    buf_varint(&w->out, w->body.len);
    buf_bytes(&w->out, w->body.p, w->body.len);
    w->nseries++;
    return 0;
}

void cw_finish(chunk_writer_t *w) {
    wr_le32(w->out.p + 24, w->nseries);
    buf_u32(&w->out, crc32(w->out.p, w->out.len));
}

void cw_free(chunk_writer_t *w) {
    buf_free(&w->out);
    buf_free(&w->body);
}

/* ------------------------------------------------------------ reader */

int cr_open(chunk_reader_t *cr, const uint8_t *data, size_t len) {
    memset(cr, 0, sizeof *cr);
    if (len < CHUNK_HEADER_LEN + 4) return -1;
    if (memcmp(data, CHUNK_MAGIC, 4) != 0) return -1;
    if (crc32(data, len - 4) != rd_le32(data + len - 4)) return -1;
    cr->data = data;
    cr->len = len;
    rd_t r = rd_init(data, len - 4);
    r.pos = 4;
    uint16_t ver;
    uint8_t kind, res;
    if (rd_u16(&r, &ver) || ver != CHUNK_VERSION) return -1;
    if (rd_byte(&r, &kind) || kind > KIND_ROLLUP) return -1;
    if (rd_byte(&r, &res)) return -1;
    if (rd_i64(&r, &cr->start) || rd_u32(&r, &cr->interval) || rd_u32(&r, &cr->slots) || rd_u32(&r, &cr->nseries))
        return -1;
    if (cr->interval == 0 || cr->slots == 0 || cr->slots > (1u << 20)) return -1;
    cr->kind = kind;
    cr->r = r;
    return 0;
}

int cr_next(chunk_reader_t *cr, entry_t *e) {
    if (cr->seen >= cr->nseries) return 0;
    uint64_t scale, blen;
    uint8_t ncols;
    const uint8_t *body;
    if (rd_str(&cr->r, &e->name) || rd_varint(&cr->r, &scale) || rd_byte(&cr->r, &ncols) || rd_varint(&cr->r, &blen))
        return -1;
    if (blen > rd_rest(&cr->r) || rd_take(&cr->r, (size_t)blen, &body)) return -1;
    cr->seen++;
    if (ncols != (cr->kind == KIND_RAW ? 1 : 4)) return -1;
    e->scale = scale > UINT32_MAX ? UINT32_MAX : (uint32_t)scale;
    e->ncols = ncols;
    e->body = body;
    e->body_len = (size_t)blen;
    return 1;
}

int decode_entry(const entry_t *e, int64_t **outs, size_t slots, uint64_t *u) {
    rd_t r = rd_init(e->body, e->body_len);
    for (int k = 0; k < e->ncols; k++)
        if (decode_column(&r, outs[k], slots, u)) return -1;
    return 0;
}

/* ------------------------------------------------------------ files */

char *tier_dir(const char *root, const char *tier) { return xasprintf("%s/%s", root, tier); }

bool parse_chunk_name(const char *name, int64_t *start) {
    if (!ends_with(name, ".vch")) return false;
    size_t n = strlen(name) - 4;
    size_t i = 0;
    bool neg = false;
    if (i < n && (name[i] == '-' || name[i] == '+')) neg = name[i++] == '-';
    if (i == n) return false;
    uint64_t v = 0;
    for (; i < n; i++) {
        if (name[i] < '0' || name[i] > '9') return false;
        v = v * 10 + (uint64_t)(name[i] - '0');
        if (v > (uint64_t)INT64_MAX + (neg ? 1 : 0)) return false;
    }
    *start = neg ? (int64_t)(0 - v) : (int64_t)v;
    return true;
}

static int cmp_i64(const void *a, const void *b) {
    int64_t x = *(const int64_t *)a, y = *(const int64_t *)b;
    return (x > y) - (x < y);
}

int64_t *list_chunks(const char *dir, size_t *n) {
    strv_t names = {0};
    list_dir(dir, &names);
    int64_t *v = xmalloc((names.n + 1) * sizeof *v);
    size_t k = 0;
    for (size_t i = 0; i < names.n; i++)
        if (parse_chunk_name(names.v[i], &v[k])) k++;
    strv_free(&names);
    qsort(v, k, sizeof *v, cmp_i64);
    *n = k;
    return v;
}

int read_chunk(const char *dir, int64_t start, buf_t *out) {
    char p[1024];
    snprintf(p, sizeof p, "%s/%lld.vch", dir, (long long)start);
    return read_file(p, (size_t)256 << 20, out);
}

/* ------------------------------------------------------------ batch */

void batch_init(batch_t *b, const char *root) {
    memset(b, 0, sizeof *b);
    b->root = root;
}

static void batch_clear(batch_t *b) {
    for (size_t i = 0; i < b->n; i++) {
        free(b->v[i].dir);
        free(b->v[i].name);
    }
    b->n = 0;
}

void batch_free(batch_t *b) {
    for (size_t i = 0; i < b->n; i++) {
        char t[1024];
        if ((size_t)snprintf(t, sizeof t, "%s/.tmp-%s", b->v[i].dir, b->v[i].name) < sizeof t) unlink(t);
    }
    batch_clear(b);
    free(b->v);
    b->v = NULL;
    b->cap = 0;
}

static bool batch_find(const batch_t *b, const char *dir, const char *name) {
    for (size_t i = 0; i < b->n; i++)
        if (!strcmp(b->v[i].dir, dir) && !strcmp(b->v[i].name, name)) return true;
    return false;
}

int batch_path(const batch_t *b, const char *dir, const char *name, char *out, size_t cap) {
    int n = batch_find(b, dir, name) ? snprintf(out, cap, "%s/.tmp-%s", dir, name) : snprintf(out, cap, "%s/%s", dir, name);
    return (size_t)n >= cap ? -ENAMETOOLONG : 0;
}

int batch_write(batch_t *b, const char *dir, const char *name, const void *p, size_t n) {
    char tmp[1024];
    if ((size_t)snprintf(tmp, sizeof tmp, "%s/.tmp-%s", dir, name) >= sizeof tmp) return -ENAMETOOLONG;
    if (!batch_find(b, dir, name)) {
        if (b->n == b->cap) {
            b->cap = b->cap ? b->cap * 2 : 64;
            b->v = xrealloc(b->v, b->cap * sizeof *b->v);
        }
        b->v[b->n++] = (batch_file_t){xstrdup(dir), xstrdup(name)};
    }
    int fd = open(tmp, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC | O_BIN, 0600);
    if (fd < 0) return -errno;
    int rc = write_all(fd, p, n);
    close(fd);
    return rc;
}

int batch_flush(batch_t *b) {
    if (b->n == 0) return 0;
    char *raw_dir = tier_dir(b->root, "raw");
    int rc = 0;
    for (size_t i = 0; i < b->n && rc == 0; i++) {
        char t[1024];
        if ((size_t)snprintf(t, sizeof t, "%s/.tmp-%s", b->v[i].dir, b->v[i].name) >= sizeof t) {
            rc = -ENAMETOOLONG;
            break;
        }
#ifdef _WIN32
        int fd = open(t, O_RDWR | O_CLOEXEC | O_BIN);
#else
        int fd = open(t, O_RDONLY | O_CLOEXEC | O_BIN);
#endif
        if (fd < 0) {
            rc = -errno;
            break;
        }
        if (fsync_full(fd) != 0) rc = -errno;
        close(fd);
    }
    if (rc == 0) fsync_dir(b->root); /* tier directories this import created */
    for (int raw = 0; raw < 2 && rc == 0; raw++) {
        for (size_t i = 0; i < b->n && rc == 0; i++) {
            if ((strcmp(b->v[i].dir, raw_dir) == 0) != raw) continue;
            char t[1024], f[1024];
            if ((size_t)snprintf(t, sizeof t, "%s/.tmp-%s", b->v[i].dir, b->v[i].name) >= sizeof t ||
                (size_t)snprintf(f, sizeof f, "%s/%s", b->v[i].dir, b->v[i].name) >= sizeof f)
                rc = -ENAMETOOLONG;
            else
                rc = rename_atomic(t, f);
        }
        for (size_t i = 0; i < b->n && rc == 0; i++) {
            if ((strcmp(b->v[i].dir, raw_dir) == 0) != raw) continue;
            bool seen = false;
            for (size_t k = 0; k < i && !seen; k++) seen = !strcmp(b->v[k].dir, b->v[i].dir);
            if (!seen) fsync_dir(b->v[i].dir);
        }
    }
    free(raw_dir);
    if (rc == 0) batch_clear(b);
    return rc;
}

static int write_chunk(batch_t *batch, const char *dir, const char *name, const void *p, size_t n) {
    return batch ? batch_write(batch, dir, name, p, n) : write_atomic(dir, name, p, n);
}

static int read_chunk_in(batch_t *batch, const char *dir, int64_t start, buf_t *out) {
    if (!batch) return read_chunk(dir, start, out);
    char name[64], p[1024];
    snprintf(name, sizeof name, "%lld.vch", (long long)start);
    int rc = batch_path(batch, dir, name, p, sizeof p);
    return rc ? rc : read_file(p, (size_t)256 << 20, out);
}

void preserve_corrupt(const char *dir, int64_t start) {
    char a[1024], b[1024];
    snprintf(a, sizeof a, "%s/%lld.vch", dir, (long long)start);
    snprintf(b, sizeof b, "%s/%lld.vch.bad", dir, (long long)start);
    rename_atomic(a, b);
}

size_t apply_retention(const char *root, const tier_t *t, int64_t now) {
    char *dir = tier_dir(root, t->name);
    size_t n;
    int64_t *starts = list_chunks(dir, &n);
    size_t removed = 0;
    for (size_t i = 0; i < n; i++) {
        if (sat_add(starts[i], t->chunk_secs) <= now - t->retention) {
            char p[1024];
            snprintf(p, sizeof p, "%s/%lld.vch", dir, (long long)starts[i]);
            unlink(p);
            removed++;
        }
    }
    free(starts);
    free(dir);
    return removed;
}

/* ------------------------------------------------------------ rollups */

int64_t rescale(int64_t v, uint32_t from, uint32_t to) {
    if (from == to) return v;
    return f2i((double)v * (double)to / (double)from);
}

/* floor(a / b) for 128-bit values, b > 0 */
static __int128 div_floor128(__int128 a, __int128 b) {
    __int128 q = a / b;
    if ((a % b != 0) && (a < 0)) q--;
    return q;
}

/* Overwrite the buckets covered by the raw window with n/min/avg/max. */
static void bucketize(int64_t **cols, size_t slots, int64_t cstart, uint32_t interval, const int64_t *vals, size_t nvals,
                      int64_t raw_start, uint32_t raw_interval, uint32_t to_scale, uint32_t from_scale) {
    size_t i = 0;
    while (i < nvals) {
        int64_t t = raw_start + (int64_t)i * raw_interval;
        int64_t bi = div_floor(t - cstart, interval);
        int64_t bend = cstart + (bi + 1) * interval;
        int64_t n = 0, lo = INT64_MAX, hi = INT64_MIN;
        __int128 sum = 0;
        while (i < nvals && raw_start + (int64_t)i * raw_interval < bend) {
            int64_t v = vals[i++];
            if (v == MISSING) continue;
            n++;
            if (v < lo) lo = v;
            if (v > hi) hi = v;
            sum += v;
        }
        if (bi < 0 || bi >= (int64_t)slots) continue;
        if (n == 0) continue; /* keep whatever an earlier merge stored */
        int64_t avg = (int64_t)div_floor128(sum * 2 + n, (__int128)2 * n);
        size_t b = (size_t)bi;
        cols[COL_N][b] = n;
        cols[COL_MIN][b] = rescale(lo, from_scale, to_scale);
        cols[COL_AVG][b] = rescale(avg, from_scale, to_scale);
        cols[COL_MAX][b] = rescale(hi, from_scale, to_scale);
    }
}

int rollup_into(scratch_t *s, const char *root, const tier_t *tier, int64_t raw_start, uint32_t raw_interval,
                const raw_series_t *raw, size_t nraw, size_t raw_len, batch_t *batch) {
    char *dir = tier_dir(root, tier->name);
    mkdirp(dir);
    int64_t cstart = tier_chunk_start(tier, raw_start);
    uint32_t slots = tier_slots(tier);
    buf_t old_data = {0};
    chunk_reader_t old;
    bool have_old = false;
    if (read_chunk_in(batch, dir, cstart, &old_data) == 0) {
        if (cr_open(&old, old_data.p, old_data.len) != 0) {
            preserve_corrupt(dir, cstart);
        } else if (old.slots != slots || old.interval != tier->interval || old.start != cstart || old.kind != KIND_ROLLUP) {
            preserve_corrupt(dir, cstart);
        } else {
            have_old = true;
        }
    }
    chunk_writer_t w;
    cw_init(&w, s, KIND_ROLLUP, cstart, tier->interval, slots);
    int64_t *colbuf = xmalloc(4 * (size_t)slots * sizeof *colbuf);
    int64_t *cols[4] = {colbuf, colbuf + slots, colbuf + 2 * (size_t)slots, colbuf + 3 * (size_t)slots};
    uint64_t *u = xmalloc((size_t)slots * sizeof *u);
    bool *used = xcalloc(nraw + 1, sizeof *used);
    int rc = 0;
    if (have_old) {
        entry_t e;
        while (cr_next(&old, &e) == 1) {
            if (decode_entry(&e, cols, slots, u)) continue;
            for (size_t i = 0; i < nraw; i++) {
                if (!used[i] && raw[i].name_len == e.name.n && memcmp(raw[i].name, e.name.p, e.name.n) == 0) {
                    used[i] = true;
                    bucketize(cols, slots, cstart, tier->interval, raw[i].vals, raw_len, raw_start, raw_interval, e.scale,
                              raw[i].scale);
                    break;
                }
            }
            if (cw_add(&w, e.name.p, e.name.n, e.scale, (const int64_t *const *)cols, slots)) rc = -EOVERFLOW;
        }
    }
    for (size_t i = 0; i < nraw; i++) {
        if (used[i]) continue;
        bool any = false;
        for (size_t k = 0; k < raw_len; k++)
            if (raw[i].vals[k] != MISSING) {
                any = true;
                break;
            }
        if (!any) continue;
        for (size_t k = 0; k < 4 * (size_t)slots; k++) colbuf[k] = MISSING;
        bucketize(cols, slots, cstart, tier->interval, raw[i].vals, raw_len, raw_start, raw_interval, raw[i].scale,
                  raw[i].scale);
        if (cw_add(&w, raw[i].name, raw[i].name_len, raw[i].scale, (const int64_t *const *)cols, slots)) rc = -EOVERFLOW;
    }
    cw_finish(&w);
    char name[64];
    snprintf(name, sizeof name, "%lld.vch", (long long)cstart);
    if (rc == 0) rc = write_chunk(batch, dir, name, w.out.p, w.out.len);
    cw_free(&w);
    free(used);
    free(u);
    free(colbuf);
    buf_free(&old_data);
    free(dir);
    return rc;
}

/* Fold bs into the rollup columns of the chunk at cstart, replacing every
 * bucket it has data for; whether any bucket received data. */
static bool combine(int64_t **cols, size_t slots, double *sums, bool *hit, int64_t cstart, uint32_t interval,
                    const bucket_series_t *bs, uint32_t to_scale) {
    int64_t cend = cstart + (int64_t)slots * interval;
    for (size_t b = 0; b < slots; b++) sums[b] = 0, hit[b] = false;
    bool touched = false;
    if (!SANE_TIME(bs->start)) return false;
    for (size_t i = 0; i < bs->len; i++) {
        int64_t n = bs->n[i];
        if (n <= 0) continue;
        int64_t t = bs->start + (int64_t)i * bs->interval;
        if (t < cstart || t >= cend) continue;
        size_t b = (size_t)div_floor(t - cstart, interval);
        if (!hit[b]) {
            hit[b] = true;
            cols[COL_N][b] = 0;
            cols[COL_MIN][b] = INT64_MAX;
            cols[COL_MAX][b] = INT64_MIN;
        }
        cols[COL_N][b] = sat_add(cols[COL_N][b], n);
        int64_t lo = rescale(bs->min[i], bs->scale, to_scale), hi = rescale(bs->max[i], bs->scale, to_scale);
        if (lo < cols[COL_MIN][b]) cols[COL_MIN][b] = lo;
        if (hi > cols[COL_MAX][b]) cols[COL_MAX][b] = hi;
        sums[b] += (double)rescale(bs->avg[i], bs->scale, to_scale) * (double)n;
        touched = true;
    }
    for (size_t b = 0; b < slots; b++)
        if (hit[b]) cols[COL_AVG][b] = f2i(sums[b] / (double)cols[COL_N][b]);
    return touched;
}

static int64_t sat_mul(int64_t a, int64_t b) {
    int64_t r;
    if (__builtin_mul_overflow(a, b, &r)) return (a < 0) != (b < 0) ? INT64_MIN : INT64_MAX;
    return r;
}

int merge_buckets(scratch_t *s, const char *root, const tier_t *tier, const bucket_series_t *in, size_t nin,
                  batch_t *batch) {
    if (nin == 0) return 0;
    char *dir = tier_dir(root, tier->name);
    int rc = mkdirp(dir);
    if (rc) {
        free(dir);
        return rc;
    }
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    for (size_t i = 0; i < nin; i++) {
        const bucket_series_t *bs = &in[i];
        if (bs->len == 0 || !SANE_TIME(bs->start)) continue;
        int64_t a = tier_chunk_start(tier, bs->start);
        int64_t z = tier_chunk_start(tier, sat_add(bs->start, sat_mul((int64_t)bs->len - 1, bs->interval)));
        if (a < lo) lo = a;
        if (z > hi) hi = z;
    }
    if (lo > hi) {
        free(dir);
        return 0;
    }
    size_t slots = tier_slots(tier);
    int64_t *colbuf = xmalloc(4 * slots * sizeof *colbuf);
    int64_t *cols[4] = {colbuf, colbuf + slots, colbuf + 2 * slots, colbuf + 3 * slots};
    double *sums = xmalloc(slots * sizeof *sums);
    bool *hit = xmalloc(slots * sizeof *hit);
    uint64_t *u = xmalloc(slots * sizeof *u);
    bool *used = xmalloc(nin * sizeof *used);
    for (int64_t cstart = lo; cstart <= hi && rc == 0; cstart += tier->chunk_secs) {
        buf_t old_data = {0};
        chunk_reader_t old;
        bool have_old = false;
        if (read_chunk_in(batch, dir, cstart, &old_data) == 0) {
            if (cr_open(&old, old_data.p, old_data.len) != 0 || old.slots != slots || old.interval != tier->interval ||
                old.start != cstart || old.kind != KIND_ROLLUP)
                preserve_corrupt(dir, cstart);
            else
                have_old = true;
        }
        chunk_writer_t w;
        cw_init(&w, s, KIND_ROLLUP, cstart, tier->interval, (uint32_t)slots);
        memset(used, 0, nin * sizeof *used);
        bool any = false;
        if (have_old) {
            entry_t e;
            while (cr_next(&old, &e) == 1) {
                if (decode_entry(&e, cols, slots, u)) continue;
                for (size_t i = 0; i < nin; i++)
                    if (!used[i] && in[i].name_len == e.name.n && memcmp(in[i].name, e.name.p, e.name.n) == 0) {
                        used[i] = true;
                        combine(cols, slots, sums, hit, cstart, tier->interval, &in[i], e.scale);
                    }
                if (cw_add(&w, e.name.p, e.name.n, e.scale, (const int64_t *const *)cols, slots)) rc = -EOVERFLOW;
                any = true;
            }
        }
        for (size_t i = 0; i < nin; i++) {
            if (used[i]) continue;
            for (size_t k = 0; k < 4 * slots; k++) colbuf[k] = MISSING;
            if (!combine(cols, slots, sums, hit, cstart, tier->interval, &in[i], in[i].scale)) continue;
            if (cw_add(&w, in[i].name, in[i].name_len, in[i].scale, (const int64_t *const *)cols, slots)) rc = -EOVERFLOW;
            any = true;
        }
        if (any && rc == 0) {
            cw_finish(&w);
            char name[64];
            snprintf(name, sizeof name, "%lld.vch", (long long)cstart);
            rc = write_chunk(batch, dir, name, w.out.p, w.out.len);
        }
        cw_free(&w);
        buf_free(&old_data);
    }
    free(used);
    free(u);
    free(hit);
    free(sums);
    free(colbuf);
    free(dir);
    return rc;
}

/* ------------------------------------------------------------ queries */

void agg_raw(agg_t *a, int64_t v) {
    a->n++;
    if (v < a->min) a->min = v;
    if (v > a->max) a->max = v;
    a->sum += (double)v;
}

void agg_rollup(agg_t *a, int64_t n, int64_t lo, int64_t mean, int64_t hi) {
    a->n = (int64_t)((uint64_t)a->n + (uint64_t)n);
    if (lo < a->min) a->min = lo;
    if (hi > a->max) a->max = hi;
    a->sum += (double)mean * (double)n;
}

void result_init(result_t *r, const str_t *names, size_t n, int64_t start, int64_t end, uint32_t step, const char *tier) {
    memset(r, 0, sizeof *r);
    if (step < 1) step = 1;
    int64_t span = end - start;
    if (span < 0) span = 0;
    r->start = start;
    r->step = step;
    r->nb = (size_t)div_floor(span + step - 1, step);
    r->tier = tier;
    r->ns = n;
    r->series = xcalloc(n, sizeof *r->series);
    for (size_t i = 0; i < n; i++) {
        r->series[i].name = xstrndup(names[i].p, names[i].n);
        r->series[i].name_len = names[i].n;
        r->series[i].aggs = xmalloc((r->nb ? r->nb : 1) * sizeof(agg_t));
        for (size_t b = 0; b < r->nb; b++) agg_init(&r->series[i].aggs[b]);
    }
}

void result_free(result_t *r) {
    for (size_t i = 0; i < r->ns; i++) {
        free(r->series[i].name);
        free(r->series[i].aggs);
    }
    free(r->series);
    memset(r, 0, sizeof *r);
}

series_result_t *result_find(result_t *r, const char *name) {
    size_t n = strlen(name);
    for (size_t i = 0; i < r->ns; i++)
        if (r->series[i].name_len == n && memcmp(r->series[i].name, name, n) == 0) return &r->series[i];
    return NULL;
}

void result_add_raw32(result_t *r, size_t si, int64_t start, uint32_t interval, const int32_t *vals, size_t n, uint32_t scale) {
    series_result_t *s = &r->series[si];
    if (s->scale == 0) s->scale = scale;
    for (size_t i = 0; i < n; i++) {
        if (vals[i] == NONE32) continue;
        int64_t t = start + (int64_t)i * interval;
        if (t < r->start) continue;
        int64_t b = div_floor(t - r->start, r->step);
        if (b >= (int64_t)r->nb) continue;
        agg_raw(&s->aggs[b], rescale(vals[i], scale, s->scale));
    }
}

tier_t pick_tier(const tiers_t *tiers, int64_t start, uint32_t step, int64_t now) {
    const tier_t all[3] = {tiers->raw, tiers->m1, tiers->m15};
    for (int i = 2; i >= 0; i--)
        if (all[i].interval <= step && start >= now - all[i].retention) return all[i];
    for (int i = 0; i < 3; i++)
        if (start >= now - all[i].retention) return all[i];
    return tiers->m15;
}

void query_files(const char *root, const tier_t *tier, result_t *res) {
    char *dir = tier_dir(root, tier->name);
    size_t nstarts;
    int64_t *starts = list_chunks(dir, &nstarts);
    int64_t end = res->start + (int64_t)res->nb * res->step;
    buf_t data = {0};
    int64_t *cols = NULL;
    uint64_t *u = NULL;
    size_t cap = 0;
    for (size_t ci = 0; ci < nstarts; ci++) {
        int64_t s = starts[ci];
        if (s >= end || sat_add(s, tier->chunk_secs) <= res->start) continue;
        if (read_chunk(dir, s, &data)) continue;
        chunk_reader_t cr;
        if (cr_open(&cr, data.p, data.len)) continue;
        /* a header start far from the file name would overflow slot times
         * (Zig panics there); such a chunk cannot hold sane data */
        if (!SANE_TIME(cr.start)) continue;
        entry_t e;
        while (cr_next(&cr, &e) == 1) {
            size_t si = res->ns;
            for (size_t i = 0; i < res->ns; i++)
                if (str_eq((str_t){res->series[i].name, res->series[i].name_len}, e.name)) {
                    si = i;
                    break;
                }
            if (si == res->ns) continue;
            size_t slots = cr.slots;
            if (slots * 4 > cap) {
                cap = slots * 4;
                cols = xrealloc(cols, cap * sizeof *cols);
                u = xrealloc(u, cap * sizeof *u);
            }
            int64_t *outs[4] = {cols, cols + slots, cols + 2 * slots, cols + 3 * slots};
            if (decode_entry(&e, outs, slots, u)) continue;
            series_result_t *sr = &res->series[si];
            if (sr->scale == 0) sr->scale = e.scale;
            for (size_t i = 0; i < slots; i++) {
                int64_t t = cr.start + (int64_t)i * cr.interval;
                if (t < res->start || t >= end) continue;
                size_t b = (size_t)div_floor(t - res->start, res->step);
                if (cr.kind == KIND_RAW) {
                    int64_t v = outs[0][i];
                    if (v == MISSING) continue;
                    agg_raw(&sr->aggs[b], rescale(v, e.scale, sr->scale));
                } else {
                    int64_t n = outs[COL_N][i];
                    if (n == MISSING || n <= 0) continue;
                    agg_rollup(&sr->aggs[b], n, rescale(outs[COL_MIN][i], e.scale, sr->scale),
                               rescale(outs[COL_AVG][i], e.scale, sr->scale), rescale(outs[COL_MAX][i], e.scale, sr->scale));
                }
            }
        }
    }
    free(cols);
    free(u);
    buf_free(&data);
    free(starts);
    free(dir);
}

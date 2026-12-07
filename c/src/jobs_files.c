/* Job files shared by the tracker and its tests (port of the file half of
 * jobs.zig): agent-coord's lease array, .vjs block encoding and reading. */
#include <stdlib.h>
#include <string.h>

#include "jobs.h"
#include "parse.h"

#define INTERVAL JOBS_INTERVAL
#define SLOTS JOBS_BLOCK_SLOTS
#define NS JOBS_NSERIES

const char *const jobs_series_names[JOBS_NSERIES] = {"cpu",     "cpu.sys", "mem",    "io.r", "io.w", "psi.cpu",
                                                     "psi.mem", "psi.io",  "vram",   "sm",   "w"};
const uint32_t jobs_series_scales[JOBS_NSERIES] = {100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10};
#define series_names jobs_series_names
#define series_scales jobs_series_scales

/* The text of the top-level "leases": [...] array of agent-coord's state.json. */
bool jobs_leases_slice(const char *data, size_t len, str_t *out) {
    const char *at = memmem(data, len, "\"leases\"", 8);
    if (!at) return false;
    size_t i = (size_t)(at - data) + 8;
    while (i < len && data[i] != '[') {
        char ch = data[i];
        if (ch != ' ' && ch != ':' && ch != '\n' && ch != '\t' && ch != '\r') return false;
        i++;
    }
    size_t start = i, depth = 0;
    bool in_str = false;
    for (; i < len; i++) {
        char ch = data[i];
        if (in_str) {
            if (ch == '\\') i++;
            else if (ch == '"') in_str = false;
            continue;
        }
        if (ch == '"') in_str = true;
        else if (ch == '[' || ch == '{') depth++;
        else if (ch == ']' || ch == '}') {
            if (depth == 0) return false;
            if (--depth == 0) {
                out->p = data + start;
                out->n = i + 1 - start;
                return true;
            }
        }
    }
    return false;
}


void jobs_encode_block(buf_t *p, scratch_t *scratch, const char *lease, const char *unit, int64_t start,
                       int32_t block[JOBS_NSERIES][JOBS_BLOCK_SLOTS]) {
    buf_str(p, lease, strlen(lease));
    buf_str(p, unit, strlen(unit));
    buf_i64(p, start);
    buf_u32(p, INTERVAL);
    buf_u32(p, SLOTS);
    buf_varint(p, NS);
    int64_t v64[SLOTS];
    for (int s = 0; s < NS; s++) {
        buf_str(p, series_names[s], strlen(series_names[s]));
        buf_varint(p, series_scales[s]);
        for (int i = 0; i < SLOTS; i++) v64[i] = block[s][i] == INT32_MIN ? MISSING : block[s][i];
        encode_column(scratch, p, v64, SLOTS);
    }
}


int64_t jobs_month_start(int64_t y, int64_t m) {
    /* days from civil (Howard Hinnant) */
    int64_t yy = m <= 2 ? y - 1 : y;
    int64_t era = div_floor(yy, 400);
    int64_t yoe = yy - era * 400;
    int64_t mp = mod_floor(m + 9, 12);
    int64_t doy = div_floor(153 * mp + 2, 5);
    int64_t doe = yoe * 365 + div_floor(yoe, 4) - div_floor(yoe, 100) + doy;
    return (era * 146097 + doe - 719468) * 86400;
}


void jobs_add_raw64(result_t *r, size_t si, int64_t start, uint32_t interval, const int64_t *vals, size_t n,
                      uint32_t scale) {
    series_result_t *s = &r->series[si];
    if (s->scale == 0) s->scale = scale;
    for (size_t i = 0; i < n; i++) {
        if (vals[i] == MISSING || vals[i] == INT32_MIN) continue;
        int64_t ts = start + (int64_t)i * interval;
        if (ts < r->start) continue;
        int64_t b = div_floor(ts - r->start, r->step);
        if (b >= (int64_t)r->nb) continue;
        agg_raw(&s->aggs[b], rescale(vals[i], scale, s->scale));
    }
}

/* Next frame (u32 len, u32 crc, payload); stops at the first torn or bad one. */
static bool frame_next(const uint8_t *data, size_t len, size_t *pos, const uint8_t **payload, size_t *plen) {
    if (len - *pos < 8) return false;
    uint32_t n = rd_le32(data + *pos), crc = rd_le32(data + *pos + 4);
    if (n > len - *pos - 8) return false;
    const uint8_t *p = data + *pos + 8;
    if (crc32(p, n) != crc) return false;
    *payload = p;
    *plen = n;
    *pos += 8 + (size_t)n;
    return true;
}

static int cmp_i64(const void *a, const void *b) {
    int64_t x = *(const int64_t *)a, y = *(const int64_t *)b;
    return x < y ? -1 : x > y;
}

/* Every block of job `key` from the jobs/<day>.vjs files into a result at 2 s steps. */
void jobs_read_series(const char *dir, str_t key, int64_t start_hint, result_t *res) {
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    strv_t names = {0};
    list_dir(dir, &names);
    int64_t *days = xcalloc(names.n ? names.n : 1, sizeof *days);
    size_t nd = 0;
    for (size_t i = 0; i < names.n; i++) {
        const char *name = names.v[i];
        if (!ends_with(name, ".vjs")) continue;
        int64_t d;
        if (!parse_i64(name, strlen(name) - 4, &d) || !SANE_TIME(d)) continue;
        if (start_hint > 0 && d + 86400 < start_hint) continue;
        days[nd++] = d;
    }
    strv_free(&names);
    qsort(days, nd, sizeof *days, cmp_i64);
    buf_t blocks = {0}; /* matching payloads, each prefixed by its u32 length */
    buf_t data = {0};
    for (size_t i = 0; i < nd; i++) {
        char p[1100];
        snprintf(p, sizeof p, "%s/%lld.vjs", dir, (long long)days[i]);
        if (read_file(p, (size_t)1 << 30, &data)) continue;
        size_t pos = 0, plen;
        const uint8_t *payload;
        while (frame_next(data.p, data.len, &pos, &payload, &plen)) {
            rd_t r = rd_init(payload, plen);
            str_t lease, unit;
            int64_t st;
            if (rd_str(&r, &lease) || rd_str(&r, &unit)) continue;
            if (!str_eq(lease, key) && !str_eq(unit, key)) continue;
            if (rd_i64(&r, &st) || !SANE_TIME(st)) continue; /* Zig: st + 300 can overflow */
            if (st < lo) lo = st;
            if (st + SLOTS * INTERVAL > hi) hi = st + SLOTS * INTERVAL;
            buf_u32(&blocks, (uint32_t)plen);
            buf_bytes(&blocks, payload, plen);
        }
    }
    buf_free(&data);
    free(days);
    if (start_hint > 0) {
        int64_t a = start_hint - mod_floor(start_hint, INTERVAL), b = now_s() + INTERVAL;
        if (a < lo) lo = a;
        if (b > hi) hi = b;
    }
    if (lo > hi) {
        lo = 0;
        hi = INTERVAL;
    }
    /* keep at most ~4000 buckets */
    int64_t span = hi - lo;
    int64_t step = div_floor(span + 3999, 4000);
    if (step < INTERVAL) step = INTERVAL;
    if (step > (int64_t)UINT32_MAX - INTERVAL) step = (int64_t)UINT32_MAX - INTERVAL;
    uint32_t aligned = (uint32_t)step + (uint32_t)((INTERVAL - step % INTERVAL) % INTERVAL);
    str_t sn[NS];
    for (int s = 0; s < NS; s++) sn[s] = str_c(series_names[s]);
    result_init(res, sn, NS, lo, hi, aligned, "job");
    for (int s = 0; s < NS; s++) res->series[s].scale = series_scales[s];
    int64_t col[SLOTS];
    uint64_t u[SLOTS];
    size_t pos = 0;
    while (pos + 4 <= blocks.len) {
        uint32_t plen = rd_le32(blocks.p + pos);
        rd_t r = rd_init(blocks.p + pos + 4, plen);
        pos += 4 + plen;
        str_t lease, unit;
        int64_t st;
        uint32_t iv, n;
        uint64_t ns;
        if (rd_str(&r, &lease) || rd_str(&r, &unit) || rd_i64(&r, &st) || rd_u32(&r, &iv) || rd_u32(&r, &n)) continue;
        if (n != SLOTS || iv != INTERVAL) continue;
        if (rd_varint(&r, &ns)) continue;
        for (uint64_t k = 0; k < ns; k++) {
            str_t name;
            uint64_t scale;
            if (rd_str(&r, &name) || rd_varint(&r, &scale)) break;
            if (decode_column(&r, col, SLOTS, u)) break;
            if (scale == 0 || scale > UINT32_MAX) continue; /* Zig: @intCast panics */
            for (int s = 0; s < NS; s++)
                if (str_eqc(name, series_names[s])) jobs_add_raw64(res, (size_t)s, st, iv, col, SLOTS, (uint32_t)scale);
        }
    }
    buf_free(&blocks);
}


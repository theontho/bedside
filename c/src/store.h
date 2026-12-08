/* Chunk files, rollup tiers, retention and range queries (docs/FORMAT.md). */
#ifndef VITALS_STORE_H
#define VITALS_STORE_H

#include "codec.h"

#define CHUNK_MAGIC "VTLC"
#define CHUNK_VERSION 1
#define CHUNK_HEADER_LEN 28
enum { KIND_RAW = 0, KIND_ROLLUP = 1 };
enum { COL_N = 0, COL_MIN = 1, COL_AVG = 2, COL_MAX = 3 };

typedef struct {
    const char *name;
    uint32_t interval;   /* seconds per slot */
    uint32_t chunk_secs;
    int64_t retention;   /* seconds */
} tier_t;

static inline uint32_t tier_slots(const tier_t *t) { return t->chunk_secs / t->interval; }
static inline int64_t tier_chunk_start(const tier_t *t, int64_t ts) { return ts - mod_floor(ts, t->chunk_secs); }

typedef struct {
    tier_t raw, m1, m15;
} tiers_t;

tiers_t tiers_default(void);

/* ------------------------------------------------------------ writer */

typedef struct {
    buf_t out, body;
    scratch_t *scratch;
    uint32_t nseries;
    uint8_t ncols;
} chunk_writer_t;

void cw_init(chunk_writer_t *w, scratch_t *s, int kind, int64_t start, uint32_t interval, uint32_t slots);
/* cols: ncols arrays of `slots` values. */
int cw_add(chunk_writer_t *w, const char *name, size_t name_len, uint32_t scale, const int64_t *const *cols, size_t slots);
/* Patch the series count and append the CRC; the file is w->out. */
void cw_finish(chunk_writer_t *w);
void cw_free(chunk_writer_t *w);

/* ------------------------------------------------------------ reader */

typedef struct {
    str_t name;
    uint32_t scale;
    uint8_t ncols;
    const uint8_t *body;
    size_t body_len;
} entry_t;

typedef struct {
    const uint8_t *data;
    size_t len;
    int kind;
    int64_t start;
    uint32_t interval, slots, nseries, seen;
    rd_t r;
} chunk_reader_t;

int cr_open(chunk_reader_t *cr, const uint8_t *data, size_t len); /* 0 or -1 */
/* 1 = entry, 0 = end, -1 = corrupt */
int cr_next(chunk_reader_t *cr, entry_t *e);
/* Decode all ncols columns of e into outs[k] (each `slots` long); u is scratch of `slots`. */
int decode_entry(const entry_t *e, int64_t **outs, size_t slots, uint64_t *u);

/* ------------------------------------------------------------ files */

char *tier_dir(const char *root, const char *tier); /* malloc'd */
bool parse_chunk_name(const char *name, int64_t *start);
/* Sorted chunk start times; caller frees. */
int64_t *list_chunks(const char *dir, size_t *n);
int read_chunk(const char *dir, int64_t start, buf_t *out);
void preserve_corrupt(const char *dir, int64_t start);
size_t apply_retention(const char *root, const tier_t *t, int64_t now);

/* ------------------------------------------------------------ batch */

/* Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
 * "Durability of import-host-telemetry"; store.zig Batch). A chunk written
 * through a batch goes to its temp file .tmp-<name> with no sync and is not
 * renamed; reads of it through the batch (batch_path) see the temp file.
 * batch_flush full-syncs every pending temp file once, then renames the
 * rollup-tier files and full-syncs their directories, then renames the raw
 * chunks and full-syncs the raw directory. batch_free without a flush
 * deletes the pending temp files. */
typedef struct {
    char *dir, *name;
} batch_file_t;
typedef struct {
    const char *root;
    batch_file_t *v;
    size_t n, cap;
} batch_t;
/* Import flushes, at a whole raw hour or a whole source file, once this many
 * files are pending: about ten days of raw hours with their rollups. */
#define BATCH_LIMIT 256
void batch_init(batch_t *b, const char *root);
void batch_free(batch_t *b);
/* The file to read for dir/name: its pending temp file, or itself. 0 or -ENAMETOOLONG. */
int batch_path(const batch_t *b, const char *dir, const char *name, char *out, size_t cap);
int batch_write(batch_t *b, const char *dir, const char *name, const void *p, size_t n); /* 0 or -errno */
int batch_flush(batch_t *b);                                                            /* 0 or -errno */

/* ------------------------------------------------------------ rollups */

typedef struct {
    const char *name;
    size_t name_len;
    uint32_t scale;
    const int64_t *vals;
} raw_series_t;

/* Merge buckets of a raw window into the rollup chunk of `tier`; through
 * `batch` when not NULL. */
int rollup_into(scratch_t *s, const char *root, const tier_t *tier, int64_t raw_start, uint32_t raw_interval,
                const raw_series_t *raw, size_t nraw, size_t raw_len, batch_t *batch);

int64_t rescale(int64_t v, uint32_t from, uint32_t to);

/* Pre-aggregated buckets for one series (e.g. imported rollups): n, min, avg
 * and max at `interval` seconds per bucket from `start`; n <= 0 = absent. */
typedef struct {
    const char *name;
    size_t name_len;
    uint32_t scale;
    int64_t start;
    uint32_t interval;
    size_t len;
    const int64_t *n, *min, *avg, *max;
} bucket_series_t;

/* Merge buckets into the `tier` chunks they fall in (store.zig mergeBuckets):
 * input buckets are combined into tier buckets (n summed, n-weighted avg,
 * min of mins, max of maxes); tier buckets that receive input are replaced,
 * others kept. 0, or -errno when a chunk cannot be written. */
int merge_buckets(scratch_t *s, const char *root, const tier_t *tier, const bucket_series_t *in, size_t nin,
                  batch_t *batch);

/* ------------------------------------------------------------ queries */

typedef struct {
    int64_t n, min, max;
    double sum;
} agg_t;

static inline void agg_init(agg_t *a) {
    a->n = 0;
    a->min = INT64_MAX;
    a->max = INT64_MIN;
    a->sum = 0;
}
void agg_raw(agg_t *a, int64_t v);
void agg_rollup(agg_t *a, int64_t n, int64_t lo, int64_t mean, int64_t hi);

typedef struct {
    char *name;
    size_t name_len;
    uint32_t scale;
    agg_t *aggs;
} series_result_t;

typedef struct {
    int64_t start;
    uint32_t step;
    size_t nb;
    series_result_t *series;
    size_t ns;
    const char *tier;
} result_t;

void result_init(result_t *r, const str_t *names, size_t n, int64_t start, int64_t end, uint32_t step, const char *tier);
void result_free(result_t *r);
series_result_t *result_find(result_t *r, const char *name);
void result_add_raw32(result_t *r, size_t si, int64_t start, uint32_t interval, const int32_t *vals, size_t n, uint32_t scale);
tier_t pick_tier(const tiers_t *tiers, int64_t start, uint32_t step, int64_t now);
void query_files(const char *root, const tier_t *tier, result_t *res);

#endif

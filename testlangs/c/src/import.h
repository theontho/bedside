/* vitals import-host-telemetry (port of import.zig): the archives of the
 * older Python host-telemetry collector (DIR/raw, DIR/1m, DIR/15m holding
 * YYYY-MM-DD.htz (xz) and .csv files) into the data files. */
#ifndef VITALS_IMPORT_H
#define VITALS_IMPORT_H

#include "config.h"
#include "store.h"

typedef struct {
    str_t *specs;
    size_t nspecs;
    int64_t **cols; /* nspecs columns of `rows` values */
    size_t rows, cap;
} seg_t;

typedef struct {
    str_t host; /* points into the parsed text */
    seg_t *segs;
    size_t nsegs, cap;
} table_t;

/* Parse decompressed .htz text or live .csv text. NULL, or the Zig error
 * name (Corrupt, InvalidCharacter, Overflow, OutOfMemory). The table points
 * into text; free it with table_free either way. */
const char *parse_table(const char *text, size_t len, bool archive, table_t *t);
void table_free(table_t *t);

typedef struct {
    char *name;
    uint32_t scale; /* 0 = keep the source scale */
    double mul;
} target_t;

/* host-telemetry metric -> vitals series; false = dropped. */
bool map_name(str_t name, target_t *out);
int64_t import_convert(int64_t v, uint32_t from_scale, const target_t *tgt);
uint32_t spec_scale(str_t spec);

typedef struct {
    size_t hours, skipped, raw_chunks, buckets_files, rows;
} import_stats_t;

/* NULL, or the name of the error that stops the import. */
const char *import_raw(config_t *cfg, scratch_t *s, const table_t *t, int64_t now, import_stats_t *st, batch_t *batch);
const char *import_buckets(config_t *cfg, scratch_t *s, const table_t *t, const tier_t *const *targets, size_t ntargets,
                           int64_t now, import_stats_t *st, batch_t *batch);

int cmd_import_host_telemetry(config_t *cfg, const char *dir);

#endif

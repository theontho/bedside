// import-host-telemetry: the archives of the older Python host-telemetry
// collector (DIR/raw, DIR/1m, DIR/15m holding YYYY-MM-DD.htz (xz) and .csv
// files) into the data files (port of import.zig).
#import "VTCUtil.h"
#import "VTConfig.h"
#import "VTStore.h"

NS_ASSUME_NONNULL_BEGIN

typedef struct {
    str_t *_Nullable specs;
    size_t nspecs;
    int64_t *_Nullable *_Nullable cols; // nspecs columns of `rows` values
    size_t rows, cap;
} seg_t;

typedef struct {
    str_t host; // points into the parsed text
    seg_t *_Nullable segs;
    size_t nsegs, cap;
} table_t;

// Parse decompressed .htz text or live .csv text. NULL, or the Zig error
// name (Corrupt, InvalidCharacter, Overflow, OutOfMemory). The table points
// into text; free it with table_free either way.
const char *_Nullable parse_table(const char *_Nullable text, size_t len, bool archive, table_t *t);
void table_free(table_t *t);

typedef struct {
    char *_Nullable name;
    uint32_t scale; // 0 = keep the source scale
    double mul;
} target_t;

// host-telemetry metric -> vitals series; false = dropped.
bool map_name(str_t name, target_t *out);
int64_t import_convert(int64_t v, uint32_t from_scale, const target_t *tgt);
uint32_t spec_scale(str_t spec);

typedef struct {
    size_t hours, skipped, raw_chunks, buckets_files, rows;
} import_stats_t;

// NULL, or the name of the error that stops the import.
const char *_Nullable import_raw(VTConfig *cfg, VTScratch *s, const table_t *t, int64_t now, import_stats_t *st, VTBatch *batch);
const char *_Nullable import_buckets(VTConfig *cfg, VTScratch *s, const table_t *t, const VTTier *targets, size_t ntargets,
                                     int64_t now, import_stats_t *st, VTBatch *batch);

int VTImportHostTelemetry(VTConfig *cfg, NSString *dir);

NS_ASSUME_NONNULL_END

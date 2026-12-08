// Column codec, chunk files, rollup tiers, retention and range queries
// (docs/FORMAT.md).
#import "VTConfig.h"

NS_ASSUME_NONNULL_BEGIN

// ------------------------------------------------------------ column codec

enum { VTModeEmpty = 0, VTModeConst = 1, VTModeFrame = 2, VTModeDelta = 3, VTModeDod = 4 };
#define VT_MAX_SIMPLE8B ((UINT64_C(1) << 60) - 1)

// Scratch buffers reused across columns so steady-state encoding does not allocate.
@interface VTScratch : NSObject
@end

// Append Simple-8b words for vals (each <= VT_MAX_SIMPLE8B); returns the word count.
size_t VTSimple8bEncode(NSMutableData *out, const uint64_t *vals, size_t n);
BOOL VTSimple8bDecode(VTCursor *r, size_t nwords, uint64_t *out, size_t n);
// One column of n slots (VT_MISSING = absent). NO when values span > 2^60.
BOOL VTEncodeColumn(VTScratch *s, NSMutableData *out, const int64_t *slots, size_t n);
// Decode n slots into out; u is caller scratch of at least n entries.
BOOL VTDecodeColumn(VTCursor *r, int64_t *out, size_t n, uint64_t *u);

// ------------------------------------------------------------ chunks

#define VT_CHUNK_HEADER_LEN 28
enum { VTKindRaw = 0, VTKindRollup = 1 };
enum { VTColN = 0, VTColMin = 1, VTColAvg = 2, VTColMax = 3 };

@interface VTChunkWriter : NSObject
@property(nonatomic, readonly) uint32_t nseries;
- (instancetype)initWithKind:(int)kind start:(int64_t)start interval:(uint32_t)interval slots:(uint32_t)slots scratch:(VTScratch *)s;
// cols: ncols arrays of `slots` values. NO when a column cannot be encoded.
- (BOOL)addName:(const void *)name length:(size_t)len scale:(uint32_t)scale columns:(const int64_t *const *)cols slots:(size_t)slots;
// Patch the series count, append the CRC and return the file bytes.
- (NSData *)finish;
@end

// One series entry; pointers borrow the reader's data.
typedef struct {
    const uint8_t *name;
    size_t nameLen;
    uint32_t scale;
    uint8_t ncols;
    const uint8_t *body;
    size_t bodyLen;
} VTEntry;

@interface VTChunkReader : NSObject
@property(nonatomic, readonly) int kind;
@property(nonatomic, readonly) int64_t start;
@property(nonatomic, readonly) uint32_t interval, slots, nseries, seen;
@property(nonatomic, readonly) NSData *data;
// nil unless magic, version, CRC and header are valid.
+ (nullable instancetype)readerWithData:(NSData *)data;
// 1 = entry, 0 = end, -1 = corrupt
- (int)next:(VTEntry *)e;
@end

// Decode all ncols columns of e into outs[k] (each `slots` long); u is scratch of `slots`.
BOOL VTDecodeEntry(const VTEntry *e, int64_t *_Nonnull *_Nonnull outs, size_t slots, uint64_t *u);

NSString *VTTierDir(NSString *root, const char *tier);
NSString *VTChunkPath(NSString *dir, int64_t start);
BOOL VTParseChunkName(NSString *name, int64_t *start);
// Sorted chunk start times (NSNumber longLongValue).
NSArray<NSNumber *> *VTListChunks(NSString *dir);
NSData *_Nullable VTReadChunk(NSString *dir, int64_t start);
void VTPreserveCorrupt(NSString *dir, int64_t start);
NSUInteger VTApplyRetention(NSString *root, VTTier t, int64_t now);

// ------------------------------------------------------------ batch

// Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
// "Durability of import-host-telemetry"; store.zig Batch). A chunk written
// through a batch goes to its temp file .tmp-<name> with no sync and is not
// renamed; reads of it through the batch (pathForDir:name:) see the temp
// file. -flush full-syncs every pending temp file once, then renames the
// rollup-tier files and full-syncs their directories, then renames the raw
// chunks and full-syncs the raw directory. -discard (without a flush)
// deletes the pending temp files.
// Import flushes, at a whole raw hour or a whole source file, once this many
// files are pending: about ten days of raw hours with their rollups.
#define VT_BATCH_LIMIT 256
@interface VTBatch : NSObject
- (instancetype)initWithRoot:(NSString *)root;
@property(nonatomic, readonly) NSUInteger pendingCount;
// The file to read for dir/name: its pending temp file, or itself.
- (NSString *)pathForDir:(NSString *)dir name:(NSString *)name;
- (int)writeDir:(NSString *)dir name:(NSString *)name data:(NSData *)data; // 0 or -errno
- (int)flush;                                                              // 0 or -errno
- (void)discard;
@end

// ------------------------------------------------------------ rollups

typedef struct {
    const uint8_t *name;
    size_t nameLen;
    uint32_t scale;
    const int64_t *vals;
} VTRawSeries;

// Merge the buckets of a raw window into the rollup chunk of `tier`, through
// `batch` when not nil. 0 or -errno/-1.
int VTRollupInto(VTScratch *s, NSString *root, VTTier tier, int64_t rawStart, uint32_t rawInterval,
                 const VTRawSeries *raw, size_t nraw, size_t rawLen, VTBatch *_Nullable batch);
int64_t VTRescale(int64_t v, uint32_t from, uint32_t to);

// Pre-aggregated buckets for one series (e.g. imported rollups): n, min, avg
// and max at `interval` seconds per bucket from `start`; n <= 0 = absent.
typedef struct {
    const uint8_t *name;
    size_t nameLen;
    uint32_t scale;
    int64_t start;
    uint32_t interval;
    size_t len;
    const int64_t *n, *min, *avg, *max;
} VTBucketSeries;

// Merge buckets into the `tier` chunks they fall in (store.zig mergeBuckets):
// input buckets are combined into tier buckets (n summed, n-weighted avg,
// min of mins, max of maxes); tier buckets that receive input are replaced,
// others kept. 0, or -errno when a chunk cannot be written.
int VTMergeBuckets(VTScratch *s, NSString *root, VTTier tier, const VTBucketSeries *in, size_t nin, VTBatch *_Nullable batch);

// ------------------------------------------------------------ queries

typedef struct {
    int64_t n, min, max;
    double sum;
} VTAgg;

void VTAggRaw(VTAgg *a, int64_t v);
void VTAggRollup(VTAgg *a, int64_t n, int64_t lo, int64_t mean, int64_t hi);

@interface VTSeriesResult : NSObject
@property(nonatomic, readonly) NSData *name;
@property(nonatomic) uint32_t scale; // 0 = unknown so far
@property(nonatomic, readonly) VTAgg *aggs; // nb entries
@end

// A query answer being assembled: nb buckets of `step` seconds from `start`.
@interface VTResult : NSObject
@property(nonatomic, readonly) int64_t start;
@property(nonatomic, readonly) uint32_t step;
@property(nonatomic, readonly) size_t nb;
@property(nonatomic, copy) NSString *tier;
@property(nonatomic, readonly) NSArray<VTSeriesResult *> *series;
- (instancetype)initWithNames:(NSArray<NSData *> *)names start:(int64_t)start end:(int64_t)end step:(uint32_t)step tier:(NSString *)tier;
- (nullable VTSeriesResult *)find:(NSString *)name;
// Add raw i32 slots (VT_NONE32 = absent) to series si.
- (void)addRaw32:(NSUInteger)si start:(int64_t)start interval:(uint32_t)interval values:(const int32_t *)vals count:(size_t)n scale:(uint32_t)scale;
// Add raw i64 slots (VT_MISSING or VT_NONE32 = absent) to series si.
- (void)addRaw64:(NSUInteger)si start:(int64_t)start interval:(uint32_t)interval values:(const int64_t *)vals count:(size_t)n scale:(uint32_t)scale;
@end

VTTier VTPickTier(VTTiers tiers, int64_t start, uint32_t step, int64_t now);
void VTQueryFiles(NSString *root, VTTier tier, VTResult *res);

NS_ASSUME_NONNULL_END

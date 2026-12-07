// Live time-series database: the open raw chunk in memory, an append-only
// WAL for crash safety, hourly sealing into chunk files, rollups, retention.
#import "VTSeries.h"
#import "VTStore.h"

NS_ASSUME_NONNULL_BEGIN

@interface VTDb : NSObject
@property(nonatomic, readonly) NSString *root;
@property(nonatomic, readonly) VTTiers tiers;
@property(nonatomic, readonly) VTRegistry *registry;
@property(nonatomic, readonly) int64_t openStart, lastT;
@property(nonatomic, readonly) uint64_t sealed, walBytes;
@property(nonatomic) uint64_t syncEveryNs;
@property(nonatomic) BOOL quiet;

- (instancetype)initWithRoot:(NSString *)root tiers:(VTTiers)tiers registry:(VTRegistry *)reg;
// Recover the open chunk from the WAL, then start a fresh WAL. 0 or -errno.
- (int)recover:(int64_t)now;
// Append a sample (values indexed by registry id) at unix time t.
- (int)append:(int64_t)t values:(const int64_t *)vals count:(size_t)n;
- (int)seal;
- (void)sync;
- (void)retention:(int64_t)now;
- (int64_t)valueOf:(uint32_t)id at:(int64_t)t;
// Range query over the files of the chosen tier plus the open chunk.
- (VTResult *)query:(NSArray<NSData *> *)names start:(int64_t)start end:(int64_t)end step:(uint32_t)step;
- (void)close;
@end

NS_ASSUME_NONNULL_END

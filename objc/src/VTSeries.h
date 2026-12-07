// Series registry, samples and naming conventions (units, thresholds).
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

// One registered series. `name` is the canonical byte string (series read
// from disk may hold any bytes); `string` is the same name as an NSString.
@interface VTSeriesInfo : NSObject
@property(nonatomic, readonly) NSData *name;
@property(nonatomic, readonly) NSString *string;
@property(nonatomic, readonly) uint32_t scale;
- (instancetype)initWithName:(NSData *)name scale:(uint32_t)scale;
@end

// Ids are dense (0, 1, 2, ...) in order of registration and never change.
@interface VTRegistry : NSObject
@property(nonatomic, readonly) NSUInteger count;
@property(nonatomic, readonly) uint32_t generation; // bumped whenever a series is added
- (VTSeriesInfo *)objectAtIndexedSubscript:(NSUInteger)i;
- (NSInteger)find:(NSString *)name;      // id or -1
- (NSInteger)findData:(NSData *)name;    // id or -1
- (uint32_t)add:(NSString *)name scale:(uint32_t)scale; // existing id when present
- (uint32_t)addData:(NSData *)name scale:(uint32_t)scale;
- (uint32_t)addBytes:(const void *)p length:(size_t)n scale:(uint32_t)scale;
- (uint32_t)scale:(uint32_t)scale format:(NSString *)fmt, ... NS_FORMAT_FUNCTION(2, 3);
@end

// One value per registry id (VT_MISSING when not measured). The values live
// in a C array so the per-tick path does no boxing.
@interface VTSample : NSObject
@property(nonatomic) int64_t t;
@property(nonatomic, readonly) size_t count;
@property(nonatomic, readonly) int64_t *values;
- (void)resetCount:(size_t)n time:(int64_t)t;
- (void)set:(uint32_t)id value:(int64_t)v;
// stored = round(v * scale), clamped to +-2e9; non-finite values are skipped.
- (void)set:(uint32_t)id scale:(uint32_t)scale real:(double)v;
- (int64_t)get:(uint32_t)id;
@end

typedef NS_ENUM(int, VTUnit) { VTUnitPct, VTUnitMiB, VTUnitKiBps, VTUnitWatts, VTUnitCelsius, VTUnitCount, VTUnitMHz, VTUnitLoad, VTUnitRatio, VTUnitMBytes, VTUnitRPM, VTUnitNone };
VTUnit VTUnitOf(NSString *name);
NSString *VTUnitSuffix(VTUnit u);
// Default "% time above" threshold for summary; NO when none.
BOOL VTDefaultThreshold(NSString *name, double *out);

NS_ASSUME_NONNULL_END

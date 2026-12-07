// vitals summary | jobs | export, and the data source they share (the daemon,
// else the local chunk files).
#import "VTConfig.h"
#import "VTEnergy.h"
#import "VTProto.h"

NS_ASSUME_NONNULL_BEGIN

@interface VTSource : NSObject
@property(nonatomic, readonly) VTConfig *config;
@property(nonatomic, readonly, nullable) VTConnection *conn;
@property(nonatomic, readonly) NSString *info; // key=value lines
@property(nonatomic, readonly) NSArray<NSData *> *names;
@property(nonatomic, readonly) NSArray<NSString *> *nameStrings;
@property(nonatomic, readonly) uint32_t interval;
@property(nonatomic, readonly) NSString *label;
// nil after printing an error (connect failure with --host).
+ (nullable instancetype)open:(VTConfig *)cfg host:(nullable NSString *)host;
- (nullable NSString *)get:(NSString *)key;
- (BOOL)num:(NSString *)key value:(double *)out;
- (VTEnergyParams)params;
// The error name of the last failed query when it has one (BadRange,
// TooLarge, Corrupt), for "vitals: NAME".
@property(nonatomic, readonly, nullable) NSString *queryError;
- (nullable VTRFrame *)query:(NSArray<NSData *> *)names start:(int64_t)start end:(int64_t)end step:(uint32_t)step;
@end

// The value of `name` in bucket i of f (for VTEnergyWall).
VTLookup VTFrameLookup(VTRFrame *f, size_t i);

int VTCmdSummary(VTConfig *cfg, NSString *_Nullable host, NSString *_Nullable since, BOOL json);
int VTCmdJobs(VTConfig *cfg, NSString *_Nullable host, NSString *_Nullable since, NSString *_Nullable by, BOOL json);
int VTCmdExport(VTConfig *cfg, NSString *_Nullable host, NSString *_Nullable since, NSString *_Nullable until, NSString *_Nullable step,
                NSString *_Nullable metrics, BOOL wall);
uint32_t VTPickStep(uint32_t interval, int64_t span, size_t cap);

// Info lines -> value of key, as in every implementation (first match wins).
NSString *_Nullable VTInfoGet(NSString *info, NSString *key);

NS_ASSUME_NONNULL_END

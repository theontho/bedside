// ~/.config/vitals-objc/config.toml: the same small TOML subset as vitals (Zig),
// plus the storage tiers it configures.
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

// A storage tier is a plain value type.
typedef struct {
    const char *name;     // "raw", "1m", "15m"
    uint32_t interval;    // seconds per slot
    uint32_t chunkSecs;
    int64_t retention;    // seconds
} VTTier;

static inline uint32_t VTTierSlots(VTTier t) { return t.chunkSecs / t.interval; }
static inline int64_t VTTierChunkStart(VTTier t, int64_t ts) { return ts - vt_mod_floor(ts, t.chunkSecs); }

typedef struct {
    VTTier raw, m1, m15;
} VTTiers;

VTTiers VTTiersDefault(void);

@interface VTHost : NSObject
@property(nonatomic, copy) NSString *name, *addr;
@end

@interface VTPlugConfig : NSObject
@property(nonatomic, copy) NSString *kind, *url;
@property(nonatomic) uint32_t channel, interval;
@end

@interface VTConfig : NSObject
@property(nonatomic, copy) NSString *dataDir, *socket;
@property(nonatomic) uint32_t interval, fsyncSeconds;
@property(nonatomic) BOOL hasPrice;
@property(nonatomic) double pricePerKwh;
@property(nonatomic, copy) NSString *currency;
@property(nonatomic) double baselineWatts, psuEfficiency;
@property(nonatomic) VTTiers tiers;
@property(nonatomic) int64_t jobsRetention;
@property(nonatomic, copy) NSArray<NSString *> *listen;
@property(nonatomic, copy) NSArray<VTHost *> *hosts;
@property(nonatomic, strong) VTPlugConfig *plug;
@property(nonatomic, copy) NSString *agentCoordDir, *cgroupRoot;
@property(nonatomic) BOOL jobs;
@property(nonatomic) BOOL mouse;              // TUI mouse reporting (default on)
@property(nonatomic, copy) NSString *procArgs; // [api] proc_args: local, all or none
@property(nonatomic, copy) NSString *style, *memGraphs, *btopTheme;
@property(nonatomic) int64_t cacheTTL;

// Defaults only (no file, derived paths not filled in).
- (instancetype)init;
// Load from path, or the default location (a missing default file means
// defaults). nil after printing an error.
+ (nullable instancetype)loadFromPath:(nullable NSString *)path;
// Apply config text; NO on a syntax or value error.
- (BOOL)applyText:(NSString *)text;
- (void)finish; // fill derived paths
- (nullable NSString *)addressOfHost:(NSString *)name;
@end

NSString *VTDefaultSocket(NSString *dataDir);

NS_ASSUME_NONNULL_END

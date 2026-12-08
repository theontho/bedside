// Platform collector interface (VTCollectMac.m, VTCollectLinux.m).
#import "VTSeries.h"

NS_ASSUME_NONNULL_BEGIN

@protocol VTCollector <NSObject>
// Registers the series it knows at start; may add more while sampling.
- (instancetype)initWithRegistry:(VTRegistry *)reg;
// Fill s (indexed by registry id) with one sample. 0 or -1.
- (int)sample:(VTSample *)s;
// Append host description lines (cpu=, cores=, gpu.*, if.*, fs.*, ...).
- (void)appendInfo:(NSMutableString *)out;
// Sensor rows for the sensors panel (docs/PROTOCOL.md, `N`).
- (void)appendSensors:(NSMutableData *)out sample:(VTSample *)s;
@optional
// Development: print per-phase timing collected over n samples.
- (void)profile:(BOOL)enable samples:(size_t)n;
@end

// The collector for this platform.
id<VTCollector> VTCollectorCreate(VTRegistry *reg);

NS_ASSUME_NONNULL_END

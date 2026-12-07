// Optional smart plug (Shelly Gen2+/Gen1, Tasmota): wall power as p.wall,
// polled by a background thread. Implemented in VTPlug.m.
#import "VTConfig.h"
#import "VTSeries.h"

NS_ASSUME_NONNULL_BEGIN

typedef NS_ENUM(int, VTPlugKind) { VTPlugShelly, VTPlugShelly1, VTPlugTasmota };

@interface VTPlug : NSObject
// nil when no plug is configured or the URL is bad.
+ (nullable instancetype)plugWithConfig:(VTPlugConfig *)cfg registry:(VTRegistry *)reg;
- (void)sampleInto:(VTSample *)s;
- (void)stop;
@end

// Power in watts from the plug's JSON; NO when absent or implausible.
BOOL VTPlugParsePower(VTPlugKind kind, NSData *body, double *out);

NS_ASSUME_NONNULL_END

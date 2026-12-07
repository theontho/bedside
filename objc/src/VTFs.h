// Filesystem space series fs.<label>.used / fs.<label>.size (MiB), shared by
// both collectors (port of fs.zig). Implemented in VTFs.m (both platforms).
#import "VTSeries.h"

NS_ASSUME_NONNULL_BEGIN

@interface VTFs : NSObject
// Refresh the mount table every 30 s, then write the cached values.
- (void)sampleInto:(VTSample *)s registry:(VTRegistry *)reg now:(uint64_t)monoNs;
// fs.<label>=<mount> and fs.<label>.dev=<disks> info lines.
- (void)appendInfo:(NSMutableString *)out;
@end

NS_ASSUME_NONNULL_END

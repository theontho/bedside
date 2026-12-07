// AMD GPUs through amdgpu sysfs (port of the AMD part of collect_linux.zig):
// a<i>.u/.vram/.vramt/.gtt/.gttt/.pw/.t, and on APUs the gpu_metrics v2 power
// split p.apu, p.apu.cpu, p.apu.soc, p.apu.gfx (p.apu replaces a<i>.pw).
#import "VTSeries.h"

NS_ASSUME_NONNULL_BEGIN

@interface VTAmdGpus : NSObject
@property(nonatomic, readonly) NSUInteger count;
// Find the cards once (later calls do nothing once any was found).
- (void)scan:(VTRegistry *)reg;
- (void)sample:(VTSample *)s;
// gpu.a<i>=Radeon / Radeon (integrated)
- (void)appendInfo:(NSMutableString *)out;
// An APU's power series ids (package, CPU, SoC, GFX); NO for a discrete GPU.
- (BOOL)apuPowerIds:(NSUInteger)i ids:(uint32_t *)out;
@end

NS_ASSUME_NONNULL_END

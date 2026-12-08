// NVIDIA Management Library through dlopen("libnvidia-ml.so.1") (port of
// nvml.zig). No process is ever spawned; every symbol is optional except
// init/count/handle.
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

#define VT_NVML_MAX_DEVS 8

// nvmlProcessInfo_t (v2/v3 layout) and nvmlProcessUtilizationSample_t.
typedef struct {
    unsigned pid;
    unsigned long long usedGpuMemory;
    unsigned gpuInstanceId, computeInstanceId;
} VTNvmlProc;
typedef struct {
    unsigned pid;
    unsigned long long timestamp;
    unsigned smUtil, memUtil, encUtil, decUtil;
} VTNvmlProcUtil;

// One device reading; has* says which fields are valid.
typedef struct {
    BOOL hasUtil, hasMem, hasPower, hasLimit, hasTemp, hasSm, hasMemClk, hasReasons, hasFan, hasPstate;
    uint32_t util, memUtil, temp, smMHz, memMHz, fan;
    int32_t pstate;
    uint64_t memUsed, memTotal, reasons;
    double powerW, limitW;
} VTNvmlStats;

@interface VTNvml : NSObject
// nil without the library or without any device.
+ (nullable instancetype)open; // (not +load: the runtime calls that at startup)
@property(nonatomic, readonly) NSUInteger count;
// "RTX 5080" (without the "NVIDIA " / "GeForce " prefixes).
- (NSString *)nameAt:(NSUInteger)i;
// `slow` also reads the rarely changing, expensive fields (fan, limit, pstate).
- (void)read:(NSUInteger)i slow:(BOOL)slow into:(VTNvmlStats *)s;
// Processes on device i (compute then graphics); returns the count.
- (size_t)processes:(NSUInteger)i into:(VTNvmlProc *)out capacity:(size_t)cap;
// Per-process SM utilization samples since the previous call.
- (size_t)processUtil:(NSUInteger)i into:(VTNvmlProcUtil *)out capacity:(size_t)cap;
// MADV_PAGEOUT the anonymous mapping that follows libnvidia-ml/libcuda (its
// .bss, touched once by nvmlInit); returns bytes advised.
+ (size_t)pageOutInitMemory;
@end

NS_ASSUME_NONNULL_END

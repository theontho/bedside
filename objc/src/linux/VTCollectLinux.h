// Linux collector internals shared with the job tracker.
#import "VTCollect.h"
#import "VTNvml.h"

NS_ASSUME_NONNULL_BEGIN

// Latest whole-machine readings for the job tracker.
typedef struct {
    double dtS;
    double busyUs; // all-CPU busy time during the last interval
    BOOL hasPkg;
    double pkgW;
    BOOL hasGpu[VT_NVML_MAX_DEVS];
    double gpuW[VT_NVML_MAX_DEVS];
} VTLinuxShared;

@interface VTLinuxCollector : NSObject <VTCollector>
@property(nonatomic, readonly) const VTLinuxShared *shared;
@property(nonatomic, readonly, nullable) VTNvml *nvml; // nil without NVIDIA GPUs
@end

NS_ASSUME_NONNULL_END

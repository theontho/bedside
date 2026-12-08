// Whole-machine ("wall") power from recorded series; shared by the TUI cost
// line, summary and export. Rules, in order: p.wall (plug), p.sys (battery
// controller), else (measured parts + baseline) / psu_efficiency.
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

typedef NS_ENUM(int, VTPowerMethod) { VTPowerPlug, VTPowerSystem, VTPowerEstimate };

typedef struct {
    double baselineWatts, psuEfficiency;
} VTEnergyParams;

// Returns YES and sets *out when `name` has a value.
typedef BOOL (^VTLookup)(NSString *name, double *out);

BOOL VTEnergyWall(VTLookup look, NSArray<NSString *> *names, VTEnergyParams p, double *w, VTPowerMethod *m);
BOOL VTIsGpuPower(NSString *n);
// The series VTEnergyWall may read, from `names`.
NSArray<NSString *> *VTEnergyInputs(NSArray<NSString *> *names);
NSString *VTPowerMethodText(VTPowerMethod m);
NSString *VTPowerMethodTag(VTPowerMethod m);

NS_ASSUME_NONNULL_END

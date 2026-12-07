// macOS collector internals exposed for unit tests and bench-sample.
#import "VTCollect.h"

NS_ASSUME_NONNULL_BEGIN

typedef NS_ENUM(int, VTMacTemp) { VTMacTempCPU, VTMacTempGPU, VTMacTempSSD, VTMacTempBattery, VTMacTempNone };

// HID sensor product name -> kind (M1 "PMU tdie*"/"PMU TP*g", M2+ "*ACC MTR
// Temp*"/"GPU MTR Temp*", "NAND*", "gas gauge battery").
VTMacTemp VTMacClassifyTemp(NSString *product);
// Agent process kind from its name: 0 claude, 1 codex, 2 node, -1 none.
int VTMacAgentKind(const char *comm, size_t len);
// Round to `digits` significant figures (rates; compresses better).
double VTMacSig(double v, int digits);
// IOReport energy counter -> joules by unit label (mJ, uJ, nJ; default mJ).
double VTMacEnergyJ(double v, NSString *unit);
// IOReport channels worth subscribing to.
BOOL VTMacWantChannel(NSString *name);

// One RTM_IFINFO2 message of sysctl NET_RT_IFLIST2.
typedef struct {
    uint32_t index, flags;
    uint64_t ibytes, obytes;
} VTMacRtEntry;
// Next RTM_IFINFO2 entry from *pos; NO at the end or on a malformed message.
BOOL VTMacRtNext(const uint8_t *buf, size_t len, size_t *pos, VTMacRtEntry *e);

@interface VTMacCollector : NSObject <VTCollector>
// Per-phase thread CPU time accumulated since profiling was (re)enabled,
// in the order bench-sample prints them; names match Zig's prof_names.
@property(class, nonatomic, readonly) NSArray<NSString *> *profileNames;
@property(nonatomic, readonly) NSArray<NSNumber *> *profileNs;
@end

NS_ASSUME_NONNULL_END

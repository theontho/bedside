// Intel/AMD RAPL package and core power (Linux): the powercap files when they
// are readable, else the vitals-rapl helper (cap_dac_read_search) over a pipe.
// Helper protocol (docs/PROTOCOL.md): it prints "<pkg_uj>\n" at start; each
// "z\n" request is answered with "<pkg_uj> <core_uj> <pkg_max_uj>
// <core_max_uj>\n" ('-' when unknown); a legacy helper answers with the
// package counter only.
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

typedef NS_ENUM(int, VTRaplMode) { VTRaplNone, VTRaplDirect, VTRaplHelper };

@interface VTRapl : NSObject
@property(nonatomic, readonly) VTRaplMode mode;
@property(nonatomic, readonly) BOOL legacy;
// Why RAPL is unavailable ("" when it works).
@property(nonatomic, readonly, copy) NSString *problem;
// Counter wrap points (pkg, core) in microjoules; 0 when unknown.
@property(nonatomic) uint64_t maxPkg, maxCore;

// Probe powercap, else start the helper next to the binary or in /usr/local/bin.
- (instancetype)init;
// No RAPL until -tryHelper: succeeds (tests use a fake helper).
- (instancetype)initEmpty;
- (BOOL)tryHelper:(NSString *)path;
// Watts for (pkg, core) since the previous call; has[i] NO when unknown.
- (void)watts:(uint64_t)nowNs out:(double[_Nonnull 2])w has:(BOOL[_Nonnull 2])has;
// Testing: override the previous counter of zone i.
- (void)setPrevious:(int)zone value:(uint64_t)v;
// Stop the helper and close the files (also done on dealloc).
- (void)close;
@end

NS_ASSUME_NONNULL_END

// Terminal UI: btop-style (default) and classic views, fleet and jobs views.
#import "VTConfig.h"

NS_ASSUME_NONNULL_BEGIN

@interface VTTuiOptions : NSObject
@property(nonatomic, copy, nullable) NSString *dump; // "WxH": render one frame to stdout and exit
@property(nonatomic) BOOL dumpAnsi;                   // keep colors in the dump
@property(nonatomic) int zoom;                        // dump: zoom level (0 live .. 4 1mo)
@property(nonatomic) BOOL jobs;                       // dump/start in the jobs view
@property(nonatomic, copy, nullable) NSString *style; // "btop" | "classic" override
@property(nonatomic) BOOL fleet;                      // start in the fleet view
@property(nonatomic) int privacy;                     // --privacy 1|2
@property(nonatomic, copy, nullable) NSString *keys;  // dump: keys (and SGR mouse reports) applied first
@property(nonatomic) BOOL noMouse;                    // --no-mouse
@property(nonatomic) size_t scroll;                   // dump: --scroll N rows
@end

// --dump WxH as Zig parses it (at most 900x1000); NO when malformed.
BOOL VTParseDumpSize(NSString *spec, size_t *_Nullable w, size_t *_Nullable h);

int VTTuiMain(VTConfig *cfg, NSString *_Nullable host, VTTuiOptions *opts);

NS_ASSUME_NONNULL_END

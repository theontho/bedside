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
@end

int VTTuiMain(VTConfig *cfg, NSString *_Nullable host, VTTuiOptions *opts);

NS_ASSUME_NONNULL_END

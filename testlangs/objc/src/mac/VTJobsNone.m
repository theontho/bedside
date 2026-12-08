// Job tracking is Linux-only (cgroups); this is the macOS stand-in.
#import "VTJobs.h"

@implementation VTJobTracker

+ (instancetype)trackerWithConfig:(VTConfig *)cfg collector:(id<VTCollector>)col {
    return nil;
}

- (void)tick:(int64_t)now collector:(id<VTCollector>)col {
}

- (void)appendJSON:(NSMutableData *)out since:(int64_t)since {
    [out vt_cstr:"{\"live\":[],\"done\":[]}"];
}

- (VTResult *)seriesForKey:(NSData *)key {
    return nil;
}

+ (void)bench:(VTConfig *)cfg iterations:(int)n {
    VTErr(@"vitals: job tracking needs Linux\n");
}

@end

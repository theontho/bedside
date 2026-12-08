// TUI jobs view: live agent-coord jobs plus jobs that ended in the last 24 h,
// from the daemon's 'j' request every 2 s (jobsview.zig).
#import "VTProto.h"
#import "VTTerm.h"

NS_ASSUME_NONNULL_BEGIN

#define JOBS_MAX_ROWS 48

// One job row of the 'J' answer.
@interface VTJobsViewRow : NSObject {
  @public
    double wall, res_cores, res_mem, cores_now, cores_avg, cores_p95, mem_now, mem_peak, vram, vram_peak, sm, sm_avg,
        watts, e_wh, end;
    float spark[60]; // NaN = missing
}
@property(nonatomic, copy) NSString *lease, *label, *as, *locks;
@end

@interface VTJobsView : NSObject {
  @public
    uint64_t last_req_ns;
    int64_t cached_at; // when a restored answer was saved; 0 when fresh
    double price;      // vnil() when unknown
    BOOL macos;        // jobs are process trees: measured energy, no pressure or per-process GPU
    BOOL off;          // the daemon's config turns job tracking off (info jobs=0)
    // the answer says agent-coord's state.json is missing (agent_coord false;
    // an older daemon does not say, and counts as found)
    BOOL noAgentCoord;
}
@property(nonatomic, readonly) NSArray<VTJobsViewRow *> *live, *done;
@property(nonatomic, readonly) BOOL have;
@property(nonatomic, readonly, nullable) NSData *raw; // last answer as received (the host cache keeps it)
@property(nonatomic, copy) NSString *currency;
- (void)maybeRequest:(VTConnection *)conn;
- (void)onJobs:(const uint8_t *)payload length:(size_t)n;
- (void)restore:(NSData *)payload saved:(int64_t)saved;
- (void)reset;
// Hand the raw answer to the cache and forget it here.
- (nullable NSData *)takeRaw;
// tracked: -1 unknown (info not here yet), 0 untracked host, 1 tracked
- (void)draw:(VTScreen *)s host:(const char *)host connected:(BOOL)connected tracked:(int)tracked;
@end

NS_ASSUME_NONNULL_END

// Per-job tracking (Linux, agent-coord cgroups) and the job files shared by
// every platform's reports (docs/FORMAT.md, "Job files").
#import "VTCollect.h"
#import "VTConfig.h"
#import "VTStore.h"

NS_ASSUME_NONNULL_BEGIN

#define VT_JOBS_INTERVAL 2
#define VT_JOBS_BLOCK_SLOTS 150
#define VT_JOBS_NSERIES 11
extern const char *const VTJobsSeriesNames[VT_JOBS_NSERIES];
extern const uint32_t VTJobsSeriesScales[VT_JOBS_NSERIES];

// "YYYY-MM" (UTC) of ts.
NSString *VTMonthName(int64_t ts);
int64_t VTMonthStart(int64_t y, int64_t m); // UTC epoch seconds of y-m-01
// Append summary objects (comma-separated) of jobs ended at or after `since`.
void VTAppendSummaries(NSString *dir, int64_t since, NSMutableData *out);
// One .vjs block payload (frame it with u32 len, u32 crc32).
void VTJobsEncodeBlock(NSMutableData *p, VTScratch *scratch, NSString *lease, NSString *unit, int64_t start,
                       int32_t block[VT_JOBS_NSERIES][VT_JOBS_BLOCK_SLOTS]);
// Every block of job `key` (lease id or unit) in dir as a result (tier "job",
// at most ~4000 buckets).
VTResult *VTJobsReadSeries(NSString *dir, NSData *key, int64_t startHint);
// The text of the top-level "leases": [...] array of agent-coord's state.json.
NSData *_Nullable VTJobsLeasesSlice(NSData *stateJSON);

// The job tracker; +trackerWithConfig: returns nil when job tracking is
// unsupported here (macOS) or fails to start.
@interface VTJobTracker : NSObject
+ (nullable instancetype)trackerWithConfig:(VTConfig *)cfg collector:(id<VTCollector>)col;
- (void)tick:(int64_t)now collector:(id<VTCollector>)col;
// {"live":[...],"done":[...]}
- (void)appendJSON:(NSMutableData *)out since:(int64_t)since;
// The series of the job named by key (tier "job"); nil when unknown.
- (nullable VTResult *)seriesForKey:(NSData *)key;
+ (void)bench:(VTConfig *)cfg iterations:(int)n;
@end

NS_ASSUME_NONNULL_END

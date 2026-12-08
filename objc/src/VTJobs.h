// Per-job tracking (agent-coord leases: Linux cgroups, macOS process trees)
// and the job files shared by every platform's reports (docs/FORMAT.md, "Job
// files").
#import "VTCollect.h"
#import "VTConfig.h"
#import "VTStore.h"

NS_ASSUME_NONNULL_BEGIN

// job tracking is off in the daemon's config
#define VT_JOBS_MSG_OFF "job tracking is off on this host (jobs = false in its vitals config)"
// the daemon predates job tracking on this OS (no `jobs` info key)
#define VT_JOBS_MSG_OLD "this host's vitals daemon does not track agent-coord jobs (an older version)"
// no agent-coord state on the host: agent-coord is optional
#define VT_JOBS_MSG_NO_AGENT_COORD "agent-coord not found on this host (no state.json): no jobs to track"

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

// ------------------------------------------------------------ process trees (VTJobsTree.m)

/* One process of the system process table (macOS KERN_PROC_ALL). */
typedef struct {
    int32_t pid, ppid;
    uint64_t start_us;
} VTProcEntry;

/* Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and
 * of its reaped children), disk bytes, energy nJ, and its footprint now. */
typedef struct {
    uint64_t u, s, cu, cs, rd, wr, e, mem;
    bool has_e;
} VTProcUsage;

typedef struct {
    int32_t pid, ppid;
    uint64_t start_us;
    VTProcUsage use;
    /* CPU already counted for vanished children that the parent's reaped
     * child time has not absorbed yet */
    uint64_t cred_u, cred_s;
    bool read_ok;
} VTTreeMember;

#define VT_TREE_MAX_MEMBERS 4096

/* A lease's process tree: its members at the last tick and monotonic totals.
 * CPU is exact for processes reaped inside the tree: a vanished member's last
 * counted time becomes a credit of its parent that offsets the jump of the
 * parent's child time when it reaps it. Disk bytes and energy are own
 * counters only: a child's activity after its last sample (and all of a child
 * that lived less than one 2 s tick) is not counted. Processes that leave the
 * tree (reparented to launchd) stop counting. */
typedef struct {
    VTTreeMember *_Nullable members, *_Nullable next;
    size_t nmembers, nnext, cap_members, cap_next;
    uint64_t u, s, rd, wr, e, mem;
    bool has_e;
} VTProcTree;

/* Reads a process's counters; false when it cannot be read. */
typedef bool (*VTProcReaderFn)(void *_Nullable ctx, int32_t pid, VTProcUsage *out);

/* Walk the tree of root in procs (sorted by ppid, then pid) and add what its
 * members used since the last call. False: the root is gone (or its pid now
 * names another process). */
bool vt_proc_tree_sample(VTProcTree *t, const VTProcEntry *_Nullable procs, size_t n, int32_t root, uint64_t root_start_us,
                      VTProcReaderFn read, void *_Nullable ctx);
void vt_proc_tree_free(VTProcTree *t);
void vt_proc_entries_sort(VTProcEntry *_Nullable p, size_t n); /* by ppid, then pid */

// The job tracker (Linux cgroups, macOS process trees); +trackerWithConfig:
// returns nil when job tracking fails to start.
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

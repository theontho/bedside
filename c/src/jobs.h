/* Per-job tracking (agent-coord leases: Linux cgroups, macOS process trees)
 * and the job files shared by every platform's reports (docs/FORMAT.md,
 * "Job files"). */
#ifndef VITALS_JOBS_H
#define VITALS_JOBS_H

#include "collect.h"
#include "config.h"
#include "store.h"

/* job tracking is off in the daemon's config */
#define JOBS_MSG_OFF "job tracking is off on this host (jobs = false in its vitals config)"
/* the daemon predates job tracking on this OS (no `jobs` info key) */
#define JOBS_MSG_OLD "this host's vitals daemon does not track agent-coord jobs (an older version)"
/* no agent-coord state on the host: agent-coord is optional */
#define JOBS_MSG_NO_AGENT_COORD "agent-coord not found on this host (no state.json): no jobs to track"

#define JOBS_INTERVAL 2
#define JOBS_BLOCK_SLOTS 150

/* "YYYY-MM" (UTC) of ts into buf[8]. */
void month_name(int64_t ts, char buf[8]);
/* Append summary objects (comma-separated) ended at or after `since`. */
void append_summaries(const char *dir, int64_t since, buf_t *out);

/* ------------------------------------------------------------ job files (jobs_files.c) */

#define JOBS_NSERIES 11
extern const char *const jobs_series_names[JOBS_NSERIES];
extern const uint32_t jobs_series_scales[JOBS_NSERIES];

/* The text of the top-level "leases": [...] array of agent-coord's state.json. */
bool jobs_leases_slice(const char *data, size_t len, str_t *out);
/* One .vjs block payload (frame it with u32 len, u32 crc32). */
void jobs_encode_block(buf_t *p, scratch_t *scratch, const char *lease, const char *unit, int64_t start,
                       int32_t block[JOBS_NSERIES][JOBS_BLOCK_SLOTS]);
/* Every block of job `key` (lease id or unit) in dir into res (tier "job"). */
void jobs_read_series(const char *dir, str_t key, int64_t start_hint, result_t *res);
/* Add raw slots (MISSING or INT32_MIN = absent) to series si of r. */
void jobs_add_raw64(result_t *r, size_t si, int64_t start, uint32_t interval, const int64_t *vals, size_t n,
                    uint32_t scale);
int64_t jobs_month_start(int64_t y, int64_t m); /* UTC epoch seconds of y-m-01 */

/* ------------------------------------------------------------ process trees (jobs_tree.c) */

/* One process of the system process table (macOS KERN_PROC_ALL). */
typedef struct {
    int32_t pid, ppid;
    uint64_t start_us;
} proc_entry_t;

/* Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and
 * of its reaped children), disk bytes, energy nJ, and its footprint now. */
typedef struct {
    uint64_t u, s, cu, cs, rd, wr, e, mem;
    bool has_e;
} proc_usage_t;

typedef struct {
    int32_t pid, ppid;
    uint64_t start_us;
    proc_usage_t use;
    /* CPU already counted for vanished children that the parent's reaped
     * child time has not absorbed yet */
    uint64_t cred_u, cred_s;
    bool read_ok;
} tree_member_t;

#define TREE_MAX_MEMBERS 4096

/* A lease's process tree: its members at the last tick and monotonic totals.
 * CPU is exact for processes reaped inside the tree: a vanished member's last
 * counted time becomes a credit of its parent that offsets the jump of the
 * parent's child time when it reaps it. Disk bytes and energy are own
 * counters only: a child's activity after its last sample (and all of a child
 * that lived less than one 2 s tick) is not counted. Processes that leave the
 * tree (reparented to launchd) stop counting. */
typedef struct {
    tree_member_t *members, *next;
    size_t nmembers, nnext, cap_members, cap_next;
    uint64_t u, s, rd, wr, e, mem;
    bool has_e;
} proc_tree_t;

/* Reads a process's counters; false when it cannot be read. */
typedef bool (*proc_reader_fn)(void *ctx, int32_t pid, proc_usage_t *out);

/* Walk the tree of root in procs (sorted by ppid, then pid) and add what its
 * members used since the last call. False: the root is gone (or its pid now
 * names another process). */
bool proc_tree_sample(proc_tree_t *t, const proc_entry_t *procs, size_t n, int32_t root, uint64_t root_start_us,
                      proc_reader_fn read, void *ctx);
void proc_tree_free(proc_tree_t *t);
void proc_entries_sort(proc_entry_t *p, size_t n); /* by ppid, then pid */

/* ------------------------------------------------------------ tracker (Linux, macOS) */

typedef struct tracker tracker_t;

/* NULL when job tracking is unsupported here or fails to start. */
tracker_t *tracker_new(config_t *cfg, collector_t *col);
void tracker_free(tracker_t *t);
void tracker_tick(tracker_t *t, int64_t now, collector_t *col);
void tracker_json(tracker_t *t, buf_t *out, int64_t since);
/* Fill res (tier "job") with the series of the job named by key; 0 or -1. */
int tracker_series(tracker_t *t, str_t key, result_t *res);
/* Development: per-phase timing of tracker_tick. */
void tracker_bench(config_t *cfg, int n);

#endif

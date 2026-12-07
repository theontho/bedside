/* Per-job tracking (Linux, agent-coord cgroups) and the job files shared by
 * every platform's reports (docs/FORMAT.md, "Job files"). */
#ifndef VITALS_JOBS_H
#define VITALS_JOBS_H

#include "collect.h"
#include "config.h"
#include "store.h"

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

/* ------------------------------------------------------------ tracker (Linux) */

typedef struct tracker tracker_t;

/* NULL when job tracking is unsupported here (macOS) or fails to start. */
tracker_t *tracker_new(config_t *cfg, collector_t *col);
void tracker_free(tracker_t *t);
void tracker_tick(tracker_t *t, int64_t now, collector_t *col);
void tracker_json(tracker_t *t, buf_t *out, int64_t since);
/* Fill res (tier "job") with the series of the job named by key; 0 or -1. */
int tracker_series(tracker_t *t, str_t key, result_t *res);
/* Development: per-phase timing of tracker_tick. */
void tracker_bench(config_t *cfg, int n);

#endif

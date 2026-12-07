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

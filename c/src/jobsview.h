/* TUI jobs view: live agent-coord jobs plus jobs that ended in the last
 * 24 h, from the daemon's 'j' request every 2 s (jobsview.zig). */
#ifndef VITALS_JOBSVIEW_H
#define VITALS_JOBSVIEW_H

#include "json.h"
#include "proto.h"
#include "term.h"

#define JOBS_MAX_ROWS 48

typedef struct {
    const char *lease, *label, *as, *locks;
    double wall, res_cores, res_mem, cores_now, cores_avg, cores_p95, mem_now, mem_peak, vram, vram_peak, sm, sm_avg,
        watts, e_wh, end;
    float spark[60]; /* NaN = missing */
} jrow_t;

typedef struct {
    jval_t root;
    bool have_root;
    uint64_t last_req_ns;
    jrow_t live[JOBS_MAX_ROWS];
    size_t n_live;
    jrow_t done[JOBS_MAX_ROWS];
    size_t n_done;
    bool have;
    buf_t raw;         /* last answer as received (the host cache keeps a copy) */
    int64_t cached_at; /* when a restored answer was saved; 0 when fresh */
    double price;      /* nil when unknown */
    const char *currency;
    bool macos; /* jobs are process trees: measured energy, no pressure or per-process GPU */
    bool off;   /* the daemon's config turns job tracking off (info jobs=0) */
    /* the answer says agent-coord's state.json is missing (agent_coord false;
     * an older daemon does not say, and counts as found) */
    bool no_agent_coord;
} jobsview_t;

void jobs_init(jobsview_t *v);
void jobs_free(jobsview_t *v);
void jobs_maybe_request(jobsview_t *v, conn_t *cn);
void jobs_on_jobs(jobsview_t *v, const uint8_t *payload, size_t n);
void jobs_restore(jobsview_t *v, const uint8_t *payload, size_t n, int64_t saved);
void jobs_reset(jobsview_t *v);
/* tracked: -1 unknown (info not here yet), 0 untracked host, 1 tracked */
void jobs_draw(jobsview_t *v, screen_t *s, const char *host, bool connected, int tracked);

#endif

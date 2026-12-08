/* Job tracking is Linux-only (cgroups); these are the macOS stand-ins. */
#ifndef __linux__
#include "jobs.h"

tracker_t *tracker_new(config_t *cfg, collector_t *col) {
    (void)cfg;
    (void)col;
    return NULL;
}
void tracker_free(tracker_t *t) { (void)t; }
void tracker_tick(tracker_t *t, int64_t now, collector_t *col) {
    (void)t;
    (void)now;
    (void)col;
}
void tracker_json(tracker_t *t, buf_t *out, int64_t since) {
    (void)t;
    (void)since;
    buf_cstr(out, "{\"live\":[],\"done\":[]}");
}
int tracker_series(tracker_t *t, str_t key, result_t *res) {
    (void)t;
    (void)key;
    (void)res;
    return -1;
}
void tracker_bench(config_t *cfg, int n) {
    (void)cfg;
    (void)n;
    eprint("vitals: job tracking needs Linux\n");
}
#endif

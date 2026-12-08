/* vitals summary | jobs | export, and the data source they share (daemon,
 * else the local chunk files). */
#ifndef VITALS_REPORT_H
#define VITALS_REPORT_H

#include "config.h"
#include "energy.h"
#include "proto.h"

typedef struct {
    config_t *cfg;
    conn_t conn;
    bool has_conn;
    char *info;     /* key=value lines */
    char **names;   /* series names (NUL-terminated copies) */
    size_t *name_lens;
    size_t nnames;
    uint32_t interval;
    char *label;
    const char *err; /* why the last source_query failed ("BadRange", ...), or NULL */
} source_t;

/* 0, or -1 (connect failure with --host, already reported). */
int source_open(source_t *s, config_t *cfg, const char *host_arg);
void source_close(source_t *s);
const char *source_get(const source_t *s, const char *key);
bool source_num(const source_t *s, const char *key, double *out);
eparams_t source_params(const source_t *s);
/* Query buckets into f; `own` keeps the payload alive. 0 or -1. */
int source_query(source_t *s, const str_t *names, size_t n, int64_t start, int64_t end, uint32_t step, rframe_t *f, buf_t *own);
/* Look a series up in a frame at bucket i (for energy_wall). */
typedef struct {
    rframe_t *f;
    size_t i;
} frame_look_t;
bool frame_look(void *ctx, const char *name, double *out);

int cmd_summary(config_t *cfg, const char *host, const char *since, bool json);
int cmd_jobs(config_t *cfg, const char *host, const char *since, const char *by, bool json);
int cmd_export(config_t *cfg, const char *host, const char *since, const char *until, const char *step, const char *metrics,
               bool wall);

uint32_t pick_step(uint32_t interval, int64_t span, size_t cap);

#endif

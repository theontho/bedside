/* Whole-machine ("wall") power from recorded series; shared by the TUI cost
 * line, summary and export. Rules, in order: p.wall (plug), p.sys (battery
 * controller), else (measured parts + baseline) / psu_efficiency. */
#ifndef VITALS_ENERGY_H
#define VITALS_ENERGY_H

#include "util.h"

typedef enum { M_PLUG, M_SYSTEM, M_ESTIMATE } method_t;

typedef struct {
    double baseline_watts, psu_efficiency;
} eparams_t;

/* Returns true and sets *out when `name` has a value. */
typedef bool (*look_fn)(void *ctx, const char *name, double *out);

bool energy_wall(look_fn look, void *ctx, char *const *names, size_t nnames, eparams_t p, double *w, method_t *m);
bool is_gpu_power(const char *n);
/* The series energy_wall may read, from `names` (pointers are copied). */
size_t energy_inputs(char *const *names, size_t n, const char **out);
const char *method_text(method_t m);
const char *method_tag(method_t m);

#endif

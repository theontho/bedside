/* Series registry, samples and naming conventions (units, thresholds). */
#ifndef VITALS_SERIES_H
#define VITALS_SERIES_H

#include "util.h"

typedef struct {
    char *name; /* NUL-terminated copy; may contain NUL when read from disk */
    size_t len;
    uint32_t scale;
} series_t;

typedef struct {
    series_t *list;
    size_t n, cap;
    uint32_t generation; /* bumped whenever a series is added */
} registry_t;

void reg_free(registry_t *r);
int reg_findn(const registry_t *r, const char *name, size_t len); /* id or -1 */
static inline int reg_find(const registry_t *r, const char *name) {
    size_t n = 0;
    while (name[n]) n++;
    return reg_findn(r, name, n);
}
uint32_t reg_addn(registry_t *r, const char *name, size_t len, uint32_t scale);
uint32_t reg_add(registry_t *r, const char *name, uint32_t scale);
uint32_t reg_addf(registry_t *r, uint32_t scale, const char *fmt, ...) PRINTF(3, 4);

/* One value per registry id (MISSING when not measured). */
typedef struct {
    int64_t t;
    int64_t *vals;
    size_t n, cap;
} sample_t;

void sample_reset(sample_t *s, size_t n, int64_t t);
void sample_set(sample_t *s, uint32_t id, int64_t v);
/* stored = round(v * scale), clamped to +-2e9; non-finite values are skipped. */
void sample_setf(sample_t *s, uint32_t id, uint32_t scale, double v);
int64_t sample_get(const sample_t *s, uint32_t id);
void sample_free(sample_t *s);

typedef enum { U_PCT, U_MIB, U_KIBPS, U_WATTS, U_CELSIUS, U_COUNT, U_MHZ, U_LOAD, U_RATIO, U_MBYTES, U_RPM, U_NONE } unit_t;
unit_t unit_of(const char *name);
const char *unit_suffix(unit_t u);
/* Default "% time above" threshold for summary; false when none. */
bool default_threshold(const char *name, double *out);

#endif

/* Intel/AMD RAPL package and core power (Linux): the powercap files when they
 * are readable, else the vitals-rapl helper (cap_dac_read_search) over a pipe.
 * Helper protocol: it prints "<pkg_uj>\n" at start; each "z\n" request is
 * answered with "<pkg_uj> <core_uj> <pkg_max_uj> <core_max_uj>\n" ('-' when
 * unknown); a legacy helper answers with the package counter only. */
#ifndef VITALS_RAPL_H
#define VITALS_RAPL_H

#include <sys/types.h>

#include "util.h"

typedef enum { RAPL_NONE, RAPL_DIRECT, RAPL_HELPER } rapl_mode_t;

typedef struct {
    rapl_mode_t mode;
    int fds[2];
    uint64_t max[2];
    pid_t pid;
    int to, from;
    bool legacy;
    bool has_prev[2];
    uint64_t prev[2];
    uint64_t prev_ns;
    const char *problem; /* static text, "" when none */
} rapl_t;

void rapl_init(rapl_t *r);
void rapl_free(rapl_t *r);
/* Watts for (pkg, core) since the previous call; has[i] false when unknown. */
void rapl_watts(rapl_t *r, uint64_t now_ns, double w[2], bool has[2]);
/* Start a helper at path (tests use a fake one); true on success. */
bool rapl_try_helper(rapl_t *r, const char *path);

#endif

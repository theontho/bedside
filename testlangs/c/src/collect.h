/* Platform collector interface (collect_macos.c, collect_linux.c). */
#ifndef VITALS_COLLECT_H
#define VITALS_COLLECT_H

#include "series.h"

typedef struct collector collector_t;

/* Registers the series it knows at start; may add more while sampling. */
collector_t *collector_new(registry_t *reg);
void collector_free(collector_t *c);
/* Fill s (indexed by registry id) with one sample. */
int collector_sample(collector_t *c, sample_t *s);
/* Append host description lines (cpu=, cores=, gpu.*, if.*, fs.*, ...). */
void collector_info(collector_t *c, buf_t *out);
/* Sensor rows for the sensors panel (docs/PROTOCOL.md, `N`). */
void collector_sensor_list(collector_t *c, buf_t *out, const sample_t *s);
/* Development: print per-phase timing collected over n samples. */
void collector_profile(collector_t *c, bool enable, size_t n);

#endif

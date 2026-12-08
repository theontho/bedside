/* Optional smart plug (Shelly Gen2+/Gen1, Tasmota): wall power as p.wall,
 * polled by a background thread. */
#ifndef VITALS_PLUG_H
#define VITALS_PLUG_H

#include "config.h"
#include "series.h"

typedef enum { PLUG_SHELLY, PLUG_SHELLY1, PLUG_TASMOTA } plug_kind_t;
typedef struct plug plug_t;

plug_t *plug_new(const plug_cfg_t *cfg, registry_t *reg); /* NULL on a bad URL */
void plug_sample(plug_t *p, sample_t *s);
void plug_free(plug_t *p);
/* Power in watts from the plug's JSON; false when absent or implausible. */
bool plug_parse_power(plug_kind_t kind, const char *body, size_t len, double *out);

#endif

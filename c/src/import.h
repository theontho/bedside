/* vitals import-host-telemetry (port of import.zig): host-telemetry
 * archives (.jsonl / .jsonl.xz) into the data files. */
#ifndef VITALS_IMPORT_H
#define VITALS_IMPORT_H

#include "config.h"

int cmd_import_host_telemetry(config_t *cfg, const char *dir);

#endif

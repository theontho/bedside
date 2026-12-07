#ifndef VITALS_STATUS_H
#define VITALS_STATUS_H

#include "config.h"

int cmd_status(config_t *cfg);
/* Verify every chunk (CRC, header, every column); returns the bad count. */
size_t cmd_fsck(config_t *cfg);
int cmd_chunk_stats(const char *path);

#endif

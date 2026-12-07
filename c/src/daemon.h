#ifndef VITALS_DAEMON_H
#define VITALS_DAEMON_H

#include "config.h"

int daemon_main(config_t *cfg);
void install_signals(void);
bool daemon_stopping(void);
#include "util.h"
/* daemon.checkQuery: NULL, "BadRange" or "TooLarge" */
const char *check_query(int64_t start, int64_t stop, uint32_t step, const str_t *names, size_t n);

#endif

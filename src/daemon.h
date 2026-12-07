#ifndef VITALS_DAEMON_H
#define VITALS_DAEMON_H

#include "config.h"

int daemon_main(config_t *cfg);
void install_signals(void);
bool daemon_stopping(void);

#endif

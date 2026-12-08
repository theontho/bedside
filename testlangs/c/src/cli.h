#ifndef VITALS_CLI_H
#define VITALS_CLI_H

#include "util.h"

/* The positional words of list (command, then its arguments), skipping
 * options and their values; -1 (index in *bad) for an unknown option. */
int split_args(char **list, int n, const char **out, int cap, int *bad);

#endif

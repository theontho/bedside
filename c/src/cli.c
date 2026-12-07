/* Command-line splitting shared by main and the tests. */
#include "cli.h"

#include <string.h>

static const char *const with_value[] = {"--by", "--config", "--data", "--dump", "--dump-ansi", "--host",
                                         "--interval", "--keys", "--listen", "--metrics", "--since", "--sleep-ms",
                                         "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom",
                                         "-n", "--out", "--seed", "--from"};
static const char *const flags[] = {"--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse"};

/* The positional words of list (command, then its arguments), skipping
 * options and their values; -1 (index in *bad) for an option that is not
 * known. Extra positionals past cap are dropped. */
int split_args(char **list, int n, const char **out, int cap, int *bad) {
    int np = 0;
    for (int i = 0; i < n; i++) {
        const char *x = list[i];
        if (strlen(x) < 2 || x[0] != '-') {
            if (np < cap) out[np++] = x;
            continue;
        }
        const char *eq = strchr(x, '=');
        size_t nl = eq ? (size_t)(eq - x) : strlen(x);
        bool known = false;
        for (size_t k = 0; k < ARRAY_LEN(with_value); k++)
            if (strlen(with_value[k]) == nl && !strncmp(with_value[k], x, nl)) {
                known = true;
                if (!eq) i++; /* skip its value */
            }
        for (size_t k = 0; k < ARRAY_LEN(flags); k++)
            if (!strcmp(flags[k], x)) known = true;
        if (!known) {
            *bad = i;
            return -1;
        }
    }
    return np;
}

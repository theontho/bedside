/* ~/.config/vitals-c/config.toml: the same small TOML subset as vitals (Zig). */
#ifndef VITALS_CONFIG_H
#define VITALS_CONFIG_H

#include "store.h"

typedef struct {
    char *name, *addr;
} host_t;

typedef struct {
    char *kind, *url;
    uint32_t channel, interval;
} plug_cfg_t;

typedef struct {
    char *data_dir, *socket;
    uint32_t interval, fsync_seconds;
    bool has_price;
    double price_per_kwh;
    char *currency;
    double baseline_watts, psu_efficiency;
    tiers_t tiers;
    int64_t jobs_retention;
    strv_t listen;
    host_t *hosts;
    size_t nhosts;
    plug_cfg_t plug;
    char *agent_coord_dir, *cgroup_root;
    bool jobs;
    bool mouse; /* TUI mouse reporting */
    char *proc_args; /* [api] proc_args: local, all or none */
    char *style, *mem_graphs, *btop_theme;
    int64_t cache_ttl;
} config_t;

void config_defaults(config_t *c);
/* Load from path (or the default location; a missing default file = defaults).
 * 0, or -1 after printing an error. */
int config_load(config_t *c, const char *path);
int config_apply(config_t *c, const char *text);
void config_finish(config_t *c); /* fill derived paths */
void config_free(config_t *c);
char *default_socket(const char *data_dir);

#endif

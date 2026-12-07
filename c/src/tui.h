/* Terminal UI: btop-style (default) and classic views, fleet and jobs views. */
#ifndef VITALS_TUI_H
#define VITALS_TUI_H

#include "config.h"

typedef struct {
    const char *dump;   /* "WxH": render one frame to stdout and exit */
    bool dump_ansi;     /* keep colors in the dump */
    int zoom;           /* dump: zoom level (0 live .. 4 1mo) */
    bool jobs;          /* dump/start in the jobs view */
    const char *style;  /* "btop" | "classic" override */
    bool fleet;         /* start in the fleet view */
    int privacy;        /* --privacy: 0 off, 1 names, 2 names and hardware */
} tui_opts_t;

int tui_main(config_t *cfg, const char *host, const tui_opts_t *opts);

#endif

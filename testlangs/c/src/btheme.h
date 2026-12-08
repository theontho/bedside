/* Colours and options for the btop-style view, read from the user's btop
 * setup (btheme.zig): btop.conf names a theme (color_theme), and theme files
 * hold theme[key]="#rrggbb" lines. "Default" is btop's built-in palette. */
#ifndef VITALS_BTHEME_H
#define VITALS_BTHEME_H

#include "graph.h"

typedef struct {
    ink_t main_bg, main_fg, title, hi_fg, inactive_fg, graph_text, meter_bg, div_line;
    ink_t cpu_box, mem_box, net_box, proc_box;
    grad_t temp, cpu, free, cached, available, used, download, upload, process;
} theme_t;

/* btop.conf options this view follows */
typedef struct {
    bool background, rounded, single_graph, invert_lower, coretemp, cpu_freq, battery, battery_watts, net_sync,
        swap_disk, io_stat, uptime;
    uint32_t update_ms;
} bopts_t;

extern const theme_t default_theme;
extern theme_t btheme_cur;
extern bopts_t btheme_opts;
extern char btheme_source[512];

bopts_t bopts_default(void);
/* "#rrggbb", "#gg" (grey) or "r g b"; false for anything else. */
bool btheme_parse_color(const char *v, size_t n, ink_t *out);
void btheme_parse_theme(theme_t *t, const char *text, size_t len);
/* Fills o; returns color_theme (in a static buffer) or NULL. */
const char *btheme_parse_conf(bopts_t *o, const char *text, size_t len);
/* Load btop.conf and its theme; override (config btop_theme) wins when set. */
void btheme_load(const char *override);

#endif

/* btop-style view of the TUI (btop.zig): rounded boxes with titles in the
 * border, a braille CPU graph (GPU totals mirrored below) beside per-core
 * rows, memory, disks, network and power. The layout depends on the
 * terminal size only, so boxes never move between frames. */
#ifndef VITALS_BTOP_H
#define VITALS_BTOP_H

#include <stdbool.h>
#include <stddef.h>

#include "graph.h"

typedef struct {
    size_t x, y, w, h;
} rect_t;

typedef enum { K_WIDE, K_MEDIUM, K_NARROW, K_STRIP, K_TICKER } bkind_t;

typedef struct {
    bkind_t kind;
    rect_t cpu, mem, disks, net, gpu, power;
    size_t footer_y;
} bplan_t;

#define BARE_BELOW 40

bplan_t btop_plan(size_t w, size_t h, bool has_gpu, bool has_power);
const char *rate_str(char *buf, size_t cap, double bps);
double nice_rate(double max);
const char *uptime_str(char *buf, size_t cap, long long secs);
const char *mbps(char *buf, size_t cap, double bps);
/* braille stacked area chart of srcs (bottom first) inside r */
void btop_stacked_graph(screen_t *s, rect_t r, const src_t *srcs, size_t ns, const ink_t *inks, double top);

#endif

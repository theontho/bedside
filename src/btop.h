/* btop-style view of the TUI (btop.zig): rounded boxes with titles in the
 * border, a braille CPU graph (GPU totals mirrored below) beside per-core
 * rows, memory, disks, network and power. The layout depends on the
 * terminal size only, so boxes never move between frames. */
#ifndef VITALS_BTOP_H
#define VITALS_BTOP_H

#include <stdbool.h>
#include <stddef.h>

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

#endif

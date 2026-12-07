// btop-style view of the TUI (btop.zig): rounded boxes with titles in the
// border, a braille CPU graph (GPU totals mirrored below) beside per-core
// rows, memory, disks, network and power. The layout depends on the terminal
// size only, so boxes never move between frames.
#import "VTTuiApp.h"

NS_ASSUME_NONNULL_BEGIN

typedef struct {
    size_t x, y, w, h;
} VTRect;

typedef enum { K_WIDE, K_MEDIUM, K_NARROW, K_STRIP, K_TICKER } VTBKind;

typedef struct {
    VTBKind kind;
    VTRect cpu, mem, disks, net, gpu, power;
    size_t footer_y;
} VTBPlan;

#define BARE_BELOW 40

VTBPlan btop_plan(size_t w, size_t h, bool has_gpu, bool has_power);
const char *rate_str(char *buf, size_t cap, double bps);
double nice_rate(double max);
const char *uptime_str(char *buf, size_t cap, long long secs);
const char *mbps(char *buf, size_t cap, double bps);
// braille stacked area chart of srcs (bottom first) inside r
void btop_stacked_graph(VTScreen *s, VTRect r, const VTSrc *srcs, size_t ns, const VTInk *inks, double top);

NS_ASSUME_NONNULL_END

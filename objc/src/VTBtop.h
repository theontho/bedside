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
    // process and sensors boxes (h = 0 when absent or toggled off)
    VTRect procs, sensors;
    size_t footer_y;
} VTBPlan;

// Which boxes exist. flip is the `o` key: it turns the process and sensors
// boxes off where they are on by default (wide, narrow, strip) and on where
// they are off (medium, where they take the net and disks areas).
typedef struct {
    bool has_gpu, has_power, procs, sensors, flip;
} VTBPlanOpts;

#define BARE_BELOW 40

VTBPlan btop_plan(size_t w, size_t h, bool has_gpu, bool has_power);
VTBPlan btop_plan_with(size_t w, size_t h, VTBPlanOpts o);
// The kind of layout a size gets (the `o` key's meaning depends on it).
VTBKind btop_kind_of(size_t w, size_t h);
// The narrow plan as a page taller than avail rows; false when the boxes fit.
bool btop_tall_plan(size_t w, size_t avail, VTBPlanOpts o, VTBPlan *out);
const char *rate_str(char *buf, size_t cap, double bps);
double nice_rate(double max);
const char *uptime_str(char *buf, size_t cap, long long secs);
const char *mbps(char *buf, size_t cap, double bps);
// braille stacked area chart of srcs (bottom first) inside r
// The process box alone at r (for the unit tests).
void btop_proc_box(VTTuiApp *app, VTRect r);
void btop_stacked_graph(VTScreen *s, VTRect r, const VTSrc *srcs, size_t ns, const VTInk *inks, double top);

NS_ASSUME_NONNULL_END

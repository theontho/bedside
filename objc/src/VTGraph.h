// Braille graphs and gradient meters for the TUI (graph.zig). A braille cell
// holds 2x4 dots, so a graph of w x h cells shows 2w samples at 4h levels.
#import "VTTerm.h"

NS_ASSUME_NONNULL_BEGIN

// A three-stop colour gradient (start -> mid -> end), as in btop themes.
typedef struct {
    VTInk s, m, e;
} VTGrad;

VTInk grad_at(VTGrad g, double frac);
extern const VTGrad vt_default_grad;
#define GRAPH_BG ink_rgb(0x24, 0x26, 0x2b)
#define GRAPH_METER_BG ink_rgb(0x40, 0x40, 0x40)

uint32_t graph_cell(unsigned l, unsigned r, bool down);
// Dots (0 .. 4h) for v (NaN = missing) on a scale of top.
size_t graph_level(float v, double top, size_t h);
double nice_top(double max);

// ------------------------------------------------------------ history ring
#define HIST_N 600
typedef struct {
    float v[HIST_N];
    size_t head, len;
} VTHist;

void hist_push(VTHist *h, double x); // vnil() = missing
void hist_clear(VTHist *h);
float hist_at(const VTHist *h, size_t n, size_t i); // NaN = missing
float hist_max(const VTHist *h, size_t n);

// ------------------------------------------------------------ graph sources
// HIST: the last n of a ring. SLICE: the last n of an array (right-aligned,
// padded with missing). ZOOM: an array resampled to n (max per bin). MAX:
// the max over several sources.
typedef enum { SRC_NONE, SRC_HIST, SRC_SLICE, SRC_ZOOM, SRC_MAX } VTSrcKind;
typedef struct VTSrc {
    VTSrcKind kind;
    const VTHist *_Nullable h;
    const float *_Nullable z;
    size_t zn;
    const struct VTSrc *_Nullable subs;
    size_t nsubs;
} VTSrc;

float src_at(const VTSrc *s, size_t n, size_t i); // NaN = missing
double src_max(const VTSrc *s, size_t n);
static inline VTSrc src_none(void) { return (VTSrc){SRC_NONE, 0, 0, 0, 0, 0}; }
static inline VTSrc src_hist(const VTHist *h) { return (VTSrc){SRC_HIST, h, 0, 0, 0, 0}; }
static inline VTSrc src_slice(const float *z, size_t n) { return (VTSrc){SRC_SLICE, 0, z, n, 0, 0}; }
static inline VTSrc src_zoom(const float *z, size_t n) { return (VTSrc){SRC_ZOOM, 0, z, n, 0, 0}; }

typedef struct {
    double top;
    bool down;
    bool by_value; // colour each column at its value (mini graphs)
    VTGrad grad;
    bool background;
    bool has_baseline; // draw empty columns of a one-row graph as ⣀
    VTInk baseline;
} VTGOpts;

VTGOpts gopts(void);
void graph_draw(VTScreen *s, size_t x, size_t y, size_t w, size_t h, const VTSrc *src, const VTGOpts *o);

typedef struct {
    VTGrad grad;
    VTInk empty;
    bool reverse;
} VTMOpts;
VTMOpts mopts(void);
void graph_meter(VTScreen *s, size_t x, size_t y, size_t w, double pct, const VTMOpts *o);

NS_ASSUME_NONNULL_END

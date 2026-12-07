/* Braille graphs and gradient meters for the TUI (graph.zig). A braille cell
 * holds 2x4 dots, so a graph of w x h cells shows 2w samples at 4h levels. */
#ifndef VITALS_GRAPH_H
#define VITALS_GRAPH_H

#include "term.h"

/* A three-stop colour gradient (start -> mid -> end), as in btop themes. */
typedef struct {
    ink_t s, m, e;
} grad_t;

ink_t grad_at(grad_t g, double frac);
extern const grad_t default_grad;
#define GRAPH_BG ink_rgb(0x24, 0x26, 0x2b)
#define GRAPH_METER_BG ink_rgb(0x40, 0x40, 0x40)

uint32_t graph_cell(unsigned l, unsigned r, bool down);
/* Dots (0 .. 4h) for v (NaN = missing) on a scale of top. */
size_t graph_level(float v, double top, size_t h);
double nice_top(double max);

/* ------------------------------------------------------------ history ring */
#define HIST_N 600
typedef struct {
    float v[HIST_N];
    size_t head, len;
} hist_t;

void hist_push(hist_t *h, double x); /* nil = missing */
void hist_clear(hist_t *h);
float hist_at(const hist_t *h, size_t n, size_t i); /* NaN = missing */
float hist_max(const hist_t *h, size_t n);

/* ------------------------------------------------------------ graph sources
 * HIST: the last n of a ring. SLICE: the last n of an array (right-aligned,
 * padded with missing). ZOOM: an array resampled to n (max per bin). MAX:
 * the max over several sources. */
typedef enum { SRC_NONE, SRC_HIST, SRC_SLICE, SRC_ZOOM, SRC_MAX } src_kind_t;
typedef struct src {
    src_kind_t kind;
    const hist_t *h;
    const float *z;
    size_t zn;
    const struct src *subs;
    size_t nsubs;
} src_t;

float src_at(const src_t *s, size_t n, size_t i); /* NaN = missing */
double src_max(const src_t *s, size_t n);
static inline src_t src_none(void) { return (src_t){SRC_NONE, 0, 0, 0, 0, 0}; }
static inline src_t src_hist(const hist_t *h) { return (src_t){SRC_HIST, h, 0, 0, 0, 0}; }
static inline src_t src_slice(const float *z, size_t n) { return (src_t){SRC_SLICE, 0, z, n, 0, 0}; }
static inline src_t src_zoom(const float *z, size_t n) { return (src_t){SRC_ZOOM, 0, z, n, 0, 0}; }

typedef struct {
    double top;
    bool down;
    bool by_value; /* colour each column at its value (mini graphs) */
    grad_t grad;
    bool background;
    bool has_baseline; /* draw empty columns of a one-row graph as ⣀ */
    ink_t baseline;
} gopts_t;

gopts_t gopts(void);
void graph_draw(screen_t *s, size_t x, size_t y, size_t w, size_t h, const src_t *src, const gopts_t *o);

typedef struct {
    grad_t grad;
    ink_t empty;
    bool reverse;
} mopts_t;
mopts_t mopts(void);
void graph_meter(screen_t *s, size_t x, size_t y, size_t w, double pct, const mopts_t *o);

#endif

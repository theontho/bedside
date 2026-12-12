/* TUI internals shared by tui.c, tui_classic.c, btop.c, fleet.c and
 * jobsview.c (the App of tui.zig and its helpers). */
#ifndef VITALS_TUI_APP_H
#define VITALS_TUI_APP_H

#include <stdarg.h>

#include "config.h"
#include "graph.h"
#include "jobsview.h"
#include "procs.h"
#include "sensors.h"
#include "proto.h"
#include "series.h"
#include "term.h"
#include "tui.h"

#define MAX_GPUS 4
/* bytes kept of a status line message (tui.status_max) */
#define STATUS_MAX 512
#define INFO_CAP 8192
#define ZCAP 2048
#define MAX_CACHED 10

/* ------------------------------------------------------------ formatting */
/* Zig "{d:.N}" (prec -1: "{d}") in one of a ring of static buffers. */
const char *zd(double v, int prec);
/* The same, padded to width (align '<' left, '>' right). */
const char *zdw(double v, int prec, int width, char align);
/* snprintf that yields "" when the text does not fit (as Zig's bufPrint
 * "catch \"\""); returns buf. */
const char *fmtb(char *buf, size_t cap, const char *fmt, ...) PRINTF(3, 4);
/* Format into buf, keeping at most max bytes of text (buf holds max + 1 for
 * the NUL). Text that does not fit is cut rather than dropped (Zig
 * sys.fmtCut): the longest prefix that ends on a UTF-8 boundary and leaves
 * room for "…" (3 bytes), then "…"; with max under 3 the cut prefix only.
 * Returns the length. */
size_t fmt_cut(char *buf, size_t max, const char *fmt, ...) PRINTF(3, 4);
/* The same cut for the bytes s[0..len] (any bytes, NULs included). */
size_t cut_text(char *buf, size_t max, const char *s, size_t len);
size_t vfmt_cut(char *buf, size_t max, const char *fmt, va_list ap) PRINTF(3, 0);
const char *human(char *buf, size_t cap, double n, const char *suffix);
const char *watts_str(char *buf, size_t cap, double w);
style_t pct_color(double p);

/* ------------------------------------------------------------ name index */
typedef struct {
    uint32_t *slot; /* index + 1, 0 = empty */
    size_t cap;
} strmap_t;
void strmap_clear(strmap_t *m);
void strmap_free(strmap_t *m);
/* name -> index for names[0..n] (first occurrence wins) */
void strmap_build(strmap_t *m, const str_t *names, size_t n);
int strmap_find(const strmap_t *m, const str_t *names, const char *name, size_t len);

/* Name -> index for the current series directory. */
typedef struct {
    size_t n;
    str_t *names; /* NUL-terminated copies */
    uint32_t *scales;
    int64_t *vals;
    strmap_t map;
} dir_t;
void dir_init(dir_t *d);
void dir_free(dir_t *d);
void dir_reset(dir_t *d, size_t n);
void dir_set(dir_t *d, size_t i, const char *name, size_t len, uint32_t scale);
void dir_index(dir_t *d); /* after the last dir_set */
int dir_find(const dir_t *d, const char *name);
static inline bool dir_has(const dir_t *d, const char *name) { return dir_find(d, name) >= 0; }
double dir_get(const dir_t *d, const char *name); /* nil when absent */

/* Info text (key=value lines), stored NUL-separated. */
typedef struct {
    char buf[INFO_CAP + 1];
    size_t len;
} info_t;
void info_set(info_t *i, const char *text, size_t n);
const char *info_get(const info_t *i, const char *key);
double info_num(const info_t *i, const char *key);
/* next line after `line` (NULL to start); NULL at the end */
const char *info_next(const info_t *i, const char *line);

/* A value lookup: the directory's current values, or one result bucket. */
typedef struct {
    const dir_t *d;
    const rframe_t *f;
    const strmap_t *fm;
    const str_t *fnames;
    size_t i;
} look_t;
double look_get(const look_t *l, const char *name);
static inline look_t look_dir(const dir_t *d) { return (look_t){d, 0, 0, 0, 0}; }

/* ------------------------------------------------------------ tracks */
/* Per-series history for the btop view (cores, memory parts, disk busy,
 * temperatures): a live ring and zoom buckets per wanted directory name. */
typedef struct {
    size_t n, cap;
    char **names;
    hist_t **hist;
    float **z;
    size_t *zn;
} tracks_t;
bool tracks_wanted(const char *name);
void tracks_clear(tracks_t *t);
void tracks_free(tracks_t *t);
void tracks_sync(tracks_t *t, const dir_t *d);
void tracks_push(tracks_t *t, const look_t *l);
int tracks_find(const tracks_t *t, const char *name);

/* ------------------------------------------------------------ derived */
typedef struct {
    double cpu, gpu[MAX_GPUS], watts, ram, rx, tx;
} derived_t;

typedef struct {
    const char *label;
    double w, limit;
} ppart_t;
typedef struct {
    double total;
    const char *label;
    ppart_t parts[8];
    size_t n;
    const char *note;
} power_t;

typedef enum { GK_NVIDIA, GK_AMD, GK_APPLE } gkind_t;
typedef struct {
    char prefix[9];
    gkind_t kind;
    const char *name;
} gpudesc_t;

size_t gpus_of(const info_t *info, gpudesc_t *out, size_t cap);
power_t power_of(const info_t *info, const look_t *l);

/* ------------------------------------------------------------ clicks */
/* Scrolling that keys, the wheel, swipes and the "more" counts share. */
typedef enum { NAV_UP, NAV_DOWN, NAV_PAGE_UP, NAV_PAGE_DOWN, NAV_HOME, NAV_END } nav_t;

/* What a click does: a key, a host (its number key or tab), scrolling, or
 * the process list (the wheel scrolls it; a click does nothing). */
typedef enum { ACT_NONE, ACT_KEY, ACT_HOST, ACT_NAV, ACT_PROCS } act_kind_t;
typedef struct {
    act_kind_t kind;
    size_t v; /* key byte, host index or nav_t */
} act_t;
static inline act_t act_key(uint8_t k) { return (act_t){ACT_KEY, k}; }
static inline act_t act_host(size_t i) { return (act_t){ACT_HOST, i}; }
static inline act_t act_nav(nav_t n) { return (act_t){ACT_NAV, (size_t)n}; }
static inline act_t act_procs(void) { return (act_t){ACT_PROCS, 0}; }
static inline bool act_eq(act_t a, act_t b) { return a.kind == b.kind && a.v == b.v; }

typedef struct {
    size_t x, y, w, h;
    act_t act;
} hit_t;

/* The clickable areas of the last frame, in screen cells. A page taller
 * than the window is drawn with dy rows scrolled away and clip_h rows shown:
 * areas are moved and cut to what is on screen. */
#define HITS_MAX 320
typedef struct {
    hit_t items[HITS_MAX];
    size_t n, dy, clip_h;
} hits_t;
void hits_clear(hits_t *h);
bool hits_add(hits_t *h, size_t x, size_t y, size_t w, size_t hh, act_t act); /* any of it on screen */
act_t hits_at(const hits_t *h, size_t x, size_t y); /* ACT_NONE when nothing */
bool hits_has(const hits_t *h, act_t a);

/* A footer hint ("b classic"); with an action it is clickable. join: no
 * " · " before it. */
typedef struct {
    const char *t;
    act_t act;
    bool join;
    bool has_st;
    style_t st; /* used when has_st, else dim */
} hint_t;
/* Hints joined by " · " on row y; hints from `pin` on are kept in view. */
void hint_line(screen_t *s, size_t y, size_t w, const hint_t *segs, size_t n, size_t pin, hits_t *hits);

/* ------------------------------------------------------------ input */
#define KEY_PEND_MAX 32
#define READ_MAX 1024                /* bytes per read of the terminal */
#define WHEEL_LINES 3                /* rows a wheel step scrolls the host view */
#define ESC_JOIN_NS 50000000ULL      /* a lone ESC and the next read are one sequence within this */

typedef enum { MEV_PRESS, MEV_RELEASE, MEV_DRAG, MEV_MOVE, MEV_WHEEL_UP, MEV_WHEEL_DOWN, MEV_OTHER } mev_t;
/* A mouse report; 0-based cells. button: 0 left, 1 middle, 2 right. */
typedef struct {
    mev_t ev;
    uint8_t button;
    size_t x, y;
} mouse_t;
/* From the button byte (minus 32 in legacy reports), 1-based coordinates
 * and, for SGR, whether the final was 'm'. */
mouse_t mouse_decode(uint32_t cb, size_t x1, size_t y1, bool released);

typedef enum { KEY_BYTE, KEY_CSI, KEY_SS3, KEY_MOUSE, KEY_IGNORED, KEY_INCOMPLETE } key_kind_t;
typedef struct {
    key_kind_t kind;
    uint8_t byte;          /* KEY_BYTE */
    const uint8_t *params; /* KEY_CSI */
    size_t nparams;
    uint8_t final; /* KEY_CSI, KEY_SS3 (0: an SS3 with modifiers) */
    mouse_t m;     /* KEY_MOUSE */
    size_t len;
} keyev_t;
/* The next key in b (n > 0) and its length. */
keyev_t parse_key(const uint8_t *b, size_t n);

/* ------------------------------------------------------------ panels */
#define PV_MAX_ROWS 500
#define PV_MAX_SENSORS 1024
extern const uint8_t pv_sort_keys[PK_COUNT];

/* The btop view's process and sensors boxes: answers and key state
 * (panels.zig State). */
typedef struct {
    int key;
    size_t scroll;
    buf_t praw;
    phdr_t hdr;
    prow_t rows[PV_MAX_ROWS];
    size_t nrows;
    bool have_procs;
    buf_t sraw;
    sentry_t ents[PV_MAX_SENSORS];
    size_t nents;
    bool have_sensors;
    uint64_t p_req_ns, s_req_ns;
    bool want_procs, want_sensors; /* set while drawing: the boxes are on screen */
    size_t visible;                /* process rows that fit in the box */
} pview_t;

void pv_init(pview_t *p);
void pv_free(pview_t *p);
void pv_reset(pview_t *p);
void pv_on_procs(pview_t *p, const uint8_t *payload, size_t len);
void pv_on_sensors(pview_t *p, const uint8_t *payload, size_t len);
size_t pv_want_rows(const pview_t *p);
size_t pv_max_scroll(const pview_t *p);
bool pv_supports_procs(const info_t *info);
bool pv_supports_sensors(const info_t *info);
bool pv_has_key(const info_t *info, int k);
void pv_maybe_request(pview_t *p, conn_t *cn, const info_t *info, uint32_t interval_s);
bool pv_on_key(pview_t *p, uint8_t k, const info_t *info);
void pv_scroll_by(pview_t *p, long n);
/* The command line without what the name already says. */
str_t pv_args_tail(str_t name, str_t args);

/* ------------------------------------------------------------ app */
typedef enum { STYLE_CLASSIC, STYLE_BTOP } style_kind_t;
typedef enum { M_LIVE, M_H1, M_D1, M_W1, M_MO1 } mode_t_;
extern const int64_t mode_span[5];
extern const char *const mode_name[5];

typedef struct {
    size_t w, h, host, np, ng;
    uint8_t style;
} layout_key_t;
typedef struct {
    bool valid;
    layout_key_t key;
    size_t gh;
    uint8_t side[16];
} layout_t;

typedef struct local_src local_src_t;
typedef struct host_cache host_cache_t;
struct fleet;

typedef struct app {
    config_t *cfg;
    screen_t scr;
    term_t t;
    dir_t dir;
    info_t info;
    local_src_t *local;
    bool has_conn;
    conn_t conn;
    host_t *hosts; /* owned name/addr copies */
    size_t nhosts;
    size_t host_i;
    hist_t h_cpu, h_gpu[MAX_GPUS], h_watts, h_ram, h_rx, h_tx;
    mode_t_ mode;
    int64_t offset;
    struct {
        size_t n;
        float cpu[ZCAP], gpu[MAX_GPUS][ZCAP], watts[ZCAP], ram[ZCAP], rx[ZCAP], tx[ZCAP];
        double kwh;
        int64_t start, end;
        char tier[8];
        size_t tier_len;
    } z;
    bool z_dirty;
    uint64_t z_last_ns;
    size_t z_width;
    int64_t last_t;
    /* up to STATUS_MAX bytes; a longer message is cut with "…" */
    char status_msg[STATUS_MAX + 1];
    size_t status_len;
    bool show_jobs;
    bool mem_split;
    jobsview_t jobs;
    uint32_t interval_s;
    vsock_t wake[2];
    uint64_t frames, bytes_out;
    layout_t layout;
    style_kind_t style;
    tracks_t tracks;
    bool net_sync;
    bool narrow;
    host_cache_t *cache[MAX_CACHED];
    long loaded; /* -1 before the first connect */
    int64_t cache_ttl;
    bool have_data;
    int64_t cached_at;
    bool connecting;
    uint64_t connect_ns;
    uint64_t reconnect_at_ns, backoff_ms, last_frame_ns;
    bool tty, slow_painted;
    buf_t pend_live;
    struct fleet *fleet;
    bool show_fleet;
    char priv_host[24];
    /* an escape sequence cut at the end of a read, and when a lone ESC was held */
    uint8_t key_pend[32];
    size_t key_pend_len;
    uint64_t key_pend_ns;
    /* the status line says "reconnected; waiting for data" until a live frame */
    bool await_live;
    /* process and sensors boxes (btop view) */
    pview_t pv;
    bool panels_flip; /* `o` */
    hits_t hits;      /* clickable areas of the last frame */
    /* host view page taller than the window: first row shown, the largest
     * first row (0: the page fits), rows shown */
    size_t vscroll, vmax, vpage;
    screen_t vscr; /* the tall page is drawn here */
    bool procs_on_screen;
    /* a left-button press: a click on release if it did not move, a drag
     * (touch scrolling) if it did */
    struct {
        bool on;
        size_t x, y, last_y;
        bool moved;
        long acc;
        act_t target;
    } press;
} app_t;

derived_t app_derive(app_t *app, const look_t *l);
size_t app_gpus(app_t *app, gpudesc_t *out);
const char *app_iface_kind(app_t *app, const char *name);
/* host name, "host N" (tab order) at privacy 1 and above */
const char *app_host_name(app_t *app);
/* CPU model, "CPU" at privacy 2 */
const char *app_cpu_model(app_t *app);
/* Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names and
 * IP addresses; 2 also CPU/GPU models, interface, disk and volume names. */
extern uint8_t g_privacy;
/* the tailnet interface's traffic label: "vpn" at privacy 2, which hides
 * interface names (and so the VPN product) */
const char *vpn_label(void);
/* real, or "prefix N" when the privacy level is at least `level` */
const char *masked(char *buf, size_t cap, uint8_t level, const char *prefix, size_t n, const char *real);
const char *app_cached_label(app_t *app, char *buf, size_t cap);
const char *app_loading_msg(app_t *app, char *buf, size_t cap);
bool app_zoomed(const app_t *app);
double last_z(const float *v, size_t n);
void app_footer(app_t *app, size_t y, size_t w);
void app_set_status(app_t *app, const char *fmt, ...) PRINTF(2, 3);
void app_draw(app_t *app);
size_t app_switch_state(app_t *app, int64_t *since);
void app_on_live(app_t *app, const uint8_t *p, size_t n);
void app_init(app_t *app, config_t *cfg);
void app_add_host(app_t *app, const char *name, const char *addr);
void app_free(app_t *app);

/* tui_classic.c */
void classic_draw(app_t *app);
/* panel heights for graph height gh into out; returns the panel count */
typedef size_t (*layout_measure_fn)(void *ctx, size_t gh, size_t *out);
size_t layout_plan(layout_t *l, layout_key_t key, size_t rows, size_t ncol, layout_measure_fn measure, void *ctx,
                   size_t *heights);

/* tui.c: input (true when the screen needs a redraw) */
bool app_on_keys(app_t *app, const uint8_t *keys, size_t n);
bool app_nav(app_t *app, nav_t n, bool page);
bool app_on_mouse(app_t *app, mouse_t m);
bool app_act(app_t *app, act_t a);
void app_connect_host(app_t *app);
void app_conn_lost(app_t *app, const char *why);
bool tui_parse_dump_size(const char *spec, size_t *w, size_t *h);
void tui_emergency_restore(void);
bool tui_quit_requested(void); /* tests */
void tui_quit_reset(void);

/* btop.c */
bool btop_fits(size_t w, size_t h);
void btop_draw(app_t *app);
/* the host offers process or sensor lists and the btop layout at this size can show them */
bool app_panels_avail(app_t *app);

/* local time pieces */
void local_hms(int64_t t, char *buf, size_t cap); /* HH:MM:SS */

#endif

/* TUI internals shared by tui.c, tui_classic.c, btop.c, fleet.c and
 * jobsview.c (the App of tui.zig and its helpers). */
#ifndef VITALS_TUI_APP_H
#define VITALS_TUI_APP_H

#include "config.h"
#include "graph.h"
#include "jobsview.h"
#include "proto.h"
#include "series.h"
#include "term.h"
#include "tui.h"

#define MAX_GPUS 4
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
    char status_msg[128];
    size_t status_len;
    bool show_jobs;
    bool mem_split;
    jobsview_t jobs;
    uint32_t interval_s;
    int wake[2];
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

/* btop.c */
bool btop_fits(size_t w, size_t h);
void btop_draw(app_t *app);

/* local time pieces */
void local_hms(int64_t t, char *buf, size_t cap); /* HH:MM:SS */

#endif

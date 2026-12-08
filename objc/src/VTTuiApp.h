// TUI internals shared by VTTui.m, VTClassic.m, VTBtop.m, VTFleet.m and
// VTJobsView.m (the App of tui.zig and its helpers). The App and its parts
// are classes; their per-series values, rings and zoom buckets are plain C
// arrays held in public ivars so the drawing code reads them without message
// sends.
#import "VTConfig.h"
#import "VTGraph.h"
#import "VTProto.h"
#import "VTProcs.h"
#import "VTSensors.h"
#import "VTTerm.h"
#import "VTTui.h"

NS_ASSUME_NONNULL_BEGIN

#define MAX_GPUS 4
#define INFO_CAP 8192
#define ZCAP 2048
#define MAX_CACHED 10

static inline size_t minz(size_t a, size_t b) { return a < b ? a : b; }
static inline size_t maxz(size_t a, size_t b) { return a > b ? a : b; }
static inline size_t subz(size_t a, size_t b) { return a > b ? a - b : 0; }
#ifndef VT_HAVE_STARTS_WITH
#define VT_HAVE_STARTS_WITH 1
static inline bool starts_with(const char *s, const char *p) { return strncmp(s, p, strlen(p)) == 0; }
static inline bool ends_with(const char *s, const char *suf) {
    size_t n = strlen(s), m = strlen(suf);
    return n >= m && memcmp(s + n - m, suf, m) == 0;
}
#endif
// Bytes in the first n codepoints of s (tui.ucut: never splits a UTF-8
// sequence; invalid lead bytes count one byte; a sequence cut short ends it).
static inline size_t ucutn(const char *s, size_t len, size_t n) {
    size_t i = 0, k = 0;
    while (i < len && k < n) {
        uint8_t c = (uint8_t)s[i];
        size_t l = c < 0x80 ? 1 : c >= 0xC0 && c < 0xE0 ? 2 : c >= 0xE0 && c < 0xF0 ? 3 : c >= 0xF0 && c < 0xF8 ? 4 : 1;
        if (i + l > len) break;
        i += l;
        k++;
    }
    return i;
}
static inline size_t ucut(const char *s, size_t n) { return ucutn(s, strlen(s), n); }

// ------------------------------------------------------------ formatting
// Zig "{d:.N}" (prec -1: "{d}") in one of a ring of static buffers.
const char *zd(double v, int prec);
// The same, padded to width (align '<' left, '>' right).
const char *zdw(double v, int prec, int width, char align);
// snprintf that yields "" when the text does not fit (as Zig's bufPrint
// "catch \"\""); returns buf.
const char *fmtb(char *buf, size_t cap, const char *fmt, ...) __attribute__((format(printf, 3, 4)));
// Text for a buffer of `limit` bytes (Zig sys.fmtCut), into buf (limit + 1
// bytes, NUL-terminated): kept whole when it fits, otherwise cut rather than
// dropped: the longest prefix that ends on a UTF-8 boundary and leaves room
// for "…" (3 bytes), then "…". A limit under 3 keeps the cut prefix only.
// Returns the length.
size_t cut_text(char *buf, size_t limit, const char *s, size_t n);
size_t fmtcut(char *buf, size_t limit, const char *fmt, ...) __attribute__((format(printf, 3, 4)));
// Bytes kept of a status line message (setStatus).
#define VT_STATUS_MAX 512
const char *human(char *buf, size_t cap, double n, const char *suffix);
const char *watts_str(char *buf, size_t cap, double w);
VTStyle pct_color(double p);
void local_hms(int64_t t, char *buf, size_t cap); // HH:MM:SS
void fmt_local(char *buf, size_t cap, int64_t t);  // YYYY-MM-DD HH:MM

// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names and
// IP addresses ("host 2", tab number); 2 also hides hardware and OS identity:
// CPU/GPU models, interface, disk and volume names.
extern int vt_privacy;
// `real`, or "prefix N" when the privacy level is at least `level`.
// the tailnet interface's traffic label: "vpn" at privacy 2, which hides
// interface names (and so the VPN product)
const char *vpn_label(void);
const char *masked(char *buf, size_t cap, int level, const char *prefix, size_t n, const char *real);

// ------------------------------------------------------------ name index
typedef struct {
    uint32_t *_Nullable slot; // index + 1, 0 = empty
    size_t cap;
} VTStrMap;
void strmap_free(VTStrMap *m);
// name -> index for names[0..n] (first occurrence wins)
void strmap_build(VTStrMap *m, const char *_Nonnull const *_Nullable names, const size_t *_Nullable lens, size_t n);
int strmap_find(const VTStrMap *m, const char *_Nonnull const *_Nullable names, const size_t *_Nullable lens,
                const char *name, size_t len);

// Name -> index for the current series directory.
@interface VTDir : NSObject {
  @public
    size_t n;
    char *_Nonnull *_Nullable names; // NUL-terminated copies
    size_t *_Nullable lens;
    uint32_t *_Nullable scales;
    int64_t *_Nullable vals;
    VTStrMap map;
}
- (void)reset:(size_t)count;
- (void)set:(size_t)i name:(const void *)name length:(size_t)len scale:(uint32_t)scale;
- (void)keep:(size_t)count; // a frame cut short: only the first count entries
- (void)index; // after the last set
@end
int dir_find(const VTDir *d, const char *name);
static inline bool dir_has(const VTDir *d, const char *name) { return dir_find(d, name) >= 0; }
double dir_get(const VTDir *d, const char *name); // vnil() when absent

// Info text (key=value lines), stored NUL-separated.
@interface VTInfo : NSObject {
  @public
    char buf[INFO_CAP + 1];
    size_t len;
}
- (void)setBytes:(const void *)text length:(size_t)n;
- (void)copyFrom:(VTInfo *)other;
@end
const char *_Nullable info_get(const VTInfo *i, const char *key);
double info_num(const VTInfo *i, const char *key);
// next line after `line` (NULL to start); NULL at the end
const char *_Nullable info_next(const VTInfo *i, const char *_Nullable line);

// A decoded result frame with a name index (built once per frame).
@interface VTFrameIndex : NSObject {
  @public
    VTRFrame *f;
    size_t ns;
    const char *_Nonnull *_Nullable names;
    size_t *_Nullable lens;
    VTBucket *_Nonnull *_Nullable buckets;
    uint32_t *_Nullable scales;
    VTStrMap map;
}
- (instancetype)initWithFrame:(VTRFrame *)f;
- (int)find:(const char *)name;
@end

// A value lookup: the directory's current values, or one result bucket.
typedef struct {
    __unsafe_unretained VTDir *_Nullable d;
    __unsafe_unretained VTFrameIndex *_Nullable fx;
    size_t i;
} VTLook;
double look_get(const VTLook *l, const char *name);
static inline VTLook look_dir(VTDir *d) { return (VTLook){d, nil, 0}; }
static inline VTLook look_frame(VTFrameIndex *fx, size_t i) { return (VTLook){nil, fx, i}; }

// ------------------------------------------------------------ tracks
// Per-series history for the btop view (cores, memory parts, disk busy,
// temperatures): a live ring and zoom buckets per wanted directory name.
@interface VTTracks : NSObject {
  @public
    size_t n, cap;
    char *_Nonnull *_Nullable names;
    VTHist *_Nonnull *_Nullable hist;
    float *_Nullable *_Nullable z;
    size_t *_Nullable zn;
}
- (void)clear;
- (void)sync:(VTDir *)d;
- (void)push:(const VTLook *)l;
- (int)find:(const char *)name;
@end
bool tracks_wanted(const char *name);

// ------------------------------------------------------------ derived
typedef struct {
    double cpu, gpu[MAX_GPUS], watts, ram, rx, tx;
} VTDerived;

typedef struct {
    const char *label;
    double w, limit;
} VTPPart;
typedef struct {
    double total;
    const char *label;
    VTPPart parts[8];
    size_t n;
    const char *note;
} VTPower;

typedef enum { GK_NVIDIA, GK_AMD, GK_APPLE } VTGKind;
typedef struct {
    char prefix[9];
    VTGKind kind;
    const char *name;
} VTGpuDesc;

size_t gpus_of(const VTInfo *info, VTGpuDesc *out, size_t cap);
VTPower power_of(const VTInfo *info, const VTLook *l);

// ------------------------------------------------------------ app
typedef enum { STYLE_CLASSIC, STYLE_BTOP } VTStyleKind;
typedef enum { M_LIVE, M_H1, M_D1, M_W1, M_MO1 } VTMode;
extern const int64_t vt_mode_span[5];
extern const char *const vt_mode_name[5];

typedef struct {
    size_t w, h, host, np, ng;
    uint8_t style;
} VTLayoutKey;
typedef struct {
    bool valid;
    VTLayoutKey key;
    size_t gh;
    uint8_t side[16];
} VTLayout;

@class VTJobsView, VTFleet, VTLocalSource, VTHostCache;

typedef struct {
    size_t n;
    float cpu[ZCAP], gpu[MAX_GPUS][ZCAP], watts[ZCAP], ram[ZCAP], rx[ZCAP], tx[ZCAP];
    double kwh;
    int64_t start, end;
    char tier[8];
    size_t tier_len;
} VTZoom;

// ------------------------------------------------------------ clicks
// Scrolling that keys, the wheel, swipes and the "more" counts share.
typedef enum { NAV_UP, NAV_DOWN, NAV_PAGE_UP, NAV_PAGE_DOWN, NAV_HOME, NAV_END } VTNav;

// What a click does: a key, a host (its number key or tab), scrolling, or
// the process list (the wheel scrolls it; a click does nothing).
typedef enum { ACT_NONE, ACT_KEY, ACT_HOST, ACT_NAV, ACT_PROCS } VTActKind;
typedef struct {
    VTActKind kind;
    size_t v; // key byte, host index or VTNav
} VTAct;
static inline VTAct act_key(uint8_t k) { return (VTAct){ACT_KEY, k}; }
static inline VTAct act_host(size_t i) { return (VTAct){ACT_HOST, i}; }
static inline VTAct act_nav(VTNav n) { return (VTAct){ACT_NAV, (size_t)n}; }
static inline VTAct act_procs(void) { return (VTAct){ACT_PROCS, 0}; }
static inline bool act_eq(VTAct a, VTAct b) { return a.kind == b.kind && a.v == b.v; }

typedef struct {
    size_t x, y, w, h;
    VTAct act;
} VTHit;

// The clickable areas of the last frame, in screen cells. A page taller
// than the window is drawn with dy rows scrolled away and clip_h rows shown:
// areas are moved and cut to what is on screen.
#define HITS_MAX 320
typedef struct {
    VTHit items[HITS_MAX];
    size_t n, dy, clip_h;
} VTHits;
void hits_clear(VTHits *h);
bool hits_add(VTHits *h, size_t x, size_t y, size_t w, size_t hh, VTAct act); // any of it on screen
VTAct hits_at(const VTHits *h, size_t x, size_t y);                         // ACT_NONE when nothing
bool hits_has(const VTHits *h, VTAct a);

// A footer hint ("b classic"); with an action it is clickable. join: no
// " · " before it.
typedef struct {
    const char *t;
    VTAct act;
    bool join;
    bool has_st;
    VTStyle st; // used when has_st, else dim
} VTHint;
// Hints joined by " · " on row y; hints from `pin` on are kept in view.
void hint_line(VTScreen *s, size_t y, size_t w, const VTHint *segs, size_t n, size_t pin, VTHits *_Nullable hits);

// ------------------------------------------------------------ input
#define KEY_PEND_MAX 32
#define READ_MAX 1024           // bytes per read of the terminal
#define WHEEL_LINES 3           // rows a wheel step scrolls the host view
#define ESC_JOIN_NS 50000000ULL // a lone ESC and the next read are one sequence within this

typedef enum { MEV_PRESS, MEV_RELEASE, MEV_DRAG, MEV_MOVE, MEV_WHEEL_UP, MEV_WHEEL_DOWN, MEV_OTHER } VTMev;
// A mouse report; 0-based cells. button: 0 left, 1 middle, 2 right.
typedef struct {
    VTMev ev;
    uint8_t button;
    size_t x, y;
} VTMouse;
// From the button byte (minus 32 in legacy reports), 1-based coordinates
// and, for SGR, whether the final was 'm'.
VTMouse mouse_decode(uint32_t cb, size_t x1, size_t y1, bool released);

typedef enum { KEY_BYTE, KEY_CSI, KEY_SS3, KEY_MOUSE, KEY_IGNORED, KEY_INCOMPLETE } VTKeyKind;
typedef struct {
    VTKeyKind kind;
    uint8_t byte;                    // KEY_BYTE
    const uint8_t *_Nullable params; // KEY_CSI
    size_t nparams;
    uint8_t final; // KEY_CSI, KEY_SS3 (0: an SS3 with modifiers)
    VTMouse m;     // KEY_MOUSE
    size_t len;
} VTKeyEv;
// The next key in b (n > 0) and its length.
VTKeyEv parse_key(const uint8_t *b, size_t n);

// ------------------------------------------------------------ panels
#define PV_MAX_ROWS 500
#define PV_MAX_SENSORS 1024
extern const uint8_t pv_sort_keys[PK_COUNT];

// The btop view's process and sensors boxes: answers and key state
// (panels.zig State). A plain struct held by the app.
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
    bool want_procs, want_sensors; // set while drawing: the boxes are on screen
    size_t visible;                // process rows that fit in the box
} pview_t;

void pv_init(pview_t *p);
void pv_free(pview_t *p);
void pv_reset(pview_t *p);
void pv_on_procs(pview_t *p, const uint8_t *payload, size_t len);
void pv_on_sensors(pview_t *p, const uint8_t *payload, size_t len);
size_t pv_want_rows(const pview_t *p);
size_t pv_max_scroll(const pview_t *p);
bool pv_supports_procs(const VTInfo *info);
bool pv_supports_sensors(const VTInfo *info);
bool pv_has_key(const VTInfo *info, int k);
void pv_maybe_request(pview_t *p, VTConnection *cn, const VTInfo *info, uint32_t interval_s);
bool pv_on_key(pview_t *p, uint8_t k, const VTInfo *info);
void pv_scroll_by(pview_t *p, long n);
// The command line without what the name already says.
str_t pv_args_tail(str_t name, str_t args);

@interface VTTuiApp : NSObject {
  @public
    VTConfig *cfg;
    VTScreen *scr;
    VTTerminal *term;
    VTDir *dir;
    VTInfo *info;
    VTLocalSource *_Nullable local;
    VTConnection *_Nullable conn;
    NSMutableArray<VTHost *> *hosts;
    size_t host_i;
    VTHist h_cpu, h_gpu[MAX_GPUS], h_watts, h_ram, h_rx, h_tx;
    VTMode mode;
    int64_t offset;
    VTZoom z;
    bool z_dirty;
    uint64_t z_last_ns;
    size_t z_width;
    int64_t last_t;
    char status_msg[VT_STATUS_MAX + 1];
    size_t status_len;
    bool show_jobs;
    bool mem_split;
    VTJobsView *jobs;
    uint32_t interval_s;
    int wake[2];
    uint64_t frames, bytes_out;
    VTLayout layout;
    VTStyleKind style;
    VTTracks *tracks;
    bool net_sync;
    bool narrow;
    VTHostCache *_Nullable cache[MAX_CACHED];
    long loaded; // -1 before the first connect
    int64_t cache_ttl;
    bool have_data;
    int64_t cached_at;
    bool connecting;
    uint64_t connect_ns;
    uint64_t reconnect_at_ns, backoff_ms, last_frame_ns;
    bool tty, slow_painted;
    NSMutableData *pend_live;
    VTFleet *_Nullable fleet;
    bool show_fleet;
    char priv_host[24];
    // an escape sequence cut at the end of a read, and when a lone ESC was held
    uint8_t key_pend[KEY_PEND_MAX];
    size_t key_pend_len;
    uint64_t key_pend_ns;
    // the status line says "reconnected; waiting for data" until a live frame
    bool await_live;
    // process and sensors boxes (btop view); allocated (the rows are large)
    pview_t *pv;
    bool panels_flip; // `o`
    VTHits hits;      // clickable areas of the last frame
    // host view page taller than the window: first row shown, the largest
    // first row (0: the page fits), rows shown
    size_t vscroll, vmax, vpage;
    VTScreen *vscr; // the tall page is drawn here
    bool procs_on_screen;
    // a left-button press: a click on release if it did not move, a drag
    // (touch scrolling) if it did
    struct {
        bool on;
        size_t x, y, last_y;
        bool moved;
        long acc;
        VTAct target;
    } press;
}
- (instancetype)initWithConfig:(VTConfig *)cfg;
- (void)addHost:(NSString *)name address:(NSString *)addr;
- (void)draw;
- (void)onLive:(const uint8_t *)p length:(size_t)n;
- (void)onDirectory:(const uint8_t *)p length:(size_t)n;
// Swap the shown state to host_i; YES with *since when a cached snapshot was restored.
- (BOOL)switchState:(int64_t *_Nullable)since;
- (void)setStatus:(const char *)fmt, ... __attribute__((format(printf, 1, 2)));
// Handle typed keys; YES when the screen needs a redraw.
- (BOOL)onKeys:(const uint8_t *)keys length:(size_t)n;
@end

VTDerived app_derive(VTTuiApp *app, const VTLook *l);
size_t app_gpus(VTTuiApp *app, VTGpuDesc *out);
const char *app_iface_kind(VTTuiApp *app, const char *name);
const char *app_host_name(VTTuiApp *app);
const char *app_cpu_model(VTTuiApp *app);
const char *app_cached_label(VTTuiApp *app, char *buf, size_t cap);
const char *_Nullable app_loading_msg(VTTuiApp *app, char *buf, size_t cap);
bool app_zoomed(const VTTuiApp *app);
double last_z(const float *v, size_t n);
void app_footer(VTTuiApp *app, size_t y, size_t w);
const char *app_host_cname(VTTuiApp *app, size_t i); // hosts[i].name as UTF-8

// VTClassic.m
void classic_draw(VTTuiApp *app);
// panel heights for graph height gh into out; returns the panel count
typedef size_t (*VTLayoutMeasure)(void *ctx, size_t gh, size_t *out);
size_t layout_plan(VTLayout *l, VTLayoutKey key, size_t rows, size_t ncol, VTLayoutMeasure measure, void *ctx,
                   size_t *heights);

// VTTui.m: input (true when the screen needs a redraw)
bool app_on_keys(VTTuiApp *app, const uint8_t *keys, size_t n);
bool app_nav(VTTuiApp *app, VTNav n, bool page);
bool app_on_mouse(VTTuiApp *app, VTMouse m);
bool app_act(VTTuiApp *app, VTAct a);
void app_connect_host(VTTuiApp *app);
void app_conn_lost(VTTuiApp *app, const char *why);
void tui_emergency_restore(void);
bool tui_quit_requested(void); // tests
void tui_quit_reset(void);

// VTBtop.m
bool btop_fits(size_t w, size_t h);
void btop_draw(VTTuiApp *app);
// the host offers process or sensor lists and the btop layout at this size can show them
bool app_panels_avail(VTTuiApp *app);

NS_ASSUME_NONNULL_END

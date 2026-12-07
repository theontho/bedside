// TUI internals shared by VTTui.m, VTClassic.m, VTBtop.m, VTFleet.m and
// VTJobsView.m (the App of tui.zig and its helpers). The App and its parts
// are classes; their per-series values, rings and zoom buckets are plain C
// arrays held in public ivars so the drawing code reads them without message
// sends.
#import "VTConfig.h"
#import "VTGraph.h"
#import "VTProto.h"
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
static inline bool starts_with(const char *s, const char *p) { return strncmp(s, p, strlen(p)) == 0; }
static inline bool ends_with(const char *s, const char *suf) {
    size_t n = strlen(s), m = strlen(suf);
    return n >= m && memcmp(s + n - m, suf, m) == 0;
}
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
    char status_msg[128];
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

// VTBtop.m
bool btop_fits(size_t w, size_t h);
void btop_draw(VTTuiApp *app);

NS_ASSUME_NONNULL_END

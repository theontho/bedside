// Fleet view (fleet.zig): every host in the hosts table at once, one
// btop-style box each, over its own connections with reconnect backoff.
#import "VTTuiApp.h"

#include <poll.h>
#include <sys/socket.h>

struct vt_resolve;

NS_ASSUME_NONNULL_BEGIN

// Hosts the fleet view connects to and shows (more are counted in the
// footer); the view scrolls when they do not fit.
#define FLEET_MAX_HOSTS 256
#define FLEET_MAX_ADDRS 8
// Smallest card that shows CPU, RAM and the info line (border included):
// below it the view scrolls instead of squeezing the cards.
#define FLEET_CARD_MIN 5
#define FLEET_GPU_ROWS 2

typedef enum { FS_IDLE, FS_CONNECTING, FS_LIVE, FS_DOWN } VTFleetState;

@interface VTFleetHost : NSObject {
  @public
    size_t idx; // app host index (the key that opens this host in the main view)
    VTConnection *_Nullable conn;
    int pend_fd; // non-blocking connect in progress
    uint64_t pend_until_ns;
    // name lookup in progress (TCP hosts): a struct vt_resolve *. void * because
    // GNUstep names ivar offset symbols by type encoding, which differs
    // between files that see the struct complete and incomplete.
    void *_Nullable res;
    // its addresses, tried in order until one connects
    struct sockaddr_storage addrs[FLEET_MAX_ADDRS];
    socklen_t lens[FLEET_MAX_ADDRS];
    int fams[FLEET_MAX_ADDRS];
    size_t n_addrs, addr_i;
    VTFleetState state;
    VTDir *dir;
    VTInfo *info;
    bool have;
    // a live frame arrived on the current connection (until then a
    // reconnected host is not "live", whatever it showed before)
    bool live_seen;
    int64_t last_t;
    uint64_t last_frame_ns, reconnect_at_ns, backoff_ms;
    uint32_t interval_s;
    bool dup, prefilled, filled;
    VTHist h_cpu, h_gpu[FLEET_GPU_ROWS], h_ram, h_watts;
    char pbuf[24];
    // busiest process (daemons with `procs=` in their info), every 5 s
    char top_name[33];
    size_t top_len;
    bool has_top_cpu;
    double top_cpu;
    uint64_t top_req_ns;
}
@property(nonatomic, copy) NSString *name, *addr;
@end

// Cards in a grid: cols per row, rows in all, vis of them on screen from
// row first; avail rows for the cards (the rest is the footer).
typedef struct {
    size_t cols, rows, vis, first, avail;
    bool footer;
} VTFGrid;
VTFGrid fleet_grid_for(size_t w, size_t h, size_t n, size_t scroll);
static inline bool fgrid_scrolls(VTFGrid g) { return g.vis < g.rows; }
static inline size_t fgrid_max_first(VTFGrid g) { return g.rows - g.vis; }
size_t fgrid_row_h(VTFGrid g, size_t ri);
static inline size_t fgrid_above(VTFGrid g) { return g.first * g.cols; }
static inline size_t fgrid_below(VTFGrid g, size_t n) {
    size_t s = (g.first + g.vis) * g.cols;
    return n > s ? n - s : 0;
}

@interface VTFleet : NSObject
@property(nonatomic, readonly) NSArray<VTFleetHost *> *hosts;
@property(nonatomic) BOOL isOpen;              // tests set it to poll without connecting
@property(nonatomic) size_t scroll;              // first card row shown
@property(nonatomic, readonly) VTFGrid grid;     // the grid of the last frame
@property(nonatomic, readonly) size_t extra;     // hosts past FLEET_MAX_HOSTS (counted in the footer)
- (instancetype)initWithHosts:(NSArray<VTHost *> *)hosts;
- (void)open;
- (void)close;
// Fill pollfds for the open connections; returns the count.
- (size_t)pollFDs:(struct pollfd *)out capacity:(size_t)cap;
// Handle poll results for the fds pollFDs: gave; YES when something changed.
- (BOOL)handle:(const struct pollfd *)pfds count:(size_t)n;
- (BOOL)tick;
- (int)timeoutMs;
// Wait up to ms for every host to answer (dumps).
- (void)gather:(uint64_t)ms;
// The whole fleet view: cards in a grid, then the footer (or status).
// Clickable things (cards, the footer's keys and "more" counts) go to hits.
- (void)draw:(VTScreen *)s status:(const char *)status length:(size_t)statusLen hits:(VTHits *_Nullable)hits;
// Scrolling by card rows; YES when something moved.
- (BOOL)nav:(VTNav)n;
- (size_t)rowH;
- (void)markDup:(VTFleetHost *)h;
@end

void fleet_push_hist(VTFleetHost *h);
// internals, for tests
void fleet_connect_next(VTFleetHost *h);
void fleet_lost(VTFleetHost *h);
void fleet_established(VTFleetHost *h, int fd);
void fleet_on_live(VTFleetHost *h, const uint8_t *p, size_t len);
const char *fleet_state_label(VTFleetHost *h, char *buf, size_t cap, bool *warn);

NS_ASSUME_NONNULL_END

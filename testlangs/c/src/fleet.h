/* Fleet view (fleet.zig): every host in the hosts table at once, one
 * btop-style box each, over its own connections with reconnect backoff. */
#ifndef VITALS_FLEET_H
#define VITALS_FLEET_H

#include <poll.h>

#include "tui_app.h"

/* Hosts the fleet view connects to and shows (more are counted in the
 * footer); the view scrolls when they do not fit. */
#define FLEET_MAX_HOSTS 256
#define FLEET_MAX_ADDRS 8
/* Smallest card that shows CPU, RAM and the info line (border included):
 * below it the view scrolls instead of squeezing the cards. */
#define FLEET_CARD_MIN 5
#define FLEET_GPU_ROWS 2

typedef enum { FS_IDLE, FS_CONNECTING, FS_LIVE, FS_DOWN } fstate_t;

#include <sys/socket.h>

struct resolve;

typedef struct {
    const char *name, *addr;
    size_t idx;
    bool has_conn;
    conn_t conn;
    struct resolve *res; /* name lookup in progress (TCP hosts) */
    /* its addresses, tried in order until one connects */
    struct sockaddr_storage addrs[FLEET_MAX_ADDRS];
    socklen_t lens[FLEET_MAX_ADDRS];
    int fams[FLEET_MAX_ADDRS];
    size_t n_addrs, addr_i;
    int pend_fd;
    uint64_t pend_until_ns;
    fstate_t state;
    dir_t dir;
    info_t info;
    bool have;
    /* a live frame arrived on the current connection (until then a
     * reconnected host is not "live", whatever it showed before) */
    bool live_seen;
    int64_t last_t;
    uint64_t last_frame_ns, reconnect_at_ns, backoff_ms;
    uint32_t interval_s;
    bool dup, prefilled, filled;
    hist_t h_cpu, h_gpu[FLEET_GPU_ROWS], h_ram, h_watts;
    char pbuf[24];
    /* busiest process (daemons with `procs=` in their info), every 5 s */
    char top_name[33];
    size_t top_len;
    bool has_top_cpu;
    double top_cpu;
    uint64_t top_req_ns;
} fhost_t;

/* Cards in a grid: cols per row, rows in all, vis of them on screen from
 * row first; avail rows for the cards (the rest is the footer). */
typedef struct {
    size_t cols, rows, vis, first, avail;
    bool footer;
} fgrid_t;
fgrid_t fleet_grid_for(size_t w, size_t h, size_t n, size_t scroll);
static inline bool fgrid_scrolls(fgrid_t g) { return g.vis < g.rows; }
static inline size_t fgrid_max_first(fgrid_t g) { return g.rows - g.vis; }
size_t fgrid_row_h(fgrid_t g, size_t ri);
static inline size_t fgrid_above(fgrid_t g) { return g.first * g.cols; }
static inline size_t fgrid_below(fgrid_t g, size_t n) {
    size_t s = (g.first + g.vis) * g.cols;
    return n > s ? n - s : 0;
}

typedef struct fleet {
    fhost_t *hosts;
    size_t n;
    size_t fd_host[FLEET_MAX_HOSTS];
    size_t fd_n;
    bool open_;
    size_t extra;  /* hosts in the table beyond FLEET_MAX_HOSTS (named in the footer) */
    size_t scroll; /* first card row shown */
    fgrid_t grid;  /* the grid of the last frame (scroll limits, drag step) */
} fleet_t;

fleet_t *fleet_new(const host_t *hosts, size_t n);
void fleet_free(fleet_t *f);
void fleet_open(fleet_t *f);
void fleet_close(fleet_t *f);
size_t fleet_fds(fleet_t *f, struct pollfd *out, size_t cap);
bool fleet_handle(fleet_t *f, const struct pollfd *pfds, size_t n);
bool fleet_tick(fleet_t *f);
int fleet_timeout_ms(fleet_t *f);
void fleet_gather(fleet_t *f, uint64_t ms);
/* Clickable things (cards, the footer's keys and "more" counts) go to hits. */
void fleet_draw(fleet_t *f, screen_t *s, const char *status, size_t status_len, hits_t *hits);
bool fleet_nav(fleet_t *f, nav_t n);
size_t fleet_row_h(fleet_t *f);
void fleet_set_scroll(fleet_t *f, size_t n);
/* internals, for tests */
void fleet_connect_next(fleet_t *f, fhost_t *h);
void fleet_lost(fhost_t *h);
void fleet_established(fhost_t *h, int fd);
void fleet_on_live(fhost_t *h, const uint8_t *p, size_t len);
const char *fleet_state_label(const fhost_t *h, char *buf, size_t cap, bool *warn);
void fleet_mark_dups(fleet_t *f);
/* One frame from h's daemon (drain; tests feed frames through it). */
void fleet_on_frame(fleet_t *f, fhost_t *h, uint8_t ty, const uint8_t *p, size_t n);
void fleet_push_hist(fhost_t *h);

#endif

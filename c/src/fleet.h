/* Fleet view (fleet.zig): every host in the hosts table at once, one
 * btop-style box each, over its own connections with reconnect backoff. */
#ifndef VITALS_FLEET_H
#define VITALS_FLEET_H

#include <poll.h>

#include "tui_app.h"

#define FLEET_MAX_HOSTS 16
#define FLEET_GPU_ROWS 2

typedef enum { FS_IDLE, FS_CONNECTING, FS_LIVE, FS_DOWN } fstate_t;

typedef struct {
    const char *name, *addr;
    size_t idx;
    bool has_conn;
    conn_t conn;
    int pend_fd;
    uint64_t pend_until_ns;
    fstate_t state;
    dir_t dir;
    info_t info;
    bool have;
    int64_t last_t;
    uint64_t last_frame_ns, reconnect_at_ns, backoff_ms;
    uint32_t interval_s;
    bool dup, prefilled, filled;
    hist_t h_cpu, h_gpu[FLEET_GPU_ROWS], h_ram, h_watts;
    char pbuf[24];
} fhost_t;

typedef struct fleet {
    fhost_t *hosts;
    size_t n;
    size_t fd_host[FLEET_MAX_HOSTS];
    size_t fd_n;
    bool open_;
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
void fleet_draw(fleet_t *f, screen_t *s, const char *status, size_t status_len);
void fleet_mark_dup(fleet_t *f, fhost_t *h);
void fleet_push_hist(fhost_t *h);

#endif

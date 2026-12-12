/* Fleet view (fleet.zig). */
#include "fleet.h"

#include <errno.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>

#include "btheme.h"

static size_t minz(size_t a, size_t b) { return a < b ? a : b; }
static size_t maxz(size_t a, size_t b) { return a > b ? a : b; }
static size_t subz(size_t a, size_t b) { return a > b ? a - b : 0; }

#define PREFILL_SAMPLES 300
static const char *const prefill_names[] = {"cpu",     "mem.used", "mem.total", "p.sys",     "p.cpu",     "p.gpu",     "p.ane",
                                            "p.dram",  "p.display", "p.apu",    "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"};

fleet_t *fleet_new(const host_t *hosts, size_t n) {
    fleet_t *f = xcalloc(1, sizeof *f);
    f->n = n < FLEET_MAX_HOSTS ? n : FLEET_MAX_HOSTS;
    f->extra = n - f->n;
    f->grid.cols = 1;
    f->hosts = xcalloc(f->n ? f->n : 1, sizeof *f->hosts);
    for (size_t i = 0; i < f->n; i++) {
        fhost_t *h = &f->hosts[i];
        h->name = hosts[i].name;
        h->addr = hosts[i].addr;
        h->idx = i;
        h->pend_fd = -1;
        h->interval_s = 1;
        dir_init(&h->dir);
    }
    return f;
}

void fleet_free(fleet_t *f) {
    fleet_close(f);
    for (size_t i = 0; i < f->n; i++) dir_free(&f->hosts[i].dir);
    free(f->hosts);
    free(f);
}

/* ------------------------------------------------------------ connections */

/* A name lookup on its own thread, so slow DNS never freezes the UI. The
 * fleet abandons a lookup it no longer wants; whichever side finishes last
 * frees it (state: running -> done or abandoned). */
enum { RES_RUNNING, RES_DONE, RES_ABANDONED };
struct resolve {
    atomic_int state;
    char host[256], port[16];
    size_t n;
    struct sockaddr_storage addrs[FLEET_MAX_ADDRS];
    socklen_t lens[FLEET_MAX_ADDRS];
    int fams[FLEET_MAX_ADDRS];
};

static void res_lookup(struct resolve *r) {
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(r->host, r->port, &hints, &res) != 0 || !res) return;
    for (struct addrinfo *ai = res; ai; ai = ai->ai_next) {
        if (r->n == FLEET_MAX_ADDRS) break;
        if (!ai->ai_addr || ai->ai_addrlen > sizeof(struct sockaddr_storage)) continue;
        memset(&r->addrs[r->n], 0, sizeof r->addrs[r->n]);
        memcpy(&r->addrs[r->n], ai->ai_addr, ai->ai_addrlen);
        r->lens[r->n] = ai->ai_addrlen;
        r->fams[r->n] = ai->ai_family;
        r->n++;
    }
    freeaddrinfo(res);
}

static void *res_run(void *arg) {
    struct resolve *r = arg;
    res_lookup(r);
    /* the fleet gave up on it meanwhile: free it here */
    int want = RES_RUNNING;
    if (!atomic_compare_exchange_strong(&r->state, &want, RES_DONE)) free(r);
    return NULL;
}

static struct resolve *res_start(const char *host, const char *port) {
    struct resolve *r = calloc(1, sizeof *r);
    if (!r) return NULL;
    atomic_init(&r->state, RES_RUNNING);
    snprintf(r->host, sizeof r->host, "%s", host);
    snprintf(r->port, sizeof r->port, "%s", port);
    pthread_t th;
    pthread_attr_t at;
    pthread_attr_init(&at);
    pthread_attr_setdetachstate(&at, PTHREAD_CREATE_DETACHED);
    int rc = pthread_create(&th, &at, res_run, r);
    pthread_attr_destroy(&at);
    if (rc != 0) {
        /* no thread: resolve here (blocking, as before) */
        res_lookup(r);
        atomic_store(&r->state, RES_DONE);
    }
    return r;
}

/* The fleet no longer wants the answer. */
static void res_abandon(struct resolve *r) {
    int want = RES_RUNNING;
    if (!atomic_compare_exchange_strong(&r->state, &want, RES_ABANDONED)) free(r);
}

static void schedule(fhost_t *h) {
    h->backoff_ms = h->backoff_ms == 0 ? 1000 : (h->backoff_ms * 2 < 10000 ? h->backoff_ms * 2 : 10000);
    h->reconnect_at_ns = mono_ns() + h->backoff_ms * 1000000ull;
    h->state = FS_DOWN;
}

static void failed(fhost_t *h) {
    if (h->pend_fd != VSOCK_INVALID) sock_close(h->pend_fd);
    h->pend_fd = VSOCK_INVALID;
    if (h->res) res_abandon(h->res);
    h->res = NULL;
    schedule(h);
}

void fleet_lost(fhost_t *h) {
    if (h->has_conn) conn_close(&h->conn);
    h->has_conn = false;
    schedule(h);
}
#define lost fleet_lost

void fleet_established(fhost_t *h, vsock_t fd) {
    conn_init(&h->conn, fd);
    h->has_conn = true;
    buf_t b = {0};
    size_t at = frame_begin(&b, 'i');
    frame_end(&b, at);
    at = frame_begin(&b, 's');
    frame_end(&b, at);
    int r = conn_send(&h->conn, b.p, b.len);
    buf_free(&b);
    if (r) {
        lost(h);
        return;
    }
    h->state = FS_LIVE;
    h->live_seen = false;
    h->prefilled = false;
    h->filled = false;
    h->backoff_ms = 0;
    h->reconnect_at_ns = 0;
    h->last_frame_ns = mono_ns();
}
#define established fleet_established

/* Non-blocking connect to the next address of the lookup; every address
 * failed: down (retried with backoff). */
void fleet_connect_next(fleet_t *f, fhost_t *h) {
    (void)f;
    sock_init();
    for (; h->addr_i < h->n_addrs; h->addr_i++) {
        size_t i = h->addr_i;
#ifdef _WIN32
        SOCKET raw = socket(h->fams[i], SOCK_STREAM, 0);
        if (raw == INVALID_SOCKET) continue;
        vsock_t fd = (vsock_t)raw;
#else
        vsock_t fd = socket(h->fams[i], SOCK_STREAM, 0);
        if (fd < 0) continue;
#endif
        sock_set_cloexec(fd);
        sock_set_nonblock(fd, true);
        int cr = connect(fd, (const struct sockaddr *)&h->addrs[i], h->lens[i]);
        if (cr == 0) {
            sock_set_nonblock(fd, false);
            established(h, fd);
            return;
        }
        if (!sock_inprogress()) {
            sock_close(fd);
            continue;
        }
        h->pend_fd = fd;
        h->pend_until_ns = mono_ns() + 3000000000ull;
        return;
    }
    failed(h);
}

/* The pending connect failed or timed out: the next address, if any. */
static void pend_failed(fleet_t *f, fhost_t *h) {
    if (h->pend_fd != VSOCK_INVALID) sock_close(h->pend_fd);
    h->pend_fd = VSOCK_INVALID;
    h->addr_i++;
    fleet_connect_next(f, h);
}

/* A finished lookup: connect to its first address. */
static void take_resolve(fleet_t *f, fhost_t *h) {
    struct resolve *r = h->res;
    if (!r || atomic_load(&r->state) != RES_DONE) return;
    h->res = NULL;
    h->n_addrs = r->n;
    memcpy(h->addrs, r->addrs, r->n * sizeof *r->addrs);
    memcpy(h->lens, r->lens, r->n * sizeof *r->lens);
    memcpy(h->fams, r->fams, r->n * sizeof *r->fams);
    free(r);
    h->addr_i = 0;
    fleet_connect_next(f, h);
}

static void start_connect(fleet_t *f, fhost_t *h) {
    h->state = FS_CONNECTING;
    const char *addr = h->addr;
#ifdef _WIN32
    if (win_is_local_addr(addr)) {
        vsock_t fd = proto_connect(addr);
        if (fd == VSOCK_INVALID) failed(h);
        else established(h, fd);
        return;
    }
#else
    const char *path = starts_with(addr, "unix:") ? addr + 5 : addr;
    if (path[0] == '/' || path[0] == '.') {
        vsock_t fd = proto_connect(addr);
        if (fd == VSOCK_INVALID) failed(h);
        else established(h, fd);
        return;
    }
#endif
    const char *colon = strrchr(addr, ':');
    const char *hp = addr, *pp = colon ? colon + 1 : "7777";
    size_t hl = colon ? (size_t)(colon - addr) : strlen(addr);
    /* std.mem.trim(host, "[]") */
    while (hl > 0 && (*hp == '[' || *hp == ']')) hp++, hl--;
    while (hl > 0 && (hp[hl - 1] == '[' || hp[hl - 1] == ']')) hl--;
    char host[256], port[16];
    if (hl >= sizeof host || strlen(pp) >= sizeof port) {
        failed(h);
        return;
    }
    memcpy(host, hp, hl);
    host[hl] = 0;
    snprintf(port, sizeof port, "%s", pp);
    /* resolved again on every attempt (addresses change); the answer is
     * picked up by tick() */
    h->res = res_start(host, port);
    if (!h->res) {
        failed(h);
        return;
    }
    h->pend_until_ns = mono_ns() + 10000000000ull;
    take_resolve(f, h);
}

void fleet_open(fleet_t *f) {
    f->open_ = true;
    for (size_t i = 0; i < f->n; i++) {
        fhost_t *h = &f->hosts[i];
        h->backoff_ms = 0;
        h->reconnect_at_ns = 0;
        if (!h->has_conn && h->pend_fd < 0 && !h->res && !h->dup) start_connect(f, h);
    }
}

void fleet_close(fleet_t *f) {
    f->open_ = false;
    for (size_t i = 0; i < f->n; i++) {
        fhost_t *h = &f->hosts[i];
        if (h->has_conn) conn_close(&h->conn);
        h->has_conn = false;
        if (h->pend_fd != VSOCK_INVALID) sock_close(h->pend_fd);
        h->pend_fd = VSOCK_INVALID;
        if (h->res) res_abandon(h->res);
        h->res = NULL;
        h->reconnect_at_ns = 0;
        h->state = FS_IDLE;
    }
}

size_t fleet_fds(fleet_t *f, vpollfd_t *out, size_t cap) {
    f->fd_n = 0;
    if (!f->open_) return 0;
    for (size_t i = 0; i < f->n; i++) {
        if (f->fd_n == cap) break;
        fhost_t *h = &f->hosts[i];
        if (h->has_conn) out[f->fd_n] = (vpollfd_t){h->conn.fd, POLLIN, 0};
        else if (h->pend_fd != VSOCK_INVALID) out[f->fd_n] = (vpollfd_t){h->pend_fd, POLLOUT, 0};
        else continue;
        f->fd_host[f->fd_n] = i;
        f->fd_n++;
    }
    return f->fd_n;
}

/* ------------------------------------------------------------ frames */

static double ram_pct(const look_t *l) {
    double u = look_get(l, "mem.used"), t = look_get(l, "mem.total");
    if (is_nil(u) || is_nil(t)) return nil();
    return t > 0 ? 100 * u / t : nil();
}

void fleet_push_hist(fhost_t *h) {
    look_t l = look_dir(&h->dir);
    hist_push(&h->h_cpu, dir_get(&h->dir, "cpu"));
    gpudesc_t gd[MAX_GPUS];
    size_t ng = gpus_of(&h->info, gd, MAX_GPUS);
    for (size_t i = 0; i < FLEET_GPU_ROWS; i++) {
        char kb[32];
        hist_push(&h->h_gpu[i], i < ng ? dir_get(&h->dir, fmtb(kb, sizeof kb, "%s.u", gd[i].prefix)) : nil());
    }
    hist_push(&h->h_ram, ram_pct(&l));
    hist_push(&h->h_watts, power_of(&h->info, &l).total);
}

static void prefill(fhost_t *h) {
    h->prefilled = true;
    if (!h->has_conn) return;
    str_t names[24];
    size_t n = 0;
    for (size_t i = 0; i < ARRAY_LEN(prefill_names); i++) names[n++] = str_c(prefill_names[i]);
    gpudesc_t gd[MAX_GPUS];
    size_t ng = gpus_of(&h->info, gd, MAX_GPUS);
    char kb[MAX_GPUS][2][16];
    for (size_t i = 0; i < ng; i++) {
        if (n + 2 > 24) break;
        names[n++] = str_c(fmtb(kb[i][0], 16, "%s.u", gd[i].prefix));
        names[n++] = str_c(fmtb(kb[i][1], 16, "%s.pw", gd[i].prefix));
    }
    uint32_t step = h->interval_s;
    int64_t end = now_s();
    buf_t b = {0};
    encode_query(&b, end - (int64_t)PREFILL_SAMPLES * step, end, step, names, n);
    conn_send(&h->conn, b.p, b.len);
    buf_free(&b);
}

static void on_result(fhost_t *h, const uint8_t *payload, size_t len) {
    rframe_t r;
    if (decode_result(payload, len, &r)) return;
    str_t *names = xcalloc(r.ns ? r.ns : 1, sizeof *names);
    for (size_t i = 0; i < r.ns; i++) names[i] = r.series[i].name;
    strmap_t m = {0};
    strmap_build(&m, names, r.ns);
    gpudesc_t gd[MAX_GPUS];
    size_t ng = gpus_of(&h->info, gd, MAX_GPUS);
    hist_clear(&h->h_cpu);
    hist_clear(&h->h_ram);
    hist_clear(&h->h_watts);
    for (size_t g = 0; g < FLEET_GPU_ROWS; g++) hist_clear(&h->h_gpu[g]);
    size_t first = r.nb > HIST_N ? r.nb - HIST_N : 0; /* the rings keep HIST_N */
    for (size_t i = first; i < r.nb; i++) {
        look_t lk = {0, &r, &m, names, i};
        hist_push(&h->h_cpu, look_get(&lk, "cpu"));
        for (size_t gi = 0; gi < FLEET_GPU_ROWS; gi++) {
            char kb[16];
            hist_push(&h->h_gpu[gi], gi < ng ? look_get(&lk, fmtb(kb, sizeof kb, "%s.u", gd[gi].prefix)) : nil());
        }
        hist_push(&h->h_ram, ram_pct(&lk));
        hist_push(&h->h_watts, power_of(&h->info, &lk).total);
    }
    if (h->have) fleet_push_hist(h);
    h->filled = true;
    strmap_free(&m);
    free(names);
    rframe_free(&r);
}

/* Hide every host that reports the same name as an earlier, visible one.
 * Run over all hosts after each info frame, so the earlier entry wins
 * whichever host answers first. */
void fleet_mark_dups(fleet_t *f) {
    for (size_t i = 0; i < f->n; i++) {
        fhost_t *h = &f->hosts[i];
        if (h->dup) continue;
        const char *name = info_get(&h->info, "host");
        if (!name) continue;
        for (size_t j = 0; j < i; j++) {
            fhost_t *o = &f->hosts[j];
            if (o->dup) continue;
            const char *on = info_get(&o->info, "host");
            if (!on || strcmp(on, name) != 0) continue;
            /* hidden for good: drop its connection, and a reconnect in
             * progress (its info is kept from the last connection) */
            h->dup = true;
            if (h->has_conn) conn_close(&h->conn);
            h->has_conn = false;
            if (h->pend_fd != VSOCK_INVALID) sock_close(h->pend_fd);
            h->pend_fd = VSOCK_INVALID;
            if (h->res) res_abandon(h->res);
            h->res = NULL;
            h->reconnect_at_ns = 0;
            h->state = FS_IDLE;
            break;
        }
    }
}

static void on_directory(fhost_t *h, const uint8_t *p, size_t len) {
    rd_t r = rd_init(p, len);
    uint32_t gen;
    uint16_t n;
    if (rd_u32(&r, &gen) || rd_u16(&r, &n)) return;
    dir_reset(&h->dir, n);
    for (size_t i = 0; i < n; i++) {
        str_t name;
        uint32_t scale;
        if (rd_str16(&r, &name) || rd_u32(&r, &scale)) {
            h->dir.n = i;
            break;
        }
        dir_set(&h->dir, i, name.p, name.n, scale);
    }
    dir_index(&h->dir);
}

void fleet_on_live(fhost_t *h, const uint8_t *p, size_t len);
#define on_live fleet_on_live
void fleet_on_live(fhost_t *h, const uint8_t *p, size_t len) {
    rd_t r = rd_init(p, len);
    int64_t t;
    uint16_t n;
    if (rd_i64(&r, &t) || rd_u16(&r, &n)) return;
    for (size_t i = 0; i < n; i++) {
        int32_t v;
        if (rd_i32(&r, &v)) return;
        if (i < h->dir.n) h->dir.vals[i] = v == PROTO_NONE ? MISSING : v;
    }
    h->last_t = t;
    h->have = true;
    h->live_seen = true;
    fleet_push_hist(h);
}

static void on_top(fhost_t *h, const uint8_t *p, size_t len) {
    phdr_t hdr;
    prow_t row;
    if (procs_parse((const char *)p, len, &hdr, &row, 1) == 0) {
        h->top_len = 0;
        return;
    }
    /* 32 characters, then at most 32 bytes ending on a character boundary
     * (a daemon other than ours may send any name) */
    size_t n = utf8_prefix(row.name.p, ucut(row.name.p, row.name.n, 32), 32);
    memcpy(h->top_name, row.name.p, n);
    h->top_name[n] = 0;
    h->top_len = n;
    h->has_top_cpu = row.has_cpu;
    h->top_cpu = row.cpu;
}

void fleet_on_frame(fleet_t *f, fhost_t *h, uint8_t ty, const uint8_t *p, size_t n) {
    switch (ty) {
    case 'D':
        on_directory(h, p, n);
        if (!h->prefilled) prefill(h);
        break;
    case 'L': on_live(h, p, n); break;
    case 'R': on_result(h, p, n); break;
    case 'P': on_top(h, p, n); break;
    case 'I': {
        info_set(&h->info, (const char *)p, n);
        double iv = info_num(&h->info, "interval");
        /* Zig 4b59f09: @intFromFloat(@max(1, iv)) panics on huge values */
        if (has(iv)) h->interval_s = iv >= 3600 ? 3600 : iv < 1 ? 1 : (uint32_t)iv;
        /* a duplicate's connection is closed: drain's loop ends */
        fleet_mark_dups(f);
        break;
    }
    default: break;
    }
}

static void drain(fleet_t *f, fhost_t *h) {
    uint8_t ty;
    const uint8_t *p;
    size_t n;
    while (h->has_conn && conn_poll(&h->conn, &ty, &p, &n) == 1) fleet_on_frame(f, h, ty, p, n);
}

bool fleet_handle(fleet_t *f, const vpollfd_t *pfds, size_t n) {
    bool changed = false;
    for (size_t k = 0; k < n && k < f->fd_n; k++) {
        if (pfds[k].revents == 0) continue;
        fhost_t *h = &f->hosts[f->fd_host[k]];
        changed = true;
        if (h->pend_fd != VSOCK_INVALID && (vsock_t)pfds[k].fd == h->pend_fd) {
            int err = sock_get_error(h->pend_fd);
            if (err != 0 || (pfds[k].revents & (POLLERR | POLLHUP | POLLNVAL))) {
                pend_failed(f, h);
                continue;
            }
            vsock_t fd = h->pend_fd;
            h->pend_fd = VSOCK_INVALID;
            sock_set_nonblock(fd, false);
            established(h, fd);
            continue;
        }
        if (h->has_conn) {
            int r = conn_fill(&h->conn, 0);
            if (r == 0) {
                lost(h);
                continue;
            }
            if (r == 1) {
                h->last_frame_ns = mono_ns();
                drain(f, h);
            }
        }
    }
    return changed;
}

bool fleet_tick(fleet_t *f) {
    if (!f->open_) return false;
    uint64_t now = mono_ns();
    bool changed = false;
    for (size_t i = 0; i < f->n; i++) {
        fhost_t *h = &f->hosts[i];
        if (h->dup) continue;
        if (h->res) {
            take_resolve(f, h);
            if (!h->res) changed = true;
            else if (now >= h->pend_until_ns) {
                failed(h); /* a lookup that does not finish */
                changed = true;
            }
        }
        if (h->pend_fd >= 0 && now >= h->pend_until_ns) {
            pend_failed(f, h);
            changed = true;
        }
        const char *pk = info_get(&h->info, "procs");
        if (h->has_conn && h->have && pk && pk[0] && (now < h->top_req_ns ? 0 : now - h->top_req_ns) >= 5000000000ull) {
            h->top_req_ns = now;
            static const uint8_t req[8] = {4, 0, 0, 0, 'p', 0, 1, 0}; /* cpu, n = 1 */
            conn_send(&h->conn, req, 8);
        }
        if (h->has_conn) {
            uint64_t quiet = 3ull * h->interval_s * 1000000000ull;
            if (quiet < 10000000000ull) quiet = 10000000000ull;
            if (now > h->last_frame_ns && now - h->last_frame_ns > quiet) {
                lost(h);
                changed = true;
            }
        }
        if (!h->has_conn && h->pend_fd < 0 && h->reconnect_at_ns != 0 && now >= h->reconnect_at_ns) {
            h->reconnect_at_ns = 0;
            start_connect(f, h);
            changed = true;
        }
    }
    return changed;
}

int fleet_timeout_ms(fleet_t *f) {
    if (!f->open_) return 1000;
    uint64_t now = mono_ns();
    uint64_t t = 1000ull * 1000000ull;
    for (size_t i = 0; i < f->n; i++) {
        fhost_t *h = &f->hosts[i];
        if (h->reconnect_at_ns != 0) t = minz(t, subz(h->reconnect_at_ns, now));
        if (h->pend_fd >= 0) t = minz(t, subz(h->pend_until_ns, now));
        /* a lookup is checked for its answer every 50 ms */
        if (h->res) t = minz(t, 50000000ull);
    }
    return (int)(t / 1000000ull + 1);
}

void fleet_gather(fleet_t *f, uint64_t ms) {
    uint64_t until = mono_ns() + ms * 1000000ull;
    while (mono_ns() < until) {
        bool done = true, resolving = false;
        for (size_t i = 0; i < f->n; i++) {
            fhost_t *h = &f->hosts[i];
            if (!h->dup && !(h->live_seen && h->filled) && h->state != FS_DOWN) done = false;
            if (h->res) {
                take_resolve(f, h);
                resolving = resolving || h->res;
            }
        }
        if (done) break;
        vpollfd_t pfds[FLEET_MAX_HOSTS];
        size_t n = fleet_fds(f, pfds, FLEET_MAX_HOSTS);
        if (n == 0 && !resolving) break;
        sock_poll(pfds, n, resolving ? 20 : 100);
        fleet_handle(f, pfds, n);
        /* only pending-connect timeouts here: no reconnects in a dump */
        uint64_t now = mono_ns();
        for (size_t i = 0; i < f->n; i++)
            if (f->hosts[i].pend_fd >= 0 && now >= f->hosts[i].pend_until_ns) pend_failed(f, &f->hosts[i]);
    }
}

/* ------------------------------------------------------------ drawing */

#define T (&btheme_cur)
static style_t st(ink_t k) { return st_ink(k); }
static style_t title_st(void) { return (style_t){T->title, 0, true, false}; }
static style_t hi_st(void) { return (style_t){T->hi_fg, 0, true, false}; }
static style_t gtext(void) { return st(T->graph_text); }
static style_t warn_st(void) { return st(T->available.e); }
static style_t pct_style(double p) {
    if (is_nil(p)) return st(T->inactive_fg);
    return st(grad_at(T->cpu, p / 100));
}
static const style_t boldst = {0, 0, true, false};
static const style_t plain = {0, 0, false, false};

typedef struct {
    size_t x, y, w, h;
} frect_t;
typedef struct {
    screen_t *s;
    frect_t r;
} freg_t;

static void g_put(freg_t g, size_t x, size_t y, uint32_t ch, style_t sty) {
    if (x >= g.r.w || y >= g.r.h) {
        g.s->clipped++;
        return;
    }
    scr_put(g.s, g.r.x + x, g.r.y + y, ch, sty);
}
static size_t g_textn(freg_t g, size_t x, size_t y, const char *str, size_t n, style_t sty) {
    if (n == 0) return 0;
    if (x >= g.r.w || y >= g.r.h) {
        g.s->clipped++;
        return 0;
    }
    return scr_textn(g.s, g.r.x + x, g.r.y + y, str, n, sty, g.r.w - x);
}
static size_t g_text(freg_t g, size_t x, size_t y, const char *str, style_t sty) {
    return g_textn(g, x, y, str, strlen(str), sty);
}
static void g_text_r(freg_t g, size_t end, size_t y, const char *str, style_t sty) {
    size_t n = ulen(str);
    if (n == 0 || n > end) return;
    g_text(g, end - n, y, str, sty);
}
static freg_t g_sub(freg_t g, size_t x, size_t y, size_t w, size_t h) {
    size_t cx = minz(x, g.r.w), cy = minz(y, g.r.h);
    return (freg_t){g.s, {g.r.x + cx, g.r.y + cy, minz(w, g.r.w - cx), minz(h, g.r.h - cy)}};
}
static void g_graph(freg_t g, size_t x, size_t y, size_t w, size_t h, const src_t *src, const gopts_t *o) {
    if (w == 0 || h == 0) return;
    if (x + w > g.r.w || y + h > g.r.h) {
        g.s->clipped++;
        return;
    }
    graph_draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o);
}
static void g_meter(freg_t g, size_t x, size_t w, double pct, grad_t grad) {
    if (w == 0) return;
    if (x + w > g.r.w || g.r.h == 0) {
        g.s->clipped++;
        return;
    }
    mopts_t o = {grad, T->meter_bg, false};
    graph_meter(g.s, g.r.x + x, g.r.y, w, pct, &o);
}

static void frame(screen_t *s, frect_t r, ink_t col) {
    freg_t g = {s, r};
    if (r.w < 2 || r.h < 2) return;
    style_t b = st(col);
    bool rd = btheme_opts.rounded;
    g_put(g, 0, 0, rd ? 0x256D : 0x250C, b);
    g_put(g, r.w - 1, 0, rd ? 0x256E : 0x2510, b);
    g_put(g, 0, r.h - 1, rd ? 0x2570 : 0x2514, b);
    g_put(g, r.w - 1, r.h - 1, rd ? 0x256F : 0x2518, b);
    for (size_t x = 1; x < r.w - 1; x++) {
        g_put(g, x, 0, 0x2500, b);
        g_put(g, x, r.h - 1, 0x2500, b);
    }
    for (size_t y = 1; y < r.h - 1; y++) {
        g_put(g, 0, y, 0x2502, b);
        g_put(g, r.w - 1, y, 0x2502, b);
    }
}

typedef struct {
    const char *t;
    size_t n;
    style_t st;
} fseg_t;
#define SEG(s, sty) ((fseg_t){(s), strlen(s), (sty)})

static size_t tag_width(const fseg_t *segs, size_t ns) {
    size_t n = 2;
    for (size_t i = 0; i < ns; i++) n += ulenn(segs[i].t, segs[i].n);
    return n;
}

static size_t tag(screen_t *s, frect_t r, size_t x, size_t y, ink_t col, const fseg_t *segs, size_t ns) {
    size_t w = tag_width(segs, ns);
    if (x < 1 || x + w + 1 > r.w || w == 2) return 0;
    freg_t g = {s, r};
    bool bottom = y > 0;
    g_put(g, x, y, bottom ? 0x2518 : 0x2510, st(col));
    size_t cx = x + 1;
    for (size_t i = 0; i < ns; i++) cx += g_textn(g, cx, y, segs[i].t, segs[i].n, segs[i].st);
    g_put(g, cx, y, bottom ? 0x2514 : 0x250C, st(col));
    return w;
}

static size_t tag_r(screen_t *s, frect_t r, size_t end, size_t y, ink_t col, const fseg_t *segs, size_t ns) {
    size_t w = tag_width(segs, ns);
    if (end < w + 1) return 0;
    return tag(s, r, end - w, y, col, segs, ns);
}

static void paint_theme(screen_t *s) {
    ink_t fg = T->main_fg, bgk = T->main_bg;
    for (size_t i = 0; i < s->w * s->h; i++) {
        cell_t *c = &s->back[i];
        if (ink_kind(c->st.fg) == INK_DEFAULT) c->st.fg = fg;
        if (btheme_opts.background && ink_kind(c->st.bg) == INK_DEFAULT) c->st.bg = bgk;
    }
}

static ink_t box_ink(size_t i) {
    switch (i % 4) {
    case 0: return T->cpu_box;
    case 1: return T->mem_box;
    case 2: return T->net_box;
    default: return T->proc_box;
    }
}

static const char *const superscript[] = {"¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"};

static const char *host_label(fhost_t *h) {
    const char *n = info_get(&h->info, "host");
    return masked(h->pbuf, sizeof h->pbuf, 1, "host ", h->idx + 1, n ? n : h->name);
}

const char *fleet_state_label(const fhost_t *h, char *buf, size_t cap, bool *warn) {
    uint64_t now = mono_ns();
    *warn = false;
    switch (h->state) {
    case FS_LIVE:
        if (h->have && h->live_seen) {
            uint64_t age = subz(now, h->last_frame_ns) / 1000000000ull;
            if (age > 2ull * h->interval_s) {
                *warn = true;
                return fmtb(buf, cap, "%llus ago", (unsigned long long)age);
            }
            return "live";
        }
        if (h->have) {
            *warn = true;
            return "reconnected · waiting…";
        }
        return "loading…";
    case FS_CONNECTING: return "connecting…";
    case FS_IDLE: return h->have ? "paused" : "";
    default: {
        uint64_t secs = (subz(h->reconnect_at_ns, now) + 1000000000ull - 1) / 1000000000ull;
        if (secs < 1) secs = 1;
        *warn = true;
        return h->have ? fmtb(buf, cap, "lost · retrying in %llus", (unsigned long long)secs)
                       : fmtb(buf, cap, "unreachable, retrying in %llus", (unsigned long long)secs);
    }
    }
}

/* "LBL ■■■■■■ 42% ⣀⣤⣶ right" */
static void meter_row(freg_t g, const char *label, double pct, const hist_t *hist, const char *right_in, grad_t grad) {
    size_t w = g.r.w;
    size_t lw = maxz(ulen(label), 3) + 1;
    char pb[16];
    if (w < lw + 5) {
        g_text(g, 0, 0, label, boldst);
        g_text_r(g, w, 0, has(pct) ? fmtb(pb, sizeof pb, "%s%%", zd(pct, 0)) : "n/a", pct_style(pct));
        return;
    }
    const char *right = right_in;
    if (w < lw + 5 + 4 + ulen(right) + 1) right = "";
    size_t rw = right[0] ? ulen(right) + 1 : 0;
    size_t room = w - lw - 5 - rw;
    size_t spark = room >= 24 ? room / 3 : 0;
    size_t mw = subz(room, spark > 0 ? spark + 1 : 0);
    g_text(g, 0, 0, label, boldst);
    if (mw > 0) g_meter(g, lw, mw, pct, grad);
    g_text_r(g, lw + mw + 5, 0, has(pct) ? fmtb(pb, sizeof pb, "%s%%", zd(pct, 0)) : "n/a", pct_style(pct));
    if (spark > 0) {
        src_t s = src_hist(hist);
        gopts_t o = gopts();
        o.top = 100;
        o.by_value = true;
        o.grad = grad;
        o.has_baseline = true;
        o.baseline = T->inactive_fg;
        g_graph(g, lw + mw + 6, 0, spark, 1, &s, &o);
    }
    if (right[0]) g_text_r(g, w, 0, right, plain);
}

static void ram_row(freg_t g, const dir_t *d) {
    double total = dir_get(d, "mem.total");
    if (is_nil(total)) return;
    const char *comp_name = dir_has(d, "mem.comp") ? "mem.comp" : dir_has(d, "zram.mem") ? "zram.mem" : NULL;
    double v[4] = {or_else(dir_get(d, "mem.app"), 0), or_else(dir_get(d, "mem.wired"), 0),
                   comp_name ? or_else(dir_get(d, comp_name), 0) : 0, 0};
    if (v[0] == 0 && v[1] == 0) v[0] = or_else(dir_get(d, "mem.used"), 0);
    double fr = or_else(dir_get(d, "mem.free"), 0);
    double rest = fmax(0, total - v[0] - v[1] - v[2] - fr);
    v[3] = fmin(or_else(dir_get(d, "mem.cache"), rest), rest);
    double used = v[0] + v[1] + v[2];
    double pct = 100 * used / fmax(total, 1);
    size_t w = g.r.w;
    char b1[16], b2[16], tb[40];
    const char *right = fmtb(tb, sizeof tb, "%s/%s", human(b1, sizeof b1, used * 1048576, ""), human(b2, sizeof b2, total * 1048576, ""));
    if (w < 4 + 5 + 4 + ulen(right) + 1) right = "";
    size_t rw = right[0] ? ulen(right) + 1 : 0;
    g_text(g, 0, 0, "RAM", boldst);
    size_t bw = subz(w, 4 + 5 + rw);
    ink_t u = T->used.e, c = T->cached.e;
    ink_t inks[4] = {u, T->available.e,
                     ink_rgb((uint8_t)(((unsigned)ink_r(u) + ink_r(c)) / 2), (uint8_t)(((unsigned)ink_g(u) + ink_g(c)) / 2),
                             (uint8_t)(((unsigned)ink_b(u) + ink_b(c)) / 2)),
                     T->cached.m};
    if (bw > 0) {
        double acc = 0;
        size_t drawn = 0;
        for (size_t k = 0; k < 4; k++) {
            acc += v[k];
            size_t upto = (size_t)round(fmax(0, fmin(acc / total, 1)) * (double)bw);
            for (; drawn < upto; drawn++) g_put(g, 4 + drawn, 0, 0x25A0, st(inks[k]));
        }
        for (; drawn < bw; drawn++) g_put(g, 4 + drawn, 0, 0x25A0, st(T->meter_bg));
    }
    char pb[16];
    if (w >= 4 + bw + 5) g_text_r(g, 4 + bw + 5, 0, fmtb(pb, sizeof pb, "%s%%", zd(pct, 0)), pct_style(pct));
    if (right[0]) g_text_r(g, w, 0, right, plain);
}

static void info_row(freg_t g, fhost_t *h) {
    const dir_t *d = &h->dir;
    char bufs[5][48];
    const char *parts[5];
    size_t np = 0;
    double rx = 0, tx = 0, disk = nil(), tmax = nil();
    bool any_net = false;
    for (size_t k = 0; k < d->n; k++) {
        const char *name = d->names[k].p;
        size_t nl = strlen(name);
        if (starts_with(name, "n.")) {
            bool is_rx = ends_with(name, ".rx");
            if (!is_rx && !ends_with(name, ".tx")) continue;
            if (nl < 5) continue; /* Zig slices name[2 .. len-3] unchecked */
            char kb[64];
            if (!*fmtb(kb, sizeof kb, "if.%.*s", (int)(nl - 5), name + 2)) continue;
            const char *kind = info_get(&h->info, kb);
            if (!kind) kind = "";
            if (strcmp(kind, "ether") != 0 && strcmp(kind, "wifi") != 0) continue;
            double v = dir_get(d, name);
            if (is_nil(v)) continue;
            any_net = true;
            if (is_rx) rx += v * 1024;
            else tx += v * 1024;
        } else if (starts_with(name, "d.") && ends_with(name, ".u")) {
            double u = dir_get(d, name);
            if (has(u)) disk = fmax(or_else(disk, 0), u);
        } else if (starts_with(name, "t.") || (nl > 3 && name[1] >= '0' && name[1] <= '9' && ends_with(name, ".t"))) {
            double t = dir_get(d, name);
            if (has(t) && t > 0 && t < 150) tmax = fmax(or_else(tmax, 0), t);
        }
    }
    if (any_net) {
        char b1[16], b2[16];
        parts[np] = fmtb(bufs[np], 48, "▼%s ▲%s", human(b1, sizeof b1, rx, "/s"), human(b2, sizeof b2, tx, "/s"));
        np++;
    }
    if (has(disk)) {
        parts[np] = fmtb(bufs[np], 48, "disk %s%%", zd(disk, 0));
        np++;
    }
    if (has(tmax)) {
        parts[np] = fmtb(bufs[np], 48, "max %s°C", zd(tmax, 0));
        np++;
    }
    double l = dir_get(d, "load1");
    if (has(l)) {
        parts[np] = fmtb(bufs[np], 48, "load %s", zd(l, 1));
        np++;
    }
    /* the busiest process (its name hidden at privacy 2) */
    if (h->top_len > 0 && h->has_top_cpu) {
        parts[np] = g_privacy >= 2 ? fmtb(bufs[np], 48, "top %s%%", zd(h->top_cpu, 0))
                                   : fmtb(bufs[np], 48, "top %s %s%%", h->top_name, zd(h->top_cpu, 0));
        np++;
    }
    size_t x = 0;
    for (size_t i = 0; i < np; i++) {
        size_t sep = i > 0 ? 3 : 0;
        if (x + sep + ulen(parts[i]) > g.r.w) continue;
        if (i > 0 && x > 0) x += g_text(g, x, 0, " · ", gtext());
        x += g_text(g, x, 0, parts[i], plain);
    }
}

static void body(freg_t in, fhost_t *h) {
    const dir_t *d = &h->dir;
    gpudesc_t gd[MAX_GPUS];
    size_t ng_all = gpus_of(&h->info, gd, MAX_GPUS);
    size_t H = in.r.h;
    bool has_ram = dir_has(d, "mem.total");
    size_t want_gpu = minz(ng_all, FLEET_GPU_ROWS);
    size_t left = subz(H, 1);
    bool ram_on = has_ram && left > 0;
    if (ram_on) left--;
    bool info_on = left > 0;
    if (info_on) left--;
    want_gpu = minz(want_gpu, left);
    left -= want_gpu;
    size_t y = 0;
    if (left >= 2) {
        size_t gh = left, w = in.r.w;
        bool mirror = want_gpu > 0 && gh >= 4;
        size_t up_h = mirror ? gh - gh / 2 : gh;
        src_t sc = src_hist(&h->h_cpu);
        gopts_t o = gopts();
        o.grad = T->cpu;
        g_graph(in, 0, 0, w, up_h, &sc, &o);
        if (mirror) {
            src_t sg = src_hist(&h->h_gpu[0]);
            gopts_t o2 = o;
            o2.down = true;
            g_graph(in, 0, up_h, w, gh - up_h, &sg, &o2);
        }
        g_text(in, 0, 0, "cpu", gtext());
        if (mirror) g_text(in, 0, gh - 1, "gpu", gtext());
        y = gh;
    }
    {
        char tb[24] = "";
        double t = dir_get(d, "t.cpu");
        if (has(t)) fmtb(tb, sizeof tb, "%s°C", zd(t, 0));
        meter_row(g_sub(in, 0, y, in.r.w, 1), "CPU", dir_get(d, "cpu"), &h->h_cpu, tb, T->cpu);
        y++;
    }
    for (size_t gi = 0; gi < want_gpu; gi++) {
        const char *pre = gd[gi].prefix;
        char k[3][32];
        bool amd = gd[gi].kind == GK_AMD;
        double used = dir_get(d, fmtb(k[0], 32, "%s.%s", pre, amd ? "vram" : "mem"));
        double total = dir_get(d, fmtb(k[1], 32, "%s.%s", pre, amd ? "vramt" : "memt"));
        char rb[40] = "", b1[16], b2[16];
        if (has(used) && has(total) && total > 0)
            fmtb(rb, sizeof rb, "%s/%s", human(b1, sizeof b1, used * 1048576, ""), human(b2, sizeof b2, total * 1048576, ""));
        char lb[8];
        const char *label = ng_all > 1 ? fmtb(lb, sizeof lb, "GPU%zu", gi) : "GPU";
        meter_row(g_sub(in, 0, y, in.r.w, 1), label, dir_get(d, fmtb(k[2], 32, "%s.u", pre)), &h->h_gpu[gi], rb, T->cpu);
        y++;
    }
    if (ram_on) {
        ram_row(g_sub(in, 0, y, in.r.w, 1), d);
        y++;
    }
    if (info_on) info_row(g_sub(in, 0, y, in.r.w, 1), h);
}

static void host_box(screen_t *s, frect_t r, fhost_t *h, size_t i) {
    if (r.w < 4 || r.h < 2) return;
    ink_t col = box_ink(i);
    frame(s, r, col);
    const char *num = h->idx < 9 ? superscript[h->idx] : "";
    const char *name = host_label(h);
    size_t nl = ucut(name, strlen(name), subz(r.w, 6));
    size_t x = 2;
    fseg_t ts[2] = {SEG(num, hi_st()), {name, nl, title_st()}};
    x += tag(s, r, x, 0, col, ts, 2);
    char sb[64];
    bool warn;
    const char *sl = fleet_state_label(h, sb, sizeof sb, &warn);
    double pw = nil();
    if (h->have) {
        look_t l = look_dir(&h->dir);
        pw = power_of(&h->info, &l).total;
    }
    size_t end = r.w - 1;
    if (has(pw)) {
        char pb[24], wb[16];
        const char *t = fmtb(pb, sizeof pb, "↯%s", watts_str(wb, sizeof wb, pw));
        fseg_t ps = SEG(t, st(T->available.e));
        if (end > x + ulen(t) + 4) end = subz(end, tag_r(s, r, end, 0, col, &ps, 1));
    }
    double bp = h->have ? dir_get(&h->dir, "batt") : nil();
    if (has(bp)) {
        bool charging = or_else(dir_get(&h->dir, "ac"), 0) > 0;
        const char *sym = bp >= 99.5 && charging ? "■" : charging ? "▲" : "▼";
        char bb[24];
        const char *bt = fmtb(bb, sizeof bb, "BAT%s %s%%", sym, zd(bp, 0));
        style_t bst = bp < 20 && !charging ? warn_st() : title_st();
        size_t mw = 8;
        fseg_t bs = SEG(bt, bst);
        if (end > x + ulen(bt) + mw + 3 + 12) {
            size_t w = ulen(bt) + 1 + mw + 2;
            size_t bx = end - w;
            tag(s, r, bx, 0, col, &bs, 1);
            size_t mx = bx + 1 + ulen(bt);
            scr_put(s, r.x + mx, r.y, ' ', plain);
            mopts_t mo = {T->cpu, T->meter_bg, true};
            graph_meter(s, r.x + mx + 1, r.y, mw, bp, &mo);
            scr_put(s, r.x + mx + 1 + mw, r.y, 0x250C, st(col));
            end = bx;
        } else if (end > x + ulen(bt) + 4 + 12) end = subz(end, tag_r(s, r, end, 0, col, &bs, 1));
    }
    fseg_t ss = SEG(sl, warn ? warn_st() : gtext());
    if (sl[0] && end > x + ulen(sl) + 3) tag_r(s, r, end, 0, col, &ss, 1);
    const char *model = info_get(&h->info, "cpu");
    if (model && r.h > 2 && g_privacy < 2) {
        size_t ml = ucut(model, strlen(model), subz(r.w, 8));
        fseg_t ms = {model, ml, gtext()};
        if (ulenn(model, ml) > 4) tag(s, r, 2, r.h - 1, col, &ms, 1);
    }
    freg_t in = g_sub((freg_t){s, r}, 1, 1, r.w - 2, r.h - 2);
    if (in.r.w == 0 || in.r.h == 0) return;
    if (!h->have) {
        const char *msg = sl[0] ? sl : "waiting…";
        size_t mn = ucut(msg, strlen(msg), in.r.w);
        g_textn(in, subz(in.r.w, ulenn(msg, mn)) / 2, in.r.h / 2, msg, mn, warn ? warn_st() : gtext());
        return;
    }
    body(in, h);
}

size_t fgrid_row_h(fgrid_t g, size_t ri) {
    if (g.vis == 0) return 0;
    return g.avail / g.vis + (ri < g.avail % g.vis ? 1 : 0);
}

fgrid_t fleet_grid_for(size_t w, size_t h, size_t n, size_t scroll) {
    /* columns: in a short pane (under 24 rows) the hosts sit side by side,
     * as many as get 32 columns each; otherwise two on wide screens, or when
     * one column would leave boxes shorter than their content */
    fgrid_t g = {1, 0, 0, 0, 0, h >= 12};
    g.avail = g.footer ? h - 1 : h;
    if (n == 0) g.cols = 1;
    else if (h < 24) {
        g.cols = w / 32;
        if (g.cols < 1) g.cols = 1;
        if (g.cols > n) g.cols = n;
    } else g.cols = n >= 2 && (w >= 160 || (w >= 100 && g.avail / n < 6)) ? 2 : 1;
    g.rows = (n + g.cols - 1) / g.cols;
    g.vis = g.rows;
    if (g.rows > 0 && g.avail / g.rows < FLEET_CARD_MIN) {
        /* a short pane that scrolls gets a footer row for the "more" counts */
        if (!g.footer && h >= 4) {
            g.footer = true;
            g.avail = h - 1;
        }
        g.vis = g.avail / FLEET_CARD_MIN;
        if (g.vis < 1) g.vis = 1;
        if (g.vis > g.rows) g.vis = g.rows;
    }
    g.first = minz(scroll, g.rows - g.vis);
    return g;
}

/* Scrolling by card rows; true when something moved. */
bool fleet_nav(fleet_t *f, nav_t n) {
    fgrid_t g = f->grid;
    if (!fgrid_scrolls(g)) return false;
    size_t step = n == NAV_UP || n == NAV_DOWN ? 1 : n == NAV_PAGE_UP || n == NAV_PAGE_DOWN ? maxz(g.vis, 2) - 1 : g.rows;
    size_t old = f->scroll;
    if (n == NAV_UP || n == NAV_PAGE_UP || n == NAV_HOME) f->scroll = subz(f->scroll, step);
    else f->scroll = minz(f->scroll + step, fgrid_max_first(g));
    return f->scroll != old;
}

size_t fleet_row_h(fleet_t *f) { return fgrid_row_h(f->grid, 0); }
void fleet_set_scroll(fleet_t *f, size_t n) { f->scroll = n; }

/* The whole fleet view: boxes in a grid, then the footer (or `status`). */
void fleet_draw(fleet_t *f, screen_t *s, const char *status, size_t status_len, hits_t *hits) {
    fhost_t **vis = xmalloc((f->n ? f->n : 1) * sizeof *vis);
    size_t nv = 0;
    for (size_t i = 0; i < f->n; i++)
        if (!f->hosts[i].dup) vis[nv++] = &f->hosts[i];
    fgrid_t g = fleet_grid_for(s->w, s->h, nv, f->scroll);
    f->grid = g;
    f->scroll = g.first;
    size_t y = 0;
    for (size_t vi = 0; vi < g.vis; vi++) {
        size_t ri = g.first + vi;
        size_t bh = fgrid_row_h(g, vi);
        size_t first = ri * g.cols;
        size_t in_row = minz(g.cols, nv - first);
        size_t x = 0;
        for (size_t ci = 0; ci < in_row; ci++) {
            size_t bw = s->w / in_row + (ci < s->w % in_row ? 1 : 0);
            fhost_t *h = vis[first + ci];
            host_box(s, (frect_t){x, y, bw, bh}, h, first + ci);
            if (hits) hits_add(hits, x, y, bw, bh, act_host(h->idx));
            x += bw;
        }
        y += bh;
    }
    if (g.footer) {
        size_t fy = s->h - 1;
        char ab[24] = "", bb[24] = "";
        size_t up = fgrid_above(g), down = fgrid_below(g, nv);
        /* only while there is something to scroll to; kept in view */
        if (up > 0) fmtb(ab, sizeof ab, "▲ %zu more", up);
        if (down > 0) fmtb(bb, sizeof bb, "▼ %zu more", down);
        if (status_len > 0) {
            char sm[STATUS_MAX + 1];
            size_t sl = status_len < sizeof sm - 1 ? status_len : sizeof sm - 1;
            memcpy(sm, status, sl);
            sm[sl] = 0;
            hint_t segs[3] = {
                {.t = sm, .has_st = true, .st = st(T->available.e)},
                {.t = ab, .act = act_nav(NAV_PAGE_UP)},
                {.t = bb, .act = act_nav(NAV_PAGE_DOWN)},
            };
            hint_line(s, fy, s->w, segs, 3, 1, hits);
        } else {
            char nb[32], hb[32], mb[32] = "";
            size_t nh = minz(f->n, 9);
            if (f->extra > 0) fmtb(mb, sizeof mb, "+%zu not shown", f->extra);
            hint_t segs[7] = {
                {.t = "q quits"},
                {.t = "f host view", .act = act_key('f')},
                {.t = fmtb(nb, sizeof nb, "1-%zu open a host", nh < 1 ? 1 : nh)},
                {.t = fmtb(hb, sizeof hb, "%zu hosts", nv)},
                /* past FLEET_MAX_HOSTS: counted, never shown */
                {.t = mb},
                {.t = ab, .act = act_nav(NAV_PAGE_UP)},
                {.t = bb, .act = act_nav(NAV_PAGE_DOWN)},
            };
            hint_line(s, fy, s->w, segs, 7, 5, hits);
        }
    }
    free(vis);
    paint_theme(s);
}

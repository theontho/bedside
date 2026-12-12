/* vitals daemon: sample every interval, append to the store, serve the
 * read-only API on a Unix socket and optional TCP listeners. */
#include "daemon.h"

#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#ifndef _WIN32
#include <sys/file.h>
#include <sys/un.h>
#endif

#include "collect.h"
#include "db.h"
#include "jobs.h"
#include "plug.h"
#include "procs.h"
#include "proto.h"

static volatile sig_atomic_t stop_flag;

static void on_signal(int sig) {
    (void)sig;
    stop_flag = 1;
}

#ifdef _WIN32
static BOOL WINAPI on_win_ctrl(DWORD kind) {
    (void)kind;
    stop_flag = 1;
    return TRUE;
}
#endif

void install_signals(void) {
#ifdef _WIN32
    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);
    SetConsoleCtrlHandler(on_win_ctrl, TRUE);
#else
    struct sigaction act;
    memset(&act, 0, sizeof act);
    act.sa_handler = on_signal;
    sigaction(SIGTERM, &act, NULL);
    sigaction(SIGINT, &act, NULL);
    signal(SIGPIPE, SIG_IGN);
#endif
}

bool daemon_stopping(void) { return stop_flag != 0; }

static void set_nonblock(vsock_t fd) { sock_set_nonblock(fd, true); }

static int add_listener(server_t *s, vsock_t fd, bool tcp) {
    if (s->n >= ARRAY_LEN(s->fds)) {
        sock_close(fd);
        return -1;
    }
    sock_set_cloexec(fd);
    set_nonblock(fd);
    s->fds[s->n] = fd;
    s->tcp[s->n++] = tcp;
    return 0;
}

/* 0, -1 error, -2 another daemon answers there */
static int listen_unix(server_t *s, const char *path) {
#ifdef _WIN32
    vsock_t notify = VSOCK_INVALID;
    int rc = win_pipe_listen(path, &s->pipe_srv, &notify);
    if (rc != 0) return rc;
    if (add_listener(s, notify, false)) {
        win_pipe_server_free(s->pipe_srv);
        s->pipe_srv = NULL;
        return -1;
    }
    s->socket_path = xstrdup(path);
    return 0;
#else
    vsock_t probe = proto_connect(path);
    if (probe != VSOCK_INVALID) {
        sock_close(probe);
        return -2;
    }
    unlink(path);
    char dir[1024];
    snprintf(dir, sizeof dir, "%s", path);
    char *slash = strrchr(dir, '/');
    if (slash && slash != dir) {
        *slash = 0;
        mkdirp(dir);
    }
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof sa.sun_path) return -1;
    strcpy(sa.sun_path, path);
    vsock_t fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    if (bind(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        sock_close(fd);
        return -1;
    }
    chmod(path, 0600);
    if (listen(fd, 16) != 0) {
        sock_close(fd);
        return -1;
    }
    if (add_listener(s, fd, false)) return -1;
    s->socket_path = xstrdup(path);
    return 0;
#endif
}

static int listen_tcp(server_t *s, const char *addr) {
    sock_init();
    char host[256], port[16] = "7777";
    const char *colon = strrchr(addr, ':');
    size_t hl = colon ? (size_t)(colon - addr) : strlen(addr);
    if (hl >= sizeof host) return -1;
    memcpy(host, addr, hl);
    host[hl] = 0;
    if (colon) snprintf(port, sizeof port, "%s", colon + 1);
    char *h = host;
    while (*h == '[') h++;
    size_t n = strlen(h);
    while (n > 0 && h[n - 1] == ']') h[--n] = 0;
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_PASSIVE | AI_NUMERICHOST;
    if (getaddrinfo(h, port, &hints, &res) != 0 || !res) return -1;
#ifdef _WIN32
    SOCKET raw = socket(res->ai_family, SOCK_STREAM, 0);
    if (raw == INVALID_SOCKET) {
        freeaddrinfo(res);
        return -1;
    }
    vsock_t fd = (vsock_t)raw;
#else
    vsock_t fd = socket(res->ai_family, SOCK_STREAM, 0);
    if (fd < 0) {
        freeaddrinfo(res);
        return -1;
    }
#endif
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, (const char *)&one, sizeof one);
    if (bind(fd, res->ai_addr, (socklen_t)res->ai_addrlen) != 0 || listen(fd, 16) != 0) {
        int e = errno;
        sock_close(fd);
        freeaddrinfo(res);
        errno = e;
        return -1;
    }
    freeaddrinfo(res);
    return add_listener(s, fd, true);
}

void free_client(client_t *c) {
    sock_close(c->fd);
    buf_free(&c->in);
    buf_free(&c->out);
    free(c);
}

void server_free(server_t *s) {
#ifdef _WIN32
    if (s->pipe_srv) win_pipe_server_free(s->pipe_srv);
#endif
    for (size_t i = 0; i < s->n; i++) sock_close(s->fds[i]);
    for (size_t i = 0; i < s->nclients; i++) free_client(s->clients[i]);
#ifndef _WIN32
    if (s->socket_path) unlink(s->socket_path);
#endif
    free(s->socket_path);
    memset(s, 0, sizeof *s);
}

static void server_accept(server_t *s, vsock_t lfd, bool tcp) {
#ifdef _WIN32
    if (!tcp && s->pipe_srv) {
        for (;;) {
            vsock_t fd = win_pipe_accept(s->pipe_srv);
            if (fd == VSOCK_INVALID) return;
            server_add_client(s, fd, false, mono_ns());
        }
    }
#endif
    for (;;) {
#ifdef _WIN32
        SOCKET raw = accept((SOCKET)lfd, NULL, NULL);
        if (raw == INVALID_SOCKET) return;
        vsock_t fd = (vsock_t)raw;
#else
        vsock_t fd = accept(lfd, NULL, NULL);
        if (fd < 0) return;
#endif
        server_add_client(s, fd, tcp, mono_ns());
    }
}

static int oldest_idle(server_t *s) {
    int best = -1;
    for (size_t i = 0; i < s->nclients; i++) {
        if (s->clients[i]->subscribed) continue;
        if (best < 0 || s->clients[i]->active_ns < s->clients[best]->active_ns) best = (int)i;
    }
    return best;
}

/* Serve a new connection. When all slots are taken, the client that has been
 * idle longest (not subscribed) makes room; if every client is subscribed,
 * the new one is closed (-1). */
int server_add_client(server_t *s, vsock_t fd, bool tcp, uint64_t now) {
    server_reap(s);
    if (s->nclients >= MAX_CLIENTS) {
        int victim = oldest_idle(s);
        if (victim < 0) {
            sock_close(fd);
            return -1;
        }
        free_client(s->clients[victim]);
        s->clients[victim] = s->clients[--s->nclients];
    }
    sock_set_cloexec(fd);
    set_nonblock(fd);
    client_t *c = xcalloc(1, sizeof *c);
    c->fd = fd;
    c->tcp = tcp;
    c->dir_gen = UINT32_MAX;
    c->active_ns = now;
    s->clients[s->nclients++] = c;
    return 0;
}

/* Close clients that have not subscribed and have been idle for IDLE_NS (no
 * request, no output taken): idle or half-open connections must not hold
 * the 64 slots. */
void server_sweep_idle(server_t *s, uint64_t now) {
    for (size_t i = 0; i < s->nclients; i++) {
        client_t *c = s->clients[i];
        if (!c->subscribed && now >= c->active_ns && now - c->active_ns >= IDLE_NS) c->dead = true;
    }
}

void client_flush(client_t *c) {
    while (client_pending(c) > 0) {
        ssize_t n = sock_write(c->fd, c->out.p + c->out_pos, client_pending(c));
        if (n < 0) {
            if (sock_wouldblock()) break;
            c->dead = true;
            return;
        }
        if (n > 0) c->active_ns = mono_ns();
        c->out_pos += (size_t)n;
    }
    if (c->out_pos == c->out.len) {
        c->out.len = 0;
        c->out_pos = 0;
    } else if (c->out_pos >= (1u << 20)) {
        size_t rest = client_pending(c);
        memmove(c->out.p, c->out.p + c->out_pos, rest);
        c->out.len = rest;
        c->out_pos = 0;
    }
    if (client_pending(c) > MAX_OUT_HARD) c->dead = true;
}

/* Read what the socket has, keeping at most one full request frame buffered
 * beyond what has been answered. While the client's unread output is over
 * MAX_OUT nothing is read (back-pressure). */
void client_read_input(client_t *c) {
    uint8_t buf[16384];
    while (client_pending(c) <= MAX_OUT && c->in.len < 4 + MAX_REQ) {
        size_t room = 4 + MAX_REQ - c->in.len;
        if (room > sizeof buf) room = sizeof buf;
        ssize_t n = sock_read(c->fd, buf, room);
        if (n == 0) {
            c->dead = true;
            return;
        }
        if (n < 0) {
            if (sock_wouldblock()) break;
            c->dead = true;
            return;
        }
        buf_bytes(&c->in, buf, (size_t)n);
        /* whole frames are taken out by client_next_frame between reads */
        if (c->in.len >= 4) {
            uint32_t len = rd_le32(c->in.p);
            if (len == 0 || len > MAX_REQ) {
                c->dead = true;
                return;
            }
            if (c->in.len >= 4 + (size_t)len) break;
        }
    }
}

/* The next complete request, if the client may be answered now (its unread
 * output is at most MAX_OUT): 1 with *ty, *payload, *len, *size set; call
 * client_consume(size) after handling it. */
int client_next_frame(client_t *c, uint8_t *ty, const uint8_t **payload, size_t *len, size_t *size) {
    if (c->dead || client_pending(c) > MAX_OUT || c->in.len < 4) return 0;
    uint32_t n = rd_le32(c->in.p);
    if (n == 0 || n > MAX_REQ) {
        c->dead = true;
        return 0;
    }
    if (c->in.len < 4 + (size_t)n) return 0;
    *ty = c->in.p[4];
    *payload = c->in.p + 5;
    *len = n - 1;
    *size = 4 + (size_t)n;
    return 1;
}

void client_consume(client_t *c, size_t size) {
    memmove(c->in.p, c->in.p + size, c->in.len - size);
    c->in.len -= size;
    c->active_ns = mono_ns();
}

void server_reap(server_t *s) {
    for (size_t i = 0; i < s->nclients;) {
        if (s->clients[i]->dead) {
            free_client(s->clients[i]);
            s->clients[i] = s->clients[--s->nclients];
        } else {
            i++;
        }
    }
}

/* ------------------------------------------------------------ daemon */

typedef struct {
    config_t *cfg;
    registry_t reg;
    db_t db;
    collector_t *col;
    sample_t sample;
    server_t server;
    buf_t info;
    tracker_t *jobs;
    plug_t *plug;
    char host[256];
    int lock_fd;
    uint64_t last_info_ns, ticks, sample_ns_total, last_listen_try_ns;
    strv_t pending_listen;
    /* process panel: scanned every tick while a client asked within 10 s */
    pscanner_t *procs;
    uint64_t procs_until_ns;
    power_mean_t procs_w; /* CPU package power over the current scan window (energy split) */
} daemon_t;

static void build_info(daemon_t *d) {
    buf_t *b = &d->info;
    char t1[64], t2[64];
    buf_clear(b);
    buf_printf(b, "host=%s\nversion=%s\nproto=%d\ninterval=%u\nsource=daemon\n", d->host, VITALS_VERSION, PROTO_VERSION,
               d->cfg->interval);
    collector_info(d->col, b);
    if (d->cfg->has_price)
        buf_printf(b, "price_per_kwh=%s\ncurrency=%s\n", zfmt(t1, sizeof t1, d->cfg->price_per_kwh, -1), d->cfg->currency);
    buf_printf(b, "baseline_watts=%s\npsu_efficiency=%s\n", zfmt(t1, sizeof t1, d->cfg->baseline_watts, -1),
               zfmt(t2, sizeof t2, d->cfg->psu_efficiency, -1));
    buf_cstr(b, d->jobs ? "jobs=1\n" : "jobs=0\n");
    char kb[64];
    pscanner_keys_text(d->procs, kb, sizeof kb);
    buf_printf(b, "procs=%s\n", kb);
}

/* CPU package power for the Linux per-process energy estimate. */
static bool cpu_watts(daemon_t *d, double *w) {
    static const char *const names[2] = {"p.pkg", "p.apu.cpu"};
    for (int i = 0; i < 2; i++) {
        int id = reg_find(&d->reg, names[i]);
        if (id < 0) continue;
        int64_t v = sample_get(&d->sample, (uint32_t)id);
        if (v == MISSING) continue;
        *w = (double)v / (double)d->reg.list[id].scale;
        return true;
    }
    return false;
}

/* A scan with the mean package power since the last one (mean: false, the
 * current sample: the first scan after a pause). */
static void procs_scan(daemon_t *d, uint64_t now, bool mean) {
    double w = 0;
    bool has = cpu_watts(d, &w);
    if (mean) has = power_mean_take(&d->procs_w, has, w, &w);
    pscanner_scan(d->procs, now, has, w);
}

/* Answer a process request. A cold start (nobody asked in the last 10 s)
 * scans once and answers without rates (window=0); clients ask again a
 * second later. The daemon never sleeps for a client. */
static void answer_procs(daemon_t *d, client_t *c, const uint8_t *payload, size_t len) {
    rd_t r = rd_init(payload, len);
    uint8_t kraw = 0;
    uint16_t n = 20;
    if (rd_byte(&r, &kraw)) kraw = 0;
    if (rd_u16(&r, &n)) n = 20;
    bool keys[PK_COUNT];
    pscanner_keys(d->procs, keys);
    int key = kraw >= PK_COUNT || !keys[kraw] ? PK_CPU : kraw;
    uint64_t now = mono_ns();
    if (key == PK_NET) pscanner_want_net(d->procs, now);
    if (now >= d->procs_until_ns || pscanner_last_ns(d->procs) == 0) {
        pscanner_reset(d->procs);
        d->procs_w = (power_mean_t){0};
        procs_scan(d, now, false);
    } else if (pscanner_due(d->procs, now, 0)) {
        /* a request before the next tick: fresh rates */
        procs_scan(d, now, true);
    }
    d->procs_until_ns = mono_ns() + 10000000000ULL;
    const char *pa = d->cfg->proc_args;
    bool args = !strcmp(pa, "all") ? true : !strcmp(pa, "none") ? false : !c->tcp;
    size_t at = frame_begin(&c->out, 'P');
    pscanner_write(d->procs, &c->out, key, n ? n : 1, args);
    frame_end(&c->out, at);
}

static void write_directory(daemon_t *d, buf_t *b) {
    size_t at = frame_begin(b, 'D');
    buf_u32(b, d->reg.generation);
    /* u16 count: a registry inflated by a corrupt WAL is cut, not wrapped */
    size_t n = d->reg.n < 65535 ? d->reg.n : 65535;
    buf_u16(b, (uint16_t)n);
    for (size_t i = 0; i < n; i++) {
        buf_str16(b, d->reg.list[i].name, d->reg.list[i].len);
        buf_u32(b, d->reg.list[i].scale);
    }
    frame_end(b, at);
}

static void write_live(daemon_t *d, buf_t *b) {
    size_t at = frame_begin(b, 'L');
    buf_i64(b, d->sample.t);
    size_t n = d->sample.n < 65535 ? d->sample.n : 65535;
    buf_u16(b, (uint16_t)n);
    for (size_t i = 0; i < n; i++) {
        int64_t v = d->sample.vals[i];
        buf_i32(b, v == MISSING ? PROTO_NONE : clamp32(v));
    }
    frame_end(b, at);
}

static void send_error(client_t *c, const char *msg) {
    size_t at = frame_begin(&c->out, 'E');
    buf_cstr(&c->out, msg);
    frame_end(&c->out, at);
}

/* daemon.checkQuery: every field comes from the socket or the TCP port, so
 * extreme times must not overflow, and the answer must fit in one frame
 * rather than allocate without bound. NULL when the query is fine. */
const char *check_query(int64_t start, int64_t stop, uint32_t step, const str_t *names, size_t n) {
    if (!SANE_TIME(start) || !SANE_TIME(stop) || stop <= start) return "BadRange";
    uint64_t span = (uint64_t)(stop - start), st = step ? step : 1;
    if (span / st > 200000) return "BadRange";
    uint64_t nb = (span + st - 1) / st;
    /* 'R' frame: type, start, step, nb, tier, count, then per series its
     * name, scale and 16 bytes per bucket */
    uint64_t size = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for (size_t i = 0; i < n; i++) size += 2 + names[i].n + 4 + nb * 16;
    if (size > PROTO_MAX_FRAME) return "TooLarge";
    return NULL;
}

/* Returns NULL on success or an error name (sent as an E frame). */
static const char *handle(daemon_t *d, client_t *c, uint8_t ty, const uint8_t *payload, size_t len) {
    rd_t r = rd_init(payload, len);
    switch (ty) {
    case 'i': {
        size_t at = frame_begin(&c->out, 'I');
        buf_bytes(&c->out, d->info.p, d->info.len);
        frame_end(&c->out, at);
        return NULL;
    }
    case 's':
        c->subscribed = true;
        write_directory(d, &c->out);
        c->dir_gen = d->reg.generation;
        if (d->sample.t != 0) write_live(d, &c->out);
        return NULL;
    case 'q': {
        int64_t start, stop;
        uint32_t step;
        uint16_t n;
        if (rd_i64(&r, &start) || rd_i64(&r, &stop) || rd_u32(&r, &step) || rd_u16(&r, &n)) return "Corrupt";
        if (step < 1) step = 1;
        /* names first, then the range (daemon.checkQuery): a truncated
         * request is Corrupt whatever its times */
        str_t *names = xmalloc(((size_t)n + 1) * sizeof *names);
        for (uint16_t i = 0; i < n; i++)
            if (rd_str16(&r, &names[i])) {
                free(names);
                return "Corrupt";
            }
        const char *bad = check_query(start, stop, step, names, n);
        if (bad) {
            free(names);
            return bad;
        }
        result_t res;
        db_query(&d->db, names, n, start, stop, step, &res);
        encode_result(&c->out, &res);
        result_free(&res);
        free(names);
        return NULL;
    }
    case 'j': {
        int64_t since = 0;
        if (rd_i64(&r, &since)) since = 0;
        size_t at = frame_begin(&c->out, 'J');
        if (d->jobs) tracker_json(d->jobs, &c->out, since);
        else buf_cstr(&c->out, "{\"live\":[],\"done\":[]}");
        frame_end(&c->out, at);
        return NULL;
    }
    case 'k': {
        str_t key;
        if (rd_str16(&r, &key)) return "Corrupt";
        if (!d->jobs) return "NoJobs";
        result_t res;
        if (tracker_series(d->jobs, key, &res)) return "NotFound";
        encode_result(&c->out, &res);
        result_free(&res);
        return NULL;
    }
    case 'p':
        answer_procs(d, c, payload, len);
        return NULL;
    case 'n': {
        size_t at = frame_begin(&c->out, 'N');
        buf_printf(&c->out, "t=%lld\n\n", (long long)d->sample.t);
        collector_sensor_list(d->col, &c->out, &d->sample);
        frame_end(&c->out, at);
        return NULL;
    }
    default:
        return "UnknownRequest";
    }
}

/* Answer buffered requests while the client's unread output allows. */
static void answer(daemon_t *d, client_t *c) {
    uint8_t ty;
    const uint8_t *payload;
    size_t len, size;
    while (client_next_frame(c, &ty, &payload, &len, &size)) {
        const char *err = handle(d, c, ty, payload, len);
        if (err) send_error(c, err);
        client_consume(c, size);
    }
    client_flush(c);
}

static void read_client(daemon_t *d, client_t *c) {
    while (!c->dead) {
        size_t before = c->in.len;
        client_read_input(c);
        answer(d, c);
        /* stop when the socket had nothing new or output is over the cap */
        if (c->in.len == before || client_pending(c) > MAX_OUT) break;
    }
}

static void retry_listeners(daemon_t *d) {
    for (size_t i = 0; i < d->pending_listen.n;) {
        if (listen_tcp(&d->server, d->pending_listen.v[i]) == 0) {
            eprint("vitals: now listening on %s\n", d->pending_listen.v[i]);
            free(d->pending_listen.v[i]);
            d->pending_listen.v[i] = d->pending_listen.v[--d->pending_listen.n];
        } else {
            i++;
        }
    }
}

static void tick(daemon_t *d, int64_t t) {
    uint64_t t0 = mono_ns();
    sample_reset(&d->sample, d->reg.n, t);
    collector_sample(d->col, &d->sample);
    if (d->plug) plug_sample(d->plug, &d->sample);
    if (d->jobs) tracker_tick(d->jobs, t, d->col);
    /* processes: while asked, every 2 s, or 4 s on hosts with many
     * processes (procs_next_period; a scan reads a file or two per
     * process); nobody asking: drop the kept /proc fds */
    if (mono_ns() < d->procs_until_ns) {
        double w = 0;
        bool has = cpu_watts(d, &w);
        power_mean_add(&d->procs_w, has, w);
        if (pscanner_due(d->procs, mono_ns(), 100000000ULL)) procs_scan(d, mono_ns(), true);
    }
    if (mono_ns() >= d->procs_until_ns && pscanner_last_ns(d->procs) != 0) {
        pscanner_reset(d->procs);
        d->procs_w = (power_mean_t){0};
    }
    if (db_append(&d->db, t, d->sample.vals, d->sample.n)) eprint("vitals: tick failed: append\n");
    d->sample_ns_total += mono_ns() - t0;
    d->ticks++;
    if (d->pending_listen.n > 0 && mono_ns() - d->last_listen_try_ns >= 30000000000ULL) {
        d->last_listen_try_ns = mono_ns();
        retry_listeners(d);
    }
    if (mono_ns() - d->last_info_ns > 60000000000ULL) {
        build_info(d);
        d->last_info_ns = mono_ns();
    }
    for (size_t i = 0; i < d->server.nclients; i++) {
        client_t *c = d->server.clients[i];
        if (!c->subscribed || c->dead) continue;
        /* a subscriber that stopped reading */
        if (client_pending(c) > MAX_OUT) {
            c->dead = true;
            continue;
        }
        if (c->dir_gen != d->reg.generation) {
            write_directory(d, &c->out);
            c->dir_gen = d->reg.generation;
        }
        write_live(d, &c->out);
        client_flush(c);
    }
    server_reap(&d->server);
}

static int run(daemon_t *d) {
    int64_t now = now_s();
    int rc = db_recover(&d->db, now);
    if (rc) {
        eprint("vitals: WAL recovery failed: %s\n", strerror(-rc));
        return -1;
    }
    rc = listen_unix(&d->server, d->cfg->socket);
    if (rc) {
        eprint("vitals: cannot listen on %s: %s\n", d->cfg->socket, rc == -2 ? "AlreadyRunning" : strerror(errno));
        if (rc == -2) return -1;
    }
    for (size_t i = 0; i < d->cfg->listen.n; i++) {
        if (listen_tcp(&d->server, d->cfg->listen.v[i]) != 0) {
            eprint("vitals: cannot listen on %s: %s; retrying every 30 s\n", d->cfg->listen.v[i], strerror(errno));
            strv_push(&d->pending_listen, d->cfg->listen.v[i]);
        }
    }
    d->last_listen_try_ns = mono_ns();
    /* prime rate counters */
    sample_reset(&d->sample, d->reg.n, now);
    collector_sample(d->col, &d->sample);
    build_info(d);
    d->last_info_ns = mono_ns();
    const int64_t iv = (int64_t)d->cfg->interval * 1000000000LL;
    int64_t next_ns = div_floor(now_ns(), iv) * iv + iv;
    vpollfd_t pfds[16 + MAX_CLIENTS];
    while (!daemon_stopping()) {
        int64_t wait_ns = next_ns - now_ns();
        if (wait_ns <= 0) {
            tick(d, div_floor(next_ns, 1000000000LL));
            next_ns += iv;
            int64_t behind = now_ns() - next_ns;
            if (behind > 0) next_ns += div_floor(behind, iv) * iv + iv;
            continue;
        }
        size_t np = 0;
        for (size_t i = 0; i < d->server.n; i++) pfds[np++] = (vpollfd_t){d->server.fds[i], POLLIN, 0};
        for (size_t i = 0; i < d->server.nclients; i++) {
            client_t *c = d->server.clients[i];
            /* over the output cap: only write until the client catches up */
            short ev = client_pending(c) > MAX_OUT ? 0 : POLLIN;
            if (client_pending(c) > 0) ev |= POLLOUT;
            pfds[np++] = (vpollfd_t){c->fd, ev, 0};
        }
        int64_t ms = wait_ns / 1000000 + 1;
        if (ms > 1000) ms = 1000;
        int n = sock_poll(pfds, np, (int)ms);
        server_sweep_idle(&d->server, mono_ns());
        if (n <= 0) {
            server_reap(&d->server);
            continue;
        }
        size_t nl = d->server.n;
        /* clients first: accepting may evict one and reorder the list */
        for (size_t i = nl; i < np; i++) {
            client_t *c = d->server.clients[i - nl];
            if (pfds[i].revents & (POLLIN | POLLHUP | POLLERR)) read_client(d, c);
            if (pfds[i].revents & POLLOUT) {
                client_flush(c);
                /* requests held back by the output cap */
                answer(d, c);
            }
            /* the peer is gone while output is held back: nothing to read */
            if ((pfds[i].revents & (POLLHUP | POLLERR)) && client_pending(c) > MAX_OUT) c->dead = true;
        }
        server_reap(&d->server);
        for (size_t i = 0; i < nl; i++)
            if (pfds[i].revents & POLLIN) server_accept(&d->server, d->server.fds[i], d->server.tcp[i]);
    }
    db_sync(&d->db);
    return 0;
}

int daemon_main(config_t *cfg) {
    sock_init();
    install_signals();
    daemon_t *d = xcalloc(1, sizeof *d);
    d->cfg = cfg;
    d->lock_fd = -1;
    hostname_short(d->host, sizeof d->host);
    mkdirp(cfg->data_dir);
    char p[1100];
    snprintf(p, sizeof p, "%s/lock", cfg->data_dir);
    d->lock_fd = open(p, O_RDWR | O_CREAT | O_CLOEXEC | O_BIN, 0600);
    if (d->lock_fd < 0 || lock_file_nb(d->lock_fd) != 0) {
        eprint("vitals: another daemon already uses %s\n", cfg->data_dir);
        if (d->lock_fd >= 0) close(d->lock_fd);
        free(d);
        return 1;
    }
    db_init(&d->db, cfg->data_dir, cfg->tiers, &d->reg);
    d->db.sync_every_ns = (uint64_t)cfg->fsync_seconds * 1000000000ULL;
    d->col = collector_new(&d->reg);
    d->procs = pscanner_new();
    if (cfg->plug.url[0]) d->plug = plug_new(&cfg->plug, &d->reg);
    if (cfg->jobs) d->jobs = tracker_new(cfg, d->col);
    eprint("vitals: daemon on %s: %zu series, data in %s, socket %s\n", d->host, d->reg.n, cfg->data_dir, cfg->socket);
    int rc = run(d);
    if (rc == 0)
        eprint("vitals: stopping after %llu samples (avg %llu us/sample)\n", (unsigned long long)d->ticks,
               (unsigned long long)(d->ticks ? d->sample_ns_total / d->ticks / 1000 : 0));
    db_sync(&d->db);
    if (d->jobs) tracker_free(d->jobs);
    if (d->plug) plug_free(d->plug);
    server_free(&d->server);
    collector_free(d->col);
    pscanner_free(d->procs);
    db_free(&d->db);
    reg_free(&d->reg);
    sample_free(&d->sample);
    buf_free(&d->info);
    strv_free(&d->pending_listen);
    close(d->lock_fd);
    free(d);
    return rc ? 1 : 0;
}

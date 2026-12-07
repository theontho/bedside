#include "proto.h"

#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

size_t frame_begin(buf_t *b, uint8_t ty) {
    size_t at = b->len;
    buf_u32(b, 0);
    buf_byte(b, ty);
    return at;
}

void frame_end(buf_t *b, size_t at) { wr_le32(b->p + at, (uint32_t)(b->len - at - 4)); }

void buf_str16(buf_t *b, const void *s, size_t n) {
    if (n > 65535) n = 65535;
    buf_u16(b, (uint16_t)n);
    buf_bytes(b, s, n);
}

void encode_result(buf_t *b, const result_t *res) {
    size_t at = frame_begin(b, 'R');
    buf_i64(b, res->start);
    buf_u32(b, res->step);
    buf_u32(b, (uint32_t)res->nb);
    buf_str16(b, res->tier, strlen(res->tier));
    buf_u16(b, (uint16_t)res->ns);
    for (size_t i = 0; i < res->ns; i++) {
        const series_result_t *s = &res->series[i];
        buf_str16(b, s->name, s->name_len);
        buf_u32(b, s->scale == 0 ? 1 : s->scale);
        buf_reserve(b, res->nb * 16);
        for (size_t k = 0; k < res->nb; k++) {
            const agg_t *a = &s->aggs[k];
            if (a->n == 0) {
                buf_i32(b, 0);
                buf_i32(b, PROTO_NONE);
                buf_i32(b, PROTO_NONE);
                buf_i32(b, PROTO_NONE);
            } else {
                buf_i32(b, (int32_t)(a->n < INT32_MAX ? a->n : INT32_MAX));
                buf_i32(b, clamp32(a->min));
                buf_i32(b, clamp32(f2i(a->sum / (double)a->n)));
                buf_i32(b, clamp32(a->max));
            }
        }
    }
    frame_end(b, at);
}

void encode_query(buf_t *b, int64_t start, int64_t stop, uint32_t step, const str_t *names, size_t n) {
    size_t at = frame_begin(b, 'q');
    buf_i64(b, start);
    buf_i64(b, stop);
    buf_u32(b, step);
    buf_u16(b, (uint16_t)n);
    for (size_t i = 0; i < n; i++) buf_str16(b, names[i].p, names[i].n);
    frame_end(b, at);
}

int decode_result(const uint8_t *payload, size_t len, rframe_t *f) {
    memset(f, 0, sizeof *f);
    rd_t r = rd_init(payload, len);
    uint16_t ns;
    if (rd_i64(&r, &f->start) || rd_u32(&r, &f->step) || rd_u32(&r, &f->nb) || rd_str16(&r, &f->tier) || rd_u16(&r, &ns))
        return -1;
    f->series = xcalloc(ns, sizeof *f->series);
    for (size_t i = 0; i < ns; i++) {
        rseries_t *s = &f->series[i];
        if (rd_str16(&r, &s->name) || rd_u32(&r, &s->scale)) goto bad;
        if ((uint64_t)f->nb * 16 > rd_rest(&r)) goto bad;
        s->b = xmalloc(((size_t)f->nb + 1) * sizeof *s->b);
        f->ns = i + 1;
        for (size_t k = 0; k < f->nb; k++) {
            const uint8_t *p = r.p + r.pos;
            s->b[k].n = (int32_t)rd_le32(p);
            s->b[k].min = (int32_t)rd_le32(p + 4);
            s->b[k].avg = (int32_t)rd_le32(p + 8);
            s->b[k].max = (int32_t)rd_le32(p + 12);
            r.pos += 16;
        }
    }
    f->ns = ns;
    return 0;
bad:
    rframe_free(f);
    return -1;
}

void rframe_free(rframe_t *f) {
    for (size_t i = 0; i < f->ns; i++) free(f->series[i].b);
    free(f->series);
    memset(f, 0, sizeof *f);
}

rseries_t *rframe_find(rframe_t *f, const char *name) {
    for (size_t i = 0; i < f->ns; i++)
        if (str_eqc(f->series[i].name, name)) return &f->series[i];
    return NULL;
}

void result_to_frame(const result_t *res, rframe_t *f, buf_t *own) {
    /* names are copied into `own`; reserve all space first so pointers stay put */
    size_t need = strlen(res->tier) + 1;
    for (size_t i = 0; i < res->ns; i++) need += res->series[i].name_len + 1;
    buf_clear(own);
    buf_reserve(own, need);
    memset(f, 0, sizeof *f);
    f->start = res->start;
    f->step = res->step;
    f->nb = (uint32_t)res->nb;
    f->tier.p = (const char *)own->p + own->len;
    f->tier.n = strlen(res->tier);
    buf_bytes(own, res->tier, f->tier.n + 1);
    f->ns = res->ns;
    f->series = xcalloc(res->ns, sizeof *f->series);
    for (size_t i = 0; i < res->ns; i++) {
        const series_result_t *sr = &res->series[i];
        rseries_t *s = &f->series[i];
        s->name.p = (const char *)own->p + own->len;
        s->name.n = sr->name_len;
        buf_bytes(own, sr->name, sr->name_len + 1);
        s->scale = sr->scale == 0 ? 1 : sr->scale;
        s->b = xmalloc((res->nb + 1) * sizeof *s->b);
        for (size_t k = 0; k < res->nb; k++) {
            const agg_t *a = &sr->aggs[k];
            if (a->n == 0) s->b[k] = (bucket_t){0, PROTO_NONE, PROTO_NONE, PROTO_NONE};
            else
                s->b[k] = (bucket_t){(int32_t)(a->n < INT32_MAX ? a->n : INT32_MAX), clamp32(a->min),
                                     clamp32(f2i(a->sum / (double)a->n)), clamp32(a->max)};
        }
    }
}

/* ------------------------------------------------------------ connections */

static bool connect_timeout(int fd, const struct sockaddr *addr, socklen_t len, int ms) {
    int fl = fcntl(fd, F_GETFL);
    fcntl(fd, F_SETFL, fl | O_NONBLOCK);
    bool ok = false;
    if (connect(fd, addr, len) == 0) {
        ok = true;
    } else if (errno == EINPROGRESS) {
        struct pollfd p = {fd, POLLOUT, 0};
        if (poll(&p, 1, ms) > 0) {
            int err = 0;
            socklen_t el = sizeof err;
            getsockopt(fd, SOL_SOCKET, SO_ERROR, &err, &el);
            ok = err == 0;
        }
    }
    fcntl(fd, F_SETFL, fl);
    return ok;
}

static int connect_unix(const char *path) {
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof sa.sun_path) return -1;
    strcpy(sa.sun_path, path);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    if (connect(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

int proto_connect(const char *addr) {
    const char *path = addr;
    if (starts_with(addr, "unix:")) path = addr + 5;
    if (path[0] == '/' || path[0] == '.') return connect_unix(path);
    char host[256], port[16] = "7777";
    const char *colon = strrchr(addr, ':');
    size_t hl = colon ? (size_t)(colon - addr) : strlen(addr);
    if (hl >= sizeof host) return -1;
    memcpy(host, addr, hl);
    host[hl] = 0;
    if (colon) snprintf(port, sizeof port, "%s", colon + 1);
    /* trim [] around IPv6 literals */
    char *h = host;
    while (*h == '[') h++;
    size_t n = strlen(h);
    while (n > 0 && h[n - 1] == ']') h[--n] = 0;
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(h, port, &hints, &res) != 0 || !res) return -1;
    int out = -1;
    for (struct addrinfo *ai = res; ai; ai = ai->ai_next) {
        int fd = socket(ai->ai_family, SOCK_STREAM, 0);
        if (fd < 0) continue;
        if (connect_timeout(fd, ai->ai_addr, ai->ai_addrlen, 3000)) {
            out = fd;
            break;
        }
        close(fd);
    }
    freeaddrinfo(res);
    if (out >= 0) fcntl(out, F_SETFD, FD_CLOEXEC);
    return out;
}

void conn_init(conn_t *c, int fd) {
    memset(c, 0, sizeof *c);
    c->fd = fd;
}

void conn_close(conn_t *c) {
    if (c->fd >= 0) close(c->fd);
    c->fd = -1;
    buf_free(&c->in);
    c->start = 0;
}

int conn_send(conn_t *c, const void *p, size_t n) {
    int r = write_all(c->fd, p, n);
    if (r) c->broken = true;
    return r;
}

int conn_poll(conn_t *c, uint8_t *ty, const uint8_t **payload, size_t *len) {
    size_t avail = c->in.len - c->start;
    if (avail < 4) return 0;
    const uint8_t *p = c->in.p + c->start;
    uint32_t n = rd_le32(p);
    if (n == 0 || n > PROTO_MAX_FRAME) return -1;
    if (avail < 4 + (size_t)n) return 0;
    c->start += 4 + (size_t)n;
    *ty = p[4];
    *payload = p + 5;
    *len = n - 1;
    return 1;
}

int conn_fill(conn_t *c, int timeout_ms) {
    if (c->start > 0) {
        size_t rest = c->in.len - c->start;
        memmove(c->in.p, c->in.p + c->start, rest);
        c->in.len = rest;
        c->start = 0;
    }
    struct pollfd p = {c->fd, POLLIN, 0};
    int pr = poll(&p, 1, timeout_ms);
    if (pr == 0) return -2;
    if (pr < 0) return -1;
    buf_reserve(&c->in, 65536);
    ssize_t k = read(c->fd, c->in.p + c->in.len, c->in.cap - c->in.len);
    if (k < 0 && (errno == EINTR || errno == EAGAIN)) return 1;
    if (k <= 0) return 0;
    c->in.len += (size_t)k;
    return 1;
}

int conn_await(conn_t *c, uint8_t want, int timeout_ms, buf_t *out) {
    for (;;) {
        uint8_t ty;
        const uint8_t *p;
        size_t n;
        int r;
        while ((r = conn_poll(c, &ty, &p, &n)) == 1) {
            if (ty == want) {
                buf_clear(out);
                buf_bytes(out, p, n);
                return 0;
            }
            if (ty == 'E') {
                eprint("vitals: server error: %.*s\n", (int)n, (const char *)p);
                return -2;
            }
        }
        if (r < 0) return -1;
        if (conn_fill(c, timeout_ms) <= 0) return -1;
    }
}

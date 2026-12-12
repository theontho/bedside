/* Daemon wire protocol (read-only), docs/PROTOCOL.md.
 * Frame: u32 LE length N, then N bytes: u8 type, payload. */
#ifndef VITALS_PROTO_H
#define VITALS_PROTO_H

#include "net.h"
#include "store.h"

#define PROTO_MAX_FRAME (16u << 20)
#define PROTO_VERSION 1
#define PROTO_NONE INT32_MIN

/* Start a frame of type ty; returns the offset to pass to frame_end. */
size_t frame_begin(buf_t *b, uint8_t ty);
void frame_end(buf_t *b, size_t at);
void buf_str16(buf_t *b, const void *s, size_t n);

void encode_result(buf_t *b, const result_t *res);
void encode_query(buf_t *b, int64_t start, int64_t stop, uint32_t step, const str_t *names, size_t n);

typedef struct {
    int32_t n, min, avg, max;
} bucket_t;

typedef struct {
    str_t name;
    uint32_t scale;
    bucket_t *b;
} rseries_t;

/* Decoded 'R' frame; names point into the payload, which must outlive it. */
typedef struct {
    int64_t start;
    uint32_t step, nb;
    str_t tier;
    rseries_t *series;
    size_t ns;
} rframe_t;

int decode_result(const uint8_t *payload, size_t len, rframe_t *f);
void rframe_free(rframe_t *f);
rseries_t *rframe_find(rframe_t *f, const char *name);
/* Copy a local result into a frame (owns its strings via `own`). */
void result_to_frame(const result_t *res, rframe_t *f, buf_t *own);

/* Connect to "unix:/path", "/path", "\\.\pipe\..." or "host:port" (default port 7777). VSOCK_INVALID on failure. */
vsock_t proto_connect(const char *addr);

/* Blocking frame reader for clients. */
typedef struct {
    vsock_t fd;
    buf_t in;
    size_t start;
    /* a write failed (EPIPE: the daemon closed first): the connection is lost */
    bool broken;
} conn_t;

void conn_init(conn_t *c, vsock_t fd);
void conn_close(conn_t *c);
int conn_send(conn_t *c, const void *p, size_t n);
/* 1 = frame (*ty, *payload, *len valid until the next fill), 0 = need more, -1 = corrupt */
int conn_poll(conn_t *c, uint8_t *ty, const uint8_t **payload, size_t *len);
/* 1 = read some, 0 = EOF, -1 = error, -2 = timeout */
int conn_fill(conn_t *c, int timeout_ms);
/* Wait for a frame of type want (skipping others); copies its payload into
 * out. 0 ok, -1 error/closed/timeout, -2 server error frame. */
int conn_await(conn_t *c, uint8_t want, int timeout_ms, buf_t *out);

#endif

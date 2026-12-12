#ifndef VITALS_DAEMON_H
#define VITALS_DAEMON_H

#include "config.h"
#include "net.h"

int daemon_main(config_t *cfg);
void install_signals(void);
bool daemon_stopping(void);
/* daemon.checkQuery: NULL, "BadRange" or "TooLarge" (also used by the CLI
 * when it reads the data files itself) */
const char *check_query(int64_t start, int64_t stop, uint32_t step, const str_t *names, size_t n);

/* ------------------------------------------------------------ server
 * (exposed for the unit tests) */

#define MAX_CLIENTS 64
/* Requests are not answered while more than this much output is unread; one
 * answer (at most PROTO_MAX_FRAME) may go beyond it. */
#define MAX_OUT ((size_t)8 << 20)
/* A client whose unread output passes this is dropped (a stalled subscriber
 * is dropped at MAX_OUT). */
#define MAX_OUT_HARD (MAX_OUT + ((size_t)16 << 20) + ((size_t)1 << 20))
/* Largest request frame (type + payload), as in docs/PROTOCOL.md. */
#define MAX_REQ ((size_t)1 << 20)
/* A client that has not subscribed and has neither sent a request nor taken
 * output for this long is closed. */
#define IDLE_NS (30ULL * 1000000000ULL)

typedef struct {
    vsock_t fd;
    buf_t in, out;
    size_t out_pos; /* bytes of out already written */
    bool subscribed, tcp, dead;
    uint32_t dir_gen;
    uint64_t active_ns; /* last accept, complete request or successful write */
} client_t;

static inline size_t client_pending(const client_t *c) { return c->out.len - c->out_pos; }

typedef struct {
    vsock_t fds[16];
    bool tcp[16];
    size_t n;
    client_t *clients[MAX_CLIENTS];
    size_t nclients;
    char *socket_path;
#ifdef _WIN32
    win_pipe_server_t *pipe_srv;
#endif
} server_t;

int server_add_client(server_t *s, vsock_t fd, bool tcp, uint64_t now);
void server_sweep_idle(server_t *s, uint64_t now);
void server_reap(server_t *s);
void server_free(server_t *s);
void free_client(client_t *c);
void client_flush(client_t *c);
void client_read_input(client_t *c);
int client_next_frame(client_t *c, uint8_t *ty, const uint8_t **payload, size_t *len, size_t *size);
void client_consume(client_t *c, size_t size);

#endif

/* Cross-platform socket, poll, and local IPC (Unix socket / Windows named pipe). */
#ifndef VITALS_NET_H
#define VITALS_NET_H

#include "util.h"

#ifdef _WIN32

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <ws2tcpip.h>

typedef intptr_t vsock_t;
typedef WSAPOLLFD vpollfd_t;
#define VSOCK_INVALID ((vsock_t)-1)

void sock_init(void);
void sock_close(vsock_t s);
ssize_t sock_read(vsock_t s, void *buf, size_t n);
ssize_t sock_write(vsock_t s, const void *buf, size_t n);
int sock_write_all(vsock_t s, const void *buf, size_t n);
void sock_set_nonblock(vsock_t s, bool nb);
void sock_set_cloexec(vsock_t s);
int sock_poll(vpollfd_t *fds, size_t n, int timeout_ms);
int sock_pair(vsock_t sv[2]);
bool sock_wouldblock(void);
bool sock_inprogress(void);
int sock_get_error(vsock_t s);
void sock_set_timeout_ms(vsock_t s, int ms);

/* Windows Named Pipe IPC (bridged to loopback sockets for WSAPoll). */
typedef struct win_pipe_server win_pipe_server_t;
bool win_is_local_addr(const char *addr);
void win_pipe_name(const char *addr, char *out, size_t cap);
vsock_t win_pipe_connect(const char *addr);
/* 0 ok, -1 error, -2 already running (pipe name in use) */
int win_pipe_listen(const char *addr, win_pipe_server_t **out, vsock_t *notify_sock);
vsock_t win_pipe_accept(win_pipe_server_t *srv);
void win_pipe_server_free(win_pipe_server_t *srv);

#else /* POSIX */

#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <poll.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

typedef int vsock_t;
typedef struct pollfd vpollfd_t;
#define VSOCK_INVALID (-1)

static inline void sock_init(void) {}
static inline void sock_close(vsock_t s) {
    if (s >= 0) close(s);
}
static inline ssize_t sock_read(vsock_t s, void *buf, size_t n) { return read(s, buf, n); }
static inline ssize_t sock_write(vsock_t s, const void *buf, size_t n) { return write(s, buf, n); }
static inline int sock_write_all(vsock_t s, const void *buf, size_t n) { return write_all(s, buf, n); }
static inline void sock_set_nonblock(vsock_t s, bool nb) {
    int fl = fcntl(s, F_GETFL);
    if (fl >= 0) fcntl(s, F_SETFL, nb ? (fl | O_NONBLOCK) : (fl & ~O_NONBLOCK));
}
static inline void sock_set_cloexec(vsock_t s) { fcntl(s, F_SETFD, FD_CLOEXEC); }
static inline int sock_poll(vpollfd_t *fds, size_t n, int timeout_ms) { return poll(fds, (nfds_t)n, timeout_ms); }
static inline int sock_pair(vsock_t sv[2]) { return socketpair(AF_UNIX, SOCK_STREAM, 0, sv); }
static inline bool sock_wouldblock(void) { return errno == EAGAIN || errno == EINTR; }
static inline bool sock_inprogress(void) { return errno == EINPROGRESS; }
static inline int sock_get_error(vsock_t s) {
    int err = 0;
    socklen_t el = sizeof err;
    getsockopt(s, SOL_SOCKET, SO_ERROR, &err, &el);
    return err;
}
static inline void sock_set_timeout_ms(vsock_t s, int ms) {
    struct timeval tv = {ms / 1000, (ms % 1000) * 1000};
    setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
}

#endif /* _WIN32 */

#endif /* VITALS_NET_H */

#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <unistd.h>

#include "daemon.h"
#include "net.h"
#include "proto.h"
#include "test.h"

static void pair(vsock_t fds[2]) {
    if (sock_pair(fds) != 0) abort();
}

TEST(daemon_idle_clients_closed_after_30s_and_evicted_when_full) {
    /* regression: 64 idle connections locked every other client out */
#ifndef _WIN32
    signal(SIGPIPE, SIG_IGN);
#endif
    server_t s;
    memset(&s, 0, sizeof s);
    vsock_t peers[MAX_CLIENTS + 2];
    for (int i = 0; i < MAX_CLIENTS; i++) {
        vsock_t fds[2];
        pair(fds);
        peers[i] = fds[1];
        CHECK_EQ(server_add_client(&s, fds[0], true, 1000 + (uint64_t)i), 0);
    }
    /* the TUI keeps its subscription however long it is quiet */
    s.clients[0]->subscribed = true;
    vsock_t sub_fd = s.clients[0]->fd, oldest_idle_fd = s.clients[1]->fd;
    {
        vsock_t fds[2];
        pair(fds);
        peers[MAX_CLIENTS] = fds[1];
        CHECK_EQ(server_add_client(&s, fds[0], true, 5000), 0);
    }
    CHECK_EQ(s.nclients, MAX_CLIENTS);
    bool have_sub = false;
    for (size_t i = 0; i < s.nclients; i++) {
        CHECK(s.clients[i]->fd != oldest_idle_fd);
        if (s.clients[i]->fd == sub_fd) have_sub = true;
    }
    CHECK(have_sub);
    /* every slot subscribed: the newcomer is refused, nobody is evicted */
    for (size_t i = 0; i < s.nclients; i++) s.clients[i]->subscribed = true;
    {
        vsock_t fds[2];
        pair(fds);
        peers[MAX_CLIENTS + 1] = fds[1];
        CHECK_EQ(server_add_client(&s, fds[0], true, 6000), -1);
    }
    CHECK_EQ(s.nclients, MAX_CLIENTS);
    /* idle sweep: only clients without a subscription */
    for (size_t i = 0; i < s.nclients; i++) s.clients[i]->subscribed = s.clients[i]->fd == sub_fd;
    server_sweep_idle(&s, 5000 + IDLE_NS - 1);
    server_reap(&s);
    /* left: the subscriber and the newest client (active at 5000) */
    CHECK_EQ(s.nclients, 2);
    server_sweep_idle(&s, 5000 + IDLE_NS);
    server_reap(&s);
    CHECK_EQ(s.nclients, 1);
    CHECK_EQ(s.clients[0]->fd, sub_fd);
    server_sweep_idle(&s, UINT64_MAX);
    server_reap(&s);
    CHECK_EQ(s.nclients, 1);
    server_free(&s);
    for (int i = 0; i < MAX_CLIENTS + 2; i++) sock_close(peers[i]);
}

TEST(daemon_request_of_exactly_1MiB_served_larger_drops) {
    /* regression: the buffered frame, header included, was compared to 1 MiB */
    server_t s;
    memset(&s, 0, sizeof s);
    size_t lens[2] = {MAX_REQ, MAX_REQ + 1};
    for (int k = 0; k < 2; k++) {
        size_t len = lens[k];
        vsock_t fds[2];
        pair(fds);
        sock_set_nonblock(fds[1], true);
        server_add_client(&s, fds[0], false, 0);
        client_t *c = s.clients[s.nclients - 1];
        uint8_t *frame = calloc(1, 4 + len);
        wr_le32(frame, (uint32_t)len);
        frame[4] = 'i';
        size_t sent = 0;
        int got = 0;
        uint8_t ty = 0;
        const uint8_t *payload;
        size_t plen = 0, size = 0;
        while (!c->dead && !got) {
            if (sent < 4 + len) {
                ssize_t n = sock_write(fds[1], frame + sent, 4 + len - sent);
                if (n > 0) sent += (size_t)n;
            }
            client_read_input(c);
            got = client_next_frame(c, &ty, &payload, &plen, &size);
        }
        if (len == MAX_REQ) {
            CHECK(!c->dead);
            CHECK_EQ(ty, 'i');
            CHECK_EQ(plen, MAX_REQ - 1);
            client_consume(c, size);
            CHECK_EQ(c->in.len, 0);
        } else {
            CHECK(c->dead);
        }
        free(frame);
        sock_close(fds[1]);
    }
    server_free(&s);
}

TEST(daemon_answer_over_8MiB_backlog_delivered_requests_wait) {
    /* regression: an 8-16 MiB answer the socket could not take at once
     * dropped the client without an R or E frame */
#ifndef _WIN32
    signal(SIGPIPE, SIG_IGN);
#endif
    server_t s;
    memset(&s, 0, sizeof s);
    vsock_t fds[2];
    pair(fds);
#ifdef _WIN32
    /* Cap loopback TCP buffers so 11 MiB hits WSAEWOULDBLOCK like AF_UNIX. */
    int sb = 65536;
    setsockopt((SOCKET)fds[0], SOL_SOCKET, SO_SNDBUF, (const char *)&sb, sizeof sb);
    setsockopt((SOCKET)fds[1], SOL_SOCKET, SO_RCVBUF, (const char *)&sb, sizeof sb);
#endif
    server_add_client(&s, fds[0], false, 0);
    client_t *c = s.clients[0];
    /* an 11 MB answer (65 535 one-letter names over 10 buckets) passes check_query */
    str_t *names = malloc(65535 * sizeof *names);
    for (int i = 0; i < 65535; i++) names[i] = str_c("x");
    CHECK(check_query(0, 10, 1, names, 65535) == NULL);
    free(names);
    size_t answer_len = (size_t)11 << 20;
    buf_reserve(&c->out, answer_len);
    memset(c->out.p, 'R', answer_len);
    c->out.len = answer_len;
    /* a second request is already buffered */
    CHECK_EQ(sock_write(fds[1], "\x01\x00\x00\x00i", 5), 5);
    client_read_input(c);
    client_flush(c);
    CHECK(!c->dead);
    CHECK(client_pending(c) > MAX_OUT);
    uint8_t ty = 0;
    const uint8_t *payload;
    size_t plen, size;
    CHECK_EQ(client_next_frame(c, &ty, &payload, &plen, &size), 0);
    /* the client reads its answer; then the next request is answered */
    sock_set_nonblock(fds[1], true);
    static uint8_t buf[65536];
    size_t got = 0;
    while (got < answer_len) {
        ssize_t n = sock_read(fds[1], buf, sizeof buf);
        if (n > 0) got += (size_t)n;
        client_flush(c);
        CHECK(!c->dead);
        if (c->dead) break;
    }
    client_read_input(c);
    CHECK_EQ(client_next_frame(c, &ty, &payload, &plen, &size), 1);
    CHECK_EQ(ty, 'i');
    /* past the hard cap (a client that never reads) it is dropped */
    size_t big = MAX_OUT_HARD + ((size_t)4 << 20);
    buf_reserve(&c->out, big);
    memset(c->out.p + c->out.len, 'L', big);
    c->out.len += big;
    client_flush(c);
    CHECK(c->dead);
    server_free(&s);
    sock_close(fds[1]);
}

#include "cli.h"

TEST(cli_command_found_after_options) {
    /* regression: `vitals --data D daemon` started the TUI */
    const char *pos[8];
    int bad = -1;
    char *a1[] = {"--data", "D", "daemon"};
    CHECK_EQ(split_args(a1, 3, pos, 8, &bad), 1);
    CHECK_STR(pos[0], "daemon");
    char *a2[] = {"--config=X", "status"};
    CHECK_EQ(split_args(a2, 2, pos, 8, &bad), 1);
    CHECK_STR(pos[0], "status");
    char *a3[] = {"import-host-telemetry", "--data", "D", "DIR"};
    CHECK_EQ(split_args(a3, 4, pos, 8, &bad), 2);
    CHECK_STR(pos[1], "DIR");
    char *a4[] = {"--data", "D", "import-host-telemetry", "DIR"};
    CHECK_EQ(split_args(a4, 4, pos, 8, &bad), 2);
    CHECK_STR(pos[0], "import-host-telemetry");
    CHECK_STR(pos[1], "DIR");
    char *a5[] = {"--dump", "80x24", "--host", "h"};
    CHECK_EQ(split_args(a5, 4, pos, 8, &bad), 0);
    char *a6[] = {"status", "--nope"};
    CHECK_EQ(split_args(a6, 2, pos, 8, &bad), -1);
    CHECK_EQ(bad, 1);
}

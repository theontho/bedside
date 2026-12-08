// Daemon client limits (daemon.zig Server tests), checkQuery and argument
// splitting (ports of the C port's test_daemon.c).
#import "VTDaemon.h"
#import "VTProto.h"
#import "test.h"

#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <sys/socket.h>
#include <unistd.h>

static void pair(int fds[2]) {
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fds) != 0) abort();
}

TEST(daemon_idle_clients_closed_after_30s_and_evicted_when_full) {
    // regression: 64 idle connections locked every other client out
    signal(SIGPIPE, SIG_IGN);
    NSMutableArray<VTClient *> *s = [NSMutableArray array];
    int peers[VT_MAX_CLIENTS + 2];
    for (int i = 0; i < VT_MAX_CLIENTS; i++) {
        int fds[2];
        pair(fds);
        peers[i] = fds[1];
        CHECK(VTClientsAdd(s, fds[0], YES, 1000 + (uint64_t)i));
    }
    // the TUI keeps its subscription however long it is quiet
    s[0]->subscribed = YES;
    int sub_fd = s[0]->fd, oldest_idle_fd = s[1]->fd;
    {
        int fds[2];
        pair(fds);
        peers[VT_MAX_CLIENTS] = fds[1];
        CHECK(VTClientsAdd(s, fds[0], YES, 5000));
    }
    CHECK_EQ(s.count, VT_MAX_CLIENTS);
    bool have_sub = false;
    for (VTClient *c in s) {
        CHECK(c->fd != oldest_idle_fd);
        if (c->fd == sub_fd) have_sub = true;
    }
    CHECK(have_sub);
    // every slot subscribed: the newcomer is refused, nobody is evicted
    for (VTClient *c in s) c->subscribed = YES;
    {
        int fds[2];
        pair(fds);
        peers[VT_MAX_CLIENTS + 1] = fds[1];
        CHECK(!VTClientsAdd(s, fds[0], YES, 6000));
    }
    CHECK_EQ(s.count, VT_MAX_CLIENTS);
    // idle sweep: only clients without a subscription
    for (VTClient *c in s) c->subscribed = c->fd == sub_fd;
    VTClientsSweepIdle(s, 5000 + VT_IDLE_NS - 1);
    VTClientsReap(s);
    // left: the subscriber and the newest client (active at 5000)
    CHECK_EQ(s.count, 2);
    VTClientsSweepIdle(s, 5000 + VT_IDLE_NS);
    VTClientsReap(s);
    CHECK_EQ(s.count, 1);
    CHECK_EQ(s[0]->fd, sub_fd);
    VTClientsSweepIdle(s, UINT64_MAX);
    VTClientsReap(s);
    CHECK_EQ(s.count, 1);
    for (VTClient *c in s) c->dead = YES;
    VTClientsReap(s);
    for (int i = 0; i < VT_MAX_CLIENTS + 2; i++) close(peers[i]);
}

TEST(daemon_request_of_exactly_1MiB_served_larger_drops) {
    // regression: the buffered frame, header included, was compared to 1 MiB
    NSMutableArray<VTClient *> *s = [NSMutableArray array];
    size_t lens[2] = {VT_MAX_REQ, VT_MAX_REQ + 1};
    for (int k = 0; k < 2; k++) {
        size_t len = lens[k];
        int fds[2];
        pair(fds);
        fcntl(fds[1], F_SETFL, O_NONBLOCK);
        VTClientsAdd(s, fds[0], NO, 0);
        VTClient *c = s.lastObject;
        uint8_t *frame = calloc(1, 4 + len);
        frame[0] = (uint8_t)len;
        frame[1] = (uint8_t)(len >> 8);
        frame[2] = (uint8_t)(len >> 16);
        frame[3] = (uint8_t)(len >> 24);
        frame[4] = 'i';
        size_t sent = 0;
        BOOL got = NO;
        uint8_t ty = 0;
        const uint8_t *payload;
        size_t plen = 0, size = 0;
        while (!c->dead && !got) {
            if (sent < 4 + len) {
                ssize_t n = write(fds[1], frame + sent, 4 + len - sent);
                if (n > 0) sent += (size_t)n;
            }
            VTClientReadInput(c);
            got = VTClientNextFrame(c, &ty, &payload, &plen, &size);
        }
        if (len == VT_MAX_REQ) {
            CHECK(!c->dead);
            CHECK_EQ(ty, 'i');
            CHECK_EQ(plen, VT_MAX_REQ - 1);
            VTClientConsume(c, size);
            CHECK_EQ(c->in.length, 0);
        } else {
            CHECK(c->dead);
        }
        free(frame);
        close(fds[1]);
    }
    for (VTClient *c in s) c->dead = YES;
    VTClientsReap(s);
}

TEST(daemon_answer_over_8MiB_backlog_delivered_requests_wait) {
    // regression: an 8-16 MiB answer the socket could not take at once
    // dropped the client without an R or E frame
    signal(SIGPIPE, SIG_IGN);
    NSMutableArray<VTClient *> *s = [NSMutableArray array];
    int fds[2];
    pair(fds);
    VTClientsAdd(s, fds[0], NO, 0);
    VTClient *c = s[0];
    // an 11 MB answer (65 535 one-letter names over 10 buckets) passes checkQuery
    NSMutableArray<NSData *> *names = [NSMutableArray arrayWithCapacity:65535];
    NSData *x = [NSData dataWithBytes:"x" length:1];
    for (int i = 0; i < 65535; i++) [names addObject:x];
    CHECK(VTCheckQuery(0, 10, 1, names) == NULL);
    size_t answer_len = (size_t)11 << 20;
    c->out.length = answer_len;
    memset(c->out.mutableBytes, 'R', answer_len);
    // a second request is already buffered
    CHECK_EQ(write(fds[1], "\x01\x00\x00\x00i", 5), 5);
    VTClientReadInput(c);
    VTClientFlush(c);
    CHECK(!c->dead);
    CHECK(c.pending > VT_MAX_OUT);
    uint8_t ty = 0;
    const uint8_t *payload;
    size_t plen, size;
    CHECK(!VTClientNextFrame(c, &ty, &payload, &plen, &size));
    // the client reads its answer; then the next request is answered
    fcntl(fds[1], F_SETFL, O_NONBLOCK);
    static uint8_t buf[65536];
    size_t got = 0;
    while (got < answer_len) {
        ssize_t n = read(fds[1], buf, sizeof buf);
        if (n > 0) got += (size_t)n;
        VTClientFlush(c);
        CHECK(!c->dead);
        if (c->dead) break;
    }
    VTClientReadInput(c);
    CHECK(VTClientNextFrame(c, &ty, &payload, &plen, &size));
    CHECK_EQ(ty, 'i');
    // past the hard cap (a client that never reads) it is dropped
    size_t big = VT_MAX_OUT_HARD + ((size_t)4 << 20);
    size_t old = c->out.length;
    c->out.length = old + big;
    memset((uint8_t *)c->out.mutableBytes + old, 'L', big);
    VTClientFlush(c);
    CHECK(c->dead);
    VTClientsReap(s);
    close(fds[1]);
}

TEST(check_query_bad_range_and_too_large) {
    CHECK(VTCheckQuery(0, 10, 1, @[]) == NULL);
    CHECK(VTCheckQuery(10, 10, 1, @[]) != NULL);
    CHECK(!strcmp(VTCheckQuery(10, 5, 1, @[]), "BadRange"));
    CHECK(!strcmp(VTCheckQuery(0, INT64_C(1) << 40, 1, @[]), "BadRange"));
    NSData *x = [NSData dataWithBytes:"cpu" length:3];
    CHECK(!strcmp(VTCheckQuery(0, 200000, 1, @[ x, x, x, x, x, x, x, x, x, x ]), "TooLarge"));
}

TEST(cli_command_found_after_options) {
    // regression: `vitals --data D daemon` started the TUI
    NSString *bad = nil;
    NSArray *p = VTSplitArgs(@[ @"--data", @"D", @"daemon" ], &bad);
    CHECK_EQ(p.count, 1);
    CHECK_STR(p[0], @"daemon");
    p = VTSplitArgs(@[ @"--config=X", @"status" ], &bad);
    CHECK_EQ(p.count, 1);
    CHECK_STR(p[0], @"status");
    p = VTSplitArgs(@[ @"import-host-telemetry", @"--data", @"D", @"DIR" ], &bad);
    CHECK_EQ(p.count, 2);
    CHECK_STR(p[1], @"DIR");
    p = VTSplitArgs(@[ @"--data", @"D", @"import-host-telemetry", @"DIR" ], &bad);
    CHECK_EQ(p.count, 2);
    CHECK_STR(p[0], @"import-host-telemetry");
    CHECK_STR(p[1], @"DIR");
    p = VTSplitArgs(@[ @"--dump", @"80x24", @"--host", @"h" ], &bad);
    CHECK_EQ(p.count, 0);
    p = VTSplitArgs(@[ @"status", @"--nope" ], &bad);
    CHECK(p == nil);
    CHECK_STR(bad, @"--nope");
}

// vitals daemon: sample every interval, append to the store, serve the
// read-only API on a Unix socket and optional TCP listeners.
//
// The event loop is poll(2) on both platforms: GCD is not available in the
// GNUstep build used on Linux, and one loop keeps the two daemons identical.
#import "VTDaemon.h"
#import "VTCollect.h"
#import "VTDb.h"
#import "VTJobs.h"
#import "VTPlug.h"
#import "VTProto.h"

#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <poll.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>

#define MAX_CLIENTS 64
#define MAX_LISTENERS 16
// Pending output allowed per client: one full 16 MiB answer plus 8 MiB of
// backlog. Zig uses 8 MiB, but its flush loop moves the whole buffer after
// every partial write, which in practice gives a reading client time to drain
// an 11 MB answer; a plain 8 MiB cap here would drop such clients instead.
#define MAX_OUT ((8u << 20) + VT_PROTO_MAX_FRAME)
#define MAX_REQUEST (1u << 20)

static volatile sig_atomic_t stopFlag;

static void onSignal(int sig) { stopFlag = 1; }

void VTInstallSignals(void) {
    struct sigaction act;
    memset(&act, 0, sizeof act);
    act.sa_handler = onSignal;
    sigaction(SIGTERM, &act, NULL);
    sigaction(SIGINT, &act, NULL);
    signal(SIGPIPE, SIG_IGN);
}

BOOL VTDaemonStopping(void) { return stopFlag != 0; }

static void setNonblock(int fd) { fcntl(fd, F_SETFL, fcntl(fd, F_GETFL) | O_NONBLOCK); }

// ------------------------------------------------------------ clients

@interface VTClient : NSObject {
@public
    int fd;
    NSMutableData *in, *out;
    BOOL subscribed, tcp, dead;
    uint32_t dirGen;
}
@end

@implementation VTClient

- (instancetype)initWithFD:(int)f tcp:(BOOL)t {
    if ((self = [super init])) {
        fd = f;
        tcp = t;
        in = [NSMutableData data];
        out = [NSMutableData data];
        dirGen = UINT32_MAX;
    }
    return self;
}

- (void)dealloc {
    if (fd >= 0) close(fd);
}

- (void)flush {
    size_t off = 0, len = out.length;
    const uint8_t *p = out.bytes;
    while (off < len) {
        ssize_t n = write(fd, p + off, len - off);
        if (n < 0) {
            if (errno == EAGAIN || errno == EINTR) break;
            dead = YES;
            return;
        }
        off += (size_t)n;
    }
    if (off > 0) [out replaceBytesInRange:NSMakeRange(0, off) withBytes:NULL length:0];
    if (out.length > MAX_OUT) dead = YES;
}

- (void)sendError:(const char *)msg {
    NSUInteger at = VTFrameBegin(out, 'E');
    [out vt_cstr:msg];
    VTFrameEnd(out, at);
}

@end

// ------------------------------------------------------------ daemon

@interface VTDaemon : NSObject
@end

@implementation VTDaemon {
    VTConfig *_cfg;
    VTRegistry *_reg;
    VTDb *_db;
    id<VTCollector> _col;
    VTSample *_sample;
    VTJobTracker *_jobs;
    VTPlug *_plug;
    NSString *_host;
    NSData *_info;
    int _listenFds[MAX_LISTENERS];
    BOOL _listenTcp[MAX_LISTENERS];
    size_t _nlisten;
    NSMutableArray<VTClient *> *_clients;
    NSString *_socketPath;
    NSMutableArray<NSString *> *_pendingListen;
    uint64_t _lastInfoNs, _ticks, _sampleNsTotal, _lastListenTryNs;
}

- (instancetype)initWithConfig:(VTConfig *)cfg {
    if ((self = [super init])) {
        _cfg = cfg;
        _reg = [VTRegistry new];
        _sample = [VTSample new];
        _clients = [NSMutableArray array];
        _pendingListen = [NSMutableArray array];
        _host = VTHostnameShort();
    }
    return self;
}

- (BOOL)addListener:(int)fd tcp:(BOOL)tcp {
    if (_nlisten >= MAX_LISTENERS) {
        close(fd);
        return NO;
    }
    fcntl(fd, F_SETFD, FD_CLOEXEC);
    setNonblock(fd);
    _listenFds[_nlisten] = fd;
    _listenTcp[_nlisten++] = tcp;
    return YES;
}

// 0, -1 error, -2 another daemon answers there
- (int)listenUnix:(NSString *)path {
    int probe = VTConnectFD(path);
    if (probe >= 0) {
        close(probe);
        return -2;
    }
    const char *p = path.fileSystemRepresentation;
    unlink(p);
    NSString *dir = path.stringByDeletingLastPathComponent;
    if (dir.length > 1) VTMkdirP(dir);
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    if (strlen(p) >= sizeof sa.sun_path) return -1;
    strcpy(sa.sun_path, p);
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    if (bind(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        close(fd);
        return -1;
    }
    chmod(p, 0600);
    if (listen(fd, 16) != 0) {
        close(fd);
        return -1;
    }
    if (![self addListener:fd tcp:NO]) return -1;
    _socketPath = path;
    return 0;
}

- (BOOL)listenTcp:(NSString *)addr {
    NSString *host, *port;
    if (!VTSplitHostPort(addr, &host, &port)) return NO;
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_PASSIVE | AI_NUMERICHOST;
    if (getaddrinfo(host.UTF8String, port.UTF8String, &hints, &res) != 0 || !res) {
        errno = EADDRNOTAVAIL;
        return NO;
    }
    int fd = socket(res->ai_family, SOCK_STREAM, 0);
    if (fd < 0) {
        freeaddrinfo(res);
        return NO;
    }
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (bind(fd, res->ai_addr, res->ai_addrlen) != 0 || listen(fd, 16) != 0) {
        int e = errno;
        close(fd);
        freeaddrinfo(res);
        errno = e;
        return NO;
    }
    freeaddrinfo(res);
    return [self addListener:fd tcp:YES];
}

- (void)accept:(int)lfd tcp:(BOOL)tcp {
    for (;;) {
        int fd = accept(lfd, NULL, NULL);
        if (fd < 0) return;
        if (_clients.count >= MAX_CLIENTS) {
            close(fd);
            continue;
        }
        fcntl(fd, F_SETFD, FD_CLOEXEC);
        setNonblock(fd);
        [_clients addObject:[[VTClient alloc] initWithFD:fd tcp:tcp]];
    }
}

- (void)reap {
    NSIndexSet *dead = [_clients indexesOfObjectsPassingTest:^BOOL(VTClient *c, NSUInteger i, BOOL *stop) {
        return c->dead;
    }];
    if (dead.count) [_clients removeObjectsAtIndexes:dead];
}

- (void)buildInfo {
    NSMutableString *b = [NSMutableString stringWithFormat:@"host=%@\nversion=%s\nproto=%d\ninterval=%u\nsource=daemon\n", _host, VT_VERSION,
                                                           VT_PROTO_VERSION, _cfg.interval];
    [_col appendInfo:b];
    if (_cfg.hasPrice) [b appendFormat:@"price_per_kwh=%@\ncurrency=%@\n", VTZig(_cfg.pricePerKwh, -1), _cfg.currency];
    [b appendFormat:@"baseline_watts=%@\npsu_efficiency=%@\n", VTZig(_cfg.baselineWatts, -1), VTZig(_cfg.psuEfficiency, -1)];
    if (_jobs) [b appendString:@"jobs=1\n"];
    _info = VTBytes(b);
}

- (void)writeDirectory:(NSMutableData *)b {
    NSUInteger at = VTFrameBegin(b, 'D');
    [b vt_u32:_reg.generation];
    // u16 count: a registry inflated by a corrupt WAL is cut, not wrapped
    NSUInteger n = MIN(_reg.count, 65535u);
    [b vt_u16:(uint16_t)n];
    for (NSUInteger i = 0; i < n; i++) {
        VTSeriesInfo *s = _reg[i];
        [b vt_str16:s.name.bytes length:s.name.length];
        [b vt_u32:s.scale];
    }
    VTFrameEnd(b, at);
}

- (void)writeLive:(NSMutableData *)b {
    NSUInteger at = VTFrameBegin(b, 'L');
    [b vt_i64:_sample.t];
    size_t n = MIN(_sample.count, 65535u);
    [b vt_u16:(uint16_t)n];
    NSUInteger off = b.length;
    b.length = off + n * 4;
    uint8_t *p = (uint8_t *)b.mutableBytes + off;
    const int64_t *vals = _sample.values;
    for (size_t i = 0; i < n; i++) vt_put_le32(p + 4 * i, (uint32_t)(vals[i] == VT_MISSING ? VT_PROTO_NONE : vt_clamp32(vals[i])));
    VTFrameEnd(b, at);
}

// NULL on success or an error name (sent as an E frame).
- (const char *)handle:(VTClient *)c type:(uint8_t)ty payload:(const uint8_t *)payload length:(size_t)len {
    VTCursor r = vt_cursor(payload, len);
    switch (ty) {
    case 'i': {
        NSUInteger at = VTFrameBegin(c->out, 'I');
        [c->out appendData:_info];
        VTFrameEnd(c->out, at);
        return NULL;
    }
    case 's':
        c->subscribed = YES;
        [self writeDirectory:c->out];
        c->dirGen = _reg.generation;
        if (_sample.t != 0) [self writeLive:c->out];
        return NULL;
    case 'q': {
        int64_t start, stop;
        uint32_t step;
        uint16_t n;
        if (!vt_i64(&r, &start) || !vt_i64(&r, &stop) || !vt_u32(&r, &step) || !vt_u16(&r, &n)) return "Corrupt";
        if (step < 1) step = 1;
        NSMutableArray<NSData *> *names = [NSMutableArray arrayWithCapacity:n];
        uint64_t nameBytes = 0;
        for (uint16_t i = 0; i < n; i++) {
            const uint8_t *p;
            size_t nl;
            if (!vt_str16(&r, &p, &nl)) return "Corrupt";
            [names addObject:[NSData dataWithBytes:p length:nl]];
            nameBytes += nl;
        }
        // as Zig main's checkQuery: sane times, at most 200 000 buckets, and an
        // answer that fits in one frame (16 bytes per bucket per series)
        if (!VT_SANE_TIME(start) || !VT_SANE_TIME(stop) || stop <= start) return "BadRange";
        uint64_t span = (uint64_t)(stop - start);
        if (span / step > 200000) return "BadRange";
        uint64_t nb = (span + step - 1) / step;
        uint64_t size = 1 + 8 + 4 + 4 + 2 + 3 + 2 + nameBytes + (uint64_t)n * (2 + 4 + nb * 16);
        if (size > VT_PROTO_MAX_FRAME) return "TooLarge";
        VTEncodeResult(c->out, [_db query:names start:start end:stop step:step]);
        return NULL;
    }
    case 'j': {
        int64_t since = 0;
        if (!vt_i64(&r, &since)) since = 0;
        NSUInteger at = VTFrameBegin(c->out, 'J');
        if (_jobs) [_jobs appendJSON:c->out since:since];
        else [c->out vt_cstr:"{\"live\":[],\"done\":[]}"];
        VTFrameEnd(c->out, at);
        return NULL;
    }
    case 'k': {
        const uint8_t *p;
        size_t nl;
        if (!vt_str16(&r, &p, &nl)) return "Corrupt";
        if (!_jobs) return "NoJobs";
        VTResult *res = [_jobs seriesForKey:[NSData dataWithBytes:p length:nl]];
        if (!res) return "NotFound";
        VTEncodeResult(c->out, res);
        return NULL;
    }
    default:
        return "UnknownRequest";
    }
}

- (void)readClient:(VTClient *)c {
    uint8_t buf[16384];
    for (;;) {
        ssize_t n = read(c->fd, buf, sizeof buf);
        if (n == 0) {
            c->dead = YES;
            return;
        }
        if (n < 0) {
            if (errno == EAGAIN || errno == EINTR) break;
            c->dead = YES;
            return;
        }
        [c->in appendBytes:buf length:(size_t)n];
        if (c->in.length > MAX_REQUEST) {
            c->dead = YES;
            return;
        }
    }
    size_t start = 0, len = c->in.length;
    const uint8_t *p = c->in.bytes;
    while (len - start >= 4) {
        uint32_t flen = vt_le32(p + start);
        if (flen == 0 || flen > MAX_REQUEST) {
            c->dead = YES;
            return;
        }
        if (len - start < 4 + (size_t)flen) break;
        const char *err = [self handle:c type:p[start + 4] payload:p + start + 5 length:flen - 1];
        if (err) [c sendError:err];
        start += 4 + (size_t)flen;
    }
    if (start) [c->in replaceBytesInRange:NSMakeRange(0, start) withBytes:NULL length:0];
    [c flush];
}

- (void)retryListeners {
    for (NSString *a in [_pendingListen copy]) {
        if ([self listenTcp:a]) {
            VTErr(@"vitals: now listening on %@\n", a);
            [_pendingListen removeObject:a];
        }
    }
}

- (void)tick:(int64_t)t {
    uint64_t t0 = VTMonoNs();
    [_sample resetCount:_reg.count time:t];
    [_col sample:_sample];
    if (_plug) [_plug sampleInto:_sample];
    if (_jobs) [_jobs tick:t collector:_col];
    if ([_db append:t values:_sample.values count:_sample.count]) VTErr(@"vitals: tick failed: append\n");
    _sampleNsTotal += VTMonoNs() - t0;
    _ticks++;
    if (_pendingListen.count > 0 && VTMonoNs() - _lastListenTryNs >= 30000000000ULL) {
        _lastListenTryNs = VTMonoNs();
        [self retryListeners];
    }
    if (VTMonoNs() - _lastInfoNs > 60000000000ULL) {
        [self buildInfo];
        _lastInfoNs = VTMonoNs();
    }
    for (VTClient *c in _clients) {
        if (!c->subscribed || c->dead) continue;
        if (c->dirGen != _reg.generation) {
            [self writeDirectory:c->out];
            c->dirGen = _reg.generation;
        }
        [self writeLive:c->out];
        [c flush];
    }
    [self reap];
}

- (int)run {
    int64_t now = VTNowS();
    int rc = [_db recover:now];
    if (rc) {
        VTErr(@"vitals: WAL recovery failed: %s\n", strerror(-rc));
        return -1;
    }
    rc = [self listenUnix:_cfg.socket];
    if (rc) {
        VTErr(@"vitals: cannot listen on %@: %s\n", _cfg.socket, rc == -2 ? "AlreadyRunning" : strerror(errno));
        if (rc == -2) return -1;
    }
    for (NSString *a in _cfg.listen) {
        if (![self listenTcp:a]) {
            VTErr(@"vitals: cannot listen on %@: %s; retrying every 30 s\n", a, strerror(errno));
            [_pendingListen addObject:a];
        }
    }
    _lastListenTryNs = VTMonoNs();
    // prime rate counters
    [_sample resetCount:_reg.count time:now];
    [_col sample:_sample];
    [self buildInfo];
    _lastInfoNs = VTMonoNs();
    const int64_t iv = (int64_t)_cfg.interval * 1000000000LL;
    int64_t nextNs = vt_div_floor(VTNowNs(), iv) * iv + iv;
    struct pollfd pfds[MAX_LISTENERS + MAX_CLIENTS];
    while (!VTDaemonStopping()) {
        @autoreleasepool {
            int64_t waitNs = nextNs - VTNowNs();
            if (waitNs <= 0) {
                [self tick:vt_div_floor(nextNs, 1000000000LL)];
                nextNs += iv;
                int64_t behind = VTNowNs() - nextNs;
                if (behind > 0) nextNs += vt_div_floor(behind, iv) * iv + iv;
                continue;
            }
            size_t np = 0;
            for (size_t i = 0; i < _nlisten; i++) pfds[np++] = (struct pollfd){_listenFds[i], POLLIN, 0};
            NSArray<VTClient *> *polled = [_clients copy];
            for (VTClient *c in polled) pfds[np++] = (struct pollfd){c->fd, (short)(POLLIN | (c->out.length ? POLLOUT : 0)), 0};
            int64_t ms = waitNs / 1000000 + 1;
            if (ms > 1000) ms = 1000;
            int n = poll(pfds, (nfds_t)np, (int)ms);
            if (n <= 0) continue;
            for (size_t i = 0; i < _nlisten; i++)
                if (pfds[i].revents & POLLIN) [self accept:pfds[i].fd tcp:_listenTcp[i]];
            for (size_t i = _nlisten; i < np; i++) {
                VTClient *c = polled[i - _nlisten];
                if (pfds[i].revents & (POLLIN | POLLHUP | POLLERR)) [self readClient:c];
                if (!c->dead && (pfds[i].revents & POLLOUT)) [c flush];
            }
            [self reap];
        }
    }
    [_db sync];
    return 0;
}

- (int)runDaemon {
    VTMkdirP(_cfg.dataDir);
    NSString *lockPath = [_cfg.dataDir stringByAppendingString:@"/lock"];
    int lockFd = open(lockPath.fileSystemRepresentation, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (lockFd < 0 || flock(lockFd, LOCK_EX | LOCK_NB) != 0) {
        VTErr(@"vitals: another daemon already uses %@\n", _cfg.dataDir);
        if (lockFd >= 0) close(lockFd);
        return 1;
    }
    _db = [[VTDb alloc] initWithRoot:_cfg.dataDir tiers:_cfg.tiers registry:_reg];
    _db.syncEveryNs = (uint64_t)_cfg.fsyncSeconds * 1000000000ULL;
    _col = VTCollectorCreate(_reg);
    if (_cfg.plug.url.length) _plug = [VTPlug plugWithConfig:_cfg.plug registry:_reg];
    if (VT_LINUX && _cfg.jobs) _jobs = [VTJobTracker trackerWithConfig:_cfg collector:_col];
    VTErr(@"vitals: daemon on %@: %lu series, data in %@, socket %@\n", _host, (unsigned long)_reg.count, _cfg.dataDir, _cfg.socket);
    int rc = [self run];
    if (rc == 0)
        VTErr(@"vitals: stopping after %llu samples (avg %llu us/sample)\n", (unsigned long long)_ticks,
              (unsigned long long)(_ticks ? _sampleNsTotal / _ticks / 1000 : 0));
    [_db sync];
    [_db close];
    _jobs = nil; // the tracker saves live.state and flushes open blocks when released
    [_plug stop];
    for (size_t i = 0; i < _nlisten; i++) close(_listenFds[i]);
    [_clients removeAllObjects];
    if (_socketPath) unlink(_socketPath.fileSystemRepresentation);
    close(lockFd);
    return rc ? 1 : 0;
}

@end

int VTDaemonMain(VTConfig *cfg) {
    VTInstallSignals();
    return [[[VTDaemon alloc] initWithConfig:cfg] runDaemon];
}

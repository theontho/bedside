// Optional smart plug: whole-machine power at the wall, recorded as p.wall.
//
// A background thread polls the plug's local HTTP API (plain HTTP on the LAN
// or tailnet; no auth) every `interval` seconds and publishes the last
// reading atomically; readings older than 3 intervals are dropped.
//
// Endpoints: Shelly Gen2+ GET /rpc/Switch.GetStatus?id=N ("apower"), Shelly
// Gen1 GET /meter/N ("power"), Tasmota GET /cm?cmnd=Status%208 ("Power" in
// StatusSNS.ENERGY). Port of plug.zig by way of the C port.
#import "VTPlug.h"

#import "VTProto.h"

#include <errno.h>
#include <math.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#ifndef MSG_NOSIGNAL
#define MSG_NOSIGNAL 0
#endif

enum { PLUG_BUF = 16 * 1024 };

// Everything the poll thread touches; the thread keeps it alive until it exits.
@interface VTPlugState : NSObject {
  @public
    _Atomic int _kind;
    _Atomic uint64_t _wattsBits, _stampNs;
    atomic_bool _stop;
}
@property(nonatomic, copy) NSString *hostPort, *hostName;
@property(nonatomic) uint32_t channel, intervalS;
@property(nonatomic, strong) NSConditionLock *done; // condition 1 once the thread has exited
@end

BOOL VTPlugParsePower(VTPlugKind kind, NSData *body, double *out) {
    const char *key = kind == VTPlugShelly ? "\"apower\"" : kind == VTPlugShelly1 ? "\"power\"" : "\"Power\"";
    size_t kl = strlen(key), len = body.length;
    const char *b = body.bytes;
    if (!b || len < kl) return NO;
    const char *at = memmem(b, len, key, kl);
    if (!at) return NO;
    const char *end = b + len, *i = at + kl;
    while (i < end && (*i == ' ' || *i == ':')) i++;
    const char *j = i;
    while (j < end && ((*j >= '0' && *j <= '9') || *j == '.' || *j == '-' || *j == 'e' || *j == 'E' || *j == '+')) j++;
    if (j == i || j - i > 63) return NO;
    char tmp[64];
    memcpy(tmp, i, (size_t)(j - i));
    tmp[j - i] = 0;
    char *e;
    double v = strtod(tmp, &e);
    if (*e || !isfinite(v) || v < 0 || v > 100000) return NO;
    *out = v;
    return YES;
}

static BOOL send_all(int fd, const char *p, size_t n) {
    while (n > 0) {
        ssize_t k = send(fd, p, n, MSG_NOSIGNAL);
        if (k < 0 && errno == EINTR) continue;
        if (k <= 0) return NO;
        p += k;
        n -= (size_t)k;
    }
    return YES;
}

// Minimal HTTP/1.0 GET with 3 s timeouts; the body of a 2xx reply or nil.
static NSData *_Nullable http_get(VTPlugState *st, NSString *path, NSMutableData *buf) {
    int fd = VTConnectFD(st.hostPort);
    if (fd < 0) return nil;
    struct timeval tv = {3, 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
#ifdef SO_NOSIGPIPE
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, sizeof one);
#endif
    NSData *req = VTBytes([NSString stringWithFormat:@"GET %@ HTTP/1.0\r\nHost: %@\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n",
                                                     path, st.hostName]);
    if (!send_all(fd, req.bytes, req.length)) {
        close(fd);
        return nil;
    }
    uint8_t *b = buf.mutableBytes;
    size_t cap = buf.length, n = 0;
    while (n < cap) {
        ssize_t k = read(fd, b + n, cap - n);
        if (k < 0 && errno == EINTR) continue;
        if (k <= 0) break;
        n += (size_t)k;
    }
    close(fd);
    if (n < 12 || memcmp(b, "HTTP/1.", 7) != 0 || b[9] != '2') return nil;
    const uint8_t *h = memmem(b, n, "\r\n\r\n", 4);
    if (!h) return nil;
    return [NSData dataWithBytes:h + 4 length:(size_t)(b + n - (h + 4))];
}

@implementation VTPlugState

// The poll thread (NSThread retains the state, not the VTPlug, so dropping
// the plug still stops and joins it).
- (void)poll:(id)unused {
    VTPlugState *st = self;
    NSMutableData *buf = [NSMutableData dataWithLength:PLUG_BUF];
    uint32_t fails = 0;
    while (!atomic_load(&st->_stop)) {
        @autoreleasepool {
            uint64_t t0 = VTMonoNs();
            VTPlugKind kind = (VTPlugKind)atomic_load(&st->_kind);
            NSString *path = kind == VTPlugShelly    ? [NSString stringWithFormat:@"/rpc/Switch.GetStatus?id=%u", st.channel]
                             : kind == VTPlugShelly1 ? [NSString stringWithFormat:@"/meter/%u", st.channel]
                                                     : @"/cm?cmnd=Status%208";
            NSData *body = http_get(st, path, buf);
            double w;
            if (body && VTPlugParsePower(kind, body, &w)) {
                uint64_t bits;
                memcpy(&bits, &w, sizeof bits);
                atomic_store(&st->_wattsBits, bits);
                atomic_store(&st->_stampNs, VTMonoNs());
                fails = 0;
            } else {
                fails++;
                // Shelly Gen1 has no RPC endpoint: switch after a few failures
                if (kind == VTPlugShelly && fails >= 3) atomic_store(&st->_kind, VTPlugShelly1);
            }
            // sleep in small steps so shutdown is quick; back off when failing
            uint64_t periodMs = (uint64_t)st.intervalS * 1000 * (fails + 1 < 15 ? fails + 1 : 15);
            while (!atomic_load(&st->_stop) && (VTMonoNs() - t0) / 1000000 < periodMs) VTSleepMs(100);
        }
    }
    [st.done lock];
    [st.done unlockWithCondition:1];
}

@end

@implementation VTPlug {
    VTPlugState *_st;
    uint32_t _id;
    BOOL _started;
}

+ (instancetype)plugWithConfig:(VTPlugConfig *)cfg registry:(VTRegistry *)reg {
    if (!cfg || cfg.url.length == 0) return nil;
    NSString *url = cfg.url;
    if ([url hasPrefix:@"http://"]) url = [url substringFromIndex:7];
    if ([url hasPrefix:@"https://"]) {
        VTErr(@"vitals: plug: HttpsUnsupported\n");
        return nil;
    }
    NSRange slash = [url rangeOfString:@"/"];
    if (slash.location != NSNotFound) url = [url substringToIndex:slash.location];
    NSUInteger ulen = VTBytes(url).length;
    if (ulen == 0 || ulen > 200) {
        VTErr(@"vitals: plug: BadUrl\n");
        return nil;
    }
    // "host", "host:port", "[v6]" or "[v6]:port" (Zig and C mangle the last)
    NSString *name = url;
    BOOL hasPort;
    if ([url hasPrefix:@"["]) {
        NSRange close = [url rangeOfString:@"]"];
        hasPort = close.location != NSNotFound && close.location + 1 < url.length &&
                  [url characterAtIndex:close.location + 1] == ':';
        if (hasPort) name = [url substringToIndex:close.location + 1];
    } else {
        NSRange colon = [url rangeOfString:@":" options:NSBackwardsSearch];
        hasPort = colon.location != NSNotFound;
        if (hasPort) name = [url substringToIndex:colon.location];
    }
    VTPlug *p = [[self alloc] init];
    VTPlugState *st = [[VTPlugState alloc] init];
    st.hostPort = hasPort ? url : [url stringByAppendingString:@":80"];
    st.hostName = name;
    NSString *k = cfg.kind ?: @"shelly";
    atomic_store(&st->_kind, [k isEqualToString:@"tasmota"] ? VTPlugTasmota : [k isEqualToString:@"shelly1"] ? VTPlugShelly1 : VTPlugShelly);
    st.channel = cfg.channel;
    st.intervalS = cfg.interval ? cfg.interval : 1;
    st.done = [[NSConditionLock alloc] initWithCondition:0];
    p->_st = st;
    p->_id = [reg add:@"p.wall" scale:10];
    return p;
}

- (void)dealloc {
    [self stop];
}

- (void)sampleInto:(VTSample *)s {
    VTPlugState *st = _st;
    if (!_started && !atomic_load(&st->_stop)) {
        // NSThread rather than a bare pthread: GNUstep needs threads that use
        // Foundation to be registered with it.
        NSThread *t = [[NSThread alloc] initWithTarget:st selector:@selector(poll:) object:nil];
        t.stackSize = 256 * 1024;
        t.name = @"vitals-plug";
        [t start];
        _started = YES;
    }
    uint64_t stamp = atomic_load(&st->_stampNs);
    if (stamp == 0 || VTMonoNs() - stamp > 3ULL * st.intervalS * 1000000000ULL) return;
    uint64_t bits = atomic_load(&st->_wattsBits);
    double w;
    memcpy(&w, &bits, sizeof w);
    [s set:_id scale:10 real:w];
}

- (void)stop {
    VTPlugState *st = _st;
    if (!st) return;
    atomic_store(&st->_stop, true);
    if (_started) {
        // join: wait until the thread has left its loop
        [st.done lockWhenCondition:1];
        [st.done unlock];
        _started = NO;
    }
}

@end

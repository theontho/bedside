#import "VTProto.h"

#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <poll.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

NSUInteger VTFrameBegin(NSMutableData *b, uint8_t ty) {
    NSUInteger at = b.length;
    [b vt_u32:0];
    [b vt_byte:ty];
    return at;
}

void VTFrameEnd(NSMutableData *b, NSUInteger at) { vt_put_le32((uint8_t *)b.mutableBytes + at, (uint32_t)(b.length - at - 4)); }

NSData *VTFrame(uint8_t ty, NSData *payload) {
    NSMutableData *b = [NSMutableData dataWithCapacity:5 + payload.length];
    NSUInteger at = VTFrameBegin(b, ty);
    if (payload) [b appendData:payload];
    VTFrameEnd(b, at);
    return b;
}

static inline VTBucket bucket_of(const VTAgg *a) {
    if (a->n == 0) return (VTBucket){0, VT_PROTO_NONE, VT_PROTO_NONE, VT_PROTO_NONE};
    return (VTBucket){(int32_t)(a->n < INT32_MAX ? a->n : INT32_MAX), vt_clamp32(a->min), vt_clamp32(vt_f2i(a->sum / (double)a->n)),
                      vt_clamp32(a->max)};
}

const char *VTCheckQuery(int64_t start, int64_t stop, uint32_t step, NSArray<NSData *> *names) {
    if (!VT_SANE_TIME(start) || !VT_SANE_TIME(stop) || stop <= start) return "BadRange";
    if (step < 1) step = 1;
    uint64_t span = (uint64_t)(stop - start);
    if (span / step > 200000) return "BadRange";
    uint64_t nb = (span + step - 1) / step;
    // 'R' frame: type, start, step, nb, tier, count, then per series its
    // name, scale and 16 bytes per bucket
    uint64_t size = 1 + 8 + 4 + 4 + 2 + 3 + 2;
    for (NSData *n in names) size += 2 + n.length + 4 + nb * 16;
    if (size > VT_PROTO_MAX_FRAME) return "TooLarge";
    return NULL;
}

void VTEncodeResult(NSMutableData *b, VTResult *res) {
    NSUInteger at = VTFrameBegin(b, 'R');
    [b vt_i64:res.start];
    [b vt_u32:res.step];
    [b vt_u32:(uint32_t)res.nb];
    NSData *tier = VTBytes(res.tier);
    [b vt_str16:tier.bytes length:tier.length];
    [b vt_u16:(uint16_t)res.series.count];
    size_t nb = res.nb;
    NSMutableData *row = [NSMutableData dataWithLength:nb * 16];
    for (VTSeriesResult *s in res.series) {
        [b vt_str16:s.name.bytes length:s.name.length];
        [b vt_u32:s.scale == 0 ? 1 : s.scale];
        uint8_t *p = row.mutableBytes;
        const VTAgg *aggs = s.aggs;
        for (size_t k = 0; k < nb; k++) {
            VTBucket x = bucket_of(&aggs[k]);
            vt_put_le32(p, (uint32_t)x.n);
            vt_put_le32(p + 4, (uint32_t)x.min);
            vt_put_le32(p + 8, (uint32_t)x.avg);
            vt_put_le32(p + 12, (uint32_t)x.max);
            p += 16;
        }
        [b appendData:row];
    }
    VTFrameEnd(b, at);
}

void VTEncodeQuery(NSMutableData *b, int64_t start, int64_t stop, uint32_t step, NSArray<NSData *> *names) {
    NSUInteger at = VTFrameBegin(b, 'q');
    [b vt_i64:start];
    [b vt_i64:stop];
    [b vt_u32:step];
    [b vt_u16:(uint16_t)names.count];
    for (NSData *n in names) [b vt_str16:n.bytes length:n.length];
    VTFrameEnd(b, at);
}

// ------------------------------------------------------------ result frames

@implementation VTRSeries {
    NSMutableData *_buckets;
    NSString *_string;
}

- (instancetype)initWithName:(NSData *)name scale:(uint32_t)scale buckets:(size_t)nb {
    if ((self = [super init])) {
        _name = name;
        _scale = scale;
        _buckets = [NSMutableData dataWithLength:(nb + 1) * sizeof(VTBucket)];
    }
    return self;
}

- (VTBucket *)b {
    return _buckets.mutableBytes;
}

- (NSString *)string {
    if (!_string) _string = VTStringFromData(_name);
    return _string;
}

@end

@implementation VTRFrame

+ (instancetype)decode:(const uint8_t *)payload length:(size_t)len {
    VTRFrame *f = [VTRFrame new];
    VTCursor r = vt_cursor(payload, len);
    const uint8_t *tier;
    size_t tierLen;
    uint16_t ns;
    if (!vt_i64(&r, &f->_start) || !vt_u32(&r, &f->_step) || !vt_u32(&r, &f->_nb) || !vt_str16(&r, &tier, &tierLen) || !vt_u16(&r, &ns))
        return nil;
    f->_tier = VTString(tier, tierLen);
    NSMutableArray *series = [NSMutableArray arrayWithCapacity:ns];
    for (size_t i = 0; i < ns; i++) {
        const uint8_t *name;
        size_t nameLen;
        uint32_t scale;
        if (!vt_str16(&r, &name, &nameLen) || !vt_u32(&r, &scale)) return nil;
        if ((uint64_t)f->_nb * 16 > vt_rest(&r)) return nil;
        VTRSeries *s = [[VTRSeries alloc] initWithName:[NSData dataWithBytes:name length:nameLen] scale:scale buckets:f->_nb];
        VTBucket *b = s.b;
        for (size_t k = 0; k < f->_nb; k++) {
            const uint8_t *p = r.p + r.pos;
            b[k] = (VTBucket){(int32_t)vt_le32(p), (int32_t)vt_le32(p + 4), (int32_t)vt_le32(p + 8), (int32_t)vt_le32(p + 12)};
            r.pos += 16;
        }
        [series addObject:s];
    }
    f->_series = series;
    return f;
}

+ (instancetype)fromResult:(VTResult *)res {
    VTRFrame *f = [VTRFrame new];
    f->_start = res.start;
    f->_step = res.step;
    f->_nb = (uint32_t)res.nb;
    f->_tier = res.tier;
    NSMutableArray *series = [NSMutableArray arrayWithCapacity:res.series.count];
    for (VTSeriesResult *sr in res.series) {
        VTRSeries *s = [[VTRSeries alloc] initWithName:sr.name scale:sr.scale == 0 ? 1 : sr.scale buckets:res.nb];
        VTBucket *b = s.b;
        const VTAgg *aggs = sr.aggs;
        for (size_t k = 0; k < res.nb; k++) b[k] = bucket_of(&aggs[k]);
        [series addObject:s];
    }
    f->_series = series;
    return f;
}

- (VTRSeries *)find:(NSString *)name {
    NSData *d = VTBytes(name);
    for (VTRSeries *s in _series)
        if ([s.name isEqualToData:d]) return s;
    return nil;
}

@end

// ------------------------------------------------------------ connections

static BOOL connect_timeout(int fd, const struct sockaddr *addr, socklen_t len, int ms) {
    int fl = fcntl(fd, F_GETFL);
    fcntl(fd, F_SETFL, fl | O_NONBLOCK);
    BOOL ok = NO;
    if (connect(fd, addr, len) == 0) {
        ok = YES;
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

BOOL VTSplitHostPort(NSString *addr, NSString **host, NSString **port) {
    NSRange colon = [addr rangeOfString:@":" options:NSBackwardsSearch];
    NSString *h = colon.location == NSNotFound ? addr : [addr substringToIndex:colon.location];
    *port = colon.location == NSNotFound ? @"7777" : [addr substringFromIndex:colon.location + 1];
    *host = [h stringByTrimmingCharactersInSet:[NSCharacterSet characterSetWithCharactersInString:@"[]"]];
    return h.length < 256;
}

int VTConnectFD(NSString *addr) {
    NSString *path = [addr hasPrefix:@"unix:"] ? [addr substringFromIndex:5] : addr;
    if ([path hasPrefix:@"/"] || [path hasPrefix:@"."]) return connect_unix(path.fileSystemRepresentation);
    NSString *host, *port;
    if (!VTSplitHostPort(addr, &host, &port)) return -1;
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(host.UTF8String, port.UTF8String, &hints, &res) != 0 || !res) return -1;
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

@implementation VTConnection {
    NSMutableData *_in;
    size_t _len, _start;
}

+ (instancetype)connectTo:(NSString *)addr {
    int fd = VTConnectFD(addr);
    return fd >= 0 ? [[VTConnection alloc] initWithFD:fd] : nil;
}

- (instancetype)initWithFD:(int)fd {
    if ((self = [super init])) {
        _fd = fd;
        _in = [NSMutableData data];
    }
    return self;
}

- (void)dealloc {
    [self close];
}

- (void)close {
    if (_fd >= 0) close(_fd);
    _fd = -1;
    _in.length = 0;
    _len = _start = 0;
}

- (BOOL)send:(NSData *)d {
    return _fd >= 0 && vt_write_all(_fd, d.bytes, d.length) == 0;
}

- (int)poll:(uint8_t *)ty payload:(const uint8_t **)payload length:(size_t *)len {
    size_t avail = _len - _start;
    if (avail < 4) return 0;
    const uint8_t *p = (const uint8_t *)_in.bytes + _start;
    uint32_t n = vt_le32(p);
    if (n == 0 || n > VT_PROTO_MAX_FRAME) return -1;
    if (avail < 4 + (size_t)n) return 0;
    _start += 4 + (size_t)n;
    *ty = p[4];
    *payload = p + 5;
    *len = n - 1;
    return 1;
}

- (int)fill:(int)timeoutMs {
    if (_fd < 0) return -1;
    if (_start > 0) {
        size_t rest = _len - _start;
        memmove(_in.mutableBytes, (uint8_t *)_in.mutableBytes + _start, rest);
        _len = rest;
        _start = 0;
    }
    struct pollfd p = {_fd, POLLIN, 0};
    int pr = poll(&p, 1, timeoutMs);
    if (pr == 0) return -2;
    if (pr < 0) return errno == EINTR ? 1 : -1;
    // geometric growth (GNUstep's setLength: grows to the exact size)
    if (_in.length - _len < 65536) _in.length = MAX(_in.length * 2, _len + 65536);
    ssize_t k = read(_fd, (uint8_t *)_in.mutableBytes + _len, _in.length - _len);
    if (k < 0 && (errno == EINTR || errno == EAGAIN)) return 1;
    if (k <= 0) return 0;
    _len += (size_t)k;
    return 1;
}

- (NSData *)await:(uint8_t)want timeout:(int)timeoutMs serverError:(BOOL *)serverError {
    if (serverError) *serverError = NO;
    for (;;) {
        uint8_t ty;
        const uint8_t *p;
        size_t n;
        int r;
        while ((r = [self poll:&ty payload:&p length:&n]) == 1) {
            if (ty == want) return [NSData dataWithBytes:p length:n];
            if (ty == 'E') {
                VTErr(@"vitals: server error: %@\n", VTString(p, n));
                if (serverError) *serverError = YES;
                return nil;
            }
        }
        if (r < 0) return nil;
        if ([self fill:timeoutMs] <= 0) return nil;
    }
}

@end

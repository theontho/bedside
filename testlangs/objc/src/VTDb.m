#import "VTDb.h"

#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

@implementation VTDb {
    uint32_t _interval, _slots;
    int32_t **_cols; // per registry id: open-chunk column or NULL
    size_t _ncols;
    VTScratch *_scratch;
    int _walFd;
    NSMutableData *_walBuf;
    size_t _walDefined;
    int64_t *_walPrev;
    size_t _walPrevCap;
    uint64_t _lastSyncNs;
}

- (instancetype)initWithRoot:(NSString *)root tiers:(VTTiers)tiers registry:(VTRegistry *)reg {
    if ((self = [super init])) {
        _root = [root copy];
        _tiers = tiers;
        _registry = reg;
        _interval = tiers.raw.interval;
        _slots = VTTierSlots(tiers.raw);
        _walFd = -1;
        _syncEveryNs = 5000000000ULL;
        _scratch = [VTScratch new];
        _walBuf = [NSMutableData data];
        VTMkdirP(root);
        VTMkdirP(VTTierDir(root, "raw"));
    }
    return self;
}

- (void)clearOpen {
    for (size_t i = 0; i < _ncols; i++) {
        free(_cols[i]);
        _cols[i] = NULL;
    }
}

- (void)dealloc {
    [self clearOpen];
    free(_cols);
    free(_walPrev);
    if (_walFd >= 0) close(_walFd);
}

- (void)close {
    if (_walFd >= 0) close(_walFd);
    _walFd = -1;
}

- (int32_t *)column:(uint32_t)id {
    if (id >= _ncols) {
        size_t n = (size_t)id + 1;
        int32_t **c = realloc(_cols, n * sizeof *c);
        if (!c) abort();
        _cols = c;
        for (size_t i = _ncols; i < n; i++) _cols[i] = NULL;
        _ncols = n;
    }
    if (!_cols[id]) {
        _cols[id] = malloc(_slots * sizeof(int32_t));
        if (!_cols[id]) abort();
        for (uint32_t i = 0; i < _slots; i++) _cols[id][i] = VT_NONE32;
    }
    return _cols[id];
}

static inline void put(VTDb *db, uint32_t id, uint32_t slot, int64_t v) { [db column:id][slot] = vt_clamp32(v); }

- (int64_t)valueOf:(uint32_t)id at:(int64_t)t {
    if (id >= _ncols || !_cols[id] || t < _openStart) return VT_MISSING;
    int64_t slot = vt_div_floor(t - _openStart, _interval);
    if (slot >= _slots) return VT_MISSING;
    int32_t v = _cols[id][slot];
    return v == VT_NONE32 ? VT_MISSING : v;
}

// ------------------------------------------------------------ WAL

- (void)walRecord:(NSData *)p {
    [_walBuf vt_u32:(uint32_t)p.length];
    [_walBuf vt_u32:vt_crc32(p.bytes, p.length)];
    [_walBuf appendData:p];
}

- (void)walHeader {
    NSMutableData *p = [NSMutableData data];
    [p vt_byte:'H'];
    [p vt_i64:_openStart];
    [p vt_u32:_interval];
    [self walRecord:p];
    _walDefined = 0;
}

- (void)walSample:(uint32_t)slot values:(const int64_t *)vals count:(size_t)n {
    if (n > _walPrevCap) {
        _walPrevCap = n + 64;
        int64_t *p = realloc(_walPrev, _walPrevCap * sizeof *p);
        if (!p) abort();
        _walPrev = p;
    }
    NSMutableData *p = [NSMutableData data];
    while (_walDefined < n) {
        uint32_t id = (uint32_t)_walDefined;
        VTSeriesInfo *s = _registry[id];
        p.length = 0;
        [p vt_byte:'D'];
        [p vt_varint:id];
        [p vt_varint:s.scale];
        [p vt_str:s.name.bytes length:s.name.length];
        [self walRecord:p];
        _walPrev[_walDefined++] = 0;
    }
    p.length = 0;
    [p vt_byte:'S'];
    [p vt_varint:slot];
    [p vt_varint:n];
    for (size_t i = 0; i < n; i++) {
        if (vals[i] == VT_MISSING) {
            [p vt_varint:0];
        } else {
            int64_t cv = vt_clamp32(vals[i]);
            [p vt_varint:vt_zigzag(cv - _walPrev[i]) + 1];
            _walPrev[i] = cv;
        }
    }
    [self walRecord:p];
}

- (void)sync {
    if (_walBuf.length == 0 || _walFd < 0) return;
    int rc = vt_write_all(_walFd, _walBuf.bytes, _walBuf.length);
    if (rc) {
        VTErr(@"vitals: WAL write failed: %s\n", strerror(-rc));
        return;
    }
    _walBytes += _walBuf.length;
    VTFsyncFull(_walFd);
    _walBuf.length = 0;
}

- (int)walReset {
    NSString *p = [_root stringByAppendingString:@"/wal"];
    if (_walFd >= 0) close(_walFd);
    _walFd = open(p.fileSystemRepresentation, O_WRONLY | O_CREAT | O_TRUNC | O_APPEND | O_CLOEXEC, 0600);
    if (_walFd < 0) return -errno;
    _walBuf.length = 0;
    _walBytes = 0;
    [self walHeader];
    return 0;
}

typedef struct {
    BOOL ok, torn;
    size_t samples;
} replay_t;

- (replay_t)replay:(NSData *)data {
    VTCursor r = vt_cursor_data(data);
    NSMutableData *mapData = [NSMutableData data], *prevData = [NSMutableData data]; // wal id -> registry id, last value
    size_t nmap = 0;
    BOOL haveHeader = NO;
    replay_t res = {NO, NO, 0};
    while (vt_rest(&r) > 0) {
        uint32_t plen, crc;
        const uint8_t *payload;
        if (vt_rest(&r) < 8) {
            res.torn = YES;
            break;
        }
        vt_u32(&r, &plen);
        vt_u32(&r, &crc);
        if (plen > vt_rest(&r)) {
            res.torn = YES;
            break;
        }
        vt_take(&r, plen, &payload);
        if (plen == 0 || vt_crc32(payload, plen) != crc) {
            res.torn = YES;
            break;
        }
        VTCursor pr = vt_cursor(payload + 1, plen - 1);
        uint8_t ty = payload[0];
        if (ty == 'H') {
            int64_t start;
            uint32_t iv;
            if (!vt_i64(&pr, &start) || !vt_u32(&pr, &iv)) return (replay_t){NO, YES, 0};
            // hardening: Zig accepts any start; an absurd one overflows later
            if (iv != _interval || !VT_SANE_TIME(start)) return (replay_t){NO, NO, 0};
            _openStart = start;
            haveHeader = YES;
        } else if (ty == 'D') {
            uint64_t id, scale;
            const uint8_t *name;
            size_t nameLen;
            if (!vt_varint(&pr, &id) || !vt_varint(&pr, &scale) || !vt_str(&pr, &name, &nameLen)) break;
            if (id != nmap) break;
            uint32_t rid = [_registry addBytes:name length:nameLen scale:(uint32_t)(scale < 1 ? 1 : scale < (1u << 30) ? scale : (1u << 30))];
            [mapData appendBytes:&rid length:sizeof rid];
            int64_t zero = 0;
            [prevData appendBytes:&zero length:sizeof zero];
            nmap++;
        } else if (ty == 'S') {
            uint64_t slot, n;
            if (!haveHeader) break;
            if (!vt_varint(&pr, &slot) || !vt_varint(&pr, &n)) break;
            if (slot >= _slots || n > nmap) break;
            const uint32_t *map = mapData.bytes;
            int64_t *prev = prevData.mutableBytes;
            for (uint64_t i = 0; i < n; i++) {
                uint64_t x;
                if (!vt_varint(&pr, &x)) break;
                if (x == 0) continue;
                // wrapping: a CRC-valid record with wild deltas panics Zig
                prev[i] = vt_wadd(prev[i], vt_unzigzag(x - 1));
                put(self, map[i], (uint32_t)slot, prev[i]);
            }
            res.samples++;
            _lastT = _openStart + (int64_t)slot * _interval;
        } else {
            break;
        }
    }
    res.ok = haveHeader;
    return res;
}

- (void)rewriteWal {
    size_t nreg = _registry.count;
    NSMutableData *vd = [NSMutableData dataWithLength:(nreg + 1) * sizeof(int64_t)];
    int64_t *vals = vd.mutableBytes;
    for (uint32_t slot = 0; slot < _slots; slot++) {
        BOOL any = NO;
        for (size_t id = 0; id < nreg; id++) {
            vals[id] = VT_MISSING;
            if (id < _ncols && _cols[id] && _cols[id][slot] != VT_NONE32) {
                vals[id] = _cols[id][slot];
                any = YES;
            }
        }
        if (any) [self walSample:slot values:vals count:nreg];
    }
}

- (int)recover:(int64_t)now {
    int err = 0;
    NSData *data = VTReadFile([_root stringByAppendingString:@"/wal"], (size_t)1 << 30, &err);
    if (!data && err == ENOENT) {
        _openStart = VTTierChunkStart(_tiers.raw, now);
        return [self walReset];
    }
    if (!data) return -err;
    replay_t res = [self replay:data];
    if (res.ok) {
        if (VTPathExists(VTChunkPath(VTTierDir(_root, "raw"), _openStart))) {
            // sealed but not truncated before a crash: the chunk file is complete
            [self clearOpen];
            _openStart = VTTierChunkStart(_tiers.raw, now);
        } else if (_openStart + _tiers.raw.chunkSecs <= now) {
            [self seal];
            _openStart = VTTierChunkStart(_tiers.raw, now);
        }
        if (res.torn && !_quiet) VTErr(@"vitals: WAL: dropped torn tail after %zu samples\n", res.samples);
    } else {
        _openStart = VTTierChunkStart(_tiers.raw, now);
    }
    int rc = [self walReset];
    if (rc) return rc;
    [self rewriteWal];
    [self sync];
    return 0;
}

- (int)append:(int64_t)t values:(const int64_t *)vals count:(size_t)n {
    if (_walFd < 0) {
        int rc = [self recover:t];
        if (rc) return rc;
    }
    if (t < _openStart) return 0; // the clock went backwards; drop
    if (t >= _openStart + _tiers.raw.chunkSecs) {
        [self seal];
        _openStart = VTTierChunkStart(_tiers.raw, t);
        int rc = [self walReset];
        if (rc) return rc;
    }
    uint32_t slot = (uint32_t)vt_div_floor(t - _openStart, _interval);
    for (size_t id = 0; id < n; id++)
        if (vals[id] != VT_MISSING) put(self, (uint32_t)id, slot, vals[id]);
    [self walSample:slot values:vals count:n];
    _lastT = t;
    uint64_t mono = VTMonoNs();
    if (mono - _lastSyncNs >= _syncEveryNs) {
        [self sync];
        _lastSyncNs = mono;
    }
    return 0;
}

- (int)seal {
    BOOL any = NO;
    for (size_t i = 0; i < _ncols; i++)
        if (_cols[i]) any = YES;
    if (!any) return 0;
    VTChunkWriter *w = [[VTChunkWriter alloc] initWithKind:VTKindRaw start:_openStart interval:_interval slots:_slots scratch:_scratch];
    NSMutableData *rawData = [NSMutableData dataWithLength:(_ncols + 1) * sizeof(VTRawSeries)];
    VTRawSeries *raws = rawData.mutableBytes;
    NSMutableArray<NSMutableData *> *keep = [NSMutableArray array];
    size_t nraw = 0;
    for (size_t id = 0; id < _ncols; id++) {
        int32_t *c = _cols[id];
        if (!c) continue;
        NSMutableData *vd = [NSMutableData dataWithLength:_slots * sizeof(int64_t)];
        [keep addObject:vd];
        int64_t *v64 = vd.mutableBytes;
        for (uint32_t i = 0; i < _slots; i++) v64[i] = c[i] == VT_NONE32 ? VT_MISSING : c[i];
        VTSeriesInfo *s = _registry[id];
        raws[nraw++] = (VTRawSeries){s.name.bytes, s.name.length, s.scale, v64};
        const int64_t *cols[1] = {v64};
        [w addName:s.name.bytes length:s.name.length scale:s.scale columns:cols slots:_slots];
    }
    NSData *file = [w finish];
    int rc = VTWriteAtomic(VTTierDir(_root, "raw"), [NSString stringWithFormat:@"%lld.vch", (long long)_openStart], file);
    if (rc == 0) {
        VTTier ro[2] = {_tiers.m1, _tiers.m15};
        for (int i = 0; i < 2; i++)
            if (VTRollupInto(_scratch, _root, ro[i], _openStart, _interval, raws, nraw, _slots, nil))
                VTErr(@"vitals: rollup %s failed\n", ro[i].name);
    } else {
        VTErr(@"vitals: sealing raw chunk failed: %s\n", strerror(-rc));
        return rc;
    }
    [self clearOpen];
    _sealed++;
    [self retention:VTNowS()];
    return 0;
}

- (void)retention:(int64_t)now {
    VTApplyRetention(_root, _tiers.raw, now);
    VTApplyRetention(_root, _tiers.m1, now);
    VTApplyRetention(_root, _tiers.m15, now);
}

- (VTResult *)query:(NSArray<NSData *> *)names start:(int64_t)start end:(int64_t)end step:(uint32_t)step {
    VTTier tier = VTPickTier(_tiers, start, step, VTNowS());
    VTResult *out = [[VTResult alloc] initWithNames:names start:start end:end step:step tier:@(tier.name)];
    VTQueryFiles(_root, tier, out);
    NSArray<VTSeriesResult *> *series = out.series;
    for (NSUInteger si = 0; si < series.count; si++) {
        NSInteger id = [_registry findData:series[si].name];
        if (id < 0 || (size_t)id >= _ncols || !_cols[id]) continue;
        [out addRaw32:si start:_openStart interval:_interval values:_cols[id] count:_slots scale:_registry[(NSUInteger)id].scale];
    }
    return out;
}

@end

#import "VTStore.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#include <unistd.h>

static void *xrealloc(void *p, size_t n) {
    void *q = realloc(p, n ? n : 1);
    if (!q) abort();
    return q;
}

// ------------------------------------------------------------ column codec

static const uint8_t sel_count[16] = {240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1};
static const uint8_t sel_bits[16] = {0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60};

@implementation VTScratch {
@public
    int64_t *vals;
    uint64_t *u;
    size_t cap;
    NSMutableData *runs, *words, *trial, *best;
}

- (instancetype)init {
    if ((self = [super init])) {
        runs = [NSMutableData data];
        words = [NSMutableData data];
        trial = [NSMutableData data];
        best = [NSMutableData data];
    }
    return self;
}

- (void)dealloc {
    free(vals);
    free(u);
}

- (void)reserve:(size_t)n {
    if (n <= cap) return;
    vals = xrealloc(vals, n * sizeof *vals);
    u = xrealloc(u, n * sizeof *u);
    cap = n;
}

@end

static unsigned bits_needed(uint64_t v) { return v == 0 ? 0 : 64 - (unsigned)__builtin_clzll(v); }

size_t VTSimple8bEncode(NSMutableData *out, const uint64_t *vals, size_t nvals) {
    size_t i = 0, words = 0;
    while (i < nvals) {
        size_t remaining = nvals - i;
        unsigned sel;
        for (sel = 0; sel < 16; sel++) {
            // zero-run selectors only for full runs, so the decoder knows n
            if (sel < 2 && remaining < sel_count[sel]) continue;
            size_t n = sel_count[sel] < remaining ? sel_count[sel] : remaining;
            unsigned bits = sel_bits[sel];
            BOOL ok = YES;
            for (size_t k = 0; k < n; k++)
                if (bits_needed(vals[i + k]) > bits) {
                    ok = NO;
                    break;
                }
            if (ok) break;
        }
        if (sel >= 16) abort(); // the caller guarantees values < 2^60
        size_t n = sel_count[sel] < remaining ? sel_count[sel] : remaining;
        uint64_t word = (uint64_t)sel << 60;
        if (sel >= 2) {
            unsigned bits = sel_bits[sel];
            for (size_t k = 0; k < n; k++) word |= vals[i + k] << (bits * k);
        }
        [out vt_u64:word];
        words++;
        i += n;
    }
    return words;
}

BOOL VTSimple8bDecode(VTCursor *r, size_t nwords, uint64_t *out, size_t nout) {
    size_t i = 0;
    for (size_t w = 0; w < nwords; w++) {
        uint64_t word;
        if (!vt_u64(r, &word)) return NO;
        unsigned sel = (unsigned)(word >> 60);
        size_t n = sel_count[sel];
        unsigned bits = sel_bits[sel];
        size_t take = n < nout - i ? n : nout - i;
        if (take == 0) return NO;
        if (sel < 2) {
            if (n > nout - i) return NO;
            memset(out + i, 0, n * sizeof *out);
        } else {
            uint64_t mask = (UINT64_C(1) << bits) - 1;
            for (size_t k = 0; k < take; k++) out[i + k] = (word >> (bits * k)) & mask;
        }
        i += take;
    }
    return i == nout;
}

static BOOL encode_mode(VTScratch *s, NSMutableData *out, int mode, const int64_t *vals, size_t k) {
    size_t nu = 0;
    uint64_t *u = s->u;
    switch (mode) {
    case VTModeFrame: {
        int64_t lo = vals[0];
        for (size_t i = 0; i < k; i++)
            if (vals[i] < lo) lo = vals[i];
        [out vt_svarint:lo];
        for (size_t i = 0; i < k; i++) u[nu++] = (uint64_t)vt_wsub(vals[i], lo);
        break;
    }
    case VTModeDelta:
        [out vt_svarint:vals[0]];
        for (size_t i = 1; i < k; i++) u[nu++] = vt_zigzag(vt_wsub(vals[i], vals[i - 1]));
        break;
    case VTModeDod:
        [out vt_svarint:vals[0]];
        if (k >= 2) {
            int64_t pd = vt_wsub(vals[1], vals[0]);
            [out vt_svarint:pd];
            for (size_t i = 2; i < k; i++) {
                int64_t d = vt_wsub(vals[i], vals[i - 1]);
                u[nu++] = vt_zigzag(vt_wsub(d, pd));
                pd = d;
            }
        }
        break;
    default:
        return NO;
    }
    for (size_t i = 0; i < nu; i++)
        if (u[i] > VT_MAX_SIMPLE8B) return NO;
    NSMutableData *words = s->words;
    words.length = 0;
    size_t nw = VTSimple8bEncode(words, u, nu);
    [out vt_varint:nw];
    [out appendData:words];
    return YES;
}

BOOL VTEncodeColumn(VTScratch *s, NSMutableData *out, const int64_t *slots, size_t n) {
    [s reserve:n];
    // presence runs; present values gathered into s->vals
    size_t k = 0, nruns = 0, run = 0;
    BOOL present = YES;
    NSMutableData *runs = s->runs;
    runs.length = 0;
    for (size_t i = 0; i < n; i++) {
        BOOL p = slots[i] != VT_MISSING;
        if (p != present) {
            [runs vt_varint:run];
            nruns++;
            run = 0;
            present = p;
        }
        run++;
        if (p) s->vals[k++] = slots[i];
    }
    [runs vt_varint:run];
    nruns++;
    [out vt_varint:nruns];
    [out appendData:runs];
    if (k == 0) {
        [out vt_byte:VTModeEmpty];
        return YES;
    }
    BOOL same = YES;
    for (size_t i = 1; i < k; i++)
        if (s->vals[i] != s->vals[0]) {
            same = NO;
            break;
        }
    if (same) {
        [out vt_byte:VTModeConst];
        [out vt_svarint:s->vals[0]];
        return YES;
    }
    int bestMode = -1;
    size_t bestLen = SIZE_MAX;
    static const int modes[3] = {VTModeFrame, VTModeDelta, VTModeDod};
    for (int m = 0; m < 3; m++) {
        s->trial.length = 0;
        if (!encode_mode(s, s->trial, modes[m], s->vals, k)) continue;
        if (s->trial.length < bestLen) {
            bestLen = s->trial.length;
            bestMode = modes[m];
            NSMutableData *t = s->trial;
            s->trial = s->best;
            s->best = t;
        }
    }
    if (bestMode < 0) return NO;
    [out vt_byte:(uint8_t)bestMode];
    [out appendData:s->best];
    return YES;
}

static BOOL read_words(VTCursor *r, uint64_t *out, size_t n) {
    uint64_t nw;
    if (!vt_varint(r, &nw)) return NO;
    if (nw > vt_rest(r) / 8) return NO;
    return VTSimple8bDecode(r, (size_t)nw, out, n);
}

BOOL VTDecodeColumn(VTCursor *r, int64_t *out, size_t n, uint64_t *v) {
    uint64_t nruns;
    if (!vt_varint(r, &nruns)) return NO;
    if (nruns == 0 || nruns > (uint64_t)n + 1) return NO;
    size_t pos = 0, npresent = 0;
    BOOL present = YES;
    for (uint64_t k = 0; k < nruns; k++) {
        uint64_t run;
        if (!vt_varint(r, &run)) return NO;
        if (run > n - pos) return NO;
        for (size_t i = 0; i < run; i++) out[pos + i] = present ? 0 : VT_MISSING;
        if (present) npresent += (size_t)run;
        pos += (size_t)run;
        present = !present;
    }
    if (pos != n) return NO;
    uint8_t mode;
    if (!vt_byte(r, &mode)) return NO;
    if (mode > VTModeDod) return NO;
    if (mode == VTModeEmpty) return npresent == 0;
    if (npresent == 0) return NO;
    switch (mode) {
    case VTModeConst: {
        int64_t c;
        if (!vt_svarint(r, &c)) return NO;
        for (size_t i = 0; i < npresent; i++) v[i] = (uint64_t)c;
        break;
    }
    case VTModeFrame: {
        int64_t lo;
        if (!vt_svarint(r, &lo) || !read_words(r, v, npresent)) return NO;
        for (size_t i = 0; i < npresent; i++) v[i] = (uint64_t)vt_wadd(lo, (int64_t)v[i]);
        break;
    }
    case VTModeDelta: {
        int64_t prev;
        if (!vt_svarint(r, &prev) || !read_words(r, v + 1, npresent - 1)) return NO;
        v[0] = (uint64_t)prev;
        for (size_t i = 1; i < npresent; i++) {
            prev = vt_wadd(prev, vt_unzigzag(v[i]));
            v[i] = (uint64_t)prev;
        }
        break;
    }
    case VTModeDod: {
        int64_t prev;
        if (!vt_svarint(r, &prev)) return NO;
        v[0] = (uint64_t)prev;
        if (npresent >= 2) {
            int64_t d;
            if (!vt_svarint(r, &d)) return NO;
            prev = vt_wadd(prev, d);
            v[1] = (uint64_t)prev;
            if (!read_words(r, v + 2, npresent - 2)) return NO;
            for (size_t i = 2; i < npresent; i++) {
                d = vt_wadd(d, vt_unzigzag(v[i]));
                prev = vt_wadd(prev, d);
                v[i] = (uint64_t)prev;
            }
        } else if (!read_words(r, v, 0)) {
            return NO;
        }
        break;
    }
    }
    size_t j = 0;
    for (size_t i = 0; i < n; i++)
        if (out[i] != VT_MISSING) out[i] = (int64_t)v[j++];
    return YES;
}

// ------------------------------------------------------------ chunk writer

@implementation VTChunkWriter {
    NSMutableData *_out, *_body;
    VTScratch *_scratch;
    uint8_t _ncols;
}

- (instancetype)initWithKind:(int)kind start:(int64_t)start interval:(uint32_t)interval slots:(uint32_t)slots scratch:(VTScratch *)s {
    if ((self = [super init])) {
        _scratch = s;
        _ncols = kind == VTKindRaw ? 1 : 4;
        _out = [NSMutableData dataWithCapacity:4096];
        _body = [NSMutableData data];
        [_out appendBytes:"VTLC" length:4];
        [_out vt_u16:1];
        [_out vt_byte:(uint8_t)kind];
        [_out vt_byte:0];
        [_out vt_i64:start];
        [_out vt_u32:interval];
        [_out vt_u32:slots];
        [_out vt_u32:0]; // nseries, patched in -finish
    }
    return self;
}

- (BOOL)addName:(const void *)name length:(size_t)len scale:(uint32_t)scale columns:(const int64_t *const *)cols slots:(size_t)slots {
    _body.length = 0;
    for (int k = 0; k < _ncols; k++)
        if (!VTEncodeColumn(_scratch, _body, cols[k], slots)) return NO;
    [_out vt_str:name length:len];
    [_out vt_varint:scale];
    [_out vt_byte:_ncols];
    [_out vt_varint:_body.length];
    [_out appendData:_body];
    _nseries++;
    return YES;
}

- (NSData *)finish {
    vt_put_le32((uint8_t *)_out.mutableBytes + 24, _nseries);
    [_out vt_u32:vt_crc32(_out.bytes, _out.length)];
    return _out;
}

@end

// ------------------------------------------------------------ chunk reader

@implementation VTChunkReader {
    VTCursor _r;
}

+ (instancetype)readerWithData:(NSData *)data {
    VTChunkReader *cr = [VTChunkReader new];
    return [cr open:data] ? cr : nil;
}

- (BOOL)open:(NSData *)data {
    size_t len = data.length;
    const uint8_t *p = data.bytes;
    if (len < VT_CHUNK_HEADER_LEN + 4) return NO;
    if (memcmp(p, "VTLC", 4) != 0) return NO;
    if (vt_crc32(p, len - 4) != vt_le32(p + len - 4)) return NO;
    _data = data;
    VTCursor r = vt_cursor(p, len - 4);
    r.pos = 4;
    uint16_t ver;
    uint8_t kind, res;
    if (!vt_u16(&r, &ver) || ver != 1) return NO;
    if (!vt_byte(&r, &kind) || kind > VTKindRollup) return NO;
    if (!vt_byte(&r, &res)) return NO;
    if (!vt_i64(&r, &_start) || !vt_u32(&r, &_interval) || !vt_u32(&r, &_slots) || !vt_u32(&r, &_nseries)) return NO;
    if (_interval == 0 || _slots == 0 || _slots > (1u << 20)) return NO;
    _kind = kind;
    _r = r;
    return YES;
}

- (int)next:(VTEntry *)e {
    if (_seen >= _nseries) return 0;
    uint64_t scale, blen;
    uint8_t ncols;
    const uint8_t *body;
    if (!vt_str(&_r, &e->name, &e->nameLen) || !vt_varint(&_r, &scale) || !vt_byte(&_r, &ncols) || !vt_varint(&_r, &blen))
        return -1;
    if (blen > vt_rest(&_r) || !vt_take(&_r, (size_t)blen, &body)) return -1;
    _seen++;
    if (ncols != (_kind == VTKindRaw ? 1 : 4)) return -1;
    e->scale = scale > UINT32_MAX ? UINT32_MAX : (uint32_t)scale;
    e->ncols = ncols;
    e->body = body;
    e->bodyLen = (size_t)blen;
    return 1;
}

@end

BOOL VTDecodeEntry(const VTEntry *e, int64_t **outs, size_t slots, uint64_t *u) {
    VTCursor r = vt_cursor(e->body, e->bodyLen);
    for (int k = 0; k < e->ncols; k++)
        if (!VTDecodeColumn(&r, outs[k], slots, u)) return NO;
    return YES;
}

// ------------------------------------------------------------ files

NSString *VTTierDir(NSString *root, const char *tier) { return [NSString stringWithFormat:@"%@/%s", root, tier]; }

NSString *VTChunkPath(NSString *dir, int64_t start) { return [NSString stringWithFormat:@"%@/%lld.vch", dir, (long long)start]; }

BOOL VTParseChunkName(NSString *nameStr, int64_t *start) {
    const char *name = nameStr.UTF8String;
    size_t len = strlen(name);
    if (len < 4 || strcmp(name + len - 4, ".vch") != 0) return NO;
    size_t n = len - 4, i = 0;
    BOOL neg = NO;
    if (i < n && (name[i] == '-' || name[i] == '+')) neg = name[i++] == '-';
    if (i == n) return NO;
    uint64_t v = 0;
    for (; i < n; i++) {
        if (name[i] < '0' || name[i] > '9') return NO;
        v = v * 10 + (uint64_t)(name[i] - '0');
        if (v > (uint64_t)INT64_MAX + (neg ? 1 : 0)) return NO;
    }
    *start = neg ? (int64_t)(0 - v) : (int64_t)v;
    return YES;
}

NSArray<NSNumber *> *VTListChunks(NSString *dir) {
    NSMutableArray<NSNumber *> *out = [NSMutableArray array];
    for (NSString *name in VTListDir(dir) ?: @[]) {
        int64_t s;
        if (VTParseChunkName(name, &s)) [out addObject:@(s)];
    }
    [out sortUsingSelector:@selector(compare:)];
    return out;
}

NSData *VTReadChunk(NSString *dir, int64_t start) { return VTReadFile(VTChunkPath(dir, start), (size_t)256 << 20, NULL); }

void VTPreserveCorrupt(NSString *dir, int64_t start) {
    NSString *a = VTChunkPath(dir, start);
    NSString *b = [a stringByAppendingString:@".bad"];
    rename(a.fileSystemRepresentation, b.fileSystemRepresentation);
}

NSUInteger VTApplyRetention(NSString *root, VTTier t, int64_t now) {
    NSString *dir = VTTierDir(root, t.name);
    NSUInteger removed = 0;
    for (NSNumber *s in VTListChunks(dir)) {
        if (vt_sat_add(s.longLongValue, t.chunkSecs) <= now - t.retention) {
            unlink(VTChunkPath(dir, s.longLongValue).fileSystemRepresentation);
            removed++;
        }
    }
    return removed;
}

// ------------------------------------------------------------ rollups

int64_t VTRescale(int64_t v, uint32_t from, uint32_t to) {
    if (from == to) return v;
    return vt_f2i((double)v * (double)to / (double)from);
}

static __int128 div_floor128(__int128 a, __int128 b) {
    __int128 q = a / b;
    if ((a % b != 0) && (a < 0)) q--;
    return q;
}

// Overwrite the buckets covered by the raw window with n/min/avg/max.
static void bucketize(int64_t **cols, size_t slots, int64_t cstart, uint32_t interval, const int64_t *vals, size_t nvals,
                      int64_t rawStart, uint32_t rawInterval, uint32_t toScale, uint32_t fromScale) {
    size_t i = 0;
    while (i < nvals) {
        int64_t t = rawStart + (int64_t)i * rawInterval;
        int64_t bi = vt_div_floor(t - cstart, interval);
        int64_t bend = cstart + (bi + 1) * interval;
        int64_t n = 0, lo = INT64_MAX, hi = INT64_MIN;
        __int128 sum = 0;
        while (i < nvals && rawStart + (int64_t)i * rawInterval < bend) {
            int64_t v = vals[i++];
            if (v == VT_MISSING) continue;
            n++;
            if (v < lo) lo = v;
            if (v > hi) hi = v;
            sum += v;
        }
        if (bi < 0 || bi >= (int64_t)slots) continue;
        if (n == 0) continue; // keep whatever an earlier merge stored
        int64_t avg = (int64_t)div_floor128(sum * 2 + n, (__int128)2 * n);
        size_t b = (size_t)bi;
        cols[VTColN][b] = n;
        cols[VTColMin][b] = VTRescale(lo, fromScale, toScale);
        cols[VTColAvg][b] = VTRescale(avg, fromScale, toScale);
        cols[VTColMax][b] = VTRescale(hi, fromScale, toScale);
    }
}

// ------------------------------------------------------------ batch

@implementation VTBatch {
    NSString *_root;
    NSMutableArray<NSArray<NSString *> *> *_pending; // [dir, name]
}

- (instancetype)initWithRoot:(NSString *)root {
    if ((self = [super init])) {
        _root = [root copy];
        _pending = [NSMutableArray array];
    }
    return self;
}

- (NSUInteger)pendingCount {
    return _pending.count;
}

static NSString *batchTmp(NSString *dir, NSString *name) { return [dir stringByAppendingFormat:@"/.tmp-%@", name]; }

- (BOOL)findDir:(NSString *)dir name:(NSString *)name {
    for (NSArray<NSString *> *p in _pending)
        if ([p[0] isEqualToString:dir] && [p[1] isEqualToString:name]) return YES;
    return NO;
}

- (NSString *)pathForDir:(NSString *)dir name:(NSString *)name {
    return [self findDir:dir name:name] ? batchTmp(dir, name) : [dir stringByAppendingFormat:@"/%@", name];
}

- (int)writeDir:(NSString *)dir name:(NSString *)name data:(NSData *)data {
    if (![self findDir:dir name:name]) [_pending addObject:@[ [dir copy], [name copy] ]];
    int fd = open(batchTmp(dir, name).fileSystemRepresentation, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return -errno;
    int rc = vt_write_all(fd, data.bytes, data.length);
    close(fd);
    return rc;
}

- (int)flush {
    if (_pending.count == 0) return 0;
    NSString *rawDir = VTTierDir(_root, "raw");
    for (NSArray<NSString *> *p in _pending) {
        int fd = open(batchTmp(p[0], p[1]).fileSystemRepresentation, O_RDONLY | O_CLOEXEC);
        if (fd < 0) return -errno;
        int rc = VTFsyncFull(fd) == 0 ? 0 : -errno;
        close(fd);
        if (rc) return rc;
    }
    VTFsyncDir(_root); // tier directories this import created
    for (int raw = 0; raw < 2; raw++) {
        for (NSArray<NSString *> *p in _pending) {
            if ([p[0] isEqualToString:rawDir] != (BOOL)raw) continue;
            NSString *fin = [p[0] stringByAppendingFormat:@"/%@", p[1]];
            if (rename(batchTmp(p[0], p[1]).fileSystemRepresentation, fin.fileSystemRepresentation) != 0) return -errno;
        }
        for (NSUInteger i = 0; i < _pending.count; i++) {
            NSString *d = _pending[i][0];
            if ([d isEqualToString:rawDir] != (BOOL)raw) continue;
            BOOL seen = NO;
            for (NSUInteger k = 0; k < i && !seen; k++) seen = [_pending[k][0] isEqualToString:d];
            if (!seen) VTFsyncDir(d);
        }
    }
    [_pending removeAllObjects];
    return 0;
}

- (void)discard {
    for (NSArray<NSString *> *p in _pending) unlink(batchTmp(p[0], p[1]).fileSystemRepresentation);
    [_pending removeAllObjects];
}

@end

static int writeChunk(VTBatch *batch, NSString *dir, NSString *name, NSData *data) {
    return batch ? [batch writeDir:dir name:name data:data] : VTWriteAtomic(dir, name, data);
}

static NSData *readChunkIn(VTBatch *batch, NSString *dir, int64_t start) {
    if (!batch) return VTReadChunk(dir, start);
    return VTReadFile([batch pathForDir:dir name:[NSString stringWithFormat:@"%lld.vch", (long long)start]], (size_t)256 << 20, NULL);
}

int VTRollupInto(VTScratch *s, NSString *root, VTTier tier, int64_t rawStart, uint32_t rawInterval, const VTRawSeries *raw,
                 size_t nraw, size_t rawLen, VTBatch *batch) {
    NSString *dir = VTTierDir(root, tier.name);
    VTMkdirP(dir);
    int64_t cstart = VTTierChunkStart(tier, rawStart);
    uint32_t slots = VTTierSlots(tier);
    VTChunkReader *old = nil;
    NSData *oldData = readChunkIn(batch, dir, cstart);
    if (oldData) {
        old = [VTChunkReader readerWithData:oldData];
        if (!old || old.slots != slots || old.interval != tier.interval || old.start != cstart || old.kind != VTKindRollup) {
            old = nil;
            VTPreserveCorrupt(dir, cstart);
        }
    }
    VTChunkWriter *w = [[VTChunkWriter alloc] initWithKind:VTKindRollup start:cstart interval:tier.interval slots:slots scratch:s];
    NSMutableData *colData = [NSMutableData dataWithLength:4 * (size_t)slots * sizeof(int64_t)];
    int64_t *colbuf = colData.mutableBytes;
    int64_t *cols[4] = {colbuf, colbuf + slots, colbuf + 2 * (size_t)slots, colbuf + 3 * (size_t)slots};
    NSMutableData *uData = [NSMutableData dataWithLength:(size_t)slots * sizeof(uint64_t)];
    NSMutableData *usedData = [NSMutableData dataWithLength:nraw + 1];
    bool *used = usedData.mutableBytes;
    int rc = 0;
    if (old) {
        VTEntry e;
        while ([old next:&e] == 1) {
            if (!VTDecodeEntry(&e, cols, slots, uData.mutableBytes)) continue;
            for (size_t i = 0; i < nraw; i++) {
                if (!used[i] && raw[i].nameLen == e.nameLen && memcmp(raw[i].name, e.name, e.nameLen) == 0) {
                    used[i] = true;
                    bucketize(cols, slots, cstart, tier.interval, raw[i].vals, rawLen, rawStart, rawInterval, e.scale, raw[i].scale);
                    break;
                }
            }
            if (![w addName:e.name length:e.nameLen scale:e.scale columns:(const int64_t *const *)cols slots:slots]) rc = -EOVERFLOW;
        }
    }
    for (size_t i = 0; i < nraw; i++) {
        if (used[i]) continue;
        BOOL any = NO;
        for (size_t k = 0; k < rawLen; k++)
            if (raw[i].vals[k] != VT_MISSING) {
                any = YES;
                break;
            }
        if (!any) continue;
        for (size_t k = 0; k < 4 * (size_t)slots; k++) colbuf[k] = VT_MISSING;
        bucketize(cols, slots, cstart, tier.interval, raw[i].vals, rawLen, rawStart, rawInterval, raw[i].scale, raw[i].scale);
        if (![w addName:raw[i].name length:raw[i].nameLen scale:raw[i].scale columns:(const int64_t *const *)cols slots:slots]) rc = -EOVERFLOW;
    }
    NSData *file = [w finish];
    if (rc == 0) rc = writeChunk(batch, dir, [NSString stringWithFormat:@"%lld.vch", (long long)cstart], file);
    return rc;
}

// Fold bs into the rollup columns of the chunk at cstart, replacing every
// bucket it has data for; whether any bucket received data.
static bool combine(int64_t **cols, size_t slots, double *sums, bool *hit, int64_t cstart, uint32_t interval,
                    const VTBucketSeries *bs, uint32_t to_scale) {
    int64_t cend = cstart + (int64_t)slots * interval;
    for (size_t b = 0; b < slots; b++) sums[b] = 0, hit[b] = false;
    bool touched = false;
    if (!VT_SANE_TIME(bs->start)) return false;
    for (size_t i = 0; i < bs->len; i++) {
        int64_t n = bs->n[i];
        if (n <= 0) continue;
        int64_t t = bs->start + (int64_t)i * bs->interval;
        if (t < cstart || t >= cend) continue;
        size_t b = (size_t)vt_div_floor(t - cstart, interval);
        if (!hit[b]) {
            hit[b] = true;
            cols[VTColN][b] = 0;
            cols[VTColMin][b] = INT64_MAX;
            cols[VTColMax][b] = INT64_MIN;
        }
        cols[VTColN][b] = vt_sat_add(cols[VTColN][b], n);
        int64_t lo = VTRescale(bs->min[i], bs->scale, to_scale), hi = VTRescale(bs->max[i], bs->scale, to_scale);
        if (lo < cols[VTColMin][b]) cols[VTColMin][b] = lo;
        if (hi > cols[VTColMax][b]) cols[VTColMax][b] = hi;
        sums[b] += (double)VTRescale(bs->avg[i], bs->scale, to_scale) * (double)n;
        touched = true;
    }
    for (size_t b = 0; b < slots; b++)
        if (hit[b]) cols[VTColAvg][b] = vt_f2i(sums[b] / (double)cols[VTColN][b]);
    return touched;
}

static int64_t sat_mul(int64_t a, int64_t b) {
    int64_t r;
    if (__builtin_mul_overflow(a, b, &r)) return (a < 0) != (b < 0) ? INT64_MIN : INT64_MAX;
    return r;
}

int VTMergeBuckets(VTScratch *s, NSString *root, VTTier tier, const VTBucketSeries *in, size_t nin, VTBatch *batch) {
    if (nin == 0) return 0;
    NSString *dir = VTTierDir(root, tier.name);
    int rc = VTMkdirP(dir);
    if (rc) return rc;
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    for (size_t i = 0; i < nin; i++) {
        const VTBucketSeries *bs = &in[i];
        if (bs->len == 0 || !VT_SANE_TIME(bs->start)) continue;
        int64_t a = VTTierChunkStart(tier, bs->start);
        int64_t z = VTTierChunkStart(tier, vt_sat_add(bs->start, sat_mul((int64_t)bs->len - 1, bs->interval)));
        if (a < lo) lo = a;
        if (z > hi) hi = z;
    }
    if (lo > hi) return 0;
    size_t slots = VTTierSlots(tier);
    NSMutableData *colData = [NSMutableData dataWithLength:4 * slots * sizeof(int64_t)];
    int64_t *colbuf = colData.mutableBytes;
    int64_t *cols[4] = {colbuf, colbuf + slots, colbuf + 2 * slots, colbuf + 3 * slots};
    NSMutableData *sumsData = [NSMutableData dataWithLength:slots * sizeof(double)];
    NSMutableData *hitData = [NSMutableData dataWithLength:slots * sizeof(bool)];
    NSMutableData *uData = [NSMutableData dataWithLength:slots * sizeof(uint64_t)];
    NSMutableData *usedData = [NSMutableData dataWithLength:nin * sizeof(bool)];
    double *sums = sumsData.mutableBytes;
    bool *hit = hitData.mutableBytes, *used = usedData.mutableBytes;
    for (int64_t cstart = lo; cstart <= hi && rc == 0; cstart += tier.chunkSecs) {
        @autoreleasepool {
            VTChunkReader *old = nil;
            NSData *oldData = readChunkIn(batch, dir, cstart);
            if (oldData) {
                old = [VTChunkReader readerWithData:oldData];
                if (!old || old.slots != slots || old.interval != tier.interval || old.start != cstart || old.kind != VTKindRollup) {
                    old = nil;
                    VTPreserveCorrupt(dir, cstart);
                }
            }
            VTChunkWriter *w = [[VTChunkWriter alloc] initWithKind:VTKindRollup start:cstart interval:tier.interval
                                                             slots:(uint32_t)slots scratch:s];
            memset(used, 0, nin * sizeof *used);
            bool any = false;
            if (old) {
                VTEntry e;
                while ([old next:&e] == 1) {
                    if (!VTDecodeEntry(&e, cols, slots, uData.mutableBytes)) continue;
                    for (size_t i = 0; i < nin; i++)
                        if (!used[i] && in[i].nameLen == e.nameLen && memcmp(in[i].name, e.name, e.nameLen) == 0) {
                            used[i] = true;
                            combine(cols, slots, sums, hit, cstart, tier.interval, &in[i], e.scale);
                        }
                    if (![w addName:e.name length:e.nameLen scale:e.scale columns:(const int64_t *const *)cols slots:slots])
                        rc = -EOVERFLOW;
                    any = true;
                }
            }
            for (size_t i = 0; i < nin; i++) {
                if (used[i]) continue;
                for (size_t k = 0; k < 4 * slots; k++) colbuf[k] = VT_MISSING;
                if (!combine(cols, slots, sums, hit, cstart, tier.interval, &in[i], in[i].scale)) continue;
                if (![w addName:in[i].name length:in[i].nameLen scale:in[i].scale columns:(const int64_t *const *)cols slots:slots])
                    rc = -EOVERFLOW;
                any = true;
            }
            if (any && rc == 0) rc = writeChunk(batch, dir, [NSString stringWithFormat:@"%lld.vch", (long long)cstart], [w finish]);
        }
    }
    return rc;
}

// ------------------------------------------------------------ queries

void VTAggRaw(VTAgg *a, int64_t v) {
    a->n++;
    if (v < a->min) a->min = v;
    if (v > a->max) a->max = v;
    a->sum += (double)v;
}

void VTAggRollup(VTAgg *a, int64_t n, int64_t lo, int64_t mean, int64_t hi) {
    a->n = (int64_t)((uint64_t)a->n + (uint64_t)n);
    if (lo < a->min) a->min = lo;
    if (hi > a->max) a->max = hi;
    a->sum += (double)mean * (double)n;
}

@implementation VTSeriesResult {
    NSMutableData *_aggData;
}

- (instancetype)initWithName:(NSData *)name buckets:(size_t)nb {
    if ((self = [super init])) {
        _name = [name copy];
        _aggData = [NSMutableData dataWithLength:(nb ? nb : 1) * sizeof(VTAgg)];
        VTAgg *a = _aggData.mutableBytes;
        for (size_t b = 0; b < nb; b++) a[b] = (VTAgg){0, INT64_MAX, INT64_MIN, 0};
    }
    return self;
}

- (VTAgg *)aggs {
    return _aggData.mutableBytes;
}

@end

@implementation VTResult

- (instancetype)initWithNames:(NSArray<NSData *> *)names start:(int64_t)start end:(int64_t)end step:(uint32_t)step tier:(NSString *)tier {
    if ((self = [super init])) {
        if (step < 1) step = 1;
        int64_t span = end - start;
        if (span < 0) span = 0;
        _start = start;
        _step = step;
        _nb = (size_t)vt_div_floor(span + step - 1, step);
        _tier = [tier copy];
        NSMutableArray *series = [NSMutableArray arrayWithCapacity:names.count];
        for (NSData *n in names) [series addObject:[[VTSeriesResult alloc] initWithName:n buckets:_nb]];
        _series = series;
    }
    return self;
}

- (VTSeriesResult *)find:(NSString *)name {
    NSData *d = VTBytes(name);
    for (VTSeriesResult *s in _series)
        if ([s.name isEqualToData:d]) return s;
    return nil;
}

- (void)addRaw32:(NSUInteger)si start:(int64_t)start interval:(uint32_t)interval values:(const int32_t *)vals count:(size_t)n scale:(uint32_t)scale {
    VTSeriesResult *s = _series[si];
    if (s.scale == 0) s.scale = scale;
    VTAgg *aggs = s.aggs;
    uint32_t to = s.scale;
    for (size_t i = 0; i < n; i++) {
        if (vals[i] == VT_NONE32) continue;
        int64_t t = start + (int64_t)i * interval;
        if (t < _start) continue;
        int64_t b = vt_div_floor(t - _start, _step);
        if (b >= (int64_t)_nb) continue;
        VTAggRaw(&aggs[b], VTRescale(vals[i], scale, to));
    }
}

- (void)addRaw64:(NSUInteger)si start:(int64_t)start interval:(uint32_t)interval values:(const int64_t *)vals count:(size_t)n scale:(uint32_t)scale {
    VTSeriesResult *s = _series[si];
    if (s.scale == 0) s.scale = scale;
    VTAgg *aggs = s.aggs;
    uint32_t to = s.scale;
    for (size_t i = 0; i < n; i++) {
        if (vals[i] == VT_MISSING || vals[i] == VT_NONE32) continue;
        int64_t t = start + (int64_t)i * interval;
        if (t < _start) continue;
        int64_t b = vt_div_floor(t - _start, _step);
        if (b >= (int64_t)_nb) continue;
        VTAggRaw(&aggs[b], VTRescale(vals[i], scale, to));
    }
}

@end

VTTier VTPickTier(VTTiers tiers, int64_t start, uint32_t step, int64_t now) {
    const VTTier all[3] = {tiers.raw, tiers.m1, tiers.m15};
    for (int i = 2; i >= 0; i--)
        if (all[i].interval <= step && start >= now - all[i].retention) return all[i];
    for (int i = 0; i < 3; i++)
        if (start >= now - all[i].retention) return all[i];
    return tiers.m15;
}

void VTQueryFiles(NSString *root, VTTier tier, VTResult *res) {
    NSString *dir = VTTierDir(root, tier.name);
    int64_t end = res.start + (int64_t)res.nb * res.step;
    NSMutableDictionary<NSData *, NSNumber *> *index = [NSMutableDictionary dictionary];
    NSArray<VTSeriesResult *> *series = res.series;
    for (NSUInteger i = 0; i < series.count; i++)
        if (!index[series[i].name]) index[series[i].name] = @(i);
    int64_t *cols = NULL;
    uint64_t *u = NULL;
    size_t cap = 0;
    for (NSNumber *sn in VTListChunks(dir)) {
        int64_t s = sn.longLongValue;
        if (s >= end || vt_sat_add(s, tier.chunkSecs) <= res.start) continue;
        NSData *data = VTReadChunk(dir, s);
        if (!data) continue;
        VTChunkReader *cr = [VTChunkReader readerWithData:data];
        if (!cr) continue;
        // a header start far from the file name would overflow slot times
        // (Zig panics there); such a chunk cannot hold sane data
        if (!VT_SANE_TIME(cr.start)) continue;
        int64_t cstart = cr.start;
        uint32_t cint = cr.interval;
        size_t slots = cr.slots;
        int kind = cr.kind;
        VTEntry e;
        while ([cr next:&e] == 1) {
            NSNumber *si = index[[NSData dataWithBytesNoCopy:(void *)e.name length:e.nameLen freeWhenDone:NO]];
            if (!si) continue;
            if (slots * 4 > cap) {
                cap = slots * 4;
                cols = xrealloc(cols, cap * sizeof *cols);
                u = xrealloc(u, cap * sizeof *u);
            }
            int64_t *outs[4] = {cols, cols + slots, cols + 2 * slots, cols + 3 * slots};
            if (!VTDecodeEntry(&e, outs, slots, u)) continue;
            VTSeriesResult *sr = series[si.unsignedIntegerValue];
            if (sr.scale == 0) sr.scale = e.scale;
            uint32_t to = sr.scale;
            VTAgg *aggs = sr.aggs;
            for (size_t i = 0; i < slots; i++) {
                int64_t t = cstart + (int64_t)i * cint;
                if (t < res.start || t >= end) continue;
                size_t b = (size_t)vt_div_floor(t - res.start, res.step);
                if (kind == VTKindRaw) {
                    int64_t v = outs[0][i];
                    if (v == VT_MISSING) continue;
                    VTAggRaw(&aggs[b], VTRescale(v, e.scale, to));
                } else {
                    int64_t n = outs[VTColN][i];
                    if (n == VT_MISSING || n <= 0) continue;
                    VTAggRollup(&aggs[b], n, VTRescale(outs[VTColMin][i], e.scale, to), VTRescale(outs[VTColAvg][i], e.scale, to),
                                VTRescale(outs[VTColMax][i], e.scale, to));
                }
            }
        }
    }
    free(cols);
    free(u);
}

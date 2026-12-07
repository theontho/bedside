// Job files shared by the tracker and the reports (the file half of jobs.zig):
// month names, jsonl summaries, agent-coord's lease array, .vjs blocks.
#import "VTJobs.h"

#include <stdlib.h>
#include <string.h>

#define INTERVAL VT_JOBS_INTERVAL
#define SLOTS VT_JOBS_BLOCK_SLOTS
#define NS VT_JOBS_NSERIES

const char *const VTJobsSeriesNames[VT_JOBS_NSERIES] = {"cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu",
                                                        "psi.mem", "psi.io", "vram", "sm", "w"};
const uint32_t VTJobsSeriesScales[VT_JOBS_NSERIES] = {100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10};

// civil from days (Howard Hinnant)
static void civil(int64_t days, int64_t *y, unsigned *m, unsigned *d) {
    days += 719468;
    int64_t era = (days >= 0 ? days : days - 146096) / 146097;
    unsigned doe = (unsigned)(days - era * 146097);
    unsigned yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    int64_t yy = (int64_t)yoe + era * 400;
    unsigned doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    unsigned mp = (5 * doy + 2) / 153;
    *d = doy - (153 * mp + 2) / 5 + 1;
    *m = mp < 10 ? mp + 3 : mp - 9;
    *y = yy + (*m <= 2);
}

NSString *VTMonthName(int64_t ts) {
    if (ts < 0) ts = 0;
    if (ts > 253402300799) ts = 253402300799; // 9999-12-31T23:59:59, as Zig main
    int64_t y;
    unsigned m, d;
    civil(ts / 86400, &y, &m, &d);
    return [NSString stringWithFormat:@"%04d-%02u", (int)y, m];
}

int64_t VTMonthStart(int64_t y, int64_t m) {
    // days from civil (Howard Hinnant)
    int64_t yy = m <= 2 ? y - 1 : y;
    int64_t era = vt_div_floor(yy, 400);
    int64_t yoe = yy - era * 400;
    int64_t mp = vt_mod_floor(m + 9, 12);
    int64_t doy = vt_div_floor(153 * mp + 2, 5);
    int64_t doe = yoe * 365 + vt_div_floor(yoe, 4) - vt_div_floor(yoe, 100) + doy;
    return (era * 146097 + doe - 719468) * 86400;
}

void VTAppendSummaries(NSString *dir, int64_t since, NSMutableData *out) {
    // month files in name order, as Zig main (byte order: literal comparison)
    NSArray<NSString *> *names = [(VTListDir(dir) ?: @[]) sortedArrayUsingComparator:^NSComparisonResult(NSString *a, NSString *b) {
        return [a compare:b options:NSLiteralSearch];
    }];
    NSString *sinceMonth = VTMonthName(since);
    BOOL first = YES;
    for (NSString *name in names) {
        if (name.length != 13 || ![name hasSuffix:@".jsonl"]) continue;
        if ([[name substringToIndex:7] compare:sinceMonth] == NSOrderedAscending) continue;
        NSData *data = VTReadFile([dir stringByAppendingPathComponent:name], (size_t)256 << 20, NULL);
        if (!data) continue;
        const char *p = data.bytes;
        size_t len = data.length, pos = 0;
        while (pos <= len) {
            size_t e = pos;
            while (e < len && p[e] != '\n') e++;
            const char *line = p + pos;
            size_t ll = e - pos;
            pos = e + 1;
            if (ll < 2 || line[0] != '{' || line[ll - 1] != '}') continue;
            const char *k = memmem(line, ll, "\"end\":", 6);
            if (!k) continue;
            const char *q = k + 6, *qe = q;
            while (qe < line + ll && ((*qe >= '0' && *qe <= '9') || *qe == '-')) qe++;
            if (qe == q) continue;
            char num[32];
            size_t nl = (size_t)(qe - q);
            if (nl >= sizeof num) continue;
            memcpy(num, q, nl);
            num[nl] = 0;
            char *endp;
            long long end = strtoll(num, &endp, 10);
            if (*endp) continue;
            if (end < since) continue;
            if (!first) [out vt_byte:','];
            first = NO;
            [out appendBytes:line length:ll];
        }
    }
}

NSData *VTJobsLeasesSlice(NSData *json) {
    const char *data = json.bytes;
    size_t len = json.length;
    const char *at = memmem(data, len, "\"leases\"", 8);
    if (!at) return nil;
    size_t i = (size_t)(at - data) + 8;
    while (i < len && data[i] != '[') {
        char ch = data[i];
        if (ch != ' ' && ch != ':' && ch != '\n' && ch != '\t' && ch != '\r') return nil;
        i++;
    }
    size_t start = i, depth = 0;
    BOOL inStr = NO;
    for (; i < len; i++) {
        char ch = data[i];
        if (inStr) {
            if (ch == '\\') i++;
            else if (ch == '"') inStr = NO;
            continue;
        }
        if (ch == '"') inStr = YES;
        else if (ch == '[' || ch == '{') depth++;
        else if (ch == ']' || ch == '}') {
            if (depth == 0) return nil;
            if (--depth == 0) return [json subdataWithRange:NSMakeRange(start, i + 1 - start)];
        }
    }
    return nil;
}

void VTJobsEncodeBlock(NSMutableData *p, VTScratch *scratch, NSString *lease, NSString *unit, int64_t start,
                       int32_t block[VT_JOBS_NSERIES][VT_JOBS_BLOCK_SLOTS]) {
    NSData *l = VTBytes(lease), *u = VTBytes(unit);
    [p vt_str:l.bytes length:l.length];
    [p vt_str:u.bytes length:u.length];
    [p vt_i64:start];
    [p vt_u32:INTERVAL];
    [p vt_u32:SLOTS];
    [p vt_varint:NS];
    int64_t v64[SLOTS];
    for (int s = 0; s < NS; s++) {
        [p vt_str:VTJobsSeriesNames[s] length:strlen(VTJobsSeriesNames[s])];
        [p vt_varint:VTJobsSeriesScales[s]];
        for (int i = 0; i < SLOTS; i++) v64[i] = block[s][i] == INT32_MIN ? VT_MISSING : block[s][i];
        VTEncodeColumn(scratch, p, v64, SLOTS);
    }
}

// Next frame (u32 len, u32 crc, payload); stops at the first torn or bad one.
static BOOL frame_next(const uint8_t *data, size_t len, size_t *pos, const uint8_t **payload, size_t *plen) {
    if (len - *pos < 8) return NO;
    uint32_t n = vt_le32(data + *pos), crc = vt_le32(data + *pos + 4);
    if (n > len - *pos - 8) return NO;
    const uint8_t *p = data + *pos + 8;
    if (vt_crc32(p, n) != crc) return NO;
    *payload = p;
    *plen = n;
    *pos += 8 + (size_t)n;
    return YES;
}

// A whole decimal i64 (optional sign), as std.fmt.parseInt.
static BOOL parse_i64(const char *s, size_t n, int64_t *out) {
    size_t i = 0;
    BOOL neg = NO;
    if (i < n && (s[i] == '-' || s[i] == '+')) neg = s[i++] == '-';
    if (i == n) return NO;
    uint64_t v = 0;
    for (; i < n; i++) {
        if (s[i] < '0' || s[i] > '9') return NO;
        if (v > (UINT64_MAX - 9) / 10) return NO;
        v = v * 10 + (uint64_t)(s[i] - '0');
        if (v > (uint64_t)INT64_MAX + (neg ? 1 : 0)) return NO;
    }
    *out = neg ? (int64_t)(0 - v) : (int64_t)v;
    return YES;
}

static BOOL bytes_eq(const uint8_t *p, size_t n, NSData *d) { return n == d.length && (n == 0 || memcmp(p, d.bytes, n) == 0); }

VTResult *VTJobsReadSeries(NSString *dir, NSData *key, int64_t startHint) {
    int64_t lo = INT64_MAX, hi = INT64_MIN;
    NSMutableArray<NSNumber *> *days = [NSMutableArray array];
    for (NSString *name in VTListDir(dir) ?: @[]) {
        if (![name hasSuffix:@".vjs"]) continue;
        const char *c = name.UTF8String;
        int64_t d;
        if (!parse_i64(c, strlen(c) - 4, &d) || !VT_SANE_TIME(d)) continue;
        if (startHint > 0 && d + 86400 < startHint) continue;
        [days addObject:@(d)];
    }
    [days sortUsingSelector:@selector(compare:)];
    NSMutableData *blocks = [NSMutableData data]; // matching payloads, each prefixed by its u32 length
    for (NSNumber *day in days) {
        NSData *data = VTReadFile([NSString stringWithFormat:@"%@/%lld.vjs", dir, day.longLongValue], (size_t)1 << 30, NULL);
        if (!data) continue;
        size_t pos = 0, plen;
        const uint8_t *payload;
        while (frame_next(data.bytes, data.length, &pos, &payload, &plen)) {
            VTCursor r = vt_cursor(payload, plen);
            const uint8_t *lease, *unit;
            size_t leaseLen, unitLen;
            int64_t st;
            if (!vt_str(&r, &lease, &leaseLen) || !vt_str(&r, &unit, &unitLen)) continue;
            if (!bytes_eq(lease, leaseLen, key) && !bytes_eq(unit, unitLen, key)) continue;
            if (!vt_i64(&r, &st) || !VT_SANE_TIME(st)) continue; // Zig: st + 300 can overflow
            if (st < lo) lo = st;
            if (st + SLOTS * INTERVAL > hi) hi = st + SLOTS * INTERVAL;
            [blocks vt_u32:(uint32_t)plen];
            [blocks appendBytes:payload length:plen];
        }
    }
    if (startHint > 0 && VT_SANE_TIME(startHint)) {
        int64_t a = startHint - vt_mod_floor(startHint, INTERVAL), b = VTNowS() + INTERVAL;
        if (a < lo) lo = a;
        if (b > hi) hi = b;
    }
    if (lo > hi) {
        lo = 0;
        hi = INTERVAL;
    }
    // keep at most ~4000 buckets
    int64_t span = hi - lo;
    int64_t step = vt_div_floor(span + 3999, 4000);
    if (step < INTERVAL) step = INTERVAL;
    if (step > (int64_t)UINT32_MAX - INTERVAL) step = (int64_t)UINT32_MAX - INTERVAL;
    uint32_t aligned = (uint32_t)step + (uint32_t)((INTERVAL - step % INTERVAL) % INTERVAL);
    NSMutableArray<NSData *> *sn = [NSMutableArray array];
    for (int s = 0; s < NS; s++) [sn addObject:[NSData dataWithBytes:VTJobsSeriesNames[s] length:strlen(VTJobsSeriesNames[s])]];
    VTResult *res = [[VTResult alloc] initWithNames:sn start:lo end:hi step:aligned tier:@"job"];
    for (int s = 0; s < NS; s++) res.series[s].scale = VTJobsSeriesScales[s];
    int64_t col[SLOTS];
    uint64_t u[SLOTS];
    const uint8_t *bp = blocks.bytes;
    size_t pos = 0, blen = blocks.length;
    while (pos + 4 <= blen) {
        uint32_t plen = vt_le32(bp + pos);
        VTCursor r = vt_cursor(bp + pos + 4, plen);
        pos += 4 + plen;
        const uint8_t *lease, *unit;
        size_t leaseLen, unitLen;
        int64_t st;
        uint32_t iv, n;
        uint64_t ns;
        if (!vt_str(&r, &lease, &leaseLen) || !vt_str(&r, &unit, &unitLen) || !vt_i64(&r, &st) || !vt_u32(&r, &iv) || !vt_u32(&r, &n))
            continue;
        if (n != SLOTS || iv != INTERVAL) continue;
        if (!vt_varint(&r, &ns)) continue;
        for (uint64_t k = 0; k < ns; k++) {
            const uint8_t *name;
            size_t nameLen;
            uint64_t scale;
            if (!vt_str(&r, &name, &nameLen) || !vt_varint(&r, &scale)) break;
            if (!VTDecodeColumn(&r, col, SLOTS, u)) break;
            if (scale == 0 || scale > UINT32_MAX) continue; // Zig: @intCast panics
            for (int s = 0; s < NS; s++)
                if (nameLen == strlen(VTJobsSeriesNames[s]) && memcmp(name, VTJobsSeriesNames[s], nameLen) == 0)
                    [res addRaw64:(NSUInteger)s start:st interval:iv values:col count:SLOTS scale:(uint32_t)scale];
        }
    }
    return res;
}

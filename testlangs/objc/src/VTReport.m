#import "VTReport.h"
#import "VTJSON.h"
#import "VTJobs.h"
#import "VTSeries.h"

#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

// Max buckets per series fetched for statistics.
#define MAX_BUCKETS 50000

// Column-aligned text goes through C snprintf: NSString's %-Ns pads by UTF-16
// units and converts %s with the system C-string encoding, neither of which
// matches Zig's byte-oriented formatting.
#define CF(buf, ...) (snprintf(buf, sizeof buf, __VA_ARGS__), buf)

NSString *VTInfoGet(NSString *info, NSString *key) {
    for (NSString *line in [info componentsSeparatedByString:@"\n"]) {
        NSRange eq = [line rangeOfString:@"="];
        if (eq.location == NSNotFound) continue;
        if ([[line substringToIndex:eq.location] isEqualToString:key]) return [line substringFromIndex:eq.location + 1];
    }
    return nil;
}

// ------------------------------------------------------------ source

@implementation VTSource {
    NSMutableArray<NSData *> *_nameList;
}

static void addName(NSMutableArray<NSData *> *names, NSMutableSet *seen, NSData *n) {
    if ([seen containsObject:n]) return;
    [seen addObject:n];
    [names addObject:n];
}

+ (instancetype)open:(VTConfig *)cfg host:(NSString *)hostArg {
    VTSource *s = [VTSource new];
    s->_config = cfg;
    s->_nameList = [NSMutableArray array];
    NSMutableSet *seen = [NSMutableSet set];
    NSString *addr = cfg.socket;
    if (hostArg) addr = [cfg addressOfHost:hostArg] ?: hostArg;
    VTConnection *c = [VTConnection connectTo:addr];
    if (c) {
        NSMutableData *b = [NSMutableData data];
        VTFrameEnd(b, VTFrameBegin(b, 'i'));
        VTFrameEnd(b, VTFrameBegin(b, 's'));
        NSData *info = nil, *dir = nil;
        if ([c send:b]) info = [c await:'I' timeout:5000 serverError:NULL];
        if (info) dir = [c await:'D' timeout:5000 serverError:NULL];
        [c close];
        // the subscription above would keep streaming; queries use a fresh connection
        VTConnection *q = (info && dir) ? [VTConnection connectTo:addr] : nil;
        if (!q) {
            VTErr(@"vitals: cannot talk to %@\n", addr);
            return nil;
        }
        s->_conn = q;
        s->_info = VTStringFromData(info);
        VTCursor r = vt_cursor_data(dir);
        uint32_t gen;
        uint16_t n;
        if (vt_u32(&r, &gen) && vt_u16(&r, &n)) {
            for (uint16_t i = 0; i < n; i++) {
                const uint8_t *nm;
                size_t nl;
                uint32_t scale;
                if (!vt_str16(&r, &nm, &nl) || !vt_u32(&r, &scale)) break;
                [s->_nameList addObject:[NSData dataWithBytes:nm length:nl]];
            }
        }
        double iv;
        // clamp: Zig's @intFromFloat panics on an out-of-range remote value
        s->_interval = [s num:@"interval" value:&iv] && iv >= 1 ? (iv > 86400 ? 86400 : (uint32_t)iv) : 1;
        s->_label = VTInfoGet(s->_info, @"host") ?: addr;
    } else {
        if (hostArg) {
            VTErr(@"vitals: cannot connect to %@\n", addr);
            return nil;
        }
        // series names from the newest raw chunks
        NSString *dir = VTTierDir(cfg.dataDir, "raw");
        NSArray<NSNumber *> *starts = VTListChunks(dir);
        NSUInteger seenChunks = 0;
        for (NSNumber *st in starts.reverseObjectEnumerator) {
            if (seenChunks++ >= 3) break;
            NSData *data = VTReadChunk(dir, st.longLongValue);
            VTChunkReader *cr = data ? [VTChunkReader readerWithData:data] : nil;
            VTEntry e;
            while (cr && [cr next:&e] == 1) addName(s->_nameList, seen, [NSData dataWithBytes:e.name length:e.nameLen]);
        }
        s->_interval = cfg.interval ? cfg.interval : 1;
        s->_label = [NSString stringWithFormat:@"%@ (files; open hour not included)", VTHostnameShort()];
        NSMutableString *ib = [NSMutableString stringWithFormat:@"baseline_watts=%@\npsu_efficiency=%@\ncurrency=%@\n",
                                                                VTZig(cfg.baselineWatts, -1), VTZig(cfg.psuEfficiency, -1), cfg.currency];
        if (cfg.hasPrice) [ib appendFormat:@"price_per_kwh=%@\n", VTZig(cfg.pricePerKwh, -1)];
        s->_info = ib;
    }
    NSMutableArray *strs = [NSMutableArray arrayWithCapacity:s->_nameList.count];
    for (NSData *d in s->_nameList) [strs addObject:VTStringFromData(d)];
    s->_nameStrings = strs;
    return s;
}

- (NSArray<NSData *> *)names {
    return _nameList;
}

- (NSString *)get:(NSString *)key {
    return VTInfoGet(_info, key);
}

- (BOOL)num:(NSString *)key value:(double *)out {
    NSString *v = [self get:key];
    if (v.length == 0) return NO;
    const char *c = v.UTF8String;
    char *e;
    double d = strtod(c, &e);
    if (*e) return NO;
    *out = d;
    return YES;
}

- (VTEnergyParams)params {
    VTEnergyParams p = {30, 0.9};
    [self num:@"baseline_watts" value:&p.baselineWatts];
    [self num:@"psu_efficiency" value:&p.psuEfficiency];
    return p;
}

- (VTRFrame *)query:(NSArray<NSData *> *)names start:(int64_t)start end:(int64_t)end step:(uint32_t)step {
    if (_conn) {
        NSMutableData *b = [NSMutableData data];
        VTEncodeQuery(b, start, end, step, names);
        if (![_conn send:b]) return nil;
        NSData *p = [_conn await:'R' timeout:60000 serverError:NULL];
        VTRFrame *f = p ? [VTRFrame decode:p.bytes length:p.length] : nil;
        // callers index series by position: a daemon must answer every name
        if (f && f.series.count != names.count) {
            _queryError = @"Corrupt";
            return nil;
        }
        return f;
    }
    // the daemon's limits: a huge --since must not allocate gigabytes
    const char *bad = VTCheckQuery(start, end, step, names);
    if (bad) {
        _queryError = @(bad);
        return nil;
    }
    VTTier tier = VTPickTier(_config.tiers, start, step, VTNowS());
    VTResult *res = [[VTResult alloc] initWithNames:names start:start end:end step:step tier:@(tier.name)];
    VTQueryFiles(_config.dataDir, tier, res);
    return [VTRFrame fromResult:res];
}

@end

static double real(int32_t v, uint32_t scale) { return (double)v / (double)(scale ? scale : 1); }

VTLookup VTFrameLookup(VTRFrame *f, size_t i) {
    return ^BOOL(NSString *name, double *out) {
        VTRSeries *s = [f find:name];
        if (!s) return NO;
        const VTBucket *b = &s.b[i];
        if (b->n <= 0) return NO;
        *out = real(b->avg, s.scale);
        return YES;
    };
}

uint32_t VTPickStep(uint32_t interval, int64_t span, size_t cap) {
    if (interval == 0) interval = 1;
    int64_t per = vt_div_floor(vt_sat_add(span, (int64_t)cap) - 1, (int64_t)cap);
    int64_t st = per > interval ? per : interval;
    // at most a year per bucket (a span of thousands of years is not data)
    if (st > 365 * 86400) st = 365 * 86400;
    uint32_t step = (uint32_t)st;
    if (step > 60) step = (uint32_t)(((uint64_t)step + 59) / 60 * 60);
    else step = (step + interval - 1) / interval * interval;
    return step;
}

static BOOL parseSince(NSString *arg, NSString *dflt, int64_t *out) {
    NSString *txt = arg ?: dflt;
    if (VTParseTime(txt, VTNowS(), out)) return YES;
    VTErr(@"vitals: bad --since '%@' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n", txt);
    return NO;
}

static void jsonNum(BOOL have, double x) {
    if (have && isfinite(x)) VTOut(VTZig(x, 3));
    else VTOutC("null");
}

static void jsonStrBytes(const void *p, size_t n) {
    NSMutableData *b = [NSMutableData data];
    VTJSONEscape(b, p, n);
    VTOutData(b);
}

static void jsonStr(NSString *s) {
    NSData *d = VTBytes(s);
    jsonStrBytes(d.bytes, d.length);
}

// ------------------------------------------------------------ summary

typedef struct {
    double avg, p5, p50, p95, max;
    BOOL hasThr;
    double thr, above;
} stats_t;

static int cmp_double(const void *a, const void *b) {
    double x = *(const double *)a, y = *(const double *)b;
    return (x > y) - (x < y);
}

static double quantile(const double *v, size_t n, double p) { return v[(size_t)vt_f2i(p * (double)(n - 1))]; }

static BOOL computeStats(VTRSeries *s, size_t nb, NSString *name, stats_t *st) {
    NSMutableData *vd = [NSMutableData dataWithLength:(nb + 1) * sizeof(double)];
    double *vals = vd.mutableBytes;
    size_t nv = 0;
    double sum = 0, n = 0, mx = -INFINITY, above = 0, thr = 0;
    BOOL hasThr = VTDefaultThreshold(name, &thr);
    const VTBucket *bs = s.b;
    for (size_t i = 0; i < nb; i++) {
        const VTBucket *bk = &bs[i];
        if (bk->n <= 0) continue;
        double v = real(bk->avg, s.scale), w = (double)bk->n;
        vals[nv++] = v;
        sum += v * w;
        n += w;
        double m = real(bk->max, s.scale);
        if (m > mx) mx = m;
        if (hasThr && v > thr) above += w;
    }
    if (nv == 0) return NO;
    qsort(vals, nv, sizeof *vals, cmp_double);
    st->avg = sum / n;
    st->p5 = quantile(vals, nv, 0.05);
    st->p50 = quantile(vals, nv, 0.5);
    st->p95 = quantile(vals, nv, 0.95);
    st->max = mx;
    st->hasThr = hasThr;
    st->thr = thr;
    st->above = hasThr ? 100 * above / n : 0;
    return YES;
}

static BOOL summaryWanted(NSString *name) { return ![name hasPrefix:@"c."]; }

typedef struct {
    double kwh, coveredS, avgW, idleW;
    BOOL hasIdle, hasMethod;
    VTPowerMethod method;
} energy_stats_t;

static NSArray<NSData *> *dataNames(NSArray<NSString *> *names) {
    NSMutableArray *out = [NSMutableArray arrayWithCapacity:names.count];
    for (NSString *n in names) [out addObject:VTBytes(n)];
    return out;
}

static energy_stats_t computeEnergy(VTSource *src, int64_t start, int64_t end, uint32_t step) {
    energy_stats_t es = {0};
    NSArray<NSString *> *inputs = VTEnergyInputs(src.nameStrings);
    if (inputs.count == 0) return es;
    VTRFrame *f = [src query:dataNames(inputs) start:start end:end step:step];
    if (!f) return es;
    VTEnergyParams p = src.params;
    double j = 0;
    NSMutableData *wd = [NSMutableData dataWithLength:((size_t)f.nb + 1) * sizeof(double)];
    double *ws = wd.mutableBytes;
    size_t nws = 0;
    for (size_t i = 0; i < f.nb; i++) {
        int32_t n = 0;
        for (VTRSeries *s in f.series)
            if (s.b[i].n > n) n = s.b[i].n;
        if (n <= 0) continue;
        double w;
        VTPowerMethod m;
        if (!VTEnergyWall(VTFrameLookup(f, i), src.nameStrings, p, &w, &m)) continue;
        es.method = m;
        es.hasMethod = YES;
        double secs = (double)n * (double)src.interval;
        double covered = secs < (double)step ? secs : (double)step;
        j += w * covered;
        es.coveredS += covered;
        ws[nws++] = w;
    }
    es.kwh = j / 3.6e6;
    if (es.coveredS > 0) es.avgW = j / es.coveredS;
    if (nws > 0) {
        qsort(ws, nws, sizeof *ws, cmp_double);
        es.idleW = ws[(size_t)vt_f2i(0.05 * (double)(nws - 1))];
        es.hasIdle = YES;
    }
    return es;
}

static const char *z(double v, int prec) {
    // a small ring of buffers so several numbers fit in one printf
    static char ring[16][400];
    static int at;
    char *b = ring[at++ & 15];
    return vt_zfmt(b, sizeof ring[0], v, prec);
}

int VTCmdSummary(VTConfig *cfg, NSString *host, NSString *sinceArg, BOOL asJson) {
    VTSource *src = [VTSource open:cfg host:host];
    if (!src) return 1;
    int64_t now = VTNowS(), startRaw;
    if (!parseSince(sinceArg, @"7d", &startRaw)) return 1;
    int64_t span = now - startRaw;
    uint32_t step = VTPickStep(src.interval, span, MAX_BUCKETS);
    int64_t start = startRaw - vt_mod_floor(startRaw, step);
    NSMutableArray<NSData *> *statNames = [NSMutableArray array];
    NSMutableData *statData = [NSMutableData data];
    NSString *tier = @"";
    double coverage = 0;
    for (NSUInteger i = 0; i < src.names.count; i++) {
        NSString *name = src.nameStrings[i];
        if (!summaryWanted(name)) continue;
        VTRFrame *f = [src query:@[ src.names[i] ] start:start end:now step:step];
        if (!f) {
            VTErr(@"vitals: %@\n", src.queryError ?: @"query failed");
            return 1;
        }
        tier = f.tier;
        if ([name isEqualToString:@"cpu"] && f.series.count > 0) {
            double n = 0;
            const VTBucket *b = f.series[0].b;
            for (size_t k = 0; k < f.nb; k++)
                if (b[k].n > 0) n += b[k].n;
            double perBucket = (double)step / (double)src.interval;
            coverage = 100 * n / (perBucket * (double)f.nb);
        }
        if (f.series.count > 0) {
            stats_t st = {0};
            if (computeStats(f.series[0], f.nb, name, &st)) {
                [statNames addObject:src.names[i]];
                [statData appendBytes:&st length:sizeof st];
            }
        }
    }
    const stats_t *stats = statData.bytes;
    size_t nst = statNames.count;
    energy_stats_t es = computeEnergy(src, start, now, step);
    double price = 0;
    BOOL hasPrice = [src num:@"price_per_kwh" value:&price];
    NSString *cur = [src get:@"currency"] ?: @"$";
    char b[512];
    if (asJson) {
        VTOutC("{\"host\":");
        jsonStr(src.label);
        VTOutC(CF(b, ",\"start\":%lld,\"end\":%lld,\"step\":%u,\"tier\":", (long long)start, (long long)now, step));
        jsonStr(tier);
        VTOutC(",\"coverage_pct\":");
        jsonNum(YES, coverage);
        VTOutC(",\"series\":[");
        for (size_t i = 0; i < nst; i++) {
            const stats_t *s = &stats[i];
            if (i > 0) VTOutC(",");
            VTOutC("{\"name\":");
            jsonStrBytes(statNames[i].bytes, statNames[i].length);
            VTOutC(",\"unit\":");
            jsonStr(VTUnitSuffix(VTUnitOf(VTStringFromData(statNames[i]))));
            VTOutC(",\"avg\":");
            jsonNum(YES, s->avg);
            VTOutC(",\"p5\":");
            jsonNum(YES, s->p5);
            VTOutC(",\"p50\":");
            jsonNum(YES, s->p50);
            VTOutC(",\"p95\":");
            jsonNum(YES, s->p95);
            VTOutC(",\"max\":");
            jsonNum(YES, s->max);
            VTOutC(",\"threshold\":");
            jsonNum(s->hasThr, s->thr);
            VTOutC(",\"above_pct\":");
            jsonNum(s->hasThr, s->above);
            VTOutC("}");
        }
        VTOutC("],\"energy\":{\"kwh\":");
        jsonNum(YES, es.kwh);
        VTOutC(",\"avg_w\":");
        jsonNum(YES, es.avgW);
        VTOutC(",\"covered_s\":");
        jsonNum(YES, es.coveredS);
        VTOutC(",\"cost\":");
        jsonNum(hasPrice, es.kwh * price);
        VTOutC(",\"currency\":");
        jsonStr(cur);
        VTOutC(",\"idle_w\":");
        jsonNum(es.hasIdle, es.idleW);
        VTOutC(",\"idle_kwh_year\":");
        jsonNum(es.hasIdle, es.idleW * 8.766);
        VTOutC(",\"idle_cost_year\":");
        jsonNum(es.hasIdle && hasPrice, es.idleW * 8.766 * price);
        VTOutC(",\"method\":");
        jsonStr(es.hasMethod ? VTPowerMethodTag(es.method) : @"none");
        VTOutC("}}\n");
    } else {
        VTOut([NSString stringWithFormat:@"%@  ·  %@ → %@  ·  coverage %s%%  ·  %@ tier, %us buckets\n\n", src.label, VTFormatLocal(start),
                                         VTFormatLocal(now), z(coverage, 1), tier, step]);
        VTOutC(CF(b, "%-18s %6s %9s %9s %9s %9s %9s  %s\n", "series", "unit", "avg", "p5", "p50", "p95", "max", "time above"));
        for (size_t i = 0; i < nst; i++) {
            const stats_t *s = &stats[i];
            char above[96] = "";
            if (s->hasThr) snprintf(above, sizeof above, "%5s%% >%s", z(s->above, 1), z(s->thr, -1));
            NSData *name = statNames[i];
            VTOutData(name);
            for (size_t k = name.length; k < 18; k++) VTOutC(" ");
            NSString *unit = VTUnitSuffix(VTUnitOf(VTStringFromData(name)));
            VTOutC(CF(b, " %6s %9s %9s %9s %9s %9s  %s\n", unit.UTF8String, z(s->avg, 1), z(s->p5, 1), z(s->p50, 1), z(s->p95, 1),
                      z(s->max, 1), above));
        }
        VTOutC("\n");
        if (es.hasMethod) {
            VTOut([NSString stringWithFormat:@"energy   %s kWh over %s h  ·  avg %s W  ·  %@\n", z(es.kwh, 2), z(es.coveredS / 3600, 1),
                                             z(es.avgW, 0), VTPowerMethodText(es.method)]);
            if (hasPrice) VTOut([NSString stringWithFormat:@"cost     %@%s at %@%s/kWh\n", cur, z(es.kwh * price, 2), cur, z(price, -1)]);
            if (es.hasIdle) {
                VTOut([NSString stringWithFormat:@"idle     floor (p5) %s W  ·  %s kWh/year", z(es.idleW, 0), z(es.idleW * 8.766, 0)]);
                if (hasPrice) VTOut([NSString stringWithFormat:@"  ·  %@%s/year", cur, z(es.idleW * 8.766 * price, 0)]);
                VTOutC("\n");
            }
        } else {
            VTOutC("energy   no power series recorded\n");
        }
    }
    VTOutFlush();
    return 0;
}

// ------------------------------------------------------------ jobs

@interface VTReportJobRow : NSObject {
@public
    NSString *key;
    size_t count, live;
    double wall, resCoreS, usedCoreS, p95Max, memPeak, resMem, vramPeak, gpuS, wh, lastEnd;
}
@end

@implementation VTReportJobRow
@end

static NSString *dur(double sIn) {
    uint64_t s = sIn > 0 ? (sIn >= 0x1p63 ? (uint64_t)INT64_MAX : (uint64_t)sIn) : 0; // Zig main: satI64 (truncates, saturates at INT64_MAX)
    if (s < 3600) return [NSString stringWithFormat:@"%llum%02llus", (unsigned long long)(s / 60), (unsigned long long)(s % 60)];
    if (s < 86400 * 2) return [NSString stringWithFormat:@"%lluh%02llum", (unsigned long long)(s / 3600), (unsigned long long)(s % 3600 / 60)];
    return [NSString stringWithFormat:@"%llud%02lluh", (unsigned long long)(s / 86400), (unsigned long long)(s % 86400 / 3600)];
}

static NSString *bytesH(double n) { return VTHumanBytes(n > 0 ? n : 0); }

// printf-style %-Ns / %Ns on bytes; the job key is cut to 30 bytes first.
static void outPadBytes(NSData *d, size_t width, BOOL right) {
    size_t n = d.length;
    if (right)
        for (size_t i = n; i < width; i++) VTOutC(" ");
    VTOutBytes(d.bytes, n);
    if (!right)
        for (size_t i = n; i < width; i++) VTOutC(" ");
}

int VTCmdJobs(VTConfig *cfg, NSString *host, NSString *sinceArg, NSString *by, BOOL asJson) {
    VTSource *src = [VTSource open:cfg host:host];
    if (!src) return 1;
    int64_t since;
    if (!parseSince(sinceArg, @"7d", &since)) return 1;
    NSMutableData *text = [NSMutableData data];
    if (src.conn) {
        NSMutableData *req = [NSMutableData data];
        NSUInteger at = VTFrameBegin(req, 'j');
        [req vt_i64:since];
        VTFrameEnd(req, at);
        NSData *reply = [src.conn send:req] ? [src.conn await:'J' timeout:30000 serverError:NULL] : nil;
        if (!reply) return 1;
        [text appendData:reply];
    } else {
        [text vt_cstr:"{\"live\":[],\"done\":["];
        VTAppendSummaries([cfg.dataDir stringByAppendingString:@"/jobs"], since, text);
        [text vt_cstr:"]}"];
    }
    if (asJson && !by) {
        VTOutData(text);
        VTOutC("\n");
        VTOutFlush();
        return 0;
    }
    NSString *keyField = nil;
    if (by) {
        if ([by isEqualToString:@"label"] || [by isEqualToString:@"as"] || [by isEqualToString:@"repo"]) keyField = by;
        else if ([by isEqualToString:@"agent"] || [by isEqualToString:@"requester"]) keyField = @"as";
        else {
            VTErr(@"vitals: --by takes label, as (requester) or repo\n");
            return 1;
        }
    }
    id v = VTJSONParse(text);
    // the reply comes from the socket or the network: anything but an
    // object is Corrupt
    if (![v isKindOfClass:[NSDictionary class]]) {
        VTErr(@"vitals: Corrupt\n");
        return 1;
    }
    NSMutableArray<VTReportJobRow *> *rows = [NSMutableArray array];
    NSMutableDictionary<NSString *, VTReportJobRow *> *byKey = [NSMutableDictionary dictionary];
    NSArray *parts = @[ @"live", @"done" ];
    for (NSUInteger part = 0; part < 2; part++) {
        NSArray *arr = v[parts[part]];
        if (![arr isKindOfClass:[NSArray class]]) continue;
        for (NSDictionary *o in arr) {
            if (![o isKindOfClass:[NSDictionary class]]) continue;
            NSString *key = VTJSONStr(o[keyField ?: @"lease"]);
            VTReportJobRow *r = keyField ? byKey[key] : nil;
            if (!r) {
                r = [VTReportJobRow new];
                NSString *label = VTJSONStr(o[@"label"]);
                r->key = (!keyField && label.length) ? label : key;
                [rows addObject:r];
                if (keyField) byKey[key] = r;
            }
            double wall = VTJSONNum(o[@"wall"]);
            r->count++;
            if (part == 0) r->live++;
            r->wall += wall;
            r->resCoreS += VTJSONNum(o[@"res_cores"]) * wall;
            r->usedCoreS += VTJSONNum(o[@"cores_avg"]) * wall;
            r->p95Max = MAX(r->p95Max, VTJSONNum(o[@"cores_p95"]));
            r->memPeak = MAX(r->memPeak, VTJSONNum(o[@"mem_peak"]));
            r->resMem = MAX(r->resMem, VTJSONNum(o[@"res_mem"]));
            r->vramPeak = MAX(r->vramPeak, VTJSONNum(o[@"vram_peak"]));
            r->gpuS += VTJSONNum(o[@"gpu_active_s"]);
            r->wh += VTJSONNum(o[@"e_wh"]);
            r->lastEnd = MAX(r->lastEnd, o[@"end"] ? VTJSONNum(o[@"end"]) : (double)VTNowS());
        }
    }
    // stable sort by energy, descending (NSArray's sort is stable with NSSortStable)
    [rows sortWithOptions:NSSortStable
          usingComparator:^NSComparisonResult(VTReportJobRow *a, VTReportJobRow *b) {
              return a->wh > b->wh ? NSOrderedAscending : a->wh < b->wh ? NSOrderedDescending : NSOrderedSame;
          }];
    double price = 0;
    BOOL hasPrice = [src num:@"price_per_kwh" value:&price];
    NSString *cur = [src get:@"currency"] ?: @"$";
    char b[1024];
    if (asJson) {
        VTOutC("[");
        for (NSUInteger i = 0; i < rows.count; i++) {
            VTReportJobRow *r = rows[i];
            if (i > 0) VTOutC(",");
            VTOutC("{\"key\":");
            jsonStr(r->key);
            VTOutC(CF(b,
                      ",\"jobs\":%zu,\"live\":%zu,\"wall_s\":%s,\"reserved_core_h\":%s,\"used_core_h\":%s,\"cores_p95_max\":%s,"
                      "\"mem_peak\":%s,\"res_mem\":%s,\"vram_peak\":%s,\"gpu_active_s\":%s,\"wh\":%s,\"cost\":",
                      r->count, r->live, z(r->wall, 0), z(r->resCoreS / 3600, 2), z(r->usedCoreS / 3600, 2), z(r->p95Max, 2),
                      z(r->memPeak, 0), z(r->resMem, 0), z(r->vramPeak, 0), z(r->gpuS, 0), z(r->wh, 2)));
            jsonNum(hasPrice, r->wh / 1000 * price);
            VTOutC("}");
        }
        VTOutC("]\n");
    } else {
        VTOut([NSString stringWithFormat:@"%@  ·  jobs since %@%s\n\n", src.label, VTFormatLocal(since),
                                         src.conn ? "" : " (finished jobs only)"]);
        VTOutC(CF(b, "%-30s %4s %8s %13s %5s %15s %7s %6s %9s %8s\n", keyField ? keyField.UTF8String : "job", "n", "wall",
                  "core-h used/res", "p95", "mem peak/res", "vram", "gpu-h", "energy", "cost"));
        for (VTReportJobRow *r in rows) {
            NSString *k = r->key.length ? r->key : @"(none)";
            NSString *cb = [NSString stringWithFormat:@"%s/%s", z(r->usedCoreS / 3600, 1), z(r->resCoreS / 3600, 1)];
            NSString *mb = [NSString stringWithFormat:@"%@/%@", bytesH(r->memPeak), r->resMem > 0 ? bytesH(r->resMem) : @"-"];
            NSString *vb = r->vramPeak > 0 ? bytesH(r->vramPeak) : @"-";
            NSString *eb = [NSString stringWithFormat:@"%sWh", z(r->wh, 1)];
            NSString *kb = hasPrice ? [NSString stringWithFormat:@"%@%s", cur, z(r->wh / 1000 * price, 2)] : @"-";
            NSData *kd30 = VTBytes(k);
            if (kd30.length > 30) {
                // cut on a UTF-8 character boundary (Zig main's utf8Prefix)
                const uint8_t *kp = kd30.bytes;
                size_t kn = 30;
                while (kn > 0 && (kp[kn] & 0xC0) == 0x80) kn--;
                kd30 = [kd30 subdataWithRange:NSMakeRange(0, kn)];
            }
            outPadBytes(kd30, 30, NO);
            VTOutC(CF(b, " %4zu ", r->count));
            outPadBytes(VTBytes(dur(r->wall)), 8, YES);
            VTOutC(" ");
            outPadBytes(VTBytes(cb), 13, YES);
            VTOutC(CF(b, " %5s ", z(r->p95Max, 1)));
            outPadBytes(VTBytes(mb), 15, YES);
            VTOutC(" ");
            outPadBytes(VTBytes(vb), 7, YES);
            VTOutC(CF(b, " %6s ", z(r->gpuS / 3600, 1)));
            outPadBytes(VTBytes(eb), 9, YES);
            VTOutC(" ");
            outPadBytes(VTBytes(kb), 8, YES);
            VTOutC(r->live > 0 ? "  (running)\n" : "\n");
        }
        if (rows.count == 0) {
            // why nothing is listed: tracking off (info jobs=0), agent-coord not
            // installed (the answer's agent_coord is false), or no jobs
            id ac = v[@"agent_coord"];
            const char *note = [[src get:@"jobs"] isEqualToString:@"0"]                    ? VT_JOBS_MSG_OFF
                               : [ac isKindOfClass:[NSNumber class]] && ![ac boolValue] ? VT_JOBS_MSG_NO_AGENT_COORD
                                                                                         : "no agent-coord jobs in this period";
            VTOutC(note);
            VTOutC("\n");
        }
    }
    VTOutFlush();
    return 0;
}

// ------------------------------------------------------------ export

int VTCmdExport(VTConfig *cfg, NSString *host, NSString *sinceArg, NSString *untilArg, NSString *stepArg, NSString *metrics, BOOL withWall) {
    VTSource *src = [VTSource open:cfg host:host];
    if (!src) return 1;
    int64_t startRaw, end = VTNowS();
    if (!parseSince(sinceArg, @"1d", &startRaw)) return 1;
    if (untilArg && !VTParseTime(untilArg, VTNowS(), &end)) return 1;
    if (end <= startRaw) return 1;
    // the store cannot hold times outside ±2^62 s
    if (!VT_SANE_TIME(startRaw) || !VT_SANE_TIME(end)) return 1;
    int64_t span = end - startRaw;
    uint32_t step;
    if (stepArg) {
        int64_t d = VTParseDuration(stepArg);
        if (d < 0 || d > UINT32_MAX) return 1;
        step = (uint32_t)d;
    } else {
        step = VTPickStep(src.interval, span, 200000);
    }
    if (step < src.interval) step = src.interval;
    if (vt_div_floor(span, step) > 200000) step = VTPickStep(src.interval, span, 200000);
    int64_t start = startRaw - vt_mod_floor(startRaw, step);
    // before the columns are allocated (daemon or not)
    const char *bad = VTCheckQuery(start, end, step, @[]);
    if (bad) {
        VTErr(@"vitals: %s\n", bad);
        return 1;
    }
    NSMutableArray<NSData *> *names = [NSMutableArray array];
    if (metrics) {
        for (NSString *m in [metrics componentsSeparatedByString:@","])
            if (m.length) [names addObject:VTBytes(m)];
    } else {
        for (NSUInteger i = 0; i < src.names.count; i++)
            if (summaryWanted(src.nameStrings[i])) [names addObject:src.names[i]];
    }
    size_t nn = names.count;
    size_t nb = (size_t)vt_div_floor(end - start + step - 1, step);
    NSMutableData *colData = [NSMutableData dataWithLength:(nn + 1) * (nb + 1) * sizeof(double)];
    double *cols = colData.mutableBytes;
#define COL(c, i) cols[(size_t)(c) * (nb + 1) + (i)]
    for (size_t c = 0; c < nn; c++) {
        for (size_t i = 0; i < nb; i++) COL(c, i) = NAN;
        VTRFrame *f = [src query:@[ names[c] ] start:start end:end step:step];
        if (!f) {
            VTErr(@"vitals: %@\n", src.queryError ?: @"query failed");
            return 1;
        }
        if (f.series.count > 0) {
            VTRSeries *s = f.series[0];
            for (size_t i = 0; i < f.nb && i < nb; i++)
                if (s.b[i].n > 0) COL(c, i) = real(s.b[i].avg, s.scale);
        }
    }
    NSMutableData *wallData = nil;
    if (withWall) {
        NSArray<NSString *> *inputs = VTEnergyInputs(src.nameStrings);
        if (inputs.count > 0) {
            VTRFrame *f = [src query:dataNames(inputs) start:start end:end step:step];
            if (f) {
                wallData = [NSMutableData dataWithLength:(nb + 1) * sizeof(double)];
                double *wall = wallData.mutableBytes;
                for (size_t i = 0; i < nb; i++) wall[i] = NAN;
                VTEnergyParams p = src.params;
                for (size_t i = 0; i < nb && i < f.nb; i++) {
                    double w;
                    VTPowerMethod m;
                    if (VTEnergyWall(VTFrameLookup(f, i), src.nameStrings, p, &w, &m)) wall[i] = w;
                }
            }
        }
    }
    double *wall = wallData.mutableBytes;
    VTOutC("time,unix");
    for (NSData *n in names) {
        VTOutC(",");
        VTOutData(n);
    }
    if (wall) VTOutC(",wall_w");
    VTOutC("\n");
    char b[512], t[400];
    for (size_t i = 0; i < nb; i++) {
        BOOL any = NO;
        for (size_t c = 0; c < nn; c++) any = any || !isnan(COL(c, i));
        if (!any) continue;
        int64_t ts = start + (int64_t)i * step;
        time_t tt = (time_t)ts;
        struct tm tm;
        localtime_r(&tt, &tm);
        VTOutC(CF(b, "%04d-%02d-%02dT%02d:%02d:%02d,%lld", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec,
                  (long long)ts));
        for (size_t c = 0; c < nn; c++) {
            VTOutC(",");
            if (!isnan(COL(c, i))) VTOutC(vt_zfmt(t, sizeof t, COL(c, i), -1));
        }
        if (wall) {
            VTOutC(",");
            if (!isnan(wall[i])) VTOutC(vt_zfmt(t, sizeof t, wall[i], 1));
        }
        VTOutC("\n");
    }
#undef COL
    VTOutFlush();
    return 0;
}

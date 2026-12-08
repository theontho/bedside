// Core: integer helpers, varints, Simple-8b, column codec (incl. fuzzing of
// the decoder), chunk files, rollups, the WAL (replay of mutated CRC-valid
// records), queries, the protocol decoders, config, Zig float formatting.
#import "test.h"

#import "VTConfig.h"
#import "VTDb.h"
#import "VTDev.h"
#import "VTEnergy.h"
#import "VTJSON.h"
#import "VTJobs.h"
#import "VTProto.h"
#import "VTStore.h"

#include <errno.h>
#include <signal.h>
#include <stdlib.h>
#include <unistd.h>

static uint64_t seed = 0xC0FFEE;
static uint64_t rnd(void) {
    uint64_t z = (seed += 0x9E3779B97F4A7C15ULL);
    z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
    z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
    return z ^ (z >> 31);
}

static size_t roundTrip(const int64_t *slots, size_t n) {
    VTScratch *s = [VTScratch new];
    NSMutableData *out = [NSMutableData data];
    CHECK(VTEncodeColumn(s, out, slots, n));
    NSMutableData *back = [NSMutableData dataWithLength:(n + 1) * 8], *u = [NSMutableData dataWithLength:(n + 1) * 8];
    VTCursor r = vt_cursor_data(out);
    CHECK(VTDecodeColumn(&r, back.mutableBytes, n, u.mutableBytes));
    CHECK_EQ(r.pos, out.length);
    CHECK(memcmp(back.bytes, slots, n * sizeof *slots) == 0);
    return out.length;
}

TEST(zigzag_varint) {
    int64_t cases[] = {0, 1, -1, 2, -2, INT64_MAX, INT64_MIN + 1, INT64_MIN};
    for (size_t i = 0; i < VT_ARRAY_LEN(cases); i++) CHECK_EQ(vt_unzigzag(vt_zigzag(cases[i])), cases[i]);
    CHECK_EQ(vt_zigzag(-1), 1);
    NSMutableData *b = [NSMutableData data];
    uint64_t vs[] = {0, 1, 127, 128, 300, 1ULL << 35, UINT64_MAX};
    for (size_t i = 0; i < VT_ARRAY_LEN(vs); i++) [b vt_varint:vs[i]];
    VTCursor r = vt_cursor_data(b);
    for (size_t i = 0; i < VT_ARRAY_LEN(vs); i++) {
        uint64_t v;
        CHECK(vt_varint(&r, &v));
        CHECK(v == vs[i]);
    }
    uint64_t v;
    CHECK(!vt_varint(&r, &v));
    // 11-byte and overlong varints are rejected
    uint8_t bad[11];
    memset(bad, 0xff, sizeof bad);
    VTCursor r2 = vt_cursor(bad, sizeof bad);
    CHECK(!vt_varint(&r2, &v));
}

TEST(int_helpers) {
    CHECK_EQ(vt_div_floor(-7, 2), -4);
    CHECK_EQ(vt_mod_floor(-7, 3), 2);
    CHECK_EQ(vt_sat_add(INT64_MAX, 5), INT64_MAX);
    CHECK_EQ(vt_sat_add(INT64_MIN, -5), INT64_MIN);
    CHECK_EQ(vt_f2i(NAN), 0);
    CHECK_EQ(vt_f2i(1e300), INT64_MAX);
    CHECK_EQ(vt_f2i(-1e300), INT64_MIN);
    CHECK_EQ(vt_f2i(2.5), 3);
    CHECK_EQ(vt_clamp32(1LL << 40), INT32_MAX);
    CHECK_EQ(vt_clamp32(INT64_MIN), INT32_MIN + 1);
    CHECK_EQ(vt_crc32("123456789", 9), 0xCBF43926u);
}

TEST(simple8b_round_trip) {
    uint64_t vals[1000], out[1000];
    for (int i = 0; i < 1000; i++) vals[i] = i % 97 < 50 ? 0 : rnd() >> (4 + rnd() % 60);
    NSMutableData *b = [NSMutableData data];
    size_t n = VTSimple8bEncode(b, vals, 1000);
    VTCursor r = vt_cursor_data(b);
    CHECK(VTSimple8bDecode(&r, n, out, 1000));
    CHECK(memcmp(vals, out, sizeof vals) == 0);
}

TEST(column_modes) {
    static int64_t c[3600];
    for (int i = 0; i < 3600; i++) c[i] = 42;
    CHECK(roundTrip(c, 3600) < 10);
    for (int i = 0; i < 3600; i++) c[i] = VT_MISSING;
    CHECK(roundTrip(c, 3600) < 6);
    for (int i = 0; i < 3600; i++) c[i] = (int64_t)i * 7 + 1000;
    CHECK(roundTrip(c, 3600) < 150);
    for (int i = 0; i < 3600; i++) c[i] = i % 600 < 30 ? VT_MISSING : i % 17;
    roundTrip(c, 3600);
    int64_t a[] = {5}, b[] = {5, -9}, d[] = {VT_MISSING, 3}, e[] = {INT32_MAX, INT32_MIN, 0, INT32_MAX};
    roundTrip(a, 1);
    roundTrip(b, 2);
    roundTrip(d, 2);
    roundTrip(e, 4);
}

TEST(column_random_and_decoder_fuzz) {
    static int64_t buf[4000], back[4000];
    static uint64_t u[4000];
    for (int it = 0; it < 300; it++) {
        size_t n = 1 + rnd() % 4000;
        int shape = (int)(rnd() % 4);
        int64_t v = (int64_t)(rnd() % 100000) - 50000;
        for (size_t i = 0; i < n; i++) {
            if (rnd() % 10 == 0) {
                buf[i] = VT_MISSING;
                continue;
            }
            if (shape == 0) v = (int64_t)(int32_t)rnd();
            else if (shape == 1) v += (int64_t)(rnd() % 21) - 10;
            else if (shape == 2) v += 3;
            buf[i] = v;
        }
        roundTrip(buf, n);
        // mutate the encoded bytes: the decoder must reject or decode, never crash
        VTScratch *s = [VTScratch new];
        NSMutableData *out = [NSMutableData data];
        VTEncodeColumn(s, out, buf, n);
        for (int m = 0; m < 20; m++) {
            NSMutableData *mut = [out mutableCopy];
            VTFuzzSeed(rnd());
            VTFuzzMutate(mut, 0);
            VTCursor r = vt_cursor_data(mut);
            (void)VTDecodeColumn(&r, back, n, u);
        }
    }
}

static NSData *makeChunk(int kind, int64_t start, uint32_t interval, uint32_t slots) {
    VTChunkWriter *w = [[VTChunkWriter alloc] initWithKind:kind start:start interval:interval slots:slots scratch:[VTScratch new]];
    NSMutableData *cd = [NSMutableData dataWithLength:4 * slots * 8];
    int64_t *c = cd.mutableBytes;
    for (uint32_t i = 0; i < 4 * slots; i++) c[i] = i % 7 == 0 ? VT_MISSING : (int64_t)(i % slots) * 3;
    const int64_t *cols[4] = {c, c + slots, c + 2 * slots, c + 3 * slots};
    [w addName:"cpu" length:3 scale:10 columns:cols slots:slots];
    [w addName:"mem.used" length:8 scale:1 columns:cols slots:slots];
    return [w finish];
}

TEST(chunk_round_trip_and_corruption) {
    NSData *d = makeChunk(VTKindRaw, 1796594400, 2, 1800);
    VTChunkReader *cr = [VTChunkReader readerWithData:d];
    CHECK(cr != nil);
    CHECK_EQ(cr.nseries, 2);
    VTEntry e;
    int n = 0;
    NSMutableData *o = [NSMutableData dataWithLength:1800 * 8], *u = [NSMutableData dataWithLength:1800 * 8];
    while ([cr next:&e] == 1) {
        int64_t *outs[1] = {o.mutableBytes};
        CHECK(VTDecodeEntry(&e, outs, 1800, u.mutableBytes));
        n++;
    }
    CHECK_EQ(n, 2);
    // a flipped byte fails the CRC
    NSMutableData *bad = [d mutableCopy];
    ((uint8_t *)bad.mutableBytes)[40] ^= 1;
    CHECK([VTChunkReader readerWithData:bad] == nil);
    CHECK([VTChunkReader readerWithData:[NSData data]] == nil);
    // CRC-valid mutations never crash the reader
    for (int it = 0; it < 2000; it++) {
        NSMutableData *m = [d mutableCopy];
        m.length -= 4;
        VTFuzzSeed(rnd());
        VTFuzzMutate(m, it % 4 ? 4 : 0);
        [m vt_u32:vt_crc32(m.bytes, m.length)];
        VTChunkReader *r = [VTChunkReader readerWithData:m];
        if (!r) continue;
        size_t slots = r.slots;
        NSMutableData *cols = [NSMutableData dataWithLength:slots * 4 * 8], *uu = [NSMutableData dataWithLength:slots * 8];
        while ([r next:&e] == 1) {
            int64_t *c = cols.mutableBytes;
            int64_t *outs[4] = {c, c + slots, c + 2 * slots, c + 3 * slots};
            (void)VTDecodeEntry(&e, outs, slots, uu.mutableBytes);
        }
    }
}

TEST(chunk_names) {
    int64_t s;
    CHECK(VTParseChunkName(@"1796594400.vch", &s) && s == 1796594400);
    CHECK(VTParseChunkName(@"-5.vch", &s) && s == -5);
    CHECK(!VTParseChunkName(@"99999999999999999999.vch", &s));
    CHECK(!VTParseChunkName(@".vch", &s));
    CHECK(!VTParseChunkName(@"12.vch.bad", &s));
}

TEST(rollup_and_query) {
    NSString *root = VTTestTmpdir("rollup");
    VTTiers t = VTTiersDefault();
    t.raw.interval = 2;
    int64_t start = 1796594400;
    NSMutableData *vd = [NSMutableData dataWithLength:1800 * 8];
    int64_t *v = vd.mutableBytes;
    for (int i = 0; i < 1800; i++) v[i] = i < 30 ? VT_MISSING : 100 + i % 10;
    VTRawSeries rs = {(const uint8_t *)"cpu", 3, 10, v};
    VTScratch *s = [VTScratch new];
    CHECK_EQ(VTRollupInto(s, root, t.m1, start, 2, &rs, 1, 1800, nil), 0);
    CHECK_EQ(VTRollupInto(s, root, t.m15, start, 2, &rs, 1, 1800, nil), 0);
    VTResult *res = [[VTResult alloc] initWithNames:@[ VTBytes(@"cpu"), VTBytes(@"nope") ] start:start end:start + 3600 step:900 tier:@"15m"];
    VTQueryFiles(root, t.m15, res);
    CHECK_EQ(res.nb, 4);
    VTSeriesResult *c = res.series[0];
    CHECK_EQ(c.scale, 10);
    CHECK_EQ(c.aggs[0].n, 420);
    CHECK_EQ(c.aggs[1].n, 450);
    CHECK_EQ(c.aggs[0].min, 100);
    CHECK_EQ(c.aggs[0].max, 109);
    CHECK_EQ(res.series[1].scale, 0);
    CHECK_EQ(res.series[1].aggs[0].n, 0);
    // a rescale of a later window into the same chunk
    VTRawSeries rs2 = {(const uint8_t *)"cpu", 3, 1, v};
    CHECK_EQ(VTRollupInto(s, root, t.m15, start + 3600, 2, &rs2, 1, 1800, nil), 0);
    VTTestRmtree(root);
}

TEST(batch_changes_nothing_until_flush) {
    NSString *root = VTTestTmpdir("batch"), *ref = VTTestTmpdir("batchref");
    VTTiers t = VTTiersDefault();
    int64_t day = 1796515200;
    NSMutableData *vd = [NSMutableData dataWithLength:3600 * 8];
    int64_t *v = vd.mutableBytes;
    for (int i = 0; i < 3600; i++) v[i] = i;
    VTRawSeries rs = {(const uint8_t *)"x", 1, 1, v};
    VTScratch *s = [VTScratch new];
    for (int64_t k = 0; k < 2; k++) {
        CHECK_EQ(VTRollupInto(s, ref, t.m1, day + k * 3600, 1, &rs, 1, 3600, nil), 0);
        CHECK_EQ(VTRollupInto(s, ref, t.m15, day + k * 3600, 1, &rs, 1, 3600, nil), 0);
    }
    NSString *fin = [root stringByAppendingFormat:@"/1m/%lld.vch", (long long)day];
    NSString *tmp = [root stringByAppendingFormat:@"/1m/.tmp-%lld.vch", (long long)day];
    // dropped without a flush: no chunk, no temp file left
    VTBatch *b = [[VTBatch alloc] initWithRoot:root];
    CHECK_EQ(VTRollupInto(s, root, t.m1, day, 1, &rs, 1, 3600, b), 0);
    CHECK(!VTPathExists(fin));
    CHECK(VTPathExists(tmp));
    [b discard];
    CHECK(!VTPathExists(tmp));
    b = [[VTBatch alloc] initWithRoot:root];
    for (int64_t k = 0; k < 2; k++) {
        CHECK_EQ(VTRollupInto(s, root, t.m1, day + k * 3600, 1, &rs, 1, 3600, b), 0);
        CHECK_EQ(VTRollupInto(s, root, t.m15, day + k * 3600, 1, &rs, 1, 3600, b), 0);
    }
    CHECK_EQ(b.pendingCount, 2); // one file per tier, rewritten
    CHECK(!VTPathExists(fin));
    CHECK_EQ([b flush], 0);
    CHECK_EQ(b.pendingCount, 0);
    VTTier tiers[2] = {t.m1, t.m15};
    for (int k = 0; k < 2; k++) {
        int64_t cs = VTTierChunkStart(tiers[k], day);
        NSData *got = VTReadChunk(VTTierDir(root, tiers[k].name), cs);
        NSData *want = VTReadChunk(VTTierDir(ref, tiers[k].name), cs);
        CHECK(got && want && [got isEqualToData:want]);
    }
    VTTestRmtree(root);
    VTTestRmtree(ref);
}

TEST(db_wal_recover) {
    NSString *root = VTTestTmpdir("wal");
    VTTiers t = VTTiersDefault();
    int64_t hour = 1796594400;
    @autoreleasepool {
        VTRegistry *reg = [VTRegistry new];
        [reg add:@"cpu" scale:10];
        [reg add:@"mem.used" scale:1];
        VTDb *db = [[VTDb alloc] initWithRoot:root tiers:t registry:reg];
        db.quiet = YES;
        CHECK_EQ([db recover:hour + 10], 0);
        for (int i = 0; i < 100; i++) {
            int64_t vals[2] = {i * 3, i % 5 == 0 ? VT_MISSING : 1000 - i};
            CHECK_EQ([db append:hour + 10 + i values:vals count:2], 0);
        }
        [db sync];
        [db close];
    }
    @autoreleasepool {
        VTRegistry *reg = [VTRegistry new];
        VTDb *db = [[VTDb alloc] initWithRoot:root tiers:t registry:reg];
        db.quiet = YES;
        CHECK_EQ([db recover:hour + 200], 0);
        CHECK_EQ(reg.count, 2);
        CHECK_EQ([db valueOf:0 at:hour + 10 + 50], 150);
        CHECK_EQ([db valueOf:1 at:hour + 10 + 5], VT_MISSING);
        CHECK_EQ([db valueOf:1 at:hour + 10 + 6], 994);
        VTResult *r = [db query:@[ VTBytes(@"cpu") ] start:hour end:hour + 3600 step:60];
        CHECK_EQ(r.series[0].aggs[0].n, 50);
        CHECK_EQ(r.series[0].scale, 10);
        // recovering after the hour seals the chunk and rolls it up
        CHECK_EQ([db recover:hour + 7200], 0);
        CHECK(VTPathExists(VTChunkPath(VTTierDir(root, "raw"), hour)));
        CHECK(VTPathExists(VTChunkPath(VTTierDir(root, "1m"), VTTierChunkStart(t.m1, hour))));
        [db close];
    }
    VTTestRmtree(root);
}

TEST(wal_fuzz) {
    // the dev command exercises replay of CRC-valid mutated WALs
    CHECK_EQ(VTDevFuzzWal(200, 11), 0);
}

TEST(zig_float_format) {
    struct {
        double v;
        int prec;
        const char *want;
    } cases[] = {
        {0, -1, "0"},       {1.5, -1, "1.5"},     {0.1, -1, "0.1"},    {100, -1, "100"},    {1e21, -1, "1000000000000000000000"},
        {2.345, 2, "2.35"}, {2.5, 0, "3"},        {0.05, 1, "0.1"},    {123.456, 1, "123.5"}, {-0.5, 0, "-1"},
        {9.96, 1, "10.0"},  {0.001, 3, "0.001"},  {12, 3, "12.000"},   {NAN, -1, "nan"},    {-INFINITY, 1, "-inf"},
    };
    for (size_t i = 0; i < VT_ARRAY_LEN(cases); i++) CHECK_STR(VTZig(cases[i].v, cases[i].prec), @(cases[i].want));
    CHECK_STR(VTHumanBytes(512), @"512 B");
    CHECK_STR(VTHumanBytes(1536), @"1.5 KiB");
}

TEST(durations_and_times) {
    CHECK_EQ(VTParseDuration(@"30s"), 30);
    CHECK_EQ(VTParseDuration(@"2w"), 14 * 86400);
    CHECK_EQ(VTParseDuration(@"3mo"), 90 * 86400);
    CHECK_EQ(VTParseDuration(@"x"), -1);
    CHECK_EQ(VTParseDuration(@"9999999999999999999y"), -1);
    int64_t t;
    CHECK(VTParseTime(@"1h", 10000, &t) && t == 6400);
    CHECK(VTParseTime(@"1796594400", 0, &t) && t == 1796594400);
    CHECK(!VTParseTime(@"2026-1x-01", 0, &t));
}

TEST(config_parse) {
    VTConfig *c = [VTConfig new];
    CHECK([c applyText:@"interval = 3 # comment\nstyle = \"classic\"\n[retention]\nraw = 7\n1m = 2w\n[api]\nlisten = [\"1.2.3.4:7777\", '5.6.7.8:1']\n[hosts]\nnas = \"100.1.1.1:7777\"\n[plug]\ntype = \"shelly\"\nchannel = 1e12\n"]);
    CHECK_EQ(c.interval, 3);
    CHECK_STR(c.style, @"classic");
    CHECK_EQ(c.tiers.raw.retention, 7 * 86400);
    CHECK_EQ(c.tiers.m1.retention, 14 * 86400);
    CHECK_EQ(c.listen.count, 2);
    CHECK_STR(c.listen[1], @"5.6.7.8:1");
    CHECK_STR([c addressOfHost:@"nas"], @"100.1.1.1:7777");
    CHECK_EQ(c.plug.channel, UINT32_MAX);
    // Zig main: out-of-range numbers saturate instead of panicking
    VTConfig *x = [VTConfig new];
    CHECK([x applyText:@"interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n[plug]\nchannel = -3\ninterval = inf\n"]);
    CHECK_EQ(x.interval, 3600);
    CHECK_EQ(x.fsyncSeconds, 1);
    CHECK_EQ(x.plug.channel, 0);
    CHECK_EQ(x.plug.interval, UINT32_MAX);
    CHECK_EQ(x.tiers.m1.retention, 0);
    CHECK(![[VTConfig new] applyText:@"[retention]\nraw = 999999999999999999"]);
    CHECK([x applyText:@"interval = 2.5\nfsync_seconds = 1e10"]);
    CHECK_EQ(x.interval, 2);
    CHECK_EQ(x.fsyncSeconds, UINT32_MAX);
    CHECK(![[VTConfig new] applyText:@"no equals sign"]);
    CHECK(![[VTConfig new] applyText:@"interval = abc"]);
    CHECK(![[VTConfig new] applyText:@"[retention]\nraw = forever"]);
}

TEST(result_frames) {
    VTResult *res = [[VTResult alloc] initWithNames:@[ VTBytes(@"cpu") ] start:100 end:200 step:10 tier:@"raw"];
    int32_t v[20];
    for (int i = 0; i < 20; i++) v[i] = i == 3 ? VT_NONE32 : i;
    [res addRaw32:0 start:100 interval:5 values:v count:20 scale:10];
    NSMutableData *b = [NSMutableData data];
    VTEncodeResult(b, res);
    VTRFrame *f = [VTRFrame decode:(const uint8_t *)b.bytes + 5 length:b.length - 5];
    CHECK(f != nil);
    CHECK_EQ(f.nb, 10);
    CHECK_STR(f.tier, @"raw");
    VTRSeries *s = [f find:@"cpu"];
    CHECK(s != nil);
    CHECK_EQ(s.b[0].n, 2);
    CHECK_EQ(s.b[1].n, 1);
    CHECK_EQ(s.b[1].avg, 2);
    // every truncation of the frame is rejected, never read past
    for (size_t cut = 0; cut + 5 < b.length; cut++) CHECK([VTRFrame decode:(const uint8_t *)b.bytes + 5 length:cut] == nil);
    // a huge bucket count with a short body is rejected
    uint8_t hostile[64] = {0};
    vt_put_le32(hostile + 12, 0xFFFFFFFF);
    hostile[18] = 1;
    CHECK([VTRFrame decode:hostile length:sizeof hostile] == nil);
}

TEST(json_and_energy) {
    NSMutableData *b = [NSMutableData data];
    VTJSONEscape(b, "a\"\\\n\x01z", 6);
    const char *want = "\"a\\\"\\\\\\n\\u0001z\"";
    CHECK([b isEqualToData:[NSData dataWithBytes:want length:strlen(want)]]);
    id v = VTJSONParse(VTBytes(@"{\"a\":[1,true,null,\"x\"]}"));
    CHECK([v isKindOfClass:[NSDictionary class]]);
    CHECK(VTJSONNum(v[@"a"][0]) == 1);
    CHECK(VTJSONNum(v[@"a"][1]) == 0);
    CHECK_STR(VTJSONStr(v[@"a"][3]), @"x");
    CHECK(VTJSONParse(VTBytes(@"{\"a\":")) == nil);
    NSDictionary *vals = @{@"p.pkg" : @50, @"g0.pw" : @100};
    double w;
    VTPowerMethod m;
    VTLookup look = ^BOOL(NSString *name, double *out) {
        NSNumber *n = vals[name];
        if (!n) return NO;
        *out = n.doubleValue;
        return YES;
    };
    CHECK(VTEnergyWall(look, @[ @"p.pkg", @"g0.pw", @"cpu" ], (VTEnergyParams){30, 0.9}, &w, &m));
    CHECK(m == VTPowerEstimate && w > 199.9 && w < 200.1);
    CHECK_EQ(VTEnergyInputs(@[ @"cpu", @"g0.pw", @"p.sys", @"a1.pw" ]).count, 3);
}

TEST(job_files) {
    CHECK_STR(VTMonthName(1796594400), @"2026-12");
    CHECK_STR(VTMonthName(-5), @"1970-01");
    CHECK_STR(VTMonthName(INT64_MIN), @"1970-01");
    CHECK_STR(VTMonthName(INT64_MAX), @"9999-12");
    CHECK_EQ(VTMonthStart(2026, 12), 1796083200);
    NSData *s = VTJobsLeasesSlice(VTBytes(@"{\"x\":1,\"leases\" : [{\"id\":\"L1\",\"n\":\"]\"}],\"y\":[]}"));
    CHECK([s isEqualToData:VTBytes(@"[{\"id\":\"L1\",\"n\":\"]\"}]")]);
    CHECK(VTJobsLeasesSlice(VTBytes(@"{\"leases\": [")) == nil);
    NSString *dir = VTTestTmpdir("jobs");
    int32_t block[VT_JOBS_NSERIES][VT_JOBS_BLOCK_SLOTS];
    for (int i = 0; i < VT_JOBS_NSERIES; i++)
        for (int k = 0; k < VT_JOBS_BLOCK_SLOTS; k++) block[i][k] = k % 3 ? k : INT32_MIN;
    NSMutableData *p = [NSMutableData data];
    VTJobsEncodeBlock(p, [VTScratch new], @"L7", @"unit.scope", 1796594400, block);
    NSMutableData *f = [NSMutableData data];
    [f vt_u32:(uint32_t)p.length];
    [f vt_u32:vt_crc32(p.bytes, p.length)];
    [f appendData:p];
    [f vt_u32:99]; // torn tail
    VTWriteAtomic(dir, @"1796515200.vjs", f);
    VTResult *r = VTJobsReadSeries(dir, VTBytes(@"L7"), 0);
    CHECK_STR(r.tier, @"job");
    CHECK_EQ(r.series.count, VT_JOBS_NSERIES);
    int64_t n = 0;
    for (size_t i = 0; i < r.nb; i++) n += r.series[0].aggs[i].n;
    CHECK_EQ(n, 100);
    VTTestRmtree(dir);
}

// Regression: CLI commands (status, summary, jobs) were killed by SIGPIPE
// when the daemon closed first; only the TUI and the daemon ignored it.
TEST(sigpipe_ignored_process_wide) {
    signal(SIGPIPE, SIG_DFL);
    VTIgnoreSigpipe();
    struct sigaction cur;
    sigaction(SIGPIPE, NULL, &cur);
    CHECK(cur.sa_handler == SIG_IGN);
    int fds[2];
    CHECK(pipe(fds) == 0);
    close(fds[0]);
    CHECK_EQ(vt_write_all(fds[1], "x", 1), -EPIPE);
    close(fds[1]);
}

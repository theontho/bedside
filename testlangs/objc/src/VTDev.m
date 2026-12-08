// Development commands: recode, rebuild-rollups, fuzz-chunks, fuzz-wal,
// bench-sample. Not in the usage text.
#import "VTDev.h"
#import "VTCollect.h"
#import "VTDb.h"
#import "VTStore.h"

#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <unistd.h>

// decode IN and re-encode it to OUT; report whether the bytes are identical
int VTDevRecode(NSString *inPath, NSString *outPath) {
    NSData *data = VTReadFile(inPath, (size_t)256 << 20, NULL);
    if (!data) {
        VTErr(@"vitals: cannot read %@\n", inPath);
        return 1;
    }
    VTChunkReader *cr = [VTChunkReader readerWithData:data];
    if (!cr) {
        VTErr(@"vitals: %@: Corrupt\n", inPath);
        return 1;
    }
    VTChunkWriter *w = [[VTChunkWriter alloc] initWithKind:cr.kind start:cr.start interval:cr.interval slots:cr.slots scratch:[VTScratch new]];
    size_t slots = cr.slots;
    NSMutableData *colData = [NSMutableData dataWithLength:slots * 4 * sizeof(int64_t)];
    NSMutableData *uData = [NSMutableData dataWithLength:slots * sizeof(uint64_t)];
    int64_t *cols = colData.mutableBytes;
    VTEntry e;
    int r;
    while ((r = [cr next:&e]) == 1) {
        int64_t *outs[4] = {cols, cols + slots, cols + 2 * slots, cols + 3 * slots};
        if (!VTDecodeEntry(&e, outs, slots, uData.mutableBytes) ||
            ![w addName:e.name length:e.nameLen scale:e.scale columns:(const int64_t *const *)outs slots:slots]) {
            r = -1;
            break;
        }
    }
    if (r < 0) {
        VTErr(@"vitals: %@: Corrupt\n", inPath);
        return 1;
    }
    NSData *outData = [w finish];
    NSString *dir = outPath.stringByDeletingLastPathComponent;
    VTWriteAtomic(dir.length ? dir : @".", outPath.lastPathComponent, outData);
    BOOL same = [outData isEqualToData:data];
    VTOut([NSString stringWithFormat:@"%@: %lu -> %lu bytes, %s\n", inPath, (unsigned long)data.length, (unsigned long)outData.length,
                                     same ? "identical" : "DIFFERENT"]);
    VTOutFlush();
    return same ? 0 : 3;
}

// Re-derive the 1m and 15m tiers of SRC from its raw chunks into DST.
int VTDevRebuildRollups(VTConfig *cfg, NSString *src, NSString *dst) {
    NSString *rdir = VTTierDir(src, "raw");
    VTScratch *s = [VTScratch new];
    size_t done = 0;
    for (NSNumber *st in VTListChunks(rdir)) {
        @autoreleasepool {
            NSData *data = VTReadChunk(rdir, st.longLongValue);
            VTChunkReader *cr = data ? [VTChunkReader readerWithData:data] : nil;
            if (!cr || cr.kind != VTKindRaw) continue;
            NSMutableData *rawData = [NSMutableData data];
            NSMutableArray<NSMutableData *> *keep = [NSMutableArray array];
            NSMutableData *uData = [NSMutableData dataWithLength:(size_t)cr.slots * sizeof(uint64_t)];
            VTEntry e;
            while ([cr next:&e] == 1) {
                NSMutableData *vd = [NSMutableData dataWithLength:(size_t)cr.slots * sizeof(int64_t)];
                int64_t *outs[1] = {vd.mutableBytes};
                if (!VTDecodeEntry(&e, outs, cr.slots, uData.mutableBytes)) continue;
                [keep addObject:vd];
                VTRawSeries rs = {e.name, e.nameLen, e.scale, vd.mutableBytes};
                [rawData appendBytes:&rs length:sizeof rs];
            }
            size_t nraw = rawData.length / sizeof(VTRawSeries);
            VTTiers tiers = cfg.tiers;
            VTRollupInto(s, dst, tiers.m1, cr.start, cr.interval, rawData.bytes, nraw, cr.slots, nil);
            VTRollupInto(s, dst, tiers.m15, cr.start, cr.interval, rawData.bytes, nraw, cr.slots, nil);
            done++;
        }
    }
    VTOut([NSString stringWithFormat:@"rolled up %zu raw chunks into %@\n", done, dst]);
    VTOutFlush();
    return 0;
}

// ------------------------------------------------------------ fuzzing

static uint64_t rngState;
static uint64_t rnd(void) {
    uint64_t z = (rngState += 0x9E3779B97F4A7C15ULL);
    z = (z ^ (z >> 30)) * 0xBF58476D1CE4E5B9ULL;
    z = (z ^ (z >> 27)) * 0x94D049BB133111EBULL;
    return z ^ (z >> 31);
}
static size_t rndBelow(size_t n) { return n ? (size_t)(rnd() % n) : 0; }

// 1..8 random edits: bit flips, random/boundary bytes, insertions,
// deletions and runs of bytes >= 0x80 (long varints, huge counts).
void VTFuzzMutate(NSMutableData *b, size_t keepPrefix) {
    int edits = 1 + (int)rndBelow(8);
    for (int k = 0; k < edits; k++) {
        size_t len = b.length;
        if (len <= keepPrefix + 1) break;
        uint8_t *p = b.mutableBytes;
        size_t pos = keepPrefix + rndBelow(len - keepPrefix);
        switch (rndBelow(6)) {
        case 0: p[pos] ^= (uint8_t)(1u << rndBelow(8)); break;
        case 1: p[pos] = (uint8_t)rnd(); break;
        case 2: {
            static const uint8_t edge[] = {0, 1, 0x7f, 0x80, 0xff, 0xfe};
            p[pos] = edge[rndBelow(sizeof edge)];
            break;
        }
        case 3: {
            size_t n = 1 + rndBelow(8);
            uint8_t ins[8];
            for (size_t i = 0; i < n; i++) ins[i] = (uint8_t)rnd();
            [b replaceBytesInRange:NSMakeRange(pos, 0) withBytes:ins length:n];
            break;
        }
        case 4: {
            size_t n = 1 + rndBelow(8);
            if (pos + n > len) n = len - pos;
            [b replaceBytesInRange:NSMakeRange(pos, n) withBytes:NULL length:0];
            break;
        }
        default: {
            size_t n = 1 + rndBelow(10);
            for (size_t i = 0; i < n && pos + i < len; i++) p[pos + i] = (uint8_t)(0x80 | rnd());
        }
        }
    }
}

void VTFuzzSeed(uint64_t seed) { rngState = seed; }
uint64_t VTFuzzRandom(void) { return rnd(); }

int VTDevFuzzChunks(NSString *from, NSString *outDir, uint64_t iters, uint64_t seed) {
    if (!from) {
        VTErr(@"usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n");
        return 2;
    }
    rngState = seed;
    NSMutableArray<NSData *> *seeds = [NSMutableArray array];
    NSMutableArray<NSString *> *seedTiers = [NSMutableArray array];
    static const char *tiers[3] = {"raw", "1m", "15m"};
    for (int t = 0; t < 3; t++) {
        NSString *dir = VTTierDir(from, tiers[t]);
        NSArray<NSNumber *> *starts = VTListChunks(dir);
        for (NSUInteger i = starts.count > 4 ? starts.count - 4 : 0; i < starts.count && seeds.count < 64; i++) {
            NSData *d = VTReadChunk(dir, starts[i].longLongValue);
            if (!d) continue;
            [seeds addObject:d];
            [seedTiers addObject:@(tiers[t])];
        }
    }
    if (seeds.count == 0) {
        VTErr(@"vitals: no chunks under %@\n", from);
        return 1;
    }
    if (outDir)
        for (int t = 0; t < 3; t++) VTMkdirP(VTTierDir(outDir, tiers[t]));
    size_t decoded = 0, rejected = 0;
    NSMutableData *colData = [NSMutableData data], *uData = [NSMutableData data];
    for (uint64_t it = 0; it < iters; it++) {
        @autoreleasepool {
            size_t si = rndBelow(seeds.count);
            NSMutableData *b = [seeds[si] mutableCopy];
            if (b.length < 8) continue;
            b.length -= 4;
            VTFuzzMutate(b, rndBelow(4) == 0 ? 0 : 4);
            [b vt_u32:vt_crc32(b.bytes, b.length)];
            BOOL ok = NO;
            VTChunkReader *cr = [VTChunkReader readerWithData:b];
            if (cr) {
                ok = YES;
                VTEntry e;
                int r;
                while ((r = [cr next:&e]) == 1) {
                    size_t need = (size_t)cr.slots * e.ncols;
                    if (colData.length < need * sizeof(int64_t)) {
                        colData.length = need * sizeof(int64_t);
                        uData.length = need * sizeof(uint64_t);
                    }
                    int64_t *cols = colData.mutableBytes;
                    int64_t *outs[4];
                    for (int k = 0; k < e.ncols; k++) outs[k] = cols + (size_t)k * cr.slots;
                    if (!VTDecodeEntry(&e, outs, cr.slots, uData.mutableBytes)) {
                        ok = NO;
                        break;
                    }
                }
                if (r < 0) ok = NO;
            }
            if (ok) decoded++;
            else rejected++;
            if (outDir) {
                // unique names near the seed data's time, so range queries that
                // filter by file name still reach the (header-timed) slots
                NSString *dir = [outDir stringByAppendingPathComponent:seedTiers[si]];
                VTWriteAtomic(dir, [NSString stringWithFormat:@"%llu.vch", (unsigned long long)(1796000000ULL + it * 60ULL)], b);
            }
        }
    }
    VTOut([NSString stringWithFormat:@"%llu mutations: %zu decoded, %zu rejected, 0 crashes\n", (unsigned long long)iters, decoded, rejected]);
    if (outDir) {
        // query every tier of the corpus in-process too
        VTTiers tt = VTTiersDefault();
        const VTTier all[3] = {tt.raw, tt.m1, tt.m15};
        NSArray<NSData *> *names = @[ VTBytes(@"cpu"), VTBytes(@"mem.used"), VTBytes(@"load1") ];
        for (int t = 0; t < 3; t++) {
            VTResult *res = [[VTResult alloc] initWithNames:names
                                                      start:1796000000
                                                        end:1796000000 + (int64_t)iters * 60 + 30 * 86400
                                                       step:600
                                                       tier:@(all[t].name)];
            VTQueryFiles(outDir, all[t], res);
        }
        VTOutC("queried the corpus: ok\n");
    }
    VTOutFlush();
    return 0;
}

static void walRec(NSMutableData *w, NSData *p) {
    [w vt_u32:(uint32_t)p.length];
    [w vt_u32:vt_crc32(p.bytes, p.length)];
    [w appendData:p];
}

static void removeTree(NSString *root) {
    // the fuzz data dir has two levels: tiers and files
    for (NSString *sub in VTListDir(root) ?: @[]) {
        NSString *p = [root stringByAppendingPathComponent:sub];
        for (NSString *f in VTListDir(p) ?: @[]) unlink([p stringByAppendingPathComponent:f].fileSystemRepresentation);
        if (rmdir(p.fileSystemRepresentation) != 0) unlink(p.fileSystemRepresentation);
    }
    rmdir(root.fileSystemRepresentation);
}

// WAL replay with CRC-valid mutated records (wild deltas, bad ids, huge counts).
int VTDevFuzzWal(uint64_t iters, uint64_t seed) {
    rngState = seed;
    NSString *root = [NSString stringWithFormat:@"%@/vitals-objc-fuzzwal-%d", VTEnv("TMPDIR", @"/tmp"), (int)getpid()];
    size_t recovered = 0;
    for (uint64_t it = 0; it < iters; it++) {
        @autoreleasepool {
            VTMkdirP(root);
            NSMutableData *w = [NSMutableData data], *p = [NSMutableData data];
            int64_t hour = 1796594400;
            [p vt_byte:'H'];
            [p vt_i64:hour];
            [p vt_u32:1];
            walRec(w, p);
            int nser = 1 + (int)rndBelow(6);
            for (int i = 0; i < nser; i++) {
                p.length = 0;
                [p vt_byte:'D'];
                [p vt_varint:(uint64_t)i];
                [p vt_varint:1 + rndBelow(100)];
                char nm[16];
                snprintf(nm, sizeof nm, "s%d", i);
                [p vt_str:nm length:strlen(nm)];
                walRec(w, p);
            }
            int nsamp = 1 + (int)rndBelow(20);
            for (int k = 0; k < nsamp; k++) {
                p.length = 0;
                [p vt_byte:'S'];
                [p vt_varint:rndBelow(4000)];
                [p vt_varint:(uint64_t)nser];
                for (int i = 0; i < nser; i++) {
                    switch (rndBelow(4)) {
                    case 0: [p vt_varint:0]; break;
                    case 1: [p vt_varint:1 + rndBelow(100)]; break;
                    default: [p vt_varint:rnd()]; // wild deltas
                    }
                }
                // sometimes mutate the payload itself (the CRC is recomputed)
                if (rndBelow(3) == 0) VTFuzzMutate(p, 1);
                walRec(w, p);
            }
            if (rndBelow(4) == 0) {
                // a torn tail
                [w vt_u32:50];
                [w vt_byte:1];
            }
            VTWriteAtomic(root, @"wal", w);
            VTRegistry *reg = [VTRegistry new];
            VTDb *db = [[VTDb alloc] initWithRoot:root tiers:VTTiersDefault() registry:reg];
            db.quiet = YES;
            if ([db recover:hour + 4 * 3600] == 0) recovered++;
            [db close];
            removeTree(root);
        }
    }
    VTOut([NSString stringWithFormat:@"%llu WAL replays: %zu recovered, 0 crashes\n", (unsigned long long)iters, recovered]);
    VTOutFlush();
    return 0;
}

int VTDevBenchSample(size_t n, unsigned pauseMs) {
    VTRegistry *reg = [VTRegistry new];
    id<VTCollector> col = VTCollectorCreate(reg);
    VTSample *s = [VTSample new];
    [s resetCount:reg.count time:VTNowS()];
    [col sample:s];
    BOOL prof = [col respondsToSelector:@selector(profile:samples:)];
    if (prof) [col profile:YES samples:0];
    uint64_t t0 = VTMonoNs();
    struct rusage r0, r1;
    getrusage(RUSAGE_SELF, &r0);
    for (size_t i = 0; i < n; i++) {
        @autoreleasepool {
            VTSleepMs(pauseMs);
            [s resetCount:reg.count time:VTNowS()];
            [col sample:s];
        }
    }
    uint64_t el = VTMonoNs() - t0 - (uint64_t)n * pauseMs * 1000000ULL;
    getrusage(RUSAGE_SELF, &r1);
    long long cpuUs = (long long)(r1.ru_utime.tv_sec - r0.ru_utime.tv_sec + r1.ru_stime.tv_sec - r0.ru_stime.tv_sec) * 1000000 +
                      (r1.ru_utime.tv_usec - r0.ru_utime.tv_usec) + (r1.ru_stime.tv_usec - r0.ru_stime.tv_usec);
    VTOut([NSString stringWithFormat:@"%lu series, %zu samples, avg %llu us/sample wall, %lld us/sample CPU\n", (unsigned long)reg.count, n,
                                     (unsigned long long)(n ? el / n / 1000 : 0), n ? cpuUs / (long long)n : 0]);
    if (prof) [col profile:NO samples:n];
    for (NSUInteger i = 0; i < reg.count; i++) {
        int64_t v = [s get:(uint32_t)i];
        VTOutData(reg[i].name);
        if (v == VT_MISSING) VTOutC("=-  ");
        else VTOut([NSString stringWithFormat:@"=%lld/%u  ", (long long)v, reg[i].scale]);
    }
    VTOutC("\n");
    VTOutFlush();
    return 0;
}

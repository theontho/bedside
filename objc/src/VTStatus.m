// vitals status, fsck and chunk-stats.
#import "VTStatus.h"
#import "VTProto.h"

#include <stdio.h>
#include <stdlib.h>

#define CF(buf, ...) (snprintf(buf, sizeof buf, __VA_ARGS__), buf)

typedef struct {
    size_t files, fullFiles;
    uint64_t bytes, fullBytes;
    int64_t oldest, newest;
} tier_use_t;

static tier_use_t tierUse(NSString *root, VTTier t, int64_t now) {
    tier_use_t u = {0};
    NSString *dir = VTTierDir(root, t.name);
    NSArray<NSNumber *> *starts = VTListChunks(dir);
    u.files = starts.count;
    for (NSUInteger i = 0; i < starts.count; i++) {
        int64_t s = starts[i].longLongValue;
        int64_t size = VTFileSize(VTChunkPath(dir, s));
        if (size < 0) size = 0;
        u.bytes += (uint64_t)size;
        if (i == 0) u.oldest = s;
        u.newest = s;
        // only complete, fully covered chunks count toward the per-day rate
        if (vt_sat_add(s, t.chunkSecs) <= now && i > 0) {
            u.fullBytes += (uint64_t)size;
            u.fullFiles++;
        }
    }
    return u;
}

int VTCmdStatus(VTConfig *cfg) {
    int64_t now = VTNowS();
    VTConnection *c = [VTConnection connectTo:cfg.socket];
    char b[512];
    if (c) {
        NSData *info = nil;
        if ([c send:VTFrame('i', nil)]) info = [c await:'I' timeout:3000 serverError:NULL];
        VTOut([NSString stringWithFormat:@"daemon     running (%@)\n", cfg.socket]);
        const uint8_t *p = info.bytes;
        size_t len = info.length, pos = 0;
        while (pos < len) {
            size_t e = pos;
            while (e < len && p[e] != '\n') e++;
            if (e > pos) {
                VTOutC("  ");
                VTOutBytes(p + pos, e - pos);
                VTOutC("\n");
            }
            pos = e + 1;
        }
        [c close];
    } else {
        VTOut([NSString stringWithFormat:@"daemon     not running (no answer on %@)\n", cfg.socket]);
    }
    VTOut([NSString stringWithFormat:@"data       %@\n", cfg.dataDir]);
    int64_t w = VTFileSize([cfg.dataDir stringByAppendingString:@"/wal"]);
    if (w >= 0) VTOut([NSString stringWithFormat:@"wal        %@\n", VTHumanBytes((double)w)]);
    VTTiers tiers = cfg.tiers;
    const VTTier all[3] = {tiers.raw, tiers.m1, tiers.m15};
    double projected = 0;
    VTOutC(CF(b, "%-6s %6s %11s %12s %17s  %s\n", "tier", "files", "size", "per day", "oldest", "retention"));
    for (int i = 0; i < 3; i++) {
        VTTier t = all[i];
        tier_use_t u = tierUse(cfg.dataDir, t, now);
        double perDay = u.fullFiles > 0 ? (double)u.fullBytes / (double)u.fullFiles * 86400.0 / (double)t.chunkSecs : 0;
        projected += perDay * (double)vt_div_floor(t.retention, 86400);
        NSString *b1 = VTHumanBytes((double)u.bytes);
        NSString *b2 = u.fullFiles > 0 ? VTHumanBytes(perDay) : @"-";
        NSString *b3 = u.files > 0 ? VTFormatLocal(u.oldest) : @"-";
        VTOutC(CF(b, "%-6s %6zu %11s %12s %17s  %lldd\n", t.name, u.files, b1.UTF8String, b2.UTF8String, b3.UTF8String,
                  (long long)vt_div_floor(t.retention, 86400)));
    }
    VTOut([NSString stringWithFormat:@"full-retention projection: %@ (from complete chunks so far)\n", VTHumanBytes(projected)]);
    NSString *jdir = [cfg.dataDir stringByAppendingString:@"/jobs"];
    NSArray<NSString *> *names = VTListDir(jdir);
    if (names.count > 0) {
        uint64_t jbytes = 0;
        for (NSString *n in names) {
            int64_t s = VTFileSize([jdir stringByAppendingPathComponent:n]);
            if (s > 0) jbytes += (uint64_t)s;
        }
        VTOut([NSString stringWithFormat:@"jobs       %lu files, %@\n", (unsigned long)names.count, VTHumanBytes((double)jbytes)]);
    }
    VTOutFlush();
    return 0;
}

NSUInteger VTCmdFsck(VTConfig *cfg) {
    VTTiers tiers = cfg.tiers;
    const VTTier all[3] = {tiers.raw, tiers.m1, tiers.m15};
    NSUInteger bad = 0, total = 0;
    NSMutableData *colData = [NSMutableData data], *uData = [NSMutableData data];
    char b[512];
    for (int ti = 0; ti < 3; ti++) {
        VTTier t = all[ti];
        NSString *dir = VTTierDir(cfg.dataDir, t.name);
        NSArray<NSNumber *> *starts = VTListChunks(dir);
        size_t nseries = 0;
        for (NSNumber *sn in starts) {
            int64_t s = sn.longLongValue;
            total++;
            NSData *data = VTReadChunk(dir, s);
            if (!data) {
                VTOut([NSString stringWithFormat:@"%@/%lld.vch: unreadable\n", dir, (long long)s]);
                bad++;
                continue;
            }
            BOOL ok = NO;
            VTChunkReader *cr = [VTChunkReader readerWithData:data];
            if (cr) {
                if (cr.start != s || cr.interval != t.interval || cr.slots != VTTierSlots(t))
                    VTOut([NSString stringWithFormat:@"%@/%lld.vch: header does not match tier (interval %u, slots %u)\n", dir, (long long)s,
                                                     cr.interval, cr.slots]);
                VTEntry e;
                int r;
                ok = YES;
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
                    nseries++;
                }
                if (r < 0) ok = NO;
                if (ok) ok = cr.seen == cr.nseries;
            }
            if (!ok) {
                VTOut([NSString stringWithFormat:@"%@/%lld.vch: CORRUPT\n", dir, (long long)s]);
                bad++;
            }
        }
        VTOutC(CF(b, "%-4s %lu chunks, %zu series columns checked\n", t.name, (unsigned long)starts.count, nseries));
    }
    VTOutC(CF(b, "%lu of %lu chunk files OK\n", (unsigned long)(total - bad), (unsigned long)total));
    VTOutFlush();
    return bad;
}

int VTCmdChunkStats(NSString *path) {
    NSData *data = VTReadFile(path, (size_t)256 << 20, NULL);
    if (!data) {
        VTErr(@"vitals: cannot read %@\n", path);
        return 1;
    }
    VTChunkReader *cr = [VTChunkReader readerWithData:data];
    if (!cr) {
        VTErr(@"vitals: Corrupt\n");
        return 1;
    }
    NSMutableData *colData = [NSMutableData dataWithLength:(size_t)cr.slots * 4 * sizeof(int64_t)];
    NSMutableData *uData = [NSMutableData dataWithLength:(size_t)cr.slots * sizeof(uint64_t)];
    int64_t *col = colData.mutableBytes;
    size_t total = 0;
    VTEntry e;
    int r;
    char b[512], t[400];
    while ((r = [cr next:&e]) == 1) {
        int64_t *outs[4];
        for (int k = 0; k < e.ncols; k++) outs[k] = col + (size_t)k * cr.slots;
        if (!VTDecodeEntry(&e, outs, cr.slots, uData.mutableBytes)) {
            r = -1;
            break;
        }
        size_t present = 0, runs = 0;
        int64_t prev = VT_MISSING;
        for (size_t i = 0; i < cr.slots; i++) {
            if (outs[0][i] != VT_MISSING) present++;
            if (outs[0][i] != prev) runs++;
            prev = outs[0][i];
        }
        int mode = e.bodyLen > 0 ? e.body[0] : 0;
        VTOutBytes(e.name, e.nameLen);
        for (size_t k = e.nameLen; k < 20; k++) VTOutC(" ");
        VTOutC(CF(b, " %6zu B  %5zu present  %5zu changes  %s bits/value  mode %d\n", e.bodyLen, present, runs,
                  vt_zfmt(t, sizeof t, (double)(e.bodyLen * 8) / (double)(present ? present : 1), 2), mode));
        total += e.bodyLen;
    }
    VTOutC(CF(b, "total %zu B of %zu (header+names %zu)\n", total, (size_t)data.length, (size_t)data.length - total));
    VTOutFlush();
    return r < 0 ? 1 : 0;
}

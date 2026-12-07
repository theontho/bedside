// Filesystem series (VTFs.m, both platforms): labels, unique labels for
// same-named mounts (Zig 9a7fb82), ZFS pool sums, mount unescaping, fuzzed
// helpers and the collector on this machine.
#import "test.h"

#import "VTFs.h"

#include <string.h>

// Internal VTFs.m helpers (not in VTFs.h).
@interface VTFsMount : NSObject
@end
@interface VTFsPick : NSObject
@property(nonatomic, copy) NSString *label;
@property(nonatomic) NSData *key, *mount;
@property(nonatomic) uint64_t size, avail;
@end
NSString *VTFsSanitize(const char *s, size_t n);
NSString *VTFsLabelFor(NSData *mount, size_t parts);
NSData *VTFsUnescape(const char *s, size_t n);
NSArray<VTFsPick *> *VTFsPickAll(NSArray<VTFsMount *> *mnts);
VTFsMount *VTFsMountMake(NSString *key, NSString *mount, BOOL zfs, uint64_t size, uint64_t avail, uint64_t used);

static NSString *label(NSString *m, size_t parts) { return VTFsLabelFor(VTBytes(m), parts); }

TEST(fs_labels) {
    CHECK([label(@"/", 1) isEqualToString:@"root"]);
    CHECK([label(@"/mnt/models", 1) isEqualToString:@"models"]);
    CHECK([label(@"/Volumes/My Disk", 1) isEqualToString:@"My_Disk"]);
    CHECK([label(@"/mnt/a/data", 2) isEqualToString:@"a-data"]);
    CHECK([label(@"/mnt/a/data", 5) isEqualToString:@"mnt-a-data"]);
    CHECK([label(@"/mnt/a/data/", 2) isEqualToString:@"a-data"]);
    CHECK([label(@"/mnt/", 1) isEqualToString:@"mnt"]);
    CHECK([label(@"", 1) isEqualToString:@"fs"]);
    CHECK([label(@"//", 1) isEqualToString:@"fs"]);
    CHECK([label(@"data", 3) isEqualToString:@"data"]);
    CHECK([label(@"/médias", 1) isEqualToString:@"m__dias"]); // each non-ASCII byte -> '_'
    NSString *longName = [@"/x/" stringByPaddingToLength:300 withString:@"a" startingAtIndex:0];
    CHECK(label(longName, 1).length == 80);
    CHECK([VTFsSanitize("", 0) isEqualToString:@"fs"]);
    NSData *u = VTFsUnescape("/mnt/a\\040b", 11);
    CHECK(u.length == 8 && !memcmp(u.bytes, "/mnt/a b", 8));
    u = VTFsUnescape("/x\\9", 4);
    CHECK(u.length == 4 && !memcmp(u.bytes, "/x\\9", 4));
    u = VTFsUnescape("\\377", 4);
    CHECK(u.length == 1 && ((const uint8_t *)u.bytes)[0] == 0xFF);
}

TEST(fs_same_last_component_gets_distinct_labels) {
    uint64_t g = (uint64_t)1 << 30;
    NSArray *mnts = @[
        VTFsMountMake(@"/dev/sda1", @"/mnt/a/data", NO, 2 * g, g, g),
        VTFsMountMake(@"/dev/sdb1", @"/mnt/b/data", NO, 2 * g, g, g),
        VTFsMountMake(@"/dev/sdc1", @"/srv/models", NO, 2 * g, g, g),
        VTFsMountMake(@"/dev/sdd1", @"/x/data", NO, 2 * g, g, g),
        VTFsMountMake(@"/dev/sde1", @"/y/data", NO, 2 * g, g, g),
    ];
    NSArray<VTFsPick *> *p = VTFsPickAll(mnts);
    CHECK_EQ(p.count, 5);
    if (p.count == 5) {
        CHECK([p[0].label isEqualToString:@"a-data"]);
        CHECK([p[1].label isEqualToString:@"b-data"]);
        CHECK([p[2].label isEqualToString:@"models"]);
        CHECK([p[3].label isEqualToString:@"x-data"]);
        CHECK([p[4].label isEqualToString:@"y-data"]);
    }
    // identical mount paths on different devices get numeric suffixes
    p = VTFsPickAll(@[
        VTFsMountMake(@"/dev/sda1", @"/data", NO, 2 * g, g, g), VTFsMountMake(@"/dev/sdb1", @"/data", NO, 2 * g, g, g),
        VTFsMountMake(@"/dev/sdc1", @"/data", NO, 2 * g, g, g)
    ]);
    CHECK_EQ(p.count, 3);
    if (p.count == 3) {
        CHECK([p[0].label isEqualToString:@"data"]);
        CHECK([p[1].label isEqualToString:@"data-2"]);
        // Zig compares against the already-renamed earlier picks, so the third
        // becomes "data-2-3" (still unique); kept for identical series names.
        CHECK([p[2].label isEqualToString:@"data-2-3"]);
    }
}

TEST(fs_zfs_pool_and_dedup) {
    uint64_t g = (uint64_t)1 << 30;
    NSArray *mnts = @[
        VTFsMountMake(@"tank", @"/tank/home", YES, 10 * g, 6 * g, 3 * g),
        VTFsMountMake(@"tank", @"/tank", YES, 9 * g, 5 * g, 1 * g),
        VTFsMountMake(@"/dev/nvme0n1p2", @"/", NO, 100 * g, 40 * g, 60 * g),
        VTFsMountMake(@"/dev/nvme0n1p2", @"/home", NO, 100 * g, 40 * g, 60 * g), // bind of the same device
        VTFsMountMake(@"/dev/sdz1", @"/small", NO, g / 2, g / 4, g / 4),            // under 1 GiB
    ];
    NSArray<VTFsPick *> *p = VTFsPickAll(mnts);
    CHECK_EQ(p.count, 2);
    if (p.count == 2) {
        CHECK([p[0].label isEqualToString:@"tank"]);
        CHECK(p[0].avail == 5 * g);            // the smallest avail of the datasets
        CHECK(p[0].size == 4 * g + 5 * g);     // used summed + avail
        CHECK([p[0].mount isEqualToData:VTBytes(@"/tank")]);
        CHECK([p[1].label isEqualToString:@"root"]);
    }
    // overflowing sizes saturate
    p = VTFsPickAll(@[
        VTFsMountMake(@"p", @"/a", YES, 0, UINT64_MAX - 1, UINT64_MAX), VTFsMountMake(@"p", @"/b", YES, 0, UINT64_MAX, UINT64_MAX)
    ]);
    CHECK(p.count == 1 && p[0].size == UINT64_MAX);
}

TEST(fs_fuzz_helpers) {
    uint64_t x = 0x243F6A8885A308D3ULL;
    char buf[200];
    for (int it = 0; it < 3000; it++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        size_t n = x % sizeof buf;
        for (size_t i = 0; i < n; i++) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            static const char alpha[] = "/ab\\0371-_. \xc3\xa9";
            buf[i] = (it % 3 == 0) ? (char)(x & 0xff) : alpha[x % (sizeof alpha - 1)];
        }
        NSData *m = [NSData dataWithBytes:buf length:n];
        NSString *l = VTFsLabelFor(m, (size_t)(x % 20));
        CHECK(l.length > 0 && l.length <= 80);
        NSData *u = VTFsUnescape(buf, n);
        CHECK(u.length <= n);
    }
    // many clashing mounts never break the unique-label pass
    NSMutableArray *mnts = [NSMutableArray array];
    for (int i = 0; i < 600; i++)
        [mnts addObject:VTFsMountMake([NSString stringWithFormat:@"/dev/x%d", i], [NSString stringWithFormat:@"/m/%d/data", i % 3],
                                      NO, (uint64_t)2 << 30, 1, 1)];
    NSArray<VTFsPick *> *p = VTFsPickAll(mnts);
    CHECK_EQ(p.count, 32);
    NSMutableSet *seen = [NSMutableSet set];
    for (VTFsPick *pk in p) [seen addObject:pk.label];
    CHECK_EQ(seen.count, p.count);
}

TEST(fs_sample_local) {
    VTRegistry *reg = [VTRegistry new];
    VTSample *s = [VTSample new];
    VTFs *f = [VTFs new];
    [s resetCount:0 time:0];
    [f sampleInto:s registry:reg now:1];
    NSMutableString *info = [NSMutableString string];
    [f appendInfo:info];
    // every machine this runs on has a root filesystem over 1 GiB
    NSInteger u = [reg find:@"fs.root.used"], z = [reg find:@"fs.root.size"];
    CHECK(u >= 0 && z >= 0);
    if (u >= 0 && z >= 0) {
        CHECK([s get:(uint32_t)z] > 1000);
        CHECK([s get:(uint32_t)u] <= [s get:(uint32_t)z]);
    }
    CHECK([info rangeOfString:@"fs.root=/\n"].location != NSNotFound);
    // cached values are rewritten without a refresh
    NSUInteger n = reg.count;
    [s resetCount:reg.count time:0];
    [f sampleInto:s registry:reg now:2];
    CHECK_EQ(reg.count, n);
    if (z >= 0) CHECK([s get:(uint32_t)z] > 1000);
}

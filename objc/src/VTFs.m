// Filesystem space (port of fs.zig at 9a7fb82): fs.<label>.used and
// fs.<label>.size in MiB, where used = size - available-to-users (so used +
// free = size, as df users expect on btrfs, ZFS and APFS where "free" is
// shared).
//
// Only local, persistent filesystems of at least 1 GiB are listed, and each
// device (Linux), ZFS pool or APFS container (macOS) appears once, under its
// shortest mount point. Labels: "/" -> "root", otherwise the last path
// component (sanitised); a ZFS pool is labelled with the pool name. When two
// filesystems would share a label (/mnt/a/data and /mnt/b/data) both take
// more of their path ("a-data", "b-data"); a label, once given, is kept while
// the daemon runs. The mount table and statfs are refreshed every 30 s;
// cached values are written every sample in between.
//
// Mount points and keys are kept as bytes (NSData): Linux paths need not be
// UTF-8. Unlike Zig, mount paths and the device list are never truncated.
#import "VTFs.h"

#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#if VT_LINUX
#include <dirent.h>
#include <fcntl.h>
#include <sys/vfs.h>
#else
#include <sys/mount.h>
#include <sys/param.h>
#endif

#define VT_FS_MAX 32
#define VT_FS_MAX_MOUNTS 512
#define VT_FS_LABEL_MAX 80
#define VT_FS_PATH_MAX 1024
#define REFRESH_NS (30ULL * 1000000000ULL)
#define MIN_SIZE ((uint64_t)1 << 30)

NS_ASSUME_NONNULL_BEGIN

// One mounted filesystem as listed by the OS.
@interface VTFsMount : NSObject
@property(nonatomic) NSData *key, *mount;
@property(nonatomic) BOOL zfs;
@property(nonatomic) uint64_t size, avail, used; // used = size - free (for ZFS sums)
@end
@implementation VTFsMount
@end

// One filesystem a refresh will list: its size, shortest mount and label.
@interface VTFsPick : NSObject
@property(nonatomic) NSData *key, *mount;
@property(nonatomic) BOOL zfs;
@property(nonatomic) uint64_t size, avail;
@property(nonatomic, copy) NSString *label;
@end
@implementation VTFsPick
@end

@interface VTFsEntry : NSObject
@property(nonatomic, copy) NSString *label, *devs;
@property(nonatomic) NSData *key, *mount;
@property(nonatomic) uint32_t usedId, sizeId;
@property(nonatomic) int64_t usedMib, sizeMib;
@property(nonatomic) BOOL seen;
@end
@implementation VTFsEntry
@end

// Exposed for tests (tests/test_fs.m).
NSString *VTFsSanitize(const char *s, size_t n);
NSString *VTFsLabelFor(NSData *mount, size_t parts);
NSData *VTFsUnescape(const char *s, size_t n);
NSString *VTFsSuffixed(NSString *base, size_t k);
BOOL VTFsZfsMemberOf(NSData *record, NSString *pool);
typedef BOOL (^VTFsStatfs)(const char *path, uint64_t *bsize, uint64_t *blocks, uint64_t *bfree, uint64_t *bavail);
NSArray<VTFsMount *> *VTFsParseMounts(NSData *text, VTFsStatfs statfs);
NSArray<VTFsPick *> *VTFsPickAll(NSArray<VTFsMount *> *mnts);
VTFsMount *VTFsMountMake(NSString *key, NSString *mount, BOOL zfs, uint64_t size, uint64_t avail, uint64_t used);

NS_ASSUME_NONNULL_END

static uint64_t mul_sat(uint64_t a, uint64_t b) {
    uint64_t r;
    return __builtin_mul_overflow(a, b, &r) ? UINT64_MAX : r;
}
static uint64_t add_sat(uint64_t a, uint64_t b) { return a + b < a ? UINT64_MAX : a + b; }

static BOOL is_alnum(unsigned char c) {
    return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z');
}

// [A-Za-z0-9_-] kept, every other byte -> '_', at most 80 bytes; empty -> "fs".
NSString *VTFsSanitize(const char *s, size_t n) {
    char out[VT_FS_LABEL_MAX];
    size_t o = 0;
    for (size_t i = 0; i < n && o < sizeof out; i++) {
        unsigned char ch = (unsigned char)s[i];
        out[o++] = (char)(is_alnum(ch) || ch == '-' || ch == '_' ? ch : '_');
    }
    if (o == 0) return @"fs";
    return [[NSString alloc] initWithBytes:out length:o encoding:NSASCIIStringEncoding];
}

// The last `parts` path components joined with '-', sanitised; "/" is root.
NSString *VTFsLabelFor(NSData *mountData, size_t parts) {
    // an empty NSData may have NULL bytes (GNUstep): m + 0 on NULL is UB
    const char *m = mountData.length ? mountData.bytes : "";
    size_t len = mountData.length;
    if (len == 1 && m[0] == '/') return @"root";
    while (len > 0 && m[len - 1] == '/') len--;
    size_t start = len;
    for (size_t k = 0; k < parts && start > 0; k++) {
        size_t i = start;
        while (i > 0 && m[i - 1] != '/') i--;
        start = i > 0 ? i - 1 : 0; // index of the '/' or 0
    }
    const char *rest = m + start, *end = m + len;
    while (rest < end && *rest == '/') rest++;
    char tb[VT_FS_LABEL_MAX];
    size_t n = 0;
    while (rest < end && n < sizeof tb) {
        const char *slash = memchr(rest, '/', (size_t)(end - rest));
        size_t e = slash ? (size_t)(slash - rest) : (size_t)(end - rest);
        if (n > 0 && n < sizeof tb) tb[n++] = '-';
        size_t l = e < sizeof tb - n ? e : sizeof tb - n;
        memcpy(tb + n, rest, l);
        n += l;
        rest = slash ? slash + 1 : end;
    }
    return VTFsSanitize(tb, n);
}

// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
NSData *VTFsUnescape(const char *s, size_t n) {
    NSMutableData *out = [NSMutableData dataWithCapacity:n];
    size_t i = 0;
    while (i < n) {
        if (s[i] == '\\' && i + 3 < n) {
            unsigned v = 0;
            BOOL ok = YES;
            for (int k = 1; k <= 3; k++) {
                char c = s[i + (size_t)k];
                if (c < '0' || c > '7') ok = NO;
                else v = v * 8 + (unsigned)(c - '0');
            }
            if (ok && v <= 255) {
                uint8_t b = (uint8_t)v;
                [out appendBytes:&b length:1];
                i += 4;
                continue;
            }
        }
        [out appendBytes:s + i length:1];
        i++;
    }
    return out;
}

VTFsMount *VTFsMountMake(NSString *key, NSString *mount, BOOL zfs, uint64_t size, uint64_t avail, uint64_t used) {
    VTFsMount *m = [VTFsMount new];
    m.key = VTBytes(key);
    m.mount = VTBytes(mount);
    m.zfs = zfs;
    m.size = size;
    m.avail = avail;
    m.used = used;
    return m;
}

// base with "-k" appended, base cut so the whole fits in a label: the suffix
// is never dropped, or two filesystems would write the same series (labels
// are ASCII, so characters are bytes).
NSString *VTFsSuffixed(NSString *base, size_t k) {
    NSString *suf = [NSString stringWithFormat:@"-%zu", k];
    NSUInteger keep = MIN(base.length, VT_FS_LABEL_MAX - suf.length);
    return [[base substringToIndex:keep] stringByAppendingString:suf];
}

static BOOL label_in(NSArray<VTFsPick *> *ps, NSUInteger n, NSString *label) {
    for (NSUInteger i = 0; i < n; i++)
        if ([ps[i].label isEqualToString:label]) return YES;
    return NO;
}

// Picks sharing a label take one more path component each round ("data" ->
// "a-data"), up to 16; any left equal get "-2", "-3"...
static void unique_labels(NSArray<VTFsPick *> *ps) {
    NSUInteger n = ps.count;
    for (size_t depth = 2; depth <= 16; depth++) {
        BOOL hit[VT_FS_MAX] = {NO}, clash = NO;
        for (NSUInteger i = 0; i < n; i++)
            for (NSUInteger j = 0; j < n; j++)
                if (i != j && [ps[i].label isEqualToString:ps[j].label]) {
                    hit[i] = !ps[i].zfs;
                    clash = clash || hit[i];
                }
        if (!clash) return;
        for (NSUInteger i = 0; i < n; i++)
            if (hit[i]) ps[i].label = VTFsLabelFor(ps[i].mount, depth);
    }
    // still equal (the same path): the first keeps the label, the others
    // get -2, -3, ... in order ("data", "data-2", "data-3")
    for (NSUInteger i = 0; i < n; i++) {
        NSString *base = ps[i].label;
        for (size_t k = 2; label_in(ps, i, ps[i].label); k++) ps[i].label = VTFsSuffixed(base, k);
    }
}

// One pick per key (device, ZFS pool, APFS container).
NSArray<VTFsPick *> *VTFsPickAll(NSArray<VTFsMount *> *mnts) {
    NSMutableArray<VTFsPick *> *out = [NSMutableArray array];
    NSUInteger n = mnts.count;
    for (NSUInteger i = 0; i < n; i++) {
        VTFsMount *m = mnts[i];
        BOOL done = NO;
        for (NSUInteger k = 0; k < i && !done; k++) done = [mnts[k].key isEqualToData:m.key];
        if (done) continue;
        uint64_t size = m.size, avail = m.avail;
        NSData *mount = m.mount;
        if (m.zfs) {
            // pool: size = avail + sum of used over its mounted datasets
            uint64_t used = 0;
            avail = UINT64_MAX;
            for (NSUInteger k = i; k < n; k++) {
                VTFsMount *o = mnts[k];
                if (![o.key isEqualToData:m.key]) continue;
                used = add_sat(used, o.used);
                if (o.avail < avail) avail = o.avail;
                if (o.mount.length < mount.length) mount = o.mount;
            }
            size = add_sat(used, avail);
        } else {
            for (NSUInteger k = i; k < n; k++)
                if ([mnts[k].key isEqualToData:m.key] && mnts[k].mount.length < mount.length) mount = mnts[k].mount;
        }
        if (size < MIN_SIZE || out.count == VT_FS_MAX) continue;
        VTFsPick *p = [VTFsPick new];
        p.key = m.key;
        p.mount = mount;
        p.zfs = m.zfs;
        p.size = size;
        p.avail = avail;
        p.label = m.zfs ? VTFsSanitize(m.key.bytes, m.key.length) : VTFsLabelFor(mount, 1);
        [out addObject:p];
    }
    unique_labels(out);
    return out;
}

// ------------------------------------------------------------------ mounts text

static const char *linuxTypes[] = {"ext2", "ext3",  "ext4",  "xfs",     "btrfs", "f2fs", "bcachefs", "zfs",
                                   "ntfs3", "ntfs", "exfat", "fuseblk", "vfat",  "jfs",  "reiserfs"};

typedef struct {
    const char *p;
    size_t n;
} tok_t;

static BOOL next_tok(const char **p, const char *end, tok_t *t) {
    while (*p < end && **p == ' ') (*p)++;
    if (*p >= end) return NO;
    t->p = *p;
    while (*p < end && **p != ' ') (*p)++;
    t->n = (size_t)(*p - t->p);
    return YES;
}

static BOOL tok_eq(tok_t t, const char *s) { return t.n == strlen(s) && memcmp(t.p, s, t.n) == 0; }

// The filesystems of a /proc/self/mounts text, measured with statfs.
NSArray<VTFsMount *> *VTFsParseMounts(NSData *text, VTFsStatfs statfs) {
    NSMutableArray<VTFsMount *> *out = [NSMutableArray array];
    const char *p = text.length ? text.bytes : "", *end = p + text.length;
    while (p < end && out.count < VT_FS_MAX_MOUNTS) {
        const char *nl = memchr(p, '\n', (size_t)(end - p));
        const char *le = nl ? nl : end, *q = p;
        p = nl ? nl + 1 : end;
        tok_t dev, mntEsc, ty;
        if (!next_tok(&q, le, &dev) || !next_tok(&q, le, &mntEsc) || !next_tok(&q, le, &ty)) continue;
        if (tok_eq(mntEsc, "/boot") || tok_eq(mntEsc, "/efi") || (mntEsc.n >= 6 && !memcmp(mntEsc.p, "/boot/", 6)))
            continue;
        BOOL ok = NO;
        for (size_t i = 0; i < VT_ARRAY_LEN(linuxTypes); i++)
            if (tok_eq(ty, linuxTypes[i])) ok = YES;
        if (!ok) continue;
        NSMutableData *mnt = [VTFsUnescape(mntEsc.p, mntEsc.n) mutableCopy];
        // a path too long to keep is skipped, as in Zig (1024 bytes): cut,
        // statfs would measure another directory (or fail)
        if (mnt.length > VT_FS_PATH_MAX) continue;
        if (memchr(mnt.bytes, 0, mnt.length)) continue;
        [mnt appendBytes:"" length:1];
        uint64_t bs, blocks, bfree, bavail;
        if (!statfs(mnt.bytes, &bs, &blocks, &bfree, &bavail)) continue;
        mnt.length -= 1;
        BOOL zfs = tok_eq(ty, "zfs");
        size_t kl = dev.n;
        if (zfs) {
            const char *slash = memchr(dev.p, '/', dev.n);
            if (slash) kl = (size_t)(slash - dev.p);
        }
        if (kl > VT_FS_PATH_MAX) continue;
        VTFsMount *m = [VTFsMount new];
        m.key = [NSData dataWithBytes:dev.p length:kl];
        m.mount = mnt;
        m.zfs = zfs;
        m.size = mul_sat(blocks, bs);
        m.avail = mul_sat(bavail, bs);
        m.used = mul_sat(blocks > bfree ? blocks - bfree : 0, bs);
        [out addObject:m];
    }
    return out;
}

#if VT_LINUX
static NSArray<VTFsMount *> *list_os(void) {
    // the mount table can be large (containers, snaps): read it whole
    NSData *text = VTReadFile(@"/proc/self/mounts", (size_t)64 << 20, NULL);
    if (!text) return @[];
    return VTFsParseMounts(text, ^BOOL(const char *path, uint64_t *bsize, uint64_t *blocks, uint64_t *bfree, uint64_t *bavail) {
        struct statfs st;
        if (statfs(path, &st) != 0) return NO;
        *bsize = (uint64_t)(st.f_frsize > 0 ? st.f_frsize : st.f_bsize);
        *blocks = (uint64_t)st.f_blocks;
        *bfree = (uint64_t)st.f_bfree;
        *bavail = (uint64_t)st.f_bavail;
        return YES;
    });
}

// Append the whole disk of block device `name` (a partition's parent).
static void add_disk(NSMutableArray<NSString *> *out, NSString *name) {
    NSString *disk = name;
    if (VTPathExists([NSString stringWithFormat:@"/sys/class/block/%@/partition", name])) {
        char lb[512];
        NSString *p = [@"/sys/class/block/" stringByAppendingString:name];
        ssize_t n = readlink(p.fileSystemRepresentation, lb, sizeof lb - 1);
        if (n > 0) {
            lb[n] = 0;
            char *last = strrchr(lb, '/');
            if (!last) return;
            *last = 0;
            char *prev = strrchr(lb, '/');
            if (!prev) return;
            disk = VTString(prev + 1, strlen(prev + 1));
        }
    }
    if (![out containsObject:disk]) [out addObject:disk];
}

static void leaves(NSMutableArray<NSString *> *out, NSString *name, int depth) {
    if (depth > 4) return;
    BOOL any = NO;
    for (NSString *sl in VTListDir([NSString stringWithFormat:@"/sys/class/block/%@/slaves", name]) ?: @[]) {
        any = YES;
        leaves(out, sl, depth + 1);
    }
    if (!any) add_disk(out, name);
}

// Block devices (as in the d.<disk> series) under a filesystem: partitions
// map to their disk, device-mapper/md devices to their slaves, and a ZFS pool
// to the disks whose udev record says zfs_member with the pool label.
static NSString *linux_devs(NSData *key, BOOL zfs) {
    NSMutableArray<NSString *> *out = [NSMutableArray array];
    NSString *k = VTStringFromData(key);
    if (zfs) {
        for (NSString *name in VTListDir(@"/sys/class/block") ?: @[]) {
            NSString *dev = VTReadSmall([NSString stringWithFormat:@"/sys/class/block/%@/dev", name]);
            if (!dev) continue;
            // a udev record lists every symlink: it can pass 4 KiB
            NSData *rec = VTReadFile([@"/run/udev/data/b" stringByAppendingString:dev], (size_t)1 << 20, NULL);
            if (!rec || !VTFsZfsMemberOf(rec, k)) continue;
            add_disk(out, name);
        }
    } else if ([k hasPrefix:@"/dev/"]) {
        char *real = realpath(k.fileSystemRepresentation, NULL);
        if (real) {
            const char *slash = strrchr(real, '/');
            const char *base = slash ? slash + 1 : real;
            leaves(out, VTString(base, strlen(base)), 0);
            free(real);
        }
    }
    return [out componentsJoinedByString:@","];
}

// ------------------------------------------------------------------ macOS
#else

static NSArray<VTFsMount *> *list_os(void) {
    NSMutableArray<VTFsMount *> *out = [NSMutableArray array];
    // as many entries as are mounted (getfsstat with no buffer counts them)
    int want = getfsstat(NULL, 0, MNT_NOWAIT);
    if (want <= 0) return out;
    size_t cap = (size_t)want + 16;
    struct statfs *buf = calloc(cap, sizeof *buf);
    if (!buf) return out;
    int cnt = getfsstat(buf, (int)(cap * sizeof *buf), MNT_NOWAIT);
    for (int i = 0; i < cnt && out.count < VT_FS_MAX_MOUNTS; i++) {
        struct statfs *st = &buf[i];
        if (!(st->f_flags & MNT_LOCAL)) continue;
        const char *mnt = st->f_mntonname, *from = st->f_mntfromname, *ty = st->f_fstypename;
        if (!strcmp(ty, "devfs") || !strcmp(ty, "autofs")) continue;
        // the sealed system volume and its siblings live under /System/Volumes;
        // "/" stands for the whole boot container
        if (!strncmp(mnt, "/System/Volumes/", 16)) continue;
        if ((st->f_flags & MNT_DONTBROWSE) && strcmp(mnt, "/") != 0) continue;
        if (strncmp(from, "/dev/disk", 9) != 0) continue;
        // APFS container identity: /dev/diskNsM[sK] -> diskN
        const char *dn = from + 5;
        size_t e = 4, dl = strlen(dn);
        while (e < dl && dn[e] >= '0' && dn[e] <= '9') e++;
        VTFsMount *m = [VTFsMount new];
        m.key = [NSData dataWithBytes:dn length:strcmp(ty, "apfs") == 0 ? e : dl];
        m.mount = [NSData dataWithBytes:mnt length:strlen(mnt)];
        uint64_t bs = st->f_bsize, blocks = st->f_blocks, bfree = st->f_bfree;
        m.size = mul_sat(blocks, bs);
        m.avail = mul_sat(st->f_bavail, bs);
        m.used = mul_sat(blocks > bfree ? blocks - bfree : 0, bs);
        [out addObject:m];
    }
    free(buf);
    return out;
}

static NSString *linux_devs(NSData *key, BOOL zfs) { return @""; }

#endif

// ------------------------------------------------------------------ common

// Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`:
// whole lines "E:ID_FS_TYPE=zfs_member" and "E:ID_FS_LABEL=<pool>".
BOOL VTFsZfsMemberOf(NSData *record, NSString *pool) {
    NSData *want = VTBytes([@"E:ID_FS_LABEL=" stringByAppendingString:pool]);
    const char *p = record.length ? record.bytes : "", *end = p + record.length;
    BOOL typeOk = NO, labelOk = NO;
    while (p < end) {
        const char *nl = memchr(p, '\n', (size_t)(end - p));
        size_t n = (size_t)((nl ? nl : end) - p);
        if (n == 23 && !memcmp(p, "E:ID_FS_TYPE=zfs_member", 23)) typeOk = YES;
        if (n == want.length && !memcmp(p, want.bytes, n)) labelOk = YES;
        p = nl ? nl + 1 : end;
    }
    return typeOk && labelOk;
}

@implementation VTFs {
    NSMutableArray<VTFsEntry *> *_entries;
    uint64_t _lastNs;
}

- (instancetype)init {
    if ((self = [super init])) _entries = [NSMutableArray array];
    return self;
}

- (VTFsEntry *)find:(NSData *)key {
    for (VTFsEntry *e in _entries)
        if ([e.key isEqualToData:key]) return e;
    return nil;
}

- (BOOL)labelUsed:(NSString *)label {
    for (VTFsEntry *e in _entries)
        if ([e.label isEqualToString:label]) return YES;
    return NO;
}

- (void)refresh:(VTRegistry *)reg {
    for (VTFsEntry *e in _entries) e.seen = NO;
    for (VTFsPick *pk in VTFsPickAll(list_os())) {
        VTFsEntry *e = [self find:pk.key];
        if (!e) {
            if (_entries.count == VT_FS_MAX) continue;
            // a label taken by an earlier filesystem (one that went away or
            // was relabelled) gets a numeric suffix
            NSString *label = pk.label;
            for (size_t k = 2; [self labelUsed:label]; k++) label = VTFsSuffixed(pk.label, k);
            e = [VTFsEntry new];
            e.key = pk.key;
            e.label = label;
            e.usedId = [reg scale:1 format:@"fs.%@.used", label];
            e.sizeId = [reg scale:1 format:@"fs.%@.size", label];
            e.devs = linux_devs(pk.key, pk.zfs);
            [_entries addObject:e];
        }
        e.mount = pk.mount;
        e.seen = YES;
        e.sizeMib = (int64_t)(pk.size >> 20);
        e.usedMib = (int64_t)((pk.size > pk.avail ? pk.size - pk.avail : 0) >> 20);
    }
}

- (void)sampleInto:(VTSample *)s registry:(VTRegistry *)reg now:(uint64_t)monoNs {
    if (_lastNs == 0 || monoNs - _lastNs >= REFRESH_NS) {
        _lastNs = monoNs;
        @autoreleasepool {
            [self refresh:reg];
        }
    }
    for (VTFsEntry *e in _entries) {
        if (!e.seen) continue;
        [s set:e.usedId value:e.usedMib];
        [s set:e.sizeId value:e.sizeMib];
    }
}

- (void)appendInfo:(NSMutableString *)out {
    for (VTFsEntry *e in _entries) {
        if (!e.seen) continue;
        [out appendFormat:@"fs.%@=%@\n", e.label, VTStringFromData(e.mount)];
        if (e.devs.length) [out appendFormat:@"fs.%@.dev=%@\n", e.label, e.devs];
    }
}

@end

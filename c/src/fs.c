/* Filesystem space (port of fs.zig): fs.<label>.used and fs.<label>.size in
 * MiB, where used = size - available-to-users (so used + free = size, as df
 * users expect on btrfs, ZFS and APFS where "free" is shared).
 *
 * Only local, persistent filesystems of at least 1 GiB are listed, and each
 * device (Linux), ZFS pool or APFS container (macOS) appears once, under its
 * shortest mount point. Labels: "/" -> "root", otherwise the last path
 * component (sanitised); a ZFS pool is labelled with the pool name. When two
 * filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
 * more of their path ("a-data", "b-data"); a label, once given to a
 * filesystem, is kept while the daemon runs. The mount
 * table and statfs are refreshed every 30 s; cached values are written every
 * sample in between. */
#include "fs.h"

#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "parse.h"

#ifdef __linux__
#include <sys/vfs.h>
#else
#include <sys/mount.h>
#include <sys/param.h>
#endif

#define MAX_FS 32
#define MAX_MOUNTS 512
#define PATH_MAX_ 1024 /* longest mount path kept (PATH_MAX on macOS) */
#define LABEL_MAX 80
#define LABEL_CAP (LABEL_MAX + 1)
#define REFRESH_NS (30ULL * 1000000000ULL)
#define MIN_SIZE ((uint64_t)1 << 30)

typedef struct {
    char *label, *mount, *key, *devs;
    uint32_t used_id, size_id;
    bool has;
    int64_t used_mib, size_mib;
    bool seen;
} entry_t_;

struct fs {
    entry_t_ e[MAX_FS];
    size_t n;
    uint64_t last_ns;
};

/* One mounted filesystem as listed by the OS. */
typedef struct {
    char *key, *mount;
    bool zfs;
    uint64_t size, avail, used; /* used = size - free (for ZFS sums) */
} mnt_t;

typedef struct {
    mnt_t *v;
    size_t n, cap;
} mnts_t;

static void mnt_push(mnts_t *m, const char *key, const char *mount, bool zfs, uint64_t size, uint64_t avail,
                     uint64_t used) {
    if (m->n == m->cap) {
        m->cap = m->cap ? m->cap * 2 : 32;
        m->v = xrealloc(m->v, m->cap * sizeof *m->v);
    }
    mnt_t *x = &m->v[m->n++];
    x->key = xstrdup(key);
    x->mount = xstrdup(mount);
    x->zfs = zfs;
    x->size = size;
    x->avail = avail;
    x->used = used;
}

static void mnts_free(mnts_t *m) {
    for (size_t i = 0; i < m->n; i++) {
        free(m->v[i].key);
        free(m->v[i].mount);
    }
    free(m->v);
}

static uint64_t mul_sat(uint64_t a, uint64_t b) {
    uint64_t r;
    return __builtin_mul_overflow(a, b, &r) ? UINT64_MAX : r;
}

/* ------------------------------------------------------------------ Linux */
#ifdef __linux__

static const char *linux_types[] = {"ext2", "ext3",    "ext4",  "xfs", "btrfs", "f2fs", "bcachefs", "zfs",
                                    "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs"};

static void list_os(mnts_t *out) {
    buf_t text = {0};
    if (read_file("/proc/self/mounts", (size_t)16 << 20, &text)) {
        buf_free(&text);
        return;
    }
    lines_t it = lines_init((const char *)text.p, text.len);
    str_t line;
    while (lines_next(&it, &line)) {
        if (out->n >= MAX_MOUNTS) break;
        fields_t f = fields_init(line.p, line.n);
        str_t dev, mnt_esc, ty;
        /* /proc/self/mounts separates fields with single spaces */
        if (!fields_next(&f, &dev) || !fields_next(&f, &mnt_esc) || !fields_next(&f, &ty)) continue;
        if (str_eqc(mnt_esc, "/boot") || str_eqc(mnt_esc, "/efi") ||
            (mnt_esc.n >= 6 && !memcmp(mnt_esc.p, "/boot/", 6)))
            continue;
        bool ok = false;
        for (size_t i = 0; i < ARRAY_LEN(linux_types); i++)
            if (str_eqc(ty, linux_types[i])) ok = true;
        if (!ok) continue;
        char mnt[PATH_MAX_ + 1];
        unescape_mount(mnt_esc.p, mnt_esc.n, mnt, sizeof mnt);
        struct statfs st;
        if (statfs(mnt, &st) != 0) continue;
        uint64_t bs = (uint64_t)(st.f_frsize > 0 ? st.f_frsize : st.f_bsize);
        bool is_zfs = str_eqc(ty, "zfs");
        char key[512];
        size_t kl = dev.n;
        if (is_zfs) {
            const char *slash = memchr(dev.p, '/', dev.n);
            if (slash) kl = (size_t)(slash - dev.p);
        }
        if (kl >= sizeof key) kl = sizeof key - 1;
        memcpy(key, dev.p, kl);
        key[kl] = 0;
        uint64_t blocks = (uint64_t)st.f_blocks, bfree = (uint64_t)st.f_bfree, bavail = (uint64_t)st.f_bavail;
        mnt_push(out, key, mnt, is_zfs, mul_sat(blocks, bs), mul_sat(bavail, bs),
                 mul_sat(blocks > bfree ? blocks - bfree : 0, bs));
    }
    buf_free(&text);
}

/* Append the whole disk of block device `name` (a partition's parent). */
static void add_disk(buf_t *out, const char *name) {
    char p[512], lb[512];
    char disk[256];
    snprintf(disk, sizeof disk, "%s", name);
    snprintf(p, sizeof p, "/sys/class/block/%s/partition", name);
    if (path_exists(p)) {
        snprintf(p, sizeof p, "/sys/class/block/%s", name);
        ssize_t n = readlink(p, lb, sizeof lb - 1);
        if (n > 0) {
            lb[n] = 0;
            char *last = strrchr(lb, '/');
            if (!last) return;
            *last = 0;
            char *prev = strrchr(lb, '/');
            if (!prev) return;
            snprintf(disk, sizeof disk, "%s", prev + 1);
        }
    }
    /* already listed? */
    size_t dl = strlen(disk), i = 0;
    while (i < out->len) {
        size_t j = i;
        while (j < out->len && out->p[j] != ',') j++;
        if (j - i == dl && !memcmp(out->p + i, disk, dl)) return;
        i = j + 1;
    }
    if (out->len) buf_byte(out, ',');
    buf_cstr(out, disk);
}

static void leaves(buf_t *out, const char *name, int depth) {
    if (depth > 4) return;
    char p[512];
    snprintf(p, sizeof p, "/sys/class/block/%s/slaves", name);
    strv_t sl = {0};
    bool any = false;
    if (list_dir(p, &sl) == 0) {
        for (size_t i = 0; i < sl.n; i++) {
            any = true;
            leaves(out, sl.v[i], depth + 1);
        }
    }
    strv_free(&sl);
    if (!any) add_disk(out, name);
}

/* Block devices (as in the d.<disk> series) under a filesystem: partitions
 * map to their disk, device-mapper/md devices to their slaves, and a ZFS pool
 * to the disks whose udev record says zfs_member with the pool label. */
static char *linux_devs(const char *key, bool is_zfs) {
    buf_t out = {0};
    if (is_zfs) {
        strv_t names = {0};
        list_dir("/sys/class/block", &names);
        char want[600];
        snprintf(want, sizeof want, "E:ID_FS_LABEL=%s\n", key);
        for (size_t i = 0; i < names.n; i++) {
            char p[512], db[32], ub[4096];
            snprintf(p, sizeof p, "/sys/class/block/%s/dev", names.v[i]);
            const char *dev = read_small(p, db, sizeof db);
            if (!dev) continue;
            snprintf(p, sizeof p, "/run/udev/data/b%s", dev);
            /* the udev record is read raw (read_small would trim it) */
            FILE *fp = fopen(p, "re");
            if (!fp) continue;
            size_t n = fread(ub, 1, sizeof ub - 1, fp);
            fclose(fp);
            ub[n] = 0;
            if (!memmem(ub, n, "E:ID_FS_TYPE=zfs_member\n", 24)) continue;
            if (!memmem(ub, n, want, strlen(want))) continue;
            add_disk(&out, names.v[i]);
        }
        strv_free(&names);
    } else if (starts_with(key, "/dev/")) {
        char *real = realpath(key, NULL);
        if (real) {
            const char *slash = strrchr(real, '/');
            leaves(&out, slash ? slash + 1 : real, 0);
            free(real);
        }
    }
    buf_byte(&out, 0);
    char *s = xstrdup((const char *)out.p);
    buf_free(&out);
    return s;
}

/* ------------------------------------------------------------------ macOS */
#else

static void list_os(mnts_t *out) {
    int cnt = getfsstat(NULL, 0, MNT_NOWAIT);
    if (cnt <= 0) return;
    int cap = cnt + 16;
    struct statfs *buf = xcalloc((size_t)cap, sizeof *buf);
    cnt = getfsstat(buf, (int)((size_t)cap * sizeof *buf), MNT_NOWAIT);
    for (int i = 0; i < cnt && out->n < MAX_MOUNTS; i++) {
        struct statfs *st = &buf[i];
        if (!(st->f_flags & MNT_LOCAL)) continue;
        const char *mnt = st->f_mntonname, *from = st->f_mntfromname, *ty = st->f_fstypename;
        if (!strcmp(ty, "devfs") || !strcmp(ty, "autofs")) continue;
        /* the sealed system volume and its siblings live under /System/Volumes;
         * "/" stands for the whole boot container */
        if (starts_with(mnt, "/System/Volumes/")) continue;
        if ((st->f_flags & MNT_DONTBROWSE) && strcmp(mnt, "/") != 0) continue;
        if (!starts_with(from, "/dev/disk")) continue;
        /* APFS container identity: /dev/diskNsM[sK] -> diskN */
        const char *dn = from + 5;
        size_t e = 4, dl = strlen(dn);
        while (e < dl && dn[e] >= '0' && dn[e] <= '9') e++;
        char key[MNAMELEN];
        snprintf(key, sizeof key, "%.*s", (int)(strcmp(ty, "apfs") == 0 ? e : dl), dn);
        uint64_t bs = st->f_bsize;
        uint64_t blocks = st->f_blocks, bfree = st->f_bfree;
        mnt_push(out, key, mnt, false, mul_sat(blocks, bs), mul_sat(st->f_bavail, bs),
                 mul_sat(blocks > bfree ? blocks - bfree : 0, bs));
    }
    free(buf);
}

static char *linux_devs(const char *key, bool is_zfs) {
    (void)key;
    (void)is_zfs;
    return xstrdup("");
}

#endif

/* ------------------------------------------------------------------ common */

fs_t *fs_new(void) { return xcalloc(1, sizeof(fs_t)); }

void fs_free(fs_t *f) {
    if (!f) return;
    for (size_t i = 0; i < f->n; i++) {
        free(f->e[i].label);
        free(f->e[i].mount);
        free(f->e[i].key);
        free(f->e[i].devs);
    }
    free(f);
}

static entry_t_ *find(fs_t *f, const char *key) {
    for (size_t i = 0; i < f->n; i++)
        if (!strcmp(f->e[i].key, key)) return &f->e[i];
    return NULL;
}

/* One filesystem this refresh lists (one per key): its size, its shortest
 * mount and a label unique among the picks. */
typedef struct {
    const char *key, *mount;
    bool zfs;
    uint64_t size, avail;
    char label[LABEL_CAP];
} pick_t;

/* Picks sharing a label take one more path component each round ("data" ->
 * "a-data"), up to 16; any left equal get "-2", "-3"... (fs.uniqueLabels) */
static void unique_labels(pick_t *ps, size_t n) {
    for (size_t depth = 2; depth <= 16; depth++) {
        bool hit[MAX_FS] = {0}, clash = false;
        for (size_t i = 0; i < n; i++)
            for (size_t j = 0; j < n; j++)
                if (i != j && !strcmp(ps[i].label, ps[j].label)) {
                    hit[i] = !ps[i].zfs;
                    clash = clash || hit[i];
                }
        if (!clash) return;
        for (size_t i = 0; i < n; i++)
            if (hit[i]) fs_label_for(ps[i].mount, depth, ps[i].label, sizeof ps[i].label);
    }
    for (size_t i = 0; i < n; i++) {
        size_t k = 2;
        for (size_t j = 0; j < i; j++)
            if (!strcmp(ps[i].label, ps[j].label)) {
                char lb[96];
                int w = snprintf(lb, sizeof lb, "%s-%zu", ps[i].label, k);
                if (w > 0 && w <= LABEL_MAX) memcpy(ps[i].label, lb, (size_t)w + 1);
                k++;
            }
    }
}

/* fs.pickAll: group by key (ZFS datasets of one pool share the pool's
 * space), skip small ones, label them uniquely. */
static size_t pick_all(const mnts_t *m, pick_t *out) {
    size_t n = 0;
    for (size_t i = 0; i < m->n; i++) {
        const mnt_t *x = &m->v[i];
        bool done = false;
        for (size_t k = 0; k < i; k++)
            if (!strcmp(m->v[k].key, x->key)) done = true;
        if (done) continue;
        uint64_t size = x->size, avail = x->avail;
        const char *mount = x->mount;
        if (x->zfs) {
            /* pool: size = avail + sum of used over its mounted datasets */
            uint64_t used = 0;
            avail = UINT64_MAX;
            for (size_t k = i; k < m->n; k++) {
                const mnt_t *o = &m->v[k];
                if (strcmp(o->key, x->key) != 0) continue;
                used = used + o->used < used ? UINT64_MAX : used + o->used;
                if (o->avail < avail) avail = o->avail;
                if (strlen(o->mount) < strlen(mount)) mount = o->mount;
            }
            size = used + avail < used ? UINT64_MAX : used + avail;
        } else {
            for (size_t k = i; k < m->n; k++)
                if (!strcmp(m->v[k].key, x->key) && strlen(m->v[k].mount) < strlen(mount)) mount = m->v[k].mount;
        }
        if (size < MIN_SIZE || n == MAX_FS) continue;
        pick_t *pk = &out[n++];
        pk->key = x->key;
        pk->mount = mount;
        pk->zfs = x->zfs;
        pk->size = size;
        pk->avail = avail;
        if (x->zfs) fs_sanitize(x->key, pk->label, sizeof pk->label);
        else fs_label_for(mount, 1, pk->label, sizeof pk->label);
    }
    unique_labels(out, n);
    return n;
}

static bool label_used(const fs_t *f, const char *label) {
    for (size_t i = 0; i < f->n; i++)
        if (!strcmp(f->e[i].label, label)) return true;
    return false;
}

static void refresh(fs_t *f, registry_t *reg) {
    for (size_t i = 0; i < f->n; i++) f->e[i].seen = false;
    mnts_t m = {0};
    list_os(&m);
    pick_t picks[MAX_FS];
    size_t np = pick_all(&m, picks);
    for (size_t pi = 0; pi < np; pi++) {
        const pick_t *pk = &picks[pi];
        entry_t_ *e = find(f, pk->key);
        if (!e) {
            if (f->n == MAX_FS) continue;
            /* a label taken by an earlier filesystem (one that went away or
             * was relabelled) gets a numeric suffix */
            char label[LABEL_CAP], lb2[96];
            snprintf(label, sizeof label, "%s", pk->label);
            for (size_t k = 2; label_used(f, label); k++) {
                int w = snprintf(lb2, sizeof lb2, "%s-%zu", pk->label, k);
                if (w <= 0 || w > LABEL_MAX) break;
                memcpy(label, lb2, (size_t)w + 1);
            }
            e = &f->e[f->n];
            memset(e, 0, sizeof *e);
            e->key = xstrdup(pk->key);
            e->label = xstrdup(label);
            e->used_id = reg_addf(reg, 1, "fs.%s.used", label);
            e->size_id = reg_addf(reg, 1, "fs.%s.size", label);
            e->devs = linux_devs(pk->key, pk->zfs);
            f->n++;
        }
        free(e->mount);
        e->mount = xstrdup(pk->mount);
        e->seen = true;
        e->has = true;
        e->size_mib = (int64_t)(pk->size >> 20);
        e->used_mib = (int64_t)((pk->size > pk->avail ? pk->size - pk->avail : 0) >> 20);
    }
    mnts_free(&m);
}

void fs_sample(fs_t *f, registry_t *reg, sample_t *s, uint64_t now_ns) {
    if (f->last_ns == 0 || now_ns - f->last_ns >= REFRESH_NS) {
        f->last_ns = now_ns;
        refresh(f, reg);
    }
    for (size_t i = 0; i < f->n; i++) {
        const entry_t_ *e = &f->e[i];
        if (!e->seen || !e->has) continue;
        sample_set(s, e->used_id, e->used_mib);
        sample_set(s, e->size_id, e->size_mib);
    }
}

void fs_info(fs_t *f, buf_t *out) {
    for (size_t i = 0; i < f->n; i++) {
        const entry_t_ *e = &f->e[i];
        if (!e->seen) continue;
        buf_printf(out, "fs.%s=%s\n", e->label, e->mount);
        if (e->devs && e->devs[0]) buf_printf(out, "fs.%s.dev=%s\n", e->label, e->devs);
    }
}

void fs_pick_labels(const char *const *mounts, size_t n, char (*out)[81]) {
    mnts_t m = {0};
    for (size_t i = 0; i < n; i++) {
        char key[32];
        snprintf(key, sizeof key, "/dev/t%zu", i);
        mnt_push(&m, key, mounts[i], false, MIN_SIZE * 2, MIN_SIZE, MIN_SIZE);
    }
    pick_t picks[MAX_FS];
    size_t np = pick_all(&m, picks);
    for (size_t i = 0; i < np; i++) snprintf(out[i], 81, "%s", picks[i].label);
    mnts_free(&m);
}

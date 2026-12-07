/* Filesystem space series fs.<label>.used / fs.<label>.size (MiB), shared by
 * both collectors (port of fs.zig). */
#ifndef VITALS_FS_H
#define VITALS_FS_H

#include "series.h"

typedef struct fs fs_t;

fs_t *fs_new(void);
void fs_free(fs_t *f);
/* Refresh the mount table every 30 s, then write the cached values. */
void fs_sample(fs_t *f, registry_t *reg, sample_t *s, uint64_t now_ns);
/* fs.<label>=<mount> and fs.<label>.dev=<disks> info lines. */
void fs_info(fs_t *f, buf_t *out);
typedef struct {
    uint64_t bsize, blocks, bfree, bavail;
} fs_statfs_t;
typedef bool (*fs_statfs_fn)(const char *path, fs_statfs_t *out);

/* base-k cut to fit 80 bytes (out holds 81) */
void fs_suffixed(const char *base, size_t k, char out[81]);
void fs_append_disk(buf_t *out, const char *disk);
bool fs_zfs_member_of(const char *text, size_t len, const char *pool);
/* Test hook: parse a mounts text (mount paths and keys out, up to cap). */
size_t fs_test_parse_mounts(const char *text, size_t len, fs_statfs_fn fn, char (*mounts)[1025], char (*keys)[1025],
                            size_t cap);
/* Test hook: the labels fs.pickAll gives n distinct devices mounted at mounts. */
void fs_pick_labels(const char *const *mounts, size_t n, char (*out)[81]);

#endif

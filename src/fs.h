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

#endif

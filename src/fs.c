/* placeholder (replaced by the port of fs.zig) */
#include "fs.h"

#include <stdlib.h>

struct fs {
    int unused;
};

fs_t *fs_new(void) { return xcalloc(1, sizeof(fs_t)); }
void fs_free(fs_t *f) { free(f); }
void fs_sample(fs_t *f, registry_t *reg, sample_t *s, uint64_t now_ns) {
    (void)f;
    (void)reg;
    (void)s;
    (void)now_ns;
}
void fs_info(fs_t *f, buf_t *out) {
    (void)f;
    (void)out;
}

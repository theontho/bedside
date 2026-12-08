#ifndef VITALS_DEV_H
#define VITALS_DEV_H

#include "config.h"

int dev_recode(const char *in, const char *out);
int dev_rebuild_rollups(config_t *cfg, const char *src, const char *dst);
int dev_fuzz_chunks(const char *from, const char *out, uint64_t iters, uint64_t seed);
int dev_fuzz_wal(uint64_t iters, uint64_t seed);
int dev_bench_sample(size_t n, unsigned pause_ms);

#endif

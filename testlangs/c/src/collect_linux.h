/* Linux collector internals shared with amd.c and the job tracker. */
#ifndef VITALS_COLLECT_LINUX_H
#define VITALS_COLLECT_LINUX_H

#include "collect.h"
#include "nvml.h"

/* Latest whole-machine readings for the job tracker. */
typedef struct {
    double dt_s;
    double busy_us; /* all-CPU busy time during the last interval */
    bool has_pkg;
    double pkg_w;
    bool has_gpu[NVML_MAX_DEVS];
    double gpu_w[NVML_MAX_DEVS];
} col_shared_t;

const col_shared_t *collector_shared(collector_t *c);
nvml_t *collector_nvml(collector_t *c); /* NULL without NVIDIA GPUs */

/* AMD GPUs through amdgpu sysfs; APUs also report the gpu_metrics power split. */
#define AMD_MAX 4
typedef struct {
    char dev[128];
    bool apu;
    int busy, vram, gtt, power, metrics, temp;
    uint64_t vram_total, gtt_total;
    uint32_t ids[10]; /* u vram vramt gtt gttt pw cpu soc gfx t */
} amd_gpu_t;

typedef struct {
    amd_gpu_t g[AMD_MAX];
    size_t n;
} amd_t;

void amd_scan(amd_t *a, registry_t *reg);
void amd_sample(amd_t *a, sample_t *s);
void amd_info(const amd_t *a, buf_t *out);
void amd_free(amd_t *a);

/* pread the whole small file at fd into buf (NUL-terminated); length or -1. */
long pread_small(int fd, char *buf, size_t cap);

#endif

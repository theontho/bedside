/* NVIDIA Management Library through dlopen("libnvidia-ml.so.1") (port of
 * nvml.zig). No process is ever spawned; every symbol is optional except
 * init/count/handle. Linux only: on other systems nvml_load returns NULL. */
#ifndef VITALS_NVML_H
#define VITALS_NVML_H

#include "util.h"

#define NVML_MAX_DEVS 8

/* nvmlProcessInfo_t (v2/v3 layout) and nvmlProcessUtilizationSample_t */
typedef struct {
    unsigned pid;
    unsigned long long used_gpu_memory;
    unsigned gpu_instance_id, compute_instance_id;
} nvml_proc_t;
typedef struct {
    unsigned pid;
    unsigned long long timestamp;
    unsigned sm_util, mem_util, enc_util, dec_util;
} nvml_putil_t;

/* One device reading; has_* says which fields are valid. */
typedef struct {
    bool has_util, has_mem, has_power, has_limit, has_temp, has_sm, has_memclk, has_reasons, has_fan, has_pstate;
    uint32_t util, mem_util, temp, sm_mhz, mem_mhz, fan;
    int32_t pstate;
    uint64_t mem_used, mem_total, reasons;
    double power_w, limit_w;
} nvml_stats_t;

typedef struct nvml nvml_t;

nvml_t *nvml_load(void);
void nvml_free(nvml_t *nv); /* frees our state; the library stays loaded */
size_t nvml_count(const nvml_t *nv);
const char *nvml_name(const nvml_t *nv, size_t i);
/* `slow` also reads the rarely changing, expensive fields (fan, limit, pstate). */
void nvml_read(nvml_t *nv, size_t i, bool slow, nvml_stats_t *s);
/* Processes on device i (compute then graphics); returns the count. */
size_t nvml_processes(nvml_t *nv, size_t i, nvml_proc_t *out, size_t cap);
/* Per-process SM utilization samples since the previous call. */
size_t nvml_process_util(nvml_t *nv, size_t i, nvml_putil_t *out, size_t cap);
/* MADV_PAGEOUT the anonymous mapping that follows libnvidia-ml/libcuda (its
 * .bss, touched once by nvmlInit); returns bytes advised. */
size_t nvml_page_out_init_memory(void);

#endif

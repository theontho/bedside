// macOS helpers for the Go collector: Mach host statistics, IOKit, SMC,
// IOReport and IOHID (private symbols via dlsym), SystemConfiguration.
// Every CF object created here is released here.
#ifndef VG_MACOS_H
#define VG_MACOS_H

#include <stdint.h>

typedef struct {
    uint64_t internal, purgeable, wire, compressor, external, free_, speculative;
    uint64_t swapins, swapouts, pageins;
} vg_vm;

int vg_sysctl_u64(const char *name, uint64_t *out);
int vg_sysctl_str(const char *name, char *buf, int cap);
int vg_cpu_ticks(uint32_t *out, int max_cores);
int vg_vm_stats(vg_vm *out);
int vg_swap(uint64_t *total, uint64_t *used);
int vg_loadavg(double *out);
int64_t vg_boottime(void);
int vg_ifname(uint32_t index, char *buf);
// NET_RT_IFLIST2 into buf; returns bytes or -1; *need gets the size wanted
long vg_iflist2(void *buf, long cap, long *need);
// "wifi:en0\nether:en1\n..." from SystemConfiguration
int vg_sc_ifaces(char *buf, int cap);

// disks: physical IOBlockStorageDriver objects with I/O so far
int vg_disk_scan(uint32_t *objs, char *names, int name_cap, int max);
int vg_disk_stats(uint32_t obj, uint64_t *out3);
void vg_obj_release(uint32_t obj);
uint32_t vg_service(const char *cls);

// battery: flags bit0 sysload, bit1 cap, bit2 ext
int vg_battery(uint32_t obj, int64_t *sysload_mw, int64_t *cur, int64_t *max, int64_t *ext);
int vg_agx_mem(uint32_t obj, int64_t *used, int64_t *alloc);

// SMC
typedef struct { uint32_t conn; } vg_smc;
int vg_smc_open(uint32_t *conn);
void vg_smc_close(uint32_t conn);
int vg_smc_keyinfo(uint32_t conn, uint32_t key, uint32_t *size, uint32_t *type);
int vg_smc_float(uint32_t conn, uint32_t key, uint32_t size, uint32_t type, float *out);

// IOReport: out = cpu, gpu, ane, dram joules over the interval, gpu
// busy/all residency
void *vg_ior_open(void);
void *vg_ior_sample(void *ior);              // returns a sample to keep
int vg_ior_delta(void *ior, void *prev, void *cur, double *out6);
void vg_cf_release(void *cf);
void vg_ior_close(void *ior);

// IOHID temperature sensors: kinds per sensor (0 cpu 1 gpu 2 ssd 3 batt)
void *vg_hid_open(int *n);
int vg_hid_read(void *hid, double *out4); // NaN for none
void vg_hid_close(void *hid);

int vg_thermal_open(int *token);
int vg_thermal_state(int token, uint64_t *st);
void vg_thermal_close(int token);

// process names, NUL-separated; returns count of pids (names may be fewer)
int vg_procs(char **names, int *len);
void vg_free(void *p);

#endif

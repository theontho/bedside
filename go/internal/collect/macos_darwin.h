// macOS helpers for the Go collector: Mach host statistics, IOKit, SMC,
// IOReport and IOHID (private symbols via dlsym), SystemConfiguration.
// Every CF object created here is released here.
#ifndef VG_MACOS_H
#define VG_MACOS_H

#include <stddef.h>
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

// sensors panel
int vg_smc_numeric(uint32_t size, uint32_t type);
int vg_smc_value(uint32_t conn, uint32_t key, uint32_t size, uint32_t type, double *v);
int vg_smc_keyat(uint32_t conn, uint32_t index, uint32_t *key);
uint32_t vg_smc_keycount(uint32_t conn);
// v: 0 Voltage, 1 Amperage, 2 CycleCount, 3 DesignCycleCount9C,
// 4 AvgTimeToEmpty, 5 AvgTimeToFull, 6 IsCharging, 7 FullyCharged,
// 8 Temperature, 9 CurrentCapacity, 10 MaxCapacity, 11 ExternalConnected,
// 12 BatteryData.DesignCapacity, 13 AppleRawMaxCapacity (or
// NominalChargeCapacity), 14 AdapterDetails.Watts
typedef struct {
    uint32_t has;
    int64_t v[15];
} vg_batt;
int vg_battery_details(uint32_t obj, vg_batt *b);

// processes panel
int vg_listpids(int *buf, int cap);
int vg_listpids_need(void);
int vg_rusage(int pid, int flavor, uint64_t *f80);
int vg_kinfo_all(void *buf, size_t *len);
int vg_timebase(uint32_t *num, uint32_t *den);
int vg_proc_name(int pid, char *buf, int cap);
int vg_proc_short(int pid, uint32_t *uid, char *comm17);
long vg_procargs(int pid, char *buf, long cap);

#endif

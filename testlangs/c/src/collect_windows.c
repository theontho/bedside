/* Native Windows collector (modeled on src/collect/windows.rs).
 * Uses Win32 and Native APIs only (no WMI, no PDH, no admin rights). */
#ifdef _WIN32

#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <iphlpapi.h>
#include <netioapi.h>
#include <powrprof.h>
#include <psapi.h>
#include <winioctl.h>

#include <ctype.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>

#include "collect.h"
#include "fs.h"
#include "parse.h"

#define MAX_CORES 1024
#define MAX_DISKS 16
#define MAX_NETS 16
#define RESCAN_NS 60000000000ULL
#define MEDIUM_NS 5000000000ULL
#define LOAD_NS 5000000000ULL
#define NPHASES 5

/* Native API structs matching Windows x64 ABI (no winternl.h version skew). */
typedef LONG (WINAPI *nt_query_sys_info_fn)(ULONG, PVOID, ULONG, PULONG);

typedef struct {
    int64_t idle_time;
    int64_t kernel_time;
    int64_t user_time;
    int64_t dpc_time;
    int64_t interrupt_time;
    uint32_t interrupt_count;
} win_proc_perf_t;

typedef struct {
    uint16_t length;
    uint16_t max_length;
    uint16_t *buffer;
} win_unicode_str_t;

typedef struct {
    uint32_t next_entry_offset;
    uint32_t number_of_threads;
    int64_t working_set_private_size;
    uint32_t hard_fault_count;
    uint32_t number_of_threads_high_watermark;
    uint64_t cycle_time;
    int64_t create_time;
    int64_t user_time;
    int64_t kernel_time;
    win_unicode_str_t image_name;
    int32_t base_priority;
    uintptr_t unique_process_id;
    uintptr_t inherited_from_unique_process_id;
    uint32_t handle_count;
    uint32_t session_id;
    uintptr_t unique_process_key;
    size_t peak_virtual_size;
    size_t virtual_size;
    uint32_t page_fault_count;
    size_t peak_working_set_size;
    size_t working_set_size;
    size_t quota_peak_paged_pool_usage;
    size_t quota_paged_pool_usage;
    size_t quota_peak_non_paged_pool_usage;
    size_t quota_non_paged_pool_usage;
    size_t pagefile_usage;
    size_t peak_pagefile_usage;
    size_t private_page_count;
    int64_t read_operation_count;
    int64_t write_operation_count;
    int64_t other_operation_count;
    int64_t read_transfer_count;
    int64_t write_transfer_count;
    int64_t other_transfer_count;
} win_proc_info_t;

typedef struct {
    int64_t kernel_time;
    int64_t user_time;
    int64_t create_time;
    uint32_t wait_time;
    void *start_address;
    uintptr_t unique_process;
    uintptr_t unique_thread;
    int32_t priority;
    int32_t base_priority;
    uint32_t context_switches;
    uint32_t thread_state;
    uint32_t wait_reason;
} win_thread_info_t;

typedef struct {
    uint32_t number;
    uint32_t max_mhz;
    uint32_t current_mhz;
    uint32_t mhz_limit;
    uint32_t max_idle_state;
    uint32_t current_idle_state;
} win_proc_power_t;

#if defined(__x86_64__) || defined(_M_X64)
_Static_assert(sizeof(win_proc_info_t) == 256, "win_proc_info_t size");
_Static_assert(sizeof(win_thread_info_t) == 80, "win_thread_info_t size");
#endif

#define WIN_SYS_PROC_INFO 5u
#define WIN_SYS_PROC_PERF_INFO 8u
#define WIN_SYS_PAGEFILE_INFO 18u
#define WIN_STATUS_INFO_LENGTH_MISMATCH ((LONG)0xC0000004L)

static nt_query_sys_info_fn get_nt_query(void) {
    static nt_query_sys_info_fn fn;
    static bool done;
    if (!done) {
        HMODULE h = GetModuleHandleA("ntdll.dll");
        if (h) fn = (nt_query_sys_info_fn)(void *)GetProcAddress(h, "NtQuerySystemInformation");
        done = true;
    }
    return fn;
}

typedef struct {
    char name[32];
    HANDLE h;
    uint32_t r_id, w_id, u_id;
    bool has_prev;
    uint64_t prev[4]; /* bytes_read, bytes_written, idle_time, query_time */
} win_disk_t;

typedef struct {
    NET_LUID luid;
    uint32_t index;
    char name[48];
    const char *kind;
    uint32_t rx_id, tx_id, rx_m_id, tx_m_id;
    bool has_prev, seen;
    uint64_t prev_rx, prev_tx;
} win_net_t;

struct collector {
    registry_t *reg;
    uint32_t cpu, usr, sys, load1, load5, load15, run;
    uint32_t mtotal, mavail, mused, mcache, mfree, mwired, mapp;
    uint32_t swused, swtotal, procs, ag[3], cmax, cbusy, mhz;
    bool has_batt;
    uint32_t batt_id, ac_id, batt_min_id;
    uint32_t *core_ids;
    size_t core_cap, ncore_ids, ncores;
    win_proc_perf_t *prev_cpu, *cur_cpu;
    size_t prev_ncpu;
    double *busy;
    uint64_t prev_ns, last_scan, last_medium, last_load;
    bool has_medium, has_load, has_mhz;
    double mhz_last;
    double load[3];
    win_disk_t disks[MAX_DISKS];
    size_t ndisks;
    win_net_t nets[MAX_NETS];
    size_t nnets;
    uint64_t *proc_buf;
    size_t proc_buf_len;
    uint64_t pf_buf[512];
    fs_t *fs;
    char cpu_name[128];
    int64_t boot;
    bool prof_on;
    uint64_t prof_ns[NPHASES];
};

static double kib_per_s(uint64_t delta, double dt) { return (double)delta / 1024.0 / dt; }

static void damp_load(double load[3], double n, double dt) {
    static const double periods[3] = {60.0, 300.0, 900.0};
    for (int i = 0; i < 3; i++) {
        double e = exp(-dt / periods[i]);
        load[i] = load[i] * e + n * (1.0 - e);
    }
}

static void net_sanitize(const char *alias, char *out, size_t cap) {
    size_t n = 0;
    for (const char *p = alias; *p && n + 1 < cap && n < 32; p++) {
        unsigned char c = (unsigned char)*p;
        if (c >= 'A' && c <= 'Z') out[n++] = (char)(c + ('a' - 'A'));
        else if ((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '_' || c == '-') out[n++] = (char)c;
        else if (n > 0 && out[n - 1] != '-') out[n++] = '-';
    }
    while (n > 0 && out[n - 1] == '-') n--;
    if (n == 0) snprintf(out, cap, "if");
    else out[n] = 0;
}

static bool query_disk_perf(HANDLE h, DISK_PERFORMANCE *out) {
    DWORD ret = 0;
    memset(out, 0, sizeof *out);
    return DeviceIoControl(h, IOCTL_DISK_PERFORMANCE, NULL, 0, out, (DWORD)sizeof *out, &ret, NULL) != 0;
}

static void scan_disks(collector_t *c) {
    for (int n = 0; n < MAX_DISKS && c->ndisks < MAX_DISKS; n++) {
        char name[32];
        snprintf(name, sizeof name, "disk%d", n);
        bool exists = false;
        for (size_t i = 0; i < c->ndisks; i++)
            if (!strcmp(c->disks[i].name, name)) exists = true;
        if (exists) continue;
        wchar_t path[64];
        swprintf(path, ARRAY_LEN(path), L"\\\\.\\PhysicalDrive%d", n);
        HANDLE h = CreateFileW(path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
        if (h == INVALID_HANDLE_VALUE) continue;
        DISK_PERFORMANCE dp;
        if (!query_disk_perf(h, &dp)) {
            CloseHandle(h);
            continue;
        }
        win_disk_t *d = &c->disks[c->ndisks++];
        memset(d, 0, sizeof *d);
        snprintf(d->name, sizeof d->name, "%s", name);
        d->h = h;
        d->r_id = reg_addf(c->reg, 1, "d.%s.r", name);
        d->w_id = reg_addf(c->reg, 1, "d.%s.w", name);
        d->u_id = reg_addf(c->reg, 1, "d.%s.u", name);
    }
}

static void scan_nets(collector_t *c) {
    PMIB_IF_TABLE2 tbl = NULL;
    if (GetIfTable2(&tbl) != NO_ERROR || !tbl) return;
    for (ULONG i = 0; i < tbl->NumEntries && c->nnets < MAX_NETS; i++) {
        const MIB_IF_ROW2 *r = &tbl->Table[i];
        bool seen = false;
        for (size_t k = 0; k < c->nnets; k++)
            if (c->nets[k].luid.Value == r->InterfaceLuid.Value) seen = true;
        if (seen) continue;
        char alias[256];
        int al = WideCharToMultiByte(CP_UTF8, 0, r->Alias, -1, alias, (int)sizeof alias, NULL, NULL);
        if (al <= 0) alias[0] = 0;
        char lower[256];
        size_t j = 0;
        for (; alias[j] && j + 1 < sizeof lower; j++) lower[j] = (char)tolower((unsigned char)alias[j]);
        lower[j] = 0;
        bool hw = r->InterfaceAndOperStatusFlags.HardwareInterface != 0;
        bool filt = r->InterfaceAndOperStatusFlags.FilterInterface != 0;
        const char *kind = NULL;
        if (starts_with(lower, "tailscale")) kind = "tailscale";
        else if (!hw || filt) continue;
        else if (r->Type == IF_TYPE_IEEE80211) kind = "wifi";
        else if (r->Type == IF_TYPE_ETHERNET_CSMACD) kind = "ether";
        else continue;
        char base[40], name[48];
        net_sanitize(alias, base, sizeof base);
        snprintf(name, sizeof name, "%s", base);
        for (size_t k = 0; k < c->nnets; k++) {
            if (!strcmp(c->nets[k].name, name)) {
                snprintf(name, sizeof name, "%s-%lu", base, (unsigned long)r->InterfaceIndex);
                break;
            }
        }
        win_net_t *nw = &c->nets[c->nnets++];
        memset(nw, 0, sizeof *nw);
        nw->luid = r->InterfaceLuid;
        nw->index = r->InterfaceIndex;
        snprintf(nw->name, sizeof nw->name, "%s", name);
        nw->kind = kind;
        nw->rx_id = reg_addf(c->reg, 1, "n.%s.rx", name);
        nw->tx_id = reg_addf(c->reg, 1, "n.%s.tx", name);
        nw->rx_m_id = reg_addf(c->reg, 1, "n.%s.rx.m", name);
        nw->tx_m_id = reg_addf(c->reg, 1, "n.%s.tx.m", name);
    }
    FreeMibTable(tbl);
}

static void read_cpu_name(char *out, size_t cap) {
    char raw[256] = {0};
    DWORD sz = sizeof raw - 1;
    DWORD ty = 0;
    if (RegGetValueA(HKEY_LOCAL_MACHINE, "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString",
                     RRF_RT_REG_SZ, &ty, raw, &sz) == ERROR_SUCCESS &&
        raw[0]) {
        clean_cpu_name(raw, out, cap);
    } else {
        snprintf(out, cap, "CPU");
    }
}

collector_t *collector_new(registry_t *reg) {
    collector_t *c = xcalloc(1, sizeof *c);
    c->reg = reg;
    c->cpu = reg_add(reg, "cpu", 10);
    c->usr = reg_add(reg, "cpu.usr", 1);
    c->sys = reg_add(reg, "cpu.sys", 1);
    c->load1 = reg_add(reg, "load1", 100);
    c->load5 = reg_add(reg, "load5", 100);
    c->load15 = reg_add(reg, "load15", 100);
    c->run = reg_add(reg, "procs.run", 1);
    c->mtotal = reg_add(reg, "mem.total", 1);
    c->mavail = reg_add(reg, "mem.avail", 1);
    c->mused = reg_add(reg, "mem.used", 1);
    c->mcache = reg_add(reg, "mem.cache", 1);
    c->mfree = reg_add(reg, "mem.free", 1);
    c->mwired = reg_add(reg, "mem.wired", 1);
    c->mapp = reg_add(reg, "mem.app", 1);
    c->swused = reg_add(reg, "swap.used", 1);
    c->swtotal = reg_add(reg, "swap.total", 1);
    c->procs = reg_add(reg, "procs", 1);
    c->ag[0] = reg_add(reg, "ag.claude", 1);
    c->ag[1] = reg_add(reg, "ag.codex", 1);
    c->ag[2] = reg_add(reg, "ag.node", 1);
    c->cmax = reg_add(reg, "cpu.max", 10);
    c->cbusy = reg_add(reg, "cpu.nbusy", 1);
    c->mhz = reg_add(reg, "cpu.mhz", 1);
    c->fs = fs_new();
    c->boot = now_s() - (int64_t)(GetTickCount64() / 1000ULL);
    read_cpu_name(c->cpu_name, sizeof c->cpu_name);

    SYSTEM_POWER_STATUS ps;
    if (GetSystemPowerStatus(&ps) && ps.BatteryFlag != 128 && ps.BatteryFlag != 255) {
        c->has_batt = true;
        c->batt_id = reg_add(reg, "batt", 1);
        c->ac_id = reg_add(reg, "ac", 1);
        c->batt_min_id = reg_add(reg, "batt.min", 1);
    }

    scan_disks(c);
    c->last_scan = mono_ns();
    return c;
}

void collector_free(collector_t *c) {
    if (!c) return;
    for (size_t i = 0; i < c->ndisks; i++)
        if (c->disks[i].h && c->disks[i].h != INVALID_HANDLE_VALUE) CloseHandle(c->disks[i].h);
    fs_free(c->fs);
    free(c->core_ids);
    free(c->prev_cpu);
    free(c->cur_cpu);
    free(c->busy);
    free(c->proc_buf);
    free(c);
}

static void sample_cpu(collector_t *c, sample_t *s) {
    nt_query_sys_info_fn ntq = get_nt_query();
    if (!ntq) return;
    DWORD n = GetActiveProcessorCount(ALL_PROCESSOR_GROUPS);
    if (n < 1) n = 1;
    if (n > MAX_CORES) n = MAX_CORES;
    if (n > c->core_cap) {
        c->core_cap = n;
        c->core_ids = xrealloc(c->core_ids, n * sizeof *c->core_ids);
        c->prev_cpu = xrealloc(c->prev_cpu, n * sizeof *c->prev_cpu);
        c->cur_cpu = xrealloc(c->cur_cpu, n * sizeof *c->cur_cpu);
        c->busy = xrealloc(c->busy, n * sizeof *c->busy);
    }
    ULONG ret = 0;
    LONG st = ntq(WIN_SYS_PROC_PERF_INFO, c->cur_cpu, (ULONG)(n * sizeof(win_proc_perf_t)), &ret);
    if (st != 0) return;
    size_t got = (size_t)ret / sizeof(win_proc_perf_t);
    if (got > n) got = n;
    while (c->ncore_ids < got) {
        c->core_ids[c->ncore_ids] = reg_addf(c->reg, 1, "c.%zu", c->ncore_ids);
        c->ncore_ids++;
    }
    if (c->prev_ncpu == got && got > 0) {
        uint64_t tot = 0, idle = 0, user = 0;
        size_t nbusy_vals = 0;
        double mx = 0.0;
        int64_t nbusy = 0;
        for (size_t i = 0; i < got; i++) {
            int64_t sdi = c->cur_cpu[i].idle_time - c->prev_cpu[i].idle_time;
            int64_t sdk = c->cur_cpu[i].kernel_time - c->prev_cpu[i].kernel_time;
            int64_t sdu = c->cur_cpu[i].user_time - c->prev_cpu[i].user_time;
            uint64_t di = sdi > 0 ? (uint64_t)sdi : 0;
            uint64_t dk = sdk > 0 ? (uint64_t)sdk : 0;
            uint64_t du = sdu > 0 ? (uint64_t)sdu : 0;
            uint64_t t = dk + du; /* KernelTime includes IdleTime */
            uint64_t id = di < t ? di : t;
            tot += t;
            idle += id;
            user += du;
            if (t > 0) {
                double b = 100.0 * (double)(t - id) / (double)t;
                sample_setf(s, c->core_ids[i], 1, b);
                c->busy[nbusy_vals++] = b;
                if (b > mx) mx = b;
                if (b >= 50.0) nbusy++;
            }
        }
        if (tot > 0) {
            double b = (double)(tot - idle);
            sample_setf(s, c->cpu, 10, 100.0 * b / (double)tot);
            sample_setf(s, c->usr, 1, 100.0 * (double)user / (double)tot);
            double sy = b - (double)user;
            if (sy < 0.0) sy = 0.0;
            sample_setf(s, c->sys, 1, 100.0 * sy / (double)tot);
        }
        if (nbusy_vals > 0) {
            sample_setf(s, c->cmax, 10, mx);
            sample_set(s, c->cbusy, nbusy);
        }
    }
    c->ncores = got;
    c->prev_ncpu = got;
    if (got > 0) memcpy(c->prev_cpu, c->cur_cpu, got * sizeof(win_proc_perf_t));
}

static void sample_procs(collector_t *c, sample_t *s, double dt) {
    nt_query_sys_info_fn ntq = get_nt_query();
    if (!ntq) return;
    if (c->proc_buf_len == 0) {
        c->proc_buf_len = 64 * 1024;
        c->proc_buf = xcalloc(c->proc_buf_len, sizeof(uint64_t));
    }
    bool ok = false;
    for (int attempt = 0; attempt < 5; attempt++) {
        ULONG ret = 0;
        LONG st = ntq(WIN_SYS_PROC_INFO, c->proc_buf, (ULONG)(c->proc_buf_len * sizeof(uint64_t)), &ret);
        if (st == WIN_STATUS_INFO_LENGTH_MISMATCH) {
            size_t want_bytes = ret > c->proc_buf_len * 8 ? (size_t)ret : c->proc_buf_len * 8;
            size_t new_len = ((want_bytes * 5 / 4) + 7) / 8;
            c->proc_buf = xrealloc(c->proc_buf, new_len * sizeof(uint64_t));
            c->proc_buf_len = new_len;
            continue;
        }
        ok = (st == 0);
        break;
    }
    if (!ok) return;

    const uint8_t *base = (const uint8_t *)c->proc_buf;
    size_t total = c->proc_buf_len * sizeof(uint64_t);
    size_t off = 0;
    int64_t nprocs = 0;
    uint32_t runnable = 0;
    int64_t ag[3] = {0, 0, 0};

    for (;;) {
        if (off + sizeof(win_proc_info_t) > total) break;
        const win_proc_info_t *e = (const win_proc_info_t *)(base + off);
        if (e->unique_process_id != 0) {
            nprocs++;
            if (e->image_name.buffer && e->image_name.length > 0) {
                char nm[128];
                int nl = WideCharToMultiByte(CP_UTF8, 0, e->image_name.buffer, e->image_name.length / 2, nm,
                                             (int)sizeof nm - 1, NULL, NULL);
                if (nl > 0) {
                    nm[nl] = 0;
                    for (int i = 0; i < nl; i++) nm[i] = (char)tolower((unsigned char)nm[i]);
                    if (nl > 4 && !strcmp(nm + nl - 4, ".exe")) nm[nl - 4] = 0;
                    int k = agent_kind(nm);
                    if (k >= 0 && k < 3) ag[k]++;
                }
            }
            size_t nth = e->number_of_threads;
            size_t t0 = off + sizeof(win_proc_info_t);
            if (t0 + nth * sizeof(win_thread_info_t) <= total) {
                for (size_t k = 0; k < nth; k++) {
                    const win_thread_info_t *th = (const win_thread_info_t *)(base + t0 + k * sizeof(win_thread_info_t));
                    if (th->thread_state == 1 || th->thread_state == 2 || th->thread_state == 7) runnable++;
                }
            }
        }
        if (e->next_entry_offset == 0) break;
        off += e->next_entry_offset;
    }

    if (c->proc_buf_len > (4u << 20)) {
        free(c->proc_buf);
        c->proc_buf = NULL;
        c->proc_buf_len = 0;
    }

    sample_set(s, c->procs, nprocs);
    sample_set(s, c->run, (int64_t)runnable);
    for (int i = 0; i < 3; i++) sample_set(s, c->ag[i], ag[i]);
    double r = (double)runnable;
    if (!c->has_load) {
        c->load[0] = c->load[1] = c->load[2] = r;
        c->has_load = true;
    } else if (dt > 0.0) {
        damp_load(c->load, r, dt);
    }
}

static int64_t to_mib(uint64_t b) { return (int64_t)((b + (1ULL << 19)) >> 20); }

static void sample_mem(collector_t *c, sample_t *s) {
    MEMORYSTATUSEX m;
    memset(&m, 0, sizeof m);
    m.dwLength = sizeof m;
    PERFORMANCE_INFORMATION pi;
    memset(&pi, 0, sizeof pi);
    pi.cb = sizeof pi;
    bool ok = GlobalMemoryStatusEx(&m) != 0;
    bool ok_pi = GetPerformanceInfo(&pi, pi.cb) != 0;
    if (ok) {
        uint64_t used = m.ullTotalPhys > m.ullAvailPhys ? m.ullTotalPhys - m.ullAvailPhys : 0;
        sample_set(s, c->mtotal, to_mib(m.ullTotalPhys));
        sample_set(s, c->mavail, to_mib(m.ullAvailPhys));
        sample_set(s, c->mused, to_mib(used));
        if (ok_pi) {
            uint64_t page = (uint64_t)pi.PageSize;
            uint64_t wired = (uint64_t)pi.KernelNonpaged * page;
            uint64_t cache = (uint64_t)pi.SystemCache * page;
            sample_set(s, c->mwired, to_mib(wired));
            sample_set(s, c->mcache, to_mib(cache));
            sample_set(s, c->mfree, to_mib(m.ullAvailPhys > cache ? m.ullAvailPhys - cache : 0));
            sample_set(s, c->mapp, to_mib(used > wired ? used - wired : 0));
        }
    }
    nt_query_sys_info_fn ntq = get_nt_query();
    if (ntq) {
        ULONG ret = 0;
        if (ntq(WIN_SYS_PAGEFILE_INFO, c->pf_buf, (ULONG)sizeof c->pf_buf, &ret) == 0) {
            const uint8_t *base = (const uint8_t *)c->pf_buf;
            uint64_t sw_tot = 0, sw_used = 0;
            size_t off = 0;
            while (off + 16 <= ret) {
                uint32_t f[4];
                memcpy(f, base + off, 16);
                sw_tot += (uint64_t)f[1] * 4096ULL;
                sw_used += (uint64_t)f[2] * 4096ULL;
                if (f[0] == 0) break;
                off += f[0];
            }
            sample_set(s, c->swtotal, to_mib(sw_tot));
            sample_set(s, c->swused, to_mib(sw_used));
        }
    }
}

static void sample_disks(collector_t *c, sample_t *s, double dt) {
    for (size_t i = 0; i < c->ndisks; i++) {
        win_disk_t *d = &c->disks[i];
        DISK_PERFORMANCE dp;
        if (!query_disk_perf(d->h, &dp)) continue;
        uint64_t cur[4] = {(uint64_t)dp.BytesRead.QuadPart, (uint64_t)dp.BytesWritten.QuadPart,
                           (uint64_t)dp.IdleTime.QuadPart, (uint64_t)dp.QueryTime.QuadPart};
        if (d->has_prev && dt > 0.0) {
            uint64_t dr = cur[0] >= d->prev[0] ? cur[0] - d->prev[0] : 0;
            uint64_t dw = cur[1] >= d->prev[1] ? cur[1] - d->prev[1] : 0;
            sample_setf(s, d->r_id, 1, kib_per_s(dr, dt));
            sample_setf(s, d->w_id, 1, kib_per_s(dw, dt));
            uint64_t q = cur[3] >= d->prev[3] ? cur[3] - d->prev[3] : 0;
            if (q > 0) {
                uint64_t id = cur[2] >= d->prev[2] ? cur[2] - d->prev[2] : 0;
                if (id > q) id = q;
                sample_setf(s, d->u_id, 1, 100.0 * (double)(q - id) / (double)q);
            }
        }
        memcpy(d->prev, cur, sizeof cur);
        d->has_prev = true;
    }
}

static void sample_nets(collector_t *c, sample_t *s, double dt, bool rescan) {
    if (rescan) scan_nets(c);
    for (size_t i = 0; i < c->nnets; i++) {
        win_net_t *nw = &c->nets[i];
        MIB_IF_ROW2 row;
        memset(&row, 0, sizeof row);
        row.InterfaceLuid = nw->luid;
        nw->seen = (GetIfEntry2(&row) == NO_ERROR);
        if (!nw->seen) {
            nw->has_prev = false;
            continue;
        }
        uint64_t rx = row.InOctets, tx = row.OutOctets;
        if (nw->has_prev && dt > 0.0) {
            uint64_t drx = rx >= nw->prev_rx ? rx - nw->prev_rx : 0;
            uint64_t dtx = tx >= nw->prev_tx ? tx - nw->prev_tx : 0;
            sample_setf(s, nw->rx_id, 1, kib_per_s(drx, dt));
            sample_setf(s, nw->tx_id, 1, kib_per_s(dtx, dt));
        }
        sample_set(s, nw->rx_m_id, (int64_t)(rx >> 20));
        sample_set(s, nw->tx_m_id, (int64_t)(tx >> 20));
        nw->prev_rx = rx;
        nw->prev_tx = tx;
        nw->has_prev = true;
    }
}

static bool query_cpu_mhz(size_t ncores, double *out) {
    if (ncores < 1) ncores = 1;
    if (ncores > MAX_CORES) ncores = MAX_CORES;
    win_proc_power_t *v = xcalloc(ncores, sizeof *v);
    ULONG sz = (ULONG)(ncores * sizeof *v);
    LONG st = CallNtPowerInformation(ProcessorInformation, NULL, 0, v, sz);
    double sum = 0.0;
    size_t k = 0;
    if (st == 0) {
        for (size_t i = 0; i < ncores; i++) {
            if (v[i].current_mhz > 0) {
                sum += (double)v[i].current_mhz;
                k++;
            }
        }
    }
    free(v);
    if (k == 0) return false;
    *out = sum / (double)k;
    return true;
}

static void sample_battery(collector_t *c, sample_t *s) {
    if (!c->has_batt) return;
    SYSTEM_POWER_STATUS ps;
    if (!GetSystemPowerStatus(&ps)) return;
    if (ps.BatteryLifePercent <= 100) sample_set(s, c->batt_id, ps.BatteryLifePercent);
    if (ps.ACLineStatus <= 1) sample_set(s, c->ac_id, ps.ACLineStatus);
    if (ps.BatteryLifeTime != UINT32_MAX && ps.ACLineStatus == 0)
        sample_set(s, c->batt_min_id, (int64_t)(ps.BatteryLifeTime / 60));
}

int collector_sample(collector_t *c, sample_t *s) {
    uint64_t now_ns = mono_ns();
    uint64_t t0 = c->prof_on ? now_ns : 0;
    bool rescan = now_ns - c->last_scan >= RESCAN_NS;
    if (rescan) {
        scan_disks(c);
        c->last_scan = now_ns;
    }
    double dt = c->prev_ns != 0 ? (double)(now_ns - c->prev_ns) / 1e9 : 0.0;

    sample_cpu(c, s);
    if (c->prof_on) {
        uint64_t t1 = mono_ns();
        c->prof_ns[0] += t1 - t0;
        t0 = t1;
    }

    if (!c->has_load || now_ns - c->last_load >= LOAD_NS) {
        double ldt = c->has_load ? (double)(now_ns - c->last_load) / 1e9 : 0.0;
        c->last_load = now_ns;
        sample_procs(c, s, ldt);
    }
    if (c->has_load) {
        sample_setf(s, c->load1, 100, c->load[0]);
        sample_setf(s, c->load5, 100, c->load[1]);
        sample_setf(s, c->load15, 100, c->load[2]);
    }
    if (c->prof_on) {
        uint64_t t1 = mono_ns();
        c->prof_ns[1] += t1 - t0;
        t0 = t1;
    }

    sample_mem(c, s);
    if (c->prof_on) {
        uint64_t t1 = mono_ns();
        c->prof_ns[2] += t1 - t0;
        t0 = t1;
    }

    sample_disks(c, s, dt);
    sample_nets(c, s, dt, rescan || c->prev_ns == 0);
    if (c->prof_on) {
        uint64_t t1 = mono_ns();
        c->prof_ns[3] += t1 - t0;
        t0 = t1;
    }

    if (!c->has_medium || now_ns - c->last_medium >= MEDIUM_NS) {
        c->has_medium = true;
        c->last_medium = now_ns;
        c->has_mhz = query_cpu_mhz(c->ncores ? c->ncores : 1, &c->mhz_last);
    }
    if (c->has_mhz) sample_setf(s, c->mhz, 1, c->mhz_last);
    sample_battery(c, s);
    fs_sample(c->fs, c->reg, s, now_ns);
    if (c->prof_on) c->prof_ns[4] += mono_ns() - t0;

    c->prev_ns = now_ns;
    return 0;
}

static bool ipv4_for_index(uint32_t if_index, char *out, size_t cap) {
    ULONG sz = 16384;
    PIP_ADAPTER_ADDRESSES addrs = xmalloc(sz);
    ULONG rc = GetAdaptersAddresses(AF_INET, GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                                    NULL, addrs, &sz);
    if (rc == ERROR_BUFFER_OVERFLOW) {
        addrs = xrealloc(addrs, sz);
        rc = GetAdaptersAddresses(AF_INET, GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER,
                                  NULL, addrs, &sz);
    }
    bool found = false;
    if (rc == NO_ERROR) {
        for (PIP_ADAPTER_ADDRESSES a = addrs; a && !found; a = a->Next) {
            if (a->IfIndex != if_index) continue;
            for (PIP_ADAPTER_UNICAST_ADDRESS u = a->FirstUnicastAddress; u; u = u->Next) {
                if (!u->Address.lpSockaddr || u->Address.lpSockaddr->sa_family != AF_INET) continue;
                const struct sockaddr_in *sin = (const struct sockaddr_in *)(const void *)u->Address.lpSockaddr;
                if (inet_ntop(AF_INET, &sin->sin_addr, out, (socklen_t)cap)) {
                    found = true;
                    break;
                }
            }
        }
    }
    free(addrs);
    return found;
}

void collector_info(collector_t *c, buf_t *out) {
    buf_cstr(out, "os=windows\n");
    fs_info(c->fs, out);
    buf_printf(out, "cpu=%s\ncores=%zu\nboot=%lld\n", c->cpu_name, c->ncores ? c->ncores : 1, (long long)c->boot);
    for (size_t i = 0; i < c->nnets; i++) {
        if (!c->nets[i].seen) continue;
        buf_printf(out, "if.%s=%s\n", c->nets[i].name, c->nets[i].kind);
        char ip[64];
        if (ipv4_for_index(c->nets[i].index, ip, sizeof ip)) buf_printf(out, "addr.%s=%s\n", c->nets[i].name, ip);
    }
}

void collector_sensor_list(collector_t *c, buf_t *out, const sample_t *s) {
    (void)c;
    (void)out;
    (void)s;
}

void collector_profile(collector_t *c, bool enable, size_t n) {
    static const char *const names[NPHASES] = {"cpu", "procs", "mem", "disk+net", "other"};
    if (enable) {
        c->prof_on = true;
        memset(c->prof_ns, 0, sizeof c->prof_ns);
        return;
    }
    if (c->prof_on && n > 0) {
        out_str("  phases:");
        for (int i = 0; i < NPHASES; i++)
            out_printf(" %s=%llu", names[i], (unsigned long long)(c->prof_ns[i] / n / 1000ULL));
        out_str(" us\n");
    }
    c->prof_on = false;
}

#endif /* _WIN32 */

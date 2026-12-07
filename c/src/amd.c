/* AMD GPUs through amdgpu sysfs (port of the AMD part of collect_linux.zig):
 * a<i>.u/.vram/.vramt/.gtt/.gttt/.pw/.t, and on APUs the gpu_metrics v2
 * power split p.apu, p.apu.cpu, p.apu.soc, p.apu.gfx. */
#ifdef __linux__
#include <fcntl.h>
#include <string.h>
#include <unistd.h>

#include "collect_linux.h"
#include "parse.h"

static int open_ro(const char *p) { return open(p, O_RDONLY | O_CLOEXEC); }

static bool read_u64_fd(int fd, uint64_t *v) {
    char b[64];
    long n = pread_small(fd, b, sizeof b);
    if (n < 0) return false;
    size_t s = 0, e = (size_t)n;
    while (s < e && (b[s] == ' ' || b[s] == '\n')) s++;
    while (e > s && (b[e - 1] == ' ' || b[e - 1] == '\n')) e--;
    return parse_u64(b + s, e - s, v);
}

static bool read_i64_fd(int fd, int64_t *v) {
    char b[64];
    long n = pread_small(fd, b, sizeof b);
    return n >= 0 && parse_i64(b, (size_t)n, v);
}

void amd_scan(amd_t *a, registry_t *reg) {
    if (a->n > 0) return;
    strv_t cards = {0};
    if (list_dir("/sys/class/drm", &cards)) return;
    for (size_t ci = 0; ci < cards.n; ci++) {
        const char *card = cards.v[ci];
        if (!starts_with(card, "card") || strchr(card, '-')) continue;
        if (a->n == AMD_MAX) break;
        char p[512], vb[64];
        snprintf(p, sizeof p, "/sys/class/drm/%s/device/vendor", card);
        const char *vendor = read_small(p, vb, sizeof vb);
        if (!vendor || strcmp(vendor, "0x1002") != 0) continue;
        amd_gpu_t *g = &a->g[a->n];
        memset(g, 0, sizeof *g);
        g->busy = g->vram = g->gtt = g->power = g->metrics = g->temp = -1;
        snprintf(g->dev, sizeof g->dev, "/sys/class/drm/%s/device", card);
        const char *dev = g->dev;
        snprintf(p, sizeof p, "%s/gpu_busy_percent", dev);
        g->busy = open_ro(p);
        snprintf(p, sizeof p, "%s/mem_info_vram_used", dev);
        g->vram = open_ro(p);
        snprintf(p, sizeof p, "%s/mem_info_gtt_used", dev);
        g->gtt = open_ro(p);
        snprintf(p, sizeof p, "%s/gpu_metrics", dev);
        g->metrics = open_ro(p);
        const char *s;
        snprintf(p, sizeof p, "%s/mem_info_vram_total", dev);
        if ((s = read_small(p, vb, sizeof vb)) && !parse_u64(s, strlen(s), &g->vram_total)) g->vram_total = 0;
        snprintf(p, sizeof p, "%s/mem_info_gtt_total", dev);
        if ((s = read_small(p, vb, sizeof vb)) && !parse_u64(s, strlen(s), &g->gtt_total)) g->gtt_total = 0;
        g->apu = g->vram_total <= ((uint64_t)2 << 30);
        /* hwmon power + temp (the first hwmon entry) */
        char hdir[300];
        snprintf(hdir, sizeof hdir, "%s/hwmon", dev);
        strv_t hw = {0};
        if (list_dir(hdir, &hw) == 0 && hw.n > 0) {
            snprintf(p, sizeof p, "%s/%s/power1_average", hdir, hw.v[0]);
            g->power = open_ro(p);
            if (g->power < 0) {
                snprintf(p, sizeof p, "%s/%s/power1_input", hdir, hw.v[0]);
                g->power = open_ro(p);
            }
            snprintf(p, sizeof p, "%s/%s/temp1_input", hdir, hw.v[0]);
            g->temp = open_ro(p);
        }
        strv_free(&hw);
        size_t i = a->n;
        static const char *names[10] = {"u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"};
        for (int k = 0; k < 10; k++) {
            if (!names[k][0]) continue;
            g->ids[k] = reg_addf(reg, k == 5 ? 10 : 1, "a%zu.%s", i, names[k]);
        }
        if (g->apu) {
            /* on an APU the package power replaces a<i>.pw */
            g->ids[5] = reg_add(reg, "p.apu", 10);
            g->ids[6] = reg_add(reg, "p.apu.cpu", 10);
            g->ids[7] = reg_add(reg, "p.apu.soc", 10);
            g->ids[8] = reg_add(reg, "p.apu.gfx", 10);
        }
        a->n++;
    }
    strv_free(&cards);
}

static int64_t mib(uint64_t b) { return (int64_t)(b >> 20); }

void amd_sample(amd_t *a, sample_t *s) {
    for (size_t i = 0; i < a->n; i++) {
        amd_gpu_t *g = &a->g[i];
        uint64_t v;
        int64_t sv;
        if (g->busy >= 0 && read_u64_fd(g->busy, &v)) sample_set(s, g->ids[0], v > INT64_MAX ? INT64_MAX : (int64_t)v);
        if (g->vram >= 0 && read_u64_fd(g->vram, &v)) sample_set(s, g->ids[1], mib(v));
        sample_set(s, g->ids[2], mib(g->vram_total));
        if (g->gtt >= 0 && read_u64_fd(g->gtt, &v)) sample_set(s, g->ids[3], mib(v));
        sample_set(s, g->ids[4], mib(g->gtt_total));
        if (g->temp >= 0 && read_i64_fd(g->temp, &sv)) sample_set(s, g->ids[9], div_floor(sat_add(sv, 500), 1000));
        bool has_pw = false;
        double pw = 0;
        if (g->power >= 0 && read_u64_fd(g->power, &v)) {
            has_pw = true;
            pw = (double)v / 1e6;
        }
        if (g->apu && g->metrics >= 0) {
            char mb[512];
            long n = pread_small(g->metrics, mb, sizeof mb);
            apu_split_t sp;
            if (n > 0 && parse_gpu_metrics_v2((const uint8_t *)mb, (size_t)n, &sp)) {
                if (sp.has_socket) {
                    pw = sp.socket;
                    has_pw = true;
                }
                sample_setf(s, g->ids[6], 10, sp.cpu);
                if (sp.has_gfx) {
                    sample_setf(s, g->ids[8], 10, sp.gfx);
                    sample_setf(s, g->ids[7], 10, sp.soc - sp.gfx > 0 ? sp.soc - sp.gfx : 0);
                } else {
                    sample_setf(s, g->ids[7], 10, sp.soc);
                }
            }
        }
        if (has_pw) sample_setf(s, g->ids[5], 10, pw);
    }
}

void amd_info(const amd_t *a, buf_t *out) {
    for (size_t i = 0; i < a->n; i++)
        buf_printf(out, "gpu.a%zu=%s\n", i, a->g[i].apu ? "Radeon (integrated)" : "Radeon");
}

void amd_free(amd_t *a) {
    for (size_t i = 0; i < a->n; i++) {
        int *fds[] = {&a->g[i].busy, &a->g[i].vram, &a->g[i].gtt, &a->g[i].power, &a->g[i].metrics, &a->g[i].temp};
        for (size_t k = 0; k < ARRAY_LEN(fds); k++)
            if (*fds[k] >= 0) close(*fds[k]);
    }
    a->n = 0;
}
#endif

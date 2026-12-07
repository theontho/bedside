#include "energy.h"

#include <string.h>

bool is_gpu_power(const char *n) {
    size_t len = strlen(n);
    if (len < 5 || !(n[0] == 'g' || n[0] == 'a') || !(n[1] >= '0' && n[1] <= '9')) return false;
    return ends_with(n, ".pw");
}

bool energy_wall(look_fn look, void *ctx, char *const *names, size_t nnames, eparams_t p, double *w, method_t *m) {
    double v;
    if (look(ctx, "p.wall", &v)) {
        *w = v;
        *m = M_PLUG;
        return true;
    }
    if (look(ctx, "p.sys", &v)) {
        *w = v;
        *m = M_SYSTEM;
        return true;
    }
    bool have = false;
    double parts = 0;
    if (look(ctx, "p.apu", &v)) {
        parts = v;
        have = true;
    } else if (look(ctx, "p.cpu", &v)) {
        parts = v;
        have = true;
        double x;
        if (look(ctx, "p.gpu", &x)) parts += x;
        if (look(ctx, "p.ane", &x)) parts += x;
        if (look(ctx, "p.dram", &x)) parts += x;
    } else {
        if (look(ctx, "p.pkg", &v)) {
            parts = v;
            have = true;
        }
        for (size_t i = 0; i < nnames; i++) {
            if (!is_gpu_power(names[i])) continue;
            if (look(ctx, names[i], &v)) {
                parts += v;
                have = true;
            }
        }
    }
    if (!have) return false;
    double eff = p.psu_efficiency > 0.1 ? p.psu_efficiency : 0.1;
    *w = (parts + p.baseline_watts) / eff;
    *m = M_ESTIMATE;
    return true;
}

size_t energy_inputs(char *const *names, size_t n, const char **out) {
    static const char *fixed[] = {"p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg"};
    size_t k = 0;
    for (size_t i = 0; i < n; i++) {
        bool want = is_gpu_power(names[i]);
        for (size_t f = 0; f < ARRAY_LEN(fixed); f++) want = want || !strcmp(names[i], fixed[f]);
        if (want) out[k++] = names[i];
    }
    return k;
}

const char *method_text(method_t m) {
    switch (m) {
    case M_PLUG: return "measured at the wall (smart plug)";
    case M_SYSTEM: return "whole machine (battery controller)";
    default: return "estimated: (measured parts + baseline) / PSU efficiency";
    }
}

const char *method_tag(method_t m) {
    switch (m) {
    case M_PLUG: return "plug";
    case M_SYSTEM: return "system";
    default: return "estimate";
    }
}

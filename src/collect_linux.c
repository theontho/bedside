/* placeholder Linux collector (replaced by the real one) */
#ifdef __linux__
#include <stdlib.h>

#include "collect.h"

struct collector {
    registry_t *reg;
    uint32_t load1;
};

collector_t *collector_new(registry_t *reg) {
    collector_t *c = xcalloc(1, sizeof *c);
    c->reg = reg;
    c->load1 = reg_add(reg, "load1", 100);
    return c;
}
void collector_free(collector_t *c) { free(c); }
int collector_sample(collector_t *c, sample_t *s) {
    double l[3];
    if (getloadavg(l, 3) == 3) sample_setf(s, c->load1, 100, l[0]);
    return 0;
}
void collector_info(collector_t *c, buf_t *out) {
    (void)c;
    buf_cstr(out, "os=linux\n");
}
void collector_profile(collector_t *c, bool enable, size_t n) {
    (void)c;
    (void)enable;
    (void)n;
}
#endif

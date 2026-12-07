#include "jobs.h"

#include <stdlib.h>
#include <string.h>

/* civil from days (Howard Hinnant) */
static void civil(int64_t days, int64_t *y, unsigned *m, unsigned *d) {
    days += 719468;
    int64_t era = (days >= 0 ? days : days - 146096) / 146097;
    unsigned doe = (unsigned)(days - era * 146097);
    unsigned yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    int64_t yy = (int64_t)yoe + era * 400;
    unsigned doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    unsigned mp = (5 * doy + 2) / 153;
    *d = doy - (153 * mp + 2) / 5 + 1;
    *m = mp < 10 ? mp + 3 : mp - 9;
    *y = yy + (*m <= 2);
}

void month_name(int64_t ts, char buf[8]) {
    /* 0 .. the end of year 9999 (a client's `since` can be anything) */
    if (ts < 0) ts = 0;
    if (ts > INT64_C(253402300799)) ts = INT64_C(253402300799);
    int64_t y;
    unsigned m, d;
    civil(ts / 86400, &y, &m, &d);
    if (y > 9999) y = 9999;
    char tmp[32]; /* gcc's -Wformat-truncation cannot see the ranges */
    snprintf(tmp, sizeof tmp, "%04d-%02u", (int)y, m);
    memcpy(buf, tmp, 7);
    buf[7] = 0;
}

static int cmp_str(const void *a, const void *b) { return strcmp(*(char *const *)a, *(char *const *)b); }

void append_summaries(const char *dir, int64_t since, buf_t *out) {
    strv_t names = {0};
    list_dir(dir, &names);
    /* Zig iterates in directory order; sorting only makes ours stable */
    qsort(names.v, names.n, sizeof *names.v, cmp_str);
    char since_month[8];
    month_name(since, since_month);
    bool first = true;
    buf_t data = {0};
    for (size_t i = 0; i < names.n; i++) {
        const char *name = names.v[i];
        if (strlen(name) != 13 || !ends_with(name, ".jsonl")) continue;
        if (strncmp(name, since_month, 7) < 0) continue;
        char p[1100];
        snprintf(p, sizeof p, "%s/%s", dir, name);
        if (read_file(p, (size_t)256 << 20, &data)) continue;
        size_t pos = 0;
        while (pos <= data.len) {
            size_t e = pos;
            while (e < data.len && data.p[e] != '\n') e++;
            const char *line = (const char *)data.p + pos;
            size_t len = e - pos;
            pos = e + 1;
            if (len < 2 || line[0] != '{' || line[len - 1] != '}') continue;
            const char *k = memmem(line, len, "\"end\":", 6);
            if (!k) continue;
            const char *q = k + 6, *qe = q;
            while (qe < line + len && ((*qe >= '0' && *qe <= '9') || *qe == '-')) qe++;
            if (qe == q) continue;
            char num[32];
            size_t nl = (size_t)(qe - q);
            if (nl >= sizeof num) continue;
            memcpy(num, q, nl);
            num[nl] = 0;
            char *endp;
            long long end = strtoll(num, &endp, 10);
            if (*endp) continue;
            if (end < since) continue;
            if (!first) buf_byte(out, ',');
            first = false;
            buf_bytes(out, line, len);
        }
    }
    buf_free(&data);
    strv_free(&names);
}

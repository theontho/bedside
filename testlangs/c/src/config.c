#include "config.h"

#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void set(char **dst, const char *v) {
    free(*dst);
    *dst = xstrdup(v);
}

static char *expand(const char *p) {
    if (starts_with(p, "~/")) return home_path(p + 2);
    return xstrdup(p);
}

void config_defaults(config_t *c) {
    memset(c, 0, sizeof *c);
    c->interval = IS_MACOS ? 2 : 1;
    c->fsync_seconds = 5;
    c->currency = xstrdup("$");
    c->baseline_watts = 30;
    c->psu_efficiency = 0.9;
    c->tiers = tiers_default();
    c->jobs_retention = 180LL * 86400;
    c->plug.kind = xstrdup("");
    c->plug.url = xstrdup("");
    c->plug.interval = 10;
    c->jobs = true;
    c->mouse = true;
    c->proc_args = xstrdup("local");
    c->style = xstrdup("btop");
    c->mem_graphs = xstrdup("merged");
    c->btop_theme = xstrdup("");
    c->cache_ttl = 900;
}

void config_free(config_t *c) {
    free(c->data_dir);
    free(c->socket);
    free(c->currency);
    strv_free(&c->listen);
    for (size_t i = 0; i < c->nhosts; i++) {
        free(c->hosts[i].name);
        free(c->hosts[i].addr);
    }
    free(c->hosts);
    free(c->plug.kind);
    free(c->plug.url);
    free(c->agent_coord_dir);
    free(c->cgroup_root);
    free(c->style);
    free(c->proc_args);
    free(c->mem_graphs);
    free(c->btop_theme);
    memset(c, 0, sizeof *c);
}

char *default_socket(const char *data_dir) {
#ifdef _WIN32
    (void)data_dir;
    const char *u = getenv("USERNAME");
    return xasprintf("\\\\.\\pipe\\vitals-c-%s", (u && *u) ? u : "default");
#else
    const char *x = getenv("XDG_RUNTIME_DIR");
    if (x) return xasprintf("%s/vitals-c.sock", x);
    return xasprintf("%s/sock", data_dir);
#endif
}

/* trim in place; returns start */
static char *trim(char *s, const char *chars) {
    while (*s && strchr(chars, *s)) s++;
    size_t n = strlen(s);
    while (n > 0 && strchr(chars, s[n - 1])) s[--n] = 0;
    return s;
}

static char *unquote(char *v) {
    size_t n = strlen(v);
    if (n >= 2 && (v[0] == '"' || v[0] == '\'') && v[n - 1] == v[0]) {
        v[n - 1] = 0;
        return v + 1;
    }
    return v;
}

static void strip_comment(char *line) {
    char in_str = 0;
    for (char *p = line; *p; p++) {
        if (in_str) {
            if (*p == in_str) in_str = 0;
        } else if (*p == '"' || *p == '\'') {
            in_str = *p;
        } else if (*p == '#') {
            *p = 0;
            return;
        }
    }
}

static bool num(const char *v, double *out) {
    char *end;
    errno = 0;
    double d = strtod(v, &end);
    if (end == v || *end || errno) return false;
    *out = d;
    return true;
}

/* config.toU32: a config number as u32 in [lo, hi]; NaN is lo, and huge
 * values saturate */
static uint32_t to_u32(double d, uint32_t lo, uint32_t hi) {
    if (!(d >= (double)lo)) return lo;
    if (d >= (double)hi) return hi;
    return (uint32_t)d;
}

static void parse_array(strv_t *out, char *v) {
    strv_free(out);
    char *inner = trim(v, " []");
    char *save = NULL;
    for (char *item = strtok_r(inner, ",", &save); item; item = strtok_r(NULL, ",", &save)) {
        char *t = unquote(trim(item, " "));
        if (*t) strv_push(out, t);
    }
}

/* std.fmt.parseInt(i64, v, 10): an optional sign, decimal digits with
 * single underscores between them; false when malformed or out of range. */
static bool parse_i64(const char *v, int64_t *out) {
    bool neg = *v == '-';
    if (*v == '-' || *v == '+') v++;
    if (!*v || *v == '_') return false;
    uint64_t lim = neg ? (uint64_t)INT64_MAX + 1 : (uint64_t)INT64_MAX, n = 0;
    for (; *v; v++) {
        if (*v == '_') {
            if (!v[1] || v[1] == '_') return false;
            continue;
        }
        if (*v < '0' || *v > '9') return false;
        unsigned dgt = (unsigned)(*v - '0');
        if (n > (lim - dgt) / 10) return false;
        n = n * 10 + dgt;
    }
    *out = neg ? (int64_t)(0 - n) : (int64_t)n;
    return true;
}

static int duration(const char *v, int64_t *out) {
    /* a bare number in the retention section means days */
    int64_t d, n;
    if (parse_i64(v, &n)) {
        if (n > INT64_MAX / 86400 || n < INT64_MIN / 86400) return -1;
        d = n * 86400;
    } else {
        d = parse_duration(v);
        if (d < 0) return -1;
    }
    /* `now - retention` must not overflow */
    const int64_t sane = INT64_C(1) << 62;
    *out = d < 0 ? 0 : d > sane ? sane : d;
    return 0;
}

int config_apply(config_t *c, const char *text) {
    char *copy = xstrdup(text);
    char section[256] = "";
    host_t *hosts = NULL;
    size_t nhosts = 0;
    int lineno = 0, rc = 0;
    char *save = NULL;
    char *p = copy;
    for (;;) {
        char *nl = strchr(p, '\n');
        if (nl) *nl = 0;
        lineno++;
        char *raw = p;
        strip_comment(raw);
        char *line = trim(raw, " \t\r");
        if (*line == 0) goto next;
        if (line[0] == '[') {
            snprintf(section, sizeof section, "%s", trim(line, " []"));
            goto next;
        }
        char *eq = strchr(line, '=');
        if (!eq) {
            eprint("vitals: config line %d: expected key = value\n", lineno);
            rc = -1;
            break;
        }
        *eq = 0;
        char *key = unquote(trim(line, " \t"));
        char *val_raw = trim(eq + 1, " \t");
        char valbuf[1024];
        snprintf(valbuf, sizeof valbuf, "%s", val_raw);
        char *val = unquote(valbuf);
        double d;
#define K(x) (strcmp(key, x) == 0)
#define NUM()                                     \
    do {                                          \
        if (!num(val, &d)) {                      \
            rc = -1;                              \
            goto done;                            \
        }                                         \
    } while (0)
        if (!section[0] || !strcmp(section, "power")) {
            if (K("data_dir") || K("dir")) {
                free(c->data_dir);
                c->data_dir = expand(val);
            } else if (K("interval")) {
                NUM();
                c->interval = to_u32(d, 1, 3600);
            } else if (K("fsync_seconds")) {
                NUM();
                c->fsync_seconds = to_u32(d, 1, UINT32_MAX);
            } else if (K("price_per_kwh")) {
                NUM();
                c->has_price = true;
                c->price_per_kwh = d;
            } else if (K("currency")) set(&c->currency, val);
            else if (K("baseline_watts")) {
                NUM();
                c->baseline_watts = d;
            } else if (K("psu_efficiency")) {
                NUM();
                c->psu_efficiency = d;
            } else if (K("agent_coord_dir")) {
                free(c->agent_coord_dir);
                c->agent_coord_dir = expand(val);
            } else if (K("cgroup_root")) set(&c->cgroup_root, val);
            else if (K("jobs")) c->jobs = strcmp(val, "false") != 0;
            else if (K("style")) set(&c->style, val);
            else if (K("mouse")) c->mouse = strcmp(val, "false") != 0;
            else if (K("mem_graphs")) set(&c->mem_graphs, val);
            else if (K("btop_theme")) {
                free(c->btop_theme);
                c->btop_theme = expand(val);
            }
        } else if (!strcmp(section, "retention")) {
            int64_t dd;
            if (duration(val, &dd)) {
                rc = -1;
                goto done;
            }
            if (K("raw")) c->tiers.raw.retention = dd;
            else if (K("1m")) c->tiers.m1.retention = dd;
            else if (K("15m")) c->tiers.m15.retention = dd;
            else if (K("jobs")) c->jobs_retention = dd;
        } else if (!strcmp(section, "cache")) {
            if (K("ttl")) {
                int64_t dd = parse_duration(val);
                if (dd < 0) {
                    rc = -1;
                    goto done;
                }
                c->cache_ttl = dd;
            }
        } else if (!strcmp(section, "api")) {
            if (K("socket")) {
                free(c->socket);
                c->socket = expand(val);
            } else if (K("listen")) {
                parse_array(&c->listen, val_raw);
            } else if (K("proc_args")) set(&c->proc_args, val);
        } else if (!strcmp(section, "hosts")) {
            hosts = xrealloc(hosts, (nhosts + 1) * sizeof *hosts);
            hosts[nhosts].name = xstrdup(key);
            hosts[nhosts].addr = xstrdup(val);
            nhosts++;
        } else if (!strcmp(section, "plug") || !strcmp(section, "power.plug")) {
            if (K("type")) set(&c->plug.kind, val);
            else if (K("url")) set(&c->plug.url, val);
            else if (K("channel")) {
                NUM();
                c->plug.channel = to_u32(d, 0, UINT32_MAX);
            } else if (K("interval")) {
                NUM();
                c->plug.interval = to_u32(d, 1, UINT32_MAX);
            }
        }
#undef K
#undef NUM
    next:
        if (!nl) break;
        p = nl + 1;
    }
done:
    (void)save;
    if (nhosts > 0) {
        for (size_t i = 0; i < c->nhosts; i++) {
            free(c->hosts[i].name);
            free(c->hosts[i].addr);
        }
        free(c->hosts);
        c->hosts = hosts;
        c->nhosts = nhosts;
    } else {
        free(hosts);
    }
    free(copy);
    return rc;
}

void config_finish(config_t *c) {
    if (!c->data_dir || !*c->data_dir) {
        free(c->data_dir);
#ifdef _WIN32
        const char *la = getenv("LOCALAPPDATA");
        c->data_dir = (la && *la) ? xasprintf("%s/vitals-c", la) : home_path(".local/state/vitals-c");
#else
        const char *x = getenv("XDG_STATE_HOME");
        c->data_dir = x ? xasprintf("%s/vitals-c", x) : home_path(".local/state/vitals-c");
#endif
    }
    if (!c->socket || !*c->socket) {
        free(c->socket);
        c->socket = default_socket(c->data_dir);
    }
    if (!c->agent_coord_dir || !*c->agent_coord_dir) {
        free(c->agent_coord_dir);
        c->agent_coord_dir = home_path(".local/state/agent-coord");
    }
    if (!c->cgroup_root || !*c->cgroup_root) {
        free(c->cgroup_root);
#ifdef _WIN32
        c->cgroup_root = xstrdup("");
#else
        unsigned uid = (unsigned)getuid();
        c->cgroup_root = xasprintf("/sys/fs/cgroup/user.slice/user-%u.slice/user@%u.service", uid, uid);
#endif
    }
    c->tiers.raw.interval = c->interval;
}

int config_load(config_t *c, const char *path) {
    config_defaults(c);
    char *p = path ? xstrdup(path) : NULL;
    if (!p) {
        const char *x = getenv("XDG_CONFIG_HOME");
        p = x ? xasprintf("%s/vitals-c/config.toml", x) : home_path(".config/vitals-c/config.toml");
    }
    buf_t text = {0};
    int rc = read_file(p, 1 << 20, &text);
    if (rc == -ENOENT && !path) {
        rc = 0;
    } else if (rc) {
        /* the name Zig prints (its sys.Error from readFileAlloc) */
        eprint("vitals: config: %s\n", rc == -ENOENT ? "NotFound" : rc == -EACCES || rc == -EPERM ? "Access" : "Sys");
        free(p);
        buf_free(&text);
        return -1;
    } else {
        buf_byte(&text, 0);
        if (config_apply(c, (const char *)text.p)) {
            eprint("vitals: config: BadConfig\n");
            free(p);
            buf_free(&text);
            return -1;
        }
    }
    free(p);
    buf_free(&text);
    config_finish(c);
    return 0;
}

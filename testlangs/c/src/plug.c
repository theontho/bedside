#include "plug.h"

#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

#include "proto.h"

struct plug {
    char host[256];   /* host:port */
    size_t hostname_len;
    _Atomic int kind;
    uint32_t channel, interval_s, id;
    _Atomic uint64_t watts_bits, stamp_ns;
    atomic_bool stop;
    pthread_t thread;
    bool started;
};

plug_t *plug_new(const plug_cfg_t *cfg, registry_t *reg) {
    const char *url = cfg->url;
    if (starts_with(url, "http://")) url += 7;
    if (starts_with(url, "https://")) {
        eprint("vitals: plug: HttpsUnsupported\n");
        return NULL;
    }
    size_t len = strcspn(url, "/");
    if (len == 0 || len > 200) {
        eprint("vitals: plug: BadUrl\n");
        return NULL;
    }
    plug_t *p = xcalloc(1, sizeof *p);
    const char *colon = NULL;
    for (size_t i = 0; i < len; i++)
        if (url[i] == ':') colon = url + i;
    bool has_port = colon && url[0] != '[';
    snprintf(p->host, sizeof p->host, "%.*s%s", (int)len, url, has_port ? "" : ":80");
    p->hostname_len = has_port ? (size_t)(colon - url) : len;
    atomic_store(&p->kind, !strcmp(cfg->kind, "tasmota") ? PLUG_TASMOTA : !strcmp(cfg->kind, "shelly1") ? PLUG_SHELLY1 : PLUG_SHELLY);
    p->channel = cfg->channel;
    p->interval_s = cfg->interval ? cfg->interval : 1;
    p->id = reg_add(reg, "p.wall", 10);
    return p;
}

bool plug_parse_power(plug_kind_t kind, const char *body, size_t len, double *out) {
    const char *key = kind == PLUG_SHELLY ? "\"apower\"" : kind == PLUG_SHELLY1 ? "\"power\"" : "\"Power\"";
    size_t kl = strlen(key);
    const char *at = memmem(body, len, key, kl);
    if (!at) return false;
    const char *end = body + len, *i = at + kl;
    while (i < end && (*i == ' ' || *i == ':')) i++;
    const char *j = i;
    while (j < end && ((*j >= '0' && *j <= '9') || strchr(".-eE+", *j))) j++;
    if (j == i || j - i > 63) return false;
    char tmp[64];
    memcpy(tmp, i, (size_t)(j - i));
    tmp[j - i] = 0;
    char *e;
    double v = strtod(tmp, &e);
    if (*e || !isfinite(v) || v < 0 || v > 100000) return false;
    *out = v;
    return true;
}

/* Minimal HTTP/1.0 GET with 3 s timeouts; returns the body length or -1. */
static long http_get(plug_t *p, const char *path, char *buf, size_t cap, const char **body) {
    int fd = proto_connect(p->host);
    if (fd < 0) return -1;
    struct timeval tv = {3, 0};
    setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv);
    setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv);
    char req[512];
    int rl = snprintf(req, sizeof req, "GET %s HTTP/1.0\r\nHost: %.*s\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n", path,
                      (int)p->hostname_len, p->host);
    if (rl < 0 || (size_t)rl >= sizeof req || write_all(fd, req, (size_t)rl)) {
        close(fd);
        return -1;
    }
    size_t n = 0;
    while (n < cap) {
        ssize_t k = read(fd, buf + n, cap - n);
        if (k <= 0) break;
        n += (size_t)k;
    }
    close(fd);
    if (n < 12 || memcmp(buf, "HTTP/1.", 7) != 0 || buf[9] != '2') return -1;
    const char *h = memmem(buf, n, "\r\n\r\n", 4);
    if (!h) return -1;
    *body = h + 4;
    return (long)(buf + n - *body);
}

static void *poll_thread(void *arg) {
    plug_t *p = arg;
    static char buf[16 * 1024];
    uint32_t fails = 0;
    while (!atomic_load(&p->stop)) {
        uint64_t t0 = mono_ns();
        char path[96];
        int kind = atomic_load(&p->kind);
        if (kind == PLUG_SHELLY) snprintf(path, sizeof path, "/rpc/Switch.GetStatus?id=%u", p->channel);
        else if (kind == PLUG_SHELLY1) snprintf(path, sizeof path, "/meter/%u", p->channel);
        else snprintf(path, sizeof path, "/cm?cmnd=Status%%208");
        const char *body = NULL;
        long bl = http_get(p, path, buf, sizeof buf, &body);
        double w;
        if (bl >= 0 && plug_parse_power((plug_kind_t)kind, body, (size_t)bl, &w)) {
            uint64_t bits;
            memcpy(&bits, &w, sizeof bits);
            atomic_store(&p->watts_bits, bits);
            atomic_store(&p->stamp_ns, mono_ns());
            fails = 0;
        } else {
            fails++;
            /* Shelly Gen1 has no RPC endpoint: switch after a few failures */
            if (kind == PLUG_SHELLY && fails >= 3) atomic_store(&p->kind, PLUG_SHELLY1);
        }
        uint64_t period_ms = (uint64_t)p->interval_s * 1000 * (fails + 1 < 15 ? fails + 1 : 15);
        while (!atomic_load(&p->stop) && (mono_ns() - t0) / 1000000 < period_ms) sleep_ms(100);
    }
    return NULL;
}

void plug_sample(plug_t *p, sample_t *s) {
    if (!p->started) {
        pthread_attr_t attr;
        pthread_attr_init(&attr);
        pthread_attr_setstacksize(&attr, 128 * 1024);
        p->started = pthread_create(&p->thread, &attr, poll_thread, p) == 0;
        pthread_attr_destroy(&attr);
    }
    uint64_t stamp = atomic_load(&p->stamp_ns);
    if (stamp == 0 || mono_ns() - stamp > 3ULL * p->interval_s * 1000000000ULL) return;
    uint64_t bits = atomic_load(&p->watts_bits);
    double w;
    memcpy(&w, &bits, sizeof w);
    sample_setf(s, p->id, 10, w);
}

void plug_free(plug_t *p) {
    atomic_store(&p->stop, true);
    if (p->started) pthread_join(p->thread, NULL);
    free(p);
}

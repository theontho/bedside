/* RAPL client: powercap files or the vitals-rapl helper (port of the Rapl
 * part of collect_linux.zig). The helper itself is not part of vitals-c. */
#ifdef __linux__
#include "rapl.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#include "parse.h"

static const char *zone_e[2] = {"/sys/class/powercap/intel-rapl:0/energy_uj",
                                "/sys/class/powercap/intel-rapl:0:0/energy_uj"};
static const char *zone_m[2] = {"/sys/class/powercap/intel-rapl:0/max_energy_range_uj",
                                "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"};

static bool pread_num(int fd, uint64_t *v) {
    char b[32];
    ssize_t n;
    do n = pread(fd, b, sizeof b, 0);
    while (n < 0 && errno == EINTR);
    if (n < 0) return false;
    size_t len = (size_t)n;
    while (len > 0 && (b[len - 1] == '\n' || b[len - 1] == ' ')) len--;
    size_t s = 0;
    while (s < len && (b[s] == ' ' || b[s] == '\n')) s++;
    return parse_u64(b + s, len - s, v);
}

static void stop_helper(rapl_t *r) {
    if (r->to >= 0) close(r->to);
    if (r->from >= 0) close(r->from);
    r->to = r->from = -1;
    if (r->pid > 0) {
        kill(r->pid, SIGTERM);
        int st;
        while (waitpid(r->pid, &st, 0) < 0 && errno == EINTR) {
        }
    }
    r->pid = -1;
    r->mode = RAPL_NONE;
}

/* One line from the helper within 500 ms per read, trimmed of " \r". */
static char *read_line(rapl_t *r, char *buf, size_t cap) {
    size_t n = 0;
    while (n + 1 < cap) {
        struct pollfd p = {.fd = r->from, .events = POLLIN};
        if (poll(&p, 1, 500) <= 0) return NULL;
        ssize_t k = read(r->from, buf + n, cap - 1 - n);
        if (k <= 0) return NULL;
        n += (size_t)k;
        char *nl = memchr(buf, '\n', n);
        if (nl) {
            *nl = 0;
            char *s = buf;
            while (*s == ' ' || *s == '\r') s++;
            size_t l = strlen(s);
            while (l > 0 && (s[l - 1] == ' ' || s[l - 1] == '\r')) s[--l] = 0;
            return s;
        }
    }
    return NULL;
}

static char *request(rapl_t *r, char *buf, size_t cap) {
    if (write_all(r->to, "z\n", 2)) return NULL;
    return read_line(r, buf, cap);
}

static bool tok_u64(fields_t *f, uint64_t *v) {
    str_t t;
    return fields_next(f, &t) && parse_u64(t.p, t.n, v);
}

bool rapl_try_helper(rapl_t *r, const char *path) {
    int p_in[2], p_out[2];
    if (pipe(p_in)) return false;
    if (pipe(p_out)) {
        close(p_in[0]);
        close(p_in[1]);
        return false;
    }
    fcntl(p_in[0], F_SETFD, FD_CLOEXEC);
    fcntl(p_in[1], F_SETFD, FD_CLOEXEC);
    fcntl(p_out[0], F_SETFD, FD_CLOEXEC);
    fcntl(p_out[1], F_SETFD, FD_CLOEXEC);
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, p_in[0], 0);
    posix_spawn_file_actions_adddup2(&fa, p_out[1], 1);
    posix_spawn_file_actions_addopen(&fa, 2, "/dev/null", O_WRONLY, 0);
    char *argv[] = {(char *)path, NULL};
    char *envp[] = {NULL};
    pid_t pid;
    int rc = posix_spawn(&pid, path, &fa, NULL, argv, envp);
    posix_spawn_file_actions_destroy(&fa);
    close(p_in[0]);
    close(p_out[1]);
    if (rc != 0) {
        close(p_in[1]);
        close(p_out[0]);
        return false;
    }
    r->pid = pid;
    r->to = p_in[1];
    r->from = p_out[0];
    char line[128];
    char *first = read_line(r, line, sizeof line);
    uint64_t v;
    if (!first || !parse_u64(first, strlen(first), &v)) {
        stop_helper(r);
        return false;
    }
    /* probe the extended request; a legacy helper answers with one number */
    char *resp = request(r, line, sizeof line);
    if (!resp) {
        stop_helper(r);
        return false;
    }
    fields_t f = fields_init(resp, strlen(resp));
    str_t t;
    size_t count = 0;
    while (fields_next(&f, &t)) count++;
    r->legacy = count < 4;
    r->mode = RAPL_HELPER;
    return true;
}

static void spawn_helper(rapl_t *r) {
    char self[1024], cand[2][1100];
    int nc = 0;
    ssize_t n = readlink("/proc/self/exe", self, sizeof self - 1);
    if (n > 0) {
        self[n] = 0;
        char *slash = strrchr(self, '/');
        if (slash) {
            *slash = 0;
            snprintf(cand[nc++], sizeof cand[0], "%s/vitals-rapl", self);
        }
    }
    snprintf(cand[nc++], sizeof cand[0], "/usr/local/bin/vitals-rapl");
    for (int i = 0; i < nc; i++) {
        if (access(cand[i], X_OK) != 0) continue;
        if (rapl_try_helper(r, cand[i])) return;
    }
    r->problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
}

void rapl_init(rapl_t *r) {
    memset(r, 0, sizeof *r);
    r->fds[0] = r->fds[1] = r->to = r->from = -1;
    r->pid = -1;
    r->problem = "";
    if (!path_exists(zone_e[0])) {
        r->problem = "no RAPL powercap zone";
        return;
    }
    char buf[32];
    for (int i = 0; i < 2; i++) {
        const char *s = read_small(zone_m[i], buf, sizeof buf);
        if (s && !parse_u64(s, strlen(s), &r->max[i])) r->max[i] = 0;
    }
    int fd = open(zone_e[0], O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        char tmp[32];
        if (pread(fd, tmp, sizeof tmp, 0) >= 0) {
            r->fds[0] = fd;
            r->fds[1] = open(zone_e[1], O_RDONLY | O_CLOEXEC);
            r->mode = RAPL_DIRECT;
            return;
        }
        close(fd);
    }
    spawn_helper(r);
}

void rapl_free(rapl_t *r) {
    if (r->mode == RAPL_HELPER) stop_helper(r);
    for (int i = 0; i < 2; i++)
        if (r->fds[i] >= 0) close(r->fds[i]);
    r->fds[0] = r->fds[1] = -1;
}

/* Current (pkg, core) energy counters in microjoules. */
static void rapl_read(rapl_t *r, uint64_t e[2], bool has[2]) {
    has[0] = has[1] = false;
    if (r->mode == RAPL_DIRECT) {
        for (int i = 0; i < 2; i++)
            if (r->fds[i] >= 0) has[i] = pread_num(r->fds[i], &e[i]);
    } else if (r->mode == RAPL_HELPER) {
        char line[128];
        char *resp = request(r, line, sizeof line);
        if (!resp) {
            stop_helper(r);
            r->problem = "vitals-rapl helper stopped answering";
            return;
        }
        fields_t f = fields_init(resp, strlen(resp));
        has[0] = tok_u64(&f, &e[0]);
        if (!r->legacy) {
            has[1] = tok_u64(&f, &e[1]);
            uint64_t m;
            bool ok = tok_u64(&f, &m);
            if (r->max[0] == 0) r->max[0] = ok ? m : 0;
            ok = tok_u64(&f, &m);
            if (r->max[1] == 0) r->max[1] = ok ? m : 0;
        }
    }
}

void rapl_watts(rapl_t *r, uint64_t now_ns, double w[2], bool has[2]) {
    uint64_t e[2] = {0, 0};
    bool he[2];
    rapl_read(r, e, he);
    double dt = (double)(now_ns - r->prev_ns) / 1e9;
    for (int i = 0; i < 2; i++) {
        has[i] = false;
        w[i] = 0;
        if (he[i] && r->has_prev[i] && dt > 0.05) {
            uint64_t cur = e[i], p = r->prev[i], d;
            if (cur >= p) d = cur - p;
            /* parse.wrapDelta: wrapped once, unless the range is unknown or
             * the previous value lies above the stated maximum */
            else if (r->max[i] == 0 || p > r->max[i]) d = 0;
            else d = cur > UINT64_MAX - (r->max[i] - p) ? UINT64_MAX : cur + (r->max[i] - p);
            w[i] = (double)d / 1e6 / dt;
            has[i] = true;
        }
        r->has_prev[i] = he[i];
        r->prev[i] = e[i];
    }
    r->prev_ns = now_ns;
}
#endif /* __linux__ */

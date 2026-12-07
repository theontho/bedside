// RAPL client: powercap files or the vitals-rapl helper (port of the Rapl
// part of collect_linux.zig via the C port). The helper itself is a separate
// program (Zig src/rapl_helper.zig) and is not part of vitals-objc.
#import "VTRapl.h"
#import "VTLinuxParse.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <spawn.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

static const char *zoneE[2] = {"/sys/class/powercap/intel-rapl:0/energy_uj",
                               "/sys/class/powercap/intel-rapl:0:0/energy_uj"};
static NSString *const zoneM[2] = {@"/sys/class/powercap/intel-rapl:0/max_energy_range_uj",
                                   @"/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"};

static BOOL pread_num(int fd, uint64_t *v) {
    char b[32];
    ssize_t n;
    do n = pread(fd, b, sizeof b, 0);
    while (n < 0 && errno == EINTR);
    if (n < 0) return NO;
    size_t len = (size_t)n, s = 0;
    while (len > 0 && (b[len - 1] == '\n' || b[len - 1] == ' ')) len--;
    while (s < len && (b[s] == ' ' || b[s] == '\n')) s++;
    return vt_parse_u64(b + s, len - s, v);
}

@implementation VTRapl {
    int _fds[2];
    uint64_t _max[2];
    pid_t _pid;
    int _to, _from;
    BOOL _hasPrev[2];
    uint64_t _prev[2];
    uint64_t _prevNs;
}

- (instancetype)initEmpty {
    if ((self = [super init])) {
        _fds[0] = _fds[1] = _to = _from = -1;
        _pid = -1;
        _problem = @"";
        _mode = VTRaplNone;
    }
    return self;
}

- (instancetype)init {
    if (!(self = [self initEmpty])) return nil;
    if (access(zoneE[0], F_OK) != 0) {
        _problem = @"no RAPL powercap zone";
        return self;
    }
    for (int i = 0; i < 2; i++) {
        NSString *s = VTReadSmall(zoneM[i]);
        NSData *b = s ? VTBytes(s) : nil;
        if (b && !vt_parse_u64(b.bytes, b.length, &_max[i])) _max[i] = 0;
    }
    int fd = open(zoneE[0], O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        char tmp[32];
        if (pread(fd, tmp, sizeof tmp, 0) >= 0) {
            _fds[0] = fd;
            _fds[1] = open(zoneE[1], O_RDONLY | O_CLOEXEC);
            _mode = VTRaplDirect;
            return self;
        }
        close(fd);
    }
    [self spawnHelper];
    return self;
}

- (void)dealloc {
    [self close];
}

- (uint64_t)maxPkg {
    return _max[0];
}
- (uint64_t)maxCore {
    return _max[1];
}
- (void)setMaxPkg:(uint64_t)v {
    _max[0] = v;
}
- (void)setMaxCore:(uint64_t)v {
    _max[1] = v;
}

- (void)setPrevious:(int)zone value:(uint64_t)v {
    if (zone < 0 || zone > 1) return;
    _prev[zone] = v;
    _hasPrev[zone] = YES;
}

- (void)stopHelper {
    if (_to >= 0) close(_to);
    if (_from >= 0) close(_from);
    _to = _from = -1;
    if (_pid > 0) {
        kill(_pid, SIGTERM);
        int st;
        while (waitpid(_pid, &st, 0) < 0 && errno == EINTR) {
        }
    }
    _pid = -1;
    _mode = VTRaplNone;
}

- (void)close {
    if (_mode == VTRaplHelper || _pid > 0) [self stopHelper];
    for (int i = 0; i < 2; i++) {
        if (_fds[i] >= 0) close(_fds[i]);
        _fds[i] = -1;
    }
    _mode = VTRaplNone;
}

// One line from the helper within 500 ms per read, trimmed of " \r".
- (BOOL)readLine:(char *)buf capacity:(size_t)cap text:(VTText *)out {
    size_t n = 0;
    while (n + 1 < cap) {
        struct pollfd p = {.fd = _from, .events = POLLIN};
        if (poll(&p, 1, 500) <= 0) return NO;
        ssize_t k = read(_from, buf + n, cap - 1 - n);
        if (k <= 0) return NO;
        n += (size_t)k;
        char *nl = memchr(buf, '\n', n);
        if (nl) {
            const char *s = buf, *e = nl;
            while (s < e && (*s == ' ' || *s == '\r')) s++;
            while (e > s && (e[-1] == ' ' || e[-1] == '\r')) e--;
            *out = vt_text(s, (size_t)(e - s));
            return YES;
        }
    }
    return NO;
}

- (BOOL)request:(char *)buf capacity:(size_t)cap text:(VTText *)out {
    if (vt_write_all(_to, "z\n", 2) != 0) return NO;
    return [self readLine:buf capacity:cap text:out];
}

- (BOOL)tryHelper:(NSString *)path {
    const char *cpath = path.fileSystemRepresentation;
    int pIn[2], pOut[2];
    if (pipe(pIn)) return NO;
    if (pipe(pOut)) {
        close(pIn[0]);
        close(pIn[1]);
        return NO;
    }
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, pIn[0], 0);
    posix_spawn_file_actions_adddup2(&fa, pOut[1], 1);
    posix_spawn_file_actions_addopen(&fa, 2, "/dev/null", O_WRONLY, 0);
    posix_spawn_file_actions_addclose(&fa, pIn[1]);
    posix_spawn_file_actions_addclose(&fa, pOut[0]);
    char *argv[] = {(char *)cpath, NULL};
    char *envp[] = {NULL};
    pid_t pid;
    int rc = posix_spawn(&pid, cpath, &fa, NULL, argv, envp);
    posix_spawn_file_actions_destroy(&fa);
    close(pIn[0]);
    close(pOut[1]);
    if (rc != 0) {
        close(pIn[1]);
        close(pOut[0]);
        return NO;
    }
    fcntl(pIn[1], F_SETFD, FD_CLOEXEC);
    fcntl(pOut[0], F_SETFD, FD_CLOEXEC);
    _pid = pid;
    _to = pIn[1];
    _from = pOut[0];
    char line[128];
    VTText t;
    uint64_t v;
    if (![self readLine:line capacity:sizeof line text:&t] || !vt_parse_u64(t.p, t.n, &v)) {
        [self stopHelper];
        return NO;
    }
    // probe the extended request; a legacy helper answers with one number
    if (![self request:line capacity:sizeof line text:&t]) {
        [self stopHelper];
        return NO;
    }
    VTFields f = vt_fields(t.p, t.n);
    VTText tok;
    size_t count = 0;
    while (vt_fields_next(&f, &tok)) count++;
    _legacy = count < 4;
    _mode = VTRaplHelper;
    return YES;
}

- (void)spawnHelper {
    NSMutableArray<NSString *> *cands = [NSMutableArray array];
    char self_[1024];
    ssize_t n = readlink("/proc/self/exe", self_, sizeof self_ - 1);
    if (n > 0) {
        self_[n] = 0;
        char *slash = strrchr(self_, '/');
        if (slash) {
            *slash = 0;
            [cands addObject:[NSString stringWithFormat:@"%@/vitals-rapl", VTString(self_, strlen(self_))]];
        }
    }
    [cands addObject:@"/usr/local/bin/vitals-rapl"];
    for (NSString *c in cands) {
        if (access(c.fileSystemRepresentation, X_OK) != 0) continue;
        if ([self tryHelper:c]) return;
    }
    _problem = @"RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)";
}

static BOOL tok_u64(VTFields *f, uint64_t *v) {
    VTText t;
    return vt_fields_next(f, &t) && vt_parse_u64(t.p, t.n, v);
}

// Current (pkg, core) energy counters in microjoules.
- (void)read:(uint64_t[2])e has:(BOOL[2])has {
    has[0] = has[1] = NO;
    if (_mode == VTRaplDirect) {
        for (int i = 0; i < 2; i++)
            if (_fds[i] >= 0) has[i] = pread_num(_fds[i], &e[i]);
    } else if (_mode == VTRaplHelper) {
        char line[128];
        VTText t;
        if (![self request:line capacity:sizeof line text:&t]) {
            [self stopHelper];
            _problem = @"vitals-rapl helper stopped answering";
            return;
        }
        VTFields f = vt_fields(t.p, t.n);
        has[0] = tok_u64(&f, &e[0]);
        if (!_legacy) {
            has[1] = tok_u64(&f, &e[1]);
            uint64_t m;
            BOOL ok = tok_u64(&f, &m);
            if (_max[0] == 0) _max[0] = ok ? m : 0;
            ok = tok_u64(&f, &m);
            if (_max[1] == 0) _max[1] = ok ? m : 0;
        }
    }
}

- (void)watts:(uint64_t)nowNs out:(double[2])w has:(BOOL[2])has {
    uint64_t e[2] = {0, 0};
    BOOL he[2];
    [self read:e has:he];
    double dt = (double)(nowNs - _prevNs) / 1e9;
    for (int i = 0; i < 2; i++) {
        has[i] = NO;
        w[i] = 0;
        if (he[i] && _hasPrev[i] && dt > 0.05) {
            uint64_t cur = e[i], p = _prev[i], d;
            if (cur >= p) d = cur - p;
            else d = _max[i] > p ? _max[i] - p + cur : 0; // counter wrapped
            w[i] = (double)d / 1e6 / dt;
            has[i] = YES;
        }
        _hasPrev[i] = he[i];
        _prev[i] = e[i];
    }
    _prevNs = nowNs;
}

@end

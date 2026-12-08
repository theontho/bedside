#import "VTLinuxSys.h"
#import "VTLinuxParse.h"

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int vt_open_ro(NSString *path) { return open(path.fileSystemRepresentation, O_RDONLY | O_CLOEXEC); }

long vt_pread_small(int fd, char *buf, size_t cap) {
    if (fd < 0 || cap == 0) return -1;
    size_t n = 0;
    while (n + 1 < cap) {
        ssize_t r = pread(fd, buf + n, cap - 1 - n, (off_t)n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (r == 0) break;
        n += (size_t)r;
    }
    buf[n] = 0;
    return (long)n;
}

BOOL vt_read_u64_fd(int fd, uint64_t *v) {
    char b[64];
    long n = vt_pread_small(fd, b, sizeof b);
    if (n < 0) return NO;
    size_t s = 0, e = (size_t)n;
    while (s < e && (b[s] == ' ' || b[s] == '\n')) s++;
    while (e > s && (b[e - 1] == ' ' || b[e - 1] == '\n')) e--;
    return vt_parse_u64(b + s, e - s, v);
}

BOOL vt_read_i64_fd(int fd, int64_t *v) {
    char b[64];
    long n = vt_pread_small(fd, b, sizeof b);
    return n >= 0 && vt_parse_i64(b, (size_t)n, v);
}

NSArray<NSString *> *VTDirNames(NSString *path) {
    DIR *d = opendir(path.fileSystemRepresentation);
    if (!d) return nil;
    NSMutableArray<NSString *> *out = [NSMutableArray array];
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        [out addObject:VTString(e->d_name, strlen(e->d_name))];
    }
    closedir(d);
    return out;
}

const char *vt_read_fd(VTReadBuf *b, int fd, size_t *len) {
    if (fd < 0) return NULL;
    size_t n = 0;
    for (;;) {
        if (b->cap - n < 4096) {
            size_t nc = b->cap ? b->cap * 2 : 262144;
            char *np = realloc(b->p, nc);
            if (!np) return NULL;
            b->p = np;
            b->cap = nc;
        }
        ssize_t r = pread(fd, b->p + n, b->cap - n, (off_t)n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return NULL;
        }
        if (r == 0) break;
        n += (size_t)r;
        if (n > ((size_t)64 << 20)) break;
    }
    *len = n;
    return b->p ? b->p : "";
}

void vt_readbuf_free(VTReadBuf *b) {
    free(b->p);
    b->p = NULL;
    b->cap = 0;
}

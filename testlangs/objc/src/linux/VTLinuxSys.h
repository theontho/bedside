// Small POSIX helpers shared by the Linux collector, AMD, RAPL and the job
// tracker: descriptors kept open and re-read with pread, and directory
// listings in readdir order (the order Zig registers series in).
#import "VTCommon.h"

NS_ASSUME_NONNULL_BEGIN

int vt_open_ro(NSString *path); // -1 on failure
// pread the whole small file at fd into buf (NUL-terminated); length or -1.
long vt_pread_small(int fd, char *buf, size_t cap);
// A decimal counter (trimmed of ' ' and '\n'); NO when unreadable or malformed.
BOOL vt_read_u64_fd(int fd, uint64_t *v);
BOOL vt_read_i64_fd(int fd, int64_t *v);
// Names in readdir order without . and ..; nil when the directory cannot be opened.
NSArray<NSString *> *_Nullable VTDirNames(NSString *path);

// Growable read buffer for whole /proc files, reused across samples.
typedef struct {
    char *_Nullable p;
    size_t cap;
} VTReadBuf;
// Whole file at fd (up to 64 MiB) into b; NULL when unreadable.
const char *_Nullable vt_read_fd(VTReadBuf *b, int fd, size_t *len);
void vt_readbuf_free(VTReadBuf *b);

NS_ASSUME_NONNULL_END

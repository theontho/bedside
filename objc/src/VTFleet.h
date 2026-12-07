// Fleet view (fleet.zig): every host in the hosts table at once, one
// btop-style box each, over its own connections with reconnect backoff.
#import "VTTuiApp.h"

#include <poll.h>

NS_ASSUME_NONNULL_BEGIN

#define FLEET_MAX_HOSTS 16
#define FLEET_GPU_ROWS 2

typedef enum { FS_IDLE, FS_CONNECTING, FS_LIVE, FS_DOWN } VTFleetState;

@interface VTFleetHost : NSObject {
  @public
    size_t idx; // app host index (the key that opens this host in the main view)
    VTConnection *_Nullable conn;
    int pend_fd; // non-blocking connect in progress
    uint64_t pend_until_ns;
    VTFleetState state;
    VTDir *dir;
    VTInfo *info;
    bool have;
    int64_t last_t;
    uint64_t last_frame_ns, reconnect_at_ns, backoff_ms;
    uint32_t interval_s;
    bool dup, prefilled, filled;
    VTHist h_cpu, h_gpu[FLEET_GPU_ROWS], h_ram, h_watts;
    char pbuf[24];
}
@property(nonatomic, copy) NSString *name, *addr;
@end

@interface VTFleet : NSObject
@property(nonatomic, readonly) NSArray<VTFleetHost *> *hosts;
@property(nonatomic, readonly) BOOL isOpen;
- (instancetype)initWithHosts:(NSArray<VTHost *> *)hosts;
- (void)open;
- (void)close;
// Fill pollfds for the open connections; returns the count.
- (size_t)pollFDs:(struct pollfd *)out capacity:(size_t)cap;
// Handle poll results for the fds pollFDs: gave; YES when something changed.
- (BOOL)handle:(const struct pollfd *)pfds count:(size_t)n;
- (BOOL)tick;
- (int)timeoutMs;
// Wait up to ms for every host to answer (dumps).
- (void)gather:(uint64_t)ms;
- (void)draw:(VTScreen *)s status:(const char *)status length:(size_t)statusLen;
- (void)markDup:(VTFleetHost *)h;
@end

void fleet_push_hist(VTFleetHost *h);

NS_ASSUME_NONNULL_END

#import "VTConfig.h"

NS_ASSUME_NONNULL_BEGIN

int VTDaemonMain(VTConfig *cfg);
void VTInstallSignals(void);
BOOL VTDaemonStopping(void);

// ------------------------------------------------------------ clients
// The daemon's client bookkeeping, exposed for the unit tests.

#define VT_MAX_CLIENTS 64
// Requests are not answered while more than this much output is unread;
// one answer (at most 16 MiB) may go beyond it.
#define VT_MAX_OUT ((size_t)8 << 20)
// A client whose unread output passes this is dropped (cannot happen to a
// client that sends requests; a stalled subscriber is dropped at VT_MAX_OUT).
#define VT_MAX_OUT_HARD (VT_MAX_OUT + ((size_t)16 << 20) + ((size_t)1 << 20))
// Largest request frame (type + payload), as in docs/PROTOCOL.md.
#define VT_MAX_REQ ((size_t)1 << 20)
// A client that has not subscribed and has neither sent a request nor taken
// output for this long is closed.
#define VT_IDLE_NS (30ULL * 1000000000ULL)

@interface VTClient : NSObject {
@public
    int fd;
    NSMutableData *in, *out;
    size_t outPos; // bytes of `out` already written to the socket
    BOOL subscribed, tcp, dead;
    uint32_t dirGen;
    uint64_t activeNs; // last accept, complete request or successful write
}
- (instancetype)initWithFD:(int)fd tcp:(BOOL)tcp;
@property(nonatomic, readonly) size_t pending;
- (void)sendError:(const char *)msg;
@end

// Serve a new connection. When all slots are taken the longest-idle client
// without a subscription makes room; if every client is subscribed the new
// one is closed and NO returned.
BOOL VTClientsAdd(NSMutableArray<VTClient *> *clients, int fd, BOOL tcp, uint64_t now);
// Mark clients that have not subscribed and were idle for VT_IDLE_NS.
void VTClientsSweepIdle(NSArray<VTClient *> *clients, uint64_t now);
void VTClientsReap(NSMutableArray<VTClient *> *clients);
// Write what the socket takes; drop a client past VT_MAX_OUT_HARD.
void VTClientFlush(VTClient *c);
// Read what the socket has, at most one full request beyond what has been
// answered; nothing while unread output is over VT_MAX_OUT.
void VTClientReadInput(VTClient *c);
// The next complete request, if the client may be answered now.
BOOL VTClientNextFrame(VTClient *c, uint8_t *ty, const uint8_t *_Nullable *_Nonnull payload, size_t *len, size_t *size);
void VTClientConsume(VTClient *c, size_t size);

NS_ASSUME_NONNULL_END

// Daemon wire protocol (read-only), docs/PROTOCOL.md.
// Frame: u32 LE length N, then N bytes: u8 type, payload.
#import "VTStore.h"

NS_ASSUME_NONNULL_BEGIN

#define VT_PROTO_MAX_FRAME (16u << 20)
#define VT_PROTO_MAX_REQUEST (1u << 20)
#define VT_PROTO_VERSION 1
#define VT_PROTO_NONE INT32_MIN

// Start a frame of type ty; returns the offset to pass to VTFrameEnd.
NSUInteger VTFrameBegin(NSMutableData *b, uint8_t ty);
void VTFrameEnd(NSMutableData *b, NSUInteger at);
NSData *VTFrame(uint8_t ty, NSData *_Nullable payload);

void VTEncodeResult(NSMutableData *b, VTResult *res);
// Zig's checkQuery: NULL when a query may run, else the error name
// ("BadRange" or "TooLarge"). The daemon applies it to every 'q'; the CLI
// applies it when it reads the data files itself.
const char *_Nullable VTCheckQuery(int64_t start, int64_t stop, uint32_t step, NSArray<NSData *> *names);
void VTEncodeQuery(NSMutableData *b, int64_t start, int64_t stop, uint32_t step, NSArray<NSData *> *names);

typedef struct {
    int32_t n, min, avg, max;
} VTBucket;

@interface VTRSeries : NSObject
@property(nonatomic, readonly) NSData *name;
@property(nonatomic, readonly) NSString *string;
@property(nonatomic, readonly) uint32_t scale;
@property(nonatomic, readonly) VTBucket *b; // nb buckets
@end

// A decoded 'R' frame (or a local result converted to one).
@interface VTRFrame : NSObject
@property(nonatomic, readonly) int64_t start;
@property(nonatomic, readonly) uint32_t step, nb;
@property(nonatomic, readonly) NSString *tier;
@property(nonatomic, readonly) NSArray<VTRSeries *> *series;
+ (nullable instancetype)decode:(const uint8_t *)payload length:(size_t)len;
+ (instancetype)fromResult:(VTResult *)res;
- (nullable VTRSeries *)find:(NSString *)name;
@end

// Directory frame ('D') and live frame ('L') decoders.
typedef struct {
    uint32_t generation;
    NSUInteger n;
} VTDirHeader;

// Client connection with a blocking frame reader.
@interface VTConnection : NSObject
@property(nonatomic, readonly) int fd;
// "unix:/path", "/path", "./path" or "host:port" (default port 7777); nil on failure.
+ (nullable instancetype)connectTo:(NSString *)addr;
- (instancetype)initWithFD:(int)fd;
- (void)close;
- (BOOL)send:(NSData *)d;
// 1 = frame (*ty, *payload, *len valid until the next fill), 0 = need more, -1 = corrupt
- (int)poll:(uint8_t *)ty payload:(const uint8_t *_Nullable *_Nonnull)payload length:(size_t *)len;
// 1 = read some, 0 = EOF, -1 = error, -2 = timeout
- (int)fill:(int)timeoutMs;
// Wait for a frame of type `want` (skipping others) and return its payload.
// nil on error/close/timeout; *serverError = YES when the server sent 'E'.
- (nullable NSData *)await:(uint8_t)want timeout:(int)timeoutMs serverError:(BOOL *_Nullable)serverError;
@end

int VTConnectFD(NSString *addr); // -1 on failure
// Split "host:port" (brackets around IPv6 allowed; default port 7777).
BOOL VTSplitHostPort(NSString *addr, NSString *_Nullable *_Nonnull host, NSString *_Nullable *_Nonnull port);

NS_ASSUME_NONNULL_END

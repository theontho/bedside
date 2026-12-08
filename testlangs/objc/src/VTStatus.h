#import "VTConfig.h"

NS_ASSUME_NONNULL_BEGIN

int VTCmdStatus(VTConfig *cfg);
// Verify every chunk (CRC, header, every column); returns the bad count.
NSUInteger VTCmdFsck(VTConfig *cfg);
int VTCmdChunkStats(NSString *path);

NS_ASSUME_NONNULL_END

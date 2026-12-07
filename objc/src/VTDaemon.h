#import "VTConfig.h"

NS_ASSUME_NONNULL_BEGIN

int VTDaemonMain(VTConfig *cfg);
void VTInstallSignals(void);
BOOL VTDaemonStopping(void);

NS_ASSUME_NONNULL_END

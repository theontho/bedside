#import "VTConfig.h"

NS_ASSUME_NONNULL_BEGIN

int VTDevRecode(NSString *inPath, NSString *outPath);
int VTDevRebuildRollups(VTConfig *cfg, NSString *src, NSString *dst);
int VTDevFuzzChunks(NSString *_Nullable from, NSString *_Nullable outDir, uint64_t iters, uint64_t seed);
int VTDevFuzzWal(uint64_t iters, uint64_t seed);
int VTDevBenchSample(size_t n, unsigned pauseMs);
// Shared with the unit tests' fuzzers.
void VTFuzzSeed(uint64_t seed);
uint64_t VTFuzzRandom(void);
void VTFuzzMutate(NSMutableData *b, size_t keepPrefix);

NS_ASSUME_NONNULL_END

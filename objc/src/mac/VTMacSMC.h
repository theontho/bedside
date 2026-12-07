// AppleSMC user client (as macmon reads it): typed key info and float reads.
#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

// 'PSTR' -> 0x50535452 (big-endian four-character code).
uint32_t VTFourCC(const char *k);

typedef struct {
    uint32_t size, type;
} VTSMCKeyInfo;

@interface VTMacSMC : NSObject
// The AppleSMCKeysEndpoint connection; nil when it cannot be opened.
+ (nullable instancetype)open;
- (BOOL)keyInfo:(uint32_t)key info:(VTSMCKeyInfo *)out;
// Only 4-byte "flt " keys; NO on error or a non-finite value.
- (BOOL)readFloat:(uint32_t)key info:(VTSMCKeyInfo)info value:(float *)v;
// A numeric key of a known type: 'flt ' (Apple Silicon), 'sp78' (Intel
// temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
- (BOOL)readValue:(uint32_t)key info:(VTSMCKeyInfo)info value:(double *)v;
// The key at index (0 ..< keyCount), for enumeration.
- (BOOL)keyAt:(uint32_t)index key:(uint32_t *)key;
- (uint32_t)keyCount;
@end

BOOL VTSMCNumericType(VTSMCKeyInfo info);

NS_ASSUME_NONNULL_END

// AppleSMC access through IOKit (no root needed for reads).
#import "VTMacSMC.h"

#include <IOKit/IOKitLib.h>
#include <math.h>
#include <string.h>

// SMCKeyData_t as the kernel expects it (IOConnectCallStructMethod selector 2).
typedef struct {
    uint32_t key;
    uint8_t vers[8];
    uint8_t plimit[16];
    uint32_t info_size, info_type;
    uint8_t info_attr, pad0[3];
    uint8_t result, status, data8, pad1;
    uint32_t data32;
    uint8_t bytes[32];
} smc_key_data_t;
_Static_assert(sizeof(smc_key_data_t) == 80, "SMCKeyData_t must be 80 bytes");

enum { SMC_READ_BYTES = 5, SMC_READ_INDEX = 8, SMC_READ_KEYINFO = 9 };

uint32_t VTFourCC(const char *k) {
    return (uint32_t)(uint8_t)k[0] << 24 | (uint32_t)(uint8_t)k[1] << 16 | (uint32_t)(uint8_t)k[2] << 8 | (uint8_t)k[3];
}

@implementation VTMacSMC {
    io_connect_t _conn;
}

+ (instancetype)open {
    io_iterator_t it = 0;
    if (IOServiceGetMatchingServices(kIOMainPortDefault, IOServiceMatching("AppleSMC"), &it) != KERN_SUCCESS) return nil;
    io_connect_t conn = 0;
    io_object_t o;
    while ((o = IOIteratorNext(it))) {
        io_name_t nb;
        BOOL want = IORegistryEntryGetName(o, nb) == KERN_SUCCESS && !strcmp(nb, "AppleSMCKeysEndpoint");
        if (want && IOServiceOpen(o, mach_task_self(), 0, &conn) != KERN_SUCCESS) conn = 0;
        IOObjectRelease(o);
        if (want) break;
    }
    IOObjectRelease(it);
    if (!conn) return nil;
    VTMacSMC *s = [[self alloc] init];
    s->_conn = conn;
    return s;
}

- (void)dealloc {
    if (_conn) IOServiceClose(_conn);
}

static BOOL smc_call(io_connect_t c, const smc_key_data_t *in, smc_key_data_t *out) {
    memset(out, 0, sizeof *out);
    size_t sz = sizeof *out;
    if (IOConnectCallStructMethod(c, 2, in, sizeof *in, out, &sz) != KERN_SUCCESS) return NO;
    return out->result == 0;
}

- (BOOL)keyInfo:(uint32_t)key info:(VTSMCKeyInfo *)info {
    smc_key_data_t in = {0}, out;
    in.key = key;
    in.data8 = SMC_READ_KEYINFO;
    if (!smc_call(_conn, &in, &out)) return NO;
    info->size = out.info_size;
    info->type = out.info_type;
    return YES;
}

- (BOOL)readFloat:(uint32_t)key info:(VTSMCKeyInfo)info value:(float *)v {
    if (info.size != 4 || info.type != VTFourCC("flt ")) return NO;
    smc_key_data_t in = {0}, out;
    in.key = key;
    in.info_size = info.size;
    in.info_type = info.type;
    in.data8 = SMC_READ_BYTES;
    if (!smc_call(_conn, &in, &out)) return NO;
    memcpy(v, out.bytes, 4); // little-endian f32 on arm64 and x86
    return isfinite(*v);
}

BOOL VTSMCNumericType(VTSMCKeyInfo info) {
    uint32_t t = info.type;
    if (t == VTFourCC("flt ")) return info.size == 4;
    if (t == VTFourCC("sp78") || t == VTFourCC("fpe2") || t == VTFourCC("ui16")) return info.size == 2;
    if (t == VTFourCC("ui8 ")) return info.size == 1;
    if (t == VTFourCC("ui32")) return info.size == 4;
    return NO;
}

- (BOOL)readValue:(uint32_t)key info:(VTSMCKeyInfo)info value:(double *)v {
    if (!VTSMCNumericType(info)) return NO;
    if (info.type == VTFourCC("flt ")) {
        float f;
        // Zig: readFloat (finite only) widened to f64
        if (![self readFloat:key info:info value:&f]) return NO;
        *v = (double)f;
        return YES;
    }
    smc_key_data_t in = {0}, out;
    in.key = key;
    in.info_size = info.size;
    in.info_type = info.type;
    in.data8 = SMC_READ_BYTES;
    if (!smc_call(_conn, &in, &out)) return NO;
    const uint8_t *b = out.bytes;
    uint32_t t = info.type;
    if (t == VTFourCC("sp78")) *v = (double)(int16_t)(uint16_t)(b[0] << 8 | b[1]) / 256;
    else if (t == VTFourCC("fpe2")) *v = (double)(uint16_t)(b[0] << 8 | b[1]) / 4;
    else if (t == VTFourCC("ui8 ")) *v = b[0];
    else if (t == VTFourCC("ui16")) *v = (uint16_t)(b[0] << 8 | b[1]);
    else *v = (double)((uint32_t)b[0] << 24 | (uint32_t)b[1] << 16 | (uint32_t)b[2] << 8 | b[3]);
    return YES;
}

- (BOOL)keyAt:(uint32_t)index key:(uint32_t *)key {
    smc_key_data_t in = {0}, out;
    in.data8 = SMC_READ_INDEX;
    in.data32 = index;
    if (!smc_call(_conn, &in, &out)) return NO;
    *key = out.key;
    return YES;
}

- (uint32_t)keyCount {
    VTSMCKeyInfo inf;
    if (![self keyInfo:VTFourCC("#KEY") info:&inf]) return 0;
    smc_key_data_t in = {0}, out;
    in.key = VTFourCC("#KEY");
    in.info_size = inf.size;
    in.info_type = inf.type;
    in.data8 = SMC_READ_BYTES;
    if (!smc_call(_conn, &in, &out)) return 0;
    return (uint32_t)out.bytes[0] << 24 | (uint32_t)out.bytes[1] << 16 | (uint32_t)out.bytes[2] << 8 | out.bytes[3];
}

@end

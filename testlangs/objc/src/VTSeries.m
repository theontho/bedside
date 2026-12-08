#import "VTSeries.h"

#include <math.h>
#include <stdlib.h>
#include <string.h>

@implementation VTSeriesInfo {
    NSString *_string;
}

- (instancetype)initWithName:(NSData *)name scale:(uint32_t)scale {
    if ((self = [super init])) {
        _name = [name copy];
        _scale = scale;
    }
    return self;
}

- (NSString *)string {
    if (!_string) _string = VTStringFromData(_name);
    return _string;
}

@end

@implementation VTRegistry {
    NSMutableArray<VTSeriesInfo *> *_list;
    NSMutableDictionary<NSData *, NSNumber *> *_index;
}

- (instancetype)init {
    if ((self = [super init])) {
        _list = [NSMutableArray array];
        _index = [NSMutableDictionary dictionary];
    }
    return self;
}

- (NSUInteger)count {
    return _list.count;
}

- (VTSeriesInfo *)objectAtIndexedSubscript:(NSUInteger)i {
    return _list[i];
}

- (NSInteger)findData:(NSData *)name {
    NSNumber *n = _index[name];
    return n ? n.integerValue : -1;
}

- (NSInteger)find:(NSString *)name {
    return [self findData:VTBytes(name)];
}

- (uint32_t)addData:(NSData *)name scale:(uint32_t)scale {
    NSNumber *n = _index[name];
    if (n) return (uint32_t)n.unsignedIntValue;
    uint32_t id = (uint32_t)_list.count;
    VTSeriesInfo *s = [[VTSeriesInfo alloc] initWithName:name scale:scale];
    [_list addObject:s];
    _index[s.name] = @(id);
    _generation++;
    return id;
}

- (uint32_t)add:(NSString *)name scale:(uint32_t)scale {
    return [self addData:VTBytes(name) scale:scale];
}

- (uint32_t)addBytes:(const void *)p length:(size_t)n scale:(uint32_t)scale {
    return [self addData:[NSData dataWithBytes:p length:n] scale:scale];
}

- (uint32_t)scale:(uint32_t)scale format:(NSString *)fmt, ... {
    va_list ap;
    va_start(ap, fmt);
    NSString *s = [[NSString alloc] initWithFormat:fmt arguments:ap];
    va_end(ap);
    return [self add:s scale:scale];
}

@end

@implementation VTSample {
    int64_t *_vals;
    size_t _cap;
}

- (void)dealloc {
    free(_vals);
}

- (int64_t *)values {
    return _vals;
}

- (void)grow:(size_t)n {
    if (n <= _cap) return;
    size_t cap = _cap ? _cap : 64;
    while (cap < n) cap *= 2;
    int64_t *p = realloc(_vals, cap * sizeof *p);
    if (!p) abort();
    _vals = p;
    _cap = cap;
}

- (void)resetCount:(size_t)n time:(int64_t)t {
    [self grow:n];
    for (size_t i = 0; i < n; i++) _vals[i] = VT_MISSING;
    _count = n;
    _t = t;
}

- (void)set:(uint32_t)id value:(int64_t)v {
    if (id >= _count) {
        [self grow:(size_t)id + 1];
        for (size_t i = _count; i <= id; i++) _vals[i] = VT_MISSING;
        _count = (size_t)id + 1;
    }
    _vals[id] = v;
}

- (void)set:(uint32_t)id scale:(uint32_t)scale real:(double)v {
    if (!isfinite(v)) return;
    double x = v * (double)scale;
    if (x < -2e9) x = -2e9;
    if (x > 2e9) x = 2e9;
    [self set:id value:(int64_t)round(x)];
}

- (int64_t)get:(uint32_t)id {
    return id < _count ? _vals[id] : VT_MISSING;
}

@end

VTUnit VTUnitOf(NSString *n) {
#define SW(p) [n hasPrefix:@p]
#define EW(p) [n hasSuffix:@p]
#define EQ(p) [n isEqualToString:@p]
    if (SW("p.") || EQ("batt.w")) return VTUnitWatts;
    if (SW("fan.")) return VTUnitRPM;
    if (SW("t.") || EW(".temp")) return VTUnitCelsius;
    if (SW("n.") && (EW(".rxtot") || EW(".txtot"))) return VTUnitMiB;
    if (EQ("cpu.mhz")) return VTUnitMHz;
    if (SW("n.") || (SW("d.") && (EW(".r") || EW(".w")))) return VTUnitKiBps;
    if (SW("d.") && EW(".u")) return VTUnitPct;
    if (SW("mem.") || SW("swap.used") || SW("swap.total") || SW("zram.") || EQ("arc.size")) return VTUnitMiB;
    if (SW("g") && (EW(".mem") || EW(".memt"))) return VTUnitMiB;
    if (SW("g") && (EW(".pw") || EW(".pl"))) return VTUnitWatts;
    if (SW("g") && EW(".t")) return VTUnitCelsius;
    if (SW("g") && (EW(".sm") || EW(".mclk"))) return VTUnitMHz;
    if (EQ("load1") || EQ("load5") || EQ("load15")) return VTUnitLoad;
    if (SW("cpu") || SW("c.") || SW("psi.") || EQ("arc.hit") || EW(".u") || EW(".mu") || EQ("batt")) return VTUnitPct;
    return VTUnitCount;
}

NSString *VTUnitSuffix(VTUnit u) {
    switch (u) {
    case VTUnitPct: return @"%";
    case VTUnitMiB: return @"MiB";
    case VTUnitKiBps: return @"KiB/s";
    case VTUnitWatts: return @"W";
    case VTUnitCelsius: return @"C";
    case VTUnitMHz: return @"MHz";
    case VTUnitMBytes: return @"MB";
    case VTUnitRPM: return @"rpm";
    default: return @"";
    }
}

BOOL VTDefaultThreshold(NSString *n, double *out) {
    double t;
    if (EQ("cpu")) t = 90;
    else if (EQ("t.cpu")) t = 85;
    else if (SW("g") && EW(".t")) t = 80;
    else if (SW("g") && EW(".u")) t = 90;
    else if (SW("psi.mem")) t = 10;
    else if (SW("psi.io")) t = 20;
    else if (SW("d.") && EW(".u")) t = 90;
    else return NO;
    *out = t;
    return YES;
#undef SW
#undef EW
#undef EQ
}

#import "VTConfig.h"

#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

VTTiers VTTiersDefault(void) {
    VTTiers t = {
        .raw = {"raw", 1, 3600, 30LL * 86400},
        .m1 = {"1m", 60, 86400, 2LL * 365 * 86400},
        .m15 = {"15m", 900, 7 * 86400, 10LL * 365 * 86400},
    };
    return t;
}

@implementation VTHost
@end

@implementation VTPlugConfig
@end

NSString *VTDefaultSocket(NSString *dataDir) {
    const char *x = getenv("XDG_RUNTIME_DIR");
    if (x) return [NSString stringWithFormat:@"%s/vitals-objc.sock", x];
    return [dataDir stringByAppendingString:@"/sock"];
}

static NSString *expand(NSString *p) {
    if ([p hasPrefix:@"~/"]) return VTHomePath([p substringFromIndex:2]);
    return p;
}

static NSString *trim(NSString *s, NSString *chars) {
    return [s stringByTrimmingCharactersInSet:[NSCharacterSet characterSetWithCharactersInString:chars]];
}

static NSString *unquote(NSString *v) {
    NSUInteger n = v.length;
    if (n >= 2) {
        unichar a = [v characterAtIndex:0];
        if ((a == '"' || a == '\'') && [v characterAtIndex:n - 1] == a) return [v substringWithRange:NSMakeRange(1, n - 2)];
    }
    return v;
}

static NSString *stripComment(NSString *line) {
    unichar inStr = 0;
    for (NSUInteger i = 0; i < line.length; i++) {
        unichar c = [line characterAtIndex:i];
        if (inStr) {
            if (c == inStr) inStr = 0;
        } else if (c == '"' || c == '\'') {
            inStr = c;
        } else if (c == '#') {
            return [line substringToIndex:i];
        }
    }
    return line;
}

static BOOL num(NSString *v, double *out) {
    const char *s = v.UTF8String;
    char *end;
    errno = 0;
    double d = strtod(s, &end);
    if (end == s || *end || errno) return NO;
    *out = d;
    return YES;
}

// a config number as u32 in [lo, hi]: NaN is lo, huge values saturate (Zig main's toU32)
static uint32_t to_u32(double d, uint32_t lo, uint32_t hi) {
    if (!(d >= (double)lo)) return lo;
    if (d >= (double)hi) return hi;
    return (uint32_t)d;
}

static NSArray<NSString *> *parseArray(NSString *v) {
    NSMutableArray *out = [NSMutableArray array];
    for (NSString *item in [trim(v, @" []") componentsSeparatedByString:@","]) {
        NSString *t = unquote(trim(item, @" "));
        if (t.length) [out addObject:t];
    }
    return out;
}

static BOOL duration(NSString *v, int64_t *out) {
    const char *s = v.UTF8String;
    char *end;
    errno = 0;
    long long n = strtoll(s, &end, 10);
    int64_t d;
    if (end != s && !*end && errno == 0) {
        if (__builtin_mul_overflow((int64_t)n, (int64_t)86400, &d)) return NO;
    } else if (end != s && !*end) {
        return NO; // out of i64 range
    } else {
        d = VTParseDuration(v);
        if (d < 0) return NO;
    }
    // now - retention must not overflow
    *out = d < 0 ? 0 : d > VT_SANE_LIMIT ? VT_SANE_LIMIT : d;
    return YES;
}

@implementation VTConfig

- (instancetype)init {
    if ((self = [super init])) {
        _dataDir = @"";
        _socket = @"";
        _interval = VT_MACOS ? 2 : 1;
        _fsyncSeconds = 5;
        _currency = @"$";
        _baselineWatts = 30;
        _psuEfficiency = 0.9;
        _tiers = VTTiersDefault();
        _jobsRetention = 180LL * 86400;
        _listen = @[];
        _hosts = @[];
        _plug = [VTPlugConfig new];
        _plug.kind = @"";
        _plug.url = @"";
        _plug.interval = 10;
        _agentCoordDir = @"";
        _cgroupRoot = @"";
        _jobs = YES;
        _mouse = YES;
        _procArgs = @"local";
        _style = @"btop";
        _memGraphs = @"merged";
        _btopTheme = @"";
        _cacheTTL = 900;
    }
    return self;
}

- (BOOL)applyText:(NSString *)text {
    NSString *section = @"";
    NSMutableArray<VTHost *> *hosts = [NSMutableArray array];
    BOOL ok = YES;
    int lineno = 0;
    for (NSString *rawLine in [text componentsSeparatedByString:@"\n"]) {
        lineno++;
        NSString *line = trim(stripComment(rawLine), @" \t\r");
        if (line.length == 0) continue;
        if ([line hasPrefix:@"["]) {
            section = trim(line, @" []");
            continue;
        }
        NSRange eq = [line rangeOfString:@"="];
        if (eq.location == NSNotFound) {
            VTErr(@"vitals: config line %d: expected key = value\n", lineno);
            ok = NO;
            break;
        }
        NSString *key = unquote(trim([line substringToIndex:eq.location], @" \t"));
        NSString *valRaw = trim([line substringFromIndex:eq.location + 1], @" \t");
        NSString *val = unquote(valRaw);
        double d = 0;
#define K(x) [key isEqualToString:@x]
#define NUM()             \
    if (!num(val, &d)) {  \
        ok = NO;          \
        break;            \
    }
        if (section.length == 0 || [section isEqualToString:@"power"]) {
            if (K("data_dir") || K("dir")) {
                _dataDir = expand(val);
            } else if (K("interval")) {
                NUM();
                _interval = to_u32(d, 1, 3600);
            } else if (K("fsync_seconds")) {
                NUM();
                _fsyncSeconds = to_u32(d, 1, UINT32_MAX);
            } else if (K("price_per_kwh")) {
                NUM();
                _hasPrice = YES;
                _pricePerKwh = d;
            } else if (K("currency")) {
                _currency = val;
            } else if (K("baseline_watts")) {
                NUM();
                _baselineWatts = d;
            } else if (K("psu_efficiency")) {
                NUM();
                _psuEfficiency = d;
            } else if (K("agent_coord_dir")) {
                _agentCoordDir = expand(val);
            } else if (K("cgroup_root")) {
                _cgroupRoot = val;
            } else if (K("jobs")) {
                _jobs = ![val isEqualToString:@"false"];
            } else if (K("style")) {
                _style = val;
            } else if (K("mouse")) {
                _mouse = ![val isEqualToString:@"false"];
            } else if (K("mem_graphs")) {
                _memGraphs = val;
            } else if (K("btop_theme")) {
                _btopTheme = expand(val);
            }
        } else if ([section isEqualToString:@"retention"]) {
            int64_t dd;
            if (!duration(val, &dd)) {
                ok = NO;
                break;
            }
            if (K("raw")) _tiers.raw.retention = dd;
            else if (K("1m")) _tiers.m1.retention = dd;
            else if (K("15m")) _tiers.m15.retention = dd;
            else if (K("jobs")) _jobsRetention = dd;
        } else if ([section isEqualToString:@"cache"]) {
            if (K("ttl")) {
                int64_t dd = VTParseDuration(val);
                if (dd < 0) {
                    ok = NO;
                    break;
                }
                _cacheTTL = dd;
            }
        } else if ([section isEqualToString:@"api"]) {
            if (K("socket")) _socket = expand(val);
            else if (K("listen")) _listen = parseArray(valRaw);
            else if (K("proc_args")) _procArgs = val;
        } else if ([section isEqualToString:@"hosts"]) {
            VTHost *h = [VTHost new];
            h.name = key;
            h.addr = val;
            [hosts addObject:h];
        } else if ([section isEqualToString:@"plug"] || [section isEqualToString:@"power.plug"]) {
            if (K("type")) _plug.kind = val;
            else if (K("url")) _plug.url = val;
            else if (K("channel")) {
                NUM();
                _plug.channel = to_u32(d, 0, UINT32_MAX);
            } else if (K("interval")) {
                NUM();
                _plug.interval = to_u32(d, 1, UINT32_MAX);
            }
        }
#undef K
#undef NUM
    }
    if (hosts.count > 0) _hosts = hosts;
    return ok;
}

- (void)finish {
    if (_dataDir.length == 0) {
        const char *x = getenv("XDG_STATE_HOME");
        _dataDir = x ? [NSString stringWithFormat:@"%s/vitals-objc", x] : VTHomePath(@".local/state/vitals-objc");
    }
    if (_socket.length == 0) _socket = VTDefaultSocket(_dataDir);
    if (_agentCoordDir.length == 0) _agentCoordDir = VTHomePath(@".local/state/agent-coord");
    if (_cgroupRoot.length == 0) {
        unsigned uid = (unsigned)getuid();
        _cgroupRoot = [NSString stringWithFormat:@"/sys/fs/cgroup/user.slice/user-%u.slice/user@%u.service", uid, uid];
    }
    _tiers.raw.interval = _interval;
}

+ (instancetype)loadFromPath:(NSString *)path {
    VTConfig *c = [VTConfig new];
    NSString *p = path;
    if (!p) {
        const char *x = getenv("XDG_CONFIG_HOME");
        p = x ? [NSString stringWithFormat:@"%s/vitals-objc/config.toml", x] : VTHomePath(@".config/vitals-objc/config.toml");
    }
    int err = 0;
    NSData *text = VTReadFile(p, 1 << 20, &err);
    if (!text) {
        if (!(err == ENOENT && !path)) {
            // Zig's error names (sys.errnoErr; an oversized file is Sys)
            const char *name = err == ENOENT ? "NotFound" : err == EEXIST ? "Exists" : (err == EACCES || err == EPERM) ? "Access" : "Sys";
            VTErr(@"vitals: config: %s\n", name);
            return nil;
        }
    } else if (![c applyText:VTStringFromData(text)]) {
        VTErr(@"vitals: config: BadConfig\n");
        return nil;
    }
    [c finish];
    return c;
}

- (NSString *)addressOfHost:(NSString *)name {
    for (VTHost *h in _hosts)
        if ([h.name isEqualToString:name]) return h.addr;
    return nil;
}

@end

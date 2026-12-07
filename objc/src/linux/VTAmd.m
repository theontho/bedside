// AMD GPUs through amdgpu sysfs (port of the AMD part of collect_linux.zig
// via the C port's amd.c).
#import "VTAmd.h"
#import "VTLinuxParse.h"
#import "VTLinuxSys.h"

#include <unistd.h>

#define VT_AMD_MAX 4

typedef struct {
    BOOL apu;
    int busy, vram, gtt, power, metrics, temp;
    uint64_t vramTotal, gttTotal;
    uint32_t ids[10]; // u vram vramt gtt gttt pw cpu soc gfx t
} VTAmdGpu;

@implementation VTAmdGpus {
    VTAmdGpu _g[VT_AMD_MAX];
    NSUInteger _n;
}

- (NSUInteger)count {
    return _n;
}

- (BOOL)apuPowerIds:(NSUInteger)i ids:(uint32_t *)out {
    if (i >= _n || !_g[i].apu) return NO;
    for (int k = 0; k < 4; k++) out[k] = _g[i].ids[5 + k];
    return YES;
}

- (void)dealloc {
    for (NSUInteger i = 0; i < _n; i++) {
        int fds[] = {_g[i].busy, _g[i].vram, _g[i].gtt, _g[i].power, _g[i].metrics, _g[i].temp};
        for (size_t k = 0; k < VT_ARRAY_LEN(fds); k++)
            if (fds[k] >= 0) close(fds[k]);
    }
}

static uint64_t small_u64(NSString *path) {
    NSString *s = VTReadSmall(path);
    if (!s) return 0;
    NSData *b = VTBytes(s);
    uint64_t v;
    return vt_parse_u64(b.bytes, b.length, &v) ? v : 0;
}

- (void)scan:(VTRegistry *)reg {
    if (_n > 0) return;
    for (NSString *card in VTDirNames(@"/sys/class/drm")) {
        if (![card hasPrefix:@"card"] || [card rangeOfString:@"-"].location != NSNotFound) continue;
        if (_n == VT_AMD_MAX) break;
        NSString *dev = [NSString stringWithFormat:@"/sys/class/drm/%@/device", card];
        NSString *vendor = VTReadSmall([dev stringByAppendingString:@"/vendor"]);
        if (![vendor isEqualToString:@"0x1002"]) continue;
        VTAmdGpu *g = &_g[_n];
        memset(g, 0, sizeof *g);
        g->power = g->temp = -1;
        g->busy = vt_open_ro([dev stringByAppendingString:@"/gpu_busy_percent"]);
        g->vram = vt_open_ro([dev stringByAppendingString:@"/mem_info_vram_used"]);
        g->gtt = vt_open_ro([dev stringByAppendingString:@"/mem_info_gtt_used"]);
        g->metrics = vt_open_ro([dev stringByAppendingString:@"/gpu_metrics"]);
        g->vramTotal = small_u64([dev stringByAppendingString:@"/mem_info_vram_total"]);
        g->gttTotal = small_u64([dev stringByAppendingString:@"/mem_info_gtt_total"]);
        g->apu = g->vramTotal <= ((uint64_t)2 << 30);
        // hwmon power + temp (the first hwmon entry)
        NSString *hdir = [dev stringByAppendingString:@"/hwmon"];
        NSArray<NSString *> *hw = VTDirNames(hdir);
        if (hw.count > 0) {
            NSString *h = [hdir stringByAppendingPathComponent:hw[0]];
            g->power = vt_open_ro([h stringByAppendingString:@"/power1_average"]);
            if (g->power < 0) g->power = vt_open_ro([h stringByAppendingString:@"/power1_input"]);
            g->temp = vt_open_ro([h stringByAppendingString:@"/temp1_input"]);
        }
        static NSString *const names[10] = {@"u", @"vram", @"vramt", @"gtt", @"gttt", @"pw", nil, nil, nil, @"t"};
        for (int k = 0; k < 10; k++) {
            if (!names[k]) continue;
            g->ids[k] = [reg scale:k == 5 ? 10 : 1 format:@"a%lu.%@", (unsigned long)_n, names[k]];
        }
        if (g->apu) {
            // on an APU the package power replaces a<i>.pw
            g->ids[5] = [reg add:@"p.apu" scale:10];
            g->ids[6] = [reg add:@"p.apu.cpu" scale:10];
            g->ids[7] = [reg add:@"p.apu.soc" scale:10];
            g->ids[8] = [reg add:@"p.apu.gfx" scale:10];
        }
        _n++;
    }
}

static int64_t mib(uint64_t b) { return (int64_t)(b >> 20); }

- (void)sample:(VTSample *)s {
    for (NSUInteger i = 0; i < _n; i++) {
        VTAmdGpu *g = &_g[i];
        uint64_t v;
        int64_t sv;
        if (g->busy >= 0 && vt_read_u64_fd(g->busy, &v)) [s set:g->ids[0] value:v > INT64_MAX ? INT64_MAX : (int64_t)v];
        if (g->vram >= 0 && vt_read_u64_fd(g->vram, &v)) [s set:g->ids[1] value:mib(v)];
        [s set:g->ids[2] value:mib(g->vramTotal)];
        if (g->gtt >= 0 && vt_read_u64_fd(g->gtt, &v)) [s set:g->ids[3] value:mib(v)];
        [s set:g->ids[4] value:mib(g->gttTotal)];
        if (g->temp >= 0 && vt_read_i64_fd(g->temp, &sv))
            [s set:g->ids[9] value:vt_div_floor(vt_sat_add(sv, 500), 1000)];
        BOOL hasPw = NO;
        double pw = 0;
        if (g->power >= 0 && vt_read_u64_fd(g->power, &v)) {
            hasPw = YES;
            pw = (double)v / 1e6;
        }
        if (g->apu && g->metrics >= 0) {
            char mb[512];
            long n = vt_pread_small(g->metrics, mb, sizeof mb);
            VTApuSplit sp;
            if (n > 0 && vt_parse_gpu_metrics_v2((const uint8_t *)mb, (size_t)n, &sp)) {
                if (sp.hasSocket) {
                    pw = sp.socket;
                    hasPw = YES;
                }
                [s set:g->ids[6] scale:10 real:sp.cpu];
                if (sp.hasGfx) {
                    [s set:g->ids[8] scale:10 real:sp.gfx];
                    [s set:g->ids[7] scale:10 real:sp.soc - sp.gfx > 0 ? sp.soc - sp.gfx : 0];
                } else {
                    [s set:g->ids[7] scale:10 real:sp.soc];
                }
            }
        }
        if (hasPw) [s set:g->ids[5] scale:10 real:pw];
    }
}

- (void)appendInfo:(NSMutableString *)out {
    for (NSUInteger i = 0; i < _n; i++)
        [out appendFormat:@"gpu.a%lu=%@\n", (unsigned long)i, _g[i].apu ? @"Radeon (integrated)" : @"Radeon"];
}

@end

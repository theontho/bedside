// vitals-objc: entry point and command-line parsing (the same CLI as vitals).
#import "VTCollect.h"
#import "VTConfig.h"
#import "VTDaemon.h"
#import "VTDev.h"
#import "VTImport.h"
#import "VTJobs.h"
#import "VTReport.h"
#import "VTStatus.h"
#import "VTTui.h"

#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static const char usage[] =
    "vitals: compact system stats daemon and TUI\n"
    "\n"
    "usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)\n"
    "       vitals --version | --help\n"
    "              [--style btop|classic]                   TUI look (b toggles it; config: style)\n"
    "              [--privacy 1|2]                          for screenshots: 1 hides host names and\n"
    "                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)\n"
    "              [--fleet]                                every host at once (f toggles it)\n"
    "              [--no-mouse]                             no clicks/wheel; the terminal keeps its\n"
    "                                                       own selection (config: mouse = false)\n"
    "       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API\n"
    "       vitals status                                     daemon and storage status\n"
    "       vitals summary --since 7d [--json]                metric statistics, power and cost\n"
    "       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency\n"
    "       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv\n"
    "       vitals fsck                                       verify stored chunks\n"
    "       vitals import-host-telemetry DIR                  import host-telemetry archives\n";

@interface VTArgs : NSObject
@property(nonatomic, copy) NSArray<NSString *> *list;
@end

@implementation VTArgs

// Value of --name (or --name=value) anywhere in the arguments.
- (NSString *)opt:(NSString *)name {
    NSString *prefix = [name stringByAppendingString:@"="];
    for (NSUInteger i = 0; i < _list.count; i++) {
        NSString *x = _list[i];
        if ([x isEqualToString:name] && i + 1 < _list.count) return _list[i + 1];
        if ([x hasPrefix:prefix]) return [x substringFromIndex:prefix.length];
    }
    return nil;
}

- (BOOL)flag:(NSString *)name {
    return [_list containsObject:name];
}

@end

static uint64_t u64opt(VTArgs *a, NSString *name, uint64_t dflt) {
    NSString *v = [a opt:name];
    return v ? strtoull(v.UTF8String, NULL, 10) : dflt;
}

static int run(int argc, char **argv) {
    // every command, not only the TUI and the daemon (status, summary and
    // jobs talk to the daemon too)
    VTIgnoreSigpipe();
    NSMutableArray<NSString *> *list = [NSMutableArray array];
    for (int i = 1; i < argc; i++) [list addObject:VTString(argv[i], strlen(argv[i]))];
    VTArgs *args = [VTArgs new];
    args.list = list;
    if ([args flag:@"-h"] || [args flag:@"--help"]) {
        VTOutC(usage);
        VTOutFlush();
        return 0;
    }
    if ([args flag:@"-V"] || [args flag:@"--version"]) {
        VTOutC("vitals " VT_VERSION " (vitals-objc)\n");
        VTOutFlush();
        return 0;
    }
    // reject unknown options rather than ignoring them; the command and its
    // arguments are the words that are not options or option values,
    // wherever they are (`vitals --data D daemon`)
    NSString *bad = nil;
    NSArray<NSString *> *pos = VTSplitArgs(list, &bad);
    if (!pos) {
        VTErr(@"vitals: unknown option %@\n\n%s", bad, usage);
        return 2;
    }
    VTConfig *cfg = [VTConfig loadFromPath:[args opt:@"--config"]];
    if (!cfg) return 2;
    NSString *v;
    if ((v = [args opt:@"--data"])) cfg.dataDir = v;
    if ((v = [args opt:@"--socket"])) cfg.socket = v;
    if ((v = [args opt:@"--listen"])) {
        // vitals-objc extension: lets a second daemon serve its own port
        // without touching the shared config; "none" turns TCP off
        NSMutableArray *l = [NSMutableArray array];
        for (NSString *a in [v componentsSeparatedByString:@","])
            if (a.length && ![a isEqualToString:@"none"]) [l addObject:a];
        cfg.listen = l;
    }
    if ((v = [args opt:@"--interval"])) {
        char *e;
        long iv = strtol(v.UTF8String, &e, 10);
        // as Zig main: a number is clamped to 1..3600, anything else keeps the config's
        if (*v.UTF8String && !*e && iv >= 0 && iv <= (long)UINT32_MAX) {
            cfg.interval = (uint32_t)(iv < 1 ? 1 : iv > 3600 ? 3600 : iv);
            VTTiers t = cfg.tiers;
            t.raw.interval = cfg.interval;
            cfg.tiers = t;
        }
    }
    NSString *cmd = pos.count > 0 ? pos[0] : @"tui";
    if ([cmd isEqualToString:@"tui"]) {
        VTTuiOptions *o = [VTTuiOptions new];
        o.dump = [args opt:@"--dump"];
        if (!o.dump && (o.dump = [args opt:@"--dump-ansi"])) o.dumpAnsi = YES;
        if (!o.dump && (!isatty(0) || !isatty(1))) {
            VTErr(@"vitals: the TUI needs a terminal (use --dump WxH for text output)\n");
            return 2;
        }
        if (o.dump && !VTParseDumpSize(o.dump, NULL, NULL)) {
            VTErr(@"vitals: bad --dump size '%@' (want WxH)\n", o.dump);
            return 2;
        }
        if ((v = [args opt:@"--zoom"])) o.zoom = atoi(v.UTF8String);
        o.jobs = [args flag:@"--jobs"];
        o.style = [args opt:@"--style"];
        o.fleet = [args flag:@"--fleet"];
        if ((v = [args opt:@"--privacy"])) {
            char *e;
            long pv = strtol(v.UTF8String, &e, 10);
            o.privacy = (*e || e == v.UTF8String || pv < 0 || pv > 255) ? 1 : (int)MIN(pv, 2);
        }
        o.keys = [args opt:@"--keys"];
        o.noMouse = [args flag:@"--no-mouse"];
        if ((v = [args opt:@"--scroll"])) {
            uint64_t sc;
            if (!VTParseUsize(v, &sc)) {
                VTErr(@"vitals: --scroll takes a number of rows\n");
                return 2;
            }
            o.scroll = (size_t)sc;
        }
        return VTTuiMain(cfg, [args opt:@"--host"], o);
    }
    if ([cmd isEqualToString:@"daemon"]) return VTDaemonMain(cfg);
    if ([cmd isEqualToString:@"summary"]) return VTCmdSummary(cfg, [args opt:@"--host"], [args opt:@"--since"], [args flag:@"--json"]);
    if ([cmd isEqualToString:@"jobs"])
        return VTCmdJobs(cfg, [args opt:@"--host"], [args opt:@"--since"], [args opt:@"--by"], [args flag:@"--json"]);
    if ([cmd isEqualToString:@"export"])
        return VTCmdExport(cfg, [args opt:@"--host"], [args opt:@"--since"], [args opt:@"--until"], [args opt:@"--step"],
                           [args opt:@"--metrics"], [args flag:@"--wall"]);
    if ([cmd isEqualToString:@"status"]) return VTCmdStatus(cfg);
    if ([cmd isEqualToString:@"fsck"]) return VTCmdFsck(cfg) > 0 ? 1 : 0;
    if ([cmd isEqualToString:@"chunk-stats"]) return VTCmdChunkStats(pos.count > 1 ? pos[1] : @"");
    if ([cmd isEqualToString:@"recode"]) return pos.count > 2 ? VTDevRecode(pos[1], pos[2]) : 2;
    if ([cmd isEqualToString:@"rebuild-rollups"]) return pos.count > 2 ? VTDevRebuildRollups(cfg, pos[1], pos[2]) : 2;
    if ([cmd isEqualToString:@"fuzz-chunks"])
        return VTDevFuzzChunks([args opt:@"--from"], [args opt:@"--out"], u64opt(args, @"-n", 10000), u64opt(args, @"--seed", 7));
    if ([cmd isEqualToString:@"fuzz-wal"]) return VTDevFuzzWal(u64opt(args, @"-n", 2000), u64opt(args, @"--seed", 7));
    if ([cmd isEqualToString:@"bench-sample"])
        return VTDevBenchSample((size_t)u64opt(args, @"-n", 20), (unsigned)u64opt(args, @"--sleep-ms", 100));
    if ([cmd isEqualToString:@"bench-jobs"]) {
        [VTJobTracker bench:cfg iterations:(int)u64opt(args, @"-n", 20)];
        return 0;
    }
    if ([cmd isEqualToString:@"import-host-telemetry"]) {
        if (pos.count < 2) {
            VTErr(@"usage: vitals import-host-telemetry DIR [--data DIR]\n");
            return 2;
        }
        return VTImportHostTelemetry(cfg, pos[1]);
    }
    VTErr(@"vitals: unknown command '%@'\n\n%s", cmd, usage);
    return 2;
}

int main(int argc, char **argv) {
    int rc;
    @autoreleasepool {
        rc = run(argc, argv);
    }
    VTExitProcess(rc); // not a plain return: see VTExitProcess
}

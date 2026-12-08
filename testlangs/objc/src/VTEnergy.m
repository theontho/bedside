#import "VTEnergy.h"

BOOL VTIsGpuPower(NSString *n) {
    if (n.length < 5) return NO;
    unichar a = [n characterAtIndex:0], b = [n characterAtIndex:1];
    if (!(a == 'g' || a == 'a') || !(b >= '0' && b <= '9')) return NO;
    return [n hasSuffix:@".pw"];
}

BOOL VTEnergyWall(VTLookup look, NSArray<NSString *> *names, VTEnergyParams p, double *w, VTPowerMethod *m) {
    double v;
    if (look(@"p.wall", &v)) {
        *w = v;
        *m = VTPowerPlug;
        return YES;
    }
    if (look(@"p.sys", &v)) {
        *w = v;
        *m = VTPowerSystem;
        return YES;
    }
    BOOL have = NO;
    double parts = 0;
    if (look(@"p.apu", &v)) {
        parts = v;
        have = YES;
    } else if (look(@"p.cpu", &v)) {
        parts = v;
        have = YES;
        double x;
        if (look(@"p.gpu", &x)) parts += x;
        if (look(@"p.ane", &x)) parts += x;
        if (look(@"p.dram", &x)) parts += x;
    } else {
        if (look(@"p.pkg", &v)) {
            parts = v;
            have = YES;
        }
        for (NSString *n in names) {
            if (!VTIsGpuPower(n)) continue;
            if (look(n, &v)) {
                parts += v;
                have = YES;
            }
        }
    }
    if (!have) return NO;
    double eff = p.psuEfficiency > 0.1 ? p.psuEfficiency : 0.1;
    *w = (parts + p.baselineWatts) / eff;
    *m = VTPowerEstimate;
    return YES;
}

NSArray<NSString *> *VTEnergyInputs(NSArray<NSString *> *names) {
    static NSSet *fixed;
    if (!fixed) fixed = [NSSet setWithObjects:@"p.wall", @"p.sys", @"p.apu", @"p.cpu", @"p.gpu", @"p.ane", @"p.dram", @"p.pkg", nil];
    NSMutableArray *out = [NSMutableArray array];
    for (NSString *n in names)
        if (VTIsGpuPower(n) || [fixed containsObject:n]) [out addObject:n];
    return out;
}

NSString *VTPowerMethodText(VTPowerMethod m) {
    switch (m) {
    case VTPowerPlug: return @"measured at the wall (smart plug)";
    case VTPowerSystem: return @"whole machine (battery controller)";
    default: return @"estimated: (measured parts + baseline) / PSU efficiency";
    }
}

NSString *VTPowerMethodTag(VTPowerMethod m) {
    switch (m) {
    case VTPowerPlug: return @"plug";
    case VTPowerSystem: return @"system";
    default: return @"estimate";
    }
}

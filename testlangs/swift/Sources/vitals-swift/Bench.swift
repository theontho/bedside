// Development: collector cost per sample (`bench-sample`), same output as Zig.

func benchSample(_ args: Args) -> Int32 {
    let n = max(1, Int(args.opt("-n") ?? "20") ?? 20)
    let pause = Int(args.opt("--sleep-ms") ?? "100") ?? 100
    let reg = Registry()
    let col: Collector
    do {
        col = try Collector(reg)
    } catch {
        fail(error)
    }
    let s = Sample()
    s.reset(reg.count, now())
    col.sample(reg, s)
    col.setProfile(true)
    let t0 = monoNs()
    let c0 = processCpuUs()
    for _ in 0..<n {
        sleepMs(pause)
        s.reset(reg.count, now())
        col.sample(reg, s)
    }
    let el = monoNs() &- t0 &- UInt64(n * pause) * 1_000_000
    let cpu = processCpuUs() - c0
    var out = Out()
    out.put("\(reg.count) series, \(n) samples, avg \(el / UInt64(n) / 1000) us/sample wall, \(divFloor(cpu, Int64(n))) us/sample CPU\n")
    for (name, ns) in col.profile() {
        if isLinux {
            out.put("  \(rpad(name, 9)) \(ns / UInt64(n) / 1000) us\n")
        } else {
            out.put("  \(name): \(ns / UInt64(n + 1) / 1000) us\n")
        }
    }
    for (i, sr) in reg.list.enumerated() {
        let v = s.get(i)
        out.put(v == MISSING ? "\(sr.name)=-  " : "\(sr.name)=\(v)/\(sr.scale)  ")
    }
    out.put("\n")
    out.flush()
    return 0
}

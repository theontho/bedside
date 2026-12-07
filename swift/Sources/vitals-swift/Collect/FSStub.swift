// STUB (replaced by the filesystem collector port, Collect/FS.swift).
final class FsCollector {
    init() {}
    /// fs.<label>.used / .size series (every 30 s or so; see fs.zig).
    func sample(_ reg: Registry, _ s: Sample, _ nowNs: UInt64) {}
    /// fs.<label>=mount and fs.<label>.dev=... info lines.
    func info(_ out: inout String) {}
}

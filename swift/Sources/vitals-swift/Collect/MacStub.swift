// STUB (replaced by the macOS collector port).
#if os(macOS)
final class MacCollector: Collecting {
    var shared = Shared()
    init(_ reg: Registry) throws { reg.add("cpu", 10) }
    func sample(_ reg: Registry, _ s: Sample) {}
    func info(_ out: inout String) { out += "os=macos\n" }
    func setProfile(_ on: Bool) {}
    func profile() -> [(String, UInt64)] { [] }
}
#endif

// STUB (replaced by the Linux collector port).
#if os(Linux)
final class LinuxCollector: Collecting {
    var shared = Shared()
    init(_ reg: Registry) throws { reg.add("cpu", 10) }
    func sample(_ reg: Registry, _ s: Sample) {}
    func info(_ out: inout String) { out += "os=linux\n" }
    func setProfile(_ on: Bool) {}
    func profile() -> [(String, UInt64)] { [] }
}
#endif

// macOS FFI: sysctl, CoreFoundation helpers, IOKit, the AppleSMC user
// client, and the private IOReport / IOHIDEventSystem / SystemConfiguration
// symbols, resolved with dlopen/dlsym (the SDK ships no stubs for them).
// CoreFoundation objects are ARC-managed in Swift; the dlsym'd functions are
// typed with Unmanaged<> results so "Create/Copy" (+1) and "Get" (+0)
// results are each released exactly once.
#if os(macOS)
import CoreFoundation
import IOKit

// ---------------------------------------------------------------- sysctl

func sysctlValue<T: FixedWidthInteger>(_ name: String, _ type: T.Type) -> T? {
    var v: T = 0
    var len = MemoryLayout<T>.size
    if sysctlbyname(name, &v, &len, nil, 0) != 0 { return nil }
    return v
}

/// A string sysctl, sized by a first call (no fixed buffer).
func sysctlString(_ name: String) -> String? {
    var len = 0
    if sysctlbyname(name, nil, &len, nil, 0) != 0 || len == 0 { return nil }
    var buf = [UInt8](repeating: 0, count: len + 1)
    if sysctlbyname(name, &buf, &len, nil, 0) != 0 || len == 0 { return nil }
    let n = buf.firstIndex(of: 0) ?? len
    return String(decoding: buf[0..<min(n, len)], as: UTF8.self)
}

// ---------------------------------------------------------------- CoreFoundation

/// A CFString (ARC-managed).
func cfstr(_ s: String) -> CFString {
    CFStringCreateWithCString(nil, s, CFStringBuiltInEncodings.UTF8.rawValue)
}

/// Swift String from a CFString-typed object ("" if it is not a string).
func cfString(_ x: CFTypeRef?) -> String {
    guard let x = x, CFGetTypeID(x) == CFStringGetTypeID() else { return "" }
    let s = unsafeDowncast(x, to: CFString.self)
    if let p = CFStringGetCStringPtr(s, CFStringBuiltInEncodings.UTF8.rawValue) { return String(cString: p) }
    let n = CFStringGetLength(s)
    let cap = CFStringGetMaximumSizeForEncoding(n, CFStringBuiltInEncodings.UTF8.rawValue) + 1
    var buf = [CChar](repeating: 0, count: cap)
    if !CFStringGetCString(s, &buf, cap, CFStringBuiltInEncodings.UTF8.rawValue) { return "" }
    return cString(buf)
}

func cfString(_ u: Unmanaged<CFString>?) -> String {
    guard let u = u else { return "" }
    return cfString(u.takeUnretainedValue())
}

/// Integer value of a CFNumber or CFBoolean.
func cfInt(_ x: CFTypeRef?) -> Int64? {
    guard let x = x else { return nil }
    let t = CFGetTypeID(x)
    if t == CFBooleanGetTypeID() { return CFBooleanGetValue(unsafeDowncast(x, to: CFBoolean.self)) ? 1 : 0 }
    if t != CFNumberGetTypeID() { return nil }
    var out: Int64 = 0
    if !CFNumberGetValue(unsafeDowncast(x, to: CFNumber.self), .sInt64Type, &out) { return nil }
    return out
}

/// dict[key] (unretained; the dictionary keeps it alive).
func cfGet(_ d: CFDictionary, _ key: CFString) -> CFTypeRef? {
    guard let p = CFDictionaryGetValue(d, Unmanaged.passUnretained(key).toOpaque()) else { return nil }
    return Unmanaged<CFTypeRef>.fromOpaque(p).takeUnretainedValue()
}

func cfDictInt(_ d: CFDictionary, _ key: CFString) -> Int64? { cfInt(cfGet(d, key)) }

func cfIsDict(_ x: CFTypeRef) -> Bool { CFGetTypeID(x) == CFDictionaryGetTypeID() }

func cfArrayItems(_ a: CFArray) -> [CFTypeRef] {
    let n = CFArrayGetCount(a)
    var out: [CFTypeRef] = []
    out.reserveCapacity(n)
    for i in 0..<n {
        if let p = CFArrayGetValueAtIndex(a, i) { out.append(Unmanaged<CFTypeRef>.fromOpaque(p).takeUnretainedValue()) }
    }
    return out
}

/// An IORegistry property (+1 from IOKit, handed to ARC).
func ioProperty(_ obj: io_object_t, _ key: CFString) -> CFTypeRef? {
    IORegistryEntryCreateCFProperty(obj, key, kCFAllocatorDefault, 0)?.takeRetainedValue()
}

// ---------------------------------------------------------------- dlsym

let RTLD_DEFAULT_ = UnsafeMutableRawPointer(bitPattern: -2)

func symbol<T>(_ h: UnsafeMutableRawPointer?, _ name: String, _ type: T.Type) -> T? {
    guard let p = dlsym(h, name) else { return nil }
    return unsafeBitCast(p, to: type)
}

// ---------------------------------------------------------------- SMC
// AppleSMC user client (no root needed), as used by macmon: open the
// "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t
// (80 bytes; built as raw bytes so the C layout is explicit).

func fourcc(_ k: String) -> UInt32 {
    let b = Array(k.utf8)
    return UInt32(b[0]) << 24 | UInt32(b[1]) << 16 | UInt32(b[2]) << 8 | UInt32(b[3])
}

final class Smc {
    let conn: io_connect_t

    private init(conn: io_connect_t) { self.conn = conn }

    deinit { IOServiceClose(conn) }

    static func open() -> Smc? {
        var it: io_iterator_t = 0
        if IOServiceGetMatchingServices(0, IOServiceMatching("AppleSMC"), &it) != KERN_SUCCESS { return nil }
        defer { IOObjectRelease(it) }
        while true {
            let o = IOIteratorNext(it)
            if o == 0 { return nil }
            defer { IOObjectRelease(o) }
            var nb = [CChar](repeating: 0, count: 128)
            if IORegistryEntryGetName(o, &nb) != KERN_SUCCESS { continue }
            if cString(nb) != "AppleSMCKeysEndpoint" { continue }
            var conn: io_connect_t = 0
            if IOServiceOpen(o, mach_task_self_, 0, &conn) != KERN_SUCCESS { return nil }
            return Smc(conn: conn)
        }
    }

    private func call(_ input: [UInt8]) -> [UInt8]? {
        var out = [UInt8](repeating: 0, count: 80)
        var sz = 80
        let r = input.withUnsafeBytes { ip in
            out.withUnsafeMutableBytes { op in
                IOConnectCallStructMethod(conn, 2, ip.baseAddress, 80, op.baseAddress, &sz)
            }
        }
        if r != KERN_SUCCESS || out[40] != 0 { return nil }
        return out
    }

    /// The key at `index` (0 ..< keyCount), for enumeration.
    func keyAt(_ index: UInt32) -> UInt32? {
        var req = Smc.request(key: 0, cmd: 8)
        for i in 0..<4 { req[44 + i] = UInt8(truncatingIfNeeded: index >> (8 * UInt32(i))) }
        guard let out = call(req) else { return nil }
        return le32(out, 0)
    }

    /// Number of keys ('#KEY', big-endian ui32).
    func keyCount() -> UInt32 {
        let k = fourcc("#KEY")
        guard let inf = keyInfo(k), let out = call(Smc.request(key: k, size: inf.0, type: inf.1, cmd: 5)) else { return 0 }
        return UInt32(out[48]) << 24 | UInt32(out[49]) << 16 | UInt32(out[50]) << 8 | UInt32(out[51])
    }

    static func numericType(_ info: (UInt32, UInt32)) -> Bool {
        switch info.1 {
        case fourcc("flt "): return info.0 == 4
        case fourcc("sp78"), fourcc("fpe2"), fourcc("ui16"): return info.0 == 2
        case fourcc("ui8 "): return info.0 == 1
        case fourcc("ui32"): return info.0 == 4
        default: return false
        }
    }

    /// Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
    /// (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
    func readValue(_ key: UInt32, _ info: (UInt32, UInt32)) -> Double? {
        if !Smc.numericType(info) { return nil }
        if info.1 == fourcc("flt ") { return readFloat(key, info).map { Double($0) } }
        guard let out = call(Smc.request(key: key, size: info.0, type: info.1, cmd: 5)) else { return nil }
        let b0 = UInt16(out[48]), b1 = UInt16(out[49])
        switch info.1 {
        case fourcc("sp78"): return Double(Int16(bitPattern: b0 << 8 | b1)) / 256
        case fourcc("fpe2"): return Double(b0 << 8 | b1) / 4
        case fourcc("ui8 "): return Double(out[48])
        case fourcc("ui16"): return Double(b0 << 8 | b1)
        case fourcc("ui32"): return Double(UInt32(out[48]) << 24 | UInt32(out[49]) << 16 | UInt32(out[50]) << 8 | UInt32(out[51]))
        default: return nil
        }
    }

    private static func request(key: UInt32, size: UInt32 = 0, type: UInt32 = 0, cmd: UInt8) -> [UInt8] {
        var b = [UInt8](repeating: 0, count: 80)
        func put32(_ at: Int, _ v: UInt32) {
            for i in 0..<4 { b[at + i] = UInt8(truncatingIfNeeded: v >> (8 * UInt32(i))) }
        }
        put32(0, key)
        put32(28, size)
        put32(32, type)
        b[42] = cmd
        return b
    }

    /// Key info (size, type) for `key`, or nil if the key does not exist.
    func keyInfo(_ key: UInt32) -> (UInt32, UInt32)? {
        guard let out = call(Smc.request(key: key, cmd: 9)) else { return nil }
        return (le32(out, 28), le32(out, 32))
    }

    /// Read a 'flt ' key (little-endian f32). `info` comes from keyInfo.
    func readFloat(_ key: UInt32, _ info: (UInt32, UInt32)) -> Float? {
        if info.0 != 4 || info.1 != fourcc("flt ") { return nil }
        guard let out = call(Smc.request(key: key, size: info.0, type: info.1, cmd: 5)) else { return nil }
        let v = Float(bitPattern: le32(out, 48))
        return v.isFinite ? v : nil
    }
}

// ---------------------------------------------------------------- IOReport

struct IOReport {
    typealias CopyChannels = @convention(c) (CFString?, CFString?, UInt64, UInt64, UInt64) -> Unmanaged<CFDictionary>?
    typealias Merge = @convention(c) (CFDictionary, CFDictionary, CFTypeRef?) -> Void
    typealias Subscribe = @convention(c) (UnsafeRawPointer?, CFMutableDictionary, UnsafeMutablePointer<Unmanaged<CFMutableDictionary>?>, UInt64, CFTypeRef?) -> Unmanaged<CFTypeRef>?
    typealias Samples = @convention(c) (CFTypeRef, CFMutableDictionary, CFTypeRef?) -> Unmanaged<CFDictionary>?
    typealias Delta = @convention(c) (CFDictionary, CFDictionary, CFTypeRef?) -> Unmanaged<CFDictionary>?
    typealias GetStr = @convention(c) (CFDictionary) -> Unmanaged<CFString>?
    typealias GetInt = @convention(c) (CFDictionary, Int32) -> Int64
    typealias GetCount = @convention(c) (CFDictionary) -> Int32
    typealias GetStateName = @convention(c) (CFDictionary, Int32) -> Unmanaged<CFString>?

    let copyChannelsInGroup: CopyChannels
    let mergeChannels: Merge
    let createSubscription: Subscribe
    let createSamples: Samples
    let createSamplesDelta: Delta
    let channelGetGroup: GetStr
    let channelGetChannelName: GetStr
    let channelGetUnitLabel: GetStr
    let simpleGetIntegerValue: GetInt
    let stateGetCount: GetCount
    let stateGetNameForIndex: GetStateName
    let stateGetResidency: GetInt

    static func load() -> IOReport? {
        guard let h = dlopen("/usr/lib/libIOReport.dylib", RTLD_LAZY) else { return nil }
        guard let a = symbol(h, "IOReportCopyChannelsInGroup", CopyChannels.self),
              let b = symbol(h, "IOReportMergeChannels", Merge.self),
              let c = symbol(h, "IOReportCreateSubscription", Subscribe.self),
              let d = symbol(h, "IOReportCreateSamples", Samples.self),
              let e = symbol(h, "IOReportCreateSamplesDelta", Delta.self),
              let f = symbol(h, "IOReportChannelGetGroup", GetStr.self),
              let g = symbol(h, "IOReportChannelGetChannelName", GetStr.self),
              let i = symbol(h, "IOReportChannelGetUnitLabel", GetStr.self),
              let j = symbol(h, "IOReportSimpleGetIntegerValue", GetInt.self),
              let k = symbol(h, "IOReportStateGetCount", GetCount.self),
              let l = symbol(h, "IOReportStateGetNameForIndex", GetStateName.self),
              let m = symbol(h, "IOReportStateGetResidency", GetInt.self)
        else { return nil }
        return IOReport(copyChannelsInGroup: a, mergeChannels: b, createSubscription: c, createSamples: d,
                        createSamplesDelta: e, channelGetGroup: f, channelGetChannelName: g, channelGetUnitLabel: i,
                        simpleGetIntegerValue: j, stateGetCount: k, stateGetNameForIndex: l, stateGetResidency: m)
    }
}

// ---------------------------------------------------------------- IOHIDEventSystem

struct Hid {
    typealias ClientCreate = @convention(c) (CFAllocator?) -> Unmanaged<CFTypeRef>?
    typealias SetMatching = @convention(c) (CFTypeRef, CFDictionary) -> Int32
    typealias CopyServices = @convention(c) (CFTypeRef) -> Unmanaged<CFArray>?
    typealias CopyProperty = @convention(c) (CFTypeRef, CFString) -> Unmanaged<CFTypeRef>?
    typealias CopyEvent = @convention(c) (CFTypeRef, Int64, Int32, Int64) -> Unmanaged<CFTypeRef>?
    typealias FloatValue = @convention(c) (CFTypeRef, Int32) -> Double

    let clientCreate: ClientCreate
    let setMatching: SetMatching
    let copyServices: CopyServices
    let serviceCopyProperty: CopyProperty
    let serviceCopyEvent: CopyEvent
    let eventGetFloatValue: FloatValue

    static func load() -> Hid? {
        guard let h = dlopen("/System/Library/Frameworks/IOKit.framework/IOKit", RTLD_LAZY) else { return nil }
        guard let a = symbol(h, "IOHIDEventSystemClientCreate", ClientCreate.self),
              let b = symbol(h, "IOHIDEventSystemClientSetMatching", SetMatching.self),
              let c = symbol(h, "IOHIDEventSystemClientCopyServices", CopyServices.self),
              let d = symbol(h, "IOHIDServiceClientCopyProperty", CopyProperty.self),
              let e = symbol(h, "IOHIDServiceClientCopyEvent", CopyEvent.self),
              let f = symbol(h, "IOHIDEventGetFloatValue", FloatValue.self)
        else { return nil }
        return Hid(clientCreate: a, setMatching: b, copyServices: c, serviceCopyProperty: d, serviceCopyEvent: e, eventGetFloatValue: f)
    }
}

// ---------------------------------------------------------------- SystemConfiguration

struct SC {
    typealias CopyAll = @convention(c) () -> Unmanaged<CFArray>?
    typealias GetStr = @convention(c) (CFTypeRef) -> Unmanaged<CFString>?

    let copyAll: CopyAll
    let getBSDName: GetStr
    let getType: GetStr

    static func load() -> SC? {
        guard let h = dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", RTLD_LAZY),
              let a = symbol(h, "SCNetworkInterfaceCopyAll", CopyAll.self),
              let b = symbol(h, "SCNetworkInterfaceGetBSDName", GetStr.self),
              let c = symbol(h, "SCNetworkInterfaceGetInterfaceType", GetStr.self)
        else { return nil }
        return SC(copyAll: a, getBSDName: b, getType: c)
    }
}

// ---------------------------------------------------------------- notify(3), libproc

struct Notify {
    typealias RegisterCheck = @convention(c) (UnsafePointer<CChar>, UnsafeMutablePointer<Int32>) -> UInt32
    typealias GetState = @convention(c) (Int32, UnsafeMutablePointer<UInt64>) -> UInt32
    let registerCheck: RegisterCheck
    let getState: GetState

    static func load() -> Notify? {
        guard let a = symbol(RTLD_DEFAULT_, "notify_register_check", RegisterCheck.self),
              let b = symbol(RTLD_DEFAULT_, "notify_get_state", GetState.self) else { return nil }
        return Notify(registerCheck: a, getState: b)
    }
}

struct LibProc {
    typealias ListAllPids = @convention(c) (UnsafeMutableRawPointer?, Int32) -> Int32
    typealias Name = @convention(c) (Int32, UnsafeMutableRawPointer?, UInt32) -> Int32
    let listAllPids: ListAllPids
    let name: Name

    static func load() -> LibProc? {
        guard let a = symbol(RTLD_DEFAULT_, "proc_listallpids", ListAllPids.self),
              let b = symbol(RTLD_DEFAULT_, "proc_name", Name.self) else { return nil }
        return LibProc(listAllPids: a, name: b)
    }
}

// ---------------------------------------------------------------- interface counters

/// One RTM_IFINFO2 message from sysctl NET_RT_IFLIST2 (struct if_msghdr2
/// with struct if_data64 at offset 32: ibytes at +64, obytes at +72).
struct RtEntry {
    var index: UInt32
    var flags: UInt32
    var ibytes: UInt64
    var obytes: UInt64
}

/// Read the interface list; the buffer grows to what sysctl says it needs
/// (Zig's first version used a fixed 64 KiB and lost every series when
/// it was too small).
func rtEntries(_ buf: inout [UInt8]) -> [RtEntry] {
    var mib: [Int32] = [CTL_NET, PF_ROUTE, 0, 0, NET_RT_IFLIST2, 0]
    var need = 0
    if sysctl(&mib, 6, nil, &need, nil, 0) == 0 && need > buf.count {
        buf = [UInt8](repeating: 0, count: need + need / 4)
    }
    var len = buf.count
    var r = buf.withUnsafeMutableBytes { sysctl(&mib, 6, $0.baseAddress, &len, nil, 0) }
    if r != 0 && errno == ENOMEM {
        // grew between the two calls
        buf = [UInt8](repeating: 0, count: buf.count * 2)
        len = buf.count
        r = buf.withUnsafeMutableBytes { sysctl(&mib, 6, $0.baseAddress, &len, nil, 0) }
    }
    if r != 0 { return [] }
    var out: [RtEntry] = []
    var pos = 0
    func le64(_ i: Int) -> UInt64 { UInt64(le32(buf, i)) | UInt64(le32(buf, i + 4)) << 32 }
    while pos + 4 <= len {
        let mlen = Int(buf[pos]) | Int(buf[pos + 1]) << 8
        if mlen < 4 || mlen > len - pos { break }
        defer { pos += mlen }
        if buf[pos + 3] != 0x12 || mlen < 32 + 80 { continue } // RTM_IFINFO2
        out.append(RtEntry(index: UInt32(buf[pos + 12]) | UInt32(buf[pos + 13]) << 8,
                           flags: le32(buf, pos + 8),
                           ibytes: le64(pos + 32 + 64),
                           obytes: le64(pos + 32 + 72)))
    }
    return out
}
#endif

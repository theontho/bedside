// Filesystem space: `fs.<label>.used` and `fs.<label>.size` in MiB, where
// used = size - available-to-users (so used + free = size, as `df` users
// expect on btrfs, ZFS and APFS where "free" is shared).
//
// Only local, persistent filesystems at least 1 GiB in size are listed, and
// each device (Linux), ZFS pool or APFS container (macOS) appears once, under
// its shortest mount point. Labels: "/" -> "root", otherwise the last path
// component (sanitised); a ZFS pool is labelled with the pool name. Clashing
// labels take more of their path ("a-data", "b-data"); a label, once given to
// a filesystem, is kept while the daemon runs.
//
// The mount table and statfs are refreshed every 30 s; between refreshes the
// cached values are written every sample so live views always have them.

let FS_MAX = 32
private let FS_REFRESH_NS: UInt64 = 30_000_000_000
private let FS_MIN_SIZE: UInt64 = 1 << 30
/// Longest mount path or key kept (PATH_MAX on macOS), as the Zig version.
private let FS_PATH_MAX = 1024
private let FS_MAX_MOUNTS = 512
private let FS_LABEL_MAX = 80
/// The block-device list (`fs.X.dev`) is kept to 1024 bytes (about 100
/// disk names), as Zig's.
private let FS_DEVS_MAX = 1024

/// One mounted filesystem as listed by the OS.
struct FsMount {
    var key: String
    var mount: String
    var zfs: Bool
    var size: UInt64
    var avail: UInt64
    /// size - free (for ZFS summing)
    var used: UInt64
}

private struct FsEntry {
    var label: String
    var mount = ""
    var key: String
    var devs = ""
    var usedId: Int
    var sizeId: Int
    var usedMib: Int64? = nil
    var sizeMib: Int64? = nil
    var seen = false
}

struct FsPick {
    var key: String
    var mount: String
    var zfs: Bool
    var size: UInt64
    var avail: UInt64
    var label: String
}

@inline(__always) private func mulSat(_ a: UInt64, _ b: UInt64) -> UInt64 {
    let (r, o) = a.multipliedReportingOverflow(by: b)
    return o ? UInt64.max : r
}

@inline(__always) private func addSat(_ a: UInt64, _ b: UInt64) -> UInt64 {
    let (r, o) = a.addingReportingOverflow(b)
    return o ? UInt64.max : r
}

final class FsCollector {
    private var entries: [FsEntry] = []
    private var lastNs: UInt64 = 0

    init() {}

    /// Refresh if due, then write the cached values into the sample.
    func sample(_ reg: Registry, _ s: Sample, _ nowNs: UInt64) {
        if lastNs == 0 || nowNs &- lastNs >= FS_REFRESH_NS {
            lastNs = nowNs
            refresh(reg, fsList())
        }
        for e in entries where e.seen {
            if let v = e.usedMib { s.set(e.usedId, v) }
            if let v = e.sizeMib { s.set(e.sizeId, v) }
        }
    }

    /// `fs.<label>=<mount point>` lines for the host description.
    func info(_ out: inout String) {
        for e in entries where e.seen {
            out += "fs.\(e.label)=\(e.mount)\n"
            if !e.devs.isEmpty { out += "fs.\(e.label).dev=\(e.devs)\n" }
        }
    }

    func refresh(_ reg: Registry, _ mnts: [FsMount]) {
        for i in entries.indices { entries[i].seen = false }
        for pk in fsPickAll(mnts) {
            var idx = entries.firstIndex { $0.key == pk.key }
            if idx == nil {
                if entries.count == FS_MAX { continue }
                // a label taken by an earlier filesystem gets a numeric suffix
                var label = pk.label
                var k = 2
                while entries.contains(where: { $0.label == label }) {
                    label = fsSuffixed(pk.label, k)
                    k += 1
                }
                var e = FsEntry(label: label, key: pk.key, usedId: reg.add("fs.\(label).used", 1), sizeId: reg.add("fs.\(label).size", 1))
                #if os(Linux)
                e.devs = fsDevs(pk.key, pk.zfs)
                #endif
                entries.append(e)
                idx = entries.count - 1
            }
            let i = idx!
            entries[i].mount = pk.mount
            entries[i].seen = true
            entries[i].sizeMib = Int64(pk.size >> 20)
            entries[i].usedMib = Int64((pk.size > pk.avail ? pk.size - pk.avail : 0) >> 20)
        }
    }

    /// For tests.
    var labels: [String] { entries.map { $0.label } }
    var mounts: [String] { entries.map { $0.mount } }
    var sizes: [(Int64?, Int64?)] { entries.map { ($0.usedMib, $0.sizeMib) } }
}

/// One pick per key (device, ZFS pool, APFS container): its size, its
/// shortest mount, and a label unique among the picks.
func fsPickAll(_ mnts: [FsMount]) -> [FsPick] {
    var out: [FsPick] = []
    for (i, m) in mnts.enumerated() {
        if mnts[0..<i].contains(where: { $0.key == m.key }) { continue }
        var size = m.size
        var avail = m.avail
        var mount = m.mount
        if m.zfs {
            // pool: size = avail + sum of used over its mounted datasets
            var used: UInt64 = 0
            avail = UInt64.max
            for o in mnts[i...] where o.key == m.key {
                used = addSat(used, o.used)
                avail = min(avail, o.avail)
                if o.mount.utf8.count < mount.utf8.count { mount = o.mount }
            }
            size = addSat(used, avail)
        } else {
            for o in mnts[i...] where o.key == m.key && o.mount.utf8.count < mount.utf8.count { mount = o.mount }
        }
        if size < FS_MIN_SIZE || out.count == FS_MAX { continue }
        let label = m.zfs ? fsSanitize(m.key) : fsLabelFor(mount, 1)
        out.append(FsPick(key: m.key, mount: mount, zfs: m.zfs, size: size, avail: avail, label: label))
    }
    fsUniqueLabels(&out)
    return out
}

/// Picks sharing a label take one more path component each round
/// ("data" -> "a-data"), up to 16; any left equal get "-2", "-3"...
private func fsUniqueLabels(_ ps: inout [FsPick]) {
    for depth in 2...16 {
        let hit = ps.indices.map { i in !ps[i].zfs && ps.indices.contains { j in j != i && ps[i].label == ps[j].label } }
        if !hit.contains(true) { return }
        for i in ps.indices where hit[i] { ps[i].label = fsLabelFor(ps[i].mount, depth) }
    }
    // still equal (the same path): the first keeps the label, the others
    // get -2, -3, ... in order ("data", "data-2", "data-3")
    for i in ps.indices {
        let base = ps[i].label
        var k = 2
        while ps[0..<i].contains(where: { $0.label == ps[i].label }) {
            ps[i].label = fsSuffixed(base, k)
            k += 1
        }
    }
}

/// `base` with "-k" appended, `base` cut so the whole fits in a label: the
/// suffix is never dropped, or two filesystems would write the same series.
func fsSuffixed(_ base: String, _ k: Int) -> String {
    let suf = Array("-\(k)".utf8)
    let keep = Array(base.utf8).prefix(FS_LABEL_MAX - suf.count)
    return String(decoding: Array(keep) + suf, as: UTF8.self)
}

/// The last `parts` path components joined with '-', sanitised; "/" is root.
func fsLabelFor(_ mount: String, _ parts: Int) -> String {
    if mount == "/" { return "root" }
    var b = Array(mount.utf8)
    while b.last == UInt8(ascii: "/") { b.removeLast() }
    var start = b.count
    for _ in 0..<parts {
        if start == 0 { break }
        start = b[0..<start].lastIndex(of: UInt8(ascii: "/")) ?? 0
    }
    var tail = b[start...]
    while tail.first == UInt8(ascii: "/") { tail = tail.dropFirst() }
    return fsSanitize(tail.map { $0 == UInt8(ascii: "/") ? UInt8(ascii: "-") : $0 })
}

/// Keep [A-Za-z0-9_-], replace other bytes by '_', at most 80 bytes.
func fsSanitize<C: Collection>(_ s: C) -> String where C.Element == UInt8 {
    var out: [UInt8] = []
    for ch in s.prefix(FS_LABEL_MAX) {
        let ok = (ch >= 48 && ch <= 57) || (ch >= 65 && ch <= 90) || (ch >= 97 && ch <= 122) || ch == 45 || ch == 95
        out.append(ok ? ch : 95)
    }
    return out.isEmpty ? "fs" : String(decoding: out, as: UTF8.self)
}

func fsSanitize(_ s: String) -> String { fsSanitize(Array(s.utf8)) }

/// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\;
/// nil when the result is longer than `max` bytes.
func fsUnescapeMax<C: Collection>(_ s: C, _ max: Int) -> String? where C.Element == UInt8 {
    let r = fsUnescape(s)
    return r.utf8.count > max ? nil : r
}

/// Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
func fsUnescape<C: Collection>(_ s: C) -> String where C.Element == UInt8 {
    let b = Array(s)
    var out: [UInt8] = []
    out.reserveCapacity(b.count)
    var i = 0
    while i < b.count {
        if b[i] == UInt8(ascii: "\\") && i + 3 < b.count,
           b[(i + 1)...(i + 3)].allSatisfy({ $0 >= 48 && $0 <= 55 }) {
            let v = Int(b[i + 1] - 48) * 64 + Int(b[i + 2] - 48) * 8 + Int(b[i + 3] - 48)
            if v <= 255 {
                out.append(UInt8(v))
                i += 4
                continue
            }
        }
        out.append(b[i])
        i += 1
    }
    return String(decoding: out, as: UTF8.self)
}

#if os(Linux)
func fsList() -> [FsMount] {
    // the mount table can be large (containers, snaps): read it whole
    guard let raw = try? readFile("/proc/self/mounts", max: 64 << 20) else { return [] }
    return fsParseMounts(raw) { path in
        // statvfs: the Glibc module does not export statfs (same numbers on Linux)
        var st = statvfs()
        if statvfs(path, &st) != 0 { return nil }
        let bs = st.f_frsize > 0 ? UInt64(st.f_frsize) : UInt64(st.f_bsize)
        return FsStat(bsize: bs, blocks: UInt64(st.f_blocks), bfree: UInt64(st.f_bfree), bavail: UInt64(st.f_bavail))
    }
}
#endif

private let FS_TYPES: Set<String> = ["ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat",
                                     "fuseblk", "vfat", "jfs", "reiserfs"]

struct FsStat {
    var bsize: UInt64
    var blocks: UInt64
    var bfree: UInt64
    var bavail: UInt64
}

/// The filesystems of a /proc/self/mounts text, measured with `statfs`.
func fsParseMounts(_ raw: [UInt8], _ statfs: (String) -> FsStat?) -> [FsMount] {
    var out: [FsMount] = []
    forEachLine(raw[...]) { line in
        if out.count == FS_MAX_MOUNTS { return }
        var it = Fields(line)
        guard let dev = it.next(), let mntEsc = it.next(), let ty = it.next() else { return }
        if eq(mntEsc, "/boot") || eq(mntEsc, "/efi") || startsWith(mntEsc, "/boot/") { return }
        let tys = String(decoding: ty, as: UTF8.self)
        if !FS_TYPES.contains(tys) { return }
        // a path too long to keep is skipped: cut, statfs would measure
        // another directory (or fail)
        guard let mnt = fsUnescapeMax(mntEsc, FS_PATH_MAX) else { return }
        guard let st = statfs(mnt) else { return }
        let bs = st.bsize
        let zfs = tys == "zfs"
        var key = dev
        if zfs, let slash = indexOf(dev, UInt8(ascii: "/")) { key = dev[dev.startIndex..<slash] }
        if key.count > FS_PATH_MAX { return }
        out.append(FsMount(key: utf8Prefix(Array(key), FS_PATH_MAX), mount: mnt, zfs: zfs,
                           size: mulSat(st.blocks, bs), avail: mulSat(st.bavail, bs), used: mulSat(st.blocks > st.bfree ? st.blocks - st.bfree : 0, bs)))
    }
    return out
}

/// Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`.
func fsZfsMemberOf(_ text: [UInt8], _ pool: String) -> Bool {
    var typeOk = false, labelOk = false
    let want = Array("E:ID_FS_LABEL=\(pool)".utf8)
    for line in text.split(separator: UInt8(ascii: "\n"), omittingEmptySubsequences: false) {
        if line.elementsEqual("E:ID_FS_TYPE=zfs_member".utf8) { typeOk = true }
        if line.elementsEqual(want) { labelOk = true }
    }
    return typeOk && labelOk
}

/// Add `disk` to the comma-separated list unless it is there (or the list
/// is full: 1024 bytes, about 100 disk names).
func fsAppendDisk(_ out: inout String, _ disk: String) {
    if out.split(separator: ",").contains(where: { $0 == disk }) { return }
    let sep = out.isEmpty ? 0 : 1
    if disk.isEmpty || out.utf8.count + sep + disk.utf8.count > FS_DEVS_MAX { return }
    out = out.isEmpty ? disk : "\(out),\(disk)"
}

#if os(Linux)
/// Block devices (as in the `d.<d>` series) under a filesystem: partitions
/// map to their disk, device-mapper/md devices to their slaves, and a ZFS
/// pool to the disks whose udev record says zfs_member with the pool label.
func fsDevs(_ key: String, _ zfs: Bool) -> String {
    var out = ""
    if zfs {
        for name in listDir("/sys/class/block") {
            guard let dev = readSmall("/sys/class/block/\(name)/dev"),
                  // a udev record lists every symlink: it can pass 4 KiB
                  let udev = try? readFile("/run/udev/data/b\(dev)", max: 1 << 20) else { continue }
            if !fsZfsMemberOf(udev, key) { continue }
            fsAddDisk(&out, name)
        }
        return out
    }
    if !key.hasPrefix("/dev/") { return out }
    guard let rp = realpath(key, nil) else { return out }
    let real = String(cString: rp)
    free(rp)
    fsLeaves(&out, basename(real), 0)
    return out
}

private func fsLeaves(_ out: inout String, _ name: String, _ depth: Int) {
    if depth > 4 { return }
    let slaves = listDir("/sys/class/block/\(name)/slaves")
    for sl in slaves { fsLeaves(&out, sl, depth + 1) }
    if slaves.isEmpty { fsAddDisk(&out, name) }
}

func readLink(_ path: String) -> String? {
    var buf = [UInt8](repeating: 0, count: 4096)
    let n = buf.withUnsafeMutableBytes { readlink(path, $0.baseAddress!.assumingMemoryBound(to: CChar.self), 4096) }
    if n <= 0 || n >= 4096 { return nil }
    return String(decoding: buf[0..<n], as: UTF8.self)
}

/// Append the whole disk of block device `name` (a partition's parent).
private func fsAddDisk(_ out: inout String, _ name: String) {
    var disk = name
    if fileExists("/sys/class/block/\(name)/partition"), let t = readLink("/sys/class/block/\(name)") {
        let parts = t.split(separator: "/", omittingEmptySubsequences: false)
        if parts.count < 3 { return }
        disk = String(parts[parts.count - 2])
    }
    fsAppendDisk(&out, disk)
}
#elseif os(macOS)
private func tupleString<T>(_ t: T) -> String {
    withUnsafeBytes(of: t) { raw in
        let n = raw.firstIndex(of: 0) ?? raw.count
        return String(decoding: raw[0..<n], as: UTF8.self)
    }
}

func fsList() -> [FsMount] {
    var out: [FsMount] = []
    let MNT_LOCAL_: UInt32 = 0x1000, MNT_DONTBROWSE_: UInt32 = 0x100000
    // as many entries as are mounted (getfsstat with no buffer counts them)
    let want = getfsstat(nil, 0, 2) // MNT_NOWAIT
    if want <= 0 { return out }
    let cap = Int(want) + 16
    let buf = UnsafeMutablePointer<statfs>.allocate(capacity: cap)
    defer { buf.deallocate() }
    let cnt = getfsstat(buf, Int32(clamping: cap * MemoryLayout<statfs>.stride), 2)
    if cnt <= 0 { return out }
    for st in UnsafeBufferPointer(start: buf, count: min(Int(cnt), cap)) {
        if out.count == FS_MAX_MOUNTS { break }
        if st.f_flags & MNT_LOCAL_ == 0 { continue }
        let mnt = tupleString(st.f_mntonname)
        let from = tupleString(st.f_mntfromname)
        let ty = tupleString(st.f_fstypename)
        if ty == "devfs" || ty == "autofs" { continue }
        // the sealed system volume and its siblings live under /System/Volumes;
        // "/" stands for the whole boot container.
        if mnt.hasPrefix("/System/Volumes/") { continue }
        if st.f_flags & MNT_DONTBROWSE_ != 0 && mnt != "/" { continue }
        guard from.hasPrefix("/dev/disk") else { continue }
        let dn = Array(from.utf8.dropFirst(5))
        // APFS container identity: /dev/diskNsM[sK] -> diskN
        var e = 4
        while e < dn.count && dn[e] >= 48 && dn[e] <= 57 { e += 1 }
        let key = ty == "apfs" ? Array(dn[0..<e]) : dn
        let bs = UInt64(st.f_bsize)
        out.append(FsMount(key: utf8Prefix(key, FS_PATH_MAX), mount: utf8Prefix(mnt, FS_PATH_MAX), zfs: false,
                           size: mulSat(st.f_blocks, bs), avail: mulSat(st.f_bavail, bs),
                           used: mulSat(st.f_blocks > st.f_bfree ? st.f_blocks - st.f_bfree : 0, bs)))
    }
    return out
}
#else
func fsList() -> [FsMount] { [] }
#endif

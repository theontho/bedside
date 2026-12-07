// Intel/AMD RAPL package and core power from the powercap energy counters:
// read directly when the file is readable, else through the setcap'd
// vitals-rapl helper (spawned once, then asked "z\n" per sample over a pipe).
#if os(Linux)

enum RaplMode { case none, direct, helper }

private let ZONE_E = ["/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj"]
private let ZONE_M = ["/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"]

/// One read of a small counter file from offset 0 (no seek needed).
func preadSmall(_ fd: Int32) -> Bytes? {
    var b = [UInt8](repeating: 0, count: 64)
    let n = b.withUnsafeMutableBytes { pread(fd, $0.baseAddress!, 64, 0) }
    if n < 0 { return nil }
    return b[0..<n]
}

func preadU64(_ fd: Int32) -> UInt64? {
    if fd < 0 { return nil }
    return preadSmall(fd).flatMap { parseU64(trimB($0)) }
}

func preadI64(_ fd: Int32) -> Int64? {
    if fd < 0 { return nil }
    return preadSmall(fd).flatMap { parseI64($0) }
}

private final class RaplHelper {
    let pid: pid_t
    let to: Int32
    let from: Int32
    var pending: [UInt8] = []

    init?(_ path: String) {
        signal(SIGPIPE, SIG_IGN) // a dead helper must not kill us on write
        var inP: [Int32] = [-1, -1], outP: [Int32] = [-1, -1]
        // pipe2 is not exported by the Glibc module (_GNU_SOURCE): pipe + FD_CLOEXEC
        if pipe(&inP) != 0 { return nil }
        if pipe(&outP) != 0 {
            closeFd(inP[0]); closeFd(inP[1])
            return nil
        }
        for fd in inP + outP { _ = fcntl(fd, F_SETFD, FD_CLOEXEC) }
        var fa = posix_spawn_file_actions_t()
        posix_spawn_file_actions_init(&fa)
        defer { posix_spawn_file_actions_destroy(&fa) }
        posix_spawn_file_actions_adddup2(&fa, inP[0], 0)
        posix_spawn_file_actions_adddup2(&fa, outP[1], 1)
        posix_spawn_file_actions_addopen(&fa, 2, "/dev/null", O_WRONLY, 0)
        var p: pid_t = 0
        let argv: [UnsafeMutablePointer<CChar>?] = [strdup(path), nil]
        let envp: [UnsafeMutablePointer<CChar>?] = [nil]
        let rc = posix_spawn(&p, path, &fa, nil, argv, envp)
        free(argv[0])
        closeFd(inP[0])
        closeFd(outP[1])
        if rc != 0 {
            closeFd(inP[1]); closeFd(outP[0])
            return nil
        }
        pid = p
        to = inP[1]
        from = outP[0]
    }

    func readLine() -> String? {
        while true {
            if let nl = pending.firstIndex(of: 10) {
                let line = trimChars(String(decoding: pending[0..<nl], as: UTF8.self), " \r")
                pending.removeFirst(nl + 1)
                return line
            }
            if pending.count >= 128 { return nil }
            var pfd = pollfd(fd: from, events: Int16(POLLIN), revents: 0)
            if poll(&pfd, 1, 500) <= 0 { return nil }
            var b = [UInt8](repeating: 0, count: 128)
            let k = b.withUnsafeMutableBytes { read(from, $0.baseAddress!, 128) }
            if k <= 0 { return nil }
            pending.append(contentsOf: b[0..<k])
        }
    }

    func request() -> String? {
        if !writeAll(to, "z\n") { return nil }
        return readLine()
    }

    func stop() {
        closeFd(to)
        closeFd(from)
        kill(pid, SIGTERM)
        var st: Int32 = 0
        while waitpid(pid, &st, 0) < 0 && errno == EINTR {}
    }
}

final class Rapl {
    private(set) var mode: RaplMode = .none
    private(set) var legacy = false
    private(set) var problem = ""
    private var fds: [Int32] = [-1, -1]
    private var maxE: [UInt64] = [0, 0]
    private var helper: RaplHelper?
    private var prev: [UInt64?] = [nil, nil]
    private var prevNs: UInt64 = 0

    init(inactive: Bool = false) {
        if inactive { return }
        if !fileExists(ZONE_E[0]) {
            problem = "no RAPL powercap zone"
            return
        }
        for i in 0..<2 {
            if let s = readSmall(ZONE_M[i]) { maxE[i] = parseU64(s) ?? 0 }
        }
        let fd = open(ZONE_E[0], O_RDONLY | O_CLOEXEC)
        if fd >= 0 {
            if preadSmall(fd) != nil {
                fds = [fd, open(ZONE_E[1], O_RDONLY | O_CLOEXEC)]
                mode = .direct
                return
            }
            closeFd(fd)
        }
        spawnHelper()
    }

    deinit {
        helper?.stop()
        for fd in fds where fd >= 0 { closeFd(fd) }
    }

    private func spawnHelper() {
        var paths: [String] = []
        var buf = [CChar](repeating: 0, count: 4096)
        let n = readlink("/proc/self/exe", &buf, 4095)
        if n > 0 {
            let exe = String(decoding: buf[0..<n].map { UInt8(bitPattern: $0) }, as: UTF8.self)
            paths.append(joinPath(dirname(exe), "vitals-rapl"))
        }
        paths.append("/usr/local/bin/vitals-rapl")
        for p in paths {
            var st = stat()
            if stat(p, &st) != 0 || (st.st_mode & S_IFMT) != S_IFREG || (st.st_mode & 0o111) == 0 { continue }
            if tryHelper(p) { return }
        }
        problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)"
    }

    private func tryHelper(_ path: String) -> Bool {
        guard let h = RaplHelper(path) else { return false }
        let ok = h.readLine().map { parseU64($0) != nil } ?? false
        guard ok, let resp = h.request() else {
            h.stop()
            return false
        }
        legacy = Array(Fields(Bytes(resp.utf8))).count < 4
        helper = h
        mode = .helper
        return true
    }

    private func read() -> [UInt64?] {
        var out: [UInt64?] = [nil, nil]
        switch mode {
        case .none: break
        case .direct:
            out[0] = preadU64(fds[0])
            out[1] = preadU64(fds[1])
        case .helper:
            guard let resp = helper?.request() else {
                helper?.stop()
                helper = nil
                mode = .none
                problem = "vitals-rapl helper stopped answering"
                return out
            }
            var f = Fields(Bytes(resp.utf8))
            out[0] = f.next().flatMap(parseU64)
            if !legacy {
                out[1] = f.next().flatMap(parseU64)
                let m0 = f.next().flatMap(parseU64), m1 = f.next().flatMap(parseU64)
                if maxE[0] == 0 { maxE[0] = m0 ?? 0 }
                if maxE[1] == 0 { maxE[1] = m1 ?? 0 }
            }
        }
        return out
    }

    /// Package and core watts since the previous call.
    func watts(_ nowNs: UInt64) -> [Double?] {
        let e = read()
        var out: [Double?] = [nil, nil]
        let dt = Double(nowNs &- prevNs) / 1e9
        for i in 0..<2 {
            if let cur = e[i], let p = prev[i], dt > 0.05 {
                var d: UInt64 = 0
                if cur >= p {
                    d = cur - p
                } else if maxE[i] > 0 {
                    // a previous value above the stated maximum gives 0, not a trap
                    let (s, o) = cur.addingReportingOverflow(maxE[i])
                    d = o ? 0 : (s > p ? s - p : 0)
                }
                out[i] = Double(d) / 1e6 / dt
            }
            prev[i] = e[i]
        }
        prevNs = nowNs
        return out
    }
}
#endif

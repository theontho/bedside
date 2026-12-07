## Tests for parse.nim, fs.nim and the platform-neutral bits of the Linux
## collector (ports of the Zig inline tests), plus a fuzz pass that feeds
## random and mutated text to every /proc and /sys parser: with bounds and
## overflow checks on, any Defect fails the run.
##   FUZZ_ITERS=N overrides the iteration count (default 20000 per parser).

import std/[unittest, options, random, os, strutils, math, tempfiles]
import ../src/[parse, fs]

const statFixture = """cpu  1000 50 300 8000 100 10 20 0 0 0
cpu0 500 25 150 4000 50 5 10 0 0 0
cpu1 500 25 150 4000 50 5 10 0 0 0
intr 12345 1 2 3
ctxt 999
btime 1700000000
processes 4242
procs_running 3
procs_blocked 1
"""

const meminfoFixture = """MemTotal:       65000000 kB
MemFree:         1000000 kB
MemAvailable:   30000000 kB
Buffers:          100000 kB
Cached:         20000000 kB
SwapCached:            0 kB
SReclaimable:     500000 kB
SwapTotal:       8000000 kB
SwapFree:        7000000 kB
SUnreclaim:       300000 kB
KernelStack:       20000 kB
PageTables:        60000 kB
Percpu:            10000 kB
"""

const pressureFixture = """some avg10=1.50 avg60=0.80 avg300=0.10 total=123456
full avg10=0.00 avg60=0.00 avg300=0.00 total=789
"""

const arcFixture = """13 1 0x01 123 33456 1234 5678
name                            type data
hits                            4    1000
misses                          4    10
size                            4    2147483648
"""

const diskFixture = """ 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0
   8       0 sda 1 2 3
   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0
"""

const netFixture = """Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0
  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0
"""

const mountsFixture = """/dev/nvme0n1p2 / ext4 rw,relatime 0 0
proc /proc proc rw 0 0
/dev/nvme0n1p1 /boot vfat rw 0 0
/dev/sda1 /mnt/a\040b xfs rw 0 0
tank/data /tank/data zfs rw 0 0
tank /tank zfs rw 0 0
/dev/sdb1 /mnt/x/data ext4 rw 0 0
/dev/sdc1 /mnt/y/data ext4 rw 0 0
"""

proc approx(a, b: float64): bool = abs(a - b) < 1e-9

suite "parse":
  test "parseStat and cpuSplit":
    var cores: array[4, CpuTicks]
    let st = parseStat(statFixture, cores)
    check st.ncores == 2
    check st.total[0] == 1000
    check st.forks == 4242
    check st.procsRunning == 3
    var later = st.total
    later[0] += 60
    later[2] += 20
    later[3] += 100
    later[4] += 20
    var s: CpuSplit
    check cpuSplit(st.total, later, s)
    check approx(s.busy, 40)
    check approx(s.usr, 30)
    check approx(s.iow, 10)
    check not cpuSplit(st.total, st.total, s)

  test "parseMeminfo":
    let m = parseMeminfo(meminfoFixture)
    check m.wired == 390000
    check m.total == 65000000
    check m.available == 30000000
    check m.sreclaimable == 500000
    check m.swapFree == 7000000

  test "parsePressure, vmstat, arcstats, mm_stat, load":
    let p = parsePressure(pressureFixture)
    check p.someUs == some(123456'u64)
    check p.fullUs == some(789'u64)
    check approx(p.someAvg10.get, 1.5)
    check parsePressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n").fullUs.isNone
    check parseVmstat("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n").pswpout == 20
    let a = parseArcstats(arcFixture)
    check a.size == 2147483648'u64
    check a.misses == 10
    var mm: array[3, uint64]
    check parseMmStat("4096 1024 2048 0 2048 0 0 0 0\n", mm) and mm[0] == 4096
    check approx(parseLoad1("2.50 1.00 0.50 2/300 1234\n").get, 2.5)
    var l: array[3, float64]
    check parseLoad("2.50 1.00 0.50 2/300 1234\n", l) and approx(l[2], 0.5)
    check parseBtime("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n") == some(1700000000'i64)
    check approx(parseCpuinfoMhz("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n").get, 3000)
    check coreLabel("Core 7\n") == some(7'u32)
    check coreLabel("Package id 0\n").isNone

  test "diskstats and net/dev":
    var it = initTok(diskFixture)
    var d: Disk
    check nextDisk(diskFixture, it, d)
    check str(diskFixture, d.name) == "nvme0n1"
    check d.rdSectors == 2048 and d.wrSectors == 4096 and d.ioMs == 700
    check nextDisk(diskFixture, it, d) and str(diskFixture, d.name) == "sdb"
    check not nextDisk(diskFixture, it, d)
    var nt = initTok(netFixture)
    var n: Net
    check nextNet(netFixture, nt, n) and str(netFixture, n.name) == "lo"
    check nextNet(netFixture, nt, n) and str(netFixture, n.name) == "eth0" and n.tx == 7000

  test "cgroup files":
    check parseCpuStat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n").usageUs == 1500
    let io = parseIoStat("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n")
    check io[0] == 101 and io[1] == 202
    check parseIoStat("a rbytes=18446744073709551615\nb rbytes=5\n")[0] == high(uint64)  # saturates
    check cgroupV2Path("0::/user.slice/x.scope\n") == some("/user.slice/x.scope")

  test "sig and gpu_metrics":
    check sig(1234, 2) == 1200
    check sig(7.2, 2) == 7
    check sig(-1, 2) == 0
    var b = newString(80)
    b[2] = '\x02'
    b[40] = char(15)
    b[42] = char(6000 and 255); b[43] = char(6000 shr 8)
    b[44] = char(4000 and 255); b[45] = char(4000 shr 8)
    b[46] = '\xff'; b[47] = '\xff'
    let s = parseGpuMetricsV2(b).get
    check approx(s.cpu, 6)
    check s.gfx.isNone
    check s.socket == some(15.0)

  test "numbers":
    check parseU64("18446744073709551615") == some(high(uint64))
    check parseU64("18446744073709551616").isNone
    check parseU64("").isNone and parseU64("+").isNone and parseU64("1x").isNone
    check parseI64(" -9223372036854775808\n") == some(low(int64))
    check parseI64("9223372036854775808").isNone

  test "agentKind and cleanCpuName":
    check agentKind("2.1.30") == 0
    check agentKind("claude") == 0
    check agentKind("codex") == 1
    check agentKind("node-MainThread") == 2
    check agentKind("bash") == -1
    check agentKind("") == -1
    check cleanCpuName("AMD Ryzen 5 5600X 6-Core Processor") == "Ryzen 5 5600X 6-Core"
    check cleanCpuName("Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz") == "i7-8700K @ 3.70GHz"
    check cleanCpuName("AMD Ryzen 3 PRO 5350GE with Radeon Graphics") == "Ryzen 3 PRO 5350GE"
    check cleanCpuName(repeat('x', 100)).len == 48

suite "parse (Zig main)":
  test "saturating sums: io.stat and wired":
    let io = parseIoStat("8:0 rbytes=18446744073709551615 wbytes=1\n8:16 rbytes=5 wbytes=2\n")
    check io[0] == high(uint64) and io[1] == 3
    check MemInfo(sunreclaim: high(uint64), percpu: 10).wired == high(uint64)

  test "wrapDelta":
    check wrapDelta(15, 10, 100) == 5
    check wrapDelta(5, 90, 100) == 15
    check wrapDelta(5, 90, 0) == 0
    check wrapDelta(5, 500, 100) == 0   # previous above the stated maximum

  test "readCpuTopo reads core_id and physical_package_id separately":
    let root = createTempDir("vitals-test-topo", "")
    defer: removeDir(root)
    createDir(root & "/cpu0/topology")
    writeFile(root & "/cpu0/topology/core_id", "3\n")
    writeFile(root & "/cpu0/topology/physical_package_id", "1\n")
    let t = readCpuTopo(root, 0).get
    check t.core == 3 and t.pkg == 1
    check readCpuTopo(root, 1).isNone

  test "cleanCpuName cuts on a UTF-8 boundary":
    check cleanCpuName("AMD Ryzen \u00e9\u00e9", 7) == "Ryzen "
    let long = repeat('a', 255) & "\xc3\xa9"
    check cleanCpuName(long, 300).len == 255

suite "fs":
  test "labels":
    check labelFor("/", 1) == "root"
    check labelFor("/mnt/models", 1) == "models"
    check labelFor("/Volumes/My Disk", 1) == "My_Disk"
    check labelFor("/mnt/a/data", 2) == "a-data"
    check labelFor("/mnt/a/data", 5) == "mnt-a-data"
    check labelFor("/mnt/models/", 1) == "models"
    check unescapeMount("/mnt/a\\040b") == "/mnt/a b"
    check unescapeMount("/x\\777y\\") == "/x\\777y\\"

  test "same last component gets distinct labels":
    let g = 1'u64 shl 30
    let mnts = [Mnt(key: "/dev/sda1", mount: "/mnt/a/data", size: 2 * g, avail: g, used: g),
                Mnt(key: "/dev/sdb1", mount: "/mnt/b/data", size: 2 * g, avail: g, used: g),
                Mnt(key: "/dev/sdc1", mount: "/srv/models", size: 2 * g, avail: g, used: g),
                Mnt(key: "/dev/sdd1", mount: "/x/data", size: 2 * g, avail: g, used: g),
                Mnt(key: "/dev/sde1", mount: "/y/data", size: 2 * g, avail: g, used: g)]
    let p = pickAll(mnts)
    check p.len == 5
    check p[0].label == "a-data"
    check p[1].label == "b-data"
    check p[2].label == "models"
    check p[3].label == "x-data"
    check p[4].label == "y-data"

  test "identical mounts and ZFS pools":
    let g = 1'u64 shl 30
    # the same path twice (different devices) runs out of components: -2 suffix
    let p = pickAll([Mnt(key: "a", mount: "/d", size: 2 * g, avail: g, used: g),
                     Mnt(key: "b", mount: "/d", size: 2 * g, avail: g, used: g),
                     Mnt(key: "tiny", mount: "/t", size: g - 1, avail: 0, used: 0)])
    check p.len == 2
    check p[0].label == "d" and p[1].label == "d-2"
    # a pool: size = min avail + sum used over datasets, shortest mount
    let z = pickAll([Mnt(key: "tank", mount: "/tank/data", zfs: true, size: 9 * g, avail: 3 * g, used: 2 * g),
                     Mnt(key: "tank", mount: "/tank", zfs: true, size: 9 * g, avail: 4 * g, used: 1 * g)])
    check z.len == 1
    check z[0].label == "tank" and z[0].mount == "/tank" and z[0].size == 6 * g and z[0].avail == 3 * g

  test "long mount paths are kept":
    let long = "/Volumes/" & repeat('a', 2000)
    let p = pickAll([Mnt(key: "k", mount: long, size: 2'u64 shl 30, avail: 0, used: 0)])
    check p[0].mount == long
    check p[0].label.len == 80

  test "disk lists hold more than a dozen disks":
    var s = ""
    for i in 0 ..< 40: appendDisk(s, "nvme" & $i & "n1")
    appendDisk(s, "nvme3n1")
    check s.split(',').len == 40
    check s.endsWith(",nvme39n1")
    var big = ""
    for i in 0 ..< 400: appendDisk(big, "nvme" & $i & "n1")
    check big.len <= 1024

  test "udev records past 4 KiB and long pool names still match":
    var rec = ""
    for i in 0 ..< 120: rec.add "S:disk/by-id/wwn-0x5000c500" & align($i, 8, '0') & "-part1\n"
    rec.add "E:ID_FS_TYPE=zfs_member\n"
    let pool = repeat('p', 200)
    rec.add "E:ID_FS_LABEL=" & pool & "\n"
    check rec.len > 4096
    check zfsMemberOf(rec, pool)
    check not zfsMemberOf(rec, "p")
    check not zfsMemberOf("E:ID_FS_LABEL=tank\n", "tank")
    check zfsMemberOf("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank")

  test "label suffixes are kept near the 80-byte limit":
    let long = repeat('L', 80)
    let sfx = suffixed(long, 2)
    check sfx.len == 80 and sfx.endsWith("L-2")
    check suffixed("data", 12) == "data-12"
    let path = "/" & repeat('m', 79)
    let g = 1'u64 shl 30
    let p = pickAll([Mnt(key: "/dev/sda1", mount: path, size: 2 * g, avail: g, used: g),
                     Mnt(key: "/dev/sdb1", mount: path, size: 2 * g, avail: g, used: g)])
    check p.len == 2
    check p[0].label != p[1].label
    check p[1].label.endsWith("-2")

  test "three filesystems at the same path: data, data-2, data-3":
    let g = 1'u64 shl 30
    var m: seq[Mnt]
    for k in ["/dev/sda1", "/dev/sdb1", "/dev/sdc1", "/dev/sdd1"]:
      m.add Mnt(key: k, mount: "/data", size: 2 * g, avail: g, used: g)
    let p = pickAll(m)
    check p[0].label == "data" and p[1].label == "data-2" and p[2].label == "data-3" and p[3].label == "data-4"

  when defined(linux):
    test "mounts with paths longer than 1024 bytes are skipped, not measured cut":
      var seen: seq[string]
      proc fake2(path: string, size, avail, used: var uint64): bool =
        seen.add path
        size = 4'u64 shl 30
        avail = 2'u64 shl 30
        used = 2'u64 shl 30
        true
      var text = "/dev/nvme0n1p2 / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sda1 /mnt/" & repeat('x', 1100) &
        " xfs rw 0 0\n/dev/sdb1 /mnt/a\\040b" & repeat('y', 1020 - 8) & " ext4 rw 0 0\ntank/home /home zfs rw 0 0\n"
      let m = parseMounts(text, fake2)
      check m.len == 3 and seen.len == 3
      check m[0].mount == "/"
      check m[1].mount.len == 1020 and m[1].mount.startsWith("/mnt/a b")
      check m[2].key == "tank"
      for s in seen: check s.len < 1100

    test "mount table":
      proc fake(path: string, size, avail, used: var uint64): bool =
        size = 4'u64 shl 30
        avail = 1'u64 shl 30
        used = 3'u64 shl 30
        true
      let m = parseMounts(mountsFixture, fake)
      check m.len == 6
      check m[0].mount == "/" and m[1].mount == "/mnt/a b"
      check m[2].key == "tank" and m[2].zfs
      let p = pickAll(m)
      check p.len == 5
      check p[0].label == "root" and p[1].label == "a_b" and p[2].label == "tank"
      check p[3].label == "x-data" and p[4].label == "y-data"

# ---------------------------------------------------------------- fuzz

proc iters(): int =
  let e = getEnv("FUZZ_ITERS")
  if e.len > 0: parseInt(e) else: 20000

const alphabet = " \t\n:=-+.0123456789abcdefxyzABC/\\_\x00\xff"

proc randText(r: var Rand, maxLen: int): string =
  let n = r.rand(maxLen)
  result = newString(n)
  for i in 0 ..< n:
    result[i] = if r.rand(3) == 0: char(r.rand(255)) else: alphabet[r.rand(alphabet.high)]

proc mutate(r: var Rand, s: string): string =
  result = s
  for _ in 0 .. r.rand(8):
    if result.len == 0:
      result.add char(r.rand(255))
      continue
    let i = r.rand(result.high)
    case r.rand(5)
    of 0: result[i] = char(r.rand(255))
    of 1: result.delete(i .. i)
    of 2: result.insert($char(r.rand(255)), i)
    of 3: result.insert(repeat('9', r.rand(40)), i)
    of 4: result.setLen(i)
    else: result.insert(alphabet[r.rand(alphabet.high)] & "", i)

proc runAll(text: string) =
  var cores: array[8, CpuTicks]
  var sp: CpuSplit
  let st = parseStat(text, cores)
  discard cpuSplit(cores[0], st.total, sp)
  discard parseMeminfo(text).wired
  discard parseVmstat(text)
  discard parsePressure(text)
  var it = initTok(text)
  var d: Disk
  while nextDisk(text, it, d): discard str(text, d.name)
  it = initTok(text)
  var n: Net
  while nextNet(text, it, n): discard str(text, n.name)
  discard parseArcstats(text)
  var mm: array[3, uint64]
  discard parseMmStat(text, mm)
  var l: array[3, float64]
  discard parseLoad(text, l)
  discard parseLoad1(text)
  discard parseBtime(text)
  discard parseCpuinfoMhz(text)
  discard coreLabel(text)
  discard parseGpuMetricsV2(text)
  discard parseCpuStat(text)
  discard parseIoStat(text)
  discard cgroupV2Path(text)
  discard agentKind(text)
  discard cleanCpuName(text)
  discard parseU64(text)
  discard parseI64(text)
  discard sig(float64(text.len) * 1e300, 2)
  discard unescapeMount(text)
  discard labelFor(text, 1 + text.len mod 20)
  discard sanitize(text)
  when defined(linux):
    proc fake(path: string, size, avail, used: var uint64): bool =
      size = uint64(path.len) shl 30
      avail = high(uint64)
      used = high(uint64)
      path.len mod 3 != 0
    discard pickAll(parseMounts(text, fake))

suite "fuzz":
  test "random and mutated /proc and /sys text":
    var r = initRand(0x5eed)
    let n = iters()
    let seeds = [statFixture, meminfoFixture, pressureFixture, arcFixture, diskFixture, netFixture,
                 mountsFixture, "4096 1024 2048 0\n", "2.50 1.00 0.50 2/300 1234\n", "usage_usec 1\nuser_usec 2\n",
                 "259:0 rbytes=100 wbytes=200\n", "0::/user.slice\n", "Core 7\n", "cpu MHz\t: 1.5\n"]
    for i in 0 ..< n:
      runAll(randText(r, 300))
      runAll(mutate(r, seeds[i mod seeds.len]))
    # gpu_metrics: binary tables of every length around 64
    for i in 0 ..< n:
      var b = newString(r.rand(128))
      for c in b.mitems: c = char(r.rand(255))
      if b.len > 2 and r.rand(1) == 0: b[2] = '\x02'
      let s = parseGpuMetricsV2(b)
      if s.isSome: check s.get.cpu.classify != fcNan
    # mount sets: picks and labels with random keys, paths and sizes
    for i in 0 ..< n div 10:
      var m: seq[Mnt]
      for k in 0 .. r.rand(12):
        m.add Mnt(key: $r.rand(5), mount: "/" & randText(r, 30), zfs: r.rand(3) == 0,
                  size: r.next(), avail: r.next() shr r.rand(63), used: r.next() shr r.rand(63))
      discard pickAll(m)

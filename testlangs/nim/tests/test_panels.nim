## Process and sensor collectors and their payloads (ports of procs.zig and
## sensors.zig tests).

import std/[unittest, math, posix, os, tempfiles]
import ../src/[sys, procs, sensors]

suite "procs":
  test "parse /proc/<pid>/stat with a hostile command name":
    var st: StatFields
    check parseStat("4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n", st)
    check st.comm == "tmux: server (x) "
    check st.state == 'S' and st.ppid == 1 and st.ticks == 165 and st.threads == 3
    check st.start == 99887766 and st.rssPages == 2468
    check not parseStat("12 (x) S 1 2", st)
    check not parseStat("garbage", st)

  test "parse /proc/<pid>/io, status uid and cmdline":
    var rd, wr: uint64
    check parseIo("rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n", rd, wr)
    check rd == 4096 and wr == 8192
    check not parseIo("rchar: 1\n", rd, wr)
    var uid: uint32
    check parseStatusUid("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n", uid) and uid == 1000
    check cmdline("python3\x00-c\x00print(1)\t\x00", 64) == "python3 -c print(1) "
    check cmdline("", 64) == ""

  test "macOS KERN_PROCARGS2 and nettop lines":
    let raw = "\x02\x00\x00\x00/bin/zsh\x00\x00\x00zsh\x00-l\x00HOME=/x\x00"
    check procArgs2(raw, 64) == "zsh -l"
    var pid: int32
    var rx, tx: uint64
    check parseNettopLine("com.apple.WebKi.8123,3141120,3747468,", pid, rx, tx)
    check pid == 8123 and rx == 3141120
    check not parseNettopLine(",bytes_in,bytes_out,", pid, rx, tx)

  test "top-N by each key, unknown values last":
    proc mk(pid: int32, cpu: float32, mem: float64, rd = NaN, wr = NaN, rx = NaN, watts: float32 = NaN): Proc =
      Proc(pid: pid, cpu: cpu, mem: mem, rd: rd, wr: wr, rx: rx, tx: NaN, watts: watts)
    let list = [mk(10, 5, 300, 10, 0, NaN, 0.5), mk(11, 50, 100), mk(12, NaN, 900, 0, 1000, 5, 2), mk(13, 50, 200)]
    let exp = [(0, [11'i32, 13]), (1, [12'i32, 10]), (2, [12'i32, 10]), (3, [12'i32, 10]), (4, [12'i32, 10])]
    for (k, first) in exp:
      let top = topN(list, k, 2)
      check top.len == 2
      check list[top[0]].pid == first[0] and list[top[1]].pid == first[1]
    let all = topN(list, 0, 99)
    check list[all[3]].pid == 12

  test "P payload round trip":
    var b = "sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n"
    let p = Proc(pid: 77, cpu: 12.34, mem: float64(1 shl 30), rd: 512, wr: NaN, rx: NaN, tx: NaN, watts: 1.5,
                 name: "my\tproc")
    writeRow(b, p, "alice", "my proc --flag\twith tab")
    b.add "88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n"
    var hdr: Header
    var rows: seq[Row]
    parse(b, hdr, rows, 4)
    check rows.len == 2
    check hdr.sort == 1
    check hdr.keys[2] and not hdr.keys[3]
    check hdr.energyEst and hdr.procs == 412 and hdr.unreadable == 3 and hdr.interval == 4
    check rows[0].pid == 77 and rows[0].user == "alice"
    check abs(rows[0].cpu - 12.3) < 0.001
    check rows[0].mem == float64(1 shl 30)
    check rows[0].wr.isNaN and rows[0].rx.isNaN
    check rows[0].name == "my proc"
    check rows[0].args == "my proc --flag with tab"
    check rows[1].name == "sh" and rows[1].mem.isNaN
    parse("", hdr, rows, 4)
    check rows.len == 0
    parse("sort=bogus\n\nnot-a-pid\tx\n", hdr, rows, 4)
    check rows.len == 0 and hdr.sort == 0

  test "a live scan of this machine":
    let s = newScanner()
    defer: s.close()
    s.scan(monoNs(), 10, true)
    sleep(50)
    s.scan(monoNs(), 10, true)
    check s.list.len > 0
    var found = false
    for p in s.list:
      if p.pid == getpid():
        found = true
        check p.mem > 0
        check not p.cpu.isNaN
    check found
    var b = ""
    s.write(b, 1, 5, true)
    var hdr: Header
    var rows: seq[Row]
    parse(b, hdr, rows, 8)
    check rows.len > 0 and rows.len <= 5
    check rows[0].name.len > 0
    if rows.len > 1: check rows[0].mem >= rows[1].mem
    when defined(linux):
      # stat (and busy processes' io) fds are kept within the budget and
      # all dropped on reset
      check s.openFds > 0 and s.openFds <= s.fdBudget
      s.reset()
      check s.openFds == 0

  test "scan period: 2 s up to about 1,000 processes, 4 s above, with hysteresis":
    const S = periodSmallNs
    const L = periodLargeNs
    check nextPeriod(S, 0) == S
    check nextPeriod(S, 1100) == S
    check nextPeriod(S, 1101) == L
    check nextPeriod(L, 1101) == L
    check nextPeriod(L, 1000) == L   # between: no flapping
    check nextPeriod(L, 900) == L
    check nextPeriod(L, 899) == S
    check nextPeriod(S, 1000) == S
    var m: PowerMean
    var w = 0.0
    check m.take(7, true, w) and w == 7
    check not m.take(0, false, w)
    m.add(10, true)
    m.add(5, false)
    m.add(NaN, true)
    m.add(20, true)
    check m.take(99, true, w) and w == 15
    check m.take(99, true, w) and w == 99   # cleared

  when defined(linux):
    proc put(dir, name, text: string) =
      createDir(dir)
      writeFile(dir / name, text)

    proc fakeProc(root: string, pid: int, ticks, start, rd: uint64) =
      put(root / $pid, "stat", $pid & " (x y) S 1 1 1 0 -1 0 0 0 0 0 " & $ticks & " 0 0 0 20 0 1 0 " & $start & " 100 25 0\n")
      put(root / $pid, "io", "rchar: 1\nread_bytes: " & $rd & "\nwrite_bytes: 0\n")

    proc fakeStatOnly(root: string, pid: int) =
      put(root / $pid, "stat", $pid & " (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 " & $pid & " 100 25 0\n")

    proc findProc(s: Scanner, pid: int32): Proc =
      for p in s.list:
        if p.pid == pid: return p
      raise newException(KeyError, "pid " & $pid)

    test "Linux fake proc root: the period follows the process count; rates over the elapsed time":
      let root = createTempDir("vitals-nim-", "-fakeproc-period")
      defer: removeDir(root)
      fakeProc(root, 100, 1000, 77, 0)
      fakeProc(root, 200, 500, 88, 0)
      # 1,148 idle processes: 1,150 in all
      for i in 0 ..< 1148: fakeStatOnly(root, 1000 + i)
      let s = newScanner(root)
      defer: s.close()
      const ms = 1_000_000'u64
      check s.periodNs == periodSmallNs
      s.scan(1000 * ms, 10, true)
      check s.list.len == 1150
      # above 1,100: 4 s, but the scan after a first reading comes at 2 s
      check s.periodNs == periodLargeNs
      check s.periodNow() == periodSmallNs
      check not s.due(2900 * ms, 0) and s.due(3000 * ms, 0)
      s.scan(3000 * ms, 10, true)
      check s.periodNow() == periodLargeNs
      check not s.due(6900 * ms, 0) and s.due(6900 * ms, 100 * ms) and s.due(7000 * ms, 0)
      var b = ""
      s.write(b, 0, 1, false)
      var hdr: Header
      var rows: seq[Row]
      parse(b, hdr, rows, 1)
      check hdr.interval == 4 and hdr.procs == 1150

      # 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
      # too; package power over the window is 12 W: rates are per second of
      # the 4 s, not of 2 s
      fakeProc(root, 100, 1200, 77, 8192)
      fakeProc(root, 200, 700, 88, 0)
      s.scan(7000 * ms, 12, true)
      let p = findProc(s, 100)
      check abs(s.windowS - 4) < 1e-9
      check abs(p.cpu - 50) < 0.001
      check p.rd == 2048
      check abs(p.watts - 6) < 0.001   # half the ticks
      check abs(findProc(s, 200).watts - 6) < 0.001
      check findProc(s, 1000).cpu == 0

      # down to 950 (between the thresholds): stays at 4 s
      for i in 948 ..< 1148: removeDir(root / $(1000 + i))
      s.scan(11000 * ms, 10, true)
      check s.list.len == 950
      check s.periodNs == periodLargeNs
      # below 900: back to 2 s
      for i in 848 ..< 948: removeDir(root / $(1000 + i))
      s.scan(15000 * ms, 10, true)
      check s.list.len == 850
      check s.periodNs == periodSmallNs
      # up to 1,050 (between): stays at 2 s
      for i in 848 ..< 1048: fakeStatOnly(root, 1000 + i)
      s.scan(17000 * ms, 10, true)
      check s.list.len == 1050
      check s.periodNs == periodSmallNs
      # a pause keeps the period (it follows the host) but needs a new window
      s.reset()
      check s.due(17001 * ms, 0)
      check s.periodNow() == periodSmallNs

suite "sensors":
  test "N payload round trip":
    var b = "t=1800000000\nfuture=1\n\n"
    writeRow(b, "cpu", "k10temp Tctl", "C", 70.875, 95)
    writeRow(b, "fans", "nct6798 fan2\twith tab", "rpm", 1203)
    writeRow(b, "voltage", "in0", "V", NaN)
    writeText(b, "battery", "State", "charging")
    b.add "gpu\tg0\tW\t-\nbad line\n"
    var rows: seq[Entry]
    parse(b, rows, 8)
    check rows.len == 4
    check rows[0].group == "cpu" and rows[0].label == "k10temp Tctl"
    check abs(rows[0].value - 70.88) < 0.001 and rows[0].max == 95
    check rows[1].label == "nct6798 fan2 with tab" and rows[1].value == 1203 and rows[1].max.isNaN
    check rows[2].text == "charging" and rows[2].value.isNaN
    check rows[3].value.isNaN
    check groupRank("cpu") < groupRank("fans")

  test "hwmon file names and chip groups":
    var k: Kind
    var n: uint32
    check hwmonFile("temp3_input", k, n) and k == kTemp and n == 3
    check hwmonFile("power1_average", k, n) and k == kPower
    for bad in ["temp1_label", "fan1_average", "in_input", "uevent"]: check not hwmonFile(bad, k, n)
    check chipGroup("k10temp") == "cpu" and chipGroup("nct6798") == "board" and chipGroup("gigabyte_wmi") == "board"
    check chipGroup("nvme") == "drives" and chipGroup("amdgpu") == "gpu"
    check chipGroup("iwlwifi_1") == "other" and chipGroup("acpitz") == "other"
    check not plausible(kTemp, 0) and plausible(kTemp, 45) and not plausible(kTemp, -273)

  test "hwmon tree: every reading, labels, groups, board max":
    let root = createTempDir("vitals-hwmon", "")
    defer: rmTree(root)
    let files = [("hwmon0/name", "k10temp\n"), ("hwmon0/temp1_input", "70875\n"), ("hwmon0/temp1_label", "Tctl\n"),
      ("hwmon0/temp3_input", "75250\n"), ("hwmon0/temp3_label", "Tccd1\n"), ("hwmon2/name", "nct6798\n"),
      ("hwmon2/fan2_input", "1203\n"), ("hwmon2/fan2_max", "2400\n"), ("hwmon2/in0_input", "1218\n"),
      ("hwmon2/temp1_input", "41000\n"), ("hwmon2/temp2_input", "-273000\n"), ("hwmon2/temp7_input", "52000\n"),
      ("hwmon2/temp7_crit", "100000\n"), ("hwmon10/name", "amdgpu\n"), ("hwmon10/power1_input", "32000000\n"),
      ("hwmon10/power1_average", "31000000\n"), ("hwmon10/in0_input", "949\n"), ("hwmon10/in0_label", "vddnb\n")]
    for (p, text) in files:
      createDir(root / p.parentDir)
      writeFile(root / p, text)
    let h = newHwmon()
    defer: h.close()
    h.root = root
    h.refreshAll(monoNs())
    var b = "\n"
    h.write(b)
    var rows: seq[Entry]
    parse(b, rows, 32)
    check rows.len == 8
    check rows[0].label == "k10temp Tctl" and rows[0].group == "cpu"
    check rows[1].label == "k10temp Tccd1"
    check rows[2].label == "nct6798 temp1" and rows[2].group == "board"
    check rows[3].label == "nct6798 temp7" and rows[3].max == 100
    check rows[4].group == "fans" and rows[4].max == 2400
    check rows[5].group == "voltage" and abs(rows[5].value - 1.218) < 1e-9
    check rows[6].label == "amdgpu vddnb" and rows[6].group == "gpu"
    check rows[7].label == "amdgpu power1" and rows[7].value == 32
    check h.boardMax() == 52

  test "battery uevent: health, signed power, time left":
    let b = parseUevent("POWER_SUPPLY_NAME=BAT0\nPOWER_SUPPLY_TYPE=Battery\nPOWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CYCLE_COUNT=412\nPOWER_SUPPLY_VOLTAGE_NOW=11800000\nPOWER_SUPPLY_POWER_NOW=9500000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=57000000\nPOWER_SUPPLY_ENERGY_FULL=48450000\nPOWER_SUPPLY_ENERGY_NOW=19000000\nPOWER_SUPPLY_CAPACITY=39\nPOWER_SUPPLY_TEMP=312\n")
    check b.state == "discharging" and b.pct == 39 and b.cycles == 412
    check abs(b.health - 85) < 1e-9 and abs(b.watts + 9.5) < 1e-9
    check abs(b.minutes - 120) < 1e-6 and abs(b.temp - 31.2) < 1e-9
    let c2 = parseUevent("POWER_SUPPLY_STATUS=Charging\nPOWER_SUPPLY_CURRENT_NOW=1500000\nPOWER_SUPPLY_VOLTAGE_NOW=12000000\nPOWER_SUPPLY_CHARGE_FULL=4000000\nPOWER_SUPPLY_CHARGE_FULL_DESIGN=5000000\nPOWER_SUPPLY_CHARGE_NOW=2500000\nPOWER_SUPPLY_CAPACITY=62\n")
    check abs(c2.watts - 18) < 1e-9 and abs(c2.health - 80) < 1e-9 and abs(c2.minutes - 60) < 1e-6
    check parseUevent("POWER_SUPPLY_TYPE=Mains\nPOWER_SUPPLY_ONLINE=1\n").pct.isNaN

  test "smc key groups":
    var g, w: string
    check smcGroup("Tp01", g, w) and g == "cpu"
    check smcGroup("Te05", g, w) and w == "E-core"
    check smcGroup("Tg0D", g, w) and g == "gpu"
    check smcGroup("Ts0P", g, w) and w == "Palm rest"
    check smcGroup("PSTR", g, w) and w == "System total"
    check smcGroup("VD0R", g, w) and g == "voltage"
    check not smcGroup("F0Ac", g, w) and not smcGroup("Tp0", g, w)

## Pure helpers of the macOS collector, plus a live smoke test.
## (Compiles to a no-op on Linux.)
when defined(macosx):
  import std/[unittest, strutils]
  import ../src/[sys, series, darwin, collect_macos]

  suite "collect_macos helpers":
    test "classifyTemp":
      check classifyTemp("PMU tdie3") == tkCpu
      check classifyTemp("PMU TP2g") == tkGpu
      check classifyTemp("PMU TP2s") == tkNone
      check classifyTemp("PMU TP") == tkNone
      check classifyTemp("pACC MTR Temp Sensor4") == tkCpu
      check classifyTemp("eACC MTR Temp Sensor0") == tkCpu
      check classifyTemp("GPU MTR Temp Sensor1") == tkGpu
      check classifyTemp("NAND CH0 temp") == tkSsd
      check classifyTemp("gas gauge battery") == tkBatt
      check classifyTemp("gas gauge battery 2") == tkNone
      check classifyTemp("") == tkNone

    test "wantChannel":
      check wantChannel("CPU Energy")
      check wantChannel("GPU Energy")
      check wantChannel("GPUPH")
      check wantChannel("GPU0")
      check wantChannel("ANE0")
      check wantChannel("DRAM0")
      check not wantChannel("ECPU0")
      check not wantChannel("DRAM DTL")
      check not wantChannel("GPU SRAM0")

    test "energyJ":
      check energyJ(5000, "mJ") == 5.0
      check energyJ(5e6, "uJ") == 5.0
      check energyJ(5e9, "nJ") == 5.0
      check energyJ(5000, "") == 5.0

    test "netKind and Tailscale addresses":
      check netKind("utun3", "utun3", ["en0"], ["en5"]) == "tailscale"
      check netKind("en0", "utun3", ["en0"], ["en5"]) == "wifi"
      check netKind("en5", "", ["en0"], ["en5"]) == "ether"
      check netKind("bridge0", "utun3", ["en0"], ["en5"]) == ""
      check netKind("utun3", "", [], []) == ""
      check isTailscaleAddr("utun1", [100'u8, 103, 80, 104])
      check isTailscaleAddr("utun1", [100'u8, 127, 0, 1])
      check not isTailscaleAddr("utun1", [100'u8, 128, 0, 1])
      check not isTailscaleAddr("utun1", [100'u8, 63, 0, 1])
      check not isTailscaleAddr("en0", [100'u8, 100, 0, 1])
      check not isTailscaleAddr("utun1", [10'u8, 0, 0, 1])

    test "fourcc":
      check fourcc("PSTR") == 0x50535452'u32
      check fourcc("flt ") == 0x666c7420'u32

  proc ifinfo2(index: uint16, flags: uint32, ib, ob: uint64, mlen = 32 + 80 + 8): string =
    result = newString(mlen)
    result[0] = char(mlen and 0xff)
    result[1] = char(mlen shr 8)
    result[3] = char(0x12)
    for i in 0 .. 3: result[8 + i] = char((flags shr (8 * i)) and 0xff)
    result[12] = char(index and 0xff)
    result[13] = char(index shr 8)
    if mlen >= 32 + 80:
      for i in 0 .. 7:
        result[96 + i] = char((ib shr (8 * i)) and 0xff)
        result[104 + i] = char((ob shr (8 * i)) and 0xff)

  suite "route messages":
    test "walks RTM_IFINFO2 and skips others":
      var other = newString(20)
      other[0] = char(20)
      other[3] = char(0x0c)   # RTM_NEWADDR
      let buf = ifinfo2(4, 1, 1000, 2000) & other & ifinfo2(7, 0, high(uint64), 5)
      var pos = 0
      var e: RtEntry
      check rtNext(buf, pos, e)
      check e.index == 4 and e.flags == 1 and e.ibytes == 1000 and e.obytes == 2000
      check rtNext(buf, pos, e)
      check e.index == 7 and e.ibytes == high(uint64) and e.obytes == 5
      check not rtNext(buf, pos, e)

    test "hostile lengths stop the walk":
      var pos = 0
      var e: RtEntry
      # too short to carry if_data64: skipped, not read past
      check not rtNext(ifinfo2(1, 1, 1, 1, mlen = 40), pos, e)
      pos = 0
      var b = ifinfo2(1, 1, 1, 1)
      b[0] = char(0xff); b[1] = char(0xff)   # claims 65535 bytes
      check not rtNext(b, pos, e)
      pos = 0
      b = ifinfo2(1, 1, 1, 1)
      b[0] = char(2); b[1] = char(0)         # length < 4 would loop forever
      check not rtNext(b, pos, e)
      pos = 0
      check not rtNext("", pos, e)
      pos = 0
      check not rtNext("\x10\x00", pos, e)
      # truncated tail after a good message
      pos = 0
      let t = ifinfo2(2, 1, 9, 9) & ifinfo2(3, 1, 9, 9)[0 ..< 50]
      check rtNext(t, pos, e) and e.index == 2
      check not rtNext(t, pos, e)

  suite "live collector":
    test "samples and describes this Mac":
      let reg = newRegistry()
      let c = newCollector(reg)
      var s: Sample
      s.reset(reg.count, nowS())
      c.sample(s)
      sleepMs(300)
      s.reset(reg.count, nowS())
      c.sample(s)
      check reg.find("cpu") == 0
      check s.get(reg.find("mem.total")) > 0
      check s.get(reg.find("cpu")) != MISSING
      check reg.find("c.0") >= 0
      check c.shared.dtS > 0.2
      var inf: string
      c.info(inf)
      check inf.startsWith("os=macos\n")
      check "\ncores=" in inf
      check c.profileReport(1).count('\n') == 10
      c.close()
      c.close()   # idempotent

else:
  echo "test_macos: skipped (not macOS)"

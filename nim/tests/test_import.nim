## import-host-telemetry and the xz decoder (port of import.zig's tests).

import std/[unittest, options, strutils, tempfiles]
import ../src/[sys, codec, store, config, importht, xz]

proc unhex(s: string): string =
  for i in countup(0, s.len - 2, 2): result.add char(parseHexInt(s[i .. i + 1]))

suite "xz":
  test "LZMA2 stored and compressed chunks, CRC64 and CRC32 checks":
    check xzDecode(unhex("fd377a585a000004e6d6b4460200210116000000742fe5a301002023636f6c7320742c6370752f31300a23726f777320320a3130302c310a352c310a00000000cb9cd28c820f36c400013921cf286b621fb6f37d010000000004595a")) ==
      "#cols t,cpu/10\n#rows 2\n100,1\n5,1\n"
    let big = unhex("fd377a585a0000016922de360200210116000000742fe5a3e0025700175d00341949ee8de9560c612a6f6bd33ce7b85a068cbefb6000000083f4e0ab00012fd804000000f1c048033e300d8b020000000001595a")
    check xzDecode(big) == repeat("hello hello hello hello world ", 20)
    # trailing bytes after the first stream are ignored (as Zig does)
    check xzDecode(big & "junk") == repeat("hello hello hello hello world ", 20)

  test "errors are named as Zig names them":
    proc err(d: string): string =
      try:
        discard xzDecode(d)
        ""
      except XzError as e: e.msg
    let good = unhex("fd377a585a0000016922de360200210116000000742fe5a3e0025700175d00341949ee8de9560c612a6f6bd33ce7b85a068cbefb6000000083f4e0ab00012fd804000000f1c048033e300d8b020000000001595a")
    check err("") == "EndOfStream"
    check err("\0\0\0\0" & good) == "NotXzStream"
    check err(good[0 ..< 9]) == "EndOfStream"
    var bad = good
    bad[8] = char(ord(bad[8]) xor 1)
    check err(bad) == "WrongChecksum"
    check err(good[0 ..< good.len - 3]) == "ReadFailed"
    for i in 12 ..< good.len:
      var m = good
      m[i] = char(ord(m[i]) xor 0x5a)
      discard err(m)   # never a crash

suite "import":
  test "parse host-telemetry archive and csv text":
    let t = parseTable("#ht1 host=gpu-box os=Linux interval=1\n#meta {\"if\":{\"eth0\":\"ether\"}}\n#cols t,cpu/10,mused\n#rows 3\n1796600000,1,1\n455,,5\n20000,0,-100\n", true)
    check t.host == "gpu-box"
    let sg = t.segments[0]
    check sg.rows == 3
    check sg.cols[0][2] == 1796600002
    check sg.cols[1][1] == MISSING
    check sg.cols[1][2] == 460
    check sg.cols[2][2] == 19900
    let c = parseTable("#ht1 host=gpu-box os=Linux interval=1\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44", false)
    check c.segments[0].rows == 2
    check c.segments[0].cols[1][1] == MISSING

  test "metric name mapping and conversion":
    let io = mapName("st.iof").get
    check io.name == "psi.io.f"
    check convert(250, 1, io) == 25
    check convert(731, 10, mapName("t.cpu").get) == 73
    let u = mapName("cbusy").get
    check u.name == "ht.cbusy" and convert(7, 1, u) == 7
    check mapName("psi.cpu").isNone
    check mapName("nic").get.name == "cpu.nice"
    let cpu = mapName("cpu").get
    check convert(9_000_000_000_000_000_000, 1, cpu) == high(int64)
    check convert(-9_000_000_000_000_000_000, 1, cpu) == low(int64)

  test "archives with impossible timestamps are corrupt":
    for text in ["#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n",
                 "#cols t,cpu/10\n#rows 2\n,1\n1,1\n"]:
      expect ImportError: discard parseTable(text, true)
    expect ImportError: discard parseTable("#cols t,cpu/10\n9000000000000000000,5\n", false)
    expect ImportError: discard parseTable("#cols t,cpu/10\n#rows 99999999999\n1\n1\n", true)

  test "rows out of time order are skipped, not a crash":
    let root = createTempDir("vitals-import", "")
    defer: rmTree(root)
    var cfg = defaultConfig()
    cfg.dataDir = root
    var scratch: Scratch
    var st = newStats()
    let base = 1_796_594_400'i64
    let raw = parseTable("#cols t,cpu/10\n" & $(base + 3700) & ",5\n" & $(base + 100) & ",6\n" & $(base + 7300) & ",7\n", false)
    importRaw(cfg, scratch, raw, base + 30 * 86400, st)
    check st.hours == 2
    let m1 = parseTable("#cols t,cpu/10\n" & $(base + 1000) & ",5\n" & $(base + 100) & ",6\n", false)
    importBuckets(cfg, scratch, m1, [cfg.tiers.m1, cfg.tiers.m15], base + 86400, st)
    let m1b = parseTable("#cols t,cpu/10\n" & $(base + 120) & ",5\n" & $(base + 60) & ",6\n" & $(base + 240) & ",7\n", false)
    importBuckets(cfg, scratch, m1b, [cfg.tiers.m1, cfg.tiers.m15], base + 86400, st)

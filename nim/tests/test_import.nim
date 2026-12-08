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

  test "block checks, index and footer are verified; any cut is an error":
    # Zig import.zig "xz: block checks, index and footer are verified; any
    # cut is an error": python lzma (preset 0: one stored LZMA2 chunk, so a
    # flipped data byte still decodes) with each check, and `xz -0
    # --block-size=20` (three blocks with sizes)
    proc ok(d: string): bool =
      try:
        discard xzDecode(d)
        true
      except XzError: false
    proc err(d: string): string =
      try:
        discard xzDecode(d)
        ""
      except XzError as e: e.msg
    let text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n"
    let crc32x = unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a")
    let crc64x = unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a")
    let sha = unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a")
    let none = unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a")
    let multi = unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a")
    let all = [crc32x, crc64x, sha, none, multi]
    for x in all:
      check xzDecode(x) == text
      # trailing bytes after the footer are ignored
      check xzDecode(x & "\0\0\0\0junk") == text
      # every cut is an error
      for n in 0 ..< x.len:
        if ok(x[0 ..< n]):
          checkpoint("cut at " & $n & " of " & $x.len & " decoded")
          fail()
    # Zig's std decoder accepted the CRC32 archive cut inside its check field
    check err(crc32x[0 ..< 12 + 12 + 3 + 52 + 1 + 2]) == "ReadFailed"
    # a data byte changed ("1,2" -> "1,3"): the check rejects it
    for x in [crc32x, crc64x, sha, multi]:
      var bad = x
      bad[bad.rfind("1,2\n") + 2] = '3'
      check err(bad) == "ReadFailed"
    # a flipped bit anywhere after the stream header is caught (a block with
    # check none relies on the index's sizes and CRC)
    for xi, x in all:
      for i in 12 ..< x.len:
        var bad = x
        bad[i] = char(ord(bad[i]) xor 0x10)
        try:
          if xzDecode(bad) != text and xi != 3:
            checkpoint("flip at " & $i & " decoded wrong text")
            fail()
        except XzError: discard
    # the stream header keeps std's error names
    check err("not xz at all") == "NotXzStream"
    check err(crc32x[0 ..< 8]) == "EndOfStream"
    var hb = crc32x
    hb[7] = '\x04'
    check err(hb) == "WrongChecksum"

  test "sha256 known answers":
    proc hex(a: array[32, uint8]): string =
      for b in a: result.add toHex(b, 2).toLowerAscii
    check hex(sha256("")) == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    check hex(sha256("abc")) == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    check hex(sha256(repeat('a', 1000))) == "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"

suite "xz end code":
  test "an LZMA chunk whose range coder does not end at code 0 is corrupt":
    # zig-fixes3: python lzma.compress(text, check=CHECK_CRC32, preset=0),
    # one LZMA chunk, its data at bytes 30..85
    proc err(d: string): string =
      try:
        discard xzDecode(d)
        ""
      except XzError as e: e.msg
    let text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n"
    let good = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a")
    check xzDecode(good) == text
    # the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
    var bad = good
    bad[84] = char(ord(bad[84]) xor 1)
    check err(bad) == "ReadFailed"
    # every one of the 440 single-bit flips of the LZMA data is rejected
    var decoded = 0
    for i in 30 ..< 85:
      for bit in 0 ..< 8:
        var y = good
        y[i] = char(ord(y[i]) xor (1 shl bit))
        if err(y) == "": inc decoded
    check decoded == 0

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

  test "a column line with too few fields names a bad field first, as Zig":
    # Zig allocates the column and parses the fields before it counts them
    proc err(text: string): string =
      try:
        discard parseTable(text, true)
        ""
      except ImportError as e: e.msg
    check err("#cols t,x\n#rows 9999999\nabc\n1\n") == "InvalidCharacter"
    check err("#cols t,x\n#rows 3\n1,2,3\n5,-\n") == "InvalidCharacter"
    check err("#cols t,x\n#rows 3\n1,2,3\n5,6\n") == "Corrupt"

  test "rows out of time order are skipped, not a crash":
    let root = createTempDir("vitals-import", "")
    defer: rmTree(root)
    var cfg = defaultConfig()
    cfg.dataDir = root
    var scratch: Scratch
    var st = newStats()
    let batch = newBatch(root)
    let base = 1_796_594_400'i64
    let raw = parseTable("#cols t,cpu/10\n" & $(base + 3700) & ",5\n" & $(base + 100) & ",6\n" & $(base + 7300) & ",7\n", false)
    importRaw(cfg, scratch, raw, base + 30 * 86400, st, batch)
    check st.hours == 2
    let m1 = parseTable("#cols t,cpu/10\n" & $(base + 1000) & ",5\n" & $(base + 100) & ",6\n", false)
    importBuckets(cfg, scratch, m1, [cfg.tiers.m1, cfg.tiers.m15], base + 86400, st, batch)
    let m1b = parseTable("#cols t,cpu/10\n" & $(base + 120) & ",5\n" & $(base + 60) & ",6\n" & $(base + 240) & ",7\n", false)
    importBuckets(cfg, scratch, m1b, [cfg.tiers.m1, cfg.tiers.m15], base + 86400, st, batch)
    check batch.flush()

## Filesystem space (port of fs.zig): `fs.<label>.used` and `fs.<label>.size`
## in MiB, where used = size - available-to-users (so used + free = size, as
## `df` users expect on btrfs, ZFS and APFS where "free" is shared).
##
## Only local, persistent filesystems at least 1 GiB in size are listed, and
## each device (Linux), ZFS pool or APFS container (macOS) appears once, under
## its shortest mount point. Labels: "/" -> "root", otherwise the last path
## component (sanitised); a ZFS pool is labelled with the pool name. When two
## filesystems would share a label (/mnt/a/data and /mnt/b/data), both take
## more of their path ("a-data", "b-data"); a label, once given to a
## filesystem, is kept while the daemon runs.
##
## The mount table and statfs are refreshed every 30 s; between refreshes the
## cached values are written every sample so live views always have them.
## Unlike Zig there is no limit on the number of mounts or on path lengths;
## labels keep Zig's 80-byte cap so series names match.

import std/strutils
import series
when defined(linux):
  import std/posix
  import sys
elif defined(windows):
  import sys, winapi

const
  maxFs* = 32
  refreshNs = 30'u64 * 1_000_000_000'u64
  minSize = 1'u64 shl 30
  labelCap = 80   ## Zig's label buffer
  pathMax = 1024  ## Zig's path buffer: longer mount paths are skipped; disk lists stop here

type
  Entry = object
    label, mount, key, devs: string
    usedId, sizeId: int
    has: bool
    usedMib, sizeMib: int64
    seen: bool

  Mnt* = object
    ## One mounted filesystem as listed by the OS.
    key*, mount*: string
    zfs*: bool
    size*, avail*, used*: uint64   ## used = size - free (for ZFS sums)

  Pick* = object
    key*, mount*: string
    zfs*: bool
    size*, avail*: uint64
    label*: string

  Fs* = ref object
    entries: seq[Entry]
    lastNs: uint64

proc newFs*(): Fs = Fs()

proc mulSat(a, b: uint64): uint64 =
  if a != 0 and b > high(uint64) div a: high(uint64) else: a * b

proc addSat(a, b: uint64): uint64 =
  if high(uint64) - a < b: high(uint64) else: a + b

proc capLabel(s: string): string =
  if s.len > labelCap: s[0 ..< labelCap] else: s

proc sanitize*(s: string): string =
  ## Alphanumerics, '-' and '_' kept, others become '_' (at most 80 bytes).
  for ch in s:
    if result.len == labelCap: break
    result.add(if ch in {'a'..'z', 'A'..'Z', '0'..'9', '-', '_'}: ch else: '_')
  if result.len == 0: result = "fs"

proc labelFor*(mount: string, parts: int): string =
  ## The last `parts` path components joined with '-', sanitised; "/" is root.
  if mount == "/": return "root"
  var e = mount.len
  while e > 0 and mount[e - 1] == '/': dec e
  let trimmed = mount[0 ..< e]
  var start = trimmed.len
  var k = 0
  while k < parts and start > 0:
    let i = trimmed.rfind('/', last = start - 1)
    start = if i >= 0: i else: 0
    inc k
  var a = start
  while a < trimmed.len and trimmed[a] == '/': inc a
  var rest = trimmed[a .. ^1]
  var tb = ""
  while rest.len > 0 and tb.len < labelCap:
    let slash = rest.find('/')
    let en = if slash >= 0: slash else: rest.len
    if tb.len > 0 and tb.len < labelCap: tb.add '-'
    let l = min(en, labelCap - tb.len)
    tb.add rest[0 ..< l]
    rest = if en < rest.len: rest[en + 1 .. ^1] else: ""
  sanitize(tb)

proc unescapeMount*(s: string, ok: var bool): string =
  ## Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\.
  ## `ok` is false when the path does not fit in Zig's 1024-byte buffer.
  ok = true
  var i = 0
  while i < s.len:
    if result.len == pathMax:
      ok = false
      return ""
    if s[i] == '\\' and i + 3 < s.len and s[i + 1] in {'0'..'7'} and s[i + 2] in {'0'..'7'} and
        s[i + 3] in {'0'..'7'}:
      let v = (ord(s[i + 1]) - 48) * 64 + (ord(s[i + 2]) - 48) * 8 + (ord(s[i + 3]) - 48)
      if v <= 255:
        result.add char(v)
        i += 4
        continue
    result.add s[i]
    inc i

proc unescapeMount*(s: string): string =
  var ok: bool
  unescapeMount(s, ok)

proc suffixed*(base: string, k: int): string =
  ## `base` with "-k" appended, `base` cut so the whole fits in a label: the
  ## suffix is never dropped, or two filesystems would write the same series.
  let suf = "-" & $k
  base[0 ..< min(base.len, labelCap - suf.len)] & suf

proc zfsMemberOf*(text, pool: string): bool =
  ## Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`.
  var typeOk, labelOk = false
  for line in text.split('\n'):
    if line == "E:ID_FS_TYPE=zfs_member": typeOk = true
    if line.startsWith("E:ID_FS_LABEL=") and line.len - 14 == pool.len and line.endsWith(pool): labelOk = true
  typeOk and labelOk

proc appendDisk*(outp: var string, disk: string) =
  ## Add `disk` to the comma-separated list unless it is there (or the list
  ## is full: 1024 bytes, about 100 disk names).
  for x in outp.split(','):
    if x == disk: return
  let sep = ord(outp.len > 0)
  if disk.len == 0 or outp.len + sep + disk.len > pathMax: return
  if sep == 1: outp.add ','
  outp.add disk

proc labelIn(ps: openArray[Pick], label: string): bool =
  for q in ps:
    if q.label == label: return true

proc uniqueLabels*(ps: var seq[Pick]) =
  ## Picks sharing a label take one more path component each round
  ## ("data" -> "a-data"), up to the whole path; any left equal get "-2"...
  for depth in 2 .. 16:
    var hit = newSeq[bool](ps.len)
    var clash = false
    for i in 0 ..< ps.len:
      for j in 0 ..< ps.len:
        if i != j and ps[i].label == ps[j].label:
          hit[i] = not ps[i].zfs
          clash = clash or hit[i]
    if not clash: return
    for i in 0 ..< ps.len:
      if hit[i]: ps[i].label = labelFor(ps[i].mount, depth)
  # still equal (the same path): the first keeps the label, the others
  # get -2, -3, ... in order ("data", "data-2", "data-3")
  for i in 0 ..< ps.len:
    let base = ps[i].label
    var k = 2
    while labelIn(ps.toOpenArray(0, i - 1), ps[i].label):
      ps[i].label = suffixed(base, k)
      inc k

proc pickAll*(mnts: openArray[Mnt]): seq[Pick] =
  ## One pick per key (device, ZFS pool, APFS container): its size, its
  ## shortest mount, and a label unique among the picks.
  for i in 0 ..< mnts.len:
    let m = mnts[i]
    var done = false
    for p in 0 ..< i:
      if mnts[p].key == m.key: done = true
    if done: continue
    var size = m.size
    var avail = m.avail
    var mount = m.mount
    if m.zfs:
      # pool: size = avail + sum of used over its mounted datasets
      var used = 0'u64
      avail = high(uint64)
      for o in mnts.toOpenArray(i, mnts.len - 1):
        if o.key == m.key:
          used = addSat(used, o.used)
          avail = min(avail, o.avail)
          if o.mount.len < mount.len: mount = o.mount
      size = addSat(used, avail)
    else:
      for o in mnts.toOpenArray(i, mnts.len - 1):
        if o.key == m.key and o.mount.len < mount.len: mount = o.mount
    if size < minSize or result.len == maxFs: continue
    result.add Pick(key: m.key, mount: mount, zfs: m.zfs, size: size, avail: avail,
                    label: if m.zfs: sanitize(m.key) else: labelFor(mount, 1))
  uniqueLabels(result)

# ------------------------------------------------------------------ Linux

when defined(linux):
  type CStatfs {.importc: "struct statfs", header: "<sys/vfs.h>".} = object
    f_bsize, f_frsize: clong
    f_blocks, f_bfree, f_bavail: culong

  proc cStatfs(path: cstring, buf: var CStatfs): cint {.importc: "statfs", header: "<sys/vfs.h>".}

  const linuxTypes = ["ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs",
                      "exfat", "fuseblk", "vfat", "jfs", "reiserfs"]

  proc parseMounts*(text: string, statf: proc (path: string, size, avail, used: var uint64): bool): seq[Mnt] =
    ## The listable filesystems of a /proc/self/mounts text (statf supplies sizes).
    for line in text.split('\n'):
      var toks: array[3, string]
      var n = 0
      for t in line.split(' '):
        if t.len == 0: continue
        toks[n] = t
        inc n
        if n == 3: break
      if n < 3: continue
      let (dev, mntEsc, ty) = (toks[0], toks[1], toks[2])
      if mntEsc == "/boot" or mntEsc == "/efi" or mntEsc.startsWith("/boot/"): continue
      if ty notin linuxTypes: continue
      # a path too long to keep is skipped (Zig's buffer is 1024 bytes):
      # cut, statfs would measure another directory
      var fits: bool
      let mnt = unescapeMount(mntEsc, fits)
      if not fits: continue
      var size, avail, used: uint64
      if not statf(mnt, size, avail, used): continue
      let isZfs = ty == "zfs"
      let slash = dev.find('/')
      let key = if isZfs and slash >= 0: dev[0 ..< slash] else: dev
      if isZfs and key.len > pathMax: continue
      result.add Mnt(key: key, mount: mnt, zfs: isZfs, size: size, avail: avail, used: used)

  proc statLinux(path: string, size, avail, used: var uint64): bool =
    if path.len == 0 or '\0' in path: return false
    var st: CStatfs
    if cStatfs(path.cstring, st) != 0: return false
    let bs = uint64(max(0'i64, int64(if st.f_frsize > 0: st.f_frsize else: st.f_bsize)))
    let blocks = uint64(st.f_blocks)
    let bfree = uint64(st.f_bfree)
    size = mulSat(blocks, bs)
    avail = mulSat(uint64(st.f_bavail), bs)
    used = mulSat(if blocks > bfree: blocks - bfree else: 0, bs)
    true

  proc listOs(): seq[Mnt] =
    var text: string
    if not readFileMax("/proc/self/mounts", 64 shl 20, text): return
    parseMounts(text, statLinux)

  proc addDisk(outp: var string, name: string) =
    ## Append the whole disk of block device `name` (a partition's parent).
    var disk = name
    if pathExists("/sys/class/block/" & name & "/partition"):
      var lb = newString(512)
      let n = readlink(cstring("/sys/class/block/" & name), cstring(lb), 512)
      if n > 0:
        lb.setLen(n)
        let last = lb.rfind('/')
        if last < 0: return
        let prev = if last == 0: -1 else: lb.rfind('/', last = last - 1)
        if prev < 0: return
        disk = lb[prev + 1 ..< last]
    appendDisk(outp, disk)

  proc leaves(outp: var string, name: string, depth: int) =
    if depth > 4: return
    var any = false
    for sl in listDir("/sys/class/block/" & name & "/slaves"):
      any = true
      leaves(outp, sl, depth + 1)
    if not any: addDisk(outp, name)

  proc linuxDevs(key: string, isZfs: bool): string =
    ## Block devices (as in the `d.<d>` series) under a filesystem: partitions
    ## map to their disk, device-mapper/md devices to their slaves, and a ZFS
    ## pool to the disks whose udev record says zfs_member with the pool label.
    if isZfs:
      for name in listDir("/sys/class/block"):
        var ok: bool
        let dev = readSmallOpt("/sys/class/block/" & name & "/dev", ok)
        if not ok: continue
        # a udev record lists every symlink: it can pass 4 KiB
        var ub: string
        if not readFileMax("/run/udev/data/b" & dev.strip, 1 shl 20, ub): continue
        if not zfsMemberOf(ub, key): continue
        addDisk(result, name)
      return
    if not key.startsWith("/dev/") or '\0' in key: return
    var rb = newString(4096)
    if realpath(key.cstring, cstring(rb)) == nil: return
    let rs = $cstring(rb)
    leaves(result, rs[rs.rfind('/') + 1 .. ^1], 0)

# ------------------------------------------------------------------ macOS

elif defined(macosx):
  type CStatfs {.importc: "struct statfs", header: "<sys/mount.h>".} = object
    f_bsize: uint32
    f_blocks, f_bfree, f_bavail: uint64
    f_flags: uint32
    f_fstypename: array[16, char]
    f_mntonname: array[1024, char]
    f_mntfromname: array[1024, char]

  proc getfsstat(buf: ptr CStatfs, bufsize: cint, mode: cint): cint {.importc, header: "<sys/mount.h>".}

  const
    MNT_LOCAL = 0x1000'u32
    MNT_DONTBROWSE = 0x100000'u32
    MNT_NOWAIT = 2.cint

  proc cstr(a: openArray[char]): string =
    for c in a:
      if c == '\0': break
      result.add c

  proc listOs(): seq[Mnt] =
    # as many entries as are mounted (getfsstat with no buffer counts them)
    let want = getfsstat(nil, 0, MNT_NOWAIT)
    if want <= 0: return
    var buf = newSeq[CStatfs](int(want) + 16)
    let cnt = getfsstat(addr buf[0], cint(buf.len * sizeof(CStatfs)), MNT_NOWAIT)
    if cnt <= 0: return
    for i in 0 ..< min(int(cnt), buf.len):
      let st = addr buf[i]
      if (st.f_flags and MNT_LOCAL) == 0: continue
      let mnt = cstr(st.f_mntonname)
      let frm = cstr(st.f_mntfromname)
      let ty = cstr(st.f_fstypename)
      if ty == "devfs" or ty == "autofs": continue
      # the sealed system volume and its siblings live under /System/Volumes;
      # "/" stands for the whole boot container.
      if mnt.startsWith("/System/Volumes/"): continue
      if (st.f_flags and MNT_DONTBROWSE) != 0 and mnt != "/": continue
      if not frm.startsWith("/dev/disk"): continue
      # APFS container identity: /dev/diskNsM[sK] -> diskN
      let dn = frm[5 .. ^1]
      var e = 4
      while e < dn.len and dn[e] in {'0'..'9'}: inc e
      let key = if ty == "apfs": dn[0 ..< e] else: dn
      let bs = uint64(st.f_bsize)
      let blocks = uint64(st.f_blocks)
      let bfree = uint64(st.f_bfree)
      result.add Mnt(key: key, mount: mnt, size: mulSat(blocks, bs), avail: mulSat(uint64(st.f_bavail), bs),
                     used: mulSat(if blocks > bfree: blocks - bfree else: 0, bs))

# ------------------------------------------------------------------ Windows

elif defined(windows):
  proc listOs(): seq[Mnt] =
    var buf: array[512, uint16]
    let n = int(GetLogicalDriveStringsW(DWORD(buf.len), addr buf[0]))
    if n <= 0 or n > buf.len: return
    var i = 0
    while i < n and buf[i] != 0'u16:
      var j = i
      while j < n and buf[j] != 0'u16: inc j
      let dt = GetDriveTypeW(addr buf[i])
      if dt == DRIVE_FIXED or dt == DRIVE_REMOVABLE:
        var avail, total, free: uint64
        if GetDiskFreeSpaceExW(addr buf[i], addr avail, addr total, addr free) != 0 and total > 0:
          let root = fromWide(addr buf[i], j - i)
          let label = if root.len >= 2 and root[1] == ':': $toLowerAscii(root[0]) else: sanitize(root)
          result.add Mnt(key: label, mount: root, size: total, avail: avail,
                         used: if total > free: total - free else: 0'u64)
      i = j + 1

# ------------------------------------------------------------------ common

proc labelUsed(f: Fs, label: string): bool =
  for e in f.entries:
    if e.label == label: return true
  false

proc findKey(f: Fs, key: string): int =
  for i, e in f.entries:
    if e.key == key: return i
  -1

proc refresh(f: Fs, reg: Registry) =
  for e in f.entries.mitems: e.seen = false
  let picks = pickAll(listOs())
  for pk in picks:
    var i = f.findKey(pk.key)
    if i < 0:
      if f.entries.len == maxFs: continue
      # a label taken by an earlier filesystem (one that went away or was
      # relabelled) gets a numeric suffix
      var label = pk.label
      var k = 2
      while f.labelUsed(label):
        label = suffixed(pk.label, k)
        inc k
      var e = Entry(key: pk.key, label: label)
      e.usedId = reg.add("fs." & label & ".used", 1)
      e.sizeId = reg.add("fs." & label & ".size", 1)
      when defined(linux): e.devs = linuxDevs(pk.key, pk.zfs)
      f.entries.add e
      i = f.entries.high
    let e = addr f.entries[i]
    e.mount = pk.mount
    e.seen = true
    e.has = true
    e.sizeMib = int64(pk.size shr 20)
    e.usedMib = int64((if pk.size > pk.avail: pk.size - pk.avail else: 0) shr 20)

proc sample*(f: Fs, reg: Registry, s: var Sample, nowNs: uint64) =
  ## Refresh if due, then write the cached values into the sample.
  if f.lastNs == 0 or nowNs - f.lastNs >= refreshNs:
    f.lastNs = nowNs
    f.refresh(reg)
  for e in f.entries:
    if not e.seen or not e.has: continue
    s.set(e.usedId, e.usedMib)
    s.set(e.sizeId, e.sizeMib)

proc info*(f: Fs, outp: var string) =
  ## `fs.<label>=<mount point>` lines for the host description.
  for e in f.entries:
    if not e.seen: continue
    outp.add "fs." & e.label & "=" & e.mount & "\n"
    if e.devs.len > 0: outp.add "fs." & e.label & ".dev=" & e.devs & "\n"

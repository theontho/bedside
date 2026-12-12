## TUI tests: ports of the Zig inline tests of term, graph, btheme, btop,
## fleet, jobsview and tui, plus hostile daemon frames (direct and through a
## fake daemon on a unix socket). Any Defect fails the run.

import std/[unittest, strutils, math, os, tables]
import ../src/[sys, term, graph, btheme, config, proto, store, series, keys, hits, panelstate]
when isWindows:
  import ../src/winapi
else:
  import std/posix
from ../src/procs import keyMem
import ../src/btop {.all.}
import ../src/fleet {.all.}
import ../src/jobsview {.all.}
import ../src/tui_classic {.all.}
import ../src/tuiapp {.all.}
import ../src/tui {.all.}

proc screenHas(sc: Screen, needle: string): bool =
  for y in 0 ..< sc.h:
    var line = ""
    for x in 0 ..< sc.w: discard utf8Put(line, sc.back[y * sc.w + x].ch)
    if needle in line: return true
  false

proc devNull(): cint =
  when isWindows: -1.cint
  else: posix.open("/dev/null", O_WRONLY)

proc closeNull(fd: cint) =
  when not isWindows:
    if fd >= 0: discard posix.close(fd)

# ---------------------------------------------------------------- term

suite "term":
  test "screen diff only writes changes":
    let s = newScreen()
    s.resize(10, 2)
    s.clear()
    discard s.text(0, 0, "hello", stBold, 10)
    let fd = devNull()
    defer: closeNull(fd)
    check s.flush(fd) > 20
    s.clear()
    discard s.text(0, 0, "hello", stBold, 10)
    check s.flush(fd) == 0
    s.put(9, 1, 0x2588, fgc(cRed))
    let third = s.flush(fd)
    check third > 0 and third < 30

  test "256-colour mapping and colour SGR":
    check to256(0, 0, 0) == 16
    check to256(255, 255, 255) == 231
    check to256(255, 0, 0) == 196
    check to256(0, 255, 0) == 46
    check to256(128, 128, 128) == 244
    let saved = colorMode
    defer: colorMode = saved
    var b = ""
    colorMode = cmTruecolor
    sgr(b, Style(fg: rgb(1, 2, 3), bg: idx(236), bold: true))
    check b == "\e[0;1;38;2;1;2;3;48;5;236m"
    b = ""
    colorMode = cmX256
    sgr(b, Style(fg: rgb(255, 0, 0)))
    check b == "\e[0;38;5;196m"
    b = ""
    sgr(b, fgc(cRed))
    check b == "\e[0;31m"
    b = ""
    colorMode = cmTruecolor
    sgr(b, Style(fg: rgb(255, 255, 255), bg: rgb(255, 255, 255), bold: true, dim: true))
    check b.len <= maxSgr

  test "UTF-8: invalid and truncated input never crashes":
    check ulen("héllo") == 5
    check ulen("\xff\xfe") == 2
    check cutBytes("ab°C", 3) == "ab"
    let s = newScreen()
    s.resize(8, 1)
    check s.text(0, 0, "a\xe2\x82", stPlain, 8) == 3
    check s.back[1].ch == 0xFFFD

# ---------------------------------------------------------------- graph

type Vals = object
  v: seq[float32]
proc at(z: Vals, n, i: int): float32 = fslice(z.v).at(n, i)

suite "graph":
  test "braille cells":
    check cell(0, 0, dUp) == 0x2800
    check cell(4, 4, dUp) == 0x28FF
    check cell(4, 4, dDown) == 0x28FF
    check cell(1, 0, dUp) == 0x2840
    check cell(0, 1, dUp) == 0x2880
    check cell(1, 1, dUp) == 0x28C0
    check cell(1, 1, dDown) == 0x2809
    check cell(4, 0, dUp) == 0x2847
    check cell(2, 3, dUp) == 0x28F4

  test "levels and scaling":
    check level(NaN.float32, 100, 2) == 0
    check level(0, 100, 2) == 0
    check level(0.1, 100, 2) == 1
    check level(50, 100, 2) == 4
    check level(250, 100, 2) == 8
    check level(Inf.float32, Inf, 2) == 8  # NaN ratio clamps like Zig (no crash)
    check niceTop(0) == 1
    check niceTop(1) == 1
    check niceTop(1001) == 2000
    check niceTop(3.3e6) == 5e6
    check niceTop(0.31) == 0.5

  test "gradient endpoints and quantization":
    let g0 = gradient(0)
    let g1 = gradient(1)
    check g0.g8 > g0.r8
    check g1.r8 > g1.g8
    check gradient(0.5001) == gradient(0.5)
    check gradient(0) == rgb(0x77, 0xca, 0x9b)
    check gradient(0.5) == rgb(0xcb, 0xc0, 0x6c)
    check gradient(-3) == gradient(0)
    check gradient(7) == gradient(1)
    check gradient(NaN) == gradient(1)

  test "graph draws inside its box, up and down":
    let s = newScreen()
    s.resize(10, 6)
    s.clear()
    let vals = Vals(v: @[0'f32, 25, 50, 100, NaN, 75])
    graph.draw(s, 2, 1, 3, 2, vals, opts())
    graph.draw(s, 2, 3, 3, 2, vals, opts(dir = dDown, color = cbValue))
    check s.clipped == 0
    check s.back[2 * 10 + 2].ch == cell(0, 2, dUp)
    check s.back[1 * 10 + 2].ch == 32
    check s.back[2 * 10 + 3].ch == cell(4, 4, dUp)
    check s.back[1 * 10 + 3].ch == cell(0, 4, dUp)
    check s.back[3 * 10 + 2].ch == cell(0, 2, dDown)
    check s.back[0].ch == 32
    check s.back[1 * 10 + 5].ch == 32
    meter(s, 0, 5, 10, 40, meterOpts())
    check s.clipped == 0
    check s.back[5 * 10 + 3].st.fg.kind == ikRgb

# ---------------------------------------------------------------- btheme

suite "btheme":
  test "theme colours: hex, grey, decimal":
    var k: Ink
    check parseColor("#2d353b", k) and k == rgb(0x2d, 0x35, 0x3b)
    check parseColor("#60", k) and k == rgb(0x60, 0x60, 0x60)
    check parseColor("10 20 30", k) and k == rgb(10, 20, 30)
    check not parseColor("", k)
    check not parseColor("1 2 300", k)

  test "theme file overrides the default; unset mid/end follow btop":
    var t = defaultTheme
    parseTheme(t, "# comment\ntheme[main_bg]=\"#2d353b\"\ntheme[cpu_box]=\"#d699b6\"\ntheme[cpu_start]=\"#83c092\"\n" &
      "theme[cpu_mid]=\"#7fbbb3\"\ntheme[cpu_end]=\"#d699b6\"\ntheme[temp_start]=\"#000000\"\ntheme[temp_mid]=\"\"\n" &
      "theme[temp_end]=\"#ffffff\"\ntheme[used_start]=\"#a7c080\"\ntheme[used_mid]=\"\"\ntheme[used_end]=\"\"\n")
    check t.mainBg == rgb(0x2d, 0x35, 0x3b)
    check t.cpuBox == rgb(0xd6, 0x99, 0xb6)
    check t.cpu.m == rgb(0x7f, 0xbb, 0xb3)
    check t.temp.m == rgb(0x80, 0x80, 0x80)
    check t.used.s == t.used.e
    check t.netBox == defaultTheme.netBox

  test "btop.conf options":
    var o = defaultOpts()
    var name: string
    check parseConf(o, "color_theme = \"current\"\ntheme_background = false\nrounded_corners = true\n" &
      "cpu_single_graph = false\nshow_coretemp = false\nnet_sync = true\nupdate_ms = 1500\n", name)
    check name == "current"
    check not o.background and o.rounded and not o.coretemp and o.netSync
    check o.updateMs == 1500

# ---------------------------------------------------------------- btop

proc fakeApp(mac: bool): App =
  btheme.cur = defaultTheme
  btheme.opts = defaultOpts()
  let app = newApp(defaultConfig())
  app.hosts.add Host(name: "local", address: "/nonexistent")
  var names = @["cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail",
    "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem",
    "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r", "d.nvme0n1.w", "d.sda.u", "d.sda.r",
    "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx", "n.eno1.tx",
    "n.eno1.rxtot", "n.eno1.txtot"]
  for i in 0 ..< (if mac: 10 else: 12): names.add "c." & $i
  app.dir.reset(names.len)
  for i, nm in names:
    app.dir.set(i, nm, 1)
    app.dir.vals[i] = int64(10 + (i * 37) mod 90)
  app.tracks.sync(app.dir.names)
  app.info.set(if mac:
    "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
  else:
    "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n")
  for i in 0 ..< 700:
    app.hCpu.push(float64(i mod 100))
    app.hRx.push(float64((i * 7919) mod 5_000_000))
    app.hTx.push(float64((i * 104729) mod 800_000))
    app.tracks.push(app.dir)
  app.style = asBtop
  app.haveData = true
  app

proc fakePanels(app: App) =
  app.info.set(app.info.buf & "procs=cpu,mem,disk,energy\nsensors=1\n")
  var pb = "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n"
  for i in 0 ..< 60:
    pb.add $(1000 + i) & "\tsecretuser\t" & $(99 - i) & ".5\t" & $((60 - i) * 1048576) & "\t" & $(i * 4096) & "\t" &
           $(i * 512) & "\t-\t-\t" & $(i mod 7) & ".25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n"
  app.pv.onProcs(pb)
  let sens = "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n" &
    "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n" &
    "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n"
  app.pv.onSensors(sens)

suite "btop":
  test "plan: boxes tile the screen at every size":
    for sz in [(200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (40, 24)]:
      for hp in [(true, true), (false, true), (false, false)]:
        let p = plan(sz[0], sz[1], hp[0], hp[1])
        var cover = newSeq[int](200 * 60)
        for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power]:
          if r.h == 0: continue
          check r.w >= 4 and r.h >= 3
          check r.x + r.w <= sz[0] and r.y + r.h <= p.footerY
          for y in r.y ..< r.y + r.h:
            for x in r.x ..< r.x + r.w: inc cover[y * 200 + x]
        for y in 0 ..< p.footerY:
          for x in 0 ..< sz[0]: check cover[y * 200 + x] == 1
        if sz[0] >= 100: check p.disks.h > 0 and (p.gpu.h > 0) == hp[0] and (p.power.h > 0) == hp[1]
      # with the process and sensors boxes, both ways of the `o` key
      for o0 in [BoxOpts(hasPower: true, procs: true, sensors: true), BoxOpts(procs: true),
                 BoxOpts(hasPower: true, sensors: true)]:
        for flip in [false, true]:
          var o = o0
          o.flip = flip
          let p = planWith(sz[0], sz[1], o)
          var cover = newSeq[int](200 * 60)
          for r in [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors]:
            if r.h == 0 or r.w == 0: continue
            check r.w >= 4 and r.h >= 3
            check r.x + r.w <= sz[0] and r.y + r.h <= p.footerY
            for y in r.y ..< r.y + r.h:
              for x in r.x ..< r.x + r.w: inc cover[y * 200 + x]
          for y in 0 ..< p.footerY:
            for x in 0 ..< sz[0]: check cover[y * 200 + x] == 1
          let on = p.procs.h > 0 or p.sensors.h > 0
          case p.kind
          of kWide: check on == not flip
          of kMedium: check on == flip
          else:
            if flip: check not on
    # narrow 60x40 has room for the process box after the others
    check planWith(60, 40, BoxOpts(hasPower: true, procs: true, sensors: true)).procs.h >= 6
    # a strip 200 wide takes both
    let sp = planWith(200, 14, BoxOpts(hasPower: true, procs: true, sensors: true))
    check sp.procs.h > 0 and sp.sensors.h > 0
    check plan(200, 55, true, true).kind == kWide
    check plan(160, 50, true, true).kind == kWide
    check plan(120, 40, true, true).kind == kMedium
    check plan(80, 30, true, true).kind == kNarrow
    let n = plan(60, 40, true, true)
    check n.gpu.h > 0 and n.power.h > 0 and n.disks.h > 0

  test "formatting":
    check rateStr(1.21 * 1048576) == "1.21 MiB/s"
    check rateStr(512) == "512 B/s"
    check mbps(1.25e6) == "10.0 Mbps"
    check uptimeStr(7 * 86400 + 15 * 3600 + 28 * 60 + 5) == "up 7d 15:28"
    check uptimeStr(300) == "up 00:05"
    check rateStr(niceRate(9.54 * 1048576)) == "10.0 MiB/s"
    check rateStr(niceRate(0)) == "1.00 KiB/s"
    check rateStr(niceRate(300 * 1024)) == "500 KiB/s"
    check rateStr(niceRate(650 * 1024)) == "1.00 MiB/s"
    check human(660, "") == "660B"
    check human(7.1 * 1024 * 1024 * 1024, "") == "7.1G"

  test "zoom source resamples the whole window":
    let z = @[1'f32, 2, 3, 4, 5, 6, 7, 8]
    let src = zoomSrc(fslice(z))
    check src.at(4, 0) == 2
    check src.at(4, 3) == 8
    check src.at(16, 0) == 1
    check src.at(16, 15) == 8

  test "btop layout writes stay inside their boxes at every size":
    let sizes = [(200, 55), (160, 50), (120, 40), (80, 30), (40, 60), (60, 40), (100, 24), (150, 24),
      (200, 10), (160, 12), (120, 16), (100, 8), (60, 20), (48, 6), (24, 50), (34, 40), (16, 30), (30, 12),
      (120, 4), (80, 3), (20, 2)]
    for mac in [false, true]:
      for pmode in 0..2:
        let app = fakeApp(mac)
        # 0: an old daemon (no panels); 1: panels as default; 2: `o` pressed
        if pmode > 0: fakePanels(app)
        app.panelsFlip = pmode == 2
        for sz in sizes:
          app.scr.resize(sz[0], sz[1])
          # a page taller than the window is checked at every position
          app.vscroll = 0
          var seenProcs, seenSensors = false
          while true:
            app.scr.clear()
            app.scr.clipped = 0
            btop.draw(app)
            if app.scr.clipped != 0:
              echo "clipped at ", sz, " mac=", mac, " panels=", pmode, " scroll=", app.vscroll, ": ", app.scr.clipped
            check app.scr.clipped == 0
            let want = if sz[0] < bareBelow and sz[1] >= 6 and plan(sz[0], sz[1], false, true).kind == kNarrow: 0x2500'u32 else: 0x256D'u32
            if sz[1] >= 6 and app.vscroll == 0: check app.scr.back[0].ch == want
            if sz[1] >= 6 and sz[0] >= bareBelow: check app.scr.back[(sz[1] - 1) * sz[0]].ch != 32
            seenProcs = seenProcs or screenHas(app.scr, "sshd-session")
            seenSensors = seenSensors or screenHas(app.scr, "cpu")
            if app.vscroll >= app.vmax: break
            app.vscroll = min(app.vscroll + 3, app.vmax)
          # the boxes show their rows wherever the layout gave them room
          let p = planWith(sz[0], sz[1], app.boxOpts(true))
          if p.procs.h >= 4 and p.procs.w >= 30:
            if not seenProcs: echo "no process rows at ", sz, " mac=", mac, " panels=", pmode
            check seenProcs
          if p.sensors.h >= 3 and p.sensors.w >= 24: check seenSensors

  test "process box: sort keys, scrolling, only offered keys shown":
    let app = fakeApp(false)
    fakePanels(app)
    app.scr.resize(200, 55)
    app.scr.clear()
    btop.draw(app)
    check app.pv.wantProcs and app.pv.wantSensors
    check screenHas(app.scr, "c cpu")
    check screenHas(app.scr, "e energy")
    check not screenHas(app.scr, "n net")   # not offered by this host
    check screenHas(app.scr, "W est")
    check screenHas(app.scr, "37 other users")
    check screenHas(app.scr, "↑↓ 1-")
    check app.pv.onKey('m', app.info)
    check not app.pv.onKey('n', app.info)
    check app.pv.key == keyMem
    app.pv.scrollBy(5)
    check app.pv.scroll == 5
    app.pv.scrollBy(-100)
    check app.pv.scroll == 0
    app.pv.scrollBy(10_000)   # clamped to the last page
    check app.pv.scroll + app.pv.visible <= 412
    app.scr.clear()
    app.scr.clipped = 0
    btop.draw(app)
    check app.scr.clipped == 0

  test "classic and fleet views do not ask for processes or sensors":
    let app = fakeApp(true)
    fakePanels(app)
    app.style = asClassic
    app.scr.resize(200, 55)
    app.pv.wantProcs = false
    app.pv.wantSensors = false
    app.scr.clear()
    tui.draw(app)
    check not app.pv.wantProcs and not app.pv.wantSensors

  test "btop boxes do not move when values change":
    let app = fakeApp(false)
    app.scr.resize(160, 50)
    var first = newSeq[bool](160 * 50)
    for fr in 0 ..< 12:
      for i in 0 ..< app.dir.vals.len:
        app.dir.vals[i] = if (i + fr) mod 5 == 0: MISSING else: int64(5 + (i * 13 + fr * 29) mod 95)
      app.scr.clear()
      app.scr.clipped = 0
      btop.draw(app)
      check app.scr.clipped == 0
      for i, c in app.scr.back:
        let corner = c.ch == 0x256D or c.ch == 0x256F
        if fr == 0: first[i] = corner else: check first[i] == corner

  test "stacked braille graph colours cells by the segment with most dots":
    let s = newScreen()
    s.resize(4, 2)
    s.clear()
    let a = @[10'f32, 10, 10, 10, 10, 10, 10, 10]
    let b = @[40'f32, 40, 40, 40, 40, 40, 40, 40]
    let c = @[50'f32, 50, 50, 50, 50, 50, 50, 50]
    let inks = [rgb(1, 0, 0), rgb(2, 0, 0), rgb(3, 0, 0)]
    let g = btop.Reg(s: s, r: btop.Rect(w: 4, h: 2))
    stackedGraph(g, [zoomSrc(fslice(a)), zoomSrc(fslice(b)), zoomSrc(fslice(c))], inks, 100)
    check s.clipped == 0
    check s.back[4].st.fg == inks[1]
    check s.back[0].st.fg == inks[2]
    check s.back[0].ch == cell(4, 4, dUp)

  test "before data arrives every view says loading, never empty results":
    let app = fakeApp(false)
    app.scr.resize(120, 40)
    app.haveData = false
    for sty in [asBtop, asClassic]:
      for jobs in [false, true]:
        for conning in [true, false]:
          app.style = sty
          app.showJobs = jobs
          app.connecting = conning
          app.hasConn = not conning
          app.conn.fd = -1
          app.jobs.have = false
          app.connectNs = monoNs()
          app.scr.clipped = 0
          tui.draw(app)
          check app.scr.clipped == 0
          check screenHas(app.scr, if conning: "connecting to local" else: "loading…")
          check not screenHas(app.scr, "no agent-coord jobs running")
          check not screenHas(app.scr, "n/a")
    app.hasConn = true
    app.connecting = false
    app.showJobs = false
    app.connectNs = monoNs() - 11_000_000_000'u64
    tui.draw(app)
    check screenHas(app.scr, "still waiting for data from local")
    app.hasConn = false

  test "host switch A -> B -> A: never A's data under B, cached A marked with age":
    let app = fakeApp(false)
    app.hosts.add Host(name: "nas", address: "/nonexistent")
    app.scr.resize(160, 50)
    app.loaded = 0
    app.jobs.onJobs("{\"live\":[{\"label\":\"train-on-A\",\"lease\":\"L1\"}],\"done\":[]}")
    app.hasConn = true
    app.conn.fd = -1
    for sty in [asBtop, asClassic]:
      for jobs in [false, true]:
        app.style = sty
        app.showJobs = jobs
        var since: int64
        app.hostI = 1
        check not app.switchState(since)
        tui.draw(app)
        check not screenHas(app.scr, "gpu-box")
        check not screenHas(app.scr, "train-on-A")
        check not screenHas(app.scr, "Ryzen")
        check screenHas(app.scr, "loading…")
        check screenHas(app.scr, "nas")
        app.hostI = 0
        check app.switchState(since)
        tui.draw(app)
        check screenHas(app.scr, "gpu-box")
        check screenHas(app.scr, "cached 0s ago")
        if jobs: check screenHas(app.scr, "train-on-A")
        var b = ""
        b.addI64(nowS())
        b.addU16(uint16(app.dir.vals.len))
        for v in app.dir.vals: b.addI32(int32(v))
        app.onLive(b)
        let again = app.jobs.raw
        app.jobs.onJobs(again)
        tui.draw(app)
        check not screenHas(app.scr, "cached")
    app.hasConn = false

  test "privacy 2 shows the tailnet traffic as vpn, not the product name":
    let app = fakeApp(false)
    defer: privacy = 0
    # add a tailnet interface beside eno1
    var names = app.dir.names
    names.add "n.tailscale0.rx"
    names.add "n.tailscale0.tx"
    app.dir.reset(names.len)
    for i, nm in names:
      app.dir.set(i, nm, 1)
      app.dir.vals[i] = int64(10 + (i * 37) mod 90)
    app.tracks.sync(app.dir.names)
    app.info.set("host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\nif.tailscale0=tailscale\n")
    app.scr.resize(200, 55)
    for sty in [asBtop, asClassic]:
      app.style = sty
      for lvl in 0..2:
        privacy = lvl
        app.scr.clear()
        tui.draw(app)
        check screenHas(app.scr, "tailscale") == (lvl < 2)
        check screenHas(app.scr, "vpn ▼") == (lvl >= 2)

  test "privacy modes hide names, then hardware":
    let app = fakeApp(false)
    defer: privacy = 0
    for sty in [asBtop, asClassic]:
      app.style = sty
      for sz in [(200, 55), (120, 40), (60, 40), (160, 12)]:
        app.scr.resize(sz[0], sz[1])
        for lvl in 0..2:
          privacy = lvl
          tui.draw(app)
          if lvl == 0 and sty == asBtop and sz[0] == 200:
            check screenHas(app.scr, "gpu-box")
            check screenHas(app.scr, "Ryzen")
          if lvl >= 1:
            check not screenHas(app.scr, "gpu-box")
            check not screenHas(app.scr, "192.168")
          if lvl >= 2:
            check not screenHas(app.scr, "Ryzen")
            check not screenHas(app.scr, "RTX")
            check not screenHas(app.scr, "models")
            check not screenHas(app.scr, "nvme")

# ---------------------------------------------------------------- classic layout

suite "classic":
  test "layout stays put when panel heights fluctuate":
    var frame = 0
    let measure: Measure = proc (gh: int, outp: var array[16, int]): int =
      let a = [10, 10, 5, 5]
      let b = [10, 9, 5, 5]
      let src = if frame mod 2 == 0: a else: b
      for i, x in src: outp[i] = x + gh
      src.len
    var l: Layout
    var h: array[16, int]
    let key = LayoutKey(w: 160, h: 50, np: 4)
    discard l.plan(key, 50, 2, measure, h)
    let side0 = l.side
    let gh0 = l.gh
    frame = 1
    var fresh: Layout
    discard fresh.plan(key, 50, 2, measure, h)
    check side0[0..3] != fresh.side[0..3]
    for i in 0 ..< 20:
      frame = i
      discard l.plan(key, 50, 2, measure, h)
      check l.side[0..3] == side0[0..3]
      check l.gh == gh0
    discard l.plan(key, 2 + 15 + 2 * gh0 - 2, 2, measure, h)
    check l.side[0..3] == side0[0..3]
    check l.gh < gh0
    discard l.plan(LayoutKey(w: 100, h: 50, np: 4), 50, 2, measure, h)
    check l.key.w == 100

  test "classic writes stay on screen at every size":
    let app = fakeApp(true)
    app.style = asClassic
    for sz in [(200, 55), (120, 40), (84, 30), (83, 30), (60, 40), (20, 5), (19, 5), (40, 4)]:
      app.scr.resize(sz[0], sz[1])
      app.scr.clipped = 0
      tui.draw(app)

# ---------------------------------------------------------------- fleet

proc fakeHost(f: Fleet, i: int, kind: char) =
  let h = f.hosts[i]
  if kind == 'x':
    h.state = sDown
    h.reconnectAtNs = monoNs() + 4_000_000_000'u64
    return
  let names = ["cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp",
               "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u",
               "n.eno1.rx", "n.eno1.tx"]
  h.dir.reset(names.len)
  for k, nm in names:
    h.dir.set(k, nm, 1)
    h.dir.vals[k] = int64(5 + (k * 37) mod 90)
  h.dir.vals[3] = 64000
  h.info.set(if kind == 'g': "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
             else: "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n")
  h.have = true
  h.liveSeen = true
  h.state = sLive
  h.lastFrameNs = monoNs()
  for _ in 0 ..< 300: pushHist(h)

suite "fleet":
  test "fleet layout writes stay inside the screen at every size":
    let f = newFleet([Host(name: "local", address: "/nonexistent"), Host(name: "gpu-box", address: "127.0.0.1:1"),
                      Host(name: "nas", address: "127.0.0.1:2"), Host(name: "away", address: "127.0.0.1:3")])
    fakeHost(f, 0, 'g')
    fakeHost(f, 1, 'g')
    f.hosts[1].info.set("host=gpu-box2\ngpu.g0=RTX 3090\n")
    fakeHost(f, 2, 'n')
    fakeHost(f, 3, 'x')
    let s = newScreen()
    for sz in [(200, 55), (120, 40), (80, 24), (40, 60), (60, 40), (30, 20), (20, 5), (160, 12), (100, 10), (1, 1)]:
      s.resize(sz[0], sz[1])
      s.clear()
      s.clipped = 0
      fleet.draw(f, s, "")
      check s.clipped == 0

  test "fleet hides a host that reports the same name as an earlier one":
    let f = newFleet([Host(name: "local", address: "/x"), Host(name: "mac", address: "/y")])
    f.hosts[0].info.set("host=mac\n")
    f.hosts[1].info.set("host=mac\n")
    f.markDups()
    check not f.hosts[0].dup and f.hosts[1].dup

# ---------------------------------------------------------------- jobs view

suite "jobsview":
  test "untracked host says so instead of 'no jobs'; unknown host says loading":
    let s = newScreen()
    s.resize(100, 6)
    let v = newView()
    v.have = true
    s.clear()
    v.draw(s, "mac", true, 0)
    check screenHas(s, "does not track agent-coord jobs (an older version)")
    check not screenHas(s, "no agent-coord jobs running")
    v.off = true
    s.clear()
    v.draw(s, "mac", true, 0)
    check screenHas(s, "job tracking is off on this host")
    v.off = false
    s.clear()
    v.draw(s, "mac", true, -1)
    check screenHas(s, "loading")
    s.clear()
    v.draw(s, "gpu-box", true, 1)
    check screenHas(s, "no agent-coord jobs running")
    # no state.json: agent-coord is not installed (an answer without the key: found)
    v.onJobs("{\"live\":[],\"done\":[],\"agent_coord\":false}")
    s.clear()
    v.draw(s, "gpu-box", true, 1)
    check screenHas(s, "agent-coord not found on this host")
    check not screenHas(s, "no agent-coord jobs running")
    v.onJobs("{\"live\":[],\"done\":[]}")
    s.clear()
    v.draw(s, "gpu-box", true, 1)
    check screenHas(s, "no agent-coord jobs running")

  test "hostile jobs answers":
    let s = newScreen()
    s.resize(120, 30)
    let v = newView()
    for p in ["", "[", "{\"live\":5}", "{\"live\":[1,2,{\"spark\":[-1e300,1e300,-5,\"x\",null]}]}",
              "{\"live\":[{\"wall\":-1e308,\"res_cores\":-3,\"now\":{\"cpu\":1e999,\"w\":-1}," &
              "\"spark\":[-7,-8,-9,1e39]}],\"done\":[{\"end\":1e300,\"wall\":1e300},{\"end\":-1e300}]}",
              repeat("[", 100000), "{\"done\":[" & repeat("{\"end\":5},", 200) & "{}]}"]:
      v.onJobs(p)
      s.clear()
      v.draw(s, "h", true, 1)
    check true

# ---------------------------------------------------------------- hostile frames

proc dirFrame(names: openArray[string]): string =
  result.addU32(1)
  result.addU16(uint16(names.len))
  for n in names:
    result.addStr16(n)
    result.addU32(1)

proc liveFrame(t: int64, vals: openArray[int32]): string =
  result.addI64(t)
  result.addU16(uint16(vals.len))
  for v in vals: result.addI32(v)

const hostileInfo = "host=\xff\xfeé" & repeat("x", 300) & "\nos=linux\ninterval=1e300\nboot=-1e300\ncores=-5\n" &
  "cores.e=1e300\ngpu.=x\ngpu.g0=\xe2\x82\ngpu.a1=AMD\ngpu.m2=M\ngpu.g3=a\ngpu.g4=b\ng0.thr=-1\ncpu=\xe2" &
  repeat("é", 100) & "\nif.rx=ether\nif.=ether\nfs.root.dev=,,,nvme0n1,,\nprice_per_kwh=nan\naddr.=1.2.3.4\n"

const hostileNames = ["n.rx", "n.tx", "n.rxtot", "d.u", "d..u", "fs.size", "fs..size", "fs.x.size", "c.0", "c.1",
  "cpu", "g0.u", "g0.thr", "g0.sm", "g0.pl", "g0.pw", "a1.u", "a1.gtt", "a1.gttt", "mem.total", "mem.used",
  "mem.app", "mem.free", "mem.cache", "t.c.0", "t.cpu", "p.sys", "p.cpu", "batt", "ac", "load1", "load5",
  "swap.total", "swap.used", "psi.mem", "d.sda.u", "n.eno1.rx", "n.eno1.tx", "n..rx", "cpu.mhz", "p.wall"]

proc drawAll(app: App) =
  for sty in [asBtop, asClassic]:
    for jobs in [false, true]:
      app.style = sty
      app.showJobs = jobs
      for sz in [(200, 55), (120, 40), (80, 24), (39, 20), (30, 10), (120, 5), (20, 3), (1, 1), (0, 0)]:
        app.scr.resize(sz[0], sz[1])
        app.layout.valid = false
        tui.draw(app)
  app.showJobs = false

suite "hostile frames":
  test "malicious I/D/L/R/J payloads never raise Defects":
    let app = fakeApp(false)
    app.info.set(hostileInfo)
    app.onDirectory(dirFrame(hostileNames))
    check app.dir.names.len == hostileNames.len
    for v in [low(int32) + 1, high(int32), -1, 0, -2_000_000_000]:
      var vals: seq[int32]
      for i in 0 ..< hostileNames.len: vals.add int32(v)
      app.onLive(liveFrame(high(int64), vals))
      app.onLive(liveFrame(low(int64), vals))
      drawAll(app)
    # truncated directory: keeps what arrived
    var d = dirFrame(["a.b", "c.0", "cpu"])
    d.setLen(d.len - 3)
    app.onDirectory(d)
    check app.dir.names.len == 2
    drawAll(app)
    app.onDirectory("")
    app.onDirectory("\x01\x00\x00\x00\xff\xff")
    app.onLive("")
    app.onLive(liveFrame(0, [1'i32, 2, 3])[0 .. 12])
    # result frames: start near i64 max, huge step, zero scale, garbage
    for start in [high(int64) - 5, low(int64), 0'i64]:
      var res = newResult(["cpu", "mem.used", "mem.total", "c.0", "t.cpu", "g0.u"], start, start, 1, "raw")
      var b = ""
      encodeResult(b, res)
      app.onResult(b[5 .. ^1])
      var r = ""
      r.addI64(start)
      r.addU32(high(uint32))
      r.addU32(3)
      r.addStr16("15m")
      r.addU16(2)
      for nm in ["cpu", "c.0"]:
        r.addStr16(nm)
        r.addU32(0)
        for k in 0 ..< 3:
          r.addI32(1); r.addI32(low(int32)); r.addI32(high(int32)); r.addI32(-5)
      app.onResult(r)
      for m in [mH1, mD1, mW1, mMo1]:
        app.mode = m
        drawAll(app)
    app.onResult("\x00\x01")
    app.mode = mLive
    for j in ["{\"live\":[{\"spark\":[-1,-2]}],\"done\":[{\"end\":-1e300}]}", "x", "{}"]:
      app.jobs.onJobs(j)
      app.showJobs = true
      drawAll(app)
    check true

  when not isWindows:
    test "fake daemon serving hostile frames over a unix socket":
      let dir = getTempDir() / "vitals-nim-tui-test-" & $getpid()
      discard mkdirp(dir)
      let sock = dir / "sock"
      let lfd = socket(AF_UNIX, SOCK_STREAM, 0)
      var sa: UnixSockAddr
      check unixAddr(sock, sa)
      check bindSocket(lfd, cast[ptr SockAddr](addr sa), SockLen(sizeof(sa))) == 0
      check listen(lfd, 4) == 0
      let pid = fork()
      if pid == 0:
        # child: answer each connection with hostile frames, then hang up
        for round in 0 ..< 6:
          let c = accept(lfd, nil, nil)
          if c.int < 0: break
          var fr = ""
          var at = frameBegin(fr, respInfo)
          fr.add hostileInfo
          frameEnd(fr, at)
          at = frameBegin(fr, respDirectory)
          fr.add dirFrame(hostileNames)
          frameEnd(fr, at)
          at = frameBegin(fr, respLive)
          var vals: seq[int32]
          for i in 0 ..< hostileNames.len: vals.add int32(round * 1000 - 7)
          fr.add liveFrame(high(int64), vals)
          frameEnd(fr, at)
          var res = newResult(["cpu", "c.0", "n.rx", "d.u"], high(int64) - 10, high(int64) - 10, 1, "raw")
          encodeResult(fr, res)
          at = frameBegin(fr, respJobs)
          fr.add "{\"live\":[{\"spark\":[-9,-9]}]}"
          frameEnd(fr, at)
          if round mod 2 == 1:
            fr.addU32(0xffffffff'u32)  # absurd frame length
          discard writeAllFd(cint(c), fr)
          sleepMs(300)
          discard posix.close(cint(c))
        quit(0)
      var cfg = defaultConfig()
      cfg.socket = sock
      cfg.dataDir = dir
      for zoom in [0, 2, 4]:
        for jobs in [false, true]:
          let app = newTuiApp(cfg)
          app.hosts.add Host(name: "local", address: sock)
          app.mode = ViewMode(zoom)
          app.showJobs = jobs
          let saved = dup(1)
          let nul = devNull()
          discard dup2(nul, 1)
          discard app.dump("80x24", false, TuiOpts())
          discard dup2(saved, 1)
          discard posix.close(nul)
          discard posix.close(saved)
          app.closeConn()
      var st: cint
      discard kill(pid, SIGTERM)
      discard waitpid(pid, st, 0)
      discard posix.close(lfd)
      rmTree(dir)
      check true

# ---------------------------------------------------------------- Zig main 8b786d5 additions

suite "utf-8 labels (Zig main)":
  test "ucut cuts labels on codepoint boundaries":
    check ucut("abc", 2) == "ab"
    check ucut("€€€", 2) == "€€"
    check ucut("€", 9) == "€"
    check ucut("a\xe2\x82", 3) == "a"

  test "text from other hosts: invalid UTF-8 shows U+FFFD, never panics":
    let s = newScreen()
    s.resize(8, 1)
    s.clear()
    check s.text(0, 0, "a\xe2\x82", stPlain, 8) == 3
    check s.text(3, 0, "\x80\xc3\xa9", stPlain, 8) == 2
    check s.back[0].ch == uint32('a')
    for i in 1 .. 3: check s.back[i].ch == 0xFFFD
    check s.back[4].ch == 0xE9
    s.clear()
    # overlong, surrogate, past U+10FFFF: one U+FFFD per byte like utf8Decode
    check s.text(0, 0, "\xc0\xaf", stPlain, 8) == 2
    check s.text(2, 0, "\xed\xa0\x80", stPlain, 8) == 3
    check s.back[2].ch == 0xFFFD

  test "jobs title follows the host name by columns, not bytes":
    let s = newScreen()
    s.resize(100, 6)
    let v = newView()
    v.have = true
    s.clear()
    v.draw(s, "höst", true, 1)
    check s.back[4].ch == uint32(' ')
    check s.back[5].ch == 0xB7

  test "hostile job values (negative spark, huge wall and end) draw without panicking":
    let s = newScreen()
    s.resize(140, 20)
    let v = newView()
    v.onJobs("{\"live\":[{\"label\":\"a\",\"wall\":1e300,\"res_cores\":2,\"spark\":[-1,-1e30,1e30,3],\"now\":{\"cpu\":1}}]," &
             " \"done\":[{\"label\":\"b\",\"end\":1e300,\"wall\":-1e300},{\"label\":\"c\",\"end\":-1e300,\"wall\":1e999}]}")
    check v.live.len == 1
    s.clear()
    v.draw(s, "h", true, 1)

proc frameBytes(ty: char, p: openArray[char]): string =
  result.addU32(uint32(p.len + 1))
  result.add ty
  for c in p: result.add c

proc feed(app: App, frames: openArray[(char, string)]) =
  ## Deliver frames through the client's own path (Conn buffer -> drainFrames).
  if not app.hasConn:
    app.conn = initConn(-1)
    app.hasConn = true
  for f in frames: app.conn.inp.add frameBytes(f[0], f[1])
  app.drainFrames()
  if app.hasConn:
    app.conn.inp.setLen(0)
    app.conn.start = 0

proc feedHost(f: Fleet, h: FHost, frames: openArray[(char, string)]) =
  if not h.hasConn:
    h.conn = initConn(-1)
    h.hasConn = true
  for fr in frames: h.conn.inp.add frameBytes(fr[0], fr[1])
  f.drain(h)
  if h.hasConn:
    h.conn.inp.setLen(0)
    h.conn.start = 0

const zHostileNames = ["cpu", "mem.used", "mem.total", "n.rx", "n.tx", "n.rxtot", "n.txtot", "d.u", "d.r", "d.w",
  "fs.size", "fs.used", "fs..size", "g0.thr", "g0.u", "g0.pw", "g0.t", "c.", "c.0", "c.99999999999",
  "", "n.", "d.", "p.sys", "p.cpu", "load1", "swap.total", "swap.used", "t.cpu", "\xc3",
  "cpu.mhz", "n.e\xc3\xa9.rx", "d.\xe2\x82.u", "fs.\xc3.size", "a0.u", "m0.u", "mem.avail"]

const zHostileInfo = "host=h" & repeat("é", 22) & "\n" &
  "os=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\ngpu.=x\ngpu.g0=" & repeat("€", 24) & "\n" &
  "cpu=" & repeat("€", 23) & "\n" &
  "if.=ether\nif.e\xc3\xa9=ether\nfs.size.dev=d\nfs..dev=,,\nnote.rapl=x\n"

const zHostileJobs = """{"live":[{"label":"a","lease":"L","wall":1e300,"res_cores":-5,"spark":[-1,-1e30,1e30,0,5,-0.5],"now":{"cpu":-1e300,"mem":1e300,"vram":-1,"sm":1e300,"w":-1e300}},
 {"label":"b","wall":-1e300,"res_cores":1e-300,"spark":[1e300,-1e300]}],
 "done":[{"label":"c","end":1e300,"wall":1e300},{"label":"d","end":-1e300},{"end":9.3e18},{"end":-9.3e18},{"end":1e999}]}"""

proc resultPayload(names: openArray[string], start: int64, nb, step: uint32, v: int64): string =
  var res = newResult(names, 0, int64(nb) * int64(step), step, "raw")
  res.start = start
  for s in res.series.mitems:
    for a in s.aggs.mitems: a.addRaw(v)
  var fb = ""
  encodeResult(fb, res)
  fb[5 .. ^1]

proc zDrawAll(app: App, sizes: openArray[(int, int)]) =
  for sz in sizes:
    app.scr.resize(sz[0], sz[1])
    for sty in [asBtop, asClassic]:
      for jobs in [false, true]:
        for m in [mLive, mH1, mMo1]:
          app.style = sty
          app.showJobs = jobs
          app.mode = m
          app.scr.clear()
          tui.draw(app)
  app.mode = mLive

suite "tui_hostile_test (Zig main)":
  test "TUI survives hostile daemon frames (handpicked extremes)":
    let app = fakeApp(false)
    let bd = dirFrame(zHostileNames)
    var vals: seq[int32]
    for i in 0 ..< zHostileNames.len:
      vals.add(case i mod 4
               of 0: high(int32)
               of 1: low(int32) + 1
               of 2: -1'i32
               else: 0'i32)
    app.feed([('I', zHostileInfo), ('D', bd), ('L', liveFrame(high(int64), vals)), ('J', zHostileJobs)])
    let sizes = [(200, 55), (120, 40), (80, 24), (40, 12)]
    zDrawAll(app, sizes)
    app.feed([('L', liveFrame(low(int64), vals))])
    for st in [high(int64) - 100, low(int64), -(1'i64 shl 61), 1'i64 shl 61, 0'i64]:
      for step in [1'u32, high(uint32)]:
        app.feed([('R', resultPayload(zHostileNames, st, 8, step, high(int32)))])
        zDrawAll(app, sizes[1 .. 2])
    for cut in 1 ..< bd.len:
      app.feed([('D', bd[0 ..< cut])])
      for n in app.dir.names: discard n.len
    zDrawAll(app, sizes[2 .. 2])
    app.closeConn()

  test "TUI survives truncated and mutated frames (fuzz)":
    let app = fakeApp(false)
    let bd = dirFrame(app.dir.names)
    let bd2 = dirFrame(zHostileNames)
    var lvals: seq[int32]
    for v in app.dir.vals: lvals.add int32(clamp(v, int64(low(int32)), int64(high(int32))))
    let bl = liveFrame(1_800_000_000, lvals)
    let br = resultPayload(app.dir.names[0 ..< 12], 1_800_000_000, 16, 60, 50)
    let info = "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen\ncores=12\ncores.e=2\nboot=1700000000\ninterval=1\ngpu.g0=RTX\nif.eno1=ether\n"
    let jobs = """{"live":[{"label":"a","lease":"L","wall":100,"res_cores":4,"spark":[1,2,3],"now":{"cpu":2,"mem":100,"w":50}}],"done":[{"label":"c","end":1800000000,"wall":60}]}"""
    let base = [('D', bd), ('D', bd2), ('L', bl), ('R', br), ('I', info), ('I', zHostileInfo), ('J', jobs), ('J', zHostileJobs)]
    var rng = 0x5eed'u64
    proc rnd(n: int): int =
      rng = rng * 6364136223846793005'u64 + 1442695040888963407'u64
      int((rng shr 33) mod uint64(max(n, 1)))
    let sizes = [(160, 50), (100, 30), (60, 20), (30, 10)]
    let exts = [0'u64, high(uint64), 1'u64 shl 63, (1'u64 shl 63) - 1, 0x80000000'u64, 0x7fffffff'u64, 0xffff'u64]
    for it in 0 ..< 2500:
      let f = base[rnd(base.len)]
      var p = f[1]
      case rnd(4)
      of 0: p.setLen(rnd(p.len + 1))
      of 1:
        for _ in 0 .. rnd(8):
          if p.len == 0: break
          let k = rnd(p.len)
          p[k] = char(uint8(p[k]) xor uint8(1 shl rnd(8)))
      of 2:
        if p.len >= 8:
          let at = rnd(p.len - 7)
          let e = exts[rnd(exts.len)]
          for j in 0 .. 7: p[at + j] = char((e shr (8 * j)) and 0xff)
      else:
        for _ in 0 .. rnd(4):
          if p.len == 0: break
          p[rnd(p.len)] = char(rnd(256))
      app.feed([(f[0], p)])
      if it mod 5 == 0:
        let sz = sizes[rnd(sizes.len)]
        app.scr.resize(sz[0], sz[1])
        app.style = if rnd(2) == 0: asBtop else: asClassic
        app.showJobs = rnd(4) == 0
        app.mode = [mLive, mH1, mD1][rnd(3)]
        app.scr.clear()
        tui.draw(app)
    app.mode = mLive
    app.closeConn()

suite "fleet hostile (Zig main)":
  test "a host found to be a duplicate mid-drain stops reading its closed connection":
    let f = newFleet([Host(name: "local", address: "/x"), Host(name: "mac", address: "/y")])
    f.hosts[0].info.set("host=mac\n")
    var live = ""
    live.addI64(1)
    live.addU16(0)
    feedHost(f, f.hosts[1], [('I', "host=mac\n"), ('L', live), ('L', live)])
    check f.hosts[1].dup and not f.hosts[1].hasConn and not f.hosts[1].have

  test "fleet survives hostile and truncated frames":
    let f = newFleet([Host(name: "local", address: "/x"), Host(name: repeat("hé", 10), address: "/y")])
    let h = f.hosts[0]
    let names = ["cpu", "n.rx", "n.tx", "d.u", "g0.u", "g0.pw", "t.cpu", "mem.total", "mem.used", "load1"]
    let d = dirFrame(names)
    var vals: seq[int32]
    for i in 0 ..< names.len: vals.add(if i mod 2 == 0: high(int32) else: low(int32) + 1)
    let l = liveFrame(high(int64), vals)
    let info = "host=" & repeat("€", 9) & "\nint=1\ninterval=1e300\ngpu.=x\ngpu.g0=G\nif.=ether\ncpu=" & repeat("€", 13) & "\n"
    feedHost(f, h, [('I', info), ('D', d), ('L', l)])
    let s = newScreen()
    for sz in [(120, 40), (50, 20), (23, 9)]:
      s.resize(sz[0], sz[1])
      s.clear()
      fleet.draw(f, s, "")
    for cut in 1 ..< d.len:
      feedHost(f, h, [('D', d[0 ..< cut]), ('L', l)])
      for n in h.dir.names: discard n.len
      s.clear()
      fleet.draw(f, s, "")
    f.close()

# ---------------------------------------------------------------- input, mouse, scrolling (Zig main)

proc pk(b: string): (TermKey, int) =
  var n: int
  let k = parseKey(b, n)
  (k, n)

proc screenRow(sc: Screen, y: int): string =
  for x in 0 ..< sc.w: discard utf8Put(result, sc.back[y * sc.w + x].ch)

proc hitOf(app: App, a: Act, h: var Hit): bool =
  for x in app.hits.items:
    if x.act == a:
      h = x
      return true
  false

proc click(app: App, x, y: int): bool =
  result = app.onKeys("\e[<0;" & $(x + 1) & ";" & $(y + 1) & "M")
  result = app.onKeys("\e[<0;" & $(x + 1) & ";" & $(y + 1) & "m") or result
  tui.draw(app)

suite "input (Zig main)":
  test "escape sequences are parsed whole":
    check pk("\eOQ")[0].kind == kSs3 and pk("\eOQ")[0].final == 'Q'
    check pk("\eOQq")[1] == 3
    let sr = pk("\e[1;2Cx")
    check sr[1] == 6
    check sr[0].params == "1;2"
    check sr[0].final == 'C'
    check pk("\e[15~")[1] == 5
    check pk("\e[1;")[0].kind == kIncomplete
    check pk("\eO")[0].kind == kIncomplete
    check pk("\eq")[1] == 2
    check pk("\e\e[C")[1] == 1
    check pk("q")[0].kind == kByte and pk("q")[0].b == 'q'

  test "F1, F2 and modified arrows are not read as their bytes":
    let app = fakeApp(false)
    app.hosts.add Host(name: "two", address: "/nonexistent-2")
    app.hosts.add Host(name: "five", address: "/nonexistent-5")
    let priv0 = privacy
    defer:
      privacy = priv0
      quitFlag = false
    for sq in ["\eOP", "\eOQ", "\eOS", "\e[1;2C", "\e[1;5C", "\e[15~", "\e[2~", "\e[1;2D"]:
      discard app.onKeys(sq)
      check privacy == priv0
      check not quitFlag
      check app.hostI == 0
      check app.mode == mLive
      check not app.netSync
    # a sequence split across two reads is still one key
    discard app.onKeys("\e[1;")
    discard app.onKeys("2Q")
    check not quitFlag
    check privacy == priv0
    # plain arrows still work (left scrolls back), also in application mode
    discard app.onKeys("\e[D")
    check app.mode == mH1
    app.mode = mLive
    discard app.onKeys("\eOD")
    check app.mode == mH1
    discard app.onKeys("q")
    check quitFlag

  when not isWindows:
    test "after a reconnect the status says so until data arrives":
      let app = fakeApp(false)
      let path = "/tmp/vitals-nim-test-stall-" & $getpid() & ".sock"
      discard unlink(path.cstring)
      defer: discard unlink(path.cstring)
      let lfd = posix.socket(AF_UNIX, SOCK_STREAM, 0)
      defer: discard posix.close(cint(lfd))
      var sa: UnixSockAddr
      check unixAddr(path, sa)
      check bindSocket(lfd, cast[ptr SockAddr](addr sa), SockLen(sizeof(sa))) == 0
      check listen(lfd, 4) == 0
      app.hosts[0].address = path
      app.loaded = 0
      app.haveData = true
      app.connLost("went silent")
      app.connectHost()
      check app.hasConn
      check "waiting for data" in app.statusMsg
      # the first live frame clears it
      app.onLive(liveFrame(1_800_000_000, []))
      check app.statusMsg.len == 0
      # a host switch (not a retry) starts with an empty status line
      app.setStatus("x")
      app.loaded = 1
      app.connectHost()
      check app.statusMsg.len == 0
      app.closeConn()

  test "scrolling back stops at the longest retention":
    let app = fakeApp(false)
    app.mode = mMo1
    for _ in 0 ..< 1000: app.scroll(1)
    check app.offset == app.cfg.tiers.m15.retention
    app.scroll(-1)
    check app.offset < app.cfg.tiers.m15.retention
    for _ in 0 ..< 1000: app.scroll(-1)
    check app.offset == 0

  test "mouse reports: SGR and legacy, releases, big coordinates, split reads":
    let p = pk("\e[<0;12;5Mq")
    check p[1] == 10
    check p[0].mouse == Mouse(ev: mePress, button: 0, x: 11, y: 4)
    check pk("\e[<0;12;5m")[0].mouse == Mouse(ev: meRelease, button: 0, x: 11, y: 4)
    check pk("\e[<64;1;1M")[0].mouse.ev == meWheelUp
    check pk("\e[<65;1;1M")[0].mouse.ev == meWheelDown
    check pk("\e[<69;1;1M")[0].mouse.ev == meWheelDown
    check pk("\e[<32;3;8M")[0].mouse == Mouse(ev: meDrag, button: 0, x: 2, y: 7)
    check pk("\e[<2;3;8m")[0].mouse.ev == meRelease
    check pk("\e[<0;300;250M")[0].mouse == Mouse(ev: mePress, button: 0, x: 299, y: 249)
    for b in ["\e[<0;1M", "\e[<0;1;2;3M", "\e[<;1;1M", "\e[<99999999999;1;1M"]:
      let r = pk(b)
      check r[0].kind == kIgnored
      check r[1] == b.len
    check pk("\e[<0;12")[0].kind == kIncomplete
    let x = pk("\e[M" & char(32) & char(32 + 10) & char(32 + 5) & "z")
    check x[1] == 6
    check x[0].mouse == Mouse(ev: mePress, button: 0, x: 9, y: 4)
    check pk("\e[M" & char(35) & char(33) & char(33))[0].mouse.ev == meRelease
    check pk("\e[M" & char(97) & char(33) & char(33))[0].mouse.ev == meWheelDown
    check pk("\e[M" & char(32))[0].kind == kIncomplete
    check pk("\e[M")[0].kind == kIncomplete

  test "mouse reports never act as keys, split or in bursts":
    let app = fakeApp(false)
    app.hosts.add Host(name: "two", address: "/nonexistent-2")
    let priv0 = privacy
    defer:
      privacy = priv0
      quitFlag = false
    app.scr.resize(120, 40)
    tui.draw(app)
    let rep = "\e[<65;21;13M"
    for cut in 1 ..< rep.len:
      discard app.onKeys(rep[0 ..< cut])
      discard app.onKeys(rep[cut .. ^1])
      check app.keyPend.len == 0
    let leg = "\e[Mq2p"
    for cut in 1 ..< leg.len:
      discard app.onKeys(leg[0 ..< cut])
      discard app.onKeys(leg[cut .. ^1])
    # a burst cut by a full read right after an ESC
    var burst = ""
    while burst.len + rep.len <= readMax: burst.add rep
    while burst.len < readMax: burst.add 'x'
    burst[^1] = '\e'
    discard app.onKeys(burst)
    check app.keyPend.len == 1
    discard app.onKeys(rep[1 .. ^1])
    check app.keyPend.len == 0
    check not quitFlag
    check privacy == priv0
    check app.hostI == 0
    # a typed ESC is dropped when the next key comes later: that key works
    discard app.onKeys("\e")
    check app.keyPend.len == 1
    app.keyPendNs = app.keyPendNs - min(app.keyPendNs, 2 * escJoinNs)
    discard app.onKeys("p")
    check privacy == (priv0 + 1) mod 3

  test "hint line: clickable hints, pinned scroll counts":
    let s = newScreen()
    s.resize(30, 1)
    s.clear()
    var hs = initHits()
    let segs = [hint("q quits"), hint("b classic", keyAct('b')), hint("p privacy", keyAct('p')),
                hint("▼ 5 more", navAct(navPageDown))]
    hintLine(s, 0, 30, segs, 3, addr hs)
    let line = screenRow(s, 0)
    check line.endsWith("▼ 5 more")
    check line.startsWith("q quits · b classic   ▼")
    check not hs.has(keyAct('p'))
    var a: Act
    check hs.at(10, 0, a) and a == keyAct('b')
    check hs.at(29, 0, a) and a == navAct(navPageDown)
    check not hs.at(0, 0, a)

  test "clicks: sort tags, footer keys, nothing else; drags do not click":
    let app = fakeApp(true)
    fakePanels(app)
    let priv0 = privacy
    defer:
      privacy = priv0
      quitFlag = false
    app.scr.resize(200, 55)
    tui.draw(app)
    var m, ph, bh, bh2: Hit
    check hitOf(app, keyAct('m'), m)
    check m.y < app.scr.h - 1
    check click(app, m.x + 1, m.y)
    check app.pv.key == keyMem
    check hitOf(app, keyAct('p'), ph)
    check ph.y == app.scr.h - 1
    check click(app, ph.x, ph.y)
    check privacy == (priv0 + 1) mod 3
    check hitOf(app, keyAct('b'), bh)
    discard app.onKeys("\e[<0;1;1M")
    discard app.onKeys("\e[<0;" & $(bh.x + 1) & ";" & $(bh.y + 1) & "M\e[<32;" & $(bh.x + 1) & ";" & $bh.y &
                       "M\e[<0;" & $(bh.x + 1) & ";" & $(bh.y + 1) & "m")
    check app.style == asBtop
    discard app.onKeys("\e[<0;" & $(bh.x + 1) & ";" & $(bh.y + 1) & "M\e[<0;" & $(ph.x + 1) & ";" & $(ph.y + 1) & "m")
    check app.style == asBtop
    check click(app, bh.x, bh.y)
    check app.style == asClassic
    check not click(app, 0, app.scr.h - 1)
    check not quitFlag
    check not click(app, app.scr.w div 2, app.scr.h div 2)
    check hitOf(app, keyAct('b'), bh2)
    discard app.onKeys("\e[<2;" & $(bh2.x + 1) & ";" & $(bh2.y + 1) & "M\e[<2;" & $(bh2.x + 1) & ";" & $(bh2.y + 1) & "m")
    check app.style == asClassic

  test "fleet: a click on a card opens that host, wheel and keys scroll by rows":
    let app = fakeApp(false)
    for i in 1 ..< 30: app.hosts.add Host(name: "h" & $i, address: "/nonexistent-h")
    let f = newFleet(app.hosts)
    app.fleet = f
    app.showFleet = true
    app.scr.resize(80, 24)
    tui.draw(app)
    check f.grid.scrolls()
    check f.scroll == 0
    discard app.onKeys("\e[<65;10;10M")
    check f.scroll == 1
    discard app.onKeys("\e[B")
    check f.scroll == 2
    discard app.onKeys("\e[6~")
    check f.scroll == 2 + f.grid.vis - 1
    discard app.onKeys("\e[F")
    check f.scroll == f.grid.maxFirst()
    check not app.onKeys("\e[<65;10;10M")
    discard app.onKeys("\e[H")
    check f.scroll == 0
    let rh = f.grid.rowH(0)
    discard app.onKeys("\e[<0;5;" & $(rh + 2) & "M\e[<32;5;2M\e[<0;5;2m")
    check f.scroll == 1
    check app.showFleet
    tui.draw(app)
    var more, card: Hit
    check hitOf(app, navAct(navPageDown), more)
    check click(app, more.x, more.y)
    check f.scroll == 1 + f.grid.vis - 1
    discard app.onKeys("\e[F")
    tui.draw(app)
    let last = app.hosts.len - 1
    check hitOf(app, hostAct(last), card)
    check click(app, card.x + 2, card.y + 1)
    check not app.showFleet
    check app.hostI == last
    app.closeConn()
    f.close()

  test "host view: a narrow window too short for every box scrolls the page":
    let app = fakeApp(true)
    fakePanels(app)
    for sz in [(40, 80), (50, 100), (200, 55), (120, 40), (100, 30)]:
      app.scr.resize(sz[0], sz[1])
      tui.draw(app)
      check app.vmax == 0
      check not app.onKeys("\e[H")
      check not app.onKeys("\e[1;2B")
    app.scr.resize(60, 40)
    app.vscroll = 0
    tui.draw(app)
    check app.vmax > 0
    check app.vpage == 39
    let foot = screenRow(app.scr, 39)
    check "▼" in foot and "▲" notin foot
    check app.onKeys("\e[<65;5;3M")
    check app.vscroll == 3
    check app.onKeys("\e[<64;5;3M")
    check app.vscroll == 0
    check not app.onKeys("\e[<64;5;3M")
    discard app.onKeys("\e[F")
    check app.vscroll == app.vmax
    tui.draw(app)
    let foot2 = screenRow(app.scr, 39)
    check "▲" in foot2 and "▼" notin foot2
    discard app.onKeys("\e[H")
    check app.vscroll == 0
    discard app.onKeys("\e[1;2B")
    check app.vscroll == 1
    discard app.onKeys("\e[6;2~")
    check app.vscroll == min(1 + 38, app.vmax)
    discard app.onKeys("\e[H")
    tui.draw(app)
    check not app.procsOnScreen
    discard app.onKeys("\e[B")
    check app.vscroll == 1
    check app.pv.scroll == 0
    discard app.onKeys("\e[F")
    tui.draw(app)
    check app.procsOnScreen
    var pr, mm: Hit
    check hitOf(app, procsAct(), pr)
    check app.onKeys("\e[<65;" & $(pr.x + 3) & ";" & $(pr.y + 2) & "M")
    check app.pv.scroll == 3
    check app.vscroll == app.vmax
    discard app.onKeys("\e[B")
    check app.pv.scroll == 4
    discard app.onKeys("\e[A\e[A\e[A\e[A")
    check app.pv.scroll == 0
    check app.vscroll == app.vmax
    discard app.onKeys("\e[A")
    check app.vscroll == app.vmax - 1
    discard app.onKeys("\e[H")
    tui.draw(app)
    check not hitOf(app, keyAct('m'), mm)
    # --no-mouse never turns mouse reporting on
    var tm = Term(fdIn: -1, fdOut: -1, mouse: false)
    tm.enterTty(true)
    check not tm.mouseActive

  when not isWindows:
    test "terminal modes: mouse on only on a terminal, always off on leave":
      var fds: array[2, cint]
      check pipe(fds) == 0
      defer:
        discard posix.close(fds[0])
        discard posix.close(fds[1])
      var buf = newString(256)
      proc rd(fd: cint, buf: var string): string =
        let n = posix.read(fd, addr buf[0], buf.len)
        buf[0 ..< max(0, n)]
      var tm = Term(fdIn: -1, fdOut: fds[1], mouse: true)
      tm.enterTty(true)
      check rd(fds[0], buf) == screenOn & mouseOn
      tm.leave()
      let off = rd(fds[0], buf)
      check off == mouseOff & screenOff
      check "\e[?1000l" in off and "\e[?1002l" in off and "\e[?1006l" in off
      # a second leave (signal path, then the normal exit) writes nothing
      tm.leave()
      discard fcntl(fds[0], F_SETFL, fcntl(fds[0], F_GETFL) or O_NONBLOCK)
      check posix.read(fds[0], addr buf[0], buf.len) < 0
      # not a terminal: no mouse reporting
      tm.enterTty(false)
      check rd(fds[0], buf) == screenOn
      check not tm.mouseActive
      tm.leave()
      check rd(fds[0], buf) == screenOff

suite "panels (Zig main)":
  test "command line tail drops the program path":
    check argsTail("bun", "/opt/bin/bun --x 1") == "--x 1"
    check argsTail("corespotlightd", "/System/Library/corespotlightd") == ""
    check argsTail("2.1.337", "claude --flag") == "claude --flag"
    check argsTail("MainThread", "/usr/bin/node a.js") == "node a.js"
    check argsTail("identityservice", "/System/x/identityservicesd -l") == "-l"
    check argsTail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu") == "--type=gpu"

  test "sort keys: only offered keys respond":
    var info: Info
    info.set("host=x\nprocs=cpu,mem,disk,energy\n")
    var st = initPanelState()
    check st.onKey('m', info)
    check st.key == keyMem
    check not st.onKey('n', info)
    check st.key == keyMem
    check not st.onKey('x', info)
    info.set("host=x\n")
    check not st.onKey('c', info)
    check not supportsProcs(info) and not supportsSensors(info)

suite "fleet scrolling (Zig main)":
  test "fleet: a reconnected host is not live before its first live frame":
    let f = newFleet([Host(name: "gpu-box", address: "127.0.0.1:1")])
    fakeHost(f, 0, 'g')
    let h = f.hosts[0]
    var warn: bool
    check stateLabel(h, warn) == "live"
    when isWindows:
      let (s0, s1) = tcpPair()
      check s0 >= 0 and s1 >= 0
      defer: closeSock(SockFd(s1))
      lost(h)
      established(h, SockFd(s0))
    else:
      var sp: array[2, cint]
      check socketpair(AF_UNIX, SOCK_STREAM, 0, sp) == 0
      defer: discard posix.close(sp[1])
      lost(h)
      established(h, sp[0])
    check stateLabel(h, warn) != "live"
    check warn
    onLive(h, liveFrame(1, []))
    check stateLabel(h, warn) == "live"
    h.closeConn()

  when not isWindows:
    test "fleet tries every address of a host, not only the first":
      let lfd = posix.socket(AF_INET, SOCK_STREAM, 0)
      defer: discard posix.close(cint(lfd))
      var sa: Sockaddr_in
      sa.sin_family = TSa_Family(AF_INET)
      sa.sin_addr.s_addr = htonl(0x7f000001'u32)
      check bindSocket(lfd, cast[ptr SockAddr](addr sa), SockLen(sizeof(sa))) == 0
      check listen(lfd, 4) == 0
      var sl = SockLen(sizeof(sa))
      discard getsockname(lfd, cast[ptr SockAddr](addr sa), addr sl)
      var sa6: Sockaddr_in6
      sa6.sin6_family = TSa_Family(AF_INET6)
      sa6.sin6_port = sa.sin_port
      sa6.sin6_addr.s6_addr[15] = char(1)
      let f = newFleet([Host(name: "x", address: "localhost:1")])
      f.isOpen = true
      let h = f.hosts[0]
      h.nAddrs = 2
      copyMem(addr h.addrs[0], addr sa6, sizeof(sa6))
      h.lens[0] = SockLen(sizeof(sa6))
      h.fams[0] = AF_INET6.cint
      copyMem(addr h.addrs[1], addr sa, sizeof(sa))
      h.lens[1] = SockLen(sizeof(sa))
      h.fams[1] = AF_INET.cint
      h.addrI = 0
      h.state = sConnecting
      connectNext(h)
      let until = monoNs() + 3_000_000_000'u64
      while not h.hasConn and h.state != sDown and monoNs() < until:
        var pfds: array[maxHosts, PollFd]
        let n = f.fds(pfds)
        if n == 0: break
        discard pollFds(addr pfds[0], n, 100)
        discard f.handle(pfds.toOpenArray(0, n - 1))
      check h.hasConn
      check h.state == sLive
      check h.addrI == 1
      f.close()

  test "fleet: lookups run off the UI thread and resolve numeric hosts":
    let f = newFleet([Host(name: "a", address: "127.0.0.1:1"), Host(name: "b", address: "127.0.0.1:2")])
    f.open()
    let until = monoNs() + 5_000_000_000'u64
    while (f.hosts[0].state != sDown or f.hosts[1].state != sDown) and monoNs() < until:
      var pfds: array[maxHosts, PollFd]
      let n = f.fds(pfds)
      discard pollFds((if n > 0: addr pfds[0] else: nil), n, 20)
      discard f.handle(pfds.toOpenArray(0, n - 1))
      discard f.tick()
    check f.hosts[0].state == sDown
    check f.hosts[0].res == nil
    f.hosts[1].reconnectAtNs = 1
    discard f.tick()
    f.close()
    check f.hosts[1].res == nil

  test "fleet scroll math: every host reachable, cards never squeezed":
    let sizes = [(40, 80), (80, 24), (120, 40), (200, 60), (50, 100), (60, 40), (100, 10), (30, 5)]
    for n in [1, 16, 40, 100]:
      for sz in sizes:
        let g0 = gridFor(sz[0], sz[1], n, 0)
        check g0.vis >= 1 and g0.vis <= g0.rows
        check g0.rows * g0.cols >= n and (g0.rows - 1) * g0.cols < n
        var sum = 0
        for r in 0 ..< g0.vis: sum += g0.rowH(r)
        check sum == g0.avail
        if g0.scrolls():
          if g0.avail >= cardMin: check g0.rowH(g0.vis - 1) >= cardMin
          check g0.footer
          check g0.above() == 0
          check g0.below(n) > 0
          let ge = gridFor(sz[0], sz[1], n, 1 shl 20)
          check ge.first == ge.rows - ge.vis
          check ge.below(n) == 0
          check ge.above() > 0
          for sc in 0 .. ge.first:
            let g = gridFor(sz[0], sz[1], n, sc)
            let shown = min(n, (g.first + g.vis) * g.cols) - g.first * g.cols
            check g.above() + shown + g.below(n) == n
        else:
          check g0.below(n) == 0
          if g0.avail >= cardMin * g0.rows: check g0.rowH(g0.vis - 1) >= cardMin
    check not gridFor(80, 24, 1, 0).scrolls()
    check not gridFor(200, 60, 16, 0).scrolls()
    let g = gridFor(80, 24, 100, 0)
    check g.cols == 1
    check g.vis == 4
    check gridFor(80, 24, 100, 99).first == 96
    check gridFor(200, 60, 100, 0).cols == 2

  test "fleet scrolls past 16 hosts: counts only when there is more, cards clickable":
    var hosts: seq[Host]
    for i in 0 ..< 100: hosts.add Host(name: "h" & $i, address: "/nonexistent")
    for n in [1, 16, 40, 100]:
      let f = newFleet(hosts[0 ..< n])
      check f.extra == 0
      for i in 0 ..< n: fakeHost(f, i, (if i mod 3 == 0: 'g' elif i mod 3 == 1: 'n' else: 'x'))
      let s = newScreen()
      for sz in [(40, 80), (80, 24), (120, 40), (200, 60)]:
        s.resize(sz[0], sz[1])
        f.scroll = 0
        var sc = 0
        while true:
          f.scroll = sc
          s.clear()
          s.clipped = 0
          var hs = initHits()
          fleet.draw(f, s, "", addr hs)
          check s.clipped == 0
          let g = f.grid
          let foot = screenRow(s, s.h - 1)
          check (g.above() > 0) == ("▲" in foot)
          check (g.below(n) > 0) == ("▼" in foot)
          check "not shown" notin foot
          var a: Act
          check hs.at(1, 1, a) and a == hostAct(g.first * g.cols)
          if g.below(n) > 0: check hs.has(navAct(navPageDown))
          if g.above() > 0: check hs.has(navAct(navPageUp))
          check ("f host view" in foot) == hs.has(keyAct('f'))
          if sc >= g.first and sc > 0 or not g.scrolls(): break
          inc sc
        if n == 100: check f.grid.scrolls()

  test "fleet footer counts hosts past the ones it can show":
    var hosts: seq[Host]
    for i in 0 ..< maxHosts + 4: hosts.add Host(name: "h", address: "/nonexistent")
    let f = newFleet(hosts)
    check f.extra == 4
    let s = newScreen()
    s.resize(200, 60)
    s.clear()
    fleet.draw(f, s, "")
    check "+4 not shown" in screenRow(s, s.h - 1)

# ---------------------------------------------------------------- zig-fixes2

proc asciiRow(sc: Screen, y: int): string =
  ## One screen row as ASCII ('?' for anything else), for column checks.
  for x in 0 ..< sc.w:
    let ch = sc.back[y * sc.w + x].ch
    result.add(if ch < 128: char(ch) else: '?')

suite "zig-fixes2":
  test "cutText keeps what fits and ends a cut text with an ellipsis":
    check cutText("abc 12", 10) == "abc 12"
    check cutText("0123456789", 10) == "0123456789"   # exactly full
    check cutText("0123456789a", 10) == "0123456…"
    # never inside a character: "é" (2 bytes) would straddle byte 7
    check cutText("abcdefééé", 10) == "abcdef…"
    check cutText("€€€€", 10) == "€€…"
    check cutText("abc", 2) == "a"

  test "a status message too long for its buffer is cut with an ellipsis, not dropped":
    # regression (Z6/RC2): a status over 128 bytes was emptied, so "cannot
    # connect to …" never showed for a long address
    let app = fakeApp(false)
    let address = "/private/var/folders/xy/" & repeat("d", 120) & "/T/vitals-parity/host-unknown/vitals.sock"
    app.setStatus("cannot connect to nope (" & address & "); retrying in 1s (r now)")
    check app.statusMsg.startsWith("cannot connect to nope (/private")
    check app.statusMsg.endsWith("retrying in 1s (r now)")
    app.setStatus("cannot connect to " & repeat("€", 300))
    let m2 = app.statusMsg
    check m2.len <= statusMax and m2.len > statusMax - 6
    check m2.endsWith("€…")

  test "leaving the btop view stops the process and sensor requests":
    # regression: wantProcs was reset only when the btop view drew, so after
    # `b` (classic) or `j` (jobs) the TUI kept asking every interval
    let app = fakeApp(false)
    fakePanels(app)
    app.scr.resize(200, 55)
    tui.draw(app)
    check app.pv.wantProcs and app.pv.wantSensors
    app.style = asClassic
    tui.draw(app)
    check not app.pv.wantProcs and not app.pv.wantSensors
    # the sort keys do nothing in the classic view
    let before = app.pv.key
    discard app.onKeys("m")
    check app.pv.key == before
    app.style = asBtop
    tui.draw(app)
    check app.pv.wantProcs
    app.showJobs = true
    tui.draw(app)
    check not app.pv.wantProcs and not app.pv.wantSensors
    app.showJobs = false
    # `o` hides the boxes
    app.panelsFlip = true
    tui.draw(app)
    check not app.pv.wantProcs and not app.pv.wantSensors
    app.panelsFlip = false
    tui.draw(app)
    check app.pv.wantProcs
    # too small to draw anything
    app.scr.resize(10, 1)
    tui.draw(app)
    check not app.pv.wantProcs and not app.pv.wantSensors

  test "process box below 35 columns: the header lines up with the rows":
    # regression: without the pid column the header drew its titles from
    # x = 0 and then wrote "Program" over them
    let app = fakeApp(false)
    fakePanels(app)
    for w in [22, 28, 30, 34, 36, 40, 60]:
      app.scr.resize(w, 12)
      app.scr.clear()
      procBox(app, btop.Rect(x: 0, y: 0, w: w, h: 12))
      let head = asciiRow(app.scr, 1)
      let row = asciiRow(app.scr, 2)
      # fakePanels' first row: cpu 99.5, name sshd-session
      check head.find("Cpu%") >= 0 and head.find("Cpu%") == row.find("99.5")
      check head.find("Program") >= 0 and head.find("Program") == row.find("sshd-session")

  test "fleet: the top process name is cut to 32 bytes on a character boundary":
    # regression (Zig RC1): 32 characters could be more than 32 bytes
    let f = newFleet([Host(name: "local", address: "/x")])
    let h = f.hosts[0]
    let cases = [(repeat("Ä", 20), repeat("Ä", 16)),     # 2-byte: 32 bytes exactly
                 (repeat("€", 20), repeat("€", 10)),     # 3-byte: 30, not 33
                 (repeat("\u{1f600}", 9), repeat("\u{1f600}", 8)),  # 4-byte: 32
                 (repeat("a", 40), repeat("a", 32)),
                 (repeat("x", 31) & "Ä", repeat("x", 31)),    # a character straddling byte 32
                 ("short Ä", "short Ä")]
    for cs in cases:
      feedHost(f, h, [('P', "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t" & cs[0] & "\t\n")])
      check h.topName == cs[1]

  test "fleet: duplicate hosts do not depend on which info frame arrives first":
    # regression (Zig RC3): the later entry's info arriving first left both shown
    for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0], [1, 2, 0]]:
      let f = newFleet([Host(name: "local", address: "/x"), Host(name: "mac", address: "/y"),
                        Host(name: "other", address: "/z")])
      let names = ["host=mac\n", "host=mac\n", "host=gpu-box\n"]
      for i in order: feedHost(f, f.hosts[i], [('I', names[i])])
      check not f.hosts[0].dup and f.hosts[1].dup and not f.hosts[2].dup
      check not f.hosts[1].hasConn

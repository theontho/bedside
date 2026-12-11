package vitals

// btop.zig's test helpers (fakeApp, fakePanels, freeApp) and the screen
// search helpers its and tui.zig's tests use. Common source so tests/ can
// reach them.
object BtopTest {
    /** An App with a fixed directory, info and history, in the btop style (mac: an Apple laptop, else a Linux GPU box). */
    fun fakeApp(cfg: Config, mac: Boolean): App {
        val app = App(cfg)
        app.hosts.add(Host("local", "/nonexistent"))
        val names = ArrayList<String>()
        val ncores = if (mac) 10 else 12
        val fixed = arrayOf(
            "cpu", "load1", "load5", "load15", "cpu.mhz", "t.cpu", "mem.total", "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app",
            "mem.wired", "mem.comp", "swap.total", "swap.used", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "p.pkg", "d.nvme0n1.u", "d.nvme0n1.r",
            "d.nvme0n1.w", "d.sda.u", "d.sda.r", "d.sda.w", "fs.root.used", "fs.root.size", "fs.models.used", "fs.models.size", "n.eno1.rx",
            "n.eno1.tx", "n.eno1.rxtot", "n.eno1.txtot",
        )
        names.addAll(fixed)
        for (i in 0 until ncores) names.add("c.$i")
        setDir(app, names)
        app.info.set(
            if (mac) "host=mac\nos=macos\njobs=1\ncpu=Apple M1 Pro\ncores=10\ncores.e=2\nboot=1700000000\ngpu.m0=Apple M1 Pro GPU\nif.eno1=ether\naddr.eno1=192.168.1.5\n"
            else "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen 5 5600X 6-Core\ncores=12\nboot=1700000000\ngpu.g0=RTX 3090\nif.eno1=ether\naddr.eno1=192.168.1.5\nfs.root.dev=nvme0n1\nfs.models.dev=sda\n",
        )
        for (i in 0 until 700) {
            app.hCpu.push((i % 100).toDouble())
            app.hRx.push(((i.toLong() * 7919) % 5_000_000).toDouble())
            app.hTx.push(((i.toLong() * 104729) % 800_000).toDouble())
            app.tracks.push(app.dir)
        }
        app.style = Tui.UiStyle.btop
        app.haveData = true
        return app
    }

    /** A directory of `names` with values 10 + (i*37)%90 (scale 1), and tracks for them. */
    fun setDir(app: App, names: List<String>) {
        app.dir.reset(names.size)
        for (i in names.indices) {
            app.dir.set(i, names[i], 1)
            app.dir.vals[i] = (10 + (i * 37) % 90).toLong()
        }
        app.tracks.sync(app.dir.names)
    }

    /** Give a fake app the process and sensors boxes: the info keys a new daemon sends and one answer of each. */
    fun fakePanels(app: App) {
        app.info.set(app.info.text + "procs=cpu,mem,disk,energy\nsensors=1\n")
        val sb = StringBuilder("sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n")
        for (i in 0 until 60) {
            val row = "${1000 + i}\tsecretuser\t${99 - i}.5\t${(60 - i).toLong() * 1048576}\t${i * 4096}\t${i * 512}\t-\t-\t${i % 7}.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n"
            if (sb.length + row.length > 8192) break
            sb.append(row)
        }
        app.pv.onProcs(sb.toString().toBytes())
        val sens = "t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\ncpu\tk10temp Tccd1\tC\t68.00\ngpu\tRTX 3090 temperature\tC\t55\ndrives\tnvme0 Composite\tC\t41.85\t84.85\n" +
            "board\tgigabyte_wmi temp1\tC\t38\nfans\tnct6798 fan2\trpm\t1203\t2400\nvoltage\tnct6798 in0\tV\t1.218\npower\tCPU package\tW\t45.20\n" +
            "battery\tCharge\t%\t80\t100\nbattery\tState\t\tcharging\nbattery\tTime to full\tmin\t75\nother\tacpitz temp1\tC\t16.80\n"
        app.pv.onSensors(sens.toBytes())
    }

    fun freeApp(app: App) {}

    /** Row y of the back buffer as a UTF-8 byte string. */
    fun line(sc: Screen, y: Int): String {
        val b = ByteArray(sc.w * 4)
        var n = 0
        for (x in 0 until sc.w) n += utf8Encode(sc.ch[y * sc.w + x], b, n)
        return bs(b, 0, n)
    }

    /** Whether any row contains `needle` (a normal Kotlin string; compared as UTF-8). */
    fun screenHas(sc: Screen, needle: String): Boolean {
        val nb = u8(needle)
        for (y in 0 until sc.h) if (line(sc, y).contains(nb)) return true
        return false
    }

    /** One screen row as ASCII ('?' for anything else), for column checks. */
    fun screenRow(sc: Screen, y: Int): String {
        val sb = StringBuilder(sc.w)
        for (x in 0 until sc.w) {
            val ch = sc.ch[y * sc.w + x]
            sb.append(if (ch < 128) ch.toChar() else '?')
        }
        return sb.toString()
    }

    /** The whole screen as text lines (debug output). */
    fun dump(sc: Screen): String {
        val sb = StringBuilder()
        for (y in 0 until sc.h) sb.append(line(sc, y).utf8Decode()).append('\n')
        return sb.toString()
    }
}

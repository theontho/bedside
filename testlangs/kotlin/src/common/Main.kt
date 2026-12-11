package vitals

// main.zig: argument handling and the commands. The dev commands recode,
// rebuild-rollups, fuzz-chunks and fuzz-wal (Dev.kt) are the C and Go
// ports' (Zig has only chunk-stats and bench-*); their options --from,
// --out, --seed and the C/Go extension --listen are accepted as options
// with a value.

val USAGE = u8(
    "vitals: compact system stats daemon and TUI\n" +
        "\n" +
        "usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)\n" +
        "       vitals --version | --help\n" +
        "              [--style btop|classic]                   TUI look (b toggles it; config: style)\n" +
        "              [--privacy 1|2]                          for screenshots: 1 hides host names and\n" +
        "                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)\n" +
        "              [--fleet]                                every host at once (f toggles it)\n" +
        "              [--no-mouse]                             no clicks/wheel; the terminal keeps its\n" +
        "                                                       own selection (config: mouse = false)\n" +
        "       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API\n" +
        "       vitals status                                     daemon and storage status\n" +
        "       vitals summary --since 7d [--json]                metric statistics, power and cost\n" +
        "       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency\n" +
        "       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv\n" +
        "       vitals fsck                                       verify stored chunks\n" +
        "       vitals import-host-telemetry DIR                  import host-telemetry archives\n",
)

object Cli {
    val withValue = arrayOf(
        "--by", "--config", "--data", "--dump", "--dump-ansi", "--host", "--interval", "--keys", "--listen", "--metrics",
        "--since", "--sleep-ms", "--socket", "--step", "--style", "--privacy", "--scroll", "--until", "--zoom", "-n",
        "--from", "--out", "--seed",
    )
    val flags = arrayOf("--jobs", "--json", "--wall", "--csv", "--fleet", "--no-mouse")

    /** The positional words (at most 8); null with the index of an unknown option in badArg[0]. */
    fun splitArgs(list: List<String>, badArg: IntArray): List<String>? {
        val out = ArrayList<String>()
        var i = 0
        while (i < list.size) {
            val x = list[i]
            if (x.length < 2 || x[0] != '-') {
                if (out.size < 8) out.add(x)
                i++
                continue
            }
            val eq = x.indexOf('=')
            val name = if (eq >= 0) x.substring(0, eq) else x
            var known = false
            for (o in withValue) if (o == name) {
                known = true
                if (name.length == x.length) i++
            }
            for (o in flags) if (o == x) known = true
            if (!known) {
                badArg[0] = i
                return null
            }
            i++
        }
        return out
    }

    class Args(val list: List<String>) {
        fun opt(name: String): String? {
            for (i in list.indices) {
                val x = list[i]
                if (x == name && i + 1 < list.size) return list[i + 1]
                if (x.startsWith(name) && x.length > name.length && x[name.length] == '=') return x.substring(name.length + 1)
            }
            return null
        }
        fun flag(name: String): Boolean = list.any { it == name }
    }
}

private fun writeOut(s: String) {
    val o = Out()
    o.write(s)
    o.flush()
}

private fun fail(e: VErr): Nothing {
    if (e.name != "BadArgs" && e.name != "Connect") eprint("vitals: ${e.name}\n")
    Os.exit(1)
}

fun vmain(argv: Array<String>) {
    Os.ignoreSigpipe()
    val code = try { run(Cli.Args(argv.map { u8(it) })) } catch (e: VErr) {
        // an error out of Zig's main
        eprint("error: ${e.name}\n")
        1
    }
    if (code != 0) Os.exit(code)
}

private fun run(args: Cli.Args): Int {
    if (args.flag("-h") || args.flag("--help")) {
        writeOut(USAGE)
        return 0
    }
    if (args.flag("-V") || args.flag("--version")) {
        writeOut("vitals ${Daemon.VERSION} ($IMPL_NAME)\n")
        return 0
    }
    val bad = IntArray(1)
    val pos = Cli.splitArgs(args.list, bad)
    if (pos == null) {
        eprint("vitals: unknown option ${args.list[bad[0]]}\n\n$USAGE")
        return 2
    }
    val cfg = try { loadConfig(args.opt("--config")) } catch (e: VErr) {
        eprint("vitals: config: ${e.name}\n")
        return 2
    }
    args.opt("--data")?.let { cfg.dataDir = it }
    args.opt("--socket")?.let { cfg.socket = it }
    args.opt("--listen")?.let { v -> cfg.listen = v.split(',').filter { it.isNotEmpty() && it != "none" } }
    args.opt("--interval")?.let { s ->
        cfg.interval = (parseU32(s) ?: cfg.interval).coerceIn(1, 3600)
        cfg.tiers.raw.interval = cfg.interval
    }
    val cmd = if (pos.isNotEmpty()) pos[0] else "tui"
    when (cmd) {
        "tui" -> {
            if (args.opt("--dump") == null && args.opt("--dump-ansi") == null && (!Os.isatty(0) || !Os.isatty(1))) {
                eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n")
                return 2
            }
            Tui.dumpAnsi = args.opt("--dump-ansi") != null
            Tui.dumpSpec = args.opt("--dump") ?: args.opt("--dump-ansi")
            Tui.dumpSpec?.let { spec ->
                if (Tui.parseDumpSize(spec) == null) {
                    eprint("vitals: bad --dump size '$spec' (want WxH)\n")
                    return 2
                }
            }
            args.opt("--zoom")?.let { z ->
                Tui.dumpZoom = parseU8(z) ?: 0
                if (Tui.zoomMode(Tui.dumpZoom) == null) {
                    eprint("vitals: --zoom takes 0 to ${Tui.MODE_SPAN.size - 1}\n")
                    return 2
                }
            }
            Tui.dumpJobs = args.flag("--jobs")
            Tui.dumpKeys = args.opt("--keys")
            Tui.styleOverride = args.opt("--style")
            args.opt("--privacy")?.let { Tui.privacy = minOf(2, parseU8(it) ?: 1) }
            Tui.fleetStart = args.flag("--fleet")
            Tui.noMouse = args.flag("--no-mouse")
            args.opt("--scroll")?.let { sc ->
                Tui.dumpScroll = parseUsize(sc) ?: run {
                    eprint("vitals: --scroll takes a number of rows\n")
                    return 2
                }
            }
            Tui.main(cfg, args.opt("--host"))
        }
        "daemon" -> try { Daemon.main(cfg) } catch (e: VErr) { if (Os.getenv("VITALS_DEBUG") != null) e.printStackTrace(); return 1 }
        "summary" -> try { Report.summary(cfg, args.opt("--host"), args.opt("--since"), args.flag("--json")) } catch (e: VErr) { fail(e) }
        "jobs" -> try { Report.jobs(cfg, args.opt("--host"), args.opt("--since"), args.opt("--by"), args.flag("--json")) } catch (e: VErr) { fail(e) }
        "export" -> try {
            Report.exportCsv(cfg, args.opt("--host"), args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall"))
        } catch (e: VErr) { fail(e) }
        "import-host-telemetry" -> {
            if (pos.size < 2) {
                eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n")
                return 2
            }
            try { Import.run(cfg, pos[1]) } catch (e: VErr) { fail(e) }
        }
        "chunk-stats" -> Status.chunkStats(if (pos.size > 1) pos[1] else "")
        "recode" -> return if (pos.size > 2) Dev.recode(pos[1], pos[2]) else 2
        "rebuild-rollups" -> return if (pos.size > 2) Dev.rebuildRollups(cfg, pos[1], pos[2]) else 2
        "fuzz-chunks" -> return Dev.fuzzChunks(args.opt("--from"), args.opt("--out"), Dev.num(args.opt("-n"), 10000), Dev.num(args.opt("--seed"), 7))
        "fuzz-wal" -> return Dev.fuzzWal(Dev.num(args.opt("-n"), 2000), Dev.num(args.opt("--seed"), 7))
        "bench-jobs" -> Dev.benchJobs(cfg, args)
        "bench-sample" -> Dev.benchSample(args)
        "bench-procs" -> Dev.benchProcs(args)
        "status" -> Status.status(cfg, args)
        "fsck" -> if (Status.fsck(cfg) > 0) return 1
        else -> {
            eprint("vitals: unknown command '$cmd'\n\n$USAGE")
            return 2
        }
    }
    return 0
}

package vitals

// config.zig: ~/.config/vitals-<impl>/config.toml, a small TOML subset.
// Also the storage tiers (store.zig's Tier/Tiers), which the config sets.

class Tier(val name: String, var interval: Long, val chunkSecs: Long, var retention: Long) {
    fun slots(): Long = chunkSecs / interval
    fun chunkStart(ts: Long): Long = ts - floorMod(ts, chunkSecs)
}

class Tiers {
    val raw = Tier("raw", 1, 3600, 30 * 86400L)
    val m1 = Tier("1m", 60, 86400, 2 * 365 * 86400L)
    val m15 = Tier("15m", 900, 7 * 86400L, 10 * 365 * 86400L)
    fun rollups(): Array<Tier> = arrayOf(m1, m15)
}

class Host(val name: String, val addr: String)

class PlugCfg {
    var kind = ""
    var url = ""
    var channel: Long = 0
    var interval: Long = 10
}

class Config {
    var dataDir = ""
    var socket = ""
    var interval: Long = if (Os.isMacos) 2 else 1
    var fsyncSeconds: Long = 5
    var pricePerKwh: Double? = null
    var currency = "$"
    var baselineWatts = 30.0
    var psuEfficiency = 0.9
    val tiers = Tiers()
    var jobsRetention: Long = 180 * 86400L
    var listen: List<String> = emptyList()
    var hosts: List<Host> = emptyList()
    val plug = PlugCfg()
    var agentCoordDir = ""
    var cgroupRoot = ""
    var jobs = true
    var mouse = true
    var style = "btop"
    var memGraphs = "merged"
    var btopTheme = ""
    var cacheTtl: Long = 900
    var procArgs = "local"
}

/** "vitals-kt" (native) or "vitals-ktjvm": the default config, data and socket names. */
val IMPL_NAME: String get() = "vitals-$IMPL"

fun homePath(rel: String): String {
    val home = if (Os.isWindows) {
        Os.getenv("USERPROFILE") ?: Os.getenv("HOME") ?: tempDir()
    } else {
        Os.getenv("HOME") ?: "/tmp"
    }
    return "${home.trimEndSet("/\\")}/$rel"
}

private fun expand(p: String): String = if (p.startsWith("~/")) homePath(p.substring(2)) else p

/** Load config from `path` (or the default location); a missing default file gives the defaults. */
fun loadConfig(path: String?): Config {
    val cfg = Config()
    val p = path
        ?: Os.getenv("XDG_CONFIG_HOME")?.let { "$it/$IMPL_NAME/config.toml" }
        ?: (if (Os.isWindows) Os.getenv("LOCALAPPDATA")?.let { "$it/$IMPL_NAME/config.toml" } else null)
        ?: homePath(".config/$IMPL_NAME/config.toml")
    if (p.length >= 1023) verr("NameTooLong")
    val text = try { bs(Os.readFile(p, 1L shl 20)) } catch (e: VErr) {
        if (e.name == "NotFound" && path == null) "" else throw e
    }
    applyConfig(cfg, text)
    if (cfg.dataDir.isEmpty()) {
        cfg.dataDir = Os.getenv("XDG_STATE_HOME")?.let { "$it/$IMPL_NAME" }
            ?: (if (Os.isWindows) Os.getenv("LOCALAPPDATA")?.let { "$it/$IMPL_NAME" } else null)
            ?: homePath(".local/state/$IMPL_NAME")
    }
    if (cfg.socket.isEmpty()) cfg.socket = defaultSocket(cfg.dataDir)
    if (cfg.agentCoordDir.isEmpty()) cfg.agentCoordDir = homePath(".local/state/agent-coord")
    if (cfg.cgroupRoot.isEmpty()) {
        val uid = Os.getuid().toLong() and 0xffffffffL
        cfg.cgroupRoot = "/sys/fs/cgroup/user.slice/user-$uid.slice/user@$uid.service"
    }
    cfg.tiers.raw.interval = cfg.interval
    return cfg
}

fun defaultSocket(dataDir: String): String = Os.getenv("XDG_RUNTIME_DIR")?.let { "$it/$IMPL_NAME.sock" } ?: "$dataDir/sock"

private fun unquote(v: String): String =
    if (v.length >= 2 && (v[0] == '"' || v[0] == '\'') && v[v.length - 1] == v[0]) v.substring(1, v.length - 1) else v

private fun stripComment(line: String): String {
    var inStr = 0.toChar()
    for (i in line.indices) {
        val ch = line[i]
        if (inStr.code != 0) {
            if (ch == inStr) inStr = 0.toChar()
        } else if (ch == '"' || ch == '\'') {
            inStr = ch
        } else if (ch == '#') return line.substring(0, i)
    }
    return line
}

private fun parseArray(v: String): List<String> {
    val inner = v.trimSet(" []")
    return inner.split(',').filter { it.isNotEmpty() }.map { unquote(it.trimSet(" ")) }.filter { it.isNotEmpty() }
}

private fun duration(v: String): Long {
    val n = parseI64(v)
    val d = if (n != null) {
        val r = n * 86400
        if (r / 86400 != n) verr("BadConfig")
        r
    } else parseDuration(v) ?: verr("BadConfig")
    return d.coerceIn(0, SANE_TIME)
}

private fun toU32(v: Double, lo: Long, hi: Long): Long {
    if (!(v >= lo.toDouble())) return lo
    if (v >= hi.toDouble()) return hi
    return v.toLong()
}

fun applyConfig(cfg: Config, text: String) {
    var section = ""
    val hosts = ArrayList<Host>()
    var lineno = 0
    for (raw in text.split('\n')) {
        lineno++
        val line = stripComment(raw).trimSet(" \t\r")
        if (line.isEmpty()) continue
        if (line[0] == '[') {
            section = line.trimSet(" []")
            continue
        }
        val eq = line.indexOf('=')
        if (eq < 0) {
            eprint("vitals: config line $lineno: expected key = value\n")
            verr("BadConfig")
        }
        val key = unquote(line.substring(0, eq).trimSet(" \t"))
        val valRaw = line.substring(eq + 1).trimSet(" \t")
        val v = unquote(valRaw)
        fun num(): Double = parseF64(v) ?: verr("BadConfig")
        if (section.isEmpty() || section == "power") {
            when (key) {
                "data_dir", "dir" -> cfg.dataDir = expand(v)
                "interval" -> cfg.interval = toU32(num(), 1, 3600)
                "fsync_seconds" -> cfg.fsyncSeconds = toU32(num(), 1, 0xffffffffL)
                "price_per_kwh" -> cfg.pricePerKwh = num()
                "currency" -> cfg.currency = v
                "baseline_watts" -> cfg.baselineWatts = num()
                "psu_efficiency" -> cfg.psuEfficiency = num()
                "agent_coord_dir" -> cfg.agentCoordDir = expand(v)
                "cgroup_root" -> cfg.cgroupRoot = v
                "jobs" -> cfg.jobs = v != "false"
                "style" -> cfg.style = v
                "mouse" -> cfg.mouse = v != "false"
                "mem_graphs" -> cfg.memGraphs = v
                "btop_theme" -> cfg.btopTheme = expand(v)
            }
        } else if (section == "retention") {
            val d = duration(v)
            when (key) {
                "raw" -> cfg.tiers.raw.retention = d
                "1m" -> cfg.tiers.m1.retention = d
                "15m" -> cfg.tiers.m15.retention = d
                "jobs" -> cfg.jobsRetention = d
            }
        } else if (section == "cache") {
            if (key == "ttl") cfg.cacheTtl = parseDuration(v) ?: verr("BadConfig")
        } else if (section == "api") {
            when (key) {
                "socket" -> cfg.socket = expand(v)
                "listen" -> cfg.listen = parseArray(valRaw)
                "proc_args" -> cfg.procArgs = v
            }
        } else if (section == "hosts") {
            hosts.add(Host(key, v))
        } else if (section == "plug" || section == "power.plug") {
            when (key) {
                "type" -> cfg.plug.kind = v
                "url" -> cfg.plug.url = v
                "channel" -> cfg.plug.channel = toU32(num(), 0, 0xffffffffL)
                "interval" -> cfg.plug.interval = toU32(num(), 1, 0xffffffffL)
            }
        }
    }
    if (hosts.isNotEmpty()) cfg.hosts = hosts
}

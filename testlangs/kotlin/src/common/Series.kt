package vitals

// series.zig: the series registry, samples and naming conventions.

const val MISSING: Long = Long.MIN_VALUE

class Series(val name: String, val scale: Long)

class Registry {
    val list = ArrayList<Series>()
    private val index = HashMap<String, Int>()
    /** Bumped (wrapping u32) whenever a series is added: clients resend the directory. */
    var generation: Int = 0

    fun count(): Int = list.size
    fun find(name: String): Int? = index[name]
    /** The id for `name`, adding it when new. */
    fun add(name: String, scale: Long): Int {
        index[name]?.let { return it }
        list.add(Series(name, scale))
        index[name] = list.size - 1
        generation += 1
        return list.size - 1
    }
    fun get(id: Int): Series = list[id]
}

/** One value per registry id (MISSING when not measured). */
class Sample {
    var t: Long = 0
    var vals = LongArray(0)
    var n = 0

    fun reset(count: Int, t: Long) {
        if (vals.size < count) vals = LongArray(maxOf(count, vals.size * 2))
        n = count
        vals.fill(MISSING, 0, count)
        this.t = t
    }
    fun set(id: Int, v: Long) {
        if (id >= n) {
            if (id >= vals.size) vals = vals.copyOf(maxOf(id + 1, vals.size * 2))
            vals.fill(MISSING, n, id + 1)
            n = id + 1
        }
        vals[id] = v
    }
    /** Store a real value: stored = round(v * scale). */
    fun setF(id: Int, scale: Long, v: Double) {
        if (!v.isFinite()) return
        set(id, zround((v * scale.toDouble()).coerceIn(-2e9, 2e9)).toLong())
    }
    fun get(id: Int): Long = if (id < n) vals[id] else MISSING
    fun values(): LongArray = vals.copyOf(n)
}

/** Zig's @round: half away from zero (Kotlin's round() is half-even). */
fun zround(v: Double): Double {
    if (!v.isFinite()) return v
    val t = kotlin.math.truncate(v)
    // v - t is exact (the fraction of a double)
    return if (kotlin.math.abs(v - t) >= 0.5) t + kotlin.math.sign(v) else t
}

enum class SUnit { PCT, MIB, KIBPS, WATTS, CELSIUS, COUNT, MHZ, LOAD, RATIO, MBYTES, RPM, NONE }

/** Display unit from a series name (docs/FORMAT.md, "Series names"). */
fun unitOf(name: String): SUnit {
    fun sw(p: String) = name.startsWith(p)
    fun ew(p: String) = name.endsWith(p)
    if (sw("p.") || name == "batt.w") return SUnit.WATTS
    if (sw("fan.")) return SUnit.RPM
    if (sw("t.") || ew(".temp")) return SUnit.CELSIUS
    if (sw("n.") && (ew(".rxtot") || ew(".txtot"))) return SUnit.MIB
    if (name == "cpu.mhz") return SUnit.MHZ
    if (sw("n.") || (sw("d.") && (ew(".r") || ew(".w")))) return SUnit.KIBPS
    if (sw("d.") && ew(".u")) return SUnit.PCT
    if (sw("mem.") || sw("swap.used") || sw("swap.total") || sw("zram.") || name == "arc.size") return SUnit.MIB
    if (sw("g") && (ew(".mem") || ew(".memt"))) return SUnit.MIB
    if (sw("g") && (ew(".pw") || ew(".pl"))) return SUnit.WATTS
    if (sw("g") && ew(".t")) return SUnit.CELSIUS
    if (sw("g") && (ew(".sm") || ew(".mclk"))) return SUnit.MHZ
    if (name == "load1" || name == "load5" || name == "load15") return SUnit.LOAD
    if (sw("cpu") || sw("c.") || sw("psi.") || name == "arc.hit" || ew(".u") || ew(".mu") || name == "batt") return SUnit.PCT
    return SUnit.COUNT
}

fun unitSuffix(u: SUnit): String = when (u) {
    SUnit.PCT -> "%"
    SUnit.MIB -> "MiB"
    SUnit.KIBPS -> "KiB/s"
    SUnit.WATTS -> "W"
    SUnit.CELSIUS -> "C"
    SUnit.MHZ -> "MHz"
    SUnit.MBYTES -> "MB"
    SUnit.RPM -> "rpm"
    else -> ""
}

/** Default "% time at or above" thresholds for summary. */
fun defaultThreshold(name: String): Double? {
    if (name == "cpu") return 90.0
    if (name == "t.cpu") return 85.0
    if (name.startsWith("g") && name.endsWith(".t")) return 80.0
    if (name.startsWith("g") && name.endsWith(".u")) return 90.0
    if (name.startsWith("psi.mem")) return 10.0
    if (name.startsWith("psi.io")) return 20.0
    if (name.startsWith("d.") && name.endsWith(".u")) return 90.0
    return null
}

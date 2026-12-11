package vitals

// energy.zig: whole-machine ("wall") power from the recorded series, shared
// by the TUI cost line, `summary` and `export`. Rules, in order:
//   1. p.wall (smart plug)                       -> measured at the wall
//   2. p.sys  (macOS battery controller)         -> whole machine, DC side
//   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency

object Energy {
    enum class Method { plug, system, estimate }

    class Wall(val w: Double, val method: Method)

    class Params(val baselineWatts: Double = 30.0, val psuEfficiency: Double = 0.9)

    /** `look(name)` gives the real value of a series; `names` lists the series present. */
    fun wall(look: (String) -> Double?, names: List<String>, p: Params): Wall? {
        look("p.wall")?.let { return Wall(it, Method.plug) }
        look("p.sys")?.let { return Wall(it, Method.system) }
        var parts: Double? = null
        val apu = look("p.apu")
        if (apu != null) {
            parts = apu
        } else {
            val cpu = look("p.cpu")
            if (cpu != null) {
                parts = cpu + (look("p.gpu") ?: 0.0) + (look("p.ane") ?: 0.0) + (look("p.dram") ?: 0.0)
            } else {
                look("p.pkg")?.let { parts = it }
                for (n in names) {
                    if (!isGpuPower(n)) continue
                    val w = look(n) ?: continue
                    parts = (parts ?: 0.0) + w
                }
            }
        }
        val m = parts ?: return null
        return Wall((m + p.baselineWatts) / maxOf(p.psuEfficiency, 0.1), Method.estimate)
    }

    /** gN.pw (NVIDIA) and aN.pw (discrete AMD). */
    fun isGpuPower(n: String): Boolean {
        if (n.length < 5 || !(n[0] == 'g' || n[0] == 'a') || n[1] !in '0'..'9') return false
        return n.endsWith(".pw")
    }

    private val fixed = arrayOf("p.wall", "p.sys", "p.apu", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.pkg")

    /** The series `wall` may read, for a query. */
    fun inputs(names: List<String>): List<String> = names.filter { isGpuPower(it) || it in fixed }

    fun methodText(m: Method): String = when (m) {
        Method.plug -> "measured at the wall (smart plug)"
        Method.system -> "whole machine (battery controller)"
        Method.estimate -> "estimated: (measured parts + baseline) / PSU efficiency"
    }
}

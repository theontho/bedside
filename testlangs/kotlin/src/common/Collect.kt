package vitals

// collect.zig: the platform collector. One binary (and the JVM jar) holds
// both collectors; the running system picks one.

/** Latest whole-machine readings for the job tracker (collect_*.zig Shared). */
class Shared {
    var dtS = 0.0
    /** all-CPU busy time during the last interval */
    var busyUs = 0.0
    var pkgW: Double? = null
    val gpuW = arrayOfNulls<Double>(8)
}

interface Collector {
    val shared: Shared
    /** Sample every series into `s` (registering new ones in the registry given at creation). */
    fun sample(s: Sample)
    /** The collector's info lines ("key=value\n") for the daemon's 'I' frame. */
    fun info(out: Buf)
    /** The sensors box rows ('N' frame body) for the current sample. */
    fun sensorList(out: Buf, s: Sample)
    fun close()
}

fun newCollector(reg: Registry): Collector = when {
    Os.isLinux -> LinuxCollector(reg)
    Os.isWindows -> WindowsCollector(reg)
    else -> MacCollector(reg)
}

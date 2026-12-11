package vitals

// store.zig's query result (Agg, SeriesResult, Result, newResult, rescale),
// shared by the store, the daemon, the job tracker and the protocol. The
// buckets are kept as parallel arrays (struct of arrays) rather than one
// object per bucket: aggs[i] of Zig is (n[i], min[i], max[i], sum[i]).

class SeriesResult(val name: String, var scale: Long, nb: Int) {
    val n = LongArray(nb)
    val min = LongArray(nb) { Long.MAX_VALUE }
    val max = LongArray(nb) { Long.MIN_VALUE }
    val sum = DoubleArray(nb)

    fun addRaw(i: Int, v: Long) {
        n[i] += 1
        if (v < min[i]) min[i] = v
        if (v > max[i]) max[i] = v
        sum[i] += v.toDouble()
    }

    /** A rollup row (n comes from disk: saturating). */
    fun addRollup(i: Int, cnt: Long, lo: Long, mean: Long, hi: Long) {
        n[i] = satAdd(n[i], cnt)
        if (lo < min[i]) min[i] = lo
        if (hi > max[i]) max[i] = hi
        sum[i] += mean.toDouble() * cnt.toDouble()
    }

    fun avg(i: Int): Double? = if (n[i] == 0L) null else sum[i] / n[i].toDouble()

    /** avg(i) without the nullable box: NaN for an empty bucket. */
    fun avgOrNaN(i: Int): Double = if (n[i] == 0L) Double.NaN else sum[i] / n[i].toDouble()
}

class QResult(val start: Long, val step: Long, val nb: Int, val series: Array<SeriesResult>, val tier: String) {
    fun find(name: String): SeriesResult? = series.firstOrNull { it.name == name }

    /** Add raw slots (e.g. the in-memory open chunk) into the buckets of series `si`. */
    fun addRawSlots(si: Int, start: Long, interval: Long, vals: LongArray, from: Int, to: Int, scale: Long) {
        val s = series[si]
        if (s.scale == 0L) s.scale = scale
        for (i in from until to) {
            val v = vals[i]
            if (v == MISSING || v == Int.MIN_VALUE.toLong()) continue
            val t = satAdd(start, satMul((i - from).toLong(), interval))
            if (t < this.start) continue
            val d = t - this.start
            if (d < 0) continue // overflowed
            val b = floorDiv(d, step)
            if (b >= nb) continue
            s.addRaw(b.toInt(), rescale(v, scale, s.scale))
        }
    }
}

/** Largest bucket count a result may have (Zig fails such an allocation with OutOfMemory). */
const val MAX_BUCKETS: Long = 50_000_000

fun newResult(names: List<String>, start: Long, end: Long, stepIn: Long, tier: String): QResult {
    val step = maxOf(stepIn, 1)
    val span = maxOf(satSub(end, start), 0)
    val nb = floorDiv(span, step) + (if (floorMod(span, step) != 0L) 1 else 0)
    if (nb > MAX_BUCKETS || nb * maxOf(names.size, 1) > MAX_BUCKETS * 4) verr("OutOfMemory")
    return QResult(start, step, nb.toInt(), Array(names.size) { SeriesResult(names[it], 0, nb.toInt()) }, tier)
}

fun rescale(v: Long, from: Long, to: Long): Long {
    if (from == to) return v
    val f = v.toDouble() * to.toDouble() / from.toDouble()
    return satI64(zround(f))
}

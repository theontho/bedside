package vitals

import kotlinx.cinterop.*

actual object WinApi {
    actual fun tickCountMs(): Long = vsys_win.vsys_win_tick_ms()

    actual fun cpuName(): String? {
        val buf = ByteArray(512)
        val n = buf.usePinned { vsys_win.vsys_win_cpu_name(it.addressOf(0), buf.size) }
        return if (n <= 0) null else bs(buf, 0, n)
    }

    actual fun processorCount(): Int = vsys_win.vsys_win_cpu_count()

    actual fun cpuTimes(maxCores: Int): LongArray? {
        val out = LongArray(maxCores * 3)
        val got = out.usePinned { vsys_win.vsys_win_cpu_times(it.addressOf(0), maxCores) }
        return if (got <= 0) null else out.copyOf(got * 3)
    }

    actual fun cpuMhz(nCores: Int): Double? {
        val out = DoubleArray(1)
        val r = out.usePinned { vsys_win.vsys_win_cpu_mhz(nCores, it.addressOf(0)) }
        return if (r == 0) out[0] else null
    }

    actual fun memInfo(): LongArray? {
        val out = LongArray(7)
        val r = out.usePinned { vsys_win.vsys_win_mem_info(it.addressOf(0)) }
        return if (r == 0) out else null
    }

    actual fun battery(): IntArray? {
        val out = IntArray(4)
        val r = out.usePinned { vsys_win.vsys_win_battery(it.addressOf(0)) }
        return if (r == 0) out else null
    }

    actual fun diskOpen(driveIndex: Int): Long = vsys_win.vsys_win_disk_open(driveIndex)
    actual fun diskClose(handle: Long) = vsys_win.vsys_win_disk_close(handle)

    actual fun diskPerf(handle: Long, out: LongArray): Boolean =
        out.usePinned { vsys_win.vsys_win_disk_perf(handle, it.addressOf(0)) != 0 }

    actual fun netTable(): List<WinNetRow> {
        val buf = ByteArray(64 * 1024)
        val n = buf.usePinned { vsys_win.vsys_win_net_table(it.addressOf(0), buf.size) }
        if (n <= 0) return emptyList()
        val out = ArrayList<WinNetRow>()
        for (line in bs(buf, 0, n).split('\n')) {
            if (line.isEmpty()) continue
            val p = line.split('\t')
            if (p.size < 5) continue
            val luid = p[0].toULongOrNull()?.toLong() ?: continue
            val idx = p[1].toIntOrNull() ?: continue
            val ty = p[2].toIntOrNull() ?: continue
            val fl = p[3].toIntOrNull() ?: continue
            out.add(WinNetRow(luid, idx, ty, fl, p[4]))
        }
        return out
    }

    actual fun netEntry(luid: Long, out: LongArray): Boolean {
        val u = ULongArray(2)
        val ok = u.usePinned { vsys_win.vsys_win_net_entry(luid.toULong(), it.addressOf(0)) != 0 }
        if (!ok) return false
        out[0] = u[0].toLong()
        out[1] = u[1].toLong()
        return true
    }

    actual fun ipv4ByIndex(): List<Pair<Int, String>> {
        val buf = ByteArray(16 * 1024)
        val n = buf.usePinned { vsys_win.vsys_win_ipv4_addrs(it.addressOf(0), buf.size) }
        if (n <= 0) return emptyList()
        val out = ArrayList<Pair<Int, String>>()
        for (line in bs(buf, 0, n).split('\n')) {
            val tab = line.indexOf('\t')
            if (tab <= 0) continue
            val idx = line.substring(0, tab).toIntOrNull() ?: continue
            out.add(idx to line.substring(tab + 1))
        }
        return out
    }

    actual fun fixedDrives(): List<WinDrive> {
        val buf = ByteArray(4096)
        val n = buf.usePinned { vsys_win.vsys_win_fixed_drives(it.addressOf(0), buf.size) }
        if (n <= 0) return emptyList()
        val out = ArrayList<WinDrive>()
        for (line in bs(buf, 0, n).split('\n')) {
            val p = line.split('\t')
            if (p.size < 4 || p[0].isEmpty()) continue
            val tot = p[1].toULongOrNull()?.toLong() ?: continue
            val fr = p[2].toULongOrNull()?.toLong() ?: continue
            val av = p[3].toULongOrNull()?.toLong() ?: continue
            out.add(WinDrive(p[0][0], tot, fr, av))
        }
        return out
    }

    actual fun scanProcs(): List<WinProc>? {
        val buf = ByteArray(256 * 1024)
        val n = buf.usePinned { vsys_win.vsys_win_scan_procs(it.addressOf(0), buf.size) }
        if (n < 0) return null
        if (n == 0) return emptyList()
        val out = ArrayList<WinProc>()
        for (line in bs(buf, 0, n).split('\n')) {
            if (line.isEmpty()) continue
            val p = line.split('\t')
            if (p.size < 7) continue
            val pid = p[0].toIntOrNull() ?: continue
            val run = p[1].toIntOrNull() ?: 0
            val cpu = p[2].toLongOrNull() ?: 0L
            val ws = p[3].toLongOrNull() ?: 0L
            val rd = p[4].toLongOrNull() ?: 0L
            val wr = p[5].toLongOrNull() ?: 0L
            out.add(WinProc(pid, p[6], run, cpu, ws, rd, wr))
        }
        return out
    }
}

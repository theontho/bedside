package vitals

import kotlinx.cinterop.*
import platform.posix.*
import platform.darwin.*

// darwin.zig's raw calls through cinterop (libproc, sysctl, mach, getfsstat).

actual object Darwin {
    actual fun sysctl(mib: IntArray): ByteArray? = memScoped {
        val m = allocArray<IntVar>(mib.size)
        for (i in mib.indices) m[i] = mib[i]
        val len = alloc<ULongVar>()
        repeat(8) {
            len.value = 0u
            if (sysctl(m, mib.size.convert(), null, len.ptr, null, 0u) != 0) return null
            val want = len.value.toLong() + len.value.toLong() / 8 + 64
            val b = ByteArray(want.toInt())
            len.value = want.toULong()
            val r = b.usePinned { sysctl(m, mib.size.convert(), it.addressOf(0), len.ptr, null, 0u) }
            if (r == 0) return b.copyOf(len.value.toInt())
            if (platform.posix.errno != platform.posix.ENOMEM) return null
        }
        null
    }

    actual fun sysctlbyname(name: String): ByteArray? = memScoped {
        val len = alloc<ULongVar>()
        name.withCz { cn ->
            repeat(8) {
                len.value = 0u
                if (sysctlbyname(cn, null, len.ptr, null, 0u) != 0) return null
                val want = len.value.toLong() + 16
                val b = ByteArray(want.toInt())
                len.value = want.toULong()
                val r = b.usePinned { sysctlbyname(cn, it.addressOf(0), len.ptr, null, 0u) }
                if (r == 0) return b.copyOf(len.value.toInt())
                if (platform.posix.errno != platform.posix.ENOMEM) return null
            }
        }
        null
    }

    actual fun procPidRusage(pid: Int, flavor: Int): ByteArray? {
        val b = ByteArray(656)
        val r = b.usePinned { platform.osx.proc_pid_rusage(pid, flavor, it.addressOf(0).reinterpret()) }
        return if (r == 0) b else null
    }

    actual fun procPidinfo(pid: Int, flavor: Int, arg: Long, size: Int): ByteArray? {
        if (size <= 0) return null
        val b = ByteArray(size)
        val r = b.usePinned { platform.osx.proc_pidinfo(pid, flavor, arg.toULong(), it.addressOf(0), size) }
        return if (r == size) b else null
    }

    actual fun listAllPids(): IntArray {
        var cap = 0
        while (true) {
            val need = platform.osx.proc_listallpids(null, 0)
            val want = maxOf(need, 64) + 64
            if (cap < want) cap = want + want / 4
            val a = IntArray(cap)
            val n = a.usePinned { platform.osx.proc_listallpids(it.addressOf(0), cap * 4) }
            if (n <= 0) return IntArray(0)
            if (n < cap) return a.copyOf(n)
            cap *= 2
        }
    }

    actual fun procName(pid: Int): String? = MacApi.procName64(pid)

    actual fun machTimebase(): LongArray? = memScoped {
        val tb = alloc<vsys.mach_timebase_info_data_t>()
        if (vsys.mach_timebase_info(tb.ptr) != 0) return null
        longArrayOf(tb.numer.toLong(), tb.denom.toLong())
    }

    actual fun getfsstat(): List<ByteArray> {
        val sz = sizeOf<platform.osx.statfs>().toInt()
        val n0 = platform.osx.getfsstat(null, 0, platform.osx.MNT_NOWAIT)
        if (n0 <= 0) return emptyList()
        val cap = n0 + 8
        val b = ByteArray(cap * sz)
        val n = b.usePinned { platform.osx.getfsstat(it.addressOf(0).reinterpret(), b.size, platform.osx.MNT_NOWAIT) }
        if (n <= 0) return emptyList()
        return List(minOf(n, cap)) { b.copyOfRange(it * sz, (it + 1) * sz) }
    }
}

package vitals

import kotlinx.cinterop.*
import platform.posix.*

actual fun fullFsync(fd: Int): Boolean = fsync(fd) == 0

actual fun nativeMtimeNs(path: String): Long? = memScoped {
    val st = alloc<stat>()
    if (path.withCz { stat(it, st.ptr) } != 0) return null
    st.st_mtim.tv_sec * 1_000_000_000L + st.st_mtim.tv_nsec
}

actual fun nativeSpawn(argv: List<String>, env: List<String>): Child? = spawnPosix(argv, env)

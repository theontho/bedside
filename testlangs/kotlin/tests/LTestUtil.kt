package vitals

/** Test helpers for agent L's tests: scratch directories. */
object LTest {
    private var seq = 0
    fun tmpDir(tag: String): String {
        val base = (Os.getenv("TMPDIR") ?: "/tmp").trimEndSet("/")
        val p = "$base/vitals-ltest-$tag-${Os.getpid()}-${Os.monoNs()}-${seq++}"
        mkdirp(p)
        return p
    }
    fun rmTree(path: String) {
        val list = Os.listDir(path) ?: return
        for (n in list) {
            val c = "$path/$n"
            if (Os.isDir(c) && Os.readlink(c) == null) rmTree(c) else Os.unlink(c)
        }
        Os.rmdir(path)
    }
    fun write(path: String, text: String) {
        val slash = path.lastIndexOf('/')
        mkdirp(path.substring(0, slash))
        writeAtomic(path.substring(0, slash), path.substring(slash + 1), text.toBytes())
    }
}

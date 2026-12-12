package vitals

// fs.zig: filesystem space, `fs.<label>.used` and `fs.<label>.size` in MiB
// (used = size - available-to-users). Local persistent filesystems of at
// least 1 GiB, one per device (Linux), ZFS pool or APFS container (macOS),
// under its shortest mount point. Labels: "/" -> "root", else the last path
// component (sanitised); clashing labels take more of their path; a label
// once given is kept while the daemon runs. Refreshed every 30 s.

object Fs {
    const val MAX_FS = 32
    /** Longest mount path kept (PATH_MAX on macOS; longer Linux paths are skipped). */
    const val PATH_MAX = 1024
    private const val REFRESH_NS = 30_000_000_000L
    private const val MIN_SIZE: Long = 1L shl 30
    private const val MAX_MOUNTS = 512
    /** Longest label (fs.<label>.used must stay a short series name). */
    const val LABEL_MAX = 80

    private fun cut(s: String, n: Int) = if (s.length > n) s.substring(0, n) else s

    class Entry {
        var label = ""
        var mount = ""
        /** device / pool / container identity */
        var key = ""
        /** underlying block devices (Linux), comma-separated */
        var devs = ""
        var usedId = 0
        var sizeId = 0
        var usedMib: Long? = null
        var sizeMib: Long? = null
        var seen = false
    }

    /** One mounted filesystem as listed by the OS (sizes are u64 bit patterns). */
    class Mnt(val key: String, val mount: String, val zfsPool: String? = null, val size: Long, val avail: Long, val used: Long)

    class Fs {
        val entries = ArrayList<Entry>()
        var lastNs: Long = 0

        val n: Int get() = entries.size

        /** Refresh if due, then write the cached values into the sample. */
        fun sample(reg: Registry, s: Sample, nowNs: Long) {
            if (lastNs == 0L || nowNs - lastNs >= REFRESH_NS) {
                lastNs = nowNs
                try { refresh(reg) } catch (e: VErr) {}
            }
            for (e in entries) {
                if (!e.seen) continue
                e.usedMib?.let { s.set(e.usedId, it) }
                e.sizeMib?.let { s.set(e.sizeId, it) }
            }
        }

        /** `fs.<label>=<mount point>` lines for the host description. */
        fun info(out: Buf) {
            for (e in entries) {
                if (!e.seen) continue
                out.str("fs.${e.label}=${e.mount}\n")
                if (e.devs.isNotEmpty()) out.str("fs.${e.label}.dev=${e.devs}\n")
            }
        }

        private fun refresh(reg: Registry) {
            for (e in entries) e.seen = false
            val mnts = list()
            // the filesystems this refresh will list (one per key) and their
            // labels, made unique among themselves before any is registered
            val picks = pickAll(mnts, MAX_FS)
            for (pk in picks) {
                var e = find(pk.key)
                if (e == null) {
                    if (entries.size == MAX_FS) continue
                    // a label taken by an earlier filesystem gets a numeric suffix
                    var label = pk.label
                    var k = 2
                    while (labelUsed(label)) { label = suffixed(pk.label, k); k++ }
                    e = Entry()
                    e.key = cut(pk.key, PATH_MAX)
                    e.label = label
                    e.usedId = reg.add("fs.$label.used", 1)
                    e.sizeId = reg.add("fs.$label.size", 1)
                    if (Os.isLinux) e.devs = linuxDevs(pk.key, pk.zfs)
                    entries.add(e)
                }
                e.mount = cut(pk.mount, PATH_MAX)
                e.seen = true
                e.sizeMib = pk.size ushr 20
                e.usedMib = usatSub(pk.size, pk.avail) ushr 20
            }
        }

        private fun labelUsed(label: String): Boolean = entries.any { it.label == label }
        private fun find(key: String): Entry? = entries.firstOrNull { it.key == key }
    }

    class Pick(val key: String, val mount: String, val zfs: Boolean, val size: Long, val avail: Long, var label: String = "")

    /** `base` with "-k" appended, `base` cut so the whole fits in a label: the suffix is never dropped. */
    fun suffixed(base: String, k: Int): String {
        val suf = "-$k"
        val keepN = minOf(base.length, LABEL_MAX - suf.length)
        return base.substring(0, keepN) + suf
    }

    /** One pick per key (device, ZFS pool, APFS container): its size, its shortest mount, and a label unique among the picks. */
    fun pickAll(mnts: List<Mnt>, max: Int): List<Pick> {
        val out = ArrayList<Pick>()
        for (i in mnts.indices) {
            val m = mnts[i]
            var done = false
            for (j in 0 until i) if (mnts[j].key == m.key) done = true
            if (done) continue
            var size = m.size
            var avail = m.avail
            var mount = m.mount
            if (m.zfsPool != null) {
                // pool: size = avail + sum of used over its mounted datasets
                var used = 0L
                avail = -1L
                for (j in i until mnts.size) {
                    val o = mnts[j]
                    if (o.key != m.key) continue
                    used += o.used
                    avail = umin(avail, o.avail)
                    if (o.mount.length < mount.length) mount = o.mount
                }
                size = used + avail
            } else {
                for (j in i until mnts.size) {
                    val o = mnts[j]
                    if (o.key == m.key && o.mount.length < mount.length) mount = o.mount
                }
            }
            if (ult(size, MIN_SIZE) || out.size == max) continue
            val p = Pick(m.key, mount, m.zfsPool != null, size, avail)
            p.label = cut(if (m.zfsPool != null) sanitize(m.zfsPool) else labelFor(mount, 1), LABEL_MAX)
            out.add(p)
        }
        uniqueLabels(out)
        return out
    }

    /** Picks sharing a label take one more path component each round, up to the whole path; any left equal get "-2"... */
    fun uniqueLabels(ps: List<Pick>) {
        var depth = 2
        var resolved = false
        while (depth <= 16) {
            // find every clashing pick first, then lengthen them together
            val hit = BooleanArray(ps.size)
            var clash = false
            for (i in ps.indices) for (j in ps.indices) if (i != j && ps[i].label == ps[j].label) {
                hit[i] = !ps[i].zfs
                clash = clash || hit[i]
            }
            if (!clash) { resolved = true; break }
            for (i in ps.indices) if (hit[i]) ps[i].label = cut(labelFor(ps[i].mount, depth), LABEL_MAX)
            depth++
        }
        if (resolved) return
        // still equal (the same path): the first keeps the label, the others get -2, -3, ... in order
        for (i in ps.indices) {
            val p = ps[i]
            val base = p.label
            var k = 2
            while (labelIn(ps, i, p.label)) { p.label = suffixed(base, k); k++ }
        }
    }

    private fun labelIn(ps: List<Pick>, n: Int, label: String): Boolean {
        for (q in 0 until n) if (ps[q].label == label) return true
        return false
    }

    /** The last `parts` path components joined with '-', sanitised; "/" is root. */
    fun labelFor(mount: String, parts: Int): String {
        if (mount == "/") return "root"
        val trimmed = mount.trimEndSet("/")
        var start = trimmed.length
        var k = 0
        while (k < parts && start > 0) {
            val i = trimmed.lastIndexOf('/', start - 1)
            start = if (i >= 0) i else 0
            k++
        }
        var rest = trimmed.substring(start).trimStartSet("/")
        val tb = StringBuilder()
        while (rest.isNotEmpty() && tb.length < LABEL_MAX) {
            val e0 = rest.indexOf('/')
            val e = if (e0 < 0) rest.length else e0
            if (tb.isNotEmpty() && tb.length < LABEL_MAX) tb.append('-')
            val l = minOf(e, LABEL_MAX - tb.length)
            tb.append(rest, 0, l)
            rest = if (e < rest.length) rest.substring(e + 1) else ""
        }
        return sanitize(tb.toString())
    }

    fun sanitize(s: String): String {
        val sb = StringBuilder()
        for (ch in s) {
            if (sb.length == LABEL_MAX) break
            sb.append(if (ch in 'a'..'z' || ch in 'A'..'Z' || ch in '0'..'9' || ch == '-' || ch == '_') ch else '_')
        }
        return if (sb.isEmpty()) "fs" else sb.toString()
    }

    // ------------------------------------------------------------ Linux

    private val linuxTypes = setOf(
        "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "bcachefs", "zfs", "ntfs3", "ntfs", "exfat", "fuseblk", "vfat", "jfs", "reiserfs",
    )

    /** statfs figures: block size, and blocks total / free / available to users. */
    class StatFs(val bsize: Long, val blocks: Long, val bfree: Long, val bavail: Long)

    private fun octal3(s: String, a: Int): Int? {
        // std.fmt.parseInt(u8, s[a..a+3], 8): optional '+', digits, '_' between digits
        var i = a
        val end = a + 3
        if (s[i] == '+') i++
        if (i == end) return null
        val st = i
        var v = 0
        while (i < end) {
            val c = s[i]
            if (c == '_' && i > st && i + 1 < end && s[i + 1] != '_') { i++; continue }
            if (c !in '0'..'7') return null
            v = v * 8 + (c - '0')
            if (v > 255) return null
            i++
        }
        return v
    }

    /** Undo the octal escapes /proc/self/mounts uses for space, tab, \n and \\. Null if the path does not fit in `cap` bytes. */
    fun unescape(s: String, cap: Int = PATH_MAX): String? {
        val sb = StringBuilder()
        var i = 0
        while (i < s.length) {
            if (sb.length == cap) return null
            if (s[i] == '\\' && i + 3 < s.length) {
                val v = octal3(s, i + 1)
                if (v != null) {
                    sb.append(v.toChar())
                    i += 4
                    continue
                }
            }
            sb.append(s[i])
            i++
        }
        return sb.toString()
    }

    private fun listLinux(): List<Mnt> {
        // the mount table can be large (containers, snaps): read it whole
        val text = readText("/proc/self/mounts", 64L shl 20) ?: return emptyList()
        return parseMounts(text, ::linuxStatfs)
    }

    private fun linuxStatfs(path: String): StatFs? {
        val st = Os.statvfs(path) ?: return null
        return StatFs(st.frsize, st.blocks, st.bfree, st.bavail)
    }

    /** The filesystems of a /proc/self/mounts text, measured with `statfs`. */
    fun parseMounts(text: String, statfs: (String) -> StatFs?): List<Mnt> {
        val out = ArrayList<Mnt>()
        for (line in text.split('\n')) {
            if (out.size == MAX_MOUNTS) break
            val it = line.split(' ').filter { it.isNotEmpty() }
            if (it.size < 3) continue
            val dev = it[0]
            val mntEsc = it[1]
            val ty = it[2]
            if (mntEsc == "/boot" || mntEsc == "/efi" || mntEsc.startsWith("/boot/")) continue
            if (ty !in linuxTypes) continue
            // a path too long to keep is skipped: cut, statfs would measure another directory
            val mnt = unescape(mntEsc) ?: continue
            val st = statfs(mnt) ?: continue
            val bs = st.bsize
            val isZfs = ty == "zfs"
            val pool = if (isZfs) { val k = dev.indexOf('/'); if (k >= 0) dev.substring(0, k) else dev } else dev
            if (pool.length > PATH_MAX) continue
            val key = cut(if (isZfs) pool else dev, PATH_MAX)
            out.add(Mnt(key, cut(mnt, PATH_MAX), if (isZfs) key else null, st.blocks * bs, st.bavail * bs, usatSub(st.blocks, st.bfree) * bs))
        }
        return out
    }

    /**
     * Block devices (as in the `d.<d>` series) under a filesystem: partitions
     * map to their disk, device-mapper/md devices to their slaves, and a ZFS
     * pool to the disks whose udev record says zfs_member with the pool label.
     */
    fun linuxDevs(key: String, isZfs: Boolean): String {
        val out = StringBuilder()
        if (isZfs) {
            val names = Os.listDir("/sys/class/block") ?: return ""
            for (name in names) {
                val dev = readSmall("/sys/class/block/$name/dev", 32) ?: continue
                // a udev record lists every symlink: it can pass 4 KiB
                val text = readText("/run/udev/data/b${dev.trimSet(" \n")}", 1L shl 20) ?: continue
                if (!zfsMemberOf(text, key)) continue
                addDisk(out, name)
            }
            return out.toString()
        }
        if (!key.startsWith("/dev/")) return ""
        if (key.length >= 255) return ""
        val rs = Os.realpath(key) ?: return ""
        leaves(out, rs.substring(rs.lastIndexOf('/') + 1), 0)
        return out.toString()
    }

    private fun leaves(out: StringBuilder, name: String, depth: Int) {
        if (depth > 4) return
        var any = false
        Os.listDir("/sys/class/block/$name/slaves")?.let { list ->
            for (sl in list) {
                any = true
                if (sl.length > 64) continue
                leaves(out, sl, depth + 1)
            }
        }
        if (!any) addDisk(out, name)
    }

    /** Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool `pool`. */
    fun zfsMemberOf(text: String, pool: String): Boolean {
        var typeOk = false
        var labelOk = false
        for (line in text.split('\n')) {
            if (line == "E:ID_FS_TYPE=zfs_member") typeOk = true
            if (line.startsWith("E:ID_FS_LABEL=") && line.substring(14) == pool) labelOk = true
        }
        return typeOk && labelOk
    }

    /** Append the whole disk of block device `name` (a partition's parent). */
    private fun addDisk(out: StringBuilder, name: String) {
        var disk = name
        if (Os.exists("/sys/class/block/$name/partition")) {
            val l = Os.readlink("/sys/class/block/$name")
            if (l != null && l.isNotEmpty()) {
                val t = cut(l, 512)
                val last = t.lastIndexOf('/')
                if (last < 0) return
                val prev = t.lastIndexOf('/', last - 1)
                if (prev < 0 || last == 0) return
                disk = t.substring(prev + 1, last)
            }
        }
        appendDisk(out, disk)
    }

    /** Add `disk` to the comma-separated list unless it is there (or the list is full: PATH_MAX bytes). */
    fun appendDisk(out: StringBuilder, disk: String) {
        for (x in out.toString().split(',')) if (x == disk) return
        val sep = if (out.isNotEmpty()) 1 else 0
        if (disk.isEmpty() || out.length + sep + disk.length > PATH_MAX) return
        if (sep == 1) out.append(',')
        out.append(disk)
    }

    // ------------------------------------------------------------ macOS

    private const val MNT_LOCAL = 0x1000L
    private const val MNT_DONTBROWSE = 0x100000L

    private fun cstrAt(b: ByteArray, off: Int, max: Int): String {
        var n = 0
        while (n < max && b[off + n].toInt() != 0) n++
        return bs(b, off, n)
    }

    /** One struct statfs (64-bit inode layout, 2168 bytes) to a Mnt, or null when it is not listed. */
    fun macMnt(st: ByteArray): Mnt? {
        if (st.size < 2168) return null
        val flags = rdU32(st, 64)
        if (flags and MNT_LOCAL == 0L) return null
        val mnt = cstrAt(st, 88, 1024)
        val from = cstrAt(st, 1112, 1024)
        val ty = cstrAt(st, 72, 16)
        if (ty == "devfs" || ty == "autofs") return null
        // the sealed system volume and its siblings live under /System/Volumes;
        // "/" stands for the whole boot container.
        if (mnt.startsWith("/System/Volumes/")) return null
        if (flags and MNT_DONTBROWSE != 0L && mnt != "/") return null
        if (!from.startsWith("/dev/disk")) return null
        // APFS container identity: /dev/diskNsM[sK] -> diskN
        val dn = from.substring(5)
        var e = 4
        while (e < dn.length && dn[e] in '0'..'9') e++
        val key = if (ty == "apfs") dn.substring(0, e) else dn
        val bsz = rdU32(st, 0)
        val blocks = rdI64(st, 8)
        val bfree = rdI64(st, 16)
        val bavail = rdI64(st, 24)
        return Mnt(key, mnt, null, blocks * bsz, bavail * bsz, usatSub(blocks, bfree) * bsz)
    }

    private fun listMac(): List<Mnt> {
        val out = ArrayList<Mnt>()
        for (st in Darwin.getfsstat()) {
            if (out.size == MAX_MOUNTS) break
            out.add(macMnt(st) ?: continue)
        }
        return out
    }

    private fun listWin(): List<Mnt> {
        val out = ArrayList<Mnt>()
        for (d in WinApi.fixedDrives()) {
            if (out.size == MAX_MOUNTS) break
            val low = d.letter.lowercaseChar()
            val key = "$low:"
            val mount = "${d.letter.uppercaseChar()}:\\"
            out.add(Mnt(key, mount, null, d.total, d.avail, usatSub(d.total, d.free)))
        }
        return out
    }

    private fun list(): List<Mnt> = when {
        Os.isLinux -> listLinux()
        Os.isMacos -> listMac()
        Os.isWindows -> listWin()
        else -> emptyList()
    }
}

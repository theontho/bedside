package vitals

import kotlin.test.*

class FsTest {
    private fun m(key: String, mount: String) = Fs.Mnt(key, mount, null, 2L shl 30, 1L shl 30, 1L shl 30)

    @Test fun labels() {
        assertEquals("root", Fs.labelFor("/", 1))
        assertEquals("models", Fs.labelFor("/mnt/models", 1))
        assertEquals("My_Disk", Fs.labelFor("/Volumes/My Disk", 1))
        assertEquals("a-data", Fs.labelFor("/mnt/a/data", 2))
        assertEquals("mnt-a-data", Fs.labelFor("/mnt/a/data", 5))
        assertEquals("/mnt/a b", Fs.unescape("/mnt/a\\040b"))
    }

    @Test fun sameLastComponent() {
        val p = Fs.pickAll(listOf(m("/dev/sda1", "/mnt/a/data"), m("/dev/sdb1", "/mnt/b/data"), m("/dev/sdc1", "/srv/models"), m("/dev/sdd1", "/x/data"), m("/dev/sde1", "/y/data")), 8)
        assertEquals(listOf("a-data", "b-data", "models", "x-data", "y-data"), p.map { it.label })
    }

    @Test fun diskListsHoldManyDisks() {
        val s = StringBuilder()
        for (i in 0 until 40) Fs.appendDisk(s, "nvme${i}n1")
        Fs.appendDisk(s, "nvme3n1")
        assertEquals(40, s.toString().split(',').size)
        assertTrue(s.endsWith(",nvme39n1"))
    }

    @Test fun udevRecords() {
        val rec = StringBuilder()
        for (i in 0 until 120) rec.append("S:disk/by-id/wwn-0x5000c500${i.toString().padStart(8, '0')}-part1\n")
        rec.append("E:ID_FS_TYPE=zfs_member\n")
        val pool = "p".repeat(200)
        rec.append("E:ID_FS_LABEL=$pool\n")
        assertTrue(rec.length > 4096)
        assertTrue(Fs.zfsMemberOf(rec.toString(), pool))
        assertFalse(Fs.zfsMemberOf(rec.toString(), "p"))
        assertFalse(Fs.zfsMemberOf("E:ID_FS_LABEL=tank\n", "tank"))
        assertTrue(Fs.zfsMemberOf("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank"))
    }

    @Test fun longMountsSkipped() {
        val text = StringBuilder()
        text.append("/dev/nvme0n1p2 / ext4 rw 0 0\n")
        text.append("proc /proc proc rw 0 0\n")
        text.append("/dev/sda1 /mnt/").append("x".repeat(1100)).append(" xfs rw 0 0\n")
        text.append("/dev/sdb1 /mnt/a\\040b").append("y".repeat(1020 - "/mnt/a b".length)).append(" ext4 rw 0 0\n")
        text.append("tank/home /home zfs rw 0 0\n")
        val seen = ArrayList<String>()
        val r = Fs.parseMounts(text.toString()) { p -> seen.add(p); Fs.StatFs(4096, 1L shl 20, 1L shl 19, 1L shl 19) }
        assertEquals(3, r.size)
        assertEquals(3, seen.size)
        assertEquals("/", r[0].mount)
        assertEquals(1020, r[1].mount.length)
        assertTrue(r[1].mount.startsWith("/mnt/a b"))
        assertEquals("tank", r[2].key)
        assertEquals("tank", r[2].zfsPool)
        for (l in seen) assertTrue(l.length < 1100)
    }

    @Test fun suffixes() {
        val long = "L".repeat(Fs.LABEL_MAX)
        val sfx = Fs.suffixed(long, 2)
        assertEquals(Fs.LABEL_MAX, sfx.length)
        assertTrue(sfx.endsWith("L-2"))
        assertEquals("data-12", Fs.suffixed("data", 12))
        val path = "/" + "m".repeat(79)
        val p = Fs.pickAll(listOf(m("/dev/sda1", path), m("/dev/sdb1", path)), 4)
        assertEquals(2, p.size)
        assertNotEquals(p[0].label, p[1].label)
        assertTrue(p[1].label.endsWith("-2"))
        val q = Fs.pickAll(listOf(m("/dev/sda1", "/data"), m("/dev/sdb1", "/data"), m("/dev/sdc1", "/data"), m("/dev/sdd1", "/data")), 4)
        assertEquals(listOf("data", "data-2", "data-3", "data-4"), q.map { it.label })
    }

    @Test fun macStatfsDecode() {
        val st = ByteArray(2168)
        fun put32(o: Int, v: Long) { for (k in 0 until 4) st[o + k] = (v shr (8 * k)).toByte() }
        fun put64(o: Int, v: Long) { for (k in 0 until 8) st[o + k] = (v shr (8 * k)).toByte() }
        fun putS(o: Int, s: String) { for (i in s.indices) st[o + i] = s[i].code.toByte() }
        put32(0, 4096); put64(8, 1L shl 20); put64(16, 1L shl 19); put64(24, 1L shl 18)
        put32(64, 0x1000)
        putS(72, "apfs"); putS(88, "/Volumes/Data"); putS(1112, "/dev/disk3s5")
        val m = Fs.macMnt(st)!!
        assertEquals("disk3", m.key)
        assertEquals("/Volumes/Data", m.mount)
        assertEquals(4096L shl 20, m.size)
        assertEquals(4096L shl 18, m.avail)
        put32(64, 0)
        assertNull(Fs.macMnt(st))
    }

    @Test fun liveFsListsRoot() {
        val reg = Registry()
        val f = Fs.Fs()
        val s = Sample()
        s.reset(0, 0)
        f.sample(reg, s, 1)
        val b = Buf()
        f.info(b)
        if (Os.isLinux) assertTrue(b.toBstr().contains("fs.root=/\n"), b.toBstr())
    }
}

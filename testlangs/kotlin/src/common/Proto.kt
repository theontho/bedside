package vitals

// proto.zig: the daemon wire protocol (docs/PROTOCOL.md). Frame: u32 LE
// length N, then N bytes: u8 type, payload. Strings: u16 LE length + bytes.

object Proto {
    const val MAX_FRAME: Long = 16L shl 20
    const val VERSION = 1
    const val PORT_DEFAULT = 7788
    const val NONE: Int = Int.MIN_VALUE

    // requests
    const val REQ_INFO = 'i'.code
    const val REQ_SUBSCRIBE = 's'.code
    const val REQ_QUERY = 'q'.code
    const val REQ_JOBS = 'j'.code
    const val REQ_JOB_SERIES = 'k'.code
    const val REQ_PROCS = 'p'.code
    const val REQ_SENSORS = 'n'.code

    // responses
    const val RESP_INFO = 'I'.code
    const val RESP_DIRECTORY = 'D'.code
    const val RESP_LIVE = 'L'.code
    const val RESP_RESULT = 'R'.code
    const val RESP_JOBS = 'J'.code
    const val RESP_PROCS = 'P'.code
    const val RESP_SENSORS = 'N'.code
    const val RESP_ERR = 'E'.code

    /** Start a frame of type `ty` in `b`; returns the offset to pass to `end`. */
    fun begin(b: Buf, ty: Int): Int {
        val at = b.len
        b.i32(0)
        b.byte(ty)
        return at
    }

    fun end(b: Buf, at: Int) = b.putI32At(at, b.len - at - 4)

    fun str16(b: Buf, s: String) {
        val n = minOf(s.length, 65535)
        b.u16(n)
        b.str(if (n == s.length) s else s.substring(0, n))
    }

    fun readStr16(r: Reader): String = r.str16()

    fun clamp32(v: Long): Int = v.coerceIn(Int.MIN_VALUE.toLong() + 1, Int.MAX_VALUE.toLong()).toInt()

    /** Encode a query result ('R'). */
    fun encodeResult(b: Buf, res: QResult) {
        val at = begin(b, RESP_RESULT)
        b.i64(res.start)
        b.u32(res.step)
        b.u32(res.nb.toLong())
        str16(b, res.tier)
        b.u16(res.series.size)
        for (s in res.series) {
            str16(b, s.name)
            b.u32(if (s.scale == 0L) 1 else s.scale)
            for (i in 0 until res.nb) {
                if (s.n[i] == 0L) {
                    b.i32(0); b.i32(NONE); b.i32(NONE); b.i32(NONE)
                } else {
                    b.i32(minOf(s.n[i], Int.MAX_VALUE.toLong()).toInt())
                    b.i32(clamp32(s.min[i]))
                    b.i32(clamp32(satI64(zround(s.avgOrNaN(i)))))
                    b.i32(clamp32(s.max[i]))
                }
            }
        }
        end(b, at)
    }

    /** A decoded 'R' series: values are scaled integers, NONE where n == 0. Bucket i is (n[i], min[i], avg[i], max[i]). */
    class RSeries(val name: String, val scale: Long, nb: Int) {
        val n = IntArray(nb)
        val min = IntArray(nb)
        val avg = IntArray(nb)
        val max = IntArray(nb)
    }

    class RFrame(val start: Long, val step: Long, val nb: Long, val tier: String, val series: Array<RSeries>) {
        fun find(name: String): RSeries? = series.firstOrNull { it.name == name }
    }

    /** Decode an 'R' payload (after the type byte). VErr("Corrupt") on any inconsistency. */
    fun decodeResult(payload: ByteArray, off: Int = 0, end: Int = payload.size): RFrame {
        val r = Reader(payload, off, end)
        val start = r.i64()
        val step = r.u32()
        val nb = r.u32()
        val tier = r.str16()
        val ns = r.u16()
        val list = ArrayList<RSeries>(ns)
        for (k in 0 until ns) {
            val name = r.str16()
            val scale = r.u32()
            if (nb * 16 > r.rest()) verr("Corrupt")
            val s = RSeries(name, scale, nb.toInt())
            for (i in 0 until nb.toInt()) {
                s.n[i] = r.i32(); s.min[i] = r.i32(); s.avg[i] = r.i32(); s.max[i] = r.i32()
            }
            list.add(s)
        }
        return RFrame(start, step, nb, tier, list.toTypedArray())
    }

    fun encodeQuery(b: Buf, start: Long, stop: Long, step: Long, names: List<String>) {
        val at = begin(b, REQ_QUERY)
        b.i64(start)
        b.i64(stop)
        b.u32(step)
        b.u16(names.size)
        for (n in names) str16(b, n)
        end(b, at)
    }

    /**
     * Validate a client's query before any arithmetic on it (VErr BadRange or
     * TooLarge): extreme times must not overflow and the answer must fit in
     * one frame. The CLI applies the same rule to its own reads.
     */
    fun checkQuery(start: Long, stop: Long, step: Long, names: List<String>) {
        if (!saneTime(start) || !saneTime(stop) || stop <= start) verr("BadRange")
        val span = stop - start
        val st = maxOf(step, 1)
        if (span / st > 200_000) verr("BadRange")
        val nb = (span + st - 1) / st
        var size = 1L + 8 + 4 + 4 + 2 + 3 + 2
        for (nm in names) size += 2 + nm.length + 4 + nb * 16
        if (size > MAX_FRAME) verr("TooLarge")
    }

    // ------------------------------------------------------------ connections

    fun isUnixPath(path: String): Boolean =
        path.isNotEmpty() && (
            path[0] == '/' || path[0] == '.' || path[0] == '\\' ||
                (path.length >= 3 && path[1] == ':' && (path[2] == '/' || path[2] == '\\'))
            )

    /** Connect to "unix:/path", "/path", "./path", "C:\path" or "host:port" (default port 7788). VErr Resolve/Connect/NameTooLong. */
    fun connect(addr: String): Sock {
        var path = addr
        if (addr.startsWith("unix:")) path = addr.substring(5)
        if (isUnixPath(path)) return Net.connectUnix(path)
        var host = addr
        var port = "7788"
        val colon = addr.lastIndexOf(':')
        if (colon >= 0) {
            host = addr.substring(0, colon)
            port = addr.substring(colon + 1)
        }
        host = host.trimSet("[]")
        if (host.length >= 255) verr("NameTooLong")
        if (port.length >= 15) verr("NameTooLong")
        val addrs = Net.resolve(host, port) ?: verr("Resolve")
        for (a in addrs) {
            val s = Net.connectTimeout(a, 3000) ?: continue
            return s
        }
        verr("Connect")
    }

    class Frame(val ty: Int, val buf: ByteArray, val off: Int, val len: Int) {
        fun payload(): ByteArray = buf.copyOfRange(off, off + len)
        fun reader(): Reader = Reader(buf, off, off + len)
    }

    /** A client connection with a frame reader (the TUI and the CLI). */
    class Conn(val sock: Sock) {
        var inb = ByteArray(65536)
        var inLen = 0
        var start = 0
        /** A write failed (EPIPE: the daemon closed first). */
        var broken = false

        fun close() = sock.close()

        /** Write all of `data` (blocking); marks the connection broken and throws VErr on failure. */
        fun send(data: ByteArray, off: Int = 0, len: Int = data.size - off) {
            try { sock.writeAll(data, off, len) } catch (e: VErr) {
                broken = true
                throw e
            }
        }

        fun send(b: Buf) = send(b.a, 0, b.len)

        /** The next complete frame already buffered, or null. VErr("Corrupt") for a bad length. The frame stays valid until the next fill. */
        fun poll(): Frame? {
            val avail = inLen - start
            if (avail < 4) return null
            val n = rdU32(inb, start)
            if (n == 0L || n > MAX_FRAME) verr("Corrupt")
            if (avail < 4 + n) return null
            val f = Frame(inb[start + 4].toInt() and 0xff, inb, start + 5, (n - 1).toInt())
            start += 4 + n.toInt()
            return f
        }

        /** Read more bytes (call when poll returned null): false at end of file. VErr Timeout/Interrupted. */
        fun fill(timeoutMs: Int): Boolean {
            if (start > 0) {
                inb.copyInto(inb, 0, start, inLen)
                inLen -= start
                start = 0
            }
            val pr = Net.poll(listOf(PollReq(sock, Ev.IN)), timeoutMs)
            if (pr == 0) verr("Timeout")
            if (pr < 0) verr("Interrupted")
            if (inb.size - inLen < 65536) inb = inb.copyOf(maxOf(inb.size * 2, inLen + 65536))
            val k = sock.read(inb, inLen, inb.size - inLen)
            if (k == AGAIN) return true
            if (k <= 0) return false
            inLen += k
            return true
        }

        /** Wait for a frame of type `want` (skipping others), returning a copy of its payload. VErr ServerError/Closed. */
        fun await(want: Int, timeoutMs: Int): ByteArray {
            while (true) {
                while (true) {
                    val f = poll() ?: break
                    if (f.ty == want) return f.payload()
                    if (f.ty == RESP_ERR) {
                        eprint("vitals: server error: ${bs(f.buf, f.off, f.len)}\n")
                        verr("ServerError")
                    }
                }
                if (!fill(timeoutMs)) verr("Closed")
            }
        }
    }
}

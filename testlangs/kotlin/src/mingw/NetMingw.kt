package vitals

import kotlinx.cinterop.*

interface HasWinSock { val sock: Long }

class WSock(override var sock: Long, override var connecting: Boolean = false) : Sock, HasWinSock {
    override fun read(b: ByteArray, off: Int, len: Int): Int {
        if (sock < 0) return FAIL
        if (len == 0) return AGAIN
        return b.usePinned { vsys_win.vsys_win_sock_read(sock, it.addressOf(off), len) }
    }

    override fun write(b: ByteArray, off: Int, len: Int): Int {
        if (sock < 0) return FAIL
        if (len == 0) return 0
        return b.usePinned { vsys_win.vsys_win_sock_write(sock, it.addressOf(off), len) }
    }

    override fun setNonblocking(on: Boolean) {
        if (sock >= 0) vsys_win.vsys_win_sock_nonblock(sock, if (on) 1 else 0)
    }

    override fun finishConnect(): Boolean {
        connecting = false
        return sock >= 0 && vsys_win.vsys_win_finish_connect(sock) != 0
    }

    override fun setTimeouts(ms: Int) {
        if (sock >= 0) vsys_win.vsys_win_sock_timeouts(sock, ms)
    }

    override fun close() {
        if (sock >= 0) vsys_win.vsys_win_sock_close(sock)
        sock = -1L
    }

    override val isClosed: Boolean get() = sock < 0
}

class WListener(override var sock: Long) : Listener, HasWinSock {
    override fun accept(): Sock? {
        val c = vsys_win.vsys_win_accept(sock)
        return if (c < 0) null else WSock(c)
    }

    override fun port(): Int = vsys_win.vsys_win_sock_port(sock)

    override fun close() {
        if (sock >= 0) vsys_win.vsys_win_sock_close(sock)
        sock = -1L
    }
}

class WAddr(val family: Int, val bytes: ByteArray) : SockAddr

actual object Net {
    private fun sockErr(r: Long): Nothing = throw VErr(
        when (r) {
            -1L -> "Socket"
            -2L -> "Bind"
            -3L -> "NameTooLong"
            -4L -> "Listen"
            -5L -> "Resolve"
            else -> "Sys"
        },
    )

    actual fun listenUnix(path: String, backlog: Int): Listener {
        val s = path.withCzW { vsys_win.vsys_win_listen_unix(it, backlog) }
        if (s < 0) sockErr(s)
        return WListener(s)
    }

    actual fun listenTcp(host: String, port: String, backlog: Int): Listener {
        val s = host.withCzW { h -> port.withCzW { p -> vsys_win.vsys_win_listen_tcp(h, p, backlog) } }
        if (s < 0) sockErr(s)
        return WListener(s)
    }

    actual fun connectUnix(path: String): Sock {
        val s = path.withCzW { vsys_win.vsys_win_connect_unix(it) }
        if (s == -3L) throw VErr("NameTooLong")
        if (s < 0) throw VErr("Connect")
        return WSock(s)
    }

    actual fun resolve(host: String, port: String): List<SockAddr>? {
        val maxN = 16
        val fams = IntArray(maxN)
        val lens = IntArray(maxN)
        val addrs = UByteArray(maxN * 128)
        val n = host.withCzW { h ->
            port.withCzW { p ->
                fams.usePinned { fp ->
                    addrs.usePinned { ap ->
                        lens.usePinned { lp ->
                            vsys_win.vsys_win_resolve(h, p, fp.addressOf(0), ap.addressOf(0), lp.addressOf(0), maxN)
                        }
                    }
                }
            }
        }
        if (n <= 0) return null
        val out = ArrayList<SockAddr>(n)
        for (i in 0 until n) {
            val l = lens[i]
            val b = ByteArray(l) { addrs[i * 128 + it].toByte() }
            out.add(WAddr(fams[i], b))
        }
        return out
    }

    actual fun connectStart(addr: SockAddr): Sock? {
        val a = addr as WAddr
        val connOut = IntArray(1)
        val ub = UByteArray(a.bytes.size) { a.bytes[it].toUByte() }
        val s = ub.usePinned { ap ->
            connOut.usePinned { cp ->
                vsys_win.vsys_win_connect_start(a.family, ap.addressOf(0), ub.size, cp.addressOf(0))
            }
        }
        if (s < 0) return null
        return WSock(s, connecting = connOut[0] != 0)
    }

    actual fun connectTimeout(addr: SockAddr, ms: Int): Sock? {
        val s = connectStart(addr) ?: return null
        if (s.connecting) {
            val n = poll(listOf(PollReq(s, Ev.OUT)), ms)
            if (n <= 0 || !s.finishConnect()) { s.close(); return null }
        }
        s.setNonblocking(false)
        return s
    }

    actual fun socketPair(): Array<Sock> {
        val out = LongArray(2)
        val r = out.usePinned { vsys_win.vsys_win_socketpair(it.addressOf(0)) }
        if (r != 0) throw VErr("Sys")
        return arrayOf(WSock(out[0]), WSock(out[1]))
    }

    actual fun pipe(): Array<Sock> = socketPair()

    private val stdinLock = VLock()
    private var stdinSock: Sock? = null
    actual fun stdin(): Sock {
        stdinLock.lock()
        try {
            stdinSock?.let { return it }
            val pair = socketPair()
            pair[0].setNonblocking(true)
            val sink = pair[1]
            startThread("stdin") {
                val b = ByteArray(4096)
                try {
                    while (true) {
                        val n = b.usePinned { vsys_win.vsys_win_read_stdin(it.addressOf(0), b.size) }
                        if (n <= 0) break
                        var off = 0
                        while (off < n) {
                            val w = sink.write(b, off, n - off)
                            if (w == AGAIN) {
                                Os.sleepMs(1)
                                continue
                            }
                            if (w <= 0) return@startThread
                            off += w
                        }
                    }
                } catch (_: Throwable) {
                } finally {
                    sink.close()
                }
            }
            stdinSock = pair[0]
            return pair[0]
        } finally {
            stdinLock.unlock()
        }
    }

    // WSAPoll event flags: POLLRDNORM=0x0100, POLLWRNORM=0x0010, POLLERR=0x0001, POLLHUP=0x0002
    actual fun poll(reqs: List<PollReq>, timeoutMs: Int): Int {
        if (reqs.isEmpty()) {
            if (timeoutMs > 0) Os.sleepMs(timeoutMs.toLong())
            return 0
        }
        val n = reqs.size
        val fds = LongArray(n)
        val evs = ShortArray(n)
        val revs = ShortArray(n)
        for (i in 0 until n) {
            val r = reqs[i]
            r.revents = 0
            fds[i] = (r.h as HasWinSock).sock
            var e = 0
            if (r.events and Ev.IN != 0) e = e or 0x0100
            if (r.events and Ev.OUT != 0) e = e or 0x0010
            evs[i] = e.toShort()
        }
        val ret = fds.usePinned { fp ->
            evs.usePinned { ep ->
                revs.usePinned { rp ->
                    vsys_win.vsys_win_poll(fp.addressOf(0), ep.addressOf(0), rp.addressOf(0), n, timeoutMs)
                }
            }
        }
        if (ret < 0) return -1
        var ready = 0
        for (i in 0 until n) {
            val rv = revs[i].toInt() and 0xffff
            var out = 0
            if (rv and 0x0100 != 0) out = out or Ev.IN
            if (rv and 0x0010 != 0) out = out or Ev.OUT
            if (rv and 0x0001 != 0) out = out or Ev.ERR
            if (rv and 0x0002 != 0) out = out or Ev.HUP
            reqs[i].revents = out
            if (out != 0) ready++
        }
        return ready
    }
}

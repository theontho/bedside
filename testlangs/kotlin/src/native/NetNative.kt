package vitals

import kotlinx.cinterop.*
import platform.posix.*

// Net for Kotlin/Native: fds, poll(2), getaddrinfo.

interface HasFd { val fd: Int }

class NSock(override var fd: Int, override var connecting: Boolean = false) : Sock, HasFd {
    override fun read(b: ByteArray, off: Int, len: Int): Int {
        if (fd < 0) return FAIL
        if (len == 0) return AGAIN
        while (true) {
            val r = b.usePinned { platform.posix.read(fd, it.addressOf(off), len.convert()) }
            if (r < 0) {
                val e = errno
                if (e == EINTR) continue
                return if (e == EAGAIN || e == EWOULDBLOCK) AGAIN else FAIL
            }
            return r.toInt()
        }
    }

    override fun write(b: ByteArray, off: Int, len: Int): Int {
        if (fd < 0) return FAIL
        if (len == 0) return 0
        while (true) {
            val r = b.usePinned { platform.posix.write(fd, it.addressOf(off), len.convert()) }
            if (r < 0) {
                val e = errno
                if (e == EINTR) continue
                return if (e == EAGAIN || e == EWOULDBLOCK) AGAIN else FAIL
            }
            return r.toInt()
        }
    }

    override fun setNonblocking(on: Boolean) = setNonblock(fd, on)

    override fun finishConnect(): Boolean {
        connecting = false
        val err = memScoped {
            val e = alloc<IntVar>()
            val l = alloc<socklen_tVar>()
            l.value = 4u
            getsockopt(fd, SOL_SOCKET, SO_ERROR, e.ptr, l.ptr)
            e.value
        }
        return err == 0
    }

    override fun setTimeouts(ms: Int) {
        memScoped {
            val tv = alloc<timeval>()
            tv.tv_sec = (ms / 1000).convert()
            tv.tv_usec = ((ms % 1000) * 1000).convert()
            setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, tv.ptr, sizeOf<timeval>().convert())
            setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, tv.ptr, sizeOf<timeval>().convert())
        }
    }

    override fun close() {
        if (fd >= 0) platform.posix.close(fd)
        fd = -1
    }

    override val isClosed: Boolean get() = fd < 0
}

class NListener(override var fd: Int) : Listener, HasFd {
    override fun accept(): Sock? {
        while (true) {
            val c = platform.posix.accept(fd, null, null)
            if (c < 0) {
                if (errno == EINTR) continue
                return null
            }
            fcntl(c, F_SETFD, FD_CLOEXEC)
            return NSock(c)
        }
    }

    override fun port(): Int = memScoped {
        val sa = allocArray<ByteVar>(128)
        val l = alloc<socklen_tVar>()
        l.value = 128u
        getsockname(fd, sa.reinterpret(), l.ptr)
        ((sa[2].toInt() and 0xff) shl 8) or (sa[3].toInt() and 0xff)
    }

    override fun close() {
        if (fd >= 0) platform.posix.close(fd)
        fd = -1
    }
}

class NAddr(val family: Int, val bytes: ByteArray) : SockAddr

fun setNonblock(fd: Int, on: Boolean) {
    val fl = fcntl(fd, F_GETFL)
    fcntl(fd, F_SETFL, if (on) fl or O_NONBLOCK else fl and O_NONBLOCK.inv())
}

/** sockaddr_un bytes: the path starts at offset 2 on both systems (BSD: len, family; Linux: u16 family). */
private fun unixAddr(path: String): ByteArray {
    val size = if (Os.isMacos) 106 else 110
    if (path.length >= size - 2) throw VErr("NameTooLong")
    val b = ByteArray(size)
    if (Os.isMacos) b[1] = AF_UNIX.toByte() else b[0] = AF_UNIX.toByte()
    for (i in path.indices) b[2 + i] = path[i].code.toByte()
    return b
}

actual object Net {
    actual fun listenUnix(path: String, backlog: Int): Listener {
        val sa = unixAddr(path)
        val fd = socket(AF_UNIX, SOCK_STREAM, 0)
        if (fd < 0) throw VErr("Socket")
        val ok = sa.usePinned { bind(fd, it.addressOf(0).reinterpret(), sa.size.convert()) } == 0
        if (!ok) { close(fd); throw VErr("Bind") }
        Os.chmod(path, 0x180)
        if (listen(fd, backlog) != 0) { close(fd); throw VErr("Listen") }
        fcntl(fd, F_SETFD, FD_CLOEXEC)
        setNonblock(fd, true)
        return NListener(fd)
    }

    actual fun listenTcp(host: String, port: String, backlog: Int): Listener {
        val addrs = getaddrinfo(host, port, true) ?: throw VErr("Resolve")
        val a = addrs.firstOrNull() ?: throw VErr("Resolve")
        val fd = socket(a.family, SOCK_STREAM, 0)
        if (fd < 0) throw VErr("Socket")
        memScoped {
            val one = alloc<IntVar>()
            one.value = 1
            setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, one.ptr, 4u)
        }
        val ok = a.bytes.usePinned { bind(fd, it.addressOf(0).reinterpret(), a.bytes.size.convert()) } == 0
        if (!ok) { close(fd); throw VErr("Bind") }
        if (listen(fd, backlog) != 0) { close(fd); throw VErr("Listen") }
        fcntl(fd, F_SETFD, FD_CLOEXEC)
        setNonblock(fd, true)
        return NListener(fd)
    }

    actual fun connectUnix(path: String): Sock {
        val sa = unixAddr(path)
        val fd = socket(AF_UNIX, SOCK_STREAM, 0)
        if (fd < 0) throw VErr("Connect")
        val ok = sa.usePinned { connect(fd, it.addressOf(0).reinterpret(), sa.size.convert()) } == 0
        if (!ok) { close(fd); throw VErr("Connect") }
        fcntl(fd, F_SETFD, FD_CLOEXEC)
        return NSock(fd)
    }

    private fun getaddrinfo(host: String, port: String, passive: Boolean): List<NAddr>? = memScoped {
        val hints = alloc<addrinfo>()
        memset(hints.ptr, 0, sizeOf<addrinfo>().convert())
        hints.ai_socktype = SOCK_STREAM
        if (passive) hints.ai_flags = AI_PASSIVE or AI_NUMERICHOST
        val res = alloc<CPointerVar<addrinfo>>()
        val r = host.withCz { h -> port.withCz { p -> platform.posix.getaddrinfo(h, p, hints.ptr, res.ptr) } }
        if (r != 0) return null
        val out = ArrayList<NAddr>()
        var it = res.value
        while (it != null) {
            val ai = it.pointed
            val sa = ai.ai_addr
            if (sa != null) out.add(NAddr(ai.ai_family, sa.reinterpret<ByteVar>().readBytes(ai.ai_addrlen.toInt())))
            it = ai.ai_next
        }
        freeaddrinfo(res.value)
        out
    }

    actual fun resolve(host: String, port: String): List<SockAddr>? = getaddrinfo(host, port, false)

    actual fun connectStart(addr: SockAddr): Sock? {
        val a = addr as NAddr
        val fd = socket(a.family, SOCK_STREAM, 0)
        if (fd < 0) return null
        fcntl(fd, F_SETFD, FD_CLOEXEC)
        setNonblock(fd, true)
        val r = a.bytes.usePinned { connect(fd, it.addressOf(0).reinterpret(), a.bytes.size.convert()) }
        if (r == 0) return NSock(fd)
        if (errno != EINPROGRESS) { close(fd); return null }
        return NSock(fd, connecting = true)
    }

    actual fun connectTimeout(addr: SockAddr, ms: Int): Sock? {
        val s = connectStart(addr) as NSock? ?: return null
        if (s.connecting) {
            val n = poll(listOf(PollReq(s, Ev.OUT)), ms)
            if (n <= 0 || !s.finishConnect()) { s.close(); return null }
        }
        s.setNonblocking(false)
        return s
    }

    actual fun socketPair(): Array<Sock> = memScoped {
        val fds = allocArray<IntVar>(2)
        if (socketpair(AF_UNIX, SOCK_STREAM, 0, fds) != 0) throw VErr("SocketPair")
        arrayOf(NSock(fds[0]), NSock(fds[1]))
    }

    actual fun pipe(): Array<Sock> = memScoped {
        val fds = allocArray<IntVar>(2)
        if (platform.posix.pipe(fds) != 0) throw VErr("Pipe")
        fcntl(fds[0], F_SETFD, FD_CLOEXEC)
        fcntl(fds[1], F_SETFD, FD_CLOEXEC)
        arrayOf(NSock(fds[0]), NSock(fds[1]))
    }

    private val stdinSock = NSock(0)
    actual fun stdin(): Sock = stdinSock

    actual fun poll(reqs: List<PollReq>, timeoutMs: Int): Int = memScoped {
        val n = reqs.size
        val p = allocArray<pollfd>(maxOf(n, 1))
        for (i in 0 until n) {
            val r = reqs[i]
            p[i].fd = (r.h as HasFd).fd
            var ev = 0
            if (r.events and Ev.IN != 0) ev = ev or POLLIN
            if (r.events and Ev.OUT != 0) ev = ev or POLLOUT
            p[i].events = ev.toShort()
            p[i].revents = 0
        }
        val k = platform.posix.poll(p, n.convert(), timeoutMs)
        for (i in 0 until n) {
            val re = p[i].revents.toInt()
            var o = 0
            if (re and POLLIN != 0) o = o or Ev.IN
            if (re and POLLOUT != 0) o = o or Ev.OUT
            if (re and POLLERR != 0) o = o or Ev.ERR
            if (re and POLLHUP != 0) o = o or Ev.HUP
            if (re and POLLNVAL != 0) o = o or Ev.ERR
            reqs[i].revents = o
        }
        k
    }
}

package vitals

import java.io.FileDescriptor
import java.io.FileInputStream
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.StandardProtocolFamily
import java.net.StandardSocketOptions
import java.net.UnixDomainSocketAddress
import java.nio.ByteBuffer
import java.nio.channels.Pipe
import java.nio.channels.SelectableChannel
import java.nio.channels.SelectionKey
import java.nio.channels.Selector
import java.nio.channels.ServerSocketChannel
import java.nio.channels.SocketChannel
import java.nio.channels.ReadableByteChannel
import java.nio.channels.WritableByteChannel

// Net for the JVM: java.nio channels, always non-blocking (a channel in a
// Selector must be), with blocking use emulated by waiting on a Selector.
// poll() keeps one Selector per thread; channels stay registered and only
// their interest sets change.

interface HasChannel { val ch: SelectableChannel }

class JSock(override val ch: SelectableChannel, override var connecting: Boolean = false) : Sock, HasChannel {
    private var blocking = false
    private var timeoutMs = -1

    init { ch.configureBlocking(false) }

    private fun rawRead(b: ByteArray, off: Int, len: Int): Int {
        val n = try { (ch as ReadableByteChannel).read(ByteBuffer.wrap(b, off, len)) } catch (e: Exception) { return FAIL }
        return when {
            n < 0 -> 0
            n == 0 -> AGAIN
            else -> n
        }
    }

    override fun read(b: ByteArray, off: Int, len: Int): Int {
        if (!ch.isOpen) return FAIL
        if (len == 0) return AGAIN
        val r = rawRead(b, off, len)
        if (r != AGAIN || !blocking) return r
        while (true) {
            val k = Net.poll(listOf(PollReq(this, Ev.IN)), timeoutMs)
            if (k == 0) return FAIL // SO_RCVTIMEO expired: EAGAIN on a blocking socket
            val r2 = rawRead(b, off, len)
            if (r2 != AGAIN) return r2
        }
    }

    override fun write(b: ByteArray, off: Int, len: Int): Int {
        if (!ch.isOpen) return FAIL
        if (len == 0) return 0
        val n = try { (ch as WritableByteChannel).write(ByteBuffer.wrap(b, off, len)) } catch (e: Exception) { return FAIL }
        if (n == 0) {
            if (!blocking) return AGAIN
            val k = Net.poll(listOf(PollReq(this, Ev.OUT)), timeoutMs)
            if (k == 0) return FAIL
            return write(b, off, len)
        }
        return n
    }

    override fun setNonblocking(on: Boolean) { blocking = !on }

    override fun finishConnect(): Boolean {
        connecting = false
        return try { (ch as SocketChannel).finishConnect() } catch (e: Exception) { false }
    }

    override fun setTimeouts(ms: Int) { timeoutMs = if (ms <= 0) -1 else ms }

    override fun close() { try { ch.close() } catch (_: Exception) {} }
    override val isClosed: Boolean get() = !ch.isOpen
}

class JListener(override val ch: ServerSocketChannel, val path: String?) : Listener, HasChannel {
    init { ch.configureBlocking(false) }
    override fun accept(): Sock? = try { ch.accept()?.let { JSock(it) } } catch (e: Exception) { null }
    override fun port(): Int = (ch.localAddress as? InetSocketAddress)?.port ?: 0
    override fun close() { try { ch.close() } catch (_: Exception) {} }
}

class JAddr(val a: InetSocketAddress) : SockAddr

actual object Net {
    private fun unixMax(): Int = if (Os.isMacos) 104 else 108

    actual fun listenUnix(path: String, backlog: Int): Listener {
        if (path.length >= unixMax()) throw VErr("NameTooLong")
        val ch = try { ServerSocketChannel.open(StandardProtocolFamily.UNIX) } catch (e: Exception) { throw VErr("Socket") }
        try { ch.bind(UnixDomainSocketAddress.of(jpath(path)), backlog) } catch (e: Exception) { ch.close(); throw VErr("Bind") }
        Os.chmod(path, 0x180)
        return JListener(ch, path)
    }

    private fun numericHost(h: String): InetAddress? = try { InetAddress.ofLiteral(h) } catch (e: Exception) { null }

    actual fun listenTcp(host: String, port: String, backlog: Int): Listener {
        val p = parseU16(port) ?: throw VErr("Resolve")
        val addr = numericHost(host) ?: throw VErr("Resolve")
        val ch = try { ServerSocketChannel.open() } catch (e: Exception) { throw VErr("Socket") }
        try {
            ch.setOption(StandardSocketOptions.SO_REUSEADDR, true)
            ch.bind(InetSocketAddress(addr, p), backlog)
        } catch (e: Exception) { ch.close(); throw VErr("Bind") }
        return JListener(ch, null)
    }

    actual fun connectUnix(path: String): Sock {
        if (path.length >= unixMax()) throw VErr("NameTooLong")
        val ch = try { SocketChannel.open(StandardProtocolFamily.UNIX) } catch (e: Exception) { throw VErr("Connect") }
        try { ch.connect(UnixDomainSocketAddress.of(jpath(path))) } catch (e: Exception) { ch.close(); throw VErr("Connect") }
        val s = JSock(ch)
        s.setNonblocking(false)
        return s
    }

    actual fun resolve(host: String, port: String): List<SockAddr>? {
        val p = parseU16(port) ?: return null
        return try {
            InetAddress.getAllByName(host.utf8Decode()).map { JAddr(InetSocketAddress(it, p)) }
        } catch (e: Exception) { null }
    }

    actual fun connectStart(addr: SockAddr): Sock? {
        val a = (addr as JAddr).a
        val ch = try { SocketChannel.open() } catch (e: Exception) { return null }
        return try {
            ch.configureBlocking(false)
            if (ch.connect(a)) JSock(ch) else JSock(ch, connecting = true)
        } catch (e: Exception) {
            try { ch.close() } catch (_: Exception) {}
            null
        }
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
        // no socketpair in java.nio: a listener on a temporary path
        val dir = java.nio.file.Files.createTempDirectory("vkt")
        val p = dir.resolve("s")
        val srv = ServerSocketChannel.open(StandardProtocolFamily.UNIX)
        srv.bind(UnixDomainSocketAddress.of(p))
        val c = SocketChannel.open(StandardProtocolFamily.UNIX)
        c.connect(UnixDomainSocketAddress.of(p))
        val s = srv.accept()
        srv.close()
        java.nio.file.Files.deleteIfExists(p)
        java.nio.file.Files.deleteIfExists(dir)
        return arrayOf(JSock(c), JSock(s))
    }

    actual fun pipe(): Array<Sock> {
        val p = Pipe.open()
        return arrayOf(JSock(p.source()), JSock(p.sink()))
    }

    private var stdinSock: JSock? = null

    /** fd 0 copied into a pipe by a thread, so that it can be selected with the sockets. */
    actual fun stdin(): Sock = synchronized(this) {
        stdinSock ?: run {
            val p = Pipe.open()
            val sink = p.sink()
            startThread("stdin") {
                val inp = FileInputStream(FileDescriptor.`in`)
                val b = ByteArray(4096)
                try {
                    while (true) {
                        val n = inp.read(b)
                        if (n < 0) break
                        if (n == 0) continue
                        val bb = ByteBuffer.wrap(b, 0, n)
                        while (bb.hasRemaining()) sink.write(bb)
                    }
                } catch (_: Exception) {}
                try { sink.close() } catch (_: Exception) {}
            }
            JSock(p.source()).also { stdinSock = it }
        }
    }

    private val selectors = ThreadLocal.withInitial { Selector.open() }

    actual fun poll(reqs: List<PollReq>, timeoutMs: Int): Int {
        val sel = selectors.get()
        val keys = arrayOfNulls<SelectionKey>(reqs.size)
        var closed = 0
        for ((i, r) in reqs.withIndex()) {
            r.revents = 0
            val ch = (r.h as HasChannel).ch
            if (!ch.isOpen) { r.revents = Ev.ERR; closed++; continue }
            var ops = 0
            val isServer = ch is ServerSocketChannel
            val connecting = (r.h as? JSock)?.connecting == true
            if (r.events and Ev.IN != 0) ops = ops or (if (isServer) SelectionKey.OP_ACCEPT else SelectionKey.OP_READ)
            if (r.events and Ev.OUT != 0) ops = ops or (if (connecting) SelectionKey.OP_CONNECT else SelectionKey.OP_WRITE)
            ops = ops and ch.validOps()
            try {
                var k = ch.keyFor(sel)
                if (k != null && !k.isValid) {
                    sel.selectNow() // flush the cancelled key
                    k = null
                }
                if (k == null) k = ch.register(sel, ops) else k.interestOps(ops)
                keys[i] = k
            } catch (e: Exception) { r.revents = Ev.ERR; closed++ }
        }
        sel.selectedKeys().clear()
        if (closed == 0) {
            try {
                when {
                    timeoutMs == 0 -> sel.selectNow()
                    timeoutMs < 0 -> sel.select()
                    else -> sel.select(timeoutMs.toLong())
                }
            } catch (e: Exception) { return -1 }
        } else {
            try { sel.selectNow() } catch (_: Exception) {}
        }
        var n = 0
        val selected = sel.selectedKeys()
        for ((i, r) in reqs.withIndex()) {
            val k = keys[i]
            if (k != null && k.isValid && selected.contains(k)) {
                val ro = k.readyOps()
                if (ro and (SelectionKey.OP_READ or SelectionKey.OP_ACCEPT) != 0) r.revents = r.revents or Ev.IN
                if (ro and (SelectionKey.OP_WRITE or SelectionKey.OP_CONNECT) != 0) r.revents = r.revents or Ev.OUT
            }
            if (k != null && k.isValid) try { k.interestOps(0) } catch (_: Exception) {}
            if (r.revents != 0) n++
        }
        selected.clear()
        return n
    }
}

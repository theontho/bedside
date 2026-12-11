package vitals

// Sockets, pipes and poll. Native: plain fds and poll(2). JVM: java.nio
// channels (UnixDomainSocketAddress for Unix sockets) and a Selector; a
// pipe is a java.nio Pipe, and stdin is fed into one by a reader thread so
// that it can be polled with the sockets.
//
// Read and write results: n > 0 bytes; 0 = end of file (read only);
// AGAIN (-1) = would block; FAIL (-2) = error (EPIPE, ECONNRESET, ...).

const val AGAIN = -1
const val FAIL = -2

/** Something poll can wait on. */
interface Pollable

/** A stream socket or pipe end. */
interface Sock : Pollable {
    fun read(b: ByteArray, off: Int, len: Int): Int
    fun write(b: ByteArray, off: Int, len: Int): Int
    fun setNonblocking(on: Boolean)
    /** A non-blocking connect still in progress (Net.connectStart). */
    val connecting: Boolean
    /** Complete a connect after poll reported OUT: true = connected, false = failed. */
    fun finishConnect(): Boolean
    /** Receive and send timeouts (SO_RCVTIMEO/SO_SNDTIMEO) for blocking use. */
    fun setTimeouts(ms: Int)
    fun close()
    val isClosed: Boolean
}

/** A listening socket (non-blocking accept). */
interface Listener : Pollable {
    /** A new connection, or null when none is waiting. */
    fun accept(): Sock?
    /** The local TCP port (tests). */
    fun port(): Int
    fun close()
}

/** A resolved socket address (opaque). */
interface SockAddr

/** One entry for Net.poll: what to wait for, and what happened. */
class PollReq(var h: Pollable, var events: Int) {
    var revents = 0
}

object Ev {
    const val IN = 1
    const val OUT = 4
    const val ERR = 8
    const val HUP = 16
}

expect object Net {
    /** Bind and listen on a Unix socket path (no stale-socket handling: callers do that). Throws VErr Socket/Bind/Listen/NameTooLong. */
    fun listenUnix(path: String, backlog: Int): Listener
    /** Bind and listen on a numeric host and port (SO_REUSEADDR). Throws VErr Resolve/Socket/Bind/Listen. */
    fun listenTcp(host: String, port: String, backlog: Int): Listener
    /** Blocking connect to a Unix socket; throws VErr("Connect") (or NameTooLong). */
    fun connectUnix(path: String): Sock
    /** getaddrinfo(host, port) for stream sockets; null when it fails. Blocking. */
    fun resolve(host: String, port: String): List<SockAddr>?
    /** Start a non-blocking connect; the socket is connected or `connecting`. Null if it failed at once. */
    fun connectStart(addr: SockAddr): Sock?
    /** Blocking connect with a timeout (in ms); null if it failed. The socket is left blocking. */
    fun connectTimeout(addr: SockAddr, ms: Int): Sock?
    /** A connected pair of Unix stream sockets (tests). */
    fun socketPair(): Array<Sock>
    /** A pipe: [read end, write end]. */
    fun pipe(): Array<Sock>
    /** Standard input as a pollable Sock (reads return what the terminal sent). */
    fun stdin(): Sock
    /** Wait for any request to be ready, at most timeoutMs (-1 = forever). Sets revents; returns the number ready (0 on timeout, -1 if interrupted). */
    fun poll(reqs: List<PollReq>, timeoutMs: Int): Int
}

/** Write all of `b`, blocking (waiting on poll while the socket would block). Throws VErr("Sys") on failure. */
fun Sock.writeAll(b: ByteArray, off: Int = 0, len: Int = b.size - off) {
    var o = off
    val end = off + len
    while (o < end) {
        val n = write(b, o, end - o)
        if (n == FAIL) verr("Sys")
        if (n == AGAIN || n == 0) {
            Net.poll(listOf(PollReq(this, Ev.OUT)), 1000)
            continue
        }
        o += n
    }
}

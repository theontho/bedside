package vitals

import kotlin.concurrent.Volatile

// plug.zig: optional smart plug, whole-machine power at the wall (`p.wall`).
// A background thread polls the plug's local HTTP API every `interval`
// seconds and publishes the last reading; readings older than 3 intervals
// are dropped. Shelly Gen2+ `GET /rpc/Switch.GetStatus?id=N` ("apower"),
// Shelly Gen1 `GET /meter/N` ("power"), Tasmota `GET /cm?cmnd=Status%208`
// ("Power").

object Plug {
    enum class Kind { shelly, shelly1, tasmota }

    class State {
        /** "host:port" */
        var host = ""
        var hostname = ""
        @Volatile var kind = Kind.shelly
        var channel = 0L
        var intervalS = 2L
        @Volatile var wattsBits = 0L
        @Volatile var stampNs = 0L
        @Volatile var stop = false
    }

    /** Throws VErr HttpsUnsupported / BadUrl. */
    class Plug(cfg: PlugCfg, reg: Registry) {
        val st = State()
        val id: Int
        private var thread = false

        init {
            var url = cfg.url
            if (url.startsWith("http://")) url = url.substring(7)
            if (url.startsWith("https://")) verr("HttpsUnsupported")
            val sl = url.indexOf('/')
            if (sl >= 0) url = url.substring(0, sl)
            if (url.isEmpty() || url.length > 200) verr("BadUrl")
            val colon = url.lastIndexOf(':')
            val hasPort = colon >= 0 && url[0] != '['
            st.host = url + (if (hasPort) "" else ":80")
            st.hostname = if (hasPort) url.substring(0, colon) else url
            st.kind = when (cfg.kind) { "tasmota" -> Kind.tasmota; "shelly1" -> Kind.shelly1; else -> Kind.shelly }
            st.channel = cfg.channel
            st.intervalS = maxOf(cfg.interval, 1)
            id = reg.add("p.wall", 10)
        }

        fun close() {
            st.stop = true
        }

        fun sample(s: Sample) {
            if (!thread) {
                thread = true
                val state = st
                try { startThread("plug") { poll(state) } } catch (e: Throwable) { thread = false }
            }
            val stamp = st.stampNs
            if (stamp == 0L || Os.monoNs() - stamp > 3 * st.intervalS * 1_000_000_000L) return
            s.setF(id, 10, Double.fromBits(st.wattsBits))
        }
    }

    private fun poll(st: State) {
        val buf = ByteArray(16 * 1024)
        var fails = 0L
        while (!st.stop) {
            val t0 = Os.monoNs()
            val w = readOnce(st, buf)
            if (w != null) {
                st.wattsBits = w.toRawBits()
                st.stampNs = Os.monoNs()
                fails = 0
            } else {
                fails++
                // Shelly Gen1 has no RPC endpoint: switch after a few failures
                if (st.kind == Kind.shelly && fails >= 3) st.kind = Kind.shelly1
            }
            // sleep in small steps so shutdown is quick; back off when failing
            val periodMs = st.intervalS * 1000 * minOf(fails + 1, 15)
            while (!st.stop && (Os.monoNs() - t0) / 1_000_000 < periodMs) Os.sleepMs(100)
        }
    }

    private fun readOnce(st: State, buf: ByteArray): Double? {
        val kind = st.kind
        val path = when (kind) {
            Kind.shelly -> "/rpc/Switch.GetStatus?id=${st.channel}"
            Kind.shelly1 -> "/meter/${st.channel}"
            Kind.tasmota -> "/cm?cmnd=Status%208"
        }
        val body = httpGet(st.host, st.hostname, path, buf) ?: return null
        return parsePower(kind, body)
    }

    /** Minimal HTTP/1.0 GET with 3 s timeouts; returns the body. */
    fun httpGet(hostport: String, hostname: String, path: String, buf: ByteArray): String? {
        val sock = try { Proto.connect(hostport) } catch (e: VErr) { return null }
        try {
            sock.setTimeouts(3000)
            val req = "GET $path HTTP/1.0\r\nHost: $hostname\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n"
            if (req.length > 512) return null
            try { sock.writeAll(req.toBytes()) } catch (e: VErr) { return null }
            var n = 0
            while (n < buf.size) {
                val k = sock.read(buf, n, buf.size - n)
                if (k <= 0) break
                n += k
            }
            val resp = bs(buf, 0, n)
            if (!resp.startsWith("HTTP/1.") || resp.length < 12 || resp[9] != '2') return null
            val hdrEnd = resp.indexOf("\r\n\r\n")
            if (hdrEnd < 0) return null
            return resp.substring(hdrEnd + 4)
        } catch (e: Exception) {
            return null
        } finally {
            sock.close()
        }
    }

    /** Power in watts from the plug's JSON (number after the kind's key). */
    fun parsePower(kind: Kind, body: String): Double? {
        val key = when (kind) {
            Kind.shelly -> "\"apower\""
            Kind.shelly1 -> "\"power\""
            Kind.tasmota -> "\"Power\""
        }
        val at = body.indexOf(key)
        if (at < 0) return null
        var i = at + key.length
        while (i < body.length && (body[i] == ' ' || body[i] == ':')) i++
        var j = i
        while (j < body.length && (body[j] in '0'..'9' || body[j] == '.' || body[j] == '-' || body[j] == 'e' || body[j] == 'E' || body[j] == '+')) j++
        val v = parseF64(body.substring(i, j)) ?: return null
        if (!v.isFinite() || v < 0 || v > 100_000) return null
        return v
    }
}

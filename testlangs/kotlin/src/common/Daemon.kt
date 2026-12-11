package vitals

// daemon.zig: `vitals daemon`: sample every interval, append to the store,
// serve the read-only API on a Unix socket and optional TCP listeners.

object Daemon {
    const val VERSION = "0.1.0"

    const val MAX_CLIENTS = 64
    /** Requests are not answered while more than this much output is unread. */
    const val MAX_OUT = 8 shl 20
    /** A client whose unread output passes this is dropped. */
    val MAX_OUT_HARD: Long = MAX_OUT + Proto.MAX_FRAME + (1 shl 20)
    /** Largest request frame (type + payload). */
    const val MAX_REQ = 1 shl 20
    /** An unsubscribed client idle this long is closed. */
    const val IDLE_NS: Long = 30_000_000_000L

    class Client(val sock: Sock, val tcp: Boolean, var activeNs: Long) {
        var inb = ByteArray(256)
        var inLen = 0
        val out = Buf(256)
        var outPos = 0
        var subscribed = false
        var dirGen: Int = -1
        var dead = false
        fun pending(): Int = out.len - outPos
    }

    class Frame(val ty: Int, val off: Int, val len: Int, val size: Int)

    class Server {
        val listeners = ArrayList<Listener>()
        val tcpListeners = ArrayList<Boolean>()
        val clients = ArrayList<Client>()
        var socketPath = ""

        fun listenUnix(path: String) {
            val probe = try { Proto.connect(path) } catch (e: VErr) { null }
            if (probe != null) {
                probe.close()
                verr("AlreadyRunning")
            }
            if (path.length >= 512) verr("NameTooLong")
            Os.unlink(path)
            val slash = path.lastIndexOf('/')
            if (slash >= 0) mkdirp(path.substring(0, slash))
            val l = Net.listenUnix(path, 16)
            listeners.add(l)
            tcpListeners.add(false)
            socketPath = path
        }

        fun listenTcp(addr: String) {
            var host = addr
            var port = "7788"
            val colon = addr.lastIndexOf(':')
            if (colon >= 0) {
                host = addr.substring(0, colon)
                port = addr.substring(colon + 1)
            }
            host = host.trimSet("[]")
            if (host.length >= 256 || port.length >= 16) verr("NameTooLong")
            val l = Net.listenTcp(host, port, 16)
            listeners.add(l)
            tcpListeners.add(true)
        }

        fun deinit() {
            for (l in listeners) l.close()
            for (cl in clients) cl.sock.close()
            listeners.clear()
            clients.clear()
            if (socketPath.isNotEmpty() && socketPath.length < 512) Os.unlink(socketPath)
        }

        fun accept(l: Listener, tcp: Boolean) {
            while (true) {
                val s = l.accept() ?: return
                try { addClient(s, tcp, Os.monoNs()) } catch (e: VErr) {}
            }
        }

        private fun swapRemove(i: Int): Client {
            val cl = clients[i]
            val last = clients.removeAt(clients.size - 1)
            if (i < clients.size) clients[i] = last
            return cl
        }

        /** Serve a new connection; when every slot is taken, the longest-idle unsubscribed client makes room. */
        fun addClient(s: Sock, tcp: Boolean, now: Long) {
            try {
                reap()
                if (clients.size >= MAX_CLIENTS) {
                    val victim = oldestIdle() ?: verr("Full")
                    swapRemove(victim).sock.close()
                }
                s.setNonblocking(true)
                clients.add(Client(s, tcp, now))
            } catch (e: VErr) {
                s.close()
                throw e
            }
        }

        fun oldestIdle(): Int? {
            var best: Int? = null
            for (i in clients.indices) {
                val cl = clients[i]
                if (cl.subscribed) continue
                if (best == null || ult(cl.activeNs, clients[best].activeNs)) best = i
            }
            return best
        }

        fun sweepIdle(now: Long) {
            for (cl in clients) if (!cl.subscribed && ucmp(usatSub(now, cl.activeNs), IDLE_NS) >= 0) cl.dead = true
        }

        fun reap() {
            var i = 0
            while (i < clients.size) {
                val cl = clients[i]
                if (cl.dead) {
                    swapRemove(i)
                    cl.sock.close()
                } else i++
            }
        }

        /** Read what the socket has, keeping at most one full request frame buffered; nothing while output is over MAX_OUT. */
        fun readInput(cl: Client) {
            while (cl.pending() <= MAX_OUT && cl.inLen < 4 + MAX_REQ) {
                val room = minOf(16384, 4 + MAX_REQ - cl.inLen)
                if (cl.inb.size < cl.inLen + room) cl.inb = cl.inb.copyOf(maxOf(cl.inLen + room, cl.inb.size * 2))
                val n = cl.sock.read(cl.inb, cl.inLen, room)
                if (n == 0 || n == FAIL) {
                    cl.dead = true
                    return
                }
                if (n == AGAIN) break
                cl.inLen += n
                if (cl.inLen >= 4) {
                    val len = rdU32(cl.inb, 0)
                    if (len == 0L || len > MAX_REQ) {
                        cl.dead = true
                        return
                    }
                    if (cl.inLen >= 4 + len) break
                }
            }
        }

        companion object {
            fun flushClient(cl: Client) {
                while (cl.pending() > 0) {
                    val n = cl.sock.write(cl.out.a, cl.outPos, cl.pending())
                    if (n == FAIL) {
                        cl.dead = true
                        return
                    }
                    if (n == AGAIN || n <= 0) break
                    cl.activeNs = Os.monoNs()
                    cl.outPos += n
                }
                if (cl.outPos == cl.out.len) {
                    cl.out.clear()
                    cl.outPos = 0
                } else if (cl.outPos >= (1 shl 20)) {
                    cl.out.consume(cl.outPos)
                    cl.outPos = 0
                }
                if (cl.pending() > MAX_OUT_HARD) cl.dead = true
            }

            fun nextFrame(cl: Client): Frame? {
                if (cl.dead || cl.pending() > MAX_OUT || cl.inLen < 4) return null
                val len = rdU32(cl.inb, 0)
                if (len == 0L || len > MAX_REQ) {
                    cl.dead = true
                    return null
                }
                if (cl.inLen < 4 + len) return null
                return Frame(cl.inb[4].toInt() and 0xff, 5, (len - 1).toInt(), (4 + len).toInt())
            }

            fun consume(cl: Client, f: Frame) {
                val rest = cl.inLen - f.size
                cl.inb.copyInto(cl.inb, 0, f.size, cl.inLen)
                cl.inLen = rest
                cl.activeNs = Os.monoNs()
                // a large request left a large buffer: give it back
                if (rest == 0 && cl.inb.size > 65536) cl.inb = ByteArray(256)
            }
        }
    }

    class D(val cfg: Config) {
        val reg = Registry()
        lateinit var db: Db.Db
        lateinit var col: Collector
        val sample = Sample()
        val server = Server()
        val info = Buf(1024)
        var jobs: Jobs.Tracker? = null
        var plug: Plug.Plug? = null
        val host = hostname()
        var lock: Any? = null
        var lastInfoNs = 0L
        var ticks = 0L
        var sampleNsTotal = 0L
        val pendingListen = ArrayList<String>()
        var lastListenTryNs = 0L
        val procs = Procs.Scanner()
        var procsUntilNs = 0L
        var procsW = Procs.PowerMean()
        private val reqs = ArrayList<PollReq>()
        private val pool = ArrayList<PollReq>()
        private val names = ArrayList<String>()
        private var inited = 0

        fun init() {
            mkdirp(cfg.dataDir)
            val lp = "${cfg.dataDir}/lock"
            if (lp.length >= 1024) verr("NameTooLong")
            lock = Os.lockFile(lp) ?: verr("AlreadyRunning")
            db = Db.Db(cfg.dataDir, cfg.tiers, reg)
            db.syncEveryNs = cfg.fsyncSeconds * 1_000_000_000L
            inited = 1
            col = newCollector(reg)
            inited = 2
            if (cfg.plug.url.isNotEmpty()) plug = try { Plug.Plug(cfg.plug, reg) } catch (e: VErr) { null }
            if (cfg.jobs) jobs = Jobs.Tracker(cfg, col)
        }

        fun deinit() {
            if (inited >= 1) db.close()
            jobs?.close()
            plug?.close()
            server.deinit()
            if (inited >= 2) col.close()
            if (inited >= 1) db.deinit()
        }

        fun buildInfo() {
            info.clear()
            info.str("host=$host\nversion=$VERSION\nproto=${Proto.VERSION}\ninterval=${cfg.interval}\nsource=daemon\n")
            col.info(info)
            cfg.pricePerKwh?.let { info.str("price_per_kwh=${zfmt(it)}\ncurrency=${cfg.currency}\n") }
            info.str("baseline_watts=${zfmt(cfg.baselineWatts)}\npsu_efficiency=${zfmt(cfg.psuEfficiency)}\n")
            info.str(if (jobs != null) "jobs=1\n" else "jobs=0\n")
            info.str("procs=${procs.keysText()}\n")
        }

        private fun req(h: Pollable, ev: Int): PollReq {
            val i = reqs.size
            if (i == pool.size) pool.add(PollReq(h, ev))
            val r = pool[i]
            r.h = h
            r.events = ev
            r.revents = 0
            reqs.add(r)
            return r
        }

        fun run() {
            val now = Os.now()
            db.recover(now)
            try { server.listenUnix(cfg.socket) } catch (e: VErr) {
                eprint("vitals: cannot listen on ${cfg.socket}: ${e.name}\n")
                if (e.name == "AlreadyRunning") throw e
            }
            for (addr in cfg.listen) try { server.listenTcp(addr) } catch (e: VErr) {
                eprint("vitals: cannot listen on $addr: ${e.name}; retrying every 30 s\n")
                pendingListen.add(addr)
            }
            lastListenTryNs = Os.monoNs()
            sample.reset(reg.count(), now)
            col.sample(sample)
            buildInfo()
            lastInfoNs = Os.monoNs()
            val ivNs = cfg.interval * 1_000_000_000L
            var nextNs = floorDiv(Os.nowNs(), ivNs) * ivNs + ivNs
            while (!Os.stopRequested()) {
                val waitNs = nextNs - Os.nowNs()
                if (waitNs <= 0) {
                    val t = floorDiv(nextNs, 1_000_000_000L)
                    try { tick(t) } catch (e: VErr) { eprint("vitals: tick failed: ${e.name}\n") }
                    nextNs += ivNs
                    val behind = Os.nowNs() - nextNs
                    if (behind > 0) nextNs += floorDiv(behind, ivNs) * ivNs + ivNs
                    continue
                }
                reqs.clear()
                for (l in server.listeners) req(l, Ev.IN)
                for (cl in server.clients) {
                    var ev = if (cl.pending() > MAX_OUT) 0 else Ev.IN
                    if (cl.pending() > 0) ev = ev or Ev.OUT
                    req(cl.sock, ev)
                }
                val ms = minOf(floorDiv(waitNs, 1_000_000L) + 1, 1000L).toInt()
                val n = Net.poll(reqs, ms)
                server.sweepIdle(Os.monoNs())
                if (n <= 0) {
                    server.reap()
                    continue
                }
                val nl = server.listeners.size
                val ncl = reqs.size - nl
                for (i in 0 until ncl) {
                    val p = reqs[nl + i]
                    val cl = server.clients[i]
                    if (p.revents and (Ev.IN or Ev.HUP or Ev.ERR) != 0) readClient(cl)
                    if (p.revents and Ev.OUT != 0) {
                        Server.flushClient(cl)
                        answer(cl)
                    }
                    if (p.revents and (Ev.HUP or Ev.ERR) != 0 && cl.pending() > MAX_OUT) cl.dead = true
                }
                server.reap()
                for (i in 0 until nl) {
                    if (reqs[i].revents and Ev.IN != 0) server.accept(server.listeners[i], server.tcpListeners[i])
                }
            }
            db.sync()
        }

        private fun retryListeners() {
            var i = 0
            while (i < pendingListen.size) {
                val addr = pendingListen[i]
                val ok = try { server.listenTcp(addr); true } catch (e: VErr) { false }
                if (ok) {
                    eprint("vitals: now listening on $addr\n")
                    val last = pendingListen.removeAt(pendingListen.size - 1)
                    if (i < pendingListen.size) pendingListen[i] = last
                } else i++
            }
        }

        fun tick(t: Long) {
            val t0 = Os.monoNs()
            sample.reset(reg.count(), t)
            col.sample(sample)
            plug?.sample(sample)
            jobs?.let { j -> try { j.tick(t, col) } catch (e: VErr) { eprint("vitals: jobs: ${e.name}\n") } }
            if (ult(Os.monoNs(), procsUntilNs)) {
                procsW.add(cpuWatts())
                if (procs.due(Os.monoNs(), 100_000_000L)) procs.scan(Os.monoNs(), procsW.take(cpuWatts()))
            }
            if (!ult(Os.monoNs(), procsUntilNs) && procs.lastNs != 0L) {
                procs.reset()
                procsW = Procs.PowerMean()
            }
            db.append(t, sample.vals, sample.n)
            sampleNsTotal += Os.monoNs() - t0
            ticks++
            if (pendingListen.isNotEmpty() && Os.monoNs() - lastListenTryNs >= 30_000_000_000L) {
                lastListenTryNs = Os.monoNs()
                retryListeners()
            }
            if (Os.monoNs() - lastInfoNs > 60_000_000_000L) {
                try { buildInfo() } catch (e: VErr) {}
                lastInfoNs = Os.monoNs()
            }
            for (cl in server.clients) {
                if (!cl.subscribed || cl.dead) continue
                if (cl.pending() > MAX_OUT) {
                    cl.dead = true
                    continue
                }
                if (cl.dirGen != reg.generation) {
                    writeDirectory(cl.out)
                    cl.dirGen = reg.generation
                }
                writeLive(cl.out)
                Server.flushClient(cl)
            }
            server.reap()
        }

        fun cpuWatts(): Double? {
            for (name in arrayOf("p.pkg", "p.apu.cpu")) {
                val id = reg.find(name) ?: continue
                val v = sample.get(id)
                if (v == MISSING) continue
                return v.toDouble() / reg.get(id).scale.toDouble()
            }
            return null
        }

        private fun answerProcs(cl: Client, r: Reader) {
            val kraw = try { r.byte() } catch (e: VErr) { 0 }
            val n = try { r.u16() } catch (e: VErr) { 20 }
            var key = if (kraw < Procs.keyNames.size) Procs.Key.entries[kraw] else Procs.Key.cpu
            if (kraw >= Procs.keyNames.size || !procs.keys()[kraw]) key = Procs.Key.cpu
            val now = Os.monoNs()
            if (key == Procs.Key.net) procs.wantNet(now)
            if (!ult(now, procsUntilNs) || procs.lastNs == 0L) {
                procs.reset()
                procsW = Procs.PowerMean()
                procs.scan(now, cpuWatts())
            } else if (procs.due(now, 0)) {
                procs.scan(now, procsW.take(cpuWatts()))
            }
            procsUntilNs = Os.monoNs() + 10_000_000_000L
            val args = if (cfg.procArgs == "all") true else if (cfg.procArgs == "none") false else !cl.tcp
            val at = Proto.begin(cl.out, Proto.RESP_PROCS)
            procs.write(cl.out, Procs.Opts(key, maxOf(n, 1), args))
            Proto.end(cl.out, at)
        }

        fun writeDirectory(b: Buf) {
            val at = Proto.begin(b, Proto.RESP_DIRECTORY)
            b.i32(reg.generation)
            b.u16(reg.count())
            for (s in reg.list) {
                Proto.str16(b, s.name)
                b.u32(s.scale)
            }
            Proto.end(b, at)
        }

        fun writeLive(b: Buf) {
            val at = Proto.begin(b, Proto.RESP_LIVE)
            b.i64(sample.t)
            val n = sample.n
            b.u16(n)
            val vals = sample.vals
            for (i in 0 until n) {
                val v = vals[i]
                b.i32(if (v == MISSING) Proto.NONE else Proto.clamp32(v))
            }
            Proto.end(b, at)
        }

        fun readClient(cl: Client) {
            while (!cl.dead) {
                val before = cl.inLen
                server.readInput(cl)
                answer(cl)
                if (cl.inLen == before || cl.pending() > MAX_OUT) break
            }
        }

        fun answer(cl: Client) {
            while (true) {
                val f = Server.nextFrame(cl) ?: break
                try { handle(cl, f) } catch (e: VErr) { sendError(cl, e.name) }
                Server.consume(cl, f)
            }
            Server.flushClient(cl)
        }

        private fun sendError(cl: Client, msg: String) {
            val at = Proto.begin(cl.out, Proto.RESP_ERR)
            cl.out.str(msg)
            Proto.end(cl.out, at)
        }

        fun handle(cl: Client, f: Frame) {
            val r = Reader(cl.inb, f.off, f.off + f.len)
            when (f.ty) {
                Proto.REQ_INFO -> {
                    val at = Proto.begin(cl.out, Proto.RESP_INFO)
                    cl.out.bytes(info.a, 0, info.len)
                    Proto.end(cl.out, at)
                }
                Proto.REQ_SUBSCRIBE -> {
                    cl.subscribed = true
                    writeDirectory(cl.out)
                    cl.dirGen = reg.generation
                    if (sample.t != 0L) writeLive(cl.out)
                }
                Proto.REQ_QUERY -> {
                    val start = r.i64()
                    val stop = r.i64()
                    val step = maxOf(r.u32(), 1)
                    val n = r.u16()
                    names.clear()
                    for (i in 0 until n) names.add(r.str16())
                    Proto.checkQuery(start, stop, step, names)
                    val res = db.query(names, start, stop, step)
                    Proto.encodeResult(cl.out, res)
                }
                Proto.REQ_JOBS -> {
                    val since = try { r.i64() } catch (e: VErr) { 0L }
                    val at = Proto.begin(cl.out, Proto.RESP_JOBS)
                    val j = jobs
                    if (j != null) j.writeJson(cl.out, since) else cl.out.str("{\"live\":[],\"done\":[]}")
                    Proto.end(cl.out, at)
                }
                Proto.REQ_JOB_SERIES -> {
                    val key = r.str16()
                    val j = jobs ?: verr("NoJobs")
                    Proto.encodeResult(cl.out, j.series(key))
                }
                Proto.REQ_PROCS -> answerProcs(cl, r)
                Proto.REQ_SENSORS -> {
                    val at = Proto.begin(cl.out, Proto.RESP_SENSORS)
                    cl.out.str("t=${sample.t}\n\n")
                    col.sensorList(cl.out, sample)
                    Proto.end(cl.out, at)
                }
                else -> verr("UnknownRequest")
            }
        }
    }

    /** Run the daemon; throws VErr on a failed start (main exits 1). */
    fun main(cfg: Config) {
        Os.installStopSignals()
        try {
            val d = D(cfg)
            try {
                try { d.init() } catch (e: VErr) {
                    if (e.name == "AlreadyRunning") eprint("vitals: another daemon already uses ${cfg.dataDir}\n")
                    throw e
                }
                eprint("vitals: daemon on ${d.host}: ${d.reg.count()} series, data in ${cfg.dataDir}, socket ${cfg.socket}\n")
                d.run()
                eprint("vitals: stopping after ${d.ticks} samples (avg ${if (d.ticks > 0) d.sampleNsTotal / d.ticks / 1000 else 0} us/sample)\n")
            } finally { d.deinit() }
        } finally { Os.stopFinished() }
    }
}

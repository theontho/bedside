package vitals;

import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Socket;

/**
 * Port of plug.zig: optional smart plug, whole-machine power at the wall
 * recorded as p.wall. A background (daemon) thread polls the plug's local
 * HTTP API every `interval` seconds and publishes the last reading; readings
 * older than 3 intervals are dropped. Shelly Gen2+ RPC (falls back to Gen1
 * after 3 failures) or Tasmota.
 */
public final class Plug {
    public static final int SHELLY = 0, SHELLY1 = 1, TASMOTA = 2;

    private final String hostPort;
    private final String hostname;
    private volatile int kind;
    private final long channel;
    private final long intervalS;
    private volatile long wattsBits = 0;
    private volatile long stampNs = 0;
    private volatile boolean stop = false;
    public final int id;
    private Thread thread;

    public Plug(Config.Plug cfg, Series.Registry reg) {
        String url = cfg.url;
        if (url.startsWith("http://")) url = url.substring(7);
        if (url.startsWith("https://")) throw new VErr("HttpsUnsupported");
        int sl = url.indexOf('/');
        if (sl >= 0) url = url.substring(0, sl);
        if (url.isEmpty() || url.length() > 200) throw new VErr("BadUrl");
        boolean hasPort = url.lastIndexOf(':') >= 0 && url.charAt(0) != '[';
        hostPort = url + (hasPort ? "" : ":80");
        hostname = hasPort ? url.substring(0, url.lastIndexOf(':')) : url;
        kind = cfg.kind.equals("tasmota") ? TASMOTA : cfg.kind.equals("shelly1") ? SHELLY1 : SHELLY;
        channel = cfg.channel;
        intervalS = Math.max(cfg.interval, 1);
        id = reg.add("p.wall", 10);
    }

    public void close() {
        stop = true;
        Thread t = thread;
        if (t != null) {
            try {
                t.join();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
    }

    public void sample(Series.Sample s) {
        if (thread == null) {
            Thread t = new Thread(null, this::poll, "vitals-plug", 64 * 1024);
            t.setDaemon(true);
            t.start();
            thread = t;
        }
        long stamp = stampNs;
        if (stamp == 0 || Sys.monoNs() - stamp > 3 * intervalS * 1_000_000_000L) return;
        s.setF(id, 10, Double.longBitsToDouble(wattsBits));
    }

    private void poll() {
        byte[] buf = new byte[16 * 1024];
        long fails = 0;
        while (!stop) {
            long t0 = Sys.monoNs();
            double w = readOnce(buf);
            if (!Double.isNaN(w)) {
                wattsBits = Double.doubleToRawLongBits(w);
                stampNs = Sys.monoNs();
                fails = 0;
            } else {
                fails++;
                // Shelly Gen1 has no RPC endpoint: switch after a few failures
                if (kind == SHELLY && fails >= 3) kind = SHELLY1;
            }
            // sleep in small steps so shutdown is quick; back off when failing
            long periodMs = intervalS * 1000 * Math.min(fails + 1, 15);
            while (!stop && (Sys.monoNs() - t0) / 1_000_000 < periodMs) Sys.sleepMs(100);
        }
    }

    private double readOnce(byte[] buf) {
        String path = switch (kind) {
            case SHELLY -> "/rpc/Switch.GetStatus?id=" + channel;
            case SHELLY1 -> "/meter/" + channel;
            default -> "/cm?cmnd=Status%208";
        };
        String body = httpGet(hostPort, hostname, path, buf);
        if (body == null) return Double.NaN;
        return parsePower(kind, body);
    }

    /** Minimal HTTP/1.0 GET with 3 s timeouts; returns the body or null. */
    private static String httpGet(String hostPort, String hostname, String path, byte[] buf) {
        int colon = hostPort.lastIndexOf(':');
        String host = Sys.trim(hostPort.substring(0, colon), "[]");
        int port;
        try {
            port = Integer.parseInt(hostPort.substring(colon + 1));
        } catch (NumberFormatException e) {
            return null;
        }
        if (port < 0 || port > 65535) return null;
        InetAddress[] addrs;
        try {
            addrs = InetAddress.getAllByName(host);
        } catch (Exception e) {
            return null;
        }
        for (InetAddress a : addrs) {
            boolean connected = false;
            try (Socket sock = new Socket()) {
                sock.connect(new InetSocketAddress(a, port), 3000);
                connected = true;
                sock.setSoTimeout(3000);
                String req = "GET " + path + " HTTP/1.0\r\nHost: " + hostname + "\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n";
                OutputStream os = sock.getOutputStream();
                os.write(Sys.bytes(req));
                os.flush();
                InputStream is = sock.getInputStream();
                int n = 0;
                while (n < buf.length) {
                    int k;
                    try {
                        k = is.read(buf, n, buf.length - n);
                    } catch (Exception e) {
                        break;
                    }
                    if (k <= 0) break;
                    n += k;
                }
                String resp = Sys.str(buf, 0, n);
                if (!resp.startsWith("HTTP/1.") || resp.length() < 12 || resp.charAt(9) != '2') return null;
                int he = resp.indexOf("\r\n\r\n");
                if (he < 0) return null;
                return resp.substring(he + 4);
            } catch (Exception e) {
                // a failed connect tries the next address; a failed exchange gives up
                if (connected) return null;
            }
        }
        return null;
    }

    /** Power in watts from the plug's JSON (number after the kind's key), or NaN. */
    public static double parsePower(int kind, String body) {
        String key = switch (kind) {
            case SHELLY -> "\"apower\"";
            case SHELLY1 -> "\"power\"";
            default -> "\"Power\"";
        };
        int at = body.indexOf(key);
        if (at < 0) return Double.NaN;
        int i = at + key.length();
        while (i < body.length() && (body.charAt(i) == ' ' || body.charAt(i) == ':')) i++;
        int j = i;
        while (j < body.length()) {
            char c = body.charAt(j);
            if ((c >= '0' && c <= '9') || c == '.' || c == '-' || c == 'e' || c == 'E' || c == '+') j++;
            else break;
        }
        Double v = Sys.parseFloat(body.substring(i, j));
        if (v == null || v.isNaN() || v.isInfinite() || v < 0 || v > 100_000) return Double.NaN;
        return v;
    }
}

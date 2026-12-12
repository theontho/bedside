//! Optional smart plug: whole-machine power at the wall, recorded as `p.wall`.
//!
//! A background thread polls the plug's local HTTP API every `interval`
//! seconds and publishes the last reading atomically; readings older than 3
//! intervals are dropped. Endpoints: Shelly Gen2+ `GET /rpc/Switch.GetStatus?id=N`
//! ("apower"), Shelly Gen1 `GET /meter/N` ("power"), Tasmota
//! `GET /cm?cmnd=Status%208` ("Power").
use crate::series::{Registry, Sample};
use crate::sys;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The `[plug]` settings of config.toml (parsed by bedside's config.rs).
pub mod config {
    #[derive(Clone, Debug)]
    pub struct Plug {
        pub kind: String,
        pub url: String,
        pub channel: u32,
        pub interval: u32,
    }

    impl Default for Plug {
        fn default() -> Self {
            Plug { kind: String::new(), url: String::new(), channel: 0, interval: 10 }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Shelly = 0,
    Shelly1 = 1,
    Tasmota = 2,
}

struct State {
    host: String,
    port: u16,
    kind: AtomicU8,
    channel: u32,
    interval_s: u32,
    watts_bits: AtomicU64,
    stamp_ns: AtomicU64,
    stop: AtomicBool,
}

pub struct Plug {
    st: Arc<State>,
    id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Plug {
    pub fn new(cfg: &config::Plug, reg: &mut Registry) -> io::Result<Plug> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
        let mut url = cfg.url.as_str();
        if url.starts_with("https://") {
            return Err(bad("HttpsUnsupported"));
        }
        url = url.strip_prefix("http://").unwrap_or(url);
        if let Some(i) = url.find('/') {
            url = &url[..i];
        }
        if url.is_empty() || url.len() > 200 {
            return Err(bad("BadUrl"));
        }
        let (host, port) = crate::proto::split_host_port(url, 80);
        let kind = match cfg.kind.as_str() {
            "tasmota" => Kind::Tasmota,
            "shelly1" => Kind::Shelly1,
            _ => Kind::Shelly,
        };
        let st = Arc::new(State {
            host,
            port,
            kind: AtomicU8::new(kind as u8),
            channel: cfg.channel,
            interval_s: cfg.interval.max(1),
            watts_bits: AtomicU64::new(0),
            stamp_ns: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        Ok(Plug { st, id: reg.add("p.wall", 10), thread: None })
    }

    pub fn sample(&mut self, s: &mut Sample) {
        if self.thread.is_none() {
            let st = self.st.clone();
            self.thread = std::thread::Builder::new().name("plug".into()).stack_size(64 * 1024).spawn(move || poll(&st)).ok();
        }
        let stamp = self.st.stamp_ns.load(Ordering::Acquire);
        if stamp == 0 || sys::mono_ns() - stamp > 3 * self.st.interval_s as u64 * 1_000_000_000 {
            return;
        }
        s.set_f(self.id, 10, f64::from_bits(self.st.watts_bits.load(Ordering::Acquire)));
    }
}

impl Drop for Plug {
    fn drop(&mut self) {
        self.st.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn poll(st: &State) {
    let mut fails = 0u64;
    while !st.stop.load(Ordering::Acquire) {
        let t0 = sys::mono_ns();
        match read_once(st) {
            Some(w) => {
                st.watts_bits.store(w.to_bits(), Ordering::Release);
                st.stamp_ns.store(sys::mono_ns(), Ordering::Release);
                fails = 0;
            }
            None => {
                fails += 1;
                // Shelly Gen1 has no RPC endpoint: switch after a few failures
                if st.kind.load(Ordering::Relaxed) == Kind::Shelly as u8 && fails >= 3 {
                    st.kind.store(Kind::Shelly1 as u8, Ordering::Relaxed);
                }
            }
        }
        // sleep in small steps so shutdown is quick; back off when failing
        let period_ms = st.interval_s as u64 * 1000 * (fails + 1).min(15);
        while !st.stop.load(Ordering::Acquire) && (sys::mono_ns() - t0) / 1_000_000 < period_ms {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn kind_of(k: u8) -> Kind {
    match k {
        1 => Kind::Shelly1,
        2 => Kind::Tasmota,
        _ => Kind::Shelly,
    }
}

fn read_once(st: &State) -> Option<f64> {
    let kind = kind_of(st.kind.load(Ordering::Relaxed));
    let path = match kind {
        Kind::Shelly => format!("/rpc/Switch.GetStatus?id={}", st.channel),
        Kind::Shelly1 => format!("/meter/{}", st.channel),
        Kind::Tasmota => "/cm?cmnd=Status%208".to_string(),
    };
    let body = http_get(&st.host, st.port, &path)?;
    parse_power(kind, &body)
}

/// Minimal HTTP/1.0 GET with 3 s timeouts; returns the body.
fn http_get(host: &str, port: u16, path: &str) -> Option<String> {
    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    s.set_write_timeout(Some(Duration::from_secs(3))).ok()?;
    // one write: an unbuffered write! would send each format piece as its own segment
    let req = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nUser-Agent: bedside\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).ok()?;
    let mut resp = Vec::new();
    let _ = s.take(16 * 1024).read_to_end(&mut resp);
    let resp = String::from_utf8_lossy(&resp);
    if !resp.starts_with("HTTP/1.") || resp.len() < 12 || resp.as_bytes()[9] != b'2' {
        return None;
    }
    let hdr_end = resp.find("\r\n\r\n")?;
    Some(resp[hdr_end + 4..].to_string())
}

/// Power in watts from the plug's JSON (the number after the kind's key).
pub fn parse_power(kind: Kind, body: &str) -> Option<f64> {
    let key = match kind {
        Kind::Shelly => "\"apower\"",
        Kind::Shelly1 => "\"power\"",
        Kind::Tasmota => "\"Power\"",
    };
    let at = body.find(key)? + key.len();
    let rest = body[at..].trim_start_matches([' ', ':']);
    let end = rest.find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+'))).unwrap_or(rest.len());
    let v: f64 = rest[..end].parse().ok()?;
    (v.is_finite() && (0.0..=100_000.0).contains(&v)).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_power_json() {
        assert_eq!(parse_power(Kind::Shelly, r#"{"id":0,"source":"init","output":true,"apower":12.3,"voltage":230.1}"#), Some(12.3));
        assert_eq!(parse_power(Kind::Shelly1, r#"{"power":101.5,"overpower":0.00,"is_valid":true}"#), Some(101.5));
        assert_eq!(parse_power(Kind::Tasmota, r#"{"StatusSNS":{"Time":"x","ENERGY":{"Total":1.2,"Power":87,"Voltage":231}}}"#), Some(87.0));
        assert_eq!(parse_power(Kind::Shelly, r#"{"power":5}"#), None);
    }

    #[test]
    fn polls_a_local_http_server() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 512];
            while !req.ends_with(b"\r\n\r\n") {
                let n = c.read(&mut buf).unwrap();
                assert!(n > 0);
                req.extend_from_slice(&buf[..n]);
            }
            assert!(String::from_utf8_lossy(&req).starts_with("GET /rpc/Switch.GetStatus?id=0 "));
            c.write_all(b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"apower\": 42.5}").unwrap();
        });
        let mut reg = Registry::new();
        let cfg = config::Plug { kind: "shelly".into(), url: format!("http://127.0.0.1:{port}/"), channel: 0, interval: 1 };
        let mut p = Plug::new(&cfg, &mut reg).unwrap();
        let mut s = Sample::new();
        p.sample(&mut s); // starts the thread
        srv.join().unwrap();
        for _ in 0..50 {
            s.reset(reg.count(), 0);
            p.sample(&mut s);
            if s.get(p.id) != crate::codec::MISSING {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(s.get(p.id), 425);
    }
}

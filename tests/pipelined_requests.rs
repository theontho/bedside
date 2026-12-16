//! End to end: a client that sends thousands of requests for the listening
//! sockets (`t`) at once does not cost the daemon its samples. The daemon is
//! a scratch one, with its own config, data and socket.
#![cfg(unix)]
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(dir: &Path) -> Daemon {
    let log = std::fs::File::create(dir.join("daemon.log")).unwrap();
    std::fs::write(dir.join("config.toml"), "").unwrap();
    let path = |n: &str| dir.join(n).to_str().unwrap().to_string();
    let bin = std::env::var("BEDSIDE_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bedside").to_string());
    let child = Command::new(bin)
        .args(["daemon", "--interval", "1", "--config", &path("config.toml"), "--data", &path("data"), "--socket", &path("s")])
        .env("XDG_CONFIG_HOME", dir.join("xdg"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("BEDSIDE_HELPER_SOCK", dir.join("no-helper"))
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    Daemon(child)
}

fn frame(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = ((payload.len() + 1) as u32).to_le_bytes().to_vec();
    b.push(ty);
    b.extend_from_slice(payload);
    b
}

fn read_frame(s: &mut UnixStream) -> (u8, Vec<u8>) {
    let mut h = [0u8; 4];
    s.read_exact(&mut h).unwrap();
    let mut b = vec![0u8; u32::from_le_bytes(h) as usize];
    s.read_exact(&mut b).unwrap();
    (b[0], b[1..].to_vec())
}

/// A connection past its hello.
fn connect(sock: &Path) -> UnixStream {
    let until = Instant::now() + Duration::from_secs(30);
    let mut s = loop {
        match UnixStream::connect(sock) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < until, "no daemon: {e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.write_all(&frame(b'a', &4u32.to_le_bytes())).unwrap();
    assert_eq!(read_frame(&mut s).0, b'A');
    s
}

#[test]
fn pipelined_listening_requests_do_not_hold_up_the_samples() {
    const REQUESTS: usize = 3000;
    let dir = std::env::temp_dir().join(format!("bedside-it-pipe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let s = Scratch(dir);
    let _d = start(&s.0);
    let sock = s.0.join("s");
    let mut sub = connect(&sock);
    sub.write_all(&frame(b's', b"")).unwrap();
    let mut flood = connect(&sock);
    // the time of each live sample, from the last one before the flood on
    let mut live = move || {
        loop {
            let (ty, p) = read_frame(&mut sub);
            if ty == b'L' {
                return i64::from_le_bytes(p[..8].try_into().unwrap()) / 1000;
            }
        }
    };
    let mut last = live();
    let flooder = std::thread::spawn(move || {
        let mut w = flood.try_clone().unwrap();
        let writer = std::thread::spawn(move || w.write_all(&frame(b't', &[0, 0]).repeat(REQUESTS)).unwrap());
        for _ in 0..REQUESTS {
            assert_eq!(read_frame(&mut flood).0, b'T');
        }
        writer.join().unwrap();
    });
    let mut samples = 0;
    // at least a few samples, and every one while requests are answered
    while !flooder.is_finished() || samples < 3 {
        let t = live();
        // one may be late on a loaded machine; a turn without an end lost
        // as many as 3000 looks at the sockets take
        assert!(t - last <= 3, "no sample for {} s", t - last);
        last = t;
        samples += 1;
        assert!(samples < 120, "the requests are not answered");
    }
    flooder.join().unwrap();
}

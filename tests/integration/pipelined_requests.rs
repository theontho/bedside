//! End to end: a client that sends thousands of requests for the listening
//! sockets (`t`) at once does not cost the daemon its samples. The daemon is
//! a scratch one, with its own config, data and socket.
use crate::common::{Scratch, frame, read_frame, spawn_daemon_interval};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// A connection past its hello.
fn connect(sock: &Path) -> UnixStream {
    let until = Instant::now() + Duration::from_secs(30);
    let mut delay = Duration::from_millis(10);
    let mut s = loop {
        match UnixStream::connect(sock) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < until, "no daemon: {e}"),
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(50));
    };
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    s.write_all(&frame(b'a', &4u32.to_le_bytes())).unwrap();
    assert_eq!(read_frame(&mut s).unwrap().0, b'A');
    s
}

#[test]
fn pipelined_listening_requests_do_not_hold_up_the_samples() {
    const REQUESTS: usize = 3000;
    let s = Scratch::new("pipe");
    let _d = spawn_daemon_interval(&s.0, "0.1");
    let sock = s.0.join("sock");
    let mut sub = connect(&sock);
    sub.write_all(&frame(b's', b"")).unwrap();
    let mut flood = connect(&sock);
    // the time of each live sample in Unix milliseconds, from the last one
    // before the flood on
    let mut live = move || {
        loop {
            let (ty, p) = read_frame(&mut sub).unwrap();
            if ty == b'L' {
                return i64::from_le_bytes(p[..8].try_into().unwrap());
            }
        }
    };
    let mut last = live();
    let flooder = std::thread::spawn(move || {
        let mut w = flood.try_clone().unwrap();
        let writer = std::thread::spawn(move || w.write_all(&frame(b't', &[0, 0]).repeat(REQUESTS)).unwrap());
        for _ in 0..REQUESTS {
            assert_eq!(read_frame(&mut flood).unwrap().0, b'T');
        }
        writer.join().unwrap();
    });
    let mut samples = 0;
    // at least a few samples, and every one while requests are answered
    while !flooder.is_finished() || samples < 3 {
        let t = live();
        // one may be late on a loaded machine; a turn without an end lost
        // as many as 3000 looks at the sockets take
        assert!(t - last <= 3_000, "no sample for {} ms", t - last);
        last = t;
        samples += 1;
        assert!(samples < 300, "the requests are not answered");
    }
    flooder.join().unwrap();
}

#[test]
fn stalled_clients_do_not_starve_healthy_info_and_resume_when_drained() {
    let s = Scratch::new("outcap");
    let _d = spawn_daemon_interval(&s.0, "0.1");
    let sock = s.0.join("sock");

    // Wait for at least one sample so queries return live series data.
    let mut sub = connect(&sock);
    sub.write_all(&frame(b's', b"")).unwrap();
    loop {
        let (ty, _) = read_frame(&mut sub).unwrap();
        if ty == b'L' {
            break;
        }
    }
    drop(sub);

    // Build a large QUERY frame (100_000 1s buckets of cpu -> ~400 KiB each;
    // 25 pipelined per client across 12 stalled clients exceeds MAX_TOTAL_OUT).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let mut q_payload = Vec::new();
    q_payload.extend_from_slice(&(now - 100_000).to_le_bytes());
    q_payload.extend_from_slice(&now.to_le_bytes());
    q_payload.extend_from_slice(&1u32.to_le_bytes());
    q_payload.extend_from_slice(&1u16.to_le_bytes());
    q_payload.extend_from_slice(&3u16.to_le_bytes());
    q_payload.extend_from_slice(b"cpu");
    let q = frame(b'c', &q_payload);
    let burst = q.repeat(25);

    let mut stalled = Vec::new();
    for _ in 0..12 {
        let mut c = connect(&sock);
        c.set_nonblocking(true).unwrap();
        let _ = c.write_all(&burst);
        stalled.push(c);
    }

    // Give the daemon a brief moment to fill up to MAX_TOTAL_OUT.
    std::thread::sleep(Duration::from_millis(150));

    // A healthy client asking INFO must still answer immediately (no starvation).
    let t0 = Instant::now();
    let mut healthy = connect(&sock);
    healthy.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    healthy.write_all(&frame(b'i', b"")).unwrap();
    let (ty, body) = read_frame(&mut healthy).unwrap();
    assert_eq!(ty, b'I');
    assert!(std::str::from_utf8(&body).unwrap().contains("proto="));
    assert!(t0.elapsed() < Duration::from_secs(2), "INFO took {:?}", t0.elapsed());

    // Send a QUERY on the healthy client, then close the stalled clients and
    // verify the paused query resumes and returns a complete COMPACT frame.
    healthy.write_all(&q).unwrap();
    drop(stalled);
    let (ty, body) = read_frame(&mut healthy).unwrap();
    assert_eq!(ty, b'C');
    assert!(!body.is_empty());
}

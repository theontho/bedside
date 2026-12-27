//! Encrypted sessions over TCP (the `remote` feature; docs/PROTOCOL.md,
//! "Encryption").
//!
//! A daemon that requires a token is answered with a Noise handshake:
//! `Noise_NNpsk0_25519_ChaChaPoly_SHA256`, with the token's secret as the
//! pre-shared key and a prologue that binds the handshake to the
//! connection's nonce and to the protocol versions both sides announced
//! ([`bedside_proto::auth::noise_prologue`]). The two messages
//! authenticate both sides (each proves it holds the secret), and the
//! ephemeral X25519 keys give every session its own keys, so a secret that
//! leaks later does not decrypt recorded sessions.
//!
//! Then every byte, both ways, is an encrypted record: `u16` length `n`
//! (little-endian), then `n` bytes of ChaCha20-Poly1305 ciphertext and
//! tag, a Noise transport message whose nonce is the count of records
//! before it in that direction. The frames of the protocol run inside, cut
//! across records anywhere. A record that does not verify (tampered with,
//! replayed, dropped or reordered) ends the connection.
//!
//! [`Channel`] is the record layer and [`Initiator`] the client's half of
//! the handshake. [`auth::Handshake`](crate::auth::Handshake) drives the
//! one and [`Conn`](crate::Conn) the other: a client needs neither
//! directly. The daemon's half is here too, for bedside's own daemon; it is
//! left out of these docs and is no stable API.
use bedside_proto::auth::{MAX_RECORD_PLAIN, NOISE_PARAMS, RECORD_HEADER, RECORD_TAG, Secret, record_size};
use std::fmt;
use std::io;
use std::panic::AssertUnwindSafe;

/// Why an encrypted session failed. Each ends the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecureError {
    /// a handshake message or record that does not decode
    Corrupt,
    /// a handshake message or record whose tag does not verify: changed on
    /// the way, replayed, out of order, or not from a holder of the secret
    Decrypt,
    /// 2^64 - 1 records in one direction: the counter would repeat
    Exhausted,
    /// the system's random source failed (no ephemeral key)
    Random,
}

impl fmt::Display for SecureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SecureError::Corrupt => "malformed encrypted message",
            SecureError::Decrypt => "encrypted message failed authentication",
            SecureError::Exhausted => "encrypted session used up its counter",
            SecureError::Random => "the system's random source failed",
        })
    }
}

impl std::error::Error for SecureError {}

impl From<SecureError> for io::Error {
    fn from(e: SecureError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e)
    }
}

fn map(e: snow::Error) -> SecureError {
    match e {
        snow::Error::Decrypt => SecureError::Decrypt,
        snow::Error::State(snow::error::StateProblem::Exhausted) => SecureError::Exhausted,
        snow::Error::Rng => SecureError::Random,
        _ => SecureError::Corrupt,
    }
}

fn builder<'a>(secret: &'a Secret, prologue: &'a [u8]) -> Result<snow::Builder<'a>, SecureError> {
    let params: snow::params::NoiseParams = NOISE_PARAMS.parse().map_err(map)?;
    snow::Builder::new(params).psk(0, secret).map_err(map)?.prologue(prologue).map_err(map)
}

// ------------------------------------------------------------- handshake

/// The client half of the handshake, between its message (`x`) and the
/// daemon's (`X`).
pub struct Initiator {
    hs: AssertUnwindSafe<snow::HandshakeState>,
}

impl fmt::Debug for Initiator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Initiator")
    }
}

impl Initiator {
    /// Start a handshake keyed by `secret`: the initiator and the first
    /// message (for the `x` frame).
    pub fn start(secret: &Secret, prologue: &[u8]) -> Result<(Initiator, Vec<u8>), SecureError> {
        Initiator::from_state(builder(secret, prologue)?.build_initiator().map_err(map)?)
    }

    /// [`Initiator::start`] with a fixed ephemeral key (test vectors).
    #[cfg(test)]
    fn start_fixed(secret: &Secret, prologue: &[u8], e: &[u8; 32]) -> Result<(Initiator, Vec<u8>), SecureError> {
        Initiator::from_state(builder(secret, prologue)?.fixed_ephemeral_key_for_testing_only(e).build_initiator().map_err(map)?)
    }

    fn from_state(mut hs: snow::HandshakeState) -> Result<(Initiator, Vec<u8>), SecureError> {
        let mut msg = vec![0u8; 64];
        let n = hs.write_message(&[], &mut msg).map_err(map)?;
        msg.truncate(n);
        Ok((Initiator { hs: AssertUnwindSafe(hs) }, msg))
    }

    /// Take the daemon's message (from the `X` frame): the session, or
    /// [`SecureError::Decrypt`] when the daemon did not prove it holds the
    /// secret (an impostor, or a message changed on the way).
    pub fn finish(mut self, msg: &[u8]) -> Result<Channel, SecureError> {
        let mut payload = [0u8; 64];
        // an empty payload: anything else is not our protocol
        if self.hs.read_message(msg, &mut payload).map_err(map)? != 0 {
            return Err(SecureError::Corrupt);
        }
        Channel::new(self.hs.0)
    }
}

/// The daemon half of the handshake: check the client's first message
/// against `secret` and answer it. Ok: the message for the `X` frame and
/// the session. [`SecureError::Decrypt`]: the client does not hold
/// `secret` (or the message was changed or belongs to another connection).
/// The check takes the same time for any wrong message.
#[doc(hidden)]
pub fn respond(secret: &Secret, prologue: &[u8], msg: &[u8]) -> Result<(Vec<u8>, Channel), SecureError> {
    respond_state(builder(secret, prologue)?.build_responder().map_err(map)?, msg)
}

#[cfg(test)]
fn respond_fixed(secret: &Secret, prologue: &[u8], msg: &[u8], e: &[u8; 32]) -> Result<(Vec<u8>, Channel), SecureError> {
    respond_state(builder(secret, prologue)?.fixed_ephemeral_key_for_testing_only(e).build_responder().map_err(map)?, msg)
}

fn respond_state(mut hs: snow::HandshakeState, msg: &[u8]) -> Result<(Vec<u8>, Channel), SecureError> {
    let mut payload = [0u8; 64];
    if hs.read_message(msg, &mut payload).map_err(map)? != 0 {
        return Err(SecureError::Corrupt);
    }
    let mut out = vec![0u8; 64];
    let n = hs.write_message(&[], &mut out).map_err(map)?;
    out.truncate(n);
    Ok((out, Channel::new(hs)?))
}

// --------------------------------------------------------------- records

/// An encrypted session's record layer: seals outgoing bytes into records
/// and opens incoming ones, each direction with its own key and counter.
pub struct Channel {
    // snow's states hold boxed ciphers that are not marked unwind safe,
    // which would take `UnwindSafe` from `Conn`, `Client` and the rest
    // (they had it in 0.3.0). A panic cannot leave one half-changed in a
    // way that matters: a record's counter moves on only once the record
    // is sealed or opened, and a record not finished is never sent or
    // handed on.
    ts: AssertUnwindSafe<snow::TransportState>,
    /// received ciphertext not opened yet (at most a record and a read)
    raw: Vec<u8>,
    raw_pos: usize,
}

impl fmt::Debug for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Channel {{ sent: {}, received: {} }}", self.ts.sending_nonce(), self.ts.receiving_nonce())
    }
}

impl Channel {
    fn new(hs: snow::HandshakeState) -> Result<Channel, SecureError> {
        Ok(Channel { ts: AssertUnwindSafe(hs.into_transport_mode().map_err(map)?), raw: Vec::new(), raw_pos: 0 })
    }

    /// Append `plain` to `wire` as records of at most
    /// [`MAX_RECORD_PLAIN`] bytes each (none for an empty `plain`).
    #[doc(hidden)]
    pub fn seal(&mut self, plain: &[u8], wire: &mut Vec<u8>) -> Result<(), SecureError> {
        wire.reserve(plain.len() + plain.len().div_ceil(MAX_RECORD_PLAIN) * (RECORD_HEADER + RECORD_TAG));
        for chunk in plain.chunks(MAX_RECORD_PLAIN) {
            let at = wire.len();
            wire.resize(at + RECORD_HEADER + chunk.len() + RECORD_TAG, 0);
            let n = match self.ts.write_message(chunk, &mut wire[at + RECORD_HEADER..]) {
                Ok(n) => n,
                Err(e) => {
                    wire.truncate(at);
                    return Err(map(e));
                }
            };
            // n = chunk + tag <= 65535
            wire[at..at + RECORD_HEADER].copy_from_slice(&(n as u16).to_le_bytes());
            wire.truncate(at + RECORD_HEADER + n);
        }
        Ok(())
    }

    /// Take received bytes (ciphertext as it came off the socket).
    #[doc(hidden)]
    pub fn push(&mut self, data: &[u8]) {
        if self.raw_pos > 0 {
            self.raw.drain(..self.raw_pos);
            self.raw_pos = 0;
        }
        self.raw.extend_from_slice(data);
    }

    /// Received bytes not opened yet.
    #[doc(hidden)]
    pub fn buffered(&self) -> usize {
        self.raw.len() - self.raw_pos
    }

    /// Open the complete records received, appending their plaintext to
    /// `plain`, while `plain` is shorter than `max` (one record can take it
    /// up to [`MAX_RECORD_PLAIN`] past it); the bytes opened. An error ends
    /// the session: nothing after it can be opened.
    #[doc(hidden)]
    pub fn open(&mut self, plain: &mut Vec<u8>, max: usize) -> Result<usize, SecureError> {
        let mut opened = 0;
        while plain.len() < max {
            let Some(size) = record_size(&self.raw[self.raw_pos..]).map_err(|_| SecureError::Corrupt)? else { break };
            let ct = &self.raw[self.raw_pos + RECORD_HEADER..self.raw_pos + size];
            let at = plain.len();
            plain.resize(at + ct.len() - RECORD_TAG, 0);
            match self.ts.read_message(ct, &mut plain[at..]) {
                Ok(n) => {
                    plain.truncate(at + n);
                    opened += n;
                }
                Err(e) => {
                    plain.truncate(at);
                    return Err(map(e));
                }
            }
            self.raw_pos += size;
        }
        if self.raw_pos == self.raw.len() {
            self.raw.clear();
            self.raw_pos = 0;
        }
        Ok(opened)
    }

    /// Records sealed so far (the sending counter).
    pub fn sent(&self) -> u64 {
        self.ts.sending_nonce()
    }

    /// Records opened so far (the receiving counter).
    pub fn received(&self) -> u64 {
        self.ts.receiving_nonce()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The types that hold a session keep the auto traits they had in
    /// 0.3.0 (cargo semver-checks turns every feature on).
    #[test]
    fn sessions_keep_the_auto_traits() {
        fn all<T: Send + Sync + Unpin + std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
        all::<Channel>();
        all::<Initiator>();
        all::<crate::Conn>();
        all::<crate::Client>();
        all::<crate::auth::Handshake>();
    }
    use bedside_proto::auth::{NOISE_MSG1_LEN, hex, noise_prologue};

    const S: Secret = [0x42; 32];

    fn pair() -> (Channel, Channel) {
        let p = noise_prologue(&[4, 0, 0, 0], &[2; 37], "laptop");
        let (i, m1) = Initiator::start(&S, &p).unwrap();
        assert_eq!(m1.len(), NOISE_MSG1_LEN);
        let (m2, server) = respond(&S, &p, &m1).unwrap();
        assert_eq!(m2.len(), 48);
        (i.finish(&m2).unwrap(), server)
    }

    #[test]
    fn records_round_trip_both_ways() {
        let (mut c, mut s) = pair();
        for len in [1, 5, MAX_RECORD_PLAIN - 1, MAX_RECORD_PLAIN, MAX_RECORD_PLAIN + 1, 200_000] {
            let data: Vec<u8> = (0..len).map(|i| (i * 7 + len) as u8).collect();
            let mut wire = Vec::new();
            c.seal(&data, &mut wire).unwrap();
            assert_eq!(wire.len(), len + len.div_ceil(MAX_RECORD_PLAIN) * 18);
            // fed a byte at a time and in odd pieces, the plaintext is the same
            let mut plain = Vec::new();
            for piece in wire.chunks(4093) {
                s.push(piece);
                s.open(&mut plain, usize::MAX).unwrap();
            }
            assert_eq!(plain, data);
            assert_eq!(s.buffered(), 0);
            let mut back = Vec::new();
            s.seal(&data[..len.min(300)], &mut back).unwrap();
            let mut plain = Vec::new();
            for b in &back {
                c.push(std::slice::from_ref(b));
                c.open(&mut plain, usize::MAX).unwrap();
            }
            assert_eq!(plain, data[..len.min(300)]);
        }
        let mut wire = Vec::new();
        c.seal(&[], &mut wire).unwrap();
        assert!(wire.is_empty(), "no empty records");
    }

    #[test]
    fn open_stops_at_max() {
        let (mut c, mut s) = pair();
        let mut wire = Vec::new();
        for _ in 0..3 {
            c.seal(&[1; 100], &mut wire).unwrap();
        }
        s.push(&wire);
        let mut plain = Vec::new();
        assert_eq!(s.open(&mut plain, 150).unwrap(), 200);
        assert_eq!(s.buffered(), 118);
        assert_eq!(s.open(&mut plain, 1000).unwrap(), 100);
        assert_eq!(plain.len(), 300);
    }

    /// A flipped bit anywhere, a replayed, dropped or reordered record, or
    /// a record from the other direction ends the session.
    #[test]
    fn tampering_replay_reorder_are_refused() {
        let (mut c, mut s) = pair();
        let mut r1 = Vec::new();
        c.seal(b"first", &mut r1).unwrap();
        let mut r2 = Vec::new();
        c.seal(b"second", &mut r2).unwrap();
        // baseline: the unchanged record opens cleanly in its own session
        let (mut c0, mut s0) = pair();
        let mut good0 = Vec::new();
        c0.seal(b"first", &mut good0).unwrap();
        s0.push(&good0);
        assert_eq!(s0.open(&mut Vec::new(), usize::MAX), Ok(5));
        for i in 0..r1.len() {
            // a fresh session for each change, its record sealed by its own sender
            let (mut c2, mut s2) = pair();
            let mut bad = Vec::new();
            c2.seal(b"first", &mut bad).unwrap();
            bad[i] ^= 0x10;
            s2.push(&bad);
            let r = s2.open(&mut Vec::new(), usize::MAX);
            if i < 2 {
                // a changed length header leaves a record that is short, long or too small
                assert!(r.is_err() || r == Ok(0), "byte {i}: {r:?}");
            } else {
                // tampered ciphertext or tag must fail decryption, never return Ok(0)
                assert_eq!(r, Err(SecureError::Decrypt), "byte {i}: {r:?}");
            }
        }
        // out of order: the second record first
        let mut plain = Vec::new();
        s.push(&r2);
        assert_eq!(s.open(&mut plain, usize::MAX), Err(SecureError::Decrypt));
        let (mut c, mut s) = pair();
        let mut r1 = Vec::new();
        c.seal(b"first", &mut r1).unwrap();
        s.push(&r1);
        s.open(&mut plain, usize::MAX).unwrap();
        // replayed
        s.push(&r1);
        assert_eq!(s.open(&mut plain, usize::MAX), Err(SecureError::Decrypt));
        // reflected: the server's own record back to it
        let (_, mut s) = pair();
        let mut own = Vec::new();
        s.seal(b"echo", &mut own).unwrap();
        s.push(&own);
        assert_eq!(s.open(&mut Vec::new(), usize::MAX), Err(SecureError::Decrypt));
        // a record too short to hold a tag
        let (_, mut s) = pair();
        s.push(&[16, 0]);
        assert_eq!(s.open(&mut Vec::new(), usize::MAX), Err(SecureError::Corrupt));
    }

    /// The wrong secret, a changed prologue (another connection's nonce,
    /// another version, another name) or a changed message fails the
    /// handshake on the side that checks it.
    #[test]
    fn handshake_binds_secret_and_prologue() {
        let p = noise_prologue(&[4, 0, 0, 0], &[2; 37], "laptop");
        let (_, m1) = Initiator::start(&S, &p).unwrap();
        let mut wrong = S;
        wrong[0] ^= 1;
        assert_eq!(respond(&wrong, &p, &m1).unwrap_err(), SecureError::Decrypt);
        for other in [
            noise_prologue(&[5, 0, 0, 0], &[2; 37], "laptop"),
            noise_prologue(&[4, 0, 0, 0], &[3; 37], "laptop"),
            noise_prologue(&[4, 0, 0, 0], &[2; 37], "laptoq"),
        ] {
            assert_eq!(respond(&S, &other, &m1).unwrap_err(), SecureError::Decrypt);
        }
        for i in 0..m1.len() {
            let mut bad = m1.clone();
            bad[i] ^= 4;
            assert!(respond(&S, &p, &bad).is_err(), "byte {i}");
        }
        assert!(respond(&S, &p, &m1[..40]).is_err());
        assert!(respond(&S, &p, &[]).is_err());
        // the daemon must prove the secret too: an answer keyed by another
        // secret fails
        let (i, _) = Initiator::start(&S, &p).unwrap();
        let (_, m1w) = Initiator::start(&wrong, &p).unwrap();
        let (m2, _) = respond(&wrong, &p, &m1w).unwrap();
        assert_eq!(i.finish(&m2).unwrap_err(), SecureError::Decrypt);
        let (i, m1) = Initiator::start(&S, &p).unwrap();
        let (mut m2, _) = respond(&S, &p, &m1).unwrap();
        m2[47] ^= 1;
        assert_eq!(i.finish(&m2).unwrap_err(), SecureError::Decrypt);
    }

    /// Known-answer test: the handshake and first records with fixed
    /// ephemeral keys, cross-checked against an independent Noise
    /// implementation (the Python `noiseprotocol` package, 0.3.1: see
    /// docs/PROTOCOL.md, "Test vectors"). Guards the wire format against a
    /// change in snow or in how bedside drives it.
    #[test]
    fn test_vector() {
        let secret: Secret = core::array::from_fn(|i| i as u8);
        let mut challenge = vec![4u8, 0, 0, 0, 2];
        challenge.extend((0..32).map(|i| 0xa0 + i as u8));
        let p = noise_prologue(&[4, 0, 0, 0], &challenge, "laptop");
        let ei: [u8; 32] = core::array::from_fn(|i| 0x10 + i as u8);
        let er: [u8; 32] = core::array::from_fn(|i| 0x50 + i as u8);
        let (i, m1) = Initiator::start_fixed(&secret, &p, &ei).unwrap();
        let (m2, mut server) = respond_fixed(&secret, &p, &m1, &er).unwrap();
        let mut client = i.finish(&m2).unwrap();
        let mut c2s = Vec::new();
        client.seal(b"\x01\x00\x00\x00i", &mut c2s).unwrap();
        let mut s2c = Vec::new();
        server.seal(b"\x05\x00\x00\x00Ihost", &mut s2c).unwrap();
        assert_eq!(hex(&m1), M1);
        assert_eq!(hex(&m2), M2);
        assert_eq!(hex(&c2s), C2S);
        assert_eq!(hex(&s2c), S2C);
    }

    const M1: &str = "d89e3bad79437dbed9f843418304f460ff05c7fe81fe4a9577a804cb9367ff669dd66392a4794671d3ccb18cf6ff07a6";
    const M2: &str = "392d174a38b3b1beafaf1fe824870841c5fa531bc6eafdb6402c124664488c1cdf7a1aadd90ecd84e1079a656076b305";
    const C2S: &str = "1500bb7c5ff2fee86bc8d9f087f3bc72720498ae926448";
    const S2C: &str = "19003b60d3786cbfe0dd592c851fc0f7b203b61aed763b24fed76e";
}

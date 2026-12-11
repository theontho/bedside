//! Column codec: integer series -> compact bytes (docs/FORMAT.md, "Column encoding").
//!
//!   presence   varint run count, then run lengths (present, missing, present, ...)
//!   mode       u8: 0 empty, 1 const, 2 frame-of-reference, 3 delta, 4 delta-of-delta
//!   payload    mode-specific header varints + Simple-8b words
//!
//! The encoder tries modes 2, 3 and 4 on the present values and keeps the
//! shortest (ties: the earlier mode), so its output is byte-identical to the
//! Zig implementation's.
use std::fmt;

/// Missing value marker inside i64 columns.
pub const MISSING: i64 = i64::MIN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corrupt;

impl fmt::Display for Corrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Corrupt")
    }
}
impl std::error::Error for Corrupt {}

impl From<Corrupt> for std::io::Error {
    fn from(_: Corrupt) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "Corrupt")
    }
}

#[inline]
pub fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
pub fn unzigzag(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

// ---------------------------------------------------------------- CRC32

/// CRC-32 (IEEE, as zlib and PNG), slicing-by-8: eight 256-entry tables,
/// eight bytes per step, then the plain byte-at-a-time table for the tail.
/// The standard library has no CRC-32; every port without one uses this
/// same hand-written algorithm.
const fn crc_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut k = 1;
        while k < 8 {
            t[k][i] = (t[k - 1][i] >> 8) ^ t[0][(t[k - 1][i] & 0xff) as usize];
            k += 1;
        }
        i += 1;
    }
    t
}
static CRC_TABLES: [[u32; 256]; 8] = crc_tables();

/// IEEE CRC32 (zlib/PNG).
pub fn crc32(data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut c = 0xFFFF_FFFFu32;
    let mut words = data.chunks_exact(8);
    for w in &mut words {
        let one = u32::from_le_bytes([w[0], w[1], w[2], w[3]]) ^ c;
        let two = u32::from_le_bytes([w[4], w[5], w[6], w[7]]);
        c = t[7][(one & 0xff) as usize]
            ^ t[6][((one >> 8) & 0xff) as usize]
            ^ t[5][((one >> 16) & 0xff) as usize]
            ^ t[4][(one >> 24) as usize]
            ^ t[3][(two & 0xff) as usize]
            ^ t[2][((two >> 8) & 0xff) as usize]
            ^ t[1][((two >> 16) & 0xff) as usize]
            ^ t[0][(two >> 24) as usize];
    }
    for &b in words.remainder() {
        c = t[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

// ---------------------------------------------------------------- writing

/// Little-endian and varint appends on a byte vector.
pub trait Put {
    fn varint(&mut self, v: u64);
    fn svarint(&mut self, v: i64) {
        self.varint(zigzag(v))
    }
    fn u16le(&mut self, v: u16);
    fn u32le(&mut self, v: u32);
    fn i32le(&mut self, v: i32);
    fn u64le(&mut self, v: u64);
    fn i64le(&mut self, v: i64);
    /// varint length + bytes
    fn vstr(&mut self, s: &[u8]);
}

impl Put for Vec<u8> {
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.push(v as u8);
    }
    fn u16le(&mut self, v: u16) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    fn u32le(&mut self, v: u32) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    fn i32le(&mut self, v: i32) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    fn u64le(&mut self, v: u64) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    fn i64le(&mut self, v: i64) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    fn vstr(&mut self, s: &[u8]) {
        self.varint(s.len() as u64);
        self.extend_from_slice(s);
    }
}

// ---------------------------------------------------------------- reading

/// Bounds-checked reader over a byte slice.
#[derive(Clone)]
pub struct Reader<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }
    pub fn rest(&self) -> usize {
        self.data.len() - self.pos
    }
    pub fn byte(&mut self) -> Result<u8, Corrupt> {
        let b = *self.data.get(self.pos).ok_or(Corrupt)?;
        self.pos += 1;
        Ok(b)
    }
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Corrupt> {
        if n > self.rest() {
            return Err(Corrupt);
        }
        self.pos += n;
        Ok(&self.data[self.pos - n..self.pos])
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N], Corrupt> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    pub fn u16le(&mut self) -> Result<u16, Corrupt> {
        Ok(u16::from_le_bytes(self.arr()?))
    }
    pub fn u32le(&mut self) -> Result<u32, Corrupt> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    pub fn i32le(&mut self) -> Result<i32, Corrupt> {
        Ok(i32::from_le_bytes(self.arr()?))
    }
    pub fn u64le(&mut self) -> Result<u64, Corrupt> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    pub fn i64le(&mut self) -> Result<i64, Corrupt> {
        Ok(i64::from_le_bytes(self.arr()?))
    }
    pub fn varint(&mut self) -> Result<u64, Corrupt> {
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                return Err(Corrupt);
            }
            v |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                return Err(Corrupt);
            }
        }
    }
    pub fn svarint(&mut self) -> Result<i64, Corrupt> {
        Ok(unzigzag(self.varint()?))
    }
    /// varint length + bytes
    pub fn vstr(&mut self) -> Result<&'a [u8], Corrupt> {
        let n = self.varint()?;
        if n > self.rest() as u64 {
            return Err(Corrupt);
        }
        self.take(n as usize)
    }
}

// ---------------------------------------------------------------- Simple-8b

const SEL_COUNT: [usize; 16] = [240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1];
const SEL_BITS: [u32; 16] = [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60];

pub const MAX_SIMPLE8B: u64 = (1 << 60) - 1;

#[inline]
fn bits_needed(v: u64) -> u32 {
    64 - v.leading_zeros()
}

/// Append Simple-8b words for `vals` (each must be <= MAX_SIMPLE8B).
/// Returns the number of words written.
pub fn simple8b_encode(out: &mut Vec<u8>, vals: &[u64]) -> usize {
    let mut i = 0;
    let mut words = 0;
    while i < vals.len() {
        let remaining = vals.len() - i;
        let mut sel = 0;
        while sel < 16 {
            // zero-run selectors only for full runs, so the decoder knows n
            if sel < 2 && remaining < SEL_COUNT[sel] {
                sel += 1;
                continue;
            }
            let n = SEL_COUNT[sel].min(remaining);
            let bits = SEL_BITS[sel];
            if vals[i..i + n].iter().all(|&v| bits_needed(v) <= bits) {
                break;
            }
            sel += 1;
        }
        assert!(sel < 16, "simple8b value exceeds 60 bits");
        let n = SEL_COUNT[sel].min(remaining);
        let mut word = (sel as u64) << 60;
        if sel >= 2 {
            let bits = SEL_BITS[sel];
            for (k, &v) in vals[i..i + n].iter().enumerate() {
                word |= v << (bits * k as u32);
            }
        }
        out.u64le(word);
        words += 1;
        i += n;
    }
    words
}

/// Decode exactly `out.len()` values from `nwords` words read from `r`.
pub fn simple8b_decode(r: &mut Reader, nwords: usize, out: &mut [u64]) -> Result<(), Corrupt> {
    let mut i = 0;
    for _ in 0..nwords {
        let word = r.u64le()?;
        let sel = (word >> 60) as usize;
        let n = SEL_COUNT[sel];
        let bits = SEL_BITS[sel];
        let take = n.min(out.len() - i);
        if take == 0 {
            return Err(Corrupt);
        }
        if sel < 2 {
            if n > out.len() - i {
                return Err(Corrupt);
            }
            out[i..i + n].fill(0);
        } else {
            let mask = (1u64 << bits) - 1;
            for (k, o) in out[i..i + take].iter_mut().enumerate() {
                *o = (word >> (bits * k as u32)) & mask;
            }
        }
        i += take;
    }
    if i != out.len() {
        return Err(Corrupt);
    }
    Ok(())
}

// ---------------------------------------------------------------- columns

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Mode {
    Empty = 0,
    Constant = 1,
    Frame = 2,
    Delta = 3,
    Dod = 4,
}

/// A value span of more than 2^60 cannot be expressed (never produced: stored
/// values are within i32).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overflow;

/// Scratch space reused across columns so steady-state encoding doesn't allocate.
#[derive(Default)]
pub struct Scratch {
    vals: Vec<i64>,
    u: Vec<u64>,
    runs: Vec<u8>,
    cand: Vec<u8>,
    best: Vec<u8>,
    words: Vec<u8>,
}

impl Scratch {
    pub fn new() -> Self {
        Self::default()
    }
}

fn encode_mode(u: &mut Vec<u64>, words: &mut Vec<u8>, out: &mut Vec<u8>, mode: Mode, vals: &[i64]) -> Result<(), Overflow> {
    u.clear();
    match mode {
        Mode::Empty | Mode::Constant => unreachable!(),
        Mode::Frame => {
            let lo = *vals.iter().min().unwrap();
            out.svarint(lo);
            u.extend(vals.iter().map(|&v| v.wrapping_sub(lo) as u64));
        }
        Mode::Delta => {
            out.svarint(vals[0]);
            u.extend(vals.windows(2).map(|w| zigzag(w[1].wrapping_sub(w[0]))));
        }
        Mode::Dod => {
            out.svarint(vals[0]);
            if vals.len() >= 2 {
                let mut pd = vals[1].wrapping_sub(vals[0]);
                out.svarint(pd);
                for w in vals[1..].windows(2) {
                    let d = w[1].wrapping_sub(w[0]);
                    u.push(zigzag(d.wrapping_sub(pd)));
                    pd = d;
                }
            }
        }
    }
    if u.iter().any(|&x| x > MAX_SIMPLE8B) {
        return Err(Overflow);
    }
    // the word count comes first, so encode into a side buffer
    words.clear();
    let n = simple8b_encode(words, u);
    out.varint(n as u64);
    out.extend_from_slice(words);
    Ok(())
}

/// Encode one column of `slots.len()` slots (MISSING = absent) onto `out`.
pub fn encode_column(s: &mut Scratch, out: &mut Vec<u8>, slots: &[i64]) -> Result<(), Overflow> {
    // presence runs
    s.vals.clear();
    s.runs.clear();
    let mut nruns = 0u64;
    let mut present = true;
    let mut run = 0u64;
    for &v in slots {
        let p = v != MISSING;
        if p != present {
            s.runs.varint(run);
            nruns += 1;
            run = 0;
            present = p;
        }
        run += 1;
        if p {
            s.vals.push(v);
        }
    }
    s.runs.varint(run);
    nruns += 1;
    out.varint(nruns);
    out.extend_from_slice(&s.runs);

    let vals = &s.vals;
    if vals.is_empty() {
        out.push(Mode::Empty as u8);
        return Ok(());
    }
    if vals.iter().all(|&v| v == vals[0]) {
        out.push(Mode::Constant as u8);
        out.svarint(vals[0]);
        return Ok(());
    }
    let mut best: Option<Mode> = None;
    for m in [Mode::Frame, Mode::Delta, Mode::Dod] {
        s.cand.clear();
        if encode_mode(&mut s.u, &mut s.words, &mut s.cand, m, vals).is_err() {
            continue;
        }
        if best.is_none() || s.cand.len() < s.best.len() {
            best = Some(m);
            std::mem::swap(&mut s.cand, &mut s.best);
        }
    }
    let m = best.ok_or(Overflow)?;
    out.push(m as u8);
    out.extend_from_slice(&s.best);
    Ok(())
}

fn read_words(r: &mut Reader, out: &mut [u64]) -> Result<(), Corrupt> {
    let nw = r.varint()?;
    if nw > (r.rest() / 8) as u64 {
        return Err(Corrupt);
    }
    simple8b_decode(r, nw as usize, out)
}

/// Decode a column into `out` (whose length is the slot count). `u` is scratch.
pub fn decode_column(r: &mut Reader, out: &mut [i64], u: &mut Vec<u64>) -> Result<(), Corrupt> {
    let nruns = r.varint()?;
    if nruns == 0 || nruns > out.len() as u64 + 1 {
        return Err(Corrupt);
    }
    let mut pos = 0usize;
    let mut present = true;
    let mut npresent = 0usize;
    for _ in 0..nruns {
        let run = r.varint()?;
        if run > (out.len() - pos) as u64 {
            return Err(Corrupt);
        }
        let n = run as usize;
        out[pos..pos + n].fill(if present { 0 } else { MISSING });
        if present {
            npresent += n;
        }
        pos += n;
        present = !present;
    }
    if pos != out.len() {
        return Err(Corrupt);
    }
    let mode = r.byte()?;
    if mode == Mode::Empty as u8 {
        return if npresent == 0 { Ok(()) } else { Err(Corrupt) };
    }
    if npresent == 0 {
        return Err(Corrupt);
    }
    u.clear();
    u.resize(npresent, 0);
    match mode {
        1 => {
            let c = r.svarint()?;
            u.fill(c as u64);
        }
        2 => {
            let lo = r.svarint()?;
            read_words(r, u)?;
            for v in u.iter_mut() {
                *v = lo.wrapping_add(*v as i64) as u64;
            }
        }
        3 => {
            let mut prev = r.svarint()?;
            read_words(r, &mut u[1..])?;
            u[0] = prev as u64;
            for v in u[1..].iter_mut() {
                prev = prev.wrapping_add(unzigzag(*v));
                *v = prev as u64;
            }
        }
        4 => {
            let mut prev = r.svarint()?;
            u[0] = prev as u64;
            if npresent >= 2 {
                let mut d = r.svarint()?;
                prev = prev.wrapping_add(d);
                u[1] = prev as u64;
                read_words(r, &mut u[2..])?;
                for v in u[2..].iter_mut() {
                    d = d.wrapping_add(unzigzag(*v));
                    prev = prev.wrapping_add(d);
                    *v = prev as u64;
                }
            } else {
                read_words(r, &mut [])?;
            }
        }
        _ => return Err(Corrupt),
    }
    let mut j = 0;
    for o in out.iter_mut() {
        if *o != MISSING {
            *o = u[j] as i64;
            j += 1;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- tests

/// Small deterministic PRNG for tests and the fuzz harness (xorshift64*).
pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    #[cfg(test)]
    pub fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo.wrapping_add(self.below((hi.wrapping_sub(lo) as u64).wrapping_add(1)) as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(slots: &[i64]) -> usize {
        let mut s = Scratch::new();
        let mut out = Vec::new();
        encode_column(&mut s, &mut out, slots).unwrap();
        let mut back = vec![0i64; slots.len()];
        let mut u = Vec::new();
        let mut r = Reader::new(&out);
        decode_column(&mut r, &mut back, &mut u).unwrap();
        assert_eq!(r.pos, out.len());
        assert_eq!(slots, &back[..]);
        out.len()
    }

    #[test]
    fn zigzag_and_crc() {
        for c in [0, 1, -1, 2, -2, i64::MAX, i64::MIN + 1, i64::MIN] {
            assert_eq!(c, unzigzag(zigzag(c)));
        }
        assert_eq!(zigzag(-1), 1);
        assert_eq!(zigzag(1), 2);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn crc_slicing_matches_bitwise() {
        fn bitwise(d: &[u8]) -> u32 {
            let mut c = 0xFFFF_FFFFu32;
            for &b in d {
                c ^= b as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
                }
            }
            c ^ 0xFFFF_FFFF
        }
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let buf: Vec<u8> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        for i in 0..400 {
            let off = i % 13;
            let len = (x.wrapping_mul(i as u64 + 1) >> 40) as usize % (buf.len() - off);
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let d = &buf[off..off + len];
            assert_eq!(crc32(d), bitwise(d));
        }
    }

    #[test]
    fn varint() {
        let cases = [0u64, 1, 127, 128, 300, 1 << 35, u64::MAX];
        let mut b = Vec::new();
        for c in cases {
            b.varint(c);
        }
        let mut r = Reader::new(&b);
        for c in cases {
            assert_eq!(c, r.varint().unwrap());
        }
        assert_eq!(r.varint(), Err(Corrupt));
    }

    #[test]
    fn simple8b_round_trip() {
        let mut rng = Rng(1);
        let vals: Vec<u64> =
            (0..1000).map(|i| if i % 97 < 50 { 0 } else { rng.next() >> (4 + rng.below(60)) }).collect();
        let mut b = Vec::new();
        let n = simple8b_encode(&mut b, &vals);
        let mut out = vec![0u64; 1000];
        simple8b_decode(&mut Reader::new(&b), n, &mut out).unwrap();
        assert_eq!(vals, out);
    }

    #[test]
    fn column_modes() {
        let mut c = vec![42i64; 3600];
        assert!(round_trip(&c) < 10);
        c.fill(MISSING);
        assert!(round_trip(&c) < 6);
        for (i, v) in c.iter_mut().enumerate() {
            *v = i as i64 * 7 + 1000;
        }
        assert!(round_trip(&c) < 150);
        for (i, v) in c.iter_mut().enumerate() {
            *v = if i % 600 < 30 { MISSING } else { (i % 17) as i64 };
        }
        round_trip(&c);
        round_trip(&[5]);
        round_trip(&[5, -9]);
        round_trip(&[MISSING, 3]);
        round_trip(&[i32::MAX as i64, i32::MIN as i64, 0, i32::MAX as i64]);
    }

    #[test]
    fn column_fuzz() {
        let mut rng = Rng(0xC0FFEE);
        for _ in 0..400 {
            let n = 1 + rng.below(4000) as usize;
            let style = rng.below(5);
            let amp = 1i64 << rng.below(40);
            let mut x = rng.range(-amp, amp);
            let slots: Vec<i64> = (0..n)
                .map(|_| {
                    x = match style {
                        0 => rng.range(-amp, amp),
                        1 => x.wrapping_add(rng.range(-3, 3)),
                        2 => x.wrapping_add(5),
                        3 => {
                            if rng.below(2) == 0 { 0 } else { amp }
                        }
                        _ => rng.range(i32::MIN as i64, i32::MAX as i64),
                    };
                    if rng.below(100) < 3 { MISSING } else { x }
                })
                .collect();
            round_trip(&slots);
        }
    }

    #[test]
    fn decode_garbage_never_panics() {
        let mut rng = Rng(7);
        let mut u = Vec::new();
        let mut out = vec![0i64; 500];
        for _ in 0..20000 {
            let n = rng.below(256) as usize;
            let bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            let m = 1 + rng.below(500) as usize;
            let _ = decode_column(&mut Reader::new(&bytes), &mut out[..m], &mut u);
        }
    }
}

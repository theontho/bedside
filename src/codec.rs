//! Column codec: integer series -> compact bytes (docs/FORMAT.md, "Column encoding").
//!
//!   presence   varint run count, then run lengths (present, missing, present, ...)
//!   mode       u8: 0 empty, 1 const, 2 frame-of-reference, 3 delta, 4 delta-of-delta
//!   payload    mode-specific header varints + Simple-8b words
//!
//! The encoder tries modes 2, 3 and 4 on the present values and keeps the
//! shortest (ties: the earlier mode), so the same values always encode to the
//! same bytes.
pub use bedside_proto::codec::{Corrupt, MISSING, Put, Reader, unzigzag, zigzag};

// ---------------------------------------------------------------- CRC32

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
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let c = t[s - 1][i];
            t[s][i] = (c >> 8) ^ t[0][(c & 0xff) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}
static CRC_TABLES: [[u32; 256]; 8] = crc_tables();

/// Slice-by-8 IEEE CRC32 (zlib/PNG), safe fallback on all architectures.
fn crc32_sw(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    let (chunks, rem) = data.as_chunks::<8>();
    for ch in chunks {
        c ^= u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]);
        let d = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
        c = CRC_TABLES[7][(c & 0xff) as usize]
            ^ CRC_TABLES[6][((c >> 8) & 0xff) as usize]
            ^ CRC_TABLES[5][((c >> 16) & 0xff) as usize]
            ^ CRC_TABLES[4][(c >> 24) as usize]
            ^ CRC_TABLES[3][(d & 0xff) as usize]
            ^ CRC_TABLES[2][((d >> 8) & 0xff) as usize]
            ^ CRC_TABLES[1][((d >> 16) & 0xff) as usize]
            ^ CRC_TABLES[0][(d >> 24) as usize];
    }
    for &b in rem {
        c = CRC_TABLES[0][((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32_aarch64(data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32b, __crc32d, __crc32h, __crc32w};
    let mut c = 0xFFFF_FFFFu32;
    let (chunks, mut rem) = data.as_chunks::<8>();
    for &ch in chunks {
        c = __crc32d(c, u64::from_le_bytes(ch));
    }
    if rem.len() >= 4 {
        c = __crc32w(c, u32::from_le_bytes(rem[..4].try_into().unwrap()));
        rem = &rem[4..];
    }
    if rem.len() >= 2 {
        c = __crc32h(c, u16::from_le_bytes(rem[..2].try_into().unwrap()));
        rem = &rem[2..];
    }
    if let Some(&b) = rem.first() {
        c = __crc32b(c, b);
    }
    c ^ 0xFFFF_FFFF
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "pclmulqdq,sse4.1")]
unsafe fn crc32_x86_pclmul(data: &[u8]) -> u32 {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_clmulepi64_si128, _mm_cvtsi32_si128, _mm_extract_epi32, _mm_loadu_si128, _mm_set_epi64x, _mm_srli_si128, _mm_xor_si128,
    };
    if data.len() < 64 {
        return crc32_sw(data);
    }
    // SAFETY: pclmulqdq + sse4.1 verified by caller; all pointer offsets are bounds-checked by len.
    unsafe {
        let fold4 = |x: __m128i, k: __m128i, y: __m128i| -> __m128i {
            let lo = _mm_clmulepi64_si128::<0x00>(x, k);
            let hi = _mm_clmulepi64_si128::<0x11>(x, k);
            _mm_xor_si128(_mm_xor_si128(lo, hi), y)
        };
        let k12 = _mm_set_epi64x(0x0001_c6e4_1596_i64, 0x0001_5444_2bd4_i64);
        let k34 = _mm_set_epi64x(0x0000_ccaa_009e_i64, 0x0001_7519_97d0_i64);
        let k5 = _mm_set_epi64x(0, 0x0001_63cd_6124_i64);
        let barrett = _mm_set_epi64x(0x0001_db71_0641_i64, 0x0001_f701_1641_i64);
        let mask32 = _mm_set_epi64x(0, 0xFFFF_FFFFi64);

        let ptr = data.as_ptr();
        let len = data.len();
        let mut x0 = _mm_xor_si128(_mm_loadu_si128(ptr.cast()), _mm_cvtsi32_si128(-1i32));
        let mut x1 = _mm_loadu_si128(ptr.add(16).cast());
        let mut x2 = _mm_loadu_si128(ptr.add(32).cast());
        let mut x3 = _mm_loadu_si128(ptr.add(48).cast());

        let mut off = 64usize;
        while off + 64 <= len {
            x0 = fold4(x0, k12, _mm_loadu_si128(ptr.add(off).cast()));
            x1 = fold4(x1, k12, _mm_loadu_si128(ptr.add(off + 16).cast()));
            x2 = fold4(x2, k12, _mm_loadu_si128(ptr.add(off + 32).cast()));
            x3 = fold4(x3, k12, _mm_loadu_si128(ptr.add(off + 48).cast()));
            off += 64;
        }
        x1 = fold4(x0, k34, x1);
        x2 = fold4(x1, k34, x2);
        let mut x = fold4(x2, k34, x3);
        while off + 16 <= len {
            x = fold4(x, k34, _mm_loadu_si128(ptr.add(off).cast()));
            off += 16;
        }
        // Reduce 128 bits -> 64 bits -> 32 bits via Barrett reduction.
        let a = _mm_xor_si128(_mm_clmulepi64_si128::<0x10>(x, k34), _mm_srli_si128::<8>(x));
        let b = _mm_xor_si128(_mm_clmulepi64_si128::<0x00>(_mm_and_si128(a, mask32), k5), _mm_srli_si128::<4>(a));
        let t1 = _mm_and_si128(_mm_clmulepi64_si128::<0x00>(_mm_and_si128(b, mask32), barrett), mask32);
        let t2 = _mm_clmulepi64_si128::<0x10>(t1, barrett);
        let mut c = _mm_extract_epi32::<1>(_mm_xor_si128(b, t2)) as u32;
        for &byte in &data[off..] {
            c = CRC_TABLES[0][((c ^ byte as u32) & 0xff) as usize] ^ (c >> 8);
        }
        c ^ 0xFFFF_FFFF
    }
}

/// IEEE CRC32 (zlib/PNG).
pub fn crc32(data: &[u8]) -> u32 {
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: ARMv8 CRC32 feature detected at runtime.
        return unsafe { crc32_aarch64(data) };
    }
    #[cfg(target_arch = "x86_64")]
    if data.len() >= 64 && std::arch::is_x86_feature_detected!("pclmulqdq") && std::arch::is_x86_feature_detected!("sse4.1") {
        // SAFETY: PCLMULQDQ and SSE4.1 features detected at runtime.
        return unsafe { crc32_x86_pclmul(data) };
    }
    crc32_sw(data)
}

// ---------------------------------------------------------------- Simple-8b

const SEL_COUNT: [usize; 16] = [240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1];
const SEL_BITS: [u32; 16] = [0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60];
const SEL_MASK: [u64; 16] = [
    0,
    0,
    (1u64 << 1) - 1,
    (1u64 << 2) - 1,
    (1u64 << 3) - 1,
    (1u64 << 4) - 1,
    (1u64 << 5) - 1,
    (1u64 << 6) - 1,
    (1u64 << 7) - 1,
    (1u64 << 8) - 1,
    (1u64 << 10) - 1,
    (1u64 << 12) - 1,
    (1u64 << 15) - 1,
    (1u64 << 20) - 1,
    (1u64 << 30) - 1,
    (1u64 << 60) - 1,
];

pub const MAX_SIMPLE8B: u64 = (1 << 60) - 1;

/// Append Simple-8b words for `vals` (each must be <= MAX_SIMPLE8B).
/// Returns the number of words written.
pub fn simple8b_encode(out: &mut Vec<u8>, vals: &[u64]) -> usize {
    let mut i = 0;
    let mut words = 0;
    while i < vals.len() {
        let remaining = vals.len() - i;
        // Walk selectors from 15 (n=1, 60 bits) down to 2 (n=60, 1 bit): as s
        // decreases, count grows and mask shrinks, so the first failure is the
        // exact boundary of the lowest valid selector in 2..16.
        let mut sel = 16usize;
        let mut or_acc = 0u64;
        let mut scanned = 0usize;
        let tail = &vals[i..];
        for s in (2..16).rev() {
            let n = SEL_COUNT[s].min(remaining);
            while scanned < n {
                or_acc |= tail[scanned];
                scanned += 1;
            }
            if or_acc <= SEL_MASK[s] {
                sel = s;
            } else {
                break;
            }
        }
        // Only check zero-run selectors (0: 240 zeros, 1: 120 zeros) when all
        // 60 values checked for sel 2 were zero and enough remain.
        if sel == 2 && or_acc == 0 && remaining >= 120 {
            let mut z = scanned;
            let limit = remaining.min(240);
            while z < limit && tail[z] == 0 {
                z += 1;
            }
            if z >= 240 {
                sel = 0;
            } else if z >= 120 {
                sel = 1;
            }
        }
        assert!(sel < 16, "simple8b value exceeds 60 bits");
        let n = SEL_COUNT[sel].min(remaining);
        let mut word = (sel as u64) << 60;
        if sel >= 2 {
            let bits = SEL_BITS[sel];
            let mut shift = 0u32;
            for &v in &tail[..n] {
                word |= v << shift;
                shift += bits;
            }
        }
        out.u64le(word);
        words += 1;
        i += n;
    }
    words
}

/// Unpack `COUNT` values of constant width `BITS` from a Simple-8b word into
/// `dst` (which must have length >= `COUNT`). Constant parameters let LLVM
/// unroll the shifts and bit-extracts into straight-line instructions.
#[inline(always)]
fn unpack_full<const COUNT: usize, const BITS: u32>(word: u64, dst: &mut [u64]) {
    let mask = (1u64 << BITS) - 1;
    let dst = &mut dst[..COUNT];
    let mut w = word;
    for o in dst {
        *o = w & mask;
        w >>= BITS;
    }
}

/// Decode exactly `out.len()` values from `nwords` words read from `r`.
pub fn simple8b_decode(r: &mut Reader, nwords: usize, out: &mut [u64]) -> Result<(), Corrupt> {
    let bytes = r.take(nwords.checked_mul(8).ok_or(Corrupt)?)?;
    let (chunks, _) = bytes.as_chunks::<8>();
    let mut i = 0;
    for &ch in chunks {
        let word = u64::from_le_bytes(ch);
        let sel = (word >> 60) as usize;
        let rem = out.len() - i;
        if rem == 0 {
            return Err(Corrupt);
        }
        let n = SEL_COUNT[sel];
        if sel < 2 {
            if n > rem {
                return Err(Corrupt);
            }
            out[i..i + n].fill(0);
            i += n;
            continue;
        }
        if rem >= n {
            let dst = &mut out[i..];
            match sel {
                2 => unpack_full::<60, 1>(word, dst),
                3 => unpack_full::<30, 2>(word, dst),
                4 => unpack_full::<20, 3>(word, dst),
                5 => unpack_full::<15, 4>(word, dst),
                6 => unpack_full::<12, 5>(word, dst),
                7 => unpack_full::<10, 6>(word, dst),
                8 => unpack_full::<8, 7>(word, dst),
                9 => unpack_full::<7, 8>(word, dst),
                10 => unpack_full::<6, 10>(word, dst),
                11 => unpack_full::<5, 12>(word, dst),
                12 => unpack_full::<4, 15>(word, dst),
                13 => unpack_full::<3, 20>(word, dst),
                14 => unpack_full::<2, 30>(word, dst),
                _ => dst[0] = word & SEL_MASK[15],
            }
            i += n;
        } else {
            let bits = SEL_BITS[sel];
            let mask = SEL_MASK[sel];
            let mut w = word;
            for o in &mut out[i..i + rem] {
                *o = w & mask;
                w >>= bits;
            }
            i += rem;
        }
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
    let mut or_all = 0u64;
    match mode {
        Mode::Empty | Mode::Constant => unreachable!(),
        Mode::Frame => {
            let lo = *vals.iter().min().unwrap();
            out.svarint(lo);
            u.reserve(vals.len());
            for &v in vals {
                let x = v.wrapping_sub(lo) as u64;
                or_all |= x;
                u.push(x);
            }
        }
        Mode::Delta => {
            out.svarint(vals[0]);
            u.reserve(vals.len().saturating_sub(1));
            for w in vals.windows(2) {
                let x = zigzag(w[1].wrapping_sub(w[0]));
                or_all |= x;
                u.push(x);
            }
        }
        Mode::Dod => {
            out.svarint(vals[0]);
            if vals.len() >= 2 {
                let mut pd = vals[1].wrapping_sub(vals[0]);
                out.svarint(pd);
                u.reserve(vals.len() - 2);
                for w in vals[1..].windows(2) {
                    let d = w[1].wrapping_sub(w[0]);
                    let x = zigzag(d.wrapping_sub(pd));
                    or_all |= x;
                    u.push(x);
                    pd = d;
                }
            }
        }
    }
    if or_all > MAX_SIMPLE8B {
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
    let mut first_val = 0i64;
    let mut all_same = true;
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
            if s.vals.is_empty() {
                first_val = v;
            } else if v != first_val {
                all_same = false;
            }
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
    if all_same {
        out.push(Mode::Constant as u8);
        out.svarint(first_val);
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
    let all_present = nruns == 1;
    let runs_reader = r.clone();
    let mut npresent = 0usize;
    if all_present {
        let run = r.varint()?;
        if run != out.len() as u64 {
            return Err(Corrupt);
        }
        npresent = out.len();
    } else {
        let mut pos = 0usize;
        let mut present = true;
        for _ in 0..nruns {
            let run = r.varint()?;
            if run > (out.len() - pos) as u64 {
                return Err(Corrupt);
            }
            let n = run as usize;
            if present {
                npresent += n;
            }
            pos += n;
            present = !present;
        }
        if pos != out.len() {
            return Err(Corrupt);
        }
    }
    let mode = r.byte()?;
    if mode == Mode::Empty as u8 {
        if npresent != 0 {
            return Err(Corrupt);
        }
        out.fill(MISSING);
        return Ok(());
    }
    if npresent == 0 {
        return Err(Corrupt);
    }
    if mode == 1 {
        let c = r.svarint()?;
        if all_present {
            out.fill(c);
        } else {
            let mut rr = runs_reader;
            let mut pos = 0usize;
            let mut present = true;
            for _ in 0..nruns {
                let n = rr.varint()? as usize;
                out[pos..pos + n].fill(if present { c } else { MISSING });
                pos += n;
                present = !present;
            }
        }
        return Ok(());
    }
    if all_present {
        // SAFETY: i64 and u64 have the same size and alignment, and every bit
        // pattern is valid for both; the values are rebuilt in place.
        let vals = unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u64>(), out.len()) };
        return decode_values(r, mode, vals);
    }
    u.clear();
    u.resize(npresent, 0);
    decode_values(r, mode, u)?;
    // Replay the validated presence runs in a single contiguous write pass:
    // avoids zeroing present slots beforehand and eliminates the per-slot branch.
    let mut rr = runs_reader;
    let mut pos = 0usize;
    let mut j = 0usize;
    let mut present = true;
    for _ in 0..nruns {
        let n = rr.varint()? as usize;
        if present {
            for (o, &v) in out[pos..pos + n].iter_mut().zip(&u[j..j + n]) {
                *o = v as i64;
            }
            j += n;
        } else {
            out[pos..pos + n].fill(MISSING);
        }
        pos += n;
        present = !present;
    }
    Ok(())
}

/// The payload of a mode 2, 3 or 4 column: its present values (at least
/// one), rebuilt in place in `vals` as i64 bit patterns.
fn decode_values(r: &mut Reader, mode: u8, vals: &mut [u64]) -> Result<(), Corrupt> {
    match mode {
        2 => {
            let lo = r.svarint()?;
            read_words(r, vals)?;
            for v in vals.iter_mut() {
                *v = lo.wrapping_add(*v as i64) as u64;
            }
        }
        3 => {
            let mut prev = r.svarint()?;
            read_words(r, &mut vals[1..])?;
            vals[0] = prev as u64;
            for v in vals[1..].iter_mut() {
                prev = prev.wrapping_add(unzigzag(*v));
                *v = prev as u64;
            }
        }
        4 => {
            let mut prev = r.svarint()?;
            vals[0] = prev as u64;
            if vals.len() >= 2 {
                let mut d = r.svarint()?;
                prev = prev.wrapping_add(d);
                vals[1] = prev as u64;
                read_words(r, &mut vals[2..])?;
                for v in vals[2..].iter_mut() {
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
    Ok(())
}

// ---------------------------------------------------------------- tests

/// Small deterministic PRNG for tests and the fuzz targets (xorshift64*).
#[cfg(any(test, fuzzing))]
pub struct Rng(pub u64);
#[cfg(any(test, fuzzing))]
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
        assert_eq!(r.pos(), out.len());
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
        let mut buf = Vec::with_capacity(4096);
        let mut s = 0x1234_5678_9abc_def0u64;
        for len in (0..=260).chain([511, 512, 513, 1000, 4096]) {
            while buf.len() < len {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
                buf.push((s >> 56) as u8);
            }
            assert_eq!(crc32(&buf[..len]), crc32_sw(&buf[..len]), "len={len}");
        }
        assert_eq!(crc32_sw(b"123456789"), 0xCBF4_3926);
        let sample: Vec<u8> = (0..1031).map(|i| (i * 37 + 13) as u8).collect();
        for len in [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 63, 64, 65, 1031] {
            assert_eq!(crc32(&sample[..len]), crc32_sw(&sample[..len]), "len={len}");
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
        let vals: Vec<u64> = (0..1000).map(|i| if i % 97 < 50 { 0 } else { rng.next() >> (4 + rng.below(60)) }).collect();
        let mut b = Vec::new();
        let n = simple8b_encode(&mut b, &vals);
        let mut out = vec![0u64; 1000];
        simple8b_decode(&mut Reader::new(&b), n, &mut out).unwrap();
        assert_eq!(vals, out);
    }

    #[test]
    fn simple8b_all_selectors_and_tails() {
        for sel in 0..16usize {
            let count = SEL_COUNT[sel];
            let mask = SEL_MASK[sel];
            // Test full word, multi-word, and partial tail lengths for every selector.
            let lens: &[usize] = if sel < 2 { &[count, count * 2] } else { &[1, count.saturating_sub(1).max(1), count, count + 1, count * 2 + 3] };
            for &len in lens {
                let vals: Vec<u64> = (0..len)
                    .map(|i| {
                        if sel < 2 {
                            0
                        } else if i == 0 {
                            mask
                        } else {
                            (i as u64).wrapping_mul(2654435761) & mask
                        }
                    })
                    .collect();
                let mut b = Vec::new();
                let nw = simple8b_encode(&mut b, &vals);
                let mut out = vec![u64::MAX; len];
                let mut r = Reader::new(&b);
                simple8b_decode(&mut r, nw, &mut out).unwrap();
                assert_eq!(r.rest(), 0);
                assert_eq!(out, vals, "sel={sel} len={len}");
            }
        }
        // Corrupt: zero-run selector exceeding remaining output length must fail.
        let mut bad = Vec::new();
        bad.u64le(0u64 << 60); // 240 zeros
        let mut short = vec![0u64; 100];
        assert_eq!(simple8b_decode(&mut Reader::new(&bad), 1, &mut short), Err(Corrupt));
        // Corrupt: extra word past output length must fail.
        let mut extra = Vec::new();
        extra.u64le((15u64 << 60) | 7);
        extra.u64le((15u64 << 60) | 8);
        let mut one = [0u64; 1];
        assert_eq!(simple8b_decode(&mut Reader::new(&extra), 2, &mut one), Err(Corrupt));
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
                            if rng.below(2) == 0 {
                                0
                            } else {
                                amp
                            }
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

//! Byte-level encoding shared by the protocol and bedside's on-disk
//! format: little-endian integers, LEB128 varints and zigzag svarints
//! ([`Put`] to write, [`Reader`] to read), and the [`Corrupt`] error a
//! reader returns on malformed input.
use std::fmt;

/// Missing value marker inside i64 columns (and in [`crate::query::Agg`] input).
pub const MISSING: i64 = i64::MIN;

/// Malformed input: a read past the end, a bad varint, a length or value
/// out of range.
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

/// Map a signed value to an unsigned one with small magnitudes small
/// (0, -1, 1, -2 … become 0, 1, 2, 3 …).
#[inline]
pub fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

/// The inverse of [`zigzag`].
#[inline]
pub fn unzigzag(u: u64) -> i64 {
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

// ---------------------------------------------------------------- writing

/// Little-endian and varint appends on a byte vector.
pub trait Put {
    /// Unsigned LEB128.
    fn varint(&mut self, v: u64);
    /// [`zigzag`], then [`Put::varint`].
    fn svarint(&mut self, v: i64) {
        self.varint(zigzag(v))
    }
    /// Little-endian u16.
    fn u16le(&mut self, v: u16);
    /// Little-endian u32.
    fn u32le(&mut self, v: u32);
    /// Little-endian i32.
    fn i32le(&mut self, v: i32);
    /// Little-endian u64.
    fn u64le(&mut self, v: u64);
    /// Little-endian i64.
    fn i64le(&mut self, v: i64);
    /// varint length + bytes
    fn vstr(&mut self, s: &[u8]);
}

impl Put for Vec<u8> {
    #[inline]
    fn varint(&mut self, mut v: u64) {
        if v < 0x80 {
            self.push(v as u8);
            return;
        }
        if v < 0x4000 {
            self.extend_from_slice(&[(v as u8) | 0x80, (v >> 7) as u8]);
            return;
        }
        let mut buf = [0u8; 10];
        let mut i = 0;
        while v >= 0x80 {
            buf[i] = (v as u8) | 0x80;
            v >>= 7;
            i += 1;
        }
        buf[i] = v as u8;
        self.extend_from_slice(&buf[..=i]);
    }
    #[inline]
    fn u16le(&mut self, v: u16) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    #[inline]
    fn u32le(&mut self, v: u32) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    #[inline]
    fn i32le(&mut self, v: i32) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    #[inline]
    fn u64le(&mut self, v: u64) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    #[inline]
    fn i64le(&mut self, v: i64) {
        self.extend_from_slice(&v.to_le_bytes())
    }
    #[inline]
    fn vstr(&mut self, s: &[u8]) {
        self.varint(s.len() as u64);
        self.extend_from_slice(s);
    }
}

// ---------------------------------------------------------------- reading

/// Bounds-checked reader over a byte slice.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `data`.
    #[inline]
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }
    /// The offset of the next byte to read (bytes read so far).
    #[inline]
    pub fn pos(&self) -> usize {
        self.pos
    }
    /// Bytes left to read.
    #[inline]
    pub fn rest(&self) -> usize {
        self.data.len() - self.pos
    }
    /// Unread tail slice (for fast-path multi-byte decoders).
    #[inline]
    pub(crate) fn remaining(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }
    /// Advance cursor by `n` bytes (caller must ensure `n <= self.rest()`).
    #[inline]
    pub(crate) fn advance(&mut self, n: usize) {
        debug_assert!(n <= self.rest());
        self.pos += n;
    }
    /// One byte.
    #[inline]
    pub fn byte(&mut self) -> Result<u8, Corrupt> {
        let b = *self.data.get(self.pos).ok_or(Corrupt)?;
        self.pos += 1;
        Ok(b)
    }
    /// The next `n` bytes.
    #[inline]
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Corrupt> {
        if n > self.rest() {
            return Err(Corrupt);
        }
        self.pos += n;
        Ok(&self.data[self.pos - n..self.pos])
    }
    #[inline]
    fn arr<const N: usize>(&mut self) -> Result<[u8; N], Corrupt> {
        Ok(self.take(N)?.try_into().unwrap())
    }
    /// A little-endian u16.
    #[inline]
    pub fn u16le(&mut self) -> Result<u16, Corrupt> {
        Ok(u16::from_le_bytes(self.arr()?))
    }
    /// A little-endian u32.
    #[inline]
    pub fn u32le(&mut self) -> Result<u32, Corrupt> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    /// A little-endian i32.
    #[inline]
    pub fn i32le(&mut self) -> Result<i32, Corrupt> {
        Ok(i32::from_le_bytes(self.arr()?))
    }
    /// A little-endian u64.
    #[inline]
    pub fn u64le(&mut self) -> Result<u64, Corrupt> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    /// A little-endian i64.
    #[inline]
    pub fn i64le(&mut self) -> Result<i64, Corrupt> {
        Ok(i64::from_le_bytes(self.arr()?))
    }
    /// An unsigned LEB128 value (at most 64 bits).
    #[inline]
    pub fn varint(&mut self) -> Result<u64, Corrupt> {
        let rest = &self.data[self.pos..];
        let &b0 = rest.first().ok_or(Corrupt)?;
        if b0 < 0x80 {
            self.pos += 1;
            return Ok(b0 as u64);
        }
        if let Some(&b1) = rest.get(1)
            && b1 < 0x80
        {
            self.pos += 2;
            return Ok(((b0 & 0x7f) as u64) | ((b1 as u64) << 7));
        }
        self.varint_slow()
    }
    #[cold]
    fn varint_slow(&mut self) -> Result<u64, Corrupt> {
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
    /// A [`zigzag`]ged varint.
    #[inline]
    pub fn svarint(&mut self) -> Result<i64, Corrupt> {
        Ok(unzigzag(self.varint()?))
    }
    /// varint length + bytes
    #[inline]
    pub fn vstr(&mut self) -> Result<&'a [u8], Corrupt> {
        let n = self.varint()?;
        if n > self.rest() as u64 {
            return Err(Corrupt);
        }
        self.take(n as usize)
    }
}

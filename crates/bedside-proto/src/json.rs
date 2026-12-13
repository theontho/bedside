//! Minimal JSON: a strict value parser and a writer, for the answers
//! that are JSON text (the jobs answer `J`, the coding agents' `G`;
//! [`crate::jobs`] and [`crate::agents`] read them into types). Rust's std
//! has no JSON; this keeps the crate free of dependencies.
//!
//! ```
//! use bedside_proto::json::{self, Value};
//!
//! let v = json::parse(r#"{"a": [1, 2.5, null], "b": "x"}"#).unwrap();
//! assert_eq!(v.str_of("b"), "x");
//! assert_eq!(v.get("a").and_then(Value::as_arr).map(<[Value]>::len), Some(3));
//! assert_eq!(json::quote("say \"hi\""), r#""say \"hi\"""#);
//! ```
use std::fmt::Write as _;

/// A JSON value. An object keeps its members in order, duplicates
/// included ([`Value::get`] finds the first).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// `null`
    Null,
    /// `true` or `false`
    Bool(bool),
    /// a number
    Num(f64),
    /// a string
    Str(String),
    /// an array
    Arr(Vec<Value>),
    /// an object: its members in order
    Obj(Vec<(String, Value)>),
}

impl Value {
    /// Member `key` of an object (None: not an object, or no such member).
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    /// The string, if it is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    /// The number, if it is one.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }
    /// The elements, if it is an array.
    pub fn as_arr(&self) -> Option<&[Value]> {
        match self {
            Value::Arr(a) => Some(a),
            _ => None,
        }
    }
    /// The bool, if it is one.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
    /// String field or "".
    pub fn str_of(&self, key: &str) -> &str {
        self.get(key).and_then(Value::as_str).unwrap_or("")
    }
    /// Number field or None.
    pub fn num_of(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(Value::as_f64)
    }

    /// The value as JSON text (numbers as Rust prints an f64: `3`, `0.25`;
    /// a number that is not finite as `null`).
    pub fn write(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Num(n) if n.is_finite() => {
                let _ = write!(out, "{n}");
            }
            Value::Num(_) => out.push_str("null"),
            Value::Str(t) => write_str(out, t),
            Value::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Value::Obj(kv) => {
                out.push('{');
                for (i, (k, v)) in kv.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_str(out, k);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

/// Text that is not one JSON value: the byte offset where reading
/// stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError(pub usize);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not JSON (at byte {})", self.0)
    }
}

impl std::error::Error for ParseError {}

/// Most nesting of arrays and objects [`parse`] reads.
pub const MAX_DEPTH: usize = 128;

/// Index of the first `"` or `\` in `b`, or `b.len()` if none (8-byte SWAR).
fn find_quote_or_bs(b: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const Q: u64 = LO * b'"' as u64;
    const BS: u64 = LO * b'\\' as u64;
    let mut i = 0;
    while i + 8 <= b.len() {
        let w = u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
        let xq = w ^ Q;
        let xbs = w ^ BS;
        let m = ((xq.wrapping_sub(LO) & !xq) | (xbs.wrapping_sub(LO) & !xbs)) & HI;
        if m != 0 {
            return i + (m.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\\' {
            return i;
        }
        i += 1;
    }
    b.len()
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

/// Parse `text` as one JSON value (whitespace around it allowed), nested
/// at most [`MAX_DEPTH`] deep. A lone surrogate escape reads as U+FFFD.
pub fn parse(text: &str) -> Result<Value, ParseError> {
    let mut p = P { s: text.as_bytes(), i: 0, depth: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != p.s.len() {
        return Err(ParseError(p.i));
    }
    Ok(v)
}

/// Parse `text` as one JSON value, skipping object members for which
/// `keep(obj_depth, key)` returns `false` (`obj_depth` is 0 for a top-level
/// object's keys, 1 for its direct child objects, etc.). Skipped members are
/// still syntax-checked and depth-checked identically to [`parse`], without
/// allocating strings, vectors, or subtrees.
pub fn parse_filtered(text: &str, mut keep: impl FnMut(usize, &str) -> bool) -> Result<Value, ParseError> {
    let mut p = P { s: text.as_bytes(), i: 0, depth: 0 };
    let v = p.value_filtered(&mut keep)?;
    p.ws();
    if p.i != p.s.len() {
        return Err(ParseError(p.i));
    }
    Ok(v)
}

impl<'a> P<'a> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn err<T>(&self) -> Result<T, ParseError> {
        Err(ParseError(self.i))
    }
    fn lit(&mut self, word: &[u8], v: Value) -> Result<Value, ParseError> {
        if self.s[self.i..].starts_with(word) {
            self.i += word.len();
            Ok(v)
        } else {
            self.err()
        }
    }
    fn skip_lit(&mut self, word: &[u8]) -> Result<(), ParseError> {
        if self.s[self.i..].starts_with(word) {
            self.i += word.len();
            Ok(())
        } else {
            self.err()
        }
    }
    fn value(&mut self) -> Result<Value, ParseError> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return self.err() };
        match c {
            b'{' => self.nested(|p| p.object()),
            b'[' => self.nested(|p| p.array()),
            b'"' => Ok(Value::Str(self.string()?)),
            b't' => self.lit(b"true", Value::Bool(true)),
            b'f' => self.lit(b"false", Value::Bool(false)),
            b'n' => self.lit(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err(),
        }
    }
    fn value_filtered(&mut self, keep: &mut impl FnMut(usize, &str) -> bool) -> Result<Value, ParseError> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return self.err() };
        match c {
            b'{' => self.nested(|p| p.object_filtered(keep)),
            b'[' => self.nested(|p| p.array_filtered(keep)),
            b'"' => Ok(Value::Str(self.string()?)),
            b't' => self.lit(b"true", Value::Bool(true)),
            b'f' => self.lit(b"false", Value::Bool(false)),
            b'n' => self.lit(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err(),
        }
    }
    fn skip_value(&mut self) -> Result<(), ParseError> {
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return self.err() };
        match c {
            b'{' => self.nested_unit(|p| p.skip_object()),
            b'[' => self.nested_unit(|p| p.skip_array()),
            b'"' => self.skip_string(),
            b't' => self.skip_lit(b"true"),
            b'f' => self.skip_lit(b"false"),
            b'n' => self.skip_lit(b"null"),
            b'-' | b'0'..=b'9' => self.number().map(|_| ()),
            _ => self.err(),
        }
    }
    fn nested(&mut self, f: impl FnOnce(&mut Self) -> Result<Value, ParseError>) -> Result<Value, ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.err();
        }
        let v = f(self);
        self.depth -= 1;
        v
    }
    fn nested_unit(&mut self, f: impl FnOnce(&mut Self) -> Result<(), ParseError>) -> Result<(), ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.err();
        }
        let v = f(self);
        self.depth -= 1;
        v
    }
    fn object(&mut self) -> Result<Value, ParseError> {
        self.i += 1;
        let mut kv = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Value::Obj(kv));
        }
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err();
            }
            let k = self.string()?;
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err();
            }
            self.i += 1;
            let v = self.value()?;
            kv.push((k, v));
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Obj(kv));
                }
                _ => return self.err(),
            }
        }
    }
    fn object_filtered(&mut self, keep: &mut impl FnMut(usize, &str) -> bool) -> Result<Value, ParseError> {
        self.i += 1;
        let obj_depth = self.depth - 1;
        let mut kv = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Value::Obj(kv));
        }
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err();
            }
            let k = self.string_cow()?;
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err();
            }
            self.i += 1;
            if keep(obj_depth, &k) {
                let v = self.value_filtered(keep)?;
                kv.push((k.into_owned(), v));
            } else {
                self.skip_value()?;
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Obj(kv));
                }
                _ => return self.err(),
            }
        }
    }
    fn skip_object(&mut self) -> Result<(), ParseError> {
        self.i += 1;
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return self.err();
            }
            self.skip_string()?;
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return self.err();
            }
            self.i += 1;
            self.skip_value()?;
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return self.err(),
            }
        }
    }
    fn array(&mut self) -> Result<Value, ParseError> {
        self.i += 1;
        let mut a = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(Value::Arr(a));
        }
        loop {
            a.push(self.value()?);
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Arr(a));
                }
                _ => return self.err(),
            }
        }
    }
    fn array_filtered(&mut self, keep: &mut impl FnMut(usize, &str) -> bool) -> Result<Value, ParseError> {
        self.i += 1;
        let mut a = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(Value::Arr(a));
        }
        loop {
            a.push(self.value_filtered(keep)?);
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Arr(a));
                }
                _ => return self.err(),
            }
        }
    }
    fn skip_array(&mut self) -> Result<(), ParseError> {
        self.i += 1;
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(());
        }
        loop {
            self.skip_value()?;
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(());
                }
                _ => return self.err(),
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, ParseError> {
        let h = self.s.get(self.i..self.i + 4).ok_or(ParseError(self.i))?;
        let v = u32::from_str_radix(std::str::from_utf8(h).map_err(|_| ParseError(self.i))?, 16).map_err(|_| ParseError(self.i))?;
        self.i += 4;
        Ok(v)
    }
    fn skip_string(&mut self) -> Result<(), ParseError> {
        self.i += 1;
        loop {
            let run = find_quote_or_bs(&self.s[self.i..]);
            self.i += run;
            let Some(&c) = self.s.get(self.i) else { return self.err() };
            self.i += 1;
            if c == b'"' {
                return Ok(());
            }
            let Some(&e) = self.s.get(self.i) else { return self.err() };
            self.i += 1;
            match e {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                b'u' => {
                    let _ = self.hex4()?;
                }
                _ => return self.err(),
            }
        }
    }
    fn string_cow(&mut self) -> Result<std::borrow::Cow<'a, str>, ParseError> {
        self.i += 1;
        let start = self.i;
        let run = find_quote_or_bs(&self.s[self.i..]);
        self.i += run;
        match self.s.get(self.i) {
            Some(&b'"') => {
                let slice = &self.s[start..self.i];
                self.i += 1;
                return std::str::from_utf8(slice).map(std::borrow::Cow::Borrowed).map_err(|_| ParseError(self.i));
            }
            None => return self.err(),
            _ => {}
        }
        let mut out = Vec::with_capacity(run + 16);
        out.extend_from_slice(&self.s[start..self.i]);
        self.string_rest(out).map(std::borrow::Cow::Owned)
    }
    fn string(&mut self) -> Result<String, ParseError> {
        self.string_cow().map(std::borrow::Cow::into_owned)
    }
    fn string_rest(&mut self, mut out: Vec<u8>) -> Result<String, ParseError> {
        loop {
            // copy the run up to the next quote or backslash in one go
            let run = find_quote_or_bs(&self.s[self.i..]);
            out.extend_from_slice(&self.s[self.i..self.i + run]);
            self.i += run;
            let Some(&c) = self.s.get(self.i) else { return self.err() };
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(out).map_err(|_| ParseError(self.i)),
                b'\\' => {
                    let Some(&e) = self.s.get(self.i) else { return self.err() };
                    self.i += 1;
                    let ch = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) && self.s[self.i..].starts_with(b"\\u") {
                                // a pair only with a low surrogate; else the
                                // high one is lone (U+FFFD) and the next
                                // escape stands on its own
                                let at = self.i;
                                self.i += 2;
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                } else {
                                    self.i = at;
                                }
                            }
                            // a lone surrogate is not a char: U+FFFD
                            char::from_u32(cp).unwrap_or('\u{fffd}')
                        }
                        _ => return self.err(),
                    };
                    let mut b = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut b).as_bytes());
                }
                _ => out.push(c),
            }
        }
    }
    fn number(&mut self) -> Result<Value, ParseError> {
        let st = self.i;
        while self.i < self.s.len() && matches!(self.s[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
            self.i += 1;
        }
        let t = std::str::from_utf8(&self.s[st..self.i]).unwrap();
        t.parse::<f64>().map(Value::Num).map_err(|_| ParseError(st))
    }
}

/// Append `s` as a JSON string literal.
pub fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `s` as a JSON string literal.
pub fn quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    write_str(&mut o, s);
    o
}

/// Reading typed answers: a member of the wrong type reads as missing.
pub(crate) mod read {
    use super::Value;

    /// The JSON text of `payload` as an object, or Corrupt.
    pub(crate) fn object(payload: &[u8]) -> Result<Value, crate::codec::Corrupt> {
        let text = std::str::from_utf8(payload).map_err(|_| crate::codec::Corrupt)?;
        match super::parse(text) {
            Ok(v @ Value::Obj(_)) => Ok(v),
            _ => Err(crate::codec::Corrupt),
        }
    }

    pub(crate) fn text(o: &Value, k: &str) -> String {
        o.str_of(k).to_string()
    }

    pub(crate) fn opt_text(o: &Value, k: &str) -> Option<String> {
        o.get(k).and_then(Value::as_str).map(str::to_string)
    }

    pub(crate) fn num(o: &Value, k: &str) -> Option<f64> {
        o.num_of(k).filter(|v| v.is_finite())
    }

    pub(crate) fn f(o: &Value, k: &str) -> f64 {
        num(o, k).unwrap_or(0.0)
    }

    /// A count: a negative, fractional or huge number reads as its
    /// nearest count (0 for a negative one).
    pub(crate) fn opt_u64(o: &Value, k: &str) -> Option<u64> {
        num(o, k).map(to_u64)
    }

    pub(crate) fn to_u64(v: f64) -> u64 {
        // `as` saturates: a negative number is 0, a huge one u64::MAX
        v.round() as u64
    }

    pub(crate) fn u(o: &Value, k: &str) -> u64 {
        opt_u64(o, k).unwrap_or(0)
    }

    pub(crate) fn opt_i64(o: &Value, k: &str) -> Option<i64> {
        num(o, k).map(|v| v.round() as i64)
    }

    pub(crate) fn i(o: &Value, k: &str) -> i64 {
        opt_i64(o, k).unwrap_or(0)
    }

    pub(crate) fn flag(o: &Value, k: &str) -> bool {
        o.get(k).and_then(Value::as_bool).unwrap_or(false)
    }

    pub(crate) fn arr<'a>(o: &'a Value, k: &str) -> &'a [Value] {
        o.get(k).and_then(Value::as_arr).unwrap_or(&[])
    }

    /// The objects of array `k` (other elements are skipped), read by `f`.
    pub(crate) fn objects<T>(o: &Value, k: &str, f: impl Fn(&Value) -> T) -> Vec<T> {
        arr(o, k).iter().filter(|v| matches!(v, Value::Obj(_))).map(f).collect()
    }

    /// The strings of array `k` (other elements are skipped).
    pub(crate) fn texts(o: &Value, k: &str) -> Vec<String> {
        arr(o, k).iter().filter_map(Value::as_str).map(str::to_string).collect()
    }
}

/// Writing typed answers as the daemon writes them.
pub(crate) mod write {
    use super::write_str;
    use std::fmt::Write as _;

    /// An object written member by member; `end` closes it.
    pub(crate) struct Obj<'a> {
        out: &'a mut String,
        first: bool,
    }

    impl<'a> Obj<'a> {
        pub(crate) fn new(out: &'a mut String) -> Obj<'a> {
            out.push('{');
            Obj { out, first: true }
        }

        /// The key and its colon: the caller writes the value.
        pub(crate) fn key(&mut self, k: &str) -> &mut String {
            if !std::mem::take(&mut self.first) {
                self.out.push(',');
            }
            write_str(self.out, k);
            self.out.push(':');
            self.out
        }

        pub(crate) fn text(&mut self, k: &str, v: &str) -> &mut Self {
            write_str(self.key(k), v);
            self
        }

        pub(crate) fn opt_text(&mut self, k: &str, v: Option<&str>) -> &mut Self {
            if let Some(v) = v {
                self.text(k, v);
            }
            self
        }

        pub(crate) fn int(&mut self, k: &str, v: impl std::fmt::Display) -> &mut Self {
            let _ = write!(self.key(k), "{v}");
            self
        }

        /// A number; `null` when not finite.
        pub(crate) fn num(&mut self, k: &str, v: f64) -> &mut Self {
            number(self.key(k), Some(v));
            self
        }

        /// A number or `null`.
        pub(crate) fn num_or_null(&mut self, k: &str, v: Option<f64>) -> &mut Self {
            number(self.key(k), v);
            self
        }

        /// A number, left out when None.
        pub(crate) fn opt_num(&mut self, k: &str, v: Option<f64>) -> &mut Self {
            if v.is_some() {
                number(self.key(k), v);
            }
            self
        }

        pub(crate) fn flag(&mut self, k: &str, v: bool) -> &mut Self {
            self.key(k).push_str(if v { "true" } else { "false" });
            self
        }

        pub(crate) fn texts(&mut self, k: &str, v: &[String]) -> &mut Self {
            let o = self.key(k);
            o.push('[');
            for (i, s) in v.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                write_str(o, s);
            }
            o.push(']');
            self
        }

        /// An array of numbers (`null` for None or one not finite).
        pub(crate) fn nums(&mut self, k: &str, v: impl IntoIterator<Item = Option<f64>>) -> &mut Self {
            let o = self.key(k);
            o.push('[');
            for (i, x) in v.into_iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                number(o, x);
            }
            o.push(']');
            self
        }

        /// An array of `items`, each written by `f`.
        pub(crate) fn list<T>(&mut self, k: &str, items: &[T], f: impl Fn(&mut String, &T)) -> &mut Self {
            let o = self.key(k);
            o.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    o.push(',');
                }
                f(o, x);
            }
            o.push(']');
            self
        }

        pub(crate) fn end(&mut self) {
            self.out.push('}');
        }
    }

    pub(crate) fn number(o: &mut String, v: Option<f64>) {
        match v {
            Some(x) if x.is_finite() => {
                let _ = write!(o, "{x}");
            }
            _ => o.push_str("null"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_and_escape() {
        let v = parse(r#"{"a": [1, 2.5, -3e2, true, null], "b": "x\"é\n", "c": {}}"#).unwrap();
        assert_eq!(v.get("a").unwrap().as_arr().unwrap().len(), 5);
        assert_eq!(v.get("a").unwrap().as_arr().unwrap()[2], Value::Num(-300.0));
        assert_eq!(v.str_of("b"), "x\"é\n");
        assert!(parse("[1,]").is_err());
        assert!(parse(&"[".repeat(1000)).is_err());
        assert_eq!(quote("a\"b\u{1}"), r#""a\"b\u0001""#);
        // runs between escapes, escapes at both ends, a surrogate pair
        assert_eq!(parse(r#""\tab\u00e9cd\\ef\ud83d\ude00""#), Ok(Value::Str("\tab\u{e9}cd\\ef\u{1f600}".into())));
        assert_eq!(parse(r#""abc"#), Err(ParseError(4)));
        assert_eq!(parse(r#""ab\"#), Err(ParseError(4)));
    }

    /// Regression (#56): a high surrogate followed by an escape that is not
    /// a low surrogate was merged with it into one wrong char.
    #[test]
    fn lone_surrogates_become_replacement_chars() {
        let s = |t: &str| parse(t).unwrap().as_str().unwrap().to_string();
        assert_eq!(s(r#""\ud83d\u0041""#), "\u{fffd}A");
        assert_eq!(s(r#""\ud83d\ud83d\ude00""#), "\u{fffd}\u{1f600}");
        assert_eq!(s(r#""\ud83d\n""#), "\u{fffd}\n");
        assert_eq!(s(r#""\ude00x\ud83d""#), "\u{fffd}x\u{fffd}");
        assert!(parse(r#""\ud83d\uZZZZ""#).is_err());
    }

    #[test]
    fn find_quote_or_bs_matches_scalar_at_all_offsets() {
        for len in 0..32 {
            let base = vec![b'a'; len];
            assert_eq!(find_quote_or_bs(&base), len);
            for pos in 0..len {
                for ch in *b"\"\\" {
                    let mut buf = base.clone();
                    buf[pos] = ch;
                    assert_eq!(find_quote_or_bs(&buf), pos, "len={len} pos={pos} ch={ch}");
                }
            }
        }
        // bytes near '"' (0x22) and '\\' (0x5c) and high bytes (>= 0x80)
        let tricky = [0x00u8, 0x01, 0x21, 0x23, 0x5b, 0x5d, 0x7f, 0x80, 0xff, 0x22, 0x5c];
        assert_eq!(find_quote_or_bs(&tricky), 9);
    }

    #[test]
    fn parse_filtered_skips_unwanted_and_validates_syntax() {
        let s = r#"{"type":"assistant","drop":{"nested":[1,"a\"b\\c\n\u0041",true,false,null]},"message":{"content":[{"text":"very long text with \"quotes\" and \\ slashes"}],"model":"m1","usage":{"input_tokens":42}}}"#;
        let v = parse_filtered(s, |d, k| match d {
            0 => k == "type" || k == "message",
            1 => k == "model" || k == "usage",
            _ => true,
        })
        .unwrap();
        assert_eq!(v.str_of("type"), "assistant");
        assert!(v.get("drop").is_none());
        let m = v.get("message").unwrap();
        assert!(m.get("content").is_none());
        assert_eq!(m.str_of("model"), "m1");
        assert_eq!(m.get("usage").unwrap().num_of("input_tokens"), Some(42.0));
        // Invalid syntax inside skipped subtrees is still rejected.
        assert!(parse_filtered(r#"{"skip":{"bad":[1,]},"keep":1}"#, |_, k| k == "keep").is_err());
        assert!(parse_filtered(r#"{"skip":"\z","keep":1}"#, |_, k| k == "keep").is_err());
        assert!(parse_filtered(r#"{"skip":"\u123","keep":1}"#, |_, k| k == "keep").is_err());
        // Depth limit applies inside skipped subtrees too.
        let deep = format!(r#"{{"skip":{}{},"keep":1}}"#, "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1));
        assert!(parse_filtered(&deep, |_, k| k == "keep").is_err());
    }
}

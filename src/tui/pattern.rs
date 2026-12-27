//! What the filter of the process box matches: a piece of text, or after a
//! `!` (as in btop) a small regular expression. Both ignore case.
//!
//! The expressions know literals, `.`, `[a-z]`, `[^a-z]`, `^`, `$`, `|`,
//! `( )`, `*`, `+`, `?`, and `\d` `\w` `\s` (`\D` `\W` `\S`: the
//! opposite); a backslash before anything that is not a letter or digit
//! takes it as it is. Matching runs every alternative at once, so its time is at most
//! pattern × text, whatever the pattern.

/// Character class: inline 128-bit case-folded ASCII bitmap (already accounting
/// for negation) plus non-ASCII ranges only when present.
struct CharSet {
    /// Bit `b` (0..128) is 1 iff ASCII byte `b` matches this step.
    ascii: [u64; 2],
    /// Ranges containing at least one non-ASCII char (`hi >= '\u{80}'`).
    /// An empty `Box<[(char, char)]>` performs no heap allocation.
    extra: Box<[(char, char)]>,
    not: bool,
}

impl CharSet {
    fn from_ranges(ranges: &[(char, char)], not: bool) -> Self {
        let mut ascii = [0u64; 2];
        for b in 0u8..128 {
            let ch = b as char;
            let lo = b.to_ascii_lowercase() as char;
            let up = b.to_ascii_uppercase() as char;
            if ranges.iter().any(|&(a, hi)| (a..=hi).contains(&ch) || (a..=hi).contains(&lo) || (a..=hi).contains(&up)) {
                ascii[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
        }
        if not {
            ascii[0] = !ascii[0];
            ascii[1] = !ascii[1];
        }
        let non_ascii: Vec<(char, char)> = ranges.iter().copied().filter(|&(_, hi)| !hi.is_ascii()).collect();
        CharSet { ascii, extra: non_ascii.into_boxed_slice(), not }
    }

    fn single(c: char) -> Self {
        if c.is_ascii() {
            let mut ascii = [0u64; 2];
            let lo = (c as u8).to_ascii_lowercase();
            let up = (c as u8).to_ascii_uppercase();
            ascii[(lo >> 6) as usize] |= 1u64 << (lo & 63);
            ascii[(up >> 6) as usize] |= 1u64 << (up & 63);
            CharSet { ascii, extra: Box::new([]), not: false }
        } else {
            CharSet::from_ranges(&[(c, c)], false)
        }
    }

    #[inline]
    fn matches_ascii(&self, b: u8) -> bool {
        debug_assert!(b < 128);
        ((self.ascii[(b >> 6) as usize] >> (b & 63)) & 1) != 0
    }

    #[inline]
    fn matches_char(&self, c: char) -> bool {
        if c.is_ascii() {
            return self.matches_ascii(c as u8);
        }
        self.matches_non_ascii(c)
    }

    #[cold]
    fn matches_non_ascii(&self, c: char) -> bool {
        let lo = c.to_lowercase().next().unwrap_or(c);
        let up = c.to_uppercase().next().unwrap_or(c);
        let in_set = [c, lo, up]
            .into_iter()
            .any(|x| if x.is_ascii() { self.matches_ascii(x as u8) != self.not } else { self.extra.iter().any(|&(a, b)| (a..=b).contains(&x)) });
        in_set != self.not
    }
}

/// One step of a compiled expression.
enum Step {
    /// `.`: matches any single character.
    Any,
    Set(CharSet),
    Start,
    End,
    /// go on at both
    Split(usize, usize),
    Jump(usize),
    Match,
}

/// Reusable NFA workspace to avoid per-match heap allocations when filtering
/// many strings with the same or changing regexes.
#[derive(Default)]
pub(super) struct RegexScratch {
    now: Vec<usize>,
    next: Vec<usize>,
    todo: Vec<usize>,
    seen: Vec<u32>,
    stamp: u32,
}

impl RegexScratch {
    #[inline]
    fn prepare(&mut self, prog_len: usize) {
        if self.seen.len() < prog_len {
            self.seen.resize(prog_len, 0);
        }
        self.now.clear();
        self.next.clear();
        self.todo.clear();
    }

    #[inline]
    fn next_stamp(&mut self) -> u32 {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.seen.fill(0);
            self.stamp = 1;
        }
        self.stamp
    }
}

/// Bit-parallel NFA for ASCII strings when the regex has 1..=64 consuming steps
/// (covers all TUI process filters). Represents the entire active state set in a
/// single `u64` register and collapses active `.*` self-loops into `permanent`.
struct BitNfa {
    char_mask: [u64; 128],
    follow: [u64; 64],
    start0_mask: u64,
    start_mask: u64,
    accept_after: u64,
    accept_at_end: u64,
    sticky_any: u64,
    start0_matches_empty: bool,
    start0_matches_non_empty: bool,
    start_matches_end: bool,
    start_matches_empty: bool,
}

impl BitNfa {
    fn build(prog: &[Step]) -> Option<Box<Self>> {
        let mut step_to_bit = vec![u8::MAX; prog.len()];
        let mut bit_to_step = [0usize; 64];
        let mut n = 0usize;
        for (i, st) in prog.iter().enumerate() {
            if matches!(st, Step::Any | Step::Set(_)) {
                if n == 64 {
                    return None;
                }
                step_to_bit[i] = n as u8;
                bit_to_step[n] = i;
                n += 1;
            }
        }
        if n == 0 {
            return None;
        }
        let mut seen = vec![0u32; prog.len()];
        let mut todo = Vec::new();
        let mut stamp = 0u32;
        let mut closure = |start: usize, at_start: bool, at_end: bool| -> (u64, bool) {
            stamp += 1;
            let mut mask = 0u64;
            let mut matched = false;
            todo.clear();
            let mut p = start;
            loop {
                if seen[p] != stamp {
                    seen[p] = stamp;
                    match &prog[p] {
                        Step::Match => matched = true,
                        Step::Jump(a) => {
                            p = *a;
                            continue;
                        }
                        Step::Split(a, b) => {
                            todo.push(*b);
                            p = *a;
                            continue;
                        }
                        Step::Start if at_start => {
                            p += 1;
                            continue;
                        }
                        Step::End if at_end => {
                            p += 1;
                            continue;
                        }
                        Step::Any | Step::Set(_) => {
                            mask |= 1u64 << step_to_bit[p];
                        }
                        Step::Start | Step::End => {}
                    }
                }
                match todo.pop() {
                    Some(next_p) => p = next_p,
                    None => break,
                }
            }
            (mask, matched)
        };

        let (start0_mask, start0_matches_non_empty) = closure(0, true, false);
        let (_, start0_matches_empty) = closure(0, true, true);
        let (start_mask, start_matches_empty) = closure(0, false, false);
        let (_, start_matches_end) = closure(0, false, true);

        let mut follow = [0u64; 64];
        let mut accept_after = 0u64;
        let mut accept_at_end = 0u64;
        let mut sticky_any = 0u64;
        let mut char_mask = [0u64; 128];

        for (k, &p) in bit_to_step[..n].iter().enumerate() {
            let bit = 1u64 << k;
            let (fl, acc_mid) = closure(p + 1, false, false);
            let (_, acc_end) = closure(p + 1, false, true);
            follow[k] = fl;
            if acc_mid {
                accept_after |= bit;
            }
            if acc_end {
                accept_at_end |= bit;
            }
            match &prog[p] {
                Step::Any => {
                    if (fl & bit) != 0 {
                        sticky_any |= bit;
                    }
                    for m in &mut char_mask {
                        *m |= bit;
                    }
                }
                Step::Set(cs) => {
                    let mut lo = cs.ascii[0];
                    while lo != 0 {
                        let b = lo.trailing_zeros() as usize;
                        lo &= lo - 1;
                        char_mask[b] |= bit;
                    }
                    let mut hi = cs.ascii[1];
                    while hi != 0 {
                        let b = 64 + hi.trailing_zeros() as usize;
                        hi &= hi - 1;
                        char_mask[b] |= bit;
                    }
                }
                _ => {}
            }
        }

        Some(Box::new(BitNfa {
            char_mask,
            follow,
            start0_mask,
            start_mask,
            accept_after,
            accept_at_end,
            sticky_any,
            start0_matches_empty,
            start0_matches_non_empty,
            start_matches_end,
            start_matches_empty,
        }))
    }

    #[inline]
    fn is_match_ascii(&self, bytes: &[u8]) -> bool {
        if self.start_matches_empty {
            return true;
        }
        let Some((&last_b, head)) = bytes.split_last() else {
            return self.start0_matches_empty;
        };
        if self.start0_matches_non_empty {
            return true;
        }
        let mut active = self.start0_mask;
        let mut permanent = self.start_mask;
        let mut sticky_seen = 0u64;
        let mut ns = active & self.sticky_any;
        while ns != 0 {
            let k = ns.trailing_zeros() as usize;
            ns &= ns - 1;
            sticky_seen |= 1u64 << k;
            let fk = self.follow[k];
            permanent |= fk;
            ns |= fk & self.sticky_any & !sticky_seen;
        }
        for &b in head {
            let raw = active & self.char_mask[b as usize];
            if (raw & self.accept_after) != 0 {
                return true;
            }
            let mut m = raw & !sticky_seen;
            if m == 0 {
                active = permanent;
                if active == 0 {
                    return self.start_matches_end;
                }
                continue;
            }
            let mut next = permanent;
            while m != 0 {
                let k = m.trailing_zeros() as usize;
                m &= m - 1;
                next |= self.follow[k];
            }
            let mut ns = next & self.sticky_any & !sticky_seen;
            while ns != 0 {
                let k = ns.trailing_zeros() as usize;
                ns &= ns - 1;
                sticky_seen |= 1u64 << k;
                let fk = self.follow[k];
                permanent |= fk;
                next |= fk;
                ns |= fk & self.sticky_any & !sticky_seen;
            }
            active = next;
        }
        let raw = active & self.char_mask[last_b as usize];
        if (raw & (self.accept_after | self.accept_at_end)) != 0 {
            return true;
        }
        self.start_matches_end
    }
}

pub(super) struct Regex {
    prog: Vec<Step>,
    /// Fast 64-state bit-parallel NFA for ASCII haystacks (<= 64 consuming steps).
    bit_nfa: Option<Box<BitNfa>>,
    /// True when state 0 cannot advance or match at any position > 0.
    anchored_start: bool,
    /// Consuming steps (`Any` / `Set`) reachable from state 0 at position > 0.
    start_steps: Box<[usize]>,
    /// Union of ASCII match bitmaps for `start_steps` (for fast-skip when `now` is empty).
    start_ascii: [u64; 2],
    /// State 0 reaches `Match` at position > 0 when at end of input (e.g. `$`, `a?$`).
    start_matches_end: bool,
    /// State 0 reaches `Match` unconditionally without consuming input (e.g. `""`, `a*`).
    start_matches_empty: bool,
}

const DIGIT: &[(char, char)] = &[('0', '9')];
const WORD: &[(char, char)] = &[('0', '9'), ('a', 'z'), ('A', 'Z'), ('_', '_')];
const SPACE: &[(char, char)] = &[(' ', ' '), ('\t', '\r')];

struct Parser<'a> {
    it: std::iter::Peekable<std::str::Chars<'a>>,
    prog: Vec<Step>,
}

impl Parser<'_> {
    /// `a|b|c`, up to a `)` or the end.
    fn alternatives(&mut self) -> Option<()> {
        let start = self.prog.len();
        let mut ends = Vec::new();
        self.sequence()?;
        while self.it.next_if_eq(&'|').is_some() {
            // the part so far becomes the first way of a split
            insert(&mut self.prog, start, Step::Split(start + 1, 0));
            for e in &mut ends {
                *e += 1;
            }
            ends.push(self.prog.len());
            self.prog.push(Step::Jump(0));
            let next = self.prog.len();
            self.prog[start] = Step::Split(start + 1, next);
            self.sequence()?;
        }
        let end = self.prog.len();
        for e in ends {
            self.prog[e] = Step::Jump(end);
        }
        Some(())
    }

    fn sequence(&mut self) -> Option<()> {
        while let Some(&c) = self.it.peek() {
            if c == '|' || c == ')' {
                break;
            }
            self.it.next();
            let at = self.prog.len();
            match c {
                '(' => {
                    self.alternatives()?;
                    self.it.next_if_eq(&')')?;
                }
                '[' => self.set()?,
                '.' => self.prog.push(Step::Any),
                '^' => self.prog.push(Step::Start),
                '$' => self.prog.push(Step::End),
                '\\' => {
                    let (ranges, not) = escape(self.it.next()?)?;
                    self.prog.push(Step::Set(CharSet::from_ranges(&ranges, not)));
                }
                '*' | '+' | '?' => return None,
                c => self.prog.push(Step::Set(CharSet::single(c))),
            }
            while let Some(r) = self.it.next_if(|c| matches!(c, '*' | '+' | '?')) {
                if r == '+' {
                    let next = self.prog.len() + 1;
                    self.prog.push(Step::Split(at, next));
                    continue;
                }
                insert(&mut self.prog, at, Step::Jump(0));
                if r == '*' {
                    self.prog.push(Step::Jump(at));
                }
                self.prog[at] = Step::Split(at + 1, self.prog.len());
            }
        }
        Some(())
    }

    /// The inside of `[...]`; a `]` or `-` first or a `-` last is itself.
    fn set(&mut self) -> Option<()> {
        let not = self.it.next_if_eq(&'^').is_some();
        let mut ranges: Vec<(char, char)> = Vec::new();
        let mut first = true;
        loop {
            let mut c = self.it.next()?;
            if c == ']' && !first {
                break;
            }
            first = false;
            if c == '\\' {
                let (r, inverse) = escape(self.it.next()?)?;
                if inverse {
                    return None;
                }
                if r.len() != 1 || r[0].0 != r[0].1 {
                    ranges.extend(r);
                    continue;
                }
                c = r[0].0;
            }
            if self.it.peek() == Some(&'-') {
                self.it.next();
                let hi = match *self.it.peek()? {
                    ']' => {
                        ranges.extend([(c, c), ('-', '-')]);
                        continue;
                    }
                    '\\' => {
                        self.it.next();
                        let (r, inverse) = escape(self.it.next()?)?;
                        if inverse || r.len() != 1 || r[0].0 != r[0].1 {
                            return None;
                        }
                        r[0].0
                    }
                    _ => self.it.next()?,
                };
                if hi < c {
                    return None;
                }
                ranges.push((c, hi));
            } else {
                ranges.push((c, c));
            }
        }
        self.prog.push(Step::Set(CharSet::from_ranges(&ranges, not)));
        Some(())
    }
}

/// What `\c` stands for: its ranges, and whether it is all but them.
fn escape(c: char) -> Option<(Vec<(char, char)>, bool)> {
    let set = match c.to_ascii_lowercase() {
        'd' => DIGIT,
        'w' => WORD,
        's' => SPACE,
        _ if c.is_alphanumeric() => return None,
        _ => return Some((vec![(c, c)], false)),
    };
    Some((set.to_vec(), c.is_ascii_uppercase()))
}

/// Insert `s` at `at`, the targets behind it moved along.
fn insert(prog: &mut Vec<Step>, at: usize, s: Step) {
    let moved = |t: &mut usize| *t += usize::from(*t >= at);
    for p in prog[at..].iter_mut() {
        match p {
            Step::Split(a, b) => {
                moved(a);
                moved(b);
            }
            Step::Jump(a) => moved(a),
            _ => {}
        }
    }
    prog.insert(at, s);
}

#[inline]
fn ascii_bit(bits: &[u64; 2], b: u8) -> bool {
    debug_assert!(b < 128);
    ((bits[(b >> 6) as usize] >> (b & 63)) & 1) != 0
}

impl Regex {
    /// None: not an expression (yet: `(ab` while it is typed).
    pub(super) fn new(text: &str) -> Option<Regex> {
        let mut p = Parser { it: text.chars().peekable(), prog: Vec::new() };
        p.alternatives()?;
        if p.it.next().is_some() {
            return None; // a ")" without its "("
        }
        p.prog.push(Step::Match);
        let prog = p.prog;
        let mut seen = vec![0u32; prog.len()];
        let mut todo = Vec::new();
        let mut start_steps = Vec::new();
        let start_matches_empty = add_state_raw(&prog, 0, false, false, 1, &mut seen, &mut todo, &mut start_steps);
        let mut dummy = Vec::new();
        let start_matches_end = start_matches_empty || add_state_raw(&prog, 0, false, true, 2, &mut seen, &mut todo, &mut dummy);
        let anchored_start = start_steps.is_empty() && !start_matches_empty && !start_matches_end;
        let mut start_ascii = [0u64; 2];
        for &idx in &start_steps {
            match &prog[idx] {
                Step::Any => {
                    start_ascii = [!0, !0];
                    break;
                }
                Step::Set(cs) => {
                    start_ascii[0] |= cs.ascii[0];
                    start_ascii[1] |= cs.ascii[1];
                }
                _ => {}
            }
        }
        let bit_nfa = BitNfa::build(&prog);
        Some(Regex { prog, bit_nfa, anchored_start, start_steps: start_steps.into_boxed_slice(), start_ascii, start_matches_end, start_matches_empty })
    }

    #[inline]
    fn step_matches_ascii(&self, p: usize, b: u8) -> bool {
        match &self.prog[p] {
            Step::Any => true,
            Step::Set(cs) => cs.matches_ascii(b),
            _ => false,
        }
    }

    #[inline]
    fn step_matches_char(&self, p: usize, c: char) -> bool {
        match &self.prog[p] {
            Step::Any => true,
            Step::Set(cs) => cs.matches_char(c),
            _ => false,
        }
    }

    /// Whether the expression matches anywhere in `text`.
    #[cfg(test)]
    pub(super) fn is_match(&self, text: &str) -> bool {
        let mut sc = RegexScratch::default();
        self.is_match_with(text, &mut sc)
    }

    /// Whether the expression matches anywhere in `text`, reusing `sc` across calls.
    pub(super) fn is_match_with(&self, text: &str, sc: &mut RegexScratch) -> bool {
        if let Some(bit) = &self.bit_nfa
            && text.is_ascii()
        {
            return bit.is_match_ascii(text.as_bytes());
        }
        self.is_match_general(text, sc)
    }

    fn is_match_general(&self, text: &str, sc: &mut RegexScratch) -> bool {
        if self.start_matches_empty {
            return true;
        }
        sc.prepare(self.prog.len());
        let stamp = sc.next_stamp();
        if add_state_raw(&self.prog, 0, true, text.is_empty(), stamp, &mut sc.seen, &mut sc.todo, &mut sc.now) {
            return true;
        }
        if text.is_empty() {
            return false;
        }
        if text.is_ascii() { self.match_ascii(text.as_bytes(), sc) } else { self.match_utf8(text, sc) }
    }

    fn match_ascii(&self, bytes: &[u8], sc: &mut RegexScratch) -> bool {
        let last = bytes.len() - 1;
        // Position 0: `sc.now` holds the closure from state 0 with `at_start = true`.
        {
            let b = bytes[0];
            let next_end = last == 0;
            let stamp = sc.next_stamp();
            sc.next.clear();
            for &p in &sc.now {
                if self.step_matches_ascii(p, b) && add_state_raw(&self.prog, p + 1, false, next_end, stamp, &mut sc.seen, &mut sc.todo, &mut sc.next) {
                    return true;
                }
            }
            std::mem::swap(&mut sc.now, &mut sc.next);
        }
        if self.anchored_start {
            for (idx, &b) in bytes.iter().enumerate().skip(1) {
                if sc.now.is_empty() {
                    return false;
                }
                let next_end = idx == last;
                let stamp = sc.next_stamp();
                sc.next.clear();
                for &p in &sc.now {
                    if self.step_matches_ascii(p, b) && add_state_raw(&self.prog, p + 1, false, next_end, stamp, &mut sc.seen, &mut sc.todo, &mut sc.next) {
                        return true;
                    }
                }
                std::mem::swap(&mut sc.now, &mut sc.next);
            }
            return false;
        }
        let mut idx = 1;
        while idx < bytes.len() {
            if sc.now.is_empty() {
                while idx < bytes.len() && !ascii_bit(&self.start_ascii, bytes[idx]) {
                    idx += 1;
                }
                if idx == bytes.len() {
                    return self.start_matches_end;
                }
            }
            let b = bytes[idx];
            let next_end = idx == last;
            let stamp = sc.next_stamp();
            sc.next.clear();
            for &p in &sc.now {
                if self.step_matches_ascii(p, b) && add_state_raw(&self.prog, p + 1, false, next_end, stamp, &mut sc.seen, &mut sc.todo, &mut sc.next) {
                    return true;
                }
            }
            if ascii_bit(&self.start_ascii, b) {
                for &p in &self.start_steps {
                    if self.step_matches_ascii(p, b) && add_state_raw(&self.prog, p + 1, false, next_end, stamp, &mut sc.seen, &mut sc.todo, &mut sc.next) {
                        return true;
                    }
                }
            }
            std::mem::swap(&mut sc.now, &mut sc.next);
            idx += 1;
        }
        self.start_matches_end
    }

    fn match_utf8(&self, text: &str, sc: &mut RegexScratch) -> bool {
        let mut it = text.chars().peekable();
        if let Some(c0) = it.next() {
            let next_end = it.peek().is_none();
            let stamp = sc.next_stamp();
            sc.next.clear();
            for &p in &sc.now {
                if self.step_matches_char(p, c0) && add_state_raw(&self.prog, p + 1, false, next_end, stamp, &mut sc.seen, &mut sc.todo, &mut sc.next) {
                    return true;
                }
            }
            std::mem::swap(&mut sc.now, &mut sc.next);
        }
        while let Some(c) = it.next() {
            if self.anchored_start {
                if sc.now.is_empty() {
                    return false;
                }
            } else if sc.now.is_empty() && c.is_ascii() && !ascii_bit(&self.start_ascii, c as u8) {
                continue;
            }
            let next_end = it.peek().is_none();
            let stamp = sc.next_stamp();
            sc.next.clear();
            for &p in &sc.now {
                if self.step_matches_char(p, c) && add_state_raw(&self.prog, p + 1, false, next_end, stamp, &mut sc.seen, &mut sc.todo, &mut sc.next) {
                    return true;
                }
            }
            if !self.anchored_start && (!c.is_ascii() || ascii_bit(&self.start_ascii, c as u8)) {
                for &p in &self.start_steps {
                    if self.step_matches_char(p, c) && add_state_raw(&self.prog, p + 1, false, next_end, stamp, &mut sc.seen, &mut sc.todo, &mut sc.next) {
                        return true;
                    }
                }
            }
            std::mem::swap(&mut sc.now, &mut sc.next);
        }
        !self.anchored_start && self.start_matches_end
    }
}

/// Epsilon-closure from `start` into `out` (consuming steps only).
/// Returns `true` immediately if `Step::Match` is reached.
#[allow(clippy::too_many_arguments)]
#[inline]
fn add_state_raw(prog: &[Step], start: usize, at_start: bool, at_end: bool, stamp: u32, seen: &mut [u32], todo: &mut Vec<usize>, out: &mut Vec<usize>) -> bool {
    let mut p = start;
    loop {
        if seen[p] != stamp {
            seen[p] = stamp;
            match &prog[p] {
                Step::Match => {
                    todo.clear();
                    return true;
                }
                Step::Jump(a) => {
                    p = *a;
                    continue;
                }
                Step::Split(a, b) => {
                    todo.push(*b);
                    p = *a;
                    continue;
                }
                Step::Start if at_start => {
                    p += 1;
                    continue;
                }
                Step::End if at_end => {
                    p += 1;
                    continue;
                }
                Step::Any | Step::Set(_) => out.push(p),
                Step::Start | Step::End => {}
            }
        }
        match todo.pop() {
            Some(next_p) => p = next_p,
            None => return false,
        }
    }
}

/// A typed filter, ready to match.
pub(super) enum Pattern {
    /// lower case
    Text(String),
    Expr(Regex),
    /// not an expression: matches nothing
    Bad,
}

impl Default for Pattern {
    fn default() -> Self {
        Pattern::Text(String::new())
    }
}

impl Pattern {
    /// `text` as typed: after a `!` an expression (`!` alone: everything).
    pub(super) fn new(text: &str) -> Pattern {
        match text.strip_prefix('!') {
            None | Some("") => Pattern::Text(text.trim_start_matches('!').to_lowercase()),
            Some(re) => Regex::new(re).map_or(Pattern::Bad, Pattern::Expr),
        }
    }

    /// Everything matches.
    pub(super) fn is_empty(&self) -> bool {
        matches!(self, Pattern::Text(t) if t.is_empty())
    }

    pub(super) fn is_bad(&self) -> bool {
        matches!(self, Pattern::Bad)
    }

    #[cfg(test)]
    pub(super) fn is_match(&self, hay: &str) -> bool {
        let mut sc = RegexScratch::default();
        self.is_match_with(hay, &mut sc)
    }

    pub(super) fn is_match_with(&self, hay: &str, sc: &mut RegexScratch) -> bool {
        match self {
            Pattern::Text(t) => contains_ci(hay, t),
            Pattern::Expr(r) => r.is_match_with(hay, sc),
            Pattern::Bad => false,
        }
    }
}

/// Whether `hay` contains `needle_lower` (lower case) ignoring case; for an
/// ASCII needle without copying `hay`.
fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if !needle_lower.is_ascii() {
        return hay.to_lowercase().contains(needle_lower);
    }
    let h = hay.as_bytes();
    if h.len() < n.len() {
        return false;
    }
    let first_lo = n[0];
    let first_hi = first_lo.to_ascii_uppercase();
    let tail = &n[1..];
    let limit = h.len() - n.len();
    for i in 0..=limit {
        let b = h[i];
        if (b == first_lo || b == first_hi) && h[i + 1..i + n.len()].eq_ignore_ascii_case(tail) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expressions_match_as_expected() {
        for (re, yes, no) in [
            ("abc", &["xabcx", "ABC"][..], &["ab", ""][..]),
            ("^ssh", &["sshd"], &["openssh"]),
            ("ssh$", &["openssh"], &["sshd"]),
            ("^$", &[""], &["a"]),
            ("$", &["", "a", "abc"], &[]),
            ("^", &["", "a", "abc"], &[]),
            ("a?$", &["", "a", "xyz", "xyza"], &[]),
            ("a.c", &["abc", "aéc"], &["ac"]),
            ("^(node|python3?)$", &["node", "python", "Python3"], &["python33", "nodejs"]),
            ("^(a|b|cd|)x", &["ax", "bx", "cdx", "x"], &["cx", "dx"]),
            ("^a*b+c?$", &["b", "aabb", "abc"], &["a", "ac", "abcc"]),
            ("^(ab)*$", &["", "abab"], &["aba"]),
            ("^(a*)*$", &["", "aaa"], &["b"]),
            ("^(a|bc)+d$", &["abcad"], &["abd", "d"]),
            ("[0-9]+", &["x12"], &["x"]),
            ("^[^a-c]$", &["d", "é"], &["a", "B"]),
            ("^[]x-]+$", &["]-x"], &["a"]),
            (r"^\d\d\.\w+\s\D$", &["12.ab x"], &["12xab x", "12.ab 1"]),
            (r"^[\d.]+$", &["1.2"], &["1a"]),
            ("^É", &["été"], &["ete"]),
            ("é", &["abcÉ", "ÉTÉ", "café"], &["cafe", "abc"]),
            ("ü+", &["MÜLLER", "über", "grün"], &["muller", "uber"]),
            ("[^é]", &["a", "ü"], &["é", "É", ""]),
            ("(^foo|bar)", &["foo", "xxbar", "BAR"], &["xxfoo", "baz"]),
            ("^foo|^bar", &["foo", "BAR"], &["xfoo", "xbar"]),
            ("python|node|java|rust", &["xRUSTy", "node"], &["worker-svc"]),
            (".*worker.*prod.*zzz", &["a-worker-b-PROD-c-zzz"], &["worker-prod-zz"]),
            // TUI-087: escaped character-class range RHS
            (r"^[A-\\]+$", &[r"AZ\["], &["0", "]"]),
            (r"^[0-\]]+$", &["09AZ[]"], &["^"]),
            (r"^[!-\-]+$", &["!#-"], &["a", "0"]),
            (r"^[a-\}]+$", &["az{}"], &["0", "~"]),
        ] {
            let r = Regex::new(re).unwrap_or_else(|| panic!("{re}"));
            yes.iter().for_each(|t| assert!(r.is_match(t), "{re} on {t:?}"));
            no.iter().for_each(|t| assert!(!r.is_match(t), "{re} on {t:?}"));
        }
        for bad in ["(", ")", "a)", "(a", "[", "[a", "[]", "*", "+a", "a|*", "\\", "\\b", "[z-a]", "[\\D]", r"[0-\d]"] {
            assert!(Regex::new(bad).is_none(), "{bad}");
        }
        // linear, also where backtracking would not end
        let r = Regex::new("^(a*)*(a*)*(a*)*(a|a)*b$").unwrap();
        assert!(!r.is_match(&"a".repeat(4000)));
    }

    #[test]
    fn scratch_reuse_across_patterns_and_stamp_wrap() {
        let mut sc = RegexScratch::default();
        let r1 = Regex::new("^worker-\\d+$").unwrap();
        let r2 = Regex::new("python|node|café|über").unwrap();
        let r3 = Regex::new(".*a.*b.*c$").unwrap();
        // Force stamp wraparound boundary to test zeroing without stale seen entries.
        sc.stamp = u32::MAX - 2;
        for _ in 0..8 {
            assert!(r1.is_match_with("worker-42", &mut sc));
            assert!(!r1.is_match_with("xworker-42", &mut sc));
            assert!(r2.is_match_with("xxCAFÉyy", &mut sc));
            assert!(r2.is_match_with("ÜBER", &mut sc));
            assert!(!r2.is_match_with("worker-svc", &mut sc));
            assert!(r3.is_match_with("xxAyyBzzC", &mut sc));
            assert!(!r3.is_match_with("xxAyyBzzCx", &mut sc));
        }
    }

    #[test]
    fn bit_nfa_matches_general_nfa_across_edge_matrix() {
        let patterns = [
            "a",
            "^a",
            "a$",
            "^a$",
            ".*",
            ".+",
            ".*a",
            "^.*a",
            "a.*$",
            "^a.*b$",
            ".*.*a.*b",
            ".*worker.*prod.*zzz",
            ".*a.*a.*a.*a.*z",
            "python|node|java|rust|chrome|postgres|redis|docker",
            "(^foo|bar)baz$",
            "^foo|^bar",
            "a?$",
            "^(ab)*$",
            "^(a*)*b$",
            "[^0-9]+$",
            r"^\d+\.\w+\s\D$",
            "(a|b|cd|)x",
            "x.*(y|z)+$",
        ];
        let texts = [
            "", "a", "b", "x", "ab", "ba", "ax", "xax", "ababa", "foo", "foobaz", "xxbarbaz", "xxfoobaz", "bar", "12.ab c", "12.ab 1", "worker-prod-zzz",
            "a-worker-b-PROD-c-zz", "aaabaaaaz", "aaabaaaa", "xPYTHONy", "xzy", "xy", "xz", "x",
        ];
        let mut sc = RegexScratch::default();
        for pat in patterns {
            let r = Regex::new(pat).unwrap_or_else(|| panic!("compile {pat}"));
            assert!(r.bit_nfa.is_some(), "expected BitNfa for {pat}");
            for text in texts {
                let fast = r.is_match_with(text, &mut sc);
                let general = r.is_match_general(text, &mut sc);
                assert_eq!(fast, general, "BitNfa vs general mismatch for {pat:?} on {text:?}");
            }
        }
        // >64 consuming steps falls back cleanly to general NFA.
        let long_pat = "a".repeat(70);
        let r_long = Regex::new(&long_pat).unwrap();
        assert!(r_long.bit_nfa.is_none());
        assert!(r_long.is_match(&"A".repeat(70)));
        assert!(!r_long.is_match(&"a".repeat(69)));
    }

    #[test]
    fn filters_are_text_or_after_a_mark_an_expression() {
        assert!(Pattern::new("s.h").is_match("S.H") && !Pattern::new("s.h").is_match("ssh"));
        assert!(Pattern::new("!s.h").is_match("ssh"));
        assert!(Pattern::new("").is_empty() && Pattern::new("!").is_empty());
        assert!(Pattern::new("!(").is_bad() && !Pattern::new("!(").is_match("("));
        assert!(Pattern::new("MÜLL").is_match("müller"));
        assert!(Pattern::new("xyz").is_match("abXYZcd"));
        assert!(!Pattern::new("xyz").is_match("xy"));
    }
}

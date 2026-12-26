//! What the filter of the process box matches: a piece of text, or after a
//! `!` (as in btop) a small regular expression. Both ignore case.
//!
//! The expressions know literals, `.`, `[a-z]`, `[^a-z]`, `^`, `$`, `|`,
//! `( )`, `*`, `+`, `?`, and `\d` `\w` `\s` (`\D` `\W` `\S`: the
//! opposite); a backslash before anything that is not a letter or digit
//! takes it as it is. Matching runs every alternative at once, so its time is at most
//! pattern × text, whatever the pattern.

/// One step of a compiled expression.
enum Step {
    Set {
        ranges: Vec<(char, char)>,
        not: bool,
    },
    Start,
    End,
    /// go on at both
    Split(usize, usize),
    Jump(usize),
    Match,
}

pub(super) struct Regex {
    prog: Vec<Step>,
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
                '.' => self.prog.push(Step::Set { ranges: Vec::new(), not: true }),
                '^' => self.prog.push(Step::Start),
                '$' => self.prog.push(Step::End),
                '\\' => {
                    let (ranges, not) = escape(self.it.next()?)?;
                    self.prog.push(Step::Set { ranges, not });
                }
                '*' | '+' | '?' => return None,
                c => self.prog.push(Step::Set { ranges: vec![(c, c)], not: false }),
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
        self.prog.push(Step::Set { ranges, not });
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

impl Regex {
    /// None: not an expression (yet: `(ab` while it is typed).
    pub(super) fn new(text: &str) -> Option<Regex> {
        let mut p = Parser { it: text.chars().peekable(), prog: Vec::new() };
        p.alternatives()?;
        if p.it.next().is_some() {
            return None; // a ")" without its "("
        }
        p.prog.push(Step::Match);
        Some(Regex { prog: p.prog })
    }

    /// Whether the expression matches anywhere in `text`.
    pub(super) fn is_match(&self, text: &str) -> bool {
        let mut now: Vec<usize> = Vec::new();
        let mut next: Vec<usize> = Vec::new();
        // the round each step was last reached in
        let mut seen = vec![usize::MAX; self.prog.len()];
        let mut todo = Vec::new();
        let n = text.chars().count();
        let mut it = text.chars();
        for i in 0..=n {
            now.push(0);
            let c = it.next();
            next.clear();
            while let Some(p) = now.pop() {
                todo.push(p);
                while let Some(p) = todo.pop() {
                    if std::mem::replace(&mut seen[p], i) == i {
                        continue;
                    }
                    match &self.prog[p] {
                        Step::Match => return true,
                        Step::Jump(a) => todo.push(*a),
                        Step::Split(a, b) => todo.extend([*a, *b]),
                        Step::Start if i == 0 => todo.push(p + 1),
                        Step::End if i == n => todo.push(p + 1),
                        Step::Set { ranges, not } if c.is_some_and(|c| holds(ranges, c) != *not) => next.push(p + 1),
                        _ => {}
                    }
                }
            }
            std::mem::swap(&mut now, &mut next);
        }
        false
    }
}

/// Whether `c`, in either case, is in `ranges`.
fn holds(ranges: &[(char, char)], c: char) -> bool {
    let lo = c.to_lowercase().next().unwrap_or(c);
    let up = c.to_uppercase().next().unwrap_or(c);
    ranges.iter().any(|&(a, b)| [c, lo, up].iter().any(|x| (a..=b).contains(x)))
}

/// A typed filter, ready to match.
pub(super) enum Pattern {
    /// lower case
    Text(String),
    Expr(Regex),
    /// not an expression: matches nothing
    Bad,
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

    pub(super) fn is_match(&self, hay: &str) -> bool {
        match self {
            Pattern::Text(t) => contains_ci(hay, t),
            Pattern::Expr(r) => r.is_match(hay),
            Pattern::Bad => false,
        }
    }
}

/// Whether `hay` contains `needle_lower` (lower case) ignoring case; for an
/// ASCII needle without copying `hay`.
fn contains_ci(hay: &str, needle_lower: &str) -> bool {
    let n = needle_lower.as_bytes();
    if !needle_lower.is_ascii() {
        return hay.to_lowercase().contains(needle_lower);
    }
    n.is_empty() || hay.as_bytes().windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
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
    fn filters_are_text_or_after_a_mark_an_expression() {
        assert!(Pattern::new("s.h").is_match("S.H") && !Pattern::new("s.h").is_match("ssh"));
        assert!(Pattern::new("!s.h").is_match("ssh"));
        assert!(Pattern::new("").is_empty() && Pattern::new("!").is_empty());
        assert!(Pattern::new("!(").is_bad() && !Pattern::new("!(").is_match("("));
        assert!(Pattern::new("MÜLL").is_match("müller"));
    }
}

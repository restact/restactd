//! A fast reader for a record as this host writes it: compact JSON. It checks what it passes over and answers `None`
//! for anything else, spaces and damage included; the caller then parses the record with serde, whose answer or
//! error counts. So it may refuse a valid record, and never accepts one that serde refuses.

use super::{Attrs, LeftOut};

/// One bit of `Scan::names`'s stack each. A stored value is never deeper (`MAX_VALUE_DEPTH`).
const MAX_DEPTH: u32 = 64;
/// A longer number is read by serde, which knows the largest one.
const MAX_PLAIN_NUMBER: usize = 64;

const ONES: u64 = 0x0101_0101_0101_0101;
const HIGH: u64 = 0x8080_8080_8080_8080;

/// [`super::parse_members`] of a record in the form this host writes.
pub(super) fn members(data: &[u8], keep: impl Fn(&str) -> bool, subject: Option<&str>) -> Option<(Attrs, LeftOut)> {
    let mut s = Scan { data, at: 0 };
    let (mut attrs, mut left_out) = (Attrs::new(), LeftOut::default());
    s.eat(b'{')?;
    if s.peek() == Some(b'}') {
        s.at += 1;
    } else {
        loop {
            let name = s.name()?;
            s.eat(b':')?;
            if keep(&name) {
                let start = s.at;
                s.skip()?;
                attrs.insert(name, serde_json::from_slice(data.get(start..s.at)?).ok()?);
            } else {
                left_out.0.insert(name, s.names(subject)?);
            }
            if s.ends(b'}')? {
                break;
            }
        }
    }
    (s.at == data.len()).then_some((attrs, left_out))
}

struct Scan<'a> {
    data: &'a [u8],
    at: usize,
}

/// Marks the bytes that are no digit. The lowest mark is exact; a higher one can be a carry.
#[inline]
fn no_digit(word: u64) -> u64 {
    let x = word ^ (ONES * u64::from(b'0'));
    (x.wrapping_add(ONES * 0x76) | x) & HIGH
}

/// A text between its quotes, as stored.
struct Text<'a> {
    raw: &'a [u8],
    /// Where its first escape is.
    escape: Option<usize>,
    /// It holds an escape that only serde judges.
    unjudged: bool,
    ascii: bool,
}

impl<'a> Scan<'a> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.data.get(self.at).copied()
    }

    #[inline]
    fn eat(&mut self, byte: u8) -> Option<()> {
        (self.peek()? == byte).then(|| self.at += 1)
    }

    /// After an element: whether `close` follows it, or a comma.
    #[inline]
    fn ends(&mut self, close: u8) -> Option<bool> {
        let b = self.peek()?;
        self.at += 1;
        if b == b',' {
            Some(false)
        } else {
            (b == close).then_some(true)
        }
    }

    #[inline]
    fn word(&self, at: usize) -> Option<u64> {
        Some(u64::from_le_bytes(self.data.get(at..at.checked_add(8)?)?.try_into().ok()?))
    }

    #[inline]
    fn text(&mut self) -> Option<Text<'a>> {
        self.eat(b'"')?;
        let start = self.at;
        let (mut escape, mut unjudged, mut high) = (None, false, 0);
        loop {
            // The lowest byte marked is a quote, a backslash or a control character; a higher mark can be a carry.
            if let Some(w) = self.word(self.at) {
                high |= w & HIGH;
                let zero = |x: u64| x.wrapping_sub(ONES) & !x;
                let marks = (zero(w ^ (ONES * u64::from(b'"')))
                    | zero(w ^ (ONES * u64::from(b'\\')))
                    | (w.wrapping_sub(ONES * 0x20) & !w))
                    & HIGH;
                if marks == 0 {
                    self.at += 8;
                    if self.at - start > 16 {
                        high |= self.plain_blocks();
                    }
                    continue;
                }
                self.at += marks.trailing_zeros() as usize / 8;
            }
            match self.peek()? {
                b'"' => break,
                b'\\' => {
                    escape.get_or_insert(self.at - start);
                    match self.data.get(self.at + 1)? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        _ => unjudged = true,
                    }
                    self.at += 2;
                }
                0..=0x1f => return None,
                b => {
                    high |= u64::from(b & 0x80);
                    self.at += 1;
                }
            }
        }
        let raw = self.data.get(start..self.at)?;
        self.at += 1;
        Some(Text { raw, escape, unjudged, ascii: high == 0 })
    }

    /// Passes over blocks with no quote, backslash or control character; the high bits of their bytes, or-ed.
    #[inline(never)]
    fn plain_blocks(&mut self) -> u64 {
        let mut high = 0u8;
        while let Some(block) = self.data.get(self.at..self.at + 32) {
            let (mut stop, mut bits) = (false, 0u8);
            for b in block {
                stop |= (*b < 0x20) | (*b == b'"') | (*b == b'\\');
                bits |= b;
            }
            if stop {
                break;
            }
            high |= bits;
            self.at += 32;
        }
        u64::from(high & 0x80)
    }

    /// The text just passed over.
    fn decoded(&self, text: &Text<'a>) -> Option<String> {
        if text.escape.is_some() {
            let end = self.at;
            serde_json::from_slice(self.data.get(end.checked_sub(text.raw.len() + 2)?..end)?).ok()
        } else {
            Some(std::str::from_utf8(text.raw).ok()?.to_string())
        }
    }

    fn name(&mut self) -> Option<String> {
        let text = self.text()?;
        self.decoded(&text)
    }

    /// A text, and whether it is `subject`.
    #[inline]
    fn text_is(&mut self, subject: Option<&str>) -> Option<bool> {
        let text = self.text()?;
        if !text.ascii {
            std::str::from_utf8(text.raw).ok()?;
        }
        let Some(first) = text.escape else {
            return Some(subject.is_some_and(|s| s.as_bytes() == text.raw));
        };
        self.escaped_is(&text, first, subject)
    }

    #[inline(never)]
    fn escaped_is(&self, text: &Text<'a>, first: usize, subject: Option<&str>) -> Option<bool> {
        let may_be = subject.is_some_and(|s| s.as_bytes().starts_with(&text.raw[..first]));
        if text.unjudged || may_be {
            let decoded = self.decoded(text)?;
            return Some(subject == Some(decoded.as_str()));
        }
        Some(false)
    }

    #[inline]
    fn digits(&mut self) -> usize {
        let start = self.at;
        while let Some(w) = self.word(self.at) {
            let marks = no_digit(w);
            if marks != 0 {
                self.at += marks.trailing_zeros() as usize / 8;
                return self.at - start;
            }
            self.at += 8;
        }
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        self.at - start
    }

    #[inline]
    fn number(&mut self) -> Option<()> {
        let start = self.at;
        // One digit alone.
        if self.peek()? != b'-' && matches!(self.data.get(start + 1), Some(b',' | b']' | b'}')) {
            self.at += 1;
            return Some(());
        }
        // Up to seven digits, with the byte after them in the same word.
        if let Some(w) = self.word(start) {
            let digits = no_digit(w).trailing_zeros() / 8;
            if (1..8).contains(&digits) && w as u8 != b'0' && matches!((w >> (digits * 8)) as u8, b',' | b']' | b'}') {
                self.at += digits as usize;
                return Some(());
            }
        }
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        let zero = self.peek() == Some(b'0');
        let whole = self.digits();
        if whole == 0 || (zero && whole > 1) {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            if self.digits() == 0 {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) || self.at - start > MAX_PLAIN_NUMBER {
            return self.judged_number(start);
        }
        Some(())
    }

    /// The rest of the number from `start`, which serde judges.
    #[cold]
    fn judged_number(&mut self, start: usize) -> Option<()> {
        while matches!(self.peek(), Some(b'0'..=b'9' | b'e' | b'E' | b'+' | b'-')) {
            self.at += 1;
        }
        serde_json::from_slice::<f64>(self.data.get(start..self.at)?).ok().map(|_| ())
    }

    fn word_is(&mut self, word: &[u8]) -> Option<()> {
        self.data.get(self.at..)?.starts_with(word).then(|| self.at += word.len())
    }

    #[inline]
    fn member_name(&mut self) -> Option<()> {
        self.text_is(None)?;
        self.eat(b':')
    }

    /// Passes over one value of any depth.
    fn skip(&mut self) -> Option<()> {
        self.names(None).map(|_| ())
    }

    /// Passes over one value of any depth and says whether it names `subject`, as `NamesSubject` does.
    fn names(&mut self, subject: Option<&str>) -> Option<bool> {
        let mut named = false;
        // The open lists (0) and maps (1), the innermost in the lowest bit.
        let (mut open, mut depth) = (0u64, 0u32);
        loop {
            match self.peek()? {
                b'"' => {
                    // The value itself, or an own element of the list that it is.
                    let own = depth == 0 || (depth == 1 && open == 0);
                    named |= self.text_is(if own { subject } else { None })?;
                }
                b'-' | b'0'..=b'9' => self.number()?,
                b @ (b'[' | b'{') => {
                    self.at += 1;
                    let map = b == b'{';
                    if self.peek()? == if map { b'}' } else { b']' } {
                        self.at += 1;
                    } else {
                        if depth == MAX_DEPTH {
                            return None;
                        }
                        depth += 1;
                        open = open << 1 | u64::from(map);
                        if map {
                            self.member_name()?;
                        }
                        continue;
                    }
                }
                b't' => self.word_is(b"true")?,
                b'f' => self.word_is(b"false")?,
                b'n' => self.word_is(b"null")?,
                _ => return None,
            }
            loop {
                if depth == 0 {
                    return Some(named);
                }
                let map = open & 1 == 1;
                if !self.ends(if map { b'}' } else { b']' })? {
                    if map {
                        self.member_name()?;
                    }
                    break;
                }
                depth -= 1;
                open >>= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::parse_members_by_token;
    use super::*;
    use serde_json::{json, Value};

    const SUBJECT: &str = "sub:zoë";

    fn keep(name: &str) -> bool {
        name.starts_with('$') || name == "title"
    }

    /// What the scan accepts, serde accepts with the same answer. Returns whether the scan accepted.
    fn agrees(data: &[u8]) -> bool {
        let Some(row) = members(data, keep, Some(SUBJECT)) else { return false };
        let shown = String::from_utf8_lossy(data);
        let whole = parse_members_by_token(data, keep, Some(SUBJECT));
        assert_eq!(
            row,
            whole.unwrap_or_else(|e| panic!("the scan accepts what serde refuses ({e}): {shown}")),
            "{shown}"
        );
        true
    }

    fn nested(depth: usize) -> Value {
        (0..depth).fold(json!(1), |v, i| if i % 2 == 0 { json!([v]) } else { json!({ "k": v }) })
    }

    fn written() -> Vec<Value> {
        vec![
            json!({}),
            json!({"title": "t", "body": [[1], [], [[2, 3], {}], {"a": 1, "b": [true, false, null]}]}),
            json!({"$owner": "alice", "$policy": {"read": ["public"]}, "title": {"a": [1.5, "x"]}, "z": SUBJECT}),
            json!({"list": ["sub:someone", SUBJECT, 7], "deep": [[SUBJECT]], "map": {"a": SUBJECT}}),
            json!({"n": [0, -1, 1234567, 12345678, 123456789, -0.5, 1e300, 1e-7, 0.1234567890123, u64::MAX, i64::MIN]}),
            json!({"s": ["", "a\"b", "back\\slash", "line\nend", "\x01", "zoë", "漢字漢字漢字", "😀", "12345678", "1234567"]}),
            json!({"a\"b": 1, "ключ": {"inner \n name": 2}, "": null}),
            json!({"longer than one word": "a text that is longer than two words", "t": true, "f": false}),
            json!({"deep": nested(60)}),
            json!({"long": "0123456789".repeat(9), "wide": "漢字".repeat(20), "lines": ["a line\n".repeat(12), "say \"hi\"\\"]}),
            json!({"a": "é"}),
            json!({"list": [SUBJECT, "sub:someone"]}),
            json!({"list": ["sub:\n", "sub:zoë\n", "\nsub:zoë", SUBJECT]}),
        ]
    }

    #[test]
    fn a_record_as_the_host_writes_it_is_read_without_serde() {
        for value in written() {
            let data = serde_json::to_vec(&value).unwrap();
            assert!(agrees(&data), "not taken: {value}");
        }
    }

    #[test]
    fn a_damaged_record_is_never_accepted_where_serde_refuses_it() {
        let bytes = b"\"\\,:[]{}0179-+.eEutfn/ \n\x00\x1f\x7f\x80\xc3\xff";
        for value in written() {
            let data = serde_json::to_vec(&value).unwrap();
            for at in 0..data.len() {
                agrees(&data[..at]);
                let mut cut = data.clone();
                cut.remove(at);
                agrees(&cut);
                for b in bytes {
                    let mut other = data.clone();
                    other[at] = *b;
                    agrees(&other);
                    other = data.clone();
                    other.insert(at, *b);
                    agrees(&other);
                }
            }
            for tail in ["}", " ", "{}", ",", "\n"] {
                agrees(&[&data, tail.as_bytes()].concat());
            }
        }
    }

    #[test]
    fn a_value_only_serde_can_judge_is_left_to_it() {
        let long = "9".repeat(400);
        for body in [
            "01",
            "1.",
            "-",
            "+1",
            ".5",
            "1e",
            "1e+",
            "1e999",
            "[1e999]",
            "[[1e999]]",
            long.as_str(),
            "[1 ,2]",
            "[1,]",
            r#"{"a":1,}"#,
            r#"{"a"}"#,
            "{,}",
            "[}",
            "tru",
            "nul",
            "[1 2]",
            r#""\x""#,
            r#""\u12""#,
            r#""\ud800""#,
            r#"[["\ud800"]]"#,
            " 1",
        ] {
            assert!(!agrees(format!("{{\"body\":{body}}}").as_bytes()), "accepted: {body}");
        }
        assert!(!agrees(&serde_json::to_vec(&json!({ "deep": nested(65) })).unwrap()));
        assert!(agrees(&serde_json::to_vec(&json!({ "deep": nested(64) })).unwrap()));
        // Lists alone: a lost bracket kind would not show.
        assert!(!agrees(format!("{{\"deep\":{}1{}}}", "[".repeat(65), "]".repeat(65)).as_bytes()));
    }

    #[test]
    fn the_last_of_two_equal_names_wins() {
        assert!(agrees(br#"{"title":1,"body":["sub:zo\u00eb"],"title":2,"body":[1]}"#));
        assert!(agrees(br#"{"body":[1],"body":["sub:zo\u00eb"]}"#));
    }
}

//! URL and URLSearchParams (restactd#2198): the WHATWG URL Standard over the `url` crate's quirks API, and the
//! application/x-www-form-urlencoded list. IDNA is ASCII-only (a non-ASCII host is a TypeError, an xn-- host passes within the limits of a special-scheme host: 255 characters once percent-escapes are decoded, an xn-- label of at most 63; ADR-0199 D11) and an input is
//! at most 32 Ki UTF-16 code units or 48 KiB of UTF-8, whichever it reaches first (ADR-0199). A list lives in Rust memory the cap is told about (`Charge`), the strings a script reads are built by
//! the engine, and every loop over input charges the interrupt budget, so a stop is never answered with a value (ADR-0179 D9, ADR-0182).

use super::buffer;
use super::meter;
use super::text::{constructor, each_piece, getter, operation, receiver, scrub_into, tag, Text, STEP, WINDOW};
use crate::heap::Charge;
use crate::live;
use ::url::quirks;
use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{JsClass, Trace, Tracer, Writable};
use rquickjs::convert::Coerced;
use rquickjs::function::{Opt, Params, This};
use rquickjs::object::{Accessor, Filter, Property};
use rquickjs::{Array, Class, Constructor, Ctx, Exception, Function, JsLifetime, Object, Result, Value};
use std::borrow::Cow;
use std::cmp::Ordering;

/// The longest input to a URL, in UTF-16 code units (a string's `length`): 32 Ki; the standard has no limit (ADR-0199).
/// A linked query is held to the same number of bytes. An input is also held to `MAX_INPUT_BYTES` of UTF-8, whichever it reaches
/// first, which bounds the encoding work of one parse (ADR-0199).
const MAX_INPUT: usize = 32 * 1024;
const MAX_INPUT_BYTES: usize = 48 * 1024;
/// The longest serialization a URL may have, however it came to be: each byte of an input of `MAX_INPUT_BYTES` is at most three
/// of percent-encoding, plus the scheme and delimiters. A parse, a setter and the rewrite of a linked query all refuse what
/// would pass it.
const MAX_HREF: usize = 3 * MAX_INPUT_BYTES + 4096;
/// Bytes a URL's serialization may gain beyond the input and its percent-encoding: the scheme, the delimiters, a normalized host.
const URL_SLACK: usize = 64;
const INVALID: &str = "Invalid URL";
const TOO_LONG: &str = "The URL is too long";
/// Bytes a held URL costs beyond its serialization (the parsed offsets and the object).
const URL_OVERHEAD: usize = 256;
/// Bytes a held pair costs beyond its text (two strings and their allocation headers), and a list's own.
const PAIR_OVERHEAD: usize = 96;
const LIST_OVERHEAD: usize = 160;
/// Input bytes one serialization step encodes between charges; the output is at most three times it.
const SER_WINDOW: usize = 8 * 1024;

pub(crate) struct UrlObject<'js> {
    parsed: ::url::Url,
    _hold: Option<Charge>,
    /// The linked list, made on the first read of `searchParams` (so the same object every time).
    params: Option<Class<'js, ParamsObject<'js>>>,
}

pub(crate) struct ParamsObject<'js> {
    pairs: Pairs,
    /// The URL whose query this list is, when it came from one.
    url: Option<Class<'js, UrlObject<'js>>>,
}

#[derive(Clone, Copy)]
enum Walk {
    Keys,
    Values,
    Entries,
}

pub(crate) struct ParamsIterator<'js> {
    params: Class<'js, ParamsObject<'js>>,
    index: usize,
    walk: Walk,
    done: bool,
}

macro_rules! js_class {
    ($t:ident, $name:literal, $proto:expr, |$s:ident, $tr:ident| $trace:block) => {
        impl<'js> Trace<'js> for $t<'js> {
            fn trace<'a>(&self, $tr: Tracer<'a, 'js>) {
                let $s = self;
                $trace
            }
        }
        // SAFETY: the type holds JS values only as class handles, which are themselves lifetime-tracked.
        unsafe impl<'js> JsLifetime<'js> for $t<'js> {
            type Changed<'to> = $t<'to>;
        }
        impl<'js> JsClass<'js> for $t<'js> {
            const NAME: &'static str = $name;
            type Mutable = Writable;
            fn prototype(ctx: &Ctx<'js>) -> Result<Option<Object<'js>>> {
                $proto(ctx).map(Some)
            }
            fn constructor(_ctx: &Ctx<'js>) -> Result<Option<Constructor<'js>>> {
                Ok(None)
            }
        }
    };
}

js_class!(UrlObject, "URL", url_prototype, |s, t| { s.params.trace(t) });
js_class!(ParamsObject, "URLSearchParams", params_prototype, |s, t| { s.url.trace(t) });
js_class!(ParamsIterator, "URLSearchParams Iterator", iterator_prototype, |s, t| { s.params.trace(t) });

/// The URL constructor, built when a script first reads the name.
pub(crate) fn url<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let f = constructor::<UrlObject>(ctx, "URL", 1, new_url)?;
    let statics = |name: &str, f2: Function<'js>| {
        f.prop(name, Property::from(f2.with_name(name)?).writable().configurable().enumerable())
    };
    statics(
        "canParse",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, input: Opt<Value<'js>>, base: Opt<Value<'js>>| -> Result<bool> {
            Ok(matches!(parse_args(&ctx, input.0, base.0)?, Parsed::Url(_)))
        })?
        .with_length(1)?,
    )?;
    statics(
        "parse",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, input: Opt<Value<'js>>, base: Opt<Value<'js>>| -> Result<Value<'js>> {
                match parse_args(&ctx, input.0, base.0)? {
                    Parsed::Url(parsed) => {
                        Ok(Class::instance(ctx.clone(), UrlObject::new(&ctx, parsed)?)?.into_value())
                    }
                    Parsed::Invalid | Parsed::TooLong => Ok(Value::new_null(ctx)),
                }
            },
        )?
        .with_length(1)?,
    )?;
    Ok(f.into_value())
}

/// The URLSearchParams constructor, built when a script first reads the name.
pub(crate) fn params<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    Ok(constructor::<ParamsObject>(ctx, "URLSearchParams", 0, new_params)?.into_value())
}

fn arity<'js>(ctx: &Ctx<'js>) -> rquickjs::Error {
    Exception::throw_type(ctx, "Not enough arguments")
}

// ---- strings -------------------------------------------------------------------------------------------------------------

/// A string the script can read, built by the engine in windows when it is long, so its memory is in the script heap.
fn js_string<'js>(ctx: &Ctx<'js>, s: &str) -> Result<Value<'js>> {
    js_bytes(ctx, s.as_bytes())
}

/// [`js_string`] over UTF-8 bytes.
fn js_bytes<'js>(ctx: &Ctx<'js>, s: &[u8]) -> Result<Value<'js>> {
    if s.len() <= WINDOW {
        meter::charge(ctx, s.len() / 2 + 1)?;
        return buffer::new_string(ctx, s);
    }
    let mut text = Text::new(ctx, false, true);
    text.emit(s)?;
    text.finish()
}

/// A string in Rust memory with its hold on the script heap, released with it, so what a script makes of one is never beyond the cap.
#[derive(Default)]
struct Held {
    text: String,
    _hold: Option<Charge>,
}

impl std::ops::Deref for Held {
    type Target = String;

    fn deref(&self) -> &String {
        &self.text
    }
}

impl Held {
    /// A string short enough that the hold would cost more than it counts.
    fn small(text: String) -> Self {
        Held { text, _hold: None }
    }
}

fn utf8(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// The argument as a USVString (`ToString` with each lone surrogate replaced by U+FFFD), read in pieces. `None` when it is
/// over `cap` UTF-16 code units, which the string's length rules out before any of it is converted, or over `bytes` of UTF-8,
/// which the pieces are counted against as they are read.
fn usv_capped<'js>(ctx: &Ctx<'js>, v: &Value<'js>, cap: usize, bytes: usize) -> Result<Option<Held>> {
    let s = buffer::to_string_value(ctx, v)?;
    live(ctx)?;
    let units = buffer::string_len(ctx, &s)?;
    if units > cap {
        return Ok(None);
    }
    if units <= STEP {
        meter::charge(ctx, units / 4 + 1)?;
        return buffer::with_wtf8(ctx, &s, |b| {
            if b.len() > bytes {
                return Ok(None);
            }
            let mut out = Vec::with_capacity(b.len());
            scrub_into(ctx, &mut out, b)?;
            Ok(Some(Held::small(utf8(out))))
        });
    }
    let (mut holds, mut parts, mut total, mut over) = (Vec::new(), Vec::<String>::new(), 0usize, false);
    each_piece(ctx, &s, |b| {
        if total + b.len() > bytes {
            over = true;
            return Ok(false);
        }
        holds.push(meter::hold(ctx, b.len())?);
        let mut part = Vec::with_capacity(b.len());
        scrub_into(ctx, &mut part, b)?;
        total += part.len();
        parts.push(utf8(part));
        Ok(true)
    })?;
    if over {
        return Ok(None);
    }
    join(ctx, &parts, total).map(Some)
}

/// Longest host (percent-decoded) a special-scheme URL may carry, and longest `xn--` label in it. The `idna` crate decodes a
/// punycode label with a cost that grows with its square and in one native stretch, so a host the DNS would refuse anyway is
/// refused before it is parsed (ADR-0199 D11, ruling 6).
const MAX_HOST: usize = 255;
const MAX_PUNYCODE_LABEL: usize = 63;

/// What `host_refused` is given: a whole input, parsed against a base whose scheme is known (or none), or the value of a `host` or
/// `hostname` setter, for a URL of the scheme named.
#[derive(Clone, Copy)]
enum Scan<'a> {
    Input(Option<&'a str>),
    Setter(&'a str),
}

fn is_slash(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

fn is_special(scheme: &[u8]) -> bool {
    [&b"http"[..], b"https", b"ws", b"wss", b"ftp"].iter().any(|s| scheme.eq_ignore_ascii_case(s))
}

/// Where the authority of an input begins, and whether it is a file URL's, as the `url` crate reads the input's scheme and the
/// base's: after the scheme and the run of slashes of a special one, after the two slashes of a file URL or of a reference with
/// its own authority. `None` when the input has no authority (a path, a query, an opaque or non-special URL).
fn authority_start(s: &[u8], base: Option<&str>) -> Option<(usize, bool)> {
    let two = |s: &[u8]| s.len() >= 2 && is_slash(s[0]) && is_slash(s[1]);
    let run = |s: &[u8]| s.iter().take_while(|&&b| is_slash(b)).count();
    let scheme_end = s
        .first()
        .filter(|b| b.is_ascii_alphabetic())
        .and_then(|_| s.iter().position(|&b| !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))))
        .filter(|&i| s[i] == b':');
    let Some(i) = scheme_end else {
        // A reference with no scheme takes its base's.
        return match base {
            Some("file") => two(s).then_some((2, true)),
            Some(b) if is_special(b.as_bytes()) && two(s) => {
                Some((if s[0] == b'/' && s[1] == b'/' { 2 } else { run(s) }, false))
            }
            _ => None,
        };
    };
    let (scheme, rest) = (&s[..i], &s[i + 1..]);
    if scheme.eq_ignore_ascii_case(b"file") {
        return two(rest).then_some((i + 3, true));
    }
    if !is_special(scheme) {
        return None;
    }
    let slashes = run(rest);
    if slashes < 2 && base.is_some_and(|b| scheme.eq_ignore_ascii_case(b.as_bytes())) {
        return None;
    }
    Some((i + 1 + slashes, false))
}

/// Whether a host (not an IPv6 one) is over `MAX_HOST` decoded characters or has an `xn--` label over `MAX_PUNYCODE_LABEL`; labels
/// are cut at every dot, an escaped one included, and the prefix is matched without regard to case.
fn host_over_limit(host: &[u8]) -> bool {
    let (mut total, mut label, mut prefix, mut i) = (0usize, 0usize, [0u8; 4], 0usize);
    while i < host.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        let b = match (host[i], host.get(i + 1).copied().and_then(hex), host.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(hi), Some(lo)) => {
                i += 2;
                (hi * 16 + lo) as u8
            }
            (b, _, _) => b,
        };
        i += 1;
        total += 1;
        if total > MAX_HOST {
            return true;
        }
        if b == b'.' {
            label = 0;
            continue;
        }
        if label < prefix.len() {
            prefix[label] = b.to_ascii_lowercase();
        }
        label += 1;
        if label > MAX_PUNYCODE_LABEL && prefix == *b"xn--" {
            return true;
        }
    }
    false
}

/// Whether the host `text` would give the `url` crate is one the limits refuse, found as the crate finds it: leading and trailing
/// C0 controls and spaces trimmed and tabs and newlines removed from an input; the scheme, then the authority up to the first
/// `/`, `?`, `#` (or `\` for a special scheme); the host after the last `@` and up to the first `:` outside brackets. An IPv6 host
/// is exempt. The scan is charged to the interrupt budget by the length of the text.
fn host_refused(ctx: &Ctx, text: &str, scan: Scan) -> Result<bool> {
    meter::charge(ctx, text.len() / 16 + 1)?;
    let raw = text.as_bytes();
    let kept: Cow<[u8]> = if raw.iter().any(|b| matches!(b, b'\t' | b'\n' | b'\r')) {
        Cow::Owned(raw.iter().copied().filter(|b| !matches!(b, b'\t' | b'\n' | b'\r')).collect())
    } else {
        Cow::Borrowed(raw)
    };
    let (s, start, file, userinfo) = match scan {
        Scan::Setter("file") => (&kept[..], 0, true, false),
        Scan::Setter(scheme) if is_special(scheme.as_bytes()) => (&kept[..], 0, false, false),
        Scan::Setter(_) => return Ok(false),
        Scan::Input(base) => {
            let lead = kept.iter().position(|&b| b > b' ').unwrap_or(kept.len());
            let trail = kept.iter().rposition(|&b| b > b' ').map_or(lead, |p| p + 1);
            let trimmed = &kept[lead..trail];
            let Some((start, file)) = authority_start(trimmed, base) else { return Ok(false) };
            (trimmed, start, file, !file)
        }
    };
    let from = &s[start..];
    let delimiter = |b: &u8| matches!(b, b'/' | b'?' | b'#') || (*b == b'\\');
    let authority = from.iter().position(delimiter).unwrap_or(from.len());
    let begin = if userinfo { from[..authority].iter().rposition(|&b| b == b'@').map_or(0, |at| at + 1) } else { 0 };
    let mut end = authority;
    if !file {
        let mut inside = false;
        for (k, &b) in from[begin..authority].iter().enumerate() {
            match b {
                b'[' => inside = true,
                b']' => inside = false,
                b':' if !inside => {
                    end = begin + k;
                    break;
                }
                _ => {}
            }
        }
    }
    let host = &from[begin..end];
    Ok(!host.starts_with(b"[") && host_over_limit(host))
}

/// The pieces as one string in Rust memory the cap is told about for as long as the string lives. Each piece was validated on its
/// own, so no step is long.
fn join(ctx: &Ctx, parts: &[String], total: usize) -> Result<Held> {
    let whole = meter::hold(ctx, total)?;
    let mut out = String::with_capacity(total);
    for p in parts {
        meter::charge(ctx, p.len() / 16 + 1)?;
        out.push_str(p);
    }
    Ok(Held { text: out, _hold: Some(whole) })
}

fn usv<'js>(ctx: &Ctx<'js>, v: &Value<'js>) -> Result<Held> {
    Ok(usv_capped(ctx, v, usize::MAX, usize::MAX)?.unwrap_or_default())
}

// ---- the pair list -------------------------------------------------------------------------------------------------------

/// Units one replacement character costs the walk that writes it.
const REPLACEMENT_UNITS: usize = 20;
/// Units one pair of a sequence costs the iteration protocol that produced it, beyond the engine's own charges.
const SEQUENCE_UNITS: usize = 20;

/// Where a pair's name and value lie in the list's text.
#[derive(Clone, Copy)]
struct Span {
    name: u32,
    name_len: u32,
    value: u32,
    value_len: u32,
}

/// An ordered list of name-value pairs, kept as one block of UTF-8 text and a span for each pair, so a list of any length is two
/// allocations (freeing it is one step, not one per pair), and the hold on the script heap for the memory it keeps. The hold is
/// taken with a little headroom and the CPU charge is owed until `settle`, so a long run of pushes calls neither for each pair.
struct Pairs {
    text: Vec<u8>,
    spans: Vec<Span>,
    held: usize,
    _hold: Option<Charge>,
    owed: usize,
}

/// Compares names and values a window at a time and pays the interrupt budget as it goes (a unit for 8 bytes, as `sort` does), so
/// two long texts that differ only at the end are not one native stretch between charges. The units owed are paid at 256.
struct Matcher<'a, 'js> {
    ctx: &'a Ctx<'js>,
    owed: usize,
}

impl<'a, 'js> Matcher<'a, 'js> {
    fn new(ctx: &'a Ctx<'js>) -> Self {
        Matcher { ctx, owed: 0 }
    }

    #[inline(always)]
    fn owe(&mut self, units: usize) -> Result<()> {
        self.owed += units;
        if self.owed >= 256 {
            meter::charge(self.ctx, std::mem::take(&mut self.owed))?;
        }
        Ok(())
    }

    /// Whether the two texts are equal. Each pair looked at costs a unit, so a scan of many short names is paid for as well.
    #[inline(always)]
    fn same(&mut self, a: &[u8], b: &[u8]) -> Result<bool> {
        if a.len() != b.len() {
            self.owe(1)?;
            return Ok(false);
        }
        if a.len() <= WINDOW {
            let equal = a == b;
            self.owe(a.len() / 8 + 1)?;
            return Ok(equal);
        }
        let mut at = 0;
        while at < a.len() {
            let end = (at + WINDOW).min(a.len());
            let equal = a[at..end] == b[at..end];
            self.owe((end - at) / 8 + 1)?;
            if !equal {
                return Ok(false);
            }
            at = end;
        }
        Ok(true)
    }

    fn finish(mut self) -> Result<()> {
        meter::charge(self.ctx, std::mem::take(&mut self.owed))
    }
}

/// Appends `src` to `out` in pieces of at most 256 KiB, charging each.
fn copy_in(ctx: &Ctx, out: &mut Vec<u8>, src: &[u8]) -> Result<()> {
    for piece in src.chunks(256 * 1024) {
        meter::charge(ctx, piece.len() / 16 + 1)?;
        out.extend_from_slice(piece);
    }
    Ok(())
}

impl Pairs {
    fn new(ctx: &Ctx) -> Result<Self> {
        let mut p = Pairs { text: Vec::new(), spans: Vec::new(), held: 0, _hold: None, owed: 0 };
        p.rehold(ctx)?;
        Ok(p)
    }

    fn len(&self) -> usize {
        self.spans.len()
    }

    fn slice(&self, at: u32, len: u32) -> &[u8] {
        let from = at as usize;
        self.text.get(from..from + len as usize).unwrap_or_default()
    }

    fn name(&self, i: usize) -> &[u8] {
        self.spans.get(i).map_or(&[][..], |s| self.slice(s.name, s.name_len))
    }

    fn value(&self, i: usize) -> &[u8] {
        self.spans.get(i).map_or(&[][..], |s| self.slice(s.value, s.value_len))
    }

    /// What the list holds of the script heap's: the text's capacity, which is what the allocator gave and not what is written.
    fn needed(&self) -> usize {
        self.text.capacity() + PAIR_OVERHEAD * self.spans.len() + LIST_OVERHEAD
    }

    /// Makes room for `extra` more bytes of text. The new block lives beside the old one while the text moves, so it is held first:
    /// the cap, not the host's outer limit, ends a list that grows too far.
    fn reserve(&mut self, ctx: &Ctx, extra: usize) -> Result<()> {
        let need = self.text.len() + extra;
        let cap = self.text.capacity();
        if need <= cap {
            return Ok(());
        }
        let grown = need.max(cap + cap / 2);
        let _beside = meter::hold(ctx, grown)?;
        self.text.try_reserve_exact(grown - self.text.len()).map_err(|_| rquickjs::Error::Allocation)
    }

    fn rehold(&mut self, ctx: &Ctx) -> Result<()> {
        self._hold = None;
        self.held = self.needed() + self.needed() / 8;
        self._hold = Some(meter::hold(ctx, self.held)?);
        Ok(())
    }

    /// Pays the CPU owed and grows the hold when the list outgrew it.
    fn settle(&mut self, ctx: &Ctx) -> Result<()> {
        meter::charge(ctx, std::mem::take(&mut self.owed))?;
        if self.needed() > self.held {
            self.rehold(ctx)?;
        }
        Ok(())
    }

    /// Records the pair whose name is `text[a..b]` and value `text[b..c]`, just written.
    fn add(&mut self, ctx: &Ctx, a: usize, b: usize, c: usize) -> Result<()> {
        let fits = |v: usize| u32::try_from(v).map_err(|_| Exception::throw_type(ctx, "The list is too large"));
        self.spans.push(Span { name: fits(a)?, name_len: fits(b - a)?, value: fits(b)?, value_len: fits(c - b)? });
        self.owed += 1 + (c - a) / 16;
        if self.needed() > self.held || self.owed >= 256 {
            self.settle(ctx)?;
        }
        Ok(())
    }

    fn push(&mut self, ctx: &Ctx, name: &[u8], value: &[u8]) -> Result<()> {
        self.reserve(ctx, name.len() + value.len())?;
        let a = self.text.len();
        copy_in(ctx, &mut self.text, name)?;
        let b = self.text.len();
        copy_in(ctx, &mut self.text, value)?;
        let c = self.text.len();
        self.add(ctx, a, b, c)
    }

    /// Adds the pair whose urlencoded name and value are given, decoded straight into the text.
    fn push_decoded(&mut self, ctx: &Ctx, name: &str, value: &str) -> Result<()> {
        // A decoded text is never longer than its encoding.
        self.reserve(ctx, name.len() + value.len())?;
        let a = self.text.len();
        decode_into(ctx, name, &mut self.text)?;
        let b = self.text.len();
        decode_into(ctx, value, &mut self.text)?;
        let c = self.text.len();
        self.add(ctx, a, b, c)
    }

    /// Whether pair `i` has this name, and this value when one is given.
    fn hit(&self, by: &mut Matcher, i: usize, name: &[u8], value: Option<&[u8]>) -> Result<bool> {
        if !by.same(self.name(i), name)? {
            return Ok(false);
        }
        match value {
            Some(v) => by.same(self.value(i), v),
            None => Ok(true),
        }
    }

    fn find(&self, ctx: &Ctx, name: &[u8]) -> Result<Option<usize>> {
        meter::charge(ctx, 2 * self.len() + 1)?;
        let mut by = Matcher::new(ctx);
        for i in 0..self.len() {
            if self.hit(&mut by, i, name, None)? {
                by.finish()?;
                return Ok(Some(i));
            }
        }
        by.finish()?;
        Ok(None)
    }

    /// Rewrites the text with the pairs `keep` names, in list order, and `value` as the value of pair `at`.
    fn rebuild(&mut self, ctx: &Ctx, keep: &[bool], replaced: Option<(usize, &[u8])>) -> Result<()> {
        let size = self.text.len() + replaced.map_or(0, |r| r.1.len());
        let _scratch = meter::hold(ctx, size + PAIR_OVERHEAD * self.len() + 64)?;
        let mut text = Vec::with_capacity(size);
        let mut spans = Vec::with_capacity(self.len());
        for (i, &kept) in keep.iter().enumerate() {
            if !kept {
                continue;
            }
            let a = text.len();
            copy_in(ctx, &mut text, self.name(i))?;
            let b = text.len();
            match replaced {
                Some((at, value)) if at == i => copy_in(ctx, &mut text, value)?,
                _ => copy_in(ctx, &mut text, self.value(i))?,
            }
            let c = text.len();
            let fits = |v: usize| u32::try_from(v).map_err(|_| Exception::throw_type(ctx, "The list is too large"));
            spans.push(Span { name: fits(a)?, name_len: fits(b - a)?, value: fits(b)?, value_len: fits(c - b)? });
        }
        self.text = text;
        self.spans = spans;
        self.rehold(ctx)
    }

    fn remove(&mut self, ctx: &Ctx, name: &[u8], value: Option<&[u8]>) -> Result<()> {
        meter::charge(ctx, 2 * self.len() + 1)?;
        let mut by = Matcher::new(ctx);
        let mut keep = Vec::with_capacity(self.len());
        for i in 0..self.len() {
            keep.push(!self.hit(&mut by, i, name, value)?);
        }
        by.finish()?;
        if keep.iter().all(|&k| k) {
            return Ok(());
        }
        self.rebuild(ctx, &keep, None)
    }

    fn set(&mut self, ctx: &Ctx, name: &[u8], value: &[u8]) -> Result<()> {
        let Some(first) = self.find(ctx, name)? else { return self.push(ctx, name, value) };
        let mut by = Matcher::new(ctx);
        let mut keep = Vec::with_capacity(self.len());
        for i in 0..self.len() {
            keep.push(i <= first || !self.hit(&mut by, i, name, None)?);
        }
        by.finish()?;
        self.rebuild(ctx, &keep, Some((first, value)))
    }

    fn replace(&mut self, ctx: &Ctx, other: Pairs) -> Result<()> {
        *self = other;
        self.settle(ctx)
    }
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// The index of `needle` in `bytes[from..]`, found a window at a time with the CPU owed added to `owed` (paid at 256 units).
fn find_byte(ctx: &Ctx, bytes: &[u8], from: usize, needle: u8, owed: &mut usize) -> Result<Option<usize>> {
    let mut i = from;
    while i < bytes.len() {
        let end = (i + WINDOW).min(bytes.len());
        if let Some(p) = bytes[i..end].iter().position(|&b| b == needle) {
            return Ok(Some(i + p));
        }
        *owed += (end - i) / 4 + 1;
        if *owed >= 256 {
            meter::charge(ctx, std::mem::take(owed))?;
        }
        i = end;
    }
    Ok(None)
}

/// Appends one name or value of an urlencoded string to `out`: `+` is a space, `%XX` a byte, and the bytes are read as UTF-8 with
/// U+FFFD for each invalid run. A long one is walked in windows with a charge for each.
fn decode_into(ctx: &Ctx, s: &str, out: &mut Vec<u8>) -> Result<()> {
    if s.len() <= WINDOW {
        meter::charge(ctx, s.len() / 16)?;
        if !s.bytes().any(|b| b == b'%' || b == b'+') {
            out.extend_from_slice(s.as_bytes());
        } else {
            out.extend_from_slice(String::from_utf8_lossy(&decode_bytes(s.as_bytes())).as_bytes());
        }
        return Ok(());
    }
    let raw = s.as_bytes();
    let _h = meter::hold(ctx, 2 * raw.len() + 16)?;
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let (start, end) = (i, (i + WINDOW).min(raw.len()));
        while i < end {
            match raw[i] {
                b'+' => {
                    bytes.push(b' ');
                    i += 1;
                }
                b'%' => match (raw.get(i + 1).copied().and_then(hex), raw.get(i + 2).copied().and_then(hex)) {
                    (Some(h), Some(l)) => {
                        bytes.push(h << 4 | l);
                        i += 3;
                    }
                    _ => {
                        bytes.push(b'%');
                        i += 1;
                    }
                },
                b => {
                    bytes.push(b);
                    i += 1;
                }
            }
        }
        meter::charge(ctx, (i - start) / 2 + 1)?;
    }
    lossy_into(ctx, &bytes, out)
}

fn decode_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'+' => out.push(b' '),
            b'%' => match (raw.get(i + 1).copied().and_then(hex), raw.get(i + 2).copied().and_then(hex)) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    out
}

/// Appends the bytes as text to `out`, one U+FFFD for each maximal invalid run (the WHATWG decoder's), validated a window at a time.
fn lossy_into(ctx: &Ctx, bytes: &[u8], out: &mut Vec<u8>) -> Result<()> {
    const REPLACEMENT: &[u8] = "\u{FFFD}".as_bytes();
    let mut owed = 0;
    let mut i = 0;
    while i < bytes.len() {
        let end = (i + WINDOW).min(bytes.len());
        let mut next = end;
        let mut w = &bytes[i..end];
        loop {
            let e = match std::str::from_utf8(w) {
                Ok(_) => {
                    out.extend_from_slice(w);
                    break;
                }
                Err(e) => e,
            };
            let (good, after) = w.split_at(e.valid_up_to());
            out.extend_from_slice(good);
            match e.error_len() {
                Some(n) => {
                    out.extend_from_slice(REPLACEMENT);
                    owed += REPLACEMENT_UNITS;
                    if owed >= 1024 {
                        meter::charge(ctx, std::mem::take(&mut owed))?;
                    }
                    w = &after[n..];
                }
                None if end < bytes.len() => {
                    next = end - after.len();
                    break;
                }
                None => {
                    out.extend_from_slice(REPLACEMENT);
                    break;
                }
            }
        }
        meter::charge(ctx, (next - i) / 16 + 1 + std::mem::take(&mut owed))?;
        i = next;
    }
    Ok(())
}

/// The pairs of an urlencoded string (a leading `?` is the caller's to drop).
fn parse_pairs(ctx: &Ctx, input: &str) -> Result<Pairs> {
    let bytes = input.as_bytes();
    let mut pairs = Pairs::new(ctx)?;
    let mut owed = 0;
    let mut pos = 0;
    while pos <= bytes.len() {
        let end = find_byte(ctx, bytes, pos, b'&', &mut owed)?.unwrap_or(bytes.len());
        owed += 2;
        if owed >= 256 {
            meter::charge(ctx, std::mem::take(&mut owed))?;
        }
        if end > pos {
            let segment = input.get(pos..end).unwrap_or_default();
            let (name, value) = match find_byte(ctx, segment.as_bytes(), 0, b'=', &mut owed)? {
                Some(i) => (segment.get(..i).unwrap_or_default(), segment.get(i + 1..).unwrap_or_default()),
                None => (segment, ""),
            };
            pairs.push_decoded(ctx, name, value)?;
        }
        pos = end + 1;
    }
    meter::charge(ctx, owed)?;
    pairs.settle(ctx)?;
    Ok(pairs)
}

/// Feeds the application/x-www-form-urlencoded serialization of the list to `sink` in pieces of a few KiB, charging each, until
/// the sink answers `false`.
fn serialize_with(ctx: &Ctx, pairs: &Pairs, mut sink: impl FnMut(&[u8]) -> Result<bool>) -> Result<()> {
    let mut buf: Vec<u8> = Vec::with_capacity(4 * SER_WINDOW);
    for i in 0..pairs.len() {
        if i > 0 {
            buf.push(b'&');
        }
        for (k, field) in [pairs.name(i), pairs.value(i)].into_iter().enumerate() {
            if k == 1 {
                buf.push(b'=');
            }
            for chunk in field.chunks(SER_WINDOW) {
                for piece in ::form_urlencoded::byte_serialize(chunk) {
                    buf.extend_from_slice(piece.as_bytes());
                }
                meter::charge(ctx, chunk.len() / 2 + 1)?;
                if buf.len() >= 3 * SER_WINDOW {
                    if !sink(&buf)? {
                        return Ok(());
                    }
                    buf.clear();
                }
            }
        }
        meter::charge(ctx, 2)?;
    }
    sink(&buf).map(drop)
}

/// The serialization as a string a script can read.
fn serialize_js<'js>(ctx: &Ctx<'js>, pairs: &Pairs) -> Result<Value<'js>> {
    let mut text = Text::new(ctx, false, true);
    serialize_with(ctx, pairs, |b| text.emit(b).map(|()| true))?;
    text.finish()
}

/// The serialization in Rust memory, for a URL's query. `None` when it is over `max` bytes, which it stops short of writing.
fn serialize_rust(ctx: &Ctx, pairs: &Pairs, max: usize) -> Result<Option<Held>> {
    let (mut holds, mut parts, mut total, mut over) = (Vec::new(), Vec::<String>::new(), 0usize, false);
    serialize_with(ctx, pairs, |b| {
        if total + b.len() > max {
            over = true;
            return Ok(false);
        }
        holds.push(meter::hold(ctx, b.len())?);
        total += b.len();
        parts.push(utf8(b.to_vec()));
        Ok(true)
    })?;
    if over {
        return Ok(None);
    }
    join(ctx, &parts, total).map(Some)
}

/// The character that starts at `at` in UTF-8 text.
fn char_at(b: &[u8], at: usize) -> Option<char> {
    let len = match b.get(at)? {
        0..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    };
    std::str::from_utf8(b.get(at..at + len)?).ok()?.chars().next()
}

/// Orders names by their UTF-16 code units, the order `sort` specifies, and pays for each comparison as it goes. UTF-8
/// bytes order by code point, which differs only between a supplementary character and U+E000 to U+FFFF, so the first
/// differing character decides.
struct Compare<'a, 'js> {
    ctx: &'a Ctx<'js>,
    /// Quarter units owed.
    owed: usize,
}

impl Compare<'_, '_> {
    fn pay(&mut self, quarters: usize) -> Result<()> {
        self.owed += quarters;
        if self.owed >= 1024 {
            meter::charge(self.ctx, self.owed / 4)?;
            self.owed %= 4;
        }
        Ok(())
    }

    fn names(&mut self, x: &[u8], y: &[u8]) -> Result<Ordering> {
        self.pay(16)?;
        let n = x.len().min(y.len());
        let mut at = 0;
        let mut differs = None;
        while at < n {
            let end = (at + WINDOW).min(n);
            if x[at..end] != y[at..end] {
                differs = x[at..end].iter().zip(&y[at..end]).position(|(p, q)| p != q).map(|p| at + p);
                break;
            }
            self.pay((end - at) / 2)?;
            at = end;
        }
        let Some(i) = differs else { return Ok(x.len().cmp(&y.len())) };
        let mut s = i;
        while s > 0 && x[s] & 0xC0 == 0x80 {
            s -= 1;
        }
        let unit = |c: char| if c as u32 >= 0x10000 { 0xD800 + ((c as u32 - 0x10000) >> 10) } else { c as u32 };
        Ok(match (char_at(x, s), char_at(y, s)) {
            (Some(p), Some(q)) => unit(p).cmp(&unit(q)).then(p.cmp(&q)),
            _ => x[i].cmp(&y[i]),
        })
    }
}

/// A stable merge sort of the pairs by name, paying as it compares, so no step between charges is long.
fn sort_pairs(ctx: &Ctx, pairs: &mut Pairs) -> Result<()> {
    let n = pairs.len();
    if n < 2 {
        return Ok(());
    }
    let _scratch = meter::hold(ctx, 2 * 4 * n + 64)?;
    let mut order: Vec<u32> = (0..n as u32).collect();
    let mut tmp = vec![0u32; n];
    let mut by = Compare { ctx, owed: 0 };
    let mut width = 1;
    while width < n {
        let mut lo = 0;
        while lo < n {
            let (mid, hi) = ((lo + width).min(n), (lo + 2 * width).min(n));
            let (mut i, mut j, mut k) = (lo, mid, lo);
            while i < mid && j < hi {
                // The right element goes first only when strictly smaller, which keeps equal names in order.
                let right = by.names(pairs.name(order[j] as usize), pairs.name(order[i] as usize))? == Ordering::Less;
                if right {
                    tmp[k] = order[j];
                    j += 1;
                } else {
                    tmp[k] = order[i];
                    i += 1;
                }
                k += 1;
            }
            while i < mid {
                tmp[k] = order[i];
                i += 1;
                k += 1;
            }
            while j < hi {
                tmp[k] = order[j];
                j += 1;
                k += 1;
            }
            by.pay(k - lo)?;
            lo = hi;
        }
        std::mem::swap(&mut order, &mut tmp);
        width *= 2;
    }
    let sorted: Vec<Span> = order.iter().map(|&i| pairs.spans[i as usize]).collect();
    pairs.spans = sorted;
    Ok(())
}

// ---- URL ------------------------------------------------------------------------------------------------------------------

impl<'js> UrlObject<'js> {
    fn new(ctx: &Ctx<'js>, parsed: ::url::Url) -> Result<Self> {
        let mut u = UrlObject { parsed, _hold: None, params: None };
        u.rehold(ctx)?;
        Ok(u)
    }

    /// Holds the serialization by its capacity, which is its length: every parse and every edit ends in `exact`.
    fn rehold(&mut self, ctx: &Ctx<'js>) -> Result<()> {
        self._hold = None;
        self._hold = Some(meter::hold(ctx, self.parsed.as_str().len() + URL_OVERHEAD)?);
        Ok(())
    }
}

/// The bytes no percent-encode set of the standard touches: ASCII letters and digits and `-._~!$&()*+,%`.
static PLAIN: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 128 {
        let b = i as u8;
        t[i] = (b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'!' | b'$' | b'&' | b'(' | b')' | b'*' | b'+' | b',' | b'%'))
            as u8;
        i += 1;
    }
    t
};

/// How many bytes of `s` a URL could write as three (`%XX`): every byte outside the set no percent-encode set of the standard
/// touches. A serialization is at most the input and twice this, so the memory a parse or an edit needs is known before it starts.
fn may_encode(ctx: &Ctx, s: &str) -> Result<usize> {
    meter::charge(ctx, s.len() / 16 + 1)?;
    Ok(s.bytes().map(|b| usize::from(PLAIN[usize::from(b)])).fold(0, |n, plain| n + 1 - plain))
}

/// A copy of the URL whose serialization is exactly as long as its text. The `url` crate grows its `String` by doubling, so the
/// one it made may hold up to twice what it uses; the copy is what the script heap is told about.
fn exact(ctx: &Ctx, url: &::url::Url) -> Result<::url::Url> {
    meter::charge(ctx, url.as_str().len() / 16 + 1)?;
    Ok(url.clone())
}

/// What a parse made: a URL, a failure of the standard's algorithm, or a refusal of the limits (an input, a base or a result over them).
enum Parsed {
    Url(::url::Url),
    Invalid,
    TooLong,
}

/// Parses `input` against `base`. A host the limits refuse (`host_refused`) and a URL over `MAX_HREF` are `TooLong`. The `url` crate starts its serialization at the
/// input's length and doubles it, and the old and the new block are live together, so what the parse can make (see
/// `may_encode`) is held, three times over, before it starts. That also covers the host's working copies, each at most the input.
fn parse_bounded(ctx: &Ctx, input: &str, base: Option<&::url::Url>) -> Result<Parsed> {
    if host_refused(ctx, input, Scan::Input(base.map(::url::Url::scheme)))? {
        return Ok(Parsed::TooLong);
    }
    let most = base.map_or(0, |b| b.as_str().len()) + input.len() + 2 * may_encode(ctx, input)? + URL_SLACK;
    let _scratch = meter::hold(ctx, 3 * most)?;
    let Ok(parsed) = ::url::Url::options().base_url(base).parse(input) else { return Ok(Parsed::Invalid) };
    if parsed.as_str().len() > MAX_HREF {
        return Ok(Parsed::TooLong);
    }
    exact(ctx, &parsed).map(Parsed::Url)
}

/// Runs `edit` on the URL when what it could make fits `MAX_HREF`; `None` when it might not, with the URL as it was. `removed`
/// is the length of the part `edit` replaces, `tail` the length of the copy it takes of what follows it, and `input` the text it
/// writes. The edit is in place, in a `String` whose capacity is its length (see `exact`): one that grows at most to twice that
/// is moved once, to a block of twice the size; a longer one is held as a parse is. The URL's own hold already counts its first
/// block. The URL ends exactly as long as its text. A caller throws `TOO_LONG` after it has let go of its borrow of the URL.
fn edit_url<R>(
    ctx: &Ctx,
    url: &mut ::url::Url,
    removed: usize,
    tail: usize,
    input: &str,
    edit: impl FnOnce(&mut ::url::Url) -> R,
) -> Result<Option<R>> {
    let len = url.as_str().len();
    let most = len.saturating_sub(removed) + input.len() + 2 * may_encode(ctx, input)? + URL_SLACK;
    if most > MAX_HREF {
        return Ok(None);
    }
    let (moved, after) = if most <= len {
        (0, len)
    } else if most <= 2 * len {
        (2 * len, 2 * len)
    } else {
        (3 * most - len, 2 * most)
    };
    // While the edit runs: the block it moves to, the tail's copy and the input's. Then the copy that shrinks the URL.
    let _scratch = meter::hold(ctx, (moved + tail + input.len()).max(after + most - len))?;
    let done = edit(url);
    *url = exact(ctx, url)?;
    Ok(Some(done))
}

/// Converts the two arguments of the constructor, `parse` and `canParse` (the input first, then the base), and parses them.
fn parse_args<'js>(ctx: &Ctx<'js>, input: Option<Value<'js>>, base: Option<Value<'js>>) -> Result<Parsed> {
    let Some(input) = input else { return Err(arity(ctx)) };
    let input = usv_capped(ctx, &input, MAX_INPUT, MAX_INPUT_BYTES)?;
    live(ctx)?;
    let base = match base.filter(|v| !v.is_undefined()) {
        None => None,
        Some(b) => {
            let b = usv_capped(ctx, &b, MAX_INPUT, MAX_INPUT_BYTES)?;
            live(ctx)?;
            Some(b)
        }
    };
    let (Some(input), base) = (input, base) else { return Ok(Parsed::TooLong) };
    let base = match base {
        Some(None) => return Ok(Parsed::TooLong),
        Some(Some(b)) => Some(b),
        None => None,
    };
    let len = input.len() + base.as_ref().map_or(0, |b| b.len());
    meter::charge(ctx, 2 * len + 1)?;
    let base_url = match base {
        Some(b) => match parse_bounded(ctx, &b, None)? {
            Parsed::Url(u) => {
                // The two parses are two native stretches; the clock is read between them so they are not one.
                meter::tick(ctx)?;
                Some(u)
            }
            refused => return Ok(refused),
        },
        None => None,
    };
    let _base_hold = base_url.as_ref().map(|u| meter::hold(ctx, u.as_str().len())).transpose()?;
    parse_bounded(ctx, &input, base_url.as_ref())
}

fn new_url<'js>(ctx: &Ctx<'js>, params: &Params<'_, 'js>) -> Result<UrlObject<'js>> {
    match parse_args(ctx, params.arg(0), params.arg(1))? {
        Parsed::Url(parsed) => UrlObject::new(ctx, parsed),
        Parsed::Invalid => Err(Exception::throw_type(ctx, INVALID)),
        Parsed::TooLong => Err(Exception::throw_type(ctx, TOO_LONG)),
    }
}

type Write = fn(&mut ::url::Url, &str) -> std::result::Result<(), ()>;

/// The origin of a URL. Only a `blob:` URL's takes work: the crate parses its path again, a fresh parse of up to 147 KiB with a
/// host the scan never saw, so the path is held to the input limits, scanned and charged as an input is, and a path that is
/// refused or does not parse gives the opaque origin, `"null"`, as the standard says of a path that fails to parse. Of the inner URL
/// only `http`/`https` (and the crate's other tuple schemes) have an origin, and a nested `blob:` is opaque, not parsed again. The
/// origin of any other scheme is built from the scheme, host and port the URL already holds, with no parse (ADR-0199 D11).
fn origin_of<'a>(ctx: &Ctx, url: &'a ::url::Url) -> Result<Cow<'a, str>> {
    if url.scheme() != "blob" {
        return Ok(quirks::origin(url).into());
    }
    let path = url.path();
    meter::charge(ctx, 2 * path.len() + 1)?;
    // The path is percent-encoded ASCII, so its length in bytes is also its length in UTF-16 units.
    if path.len() > MAX_INPUT || path.len() > MAX_INPUT_BYTES {
        return Ok("null".into());
    }
    Ok(match parse_bounded(ctx, path, None)? {
        Parsed::Url(inner) if inner.scheme() != "blob" => quirks::origin(&inner).into(),
        _ => "null".into(),
    })
}

/// One attribute of `URL`: a getter over the parsed URL, and a setter when the standard has one.
fn attribute<'js>(
    proto: &Object<'js>,
    name: &'static str,
    read: for<'a> fn(&'a ::url::Url) -> Cow<'a, str>,
    write: Option<Write>,
) -> Result<()> {
    let get = move |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<Value<'js>> {
        let class = receiver::<UrlObject>(&ctx, &this.0)?;
        let url = class.try_borrow()?;
        js_string(&ctx, &read(&url.parsed))
    };
    let Some(write) = write else { return proto.prop(name, Accessor::from(get).configurable().enumerable()) };
    let set = move |ctx: Ctx<'js>, this: This<Value<'js>>, value: Opt<Value<'js>>| -> Result<()> {
        let class = receiver::<UrlObject>(&ctx, &this.0)?;
        let Some(value) = value.0 else { return Err(arity(&ctx)) };
        let input = usv_capped(&ctx, &value, MAX_INPUT, MAX_INPUT_BYTES)?;
        live(&ctx)?;
        let Some(input) = input else { return Err(Exception::throw_type(&ctx, TOO_LONG)) };
        meter::charge(&ctx, 2 * input.len() + 1)?;
        if matches!(name, "host" | "hostname") {
            let scheme = class.try_borrow()?.parsed.scheme().to_owned();
            if host_refused(&ctx, &input, Scan::Setter(&scheme))? {
                return Err(Exception::throw_type(&ctx, TOO_LONG));
            }
        }
        if name == "href" {
            // A fresh parse, held as the constructor's is; the old URL is dropped only once the new one exists.
            let parsed = match parse_bounded(&ctx, &input, None)? {
                Parsed::Url(parsed) => parsed,
                Parsed::Invalid => return Err(Exception::throw_type(&ctx, INVALID)),
                Parsed::TooLong => return Err(Exception::throw_type(&ctx, TOO_LONG)),
            };
            {
                let mut u = class.try_borrow_mut()?;
                u.parsed = parsed;
                u.rehold(&ctx)?;
            }
            return refresh_params(&ctx, &class);
        }
        let edited = {
            let mut u = class.try_borrow_mut()?;
            let removed = read(&u.parsed).len();
            let tail = match name {
                "hash" => 0,
                "search" => u.parsed.fragment().map_or(0, |f| f.len() + 1),
                "pathname" => {
                    u.parsed.query().map_or(0, |q| q.len() + 1) + u.parsed.fragment().map_or(0, |f| f.len() + 1)
                }
                _ => u.parsed.as_str().len(),
            };
            edit_url(&ctx, &mut u.parsed, removed, tail, &input, |url| write(url, &input))?
        };
        if edited.is_none() {
            return Err(Exception::throw_type(&ctx, TOO_LONG));
        }
        class.try_borrow_mut()?.rehold(&ctx)?;
        if name == "search" {
            refresh_params(&ctx, &class)?;
        }
        Ok(())
    };
    proto.prop(name, Accessor::new(get, set).configurable().enumerable())
}

/// Re-reads the linked list after the URL's query changed.
fn refresh_params<'js>(ctx: &Ctx<'js>, url: &Class<'js, UrlObject<'js>>) -> Result<()> {
    let linked = url.try_borrow()?.params.clone();
    if let Some(linked) = linked {
        let pairs = {
            let u = url.try_borrow()?;
            parse_pairs(ctx, u.parsed.query().unwrap_or(""))?
        };
        linked.try_borrow_mut()?.pairs.replace(ctx, pairs)?;
    }
    Ok(())
}

fn set_pathname(u: &mut ::url::Url, s: &str) -> std::result::Result<(), ()> {
    quirks::set_pathname(u, s);
    Ok(())
}

fn set_search(u: &mut ::url::Url, s: &str) -> std::result::Result<(), ()> {
    quirks::set_search(u, s);
    Ok(())
}

fn set_hash(u: &mut ::url::Url, s: &str) -> std::result::Result<(), ()> {
    quirks::set_hash(u, s);
    Ok(())
}

fn url_prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let proto = Object::new(ctx.clone())?;
    attribute(&proto, "href", |u| quirks::href(u).into(), Some(|u, s| quirks::set_href(u, s).map_err(drop)))?;
    let origin = move |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<Value<'js>> {
        let class = receiver::<UrlObject>(&ctx, &this.0)?;
        let url = class.try_borrow()?;
        js_string(&ctx, &origin_of(&ctx, &url.parsed)?)
    };
    proto.prop("origin", Accessor::from(origin).configurable().enumerable())?;
    attribute(&proto, "protocol", |u| quirks::protocol(u).into(), Some(quirks::set_protocol))?;
    attribute(&proto, "username", |u| quirks::username(u).into(), Some(quirks::set_username))?;
    attribute(&proto, "password", |u| quirks::password(u).into(), Some(quirks::set_password))?;
    attribute(&proto, "host", |u| quirks::host(u).into(), Some(quirks::set_host))?;
    attribute(&proto, "hostname", |u| quirks::hostname(u).into(), Some(quirks::set_hostname))?;
    attribute(&proto, "port", |u| quirks::port(u).into(), Some(quirks::set_port))?;
    attribute(&proto, "pathname", |u| quirks::pathname(u).into(), Some(set_pathname))?;
    attribute(&proto, "search", |u| quirks::search(u).into(), Some(set_search))?;
    attribute(&proto, "hash", |u| quirks::hash(u).into(), Some(set_hash))?;
    getter(&proto, "searchParams", |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<Value<'js>> {
        let class = receiver::<UrlObject>(&ctx, &this.0)?;
        let existing = class.try_borrow()?.params.clone();
        if let Some(p) = existing {
            return Ok(p.into_value());
        }
        let pairs = {
            let u = class.try_borrow()?;
            parse_pairs(&ctx, u.parsed.query().unwrap_or(""))?
        };
        let made = Class::instance(ctx.clone(), ParamsObject { pairs, url: Some(class.clone()) })?;
        class.try_borrow_mut()?.params = Some(made.clone());
        Ok(made.into_value())
    })?;
    for name in ["toString", "toJSON"] {
        operation(
            &proto,
            name,
            Function::new(ctx.clone(), |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<Value<'js>> {
                let class = receiver::<UrlObject>(&ctx, &this.0)?;
                let url = class.try_borrow()?;
                js_string(&ctx, quirks::href(&url.parsed))
            })?,
        )?;
    }
    tag(&proto, "URL")?;
    Ok(proto)
}

// ---- URLSearchParams ------------------------------------------------------------------------------------------------------

fn new_params<'js>(ctx: &Ctx<'js>, params: &Params<'_, 'js>) -> Result<ParamsObject<'js>> {
    let pairs = match params.arg(0).filter(|v| !v.is_undefined()) {
        None => Pairs::new(ctx)?,
        Some(init) => init_pairs(ctx, init)?,
    };
    Ok(ParamsObject { pairs, url: None })
}

/// The list a `URLSearchParams` init describes: a sequence of pairs, a record, or a string, in the order WebIDL tries them.
fn init_pairs<'js>(ctx: &Ctx<'js>, init: Value<'js>) -> Result<Pairs> {
    let Some(obj) = init.as_object() else {
        let text = usv(ctx, &init)?;
        live(ctx)?;
        return parse_pairs(ctx, text.strip_prefix('?').unwrap_or(&text));
    };
    let method: Value<'js> = obj.get(PredefinedAtom::SymbolIterator)?;
    live(ctx)?;
    if method.is_undefined() || method.is_null() {
        return record_pairs(ctx, obj);
    }
    let Some(method) = method.as_function() else {
        return Err(Exception::throw_type(ctx, "The iterator is not a function"));
    };
    let mut pairs = Pairs::new(ctx)?;
    for item in Walker::new(ctx, method.call((This(obj.clone()),))?)? {
        let item = item?;
        let (name, value) = pair_of(ctx, item)?;
        pairs.owed += SEQUENCE_UNITS;
        pairs.push(ctx, name.as_bytes(), value.as_bytes())?;
    }
    pairs.settle(ctx)?;
    Ok(pairs)
}

/// The values an iterator hands out, read through its own `next` as the iteration protocol does.
struct Walker<'js> {
    ctx: Ctx<'js>,
    iterator: Object<'js>,
    next: Function<'js>,
}

impl<'js> Walker<'js> {
    fn new(ctx: &Ctx<'js>, iterator: Value<'js>) -> Result<Self> {
        live(ctx)?;
        let Some(iterator) = iterator.into_object() else {
            return Err(Exception::throw_type(ctx, "The iterator is not an object"));
        };
        let next: Value<'js> = iterator.get("next")?;
        live(ctx)?;
        let Some(next) = next.into_function() else { return Err(Exception::throw_type(ctx, "next is not a function")) };
        Ok(Walker { ctx: ctx.clone(), iterator, next })
    }
}

impl<'js> Iterator for Walker<'js> {
    type Item = Result<Value<'js>>;

    fn next(&mut self) -> Option<Self::Item> {
        let step = || -> Result<Option<Value<'js>>> {
            let ctx = &self.ctx;
            let result: Value<'js> = self.next.call((This(self.iterator.clone()),))?;
            live(ctx)?;
            let Some(result) = result.into_object() else {
                return Err(Exception::throw_type(ctx, "The iterator result is not an object"));
            };
            let done: Coerced<bool> = result.get("done")?;
            live(ctx)?;
            if done.0 {
                return Ok(None);
            }
            let value: Value<'js> = result.get("value")?;
            live(ctx)?;
            Ok(Some(value))
        };
        step().transpose()
    }
}

/// One pair of a sequence: an iterable of exactly two values, each converted to a string.
fn pair_of<'js>(ctx: &Ctx<'js>, item: Value<'js>) -> Result<(Held, Held)> {
    let Some(obj) = item.as_object() else { return Err(Exception::throw_type(ctx, "A pair is not an object")) };
    let method: Value<'js> = obj.get(PredefinedAtom::SymbolIterator)?;
    live(ctx)?;
    let Some(method) = method.as_function() else { return Err(Exception::throw_type(ctx, "A pair is not iterable")) };
    let mut items: Vec<Held> = Vec::with_capacity(2);
    for v in Walker::new(ctx, method.call((This(obj.clone()),))?)? {
        let v = v?;
        if items.len() == 2 {
            return Err(Exception::throw_type(ctx, "A pair must have exactly two values"));
        }
        items.push(usv(ctx, &v)?);
        live(ctx)?;
    }
    let (Some(value), Some(name)) = (items.pop(), items.pop()) else {
        return Err(Exception::throw_type(ctx, "A pair must have exactly two values"));
    };
    Ok((name, value))
}

/// The list a record describes: its own enumerable string keys, each read as the key is reached.
fn record_pairs<'js>(ctx: &Ctx<'js>, obj: &Object<'js>) -> Result<Pairs> {
    let mut pairs = Pairs::new(ctx)?;
    for key in obj.own_keys::<Value>(Filter::new().string()) {
        let key = key?;
        live(ctx)?;
        if !buffer::is_own_enumerable(ctx, obj, &key)? {
            live(ctx)?;
            continue;
        }
        live(ctx)?;
        let name = usv(ctx, &key)?;
        let value: Value<'js> = obj.get(key)?;
        live(ctx)?;
        let value = usv(ctx, &value)?;
        live(ctx)?;
        pairs.push(ctx, name.as_bytes(), value.as_bytes())?;
    }
    pairs.settle(ctx)?;
    Ok(pairs)
}

/// Runs `f` on the list, then writes the new query into the linked URL.
fn mutate<'js, R>(
    ctx: &Ctx<'js>,
    class: &Class<'js, ParamsObject<'js>>,
    f: impl FnOnce(&mut Pairs, &Ctx<'js>) -> Result<R>,
) -> Result<R> {
    let r = {
        let mut p = class.try_borrow_mut()?;
        let r = f(&mut p.pairs, ctx)?;
        p.pairs.settle(ctx)?;
        r
    };
    let url = class.try_borrow()?.url.clone();
    if let Some(url) = url {
        let query = serialize_rust(ctx, &class.try_borrow()?.pairs, MAX_INPUT)?;
        // A query the URL parser would not take as input is refused, and the list goes back to what the URL still holds.
        let Some(query) = query else {
            refresh_params(ctx, &url)?;
            return Err(Exception::throw_type(ctx, TOO_LONG));
        };
        meter::charge(ctx, query.len() / 2 + 1)?;
        let fits = {
            let mut u = url.try_borrow_mut()?;
            let removed = u.parsed.query().map_or(0, |q| q.len() + 1);
            let tail = u.parsed.fragment().map_or(0, |f| f.len() + 1);
            let fits = edit_url(ctx, &mut u.parsed, removed, tail, &query, |p| {
                p.set_query(if query.is_empty() { None } else { Some(&query) })
            })?
            .is_some();
            if fits {
                u.rehold(ctx)?;
            }
            fits
        };
        if !fits {
            refresh_params(ctx, &url)?;
            return Err(Exception::throw_type(ctx, TOO_LONG));
        }
    }
    Ok(r)
}

fn two<'js>(ctx: &Ctx<'js>, name: Option<Value<'js>>, value: Option<Value<'js>>) -> Result<(Held, Held)> {
    let (Some(name), Some(value)) = (name, value) else { return Err(arity(ctx)) };
    let name = usv(ctx, &name)?;
    live(ctx)?;
    let value = usv(ctx, &value)?;
    live(ctx)?;
    Ok((name, value))
}

/// The name, and the value when the script passed one that is not `undefined`.
fn name_and_value<'js>(
    ctx: &Ctx<'js>,
    name: Option<Value<'js>>,
    value: Option<Value<'js>>,
) -> Result<(Held, Option<Held>)> {
    let Some(name) = name else { return Err(arity(ctx)) };
    let name = usv(ctx, &name)?;
    live(ctx)?;
    let value = match value.filter(|v| !v.is_undefined()) {
        None => None,
        Some(v) => {
            let v = usv(ctx, &v)?;
            live(ctx)?;
            Some(v)
        }
    };
    Ok((name, value))
}

fn entry<'js>(ctx: &Ctx<'js>, name: &[u8], value: &[u8]) -> Result<Value<'js>> {
    let array = Array::new(ctx.clone())?;
    let item = |v: Value<'js>| Property::from(v).writable().enumerable().configurable();
    array.as_object().prop(0u32, item(js_bytes(ctx, name)?))?;
    array.as_object().prop(1u32, item(js_bytes(ctx, value)?))?;
    Ok(array.into_value())
}

fn params_prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let proto = Object::new(ctx.clone())?;
    operation(
        &proto,
        "append",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, name: Opt<Value<'js>>, value: Opt<Value<'js>>| -> Result<()> {
                let class = receiver::<ParamsObject>(&ctx, &this.0)?;
                let (name, value) = two(&ctx, name.0, value.0)?;
                mutate(&ctx, &class, |p, ctx| p.push(ctx, name.as_bytes(), value.as_bytes()))
            },
        )?
        .with_length(2)?,
    )?;
    operation(
        &proto,
        "delete",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, name: Opt<Value<'js>>, value: Opt<Value<'js>>| -> Result<()> {
                let class = receiver::<ParamsObject>(&ctx, &this.0)?;
                let (name, value) = name_and_value(&ctx, name.0, value.0)?;
                mutate(&ctx, &class, |p, ctx| p.remove(ctx, name.as_bytes(), value.as_ref().map(|v| v.as_bytes())))
            },
        )?
        .with_length(1)?,
    )?;
    operation(
        &proto,
        "get",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, name: Opt<Value<'js>>| -> Result<Value<'js>> {
                let class = receiver::<ParamsObject>(&ctx, &this.0)?;
                let (name, _) = name_and_value(&ctx, name.0, None)?;
                let p = class.try_borrow()?;
                match p.pairs.find(&ctx, name.as_bytes())? {
                    Some(i) => js_bytes(&ctx, p.pairs.value(i)),
                    None => Ok(Value::new_null(ctx.clone())),
                }
            },
        )?
        .with_length(1)?,
    )?;
    operation(
        &proto,
        "getAll",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, name: Opt<Value<'js>>| -> Result<Value<'js>> {
                let class = receiver::<ParamsObject>(&ctx, &this.0)?;
                let (name, _) = name_and_value(&ctx, name.0, None)?;
                let array = Array::new(ctx.clone())?;
                let p = class.try_borrow()?;
                meter::charge(&ctx, 2 * p.pairs.len() + 1)?;
                let mut by = Matcher::new(&ctx);
                let mut at = 0u32;
                for i in 0..p.pairs.len() {
                    if !p.pairs.hit(&mut by, i, name.as_bytes(), None)? {
                        continue;
                    }
                    array.as_object().prop(
                        at,
                        Property::from(js_bytes(&ctx, p.pairs.value(i))?).writable().enumerable().configurable(),
                    )?;
                    at = at.saturating_add(1);
                }
                by.finish()?;
                Ok(array.into_value())
            },
        )?
        .with_length(1)?,
    )?;
    operation(
        &proto,
        "has",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, name: Opt<Value<'js>>, value: Opt<Value<'js>>| -> Result<bool> {
                let class = receiver::<ParamsObject>(&ctx, &this.0)?;
                let (name, value) = name_and_value(&ctx, name.0, value.0)?;
                let p = class.try_borrow()?;
                meter::charge(&ctx, 2 * p.pairs.len() + 1)?;
                let mut by = Matcher::new(&ctx);
                let want = value.as_ref().map(|v| v.as_bytes());
                for i in 0..p.pairs.len() {
                    if p.pairs.hit(&mut by, i, name.as_bytes(), want)? {
                        by.finish()?;
                        return Ok(true);
                    }
                }
                by.finish()?;
                Ok(false)
            },
        )?
        .with_length(1)?,
    )?;
    operation(
        &proto,
        "set",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, name: Opt<Value<'js>>, value: Opt<Value<'js>>| -> Result<()> {
                let class = receiver::<ParamsObject>(&ctx, &this.0)?;
                let (name, value) = two(&ctx, name.0, value.0)?;
                mutate(&ctx, &class, |p, ctx| p.set(ctx, name.as_bytes(), value.as_bytes()))
            },
        )?
        .with_length(2)?,
    )?;
    operation(
        &proto,
        "sort",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<()> {
            let class = receiver::<ParamsObject>(&ctx, &this.0)?;
            mutate(&ctx, &class, |p, ctx| sort_pairs(ctx, p))
        })?,
    )?;
    operation(
        &proto,
        "toString",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<Value<'js>> {
            let class = receiver::<ParamsObject>(&ctx, &this.0)?;
            let p = class.try_borrow()?;
            serialize_js(&ctx, &p.pairs)
        })?,
    )?;
    operation(
        &proto,
        "forEach",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             this: This<Value<'js>>,
             callback: Opt<Value<'js>>,
             this_arg: Opt<Value<'js>>|
             -> Result<()> {
                let class = receiver::<ParamsObject>(&ctx, &this.0)?;
                let Some(callback) = callback.0.and_then(Value::into_function) else {
                    return Err(Exception::throw_type(&ctx, "The callback is not a function"));
                };
                let this_arg = this_arg.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
                let mut at = 0;
                loop {
                    let item = {
                        let p = class.try_borrow()?;
                        if at < p.pairs.len() {
                            Some((js_bytes(&ctx, p.pairs.name(at))?, js_bytes(&ctx, p.pairs.value(at))?))
                        } else {
                            None
                        }
                    };
                    let Some((name, value)) = item else { return Ok(()) };
                    callback.call::<_, Value>((This(this_arg.clone()), value, name, class.clone()))?;
                    live(&ctx)?;
                    at += 1;
                }
            },
        )?
        .with_length(1)?,
    )?;
    getter(&proto, "size", |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<u32> {
        let class = receiver::<ParamsObject>(&ctx, &this.0)?;
        let n = class.try_borrow()?.pairs.len();
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    })?;
    let walk = |ctx: &Ctx<'js>, how: Walk| -> Result<Function<'js>> {
        Function::new(ctx.clone(), move |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<Value<'js>> {
            let params = receiver::<ParamsObject>(&ctx, &this.0)?;
            Ok(Class::instance(ctx, ParamsIterator { params, index: 0, walk: how, done: false })?.into_value())
        })
    };
    operation(&proto, "keys", walk(ctx, Walk::Keys)?)?;
    operation(&proto, "values", walk(ctx, Walk::Values)?)?;
    let entries = walk(ctx, Walk::Entries)?.with_name("entries")?;
    proto.prop("entries", Property::from(entries.clone()).writable().configurable().enumerable())?;
    proto.prop(PredefinedAtom::SymbolIterator, Property::from(entries).writable().configurable())?;
    tag(&proto, "URLSearchParams")?;
    Ok(proto)
}

fn iterator_prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    // %IteratorPrototype% by the engine's class slot, not through the global a script may have replaced.
    let Some(parent) = buffer::iterator_proto(ctx)?.into_object() else {
        return Err(Exception::throw_type(ctx, "Iterator is unavailable"));
    };
    let proto = Object::new_proto(ctx.clone(), Some(&parent))?;
    operation(
        &proto,
        "next",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<Value<'js>> {
            let it = receiver::<ParamsIterator>(&ctx, &this.0)?;
            let (params, index, walk, done) = {
                let i = it.try_borrow()?;
                (i.params.clone(), i.index, i.walk, i.done)
            };
            let item = if done {
                None
            } else {
                let p = params.try_borrow()?;
                if index >= p.pairs.len() {
                    None
                } else {
                    let (n, v) = (p.pairs.name(index), p.pairs.value(index));
                    Some(match walk {
                        Walk::Keys => js_bytes(&ctx, n)?,
                        Walk::Values => js_bytes(&ctx, v)?,
                        Walk::Entries => entry(&ctx, n, v)?,
                    })
                }
            };
            {
                let mut i = it.try_borrow_mut()?;
                match item {
                    Some(_) => i.index = index + 1,
                    None => i.done = true,
                }
            }
            let result = Object::new(ctx.clone())?;
            let member = |v: Value<'js>| Property::from(v).writable().enumerable().configurable();
            let finished = item.is_none();
            result.prop("value", member(item.unwrap_or_else(|| Value::new_undefined(ctx.clone()))))?;
            result.prop("done", member(Value::new_bool(ctx.clone(), finished)))?;
            Ok(result.into_value())
        })?,
    )?;
    tag(&proto, "URLSearchParams Iterator")?;
    Ok(proto)
}

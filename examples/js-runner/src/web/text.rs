//! `TextEncoder` and `TextDecoder` (restactd#2198): the WHATWG Encoding API for UTF-8 only.
//!
//! Every conversion of an argument (`ToString`, an options getter) happens before a buffer's bytes are read, and `live` follows
//! each step that ran script, so a stop is never answered with a value (ADR-0179 D9). Output is built by the engine, so the
//! script heap counts it; Rust scratch holds a `Charge`.

use super::buffer::{self, Kind};
use super::meter;
use crate::heap::Charge;
use crate::live;
use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{JsClass, Readable, Trace, Tracer};
use rquickjs::convert::Coerced;
use rquickjs::function::{IntoJsFunc, Opt, Params, RustFunction, This};
use rquickjs::object::{Accessor, Property};
use rquickjs::{Class, Constructor, Ctx, Exception, Function, JsLifetime, Object, Result, Value};
use std::cell::Cell;

const REPLACEMENT: [u8; 3] = [0xEF, 0xBF, 0xBD];

pub(crate) struct Encoder;

pub(crate) struct Decoder {
    fatal: bool,
    ignore_bom: bool,
    state: Cell<DecState>,
}

/// What a decoder keeps between calls: the bytes of a character cut off by the end of a chunk, and whether the start of the
/// stream has been seen (the BOM is only dropped there).
#[derive(Clone, Copy, Default)]
struct DecState {
    pending: [u8; 3],
    pending_len: usize,
    bom_seen: bool,
}

macro_rules! plain_class {
    ($t:ident, $name:literal, $proto:expr) => {
        impl<'js> Trace<'js> for $t {
            fn trace<'a>(&self, _tracer: Tracer<'a, 'js>) {}
        }
        // SAFETY: the type holds no JS values.
        unsafe impl<'js> JsLifetime<'js> for $t {
            type Changed<'to> = $t;
        }
        impl<'js> JsClass<'js> for $t {
            const NAME: &'static str = $name;
            type Mutable = Readable;
            fn prototype(ctx: &Ctx<'js>) -> Result<Option<Object<'js>>> {
                $proto(ctx).map(Some)
            }
            fn constructor(_ctx: &Ctx<'js>) -> Result<Option<Constructor<'js>>> {
                Ok(None)
            }
        }
    };
}

plain_class!(Encoder, "TextEncoder", encoder_prototype);
plain_class!(Decoder, "TextDecoder", decoder_prototype);

/// The `TextEncoder` constructor, built when a script first reads the name.
pub(crate) fn encoder<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    Ok(constructor::<Encoder>(ctx, "TextEncoder", 0, new_encoder)?.into_value())
}

/// The `TextDecoder` constructor, built when a script first reads the name.
pub(crate) fn decoder<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    Ok(constructor::<Decoder>(ctx, "TextDecoder", 0, new_decoder)?.into_value())
}

/// A constructor that needs `new`. `build` converts the arguments, which can run script; the prototype is read from `new.target`
/// after that, as WebIDL orders it. The default prototype lives in the runtime's class registry, so no closure keeps a value
/// the engine's collector cannot see.
pub(super) fn constructor<'js, C: JsClass<'js> + 'js>(
    ctx: &Ctx<'js>,
    name: &str,
    length: usize,
    build: fn(&Ctx<'js>, &Params<'_, 'js>) -> Result<C>,
) -> Result<Function<'js>> {
    let call = RustFunction(Box::new(move |params: Params<'_, 'js>| -> Result<Value<'js>> {
        let ctx = params.ctx().clone();
        if !params.is_constructor() {
            return Err(Exception::throw_type(&ctx, "Class constructor cannot be invoked without 'new'"));
        }
        let value = build(&ctx, &params)?;
        live(&ctx)?;
        let from_target: Value<'js> = match params.this().as_object() {
            Some(target) => target.get(PredefinedAtom::Prototype)?,
            None => Value::new_undefined(ctx.clone()),
        };
        live(&ctx)?;
        let proto = match from_target.into_object() {
            Some(p) => p,
            None => Class::<C>::prototype(&ctx)?.ok_or(rquickjs::Error::Exception)?,
        };
        Ok(Class::instance_proto(value, proto)?.into_value())
    }));
    let function = Class::instance(ctx.clone(), call)?
        .into_value()
        .into_function()
        .ok_or(rquickjs::Error::Exception)?
        .with_name(name)?
        .with_length(length)?
        .with_constructor(true);
    let proto = Class::<C>::prototype(ctx)?.ok_or(rquickjs::Error::Exception)?;
    function.prop("prototype", Property::from(proto.clone()))?;
    proto.prop("constructor", Property::from(function.clone()).writable().configurable())?;
    Ok(function)
}

/// The receiver of a method, which must be an instance of the class. Asking the engine whether an object is one can raise and
/// clear a TypeError whose stack-trace hook is script, so a stop is checked before the refusal.
pub(super) fn receiver<'js, C: JsClass<'js>>(ctx: &Ctx<'js>, this: &Value<'js>) -> Result<Class<'js, C>> {
    if let Some(class) = this.as_object().and_then(Class::<C>::from_object) {
        return Ok(class);
    }
    live(ctx)?;
    Err(Exception::throw_type(ctx, "Illegal invocation"))
}

pub(super) fn operation<'js>(proto: &Object<'js>, name: &str, f: Function<'js>) -> Result<()> {
    proto.prop(name, Property::from(f.with_name(name)?).writable().configurable().enumerable())
}

pub(super) fn tag<'js>(proto: &Object<'js>, name: &str) -> Result<()> {
    proto.prop(PredefinedAtom::SymbolToStringTag, Property::from(name).configurable())
}

pub(super) fn getter<'js, F, A>(proto: &Object<'js>, name: &str, f: F) -> Result<()>
where
    F: IntoJsFunc<'js, A> + 'js,
{
    proto.prop(name, Accessor::from(f).configurable().enumerable())
}

fn new_encoder<'js>(_ctx: &Ctx<'js>, _params: &Params<'_, 'js>) -> Result<Encoder> {
    Ok(Encoder)
}

fn encoder_prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let proto = Object::new(ctx.clone())?;
    getter(&proto, "encoding", |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<&'static str> {
        receiver::<Encoder>(&ctx, &this.0)?;
        Ok("utf-8")
    })?;
    operation(
        &proto,
        "encode",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, input: Opt<Value<'js>>| -> Result<Value<'js>> {
                receiver::<Encoder>(&ctx, &this.0)?;
                let text = text_of(&ctx, input.0)?;
                live(&ctx)?;
                encode(&ctx, &text)
            },
        )?,
    )?;
    operation(
        &proto,
        "encodeInto",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             this: This<Value<'js>>,
             source: Opt<Value<'js>>,
             dest: Opt<Value<'js>>|
             -> Result<Value<'js>> {
                receiver::<Encoder>(&ctx, &this.0)?;
                let text = text_of(&ctx, source.0)?;
                live(&ctx)?;
                let Some(dest) = dest.0 else {
                    return Err(Exception::throw_type(&ctx, "destination is not a Uint8Array"));
                };
                let kind = buffer::classify(&ctx, &dest)?;
                if !matches!(kind, Kind::Typed(buffer::UINT8)) {
                    return Err(Exception::throw_type(&ctx, "destination is not a Uint8Array"));
                }
                encode_into(&ctx, &text, &dest, kind)
            },
        )?
        .with_length(2)?,
    )?;
    tag(&proto, "TextEncoder")?;
    Ok(proto)
}

/// The argument as a string value: `undefined` is the empty string, anything else goes through `ToString`.
fn text_of<'js>(ctx: &Ctx<'js>, v: Option<Value<'js>>) -> Result<Value<'js>> {
    match v {
        Some(v) if !v.is_undefined() => buffer::to_string_value(ctx, &v),
        _ => buffer::new_string(ctx, b""),
    }
}

/// Chars one native step converts: the engine's conversion of a string costs up to about 200 fuel a char (a lone surrogate), so
/// a step stays well under the 10M fuel ADR-0182 allows between clock reads.
pub(super) const STEP: usize = 32 * 1024;

/// Whether `bytes` (the engine's WTF-8) ends in a lone high surrogate, which the next char may complete.
fn ends_in_high_surrogate(bytes: &[u8]) -> bool {
    bytes.len() >= 3 && bytes[bytes.len() - 3] == 0xED && (0xA0..=0xAF).contains(&bytes[bytes.len() - 2])
}

/// Calls `f` on the string's WTF-8, in pieces of at most `STEP` chars when it is longer (each piece cut so no surrogate pair is
/// split), charging each piece. `f` runs no script and returns whether to go on.
pub(super) fn each_piece<'js>(
    ctx: &Ctx<'js>,
    text: &Value<'js>,
    mut f: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<()> {
    let len = buffer::string_len(ctx, text)?;
    if len <= STEP {
        meter::charge(ctx, len / 4 + 1)?;
        return buffer::with_wtf8(ctx, text, |bytes| f(bytes).map(drop));
    }
    let slicer = buffer::Slicer::new(ctx)?;
    let mut from = 0;
    while from < len {
        let to = (from + STEP).min(len);
        meter::charge(ctx, (to - from) / 4 + 1)?;
        let piece = slicer.slice(text, from, to)?;
        let (go, next) = buffer::with_wtf8(ctx, &piece, |bytes| {
            // A pair cut by the piece's end is read whole by the next piece.
            let (bytes, next) = if to < len && ends_in_high_surrogate(bytes) {
                (&bytes[..bytes.len() - 3], to - 1)
            } else {
                (bytes, to)
            };
            f(bytes).map(|go| (go, next))
        })?;
        if !go {
            break;
        }
        from = next;
    }
    Ok(())
}

fn encode<'js>(ctx: &Ctx<'js>, text: &Value<'js>) -> Result<Value<'js>> {
    let len = buffer::string_len(ctx, text)?;
    if len <= STEP {
        meter::charge(ctx, len / 4 + 1)?;
        return buffer::with_wtf8(ctx, text, |bytes| {
            meter::charge(ctx, bytes.len() / 16)?;
            if !has_surrogate_lead(bytes) {
                return buffer::new_uint8_array(ctx, bytes);
            }
            let _hold = meter::hold(ctx, bytes.len())?;
            let mut scrubbed = Vec::with_capacity(bytes.len());
            scrub_into(ctx, &mut scrubbed, bytes)?;
            buffer::new_uint8_array(ctx, &scrubbed)
        });
    }
    // The output's size is known only when every piece is converted, so the pieces wait in scratch the cap is told about, and
    // none is ever copied to make room for the next.
    let mut holds = Vec::new();
    let mut parts: Vec<Vec<u8>> = Vec::new();
    each_piece(ctx, text, |bytes| {
        holds.push(meter::hold(ctx, bytes.len())?);
        let mut part = Vec::with_capacity(bytes.len());
        scrub_into(ctx, &mut part, bytes)?;
        parts.push(part);
        Ok(true)
    })?;
    buffer::new_uint8_array_of(ctx, &parts)
}

/// Whether `bytes` (the engine's WTF-8) may hold a lone surrogate: every one starts with `ED`. Without that byte the text is
/// UTF-8 already, and the search is cheaper than validating it.
fn has_surrogate_lead(bytes: &[u8]) -> bool {
    bytes.contains(&0xED)
}

/// Appends the engine's WTF-8 with each lone surrogate (`ED A0..BF xx`) replaced by U+FFFD, which is three bytes too.
pub(super) fn scrub_into(ctx: &Ctx, out: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let start = out.len();
    out.extend_from_slice(bytes);
    if !has_surrogate_lead(bytes) {
        return Ok(());
    }
    let tail = &mut out[start..];
    let mut i = 0;
    while i < tail.len() {
        let end = (i + 16 * 1024).min(tail.len());
        meter::charge(ctx, (end - i) / 4 + 1)?;
        while let Some(p) = tail[i..end].iter().position(|&b| b == 0xED) {
            i += p;
            if tail.get(i + 1).is_some_and(|&b| b >= 0xA0) && i + 3 <= tail.len() {
                tail[i..i + 3].copy_from_slice(&REPLACEMENT);
                i += 3;
            } else {
                i += 1;
            }
            if i >= end {
                break;
            }
        }
        i = i.max(end);
    }
    Ok(())
}

fn encode_into<'js>(ctx: &Ctx<'js>, text: &Value<'js>, dest: &Value<'js>, kind: Kind) -> Result<Value<'js>> {
    let (mut read, mut written) = (0, 0);
    each_piece(ctx, text, |src| {
        // The destination is read again for each piece, which runs no script between the read and the copy.
        let done = buffer::with_bytes(ctx, dest, kind, |dst| {
            let room = dst.get_mut(written..).unwrap_or_default();
            write_into(ctx, src, room)
        })?;
        let Some((r, w, all)) = done else { return Ok(false) };
        (read, written) = (read + r, written + w);
        Ok(all)
    })?;
    let result = Object::new(ctx.clone())?;
    let member = |v: usize| Property::from(v as f64).writable().enumerable().configurable();
    result.prop("read", member(read))?;
    result.prop("written", member(written))?;
    Ok(result.into_value())
}

/// Copies whole code points of `src` into `dst` while they fit; returns the UTF-16 units read, the bytes written and whether
/// all of `src` went.
fn write_into(ctx: &Ctx, src: &[u8], dst: &mut [u8]) -> Result<(usize, usize, bool)> {
    meter::charge(ctx, src.len() / 8 + 1)?;
    let (mut i, mut w, mut read) = (0, 0, 0);
    while i < src.len() {
        // An ASCII run goes in one copy.
        let run = src[i..].iter().position(|&b| b >= 0x80).unwrap_or(src.len() - i);
        let n = run.min(dst.len() - w);
        dst[w..w + n].copy_from_slice(&src[i..i + n]);
        (i, w, read) = (i + n, w + n, read + n);
        if n < run {
            return Ok((read, w, false));
        }
        if i == src.len() {
            break;
        }
        let b = src[i];
        let len = if b < 0xE0 {
            2
        } else if b < 0xF0 {
            3
        } else {
            4
        };
        let Some(from) = src.get(i..i + len) else { return Ok((read, w, false)) };
        let Some(to) = dst.get_mut(w..w + len) else { return Ok((read, w, false)) };
        if len == 3 && b == 0xED && from[1] >= 0xA0 {
            to.copy_from_slice(&REPLACEMENT);
        } else {
            to.copy_from_slice(from);
        }
        i += len;
        w += len;
        read += if len == 4 { 2 } else { 1 };
    }
    Ok((read, w, true))
}

fn new_decoder<'js>(ctx: &Ctx<'js>, params: &Params<'_, 'js>) -> Result<Decoder> {
    let label_ok = match params.arg(0).filter(|v| !v.is_undefined()) {
        None => true,
        Some(v) => is_utf8_label(ctx, &buffer::to_string_value(ctx, &v)?)?,
    };
    let (fatal, ignore_bom) = match options(ctx, params.arg(1))? {
        None => (false, false),
        Some(o) => {
            let fatal = o.get::<_, Coerced<bool>>("fatal")?.0;
            let ignore_bom = o.get::<_, Coerced<bool>>("ignoreBOM")?.0;
            (fatal, ignore_bom)
        }
    };
    live(ctx)?;
    if !label_ok {
        return Err(Exception::throw_range(ctx, "only the utf-8 encoding is supported"));
    }
    Ok(Decoder { fatal, ignore_bom, state: Cell::new(DecState::default()) })
}

/// A dictionary argument: `undefined` and `null` are absent, an object is read, anything else is a TypeError.
fn options<'js>(ctx: &Ctx<'js>, v: Option<Value<'js>>) -> Result<Option<Object<'js>>> {
    match v {
        None => Ok(None),
        Some(v) if v.is_undefined() || v.is_null() => Ok(None),
        Some(v) => match v.into_object() {
            Some(o) => Ok(Some(o)),
            None => Err(Exception::throw_type(ctx, "options is not an object")),
        },
    }
}

fn is_utf8_label<'js>(ctx: &Ctx<'js>, label: &Value<'js>) -> Result<bool> {
    // Longer than any label is no label; the copy below stays small.
    if buffer::string_len(ctx, label)? > 64 {
        return Ok(false);
    }
    let Some(s) = label.as_string().and_then(|s| s.to_string().ok()) else { return Ok(false) };
    let s = s.trim_matches(|c| matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ')).to_ascii_lowercase();
    Ok(matches!(
        s.as_str(),
        "utf-8" | "utf8" | "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "x-unicode20utf8"
    ))
}

fn decoder_prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let proto = Object::new(ctx.clone())?;
    getter(&proto, "encoding", |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<&'static str> {
        receiver::<Decoder>(&ctx, &this.0)?;
        Ok("utf-8")
    })?;
    getter(&proto, "fatal", |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<bool> {
        Ok(receiver::<Decoder>(&ctx, &this.0)?.borrow().fatal)
    })?;
    getter(&proto, "ignoreBOM", |ctx: Ctx<'js>, this: This<Value<'js>>| -> Result<bool> {
        Ok(receiver::<Decoder>(&ctx, &this.0)?.borrow().ignore_bom)
    })?;
    operation(
        &proto,
        "decode",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, this: This<Value<'js>>, input: Opt<Value<'js>>, opts: Opt<Value<'js>>| {
                decode_call(&ctx, &this.0, input.0, opts.0)
            },
        )?,
    )?;
    tag(&proto, "TextDecoder")?;
    Ok(proto)
}

fn decode_call<'js>(
    ctx: &Ctx<'js>,
    this: &Value<'js>,
    input: Option<Value<'js>>,
    opts: Option<Value<'js>>,
) -> Result<Value<'js>> {
    let decoder = receiver::<Decoder>(ctx, this)?;
    // The input's type is checked first, then the options are read, and only then are its bytes: a getter may change them.
    let input = match input.filter(|v| !v.is_undefined()) {
        None => None,
        Some(v) => match buffer::classify(ctx, &v)? {
            Kind::Other => return Err(Exception::throw_type(ctx, "input is not a buffer source")),
            kind => Some((v, kind)),
        },
    };
    let stream = match options(ctx, opts)? {
        None => false,
        Some(o) => o.get::<_, Coerced<bool>>("stream")?.0,
    };
    live(ctx)?;
    let (fatal, ignore_bom, state) = {
        let d = decoder.borrow();
        (d.fatal, d.ignore_bom, d.state.get())
    };
    let run = |bytes: &[u8]| decode(ctx, bytes, state, fatal, ignore_bom, stream);
    let decoded = match &input {
        None => run(&[])?,
        Some((v, kind)) => match buffer::with_bytes(ctx, v, *kind, |b| run(b))? {
            Some(d) => d,
            None => run(&[])?,
        },
    };
    let (text, next) = decoded;
    match text {
        Some(text) => {
            decoder.borrow().state.set(next);
            Ok(text)
        }
        None => {
            decoder.borrow().state.set(DecState::default());
            Err(Exception::throw_type(ctx, "The encoded data was not valid utf-8"))
        }
    }
}

/// Whether `s` is a proper prefix of one UTF-8 sequence (or all of one): the shape of a character cut off by a chunk's end.
fn is_prefix(s: &[u8]) -> bool {
    let Some(&lead) = s.first() else { return false };
    let (second, need): ((u8, u8), usize) = match lead {
        0xC2..=0xDF => ((0x80, 0xBF), 2),
        0xE0 => ((0xA0, 0xBF), 3),
        0xE1..=0xEC | 0xEE..=0xEF => ((0x80, 0xBF), 3),
        0xED => ((0x80, 0x9F), 3),
        0xF0 => ((0x90, 0xBF), 4),
        0xF1..=0xF3 => ((0x80, 0xBF), 4),
        0xF4 => ((0x80, 0x8F), 4),
        _ => return false,
    };
    s.len() <= need
        && s.iter().enumerate().skip(1).all(|(i, &b)| {
            if i == 1 {
                (second.0..=second.1).contains(&b)
            } else {
                (0x80..=0xBF).contains(&b)
            }
        })
}

fn sequence_len(lead: u8) -> usize {
    match lead {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

/// A decode's result: the text as a JS string (`None` when a fatal decoder met an error) and the decoder's next state.
type Decoded<'js> = (Option<Value<'js>>, DecState);

/// Input a walk validates between charges, and the text one engine string is built from. At about 90 fuel a byte for the
/// widest text the engine builds, a piece stays well under the 10M fuel ADR-0182 allows between clock reads.
pub(super) const WINDOW: usize = 32 * 1024;
/// Poll units charged for one replacement, which costs a few hundred fuel to find and write.
const REPLACEMENT_UNITS: usize = 4;

/// The text of one decode, built as pieces of at most `WINDOW` bytes joined into a balanced rope by the engine, so no step
/// handles the whole input at once and no copy of it is made.
pub(super) struct Text<'a, 'js> {
    ctx: &'a Ctx<'js>,
    /// Bytes waiting for the next piece, at most `WINDOW`.
    scratch: Vec<u8>,
    _hold: Option<Charge>,
    /// Finished pieces; each holds twice the pieces of the one under it, so the joins nest to the depth of a binary tree.
    joined: Vec<(Value<'js>, u32)>,
    /// Whether a leading byte-order mark is dropped, and whether the stream's first text has been seen.
    strip_bom: bool,
    seen: bool,
}

impl<'a, 'js> Text<'a, 'js> {
    pub(super) fn new(ctx: &'a Ctx<'js>, strip_bom: bool, seen: bool) -> Self {
        Text { ctx, scratch: Vec::new(), _hold: None, joined: Vec::new(), strip_bom, seen }
    }

    /// Adds whole characters of valid UTF-8.
    pub(super) fn emit(&mut self, mut bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if !self.seen {
            self.seen = true;
            if self.strip_bom && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                bytes = &bytes[3..];
            }
        }
        while !bytes.is_empty() {
            if self.scratch.is_empty() && bytes.len() >= WINDOW {
                let n = floor_boundary(bytes, WINDOW);
                self.piece(&bytes[..n])?;
                bytes = &bytes[n..];
                continue;
            }
            if WINDOW - self.scratch.len() < 4 {
                self.flush()?;
                continue;
            }
            if self._hold.is_none() {
                self._hold = Some(meter::hold(self.ctx, WINDOW + 8)?);
            }
            let room = WINDOW - self.scratch.len();
            let n = if bytes.len() <= room { bytes.len() } else { floor_boundary(bytes, room) };
            self.scratch.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        if self.scratch.is_empty() {
            return Ok(());
        }
        let scratch = std::mem::take(&mut self.scratch);
        let done = self.piece(&scratch);
        self.scratch = scratch;
        self.scratch.clear();
        done
    }

    /// Builds one engine string from `bytes` and joins it to the ones before. Charged by its size: the engine's conversion
    /// costs 45 fuel a byte for ASCII and about twice that for wide text.
    fn piece(&mut self, bytes: &[u8]) -> Result<()> {
        meter::charge(self.ctx, bytes.len() / 2 + 1)?;
        let mut cur = (buffer::new_string(self.ctx, bytes)?, 0);
        while self.joined.last().is_some_and(|top| top.1 == cur.1) {
            let Some((below, _)) = self.joined.pop() else { break };
            cur = (buffer::concat(self.ctx, below, cur.0)?, cur.1 + 1);
        }
        self.joined.push(cur);
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<Value<'js>> {
        if self.joined.is_empty() {
            // One piece, as nearly every decode is, needs no join.
            meter::charge(self.ctx, self.scratch.len() / 2 + 1)?;
            return buffer::new_string(self.ctx, &self.scratch);
        }
        self.flush()?;
        let Some((mut text, _)) = self.joined.pop() else { return buffer::new_string(self.ctx, b"") };
        while let Some((below, _)) = self.joined.pop() {
            text = buffer::concat(self.ctx, below, text)?;
        }
        Ok(text)
    }
}

/// The largest length at most `n` at which `bytes` (whole characters) can be cut.
fn floor_boundary(bytes: &[u8], mut n: usize) -> usize {
    if n >= bytes.len() {
        return bytes.len();
    }
    while n > 0 && bytes[n] & 0xC0 == 0x80 {
        n -= 1;
    }
    n
}

/// The WHATWG UTF-8 decoder over one call's bytes. The result is a string the engine builds, in pieces (see `Text`).
fn decode<'js>(
    ctx: &Ctx<'js>,
    input: &[u8],
    state: DecState,
    fatal: bool,
    ignore_bom: bool,
    stream: bool,
) -> Result<Decoded<'js>> {
    let invalid = || Ok((None, DecState::default()));
    let mut out = Text::new(ctx, !ignore_bom, state.bom_seen);
    let mut pos = 0;
    let mut tail = (state.pending, state.pending_len);
    if state.pending_len > 0 {
        let mut seq = [0u8; 4];
        seq[..state.pending_len].copy_from_slice(&state.pending[..state.pending_len]);
        let mut n = state.pending_len;
        let need = sequence_len(seq[0]);
        while let Some(&b) = input.get(pos) {
            seq[n] = b;
            if is_prefix(&seq[..=n]) {
                n += 1;
                pos += 1;
                if n == need {
                    out.emit(&seq[..n])?;
                    n = 0;
                    break;
                }
            } else {
                if fatal {
                    return invalid();
                }
                out.emit(&REPLACEMENT)?;
                n = 0;
                break;
            }
        }
        tail = ([0; 3], 0);
        if n > 0 {
            // The chunk ended inside the character: held for the next call, or the end of the stream.
            if stream {
                tail = ([seq[0], seq[1], seq[2]], n);
            } else if fatal {
                return invalid();
            } else {
                out.emit(&REPLACEMENT)?;
            }
        }
    }
    let Some(cut) = walk(ctx, &input[pos..], stream, fatal, &mut out)? else { return invalid() };
    if cut.1 > 0 {
        tail = cut;
    }
    let bom_seen = out.seen;
    let value = out.finish()?;
    let next = if stream { DecState { pending: tail.0, pending_len: tail.1, bom_seen } } else { DecState::default() };
    Ok((Some(value), next))
}

/// Walks `rest` in windows, charging each, and adds the valid runs and the replacements to `out`. A character cut by a
/// window's end moves to the next window; one cut by the end of the input is returned when `stream`, else replaced. `None`:
/// a fatal decoder met an error.
fn walk<'js>(
    ctx: &Ctx<'js>,
    rest: &[u8],
    stream: bool,
    fatal: bool,
    out: &mut Text<'_, 'js>,
) -> Result<Option<([u8; 3], usize)>> {
    let mut cut = ([0u8; 3], 0);
    let mut i = 0;
    while i < rest.len() {
        let end = (i + WINDOW).min(rest.len());
        let mut next = end;
        let mut owed = 0;
        let mut w = &rest[i..end];
        loop {
            let e = match std::str::from_utf8(w) {
                Ok(_) => {
                    out.emit(w)?;
                    break;
                }
                Err(e) => e,
            };
            let (good, after) = w.split_at(e.valid_up_to());
            out.emit(good)?;
            match e.error_len() {
                Some(n) => {
                    if fatal {
                        return Ok(None);
                    }
                    out.emit(&REPLACEMENT)?;
                    owed += REPLACEMENT_UNITS;
                    if owed >= 1024 {
                        meter::charge(ctx, owed)?;
                        owed = 0;
                    }
                    w = &after[n..];
                }
                None if end < rest.len() => {
                    next = end - after.len();
                    break;
                }
                None if stream => {
                    cut.0[..after.len()].copy_from_slice(after);
                    cut.1 = after.len();
                    break;
                }
                None => {
                    if fatal {
                        return Ok(None);
                    }
                    out.emit(&REPLACEMENT)?;
                    break;
                }
            }
        }
        meter::charge(ctx, (next - i) / 16 + 1 + owed)?;
        i = next;
    }
    Ok(Some(cut))
}

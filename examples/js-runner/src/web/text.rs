//! `TextEncoder` and `TextDecoder` (restactd#2198): the WHATWG Encoding API for UTF-8 only.
//!
//! Every conversion of an argument (`ToString`, an options getter) happens before a buffer's bytes are read, and `live` follows
//! each step that ran script, so a stop is never answered with a value (ADR-0179 D9). Output is built by the engine, so the
//! script heap counts it; Rust scratch holds a `Charge`.

use super::buffer::{self, Kind};
use super::meter;
use crate::live;
use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{JsClass, Readable, Trace, Tracer};
use rquickjs::convert::Coerced;
use rquickjs::function::{IntoJsFunc, Opt, Params, RustFunction, This};
use rquickjs::object::{Accessor, Property};
use rquickjs::{Class, Constructor, Ctx, Exception, Function, JsLifetime, Object, Result, Value};
use std::borrow::Cow;
use std::cell::Cell;

/// The most input a native step handles between charges.
const PIECE: usize = 256 * 1024;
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

pub(crate) fn install<'js>(ctx: &Ctx<'js>, g: &Object<'js>) -> Result<()> {
    g.prop(
        "TextEncoder",
        Property::from(constructor::<Encoder>(ctx, "TextEncoder", 0, new_encoder)?).writable().configurable(),
    )?;
    g.prop(
        "TextDecoder",
        Property::from(constructor::<Decoder>(ctx, "TextDecoder", 0, new_decoder)?).writable().configurable(),
    )
}

/// A constructor that needs `new`. `build` converts the arguments, which can run script; the prototype is read from `new.target`
/// after that, as WebIDL orders it. The default prototype lives in the runtime's class registry, so no closure keeps a value
/// the engine's collector cannot see.
fn constructor<'js, C: JsClass<'js> + 'static>(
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
fn receiver<'js, C: JsClass<'js>>(ctx: &Ctx<'js>, this: &Value<'js>) -> Result<Class<'js, C>> {
    if let Some(class) = this.as_object().and_then(Class::<C>::from_object) {
        return Ok(class);
    }
    live(ctx)?;
    Err(Exception::throw_type(ctx, "Illegal invocation"))
}

fn operation<'js>(proto: &Object<'js>, name: &str, f: Function<'js>) -> Result<()> {
    proto.prop(name, Property::from(f.with_name(name)?).writable().configurable().enumerable())
}

fn tag<'js>(proto: &Object<'js>, name: &str) -> Result<()> {
    proto.prop(PredefinedAtom::SymbolToStringTag, Property::from(name).configurable())
}

fn getter<'js, F, A>(proto: &Object<'js>, name: &str, f: F) -> Result<()>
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

fn encode<'js>(ctx: &Ctx<'js>, text: &Value<'js>) -> Result<Value<'js>> {
    meter::charge(ctx, buffer::string_len(ctx, text)? / 16 + 1)?;
    buffer::with_wtf8(ctx, text, |bytes| {
        meter::charge(ctx, bytes.len() / 16)?;
        if std::str::from_utf8(bytes).is_ok() {
            return buffer::new_uint8_array(ctx, bytes);
        }
        let _hold = meter::hold(ctx, bytes.len())?;
        let scrubbed = scrub(ctx, bytes)?;
        buffer::new_uint8_array(ctx, &scrubbed)
    })
}

/// The engine's WTF-8 with each lone surrogate (`ED A0..BF xx`) replaced by U+FFFD, which is three bytes too.
fn scrub(ctx: &Ctx, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let end = (i + PIECE).min(bytes.len());
        meter::charge(ctx, (end - i) / 16 + 1)?;
        while i < end {
            match bytes[i..end].iter().position(|&b| b == 0xED) {
                None => {
                    out.extend_from_slice(&bytes[i..end]);
                    i = end;
                }
                Some(p) => {
                    out.extend_from_slice(&bytes[i..i + p]);
                    i += p;
                    if bytes.get(i + 1).is_some_and(|&b| b >= 0xA0) {
                        out.extend_from_slice(&REPLACEMENT);
                        i += 3;
                    } else {
                        out.push(0xED);
                        i += 1;
                    }
                }
            }
        }
    }
    Ok(out)
}

fn encode_into<'js>(ctx: &Ctx<'js>, text: &Value<'js>, dest: &Value<'js>, kind: Kind) -> Result<Value<'js>> {
    meter::charge(ctx, buffer::string_len(ctx, text)? / 16 + 1)?;
    let (read, written) = buffer::with_wtf8(ctx, text, |src| {
        let done = buffer::with_bytes(ctx, dest, kind, |dst| write_into(ctx, src, dst))?;
        Ok(done.unwrap_or((0, 0)))
    })?;
    let result = Object::new(ctx.clone())?;
    let member = |v: usize| Property::from(v as f64).writable().enumerable().configurable();
    result.prop("read", member(read))?;
    result.prop("written", member(written))?;
    Ok(result.into_value())
}

/// Copies whole code points of `src` into `dst` while they fit; returns the UTF-16 units read and the bytes written.
fn write_into(ctx: &Ctx, src: &[u8], dst: &mut [u8]) -> Result<(usize, usize)> {
    let (mut i, mut w, mut read) = (0, 0, 0);
    while i < src.len() {
        let end = (i + PIECE).min(src.len());
        meter::charge(ctx, (end - i) / 16 + 1)?;
        while i < end {
            let b = src[i];
            let len = if b < 0x80 {
                1
            } else if b < 0xE0 {
                2
            } else if b < 0xF0 {
                3
            } else {
                4
            };
            let Some(from) = src.get(i..i + len) else { return Ok((read, w)) };
            let Some(to) = dst.get_mut(w..w + len) else { return Ok((read, w)) };
            if len == 3 && b == 0xED && from[1] >= 0xA0 {
                to.copy_from_slice(&REPLACEMENT);
            } else {
                to.copy_from_slice(from);
            }
            i += len;
            w += len;
            read += if len == 4 { 2 } else { 1 };
        }
    }
    Ok((read, w))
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

/// The WHATWG UTF-8 decoder over one call's bytes. The result is a string the engine builds; Rust holds scratch only when
/// something must be replaced or joined, and then under a `Charge`.
fn decode<'js>(
    ctx: &Ctx<'js>,
    input: &[u8],
    state: DecState,
    fatal: bool,
    ignore_bom: bool,
    stream: bool,
) -> Result<Decoded<'js>> {
    let invalid = || Ok((None, DecState::default()));
    let mut head: Vec<u8> = Vec::new();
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
                    head.extend_from_slice(&seq[..n]);
                    n = 0;
                    break;
                }
            } else {
                if fatal {
                    return invalid();
                }
                head.extend_from_slice(&REPLACEMENT);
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
                head.extend_from_slice(&REPLACEMENT);
            }
        }
    }
    let rest = &input[pos..];
    let walked = walk(ctx, rest, stream, &mut |_| Ok(()))?;
    if fatal && walked.bad > 0 {
        return invalid();
    }
    if walked.bad == 0 && head.is_empty() {
        let (kept, left) = (&rest[..rest.len() - walked.tail_len], walked.tail);
        let tail = if walked.tail_len > 0 { (left, walked.tail_len) } else { tail };
        return finish(ctx, Cow::Borrowed(kept), tail, state, ignore_bom, stream);
    }
    // Something is replaced or joined: build the text in scratch, sized from the walk.
    let out_len = head.len() + walked.valid + REPLACEMENT.len() * walked.bad;
    let _hold = meter::hold(ctx, out_len)?;
    let mut out = Vec::with_capacity(out_len);
    out.extend_from_slice(&head);
    walk(ctx, rest, stream, &mut |piece| {
        match piece {
            Piece::Valid(v) => out.extend_from_slice(v),
            Piece::Bad => out.extend_from_slice(&REPLACEMENT),
        }
        Ok(())
    })?;
    let tail = if walked.tail_len > 0 { (walked.tail, walked.tail_len) } else { tail };
    finish(ctx, Cow::Owned(out), tail, state, ignore_bom, stream)
}

fn finish<'js>(
    ctx: &Ctx<'js>,
    text: Cow<[u8]>,
    tail: ([u8; 3], usize),
    before: DecState,
    ignore_bom: bool,
    stream: bool,
) -> Result<Decoded<'js>> {
    let mut bom_seen = before.bom_seen;
    let mut text: &[u8] = &text;
    if !text.is_empty() {
        if !bom_seen && !ignore_bom && text.starts_with(&[0xEF, 0xBB, 0xBF]) {
            text = &text[3..];
        }
        bom_seen = true;
    }
    meter::charge(ctx, text.len() / 16 + 1)?;
    let value = buffer::new_string(ctx, text)?;
    let next = if stream { DecState { pending: tail.0, pending_len: tail.1, bom_seen } } else { DecState::default() };
    Ok((Some(value), next))
}

enum Piece<'a> {
    Valid(&'a [u8]),
    Bad,
}

struct Walked {
    /// Bytes of valid text.
    valid: usize,
    /// Replacements to make (one per maximal invalid subpart).
    bad: usize,
    /// A character cut off by the end of the input, when streaming.
    tail: [u8; 3],
    tail_len: usize,
}

/// Walks `rest` in pieces, charging each, and hands the valid runs and the replacements to `sink`. A character cut by a piece's
/// end moves to the next piece; one cut by the end of the input is held when `stream`, else replaced.
fn walk<'a, 'js>(
    ctx: &Ctx<'js>,
    rest: &'a [u8],
    stream: bool,
    sink: &mut dyn FnMut(Piece<'a>) -> Result<()>,
) -> Result<Walked> {
    let mut w = Walked { valid: 0, bad: 0, tail: [0; 3], tail_len: 0 };
    let mut i = 0;
    while i < rest.len() {
        let end = (i + PIECE).min(rest.len());
        meter::charge(ctx, (end - i) / 16 + 1)?;
        let mut next = end;
        let mut chunks = rest[i..end].utf8_chunks().peekable();
        while let Some(chunk) = chunks.next() {
            let valid = chunk.valid().as_bytes();
            if !valid.is_empty() {
                w.valid += valid.len();
                sink(Piece::Valid(valid))?;
            }
            let bad = chunk.invalid();
            if bad.is_empty() {
                continue;
            }
            let last = chunks.peek().is_none();
            if last && is_prefix(bad) && end < rest.len() {
                next = end - bad.len();
            } else if last && is_prefix(bad) && stream {
                w.tail[..bad.len()].copy_from_slice(bad);
                w.tail_len = bad.len();
            } else {
                w.bad += 1;
                sink(Piece::Bad)?;
            }
        }
        i = next;
    }
    Ok(w)
}

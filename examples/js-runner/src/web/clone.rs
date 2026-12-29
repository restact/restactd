//! structuredClone (restactd#2198): the HTML structured-clone algorithm for one realm, without transfer.
//!
//! The walk is iterative, with its frames on a stack the cap is told about, so a deep graph is bounded by the script heap and
//! not by the native stack. Every copy is built by the engine, so the cap counts it; the engine's own tests (class ids, never
//! `instanceof` or a tag) decide what a value is, and a Proxy is refused before any trap could run. Properties are defined,
//! never assigned, so no setter of a prototype is reached. A getter or a Map/Set/Date/RegExp/wrapper read can run script, so
//! each is followed by `live` and nothing is cloned from a call that has stopped (ADR-0179 D9).

use super::buffer::{self, Key, Keys, Kind};
use super::meter;
use crate::heap::Charge;
use crate::live;
use rquickjs::atom::PredefinedAtom;
use rquickjs::convert::Coerced;
use rquickjs::function::{Opt, This};
use rquickjs::object::Property;
use rquickjs::{Ctx, Error, Exception, FromJs, Function, Object, Result, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;

/// The `structuredClone` function, built when a script first reads the name.
pub(crate) fn function<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    Ok(Function::new(ctx.clone(), structured_clone)?.with_name("structuredClone")?.with_length(1)?.into_value())
}

/// A `DataCloneError` with a fixed message: it names no key, function or value of the script.
fn refuse(ctx: &Ctx) -> Error {
    Exception::throw_dom(ctx, "DataCloneError", "The value could not be cloned")
}

fn structured_clone<'js>(ctx: Ctx<'js>, value: Opt<Value<'js>>, options: Opt<Value<'js>>) -> Result<Value<'js>> {
    let Some(value) = value.0 else {
        return Err(Exception::throw_type(&ctx, "structuredClone requires 1 argument"));
    };
    check_transfer(&ctx, options.0)?;
    live(&ctx)?;
    let mut cloner = Cloner::new(&ctx)?;
    let root = cloner.visit(value)?;
    cloner.finish()?;
    live(&ctx)?;
    Ok(root)
}

/// The options dictionary's `transfer` member, converted as a sequence of objects: the list may be empty and nothing else.
fn check_transfer<'js>(ctx: &Ctx<'js>, options: Option<Value<'js>>) -> Result<()> {
    let options = match options {
        None => return Ok(()),
        Some(v) if v.is_undefined() || v.is_null() => return Ok(()),
        Some(v) => match v.into_object() {
            Some(o) => o,
            None => return Err(Exception::throw_type(ctx, "options is not an object")),
        },
    };
    let transfer: Value = options.get("transfer")?;
    live(ctx)?;
    if transfer.is_undefined() {
        return Ok(());
    }
    let not_iterable = || Exception::throw_type(ctx, "transfer is not iterable");
    let Some(source) = transfer.into_object() else { return Err(not_iterable()) };
    let method: Value = source.get(PredefinedAtom::SymbolIterator)?;
    live(ctx)?;
    let Some(method) = method.into_function() else { return Err(not_iterable()) };
    let iterator: Value = method.call((This(source),))?;
    live(ctx)?;
    let Some(iterator) = iterator.into_object() else { return Err(not_iterable()) };
    let next: Value = iterator.get("next")?;
    live(ctx)?;
    let Some(next) = next.into_function() else { return Err(not_iterable()) };
    let mut any = false;
    loop {
        meter::charge(ctx, 1)?;
        let step: Value = next.call((This(iterator.clone()),))?;
        live(ctx)?;
        let Some(step) = step.into_object() else {
            return Err(Exception::throw_type(ctx, "iterator result is not an object"));
        };
        let done: Value = step.get("done")?;
        live(ctx)?;
        if Coerced::<bool>::from_js(ctx, done)?.0 {
            break;
        }
        let item: Value = step.get("value")?;
        live(ctx)?;
        if !item.is_object() {
            close(ctx, &iterator);
            live(ctx)?;
            return Err(Exception::throw_type(ctx, "transfer holds a value that is not an object"));
        }
        any = true;
    }
    if any {
        return Err(Exception::throw_dom(ctx, "DataCloneError", "transfer is not supported"));
    }
    Ok(())
}

/// Tells an iterator the loop is done with it. Its answer is not used, and an error it raises is not the caller's.
fn close<'js>(ctx: &Ctx<'js>, iterator: &Object<'js>) {
    if let Ok(ret) = iterator.get::<_, Value>("return") {
        if let Some(f) = ret.into_function() {
            let _ = f.call::<_, Value>((This(iterator.clone()),));
        }
    }
    // An exception the iterator left is cleared; a stop the budget raised is not, and `live` ends the call with it.
    let _ = buffer::clear_unless_stop(ctx);
}

/// Hashes an object's address: the keys are pointers, so the standard hasher's per-process random keys (a host draw on wasi)
/// are not needed.
#[derive(Default)]
struct PtrHasher(u64);

impl Hasher for PtrHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    fn write_usize(&mut self, n: usize) {
        let h = (n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = h ^ (h >> 29);
    }
}

/// Rust memory the walk keeps for a graph a script can grow, told to the script heap's cap in blocks (ADR-0202 D3). Each table
/// is charged twice its element, the most a vector that doubles holds once it has grown.
#[derive(Default)]
struct Ledger {
    held: Vec<Charge>,
    covered: usize,
    used: usize,
}

/// Bytes the cap is told of at a time.
const BLOCK: usize = 16 * 1024;
/// What one cloned object costs the walk's own tables: the two tracked references and the index entry.
const OBJECT_BYTES: usize =
    2 * (std::mem::size_of::<(Value<'static>, Value<'static>)>() + 2 * std::mem::size_of::<usize>() + 1);
/// What one open frame costs.
const FRAME_BYTES: usize = 2 * std::mem::size_of::<Frame<'static>>();

/// What a Map's or Set's `forEach` reported, in a list held by its capacity. A hostile `forEach` can report one entry a million
/// times, which allocates nothing in the engine, so the list's own growth is what the cap must end: the new block is held before it
/// is allocated, beside the old one the entries move out of (ADR-0202 D3).
struct Collected<'js> {
    items: Vec<Value<'js>>,
    _hold: Option<Charge>,
}

impl<'js> Collected<'js> {
    fn push(&mut self, ctx: &Ctx, v: Value<'js>) -> Result<()> {
        if self.items.len() == self.items.capacity() {
            let grown = (self.items.capacity() * 2).max(8);
            let beside = meter::hold(ctx, grown * std::mem::size_of::<Value<'static>>())?;
            self.items.try_reserve_exact(grown - self.items.len()).map_err(|_| Error::Allocation)?;
            self._hold = Some(beside);
        }
        self.items.push(v);
        Ok(())
    }
}

impl Ledger {
    fn add(&mut self, ctx: &Ctx, bytes: usize) -> Result<()> {
        self.used += bytes;
        while self.used > self.covered {
            self.held.push(meter::hold(ctx, BLOCK)?);
            self.covered += BLOCK;
        }
        Ok(())
    }
}

/// One container whose members are still to be copied.
enum Frame<'js> {
    /// A plain object or an array: own enumerable string keys in the engine's order. `len` is an array's length.
    Props { src: Value<'js>, dst: Value<'js>, keys: Keys<'js>, len: Option<i64> },
    /// An error's `cause`.
    Cause { dst: Value<'js>, value: Value<'js> },
    /// A Map's or a Set's snapshot of entries.
    Entries(Box<Entries<'js>>),
}

struct Entries<'js> {
    dst: Value<'js>,
    add: Function<'js>,
    /// A Map's keys and values alternate; a Set holds its values.
    items: Vec<Value<'js>>,
    pair: bool,
    i: usize,
    stage: u8,
    key: Option<Value<'js>>,
    val: Option<Value<'js>>,
    _hold: Option<Charge>,
}

struct Cloner<'a, 'js> {
    ctx: &'a Ctx<'js>,
    plain: buffer::Plain,
    /// Every object met so far with its copy. The source stays referenced so its address names it for the whole walk, whatever a
    /// getter drops.
    objs: Vec<(Value<'js>, Value<'js>)>,
    index: HashMap<usize, usize, BuildHasherDefault<PtrHasher>>,
    frames: Vec<Frame<'js>>,
    /// The frame the last `visit` opened, until the loop stacks it above the one that asked.
    child: Option<Frame<'js>>,
    ledger: Ledger,
}

impl<'a, 'js> Cloner<'a, 'js> {
    fn new(ctx: &'a Ctx<'js>) -> Result<Self> {
        Ok(Cloner {
            ctx,
            plain: buffer::plain_classes(ctx)?,
            objs: Vec::new(),
            index: HashMap::default(),
            frames: Vec::new(),
            child: None,
            ledger: Ledger::default(),
        })
    }

    /// Copies the members of every container the walk opened, depth first, until none is left.
    fn finish(&mut self) -> Result<()> {
        self.open_child();
        while let Some(mut frame) = self.frames.pop() {
            let more = self.step(&mut frame)?;
            if more {
                self.frames.push(frame);
            }
            self.open_child();
        }
        Ok(())
    }

    fn open_child(&mut self) {
        if let Some(c) = self.child.take() {
            self.frames.push(c);
        }
    }

    fn set_child(&mut self, frame: Frame<'js>) -> Result<()> {
        self.ledger.add(self.ctx, FRAME_BYTES)?;
        // A step opens at most one container; a second would be stacked in the wrong order.
        if self.child.replace(frame).is_some() {
            return Err(Exception::throw_message(self.ctx, "structuredClone: internal error"));
        }
        Ok(())
    }

    /// The copy of `v`: a primitive as it is, an object already met as its earlier copy, otherwise a new object. A new
    /// container comes back empty and its members are copied by `finish`.
    fn visit(&mut self, v: Value<'js>) -> Result<Value<'js>> {
        let ctx = self.ctx;
        if v.is_symbol() {
            return Err(refuse(ctx));
        }
        if !v.is_object() {
            return Ok(v);
        }
        // A Proxy is refused before anything is asked of it: every question would run a trap.
        if v.is_proxy() {
            return Err(refuse(ctx));
        }
        let id = buffer::identity(&v);
        if let Some(&i) = self.index.get(&id) {
            return Ok(self.objs[i].1.clone());
        }
        meter::charge(ctx, 1)?;
        self.ledger.add(ctx, OBJECT_BYTES)?;
        let copy = self.build(&v)?;
        live(ctx)?;
        self.index.insert(id, self.objs.len());
        self.objs.push((v, copy.clone()));
        Ok(copy)
    }

    fn build(&mut self, v: &Value<'js>) -> Result<Value<'js>> {
        let ctx = self.ctx;
        if v.is_function() {
            return Err(refuse(ctx));
        }
        match buffer::classify(ctx, v)? {
            Kind::ArrayBuffer => return self.array_buffer(v),
            Kind::Typed(kind) => return self.typed_array(v, kind),
            Kind::DataView => return self.data_view(v),
            Kind::SharedArrayBuffer => return Err(refuse(ctx)),
            Kind::Other => {}
        }
        let class = buffer::class_id(v);
        let p = self.plain;
        if class == p.object {
            return self.container(v, buffer::new_object(ctx)?, None);
        }
        if class == p.array {
            let len: f64 = v.as_object().ok_or(Error::Exception)?.get("length")?;
            return self.container(v, buffer::new_array(ctx)?, Some(len as i64));
        }
        if class == p.boolean || class == p.number || class == p.string || class == p.bigint {
            return self.wrapper(v, class);
        }
        if v.is_error() {
            return self.error(v);
        }
        if buffer::is_date(v) {
            return self.date(v);
        }
        if buffer::is_regexp(v) {
            return self.regexp(v);
        }
        if buffer::is_map(v) {
            return self.entries(v, true);
        }
        if buffer::is_set(v) {
            return self.entries(v, false);
        }
        Err(refuse(ctx))
    }

    fn container(&mut self, src: &Value<'js>, dst: Value<'js>, len: Option<i64>) -> Result<Value<'js>> {
        let keys = Keys::of(self.ctx, src)?;
        meter::charge(self.ctx, keys.len() / 8 + 1)?;
        self.set_child(Frame::Props { src: src.clone(), dst: dst.clone(), keys, len })?;
        Ok(dst)
    }

    /// The result of a call to an intrinsic, which can run script: an error goes on unchanged, and a stop is checked before the
    /// value is used.
    fn intrinsic(&self, read: Result<Value<'js>>) -> Result<Value<'js>> {
        let v = read?;
        live(self.ctx)?;
        Ok(v)
    }

    fn method(&self, v: &Value<'js>, name: &std::ffi::CStr) -> Result<Function<'js>> {
        let f = self.intrinsic(buffer::proto_property(self.ctx, v, name))?;
        f.into_function().ok_or_else(|| refuse(self.ctx))
    }

    fn call(&self, f: &Function<'js>, this: &Value<'js>) -> Result<Value<'js>> {
        let r = f.call::<_, Value>((This(this.clone()),));
        self.intrinsic(r)
    }

    fn wrapper(&mut self, v: &Value<'js>, class: u32) -> Result<Value<'js>> {
        let ctx = self.ctx;
        let value_of = self.method(v, c"valueOf")?;
        let prim = self.call(&value_of, v)?;
        let p = self.plain;
        let fits = (class == p.boolean && prim.is_bool())
            || (class == p.number && prim.is_number())
            || (class == p.string && prim.is_string())
            || (class == p.bigint && prim.is_big_int());
        if !fits {
            return Err(refuse(ctx));
        }
        buffer::to_object(ctx, &prim)
    }

    fn date(&mut self, v: &Value<'js>) -> Result<Value<'js>> {
        let get_time = self.method(v, c"getTime")?;
        let t = self.call(&get_time, v)?;
        let Some(ms) = t.as_number() else { return Err(refuse(self.ctx)) };
        buffer::new_date(self.ctx, ms)
    }

    fn regexp(&mut self, v: &Value<'js>) -> Result<Value<'js>> {
        let ctx = self.ctx;
        let source = self.intrinsic(buffer::proto_property(ctx, v, c"source"))?;
        let flags = self.intrinsic(buffer::proto_property(ctx, v, c"flags"))?;
        if !source.is_string() || !flags.is_string() {
            return Err(refuse(ctx));
        }
        let made = self.construct(v, (source, flags))?;
        if !buffer::is_regexp(&made) {
            return Err(refuse(ctx));
        }
        Ok(made)
    }

    /// `new C(..args)` where `C` is the constructor of `v`'s class prototype; the result must be of `v`'s class.
    fn construct<A: rquickjs::function::IntoArgs<'js>>(&self, v: &Value<'js>, args: A) -> Result<Value<'js>> {
        let ctor = self.intrinsic(buffer::proto_property(self.ctx, v, c"constructor"))?;
        let ctor = ctor.into_constructor().ok_or_else(|| refuse(self.ctx))?;
        let made = ctor.construct::<_, Value>(args);
        let made = self.intrinsic(made)?;
        if buffer::class_id(&made) != buffer::class_id(v) {
            return Err(refuse(self.ctx));
        }
        Ok(made)
    }

    fn array_buffer(&mut self, v: &Value<'js>) -> Result<Value<'js>> {
        let ctx = self.ctx;
        let resizable = self.intrinsic(buffer::proto_property(ctx, v, c"resizable"))?;
        let max = match resizable.as_bool() {
            Some(false) => 0,
            Some(true) => {
                let m = self.intrinsic(buffer::proto_property(ctx, v, c"maxByteLength"))?;
                match m.as_number() {
                    Some(n) if n >= 0.0 && n <= f64::from(u32::MAX) => n as usize,
                    _ => return Err(refuse(ctx)),
                }
            }
            None => return Err(refuse(ctx)),
        };
        // The bytes are read after every call that can run script, and copied before the next one.
        let copy = buffer::with_bytes(ctx, v, Kind::ArrayBuffer, |bytes| buffer::new_buffer_of(ctx, &[bytes], max))?;
        copy.ok_or_else(|| refuse(ctx))
    }

    /// Whether a view over the resizable `buffer` follows its length: one that ends where the buffer does. The engine does not
    /// say, so a fixed-length view that ends exactly at the end of a resizable buffer reads as following it.
    fn follows_buffer(&self, buffer: &Value<'js>, offset: usize, bytes: usize, per: usize) -> Result<bool> {
        let ctx = self.ctx;
        let resizable = self.intrinsic(buffer::proto_property(ctx, buffer, c"resizable"))?;
        if resizable.as_bool() != Some(true) {
            return Ok(false);
        }
        let Some(len) = buffer::buffer_len(ctx, buffer)? else { return Err(refuse(ctx)) };
        Ok(len.saturating_sub(offset.saturating_add(bytes)) < per)
    }

    fn typed_array(&mut self, v: &Value<'js>, kind: i32) -> Result<Value<'js>> {
        let ctx = self.ctx;
        let Some(view) = buffer::typed_view(ctx, v)? else { return Err(refuse(ctx)) };
        if matches!(buffer::classify(ctx, &view.buffer)?, Kind::SharedArrayBuffer) {
            return Err(refuse(ctx));
        }
        let copy = self.visit(view.buffer.clone())?;
        let follows = self.follows_buffer(&view.buffer, view.offset, view.bytes, view.per)?;
        let count = if follows { None } else { Some(view.bytes / view.per) };
        buffer::new_typed_view(ctx, kind, &copy, view.offset, count)
    }

    fn data_view(&mut self, v: &Value<'js>) -> Result<Value<'js>> {
        let ctx = self.ctx;
        let buf = self.intrinsic(buffer::proto_property(ctx, v, c"buffer"))?;
        // The offset and length getters throw for a detached buffer; the standard calls that a clone error.
        if !matches!(buffer::classify(ctx, &buf)?, Kind::ArrayBuffer) || buffer::buffer_len(ctx, &buf)?.is_none() {
            return Err(refuse(ctx));
        }
        let off = self.intrinsic(buffer::proto_property(ctx, v, c"byteOffset"))?;
        let len = self.intrinsic(buffer::proto_property(ctx, v, c"byteLength"))?;
        let (Some(off), Some(len)) = (off.as_number(), len.as_number()) else { return Err(refuse(ctx)) };
        if off < 0.0 || len < 0.0 {
            return Err(refuse(ctx));
        }
        let (off, len) = (off as usize, len as usize);
        let copy = self.visit(buf.clone())?;
        let made = if self.follows_buffer(&buf, off, len, 1)? {
            self.construct(v, (copy, off as f64))?
        } else {
            self.construct(v, (copy, off as f64, len as f64))?
        };
        if !matches!(buffer::classify(ctx, &made)?, Kind::DataView) {
            return Err(refuse(ctx));
        }
        Ok(made)
    }

    fn error(&mut self, v: &Value<'js>) -> Result<Value<'js>> {
        let ctx = self.ctx;
        let obj = v.as_object().ok_or(Error::Exception)?;
        let name: Value = obj.get("name")?;
        live(ctx)?;
        let name = name.as_string().and_then(|s| s.to_string().ok()).unwrap_or_default();
        let name = ["EvalError", "RangeError", "ReferenceError", "SyntaxError", "TypeError", "URIError"]
            .into_iter()
            .find(|n| *n == name)
            .unwrap_or("Error");
        let message = match buffer::own_data(ctx, v, c"message")? {
            Some(m) => Some(buffer::to_string_value(ctx, &m)?),
            None => None,
        };
        live(ctx)?;
        let cause = buffer::own_data(ctx, v, c"cause")?;
        // Neither lookup runs script, so no stop can be pending after it.
        let proto = match buffer::error_proto(ctx, name)? {
            Some(p) => p,
            None => buffer::class_proto(ctx, buffer::class_id(v))?,
        };
        let dst = buffer::new_object_of_class(ctx, &proto, buffer::class_id(v))?;
        let dst_obj = dst.as_object().ok_or(Error::Exception)?;
        if let Some(m) = message {
            dst_obj.prop("message", Property::from(m).writable().configurable())?;
        }
        if let Some(cause) = cause {
            self.set_child(Frame::Cause { dst: dst.clone(), value: cause })?;
        }
        Ok(dst)
    }

    /// A Map or a Set: the entries are taken out first, in order, by the engine's own `forEach`, then copied one at a time.
    fn entries(&mut self, v: &Value<'js>, pair: bool) -> Result<Value<'js>> {
        let ctx = self.ctx;
        let for_each = self.method(v, c"forEach")?;
        let add = self.method(v, if pair { c"set" } else { c"add" })?;
        let dst = self.construct(v, ())?;
        // The collector is a native closure, so the engine's collector cannot see what it holds: a value it kept that reaches the
        // collector again would be a cycle nothing frees. The sink is emptied when the call ends, whatever the outcome, and
        // a collector the script kept finds it closed.
        let seen = Rc::new(RefCell::new(Some(Collected { items: Vec::new(), _hold: None })));
        let sink = seen.clone();
        let collect =
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, value: Value<'js>, key: Value<'js>| -> Result<()> {
                let mut s = sink.borrow_mut();
                let Some(items) = s.as_mut() else { return Ok(()) };
                meter::charge(&ctx, 2)?;
                if pair {
                    items.push(&ctx, key)?;
                }
                items.push(&ctx, value)
            })?;
        let r = for_each.call::<_, Value>((This(v.clone()), collect));
        let closed = seen.borrow_mut().take();
        self.intrinsic(r)?;
        let Collected { items, _hold } = closed.ok_or_else(|| refuse(ctx))?;
        self.set_child(Frame::Entries(Box::new(Entries {
            dst: dst.clone(),
            add,
            items,
            pair,
            i: 0,
            stage: 0,
            key: None,
            val: None,
            _hold,
        })))?;
        Ok(dst)
    }

    /// One step of the frame `f`: copies the next member. `false` when the container is whole.
    fn step(&mut self, f: &mut Frame<'js>) -> Result<bool> {
        let ctx = self.ctx;
        match f {
            Frame::Props { src, dst, keys, len } => {
                let Some(key) = keys.next() else {
                    if let Some(n) = *len {
                        buffer::set_length(ctx, dst, n)?;
                    }
                    return Ok(false);
                };
                meter::charge(ctx, 2)?;
                self.member(src, dst, &key)?;
                Ok(true)
            }
            Frame::Cause { dst, value } => {
                meter::charge(ctx, 2)?;
                let copy = self.visit(value.clone())?;
                dst.as_object()
                    .ok_or(Error::Exception)?
                    .prop("cause", Property::from(copy).writable().configurable())?;
                Ok(false)
            }
            Frame::Entries(e) => self.entry(e),
        }
    }

    /// Copies `src[key]` to `dst` when `src` still has it (a getter run earlier may have deleted it).
    fn member(&mut self, src: &Value<'js>, dst: &Value<'js>, key: &Key<'js>) -> Result<()> {
        let got = buffer::get_own(self.ctx, src, key)?;
        live(self.ctx)?;
        if let Some(value) = got {
            let copy = self.visit(value)?;
            buffer::define(self.ctx, dst, key, &copy)?;
        }
        Ok(())
    }

    fn entry(&mut self, e: &mut Entries<'js>) -> Result<bool> {
        let ctx = self.ctx;
        let width = if e.pair { 2 } else { 1 };
        if e.i * width >= e.items.len() {
            return Ok(false);
        }
        meter::charge(ctx, 3)?;
        match e.stage {
            0 => {
                let k = e.items[e.i * width].clone();
                e.key = Some(self.visit(k)?);
                e.stage = if e.pair { 1 } else { 2 };
            }
            1 => {
                let v = e.items[e.i * width + 1].clone();
                e.val = Some(self.visit(v)?);
                e.stage = 2;
            }
            _ => {
                let key = e.key.take().ok_or(Error::Exception)?;
                let r = match e.val.take() {
                    Some(val) => e.add.call::<_, Value>((This(e.dst.clone()), key, val)),
                    None => e.add.call::<_, Value>((This(e.dst.clone()), key)),
                };
                self.intrinsic(r)?;
                e.i += 1;
                e.stage = 0;
            }
        }
        Ok(true)
    }
}

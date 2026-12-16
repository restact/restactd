//! The engine calls behind the web globals that need unsafe code, kept in this one file. A view's bytes are read through the
//! engine's own typed-array and buffer calls, never through a property a script can replace, and a pointer into them lives
//! only inside a closure that runs no script.

use rquickjs::atom::PredefinedAtom;
use rquickjs::{qjs, Ctx, Error, Object, Result, Value};
use std::cell::Cell;
use std::ffi::{c_int, CStr};
use std::mem::MaybeUninit;

/// What a script handed over, decided by the engine's class tests alone (never `instanceof`, a tag or the prototype).
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    ArrayBuffer,
    SharedArrayBuffer,
    /// A typed array, by `JSTypedArrayEnum` (0 Uint8Clamped, 1 Int8, 2 Uint8, 3 Int16, 4 Uint16, 5 Int32, 6 Uint32, 7 BigInt64, 8 BigUint64, 9 to 11 floats).
    Typed(i32),
    DataView,
    Other,
}

pub(crate) const UINT8: i32 = 2;
/// The first floating-point type of `JSTypedArrayEnum`: every type from here on is a float.
pub(crate) const FIRST_FLOAT: i32 = 9;

thread_local! {
    /// The class id of SharedArrayBuffer, read once from a throwaway instance (0 is the engine's invalid id). The id is a
    /// build constant, so it outlives any one runtime.
    static SHARED_CLASS: Cell<u32> = const { Cell::new(0) };
}

fn shared_class(ctx: &Ctx) -> Result<u32> {
    let known = SHARED_CLASS.with(Cell::get);
    if known != 0 {
        return Ok(known);
    }
    // SAFETY: `ctx` is live; a null buffer with a zero length makes an empty shared buffer the engine owns, freed below.
    let id = unsafe {
        let b =
            qjs::JS_NewArrayBuffer(ctx.as_raw().as_ptr(), std::ptr::null_mut(), 0, 0, None, std::ptr::null_mut(), true);
        if qjs::JS_IsException(b) {
            return Err(Error::Exception);
        }
        let id = qjs::JS_GetClassID(b);
        qjs::JS_FreeValue(ctx.as_raw().as_ptr(), b);
        id
    };
    SHARED_CLASS.with(|c| c.set(id));
    Ok(id)
}

pub(crate) fn classify(ctx: &Ctx, v: &Value) -> Result<Kind> {
    if !v.is_object() {
        return Ok(Kind::Other);
    }
    let raw = v.as_raw();
    // SAFETY: `raw` is a live object value; these tests read its class id and run no script.
    unsafe {
        if qjs::JS_IsArrayBuffer(raw) {
            return Ok(Kind::ArrayBuffer);
        }
        let t = qjs::JS_GetTypedArrayType(raw);
        if t >= 0 {
            return Ok(Kind::Typed(t));
        }
        if qjs::JS_IsDataView(raw) {
            return Ok(Kind::DataView);
        }
        if qjs::JS_GetClassID(raw) == shared_class(ctx)? {
            return Ok(Kind::SharedArrayBuffer);
        }
    }
    Ok(Kind::Other)
}

/// An error the engine raised while a view was read (a detached or out-of-bounds buffer): cleared and answered as an empty view,
/// unless it is an uncatchable stop, which goes on.
fn recover<'js, R>(ctx: &Ctx<'js>) -> Result<Option<R>> {
    let e = ctx.catch();
    // SAFETY: `e` is a live value of `ctx`.
    if unsafe { qjs::JS_IsUncatchableError(e.as_raw()) } {
        return Err(ctx.throw(e));
    }
    Ok(None)
}

/// Runs `f` on the bytes `v` views. `None` for a detached or out-of-bounds buffer or view, which reads as empty. `f` must run no
/// script: a script can detach or shrink the buffer under it.
pub(crate) fn with_bytes<'js, R>(
    ctx: &Ctx<'js>,
    v: &Value<'js>,
    kind: Kind,
    f: impl FnOnce(&mut [u8]) -> Result<R>,
) -> Result<Option<R>> {
    let c = ctx.as_raw().as_ptr();
    let mut size: qjs::size_t = 0;
    let (base, off, len): (*mut u8, usize, usize) = match kind {
        Kind::ArrayBuffer | Kind::SharedArrayBuffer => {
            // SAFETY: `v` is a live buffer object; the pointer is used only inside `f`.
            let p = unsafe { qjs::JS_GetArrayBuffer(c, &mut size, v.as_raw()) };
            if p.is_null() {
                return recover(ctx);
            }
            (p, 0, size as usize)
        }
        Kind::Typed(_) => {
            let (mut off, mut len, mut per): (qjs::size_t, qjs::size_t, qjs::size_t) = (0, 0, 0);
            // SAFETY: `v` is a live typed array; the call returns an owned reference to its buffer.
            let buf = unsafe { qjs::JS_GetTypedArrayBuffer(c, v.as_raw(), &mut off, &mut len, &mut per) };
            if unsafe { qjs::JS_IsException(buf) } {
                return recover(ctx);
            }
            // SAFETY: `buf` is the owned value just returned.
            let buf = unsafe { Value::from_raw(ctx.clone(), buf) };
            // SAFETY: `buf` is a live buffer object.
            let p = unsafe { qjs::JS_GetArrayBuffer(c, &mut size, buf.as_raw()) };
            if p.is_null() {
                return recover(ctx);
            }
            (p, off as usize, len as usize)
        }
        Kind::DataView => {
            // A DataView has no engine call for its bytes, so its three accessors are read. A script that replaced them changes only
            // what its own view reports: the bounds below are checked against the buffer the engine hands back.
            let Some(obj) = v.as_object() else {
                return Err(rquickjs::Exception::throw_type(ctx, "not a buffer source"));
            };
            let read = || -> Result<(Value<'js>, f64, f64)> {
                Ok((obj.get("buffer")?, obj.get("byteOffset")?, obj.get("byteLength")?))
            };
            let (buf, off, len) = match read() {
                Ok(t) => t,
                Err(Error::Exception) => return recover(ctx),
                Err(e) => return Err(e),
            };
            if !(off >= 0.0 && len >= 0.0 && off.is_finite() && len.is_finite()) {
                return Ok(None);
            }
            // SAFETY: `buf` is live; it is not required to be an ArrayBuffer, and the engine refuses one that is not.
            let p = unsafe { qjs::JS_GetArrayBuffer(c, &mut size, buf.as_raw()) };
            if p.is_null() {
                return recover(ctx);
            }
            (p, off as usize, len as usize)
        }
        Kind::Other => return Err(rquickjs::Exception::throw_type(ctx, "not a buffer source")),
    };
    if off.checked_add(len).is_none_or(|end| end > size as usize) {
        return Ok(None);
    }
    // SAFETY: `base` points at `size` live bytes of the buffer and `off + len` is within them; the slice ends with `f`, and `f`
    // runs no script.
    let bytes = unsafe { std::slice::from_raw_parts_mut(base.add(off), len) };
    f(bytes).map(Some)
}

/// `ToString` as the engine does it: a Symbol throws a TypeError and an object's own conversion runs.
pub(crate) fn to_string_value<'js>(ctx: &Ctx<'js>, v: &Value<'js>) -> Result<Value<'js>> {
    // SAFETY: `v` is a live value; the result is owned, or the exception is pending.
    unsafe {
        let s = qjs::JS_ToString(ctx.as_raw().as_ptr(), v.as_raw());
        if qjs::JS_IsException(s) {
            return Err(Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), s))
    }
}

/// The length in UTF-16 units of a string value, read by the engine without a property lookup a script could redirect.
pub(crate) fn string_len<'js>(ctx: &Ctx<'js>, s: &Value<'js>) -> Result<usize> {
    // SAFETY: `s` is a live string value; `length` of a primitive string is answered by the engine.
    let n = unsafe {
        let n = qjs::JS_GetProperty(ctx.as_raw().as_ptr(), s.as_raw(), PredefinedAtom::Length as qjs::JSAtom);
        Value::from_raw(ctx.clone(), n)
    };
    n.as_int().map(|n| n.max(0) as usize).ok_or(Error::Exception)
}

/// Whether `key` (a string value) names an own enumerable property of `obj`, asked of the engine so a Proxy's
/// `getOwnPropertyDescriptor` trap runs, in order with the reads that follow it.
pub(crate) fn is_own_enumerable<'js>(ctx: &Ctx<'js>, obj: &Object<'js>, key: &Value<'js>) -> Result<bool> {
    let c = ctx.as_raw().as_ptr();
    // SAFETY: `obj` and `key` are live values; the atom and every value the descriptor holds are released before return.
    unsafe {
        let atom = qjs::JS_ValueToAtom(c, key.as_raw());
        if atom == 0 {
            return Err(Error::Exception);
        }
        let mut desc = std::mem::MaybeUninit::<qjs::JSPropertyDescriptor>::zeroed();
        let rc = qjs::JS_GetOwnProperty(c, desc.as_mut_ptr(), obj.as_raw(), atom);
        qjs::JS_FreeAtom(c, atom);
        if rc < 0 {
            return Err(Error::Exception);
        }
        if rc == 0 {
            return Ok(false);
        }
        let d = desc.assume_init();
        let enumerable = d.flags & qjs::JS_PROP_ENUMERABLE as i32 != 0;
        qjs::JS_FreeValue(c, d.value);
        qjs::JS_FreeValue(c, d.getter);
        qjs::JS_FreeValue(c, d.setter);
        Ok(enumerable)
    }
}

/// The string as the engine's WTF-8: a lone surrogate keeps its three-byte form (`ED A0..BF xx`). `f` runs no script.
pub(crate) fn with_wtf8<'js, R>(ctx: &Ctx<'js>, s: &Value<'js>, f: impl FnOnce(&[u8]) -> Result<R>) -> Result<R> {
    let c = ctx.as_raw().as_ptr();
    let mut n: qjs::size_t = 0;
    // SAFETY: `s` is a live string value; the pointer is valid until `JS_FreeCString` below.
    let p = unsafe { qjs::JS_ToCStringLen2(c, &mut n, s.as_raw(), false) };
    if p.is_null() {
        return Err(Error::Exception);
    }
    // SAFETY: `p` points at `n` bytes the engine holds for us.
    let r = f(unsafe { std::slice::from_raw_parts(p.cast::<u8>(), n as usize) });
    // SAFETY: `p` came from `JS_ToCStringLen2` and is freed once.
    unsafe { qjs::JS_FreeCString(c, p) };
    r
}

/// A string built by the engine from UTF-8 bytes; the result is in the script heap, so the cap counts it.
pub(crate) fn new_string<'js>(ctx: &Ctx<'js>, utf8: &[u8]) -> Result<Value<'js>> {
    // SAFETY: the engine copies `utf8`; a failure leaves its exception pending.
    unsafe {
        let s = qjs::JS_NewStringLen(ctx.as_raw().as_ptr(), utf8.as_ptr().cast(), utf8.len() as qjs::size_t);
        if qjs::JS_IsException(s) {
            return Err(Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), s))
    }
}

/// Bytes copied between charges: a plain copy costs about two fuel a byte.
const COPY_CHUNK: usize = 1024 * 1024;

/// The data function of an ArrayBuffer whose memory came from the engine's allocator: size 0 frees it, any other size resizes it.
extern "C" fn buffer_data(
    rt: *mut qjs::JSRuntime,
    _opaque: *mut std::ffi::c_void,
    ptr: *mut std::ffi::c_void,
    size: qjs::size_t,
) -> *mut std::ffi::c_void {
    // SAFETY: `ptr` is a block of the engine's allocator, which the buffer owns.
    unsafe {
        if size == 0 {
            qjs::js_free_rt(rt, ptr);
            std::ptr::null_mut()
        } else {
            qjs::js_realloc_rt(rt, ptr, size)
        }
    }
}

/// A Uint8Array whose buffer the engine allocates, so the script heap counts it, and fills from `bytes` a chunk at a time with a
/// charge between chunks. Never an adopted Rust `Vec`, which the cap would not see.
pub(crate) fn new_uint8_array<'js>(ctx: &Ctx<'js>, bytes: &[u8]) -> Result<Value<'js>> {
    new_uint8_array_of(ctx, &[bytes])
}

/// [`new_uint8_array`] over the concatenation of `parts`, which are copied in one at a time.
pub(crate) fn new_uint8_array_of<'js, P: AsRef<[u8]>>(ctx: &Ctx<'js>, parts: &[P]) -> Result<Value<'js>> {
    let c = ctx.as_raw().as_ptr();
    let buf = new_buffer_of(ctx, parts, 0)?;
    let mut args = [buf.as_raw()];
    // SAFETY: `buf` is a live buffer; the call does not take the reference in `args`.
    let a = unsafe { qjs::JS_NewTypedArray(c, 1, args.as_mut_ptr(), qjs::JSTypedArrayEnum_JS_TYPED_ARRAY_UINT8) };
    adopt(ctx, a)
}

/// An ArrayBuffer whose memory the engine allocates (so the script heap counts it), filled from the concatenation of `parts` a
/// chunk at a time with a charge between chunks. A nonzero `max_len` makes it resizable up to that length.
pub(crate) fn new_buffer_of<'js, P: AsRef<[u8]>>(ctx: &Ctx<'js>, parts: &[P], max_len: usize) -> Result<Value<'js>> {
    let c = ctx.as_raw().as_ptr();
    let total: usize = parts.iter().map(|p| p.as_ref().len()).sum();
    // SAFETY: the engine's allocator hands back `total` writable bytes or null with its refusal recorded; the block is freed
    // here until the buffer owns it.
    unsafe {
        let p = qjs::js_malloc(c, total.max(1) as qjs::size_t).cast::<u8>();
        if p.is_null() {
            return Err(Error::Exception);
        }
        let mut done = 0;
        for chunk in parts.iter().flat_map(|part| part.as_ref().chunks(COPY_CHUNK)) {
            if let Err(e) = super::meter::charge(ctx, chunk.len() / 16 + 1) {
                qjs::js_free(c, p.cast());
                return Err(e);
            }
            std::ptr::copy_nonoverlapping(chunk.as_ptr(), p.add(done), chunk.len());
            done += chunk.len();
        }
        let buf = qjs::JS_NewArrayBuffer(
            c,
            p,
            total as qjs::size_t,
            max_len as qjs::size_t,
            Some(buffer_data),
            std::ptr::null_mut(),
            false,
        );
        if qjs::JS_IsException(buf) {
            qjs::js_free(c, p.cast());
            return Err(Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), buf))
    }
}

// What structuredClone needs of the engine: class tests, own-property reads and definitions that run no lookup a script can
// redirect, and constructors. The ones that go through a prototype's own property (`proto_property`) read the realm's
// intrinsic as it is when the clone runs, which the engine has no C call to avoid.

/// The raw value the engine returned, as an owned [`Value`], or its pending exception.
pub(crate) fn adopt<'js>(ctx: &Ctx<'js>, raw: qjs::JSValue) -> Result<Value<'js>> {
    // SAFETY: `raw` is an owned reference the engine just returned, or the exception marker.
    unsafe {
        if qjs::JS_IsException(raw) {
            return Err(Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), raw))
    }
}

/// An error the engine raised while a script's value was read, cleared unless it is an uncatchable stop, which goes on.
pub(crate) fn clear_unless_stop(ctx: &Ctx) -> Result<()> {
    recover::<()>(ctx).map(drop)
}

/// The engine's class id of an object (0 for anything else).
pub(crate) fn class_id(v: &Value) -> u32 {
    // SAFETY: the engine answers for any value; a non-object has no class.
    unsafe { qjs::JS_GetClassID(v.as_raw()) }
}

/// The address of an object, which names it for as long as a reference to it is held.
pub(crate) fn identity(v: &Value) -> usize {
    // SAFETY: `v` is an object value, whose payload is its address.
    unsafe { qjs::JS_VALUE_GET_PTR(v.as_raw()) as usize }
}

pub(crate) fn is_date(v: &Value) -> bool {
    // SAFETY: a class test on a live value.
    unsafe { qjs::JS_IsDate(v.as_raw()) }
}

pub(crate) fn is_regexp(v: &Value) -> bool {
    // SAFETY: a class test on a live value.
    unsafe { qjs::JS_IsRegExp(v.as_raw()) }
}

pub(crate) fn is_map(v: &Value) -> bool {
    // SAFETY: a class test on a live value.
    unsafe { qjs::JS_IsMap(v.as_raw()) }
}

pub(crate) fn is_set(v: &Value) -> bool {
    // SAFETY: a class test on a live value.
    unsafe { qjs::JS_IsSet(v.as_raw()) }
}

/// The class ids of the objects structuredClone copies by building a new one: a plain object, an array and the four wrappers.
/// The ids are build constants, read once from throwaway instances.
#[derive(Clone, Copy)]
pub(crate) struct Plain {
    pub object: u32,
    pub array: u32,
    pub boolean: u32,
    pub number: u32,
    pub string: u32,
    pub bigint: u32,
}

thread_local! {
    static PLAIN: Cell<Option<Plain>> = const { Cell::new(None) };
}

pub(crate) fn plain_classes<'js>(ctx: &Ctx<'js>) -> Result<Plain> {
    if let Some(p) = PLAIN.with(Cell::get) {
        return Ok(p);
    }
    let wrapped = |v: Value<'js>| -> Result<u32> { Ok(class_id(&to_object(ctx, &v)?)) };
    let p = Plain {
        object: class_id(&new_object(ctx)?),
        array: class_id(&new_array(ctx)?),
        boolean: wrapped(Value::new_bool(ctx.clone(), false))?,
        number: wrapped(Value::new_int(ctx.clone(), 0))?,
        string: wrapped(new_string(ctx, b"")?)?,
        bigint: wrapped(Value::new_big_int(ctx.clone(), 0)?)?,
    };
    PLAIN.with(|c| c.set(Some(p)));
    Ok(p)
}

pub(crate) fn new_object<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    // SAFETY: the engine returns a new object or its refusal.
    adopt(ctx, unsafe { qjs::JS_NewObject(ctx.as_raw().as_ptr()) })
}

pub(crate) fn new_array<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    // SAFETY: the engine returns a new array or its refusal.
    adopt(ctx, unsafe { qjs::JS_NewArray(ctx.as_raw().as_ptr()) })
}

/// A new array's own `length`, set without a lookup on its prototype.
pub(crate) fn set_length(ctx: &Ctx, array: &Value, len: i64) -> Result<()> {
    // SAFETY: `array` is a live array object created by `new_array`.
    if unsafe { qjs::JS_SetLength(ctx.as_raw().as_ptr(), array.as_raw(), len) } < 0 {
        return Err(Error::Exception);
    }
    Ok(())
}

/// The wrapper object of a primitive (`Object(v)`).
pub(crate) fn to_object<'js>(ctx: &Ctx<'js>, prim: &Value<'js>) -> Result<Value<'js>> {
    // SAFETY: `prim` is a live primitive; the result is owned or the exception is pending.
    adopt(ctx, unsafe { qjs::JS_ToObject(ctx.as_raw().as_ptr(), prim.as_raw()) })
}

pub(crate) fn new_date<'js>(ctx: &Ctx<'js>, ms: f64) -> Result<Value<'js>> {
    // SAFETY: the engine returns a new Date or its refusal.
    adopt(ctx, unsafe { qjs::JS_NewDate(ctx.as_raw().as_ptr(), ms) })
}

/// A new object of the engine class `class` (an error class: it keeps no payload) with prototype `proto`.
pub(crate) fn new_object_of_class<'js>(ctx: &Ctx<'js>, proto: &Value<'js>, class: u32) -> Result<Value<'js>> {
    // SAFETY: `proto` is a live object; the result is owned or the exception is pending.
    adopt(ctx, unsafe { qjs::JS_NewObjectProtoClass(ctx.as_raw().as_ptr(), proto.as_raw(), class) })
}

/// The prototype object the engine keeps for a class.
pub(crate) fn class_proto<'js>(ctx: &Ctx<'js>, class: u32) -> Result<Value<'js>> {
    // SAFETY: the engine returns an owned reference to the realm's prototype for the class, or null.
    adopt(ctx, unsafe { qjs::JS_GetClassProto(ctx.as_raw().as_ptr(), class) })
}

extern "C" {
    /// Defined by the vendored QuickJS (patch 0122), declared in no header: the realm's own prototype for a native error type, by
    /// the engine's enum number (0 EvalError, 1 RangeError, 2 ReferenceError, 3 SyntaxError, 4 TypeError, 5 URIError, and the
    /// engine's other native types after them), a new reference.
    fn JS_GetNativeErrorProto(ctx: *mut qjs::JSContext, error_num: std::ffi::c_int) -> qjs::JSValue;
}

/// The realm's own prototype for the error type `name`, as the engine made it. It is read from the engine's field and runs no
/// script: raising an error to read its prototype would run `Error.prepareStackTrace` on it, which can set the prototype, and the
/// global a script may have replaced says nothing either. `None` for a name that is not a native error type.
pub(crate) fn error_proto<'js>(ctx: &Ctx<'js>, name: &str) -> Result<Option<Value<'js>>> {
    let n = match name {
        "EvalError" => 0,
        "RangeError" => 1,
        "ReferenceError" => 2,
        "SyntaxError" => 3,
        "TypeError" => 4,
        "URIError" => 5,
        _ => return Ok(None),
    };
    // SAFETY: `ctx` is live; the result is an owned reference to a prototype object.
    adopt(ctx, unsafe { JS_GetNativeErrorProto(ctx.as_raw().as_ptr(), n) }).map(Some)
}

/// The class ids of the engine's own enum are fixed by the vendored source: Iterator is this many after BigInt (BigInt, Map, Set,
/// WeakMap, WeakSet, Iterator). `web_url_tests` pins the offset against the global read before a script runs.
pub(crate) const ITERATOR_AFTER_BIGINT: u32 = 5;

/// `%Iterator.prototype%`, the realm's own, whatever a script has done to `globalThis.Iterator`.
pub(crate) fn iterator_proto<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    class_proto(ctx, plain_classes(ctx)?.bigint + ITERATOR_AFTER_BIGINT)
}

/// The value of an own property of `proto`, reading an accessor by calling its getter on `this`. A missing property is
/// `undefined`.
fn own_property_value<'js>(ctx: &Ctx<'js>, proto: &Value<'js>, name: &CStr, this: &Value<'js>) -> Result<Value<'js>> {
    let c = ctx.as_raw().as_ptr();
    let mut d = MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
    // SAFETY: `proto` and `this` are live; every value of the descriptor is released here; the atom is freed after its use.
    unsafe {
        let atom = qjs::JS_NewAtom(c, name.as_ptr());
        let rc = qjs::JS_GetOwnProperty(c, d.as_mut_ptr(), proto.as_raw(), atom);
        qjs::JS_FreeAtom(c, atom);
        if rc < 0 {
            return Err(Error::Exception);
        }
        if rc == 0 {
            return Ok(Value::new_undefined(ctx.clone()));
        }
        let d = d.assume_init();
        if d.flags & qjs::JS_PROP_GETSET as c_int == 0 {
            qjs::JS_FreeValue(c, d.getter);
            qjs::JS_FreeValue(c, d.setter);
            return Ok(Value::from_raw(ctx.clone(), d.value));
        }
        qjs::JS_FreeValue(c, d.value);
        qjs::JS_FreeValue(c, d.setter);
        let got = if qjs::JS_IsUndefined(d.getter) {
            Value::new_undefined(ctx.clone())
        } else {
            let r = qjs::JS_Call(c, d.getter, this.as_raw(), 0, std::ptr::null_mut());
            qjs::JS_FreeValue(c, d.getter);
            return adopt(ctx, r);
        };
        qjs::JS_FreeValue(c, d.getter);
        Ok(got)
    }
}

/// The property `name` of the realm's intrinsic prototype for the class of `this` (an accessor is read on `this`).
pub(crate) fn proto_property<'js>(ctx: &Ctx<'js>, this: &Value<'js>, name: &CStr) -> Result<Value<'js>> {
    let proto = class_proto(ctx, class_id(this))?;
    own_property_value(ctx, &proto, name, this)
}

/// An own data property of `obj` by name, `None` when it is missing or an accessor.
pub(crate) fn own_data<'js>(ctx: &Ctx<'js>, obj: &Value<'js>, name: &CStr) -> Result<Option<Value<'js>>> {
    let c = ctx.as_raw().as_ptr();
    let mut d = MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
    // SAFETY: `obj` is live; every value of the descriptor is released here.
    unsafe {
        let atom = qjs::JS_NewAtom(c, name.as_ptr());
        let rc = qjs::JS_GetOwnProperty(c, d.as_mut_ptr(), obj.as_raw(), atom);
        qjs::JS_FreeAtom(c, atom);
        if rc < 0 {
            return Err(Error::Exception);
        }
        if rc == 0 {
            return Ok(None);
        }
        let d = d.assume_init();
        qjs::JS_FreeValue(c, d.getter);
        qjs::JS_FreeValue(c, d.setter);
        if d.flags & qjs::JS_PROP_GETSET as c_int != 0 {
            qjs::JS_FreeValue(c, d.value);
            return Ok(None);
        }
        Ok(Some(Value::from_raw(ctx.clone(), d.value)))
    }
}

/// One own property name of an object, held until dropped.
pub(crate) struct Key<'js> {
    ctx: Ctx<'js>,
    atom: qjs::JSAtom,
}

impl Drop for Key<'_> {
    fn drop(&mut self) {
        // SAFETY: the atom is the reference `Keys::next` handed over, released once.
        unsafe { qjs::JS_FreeAtom(self.ctx.as_raw().as_ptr(), self.atom) };
    }
}

/// The own enumerable string-keyed property names of an object (indices first), as the engine lists them. The caller never
/// passes a Proxy, so listing them runs no script.
pub(crate) struct Keys<'js> {
    ctx: Ctx<'js>,
    tab: *mut qjs::JSPropertyEnum,
    len: u32,
    next: u32,
}

impl<'js> Keys<'js> {
    pub(crate) fn of(ctx: &Ctx<'js>, obj: &Value<'js>) -> Result<Self> {
        let mut tab = std::ptr::null_mut();
        let mut len = 0u32;
        let flags = (qjs::JS_GPN_STRING_MASK | qjs::JS_GPN_ENUM_ONLY) as c_int;
        // SAFETY: `obj` is a live object; on success the table and its atoms are ours to release.
        let rc = unsafe { qjs::JS_GetOwnPropertyNames(ctx.as_raw().as_ptr(), &mut tab, &mut len, obj.as_raw(), flags) };
        if rc < 0 {
            return Err(Error::Exception);
        }
        Ok(Keys { ctx: ctx.clone(), tab, len, next: 0 })
    }

    pub(crate) fn len(&self) -> usize {
        self.len as usize
    }

    pub(crate) fn next(&mut self) -> Option<Key<'js>> {
        if self.next >= self.len {
            return None;
        }
        // SAFETY: `next` is below the table's length; the atom's reference moves to the `Key`.
        let atom = unsafe { (*self.tab.add(self.next as usize)).atom };
        self.next += 1;
        Some(Key { ctx: self.ctx.clone(), atom })
    }
}

impl Drop for Keys<'_> {
    fn drop(&mut self) {
        let c = self.ctx.as_raw().as_ptr();
        // SAFETY: the atoms not yet handed out and the table are the ones `of` took, released once.
        unsafe {
            for i in self.next..self.len {
                qjs::JS_FreeAtom(c, (*self.tab.add(i as usize)).atom);
            }
            qjs::js_free(c, self.tab.cast());
        }
    }
}

/// The value of `obj`'s own property `key`, `None` when `obj` no longer has it. An accessor's getter runs.
pub(crate) fn get_own<'js>(ctx: &Ctx<'js>, obj: &Value<'js>, key: &Key<'js>) -> Result<Option<Value<'js>>> {
    let c = ctx.as_raw().as_ptr();
    let mut d = MaybeUninit::<qjs::JSPropertyDescriptor>::uninit();
    // SAFETY: `obj` and the atom are live; every value of the descriptor is released here.
    unsafe {
        let rc = qjs::JS_GetOwnProperty(c, d.as_mut_ptr(), obj.as_raw(), key.atom);
        if rc < 0 {
            return Err(Error::Exception);
        }
        if rc == 0 {
            return Ok(None);
        }
        let d = d.assume_init();
        qjs::JS_FreeValue(c, d.getter);
        qjs::JS_FreeValue(c, d.setter);
        if d.flags & qjs::JS_PROP_GETSET as c_int == 0 {
            return Ok(Some(Value::from_raw(ctx.clone(), d.value)));
        }
        qjs::JS_FreeValue(c, d.value);
        adopt(ctx, qjs::JS_GetProperty(c, obj.as_raw(), key.atom)).map(Some)
    }
}

/// Defines `key` on `obj` as a writable, enumerable, configurable data property: a definition, never an assignment, so no
/// setter or `__proto__` of a prototype is reached.
pub(crate) fn define<'js>(ctx: &Ctx<'js>, obj: &Value<'js>, key: &Key<'js>, v: &Value<'js>) -> Result<()> {
    let c = ctx.as_raw().as_ptr();
    let flags = (qjs::JS_PROP_C_W_E | qjs::JS_PROP_THROW) as c_int;
    // SAFETY: the definition takes the duplicate of `v` made here.
    let rc = unsafe { qjs::JS_DefinePropertyValue(c, obj.as_raw(), key.atom, qjs::JS_DupValue(c, v.as_raw()), flags) };
    if rc < 0 {
        return Err(Error::Exception);
    }
    Ok(())
}

/// A typed array's place in its buffer, read by the engine.
pub(crate) struct View<'js> {
    pub buffer: Value<'js>,
    pub offset: usize,
    pub bytes: usize,
    pub per: usize,
}

/// `None` when the view is detached or out of bounds.
pub(crate) fn typed_view<'js>(ctx: &Ctx<'js>, v: &Value<'js>) -> Result<Option<View<'js>>> {
    let (mut off, mut len, mut per): (qjs::size_t, qjs::size_t, qjs::size_t) = (0, 0, 0);
    // SAFETY: `v` is a live typed array; the call returns an owned reference to its buffer.
    let buf = unsafe { qjs::JS_GetTypedArrayBuffer(ctx.as_raw().as_ptr(), v.as_raw(), &mut off, &mut len, &mut per) };
    // SAFETY: a test of the value the engine just returned.
    if unsafe { qjs::JS_IsException(buf) } {
        return recover(ctx);
    }
    // SAFETY: `buf` is the owned value just returned.
    let buffer = unsafe { Value::from_raw(ctx.clone(), buf) };
    Ok(Some(View { buffer, offset: off as usize, bytes: len as usize, per: per.max(1) as usize }))
}

/// A typed array of the engine type `kind` over `buffer`: `count` elements from `offset`, or one that follows the buffer's
/// length when `count` is `None`.
pub(crate) fn new_typed_view<'js>(
    ctx: &Ctx<'js>,
    kind: i32,
    buffer: &Value<'js>,
    offset: usize,
    count: Option<usize>,
) -> Result<Value<'js>> {
    let off = Value::new_number(ctx.clone(), offset as f64);
    let n = Value::new_number(ctx.clone(), count.unwrap_or(0) as f64);
    let mut args = [buffer.as_raw(), off.as_raw(), n.as_raw()];
    let argc = if count.is_some() { 3 } else { 2 };
    // SAFETY: the values in `args` outlive the call, which does not take their references.
    adopt(ctx, unsafe {
        qjs::JS_NewTypedArray(ctx.as_raw().as_ptr(), argc, args.as_mut_ptr(), kind as qjs::JSTypedArrayEnum)
    })
}

/// The current length of a buffer, `None` when it is detached.
pub(crate) fn buffer_len<'js>(ctx: &Ctx<'js>, buffer: &Value<'js>) -> Result<Option<usize>> {
    with_bytes(ctx, buffer, Kind::ArrayBuffer, |b| Ok(b.len()))
}

/// The value's reference as a raw value the caller hands to the engine, which releases it. (`Value` has no `into_raw`, and
/// forgetting the wrapper would leak the context handle it holds.)
pub(crate) fn into_raw<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> qjs::JSValue {
    // SAFETY: `v` is live; the duplicate is the reference handed over, and the wrapper releases its own.
    unsafe { qjs::JS_DupValue(ctx.as_raw().as_ptr(), v.as_raw()) }
}

/// The concatenation the `+` operator makes of two strings: a long operand builds a rope, so joining many pieces copies
/// nothing. Takes both references, on failure too (patch 0121).
pub(crate) fn concat<'js>(ctx: &Ctx<'js>, a: Value<'js>, b: Value<'js>) -> Result<Value<'js>> {
    let (a_raw, b_raw) = (into_raw(ctx, a), into_raw(ctx, b));
    // SAFETY: both values are live string references handed over; the result is owned, or the exception is pending.
    unsafe {
        let s = JS_ConcatStringsOwned(ctx.as_raw().as_ptr(), a_raw, b_raw);
        if qjs::JS_IsException(s) {
            return Err(Error::Exception);
        }
        Ok(Value::from_raw(ctx.clone(), s))
    }
}

/// Substrings of a script's string through the engine's own `String.prototype.substring`, read from a second realm no script
/// can reach: the engine has no call that reads part of a string, and the one a script can replace must not be run on its
/// behalf. The realm costs the engine's base objects, so it is made only for a string worth slicing.
pub(crate) struct Slicer<'js> {
    ctx: Ctx<'js>,
    realm: *mut qjs::JSContext,
    substring: qjs::JSValue,
}

impl<'js> Slicer<'js> {
    pub(crate) fn new(ctx: &Ctx<'js>) -> Result<Self> {
        let raw = ctx.as_raw().as_ptr();
        // SAFETY: `raw` is the live context; the realm is released in `drop`, and every value read below is released here.
        unsafe {
            let realm = qjs::JS_NewContextRaw(qjs::JS_GetRuntime(raw));
            if realm.is_null() {
                qjs::JS_ThrowOutOfMemory(raw);
                return Err(Error::Exception);
            }
            if qjs::JS_AddIntrinsicBaseObjects(realm) < 0 {
                qjs::JS_FreeContext(realm);
                return Err(Error::Exception);
            }
            let global = qjs::JS_GetGlobalObject(realm);
            let string = qjs::JS_GetPropertyStr(realm, global, c"String".as_ptr());
            let proto = qjs::JS_GetPropertyStr(realm, string, c"prototype".as_ptr());
            let substring = qjs::JS_GetPropertyStr(realm, proto, c"substring".as_ptr());
            for v in [proto, string, global] {
                qjs::JS_FreeValue(realm, v);
            }
            if qjs::JS_IsException(substring) || !qjs::JS_IsFunction(realm, substring) {
                qjs::JS_FreeValue(realm, substring);
                qjs::JS_FreeContext(realm);
                return Err(Error::Exception);
            }
            Ok(Slicer { ctx: ctx.clone(), realm, substring })
        }
    }

    /// The UTF-16 units `from..to` of `s`, which is a string value.
    pub(crate) fn slice(&self, s: &Value<'js>, from: usize, to: usize) -> Result<Value<'js>> {
        let mut args = [
            Value::new_int(self.ctx.clone(), from as i32).as_raw(),
            Value::new_int(self.ctx.clone(), to as i32).as_raw(),
        ];
        // SAFETY: the function, `s` and the numbers are live; the call is a builtin that runs no script, and its result is
        // owned or the exception is pending.
        unsafe {
            let r = qjs::JS_Call(self.realm, self.substring, s.as_raw(), 2, args.as_mut_ptr());
            if qjs::JS_IsException(r) {
                return Err(Error::Exception);
            }
            Ok(Value::from_raw(self.ctx.clone(), r))
        }
    }
}

impl Drop for Slicer<'_> {
    fn drop(&mut self) {
        // SAFETY: the function and the realm are the ones `new` made, released once.
        unsafe {
            qjs::JS_FreeValue(self.realm, self.substring);
            qjs::JS_FreeContext(self.realm);
        }
    }
}

extern "C" {
    /// Defined by the vendored QuickJS (patch 0121), declared in no header: the rope-aware concatenation of the `+` operator.
    fn JS_ConcatStringsOwned(ctx: *mut qjs::JSContext, a: qjs::JSValue, b: qjs::JSValue) -> qjs::JSValue;
}

/// Asks the engine's allocator for `bytes`. The counting allocator refuses what would pass the cap, and the engine records the
/// refusal and ends the call (ADR-0179); an allocation that is granted is freed at once.
pub(crate) fn probe_alloc(ctx: &Ctx, bytes: usize) {
    let c = ctx.as_raw().as_ptr();
    // SAFETY: a granted block is freed with the engine's own free.
    unsafe {
        let p = qjs::js_malloc(c, bytes as qjs::size_t);
        if !p.is_null() {
            qjs::js_free(c, p);
        }
    }
}

extern "C" {
    /// wasi-libc's `getentropy` (`wasi:random/random.get-random-bytes`), the import QuickJS already draws its hash key and
    /// `Math.random` seed through. It refuses more than 256 bytes a call.
    fn getentropy(buf: *mut u8, len: usize) -> i32;
}

/// Fills `buf` from the host's secure random, 256 bytes a draw (the smallest `RESTACT_WASI_MAX_RANDOM_BYTES` the host accepts).
pub(crate) fn fill_entropy(buf: &mut [u8]) -> bool {
    buf.chunks_mut(256).all(|chunk| {
        // SAFETY: `chunk` is a live, writable slice of at most 256 bytes.
        unsafe { getentropy(chunk.as_mut_ptr(), chunk.len()) == 0 }
    })
}

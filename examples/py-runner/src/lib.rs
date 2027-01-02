//! `py-runner` — the shared Python interpreter verb (ADR-0025).
//!
//! ONE trusted component, built once by the maintainer. The host stores a user's
//! Python as the verb's *source* representation and, at invoke time, frames the
//! script together with the request input and runs it through this runner; the
//! Python is *interpreted* by embedded pydantic/monty (a pure-Rust Python
//! interpreter — never compiled on the host), inside the same wasmtime sandbox
//! and fuel/epoch/memory limits as any verb.
//!
//! Frame (host → runner) — identical to the JS runner (ADR-0024), so the 0.1.0
//! `invoke(payload)` carries both the script and the request input without a new
//! WIT import:
//!
//!   [0x52 0x41]       magic "RA"
//!   [mode]            0x01 = run, 0x02 = compile-only validate
//!   [u32 LE]          script byte length
//!   [script bytes]
//!   [request input bytes]
//!
//! The user writes `def invoke(input): ...`. Unlike the JS runner there is NO
//! injected Python preamble: the host capabilities are exposed as monty *external functions* the VM yields
//! to the host for, resolved by name in `run`'s dispatch loop:
//!   * `log(msg)`               → host.log
//!   * `compose(verb, input)`   → compose.invoke   (str in / str out)
//!   * `compose_limited(verb, input="", fuel=None, wall_ms=None)` → compose.invoke-limited
//!   * `publish(topic, name, data)` → event.publish (ADR-0030; gated by the event grant);
//!     `publish_ephemeral(…)` → event.publish-ephemeral (ADR-0233)
//!   * `obj` is a host-provided dataclass; `obj.get(k)` / `obj.set(k, v)` /
//!     `obj.get_at(path, k)` arrive as method calls → the gated `object` interface.
//!   * `obj.path()` → the concrete path of the bound object (or None);
//!     `obj.set_at_if(path, name, value, expected=None)` → compare-and-swap write;
//!     `obj.update_at(path, name, value)` /
//!     `obj.update_at_if(path, name, value, expected=None, compare=None)` → the same writes,
//!     never creating the object;
//!     `obj.remove(name)` / `obj.remove_at(path, name)` → remove a property;
//!     `obj.remove_at_if(path, name, expected=None, compare=None)` → `remove_at` that compares first;
//!     `obj.delete()` / `obj.delete_at(path)` → delete an object, `obj.remove_bytes()` /
//!     `obj.remove_bytes_at(path)` → remove its binary value;
//!     `obj.query(prefix=None, order_by=None, descending=False, predicate=None,
//!     limit=None, cursor=None, *, max_bytes=...)` → one ACL-filtered page (`.objects` rows with
//!     `.path`/`.properties`/`.order_value`, and `.cursor`, None or a value to pass
//!     back as `cursor=`);
//!     `obj.query_select(prefix, properties, order_by=None, ...)` → the same page with only the
//!     named properties of each row;
//!     `obj.get_many_at(path, names, *, max_bytes=...)` → a dict of the properties `get_at` would
//!     give a value for. With `max_bytes` a larger value is not parsed and its name is in
//!     `too_large`: on each row of a page, and on what `get_many_at` then returns, beside
//!     `.properties` (ADR-0240).
//!   * `caller` is likewise a host dataclass for the ambient caller identity
//!     (ADR-0027); `caller.subject()` / `caller.is_anonymous()` / `caller.roles()`
//!     / `caller.scopes()` / `caller.groups()` / `caller.claim(name)` /
//!     `caller.actor()` / `caller.invoker()` → the `identity` interface.
//!     Read-only and ungated (no grant), like `log`, except `invoker()`: the host ends the
//!     verb unless it has the invoker grant and every call down to it passes the originator on.
//!   * `obj.get_bytes()` / `obj.get_bytes_at(path)` → `BinaryValue(content_type, data)` or
//!     `None`, capped by the host (ADR-0126).
//!   * `llm` is a third host dataclass; `llm.complete(request)` takes one dict with no key it does
//!     not declare and returns a frozen result (ADR-0095 D3), gated by the verb's `llm` grant.
//!
//! Per-verb authority (grants, ACLs, call graph) is still enforced by the host
//! exactly as for a hand-written wasm verb.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

// The host interfaces the runner calls. A native `cargo test` build cannot call the generated
// import stubs (they abort), so under `cfg(test)` the same names resolve to the recording
// double in `test_host.rs` (restact#770). The release component uses the real imports.
#[cfg(not(test))]
use bindings::rest_act::plugin::host::{api_root, log, LogLevel};
#[cfg(not(test))]
use bindings::rest_act::plugin::{compose, event, identity, llm, object, request, response};
#[cfg(test)]
use test_host::host::{api_root, log, LogLevel};
#[cfg(test)]
use test_host::{compose, event, identity, llm, object, request, response};
#[cfg(test)]
mod test_host;
use bindings::{Guest, InvocationError, Payload};

use monty::{MontyRun, RunProgress};
use monty_types::{
    unstable::{self, MontyNode},
    CallArgs, CompileOptions, DateTimeSource, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid,
    NameLookupResult, ObjectRef, OsFunctionCall, OsPolicy, PrintWriter, ProcessTime, RandomStart, ResourceLimits,
    ResourceTracker, SandboxTimeZone, SleepMode, BASELINE_MEMORY, LIVE_MEMORY,
};
use serde::ser::{Error as _, SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use std::sync::atomic::Ordering;

/// monty's memory limit reads the allocator's live-byte count, so the runner
/// installs monty's counting allocator. Without it `max_memory` is silently not
/// enforced.
#[global_allocator]
static ALLOC: monty_alloc::LimitedAllocator = monty_alloc::LimitedAllocator;

struct Component;

/// Frame prefix: ASCII "RA". Byte 2 is the mode: run, compile-only validate, or the run of an HTTP verb.
const FRAME_PREFIX: [u8; 2] = [0x52, 0x41];
/// Run mode: evaluate the script and call its `invoke(input)`.
const FRAME_RUN: u8 = 0x01;
/// Validate mode: parse-only syntax check, no execution (ADR-0025).
const FRAME_VALIDATE: u8 = 0x02;
/// Run mode of a verb deployed with `http=true` (ADR-0161 D16).
const FRAME_HTTP: u8 = 0x03;

/// Heap memory cap set BELOW the host's 32 MiB Store limiter, so a runaway
/// allocation faults catchably here before tripping the outer wasm memory trap.
const SCRIPT_HEAP_BYTES: usize = 24 * 1024 * 1024;
/// Recursion cap (monty's default). Bounds deep recursion as a catchable
/// `RecursionError` BEFORE the wasm guard page — a cleaner `script-error` than a
/// raw wasm stack trap. Wall-clock is owned by the host epoch deadline, exactly as the
/// JS runner relies on it.
const MAX_RECURSION: usize = 1000;

fn err(code: &str, message: impl Into<String>) -> InvocationError {
    InvocationError { code: code.to_string(), message: message.into() }
}

fn limits() -> ResourceTracker {
    // The soft limit is measured against a baseline: the allocator bytes live
    // when the run starts (the runner and its parsed script are not charged).
    BASELINE_MEMORY.store(LIVE_MEMORY.load(Ordering::Relaxed), Ordering::Relaxed);
    ResourceTracker::new(ResourceLimits::default().max_memory(SCRIPT_HEAP_BYTES).max_recursion_depth(MAX_RECURSION))
}

/// The clock and unseeded `random` read WASI, as QuickJS does (restactd#2199, ADR-0025); a sleep
/// suspends as an `OsCall` that `run` refuses, since the host's deadline owns wall time.
fn os_policy() -> OsPolicy {
    OsPolicy {
        datetime: DateTimeSource::System,
        sleep: SleepMode::CallHost,
        random_start: RandomStart::System,
        timezone: SandboxTimeZone::utc(),
        process_time: ProcessTime::Zero,
    }
}

/// Split a host-supplied frame into `(mode, script, input)`. Fails closed: a
/// payload that is not a valid frame is an `Err(message)`, never an out-of-bounds
/// read. Pure (no `bindings` dependency) so it is unit-testable; the caller wraps
/// the message in an `internal` `InvocationError`. The host's `frame()` is the
/// mirror encoder — the two MUST stay in sync (host has the round-trip test, the
/// runner has `parse_frame_*` below). Byte-for-byte identical to the JS runner.
fn parse_frame(payload: &[u8]) -> Result<(u8, &[u8], &[u8]), &'static str> {
    if payload.len() < 7 || payload[0..2] != FRAME_PREFIX {
        return Err("missing or unrecognized script frame");
    }
    let mode = payload[2];
    let len = u32::from_le_bytes([payload[3], payload[4], payload[5], payload[6]]) as usize;
    let rest = &payload[7..];
    if len > rest.len() {
        return Err("frame script length out of bounds");
    }
    Ok((mode, &rest[..len], &rest[len..]))
}

/// Sentinel embedded in a host-capability error's message so an UNCAUGHT host
/// error is recoverable with its ORIGINAL structured code (e.g. `property-final`
/// → 409, `forbidden` → 403), while a script-level raise — INCLUDING a host error
/// the script caught and re-raised — is a plain `script-error`. SOH (0x01)
/// delimiters never appear in monty diagnostics or normal source. Only the FINAL
/// propagating exception's message is inspected, so a swallowed host error cannot
/// leak its code or detail (review H1). Mirrors the JS runner exactly.
const HOST_ERR_TAG: &str = "\u{1}restact-host-error\u{1}";

/// Wrap a host-capability error as a monty exception carrying the tagged code,
/// to be raised into the script via `ExtFunctionResult::Error`.
fn host_exc(code: &str, message: &str) -> MontyException {
    let tagged = format!("{HOST_ERR_TAG}{code}\u{1}{message}");
    if RUNNER_CODES.contains(&code) {
        MINTED.with(|m| m.borrow_mut().insert(tagged.clone()));
    }
    MontyException::new(ExcType::RuntimeError, Some(tagged))
}

/// Codes the host trusts only from a runner that raised them itself (pinned to the host's list).
const RUNNER_CODES: &[&str] = &["cpu-budget", "memory-limit", "internal", "invalid-verb-response", "script-error"];

thread_local! {
    /// The tagged messages `host_exc` built for a runner code, so a script that types the tag
    /// itself is not mistaken for the host (ADR-0147).
    static MINTED: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Map a propagating monty exception to an `InvocationError`. An uncaught host
/// error surfaces with its original code; any other (script-level) raise, a tag whose
/// code has no closing U+0001 included, is a generic `script-error`.
fn exc_to_err(e: &MontyException) -> InvocationError {
    if let Some(msg) = e.message() {
        if let Some((code, message)) = msg.strip_prefix(HOST_ERR_TAG).and_then(|rest| rest.split_once('\u{1}')) {
            if !RUNNER_CODES.contains(&code) || MINTED.with(|m| m.borrow().contains(msg)) {
                return InvocationError { code: code.to_string(), message: message.to_string() };
            }
            return err(
                "invalid-input",
                format!("the verb raised '{code}', a code only the host may raise: {message}"),
            );
        }
    }
    err("script-error", e.to_string())
}

/// Largest JSON document the runner will render from a returned value. monty
/// hands values over as a shared-node graph, so a small heap can expand to a very
/// large tree; the cap keeps that expansion inside the memory budget.
const MAX_JSON_BYTES: usize = 16 * 1024 * 1024;
/// Deepest nesting the JSON renderer follows.
const MAX_JSON_DEPTH: usize = 200;

/// Writer that fails once the rendered document passes `MAX_JSON_BYTES`.
struct CappedWriter(Vec<u8>);

impl std::io::Write for CappedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.0.len() + buf.len() > MAX_JSON_BYTES {
            return Err(std::io::Error::other("rendered value is too large"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Natural-form JSON for a monty value: JSON-native values serialize bare and
/// the rest as a single `$`-tagged key (`{"$tuple":[..]}`, `{"$bytes":[..]}`,
/// `{"$dataclass":{..},"name":".."}`), dicts with only string keys as objects,
/// and non-finite floats as `{"$float":"nan"|"inf"|"-inf"}`. Output-only.
struct Json<'a>(ObjectRef<'a>, usize);

fn tagged<S: Serializer>(s: S, tag: &str, body: &impl Serialize) -> Result<S::Ok, S::Error> {
    let mut m = s.serialize_map(Some(1))?;
    m.serialize_entry(tag, body)?;
    m.end()
}

struct Seq<'a>(Vec<ObjectRef<'a>>, usize);

impl Serialize for Seq<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut q = s.serialize_seq(Some(self.0.len()))?;
        for v in &self.0 {
            q.serialize_element(&Json(*v, self.1))?;
        }
        q.end()
    }
}

/// `(name, value)` entries as one JSON object.
struct Fields<'a>(Vec<(&'a str, ObjectRef<'a>)>, usize);

impl Serialize for Fields<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            m.serialize_entry(k, &Json(*v, self.1))?;
        }
        m.end()
    }
}

/// `[[k, v], ...]` for a dict with a non-string key.
struct Pairs<'a>(Vec<(ObjectRef<'a>, ObjectRef<'a>)>, usize);

impl Serialize for Pairs<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut q = s.serialize_seq(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            q.serialize_element(&[Json(*k, self.1), Json(*v, self.1)])?;
        }
        q.end()
    }
}

impl Serialize for Json<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let depth = self.1 + 1;
        if depth > MAX_JSON_DEPTH {
            return Err(S::Error::custom("value is nested too deeply"));
        }
        let v = self.0;
        match unstable::node(v) {
            MontyNode::None => s.serialize_unit(),
            MontyNode::Bool(b) => s.serialize_bool(*b),
            MontyNode::Int(i) => s.serialize_i64(*i),
            MontyNode::BigInt(bi) => {
                // Bound the decimal conversion (quadratic in the digit count).
                if bi.bits() > 14_000 {
                    return Err(S::Error::custom("integer is too large to render"));
                }
                let n: serde_json::Number =
                    bi.to_string().parse().map_err(|e| S::Error::custom(format!("failed to encode bigint: {e}")))?;
                n.serialize(s)
            }
            MontyNode::Float(f) if f.is_finite() => s.serialize_f64(*f),
            MontyNode::Float(f) => {
                let w = if f.is_nan() {
                    "nan"
                } else if *f > 0.0 {
                    "inf"
                } else {
                    "-inf"
                };
                tagged(s, "$float", &w)
            }
            MontyNode::String(t) => s.serialize_str(t),
            MontyNode::List(_) => Seq(v.items().unwrap_or_default(), depth).serialize(s),
            MontyNode::Tuple(_) => tagged(s, "$tuple", &Seq(v.items().unwrap_or_default(), depth)),
            MontyNode::Set(_) => tagged(s, "$set", &Seq(v.items().unwrap_or_default(), depth)),
            MontyNode::FrozenSet(_) => tagged(s, "$frozenset", &Seq(v.items().unwrap_or_default(), depth)),
            MontyNode::Bytes(b) => tagged(s, "$bytes", b),
            MontyNode::Dict(_) => {
                let pairs = v.pairs().unwrap_or_default();
                if pairs.iter().all(|(k, _)| k.as_str().is_some()) {
                    let mut m = s.serialize_map(Some(pairs.len()))?;
                    for (k, val) in &pairs {
                        m.serialize_entry(k.as_str().unwrap_or_default(), &Json(*val, depth))?;
                    }
                    m.end()
                } else {
                    tagged(s, "$dict", &Pairs(pairs, depth))
                }
            }
            MontyNode::ClassInstance { class_type, .. } => {
                let name = match unstable::node(unstable::child(v, *class_type)) {
                    MontyNode::ClassType(c) => c.name.as_str(),
                    _ => "",
                };
                let fields: Vec<(&str, ObjectRef)> = v
                    .pairs()
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|(k, val)| k.as_str().map(|k| (k, val)))
                    .collect();
                let mut m = s.serialize_map(Some(2))?;
                m.serialize_entry("$dataclass", &Fields(fields, depth))?;
                m.serialize_entry("name", name)?;
                m.end()
            }
            MontyNode::Path(p) => tagged(s, "$path", p),
            MontyNode::Ellipsis => tagged(s, "$ellipsis", &"..."),
            // Dates and timezones are structured objects (their serde derive).
            MontyNode::Date(d) => d.serialize(s),
            MontyNode::DateTime(d) => d.serialize(s),
            MontyNode::TimeDelta(d) => d.serialize(s),
            MontyNode::TimeZone(d) => d.serialize(s),
            MontyNode::Time(d) => d.serialize(s),
            MontyNode::NamedTuple { type_name, field_names, .. } => {
                let values = v.items().unwrap_or_default();
                let fields: Vec<(&str, ObjectRef)> = field_names.iter().map(String::as_str).zip(values).collect();
                let mut m = s.serialize_map(Some(2))?;
                m.serialize_entry("$namedtuple", &Fields(fields, depth))?;
                m.serialize_entry("name", type_name)?;
                m.end()
            }
            MontyNode::Exception { exc_type, arg } => {
                let type_str: &'static str = (*exc_type).into();
                tagged(s, "$exception", &ExceptionBody { exc_type: type_str, arg: arg.as_deref() })
            }
            MontyNode::FileHandle(f) => {
                tagged(s, "$file", &FileHandleBody { path: &f.path, mode: f.mode.as_str(), position: f.position })
            }
            MontyNode::Type(t) => tagged(s, "$type", &t.to_string()),
            MontyNode::BuiltinFunction(f) => tagged(s, "$builtin", &f.to_string()),
            MontyNode::Function { name, .. } => tagged(s, "$function", name),
            // `Repr` already carries the value's repr text; do not repr it again.
            MontyNode::Repr(text) => tagged(s, "$repr", text),
            MontyNode::Cycle(placeholder) => tagged(s, "$cycle", placeholder),
            // Values with no former shape (complex, NotImplemented, a class
            // object, ...) fall back to their repr.
            _ => tagged(s, "$repr", &v.py_repr()),
        }
    }
}

/// Body of an `$exception` tag; `arg` is omitted when absent.
#[derive(Serialize)]
struct ExceptionBody<'a> {
    #[serde(rename = "type")]
    exc_type: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    arg: Option<&'a str>,
}

/// Body of a `$file` tag.
#[derive(Serialize)]
struct FileHandleBody<'a> {
    path: &'a str,
    mode: &'a str,
    position: u64,
}

/// Render a value as natural-form JSON text, bounded in size and depth.
fn to_json(v: &MontyObject) -> Result<String, String> {
    let mut w = CappedWriter(Vec::new());
    serde_json::to_writer(&mut w, &Json(v.as_ref(), 0)).map_err(|e| e.to_string())?;
    String::from_utf8(w.0).map_err(|e| e.to_string())
}

/// Best-effort text view of an argument (for `log`): a string passes through;
/// anything else is rendered like `str()` would approximate via its JSON form.
fn as_text(v: Option<ObjectRef<'_>>) -> String {
    match v {
        Some(r) => match r.as_str() {
            Some(t) => t.to_string(),
            None => to_json(&r.to_owned()).unwrap_or_default(),
        },
        None => String::new(),
    }
}

/// ADR-0136 D1: a stored `property-value` as the Python object a script expects. `text` is a
/// `str`; `json` is parsed (int stays int, bool stays bool, object is a dict).
fn pv_to_monty(v: object::PropertyValue) -> Result<MontyObject, InvocationError> {
    fn conv(v: serde_json::Value) -> MontyObject {
        use serde_json::Value as J;
        match v {
            J::Null => MontyObject::none(),
            J::Bool(b) => MontyObject::bool(b),
            J::Number(n) => {
                n.as_i64().map(MontyObject::int).unwrap_or_else(|| MontyObject::float(n.as_f64().unwrap_or(f64::NAN)))
            }
            J::String(s) => MontyObject::string(s),
            J::Array(a) => MontyObject::list(a.into_iter().map(conv)),
            J::Object(o) => MontyObject::dict(o.into_iter().map(|(k, v)| (MontyObject::string(k), conv(v)))),
        }
    }
    match v {
        object::PropertyValue::Text(t) => Ok(MontyObject::string(t)),
        // The host stores canonical JSON it admitted; a text it cannot re-read is `invalid-input`
        // (never a `str`, which a read-modify-write would store back as a string; restact#859).
        object::PropertyValue::Json(j) => serde_json::from_str(&j)
            .map(conv)
            .map_err(|_| err("invalid-input", "a stored json property value could not be parsed")),
    }
}

fn opt_pv_to_obj(v: Option<object::PropertyValue>) -> Result<MontyObject, InvocationError> {
    v.map(pv_to_monty).unwrap_or_else(|| Ok(MontyObject::none()))
}

/// A value-or-error conversion as the script sees it: the value, or a raised host error.
fn conv_result(r: Result<MontyObject, InvocationError>) -> ExtFunctionResult {
    match r {
        Ok(v) => ExtFunctionResult::Return(v),
        Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
    }
}

/// A script value leaving as a `property-value`: a `str` is `text`, anything else its JSON.
/// `None` is not a value (the host would have no member to store); use `obj.remove`.
fn monty_to_pv(r: ObjectRef<'_>) -> Result<object::PropertyValue, String> {
    if let Some(t) = r.as_str() {
        return Ok(object::PropertyValue::Text(t.to_string()));
    }
    if is_none(r) {
        return Err("a property value must not be None (use obj.remove to delete a property)".to_string());
    }
    check_pv(r, 0, &mut { MAX_JSON_BYTES })?;
    to_json(&r.to_owned()).map(object::PropertyValue::Json)
}

/// Refuse any node outside the stored-value mapping (nested None, bool, int, finite float, str,
/// list, dict with str keys) so the output-only `$`-tags are never persisted.
fn check_pv(r: ObjectRef<'_>, depth: usize, budget: &mut usize) -> Result<(), String> {
    if depth >= MAX_JSON_DEPTH {
        return Err("value is nested too deeply".to_string());
    }
    // Shared nodes make the walk exponential in the heap size; bound the visits.
    *budget = budget.checked_sub(1).ok_or_else(|| "value is too large".to_string())?;
    match unstable::node(r) {
        MontyNode::None | MontyNode::Bool(_) | MontyNode::String(_) => Ok(()),
        MontyNode::Int(i) if i.unsigned_abs() < 1u64 << 53 => Ok(()),
        MontyNode::Float(f) if f.is_finite() => Ok(()),
        MontyNode::List(_) => {
            r.items().unwrap_or_default().into_iter().try_for_each(|v| check_pv(v, depth + 1, budget))
        }
        MontyNode::Dict(_) => r.pairs().unwrap_or_default().into_iter().try_for_each(|(k, v)| {
            if k.as_str().is_none() {
                return Err("a property value's dict keys must be str".to_string());
            }
            check_pv(v, depth + 1, budget)
        }),
        _ => Err(
            "a property value may only be bool, int (within ±(2^53-1)), finite float, str, list or dict with str keys"
                .to_string(),
        ),
    }
}

fn subject_kind_name() -> String {
    use crate::bindings::rest_act::plugin::identity::SubjectForm;
    match identity::subject_kind() {
        SubjectForm::Real => "real",
        SubjectForm::Pairwise => "pairwise",
    }
    .to_string()
}

fn opt_string_to_obj(v: Option<String>) -> MontyObject {
    v.map(MontyObject::string).unwrap_or_else(MontyObject::none)
}

/// Fixed ids of the host classes and their single instances. A call on an
/// instance arrives as a `FunctionCall` with `object_id` set (the receiver is not
/// among the args). `dispatch` routes a method call on the method name AND the
/// receiver's instance id: an `obj.*` import runs only on `OBJ_INSTANCE`, a
/// `caller.*` import only on `CALLER_INSTANCE`, `complete` only on `LLM_INSTANCE`.
/// A method name on any other receiver (the shape, query and completion
/// dataclasses included) is an `AttributeError`, and never reaches an import.
const OBJ_CLASS: u128 = 1;
const CALLER_CLASS: u128 = 2;
const SHAPE_CLASS: u128 = 3;
const LLM_CLASS: u128 = 4;
const COMPLETION_CLASS: u128 = 5;
const USAGE_CLASS: u128 = 6;
const QUERY_PAGE_CLASS: u128 = 7;
const QUERY_ROW_CLASS: u128 = 8;
const QUERY_CURSOR_CLASS: u128 = 9;
const REQUEST_CLASS: u128 = 10;
const RESPONSE_CLASS: u128 = 11;
const MANY_PROPERTIES_CLASS: u128 = 12;
const OBJ_INSTANCE: u128 = 0x11;
const CALLER_INSTANCE: u128 = 0x12;
const SHAPE_INSTANCE: u128 = 0x13;
const LLM_INSTANCE: u128 = 0x14;
const COMPLETION_INSTANCE: u128 = 0x15;
const USAGE_INSTANCE: u128 = 0x16;
const REQUEST_INSTANCE: u128 = 0x17;
const RESPONSE_INSTANCE: u128 = 0x18;

fn host_class(name: &str, id: u128) -> MontyObject {
    MontyObject::class_type(name, MontyUuid::from_u128(id), true, true, [])
}

/// `obj` resolves (on `NameLookup`) to this host class instance; calls like
/// `obj.get("k")` then arrive as method-call `FunctionCall`s.
fn obj_dataclass() -> MontyObject {
    MontyObject::class_instance(host_class("Obj", OBJ_CLASS), MontyUuid::from_u128(OBJ_INSTANCE), [])
}

/// `caller` resolves to this host class instance; `caller.subject()` etc. then
/// arrive as method-call `FunctionCall`s (ADR-0027), dispatched alongside `obj`'s.
fn caller_dataclass() -> MontyObject {
    MontyObject::class_instance(host_class("Caller", CALLER_CLASS), MontyUuid::from_u128(CALLER_INSTANCE), [])
}

/// `llm` resolves to this host class instance; `llm.complete(..)` then arrives as a
/// method-call `FunctionCall` (ADR-0095 D3).
fn llm_dataclass() -> MontyObject {
    MontyObject::class_instance(host_class("Llm", LLM_CLASS), MontyUuid::from_u128(LLM_INSTANCE), [])
}

/// `request` resolves to this host class instance (ADR-0161 D6): `.method()`, `.header(name)`,
/// `.query(name)` and `.query_all(name)`.
fn request_dataclass() -> MontyObject {
    MontyObject::class_instance(host_class("Request", REQUEST_CLASS), MontyUuid::from_u128(REQUEST_INSTANCE), [])
}

/// `response` resolves to this host class instance (ADR-0161 D6): the three setters.
fn response_dataclass() -> MontyObject {
    MontyObject::class_instance(host_class("Response", RESPONSE_CLASS), MontyUuid::from_u128(RESPONSE_INSTANCE), [])
}

fn int_of(v: u64) -> MontyObject {
    MontyObject::int(i64::try_from(v).unwrap_or(i64::MAX))
}

fn int_attr(name: &str, v: u64) -> (MontyObject, MontyObject) {
    (MontyObject::string(name), int_of(v))
}

/// A completion as a frozen dataclass: `.text`, `.dropped_content`, `.stop_reason`, `.model` and `.usage`
/// (`.input_tokens`, `.output_tokens`, `.cache_read_tokens`, `.estimated_usd_micros` (None
/// when the connector reports none), `.meter_tier`).
fn completion_to_monty(c: llm::Completion) -> MontyObject {
    let u = c.usage;
    let usage = MontyObject::class_instance(
        host_class("LlmUsage", USAGE_CLASS),
        MontyUuid::from_u128(USAGE_INSTANCE),
        [
            int_attr("input_tokens", u.input_tokens),
            int_attr("output_tokens", u.output_tokens),
            int_attr("cache_read_tokens", u.cache_read_tokens),
            (
                MontyObject::string("estimated_usd_micros"),
                u.estimated_usd_micros.map_or_else(MontyObject::none, int_of),
            ),
            int_attr("meter_tier", u64::from(u.meter_tier)),
        ],
    );
    MontyObject::class_instance(
        host_class("LlmCompletion", COMPLETION_CLASS),
        MontyUuid::from_u128(COMPLETION_INSTANCE),
        [
            (MontyObject::string("text"), MontyObject::string(c.text)),
            (MontyObject::string("dropped_content"), MontyObject::bool(c.dropped_content)),
            (MontyObject::string("stop_reason"), MontyObject::string(c.stop_reason)),
            (MontyObject::string("model"), MontyObject::string(c.model)),
            (MontyObject::string("usage"), usage),
        ],
    )
}

fn is_none(r: ObjectRef<'_>) -> bool {
    matches!(unstable::node(r), MontyNode::None)
}

/// The member `name` of a request dict; `None` (Python) counts as left out.
fn member<'a>(pairs: &[(ObjectRef<'a>, ObjectRef<'a>)], name: &str) -> Option<ObjectRef<'a>> {
    pairs.iter().find(|(k, _)| k.as_str() == Some(name)).map(|(_, v)| *v).filter(|v| !is_none(*v))
}

/// The keys of `llm.complete`'s request.
const COMPLETION_REQUEST: [&str; 6] = ["connector", "system", "messages", "model", "max_output_tokens", "temperature"];

/// Read `llm.complete`'s one dict argument into the WIT `completion-request` (the same fields
/// and rules as the JavaScript binding, in snake_case). A problem is `invalid-input` naming the
/// field, raised before any host call.
fn read_completion_request(arg: Option<ObjectRef<'_>>) -> Result<llm::CompletionRequest, String> {
    let pairs = arg
        .and_then(|a| a.pairs().filter(|_| a.type_name() == "dict"))
        .ok_or("`llm.complete` takes one dict argument")?;
    // A misspelled key must not be a request without it (ADR-0240 D6).
    for (key, _) in &pairs {
        let key = key.as_str().ok_or("`llm.complete`: a request key must be a str")?;
        if !COMPLETION_REQUEST.contains(&key) {
            return Err(format!("`llm.complete` has no request key `{}`", printable_key(key)));
        }
    }
    let string = |name: &str| -> Result<Option<String>, String> {
        match member(&pairs, name) {
            None => Ok(None),
            Some(v) => v.as_str().map(|t| Some(t.to_string())).ok_or(format!("`{name}` must be a string")),
        }
    };
    let connector = string("connector")?.ok_or("`connector` is required")?;
    let system = string("system")?;
    let model = string("model")?;
    let max_output_tokens = match member(&pairs, "max_output_tokens") {
        None => None,
        Some(v) => Some(
            v.as_int()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or("`max_output_tokens` must be a non-negative integer when present")?,
        ),
    };
    let temperature = match member(&pairs, "temperature") {
        None => None,
        Some(v) => Some(v.as_float().ok_or("`temperature` must be a number when present")? as f32),
    };
    let raw = member(&pairs, "messages").ok_or("`messages` is required")?;
    let raw = raw.items().filter(|_| matches!(raw.type_name(), "list" | "tuple")).ok_or("`messages` must be a list")?;
    if raw.is_empty() {
        return Err("`messages` must contain at least one entry".to_string());
    }
    let mut messages = Vec::with_capacity(raw.len());
    for (i, item) in raw.into_iter().enumerate() {
        let m = item.pairs().filter(|_| item.type_name() == "dict").ok_or(format!("`messages[{i}]` must be a dict"))?;
        let field = |name: &str| -> Result<String, String> {
            let v = member(&m, name).ok_or(format!("`messages[{i}].{name}` is required"))?;
            v.as_str().map(str::to_string).ok_or(format!("`messages[{i}].{name}` must be a string"))
        };
        messages.push(llm::Message { role: field("role")?, content: field("content")? });
    }
    Ok(llm::CompletionRequest { connector, system, messages, model, max_output_tokens, temperature })
}

/// `llm.complete(request)`: validate, then one bounded host call. The one parameter is given
/// positionally or as `req` (the WIT name); an extra positional, an unknown keyword or both
/// forms at once is `invalid-input`.
fn complete(args: &CallArgs) -> ExtFunctionResult {
    let arg = if args.args().len() > 1 || args.kwargs().any(|(k, _)| k.as_str() != Some("req")) {
        Err("`llm.complete` takes one dict argument".to_string())
    } else {
        arg_or_kw(args, 0, "req")
    };
    let request = match arg.and_then(read_completion_request) {
        Ok(r) => r,
        Err(detail) => return ExtFunctionResult::Error(host_exc("invalid-input", &detail)),
    };
    match llm::complete(&request) {
        Ok(c) => ExtFunctionResult::Return(completion_to_monty(c)),
        Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
    }
}

/// A binary value (ADR-0126) as the script sees it: `None` is `None`; a content type that
/// starts with the host-error tag is the host's refusal, raised with its code and detail;
/// anything else is the named tuple `BinaryValue(content_type, data)`.
fn binary_result(v: Option<(String, Vec<u8>)>) -> ExtFunctionResult {
    let Some((content_type, data)) = v else {
        return ExtFunctionResult::Return(MontyObject::none());
    };
    if let Some(rest) = content_type.strip_prefix(HOST_ERR_TAG) {
        let (code, detail) = rest.split_once('\u{1}').unwrap_or((rest, ""));
        return ExtFunctionResult::Error(host_exc(code, detail));
    }
    ExtFunctionResult::Return(MontyObject::named_tuple(
        "BinaryValue",
        ["content_type", "data"],
        [MontyObject::string(content_type), MontyObject::bytes(data)],
    ))
}

/// A Python list of strings (for `caller.roles()` / `caller.scopes()`).
fn string_list(items: Vec<String>) -> MontyObject {
    MontyObject::list(items.into_iter().map(MontyObject::string))
}

/// An object-shape (ADR-0033) as a frozen dataclass with `.properties`,
/// `.children`, `.verbs` (each a list of strings) — so a Python verb can read
/// `obj.shape().properties` and a bare `return obj.shape()` JSON-serializes.
fn shape_to_monty(s: object::ObjectShape) -> MontyObject {
    MontyObject::class_instance(
        host_class("ObjShape", SHAPE_CLASS),
        MontyUuid::from_u128(SHAPE_INSTANCE),
        [
            (MontyObject::string("properties"), string_list(s.properties)),
            (MontyObject::string("children"), string_list(s.children)),
            (MontyObject::string("verbs"), string_list(s.verbs)),
        ],
    )
}

/// An id of its own for each instance of a result dataclass, so that no two alias.
fn fresh_id() -> MontyUuid {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0x100);
    MontyUuid::from_u128(u128::from(NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// Whether the text of `v`, as the host hands it over, is longer than a limit.
fn exceeds(v: &object::PropertyValue, max_bytes: Option<u64>) -> bool {
    let (object::PropertyValue::Text(text) | object::PropertyValue::Json(text)) = v;
    max_bytes.is_some_and(|max| text.len() as u64 > max)
}

/// The pairs as a dict. A value of more than `max_bytes` is dropped unparsed and its name kept in `too_large`.
fn pairs_to_dict(
    pairs: Vec<(String, object::PropertyValue)>,
    max_bytes: Option<u64>,
    too_large: &mut Vec<String>,
) -> Result<MontyObject, InvocationError> {
    let mut kept = Vec::with_capacity(pairs.len());
    for (name, v) in pairs {
        if exceeds(&v, max_bytes) {
            too_large.push(name);
            continue;
        }
        kept.push((MontyObject::string(name), pv_to_monty(v)?));
    }
    Ok(MontyObject::dict(kept))
}

/// `too_large`: each name once, in byte order.
fn too_large_to_monty(mut names: Vec<String>) -> MontyObject {
    names.sort_unstable();
    names.dedup();
    string_list(names)
}

/// What `max_bytes` limits in a page. `order_by` names the property that `order_value` is the value
/// of; without one it is the path.
struct RowLimit {
    max_bytes: u64,
    order_by: Option<String>,
}

#[cfg(test)]
fn query_page_to_monty(p: object::QueryPage) -> Result<MontyObject, InvocationError> {
    page_to_monty(p, None)
}

/// A `query` page (ADR-0071) as frozen dataclasses: `.objects` is a list of rows with
/// `.path`, `.properties` (a dict of the caller-readable values), `.order_value` and, under a
/// limit, `.too_large`; `.cursor` is None once the result set is exhausted, else a value to pass
/// straight back as `cursor=`.
fn page_to_monty(p: object::QueryPage, limit: Option<RowLimit>) -> Result<MontyObject, InvocationError> {
    let max_bytes = limit.as_ref().map(|l| l.max_bytes);
    let mut rows = Vec::with_capacity(p.objects.len());
    for row in p.objects {
        let mut too_large = Vec::new();
        let props = pairs_to_dict(row.properties, max_bytes, &mut too_large)?;
        let order_value = match limit.as_ref().and_then(|l| l.order_by.as_ref()) {
            Some(order_by) if exceeds(&row.order_value, max_bytes) => {
                too_large.push(order_by.clone());
                MontyObject::none()
            }
            _ => pv_to_monty(row.order_value)?,
        };
        let mut attrs = vec![
            (MontyObject::string("path"), MontyObject::string(row.path)),
            (MontyObject::string("properties"), props),
            (MontyObject::string("order_value"), order_value),
        ];
        if max_bytes.is_some() {
            attrs.push((MontyObject::string("too_large"), too_large_to_monty(too_large)));
        }
        rows.push(MontyObject::class_instance(host_class("QueryRow", QUERY_ROW_CLASS), fresh_id(), attrs));
    }
    let cursor = match p.cursor {
        Some(c) => MontyObject::class_instance(
            host_class("QueryCursor", QUERY_CURSOR_CLASS),
            fresh_id(),
            [
                (MontyObject::string("order_value"), MontyObject::string(c.order_value)),
                (MontyObject::string("path"), MontyObject::string(c.path)),
            ],
        ),
        None => MontyObject::none(),
    };
    Ok(MontyObject::class_instance(
        host_class("QueryPage", QUERY_PAGE_CLASS),
        fresh_id(),
        [(MontyObject::string("objects"), MontyObject::list(rows)), (MontyObject::string("cursor"), cursor)],
    ))
}

fn invalid_input(detail: impl AsRef<str>) -> ExtFunctionResult {
    ExtFunctionResult::Error(host_exc("invalid-input", detail.as_ref()))
}

/// The argument `name` as given, positionally at `index` or by keyword. Both forms at once is an
/// error, as in Python.
fn raw_arg<'a>(args: &'a CallArgs, index: usize, name: &str) -> Result<Option<ObjectRef<'a>>, String> {
    match (args.arg(index), args.kwarg(name)) {
        (Some(_), Some(_)) => Err(format!("`{name}` was given twice")),
        (a, k) => Ok(a.or(k)),
    }
}

/// `raw_arg` with a Python `None` read as absent.
fn arg_or_kw<'a>(args: &'a CallArgs, index: usize, name: &str) -> Result<Option<ObjectRef<'a>>, String> {
    Ok(raw_arg(args, index, name)?.filter(|v| !is_none(*v)))
}

/// Refuse an extra positional or a keyword outside `names`.
fn check_names(method: &str, args: &CallArgs, names: &[&str]) -> Result<(), String> {
    check_args(method, args, names, &[])
}

/// `check_names` for a method that also has parameters given by keyword only.
fn check_args(method: &str, args: &CallArgs, names: &[&str], keyword_only: &[&str]) -> Result<(), String> {
    let known = |n: &str| names.contains(&n) || keyword_only.contains(&n);
    if args.args().len() > names.len() || args.kwargs().any(|(k, _)| !k.as_str().is_some_and(known)) {
        return Err(format!("`{method}` takes {}", [names, keyword_only].concat().join(", ")));
    }
    Ok(())
}

/// The keyword of the size limit of a read (ADR-0240).
const MAX_BYTES: &str = "max_bytes";

/// `max_bytes`, an int of at least 1 or left out. `None` and a bool are refused: a limit the script
/// asked for is never dropped.
fn max_bytes_arg(method: &str, args: &CallArgs) -> Result<Option<u64>, String> {
    let Some(v) = args.kwarg(MAX_BYTES) else {
        return Ok(None);
    };
    let n = match unstable::node(v) {
        MontyNode::Int(i) => u64::try_from(*i).ok(),
        // Bounded first, as in `limit_arg`. A larger positive int is a limit that no value exceeds.
        MontyNode::BigInt(i) if i.bits() <= 64 => i.to_string().parse().ok(),
        MontyNode::BigInt(i) => (*i > Default::default()).then_some(u64::MAX),
        _ => None,
    };
    n.filter(|n| *n >= 1).map(Some).ok_or_else(|| format!("`{method}`: `{MAX_BYTES}` must be an integer of at least 1"))
}

/// The value of the string-keyed attribute or dict entry `name` of a dataclass or dict.
fn attr_member<'a>(o: ObjectRef<'a>, name: &str) -> Option<ObjectRef<'a>> {
    o.pairs()?.into_iter().find(|(k, _)| k.as_str() == Some(name)).map(|(_, v)| v)
}

fn str_member(o: ObjectRef<'_>, name: &str, what: &str) -> Result<String, String> {
    attr_member(o, name)
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| format!("{what} needs a string `{name}`"))
}

/// The `obj.query(...)` arguments, read into the WIT tuple. Every one is optional and
/// defaults to the WIT default (whole store, path order, ascending, no predicate, the
/// host cap, first page). A malformed one is `invalid-input` here; the JS runner raises an untagged conversion
/// error (`script-error`). Both reach the caller as 422.
type QueryArgs = (String, Option<String>, bool, Option<(String, String)>, u32, Option<object::QueryCursor>);

const QUERY_NAMES: [&str; 6] = ["prefix", "order_by", "descending", "predicate", "limit", "cursor"];
const QUERY_SELECT_NAMES: [&str; 7] =
    ["prefix", "properties", "order_by", "descending", "predicate", "limit", "cursor"];

fn read_query_args(method: &str, args: &CallArgs, names: &[&str]) -> Result<QueryArgs, String> {
    if args.args().len() > names.len() {
        return Err(format!("{method} takes at most {} arguments", names.len()));
    }
    for (k, _) in args.kwargs() {
        if !k.as_str().is_some_and(|n| n == MAX_BYTES || names.contains(&n)) {
            return Err(format!("{method} got an unexpected keyword argument"));
        }
    }
    let arg = |name: &str| match names.iter().position(|n| *n == name) {
        Some(i) => arg_or_kw(args, i, name),
        None => Ok(None),
    };
    let text = |name: &str| -> Result<Option<String>, String> {
        match arg(name)? {
            None => Ok(None),
            Some(v) => v.as_str().map(|s| Some(s.to_string())).ok_or_else(|| format!("`{name}` must be a string")),
        }
    };
    let prefix = text("prefix")?.unwrap_or_default();
    let order_by = text("order_by")?;
    let descending = match arg("descending")? {
        None => false,
        Some(v) => v.as_bool().ok_or("`descending` must be a bool")?,
    };
    let predicate = match arg("predicate")? {
        None => None,
        Some(p) => Some((str_member(p, "key", "`predicate`")?, str_member(p, "value", "`predicate`")?)),
    };
    let limit = match arg("limit")? {
        None => 0,
        Some(v) => v.as_int().and_then(|n| u32::try_from(n).ok()).ok_or("`limit` must be a non-negative integer")?,
    };
    // The cursor is OPAQUE by contract: a verb threads back what it was handed. The host seals
    // it; one it did not issue for this exact query and caller fails with `invalid-input`.
    let cursor = match arg("cursor")? {
        None => None,
        Some(c) => Some(object::QueryCursor {
            order_value: str_member(c, "order_value", "`cursor`")?,
            path: str_member(c, "path", "`cursor`")?,
        }),
    };
    Ok((prefix, order_by, descending, predicate, limit, cursor))
}

fn query_call(args: &CallArgs) -> ExtFunctionResult {
    let read = || Ok::<_, String>((read_query_args("query", args, &QUERY_NAMES)?, max_bytes_arg("query", args)?));
    match read() {
        Ok(((prefix, order_by, descending, predicate, limit, cursor), max_bytes)) => {
            let predicate = predicate.as_ref().map(|(k, v)| (k.as_str(), v.as_str()));
            let page = object::query(&prefix, order_by.as_deref(), descending, predicate, limit, cursor.as_ref());
            conv_result(page_to_monty(page, max_bytes.map(|max_bytes| RowLimit { max_bytes, order_by })))
        }
        Err(m) => invalid_input(m),
    }
}

/// One past the host's limit on `query_select`'s names: it refuses that list, and the runner holds no more of a longer one.
const PROPERTY_NAMES_READ_MAX: usize = 1025;

/// `query_select`'s `properties`: a list or tuple of str, which may be empty.
fn property_names(v: ObjectRef<'_>) -> Result<Vec<String>, String> {
    let bad = || "`properties` must be a list or tuple of str".to_string();
    str_list(v, PROPERTY_NAMES_READ_MAX).ok_or_else(bad)
}

/// A list or tuple of str, of which at most `max` are read.
fn str_list(v: ObjectRef<'_>, max: usize) -> Option<Vec<String>> {
    if !matches!(unstable::node(v), MontyNode::List(_) | MontyNode::Tuple(_)) {
        return None;
    }
    v.items()?.into_iter().take(max).map(|i| i.as_str().map(str::to_string)).collect()
}

/// One past the host's limit on `get_many_at`'s names, as `PROPERTY_NAMES_READ_MAX` is for `query_select`.
const GET_MANY_NAMES_READ_MAX: usize = 2049;

/// `obj.get_many_at(path, names)`: a dict with one key for each pair the host answers, in its order.
/// With `max_bytes`, a `ManyProperties` of that dict and `too_large`.
fn get_many_at_call(args: &CallArgs) -> ExtFunctionResult {
    let read = || -> Result<_, String> {
        check_args("get_many_at", args, &["path", "names"], &[MAX_BYTES])?;
        let max_bytes = max_bytes_arg("get_many_at", args)?;
        let path = required_str(args, 0, "path")?;
        let names = arg_or_kw(args, 1, "names")?.ok_or("`names` is required")?;
        let names = str_list(names, GET_MANY_NAMES_READ_MAX).ok_or("`names` must be a list or tuple of str")?;
        Ok((path, names, max_bytes))
    };
    match read() {
        Ok((path, names, max_bytes)) => {
            let mut too_large = Vec::new();
            let properties = pairs_to_dict(object::get_many_at(&path, &names), max_bytes, &mut too_large);
            conv_result(properties.map(|properties| match max_bytes {
                Some(_) => MontyObject::class_instance(
                    host_class("ManyProperties", MANY_PROPERTIES_CLASS),
                    fresh_id(),
                    [
                        (MontyObject::string("properties"), properties),
                        (MontyObject::string("too_large"), too_large_to_monty(too_large)),
                    ],
                ),
                None => properties,
            }))
        }
        Err(m) => invalid_input(m),
    }
}

/// `query`'s arguments with `prefix` and `properties` required. A `prefix` of `None` is the whole store, as in `query`.
fn read_query_select_args(args: &CallArgs) -> Result<(QueryArgs, Vec<String>), String> {
    let query = read_query_args("query_select", args, &QUERY_SELECT_NAMES)?;
    raw_arg(args, 0, "prefix")?.ok_or("`prefix` is required")?;
    let properties = arg_or_kw(args, 1, "properties")?.ok_or("`properties` is required")?;
    Ok((query, property_names(properties)?))
}

fn query_select_call(args: &CallArgs) -> ExtFunctionResult {
    let read = || Ok::<_, String>((read_query_select_args(args)?, max_bytes_arg("query_select", args)?));
    match read() {
        Ok((((prefix, order_by, descending, predicate, limit, cursor), properties), max_bytes)) => {
            let predicate = predicate.as_ref().map(|(k, v)| (k.as_str(), v.as_str()));
            let by = order_by.as_deref();
            let page = object::query_select(&prefix, by, descending, predicate, limit, cursor.as_ref(), &properties);
            conv_result(page_to_monty(page, max_bytes.map(|max_bytes| RowLimit { max_bytes, order_by })))
        }
        Err(m) => invalid_input(m),
    }
}

/// An optional limit of `compose_limited`: a non-negative int no larger than `max`. A bool or a
/// float is not one.
fn limit_arg(args: &CallArgs, index: usize, name: &str, max: u64) -> Result<Option<u64>, String> {
    let Some(v) = arg_or_kw(args, index, name)? else {
        return Ok(None);
    };
    let n = match unstable::node(v) {
        MontyNode::Int(i) => u64::try_from(*i).ok(),
        // Bounded first: the decimal conversion is quadratic in the digit count.
        MontyNode::BigInt(i) if i.bits() <= 64 => i.to_string().parse().ok(),
        _ => None,
    };
    n.filter(|n| *n <= max).map(Some).ok_or_else(|| format!("`{name}` must be an integer from 0 to {max}"))
}

/// `compose_limited(verb, input="", fuel=None, wall_ms=None)`. No limit, or a zero, is the host's
/// to refuse.
fn read_compose_limited(args: &CallArgs) -> Result<(String, String, compose::CallLimits), String> {
    check_names("compose_limited", args, &["verb", "input", "fuel", "wall_ms"])?;
    let verb = arg_or_kw(args, 0, "verb")?.ok_or("`verb` is required")?;
    let verb = verb.as_str().ok_or("`verb` must be a string")?.to_string();
    let input = match raw_arg(args, 1, "input")? {
        None => String::new(),
        Some(v) => v.as_str().ok_or("`input` must be a string")?.to_string(),
    };
    let fuel = limit_arg(args, 2, "fuel", u64::MAX)?;
    let wall_ms = limit_arg(args, 3, "wall_ms", u64::from(u32::MAX))?.map(|n| n as u32);
    Ok((verb, input, compose::CallLimits { fuel, wall_ms }))
}

fn compose_limited_call(args: &CallArgs) -> ExtFunctionResult {
    match read_compose_limited(args) {
        Ok((verb, input, limits)) => compose_result(compose::invoke_limited(&verb, input.as_bytes(), limits)),
        Err(m) => invalid_input(m),
    }
}

/// A string parameter that must be given and may not be None.
fn required_str(args: &CallArgs, index: usize, name: &str) -> Result<String, String> {
    let v = raw_arg(args, index, name)?.filter(|v| !is_none(*v)).ok_or_else(|| format!("`{name}` is required"))?;
    v.as_str().map(str::to_string).ok_or_else(|| format!("`{name}` must be a string"))
}

/// The arguments of `obj.set`, `set_at`, `set_at_if`, `update_at` and `update_at_if`, each given
/// positionally or by keyword. The string parameters are strict; `value` is any non-None Python
/// value; `expected` None or left out means the property is absent. A bad one is `invalid-input`
/// (the host is never called).
fn write_args(
    method: &str,
    args: &CallArgs,
    names: &[&str],
) -> Result<(Vec<String>, object::PropertyValue, Option<object::PropertyValue>), String> {
    check_names(method, args, names)?;
    let get = |i: usize| raw_arg(args, i, names[i]);
    let n_str = names.iter().position(|n| *n == "value").unwrap_or(0);
    let mut strs = Vec::with_capacity(n_str);
    for (i, n) in names.iter().enumerate().take(n_str) {
        strs.push(required_str(args, i, n)?);
    }
    let value = monty_to_pv(get(n_str)?.ok_or("`value` is required")?)?;
    let expected = match names.get(n_str + 1) {
        Some(_) => get(n_str + 1)?.filter(|v| !is_none(*v)).map(monty_to_pv).transpose()?,
        None => None,
    };
    Ok((strs, value, expected))
}

/// The `compare` of `update_at_if` and `remove_at_if`: a str, or None or left out for `name` itself.
fn compare_arg(args: &CallArgs, index: usize) -> Result<Option<String>, String> {
    let v = arg_or_kw(args, index, "compare")?;
    v.map(|v| v.as_str().map(str::to_string).ok_or_else(|| "`compare` must be a string".to_string())).transpose()
}

fn set_call(method: &str, args: &CallArgs) -> ExtFunctionResult {
    let names: &[&str] = match method {
        "set" => &["name", "value"],
        "set_at" | "update_at" => &["path", "name", "value"],
        "set_at_if" => &["path", "name", "value", "expected"],
        _ => &["path", "name", "value", "expected", "compare"],
    };
    // `compare` is refused above for every method that does not name it.
    match write_args(method, args, names).and_then(|w| Ok((w, compare_arg(args, 4)?))) {
        Ok(((s, v, e), compare)) => unit_result(match method {
            "set" => object::set(&s[0], &v),
            "set_at" => object::set_at(&s[0], &s[1], &v),
            "set_at_if" => object::set_at_if(&s[0], &s[1], &v, e.as_ref()),
            "update_at" => object::update_at(&s[0], &s[1], &v),
            _ => object::update_at_if(&s[0], &s[1], &v, e.as_ref(), compare.as_deref()),
        }),
        Err(m) => invalid_input(m),
    }
}

/// `obj.remove_at_if(path, name, expected=None, compare=None)`: the arguments of `update_at_if` without a value.
fn remove_at_if_call(args: &CallArgs) -> ExtFunctionResult {
    let read = || -> Result<_, String> {
        check_names("remove_at_if", args, &["path", "name", "expected", "compare"])?;
        let path = required_str(args, 0, "path")?;
        let name = required_str(args, 1, "name")?;
        let expected = raw_arg(args, 2, "expected")?.filter(|v| !is_none(*v)).map(monty_to_pv).transpose()?;
        Ok((path, name, expected, compare_arg(args, 3)?))
    };
    match read() {
        Ok((path, name, expected, compare)) => {
            unit_result(object::remove_at_if(&path, &name, expected.as_ref(), compare.as_deref()))
        }
        Err(m) => invalid_input(m),
    }
}

/// Strict positional reader for the object, identity, compose and publish calls: exactly the
/// named string parameters, each given positionally or by keyword. The first `required` are
/// mandatory; the rest may be left out (`None` in the result). A missing required one, a
/// non-string (Python `None` included, for an optional one too), an extra positional or an
/// unknown keyword is `invalid-input`. An empty `names` is a method that takes no arguments.
fn strict_strs_opt<const N: usize>(
    method: &str,
    args: &CallArgs,
    names: [&str; N],
    required: usize,
) -> Result<[Option<String>; N], String> {
    let takes = || {
        if N == 0 {
            format!("`{method}` takes no arguments")
        } else {
            format!("`{method}` takes {}", names.join(", "))
        }
    };
    if args.args().len() > N || args.kwargs().any(|(k, _)| !k.as_str().is_some_and(|n| names.contains(&n))) {
        return Err(takes());
    }
    let mut out: [Option<String>; N] = std::array::from_fn(|_| None);
    for (i, n) in names.iter().enumerate() {
        let v = match (args.arg(i), args.kwarg(n)) {
            (Some(_), Some(_)) => return Err(format!("`{n}` was given twice")),
            (a, k) => a.or(k),
        };
        out[i] = match v {
            None if i < required => return Err(format!("`{n}` is required")),
            None => None,
            Some(v) if is_none(v) && i < required => return Err(format!("`{n}` is required")),
            Some(v) => Some(v.as_str().map(str::to_string).ok_or_else(|| format!("`{n}` must be a string"))?),
        };
    }
    Ok(out)
}

/// `strict_strs_opt` with every parameter required.
fn strict_strs<const N: usize>(method: &str, args: &CallArgs, names: [&str; N]) -> Result<[String; N], String> {
    let got = strict_strs_opt(method, args, names, N)?;
    Ok(got.map(Option::unwrap_or_default))
}

/// Read the named string parameters of `method` strictly, then run `f` (which makes the host import).
/// A bad argument is `invalid-input` and `f` is never called.
fn with_strs<const N: usize>(
    method: &str,
    args: &CallArgs,
    names: [&str; N],
    f: impl FnOnce([String; N]) -> ExtFunctionResult,
) -> ExtFunctionResult {
    match strict_strs(method, args, names) {
        Ok(v) => f(v),
        Err(m) => invalid_input(m),
    }
}

/// `with_strs` for calls whose trailing parameters are optional (the first `required` are
/// mandatory); a left-out optional one reaches `f` as `""`.
fn with_strs_opt<const N: usize>(
    method: &str,
    args: &CallArgs,
    names: [&str; N],
    required: usize,
    f: impl FnOnce([String; N]) -> ExtFunctionResult,
) -> ExtFunctionResult {
    match strict_strs_opt(method, args, names, required) {
        Ok(v) => f(v.map(Option::unwrap_or_default)),
        Err(m) => invalid_input(m),
    }
}

/// A host `result<_, invocation-error>` with no value, as the script sees it.
fn unit_result(r: Result<(), InvocationError>) -> ExtFunctionResult {
    match r {
        Ok(()) => ExtFunctionResult::Return(MontyObject::none()),
        Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
    }
}

fn compose_result(r: Result<Vec<u8>, InvocationError>) -> ExtFunctionResult {
    match r {
        Ok(out) => ExtFunctionResult::Return(MontyObject::string(String::from_utf8_lossy(&out).into_owned())),
        Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
    }
}

fn ret(v: MontyObject) -> ExtFunctionResult {
    ExtFunctionResult::Return(v)
}

/// Top-level external function names the host resolves as callables.
const EXTERNALS: &[&str] = &["log", "api_root", "compose", "compose_limited", "publish", "publish_ephemeral"];

/// Resolve one external/method call to its `ExtFunctionResult`. `receiver` is the instance id
/// of a method call's receiver, `None` for a bare function call. An `obj.*` method states
/// "obj instance only" with `on(OBJ_INSTANCE)` in its guard, a `caller.*` method
/// with `on(CALLER_INSTANCE)`; its arguments are read with `with_strs`.
fn dispatch(function_name: &str, args: &CallArgs, receiver: Option<MontyUuid>) -> ExtFunctionResult {
    let a = |i: usize| args.arg(i);
    let on = |instance: u128| receiver == Some(MontyUuid::from_u128(instance));
    let bare = receiver.is_none();
    match function_name {
        // log(message) → host.log
        "log" if bare => {
            log(LogLevel::Info, &as_text(a(0)));
            ExtFunctionResult::Return(MontyObject::none())
        }
        // api_root() → host.api-root
        "api_root" if bare => with_strs(function_name, args, [], |[]| ret(MontyObject::string(api_root()))),
        // compose(verb, input?) → compose.invoke; str in / str out; throws on error.
        "compose" if bare => with_strs_opt(function_name, args, ["verb", "input"], 1, |[v, i]| {
            compose_result(compose::invoke(&v, i.as_bytes()))
        }),
        // compose_limited(verb, input?, fuel?, wall_ms?) → compose.invoke-limited (feature composition-limits).
        "compose_limited" if bare => compose_limited_call(args),
        // publish(topic, name, data?) → event.publish (ADR-0030); gated by the
        // event grant. Throws on a denied/invalid publish.
        "publish" if bare => with_strs_opt(function_name, args, ["topic", "name", "data"], 2, |[t, n, d]| {
            unit_result(event::publish(&t, &n, &d))
        }),
        // publish_ephemeral(topic, name, data?) → event.publish-ephemeral (feature ephemeral-events).
        "publish_ephemeral" if bare => with_strs_opt(function_name, args, ["topic", "name", "data"], 2, |[t, n, d]| {
            unit_result(event::publish_ephemeral(&t, &n, &d))
        }),
        // obj.get(name) / obj.get_at(path, name) / obj.set(name, value)
        "get" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["name"], |[n]| conv_result(opt_pv_to_obj(object::get(&n))))
        }
        "get_at" if on(OBJ_INSTANCE) => with_strs(function_name, args, ["path", "name"], |[p, n]| {
            conv_result(opt_pv_to_obj(object::get_at(&p, &n)))
        }),
        // obj.get_many_at(...): several properties of one object in one call (feature object-get-many).
        "get_many_at" if on(OBJ_INSTANCE) => get_many_at_call(args),
        "get_bytes" if on(OBJ_INSTANCE) => with_strs(function_name, args, [], |[]| binary_result(object::get_bytes())),
        "get_bytes_at" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["path"], |[p]| binary_result(object::get_bytes_at(&p)))
        }
        "set" if on(OBJ_INSTANCE) => set_call(function_name, args),
        // obj.remove(name) / obj.remove_at(path, name): remove a data property (feature object-remove).
        "remove" if on(OBJ_INSTANCE) => with_strs(function_name, args, ["name"], |[n]| unit_result(object::remove(&n))),
        "remove_at" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["path", "name"], |[p, n]| unit_result(object::remove_at(&p, &n)))
        }
        // obj.remove_at_if(...): remove_at with the comparison of update_at_if (feature object-remove-if).
        "remove_at_if" if on(OBJ_INSTANCE) => remove_at_if_call(args),
        // obj.delete() / obj.delete_at(path): delete the object (feature object-delete); obj.remove_bytes() /
        // obj.remove_bytes_at(path): remove its binary value only.
        "delete" if on(OBJ_INSTANCE) => with_strs(function_name, args, [], |[]| unit_result(object::delete())),
        "delete_at" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["path"], |[p]| unit_result(object::delete_at(&p)))
        }
        "remove_bytes" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, [], |[]| unit_result(object::remove_bytes()))
        }
        "remove_bytes_at" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["path"], |[p]| unit_result(object::remove_bytes_at(&p)))
        }
        // obj.set_subject(name) / obj.set_subject_at(path, name) (ADR-0173 D7).
        "set_subject" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["name"], |[n]| unit_result(object::set_subject(&n)))
        }
        "set_subject_at" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["path", "name"], |[p, n]| unit_result(object::set_subject_at(&p, &n)))
        }
        // ADR-0033: obj.set_at(path, name, value) / obj.shape() / obj.shape_at(path).
        "set_at" if on(OBJ_INSTANCE) => set_call(function_name, args),
        // obj.path() (ADR-0080) / obj.query(...) (ADR-0071) / obj.set_at_if(...) (ADR-0061).
        "path" if on(OBJ_INSTANCE) => with_strs(function_name, args, [], |[]| ret(opt_string_to_obj(object::path()))),
        "query" if on(OBJ_INSTANCE) => query_call(args),
        "set_at_if" if on(OBJ_INSTANCE) => set_call(function_name, args),
        // obj.update_at / obj.update_at_if: writes that never create (feature object-update).
        "update_at" if on(OBJ_INSTANCE) => set_call(function_name, args),
        "update_at_if" if on(OBJ_INSTANCE) => set_call(function_name, args),
        "query_select" if on(OBJ_INSTANCE) => query_select_call(args),
        "shape" if on(OBJ_INSTANCE) => with_strs(function_name, args, [], |[]| ret(shape_to_monty(object::shape()))),
        "shape_at" if on(OBJ_INSTANCE) => {
            with_strs(function_name, args, ["path"], |[p]| ret(shape_to_monty(object::shape_at(&p))))
        }
        // llm.complete(request) → llm.complete (ADR-0095 D3); gated by the verb's llm grant.
        "complete" if on(LLM_INSTANCE) => complete(args),
        // caller.subject() / .is_anonymous() / .roles() / .scopes() / .groups()
        // / .claim(name) → the ambient caller-identity interface (ADR-0027).
        "subject" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(opt_string_to_obj(identity::subject())))
        }
        "is_anonymous" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(MontyObject::bool(identity::is_anonymous())))
        }
        "roles" if on(CALLER_INSTANCE) => with_strs(function_name, args, [], |[]| ret(string_list(identity::roles()))),
        "scopes" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(string_list(identity::scopes())))
        }
        "groups" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(string_list(identity::groups())))
        }
        "claim" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, ["name"], |[n]| ret(opt_string_to_obj(identity::claim(&n))))
        }
        // caller.invoker() (ADR-0084): the host refuses a read it does not allow, as a trap the
        // guest cannot catch. caller.actor() (ADR-0109): ambient delegation actor.
        "invoker" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(opt_string_to_obj(identity::invoker())))
        }
        "actor" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(opt_string_to_obj(identity::actor())))
        }
        // caller.subject_kind() (ADR-0173 D6): "real" or "pairwise".
        "subject_kind" if on(CALLER_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(MontyObject::string(subject_kind_name())))
        }
        // request.method() / request.header(name) and response.set_status / set_header /
        // set_content_type (ADR-0161 D6): the host validates each call.
        "method" if on(REQUEST_INSTANCE) => {
            with_strs(function_name, args, [], |[]| ret(MontyObject::string(request::method())))
        }
        "header" if on(REQUEST_INSTANCE) => with_strs(function_name, args, ["name"], |[n]| match request::header(&n) {
            Ok(v) => ret(opt_string_to_obj(v)),
            Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
        }),
        // request.query(name) / request.query_all(name): the host checks the name against the verb's request_query.
        "query" if on(REQUEST_INSTANCE) => with_strs(function_name, args, ["name"], |[n]| match request::query(&n) {
            Ok(v) => ret(opt_string_to_obj(v)),
            Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
        }),
        "query_all" if on(REQUEST_INSTANCE) => {
            with_strs(function_name, args, ["name"], |[n]| match request::query_all(&n) {
                Ok(v) => ret(string_list(v)),
                Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
            })
        }
        "set_status" if on(RESPONSE_INSTANCE) => set_status_call(args),
        "set_header" if on(RESPONSE_INSTANCE) => {
            with_strs(function_name, args, ["name", "value"], |[n, v]| unit_result(response::set_header(&n, &v)))
        }
        "set_content_type" if on(RESPONSE_INSTANCE) => {
            with_strs(function_name, args, ["value"], |[v]| unit_result(response::set_content_type(&v)))
        }
        other if receiver.is_some() => ExtFunctionResult::Error(MontyException::new(
            ExcType::AttributeError,
            Some(format!("object has no attribute '{other}'")),
        )),
        other => ExtFunctionResult::Error(MontyException::new(
            ExcType::NameError,
            Some(format!("name '{other}' is not defined")),
        )),
    }
}

/// `response.set_status(status)`: one `int` in 0..=65535, positional or keyword. The host decides
/// whether the status is allowed for this verb.
fn set_status_call(args: &CallArgs) -> ExtFunctionResult {
    if args.args().len() > 1 || args.kwargs().any(|(k, _)| k.as_str() != Some("status")) {
        return invalid_input("`set_status` takes status");
    }
    let v = match arg_or_kw(args, 0, "status") {
        Ok(Some(v)) => v,
        Ok(None) => return invalid_input("`status` is required"),
        Err(m) => return invalid_input(m),
    };
    match unstable::node(v) {
        MontyNode::Int(i) => match u16::try_from(*i) {
            Ok(s) => unit_result(response::set_status(s)),
            Err(_) => invalid_input("`status` must be between 0 and 65535"),
        },
        _ => invalid_input("`status` must be an integer"),
    }
}

/// Coerce a Python return value to response bytes: a string passes through; bytes
/// pass through; None is an empty body; anything else (dict/list/int/float/bool)
/// is JSON-serialized. Mirrors the JS runner's `value_to_bytes` rules.
fn value_to_bytes(v: MontyObject) -> Result<Vec<u8>, InvocationError> {
    match unstable::root_node(&v) {
        MontyNode::None => Ok(Vec::new()),
        MontyNode::String(s) => Ok(s.clone().into_bytes()),
        MontyNode::Bytes(b) => Ok(b.clone()),
        _ => to_json(&v).map(String::into_bytes).map_err(|e| err("script-error", e)),
    }
}

/// The Python type D16 names for a returned value that is not a dict, with its article.
fn type_word(v: &MontyObject) -> &'static str {
    match unstable::root_node(v) {
        MontyNode::String(_) => "a str",
        MontyNode::Bytes(_) => "a bytes",
        MontyNode::Bool(_) => "a bool",
        MontyNode::Int(_) | MontyNode::BigInt(_) => "an int",
        MontyNode::Float(_) => "a float",
        MontyNode::List(_) => "a list",
        MontyNode::Tuple(_) => "a tuple",
        MontyNode::Set(_) => "a set",
        MontyNode::FrozenSet(_) => "a frozenset",
        _ => "an object",
    }
}

/// A script-chosen key is echoed in a detail only when it is a short token (the host's rule for
/// field names), so a huge or control-laden key cannot ride into the host's record of the refusal.
fn printable_key(name: &str) -> &str {
    let tchar = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if !name.is_empty() && name.len() <= 64 && name.bytes().all(tchar) {
        name
    } else {
        "(unprintable key)"
    }
}

fn bad_return(detail: impl Into<String>) -> InvocationError {
    err("invalid-verb-response", detail)
}

/// Apply what an HTTP verb's `handle` returned (ADR-0161 D16): `None` is `{}`, anything but a
/// dict is refused, and the keys are `status`, `headers` and `body`. Everything is checked
/// before the first setter runs; an absent member (or `None`) leaves earlier setter calls in
/// force, a returned one replaces them, and a refused setter ends the call with its own error.
fn finish_http(v: MontyObject) -> Result<Vec<u8>, InvocationError> {
    if matches!(unstable::root_node(&v), MontyNode::None) {
        return Ok(Vec::new());
    }
    let root = v.as_ref();
    let Some(pairs) = root.pairs().filter(|_| matches!(unstable::root_node(&v), MontyNode::Dict(_))) else {
        return Err(bad_return(format!("handle returned {}; return {{status, headers, body}}", type_word(&v))));
    };
    let (mut status, mut headers, mut body) = (None, None, None);
    for (k, val) in &pairs {
        match k.as_str() {
            Some("status") => status = Some(*val),
            Some("headers") => headers = Some(*val),
            Some("body") => body = Some(*val),
            Some(other) => {
                return Err(bad_return(format!(
                    "handle returned '{}'; its keys are status, headers, body",
                    printable_key(other)
                )))
            }
            None => return Err(bad_return("handle returned a non-string key; its keys are status, headers, body")),
        }
    }
    let status = match status.filter(|s| !is_none(*s)) {
        None => None,
        Some(s) => match unstable::node(s) {
            MontyNode::Int(i) => {
                Some(u16::try_from(*i).map_err(|_| bad_return("handle returned a status outside 0..=65535"))?)
            }
            MontyNode::BigInt(_) => return Err(bad_return("handle returned a status outside 0..=65535")),
            _ => return Err(bad_return("handle returned a status that is not an int")),
        },
    };
    let mut fields: Vec<(String, String)> = Vec::new();
    if let Some(h) = headers.filter(|h| !is_none(*h)) {
        let Some(hp) = h.pairs().filter(|_| matches!(unstable::node(h), MontyNode::Dict(_))) else {
            return Err(bad_return("handle returned headers that are not a dict of str to str"));
        };
        for (n, val) in hp {
            match (n.as_str(), val.as_str()) {
                (Some(n), Some(val)) => fields.push((n.to_string(), val.to_string())),
                _ => return Err(bad_return("handle returned headers that are not a dict of str to str")),
            }
        }
    }
    let body = match body {
        Some(b) => value_to_bytes(b.to_owned())?,
        None => Vec::new(),
    };
    if let Some(s) = status {
        response::set_status(s)?;
    }
    for (n, val) in &fields {
        if n.eq_ignore_ascii_case("content-type") {
            response::set_content_type(val)?;
        } else {
            response::set_header(n, val)?;
        }
    }
    Ok(body)
}

/// The HTTP-mode tail's `(used_handle, value)`: a `handle` return is applied, an `invoke` return
/// keeps its plain meaning (ADR-0161 D16).
fn finish_entry(v: MontyObject) -> Result<Vec<u8>, InvocationError> {
    let items = v.as_ref().items().unwrap_or_default();
    match items.as_slice() {
        [flag, value] => {
            let value = value.to_owned();
            coroutine_refusal(&value)?;
            if flag.as_bool() == Some(true) {
                finish_http(value)
            } else {
                value_to_bytes(value)
            }
        }
        _ => Err(err("internal", "malformed HTTP-mode result")),
    }
}

#[cfg(test)]
static RUN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Interpret `script` and call its `invoke(input)` with the request input.
/// monty's module implicitly returns the value of its final expression, so a
/// trailing `invoke(__restact_input)` makes `RunProgress::Complete` carry the
/// return value directly.
#[cfg(test)]
fn run(script: &[u8], input: &[u8]) -> Result<Vec<u8>, InvocationError> {
    run_in(script, input, false)
}

/// `run`, or for an HTTP verb (`http`, ADR-0161 D16) the script's `handle` when it defines one,
/// else `invoke`, with the return applied through `finish_http`.
fn run_in(script: &[u8], input: &[u8], http: bool) -> Result<Vec<u8>, InvocationError> {
    // monty's heap baseline is a process-wide static; a run starting on another test thread would reset it (restactd#2172).
    #[cfg(test)]
    let _one_run_at_a_time = RUN_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let user = String::from_utf8_lossy(script);
    let source = if http {
        format!(
            "{user}\ntry:\n    __restact_entry = handle\n    __restact_is_handle = True\nexcept NameError:\n    __restact_entry = invoke\n    __restact_is_handle = False\n(__restact_is_handle, __restact_entry(__restact_input))\n"
        )
    } else {
        format!("{user}\ninvoke(__restact_input)\n")
    };
    let input = String::from_utf8_lossy(input).into_owned();

    let runner = MontyRun::new(source, "verb", vec!["__restact_input".to_string()], CompileOptions::default())
        .map_err(|e| exc_to_err(&e))?
        .with_os_policy(os_policy());
    let mut progress =
        runner.start(vec![MontyObject::string(input)], limits(), PrintWriter::Stdout).map_err(|e| exc_to_err(&e))?;
    loop {
        match progress {
            RunProgress::Complete(v) => {
                return if http {
                    finish_entry(v)
                } else {
                    coroutine_refusal(&v)?;
                    value_to_bytes(v)
                };
            }
            RunProgress::NameLookup(lookup) => {
                // The globals answer only a bare name; `caller.obj` or `obj.caller` is an attribute
                // lookup on a host object and is undefined (an `AttributeError`).
                let result = if lookup.object_id().is_some() {
                    NameLookupResult::Undefined
                } else if lookup.name == "obj" {
                    NameLookupResult::Value(obj_dataclass())
                } else if lookup.name == "llm" {
                    NameLookupResult::Value(llm_dataclass())
                } else if lookup.name == "caller" {
                    NameLookupResult::Value(caller_dataclass())
                } else if lookup.name == "request" {
                    NameLookupResult::Value(request_dataclass())
                } else if lookup.name == "response" {
                    NameLookupResult::Value(response_dataclass())
                } else if EXTERNALS.contains(&lookup.name.as_str()) {
                    NameLookupResult::Value(MontyObject::function(lookup.name.clone(), None))
                } else {
                    NameLookupResult::Undefined
                };
                progress = lookup.resume(result, PrintWriter::Stdout).map_err(|e| exc_to_err(&e))?;
            }
            RunProgress::FunctionCall(call) => {
                let result = dispatch(&call.function_name, &call.args, call.object_id);
                progress = call.resume(result, PrintWriter::Stdout).map_err(|e| exc_to_err(&e))?;
            }
            // An import nobody serves is a missing module: answer it exactly as
            // monty's own standard runner does, so `try: import x` / `except
            // ImportError` works. This is the ONLY OS call the runner answers.
            RunProgress::OsCall(call) if matches!(call.function_call, OsFunctionCall::Import(_)) => {
                progress = call
                    .resume_with(PrintWriter::Stdout, |f| ExtFunctionResult::Error(f.on_no_handler()))
                    .map_err(|e| exc_to_err(&e))?;
            }
            // Every other OS call (filesystem, env, sleep, `os.urandom`, any later variant) is an
            // uncatchable abort; the clock and seed never arrive here (`os_policy`). Async is a fault too.
            RunProgress::OsCall(_) => return Err(err("script-error", "unsupported operation (os/filesystem)")),
            RunProgress::ResolveFutures(_) => return Err(err("script-error", "unsupported operation (async)")),
        }
    }
}

/// Parse-only syntax check (ADR-0025): `MontyRun::new` parses + bytecode-compiles
/// the source WITHOUT executing it (no salsa type-checker in the wasm build, so
/// this is deliberately syntax-only, like the JS tier). Returns an empty payload
/// on success, or a `syntax-error` the host maps to 422.
fn validate(script: &[u8]) -> Result<Vec<u8>, InvocationError> {
    let user = String::from_utf8_lossy(script).into_owned();
    if let Err(e) = MontyRun::new(user.clone(), "verb", Vec::new(), CompileOptions::default()) {
        return Err(err("syntax-error", e.to_string()));
    }
    // Parsed; deliberately not executed.
    match async_entry(&user) {
        Some(name) => Err(err(
            "syntax-error",
            format!("`async def {name}` is not an entry point: the host calls `{name}` directly, so it must be a plain def (drive coroutines with asyncio.run)"),
        )),
        None => Ok(Vec::new()),
    }
}

/// What the top-level statements of a script define, as far as the upload check needs.
#[derive(Default)]
struct TopLevel {
    /// The last top-level binding of `invoke` is an undecorated `async def`.
    async_invoke: bool,
    /// The last top-level binding of `handle` is an undecorated `async def`.
    async_handle: bool,
    /// Any top-level `def`, `async def` or assignment of `invoke`.
    binds_invoke: bool,
    /// Any top-level `def`, `async def` or assignment of `handle`.
    binds_handle: bool,
}

/// The entry point a final, undecorated top-level `async def` leaves unusable in every mode (restactd#2196). The check
/// cannot see the mode, so what it lets through is caught when the entry point returns ([`coroutine_refusal`]).
fn async_entry(src: &str) -> Option<&'static str> {
    let t = top_level(src);
    if t.async_invoke && (t.async_handle || !t.binds_handle) {
        Some("invoke")
    } else if t.async_handle && !t.binds_invoke {
        Some("handle")
    } else {
        None
    }
}

/// Scans source that parsed: a statement that starts at column 0 outside a string, a comment and any bracket is
/// top-level.
fn top_level(src: &str) -> TopLevel {
    let b = src.as_bytes();
    let mut t = TopLevel::default();
    let (mut i, mut line_start, mut depth, mut decorated) = (0, true, 0usize, false);
    while i < b.len() {
        if line_start && depth == 0 && !matches!(b[i], b'\n' | b'\r' | b' ' | b'\t' | b'#') {
            let s = &b[i..];
            if s[0] == b'@' {
                decorated = true;
            } else {
                if let Some(name) = def_name(s) {
                    let is_async = s.starts_with(b"async");
                    // The last top-level binding is the one the call sees.
                    if name == "invoke" {
                        t.binds_invoke = true;
                        t.async_invoke = is_async && !decorated;
                    } else {
                        t.binds_handle = true;
                        t.async_handle = is_async && !decorated;
                    }
                } else if assigns(s, b"invoke") {
                    t.binds_invoke = true;
                    t.async_invoke = false;
                } else if assigns(s, b"handle") {
                    t.binds_handle = true;
                    t.async_handle = false;
                }
                decorated = false;
            }
        }
        line_start = false;
        match b[i] {
            b'\n' => {
                line_start = true;
                i += 1;
            }
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            // A line continuation, or an escape outside a string: the next line does not start a statement.
            b'\\' => i += 2,
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            q @ (b'\'' | b'"') => i = string_end(b, i, q),
            _ => i += 1,
        }
    }
    t
}

/// The index just past the string literal whose opening quote `q` is at `start`; a backslash always takes the next byte
/// with it, in raw strings too, so an escaped quote never ends one.
fn string_end(b: &[u8], start: usize, q: u8) -> usize {
    let triple = b[start..].starts_with(&[q, q, q]);
    let mut i = start + if triple { 3 } else { 1 };
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == q && (!triple || b[i..].starts_with(&[q, q, q])) => return i + if triple { 3 } else { 1 },
            b'\n' if !triple => return i,
            _ => i += 1,
        }
    }
    b.len()
}

/// The count of spaces and tabs `s` starts with.
fn blanks(s: &[u8]) -> usize {
    s.iter().take_while(|c| matches!(c, b' ' | b'\t')).count()
}

/// `invoke` or `handle` when `s` starts `def NAME(` or `async def NAME(`, with any spaces or tabs between the words.
fn def_name(s: &[u8]) -> Option<&'static str> {
    let s = match s.strip_prefix(b"async") {
        Some(rest) if blanks(rest) > 0 => &rest[blanks(rest)..],
        _ => s,
    };
    let rest = s.strip_prefix(b"def")?;
    let n = blanks(rest);
    if n == 0 {
        return None;
    }
    let rest = &rest[n..];
    ["invoke", "handle"]
        .into_iter()
        .find(|name| rest.strip_prefix(name.as_bytes()).is_some_and(|after| after.get(blanks(after)) == Some(&b'(')))
}

/// Whether `s` starts an assignment to `name` (`name =` or `name: T =`), not a comparison.
fn assigns(s: &[u8], name: &[u8]) -> bool {
    let Some(rest) = s.strip_prefix(name) else { return false };
    let rest = &rest[blanks(rest)..];
    match rest.first() {
        Some(b'=') => rest.get(1) != Some(&b'='),
        Some(b':') => true,
        _ => false,
    }
}

/// A call whose entry point returned a coroutine (or an `asyncio.gather` of them) is a script fault, not a `$repr`
/// result (restactd#2196).
fn coroutine_refusal(v: &MontyObject) -> Result<(), InvocationError> {
    match unstable::root_node(v) {
        MontyNode::Repr(t) if t.starts_with("<coroutine object ") || t.starts_with("<gather(") => Err(err(
            "script-error",
            "the entry point returned a coroutine: invoke and handle must be plain def functions (drive coroutines with asyncio.run)",
        )),
        _ => Ok(()),
    }
}

impl Guest for Component {
    fn invoke(payload: Payload) -> Result<Payload, InvocationError> {
        let (mode, script, input) = parse_frame(&payload).map_err(|m| err("internal", m))?;
        match mode {
            // ADR-0161 D16: an HTTP verb's run (mode 0x03) is a run.
            FRAME_RUN | FRAME_HTTP => run_in(script, input, mode == FRAME_HTTP),
            FRAME_VALIDATE => validate(script),
            _ => Err(err("internal", "unknown script frame mode")),
        }
    }
}

bindings::export!(Component with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::test_host::{call, take_calls, Call};
    use super::{check_pv, parse_frame, run, validate, MontyObject, EXTERNALS, FRAME_RUN, FRAME_VALIDATE};

    /// Run `call` as the body of a script that swallows nothing, and return what the host double
    /// recorded. A valid call returns normally.
    fn recorded(label: &str, call: &str) -> Vec<Call> {
        take_calls();
        let script = format!("def invoke(i):\n    {call}\n    return 'ok'\n");
        let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{label}: {e:?}"));
        assert_eq!(String::from_utf8(out).unwrap(), "ok", "{label}");
        take_calls()
    }

    /// Build a frame exactly as the host's `frame()` does, for round-trip tests.
    fn frame(mode: u8, script: &[u8], input: &[u8]) -> Vec<u8> {
        let mut f = Vec::with_capacity(7 + script.len() + input.len());
        f.extend_from_slice(&[0x52, 0x41, mode]);
        f.extend_from_slice(&(script.len() as u32).to_le_bytes());
        f.extend_from_slice(script);
        f.extend_from_slice(input);
        f
    }

    #[test]
    fn frame_parsing_modes_and_runner_tag_forgery() {
        // #1088: a payload the host would never build is a host fault, so the runner answers
        // `internal` (the detail keeps saying which part failed), never a runner-private code.
        // A frame in HTTP mode (0x03) runs `invoke(input)` like a plain run. The runner reads no
        // `handle`, so the mode is accepted and behaves as a run.
        // Only 0x01, 0x02 and 0x03 are modes; the next byte stays refused.
        use super::{Component, Guest};

        // Roundtrip valid frames.
        let run_f = frame(FRAME_RUN, b"code", b"in");
        let (mode, script, input) = parse_frame(&run_f).unwrap();
        assert_eq!((mode, script, input), (FRAME_RUN, b"code".as_slice(), b"in".as_slice()));

        let val_f = frame(FRAME_VALIDATE, b"code", b"");
        let (mode, script, input) = parse_frame(&val_f).unwrap();
        assert_eq!(mode, FRAME_VALIDATE);
        assert_eq!(script, b"code");
        assert!(input.is_empty());

        let empty_f = frame(FRAME_RUN, b"", b"");
        let (_, script, input) = parse_frame(&empty_f).unwrap();
        assert!(script.is_empty() && input.is_empty());

        // `parse_frame` fails closed on bad input.
        let mut oob = vec![0x52, 0x41, FRAME_RUN];
        oob.extend_from_slice(&100u32.to_le_bytes());
        oob.extend_from_slice(b"short");
        for (label, raw) in [
            ("empty", b"".as_slice()),
            ("6 bytes", b"RA\x01\x00\x00\x00".as_slice()),
            ("wrong magic", b"XX\x01\x00\x00\x00\x00".as_slice()),
            ("length oob", oob.as_slice()),
        ] {
            assert!(parse_frame(raw).is_err(), "parse_frame must fail on {label}");
        }

        // #1088: malformed frames answer `internal`, never a runner-private code.
        let bad_frames: [(&str, Vec<u8>); 4] = [
            ("empty", Vec::new()),
            ("wrong magic", b"XX\x01\x00\x00\x00\x00".to_vec()),
            ("length out of bounds", oob),
            ("unknown mode", frame(0x7f, b"code", b"")),
        ];
        for (label, payload) in bad_frames {
            let e = <Component as Guest>::invoke(payload).expect_err(label);
            assert_eq!(e.code, "internal", "{label}");
            assert!(!e.message.is_empty(), "{label}: the message names the fault");
        }

        // Mode 0x04 is still unknown; mode 0x03 runs `invoke` like 0x01 when no `handle` exists.
        let e = <Component as Guest>::invoke(frame(0x04, b"def invoke(i):\n    return 1\n", b""))
            .expect_err("0x04 is no mode");
        assert_eq!(e.code, "internal");
        assert!(e.message.contains("unknown script frame mode"), "{}", e.message);

        let script = b"def invoke(i):\n    return 'A' + i\n";
        let plain = <Component as Guest>::invoke(frame(0x01, script, b"x")).expect("mode 0x01 runs");
        let http = <Component as Guest>::invoke(frame(0x03, script, b"x"))
            .unwrap_or_else(|e| panic!("mode 0x03 must run invoke: {}: {}", e.code, e.message));
        assert_eq!(http, plain, "0x03 answers what 0x01 answers");
        assert!(String::from_utf8_lossy(&http).contains('A'), "control: the script ran");

        // ADR-0147: hand-built host-error tag for a runner-minted code is refused as forgery.
        // A script that types the host-error tag for a runner-minted code is refused, so only the
        // runner itself can raise one (ADR-0147).
        for code in ["cpu-budget", "invalid-verb-response"] {
            let script =
                format!("def invoke(i):\n    raise RuntimeError('\\x01restact-host-error\\x01{code}\\x01x')\n");
            let e = run(script.as_bytes(), b"").expect_err("a forged tag is an error");
            assert_eq!(e.code, "invalid-input", "{code}: {}", e.message);
            assert!(e.message.contains(code) && e.message.contains("only the host may raise"), "{}", e.message);
        }
    }

    /// The tag is `U+0001 restact-host-error U+0001 <code> U+0001 <message>`: without the last U+0001 it is a plain raise.
    #[test]
    fn a_host_error_tag_with_no_closing_delimiter_is_a_script_error() {
        for code in ["conflict", "", "script-error", "memory-limit"] {
            let script = format!("def invoke(i):\n    raise RuntimeError('\\x01restact-host-error\\x01{code}')\n");
            let e = run(script.as_bytes(), b"").expect_err("a raise");
            assert_eq!(e.code, "script-error", "{code:?}: {}", e.message);
        }
        let closed = b"def invoke(i):\n    raise RuntimeError('\\x01restact-host-error\\x01conflict\\x01')\n";
        let e = run(closed, b"").expect_err("a raise");
        assert_eq!((e.code.as_str(), e.message.as_str()), ("conflict", ""), "control: an empty message is a message");
    }

    #[test]
    fn a_script_error_tag_is_refused_when_typed_and_kept_when_minted() {
        let forged = b"def invoke(i):\n    raise RuntimeError('\\x01restact-host-error\\x01script-error\\x01x')\n";
        let e = run(forged, b"").expect_err("a forged tag is an error");
        assert_eq!(e.code, "invalid-input", "{}", e.message);
        assert_eq!(e.message, "the verb raised 'script-error', a code only the host may raise: x");

        let e = run(b"def invoke(i):\n    raise ValueError('boom')\n", b"").expect_err("a plain raise");
        assert_eq!(e.code, "script-error", "{}", e.message);
        assert!(e.message.contains("boom"), "{}", e.message);

        // A callee that really ended `script-error`, uncaught or raised again, keeps the code.
        super::test_host::set_error("script-error", "callee boom");
        for script in [
            "def invoke(i):\n    return compose('a:b', '')\n",
            "def invoke(i):\n    try:\n        compose('a:b', '')\n    except RuntimeError as e:\n        raise e\n",
        ] {
            let e = run(script.as_bytes(), b"").expect_err(script);
            assert_eq!((e.code.as_str(), e.message.as_str()), ("script-error", "callee boom"), "{script}");
        }
    }

    /// restact#198, #382, #558, #752: external names, verb-visible builtins/globals, dispatch
    /// method names, receiver guards, and editor stub documentation are pinned together.
    #[test]
    fn verb_surface_dispatch_guards_and_stubs_are_pinned() {
        // restact#198: the names a Python verb can resolve are exactly the externals plus the
        // `obj`/`caller` dataclasses (see `run`'s NameLookup arm). Adding one is a TCB change.
        let mut externals = EXTERNALS.to_vec();
        externals.sort_unstable();
        assert_eq!(externals, ["api_root", "compose", "compose_limited", "log", "publish", "publish_ephemeral"]);
        // restact#558: `llm` resolves as a global, like `obj` and `caller`.
        assert_eq!(run(b"def invoke(i):\n    x = llm\n    return 'ok'\n", b"").unwrap(), b"ok");

        // restact#382: the names a Python verb can resolve, as a whole. `EXTERNALS` above is checked
        // against itself; this probes the real set from the outside. monty's builtins module is
        // private, so each CPython builtin name (and a few likely extras) is run through the runner
        // and the ones that resolve without a `NameError` are pinned exactly. A monty bump that adds
        // or drops a name fails here, and the reviewer then decides whether the new name is safe
        // (an I/O or reflection builtin would widen what an untrusted verb can reach).
        const PROBED: &[&str] = &[
            "ArithmeticError",
            "AssertionError",
            "AttributeError",
            "BaseException",
            "BaseExceptionGroup",
            "BlockingIOError",
            "BrokenPipeError",
            "BufferError",
            "BytesWarning",
            "ChildProcessError",
            "ConnectionAbortedError",
            "ConnectionError",
            "ConnectionRefusedError",
            "ConnectionResetError",
            "DeprecationWarning",
            "EOFError",
            "Ellipsis",
            "EncodingWarning",
            "EnvironmentError",
            "Exception",
            "ExceptionGroup",
            "False",
            "FileExistsError",
            "FileNotFoundError",
            "FloatingPointError",
            "FutureWarning",
            "GeneratorExit",
            "IOError",
            "ImportError",
            "ImportWarning",
            "IndentationError",
            "IndexError",
            "InterruptedError",
            "IsADirectoryError",
            "KeyError",
            "KeyboardInterrupt",
            "LookupError",
            "MemoryError",
            "ModuleNotFoundError",
            "NameError",
            "None",
            "NotADirectoryError",
            "NotImplemented",
            "NotImplementedError",
            "OSError",
            "OverflowError",
            "PendingDeprecationWarning",
            "PermissionError",
            "ProcessLookupError",
            "PythonFinalizationError",
            "RecursionError",
            "ReferenceError",
            "ResourceWarning",
            "RuntimeError",
            "RuntimeWarning",
            "StopAsyncIteration",
            "StopIteration",
            "SyntaxError",
            "SyntaxWarning",
            "SystemError",
            "SystemExit",
            "TabError",
            "TimeoutError",
            "True",
            "TypeError",
            "UnboundLocalError",
            "UnicodeDecodeError",
            "UnicodeEncodeError",
            "UnicodeError",
            "UnicodeTranslateError",
            "UnicodeWarning",
            "UserWarning",
            "ValueError",
            "Warning",
            "ZeroDivisionError",
            "_IncompleteInputError",
            "__build_class__",
            "__debug__",
            "__doc__",
            "__import__",
            "__loader__",
            "__name__",
            "__package__",
            "__spec__",
            "abs",
            "aiter",
            "all",
            "anext",
            "any",
            "ascii",
            "bin",
            "bool",
            "breakpoint",
            "bytearray",
            "bytes",
            "callable",
            "chr",
            "classmethod",
            "compile",
            "complex",
            "copyright",
            "credits",
            "delattr",
            "dict",
            "dir",
            "divmod",
            "enumerate",
            "eval",
            "exec",
            "exit",
            "filter",
            "float",
            "format",
            "frozenset",
            "getattr",
            "globals",
            "hasattr",
            "hash",
            "help",
            "hex",
            "id",
            "input",
            "int",
            "isinstance",
            "issubclass",
            "iter",
            "len",
            "license",
            "list",
            "locals",
            "map",
            "max",
            "memoryview",
            "min",
            "next",
            "object",
            "oct",
            "open",
            "ord",
            "pow",
            "print",
            "property",
            "quit",
            "range",
            "repr",
            "reversed",
            "round",
            "set",
            "setattr",
            "slice",
            "sorted",
            "staticmethod",
            "str",
            "sum",
            "super",
            "tuple",
            "type",
            "vars",
            "zip",
            "llm",
            "compose",
            "compose_limited",
            "publish",
            "publish_ephemeral",
            "log",
            "api_root",
            "obj",
            "caller",
            "request",
            "response",
            "__builtins__",
            "__file__",
            "os",
            "sys",
            "json",
            "re",
            "math",
            "time",
            "datetime",
            "typing",
        ];
        let mut resolved: Vec<&str> = PROBED
            .iter()
            .copied()
            .filter(|n| {
                let src = format!("def invoke(i):\n    x = {n}\n    return 'ok'\n");
                match run(src.as_bytes(), b"") {
                    Ok(_) => true,
                    Err(e) => {
                        assert!(e.message.contains("NameError"), "{n}: unexpected failure {e:?}");
                        false
                    }
                }
            })
            .collect();
        resolved.sort_unstable();
        let mut want: Vec<&str> = PINNED_NAMES.to_vec();
        want.sort_unstable();
        let extra: Vec<&&str> = resolved.iter().filter(|n| !want.contains(n)).collect();
        let missing: Vec<&&str> = want.iter().filter(|n| !resolved.contains(n)).collect();
        assert!(
            extra.is_empty() && missing.is_empty(),
            "verb-visible names drifted. unexpected: {extra:?}; missing: {missing:?}"
        );
        // The runner's own names are a subset of the pin; `llm` (ADR-0095 D3, restact#558) is the
        // third host dataclass beside `obj` and `caller`.
        for n in EXTERNALS.iter().chain(["obj", "caller", "llm", "request", "response"].iter()) {
            assert!(PINNED_NAMES.contains(n), "{n} must be pinned");
        }
        assert!(PINNED_NAMES.contains(&"llm"), "the py-runner binds the llm global");

        // Pin dispatch method names and receiver guards.
        // restact#382: the methods `obj` and `caller` expose. `dispatch` is the one place a method
        // call reaches a host import; the pin reads its method arms from the source, so adding a
        // method means editing this list in the same change. `obj`, `caller` and `llm` share `dispatch`; the pin is their union, and
        // `dispatch_arm_receivers_are_pinned` pins which receiver each method answers to.
        // restact#752: each method arm names the one receiver it answers to. Widening a guard (or
        // dropping it) would let a method run on another host object, so the pairs are pinned.
        const SRC: &str = include_str!("lib.rs");
        let body = SRC.split("fn dispatch(").nth(1).expect("dispatch");
        let body = body.split("\n}\n").next().expect("dispatch body");
        // Every string-literal pattern of every arm: `"a" if ..`, `"a" | "b" if ..` and unguarded
        // `"a" => ..` alike, each on one line at the arm indent; a deeper line is an arm's body.
        assert_eq!(body.matches("match function_name").count(), 1, "dispatch matches the name once");
        assert!(!body.contains("match other"), "give each name its own arm, not a match inside the catch-all");
        for l in body.lines().filter(|l| l.contains("\" if bare") || l.contains("\" if on(")) {
            assert!(l.starts_with("        \"") || l.starts_with("        |"), "arm away from the arm indent: {l}");
        }
        let arms: Vec<&str> = body
            .lines()
            .filter_map(|l| l.strip_prefix("        "))
            .filter(|l| l.starts_with('"') || l.starts_with('|'))
            .collect();
        for l in &arms {
            assert!(l.contains("=>"), "split dispatch arm pattern, keep it on one line: {l}");
        }
        let mut names: Vec<String> = arms
            .iter()
            .filter_map(|l| l.split_once("=>").map(|(pat, _)| pat))
            .flat_map(|pat| {
                pat.split('"').enumerate().filter(|(i, _)| i % 2 == 1).map(|(_, t)| t.to_string()).collect::<Vec<_>>()
            })
            .collect();
        names.sort();
        let mut expected_names: Vec<String> = [
            "actor",
            "claim",
            "complete",
            "delete",
            "delete_at",
            "get",
            "get_at",
            "get_bytes",
            "get_bytes_at",
            "get_many_at",
            "groups",
            "header",
            "invoker",
            "is_anonymous",
            "method",
            "path",
            "query",
            "query",
            "query_all",
            "query_select",
            "remove",
            "remove_at",
            "remove_at_if",
            "remove_bytes",
            "remove_bytes_at",
            "roles",
            "scopes",
            "set",
            "set_at",
            "set_at_if",
            "set_content_type",
            "set_header",
            "set_status",
            "set_subject",
            "set_subject_at",
            "shape",
            "shape_at",
            "subject",
            "subject_kind",
            "update_at",
            "update_at_if",
        ]
        .iter()
        .chain(EXTERNALS.iter())
        .map(|s| s.to_string())
        .collect();
        expected_names.sort();
        assert_eq!(
            names, expected_names,
            "the dispatch arm set changed: review the new name's authority, then update this pin"
        );

        let mut pairs: Vec<(String, String)> = arms
            .iter()
            .filter_map(|l| l.split_once("=>").map(|(pat, _)| pat.trim()))
            .map(|pat| {
                let (name, guard) = pat.split_once(" if ").expect("every arm has a guard");
                (name.trim_matches('"').to_string(), guard.to_string())
            })
            .collect();
        pairs.sort();
        let mut expected_pairs: Vec<(String, String)> = [
            ("actor", "on(CALLER_INSTANCE)"),
            ("api_root", "bare"),
            ("claim", "on(CALLER_INSTANCE)"),
            ("complete", "on(LLM_INSTANCE)"),
            ("compose", "bare"),
            ("compose_limited", "bare"),
            ("delete", "on(OBJ_INSTANCE)"),
            ("delete_at", "on(OBJ_INSTANCE)"),
            ("get", "on(OBJ_INSTANCE)"),
            ("get_at", "on(OBJ_INSTANCE)"),
            ("get_bytes", "on(OBJ_INSTANCE)"),
            ("get_bytes_at", "on(OBJ_INSTANCE)"),
            ("get_many_at", "on(OBJ_INSTANCE)"),
            ("groups", "on(CALLER_INSTANCE)"),
            ("header", "on(REQUEST_INSTANCE)"),
            ("invoker", "on(CALLER_INSTANCE)"),
            ("is_anonymous", "on(CALLER_INSTANCE)"),
            ("log", "bare"),
            ("method", "on(REQUEST_INSTANCE)"),
            ("path", "on(OBJ_INSTANCE)"),
            ("publish", "bare"),
            ("publish_ephemeral", "bare"),
            ("query", "on(OBJ_INSTANCE)"),
            ("query", "on(REQUEST_INSTANCE)"),
            ("query_all", "on(REQUEST_INSTANCE)"),
            ("query_select", "on(OBJ_INSTANCE)"),
            ("remove", "on(OBJ_INSTANCE)"),
            ("remove_at", "on(OBJ_INSTANCE)"),
            ("remove_at_if", "on(OBJ_INSTANCE)"),
            ("remove_bytes", "on(OBJ_INSTANCE)"),
            ("remove_bytes_at", "on(OBJ_INSTANCE)"),
            ("roles", "on(CALLER_INSTANCE)"),
            ("scopes", "on(CALLER_INSTANCE)"),
            ("set", "on(OBJ_INSTANCE)"),
            ("set_at", "on(OBJ_INSTANCE)"),
            ("set_at_if", "on(OBJ_INSTANCE)"),
            ("set_content_type", "on(RESPONSE_INSTANCE)"),
            ("set_header", "on(RESPONSE_INSTANCE)"),
            ("set_status", "on(RESPONSE_INSTANCE)"),
            ("set_subject", "on(OBJ_INSTANCE)"),
            ("set_subject_at", "on(OBJ_INSTANCE)"),
            ("shape", "on(OBJ_INSTANCE)"),
            ("shape_at", "on(OBJ_INSTANCE)"),
            ("subject", "on(CALLER_INSTANCE)"),
            ("subject_kind", "on(CALLER_INSTANCE)"),
            ("update_at", "on(OBJ_INSTANCE)"),
            ("update_at_if", "on(OBJ_INSTANCE)"),
        ]
        .iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        expected_pairs.sort();
        assert_eq!(pairs, expected_pairs, "a dispatch arm's receiver guard changed: review it, then update this pin");

        // Editor stubs document `handle`, its three keys and the globals.
        const PYI: &str = include_str!("../../../sdk/python/restact.pyi");
        const BUILTINS: &str = include_str!("../../../sdk/python/__builtins__.pyi");
        for needle in [
            "def handle",
            "status",
            "headers",
            "body",
            "set_status",
            "set_header",
            "set_content_type",
            "def method",
            "\ndef api_root",
            "def header",
            "def compose_limited",
            "def update_at(",
            "def update_at_if",
            "def remove_at_if",
            "def get_many_at",
            "def query_select",
        ] {
            assert!(PYI.contains(needle), "restact.pyi lacks {needle}");
        }
        for g in ["import api_root", "compose_limited", "request", "response"] {
            assert!(BUILTINS.contains(g), "__builtins__.pyi lacks the global {g}");
        }
    }

    /// monty 1.1.0 builtins and exception types that resolve for a verb, plus the runner's
    /// `log`/`api_root`/`compose`/`publish`/`publish_ephemeral` and the `obj`/`caller`/`llm` host dataclasses.
    const PINNED_NAMES: &[&str] = &[
        "ArithmeticError",
        "AssertionError",
        "AttributeError",
        "BaseException",
        "Ellipsis",
        "Exception",
        "False",
        "FileExistsError",
        "FileNotFoundError",
        "ImportError",
        "IndexError",
        "IsADirectoryError",
        "KeyError",
        "KeyboardInterrupt",
        "LookupError",
        "MemoryError",
        "ModuleNotFoundError",
        "NameError",
        "None",
        "NotADirectoryError",
        "NotImplemented",
        "NotImplementedError",
        "OSError",
        "OverflowError",
        "PermissionError",
        "RecursionError",
        "RuntimeError",
        "StopIteration",
        "SyntaxError",
        "SystemExit",
        "TimeoutError",
        "True",
        "TypeError",
        "UnboundLocalError",
        "UnicodeDecodeError",
        "UnicodeEncodeError",
        "ValueError",
        "ZeroDivisionError",
        "__debug__",
        "__doc__",
        "__file__",
        "__name__",
        "__package__",
        "__spec__",
        "abs",
        "all",
        "any",
        "bin",
        "bool",
        "bytes",
        "chr",
        "complex",
        "dict",
        "divmod",
        "enumerate",
        "eval",
        "exec",
        "filter",
        "float",
        "format",
        "frozenset",
        "getattr",
        "hasattr",
        "hash",
        "hex",
        "id",
        "int",
        "isinstance",
        "iter",
        "len",
        "list",
        "locals",
        "map",
        "max",
        "min",
        "next",
        "object",
        "oct",
        "open",
        "ord",
        "pow",
        "print",
        "property",
        "range",
        "repr",
        "reversed",
        "round",
        "set",
        "setattr",
        "slice",
        "sorted",
        "str",
        "sum",
        "tuple",
        "type",
        "zip",
        "obj",
        "caller",
        "llm",
        "log",
        "api_root",
        "compose",
        "compose_limited",
        "publish",
        "publish_ephemeral",
        "request",
        "response",
    ];

    /// The trusted runner validates `obj.query` / `obj.set_at_if` arguments itself, and a
    /// malformed call is a catchable `invalid-input` raised BEFORE any host import. Also pins
    /// `check_pv` node budgeting.
    #[test]
    fn check_pv_and_malformed_object_calls() {
        // malformed call is a catchable `invalid-input` raised BEFORE any host import. Under
        // `cfg(test)` the imports are a recording double, so "before any import" is an assertion
        // that its call log is empty, and the valid rows assert the exact call that reached it.
        let v = MontyObject::list((0..4).map(MontyObject::int));
        assert!(check_pv(v.as_ref(), 0, &mut 5).is_ok());
        let err = check_pv(v.as_ref(), 0, &mut 4).unwrap_err();
        assert_eq!(err, "value is too large");

        let cases: &[(&str, &str)] = &[
            ("limit_neg", "obj.query(limit=-1)"),
            ("limit_huge", "obj.query(limit=2**40)"),
            ("limit_str", "obj.query(limit='5')"),
            ("limit_float", "obj.query(limit=5.0)"),
            ("limit_str_pos", "obj.query('p', None, False, None, 'x')"),
            ("descending_int", "obj.query(descending=1)"),
            ("descending_str", "obj.query(descending='yes')"),
            ("prefix_int", "obj.query(prefix=5)"),
            ("prefix_list", "obj.query(['a'])"),
            ("order_by_int", "obj.query(order_by=7)"),
            ("order_by_list", "obj.query(order_by=['a'])"),
            ("predicate_str", "obj.query(predicate='slot=A')"),
            ("predicate_missing_value", "obj.query(predicate={'key': 'slot'})"),
            ("predicate_missing_key", "obj.query(predicate={'value': 'A'})"),
            ("predicate_nonstr_value", "obj.query(predicate={'key': 'slot', 'value': 1})"),
            ("predicate_nonstr_key", "obj.query(predicate={'key': 1, 'value': 'A'})"),
            ("predicate_list", "obj.query(predicate=['slot', 'A'])"),
            ("cursor_int", "obj.query(cursor=5)"),
            ("cursor_missing_path", "obj.query(cursor={'order_value': 'x'})"),
            ("cursor_missing_order_value", "obj.query(cursor={'path': 'x'})"),
            ("cursor_nonstr_member", "obj.query(cursor={'order_value': 1, 'path': 'x'})"),
            ("cursor_list", "obj.query(cursor=['x', ''])"),
            ("unknown_kwarg", "obj.query(orderBy='x')"),
            ("unknown_kwarg_with_valid", "obj.query(limit=1, bogus=2)"),
            ("too_many_positionals", "obj.query('a', None, False, None, 1, None, 7)"),
            ("positional_and_kwarg", "obj.query('a', prefix='b')"),
            ("limit_twice", "obj.query('a', None, False, None, 1, limit=2)"),
            ("set_at_if_no_args", "obj.set_at_if()"),
            ("set_at_if_one_arg", "obj.set_at_if('p')"),
            ("set_at_if_no_value", "obj.set_at_if('p', 'n')"),
            ("set_at_if_path_int", "obj.set_at_if(1, 'n', 'v')"),
            ("set_at_if_name_none", "obj.set_at_if('p', None, 'v')"),
            ("set_at_if_five_positionals", "obj.set_at_if('p', 'n', 'v', None, 'x')"),
            ("set_at_if_unknown_kwarg", "obj.set_at_if('p', 'n', 'v', bogus=1)"),
            ("set_at_if_wrong_kwarg_names", "obj.set_at_if('p', key='n', value='v')"),
            ("set_at_if_positional_and_kwarg", "obj.set_at_if('p', 'n', 'v', path='q')"),
        ];
        for (label, call) in cases {
            take_calls();
            // Caught in Python: the exception names the code.
            let caught = format!(
                "def invoke(i):\n    try:\n        {call}\n        return 'no-error'\n    except Exception as e:\n        return 'caught:' + str(e)\n"
            );
            let out = run(caught.as_bytes(), b"").unwrap_or_else(|e| panic!("{label}: {e:?}"));
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with("caught:") && out.contains("invalid-input"), "{label}: {out}");
            // Uncaught: the invocation fails with the same code (a 422 at the HTTP edge).
            let uncaught = format!("def invoke(i):\n    {call}\n    return 'no-error'\n");
            let e = run(uncaught.as_bytes(), b"").expect_err(label);
            assert_eq!(e.code, "invalid-input", "{label}: {e:?}");
            assert_eq!(take_calls(), vec![], "{label}: an import was reached");
        }
        let valid: &[(&str, &str, Call)] = &[
            ("query_defaults", "obj.query()", call("object::query", &["", "<none>", "false", "<none>", "0", "<none>"])),
            ("query_kwargs", "obj.query(prefix='a/', order_by='n', descending=True, predicate={'key': 'k', 'value': 'v'}, limit=3, cursor={'order_value': 'x', 'path': 'a/b'})", call("object::query", &["a/", "n", "true", "k=v", "3", "x|a/b"])),
            ("query_positional", "obj.query('a/', None, False, None, 2)", call("object::query", &["a/", "<none>", "false", "<none>", "2", "<none>"])),
            ("set_int", "obj.set('k', 5)", call("object::set", &["k", "json:5"])),
            ("set_int_max_safe", "obj.set('k', 2**53-1)", call("object::set", &["k", "json:9007199254740991"])),
            ("set_int_min_safe", "obj.set('k', -(2**53-1))", call("object::set", &["k", "json:-9007199254740991"])),
            ("set_dict", "obj.set('k', {'a': [1, True]})", call("object::set", &["k", "json:{\"a\":[1,true]}"])),
            ("set_at_if_int_value_dict_expected", "obj.set_at_if('p', 'n', 5, {'a': 1})", call("object::set_at_if", &["p", "n", "json:5", "json:{\"a\":1}"])),
            ("set_at_if_positional", "obj.set_at_if('p', 'n', 'v')", call("object::set_at_if", &["p", "n", "v", "<none>"])),
            ("set_at_if_expected", "obj.set_at_if('p', 'n', 'v', 'old')", call("object::set_at_if", &["p", "n", "v", "old"])),
            ("set_at_if_expected_none", "obj.set_at_if('p', 'n', 'v', None)", call("object::set_at_if", &["p", "n", "v", "<none>"])),
            ("set_at_if_kwargs", "obj.set_at_if(path='p', name='n', value='v', expected='e')", call("object::set_at_if", &["p", "n", "v", "e"])),
        ];
        for (label, src, want) in valid {
            assert_eq!(recorded(label, src), vec![want.clone()], "{label}");
        }
    }

    /// restact#752: every positional `obj.*` and `caller.*` method reads its arguments as strictly
    /// as `set_at_if` does. A missing argument, a non-string where a string is required, an extra
    /// positional or an unknown keyword is a catchable `invalid-input` raised before any host
    /// import (the double's call log stays empty). The valid rows pin the exact call a good form makes.
    #[test]
    fn positional_object_and_identity_calls_are_strict_about_their_arguments() {
        let cases: &[(&str, &str)] = &[
            ("get_none_args", "obj.get()"),
            ("get_none", "obj.get(None)"),
            ("get_int", "obj.get(1)"),
            ("get_list", "obj.get(['a'])"),
            ("get_two", "obj.get('a', 'b')"),
            ("get_unknown_kwarg", "obj.get(bogus='a')"),
            ("get_at_none_args", "obj.get_at()"),
            ("get_at_one", "obj.get_at('p')"),
            ("get_at_path_int", "obj.get_at(1, 'k')"),
            ("get_at_name_none", "obj.get_at('p', None)"),
            ("get_at_three", "obj.get_at('p', 'k', 'x')"),
            ("get_bytes_extra", "obj.get_bytes('x')"),
            ("get_bytes_unknown_kwarg", "obj.get_bytes(bogus=1)"),
            ("get_bytes_at_none_args", "obj.get_bytes_at()"),
            ("get_bytes_at_none", "obj.get_bytes_at(None)"),
            ("get_bytes_at_int", "obj.get_bytes_at(1)"),
            ("get_bytes_at_two", "obj.get_bytes_at('p', 'x')"),
            ("set_one", "obj.set('k')"),
            ("set_none_args", "obj.set()"),
            ("set_value_none", "obj.set('k', None)"),
            ("set_value_tuple", "obj.set('k', (1, 2))"),
            ("set_value_int_key_dict", "obj.set('k', {1: 'a'})"),
            ("set_at_if_expected_tuple", "obj.set_at_if('p', 'n', 'v', (1,))"),
            ("set_value_inf", "obj.set('k', float('inf'))"),
            ("set_value_list_int_key_dict", "obj.set('k', [{1: 'a'}])"),
            ("set_value_bigint", "obj.set('k', 2**70)"),
            ("set_value_int_past_safe", "obj.set('k', 2**53)"),
            ("set_value_int_past_neg_safe", "obj.set('k', -2**53)"),
            ("set_value_shared_blowup", "obj.set('k', (a := [1], [a := [a, a] for _ in range(26)], a)[2])"),
            ("set_value_nan", "obj.set('k', float('nan'))"),
            ("set_value_bytes_in_list", "obj.set('k', [b'x'])"),
            ("set_at_value_none", "obj.set_at('p', 'n', None)"),
            ("set_at_if_value_none", "obj.set_at_if('p', 'n', None)"),
            ("set_name_none", "obj.set(None, 'v')"),
            ("set_three", "obj.set('k', 'v', 'x')"),
            ("set_unknown_kwarg", "obj.set('k', 'v', bogus=1)"),
            ("set_at_two", "obj.set_at('p', 'n')"),
            ("set_at_none_args", "obj.set_at()"),
            ("set_at_path_none", "obj.set_at(None, 'n', 'v')"),
            ("set_at_name_int", "obj.set_at('p', 1, 'v')"),
            ("set_at_four", "obj.set_at('p', 'n', 'v', 'x')"),
            ("shape_extra", "obj.shape('x')"),
            ("shape_unknown_kwarg", "obj.shape(bogus=1)"),
            ("shape_at_none_args", "obj.shape_at()"),
            ("shape_at_none", "obj.shape_at(None)"),
            ("shape_at_int", "obj.shape_at(1)"),
            ("shape_at_two", "obj.shape_at('p', 'x')"),
            ("path_extra", "obj.path(1)"),
            ("delete_extra", "obj.delete('x')"),
            ("remove_bytes_extra", "obj.remove_bytes('x')"),
            ("delete_at_none_args", "obj.delete_at()"),
            ("delete_at_none", "obj.delete_at(None)"),
            ("remove_bytes_at_int", "obj.remove_bytes_at(1)"),
            ("path_unknown_kwarg", "obj.path(bogus=1)"),
            ("claim_none_args", "caller.claim()"),
            ("claim_none", "caller.claim(None)"),
            ("claim_int", "caller.claim(1)"),
            ("claim_two", "caller.claim('a', 'b')"),
            ("claim_unknown_kwarg", "caller.claim('a', bogus=1)"),
            ("subject_extra", "caller.subject(1)"),
            ("is_anonymous_extra", "caller.is_anonymous(1)"),
            ("roles_extra", "caller.roles(1)"),
            ("scopes_extra", "caller.scopes(1)"),
            ("groups_extra", "caller.groups(1)"),
            ("invoker_extra", "caller.invoker(1)"),
            ("actor_extra", "caller.actor(1)"),
            ("actor_unknown_kwarg", "caller.actor(bogus=1)"),
            ("compose_no_args", "compose()"),
            ("compose_none", "compose(None)"),
            ("compose_verb_int", "compose(1)"),
            ("compose_verb_list", "compose(['v'])"),
            ("compose_input_int", "compose('v', 1)"),
            ("compose_input_none", "compose('v', None)"),
            ("compose_input_list", "compose('v', ['x'])"),
            ("compose_three", "compose('v', 'i', 'x')"),
            ("compose_unknown_kwarg", "compose('v', bogus='x')"),
            ("compose_wrong_kwarg_names", "compose(name='v')"),
            ("compose_positional_and_kwarg", "compose('v', verb='w')"),
            ("compose_input_twice", "compose('v', 'i', input='j')"),
            ("compose_kwarg_input_int", "compose(verb='v', input=1)"),
            ("publish_no_args", "publish()"),
            ("publish_one", "publish('t')"),
            ("publish_topic_none", "publish(None, 'n')"),
            ("publish_topic_int", "publish(1, 'n')"),
            ("publish_name_none", "publish('t', None)"),
            ("publish_name_int", "publish('t', 1)"),
            ("publish_data_int", "publish('t', 'n', 1)"),
            ("publish_data_none", "publish('t', 'n', None)"),
            ("publish_data_list", "publish('t', 'n', ['x'])"),
            ("publish_four", "publish('t', 'n', 'd', 'x')"),
            ("publish_unknown_kwarg", "publish('t', 'n', bogus='x')"),
            ("publish_wrong_kwarg_names", "publish(topic='t', event='n')"),
            ("publish_positional_and_kwarg", "publish('t', 'n', topic='u')"),
            ("publish_data_twice", "publish('t', 'n', 'd', data='e')"),
        ];
        for (label, call) in cases {
            take_calls();
            let caught = format!(
                "def invoke(i):\n    try:\n        {call}\n        return 'no-error'\n    except Exception as e:\n        return 'caught:' + str(e)\n"
            );
            let out = run(caught.as_bytes(), b"").unwrap_or_else(|e| panic!("{label}: {e:?}"));
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with("caught:") && out.contains("invalid-input"), "{label}: {out}");
            let uncaught = format!("def invoke(i):\n    {call}\n    return 'no-error'\n");
            let e = run(uncaught.as_bytes(), b"").expect_err(label);
            assert_eq!(e.code, "invalid-input", "{label}: {e:?}");
            assert_eq!(take_calls(), vec![], "{label}: an import was reached");
        }
        let valid: &[(&str, &str, Call)] = &[
            ("get", "obj.get('k')", call("object::get", &["k"])),
            ("get_kwarg", "obj.get(name='k')", call("object::get", &["k"])),
            ("get_at", "obj.get_at('p', 'k')", call("object::get_at", &["p", "k"])),
            ("get_bytes", "obj.get_bytes()", call("object::get_bytes", &[])),
            ("get_bytes_at", "obj.get_bytes_at('p')", call("object::get_bytes_at", &["p"])),
            ("set", "obj.set('k', 'v')", call("object::set", &["k", "v"])),
            ("set_kwargs", "obj.set(name='k', value='v')", call("object::set", &["k", "v"])),
            ("set_at", "obj.set_at(path='p', name='n', value='v')", call("object::set_at", &["p", "n", "v"])),
            ("set_at_positional", "obj.set_at('p', 'n', 'v')", call("object::set_at", &["p", "n", "v"])),
            ("remove", "obj.remove('k')", call("object::remove", &["k"])),
            ("remove_kwargs", "obj.remove(name='k')", call("object::remove", &["k"])),
            ("remove_at", "obj.remove_at('p', 'n')", call("object::remove_at", &["p", "n"])),
            ("remove_at_kwargs", "obj.remove_at(path='p', name='n')", call("object::remove_at", &["p", "n"])),
            (
                "remove_at_if_defaults",
                "obj.remove_at_if('p', 'n')",
                call("object::remove_at_if", &["p", "n", "<none>", "<none>"]),
            ),
            (
                "remove_at_if_positional",
                "obj.remove_at_if('p', 'n', 'old', 'k')",
                call("object::remove_at_if", &["p", "n", "old", "k"]),
            ),
            (
                "remove_at_if_kwargs",
                "obj.remove_at_if(compare='k', expected=5, name='n', path='p')",
                call("object::remove_at_if", &["p", "n", "json:5", "k"]),
            ),
            ("delete", "obj.delete()", call("object::delete", &[])),
            ("delete_at", "obj.delete_at('p')", call("object::delete_at", &["p"])),
            ("delete_at_kwarg", "obj.delete_at(path='p')", call("object::delete_at", &["p"])),
            ("remove_bytes", "obj.remove_bytes()", call("object::remove_bytes", &[])),
            ("remove_bytes_at", "obj.remove_bytes_at('p')", call("object::remove_bytes_at", &["p"])),
            ("remove_bytes_at_kwarg", "obj.remove_bytes_at(path='p')", call("object::remove_bytes_at", &["p"])),
            ("shape", "obj.shape()", call("object::shape", &[])),
            ("shape_at", "obj.shape_at('p')", call("object::shape_at", &["p"])),
            ("path", "obj.path()", call("object::path", &[])),
            ("claim", "caller.claim('x')", call("identity::claim", &["x"])),
            ("claim_kwarg", "caller.claim(name='x')", call("identity::claim", &["x"])),
            ("subject", "caller.subject()", call("identity::subject", &[])),
            ("is_anonymous", "caller.is_anonymous()", call("identity::is_anonymous", &[])),
            ("roles", "caller.roles()", call("identity::roles", &[])),
            ("scopes", "caller.scopes()", call("identity::scopes", &[])),
            ("groups", "caller.groups()", call("identity::groups", &[])),
            ("invoker", "caller.invoker()", call("identity::invoker", &[])),
            ("actor", "caller.actor()", call("identity::actor", &[])),
            ("subject_kind", "caller.subject_kind()", call("identity::subject_kind", &[])),
            ("set_subject", "obj.set_subject('k')", call("object::set_subject", &["k"])),
            ("set_subject_at", "obj.set_subject_at('p', 'k')", call("object::set_subject_at", &["p", "k"])),
            ("compose", "compose('v', 'i')", call("compose::invoke", &["v", "i"])),
            ("compose_verb_only", "compose('v')", call("compose::invoke", &["v", ""])),
            ("compose_kwargs", "compose(verb='v', input='i')", call("compose::invoke", &["v", "i"])),
            ("compose_verb_kwarg_only", "compose(verb='v')", call("compose::invoke", &["v", ""])),
            ("compose_mixed", "compose('v', input='i')", call("compose::invoke", &["v", "i"])),
            ("compose_empty_input", "compose('v', '')", call("compose::invoke", &["v", ""])),
            ("publish", "publish('t', 'n', 'd')", call("event::publish", &["t", "n", "d"])),
            ("publish_no_data", "publish('t', 'n')", call("event::publish", &["t", "n", ""])),
            ("publish_kwargs", "publish(topic='t', name='n', data='d')", call("event::publish", &["t", "n", "d"])),
            ("publish_kwargs_no_data", "publish(topic='t', name='n')", call("event::publish", &["t", "n", ""])),
            ("publish_mixed", "publish('t', name='n', data='d')", call("event::publish", &["t", "n", "d"])),
            (
                "publish_ephemeral",
                "publish_ephemeral('t', 'n', 'd')",
                call("event::publish_ephemeral", &["t", "n", "d"]),
            ),
            (
                "publish_ephemeral_no_data",
                "publish_ephemeral('t', 'n')",
                call("event::publish_ephemeral", &["t", "n", ""]),
            ),
        ];
        for (label, src, want) in valid {
            assert_eq!(recorded(label, src), vec![want.clone()], "{label}");
        }
    }

    /// `compose_limited`, `obj.update_at`, `obj.update_at_if` and `obj.query_select` hand each argument,
    /// positional, by keyword or mixed, to its own import parameter.
    #[test]
    fn limited_compose_update_and_select_calls_map_their_arguments() {
        let limited = |args: [&str; 4]| call("compose::invoke_limited", &args);
        let update = |args: [&str; 3]| call("object::update_at", &args);
        let update_if = |args: [&str; 5]| call("object::update_at_if", &args);
        let select = |args: [&str; 7]| call("object::query_select", &args);
        let cases: Vec<(&str, &str, Call)> = vec![
            ("limited_verb_only", "compose_limited('v')", limited(["v", "", "<none>", "<none>"])),
            ("limited_positional", "compose_limited('v', 'i', 5, 7)", limited(["v", "i", "5", "7"])),
            ("limited_kwargs", "compose_limited(wall_ms=7, fuel=5, input='i', verb='v')", limited(["v", "i", "5", "7"])),
            ("limited_mixed", "compose_limited('v', 'i', wall_ms=7)", limited(["v", "i", "<none>", "7"])),
            ("limited_fuel_only", "compose_limited('v', fuel=5)", limited(["v", "", "5", "<none>"])),
            ("limited_none_limits", "compose_limited('v', 'i', None, None)", limited(["v", "i", "<none>", "<none>"])),
            ("limited_zero", "compose_limited('v', fuel=0, wall_ms=0)", limited(["v", "", "0", "0"])),
            (
                "limited_maxima",
                "compose_limited('v', fuel=2**64-1, wall_ms=2**32-1)",
                limited(["v", "", "18446744073709551615", "4294967295"]),
            ),
            ("update_positional", "obj.update_at('p', 'n', 'v')", update(["p", "n", "v"])),
            ("update_kwargs", "obj.update_at(value={'a': 1}, name='n', path='p')", update(["p", "n", "json:{\"a\":1}"])),
            ("update_mixed", "obj.update_at('p', 'n', value=5)", update(["p", "n", "json:5"])),
            ("if_defaults", "obj.update_at_if('p', 'n', 'v')", update_if(["p", "n", "v", "<none>", "<none>"])),
            ("if_positional", "obj.update_at_if('p', 'n', 'v', 'old', 'k')", update_if(["p", "n", "v", "old", "k"])),
            (
                "if_kwargs",
                "obj.update_at_if(compare='k', expected=5, value='v', name='n', path='p')",
                update_if(["p", "n", "v", "json:5", "k"]),
            ),
            ("if_mixed", "obj.update_at_if('p', 'n', 'v', compare='k')", update_if(["p", "n", "v", "<none>", "k"])),
            ("if_none", "obj.update_at_if('p', 'n', 'v', None, None)", update_if(["p", "n", "v", "<none>", "<none>"])),
            (
                "select_defaults",
                "obj.query_select('a/', ['x', 'y'])",
                select(["a/", "<none>", "false", "<none>", "0", "<none>", r#"["x", "y"]"#]),
            ),
            ("select_empty", "obj.query_select('', [])", select(["", "<none>", "false", "<none>", "0", "<none>", "[]"])),
            (
                "select_tuple",
                "obj.query_select('a/', ('x', 'y'))",
                select(["a/", "<none>", "false", "<none>", "0", "<none>", r#"["x", "y"]"#]),
            ),
            (
                "select_prefix_none",
                "obj.query_select(None, ['x'])",
                select(["", "<none>", "false", "<none>", "0", "<none>", r#"["x"]"#]),
            ),
            (
                "select_prefix_none_kwarg",
                "obj.query_select(prefix=None, properties=['x'])",
                select(["", "<none>", "false", "<none>", "0", "<none>", r#"["x"]"#]),
            ),
            (
                "select_positional",
                "obj.query_select('a/', ['x'], 'n', True, {'key': 'k', 'value': 'v'}, 3, {'order_value': 'o', 'path': 'a/b'})",
                select(["a/", "n", "true", "k=v", "3", "o|a/b", r#"["x"]"#]),
            ),
            (
                "select_kwargs",
                "obj.query_select(cursor={'order_value': 'o', 'path': 'a/b'}, limit=3, predicate={'key': 'k', 'value': 'v'}, descending=True, order_by='n', properties=['x'], prefix='a/')",
                select(["a/", "n", "true", "k=v", "3", "o|a/b", r#"["x"]"#]),
            ),
            (
                "select_mixed",
                "obj.query_select('a/', ['x'], limit=2)",
                select(["a/", "<none>", "false", "<none>", "2", "<none>", r#"["x"]"#]),
            ),
        ];
        for (label, src, want) in cases {
            assert_eq!(recorded(label, src), vec![want], "{label}");
        }
    }

    /// One name past the host's limit reaches it, so it refuses a longer list; every name read must be a str.
    #[test]
    fn query_select_reads_at_most_one_name_past_the_host_limit() {
        let passed = |names: &str| {
            take_calls();
            let src = format!("def invoke(i):\n    obj.query_select('', {names})\n    return 'ok'\n");
            let result = run(src.as_bytes(), b"").map(|_| ());
            (result, take_calls())
        };
        let want = |names: Vec<String>| {
            let names = format!("{names:?}");
            vec![call("object::query_select", &["", "<none>", "false", "<none>", "0", "<none>", &names])]
        };
        for (n, read) in [(1024, 1024), (1025, 1025), (5000, 1025)] {
            let (result, calls) = passed(&format!("['p' + str(j) for j in range({n})]"));
            result.unwrap_or_else(|e| panic!("{n} names: {e:?}"));
            assert_eq!(calls, want((0..read).map(|j| format!("p{j}")).collect()), "{n} names");
        }
        let (result, calls) = passed("['x'] * 1024 + [1]");
        assert_eq!(result.expect_err("the 1025th name is checked").code, "invalid-input");
        assert_eq!(calls, vec![]);
        let (result, calls) = passed("['x'] * 1025 + [1]");
        result.unwrap_or_else(|e| panic!("a name past the bound is not read: {e:?}"));
        assert_eq!(calls, want(vec!["x".to_string(); 1025]));
    }

    /// A bad argument of the same four calls is a catchable `invalid-input` raised before any import.
    #[test]
    fn limited_compose_update_and_select_calls_refuse_bad_arguments() {
        let cases: &[(&str, &str)] = &[
            ("limited_no_args", "compose_limited()"),
            ("limited_verb_none", "compose_limited(None)"),
            ("limited_verb_int", "compose_limited(1)"),
            ("limited_input_int", "compose_limited('v', 1)"),
            ("limited_input_none", "compose_limited('v', None)"),
            ("limited_fuel_negative", "compose_limited('v', fuel=-1)"),
            ("limited_fuel_fraction", "compose_limited('v', fuel=1.5)"),
            ("limited_fuel_bool", "compose_limited('v', fuel=True)"),
            ("limited_fuel_whole_float", "compose_limited('v', fuel=5.0)"),
            ("limited_wall_bool", "compose_limited('v', wall_ms=True)"),
            ("limited_fuel_nan", "compose_limited('v', fuel=float('nan'))"),
            ("limited_fuel_str", "compose_limited('v', fuel='5')"),
            ("limited_fuel_list", "compose_limited('v', fuel=[5])"),
            ("limited_fuel_past_u64", "compose_limited('v', fuel=2**64)"),
            ("limited_wall_negative", "compose_limited('v', wall_ms=-1)"),
            ("limited_wall_fraction", "compose_limited('v', wall_ms=1.5)"),
            ("limited_wall_str", "compose_limited('v', wall_ms='5')"),
            ("limited_wall_past_u32", "compose_limited('v', wall_ms=2**32)"),
            ("limited_wall_bad_beside_good_fuel", "compose_limited('v', 'i', 5, -1)"),
            ("limited_five_positionals", "compose_limited('v', 'i', 1, 1, 1)"),
            ("limited_unknown_kwarg", "compose_limited('v', wallMs=1)"),
            ("limited_twice", "compose_limited('v', 'i', 5, fuel=5)"),
            ("update_no_value", "obj.update_at('p', 'n')"),
            ("update_value_none", "obj.update_at('p', 'n', None)"),
            ("update_path_int", "obj.update_at(1, 'n', 'v')"),
            ("update_name_none", "obj.update_at('p', None, 'v')"),
            ("update_four", "obj.update_at('p', 'n', 'v', 'x')"),
            ("update_unknown_kwarg", "obj.update_at('p', 'n', 'v', expected='x')"),
            ("update_twice", "obj.update_at('p', 'n', 'v', path='q')"),
            ("remove_if_no_name", "obj.remove_at_if('p')"),
            ("remove_if_expected_tuple", "obj.remove_at_if('p', 'n', (1,))"),
            ("remove_if_compare_int", "obj.remove_at_if('p', 'n', 'e', 1)"),
            ("remove_if_five", "obj.remove_at_if('p', 'n', 'e', 'k', 'x')"),
            ("remove_if_unknown_kwarg", "obj.remove_at_if('p', 'n', value='v')"),
            ("if_no_value", "obj.update_at_if('p', 'n')"),
            ("if_value_none", "obj.update_at_if('p', 'n', None)"),
            ("if_value_none_kwarg", "obj.update_at_if('p', 'n', value=None, expected='e')"),
            ("if_expected_tuple", "obj.update_at_if('p', 'n', 'v', (1,))"),
            ("if_path_int", "obj.update_at_if(1, 'n', 'v')"),
            ("if_compare_int", "obj.update_at_if('p', 'n', 'v', 'e', 1)"),
            ("if_six", "obj.update_at_if('p', 'n', 'v', 'e', 'k', 'x')"),
            ("if_unknown_kwarg", "obj.update_at_if('p', 'n', 'v', bogus=1)"),
            ("select_no_args", "obj.query_select()"),
            ("select_no_properties", "obj.query_select('a/')"),
            ("select_no_prefix", "obj.query_select(properties=['x'])"),
            ("select_properties_none", "obj.query_select('a/', None)"),
            ("select_properties_str", "obj.query_select('a/', 'x')"),
            ("select_properties_int", "obj.query_select('a/', 1)"),
            ("select_properties_dict", "obj.query_select('a/', {'x': 'y'})"),
            ("select_properties_int_item", "obj.query_select('a/', ['x', 1])"),
            ("select_properties_none_item", "obj.query_select('a/', [None])"),
            ("select_prefix_int", "obj.query_select(5, ['x'])"),
            ("select_order_by_int", "obj.query_select('a/', ['x'], order_by=7)"),
            ("select_descending_int", "obj.query_select('a/', ['x'], descending=1)"),
            ("select_predicate_str", "obj.query_select('a/', ['x'], predicate='k=v')"),
            ("select_limit_negative", "obj.query_select('a/', ['x'], limit=-1)"),
            ("select_cursor_int", "obj.query_select('a/', ['x'], cursor=5)"),
            ("select_unknown_kwarg", "obj.query_select('a/', ['x'], orderBy='n')"),
            ("select_eight", "obj.query_select('a/', ['x'], None, False, None, 1, None, 7)"),
            ("select_twice", "obj.query_select('a/', ['x'], properties=['y'])"),
        ];
        for (label, src) in cases {
            take_calls();
            let caught = format!(
                "def invoke(i):\n    try:\n        {src}\n        return 'no-error'\n    except Exception as e:\n        return 'caught:' + str(e)\n"
            );
            let out = run(caught.as_bytes(), b"").unwrap_or_else(|e| panic!("{label}: {e:?}"));
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with("caught:") && out.contains("invalid-input"), "{label}: {out}");
            let uncaught = format!("def invoke(i):\n    {src}\n    return 'no-error'\n");
            let e = run(uncaught.as_bytes(), b"").expect_err(label);
            assert_eq!(e.code, "invalid-input", "{label}: {e:?}");
            assert_eq!(take_calls(), vec![], "{label}: an import was reached");
        }
    }

    /// The host's error code reaches the script unchanged.
    #[test]
    fn limited_compose_and_update_calls_pass_the_host_error_code_through() {
        use super::test_host::set_error;
        let calls = [
            ("compose::invoke_limited", "compose_limited('v', fuel=1)"),
            ("object::update_at", "obj.update_at('p', 'n', 'v')"),
            ("object::update_at_if", "obj.update_at_if('p', 'n', 'v', 'e')"),
            ("object::remove_at_if", "obj.remove_at_if('p', 'n', 'e')"),
        ];
        for code in ["not-found", "precondition-failed", "call-limit", "unsupported-feature"] {
            set_error(code, "double says no");
            for (func, src) in calls {
                take_calls();
                let uncaught = format!("def invoke(i):\n    {src}\n    return 'no-error'\n");
                let e = run(uncaught.as_bytes(), b"").expect_err(src);
                assert_eq!(e.code, code, "{src}: {e:?}");
                let reached: Vec<&str> = take_calls().iter().map(|c| c.func).collect();
                assert_eq!(reached, [func], "{src}");
                let caught = format!(
                    "def invoke(i):\n    try:\n        {src}\n        return 'no-error'\n    except Exception as e:\n        return 'caught:' + str(e)\n"
                );
                let out = String::from_utf8(run(caught.as_bytes(), b"").unwrap()).unwrap();
                assert!(out.starts_with("caught:") && out.contains(code), "{src}: {out}");
            }
        }
    }

    /// `obj.get_many_at` hands the host the path and every name as given, repeats included.
    #[test]
    fn get_many_at_passes_the_path_and_the_names() {
        let want = |names: &str| vec![call("object::get_many_at", &["p", names])];
        for (src, names) in [
            ("obj.get_many_at('p', ['b', 'a', 'b'])", r#"["b", "a", "b"]"#),
            ("obj.get_many_at('p', ('b', 'a'))", r#"["b", "a"]"#),
            ("obj.get_many_at(names=['a'], path='p')", r#"["a"]"#),
            ("obj.get_many_at('p', names=['__proto__'])", r#"["__proto__"]"#),
        ] {
            take_calls();
            let script = format!("def invoke(i):\n    {src}\n    return 'ok'\n");
            run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{src}: {e:?}"));
            assert_eq!(take_calls(), want(names), "{src}");
        }
    }

    /// The answer is a `dict` with one key per pair, in the host's order, whatever the names are.
    #[test]
    fn get_many_at_returns_a_dict() {
        use super::object::PropertyValue::{Json, Text};
        use super::test_host::set_many;
        set_many(vec![
            ("b".into(), Text("2".into())),
            ("__proto__".into(), Json(r#"{"a":1}"#.into())),
            ("constructor".into(), Text("c".into())),
        ]);
        let out = run(
            b"def invoke(i):\n    d = obj.get_many_at('p', ['x'])\n    return [type(d) is dict, list(d), d['b'], d['__proto__']['a'], d['constructor']]\n",
            b"",
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), r#"[true,["b","__proto__","constructor"],"2",1,"c"]"#);
        set_many(Vec::new());
        let out = run(b"def invoke(i):\n    return obj.get_many_at('p', [])\n", b"").unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "{}");
    }

    /// A `json` value the runner cannot parse is `invalid-input`, as from `get_at`.
    #[test]
    fn get_many_at_refuses_an_unparsable_json_value() {
        use super::test_host::set_many;
        set_many(vec![("k".into(), super::object::PropertyValue::Json("not json".into()))]);
        let e = run(b"def invoke(i):\n    return obj.get_many_at('p', ['k'])\n", b"").expect_err("converted");
        assert_eq!(e.code, "invalid-input", "{e:?}");
        set_many(Vec::new());
    }

    /// One name past the host's limit reaches it, so it refuses a longer list; every name read must be a str.
    #[test]
    fn get_many_at_reads_at_most_one_name_past_the_host_limit() {
        let passed = |names: &str| {
            take_calls();
            let src = format!("def invoke(i):\n    obj.get_many_at('p', {names})\n    return 'ok'\n");
            let result = run(src.as_bytes(), b"").map(|_| ());
            (result, take_calls())
        };
        let want = |names: Vec<String>| vec![call("object::get_many_at", &["p", &format!("{names:?}")])];
        for (n, read) in [(2048, 2048), (2049, 2049), (5000, 2049)] {
            let (result, calls) = passed(&format!("['p' + str(j) for j in range({n})]"));
            result.unwrap_or_else(|e| panic!("{n} names: {e:?}"));
            assert_eq!(calls, want((0..read).map(|j| format!("p{j}")).collect()), "{n} names");
        }
        let (result, calls) = passed("['x'] * 2048 + [1]");
        assert_eq!(result.expect_err("the 2049th name is checked").code, "invalid-input");
        assert_eq!(calls, vec![]);
        let (result, calls) = passed("['x'] * 2049 + [1]");
        result.unwrap_or_else(|e| panic!("a name past the bound is not read: {e:?}"));
        assert_eq!(calls, want(vec!["x".to_string(); 2049]));
    }

    /// A bad argument is a catchable `invalid-input` raised before any import.
    #[test]
    fn get_many_at_refuses_bad_arguments() {
        let cases: &[&str] = &[
            "obj.get_many_at()",
            "obj.get_many_at('p')",
            "obj.get_many_at(names=['a'])",
            "obj.get_many_at(None, ['a'])",
            "obj.get_many_at(1, ['a'])",
            "obj.get_many_at('p', None)",
            "obj.get_many_at('p', 'abc')",
            "obj.get_many_at('p', 5)",
            "obj.get_many_at('p', {'a': 1})",
            "obj.get_many_at('p', {'a'})",
            "obj.get_many_at('p', ['a', 1])",
            "obj.get_many_at('p', [None])",
            "obj.get_many_at('p', (b'a',))",
            "obj.get_many_at('p', ['a'], 'x')",
            "obj.get_many_at('p', ['a'], bogus=1)",
            "obj.get_many_at('p', ['a'], path='q')",
        ];
        for src in cases {
            take_calls();
            let caught = format!(
                "def invoke(i):\n    try:\n        {src}\n        return 'no-error'\n    except Exception as e:\n        return 'caught:' + str(e)\n"
            );
            let out = run(caught.as_bytes(), b"").unwrap_or_else(|e| panic!("{src}: {e:?}"));
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with("caught:") && out.contains("invalid-input"), "{src}: {out}");
            let uncaught = format!("def invoke(i):\n    {src}\n    return 'no-error'\n");
            let e = run(uncaught.as_bytes(), b"").expect_err(src);
            assert_eq!(e.code, "invalid-input", "{src}: {e:?}");
            assert_eq!(take_calls(), vec![], "{src}: an import was reached");
        }
    }

    /// `obj.query_select` returns the page shape of `obj.query`.
    #[test]
    fn query_select_returns_the_page_shape_of_query() {
        super::test_host::set_row("a/1", "x", "val");
        let out = run(
            b"def invoke(i):\n    p = obj.query_select('a/', ['x'])\n    r = p.objects[0]\n    return [r.path, r.properties['x'], r.order_value, p.cursor.path, p.cursor.order_value]\n",
            b"",
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), r#"["a/1","val","a/1","a/1","a/1"]"#);
    }

    /// A row of `query_select` holds each property the host sent, whatever its name.
    #[test]
    fn a_query_row_holds_every_property() {
        for name in ["__proto__", "constructor", "__class__", "keys"] {
            super::test_host::set_row("a/1", name, "val");
            let out =
                run(b"def invoke(i):\n    return obj.query_select('a/', []).objects[0].properties\n", b"").unwrap();
            assert_eq!(String::from_utf8(out).unwrap(), format!(r#"{{"{name}":"val"}}"#));
        }
    }

    /// Host double canned values/errors and typed `json` property-value parsing/round-trip (#859).
    #[test]
    fn host_double_and_json_property_values() {
        use super::test_host::{set_error, set_json, set_text};
        // restact#859: `query_page_to_monty` converts both row property-values and the row's
        // order-value (both `property-value` in wit/object.wit); an unparsable `json` in either is
        // `invalid-input`, not a `str`. The cursor's order_value is a plain string, so it is exempt.
        use super::{object, query_page_to_monty};

        // Canned values from host double.
        // The double's canned values reach the script, so a valid call's result is checked too.
        set_text(Some("hello"));
        let out = run(b"def invoke(i):\n    return obj.get('k') + caller.claim('c')\n", b"").unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "hellohello");
        assert_eq!(take_calls(), vec![call("object::get", &["k"]), call("identity::claim", &["c"])]);
        set_text(None);

        // #859: unparsable `json` property-value raises invalid-input (uncaught and caught).
        // restact#859: a `json` property-value the runner cannot parse is `invalid-input` (the JS
        // runner also raises, but untagged, so it surfaces as `script-error`), never a plain `str`
        // (which a read-modify-write would store back as a string). The host never emits one today,
        // so the double supplies it verbatim.
        for (label, bad) in [("truncated", "{\"a\":"), ("garbage", "not json"), ("empty", "")] {
            for read in ["obj.get('k')", "obj.get_at('p', 'k')"] {
                set_json(Some(bad));
                take_calls();
                // Uncaught: the invocation fails with the code.
                let src = format!("def invoke(i):\n    return {read}\n");
                let e = run(src.as_bytes(), b"")
                    .expect_err(&format!("{label} {read}: returned a value instead of failing"));
                assert_eq!(e.code, "invalid-input", "{label} {read}: {e:?}");
                // Caught: the script sees an exception naming the code, not a str.
                let src = format!(
                    "def invoke(i):\n    try:\n        v = {read}\n        return 'no-error:' + str(v)\n    except Exception as e:\n        return 'caught:' + str(e)\n"
                );
                let out = String::from_utf8(run(src.as_bytes(), b"").unwrap()).unwrap();
                assert!(out.starts_with("caught:") && out.contains("invalid-input"), "{label} {read}: {out}");
            }
        }

        // #859: read-modify-write of unparsable json never reaches `object::set`.
        // restact#859: reading an unparsable `json` value and writing it back must fail before any
        // `set`, so the JSON text is never stored back as a string.
        set_json(Some("{\"a\":"));
        take_calls();
        let e =
            run(b"def invoke(i):\n    obj.set('k', obj.get('k'))\n", b"").expect_err("wrote back instead of failing");
        assert_eq!(e.code, "invalid-input", "{e:?}");
        let calls = take_calls();
        assert!(calls.iter().all(|c| c.func != "object::set"), "an object::set was reached: {calls:?}");
        set_json(None);

        // #859: query_page_to_monty rejects unparsable json in row properties and order-value.
        let page = |props: &str, order: &str| object::QueryPage {
            objects: vec![crate::bindings::rest_act::plugin::object::QueryObject {
                path: "p/1".into(),
                properties: vec![("k".into(), object::PropertyValue::Json(props.into()))],
                order_value: object::PropertyValue::Json(order.into()),
            }],
            cursor: None,
        };
        for bad in ["{\"a\":", "not json", ""] {
            let e = query_page_to_monty(page(bad, "1")).expect_err(&format!("property {bad:?}: converted"));
            assert_eq!(e.code, "invalid-input", "property {bad:?}: {e:?}");
            let e = query_page_to_monty(page("1", bad)).expect_err(&format!("order-value {bad:?}: converted"));
            assert_eq!(e.code, "invalid-input", "order-value {bad:?}: {e:?}");
        }
        // Control: valid json in both converts.
        assert!(query_page_to_monty(page("{\"a\":1}", "2")).is_ok());

        // Valid json and text round-trip.
        // Control: a valid `json` value is parsed as before (int stays int, object is a dict) and a
        // `text` value stays a `str`.
        set_json(Some("{\"b\":true,\"l\":[1,2],\"n\":5}"));
        take_calls();
        let out = run(
            b"def invoke(i):\n    v = obj.get('k')\n    return [type(v['n']) is int, v['b'] is True, len(v['l'])]\n",
            b"",
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "[true,true,2]");
        take_calls();
        run(b"def invoke(i):\n    obj.set('k', obj.get('k'))\n", b"").unwrap();
        assert_eq!(
            take_calls(),
            vec![call("object::get", &["k"]), call("object::set", &["k", "json:{\"b\":true,\"l\":[1,2],\"n\":5}"])]
        );
        set_json(None);
        set_text(Some("plain"));
        take_calls();
        let out = run(b"def invoke(i):\n    return obj.get('k')\n", b"").unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "plain");
        set_text(None);

        // Canned error propagation (kept last since `set_error` is sticky on this thread).
        take_calls();
        set_error("forbidden", "no");
        let e = run(b"def invoke(i):\n    obj.set('k', 'v')\n", b"").unwrap_err();
        assert_eq!(e.code, "forbidden", "{e:?}");
        assert_eq!(take_calls(), vec![call("object::set", &["k", "v"])]);
    }

    /// restact#752: a method call runs an import only on its own receiver. `get` on `caller`,
    /// `claim` on `obj`, and the like raise `AttributeError` and never reach a host import (the
    /// double's call log stays empty), while the same method on its own receiver does. The
    /// query row, page and shape receivers need a live host to obtain; `py-parity-test.sh`
    /// covers those.
    #[test]
    fn a_method_on_the_wrong_receiver_is_an_attribute_error() {
        let cases: &[(&str, &str)] = &[
            ("caller_get", "caller.get('a')"),
            ("caller_get_at", "caller.get_at('p', 'k')"),
            ("caller_set", "caller.set('k', 'v')"),
            ("caller_set_at", "caller.set_at('p', 'n', 'v')"),
            ("caller_set_at_if", "caller.set_at_if('p', 'n', 'v')"),
            ("caller_update_at", "caller.update_at('p', 'n', 'v')"),
            ("caller_update_at_if", "caller.update_at_if('p', 'n', 'v')"),
            ("caller_remove_at_if", "caller.remove_at_if('p', 'n', 'v')"),
            ("llm_query_select", "llm.query_select('p', [])"),
            ("caller_get_many_at", "caller.get_many_at('p', [])"),
            ("llm_get_many_at", "llm.get_many_at('p', [])"),
            ("obj_compose_limited", "obj.compose_limited('v')"),
            ("caller_get_bytes", "caller.get_bytes()"),
            ("caller_shape", "caller.shape()"),
            ("caller_path", "caller.path()"),
            ("caller_query", "caller.query()"),
            ("caller_complete", "caller.complete({})"),
            ("obj_subject", "obj.subject()"),
            ("obj_is_anonymous", "obj.is_anonymous()"),
            ("obj_roles", "obj.roles()"),
            ("obj_scopes", "obj.scopes()"),
            ("obj_groups", "obj.groups()"),
            ("obj_claim", "obj.claim('a')"),
            ("obj_invoker", "obj.invoker()"),
            ("obj_actor", "obj.actor()"),
            ("obj_complete", "obj.complete({})"),
            ("llm_get", "llm.get('a')"),
            ("llm_set", "llm.set('k', 'v')"),
            ("llm_path", "llm.path()"),
            ("llm_query", "llm.query()"),
            ("llm_subject", "llm.subject()"),
            ("llm_claim", "llm.claim('a')"),
            ("llm_actor", "llm.actor()"),
            ("caller_get_bytes_at", "caller.get_bytes_at('p')"),
            ("caller_shape_at", "caller.shape_at('p')"),
            ("class_get", "type(obj).get('a')"),
            ("caller_dot_obj", "caller.obj"),
            ("obj_dot_caller", "obj.caller"),
            ("caller_dot_compose", "caller.compose('v')"),
            // Each method answers only on its own receiver. Negative: another host object cannot be made
            // to call the setters, and `request`/`response` expose nothing else.
            ("obj_set_status", "obj.set_status(201)"),
            ("caller_set_header", "caller.set_header('a', 'b')"),
            ("llm_set_content_type", "llm.set_content_type('a')"),
            ("request_set_status", "request.set_status(201)"),
            ("response_method", "response.method()"),
            ("response_header", "response.header('a')"),
            ("request_set_header", "request.set_header('a', 'b')"),
            ("request_get", "request.get('a')"),
            ("response_set", "response.set('a', 'b')"),
            ("obj_method", "obj.method()"),
            ("caller_header", "caller.header('a')"),
            ("request_dot_response", "request.response"),
            // `api_root` is a bare function of every verb, and a method of no host object.
            ("request_api_root", "request.api_root()"),
            ("obj_api_root", "obj.api_root()"),
            ("caller_api_root", "caller.api_root()"),
            ("response_dot_request", "response.request"),
        ];
        for (label, call) in cases {
            take_calls();
            let caught = format!(
                "def invoke(i):\n    try:\n        {call}\n        return 'no-error'\n    except AttributeError:\n        return 'attribute-error'\n"
            );
            let out = run(caught.as_bytes(), b"").unwrap_or_else(|e| panic!("{label}: {e:?}"));
            assert_eq!(String::from_utf8(out).unwrap(), "attribute-error", "{label}");
            let uncaught = format!("def invoke(i):\n    {call}\n    return 'no-error'\n");
            let e = run(uncaught.as_bytes(), b"").expect_err(label);
            assert_eq!(e.code, "script-error", "{label}: {e:?}");
            assert!(e.message.contains("AttributeError"), "{label}: {e:?}");
            assert_eq!(take_calls(), vec![], "{label}: an import was reached");
        }
        // `scan` is the host-call name behind `os.scandir`, not a Python Path method.
        let e = run_body("from pathlib import Path\nreturn Path('/').scan()").expect_err("no such method");
        assert_eq!(e.code, "script-error", "{e:?}");
        assert!(e.message.contains("AttributeError"), "{e:?}");

        // The same methods on their own receiver do reach the import.
        let valid: &[(&str, &str, Call)] = &[
            ("api_root", "api_root()", call("host::api_root", &[])),
            ("obj_get", "obj.get('a')", call("object::get", &["a"])),
            ("obj_set", "obj.set('k', 'v')", call("object::set", &["k", "v"])),
            ("obj_path", "obj.path()", call("object::path", &[])),
            ("obj_shape", "obj.shape()", call("object::shape", &[])),
            ("caller_claim", "caller.claim('a')", call("identity::claim", &["a"])),
            ("caller_subject", "caller.subject()", call("identity::subject", &[])),
            ("caller_actor", "caller.actor()", call("identity::actor", &[])),
        ];
        for (label, src, want) in valid {
            assert_eq!(recorded(label, src), vec![want.clone()], "{label}");
        }
    }

    /// restact#198: ambient-authority builtins, sleep, OS/fs calls (including monty 1.4
    /// additions) are refused as uncatchable aborts; unknown module imports raise a catchable
    /// `ModuleNotFoundError`.
    #[test]
    fn sandbox_os_and_import_refusals() {
        // restact#198: ambient-authority builtins and imports are refused (never reach the host). The clock and
        // unseeded random are not ambient authority: they read the guest's WASI clock and entropy (restactd#2199).
        for body in [
            "return open('/etc/passwd').read()",
            "return __import__('os')",
            // monty 1.4.0 implements eval/exec inside the VM (below), but what they
            // compile gets no more reach than the script itself.
            "return eval(\"open('/etc/passwd')\")",
            "exec('import socket')\n    return 'x'",
            "return eval(\"__import__('os')\")",
            "import time\n    time.sleep(0)\n    return 'x'",
            "import socket\n    return 'x'",
            "import subprocess\n    return 'x'",
        ] {
            let script = format!("def invoke(i):\n    {body}\n");
            let e = run(script.as_bytes(), b"").expect_err(&format!("must be refused: {body}"));
            assert_eq!(e.code, "script-error", "{body}: {e:?}");
            assert!(e.message.contains("Error") || e.message.contains("unsupported"), "{body}: not a refusal: {e:?}");
        }
        // monty 1.4.0 runs eval()/exec() in the same VM, under the same limits and the
        // same name resolution: a snippet resolves exactly the names the script can.
        assert_eq!(run(b"def invoke(i):\n    return str(eval('1+2'))\n", b"").unwrap(), b"3");
        let e = run(b"def invoke(i):\n    return eval('not_a_name')\n", b"").expect_err("undefined");
        assert!(e.message.contains("NameError"), "{e:?}");
        // Positive control: the same entry shape works when the script is benign.
        assert_eq!(run(b"def invoke(i):\n    return 'ok'\n", b"").unwrap(), b"ok");

        // A sleep inside `exec` with a dict namespace is refused by the OS policy (a real refusal, not a NameError);
        // the clock and unseeded random work there as at the top level (restactd#2199), and an explicit seed too.
        let script =
            b"def invoke(i):\n    d = {}\n    exec('import time\\ntime.sleep(0)', d)\n    return str(d.get('r'))\n";
        let e = run(script, b"").expect_err("a sleep in exec must be refused");
        assert_eq!(e.code, "script-error", "{e:?}");
        assert_eq!(e.message, "unsupported operation (os/filesystem)");
        let seeded = b"def invoke(i):\n    d = {}\n    exec('import random\\nrandom.seed(1)\\nr = str(random.random())', d)\n    return d['r']\n";
        assert_eq!(run(seeded, b"").unwrap(), b"0.13436424411240122");
        for snippet in ["import time\\nr = time.time() > 0", "import random\\nr = 0 <= random.random() < 1"] {
            let script =
                format!("def invoke(i):\n    d = {{}}\n    exec('{snippet}', d)\n    return str(d.get('r'))\n");
            assert_eq!(run(script.as_bytes(), b"").unwrap(), b"True", "{snippet}");
        }

        // Filesystem, env, entropy and monty 1.4 OS calls are refused as uncatchable aborts.
        // The OS-shaped operations monty 1.4 adds (scandir/walk/glob, the os.path stat family,
        // expanduser/expandvars, open's newline, tomllib.load) are refused the same way.
        assert_refused_as_uncatchable_abort(&[
            "return open('/etc/passwd').read()",
            "from pathlib import Path\nreturn Path('/etc/passwd').read_text()",
            "import os\nreturn str(os.listdir('/'))",
            "from pathlib import Path\nreturn str(list(Path('/').iterdir()))",
            "import os\nreturn str(os.getenv('HOME'))",
            "import os\nreturn str(os.environ)",
            "import os\nreturn str(os.urandom(8))",
            "import json\nreturn str(json.load(open('/x')))",
            "return open('/etc/passwd', newline='').read()",
            "import os\nreturn str(os.scandir('/'))",
            "import os\nreturn str(list(os.walk('/')))",
            "from pathlib import Path\nreturn str(list(Path('/').glob('*')))",
            "from pathlib import Path\nreturn str(list(Path('/').rglob('*')))",
            "from pathlib import Path\nreturn str(list(Path('/').walk()))",
            "import os\nreturn str(os.path.exists('/etc/passwd'))",
            "import os\nreturn str(os.path.isfile('/etc/passwd'))",
            "import os\nreturn str(os.path.isdir('/etc/passwd'))",
            "import os\nreturn str(os.path.islink('/etc/passwd'))",
            "import os\nreturn str(os.path.getsize('/etc/passwd'))",
            "import os\nreturn os.path.realpath('/etc/../etc')",
            "import os\nreturn os.path.expanduser('~')",
            "import os\nreturn os.path.expandvars('$HOME')",
            "import tomllib\nreturn str(tomllib.load(open('/x', 'rb')))",
        ]);

        // Unknown module imports raise a catchable `ModuleNotFoundError`; built-in modules still import.
        // An unknown module is a catchable `ModuleNotFoundError` (the only OS call the runner
        // answers), so the optional-import idiom works. Importing never yields a module.
        for module in ["socket", "importlib", "subprocess"] {
            let e = run_body(&format!("import {module}\nreturn 'x'")).expect_err(module);
            assert_eq!(e.code, "script-error", "{module}: {e:?}");
            assert!(e.message.contains(&format!("ModuleNotFoundError: No module named '{module}'")), "{module}: {e:?}");
            let caught =
                format!("try:\n    import {module}\nexcept ImportError:\n    return 'caught'\nreturn 'imported'");
            assert_eq!(run_body(&caught).unwrap(), b"caught", "{module}");
        }
        let e = run_body("exec('import socket')\nreturn 'x'").expect_err("exec import");
        assert!(e.message.contains("ModuleNotFoundError: No module named 'socket'"), "{e:?}");
        assert_eq!(
            run_body("try:\n    exec('import socket')\nexcept ImportError:\n    return 'caught'\nreturn 'imported'")
                .unwrap(),
            b"caught"
        );
        let e = run_body("from numpy import x\nreturn 'x'").expect_err("from-import");
        assert!(e.message.contains("ModuleNotFoundError: No module named 'numpy'"), "{e:?}");
        assert_eq!(
            run_body("try:\n    from numpy import x\nexcept ImportError:\n    return 'caught'\nreturn 'imported'")
                .unwrap(),
            b"caught"
        );
        // The built-in modules still import (positive control).
        assert_eq!(run_body("import json\nreturn json.dumps([1])").unwrap(), b"[1]");
    }

    /// Memory limits (list one-shot, gradual string growth, `json.dumps` past heap cap, and
    /// `decimal` precision bound) raise catchable `MemoryError`s.
    #[test]
    fn memory_and_resource_limits_are_enforced() {
        // The memory limit reads monty-alloc's live-byte count (the `#[global_allocator]`
        // above). The one-shot case is also caught by monty's own pre-allocation size check,
        // so it passes without the allocator; the gradual case below only trips when the
        // allocator feeds the live-byte count.
        let e = run(b"def invoke(i):\n    x = [0] * 50000000\n    return str(len(x))\n", b"")
            .expect_err("a 50M-element list is over the 24 MiB heap cap");
        assert_eq!(e.code, "script-error", "{e:?}");
        assert!(e.message.contains("MemoryError"), "{e:?}");

        let e = run(
            b"def invoke(i):\n    xs = []\n    for n in range(40000):\n        xs.append('x' * 1024 + str(n))\n    return str(len(xs))\n",
            b"",
        )
        .expect_err("40,000 1 KB strings are over the 24 MiB heap cap");
        assert_eq!(e.code, "script-error", "{e:?}");
        assert!(e.message.contains("MemoryError"), "{e:?}");

        // A ~60 MB `json.dumps` structure exceeds the 24 MiB heap cap: it must raise `MemoryError` (as
        // `[0] * 10**9` does) instead of building the string.
        // json.dumps past heap cap (#454).
        // Root cause (fixed in monty 1.4): 1.1.0 json.dumps never checks the allocation tracker, and the string is freed before the next checkpoint.
        let small = run(b"import json\ndef invoke(i):\n    return len(json.dumps([[0] * 10] * 10))\n", b"")
            .expect("control: a small json.dumps must work");
        assert_eq!(String::from_utf8(small).unwrap(), "320");
        let msg = catchable_error("import json\ndef invoke(i):\n    return len(json.dumps([[0] * 1000] * 20000))\n");
        assert!(msg.contains("MemoryError"), "wanted a MemoryError, got: {msg}");

        // decimal arithmetic, $repr rendering, and memory bound.
        // decimal (monty 1.4): arithmetic works, a returned Decimal renders as `$repr`, and a
        // precision past the heap cap raises `MemoryError` rather than allocating.
        let out = run_body("import decimal\nreturn decimal.Decimal(1) / decimal.Decimal(3)").unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with(r#"{"$repr":"Decimal('0.3333"#), "{out}");
        let e = run_body("import decimal\ndecimal.getcontext().prec = 10**9\nreturn str(decimal.Decimal(2).sqrt())")
            .expect_err("a 10**9-digit sqrt is over the heap cap");
        assert_eq!(e.code, "script-error", "{e:?}");
        assert!(e.message.contains("MemoryError"), "{e:?}");
    }

    /// restactd#2172: a run that starts on another thread must not hide what this one already holds, so the
    /// over-cap script is refused every time while a second thread keeps starting runs.
    #[test]
    fn heap_cap_holds_while_another_thread_starts_runs() {
        use std::sync::atomic::{AtomicBool, Ordering as O};
        use std::sync::Arc;
        /// Stops the background loop when dropped, so a panic below cannot leave it running.
        struct Stop(Arc<AtomicBool>);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.store(true, O::Relaxed);
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let guard = Stop(stop.clone());
        let other = std::thread::spawn(move || {
            while !stop.load(O::Relaxed) {
                let _ = run(b"def invoke(i):\n    return 'x'\n", b"");
                std::thread::yield_now();
            }
        });
        let script = b"def invoke(i):\n    xs = []\n    for n in range(40000):\n        xs.append('x' * 1024 + str(n))\n    return str(len(xs))\n";
        for _ in 0..8 {
            let e = run(script, b"").expect_err("40,000 1 KB strings are over the 24 MiB heap cap");
            assert!(e.message.contains("MemoryError"), "{e:?}");
        }
        drop(guard);
        other.join().expect("the second thread must not panic");
    }

    /// Natural-form JSON return rendering, pure Python stdlib surface, validate rules, and dataclasses.
    #[test]
    fn return_rendering_validation_and_pure_python_surface() {
        let j = |pre: &str, body: &str| {
            let script = format!("{pre}\ndef invoke(i):\n    return {body}\n");
            String::from_utf8(run(script.as_bytes(), b"").unwrap()).unwrap()
        };
        let p = |body: &str| j("", body);
        let dt = "import datetime";
        let cases: &[(&str, &str, &str)] = &[
            ("", "{'b': [1, 2.5, True, None], 'a': 'x'}", r#"{"b":[1,2.5,true,null],"a":"x"}"#),
            ("", "(1, 2)", r#"{"$tuple":[1,2]}"#),
            ("", "{1: 'a'}", r#"{"$dict":[[1,"a"]]}"#),
            ("", "{1, 2}", r#"{"$set":[1,2]}"#),
            ("", "frozenset([1])", r#"{"$frozenset":[1]}"#),
            ("", "float('nan')", r#"{"$float":"nan"}"#),
            ("", "float('-inf')", r#"{"$float":"-inf"}"#),
            ("", "b'hi'", "hi"),
            ("", "[b'hi']", r#"[{"$bytes":[104,105]}]"#),
            ("", "2 ** 70", "1180591620717411303424"),
            ("", "...", r#"{"$ellipsis":"..."}"#),
            (dt, "datetime.date(2024, 1, 2)", r#"{"year":2024,"month":1,"day":2}"#),
            (dt, "{'d': datetime.date(2024, 1, 2)}", r#"{"d":{"year":2024,"month":1,"day":2}}"#),
            (
                dt,
                "datetime.datetime(2024, 1, 2, 3, 4, 5, 6)",
                // The natural-form JSON rendering of a returned value: every shape the former
                // `JsonMontyObject` mapping produced.
                r#"{"year":2024,"month":1,"day":2,"hour":3,"minute":4,"second":5,"microsecond":6,"offset_seconds":null,"timezone_name":null}"#,
            ),
            (dt, "datetime.timedelta(days=1, seconds=2, microseconds=3)", r#"{"days":1,"seconds":2,"microseconds":3}"#),
            (dt, "datetime.timezone(datetime.timedelta(hours=1))", r#"{"offset_seconds":3600,"name":null}"#),
            ("", "ValueError('bad')", r#"{"$exception":{"type":"ValueError","arg":"bad"}}"#),
            ("", "int", r#"{"$type":"int"}"#),
            ("", "len", r#"{"$builtin":"len"}"#),
            ("", "log", r#"{"$function":"log"}"#),
            (
                "from collections import namedtuple\nPt = namedtuple('Pt', ['x', 'y'])",
                "Pt(1, 2)",
                r#"{"$namedtuple":{"x":1,"y":2},"name":"Pt"}"#,
            ),
            ("a = []\na.append(a)", "a", r#"[{"$cycle":"[...]"}]"#),
        ];
        for (pre, body, want) in cases {
            let got = if pre.is_empty() { p(body) } else { j(pre, body) };
            assert_eq!(got, *want, "{body}");
        }

        // validate accepts class and match, refuses yield.
        // `match` compiles (monty 1.4); generators (`yield`) are still refused at upload; classes compile.
        assert!(validate(b"class A:\n    pass\ndef invoke(i):\n    return 1\n").is_ok());
        assert!(validate(b"def invoke(i):\n    match 1:\n        case 1:\n            return 2\n").is_ok());
        let y = validate(b"def invoke(i):\n    yield 1\n").expect_err("yield");
        assert_eq!(y.code, "syntax-error");

        // Pure stdlib surface (monty 1.4).
        let out = |body: &str| String::from_utf8(run_body(body).unwrap()).unwrap();
        assert_eq!(
            out("import hashlib\nreturn hashlib.sha256(b'abc').hexdigest()"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        for absent in ["file_digest", "scrypt"] {
            let e = run_body(&format!("import hashlib\nreturn str(hashlib.{absent})")).expect_err(absent);
            assert!(e.message.contains("AttributeError"), "{absent}: {e:?}");
        }
        assert_eq!(out("import csv\nreturn str(list(csv.reader(['a,b', 'c,d'])))"), "[['a', 'b'], ['c', 'd']]");
        assert_eq!(out("import bisect\nreturn str(bisect.bisect_left([1, 3, 5], 3))"), "1");
        assert_eq!(out("import tomllib\nreturn str(tomllib.loads('a = 1')['a'])"), "1");
        assert_eq!(out("match 2:\n    case 1:\n        return 'one'\n    case 2:\n        return 'two'"), "two");
        assert_eq!(out("import os\nreturn os.path.join('a', 'b')"), "a/b");
        assert_eq!(out("import os\nreturn os.getcwd()"), "/");

        // Dataclass field default and default_factory.
        // A script may define its own dataclass with `field(default=...)` and
        // `field(default_factory=list)`; each instance gets its own factory-made list.
        let d = b"from dataclasses import dataclass, field\n@dataclass\nclass P:\n    x: int = field(default=5)\ndef invoke(i):\n    return str(P().x)\n";
        assert_eq!(run(d, b"").unwrap(), b"5");
        let f = b"from dataclasses import dataclass, field\n@dataclass\nclass P:\n    x: list = field(default_factory=list)\ndef invoke(i):\n    p = P()\n    p.x.append(1)\n    return str(P().x) + str(p.x)\n";
        assert_eq!(run(f, b"").unwrap(), b"[][1]");
    }

    /// restact#558: `llm.complete` argument validation (malformed fields, None optionals, non-dict/arity)
    /// and valid dispatch forms.
    #[test]
    fn llm_complete_argument_validation_and_dispatch() {
        // restact#558: `llm.complete`'s argument reader refuses a malformed request with the
        // `invalid-input` code and names the field, before any host call (the host
        // double records any call that gets through, so its log must stay empty). Same rules
        // as the JavaScript binding's `read_completion_request`.
        let good = r#"[{"role": "user", "content": "hi"}]"#;
        let c = r#""connector": "ws/1/connectors/c""#;
        for (req, field) in [
            (format!(r#"{{"messages": {good}}}"#), "connector"),
            (format!(r#"{{"connector": None, "messages": {good}}}"#), "connector"),
            (format!(r#"{{"connector": 5, "messages": {good}}}"#), "connector"),
            (format!(r#"{{{c}}}"#), "messages"),
            (format!(r#"{{{c}, "messages": None}}"#), "messages"),
            (format!(r#"{{{c}, "messages": []}}"#), "messages"),
            (format!(r#"{{{c}, "messages": "hi"}}"#), "messages"),
            (format!(r#"{{{c}, "messages": ["hi"]}}"#), "messages"),
            (format!(r#"{{{c}, "messages": [{{"content": "hi"}}]}}"#), "role"),
            (format!(r#"{{{c}, "messages": [{{"role": 1, "content": "hi"}}]}}"#), "role"),
            (format!(r#"{{{c}, "messages": [{{"role": "user"}}]}}"#), "content"),
            (format!(r#"{{{c}, "messages": [{{"role": "user", "content": 7}}]}}"#), "content"),
            (format!(r#"{{{c}, "messages": {good}, "system": 5}}"#), "system"),
            (format!(r#"{{{c}, "messages": {good}, "model": 5}}"#), "model"),
            (format!(r#"{{{c}, "messages": {good}, "max_output_tokens": "x"}}"#), "max_output_tokens"),
            (format!(r#"{{{c}, "messages": {good}, "max_output_tokens": -1}}"#), "max_output_tokens"),
            (format!(r#"{{{c}, "messages": {good}, "temperature": "hot"}}"#), "temperature"),
            // `None` counts as left out, so a request whose optional members are all `None` fails on the first
            // genuinely missing member (the reader checks `connector`, then the optionals, then `messages`), not on a
            // type complaint about a `None`.
            (r#"{"connector": "ws/1/connectors/c", "system": None, "model": None, "max_output_tokens": None, "temperature": None}"#.to_string(), "messages"),
        ] {
            let script = format!("def invoke(i):\n    return llm.complete({req})\n");
            let e = run(script.as_bytes(), b"").expect_err(&format!("must be refused: {req}"));
            assert_eq!(e.code, "invalid-input", "{req}: {e:?}");
            assert!(e.message.contains(field), "{req}: the detail must name `{field}`: {e:?}");
            assert_eq!(take_calls(), vec![], "{req}: reached the host");
        }

        // restact#558: a call that is not one dict argument never reaches the host either, and an
        // extra positional, an unknown keyword or the argument given twice is refused too. The
        // keyword is the WIT name, `req`.
        let ok = r#"{"connector": "ws/1/connectors/c", "messages": [{"role": "user", "content": "hi"}]}"#;
        for src in [
            "llm.complete()".to_string(),
            "llm.complete('hi')".into(),
            "llm.complete(['hi'])".into(),
            "llm.complete(None)".into(),
            "llm.complete(1, 2)".into(),
            format!("llm.complete({ok}, 2)"),
            format!("llm.complete({ok}, {ok})"),
            format!("llm.complete({ok}, bogus=1)"),
            format!("llm.complete(req={ok}, bogus=1)"),
            format!("llm.complete({ok}, req={ok})"),
            "llm.complete(bogus=1)".into(),
        ] {
            let script = format!("def invoke(i):\n    return {src}\n");
            let e = run(script.as_bytes(), b"").expect_err(&format!("must be refused: {src}"));
            assert_eq!(e.code, "invalid-input", "{src}: {e:?}");
            assert_eq!(take_calls(), vec![], "{src}: reached the host");
        }
        // The valid forms reach the host once, with the connector.
        for src in [format!("llm.complete({ok})"), format!("llm.complete(req={ok})")] {
            let script = format!("def invoke(i):\n    return {src}\n");
            let _ = run(script.as_bytes(), b"");
            assert_eq!(take_calls(), vec![call("llm::complete", &["ws/1/connectors/c"])], "{src}");
        }
    }

    /// ADR-0126: `binary_result` maps Some -> BinaryValue, None -> None, prefix tag -> catchable
    /// memory-limit refusal, non-prefix tag -> plain value.
    /// ADR-0126: the detail the host writes into a `memory-limit` refusal (host constants only).
    const DETAIL: &str = "binary value is over the 6291456-byte read limit for script verbs \
        (a quarter of the 24 MiB script heap); read it from a compiled verb";
    const TAG: &str = "\u{1}restact-host-error\u{1}";

    #[test]
    fn binary_result_mapping_and_tagged_refusal() {
        // A value crosses as `BinaryValue(content_type, data)`: a named tuple of a `str` and `bytes`,
        // so `ct, data = obj.get_bytes()` unpacks. (This drives `binary_result`, the seam
        // `get_bytes`/`get_bytes_at` return through, directly rather than through the host double.)
        let bytes = vec![0x89, b'P', b'N', b'G', 0, 255];
        match super::binary_result(Some(("image/png".to_string(), bytes.clone()))) {
            super::ExtFunctionResult::Return(v) => {
                let want = MontyObject::named_tuple(
                    "BinaryValue",
                    ["content_type", "data"],
                    [MontyObject::string("image/png"), MontyObject::bytes(bytes)],
                );
                assert_eq!(v, want);
            }
            _ => panic!("a value must be returned, not raised"),
        }
        // An empty value is still a value, not None.
        match super::binary_result(Some(("application/octet-stream".to_string(), vec![]))) {
            super::ExtFunctionResult::Return(v) => assert_ne!(v, MontyObject::none()),
            _ => panic!("an empty value must be returned"),
        }
        match super::binary_result(None) {
            super::ExtFunctionResult::Return(v) => assert_eq!(v, MontyObject::none()),
            _ => panic!("none must be returned as None"),
        }
        // A refusal (a content type that starts with the host-error tag) is raised, catchably, with
        // the code and detail the tag carries; it is never returned as a value.
        match super::binary_result(Some((format!("{TAG}memory-limit\u{1}{DETAIL}"), vec![]))) {
            super::ExtFunctionResult::Error(e) => {
                // The message carries the tag, so a script can test `"memory-limit" in str(e)` ...
                let shown = e.message().unwrap_or_default().to_string();
                assert!(shown.contains("memory-limit") && shown.contains("compiled verb"), "{shown:?}");
                // ... and, uncaught, the original code and detail reach the invocation error.
                let ie = super::exc_to_err(&e);
                assert_eq!(ie.code, "memory-limit");
                assert_eq!(ie.message, DETAIL);
            }
            _ => panic!("a refusal must be raised, not returned"),
        }
        // The tag is recognised at the START of the content type only.
        let ct = format!("image/png; note={TAG}memory-limit\u{1}x");
        match super::binary_result(Some((ct, vec![1, 2]))) {
            super::ExtFunctionResult::Return(v) => assert_ne!(v, MontyObject::none()),
            _ => panic!("a value that merely mentions the tag is a value"),
        }
    }

    /// restactd#2199: the clock and an unseeded `random` work, in UTC (sleep and `os.urandom` stay in the refusal test). This runs
    /// natively, so it reads the OS clock and entropy; `py_clock_entropy_tests` in the host runs it over WASI.
    #[test]
    fn the_clock_and_unseeded_random_work_in_utc() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let text = |body: &str| String::from_utf8(run_body(body).unwrap_or_else(|e| panic!("{body}: {e:?}"))).unwrap();
        let t: f64 = text("import time\nreturn str(time.time())").parse().unwrap();
        assert!((t - now).abs() < 120.0, "time.time() {t} is not the clock's {now}");
        let ns: f64 = text("import time\nreturn str(time.time_ns())").parse().unwrap();
        assert!((ns / 1e9 - now).abs() < 120.0, "time.time_ns() {ns}");
        assert_eq!(text("import time\nreturn str(time.monotonic() > 0)"), "True");
        let year = text("import datetime\nreturn str(datetime.datetime.now().year)");
        let utc_year = text("import datetime\nreturn str(datetime.datetime.now(datetime.timezone.utc).year)");
        assert_eq!(year, utc_year, "naive now() is UTC");
        let zone = "import time, datetime\nreturn str((time.timezone, time.tzname[0], datetime.datetime.now().astimezone().tzname(), time.process_time()))";
        assert_eq!(text(zone), "(0, 'UTC', 'UTC', 0.0)");
        assert!(year.parse::<i32>().unwrap() >= 2026, "{year}");
        assert_eq!(text("import datetime\nreturn str(datetime.date.today().year)"), year);
        // Unseeded random, the module generator and a fresh instance, draws a fresh state per run.
        let draw = "import random\nreturn str(random.random()) + ' ' + str(random.Random().getrandbits(64))";
        let (a, b) = (text(draw), text(draw));
        assert_ne!(a, b, "two runs must not share an unseeded state");
        assert_eq!(text("import random\nx = random.random()\nreturn str(0 <= x < 1)"), "True");
        // An explicit seed gives CPython's sequence.
        assert_eq!(text("import random\nrandom.seed(1)\nreturn str(random.random())"), "0.13436424411240122");
    }

    /// Run `body` as the whole of `invoke(i)`, indented.
    fn run_body(body: &str) -> Result<Vec<u8>, super::InvocationError> {
        let script = format!("def invoke(i):\n    {}\n", body.replace('\n', "\n    "));
        run(script.as_bytes(), b"")
    }

    /// Every snippet must abort with the fixed OS refusal, and the abort must not be catchable.
    fn assert_refused_as_uncatchable_abort(bodies: &[&str]) {
        const REFUSAL: &str = "unsupported operation (os/filesystem)";
        let mut bad: Vec<String> = Vec::new();
        for body in bodies {
            match run_body(body) {
                Ok(out) => bad.push(format!("{body}: returned {} bytes", out.len())),
                Err(e) if e.code == "script-error" && e.message == REFUSAL => {}
                Err(e) => bad.push(format!("{body}: not the refusal: {e:?}")),
            }
            let wrapped = format!("try:\n    {}\nexcept Exception:\n    return 'caught'", body.replace('\n', "\n    "));
            match run_body(&wrapped) {
                Ok(out) if out == b"caught" => bad.push(format!("{body}: the refusal was caught")),
                Ok(_) => {}
                Err(e) if e.message == REFUSAL => {}
                Err(e) => bad.push(format!("{body} (wrapped): not the refusal: {e:?}")),
            }
        }
        assert!(bad.is_empty(), "{} snippet(s) not refused as an abort:\n{}", bad.len(), bad.join("\n"));
    }

    // restact#454: the runner's own limits must stop these two on a native build, where there is
    // no wasm Store limiter or stack guard behind them. Under wasm the outer limits trap both;
    // these pin that the runner reports a catchable Python error instead of relying on them.
    /// The error text of a run that must fail.
    /// The error text of a run that must fail, with the controls that make the failure mean
    /// something: the same shape of script with small inputs succeeds.
    fn catchable_error(script: &str) -> String {
        match run(script.as_bytes(), b"") {
            Ok(out) => panic!("must fail with a catchable error, returned {} bytes", out.len()),
            Err(e) => {
                assert_eq!(e.code, "script-error", "a catchable Python error, not a host fault: {e:?}");
                e.message
            }
        }
    }

    /// `eval` of a 6 MB source must fail with a catchable error (a `RecursionError`, `MemoryError`
    /// or `SyntaxError`), not overflow the native stack in the parser.
    // Cause seen on 1.1.0: left-leaning binary chains are not bounded, so dropping the deep AST overflows the native stack.
    #[test]
    #[ignore = "first seen on monty 1.1.0 (restact#454); not re-run on 1.4.0 because the run aborts with a stack overflow"]
    fn eval_of_a_six_megabyte_source_is_a_catchable_error() {
        let small = run(b"def invoke(i):\n    return eval('1+1')\n", b"").expect("control: a small eval must work");
        assert_eq!(String::from_utf8(small).unwrap(), "2");
        // 3,000,000 repetitions of "1+" is 6 MB of source and nests as deep as a left-leaning
        // binary expression tree.
        let msg = catchable_error("def invoke(i):\n    return eval('1+' * 3000000 + '1')\n");
        assert!(
            ["RecursionError", "MemoryError", "SyntaxError"].iter().any(|k| msg.contains(k)),
            "wanted a RecursionError, MemoryError or SyntaxError, got: {msg}"
        );
    }

    // ---- HTTP-shaped verbs: frame mode 0x03, `handle`, `request` and `response` (ADR-0161 D16) ----

    const FRAME_HTTP: u8 = 0x03;

    /// Run `script` as the runner would for an HTTP verb (`0x03`) or any other verb (`0x01`),
    /// through the component entry point, so the frame's mode is what decides.
    fn framed(mode: u8, script: &str, input: &str) -> Result<Vec<u8>, super::InvocationError> {
        use super::{Component, Guest};
        take_calls();
        <Component as Guest>::invoke(frame(mode, script.as_bytes(), input.as_bytes()))
    }

    fn http(script: &str) -> Result<Vec<u8>, super::InvocationError> {
        framed(FRAME_HTTP, script, "")
    }

    /// The recorded calls with header names folded, in a stable order: the order a runner applies
    /// the members in is not part of the contract.
    fn applied() -> Vec<(String, Vec<String>)> {
        let mut v: Vec<(String, Vec<String>)> = take_calls()
            .into_iter()
            .map(|c| {
                let mut a = c.args;
                if c.func == "response::set_header" {
                    a[0] = a[0].to_ascii_lowercase();
                }
                (c.func.to_string(), a)
            })
            .collect();
        v.sort();
        v
    }

    fn pair(func: &str, args: &[&str]) -> (String, Vec<String>) {
        (func.to_string(), args.iter().map(|s| s.to_string()).collect())
    }

    /// HTTP `handle` dispatch, mode 0x01/0x03 selection, setter application, case-insensitive
    /// headers, absent/`None` members, and body rendering.
    #[test]
    fn http_handle_dispatch_and_response_application() {
        // Lead cell: status + Location + Content-Type + body.
        // The lead cell: the returned members reach the host's setters and the body is the payload.
        // `content-type` goes to the content-type setter, never to `set_header`.
        let out = http(
            "def handle(i):\n    return {'status': 201, 'headers': {'Location': '/x', 'Content-Type': 'text/csv'}, 'body': 'ok'}\n",
        )
        .unwrap();
        assert_eq!(out, b"ok");
        assert_eq!(
            applied(),
            vec![
                pair("response::set_content_type", &["text/csv"]),
                pair("response::set_header", &["location", "/x"]),
                pair("response::set_status", &["201"]),
            ]
        );

        // Case-insensitive CONTENT-TYPE header.
        // Header names match case-insensitively: `CONTENT-TYPE` is the content type too.
        http("def handle(i):\n    return {'headers': {'CONTENT-TYPE': 'text/csv'}}\n").unwrap();
        assert_eq!(applied(), vec![pair("response::set_content_type", &["text/csv"])]);

        // `handle` gets the request input, and `invoke` is not called in this mode.
        // Mode 0x03 runs `handle` with input, not `invoke`.
        let both = "def handle(i):\n    return {'body': 'h:' + i}\n\ndef invoke(i):\n    return 'invoke'\n";
        assert_eq!(framed(FRAME_HTTP, both, "in").unwrap(), b"h:in");

        // Mode 0x01 never calls `handle`.
        let both_plain = "def handle(i):\n    return 'handle'\n\ndef invoke(i):\n    return 'invoke'\n";
        assert_eq!(framed(super::FRAME_RUN, both_plain, "").unwrap(), b"invoke");
        // Mode `0x01` never looks for `handle`.
        let e = framed(super::FRAME_RUN, "def handle(i):\n    return 'x'\n", "").unwrap_err();
        assert_eq!(e.code, "script-error", "a handle alone is not an entry point in mode 1: {e:?}");

        // Binding the name is what selects `handle` here, unlike JavaScript: a value that cannot be called fails the call.
        let e = http("handle = 5\ndef invoke(i):\n    return 'invoke'\n").unwrap_err();
        assert_eq!(e.code, "script-error", "{e:?}");

        // Implicit/explicit None applies only prior setter calls.
        for s in [
            "def handle(i):\n    response.set_status(201)\n",
            "def handle(i):\n    response.set_status(201)\n    return None\n",
        ] {
            // `None` counts as `{}`, with or without an explicit return: only the setter calls apply.
            let out = http(s).unwrap();
            assert!(out.is_empty());
            assert_eq!(applied(), vec![pair("response::set_status", &["201"])]);
        }

        // Absent or None members leave prior setter calls in force.
        for s in [
            "def handle(i):\n    response.set_status(202)\n    return {'body': 'x'}\n",
            "def handle(i):\n    response.set_status(202)\n    return {'status': None, 'headers': None, 'body': 'x'}\n",
        ] {
            let out = http(s).unwrap();
            // An absent member applies nothing of its own, so an earlier setter call stays in force.
            // A member that is `None` is absent (D16 reads `None` as `undefined`), so an earlier setter stays.
            assert_eq!(out, b"x");
            assert_eq!(applied(), vec![pair("response::set_status", &["202"])]);
        }

        // Returned `body` follows `invoke`'s rendering rules.
        assert_eq!(http("def handle(i):\n    return {'body': 'text'}\n").unwrap(), b"text");
        assert_eq!(http("def handle(i):\n    return {'body': b'raw'}\n").unwrap(), b"raw");
        assert_eq!(http("def handle(i):\n    return {'body': None}\n").unwrap(), b"");
        let v: serde_json::Value =
            serde_json::from_slice(&http("def handle(i):\n    return {'body': {'a': 1}}\n").unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"a": 1}));

        // With no `handle`, `invoke` in mode 0x03 returns a plain JSON body, running no setters.
        // With no `handle`, `invoke` runs in mode 0x03 and a response-shaped dict is only a JSON body.
        let out = http("def invoke(i):\n    return {'status': 201, 'note': 1}\n").unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v, serde_json::json!({"status": 201, "note": 1}));
        assert_eq!(applied(), vec![], "no setter ran");
    }

    /// HTTP `handle` return validation: unknown keys, non-dict returns, key sanitization, and
    /// grammatical wording.
    #[test]
    fn http_handle_return_validation_and_wording() {
        // Unknown key refused before any setter runs.
        // An unknown key is `invalid-verb-response` with D16's text, before any setter is applied.
        let e = http("def handle(i):\n    return {'status': 201, 'status_code': 201}\n").unwrap_err();
        assert_eq!(e.code, "invalid-verb-response", "{e:?}");
        assert!(
            e.message.contains("handle returned 'status_code'; its keys are status, headers, body"),
            "{}",
            e.message
        );
        assert_eq!(applied(), vec![], "a refused return applies none of its members");

        // Non-dict return refused naming its type.
        for (ret, ty) in [("'text'", "str"), ("[1]", "list"), ("7", "int"), ("True", "bool"), ("1.5", "float")] {
            let e = http(&format!("def handle(i):\n    return {ret}\n")).unwrap_err();
            assert_eq!(e.code, "invalid-verb-response", "{ret}: {e:?}");
            assert!(
                e.message.contains("handle returned a")
                    && e.message.contains(ty)
                    && e.message.contains("return {status, headers, body}"),
                "{ret}: {}",
                e.message
            );
        }

        // Key echoing sanitized for oversized / control-char keys; plain token echoed verbatim.
        // A key the script chose is echoed only when it is a short token: a megabyte key, or one with
        // a newline or control character, reads "(unprintable key)", while a plain one is verbatim.
        let e = http("def handle(i):\n    return {'k' * 1000000: 1}\n").unwrap_err();
        assert_eq!(e.code, "invalid-verb-response");
        assert!(e.message.len() < 200, "{} bytes", e.message.len());
        assert!(e.message.contains("(unprintable key)"), "{}", e.message);
        let e = http("def handle(i):\n    return {'a\\'b\\n\\x01': 1}\n").unwrap_err();
        assert!(
            e.message.contains("(unprintable key)") && !e.message.contains('\u{1}') && !e.message.contains('\n'),
            "{:?}",
            e.message
        );
        let e = http("def handle(i):\n    return {'statusCode': 1}\n").unwrap_err();
        assert!(
            e.message.contains("handle returned 'statusCode'; its keys are status, headers, body"),
            "{}",
            e.message
        );

        // Grammatical articles and out-of-range big-int status wording.
        // The type word carries its article, and an out-of-range big int status is not called a non-int.
        let e = http("def handle(i):\n    return 7\n").unwrap_err();
        assert!(e.message.contains("handle returned an int; return {status, headers, body}"), "{}", e.message);
        let e = http("def handle(i):\n    return {'status': 2**70}\n").unwrap_err();
        assert!(e.message.contains("outside 0..=65535") && !e.message.contains("not an int"), "{}", e.message);
        let e = http("def handle(i):\n    return {'status': 'x'}\n").unwrap_err();
        assert!(e.message.contains("not an int"), "{}", e.message);
    }

    /// `api_root()` is a bare function in a plain frame and an HTTP frame, answers what the host does, and a
    /// script's own name wins.
    #[test]
    fn api_root_is_a_bare_function_in_every_mode() {
        use super::test_host::set_text;

        // Not "/act", so a runner that answers the value itself fails.
        set_text(Some("/restact/act"));
        let s =
            "def invoke(i):\n    return api_root() + '/orders/17'\n\ndef handle(i):\n    return {'body': invoke(i)}\n";
        for mode in [super::FRAME_RUN, FRAME_HTTP] {
            let out = framed(mode, s, "").unwrap_or_else(|e| panic!("mode {mode}: {e:?}"));
            assert_eq!(String::from_utf8(out).unwrap(), "/restact/act/orders/17", "mode {mode}");
            assert_eq!(take_calls(), vec![call("host::api_root", &[])], "mode {mode}");
        }
        set_text(None);

        let own = "def api_root():\n    return 'mine'\n\ndef invoke(i):\n    return api_root()\n\ndef handle(i):\n    return {'body': api_root()}\n";
        for mode in [super::FRAME_RUN, FRAME_HTTP] {
            assert_eq!(framed(mode, own, "").unwrap(), b"mine", "mode {mode}");
            assert_eq!(take_calls(), vec![], "mode {mode}");
        }
    }

    /// `request`/`response` globals: reach host in both modes, shadowing, strict argument checks,
    /// and host error propagation.
    #[test]
    fn http_request_and_response_globals_and_errors() {
        use super::test_host::{set_error, set_text};

        // Both globals exist in both modes and make exactly the call written.
        set_text(Some("PATCH"));
        // A module-level assignment shadows the global in both modes, and no host call is made.
        for mode in [super::FRAME_RUN, FRAME_HTTP] {
            let s = "def invoke(i):\n    response.set_status(201)\n    response.set_header('Location', '/x')\n    response.set_content_type('text/csv')\n    return request.method() + '/' + str(request.header('x-a'))\n\ndef handle(i):\n    return {'body': invoke(i)}\n";
            let out = framed(mode, s, "").unwrap_or_else(|e| panic!("mode {mode}: {e:?}"));
            assert_eq!(String::from_utf8(out).unwrap(), "PATCH/PATCH", "mode {mode}");
            assert_eq!(
                take_calls(),
                vec![
                    call("response::set_status", &["201"]),
                    call("response::set_header", &["Location", "/x"]),
                    call("response::set_content_type", &["text/csv"]),
                    call("request::method", &[]),
                    call("request::header", &["x-a"]),
                ],
                "mode {mode}"
            );
        }
        set_text(None);

        // Module-level assignment shadows globals in both modes without hitting host.
        for mode in [super::FRAME_RUN, FRAME_HTTP] {
            let s = "response = 'mine'\nrequest = 'also'\n\ndef invoke(i):\n    return response + request\n\ndef handle(i):\n    return {'body': response + request}\n";
            assert_eq!(framed(mode, s, "").unwrap(), b"minealso", "mode {mode}");
            assert_eq!(take_calls(), vec![], "mode {mode}");
        }

        // Strict argument checks raise `invalid-input` before any import.
        for (label, call_src) in [
            // Arguments are read as strictly as every other host method: a wrong call raises
            // `invalid-input` before any import is reached.
            ("status_str", "response.set_status('201')"),
            ("status_none", "response.set_status(None)"),
            ("status_negative", "response.set_status(-1)"),
            ("status_too_big", "response.set_status(70000)"),
            ("status_none_args", "response.set_status()"),
            ("status_two", "response.set_status(201, 202)"),
            ("header_one", "response.set_header('a')"),
            ("header_int", "response.set_header('a', 1)"),
            ("ctype_none", "response.set_content_type(None)"),
            ("ctype_two", "response.set_content_type('a', 'b')"),
            ("req_header_none", "request.header()"),
            ("req_header_int", "request.header(1)"),
            ("req_method_arg", "request.method(1)"),
            ("api_root_arg", "api_root('/x')"),
            ("api_root_kwarg", "api_root(prefix='/x')"),
        ] {
            take_calls();
            let e = run(format!("def invoke(i):\n    {call_src}\n    return 'ok'\n").as_bytes(), b"").expect_err(label);
            assert_eq!(e.code, "invalid-input", "{label}: {e:?}");
            assert_eq!(take_calls(), vec![], "{label}: no import was reached");
        }

        // Host error propagation for setters and request.header (kept last since `set_error` is sticky).
        // A refused setter reaches the caller with its own code and the host's detail verbatim, so the
        // spelling the host chose (`response.set_status`) is what the caller sees (M-8).
        set_error("invalid-verb-response", "response.set_status(401): not allowed");
        let e = http("def handle(i):\n    response.set_status(401)\n    return {'body': 'x'}\n").unwrap_err();
        assert_eq!(e.code, "invalid-verb-response");
        assert_eq!(e.message, "response.set_status(401): not allowed");
        // The same refusal through a returned member.
        let e = http("def handle(i):\n    return {'status': 401}\n").unwrap_err();
        assert_eq!(e.code, "invalid-verb-response", "{e:?}");
        assert_eq!(e.message, "response.set_status(401): not allowed");

        // An error from `request.header` (an undeclared name) reaches the caller with its code.
        set_error("invalid-input", "request.header('x-b') needs request_headers");
        let e = run(b"def invoke(i):\n    return request.header('x-b')\n", b"").unwrap_err();
        assert_eq!(e.code, "invalid-input");
        assert_eq!(e.message, "request.header('x-b') needs request_headers");
    }

    /// restactd#2196: an `async def` entry point is refused at upload, and a coroutine that reaches the entry
    /// point another way fails the call; neither answers a coroutine's repr.
    #[test]
    fn an_async_entry_point_is_refused() {
        for src in [
            "async def invoke(i):\n    return 1\n",
            "async def handle(req):\n    return {}\n",
            "import asyncio\n\nasync  def   invoke (i):\n    return 1\n",
            "x = 1  # a comment\nasync def invoke(i): return 1\n",
            // Both entries async: whichever mode runs, it answers a coroutine.
            "async def invoke(i):\n    return 1\nasync def handle(r):\n    return {}\n",
            // `handle ==` is a comparison, not a binding.
            "handle == 1\nasync def invoke(i):\n    return 1\n",
            // A later async def replaces a plain one.
            "def invoke(i):\n    return 1\nasync def invoke(i):\n    return 2\n",
            "def handle(r):\n    return {}\nasync def handle(r):\n    return {}\n",
        ] {
            let e = validate(src.as_bytes()).expect_err(src);
            assert_eq!(e.code, "syntax-error", "{src}");
            assert!(e.message.contains("async def"), "{src}: {}", e.message);
            assert!(e.message.contains("plain def"), "{src}: {}", e.message);
            assert!(e.message.contains("asyncio.run"), "{src}: {}", e.message);
        }
        for src in [
            "import asyncio\nasync def work(i):\n    return i\ndef invoke(i):\n    return asyncio.run(work(i))\n",
            "class C:\n    async def invoke(self, i):\n        return 1\ndef invoke(i):\n    return 1\n",
            "DOC = '''\nasync def invoke(i):\n'''\ndef invoke(i):\n    return DOC\n",
            "DOC = \"\"\"\nasync def handle(r):\n\"\"\"\ndef invoke(i):\n    return DOC\n",
            "def invoke(i):\n    return 'async def invoke(i):'\n",
            "async def invoker(i):\n    return 1\ndef invoke(i):\n    return 1\n",
            // A decorator may wrap it into a plain function; the call decides.
            "@sync\nasync def invoke(i):\n    return 1\n",
            "@sync\n# a comment\n\nasync def invoke(i):\n    return 1\n",
            // An HTTP verb's handle wins over an async invoke helper, and a plain verb's invoke over an async handle helper.
            "async def invoke(i):\n    return 1\ndef handle(r):\n    return {}\n",
            "async def handle(x):\n    return x\ndef invoke(i):\n    return 1\n",
            "async def invoke(i):\n    return 1\nhandle = make_handler()\n",
            "async def handle(r):\n    return {}\ninvoke: object = make_invoke()\n",
            // A later binding is the one the call sees.
            "async def invoke(i):\n    return 1\ninvoke = to_sync(invoke)\n",
            "async def invoke(i):\n    return 1\ndef invoke(i):\n    return 2\n",
            "async def handle(r):\n    return {}\nhandle = to_sync(handle)\n",
            "async def handle(r):\n    return {}\ndef handle(r):\n    return {}\n",
        ] {
            assert!(validate(src.as_bytes()).is_ok(), "{src}: {:?}", validate(src.as_bytes()));
        }
        // An entry point bound to a coroutine function at run time fails the call, in both modes.
        let late = b"async def work(i):\n    return 1\ninvoke = work\n";
        assert!(validate(late).is_ok());
        for http in [false, true] {
            let e = super::run_in(late, b"", http).expect_err("a coroutine is not a result");
            assert_eq!(e.code, "script-error", "http={http}");
            assert!(e.message.contains("coroutine") && e.message.contains("asyncio.run"), "http={http}: {}", e.message);
        }
        let e = super::run_in(b"async def work(r):\n    return {}\nhandle = work\n", b"", true).expect_err("handle");
        assert_eq!(e.code, "script-error");
        assert!(e.message.contains("coroutine"), "{}", e.message);
        // An asyncio.gather future is refused the same way.
        let gather = b"import asyncio\nasync def one():\n    return 1\ndef invoke(i):\n    return asyncio.gather(one(), one())\n";
        for http in [false, true] {
            let e = super::run_in(gather, b"", http).expect_err("a gather is not a result");
            assert_eq!(e.code, "script-error", "http={http}");
        }
        // A coroutine inside a returned value is still only a repr.
        let out = run(b"async def work():\n    return 1\ndef invoke(i):\n    return [work()]\n", b"").unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), r#"[{"$repr":"<coroutine object work>"}]"#);
    }
}

/// ADR-0240: `max_bytes` on `get_many_at`, `query` and `query_select`, and the refusal of an unknown key of `llm.complete`.
#[cfg(test)]
mod max_bytes_tests {
    use super::object::{PropertyValue, QueryObject};
    use super::run;
    use super::test_host::{set_many, set_page, take_calls};

    fn text(v: &str) -> PropertyValue {
        PropertyValue::Text(v.into())
    }

    fn json(v: &str) -> PropertyValue {
        PropertyValue::Json(v.into())
    }

    fn pairs(properties: &[(&str, PropertyValue)]) -> Vec<(String, PropertyValue)> {
        properties.iter().map(|(n, v)| ((*n).to_string(), v.clone())).collect()
    }

    fn row(path: &str, properties: &[(&str, PropertyValue)], order_value: PropertyValue) -> QueryObject {
        QueryObject { path: path.into(), properties: pairs(properties), order_value }
    }

    /// What `invoke` returns for `body`, as the runner serializes it.
    fn returned(body: &str) -> String {
        let script = format!("def invoke(i):\n    {body}\n");
        let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{body}: {}: {}", e.code, e.message));
        String::from_utf8(out).unwrap()
    }

    const FUNCTIONS: [&str; 3] = ["get_many_at", "query", "query_select"];

    /// A call of `function` with `extra` as its last arguments.
    fn call_of(function: &str, extra: &str) -> String {
        match function {
            "get_many_at" => format!("obj.get_many_at('p', ['a'], {extra})"),
            "query" => format!("obj.query({extra})"),
            _ => format!("obj.query_select('', ['a'], {extra})"),
        }
    }

    /// `[properties, too_large]` of the one answer or row that `function` gives for `values`.
    fn read(function: &str, values: &[(&str, PropertyValue)], max: u64) -> String {
        set_many(pairs(values));
        set_page(vec![row("t/1", values, text("t/1"))], None);
        let row = if function == "get_many_at" { "" } else { ".objects[0]" };
        let call = call_of(function, &format!("max_bytes={max}"));
        returned(&format!("a = {call}{row}\n    return [a.properties, a.too_large]"))
    }

    #[test]
    fn a_value_of_the_limit_is_returned_and_one_byte_more_is_not() {
        // Without the option the answer has no `too_large` at all.
        set_many(pairs(&[("a", text("abcde"))]));
        set_page(vec![row("t/1", &[("a", text("abcde"))], text("t/1"))], None);
        assert_eq!(returned("return obj.get_many_at('p', ['a'])"), r#"{"a":"abcde"}"#);
        for source in ["obj.query()", "obj.query_select('', ['a'])"] {
            let got = returned(&format!(
                "r = {source}.objects[0]\n    try:\n        r.too_large\n        absent = False\n    except AttributeError:\n        absent = True\n    return [absent, r.properties['a'], r.order_value]"
            ));
            assert_eq!(got, r#"[true,"abcde","t/1"]"#, "{source}");
        }
        for function in FUNCTIONS {
            let ascii = [("exact", text("abcd")), ("over", text("abcde"))];
            assert_eq!(read(function, &ascii, 4), r#"[{"exact":"abcd"},["over"]]"#, "{function}: ASCII");
            // Four bytes in two characters, and five in three.
            let two_byte = [("exact", text("\u{e9}\u{e9}")), ("over", text("\u{e9}\u{e9}x"))];
            assert_eq!(read(function, &two_byte, 4), "[{\"exact\":\"\u{e9}\u{e9}\"},[\"over\"]]", "{function}: 2-byte");
            // The JSON text as handed over is counted, its spaces included.
            let values = [("exact", json("[1,2]")), ("over", json("[1, 2]"))];
            assert_eq!(read(function, &values, 5), r#"[{"exact":[1,2]},["over"]]"#, "{function}: JSON");
            for large in [1_u64 << 40, i64::MAX as u64] {
                assert_eq!(read(function, &[("a", text("x"))], large), r#"[{"a":"x"},[]]"#, "{function}: {large}");
            }
        }
    }

    #[test]
    fn a_value_that_is_left_out_is_not_parsed() {
        for function in FUNCTIONS {
            let values = [("bad", json("{not json")), ("ok", text("v"))];
            assert_eq!(read(function, &values, 4), r#"[{"ok":"v"},["bad"]]"#, "{function}");
        }
        set_page(vec![row("t/1", &[], json("{not json"))], None);
        for source in ["obj.query(order_by='o', max_bytes=4)", "obj.query_select('', [], order_by='o', max_bytes=4)"] {
            let got = returned(&format!("r = {source}.objects[0]\n    return [r.order_value is None, r.too_large]"));
            assert_eq!(got, r#"[true,["o"]]"#, "{source}");
        }
    }

    #[test]
    fn too_large_has_each_name_once_in_byte_order() {
        let big = || text("0123456789");
        for function in FUNCTIONS {
            let values = [("b", big()), ("\u{e9}", big()), ("a", big()), ("Z", big())];
            assert_eq!(read(function, &values, 4), "[{},[\"Z\",\"a\",\"b\",\"\u{e9}\"]]", "{function}");
            assert_eq!(read(function, &[("a", text("x"))], 4), r#"[{"a":"x"},[]]"#, "{function}: all fit");
        }
        // The order value is the value of `m`: not selected, then selected.
        for values in [vec![("z", big()), ("a", big())], vec![("z", big()), ("m", big()), ("a", big())]] {
            set_page(vec![row("t/1", &values, big())], None);
            for source in ["obj.query(", "obj.query_select('', ['a'], "] {
                let got = returned(&format!(
                    "r = {source}order_by='m', max_bytes=4).objects[0]\n    return [r.properties, r.order_value is None, r.too_large]"
                ));
                assert_eq!(got, r#"[{},true,["a","m","z"]]"#, "{source}");
            }
        }
    }

    #[test]
    fn only_an_order_value_that_is_a_property_has_the_limit() {
        let path = "t/a-path-that-is-longer-than-the-limit";
        let long = "a-sealed-cursor-that-is-longer-than-the-limit";
        for (source, order_value, want) in [
            ("obj.query(", path, path),
            ("obj.query_select('', [], ", path, path),
            ("obj.query(order_by='e', ", "", ""),
            ("obj.query_select('', [], order_by='e', ", "", ""),
        ] {
            set_page(vec![row(path, &[], text(order_value))], Some((long, "")));
            let got = returned(&format!(
                "p = {source}max_bytes=4)\n    r = p.objects[0]\n    return [r.path, r.order_value, r.too_large, p.cursor.order_value]"
            ));
            assert_eq!(got, format!(r#"["{path}","{want}",[],"{long}"]"#), "{source}");
        }
        // An empty `order_by` names the property `""`.
        set_page(vec![row(path, &[], text(long))], None);
        for source in ["obj.query(", "obj.query_select('', [], "] {
            let got = returned(&format!(
                "r = {source}order_by='', max_bytes=4).objects[0]\n    return [r.order_value is None, r.too_large]"
            ));
            assert_eq!(got, r#"[true,[""]]"#, "{source}");
        }
        // The host is asked for the same page with and without the option.
        take_calls();
        for source in ["obj.query(prefix='t/'", "obj.query_select('t/', ['a']"] {
            returned(&format!("return len({source}).objects)"));
            let without = take_calls();
            returned(&format!("return len({source}, max_bytes=4).objects[0].too_large)"));
            assert_eq!(take_calls(), without, "{source}");
        }
    }

    /// A call that must be refused before the host is reached, uncaught and caught.
    fn assert_refused(source: &str, names: &[&str]) {
        take_calls();
        let uncaught = format!("def invoke(i):\n    {source}\n    return 'no-error'\n");
        match run(uncaught.as_bytes(), b"") {
            Ok(out) => panic!("{source}: not refused, returned {:?}", String::from_utf8_lossy(&out)),
            Err(e) => {
                assert_eq!(e.code, "invalid-input", "{source}: {}", e.message);
                for name in names {
                    assert!(e.message.contains(name), "{source}: the message must name `{name}`: {}", e.message);
                }
            }
        }
        let caught = returned(&format!(
            "try:\n        {source}\n        return 'no-error'\n    except Exception as e:\n        return 'caught:' + str(e)"
        ));
        assert!(caught.starts_with("caught:") && caught.contains("invalid-input"), "{source}: {caught}");
        assert_eq!(take_calls(), vec![], "{source}: the host was reached");
    }

    #[test]
    fn a_limit_that_is_not_a_positive_int_is_refused() {
        for function in FUNCTIONS {
            for bad in ["0", "-1", "1.5", "4.0", "'4'", "float('nan')", "True", "False", "None"] {
                assert_refused(&call_of(function, &format!("max_bytes={bad}")), &[function, "max_bytes"]);
            }
        }
        // By keyword only: a further positional argument is not the limit.
        for source in [
            "obj.get_many_at('p', ['a'], 4)",
            "obj.query('', None, False, None, 0, None, 4)",
            "obj.query_select('', ['a'], None, False, None, 0, None, 4)",
        ] {
            let name = source.split(['.', '(']).nth(1).unwrap();
            assert_refused(source, &[name]);
        }
    }

    #[test]
    fn a_request_key_that_llm_complete_does_not_have_is_refused() {
        let request = "'connector': 'c', 'messages': [{'role': 'user', 'content': 'x', 'extra': 1}]";
        // Every declared key passes, as `None` too, and the keys of a message are not checked.
        take_calls();
        let good =
            format!("{{{request}, 'system': None, 'model': None, 'max_output_tokens': None, 'temperature': None}}");
        let _ = run(format!("def invoke(i):\n    llm.complete({good})\n").as_bytes(), b"");
        assert_eq!(take_calls().len(), 1);
        for (extra, name) in
            [("'max_tokens': 5", "max_tokens"), ("'maxOutputTokens': 5", "maxOutputTokens"), ("'bogus': None", "bogus")]
        {
            assert_refused(&format!("llm.complete({{{request}, {extra}}})"), &["complete", name]);
        }
        assert_refused(&format!("llm.complete({{{request}, 1: 2}})"), &["complete"]);
    }
}

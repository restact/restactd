//! `py-runner` — the shared Python interpreter verb (ADR-0025).
//!
//! ONE trusted component, built once by the maintainer. The host stores a user's
//! Python as the verb's *source* representation and, at invoke time, frames the
//! script together with the request input and runs it through this runner; the
//! Python is *interpreted* by embedded pydantic/monty (a pure-Rust Python
//! interpreter — never compiled on the host), inside the same wasmtime sandbox
//! and fuel/epoch/memory limits as any verb.
//!
//! Frame (host → runner) — identical to the JS runner (ADR-0024), so the frozen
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
//! injected Python preamble (monty has no `class`/closure-object support yet):
//! the host capabilities are exposed as monty *external functions* the VM yields
//! to the host for, resolved by name in `run`'s dispatch loop:
//!   * `log(msg)`               → host.log
//!   * `compose(verb, input)`   → compose.invoke   (str in / str out)
//!   * `publish(topic, name, data)` → event.publish (ADR-0030; gated by the event grant)
//!   * `obj` is a host-provided dataclass; `obj.get(k)` / `obj.set(k, v)` /
//!     `obj.get_at(path, k)` arrive as method calls → the gated `object` interface.
//!   * `caller` is likewise a host dataclass for the ambient caller identity
//!     (ADR-0027); `caller.subject()` / `caller.is_anonymous()` / `caller.roles()`
//!     / `caller.scopes()` / `caller.groups()` / `caller.claim(name)` → the
//!     `identity` interface.
//!     Read-only and ungated (no grant), like `log`.
//! Per-verb authority (grants, ACLs, call graph) is still enforced by the host
//! exactly as for a hand-written wasm verb.
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::host::{log, LogLevel};
use bindings::rest_act::plugin::{compose, event, identity, object};
use bindings::{Guest, InvocationError, Payload};

use monty::{
    DictPairs, ExcType, ExtFunctionResult, JsonMontyObject, LimitedTracker, MontyException,
    MontyObject, MontyRun, NameLookupResult, PrintWriter, ResourceLimits, RunProgress,
};

struct Component;

/// Frame prefix: ASCII "RA". Byte 2 is the mode (run vs. compile-only validate).
const FRAME_PREFIX: [u8; 2] = [0x52, 0x41];
/// Run mode: evaluate the script and call its `invoke(input)`.
const FRAME_RUN: u8 = 0x01;
/// Validate mode: parse-only syntax check, no execution (ADR-0025).
const FRAME_VALIDATE: u8 = 0x02;

/// Heap memory cap set BELOW the host's 32 MiB Store limiter, so a runaway
/// allocation faults catchably here before tripping the outer wasm memory trap.
const MAX_HEAP_BYTES: usize = 24 * 1024 * 1024;
/// Recursion cap (monty's default). Bounds deep recursion as a catchable
/// `RecursionError` BEFORE the wasm guard page — a cleaner `script-error` than a
/// raw wasm stack trap. Wall-clock is owned by the host epoch deadline (so the
/// runner needs no wasi:clocks), exactly as the JS runner relies on it.
const MAX_RECURSION: usize = 1000;

fn err(code: &str, message: impl Into<String>) -> InvocationError {
    InvocationError { code: code.to_string(), message: message.into() }
}

fn limits() -> LimitedTracker {
    LimitedTracker::new(
        ResourceLimits::new().max_memory(MAX_HEAP_BYTES).max_recursion_depth(Some(MAX_RECURSION)),
    )
}

/// Split a host-supplied frame into `(mode, script, input)`. Fails closed: a
/// payload that is not a valid frame is an `Err(message)`, never an out-of-bounds
/// read. Pure (no `bindings` dependency) so it is unit-testable; the caller wraps
/// the message in a `script-frame` `InvocationError`. The host's `frame()` is the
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
    MontyException::new(ExcType::RuntimeError, Some(format!("{HOST_ERR_TAG}{code}\u{1}{message}")))
}

/// Map a propagating monty exception to an `InvocationError`. An uncaught host
/// error surfaces with its original code; any other (script-level) raise is a
/// generic `script-error`.
fn exc_to_err(e: &MontyException) -> InvocationError {
    if let Some(msg) = e.message() {
        if let Some(rest) = msg.strip_prefix(HOST_ERR_TAG) {
            let (code, message) = rest.split_once('\u{1}').unwrap_or((rest, ""));
            return InvocationError { code: code.to_string(), message: message.to_string() };
        }
    }
    err("script-error", e.to_string())
}

/// Best-effort text view of an argument (for `log`): a string passes through;
/// anything else is rendered like `str()` would approximate via its JSON form.
fn as_text(v: Option<&MontyObject>) -> String {
    match v {
        Some(MontyObject::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(&JsonMontyObject(other)).unwrap_or_default(),
        None => String::new(),
    }
}

fn as_str(v: Option<&MontyObject>) -> String {
    match v {
        Some(MontyObject::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn opt_string_to_obj(v: Option<String>) -> MontyObject {
    v.map(MontyObject::String).unwrap_or(MontyObject::None)
}

/// `obj` resolves (on `NameLookup`) to this host dataclass; calls like
/// `obj.get("k")` then arrive as method-call `FunctionCall`s (args[0] is `self`).
fn obj_dataclass() -> MontyObject {
    MontyObject::Dataclass {
        name: "Obj".to_string(),
        type_id: 1,
        field_names: Vec::new(),
        attrs: DictPairs::from(Vec::new()),
        frozen: true,
    }
}

/// `caller` resolves to this host dataclass; `caller.subject()` etc. then arrive
/// as method-call `FunctionCall`s (ADR-0027), dispatched alongside `obj`'s.
fn caller_dataclass() -> MontyObject {
    MontyObject::Dataclass {
        name: "Caller".to_string(),
        type_id: 2,
        field_names: Vec::new(),
        attrs: DictPairs::from(Vec::new()),
        frozen: true,
    }
}

/// A Python list of strings (for `caller.roles()` / `caller.scopes()`).
fn string_list(items: Vec<String>) -> MontyObject {
    MontyObject::List(items.into_iter().map(MontyObject::String).collect())
}

/// An object-shape (ADR-0033) as a frozen dataclass with `.properties`,
/// `.children`, `.verbs` (each a list of strings) — so a Python verb can read
/// `obj.shape().properties` and a bare `return obj.shape()` JSON-serializes.
fn shape_to_monty(s: object::ObjectShape) -> MontyObject {
    MontyObject::Dataclass {
        name: "ObjShape".to_string(),
        type_id: 3,
        field_names: vec!["properties".to_string(), "children".to_string(), "verbs".to_string()],
        attrs: DictPairs::from(vec![
            (MontyObject::String("properties".to_string()), string_list(s.properties)),
            (MontyObject::String("children".to_string()), string_list(s.children)),
            (MontyObject::String("verbs".to_string()), string_list(s.verbs)),
        ]),
        frozen: true,
    }
}

/// Top-level external function names the host resolves as callables.
const EXTERNALS: &[&str] = &["log", "compose", "publish"];

/// Resolve one external/method call to its `ExtFunctionResult`.
fn dispatch(function_name: &str, args: &[MontyObject], method_call: bool) -> ExtFunctionResult {
    // For an `obj` method call, args[0] is `self`; the real args follow.
    let a: &[MontyObject] = if method_call { args.get(1..).unwrap_or(&[]) } else { args };
    match function_name {
        // log(message) → host.log
        "log" if !method_call => {
            log(LogLevel::Info, &as_text(a.first()));
            ExtFunctionResult::Return(MontyObject::None)
        }
        // compose(verb, input?) → compose.invoke; str in / str out; throws on error.
        "compose" if !method_call => {
            let verb = as_str(a.first());
            let input = as_str(a.get(1));
            match compose::invoke(&verb, input.as_bytes()) {
                Ok(out) => ExtFunctionResult::Return(MontyObject::String(String::from_utf8_lossy(&out).into_owned())),
                Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
            }
        }
        // publish(topic, name, data) → event.publish (ADR-0030); gated by the
        // event grant. Throws on a denied/invalid publish.
        "publish" if !method_call => {
            let topic = as_str(a.first());
            let name = as_str(a.get(1));
            let data = as_str(a.get(2));
            match event::publish(&topic, &name, &data) {
                Ok(()) => ExtFunctionResult::Return(MontyObject::None),
                Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
            }
        }
        // obj.get(name) / obj.get_at(path, name) / obj.set(name, value)
        "get" if method_call => ExtFunctionResult::Return(opt_string_to_obj(object::get(&as_str(a.first())))),
        "get_at" if method_call => {
            ExtFunctionResult::Return(opt_string_to_obj(object::get_at(&as_str(a.first()), &as_str(a.get(1)))))
        }
        "set" if method_call => match object::set(&as_str(a.first()), &as_str(a.get(1))) {
            Ok(()) => ExtFunctionResult::Return(MontyObject::None),
            Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
        },
        // ADR-0033: obj.set_at(path, name, value) / obj.shape() / obj.shape_at(path).
        "set_at" if method_call => {
            match object::set_at(&as_str(a.first()), &as_str(a.get(1)), &as_str(a.get(2))) {
                Ok(()) => ExtFunctionResult::Return(MontyObject::None),
                Err(e) => ExtFunctionResult::Error(host_exc(&e.code, &e.message)),
            }
        }
        "shape" if method_call => ExtFunctionResult::Return(shape_to_monty(object::shape())),
        "shape_at" if method_call => {
            ExtFunctionResult::Return(shape_to_monty(object::shape_at(&as_str(a.first()))))
        }
        // caller.subject() / .is_anonymous() / .roles() / .scopes() / .groups()
        // / .claim(name) → the ambient caller-identity interface (ADR-0027).
        "subject" if method_call => ExtFunctionResult::Return(opt_string_to_obj(identity::subject())),
        "is_anonymous" if method_call => ExtFunctionResult::Return(MontyObject::Bool(identity::is_anonymous())),
        "roles" if method_call => ExtFunctionResult::Return(string_list(identity::roles())),
        "scopes" if method_call => ExtFunctionResult::Return(string_list(identity::scopes())),
        "groups" if method_call => ExtFunctionResult::Return(string_list(identity::groups())),
        "claim" if method_call => ExtFunctionResult::Return(opt_string_to_obj(identity::claim(&as_str(a.first())))),
        other => ExtFunctionResult::Error(MontyException::new(
            ExcType::NameError,
            Some(format!("name '{other}' is not defined")),
        )),
    }
}

/// Coerce a Python return value to response bytes: a string passes through; bytes
/// pass through; None is an empty body; anything else (dict/list/int/float/bool)
/// is JSON-serialized. Mirrors the JS runner's `value_to_bytes` rules.
fn value_to_bytes(v: MontyObject) -> Result<Vec<u8>, InvocationError> {
    match v {
        MontyObject::None => Ok(Vec::new()),
        MontyObject::String(s) => Ok(s.into_bytes()),
        MontyObject::Bytes(b) => Ok(b),
        other => serde_json::to_string(&JsonMontyObject(&other))
            .map(String::into_bytes)
            .map_err(|e| err("script-error", e.to_string())),
    }
}

/// Interpret `script` and call its `invoke(input)` with the request input.
/// monty's module implicitly returns the value of its final expression, so a
/// trailing `invoke(__restact_input)` makes `RunProgress::Complete` carry the
/// return value directly.
fn run(script: &[u8], input: &[u8]) -> Result<Vec<u8>, InvocationError> {
    let user = String::from_utf8_lossy(script);
    let source = format!("{user}\ninvoke(__restact_input)\n");
    let input = String::from_utf8_lossy(input).into_owned();

    let runner = MontyRun::new(source, "verb", vec!["__restact_input".to_string()])
        .map_err(|e| exc_to_err(&e))?;
    let mut progress = runner
        .start(vec![MontyObject::String(input)], limits(), PrintWriter::Stdout)
        .map_err(|e| exc_to_err(&e))?;
    loop {
        match progress {
            RunProgress::Complete(v) => return value_to_bytes(v),
            RunProgress::NameLookup(lookup) => {
                let result = if lookup.name == "obj" {
                    NameLookupResult::Value(obj_dataclass())
                } else if lookup.name == "caller" {
                    NameLookupResult::Value(caller_dataclass())
                } else if EXTERNALS.contains(&lookup.name.as_str()) {
                    NameLookupResult::Value(MontyObject::Function { name: lookup.name.clone(), docstring: None })
                } else {
                    NameLookupResult::Undefined
                };
                progress = lookup.resume(result, PrintWriter::Stdout).map_err(|e| exc_to_err(&e))?;
            }
            RunProgress::FunctionCall(call) => {
                let result = dispatch(&call.function_name, &call.args, call.method_call);
                progress = call.resume(result, PrintWriter::Stdout).map_err(|e| exc_to_err(&e))?;
            }
            // monty surfaces no OS or async work for a verb (no fs/net/clocks
            // bridged); treat either as a script fault rather than hanging.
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
    match MontyRun::new(user, "verb", Vec::new()) {
        Ok(_) => Ok(Vec::new()), // parsed; deliberately not executed
        Err(e) => Err(err("syntax-error", e.to_string())),
    }
}

impl Guest for Component {
    fn invoke(payload: Payload) -> Result<Payload, InvocationError> {
        let (mode, script, input) = parse_frame(&payload).map_err(|m| err("script-frame", m))?;
        match mode {
            FRAME_RUN => run(script, input),
            FRAME_VALIDATE => validate(script),
            _ => Err(err("script-frame", "unknown script frame mode")),
        }
    }
}

bindings::export!(Component with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::{parse_frame, run, EXTERNALS, FRAME_RUN, FRAME_VALIDATE};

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
    fn parse_frame_roundtrips_run_and_validate() {
        let run = frame(FRAME_RUN, b"code", b"in");
        let (mode, script, input) = parse_frame(&run).unwrap();
        assert_eq!(mode, FRAME_RUN);
        assert_eq!(script, b"code");
        assert_eq!(input, b"in");

        let val = frame(FRAME_VALIDATE, b"code", b"");
        let (mode, script, input) = parse_frame(&val).unwrap();
        assert_eq!(mode, FRAME_VALIDATE);
        assert_eq!(script, b"code");
        assert!(input.is_empty());

        let empty = frame(FRAME_RUN, b"", b"");
        let (_, script, input) = parse_frame(&empty).unwrap();
        assert!(script.is_empty() && input.is_empty());
    }

    #[test]
    fn parse_frame_fails_closed_on_bad_input() {
        assert!(parse_frame(b"").is_err());
        assert!(parse_frame(b"RA\x01\x00\x00\x00").is_err()); // 6 bytes
        assert!(parse_frame(b"XX\x01\x00\x00\x00\x00").is_err()); // wrong magic
        let mut oob = vec![0x52, 0x41, FRAME_RUN];
        oob.extend_from_slice(&100u32.to_le_bytes());
        oob.extend_from_slice(b"short");
        assert!(parse_frame(&oob).is_err());
    }

    /// restact#198: the names a Python verb can resolve are exactly the externals plus the
    /// `obj`/`caller` dataclasses (see `run`'s NameLookup arm). Adding one is a TCB change.
    #[test]
    fn external_names_are_pinned() {
        assert_eq!(EXTERNALS, &["log", "compose", "publish"]);
    }

    /// restact#198: ambient-authority builtins and imports are refused (never reach the host).
    #[test]
    fn ambient_authority_names_and_imports_are_refused() {
        for body in [
            "return open('/etc/passwd').read()",
            "return __import__('os')",
            "return exec('1')",
            "return eval('1')",
            "import time\n    return str(time.time())",
            "import socket\n    return 'x'",
            "import subprocess\n    return 'x'",
        ] {
            let script = format!("def invoke(i):\n    {body}\n");
            let e = run(script.as_bytes(), b"").expect_err(&format!("must be refused: {body}"));
            assert_eq!(e.code, "script-error", "{body}: {e:?}");
            assert!(e.message.contains("Error") || e.message.contains("unsupported"), "{body}: not a refusal: {e:?}");
        }
        // Positive control: the same entry shape works when the script is benign.
        assert_eq!(run(b"def invoke(i):\n    return 'ok'\n", b"").unwrap(), b"ok");
    }
}

//! `restact-sdk` — ergonomic Rust authoring for REST:ACT verbs.
//!
//! A verb is a `wasm32-wasip2` component targeting the
//! `rest-act:plugin@0.1.0` contract. Writing one by hand means a per-crate
//! `bindings` module (cargo-component) and the raw generated `Guest` trait. This
//! crate generates the `wit-bindgen` bindings ONCE, exposes the host capabilities
//! as plain functions (`log`, `api_root`, and, under features, `compose`, `object`, `identity` and `event`), and reduces a
//! verb to a `Verb` impl plus one `export_verb!` line.
//!
//! ## World selection is by feature (keeps the capability manifest exact)
//!
//! A verb's world IS its deny-by-default capability manifest, so the
//! SDK never silently widens it. Pick the world with a Cargo feature:
//!
//! | features | world | reachable host capabilities |
//! |---|---|---|
//! | *(none)* | `plugin` | `host` (`log`, `api_root`) |
//! | `compose` | `plugin-compose` | `host`, `compose` |
//! | `object` | `plugin-object` | `host`, `object`, `identity` |
//! | `compose,object` | `plugin-object-compose` | `host`, `compose`, `object`, `identity` |
//! | `event` (implies `object`) | `plugin-object-event` | `host`, `object`, `identity`, `event` |
//! | `compose,event` | `plugin-object-compose-event` | `host`, `compose`, `object`, `identity`, `event` |
//!
//! The `http` feature adds the `request`/`response` imports and picks the smallest curated HTTP
//! world: `http` alone is `plugin-http-handler`, `http,object` is `plugin-object-http-handler`, and
//! any combination with `compose` or `event` is `plugin-object-compose-event-http-handler`.
//!
//! World selection is exact **at the leaf-crate boundary** — i.e. when the verb
//! crate is the only crate in its build that depends on `restact-sdk`. Cargo
//! features unify across a dependency graph, so a *transitive* dependency that
//! enabled `compose` would widen this crate's world too. That is not a security
//! hole: the host re-derives a component's capabilities from its **actual imports**
//! (not from any guest claim) and still grant-gates `compose`/`object`/`event`, so a
//! widened build is accurately reported and gated, never a silent escalation.
//! Keep verb crates leaf to keep the manifest minimal. With `http` the world can be wider than the
//! enabled features; the component's imports are the manifest, and the host derives and grant-gates from them.
//!
//! ## Typed property values (`json` feature)
//!
//! `object::get`/`set`/`get_at`/`get_many_at`/`set_at`/`set_at_if`/`update_at`/`update_at_if`/`query`/`query_select` carry an `object::PropertyValue`
//! (`Text` or `Json`, ADR-0136). The optional `json` Cargo feature adds `TryFrom` conversions to and
//! from `serde_json::Value` (a string is `Text`; anything else is `Json` in RFC 8785 canonical form;
//! top-level null is `invalid-input`). `json` takes effect with `object`; the SDK does no validation of a `Json` payload, the host refuses a bad one with
//! `invalid-input`.
//!
//! ## Authoring a verb
//!
//! A verb crate is a `cdylib` that depends on `restact-sdk` and builds with plain
//! `cargo build --release --target wasm32-wasip2`; no `cargo-component` is needed.
//!
//! ```toml
//! [dependencies]
//! restact-sdk = "0.1.0-rc.4"                   # add features = ["compose"] etc. to widen the world
//!
//! [lib]
//! crate-type = ["cdylib"]
//! ```
//!
//! ```ignore
//! // Not run as a doctest: the crate only builds for wasm32-wasip2, and rustdoc runs
//! // doctests on the host target.
//! use restact_sdk::{export_verb, log, ErrorExt, LogLevel, Verb, Error, Payload};
//!
//! struct WordCount;
//! impl Verb for WordCount {
//!     fn invoke(input: Payload) -> Result<Payload, Error> {
//!         let text = String::from_utf8(input).map_err(|_| Error::invalid_input("not UTF-8"))?;
//!         log(LogLevel::Debug, "counting");
//!         Ok(text.split_whitespace().count().to_string().into_bytes())
//!     }
//! }
//! export_verb!(WordCount);
//! ```
//!
//! The resulting `target/wasm32-wasip2/release/<crate>.wasm` is the component you upload to a
//! REST:ACT host (`POST /act/modules?verb=docs:wordCount&kind=function`).

#[cfg(all(feature = "json", feature = "object"))]
mod canonical;

/// The raw `wit-bindgen` bindings for the selected world, generated in `build.rs`
/// so downstream verb crates never touch wit-bindgen directly. The world is chosen
/// by feature so a verb imports EXACTLY the capabilities it declares.
///
/// The WIT is **vendored** under `sdk/rust/wit/` (a verbatim copy of the
/// `rest-act:plugin@0.1.0` contract) and read from the crate-relative `wit`
/// directory, so the crate builds standalone, independent of the repo layout.
/// `make check-sdk-wit` guards it against drift from the canonical top-level `wit/`.
///
/// The `include!` must stay inside this module: the generated code has a `#[macro_export]`
/// macro and a sibling `pub use` of the same name, which collide (E0255) at the crate root.
pub mod bindings {
    #![allow(clippy::all)]
    // The WIT comments the generator copies into rustdoc carry bare URLs.
    #![allow(rustdoc::bare_urls)]

    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

// Compile-time check that build.rs picked the world this feature set names, so a wrong
// mapping fails the build instead of silently widening a verb's capabilities.
const _: () = {
    const WORLD: &str = env!("RESTACT_SDK_WORLD");
    const fn eq(a: &str, b: &str) -> bool {
        let (a, b) = (a.as_bytes(), b.as_bytes());
        if a.len() != b.len() {
            return false;
        }
        let mut i = 0;
        while i < a.len() {
            if a[i] != b[i] {
                return false;
            }
            i += 1;
        }
        true
    }
    #[cfg(not(any(feature = "compose", feature = "object", feature = "http")))]
    assert!(eq(WORLD, "plugin"));
    #[cfg(all(feature = "compose", not(feature = "object"), not(feature = "http")))]
    assert!(eq(WORLD, "plugin-compose"));
    #[cfg(all(feature = "object", not(feature = "compose"), not(feature = "event"), not(feature = "http")))]
    assert!(eq(WORLD, "plugin-object"));
    #[cfg(all(feature = "object", feature = "compose", not(feature = "event"), not(feature = "http")))]
    assert!(eq(WORLD, "plugin-object-compose"));
    #[cfg(all(feature = "event", not(feature = "compose"), not(feature = "http")))]
    assert!(eq(WORLD, "plugin-object-event"));
    #[cfg(all(feature = "event", feature = "compose", not(feature = "http")))]
    assert!(eq(WORLD, "plugin-object-compose-event"));
    #[cfg(all(feature = "http", not(any(feature = "object", feature = "compose", feature = "event"))))]
    assert!(eq(WORLD, "plugin-http-handler"));
    #[cfg(all(feature = "http", feature = "object", not(any(feature = "compose", feature = "event"))))]
    assert!(eq(WORLD, "plugin-object-http-handler"));
    #[cfg(all(feature = "http", any(feature = "compose", feature = "event")))]
    assert!(eq(WORLD, "plugin-object-compose-event-http-handler"));
};

// Surface the generated WIT types under stable, ergonomic names. The world-level
// exported `invoke` becomes a `Guest` trait; the world-used `Payload`/
// `InvocationError` sit at the bindings root; `LogLevel` lives in the `types`
// interface module (the `plugin` world doesn't `use` it — `host` does).
pub use bindings::rest_act::plugin::types::LogLevel;
pub use bindings::{Guest as InvokeGuest, InvocationError, Payload};

/// A structured verb error. Maps to an HTTP status + RFC 9457 Problem Details at
/// the host. Alias of the generated `InvocationError`; the [`ErrorExt`]
/// constructors are the ergonomic path.
pub type Error = InvocationError;

/// Ergonomic constructors for the common error codes. The host maps the `code` to
/// an HTTP status (`host/src/http_util.rs`): `not-found` → 404; an unrecognized
/// application code — including `invalid-input` — falls back to 422 Unprocessable
/// Entity. (The host's *own* request-validation path uses 400 for `invalid-input`,
/// but a verb-returned error of that code surfaces as 422.)
pub trait ErrorExt {
    /// Code `invalid-input` (the host surfaces a verb-returned error of this code as
    /// `422 Unprocessable Entity`).
    fn invalid_input(message: impl Into<String>) -> Self;
    /// Code `not-found` → `404 Not Found`.
    fn not_found(message: impl Into<String>) -> Self;
    /// A `(code, message)` pair. The code is a lower-kebab-case token of at most 64 bytes; any other
    /// code is reported as `invalid-input`. Unrecognized codes surface as `422`.
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self;
}

impl ErrorExt for InvocationError {
    fn invalid_input(message: impl Into<String>) -> Self {
        Self { code: "invalid-input".into(), message: message.into() }
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self { code: "not-found".into(), message: message.into() }
    }
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

/// Emit a structured log record to the host (subject to per-tenant rate limits).
/// The minimal ambient capability granted to every verb (no world feature needed).
pub fn log(level: LogLevel, message: &str) {
    bindings::rest_act::plugin::host::log(level, message);
}

/// The path of the API root as a client reaches it: the path prefix of the server's base URL, then
/// `/act`. The same in every frame. Every verb may call it (no world feature needed); the server
/// advertises `host-api-root`.
pub fn api_root() -> String {
    bindings::rest_act::plugin::host::api_root()
}

/// Invoke another verb by its REST:ACT route id (e.g. `"docs:wordCount"`) under
/// the shared per-request budget, with the caller's attenuated authority. Only
/// available with the `compose` feature (the `plugin-compose`/`plugin-object-compose`
/// world); the host enforces the declared call graph + bounds.
#[cfg(feature = "compose")]
pub fn compose(verb: &str, input: &[u8]) -> Result<Payload, Error> {
    bindings::rest_act::plugin::compose::invoke(verb, input)
}

/// The most that one [`compose_limited`] call may use: at least one of `fuel` and `wall_ms`, and a given
/// one above zero.
#[cfg(feature = "compose")]
pub use bindings::rest_act::plugin::compose::CallLimits;

/// [`compose`] with limits for this one call (feature `composition-limits`). The called verb and
/// everything it calls run within the smallest of `limits`, its own limits and what is left of the
/// request's. A call that passes one of `limits` returns `call-limit` and the caller goes on; no member or
/// a zero is `invalid-input` and nothing runs.
#[cfg(feature = "compose")]
pub fn compose_limited(verb: &str, input: &[u8], limits: CallLimits) -> Result<Payload, Error> {
    bindings::rest_act::plugin::compose::invoke_limited(verb, input, limits)
}

/// Publish a named `event` carrying `data` (a UTF-8 string, JSON by convention) on
/// `topic` (an object path). Only available with the `event` feature (the
/// `plugin-object-event`/`plugin-object-compose-event` world; `event` implies
/// `object`). GATED — the host grants it only when the verb is deployed with the
/// event capability, and it is a side effect, so a `function` (GET) verb is refused
/// (`forbidden-side-effect`). The topic object's publish list, or the server's default
/// without one, must admit it too. Errors: `forbidden` (not granted, or not admitted) /
/// `not-found` (not admitted, where the principal may not learn that the object exists) /
/// `invalid-input` (topic is not an addressable object path).
#[cfg(feature = "event")]
pub fn publish(topic: &str, name: &str, data: &str) -> Result<(), Error> {
    bindings::rest_act::plugin::event::publish(topic, name, data)
}

/// [`publish`] for an event that only the streams open now with `?ephemeral=1` receive, and that is never stored
/// (feature `ephemeral-events`, ADR-0233). The checks and errors of [`publish`]; `data` may be at most 4096
/// bytes, with the `$publisher` member counted. A component that calls it links only on a host that has it.
#[cfg(feature = "event")]
pub fn publish_ephemeral(topic: &str, name: &str, data: &str) -> Result<(), Error> {
    bindings::rest_act::plugin::event::publish_ephemeral(topic, name, data)
}

/// The HTTP request that started this frame and the verb's own HTTP response (the gated
/// `request`/`response` capabilities, feature `verb-http-handler`, ADR-0161). Available with the
/// `http` feature. Only a verb deployed with `http=true` may set a response, and the host validates
/// every setter; an error is the host's `invocation-error` passed through.
///
/// ```ignore
/// restact_sdk::http::response::set_status(201)?;
/// ```
#[cfg(feature = "http")]
pub mod http {
    /// The request side.
    pub mod request {
        use crate::bindings::rest_act::plugin::request as raw;
        use crate::Error;

        /// The method of the request that started this frame, or of the synthetic request every
        /// other frame sees.
        pub fn method() -> String {
            raw::method()
        }
        /// The value of a request header the verb declared in `request_headers` (case-insensitive),
        /// or `None` when the request does not carry it. An undeclared name is `invalid-input`.
        pub fn header(name: &str) -> Result<Option<String>, Error> {
            raw::header(name)
        }
        /// The first value of a query parameter the verb declared in `request_query`, or `None` when the
        /// request lacks it. An undeclared name is `invalid-input`.
        pub fn query(name: &str) -> Result<Option<String>, Error> {
            raw::query(name)
        }
        /// Every value of a declared query parameter, in the order sent; empty when the request lacks it. An
        /// undeclared name is `invalid-input`.
        pub fn query_all(name: &str) -> Result<Vec<String>, Error> {
            raw::query_all(name)
        }
    }

    /// The response side.
    pub mod response {
        use crate::bindings::rest_act::plugin::response as raw;
        use crate::Error;

        /// Set the response status; refused (`invalid-verb-response`) outside what the verb may answer.
        pub fn set_status(status: u16) -> Result<(), Error> {
            raw::set_status(status)
        }
        /// Set a response header from the allowed set.
        pub fn set_header(name: &str, value: &str) -> Result<(), Error> {
            raw::set_header(name, value)
        }
        /// Set the content type, one of the verb's declared types.
        pub fn set_content_type(value: &str) -> Result<(), Error> {
            raw::set_content_type(value)
        }
    }
}

/// Read-only access to the **runs-as-caller** identity (the ambient `identity`
/// capability). Available with the `object` feature (its world imports
/// `identity`); a verb reveals no new authority by reading its own caller.
///
/// ```ignore
/// if restact_sdk::caller::is_anonymous() { return Err(Error::new("forbidden", "sign in")); }
/// let me = restact_sdk::caller::subject().unwrap_or_default();
/// ```
#[cfg(feature = "object")]
pub mod caller {
    use super::bindings::rest_act::plugin::identity;

    /// The caller's stable subject id, or `None` when anonymous.
    pub fn subject() -> Option<String> {
        identity::subject()
    }
    /// Whether the caller is unauthenticated.
    pub fn is_anonymous() -> bool {
        identity::is_anonymous()
    }
    /// The caller's roles.
    pub fn roles() -> Vec<String> {
        identity::roles()
    }
    /// The caller's scopes.
    pub fn scopes() -> Vec<String> {
        identity::scopes()
    }
    /// The caller's groups.
    pub fn groups() -> Vec<String> {
        identity::groups()
    }
    /// A single claim by name, if present.
    pub fn claim(name: &str) -> Option<String> {
        identity::claim(name)
    }
    /// Whether the subjects this interface returns are `Real` or `Pairwise` on this host.
    pub fn subject_kind() -> SubjectForm {
        identity::subject_kind()
    }
    pub use identity::SubjectForm;
}

/// Ergonomic access to the bound object's data (the gated `object` capability).
/// Available with the `object` feature; the host enforces per-property
/// scope/`final`/ACL against the runs-as-caller, so a verb reads/writes only what the
/// caller could. A `set`/`set_at` is a side effect, so a `function` verb is refused
/// (`forbidden-side-effect`). Ergonomic wrappers over `restact_sdk::bindings`.
///
/// ```ignore
/// use restact_sdk::object::PropertyValue;
/// let title = restact_sdk::object::get("title");
/// restact_sdk::object::set("views", PropertyValue::Json((views + 1).to_string()))?;
/// ```
#[cfg(feature = "object")]
pub mod object {
    use super::bindings::rest_act::plugin::object as raw;
    use crate::Error;

    /// The shape of an object as visible to this verb.
    pub use raw::ObjectShape;

    /// A property value (feature `typed-values`, ADR-0136): `Text` is a JSON string carried raw;
    /// `Json` is any other JSON value as text (the host emits RFC 8785 canonical form). With the
    /// SDK's `json` Cargo feature it converts to and from `serde_json::Value` (`TryFrom`).
    pub use raw::PropertyValue;

    #[cfg(feature = "json")]
    impl TryFrom<serde_json::Value> for PropertyValue {
        type Error = Error;
        /// A string becomes `Text` (raw); any other value `Json` in canonical form. Top-level
        /// null is `invalid-input` (a property is never null).
        fn try_from(v: serde_json::Value) -> Result<Self, Error> {
            match v {
                serde_json::Value::Null => {
                    Err(<Error as crate::ErrorExt>::invalid_input("a property value may not be null"))
                }
                serde_json::Value::String(s) => Ok(PropertyValue::Text(s)),
                other => Ok(PropertyValue::Json(crate::canonical::canonical(&other))),
            }
        }
    }

    #[cfg(feature = "json")]
    impl TryFrom<PropertyValue> for serde_json::Value {
        type Error = Error;
        /// `Text` is a string; `Json` is parsed (malformed or null is `invalid-input`).
        fn try_from(p: PropertyValue) -> Result<Self, Error> {
            match p {
                PropertyValue::Text(s) => Ok(serde_json::Value::String(s)),
                PropertyValue::Json(t) => match serde_json::from_str::<serde_json::Value>(&t) {
                    Ok(serde_json::Value::Null) => {
                        Err(<Error as crate::ErrorExt>::invalid_input("json property value is null"))
                    }
                    Ok(v) => Ok(v),
                    Err(e) => {
                        Err(<Error as crate::ErrorExt>::invalid_input(format!("malformed json property value: {e}")))
                    }
                },
            }
        }
    }

    /// The CONCRETE path of the bound object `this` — the object the verb was
    /// invoked on, never the route pattern it was deployed at (feature
    /// `object-self-path`). A verb deployed at `ws/{id}/pages/{id}:render` and
    /// invoked on `ws/w1/pages/p3` reads `ws/w1/pages/p3`, so it can address its
    /// own object (`get_at`/`set_at`/`query`/`publish`) without the caller passing
    /// that address in as input or a creator stamping a stored copy of it.
    ///
    /// `None` only when there is no bound object: an `unbound` verb, or a verb
    /// without the `object` grant. A pure read, so `function` verbs may call it.
    pub fn path() -> Option<String> {
        raw::path()
    }
    /// Read a declared property of the bound object `this`.
    pub fn get(name: &str) -> Option<PropertyValue> {
        raw::get(name)
    }
    /// Write a declared property of the bound object `this`.
    pub fn set(name: &str, value: PropertyValue) -> Result<(), Error> {
        raw::set(name, &value)
    }
    /// Remove a property of the bound object `this`. Removing an unset property succeeds; `not-found` when `this` holds no data.
    pub fn remove(name: &str) -> Result<(), Error> {
        raw::remove(name)
    }
    /// Remove a property of ANOTHER object by path, with the same cross-object authority as `set_at`.
    /// `not-found` when no object is stored at `path` (a removal never creates one), or when the caller
    /// may not remove the property and may not read the object either.
    pub fn remove_at(path: &str, name: &str) -> Result<(), Error> {
        raw::remove_at(path, name)
    }
    /// `remove_at` with a comparison (feature `object-remove-if`): remove `name` only if the object exists and
    /// its property `compare` (`None` = `name`) equals `expected` (`None` = not set), else `not-found` or
    /// `precondition-failed`. It commits at the call, so at the `atomic-invocation` level and in the call
    /// tree of an `http=true` verb it is `unsupported-consistency`.
    pub fn remove_at_if(
        path: &str,
        name: &str,
        expected: Option<PropertyValue>,
        compare: Option<&str>,
    ) -> Result<(), Error> {
        raw::remove_at_if(path, name, expected.as_ref(), compare)
    }
    /// Delete the bound object `this` (feature `object-delete`), with the authority a data-plane `DELETE` of it
    /// needs. A component that calls it links only on a host that advertises `object-delete`, and a
    /// `function` verb gets `forbidden-side-effect`.
    pub fn delete() -> Result<(), Error> {
        raw::delete()
    }
    /// Delete ANOTHER object by path (feature `object-delete`), with the authority a data-plane `DELETE` of that object
    /// needs, as `delete`.
    pub fn delete_at(path: &str) -> Result<(), Error> {
        raw::delete_at(path)
    }
    /// Remove only the binary value of the bound object `this` (feature `object-binary-write`), the inverse of
    /// `set_bytes`; its properties, `$owner` and `$policy` stay. An object holding no binary value succeeds.
    pub fn remove_bytes() -> Result<(), Error> {
        raw::remove_bytes()
    }
    /// `remove_bytes` for ANOTHER object by path, under the cross-object intersection of `set_at`.
    pub fn remove_bytes_at(path: &str) -> Result<(), Error> {
        raw::remove_bytes_at(path)
    }
    /// Write the runs-as caller's real subject to a property of the bound object `this`, returning nothing.
    pub fn set_subject(name: &str) -> Result<(), Error> {
        raw::set_subject(name)
    }
    /// `set_subject` for ANOTHER object by path, with the cross-object authority of `set_at`.
    pub fn set_subject_at(path: &str, name: &str) -> Result<(), Error> {
        raw::set_subject_at(path, name)
    }
    /// Read a property of ANOTHER object by path (ACL-gated against the caller).
    pub fn get_at(path: &str, name: &str) -> Option<PropertyValue> {
        raw::get_at(path, name)
    }
    /// Read several properties of one object in one call (feature `object-get-many`): one pair for each name
    /// `get_at` would give a value for, ordered by name. More than 2048 names end the invocation with `invalid-input`, and
    /// inherited and `shared` values that are too large together end it with `memory-limit`. A component that
    /// calls it links only on a host that advertises the feature.
    pub fn get_many_at(path: &str, names: &[&str]) -> Vec<(String, PropertyValue)> {
        let names: Vec<String> = names.iter().map(|n| (*n).to_string()).collect();
        raw::get_many_at(path, &names)
    }
    /// Write a property on ANOTHER object by path (cross-object write-policy intersection).
    pub fn set_at(path: &str, name: &str, value: PropertyValue) -> Result<(), Error> {
        raw::set_at(path, name, &value)
    }
    /// Conditional write — a per-property compare-and-swap. Write `value`
    /// to property `name` on `path` iff its current committed value equals `expected`
    /// (`None` = iff absent); returns `Err` with code `precondition-failed` on a
    /// mismatch. Atomic under the object's write lock and always a synchronous commit,
    /// so a verb can run a bounded read-modify-write retry loop over JSON-encoded
    /// collection state with no lost updates. Advertised as the `object-cas` feature.
    pub fn set_at_if(
        path: &str,
        name: &str,
        value: PropertyValue,
        expected: Option<PropertyValue>,
    ) -> Result<(), Error> {
        raw::set_at_if(path, name, &value, expected.as_ref())
    }
    /// `set_at` that never creates (feature `object-update`): `not-found` when no object is stored at
    /// `path`, or when the caller may neither write nor read the one that is. A held write whose object is
    /// gone at the commit fails the invocation with `conflict`.
    pub fn update_at(path: &str, name: &str, value: PropertyValue) -> Result<(), Error> {
        raw::update_at(path, name, &value)
    }
    /// `update_at` with a comparison (feature `object-update`): write `name` only if the object exists and
    /// its property `compare` (`None` = `name`) equals `expected` (`None` = not set), else `not-found` or
    /// `precondition-failed`. It commits at the call, so at the `atomic-invocation` level and in the call
    /// tree of an `http=true` verb it is `unsupported-consistency`.
    pub fn update_at_if(
        path: &str,
        name: &str,
        value: PropertyValue,
        expected: Option<PropertyValue>,
        compare: Option<&str>,
    ) -> Result<(), Error> {
        raw::update_at_if(path, name, &value, expected.as_ref(), compare)
    }
    /// The shape of the bound object `this` (readable properties + children + verbs).
    /// A call examines at most the first 10,000 direct children in path order, readable
    /// or not, so the bound counts children the caller cannot read; use [`query`] to see
    /// them all.
    pub fn shape() -> ObjectShape {
        raw::shape()
    }
    /// The shape of ANOTHER object by path, with the same 10,000-child bound as [`shape`].
    pub fn shape_at(path: &str) -> ObjectShape {
        raw::shape_at(path)
    }
    /// Read the binary representation of the bound object `this` — `(content_type,
    /// bytes)` of its stored `$blob`, or `None`. The verb's output is
    /// already binary, so a read-time media transform needs only this.
    pub fn get_bytes() -> Option<(String, Vec<u8>)> {
        raw::get_bytes()
    }
    /// Read the binary representation of ANOTHER object by path, ACL-gated.
    pub fn get_bytes_at(path: &str) -> Option<(String, Vec<u8>)> {
        raw::get_bytes_at(path)
    }
    /// Store `data` as the binary representation of the bound object `this`, with media type
    /// `content_type`. Authorized as a binary `PUT` by the principal the verb runs as, and subject to
    /// `$policy`, the host's blob size cap and the storage quota (ADR-0160). A component that calls it
    /// links only on a host with the `object-binary-write` feature, and a `function` verb gets
    /// `forbidden-side-effect`.
    pub fn set_bytes(content_type: &str, data: &[u8]) -> Result<(), Error> {
        raw::set_bytes(content_type, data)
    }
    /// Store a binary representation on ANOTHER object by path, with the same authority, cap and
    /// quota rules as `set_bytes` and the cross-object write-policy intersection of `set_at`.
    pub fn set_bytes_at(path: &str, content_type: &str, data: &[u8]) -> Result<(), Error> {
        raw::set_bytes_at(path, content_type, data)
    }

    /// One page of [`query`] results, its rows, and the keyset cursor that continues
    /// it. A cursor is OPAQUE: the server chooses what both members hold. Thread the one you were
    /// handed back in unchanged and never build or read one; a server may refuse, with
    /// `invalid-input`, a cursor it did not issue for the same query and caller.
    pub use raw::{QueryCursor, QueryObject, QueryPage};

    /// An ordered, prefix-scoped, ACL-filtered, cursor-paginated object query
    /// (feature `verb-object-query`) — a whole page of objects' readable
    /// property maps in ONE host crossing, instead of the O(rows × properties)
    /// `get_at` loop a collection view otherwise costs.
    ///
    /// `prefix` is empty or ends in `/`, as the object-listing prefix; any other prefix, or one ending
    /// in `/` that no object path can begin with, fails the invocation with `invalid-input`.
    ///
    /// `order_by` orders LEXICOGRAPHICALLY over the string value (`None` = path
    /// order), so push down only orderings whose stored encoding is lexicographically
    /// correct (ISO-8601 dates, zero-padded numbers, text). `predicate` is a single
    /// equality filter over the caller-READABLE value. The host CLAMPS `limit` to a
    /// per-call cap and reads `0` as that cap, so a query can never materialize an
    /// unbounded result set in the guest — chunk well below it and thread the cursor.
    ///
    /// ```ignore
    /// let mut cursor = None;
    /// loop {
    ///     let page = restact_sdk::object::query(
    ///         "t/rows/", Some("ord"), false, None, 200, cursor.as_ref());
    ///     for row in &page.objects { /* row.path, row.properties */ }
    ///     match page.cursor { Some(c) => cursor = Some(c), None => break }
    /// }
    /// ```
    pub fn query(
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        cursor: Option<&QueryCursor>,
    ) -> QueryPage {
        raw::query(prefix, order_by, descending, predicate, limit, cursor)
    }

    /// [`query`] whose rows carry only the properties named in `properties` (feature
    /// `verb-object-query-select`); the rows and their order are those of `query`. A name that is unset,
    /// unreadable or reserved is left out, an empty list selects nothing, and more than 1024 names are
    /// `invalid-input`.
    pub fn query_select(
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        cursor: Option<&QueryCursor>,
        properties: &[&str],
    ) -> QueryPage {
        let properties: Vec<String> = properties.iter().map(|&p| p.into()).collect();
        raw::query_select(prefix, order_by, descending, predicate, limit, cursor, &properties)
    }
}

/// The contract a verb implements: a single side-effecting-or-not entry point.
/// The host supplies the input payload and maps `Ok`/`Err` to the HTTP response.
pub trait Verb {
    /// Handle one invocation. `GET` (function) and `POST` (action) both land here;
    /// the verb's kind is declared at deploy, not in code.
    fn invoke(input: Payload) -> Result<Payload, Error>;
}

/// Wire a [`Verb`] implementation up as the component's exported `invoke`. Call
/// this EXACTLY once, at the crate root of a verb crate:
///
/// ```ignore
/// struct MyVerb;
/// impl restact_sdk::Verb for MyVerb { /* ... */ }
/// restact_sdk::export_verb!(MyVerb);
/// ```
#[macro_export]
macro_rules! export_verb {
    ($verb:ty) => {
        #[doc(hidden)]
        struct __RestactVerbExport;
        impl $crate::InvokeGuest for __RestactVerbExport {
            fn invoke(
                input: $crate::Payload,
            ) -> ::core::result::Result<$crate::Payload, $crate::Error> {
                <$verb as $crate::Verb>::invoke(input)
            }
        }
        // The generated, world-specific export macro emits the single `invoke`
        // cabi shim; the bindings live in `restact_sdk::bindings`.
        $crate::bindings::__export_verb_impl!(__RestactVerbExport with_types_in $crate::bindings);
    };
}

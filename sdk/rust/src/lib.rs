//! `restact-sdk` — ergonomic Rust authoring for REST/ACT verbs.
//!
//! A verb is a `wasm32-wasip2` component targeting the frozen
//! `rest-act:plugin@0.1.0` contract. Writing one by hand means a per-crate
//! `bindings` module (cargo-component) and the raw generated `Guest` trait. This
//! crate generates the `wit-bindgen` bindings ONCE, exposes the host capabilities
//! as plain functions (`log`, and — under features — `compose`), and reduces a
//! verb to a `Verb` impl plus one `export_verb!` line.
//!
//! ## World selection is by feature (keeps the capability manifest exact)
//!
//! A verb's world IS its deny-by-default capability manifest (ADR-0009), so the
//! SDK never silently widens it. Pick the world with a Cargo feature:
//!
//! | features | world | reachable host capabilities |
//! |---|---|---|
//! | *(none)* | `plugin` | `log` |
//! | `compose` | `plugin-compose` | `log`, `compose` |
//! | `object` | `plugin-object` | `log`, `object`, `identity` |
//! | `compose,object` | `plugin-object-compose` | `log`, `compose`, `object`, `identity` |
//! | `event` (implies `object`) | `plugin-object-event` | `log`, `object`, `identity`, `event` |
//! | `compose,event` | `plugin-object-compose-event` | `log`, `compose`, `object`, `identity`, `event` |
//!
//! World selection is exact **at the leaf-crate boundary** — i.e. when the verb
//! crate is the only crate in its build that depends on `restact-sdk`. Cargo
//! features unify across a dependency graph, so a *transitive* dependency that
//! enabled `compose` would widen this crate's world too. That is not a security
//! hole: the host re-derives a component's capabilities from its **actual imports**
//! (not from any guest claim) and still grant-gates `compose`/`object`, so a
//! widened build is accurately reported and gated — never a silent escalation
//! (ADR-0009). Keep verb crates leaf to keep the manifest minimal.
//!
//! ## Authoring a verb
//!
//! ```ignore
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

/// The raw `wit-bindgen` bindings for the selected world. Generated ONCE here so
/// downstream verb crates never touch wit-bindgen directly.
///
/// `generate!` is wrapped in this module deliberately: with `pub_export_macro` it
/// emits `#[macro_export] macro_rules! __export_world_*_cabi` (which lands at the
/// crate root) *and* a sibling `pub use __export_world_*_cabi;`. At the crate root
/// those two collide ("defined multiple times" — the wit-bindgen 0.44 snag); inside
/// a module the `pub use` lands at `bindings::…` while `#[macro_export]` stays at
/// the root, so they no longer clash. The world is chosen by feature so a verb
/// imports EXACTLY the capabilities it declares; each arm emits the same `invoke`
/// export, so exactly one is ever compiled.
///
/// The WIT is **vendored** under `sdk/rust/wit/` (a verbatim copy of the frozen
/// `rest-act:plugin@0.1.0` contract) and referenced by the crate-relative `path:
/// "wit"`, so the crate builds standalone — independent of the repo layout, and
/// publishable. `make check-sdk-wit` guards it against drift from the canonical
/// top-level `wit/`.
pub mod bindings {
    #![allow(clippy::all)]

    #[cfg(not(any(feature = "compose", feature = "object")))]
    wit_bindgen::generate!({
        world: "plugin",
        path: "wit",
        pub_export_macro: true,
        export_macro_name: "__export_verb_impl",
        default_bindings_module: "restact_sdk::bindings",
    });

    #[cfg(all(feature = "compose", not(feature = "object")))]
    wit_bindgen::generate!({
        world: "plugin-compose",
        path: "wit",
        pub_export_macro: true,
        export_macro_name: "__export_verb_impl",
        default_bindings_module: "restact_sdk::bindings",
    });

    #[cfg(all(feature = "object", not(feature = "compose"), not(feature = "event")))]
    wit_bindgen::generate!({
        world: "plugin-object",
        path: "wit",
        pub_export_macro: true,
        export_macro_name: "__export_verb_impl",
        default_bindings_module: "restact_sdk::bindings",
    });

    #[cfg(all(feature = "object", feature = "compose", not(feature = "event")))]
    wit_bindgen::generate!({
        world: "plugin-object-compose",
        path: "wit",
        pub_export_macro: true,
        export_macro_name: "__export_verb_impl",
        default_bindings_module: "restact_sdk::bindings",
    });

    // `event` implies `object` (Cargo feature), so these two worlds cover the
    // object-event and object-compose-event combinations.
    #[cfg(all(feature = "event", not(feature = "compose")))]
    wit_bindgen::generate!({
        world: "plugin-object-event",
        path: "wit",
        pub_export_macro: true,
        export_macro_name: "__export_verb_impl",
        default_bindings_module: "restact_sdk::bindings",
    });

    #[cfg(all(feature = "event", feature = "compose"))]
    wit_bindgen::generate!({
        world: "plugin-object-compose-event",
        path: "wit",
        pub_export_macro: true,
        export_macro_name: "__export_verb_impl",
        default_bindings_module: "restact_sdk::bindings",
    });
}

// Surface the generated WIT types under stable, ergonomic names. The world-level
// exported `invoke` becomes a `Guest` trait; the world-used `Payload`/
// `InvocationError` sit at the bindings root; `LogLevel` lives in the `types`
// interface module (the `plugin` world doesn't `use` it — `host` does).
pub use bindings::{Guest as InvokeGuest, InvocationError, Payload};
pub use bindings::rest_act::plugin::types::LogLevel;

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
    /// An arbitrary `(code, message)` pair (unrecognized codes surface as `422`).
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

/// Invoke another verb by its REST/ACT route id (e.g. `"docs:wordCount"`) under
/// the shared per-request budget, with the caller's attenuated authority. Only
/// available with the `compose` feature (the `plugin-compose`/`plugin-object-compose`
/// world); the host enforces the declared call graph + bounds.
#[cfg(feature = "compose")]
pub fn compose(verb: &str, input: &[u8]) -> Result<Payload, Error> {
    bindings::rest_act::plugin::compose::invoke(verb, input)
}

/// Publish a named `event` carrying `data` (a UTF-8 string, JSON by convention) on
/// `topic` (an object path). Only available with the `event` feature (the
/// `plugin-object-event`/`plugin-object-compose-event` world; `event` implies
/// `object`). GATED — the host grants it only when the verb is deployed with the
/// event capability, and it is a side effect, so a `function` (GET) verb is refused
/// (`forbidden-side-effect`). Errors: `forbidden` (not granted) / `invalid-input`
/// (topic is not an addressable object path).
#[cfg(feature = "event")]
pub fn publish(topic: &str, name: &str, data: &str) -> Result<(), Error> {
    bindings::rest_act::plugin::event::publish(topic, name, data)
}

/// The contract a verb implements: a single side-effecting-or-not entry point.
/// The host supplies the input payload and maps `Ok`/`Err` to the HTTP response.
pub trait Verb {
    /// Handle one invocation. `GET` (function) and `POST` (action) both land here;
    /// the verb's kind is declared at deploy, not in code.
    fn invoke(input: Payload) -> Result<Payload, Error>;
}

// The gated `object` data capability + the ambient `identity` capability are
// reachable under the `object` feature via the raw `bindings` module
// (`restact_sdk::bindings::rest_act::plugin::{object, identity}`); first-class
// ergonomic wrappers for them are a planned follow-up (see sdk/README.md).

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

//! `NativeCtx` — the trusted host-side analogue of a wasm guest's capabilities,
//! handed to a native (host-implemented) verb (ADR-0052).
//!
//! It wraps a [`HostState`] and exposes the SAME object / compose / event / identity
//! behavior the wasm capability host impls provide — by delegating to them, or for the writes to the same
//! inner write they call (past its wall a native handler is refused with a `timeout` value, never trapped) — so a native verb is capability-confined, ACL-gated, attenuated, and billed exactly
//! like a wasm verb (there is ONE implementation of each behavior). It additionally
//! exposes the ordered `query` primitive (the platform's queryable surface for
//! composing verbs, e.g. `feed:candidates`).
//!
//! Native verbs are TRUSTED host code (registered at startup, never uploaded). The
//! recommended pattern is to honor the run-as-caller `principal` + ACLs — which the
//! delegated capability methods do by construction — so a user-facing native verb
//! stays per-caller scoped.

use super::rest_act::plugin::event::Host as _EventHost;
use super::rest_act::plugin::object::Host as _ObjectHost;
use super::*;

/// What [`NativeCtx::subject`] reads on this host (ADR-0173 D1): the same two forms the `identity`
/// interface reports to a guest as `subject-kind`. Defined here because the bindgen enum cannot carry docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectForm {
    /// An identifier private to the verb owner's namespace.
    Pairwise,
    /// The caller's real subject, because the operator discloses it.
    Real,
}

/// Trusted execution context for a native verb. The verb body receives
/// `&mut NativeCtx` and returns `Result<Vec<u8>, InvocationError>` — exactly the shape
/// of the 0.1.0 `invoke(payload) -> result<payload, invocation-error>` export.
pub struct NativeCtx {
    inner: HostState,
    input: Vec<u8>,
    // Set when `subject()`/`invoker()` met a host with no identity key; the frame then fails whatever the handler
    // returns, and every later side effect is refused.
    keyless_fault: std::sync::atomic::AtomicBool,
    // Set when `invoker()`/`real_invoker()` were refused (ADR-0084); the frame then fails in the same way.
    invoker_refused: std::sync::atomic::AtomicBool,
    // The root of a lifecycle hook tree holds the request that fired it, but its answer is not that request's.
    hook_root: bool,
}

impl NativeCtx {
    pub(super) fn new(inner: HostState, input: Vec<u8>) -> Self {
        Self {
            inner,
            input,
            keyless_fault: std::sync::atomic::AtomicBool::new(false),
            invoker_refused: std::sync::atomic::AtomicBool::new(false),
            hook_root: false,
        }
    }

    pub(super) fn with_hook_root(mut self, hook_root: bool) -> Self {
        self.hook_root = hook_root;
        self
    }

    /// The frame's wall, for the at-return verdict.
    pub(super) fn wall(&self) -> &WallGuard {
        &self.inner.wall
    }

    /// Run one write-shaped host call the way a guest import does: the ancestor-creation probe is bounded by the
    /// frame's wall, and a timeout the probe raises counts as a refusal so the frame ends as a timeout. The
    /// thread's probe flag never outlives the call, so it cannot trap an unrelated import later.
    fn probed<T>(
        &mut self,
        f: impl FnOnce(&mut HostState) -> Result<T, InvocationError>,
    ) -> Result<T, InvocationError> {
        let _probe = write_probe_scope(self.inner.wall.deadline);
        let r = f(&mut self.inner);
        if PROBE_TIMED_OUT.with(|c| c.replace(false)) && matches!(&r, Err(e) if e.code == "timeout") {
            self.inner.wall.refused.store(true, Ordering::Release);
        }
        r
    }

    /// The handler-facing error for a trap an import wrapper raised: a refusal for starting past the wall is a
    /// `timeout` (and latches the frame's refusal), anything else is `internal`.
    fn trap_ie(&self, e: wasmtime::Error) -> InvocationError {
        if matches!(e.downcast_ref::<StoreFaultTrap>(), Some(StoreFaultTrap(InvokeError::Timeout))) {
            self.inner.wall.refused.store(true, Ordering::Release);
        }
        if self.inner.wall.refused() {
            return ie("timeout", "the verb's wall-clock limit passed before this call started".into());
        }
        ie("internal", e.to_string())
    }

    pub(super) fn failed_children(&mut self) -> &mut crate::failure::ChildFailures {
        &mut self.inner.failed_children
    }

    pub(super) fn property_refusal(&self) -> Option<&super::PropertyRefusal> {
        self.inner.property_refusal.as_ref()
    }

    /// The HTTP request's context, on the root frame only.
    pub(super) fn request(&self) -> Option<&crate::request::RequestContext> {
        self.inner.request.as_deref()
    }

    pub(super) fn keyless_fault(&self) -> bool {
        self.keyless_fault.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Report a keyless fault to the handler and latch it for the frame (ADR-0173 D9).
    fn keyless(&self) -> InvocationError {
        self.keyless_fault.store(true, std::sync::atomic::Ordering::Release);
        ie("internal", KEYLESS_MESSAGE.into())
    }

    /// The refusal of a read of the originator that the handler met, whatever it did with the error.
    pub(super) fn invoker_fault(&self) -> Option<InvokeError> {
        if !self.invoker_refused.load(Ordering::Acquire) {
            return None;
        }
        self.inner.invoker_refusal()
    }

    /// Refuse a read of the originator this frame may not make, and latch it for the frame.
    fn admit_invoker(&self) -> Result<(), InvocationError> {
        let Some(refusal) = self.inner.invoker_refusal() else { return Ok(()) };
        self.invoker_refused.store(true, Ordering::Release);
        Err(crate::wasm_exec::invoke_error_to_ie(refusal))
    }

    /// Refuse a side effect once the frame has failed (a keyless fault, or a refused read of the originator): a
    /// guest stops at its trap, so a handler that swallowed the error must not go on to write, publish or compose.
    fn effects_open(&self) -> Result<(), InvocationError> {
        if self.keyless_fault() {
            return Err(ie("internal", KEYLESS_MESSAGE.into()));
        }
        match self.invoker_fault() {
            Some(refusal) => Err(crate::wasm_exec::invoke_error_to_ie(refusal)),
            None => Ok(()),
        }
    }

    /// The write scope this frame's call tree runs under (ADR-0187).
    #[cfg(test)]
    pub(crate) fn tree_write_scope(&self) -> Option<&Arc<crate::write_scope::TreeWriteScope>> {
        self.inner.write_scope.as_ref()
    }

    /// The real subject this frame runs as.
    #[cfg(test)]
    pub(crate) fn frame_subject(&self) -> Option<String> {
        self.inner.principal.subject.clone()
    }

    /// The per-invocation object-data buffer (merged into the store on success).
    pub(super) fn committed_data(&self) -> Option<&ObjData> {
        self.inner.data.as_ref()
    }

    /// What the frame held for its commit, once it has committed.
    pub(super) fn take_held(&mut self) -> super::frame::HeldEvents {
        std::mem::take(&mut self.inner.held)
    }

    /// The request input payload (JSON by convention).
    pub fn input(&self) -> &[u8] {
        &self.input
    }

    /// The CONCRETE object path this verb was invoked on (e.g. `users/alice` for an
    /// accessor `users/{id}:get` hit on `users/alice`) — what an accessor needs to know
    /// WHICH object it is rendering. Empty for an unbound (`:verb`) route.
    pub fn object_path(&self) -> &str {
        super::split_route(&self.inner.verb).0
    }

    // ---- object capability (ADR-0023/0033), gated on the verb's grant ----------

    /// Read a declared property of the bound object `this` (`object.get`). A non-string value
    /// reads as its canonical JSON text; use [`Self::get_value`] for the typed value.
    /// A store fault is `unavailable`, never `None`.
    pub fn get(&mut self, name: &str) -> Result<Option<String>, InvocationError> {
        Ok(self.get_value(name)?.map(|v| crate::store::value_text(&v)))
    }
    /// Write a string to a declared property of the bound object `this` (`object.set`).
    pub fn set(&mut self, name: &str, value: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        self.probed(|s| s.set_value(name.to_string(), serde_json::Value::String(value.to_string()), false))
    }
    /// Read a property of ANOTHER object by path (`object.get-at`), ACL-gated.
    /// A store fault is `unavailable`, never `None` (which is absent or not readable).
    pub fn get_at(&mut self, path: &str, name: &str) -> Result<Option<String>, InvocationError> {
        Ok(self.get_value_at(path, name)?.map(|v| crate::store::value_text(&v)))
    }
    /// Write a string property on ANOTHER object by path (`object.set-at`), ACL-gated.
    pub fn set_at(&mut self, path: &str, name: &str, value: &str) -> Result<(), InvocationError> {
        self.set_value_at(path, name, &serde_json::Value::String(value.to_string()))
    }

    /// [`Self::get`] with the stored JSON type (ADR-0136): a string is `Value::String`.
    pub fn get_value(&mut self, name: &str) -> Result<Option<serde_json::Value>, InvocationError> {
        self.inner.get_value(name.to_string()).map_err(crate::wasm_exec::invoke_error_to_ie)
    }
    /// [`Self::set`] of any JSON value but `null`; the number rule applies (`invalid-input`).
    pub fn set_value(&mut self, name: &str, value: &serde_json::Value) -> Result<(), InvocationError> {
        self.effects_open()?;
        let v =
            crate::canonical_json::normalize_value(value.clone()).map_err(|e| ie("invalid-input", e.to_string()))?;
        self.probed(|s| s.set_value(name.to_string(), v, false))
    }
    /// [`Self::get_at`] with the stored JSON type.
    pub fn get_value_at(&mut self, path: &str, name: &str) -> Result<Option<serde_json::Value>, InvocationError> {
        self.inner
            .get_at_value(super::strip_leading_slash(path.to_string()), name.to_string())
            .map_err(crate::wasm_exec::invoke_error_to_ie)
    }
    /// Several properties of the object at `path` in one read (`object.get-many-at`, ADR-0237): each name
    /// [`Self::get_value_at`] would give a value for, with it, in byte order. The object's record is read once.
    /// More than 2048 names are `invalid-input`, and inherited and shared values too large together `memory-limit`.
    pub fn get_many_at(
        &mut self,
        path: &str,
        names: &[&str],
    ) -> Result<Vec<(String, serde_json::Value)>, InvocationError> {
        let names = names.iter().map(|name| name.to_string()).collect();
        self.inner
            .get_many_at_values(super::strip_leading_slash(path.to_string()), names)
            .map_err(crate::wasm_exec::invoke_error_to_ie)
    }
    /// [`Self::set_at`] of any JSON value but `null`; the number rule applies (`invalid-input`).
    pub fn set_value_at(&mut self, path: &str, name: &str, value: &serde_json::Value) -> Result<(), InvocationError> {
        self.effects_open()?;
        let v =
            crate::canonical_json::normalize_value(value.clone()).map_err(|e| ie("invalid-input", e.to_string()))?;
        self.probed(|s| s.set_at_value(super::strip_leading_slash(path.to_string()), name.to_string(), v, false))
    }

    /// Write a string property only if an object is stored at `path` (`object.update-at`): never creates.
    pub fn update_at(&mut self, path: &str, name: &str, value: &str) -> Result<(), InvocationError> {
        self.update_value_at(path, name, &serde_json::Value::String(value.to_string()))
    }
    /// [`Self::update_at`] of any JSON value but `null`; the number rule applies (`invalid-input`).
    pub fn update_value_at(
        &mut self,
        path: &str,
        name: &str,
        value: &serde_json::Value,
    ) -> Result<(), InvocationError> {
        self.effects_open()?;
        let v =
            crate::canonical_json::normalize_value(value.clone()).map_err(|e| ie("invalid-input", e.to_string()))?;
        self.probed(|s| {
            s.write_at(super::strip_leading_slash(path.to_string()), name.to_string(), v, super::PropWrite::Update)
        })
    }
    /// [`Self::update_at`], only if the property `compare` names (`name` with none) equals `expected`, or only
    /// if it is absent when `expected` is `None` (`object.update-at-if`). The swap commits at the call; refused
    /// `unsupported-consistency` at the `atomic-invocation` level.
    pub fn update_at_if(
        &mut self,
        path: &str,
        name: &str,
        value: &str,
        expected: Option<&str>,
        compare: Option<&str>,
    ) -> Result<(), InvocationError> {
        let text = |v: &str| serde_json::Value::String(v.to_string());
        let expected = expected.map(text);
        self.update_value_at_if(path, name, &text(value), expected.as_ref(), compare)
    }
    /// [`Self::update_at_if`] of any JSON value but `null`, compared with its JSON type; the number rule applies to
    /// both values (`invalid-input`).
    pub fn update_value_at_if(
        &mut self,
        path: &str,
        name: &str,
        value: &serde_json::Value,
        expected: Option<&serde_json::Value>,
        compare: Option<&str>,
    ) -> Result<(), InvocationError> {
        self.effects_open()?;
        let value = stored_form(value)?;
        let expected = expected.map(stored_form).transpose()?;
        let swap = super::Swap::Update { value, compare: compare.map(str::to_string) };
        self.probed(|s| s.swap_at(super::strip_leading_slash(path.to_string()), name.to_string(), expected, swap))
    }

    /// [`Self::remove_at`], only if the property `compare` names (`name` with none) equals `expected`, or only if it
    /// is absent when `expected` is `None` (`object.remove-at-if`). The removal commits at the call; refused
    /// `unsupported-consistency` at the `atomic-invocation` level.
    pub fn remove_at_if(
        &mut self,
        path: &str,
        name: &str,
        expected: Option<&str>,
        compare: Option<&str>,
    ) -> Result<(), InvocationError> {
        let expected = expected.map(|v| serde_json::Value::String(v.to_string()));
        self.remove_value_at_if(path, name, expected.as_ref(), compare)
    }
    /// [`Self::remove_at_if`] with an `expected` of any JSON value but `null`, compared with its JSON type; the
    /// number rule applies to it (`invalid-input`).
    pub fn remove_value_at_if(
        &mut self,
        path: &str,
        name: &str,
        expected: Option<&serde_json::Value>,
        compare: Option<&str>,
    ) -> Result<(), InvocationError> {
        self.effects_open()?;
        let expected = expected.map(stored_form).transpose()?;
        let swap = super::Swap::Remove { compare: compare.map(str::to_string) };
        let path = super::strip_leading_slash(path.to_string());
        self.probed(|s| s.swap_at(path, name.to_string(), expected, swap))
    }

    /// Remove a property of the bound object `this` (`object.remove`).
    pub fn remove(&mut self, name: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        self.probed(|s| _ObjectHost::remove(s, name.to_string()))
    }
    /// Remove a property of ANOTHER object by path (`object.remove-at`), ACL-gated.
    pub fn remove_at(&mut self, path: &str, name: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        _ObjectHost::remove_at(&mut self.inner, path.to_string(), name.to_string()).map_err(|e| self.trap_ie(e))?
    }

    /// Delete the bound object `this` (`object.delete`).
    pub fn delete(&mut self) -> Result<(), InvocationError> {
        self.effects_open()?;
        self.probed(|s| s.delete_value())
    }
    /// Delete ANOTHER object by path (`object.delete-at`), ACL-gated.
    pub fn delete_at(&mut self, path: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        self.probed(|s| s.delete_at_value(super::strip_leading_slash(path.to_string())))
    }
    /// Remove the binary value of the bound object `this` (`object.remove-bytes`).
    pub fn remove_bytes(&mut self) -> Result<(), InvocationError> {
        self.effects_open()?;
        self.probed(|s| s.remove_bytes_value(None))
    }
    /// Remove the binary value of ANOTHER object by path (`object.remove-bytes-at`), ACL-gated.
    pub fn remove_bytes_at(&mut self, path: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        self.probed(|s| s.remove_bytes_value(Some(super::strip_leading_slash(path.to_string()))))
    }

    // ---- compose (ADR-0009/0022) -----------------------------------------------

    /// Invoke another verb (`compose.invoke`): deny-by-default (declared calls),
    /// attenuated, budgeted, cycle/fan-out-bounded — through the same `invoke_core`.
    pub fn compose(&mut self, verb: &str, input: Vec<u8>) -> Result<Vec<u8>, InvocationError> {
        self.effects_open()?;
        // The child runs its own probe scopes; only this frame's own refusal can leave the flag set.
        let r = self.inner.compose_invoke_inner(verb.to_string(), input);
        PROBE_TIMED_OUT.with(|c| c.set(false));
        r
    }

    /// [`Self::compose`] within `limits` (`compose.invoke-limited`): `call-limit` when one of them ended the call.
    pub fn compose_limited(
        &mut self,
        verb: &str,
        input: Vec<u8>,
        limits: CallLimits,
    ) -> Result<Vec<u8>, InvocationError> {
        self.effects_open()?;
        let r = self.inner.compose_within(verb.to_string(), input, Some(limits));
        PROBE_TIMED_OUT.with(|c| c.set(false));
        r
    }

    // ---- event publish (ADR-0039) ----------------------------------------------

    /// Publish an event on a topic (`event.publish`); refused for a `function`.
    pub fn publish(&mut self, topic: &str, name: &str, data: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        // ADR-0120 D2 (also enforced inside `_EventHost::publish`).
        _EventHost::publish(&mut self.inner, topic.to_string(), name.to_string(), data.to_string())
            .map_err(|e| self.trap_ie(e))?
    }

    /// [`Self::publish`] for the streams open on the topic only, kept nowhere (`event.publish-ephemeral`, ADR-0233).
    pub fn publish_ephemeral(&mut self, topic: &str, name: &str, data: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        _EventHost::publish_ephemeral(&mut self.inner, topic.to_string(), name.to_string(), data.to_string())
            .map_err(|e| self.trap_ie(e))?
    }

    // ---- identity (ADR-0027, ADR-0173 D9), ambient ------------------------------
    //
    // The default accessors answer what a guest of the same owner reads in this frame, so a value a native
    // verb returns to a composing upload is never the real identity. The real values are the `real_*` family below.

    /// The caller's identifier as a guest of this verb's owner reads it: pairwise over the owner, or the real
    /// subject when the operator discloses. `Ok(None)` when anonymous. A host with no key fails the frame with
    /// `internal`, even if the handler ignores the error, and every later write, publish or compose of the
    /// frame is refused with the same error. For the real subject see [`Self::real_subject`].
    pub fn subject(&self) -> Result<Option<String>, InvocationError> {
        self.inner.visible_subject(&self.inner.principal.subject).map_err(|_| self.keyless())
    }
    /// The frame originator (ADR-0084) as [`Self::subject`] reads it; `Ok(None)` when it is anonymous. The read
    /// is refused `forbidden` without `invoker_grant` (`NativeVerbSpec`), or when a call on the way down did not
    /// pass the originator on; the invocation then fails with that refusal even if the handler ignores it. For the
    /// real originator see [`Self::real_invoker`].
    pub fn invoker(&self) -> Result<Option<String>, InvocationError> {
        self.admit_invoker()?;
        self.inner.visible_invoker().map_err(|_| self.keyless())
    }
    /// The named claim, only when the operator lists it in `RESTACT_IDENTITY_CLAIMS` or discloses (a claim
    /// can name its subject). For any claim see [`Self::real_claim`].
    pub fn claim(&self, name: &str) -> Option<String> {
        self.inner.visible_claim(name)
    }
    /// The delegation actor (ADR-0109 D11), ambient: the fixed string `delegated` when a delegation bounds
    /// this frame, the real actor id when the operator discloses, `None` otherwise. For the real actor see
    /// [`Self::real_actor`].
    pub fn actor(&self) -> Option<String> {
        self.inner.visible_actor()
    }
    /// Whether [`Self::subject`] is pairwise or real on this host.
    pub fn subject_kind(&self) -> SubjectForm {
        match self.inner.visible_subject_form() {
            super::rest_act::plugin::identity::SubjectForm::Real => SubjectForm::Real,
            super::rest_act::plugin::identity::SubjectForm::Pairwise => SubjectForm::Pairwise,
        }
    }
    /// True when the caller has no subject.
    pub fn is_anonymous(&self) -> bool {
        self.inner.principal.is_anonymous()
    }
    /// Roles the caller's credential carries.
    pub fn roles(&self) -> &[String] {
        &self.inner.principal.roles
    }
    /// Scopes the caller's credential carries.
    pub fn scopes(&self) -> &[String] {
        &self.inner.principal.scopes
    }
    /// Groups the caller belongs to.
    pub fn groups(&self) -> &[String] {
        &self.inner.principal.groups
    }
    /// Write the caller's real subject to a declared property of the bound object `this` (`object.set-subject`),
    /// through the same checks as [`Self::set`]. The way to name the caller for a `prop:` matcher without
    /// reading it. An anonymous caller is refused `forbidden`, and on a pairwise host so is a caller who has not
    /// consented (the `identity:disclose` scope), unless the frame is on its verb owner's own chain.
    pub fn set_subject(&mut self, name: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        // The same consent rule as the Wasm import (ADR-0181), decided before any store access.
        self.inner.subject_consent()?;
        let (v, check_only) = self.inner.subject_write();
        self.probed(|s| s.set_value(name.to_string(), v, check_only))
    }
    /// [`Self::set_subject`] on ANOTHER object by path (`object.set-subject-at`), ACL-gated.
    pub fn set_subject_at(&mut self, path: &str, name: &str) -> Result<(), InvocationError> {
        self.effects_open()?;
        self.inner.subject_consent()?;
        let (v, check_only) = self.inner.subject_write();
        self.probed(|s| s.set_at_value(super::strip_leading_slash(path.to_string()), name.to_string(), v, check_only))
    }

    // ---- the real identity (ADR-0173 D9) -----------------------------------------
    //
    // Server-side use only (audit, credential lookup, the embedder's own records). The value must never
    // reach a verb an untrusted party wrote: not this verb's output, a property such a verb may read, an
    // event, or a composed input. To name the caller for a `prop:` matcher, use `set_subject`.

    /// The runs-as principal. Server-side use only: the value must never reach a verb an untrusted party
    /// wrote (its output, a readable property, an event, a composed input).
    pub fn real_principal(&self) -> &Principal {
        &self.inner.principal
    }
    /// The caller's real subject, or `None` when anonymous. Server-side use only: the value must never reach
    /// a verb an untrusted party wrote (its output, a readable property, an event, a composed input). To name
    /// the caller for a `prop:` matcher, use [`Self::set_subject`].
    pub fn real_subject(&self) -> Option<String> {
        self.inner.principal.subject.clone()
    }
    /// The named claim from the caller's credential, whatever it is. Server-side use only: the value must
    /// never reach a verb an untrusted party wrote (its output, a readable property, an event, a composed input).
    pub fn real_claim(&self, name: &str) -> Option<String> {
        self.inner.principal.claims.get(name).cloned()
    }
    /// The real frame originator, `Ok(None)` when it is anonymous, refused as [`Self::invoker`] is. Server-side
    /// use only: the value must never reach a verb an untrusted party wrote (its output, a readable property, an
    /// event, a composed input).
    pub fn real_invoker(&self) -> Result<Option<String>, InvocationError> {
        self.admit_invoker()?;
        Ok(self.inner.invoker.subject.clone())
    }
    /// The real delegation actor id from the frame record, `None` when no delegation bounds this frame.
    /// Server-side use only: the value must never reach a verb an untrusted party wrote (its output, a
    /// readable property, an event, a composed input).
    pub fn real_actor(&self) -> Option<String> {
        self.inner.actor.clone()
    }

    // ---- representation negotiation (ADR-0053) -------------------------

    /// The request `Accept` header value, if any (present on the ROOT frame only).
    /// A native verb negotiates its representation on this (e.g. `application/activity+json`).
    pub fn accept(&self) -> Option<&str> {
        self.inner.request.as_ref().and_then(|r| r.accept())
    }
    /// A request header by name (case-insensitive) — e.g. `Signature`/`Digest`/`Date`
    /// for a federation inbox verifying an HTTP Signature. Root frame only. Native
    /// verbs are trusted, so full header access is granted (unlike an uploaded verb).
    /// An identity-bearing header (`Authorization`, a trusted identity header) carries the real identity and
    /// falls under the same rule as the `real_*` accessors: it must never reach a verb an untrusted party wrote.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.inner.request.as_ref().and_then(|r| r.header(name))
    }
    /// The request method (`GET`/`POST`/…), or `""` if not the root frame.
    pub fn method(&self) -> &str {
        self.inner.request.as_ref().map(|r| r.method.as_str()).unwrap_or("")
    }
    /// Set the response `Content-Type` for THIS invocation, overriding the deploy-time
    /// `produces` (the verb chose a representation by `accept`). No-op off the root frame and in a lifecycle hook.
    pub fn set_content_type(&self, content_type: &str) {
        if let Some(r) = self.inner.request.as_ref().filter(|_| !self.hook_root) {
            r.set_content_type(content_type);
        }
    }

    // ---- ordered object query (ADR-0052 / Collections conventions) -------------

    /// Ordered, prefix-scoped, ACL-filtered object query, run AS the caller. The
    /// platform's queryable surface for composing verbs (e.g. a native `feed:candidates`
    /// an uploaded `timeline:list` composes). Returns each readable object + an opaque,
    /// SEALED continuation token when more remain (ADR-0071 A1); pass it back as
    /// `cursor` unchanged. A cursor this host did not issue for this exact query and caller
    /// is `InvocationError { code: "invalid-input" }`. So is a prefix the object listing refuses (a non-empty
    /// one without the trailing `/`, or one that cannot begin an object path); it reads nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn query(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), InvocationError> {
        self.inner
            .ctx
            .query_objects(
                crate::page_token::TokenPlane::Query,
                super::without_leading_slash(prefix),
                order_by,
                descending,
                predicate,
                limit,
                cursor,
                &self.inner.principal,
            )
            .map_err(page_token_ie)
    }

    // ---- binary object values (ADR-0053) -------------------------------

    /// Read a stored binary object's `(content_type, bytes)` by path, ACL-gated AS the
    /// caller. The platform's binary-read surface for composing verbs — e.g. an
    /// `avatar:get` accessor that reads the stored image, transforms it, and returns
    /// the bytes (verb output is already binary). `None` if absent / not binary /
    /// read-denied; a store fault is `unavailable` and a dangling or corrupt blob `internal`.
    pub fn get_bytes(&self, path: &str) -> Result<Option<(String, Vec<u8>)>, InvocationError> {
        let path = super::strip_leading_slash(path.to_string());
        // Through the frame's view: a path it deleted reads as absent, and a value it removed or staged as it stands.
        self.inner.read_blob(&path).map_err(|e| match e.downcast::<StoreFaultTrap>() {
            Ok(StoreFaultTrap(fault)) => crate::wasm_exec::invoke_error_to_ie(fault),
            Err(e) => self.trap_ie(e),
        })
    }

    // ---- async I/O bridge (ADR-0052) -------------------------------------------

    /// Drive an `async` future to completion from inside the (synchronous) native verb
    /// — e.g. an outbound HTTP call for ActivityPub federation delivery, or a signed
    /// fetch of a remote actor's key. In-process the future runs on the host's own
    /// runtime (the verb is on the blocking pool); in an isolation worker, a plain thread
    /// with no runtime, on a temporary current-thread one. `None` if a runtime cannot be
    /// created (resource exhaustion), if called from an async context,
    /// once the frame has met a keyless fault or a refused read of the originator,
    /// or once the frame's wall has passed (the future is
    /// then dropped unpolled and the refusal latches, so the frame ends as a timeout). The call BLOCKS the
    /// thread for the future's duration and is cut at the frame's wall: a future still running then is dropped,
    /// `None` is returned and the frame ends as a timeout. For large fan-outs use the schedule/async-operation
    /// path rather than blocking one request. (Untrusted *uploaded* verbs reach the outside through ADR-0051's
    /// broker, not this.)
    ///
    /// In-process, tasks the future spawns run on the host runtime and are not cancelled when `block_on` returns.
    ///
    /// INVARIANT: never call a native verb inline from an async task; invocation is
    /// dispatched off-reactor (in-process via the host's blocking hops, the isolation
    /// worker on a plain OS thread), the same discipline wasmtime-wasi's sync shims require.
    pub fn block_on<F: std::future::Future>(&self, fut: F) -> Option<F::Output> {
        // After the frame has failed the future is dropped unrun (`None`), like the writers' refusal.
        if self.effects_open().is_err() {
            return None;
        }
        // A call started after the wall takes no effect, as for the writers; one still running at the wall is cut.
        let wall = &self.inner.wall;
        if wall.expired() {
            wall.refused.store(true, Ordering::Release);
            return None;
        }
        let Some(deadline) = wall.deadline else { return run_off_reactor(fut) };
        // The timer needs the runtime `run_off_reactor` drives the future on, so the bound goes inside the future.
        let out = run_off_reactor(async move {
            tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), fut).await.ok()
        })?;
        if out.is_none() {
            wall.refused.store(true, Ordering::Release);
        }
        out
    }
}

thread_local! {
    // True while this thread runs a closure the host handed to `spawn_blocking`. Tokio sets the runtime handle
    // on a blocking-pool thread and on a worker thread alike and has no public "is this thread inside the
    // executor" check, so the host marks the one case it can prove.
    static ON_BLOCKING_POOL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Restores the previous marker value on drop, so a panic cannot leave a pooled thread marked.
struct PoolMark(bool);

impl PoolMark {
    fn set(on: bool) -> Self {
        Self(ON_BLOCKING_POOL.with(|c| c.replace(on)))
    }
}

impl Drop for PoolMark {
    fn drop(&mut self) {
        ON_BLOCKING_POOL.with(|c| c.set(self.0));
    }
}

/// The form a value is stored and compared in.
fn stored_form(v: &serde_json::Value) -> Result<serde_json::Value, InvocationError> {
    crate::canonical_json::normalize_value(v.clone()).map_err(|e| ie("invalid-input", e.to_string()))
}

/// Run `f`, a closure the host passes to `spawn_blocking`, with the thread marked as a blocking-pool thread so a
/// native's [`NativeCtx::block_on`] may drive its future on the runtime. Every host hop that can reach a native
/// verb goes through this; a hop that skips it makes the native's `block_on` answer `None`.
pub(crate) fn on_blocking_pool<R>(f: impl FnOnce() -> R) -> R {
    let _mark = PoolMark::set(true);
    f()
}

/// Drive `fut` to completion off the reactor.
/// - A thread with no tokio runtime (the isolation worker) uses a temporary current-thread runtime.
/// - A marked blocking-pool thread (see [`on_blocking_pool`]) runs it on the host's runtime, so its timers and
///   IO are the ones the rest of the host uses. The marker is cleared while the future runs, so a native
///   reached from inside it is refused rather than nesting a runtime. `block_in_place` lets this work when
///   a route handler already sits in a `Handle::block_on` on that thread; the one case still left to panic is
///   a current-thread runtime's `block_on` or a `LocalSet` on the thread.
/// - Any other thread that carries a handle (a runtime worker, a task poll, an unmarked hop) gets `None`:
///   blocking there would panic or stall the executor, so a misuse degrades instead of crashing the process.
///
/// Returns `None` as well if a temporary runtime cannot be created.
pub(crate) fn run_off_reactor<F: std::future::Future>(fut: F) -> Option<F::Output> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if ON_BLOCKING_POOL.with(|c| c.get()) => {
            let _unmarked = PoolMark::set(false);
            Some(tokio::task::block_in_place(|| handle.block_on(fut)))
        }
        Ok(_) => {
            tracing::error!(
                target: crate::telemetry::facade::TARGET_WASM,
                "restact: NativeCtx::block_on called from an async context; refusing (would panic)"
            );
            None
        }
        Err(_) => tokio::runtime::Builder::new_current_thread().enable_all().build().ok().map(|rt| rt.block_on(fut)),
    }
}

/// Whether an upload may define a route that resolution would prefer over a native verb: a deeper pattern, or
/// one of the same depth with a literal where the native has `{id}` (ADR-0052 sub-decision 2). A write at the
/// native's own route is refused whatever this says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shadow {
    /// Refuse such a definition with 403 `forbidden`. The default.
    #[default]
    Deny,
    /// Admit it under every other rule; it wins where resolution says it does.
    Allow,
}

/// Metadata for registering a native verb — everything a `DeployedVerb` carries except
/// the route + the handler. Fields are public; [`NativeVerbSpec::new`] gives safe
/// defaults (no grants, default limits) to tweak. `#[non_exhaustive]` — construct it via
/// `new(..)` then set fields, so the 0.x embedding surface can grow additively.
#[derive(Clone)]
#[non_exhaustive]
pub struct NativeVerbSpec {
    /// Whether the verb is a safe function or a side-effecting action.
    pub kind: VerbKind,
    /// Fuel, memory and time limits the verb runs under.
    pub limits: Limits,
    /// Interface ids surfaced in discovery as the verb's capability manifest.
    pub imports: Vec<String>,
    /// Verbs this one may call through composition.
    pub allowed_calls: std::collections::HashSet<String>,
    /// Who may read, execute or write the verb.
    pub policy: crate::policy::Policy,
    /// Whether the verb may compose other verbs.
    pub granted_compose: bool,
    /// Whether the verb may read and write object data: its bound object, and other objects by
    /// path under the ACLs of the principal it runs as.
    pub granted_data: bool,
    /// Whether the verb may publish events.
    pub granted_event: bool,
    /// Whether this native verb is granted the `llm` typed-connector
    /// capability (ADR-0095). Default false — a native verb is host Rust code,
    /// never a wasm import declaration, so this exists only for embedding-API
    /// symmetry with the other grant flags.
    pub granted_llm: bool,
    /// Media type the verb's response carries, advertised in discovery.
    pub produces: Option<String>,
    /// Data properties the verb declares on its bound object.
    pub data_properties: Vec<crate::policy::PropertyDef>,
    /// Run under the verb owner's authority instead of the caller's.
    pub runs_as_owner: bool,
    /// The invoker grant (ADR-0084): whether this native verb may read
    /// `identity.invoker()`. Default false (deny-by-default).
    pub invoker_grant: bool,
    /// The accounts allowed to call this verb in another's name, each a `sub:<id>` matcher (ADR-0084 rule 7).
    /// Default empty. A list the policy endpoint would refuse keeps the server from starting.
    pub invoker_via: Vec<String>,
    /// Whether an upload may shadow this verb with a more specific definition. Default [`Shadow::Deny`].
    pub shadow: Shadow,
}

impl NativeVerbSpec {
    /// A spec with no capability grants and default limits, for `kind` under `policy`.
    pub fn new(kind: VerbKind, policy: crate::policy::Policy) -> Self {
        Self {
            kind,
            limits: Limits::default(),
            imports: Vec::new(),
            allowed_calls: std::collections::HashSet::new(),
            policy,
            granted_compose: false,
            granted_data: false,
            granted_event: false,
            granted_llm: false,
            produces: None,
            data_properties: Vec::new(),
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            shadow: Shadow::Deny,
        }
    }

    /// Set whether an upload may shadow this verb (builder form of the `shadow` field).
    #[must_use]
    pub fn shadow(mut self, shadow: Shadow) -> Self {
        self.shadow = shadow;
        self
    }
}

impl WasmtimeExecutor {
    /// Register a native (host-implemented) verb (ADR-0052) at `route`. No write names its key, and a
    /// more specific upload is refused unless `spec.shadow` is [`Shadow::Allow`]. The embedding platform exposes its own
    /// functionality this way; the handler runs capability-confined, ACL-gated,
    /// attenuated, and billed exactly like a wasm verb. Generalizes `bootstrap`.
    pub fn register_native_verb(&self, route: &str, spec: NativeVerbSpec, handler: NativeHandler) {
        if let Err(e) = crate::policy::parse_invoker_via(&spec.invoker_via) {
            tracing::error!(target: crate::telemetry::facade::TARGET_BOOT, "native verb {route}: {e}; no account is listed");
        }
        let (object_path, verb) = split_route(route);
        let deny_shadow = spec.shadow == Shadow::Deny;
        let dv = native_definition(route, spec, handler);
        self.ctx.registry.insert_native(object_path, verb, dv, deny_shadow);
    }
}

fn native_definition(route: &str, spec: NativeVerbSpec, handler: NativeHandler) -> DeployedVerb {
    // A native has no record write, so its edges take its own kind: the parent and every worker agree
    // whatever their registries held at registration (ADR-0043).
    let action_calls = if spec.kind == VerbKind::Action { spec.allowed_calls.clone() } else { Default::default() };
    DeployedVerb {
        owner_authored: false,
        code_writer: crate::registry::CodeWriter::NotOwner,
        anonymous_code: false,
        http: None,
        sha256: format!("native:{route}"),
        kind: spec.kind,
        limits: spec.limits,
        imports: spec.imports,
        allowed_calls: spec.allowed_calls,
        action_calls,
        call_owners: Default::default(),
        policy: spec.policy,
        granted_compose: spec.granted_compose,
        granted_data: spec.granted_data,
        granted_event: effective_event_grant(spec.kind, spec.granted_event),
        granted_llm: spec.granted_llm,
        declared: DeclaredGrants {
            compose: spec.granted_compose,
            data: spec.granted_data,
            event: spec.granted_event,
            llm: spec.granted_llm,
            held: Default::default(),
            settled: true,
        },
        source_media_type: super::NATIVE_SOURCE_MEDIA_TYPE.to_string(),
        source_sha256: None,
        produces: spec.produces,
        // ADR-0102: native (host-registered) verbs carry no description —
        // the ADR's declared-at-deploy surface is `?description=` on
        // `POST /act/modules`, which a native verb never goes through.
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        data_properties: spec.data_properties.into_iter().map(std::sync::Arc::new).collect(),
        runs_as_owner: spec.runs_as_owner,
        invoker_grant: spec.invoker_grant,
        // A list that does not parse admits nobody; the server has already refused to start on one.
        invoker_via: crate::policy::parse_invoker_via(&spec.invoker_via).unwrap_or_default(),
        elevated: None,
        paused: false,
        code_fault: None,
        native: Some(handler),
    }
}

/// The guest-visible form of a query's page-token fault.
fn page_token_ie(e: crate::PageTokenError) -> InvocationError {
    match e {
        crate::PageTokenError::Refused | crate::PageTokenError::PrefixRefused(_) => ie("invalid-input", e.to_string()),
        // Native queries carry no deadline, so this is unreachable; treated as unavailable.
        crate::PageTokenError::StoreUnavailable
        | crate::PageTokenError::DeadlinePassed
        | crate::PageTokenError::Unready(_) => ie("unavailable", e.to_string()),
        crate::PageTokenError::ScanBound => ie("unsupported-feature", e.to_string()),
        crate::PageTokenError::SealFailed => ie("internal", e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{page_token_ie, run_off_reactor};

    #[test]
    fn query_faults_map_to_registered_codes() {
        use crate::PageTokenError::*;
        assert_eq!(page_token_ie(Refused).code, "invalid-input");
        assert_eq!(page_token_ie(StoreUnavailable).code, "unavailable");
        assert_eq!(page_token_ie(SealFailed).code, "internal");
        assert_eq!(page_token_ie(ScanBound).code, "unsupported-feature");
        assert_eq!(page_token_ie(PrefixRefused("x")).code, "invalid-input");
    }

    #[test]
    fn run_off_reactor_runs_on_a_plain_thread() {
        // No ambient runtime → builds a temporary one and drives the future.
        assert_eq!(run_off_reactor(async { 21 + 21 }), Some(42));
    }

    /// The in-process server runs a native on a `spawn_blocking` thread, where tokio sets the runtime handle:
    /// there the future must run (restactd#2059), a timer included. The hop is the production one, so dropping
    /// its mark fails this test.
    #[test]
    fn run_off_reactor_runs_on_a_blocking_pool_thread() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let got = rt.block_on(async {
            let limiter = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
            crate::invoke::run_wasm_blocking(&limiter, || {
                assert!(
                    tokio::runtime::Handle::try_current().is_ok(),
                    "fixture premise: a blocking-pool thread carries the handle"
                );
                run_off_reactor(async {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    42
                })
            })
            .await
            .unwrap()
        });
        assert_eq!(got, Some(42));
    }

    /// A route handler's `Handle::block_on` on a marked thread already holds an entered runtime: the native's
    /// future still runs instead of panicking.
    #[test]
    fn run_off_reactor_nests_under_a_handle_block_on_on_a_blocking_pool_thread() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let got = rt.block_on(async {
            tokio::task::spawn_blocking(|| {
                super::on_blocking_pool(|| {
                    tokio::runtime::Handle::current().block_on(async { run_off_reactor(async { 1 }) })
                })
            })
            .await
            .unwrap()
        });
        assert_eq!(got, Some(1));
    }

    /// A native reached from the future of another native's `block_on` is refused, not nested.
    #[test]
    fn run_off_reactor_refuses_a_nested_call_on_a_blocking_pool_thread() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let got = rt.block_on(async {
            tokio::task::spawn_blocking(|| {
                super::on_blocking_pool(|| run_off_reactor(async { run_off_reactor(async { 1 }) }))
            })
            .await
            .unwrap()
        });
        assert_eq!(got, Some(None));
    }

    /// A runtime WORKER thread must not block: it refuses (`None`) instead of panicking or deadlocking, as the
    /// guard has always done for an async context.
    #[test]
    fn run_off_reactor_refuses_on_a_runtime_worker_thread() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let joined = rt.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::spawn(async { run_off_reactor(async { 42 }) }),
            )
            .await
            .expect("no deadlock on a worker thread")
        });
        assert_eq!(joined.expect("no panic on a worker thread"), None);
    }

    #[tokio::test]
    async fn run_off_reactor_refuses_inside_a_runtime() {
        // Building a runtime inside an entered one would panic — the guard returns None
        // instead, so a misuse degrades gracefully rather than crashing the process.
        assert_eq!(run_off_reactor(async { 42 }), None);
    }

    /// n-8: `native.rs:221`'s ERROR event (the same guard
    /// clause the sibling test above exercises) is UNDRIVEN by any of this
    /// crate's `HostProc`-based integration pins -- only the source-level
    /// `SITE_TABLE` scan in `adr0100_b6_c7b_final_sites.rs` catches a
    /// level/target/text mutation there (mutation MA5). This cheap in-crate
    /// pin drives the real guard clause with a scoped `CaptureLayer`
    /// subscriber and asserts the actual emitted event -- level, target and
    /// message -- byte for byte.
    #[tokio::test]
    async fn run_off_reactor_refuses_inside_a_runtime_records_one_error_event_on_restact_wasm() {
        use tracing_subscriber::layer::SubscriberExt as _;

        let layer = crate::telemetry::test_capture::CaptureLayer::new();
        let result = {
            let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
            run_off_reactor(async { 42 })
        };
        assert_eq!(result, None, "fixture premise: called from inside an entered runtime");
        let events: Vec<_> = layer
            .events()
            .into_iter()
            .filter(|e| e.target == crate::telemetry::facade::TARGET_WASM && e.level == "ERROR")
            .collect();
        assert_eq!(events.len(), 1, "expected exactly one ERROR event on TARGET_WASM: {events:?}");
        assert_eq!(
            events[0].fields.get("message").map(String::as_str),
            Some("restact: NativeCtx::block_on called from an async context; refusing (would panic)"),
            "{:?}",
            events[0]
        );
    }
}

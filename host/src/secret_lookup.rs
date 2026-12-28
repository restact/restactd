//! How a use of a secret gets its value: one question, asked by webhook verification, the mediated outbound call and
//! `llm` connectors. The answer comes from the server's own secrets (ADR-0087) or from the lookup an embedder
//! registered with [`crate::HostBuilder::secret_lookup`], never from both.
//!
//! Only the server process asks. An isolation worker holds neither a backend nor an embedder's lookup.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;

use crate::auth::Principal;
use crate::secrets::{SecretValue, SecretsBackend};
use crate::store::{Attrs, AttrsExt};
use crate::wasm_exec::InvokeError;

/// An embedder's own source of secret values, registered with [`crate::HostBuilder::secret_lookup`].
///
/// The implementation makes both decisions the server's own secrets make: may `request.principal` use this
/// secret, and is the secret meant for `request.usage`? Return a value only if both hold. The server checks
/// neither again. A secret that does not exist is refused as [`SecretRefusal::Denied`], so that a caller cannot
/// tell it from one they may not use.
///
/// The server asks at every use and keeps neither the value nor the decision, so a refusal takes effect at the next
/// call. A lookup that calls another service should cache there, within what its own rules allow.
///
/// The call runs on a blocking thread of the server process, never in an isolation worker, and nothing interrupts it:
/// give it a time limit. Until it returns, a call through a connector holds one of the server's few slots for outbound
/// calls. A delivery asks before its signature is checked, so anybody who knows a webhook's URL can cause a lookup.
/// A panic counts as [`SecretRefusal::Failed`], but the process's panic hook still prints its message, so
/// never put a value in one.
pub trait SecretLookup: Send + Sync {
    /// The value of `request.name` for this principal and this use, or why there is none.
    fn lookup(&self, request: &SecretRequest<'_>) -> Result<SecretValue, SecretRefusal>;
}

/// What a [`SecretLookup`] is asked.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct SecretRequest<'a> {
    /// The secret's name as the connector or the deployment wrote it, without one leading `/`. Whoever writes a
    /// connector or deploys a verb chooses it, so treat it as untrusted input.
    pub name: &'a str,
    /// Who uses the secret: the caller of a connector, the deployer of a verified webhook, or for a delivery the
    /// verb's owner. An owner is a subject alone, with no roles, groups, scopes or claims.
    pub principal: &'a Principal,
    /// What the secret is used for.
    pub usage: SecretUse<'a>,
}

impl<'a> SecretRequest<'a> {
    /// A request, for a test of your own lookup.
    pub fn new(name: &'a str, principal: &'a Principal, usage: SecretUse<'a>) -> Self {
        SecretRequest { name, principal, usage }
    }
}

/// The use a secret is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecretUse<'a> {
    /// An outbound call through a connector.
    #[non_exhaustive]
    Connector {
        /// The connector's object path.
        path: &'a str,
    },
    /// Checking the signature of a webhook delivery, or the deployment of the verb that receives them.
    /// A deployment asks before the server has decided whether the deployer may use the route, so the
    /// question is no proof that the verb exists or ever will.
    #[non_exhaustive]
    Webhook {
        /// The verb's route as discovery writes it, for example `hooks/{id}:receive`.
        route: &'a str,
        /// The verb's owner.
        owner: &'a str,
    },
}

impl<'a> SecretUse<'a> {
    /// A call through the connector at `path`.
    pub fn connector(path: &'a str) -> Self {
        SecretUse::Connector { path }
    }

    /// The webhook deliveries of the verb at `route`, which `owner` owns.
    pub fn webhook(route: &'a str, owner: &'a str) -> Self {
        SecretUse::Webhook { route, owner }
    }
}

/// Why a [`SecretLookup`] gives no value. It carries no text, so nothing an implementation knows about the secret can
/// reach an answer or a log.
///
/// Any error converts into `Failed` and its text is dropped, so `?` works on a call to another service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecretRefusal {
    /// The principal may not use this secret, or it does not exist (`secret-denied`).
    Denied,
    /// The secret is not meant for this use (`secret-not-bound`). An implementation that will not say which of the two
    /// reasons applied answers `Denied` for both.
    NotBound,
    /// The principal may use the secret here, but it holds no value yet. A call is refused (`secret-unresolvable`); a
    /// webhook can be deployed, and refuses deliveries until there is a value. An empty value counts as this.
    NoValue,
    /// The lookup could not decide, for example because a service it asks did not answer. A call is refused
    /// (`secret-unresolvable`), and a deployment answers `503` `unavailable` and stores nothing.
    Failed,
}

impl<E: std::error::Error> From<E> for SecretRefusal {
    fn from(_: E) -> Self {
        SecretRefusal::Failed
    }
}

/// Why a use got no value, for the caller to word: each use has its own codes and details.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The name is not a path under the configured mount.
    NotMount,
    /// The secret's record could not be read.
    Fault(InvokeError),
    Denied,
    NotBound(NotBound),
    /// Permission and binding were decided, and there is no value to be had.
    NoValue,
    /// An embedder's lookup decided nothing.
    Failed,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotBound {
    /// The record's list does not name this use.
    Unlisted,
    /// The record's list is malformed, and why.
    Malformed(&'static str),
    /// An embedder's lookup said so.
    ByLookup,
}

impl From<SecretRefusal> for Refused {
    fn from(r: SecretRefusal) -> Self {
        match r {
            SecretRefusal::Denied => Refused::Denied,
            SecretRefusal::NotBound => Refused::NotBound(NotBound::ByLookup),
            SecretRefusal::NoValue => Refused::NoValue,
            SecretRefusal::Failed => Refused::Failed,
        }
    }
}

/// What a passed check says beyond yes. An embedder's lookup fills none of it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Granted {
    /// The `version` the record names, the only one whose value may serve this use. `None` is a record that holds no
    /// value.
    pub(crate) version: Option<String>,
    /// The record lists more than one route in `verifiers`.
    pub(crate) several_routes: bool,
}

/// A read of a secret's record for its use, as the engine decides it (`read` without `inherited`).
pub(crate) type RecordRead<'a> = dyn Fn(&str, &Principal) -> Result<Option<Attrs>, InvokeError> + 'a;

/// Where this server's secrets come from.
pub(crate) enum SecretSource<'a> {
    BuiltIn(BuiltIn<'a>),
    Embedder(&'a dyn SecretLookup),
}

/// The server's own secrets: the record's policy, then the list it stores, then the backend's value.
pub(crate) struct BuiltIn<'a> {
    pub(crate) mount: Option<&'a str>,
    pub(crate) backend: Option<&'a Arc<dyn SecretsBackend>>,
    pub(crate) read: &'a RecordRead<'a>,
}

/// The parts a [`SecretSource`] is made of, held where a request outlives the state it came from.
#[derive(Clone, Default)]
pub(crate) struct SecretParts {
    pub(crate) embedder: Option<Arc<dyn SecretLookup>>,
    pub(crate) mount: Option<String>,
    pub(crate) backend: Option<Arc<dyn SecretsBackend>>,
}

impl SecretParts {
    pub(crate) fn source<'a>(&'a self, read: &'a RecordRead<'a>) -> SecretSource<'a> {
        SecretSource::of(self.embedder.as_ref(), self.mount.as_deref(), self.backend.as_ref(), read)
    }
}

impl<'a> SecretSource<'a> {
    pub(crate) fn of(
        embedder: Option<&'a Arc<dyn SecretLookup>>,
        mount: Option<&'a str>,
        backend: Option<&'a Arc<dyn SecretsBackend>>,
        read: &'a RecordRead<'a>,
    ) -> Self {
        match embedder {
            Some(l) => SecretSource::Embedder(l.as_ref()),
            None => SecretSource::BuiltIn(BuiltIn { mount, backend, read }),
        }
    }

    /// The decisions alone, so a use of several secrets can refuse before any value exists. An embedder's lookup has
    /// one answer, which [`value`](Self::value) asks for.
    pub(crate) fn check(&self, request: &SecretRequest<'_>) -> Result<Granted, Refused> {
        match self {
            SecretSource::BuiltIn(b) => b.check(request),
            SecretSource::Embedder(_) => Ok(Granted::default()),
        }
    }

    /// The value, for a use that [`check`](Self::check) `granted`. An embedder's lookup decides here.
    pub(crate) fn value(&self, request: &SecretRequest<'_>, granted: &Granted) -> Result<SecretValue, Refused> {
        match self {
            SecretSource::BuiltIn(b) => b.value(request.name, granted.version.as_deref()),
            SecretSource::Embedder(l) => ask(*l, request),
        }
    }
}

/// Ask an embedder's lookup. Its error text and its panic never get past here; the log says only that there was one.
pub(crate) fn ask(lookup: &dyn SecretLookup, request: &SecretRequest<'_>) -> Result<SecretValue, Refused> {
    let name = request.name.strip_prefix('/').unwrap_or(request.name);
    let request = SecretRequest { name, ..*request };
    match catch_unwind(AssertUnwindSafe(|| lookup.lookup(&request))) {
        Ok(Ok(v)) if !v.expose_bytes().is_empty() => Ok(v),
        Ok(Ok(_)) => Err(Refused::NoValue),
        Ok(Err(r)) => {
            if r == SecretRefusal::Failed {
                log_undecided("failed", &request);
            }
            Err(r.into())
        }
        Err(_) => {
            log_undecided("panicked", &request);
            Err(Refused::Failed)
        }
    }
}

/// An operator tells a lookup that is broken from a secret without a value by this line. The name and the use are a
/// caller's text, hence the guest target.
fn log_undecided(what: &'static str, request: &SecretRequest<'_>) {
    let (kind, used_by) = match request.usage {
        SecretUse::Connector { path } => ("connector", path),
        SecretUse::Webhook { route, .. } => ("webhook", route),
    };
    tracing::warn!(
        target: crate::telemetry::facade::TARGET_GUEST_AUDIT_SECRETS,
        "secret-lookup: the lookup {what}; secret={} {kind}={}",
        crate::egress::escape_field(request.name),
        crate::egress::escape_field(used_by)
    );
}

impl BuiltIn<'_> {
    fn check(&self, request: &SecretRequest<'_>) -> Result<Granted, Refused> {
        let name = request.name;
        let canonical = name.split('/').all(|seg| !seg.is_empty());
        if !canonical || !self.mount.is_some_and(|m| crate::secrets::mount_matches(m, name)) {
            return Err(Refused::NotMount);
        }
        // Absent and unreadable are one refusal, so a reader learns nothing of a record they may not use.
        let record = (self.read)(name, request.principal).map_err(Refused::Fault)?.ok_or(Refused::Denied)?;
        let malformed = |why| Refused::NotBound(NotBound::Malformed(why));
        let (bound, several_routes) = match request.usage {
            // Byte for byte, with no normalization on either side.
            SecretUse::Connector { path } => {
                (listed_connectors(&record).map_err(malformed)?.contains(&path.into()), false)
            }
            SecretUse::Webhook { route, owner } => {
                let listed = listed_verifiers(&record).map_err(malformed)?;
                let distinct: std::collections::BTreeSet<&str> = listed.iter().map(|(r, _)| r.as_str()).collect();
                let bound = listed.iter().any(|(r, o)| crate::registry::canonical_route(r) == route && o == owner);
                (bound, distinct.len() > 1)
            }
        };
        if !bound {
            return Err(Refused::NotBound(NotBound::Unlisted));
        }
        Ok(Granted { version: record.str_of("version").map(str::to_string), several_routes })
    }

    /// The backend's key is the secret's own path (ADR-0087 R7), and only the value of the version the record names
    /// counts. A backend that fails gives no value, as an absent key does: the check before it decided permission and
    /// binding. Its error text can quote what it holds, so it is dropped.
    fn value(&self, name: &str, version: Option<&str>) -> Result<SecretValue, Refused> {
        let (Some(backend), Some(version)) = (self.backend, version) else { return Err(Refused::NoValue) };
        let found = backend.resolve(name, version).ok().flatten();
        found.map(SecretValue::new).ok_or(Refused::NoValue)
    }
}

/// The connectors a record lists. A malformed member lists nothing, and `Err` says why.
fn listed_connectors(record: &Attrs) -> Result<Vec<String>, &'static str> {
    let raw = match record.get("connectors") {
        None => return Ok(Vec::new()),
        Some(serde_json::Value::String(raw)) => raw,
        Some(_) => return Err("`connectors` is not a string"),
    };
    const NOT_ARRAY: &str = "`connectors` is not a JSON array of strings";
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(serde_json::Value::Array(a)) => a.iter().map(|c| c.as_str().map(str::to_string).ok_or(NOT_ARRAY)).collect(),
        Ok(_) => Err(NOT_ARRAY),
        Err(_) => Err("`connectors` is not JSON"),
    }
}

/// The entries a record's `verifiers` member lists, as `(route, owner)`, parsed as `connectors` is.
fn listed_verifiers(record: &Attrs) -> Result<Vec<(String, String)>, &'static str> {
    let raw = match record.get("verifiers") {
        None => return Ok(Vec::new()),
        Some(serde_json::Value::String(raw)) => raw,
        Some(_) => return Err("`verifiers` is not a string"),
    };
    const NOT_ARRAY: &str = "`verifiers` is not a JSON array of {route, owner} objects";
    let serde_json::Value::Array(items) =
        serde_json::from_str::<serde_json::Value>(raw).map_err(|_| "`verifiers` is not JSON")?
    else {
        return Err(NOT_ARRAY);
    };
    let entry = |item: &serde_json::Value| {
        let o = item.as_object()?;
        Some((o.get("route")?.as_str()?.to_string(), o.get("owner")?.as_str()?.to_string()))
    };
    items.iter().map(|i| entry(i).ok_or(NOT_ARRAY)).collect()
}

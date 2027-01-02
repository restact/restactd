//! The secrets behind `/secrets` (ADR-0087): a metadata record in the object store at `@secrets/<name>`, whose `version`
//! names the one value in the secrets backend that is in service. No verb, hook, listing or event reaches a record.
//!
//! A record is judged as an object at `<name>` that carries the record's own `$policy` would be, by the same engine.
//! One rule differs: only the secret's own `$owner` may change that `$policy`, whatever governs the path.

use super::super::creation::SECRET_AUTHORITY;
use super::*;
use crate::executors::{ObjectAccess, PolicyReadback};
use crate::page_token::{QueryIdentity, TokenPlane};
use crate::secrets::{birth_policy_json, SecretsBackend};
use crate::store::{Attrs, Want};
use serde_json::Value;

type Outcome<T> = std::result::Result<T, InvokeError>;

const SITE: &str = "secret write";
const VERSION: &str = "version";
/// Versions this secret had whose values are not confirmed removed. Internal: in no answer and no tag.
const EARLIER: &str = "$earlier";

/// Where the record of the secret `name` is stored: no object path has an `@` segment.
pub(crate) fn record_key(name: &str) -> String {
    format!("{RECORD_PREFIX}{name}")
}
pub(crate) const RECORD_PREFIX: &str = "@secrets/";

/// May `name` name a secret: a concrete object path in printable ASCII that needs no escaping in a URL path.
pub(crate) fn valid_name(name: &str) -> bool {
    crate::egress::valid_object_path(name)
        && !name.contains(['{', '}'])
        && !name.split('/').any(|segment| segment.starts_with('@'))
}

/// A random version never repeats one that an earlier secret of the name had, after a delete or a reset too.
fn new_version() -> Outcome<String> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|_| InvokeError::Internal("no randomness for a secret's version".into()))?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

/// What a `PUT` changes; `None` leaves the member as it is. No `Debug`: it holds the value.
#[derive(Default)]
pub(crate) struct SecretWrite {
    pub(crate) value: Option<Zeroizing<Vec<u8>>>,
    /// The JSON arrays to store, already checked.
    pub(crate) connectors: Option<Value>,
    pub(crate) verifiers: Option<Value>,
    /// The canonical text of a `$policy` the edge accepted.
    pub(crate) policy: Option<String>,
    pub(crate) owner: Option<String>,
}

impl SecretWrite {
    fn lists(&self) -> Attrs {
        let lists = [("connectors", &self.connectors), ("verifiers", &self.verifiers)];
        lists.into_iter().filter_map(|(name, list)| Some((name.to_string(), list.clone()?))).collect()
    }

    /// Whether the secret's `write` list decides this write. An empty one is still a write.
    fn needs_write(&self) -> bool {
        self.value.is_some()
            || self.connectors.is_some()
            || self.verifiers.is_some()
            || (self.policy.is_none() && self.owner.is_none())
    }
}

/// What a reader sees of a secret, and its strong entity tag.
#[derive(Debug)]
pub(crate) struct SecretView {
    pub(crate) members: Attrs,
    pub(crate) etag: String,
}

/// The outcome of a `PUT`.
#[derive(Debug)]
pub(crate) struct SecretWritten {
    pub(crate) created: bool,
    /// The version this write gave the secret, when it set a value.
    pub(crate) version: Option<String>,
    /// `None` for a caller who may not read what they wrote.
    pub(crate) view: Option<SecretView>,
}

/// One page of `GET /secrets`: each name with its members, and the token of the next page.
pub(crate) type SecretPage = (Vec<(String, Attrs)>, Option<String>);

/// The backend's own text can quote what it holds, so only the kind of a failure is logged.
fn log_backend_failure(op: &'static str, e: &std::io::Error) {
    tracing::error!(target: crate::telemetry::facade::TARGET_SECRETS, "secrets backend: {op} failed ({:?})", e.kind());
}

/// How many earlier versions one `PUT` tries to remove. All of it is done under the secret's lock.
const EARLIER_PER_PUT: usize = 4;

fn past_deadline() -> bool {
    crate::wasm_exec::request_deadline().is_some_and(|d| std::time::Instant::now() >= d)
}

fn remove_value(backend: &dyn SecretsBackend, name: &str, version: &str) -> bool {
    backend.delete(name, version).map_err(|e| log_backend_failure("removing a value", &e)).is_ok()
}

fn earlier_versions(record: &Attrs) -> Vec<String> {
    let listed = record.get(EARLIER).and_then(Value::as_array);
    listed.into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
}

fn set_earlier(record: &mut Attrs, versions: &[String]) {
    if versions.is_empty() {
        record.remove(EARLIER);
    } else {
        record.insert(EARLIER.into(), Value::from(versions.to_vec()));
    }
}

/// The members of `GET`, built by name so that nothing else a record holds can appear.
fn shown_members(record: &Attrs) -> Attrs {
    let mut members = Attrs::new();
    if let Some(version) = record.get(VERSION) {
        members.insert(VERSION.into(), version.clone());
    }
    for list in ["connectors", "verifiers"] {
        members.insert(list.into(), record.get(list).cloned().unwrap_or_else(|| Value::Array(Vec::new())));
    }
    members
}

fn judged_record(mut record: Attrs) -> Attrs {
    if !record.is_empty() {
        record.entry("$policy".into()).or_insert_with(|| birth_policy_json().into());
    }
    record
}

/// A write of the record that was not made, since an earlier one landed after its error in the meantime.
fn overtaken() -> InvokeError {
    InvokeError::Unavailable(
        "another write of the secret took effect meanwhile, and this one did not; send it again".into(),
    )
}

fn unresolved() -> InvokeError {
    InvokeError::Unavailable(crate::wasm_exec::POLICY_UNRESOLVED_DETAIL.to_string())
}

impl ExecCtx {
    /// The stored record, empty where there is none.
    fn stored_record(&self, name: &str) -> Outcome<Attrs> {
        self.store.get_attrs(&record_key(name)).map_err(|e| store_fault(name, "read", &e))
    }

    /// The record to judge. One without a `$policy` is judged as owner-only.
    fn secret_record(&self, name: &str) -> Outcome<Attrs> {
        self.stored_record(name).map(judged_record)
    }

    fn secrets_backend(&self) -> Outcome<Arc<dyn SecretsBackend>> {
        self.secrets_backend.clone().ok_or(InvokeError::NotFound)
    }

    fn secret_view(&self, name: &str, record: &Attrs) -> SecretView {
        let members = shown_members(record);
        let mut basis = members.clone();
        for governing in ["$owner", "$policy"] {
            if let Some(v) = record.get(governing) {
                basis.insert(governing.into(), v.clone());
            }
        }
        // Keyed by the record's own path, so it never equals the tag of an object of the same name.
        let etag =
            self.page_token_key.object_tag(&record_key(name), &crate::canonical_json::canonical_json_map(&basis));
        SecretView { members, etag }
    }

    /// The secret as `principal` may read it. `None` is absent and unreadable alike.
    pub(crate) fn secret_get(&self, name: &str, principal: &Principal) -> Outcome<Option<SecretView>> {
        Ok(self.readable_secret(name, principal)?.map(|record| self.secret_view(name, &record)))
    }

    fn readable_secret(&self, name: &str, principal: &Principal) -> Outcome<Option<Attrs>> {
        self.registry.judged(|| -> Outcome<_> {
            let record = self.secret_record(name)?;
            if record.is_empty() {
                return Ok(None);
            }
            let (readable, policy) = self.object_read_gate(name, &record, principal)?;
            policy.require_resolved()?;
            drop(policy);
            Ok(readable.then_some(record))
        })?
    }

    /// The record for a use of the secret (a connector's call, a webhook's key). A reader whom only `inherited` admits
    /// gets nothing (ADR-0094).
    pub(crate) fn secret_for_use(&self, name: &str, principal: &Principal) -> Outcome<Option<Attrs>> {
        self.registry.judged(|| -> Outcome<_> {
            if !valid_name(name) {
                return Ok(None);
            }
            let record = self.secret_record(name)?;
            if record.is_empty() {
                return Ok(None);
            }
            let policy = self.policy_for_checked(name, &record, principal).map_err(|_| unresolved())?;
            policy.require_resolved()?;
            let admitted = policy.allows_use(principal);
            drop(policy);
            Ok(admitted.then_some(record))
        })?
    }

    /// `?meta=policy`: for the secret's own owner alone, as every change of the policy is.
    pub(crate) fn secret_policy(
        &self,
        name: &str,
        principal: &Principal,
        raw: bool,
    ) -> Outcome<Option<PolicyReadback>> {
        self.registry.judged(|| -> Outcome<_> {
            let record = self.secret_record(name)?;
            if record.is_empty() || !owns(principal, &record) {
                return Ok(None);
            }
            let effective = self.effective_object_policy_checked(name, &record).map_err(|_| unresolved())?;
            effective.require_resolved()?;
            let stored = record.str_of("$policy").and_then(|text| serde_json::from_str(text).ok());
            let shown = if raw {
                stored.unwrap_or_default()
            } else {
                crate::store::ObjectPolicyRecord::from_policy(&effective.policy)
            };
            Ok(Some(PolicyReadback {
                owner: record.str_of("$owner").unwrap_or("anonymous").to_string(),
                record: shown,
                source: self.policy_inheritance.then(|| "self".to_string()),
                read_from: None,
                list_from: None,
            }))
        })?
    }

    /// `?meta=access`: a refusal is the `GET`'s.
    pub(crate) fn secret_access(&self, name: &str, principal: &Principal) -> Outcome<Option<ObjectAccess>> {
        // One judgement around both reads: a reset between them must not turn into an answer from cleared rows.
        self.registry.judged(|| -> Outcome<_> {
            let Some(record) = self.readable_secret(name, principal)? else { return Ok(None) };
            let policy = self.effective_object_policy_checked(name, &record).map_err(|_| unresolved())?;
            policy.require_resolved()?;
            Ok(Some(ObjectAccess {
                read: true,
                write: policy.allows_data_write(principal),
                delete: policy.allows_delete(principal),
                manage: owns(principal, &record),
            }))
        })?
    }

    /// May `principal` make this write of the stored secret? A caller who may not read it is answered as at a free name
    /// (`met`), so the refusal does not say that the secret exists.
    fn may_write_secret(
        &self,
        name: &str,
        record: &Attrs,
        principal: &Principal,
        write: &SecretWrite,
        met: &MetHidden,
    ) -> Outcome<bool> {
        let effective = self.effective_object_policy_checked(name, record).map_err(|_| unresolved())?;
        effective.require_resolved()?;
        let readable = effective.allows_read(principal);
        let refused = |detail: String| if readable { InvokeError::Forbidden(detail) } else { met.refuse() };
        let owner = owns(principal, record);
        if write.policy.is_some() && !owner {
            return Err(refused(format!("writing '$policy' on the secret '{name}' requires its owner")));
        }
        if let Some(restated) = &write.owner {
            if !owner || record.str_of("$owner") != Some(restated) {
                return Err(refused(format!("may not change the owner of the secret '{name}' (ownership is fixed)")));
            }
        }
        if write.needs_write() && !cached_object_write_allowed(&mut None, &effective, principal) {
            return Err(refused(format!("may not write the secret '{name}'")));
        }
        Ok(readable)
    }

    /// Create, rotate or change a secret. The refusals come in the order authority, precondition, size and quota,
    /// ancestor claim; only then does the backend take the value, and last the record names its version.
    ///
    /// One lock covers all of it, so writes of one secret never interleave.
    pub(crate) fn secret_put(
        &self,
        name: &str,
        principal: &Principal,
        write: &SecretWrite,
        pre: &crate::Preconditions,
        origin: CreateOrigin,
    ) -> Outcome<SecretWritten> {
        let backend = self.secrets_backend()?;
        let key = record_key(name);
        let what = format!("/secrets/{name}");
        let version = write.value.as_ref().map(|_| new_version()).transpose()?;

        // A creating write counts as one that carries a `$policy`, whether or not the body does.
        let birth = write.policy.clone().unwrap_or_else(birth_policy_json);
        let mut governing = Attrs::from([("$policy".to_string(), Value::from(birth))]);
        if let Some(owner) = &write.owner {
            governing.insert("$owner".into(), Value::from(owner.clone()));
        }
        let mut changed = write.lists();
        if let Some(version) = &version {
            changed.insert(VERSION.into(), Value::from(version.clone()));
        }
        let free_check = |_: &Attrs| judge_preconditions(pre, false, &what, || Ok(None));
        let at_free_name = || Creation {
            incoming: Some(&governing),
            pre: Some(&free_check),
            authority: SECRET_AUTHORITY,
            ..Creation::new(name, principal, origin, SITE)
        };
        let answer = || self.hidden_answer(at_free_name(), &changed);

        let mut written = None;
        // No hold on the missing parents or the governing anchor: no write of an object reads a secret, so any order of
        // the two is a valid one, and the hold would keep somebody else's folder locked during the backend's calls.
        self.with_hidden_answer(&key, &answer, &mut |_hold, met| {
            let read = self.stored_record(name)?;
            let stored = judged_record(read.clone());
            let created = stored.is_empty();
            if created {
                self.admit(SECRET_AUTHORITY, &mut at_free_name())?;
            } else {
                let readable = self.may_write_secret(name, &stored, principal, write, met)?;
                judge_preconditions(pre, true, &what, || Ok(readable.then(|| self.secret_view(name, &stored).etag)))?;
            }

            let in_service = stored.str_of(VERSION).map(String::from);
            let mut earlier = earlier_versions(&stored);
            let mut record = stored.clone();
            record.extend(changed.clone());
            if created {
                record.extend(governing.clone());
                record.insert("$owner".into(), Value::from(principal.label()));
            } else if let Some(policy) = &write.policy {
                record.insert("$policy".into(), Value::from(policy.clone()));
            }
            if version.is_some() {
                // Every version it may have to remember, so that the size rule judges the largest record.
                let all: Vec<String> = earlier.iter().chain(&in_service).cloned().collect();
                set_earlier(&mut record, &all);
            }
            let mut admission = Creation {
                creates: created,
                sized: Some(SizedRow { base: &record, extra: None, stamps_owner: false }),
                ..Creation::new(name, principal, origin, SITE)
            };
            self.admit(ADMISSION, &mut admission)?;
            if past_deadline() {
                return Err(InvokeError::Timeout);
            }

            // Ends at the first removal that is not made: a backend that fails one is not asked again under the lock.
            let mut removing = version.is_some();
            if let (Some(version), Some(value)) = (&version, &write.value) {
                if let Err(e) = backend.put(name, version, value) {
                    log_backend_failure("storing a value", &e);
                    // It may have landed. The record does not name it, and the lock is held.
                    remove_value(&*backend, name, version);
                    return Err(InvokeError::Unavailable(
                        "the secrets backend did not store the value; the secret is unchanged".into(),
                    ));
                }
                let mut tried = 0;
                earlier.retain(|old| {
                    removing =
                        removing && tried < EARLIER_PER_PUT && !past_deadline() && remove_value(&*backend, name, old);
                    tried += 1;
                    !removing
                });
                earlier.extend(in_service.clone());
                set_earlier(&mut record, &earlier);
            }
            let actor = crate::delegation::request_actor();
            crate::provenance::stamp(&mut record, principal.subject.as_deref(), actor.as_deref(), created);
            let failed = match self.store.put_attrs_if(&key, &record, &read) {
                Ok(true) => None,
                Ok(false) => Some((true, overtaken())),
                Err(e) => Some((crate::store::definitely_refused(&e), store_fault(name, "write", &e))),
            };
            if let Some((refused, answer)) = failed {
                if let Some(version) = &version {
                    if refused {
                        remove_value(&*backend, name, version);
                    } else {
                        // The write may still land, and then the record names this value. If not, nothing can use it.
                        tracing::error!(
                            target: crate::telemetry::facade::TARGET_SECRETS,
                            "secrets backend: a value was left, since the failed write of its record may still land"
                        );
                    }
                }
                return Err(answer);
            }
            if let Some(old) = in_service.filter(|_| removing && !past_deadline()) {
                // The record remembers this version, so a failure here is retried by a later write or the `DELETE`.
                remove_value(&*backend, name, &old);
            }
            let readable = self.effective_object_policy(name, &record).allows_read(principal);
            let view = readable.then(|| self.secret_view(name, &record));
            written = Some(SecretWritten { created, version: version.clone(), view });
            Ok(())
        })?;
        written.ok_or_else(|| InvokeError::Internal("a secret write ended without an outcome".into()))
    }

    /// Remove every value the secret still has in the backend, then its record. A backend failure leaves the record, so a
    /// retry completes.
    pub(crate) fn secret_delete(&self, name: &str, principal: &Principal, pre: &crate::Preconditions) -> Outcome<()> {
        let backend = self.secrets_backend()?;
        let key = record_key(name);
        self.coordinator.with_locks_shared(&[&key], &[], &mut || {
            let read = self.stored_record(name)?;
            let record = judged_record(read.clone());
            if record.is_empty() {
                return Err(InvokeError::NotFound);
            }
            let effective = self.effective_object_policy_checked(name, &record).map_err(|_| unresolved())?;
            effective.require_resolved()?;
            let readable = effective.allows_read(principal);
            if !effective.allows_delete(principal) {
                return Err(if readable {
                    InvokeError::Forbidden(format!("may not delete the secret '{name}'"))
                } else {
                    InvokeError::NotFound
                });
            }
            judge_preconditions(pre, true, &format!("/secrets/{name}"), || {
                Ok(readable.then(|| self.secret_view(name, &record).etag))
            })?;
            if past_deadline() {
                return Err(InvokeError::Timeout);
            }
            // The one in service goes last: after a failure the secret still works.
            let versions = earlier_versions(&record).into_iter().chain(record.str_of(VERSION).map(String::from));
            let values: Vec<(String, String)> = versions.map(|v| (name.to_string(), v)).collect();
            backend.purge(&values).map_err(|e| {
                log_backend_failure("removing a value", &e);
                InvokeError::Unavailable(
                    "the secrets backend did not remove the value; the secret is still there, so send the DELETE again"
                        .into(),
                )
            })?;
            match self.store.delete_attrs_if(&key, &read) {
                Ok(true) => Ok(()),
                Ok(false) => Err(overtaken()),
                Err(e) => Err(store_fault(name, "write", &e)),
            }
        })
    }

    /// The secrets `principal` may read, in code point order of name. It resumes past the last record examined when a
    /// page ends at a bound, as the object listing does.
    pub(crate) fn secret_page(
        &self,
        prefix: &str,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
    ) -> Result<SecretPage, PageTokenError> {
        if let Some(why) = crate::object_list::prefix_refusal(prefix) {
            return Err(PageTokenError::PrefixRefused(why));
        }
        self.registry.judged(|| self.secret_page_judged(prefix, limit.max(1), token, principal, deadline))?
    }

    fn secret_page_judged(
        &self,
        prefix: &str,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
        deadline: Option<std::time::Instant>,
    ) -> Result<SecretPage, PageTokenError> {
        const PLANE: &str = "secrets";
        let limits = ReadLimits::default();
        let _memo = AncestorMemoScope::open();
        let reads_at_start = ancestor_memo_misses();
        let identity = QueryIdentity {
            prefix,
            order_by: None,
            descending: false,
            predicate: None,
            subject: principal.subject.as_deref(),
            placed: None,
        };
        let mut cursor = match token {
            Some(t) => self.resume_point(TokenPlane::Secrets, PLANE, &identity, t, deadline)?,
            None => None,
        };
        let batch = limit.saturating_add(1).saturating_mul(2).max(64);
        let mut ask = batch;
        ancestor_memo_clear();
        ancestor_memo_bound(limits.memo);
        let mut page: Vec<(String, Attrs)> = Vec::new();
        let mut held = HeldBytes::default();
        let mut scanned = 0usize;
        let mut last_seen: Option<crate::store::PageKey> = None;
        let mut last_shown = None;
        let (mut more, mut capped) = (false, false);
        'fetch: loop {
            wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
            let query = crate::store::Query {
                prefix: record_key(prefix),
                order_by: None,
                descending: false,
                predicate: None,
                limit: batch,
                cursor: cursor.take(),
                deadline,
            };
            let (keys, next) = self.listing_call(PLANE, deadline, || self.store.page_keys(&query))?;
            let mut rest = keys.as_slice();
            while !rest.is_empty() {
                // Whole records: a member that a load left out would be shown as an empty list.
                let (examined, after, rows, _held) =
                    self.load_keys(PLANE, rest, &mut ask, batch, Want::All, None, limits.path_batch, deadline)?;
                rest = after;
                let mut rows = rows.into_iter().peekable();
                for key in examined {
                    wall_check(deadline).map_err(|_| PageTokenError::DeadlinePassed)?;
                    if scanned > 0 && scanned.is_multiple_of(batch) {
                        ancestor_memo_new_window();
                    }
                    let walked = ancestor_memo_misses().saturating_sub(reads_at_start);
                    if scanned >= MAX_QUERY_SCAN || (scanned > 0 && walked >= MAX_QUERY_ANCESTOR_READS) {
                        capped = true;
                        break 'fetch;
                    }
                    scanned += 1;
                    last_seen = Some(key.clone());
                    let Some(mut row) = rows.next_if(|r| r.path == key.path) else { continue };
                    let Some(name) = row.path.strip_prefix(RECORD_PREFIX) else { continue };
                    let record = judged_record(row.attrs.take_or_borrow().into_owned());
                    if record.is_empty() {
                        continue;
                    }
                    // A record whose policy cannot be resolved is left out, as from the object listing.
                    if !self.effective_object_policy(name, &record).allows_read(principal) {
                        continue;
                    }
                    let members = shown_members(&record);
                    let weight = crate::store::row_parsed_size(&members).saturating_add(name.len());
                    let full = held.bytes().saturating_add(weight) > limits.page;
                    if page.len() == limit || (!page.is_empty() && full) {
                        more = true;
                        break 'fetch;
                    }
                    held.add(weight);
                    page.push((name.to_string(), members));
                    last_shown = Some(crate::store::Cursor::new(row.path.clone(), row.path.clone()));
                }
            }
            if next.is_none() {
                break 'fetch;
            }
            cursor = next;
        }
        let next = if more {
            last_shown.map(|last| self.page_token_key.seal(TokenPlane::Secrets, &identity, &last)).transpose()?
        } else if capped {
            last_seen.map(|key| self.page_token_key.seal_capped(TokenPlane::Secrets, &identity, &key)).transpose()?
        } else {
            None
        };
        Ok((page, next))
    }

    /// Every value a stored secret may still have in the backend, for a reset to remove once the records are gone.
    pub(crate) fn secret_values(&self) -> std::io::Result<Vec<(String, String)>> {
        let mut values = Vec::new();
        for path in self.store.list_objects()? {
            let Some(name) = path.strip_prefix(RECORD_PREFIX) else { continue };
            let record = self.store.get_attrs(&path)?;
            let versions = earlier_versions(&record).into_iter().chain(record.str_of(VERSION).map(String::from));
            values.extend(versions.map(|v| (name.to_string(), v)));
        }
        Ok(values)
    }
}

/// The server's own view of its secrets, for the HTTP edge and the uses of a secret. Only the server process has a
/// backend, so nothing here runs in an isolation worker.
impl WasmtimeExecutor {
    pub(crate) fn secrets(&self) -> &ExecCtx {
        &self.ctx
    }
}

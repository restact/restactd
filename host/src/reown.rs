//! The ownership-recovery engine both doors share (ADR-0111 D3, ADR-0131 D2): `POST
//! /admin/reown` ([`crate::admin_reown`]) and `restactd reown` ([`crate::cli`]).
//!
//! Everything that decides or changes an owner lives here and nowhere else: the value rules, the
//! selection, the per-verb record change, the one object owner write ([`move_object_owner`]) and
//! the text of the audit line. The doors keep only what is theirs: HTTP has its gates, its
//! blocking task and its tracing call; the command has its arguments, its lock and its printing.
//!
//! Verbs move first, then objects, each in sorted order, each item atomically; the run as a whole
//! is not atomic. A store error part-way stops the run with the counts already done in
//! [`Progress`], and a retry finishes the move (the `from` filter skips what already moved).

use serde_json::{json, Value};

use crate::coordinator::Coordinator;
use crate::executors::ReownVerbOutcome;
use crate::replay_floor::MarkSource;
use crate::store::{DeploymentRecord, Store};
use crate::wasm_exec::{DeployError, Retry};

/// ADR-0111 D3's rule for `from` and `to`: no leading or trailing whitespace, not empty, no ASCII
/// control character. `key` names the member in the reason text.
pub(crate) fn check_subject(key: &str, s: &str) -> Result<(), String> {
    if s.trim() != s {
        Err(format!("'{key}' must not have leading or trailing whitespace"))
    } else if s.trim().is_empty() || s.chars().any(|c| c.is_ascii_control()) {
        Err(format!("'{key}' must be non-empty and free of control characters"))
    } else {
        Ok(())
    }
}

/// The rules that relate `from` and `to` (ADR-0111 D3), once each is a valid subject.
pub(crate) fn check_pair(from: &str, to: &str) -> Result<(), String> {
    if from == to {
        return Err("'from' and 'to' must differ".into());
    }
    if to == "anonymous" {
        return Err("'to' must not be 'anonymous'".into());
    }
    if to.starts_with("client:") {
        return Err("'to' must not begin 'client:' (reserved for client actors)".into());
    }
    Ok(())
}

/// Is `p` a data-plane object path (ADR-0111 D3)? Not: a leading `/`, an `act` prefix, a `:` (a
/// verb segment), an `@` reserved topic, a `.` or `..` or an empty segment, or anything at or under the
/// reserved delegation paths.
pub(crate) fn is_object_path(p: &str) -> bool {
    if p.is_empty() || p.len() > crate::wasm_exec::MAX_OBJECT_PATH_BYTES || p.contains(':') {
        return false;
    }
    if crate::grants::is_reserved_object_path(p) {
        return false;
    }
    let mut segs = p.split('/').peekable();
    if segs.peek() == Some(&"act") {
        return false;
    }
    segs.all(|s| !s.is_empty() && s != ".." && s != "." && !s.starts_with('@'))
}

/// The reason text for a path that is not a data-plane object path.
pub(crate) const PATH_REFUSED: &str = "'path' is not a data-plane object path";

/// A validated request (ADR-0111 D3).
pub(crate) struct ReownRequest {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) path: String,
    pub(crate) subtree: bool,
    pub(crate) dry_run: bool,
}

impl ReownRequest {
    /// Apply ADR-0111 D3's value rules, in the order the HTTP body reports them.
    pub(crate) fn new(from: &str, to: &str, path: &str, subtree: bool, dry_run: bool) -> Result<Self, String> {
        check_subject("from", from)?;
        check_subject("to", to)?;
        check_pair(from, to)?;
        if !is_object_path(path) {
            return Err(PATH_REFUSED.into());
        }
        Ok(ReownRequest { from: from.into(), to: to.into(), path: path.into(), subtree, dry_run })
    }
}

/// Is the object part of `route` (or an object path itself) `path`, or under it when `subtree`?
pub(crate) fn selected(object: &str, path: &str, subtree: bool) -> bool {
    let object = object.trim_matches('/');
    object == path || (subtree && object.starts_with(path) && object.as_bytes().get(path.len()) == Some(&b'/'))
}

/// Is the definition at `route` anchored at `path` (its concrete ancestor, the leading run of
/// literal segments, is `path`), or under it when `subtree`? A definition with no anchor
/// (unbound, or a leading wildcard) is never selected.
pub(crate) fn definition_selected(route: &str, path: &str, subtree: bool) -> bool {
    selected(crate::wasm_exec::split_route(route).0, path, subtree)
        || crate::registry::concrete_ancestor(route).is_some_and(|a| selected(&a, path, subtree))
}

/// The outcome of the store half of one verb's move.
pub(crate) enum RecordMove {
    /// No stored deployment at the route, or its owner is no longer `from`.
    NotSelected,
    /// Refused before any write: a read error or a missing code blob.
    Refused(DeployError),
    /// The write was attempted and failed, so what the store holds is uncertain.
    Uncertain(DeployError),
    /// The record is written. `record` and `blob` are for a caller that re-indexes.
    Moved { record: Box<DeploymentRecord>, blob: Vec<u8>, outcome: ReownVerbOutcome },
}

/// ADR-0111 D3, the store half of reowning ONE verb: a point read of the record, the owner check,
/// the code blob read (before the write, so a failure leaves the store as it was), the field
/// changes and the one `put_deployment`. The caller holds the per-verb critical section. The
/// record is read from the STORE, never a node-local registry, so a stale registry cannot
/// re-persist a pre-reown owner. Policy actions, `deployed_by` and history are untouched.
pub(crate) fn reown_verb_record(store: &dyn Store, route: &str, from: &str, to: &str) -> RecordMove {
    // A read error is reported, never skipped as "absent".
    let mut rec = match store.deployment(route) {
        Ok(Some(r)) => r,
        Ok(None) => return RecordMove::NotSelected,
        Err(e) => {
            return RecordMove::Refused(DeployError::Io(
                format!("could not read the deployment record: {e}"),
                Retry::of(&e),
            ))
        }
    };
    if rec.owner != from {
        return RecordMove::NotSelected;
    }
    // Fetch the code blob BEFORE the write: once the record says `to`, a failure here would
    // leave the store and a registry disagreeing.
    let blob = match crate::store::read_blob(store, &rec.sha256, crate::store::BlobClass::Component) {
        Ok(Some(b)) => b,
        Ok(None) => return RecordMove::Refused(DeployError::Io("code blob missing".into(), Retry::Withheld)),
        Err(e) => {
            return RecordMove::Refused(DeployError::Io(format!("could not read the code blob: {e}"), Retry::of(&e)))
        }
    };
    let outcome = ReownVerbOutcome::for_record(&rec);
    rec.owner = to.to_string();
    rec.runs_as_owner = false;
    rec.invoker_grant = false;
    rec.invoker_via.clear();
    rec.paused = outcome.paused;
    // ADR-0111 D8 item 5: the stamp binds authority the verb no longer lends (`runs_as` is off
    // and the hook is paused); keeping it would leave a `boundVia` naming `from`'s actor on
    // `to`'s verb.
    rec.delegation.stamp = None;
    crate::http_verb::stamp_record(&mut rec);
    // Once the write has been attempted, ANY failure leaves the outcome uncertain (a store may
    // commit and then error, e.g. a lost COMMIT ack).
    if let Err(e) = store.put_deployment(&rec) {
        return RecordMove::Uncertain(DeployError::store(&e));
    }
    RecordMove::Moved { record: Box::new(rec), blob, outcome }
}

/// The ONLY object owner write in the host. Takes the object's lock, reloads, re-checks
/// `$owner == from`, sets `$owner := to`, stamps the provenance with `updated_by` (no actor) and
/// writes. `Ok(true)` when it moved the object, `Ok(false)` when the owner changed under the lock,
/// `Err` with the failure text otherwise. The write also records the replay floor from `mark` (ADR-0158
/// D1(b)): the owner matcher now means someone else, so no earlier event is replayed.
pub(crate) fn move_object_owner(
    store: &dyn Store,
    coordinator: &dyn Coordinator,
    path: &str,
    from: &str,
    to: &str,
    updated_by: &str,
    mark: &MarkSource<'_>,
) -> Result<bool, String> {
    let mut moved = false;
    let mut failure: Option<String> = None;
    let locked = coordinator.with_locks(&[path], &mut || {
        let mut fresh = store
            .get_attrs(path)
            .map_err(|e| crate::wasm_exec::InvokeError::Trap(format!("object reload failed: {e}")))?;
        moved = false;
        if fresh.is_empty() || owner_of(&fresh) != from {
            return Ok(());
        }
        fresh.insert("$owner".to_string(), to.into());
        // ADR-0111 D8 item 7 / ADR-0109 D10: an object reown is a committed `$owner` mutation,
        // so `updated.subject` is the operator and there is no `actor`.
        crate::provenance::stamp(&mut fresh, Some(updated_by), None, false);
        // Read inside the lock, just before the write, so no event published before the move sits above it.
        match mark.current() {
            Ok(Some(m)) => crate::replay_floor::stamp(&mut fresh, &m),
            Ok(None) => {}
            Err(e) => {
                failure = Some(e.clone());
                return Err(crate::wasm_exec::InvokeError::Trap(e));
            }
        }
        match store.put_attrs_owner_move(path, &fresh) {
            Ok(()) => {
                moved = true;
                Ok(())
            }
            Err(e) => {
                failure = Some(e.to_string());
                Err(crate::wasm_exec::InvokeError::Trap(format!("object write failed: {e}")))
            }
        }
    });
    match locked {
        Ok(()) => Ok(moved),
        Err(e) => Err(failure.unwrap_or_else(|| format!("{e:?}"))),
    }
}

fn owner_of(attrs: &crate::store::Attrs) -> String {
    match attrs.get("$owner") {
        None => "anonymous".to_string(),
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(_) => crate::store::UNMATCHABLE_OWNER.to_string(),
    }
}

/// The registry side of a verb move: the server passes its executor, the command a store-only
/// wrapper. `None` when the verb was not selected.
pub(crate) trait MoveVerb {
    fn move_verb(&self, route: &str, from: &str, to: &str) -> Option<Result<ReownVerbOutcome, DeployError>>;
}

/// What a run reads and writes through.
pub(crate) struct Env<'a> {
    pub(crate) store: &'a dyn Store,
    pub(crate) coordinator: &'a dyn Coordinator,
    pub(crate) verbs: &'a dyn MoveVerb,
    /// Who the object provenance names: the HTTP operator, or `restactd:reown` (ADR-0131 D6).
    pub(crate) updated_by: &'a str,
    /// Take the coupled anchor object's lock around each verb move (coupled binding; #1169).
    pub(crate) lock_anchors: bool,
    /// Where an object move's replay-floor mark comes from (ADR-0158 D3).
    pub(crate) mark: MarkSource<'a>,
}

/// One committed item (on a dry run, one selected item).
pub(crate) enum Item<'a> {
    Verb { route: &'a str, outcome: &'a ReownVerbOutcome },
    Object { path: &'a str },
}

/// The progress of one run, for the response, the part-way body and the audit line.
#[derive(Default)]
pub(crate) struct Progress {
    pub(crate) verbs: Vec<(String, ReownVerbOutcome)>,
    pub(crate) objects: u64,
    pub(crate) secrets: u64,
}

impl Progress {
    /// The HTTP `200` body.
    pub(crate) fn body(&self, req: &ReownRequest) -> Value {
        json!({
            "from": req.from,
            "to": req.to,
            "path": req.path,
            "subtree": req.subtree,
            "dryRun": req.dry_run,
            "verbs": self.verbs.iter().map(|(route, o)| json!({
                "route": route,
                "runsAsCleared": o.runs_as_cleared,
                "invokerCleared": o.invoker_cleared,
                "paused": o.paused,
            })).collect::<Vec<_>>(),
            "objects": self.objects,
            "skipped": { "secrets": self.secrets },
        })
    }

    /// The audit line of a real move (ADR-0111 D8, ADR-0131 D6).
    pub(crate) fn audit_message(&self, operator: &str, req: &ReownRequest, part_way: bool) -> String {
        use crate::egress::escape_field;
        format!(
            "warning: admin reown by '{}': '{}' -> '{}' at '{}' (subtree={}): {} verbs, {} objects, {} secret slots skipped{}",
            escape_field(operator),
            escape_field(&req.from),
            escape_field(&req.to),
            escape_field(&req.path),
            req.subtree,
            self.verbs.len(),
            self.objects,
            self.secrets,
            if part_way { " (stopped part-way)" } else { "" },
        )
    }
}

/// How many secrets `from` owns at the path of the request.
fn secrets_kept(store: &dyn Store, req: &ReownRequest) -> Result<u64, String> {
    let mut kept = 0;
    for key in store.list_objects().map_err(|e| format!("could not list secrets: {e}"))? {
        let Some(name) = key.strip_prefix(crate::wasm_exec::secret_records::RECORD_PREFIX) else { continue };
        if !selected(name, &req.path, req.subtree) {
            continue;
        }
        let record = store.get_attrs(&key).map_err(|e| format!("could not read a secret's record: {e}"))?;
        kept += u64::from(!record.is_empty() && owner_of(&record) == req.from);
    }
    Ok(kept)
}

/// The store work: verbs, then objects. `Err` carries the failure text (progress stays in `prog`).
/// `on_item` is called after each item commits, or is selected on a dry run. An `Err` from it
/// stops the run like a store failure: what already committed stays committed.
pub(crate) fn run(
    env: &Env<'_>,
    req: &ReownRequest,
    prog: &mut Progress,
    on_item: &mut dyn FnMut(Item<'_>) -> Result<(), String>,
) -> Result<(), String> {
    use crate::egress::escape_field;
    // Verbs come from the STORED deployments, never the registry, so native verbs are never seen.
    let mut recs: Vec<_> = env
        .store
        .deployments()
        .map_err(|e| format!("could not list deployments: {e}"))?
        .into_iter()
        .filter(|r| r.owner == req.from && definition_selected(&r.route, &req.path, req.subtree))
        .collect();
    recs.sort_by(|a, b| a.route.cmp(&b.route));
    for rec in recs {
        let outcome = if req.dry_run {
            ReownVerbOutcome::for_record(&rec)
        } else {
            // The same per-verb critical section as `POST /act/modules` and every verb-management
            // write (ADR-0108 D11): the coupled anchor object's lock first (as deploy does), then the verb key (#1169).
            let anchor = crate::registry::concrete_ancestor(&rec.route).filter(|_| env.lock_anchors);
            let moved = crate::management::verb_section(
                env.coordinator,
                None,
                anchor.as_deref().as_slice(),
                &rec.route,
                || env.verbs.move_verb(&rec.route, &req.from, &req.to),
            )
            .map_err(|e| format!("verb '{}' lock unavailable: {e}", escape_field(&rec.route)))?;
            match moved {
                None => continue,
                Some(Ok(o)) => o,
                Some(Err(e)) => return Err(format!("verb '{}' failed: {e}", escape_field(&rec.route))),
            }
        };
        prog.verbs.push((rec.route.clone(), outcome));
        on_item(Item::Verb { route: &rec.route, outcome: &outcome })?;
    }

    let mut paths: Vec<String> = env
        .store
        .list_objects()
        .map_err(|e| format!("could not list objects: {e}"))?
        .into_iter()
        .filter(|p| selected(p, &req.path, req.subtree))
        .collect();
    paths.sort();
    // A secret never moves: the new owner's connectors could then send the old owner's credential. It is counted by its
    // name, so the answer says what is left behind.
    prog.secrets = secrets_kept(env.store, req)?;
    for p in paths {
        let attrs = env.store.get_attrs(&p).map_err(|e| format!("could not read object: {e}"))?;
        if attrs.is_empty() || owner_of(&attrs) != req.from {
            continue;
        }
        if req.dry_run {
            prog.objects += 1;
            on_item(Item::Object { path: &p })?;
            continue;
        }
        let moved = move_object_owner(env.store, env.coordinator, &p, &req.from, &req.to, env.updated_by, &env.mark)
            .map_err(|why| format!("object '{}' was not moved: {}", escape_field(&p), escape_field(&why)))?;
        if moved {
            prog.objects += 1;
            on_item(Item::Object { path: &p })?;
        }
    }
    Ok(())
}

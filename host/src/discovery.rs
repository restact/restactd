//! The discovery document and verb descriptors (`/.well-known/restact`).
//!
//! Renders the service config plus every verb's x-restact-verb descriptor
//! (capabilities, call graph, declared data properties), reflecting *effective*
//! (granted) capabilities for source-language verbs (ADR-0024).
//! `verb_descriptor_json` is the one descriptor renderer: discovery, `/openapi.json`, the `/mcp` facet and
//! the `meta` property (`verb_meta_json`) all show a verb the same way (ADR-0206).

use super::*;

/// The `application/vnd.restact.ui+json` media type (ADR-0056): a verb declaring
/// it via `?produces=` is a presentation (view) verb — it returns a declarative UI
/// document drawn from the component catalog. Used to tag the descriptor `role`.
pub(crate) const PRESENTATION_MEDIA_TYPE: &str = "application/vnd.restact.ui+json";

/// Whether `ct` names the presentation media type: type and subtype compared case-insensitively, parameters
/// ignored (RFC 9110, Section 8.3.1; restact#279).
pub(crate) fn is_presentation_type(ct: &str) -> bool {
    crate::http_util::media_base(ct) == PRESENTATION_MEDIA_TYPE
}

/// The discovery document (draft §Discovery), served at /.well-known/restact.
/// Shape: `{ service: <x-restact serviceConfig>, verbs: [<x-restact-verb>...] }`
/// — directly composing the two definitions in the companion OpenAPI extension.
pub(crate) async fn discovery(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    // ADR-0139 D2: the same identity chain as every other request. No credential is the anonymous
    // caller; a credential that fails is the helper's `401`, never a downgrade to anonymous.
    let (principal, _) = match crate::authenticate_in_span(&state, &headers).await {
        Ok(v) => v,
        Err(resp) => return with_identity_headers(&state, resp, false),
    };
    // Each entry pairs the verb's route (which identifies it across objects)
    // with its x-restact-verb descriptor.
    // ADR-0175: the read permit is taken here and moves into the blocking task.
    let permit = match state.acquire_read(&principal, "").await {
        Ok(p) => p,
        Err(resp) => return with_identity_headers(&state, resp, false),
    };
    let (st, pr) = (state.clone(), principal.clone());
    let verbs: Vec<serde_json::Value> = match crate::invoke::run_blocking_read(permit, move || {
        visible_descriptors(&st, &pr).iter().map(|vi| verb_entry_json(vi, &pr)).collect()
    })
    .await
    {
        Ok(v) => v,
        Err(j) => {
            return with_identity_headers(
                &state,
                problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    crate::http_util::task_failed!(crate::telemetry::facade::TARGET_INVOKE, "discovery", j).to_string(),
                    "",
                ),
                false,
            )
        }
    };
    let body = Json(serde_json::json!({
        "service": service_config_json(&state),
        "verbs": verbs,
    }));
    let mut resp = with_identity_headers(&state, body.into_response(), principal.subject.is_some());
    // The list is per caller and carries ownership bits, so a shared cache must revalidate it.
    resp.headers_mut()
        .entry(axum::http::header::CACHE_CONTROL)
        .or_insert(axum::http::HeaderValue::from_static("no-cache"));
    resp
}

/// One discovery `verbs` entry, shared with the `/mcp` facet's `list_verbs` (ADR-0191). The marker is the
/// entry's, never the descriptor's; it names no principal (ADR-0173) and is false for the anonymous principal.
pub(crate) fn verb_entry_json(vi: &crate::registry::VerbInfo, principal: &Principal) -> serde_json::Value {
    let owned =
        vi.owner_authored && principal.subject.as_deref().is_some_and(|s| s != "anonymous" && s == vi.policy.owner);
    serde_json::json!({ "route": vi.route, "ownedByCaller": owned, "verb": verb_descriptor_json(vi) })
}

/// The `meta` property body (ADR-0206): the entry's `route` and `verb`, the same values discovery gives,
/// plus members every reader sees alike. Nothing here reads the caller; every member name is a host
/// constant, so an upload controls only values inside `verb`.
pub(crate) fn verb_meta_json(vi: &crate::registry::VerbInfo, deployment_tag: Option<String>) -> serde_json::Value {
    let verb = verb_descriptor_json(vi);
    let held = |n: &str| {
        let want = format!("rest-act:plugin/{n}");
        verb["capabilities"]["interfaces"].as_array().is_some_and(|a| a.iter().any(|i| i.as_str() == Some(&want)))
    };
    // `grants` is read off the rendered interfaces so it names what the verb HOLDS (declared less
    // withheld) and cannot disagree with `capabilities.interfaces`.
    let grants: Vec<&str> = ["compose", "object", "event", "llm"].into_iter().filter(|n| held(n)).collect();
    let mut limits = serde_json::Map::new();
    for k in ["maxDurationSeconds", "maxComputeUnits", "maxMemoryBytes"] {
        if let Some(v) = verb["capabilities"].get(k) {
            limits.insert(k.to_string(), v.clone());
        }
    }
    let mut meta = serde_json::json!({
        "route": vi.route,
        "verb": verb,
        "grants": grants,
        "limits": limits,
        "owner": vi.policy.owner,
    });
    // A wasm component and a native have no source to name.
    if vi.source_media_type != "application/wasm" && vi.source_media_type != crate::wasm_exec::NATIVE_SOURCE_MEDIA_TYPE
    {
        meta["sourceMediaType"] = serde_json::Value::String(vi.source_media_type.clone());
    }
    // The actor only, never the grant id (ADR-0109 D6 c).
    if let Some(st) = &vi.elevated {
        meta["boundVia"] = serde_json::Value::String(st.actor.clone());
    }
    // Present only while a lifecycle hook is paused (ADR-0111 D4).
    if vi.paused {
        meta["paused"] = serde_json::Value::Bool(true);
    }
    if let Some(tag) = deployment_tag {
        meta["deploymentTag"] = serde_json::Value::String(tag);
    }
    meta
}

/// The deployment tag (ADR-0108 D15): a quoted sha256 over the code tag and the descriptor without the data
/// properties, both from one snapshot. `None` for a native, which no deploy replaces.
pub(crate) fn deployment_tag(vi: &crate::registry::VerbInfo) -> Option<String> {
    if vi.source_media_type == crate::wasm_exec::NATIVE_SOURCE_MEDIA_TYPE {
        return None;
    }
    let mut verb = verb_descriptor_json(vi);
    if let Some(members) = verb.as_object_mut() {
        members.remove("dataProperties");
    }
    // The members of one object frame the two parts unambiguously.
    let input = serde_json::json!({ "code": format!("\"{}\"", vi.code_sha256), "verb": verb });
    let input = crate::canonical_json::canonical_json(&input);
    Some(format!("\"{}\"", store::sha256_hex(input.as_bytes())))
}

/// A memoizing `readers:<path>` resolver: asks the wrapped resolver once per distinct path and
/// remembers the answer for its own lifetime (the principal is fixed), so a listing, or one
/// `shape` call, reads the store at most once per distinct `readers:` path.
pub(crate) struct RequestReaders<'a> {
    inner: &'a dyn crate::policy::ReadersResolver,
    seen: std::cell::RefCell<std::collections::HashMap<String, crate::policy::Decision>>,
}

impl<'a> RequestReaders<'a> {
    pub(crate) fn new(inner: &'a dyn crate::policy::ReadersResolver) -> Self {
        Self { inner, seen: Default::default() }
    }
}

impl crate::policy::ReadersResolver for RequestReaders<'_> {
    fn principal_can_read(&self, path: &str, principal: &Principal) -> crate::policy::Decision {
        if let Some(v) = self.seen.borrow().get(path) {
            return *v;
        }
        let v = self.inner.principal_can_read(path, principal);
        self.seen.borrow_mut().insert(path.to_string(), v);
        v
    }
}

/// The deployed verbs `principal` may see (ADR-0139 D1): the one filter behind discovery,
/// `/openapi.json` and the `/mcp` facet's `list_verbs`. A verb that requires a token this server
/// does not advertise is left out, the same predicate that answers it `501` (ADR-0161 D3).
pub(crate) fn visible_descriptors(state: &AppState, principal: &Principal) -> Vec<crate::registry::VerbInfo> {
    let exec_readers = crate::executors::ExecutorReaders(state.exec.as_ref());
    let readers = RequestReaders::new(&exec_readers);
    let advertised = state.exec.advertised_features();
    let trusted = state.exec.trusted_authors();
    state
        .exec
        .descriptors()
        .into_iter()
        .filter(|vi| {
            let author = vi.author_facts();
            listed_to(&vi.requires, &vi.policy, advertised.as_deref(), principal, &readers, trusted, &author)
        })
        .collect()
}

/// Whether discovery lists a verb with these `requires`, this policy and this author to `principal`.
pub(crate) fn listed_to(
    requires: &[String],
    policy: &crate::policy::Policy,
    advertised: Option<&std::collections::BTreeSet<String>>,
    principal: &Principal,
    readers: &dyn crate::policy::ReadersResolver,
    trusted: Option<&crate::policy::TrustedAuthors>,
    author: &crate::policy::AuthorFacts<'_>,
) -> bool {
    listing(requires, policy, advertised, principal, readers, trusted, author).admits()
}

/// [`listed_to`], telling an undecided policy from a refusal.
pub(crate) fn listing(
    requires: &[String],
    policy: &crate::policy::Policy,
    advertised: Option<&std::collections::BTreeSet<String>>,
    principal: &Principal,
    readers: &dyn crate::policy::ReadersResolver,
    trusted: Option<&crate::policy::TrustedAuthors>,
    author: &crate::policy::AuthorFacts<'_>,
) -> crate::policy::Decision {
    if requires.iter().all(|t| advertised.is_some_and(|a| a.contains(t.as_str())))
        && crate::policy::trusted_author_lists(trusted, principal, author)
    {
        policy.visibility(principal, readers)
    } else {
        crate::policy::Decision::Refuses
    }
}

/// The request header names a response's content depends on (ADR-0139 D5): the bearer header, the
/// OIDC header when it is another one, and each configured trusted identity header.
pub(crate) fn identity_vary(state: &AppState) -> String {
    let mut names: Vec<String> = vec!["Authorization".to_string()];
    if let Some(o) = &state.oidc {
        let h = o.header_name();
        if !h.eq_ignore_ascii_case("authorization") {
            names.push(h.to_string());
        }
    }
    let t = &state.trusted_headers;
    for h in [&t.subject_header, &t.roles_header, &t.scopes_header, &t.groups_header].into_iter().flatten() {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(h)) {
            names.push(h.clone());
        }
    }
    names.join(", ")
}

/// Marks a discovery or OpenAPI response (ADR-0139 D5): `Vary` on the identity headers, appended
/// to any a CORS layer sets, and `Cache-Control: private, no-cache` when it was computed for a
/// non-anonymous caller.
pub(crate) fn with_identity_headers(state: &AppState, mut resp: Response, authenticated: bool) -> Response {
    let h = resp.headers_mut();
    if let Ok(v) = axum::http::HeaderValue::from_str(&identity_vary(state)) {
        h.append(axum::http::header::VARY, v);
    }
    if authenticated {
        h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("private, no-cache"));
    }
    resp
}

/// Is `targeted-invalidation` (ADR-0083) advertised? The ONE predicate behind both the discovery
/// token and the `Restact-Read-Set`(`-Coarse`) headers (#1092), so they cannot diverge: eventing
/// on (subtree delivery rides the event bus) and no process isolation (a worker's reads never
/// reach the parent, so the read-set would always be empty).
pub(crate) fn targeted_invalidation_advertised(state: &AppState) -> bool {
    state.events_enabled && !state.process_isolation
}

/// The feature tokens `service.features` carries.
pub(crate) fn advertised_features(state: &AppState) -> std::collections::BTreeSet<String> {
    service_config_json(state)["features"]
        .as_array()
        .map(|a| a.iter().filter_map(|f| f.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

/// Give the executor the set discovery advertises now, so its invocation refusal and the
/// document cannot disagree. Called after boot and after a reset.
pub(crate) fn refresh_advertised_features(state: &AppState) {
    let features = advertised_features(state);
    state.exec.set_advertised_features(std::sync::Arc::new(features));
}

/// The `service` object of the discovery document — the machine-readable
/// serviceConfig (draft §Discovery + the companion OpenAPI extension). Factored
/// out (ADR-0054) so it is the SINGLE source shared by the discovery handler and
/// the generated OpenAPI document (`GET /openapi.json`, [`crate::openapi_doc`]);
/// the two therefore cannot drift, and the OpenAPI document never advertises
/// more than unauthenticated discovery.
pub(crate) fn service_config_json(state: &AppState) -> serde_json::Value {
    let d = Limits::default();
    // Accepted source languages (ADR-0010): the executable `application/wasm`
    // plus any source language with a registered interpreter runtime (ADR-0024).
    // The `source-languages` feature is advertised only when a non-wasm language
    // is actually available, so a checkout without the runner built does not
    // claim it.
    let langs = state.exec.script_languages();
    let mut features = vec![
        "data-plane",
        "composition",
        // `compose.invoke-limited`: one composed call within limits its caller sets (ADR-0231).
        "composition-limits",
        "code-management",
        "conditional-requests",
        // Guaranteed atomic single-resource conditional writes (ADR-0061): the
        // reference host evaluates a data-plane `If-Match` and `If-None-Match` (so
        // `If-None-Match: *` create-only too) INSIDE the object's write lock, after
        // the write-authority check, so the check and the write are one
        // compare-and-swap — at most one of two racing conditional writers succeeds,
        // the other gets 412. This is
        // STRONGER than the base `conditional` level's best-effort precondition
        // (which permits last-writer-wins); a client may rely on lost-update-free
        // optimistic concurrency only when this token is present. Unconditional here
        // because the reference host always locks (per-key in-process, or a
        // `pg_advisory_lock` on PostgreSQL) on every backend.
        "atomic-conditional",
        "async-operations",
        "data-properties",
        "object-data-access",
        // The read subset of the object capability (`get`/`get-at`). The host can always
        // write, so it advertises this beside `object-data-access`, never alone.
        "object-data-read",
        // `object.get-many-at` (ADR-0237): a component importing it cannot LINK on an older host.
        "object-get-many",
        "object-listing",
        // Object-collection query: `filter=`/`readMask=` on `GET /act` (ADR-0038).
        "object-query",
        // `prefix=` on `GET /act` (ADR-0028 L1, restact#456). Its own token because
        // `object-query` hosts ignore `prefix`.
        "object-listing-prefix",
        // Verb-tier object query (ADR-0071): the `object.query` capability method (and
        // its `obj.query` script binding) — an ordered, prefix-scoped, ACL-filtered,
        // CURSOR-PAGINATED read of a whole page of objects' readable property maps in
        // ONE host crossing, with optional ordering + equality pushdown. Deliberately
        // NOT folded into the `object-query` token directly above: that one names the
        // HTTP plane's `filter=`/`readMask=` grammar and has been advertised
        // unconditionally since ADR-0038, so a verb-tier gate keyed on it would fire on
        // hosts that have no binding at all and a client's non-binding fallback would
        // never engage. Its own token for the same reason `object-cas` is separate from
        // `atomic-conditional`: a component importing `query` cannot LINK on an older
        // host, so the capability must be advertised in its own right.
        "verb-object-query",
        // `object.query-select` (ADR-0071 C1): a component importing it cannot LINK on an older host.
        "verb-object-query-select",
        // Verb self-path (ADR-0080): the `object.path` capability method (and its
        // `obj.path()` script binding) — the CONCRETE path of the bound object the
        // verb was invoked on, so a verb can address its own object without the
        // caller passing that address in as input or a creator stamping a stored
        // copy of it. Its own token for the same reason as `object-cas`/
        // `verb-object-query`/`object-binary`: a component importing `path` cannot
        // LINK on an older host, so a client must be able to gate deployment on it.
        "object-self-path",
        // Verb-tier property removal (`object.remove` / `object.remove-at`, and the runners'
        // and SDK's bindings of them). Its own token for the same reason as `object-self-path`:
        // a component importing `remove` cannot LINK on an older host.
        "object-remove",
        // `object.update-at` / `update-at-if` (ADR-0230): a write that needs a stored object, advertised at every
        // consistency level. A component importing them cannot LINK on an older host.
        "object-update",
        // `set-subject` / `set-subject-at` (ADR-0173 D7): a component importing them cannot LINK on an older host.
        "object-set-subject",
        // Data-plane property removal: a `null` member in a `PUT /act/<obj>` body removes
        // that property (the JSON merge-patch meaning of null), under exactly the
        // authority that sets it. Unconditional, like the other data-plane rules.
        "put-null-removes",
        // Typed property values: a data-plane member or a `property-value` may be any JSON
        // value, canonicalized (RFC 8785) for the ETag, `filter=` and typed order. Always on.
        "typed-values",
        // Declared input/output JSON Schemas on a verb (ADR-0137). Always on; documentation only.
        "verb-schemas",
        // Each discovery entry carries `ownedByCaller` (ADR-0191). Always on: it carries no authority.
        "verb-owned-by-caller",
        // Binary/blob object values (ADR-0053): a non-JSON `PUT /act/<obj>` stores the
        // body as a content-addressed blob (`$blob` reference); a `GET` serves the
        // bytes with the stored Content-Type. Unconditional — Content-Type-driven.
        "binary-values",
        // The `object.get-bytes`/`get-bytes-at` verb capability (ADR-0053): an uploaded
        // verb may READ a stored binary object value (e.g. a read-time media transform).
        // A separate token because a component importing it can't link on an older host.
        "object-binary",
        // The `object.set-bytes`/`set-bytes-at` verb capability (#227): an uploaded verb may WRITE a
        // binary object value, authorized as a binary `PUT` by the runs-as-caller. A separate token
        // for the same reason; advertised at every consistency level, since the write joins the
        // atomic write set.
        "object-binary-write",
        // Object-level authorization policy + opt-in value inheritance (ADR-0031);
        // all ship unconditionally. `object-policy-read` adds the manage-gated
        // `$policy` read-back channel (`GET /act/<obj>?meta=policy`).
        "object-policy",
        "object-policy-read",
        "property-inheritance",
        // A declaration's `maxBytes` (ADR-0238). Always on: a host that could turn it off would not keep a limit it took.
        "property-max-bytes",
        "caller-identity",
        // `identity.groups()` — added to the identity interface later
        // (ADR-0027 addendum). A separate token because a component importing
        // `groups` cannot link on an older host that only has the original five.
        "caller-groups",
        // `identity.invoker()` — the frame originator of an authority-switched
        // invocation, under a deploy-time grant (ADR-0084). Also added to the
        // identity interface later, so a component importing `invoker`
        // cannot link on an older host — the token says the server implements
        // the METHOD at all; the per-verb `?invoker=1` grant (descriptor field
        // `invoker: true`) separately says THIS verb may read a value through
        // it. Unconditional, like `caller-groups` and `runs-as-owner`.
        "identity-invoker",
        // `identity.subject-kind()` (ADR-0173 D1): present on every host, since the host always knows its form.
        "identity-subject-kind",
        // Per-instance `prop:<name>` subject matcher in property ACLs and object
        // `$policy` (ADR-0042) — admits the subject named by the instance's own
        // property value (e.g. a letter readable only by its `for` addressee).
        "prop-matchers",
        // `readers:<path>` verb-policy matcher (ADR-0108 D7): admits whoever may read
        // the named object right now, evaluated live at every verb-policy site and
        // failing closed when the object or its governing policy cannot be read.
        "readers-matchers",
        // `inherited` in the `read` list of an object `$policy` (ADR-0062). Always on: without marked anchors it stands
        // for the readers a folder hands down.
        "inherited-matcher",
        // `*:<verbName>` compose patterns in the declared call graph (ADR-0043):
        // an action may declare a dynamic edge to any object's verb of that name.
        "compose-patterns",
        // A route that resolves to no verb answers `404 verb-not-deployed`, and a verb that ran never
        // passes that code up (ADR-0138). Unconditional, with no off-switch.
        "verb-not-deployed",
        // `?runs_as=owner` deploy opt-in (ADR-0044): the verb executes with its
        // owner's authority (execute policy still gates the real caller).
        "runs-as-owner",
        "query-input",
        // Honouring `Idempotency-Key` on an action. Always on; an anonymous caller's key is ignored, as the section allows.
        "idempotency-key",
        // `GET /operations` — the owner-scoped async-operation listing beside
        // the `/operations/{id}` item route (ADR-0049). Unconditional: the
        // operations table always exists.
        "operations-listing",
        // Discovery-advertised OpenAPI document (ADR-0054): the server serves a
        // generated OpenAPI 3.1 description of its live surface at `service.openapi`
        // (`GET /openapi.json`). Unconditional — the reference host always serves it.
        "openapi-document",
        // Presentation verbs (ADR-0056): a `kind=function` verb with
        // `produces=application/vnd.restact.ui+json` returns a declarative UI
        // document a trusted, catalog-aware client renders (the component
        // catalog is the trust boundary). Unconditional — it is a convention on
        // top of the existing `produces` machinery (the host always stamps the
        // media type + `nosniff`); the token just announces the contract so a
        // client/agent can confirm the ecosystem endorses it. Such verbs are
        // additionally tagged `role: "view"` in their descriptor.
        "presentation-verbs",
        // Verb deployment history and rollback (ADR-0089): `GET :verb/history`
        // (the current hash triple + attribution + a bounded newest-first ring
        // of superseded deployments) and `POST :verb/rollback` (rebind code to
        // a prior entry, expected-echo-gated). Unconditional, like
        // `identity-invoker` — the capability always ships with a host at this
        // version; the per-verb `write`/`manage` policy still gates access.
        "verb-history",
        // ADR-0108 D5/D13: verbs are born owner-only, `exec` is strict, an owner
        // replacement keeps the policy; and the reference `POST /act/modules`
        // profile exists. Unconditional.
        "verb-private-default",
        "verb-reference-deployment",
        // ADR-0108 D8-D12: per-facet policy/props validators, `If-Match` on
        // every verb-management write, `If-None-Match: *` create-only on
        // `POST /act/modules`. Unconditional.
        "verb-conditional-requests",
        // ADR-0108 D15: `If-Match` on `POST /act/modules` compares the deployment tag. Unconditional.
        "verb-conditional-deployment",
        // `Restact-Write-Scope` request field (ADR-0187): a caller bounds every write its call tree makes as it.
        // Unconditional, with no off-switch.
        "invocation-write-scope",
        // `DELETE /act/<obj>?_cascade=refuse` (ADR-0219): both binding modes and no off-switch, since the
        // parameter can only refuse.
        "delete-refuse-cascade",
    ];
    if state.auth_configured() {
        features.push("invocation-compute-units");
    }
    if !langs.is_empty() {
        features.push("source-languages");
    }
    // A coupled binding mode (`strict`) is in effect: deploying a verb
    // relates to its object's existence and `DELETE` cascades. Not under `implicit`.
    if state.object_binding != crate::policy::ObjectBinding::Implicit {
        features.push("object-binding");
    }
    // Accessor verbs + bare-path CRUD dispatch (ADR-0031), advertised only when the
    // server actually dispatches (RESTACT_ACCESSOR_DISPATCH); the reserved accessor
    // names are always validated at deploy regardless.
    if state.accessor_dispatch {
        features.push("active-properties");
        features.push("bare-path-accessor-dispatch");
        // The `:set` (PATCH, partial/property write) + `:list` (GET, collection
        // enumeration) accessors complete the dispatch set (ADR-0037); advertised
        // with the same on-by-default kill-switch as the base accessors.
        features.push("set-list-accessors");
    }
    // Lifecycle hooks (ADR-0035/0039): a data-plane mutation fires the object's
    // reserved `onCreate`/`onChange`/`onDelete` hook verb under registrant authority
    // and auto-publishes to the event bus. Advertised only when enabled
    // (RESTACT_LIFECYCLE_HOOKS); inert until a hook verb is deployed.
    if state.lifecycle_hooks {
        features.push("lifecycle-hooks");
    }
    // Event subscriptions / SSE (ADR-0039): a guest publishes via the gated `event`
    // capability and clients tail a topic over Server-Sent Events. Independently
    // suppressible so the optional-feature contract is provable.
    if state.events_enabled {
        features.push("event-subscriptions");
        // The publish list of `$policy` (ADR-0223 D10).
        features.push("event-publish-policy");
        // `publish-ephemeral` and a stream's `?ephemeral=1` (ADR-0233).
        features.push("ephemeral-events");
        // Verb subscriptions (ADR-0045): a registered resource binding a topic to
        // a target action, fired under registrant authority. Distinct from the
        // SSE `event-subscriptions` token above; killed by the same switch (no
        // publishes → nothing to deliver).
        features.push("verb-subscriptions");
        // ADR-0110: verb subscriptions are read-gated at registration and at
        // every delivery. REQUIRED alongside `verb-subscriptions`, no opt-out.
        features.push("verb-subscriptions-read-gate");
        // Targeted live-view invalidation (ADR-0083), both halves: the
        // `Restact-Read-Set`(`-Coarse`) response headers on ui+json invocations
        // (half 1) and `?scope=subtree` SSE delivery with the `object`-field
        // payload normativity + the `onDelete` pre-delete read-gate (half 2).
        // Gated on the SAME switch as `event-subscriptions` — subtree delivery
        // rides the event bus, so without eventing there is nothing to scope.
        // Withheld entirely until BOTH halves are implemented, per the ADR's own
        // "one token" text; this host now implements both.
        // Withheld under process isolation: the worker's reads never reach the
        // parent, so the read-set would always be empty.
        if targeted_invalidation_advertised(state) {
            features.push("targeted-invalidation");
        }
    }
    // Server schedules (ADR-0045): a registered resource binding an interval to a
    // target action. Its own kill switch.
    if state.regs.schedules_enabled {
        features.push("schedules");
    }
    // Firing outcomes on a registration (ADR-0146 D7): with schedules, subscriptions, or both.
    if state.regs.schedules_enabled || state.events_enabled {
        features.push("registration-outcomes");
    }
    // Operator clean-reset (ADR-0047): `POST /admin/reset`, advertised only when
    // `RESTACT_ADMIN_RESET` configures it (the route 404s otherwise).
    if state.reset_policy.is_some() {
        features.push("admin-reset");
    }
    // Operator reown (ADR-0111 D6): `POST /admin/reown`, advertised exactly when
    // `RESTACT_ADMIN_REOWN` configures it (the route 404s otherwise).
    if state.reown_policy.is_some() {
        features.push("admin-reown");
    }
    // Durable checkpoints (ADR-0048): advertised when the manual endpoint OR
    // the interval loop is configured — either way `@host/checkpoint` carries
    // lifecycle events a world can usefully subscribe to. Suppressed when the
    // configured store can't checkpoint (the PostgreSQL backend, ADR-0050), so a
    // client never sees a token for an endpoint that would error.
    if (state.checkpoint_policy.is_some() || crate::checkpoint::checkpoint_interval_configured())
        && state.store.supports_checkpoint()
    {
        features.push("admin-checkpoint");
    }
    // Prefix-inherited object policy (ADR-0062): an object lacking its own `$policy`
    // inherits the nearest marked (`inherit:true`) ancestor `$policy`, first writes
    // under a governed tree are admission-gated, and `?meta=policy` reports a
    // `source`. Advertised only when `RESTACT_POLICY_INHERITANCE` enables it — off
    // by default, so an unconfigured host's discovery is byte-identical to before.
    // Captured on `AppState` at construction from the same env source the engine's
    // resolver uses, so the advert can't drift from the behavior.
    if state.policy_inheritance {
        features.push("object-policy-inheritance");
        // `$policy.create`: who may create below a folder, apart from who may write.
        features.push("object-create-policy");
        // The matcher `creator` in a folder's `write` and `delete`: the owner of the object changed.
        features.push("creator-matcher");
    }
    // Reading handed down by a folder's `inherit: ["read"]` (ADR-0226).
    features.push("object-read-inheritance");
    // `$policy.list`: who may see an object in a listing, apart from who may read it (ADR-0228).
    features.push("object-list-policy");
    // Governed creation (ADR-0085): a first write at a path no marked anchor
    // governs is refused unless the write itself establishes `$policy`
    // (self-anchoring). Advertised only when `RESTACT_GOVERNED_CREATION` enables
    // it (which itself requires policy_inheritance — the boot interlock, D2) —
    // off by default, so an unconfigured host's discovery is byte-identical.
    // Captured on `AppState` at construction from the same env source the
    // engine's gate uses, so the advert can't drift from the behavior. A client
    // that creates-then-PUTs-`$policy` as two steps must merge them into one
    // write on a gated host, which is exactly the contract change this token
    // exists to advertise (ADR-0085 D4).
    if state.governed_creation {
        features.push("governed-creation");
    }
    // Ancestor-creation guard (restact#292): a write that would create an object is refused
    // while something at or below it belongs to another principal. Advertised from the SAME
    // `AppState` field that switches the engine's guard on, never from the object-binding
    // advert, and never on a host with no authentication.
    if state.ancestry_guard {
        features.push("ancestor-creation-guard");
    }
    // Verb-tier per-property compare-and-swap (ADR-0061): the `object.set-at-if`
    // capability method (and its `obj.setAtIf` script binding) — write iff the
    // property's current committed value equals the expected value, atomic under
    // the object write lock, `precondition-failed` on mismatch. A SEPARATE token
    // from `atomic-conditional` because a component importing `set-at-if` cannot
    // link on an older host (the `object-binary` precedent). Withdrawn at the
    // `atomic-invocation` consistency level (ADR-0046):
    // a synchronous CAS cannot join a buffered frame, so the host refuses the
    // call outright at that level (`wasm_exec.rs`'s `set_at_if`) and this token
    // must not advertise a capability it refuses. Reads the SAME
    // `consistency_from_env()` seam as the `"consistency"` field below, so the
    // advert cannot drift from the behavior.
    if crate::wasm_exec::consistency_from_env() != "atomic-invocation" {
        features.push("object-cas");
        // `object.remove-at-if` (ADR-0127 D9), a compare-and-swap too.
        features.push("object-remove-if");
    }
    // `object.delete` / `object.delete-at`: read from the executor's switch that also gates the upload refusal.
    if state.exec.object_delete_supported() {
        features.push("object-delete");
    }
    // ADR-0087 D7: read from the handle that mounts the routes, so the advert cannot drift from them.
    if state.secrets_backend.is_some() {
        features.push("secrets-management");
    }
    // Path-scoped sub-tokens (ADR-0092 D7): advertised ONLY
    // when an HS256 issuer is actually configured (`RESTACT_JWT_SECRET`) —
    // the mint endpoint 503s unconditionally without one
    // (`sub_tokens::mint_sub_token`), so an anonymous-only deployment
    // previously advertised a feature its own mint endpoint could never
    // honor. `state.jwt_secret` is the SAME source `authenticate_request`
    // and the mint endpoint itself read, so the advert cannot drift from the
    // behavior (the house pattern every other conditional token above
    // follows).
    let sub_tokens_available = state.jwt_secret.is_some() && state.sub_tokens_enabled;
    if sub_tokens_available {
        features.push("path-scoped-tokens");
    }
    // ADR-0173 D1: a verb sees real identities only on a host that discloses them.
    if state.exec.identity_disclosed() {
        features.push("identity-real");
    }
    // Delegated tokens (ADR-0109 D12): advertised ONLY when the host can sign
    // and the operator has not switched delegation off. The SAME predicate
    // (`grants::delegation_live`) decides the stock router's mounting and
    // recognition, so the advertisement, the routes and the authentication
    // path are all on or all off. `delegated-prefixes` is never advertised.
    // `identity-actor` (D11, D12) rides the same predicate: the actor exists
    // only where delegation does, so it is advertised exactly alongside
    // `delegated-tokens`.
    let delegation_on = crate::grants::delegation_live(state);
    if delegation_on {
        features.push("delegated-tokens");
        features.push("delegated-client-actors");
        features.push("identity-actor");
    }
    // The provenance facet (ADR-0109 D10): `GET /act/<obj>?meta=provenance` is
    // served by every host of this build and needs no delegation, signing key or
    // switch ("usable without delegation", D12) -- so the token is advertised
    // unconditionally, exactly like the other always-on data-plane tokens.
    features.push("object-provenance");
    // The caller's own access (`GET /act/<obj>?meta=access`) discloses nothing a probe would not and needs
    // no switch, so it is advertised unconditionally like the provenance facet.
    features.push("object-access-read");
    // The same question for a verb (`GET :verb/access`, ADR-0201 D8), also with no switch.
    features.push("verb-access-read");
    // Remote MCP facet (ADR-0093 D5): advertised ONLY when the facet is
    // actually mounted — `state.mcp_enabled` is the SAME `RESTACT_MCP` source
    // `build_router`'s mount decision (`mcp_facet::mount`) reads, so this
    // token can never drift from whether `/mcp` actually exists (the house
    // pattern `path-scoped-tokens` just above already follows).
    if state.mcp_enabled {
        features.push("mcp-facet");
    }
    // The facet admits a delegated token exactly when its router recognises delegation, the
    // predicate that pushes `delegated-tokens` above (ADR-0188 D1).
    if state.mcp_enabled && delegation_on {
        features.push("mcp-delegated-tokens");
    }
    // Mediated outbound calls (ADR-0094 D8): advertised ONLY when the feature
    // actually exists — `state.egress` is the SAME captured configuration
    // `RouteContext::mediated_call` itself reads, so this token can never
    // advertise a surface that would answer `None`, or vice versa (the house
    // pattern `mcp-facet` and `secrets-management` above already follow). The
    // interlock is asymmetric: secrets WITHOUT an allowlist advertise
    // nothing here and boot unchanged; the allowlist without secrets never boots.
    if state.egress.is_some() {
        features.push("mediated-egress");
    }
    // HTTP-shaped verbs (ADR-0161 D1): advertised exactly when the switch is on, from the field
    // every gate reads, so a stored HTTP verb is refused and hidden when it is off.
    if state.http_verbs.is_some() {
        features.push(crate::http_verb::TOKEN_HANDLERS);
        // Declared query parameters ride the same switch: one field decides both (restactd#2206).
        features.push(crate::http_verb::TOKEN_QUERY);
        // Served by the same switch: the frame resolves a relative `Location`.
        features.push(crate::http_verb::TOKEN_RELATIVE_LOCATION);
    }
    // Every verb reads the API root's path, an HTTP one or not (ADR-0204 D4).
    features.push("host-api-root");
    // Webhook verification (ADR-0161 D17): on exactly when the verifier is wired, the field the entry gate reads.
    if state.http_verbs.as_ref().is_some_and(|c| c.webhooks.is_some()) {
        features.push(crate::http_verb::TOKEN_WEBHOOK);
    }
    // Typed `llm` connector (ADR-0095 D8): advertised on its OWN condition,
    // independent of `mediated-egress` — a host that links `llm` but
    // registers no embedder route still advertises `llm-connector`, and a
    // host that offers the embedder surface but links no `llm` interface
    // would advertise `mediated-egress` alone (this host always links `llm`,
    // so that second cell never arises here — see the predicate's own doc).
    // Reads `state.egress` through the SAME shared predicate
    // (`egress::llm_connector_available`) `wasm_exec::deploy`'s
    // `disallowed-import` upload gate for a component declaring `llm` uses,
    // so the token and the gate can never drift from each other.
    if crate::egress::llm_connector_available(state.egress.as_ref()) {
        features.push("llm-connector");
    }
    let mut accepted: Vec<String> = vec!["application/wasm".to_string()];
    accepted.extend(langs);
    let mut doc = serde_json::json!({
        // The advertised consistency level (ADR-0013): `conditional` (single-
        // resource immediate consistency + ETag/If-Match) by default, or
        // `atomic-invocation` (ADR-0046: one invocation's whole write set
        // commits on return / discards on trap) when RESTACT_CONSISTENCY
        // selects it — the SAME source the engine's commit strategy reads,
        // so the advert can't drift from the behavior.
        "version": EXT_VERSION,
        "consistency": crate::wasm_exec::consistency_from_env(),
        // How deploying a verb relates to the object it binds to (ADR-0030):
        // implicit (independent planes) or strict.
        "objectBinding": state.object_binding.as_str(),
        // Whether a bare-object CRUD request dispatches to a defined accessor
        // verb (ADR-0031). When false, CRUD always serves stored object data.
        "accessorDispatch": state.accessor_dispatch,
        // Whether a data-plane mutation fires the object's lifecycle hook
        // (onCreate/onChange/onDelete) verb, if deployed (ADR-0035).
        "lifecycleHooks": state.lifecycle_hooks,
        // The generated OpenAPI 3.1 document for this server's live surface
        // (ADR-0054), a relative reference resolved against this discovery
        // document's URL so it survives reverse proxies. Advertised together
        // with the `openapi-document` feature token.
        "openapi": "/openapi.json",
        "features": features,
        "acceptedSourceLanguages": accepted,
        "defaultCapabilities": capabilities_json("plugin", &["rest-act:plugin/host".to_string()], &d, false),
    });
    // L9 (ADR-0092 D2 requires it): report the sub-token TTL default/ceiling
    // in discovery, alongside the `path-scoped-tokens` token that names the
    // whole mint+enforcement behavior — a client can otherwise only learn the
    // clamp by minting and inspecting `expires_at`. Added post-construction
    // (rather than inline in the `json!` literal above) so it appears ONLY
    // when the feature itself is advertised, matching every other
    // conditional field in this document. Reads the SAME constants
    // `mint_sub_token` itself clamps against, so the advert cannot drift.
    if sub_tokens_available {
        if let Some(obj) = doc.as_object_mut() {
            obj.insert(
                "subTokenTtl".to_string(),
                serde_json::json!({
                    "defaultSeconds": crate::sub_tokens::DEFAULT_TTL_SECS,
                    "maxSeconds": crate::sub_tokens::MAX_TTL_SECS,
                }),
            );
        }
    }
    // The header ceiling (ADR-0161 D24), sorted, with any denied name filtered so a header
    // authentication reads is never advertised.
    if let Some(cfg) = &state.http_verbs {
        let mut ceiling: Vec<&String> = cfg.ceiling.iter().filter(|n| !cfg.deny.contains(n.as_str())).collect();
        ceiling.sort();
        ceiling.dedup();
        if let Some(obj) = doc.as_object_mut() {
            let mut http = serde_json::json!({ "requestHeaders": ceiling });
            if cfg.webhooks.is_some() {
                http["webhookSchemes"] = serde_json::json!(crate::http_verb::webhook::schemes::Scheme::NAMES);
            }
            obj.insert("httpVerbs".to_string(), http);
        }
    }
    // ADR-0109 D12: `serviceConfig.delegation`, present only with the token.
    // The values are the constants the grants and exchange handlers clamp
    // against, so the advertisement cannot drift from the behavior.
    if delegation_on {
        if let Some(obj) = doc.as_object_mut() {
            obj.insert(
                "delegation".to_string(),
                serde_json::json!({
                    "tokenTtl": {
                        "defaultSeconds": crate::grants::TOKEN_TTL_MAX_SECS,
                        "maxSeconds": crate::grants::TOKEN_TTL_MAX_SECS,
                    },
                    "grantTtl": {
                        "defaultSeconds": crate::grants::GRANT_TTL_DEFAULT_SECS,
                        "maxSeconds": crate::grants::GRANT_TTL_MAX_SECS,
                    },
                    // Nothing is cached (`delegated_principal` loads the grant per request).
                    "revocationLatencySeconds": 0,
                }),
            );
        }
    }
    doc
}

/// Render a verb's capability/resource envelope as an x-restact `capabilities`.
// D8's "Descriptor" paragraph (ADR-0095): a verb granted ANY typed-connector
// interface — today just `llm` — reports `networkAccess: "outbound"` instead
// of the unconditional "none" every other verb still gets; the schema's enum
// description for that value does not yet say so (the schema text is pending, restact#316; permanent name, narrowed
// meaning). Derived from the SAME `interfaces` list the caller already
// assembled (`verb_descriptor_json`'s effective-grant manifest), so
// this can never disagree with what the descriptor's own `interfaces` array
// says was granted. A script verb is granted `llm` only at a deploy on a host
// offering `llm-connector`, so this narrowing follows the stored grant.
//
// A server-provided (native) verb is exempt from the memory and compute limits, so its descriptor carries
// the wall alone; `defaultCapabilities` describes deployed verbs and keeps all three.
fn capabilities_json(world: &str, interfaces: &[String], limits: &Limits, native: bool) -> serde_json::Value {
    let network_access = if crate::wasm_exec::declares_llm(interfaces) { "outbound" } else { "none" };
    let mut caps = serde_json::json!({
        "world": world,
        "interfaces": interfaces,
        "networkAccess": network_access,
        "maxDurationSeconds": (limits.wall_clock_ms as f64) / 1000.0,
    });
    if !native {
        caps["maxComputeUnits"] = limits.fuel.into();
        caps["maxMemoryBytes"] = limits.memory_bytes.into();
    }
    caps
}

/// Render a deployed verb as an x-restact-verb descriptor, the one form every surface shows
/// (ADR-0206). A data property's `default` (which may hold a secret) and its read/write `acl`
/// tokens (cross-tenant reconnaissance) are never emitted; `GET …/props` serves them under `read`.
pub(crate) fn verb_descriptor_json(vi: &VerbInfo) -> serde_json::Value {
    // Capability manifest. For a hand-written wasm verb the component's imports
    // ARE its per-verb manifest. A source-language verb instead shares the runner
    // (which imports the superset), so advertise its EFFECTIVE (granted) caps —
    // otherwise every JS verb would over-report plugin-object-compose (ADR-0024).
    let (interfaces, has_compose, has_object, has_event) = if vi.source_media_type != "application/wasm" {
        let mut ifaces = vec!["rest-act:plugin/host".to_string()];
        if vi.granted_compose {
            ifaces.push("rest-act:plugin/compose".to_string());
        }
        if vi.granted_data {
            ifaces.push("rest-act:plugin/object".to_string());
        }
        // Event publish (ADR-0039), gated like object/compose — shown when granted.
        if vi.granted_event {
            ifaces.push("rest-act:plugin/event".to_string());
        }
        // `llm` typed connector (ADR-0095), gated like compose/object/event —
        // shown when granted. A script verb is granted `llm` at deploy only on a
        // host that offers `llm-connector`, so the stored grant is the truth here.
        if vi.granted_llm {
            ifaces.push("rest-act:plugin/llm".to_string());
        }
        // `identity` is ambient (ADR-0027): every script can read its caller, so
        // it is always part of a source-language verb's effective manifest.
        ifaces.push("rest-act:plugin/identity".to_string());
        (ifaces, vi.granted_compose, vi.granted_data, vi.granted_event)
    } else {
        let declared: Vec<String> = vi
            .imports
            .iter()
            .filter(|i| i.starts_with("rest-act:plugin/"))
            .map(|i| i.split('@').next().unwrap_or(i).to_string())
            .collect();
        // The world is the one the component targets, so it follows the declared imports.
        let targets = |name: &str| declared.iter().any(|i| i == name);
        let (hc, ho, he) =
            (targets("rest-act:plugin/compose"), targets("rest-act:plugin/object"), targets("rest-act:plugin/event"));
        let ifaces: Vec<String> = declared
            .into_iter()
            // What the verb imports less what its record withholds (ADR-0205).
            .filter(|i| match i.as_str() {
                "rest-act:plugin/compose" => vi.granted_compose,
                "rest-act:plugin/object" => vi.granted_data,
                "rest-act:plugin/event" => vi.granted_event,
                "rest-act:plugin/llm" => vi.granted_llm,
                _ => true,
            })
            .collect();
        (ifaces, hc, ho, he)
    };
    // `identity` is ambient, not part of the gated world taxonomy — like `host`
    // it does not appear in the object/compose world names. It only distinguishes
    // a leaf verb that imports nothing else (`plugin-identity` vs bare `plugin`).
    let mut interfaces = interfaces;
    let has_identity = interfaces.iter().any(|i| i == "rest-act:plugin/identity");
    // MIN-11: the `event` worlds were never reported. A verb granted `event` targets
    // a `…-event` world; in the taxonomy (and the x-restact schema enum) the event
    // worlds include object (`plugin-object-event` / `plugin-object-compose-event`).
    let world = if has_event {
        if has_compose {
            "plugin-object-compose-event"
        } else {
            "plugin-object-event"
        }
    } else {
        match (has_object, has_compose) {
            (true, true) => "plugin-object-compose",
            (true, false) => "plugin-object",
            (false, true) => "plugin-compose",
            (false, false) if has_identity => "plugin-identity",
            (false, false) => "plugin",
        }
    };
    // An HTTP verb (ADR-0161 D24) lists `request`/`response` and reports the `-http-handler` world
    // extending its base when one exists; any other base is reported unchanged. The stored `http`
    // is the only authority, so a non-HTTP verb's world and interfaces are untouched.
    let world = if vi.http.is_some() {
        for i in ["rest-act:plugin/request", "rest-act:plugin/response"] {
            if !interfaces.iter().any(|x| x == i) {
                interfaces.push(i.to_string());
            }
        }
        match world {
            "plugin" => "plugin-http-handler",
            "plugin-object" => "plugin-object-http-handler",
            "plugin-object-compose-event" => "plugin-object-compose-event-http-handler",
            other => other,
        }
    } else {
        world
    };
    // Declared call graph with each edge's kind (M11): the kind recorded when the caller was written, which
    // is what the host enforces (ADR-0043). A function's edges are all function calls.
    let call_graph: Vec<serde_json::Value> = vi
        .allowed_calls
        .iter()
        .map(|c| {
            let kind = if vi.action_calls.contains(c) { "action" } else { "function" };
            serde_json::json!({ "verb": c, "kind": kind })
        })
        .collect();
    let mut desc = serde_json::json!({
        "name": vi.name,
        "kind": vi.kind.as_str(),
        "binding": vi.binding.as_str(),
        "capabilities": capabilities_json(world, &interfaces, &vi.limits, vi.source_media_type == crate::wasm_exec::NATIVE_SOURCE_MEDIA_TYPE),
        "callGraph": call_graph,
        "sourceMediaType": vi.source_media_type,
    });
    // Runs-as-owner (ADR-0044): advertised so a caller knows the verb acts with
    // its owner's authority, not theirs. Absent = the runs-as-caller default.
    if vi.runs_as_owner {
        desc["runsAs"] = serde_json::Value::String("owner".into());
    }
    // The invoker grant (ADR-0084): advertised so a caller can inspect, BEFORE
    // invoking, that this verb reads the frame originator — the descriptor-
    // visibility half of the deny-by-default contract. Absent/false = not
    // granted (identity.invoker() is refused in every frame this verb runs).
    if vi.invoker_grant {
        desc["invoker"] = serde_json::Value::Bool(true);
    }
    // A verb whose name is a reserved data-method is a representation accessor
    // (ADR-0012/ADR-0031); tag its `role` so the descriptor satisfies the schema's
    // accessor branch (the application branch forbids reserved names). Application
    // verbs default to `application` (role omitted).
    if crate::wasm_exec::accessor_required_kind(&vi.name).is_some() {
        desc["role"] = serde_json::Value::String("accessor".into());
    } else if crate::wasm_exec::is_hook_name(&vi.name) && vi.kind == crate::wasm_exec::VerbKind::Action {
        // A reserved lifecycle-hook verb (ADR-0035): the host invokes it on the
        // matching data-plane mutation of the bound object. Only an ACTION: a hook-named
        // function (reloaded from the store or registered natively, which skip the deploy-time
        // kind check) stays an application verb, as the schema's lifecycle-hook branch needs `action`.
        desc["role"] = serde_json::Value::String("lifecycle-hook".into());
    } else if vi.kind == crate::wasm_exec::VerbKind::Function
        && !crate::wasm_exec::is_hook_name(&vi.name)
        && vi.produces.as_deref().is_some_and(is_presentation_type)
    {
        // A presentation (view) verb (ADR-0056, restact#279): a function whose name is not reserved and whose
        // `produces` is the UI type by type and subtype, so a catalog-aware client can build its navigation from
        // discovery. An action that declares the type is never a view, however it was stored, and a reserved-name
        // view (e.g. `:get`) keeps its accessor role above.
        desc["role"] = serde_json::Value::String("view".into());
    }
    // Output media type (ADR-0023), if declared.
    if let Some(produces) = &vi.produces {
        desc["produces"] = serde_json::Value::String(produces.clone());
    }
    // HTTP shape (ADR-0161 D24): public like `produces`, so in both renderings. The verb's own
    // `produces` type leads the list.
    if let Some(h) = &vi.http {
        let mut produces: Vec<String> = Vec::new();
        for m in vi.produces.iter().chain(h.produces.iter()) {
            if !produces.contains(m) {
                produces.push(m.clone());
            }
        }
        desc["httpVerb"] = serde_json::json!({
            "requestHeaders": h.request_headers,
            "requestQuery": h.request_query.iter().map(String::as_str).chain(h.request_query_any.then_some("*")).collect::<Vec<_>>(),
            "produces": produces,
            "redirects": h.redirects.as_str(),
        });
        // A verify gate shows its scheme only: the secret reference and its acceptor stay
        // private, in both renderings (ADR-0161 D24).
        if let Some(v) = &h.verify {
            desc["httpVerb"]["verify"] = serde_json::json!({ "scheme": v.scheme });
        }
    }
    // Deployer-authored description (ADR-0102), if declared: unlike a data-property
    // `default`/`acl`, public documentation of a route discovery already discloses.
    if let Some(description) = &vi.description {
        desc["description"] = serde_json::Value::String(description.clone());
    }
    // Feature tokens the verb requires: public like `description`, omitted when none.
    if !vi.requires.is_empty() {
        desc["requiresFeatures"] = serde_json::json!(vi.requires);
    }
    // Declared schemas (ADR-0137): public documentation like `description`.
    if let Some(v) = &vi.schemas.input {
        desc["inputSchema"] = (**v).clone();
    }
    if let Some(v) = &vi.schemas.output {
        desc["outputSchema"] = (**v).clone();
    }
    // Declared data properties (ADR-0020), if any — omitted when none declared.
    if !vi.data_properties.is_empty() {
        let props: Vec<serde_json::Value> = vi
            .data_properties
            .iter()
            .map(|p| {
                let mut v = serde_json::to_value(store::PropertyDefRecord::without_default(p))
                    .unwrap_or(serde_json::Value::Null);
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("acl");
                }
                v
            })
            .collect();
        desc["dataProperties"] = serde_json::Value::Array(props);
    }
    desc
}

#[cfg(test)]
mod visibility_tests;

#[cfg(test)]
mod tests {
    use crate::tests::http_tests::fresh_state;

    /// A state with an HS256 secret configured — the ONLY condition under which
    /// `path-scoped-tokens` (and with it `subTokenTtl`) is advertised.
    fn jwt_state() -> std::sync::Arc<crate::app_state::AppState> {
        let store = std::sync::Arc::new(crate::store::MemStore::new());
        let exec = crate::wasm_exec::WasmtimeExecutor::new(store).expect("build executor");
        crate::tests::http_tests::mk_state(
            std::sync::Arc::new(exec),
            Some(b"discovery-schema-test-secret".to_vec()),
            Default::default(),
        )
    }

    /// The x-restact `serviceConfig` schema
    /// (`openapi/x-restact-extension.schema.json`) is `additionalProperties:
    /// false` and is the machine-readable contract for THIS document — the
    /// plugins' `verify-discovery.sh` validates a live host's
    /// `/.well-known/restact` against a byte-copy of it. Nothing links the two at
    /// compile time, so a field added here and not there makes the host's own
    /// discovery document fail its own validator, silently, until a black-box
    /// job happens to run. That is exactly what ADR-0092 D2's `subTokenTtl` did:
    /// emitted from this function since 2026-08-12, never added to the schema,
    /// and caught only by the `plugins-e2e` CI job weeks later.
    ///
    /// Pin the two together: every top-level key this function can emit, in
    /// every configuration that changes the key SET, must be a declared
    /// `serviceConfig` property. Deliberately checks the key set only — the
    /// value-level types are the schema's own job (and the plugins job's).
    #[test]
    fn every_discovery_field_is_declared_in_the_x_restact_schema() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../openapi/x-restact-extension.schema.json"))
                .expect("the x-restact schema parses");
        let declared =
            schema["$defs"]["serviceConfig"]["properties"].as_object().expect("$defs.serviceConfig.properties");
        assert_eq!(
            schema["$defs"]["serviceConfig"]["additionalProperties"],
            serde_json::json!(false),
            "this pin is only meaningful while serviceConfig is strict"
        );

        // Every configuration that adds a conditional top-level field. A state
        // that omits one cannot catch its absence from the schema, so each
        // condition gets its own row.
        let states = [
            ("default (anonymous, no egress)", fresh_state()),
            ("HS256 secret (path-scoped-tokens)", jwt_state()),
            ("mediated egress configured", crate::tests::http_tests::fresh_state_egress_configured()),
        ];
        let mut undeclared: Vec<String> = Vec::new();
        for (label, state) in states {
            let doc = super::service_config_json(&state);
            for key in doc.as_object().expect("discovery is an object").keys() {
                if !declared.contains_key(key) {
                    undeclared.push(format!("{key} (emitted by: {label})"));
                }
            }
        }
        assert!(
            undeclared.is_empty(),
            "discovery emits {} field(s) the strict x-restact serviceConfig schema does not \
             declare: {undeclared:?} — add them to \
             openapi/x-restact-extension.schema.json and re-run `make plugins-sync`",
            undeclared.len()
        );
    }

    /// T8 (ADR-0102), a sibling of `every_discovery_field_is_declared_in_the_x_restact_schema`
    /// just above — that test checks `serviceConfig` keys only; this one checks
    /// a single verb DESCRIPTOR's keys (`$defs.verb`, also `additionalProperties:
    /// false`) with every conditional member set at once — `runs_as=owner`,
    /// `invoker=1`, `produces`, `description`, and a data property — so a new
    /// descriptor field emitted here and not declared in the schema fails the
    /// SAME way `every_discovery_field_…` catches a `serviceConfig` drift.
    #[test]
    fn every_verb_descriptor_field_is_declared_in_the_x_restact_schema() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../openapi/x-restact-extension.schema.json"))
                .expect("the x-restact schema parses");
        let declared = schema["$defs"]["verb"]["properties"].as_object().expect("$defs.verb.properties");
        assert_eq!(
            schema["$defs"]["verb"]["additionalProperties"],
            serde_json::json!(false),
            "this pin is only meaningful while $defs.verb is strict"
        );

        let vi = crate::registry::VerbInfo {
            owner_authored: false,
            http: None,
            route: "t8:probe".to_string(),
            name: "probe".to_string(),
            kind: crate::wasm_exec::VerbKind::Action,
            binding: crate::registry::Binding::Entity,
            imports: vec!["rest-act:plugin/object@0.1.0".to_string()],
            allowed_calls: vec![],
            action_calls: vec![],
            limits: crate::wasm_exec::Limits::default(),
            source_media_type: "application/wasm".to_string(),
            code_sha256: String::new(),
            granted_compose: false,
            granted_data: true,
            granted_event: false,
            granted_llm: false,
            produces: Some("text/html".to_string()),
            data_properties: vec![crate::policy::PropertyDef {
                name: "note".to_string(),
                scope: crate::policy::PropScope::Instance,
                final_: false,
                ty: None,
                default: None,
                max_bytes: None,
                inherit: false,
                acl: crate::policy::PropAcl::default_acl(),
            }
            .into()],
            runs_as_owner: true,
            invoker_grant: true,
            description: Some("Every conditional member set at once.".to_string()),
            requires: Vec::new(),
            schemas: crate::registry::VerbSchemas {
                input: Some(std::sync::Arc::new(serde_json::json!({"type": "object"}))),
                output: Some(std::sync::Arc::new(serde_json::json!({"type": "string"}))),
            },
            elevated: None,
            policy: crate::policy::Policy::owner_only("alice"),
            paused: false,
            code_writer: Default::default(),
            anonymous_code: false,
            native: false,
        };
        let desc = super::verb_descriptor_json(&vi);
        let keys: Vec<&str> = desc.as_object().expect("descriptor is an object").keys().map(String::as_str).collect();
        let undeclared: Vec<&str> = keys.iter().filter(|k| !declared.contains_key(**k)).copied().collect();
        assert!(
            undeclared.is_empty(),
            "the verb descriptor emits field(s) $defs.verb does not declare: {undeclared:?} \
             (descriptor: {desc})"
        );
        // Sanity: this test is only meaningful if `description` actually appeared.
        assert!(desc.get("description").is_some(), "{desc}");
    }

    /// ADR-0137 D6: the feature token is advertised unconditionally and declared in the schema enum.
    #[test]
    fn verb_schemas_token_is_advertised_and_declared() {
        let state = fresh_state();
        assert!(super::service_config_json(&state)["features"]
            .as_array()
            .expect("features")
            .iter()
            .any(|f| f == "verb-schemas"));
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../openapi/x-restact-extension.schema.json")).expect("schema");
        let tokens = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
        assert!(tokens.iter().any(|t| t == "verb-schemas"), "featureToken lacks verb-schemas");
    }

    /// ADR-0137 D6.1 (sibling of T8): a LIVE descriptor carrying both schemas emits only keys
    /// `$defs.verb` declares, and the schema members exist. Driven over HTTP so it does not
    /// depend on the carrier struct's shape.
    #[tokio::test]
    async fn descriptor_with_schemas_is_declared_in_the_x_restact_schema() {
        use axum::body::Body;
        use axum::http::{header, Request};
        use tower::ServiceExt;
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../openapi/x-restact-extension.schema.json")).expect("schema");
        let declared = schema["$defs"]["verb"]["properties"].as_object().expect("$defs.verb.properties");
        let state = fresh_state();
        let req = Request::builder()
            .method("POST")
            .uri("/act/modules?verb=t9:probe&kind=action&input_schema=%7B%22type%22%3A%22object%22%7D&output_schema=%7B%22type%22%3A%22string%22%7D")
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(crate::tests::link_at_deploy_tests::verb_component("")))
            .unwrap();
        let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
        let status = resp.status();
        assert_eq!(status, 201, "deploy with schemas");
        let desc = super::verb_descriptor_json(&state.exec.verb_info("t9:probe").expect("deployed"));
        assert_eq!(desc["inputSchema"], serde_json::json!({"type": "object"}), "{desc}");
        assert_eq!(desc["outputSchema"], serde_json::json!({"type": "string"}), "{desc}");
        for k in desc.as_object().unwrap().keys() {
            assert!(declared.contains_key(k), "$defs.verb does not declare `{k}`: {desc}");
        }
    }

    fn features(state: &std::sync::Arc<crate::app_state::AppState>) -> Vec<String> {
        super::service_config_json(state)["features"]
            .as_array()
            .expect("features array")
            .iter()
            .filter_map(|f| f.as_str().map(str::to_string))
            .collect()
    }

    #[test]
    fn mediated_egress_is_advertised_iff_the_feature_exists() {
        // ADR-0094 D8, both halves of the asymmetry. Unconfigured (the default,
        // and every host that never sets RESTACT_EGRESS_ALLOW — including one
        // with `RESTACT_SECRETS_URL` set): no token at all.
        let state = fresh_state();
        assert!(
            !features(&state).contains(&"mediated-egress".to_string()),
            "an unconfigured host must advertise nothing"
        );
        // Configured: the token appears, read from the SAME field the call path
        // consults, so the advert cannot drift from the behavior.
        let cfg = match super::super::egress::decide_egress_boot(
            Some("api.example.com:443"),
            Some("ws/{ws}/connectors"),
            false,
            true,
            Default::default(),
        ) {
            crate::egress::EgressBoot::On { config, .. } => config,
            other => panic!("expected the feature to configure, got {other:?}"),
        };
        let state = crate::tests::http_tests::with_egress(fresh_state(), cfg);
        assert!(
            features(&state).contains(&"mediated-egress".to_string()),
            "a configured host must advertise the token"
        );
    }

    fn llm_deploy_opts() -> crate::wasm_exec::DeployOptions {
        crate::wasm_exec::DeployOptions {
            http: None,
            kind: crate::wasm_exec::VerbKind::Action,
            limits: crate::wasm_exec::Limits::default(),
            allowed_calls: Default::default(),
            source_media_type: "application/wasm".to_string(),
            policy: crate::policy::Policy::default_for("anonymous"),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: true,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        }
    }

    /// ADR-0095 D8 (the gap the earlier llm work left, found live by a
    /// downstream embedder's version bump): the `llm-connector` discovery
    /// token is advertised on its OWN condition. Reads `state.egress`
    /// through the SAME shared predicate (`egress::llm_connector_available`)
    /// the upload-time `disallowed-import` gate (`wasm_exec::deploy`, tested
    /// below) uses, so the two can never drift.
    ///
    /// Checked on the SAME two states `mediated_egress_is_advertised_iff_the_feature_exists`
    /// uses, for an earlier review's I-1 finding this pin inherits:
    /// `fresh_state()` alone only catches an UNCONDITIONAL push (mutation
    /// M4b) — a push gated on some OTHER condition (e.g. `if
    /// state.mcp_enabled`, mutation M4) survives it, since that condition is
    /// false on `fresh_state()` too. The configured state deploys a REAL
    /// verb granted `llm` (this itself now depends on the SAME token, per
    /// the upload gate — a live cross-check that the two halves agree),
    /// proving presence is independent of whether any SPECIFIC verb happens
    /// to be deployed granted `llm`, not merely of egress being configured
    /// (D8: "a host that links `llm` but registers no embedder route still
    /// advertises `llm-connector`" — no verb-deployed state can move it).
    #[test]
    fn llm_connector_token_advertised_iff_the_feature_exists() {
        let wasm =
            crate::tests::link_at_deploy_tests::verb_component(r#"(import "rest-act:plugin/llm@0.1.0" (instance))"#);

        // Unconfigured: no token, AND a component declaring `llm` is refused
        // at upload (D8's last sentence) — the same predicate that withholds
        // the token also withholds the grant.
        let state = fresh_state();
        assert!(
            !features(&state).contains(&"llm-connector".to_string()),
            "an unconfigured host must advertise nothing, same as mediated-egress"
        );
        // `DeployInfo` (the `Ok` payload) carries no `Debug` impl, so match
        // rather than `expect_err`/`unwrap_err` (both require `T: Debug`) —
        // the same reason `wasm_exec/deploy.rs`'s own D4 test does this.
        match state.exec.deploy("llmtoken:refused", &wasm, llm_deploy_opts()) {
            Err(crate::wasm_exec::DeployError::DisallowedImport(bad)) => {
                assert!(
                    bad.starts_with("rest-act:plugin/llm"),
                    "the refused import name must be the llm interface, got {bad:?}"
                );
            }
            Err(other) => panic!(
                "a component importing llm on a token-less host must be refused \
                 disallowed-import at upload, got {other:?}"
            ),
            Ok(_) => panic!(
                "a component importing llm on a token-less host must be refused \
                 disallowed-import at upload, got Ok"
            ),
        }

        // Configured (BOTH halves — AppState.egress discovery reads, and the
        // underlying executor's ExecCtx.egress the upload gate reads;
        // production wires the same Arc into both, `server/serve.rs`'s `serve()`):
        // the token appears with NO verb deployed yet.
        let configured = crate::tests::http_tests::fresh_state_egress_configured();
        assert!(
            features(&configured).contains(&"llm-connector".to_string()),
            "a configured host must advertise the token even with no llm-granted verb deployed"
        );

        // And deploying a real granted-llm verb now succeeds (the same
        // import the unconfigured cell above refused) and the token is
        // still advertised afterward.
        configured
            .exec
            .deploy("llmtoken:probe", &wasm, llm_deploy_opts())
            .expect("action + llm deploys once the host advertises the token");
        assert!(
            features(&configured).contains(&"llm-connector".to_string()),
            "the token must still be advertised once a granted-llm verb exists too"
        );
    }

    /// A synthetic source-language `VerbInfo`, for exercising
    /// `verb_descriptor_json`'s capability-manifest branch directly
    /// without a real deploy — mirrors `crate::registry`'s own `dv()` test
    /// fixture, one level up (a discovery-facing view rather than the stored
    /// record).
    fn source_verb_info(granted_llm: bool) -> crate::registry::VerbInfo {
        crate::registry::VerbInfo {
            owner_authored: false,
            http: None,
            route: "ws:summarize".to_string(),
            name: "summarize".to_string(),
            kind: crate::wasm_exec::VerbKind::Action,
            binding: crate::registry::Binding::Unbound,
            imports: vec![],
            allowed_calls: vec![],
            action_calls: vec![],
            limits: crate::wasm_exec::Limits::default(),
            source_media_type: "text/javascript".to_string(),
            code_sha256: String::new(),
            granted_compose: false,
            granted_data: false,
            granted_event: false,
            granted_llm,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            elevated: None,
            policy: crate::policy::Policy::owner_only("alice"),
            paused: false,
            code_writer: Default::default(),
            anonymous_code: false,
            native: false,
        }
    }

    fn descriptor_facts(d: &serde_json::Value) -> (Vec<String>, String) {
        let ifaces = d["capabilities"]["interfaces"]
            .as_array()
            .expect("interfaces array")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        (ifaces, d["capabilities"]["networkAccess"].as_str().expect("networkAccess").to_string())
    }

    /// The descriptor reflects the STORED grant alone, on any host (restactd#932,
    /// rule B): a source verb granted `llm` lists it and reports `outbound`, an
    /// ungranted one does not. Withholding the grant on a connector-less host
    /// happens at deploy (`http_tests::deploy_js_llm_grant_follows_connector_availability`),
    /// never at render, so the bridge's `:meta`-rebuilt grants stay truthful.
    #[test]
    fn descriptor_lists_llm_iff_the_stored_grant_on_any_host() {
        let llm = "rest-act:plugin/llm".to_string();
        // The descriptor takes no host state, so one rendering stands for every host.
        let (granted_d, ungranted_d) = (
            super::verb_descriptor_json(&source_verb_info(true)),
            super::verb_descriptor_json(&source_verb_info(false)),
        );
        let (ifaces, net) = descriptor_facts(&granted_d);
        assert!(ifaces.contains(&llm), "a granted verb lists llm, got {ifaces:?}");
        assert_eq!(net, "outbound");
        let (ifaces, net) = descriptor_facts(&ungranted_d);
        assert!(!ifaces.contains(&llm), "an ungranted verb lists no llm, got {ifaces:?}");
        assert_eq!(net, "none", "ungranted");
    }

    #[test]
    fn service_config_advertises_openapi_and_token() {
        let state = fresh_state();
        let svc = super::service_config_json(&state);
        // The OpenAPI location is the relative reference (ADR-0054), so it survives
        // reverse proxies (it is resolved against the discovery document's URL).
        assert_eq!(svc["openapi"], "/openapi.json");
        // The companion feature token is advertised, and unconditionally (the
        // reference host always serves `/openapi.json`).
        let feats: Vec<&str> =
            svc["features"].as_array().expect("features array").iter().filter_map(|f| f.as_str()).collect();
        assert!(feats.contains(&"openapi-document"), "features must advertise openapi-document, got {feats:?}");
    }
}

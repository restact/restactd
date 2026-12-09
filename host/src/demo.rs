//! Example and demo content wired at startup.

use crate::*;

/// The stock host's extension set. By default it registers NOTHING (behavior is
/// byte-identical to a host without ADR-0052). Independently, setting
/// `RESTACT_BUILTIN_SITE=1` mounts the built-in static site + the `repo_doc`
/// in-repo-docs fallback (ADR-0106; off by default, see below). Setting
/// `RESTACT_DEMO_NATIVE=1` adds these demo surfaces, none of which exist on a
/// default host:
/// - the native verb `sys:objects` — a function that lists the caller's readable
///   object paths via the native `query` capability (run-as-caller ACL) — so the
///   native-verb path can be exercised end-to-end (and under process isolation, since
///   the worker re-runs this and `RESTACT_DEMO_NATIVE` is on its environment allowlist).
/// - `sys:query`, a function over the ordered `query` primitive (order, predicate, limit, cursor).
/// - `notes/{id}:get`, a native accessor (a bare `GET /v1/notes/<id>` dispatches to it).
/// - `ctr/{id}:bump`, an action that increments a counter on its bound object.
/// - `late/{id}:act` and `late/{id}:mark`, actions that sleep and then perform one effect under a
///   500 ms wall, so a black-box test can drive a native handler past its limit.
/// - `GET /.well-known/demo-webfinger`, a custom route (ADR-0052 Phase 2).
/// - `POST /demo/egress` (ADR-0094), a custom route that performs a CREDENTIALED
///   outbound call through [`crate::RouteContext::mediated_call`] on the caller's own
///   principal — this one is new surface with real consequences if exposed
///   off-box, not an inert read like the others.
pub(crate) fn configure_host() -> HostBuilder {
    let mut b = HostBuilder::new();
    // ADR-0106 D2: independent of RESTACT_DEMO_NATIVE — an operator sets either,
    // both or neither. Only `1`/`true` (trimmed, case-insensitive) turn the site
    // on; anything else, including a typo, fails closed. Read only here, never in
    // `run()`/`serve()`/`build_router` — an embedder fixes its own surface in code
    // via `HostBuilder::with_builtin_site()`, and this variable has no effect on
    // an embedding binary.
    if env_bool("RESTACT_BUILTIN_SITE") {
        b = b.with_builtin_site();
    }
    let demo = env_bool("RESTACT_DEMO_NATIVE");
    if demo {
        let handler: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            let (rows, _next) = ctx.query("", None, false, None, 1000, None)?;
            let objects: Vec<String> = rows.iter().map(|r| r.path.clone()).collect();
            // Phase 4: negotiate the response representation on the request `Accept`.
            if ctx.accept().unwrap_or("").contains("application/activity+json") {
                ctx.set_content_type("application/activity+json");
            } else {
                ctx.set_content_type("application/json");
            }
            // What a native verb returns reaches every verb that composes it, so this is the caller's
            // identifier for owner `anonymous`, the same for all of them, never the real subject (ADR-0173 D9).
            let body = serde_json::json!({ "objects": objects, "subject": ctx.subject()? });
            Ok(serde_json::to_vec(&body).unwrap_or_default())
        });
        let mut spec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Function,
            policy::Policy::default_for("anonymous"),
        );
        spec.produces = Some("application/json".to_string());
        b = b.register_native_verb("sys:objects", spec, handler);

        // A native QUERY verb `sys:query` exposing the FULL ordered/predicate/keyset
        // surface of the Collections query primitive (ADR-0053): order by a property,
        // descending, an equality predicate, a bounded limit, and a keyset cursor.
        // `GET /v1` only drives the prefix+path-ordered path, so this is how the
        // cross-backend SQL override (PgStore::query's `ORDER BY attrs->>$k`, the
        // `attrs->>$k=$v` predicate, and the `(order,path) > (cursor)` keyset) gets
        // exercised end-to-end over HTTP — run AS the caller, ACL-filtered.
        let q: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            #[derive(serde::Deserialize, Default)]
            #[serde(default, rename_all = "camelCase")]
            struct Spec {
                prefix: String,
                order_by: Option<String>,
                descending: bool,
                key: Option<String>,
                val: Option<String>,
                limit: usize,
                // The opaque, sealed token a previous call returned as `next` (ADR-0071
                // amendment); a cursor this host did not issue is `invalid-input`.
                cursor: Option<String>,
            }
            // A demo is also an exemplar an embedder copies: surface malformed input as a
            // structured error rather than silently coercing it to "return everything"
            // (an empty input is allowed — it means a default full query).
            let mut s: Spec = if ctx.input().is_empty() {
                Spec::default()
            } else {
                match serde_json::from_slice(ctx.input()) {
                    Ok(s) => s,
                    Err(e) => {
                        return Err(wasm_exec::InvocationError {
                            code: "invalid-input".to_string(),
                            message: format!("malformed query spec: {e}"),
                        })
                    }
                }
            };
            if s.limit == 0 {
                s.limit = 100;
            }
            let predicate = match (s.key.as_deref(), s.val.as_deref()) {
                (Some(k), Some(v)) => Some((k, v)),
                _ => None,
            };
            let (rows, next) = ctx.query(
                &s.prefix,
                s.order_by.as_deref(),
                s.descending,
                predicate,
                s.limit,
                s.cursor.as_deref(),
            )?;
            let out: Vec<_> = rows
                .iter()
                .map(|r| serde_json::json!({ "path": r.path, "order": r.order_value }))
                .collect();
            let body = serde_json::json!({ "rows": out, "next": next });
            Ok(serde_json::to_vec(&body).unwrap_or_default())
        });
        let mut qspec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Function,
            policy::Policy::default_for("anonymous"),
        );
        qspec.produces = Some("application/json".to_string());
        b = b.register_native_verb("sys:query", qspec, q);

        // A native ACCESSOR `notes/{id}:get`: exercises accessor dispatch (a bare
        // `GET /v1/notes/<id>` resolves to it), the bound-object `object_path()`, and
        // the per-invocation Content-Type FALLBACK — it does NOT call
        // `set_content_type`, so the deploy-time `produces` applies.
        let acc: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            let body = serde_json::json!({ "path": ctx.object_path(), "kind": "note" });
            Ok(serde_json::to_vec(&body).unwrap_or_default())
        });
        let mut aspec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Function,
            policy::Policy::default_for("anonymous"),
        );
        aspec.produces = Some("application/json".to_string());
        b = b.register_native_verb("notes/{id}:get", aspec, acc);

        // A native ACTION `ctr/{id}:bump` (granted object data) — reads + increments a
        // `count` property. Exercises native object WRITES end-to-end, including that a
        // write performed in an isolation worker persists to the SHARED store (the
        // parent's GET reads it back).
        let bump: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            let n: u64 = ctx.get("count")?.and_then(|s| s.parse().ok()).unwrap_or(0);
            ctx.set("count", &(n + 1).to_string())?;
            Ok(serde_json::to_vec(&serde_json::json!({ "count": n + 1 })).unwrap_or_default())
        });
        let mut cspec = wasm_exec::NativeVerbSpec::new(
            wasm_exec::VerbKind::Action,
            policy::Policy::default_for("anonymous"),
        );
        cspec.granted_data = true;
        // Black-box suites deploy their own verbs at `ctr/1:bump` to run over this native.
        cspec.shadow = wasm_exec::Shadow::Allow;
        b = b.register_native_verb("ctr/{id}:bump", cspec, bump);

        // A native ACTION pair for the wall tests (restactd#1407): `late/{id}:act` sleeps, then performs one effect
        // (bound set, foreign set-at / remove-at, publish, or a compose of `late/{id}:mark`) under a 500 ms wall, so
        // a black-box test can drive a native handler past its limit. Input: `{sleep_ms (cap 2000), op, when:
        // "before"|"after" (the sleep; default after), swallow, err}`. The foreign object is `latef/1`.
        let late: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            let a: serde_json::Value = serde_json::from_slice(ctx.input()).unwrap_or_default();
            let sleep = std::time::Duration::from_millis(a["sleep_ms"].as_u64().unwrap_or(0).min(2000));
            let before = a["when"].as_str() == Some("before");
            let op = a["op"].as_str().unwrap_or("none").to_string();
            let run = |ctx: &mut wasm_exec::NativeCtx| -> Result<(), InvocationError> {
                match op.as_str() {
                    "set" => ctx.set("title", "v"),
                    "set_at" => ctx.set_at("latef/1", "title", "v"),
                    "remove_at" => ctx.remove_at("latef/1", "gone"),
                    "publish" => ctx.publish("latef/1", "ping", ""),
                    "compose" => ctx.compose("late/m:mark", Vec::new()).map(|_| ()),
                    _ => Ok(()),
                }
            };
            let mut effect = Ok(());
            if before {
                effect = run(ctx);
            }
            std::thread::sleep(sleep);
            if !before {
                effect = run(ctx);
            }
            if let Err(e) = effect {
                if a["swallow"].as_bool() != Some(true) {
                    return Err(e);
                }
            }
            if a["err"].as_bool() == Some(true) {
                return Err(InvocationError { code: "invalid-input".to_string(), message: "late handler error".to_string() });
            }
            Ok(b"{\"done\":true}".to_vec())
        });
        let mut lspec = wasm_exec::NativeVerbSpec::new(wasm_exec::VerbKind::Action, policy::Policy::default_for("anonymous"));
        lspec.granted_data = true;
        lspec.granted_event = true;
        lspec.granted_compose = true;
        lspec.allowed_calls.insert("*:mark".to_string());
        lspec.limits.wall_clock_ms = 500;
        b = b.register_native_verb("late/{id}:act", lspec, late);
        let mark: wasm_exec::NativeHandler = Arc::new(|ctx: &mut wasm_exec::NativeCtx| {
            ctx.set("marker", "child")?;
            Ok(b"{}".to_vec())
        });
        let mut mspec = wasm_exec::NativeVerbSpec::new(wasm_exec::VerbKind::Action, policy::Policy::default_for("anonymous"));
        mspec.granted_data = true;
        b = b.register_native_verb("late/{id}:mark", mspec, mark);

        // A demo CUSTOM ROUTE `GET /.well-known/demo-webfinger` (ADR-0052 Phase 2),
        // modeling a federation surface (WebFinger) an embedder mounts beside `/v1`.
        // Echoes the `?resource=` query + a request header and reports the public
        // object count via the Executor — proving the route sees the request AND can
        // reach the host's data plane.
        let wf: RouteHandler = Arc::new(|rc: RouteContext| {
            let resource = rc
                .query
                .split('&')
                .find_map(|kv| kv.strip_prefix("resource="))
                .unwrap_or("")
                .to_string();
            // A missing `resource=` is a client error — modeled as a RouteError so the
            // demo also shows the `?`/Err path mapping to RFC 9457 (it's an exemplar).
            if resource.is_empty() {
                return Err(RouteError::new(400, "webfinger requires a ?resource= parameter"));
            }
            let (rows, _next) = rc
                .exec
                .query_objects("", None, false, None, 1000, None, &Principal::anonymous())
                .map_err(|e| match e {
                    // No deadline is passed here, so DeadlinePassed cannot occur; it reads as unavailable.
                    crate::PageTokenError::StoreUnavailable | crate::PageTokenError::DeadlinePassed => RouteError::new(503, e.to_string()),
                    crate::PageTokenError::ScanBound => RouteError::new(501, e.to_string()),
                    _ => RouteError::new(500, e.to_string()),
                })?;
            let body = serde_json::json!({
                "subject": resource,
                "objectCount": rows.len(),
                "ua": rc.header("user-agent").unwrap_or(""),
                "method": rc.method,
            });
            Ok(RouteResponse::ok(
                "application/jrd+json",
                serde_json::to_vec(&body).unwrap_or_default(),
            ))
        });
        b = b.register_route("GET", "/.well-known/demo-webfinger", wf);

        // ADR-0094: the embedder's side of the mediated outbound call. The host
        // mints NO route for egress by design ("an embedder that wants its
        // clients to reach a mediated call registers its own route and inherits
        // every bound"), so the black-box suite needs exactly this shim to
        // exercise the surface over HTTP — and it doubles as the worked example
        // of what such a route looks like.
        //
        // `POST /demo/egress?connector=<object path>&target=</path?query>` with
        // the request body forwarded as the outbound body. It names no
        // principal: `mediated_call` resolves that itself (A1).
        let eg: RouteHandler = Arc::new(|rc: RouteContext| {
            let param = |k: &str| {
                rc.query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix(&format!("{k}=")))
                    .map(|v| v.replace("%2F", "/").replace("%3F", "?"))
            };
            let connector = param("connector")
                .ok_or_else(|| RouteError::new(400, "?connector= is required"))?;
            let target = param("target").unwrap_or_else(|| "/".to_string());
            let method = param("method").unwrap_or_else(|| "GET".to_string());
            let mut req = MediatedRequest::new(connector, method, target);
            if !rc.body.is_empty() {
                req = req.with_body(rc.body.clone());
            }
            match rc.mediated_call(req) {
                // D8: the feature does not exist on this host.
                None => Ok(RouteResponse {
                    status: 404,
                    content_type: "application/problem+json".to_string(),
                    body: serde_json::to_vec(&http_util::problem_value(
                        StatusCode::NOT_FOUND,
                        "not-found",
                        "no resource at /demo/egress".into(),
                        "/demo/egress",
                    ))
                    .unwrap_or_default(),
                    headers: Vec::new(),
                }),
                Some(Err(e)) => {
                    let body = serde_json::json!({
                        "restact_code": e.code,
                        "detail": e.detail,
                        "wall_ms": e.metering.wall_ms,
                    });
                    Ok(RouteResponse::json(serde_json::to_vec(&body).unwrap_or_default())
                        .with_status_for_demo(e.status()))
                }
                Some(Ok(r)) => {
                    let body = serde_json::json!({
                        "status": r.status,
                        "truncated": r.truncated,
                        "bytes_in": r.metering.bytes_in,
                        "bytes_out": r.metering.bytes_out,
                        "headers": r.headers,
                        "body": String::from_utf8_lossy(&r.body),
                    });
                    Ok(RouteResponse::json(serde_json::to_vec(&body).unwrap_or_default()))
                }
            }
        });
        b = b.register_route("POST", "/demo/egress", eg);
    }
    b
}

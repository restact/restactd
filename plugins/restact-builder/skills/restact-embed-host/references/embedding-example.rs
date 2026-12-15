// embedding-example.rs — a minimal `src/main.rs` for a crate that EMBEDS restactd.
// It mirrors docs/building-applications.md: one native verb (a counter ACTION that reads +
// bumps a property on its bound object) and one custom route (a WebFinger endpoint).
//
// Crate deps this file assumes (your platform crate's Cargo.toml):
//
//   [package]
//   name = "my-platform"
//   version = "0.1.0"
//   edition = "2021"
//
//   [dependencies]
//   restactd = { path = "../restactd/host" }   # or a rev-pinned git dep; NOT on crates.io
//   serde_json   = "1"
//
// Run it exactly like the stock host — it inherits every RESTACT_* env var:
//   SECRET=$(openssl rand -base64 48)   # keep it: restactd token mint needs the same value
//   RESTACT_DATA_DIR=./data RESTACT_JWT_SECRET="$SECRET" cargo run
//
// Handlers here are CLOSURES passed to `Arc::new(...)`: the error type is inferred from the
// `NativeHandler` alias and the `?` operator, which compiles against every restactd
// version. Current checkouts also re-export `restactd::InvocationError`, so a named
// `fn my_handler(ctx: &mut NativeCtx) -> Result<Vec<u8>, InvocationError>` works too —
// prefer the closure form only if you must support older checkouts without the re-export.

use std::sync::Arc;

use restactd::{
    HostBuilder, NativeCtx, NativeVerbSpec, Policy, RouteContext, RouteError, RouteResponse,
    VerbKind,
};

fn main() -> std::process::ExitCode {
    // ── a native ACTION: read + bump a `count` property on the bound object ──────────
    // NativeVerbSpec::new grants nothing; opt into the `object` capability explicitly.
    let mut counter_spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    counter_spec.granted_data = true;

    let builder = HostBuilder::new()
        // `ctr/{id}:bump` binds to every ctr/<id> via the {id} entity pattern (ancestor
        // walk). The closure's error type is inferred from the NativeHandler alias.
        .register_native_verb(
            "ctr/{id}:bump",
            counter_spec,
            Arc::new(|ctx: &mut NativeCtx| {
                // A native handler consumes no fuel (it is TCB), bounded by wall-time + quota.
                let n: u64 = ctx.get("count").and_then(|s| s.parse().ok()).unwrap_or(0);
                ctx.set("count", &(n + 1).to_string())?; // buffered; commits on success
                Ok(serde_json::to_vec(&serde_json::json!({ "count": n + 1 })).unwrap_or_default())
            }),
        )
        // ── a custom route the /v1 protocol doesn't define: WebFinger ────────────────
        // The handler is a sync Fn(RouteContext) -> Result<RouteResponse, RouteError> run on
        // the blocking pool. Auth is the handler's own concern; this one is public.
        .register_route(
            "GET",
            "/.well-known/webfinger",
            Arc::new(|rc: RouteContext| {
                let resource = rc
                    .query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("resource="))
                    .unwrap_or("");
                if resource.is_empty() {
                    // `?`/return an Err(RouteError) for a uniform application/problem+json body.
                    return Err(RouteError::new(400, "missing ?resource="));
                }
                // rc.exec is a narrowed read/query/invoke handle (each call takes an explicit
                // &Principal) — use it to read object data as a chosen identity if needed.
                let body = serde_json::json!({ "subject": resource });
                Ok(RouteResponse::ok(
                    "application/jrd+json",
                    serde_json::to_vec(&body).unwrap_or_default(),
                ))
            }),
        );

    // run(builder) opens the configured backends, applies the builder, bootstraps, serves.
    // Under RESTACT_ISOLATION=process the worker re-execs this binary and rebuilds the SAME
    // builder — keep every registration deterministic (env-driven is fine; random is not).
    match restactd::run(builder) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // The host already logged a refusal; map the error, do not return it from `main`.
        Err(e) => e.into(),
    }
}

---
name: restact-embed-host
description: Embed the REST:ACT restactd as a Rust library to build a trusted platform on top of it. Use when the task is to embed restactd, register native verbs (host-implemented, in-binary trusted verbs), add custom HTTP routes (register_route) for non-/act URLs like WebFinger or ActivityPub, or apply the two-tier trusted-platform/untrusted-experience pattern where a Rust binary exposes privileged primitives that sandboxed uploaded verbs compose but cannot bypass. Covers HostBuilder (run, run_default, register_native_verb, register_route), NativeCtx, the deterministic-builder rule under process isolation, and when to embed versus run the stock binary.
---

# Embedding restactd as a Rust library

> If the restactd repo is checked out, prefer its canonical docs (`docs/`) — the references bundled here are self-contained distillations for when it is not.

Embed the host when your platform must do something an *uploaded* verb can't be handed
directly: talk to another server (federation, outbound HTTP), serve a non-`/act` URL
(WebFinger, an ActivityPub actor document), or expose a privileged primitive (a cross-user
indexed query) that users may **compose but not bypass**. If everything fits into uploaded
verbs over object data, do **not** embed — run the stock `restactd` binary and deploy
verbs to it (see the `restact-publish-verbs` skill in the restact-client plugin, if
installed).

## The two-tier model

| | Trusted platform | Untrusted experience layer |
|---|---|---|
| Who writes it | You (the operator) | Your users / third parties |
| What it is | Native Rust verbs + custom routes, compiled into your binary | Sandboxed verbs uploaded over HTTP (wasm / JS / Python) |
| Trust | TCB — full authority of the process | Confined — only what its world imports + what the caller could do |

The platform exposes **primitives**; users **compose** them. A native `feed:candidates`
does the privileged work (an indexed query over everyone's posts, run as the caller); an
uploaded `timeline:rank` calls it and re-orders however the user likes — bounded by fuel,
run as the user, never touching another user's private data. This is what makes REST:ACT a
substrate for *user-programmable products*.

## Setup

This example uses a sibling `restactd` checkout. Adjust the path to your local copy or pin a Git dependency to a commit.

```toml
[dependencies]
restactd = { path = "../restactd/host" }
```

Your binary is a thin entry, like the stock one. The stock binary calls `restactd::cli::main()`,
which runs a subcommand such as `token mint` or `healthcheck` when one is given and otherwise
calls `restactd::run_default()`.

See `references/embedding-example.rs` for a minimal `main.rs` (one native verb + one custom
route) and `references/hostbuilder.md` for the full distilled API.

## The workflow

1. **Build a `HostBuilder`** with `HostBuilder::new()`, chaining `.register_native_verb(...)`,
   `.register_route(...)`, `.reserve_subject_prefix(...)`, `.register_site_check(...)` and
   `.register_site_prepare(...)`. All are chainable and return `Self`. Under
   `RESTACT_ISOLATION=process` site-check hooks run in the server process, and `main` also runs in every
   worker, so open a hook's connections on first use.
2. **Serve** with `restactd::run(builder)` — it opens the configured backends (the same
   `RESTACT_*` env vars as the stock host), applies your builder, bootstraps, and serves.
   Every operational knob stays in the host config; embedding only *adds* verbs, routes and site checks.

```rust
use std::sync::Arc;
use restactd::{HostBuilder, NativeCtx, NativeVerbSpec, Policy, VerbKind};

fn main() -> std::process::ExitCode {
    let builder = HostBuilder::new()
        .register_native_verb(
            "feed:candidates",
            NativeVerbSpec::new(VerbKind::Function, Policy::default_for("anonymous")),
            Arc::new(|ctx: &mut NativeCtx| Ok(b"[]".to_vec())),
        );
    match restactd::run(builder) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // The host already logged a refusal; mapping the error keeps the exit status and prints nothing more.
        Err(e) => e.into(),
    }
}
```

## Native verbs — the trusted analogue of an upload

A native verb is resolved, composed, accessor-dispatched, run-as-caller, policy-checked,
and quota'd **exactly like any verb** — just backed by a Rust `Fn(&mut NativeCtx) ->
Result<Vec<u8>, InvocationError>` instead of a wasm component. It is protocol-invisible (a
client cannot tell), consumes **no fuel** (it's TCB code), and is bounded by wall-time + the
per-tenant quota.

- **Grants are deny-by-default.** `NativeVerbSpec::new(kind, policy)` grants nothing; opt in
  with `spec.granted_data = true` (the `object` capability), `granted_compose`,
  `granted_event`. A verb that doesn't set `granted_data` provably can't reach object data.
- **`NativeCtx`** mirrors the sandbox host state: `input()`, `get`/`set`/`get_at`/`set_at`/`update_at`/`update_at_if`/`remove`/`remove_at`/`remove_at_if`/`delete`/`delete_at`/`remove_bytes`/`remove_bytes_at`,
  `query(...)` (the ordered collection query), `compose(verb, input)`, `compose_limited(verb, input, limits)`, `publish`, `publish_ephemeral`,
  `subject()`/`invoker()` (`Result`; the caller as an uploaded verb of the same owner reads it: pairwise by default)/`claim`/`actor`/`subject_kind`/`is_anonymous`/`roles`/`scopes`/`groups`, `set_subject`/`set_subject_at`, and the `real_*` accessors (`real_subject`, `real_invoker`, `real_claim`, `real_actor`, `real_principal`) for server-side use only: a real value must never reach a verb an untrusted party wrote, since whatever a native verb returns reaches every verb that composes it (ADR-0173 D9),
  `accept`/`header`/`method`/`set_content_type` (representation negotiation),
  `get_bytes(path)` (binary values), `block_on(future)` (drive outbound HTTP), `object_path()`.
- **Default-vs-override.** No upload can write a native verb's own `(object, verb)` key (`403`). An
  upload at a more specific route **shadows** it on the paths it matches only if you register the
  native with `.shadow(Shadow::Allow)`; by default that upload is refused `403`. With the opt-in, deploy
  an upload and it wins there; un-deploy and the native re-appears. This is how you ship a sensible
  built-in a user may replace on their own object.

## Custom routes — URLs the protocol doesn't define

`register_route(method, path, handler)` mounts a plain HTTP route (WebFinger, an
ActivityPub actor/inbox, an OAuth callback) beside `/act`. The handler is a synchronous
`Fn(RouteContext) -> Result<RouteResponse, RouteError>` run on the blocking pool (so it may
`block_on` outbound I/O). `RouteContext.exec` is a **narrowed** read/query/invoke handle —
it deliberately omits the control plane, so a route can't reach `reset`/`remove`/`set_policy`.
The host rejects a presented-but-invalid credential with `401` before the handler runs; no credential runs as anonymous. Beyond that, auth is the handler's concern (verify HTTP signatures, or use `Principal::anonymous`). A path at or under `/act` makes the host refuse to start.

## Non-negotiable rules

- **Build the `HostBuilder` deterministically.** Under `RESTACT_ISOLATION=process` the
  per-request worker **re-execs your binary**, re-runs `main`, and rebuilds the same builder.
  Native verbs must resolve identically in parent and worker. The worker receives only an allowlisted
  environment, so decide what to register from code or from allowlisted variables, and never
  from a random seed or the wall-clock — either would make the worker diverge.
- **Call `restactd::run` before `main` writes to stdout.** Compiles of uploaded Wasm run in your binary re-executed with
  `RESTACT_COMPILE_CHILD` set. A binary that cannot enter `run` first names one that can with
  `HostBuilder::compile_child_exe(path)`; otherwise boot refuses with a probe failure.
- **A colliding custom-route `(path, method)` panics at startup** (an operator error, surfaced
  loudly). Custom routes are mounted only in the parent's router; native verbs, in both. The host
  serves no website (ADR-0194), so `GET /` and every path outside the protocol's prefixes are free.
- **Verify the live path.** `RESTACT_DEMO_NATIVE=1` against the *stock* binary registers a
  demo native verbs (`sys:objects`, `sys:query`, the accessor `notes/{id}:get` and the action
  `ctr/{id}:bump`) and a demo route
  (`/.well-known/demo-webfinger`) — exercise it before writing your own.

## Related skills

- **restact-rust-verb-sdk** (this plugin) — authoring the *uploaded* verbs your users deploy.
- **restact-host-config-deploy** (this plugin) — the `RESTACT_*` knobs your embedded host
  inherits; see also `../restact-host-config-deploy/references/config-cheatsheet.md`.
- **restact-build-application** (this plugin) — seeding an application onto the host you built.
- **restact-publish-verbs** (restact-client plugin, if installed) — deploying verbs over raw HTTP.

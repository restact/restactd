# restact-builder

Agent Skills for **building** REST:ACT systems — the platform-builder's side of the
protocol. REST:ACT extends REST so clients invoke sandboxed WebAssembly (or JavaScript /
Python) **verbs** over HTTP: `GET /v1/obj:fn` (function, safe/cacheable) and
`POST /v1/obj:action` (side-effecting). Verbs are capability-confined, metered, compose
under one shared budget, and run as the caller.

This plugin is for the reader who is **operating or extending the host**: embedding it as
a Rust library, seeding an application onto it, authoring verbs in Rust, validating a
deployment against the spec, and configuring/deploying the host. For the raw HTTP
mechanics of talking to a *running* server (discovery, tokens, uploading and invoking
verbs from the outside), see the **restact-client** plugin (if installed) — this plugin
builds on those mechanics rather than repeating them.

## Skills

- **restact-embed-host** — embed the `restact-host` Rust crate; register native (trusted,
  in-binary) verbs and custom HTTP routes with `HostBuilder`; the two-tier
  trusted-platform / untrusted-experience model.
- **restact-build-application** — seed a whole application onto a host: preflight required
  features, create objects owner-first, bind verbs, set policies/props, make it
  idempotent. The object-first ordering that survives `RESTACT_OBJECT_BINDING=strict`.
- **restact-rust-verb-sdk** — author a verb in Rust with `restact-sdk`: the `Verb` trait,
  `export_verb!`, Cargo features → WIT worlds, plain `cargo build --target wasm32-wasip2`,
  and the deploy handoff.
- **restact-conformance-validation** — validate any REST:ACT implementation: the cheap
  discovery-vs-schema check, then the full black-box conformance suite; the
  advertised-features SKIP model.
- **restact-host-config-deploy** — configure the host with `RESTACT_*` env vars; the six
  worked security profiles; Docker and PostgreSQL active-active deployment; the production
  checklist.

## Canonical sources

Every skill distills from the rest_act repo's own docs. When that repo is checked out,
prefer its canonical material — `docs/building-applications.md`, `docs/configuration.md`,
`docs/authoring-verbs.md`, `sdk/README.md`, `conformance/README.md`, and `spec/` — over
the bundled references, which exist for when the repo is not at hand.

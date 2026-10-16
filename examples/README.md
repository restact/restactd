# Example verbs

Sample ACT verb components. Built with `cargo component build --release` (excluded from the root
Cargo workspace — different target + build tool). See [`sdk/`](../sdk/) for the authoring guide.

**`<example>/src/bindings.rs` is generated AND tracked.** cargo-component rewrites it from
[`../wit`](../wit) on every build, and the result is committed. That makes it a hand-maintained
copy of the standard: **a `wit/` change must be followed by a regen + commit of every affected
file, in the same change.** `make check-bindings` (`scripts/check-bindings.sh`, run in CI's
`lint-test` job) regenerates each one into a throwaway tree and fails with a named diff if it
drifted — it exists because five of these files silently lagged `wit/` by five weeks.
`./scripts/build-examples.sh` regenerates them as a side effect of building; `cargo component
bindings` does it without compiling.

## Clean per-verb examples

- **[`word-count/`](word-count)** — a pure **function** (`GET /…:wordCount`) on the minimal
  `plugin` world. No side effects, cacheable; the simplest end-to-end example.
- **[`summarize/`](summarize)** — a side-effecting **action** (`POST /…:summarize`) on
  `plugin-compose` that **composes** `word-count` (the composition pair): it exercises the declared
  call graph, shared budget, and capability attenuation. `scripts/spike-smoke.sh` deploys both
  (`docs:wordCount`, `docs:summarize`) and asserts the composed result.

## Object-data capability

- **[`render-html/`](render-html)** — a pure **function** (`GET /…:renderHTML`) on the
  `plugin-object` world that reads its object's `document` property (Markdown) via the gated
  `object` capability ([ADR-0023](../spec/decisions/0023-object-data-capability.md)) and returns a
  styled HTML page (`produces=text/html`). The host's `bootstrap_docs` deploys it on `docs` and
  seeds `docs/*.md`, so the project's own documentation is rendered live by this verb (see
  `/docs.html`, which needs `RESTACT_BUILTIN_SITE=1`). Built by `scripts/build-examples.sh`.

## Spike test verbs (security spine)

- **`demo/`** — a multi-mode verb the spike deploys under several routes to exercise the whole
  security spine (count/echo/log/loop/grow/call): limits, composition, cycle detection, attenuation.
- **`netizen/`** — a verb that attempts `wasi:sockets`; uploaded only to prove the import
  allow-list rejects it (`403 disallowed-import`).

## Planned

- **`profile-interaction/`** — the flagship social-media demo: a verb the *owner* uploads that runs
  when a *visitor* interacts (three-party authority, [`concepts.md`](https://github.com/stackumi/restact-specs/blob/main/concepts.md) §7). The authority
  *mechanics* are already exercised by `scripts/auth-test.sh` (owner-only execute, anonymous→401,
  non-owner→403); the full demo awaits the events/triggers feature (server-initiated invocation,
  ADR-0014), which is deferred.

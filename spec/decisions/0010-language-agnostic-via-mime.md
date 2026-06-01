# ADR-0010 — Language-agnostic verbs via MIME types

- Status: accepted
- Date: 2026-05-29

## Context

WASM is the right execution substrate, but for general (non-expert) authors it should be possible
to upload JavaScript — or eventually Python, or a MOO-like language — rather than hand-built
WASM. We need this to be *possible* without complicating the core, even though it is not v1.

## Decision

The upload **`Content-Type` declares the source language**; the host is responsible for storage
and for producing/executing WASM:

- `application/wasm` → run directly.
- `text/javascript` → compile to WASM or run in a JS-in-WASM sandbox. *(Realized in
  [ADR-0024](0024-js-scripting-embed-interpret.md) as the sandbox branch: the host stores the script
  and **interprets** it through a shared embedded-QuickJS runner component — no per-upload
  compilation.)*
- `text/x-python`, `text/x-moocode`, … → transpile if the host has a toolchain.

The host stores **both** the original source and the compiled WASM (content-addressed).
`GET …:verb/code` honors `Accept` to return either representation. The compiled WASM always passes
the import allow-list + limits. Unsupported languages → `415`. Discovery advertises accepted
source languages.

## Rationale

- Pure content negotiation — no core-protocol change to add a language.
- Lets the common case (AI-written JavaScript) participate without a WASM toolchain.
- Provides the hook for the eventual **LambdaMOO-core transpiler** (a `text/x-moocode` handler),
  the project's robustness north star.

## Consequences

- The verb resource has a source representation (language-tagged) and an executable representation
  (WASM); the spec defines both and the negotiation. The executable need not be a *stored* compiled
  twin — it MAY be a host-provided runtime component that interprets the source ([ADR-0024](0024-js-scripting-embed-interpret.md)).
- v1 accepted `application/wasm` only; **`text/javascript` is now implemented** (interpreted, ADR-0024).
  Other languages remain a host capability added later.
- Compilation/transpilation **or interpretation** at upload/invoke is a server concern, advertised in
  discovery (`source-languages` + `acceptedSourceLanguages`), not mandated.

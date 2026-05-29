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
- `text/javascript` → compile to WASM (Javy/QuickJS) or run in a JS-in-WASM sandbox, at upload.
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
  (WASM); the spec defines both and the negotiation.
- v1 accepts `application/wasm` only; JS and others are a host capability added later.
- Compilation/transpilation at upload is a server concern, advertised in discovery, not mandated.

---
status: accepted
summary: >-
  The upload Content-Type declares the source language. application/wasm runs directly, and
  text/javascript and text/x-python are interpreted by shared runner components, so the executable
  need not be a stored compiled twin.
---
# ADR-0010 — Language-agnostic verbs via MIME types

## Context

WASM is the right execution substrate, but for general (non-expert) authors it should be possible
to upload JavaScript or Python — or a MOO-like language — rather than hand-built WASM. We need
this to be *possible* without complicating the core.

## Decision

The upload **`Content-Type` declares the source language**; the host is responsible for storage
and for producing/executing WASM:

- `application/wasm` → run directly.
- `text/javascript` and `text/x-python` → the host stores the script and **interprets** it
  through a shared embedded runner component (QuickJS, [ADR-0024](0024-js-scripting-embed-interpret.md);
  monty, [ADR-0025](0025-python-scripting-tier-monty.md)) — no per-upload compilation.
- `text/x-moocode`, … → transpile if the host has a toolchain.

For `application/wasm` the host stores the content-addressed component; for an interpreted
language it stores only the source. `GET …:verb/code` honors `Accept` to return a stored
representation. Every executed component passes the import allow-list + limits. Unsupported
languages → `415`. Discovery advertises accepted source languages (`source-languages` +
`acceptedSourceLanguages`).

## Rationale

- Pure content negotiation — no core-protocol change to add a language.
- Lets the common case (AI-written JavaScript or Python) participate without a WASM toolchain.
- Provides the hook for the eventual **LambdaMOO-core transpiler** (a `text/x-moocode` handler),
  the project's robustness north star.

## Consequences

- The verb resource has a source representation (language-tagged) and an executable representation;
  the spec defines both and the negotiation. The executable need not be a *stored* compiled twin —
  it MAY be a host-provided runtime component that interprets the source.
- Compilation, transpilation **or interpretation** at upload/invoke is a server concern, advertised
  in discovery, not mandated.
